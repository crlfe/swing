use serde::{Deserialize, Serialize};

/// Isolation level of a place or container.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    /// bwrap only; shares the host kernel. Not an adversarial boundary.
    Container,
    /// QEMU microVM with bwrap containers inside.
    VmContainer,
}

impl Tier {
    pub fn as_str(&self) -> &'static str {
        match self {
            Tier::Container => "container",
            Tier::VmContainer => "vm+container",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Network {
    None,
    Unrestricted,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ContainerStatus {
    Creating,
    Running,
    Exited,
    Failed,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Limits {
    pub memory_max_bytes: Option<u64>,
    pub pids_max: Option<u64>,
    pub cpu_max: Option<String>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            memory_max_bytes: Some(2 * 1024 * 1024 * 1024),
            pids_max: Some(512),
            cpu_max: None,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ContainerSpec {
    pub name: String,
    #[serde(default = "default_tier")]
    pub tier: Tier,
    #[serde(default = "default_network")]
    pub network: Network,
    /// Host path for the writable workspace. The supervisor creates one if absent.
    pub workspace: Option<String>,
    /// Optional Nix-built rootfs closure, bound at `/` inside the container.
    pub rootfs: Option<String>,
    #[serde(default)]
    pub env: Vec<(String, String)>,
    #[serde(default)]
    pub limits: Limits,
    /// Internal containers are implementation details (for example the image
    /// build) and are omitted from user-facing listings.
    #[serde(default)]
    pub internal: bool,
}

fn default_tier() -> Tier {
    Tier::Container
}

fn default_network() -> Network {
    Network::None
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ContainerInfo {
    pub id: String,
    pub name: String,
    pub tier: Tier,
    pub status: ContainerStatus,
    pub network: Network,
    /// Workspace name relative to the place's data directory.
    pub workspace: String,
    pub pid: Option<u32>,
    pub created_at_ms: u64,
    #[serde(default)]
    pub internal: bool,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalSize {
    pub rows: u16,
    pub cols: u16,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ExecRequest {
    pub argv: Vec<String>,
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: Vec<(String, String)>,
    pub timeout_ms: Option<u64>,
    /// Run the command on a pseudo-terminal instead of separate pipes.
    #[serde(default)]
    pub pty: bool,
    /// Initial terminal size when `pty` is set.
    #[serde(default)]
    pub size: Option<TerminalSize>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum FsOp {
    List { path: String },
    Stat { path: String },
    Read { path: String },
    Write { path: String, data: Vec<u8> },
    Mkdir { path: String },
    Rename { from: String, to: String },
    Remove { path: String },
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    File,
    Dir,
    Symlink,
    Other,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DirEntry {
    pub name: String,
    pub kind: FileKind,
    pub size: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct FileStat {
    pub name: String,
    pub kind: FileKind,
    pub size: u64,
    pub mode: u32,
    pub modified_ms: Option<u64>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum FsResult {
    Dir(Vec<DirEntry>),
    Stat(FileStat),
    Read(Vec<u8>),
    Written { bytes: u64 },
    Ok,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct StoreStatus {
    pub bootstrapped: bool,
    pub store_paths: u64,
    pub nix_version: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum Request {
    CreateContainer(ContainerSpec),
    DestroyContainer {
        container: String,
    },
    ListContainers,
    Fs {
        container: String,
        op: FsOp,
    },
    Exec {
        container: String,
        exec: ExecRequest,
    },
    /// Open a loopback TCP listener inside the container. The listener stream
    /// returns `Response::Listening` and then `Kind::Token` notifications.
    ListenTcp {
        container: String,
        port: u16,
    },
    /// Attach the accepted connection identified by `token` to this stream.
    AcceptTcp {
        container: String,
        listener: u32,
        token: String,
    },
    /// Connect to a loopback TCP server inside the container.
    ConnectTcp {
        container: String,
        port: u16,
    },
    Promote {
        container: String,
        paths: Vec<String>,
        /// Treat paths already present in the base store as success (used for
        /// idempotent image builds).
        #[serde(default)]
        allow_existing: bool,
    },
    Bootstrap,
    StoreStatus,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum Response {
    Ok,
    Container(ContainerInfo),
    Containers(Vec<ContainerInfo>),
    Fs(FsResult),
    ExecStarted { pid: u32 },
    ExecExit { code: i32 },
    Listening { port: u16 },
    Connected,
    Promoted { paths: Vec<String> },
    StoreStatus(StoreStatus),
}

impl Response {
    /// Some responses start a long-lived stream instead of completing it.
    pub fn keeps_stream_open(&self) -> bool {
        matches!(
            self,
            Response::ExecStarted { .. } | Response::Listening { .. } | Response::Connected
        )
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ErrorBody {
    pub code: String,
    pub message: String,
}

impl ErrorBody {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum StreamData {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    Stdin(Vec<u8>),
    /// Raw bytes for a bidirectional connection stream.
    Raw(Vec<u8>),
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct TokenNotice {
    pub listener: u32,
    pub token: String,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Client,
    Supervisor,
    Executor,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Hello {
    pub version: u16,
    pub role: Role,
}

pub fn now_ms() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
