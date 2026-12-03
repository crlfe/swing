use std::io;
use std::path::{Component, Path, PathBuf};

use swing_core::{DirEntry, FileKind, FileStat, FsOp, FsResult};

/// A filesystem root that refuses to escape itself.
///
/// Paths are relative. Absolute paths and `..` components are rejected, and
/// every resolved path is canonicalized and checked against the root so a
/// symlink cannot point outside it.
#[derive(Clone, Debug)]
pub struct SafeRoot {
    root: PathBuf,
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

impl SafeRoot {
    pub fn new(root: impl Into<PathBuf>) -> io::Result<Self> {
        let root = std::fs::canonicalize(root.into())?;
        Ok(Self { root })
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

    async fn resolve(&self, path: &str) -> Result<PathBuf> {
        let rel = self.relative(path)?;
        let joined = self.root.join(rel);
        let canon = tokio::fs::canonicalize(&joined).await?;
        if !canon.starts_with(&self.root) {
            return Err(FsError::Escape);
        }
        Ok(canon)
    }

    /// Resolve a path whose final component may not exist yet.
    async fn resolve_parent(&self, path: &str) -> Result<(PathBuf, PathBuf)> {
        let rel = self.relative(path)?;
        let name = rel
            .file_name()
            .ok_or_else(|| FsError::Invalid("empty path".into()))?
            .to_owned();
        let parent_rel = rel.parent().unwrap_or_else(|| Path::new(""));
        let parent_abs = if parent_rel.as_os_str().is_empty() {
            self.root.clone()
        } else {
            self.root.join(parent_rel)
        };
        let canon = tokio::fs::canonicalize(&parent_abs).await?;
        if !canon.starts_with(&self.root) {
            return Err(FsError::Escape);
        }
        Ok((canon, name.into()))
    }

    pub async fn apply(&self, op: FsOp) -> Result<FsResult> {
        match op {
            FsOp::List { path } => self.list(&path).await,
            FsOp::Stat { path } => self.stat(&path).await,
            FsOp::Read { path } => self.read(&path).await,
            FsOp::Write { path, data } => self.write(&path, &data).await,
            FsOp::Mkdir { path } => self.mkdir(&path).await,
            FsOp::Rename { from, to } => self.rename(&from, &to).await,
            FsOp::Remove { path } => self.remove(&path).await,
        }
    }

    async fn list(&self, path: &str) -> Result<FsResult> {
        let dir = self.resolve(path).await?;
        let mut entries = Vec::new();
        let mut rd = tokio::fs::read_dir(&dir).await?;
        while let Some(entry) = rd.next_entry().await? {
            let name = entry.file_name().to_string_lossy().to_string();
            let meta = match entry.metadata().await {
                Ok(m) => m,
                Err(_) => continue,
            };
            let kind = kind_from_meta(&meta);
            entries.push(DirEntry {
                name,
                kind,
                size: if kind == FileKind::File {
                    meta.len()
                } else {
                    0
                },
            });
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(FsResult::Dir(entries))
    }

    async fn stat(&self, path: &str) -> Result<FsResult> {
        let p = self.resolve(path).await?;
        let meta = tokio::fs::symlink_metadata(&p).await?;
        let kind = kind_from_meta(&meta);
        let modified_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64);
        Ok(FsResult::Stat(FileStat {
            name: p
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default(),
            kind,
            size: meta.len(),
            mode: mode_of(&meta),
            modified_ms,
        }))
    }

    async fn read(&self, path: &str) -> Result<FsResult> {
        let p = self.resolve(path).await?;
        let meta = tokio::fs::metadata(&p).await?;
        if !meta.is_file() {
            return Err(FsError::Invalid("not a regular file".into()));
        }
        const MAX_READ: u64 = 4 * 1024 * 1024;
        if meta.len() > MAX_READ {
            return Err(FsError::Invalid(format!(
                "file is {} bytes; maximum inline read is {MAX_READ}",
                meta.len()
            )));
        }
        Ok(FsResult::Read(tokio::fs::read(&p).await?))
    }

    async fn write(&self, path: &str, data: &[u8]) -> Result<FsResult> {
        let (parent, name) = self.resolve_parent(path).await?;
        let target = parent.join(name);
        tokio::fs::write(&target, data).await?;
        Ok(FsResult::Written {
            bytes: data.len() as u64,
        })
    }

    async fn mkdir(&self, path: &str) -> Result<FsResult> {
        let (parent, name) = self.resolve_parent(path).await?;
        tokio::fs::create_dir_all(parent.join(name)).await?;
        Ok(FsResult::Ok)
    }

    async fn rename(&self, from: &str, to: &str) -> Result<FsResult> {
        let src = self.resolve(from).await?;
        let (parent, name) = self.resolve_parent(to).await?;
        tokio::fs::rename(&src, parent.join(name)).await?;
        Ok(FsResult::Ok)
    }

    async fn remove(&self, path: &str) -> Result<FsResult> {
        let p = self.resolve(path).await?;
        if p == self.root {
            return Err(FsError::Escape);
        }
        let meta = tokio::fs::symlink_metadata(&p).await?;
        if meta.is_dir() {
            tokio::fs::remove_dir(&p).await?;
        } else {
            tokio::fs::remove_file(&p).await?;
        }
        Ok(FsResult::Ok)
    }
}

fn kind_from_meta(meta: &std::fs::Metadata) -> FileKind {
    let ft = meta.file_type();
    if ft.is_file() {
        FileKind::File
    } else if ft.is_dir() {
        FileKind::Dir
    } else if ft.is_symlink() {
        FileKind::Symlink
    } else {
        FileKind::Other
    }
}

#[cfg(unix)]
fn mode_of(meta: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::MetadataExt;
    meta.mode()
}

#[cfg(not(unix))]
fn mode_of(_meta: &std::fs::Metadata) -> u32 {
    0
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
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].name, "b.txt");
            }
            _ => panic!("unexpected result"),
        }
    }

    #[tokio::test]
    async fn refuses_symlink_escape() {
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
    async fn refuses_to_remove_root() {
        let (root, _d) = temp_root().await;
        let err = root
            .apply(FsOp::Remove { path: "".into() })
            .await
            .unwrap_err();
        assert!(matches!(err, FsError::Escape | FsError::Invalid(_)));
    }
}
