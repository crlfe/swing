use anyhow::{bail, Context, Result};
use bytes::{BufMut, Bytes, BytesMut};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const VERSION: u16 = 1;
pub const MAX_FRAME: usize = 4 * 1024 * 1024;
pub const CHUNK: usize = 256 * 1024;
pub const CREDIT_WINDOW: usize = 1024 * 1024;

/// The fixed part of a frame header.
const HEADER_LEN: usize = 10;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u16)]
pub enum Kind {
    Hello = 1,
    HelloAck = 2,
    Req = 3,
    Resp = 4,
    Err = 5,
    Data = 6,
    Reset = 7,
    WindowUpdate = 8,
}

impl Kind {
    pub fn from_u16(v: u16) -> Result<Self> {
        Ok(match v {
            1 => Kind::Hello,
            2 => Kind::HelloAck,
            3 => Kind::Req,
            4 => Kind::Resp,
            5 => Kind::Err,
            6 => Kind::Data,
            7 => Kind::Reset,
            8 => Kind::WindowUpdate,
            other => bail!("unknown frame kind {other}"),
        })
    }
}

/// A single protocol frame.
///
/// Wire format:
/// ```text
/// +--------+-----------+---------+---------+
/// | len u32| stream u32| type u16| payload |
/// +--------+-----------+---------+---------+
/// ```
/// `len` covers `stream + type + payload`.
#[derive(Clone, Debug)]
pub struct Frame {
    pub stream: u32,
    pub kind: Kind,
    pub payload: Bytes,
}

impl Frame {
    pub fn new(stream: u32, kind: Kind, payload: impl Into<Bytes>) -> Self {
        Self {
            stream,
            kind,
            payload: payload.into(),
        }
    }

    pub fn encode<T: Serialize>(stream: u32, kind: Kind, msg: &T) -> Result<Self> {
        let payload = postcard::to_stdvec(msg).context("encoding frame payload")?;
        Ok(Self::new(stream, kind, payload))
    }

    pub fn decode<T: DeserializeOwned>(&self) -> Result<T> {
        postcard::from_bytes(&self.payload).context("decoding frame payload")
    }

    pub fn empty(stream: u32, kind: Kind) -> Self {
        Self::new(stream, kind, Bytes::new())
    }
}

pub async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Option<Frame>> {
    let mut header = [0u8; HEADER_LEN];
    match reader.read_exact(&mut header).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => return Ok(None),
        Err(e) => return Err(e).context("reading frame header"),
    }

    let len = u32::from_be_bytes(header[0..4].try_into().unwrap()) as usize;
    let stream = u32::from_be_bytes(header[4..8].try_into().unwrap());
    let kind = u16::from_be_bytes(header[8..10].try_into().unwrap());

    if len < 6 {
        bail!("invalid frame length {len}");
    }
    if len > MAX_FRAME {
        bail!("frame length {len} exceeds maximum {MAX_FRAME}");
    }
    let payload_len = len - 6;
    let mut payload = vec![0u8; payload_len];
    reader
        .read_exact(&mut payload)
        .await
        .context("reading frame payload")?;

    Ok(Some(Frame {
        stream,
        kind: Kind::from_u16(kind)?,
        payload: Bytes::from(payload),
    }))
}

pub async fn write_frame<W: AsyncWrite + Unpin>(writer: &mut W, frame: &Frame) -> Result<()> {
    let payload_len = frame.payload.len();
    let total = payload_len + 6;
    if total > MAX_FRAME {
        bail!("frame length {total} exceeds maximum {MAX_FRAME}");
    }
    let mut buf = BytesMut::with_capacity(HEADER_LEN + payload_len);
    buf.put_u32(total as u32);
    buf.put_u32(frame.stream);
    buf.put_u16(frame.kind as u16);
    buf.extend_from_slice(&frame.payload);
    writer.write_all(&buf).await.context("writing frame")?;
    writer.flush().await.context("flushing frame")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn round_trip() {
        let msg = crate::types::Hello {
            version: VERSION,
            role: crate::types::Role::Client,
        };
        let frame = Frame::encode(7, Kind::Hello, &msg).unwrap();
        let mut buf = Vec::new();
        write_frame(&mut buf, &frame).await.unwrap();
        let mut cursor = std::io::Cursor::new(buf);
        let got = read_frame(&mut cursor).await.unwrap().unwrap();
        assert_eq!(got.stream, 7);
        assert_eq!(got.kind, Kind::Hello);
        let decoded: crate::types::Hello = got.decode().unwrap();
        assert_eq!(decoded.version, VERSION);
        assert_eq!(decoded.role, crate::types::Role::Client);
    }

    #[tokio::test]
    async fn rejects_oversized_frame() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&((MAX_FRAME as u32) + 1).to_be_bytes());
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(&(Kind::Req as u16).to_be_bytes());
        let mut cursor = std::io::Cursor::new(buf);
        assert!(read_frame(&mut cursor).await.is_err());
    }

    #[tokio::test]
    async fn rejects_short_frame() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&3u32.to_be_bytes());
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(&(Kind::Req as u16).to_be_bytes());
        let mut cursor = std::io::Cursor::new(buf);
        assert!(read_frame(&mut cursor).await.is_err());
    }
}
