use std::convert::Infallible;

use anyhow::{bail, Context, Result};
use axum::body::Body;
use futures::StreamExt;
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Request as HttpRequest, Response as HttpResponse, StatusCode};
use hyper_util::rt::TokioIo;
use reqwest::Client as Upstream;
use swing_channel::Client;
use swing_core::{Kind, Request, Response, StreamData, TokenNotice};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::task::JoinHandle;
use tracing::{info, warn};

const PORT: u16 = 18080;
const UPSTREAM: &str = "https://opencode.ai/inference/go/openai/v1";
const MODEL: &str = "deepseek-v4.1-flash";
const USER_AGENT: &str = concat!(
    "swing/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/crlfe/swing)"
);

/// Start a per-container loopback listener and serve the model proxy over the
/// accepted streams. Returns once the listener is ready.
pub async fn start(
    client: Client,
    container: String,
    key: Option<String>,
) -> Result<JoinHandle<()>> {
    let mut listener = client
        .open_stream(&Request::ListenTcp {
            container: container.clone(),
            port: PORT,
        })
        .await
        .context("opening the model listener")?;

    loop {
        match listener.recv().await {
            Some(frame) if frame.kind == Kind::Resp => match frame.decode::<Response>() {
                Ok(Response::Listening { port }) => {
                    info!(container = %container, port, "model proxy listening");
                    break;
                }
                Ok(other) => bail!("unexpected listener response {other:?}"),
                Err(e) => return Err(e).context("decoding listener response"),
            },
            Some(frame) if frame.kind == Kind::Err => {
                bail!("opening model listener failed: {}", frame_text(&frame));
            }
            Some(_) => continue,
            None => bail!("executor closed the model listener"),
        }
    }

    let upstream = Upstream::builder()
        .user_agent(USER_AGENT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("building the upstream HTTP client")?;
    let session = uuid::Uuid::new_v4().to_string();
    let listener_id = listener.id;

    Ok(tokio::spawn(async move {
        loop {
            let frame = match listener.recv().await {
                Some(frame) => frame,
                None => break,
            };
            match frame.kind {
                Kind::Token => {
                    let notice: TokenNotice = match frame.decode() {
                        Ok(notice) => notice,
                        Err(e) => {
                            warn!(container = %container, "bad token notice: {e:#}");
                            continue;
                        }
                    };
                    let client = client.clone();
                    let container = container.clone();
                    let key = key.clone();
                    let upstream = upstream.clone();
                    let session = session.clone();
                    tokio::spawn(async move {
                        if let Err(e) = accept(
                            client,
                            container,
                            listener_id,
                            notice.token,
                            key,
                            upstream,
                            session,
                        )
                        .await
                        {
                            warn!("model connection ended: {e:#}");
                        }
                    });
                }
                Kind::Err => {
                    warn!(container = %container, "model listener error: {}", frame_text(&frame));
                    break;
                }
                _ => {}
            }
        }
    }))
}

async fn accept(
    client: Client,
    container: String,
    listener: u32,
    token: String,
    key: Option<String>,
    upstream: Upstream,
    session: String,
) -> Result<()> {
    let stream = client
        .open_stream(&Request::AcceptTcp {
            container,
            listener,
            token,
        })
        .await
        .context("claiming the accepted connection")?;

    let (proxy_side, http_side) = tokio::io::duplex(64 * 1024);
    let pump = tokio::spawn(pump(stream, proxy_side));

    let service = service_fn(move |request| {
        proxy_request(request, upstream.clone(), key.clone(), session.clone())
    });
    let _ = hyper::server::conn::http1::Builder::new()
        .serve_connection(TokioIo::new(http_side), service)
        .await;
    pump.abort();
    Ok(())
}

async fn pump(mut stream: swing_channel::Stream, io: DuplexStream) {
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
                        warn!("model stream error: {}", frame_text(&frame));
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

async fn proxy_request(
    request: HttpRequest<Incoming>,
    upstream: Upstream,
    key: Option<String>,
    session: String,
) -> Result<HttpResponse<Body>, Infallible> {
    match proxy_request_inner(request, upstream, key, session).await {
        Ok(response) => Ok(response),
        Err(e) => {
            warn!("model proxy request failed: {e:#}");
            let body = serde_json::json!({ "error": format!("{e:#}") }).to_string();
            Ok(HttpResponse::builder()
                .status(StatusCode::BAD_GATEWAY)
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap())
        }
    }
}

async fn proxy_request_inner(
    request: HttpRequest<Incoming>,
    upstream: Upstream,
    key: Option<String>,
    session: String,
) -> Result<HttpResponse<Body>> {
    let Some(key) = key else {
        return Ok(HttpResponse::builder()
            .status(StatusCode::SERVICE_UNAVAILABLE)
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"error":"OPENCODE_API_KEY is not set on the host"}"#,
            ))?);
    };

    let method = request.method().clone();
    if method != hyper::Method::POST {
        return Ok(error_response(
            StatusCode::METHOD_NOT_ALLOWED,
            "method not allowed",
        ));
    }
    let Some(path) = upstream_path(request.uri().path()) else {
        return Ok(error_response(
            StatusCode::NOT_FOUND,
            "unsupported model path",
        ));
    };
    let url = format!("{UPSTREAM}{path}");

    let (parts, body) = request.into_parts();
    let body = body
        .collect()
        .await
        .context("reading model request")?
        .to_bytes();
    let mut json: serde_json::Value =
        serde_json::from_slice(&body).context("model request was not JSON")?;
    json["model"] = serde_json::Value::String(MODEL.into());
    let body = serde_json::to_vec(&json).context("encoding model request")?;

    let mut out = upstream
        .request(reqwest::Method::POST, &url)
        .header("authorization", format!("Bearer {key}"))
        .header("user-agent", USER_AGENT)
        .header("x-opencode-session", &session);
    if let Some(content_type) = parts.headers.get("content-type") {
        out = out.header("content-type", content_type);
    }
    if let Some(accept) = parts.headers.get("accept") {
        out = out.header("accept", accept);
    }
    let response = out.body(body).send().await.context("calling OpenCode Go")?;

    let status = response.status();
    let headers = response.headers().clone();
    let mut builder = HttpResponse::builder().status(status);
    for (name, value) in headers.iter() {
        if name == "content-length"
            || name == "transfer-encoding"
            || name == "connection"
            || name == "content-encoding"
        {
            continue;
        }
        builder = builder.header(name, value);
    }
    let stream = response
        .bytes_stream()
        .map(|chunk| chunk.map_err(|e| std::io::Error::other(e.to_string())));
    Ok(builder.body(Body::from_stream(stream))?)
}

fn upstream_path(path: &str) -> Option<&'static str> {
    (path == "/v1/chat/completions").then_some("/chat/completions")
}

fn error_response(status: StatusCode, message: &str) -> HttpResponse<Body> {
    let body = serde_json::json!({ "error": message }).to_string();
    HttpResponse::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap()
}

fn frame_text(frame: &swing_core::Frame) -> String {
    frame
        .decode::<swing_core::ErrorBody>()
        .map(|e| format!("{}: {}", e.code, e.message))
        .unwrap_or_else(|_| format!("{:?}", frame.kind))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_forwards_chat_completions() {
        assert_eq!(
            upstream_path("/v1/chat/completions"),
            Some("/chat/completions")
        );
        assert_eq!(upstream_path("/v1/models"), None);
        assert_eq!(upstream_path("/v1/../usage"), None);
    }
}
