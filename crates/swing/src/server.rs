use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use axum::{
    body::{Body, Bytes},
    extract::{Path as UrlPath, Query, Request as HttpRequest, State},
    http::{header, HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{
        sse::{Event as SseEvent, KeepAlive, Sse},
        IntoResponse, Response,
    },
    routing::{delete, get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::json;
use swing_core::{
    ContainerInfo, ContainerSpec, DirEntry, Event, ExecRequest, FsOp, FsResult, Request,
    Response as CoreResponse, StoreStatus, Tier,
};
use tokio::sync::{broadcast, Mutex};
use tower_http::services::{ServeDir, ServeFile};
use tracing::info;

use crate::supervisor_client;

pub const COOKIE_NAME: &str = "swing_session";

#[derive(Clone)]
pub struct AppState {
    pub token: String,
    pub supervisor_socket: PathBuf,
    pub events: broadcast::Sender<Event>,
    pub log: Arc<Mutex<Vec<Event>>>,
    pub data_dir: PathBuf,
    pub version: &'static str,
}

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

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({ "error": self.message }))).into_response()
    }
}

pub async fn emit(state: &AppState, event: Event) {
    state.log.lock().await.push(event.clone());
    let _ = state.events.send(event);
}

pub fn build_router(state: AppState) -> Router {
    let data_dir = state.data_dir.clone();
    let mut router = Router::new()
        .route("/api/health", get(health))
        .route("/api/events", get(events))
        .route(
            "/api/places/host/containers",
            get(list_containers).post(create_container),
        )
        .route("/api/containers/{id}", delete(destroy_container))
        .route("/api/containers/{id}/exec", post(exec))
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
        .route("/api/images", post(build_image));

    let static_dir = web_dist_of(&data_dir);
    if static_dir.is_dir() {
        let index = static_dir.join("index.html");
        let service = ServeDir::new(&static_dir).fallback(ServeFile::new(index));
        router = router.fallback_service(service);
    } else {
        router = router.fallback(fallback_html);
    }

    router
        .layer(middleware::from_fn_with_state(state.clone(), auth))
        .with_state(state)
}

fn web_dist_of(_data_dir: &Path) -> PathBuf {
    if let Ok(p) = std::env::var("SWING_WEB_DIST") {
        return PathBuf::from(p);
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../web/dist")
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from("web/dist"))
}

async fn fallback_html() -> impl IntoResponse {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        "<!doctype html><html><body><h1>Swing</h1><p>The web app has not been built. Run <code>pnpm install && pnpm build</code> in <code>web/</code>.</p></body></html>",
    )
}

async fn health(State(state): State<AppState>) -> impl IntoResponse {
    Json(json!({
        "status": "ok",
        "version": state.version,
        "tiers": [Tier::Container.as_str()],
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

async fn auth(State(state): State<AppState>, req: HttpRequest, next: Next) -> Response {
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

async fn list_containers(
    State(state): State<AppState>,
) -> Result<Json<Vec<ContainerInfo>>, ApiError> {
    match supervisor_client::request(&state.supervisor_socket, &Request::ListContainers).await? {
        CoreResponse::Containers(c) => Ok(Json(c)),
        other => Err(ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("unexpected response {other:?}"),
        )),
    }
}

async fn create_container(
    State(state): State<AppState>,
    Json(mut spec): Json<ContainerSpec>,
) -> Result<Json<ContainerInfo>, ApiError> {
    spec.tier = Tier::Container;
    if spec.name.trim().is_empty() {
        spec.name = "container".into();
    }
    let resp =
        supervisor_client::request(&state.supervisor_socket, &Request::CreateContainer(spec))
            .await?;
    match resp {
        CoreResponse::Container(info) => {
            emit(
                &state,
                Event::ContainerCreated {
                    container: info.id.clone(),
                    place: "host".into(),
                    tier: info.tier.as_str().into(),
                },
            )
            .await;
            Ok(Json(info))
        }
        other => Err(ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("unexpected response {other:?}"),
        )),
    }
}

async fn destroy_container(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
) -> Result<StatusCode, ApiError> {
    supervisor_client::request(
        &state.supervisor_socket,
        &Request::DestroyContainer { container: id },
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

fn fs_error(e: anyhow::Error) -> ApiError {
    let msg = format!("{e:#}");
    let status = if msg.contains("not_found") {
        StatusCode::NOT_FOUND
    } else if msg.contains("escape") || msg.contains("not_permitted") {
        StatusCode::FORBIDDEN
    } else {
        StatusCode::BAD_REQUEST
    };
    ApiError::new(status, msg)
}

async fn fs_call(state: &AppState, container: &str, op: FsOp) -> Result<FsResult, ApiError> {
    let resp = supervisor_client::request(
        &state.supervisor_socket,
        &Request::Fs {
            container: container.to_string(),
            op,
        },
    )
    .await
    .map_err(fs_error)?;
    match resp {
        CoreResponse::Fs(r) => Ok(r),
        other => Err(ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("unexpected response {other:?}"),
        )),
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
    Json(exec): Json<ExecRequest>,
) -> Result<Response, ApiError> {
    let stream = supervisor_client::exec_stream(state.supervisor_socket.clone(), id, exec);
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
    emit(&state, Event::BootstrapStarted).await;
    let resp = supervisor_client::request(&state.supervisor_socket, &Request::Bootstrap).await?;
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
        other => Err(ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("unexpected response {other:?}"),
        )),
    }
}

async fn store_status(State(state): State<AppState>) -> Result<Json<StoreStatus>, ApiError> {
    let resp = supervisor_client::request(&state.supervisor_socket, &Request::StoreStatus).await?;
    match resp {
        CoreResponse::StoreStatus(status) => Ok(Json(status)),
        other => Err(ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("unexpected response {other:?}"),
        )),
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
    emit(
        &state,
        Event::PromotionRequested {
            paths: body.paths.clone(),
        },
    )
    .await;
    let resp = supervisor_client::request(
        &state.supervisor_socket,
        &Request::Promote {
            container: id,
            paths: body.paths.clone(),
        },
    )
    .await;
    match resp {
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
        Ok(other) => Err(ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("unexpected response {other:?}"),
        )),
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

async fn build_image() -> impl IntoResponse {
    (
        StatusCode::NOT_IMPLEMENTED,
        Json(json!({ "error": "image building is implemented in M2" })),
    )
}

pub fn new_event_channel() -> (broadcast::Sender<Event>, broadcast::Receiver<Event>) {
    broadcast::channel(1024)
}

#[allow(dead_code)]
fn _assert_send_sync() {
    fn assert<T: Send + Sync>() {}
    assert::<AppState>();
}

pub async fn start_supervisor(
    supervisor_bin: &Path,
    socket: &Path,
    data_dir: &Path,
    unsafe_direct: bool,
) -> Result<tokio::process::Child> {
    if let Some(parent) = socket.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let mut cmd = tokio::process::Command::new(supervisor_bin);
    cmd.arg("--socket")
        .arg(socket)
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
    let child = cmd
        .spawn()
        .with_context(|| format!("starting {}", supervisor_bin.display()))?;
    info!(socket = %socket.display(), "started supervisor");
    Ok(child)
}

pub async fn wait_for_socket(socket: &Path, attempts: u32) -> Result<()> {
    for _ in 0..attempts {
        if socket.exists() && tokio::net::UnixStream::connect(socket).await.is_ok() {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    bail!("supervisor did not become ready at {}", socket.display())
}

pub fn ensure_dirs(data_dir: &Path) -> Result<()> {
    for dir in [
        data_dir.to_path_buf(),
        data_dir.join("workspaces"),
        data_dir.join("run"),
        data_dir.join("nix"),
        data_dir.join("images"),
        data_dir.join("log"),
    ] {
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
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
