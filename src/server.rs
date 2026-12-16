use crate::config::AppConfig;
use crate::downloader::DownloadRequest;
use crate::manager::DownloadManager;
use axum::extract::{Path, State};
use axum::http::{header, HeaderName, HeaderValue, Method, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::PathBuf;
use tokio::net::TcpListener;
use tokio::sync::watch;

#[derive(Clone)]
struct ServerState {
    manager: DownloadManager,
    shutdown_tx: watch::Sender<bool>,
}

#[derive(Debug, Deserialize)]
pub struct CreateTaskPayload {
    pub url: String,
    pub filename: Option<String>,
    pub save_dir: Option<String>,
    pub threads: Option<usize>,
    pub user_agent: Option<String>,
    pub referer: Option<String>,
    pub cookie: Option<String>,
    pub speed_limit_bps: Option<u64>,
}

#[derive(Debug, Serialize)]
struct HealthResponse {
    ok: bool,
    version: &'static str,
    engine: &'static str,
    default_threads: usize,
    download_dir: String,
}

#[derive(Debug, Serialize)]
struct ApiError {
    error: String,
}

pub async fn run_server(manager: DownloadManager, port: u16) -> Result<(), String> {
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let state = ServerState {
        manager,
        shutdown_tx,
    };

    let app = Router::new()
        .route("/", get(health_handler))
        .route("/api/health", get(health_handler))
        .route("/api/shutdown", post(shutdown_handler))
        .route("/api/tasks", get(list_tasks_handler).post(create_task_handler))
        .route("/api/tasks/clear", post(clear_inactive_handler))
        .route(
            "/api/tasks/:id",
            get(get_task_handler).delete(delete_task_handler),
        )
        .route("/api/tasks/:id/cancel", post(cancel_task_handler))
        .route("/api/tasks/:id/retry", post(retry_task_handler))
        .route("/api/tasks/:id/open-folder", post(open_folder_handler))
        .route(
            "/api/config",
            get(get_config_handler).post(update_config_handler),
        )
        .layer(middleware::from_fn(cors_middleware))
        .with_state(state);

    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|e| format!("无法绑定本地端口 127.0.0.1:{} ({})", port, e))?;

    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = shutdown_rx.wait_for(|&v| v).await;
        })
        .await
        .map_err(|e| format!("HTTP 服务异常退出: {}", e))
}

async fn cors_middleware(req: Request<axum::body::Body>, next: Next) -> Response {
    let origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    let allowed_origin = match origin.as_deref() {
        Some(o)
            if o.starts_with("chrome-extension://")
                || o.starts_with("extension://")
                || o.starts_with("moz-extension://")
                || o.starts_with("http://127.0.0.1")
                || o.starts_with("http://localhost") =>
        {
            Some(o.to_string())
        }
        _ => None,
    };

    if req.method() == Method::OPTIONS {
        let mut resp = StatusCode::NO_CONTENT.into_response();
        apply_cors_headers(resp.headers_mut(), allowed_origin.as_deref());
        return resp;
    }

    let mut resp = next.run(req).await;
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
        HeaderValue::from_static("Content-Type, Authorization"),
    );
    headers.insert(
        HeaderName::from_static("access-control-allow-private-network"),
        HeaderValue::from_static("true"),
    );
}

async fn health_handler(State(st): State<ServerState>) -> Json<HealthResponse> {
    let cfg = st.manager.get_config();
    Json(HealthResponse {
        ok: true,
        version: env!("CARGO_PKG_VERSION"),
        engine: "turbo-dl",
        default_threads: cfg.default_threads,
        download_dir: cfg.download_dir,
    })
}

async fn shutdown_handler(State(st): State<ServerState>) -> impl IntoResponse {
    // Cancel active tasks cleanly before exiting
    for t in st.manager.list_tasks() {
        st.manager.cancel_task(&t.id);
    }
    let tx = st.shutdown_tx.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        let _ = tx.send(true);
        // Do not hang on idle browser HTTP/1.1 Keep-Alive sockets once tasks are cancelled.
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        std::process::exit(0);
    });
    Json(serde_json::json!({ "ok": true, "shutting_down": true }))
}

async fn list_tasks_handler(State(st): State<ServerState>) -> impl IntoResponse {
    Json(st.manager.list_tasks())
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
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiError {
                error: "仅支持 http:// 或 https:// 下载链接".to_string(),
            }),
        )
            .into_response();
    }

    let cfg = st.manager.get_config();
    let save_dir = payload
        .save_dir
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(&cfg.download_dir));

    let req = DownloadRequest {
        url,
        filename: payload.filename.filter(|s| !s.trim().is_empty()),
        save_dir,
        max_threads: payload.threads.unwrap_or(cfg.default_threads).clamp(1, 64),
        user_agent: payload.user_agent,
        referer: payload.referer,
        cookie: payload.cookie,
        speed_limit_bps: payload.speed_limit_bps.unwrap_or(cfg.speed_limit_bps),
    };

    let snapshot = st.manager.add_task(req);
    (StatusCode::CREATED, Json(snapshot)).into_response()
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
        Some(snap) => (StatusCode::CREATED, Json(snap)).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn delete_task_handler(State(st): State<ServerState>, Path(id): Path<String>) -> Response {
    if st.manager.remove_task(&id) {
        StatusCode::NO_CONTENT.into_response()
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

async fn open_folder_handler(State(st): State<ServerState>, Path(id): Path<String>) -> Response {
    match st.manager.open_folder(&id) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(ApiError { error: e })).into_response(),
    }
}

async fn get_config_handler(State(st): State<ServerState>) -> Json<AppConfig> {
    Json(st.manager.get_config())
}

async fn update_config_handler(
    State(st): State<ServerState>,
    Json(cfg): Json<AppConfig>,
) -> Response {
    match st.manager.update_config(cfg) {
        Ok(saved) => Json(saved).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(ApiError { error: e })).into_response(),
    }
}
