mod egress;
mod ingress;
mod nodes;
mod server;
mod supervisor_client;
mod tunnel;

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use clap::Parser;
use swing_core::{paths, Event, VERSION};
use tracing::info;

use nodes::Node;
use server::AppState;
use supervisor_client::Client;

#[derive(Parser, Debug)]
#[command(name = "swing", version, about = "Hermetic development environments")]
struct Args {
    /// Port to bind on 127.0.0.1. 0 chooses a free port.
    #[arg(long, default_value_t = 0)]
    port: u16,
    /// Override the data directory.
    #[arg(long, env = "SWING_DATA_DIR")]
    data_dir: Option<PathBuf>,
    /// Open the URL in the default browser.
    #[arg(long)]
    open: bool,
    /// Test-only: run containers without bwrap.
    #[arg(long, env = "SWING_UNSAFE_DIRECT")]
    unsafe_direct: bool,
}

struct InstanceLock {
    path: PathBuf,
}

impl InstanceLock {
    fn acquire(runtime_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(runtime_dir)?;
        let path = runtime_dir.join("swing.lock");
        for attempt in 0..2 {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut file) => {
                    use std::io::Write;
                    let _ = writeln!(file, "{}", std::process::id());
                    return Ok(Self { path });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let stale = std::fs::read_to_string(&path)
                        .ok()
                        .and_then(|s| s.trim().parse::<u32>().ok())
                        .map(|pid| !Path::new(&format!("/proc/{pid}")).exists())
                        .unwrap_or(true);
                    if stale && attempt == 0 {
                        let _ = std::fs::remove_file(&path);
                        continue;
                    }
                    let pid = std::fs::read_to_string(&path).unwrap_or_default();
                    bail!("another swing instance is running (pid {})", pid.trim());
                }
                Err(e) => return Err(e).context("creating instance lock"),
            }
        }
        bail!("could not acquire instance lock")
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let args = Args::parse();
    let data_dir = args.data_dir.clone().unwrap_or_else(paths::data_dir);
    server::ensure_dirs(&data_dir)?;

    let runtime_dir = paths::runtime_dir();
    let _lock = InstanceLock::acquire(&runtime_dir)?;

    let supervisor_bin = match std::env::var("SWING_SUPERVISOR_BIN") {
        Ok(path) => PathBuf::from(path),
        Err(_) => host_supervisor_bin()?,
    };

    let (client_stream, child_stream) =
        tokio::net::UnixStream::pair().context("creating the supervisor channel")?;
    let mut supervisor =
        server::start_supervisor(&supervisor_bin, child_stream, &data_dir, args.unsafe_direct)
            .await?;

    let token = server::random_token();
    let events = server::new_event_channel();
    let client = Client::connect_stream(client_stream)
        .await
        .context("connecting to the host supervisor")?;
    let host = Node {
        id: "host".into(),
        kind: swing_core::NodeKind::Physical,
        image: None,
        client,
        vm: None,
    };
    let guest_bin_dir = nodes::guest_bin_dir();
    if guest_bin_dir.is_none() {
        tracing::warn!("guest binaries not found; VM image builds will fail");
    }
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, args.port))
        .await
        .context("binding the local HTTP server")?;
    let addr = listener.local_addr()?;

    let state = AppState {
        token: token.clone(),
        events,
        log: Default::default(),
        data_dir: data_dir.clone(),
        version: server::version(),
        nodes: Default::default(),
        containers: Default::default(),
        egress: Default::default(),
        ingress: Default::default(),
        port: addr.port(),
        guest_bin_dir,
    };
    state.nodes.lock().await.push(host);
    let url = format!("http://swing.localhost:{}/?token={}", addr.port(), token);

    server::emit(
        &state,
        Event::ServerStarted {
            version: server::version().to_string(),
        },
    )
    .await;

    println!("swing {}\n{url}", server::version());
    if args.open {
        let _ = std::process::Command::new("xdg-open").arg(&url).spawn();
    }

    let app = server::build_router(state);
    info!(%addr, "http server listening");

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("serving HTTP")?;

    let _ = supervisor.kill().await;
    let _ = supervisor.wait().await;
    Ok(())
}

fn host_supervisor_bin() -> Result<PathBuf> {
    let dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    let mut candidates = Vec::new();
    for supervisor in [
        dir.join("swing-supervisor"),
        dir.join("guest").join("swing-supervisor"),
    ] {
        let executor = supervisor.with_file_name("swing-executor");
        if supervisor.is_file()
            && executor.is_file()
            && binary_version(&supervisor) == Some(VERSION)
            && binary_version(&executor) == Some(VERSION)
        {
            return Ok(supervisor);
        }
        candidates.push((supervisor, executor));
    }

    let described = candidates
        .iter()
        .map(|(supervisor, executor)| {
            format!(
                "{} + {}",
                supervisor.display(),
                executor.file_name().unwrap_or_default().to_string_lossy()
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    bail!(
        "no compatible swing-supervisor/swing-executor pair (protocol {VERSION}) found; \
         looked at {described}. Run scripts/build-guest-bin.sh or set SWING_SUPERVISOR_BIN."
    )
}

fn binary_version(bin: &Path) -> Option<u16> {
    let output = std::process::Command::new(bin)
        .arg("--protocol-version")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()?.trim().parse().ok()
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c().await.ok();
    };
    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut sig) = signal(SignalKind::terminate()) {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}
