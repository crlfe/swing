use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use anyhow::{anyhow, bail, Context, Result};
use swing_core::{
    read_frame, write_frame, ErrorBody, Frame, Hello, Kind, Request, Response, Role, VERSION,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, Mutex};

pub mod fd;

/// A failed request. `code` is set when the peer sent an `Err` frame, so
/// callers can map error classes without parsing the message.
#[derive(Debug)]
pub struct RequestError {
    code: Option<String>,
    message: String,
    source: Option<anyhow::Error>,
}

impl RequestError {
    fn remote(e: ErrorBody) -> Self {
        Self {
            code: Some(e.code),
            message: e.message,
            source: None,
        }
    }

    fn transport(e: anyhow::Error) -> Self {
        Self {
            code: None,
            message: format!("{e:#}"),
            source: Some(e),
        }
    }

    pub fn code(&self) -> Option<&str> {
        self.code.as_deref()
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for RequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.code {
            Some(code) => write!(f, "{code}: {}", self.message),
            None => f.write_str(&self.message),
        }
    }
}

impl std::error::Error for RequestError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source
            .as_ref()
            .map(|e| e.as_ref() as &(dyn std::error::Error + 'static))
    }
}

/// A multiplexed SWP client. It can wrap a Unix socket, an inherited fd, a
/// virtio-serial chardev, SSH stdio, or any other byte stream.
#[derive(Clone)]
pub struct Client {
    tx: mpsc::Sender<Frame>,
    pending: Arc<Mutex<HashMap<u32, mpsc::Sender<Frame>>>>,
    next: Arc<AtomicU32>,
}

pub struct Stream {
    pub id: u32,
    pub rx: mpsc::Receiver<Frame>,
    tx: mpsc::Sender<Frame>,
}

impl Stream {
    pub async fn send_frame(&self, frame: Frame) -> Result<()> {
        self.tx
            .send(frame)
            .await
            .map_err(|_| anyhow!("control channel closed"))
    }

    pub async fn send<T: serde::Serialize>(&self, kind: Kind, message: &T) -> Result<()> {
        self.send_frame(Frame::encode(self.id, kind, message)?)
            .await
    }

    pub async fn recv(&mut self) -> Option<Frame> {
        self.rx.recv().await
    }

    pub async fn reset(&self) -> Result<()> {
        self.send_frame(Frame::empty(self.id, Kind::Reset)).await
    }
}

impl Client {
    pub async fn connect_stream<S>(mut stream: S) -> Result<Self>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        handshake(&mut stream).await?;
        Ok(Self::from_stream(stream))
    }

    pub fn from_stream<S>(stream: S) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (mut reader, mut writer) = tokio::io::split(stream);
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
                    _ => break,
                };
                let id = frame.stream;
                let terminal = frame.kind == Kind::Err
                    || (frame.kind == Kind::Resp && !is_non_terminal_response(&frame));
                let sender = pending_reader.lock().await.get(&id).cloned();
                if let Some(sender) = sender {
                    // Backpressure, not frame dropping: a dropped ExecExit
                    // would hang the caller forever.
                    let _ = sender.send(frame).await;
                }
                if terminal {
                    pending_reader.lock().await.remove(&id);
                }
            }
            pending_reader.lock().await.clear();
        });

        Self {
            tx,
            pending,
            next: Arc::new(AtomicU32::new(1)),
        }
    }

    /// Send a frame on the shared connection. The frame's stream id selects
    /// the destination logical stream.
    pub async fn send_frame(&self, frame: Frame) -> Result<()> {
        self.tx
            .send(frame)
            .await
            .map_err(|_| anyhow!("control channel closed"))
    }

    fn next_stream(&self) -> u32 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }

    /// Open a logical stream and send its request. Frames for that stream are
    /// delivered by the returned `Stream`.
    pub async fn open_stream(&self, request: &Request) -> Result<Stream> {
        let id = self.next_stream();
        let (stream_tx, rx) = mpsc::channel(128);
        self.pending.lock().await.insert(id, stream_tx);
        let frame = Frame::encode(id, Kind::Req, request)?;
        self.tx
            .send(frame)
            .await
            .map_err(|_| anyhow!("control channel closed"))?;
        // Outbound frames go to the connection writer; `rx` receives only the
        // frames routed back to this stream.
        Ok(Stream {
            id,
            rx,
            tx: self.tx.clone(),
        })
    }

    pub async fn request(&self, request: &Request) -> Result<Response, RequestError> {
        let mut stream = self
            .open_stream(request)
            .await
            .map_err(RequestError::transport)?;
        loop {
            match stream.recv().await {
                Some(frame) if frame.kind == Kind::Resp => {
                    let response: Response = frame.decode().map_err(RequestError::transport)?;
                    return Ok(response);
                }
                Some(frame) if frame.kind == Kind::Err => {
                    let e: ErrorBody = frame.decode().map_err(RequestError::transport)?;
                    return Err(RequestError::remote(e));
                }
                Some(_) => continue,
                None => return Err(RequestError::transport(anyhow!("control channel closed"))),
            }
        }
    }
}

fn is_non_terminal_response(frame: &Frame) -> bool {
    frame
        .decode::<Response>()
        .map(|r| matches!(r, Response::ExecStarted { .. } | Response::Listening { .. }))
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
        .context("control channel closed during handshake")?;
    match frame.kind {
        Kind::HelloAck => Ok(()),
        Kind::Err => {
            let e: ErrorBody = frame.decode()?;
            bail!("handshake rejected: {} ({})", e.message, e.code)
        }
        other => bail!("unexpected handshake frame {other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use swing_core::{Hello, Request, Response, Role, StreamData, TokenNotice, VERSION};

    #[tokio::test]
    async fn stream_sends_go_to_the_wire_and_receives_route_back() {
        let (client_io, mut server_io) = tokio::io::duplex(4096);

        let server = tokio::spawn(async move {
            let hello = read_frame(&mut server_io).await.unwrap().unwrap();
            assert_eq!(hello.kind, Kind::Hello);
            write_frame(
                &mut server_io,
                &Frame::encode(
                    0,
                    Kind::HelloAck,
                    &Hello {
                        version: VERSION,
                        role: Role::Supervisor,
                    },
                )
                .unwrap(),
            )
            .await
            .unwrap();

            let req = read_frame(&mut server_io).await.unwrap().unwrap();
            assert_eq!(req.kind, Kind::Req);
            write_frame(
                &mut server_io,
                &Frame::encode(
                    req.stream,
                    Kind::Data,
                    &StreamData::Stdout(b"from-server".to_vec()),
                )
                .unwrap(),
            )
            .await
            .unwrap();

            // The client's outbound frame must arrive on the wire, not loop
            // back into its own per-stream receiver.
            let sent = read_frame(&mut server_io).await.unwrap().unwrap();
            assert_eq!(sent.kind, Kind::Data);
            assert_eq!(sent.stream, req.stream);
            match sent.decode::<StreamData>().unwrap() {
                StreamData::Stdin(b) => assert_eq!(b, b"from-client"),
                other => panic!("unexpected data {other:?}"),
            }

            write_frame(
                &mut server_io,
                &Frame::encode(req.stream, Kind::Resp, &Response::Ok).unwrap(),
            )
            .await
            .unwrap();
        });

        let client = Client::connect_stream(client_io).await.unwrap();
        let mut stream = client.open_stream(&Request::StoreStatus).await.unwrap();

        let frame = stream.recv().await.unwrap();
        assert_eq!(frame.kind, Kind::Data);
        match frame.decode::<StreamData>().unwrap() {
            StreamData::Stdout(b) => assert_eq!(b, b"from-server"),
            other => panic!("unexpected data {other:?}"),
        }

        stream
            .send(Kind::Data, &StreamData::Stdin(b"from-client".to_vec()))
            .await
            .unwrap();

        let frame = stream.recv().await.unwrap();
        assert_eq!(frame.kind, Kind::Resp);

        server.await.unwrap();
    }

    #[tokio::test]
    async fn request_preserves_remote_error_code() {
        let (client_io, mut server_io) = tokio::io::duplex(4096);

        let server = tokio::spawn(async move {
            let _hello = read_frame(&mut server_io).await.unwrap().unwrap();
            write_frame(
                &mut server_io,
                &Frame::encode(
                    0,
                    Kind::HelloAck,
                    &Hello {
                        version: VERSION,
                        role: Role::Supervisor,
                    },
                )
                .unwrap(),
            )
            .await
            .unwrap();

            let req = read_frame(&mut server_io).await.unwrap().unwrap();
            write_frame(
                &mut server_io,
                &Frame::encode(
                    req.stream,
                    Kind::Err,
                    &ErrorBody::new("not_found", "no such container"),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        });

        let client = Client::connect_stream(client_io).await.unwrap();
        let err = client
            .request(&Request::ListContainers)
            .await
            .expect_err("request should fail");

        assert_eq!(err.code(), Some("not_found"));
        assert_eq!(err.message(), "no such container");
        assert_eq!(err.to_string(), "not_found: no such container");

        server.await.unwrap();
    }

    #[tokio::test]
    async fn listening_response_and_tokens_keep_the_stream_open() {
        let (client_io, mut server_io) = tokio::io::duplex(4096);

        let server = tokio::spawn(async move {
            let _hello = read_frame(&mut server_io).await.unwrap().unwrap();
            write_frame(
                &mut server_io,
                &Frame::encode(
                    0,
                    Kind::HelloAck,
                    &Hello {
                        version: VERSION,
                        role: Role::Supervisor,
                    },
                )
                .unwrap(),
            )
            .await
            .unwrap();

            let req = read_frame(&mut server_io).await.unwrap().unwrap();
            for frame in [
                Frame::encode(req.stream, Kind::Resp, &Response::Listening { port: 1234 }).unwrap(),
                Frame::encode(
                    req.stream,
                    Kind::Token,
                    &TokenNotice {
                        listener: req.stream,
                        token: "abc123".into(),
                    },
                )
                .unwrap(),
                Frame::encode(req.stream, Kind::Resp, &Response::Ok).unwrap(),
            ] {
                write_frame(&mut server_io, &frame).await.unwrap();
            }
        });

        let client = Client::connect_stream(client_io).await.unwrap();
        let mut stream = client
            .open_stream(&Request::ListenTcp {
                container: "test".into(),
                port: 0,
            })
            .await
            .unwrap();

        let frame = stream.recv().await.unwrap();
        assert!(matches!(
            frame.decode::<Response>().unwrap(),
            Response::Listening { port: 1234 }
        ));

        let frame = stream.recv().await.unwrap();
        assert_eq!(frame.kind, Kind::Token);
        let notice: TokenNotice = frame.decode().unwrap();
        assert_eq!(notice.listener, stream.id);
        assert_eq!(notice.token, "abc123");

        let frame = stream.recv().await.unwrap();
        assert!(matches!(frame.decode::<Response>().unwrap(), Response::Ok));

        server.await.unwrap();
    }
}
