use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use tracing::info;

/// Pinned official Nix binary release.
pub const NIX_VERSION: &str = "2.36.0";
pub const NIX_SHA256: &str = "c4d1aed088f62aa729823cffa3269e880de6ce6102fecb8909f2821eedb2f2eb";
pub const NIX_ARCH: &str = "x86_64-linux";

pub fn release_url() -> String {
    std::env::var("SWING_NIX_URL").unwrap_or_else(|_| {
        format!(
            "https://releases.nixos.org/nix/nix-{NIX_VERSION}/nix-{NIX_VERSION}-{NIX_ARCH}.tar.xz"
        )
    })
}

fn expected_sha256() -> String {
    std::env::var("SWING_NIX_SHA256").unwrap_or_else(|_| NIX_SHA256.to_string())
}

/// The layout of a Swing-managed Nix tree, mounted at `/nix` in containers.
#[derive(Clone, Debug)]
pub struct Layout {
    root: PathBuf,
}

impl Layout {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn store(&self) -> PathBuf {
        self.root.join("store")
    }

    pub fn var(&self) -> PathBuf {
        self.root.join("var")
    }

    pub fn conf(&self) -> PathBuf {
        self.root.join("conf")
    }

    pub fn db(&self) -> PathBuf {
        self.root.join("var/nix/db")
    }

    pub fn ensure(&self) -> Result<()> {
        for dir in [
            self.store(),
            self.root.join("var/nix/db"),
            self.root.join("var/nix/log"),
            self.root.join("var/nix/profiles"),
            self.root.join("var/nix/gcroots"),
            self.root.join("var/nix/temproots"),
            self.conf(),
        ] {
            std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        Ok(())
    }

    pub fn is_bootstrapped(&self) -> bool {
        self.nix().is_some() && self.db().is_dir()
    }

    /// The `nix` binary inside the store, if present.
    pub fn nix(&self) -> Option<PathBuf> {
        let store = self.store();
        let entries = std::fs::read_dir(&store).ok()?;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.ends_with(&format!("-nix-{NIX_VERSION}")) {
                continue;
            }
            let bin = entry.path().join("bin/nix");
            if bin.is_file() {
                return Some(bin);
            }
        }
        None
    }

    pub fn nix_store(&self) -> Option<PathBuf> {
        self.nix().map(|p| p.with_file_name("nix-store"))
    }

    pub fn cacert(&self) -> Option<PathBuf> {
        let entries = std::fs::read_dir(self.store()).ok()?;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.contains("-nss-cacert-") {
                continue;
            }
            for candidate in [
                entry.path().join("etc/ssl/certs/ca-bundle.crt"),
                entry.path().join("etc/ssl/certs/ca-certificates.crt"),
            ] {
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        None
    }

    /// Translate a host path inside the store to its `/nix/...` container path.
    pub fn container_path(&self, host: &Path) -> Result<String> {
        let rel = host
            .strip_prefix(&self.root)
            .with_context(|| format!("{} is not inside {}", host.display(), self.root.display()))?;
        Ok(format!("/nix/{}", rel.display()))
    }

    pub fn count_paths(&self) -> u64 {
        std::fs::read_dir(self.store())
            .map(|rd| rd.flatten().count() as u64)
            .unwrap_or(0)
    }
}

/// Download (unless cached), verify, and extract the official Nix tarball into
/// the base store. Does not register the store database; the caller runs
/// `nix-store --load-db` inside a sandbox.
pub async fn download_and_extract(layout: &Layout, cache: &Path, force: bool) -> Result<PathBuf> {
    layout.ensure()?;
    std::fs::create_dir_all(cache)
        .with_context(|| format!("creating cache {}", cache.display()))?;

    let tarball = cache.join(format!("nix-{NIX_VERSION}-{NIX_ARCH}.tar.xz"));
    let expected = expected_sha256();

    let need_download = force || !tarball.is_file();
    if need_download {
        let url = release_url();
        info!(%url, "downloading Nix");
        let dest = tarball.clone();
        let url_clone = url.clone();
        tokio::task::spawn_blocking(move || download(&url_clone, &dest))
            .await
            .context("download task panicked")??;
    }

    let actual = sha256_file(&tarball)?;
    if actual != expected {
        let _ = std::fs::remove_file(&tarball);
        bail!("Nix tarball checksum mismatch: expected {expected}, got {actual}");
    }

    let extracted = extract(&tarball, cache, layout)?;
    let reginfo = extracted
        .join(".reginfo")
        .canonicalize()
        .context(".reginfo missing from Nix tarball")?;

    Ok(reginfo)
}

fn download(url: &str, dest: &Path) -> Result<()> {
    let tmp = dest.with_extension("part");
    let response = ureq::get(url)
        .timeout(std::time::Duration::from_secs(120))
        .call()
        .with_context(|| format!("downloading {url}"))?;
    let mut reader = response.into_reader();
    let mut file =
        std::fs::File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
    std::io::copy(&mut reader, &mut file).context("writing tarball")?;
    drop(file);
    std::fs::rename(&tmp, dest).context("moving tarball into place")?;
    Ok(())
}

fn extract(tarball: &Path, cache: &Path, layout: &Layout) -> Result<PathBuf> {
    let tmp = cache.join("extract");
    if tmp.exists() {
        std::fs::remove_dir_all(&tmp).ok();
    }
    std::fs::create_dir_all(&tmp)?;

    let status = std::process::Command::new("tar")
        .arg("-xJf")
        .arg(tarball)
        .arg("-C")
        .arg(&tmp)
        .status()
        .context("running tar")?;
    if !status.success() {
        bail!("tar failed to extract {}", tarball.display());
    }

    let dir = std::fs::read_dir(&tmp)?
        .flatten()
        .map(|e| e.path())
        .find(|p| p.is_dir())
        .context("tarball contained no directory")?;

    let src_store = dir.join("store");
    let status = std::process::Command::new("cp")
        .arg("-a")
        .arg("--update=none")
        .arg(format!("{}/.", src_store.display()))
        .arg(layout.store())
        .status()
        .context("running cp")?;
    if !status.success() {
        bail!("failed to copy Nix store into {}", layout.store().display());
    }

    Ok(dir)
}

/// Create a per-container copy-on-write-ish store.
///
/// Store paths are immutable, so hardlinking them is safe. The database is
/// copied because Nix writes to it in place. This avoids requiring overlayfs
/// or mount privileges inside the sandbox.
pub async fn materialize_session(base: &Layout, session: &Layout) -> Result<()> {
    session.ensure()?;
    let status = tokio::process::Command::new("cp")
        .arg("-al")
        .arg(format!("{}/.", base.store().display()))
        .arg(session.store())
        .status()
        .await
        .context("running cp -al for the session store")?;
    if !status.success() {
        bail!("failed to hardlink the base store into the session");
    }

    let status = tokio::process::Command::new("cp")
        .arg("-a")
        .arg(format!("{}/.", base.var().display()))
        .arg(session.var())
        .status()
        .await
        .context("running cp -a for the session database")?;
    if !status.success() {
        bail!("failed to copy the base store database into the session");
    }
    Ok(())
}

/// Validate paths for promotion. P1 rejects replacing an existing base path.
/// Validate promotion inputs and return the paths that still need importing.
/// With `allow_existing`, paths already present in the base are skipped
/// instead of rejected.
pub fn validate_promote_paths(
    base: &Layout,
    paths: &[String],
    allow_existing: bool,
) -> Result<Vec<String>> {
    if paths.is_empty() {
        bail!("no paths given");
    }
    let mut to_promote = Vec::new();
    for path in paths {
        let Some(name) = path.strip_prefix("/nix/store/") else {
            bail!("not a store path: {path}");
        };
        if name.is_empty() || name.contains('/') || name.contains("..") {
            bail!("invalid store path: {path}");
        }
        if base.store().join(name).exists() {
            if allow_existing {
                continue;
            }
            bail!("store path already exists in the base: {path}");
        }
        to_promote.push(path.clone());
    }
    Ok(to_promote)
}

pub fn sha256_file(path: &Path) -> Result<String> {
    let mut file =
        std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// Run a process and collect stdout, for the small Nix helper invocations.
pub async fn run_capture(
    mut cmd: tokio::process::Command,
    stdin: Option<Vec<u8>>,
) -> Result<Vec<u8>> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().context("spawning helper")?;
    let mut child_stdin = child.stdin.take();
    let mut child_stdout = child.stdout.take().context("no stdout")?;
    let mut child_stderr = child.stderr.take().context("no stderr")?;

    // Drain stdout and stderr while stdin is being written. Nix writes
    // progress to stderr for every path; writing the whole input first can
    // fill both pipes and deadlock.
    let writer = tokio::spawn(async move {
        if let Some(mut pipe) = child_stdin.take() {
            if let Some(data) = stdin {
                let _ = pipe.write_all(&data).await;
            }
            let _ = pipe.shutdown().await;
        }
    });
    let out_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        child_stdout.read_to_end(&mut buf).await?;
        Ok::<_, std::io::Error>(buf)
    });
    let err_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        child_stderr.read_to_end(&mut buf).await?;
        Ok::<_, std::io::Error>(buf)
    });

    let status = child.wait().await.context("waiting for helper")?;
    let _ = writer.await;
    let stdout = out_task.await.context("stdout task")??;
    let stderr = err_task.await.context("stderr task")??;
    if !status.success() {
        bail!("helper failed: {}", String::from_utf8_lossy(&stderr).trim());
    }
    Ok(stdout)
}
