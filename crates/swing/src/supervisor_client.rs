use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use bytes::Bytes;
use futures::Stream;
use swing_core::{
    read_frame, write_frame, ErrorBody, ExecRequest, Frame, Hello, Kind, Request, Response, Role,
    StreamData, VERSION,
};
use tokio::net::UnixStream;

pub async fn connect(socket: &Path) -> Result<UnixStream> {
    UnixStream::connect(socket)
        .await
        .with_context(|| format!("connecting to supervisor at {}", socket.display()))
}

async fn handshake(stream: &mut UnixStream) -> Result<()> {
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

pub async fn request(socket: &Path, req: &Request) -> Result<Response> {
    let mut stream = connect(socket).await?;
    handshake(&mut stream).await?;
    write_frame(&mut stream, &Frame::encode(0, Kind::Req, req)?).await?;

    loop {
        let frame = read_frame(&mut stream)
            .await?
            .context("supervisor closed without a response")?;
        match frame.kind {
            Kind::Resp => return Ok(frame.decode()?),
            Kind::Err => {
                let e: ErrorBody = frame.decode()?;
                bail!("{}: {}", e.code, e.message);
            }
            Kind::Data => continue,
            other => bail!("unexpected frame {other:?}"),
        }
    }
}

fn to_io(e: anyhow::Error) -> std::io::Error {
    std::io::Error::other(format!("{e:#}"))
}

/// Streams the stdout/stderr of a command as raw bytes.
pub fn exec_stream(
    socket: PathBuf,
    container: String,
    exec: ExecRequest,
) -> impl Stream<Item = std::io::Result<Bytes>> {
    async_stream::try_stream! {
        let mut stream = UnixStream::connect(&socket).await.map_err(|e| to_io(e.into()))?;
        handshake(&mut stream).await.map_err(to_io)?;
        let req = Request::Exec { container, exec };
        write_frame(&mut stream, &Frame::encode(0, Kind::Req, &req).map_err(to_io)?)
            .await
            .map_err(to_io)?;

        loop {
            let frame = read_frame(&mut stream).await.map_err(to_io)?;
            let Some(frame) = frame else { break };
            match frame.kind {
                Kind::Data => {
                    let data: StreamData = frame.decode().map_err(to_io)?;
                    match data {
                        StreamData::Stdout(b) | StreamData::Stderr(b) => yield Bytes::from(b),
                        StreamData::Stdin(_) => {}
                    }
                }
                Kind::Resp => {
                    let resp: Response = frame.decode().map_err(to_io)?;
                    if matches!(resp, Response::ExecExit { .. }) {
                        break;
                    }
                }
                Kind::Err => {
                    let e: ErrorBody = frame.decode().map_err(to_io)?;
                    yield Bytes::from(format!("\n[{}] {}\n", e.code, e.message));
                    break;
                }
                _ => {}
            }
        }
    }
}
