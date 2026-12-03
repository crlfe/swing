use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use bytes::Bytes;
use futures::Stream;
use swing_core::{
    read_frame, write_frame, ErrorBody, Frame, Hello, Kind, Request, Response, Role, StreamData,
    VERSION,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, Mutex};

/// A multiplexed connection to a supervisor, over a Unix socket or a
/// virtio-serial character device exposed by QEMU.
#[derive(Clone)]
pub struct Client {
    tx: mpsc::Sender<Frame>,
    pending: Arc<Mutex<HashMap<u32, mpsc::Sender<Frame>>>>,
    next: Arc<AtomicU32>,
}

impl Client {
    #[allow(dead_code)]
    pub async fn connect(socket: &Path) -> Result<Self> {
        let stream = UnixStream::connect(socket)
            .await
            .with_context(|| format!("connecting to supervisor at {}", socket.display()))?;
        Self::connect_stream(stream).await
    }

    /// Adopt an already-connected stream (for an inherited fd or chardev).
    pub async fn connect_stream(mut stream: UnixStream) -> Result<Self> {
        handshake(&mut stream).await?;
        Ok(Self::from_stream(stream))
    }

    fn from_stream(stream: UnixStream) -> Self {
        let (mut reader, mut writer) = stream.into_split();
        let (tx, mut rx) = mpsc::channel::<Frame>(256);

        tokio::spawn(async move {
            while let Some(frame) = rx.recv().await {
                if write_frame(&mut writer, &frame).await.is_err() {
                    break;
                }
            }
        });

        let pending: Arc<Mutex<HashMap<u32, mpsc::Sender<Frame>>>> = Default::default();
        let pending_reader = pending.clone();
        tokio::spawn(async move {
            loop {
                let frame = match read_frame(&mut reader).await {
                    Ok(Some(f)) => f,
                    Ok(None) => break,
                    Err(_) => break,
                };
                let id = frame.stream;
                let terminal = frame.kind == Kind::Err
                    || (frame.kind == Kind::Resp && !is_exec_started(&frame));
                let sender = pending_reader.lock().await.get(&id).cloned();
                if let Some(sender) = sender {
                    // Backpressure rather than dropping frames: dropping the
                    // terminal ExecExit frame would hang the caller forever.
                    let _ = sender.send(frame).await;
                }
                if terminal {
                    pending_reader.lock().await.remove(&id);
                }
            }
            // Closing every sender lets in-flight streams finish.
            pending_reader.lock().await.clear();
        });

        Self {
            tx,
            pending,
            next: Arc::new(AtomicU32::new(1)),
        }
    }

    fn next_stream(&self) -> u32 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }

    async fn start(&self, request: &Request) -> Result<(u32, mpsc::Receiver<Frame>)> {
        let id = self.next_stream();
        let (tx, rx) = mpsc::channel(128);
        self.pending.lock().await.insert(id, tx);
        let frame = Frame::encode(id, Kind::Req, request)?;
        self.tx
            .send(frame)
            .await
            .map_err(|_| anyhow::anyhow!("supervisor connection closed"))?;
        Ok((id, rx))
    }

    pub async fn request(&self, request: &Request) -> Result<Response> {
        let (id, mut rx) = self.start(request).await?;
        loop {
            match rx.recv().await {
                Some(frame) if frame.kind == Kind::Resp => {
                    let response: Response = frame.decode()?;
                    self.pending.lock().await.remove(&id);
                    return Ok(response);
                }
                Some(frame) if frame.kind == Kind::Err => {
                    let e: ErrorBody = frame.decode()?;
                    self.pending.lock().await.remove(&id);
                    bail!("{}: {}", e.code, e.message);
                }
                Some(_) => continue,
                None => bail!("supervisor connection closed"),
            }
        }
    }

    /// Streams stdout/stderr of a command as raw bytes.
    pub fn exec(&self, request: Request) -> impl Stream<Item = std::io::Result<Bytes>> {
        let client = self.clone();
        async_stream::try_stream! {
            let (id, mut rx) = client.start(&request).await.map_err(to_io)?;
            loop {
                match rx.recv().await {
                    Some(frame) if frame.kind == Kind::Data => {
                        let data: StreamData = frame.decode().map_err(to_io)?;
                        match data {
                            StreamData::Stdout(b) | StreamData::Stderr(b) => yield Bytes::from(b),
                            StreamData::Stdin(_) => {}
                        }
                    }
                    Some(frame) if frame.kind == Kind::Resp => {
                        let response: Response = frame.decode().map_err(to_io)?;
                        if matches!(response, Response::ExecExit { .. }) {
                            break;
                        }
                    }
                    Some(frame) if frame.kind == Kind::Err => {
                        let e: ErrorBody = frame.decode().map_err(to_io)?;
                        yield Bytes::from(format!("\n[{}] {}\n", e.code, e.message));
                        break;
                    }
                    Some(_) => {}
                    None => break,
                }
            }
            client.pending.lock().await.remove(&id);
        }
    }
}

fn to_io(e: anyhow::Error) -> std::io::Error {
    std::io::Error::other(format!("{e:#}"))
}

fn is_exec_started(frame: &Frame) -> bool {
    frame
        .decode::<Response>()
        .map(|r| matches!(r, Response::ExecStarted { .. }))
        .unwrap_or(false)
}

async fn handshake<S>(stream: &mut S) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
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
        .context("supervisor closed during handshake")?;
    match frame.kind {
        Kind::HelloAck => Ok(()),
        Kind::Err => {
            let e: ErrorBody = frame.decode()?;
            bail!("supervisor rejected handshake: {} ({})", e.message, e.code)
        }
        other => bail!("unexpected handshake frame {other:?}"),
    }
}
