mod exec;
mod fs;

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use swing_core::{
    read_frame, write_frame, ErrorBody, Frame, Hello, Kind, Request, Response, Role, VERSION,
};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;
use tracing::{error, info, warn};

use fs::SafeRoot;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let socket = std::env::var("SWING_CONTROL_SOCK").context("SWING_CONTROL_SOCK is not set")?;
    let workspace = std::env::var("SWING_WORKSPACE").unwrap_or_else(|_| "/workspace".into());

    let root = SafeRoot::new(PathBuf::from(&workspace))
        .with_context(|| format!("opening workspace {workspace}"))?;
    info!(root = %root.root().display(), "executor starting");

    prepare_socket_path(Path::new(&socket))?;
    let listener =
        UnixListener::bind(&socket).with_context(|| format!("binding control socket {socket}"))?;

    loop {
        let (stream, _) = match listener.accept().await {
            Ok(v) => v,
            Err(e) => {
                error!("accept failed: {e}");
                continue;
            }
        };
        let root = root.clone();
        tokio::spawn(async move {
            if let Err(e) = handle(stream, root).await {
                warn!("connection ended: {e:#}");
            }
        });
    }
}

fn prepare_socket_path(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    // A stale socket from a previous process is not an error.
    let _ = std::fs::remove_file(path);
    Ok(())
}

async fn handle(mut stream: UnixStream, root: SafeRoot) -> Result<()> {
    handshake(&mut stream).await?;

    let frame = match read_frame(&mut stream).await? {
        Some(f) => f,
        None => return Ok(()),
    };
    if frame.kind != Kind::Req {
        bail!("expected request, got {:?}", frame.kind);
    }
    let req: Request = frame.decode()?;
    let stream_id = frame.stream;

    match req {
        Request::Fs { op, .. } => {
            let resp = match root.apply(op).await {
                Ok(r) => Frame::encode(stream_id, Kind::Resp, &Response::Fs(r))?,
                Err(e) => Frame::encode(
                    stream_id,
                    Kind::Err,
                    &ErrorBody::new(e.code(), e.to_string()),
                )?,
            };
            write_frame(&mut stream, &resp).await?;
        }
        Request::Exec { exec, .. } => {
            let (tx, mut rx) = mpsc::channel::<Frame>(256);
            let (mut reader, writer) = stream.into_split();
            let writer_task = tokio::spawn(async move {
                let mut writer = writer;
                while let Some(frame) = rx.recv().await {
                    if write_frame(&mut writer, &frame).await.is_err() {
                        break;
                    }
                }
            });

            let run = exec::run(exec, &root, tx, stream_id);
            tokio::pin!(run);

            // Read until the command finishes, discarding stdin for now.
            let result = loop {
                tokio::select! {
                    r = &mut run => break r,
                    frame = read_frame(&mut reader) => {
                        match frame {
                            Ok(Some(f)) if f.kind == Kind::Reset => {
                                // Best-effort cancellation: the writer closing ends the command.
                            }
                            Ok(Some(_)) => {}
                            Ok(None) => {}
                            Err(_) => {}
                        }
                    }
                }
            };

            let _ = writer_task.await;
            if let Err(e) = result {
                error!("exec failed: {e:#}");
            }
        }
        other => {
            let msg = format!("executor cannot handle {other:?}");
            let frame = Frame::encode(stream_id, Kind::Err, &ErrorBody::new("unsupported", msg))?;
            write_frame(&mut stream, &frame).await?;
        }
    }
    Ok(())
}

async fn handshake(stream: &mut UnixStream) -> Result<()> {
    let frame = read_frame(stream)
        .await?
        .context("connection closed during handshake")?;
    if frame.kind != Kind::Hello {
        bail!("expected hello, got {:?}", frame.kind);
    }
    let hello: Hello = frame.decode()?;
    if hello.version != VERSION {
        let err = Frame::encode(
            frame.stream,
            Kind::Err,
            &ErrorBody::new(
                "version_mismatch",
                format!("client version {} != {}", hello.version, VERSION),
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
            role: Role::Executor,
        },
    )?;
    write_frame(stream, &ack).await?;
    Ok(())
}
