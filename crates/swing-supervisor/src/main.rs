use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::Parser;
use swing_core::{
    now_ms, read_frame, write_frame, ContainerInfo, ContainerSpec, ContainerStatus, ErrorBody,
    Frame, Hello, Kind, Network, Request, Response, Role, StoreStatus, Tier, VERSION,
};
use swing_store::Layout;
use tokio::net::{UnixListener, UnixStream};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tracing::{error, info, warn};

#[derive(Parser, Debug)]
struct Args {
    #[arg(long)]
    socket: PathBuf,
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

    if let Some(parent) = args.socket.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let _ = std::fs::remove_file(&args.socket);
    let listener = UnixListener::bind(&args.socket)
        .with_context(|| format!("binding {}", args.socket.display()))?;
    info!(socket = %args.socket.display(), "supervisor listening");

    let state: State = Arc::new(Mutex::new(HashMap::new()));
    let store_lock: StoreLock = Arc::new(Mutex::new(()));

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
        let args = Args {
            socket: args.socket.clone(),
            executor: args.executor.clone(),
            data_dir: args.data_dir.clone(),
            unsafe_direct: args.unsafe_direct,
        };
        tokio::spawn(async move {
            if let Err(e) = handle(stream, state, store_lock, args).await {
                warn!("connection ended: {e:#}");
            }
        });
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

async fn handle(
    mut stream: UnixStream,
    state: State,
    store_lock: StoreLock,
    args: Args,
) -> Result<()> {
    handshake(&mut stream).await?;

    let frame = match read_frame(&mut stream).await? {
        Some(f) => f,
        None => return Ok(()),
    };
    if frame.kind != Kind::Req {
        bail!("expected request, got {:?}", frame.kind);
    }
    let request: Request = frame.decode()?;
    let stream_id = frame.stream;
    let forward = request.clone();

    match request {
        Request::ListContainers => {
            let guard = state.lock().await;
            let mut infos: Vec<ContainerInfo> = guard.values().map(|c| c.info.clone()).collect();
            infos.sort_by(|a, b| a.created_at_ms.cmp(&b.created_at_ms));
            let resp = Frame::encode(stream_id, Kind::Resp, &Response::Containers(infos))?;
            write_frame(&mut stream, &resp).await?;
        }
        Request::CreateContainer(spec) => {
            let result = create_container(spec, &state, &store_lock, &args).await;
            let resp = match result {
                Ok(info) => Frame::encode(stream_id, Kind::Resp, &Response::Container(info))?,
                Err(e) => Frame::encode(
                    stream_id,
                    Kind::Err,
                    &ErrorBody::new("create_failed", format!("{e:#}")),
                )?,
            };
            write_frame(&mut stream, &resp).await?;
        }
        Request::DestroyContainer { container } => {
            let mut guard = state.lock().await;
            if let Some(mut c) = guard.remove(&container) {
                let _ = c.child.kill().await;
                let _ = c.child.wait().await;
                let _ = std::fs::remove_dir_all(&c.runtime_dir);
                let resp = Frame::encode(stream_id, Kind::Resp, &Response::Ok)?;
                write_frame(&mut stream, &resp).await?;
            } else {
                let resp = Frame::encode(
                    stream_id,
                    Kind::Err,
                    &ErrorBody::new("not_found", "no such container"),
                )?;
                write_frame(&mut stream, &resp).await?;
            }
        }
        Request::Fs { container, .. } | Request::Exec { container, .. } => {
            let socket = {
                let guard = state.lock().await;
                match guard.get(&container) {
                    Some(c) => c.control_socket.clone(),
                    None => {
                        drop(guard);
                        let resp = Frame::encode(
                            stream_id,
                            Kind::Err,
                            &ErrorBody::new("not_found", "no such container"),
                        )?;
                        write_frame(&mut stream, &resp).await?;
                        return Ok(());
                    }
                }
            };
            proxy(&mut stream, stream_id, &socket, forward).await?;
        }
        Request::Bootstrap => {
            let base = base_store(&args);
            let result = bootstrap(&base, &args.data_dir.join("cache"), &store_lock).await;
            let resp = match result {
                Ok(status) => Frame::encode(stream_id, Kind::Resp, &Response::StoreStatus(status))?,
                Err(e) => Frame::encode(
                    stream_id,
                    Kind::Err,
                    &ErrorBody::new("bootstrap_failed", format!("{e:#}")),
                )?,
            };
            write_frame(&mut stream, &resp).await?;
        }
        Request::StoreStatus => {
            let base = base_store(&args);
            let resp = Frame::encode(
                stream_id,
                Kind::Resp,
                &Response::StoreStatus(store_status(&base)),
            )?;
            write_frame(&mut stream, &resp).await?;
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
            let resp = match result {
                Ok(paths) => Frame::encode(stream_id, Kind::Resp, &Response::Promoted { paths })?,
                Err(e) => Frame::encode(
                    stream_id,
                    Kind::Err,
                    &ErrorBody::new("promote_failed", format!("{e:#}")),
                )?,
            };
            write_frame(&mut stream, &resp).await?;
        }
    }
    Ok(())
}

async fn proxy(
    host: &mut UnixStream,
    host_stream: u32,
    socket: &Path,
    request: Request,
) -> Result<()> {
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
                let resp = Frame::encode(
                    host_stream,
                    Kind::Err,
                    &ErrorBody::new("executor", format!("{e:#}")),
                )?;
                write_frame(host, &resp).await?;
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
        if write_frame(host, &out).await.is_err() {
            break;
        }
        if terminal {
            break;
        }
    }
    Ok(())
}

struct SandboxStore {
    /// Host path to bind at /nix.
    session_root: PathBuf,
    /// /nix/store/<nix>/bin, for PATH.
    nix_bin: Option<String>,
    /// /nix/store/<cacert>/...
    cacert: Option<String>,
}

async fn create_container(
    spec: ContainerSpec,
    state: &State,
    store_lock: &StoreLock,
    args: &Args,
) -> Result<ContainerInfo> {
    if spec.tier == Tier::VmContainer {
        bail!("VM tiers are not implemented by the host supervisor");
    }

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
    // Make the executor available inside the sandbox at /run/swing/bin.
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
    let session = Layout::new(runtime_dir.join("nix"));
    session.ensure()?;
    if base.is_bootstrapped() {
        let _guard = store_lock.lock().await;
        swing_store::materialize_session(&base, &session).await?;
    }

    let nix_bin = base
        .nix()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .and_then(|dir| base.container_path(&dir).ok());
    let cacert = base.cacert().and_then(|p| base.container_path(&p).ok());
    let store = SandboxStore {
        session_root: session.root().to_path_buf(),
        nix_bin,
        cacert,
    };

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

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if container.control_socket.exists()
            && UnixStream::connect(&container.control_socket).await.is_ok()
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
        // In direct mode /nix is the host's, so this is best-effort only.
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

    if let Some(root) = rootfs {
        cmd.arg("--bind").arg(root).arg("/");
    } else {
        // A minimal root built from the host toolchain. The workspace and Nix
        // store are the only writable paths.
        for dir in ["/usr", "/bin", "/sbin", "/lib", "/lib64", "/etc"] {
            if Path::new(dir).exists() {
                cmd.arg("--ro-bind").arg(dir).arg(dir);
            }
        }
    }

    cmd.arg("--bind")
        .arg(&store.session_root)
        .arg("/nix")
        .arg("--dir")
        .arg("/run/swing")
        .arg("--bind")
        .arg(runtime_dir)
        .arg("/run/swing")
        .arg("--dir")
        .arg("/workspace")
        .arg("--bind")
        .arg(workspace)
        .arg("/workspace");

    let path = match &store.nix_bin {
        Some(bin) => format!("{bin}:/usr/local/bin:/usr/bin:/bin"),
        None => "/usr/local/bin:/usr/bin:/bin".to_string(),
    };
    cmd.arg("--setenv")
        .arg("PATH")
        .arg(path)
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
        .arg("sandbox = false\nexperimental-features = nix-command flakes\nbuild-users-group =\n")
        .arg("--setenv")
        .arg("SWING_CONTROL_SOCK")
        .arg("/run/swing/control.sock")
        .arg("--setenv")
        .arg("SWING_WORKSPACE")
        .arg("/workspace");

    if let Some(cacert) = &store.cacert {
        cmd.arg("--setenv")
            .arg("NIX_SSL_CERT_FILE")
            .arg(cacert)
            .arg("--setenv")
            .arg("SSL_CERT_FILE")
            .arg(cacert);
    }

    cmd.arg("--").arg("/run/swing/bin/swing-executor");

    let child = cmd.kill_on_drop(true).spawn().context("starting bwrap")?;
    Ok(child)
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

    info!(paths = ?paths, "exporting paths from the session store");
    let mut cmd = helper(session);
    cmd.arg("--").arg(&session_nix_store_c).arg("--export");
    for path in paths {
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

    // Keep the session's database consistent with the new base entries.
    Ok(paths.to_vec())
}

async fn handshake(stream: &mut UnixStream) -> Result<()> {
    let frame = read_frame(stream)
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
        write_frame(stream, &err).await?;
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
    write_frame(stream, &ack).await?;
    Ok(())
}

async fn client_handshake(stream: &mut UnixStream) -> Result<()> {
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
