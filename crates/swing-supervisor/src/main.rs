use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::Parser;
use swing_core::{
    now_ms, read_frame, write_frame, ContainerInfo, ContainerSpec, ContainerStatus, ErrorBody,
    Frame, Hello, Kind, Limits, Network, Request, Response, Role, StoreStatus, VERSION,
};
use swing_store::Layout;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::net::UnixListener;
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, Mutex};
use tracing::{error, info, warn};

#[derive(Parser, Debug, Clone)]
struct Args {
    /// Control channel passed as an inherited file descriptor.
    #[arg(long, conflicts_with_all = ["socket", "serial"])]
    control_fd: Option<i32>,
    #[arg(long, conflicts_with = "serial")]
    socket: Option<PathBuf>,
    /// Serve the protocol on a character device (virtio-serial) instead of a
    /// Unix socket. Used by the guest supervisor.
    #[arg(long, conflicts_with = "socket")]
    serial: Option<PathBuf>,
    #[arg(long)]
    executor: PathBuf,
    #[arg(long)]
    data_dir: PathBuf,
    /// Test-only: run the executor without bwrap. Never use with untrusted code.
    #[arg(long, env = "SWING_UNSAFE_DIRECT")]
    unsafe_direct: bool,
}

struct Container {
    info: ContainerInfo,
    child: Child,
    runtime_dir: PathBuf,
    control_socket: PathBuf,
    session_store: Layout,
}

type State = Arc<Mutex<HashMap<String, Container>>>;
type StoreLock = Arc<Mutex<()>>;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let args = Args::parse();
    if args.unsafe_direct {
        warn!("SWING_UNSAFE_DIRECT is set: containers are NOT sandboxed");
    }
    if !args.unsafe_direct && which("bwrap").is_none() {
        bail!("bubblewrap (bwrap) was not found on PATH");
    }

    let state: State = Arc::new(Mutex::new(HashMap::new()));
    let store_lock: StoreLock = Arc::new(Mutex::new(()));

    if let Some(fd) = args.control_fd {
        use std::os::unix::io::FromRawFd;
        let std_stream = unsafe { std::os::unix::net::UnixStream::from_raw_fd(fd) };
        std_stream
            .set_nonblocking(true)
            .context("setting the control fd nonblocking")?;
        let stream = tokio::net::UnixStream::from_std(std_stream)
            .context("adopting the inherited control fd")?;
        info!(fd, "supervisor serving inherited control socket");
        serve_connection(stream, state, store_lock, args).await?;
        return Ok(());
    }

    if let Some(serial) = &args.serial {
        info!(path = %serial.display(), "supervisor serving virtio-serial");
        run_serial(serial.clone(), state, store_lock, args).await;
        return Ok(());
    }

    let socket = args
        .socket
        .clone()
        .context("--control-fd, --socket, or --serial is required")?;
    if let Some(parent) = socket.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let _ = std::fs::remove_file(&socket);
    let listener =
        UnixListener::bind(&socket).with_context(|| format!("binding {}", socket.display()))?;
    info!(socket = %socket.display(), "supervisor listening");

    loop {
        let (stream, _) = match listener.accept().await {
            Ok(v) => v,
            Err(e) => {
                error!("accept failed: {e}");
                continue;
            }
        };
        let state = state.clone();
        let store_lock = store_lock.clone();
        let args = args.clone();
        tokio::spawn(async move {
            if let Err(e) = serve_connection(stream, state, store_lock, args).await {
                warn!("connection ended: {e:#}");
            }
        });
    }
}

async fn run_serial(path: PathBuf, state: State, store_lock: StoreLock, args: Args) {
    loop {
        // Use separate handles for reading and writing. A single tokio::fs::File
        // serializes both directions with an internal mutex, so a blocking read
        // would starve responses written from another task.
        let opened = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .and_then(|file| file.try_clone().map(|clone| (file, clone)));
        match opened {
            Ok((read, write)) => {
                info!(path = %path.display(), "serial channel open");
                let reader = tokio::fs::File::from_std(read);
                let writer = tokio::fs::File::from_std(write);
                if let Err(e) = serve_serial(
                    reader,
                    writer,
                    state.clone(),
                    store_lock.clone(),
                    args.clone(),
                )
                .await
                {
                    warn!("serial channel closed: {e:#}");
                }
            }
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
}

fn which(bin: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|p| p.join(bin))
            .find(|p| p.is_file())
    })
}

fn base_store(args: &Args) -> Layout {
    Layout::new(args.data_dir.join("nix"))
}

/// Buffered frame reader for character devices. virtio-serial returns 0 when
/// the host has not written anything yet; that is not EOF, so we keep the
/// partial buffer and wait.
struct Framer {
    buf: Vec<u8>,
}

impl Framer {
    fn new() -> Self {
        Self { buf: Vec::new() }
    }

    fn try_parse(&mut self) -> Result<Option<Frame>> {
        if self.buf.len() < 10 {
            return Ok(None);
        }
        let len = u32::from_be_bytes(self.buf[0..4].try_into().unwrap()) as usize;
        if len < 6 {
            bail!("invalid frame length {len}");
        }
        if len > swing_core::MAX_FRAME {
            bail!("frame too large: {len}");
        }
        let total = 4 + len;
        if self.buf.len() < total {
            return Ok(None);
        }
        let stream = u32::from_be_bytes(self.buf[4..8].try_into().unwrap());
        let kind = Kind::from_u16(u16::from_be_bytes(self.buf[8..10].try_into().unwrap()))?;
        let payload = self.buf[10..total].to_vec();
        self.buf.drain(..total);
        Ok(Some(Frame::new(stream, kind, payload)))
    }

    async fn next<R>(&mut self, reader: &mut R) -> Result<Frame>
    where
        R: AsyncRead + Unpin,
    {
        loop {
            if let Some(frame) = self.try_parse()? {
                return Ok(frame);
            }
            let mut tmp = [0u8; 8192];
            match reader.read(&mut tmp).await {
                Ok(0) => tokio::time::sleep(Duration::from_millis(5)).await,
                Ok(n) => self.buf.extend_from_slice(&tmp[..n]),
                Err(e) => return Err(e).context("reading serial channel"),
            }
        }
    }
}

async fn serve_serial(
    mut reader: tokio::fs::File,
    mut writer: tokio::fs::File,
    state: State,
    store_lock: StoreLock,
    args: Args,
) -> Result<()> {
    let mut framer = Framer::new();

    let frame = framer.next(&mut reader).await?;
    if frame.kind != Kind::Hello {
        bail!("expected hello");
    }
    let hello: Hello = frame.decode()?;
    if hello.version != VERSION {
        let err = Frame::encode(
            frame.stream,
            Kind::Err,
            &ErrorBody::new(
                "version_mismatch",
                format!("{} != {VERSION}", hello.version),
            ),
        )?;
        write_frame(&mut writer, &err).await?;
        bail!("version mismatch");
    }
    let ack = Frame::encode(
        frame.stream,
        Kind::HelloAck,
        &Hello {
            version: VERSION,
            role: Role::Supervisor,
        },
    )?;
    write_frame(&mut writer, &ack).await?;

    let (tx, mut rx) = mpsc::channel::<Frame>(512);
    let _writer_task = tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            if write_frame(&mut writer, &frame).await.is_err() {
                break;
            }
        }
    });

    loop {
        let frame = framer.next(&mut reader).await?;
        if frame.kind != Kind::Req {
            continue;
        }
        let request: Request = frame.decode()?;
        let stream_id = frame.stream;
        let tx = tx.clone();
        let state = state.clone();
        let store_lock = store_lock.clone();
        let args = args.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_request(request, stream_id, &tx, state, store_lock, args).await {
                if let Ok(frame) = Frame::encode(
                    stream_id,
                    Kind::Err,
                    &ErrorBody::new("internal", format!("{e:#}")),
                ) {
                    let _ = tx.send(frame).await;
                }
            }
        });
    }
}

async fn serve_connection<S>(
    stream: S,
    state: State,
    store_lock: StoreLock,
    args: Args,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut reader, mut writer) = tokio::io::split(stream);
    handshake(&mut reader, &mut writer).await?;

    let (tx, mut rx) = mpsc::channel::<Frame>(512);
    let writer_task = tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            if write_frame(&mut writer, &frame).await.is_err() {
                break;
            }
        }
    });

    loop {
        let frame = match read_frame(&mut reader).await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => {
                warn!("read failed: {e:#}");
                break;
            }
        };
        if frame.kind != Kind::Req {
            continue;
        }
        let request: Request = match frame.decode() {
            Ok(r) => r,
            Err(e) => {
                warn!("bad request: {e:#}");
                continue;
            }
        };
        let stream_id = frame.stream;
        let tx = tx.clone();
        let state = state.clone();
        let store_lock = store_lock.clone();
        let args = args.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_request(request, stream_id, &tx, state, store_lock, args).await {
                let frame = Frame::encode(
                    stream_id,
                    Kind::Err,
                    &ErrorBody::new("internal", format!("{e:#}")),
                );
                if let Ok(frame) = frame {
                    let _ = tx.send(frame).await;
                }
            }
        });
    }

    // Wait briefly for in-flight handlers, then close the writer.
    tokio::time::sleep(Duration::from_millis(10)).await;
    drop(tx);
    let _ = writer_task.await;
    Ok(())
}

async fn handle_request(
    request: Request,
    stream_id: u32,
    tx: &mpsc::Sender<Frame>,
    state: State,
    store_lock: StoreLock,
    args: Args,
) -> Result<()> {
    let forward = request.clone();
    match request {
        Request::ListContainers => {
            let guard = state.lock().await;
            let mut infos: Vec<ContainerInfo> = guard.values().map(|c| c.info.clone()).collect();
            infos.sort_by(|a, b| a.created_at_ms.cmp(&b.created_at_ms));
            send(
                tx,
                Frame::encode(stream_id, Kind::Resp, &Response::Containers(infos))?,
            )
            .await?;
        }
        Request::CreateContainer(spec) => {
            match create_container(spec, &state, &store_lock, &args).await {
                Ok(info) => {
                    send(
                        tx,
                        Frame::encode(stream_id, Kind::Resp, &Response::Container(info))?,
                    )
                    .await?
                }
                Err(e) => {
                    send(
                        tx,
                        Frame::encode(
                            stream_id,
                            Kind::Err,
                            &ErrorBody::new("create_failed", format!("{e:#}")),
                        )?,
                    )
                    .await?
                }
            }
        }
        Request::DestroyContainer { container } => {
            let mut guard = state.lock().await;
            if let Some(mut c) = guard.remove(&container) {
                let _ = c.child.kill().await;
                let _ = c.child.wait().await;
                let _ = std::fs::remove_dir_all(&c.runtime_dir);
                remove_cgroup(&container);
                drop(guard);
                send(tx, Frame::encode(stream_id, Kind::Resp, &Response::Ok)?).await?;
            } else {
                drop(guard);
                send(
                    tx,
                    Frame::encode(
                        stream_id,
                        Kind::Err,
                        &ErrorBody::new("not_found", "no such container"),
                    )?,
                )
                .await?;
            }
        }
        Request::Fs { container, .. } | Request::Exec { container, .. } => {
            let socket = {
                let guard = state.lock().await;
                guard.get(&container).map(|c| c.control_socket.clone())
            };
            match socket {
                Some(socket) => proxy(tx, stream_id, &socket, forward).await?,
                None => {
                    send(
                        tx,
                        Frame::encode(
                            stream_id,
                            Kind::Err,
                            &ErrorBody::new("not_found", "no such container"),
                        )?,
                    )
                    .await?
                }
            }
        }
        Request::Bootstrap => {
            let base = base_store(&args);
            match bootstrap(&base, &args.data_dir.join("cache"), &store_lock).await {
                Ok(status) => {
                    send(
                        tx,
                        Frame::encode(stream_id, Kind::Resp, &Response::StoreStatus(status))?,
                    )
                    .await?
                }
                Err(e) => {
                    send(
                        tx,
                        Frame::encode(
                            stream_id,
                            Kind::Err,
                            &ErrorBody::new("bootstrap_failed", format!("{e:#}")),
                        )?,
                    )
                    .await?
                }
            }
        }
        Request::StoreStatus => {
            let base = base_store(&args);
            send(
                tx,
                Frame::encode(
                    stream_id,
                    Kind::Resp,
                    &Response::StoreStatus(store_status(&base)),
                )?,
            )
            .await?;
        }
        Request::Promote { container, paths } => {
            let session = {
                let guard = state.lock().await;
                guard.get(&container).map(|c| c.session_store.clone())
            };
            let result = match session {
                Some(session) => promote(&base_store(&args), &session, &paths, &store_lock).await,
                None => Err(anyhow::anyhow!("no such container")),
            };
            match result {
                Ok(paths) => {
                    send(
                        tx,
                        Frame::encode(stream_id, Kind::Resp, &Response::Promoted { paths })?,
                    )
                    .await?
                }
                Err(e) => {
                    send(
                        tx,
                        Frame::encode(
                            stream_id,
                            Kind::Err,
                            &ErrorBody::new("promote_failed", format!("{e:#}")),
                        )?,
                    )
                    .await?
                }
            }
        }
    }
    Ok(())
}

async fn send(tx: &mpsc::Sender<Frame>, frame: Frame) -> Result<()> {
    tx.send(frame)
        .await
        .map_err(|_| anyhow::anyhow!("connection closed"))?;
    Ok(())
}

async fn proxy(
    tx: &mpsc::Sender<Frame>,
    host_stream: u32,
    socket: &Path,
    request: Request,
) -> Result<()> {
    use tokio::net::UnixStream;
    let mut exec = UnixStream::connect(socket)
        .await
        .with_context(|| format!("connecting to executor at {}", socket.display()))?;
    client_handshake(&mut exec).await?;

    let req = Frame::encode(0, Kind::Req, &request)?;
    write_frame(&mut exec, &req).await?;

    loop {
        let frame = match read_frame(&mut exec).await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => {
                send(
                    tx,
                    Frame::encode(
                        host_stream,
                        Kind::Err,
                        &ErrorBody::new("executor", format!("{e:#}")),
                    )?,
                )
                .await?;
                break;
            }
        };

        let terminal = match frame.kind {
            Kind::Err => true,
            Kind::Resp => match frame.decode::<Response>() {
                Ok(Response::ExecStarted { .. }) => false,
                _ => true,
            },
            _ => false,
        };

        let mut out = frame;
        out.stream = host_stream;
        if tx.send(out).await.is_err() {
            break;
        }
        if terminal {
            break;
        }
    }
    Ok(())
}

struct SandboxStore {
    session_root: PathBuf,
    /// When set, the guest's own read-only store is bound instead of the session.
    host_store: Option<PathBuf>,
    /// Guest tier: containers are unprivileged clients of the guest nix-daemon.
    guest: bool,
    /// Host tier: run builds without Nix's sandbox (trusted image builds).
    no_sandbox: bool,
    nix_bin: Option<String>,
    cacert: Option<String>,
}

async fn create_container(
    spec: ContainerSpec,
    state: &State,
    store_lock: &StoreLock,
    args: &Args,
) -> Result<ContainerInfo> {
    let id = uuid::Uuid::new_v4().to_string();
    let workspace = match &spec.workspace {
        Some(p) => PathBuf::from(p),
        None => args.data_dir.join("workspaces").join(&id),
    };
    std::fs::create_dir_all(&workspace)
        .with_context(|| format!("creating workspace {}", workspace.display()))?;
    let readme = workspace.join("README.md");
    if !readme.exists() {
        let _ = std::fs::write(
            &readme,
            "# Swing workspace\n\nFiles in this directory are visible to the container at /workspace.\n",
        );
    }

    let runtime_dir = args.data_dir.join("run").join(&id);
    std::fs::create_dir_all(&runtime_dir)
        .with_context(|| format!("creating runtime dir {}", runtime_dir.display()))?;
    let control_socket = runtime_dir.join("control.sock");
    let bin_dir = runtime_dir.join("bin");
    std::fs::create_dir_all(&bin_dir)?;
    let runtime_executor = bin_dir.join("swing-executor");
    if !runtime_executor.exists() {
        if std::fs::hard_link(&args.executor, &runtime_executor).is_err() {
            std::fs::copy(&args.executor, &runtime_executor)
                .with_context(|| format!("copying {}", args.executor.display()))?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ =
                std::fs::set_permissions(&runtime_executor, std::fs::Permissions::from_mode(0o755));
        }
    }

    let base = base_store(args);
    // In a NixOS guest the system store is already populated; use it directly.
    let layout = if base.is_bootstrapped() {
        base.clone()
    } else if Path::new("/nix/store").is_dir() {
        Layout::new("/nix")
    } else {
        base.clone()
    };
    let guest_store = layout.root() == Path::new("/nix");

    let session = Layout::new(runtime_dir.join("nix"));
    if !guest_store {
        session.ensure()?;
        if base.is_bootstrapped() {
            let _guard = store_lock.lock().await;
            swing_store::materialize_session(&base, &session).await?;
        }
    }

    let nix_bin = layout
        .nix()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .and_then(|dir| layout.container_path(&dir).ok());
    let cacert = layout.cacert().and_then(|p| layout.container_path(&p).ok());
    let no_sandbox = spec
        .env
        .iter()
        .any(|(key, value)| key == "SWING_NO_SANDBOX" && value == "1");
    let store = SandboxStore {
        session_root: session.root().to_path_buf(),
        host_store: if guest_store {
            Some(PathBuf::from("/nix/store"))
        } else {
            None
        },
        guest: guest_store,
        no_sandbox,
        nix_bin,
        cacert,
    };

    // The guest containers run as the unprivileged `swing` user so the Nix
    // daemon sees an untrusted client, not root.
    if guest_store {
        chown_recursive(&workspace, 1000, 1000);
        chown_recursive(&runtime_dir, 1000, 1000);
    }

    let rootfs = spec
        .rootfs
        .clone()
        .or_else(|| std::env::var("SWING_ROOTFS").ok());

    let child = if args.unsafe_direct {
        spawn_direct(&args.executor, &control_socket, &workspace, &store)?
    } else {
        spawn_bwrap(
            &control_socket,
            &workspace,
            rootfs.as_deref(),
            spec.network,
            &store,
        )?
    };

    apply_cgroup(&id, child.id(), &spec.limits);

    let mut container = Container {
        info: ContainerInfo {
            id: id.clone(),
            name: spec.name.clone(),
            tier: spec.tier,
            status: ContainerStatus::Running,
            network: spec.network,
            workspace: workspace.to_string_lossy().to_string(),
            pid: child.id(),
            created_at_ms: now_ms(),
        },
        child,
        runtime_dir,
        control_socket,
        session_store: session,
    };

    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        if container.control_socket.exists()
            && tokio::net::UnixStream::connect(&container.control_socket)
                .await
                .is_ok()
        {
            break;
        }
        if let Some(status) = container.child.try_wait()? {
            bail!("executor exited during startup with {status}");
        }
        if tokio::time::Instant::now() > deadline {
            let _ = container.child.kill().await;
            bail!("timed out waiting for executor");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let info = container.info.clone();
    state.lock().await.insert(id, container);
    info!(container = %info.id, "container started");
    Ok(info)
}

fn cgroup_dir(id: &str) -> PathBuf {
    PathBuf::from("/sys/fs/cgroup/swing").join(id)
}

/// Best-effort cgroup v2 limits. The host tier usually cannot create cgroups;
/// the guest tier runs as root and can.
fn apply_cgroup(id: &str, pid: Option<u32>, limits: &Limits) {
    let root = Path::new("/sys/fs/cgroup/swing");
    if std::fs::create_dir_all(root).is_err() {
        return;
    }
    let _ = std::fs::write(root.join("cgroup.subtree_control"), "+memory +pids +cpu");
    let dir = cgroup_dir(id);
    if std::fs::create_dir(&dir).is_err() {
        return;
    }
    let write = |name: &str, value: String| {
        if std::fs::write(dir.join(name), value).is_err() {
            warn!(file = name, "could not write cgroup limit");
        }
    };
    if let Some(memory) = limits.memory_max_bytes {
        write("memory.max", memory.to_string());
    }
    if let Some(pids) = limits.pids_max {
        write("pids.max", pids.to_string());
    }
    if let Some(cpu) = &limits.cpu_max {
        write("cpu.max", cpu.clone());
    }
    if let Some(pid) = pid {
        write("cgroup.procs", pid.to_string());
    }
}

fn remove_cgroup(id: &str) {
    let dir = cgroup_dir(id);
    if dir.exists() {
        let _ = std::fs::write(dir.join("cgroup.kill"), "1");
        let _ = std::fs::remove_dir(&dir);
    }
}

fn spawn_direct(
    executor: &Path,
    socket: &Path,
    workspace: &Path,
    store: &SandboxStore,
) -> Result<Child> {
    let mut cmd = Command::new(executor);
    cmd.env("SWING_CONTROL_SOCK", socket)
        .env("SWING_WORKSPACE", workspace)
        .kill_on_drop(true);
    if let Some(bin) = &store.nix_bin {
        cmd.env("PATH", format!("{}:/usr/local/bin:/usr/bin:/bin", bin));
    }
    let child = cmd
        .spawn()
        .with_context(|| format!("starting executor {}", executor.display()))?;
    Ok(child)
}

fn spawn_bwrap(
    socket: &Path,
    workspace: &Path,
    rootfs: Option<&str>,
    network: Network,
    store: &SandboxStore,
) -> Result<Child> {
    let runtime_dir = socket.parent().context("control socket has no parent")?;
    let mut cmd = Command::new("bwrap");
    cmd.arg("--unshare-all")
        .arg("--die-with-parent")
        .arg("--new-session")
        .arg("--clearenv")
        .arg("--cap-drop")
        .arg("ALL");

    if network == Network::Unrestricted {
        cmd.arg("--share-net");
    }

    cmd.arg("--proc")
        .arg("/proc")
        .arg("--dev")
        .arg("/dev")
        .arg("--tmpfs")
        .arg("/tmp");

    if Path::new("/dev/kvm").exists() {
        cmd.arg("--dev-bind").arg("/dev/kvm").arg("/dev/kvm");
    }

    if let Some(root) = rootfs {
        cmd.arg("--bind").arg(root).arg("/");
    } else {
        for dir in ["/usr", "/bin", "/sbin", "/lib", "/lib64", "/etc"] {
            if Path::new(dir).exists() {
                cmd.arg("--ro-bind").arg(dir).arg(dir);
            }
        }
        if Path::new("/run/current-system/sw").exists() {
            cmd.arg("--ro-bind")
                .arg("/run/current-system/sw")
                .arg("/run/current-system/sw");
        }
    }

    match &store.host_store {
        Some(host) => {
            cmd.arg("--ro-bind").arg(host).arg("/nix/store");
            // The daemon socket must be bound directly; a socket seen through
            // an overlay or a copied store does not accept connections.
            let daemon_socket = Path::new("/nix/var/nix/daemon-socket");
            if daemon_socket.exists() {
                cmd.arg("--ro-bind")
                    .arg(daemon_socket)
                    .arg("/nix/var/nix/daemon-socket");
            }
        }
        None => {
            cmd.arg("--bind").arg(&store.session_root).arg("/nix");
        }
    }

    cmd.arg("--dir")
        .arg("/run/swing")
        .arg("--bind")
        .arg(runtime_dir)
        .arg("/run/swing")
        .arg("--dir")
        .arg("/workspace")
        .arg("--bind")
        .arg(workspace)
        .arg("/workspace");

    let mut path_parts: Vec<String> = Vec::new();
    if let Some(bin) = &store.nix_bin {
        path_parts.push(bin.clone());
    }
    if Path::new("/run/current-system/sw/bin").exists() {
        path_parts.push("/run/current-system/sw/bin".into());
    }
    path_parts.push("/usr/local/bin".into());
    path_parts.push("/usr/bin".into());
    path_parts.push("/bin".into());

    cmd.arg("--setenv")
        .arg("PATH")
        .arg(path_parts.join(":"))
        .arg("--setenv")
        .arg("HOME")
        .arg("/workspace")
        .arg("--setenv")
        .arg("USER")
        .arg("swing")
        .arg("--setenv")
        .arg("TERM")
        .arg("xterm-256color")
        .arg("--setenv")
        .arg("LANG")
        .arg("C.UTF-8")
        .arg("--setenv")
        .arg("TMPDIR")
        .arg("/tmp")
        .arg("--setenv")
        .arg("NIX_CONFIG")
        .arg(if store.guest {
            // The daemon owns the sandbox and the store; the client only
            // enables the modern CLI. Untrusted clients cannot override
            // sandbox settings.
            "experimental-features = nix-command flakes\n"
        } else if store.no_sandbox {
            // Trusted image builds need devices (KVM) and an inner VM.
            "sandbox = false\nexperimental-features = nix-command flakes\nbuild-users-group =\nsystem-features = kvm nixos-test benchmark big-parallel\n"
        } else {
            // Single-user Nix creates a user namespace for the build, so the
            // sandbox works inside bwrap even though bwrap dropped all caps.
            "sandbox = true\nsandbox-fallback = false\nexperimental-features = nix-command flakes\nbuild-users-group =\nsystem-features = kvm nixos-test benchmark big-parallel\n"
        })
        .arg("--setenv")
        .arg("SWING_CONTROL_SOCK")
        .arg("/run/swing/control.sock")
        .arg("--setenv")
        .arg("SWING_WORKSPACE")
        .arg("/workspace");

    if store.guest {
        cmd.arg("--setenv").arg("NIX_REMOTE").arg("daemon");
    }

    if let Some(cacert) = &store.cacert {
        cmd.arg("--setenv")
            .arg("NIX_SSL_CERT_FILE")
            .arg(cacert)
            .arg("--setenv")
            .arg("SSL_CERT_FILE")
            .arg(cacert);
    }

    cmd.arg("--").arg("/run/swing/bin/swing-executor");

    if store.guest {
        // Run bwrap itself as the unprivileged user. If we ran bwrap as root
        // and dropped privileges inside, the daemon would see root as the
        // peer and treat the container as a trusted client.
        cmd.uid(1000).gid(1000);
    }

    let child = cmd.kill_on_drop(true).spawn().context("starting bwrap")?;
    Ok(child)
}

fn chown_recursive(path: &Path, uid: u32, gid: u32) {
    use std::os::unix::fs::lchown;
    let _ = lchown(path, Some(uid), Some(gid));
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            chown_recursive(&entry.path(), uid, gid);
        }
    }
}

fn helper(layout: &Layout) -> Command {
    let mut cmd = Command::new("bwrap");
    cmd.arg("--unshare-all")
        .arg("--die-with-parent")
        .arg("--clearenv")
        .arg("--setenv")
        .arg("HOME")
        .arg("/tmp")
        .arg("--setenv")
        .arg("USER")
        .arg("swing")
        .arg("--proc")
        .arg("/proc")
        .arg("--dev")
        .arg("/dev")
        .arg("--tmpfs")
        .arg("/tmp")
        .arg("--bind")
        .arg(layout.root())
        .arg("/nix");
    cmd
}

async fn bootstrap(base: &Layout, cache: &Path, store_lock: &StoreLock) -> Result<StoreStatus> {
    let _guard = store_lock.lock().await;
    if base.is_bootstrapped() {
        return Ok(store_status(base));
    }
    base.ensure()?;
    let artifacts = swing_store::download_and_extract(base, cache, false).await?;
    info!("registering the Nix store database");
    let nix_store = base
        .nix_store()
        .context("nix-store missing after extraction")?;
    let nix_store_c = base.container_path(&nix_store)?;
    let reginfo = tokio::fs::read(&artifacts.reginfo).await?;
    let mut cmd = helper(base);
    cmd.arg("--").arg(&nix_store_c).arg("--load-db");
    swing_store::run_capture(cmd, Some(reginfo)).await?;
    if !base.is_bootstrapped() {
        bail!("Nix store database did not initialize");
    }
    Ok(store_status(base))
}

fn store_status(base: &Layout) -> StoreStatus {
    StoreStatus {
        bootstrapped: base.is_bootstrapped(),
        store_paths: base.count_paths(),
        nix_version: None,
    }
}

async fn promote(
    base: &Layout,
    session: &Layout,
    paths: &[String],
    store_lock: &StoreLock,
) -> Result<Vec<String>> {
    let _guard = store_lock.lock().await;
    swing_store::validate_promote_paths(base, paths)?;

    let session_nix_store = session
        .nix_store()
        .context("session store has no nix-store; is the base bootstrapped?")?;
    let session_nix_store_c = session.container_path(&session_nix_store)?;

    // `nix-store --export` only exports the named paths, not their
    // references, so compute the closure explicitly or the import will fail
    // on missing references.
    let mut cmd = helper(session);
    cmd.arg("--").arg(&session_nix_store_c).arg("-qR");
    for path in paths {
        cmd.arg(path);
    }
    let closure = swing_store::run_capture(cmd, None).await?;
    let closure_text = String::from_utf8(closure).context("closure query was not UTF-8")?;
    let closure_paths: Vec<&str> = closure_text
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("/nix/store/"))
        .collect();
    if closure_paths.is_empty() {
        bail!("closure query returned no paths");
    }

    info!(paths = ?paths, closure = closure_paths.len(), "exporting paths from the session store");
    let mut cmd = helper(session);
    cmd.arg("--").arg(&session_nix_store_c).arg("--export");
    for path in &closure_paths {
        cmd.arg(path);
    }
    let dump = swing_store::run_capture(cmd, None).await?;

    let base_nix_store = base.nix_store().context("base store has no nix-store")?;
    let base_nix_store_c = base.container_path(&base_nix_store)?;
    info!(bytes = dump.len(), "importing paths into the base store");
    let mut cmd = helper(base);
    cmd.arg("--").arg(&base_nix_store_c).arg("--import");
    swing_store::run_capture(cmd, Some(dump)).await?;

    for path in paths {
        let name = path.strip_prefix("/nix/store/").unwrap_or(path);
        if !base.store().join(name).exists() {
            bail!("promotion did not produce {path}");
        }
    }
    Ok(paths.to_vec())
}

async fn handshake<R, W>(reader: &mut R, writer: &mut W) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let frame = read_frame(reader)
        .await?
        .context("connection closed during handshake")?;
    if frame.kind != Kind::Hello {
        bail!("expected hello");
    }
    let hello: Hello = frame.decode()?;
    if hello.version != VERSION {
        let err = Frame::encode(
            frame.stream,
            Kind::Err,
            &ErrorBody::new(
                "version_mismatch",
                format!("{} != {VERSION}", hello.version),
            ),
        )?;
        write_frame(writer, &err).await?;
        bail!("version mismatch");
    }
    let ack = Frame::encode(
        frame.stream,
        Kind::HelloAck,
        &Hello {
            version: VERSION,
            role: Role::Supervisor,
        },
    )?;
    write_frame(writer, &ack).await?;
    Ok(())
}

async fn client_handshake(stream: &mut tokio::net::UnixStream) -> Result<()> {
    let hello = Frame::encode(
        0,
        Kind::Hello,
        &Hello {
            version: VERSION,
            role: Role::Client,
        },
    )?;
    write_frame(stream, &hello).await?;
    let frame = read_frame(stream)
        .await?
        .context("executor closed during handshake")?;
    match frame.kind {
        Kind::HelloAck => Ok(()),
        Kind::Err => {
            let e: ErrorBody = frame.decode()?;
            bail!("executor rejected handshake: {} ({})", e.message, e.code)
        }
        other => bail!("unexpected handshake frame {other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn framer_reassembles_partial_frames() {
        let frame = Frame::encode(7, Kind::Req, &Request::ListContainers).unwrap();
        let mut bytes = Vec::new();
        swing_core::write_frame(&mut bytes, &frame).await.unwrap();

        let mut framer = Framer::new();
        let mut out = None;
        for byte in bytes {
            framer.buf.push(byte);
            if let Some(parsed) = framer.try_parse().unwrap() {
                out = Some(parsed);
                break;
            }
        }
        let parsed = out.expect("frame was not reassembled");
        assert_eq!(parsed.stream, 7);
        assert_eq!(parsed.kind, Kind::Req);
        let request: Request = parsed.decode().unwrap();
        assert!(matches!(request, Request::ListContainers));
    }
}
