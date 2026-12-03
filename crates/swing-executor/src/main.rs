mod exec;
mod fs;

use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use swing_core::{
    read_frame, write_frame, ErrorBody, Frame, Hello, Kind, Request, Response, Role, VERSION,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use tracing::{info, warn};

use fs::SafeRoot;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let workspace = std::env::var("SWING_WORKSPACE").unwrap_or_else(|_| "/workspace".into());
    let root = SafeRoot::new(PathBuf::from(&workspace))
        .with_context(|| format!("opening workspace {workspace}"))?;
    info!(root = %root.root().display(), "executor starting");

    let fd: i32 = std::env::var("SWING_CONTROL_FD")
        .unwrap_or_else(|_| "3".into())
        .parse()
        .context("parsing SWING_CONTROL_FD")?;

    use std::os::unix::io::FromRawFd;
    let std_stream = unsafe { std::os::unix::net::UnixStream::from_raw_fd(fd) };
    std_stream
        .set_nonblocking(true)
        .context("setting the control fd nonblocking")?;
    // Container commands must never inherit the control channel.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
        return Err(std::io::Error::last_os_error()).context("setting CLOEXEC on the control fd");
    }
    let stream = UnixStream::from_std(std_stream).context("adopting the control fd")?;

    serve(stream, root).await
}

async fn serve(stream: UnixStream, root: SafeRoot) -> Result<()> {
    let (mut reader, mut writer) = stream.into_split();
    handshake(&mut reader, &mut writer).await?;

    let (tx, mut rx) = mpsc::channel::<Frame>(256);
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
                let root = root.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle_request(request, stream_id, &tx, &root).await {
                        if let Ok(frame) = Frame::encode(
                            stream_id,
                            Kind::Err,
                            &ErrorBody::new("executor", format!("{e:#}")),
                        ) {
                            let _ = tx.send(frame).await;
                        }
                    }
                });
            }
            Kind::Reset => { /* cancellation is handled in the exec/PTY layer later */ }
            Kind::Data => { /* stdout only for now; stdin is the PTY layer */ }
            _ => {}
        }
    }

    drop(tx);
    let _ = writer_task.await;
    Ok(())
}

async fn handle_request(
    request: Request,
    stream_id: u32,
    tx: &mpsc::Sender<Frame>,
    root: &SafeRoot,
) -> Result<()> {
    match request {
        Request::Fs { op, .. } => {
            let frame = match root.apply(op).await {
                Ok(result) => Frame::encode(stream_id, Kind::Resp, &Response::Fs(result))?,
                Err(e) => Frame::encode(
                    stream_id,
                    Kind::Err,
                    &ErrorBody::new(e.code(), e.to_string()),
                )?,
            };
            tx.send(frame)
                .await
                .map_err(|_| anyhow::anyhow!("control channel closed"))?;
        }
        Request::Exec { exec, .. } => {
            exec::run(exec, root, tx.clone(), stream_id).await?;
        }
        other => {
            let msg = format!("executor cannot handle {other:?}");
            let frame = Frame::encode(stream_id, Kind::Err, &ErrorBody::new("unsupported", msg))?;
            tx.send(frame)
                .await
                .map_err(|_| anyhow::anyhow!("control channel closed"))?;
        }
    }
    Ok(())
}

async fn handshake<R, W>(reader: &mut R, writer: &mut W) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let frame = read_frame(reader)
        .await?
        .context("control channel closed during handshake")?;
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
        write_frame(writer, &err).await?;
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
    write_frame(writer, &ack).await?;
    Ok(())
}
