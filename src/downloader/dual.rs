use super::client::should_use_browser_handover;
use super::hls::{is_hls_url, run_hls_single_track};
use super::mp4mux::mux_av_to_mp4;
use super::run_http_download;
use super::storage::{
    check_disk_space, delete_checkpoint_disk, finalize_file, infer_filename_from_url, sanitize_filename,
    unique_target_path,
};
use super::types::{
    ControlSignal, DownloadOutcome, DownloadRequest, ProgressSnapshot, SegmentState, SegmentView, TaskStatus,
};
use crate::config::AppConfig;
use crate::security::lock_or_recover;
use std::fs;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::watch;

fn resolve_mp4_output_name(req_filename: Option<&str>, url: &str) -> String {
    let base = req_filename
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| infer_filename_from_url(url));
    let safe = sanitize_filename(&base);
    let low = safe.to_ascii_lowercase();
    if low.ends_with(".mp4") {
        safe
    } else if low.ends_with(".m4s") || low.ends_with(".m4v") || low.ends_with(".flv") || low.ends_with(".ts")
    {
        let stem = &safe[..safe.len() - 4];
        format!("{}.mp4", if stem.is_empty() { "video" } else { stem })
    } else {
        format!("{}.mp4", safe)
    }
}

/// Download a separated video stream + audio stream concurrently at full multi-threaded speed
/// and losslessly mux them into a single playable `.mp4` with audio (using FFmpeg if installed,
/// or pure-Rust ISO-BMFF fMP4 dual-track muxer with zero external dependencies).
pub async fn run_dual_av_download(
    task_id: String,
    req: DownloadRequest,
    audio_url: String,
    cfg: AppConfig,
    snapshot_lock: Arc<Mutex<ProgressSnapshot>>,
    ctrl_rx: watch::Receiver<ControlSignal>,
) -> Result<DownloadOutcome, String> {
    let started_at = Instant::now();
    let final_filename = resolve_mp4_output_name(req.filename.as_deref(), &req.url);
    let work_dir = req.save_dir.join(format!(".turbodl-av-{}", task_id));
    super::media::prepare(&work_dir, &task_id)?;

    {
        let mut snap = lock_or_recover(&snapshot_lock);
        snap.status = TaskStatus::Running;
        snap.filename = final_filename.clone();
        snap.protocol = Some("双轨合流".to_string());
        snap.error = None;
        snap.url_expired = false;
    }

    let total_threads = req.max_threads.clamp(2, 64);
    let audio_threads = (total_threads / 4).clamp(1, 8);
    let video_threads = total_threads.saturating_sub(audio_threads).max(1);

    let manifest = req.manifest_kind == Some(super::ManifestKind::Hls);
    let video_is_hls = manifest || is_hls_url(&req.url);
    let audio_is_hls = manifest || is_hls_url(&audio_url);

    let video_req = DownloadRequest {
        url: req.url.clone(),
        original_url: req.original_url.clone(),
        audio_url: None,
        mcp_owner: req.mcp_owner.clone(),
        manifest_kind: None,
        variant_id: None,
        sha256: None,
        mirrors: Vec::new(),
        filename: Some(if video_is_hls {
            "video_track".to_string()
        } else {
            "video.m4s".to_string()
        }),
        save_dir: work_dir.clone(),
        max_threads: video_threads,
        user_agent: req.user_agent.clone(),
        referer: req.referer.clone(),
        cookie: req.cookie.clone(),
        extra_headers: req.extra_headers.clone(),
        speed_limit_bps: req.speed_limit_bps,
        browser_handover: false,
        handover_max_bytes: 0,
    };

    let (audio_cookie, audio_headers) = crate::security::scope_media_credentials(
        &req.url,
        &audio_url,
        req.cookie.as_deref(),
        &req.extra_headers,
    );
    let audio_req = DownloadRequest {
        url: audio_url,
        original_url: None,
        audio_url: None,
        mcp_owner: req.mcp_owner.clone(),
        manifest_kind: None,
        variant_id: None,
        sha256: None,
        mirrors: Vec::new(),
        filename: Some(if audio_is_hls {
            "audio_track".to_string()
        } else {
            "audio.m4s".to_string()
        }),
        save_dir: work_dir.clone(),
        max_threads: audio_threads,
        user_agent: req.user_agent.clone(),
        referer: req.referer.clone(),
        cookie: audio_cookie.map(str::to_owned),
        extra_headers: audio_headers,
        speed_limit_bps: req.speed_limit_bps,
        browser_handover: false,
        handover_max_bytes: 0,
    };

    let v_snap = Arc::new(Mutex::new(ProgressSnapshot::new(
        format!("{}-v", task_id),
        &video_req,
    )));
    let a_snap = Arc::new(Mutex::new(ProgressSnapshot::new(
        format!("{}-a", task_id),
        &audio_req,
    )));

    let (sub_ctrl_tx, sub_ctrl_rx) = watch::channel(ControlSignal::Run);

    let v_tid = format!("{}-v", task_id);
    let v_cfg = cfg.clone();
    let v_snap_c = v_snap.clone();
    let v_ctrl = sub_ctrl_rx.clone();
    let v_handle =
        tokio::spawn(async move { track(v_tid, video_req, v_cfg, v_snap_c, v_ctrl, video_is_hls).await });

    let a_tid = format!("{}-a", task_id);
    let a_snap_c = a_snap.clone();
    let a_handle =
        tokio::spawn(async move { track(a_tid, audio_req, cfg, a_snap_c, sub_ctrl_rx, audio_is_hls).await });

    // Aggregate live progress & forward Cancel/Pause signals until both tracks complete
    let agg_v = v_snap.clone();
    let agg_a = a_snap.clone();
    let agg_parent = snapshot_lock.clone();
    let agg_ctrl = ctrl_rx.clone();
    let agg_sub_tx = sub_ctrl_tx.clone();
    let agg_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let agg_done_c = agg_done.clone();

    let agg_task = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(120)).await;
            if agg_done_c.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            let sig = *agg_ctrl.borrow();
            if sig != ControlSignal::Run {
                let _ = agg_sub_tx.send(sig);
            }
            let vs = lock_or_recover(&agg_v).clone();
            let as_ = lock_or_recover(&agg_a).clone();
            let mut p = lock_or_recover(&agg_parent);
            p.downloaded = vs.downloaded.saturating_add(as_.downloaded);
            p.total_size = match (vs.total_size, as_.total_size) {
                (Some(vt), Some(at)) => Some(vt.saturating_add(at)),
                (Some(vt), None) => Some(vt.saturating_add(as_.downloaded)),
                (None, Some(at)) => Some(vs.downloaded.saturating_add(at)),
                (None, None) => None,
            };
            p.speed_bps = vs.speed_bps.saturating_add(as_.speed_bps);
            p.active_threads = vs.active_threads + as_.active_threads;
            p.supports_range = vs.supports_range.or(as_.supports_range);
            // Show video segments + 1 audio track bar
            let mut segs = vs.segments;
            let v_total = vs.total_size.unwrap_or(vs.downloaded);
            let a_total = as_.total_size.unwrap_or(as_.downloaded).max(1);
            segs.push(SegmentView {
                id: 9999,
                start: v_total,
                end: v_total.saturating_add(a_total).saturating_sub(1),
                done: as_.downloaded,
                state: match as_.status {
                    TaskStatus::Finished => SegmentState::Finished,
                    TaskStatus::Failed => SegmentState::Error,
                    _ => SegmentState::Downloading,
                },
            });
            p.segments = segs;
            let _ = agg_ctrl.has_changed();
        }
    });

    let (v_res, a_res) = tokio::join!(v_handle, a_handle);
    agg_done.store(true, std::sync::atomic::Ordering::Relaxed);
    agg_task.abort();

    if *ctrl_rx.borrow() == ControlSignal::Cancel {
        let mut p = lock_or_recover(&snapshot_lock);
        p.status = TaskStatus::Cancelled;
        p.active_threads = 0;
        p.speed_bps = 0;
        return Err("下载已取消".to_string());
    }

    let video_path = match v_res {
        Ok(Ok(DownloadOutcome::Completed { path, .. })) => path,
        Ok(Ok(DownloadOutcome::Paused(_))) => {
            let mut p = lock_or_recover(&snapshot_lock);
            p.status = TaskStatus::Paused;
            p.active_threads = 0;
            p.speed_bps = 0;
            return Err("双轨已暂停，续传时校验缓存".to_string());
        }
        Ok(Err(e)) => {
            let msg = format!("视频轨下载失败: {}", e);
            let mut p = lock_or_recover(&snapshot_lock);
            p.status = TaskStatus::Failed;
            p.active_threads = 0;
            p.speed_bps = 0;
            p.error = Some(msg.clone());
            return Err(msg);
        }
        Err(e) => {
            let msg = format!("视频轨任务异常: {}", e);
            let mut p = lock_or_recover(&snapshot_lock);
            p.status = TaskStatus::Failed;
            p.error = Some(msg.clone());
            return Err(msg);
        }
    };

    let audio_path = match a_res {
        Ok(Ok(DownloadOutcome::Completed { path, .. })) => path,
        Ok(Ok(DownloadOutcome::Paused(_))) => {
            return Err("双轨合流任务已暂停".to_string());
        }
        Ok(Err(e)) => {
            let msg = format!("音频轨下载失败: {}", e);
            let mut p = lock_or_recover(&snapshot_lock);
            p.status = TaskStatus::Failed;
            p.active_threads = 0;
            p.speed_bps = 0;
            p.error = Some(msg.clone());
            return Err(msg);
        }
        Err(e) => {
            let msg = format!("音频轨任务异常: {}", e);
            let mut p = lock_or_recover(&snapshot_lock);
            p.status = TaskStatus::Failed;
            p.error = Some(msg.clone());
            return Err(msg);
        }
    };

    // Mux video.m4s + audio.m4s into a single playable .mp4 with audio!
    let combined_est = fs::metadata(&video_path).map(|m| m.len()).unwrap_or(0)
        + fs::metadata(&audio_path).map(|m| m.len()).unwrap_or(0);
    let use_handover =
        should_use_browser_handover(req.browser_handover, req.handover_max_bytes, Some(combined_est));
    if let Err(space_err) = check_disk_space(&req.save_dir, combined_est, 0, use_handover) {
        let mut p = lock_or_recover(&snapshot_lock);
        p.status = TaskStatus::Failed;
        p.error = Some(space_err.clone());
        return Err(space_err);
    }

    let target_dir = if use_handover {
        req.save_dir
            .join(".turbodl-staging")
            .join(uuid::Uuid::new_v4().to_string()[..8].to_string())
    } else {
        req.save_dir.clone()
    };
    fs::create_dir_all(&target_dir).map_err(|e| format!("创建输出目录失败: {}", e))?;
    let final_path = unique_target_path(&target_dir, &final_filename);
    let temp_out = work_dir.join(format!("output.{}.tmp", uuid::Uuid::new_v4()));

    {
        let mut p = lock_or_recover(&snapshot_lock);
        p.protocol = Some("正在合成 MP4...".to_string());
        p.active_threads = 0;
        p.speed_bps = 0;
    }

    let vp_c = video_path.clone();
    let ap_c = audio_path.clone();
    let out_c = temp_out.clone();
    let mux_engine = tokio::task::spawn_blocking(move || mux_av_to_mp4(&vp_c, &ap_c, &out_c))
        .await
        .map_err(|e| format!("合流线程异常: {}", e))?
        .map_err(|e| {
            let _ = fs::remove_file(&temp_out);
            let mut p = lock_or_recover(&snapshot_lock);
            p.status = TaskStatus::Failed;
            p.error = Some(format!("音视频合成 MP4 失败: {}", e));
            format!("音视频合成 MP4 失败: {}", e)
        })?;

    if *ctrl_rx.borrow() != ControlSignal::Run {
        let _ = fs::remove_file(&temp_out);
        return Err("合流已中断，已保留轨道".into());
    }
    let final_done = finalize_file(&temp_out, &final_path)?;
    let _ = fs::remove_dir_all(&work_dir);
    delete_checkpoint_disk(&task_id);

    let final_len = fs::metadata(&final_done).map(|m| m.len()).unwrap_or(combined_est);
    let finished_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let elapsed_secs = started_at.elapsed().as_secs_f64().max(0.05);

    {
        let mut p = lock_or_recover(&snapshot_lock);
        let path_str = final_done.to_string_lossy().to_string();
        if use_handover {
            p.status = TaskStatus::Handover;
            p.handover_pending = true;
            p.staging_path = Some(path_str.clone());
        } else {
            p.status = TaskStatus::Finished;
            p.handover_pending = false;
            p.staging_path = None;
        }
        p.filename = final_done
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or(final_filename);
        p.save_path = path_str;
        p.downloaded = final_len;
        p.total_size = Some(final_len);
        p.active_threads = 0;
        p.speed_bps = 0;
        p.resumable = false;
        p.finished_at = Some(finished_ts);
        p.avg_speed_bps = Some(((final_len as f64) / elapsed_secs).round() as u64);
        p.file_exists = Some(!use_handover);
        p.protocol = Some(format!("MP4 · {}", mux_engine));
        p.segments = vec![SegmentView {
            id: 0,
            start: 0,
            end: final_len.saturating_sub(1),
            done: final_len,
            state: SegmentState::Finished,
        }];
    }

    Ok(DownloadOutcome::Completed {
        path: final_done,
        used_handover: use_handover,
    })
}

async fn track(
    id: String,
    req: DownloadRequest,
    cfg: AppConfig,
    snap: Arc<Mutex<ProgressSnapshot>>,
    ctrl: watch::Receiver<ControlSignal>,
    hls: bool,
) -> Result<DownloadOutcome, String> {
    let key = super::media::hash(req.url.as_bytes());
    let finished = req.save_dir.join(format!("{id}.complete"));
    if let Some(len) = super::media::valid(&finished, &key) {
        let mut p = lock_or_recover(&snap);
        p.downloaded = len;
        p.total_size = Some(len);
        p.status = TaskStatus::Finished;
        return Ok(DownloadOutcome::Completed {
            path: finished,
            used_handover: false,
        });
    }
    let result = if hls {
        run_hls_single_track(id, req, cfg, snap, ctrl).await?
    } else {
        let cp = super::media::http_checkpoint(&id, &req);
        run_http_download(id, req, cfg, snap, ctrl, cp).await?
    };
    if let DownloadOutcome::Completed { path, .. } = result {
        fs::rename(&path, &finished).map_err(|e| e.to_string())?;
        super::media::mark(&finished, &key).map_err(|e| e.to_string())?;
        return Ok(DownloadOutcome::Completed {
            path: finished,
            used_handover: false,
        });
    }
    Ok(result)
}
