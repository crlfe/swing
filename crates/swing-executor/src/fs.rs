use std::io::{self, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use rustix::fs::{
    fstat, mkdirat, openat2, renameat, statat, unlinkat, AtFlags, FileType as RxFileType, Mode,
    OFlags, ResolveFlags, Stat,
};
use rustix::io::Errno;
use swing_core::{DirEntry, FileKind, FileStat, FsOp, FsResult};

/// A filesystem root that refuses to escape itself.
///
/// Paths are relative and are resolved with `openat2(RESOLVE_BENEATH)` against
/// an open handle to the root. Absolute paths, `..` components, and symlinks
/// that leave the root are rejected, and operations are performed on the
/// already-opened descriptor rather than on a path string, so a concurrent
/// rename or symlink swap cannot redirect them outside the root.
#[derive(Clone, Debug)]
pub struct SafeRoot {
    root: PathBuf,
    root_fd: Arc<std::fs::File>,
}

#[derive(Debug, thiserror::Error)]
pub enum FsError {
    #[error("path escapes the workspace")]
    Escape,
    #[error("path is invalid: {0}")]
    Invalid(String),
    #[error("io error: {0}")]
    Io(#[from] io::Error),
}

pub type Result<T> = std::result::Result<T, FsError>;

impl FsError {
    pub fn code(&self) -> &'static str {
        match self {
            FsError::Escape => "escape",
            FsError::Invalid(_) => "invalid",
            FsError::Io(e) => match e.kind() {
                io::ErrorKind::NotFound => "not_found",
                io::ErrorKind::PermissionDenied => "not_permitted",
                io::ErrorKind::AlreadyExists => "already_exists",
                _ => "io",
            },
        }
    }
}

impl From<Errno> for FsError {
    fn from(e: Errno) -> Self {
        FsError::Io(io::Error::from(e))
    }
}

/// Map a failed `openat2` resolution to a stable error. `RESOLVE_BENEATH`
/// reports escapes as `EXDEV`, and magic links are rejected with `ELOOP`.
fn resolve_err(e: Errno) -> FsError {
    match e {
        Errno::XDEV | Errno::LOOP => FsError::Escape,
        other => FsError::Io(io::Error::from(other)),
    }
}

impl SafeRoot {
    pub fn new(root: impl Into<PathBuf>) -> io::Result<Self> {
        let root = std::fs::canonicalize(root.into())?;
        let root_fd = Arc::new(std::fs::File::open(&root)?);
        Ok(Self { root, root_fd })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Resolve an existing directory, for use as a working directory.
    pub async fn dir(&self, path: &str) -> Result<PathBuf> {
        let p = self.resolve(path).await?;
        let meta = tokio::fs::metadata(&p).await?;
        if !meta.is_dir() {
            return Err(FsError::Invalid("not a directory".into()));
        }
        Ok(p)
    }

    /// Normalize a client path into a purely relative path.
    fn relative(&self, path: &str) -> Result<PathBuf> {
        let p = Path::new(path);
        let mut clean = PathBuf::new();
        for comp in p.components() {
            match comp {
                Component::Normal(c) => clean.push(c),
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(FsError::Escape)
                }
            }
        }
        Ok(clean)
    }

    /// Kept for `dir()`; filesystem operations below never resolve a path and
    /// then use it again, so they are not subject to this check/use race.
    async fn resolve(&self, path: &str) -> Result<PathBuf> {
        let rel = self.relative(path)?;
        let joined = self.root.join(rel);
        let canon = tokio::fs::canonicalize(&joined).await?;
        if !canon.starts_with(&self.root) {
            return Err(FsError::Escape);
        }
        Ok(canon)
    }

    fn open_beneath(&self, rel: &Path, flags: OFlags, mode: Mode) -> Result<OwnedFd> {
        let path = if rel.as_os_str().is_empty() {
            Path::new(".")
        } else {
            rel
        };
        openat2(
            self.root_fd.as_fd(),
            path,
            flags | OFlags::CLOEXEC,
            mode,
            ResolveFlags::BENEATH | ResolveFlags::NO_MAGICLINKS,
        )
        .map_err(resolve_err)
    }

    fn open_dir_beneath(&self, rel: &Path) -> Result<OwnedFd> {
        self.open_beneath(rel, OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty())
    }

    pub async fn apply(&self, op: FsOp) -> Result<FsResult> {
        let root = self.clone();
        tokio::task::spawn_blocking(move || root.apply_sync(op))
            .await
            .map_err(|e| FsError::Io(io::Error::other(e)))?
    }

    fn apply_sync(&self, op: FsOp) -> Result<FsResult> {
        match op {
            FsOp::List { path } => self.list(&path),
            FsOp::Stat { path } => self.stat(&path),
            FsOp::Read { path } => self.read(&path),
            FsOp::Write { path, data } => self.write(&path, &data),
            FsOp::Mkdir { path } => self.mkdir(&path),
            FsOp::Rename { from, to } => self.rename(&from, &to),
            FsOp::Remove { path } => self.remove(&path),
        }
    }

    fn list(&self, path: &str) -> Result<FsResult> {
        let rel = self.relative(path)?;
        let dir_fd = self.open_dir_beneath(&rel)?;
        let mut dir = rustix::fs::Dir::read_from(dir_fd.as_fd())?;
        let mut entries = Vec::new();
        while let Some(entry) = dir.read() {
            let entry = entry?;
            let raw_name = entry.file_name();
            let name = raw_name.to_string_lossy().to_string();
            if name == "." || name == ".." {
                continue;
            }
            // Do not follow links when reporting metadata; a link to an
            // outside file is still just a link in the workspace.
            let stat = match statat(dir_fd.as_fd(), raw_name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => stat,
                Err(_) => continue,
            };
            let kind = kind_from_mode(stat.st_mode);
            entries.push(DirEntry {
                name,
                kind,
                size: if kind == FileKind::File {
                    stat.st_size.max(0) as u64
                } else {
                    0
                },
            });
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(FsResult::Dir(entries))
    }

    fn stat(&self, path: &str) -> Result<FsResult> {
        let rel = self.relative(path)?;
        let stat = if rel.as_os_str().is_empty() {
            fstat(self.root_fd.as_fd())?
        } else {
            let (parent_rel, name) = split_parent(&rel)?;
            let parent = self.open_dir_beneath(&parent_rel)?;
            statat(parent.as_fd(), &name, AtFlags::SYMLINK_NOFOLLOW)?
        };
        let kind = kind_from_mode(stat.st_mode);
        Ok(FsResult::Stat(FileStat {
            name: rel
                .file_name()
                .or_else(|| self.root.file_name())
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default(),
            kind,
            size: stat.st_size.max(0) as u64,
            mode: stat.st_mode,
            modified_ms: modified_ms(&stat),
        }))
    }

    fn read(&self, path: &str) -> Result<FsResult> {
        const MAX_READ: u64 = 4 * 1024 * 1024;

        let rel = self.relative(path)?;
        let fd = self.open_beneath(&rel, OFlags::RDONLY, Mode::empty())?;
        let mut file = std::fs::File::from(fd);
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(FsError::Invalid("not a regular file".into()));
        }
        if meta.len() > MAX_READ {
            return Err(FsError::Invalid(format!(
                "file is {} bytes; maximum inline read is {MAX_READ}",
                meta.len()
            )));
        }
        // The file can grow after the metadata check; read through a bound
        // rather than trusting the earlier length.
        let mut buf = Vec::with_capacity(meta.len() as usize);
        let read = std::io::Read::by_ref(&mut file)
            .take(MAX_READ + 1)
            .read_to_end(&mut buf)?;
        if read as u64 > MAX_READ {
            return Err(FsError::Invalid(format!(
                "file grew beyond the {MAX_READ}-byte inline read limit"
            )));
        }
        Ok(FsResult::Read(buf))
    }

    fn write(&self, path: &str, data: &[u8]) -> Result<FsResult> {
        let rel = self.relative(path)?;
        // O_NOFOLLOW only applies to the final component. Intermediate
        // symlinks are still constrained by RESOLVE_BENEATH.
        let fd = self.open_beneath(
            &rel,
            OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC | OFlags::NOFOLLOW,
            Mode::from(0o666),
        )?;
        let mut file = std::fs::File::from(fd);
        file.write_all(data)?;
        Ok(FsResult::Written {
            bytes: data.len() as u64,
        })
    }

    fn mkdir(&self, path: &str) -> Result<FsResult> {
        let rel = self.relative(path)?;
        if rel.as_os_str().is_empty() {
            return Err(FsError::Invalid("empty path".into()));
        }
        let mut current = PathBuf::new();
        for comp in rel.components() {
            current.push(comp);
            match self.open_dir_beneath(&current) {
                Ok(_) => continue,
                Err(e) if is_not_found(&e) => {
                    let (parent_rel, name) = split_parent(&current)?;
                    let parent = self.open_dir_beneath(&parent_rel)?;
                    match mkdirat(parent.as_fd(), &name, Mode::from(0o777)) {
                        Ok(()) => {}
                        // Another actor created it between the lookup and the
                        // mkdir; that is fine.
                        Err(Errno::EXIST) => {}
                        Err(e) => return Err(e.into()),
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Ok(FsResult::Ok)
    }

    fn rename(&self, from: &str, to: &str) -> Result<FsResult> {
        let from_rel = self.relative(from)?;
        let to_rel = self.relative(to)?;
        if from_rel.as_os_str().is_empty() || to_rel.as_os_str().is_empty() {
            return Err(FsError::Escape);
        }
        let (from_parent_rel, from_name) = split_parent(&from_rel)?;
        let (to_parent_rel, to_name) = split_parent(&to_rel)?;
        let from_parent = self.open_dir_beneath(&from_parent_rel)?;
        let to_parent = self.open_dir_beneath(&to_parent_rel)?;
        renameat(from_parent.as_fd(), &from_name, to_parent.as_fd(), &to_name)?;
        Ok(FsResult::Ok)
    }

    fn remove(&self, path: &str) -> Result<FsResult> {
        let rel = self.relative(path)?;
        if rel.as_os_str().is_empty() {
            return Err(FsError::Escape);
        }
        let (parent_rel, name) = split_parent(&rel)?;
        let parent = self.open_dir_beneath(&parent_rel)?;
        match unlinkat(parent.as_fd(), &name, AtFlags::REMOVEDIR) {
            Ok(()) => {}
            // A non-directory (including a symlink to a directory) is removed
            // as an entry; never as the target it points at.
            Err(Errno::NOTDIR) => unlinkat(parent.as_fd(), &name, AtFlags::empty())?,
            Err(e) => return Err(e.into()),
        }
        Ok(FsResult::Ok)
    }
}

fn is_not_found(e: &FsError) -> bool {
    matches!(e, FsError::Io(io) if io.kind() == io::ErrorKind::NotFound)
}

fn split_parent(rel: &Path) -> Result<(PathBuf, PathBuf)> {
    let name = rel
        .file_name()
        .ok_or_else(|| FsError::Invalid("empty path".into()))?
        .to_owned();
    let parent = rel
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_owned();
    Ok((parent, name.into()))
}

fn kind_from_mode(mode: u32) -> FileKind {
    match RxFileType::from_raw_mode(mode) {
        RxFileType::RegularFile => FileKind::File,
        RxFileType::Directory => FileKind::Dir,
        RxFileType::Symlink => FileKind::Symlink,
        _ => FileKind::Other,
    }
}

fn modified_ms(stat: &Stat) -> Option<u64> {
    if stat.st_mtime < 0 {
        return None;
    }
    Some(
        (stat.st_mtime as u64)
            .saturating_mul(1000)
            .saturating_add((stat.st_mtime_nsec as u64) / 1_000_000),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn temp_root() -> (SafeRoot, tempfile::TempDir) {
        let dir = tempfile::TempDir::new().unwrap();
        let root = SafeRoot::new(dir.path()).unwrap();
        (root, dir)
    }

    #[tokio::test]
    async fn rejects_absolute_and_parent_paths() {
        let (root, _d) = temp_root().await;
        assert!(matches!(root.relative("/etc/passwd"), Err(FsError::Escape)));
        assert!(matches!(root.relative("a/../../etc"), Err(FsError::Escape)));
    }

    #[tokio::test]
    async fn round_trips_files() {
        let (root, _d) = temp_root().await;
        root.apply(FsOp::Write {
            path: "hello.txt".into(),
            data: b"hi".to_vec(),
        })
        .await
        .unwrap();
        let read = root
            .apply(FsOp::Read {
                path: "hello.txt".into(),
            })
            .await
            .unwrap();
        match read {
            FsResult::Read(bytes) => assert_eq!(bytes, b"hi"),
            _ => panic!("unexpected result"),
        }
        root.apply(FsOp::Mkdir { path: "sub".into() })
            .await
            .unwrap();
        root.apply(FsOp::Mkdir {
            path: "sub/nested".into(),
        })
        .await
        .unwrap();
        root.apply(FsOp::Write {
            path: "sub/a.txt".into(),
            data: b"a".to_vec(),
        })
        .await
        .unwrap();
        root.apply(FsOp::Rename {
            from: "sub/a.txt".into(),
            to: "sub/b.txt".into(),
        })
        .await
        .unwrap();
        let listing = root.apply(FsOp::List { path: "sub".into() }).await.unwrap();
        match listing {
            FsResult::Dir(entries) => {
                assert_eq!(entries.len(), 2);
                assert!(entries.iter().any(|e| e.name == "b.txt"));
                assert!(entries.iter().any(|e| e.name == "nested"));
            }
            _ => panic!("unexpected result"),
        }
    }

    #[tokio::test]
    async fn refuses_symlink_escape_on_read() {
        let (root, d) = temp_root().await;
        let outside = tempfile::TempDir::new().unwrap();
        std::fs::write(outside.path().join("secret"), b"nope").unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret"), d.path().join("link")).unwrap();
        let err = root
            .apply(FsOp::Read {
                path: "link".into(),
            })
            .await
            .unwrap_err();
        assert!(matches!(err, FsError::Escape));
    }

    #[tokio::test]
    async fn refuses_symlink_escape_on_write() {
        let (root, d) = temp_root().await;
        let outside = tempfile::TempDir::new().unwrap();
        let secret = outside.path().join("secret");
        std::fs::write(&secret, b"original").unwrap();
        std::os::unix::fs::symlink(&secret, d.path().join("link")).unwrap();

        let err = root
            .apply(FsOp::Write {
                path: "link".into(),
                data: b"overwritten".to_vec(),
            })
            .await
            .unwrap_err();
        assert!(matches!(err, FsError::Escape | FsError::Io(_)));
        assert_eq!(std::fs::read(&secret).unwrap(), b"original");
    }

    #[tokio::test]
    async fn refuses_symlinked_directory_escape_on_write() {
        let (root, d) = temp_root().await;
        let outside = tempfile::TempDir::new().unwrap();
        std::os::unix::fs::symlink(outside.path(), d.path().join("link")).unwrap();

        let err = root
            .apply(FsOp::Write {
                path: "link/secret".into(),
                data: b"overwritten".to_vec(),
            })
            .await
            .unwrap_err();
        assert!(matches!(err, FsError::Escape));
        assert!(!outside.path().join("secret").exists());
    }

    #[tokio::test]
    async fn lists_and_removes_symlinks_without_following_them() {
        let (root, d) = temp_root().await;
        let outside = tempfile::TempDir::new().unwrap();
        let secret = outside.path().join("secret");
        std::fs::write(&secret, b"keep").unwrap();
        std::os::unix::fs::symlink(&secret, d.path().join("link")).unwrap();

        match root.apply(FsOp::List { path: "".into() }).await.unwrap() {
            FsResult::Dir(entries) => {
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].kind, FileKind::Symlink);
            }
            _ => panic!("unexpected result"),
        }

        root.apply(FsOp::Remove {
            path: "link".into(),
        })
        .await
        .unwrap();
        assert!(!d.path().join("link").exists());
        assert_eq!(std::fs::read(&secret).unwrap(), b"keep");
    }

    #[tokio::test]
    async fn refuses_to_remove_root() {
        let (root, _d) = temp_root().await;
        let err = root
            .apply(FsOp::Remove { path: "".into() })
            .await
            .unwrap_err();
        assert!(matches!(err, FsError::Escape | FsError::Invalid(_)));
    }
}
