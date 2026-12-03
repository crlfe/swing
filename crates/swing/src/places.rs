use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use futures::{pin_mut, StreamExt};
use serde::Serialize;
use swing_core::{ContainerSpec, ExecRequest, Network, Request, Response as CoreResponse, Tier};
use tokio::process::{Child, Command};

use crate::supervisor_client::Client;

pub struct Place {
    pub id: String,
    pub tier: Tier,
    pub image: Option<String>,
    pub client: Client,
    pub vm: Option<Vm>,
}

#[allow(dead_code)]
pub struct Vm {
    pub child: Child,
    pub dir: PathBuf,
    pub control_socket: PathBuf,
    pub log: PathBuf,
}

#[derive(Serialize, Clone)]
pub struct PlaceInfo {
    pub id: String,
    pub tier: Tier,
    pub status: String,
    pub image: Option<String>,
}

impl Place {
    pub fn info(&self) -> PlaceInfo {
        PlaceInfo {
            id: self.id.clone(),
            tier: self.tier,
            status: if self.vm.is_some() {
                "running"
            } else {
                "running"
            }
            .to_string(),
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

pub async fn boot_vm(data_dir: &Path, image: &str) -> Result<Place> {
    let image_path = Path::new(image);
    let disk =
        find_qcow2(image_path).with_context(|| format!("no qcow2 image found at {image}"))?;

    let id = uuid::Uuid::new_v4().to_string();
    let dir = data_dir.join("vms").join(&id);
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let overlay = dir.join("disk.qcow2");
    let control_socket = dir.join("control.sock");
    let log = dir.join("serial.log");

    let status = Command::new("qemu-img")
        .arg("create")
        .arg("-f")
        .arg("qcow2")
        .arg("-b")
        .arg(&disk)
        .arg("-F")
        .arg("qcow2")
        .arg(&overlay)
        .status()
        .await
        .context("running qemu-img")?;
    if !status.success() {
        bail!("qemu-img failed to create the overlay disk");
    }

    let kvm = Path::new("/dev/kvm").exists();
    let mut cmd = Command::new("qemu-system-x86_64");
    cmd.args(qemu_args(&overlay, &control_socket, &log, kvm))
        .kill_on_drop(true);

    let child = cmd.spawn().context("starting qemu")?;

    // QEMU creates the listening socket quickly; the guest may take longer to
    // open the virtio port, so the handshake below is what actually waits.
    for _ in 0..200 {
        if control_socket.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    if !control_socket.exists() {
        bail!("qemu did not create the control socket");
    }

    let client = match tokio::time::timeout(
        Duration::from_secs(180),
        Client::connect(&control_socket),
    )
    .await
    {
        Ok(Ok(client)) => client,
        Ok(Err(e)) => {
            let _ = std::fs::read_to_string(&log).map(|s| {
                tracing::warn!(serial = %s, "guest serial log");
            });
            return Err(e);
        }
        Err(_) => bail!("timed out waiting for the guest supervisor"),
    };

    Ok(Place {
        id,
        tier: Tier::VmContainer,
        image: Some(image.to_string()),
        client,
        vm: Some(Vm {
            child,
            dir,
            control_socket,
            log,
        }),
    })
}

fn qemu_args(overlay: &Path, control: &Path, log: &Path, kvm: bool) -> Vec<String> {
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
        format!(
            "socket,id=swing,path={},server=on,wait=off",
            control.display()
        ),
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
}

fn find_qcow2(path: &Path) -> Result<PathBuf> {
    if path.is_file() && path.extension().map(|e| e == "qcow2").unwrap_or(false) {
        return Ok(path.to_path_buf());
    }
    if path.is_dir() {
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            let p = entry.path();
            if p.extension().map(|e| e == "qcow2").unwrap_or(false) {
                return Ok(p);
            }
        }
    }
    bail!("{} does not contain a .qcow2 file", path.display())
}

pub async fn build_image(client: &Client, data_dir: &Path, guest_bin: &Path) -> Result<String> {
    let id = uuid::Uuid::new_v4().to_string();
    let workspace = data_dir.join("builds").join(&id);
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
    std::fs::write(workspace.join("default.nix"), IMAGE_NIX)?;

    let spec = ContainerSpec {
        name: "image-build".into(),
        tier: Tier::Container,
        network: Network::Unrestricted,
        workspace: Some(workspace.to_string_lossy().to_string()),
        rootfs: None,
        // The image builder runs an inner VM and needs devices that the Nix
        // sandbox does not provide; this is a trusted build of our own image.
        env: vec![("SWING_NO_SANDBOX".into(), "1".into())],
        limits: Default::default(),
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
    result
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
        },
    };

    let stream = client.exec(request);
    pin_mut!(stream);
    let mut output = Vec::new();
    while let Some(chunk) = stream.next().await {
        output.extend_from_slice(&chunk?);
    }
    let text = String::from_utf8_lossy(&output);
    let path = text
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| line.starts_with("/nix/store/"))
        .with_context(|| format!("image build produced no store path:\n{text}"))?
        .to_string();

    match client
        .request(&Request::Promote {
            container: container.to_string(),
            paths: vec![path.clone()],
        })
        .await?
    {
        CoreResponse::Promoted { .. } => Ok(path),
        other => bail!("unexpected promote response {other:?}"),
    }
}

const IMAGE_NIX: &str = r#"
let
  nixpkgs = builtins.fetchTarball "https://github.com/NixOS/nixpkgs/archive/refs/heads/nixos-25.11.tar.gz";
  pkgs = import nixpkgs { system = "x86_64-linux"; };
  swing = pkgs.runCommand "swing-guest" { } ''
    mkdir -p $out/bin
    install -m755 ${./bin/swing-supervisor} $out/bin/swing-supervisor
    install -m755 ${./bin/swing-executor} $out/bin/swing-executor
  '';
  system = import (nixpkgs + "/nixos/lib/eval-config.nix") {
    system = "x86_64-linux";
    modules = [
      ({ lib, pkgs, modulesPath, ... }: {
        imports = [ (modulesPath + "/profiles/qemu-guest.nix") ];
        system.stateVersion = "25.11";
        networking.hostName = "swing";
        boot.kernelParams = [ "console=ttyS0,115200" "console=tty0" ];
        services.getty.autologinUser = "root";
        documentation.enable = false;
        environment.systemPackages = with pkgs; [
          bashInteractive coreutils findutils gnugrep gnused bubblewrap swing nix
        ];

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
          };
          path = [ pkgs.bubblewrap pkgs.coreutils pkgs.bash ];
        };
        virtualisation.diskSize = 2048;
      })
    ];
  };
in
system.config.system.build.images.qemu
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vm_has_no_network_interface() {
        let args = qemu_args(
            Path::new("/tmp/disk.qcow2"),
            Path::new("/tmp/control.sock"),
            Path::new("/tmp/serial.log"),
            true,
        );
        assert!(args.windows(2).any(|w| w == ["-nic", "none"]));
        assert!(!args.iter().any(|a| a == "-netdev"));
        assert!(!args.iter().any(|a| a.contains("virtio-net")));
        assert!(!args.iter().any(|a| a.contains("e1000")));
    }
}
