use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use axum::{
    body::{Body, Bytes},
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Path as UrlPath, Query, Request as HttpRequest, State,
    },
    http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{
        sse::{Event as SseEvent, KeepAlive, Sse},
        IntoResponse, Response,
    },
    routing::{delete, get, post},
    Json, Router,
};
use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::json;
use swing_channel::RequestError;
use swing_core::{
    ContainerInfo, ContainerSpec, DirEntry, ErrorBody, Event, ExecRequest, Frame, FsOp, FsResult,
    Kind, NodeKind, Request, Response as CoreResponse, StoreStatus, StreamData, TerminalSize,
};
use tokio::sync::{broadcast, Mutex};
use tower_http::services::{ServeDir, ServeFile};
use tracing::info;

use crate::nodes::{self, Node, NodeInfo};
use crate::supervisor_client::Client;

pub const COOKIE_NAME: &str = "swing_session";

#[derive(Clone)]
pub struct AppState {
    pub token: String,
    pub events: broadcast::Sender<Event>,
    pub log: Arc<Mutex<Vec<Event>>>,
    pub data_dir: PathBuf,
    pub version: &'static str,
    pub nodes: Arc<Mutex<Vec<Node>>>,
    pub containers: Arc<Mutex<HashMap<String, String>>>,
    pub model_proxies: Arc<Mutex<HashMap<String, tokio::task::JoinHandle<()>>>>,
    pub ingress: Arc<Mutex<HashMap<String, IngressRoute>>>,
    pub port: u16,
    pub guest_bin_dir: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct IngressRoute {
    pub host: String,
    pub container: String,
    /// TCP port inside the container.
    pub port: u16,
    pub session: Arc<str>,
    pub token: Arc<Mutex<Option<AuthToken>>>,
}

#[derive(Debug)]
pub struct AuthToken {
    pub value: String,
    pub created: Instant,
}

pub(crate) const INGRESS_COOKIE: &str = "swing_ingress_session";
const INGRESS_TOKEN_TTL: Duration = Duration::from_secs(10 * 60);

pub struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
    }
}

fn unexpected_response(other: CoreResponse) -> ApiError {
    ApiError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("unexpected response {other:?}"),
    )
}

impl From<RequestError> for ApiError {
    fn from(e: RequestError) -> Self {
        ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({ "error": self.message }))).into_response()
    }
}

pub async fn emit(state: &AppState, event: Event) {
    const MAX_EVENTS: usize = 4096;
    let mut log = state.log.lock().await;
    log.push(event.clone());
    if log.len() > MAX_EVENTS {
        let excess = log.len() - MAX_EVENTS;
        log.drain(0..excess);
    }
    drop(log);
    let _ = state.events.send(event);
}

fn redact_argv(argv: &[String]) -> Vec<String> {
    const MAX_ARGS: usize = 32;
    const MAX_ARG_CHARS: usize = 512;

    let mut out = Vec::with_capacity(argv.len().min(MAX_ARGS));
    let mut previous_is_secret_flag = false;
    for arg in argv.iter().take(MAX_ARGS) {
        let mut redacted = if previous_is_secret_flag {
            "[redacted]".to_string()
        } else {
            redact_arg(arg)
        };
        if redacted.chars().count() > MAX_ARG_CHARS {
            redacted = redacted.chars().take(MAX_ARG_CHARS).collect::<String>() + "…";
        }
        out.push(redacted);
        previous_is_secret_flag = is_secret_flag(arg);
    }
    out
}

fn is_secret_flag(arg: &str) -> bool {
    let flag = arg.trim_start_matches('-').to_ascii_lowercase();
    matches!(
        flag.as_str(),
        "token" | "password" | "passwd" | "secret" | "api-key" | "apikey"
    ) || flag.ends_with("_token")
        || flag.ends_with("-token")
        || flag.ends_with("_key")
        || flag.ends_with("-key")
        || flag.ends_with("_secret")
        || flag.ends_with("-secret")
        || flag.ends_with("_password")
        || flag.ends_with("-password")
}

fn redact_arg(arg: &str) -> String {
    let lower = arg.to_ascii_lowercase();
    if let Some(pos) = lower.find("bearer ") {
        return format!("{}Bearer [redacted]", &arg[..pos]);
    }
    if let Some(pos) = lower.find("authorization:") {
        return format!("{}Authorization: [redacted]", &arg[..pos]);
    }
    if let Some((key, _value)) = arg.split_once('=') {
        let bare = key.trim_start_matches('-').to_ascii_lowercase();
        if matches!(
            bare.as_str(),
            "token" | "password" | "passwd" | "secret" | "api-key" | "apikey"
        ) || bare.ends_with("_token")
            || bare.ends_with("-token")
            || bare.ends_with("_key")
            || bare.ends_with("-key")
            || bare.ends_with("_secret")
            || bare.ends_with("-secret")
            || bare.ends_with("_password")
            || bare.ends_with("-password")
        {
            return format!("{key}=[redacted]");
        }
    }
    arg.to_string()
}

pub fn build_router(state: AppState) -> Router {
    let mut router = Router::new()
        .route("/api/health", get(health))
        .route("/api/events", get(events))
        .route("/api/nodes", get(list_nodes).post(create_node))
        .route("/api/nodes/{id}", delete(delete_node))
        .route(
            "/api/nodes/{id}/containers",
            get(list_containers).post(create_container),
        )
        .route("/api/containers/{id}", delete(destroy_container))
        .route("/api/containers/{id}/agent", post(start_agent))
        .route("/api/containers/{id}/ingress", post(create_ingress))
        .route("/api/ingress", get(list_ingress))
        .route("/api/ingress/{host}", delete(delete_ingress))
        .route("/api/containers/{id}/exec", post(exec))
        .route("/api/containers/{id}/exec/ws", get(exec_ws))
        .route("/api/containers/{id}/fs", get(fs_list).delete(fs_remove))
        .route(
            "/api/containers/{id}/fs/content",
            get(fs_read).put(fs_write),
        )
        .route("/api/containers/{id}/fs/mkdir", post(fs_mkdir))
        .route("/api/containers/{id}/fs/rename", post(fs_rename))
        .route("/api/containers/{id}/promote", post(promote))
        .route("/api/bootstrap", post(bootstrap))
        .route("/api/store", get(store_status))
        .route("/api/audit", get(audit))
        .route("/api/disk-images", post(build_disk_image))
        .route("/api/disk-images/current", get(current_disk_image));

    let static_dir = web_dist_of();
    if static_dir.is_dir() {
        let index = static_dir.join("index.html");
        let service = ServeDir::new(&static_dir).fallback(ServeFile::new(index));
        router = router.fallback_service(service);
    } else {
        router = router.fallback(fallback_html);
    }

    router
        .layer(middleware::from_fn_with_state(state.clone(), auth))
        .layer(middleware::from_fn_with_state(state.clone(), host_dispatch))
        .layer(middleware::from_fn(security_headers))
        .with_state(state)
}

fn web_dist_of() -> PathBuf {
    if let Ok(p) = std::env::var("SWING_WEB_DIST") {
        return PathBuf::from(p);
    }
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
    {
        for candidate in [
            dir.join("web"),
            dir.join("../../web/dist"),
            dir.join("../share/swing/web"),
        ] {
            if candidate.is_dir() {
                return candidate;
            }
        }
    }
    PathBuf::from("web/dist")
}

async fn fallback_html() -> impl IntoResponse {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        "<!doctype html><html><body><h1>Swing</h1><p>The web app has not been built. Run <code>pnpm install && pnpm build</code> in <code>web/</code>.</p></body></html>",
    )
}

async fn health(State(state): State<AppState>) -> impl IntoResponse {
    let nodes = state.nodes.lock().await;
    Json(json!({
        "status": "ok",
        "version": state.version,
        "nodes": nodes.len(),
    }))
}

fn token_from_query(query: Option<&str>) -> Option<String> {
    let query = query?;
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == "token" {
            return Some(percent_decode(v));
        }
    }
    None
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                if let (Some(hi), Some(lo)) = (hi, lo) {
                    out.push((hi * 16 + lo) as u8);
                    i += 3;
                    continue;
                }
                out.push(b'%');
                i += 1;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn cookie_token(headers: &HeaderMap) -> Option<String> {
    let cookies = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in cookies.split(';') {
        let part = part.trim();
        if let Some(value) = part.strip_prefix(&format!("{COOKIE_NAME}=")) {
            return Some(value.to_string());
        }
    }
    None
}

fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    value.strip_prefix("Bearer ").map(|s| s.to_string())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

const ALLOWED_HOSTS: &[&str] = &["swing.localhost", "localhost", "127.0.0.1", "[::1]"];

fn host_allowed(headers: &HeaderMap) -> bool {
    let Some(value) = headers.get(header::HOST) else {
        return false;
    };
    let Ok(host) = value.to_str() else {
        return false;
    };
    let host = if let Some(rest) = host.strip_prefix('[') {
        match rest.find(']') {
            Some(end) => &host[..end + 2],
            None => return false,
        }
    } else {
        host.split(':').next().unwrap_or(host)
    };
    let host = host.trim_end_matches('.');
    ALLOWED_HOSTS
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(host))
}

fn origin_allowed(origin: &str, port: u16) -> bool {
    if origin == "null" {
        return false;
    }
    let Ok(uri) = origin.parse::<axum::http::Uri>() else {
        return false;
    };
    if uri.scheme_str() != Some("http") || uri.port_u16().unwrap_or(80) != port {
        return false;
    }
    uri.host().is_some_and(|host| {
        let host = host.trim_end_matches('.');
        ALLOWED_HOSTS
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(host))
    })
}

fn request_provenance_allowed(headers: &HeaderMap, enforce_fetch_site: bool, port: u16) -> bool {
    if enforce_fetch_site {
        if let Some(site) = headers.get("sec-fetch-site") {
            match site.to_str() {
                Ok(site) if !site.eq_ignore_ascii_case("cross-site") => {}
                _ => return false,
            }
        }
    }
    if let Some(origin) = headers.get(header::ORIGIN) {
        match origin.to_str() {
            Ok(origin) if origin_allowed(origin, port) => {}
            _ => return false,
        }
    }
    true
}

async fn security_headers(req: HttpRequest, next: Next) -> Response {
    let is_api = req.uri().path().starts_with("/api/");
    let is_control = host_allowed(req.headers());
    let mut response = next.run(req).await;
    let headers = response.headers_mut();
    if is_control {
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(
                "default-src 'self'; connect-src 'self' ws: wss:; img-src 'self' data:; \
                 style-src 'self' 'unsafe-inline'; script-src 'self'; object-src 'none'; \
                 base-uri 'none'; frame-ancestors 'none'",
            ),
        );
        headers.insert(
            HeaderName::from_static("referrer-policy"),
            HeaderValue::from_static("no-referrer"),
        );
        headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    }
    // Ingress routes own their content and framing rules; only apply neutral
    // transport hardening here.
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if is_api {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    response
}

fn request_host(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::HOST)?.to_str().ok()?;
    let host = if let Some(rest) = value.strip_prefix('[') {
        let end = rest.find(']')?;
        &value[..end + 2]
    } else {
        value.split(':').next().unwrap_or(value)
    };
    Some(host.trim_end_matches('.').to_ascii_lowercase())
}

async fn host_dispatch(State(state): State<AppState>, req: HttpRequest, next: Next) -> Response {
    if host_allowed(req.headers()) {
        return next.run(req).await;
    }
    let Some(host) = request_host(req.headers()) else {
        return (StatusCode::MISDIRECTED_REQUEST, "missing Host header\n").into_response();
    };
    let route = state.ingress.lock().await.get(&host).cloned();
    match route {
        Some(route) => serve_ingress(state, route, req).await,
        None => (StatusCode::MISDIRECTED_REQUEST, "unknown Host header\n").into_response(),
    }
}

async fn serve_ingress(state: AppState, route: IngressRoute, req: HttpRequest) -> Response {
    if let Some(site) = req.headers().get("sec-fetch-site") {
        match site.to_str() {
            Ok(site) if !site.eq_ignore_ascii_case("cross-site") => {}
            _ => {
                return text_response(StatusCode::FORBIDDEN, "cross-site requests are not allowed")
            }
        }
    }
    if let Some(origin) = req.headers().get(header::ORIGIN) {
        let Ok(origin) = origin.to_str() else {
            return text_response(StatusCode::FORBIDDEN, "invalid Origin header");
        };
        let expected = format!("http://{}:{}", route.host, state.port);
        if origin != expected {
            return text_response(
                StatusCode::FORBIDDEN,
                "cross-origin requests are not allowed",
            );
        }
    }

    let query = req.uri().query().unwrap_or_default();
    let is_auth = req.uri().path() == "/_swing/ingress/auth";
    if is_auth {
        let Some(token) = token_from_query(Some(query)) else {
            return text_response(StatusCode::UNAUTHORIZED, "missing ingress token");
        };
        let mut guard = route.token.lock().await;
        let valid = guard.as_ref().is_some_and(|stored| {
            stored.created.elapsed() <= INGRESS_TOKEN_TTL
                && constant_time_eq(token.as_bytes(), stored.value.as_bytes())
        });
        if !valid {
            return text_response(StatusCode::UNAUTHORIZED, "invalid or expired ingress token");
        }
        *guard = None;
        drop(guard);
        let cookie = format!(
            "{INGRESS_COOKIE}={}; HttpOnly; SameSite=Strict; Path=/",
            route.session
        );
        return Response::builder()
            .status(StatusCode::SEE_OTHER)
            .header(header::SET_COOKIE, cookie)
            .header(header::LOCATION, "/")
            .header(header::CACHE_CONTROL, "no-store")
            .body(Body::empty())
            .unwrap();
    }

    let authorized = cookie_value(req.headers(), INGRESS_COOKIE)
        .is_some_and(|value| constant_time_eq(value.as_bytes(), route.session.as_bytes()));
    if !authorized {
        return text_response(StatusCode::UNAUTHORIZED, "ingress authentication required");
    }

    let client = match container_client(&state, &route.container).await {
        Ok(client) => client,
        Err(e) => return e.into_response(),
    };
    crate::proxy::ingress::forward(
        client,
        crate::proxy::ingress::Target {
            container: route.container.clone(),
            port: route.port,
            host: route.host.clone(),
            public_port: state.port,
        },
        req,
    )
    .await
}

fn cookie_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let cookies = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in cookies.split(';') {
        let part = part.trim();
        if let Some(value) = part.strip_prefix(&format!("{name}=")) {
            return Some(value);
        }
    }
    None
}

pub(crate) fn strip_cookie(header: &str, name: &str) -> String {
    header
        .split(';')
        .map(str::trim)
        .filter(|part| !part.is_empty() && !part.starts_with(&format!("{name}=")))
        .collect::<Vec<_>>()
        .join("; ")
}

fn text_response(status: StatusCode, message: &str) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        format!("{message}\n"),
    )
        .into_response()
}

async fn create_ingress(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<IngressRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if body.port == 0 {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "port must be between 1 and 65535",
        ));
    }
    let node = container_node(&state, &id).await?;
    let _ = node_client(&state, &node).await?;

    let host = loop {
        let label = uuid::Uuid::new_v4().simple().to_string();
        let candidate = format!("app-{}.swing.localhost", &label[..12]);
        if !state.ingress.lock().await.contains_key(&candidate) {
            break candidate;
        }
    };
    let token = server_token();
    let route = IngressRoute {
        host: host.clone(),
        container: id,
        port: body.port,
        session: Arc::from(server_token()),
        token: Arc::new(Mutex::new(Some(AuthToken {
            value: token.clone(),
            created: Instant::now(),
        }))),
    };
    state.ingress.lock().await.insert(host.clone(), route);
    Ok(Json(json!({
        "host": host,
        "port": body.port,
        "url": format!(
            "http://{host}:{}/_swing/ingress/auth?token={token}",
            state.port
        ),
    })))
}

async fn list_ingress(State(state): State<AppState>) -> Json<Vec<serde_json::Value>> {
    let ingress = state.ingress.lock().await;
    Json(
        ingress
            .values()
            .map(|route| {
                json!({
                    "host": route.host,
                    "container": route.container,
                    "port": route.port,
                    "url": format!("http://{}:{}/", route.host, state.port),
                })
            })
            .collect(),
    )
}

async fn delete_ingress(
    State(state): State<AppState>,
    UrlPath(host): UrlPath<String>,
) -> Result<StatusCode, ApiError> {
    let removed = state
        .ingress
        .lock()
        .await
        .remove(&host.to_ascii_lowercase());
    match removed {
        Some(_) => Ok(StatusCode::NO_CONTENT),
        None => Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "no such ingress route",
        )),
    }
}

#[derive(Deserialize)]
struct IngressRequest {
    port: u16,
}

async fn auth(State(state): State<AppState>, req: HttpRequest, next: Next) -> Response {
    if !host_allowed(req.headers()) {
        return (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "invalid Host header\n",
        )
            .into_response();
    }
    let state_changing = !matches!(req.method(), &Method::GET | &Method::HEAD);
    let websocket = req.headers().contains_key(header::UPGRADE);
    if !request_provenance_allowed(req.headers(), state_changing || websocket, state.port) {
        return (
            StatusCode::FORBIDDEN,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "cross-site requests are not allowed\n",
        )
            .into_response();
    }
    if let Some(candidate) = token_from_query(req.uri().query()) {
        if constant_time_eq(candidate.as_bytes(), state.token.as_bytes()) {
            let path = req.uri().path().to_string();
            let cookie = format!(
                "{COOKIE_NAME}={}; HttpOnly; SameSite=Strict; Path=/",
                state.token
            );
            return Response::builder()
                .status(StatusCode::SEE_OTHER)
                .header(header::SET_COOKIE, cookie)
                .header(header::LOCATION, path)
                .body(Body::empty())
                .unwrap();
        }
    }

    let provided = bearer_token(req.headers()).or_else(|| cookie_token(req.headers()));
    match provided {
        Some(t) if constant_time_eq(t.as_bytes(), state.token.as_bytes()) => next.run(req).await,
        _ => (
            StatusCode::UNAUTHORIZED,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "unauthorized: open the URL printed by `swing` (it contains an access token)\n",
        )
            .into_response(),
    }
}

async fn node_client(state: &AppState, node_id: &str) -> Result<Client, ApiError> {
    let nodes = state.nodes.lock().await;
    nodes
        .iter()
        .find(|p| p.id == node_id)
        .map(|p| p.client.clone())
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "no such node"))
}

async fn node_kind(state: &AppState, node_id: &str) -> Result<NodeKind, ApiError> {
    let nodes = state.nodes.lock().await;
    nodes
        .iter()
        .find(|p| p.id == node_id)
        .map(|p| p.kind)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "no such node"))
}

async fn container_node(state: &AppState, container: &str) -> Result<String, ApiError> {
    state
        .containers
        .lock()
        .await
        .get(container)
        .cloned()
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "no such container"))
}

async fn container_client(state: &AppState, container: &str) -> Result<Client, ApiError> {
    let node = container_node(state, container).await?;
    node_client(state, &node).await
}

async fn list_nodes(State(state): State<AppState>) -> Json<Vec<NodeInfo>> {
    let nodes = state.nodes.lock().await;
    Json(nodes.iter().map(|p| p.info()).collect())
}

#[derive(Deserialize)]
struct CreateNodeRequest {
    kind: NodeKind,
    image: Option<String>,
}

async fn create_node(
    State(state): State<AppState>,
    Json(body): Json<CreateNodeRequest>,
) -> Result<Json<NodeInfo>, ApiError> {
    match body.kind {
        NodeKind::Physical => Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "the host node already exists; create a virtual node",
        )),
        NodeKind::Virtual => {
            let image = body
                .image
                .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "image is required"))?;
            let node = nodes::boot_virtual_node(&state.data_dir, &image)
                .await
                .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, format!("{e:#}")))?;
            let info = node.info();
            state.nodes.lock().await.push(node);
            emit(
                &state,
                Event::NodeCreated {
                    node: info.id.clone(),
                    kind: info.kind.as_str().into(),
                },
            )
            .await;
            Ok(Json(info))
        }
    }
}

async fn delete_node(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
) -> Result<StatusCode, ApiError> {
    if id == "host" {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "cannot destroy the host node",
        ));
    }
    let node = {
        let mut nodes = state.nodes.lock().await;
        let idx = nodes
            .iter()
            .position(|p| p.id == id)
            .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "no such node"))?;
        nodes.remove(idx)
    };

    let container_ids: Vec<String> = {
        let containers = state.containers.lock().await;
        containers
            .iter()
            .filter(|(_, node)| **node == id)
            .map(|(container, _)| container.clone())
            .collect()
    };
    for container in container_ids {
        forget_container(&state, &container).await;
    }

    if let Some(mut vm) = node.vm {
        let _ = vm.child.kill().await;
        let _ = vm.child.wait().await;
        let _ = std::fs::remove_dir_all(&vm.dir);
    }
    emit(
        &state,
        Event::NodeExited {
            node: id,
            status: "destroyed".into(),
        },
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}

async fn list_containers(
    State(state): State<AppState>,
    UrlPath(node): UrlPath<String>,
) -> Result<Json<Vec<ContainerInfo>>, ApiError> {
    let node_kind = node_kind(&state, &node).await?;
    let client = node_client(&state, &node).await?;
    match client.request(&Request::ListContainers).await? {
        CoreResponse::Containers(c) => Ok(Json(
            c.into_iter()
                .filter(|container| !container.internal)
                .map(|mut container| {
                    container.node_kind = node_kind;
                    container
                })
                .collect(),
        )),
        other => Err(unexpected_response(other)),
    }
}

async fn create_container(
    State(state): State<AppState>,
    UrlPath(node): UrlPath<String>,
    Json(mut spec): Json<ContainerSpec>,
) -> Result<Json<ContainerInfo>, ApiError> {
    let node_kind = node_kind(&state, &node).await?;
    let client = node_client(&state, &node).await?;
    if spec.name.trim().is_empty() {
        spec.name = "container".into();
    }
    let resp = client.request(&Request::CreateContainer(spec)).await?;
    match resp {
        CoreResponse::Container(mut info) => {
            info.node_kind = node_kind;
            state
                .containers
                .lock()
                .await
                .insert(info.id.clone(), node.clone());
            if !info.internal {
                emit(
                    &state,
                    Event::ContainerCreated {
                        container: info.id.clone(),
                        node: node.clone(),
                        node_kind: info.node_kind.as_str().into(),
                    },
                )
                .await;
            }
            Ok(Json(info))
        }
        other => Err(unexpected_response(other)),
    }
}

async fn start_agent(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let node = container_node(&state, &id).await?;
    if node_kind(&state, &node).await? != NodeKind::Virtual {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "the agent proxy is only available in VM containers",
        ));
    }

    let mut proxies = state.model_proxies.lock().await;
    if let Some(handle) = proxies.get(&id) {
        if !handle.is_finished() {
            return Ok(Json(json!({ "ok": true })));
        }
        proxies.remove(&id);
    }

    let client = node_client(&state, &node).await?;
    let config = crate::proxy::model::config(std::env::var("OPENCODE_API_KEY").ok());
    let handle = crate::proxy::start(client, id.clone(), config)
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
    proxies.insert(id, handle);
    Ok(Json(json!({ "ok": true })))
}

async fn destroy_container(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
) -> Result<StatusCode, ApiError> {
    let client = container_client(&state, &id).await?;
    client
        .request(&Request::DestroyContainer {
            container: id.clone(),
        })
        .await?;
    forget_container(&state, &id).await;
    Ok(StatusCode::NO_CONTENT)
}

async fn forget_container(state: &AppState, id: &str) {
    state.containers.lock().await.remove(id);
    if let Some(handle) = state.model_proxies.lock().await.remove(id) {
        handle.abort();
    }
    state
        .ingress
        .lock()
        .await
        .retain(|_, route| route.container != id);
}

fn fs_error(e: RequestError) -> ApiError {
    let status = match e.code() {
        Some("not_found") => StatusCode::NOT_FOUND,
        Some("escape") | Some("not_permitted") => StatusCode::FORBIDDEN,
        _ => StatusCode::BAD_REQUEST,
    };
    ApiError::new(status, e.to_string())
}

async fn fs_call(state: &AppState, container: &str, op: FsOp) -> Result<FsResult, ApiError> {
    let client = container_client(state, container).await?;
    let resp = match client
        .request(&Request::Fs {
            container: container.to_string(),
            op,
        })
        .await
    {
        Ok(resp) => resp,
        Err(e) => {
            if matches!(e.code(), Some("escape") | Some("not_permitted")) {
                emit(
                    state,
                    Event::FsDenied {
                        container: container.to_string(),
                        reason: e.to_string(),
                    },
                )
                .await;
            }
            return Err(fs_error(e));
        }
    };
    match resp {
        CoreResponse::Fs(r) => Ok(r),
        other => Err(unexpected_response(other)),
    }
}

#[derive(Deserialize)]
struct PathQuery {
    #[serde(default)]
    path: String,
}

async fn fs_list(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
    Query(q): Query<PathQuery>,
) -> Result<Json<Vec<DirEntry>>, ApiError> {
    match fs_call(&state, &id, FsOp::List { path: q.path }).await? {
        FsResult::Dir(entries) => Ok(Json(entries)),
        other => Err(ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("unexpected result {other:?}"),
        )),
    }
}

async fn fs_read(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
    Query(q): Query<PathQuery>,
) -> Result<Response, ApiError> {
    match fs_call(&state, &id, FsOp::Read { path: q.path }).await? {
        FsResult::Read(bytes) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .body(Body::from(bytes))
            .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
        other => Err(ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("unexpected result {other:?}"),
        )),
    }
}

async fn fs_write(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
    Query(q): Query<PathQuery>,
    body: Bytes,
) -> Result<Json<serde_json::Value>, ApiError> {
    fs_call(
        &state,
        &id,
        FsOp::Write {
            path: q.path,
            data: body.to_vec(),
        },
    )
    .await?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct NamedPath {
    path: String,
}

#[derive(Deserialize)]
struct RenameRequest {
    from: String,
    to: String,
}

async fn fs_mkdir(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<NamedPath>,
) -> Result<Json<serde_json::Value>, ApiError> {
    fs_call(&state, &id, FsOp::Mkdir { path: body.path }).await?;
    Ok(Json(json!({ "ok": true })))
}

async fn fs_rename(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<RenameRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    fs_call(
        &state,
        &id,
        FsOp::Rename {
            from: body.from,
            to: body.to,
        },
    )
    .await?;
    Ok(Json(json!({ "ok": true })))
}

async fn fs_remove(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
    Query(q): Query<PathQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    fs_call(&state, &id, FsOp::Remove { path: q.path }).await?;
    Ok(Json(json!({ "ok": true })))
}

async fn exec(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
    Json(mut exec): Json<ExecRequest>,
) -> Result<Response, ApiError> {
    let client = container_client(&state, &id).await?;
    if exec.timeout_ms.is_none() {
        exec.timeout_ms = Some(15 * 60 * 1000);
    }
    emit(
        &state,
        Event::Command {
            container: id.clone(),
            argv: redact_argv(&exec.argv),
        },
    )
    .await;
    let stream = crate::supervisor_client::exec(
        &client,
        Request::Exec {
            container: id,
            exec,
        },
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Body::from_stream(stream))
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

async fn events(
    State(state): State<AppState>,
) -> Sse<impl futures::Stream<Item = Result<SseEvent, std::convert::Infallible>>> {
    let mut rx = state.events.subscribe();
    let stream = async_stream::stream! {
        loop {
            match rx.recv().await {
                Ok(event) => {
                    let data = serde_json::to_string(&event).unwrap_or_default();
                    yield Ok(SseEvent::default().data(data));
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    };
    Sse::new(stream).keep_alive(KeepAlive::default())
}

async fn bootstrap(State(state): State<AppState>) -> Result<Json<StoreStatus>, ApiError> {
    let client = node_client(&state, "host").await?;
    emit(&state, Event::BootstrapStarted).await;
    let resp = client.request(&Request::Bootstrap).await?;
    match resp {
        CoreResponse::StoreStatus(status) => {
            emit(
                &state,
                Event::BootstrapFinished {
                    store_entries: status.store_paths,
                },
            )
            .await;
            Ok(Json(status))
        }
        other => Err(unexpected_response(other)),
    }
}

async fn audit(State(state): State<AppState>) -> Json<Vec<Event>> {
    Json(state.log.lock().await.clone())
}

async fn store_status(State(state): State<AppState>) -> Result<Json<StoreStatus>, ApiError> {
    let client = node_client(&state, "host").await?;
    match client.request(&Request::StoreStatus).await? {
        CoreResponse::StoreStatus(status) => Ok(Json(status)),
        other => Err(unexpected_response(other)),
    }
}

#[derive(Deserialize)]
struct PromoteRequest {
    paths: Vec<String>,
}

async fn promote(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<PromoteRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let client = container_client(&state, &id).await?;
    emit(
        &state,
        Event::PromotionRequested {
            paths: body.paths.clone(),
        },
    )
    .await;
    match client
        .request(&Request::Promote {
            container: id,
            paths: body.paths.clone(),
            allow_existing: false,
        })
        .await
    {
        Ok(CoreResponse::Promoted { paths }) => {
            emit(
                &state,
                Event::PromotionAccepted {
                    paths: paths.clone(),
                },
            )
            .await;
            Ok(Json(json!({ "promoted": paths })))
        }
        Ok(other) => Err(unexpected_response(other)),
        Err(e) => {
            emit(
                &state,
                Event::PromotionRejected {
                    paths: body.paths,
                    reason: format!("{e:#}"),
                },
            )
            .await;
            Err(ApiError::new(StatusCode::BAD_REQUEST, format!("{e:#}")))
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum TermMessage {
    Start {
        argv: Vec<String>,
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        env: Vec<(String, String)>,
        #[serde(default)]
        rows: Option<u16>,
        #[serde(default)]
        cols: Option<u16>,
    },
    Resize {
        rows: u16,
        cols: u16,
    },
    Reset,
}

async fn exec_ws(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
    ws: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    let client = container_client(&state, &id).await?;
    Ok(ws.on_upgrade(move |socket| exec_ws_session(socket, state, client, id)))
}

async fn exec_ws_session(socket: WebSocket, state: AppState, client: Client, container: String) {
    let (mut sink, mut incoming) = socket.split();

    let start = loop {
        match incoming.next().await {
            Some(Ok(Message::Text(text))) => {
                match serde_json::from_str::<TermMessage>(text.as_str()) {
                    Ok(TermMessage::Start {
                        argv,
                        cwd,
                        env,
                        rows,
                        cols,
                    }) => break (argv, cwd, env, rows, cols),
                    Ok(_) => continue,
                    Err(e) => {
                        send_ws_error(&mut sink, format!("bad start message: {e}")).await;
                        return;
                    }
                }
            }
            Some(Ok(Message::Close(_))) | None => return,
            Some(Ok(_)) => continue,
            Some(Err(_)) => return,
        }
    };

    let (argv, cwd, env, rows, cols) = start;
    if argv.is_empty() {
        send_ws_error(&mut sink, "empty argv".into()).await;
        return;
    }

    emit(
        &state,
        Event::Command {
            container: container.clone(),
            argv: redact_argv(&argv),
        },
    )
    .await;

    let size = TerminalSize {
        rows: rows.unwrap_or(24).max(1),
        cols: cols.unwrap_or(80).max(1),
    };
    let exec = ExecRequest {
        argv,
        cwd,
        env,
        timeout_ms: Some(15 * 60 * 1000),
        pty: true,
        size: Some(size),
    };

    let mut stream = match client.open_stream(&Request::Exec { container, exec }).await {
        Ok(stream) => stream,
        Err(e) => {
            send_ws_error(&mut sink, format!("{e:#}")).await;
            return;
        }
    };

    let _ = sink
        .send(Message::Text(
            json!({ "type": "started" }).to_string().into(),
        ))
        .await;

    loop {
        tokio::select! {
            message = incoming.next() => {
                match message {
                    Some(Ok(Message::Binary(data))) => {
                        let frame = Frame::encode(stream.id, Kind::Data, &StreamData::Stdin(data.to_vec()));
                        if let Ok(frame) = frame {
                            if stream.send_frame(frame).await.is_err() {
                                break;
                            }
                        }
                    }
                    Some(Ok(Message::Text(text))) => {
                        match serde_json::from_str::<TermMessage>(text.as_str()) {
                            Ok(TermMessage::Resize { rows, cols }) => {
                                let frame = Frame::encode(
                                    stream.id,
                                    Kind::Resize,
                                    &TerminalSize { rows, cols },
                                );
                                if let Ok(frame) = frame {
                                    if stream.send_frame(frame).await.is_err() {
                                        break;
                                    }
                                }
                            }
                            Ok(TermMessage::Reset) => {
                                let _ = stream.reset().await;
                            }
                            _ => {}
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        let _ = stream.reset().await;
                        break;
                    }
                    Some(Err(_)) => break,
                    _ => {}
                }
            }
            frame = stream.recv() => {
                match frame {
                    Some(frame) if frame.kind == Kind::Data => {
                        if let Ok(data) = frame.decode::<StreamData>() {
                            let bytes = match data {
                                StreamData::Stdout(bytes) | StreamData::Stderr(bytes) => bytes,
                                StreamData::Stdin(_) | StreamData::Raw(_) => continue,
                            };
                            if sink.send(Message::Binary(bytes.into())).await.is_err() {
                                break;
                            }
                        }
                    }
                    Some(frame) if frame.kind == Kind::Resp => {
                        if let Ok(CoreResponse::ExecExit { code }) = frame.decode() {
                            let _ = sink
                                .send(Message::Text(
                                    json!({ "type": "exit", "code": code })
                                        .to_string()
                                        .into(),
                                ))
                                .await;
                            break;
                        }
                    }
                    Some(frame) if frame.kind == Kind::Err => {
                        let e: ErrorBody = frame
                            .decode()
                            .unwrap_or_else(|_| ErrorBody::new("executor", "exec failed"));
                        send_ws_error(&mut sink, format!("{}: {}", e.code, e.message)).await;
                        break;
                    }
                    Some(_) => {}
                    None => break,
                }
            }
        }
    }
}

async fn send_ws_error(sink: &mut futures::stream::SplitSink<WebSocket, Message>, message: String) {
    let _ = sink
        .send(Message::Text(
            json!({ "type": "error", "message": message })
                .to_string()
                .into(),
        ))
        .await;
}

async fn current_disk_image(State(state): State<AppState>) -> Json<serde_json::Value> {
    let image = state
        .guest_bin_dir
        .as_deref()
        .and_then(|guest| nodes::cached_disk_image(&state.data_dir, guest));
    Json(json!({ "image": image }))
}

async fn build_disk_image(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let guest_bin = state.guest_bin_dir.clone().ok_or_else(|| {
        ApiError::new(
            StatusCode::PRECONDITION_FAILED,
            "guest binaries not found; run scripts/build-guest-bin.sh or set SWING_GUEST_BIN_DIR",
        )
    })?;
    let client = node_client(&state, "host").await?;
    let image = nodes::build_disk_image(&client, &state.data_dir, &guest_bin)
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
    Ok(Json(json!({ "image": image })))
}

pub fn new_event_channel() -> broadcast::Sender<Event> {
    broadcast::channel(1024).0
}

pub async fn start_supervisor(
    supervisor_bin: &Path,
    child_stream: tokio::net::UnixStream,
    data_dir: &Path,
    unsafe_direct: bool,
) -> Result<tokio::process::Child> {
    use std::os::unix::io::AsRawFd;

    let child_fd = child_stream.as_raw_fd();
    let mut cmd = tokio::process::Command::new(supervisor_bin);
    cmd.arg("--control-fd")
        .arg("3")
        .arg("--executor")
        .arg(
            supervisor_bin
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join("swing-executor"),
        )
        .arg("--data-dir")
        .arg(data_dir)
        .kill_on_drop(true);
    if unsafe_direct {
        cmd.arg("--unsafe-direct");
    }

    swing_channel::fd::pass_as_3(&mut cmd, child_fd);

    let child = cmd
        .spawn()
        .with_context(|| format!("starting {}", supervisor_bin.display()))?;
    drop(child_stream);
    info!("started supervisor with an inherited control socket");
    Ok(child)
}

fn create_private_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("setting permissions on {}", dir.display()))?;
    }
    Ok(())
}

pub fn ensure_dirs(data_dir: &Path) -> Result<()> {
    for dir in [
        data_dir.to_path_buf(),
        data_dir.join("workspaces"),
        data_dir.join("run"),
        data_dir.join("nix"),
        data_dir.join("images"),
        data_dir.join("vms"),
        data_dir.join("builds"),
        data_dir.join("cache"),
        data_dir.join("log"),
    ] {
        create_private_dir(&dir)?;
    }
    Ok(())
}

pub fn random_token() -> String {
    use base64::Engine;
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

fn server_token() -> String {
    crate::server::random_token()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.insert(*name, HeaderValue::from_static(value));
        }
        headers
    }

    #[test]
    fn accepts_only_loopback_hosts() {
        for host in [
            "swing.localhost",
            "swing.localhost:1234",
            "localhost:8080",
            "127.0.0.1:9",
            "[::1]:9",
        ] {
            assert!(
                host_allowed(&headers(&[("host", host)])),
                "{host} should be allowed"
            );
        }
        for host in ["evil.example", "swing.localhost.evil", "169.254.1.1"] {
            assert!(
                !host_allowed(&headers(&[("host", host)])),
                "{host} should be rejected"
            );
        }
        assert!(!host_allowed(&HeaderMap::new()));
    }

    #[test]
    fn rejects_cross_site_origins() {
        assert!(origin_allowed("http://swing.localhost:1234", 1234));
        assert!(origin_allowed("http://localhost:1234", 1234));
        assert!(origin_allowed("http://127.0.0.1:1234", 1234));
        assert!(!origin_allowed("https://swing.localhost:1234", 1234));
        assert!(!origin_allowed("http://swing.localhost:1235", 1234));
        assert!(!origin_allowed("http://evil.example:1234", 1234));
        assert!(!origin_allowed("null", 1234));
        assert!(!origin_allowed("not a uri", 1234));
    }

    #[test]
    fn rejects_cross_site_provenance() {
        assert!(!request_provenance_allowed(
            &headers(&[("sec-fetch-site", "cross-site")]),
            true,
            1234
        ));
        assert!(!request_provenance_allowed(
            &headers(&[("origin", "https://evil.example")]),
            false,
            1234
        ));
        assert!(request_provenance_allowed(
            &headers(&[("sec-fetch-site", "cross-site")]),
            false,
            1234
        ));
        assert!(request_provenance_allowed(
            &headers(&[
                ("sec-fetch-site", "same-origin"),
                ("origin", "http://swing.localhost:1234"),
            ]),
            true,
            1234,
        ));
    }

    #[test]
    fn redacts_common_secret_arguments() {
        let argv = [
            "tool",
            "--token",
            "abc123",
            "--password=hunter2",
            "curl -H 'Authorization: Bearer topsecret'",
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
        let redacted = redact_argv(&argv);
        assert_eq!(redacted[0], "tool");
        assert_eq!(redacted[1], "--token");
        assert_eq!(redacted[2], "[redacted]");
        assert_eq!(redacted[3], "--password=[redacted]");
        assert!(!redacted[4].contains("topsecret"));
        assert!(redacted[4].contains("[redacted]"));
    }

    #[test]
    fn parses_request_hosts_for_dispatch() {
        assert_eq!(
            request_host(&headers(&[("host", "app-abc123.swing.localhost:3000")])).as_deref(),
            Some("app-abc123.swing.localhost")
        );
        assert_eq!(
            request_host(&headers(&[("host", "swing.localhost:3000")])).as_deref(),
            Some("swing.localhost")
        );
        assert_eq!(
            request_host(&headers(&[("host", "[::1]:3000")])).as_deref(),
            Some("[::1]")
        );
        assert_eq!(request_host(&HeaderMap::new()), None);
    }

    #[test]
    fn strips_only_the_reserved_cookie() {
        assert_eq!(
            strip_cookie("a=1; swing_ingress_session=secret; b=2", INGRESS_COOKIE),
            "a=1; b=2"
        );
        assert_eq!(
            strip_cookie("swing_ingress_session=secret", INGRESS_COOKIE),
            ""
        );
    }

    #[test]
    fn reads_named_cookie_values() {
        let headers = headers(&[("cookie", "a=1; swing_ingress_session=secret; b=2")]);
        assert_eq!(cookie_value(&headers, INGRESS_COOKIE), Some("secret"));
        assert_eq!(cookie_value(&headers, "missing"), None);
    }
}
