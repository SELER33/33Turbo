use crate::config::{resolve_proxy_url, AppConfig};
use futures_util::StreamExt;
use reqwest::header::{
    HeaderMap, HeaderValue, CONTENT_DISPOSITION, CONTENT_RANGE, COOKIE, ETAG, LAST_MODIFIED, RANGE,
    REFERER, USER_AGENT,
};
use reqwest::{Client, Proxy, StatusCode};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::watch;

/// PCL2 ModNet minimum split chunk size (256 KiB).
pub const MIN_SPLIT_SIZE: u64 = 256 * 1024;
/// Initial adaptive speed threshold (256 KiB/s), dynamically raised to 85% of recent average.
const INITIAL_SPEED_LOW: u64 = 256 * 1024;
/// Base connect/header timeout (6s) and max adaptive timeout (25s), matching PCL2 ModNet.
const BASE_CONNECT_TIMEOUT_MS: u64 = 6_000;
const MAX_CONNECT_TIMEOUT_MS: u64 = 25_000;
/// Chunk read stall timeout (6s normal, 30s when URL expired/split-locked) & slow-stream circuit breaker.
const CHUNK_READ_TIMEOUT_MS: u64 = 6_000;
const LOCKED_CHUNK_READ_TIMEOUT_MS: u64 = 30_000;
const SLOW_CIRCUIT_MIN_MS: u64 = 1_500;
/// Stop creating new splits 8 seconds before a known pre-signed URL expiry.
const EXPIRY_SPLIT_MARGIN_SECS: u64 = 8;
/// Per-segment max retry count & initial probe max retries (prevents infinite tight retry storms).
const MAX_SEGMENT_RETRIES: u32 = 6;
const MAX_INITIAL_PROBE_FAILS: usize = 5;

/// Default handover size threshold: 1 GiB (files > 1 GiB write directly to target dir when enabled).
pub const DEFAULT_HANDOVER_MAX_BYTES: u64 = 1024 * 1024 * 1024;
/// Crash-recovery rollback window per incomplete segment (64 KiB) to guard against unflushed OS page cache.
const CRASH_ROLLBACK_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadRequest {
    pub url: String,
    #[serde(default)]
    pub original_url: Option<String>,
    pub filename: Option<String>,
    pub save_dir: PathBuf,
    pub max_threads: usize,
    pub user_agent: Option<String>,
    pub referer: Option<String>,
    pub cookie: Option<String>,
    pub speed_limit_bps: u64,
    #[serde(default)]
    pub browser_handover: bool,
    /// When `browser_handover == true`, files larger than `handover_max_bytes` (if > 0) write directly to disk.
    #[serde(default)]
    pub handover_max_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskStatus {
    Queued,
    Running,
    Paused,
    Handover,
    Finished,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlSignal {
    Run,
    Pause,
    Cancel,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResumeCheckpoint {
    pub task_id: String,
    pub url: String,
    #[serde(default)]
    pub original_url: Option<String>,
    pub effective_url: String,
    #[serde(default)]
    pub referer: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
    pub save_dir: PathBuf,
    pub total_size: Option<u64>,
    pub supports_range: Option<bool>,
    pub downloaded: u64,
    pub max_threads: usize,
    #[serde(default)]
    pub speed_limit_bps: u64,
    #[serde(default)]
    pub browser_handover: bool,
    #[serde(default)]
    pub handover_max_bytes: u64,
    #[serde(default)]
    pub etag: Option<String>,
    #[serde(default)]
    pub last_modified: Option<String>,
    #[serde(default)]
    pub created_at: u64,
    pub filename: String,
    pub temp_path: PathBuf,
    pub final_path: PathBuf,
    pub segments: Vec<SegmentView>,
}

#[derive(Debug, Clone)]
pub enum DownloadOutcome {
    Completed {
        path: PathBuf,
        used_handover: bool,
    },
    Paused(ResumeCheckpoint),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SegmentState {
    Pending,
    Connecting,
    Downloading,
    Finished,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SegmentView {
    pub id: usize,
    pub start: u64,
    pub end: u64,
    pub done: u64,
    pub state: SegmentState,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProgressSnapshot {
    pub id: String,
    pub url: String,
    pub effective_url: String,
    pub filename: String,
    pub save_path: String,
    pub status: TaskStatus,
    pub total_size: Option<u64>,
    pub downloaded: u64,
    pub speed_bps: u64,
    pub active_threads: usize,
    pub max_threads: usize,
    pub supports_range: Option<bool>,
    pub error: Option<String>,
    pub segments: Vec<SegmentView>,
    pub created_at: u64,
    #[serde(default)]
    pub referer: Option<String>,
    #[serde(default)]
    pub url_expired: bool,
    #[serde(default)]
    pub resumable: bool,
    #[serde(default)]
    pub handover_pending: bool,
    #[serde(default)]
    pub staging_path: Option<String>,
    #[serde(default)]
    pub finished_at: Option<u64>,
    #[serde(default)]
    pub avg_speed_bps: Option<u64>,
    #[serde(default)]
    pub file_exists: Option<bool>,
    #[serde(default)]
    pub protocol: Option<String>,
}

impl ProgressSnapshot {
    pub fn new(id: String, req: &DownloadRequest) -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let initial_name = req
            .filename
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| infer_filename_from_url(&req.url));
        Self {
            id,
            url: req.url.clone(),
            effective_url: req.url.clone(),
            filename: initial_name,
            save_path: String::new(),
            status: TaskStatus::Queued,
            total_size: None,
            downloaded: 0,
            speed_bps: 0,
            active_threads: 0,
            max_threads: req.max_threads.clamp(1, 64),
            supports_range: None,
            error: None,
            segments: Vec::new(),
            created_at: now,
            referer: req.referer.clone(),
            url_expired: false,
            resumable: false,
            handover_pending: false,
            staging_path: None,
            finished_at: None,
            avg_speed_bps: None,
            file_exists: None,
            protocol: None,
        }
    }
}

/// Build an HTTP/1.1-only reqwest client so each concurrent worker opens a real independent TCP/TLS connection.
/// Using HTTP/2 would multiplex all range requests onto a single TCP stream, defeating mainland China speedup.
pub fn build_http_client(cfg: &AppConfig) -> Result<Client, String> {
    build_http_client_inner(cfg, true)
}

/// Build an ALPN-capable HTTP/2 + HTTP/1.1 fallback client for servers that explicitly reject HTTP/1.1.
pub fn build_http2_client(cfg: &AppConfig) -> Result<Client, String> {
    build_http_client_inner(cfg, false)
}

fn build_http_client_inner(cfg: &AppConfig, http1_only: bool) -> Result<Client, String> {
    let mut builder = Client::builder()
        .pool_max_idle_per_host(256)
        .tcp_nodelay(true)
        .redirect(reqwest::redirect::Policy::limited(10));

    if http1_only {
        builder = builder.http1_only();
    } else {
        builder = builder.http2_adaptive_window(true);
    }

    if let Some(proxy_url) = resolve_proxy_url(cfg) {
        let proxy = Proxy::all(&proxy_url)
            .map_err(|e| format!("无效代理地址 ({}): {}", proxy_url, e))?;
        builder = builder.proxy(proxy);
    } else {
        builder = builder.no_proxy();
    }

    builder
        .build()
        .map_err(|e| format!("初始化 HTTP 客户端失败: {}", e))
}

fn version_label(v: reqwest::Version) -> String {
    match v {
        reqwest::Version::HTTP_09 => "HTTP/0.9".to_string(),
        reqwest::Version::HTTP_10 => "HTTP/1.0".to_string(),
        reqwest::Version::HTTP_11 => "HTTP/1.1".to_string(),
        reqwest::Version::HTTP_2 => "HTTP/2".to_string(),
        reqwest::Version::HTTP_3 => "HTTP/3".to_string(),
        _ => "HTTP".to_string(),
    }
}

fn is_http2_fallback_error(detail: &str) -> bool {
    let low = detail.to_ascii_lowercase();
    low.contains("http2")
        || low.contains("http/2")
        || low.contains("h2")
        || low.contains("alpn")
        || low.contains("upgrade required")
        || low.contains("invalid http version")
        || low.contains("protocol error")
}

/// Format bytes concisely for user-facing error messages.
pub fn format_bytes_human(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KB", b / KIB)
    } else {
        format!("{} B", bytes)
    }
}

/// Query free disk space available to the current user for `dir` (zero third-party crate dependencies).
#[cfg(windows)]
pub fn available_disk_space(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(
            lpDirectoryName: *const u16,
            lpFreeBytesAvailableToCaller: *mut u64,
            lpTotalNumberOfBytes: *mut u64,
            lpTotalNumberOfFreeBytes: *mut u64,
        ) -> i32;
    }

    let mut probe = dir.to_path_buf();
    while !probe.exists() {
        if !probe.pop() {
            break;
        }
    }
    if !probe.exists() {
        return None;
    }
    let wide: Vec<u16> = probe
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut avail: u64 = 0;
    let mut total: u64 = 0;
    let mut free: u64 = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, &mut free)
    };
    if ok != 0 {
        Some(avail)
    } else {
        None
    }
}

#[cfg(not(windows))]
pub fn available_disk_space(_dir: &Path) -> Option<u64> {
    None
}

/// Pre-check target volume free space before allocating `.turbodl`.
/// Direct write needs `(total - existing_alloc) + 16 MiB`; browser handover (`<= 1 GiB`) needs `2 * total - existing_alloc + 16 MiB`.
pub fn check_disk_space(
    save_dir: &Path,
    total_size: u64,
    existing_temp_bytes: u64,
    use_handover: bool,
) -> Result<(), String> {
    let Some(avail) = available_disk_space(save_dir) else {
        return Ok(());
    };
    check_disk_space_against(avail, total_size, existing_temp_bytes, use_handover)
}

fn check_disk_space_against(
    avail_bytes: u64,
    total_size: u64,
    existing_temp_bytes: u64,
    use_handover: bool,
) -> Result<(), String> {
    const BUFFER_BYTES: u64 = 16 * 1024 * 1024;
    let gross = if use_handover {
        total_size.saturating_mul(2)
    } else {
        total_size
    };
    let needed = gross
        .saturating_sub(existing_temp_bytes)
        .saturating_add(BUFFER_BYTES);
    if avail_bytes < needed {
        let mode_note = if use_handover {
            "含浏览器回环双倍缓冲"
        } else {
            "直落磁盘模式"
        };
        return Err(format!(
            "磁盘剩余空间不足：目标磁盘仅剩 {}，本次下载需要至少 {}（{}）",
            format_bytes_human(avail_bytes),
            format_bytes_human(needed),
            mode_note
        ));
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct Segment {
    id: usize,
    start: u64,
    done: u64,
    state: SegmentState,
    fail_count: u32,
    next_retry_at: Option<Instant>,
    generation: u64,
}

struct SharedTask {
    original_url: String,
    effective_url: String,
    url_expires_at: Option<Instant>,
    split_locked: bool,
    split_cooldown_until: Option<Instant>,
    last_url_refresh_at: Option<Instant>,
    total_size: Option<u64>,
    supports_range: Option<bool>,
    use_handover: bool,
    http2_fallback: bool,
    request_http2_fallback: bool,
    negotiated_protocol: Option<String>,
    etag: Option<String>,
    last_modified: Option<String>,
    downloaded: u64,
    segments: Vec<Segment>,
    next_segment_id: usize,
    active_workers: usize,
    connect_total_ms: u64,
    connect_count: u64,
    consecutive_failures: usize,
    total_failures: usize,
    last_error: Option<String>,
    fatal_error: Option<String>,
    file: Option<Arc<File>>,
    temp_path: Option<PathBuf>,
    final_path: Option<PathBuf>,
    filename: String,
    unknown_size_done: bool,
}

impl SharedTask {
    fn segment_end(&self, idx: usize) -> u64 {
        if idx + 1 < self.segments.len() {
            self.segments[idx + 1].start.saturating_sub(1)
        } else if let Some(total) = self.total_size {
            total.saturating_sub(1)
        } else {
            u64::MAX - 1
        }
    }

    fn segment_undone(&self, idx: usize) -> u64 {
        if self.total_size.is_none() {
            return u64::MAX;
        }
        let end = self.segment_end(idx);
        let seg = &self.segments[idx];
        let pos = seg.start.saturating_add(seg.done);
        if pos > end {
            0
        } else {
            end - pos + 1
        }
    }

    fn avg_connect_ms(&self) -> u64 {
        if self.connect_count == 0 {
            BASE_CONNECT_TIMEOUT_MS
        } else {
            (self.connect_total_ms / self.connect_count).max(BASE_CONNECT_TIMEOUT_MS)
        }
    }

    fn find_segment_index(&self, seg_id: usize, gen: u64) -> Option<usize> {
        self.segments
            .iter()
            .position(|s| s.id == seg_id && s.generation == gen)
    }

    fn is_complete(&self) -> bool {
        if self.unknown_size_done {
            return true;
        }
        if let Some(total) = self.total_size {
            if total == 0 {
                return true;
            }
            return self.downloaded >= total;
        }
        false
    }

    fn to_segment_views(&self) -> Vec<SegmentView> {
        (0..self.segments.len())
            .map(|i| {
                let s = &self.segments[i];
                SegmentView {
                    id: s.id,
                    start: s.start,
                    end: if self.total_size.is_some() {
                        self.segment_end(i)
                    } else {
                        s.start + s.done
                    },
                    done: s.done,
                    state: s.state,
                }
            })
            .collect()
    }
}

struct SpeedLimiter {
    limit_bps: u64,
    state: tokio::sync::Mutex<(f64, Instant)>,
}

impl SpeedLimiter {
    fn new(limit_bps: u64) -> Self {
        Self {
            limit_bps,
            state: tokio::sync::Mutex::new((limit_bps as f64 * 0.1, Instant::now())),
        }
    }

    async fn acquire(&self, bytes: usize) {
        if self.limit_bps == 0 || bytes == 0 {
            return;
        }
        loop {
            let sleep_dur = {
                let mut guard = self.state.lock().await;
                let now = Instant::now();
                let elapsed = now.duration_since(guard.1).as_secs_f64();
                guard.1 = now;
                let max_burst = (self.limit_bps as f64 * 0.25).max(32_768.0);
                guard.0 = (guard.0 + elapsed * self.limit_bps as f64).min(max_burst);
                if guard.0 >= bytes as f64 {
                    guard.0 -= bytes as f64;
                    None
                } else {
                    let deficit = bytes as f64 - guard.0;
                    let wait_secs = (deficit / self.limit_bps as f64).clamp(0.005, 0.25);
                    Some(Duration::from_secs_f64(wait_secs))
                }
            };
            match sleep_dur {
                Some(d) => tokio::time::sleep(d).await,
                None => return,
            }
        }
    }
}

pub fn checkpoints_dir() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".turbo-dl")
        .join("checkpoints")
}

pub fn checkpoint_file_path(task_id: &str) -> PathBuf {
    checkpoints_dir().join(format!("{}.json", task_id))
}

pub fn save_checkpoint_disk(cp: &ResumeCheckpoint) {
    let dir = checkpoints_dir();
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let dest = checkpoint_file_path(&cp.task_id);
    let tmp = PathBuf::from(format!("{}.tmp", dest.display()));
    if let Ok(json) = serde_json::to_string_pretty(cp) {
        if fs::write(&tmp, json).is_ok() {
            if dest.exists() {
                let _ = fs::remove_file(&dest);
            }
            let _ = fs::rename(&tmp, &dest);
        }
    }
}

pub fn delete_checkpoint_disk(task_id: &str) {
    let dest = checkpoint_file_path(task_id);
    if dest.exists() {
        let _ = fs::remove_file(&dest);
    }
}

/// Apply conservative 64 KiB rollback on incomplete segments when recovering from an unexpected power-off/reboot.
pub fn apply_crash_rollback(cp: &mut ResumeCheckpoint) {
    let mut new_total_done: u64 = 0;
    for seg in &mut cp.segments {
        if seg.state != SegmentState::Finished && seg.done > 0 {
            let back = seg.done.min(CRASH_ROLLBACK_BYTES);
            seg.done -= back;
        }
        new_total_done += seg.done;
    }
    cp.downloaded = new_total_done;
}

/// Probe a replacement URL (e.g. fresh itch.io R2 / GitHub signed URL) using `Range: bytes=0-0`
/// to verify total file size matches `expected_size` before resuming an existing checkpoint.
pub async fn probe_replacement_url(
    cfg: &AppConfig,
    url: &str,
    ua: Option<&str>,
    referer: Option<&str>,
    cookie: Option<&str>,
    expected_size: Option<u64>,
) -> Result<String, String> {
    let client = build_http_client(cfg)?;
    let mut headers = HeaderMap::new();
    let effective_ua = ua
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&cfg.default_user_agent);
    if let Ok(v) = HeaderValue::from_str(effective_ua) {
        headers.insert(USER_AGENT, v);
    }
    if let Some(r) = referer.filter(|s| !s.trim().is_empty()) {
        if let Ok(v) = HeaderValue::from_str(r.trim()) {
            headers.insert(REFERER, v);
        }
    }
    if let Some(c) = cookie.filter(|s| !s.trim().is_empty()) {
        if let Ok(v) = HeaderValue::from_str(c.trim()) {
            headers.insert(COOKIE, v);
        }
    }
    headers.insert(RANGE, HeaderValue::from_static("bytes=0-0"));

    let mut resp = match tokio::time::timeout(
        Duration::from_secs(12),
        client.get(url).headers(headers.clone()).send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            let detail = format_error_chain(&e);
            if is_http2_fallback_error(&detail) {
                let h2_client = build_http2_client(cfg)?;
                tokio::time::timeout(
                    Duration::from_secs(12),
                    h2_client.get(url).headers(headers.clone()).send(),
                )
                .await
                .map_err(|_| "探测新链接超时 (12s)".to_string())?
                .map_err(|e2| format!("无法连接新链接: {}", format_error_chain(&e2)))?
            } else {
                return Err(format!("无法连接新链接: {}", detail));
            }
        }
        Err(_) => return Err("探测新链接超时 (12s)".to_string()),
    };

    if matches!(
        resp.status(),
        StatusCode::UPGRADE_REQUIRED
            | StatusCode::HTTP_VERSION_NOT_SUPPORTED
            | StatusCode::BAD_REQUEST
    ) || (resp.status() == StatusCode::FORBIDDEN && !is_presigned_url_expired(url))
    {
        if let Ok(h2_client) = build_http2_client(cfg) {
            if let Ok(Ok(r2)) = tokio::time::timeout(
                Duration::from_secs(12),
                h2_client.get(url).headers(headers).send(),
            )
            .await
            {
                if r2.status().is_success() {
                    resp = r2;
                }
            }
        }
    }

    if !resp.status().is_success() {
        return Err(format!("新链接返回 HTTP 错误 {}", resp.status()));
    }

    let remote_total = parse_total_from_content_range(
        resp.headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok()),
    )
    .or_else(|| {
        if resp.status() == StatusCode::OK {
            resp.content_length()
        } else {
            None
        }
    });

    if let (Some(exp), Some(got)) = (expected_size, remote_total) {
        if exp != got {
            return Err(format!(
                "新链接文件大小（{} B）与原任务（{} B）不一致，为防止文件损坏已拒绝换链",
                got, exp
            ));
        }
    }

    Ok(resp.url().to_string())
}

fn parse_total_from_content_range(header: Option<&str>) -> Option<u64> {
    let h = header?;
    // Format: "bytes 0-0/2755957777"
    let (_, total_str) = h.rsplit_once('/')?;
    total_str.trim().parse::<u64>().ok()
}

pub fn should_use_browser_handover(
    browser_handover: bool,
    handover_max_bytes: u64,
    file_size: Option<u64>,
) -> bool {
    if !browser_handover {
        return false;
    }
    if handover_max_bytes == 0 {
        return true;
    }
    match file_size {
        Some(sz) => sz <= handover_max_bytes,
        None => true,
    }
}

pub fn is_presigned_url_expired(url: &str) -> bool {
    parse_presigned_url_expiry(url)
        .map(|exp| Instant::now() >= exp)
        .unwrap_or(false)
}

pub async fn run_download(
    task_id: String,
    req: DownloadRequest,
    cfg: AppConfig,
    snapshot_lock: Arc<Mutex<ProgressSnapshot>>,
    ctrl_rx: watch::Receiver<ControlSignal>,
    resume_from: Option<ResumeCheckpoint>,
) -> Result<DownloadOutcome, String> {
    let mut active_client = build_http_client(&cfg)?;
    let download_started_at = Instant::now();
    let max_threads = req.max_threads.clamp(1, 64);
    let ua = req
        .user_agent
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| cfg.default_user_agent.clone());
    let limiter = Arc::new(SpeedLimiter::new(if req.speed_limit_bps > 0 {
        req.speed_limit_bps
    } else {
        cfg.speed_limit_bps
    }));

    let original_url = req
        .original_url
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| req.url.clone());

    let created_at = snapshot_lock.lock().unwrap().created_at;
    let (shared, spawn_initial_seg0) = if let Some(cp) = resume_from.filter(|c| c.temp_path.is_file() && c.total_size.is_some()) {
        // Resume from existing paused/failed checkpoint without losing already-written bytes!
        let existing_len = fs::metadata(&cp.temp_path).map(|m| m.len()).unwrap_or(0);
        if let Some(total) = cp.total_size {
            check_disk_space(&cp.save_dir, total, existing_len, false)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&cp.temp_path)
            .map_err(|e| format!("无法重新打开断点缓存文件: {}", e))?;
        let mut next_id = 0usize;
        let mut restored_segs = Vec::with_capacity(cp.segments.len());
        for sv in cp.segments {
            next_id = next_id.max(sv.id + 1);
            let seg_state = if sv.state == SegmentState::Finished {
                SegmentState::Finished
            } else {
                SegmentState::Error
            };
            restored_segs.push(Segment {
                id: sv.id,
                start: sv.start,
                done: sv.done,
                state: seg_state,
                fail_count: 0,
                next_retry_at: None,
                generation: 0,
            });
        }
        let exp = parse_presigned_url_expiry(&cp.effective_url);
        let use_ho = should_use_browser_handover(
            cp.browser_handover,
            cp.handover_max_bytes,
            cp.total_size,
        ) && cp
            .final_path
            .to_string_lossy()
            .contains(".turbodl-staging");
        let st = SharedTask {
            original_url,
            effective_url: cp.effective_url,
            url_expires_at: exp,
            split_locked: false,
            split_cooldown_until: None,
            last_url_refresh_at: None,
            total_size: cp.total_size,
            supports_range: cp.supports_range,
            use_handover: use_ho,
            http2_fallback: false,
            request_http2_fallback: false,
            negotiated_protocol: None,
            etag: cp.etag,
            last_modified: cp.last_modified,
            downloaded: cp.downloaded,
            segments: restored_segs,
            next_segment_id: next_id.max(1),
            active_workers: 0,
            connect_total_ms: 0,
            connect_count: 0,
            consecutive_failures: 0,
            total_failures: 0,
            last_error: None,
            fatal_error: None,
            file: Some(Arc::new(file)),
            temp_path: Some(cp.temp_path),
            final_path: Some(cp.final_path),
            filename: cp.filename,
            unknown_size_done: false,
        };
        (Arc::new(Mutex::new(st)), false)
    } else {
        let initial_name = req
            .filename
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| infer_filename_from_url(&req.url));
        let initial_expiry = parse_presigned_url_expiry(&req.url);
        let st = SharedTask {
            original_url,
            effective_url: req.url.clone(),
            url_expires_at: initial_expiry,
            split_locked: false,
            split_cooldown_until: None,
            last_url_refresh_at: None,
            total_size: None,
            supports_range: None,
            use_handover: req.browser_handover,
            http2_fallback: false,
            request_http2_fallback: false,
            negotiated_protocol: None,
            etag: None,
            last_modified: None,
            downloaded: 0,
            segments: vec![Segment {
                id: 0,
                start: 0,
                done: 0,
                state: SegmentState::Pending,
                fail_count: 0,
                next_retry_at: None,
                generation: 0,
            }],
            next_segment_id: 1,
            active_workers: 0,
            connect_total_ms: 0,
            connect_count: 0,
            consecutive_failures: 0,
            total_failures: 0,
            last_error: None,
            fatal_error: None,
            file: None,
            temp_path: None,
            final_path: None,
            filename: initial_name,
            unknown_size_done: false,
        };
        (Arc::new(Mutex::new(st)), true)
    };

    {
        let mut snap = snapshot_lock.lock().unwrap();
        snap.status = TaskStatus::Running;
        snap.error = None;
        snap.url_expired = false;
    }

    if spawn_initial_seg0 {
        // Spawn initial segment 0 worker (plain GET, no Range header — discovers Content-Length & 302 final URL).
        spawn_worker(
            0,
            0,
            true,
            active_client.clone(),
            req.clone(),
            ua.clone(),
            shared.clone(),
            limiter.clone(),
            ctrl_rx.clone(),
        );
    }

    // PCL2-style scheduler loop (50ms tick) + weighted moving average speed & periodic checkpoint persistence.
    let mut last_tick = Instant::now();
    let mut last_checkpoint_save = Instant::now();
    let mut last_downloaded: u64 = shared.lock().unwrap().downloaded;
    let mut speed_samples: VecDeque<u64> = VecDeque::with_capacity(32);
    let mut speed_limit_low: u64 = INITIAL_SPEED_LOW;
    let mut last_split_spawn_at: Option<Instant> = None;
    let max_failures = (max_threads * 2).max(12);

    let build_checkpoint = |st: &SharedTask| -> Option<ResumeCheckpoint> {
        let temp_path = st.temp_path.clone()?;
        let final_path = st.final_path.clone()?;
        if st.total_size.is_none() || st.supports_range == Some(false) {
            return None;
        }
        Some(ResumeCheckpoint {
            task_id: task_id.clone(),
            url: req.url.clone(),
            original_url: req.original_url.clone(),
            effective_url: st.effective_url.clone(),
            referer: req.referer.clone(),
            user_agent: req.user_agent.clone(),
            save_dir: req.save_dir.clone(),
            total_size: st.total_size,
            supports_range: st.supports_range,
            downloaded: st.downloaded,
            max_threads,
            speed_limit_bps: req.speed_limit_bps,
            browser_handover: req.browser_handover,
            handover_max_bytes: req.handover_max_bytes,
            etag: st.etag.clone(),
            last_modified: st.last_modified.clone(),
            created_at,
            filename: st.filename.clone(),
            temp_path,
            final_path,
            segments: st.to_segment_views(),
        })
    };

    loop {
        tokio::time::sleep(Duration::from_millis(50)).await;

        let ctrl = *ctrl_rx.borrow();
        if ctrl == ControlSignal::Cancel {
            cleanup_temp_file(&shared);
            delete_checkpoint_disk(&task_id);
            let mut snap = snapshot_lock.lock().unwrap();
            snap.status = TaskStatus::Cancelled;
            snap.resumable = false;
            snap.active_threads = 0;
            snap.speed_bps = 0;
            return Err("下载已取消".to_string());
        }
        if ctrl == ControlSignal::Pause {
            let wait_start = Instant::now();
            while shared.lock().unwrap().active_workers > 0
                && wait_start.elapsed() < Duration::from_secs(3)
            {
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            let cp_opt = {
                let mut st = shared.lock().unwrap();
                if let Some(f) = st.file.take() {
                    let _ = f.sync_data();
                    drop(f);
                }
                build_checkpoint(&st)
            };
            if let Some(ref cp) = cp_opt {
                save_checkpoint_disk(cp);
            }
            {
                let st = shared.lock().unwrap();
                let mut snap = snapshot_lock.lock().unwrap();
                snap.status = TaskStatus::Paused;
                snap.resumable = cp_opt.is_some();
                snap.active_threads = 0;
                snap.speed_bps = 0;
                snap.downloaded = st.downloaded;
                snap.total_size = st.total_size;
                snap.segments = st.to_segment_views();
            }
            return match cp_opt {
                Some(cp) => Ok(DownloadOutcome::Paused(cp)),
                None => Ok(DownloadOutcome::Paused(ResumeCheckpoint {
                    task_id: task_id.clone(),
                    url: req.url.clone(),
                    original_url: req.original_url.clone(),
                    effective_url: req.url.clone(),
                    referer: req.referer.clone(),
                    user_agent: req.user_agent.clone(),
                    save_dir: req.save_dir.clone(),
                    total_size: None,
                    supports_range: None,
                    downloaded: 0,
                    max_threads,
                    speed_limit_bps: req.speed_limit_bps,
                    browser_handover: req.browser_handover,
                    handover_max_bytes: req.handover_max_bytes,
                    etag: None,
                    last_modified: None,
                    created_at,
                    filename: snapshot_lock.lock().unwrap().filename.clone(),
                    temp_path: PathBuf::new(),
                    final_path: PathBuf::new(),
                    segments: Vec::new(),
                })),
            };
        }

        // Periodically persist crash-proof checkpoint every 2 seconds while running
        if last_checkpoint_save.elapsed() >= Duration::from_secs(2) {
            last_checkpoint_save = Instant::now();
            let cp_snap = {
                let st = shared.lock().unwrap();
                if st.downloaded > 0 {
                    build_checkpoint(&st)
                } else {
                    None
                }
            };
            if let Some(cp) = cp_snap {
                save_checkpoint_disk(&cp);
            }
        }

        let now = Instant::now();
        let dt = now.duration_since(last_tick).as_secs_f64();
        let current_speed = {
            let st = shared.lock().unwrap();
            if dt >= 0.15 {
                let delta = st.downloaded.saturating_sub(last_downloaded);
                let inst_speed = ((delta as f64) / dt).round() as u64;
                last_downloaded = st.downloaded;
                last_tick = now;
                speed_samples.push_front(inst_speed);
                if speed_samples.len() > 30 {
                    speed_samples.pop_back();
                }
                // Raise adaptive low-speed watermark to 85% of recent 10-sample average (PCL2 algorithm).
                if speed_samples.len() >= 10 {
                    let avg10: u64 = speed_samples.iter().take(10).sum::<u64>() / 10;
                    let candidate = ((avg10 as f64) * 0.85).round() as u64;
                    if candidate > speed_limit_low {
                        speed_limit_low = candidate;
                    }
                }
            }
            weighted_speed(&speed_samples)
        };

        // Switch to ALPN HTTP/2 client if HTTP/1.1 initial probe was rejected by an H2-required server.
        let need_h2_switch = {
            let mut st = shared.lock().unwrap();
            if st.request_http2_fallback {
                st.request_http2_fallback = false;
                true
            } else {
                false
            }
        };
        if need_h2_switch {
            if let Ok(h2c) = build_http2_client(&cfg) {
                active_client = h2c;
                append_log(&format!(
                    "[{}] switched active client to ALPN HTTP/2 fallback",
                    task_id
                ));
            }
        }

        // Sync UI/API snapshot & evaluate scheduling decisions under lock.
        let mut to_spawn: Vec<(usize, u64, bool)> = Vec::new();
        let outcome: Option<Result<PathBuf, String>> = {
            let mut st = shared.lock().unwrap();

            // Update snapshot
            {
                let mut snap = snapshot_lock.lock().unwrap();
                snap.effective_url = st.effective_url.clone();
                snap.filename = st.filename.clone();
                if let Some(ref fp) = st.final_path {
                    snap.save_path = fp.to_string_lossy().to_string();
                }
                snap.total_size = st.total_size;
                snap.downloaded = st.downloaded;
                snap.speed_bps = current_speed;
                snap.active_threads = st.active_workers;
                snap.supports_range = st.supports_range;
                snap.protocol = st.negotiated_protocol.clone();
                snap.segments = st.to_segment_views();
            }

            if let Some(err) = st.fatal_error.clone() {
                Some(Err(err))
            } else if st.is_complete() {
                if st.active_workers == 0 {
                    let final_path = st.final_path.clone();
                    let temp_path = st.temp_path.clone();
                    if let Some(f) = st.file.take() {
                        let _ = f.sync_data();
                        drop(f);
                    }
                    if let (Some(tmp), Some(fin)) = (temp_path, final_path) {
                        Some(finalize_file(&tmp, &fin))
                    } else {
                        Some(Err("未能创建目标文件".to_string()))
                    }
                } else {
                    // Wait for all worker tasks to drop their cloned Arc<File> before renaming on Windows.
                    None
                }
            } else if (st.file.is_none()
                && st.consecutive_failures >= MAX_INITIAL_PROBE_FAILS
                && st.active_workers == 0)
                || (st.consecutive_failures >= max_failures && st.active_workers == 0)
                || (st
                    .segments
                    .iter()
                    .enumerate()
                    .any(|(i, s)| s.state == SegmentState::Error && st.segment_undone(i) > 0 && s.fail_count >= MAX_SEGMENT_RETRIES)
                    && st.active_workers == 0)
            {
                let detail = st
                    .last_error
                    .as_deref()
                    .unwrap_or("未知网络错误");
                Some(Err(format!(
                    "重试 {} 次后仍失败，最后错误: {}",
                    st.total_failures.max(st.consecutive_failures).max(1),
                    detail
                )))
            } else {
                // Only schedule extra/recovery workers after initial metadata (file + total_size or retry of seg 0) is ready.
                let has_metadata = st.file.is_some();

                if !has_metadata {
                    // Initial probe failed — retry segment 0 after backoff if no worker is running
                    if st.active_workers == 0 {
                        if let Some(seg0) = st.segments.get_mut(0) {
                            let ready = seg0
                                .next_retry_at
                                .map(|t| now >= t)
                                .unwrap_or(true);
                            if seg0.state == SegmentState::Error
                                && seg0.fail_count < MAX_SEGMENT_RETRIES
                                && ready
                            {
                                seg0.generation += 1;
                                seg0.state = SegmentState::Pending;
                                seg0.next_retry_at = None;
                                to_spawn.push((seg0.id, seg0.generation, true));
                            }
                        }
                    }
                } else {
                    // 1) Priority 1: Resume any errored segment with undone > 0 (respecting exponential backoff & retry cap)
                    let mut idx = 0;
                    while idx < st.segments.len() && st.active_workers + to_spawn.len() < max_threads
                    {
                        let retry_ready = st.segments[idx]
                            .next_retry_at
                            .map(|t| now >= t)
                            .unwrap_or(true);
                        if st.segments[idx].state == SegmentState::Error
                            && st.segment_undone(idx) > 0
                            && st.segments[idx].fail_count < MAX_SEGMENT_RETRIES
                            && retry_ready
                        {
                            if st.segments[idx].done == 0 {
                                let is_first = st.segments[idx].start == 0 && st.total_size.is_none();
                                st.segments[idx].generation += 1;
                                st.segments[idx].state = SegmentState::Pending;
                                st.segments[idx].next_retry_at = None;
                                to_spawn.push((
                                    st.segments[idx].id,
                                    st.segments[idx].generation,
                                    is_first,
                                ));
                            } else {
                                // Freeze downloaded prefix as Finished and spawn a fresh segment at exact resume offset.
                                let resume_start = st.segments[idx].start + st.segments[idx].done;
                                let prev_fails = st.segments[idx].fail_count;
                                st.segments[idx].state = SegmentState::Finished;
                                st.segments[idx].next_retry_at = None;
                                let new_id = st.next_segment_id;
                                st.next_segment_id += 1;
                                st.segments.insert(
                                    idx + 1,
                                    Segment {
                                        id: new_id,
                                        start: resume_start,
                                        done: 0,
                                        state: SegmentState::Pending,
                                        fail_count: prev_fails,
                                        next_retry_at: None,
                                        generation: 0,
                                    },
                                );
                                to_spawn.push((new_id, 0, false));
                                idx += 1;
                            }
                        }
                        idx += 1;
                    }

                    // 2) Priority 2: PCL2 adaptive 40% tail work-stealing (frozen once pre-signed URL nears expiry or hits 403)
                    let near_expiry = st
                        .url_expires_at
                        .map(|exp| {
                            now + Duration::from_secs(EXPIRY_SPLIT_MARGIN_SECS) >= exp
                        })
                        .unwrap_or(false);
                    if near_expiry && !st.split_locked {
                        st.split_locked = true;
                        append_log(&format!(
                            "[{}] pre-signed URL near expiry; locking new splits to protect {} active workers",
                            task_id, st.active_workers
                        ));
                    }

                    let cooled_from_split_err = st
                        .split_cooldown_until
                        .map(|t| now >= t)
                        .unwrap_or(true);
                    let pace_ok = last_split_spawn_at
                        .map(|t| now.duration_since(t) >= Duration::from_millis(100))
                        .unwrap_or(true);

                    let can_split = !st.split_locked
                        && cooled_from_split_err
                        && pace_ok
                        && st.supports_range != Some(false)
                        && st.total_size.map(|t| t >= MIN_SPLIT_SIZE).unwrap_or(false)
                        && (st.active_workers + to_spawn.len()) < max_threads;

                    if can_split {
                        let connecting = st
                            .segments
                            .iter()
                            .filter(|s| {
                                matches!(s.state, SegmentState::Pending | SegmentState::Connecting)
                            })
                            .count();
                        let downloading = st
                            .segments
                            .iter()
                            .filter(|s| s.state == SegmentState::Downloading)
                            .count();

                        // If URL is a short-lived pre-signed link (<= 15 min remaining), ramp up smoothly before it expires!
                        let eager_ramp = st
                            .url_expires_at
                            .map(|exp| exp.saturating_duration_since(now) <= Duration::from_secs(900))
                            .unwrap_or(false);

                        // Limit concurrent in-flight TLS handshakes to <= 4 to prevent Cloudflare R2 / CDN handshake resets!
                        let should_ramp = (eager_ramp || downloading <= 1 || current_speed < speed_limit_low)
                            && connecting < 4
                            && connecting <= downloading.max(2);

                        if should_ramp {
                            let mut best: Option<(usize, u64)> = None;
                            for i in 0..st.segments.len() {
                                if matches!(
                                    st.segments[i].state,
                                    SegmentState::Downloading
                                        | SegmentState::Connecting
                                        | SegmentState::Pending
                                ) {
                                    let undone = st.segment_undone(i);
                                    if undone >= MIN_SPLIT_SIZE
                                        && best.map(|(_, b)| undone > b).unwrap_or(true)
                                    {
                                        best = Some((i, undone));
                                    }
                                }
                            }

                            if let Some((best_idx, undone)) = best {
                                let end = st.segment_end(best_idx);
                                let steal = ((undone as f64) * 0.4)
                                    .round()
                                    .clamp(1.0, (undone - 1) as f64)
                                    as u64;
                                let split_start = end + 1 - steal;
                                let seg_pos =
                                    st.segments[best_idx].start + st.segments[best_idx].done;
                                if split_start > seg_pos && split_start <= end {
                                    let new_id = st.next_segment_id;
                                    st.next_segment_id += 1;
                                    st.segments.insert(
                                        best_idx + 1,
                                        Segment {
                                            id: new_id,
                                            start: split_start,
                                            done: 0,
                                            state: SegmentState::Pending,
                                            fail_count: 0,
                                            next_retry_at: None,
                                            generation: 0,
                                        },
                                    );
                                    to_spawn.push((new_id, 0, false));
                                    last_split_spawn_at = Some(now);
                                }
                            }
                        }
                    }
                }
                None
            }
        };

        if let Some(res) = outcome {
            match res {
                Ok(final_path) => {
                    delete_checkpoint_disk(&task_id);
                    let used_handover = shared.lock().unwrap().use_handover;
                    let mut snap = snapshot_lock.lock().unwrap();
                    let path_str = final_path.to_string_lossy().to_string();
                    if used_handover {
                        snap.status = TaskStatus::Handover;
                        snap.handover_pending = true;
                        snap.staging_path = Some(path_str.clone());
                    } else {
                        snap.status = TaskStatus::Finished;
                        snap.handover_pending = false;
                        snap.staging_path = None;
                    }
                    let finished_ts = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs();
                    let elapsed_secs = download_started_at.elapsed().as_secs_f64().max(0.05);
                    snap.resumable = false;
                    snap.save_path = path_str;
                    snap.active_threads = 0;
                    snap.speed_bps = 0;
                    let st = shared.lock().unwrap();
                    snap.downloaded = st.downloaded;
                    snap.total_size = st.total_size.or(Some(st.downloaded));
                    snap.finished_at = Some(finished_ts);
                    snap.avg_speed_bps = Some(((st.downloaded as f64) / elapsed_secs).round() as u64);
                    snap.file_exists = Some(!used_handover);
                    snap.protocol = st.negotiated_protocol.clone();
                    snap.segments = st.to_segment_views();
                    return Ok(DownloadOutcome::Completed {
                        path: final_path,
                        used_handover,
                    });
                }
                Err(e) => {
                    append_log(&format!("[{}] FAILED url={} err={}", task_id, req.url, e));
                    // Preserve partial .turbodl + checkpoint on disk if any bytes were downloaded so user can resume or replace URL!
                    let saved_cp = {
                        let mut st = shared.lock().unwrap();
                        if let Some(f) = st.file.take() {
                            let _ = f.sync_data();
                            drop(f);
                        }
                        if st.downloaded > 0 {
                            build_checkpoint(&st)
                        } else {
                            None
                        }
                    };
                    if let Some(ref cp) = saved_cp {
                        save_checkpoint_disk(cp);
                    } else {
                        cleanup_temp_file(&shared);
                        delete_checkpoint_disk(&task_id);
                    }
                    let expired_flag = {
                        let st = shared.lock().unwrap();
                        st.original_url == st.effective_url
                            && (e.contains("403") || is_presigned_url_expired(&st.effective_url))
                    };
                    let mut snap = snapshot_lock.lock().unwrap();
                    snap.status = TaskStatus::Failed;
                    snap.url_expired = expired_flag;
                    snap.resumable = saved_cp.is_some();
                    snap.error = Some(if expired_flag {
                        if saved_cp.is_some() {
                            "限时签名链接已过期（已保留断点缓存，可点「换链续传」继续下载）".to_string()
                        } else {
                            "该临时签名链接已过期（HTTP 403），请点击「来源页」重新下载获取新链接".to_string()
                        }
                    } else if saved_cp.is_some() {
                        format!("{}（已保留断点缓存，可点「继续」或「换链续传」）", e)
                    } else {
                        e.clone()
                    });
                    snap.active_threads = 0;
                    snap.speed_bps = 0;
                    return Err(format!("[{}] {}", task_id, e));
                }
            }
        }

        for (seg_id, gen, is_first) in to_spawn {
            spawn_worker(
                seg_id,
                gen,
                is_first,
                active_client.clone(),
                req.clone(),
                ua.clone(),
                shared.clone(),
                limiter.clone(),
                ctrl_rx.clone(),
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_worker(
    seg_id: usize,
    gen: u64,
    is_first: bool,
    client: Client,
    req: DownloadRequest,
    ua: String,
    shared: Arc<Mutex<SharedTask>>,
    limiter: Arc<SpeedLimiter>,
    ctrl_rx: watch::Receiver<ControlSignal>,
) {
    {
        let mut st = shared.lock().unwrap();
        st.active_workers += 1;
        if let Some(idx) = st.find_segment_index(seg_id, gen) {
            st.segments[idx].state = SegmentState::Connecting;
        }
    }

    tokio::spawn(async move {
        let _guard = WorkerGuard {
            shared: shared.clone(),
        };
        let _ = worker_run(
            seg_id, gen, is_first, client, req, ua, shared, limiter, ctrl_rx,
        )
        .await;
    });
}

struct WorkerGuard {
    shared: Arc<Mutex<SharedTask>>,
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        if let Ok(mut st) = self.shared.lock() {
            st.active_workers = st.active_workers.saturating_sub(1);
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn worker_run(
    seg_id: usize,
    gen: u64,
    is_first: bool,
    client: Client,
    req: DownloadRequest,
    ua: String,
    shared: Arc<Mutex<SharedTask>>,
    limiter: Arc<SpeedLimiter>,
    ctrl_rx: watch::Receiver<ControlSignal>,
) -> Result<(), String> {
    let (url, start_offset, timeout_ms) = {
        let st = shared.lock().unwrap();
        let idx = match st.find_segment_index(seg_id, gen) {
            Some(i) => i,
            None => return Ok(()),
        };
        let seg = &st.segments[idx];
        let connect_ms = st.avg_connect_ms();
        let timeout = (connect_ms.saturating_mul(1 + seg.fail_count as u64))
            .clamp(BASE_CONNECT_TIMEOUT_MS, MAX_CONNECT_TIMEOUT_MS);
        (st.effective_url.clone(), seg.start + seg.done, timeout)
    };

    let mut headers = HeaderMap::new();
    if let Ok(v) = HeaderValue::from_str(&ua) {
        headers.insert(USER_AGENT, v);
    }
    if let Some(ref referer) = req.referer {
        if !referer.trim().is_empty() {
            if let Ok(v) = HeaderValue::from_str(referer.trim()) {
                headers.insert(REFERER, v);
            }
        }
    }
    if let Some(ref cookie) = req.cookie {
        if !cookie.trim().is_empty() {
            if let Ok(v) = HeaderValue::from_str(cookie.trim()) {
                headers.insert(COOKIE, v);
            }
        }
    }
    if !is_first || start_offset > 0 {
        let range_val = format!("bytes={}-", start_offset);
        if let Ok(v) = HeaderValue::from_str(&range_val) {
            headers.insert(RANGE, v);
        }
    }

    let connect_started = Instant::now();
    let resp_res = tokio::time::timeout(
        Duration::from_millis(timeout_ms),
        client.get(&url).headers(headers).send(),
    )
    .await;

    let resp = match resp_res {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            let detail = format_error_chain(&e);
            if is_first && is_http2_fallback_error(&detail) {
                let mut st = shared.lock().unwrap();
                if st.file.is_none() && !st.http2_fallback {
                    st.http2_fallback = true;
                    st.request_http2_fallback = true;
                    if let Some(idx) = st.find_segment_index(seg_id, gen) {
                        st.segments[idx].state = SegmentState::Error;
                        st.segments[idx].next_retry_at = Some(Instant::now());
                    }
                    append_log(&format!(
                        "[seg {}] HTTP/1.1 connection error ({}); scheduling HTTP/2 fallback",
                        seg_id, detail
                    ));
                    return Err(detail);
                }
            }
            if try_reclaim_failed_split(&shared, seg_id, gen, &detail) {
                return Ok(());
            }
            mark_segment_error(&shared, seg_id, gen, format!("连接失败: {}", detail), false);
            return Err(detail);
        }
        Err(_) => {
            if try_reclaim_failed_split(&shared, seg_id, gen, "connect timeout") {
                return Ok(());
            }
            mark_segment_error(
                &shared,
                seg_id,
                gen,
                format!("连接超时 ({}ms)", timeout_ms),
                false,
            );
            return Err("timeout".to_string());
        }
    };

    let status = resp.status();
    if !status.is_success() {
        // Automatic HTTP/2 fallback when an HTTP/1.1 initial probe is rejected with 426/505/400 or non-expired 403.
        if is_first
            && (matches!(
                status,
                StatusCode::UPGRADE_REQUIRED
                    | StatusCode::HTTP_VERSION_NOT_SUPPORTED
                    | StatusCode::BAD_REQUEST
            ) || (status == StatusCode::FORBIDDEN && !is_presigned_url_expired(&url)))
        {
            let mut st = shared.lock().unwrap();
            if st.file.is_none() && !st.http2_fallback {
                st.http2_fallback = true;
                st.request_http2_fallback = true;
                if let Some(idx) = st.find_segment_index(seg_id, gen) {
                    st.segments[idx].state = SegmentState::Error;
                    st.segments[idx].next_retry_at = Some(Instant::now());
                }
                append_log(&format!(
                    "[seg {}] HTTP/1.1 probe returned {}; scheduling HTTP/2 fallback",
                    seg_id, status
                ));
                return Err(format!("HTTP/1.1 returned {}, retrying via HTTP/2", status));
            }
        }

        let is_auth_expired = matches!(status, StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED);
        let msg = format!("HTTP 错误 {}", status);

        // Handle 403/401 on a split/retry worker (very common with 60s Cloudflare R2 / 300s GitHub S3 pre-signed URLs):
        if is_auth_expired && !is_first {
            // 1) Try refreshing a fresh signed URL from permanent `original_url` (e.g. GitHub release redirect)
            let can_refresh = {
                let mut st = shared.lock().unwrap();
                let different_origin = st.original_url != st.effective_url;
                let cooled_down = st
                    .last_url_refresh_at
                    .map(|t| t.elapsed() >= Duration::from_secs(10))
                    .unwrap_or(true);
                if different_origin && cooled_down {
                    st.last_url_refresh_at = Some(Instant::now());
                    Some(st.original_url.clone())
                } else {
                    None
                }
            };

            if let Some(orig_url) = can_refresh {
                if let Some(new_url) =
                    refresh_redirected_url(&client, &orig_url, &ua, req.referer.as_deref(), req.cookie.as_deref()).await
                {
                    let mut st = shared.lock().unwrap();
                    append_log(&format!(
                        "[seg {}] refreshed expired signed URL via original_url",
                        seg_id
                    ));
                    st.url_expires_at = parse_presigned_url_expiry(&new_url);
                    st.effective_url = new_url;
                    st.split_locked = false;
                    // Re-queue this segment immediately to retry with the fresh URL.
                    if let Some(idx) = st.find_segment_index(seg_id, gen) {
                        st.segments[idx].state = SegmentState::Error;
                        st.segments[idx].next_retry_at = Some(Instant::now());
                    }
                    return Err("refreshed signed URL".to_string());
                }
            }

            // 2) Cannot refresh (one-time signed URL like itch.io R2 X-Amz-Expires=60):
            // Lock new splits immediately AND reclaim this zero-done split back to the preceding live worker
            // so the already-open Range TCP connection finishes the tail seamlessly with zero gap!
            let reclaimed = {
                let mut st = shared.lock().unwrap();
                st.split_locked = true;
                if let Some(idx) = st.find_segment_index(seg_id, gen) {
                    if st.segments[idx].done == 0
                        && idx > 0
                        && matches!(
                            st.segments[idx - 1].state,
                            SegmentState::Downloading | SegmentState::Connecting
                        )
                    {
                        st.segments.remove(idx);
                        append_log(&format!(
                            "[seg {}] got {} after URL expiry; locked splits & reclaimed range to preceding live worker",
                            seg_id, status
                        ));
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            };
            if reclaimed {
                return Ok(());
            }
        }

        let fatal = matches!(
            status,
            StatusCode::NOT_FOUND
                | StatusCode::FORBIDDEN
                | StatusCode::UNAUTHORIZED
                | StatusCode::GONE
        ) && is_first;
        mark_segment_error(&shared, seg_id, gen, msg.clone(), fatal);
        return Err(msg);
    }

    let connect_elapsed_ms = connect_started.elapsed().as_millis() as u64;
    let resp_protocol = version_label(resp.version());
    let final_url = resp.url().to_string();
    let content_length = resp.content_length();
    let content_range_total = parse_total_from_content_range(
        resp.headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok()),
    );
    let resp_etag = resp
        .headers()
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let resp_last_mod = resp
        .headers()
        .get(LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let content_disp = resp
        .headers()
        .get(CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    // Handle initial response metadata OR validate Range 206 response for split/resumed workers.
    let file_handle: Arc<File> = {
        let mut st = shared.lock().unwrap();
        st.connect_total_ms += connect_elapsed_ms;
        st.connect_count += 1;
        if st.negotiated_protocol.is_none() || resp_protocol == "HTTP/2" {
            st.negotiated_protocol = Some(resp_protocol);
        }

        if final_url != st.effective_url {
            st.effective_url = final_url.clone();
            st.url_expires_at = parse_presigned_url_expiry(&final_url);
        }

        if is_first && st.file.is_none() {
            st.total_size = content_length;
            st.etag = resp_etag;
            st.last_modified = resp_last_mod;
            let use_ho = should_use_browser_handover(
                req.browser_handover,
                req.handover_max_bytes,
                content_length,
            );
            st.use_handover = use_ho;
            let resolved_name = req
                .filename
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| content_disp.as_deref().and_then(parse_content_disposition))
                .unwrap_or_else(|| infer_filename_from_url(&final_url));
            let safe_name = sanitize_filename(&resolved_name);
            let target_dir = if use_ho {
                req.save_dir
                    .join(".turbodl-staging")
                    .join(uuid::Uuid::new_v4().to_string()[..8].to_string())
            } else {
                req.save_dir.clone()
            };
            let final_path = unique_target_path(&target_dir, &safe_name);
            let final_filename = final_path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or(safe_name);
            let temp_path = PathBuf::from(format!("{}.turbodl", final_path.display()));

            if let Some(parent) = final_path.parent() {
                if let Err(e) = fs::create_dir_all(parent) {
                    st.fatal_error = Some(format!("创建下载目录失败: {}", e));
                    return Err(e.to_string());
                }
            }
            if let Some(total) = content_length {
                if let Err(space_err) = check_disk_space(&req.save_dir, total, 0, use_ho) {
                    st.fatal_error = Some(space_err.clone());
                    return Err(space_err);
                }
            }
            let file = match OpenOptions::new()
                .create(true)
                .truncate(true)
                .read(true)
                .write(true)
                .open(&temp_path)
            {
                Ok(f) => f,
                Err(e) => {
                    st.fatal_error = Some(format!("创建临时文件失败: {}", e));
                    return Err(e.to_string());
                }
            };
            if let Some(total) = content_length {
                let _ = file.set_len(total);
            }
            let arc_file = Arc::new(file);
            st.file = Some(arc_file.clone());
            st.temp_path = Some(temp_path);
            st.final_path = Some(final_path);
            st.filename = final_filename;

            if content_length == Some(0) {
                if let Some(idx) = st.find_segment_index(seg_id, gen) {
                    st.segments[idx].state = SegmentState::Finished;
                }
                return Ok(());
            }
            arc_file
        } else {
            // Non-first range worker: verify server actually honored Range request & file total didn't change.
            if let (Some(expected_total), Some(got_total)) = (st.total_size, content_range_total) {
                if expected_total != got_total {
                    st.fatal_error = Some(format!(
                        "远端文件总大小已变化（原 {} B，现 {} B），已中止续传防止文件损坏",
                        expected_total, got_total
                    ));
                    return Err("remote file size changed".to_string());
                }
            }
            if start_offset > 0 {
                let expected = st.total_size.map(|t| t.saturating_sub(start_offset));
                let range_rejected = status != StatusCode::PARTIAL_CONTENT
                    || match (expected, content_length) {
                        (Some(exp), Some(cl)) => cl != exp,
                        _ => false,
                    };
                if range_rejected {
                    st.supports_range = Some(false);
                    // Reclaim this zero-done segment back to the preceding segment so Segment 0 finishes seamlessly.
                    if let Some(idx) = st.find_segment_index(seg_id, gen) {
                        if st.segments[idx].done == 0 && idx > 0 {
                            st.segments.remove(idx);
                            return Ok(());
                        }
                    }
                    return Err("服务器不支持 Range 分段，已自动降级为单线程".to_string());
                } else {
                    st.supports_range = Some(true);
                }
            }
            match st.file.clone() {
                Some(f) => f,
                None => return Ok(()),
            }
        }
    };

    {
        let mut st = shared.lock().unwrap();
        if let Some(idx) = st.find_segment_index(seg_id, gen) {
            st.segments[idx].state = SegmentState::Downloading;
        }
    }

    let mut stream = resp.bytes_stream();
    let mut last_recv = Instant::now();

    loop {
        if *ctrl_rx.borrow() != ControlSignal::Run {
            return Ok(());
        }

        // Check if this segment was already completed or overtaken, and read current split_locked status.
        let is_locked = {
            let st = shared.lock().unwrap();
            let idx = match st.find_segment_index(seg_id, gen) {
                Some(i) => i,
                None => return Ok(()),
            };
            if st.total_size.is_some() && st.segment_undone(idx) == 0 {
                return Ok(());
            }
            st.split_locked
        };

        // When URL is expired/split-locked, protect irreplaceable live TCP connections with a generous 30s read timeout.
        let read_timeout_ms = if is_locked {
            LOCKED_CHUNK_READ_TIMEOUT_MS
        } else {
            CHUNK_READ_TIMEOUT_MS
        };
        let chunk_res =
            tokio::time::timeout(Duration::from_millis(read_timeout_ms), stream.next()).await;

        let chunk = match chunk_res {
            Ok(Some(Ok(bytes))) => bytes,
            Ok(Some(Err(e))) => {
                let detail = format_error_chain(&e);
                mark_segment_error(&shared, seg_id, gen, format!("流读取错误: {}", detail), false);
                return Err(detail);
            }
            Ok(None) => {
                // Stream reached EOF
                let mut st = shared.lock().unwrap();
                if st.total_size.is_none() {
                    st.unknown_size_done = true;
                    if let Some(idx) = st.find_segment_index(seg_id, gen) {
                        st.segments[idx].state = SegmentState::Finished;
                    }
                    return Ok(());
                }
                if let Some(idx) = st.find_segment_index(seg_id, gen) {
                    if st.segment_undone(idx) == 0 {
                        st.segments[idx].state = SegmentState::Finished;
                        return Ok(());
                    } else {
                        st.segments[idx].state = SegmentState::Error;
                        st.segments[idx].fail_count += 1;
                        st.consecutive_failures += 1;
                        st.last_error = Some("连接提前 EOF，等待接力续传".to_string());
                        return Err("连接提前 EOF，等待接力续传".to_string());
                    }
                }
                return Ok(());
            }
            Err(_) => {
                mark_segment_error(&shared, seg_id, gen, "读取数据超时 (6s 无响应)".to_string(), false);
                return Err("read timeout".to_string());
            }
        };

        if chunk.is_empty() {
            continue;
        }

        limiter.acquire(chunk.len()).await;

        // PCL2 slow-connection circuit breaker: >1500ms and throughput < 1 KB/s (elapsed_ms > bytes).
        let elapsed_ms = last_recv.elapsed().as_millis() as u64;
        last_recv = Instant::now();

        let write_plan = {
            let mut st = shared.lock().unwrap();
            st.consecutive_failures = 0;
            let idx = match st.find_segment_index(seg_id, gen) {
                Some(i) => i,
                None => return Ok(()),
            };
            let undone = st.segment_undone(idx);
            if undone == 0 {
                st.segments[idx].state = SegmentState::Finished;
                return Ok(());
            }
            let take = (chunk.len() as u64).min(undone) as usize;
            let offset = st.segments[idx].start + st.segments[idx].done;
            let will_finish = st.total_size.is_some() && (take as u64) >= undone;
            (offset, take, will_finish)
        };

        let (offset, take, will_finish) = write_plan;
        if let Err(e) = write_all_at(&file_handle, &chunk[..take], offset) {
            let mut st = shared.lock().unwrap();
            st.fatal_error = Some(format!("写入磁盘失败: {}", e));
            return Err(e.to_string());
        }

        {
            let mut st = shared.lock().unwrap();
            if let Some(idx) = st.find_segment_index(seg_id, gen) {
                st.segments[idx].done += take as u64;
                st.segments[idx].fail_count = 0;
                st.downloaded += take as u64;
                if will_finish || (st.total_size.is_some() && st.segment_undone(idx) == 0) {
                    st.segments[idx].state = SegmentState::Finished;
                    return Ok(());
                }
            } else {
                return Ok(());
            }
        }

        // Trigger slow-stream circuit breaker AFTER persisting the already-received bytes so nothing is wasted!
        // Skip aggressive slow-stream disconnects when split_locked (URL expired -> reconnecting would fail with 403!).
        if !is_locked && elapsed_ms > SLOW_CIRCUIT_MIN_MS && elapsed_ms > take as u64 {
            mark_segment_error(
                &shared,
                seg_id,
                gen,
                format!("慢速熔断 ({} B / {} ms)", take, elapsed_ms),
                false,
            );
            return Err("slow stream circuit breaker".to_string());
        }
    }
}

/// Probe permanent `original_url` (e.g. GitHub release link) to obtain a freshly signed 302 CDN URL.
async fn refresh_redirected_url(
    client: &Client,
    original_url: &str,
    ua: &str,
    referer: Option<&str>,
    cookie: Option<&str>,
) -> Option<String> {
    let mut headers = HeaderMap::new();
    if let Ok(v) = HeaderValue::from_str(ua) {
        headers.insert(USER_AGENT, v);
    }
    if let Some(r) = referer.filter(|s| !s.trim().is_empty()) {
        if let Ok(v) = HeaderValue::from_str(r.trim()) {
            headers.insert(REFERER, v);
        }
    }
    if let Some(c) = cookie.filter(|s| !s.trim().is_empty()) {
        if let Ok(v) = HeaderValue::from_str(c.trim()) {
            headers.insert(COOKIE, v);
        }
    }
    headers.insert(RANGE, HeaderValue::from_static("bytes=0-0"));

    let resp = tokio::time::timeout(
        Duration::from_secs(10),
        client.get(original_url).headers(headers).send(),
    )
    .await
    .ok()?
    .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let refreshed = resp.url().to_string();
    if refreshed != original_url {
        Some(refreshed)
    } else {
        None
    }
}

/// Parse expiration Instant from common cloud pre-signed URLs:
/// - AWS S3 / Cloudflare R2 / MinIO: `X-Amz-Date=YYYYMMDDTHHMMSSZ` + `X-Amz-Expires=<secs>`
/// - Azure Blob SAS (GitHub release-assets): `se=YYYY-MM-DDTHH:MM:SSZ`
/// - S3v2 / Aliyun OSS / Qiniu: `Expires=<unix_ts>` or `e=<unix_ts>`
fn parse_presigned_url_expiry(url: &str) -> Option<Instant> {
    let query = url.split('?').nth(1)?;
    let query = query.split('#').next().unwrap_or(query);

    let mut amz_date: Option<String> = None;
    let mut amz_expires: Option<u64> = None;
    let mut unix_expires: Option<u64> = None;
    let mut azure_se: Option<String> = None;

    for pair in query.split('&') {
        let (k, v) = pair.split_once('=')?;
        let key = k.to_ascii_lowercase();
        let val = percent_decode(v);
        match key.as_str() {
            "x-amz-date" => amz_date = Some(val),
            "x-amz-expires" => amz_expires = val.parse::<u64>().ok(),
            "expires" | "e" => {
                if let Ok(ts) = val.parse::<u64>() {
                    if ts > 1_600_000_000 {
                        unix_expires = Some(ts);
                    }
                }
            }
            "se" => azure_se = Some(val),
            _ => {}
        }
    }

    let expire_unix: u64 = if let (Some(d), Some(ttl)) = (amz_date, amz_expires) {
        parse_compact_iso8601_utc(&d)?.saturating_add(ttl)
    } else if let Some(se) = azure_se {
        parse_extended_iso8601_utc(&se)?
    } else if let Some(ts) = unix_expires {
        ts
    } else {
        return None;
    };

    let now_unix = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    let remaining = expire_unix.saturating_sub(now_unix);
    Some(Instant::now() + Duration::from_secs(remaining))
}

fn parse_compact_iso8601_utc(s: &str) -> Option<u64> {
    // Format: YYYYMMDDTHHMMSSZ (16 chars)
    let b = s.as_bytes();
    if b.len() < 15 || b[8] != b'T' {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    let month: u32 = s[4..6].parse().ok()?;
    let day: u32 = s[6..8].parse().ok()?;
    let hour: u32 = s[9..11].parse().ok()?;
    let min: u32 = s[11..13].parse().ok()?;
    let sec: u32 = s[13..15].parse().ok()?;
    ymd_hms_to_unix(year, month, day, hour, min, sec)
}

fn parse_extended_iso8601_utc(s: &str) -> Option<u64> {
    // Format: YYYY-MM-DDTHH:MM:SSZ (at least 19 chars)
    if s.len() < 19 {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    let month: u32 = s[5..7].parse().ok()?;
    let day: u32 = s[8..10].parse().ok()?;
    let hour: u32 = s[11..13].parse().ok()?;
    let min: u32 = s[14..16].parse().ok()?;
    let sec: u32 = s[17..19].parse().ok()?;
    ymd_hms_to_unix(year, month, day, hour, min, sec)
}

fn ymd_hms_to_unix(year: i64, month: u32, day: u32, hour: u32, min: u32, sec: u32) -> Option<u64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 59 {
        return None;
    }
    // Howard Hinnant's civil-from-days inverse algorithm (days since 1970-01-01)
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + (day as u64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + (doe as i64) - 719468;
    if days < 0 {
        return None;
    }
    Some((days as u64) * 86400 + (hour as u64) * 3600 + (min as u64) * 60 + (sec as u64))
}

fn format_error_chain(err: &dyn std::error::Error) -> String {
    let mut parts = vec![err.to_string()];
    let mut cur = err.source();
    while let Some(src) = cur {
        let s = src.to_string();
        if !parts.last().map(|p| p == &s).unwrap_or(false) {
            parts.push(s);
        }
        cur = src.source();
    }
    parts.join(" -> ")
}

/// If a speculative split (done == 0, idx > 0) fails connect/TLS handshake repeatedly (>= 2 times)
/// while the preceding worker is still actively downloading, reclaim its range back to the live worker
/// and apply a brief split cooldown instead of letting one bad TLS handshake abort the entire download.
fn try_reclaim_failed_split(
    shared: &Arc<Mutex<SharedTask>>,
    seg_id: usize,
    gen: u64,
    reason: &str,
) -> bool {
    let mut st = shared.lock().unwrap();
    let idx = match st.find_segment_index(seg_id, gen) {
        Some(i) => i,
        None => return false,
    };
    if idx > 0
        && st.segments[idx].done == 0
        && st.segments[idx].fail_count >= 1
        && matches!(
            st.segments[idx - 1].state,
            SegmentState::Downloading | SegmentState::Connecting
        )
    {
        st.segments.remove(idx);
        st.split_cooldown_until = Some(Instant::now() + Duration::from_secs(3));
        append_log(&format!(
            "[seg {}] reclaimed zero-done split after connect/TLS failure ({}) back to preceding live worker",
            seg_id, reason
        ));
        return true;
    }
    false
}

fn mark_segment_error(
    shared: &Arc<Mutex<SharedTask>>,
    seg_id: usize,
    gen: u64,
    reason: String,
    fatal: bool,
) {
    append_log(&format!("[seg {}] error (fatal={}): {}", seg_id, fatal, reason));
    let mut st = shared.lock().unwrap();
    st.last_error = Some(reason.clone());
    if fatal {
        st.fatal_error = Some(reason);
    }
    st.consecutive_failures += 1;
    st.total_failures += 1;
    if let Some(idx) = st.find_segment_index(seg_id, gen) {
        if st.segments[idx].state != SegmentState::Finished {
            st.segments[idx].state = SegmentState::Error;
            st.segments[idx].fail_count += 1;
            let shift = st.segments[idx].fail_count.saturating_sub(1).min(4);
            let backoff_ms = (500u64 << shift).min(5_000);
            st.segments[idx].next_retry_at = Some(Instant::now() + Duration::from_millis(backoff_ms));
        }
    }
}

fn append_log(line: &str) {
    use std::io::Write;
    let dir = dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".turbo-dl");
    let _ = fs::create_dir_all(&dir);
    let path = dir.join("engine.log");
    // Simple log rotation if > 2 MiB
    if let Ok(meta) = fs::metadata(&path) {
        if meta.len() > 2 * 1024 * 1024 {
            let _ = fs::remove_file(&path);
        }
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let _ = writeln!(f, "[{}] {}", ts, line);
    }
}

fn cleanup_temp_file(shared: &Arc<Mutex<SharedTask>>) {
    let temp = {
        let mut st = shared.lock().unwrap();
        st.file = None;
        st.temp_path.clone()
    };
    if let Some(p) = temp {
        let _ = fs::remove_file(p);
    }
}

fn finalize_file(tmp: &Path, fin: &Path) -> Result<PathBuf, String> {
    if fin.exists() {
        let _ = fs::remove_file(fin);
    }
    let mut last_err = None;
    for attempt in 0..8 {
        match fs::rename(tmp, fin) {
            Ok(()) => return Ok(fin.to_path_buf()),
            Err(e) => {
                last_err = Some(e);
                if attempt < 7 {
                    std::thread::sleep(Duration::from_millis(80));
                }
            }
        }
    }
    Err(format!(
        "重命名最终文件失败: {}",
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "unknown error".to_string())
    ))
}

#[cfg(windows)]
fn write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = file.seek_write(buf, offset)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "failed to write whole buffer",
            ));
        }
        buf = &buf[n..];
        offset += n as u64;
    }
    Ok(())
}

#[cfg(unix)]
fn write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    while !buf.is_empty() {
        let n = file.write_at(buf, offset)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "failed to write whole buffer",
            ));
        }
        buf = &buf[n..];
        offset += n as u64;
    }
    Ok(())
}

fn weighted_speed(samples: &VecDeque<u64>) -> u64 {
    if samples.is_empty() {
        return 0;
    }
    let mut num: u128 = 0;
    let mut den: u128 = 0;
    let mut weight = samples.len() as u128;
    for &s in samples {
        num += (s as u128) * weight;
        den += weight;
        weight = weight.saturating_sub(1);
    }
    if den == 0 {
        0
    } else {
        (num / den) as u64
    }
}

pub fn infer_filename_from_url(url: &str) -> String {
    let without_query = url.split('?').next().unwrap_or(url);
    let without_frag = without_query.split('#').next().unwrap_or(without_query);
    let last_seg = without_frag
        .rsplit('/')
        .find(|s| !s.is_empty())
        .unwrap_or("download.bin");
    let decoded = percent_decode(last_seg);
    let cleaned = sanitize_filename(&decoded);
    if cleaned.is_empty() {
        "download.bin".to_string()
    } else {
        cleaned
    }
}

fn parse_content_disposition(header: &str) -> Option<String> {
    // Support filename*=UTF-8''... and filename="..."
    for part in header.split(';') {
        let trimmed = part.trim();
        let lower = trimmed.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("filename*=") {
            let orig_rest = &trimmed[trimmed.len() - rest.len()..];
            let val = orig_rest
                .split("''")
                .nth(1)
                .unwrap_or(orig_rest)
                .trim_matches('"');
            let decoded = percent_decode(val);
            if !decoded.trim().is_empty() {
                return Some(decoded);
            }
        }
    }
    for part in header.split(';') {
        let trimmed = part.trim();
        let lower = trimmed.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("filename=") {
            let orig_rest = &trimmed[trimmed.len() - rest.len()..];
            let val = orig_rest.trim().trim_matches('"');
            if !val.is_empty() {
                return Some(percent_decode(val));
            }
        }
    }
    None
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (from_hex(bytes[i + 1]), from_hex(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn from_hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            _ => c,
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.');
    if trimmed.is_empty() {
        "download.bin".to_string()
    } else {
        trimmed.to_string()
    }
}

pub(crate) fn unique_target_path(dir: &Path, filename: &str) -> PathBuf {
    let base = dir.join(filename);
    if !base.exists() && !PathBuf::from(format!("{}.turbodl", base.display())).exists() {
        return base;
    }
    let stem = Path::new(filename)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("download");
    let ext = Path::new(filename).extension().and_then(|s| s.to_str());
    for i in 1..=9999 {
        let candidate_name = match ext {
            Some(e) => format!("{} ({}).{}", stem, i, e),
            None => format!("{} ({})", stem, i),
        };
        let candidate = dir.join(candidate_name);
        if !candidate.exists()
            && !PathBuf::from(format!("{}.turbodl", candidate.display())).exists()
        {
            return candidate;
        }
    }
    dir.join(format!("{}_{}", uuid::Uuid::new_v4(), filename))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::extract::State;
    use axum::http::{header, HeaderMap, StatusCode};
    use axum::response::{IntoResponse, Redirect, Response};
    use axum::routing::get;
    use axum::Router;
    use std::sync::Arc;
    use tokio::net::TcpListener;

    async fn redirect_handler() -> impl IntoResponse {
        Redirect::temporary("/cdn/payload.bin")
    }

    async fn payload_handler(State(data): State<Arc<Vec<u8>>>, headers: HeaderMap) -> Response {
        let total = data.len();
        let (start, status) = if let Some(range_hdr) = headers.get(header::RANGE) {
            let s = range_hdr.to_str().unwrap_or("");
            let start = s
                .strip_prefix("bytes=")
                .and_then(|r| r.split('-').next())
                .and_then(|n| n.parse::<usize>().ok())
                .unwrap_or(0)
                .min(total);
            (start, StatusCode::PARTIAL_CONTENT)
        } else {
            (0, StatusCode::OK)
        };

        let slice = data[start..].to_vec();
        let len = slice.len();
        // Throttle streaming slightly in chunks so the 50ms scheduler definitely exercises multi-thread 40% splitting.
        let chunk_stream = futures_util::stream::unfold((slice, 0usize), |(buf, pos)| async move {
            if pos >= buf.len() {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(8)).await;
            let end = (pos + 32 * 1024).min(buf.len());
            let chunk = bytes_chunk(&buf[pos..end]);
            Some((Ok::<_, std::io::Error>(chunk), (buf, end)))
        });

        let mut builder = Response::builder()
            .status(status)
            .header(header::CONTENT_LENGTH, len.to_string())
            .header(header::ACCEPT_RANGES, "bytes");
        if status == StatusCode::PARTIAL_CONTENT {
            builder = builder.header(
                header::CONTENT_RANGE,
                format!("bytes {}-{}/{}", start, total - 1, total),
            );
        }
        builder.body(Body::from_stream(chunk_stream)).unwrap()
    }

    fn bytes_chunk(slice: &[u8]) -> axum::body::Bytes {
        axum::body::Bytes::copy_from_slice(slice)
    }

    #[tokio::test]
    async fn test_redirect_and_multithread_work_stealing() {
        // 2 MiB deterministic test payload
        let payload: Vec<u8> = (0..(2 * 1024 * 1024))
            .map(|i| ((i * 31 + 17) % 251) as u8)
            .collect();
        let expected = payload.clone();

        let app = Router::new()
            .route("/releases/download/v1/payload.bin", get(redirect_handler))
            .route("/cdn/payload.bin", get(payload_handler))
            .with_state(Arc::new(payload));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let tmp_dir = std::env::temp_dir().join(format!("turbo_dl_test_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&tmp_dir).unwrap();

        let url = format!("http://{}/releases/download/v1/payload.bin", addr);
        let req = DownloadRequest {
            url: url.clone(),
            original_url: None,
            filename: Some("test_out.bin".to_string()),
            save_dir: tmp_dir.clone(),
            max_threads: 8,
            user_agent: None,
            referer: None,
            cookie: None,
            speed_limit_bps: 0,
            browser_handover: false,
            handover_max_bytes: DEFAULT_HANDOVER_MAX_BYTES,
        };
        let mut cfg = AppConfig::default();
        cfg.proxy_mode = "none".to_string();

        let snapshot = Arc::new(Mutex::new(ProgressSnapshot::new("test-1".to_string(), &req)));
        let (_tx, rx) = watch::channel(ControlSignal::Run);

        let outcome = run_download("test-1".to_string(), req, cfg, snapshot.clone(), rx, None)
            .await
            .expect("download should succeed");
        let out_path = match outcome {
            DownloadOutcome::Completed { path, .. } => path,
            DownloadOutcome::Paused(_) => panic!("unexpected pause"),
        };

        let downloaded = fs::read(&out_path).unwrap();
        assert_eq!(downloaded.len(), expected.len());
        assert_eq!(downloaded, expected, "downloaded bytes must match 100%");

        let snap = snapshot.lock().unwrap().clone();
        assert_eq!(snap.status, TaskStatus::Finished);
        assert!(
            snap.effective_url.ends_with("/cdn/payload.bin"),
            "effective_url should cache 302 target, got {}",
            snap.effective_url
        );
        assert!(
            snap.segments.len() > 1,
            "should split into multiple segments via 40% work-stealing, got {}",
            snap.segments.len()
        );

        server_handle.abort();
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn test_expiring_signed_url_403_reclaim_and_complete() {
        // Reproduces Cloudflare R2 / itch.io X-Amz-Expires=60:
        // Initial requests succeed; after 220ms EVERY new request returns 403 Forbidden,
        // while already-open connections keep streaming to EOF.
        let payload: Vec<u8> = (0..(1536 * 1024))
            .map(|i| ((i * 19 + 5) % 251) as u8)
            .collect();
        let expected = payload.clone();
        let started = Instant::now();

        let state = Arc::new((payload, started));
        let handler = |State(st): State<Arc<(Vec<u8>, Instant)>>, headers: HeaderMap| async move {
            let (ref data, t0) = *st;
            if t0.elapsed() > Duration::from_millis(220) {
                return (StatusCode::FORBIDDEN, "Signature Expired").into_response();
            }
            let total = data.len();
            let (start, status) = if let Some(range_hdr) = headers.get(header::RANGE) {
                let s = range_hdr.to_str().unwrap_or("");
                let start = s
                    .strip_prefix("bytes=")
                    .and_then(|r| r.split('-').next())
                    .and_then(|n| n.parse::<usize>().ok())
                    .unwrap_or(0)
                    .min(total);
                (start, StatusCode::PARTIAL_CONTENT)
            } else {
                (0, StatusCode::OK)
            };
            let slice = data[start..].to_vec();
            let len = slice.len();
            let chunk_stream = futures_util::stream::unfold((slice, 0usize), |(buf, pos)| async move {
                if pos >= buf.len() {
                    return None;
                }
                tokio::time::sleep(Duration::from_millis(12)).await;
                let end = (pos + 24 * 1024).min(buf.len());
                let chunk = bytes_chunk(&buf[pos..end]);
                Some((Ok::<_, std::io::Error>(chunk), (buf, end)))
            });
            let mut builder = Response::builder()
                .status(status)
                .header(header::CONTENT_LENGTH, len.to_string())
                .header(header::ACCEPT_RANGES, "bytes");
            if status == StatusCode::PARTIAL_CONTENT {
                builder = builder.header(
                    header::CONTENT_RANGE,
                    format!("bytes {}-{}/{}", start, total - 1, total),
                );
            }
            builder.body(Body::from_stream(chunk_stream)).unwrap()
        };

        let app = Router::new()
            .route("/signed/big.zip", get(handler))
            .with_state(state);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let tmp_dir = std::env::temp_dir().join(format!("turbo_dl_403_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&tmp_dir).unwrap();

        let req = DownloadRequest {
            url: format!("http://{}/signed/big.zip", addr),
            original_url: None,
            filename: Some("big.zip".to_string()),
            save_dir: tmp_dir.clone(),
            max_threads: 8,
            user_agent: None,
            referer: None,
            cookie: None,
            speed_limit_bps: 0,
            browser_handover: false,
            handover_max_bytes: DEFAULT_HANDOVER_MAX_BYTES,
        };
        let mut cfg = AppConfig::default();
        cfg.proxy_mode = "none".to_string();
        let snapshot = Arc::new(Mutex::new(ProgressSnapshot::new("test-403".to_string(), &req)));
        let (_tx, rx) = watch::channel(ControlSignal::Run);

        let outcome = run_download("test-403".to_string(), req, cfg, snapshot.clone(), rx, None)
            .await
            .expect("download must survive 403 on late splits via reclaim and finish 100%");
        let out_path = match outcome {
            DownloadOutcome::Completed { path, .. } => path,
            DownloadOutcome::Paused(_) => panic!("unexpected pause"),
        };
        let downloaded = fs::read(&out_path).unwrap();
        assert_eq!(downloaded, expected);
        assert_eq!(snapshot.lock().unwrap().status, TaskStatus::Finished);

        server_handle.abort();
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_parse_presigned_url_expiry() {
        let now_unix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        let future_ts = now_unix + 120;
        let url_oss = format!("https://cdn.example.com/a.zip?Expires={}&Signature=abc", future_ts);
        let exp = parse_presigned_url_expiry(&url_oss).expect("should parse unix Expires");
        let rem = exp.saturating_duration_since(Instant::now()).as_secs();
        assert!((110..=125).contains(&rem), "unexpected remaining secs: {}", rem);

        // Verify compact ISO8601 date math (1970-01-02T00:00:00Z = 86400)
        assert_eq!(parse_compact_iso8601_utc("19700102T000000Z"), Some(86400));
        assert_eq!(parse_extended_iso8601_utc("1970-01-02T00:00:00Z"), Some(86400));
    }

    #[tokio::test]
    async fn test_pause_and_resume_preserves_bytes() {
        let payload: Vec<u8> = (0..(1024 * 1024))
            .map(|i| ((i * 13 + 3) % 251) as u8)
            .collect();
        let expected = payload.clone();

        let app = Router::new()
            .route("/cdn/payload.bin", get(payload_handler))
            .with_state(Arc::new(payload));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let tmp_dir = std::env::temp_dir().join(format!("turbo_dl_pause_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&tmp_dir).unwrap();

        let req = DownloadRequest {
            url: format!("http://{}/cdn/payload.bin", addr),
            original_url: None,
            filename: Some("pausable.bin".to_string()),
            save_dir: tmp_dir.clone(),
            max_threads: 4,
            user_agent: None,
            referer: None,
            cookie: None,
            speed_limit_bps: 0,
            browser_handover: false,
            handover_max_bytes: DEFAULT_HANDOVER_MAX_BYTES,
        };
        let mut cfg = AppConfig::default();
        cfg.proxy_mode = "none".to_string();
        let snapshot = Arc::new(Mutex::new(ProgressSnapshot::new("test-pause".to_string(), &req)));

        // Phase 1: Download briefly then Pause
        let (tx1, rx1) = watch::channel(ControlSignal::Run);
        let tx_pause = tx1.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(180)).await;
            let _ = tx_pause.send(ControlSignal::Pause);
        });
        let outcome1 = run_download("test-pause".to_string(), req.clone(), cfg.clone(), snapshot.clone(), rx1, None)
            .await
            .expect("pause should return checkpoint cleanly");
        let mut cp = match outcome1 {
            DownloadOutcome::Paused(c) => c,
            DownloadOutcome::Completed { .. } => panic!("expected pause before completion"),
        };
        assert!(cp.downloaded > 0, "should have downloaded some bytes before pausing");
        assert!(cp.temp_path.is_file(), "temp file must remain on disk while paused");
        assert_eq!(snapshot.lock().unwrap().status, TaskStatus::Paused);

        // Simulate reboot crash-recovery rollback (64 KiB) + JSON serde round-trip
        let json = serde_json::to_string(&cp).unwrap();
        cp = serde_json::from_str(&json).unwrap();
        apply_crash_rollback(&mut cp);

        // Phase 2: Resume from checkpoint and verify 100% byte-exact completion
        let (_tx2, rx2) = watch::channel(ControlSignal::Run);
        let outcome2 = run_download("test-pause".to_string(), req, cfg, snapshot.clone(), rx2, Some(cp))
            .await
            .expect("resume should finish cleanly");
        let out_path = match outcome2 {
            DownloadOutcome::Completed { path, .. } => path,
            DownloadOutcome::Paused(_) => panic!("expected completion on resume"),
        };
        assert_eq!(fs::read(&out_path).unwrap(), expected);
        assert_eq!(snapshot.lock().unwrap().status, TaskStatus::Finished);
        delete_checkpoint_disk("test-pause");

        server_handle.abort();
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_handover_1gb_cutoff() {
        let one_gib = DEFAULT_HANDOVER_MAX_BYTES;
        assert!(should_use_browser_handover(true, one_gib, Some(one_gib)));
        assert!(!should_use_browser_handover(true, one_gib, Some(one_gib + 1)));
        assert!(should_use_browser_handover(true, 0, Some(5 * one_gib)));
        assert!(!should_use_browser_handover(false, one_gib, Some(1024)));
    }

    #[test]
    fn test_disk_space_precheck() {
        let gib = 1024 * 1024 * 1024u64;
        // Direct write: 5 GiB free is enough for 4 GiB file + 16 MiB buffer
        assert!(check_disk_space_against(5 * gib, 4 * gib, 0, false).is_ok());
        // Direct write: 3 GiB free is NOT enough for 4 GiB file
        let err = check_disk_space_against(3 * gib, 4 * gib, 0, false).unwrap_err();
        assert!(err.contains("磁盘剩余空间不足"));
        // Handover requires 2x file size + buffer: 1.5 GiB free fails for 1 GiB file, succeeds for 500 MiB
        assert!(check_disk_space_against(1500 * 1024 * 1024, gib, 0, true).is_err());
        assert!(check_disk_space_against(1500 * 1024 * 1024, 500 * 1024 * 1024, 0, true).is_ok());
        // Live Windows disk check returns Some(>0) on temp_dir
        #[cfg(windows)]
        {
            let avail = available_disk_space(&std::env::temp_dir());
            assert!(avail.unwrap_or(0) > 0);
        }
    }

    #[tokio::test]
    async fn test_http2_fallback_on_426_upgrade_required() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let payload = Arc::new(vec![0x5Au8; 64 * 1024]);
        let payload_clone = payload.clone();

        // First request (HTTP/1.1 probe) returns 426 Upgrade Required; second request (fallback client) succeeds.
        let app = Router::new().route(
            "/h2only.bin",
            get(move || {
                let h = hits_clone.clone();
                let data = payload_clone.clone();
                async move {
                    let n = h.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        (StatusCode::UPGRADE_REQUIRED, "HTTP/2 required").into_response()
                    } else {
                        (
                            StatusCode::OK,
                            [(axum::http::header::CONTENT_LENGTH, data.len().to_string())],
                            data.as_ref().clone(),
                        )
                            .into_response()
                    }
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let tmp_dir = std::env::temp_dir().join(format!("turbo_dl_h2_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&tmp_dir).unwrap();
        let req = DownloadRequest {
            url: format!("http://{}/h2only.bin", addr),
            original_url: None,
            filename: Some("h2only.bin".to_string()),
            save_dir: tmp_dir.clone(),
            max_threads: 2,
            user_agent: None,
            referer: None,
            cookie: None,
            speed_limit_bps: 0,
            browser_handover: false,
            handover_max_bytes: 0,
        };
        let mut cfg = AppConfig::default();
        cfg.proxy_mode = "none".to_string();
        let snapshot = Arc::new(Mutex::new(ProgressSnapshot::new("test-h2".to_string(), &req)));
        let (_tx, rx) = watch::channel(ControlSignal::Run);
        let outcome = run_download("test-h2".to_string(), req, cfg, snapshot.clone(), rx, None)
            .await
            .expect("HTTP/2 fallback should recover from 426 Upgrade Required");
        let out_path = match outcome {
            DownloadOutcome::Completed { path, .. } => path,
            DownloadOutcome::Paused(_) => panic!("unexpected pause"),
        };
        assert!(hits.load(Ordering::SeqCst) >= 2);
        assert_eq!(fs::read(&out_path).unwrap(), *payload);
        assert!(snapshot.lock().unwrap().protocol.is_some());

        srv.abort();
        let _ = fs::remove_dir_all(&tmp_dir);
    }
}
