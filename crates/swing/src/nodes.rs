use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use futures::{pin_mut, StreamExt};
use serde::Serialize;
use sha2::{Digest, Sha256};
use swing_core::{
    ContainerSpec, ExecRequest, Network, NodeKind, Request, Response as CoreResponse,
};
use tokio::process::{Child, Command};

use crate::supervisor_client::Client;

pub struct Node {
    pub id: String,
    pub kind: NodeKind,
    pub image: Option<String>,
    pub client: Client,
    pub vm: Option<Vm>,
}

pub struct Vm {
    pub child: Child,
    pub dir: PathBuf,
}

#[derive(Serialize, Clone)]
pub struct NodeInfo {
    pub id: String,
    pub kind: NodeKind,
    pub status: String,
    pub image: Option<String>,
}

impl Node {
    pub fn info(&self) -> NodeInfo {
        NodeInfo {
            id: self.id.clone(),
            kind: self.kind,
            status: "running".into(),
            image: self.image.clone(),
        }
    }
}

pub fn guest_bin_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("SWING_GUEST_BIN_DIR") {
        let dir = PathBuf::from(dir);
        if has_guest_bins(&dir) {
            return Some(dir);
        }
    }
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?.join("guest");
    has_guest_bins(&dir).then_some(dir)
}

fn has_guest_bins(dir: &Path) -> bool {
    dir.join("swing-supervisor").is_file() && dir.join("swing-executor").is_file()
}

pub async fn boot_virtual_node(data_dir: &Path, image: &str) -> Result<Node> {
    // The API reports the image as a store path inside the container. Translate
    // it to the host-side base store.
    let translated;
    let image_path: &Path = if image.starts_with("/nix/store/") {
        translated = data_dir.join(image.trim_start_matches('/'));
        &translated
    } else {
        Path::new(image)
    };
    let (disk, backing_format) =
        find_image(image_path).with_context(|| format!("no disk image found at {image}"))?;

    let id = uuid::Uuid::new_v4().to_string();
    let dir = data_dir.join("vms").join(&id);
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let overlay = dir.join("disk.qcow2");
    let log = dir.join("serial.log");
    let (host_stream, qemu_stream) =
        tokio::net::UnixStream::pair().context("creating the QEMU chardev socketpair")?;

    let status = Command::new("qemu-img")
        .arg("create")
        .arg("-f")
        .arg("qcow2")
        .arg("-b")
        .arg(&disk)
        .arg("-F")
        .arg(backing_format)
        .arg(&overlay)
        .status()
        .await
        .context("running qemu-img")?;
    if !status.success() {
        bail!("qemu-img failed to create the overlay disk");
    }

    let kvm = Path::new("/dev/kvm").exists();
    // The repart image is EFI/UKI and needs OVMF. Keep a per-VM NVRAM copy so
    // boot entries do not leak between VMs.
    let firmware = if backing_format == "raw" {
        let (code, vars) =
            find_ovmf().context("OVMF firmware is required for the EFI image but was not found")?;
        let vars_copy = dir.join("OVMF_VARS.fd");
        std::fs::copy(&vars, &vars_copy).with_context(|| format!("copying {}", vars.display()))?;
        Some((code, vars_copy))
    } else {
        None
    };

    let mut cmd = Command::new("qemu-system-x86_64");
    cmd.args(qemu_args(&overlay, &log, kvm, firmware.as_ref(), 3));
    // Keep QEMU's own diagnostics out of the host terminal; the guest console
    // is already written to serial.log.
    let qemu_log = dir.join("qemu.log");
    let qemu_out = std::fs::File::create(&qemu_log)?;
    let qemu_err = qemu_out.try_clone()?;
    cmd.stdout(Stdio::from(qemu_out))
        .stderr(Stdio::from(qemu_err));

    // Hand QEMU the chardev as fd 3 instead of a filesystem socket.
    use std::os::unix::io::AsRawFd;
    let qemu_fd = qemu_stream.as_raw_fd();
    swing_channel::fd::pass_as_3(&mut cmd, qemu_fd);
    cmd.kill_on_drop(true);

    let child = cmd.spawn().context("starting qemu")?;
    drop(qemu_stream);

    // Do not send the protocol handshake until the guest supervisor has opened
    // the virtio port. QEMU does not buffer data written to a virtio-serial
    // chardev before the guest opens the port, so an early Hello would be lost.
    let marker_deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(text) = tokio::fs::read_to_string(&log).await {
            if text.contains("serial channel open") || text.contains("serving virtio-serial") {
                break;
            }
        }
        if tokio::time::Instant::now() > marker_deadline {
            // Images built before console logging was enabled still work: give
            // the guest time to come up, then attempt the handshake anyway.
            tracing::warn!("guest supervisor readiness marker not seen; attempting handshake");
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let client = match tokio::time::timeout(
        Duration::from_secs(60),
        Client::connect_stream(host_stream),
    )
    .await
    {
        Ok(Ok(client)) => client,
        Ok(Err(e)) => {
            let hint = if e.to_string().contains("version_mismatch") {
                "VM image is incompatible with this swing build; rebuild the image with the current guest binaries"
            } else {
                "guest supervisor handshake failed"
            };
            tracing::warn!(
                "{hint}: {e:#} (image: {image}; serial log: {})",
                log.display()
            );
            return Err(e).with_context(|| {
                format!("{hint} (image: {image}; serial log: {})", log.display())
            });
        }
        Err(_) => bail!(
            "timed out waiting for the guest supervisor handshake (serial log: {})",
            log.display()
        ),
    };

    Ok(Node {
        id,
        kind: NodeKind::Virtual,
        image: Some(image.to_string()),
        client,
        vm: Some(Vm { child, dir }),
    })
}

fn qemu_args(
    overlay: &Path,
    log: &Path,
    kvm: bool,
    firmware: Option<&(PathBuf, PathBuf)>,
    chardev_fd: i32,
) -> Vec<String> {
    vec![
        "-nodefaults".into(),
        "-sandbox".into(),
        "on,obsolete=deny,elevateprivileges=deny,spawn=deny,resourcecontrol=deny".into(),
        "-machine".into(),
        if kvm { "pc,accel=kvm" } else { "pc" }.into(),
        "-cpu".into(),
        if kvm { "host" } else { "max" }.into(),
        "-m".into(),
        "2048".into(),
        "-smp".into(),
        "2".into(),
        "-drive".into(),
        format!("file={},if=virtio,format=qcow2", overlay.display()),
        "-chardev".into(),
        format!("socket,id=swing,fd={chardev_fd}"),
        "-device".into(),
        "virtio-serial-pci".into(),
        "-device".into(),
        "virtserialport,chardev=swing,name=swing.control".into(),
        // No NIC: all host communication goes over virtio-serial.
        "-nic".into(),
        "none".into(),
        "-display".into(),
        "none".into(),
        "-monitor".into(),
        "none".into(),
        "-serial".into(),
        format!("file:{}", log.display()),
        "-no-reboot".into(),
    ]
    .into_iter()
    .chain(firmware.into_iter().flat_map(|(code, vars)| {
        [
            "-drive".to_string(),
            format!("if=pflash,format=raw,readonly=on,file={}", code.display()),
            "-drive".to_string(),
            format!("if=pflash,format=raw,file={}", vars.display()),
        ]
    }))
    .collect()
}

fn image_format(path: &Path) -> Option<&'static str> {
    match path.extension().and_then(|e| e.to_str()) {
        Some("qcow2") => Some("qcow2"),
        Some("raw") => Some("raw"),
        _ => None,
    }
}

fn find_image(path: &Path) -> Result<(PathBuf, &'static str)> {
    if let Some(format) = image_format(path) {
        if path.is_file() {
            return Ok((path.to_path_buf(), format));
        }
    }
    if path.is_dir() {
        let mut candidates: Vec<(PathBuf, &'static str)> = Vec::new();
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            let p = entry.path();
            if let Some(format) = image_format(&p) {
                candidates.push((p, format));
            }
        }
        // Prefer the repart raw image over an older qcow2.
        candidates.sort_by_key(|(_, format)| if *format == "raw" { 0 } else { 1 });
        if let Some(found) = candidates.into_iter().next() {
            return Ok(found);
        }
    }
    bail!("{} does not contain a .raw or .qcow2 file", path.display())
}

fn find_ovmf() -> Option<(PathBuf, PathBuf)> {
    for (code, vars) in [
        (
            "/usr/share/OVMF/OVMF_CODE_4M.fd",
            "/usr/share/OVMF/OVMF_VARS_4M.fd",
        ),
        (
            "/usr/share/edk2/x64/OVMF_CODE.fd",
            "/usr/share/edk2/x64/OVMF_VARS.fd",
        ),
        (
            "/usr/share/OVMF/OVMF_CODE.fd",
            "/usr/share/OVMF/OVMF_VARS.fd",
        ),
    ] {
        if Path::new(code).is_file() && Path::new(vars).is_file() {
            return Some((PathBuf::from(code), PathBuf::from(vars)));
        }
    }
    None
}

pub async fn build_disk_image(
    client: &Client,
    data_dir: &Path,
    guest_bin: &Path,
) -> Result<String> {
    let guest_version = guest_protocol_version(guest_bin)?;
    if guest_version != swing_core::VERSION {
        bail!(
            "guest binaries report protocol {guest_version}, but this swing build uses {}; \
             run scripts/build-guest-bin.sh and rebuild the image",
            swing_core::VERSION
        );
    }

    let images = data_dir.join("images");
    std::fs::create_dir_all(&images)?;
    let fingerprint = image_fingerprint(guest_bin)?;
    let cache = images.join(format!("{fingerprint}.path"));
    if let Some(path) = read_cached_disk_image(data_dir, &cache) {
        tracing::info!(image = %path, "reusing cached image");
        return Ok(path);
    }

    let id = uuid::Uuid::new_v4().to_string();
    let workspace = data_dir.join("workspaces").join(format!("build-{id}"));
    let bin = workspace.join("bin");
    std::fs::create_dir_all(&bin)?;
    for name in ["swing-supervisor", "swing-executor"] {
        std::fs::copy(guest_bin.join(name), bin.join(name))
            .with_context(|| format!("copying guest binary {name}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o755))?;
        }
    }
    std::fs::write(workspace.join("default.nix"), DISK_IMAGE_NIX)?;

    let spec = ContainerSpec {
        name: "image-build".into(),
        network: Network::Unrestricted,
        workspace: Some(workspace.to_string_lossy().to_string()),
        rootfs: None,
        env: Vec::new(),
        limits: Default::default(),
        internal: true,
    };

    let created = client
        .request(&Request::CreateContainer(spec))
        .await
        .context("creating the image build container")?;
    let container = match created {
        CoreResponse::Container(info) => info.id,
        other => bail!("unexpected create response {other:?}"),
    };

    let result = build_in_container(client, &container).await;
    let _ = client
        .request(&Request::DestroyContainer {
            container: container.clone(),
        })
        .await;
    let _ = std::fs::remove_dir_all(&workspace);
    let path = result?;
    if let Err(e) = std::fs::write(&cache, format!("{path}\n")) {
        tracing::warn!("could not write image cache {}: {e}", cache.display());
    }
    Ok(path)
}

pub fn cached_disk_image(data_dir: &Path, guest_bin: &Path) -> Option<String> {
    if guest_protocol_version(guest_bin).ok()? != swing_core::VERSION {
        return None;
    }
    let fingerprint = image_fingerprint(guest_bin).ok()?;
    let cache = data_dir.join("images").join(format!("{fingerprint}.path"));
    read_cached_disk_image(data_dir, &cache)
}

fn guest_protocol_version(guest_bin: &Path) -> Result<u16> {
    let output = std::process::Command::new(guest_bin.join("swing-supervisor"))
        .arg("--protocol-version")
        .output()
        .with_context(|| {
            format!(
                "running {}/swing-supervisor --protocol-version",
                guest_bin.display()
            )
        })?;
    if !output.status.success() {
        bail!(
            "{} --protocol-version failed with {}",
            guest_bin.join("swing-supervisor").display(),
            output.status
        );
    }
    let text = String::from_utf8(output.stdout).context("protocol version was not UTF-8")?;
    text.trim()
        .parse()
        .context("parsing the guest protocol version")
}

fn image_fingerprint(guest_bin: &Path) -> Result<String> {
    let mut hasher = Sha256::new();
    hasher.update(b"swing-image-cache-v1\0");
    hasher.update(swing_core::VERSION.to_be_bytes());
    hasher.update(DISK_IMAGE_NIX.as_bytes());
    for name in ["swing-supervisor", "swing-executor"] {
        let bytes = std::fs::read(guest_bin.join(name))
            .with_context(|| format!("reading guest binary {name}"))?;
        hasher.update((bytes.len() as u64).to_be_bytes());
        hasher.update(&bytes);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn read_cached_disk_image(data_dir: &Path, cache: &Path) -> Option<String> {
    let path = std::fs::read_to_string(cache).ok()?.trim().to_string();
    if !path.starts_with("/nix/store/") {
        return None;
    }
    let host = data_dir.join(path.trim_start_matches('/'));
    host.join("swing.raw").is_file().then_some(path)
}

async fn build_in_container(client: &Client, container: &str) -> Result<String> {
    let request = Request::Exec {
        container: container.to_string(),
        exec: ExecRequest {
            argv: vec![
                "sh".into(),
                "-c".into(),
                "nix build -f /workspace/default.nix --no-link --print-out-paths".into(),
            ],
            cwd: None,
            env: Vec::new(),
            timeout_ms: None,
            pty: false,
            size: None,
        },
    };

    let stream = crate::supervisor_client::exec(client, request);
    pin_mut!(stream);
    let mut output = Vec::new();
    while let Some(chunk) = stream.next().await {
        output.extend_from_slice(&chunk?);
    }
    let text = String::from_utf8_lossy(&output);
    let hint = if text.contains("Could not resolve hostname") || text.contains("unable to download")
    {
        "image build could not fetch inputs; check network and DNS"
    } else {
        "image build produced no store path"
    };
    let path = text
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| line.starts_with("/nix/store/"))
        .with_context(|| format!("{hint}:\n{text}"))?
        .to_string();

    match client
        .request(&Request::Promote {
            container: container.to_string(),
            paths: vec![path.clone()],
            allow_existing: true,
        })
        .await?
    {
        CoreResponse::Promoted { .. } => Ok(path),
        other => bail!("unexpected promote response {other:?}"),
    }
}

const DISK_IMAGE_NIX: &str = r#"
let
  # Pinned 2026-12-03: nixos-25.11 tip b6018f87da91d19d0ab4cf979885689b469cdd41.
  nixpkgs = builtins.fetchTarball {
    url = "https://github.com/NixOS/nixpkgs/archive/b6018f87da91d19d0ab4cf979885689b469cdd41.tar.gz";
    sha256 = "0ln4yw7z3g9lb0x081hc0pd2j1wsx2qqf6bgmwwvdbkcl4bcy1dp";
  };
  pkgs = import nixpkgs { system = "x86_64-linux"; };
  swing = pkgs.runCommand "swing-guest" { } ''
    mkdir -p $out/bin
    install -m755 ${./bin/swing-supervisor} $out/bin/swing-supervisor
    install -m755 ${./bin/swing-executor} $out/bin/swing-executor
  '';
  # Pinned opencode release; patched to the guest's glibc so it runs inside
  # containers without relying on the host FHS.
  opencode = pkgs.runCommand "opencode-2.4.1" {
    src = pkgs.fetchurl {
      url = "https://github.com/anomalyco/opencode/releases/download/v2.4.1/opencode-linux-x64.tar.gz";
      sha256 = "9ddd18e3faf64eaeccf6a0fcbc96a5c7a14520ae5fd5b61e5be51d894f478b47";
    };
    nativeBuildInputs = [ pkgs.patchelf ];
  } ''
    mkdir -p $out/bin
    tar -xzf $src -C $out
    mv $out/opencode $out/bin/opencode
    patchelf --set-interpreter ${pkgs.glibc}/lib/ld-linux-x86-64.so.2 \
      --set-rpath ${pkgs.glibc}/lib $out/bin/opencode
  '';
  system = import (nixpkgs + "/nixos/lib/eval-config.nix") {
    system = "x86_64-linux";
    modules = [
      ({ config, lib, pkgs, modulesPath, ... }:
        let
          nixRegistration = pkgs.closureInfo {
            rootPaths = [ config.system.build.toplevel ];
          };
        in {
        imports = [
          (modulesPath + "/image/repart.nix")
          (modulesPath + "/profiles/qemu-guest.nix")
        ];
        system.stateVersion = "25.11";
        networking.hostName = "swing";
        boot.kernelParams = [ "console=tty0" "console=ttyS0,115200" ];
        boot.loader.grub.enable = false;
        services.getty.autologinUser = "root";
        documentation.enable = false;
        environment.systemPackages = with pkgs; [
          bashInteractive coreutils findutils gnugrep gnused bubblewrap swing nix
          opencode git ripgrep
        ];

        # The harness talks to the host-side model proxy over loopback.
        environment.etc."opencode/opencode.json".text = builtins.toJSON {
          "$schema" = "https://opencode.ai/config.json";
          model = "swing-proxy/deepseek-v4.1-flash";
          providers = {
            swing-proxy = {
              name = "Swing model proxy";
              env = [ "SWING_MODEL_TOKEN" ];
              package = "@opencode/ai/providers/openai-compatible";
              settings = { baseURL = "http://127.0.0.1:18080/v1"; };
              models = { "deepseek-v4.1-flash" = { }; };
            };
          };
        };

        # The daemon owns the store, database, and log, and performs the
        # sandboxed builds. Containers are unprivileged clients.
        nix.settings = {
          sandbox = true;
          trusted-users = [ "root" ];
          allowed-users = [ "*" ];
          experimental-features = [ "nix-command" "flakes" ];
          substituters = lib.mkForce [ ];
          connect-timeout = 5;
        };
        security.allowUserNamespaces = true;
        security.unprivilegedUsernsClone = true;

        # The repart image copies the store closure but not the Nix database.
        # Register it before nix-daemon starts so bundled paths are valid.
        systemd.services.swing-nix-register = {
          description = "Register the Nix store closure";
          before = [ "nix-daemon.service" ];
          requiredBy = [ "nix-daemon.service" ];
          serviceConfig = {
            Type = "oneshot";
            RemainAfterExit = true;
            ExecStartPre = "${pkgs.coreutils}/bin/mkdir -p /nix/var/nix/db /nix/var/nix/log /nix/var/nix/profiles /nix/var/nix/gcroots";
            StandardInput = "file:/nix/var/nix/registration";
            ExecStart = "${config.nix.package}/bin/nix-store --load-db";
          };
        };

        users.groups.swing = { gid = 1000; };
        users.users.swing = {
          isNormalUser = true;
          uid = 1000;
          group = "swing";
        };

        systemd.services.swing-supervisor = {
          description = "Swing supervisor";
          wantedBy = [ "multi-user.target" ];
          after = [ "nix-daemon.service" ];
          wants = [ "nix-daemon.service" ];
          serviceConfig = {
            ExecStart = "${swing}/bin/swing-supervisor --serial /dev/virtio-ports/swing.control --executor ${swing}/bin/swing-executor --data-dir /var/lib/swing";
            Restart = "always";
            RestartSec = 1;
            StandardOutput = "journal+console";
            StandardError = "journal+console";
          };
          path = [ pkgs.bubblewrap pkgs.coreutils pkgs.bash ];
        };

        system.image.id = "swing";
        fileSystems."/" = {
          device = "/dev/disk/by-partlabel/root";
          fsType = "ext4";
        };
        image.repart = {
          name = "swing";
          sectorSize = 512;
          partitions = {
            esp = {
              contents = {
                "/EFI/BOOT/BOOTX64.EFI".source =
                  "${pkgs.systemd}/lib/systemd/boot/efi/systemd-bootx64.efi";
                "/EFI/Linux/${config.system.boot.loader.ukiFile}".source =
                  "${config.system.build.uki}/${config.system.boot.loader.ukiFile}";
              };
              repartConfig = { Type = "esp"; Format = "vfat"; SizeMinBytes = "64M"; };
            };
            root = {
              storePaths = [ config.system.build.toplevel ];
              contents."/nix/var/nix/registration".source = "${nixRegistration}/registration";
              repartConfig = {
                Type = "root";
                Format = "ext4";
                Label = "root";
                SizeMinBytes = "4G";
                SizeMaxBytes = "4G";
              };
            };
          };
        };
      })
    ];
  };
in
system.config.system.build.image
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vm_has_no_network_interface() {
        let args = qemu_args(
            Path::new("/tmp/disk.qcow2"),
            Path::new("/tmp/serial.log"),
            true,
            None,
            3,
        );
        assert!(args.windows(2).any(|w| w == ["-nic", "none"]));
        assert!(!args.iter().any(|a| a == "-netdev"));
        assert!(!args.iter().any(|a| a.contains("virtio-net")));
        assert!(!args.iter().any(|a| a.contains("e1000")));
    }
}
