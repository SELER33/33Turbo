use super::client::{
    build_scoped_media_headers, format_error_chain, is_http2_fallback_error,
    is_presigned_url_expired, parse_presigned_url_expiry, parse_total_from_content_range,
    refresh_redirected_url, send_file, should_use_browser_handover, version_label,
};
use super::storage::{
    append_log, check_disk_space, infer_filename_from_url, parse_content_disposition,
    sanitize_filename, unique_target_path, write_all_at,
};
use super::types::{ControlSignal, DownloadRequest, SegmentState, SharedTask, SpeedLimiter};
use super::{
    BASE_CONNECT_TIMEOUT_MS, CHUNK_READ_TIMEOUT_MS, LOCKED_CHUNK_READ_TIMEOUT_MS,
    MAX_CONNECT_TIMEOUT_MS, SLOW_CIRCUIT_MIN_MS,
};
use crate::security::lock_or_recover;
use futures_util::StreamExt;
use reqwest::header::{
    HeaderValue, CONTENT_DISPOSITION, CONTENT_RANGE, ETAG, LAST_MODIFIED, RANGE,
};
use reqwest::{Client, StatusCode};
use std::fs::{self, File, OpenOptions};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;

const WRITE_COALESCE_BYTES: usize = 128 * 1024;
const WRITE_COALESCE_MAX_WAIT: Duration = Duration::from_millis(16);

#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_worker(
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
    let picked_mirror = {
        let mut st = lock_or_recover(&shared);
        st.active_workers += 1;
        if let Some(idx) = st.find_segment_index(seg_id, gen) {
            st.segments[idx].state = SegmentState::Connecting;
        }
        st.pick_mirror(is_first)
    };

    tokio::spawn(async move {
        let mirror_idx = picked_mirror.as_ref().map(|m| m.0);
        let _guard = WorkerGuard {
            shared: shared.clone(),
            mirror_idx,
        };
        let mut control = ctrl_rx.clone();
        if *control.borrow() != ControlSignal::Run {
            return;
        }
        let origin = picked_mirror
            .as_ref()
            .map(|m| m.1.clone())
            .unwrap_or_else(|| lock_or_recover(&shared).effective_url.clone());
        tokio::select! {_=super::flow::wait(&origin,req.mcp_owner.is_some())=>{},_=control.changed()=>return}
        let _slot = tokio::select! {
            slot = super::budget::permit() => slot,
            _ = control.changed() => return,
        };
        tokio::select! {_=control.changed()=>{},_=worker_run(
            seg_id, gen, is_first, client, req, ua, shared, limiter, ctrl_rx, picked_mirror,
        )=>{}}
    });
}

struct WorkerGuard {
    shared: Arc<Mutex<SharedTask>>,
    mirror_idx: Option<usize>,
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        if let Ok(mut st) = self.shared.lock() {
            if let Some(m) = self.mirror_idx {
                if let Some(slot) = st.mirror_pool.get_mut(m) {
                    slot.active = slot.active.saturating_sub(1);
                }
            }
            st.active_workers = st.active_workers.saturating_sub(1);
            st.wake.notify_one();
        }
    }
}

fn write_slice_to_task(
    bytes: &[u8],
    shared: &Arc<Mutex<SharedTask>>,
    file_handle: &File,
    seg_id: usize,
    gen: u64,
    is_locked: &mut bool,
) -> Result<bool, String> {
    if bytes.is_empty() {
        return Ok(false);
    }
    let write_plan = {
        let mut st = lock_or_recover(shared);
        st.consecutive_failures = 0;
        let idx = match st.find_segment_index(seg_id, gen) {
            Some(i) => i,
            None => return Ok(true),
        };
        let undone = st.segment_undone(idx);
        if undone == 0 {
            st.segments[idx].state = SegmentState::Finished;
            st.wake.notify_one();
            return Ok(true);
        }
        let take = (bytes.len() as u64).min(undone) as usize;
        let offset = st.segments[idx].start + st.segments[idx].done;
        st.segments[idx].in_flight = take as u64;
        (offset, take)
    };

    let (offset, take) = write_plan;
    if let Err(e) = write_all_at(file_handle, &bytes[..take], offset) {
        let mut st = lock_or_recover(shared);
        if let Some(idx) = st.find_segment_index(seg_id, gen) {
            st.segments[idx].in_flight = 0;
        }
        st.fatal_error = Some(if matches!(e.raw_os_error(), Some(112 | 39)) {
            "磁盘空间不足".into()
        } else {
            format!("写入磁盘失败: {}", e)
        });
        return Err(e.to_string());
    }

    let mut st = lock_or_recover(shared);
    *is_locked = st.split_locked;
    if let Some(idx) = st.find_segment_index(seg_id, gen) {
        st.segments[idx].in_flight = 0;
        let take = take as u64;
        debug_assert!(take <= st.segment_undone(idx));
        if st.segments[idx].done == 0 {
            st.wake.notify_one();
        }
        st.segments[idx].done += take;
        st.segments[idx].fail_count = 0;
        st.downloaded += take;
        if st.total_size.is_some() && st.segment_undone(idx) == 0 {
            st.segments[idx].state = SegmentState::Finished;
            st.wake.notify_one();
            return Ok(true);
        }
        Ok(false)
    } else {
        Ok(true)
    }
}

fn flush_write_buf(
    write_buf: &mut Vec<u8>,
    shared: &Arc<Mutex<SharedTask>>,
    file_handle: &File,
    seg_id: usize,
    gen: u64,
    is_locked: &mut bool,
) -> Result<bool, String> {
    if write_buf.is_empty() {
        return Ok(false);
    }
    let res = write_slice_to_task(write_buf, shared, file_handle, seg_id, gen, is_locked);
    write_buf.clear();
    res
}

fn note_mirror_transient_failure(shared: &Arc<Mutex<SharedTask>>, mirror_idx: Option<usize>) {
    if let Some(m) = mirror_idx {
        let mut st = lock_or_recover(shared);
        let should_drop = if let Some(slot) = st.mirror_pool.get_mut(m) {
            slot.failures += 1;
            slot.failures >= 3
        } else {
            false
        };
        if should_drop && st.mirror_pool.iter().enumerate().any(|(i, s)| i != m && s.healthy) {
            st.mark_mirror_unhealthy(m);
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
    picked_mirror: Option<(usize, String, Option<String>, Option<String>)>,
) -> Result<(), String> {
    let mirror_idx = picked_mirror.as_ref().map(|m| m.0);
    let mirror_etag = picked_mirror.as_ref().and_then(|m| m.2.clone());
    let mirror_lm = picked_mirror.as_ref().and_then(|m| m.3.clone());
    let (url, start_offset, range_end, timeout_ms) = {
        let st = lock_or_recover(&shared);
        let idx = match st.find_segment_index(seg_id, gen) {
            Some(i) => i,
            None => return Ok(()),
        };
        let seg = &st.segments[idx];
        let connect_ms = st.connect_timeout_ms();
        let timeout = (connect_ms.saturating_mul(1 + seg.fail_count as u64))
            .clamp(BASE_CONNECT_TIMEOUT_MS, MAX_CONNECT_TIMEOUT_MS);
        // Bound interior ranges so the response can finish cleanly and its
        // connection can be reused. Keep signed streams open for 403 recovery.
        let range_end = (st.supports_range == Some(true)
            && st.url_expires_at.is_none()
            && idx + 1 < st.segments.len())
            .then(|| st.segment_end(idx));
        let chosen_url = picked_mirror
            .as_ref()
            .map(|m| m.1.clone())
            .unwrap_or_else(|| st.effective_url.clone());
        (chosen_url, seg.start + seg.done, range_end, timeout)
    };

    if *ctrl_rx.borrow() != ControlSignal::Run {
        return Ok(());
    }
    if req.mcp_owner.is_some() && !crate::security::public_url(&url) {
        return Err("仅允许访问公网下载地址".into());
    }
    let mut headers = build_scoped_media_headers(
        &req.url,
        &url,
        &ua,
        req.referer.as_deref(),
        req.cookie.as_deref(),
        &req.extra_headers,
        None,
    );
    if url != req.url {
        headers.remove("authorization");
        headers.remove("cookie");
        headers.remove("referer");
    }
    headers.insert("accept-encoding", HeaderValue::from_static("identity"));
    if !is_first || start_offset > 0 {
        let st = lock_or_recover(&shared);
        let (etag_ref, lm_ref) = if mirror_idx.is_some() {
            (mirror_etag.as_deref(), mirror_lm.as_deref())
        } else {
            (st.etag.as_deref(), st.last_modified.as_deref())
        };
        let validator = etag_ref
            .filter(|t| t.starts_with('"'))
            .or_else(|| lm_ref.filter(|t| httpdate::parse_http_date(t).is_ok()));
        if let Some(v) = validator.and_then(|s| HeaderValue::from_str(s).ok()) {
            headers.insert("if-range", v);
        }
        let range_val = match range_end {
            Some(end) => format!("bytes={start_offset}-{end}"),
            None => format!("bytes={start_offset}-"),
        };
        if let Ok(v) = HeaderValue::from_str(&range_val) {
            headers.insert(RANGE, v);
        }
    }

    let connect_started = Instant::now();
    let resp_res = tokio::time::timeout(
        Duration::from_millis(timeout_ms),
        send_file(&client, &url, headers, req.mcp_owner.is_some()),
    )
    .await;

    let resp = match resp_res {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            let detail = format_error_chain(&e);
            if is_first && is_http2_fallback_error(&detail) {
                let mut st = lock_or_recover(&shared);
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
            note_mirror_transient_failure(&shared, mirror_idx);
            if try_reclaim_failed_split(&shared, seg_id, gen, &detail) {
                return Ok(());
            }
            mark_segment_error(&shared, seg_id, gen, format!("连接失败: {}", detail), false);
            return Err(detail);
        }
        Err(_) => {
            note_mirror_transient_failure(&shared, mirror_idx);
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
    if matches!(status.as_u16(), 429 | 503) {
        let mut st = lock_or_recover(&shared);
        st.dynamic_limit = (st.dynamic_limit / 2).max(1);
        let now = Instant::now();
        let failures = st
            .segments
            .iter()
            .find(|s| s.id == seg_id)
            .map_or(0, |s| s.fail_count);
        let until = st.retry_until.unwrap_or(now).max(super::flow::defer(
            &resp,
            req.mcp_owner.is_some(),
            failures,
        ));
        st.retry_until = Some(until);
        st.throttled_until = Some(until + Duration::from_secs(10));
    }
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
            let mut st = lock_or_recover(&shared);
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

        if let Some(m) = mirror_idx {
            if matches!(
                status,
                StatusCode::NOT_FOUND
                    | StatusCode::FORBIDDEN
                    | StatusCode::UNAUTHORIZED
                    | StatusCode::GONE
            ) {
                let has_other = lock_or_recover(&shared).mark_mirror_unhealthy(m);
                if has_other {
                    let mut st = lock_or_recover(&shared);
                    st.last_error = Some(msg.clone());
                    if let Some(idx) = st.find_segment_index(seg_id, gen) {
                        st.segments[idx].state = SegmentState::Error;
                        st.segments[idx].next_retry_at = Some(Instant::now());
                    }
                    return Err(msg);
                }
            } else {
                note_mirror_transient_failure(&shared, Some(m));
            }
        }

        // Handle 403/401 on a split/retry worker (very common with 60s Cloudflare R2 / 300s GitHub S3 pre-signed URLs):
        if is_auth_expired && !is_first && mirror_idx.is_none() {
            // 1) Try refreshing a fresh signed URL from permanent `original_url` (e.g. GitHub release redirect)
            let can_refresh = {
                let mut st = lock_or_recover(&shared);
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
                if let Some(new_url) = refresh_redirected_url(
                    &client,
                    &orig_url,
                    req.mcp_owner.is_some(),
                    &ua,
                    req.referer.as_deref(),
                    req.cookie.as_deref().filter(|_| orig_url == req.url),
                )
                .await
                {
                    let mut st = lock_or_recover(&shared);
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
                let mut st = lock_or_recover(&shared);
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
        let mut st = lock_or_recover(&shared);
        if super::flow::html(&resp) {
            let target = req
                .filename
                .clone()
                .or_else(|| content_disp.as_deref().and_then(parse_content_disposition))
                .unwrap_or_else(|| infer_filename_from_url(&req.url));
            if target.rsplit('.').next().is_some_and(|e| {
                matches!(
                    e.to_ascii_lowercase().as_str(),
                    "exe"
                        | "msi"
                        | "zip"
                        | "7z"
                        | "rar"
                        | "iso"
                        | "mp4"
                        | "mp3"
                        | "m4s"
                        | "ts"
                        | "mkv"
                        | "webm"
                        | "mov"
                        | "apk"
                        | "pdf"
                        | "bin"
                )
            }) {
                if let Some(m) = mirror_idx {
                    if st.mark_mirror_unhealthy(m) {
                        if let Some(idx) = st.find_segment_index(seg_id, gen) {
                            st.segments[idx].state = SegmentState::Error;
                            st.segments[idx].next_retry_at = Some(Instant::now());
                        }
                        return Err("mirror returned HTML".into());
                    }
                }
                st.fatal_error = Some("网站返回了网页，请先登录或回原网页重新下载".into());
                return Err("unexpected HTML".into());
            }
        }
        if !is_first {
            let (exp_etag, exp_lm) = if let Some(m) = mirror_idx {
                let slot = &st.mirror_pool[m];
                (slot.etag.as_ref(), slot.last_modified.as_ref())
            } else {
                (st.etag.as_ref(), st.last_modified.as_ref())
            };
            let identity_changed = exp_etag
                .zip(resp_etag.as_ref())
                .is_some_and(|(a, b)| a != b)
                || exp_lm
                    .zip(resp_last_mod.as_ref())
                    .is_some_and(|(a, b)| a != b)
                || (status == StatusCode::OK
                    && st.downloaded > 0
                    && (start_offset == 0
                        || exp_etag.is_some_and(|v| !v.starts_with("W/") && resp_etag.is_none())
                        || (exp_lm.is_some() && resp_last_mod.is_none())));
            if identity_changed {
                if let Some(m) = mirror_idx {
                    if st.mark_mirror_unhealthy(m) {
                        if let Some(idx) = st.find_segment_index(seg_id, gen) {
                            st.segments[idx].state = SegmentState::Error;
                            st.segments[idx].next_retry_at = Some(Instant::now());
                        }
                        return Err("mirror identity changed".into());
                    }
                }
                st.fatal_error = Some("网站上的文件可能已更新，请重新下载".into());
                return Err("range identity changed".into());
            }
        }
        st.connect_total_ms += connect_elapsed_ms;
        st.connect_count += 1;
        if st.negotiated_protocol.is_none() || resp_protocol == "HTTP/2" {
            st.negotiated_protocol = Some(resp_protocol);
        }

        if mirror_idx.is_none() && final_url != st.effective_url {
            st.effective_url = final_url.clone();
            st.url_expires_at = parse_presigned_url_expiry(&final_url);
        }

        if is_first && st.file.is_none() {
            // A host explicitly refusing byte ranges must keep its original stream;
            // conversely, Accept-Ranges: bytes lets Wave 1 ramp immediately without a blind probe.
            if let Some(ar) = resp
                .headers()
                .get("accept-ranges")
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
            {
                if ar.eq_ignore_ascii_case("none") && mirror_idx.is_none() {
                    st.supports_range = Some(false);
                    st.split_locked = true;
                    st.dynamic_limit = 1;
                } else if ar.eq_ignore_ascii_case("bytes") {
                    st.supports_range = Some(true);
                }
            }
            st.total_size = content_length;
            if let Some(m) = mirror_idx {
                if let Some(slot) = st.mirror_pool.get_mut(m) {
                    if slot.etag.is_none() {
                        slot.etag = resp_etag;
                    }
                    if slot.last_modified.is_none() {
                        slot.last_modified = resp_last_mod;
                    }
                }
            } else {
                st.etag = resp_etag;
                st.last_modified = resp_last_mod;
            }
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
            // Reserve the temporary path under the same lock across competing tasks.
            static RESERVE: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let _reservation = lock_or_recover(&RESERVE);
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
                .create_new(true)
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
                if let Err(e) = file.set_len(total) {
                    drop(file);
                    let _ = std::fs::remove_file(&temp_path);
                    let msg = format!("无法预分配磁盘空间: {e}");
                    st.fatal_error = Some(msg.clone());
                    return Err(msg);
                }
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
                    if let Some(m) = mirror_idx {
                        if st.mark_mirror_unhealthy(m) {
                            if let Some(idx) = st.find_segment_index(seg_id, gen) {
                                st.segments[idx].state = SegmentState::Error;
                                st.segments[idx].next_retry_at = Some(Instant::now());
                            }
                            return Err("mirror file size changed".to_string());
                        }
                    }
                    st.fatal_error = Some(format!(
                        "远端文件总大小已变化（原 {} B，现 {} B），已中止续传防止文件损坏",
                        expected_total, got_total
                    ));
                    return Err("remote file size changed".to_string());
                }
            }
            if start_offset > 0 || status == StatusCode::PARTIAL_CONTENT {
                let bounds = super::client::parse_file_range(
                    resp.headers().get(CONTENT_RANGE).and_then(|v| v.to_str().ok()),
                    st.total_size,
                );
                // Some CDNs honor the start but return the entire remainder.
                // Only accept the requested span or that full tail.
                let offset_ok = bounds.is_some_and(|(start, end, total)| {
                    start == start_offset
                        && (range_end == Some(end) || end + 1 == total)
                        && content_length.is_none_or(|len| end - start + 1 == len)
                });
                let (exp_etag, exp_lm) = if let Some(m) = mirror_idx {
                    let slot = &st.mirror_pool[m];
                    (slot.etag.as_ref(), slot.last_modified.as_ref())
                } else {
                    (st.etag.as_ref(), st.last_modified.as_ref())
                };
                if status == StatusCode::PARTIAL_CONTENT
                    && (!offset_ok
                        || exp_etag
                            .zip(resp_etag.as_ref())
                            .is_some_and(|(a, b)| a != b)
                        || exp_lm
                            .zip(resp_last_mod.as_ref())
                            .is_some_and(|(a, b)| a != b))
                {
                    if let Some(m) = mirror_idx {
                        if st.mark_mirror_unhealthy(m) {
                            if let Some(idx) = st.find_segment_index(seg_id, gen) {
                                st.segments[idx].state = SegmentState::Error;
                                st.segments[idx].next_retry_at = Some(Instant::now());
                            }
                            return Err("mirror range identity changed".into());
                        }
                    }
                    st.fatal_error = Some("远端文件版本或分段偏移变化，已停止合并".into());
                    return Err("range identity changed".into());
                }
                let range_rejected = status != StatusCode::PARTIAL_CONTENT;
                if range_rejected {
                    if let Some(m) = mirror_idx {
                        if st.mark_mirror_unhealthy(m) {
                            if let Some(idx) = st.find_segment_index(seg_id, gen) {
                                st.segments[idx].state = SegmentState::Error;
                                st.segments[idx].next_retry_at = Some(Instant::now());
                            }
                            return Err("mirror rejected range".into());
                        }
                    }
                    st.supports_range = Some(false);
                    st.split_locked = true;
                    // Reclaim this zero-done segment back to the preceding segment so Segment 0 finishes seamlessly.
                    if let Some(idx) = st.find_segment_index(seg_id, gen) {
                        if st.segments[idx].done == 0
                            && idx > 0
                            && matches!(
                                st.segments[idx - 1].state,
                                SegmentState::Downloading
                                    | SegmentState::Connecting
                                    | SegmentState::Pending
                            )
                        {
                            st.segments.remove(idx);
                            return Ok(());
                        }
                    }
                    st.fatal_error = Some("网站不再支持分段续传，请重新下载".into());
                    return Err("服务器不支持 Range 分段".into());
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

    let mut is_locked = {
        let mut st = lock_or_recover(&shared);
        let Some(idx) = st.find_segment_index(seg_id, gen) else { return Ok(()) };
        st.segments[idx].state = SegmentState::Downloading;
        st.split_locked
    };

    let mut stream = resp.bytes_stream();
    let mut last_recv = Instant::now();
    let mut write_buf: Vec<u8> = Vec::with_capacity(WRITE_COALESCE_BYTES);
    let mut last_flush = Instant::now();
    let mut flushed_once = false;

    loop {
        if *ctrl_rx.borrow() != ControlSignal::Run {
            if *ctrl_rx.borrow() == ControlSignal::Pause {
                let _ = flush_write_buf(&mut write_buf, &shared, &file_handle, seg_id, gen, &mut is_locked);
            }
            return Ok(());
        }

        // When URL is expired/split-locked, protect irreplaceable live TCP connections with a generous 30s read timeout.
        let read_timeout_ms = if is_locked {
            LOCKED_CHUNK_READ_TIMEOUT_MS
        } else {
            CHUNK_READ_TIMEOUT_MS
        };
        let wait_dur = if !write_buf.is_empty() {
            WRITE_COALESCE_MAX_WAIT
        } else {
            Duration::from_millis(read_timeout_ms)
        };
        let chunk_res = tokio::time::timeout(wait_dur, stream.next()).await;

        let chunk = match chunk_res {
            Ok(Some(Ok(bytes))) => bytes,
            Ok(Some(Err(e))) => {
                if let Ok(true) =
                    flush_write_buf(&mut write_buf, &shared, &file_handle, seg_id, gen, &mut is_locked)
                {
                    return Ok(());
                }
                let detail = format_error_chain(&e);
                note_mirror_transient_failure(&shared, mirror_idx);
                mark_segment_error(
                    &shared,
                    seg_id,
                    gen,
                    format!("流读取错误: {}", detail),
                    false,
                );
                return Err(detail);
            }
            Ok(None) => {
                if flush_write_buf(&mut write_buf, &shared, &file_handle, seg_id, gen, &mut is_locked)? {
                    return Ok(());
                }
                // Stream reached EOF
                let mut st = lock_or_recover(&shared);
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
                if !write_buf.is_empty() {
                    if flush_write_buf(&mut write_buf, &shared, &file_handle, seg_id, gen, &mut is_locked)? {
                        return Ok(());
                    }
                    last_flush = Instant::now();
                    continue;
                }
                note_mirror_transient_failure(&shared, mirror_idx);
                mark_segment_error(
                    &shared,
                    seg_id,
                    gen,
                    "读取数据超时 (6s 无响应)".to_string(),
                    false,
                );
                return Err("read timeout".to_string());
            }
        };

        if chunk.is_empty() {
            continue;
        }

        let elapsed_ms = last_recv.elapsed().as_millis() as u64;
        let chunk_len = chunk.len();
        // The outer select in spawn_worker already handles cancellation.
        let unlimited = limiter.unlimited();
        if !unlimited {
            limiter.acquire(chunk_len).await;
        }

        if write_buf.is_empty() && (!flushed_once || !unlimited || chunk_len >= WRITE_COALESCE_BYTES) {
            if write_slice_to_task(&chunk, &shared, &file_handle, seg_id, gen, &mut is_locked)? {
                return Ok(());
            }
            flushed_once = true;
            last_flush = Instant::now();
        } else {
            write_buf.extend_from_slice(&chunk);
            if !flushed_once
                || !unlimited
                || write_buf.len() >= WRITE_COALESCE_BYTES
                || last_flush.elapsed() >= WRITE_COALESCE_MAX_WAIT
            {
                if flush_write_buf(&mut write_buf, &shared, &file_handle, seg_id, gen, &mut is_locked)? {
                    return Ok(());
                }
                flushed_once = true;
                last_flush = Instant::now();
            }
        }

        // Time only the next network read, excluding disk writes and local throttling.
        last_recv = Instant::now();
        // Trigger slow-stream circuit breaker AFTER persisting the already-received bytes so nothing is wasted!
        // Skip aggressive slow-stream disconnects when split_locked (URL expired -> reconnecting would fail with 403!).
        if !is_locked && elapsed_ms > SLOW_CIRCUIT_MIN_MS && elapsed_ms > chunk_len as u64 {
            let _ = flush_write_buf(&mut write_buf, &shared, &file_handle, seg_id, gen, &mut is_locked);
            mark_segment_error(
                &shared,
                seg_id,
                gen,
                format!("慢速熔断 ({} B / {} ms)", chunk_len, elapsed_ms),
                false,
            );
            return Err("slow stream circuit breaker".to_string());
        }
    }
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
    let mut st = lock_or_recover(&shared);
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
    append_log(&format!(
        "[seg {}] error (fatal={}): {}",
        seg_id, fatal, reason
    ));
    let mut st = lock_or_recover(&shared);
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
            st.segments[idx].next_retry_at =
                Some(Instant::now() + Duration::from_millis(backoff_ms));
        }
    }
}
