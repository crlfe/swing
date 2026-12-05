use std::collections::HashMap;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::Parser;
use swing_channel::Client;
use swing_core::{
    accept_handshake, now_ms, write_frame, ContainerInfo, ContainerSpec, ContainerStatus,
    ErrorBody, Frame, FrameReader, Kind, Limits, Network, NodeKind, ReadMode, Request, Response,
    Role, StoreStatus, TokenNotice,
};
use swing_store::Layout;
use tokio::io::{AsyncRead, AsyncWrite};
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
    client: Arc<Client>,
    session_store: Layout,
}

type State = Arc<Mutex<HashMap<String, Container>>>;
type StoreLock = Arc<Mutex<()>>;
type Forwards = Arc<Mutex<HashMap<u32, Forward>>>;

/// Maps a host stream id to the executor stream carrying the same request.
#[derive(Clone)]
struct Forward {
    client: Client,
    stream: u32,
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::args().any(|arg| arg == "--protocol-version") {
        println!("{}", swing_core::VERSION);
        return Ok(());
    }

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

async fn serve_serial(
    reader: tokio::fs::File,
    mut writer: tokio::fs::File,
    state: State,
    store_lock: StoreLock,
    args: Args,
) -> Result<()> {
    let mut reader = FrameReader::new(reader, ReadMode::Serial);
    accept_handshake(&mut reader, &mut writer, Role::Supervisor).await?;

    let (tx, mut rx) = mpsc::channel::<Frame>(512);
    let _writer_task = tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            if write_frame(&mut writer, &frame).await.is_err() {
                break;
            }
        }
    });

    let forwards: Forwards = Default::default();

    loop {
        let frame = match reader.next().await? {
            Some(frame) => frame,
            None => return Ok(()),
        };
        match frame.kind {
            Kind::Req => {
                let request: Request = frame.decode()?;
                let stream_id = frame.stream;
                let tx = tx.clone();
                let state = state.clone();
                let store_lock = store_lock.clone();
                let args = args.clone();
                let forwards = forwards.clone();
                tokio::spawn(async move {
                    if let Err(e) =
                        handle_request(request, stream_id, &tx, state, store_lock, args, forwards)
                            .await
                    {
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
            Kind::Data | Kind::Resize | Kind::Reset => forward_frame(&forwards, frame).await,
            _ => {}
        }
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
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = FrameReader::new(reader, ReadMode::Stream);
    accept_handshake(&mut reader, &mut writer, Role::Supervisor).await?;

    let (tx, mut rx) = mpsc::channel::<Frame>(512);
    let writer_task = tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            if write_frame(&mut writer, &frame).await.is_err() {
                break;
            }
        }
    });

    let forwards: Forwards = Default::default();

    loop {
        let frame = match reader.next().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => {
                warn!("read failed: {e:#}");
                break;
            }
        };
        match frame.kind {
            Kind::Req => {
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
                let forwards = forwards.clone();
                tokio::spawn(async move {
                    if let Err(e) =
                        handle_request(request, stream_id, &tx, state, store_lock, args, forwards)
                            .await
                    {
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
            Kind::Data | Kind::Resize | Kind::Reset => forward_frame(&forwards, frame).await,
            _ => {}
        }
    }

    // Wait briefly for in-flight handlers, then close the writer.
    tokio::time::sleep(Duration::from_millis(10)).await;
    drop(tx);
    let _ = writer_task.await;
    Ok(())
}

async fn forward_frame(forwards: &Forwards, frame: Frame) {
    let target = forwards.lock().await.get(&frame.stream).cloned();
    if let Some(target) = target {
        let out = Frame::new(target.stream, frame.kind, frame.payload.clone());
        if let Err(e) = target.client.send_frame(out).await {
            warn!("forwarding to the executor failed: {e:#}");
        }
    }
}

async fn handle_request(
    request: Request,
    stream_id: u32,
    tx: &mpsc::Sender<Frame>,
    state: State,
    store_lock: StoreLock,
    args: Args,
    forwards: Forwards,
) -> Result<()> {
    // Fs and Exec carry opaque payloads (including multi-megabyte writes), so
    // route them before the owning match instead of cloning the request.
    if let Request::Fs { container, .. }
    | Request::Exec { container, .. }
    | Request::ListenTcp { container, .. }
    | Request::AcceptTcp { container, .. }
    | Request::ConnectTcp { container, .. } = &request
    {
        let client = {
            let guard = state.lock().await;
            guard.get(container).map(|c| c.client.clone())
        };
        match client {
            Some(client) => {
                // The host addresses listeners by its own stream id. Rewrite
                // AcceptTcp to the executor's listener stream before opening
                // the downstream stream.
                let rewritten;
                let request = if let Request::AcceptTcp {
                    container,
                    listener,
                    token,
                } = &request
                {
                    let exec_listener = forwards.lock().await.get(listener).map(|f| f.stream);
                    let Some(exec_listener) = exec_listener else {
                        send(
                            tx,
                            Frame::encode(
                                stream_id,
                                Kind::Err,
                                &ErrorBody::new("not_found", "no such listener"),
                            )?,
                        )
                        .await?;
                        return Ok(());
                    };
                    rewritten = Request::AcceptTcp {
                        container: container.clone(),
                        listener: exec_listener,
                        token: token.clone(),
                    };
                    &rewritten
                } else {
                    &request
                };
                if let Err(e) = proxy(tx, stream_id, &client, &forwards, request).await {
                    let frame = Frame::encode(
                        stream_id,
                        Kind::Err,
                        &ErrorBody::new("executor", format!("{e:#}")),
                    )?;
                    // The host may already be gone; the error is advisory.
                    let _ = send(tx, frame).await;
                }
            }
            None => {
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
        return Ok(());
    }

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
        Request::Promote {
            container,
            paths,
            allow_existing,
        } => {
            let session = {
                let guard = state.lock().await;
                guard.get(&container).map(|c| c.session_store.clone())
            };
            let result = match session {
                Some(session) => {
                    promote(
                        &base_store(&args),
                        &session,
                        &paths,
                        &store_lock,
                        allow_existing,
                    )
                    .await
                }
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
        // Handled before the owning match so payloads are not cloned.
        Request::Fs { .. }
        | Request::Exec { .. }
        | Request::ListenTcp { .. }
        | Request::AcceptTcp { .. }
        | Request::ConnectTcp { .. } => unreachable!(),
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
    client: &Client,
    forwards: &Forwards,
    request: &Request,
) -> Result<()> {
    let mut exec = client.open_stream(request).await?;
    forwards.lock().await.insert(
        host_stream,
        Forward {
            client: client.clone(),
            stream: exec.id,
        },
    );

    let result = proxy_stream(tx, host_stream, &mut exec).await;
    forwards.lock().await.remove(&host_stream);
    result
}

async fn proxy_stream(
    tx: &mpsc::Sender<Frame>,
    host_stream: u32,
    exec: &mut swing_channel::Stream,
) -> Result<()> {
    loop {
        let frame = match exec.recv().await {
            Some(f) => f,
            None => {
                let frame = Frame::encode(
                    host_stream,
                    Kind::Err,
                    &ErrorBody::new("executor", "executor closed the control channel"),
                )?;
                let _ = send(tx, frame).await;
                break;
            }
        };

        let terminal = match frame.kind {
            Kind::Err => true,
            Kind::Resp => frame
                .decode::<Response>()
                .map(|response| !response.keeps_stream_open())
                .unwrap_or(true),
            _ => false,
        };

        let mut out = frame;
        if out.kind == Kind::Token {
            if let Ok(mut notice) = out.decode::<TokenNotice>() {
                notice.listener = host_stream;
                out = Frame::encode(host_stream, Kind::Token, &notice)?;
            }
        }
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
    /// Guest store: containers are unprivileged clients of the guest nix-daemon.
    guest: bool,
    /// Host store: run builds without Nix's sandbox (trusted image builds).
    no_sandbox: bool,
    nix_bin: Option<String>,
    cacert: Option<String>,
}

fn create_private_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("setting permissions on {}", dir.display()))?;
    }
    Ok(())
}

fn canonical_data_dir(data_dir: &Path) -> Result<PathBuf> {
    create_private_dir(data_dir)?;
    std::fs::canonicalize(data_dir)
        .with_context(|| format!("resolving data directory {}", data_dir.display()))
}

fn confine_workspace(path: &Path, data_dir: &Path) -> Result<PathBuf> {
    if !path.is_absolute() {
        bail!("workspace {} must be an absolute path", path.display());
    }
    let root = canonical_data_dir(data_dir)?;
    let allowed = root.join("workspaces");
    create_private_dir(&allowed)?;

    // Resolve the parent before creating the workspace so an existing symlink
    // cannot make the permission change or mkdir act outside the workspace
    // root, then verify the final entry after creation.
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| anyhow::anyhow!("workspace {} has no parent", path.display()))?;
    let parent = std::fs::canonicalize(parent)
        .with_context(|| format!("resolving workspace parent {}", parent.display()))?;
    if !parent.starts_with(&allowed) {
        bail!(
            "workspace {} is outside the workspace directory",
            path.display()
        );
    }
    let name = path
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("workspace {} has no name", path.display()))?;
    let target = parent.join(name);
    match std::fs::symlink_metadata(&target) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(_) => bail!("workspace {} is not a directory", target.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir(&target)
                .with_context(|| format!("creating workspace {}", target.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700))
                    .with_context(|| format!("setting permissions on {}", target.display()))?;
            }
        }
        Err(e) => {
            return Err(e).with_context(|| format!("checking workspace {}", target.display()))
        }
    }
    let canonical = std::fs::canonicalize(&target)
        .with_context(|| format!("resolving workspace {}", target.display()))?;
    if !canonical.starts_with(&allowed) {
        bail!(
            "workspace {} is outside the workspace directory",
            path.display()
        );
    }
    Ok(canonical)
}

fn confine_rootfs(path: &Path, data_dir: &Path) -> Result<PathBuf> {
    let root = canonical_data_dir(data_dir)?;
    let canonical = std::fs::canonicalize(path)
        .with_context(|| format!("resolving rootfs {}", path.display()))?;
    let nix_store = std::fs::canonicalize("/nix/store").ok();
    let in_store = nix_store
        .as_deref()
        .is_some_and(|store| canonical.starts_with(store));
    // Workspaces are container-controlled; they must never become the root
    // filesystem of another container.
    let in_workspaces = canonical.starts_with(root.join("workspaces"));
    if in_store || (canonical.starts_with(&root) && !in_workspaces) {
        Ok(canonical)
    } else {
        bail!(
            "rootfs {} is outside /nix/store and the trusted data directory",
            path.display()
        )
    }
}

async fn create_container(
    spec: ContainerSpec,
    state: &State,
    store_lock: &StoreLock,
    args: &Args,
) -> Result<ContainerInfo> {
    let id = uuid::Uuid::new_v4().to_string();
    let data_dir = canonical_data_dir(&args.data_dir)?;
    let workspace = match &spec.workspace {
        Some(p) => confine_workspace(Path::new(p), &data_dir)?,
        None => {
            let workspaces = data_dir.join("workspaces");
            create_private_dir(&workspaces)?;
            workspaces.join(&id)
        }
    };
    create_private_dir(&workspace)?;
    let readme = workspace.join("README.md");
    if !readme.exists() {
        let _ = std::fs::write(
            &readme,
            "# Swing workspace\n\nFiles in this directory are visible to the container at /workspace.\n",
        );
    }

    let runtime_dir = data_dir.join("run").join(&id);
    create_private_dir(&runtime_dir)?;
    let executor_log = runtime_dir.join("executor.log");
    let bin_dir = runtime_dir.join("bin");
    create_private_dir(&bin_dir)?;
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
    // daemon sees an untrusted client, not root. bwrap itself also runs as
    // that user, so every shared parent directory must be traversable before
    // it can bind the workspace and runtime paths.
    if guest_store {
        use std::os::unix::fs::MetadataExt;
        // On a host where the data directory is already owned by the
        // container user, its 0700 mode is sufficient. In a guest the
        // supervisor is root, so shared parents need traversal permission
        // before bwrap drops to uid 1000.
        if std::fs::metadata(&data_dir)?.uid() != 1000 {
            make_ancestors_traversable(&workspace, &data_dir)?;
            make_ancestors_traversable(&runtime_dir, &data_dir)?;
        }
        chown_recursive(&workspace, 1000, 1000);
        chown_recursive(&runtime_dir, 1000, 1000);
    }

    let rootfs = match spec
        .rootfs
        .clone()
        .or_else(|| std::env::var("SWING_ROOTFS").ok())
    {
        Some(path) => Some(confine_rootfs(Path::new(&path), &data_dir)?),
        None => None,
    };

    let (client_stream, child_stream) =
        tokio::net::UnixStream::pair().context("creating the executor channel")?;
    let mut child = if args.unsafe_direct {
        spawn_direct(
            &args.executor,
            &workspace,
            &store,
            child_stream,
            &executor_log,
        )?
    } else {
        spawn_bwrap(
            &runtime_dir,
            &workspace,
            rootfs.as_deref(),
            spec.network,
            &store,
            child_stream,
            &executor_log,
        )?
    };

    apply_cgroup(&id, child.id(), &spec.limits);

    let client = match tokio::time::timeout(
        Duration::from_secs(10),
        Client::connect_stream(client_stream),
    )
    .await
    {
        Ok(Ok(client)) => client,
        Ok(Err(e)) => {
            let _ = child.kill().await;
            bail!(
                "executor handshake failed: {e:#}{}",
                executor_log_detail(&executor_log)
            );
        }
        Err(_) => {
            let _ = child.kill().await;
            bail!(
                "timed out waiting for the executor handshake{}",
                executor_log_detail(&executor_log)
            );
        }
    };

    let workspace_label = workspace
        .strip_prefix(&data_dir)
        .unwrap_or(&workspace)
        .to_string_lossy()
        .to_string();
    let container = Container {
        info: ContainerInfo {
            id: id.clone(),
            name: spec.name.clone(),
            node_kind: if guest_store {
                NodeKind::Virtual
            } else {
                NodeKind::Physical
            },
            status: ContainerStatus::Running,
            network: spec.network,
            workspace: workspace_label,
            pid: child.id(),
            created_at_ms: now_ms(),
            internal: spec.internal,
        },
        child,
        runtime_dir,
        client: Arc::new(client),
        session_store: session,
    };

    let info = container.info.clone();
    state.lock().await.insert(id, container);
    info!(container = %info.id, log = %executor_log.display(), "container started");
    Ok(info)
}

fn cgroup_dir(id: &str) -> PathBuf {
    PathBuf::from("/sys/fs/cgroup/swing").join(id)
}

/// Best-effort cgroup v2 limits. A physical node usually cannot create cgroups;
/// a virtual node runs as root and can.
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
    workspace: &Path,
    store: &SandboxStore,
    control: tokio::net::UnixStream,
    log_path: &Path,
) -> Result<Child> {
    let mut cmd = Command::new(executor);
    cmd.env_clear()
        .env("SWING_CONTROL_FD", "3")
        .env("SWING_WORKSPACE", workspace)
        .kill_on_drop(true);
    if let Some(bin) = &store.nix_bin {
        cmd.env("PATH", format!("{}:/usr/local/bin:/usr/bin:/bin", bin));
    }
    configure_executor_log(&mut cmd, log_path)?;
    swing_channel::fd::pass_as_3(&mut cmd, control.as_raw_fd());
    let child = cmd
        .spawn()
        .with_context(|| format!("starting executor {}", executor.display()))?;
    drop(control);
    Ok(child)
}

/// Bind a host `/etc` file into the sandbox without following a broken
/// container-side symlink. `/etc/resolv.conf` is commonly a symlink into
/// `/run`, which is not part of the sandbox; bind the resolved target at the
/// symlink's target path instead of trying to mount over the link itself.
fn bind_host_etc_file(cmd: &mut Command, rootfs: Option<&Path>, name: &str) {
    let host = Path::new("/etc").join(name);
    let Ok(source) = std::fs::canonicalize(&host) else {
        return;
    };
    let container = Path::new("/etc").join(name);
    let actual = match rootfs {
        Some(root) => root.join("etc").join(name),
        None => container.clone(),
    };

    match std::fs::symlink_metadata(&actual) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let Ok(link) = std::fs::read_link(&actual) else {
                return;
            };
            let target = resolve_link(Path::new("/etc"), &link);
            let mut parents: Vec<&Path> = target.ancestors().skip(1).collect();
            parents.reverse();
            for parent in parents {
                if parent != Path::new("/") {
                    cmd.arg("--dir").arg(parent);
                }
            }
            cmd.arg("--ro-bind").arg(source).arg(target);
        }
        Ok(_) => {
            cmd.arg("--ro-bind").arg(source).arg(container);
        }
        Err(_) => {}
    }
}

fn resolve_link(base: &Path, link: &Path) -> std::path::PathBuf {
    use std::path::Component;
    let mut out = if link.is_absolute() {
        std::path::PathBuf::new()
    } else {
        base.to_path_buf()
    };
    for component in link.components() {
        match component {
            Component::RootDir => out.push("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
            Component::Prefix(_) => {}
        }
    }
    out
}

fn spawn_bwrap(
    runtime_dir: &Path,
    workspace: &Path,
    rootfs: Option<&Path>,
    network: Network,
    store: &SandboxStore,
    control: tokio::net::UnixStream,
    log_path: &Path,
) -> Result<Child> {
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

    if network == Network::Unrestricted {
        bind_host_etc_file(&mut cmd, rootfs, "resolv.conf");
        bind_host_etc_file(&mut cmd, rootfs, "hosts");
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

    if rootfs.is_some() {
        // The rootfs needs to stay writable while bwrap creates the mount
        // points above, then becomes read-only for the container itself.
        cmd.arg("--remount-ro").arg("/");
    }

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
            "sandbox = false\nexperimental-features = nix-command flakes\nbuild-users-group =\nsystem-features = kvm nixos-test benchmark big-parallel\nconnect-timeout = 30\nfiletransfer-retry-attempts = 10\nfiletransfer-retry-delay = 500\n"
        } else {
            // Single-user Nix creates a user namespace for the build, so the
            // sandbox works inside bwrap even though bwrap dropped all caps.
            // Longer network timeouts keep a transient DNS blip from aborting
            // the first image build (which may need to fetch nixpkgs).
            "sandbox = true\nsandbox-fallback = false\nexperimental-features = nix-command flakes\nbuild-users-group =\nsystem-features = kvm nixos-test benchmark big-parallel\nconnect-timeout = 30\nfiletransfer-retry-attempts = 10\nfiletransfer-retry-delay = 500\n"
        })
        .arg("--setenv")
        .arg("SWING_CONTROL_FD")
        .arg("3")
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

    configure_executor_log(&mut cmd, log_path)?;
    swing_channel::fd::pass_as_3(&mut cmd, control.as_raw_fd());
    let child = cmd.kill_on_drop(true).spawn().context("starting bwrap")?;
    drop(control);
    Ok(child)
}

fn configure_executor_log(cmd: &mut Command, path: &Path) -> Result<()> {
    let log = std::fs::File::create(path)
        .with_context(|| format!("creating executor log {}", path.display()))?;
    let err = log
        .try_clone()
        .with_context(|| format!("duplicating executor log {}", path.display()))?;
    cmd.stdout(log).stderr(err);
    Ok(())
}

fn executor_log_detail(path: &Path) -> String {
    let Ok(bytes) = std::fs::read(path) else {
        return String::new();
    };
    let tail = &bytes[bytes.len().saturating_sub(16 * 1024)..];
    let text = String::from_utf8_lossy(tail);
    let text = text.trim_end();
    if text.is_empty() {
        String::new()
    } else {
        format!(
            "
--- executor log ({}) ---
{text}",
            path.display()
        )
    }
}

fn chown_recursive(path: &Path, uid: u32, gid: u32) {
    use std::os::unix::fs::lchown;
    let _ = lchown(path, Some(uid), Some(gid));
    let Ok(entries) = std::fs::read_dir(path) else {
        return;
    };
    for entry in entries.flatten() {
        // Never follow a symlink when changing ownership. The workspace is
        // container-controlled; descending through a planted link would let it
        // redirect a root-owned recursive chown at other guest files.
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            let _ = lchown(entry.path(), Some(uid), Some(gid));
            continue;
        }
        chown_recursive(&entry.path(), uid, gid);
    }
}

/// Let the unprivileged container user traverse the shared data directories
/// without letting it list them. Leaf directories keep their own, tighter
/// permissions and are still owned by the container user.
fn make_ancestors_traversable(path: &Path, stop: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut current = path.parent();
    while let Some(dir) = current {
        if !dir.starts_with(stop) {
            break;
        }
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o711))
            .with_context(|| format!("making {} traversable", dir.display()))?;
        if dir == stop {
            break;
        }
        current = dir.parent();
    }
    Ok(())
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
    let reginfo = swing_store::download_and_extract(base, cache, false).await?;
    info!("registering the Nix store database");
    let nix_store = base
        .nix_store()
        .context("nix-store missing after extraction")?;
    let nix_store_c = base.container_path(&nix_store)?;
    let reginfo = tokio::fs::read(&reginfo).await?;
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
        nix_version: base.nix().map(|_| swing_store::NIX_VERSION.to_string()),
    }
}

async fn promote(
    base: &Layout,
    session: &Layout,
    paths: &[String],
    store_lock: &StoreLock,
    allow_existing: bool,
) -> Result<Vec<String>> {
    let _guard = store_lock.lock().await;
    let to_promote = swing_store::validate_promote_paths(base, paths, allow_existing)?;
    if to_promote.is_empty() {
        return Ok(paths.to_vec());
    }

    let session_nix_store = session
        .nix_store()
        .context("session store has no nix-store; is the base bootstrapped?")?;
    let session_nix_store_c = session.container_path(&session_nix_store)?;

    // `nix-store --export` only exports the named paths, not their
    // references, so compute the closure explicitly or the import will fail
    // on missing references.
    let mut cmd = helper(session);
    cmd.arg("--").arg(&session_nix_store_c).arg("-qR");
    for path in &to_promote {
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

    info!(paths = ?to_promote, closure = closure_paths.len(), "exporting paths from the session store");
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_relative_etc_symlink() {
        assert_eq!(
            resolve_link(
                Path::new("/etc"),
                Path::new("../run/systemd/resolve/stub-resolv.conf")
            ),
            Path::new("/run/systemd/resolve/stub-resolv.conf")
        );
    }

    #[test]
    fn resolves_absolute_and_nested_symlink() {
        assert_eq!(
            resolve_link(
                Path::new("/etc"),
                Path::new("/run/systemd/resolve/resolv.conf")
            ),
            Path::new("/run/systemd/resolve/resolv.conf")
        );
        assert_eq!(
            resolve_link(Path::new("/etc"), Path::new("resolv.conf.bak")),
            Path::new("/etc/resolv.conf.bak")
        );
    }

    #[test]
    fn confines_workspaces_to_the_workspaces_directory() {
        let base = std::env::temp_dir().join(format!(
            "swing-confine-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let outside = std::env::temp_dir().join(format!(
            "swing-confine-outside-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(base.join("workspaces")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let ok = confine_workspace(&base.join("workspaces/one"), &base).unwrap();
        assert!(ok.ends_with("workspaces/one"));
        assert!(confine_workspace(&base.join("nix"), &base).is_err());

        std::os::unix::fs::symlink(&outside, base.join("workspaces/escape")).unwrap();
        assert!(confine_workspace(&base.join("workspaces/escape"), &base).is_err());

        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn shared_ancestors_are_traversable_but_not_listable() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("data");
        let nested = root.join("workspaces").join("one");
        std::fs::create_dir_all(&nested).unwrap();
        make_ancestors_traversable(&nested, &root).unwrap();
        for dir in [&root, &root.join("workspaces")] {
            let mode = std::fs::metadata(dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o711, "{}", dir.display());
        }
    }
}
