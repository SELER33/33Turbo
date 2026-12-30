use crate::config::AppConfig;
use crate::downloader::{
    inspect_dash_mpd, inspect_hls_playlist, DownloadRequest, DEFAULT_HANDOVER_MAX_BYTES,
};
use crate::manager::DownloadManager;
use crate::security::{
    constant_time_eq, is_allowed_extension_origin, is_valid_loopback_host, remove_session_token,
    validate_download_dir_config, validate_task_save_dir,
};
use crate::speedtest::SpeedTestManager;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderName, HeaderValue, Method, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use tokio::net::TcpListener;
use tokio::sync::watch;

// Serialize the idle check against all task mutations, including concurrent MCP requests.
static UPDATE_GATE: tokio::sync::RwLock<bool> = tokio::sync::RwLock::const_new(false);
static SESSION_SHUTDOWN_TX: OnceLock<watch::Sender<bool>> = OnceLock::new();

#[derive(Clone)]
pub struct ServerState {
    manager: DownloadManager,
    speedtest: SpeedTestManager,
    shutdown_tx: watch::Sender<bool>,
    session_token: Arc<String>,
    listen_port: u16,
}

#[derive(Debug, Deserialize, Default)]
pub struct HandoverQuery {
    pub token: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
pub struct SpeedTestStartPayload {
    pub url: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CreateTaskPayload {
    pub url: String,
    pub original_url: Option<String>,
    pub audio_url: Option<String>,
    pub variant_id: Option<String>,
    pub manifest_kind: Option<crate::downloader::ManifestKind>,
    pub sha256: Option<String>,
    #[serde(default)]
    pub mirrors: Vec<String>,
    pub filename: Option<String>,
    pub save_dir: Option<String>,
    pub threads: Option<usize>,
    pub user_agent: Option<String>,
    pub referer: Option<String>,
    pub cookie: Option<String>,
    #[serde(default)]
    pub extra_headers: Option<HashMap<String, String>>,
    pub speed_limit_bps: Option<u64>,
    #[serde(default)]
    pub browser_handover: bool,
    pub handover_max_bytes: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct CreateBatchTasksPayload {
    pub urls: Vec<String>,
    pub save_dir: Option<String>,
    pub threads: Option<usize>,
    pub speed_limit_bps: Option<u64>,
    #[serde(default)]
    pub browser_handover: bool,
    pub handover_max_bytes: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct HlsInspectPayload {
    pub url: String,
    pub referer: Option<String>,
    pub cookie: Option<String>,
    pub user_agent: Option<String>,
    #[serde(default)]
    pub extra_headers: Option<HashMap<String, String>>,
}

#[derive(Debug, Deserialize)]
pub struct ReplaceUrlPayload {
    pub url: String,
    pub audio_url: Option<String>,
    pub original_url: Option<String>,
    pub referer: Option<String>,
    pub cookie: Option<String>,
    pub user_agent: Option<String>,
    #[serde(default)]
    pub extra_headers: Option<HashMap<String, String>>,
}

#[derive(Debug, Deserialize, Default)]
pub struct HandoverCompletePayload {
    pub browser_path: Option<String>,
}

#[derive(Debug, Serialize)]
struct HealthResponse {
    connection_budget: usize,
    ok: bool,
    version: &'static str,
    engine: &'static str,
    default_threads: usize,
    max_concurrent_tasks: usize,
    download_dir: String,
}

#[derive(Debug, Serialize)]
struct ApiError {
    error: String,
}

pub fn build_router(state: ServerState) -> Router {
    Router::new()
        .route("/", get(health_handler))
        .route("/api/health", get(health_handler))
        .route("/api/update/:version", post(update_handler))
        .route("/api/update-status", get(update_status))
        .route("/api/shutdown", post(idle_shutdown))
        .route("/api/speedtest", get(speedtest_status_handler))
        .route("/api/speedtest/start", post(speedtest_start_handler))
        .route("/api/speedtest/stop", post(speedtest_stop_handler))
        .route("/api/hls/inspect", post(hls_inspect_handler))
        .route("/api/dash/inspect", post(dash_inspect_handler))
        .route(
            "/api/tasks",
            get(list_tasks_handler).post(create_task_handler),
        )
        .route(
            "/api/tasks/pause-all",
            post(|State(st): State<ServerState>| async move {
                st.manager.pause_all();
                StatusCode::NO_CONTENT
            }),
        )
        .route(
            "/api/tasks/resume-all",
            post(|State(st): State<ServerState>| async move {
                Json(serde_json::json!({"skipped":st.manager.resume_all()}))
            }),
        )
        .route("/api/tasks/batch", post(create_tasks_batch_handler))
        .route("/api/tasks/clear", post(clear_inactive_handler))
        .route(
            "/api/tasks/:id",
            get(get_task_handler).delete(delete_task_handler),
        )
        .route("/api/tasks/:id/pause", post(pause_task_handler))
        .route("/api/tasks/:id/confirm-queue", post(confirm_queue_handler))
        .route("/api/tasks/:id/browser-retry", post(browser_retry_handler))
        .route("/api/tasks/:id/resume", post(resume_task_handler))
        .route("/api/tasks/:id/start-now", post(start_task_now_handler))
        .route("/api/tasks/:id/replace-url", post(replace_url_handler))
        .route("/api/tasks/:id/cancel", post(cancel_task_handler))
        .route("/api/tasks/:id/retry", post(retry_task_handler))
        .route(
            "/api/tasks/:id/priority",
            post(
                |State(st): State<ServerState>, Path(id): Path<String>| async move {
                    if st.manager.prioritize(&id) {
                        StatusCode::OK
                    } else {
                        StatusCode::CONFLICT
                    }
                },
            ),
        )
        .route("/api/tasks/:id/move", post(move_task))
        .route("/api/tasks/:id/hash", post(hash_task))
        .route("/api/tasks/:id/open-folder", post(open_folder_handler))
        .route("/api/tasks/:id/open-file", post(open_file_handler))
        .route("/api/tasks/:id/file", get(stream_staged_file_handler))
        .route(
            "/api/tasks/:id/handover-complete",
            post(handover_complete_handler),
        )
        .route(
            "/api/tasks/:id/handover-fallback",
            post(handover_fallback_handler),
        )
        .route(
            "/api/config",
            get(get_config_handler).post(update_config_handler),
        )
        .layer(middleware::from_fn_with_state(
            state.clone(),
            security_middleware,
        ))
        .with_state(state)
}

pub async fn run_server(
    manager: DownloadManager,
    port: u16,
    session_token: String,
) -> Result<(), String> {
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let _ = SESSION_SHUTDOWN_TX.set(shutdown_tx.clone());
    spawn_windows_shutdown_listener(manager.clone());
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port)))
        .await
        .map_err(|e| format!("Cannot bind 127.0.0.1:{port}: {e}"))?;
    crate::security::write_session_token(&session_token).map_err(|e| e.to_string())?;
    std::fs::write(
        crate::security::session_token_path().with_file_name("engine.port"),
        port.to_string(),
    )
    .map_err(|e| e.to_string())?;
    let state = ServerState {
        manager,
        speedtest: SpeedTestManager::new(),
        shutdown_tx,
        session_token: Arc::new(session_token),
        listen_port: port,
    };

    let app = build_router(state);

    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = shutdown_rx.wait_for(|&v| v).await;
        })
        .await
        .map_err(|e| format!("HTTP 服务异常退出: {}", e))
}

// Three-layer local API protection:
// 1. Exact `Host` check (`127.0.0.1:<port>` / `localhost:<port>`) -> blocks DNS Rebinding.
// 2. Exact `Origin` check (`chrome-extension://<FIXED_ID>`) -> blocks `localhost.evil.com` & all web origins.
// 3. Constant-time `Authorization: Bearer <session_token>` -> blocks CSRF and unauthenticated local calls.
tokio::task_local! {
    static MCP_OWNER: Option<String>;
}
fn owner() -> Option<String> {
    MCP_OWNER.try_with(Clone::clone).ok().flatten()
}

fn scoped_config(st: &ServerState) -> AppConfig {
    let mut cfg = st.manager.get_config();
    if owner().is_some() {
        cfg.restrict_network();
    }
    cfg
}

fn permitted_mcp_route(st: &ServerState, method: &Method, path: &str, owner: &str) -> bool {
    if *method == Method::GET {
        return matches!(path, "/api/tasks" | "/api/health" | "/api/speedtest");
    }
    if *method == Method::POST
        && matches!(
            path,
            "/api/tasks"
                | "/api/tasks/batch"
                | "/api/hls/inspect"
                | "/api/dash/inspect"
                | "/api/speedtest/start"
        )
    {
        return true;
    }
    let Some(rest) = path.strip_prefix("/api/tasks/") else {
        return false;
    };
    let (id, action) = rest.split_once('/').unwrap_or((rest, ""));
    let valid = (*method == Method::DELETE && action.is_empty())
        || (*method == Method::POST
            && matches!(
                action,
                "pause" | "resume" | "cancel" | "retry" | "start-now"
            ));
    valid && st.manager.owned_by(id, owner)
}

async fn security_middleware(
    State(st): State<ServerState>,
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    // 1. Validate Host header (blocks DNS rebinding)
    let host_hdr = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !is_valid_loopback_host(host_hdr, st.listen_port) {
        return (
            StatusCode::FORBIDDEN,
            Json(ApiError {
                error: "拒绝非法 Host 请求（防 DNS Rebinding）".to_string(),
            }),
        )
            .into_response();
    }

    // 2. Strictly validate Origin header if present (exact extension ID only — never starts_with!)
    let origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    let allowed_origin = match origin.as_deref() {
        Some(o) if is_allowed_extension_origin(o) => Some(o.to_string()),
        Some(_) => {
            return (
                StatusCode::FORBIDDEN,
                Json(ApiError {
                    error: "拒绝未授权来源访问本地下载引擎".to_string(),
                }),
            )
                .into_response();
        }
        None => None,
    };

    if req.method() == Method::OPTIONS {
        let mut resp = StatusCode::NO_CONTENT.into_response();
        apply_cors_headers(resp.headers_mut(), allowed_origin.as_deref());
        return resp;
    }

    // 3. Enforce per-session Bearer Token on every API route
    // (Single-use browser handover stream `/api/tasks/:id/file` validates its own one-time `?token=` inside the handler.)
    let path = req.uri().path();
    let is_handover_file_stream =
        req.method() == Method::GET && path.starts_with("/api/tasks/") && path.ends_with("/file");

    if !is_handover_file_stream {
        let auth_ok = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(|tok| constant_time_eq(tok.trim(), st.session_token.as_str()))
            .unwrap_or(false);

        if !auth_ok {
            let mut resp = (
                StatusCode::UNAUTHORIZED,
                Json(ApiError {
                    error: "缺少或无效的本地引擎访问令牌".to_string(),
                }),
            )
                .into_response();
            apply_cors_headers(resp.headers_mut(), allowed_origin.as_deref());
            return resp;
        }
    }

    let scope = if let Some(value) = req.headers().get("x-33turbo-mcp") {
        let Ok(id) = value.to_str() else {
            return StatusCode::FORBIDDEN.into_response();
        };
        if uuid::Uuid::parse_str(id).is_err() || !permitted_mcp_route(&st, req.method(), path, id) {
            return StatusCode::FORBIDDEN.into_response();
        }
        Some(id.to_owned())
    } else {
        None
    };
    let read = req.method() == Method::GET || matches!(path, "/api/update/idle" | "/api/shutdown");
    let mut resp = MCP_OWNER
        .scope(scope, async move {
            if read {
                return next.run(req).await;
            }
            let gate = UPDATE_GATE.read().await;
            if *gate {
                StatusCode::SERVICE_UNAVAILABLE.into_response()
            } else {
                next.run(req).await
            }
        })
        .await;
    resp.headers_mut()
        .insert("x-33turbo-isolation", HeaderValue::from_static("1"));
    apply_cors_headers(resp.headers_mut(), allowed_origin.as_deref());
    resp
}

fn apply_cors_headers(headers: &mut axum::http::HeaderMap, origin: Option<&str>) {
    if let Some(o) = origin {
        if let Ok(v) = HeaderValue::from_str(o) {
            headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, v);
        }
    }
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, DELETE, OPTIONS"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Content-Type, Authorization, X-33Turbo-Check-Files"),
    );
    headers.insert(
        HeaderName::from_static("access-control-allow-private-network"),
        HeaderValue::from_static("true"),
    );
}

async fn health_handler(State(st): State<ServerState>) -> Json<HealthResponse> {
    let cfg = scoped_config(&st);
    Json(HealthResponse {
        connection_budget: crate::downloader::budget::limit(),
        ok: true,
        version: env!("CARGO_PKG_VERSION"),
        engine: "turbo-dl",
        default_threads: cfg.default_threads,
        max_concurrent_tasks: cfg.max_concurrent_tasks,
        download_dir: cfg.download_dir,
    })
}

async fn update_status() -> String {
    let path = crate::security::session_token_path().with_file_name("update-status.txt");
    std::fs::read_to_string(path).unwrap_or_default()
}

fn busy(st: &ServerState) -> bool {
    use crate::downloader::TaskStatus::*;
    st.speedtest.status().running
        || st
            .manager
            .list_tasks()
            .iter()
            .any(|t| matches!(t.status, Running | Queued | Handover))
}

async fn update_handler(State(st): State<ServerState>, Path(target): Path<String>) -> Response {
    if target == "idle" {
        return idle_shutdown(State(st)).await;
    }
    if busy(&st) {
        return StatusCode::CONFLICT.into_response();
    }
    match crate::update::start(&target, st.listen_port) {
        Ok(()) => StatusCode::ACCEPTED.into_response(),
        Err(error) => (StatusCode::BAD_REQUEST, Json(ApiError { error })).into_response(),
    }
}

async fn idle_shutdown(State(st): State<ServerState>) -> Response {
    let mut gate = UPDATE_GATE.write().await;
    if *gate || busy(&st) {
        return StatusCode::CONFLICT.into_response();
    }
    *gate = true;
    shutdown_handler(State(st)).await.into_response()
}

async fn shutdown_handler(State(st): State<ServerState>) -> impl IntoResponse {
    // Gracefully pause running tasks so their checkpoints & .turbodl files persist across restarts!
    st.manager.pause_all_for_shutdown();
    remove_session_token();
    let tx = st.shutdown_tx.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(320)).await;
        let _ = tx.send(true);
        // Do not hang on idle browser HTTP/1.1 Keep-Alive sockets once checkpoints are flushed.
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        std::process::exit(0);
    });
    Json(serde_json::json!({ "ok": true, "shutting_down": true }))
}

async fn list_tasks_handler(
    State(st): State<ServerState>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    let mut tasks = st.manager.list_tasks();
    if let Some(id) = owner() {
        tasks.retain(|t| st.manager.owned_by(&t.id, &id));
    }
    // File checks can block on sleeping disks. Run them outside engine locks.
    // Only the extension popup requests a disk refresh.
    if owner().is_none() && headers.contains_key("x-33turbo-check-files") {
        let paths: Vec<_> = tasks
            .iter()
            .enumerate()
            .filter(|(_, t)| {
                t.status == crate::downloader::TaskStatus::Finished && !t.save_path.is_empty()
            })
            .map(|(i, t)| (i, t.save_path.clone()))
            .collect();
        if !paths.is_empty() {
            if let Ok(result) = tokio::task::spawn_blocking(move || {
                paths
                    .into_iter()
                    .map(|(i, p)| (i, std::path::Path::new(&p).is_file()))
                    .collect::<Vec<_>>()
            })
            .await
            {
                for (i, exists) in result {
                    tasks[i].file_exists = Some(exists)
                }
            }
        }
    }
    Json(tasks)
}

async fn clear_inactive_handler(State(st): State<ServerState>) -> impl IntoResponse {
    let removed = st.manager.clear_inactive();
    Json(serde_json::json!({ "ok": true, "removed": removed }))
}

async fn get_task_handler(State(st): State<ServerState>, Path(id): Path<String>) -> Response {
    match st.manager.get_task(&id) {
        Some(t) => Json(t).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(ApiError {
                error: "任务不存在".to_string(),
            }),
        )
            .into_response(),
    }
}

async fn create_task_handler(
    State(st): State<ServerState>,
    Json(payload): Json<CreateTaskPayload>,
) -> Response {
    let url = payload.url.trim().to_string();
    if owner().is_some()
        && (!crate::security::public_url(&url)
            || payload
                .audio_url
                .iter()
                .chain(payload.original_url.iter())
                .chain(payload.mirrors.iter())
                .any(|u| !crate::security::public_url(u)))
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiError {
                error: "仅支持 http:// 或 https:// 下载链接".to_string(),
            }),
        )
            .into_response();
    }

    let cfg = scoped_config(&st);
    let configured_dir = PathBuf::from(&cfg.download_dir);
    let save_dir = match payload.save_dir.filter(|s| !s.trim().is_empty()) {
        Some(custom) => match validate_task_save_dir(&PathBuf::from(custom), &configured_dir) {
            Ok(p) => p,
            Err(err) => {
                return (StatusCode::BAD_REQUEST, Json(ApiError { error: err })).into_response();
            }
        },
        None => configured_dir,
    };

    if payload.sha256.is_some() || !payload.mirrors.is_empty() {
        let valid = payload
            .sha256
            .as_ref()
            .is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()));
        if !valid
            || payload.mirrors.len() > 8
            || payload.cookie.is_some()
            || payload.referer.is_some()
            || payload.extra_headers.is_some()
            || payload.manifest_kind.is_some()
            || payload.audio_url.is_some()
            || payload.original_url.is_some()
            || std::iter::once(&url).chain(&payload.mirrors).any(|s| {
                crate::downloader::is_hls_url(s)
                    || crate::downloader::is_dash_url(s)
                    || !url::Url::parse(s).is_ok_and(|u| {
                        matches!(u.scheme(), "http" | "https")
                            && u.username().is_empty()
                            && u.password().is_none()
                    })
            })
        {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiError {
                    error: "仅支持普通文件，请输入正确的 SHA-256 和最多 8 个备用地址".into(),
                }),
            )
                .into_response();
        }
    }
    let req = DownloadRequest {
        url,
        original_url: payload.original_url.filter(|s| !s.trim().is_empty()),
        audio_url: payload.audio_url.filter(|s| !s.trim().is_empty()),
        mcp_owner: owner(),
        manifest_kind: payload.manifest_kind,
        variant_id: payload.variant_id.filter(|s| !s.trim().is_empty()),
        sha256: payload.sha256,
        mirrors: payload.mirrors,
        filename: payload.filename.filter(|s| !s.trim().is_empty()),
        save_dir,
        max_threads: payload.threads.unwrap_or(cfg.default_threads).clamp(1, 64),
        user_agent: payload.user_agent,
        referer: payload.referer,
        cookie: payload.cookie,
        extra_headers: payload.extra_headers.unwrap_or_default(),
        speed_limit_bps: payload.speed_limit_bps.unwrap_or(cfg.speed_limit_bps),
        browser_handover: payload.browser_handover,
        handover_max_bytes: payload
            .handover_max_bytes
            .unwrap_or(DEFAULT_HANDOVER_MAX_BYTES),
    };

    let (snapshot, created) = st.manager.add_task(req);
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    (status, Json(snapshot)).into_response()
}

const MAX_BATCH_URLS: usize = 200;

async fn create_tasks_batch_handler(
    State(st): State<ServerState>,
    Json(payload): Json<CreateBatchTasksPayload>,
) -> Response {
    if payload.urls.len() > MAX_BATCH_URLS {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiError {
                error: format!(
                    "单次批量导入最多支持 {} 条链接（当前传入 {} 条），请分批提交",
                    MAX_BATCH_URLS,
                    payload.urls.len()
                ),
            }),
        )
            .into_response();
    }
    let cfg = scoped_config(&st);
    let configured_dir = PathBuf::from(&cfg.download_dir);
    let save_dir = match payload.save_dir.filter(|s| !s.trim().is_empty()) {
        Some(custom) => match validate_task_save_dir(&PathBuf::from(custom), &configured_dir) {
            Ok(p) => p,
            Err(err) => {
                return (StatusCode::BAD_REQUEST, Json(ApiError { error: err })).into_response();
            }
        },
        None => configured_dir,
    };
    let threads = payload.threads.unwrap_or(cfg.default_threads).clamp(1, 64);
    let speed_limit = payload.speed_limit_bps.unwrap_or(cfg.speed_limit_bps);
    let handover_max = payload
        .handover_max_bytes
        .unwrap_or(DEFAULT_HANDOVER_MAX_BYTES);

    let mut seen = std::collections::HashSet::new();
    let mut reqs = Vec::new();
    if owner().is_some()
        && payload
            .urls
            .iter()
            .any(|u| !crate::security::public_url(u.trim()))
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    for raw in payload.urls {
        let u = raw.trim().to_string();
        if (u.starts_with("http://") || u.starts_with("https://")) && seen.insert(u.clone()) {
            reqs.push(DownloadRequest {
                url: u,
                original_url: None,
                audio_url: None,
                mcp_owner: owner(),
                manifest_kind: None,
                variant_id: None,
                sha256: None,
                mirrors: Vec::new(),
                filename: None,
                save_dir: save_dir.clone(),
                max_threads: threads,
                user_agent: None,
                referer: None,
                cookie: None,
                extra_headers: HashMap::new(),
                speed_limit_bps: speed_limit,
                browser_handover: payload.browser_handover,
                handover_max_bytes: handover_max,
            });
        }
    }

    if reqs.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiError {
                error: "未检测到有效的 http:// 或 https:// 链接".to_string(),
            }),
        )
            .into_response();
    }

    let created = st.manager.add_tasks_batch(reqs);
    (
        StatusCode::CREATED,
        Json(serde_json::json!({
            "ok": true,
            "count": created.len(),
            "tasks": created
        })),
    )
        .into_response()
}

async fn start_task_now_handler(State(st): State<ServerState>, Path(id): Path<String>) -> Response {
    match st.manager.start_task_now(&id) {
        Ok(snap) => Json(snap).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(ApiError { error: e })).into_response(),
    }
}

async fn confirm_queue_handler(State(st): State<ServerState>, Path(id): Path<String>) -> Response {
    Json(serde_json::json!({"saved": st.manager.confirm_queue(&id)})).into_response()
}

async fn browser_retry_handler(State(st): State<ServerState>, Path(id): Path<String>) -> Response {
    match st.manager.browser_retry_url(&id) {
        Some(url) => Json(serde_json::json!({"url": url})).into_response(),
        None => StatusCode::CONFLICT.into_response(),
    }
}

async fn pause_task_handler(State(st): State<ServerState>, Path(id): Path<String>) -> Response {
    match st.manager.pause_task(&id) {
        Ok(snap) => Json(snap).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(ApiError { error: e })).into_response(),
    }
}

async fn resume_task_handler(State(st): State<ServerState>, Path(id): Path<String>) -> Response {
    match st.manager.resume_task(&id) {
        Ok(snap) => Json(snap).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(ApiError { error: e })).into_response(),
    }
}

async fn replace_url_handler(
    State(st): State<ServerState>,
    Path(id): Path<String>,
    Json(payload): Json<ReplaceUrlPayload>,
) -> Response {
    match st
        .manager
        .replace_url_and_resume(
            &id,
            payload.url,
            payload.audio_url,
            payload.original_url,
            payload.referer,
            payload.cookie,
            payload.user_agent,
            payload.extra_headers,
        )
        .await
    {
        Ok(snap) => Json(snap).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(ApiError { error: e })).into_response(),
    }
}

async fn cancel_task_handler(State(st): State<ServerState>, Path(id): Path<String>) -> Response {
    if st.manager.cancel_task(&id) {
        StatusCode::NO_CONTENT.into_response()
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

async fn retry_task_handler(State(st): State<ServerState>, Path(id): Path<String>) -> Response {
    match st.manager.retry_task(&id) {
        Ok(snap) => (StatusCode::CREATED, Json(snap)).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(ApiError { error: e })).into_response(),
    }
}

async fn delete_task_handler(State(st): State<ServerState>, Path(id): Path<String>) -> Response {
    if st.manager.remove_task(&id) {
        StatusCode::NO_CONTENT.into_response()
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

#[derive(Deserialize)]
struct QueueMove {
    target: String,
    after: bool,
}

async fn move_task(
    State(st): State<ServerState>,
    Path(id): Path<String>,
    Json(m): Json<QueueMove>,
) -> StatusCode {
    if st.manager.move_queued(&id, Some((&m.target, m.after))) {
        StatusCode::OK
    } else {
        StatusCode::CONFLICT
    }
}

async fn hash_task(State(st): State<ServerState>, Path(id): Path<String>) -> Response {
    let Some(t) = st.manager.get_task(&id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if t.status != crate::downloader::TaskStatus::Finished {
        return StatusCode::CONFLICT.into_response();
    }
    match tokio::task::spawn_blocking(move || {
        crate::downloader::media::file_hash(std::path::Path::new(&t.save_path))
    })
    .await
    {
        Ok(Ok(h)) => Json(serde_json::json!({"sha256":h})).into_response(),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn open_folder_handler(State(st): State<ServerState>, Path(id): Path<String>) -> Response {
    match st.manager.open_folder(&id) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(ApiError { error: e })).into_response(),
    }
}

async fn open_file_handler(State(st): State<ServerState>, Path(id): Path<String>) -> Response {
    match st.manager.open_file(&id) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(ApiError { error: e })).into_response(),
    }
}

async fn stream_staged_file_handler(
    State(st): State<ServerState>,
    Path(id): Path<String>,
    Query(query): Query<HandoverQuery>,
) -> Response {
    let (path, filename) = match st
        .manager
        .begin_handover_stream(&id, query.token.as_deref())
    {
        Ok(v) => v,
        Err((status, e)) => {
            return (status, Json(ApiError { error: e })).into_response();
        }
    };
    let file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiError {
                    error: format!("打开暂存文件失败: {}", e),
                }),
            )
                .into_response();
        }
    };
    let len = file.metadata().await.map(|m| m.len()).unwrap_or(0);

    // High-throughput 256 KiB loopback stream to browser native download manager
    let stream = futures_util::stream::unfold(file, |mut f| async move {
        use tokio::io::AsyncReadExt;
        let mut buf = vec![0u8; 256 * 1024];
        match f.read(&mut buf).await {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((Ok::<_, std::io::Error>(axum::body::Bytes::from(buf)), f))
            }
            Err(e) => Some((Err(e), f)),
        }
    });

    let encoded_name = percent_encode_rfc5987(&filename);
    let ascii_fallback: String = filename
        .chars()
        .map(|c| {
            if c.is_ascii() && c != '"' && c != '\\' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let disp = format!(
        "attachment; filename=\"{}\"; filename*=UTF-8''{}",
        ascii_fallback, encoded_name
    );

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, len.to_string())
        .header(header::CONTENT_DISPOSITION, disp)
        .body(axum::body::Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn handover_complete_handler(
    State(st): State<ServerState>,
    Path(id): Path<String>,
    payload: Option<Json<HandoverCompletePayload>>,
) -> Response {
    let browser_path = payload.and_then(|p| p.0.browser_path);
    match st.manager.complete_handover(&id, browser_path) {
        Ok(snap) => Json(snap).into_response(),
        Err(e) => (StatusCode::NOT_FOUND, Json(ApiError { error: e })).into_response(),
    }
}

async fn handover_fallback_handler(
    State(st): State<ServerState>,
    Path(id): Path<String>,
) -> Response {
    match st.manager.fallback_handover(&id) {
        Ok(snap) => Json(snap).into_response(),
        Err(e) => (StatusCode::NOT_FOUND, Json(ApiError { error: e })).into_response(),
    }
}

fn percent_encode_rfc5987(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for b in input.as_bytes() {
        let keep = b.is_ascii_alphanumeric() || matches!(*b, b'-' | b'_' | b'.' | b'~');
        if keep {
            out.push(*b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

async fn get_config_handler(State(st): State<ServerState>) -> Json<AppConfig> {
    Json(st.manager.get_config())
}

async fn speedtest_status_handler(State(st): State<ServerState>) -> impl IntoResponse {
    Json(st.speedtest.status())
}

async fn speedtest_start_handler(
    State(st): State<ServerState>,
    payload: Option<Json<SpeedTestStartPayload>>,
) -> impl IntoResponse {
    let cfg = scoped_config(&st);
    let custom_url = payload.and_then(|p| p.0.url);
    Json(st.speedtest.start(cfg, custom_url))
}

async fn speedtest_stop_handler(State(st): State<ServerState>) -> impl IntoResponse {
    Json(st.speedtest.stop())
}

async fn hls_inspect_handler(
    State(st): State<ServerState>,
    Json(payload): Json<HlsInspectPayload>,
) -> Response {
    let url = payload.url.trim();
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiError {
                error: "仅支持 http:// 或 https:// M3U8 链接".to_string(),
            }),
        )
            .into_response();
    }
    let cfg = scoped_config(&st);
    let extra = payload.extra_headers.unwrap_or_default();
    match inspect_hls_playlist(
        &cfg,
        url,
        payload.user_agent.as_deref(),
        payload.referer.as_deref(),
        payload.cookie.as_deref(),
        &extra,
    )
    .await
    {
        Ok(res) => Json(res).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(ApiError { error: e })).into_response(),
    }
}

async fn dash_inspect_handler(
    State(st): State<ServerState>,
    Json(payload): Json<HlsInspectPayload>,
) -> Response {
    let url = payload.url.trim();
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiError {
                error: "仅支持 http:// 或 https:// MPD 链接".to_string(),
            }),
        )
            .into_response();
    }
    let cfg = scoped_config(&st);
    let extra = payload.extra_headers.unwrap_or_default();
    match inspect_dash_mpd(
        &cfg,
        url,
        payload.user_agent.as_deref(),
        payload.referer.as_deref(),
        payload.cookie.as_deref(),
        &extra,
    )
    .await
    {
        Ok(res) => Json(res).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(ApiError { error: e })).into_response(),
    }
}

async fn update_config_handler(
    State(st): State<ServerState>,
    Json(cfg): Json<AppConfig>,
) -> Response {
    if let Err(e) = validate_download_dir_config(&PathBuf::from(&cfg.download_dir)) {
        return (StatusCode::BAD_REQUEST, Json(ApiError { error: e })).into_response();
    }
    match st.manager.update_config(cfg) {
        Ok(saved) => Json(saved).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(ApiError { error: e })).into_response(),
    }
}

/// Listen for Windows WM_QUERYENDSESSION / WM_ENDSESSION on a hidden top-level window
/// so rebooting/logging off while the engine is running shuts down cleanly without blocking or corrupting state.
#[cfg(windows)]
fn spawn_windows_shutdown_listener(manager: DownloadManager) {
    static MANAGER_REF: OnceLock<DownloadManager> = OnceLock::new();
    let _ = MANAGER_REF.set(manager);

    std::thread::spawn(|| {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        use std::ptr::{null, null_mut};

        #[repr(C)]
        struct WndClassExW {
            cb_size: u32,
            style: u32,
            lpfn_wnd_proc: unsafe extern "system" fn(isize, u32, usize, isize) -> isize,
            cb_cls_extra: i32,
            cb_wnd_extra: i32,
            h_instance: isize,
            h_icon: isize,
            h_cursor: isize,
            hbr_background: isize,
            lpsz_menu_name: *const u16,
            lpsz_class_name: *const u16,
            h_icon_sm: isize,
        }

        #[repr(C)]
        struct Msg {
            hwnd: isize,
            message: u32,
            w_param: usize,
            l_param: isize,
            time: u32,
            pt_x: i32,
            pt_y: i32,
        }

        extern "system" {
            fn GetModuleHandleW(lp_module_name: *const u16) -> isize;
            fn RegisterClassExW(lpwcx: *const WndClassExW) -> u16;
            fn CreateWindowExW(
                dw_ex_style: u32,
                lp_class_name: *const u16,
                lp_window_name: *const u16,
                dw_style: u32,
                x: i32,
                y: i32,
                n_width: i32,
                n_height: i32,
                h_wnd_parent: isize,
                h_menu: isize,
                h_instance: isize,
                lp_param: *mut core::ffi::c_void,
            ) -> isize;
            fn GetMessageW(
                lp_msg: *mut Msg,
                h_wnd: isize,
                w_msg_filter_min: u32,
                w_msg_filter_max: u32,
            ) -> i32;
            fn DispatchMessageW(lp_msg: *const Msg) -> isize;
            fn DefWindowProcW(h_wnd: isize, msg: u32, w_param: usize, l_param: isize) -> isize;
        }

        unsafe extern "system" fn wnd_proc(
            hwnd: isize,
            msg: u32,
            w_param: usize,
            l_param: isize,
        ) -> isize {
            const WM_QUERYENDSESSION: u32 = 0x0011;
            const WM_ENDSESSION: u32 = 0x0016;
            match msg {
                WM_QUERYENDSESSION => 1,
                WM_ENDSESSION => {
                    if w_param != 0 {
                        if let Some(mgr) = MANAGER_REF.get() {
                            mgr.pause_all_for_shutdown();
                        }
                        if let Some(tx) = SESSION_SHUTDOWN_TX.get() {
                            let _ = tx.send(true);
                        }
                        std::thread::sleep(std::time::Duration::from_millis(320));
                        std::process::exit(0);
                    }
                    0
                }
                _ => DefWindowProcW(hwnd, msg, w_param, l_param),
            }
        }

        let class_name: Vec<u16> = OsStr::new("TurboDLHiddenShutdownClass")
            .encode_wide()
            .chain(Some(0))
            .collect();
        let win_name: Vec<u16> = OsStr::new("TurboDLShutdownWatcher")
            .encode_wide()
            .chain(Some(0))
            .collect();

        unsafe {
            let h_inst = GetModuleHandleW(null());
            let wc = WndClassExW {
                cb_size: std::mem::size_of::<WndClassExW>() as u32,
                style: 0,
                lpfn_wnd_proc: wnd_proc,
                cb_cls_extra: 0,
                cb_wnd_extra: 0,
                h_instance: h_inst,
                h_icon: 0,
                h_cursor: 0,
                hbr_background: 0,
                lpsz_menu_name: null(),
                lpsz_class_name: class_name.as_ptr(),
                h_icon_sm: 0,
            };
            let _ = RegisterClassExW(&wc);
            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                win_name.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                h_inst,
                null_mut(),
            );
            if hwnd == 0 {
                return;
            }
            let mut msg: Msg = std::mem::zeroed();
            while GetMessageW(&mut msg, 0, 0, 0) > 0 {
                DispatchMessageW(&msg);
            }
        }
    });
}

#[cfg(not(windows))]
fn spawn_windows_shutdown_listener(_manager: DownloadManager) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_host::{DEFAULT_EXTENSION_ID, EDGE_STORE_EXTENSION_ID};
    use crate::security::is_dangerous_executable_path;
    use std::fs;

    async fn spawn_test_server(
        download_dir: PathBuf,
        token: &str,
    ) -> (SocketAddr, DownloadManager, tokio::task::JoinHandle<()>) {
        let mut cfg = AppConfig::default();
        cfg.download_dir = download_dir.to_string_lossy().to_string();
        cfg.proxy_mode = "none".to_string();
        let mgr = DownloadManager::new_isolated(cfg);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown_tx, _) = watch::channel(false);
        let state = ServerState {
            manager: mgr.clone(),
            speedtest: SpeedTestManager::new(),
            shutdown_tx,
            session_token: Arc::new(token.to_string()),
            listen_port: addr.port(),
        };
        let app = build_router(state);
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (addr, mgr, handle)
    }

    #[tokio::test]
    async fn test_security_bearer_token_and_csrf_blocked() {
        let tmp = std::env::temp_dir().join(format!("turbo_dl_sec1_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&tmp).unwrap();
        let token = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let (addr, _mgr, srv) = spawn_test_server(tmp.clone(), token).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        // 1. Missing token -> 401
        let r1 = client
            .get(format!("http://{}/api/health", addr))
            .send()
            .await
            .unwrap();
        assert_eq!(r1.status(), StatusCode::UNAUTHORIZED);

        // 2. Wrong token -> 401
        let r2 = client
            .post(format!("http://{}/api/tasks/clear", addr))
            .header(header::AUTHORIZATION, "Bearer wrongtoken")
            .send()
            .await
            .unwrap();
        assert_eq!(r2.status(), StatusCode::UNAUTHORIZED);

        // 3. CSRF POST /api/shutdown without token -> 401
        let r3 = client
            .post(format!("http://{}/api/shutdown", addr))
            .send()
            .await
            .unwrap();
        assert_eq!(r3.status(), StatusCode::UNAUTHORIZED);

        // 4. Valid Bearer token -> 200
        let r4 = client
            .get(format!("http://{}/api/health", addr))
            .header(header::AUTHORIZATION, format!("Bearer {}", token))
            .send()
            .await
            .unwrap();
        assert_eq!(r4.status(), StatusCode::OK);

        srv.abort();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn test_security_strict_origin_and_dns_rebinding_host() {
        let tmp = std::env::temp_dir().join(format!("turbo_dl_sec2_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&tmp).unwrap();
        let token = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
        let (addr, _mgr, srv) = spawn_test_server(tmp.clone(), token).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        // 1. Evil prefix Origin `http://localhost.evil.com` MUST be 403 Forbidden (even with token!)
        let r_evil = client
            .get(format!("http://{}/api/health", addr))
            .header(header::ORIGIN, "http://localhost.evil.com")
            .header(header::AUTHORIZATION, format!("Bearer {}", token))
            .send()
            .await
            .unwrap();
        assert_eq!(r_evil.status(), StatusCode::FORBIDDEN);

        // 2. Plain `http://localhost:8080` webpage Origin MUST be 403 Forbidden
        let r_web = client
            .get(format!("http://{}/api/health", addr))
            .header(header::ORIGIN, "http://localhost:8080")
            .header(header::AUTHORIZATION, format!("Bearer {}", token))
            .send()
            .await
            .unwrap();
        assert_eq!(r_web.status(), StatusCode::FORBIDDEN);

        // 3. Other Chrome extension ID MUST be 403 Forbidden
        let r_other_ext = client
            .get(format!("http://{}/api/health", addr))
            .header(
                header::ORIGIN,
                "chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            )
            .header(header::AUTHORIZATION, format!("Bearer {}", token))
            .send()
            .await
            .unwrap();
        assert_eq!(r_other_ext.status(), StatusCode::FORBIDDEN);

        // 4. DNS Rebinding spoofed Host header MUST be 403 Forbidden
        let r_rebind = client
            .get(format!("http://{}/api/health", addr))
            .header(
                header::HOST,
                format!("attacker.rebind.example:{}", addr.port()),
            )
            .header(header::AUTHORIZATION, format!("Bearer {}", token))
            .send()
            .await
            .unwrap();
        assert_eq!(r_rebind.status(), StatusCode::FORBIDDEN);

        // 5. Exact TurboDL extension Origins (local dev + official Edge Add-ons Store) + valid token -> 200 OK
        for trusted_id in [DEFAULT_EXTENSION_ID, EDGE_STORE_EXTENSION_ID] {
            let exact_origin = format!("chrome-extension://{}", trusted_id);
            let r_ok = client
                .get(format!("http://{}/api/health", addr))
                .header(header::ORIGIN, &exact_origin)
                .header(header::AUTHORIZATION, format!("Bearer {}", token))
                .send()
                .await
                .unwrap();
            assert_eq!(r_ok.status(), StatusCode::OK);
            assert_eq!(
                r_ok.headers()
                    .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                    .and_then(|v| v.to_str().ok()),
                Some(exact_origin.as_str())
            );
        }

        srv.abort();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn test_security_blocks_arbitrary_save_dir_and_startup_config() {
        let tmp = std::env::temp_dir().join(format!("turbo_dl_sec3_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&tmp).unwrap();
        let token = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
        let (addr, _mgr, srv) = spawn_test_server(tmp.clone(), token).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        // 1. Path traversal `..` in task save_dir -> 400
        let r1 = client
            .post(format!("http://{}/api/tasks", addr))
            .header(header::AUTHORIZATION, format!("Bearer {}", token))
            .header(header::CONTENT_TYPE, "application/json")
            .body(
                serde_json::json!({
                    "url": "https://example.com/a.bin",
                    "save_dir": format!("{}\\..\\evil", tmp.display())
                })
                .to_string(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(r1.status(), StatusCode::BAD_REQUEST);

        // 2. Arbitrary directory outside configured download_dir -> 400
        let r2 = client
            .post(format!("http://{}/api/tasks", addr))
            .header(header::AUTHORIZATION, format!("Bearer {}", token))
            .header(header::CONTENT_TYPE, "application/json")
            .body(
                serde_json::json!({
                    "url": "https://example.com/a.bin",
                    "save_dir": "C:\\Users\\Public\\Startup"
                })
                .to_string(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(r2.status(), StatusCode::BAD_REQUEST);

        // 3. Updating global config download_dir to Windows Startup / System32 -> 400
        let mut bad_cfg = AppConfig::default();
        bad_cfg.download_dir = "C:\\Windows\\System32".to_string();
        let r3 = client
            .post(format!("http://{}/api/config", addr))
            .header(header::AUTHORIZATION, format!("Bearer {}", token))
            .header(header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_string(&bad_cfg).unwrap())
            .send()
            .await
            .unwrap();
        assert_eq!(r3.status(), StatusCode::BAD_REQUEST);

        let mut startup_cfg = AppConfig::default();
        startup_cfg.download_dir =
            "C:\\Users\\test\\AppData\\Roaming\\Microsoft\\Windows\\Start Menu\\Programs\\Startup"
                .to_string();
        let r4 = client
            .post(format!("http://{}/api/config", addr))
            .header(header::AUTHORIZATION, format!("Bearer {}", token))
            .header(header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_string(&startup_cfg).unwrap())
            .send()
            .await
            .unwrap();
        assert_eq!(r4.status(), StatusCode::BAD_REQUEST);

        srv.abort();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn test_security_handover_stream_requires_single_use_token() {
        let tmp = std::env::temp_dir().join(format!("turbo_dl_sec4_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&tmp).unwrap();
        let staged = tmp.join("staged.bin");
        fs::write(&staged, b"hello-secure-handover").unwrap();

        let token = "1111222233334444555566667777888899990000aaaabbbbccccddddeeeeffff";
        let (addr, mgr, srv) = spawn_test_server(tmp.clone(), token).await;
        let ho_token = mgr.insert_mock_handover_for_test("ho-1", staged, "hello.bin");
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        // An active browser delivery must block both staging and the final idle check.
        for target in ["1.4.0", "idle"] {
            let result = client
                .post(format!("http://{addr}/api/update/{target}"))
                .bearer_auth(token)
                .send()
                .await
                .unwrap();
            assert_eq!(result.status(), StatusCode::CONFLICT);
        }
        // 1. Missing handover token -> 401
        let r_missing = client
            .get(format!("http://{}/api/tasks/ho-1/file", addr))
            .send()
            .await
            .unwrap();
        assert_eq!(r_missing.status(), StatusCode::UNAUTHORIZED);

        // 2. Wrong handover token -> 401
        let r_wrong = client
            .get(format!("http://{}/api/tasks/ho-1/file?token=bad", addr))
            .send()
            .await
            .unwrap();
        assert_eq!(r_wrong.status(), StatusCode::UNAUTHORIZED);

        // 3. Valid single-use handover token -> 200 with exact bytes
        let r_ok = client
            .get(format!(
                "http://{}/api/tasks/ho-1/file?token={}",
                addr, ho_token
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(r_ok.status(), StatusCode::OK);
        assert_eq!(
            r_ok.bytes().await.unwrap().as_ref(),
            b"hello-secure-handover"
        );

        // 4. Replaying the same single-use token -> 401
        let r_replay = client
            .get(format!(
                "http://{}/api/tasks/ho-1/file?token={}",
                addr, ho_token
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(r_replay.status(), StatusCode::UNAUTHORIZED);

        srv.abort();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_dangerous_executable_detection() {
        assert!(is_dangerous_executable_path(std::path::Path::new(
            "C:\\Downloads\\payload.exe"
        )));
        assert!(is_dangerous_executable_path(std::path::Path::new(
            "C:\\Downloads\\script.BAT"
        )));
        assert!(is_dangerous_executable_path(std::path::Path::new(
            "C:\\Downloads\\run.ps1"
        )));
        assert!(is_dangerous_executable_path(std::path::Path::new(
            "C:\\Downloads\\evil.lnk"
        )));
        assert!(!is_dangerous_executable_path(std::path::Path::new(
            "C:\\Downloads\\archive.zip"
        )));
        assert!(!is_dangerous_executable_path(std::path::Path::new(
            "C:\\Downloads\\report.pdf"
        )));
        assert!(!is_dangerous_executable_path(std::path::Path::new(
            "C:\\Downloads\\movie.mp4"
        )));
    }

    #[tokio::test]
    async fn test_security_batch_endpoint_enforces_max_200_urls() {
        let tmp = std::env::temp_dir().join(format!("turbo_dl_sec5_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&tmp).unwrap();
        let token = "aaaa1111bbbb2222cccc3333dddd4444eeee5555ffff66667777888899990000";
        let (addr, _mgr, srv) = spawn_test_server(tmp.clone(), token).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let urls: Vec<String> = (0..201)
            .map(|i| format!("https://example.com/file_{}.bin", i))
            .collect();
        let resp = client
            .post(format!("http://{}/api/tasks/batch", addr))
            .header(header::AUTHORIZATION, format!("Bearer {}", token))
            .header(header::CONTENT_TYPE, "application/json")
            .body(serde_json::json!({ "urls": urls }).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        srv.abort();
        let _ = fs::remove_dir_all(&tmp);
    }
}
