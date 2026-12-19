use crate::config::AppConfig;
use crate::downloader::{DownloadRequest, DEFAULT_HANDOVER_MAX_BYTES};
use crate::manager::DownloadManager;
use crate::speedtest::SpeedTestManager;
use axum::extract::{Path, State};
use axum::http::{header, HeaderName, HeaderValue, Method, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::OnceLock;
use tokio::net::TcpListener;
use tokio::sync::watch;

static SESSION_SHUTDOWN_TX: OnceLock<watch::Sender<bool>> = OnceLock::new();

#[derive(Clone)]
struct ServerState {
    manager: DownloadManager,
    speedtest: SpeedTestManager,
    shutdown_tx: watch::Sender<bool>,
}

#[derive(Debug, Deserialize, Default)]
pub struct SpeedTestStartPayload {
    pub url: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CreateTaskPayload {
    pub url: String,
    pub original_url: Option<String>,
    pub filename: Option<String>,
    pub save_dir: Option<String>,
    pub threads: Option<usize>,
    pub user_agent: Option<String>,
    pub referer: Option<String>,
    pub cookie: Option<String>,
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
pub struct ReplaceUrlPayload {
    pub url: String,
    pub original_url: Option<String>,
    pub referer: Option<String>,
    pub cookie: Option<String>,
    pub user_agent: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
pub struct HandoverCompletePayload {
    pub browser_path: Option<String>,
}

#[derive(Debug, Serialize)]
struct HealthResponse {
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

pub async fn run_server(manager: DownloadManager, port: u16) -> Result<(), String> {
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let _ = SESSION_SHUTDOWN_TX.set(shutdown_tx.clone());
    spawn_windows_shutdown_listener(manager.clone());
    let state = ServerState {
        manager,
        speedtest: SpeedTestManager::new(),
        shutdown_tx,
    };

    let app = Router::new()
        .route("/", get(health_handler))
        .route("/api/health", get(health_handler))
        .route("/api/shutdown", post(shutdown_handler))
        .route("/api/speedtest", get(speedtest_status_handler))
        .route("/api/speedtest/start", post(speedtest_start_handler))
        .route("/api/speedtest/stop", post(speedtest_stop_handler))
        .route("/api/tasks", get(list_tasks_handler).post(create_task_handler))
        .route("/api/tasks/batch", post(create_tasks_batch_handler))
        .route("/api/tasks/clear", post(clear_inactive_handler))
        .route(
            "/api/tasks/:id",
            get(get_task_handler).delete(delete_task_handler),
        )
        .route("/api/tasks/:id/pause", post(pause_task_handler))
        .route("/api/tasks/:id/resume", post(resume_task_handler))
        .route("/api/tasks/:id/start-now", post(start_task_now_handler))
        .route("/api/tasks/:id/replace-url", post(replace_url_handler))
        .route("/api/tasks/:id/cancel", post(cancel_task_handler))
        .route("/api/tasks/:id/retry", post(retry_task_handler))
        .route("/api/tasks/:id/open-folder", post(open_folder_handler))
        .route("/api/tasks/:id/open-file", post(open_file_handler))
        .route("/api/tasks/:id/file", get(stream_staged_file_handler))
        .route("/api/tasks/:id/handover-complete", post(handover_complete_handler))
        .route("/api/tasks/:id/handover-fallback", post(handover_fallback_handler))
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
        max_concurrent_tasks: cfg.max_concurrent_tasks,
        download_dir: cfg.download_dir,
    })
}

async fn shutdown_handler(State(st): State<ServerState>) -> impl IntoResponse {
    // Gracefully pause running tasks so their checkpoints & .turbodl files persist across restarts!
    st.manager.pause_all_for_shutdown();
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
        original_url: payload.original_url.filter(|s| !s.trim().is_empty()),
        filename: payload.filename.filter(|s| !s.trim().is_empty()),
        save_dir,
        max_threads: payload.threads.unwrap_or(cfg.default_threads).clamp(1, 64),
        user_agent: payload.user_agent,
        referer: payload.referer,
        cookie: payload.cookie,
        speed_limit_bps: payload.speed_limit_bps.unwrap_or(cfg.speed_limit_bps),
        browser_handover: payload.browser_handover,
        handover_max_bytes: payload
            .handover_max_bytes
            .unwrap_or(DEFAULT_HANDOVER_MAX_BYTES),
    };

    let snapshot = st.manager.add_task(req);
    (StatusCode::CREATED, Json(snapshot)).into_response()
}

async fn create_tasks_batch_handler(
    State(st): State<ServerState>,
    Json(payload): Json<CreateBatchTasksPayload>,
) -> Response {
    let cfg = st.manager.get_config();
    let save_dir = payload
        .save_dir
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(&cfg.download_dir));
    let threads = payload.threads.unwrap_or(cfg.default_threads).clamp(1, 64);
    let speed_limit = payload.speed_limit_bps.unwrap_or(cfg.speed_limit_bps);
    let handover_max = payload
        .handover_max_bytes
        .unwrap_or(DEFAULT_HANDOVER_MAX_BYTES);

    let mut seen = std::collections::HashSet::new();
    let mut reqs = Vec::new();
    for raw in payload.urls {
        let u = raw.trim().to_string();
        if (u.starts_with("http://") || u.starts_with("https://")) && seen.insert(u.clone()) {
            reqs.push(DownloadRequest {
                url: u,
                original_url: None,
                filename: None,
                save_dir: save_dir.clone(),
                max_threads: threads,
                user_agent: None,
                referer: None,
                cookie: None,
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

async fn start_task_now_handler(
    State(st): State<ServerState>,
    Path(id): Path<String>,
) -> Response {
    match st.manager.start_task_now(&id) {
        Ok(snap) => Json(snap).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(ApiError { error: e })).into_response(),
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
            payload.original_url,
            payload.referer,
            payload.cookie,
            payload.user_agent,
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
) -> Response {
    let (path, filename) = match st.manager.begin_handover_stream(&id) {
        Ok(v) => v,
        Err(e) => {
            return (StatusCode::NOT_FOUND, Json(ApiError { error: e })).into_response();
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
        .map(|c| if c.is_ascii() && c != '"' && c != '\\' { c } else { '_' })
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
    let cfg = st.manager.get_config();
    let custom_url = payload.and_then(|p| p.0.url);
    Json(st.speedtest.start(cfg, custom_url))
}

async fn speedtest_stop_handler(State(st): State<ServerState>) -> impl IntoResponse {
    Json(st.speedtest.stop())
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
            fn GetMessageW(lp_msg: *mut Msg, h_wnd: isize, w_msg_filter_min: u32, w_msg_filter_max: u32) -> i32;
            fn DispatchMessageW(lp_msg: *const Msg) -> isize;
            fn DefWindowProcW(h_wnd: isize, msg: u32, w_param: usize, l_param: isize) -> isize;
        }

        unsafe extern "system" fn wnd_proc(hwnd: isize, msg: u32, w_param: usize, l_param: isize) -> isize {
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
