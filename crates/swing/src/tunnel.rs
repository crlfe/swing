use swing_core::{Kind, StreamData};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tracing::warn;

pub(crate) async fn pump(mut stream: swing_channel::Stream, io: DuplexStream) {
    let (mut read, mut write) = tokio::io::split(io);
    let mut buf = vec![0u8; 32 * 1024];
    loop {
        tokio::select! {
            result = read.read(&mut buf) => {
                match result {
                    Ok(0) => break,
                    Ok(n) => {
                        if stream
                            .send(Kind::Data, &StreamData::Raw(buf[..n].to_vec()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            frame = stream.recv() => {
                match frame {
                    Some(frame) if frame.kind == Kind::Data => {
                        if let Ok(StreamData::Raw(data)) = frame.decode::<StreamData>() {
                            if write.write_all(&data).await.is_err() {
                                break;
                            }
                        }
                    }
                    Some(frame) if frame.kind == Kind::Err => {
                        warn!("proxy stream error: {}", frame_text(&frame));
                        break;
                    }
                    Some(_) => {}
                    None => break,
                }
            }
        }
    }
    let _ = stream.reset().await;
    let _ = write.shutdown().await;
}

pub(crate) fn frame_text(frame: &swing_core::Frame) -> String {
    frame
        .decode::<swing_core::ErrorBody>()
        .map(|e| format!("{}: {}", e.code, e.message))
        .unwrap_or_else(|_| format!("{:?}", frame.kind))
}
