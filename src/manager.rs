use crate::config::AppConfig;
use crate::downloader::media;
use crate::downloader::{
    apply_crash_rollback, checkpoint_file_path, checkpoints_dir, delete_checkpoint_disk,
    is_presigned_url_expired, probe_replacement_url, run_download, sanitize_filename,
    save_checkpoint_disk, unique_target_path, ControlSignal, DownloadOutcome, DownloadRequest,
    ProgressSnapshot, ReplacementCheck, ResumeCheckpoint, TaskStatus,
};
use crate::security::{
    constant_time_eq, generate_random_hex_token, is_dangerous_executable_path, lock_or_recover,
};
use axum::http::StatusCode;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::watch;

#[path = "manager_queue.rs"]
mod queue;

const MAX_HISTORY_ENTRIES: usize = 300;
const HANDOVER_TOKEN_TTL_SECS: u64 = 45;

struct TaskEntry {
    req: DownloadRequest,
    snapshot: Arc<Mutex<ProgressSnapshot>>,
    ctrl_tx: watch::Sender<ControlSignal>,
    checkpoint: Option<ResumeCheckpoint>,
    handover_started: bool,
    handover_token: Option<(String, Instant)>,
    running_spawned: bool,
    queued_order: u64,
}

#[derive(Clone)]
pub struct DownloadManager {
    config: Arc<Mutex<AppConfig>>,
    tasks: Arc<Mutex<HashMap<String, TaskEntry>>>,
    next_order: Arc<AtomicU64>,
    queue_file: Option<Arc<Mutex<queue::QueueFile>>>,
}

impl DownloadManager {
    pub fn new(config: AppConfig) -> Self {
        let mgr = Self {
            config: Arc::new(Mutex::new(config)),
            tasks: Arc::new(Mutex::new(HashMap::new())),
            next_order: Arc::new(AtomicU64::new(1)),
            queue_file: Some(Arc::new(Mutex::new(queue::QueueFile::new(
                checkpoints_dir().join("queue-v1.bin"),
            )))),
        };
        mgr.load_history();

        mgr.load_checkpoints();
        for (id, req, refresh) in media::restore() {
            if crate::security::validate_task_save_dir(
                &req.save_dir,
                &PathBuf::from(&mgr.get_config().download_dir),
            )
            .is_err()
            {
                continue;
            }
            let mut snap = ProgressSnapshot::new(id.clone(), &req);
            snap.status = TaskStatus::Paused;
            snap.resumable = true;
            snap.url_expired = refresh;
            snap.error = Some(
                if refresh {
                    "请换链并重新授权，已保留媒体缓存"
                } else {
                    "恢复后将重新校验媒体分片"
                }
                .into(),
            );
            let (ctrl_tx, _) = watch::channel(ControlSignal::Pause);
            lock_or_recover(&mgr.tasks).insert(
                id,
                TaskEntry {
                    req,
                    snapshot: Arc::new(Mutex::new(snap)),
                    ctrl_tx,
                    checkpoint: None,
                    handover_started: false,
                    handover_token: None,
                    running_spawned: false,
                    queued_order: mgr.next_order.fetch_add(1, Ordering::SeqCst),
                },
            );
        }
        mgr.restore_queue();
        mgr
    }

    #[cfg(test)]
    pub fn new_isolated(config: AppConfig) -> Self {
        Self {
            config: Arc::new(Mutex::new(config)),
            tasks: Arc::new(Mutex::new(HashMap::new())),
            next_order: Arc::new(AtomicU64::new(1)),
            queue_file: None,
        }
    }

    #[cfg(test)]
    pub fn insert_mock_handover_for_test(
        &self,
        id: &str,
        staged_path: PathBuf,
        filename: &str,
    ) -> String {
        let tok = generate_random_hex_token();
        let req = DownloadRequest {
            url: "http://127.0.0.1/mock".to_string(),
            original_url: None,
            audio_url: None,
            mcp_owner: None,
            manifest_kind: None,
            variant_id: None,
            sha256: None,
            mirrors: Vec::new(),
            filename: Some(filename.to_string()),
            save_dir: staged_path.parent().unwrap_or(Path::new(".")).to_path_buf(),
            max_threads: 1,
            user_agent: None,
            referer: None,
            cookie: None,
            extra_headers: HashMap::new(),
            speed_limit_bps: 0,
            browser_handover: true,
            handover_max_bytes: 0,
        };
        let mut snap = ProgressSnapshot::new(id.to_string(), &req);
        snap.status = TaskStatus::Handover;
        snap.handover_pending = true;
        snap.handover_token = Some(tok.clone());
        snap.staging_path = Some(staged_path.to_string_lossy().to_string());
        let (ctrl_tx, _) = watch::channel(ControlSignal::Run);
        let mut map = lock_or_recover(&self.tasks);
        map.insert(
            id.to_string(),
            TaskEntry {
                req,
                snapshot: Arc::new(Mutex::new(snap)),
                ctrl_tx,
                checkpoint: None,
                handover_started: false,
                handover_token: Some((
                    tok.clone(),
                    Instant::now() + Duration::from_secs(HANDOVER_TOKEN_TTL_SECS),
                )),
                running_spawned: false,
                queued_order: 0,
            },
        );
        tok
    }

    fn history_path() -> PathBuf {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".turbo-dl")
            .join("history.json")
    }

    fn load_history(&self) {
        let path = Self::history_path();
        let raw = match fs::read_to_string(&path) {
            Ok(s) => s,
            Err(_) => return,
        };
        let list: Vec<ProgressSnapshot> = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(_) => return,
        };
        let cfg = self.get_config();
        let mut map = lock_or_recover(&self.tasks);
        for mut snap in list.into_iter().take(MAX_HISTORY_ENTRIES) {
            if matches!(
                snap.status,
                TaskStatus::Running
                    | TaskStatus::Queued
                    | TaskStatus::Paused
                    | TaskStatus::Handover
            ) {
                continue;
            }
            snap.active_threads = 0;
            snap.speed_bps = 0;
            snap.handover_pending = false;
            snap.handover_token = None;
            snap.staging_path = None;
            snap.resumable = false;
            if snap.status == TaskStatus::Finished {
                snap.file_exists =
                    Some(!snap.save_path.is_empty() && Path::new(&snap.save_path).is_file());
            }
            let (ctrl_tx, _) = watch::channel(ControlSignal::Cancel);
            let req = DownloadRequest {
                url: snap.url.clone(),
                original_url: None,
                audio_url: None,
                mcp_owner: None,
                manifest_kind: None,
                variant_id: None,
                sha256: snap.expected_sha256.clone(),
                mirrors: Vec::new(),
                filename: Some(snap.filename.clone()),
                save_dir: PathBuf::from(&cfg.download_dir),
                max_threads: snap.max_threads.clamp(1, 64),
                user_agent: None,
                referer: snap.referer.clone(),
                cookie: None,
                extra_headers: HashMap::new(),
                speed_limit_bps: cfg.speed_limit_bps,
                browser_handover: false,
                handover_max_bytes: 0,
            };
            map.insert(
                snap.id.clone(),
                TaskEntry {
                    req,
                    snapshot: Arc::new(Mutex::new(snap)),
                    ctrl_tx,
                    checkpoint: None,
                    handover_started: false,
                    handover_token: None,
                    running_spawned: false,
                    queued_order: 0,
                },
            );
        }
    }

    /// Scan `~/.turbo-dl/checkpoints/*.json` on engine startup to restore interrupted/paused tasks across reboots!
    fn load_checkpoints(&self) {
        let dir = checkpoints_dir();
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => return,
        };

        let mut map = lock_or_recover(&self.tasks);
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(raw) = fs::read(&path) else { continue };
            let Some(mut cp) = crate::vault::decode::<ResumeCheckpoint>(&raw) else {
                continue;
            };
            if !media::safe_id(&cp.task_id) && cp.task_id != "cli" {
                continue;
            }
            if cp.task_id.ends_with("-v") || cp.task_id.ends_with("-a") {
                continue;
            }
            if path != checkpoint_file_path(&cp.task_id)
                || cp.temp_path.is_symlink()
                || cp.final_path.is_symlink()
            {
                continue;
            }
            if crate::vault::legacy(&raw) {
                save_checkpoint_disk(&cp);
            }
            if !cp.temp_path.is_file() || cp.total_size.is_none() {
                let _ = fs::remove_file(&path);
                continue;
            }

            // Conservative 64 KiB rollback on incomplete segments guards against unexpected power-off page cache loss.
            apply_crash_rollback(&mut cp);

            let expired = cp
                .original_url
                .as_deref()
                .map(|o| o.is_empty() || o == cp.effective_url)
                .unwrap_or(true)
                && is_presigned_url_expired(&cp.effective_url);

            let snap = ProgressSnapshot {
                browser_retry_allowed: false,
                expected_sha256: cp.sha256.clone(),
                id: cp.task_id.clone(),
                url: cp.url.clone(),
                effective_url: cp.effective_url.clone(),
                filename: cp.filename.clone(),
                save_path: cp.final_path.to_string_lossy().to_string(),
                status: TaskStatus::Paused,
                total_size: cp.total_size,
                downloaded: cp.downloaded,
                speed_bps: 0,
                retry_seconds: 0,
                active_threads: 0,
                max_threads: cp.max_threads.clamp(1, 64),
                supports_range: cp.supports_range,
                error: if expired {
                    Some("断点缓存已恢复，但原临时链接已过期；请点「换链续传」继续下载".to_string())
                } else {
                    None
                },
                segments: cp.segments.clone(),
                created_at: cp.created_at,
                referer: cp.referer.clone(),
                url_expired: expired,
                resumable: true,
                handover_pending: false,
                handover_token: None,
                staging_path: None,
                finished_at: None,
                avg_speed_bps: None,
                file_exists: None,
                protocol: None,
            };

            let req = DownloadRequest {
                url: cp.url.clone(),
                original_url: cp.original_url.clone(),
                audio_url: None,
                mcp_owner: cp.mcp_owner.clone(),
                manifest_kind: None,
                variant_id: None,
                sha256: cp.sha256.clone(),
                mirrors: Vec::new(),
                filename: Some(cp.filename.clone()),
                save_dir: cp.save_dir.clone(),
                max_threads: cp.max_threads.clamp(1, 64),
                user_agent: cp.user_agent.clone(),
                referer: cp.referer.clone(),
                cookie: None,
                extra_headers: cp.extra_headers.clone(),
                speed_limit_bps: cp.speed_limit_bps,
                browser_handover: cp.browser_handover,
                handover_max_bytes: cp.handover_max_bytes,
            };

            let (ctrl_tx, _) = watch::channel(ControlSignal::Pause);
            map.insert(
                cp.task_id.clone(),
                TaskEntry {
                    req,
                    snapshot: Arc::new(Mutex::new(snap)),
                    ctrl_tx,
                    checkpoint: Some(cp),
                    handover_started: false,
                    handover_token: None,
                    running_spawned: false,
                    queued_order: 0,
                },
            );
        }
    }

    fn save_history(&self) {
        let list: Vec<ProgressSnapshot> = self
            .list_tasks()
            .into_iter()
            .filter(|t| {
                matches!(
                    t.status,
                    TaskStatus::Finished | TaskStatus::Failed | TaskStatus::Cancelled
                ) && !t.resumable
            })
            .map(|mut s| {
                s.url = media::clean_url(&s.url);
                s.effective_url = media::clean_url(&s.effective_url);
                s.referer = None;
                s.error = s.error.map(|e| media::redact(&e));
                s
            })
            .take(MAX_HISTORY_ENTRIES)
            .collect();
        let path = Self::history_path();
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_vec(&list) {
            let _ = media::atomic(&path, &json);
        }
    }

    pub fn get_config(&self) -> AppConfig {
        lock_or_recover(&self.config).clone()
    }

    pub fn update_config(&self, mut new_cfg: AppConfig) -> Result<AppConfig, String> {
        new_cfg.sanitize();
        new_cfg.save().map_err(|e| format!("保存配置失败: {}", e))?;
        {
            let mut guard = lock_or_recover(&self.config);
            *guard = new_cfg.clone();
        }
        // If user increased max_concurrent_tasks, immediately start waiting queued tasks!
        self.schedule_next();
        Ok(new_cfg)
    }

    pub fn add_task(&self, req: DownloadRequest) -> (ProgressSnapshot, bool) {
        let (snap, created) = self.enqueue_task_inner(req);
        self.schedule_next();
        (self.get_task(&snap.id).unwrap_or(snap), created)
    }

    pub fn add_tasks_batch(&self, reqs: Vec<DownloadRequest>) -> Vec<ProgressSnapshot> {
        let mut ids = Vec::with_capacity(reqs.len());
        for req in reqs {
            let (snap, _) = self.enqueue_task_inner(req);
            ids.push(snap.id);
        }
        self.schedule_next();
        ids.into_iter()
            .filter_map(|id| self.get_task(&id))
            .collect()
    }

    fn enqueue_task_inner(&self, mut req: DownloadRequest) -> (ProgressSnapshot, bool) {
        let cfg = self.get_config();
        if req.save_dir.as_os_str().is_empty() {
            req.save_dir = PathBuf::from(&cfg.download_dir);
        }
        if req.max_threads == 0 {
            req.max_threads = cfg.default_threads;
        }
        req.max_threads = req.max_threads.clamp(1, 64);
        if cfg.classify && req.save_dir == PathBuf::from(&cfg.download_dir) {
            let guessed = crate::downloader::infer_filename_from_url(&req.url);
            let name = req.filename.as_deref().unwrap_or(&guessed);
            let ext = Path::new(name)
                .extension()
                .and_then(|v| v.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let category = match ext.as_str() {
                "mp4" | "mkv" | "mpd" | "m3u8" | "webm" | "mov" => "视频",
                "mp3" | "aac" | "m4a" | "flac" | "wav" => "音频",
                "jpg" | "jpeg" | "webp" | "png" | "avif" => "图片",
                "pdf" | "doc" | "docx" | "xlsx" | "pptx" | "txt" | "epub" => "文档",
                "zip" | "rar" | "7z" | "gz" => "压缩包",
                _ => "其他",
            };
            let child = req.save_dir.join(category);
            if crate::security::validate_task_save_dir(&child, &req.save_dir).is_ok() {
                req.save_dir = child;
                req.browser_handover = false;
            }
        }

        let id = uuid::Uuid::new_v4().to_string();
        let snapshot = Arc::new(Mutex::new(ProgressSnapshot::new(id.clone(), &req)));
        let (ctrl_tx, _ctrl_rx) = watch::channel(ControlSignal::Run);
        let order = self.next_order.fetch_add(1, Ordering::SeqCst);

        let initial = lock_or_recover(&snapshot).clone();
        {
            let mut map = lock_or_recover(&self.tasks);
            if let Some(existing) = map.values().find(|e| {
                e.req.mcp_owner == req.mcp_owner
                    && e.req.url == req.url
                    && e.req.audio_url == req.audio_url
                    && e.req.stream_format() == req.stream_format()
                    && e.req.variant_id == req.variant_id
                    && e.req.sha256 == req.sha256
                    && e.req.mirrors == req.mirrors
                    && e.req.filename == req.filename
                    && e.req.save_dir == req.save_dir
                    && e.req.cookie == req.cookie
                    && e.req.extra_headers == req.extra_headers
                    && e.req.referer == req.referer
                    && e.req.browser_handover == req.browser_handover
                    && matches!(
                        lock_or_recover(&e.snapshot).status,
                        TaskStatus::Running | TaskStatus::Queued
                    )
            }) {
                return (lock_or_recover(&existing.snapshot).clone(), false);
            }
            map.insert(
                id,
                TaskEntry {
                    req,
                    snapshot,
                    ctrl_tx,
                    checkpoint: None,
                    handover_started: false,
                    handover_token: None,
                    running_spawned: false,
                    queued_order: order,
                },
            );
        }
        (initial, true)
    }

    /// Promote waiting `Queued` tasks into `Running` up to `config.max_concurrent_tasks`.
    pub fn schedule_next(&self) {
        let cfg = self.get_config();
        let max_concurrent = cfg.max_concurrent_tasks.clamp(1, 10);
        let mut to_launch = Vec::new();

        {
            let mut map = lock_or_recover(&self.tasks);
            let mut active_running = map.values().filter(|e| e.running_spawned).count();

            while active_running < max_concurrent {
                let next_id = map
                    .iter()
                    .filter(|(_, e)| {
                        !e.running_spawned
                            && lock_or_recover(&e.snapshot).status == TaskStatus::Queued
                    })
                    .min_by_key(|(_, e)| e.queued_order)
                    .map(|(id, _)| id.clone());

                let Some(id) = next_id else {
                    break;
                };
                if let Some(entry) = map.get_mut(&id) {
                    entry.running_spawned = true;
                    let (new_tx, new_rx) = watch::channel(ControlSignal::Run);
                    entry.ctrl_tx = new_tx;
                    let cp = entry.checkpoint.take();
                    {
                        let mut snap = lock_or_recover(&entry.snapshot);
                        snap.status = TaskStatus::Running;
                        snap.error = None;
                    }
                    to_launch.push((
                        id,
                        entry.req.clone(),
                        cfg.clone(),
                        entry.snapshot.clone(),
                        new_rx,
                        cp,
                    ));
                    active_running += 1;
                }
            }
        }

        self.persist_queue();
        for (id, req, cfg_i, snapshot, ctrl_rx, cp) in to_launch {
            self.spawn_task_runner(id, req, cfg_i, snapshot, ctrl_rx, cp);
        }
    }

    pub fn prioritize(&self, id: &str) -> bool {
        self.move_queued(id, None)
    }

    // Resolve both endpoints while holding the same lock used by schedule_next.
    // New arrivals and tasks hidden by a popup filter retain their relative order.
    pub fn move_queued(&self, id: &str, anchor: Option<(&str, bool)>) -> bool {
        let mut map = lock_or_recover(&self.tasks);
        let mut pending: Vec<_> = map
            .iter_mut()
            .filter(|(_, e)| {
                !e.running_spawned
                    && matches!(
                        lock_or_recover(&e.snapshot).status,
                        TaskStatus::Queued | TaskStatus::Paused
                    )
            })
            .collect();
        pending.sort_by_key(|(_, e)| e.queued_order);
        let Some(from) = pending.iter().position(|(key, _)| key.as_str() == id) else {
            return false;
        };
        let moved = pending.remove(from);
        let to = match anchor {
            None => 0,
            Some((target, after)) => {
                let Some(index) = pending.iter().position(|(key, _)| key.as_str() == target) else {
                    return false;
                };
                index + usize::from(after)
            }
        };
        pending.insert(to, moved);
        for (_, e) in pending {
            e.queued_order = self.next_order.fetch_add(1, Ordering::SeqCst);
        }
        drop(map);
        self.save_queue().is_ok()
    }

    /// Force-start a queued task immediately, bypassing `max_concurrent_tasks`.
    pub fn start_task_now(&self, id: &str) -> Result<ProgressSnapshot, String> {
        let cfg = self.get_config();
        let launch = {
            let mut map = lock_or_recover(&self.tasks);
            let entry = map.get_mut(id).ok_or_else(|| "任务不存在".to_string())?;
            let status = lock_or_recover(&entry.snapshot).status;
            if entry.running_spawned || status != TaskStatus::Queued {
                return Ok(lock_or_recover(&entry.snapshot).clone());
            }
            entry.running_spawned = true;
            let (new_tx, new_rx) = watch::channel(ControlSignal::Run);
            entry.ctrl_tx = new_tx;
            let cp = entry.checkpoint.take();
            {
                let mut snap = lock_or_recover(&entry.snapshot);
                snap.status = TaskStatus::Running;
                snap.error = None;
            }
            (entry.req.clone(), entry.snapshot.clone(), new_rx, cp)
        };
        self.persist_queue();
        self.spawn_task_runner(
            id.to_string(),
            launch.0,
            cfg,
            launch.1.clone(),
            launch.2,
            launch.3,
        );
        let out = lock_or_recover(&launch.1).clone();
        Ok(out)
    }

    fn spawn_task_runner(
        &self,
        id: String,
        req: DownloadRequest,
        cfg: AppConfig,
        snapshot: Arc<Mutex<ProgressSnapshot>>,
        ctrl_rx: watch::Receiver<ControlSignal>,
        resume_from: Option<ResumeCheckpoint>,
    ) {
        let mgr = self.clone();
        let mut cfg = cfg;
        if req.mcp_owner.is_some() {
            cfg.restrict_network();
        }
        let task_id_for_cb = id.clone();
        tokio::spawn(async move {
            let _transfer = crate::downloader::budget::Transfer::begin();
            let media_task = media::is_media(&req);
            let res = match if media_task {
                media::save(&id, &req)
            } else {
                Ok(())
            } {
                Ok(()) => {
                    run_download(
                        id.clone(),
                        req.clone(),
                        cfg,
                        snapshot.clone(),
                        ctrl_rx.clone(),
                        resume_from,
                    )
                    .await
                }
                Err(e) => Err(e),
            };
            if media_task {
                if matches!(res, Ok(DownloadOutcome::Completed { .. })) {
                    media::forget(&id);
                } else if *ctrl_rx.borrow() == ControlSignal::Cancel {
                    let mut s = lock_or_recover(&snapshot);
                    s.status = TaskStatus::Cancelled;
                    s.resumable = false;
                } else {
                    let mut s = lock_or_recover(&snapshot);
                    s.resumable = true;
                    s.speed_bps = 0;
                    s.active_threads = 0;
                    if *ctrl_rx.borrow() == ControlSignal::Pause {
                        s.status = TaskStatus::Paused;
                        s.error = None;
                    } else if let Err(ref e) = res {
                        s.status = if e.contains("空间不足") || e.contains("os error 112") {
                            TaskStatus::Paused
                        } else {
                            TaskStatus::Failed
                        };
                        s.error = Some(e.clone());
                    }
                }
            }
            {
                let mut map = lock_or_recover(&mgr.tasks);
                if let Some(entry) = map.get_mut(&task_id_for_cb) {
                    if let Ok(DownloadOutcome::Paused(cp)) = &res {
                        entry.checkpoint = Some(cp.clone());
                    }
                    if let Err(e) = &res {
                        let mut snap = lock_or_recover(&entry.snapshot);
                        if snap.status == TaskStatus::Running {
                            snap.status = TaskStatus::Failed;
                            snap.error = Some(e.clone());
                            snap.active_threads = 0;
                            snap.speed_bps = 0;
                        }
                    }
                    entry.running_spawned = false;
                }
            }
            if media_task && *ctrl_rx.borrow() == ControlSignal::Cancel {
                media::discard(&id, &req.save_dir);
            }
            match res {
                Ok(DownloadOutcome::Paused(_)) => {}
                Ok(DownloadOutcome::Completed { used_handover, .. }) => {
                    if used_handover {
                        // Issue a single-use short-lived token so only the authorized extension can stream the staged file.
                        let tok = generate_random_hex_token();
                        {
                            let mut map = lock_or_recover(&mgr.tasks);
                            if let Some(entry) = map.get_mut(&task_id_for_cb) {
                                entry.handover_token = Some((
                                    tok.clone(),
                                    Instant::now() + Duration::from_secs(HANDOVER_TOKEN_TTL_SECS),
                                ));
                                lock_or_recover(&entry.snapshot).handover_token = Some(tok);
                            }
                        }
                        let mgr_fb = mgr.clone();
                        let tid = task_id_for_cb.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_secs(35)).await;
                            let should_fallback = {
                                let map = lock_or_recover(&mgr_fb.tasks);
                                map.get(&tid).map(|e| {
                                    let s = lock_or_recover(&e.snapshot);
                                    s.status == TaskStatus::Handover && !e.handover_started
                                })
                            };
                            if should_fallback == Some(true) {
                                let _ = mgr_fb.fallback_handover(&tid);
                            }
                        });
                    } else {
                        mgr.save_history();
                    }
                }
                Err(_) => {
                    // If a partial checkpoint was saved on failure, keep it loaded in TaskEntry for resume/replace-url.
                    let cp_path = checkpoint_file_path(&task_id_for_cb);
                    if let Ok(raw) = fs::read(&cp_path) {
                        if let Some(cp) = crate::vault::decode::<ResumeCheckpoint>(&raw) {
                            let mut map = lock_or_recover(&mgr.tasks);
                            if let Some(entry) = map.get_mut(&task_id_for_cb) {
                                entry.checkpoint = Some(cp);
                            }
                        }
                    }
                    mgr.save_history();
                }
            }
            // Freeing a concurrency slot immediately wakes the next queued task!
            mgr.schedule_next();
        });
    }

    pub fn pause_task(&self, id: &str) -> Result<ProgressSnapshot, String> {
        let mut map = lock_or_recover(&self.tasks);
        let entry = map.get_mut(id).ok_or_else(|| "任务不存在".to_string())?;
        let mut snap = lock_or_recover(&entry.snapshot);
        if !matches!(snap.status, TaskStatus::Running | TaskStatus::Queued) {
            return Err("当前状态无法暂停".to_string());
        }
        if snap.status == TaskStatus::Queued && !entry.running_spawned {
            snap.status = TaskStatus::Paused;
            snap.active_threads = 0;
            snap.speed_bps = 0;
            return Ok(snap.clone());
        }
        let _ = entry.ctrl_tx.send(ControlSignal::Pause);
        Ok(snap.clone())
    }

    /// Gracefully pause all running/queued tasks before engine shutdown or Windows reboot so checkpoints persist on disk!
    pub fn pause_all_for_shutdown(&self) {
        self.pause_all();
    }

    pub fn pause_all(&self) {
        let map = lock_or_recover(&self.tasks);
        for entry in map.values() {
            let mut snap = lock_or_recover(&entry.snapshot);
            if entry.running_spawned && snap.status == TaskStatus::Running {
                let _ = entry.ctrl_tx.send(ControlSignal::Pause);
            } else if snap.status == TaskStatus::Queued {
                snap.status = TaskStatus::Paused;
            }
        }
    }

    fn prepare_resume(entry: &mut TaskEntry) -> Result<(), String> {
        let (status, is_resumable) = {
            let s = lock_or_recover(&entry.snapshot);
            (s.status, s.resumable)
        };
        if status != TaskStatus::Paused && !(status == TaskStatus::Failed && is_resumable) {
            return Err("该任务未处于可续传状态".to_string());
        }
        if entry.running_spawned {
            return Err("正在保存断点，请稍后重试".into());
        }
        if media::is_media(&entry.req) && lock_or_recover(&entry.snapshot).url_expired {
            return Err("请换链并重新授权".into());
        }
        let cp = &entry.checkpoint;
        let check_url = cp
            .as_ref()
            .map(|c| c.effective_url.as_str())
            .unwrap_or(entry.req.url.as_str());
        let has_permanent_origin = entry
            .req
            .original_url
            .as_deref()
            .map(|o| !o.is_empty() && o != check_url)
            .unwrap_or(false);
        if !has_permanent_origin && is_presigned_url_expired(check_url) {
            // Keep the checkpoint & .turbodl intact so user can click「换链续传」!
            let mut snap = lock_or_recover(&entry.snapshot);
            snap.url_expired = true;
            snap.error = Some(
                "该限时签名链接已过期（断点缓存已保留），请点击「🔄 换链续传」继续下载".to_string(),
            );
            return Err(
                "原限时签名链接已过期（断点已保留），请点击「🔄 换链续传」继续下载".to_string(),
            );
        }
        entry.running_spawned = false;

        let mut snap = lock_or_recover(&entry.snapshot);
        snap.status = TaskStatus::Queued;
        snap.error = None;
        snap.url_expired = false;

        Ok(())
    }

    // Make all eligible jobs runnable before the scheduler consumes the first slot.
    pub fn resume_all(&self) -> usize {
        let mut skipped = 0;
        {
            let mut map = lock_or_recover(&self.tasks);
            for e in map.values_mut() {
                let paused = lock_or_recover(&e.snapshot).status == TaskStatus::Paused;
                if paused && Self::prepare_resume(e).is_err() {
                    skipped += 1;
                }
            }
        }
        self.schedule_next();
        skipped
    }

    pub fn resume_task(&self, id: &str) -> Result<ProgressSnapshot, String> {
        {
            let mut map = lock_or_recover(&self.tasks);
            let entry = map.get_mut(id).ok_or_else(|| "任务不存在".to_string())?;
            Self::prepare_resume(entry)?;
        }

        self.schedule_next();
        self.get_task(id).ok_or_else(|| "任务不存在".to_string())
    }

    /// Replace an expired/broken URL on a paused or failed resumable task and resume from the exact checkpoint!
    pub async fn replace_url_and_resume(
        &self,
        id: &str,
        new_url: String,
        new_audio_url: Option<String>,
        new_original_url: Option<String>,
        new_referer: Option<String>,
        new_cookie: Option<String>,
        new_ua: Option<String>,
        new_extra_headers: Option<HashMap<String, String>>,
    ) -> Result<ProgressSnapshot, String> {
        let trimmed = new_url.trim().to_string();
        if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") {
            return Err("仅支持 http:// 或 https:// 下载链接".to_string());
        }

        let mut cfg = self.get_config();

        {
            let mut map = lock_or_recover(&self.tasks);
            if let Some(e) = map.get_mut(id) {
                if e.req.mcp_owner.is_some() {
                    cfg.restrict_network();
                    if !crate::security::public_url(&trimmed) {
                        return Err("仅允许访问公网下载地址".into());
                    }
                }
                if media::is_media(&e.req) {
                    let mut s = lock_or_recover(&e.snapshot);
                    if e.running_spawned
                        || !matches!(s.status, TaskStatus::Paused | TaskStatus::Failed)
                    {
                        return Err("请先暂停媒体任务".into());
                    }
                    if crate::downloader::is_hls_url(&trimmed)
                        != crate::downloader::is_hls_url(&e.req.url)
                        || crate::downloader::is_dash_url(&trimmed)
                            != crate::downloader::is_dash_url(&e.req.url)
                    {
                        return Err("清单类型不一致".into());
                    }
                    if e.req.audio_url.is_some()
                        && media::clean_url(&e.req.url) != media::clean_url(&trimmed)
                    {
                        return Err("双轨换链须匹配原视频".into());
                    }
                    if let Some(a) = new_audio_url {
                        let Some(previous) = &e.req.audio_url else {
                            return Err("当前任务没有独立音轨".into());
                        };
                        if !a.starts_with("https://") && !a.starts_with("http://")
                            || media::clean_url(&a) != media::clean_url(previous)
                        {
                            return Err("音轨地址不匹配".into());
                        }
                        e.req.audio_url = Some(a);
                    }
                    e.req.url = trimmed;
                    e.req.original_url = new_original_url;
                    e.req.cookie = new_cookie;
                    e.req.referer = new_referer;
                    e.req.user_agent = new_ua;
                    e.req.extra_headers = new_extra_headers.unwrap_or_default();
                    s.url_expired = false;
                    s.resumable = true;
                    e.checkpoint = None;
                    drop(s);
                    drop(map);
                    return self.resume_task(id);
                }
            }
        }
        let (
            expected_size,
            expected_etag,
            expected_last_modified,
            has_sha256,
            downloaded,
            temp_path,
            segments,
            fallback_ua,
        ) = {
            let map = lock_or_recover(&self.tasks);
            let entry = map.get(id).ok_or_else(|| "任务不存在".to_string())?;
            let snap = lock_or_recover(&entry.snapshot);
            if matches!(snap.status, TaskStatus::Running | TaskStatus::Handover) {
                return Err("任务正在运行中，请先暂停再换链".to_string());
            }
            let cp = entry
                .checkpoint
                .as_ref()
                .ok_or_else(|| "该任务没有可用的断点缓存，请直接重新下载".to_string())?;
            if !cp.temp_path.is_file() {
                return Err("断点缓存文件 .turbodl 已丢失，无法换链续传".to_string());
            }
            (
                cp.total_size,
                cp.etag.clone(),
                cp.last_modified.clone(),
                cp.sha256.is_some() || entry.req.sha256.is_some(),
                cp.downloaded,
                cp.temp_path.clone(),
                cp.segments.clone(),
                entry.req.user_agent.clone(),
            )
        };

        let ua_to_use = new_ua.clone().or(fallback_ua);
        let ref_to_use = new_referer.clone();
        let extra_to_use = new_extra_headers.unwrap_or_default();

        // Probe new URL & verify remote size, reliable validators, Range support and sampled bytes!
        let check = ReplacementCheck {
            expected_size,
            expected_etag: expected_etag.as_deref(),
            expected_last_modified: expected_last_modified.as_deref(),
            has_sha256,
            downloaded,
            temp_path: &temp_path,
            segments: &segments,
        };
        let probed = probe_replacement_url(
            &cfg,
            &trimmed,
            ua_to_use.as_deref(),
            ref_to_use.as_deref(),
            new_cookie.as_deref(),
            &extra_to_use,
            &check,
        )
        .await?;
        let probed_final_url = probed.final_url;

        let (req, snapshot, cp, ctrl_rx) = {
            let mut map = lock_or_recover(&self.tasks);
            let entry = map.get_mut(id).ok_or_else(|| "任务不存在".to_string())?;
            let mut cp = entry
                .checkpoint
                .take()
                .ok_or_else(|| "断点缓存已不可用".to_string())?;

            cp.url = trimmed.clone();
            cp.original_url = new_original_url.clone();
            cp.effective_url = probed_final_url.clone();
            cp.referer = ref_to_use.clone();
            if cp.etag.is_none() {
                cp.etag = probed.etag;
            }
            if cp.last_modified.is_none() {
                cp.last_modified = probed.last_modified;
            }
            cp.extra_headers.clear();
            if let Some(ref u) = ua_to_use {
                cp.user_agent = Some(u.clone());
            }
            save_checkpoint_disk(&cp);

            entry.req.url = trimmed.clone();
            entry.req.original_url = new_original_url;
            entry.req.referer = ref_to_use;
            entry.req.cookie = new_cookie;
            if let Some(u) = ua_to_use {
                entry.req.user_agent = Some(u);
            }
            entry.req.extra_headers = extra_to_use;

            {
                let mut snap = lock_or_recover(&entry.snapshot);
                snap.url = trimmed;
                snap.effective_url = probed_final_url;
                snap.url_expired = false;
                snap.error = None;
                snap.status = TaskStatus::Running;
            }

            let (new_tx, new_rx) = watch::channel(ControlSignal::Run);
            entry.ctrl_tx = new_tx;
            // Launch refreshed URL immediately so short-lived signed URLs don't expire waiting in queue!
            entry.running_spawned = true;
            (entry.req.clone(), entry.snapshot.clone(), cp, new_rx)
        };

        self.spawn_task_runner(
            id.to_string(),
            req,
            cfg,
            snapshot.clone(),
            ctrl_rx,
            Some(cp),
        );
        let out = lock_or_recover(&snapshot).clone();
        Ok(out)
    }

    pub fn begin_handover_stream(
        &self,
        id: &str,
        provided_token: Option<&str>,
    ) -> Result<(PathBuf, String), (StatusCode, String)> {
        let mut map = lock_or_recover(&self.tasks);
        let entry = map
            .get_mut(id)
            .ok_or_else(|| (StatusCode::NOT_FOUND, "任务不存在".to_string()))?;

        let valid_token = match (&entry.handover_token, provided_token) {
            (Some((expected, exp_at)), Some(got)) if Instant::now() <= *exp_at => {
                constant_time_eq(expected, got.trim())
            }
            _ => false,
        };
        if !valid_token {
            return Err((
                StatusCode::UNAUTHORIZED,
                "缺少、过期或无效的一次性回环令牌".to_string(),
            ));
        }

        let mut snap = lock_or_recover(&entry.snapshot);
        let staging = snap.staging_path.as_ref().ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                "该任务没有待回传的暂存文件".to_string(),
            )
        })?;
        let path = PathBuf::from(staging);
        if !path.is_file() {
            return Err((
                StatusCode::NOT_FOUND,
                "暂存文件不存在或已被清理".to_string(),
            ));
        }
        // Single-use token: consume immediately upon starting stream!
        entry.handover_token = None;
        snap.handover_token = None;
        entry.handover_started = true;
        Ok((path, snap.filename.clone()))
    }

    pub fn complete_handover(
        &self,
        id: &str,
        browser_path: Option<String>,
    ) -> Result<ProgressSnapshot, String> {
        // Keep the staging file until the browser's destination has the exact size.
        let verified = {
            let map = lock_or_recover(&self.tasks);
            let entry = map.get(id).ok_or_else(|| "任务不存在".to_string())?;
            let snap = lock_or_recover(&entry.snapshot);
            if snap.status != TaskStatus::Handover {
                return Ok(snap.clone());
            }
            snap.staging_path
                .as_deref()
                .zip(browser_path.as_deref())
                .map(|(src, dst)| (PathBuf::from(src), PathBuf::from(dst)))
        }
        .is_some_and(|(src, dst)| {
            dst.is_absolute()
                && src != dst
                && src.canonicalize().ok() != dst.canonicalize().ok()
                && src
                    .metadata()
                    .ok()
                    .zip(dst.metadata().ok())
                    .is_some_and(|(a, b)| a.is_file() && b.is_file() && a.len() == b.len())
        });
        if !verified {
            return self.fallback_handover(id);
        }
        let (staging_to_delete, updated) = {
            let mut map = lock_or_recover(&self.tasks);
            let entry = map.get_mut(id).ok_or_else(|| "任务不存在".to_string())?;
            entry.handover_token = None;
            let mut snap = lock_or_recover(&entry.snapshot);
            if snap.status != TaskStatus::Handover {
                return Ok(snap.clone());
            }
            let staging = snap.staging_path.take().map(PathBuf::from);
            snap.handover_pending = false;
            snap.handover_token = None;
            snap.status = TaskStatus::Finished;
            if let Some(bp) = browser_path.filter(|s| !s.trim().is_empty()) {
                if let Some(n) = Path::new(&bp).file_name() {
                    snap.filename = n.to_string_lossy().into_owned();
                }
                snap.save_path = bp;
            }
            if snap.finished_at.is_none() {
                snap.finished_at = Some(
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs(),
                );
            }
            snap.file_exists =
                Some(!snap.save_path.is_empty() && Path::new(&snap.save_path).is_file());
            (staging, snap.clone())
        };

        if let Some(staged) = staging_to_delete {
            cleanup_staging_file(&staged);
        }
        delete_checkpoint_disk(id);
        self.save_history();
        Ok(updated)
    }

    pub fn fallback_handover(&self, id: &str) -> Result<ProgressSnapshot, String> {
        let (staging_path, save_dir, filename) = {
            let map = lock_or_recover(&self.tasks);
            let entry = map.get(id).ok_or_else(|| "任务不存在".to_string())?;
            let snap = lock_or_recover(&entry.snapshot);
            if snap.status != TaskStatus::Handover {
                return Ok(snap.clone());
            }
            let sp = snap
                .staging_path
                .as_ref()
                .ok_or_else(|| "无暂存文件".to_string())?;
            (
                PathBuf::from(sp),
                entry.req.save_dir.clone(),
                snap.filename.clone(),
            )
        };

        fs::create_dir_all(&save_dir).map_err(|e| format!("创建目标目录失败: {}", e))?;
        let safe_name = sanitize_filename(&filename);
        let final_path = unique_target_path(&save_dir, &safe_name);
        let final_path = crate::downloader::deliver_staged(&staging_path, &final_path)?;
        cleanup_staging_dirs(&staging_path);

        let updated = {
            let mut map = lock_or_recover(&self.tasks);
            let entry = map.get_mut(id).ok_or_else(|| "任务不存在".to_string())?;
            entry.handover_token = None;
            let mut snap = lock_or_recover(&entry.snapshot);
            snap.status = TaskStatus::Finished;
            snap.handover_pending = false;
            snap.handover_token = None;
            snap.staging_path = None;
            if let Some(n) = final_path.file_name() {
                snap.filename = n.to_string_lossy().into_owned();
            }
            snap.save_path = final_path.to_string_lossy().to_string();
            snap.file_exists = Some(true);
            if snap.finished_at.is_none() {
                snap.finished_at = Some(
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs(),
                );
            }
            snap.clone()
        };
        delete_checkpoint_disk(id);
        self.save_history();
        Ok(updated)
    }

    pub fn owned_by(&self, id: &str, owner: &str) -> bool {
        lock_or_recover(&self.tasks)
            .get(id)
            .is_some_and(|entry| entry.req.mcp_owner.as_deref() == Some(owner))
    }
    pub fn list_tasks(&self) -> Vec<ProgressSnapshot> {
        let map = lock_or_recover(&self.tasks);
        let mut list: Vec<ProgressSnapshot> = map
            .values()
            .map(|e| lock_or_recover(&e.snapshot).clone())
            .collect();
        let group = |t: &ProgressSnapshot| match t.status {
            TaskStatus::Running | TaskStatus::Handover => (0, 0),
            TaskStatus::Queued | TaskStatus::Paused => (1, map[&t.id].queued_order),
            _ => (2, 0),
        };
        list.sort_by(|a, b| {
            group(a)
                .cmp(&group(b))
                .then_with(|| b.created_at.cmp(&a.created_at))
                .then_with(|| b.id.cmp(&a.id))
        });
        list
    }

    pub fn get_task(&self, id: &str) -> Option<ProgressSnapshot> {
        let map = lock_or_recover(&self.tasks);
        map.get(id).map(|e| lock_or_recover(&e.snapshot).clone())
    }

    pub fn cancel_task(&self, id: &str) -> bool {
        let paused_temp = {
            let mut map = lock_or_recover(&self.tasks);
            let entry = match map.get_mut(id) {
                Some(e) => e,
                None => return false,
            };
            let _ = entry.ctrl_tx.send(ControlSignal::Cancel);
            if !entry.running_spawned && media::is_media(&entry.req) {
                media::discard(id, &entry.req.save_dir);
            }
            entry.handover_token = None;
            let mut snap = lock_or_recover(&entry.snapshot);
            let cp = entry.checkpoint.take();
            if matches!(snap.status, TaskStatus::Paused | TaskStatus::Failed)
                || (snap.status == TaskStatus::Queued && !entry.running_spawned)
            {
                snap.status = TaskStatus::Cancelled;
                snap.resumable = false;
                snap.handover_token = None;
                snap.active_threads = 0;
                snap.speed_bps = 0;
            }
            cp.map(|c| c.temp_path)
        };
        if let Some(tmp) = paused_temp {
            if tmp.is_file() {
                let _ = fs::remove_file(&tmp);
                cleanup_staging_dirs(&tmp);
            }
        }
        delete_checkpoint_disk(id);
        self.save_history();
        self.schedule_next();
        true
    }

    pub fn retry_task(&self, id: &str) -> Result<ProgressSnapshot, String> {
        // If this failed task still has a valid resumable checkpoint and non-expired link, resume it directly!
        let can_direct_resume = {
            let map = lock_or_recover(&self.tasks);
            map.get(id)
                .map(|e| {
                    let s = lock_or_recover(&e.snapshot);
                    s.resumable && (e.checkpoint.is_some() || media::is_media(&e.req))
                })
                .unwrap_or(false)
        };
        if can_direct_resume {
            return self.resume_task(id);
        }

        let mut req = {
            let map = lock_or_recover(&self.tasks);
            let entry = map.get(id).ok_or_else(|| "任务不存在".to_string())?;
            let status = lock_or_recover(&entry.snapshot).status;
            if matches!(status, TaskStatus::Running | TaskStatus::Handover) {
                return Ok(lock_or_recover(&entry.snapshot).clone());
            }
            entry.req.clone()
        };

        if let Some(ref orig) = req.original_url {
            if !orig.trim().is_empty() && orig != &req.url {
                req.url = orig.clone();
            }
        } else if is_presigned_url_expired(&req.url) {
            return Err(
                "该临时签名链接已过期（一次性直链），无法直接重试，请点击「来源页」回到原网页重新点击下载"
                    .to_string(),
            );
        }

        self.remove_task(id);
        Ok(self.add_task(req).0)
    }

    pub fn remove_task(&self, id: &str) -> bool {
        let cleanup_paths = {
            let mut map = lock_or_recover(&self.tasks);
            let mut staged = None;
            let mut paused_tmp = None;
            if let Some(entry) = map.get_mut(id) {
                let _ = entry.ctrl_tx.send(ControlSignal::Cancel);
                if !entry.running_spawned && media::is_media(&entry.req) {
                    media::discard(id, &entry.req.save_dir);
                }
                staged = lock_or_recover(&entry.snapshot)
                    .staging_path
                    .clone()
                    .map(PathBuf::from);
                paused_tmp = entry.checkpoint.take().map(|c| c.temp_path);
            }
            if map.remove(id).is_some() {
                Some((staged, paused_tmp))
            } else {
                None
            }
        };
        if let Some((opt_staged, opt_paused)) = cleanup_paths {
            if let Some(p) = opt_staged {
                cleanup_staging_file(&p);
            }
            if let Some(p) = opt_paused {
                if p.is_file() {
                    let _ = fs::remove_file(&p);
                    cleanup_staging_dirs(&p);
                }
            }
            delete_checkpoint_disk(id);
            self.save_history();
            self.schedule_next();
            return true;
        }
        false
    }

    pub fn clear_inactive(&self) -> usize {
        let removed_ids: Vec<String> = {
            let map = lock_or_recover(&self.tasks);
            map.iter()
                .filter_map(|(id, entry)| {
                    let s = lock_or_recover(&entry.snapshot);
                    let keep = matches!(
                        s.status,
                        TaskStatus::Queued
                            | TaskStatus::Running
                            | TaskStatus::Paused
                            | TaskStatus::Handover
                    ) || s.resumable;
                    if !keep {
                        Some(id.clone())
                    } else {
                        None
                    }
                })
                .collect()
        };
        let count = removed_ids.len();
        for id in removed_ids {
            self.remove_task(&id);
        }
        count
    }

    pub(crate) fn browser_retry_url(&self, id: &str) -> Option<String> {
        let map = lock_or_recover(&self.tasks);
        let e = map.get(id)?;
        let s = lock_or_recover(&e.snapshot);
        let req = &e.req;
        if !s.browser_retry_allowed || s.status != TaskStatus::Failed || e.running_spawned || s.url_expired
            || req.mcp_owner.is_some() || req.sha256.is_some() || !req.mirrors.is_empty()
            || media::is_media(req) || req.extra_headers.keys().any(|h| h.eq_ignore_ascii_case("authorization"))
        {
            return None;
        }
        let url = url::Url::parse(&req.url).ok()?;
        (matches!(url.scheme(), "http" | "https") && url.username().is_empty()
            && url.password().is_none()).then(|| req.url.clone())
    }

    pub fn open_folder(&self, id: &str) -> Result<(), String> {
        let save_path = {
            let map = lock_or_recover(&self.tasks);
            let entry = map.get(id).ok_or_else(|| "任务不存在".to_string())?;
            let snap = lock_or_recover(&entry.snapshot);
            if !snap.save_path.is_empty() {
                snap.save_path.clone()
            } else {
                entry.req.save_dir.to_string_lossy().to_string()
            }
        };

        #[cfg(windows)]
        {
            let p = PathBuf::from(&save_path);
            reveal_in_explorer(&p)
        }
        #[cfg(not(windows))]
        {
            let _ = save_path;
            Err("当前系统暂不支持自动打开文件夹".to_string())
        }
    }

    pub fn open_file(&self, id: &str) -> Result<(), String> {
        let save_path = {
            let map = lock_or_recover(&self.tasks);
            let entry = map.get(id).ok_or_else(|| "任务不存在".to_string())?;
            let snap = lock_or_recover(&entry.snapshot);
            snap.save_path.clone()
        };
        let p = PathBuf::from(&save_path);
        if !p.is_file() {
            if let Some(entry) = lock_or_recover(&self.tasks).get(id) {
                lock_or_recover(&entry.snapshot).file_exists = Some(false);
            }
            return Err("文件不存在或已被移动".to_string());
        }

        #[cfg(windows)]
        {
            // Never directly execute executables/scripts/shortcuts via API; reveal in Explorer instead.
            let mut cmd = std::process::Command::new("explorer.exe");
            if is_dangerous_executable_path(&p) {
                return reveal_in_explorer(&p);
            } else {
                cmd.arg(&save_path);
            }
            cmd.spawn().map_err(|e| format!("打开文件失败: {}", e))?;
            Ok(())
        }
        #[cfg(not(windows))]
        {
            Err("当前系统暂不支持自动打开文件".to_string())
        }
    }
}

#[cfg(windows)]
fn reveal_in_explorer(path: &Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    let folder = if path.is_dir() { path } else { path.parent().ok_or("找不到保存目录")? };
    if !folder.is_absolute() || !folder.is_dir() {
        return Err("保存目录已移动或不存在".into());
    }
    let windows = PathBuf::from(std::env::var_os("SystemRoot").ok_or("找不到 Windows 目录")?);
    let mut cmd = std::process::Command::new(windows.join("explorer.exe"));
    if path.is_file() {
        // Explorer requires /select, outside the quotes around a path with spaces.
        cmd.arg("/select,").arg(path);
    } else {
        cmd.arg(folder);
    }
    cmd.spawn().map_err(|e| format!("打开资源管理器失败: {}", e))?;
    // Explorer can reuse an existing minimized window. Match its actual directory,
    // never its title. Keep the path out of the script and command line.
    let _ = std::process::Command::new(windows.join("System32/WindowsPowerShell/v1.0/powershell.exe"))
        .args(["-NoProfile", "-NonInteractive", "-Command", include_str!("focus-folder.ps1")])
        .env("TURBO_REVEAL_FOLDER", folder)
        .creation_flags(0x08000000)
        .spawn();
    Ok(())
}

fn cleanup_staging_file(staged: &Path) {
    for _ in 0..5 {
        if !staged.exists() || fs::remove_file(staged).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(80));
    }
    cleanup_staging_dirs(staged);
}

fn cleanup_staging_dirs(staged: &Path) {
    if let Some(task_dir) = staged.parent() {
        let _ = fs::remove_dir(task_dir);
        if let Some(staging_root) = task_dir.parent() {
            if staging_root
                .file_name()
                .map(|n| n == ".turbodl-staging")
                .unwrap_or(false)
            {
                let _ = fs::remove_dir(staging_root);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::get;
    use axum::Router;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn test_max_concurrent_queue_scheduling_and_batch() {
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));
        let in_flight_c = in_flight.clone();
        let max_seen_c = max_seen.clone();

        let app = Router::new().route(
            "/item/:idx",
            get(move || {
                let inf = in_flight_c.clone();
                let ms = max_seen_c.clone();
                async move {
                    let cur = inf.fetch_add(1, Ordering::SeqCst) + 1;
                    ms.fetch_max(cur, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(160)).await;
                    inf.fetch_sub(1, Ordering::SeqCst);
                    let body = vec![0x42u8; 32 * 1024];
                    (
                        StatusCode::OK,
                        [(axum::http::header::CONTENT_LENGTH, body.len().to_string())],
                        body,
                    )
                        .into_response()
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let tmp_dir = std::env::temp_dir().join(format!("turbo_dl_queue_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&tmp_dir).unwrap();

        let mut cfg = AppConfig::default();
        cfg.proxy_mode = "none".to_string();
        cfg.download_dir = tmp_dir.to_string_lossy().to_string();
        cfg.max_concurrent_tasks = 2;
        cfg.default_threads = 1;

        let mgr = DownloadManager {
            config: Arc::new(Mutex::new(cfg)),
            tasks: Arc::new(Mutex::new(HashMap::new())),
            next_order: Arc::new(AtomicU64::new(1)),
            queue_file: None,
        };

        let reqs: Vec<DownloadRequest> = (1..=4)
            .map(|i| DownloadRequest {
                url: format!("http://{}/item/{}", addr, i),
                original_url: None,
                audio_url: None,
                mcp_owner: None,
                manifest_kind: None,
                variant_id: None,
                sha256: None,
                mirrors: Vec::new(),
                filename: Some(format!("batch_{}.bin", i)),
                save_dir: tmp_dir.clone(),
                max_threads: 1,
                user_agent: None,
                referer: None,
                cookie: None,
                extra_headers: HashMap::new(),
                speed_limit_bps: 0,
                browser_handover: false,
                handover_max_bytes: 0,
            })
            .collect();

        let duplicate = reqs[3].clone();
        let snaps = mgr.add_tasks_batch(reqs);
        let (existing, created) = mgr.add_task(duplicate);
        assert!(!created);
        assert_eq!(existing.id, snaps[3].id);
        assert_eq!(snaps.len(), 4);
        let queued_now = snaps
            .iter()
            .filter(|s| s.status == TaskStatus::Queued)
            .count();
        let running_now = snaps
            .iter()
            .filter(|s| s.status == TaskStatus::Running)
            .count();
        assert_eq!(running_now, 2, "at most 2 tasks should start immediately");
        assert_eq!(
            queued_now, 2,
            "remaining 2 tasks should wait in Queued state"
        );

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let list = mgr.list_tasks();
            if list.iter().all(|t| t.status == TaskStatus::Finished) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "batch queued tasks timed out: {:?}",
                list.iter()
                    .map(|t| (&t.filename, t.status))
                    .collect::<Vec<_>>()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        assert!(
            max_seen.load(Ordering::SeqCst) <= 2,
            "server saw {} concurrent tasks, expected <= 2",
            max_seen.load(Ordering::SeqCst)
        );
        for t in mgr.list_tasks() {
            assert_eq!(t.file_exists, Some(true));
            assert!(t.finished_at.is_some());
        }

        srv.abort();
        let _ = fs::remove_dir_all(&tmp_dir);
    }
}

#[cfg(all(not(test), debug_assertions))]
use crate::debug_dirs as dirs;
#[cfg(test)]
use crate::test_dirs as dirs;
