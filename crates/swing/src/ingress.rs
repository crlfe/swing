use std::time::Duration;

use axum::body::Body;
use http_body_util::{BodyExt, Limited};
use hyper::header::{self, HeaderValue};
use hyper::upgrade::{OnUpgrade, Upgraded};
use hyper::{Request as ClientRequest, Response as ClientResponse, StatusCode};
use hyper_util::rt::TokioIo;
use swing_channel::Client;
use swing_core::{Kind, Request, Response};
use tracing::warn;

use crate::server::{strip_cookie, INGRESS_COOKIE};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const UPGRADE_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_LIMIT: usize = 16 * 1024 * 1024;
const RESPONSE_LIMIT: usize = 32 * 1024 * 1024;

pub struct Target {
    pub container: String,
    pub port: u16,
    pub host: String,
    pub public_port: u16,
}

pub async fn forward(
    client: Client,
    target: Target,
    request: ClientRequest<Body>,
) -> ClientResponse<Body> {
    match forward_inner(client, target, request).await {
        Ok(response) => response,
        Err(e) => {
            warn!("ingress proxy failed: {e:#}");
            error_response(
                StatusCode::BAD_GATEWAY,
                &format!("ingress upstream failed: {e:#}"),
            )
        }
    }
}

async fn forward_inner(
    client: Client,
    target: Target,
    mut request: ClientRequest<Body>,
) -> anyhow::Result<ClientResponse<Body>> {
    let is_ws = is_websocket_upgrade(request.headers());
    if !is_ws && has_upgrade(request.headers()) {
        return Ok(error_response(
            StatusCode::NOT_IMPLEMENTED,
            "only WebSocket upgrades are supported",
        ));
    }
    let downstream_upgrade = if is_ws {
        Some(hyper::upgrade::on(&mut request))
    } else {
        None
    };
    let (parts, body) = request.into_parts();
    let wants_sse = accepts_event_stream(&parts.headers);

    let body = match Limited::new(body, REQUEST_LIMIT).collect().await {
        Ok(body) => body.to_bytes(),
        Err(_) => {
            return Ok(error_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                "request body too large",
            ))
        }
    };

    let mut outbound = ClientRequest::builder().method(parts.method).uri(
        parts
            .uri
            .path_and_query()
            .map(|path| path.as_str())
            .unwrap_or("/"),
    );
    for (name, value) in parts.headers.iter() {
        let always_skip = matches!(
            name,
            &header::HOST
                | &header::TRANSFER_ENCODING
                | &header::CONTENT_LENGTH
                | &header::ACCEPT_ENCODING
        );
        let skip_upgrade = !is_ws && matches!(name, &header::CONNECTION | &header::UPGRADE);
        if always_skip || skip_upgrade {
            continue;
        }
        if name == header::COOKIE {
            if let Ok(value) = value.to_str() {
                let stripped = strip_cookie(value, INGRESS_COOKIE);
                if !stripped.is_empty() {
                    outbound = outbound.header(header::COOKIE, stripped);
                }
            }
            continue;
        }
        outbound = outbound.header(name, value);
    }
    // Preserve the public app host so frameworks that generate absolute links
    // see the browser-facing name rather than the container's loopback.
    outbound = outbound.header(
        header::HOST,
        format!("{}:{}", target.host, target.public_port),
    );
    let request = outbound.body(Body::from(body))?;

    let mut stream = client
        .open_stream(&Request::ConnectTcp {
            container: target.container.clone(),
            port: target.port,
        })
        .await?;
    let connected = tokio::time::timeout(CONNECT_TIMEOUT, stream.recv())
        .await
        .map_err(|_| anyhow::anyhow!("timed out connecting to the app server"))?
        .ok_or_else(|| anyhow::anyhow!("executor closed the app tunnel"))?;
    match connected.kind {
        Kind::Resp => match connected.decode::<Response>() {
            Ok(Response::Connected) => {}
            Ok(other) => anyhow::bail!("unexpected connect response {other:?}"),
            Err(e) => return Err(e.into()),
        },
        Kind::Err => {
            let e = connected.decode::<swing_core::ErrorBody>()?;
            anyhow::bail!("{}: {}", e.code, e.message)
        }
        other => anyhow::bail!("unexpected connect frame {other:?}"),
    }

    let (proxy_side, http_side) = tokio::io::duplex(64 * 1024);
    let pump = tokio::spawn(crate::tunnel::pump(stream, proxy_side));
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(http_side))
        .await
        .map_err(|e| anyhow::anyhow!("app HTTP handshake failed: {e}"))?;
    let connection = connection.with_upgrades();
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let mut response = sender.send_request(request).await?;
    let status = response.status();
    let upstream_upgrade = if is_ws && status == StatusCode::SWITCHING_PROTOCOLS {
        Some(hyper::upgrade::on(&mut response))
    } else {
        None
    };
    let preserve_upgrade = upstream_upgrade.is_some();
    let streaming = wants_sse || is_event_stream(response.headers());
    let headers = response.headers().clone();

    let mut out = ClientResponse::builder().status(status);
    for (name, value) in headers.iter() {
        let skip_upgrade =
            !preserve_upgrade && matches!(name, &header::CONNECTION | &header::UPGRADE);
        if skip_upgrade
            || matches!(
                name,
                &header::TRANSFER_ENCODING | &header::CONTENT_LENGTH | &header::CONTENT_ENCODING
            )
        {
            continue;
        }
        if name == header::SET_COOKIE {
            if let Ok(value) = value.to_str() {
                if let Some(sanitized) = sanitize_set_cookie(value) {
                    out = out.header(header::SET_COOKIE, sanitized);
                }
            }
            continue;
        }
        if name == header::LOCATION {
            if let Ok(value) = value.to_str() {
                out = out.header(
                    header::LOCATION,
                    rewrite_location(value, &target.host, target.port, target.public_port),
                );
                continue;
            }
        }
        out = out.header(name, value);
    }

    if let (Some(downstream), Some(upstream)) = (downstream_upgrade, upstream_upgrade) {
        spawn_websocket_bridge(downstream, upstream, pump);
        return Ok(out.body(Body::empty())?);
    }

    if streaming {
        let body = response.into_body();
        let stream = async_stream::stream! {
            // Keep the tunnel alive while the response body is being read, and
            // tear it down as soon as the body is dropped.
            let _pump = AbortOnDrop(pump);
            let mut body = body;
            while let Some(frame) = body.frame().await {
                match frame {
                    Ok(frame) => {
                        if let Ok(data) = frame.into_data() {
                            yield Ok::<_, std::io::Error>(data);
                        }
                    }
                    Err(e) => {
                        yield Err(std::io::Error::new(std::io::ErrorKind::Other, e));
                        break;
                    }
                }
            }
        };
        return Ok(out.body(Body::from_stream(stream))?);
    }

    let body = Limited::new(response.into_body(), RESPONSE_LIMIT)
        .collect()
        .await
        .map_err(|_| anyhow::anyhow!("app response too large or unreadable"))?
        .to_bytes();
    pump.abort();
    Ok(out.body(Body::from(body))?)
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn spawn_websocket_bridge(
    downstream: OnUpgrade,
    upstream: OnUpgrade,
    pump: tokio::task::JoinHandle<()>,
) {
    tokio::spawn(async move {
        let result = async {
            let downstream = tokio::time::timeout(UPGRADE_TIMEOUT, downstream)
                .await
                .map_err(|_| anyhow::anyhow!("timed out waiting for the browser upgrade"))??;
            let upstream = tokio::time::timeout(UPGRADE_TIMEOUT, upstream)
                .await
                .map_err(|_| anyhow::anyhow!("timed out waiting for the app upgrade"))??;
            let mut downstream = TokioIo::new(downstream);
            let mut upstream: TokioIo<Upgraded> = TokioIo::new(upstream);
            tokio::io::copy_bidirectional(&mut downstream, &mut upstream).await?;
            Ok::<_, anyhow::Error>(())
        }
        .await;
        if let Err(e) = result {
            warn!("websocket tunnel failed: {e:#}");
        }
        pump.abort();
    });
}

fn has_upgrade(headers: &hyper::HeaderMap) -> bool {
    headers.contains_key(header::UPGRADE) || connection_has_token(headers, "upgrade")
}

fn is_websocket_upgrade(headers: &hyper::HeaderMap) -> bool {
    connection_has_token(headers, "upgrade")
        && headers
            .get(header::UPGRADE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| {
                value
                    .split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case("websocket"))
            })
}

fn connection_has_token(headers: &hyper::HeaderMap, wanted: &str) -> bool {
    headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|token| token.trim().eq_ignore_ascii_case(wanted))
}

fn accepts_event_stream(headers: &hyper::HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("text/event-stream"))
}

fn is_event_stream(headers: &hyper::HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(';')
                .next()
                .unwrap_or(value)
                .trim()
                .eq_ignore_ascii_case("text/event-stream")
        })
}

fn sanitize_set_cookie(value: &str) -> Option<String> {
    let mut parts = value.split(';');
    let first = parts.next()?.trim();
    let name = first.split('=').next()?.trim();
    if name.eq_ignore_ascii_case(INGRESS_COOKIE) {
        return None;
    }
    let mut out = vec![first.to_string()];
    for attribute in parts {
        let attribute = attribute.trim();
        if attribute.is_empty() || attribute.to_ascii_lowercase().starts_with("domain=") {
            continue;
        }
        out.push(attribute.to_string());
    }
    Some(out.join("; "))
}

fn rewrite_location(value: &str, host: &str, container_port: u16, public_port: u16) -> String {
    for prefix in [
        format!("http://127.0.0.1:{container_port}"),
        format!("http://localhost:{container_port}"),
    ] {
        if let Some(rest) = value.strip_prefix(&prefix) {
            return format!("http://{host}:{public_port}{rest}");
        }
    }
    value.to_string()
}

fn error_response(status: StatusCode, message: &str) -> ClientResponse<Body> {
    let body = serde_json::json!({ "error": message }).to_string();
    ClientResponse::builder()
        .status(status)
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )
        .body(Body::from(body))
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_headers(pairs: &[(&str, &str)]) -> hyper::HeaderMap {
        let mut map = hyper::HeaderMap::new();
        for (name, value) in pairs {
            map.insert(
                hyper::header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_str(value).unwrap(),
            );
        }
        map
    }

    #[test]
    fn strips_reserved_and_domain_cookies() {
        assert_eq!(
            sanitize_set_cookie("swing_ingress_session=secret; Path=/").as_deref(),
            None
        );
        assert_eq!(
            sanitize_set_cookie("session=abc; Domain=.swing.localhost; Path=/").as_deref(),
            Some("session=abc; Path=/")
        );
        assert_eq!(
            sanitize_set_cookie("session=abc; SameSite=Lax").as_deref(),
            Some("session=abc; SameSite=Lax")
        );
    }

    #[test]
    fn rewrites_loopback_locations() {
        assert_eq!(
            rewrite_location(
                "http://127.0.0.1:8000/login",
                "app-abc.swing.localhost",
                8000,
                3000
            ),
            "http://app-abc.swing.localhost:3000/login"
        );
        assert_eq!(
            rewrite_location("/login", "app-abc.swing.localhost", 8000, 3000),
            "/login"
        );
    }

    #[test]
    fn detects_event_stream_responses() {
        let headers = test_headers(&[("content-type", "text/event-stream; charset=utf-8")]);
        assert!(is_event_stream(&headers));
        let headers = test_headers(&[("content-type", "text/plain")]);
        assert!(!is_event_stream(&headers));
    }

    #[test]
    fn detects_event_stream_requests() {
        let headers = test_headers(&[("accept", "text/event-stream")]);
        assert!(accepts_event_stream(&headers));
        let headers = test_headers(&[("accept", "application/json")]);
        assert!(!accepts_event_stream(&headers));
    }

    #[test]
    fn detects_websocket_upgrades() {
        let headers = test_headers(&[
            ("connection", "keep-alive, Upgrade"),
            ("upgrade", "websocket"),
        ]);
        assert!(has_upgrade(&headers));
        assert!(is_websocket_upgrade(&headers));
        let headers = test_headers(&[("connection", "keep-alive"), ("upgrade", "h2c")]);
        assert!(has_upgrade(&headers));
        assert!(!is_websocket_upgrade(&headers));
    }
}
