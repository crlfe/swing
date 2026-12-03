use bytes::Bytes;
use futures::Stream;
use swing_core::{ErrorBody, Kind, Request, Response, StreamData};

pub use swing_channel::Client;

fn to_io(e: anyhow::Error) -> std::io::Error {
    std::io::Error::other(format!("{e:#}"))
}

/// Streams the stdout/stderr of an exec request as raw bytes.
pub fn exec(client: &Client, request: Request) -> impl Stream<Item = std::io::Result<Bytes>> {
    let client = client.clone();
    async_stream::try_stream! {
        let mut stream = client.open_stream(&request).await.map_err(to_io)?;
        loop {
            match stream.recv().await {
                Some(frame) if frame.kind == Kind::Data => {
                    let data: StreamData = frame.decode().map_err(to_io)?;
                    match data {
                        StreamData::Stdout(b) | StreamData::Stderr(b) => yield Bytes::from(b),
                        StreamData::Stdin(_) | StreamData::Raw(_) => {}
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
    }
}
