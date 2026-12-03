use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::Parser;
use swing_core::{
    now_ms, read_frame, write_frame, ContainerInfo, ContainerSpec, ContainerStatus, ErrorBody,
    Frame, Hello, Kind, Network, Request, Response, Role, Tier, VERSION,
};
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
}

type State = Arc<Mutex<HashMap<String, Container>>>;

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

    loop {
        let (stream, _) = match listener.accept().await {
            Ok(v) => v,
            Err(e) => {
                error!("accept failed: {e}");
                continue;
            }
        };
        let state = state.clone();
        let args = Args {
            socket: args.socket.clone(),
            executor: args.executor.clone(),
            data_dir: args.data_dir.clone(),
            unsafe_direct: args.unsafe_direct,
        };
        tokio::spawn(async move {
            if let Err(e) = handle(stream, state, args).await {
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

async fn handle(mut stream: UnixStream, state: State, args: Args) -> Result<()> {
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
            let result = create_container(spec, &state, &args).await;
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
        Request::Promote { paths, .. } => {
            let resp = Frame::encode(stream_id, Kind::Resp, &Response::Promoted { paths })?;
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

async fn create_container(
    spec: ContainerSpec,
    state: &State,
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

    let rootfs = spec
        .rootfs
        .clone()
        .or_else(|| std::env::var("SWING_ROOTFS").ok());

    let child = if args.unsafe_direct {
        spawn_direct(&args.executor, &control_socket, &workspace)?
    } else {
        spawn_bwrap(
            &args.executor,
            &control_socket,
            &workspace,
            rootfs.as_deref(),
            spec.network,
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
    };

    // Wait for the executor to start listening, and fail fast if it died.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if container.control_socket.exists() {
            if UnixStream::connect(&container.control_socket).await.is_ok() {
                break;
            }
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

fn spawn_direct(executor: &Path, socket: &Path, workspace: &Path) -> Result<Child> {
    let child = Command::new(executor)
        .env("SWING_CONTROL_SOCK", socket)
        .env("SWING_WORKSPACE", workspace)
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("starting executor {}", executor.display()))?;
    Ok(child)
}

fn spawn_bwrap(
    executor: &Path,
    socket: &Path,
    workspace: &Path,
    rootfs: Option<&str>,
    network: Network,
) -> Result<Child> {
    let runtime_dir = socket.parent().context("control socket has no parent")?;
    let mut cmd = Command::new("bwrap");
    cmd.arg("--unshare-all")
        .arg("--die-with-parent")
        .arg("--new-session")
        .arg("--clearenv")
        .arg("--cap-drop")
        .arg("ALL")
        // bwrap applies PR_SET_NO_NEW_PRIVS itself.
        .arg("--proc")
        .arg("/proc")
        .arg("--dev")
        .arg("/dev")
        .arg("--tmpfs")
        .arg("/tmp");

    if network == Network::Unrestricted {
        cmd.arg("--share-net");
    }

    match rootfs {
        Some(root) => {
            cmd.arg("--bind").arg(root).arg("/");
            let exec_in_container = "/bin/swing-executor";
            cmd.arg("--ro-bind").arg(executor).arg(exec_in_container);
            cmd.arg("--bind")
                .arg(workspace)
                .arg("/workspace")
                .arg("--bind")
                .arg(runtime_dir)
                .arg("/run/swing")
                .arg("--setenv")
                .arg("SWING_CONTROL_SOCK")
                .arg("/run/swing/control.sock")
                .arg("--setenv")
                .arg("SWING_WORKSPACE")
                .arg("/workspace")
                .arg("--setenv")
                .arg("PATH")
                .arg("/bin:/usr/bin")
                .arg("--setenv")
                .arg("HOME")
                .arg("/workspace")
                .arg("--")
                .arg(exec_in_container);
        }
        None => {
            // M0 fallback: no Nix-built rootfs yet. Bind the host filesystem
            // read-only and rely on the workspace for writes. This is replaced
            // by a minimal closure in M1.
            cmd.arg("--ro-bind").arg("/").arg("/");
            cmd.arg("--bind")
                .arg(workspace)
                .arg("/workspace")
                .arg("--bind")
                .arg(runtime_dir)
                .arg("/run/swing")
                .arg("--setenv")
                .arg("SWING_CONTROL_SOCK")
                .arg("/run/swing/control.sock")
                .arg("--setenv")
                .arg("SWING_WORKSPACE")
                .arg("/workspace")
                .arg("--setenv")
                .arg("PATH")
                .arg("/usr/local/bin:/usr/bin:/bin")
                .arg("--setenv")
                .arg("HOME")
                .arg("/workspace")
                .arg("--")
                .arg(executor);
        }
    }

    let child = cmd.kill_on_drop(true).spawn().context("starting bwrap")?;
    Ok(child)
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
