use std::time::Duration;

use axum::body::Body;
use http_body_util::{BodyExt, Limited};
use hyper::header::{self, HeaderValue};
use hyper::{Request as ClientRequest, Response as ClientResponse, StatusCode};
use hyper_util::rt::TokioIo;
use swing_channel::Client;
use swing_core::{Kind, Request, Response};
use tracing::warn;

use crate::server::{strip_cookie, APP_COOKIE};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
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
            warn!("shared app proxy failed: {e:#}");
            error_response(
                StatusCode::BAD_GATEWAY,
                &format!("shared app upstream failed: {e:#}"),
            )
        }
    }
}

async fn forward_inner(
    client: Client,
    target: Target,
    request: ClientRequest<Body>,
) -> anyhow::Result<ClientResponse<Body>> {
    let (parts, body) = request.into_parts();
    let is_upgrade = parts.headers.contains_key(header::UPGRADE);
    let is_sse = parts
        .headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("text/event-stream"));
    if is_upgrade || is_sse {
        return Ok(error_response(
            StatusCode::NOT_IMPLEMENTED,
            "WebSocket and SSE sharing are not implemented yet",
        ));
    }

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
        if matches!(
            name,
            &header::HOST
                | &header::CONNECTION
                | &header::UPGRADE
                | &header::TRANSFER_ENCODING
                | &header::CONTENT_LENGTH
                | &header::ACCEPT_ENCODING
        ) {
            continue;
        }
        if name == header::COOKIE {
            if let Ok(value) = value.to_str() {
                let stripped = strip_cookie(value, APP_COOKIE);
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
    let pump = tokio::spawn(crate::proxy::pump(stream, proxy_side));
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(http_side))
        .await
        .map_err(|e| anyhow::anyhow!("app HTTP handshake failed: {e}"))?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let response = sender.send_request(request).await?;
    let status = response.status();
    let headers = response.headers().clone();
    let body = Limited::new(response.into_body(), RESPONSE_LIMIT)
        .collect()
        .await
        .map_err(|_| anyhow::anyhow!("app response too large or unreadable"))?
        .to_bytes();

    let mut out = ClientResponse::builder().status(status);
    for (name, value) in headers.iter() {
        if matches!(
            name,
            &header::CONNECTION
                | &header::TRANSFER_ENCODING
                | &header::CONTENT_LENGTH
                | &header::CONTENT_ENCODING
        ) {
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
    pump.abort();
    Ok(out.body(Body::from(body))?)
}

fn sanitize_set_cookie(value: &str) -> Option<String> {
    let mut parts = value.split(';');
    let first = parts.next()?.trim();
    let name = first.split('=').next()?.trim();
    if name.eq_ignore_ascii_case(APP_COOKIE) {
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

    #[test]
    fn strips_reserved_and_domain_cookies() {
        assert_eq!(
            sanitize_set_cookie("swing_app_session=secret; Path=/").as_deref(),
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
}
