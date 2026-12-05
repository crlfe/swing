use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use axum::body::Body;
use futures::StreamExt;
use http_body_util::{BodyExt, Limited};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Request as HttpRequest, Response as HttpResponse, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use reqwest::Client as Upstream;
use swing_channel::Client;
use swing_core::{Kind, Request, Response, StreamData, TokenNotice};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tracing::{info, warn};

pub mod ingress;
pub mod model;

const MAX_REQUEST_BODY: usize = 16 * 1024 * 1024;
const MAX_CONCURRENT_CONNECTIONS: usize = 8;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const READ_TIMEOUT: Duration = Duration::from_secs(120);
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);

/// Shared settings for a host-side proxy exposed to a container.
#[derive(Clone)]
pub struct ProxyConfig {
    pub port: u16,
    pub upstream: Arc<str>,
    pub model: Arc<str>,
    pub api_key: Option<Arc<str>>,
    pub user_agent: Arc<str>,
}

/// Start a per-container loopback listener and serve the proxy over accepted
/// streams. Returns once the listener is ready.
pub async fn start(
    client: Client,
    container: String,
    config: ProxyConfig,
) -> Result<JoinHandle<()>> {
    let mut listener = client
        .open_stream(&Request::ListenTcp {
            container: container.clone(),
            port: config.port,
        })
        .await
        .context("opening the proxy listener")?;

    loop {
        match listener.recv().await {
            Some(frame) if frame.kind == Kind::Resp => match frame.decode::<Response>() {
                Ok(Response::Listening { port }) => {
                    info!(container = %container, port, "proxy listening");
                    break;
                }
                Ok(other) => bail!("unexpected listener response {other:?}"),
                Err(e) => return Err(e).context("decoding listener response"),
            },
            Some(frame) if frame.kind == Kind::Err => {
                bail!("opening proxy listener failed: {}", frame_text(&frame));
            }
            Some(_) => continue,
            None => bail!("executor closed the proxy listener"),
        }
    }

    let upstream = Upstream::builder()
        .user_agent(config.user_agent.as_ref())
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .build()
        .context("building the upstream HTTP client")?;
    let session: Arc<str> = Arc::from(uuid::Uuid::new_v4().to_string());
    let listener_id = listener.id;
    let config = Arc::new(config);
    let connections = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS));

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
                    let permit = match connections.clone().acquire_owned().await {
                        Ok(permit) => permit,
                        Err(_) => break,
                    };
                    let client = client.clone();
                    let container = container.clone();
                    let config = config.clone();
                    let upstream = upstream.clone();
                    let session = session.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        if let Err(e) = accept(
                            client,
                            container,
                            listener_id,
                            notice.token,
                            config,
                            upstream,
                            session,
                        )
                        .await
                        {
                            warn!("proxy connection ended: {e:#}");
                        }
                    });
                }
                Kind::Err => {
                    warn!(container = %container, "proxy listener error: {}", frame_text(&frame));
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
    config: Arc<ProxyConfig>,
    upstream: Upstream,
    session: Arc<str>,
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
        let config = config.clone();
        let upstream = upstream.clone();
        let session = session.clone();
        async move { Ok::<_, Infallible>(proxy_request(request, config, upstream, session).await) }
    });
    let _ = hyper::server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_TIMEOUT)
        .serve_connection(TokioIo::new(http_side), service)
        .await;
    pump.abort();
    Ok(())
}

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

async fn proxy_request(
    request: HttpRequest<Incoming>,
    config: Arc<ProxyConfig>,
    upstream: Upstream,
    session: Arc<str>,
) -> HttpResponse<Body> {
    match proxy_request_inner(request, config, upstream, session).await {
        Ok(response) => response,
        Err(e) => {
            warn!("proxy request failed: {e:#}");
            error_response(StatusCode::BAD_GATEWAY, "upstream request failed")
        }
    }
}

async fn proxy_request_inner(
    request: HttpRequest<Incoming>,
    config: Arc<ProxyConfig>,
    upstream: Upstream,
    session: Arc<str>,
) -> Result<HttpResponse<Body>> {
    let Some(key) = &config.api_key else {
        return Ok(error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "OPENCODE_API_KEY is not set on the host",
        ));
    };

    if request.method() != hyper::Method::POST {
        return Ok(error_response(
            StatusCode::METHOD_NOT_ALLOWED,
            "method not allowed",
        ));
    }
    let Some(path) = model::upstream_path(request.uri().path()) else {
        return Ok(error_response(
            StatusCode::NOT_FOUND,
            "unsupported model path",
        ));
    };
    let url = format!("{}{}", config.upstream, path);

    let (parts, body) = request.into_parts();
    let body = match Limited::new(body, MAX_REQUEST_BODY).collect().await {
        Ok(body) => body.to_bytes(),
        Err(_) => {
            return Ok(error_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                "request body too large",
            ))
        }
    };
    let body = match model::rewrite_body(&body, &config.model) {
        Ok(body) => body,
        Err(e) => {
            return Ok(error_response(
                StatusCode::BAD_REQUEST,
                &format!("invalid model request: {e}"),
            ))
        }
    };

    let mut out = upstream
        .request(reqwest::Method::POST, &url)
        .header("authorization", format!("Bearer {key}"))
        .header("user-agent", config.user_agent.as_ref())
        .header("x-opencode-session", session.as_ref());
    if let Some(content_type) = parts.headers.get("content-type") {
        out = out.header("content-type", content_type);
    }
    if let Some(accept) = parts.headers.get("accept") {
        out = out.header("accept", accept);
    }
    let response = out.body(body).send().await.context("calling upstream")?;

    let status = response.status();
    let headers = response.headers().clone();
    let mut builder = HttpResponse::builder().status(status);
    for (name, value) in headers.iter() {
        if matches!(
            name.as_str(),
            "content-length" | "transfer-encoding" | "connection" | "content-encoding"
        ) {
            continue;
        }
        builder = builder.header(name, value);
    }
    let stream = response
        .bytes_stream()
        .map(|chunk| chunk.map_err(|e| std::io::Error::other(e.to_string())));
    Ok(builder.body(Body::from_stream(stream))?)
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
