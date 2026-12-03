pub mod events;
pub mod protocol;
pub mod types;

pub use events::Event;
pub use protocol::{read_frame, write_frame, Frame, Kind, CHUNK, MAX_FRAME, VERSION};
pub use types::*;

/// Standard paths for a Swing installation.
pub mod paths {
    use std::path::PathBuf;

    pub fn data_dir() -> PathBuf {
        if let Ok(dir) = std::env::var("SWING_DATA_DIR") {
            return PathBuf::from(dir);
        }
        let base = std::env::var("XDG_DATA_HOME")
            .ok()
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var("HOME")
                    .ok()
                    .map(|h| PathBuf::from(h).join(".local/share"))
            })
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("swing")
    }

    pub fn runtime_dir() -> PathBuf {
        if let Ok(dir) = std::env::var("SWING_RUNTIME_DIR") {
            return PathBuf::from(dir);
        }
        if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
            return PathBuf::from(dir).join("swing");
        }
        std::env::temp_dir().join(format!("swing-{}", std::process::id()))
    }

    pub fn store_dir() -> PathBuf {
        data_dir().join("nix")
    }

    pub fn workspaces_dir() -> PathBuf {
        data_dir().join("workspaces")
    }

    pub fn images_dir() -> PathBuf {
        data_dir().join("images")
    }

    pub fn log_dir() -> PathBuf {
        data_dir().join("log")
    }
}
