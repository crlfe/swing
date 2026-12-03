mod exec;
mod fs;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use swing_core::{
    accept_handshake, write_frame, ErrorBody, Frame, FrameReader, Kind, ReadMode, Request,
    Response, Role, StreamData, TerminalSize,
};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, Mutex};
use tracing::{info, warn};

use fs::SafeRoot;

type Inputs = Arc<Mutex<HashMap<u32, mpsc::Sender<exec::Input>>>>;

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
    let (reader, mut writer) = stream.into_split();
    let mut reader = FrameReader::new(reader, ReadMode::Stream);
    accept_handshake(&mut reader, &mut writer, Role::Executor).await?;

    let (tx, mut rx) = mpsc::channel::<Frame>(256);
    let writer_task = tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            if write_frame(&mut writer, &frame).await.is_err() {
                break;
            }
        }
    });

    let inputs: Inputs = Default::default();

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
                let root = root.clone();
                let inputs = inputs.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle_request(request, stream_id, &tx, &root, &inputs).await {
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
            Kind::Data => {
                if let Ok(StreamData::Stdin(data)) = frame.decode::<StreamData>() {
                    send_input(&inputs, frame.stream, exec::Input::Stdin(data)).await;
                }
            }
            Kind::Resize => {
                if let Ok(size) = frame.decode::<TerminalSize>() {
                    send_input(&inputs, frame.stream, exec::Input::Resize(size)).await;
                }
            }
            Kind::Reset => {
                send_input(&inputs, frame.stream, exec::Input::Reset).await;
            }
            _ => {}
        }
    }

    drop(tx);
    let _ = writer_task.await;
    Ok(())
}

async fn send_input(inputs: &Inputs, stream: u32, input: exec::Input) {
    let tx = inputs.lock().await.get(&stream).cloned();
    if let Some(tx) = tx {
        let _ = tx.send(input).await;
    }
}

async fn handle_request(
    request: Request,
    stream_id: u32,
    tx: &mpsc::Sender<Frame>,
    root: &SafeRoot,
    inputs: &Inputs,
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
            let (input_tx, input_rx) = mpsc::channel(32);
            inputs.lock().await.insert(stream_id, input_tx);
            let result = exec::run(exec, root, tx.clone(), stream_id, input_rx).await;
            inputs.lock().await.remove(&stream_id);
            result?;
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
