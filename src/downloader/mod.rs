pub(crate) mod budget;
mod client;
mod dash;
mod dns;
mod dual;
pub(crate) mod flow;
mod hls;
mod io_writer;
pub(crate) mod media;
mod mp4mux;
mod ramp;
mod storage;
#[cfg(test)]
mod tests;
mod types;
mod worker;

pub use client::{
    build_http_client, is_presigned_url_expired, probe_replacement_url,
    should_use_browser_handover, ReplacementCheck,
};
pub use dash::{inspect_dash_mpd, is_dash_url, run_dash_download};
pub use hls::{inspect_hls_playlist, is_hls_url, run_hls_download};
pub use storage::{
    apply_crash_rollback, check_disk_space, checkpoint_file_path, checkpoints_dir,
    delete_checkpoint_disk, infer_filename_from_url, sanitize_filename, save_checkpoint_disk,
};
pub(crate) use storage::{deliver_staged, unique_target_path};
pub use types::{
    ControlSignal, DownloadOutcome, DownloadRequest, ProgressSnapshot, ResumeCheckpoint,
    ManifestKind, SegmentState, TaskStatus,
};

use crate::config::AppConfig;
use crate::security::lock_or_recover;
use client::{parse_presigned_url_expiry, strip_sensitive_headers};
use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use storage::{append_log, cleanup_temp_file, finalize_file, weighted_speed};
use tokio::sync::watch;
use types::{MirrorSlot, Segment, SharedTask, SpeedLimiter};
use worker::spawn_worker;

/// PCL2 ModNet minimum split chunk size (256 KiB).
pub const MIN_SPLIT_SIZE: u64 = 256 * 1024;
/// Base connect/header timeout (6s) and max adaptive timeout (25s), matching PCL2 ModNet.
pub(super) const BASE_CONNECT_TIMEOUT_MS: u64 = 6_000;
pub(super) const MAX_CONNECT_TIMEOUT_MS: u64 = 25_000;
/// Chunk read stall timeout (6s normal, 30s when URL expired/split-locked) & slow-stream circuit breaker.
pub(super) const CHUNK_READ_TIMEOUT_MS: u64 = 6_000;
pub(super) const LOCKED_CHUNK_READ_TIMEOUT_MS: u64 = 30_000;
pub(super) const SLOW_CIRCUIT_MIN_MS: u64 = 1_500;
/// Stop creating new splits 8 seconds before a known pre-signed URL expiry.
const EXPIRY_SPLIT_MARGIN_SECS: u64 = 8;
/// Per-segment max retry count & initial probe max retries (prevents infinite tight retry storms).
const MAX_SEGMENT_RETRIES: u32 = 10;
const MAX_INITIAL_PROBE_FAILS: usize = 8;
// Full requests can be expensive. This counter must survive successful writes.
const MAX_FULL_RESTARTS: u32 = 2;

/// Default handover size threshold: 1 GiB (files > 1 GiB write directly to target dir when enabled).
pub const DEFAULT_HANDOVER_MAX_BYTES: u64 = 1024 * 1024 * 1024;
/// Crash-recovery rollback window per incomplete segment (64 KiB) to guard against unflushed OS page cache.
pub(super) const CRASH_ROLLBACK_BYTES: u64 = 64 * 1024;

pub async fn run_download(
    task_id: String,
    req: DownloadRequest,
    cfg: AppConfig,
    snapshot_lock: Arc<Mutex<ProgressSnapshot>>,
    ctrl_rx: watch::Receiver<ControlSignal>,
    resume_from: Option<ResumeCheckpoint>,
) -> Result<DownloadOutcome, String> {
    if let Some(audio_url) = req
        .audio_url
        .clone()
        .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
    {
        return dual::run_dual_av_download(task_id, req, audio_url, cfg, snapshot_lock, ctrl_rx)
            .await;
    }
    match req.stream_format() {
        Some(ManifestKind::Dash) => {
            return run_dash_download(task_id, req, cfg, snapshot_lock, ctrl_rx).await;
        }
        Some(ManifestKind::Hls) => {
            return run_hls_download(task_id, req, cfg, snapshot_lock, ctrl_rx).await;
        }
        None => {}
    }
    if !req.mirrors.is_empty() && resume_from.is_none() {
        let mut sources = vec![req.url.clone()];
        for url in &req.mirrors {
            if !sources.contains(url) {
                sources.push(url.clone());
            }
        }
        let ranked = crate::mirrors::rank_detailed(&cfg, sources).await?;
        let mut last = String::from("没有可用的下载地址");
        let stripe_peers = crate::mirrors::select_stripe_peers(&ranked, req.sha256.is_some());
        if stripe_peers.len() >= 2 && *ctrl_rx.borrow() == ControlSignal::Run {
            let mut next = req.clone();
            next.url = stripe_peers[0].url.clone();
            next.mirrors.clear();
            {
                let mut snap = lock_or_recover(&snapshot_lock);
                snap.status = TaskStatus::Running;
                snap.error = None;
                snap.downloaded = 0;
            }
            match run_http_download_with_mirrors(
                task_id.clone(),
                next,
                cfg.clone(),
                snapshot_lock.clone(),
                ctrl_rx.clone(),
                None,
                stripe_peers,
            )
            .await
            {
                Err(e) if !lock_or_recover(&snapshot_lock).resumable => last = e,
                result => return result,
            }
        }
        for cand in ranked {
            let url = cand.url;
            if *ctrl_rx.borrow() != ControlSignal::Run {
                return run_http_download(task_id, req, cfg, snapshot_lock, ctrl_rx, None).await;
            }
            let mut next = req.clone();
            next.url = url;
            next.mirrors.clear();
            {
                let mut snap = lock_or_recover(&snapshot_lock);
                snap.status = TaskStatus::Running;
                snap.error = None;
                snap.downloaded = 0;
            }
            match run_http_download(
                task_id.clone(),
                next,
                cfg.clone(),
                snapshot_lock.clone(),
                ctrl_rx.clone(),
                None,
            )
            .await
            {
                Err(e) if !lock_or_recover(&snapshot_lock).resumable => last = e,
                result => return result,
            }
        }
        return Err(last);
    }
    run_http_download(task_id, req, cfg, snapshot_lock, ctrl_rx, resume_from).await
}

pub(crate) async fn run_http_download_with_mirrors(
    task_id: String,
    req: DownloadRequest,
    cfg: AppConfig,
    snapshot_lock: Arc<Mutex<ProgressSnapshot>>,
    ctrl_rx: watch::Receiver<ControlSignal>,
    resume_from: Option<ResumeCheckpoint>,
    mirror_peers: Vec<crate::mirrors::MirrorCandidate>,
) -> Result<DownloadOutcome, String> {
    run_http_download_inner(task_id, req, cfg, snapshot_lock, ctrl_rx, resume_from, mirror_peers)
        .await
}

pub(super) async fn run_http_download(
    task_id: String,
    req: DownloadRequest,
    cfg: AppConfig,
    snapshot_lock: Arc<Mutex<ProgressSnapshot>>,
    ctrl_rx: watch::Receiver<ControlSignal>,
    resume_from: Option<ResumeCheckpoint>,
) -> Result<DownloadOutcome, String> {
    run_http_download_inner(task_id, req, cfg, snapshot_lock, ctrl_rx, resume_from, Vec::new())
        .await
}

async fn run_http_download_inner(
    task_id: String,
    req: DownloadRequest,
    cfg: AppConfig,
    snapshot_lock: Arc<Mutex<ProgressSnapshot>>,
    ctrl_rx: watch::Receiver<ControlSignal>,
    resume_from: Option<ResumeCheckpoint>,
    mirror_peers: Vec<crate::mirrors::MirrorCandidate>,
) -> Result<DownloadOutcome, String> {
    if cfg.public_only && !crate::security::public_url(&req.url) {
        return Err("仅允许访问公网下载地址".into());
    }
    let mut active_client = client::build_media_http_client(&cfg)?;
    let download_started_at = Instant::now();
    let max_threads = req.max_threads.clamp(1, budget::limit());
    let ua = req
        .user_agent
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| cfg.default_user_agent.clone());
    let limiter = Arc::new(SpeedLimiter::new(req.speed_limit_bps, cfg.speed_limit_bps));

    let original_url = req
        .original_url
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| req.url.clone());

    let created_at = lock_or_recover(&snapshot_lock).created_at;
    let wake = Arc::new(tokio::sync::Notify::new());
    let (shared, spawn_initial_seg0) = if let Some(cp) =
        resume_from.filter(|c| c.temp_path.is_file() && c.total_size.is_some())
    {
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
                in_flight: 0,
                state: seg_state,
                fail_count: 0,
                next_retry_at: None,
                generation: 0,
            });
        }
        let exp = parse_presigned_url_expiry(&cp.effective_url);
        let use_ho =
            should_use_browser_handover(cp.browser_handover, cp.handover_max_bytes, cp.total_size)
                && cp.final_path.to_string_lossy().contains(".turbodl-staging");
        let arc_file = Arc::new(file);
        let st = SharedTask {
            wake: wake.clone(),
            public_only: cfg.public_only,
            original_url,
            effective_url: cp.effective_url,
            url_expires_at: exp,
            split_locked: false,
            dynamic_limit: max_threads,
            retry_until: None,
            throttled_until: None,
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
            last_per_stream_bps: 0,
            connect_total_ms: 0,
            connect_count: 0,
            consecutive_failures: 0,
            total_failures: 0,
            last_error: None,
            fatal_error: None,
            file: Some(arc_file.clone()),
            disk_writer: None,
            temp_path: Some(cp.temp_path),
            final_path: Some(cp.final_path),
            filename: cp.filename,
            unknown_size_done: false,
            mirror_pool: Vec::new(),
        };
        let shared = Arc::new(Mutex::new(st));
        let dw = io_writer::DiskWriter::spawn(arc_file, shared.clone());
        lock_or_recover(&shared).disk_writer = Some(dw);
        (shared, false)
    } else {
        let initial_name = req
            .filename
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| infer_filename_from_url(&req.url));
        let initial_expiry = parse_presigned_url_expiry(&req.url);
        let mirror_pool: Vec<MirrorSlot> = if mirror_peers.len() >= 2 {
            mirror_peers
                .into_iter()
                .map(|m| MirrorSlot {
                    url: m.url,
                    etag: m.etag,
                    last_modified: m.last_modified,
                    active: 0,
                    failures: 0,
                    healthy: true,
                    ewma_bps: m.score.max(0.0) as u64,
                })
                .collect()
        } else {
            Vec::new()
        };
        let striped = !mirror_pool.is_empty();
        let st = SharedTask {
            wake: wake.clone(),
            public_only: cfg.public_only,
            original_url,
            effective_url: req.url.clone(),
            url_expires_at: initial_expiry,
            split_locked: false,
            dynamic_limit: max_threads,
            retry_until: None,
            throttled_until: None,
            split_cooldown_until: None,
            last_url_refresh_at: None,
            total_size: None,
            supports_range: striped.then_some(true),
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
                in_flight: 0,
                state: SegmentState::Pending,
                fail_count: 0,
                next_retry_at: None,
                generation: 0,
            }],
            next_segment_id: 1,
            active_workers: 0,
            last_per_stream_bps: 0,
            connect_total_ms: 0,
            connect_count: 0,
            consecutive_failures: 0,
            total_failures: 0,
            last_error: None,
            fatal_error: None,
            file: None,
            disk_writer: None,
            temp_path: None,
            final_path: None,
            filename: initial_name,
            unknown_size_done: false,
            mirror_pool,
        };
        (Arc::new(Mutex::new(st)), true)
    };

    {
        let mut snap = lock_or_recover(&snapshot_lock);
        snap.status = TaskStatus::Running;
        snap.error = None;
        snap.url_expired = false;
    }

    let (workers, worker_rx) = watch::channel(ControlSignal::Run);
    let mut next_space_check = Instant::now() + Duration::from_secs(2);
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
            worker_rx.clone(),
        );
    }

    // Header/completion notifications also wake the scheduler between progress ticks.
    let mut last_tick = Instant::now();
    let mut last_checkpoint_save = Instant::now();
    let mut last_saved_bytes = 0;
    let mut last_downloaded: u64 = lock_or_recover(&shared).downloaded;
    let initial_bytes = last_downloaded;
    let mut speed_samples: VecDeque<u64> = VecDeque::with_capacity(32);
    let mut ramp = ramp::Ramp::for_origin(&req.url, cfg.public_only);
    let rate_cap = [req.speed_limit_bps, cfg.speed_limit_bps]
        .into_iter().filter(|&v| v != 0).min();
    let max_failures = (max_threads * 2).max(16);
    let mut full_restarts = 0u32;

    let build_checkpoint = |st: &SharedTask| -> Option<ResumeCheckpoint> {
        let temp_path = st.temp_path.clone()?;
        let final_path = st.final_path.clone()?;
        if st.total_size.is_none() || st.supports_range == Some(false) {
            return None;
        }
        Some(ResumeCheckpoint {
            mcp_owner: req.mcp_owner.clone(),
            sha256: req.sha256.clone(),
            task_id: task_id.clone(),
            url: req.url.clone(),
            original_url: req.original_url.clone(),
            effective_url: st.effective_url.clone(),
            referer: req.referer.clone(),
            user_agent: req.user_agent.clone(),
            extra_headers: strip_sensitive_headers(&req.extra_headers),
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

    if !spawn_initial_seg0 {
        wake.notify_one();
    }
    loop {
        tokio::select! {
            _ = wake.notified() => {},
            _ = tokio::time::sleep(Duration::from_millis(50)) => {},
        }

        let mut ctrl = *ctrl_rx.borrow();
        let mut low_space = lock_or_recover(&shared)
            .fatal_error
            .as_deref()
            .is_some_and(|e| e.contains("空间不足"));
        if Instant::now() >= next_space_check {
            next_space_check = Instant::now() + Duration::from_secs(2);
            low_space |= storage::available_disk_space(&req.save_dir)
                .is_some_and(|v| v < 16 * 1024 * 1024)
                && !lock_or_recover(&shared).is_complete();
        }
        if low_space && ctrl == ControlSignal::Run {
            ctrl = ControlSignal::Pause;
        }
        if ctrl != ControlSignal::Run {
            let _ = workers.send(ctrl);
        }
        if ctrl == ControlSignal::Cancel {
            let dw = lock_or_recover(&shared).disk_writer.take();
            if let Some(dw) = dw {
                dw.close_and_join().await;
            }
            cleanup_temp_file(&shared);
            delete_checkpoint_disk(&task_id);
            let mut snap = lock_or_recover(&snapshot_lock);
            snap.status = TaskStatus::Cancelled;
            snap.resumable = false;
            snap.active_threads = 0;
            snap.speed_bps = 0;
            return Err("下载已取消".to_string());
        }
        if ctrl == ControlSignal::Pause {
            let wait_start = Instant::now();
            while lock_or_recover(&shared).active_workers > 0
                && wait_start.elapsed() < Duration::from_secs(3)
            {
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            let dw = lock_or_recover(&shared).disk_writer.take();
            if let Some(dw) = dw {
                dw.close_and_join().await;
            }
            let file_to_sync = lock_or_recover(&shared).file.take();
            if let Some(f) = file_to_sync {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = f.sync_data();
                })
                .await;
            }
            let cp_opt = {
                let st = lock_or_recover(&shared);
                build_checkpoint(&st)
            };
            if let Some(ref cp) = cp_opt {
                save_checkpoint_disk(cp);
            }
            {
                let st = lock_or_recover(&shared);
                let mut snap = lock_or_recover(&snapshot_lock);
                snap.status = TaskStatus::Paused;
                if low_space {
                    snap.error = Some("磁盘空间不足，已暂停。请清理空间后点「继续」。".into());
                }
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
                    mcp_owner: req.mcp_owner.clone(),
                    sha256: req.sha256.clone(),
                    task_id: task_id.clone(),
                    url: req.url.clone(),
                    original_url: req.original_url.clone(),
                    effective_url: req.url.clone(),
                    referer: req.referer.clone(),
                    user_agent: req.user_agent.clone(),
                    extra_headers: strip_sensitive_headers(&req.extra_headers),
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
                    filename: lock_or_recover(&snapshot_lock).filename.clone(),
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
                let st = lock_or_recover(&shared);
                if st.downloaded > last_saved_bytes {
                    last_saved_bytes = st.downloaded;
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
            let st = lock_or_recover(&shared);
            if dt >= 0.15 {
                let delta = st.downloaded.saturating_sub(last_downloaded);
                let inst_speed = ((delta as f64) / dt).round() as u64;
                last_downloaded = st.downloaded;
                last_tick = now;
                speed_samples.push_front(inst_speed);
                if speed_samples.len() > 30 {
                    speed_samples.pop_back();
                }
            }
            weighted_speed(&speed_samples)
        };

        // Switch to ALPN HTTP/2 client if HTTP/1.1 initial probe was rejected by an H2-required server.
        let need_h2_switch = {
            let mut st = lock_or_recover(&shared);
            if st.request_http2_fallback {
                st.request_http2_fallback = false;
                true
            } else {
                false
            }
        };
        if need_h2_switch {
            if let Ok(h2c) = client::build_media_http2_client(&cfg) {
                active_client = h2c;
                append_log(&format!(
                    "[{}] switched active client to ALPN HTTP/2 fallback",
                    task_id
                ));
            }
        }

        // Sync UI/API snapshot & evaluate scheduling decisions under lock.
        let mut to_spawn: Vec<(usize, u64, bool)> = Vec::new();
        let mut finish_ready = false;
        let mut outcome: Option<Result<PathBuf, String>> = {
            let mut st = lock_or_recover(&shared);

            // Update snapshot
            {
                let mut snap = lock_or_recover(&snapshot_lock);
                snap.effective_url = st.effective_url.clone();
                snap.filename = st.filename.clone();
                if let Some(ref fp) = st.final_path {
                    snap.save_path = fp.to_string_lossy().to_string();
                }
                snap.total_size = st.total_size;
                snap.downloaded = st.downloaded;
                snap.retry_seconds = st
                    .retry_until
                    .filter(|t| *t > now)
                    .map_or(0, |t| t.duration_since(now).as_secs() + 1);
                snap.speed_bps = current_speed;
                snap.active_threads = st.active_workers;
                snap.supports_range = st.supports_range;
                snap.protocol = st.negotiated_protocol.clone();
                snap.segments = st.to_segment_views();
            }

            if let Some(err) = st.fatal_error.clone() {
                let _ = workers.send(ControlSignal::Cancel);
                Some(Err(err))
            } else if st.is_complete() {
                if st.active_workers == 0 {
                    finish_ready = true;
                    None
                } else {
                    // Wait for all worker tasks to drop their cloned Arc<File> before renaming on Windows.
                    None
                }
            } else if st.file.is_some()
                && st.mirror_pool.is_empty()
                && (st.supports_range == Some(false) || st.total_size.is_none())
                && st.segments.iter().any(|s| s.state == SegmentState::Error)
            {
                // No safe offset exists. Wait for all workers and queued writes to
                // finish before replacing the segment map. Never append a 200 body.
                if st.active_workers > 0 || st.segments.iter().any(|s| s.in_flight != 0) {
                    None
                } else if full_restarts >= MAX_FULL_RESTARTS {
                    Some(Err(
                        "网站不支持续传，已从头重试两次仍未完成。请稍后再试。".into()
                    ))
                } else {
                    let retry_at = st.segments.iter().filter_map(|s| s.next_retry_at).max();
                    let until = *st
                        .retry_until
                        .get_or_insert_with(|| now + Duration::from_millis(500 << full_restarts));
                    if now >= until && retry_at.is_none_or(|t| now >= t) {
                        full_restarts += 1;
                        st.retry_until = None;
                        st.supports_range = Some(false);
                        st.split_locked = true;
                        st.dynamic_limit = 1;
                        st.downloaded = 0;
                        st.unknown_size_done = false;
                        let id = st.next_segment_id;
                        st.next_segment_id += 1;
                        st.segments.clear();
                        st.segments.push(Segment {
                            id,
                            start: 0,
                            done: 0,
                            in_flight: 0,
                            state: SegmentState::Pending,
                            fail_count: 0,
                            next_retry_at: None,
                            generation: 0,
                        });
                        to_spawn.push((id, 0, true));
                        last_downloaded = 0;
                        last_saved_bytes = 0;
                        speed_samples.clear();
                        last_tick = now;
                        delete_checkpoint_disk(&task_id);
                    }
                    None
                }
            } else if (st.file.is_none()
                && st.consecutive_failures >= MAX_INITIAL_PROBE_FAILS
                && st.active_workers == 0)
                || (st.consecutive_failures >= max_failures && st.active_workers == 0)
                || (st.segments.iter().enumerate().any(|(i, s)| {
                    s.state == SegmentState::Error
                        && st.segment_undone(i) > 0
                        && s.fail_count >= MAX_SEGMENT_RETRIES
                }) && st.active_workers == 0)
            {
                let detail = st.last_error.as_deref().unwrap_or("未知网络错误");
                Some(Err(format!(
                    "重试 {} 次后仍失败，最后错误: {}",
                    st.total_failures.max(st.consecutive_failures).max(1),
                    detail
                )))
            } else {
                // A sustained drop with several connections can signal a server-side bandwidth cap.
                // Let existing ranges finish, but stop adding connections during recovery.
                if st.throttled_until.is_none()
                    && st.active_workers >= 3
                    && rate_cap.is_none()
                    && speed_samples.len() >= 20
                {
                    let recent: u64 = speed_samples.iter().take(10).sum();
                    let prior: u64 = speed_samples.iter().skip(10).take(10).sum();
                    if recent > 0 && recent < prior / 2 {
                        st.dynamic_limit = st.active_workers.div_ceil(2).max(1);
                        st.throttled_until = Some(now + Duration::from_secs(10));
                        ramp = ramp::Ramp::default();
                    }
                }
                if st.throttled_until.is_some_and(|t| Instant::now() >= t) {
                    st.dynamic_limit = (st.dynamic_limit + 1).min(max_threads);
                    st.throttled_until = if st.dynamic_limit < max_threads {
                        Some(Instant::now() + Duration::from_secs(5))
                    } else {
                        None
                    };
                }
                let cooling = st.retry_until.is_some_and(|t| now < t);
                let max_threads = if cooling {
                    0
                } else {
                    st.dynamic_limit.min(budget::share())
                };
                // Only schedule extra/recovery workers after initial metadata (file + total_size or retry of seg 0) is ready.
                let has_metadata = st.file.is_some();

                if !has_metadata {
                    // Initial probe failed — retry segment 0 after backoff if no worker is running
                    if !cooling && st.active_workers == 0 {
                        if let Some(seg0) = st.segments.get_mut(0) {
                            let ready = seg0.next_retry_at.map(|t| now >= t).unwrap_or(true);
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
                    let connecting = st.segments.iter()
                        .filter(|s| s.state == SegmentState::Connecting)
                        .count();
                    let mut idx = 0;
                    while idx < st.segments.len()
                        && st.active_workers + to_spawn.len() < max_threads
                        && connecting + to_spawn.len() < 4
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
                                let is_first =
                                    st.segments[idx].start == 0 && st.total_size.is_none();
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
                                        in_flight: 0,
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

                    // 2) Split only live transfers after retries, respecting signed URLs.
                    let near_expiry = st
                        .url_expires_at
                        .map(|exp| now + Duration::from_secs(EXPIRY_SPLIT_MARGIN_SECS) >= exp)
                        .unwrap_or(false);
                    if near_expiry && !st.split_locked {
                        st.split_locked = true;
                        append_log(&format!(
                            "[{}] pre-signed URL near expiry; locking new splits to protect {} active workers",
                            task_id, st.active_workers
                        ));
                    }

                    if !st.split_locked
                        && st.supports_range != Some(false)
                        && st.total_size.is_some_and(|t| t >= 1024 * 1024)
                        && st.active_workers < max_threads
                        && to_spawn.is_empty()
                        && st.split_cooldown_until.is_none_or(|t| now >= t)
                        && !st.segments.iter().any(|s| s.state == SegmentState::Error)
                    {
                        ramp.schedule(&mut st, now, max_threads, rate_cap, &mut to_spawn);
                    }
                }
                None
            }
        };

        #[cfg(debug_assertions)]
        let mut timing = None;
        if finish_ready {
            let dw = lock_or_recover(&shared).disk_writer.take();
            #[cfg(debug_assertions)]
            let last_queued = dw.as_ref().and_then(|w| *lock_or_recover(&w.last_queued));
            if let Some(dw) = dw {
                dw.close_and_join().await;
            }
            let (final_path, temp_path, covered, downloaded, file_to_sync, fatal_err) = {
                let mut st = lock_or_recover(&shared);
                let covered = st.total_size.is_none_or(|total| {
                    total == 0
                        || (st.segments.first().is_some_and(|s| s.start == 0)
                            && st.segments.iter().enumerate().all(|(i, s)| {
                                s.start.checked_add(s.done)
                                    == Some(st.segments.get(i + 1).map_or(total, |n| n.start))
                            })
                            && st.downloaded == total)
                });
                (
                    st.final_path.clone(),
                    st.temp_path.clone(),
                    covered,
                    st.downloaded,
                    st.file.take(),
                    st.fatal_error.clone(),
                )
            };
            if let Some(err) = fatal_err {
                outcome = Some(Err(err));
            } else {
                #[cfg(debug_assertions)]
                let drained = Instant::now();
                let sync_result = if let Some(f) = file_to_sync {
                    tokio::task::spawn_blocking(move || {
                        f.sync_data()?;
                        if !covered || f.metadata()?.len() != downloaded {
                            return Err(std::io::Error::other(
                                "文件长度或下载分段不完整，请重新下载",
                            ));
                        }
                        Ok(())
                    })
                    .await
                    .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())))
                } else {
                    Ok(())
                };
                #[cfg(debug_assertions)]
                if std::env::var_os("TURBO_TEST_HOME").is_some()
                    && std::env::var_os("TURBO_TEST_TIMING").is_some()
                {
                    timing = Some((last_queued, drained, Instant::now()));
                }
                if let Err(e) = sync_result {
                    outcome = Some(Err(format!("磁盘写入失败，保留断点: {e}")));
                } else if let (Some(_tmp), Some(fin)) = (temp_path, final_path) {
                    outcome = Some(Ok(fin));
                } else {
                    outcome = Some(Err("未能创建目标文件".to_string()));
                }
            }
        }

        if let Some(res) = outcome {
            let res = if let Ok(fin) = res {
                let tmp = lock_or_recover(&shared)
                    .temp_path
                    .clone()
                    .ok_or("缺少临时文件")?;
                lock_or_recover(&snapshot_lock).active_threads = 0;
                if let Some(expected) = &req.sha256 {
                    let path = tmp.clone();
                    let actual = tokio::task::spawn_blocking(move || media::file_hash(&path))
                        .await
                        .map_err(|e| e.to_string())?
                        .map_err(|e| e.to_string())?;
                    if !expected.eq_ignore_ascii_case(&actual) {
                        delete_checkpoint_disk(&task_id);
                        fs::rename(
                            &tmp,
                            tmp.with_extension(format!("{}.invalid", uuid::Uuid::new_v4())),
                        )
                        .map_err(|e| e.to_string())?;
                        lock_or_recover(&snapshot_lock).resumable = false;
                        return Err("SHA-256 不匹配，文件已隔离".into());
                    }
                }
                finalize_file(&tmp, &fin)
            } else {
                res
            };
            match res {
                Ok(final_path) => {
                    #[cfg(debug_assertions)]
                    if let Some((Some(queued), drained, synced)) = timing {
                        eprintln!(
                            "TURBO_PHASE_US {} {} {} {}",
                            queued.duration_since(download_started_at).as_micros(),
                            drained.duration_since(queued).as_micros(),
                            synced.duration_since(drained).as_micros(),
                            synced.elapsed().as_micros()
                        );
                    }
                    delete_checkpoint_disk(&task_id);
                    let used_handover = lock_or_recover(&shared).use_handover;
                    let mut snap = lock_or_recover(&snapshot_lock);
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
                    if let Some(name) = final_path.file_name() {
                        snap.filename = name.to_string_lossy().into_owned();
                    }
                    snap.save_path = path_str;
                    snap.active_threads = 0;
                    snap.speed_bps = 0;
                    let st = lock_or_recover(&shared);
                    snap.downloaded = st.downloaded;
                    snap.total_size = st.total_size.or(Some(st.downloaded));
                    if st.downloaded >= 1024 * 1024 && st.supports_range == Some(true) {
                        ramp::remember_origin(
                            &req.url,
                            cfg.public_only,
                            ramp.proven_workers().max(st.active_workers),
                        );
                    }
                    if req.sha256.is_some() {
                        crate::mirrors::note_rate(
                            &req.url,
                            cfg.public_only,
                            st.downloaded.saturating_sub(initial_bytes),
                            elapsed_secs,
                        );
                    }
                    snap.finished_at = Some(finished_ts);
                    snap.avg_speed_bps = Some(
                        ((st.downloaded.saturating_sub(initial_bytes) as f64) / elapsed_secs)
                            .round() as u64,
                    );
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
                    let dw = lock_or_recover(&shared).disk_writer.take();
                    if let Some(dw) = dw {
                        dw.close_and_join().await;
                    }
                    let file_to_sync = lock_or_recover(&shared).file.take();
                    if let Some(f) = file_to_sync {
                        let _ = tokio::task::spawn_blocking(move || {
                            let _ = f.sync_data();
                        })
                        .await;
                    }
                    let saved_cp = {
                        let st = lock_or_recover(&shared);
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
                        let st = lock_or_recover(&shared);
                        st.original_url == st.effective_url
                            && (e.contains("403") || is_presigned_url_expired(&st.effective_url))
                    };
                    let mut snap = lock_or_recover(&snapshot_lock);
                    snap.status = TaskStatus::Failed;
                    snap.url_expired = expired_flag;
                    snap.resumable = saved_cp.is_some();
                    snap.error = Some(if expired_flag {
                        if saved_cp.is_some() {
                            "限时签名链接已过期（已保留断点缓存，可点「换链续传」继续下载）"
                                .to_string()
                        } else {
                            "该临时签名链接已过期（HTTP 403），请点击「来源页」重新下载获取新链接"
                                .to_string()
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
                worker_rx.clone(),
            );
        }
    }
}
