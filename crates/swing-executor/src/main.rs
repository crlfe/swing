mod exec;
mod fs;

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rand::RngCore;
use swing_core::{
    accept_handshake, write_frame, ErrorBody, Frame, FrameReader, Kind, ReadMode, Request,
    Response, Role, StreamData, TerminalSize, TokenNotice,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::sync::{mpsc, Mutex};
use tokio::time::interval;
use tracing::{info, warn};

use fs::SafeRoot;

const MAX_PENDING_TOKENS: usize = 16;
const TOKEN_TTL: Duration = Duration::from_secs(10);

enum RawInput {
    Data(Vec<u8>),
    Close,
}

struct Pending {
    socket: TcpStream,
    listener: u32,
    created: Instant,
}

#[derive(Default)]
struct Streams {
    exec: HashMap<u32, mpsc::Sender<exec::Input>>,
    raw: HashMap<u32, mpsc::Sender<RawInput>>,
    listeners: HashMap<u32, mpsc::Sender<()>>,
    pending: HashMap<String, Pending>,
}

type SharedStreams = Arc<Mutex<Streams>>;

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

    let streams: SharedStreams = Default::default();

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
                let streams = streams.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle_request(request, stream_id, &tx, &root, &streams).await {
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
            Kind::Data => match frame.decode::<StreamData>() {
                Ok(StreamData::Stdin(data)) => {
                    send_exec(&streams, frame.stream, exec::Input::Stdin(data)).await;
                }
                Ok(StreamData::Raw(data)) => {
                    send_raw(&streams, frame.stream, RawInput::Data(data)).await;
                }
                _ => {}
            },
            Kind::Resize => {
                if let Ok(size) = frame.decode::<TerminalSize>() {
                    send_exec(&streams, frame.stream, exec::Input::Resize(size)).await;
                }
            }
            Kind::Reset => {
                send_exec(&streams, frame.stream, exec::Input::Reset).await;
                send_raw(&streams, frame.stream, RawInput::Close).await;
                close_listener(&streams, frame.stream).await;
            }
            _ => {}
        }
    }

    drop(tx);
    let _ = writer_task.await;
    Ok(())
}

async fn send_exec(streams: &SharedStreams, stream: u32, input: exec::Input) {
    let tx = streams.lock().await.exec.get(&stream).cloned();
    if let Some(tx) = tx {
        let _ = tx.send(input).await;
    }
}

async fn send_raw(streams: &SharedStreams, stream: u32, input: RawInput) {
    let tx = streams.lock().await.raw.get(&stream).cloned();
    if let Some(tx) = tx {
        let _ = tx.send(input).await;
    }
}

async fn close_listener(streams: &SharedStreams, stream: u32) {
    let tx = streams.lock().await.listeners.get(&stream).cloned();
    if let Some(tx) = tx {
        let _ = tx.send(()).await;
    }
}

async fn listen_tcp(
    port: u16,
    stream_id: u32,
    tx: mpsc::Sender<Frame>,
    streams: &SharedStreams,
) -> Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .await
        .with_context(|| format!("binding loopback TCP port {port}"))?;
    let port = listener.local_addr()?.port();
    let (close_tx, mut close_rx) = mpsc::channel(1);
    streams.lock().await.listeners.insert(stream_id, close_tx);
    tx.send(Frame::encode(
        stream_id,
        Kind::Resp,
        &Response::Listening { port },
    )?)
    .await
    .map_err(|_| anyhow::anyhow!("control channel closed"))?;

    let mut sweep = interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            _ = close_rx.recv() => break,
            _ = sweep.tick() => expire_tokens(streams, stream_id).await,
            accepted = listener.accept() => {
                let (socket, _) = match accepted {
                    Ok(v) => v,
                    Err(e) => {
                        warn!("accept failed: {e}");
                        continue;
                    }
                };
                let token = new_token();
                {
                    let mut state = streams.lock().await;
                    if state.pending.len() >= MAX_PENDING_TOKENS {
                        continue;
                    }
                    state.pending.insert(token.clone(), Pending {
                        socket,
                        listener: stream_id,
                        created: Instant::now(),
                    });
                }
                let notice = TokenNotice { listener: stream_id, token };
                if tx.send(Frame::encode(stream_id, Kind::Token, &notice)?).await.is_err() {
                    break;
                }
            }
        }
    }

    let mut state = streams.lock().await;
    state.listeners.remove(&stream_id);
    state
        .pending
        .retain(|_, pending| pending.listener != stream_id);
    Ok(())
}

async fn connect_tcp(
    port: u16,
    stream_id: u32,
    tx: mpsc::Sender<Frame>,
    streams: &SharedStreams,
) -> Result<()> {
    let socket = match tokio::time::timeout(
        Duration::from_secs(5),
        TcpStream::connect((Ipv4Addr::LOCALHOST, port)),
    )
    .await
    {
        Ok(Ok(socket)) => socket,
        Ok(Err(e)) => {
            send_error(
                &tx,
                stream_id,
                "connect_failed",
                &format!("connecting to 127.0.0.1:{port}: {e}"),
            )
            .await?;
            return Ok(());
        }
        Err(_) => {
            send_error(
                &tx,
                stream_id,
                "connect_timeout",
                &format!("timed out connecting to 127.0.0.1:{port}"),
            )
            .await?;
            return Ok(());
        }
    };

    let (input_tx, mut input_rx) = mpsc::channel(64);
    streams.lock().await.raw.insert(stream_id, input_tx);
    if tx
        .send(Frame::encode(stream_id, Kind::Resp, &Response::Connected)?)
        .await
        .is_err()
    {
        streams.lock().await.raw.remove(&stream_id);
        return Ok(());
    }
    let result = bridge(socket, tx.clone(), stream_id, &mut input_rx).await;
    streams.lock().await.raw.remove(&stream_id);
    result
}

async fn accept_tcp(
    listener: u32,
    token: String,
    stream_id: u32,
    tx: mpsc::Sender<Frame>,
    streams: &SharedStreams,
) -> Result<()> {
    let pending = streams.lock().await.pending.remove(&token);
    let Some(pending) = pending else {
        send_error(
            &tx,
            stream_id,
            "token_not_found",
            "unknown or expired token",
        )
        .await?;
        return Ok(());
    };
    if pending.listener != listener || pending.created.elapsed() > TOKEN_TTL {
        send_error(&tx, stream_id, "token_expired", "token is no longer valid").await?;
        return Ok(());
    }

    let (input_tx, mut input_rx) = mpsc::channel(64);
    streams.lock().await.raw.insert(stream_id, input_tx);
    let result = bridge(pending.socket, tx.clone(), stream_id, &mut input_rx).await;
    streams.lock().await.raw.remove(&stream_id);
    result
}

async fn bridge(
    socket: TcpStream,
    tx: mpsc::Sender<Frame>,
    stream_id: u32,
    input: &mut mpsc::Receiver<RawInput>,
) -> Result<()> {
    let (mut reader, mut writer) = socket.into_split();
    let read_tx = tx.clone();
    let mut read_task = tokio::spawn(async move {
        let mut buf = vec![0u8; 32 * 1024];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    let frame = match Frame::encode(
                        stream_id,
                        Kind::Data,
                        &StreamData::Raw(buf[..n].to_vec()),
                    ) {
                        Ok(frame) => frame,
                        Err(_) => break,
                    };
                    if read_tx.send(frame).await.is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    loop {
        tokio::select! {
            message = input.recv() => match message {
                Some(RawInput::Data(data)) => {
                    if writer.write_all(&data).await.is_err() {
                        break;
                    }
                }
                Some(RawInput::Close) | None => break,
            },
            _ = &mut read_task => break,
        }
    }
    read_task.abort();
    let _ = writer.shutdown().await;
    if let Ok(frame) = Frame::encode(stream_id, Kind::Resp, &Response::Ok) {
        let _ = tx.send(frame).await;
    }
    Ok(())
}

async fn expire_tokens(streams: &SharedStreams, listener: u32) {
    let mut state = streams.lock().await;
    state.pending.retain(|_, pending| {
        pending.listener != listener || pending.created.elapsed() <= TOKEN_TTL
    });
}

fn new_token() -> String {
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

async fn send_error(
    tx: &mpsc::Sender<Frame>,
    stream_id: u32,
    code: &str,
    message: &str,
) -> Result<()> {
    tx.send(Frame::encode(
        stream_id,
        Kind::Err,
        &ErrorBody::new(code, message),
    )?)
    .await
    .map_err(|_| anyhow::anyhow!("control channel closed"))
}

async fn handle_request(
    request: Request,
    stream_id: u32,
    tx: &mpsc::Sender<Frame>,
    root: &SafeRoot,
    streams: &SharedStreams,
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
            streams.lock().await.exec.insert(stream_id, input_tx);
            let result = exec::run(exec, root, tx.clone(), stream_id, input_rx).await;
            streams.lock().await.exec.remove(&stream_id);
            result?;
        }
        Request::ListenTcp { port, .. } => {
            listen_tcp(port, stream_id, tx.clone(), streams).await?;
        }
        Request::AcceptTcp {
            listener, token, ..
        } => {
            accept_tcp(listener, token, stream_id, tx.clone(), streams).await?;
        }
        Request::ConnectTcp { port, .. } => {
            connect_tcp(port, stream_id, tx.clone(), streams).await?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use swing_channel::Client;
    use swing_core::{Kind, Response, StreamData, TokenNotice};

    #[tokio::test]
    async fn listener_tokens_bridge_tcp_connections() {
        let tmp = tempfile::tempdir().unwrap();
        let root = SafeRoot::new(tmp.path()).unwrap();
        let (server, client) = UnixStream::pair().unwrap();
        let task = tokio::spawn(serve(server, root));

        let client = Client::connect_stream(client).await.unwrap();
        let mut listener = client
            .open_stream(&Request::ListenTcp {
                container: "test".into(),
                port: 0,
            })
            .await
            .unwrap();

        let port = match listener.recv().await.unwrap().decode::<Response>().unwrap() {
            Response::Listening { port } => port,
            other => panic!("unexpected response {other:?}"),
        };

        let mut tcp = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        tcp.write_all(b"ping").await.unwrap();

        let notice = match listener.recv().await.unwrap() {
            frame => {
                assert_eq!(frame.kind, Kind::Token);
                frame.decode::<TokenNotice>().unwrap()
            }
        };
        assert_eq!(notice.listener, listener.id);

        let mut accepted = client
            .open_stream(&Request::AcceptTcp {
                container: "test".into(),
                listener: listener.id,
                token: notice.token,
            })
            .await
            .unwrap();

        let frame = accepted.recv().await.unwrap();
        assert_eq!(frame.kind, Kind::Data);
        match frame.decode::<StreamData>().unwrap() {
            StreamData::Raw(data) => assert_eq!(data, b"ping"),
            other => panic!("unexpected data {other:?}"),
        }

        accepted
            .send(Kind::Data, &StreamData::Raw(b"pong".to_vec()))
            .await
            .unwrap();
        let mut buf = [0u8; 4];
        tcp.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"pong");

        task.abort();
    }

    #[tokio::test]
    async fn connect_tcp_bridges_to_a_loopback_server() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let echo = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4];
            socket.read_exact(&mut buf).await.unwrap();
            socket.write_all(b"pong").await.unwrap();
        });

        let tmp = tempfile::tempdir().unwrap();
        let root = SafeRoot::new(tmp.path()).unwrap();
        let (server, client) = UnixStream::pair().unwrap();
        let task = tokio::spawn(serve(server, root));
        let client = Client::connect_stream(client).await.unwrap();
        let mut stream = client
            .open_stream(&Request::ConnectTcp {
                container: "test".into(),
                port,
            })
            .await
            .unwrap();
        let connected = stream.recv().await.unwrap();
        assert!(matches!(
            connected.decode::<Response>().unwrap(),
            Response::Connected
        ));
        stream
            .send(Kind::Data, &StreamData::Raw(b"ping".to_vec()))
            .await
            .unwrap();
        let frame = stream.recv().await.unwrap();
        match frame.decode::<StreamData>().unwrap() {
            StreamData::Raw(data) => assert_eq!(data, b"pong"),
            other => panic!("unexpected data {other:?}"),
        }
        echo.await.unwrap();
        task.abort();
    }
}
