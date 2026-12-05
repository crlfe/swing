use anyhow::{bail, Context, Result};
use bytes::{BufMut, Bytes, BytesMut};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::types::{ErrorBody, Hello, Role};

/// Wire-compatibility version. Bump this whenever a protocol type or frame
/// kind changes: postcard is not self-describing, so field additions are not
/// forward/backward compatible.
pub const VERSION: u16 = 6;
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
    Resize = 9,
    /// Notification that a listener accepted a connection. The payload is a
    /// `TokenNotice`; the host can claim the connection with `AcceptTcp`.
    Token = 10,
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
            9 => Kind::Resize,
            10 => Kind::Token,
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

/// How a transport signals "no data yet".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadMode {
    /// A zero-length read is end of stream (sockets, pipes, inherited fds).
    Stream,
    /// A zero-length read means the peer has not written yet. virtio-serial
    /// behaves this way; it does not close the channel.
    Serial,
}

/// Buffered frame reader. Unlike `read_frame`, it can over-read into an
/// internal buffer without losing bytes between calls.
pub struct FrameReader<R> {
    reader: R,
    buf: BytesMut,
    mode: ReadMode,
}

impl<R: AsyncRead + Unpin> FrameReader<R> {
    pub fn new(reader: R, mode: ReadMode) -> Self {
        Self {
            reader,
            buf: BytesMut::new(),
            mode,
        }
    }

    pub fn into_inner(self) -> R {
        self.reader
    }

    fn try_parse(&mut self) -> Result<Option<Frame>> {
        if self.buf.len() < 4 {
            return Ok(None);
        }
        let len = u32::from_be_bytes(self.buf[0..4].try_into().unwrap()) as usize;
        if len < 6 {
            bail!("invalid frame length {len}");
        }
        if len > MAX_FRAME {
            bail!("frame length {len} exceeds maximum {MAX_FRAME}");
        }
        let total = 4 + len;
        if self.buf.len() < total {
            return Ok(None);
        }
        let mut raw = self.buf.split_to(total);
        let payload = raw.split_off(HEADER_LEN).freeze();
        let stream = u32::from_be_bytes(raw[4..8].try_into().unwrap());
        let kind = Kind::from_u16(u16::from_be_bytes(raw[8..10].try_into().unwrap()))?;
        Ok(Some(Frame::new(stream, kind, payload)))
    }

    pub async fn next(&mut self) -> Result<Option<Frame>> {
        loop {
            if let Some(frame) = self.try_parse()? {
                return Ok(Some(frame));
            }
            let mut tmp = [0u8; 8192];
            match self.reader.read(&mut tmp).await {
                Ok(0) if self.mode == ReadMode::Serial => {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
                Ok(0) => return Ok(None),
                Ok(n) => self.buf.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => return Ok(None),
                Err(e) => return Err(e).context("reading frame"),
            }
        }
    }
}

/// Server-side handshake shared by the executor, the supervisor's stream
/// transport, and the supervisor's virtio-serial transport.
pub async fn accept_handshake<R, W>(
    reader: &mut FrameReader<R>,
    writer: &mut W,
    role: Role,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let frame = reader
        .next()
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
                format!("client version {} != {VERSION}", hello.version),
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
            role,
        },
    )?;
    write_frame(writer, &ack).await?;
    Ok(())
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

    #[tokio::test]
    async fn frame_reader_reassembles_partial_frames() {
        let frame = Frame::encode(7, Kind::Req, &crate::types::Request::ListContainers).unwrap();
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &frame).await.unwrap();

        let (mut writer, reader) = tokio::io::duplex(4096);
        let task = tokio::spawn(async move {
            for chunk in bytes.chunks(3) {
                writer.write_all(chunk).await.unwrap();
            }
        });
        let mut reader = FrameReader::new(reader, ReadMode::Stream);
        let got = reader.next().await.unwrap().unwrap();
        assert_eq!(got.stream, 7);
        assert_eq!(got.kind, Kind::Req);
        assert!(reader.next().await.unwrap().is_none());
        task.await.unwrap();
    }

    #[tokio::test]
    async fn serial_reader_retries_zero_reads() {
        struct ZeroThenData {
            zeros: usize,
            inner: std::io::Cursor<Vec<u8>>,
        }

        impl AsyncRead for ZeroThenData {
            fn poll_read(
                mut self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
                buf: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                if self.zeros > 0 {
                    self.zeros -= 1;
                    return std::task::Poll::Ready(Ok(()));
                }
                std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
            }
        }

        let frame = Frame::encode(3, Kind::Req, &crate::types::Request::ListContainers).unwrap();
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &frame).await.unwrap();
        let reader = ZeroThenData {
            zeros: 2,
            inner: std::io::Cursor::new(bytes),
        };
        let mut reader = FrameReader::new(reader, ReadMode::Serial);
        let got = reader.next().await.unwrap().unwrap();
        assert_eq!(got.stream, 3);
        assert_eq!(got.kind, Kind::Req);
    }
}
