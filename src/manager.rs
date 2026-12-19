use crate::config::AppConfig;
use crate::downloader::{
    apply_crash_rollback, checkpoint_file_path, checkpoints_dir, delete_checkpoint_disk,
    is_presigned_url_expired, probe_replacement_url, run_download, sanitize_filename,
    save_checkpoint_disk, unique_target_path, ControlSignal, DownloadOutcome, DownloadRequest,
    ProgressSnapshot, ResumeCheckpoint, TaskStatus,
};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;

struct TaskEntry {
    req: DownloadRequest,
    snapshot: Arc<Mutex<ProgressSnapshot>>,
    ctrl_tx: watch::Sender<ControlSignal>,
    checkpoint: Option<ResumeCheckpoint>,
    handover_started: bool,
}

#[derive(Clone)]
pub struct DownloadManager {
    config: Arc<Mutex<AppConfig>>,
    tasks: Arc<Mutex<HashMap<String, TaskEntry>>>,
}

impl DownloadManager {
    pub fn new(config: AppConfig) -> Self {
        let mgr = Self {
            config: Arc::new(Mutex::new(config)),
            tasks: Arc::new(Mutex::new(HashMap::new())),
        };
        mgr.load_history();
        mgr.load_checkpoints();
        mgr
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
        let mut map = self.tasks.lock().unwrap();
        for mut snap in list.into_iter().take(50) {
            if matches!(
                snap.status,
                TaskStatus::Running | TaskStatus::Queued | TaskStatus::Paused | TaskStatus::Handover
            ) {
                continue;
            }
            snap.active_threads = 0;
            snap.speed_bps = 0;
            snap.handover_pending = false;
            snap.staging_path = None;
            snap.resumable = false;
            let (ctrl_tx, _) = watch::channel(ControlSignal::Cancel);
            let req = DownloadRequest {
                url: snap.url.clone(),
                original_url: None,
                filename: Some(snap.filename.clone()),
                save_dir: PathBuf::from(&cfg.download_dir),
                max_threads: snap.max_threads.clamp(1, 64),
                user_agent: None,
                referer: snap.referer.clone(),
                cookie: None,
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

        let mut map = self.tasks.lock().unwrap();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let raw = match fs::read_to_string(&path) {
                Ok(s) => s,
                Err(_) => continue,
            };
            let mut cp: ResumeCheckpoint = match serde_json::from_str(&raw) {
                Ok(c) => c,
                Err(_) => {
                    let _ = fs::remove_file(&path);
                    continue;
                }
            };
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
                id: cp.task_id.clone(),
                url: cp.url.clone(),
                effective_url: cp.effective_url.clone(),
                filename: cp.filename.clone(),
                save_path: cp.final_path.to_string_lossy().to_string(),
                status: TaskStatus::Paused,
                total_size: cp.total_size,
                downloaded: cp.downloaded,
                speed_bps: 0,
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
                staging_path: None,
            };

            let req = DownloadRequest {
                url: cp.url.clone(),
                original_url: cp.original_url.clone(),
                filename: Some(cp.filename.clone()),
                save_dir: cp.save_dir.clone(),
                max_threads: cp.max_threads.clamp(1, 64),
                user_agent: cp.user_agent.clone(),
                referer: cp.referer.clone(),
                cookie: None,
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
            .take(50)
            .collect();
        let path = Self::history_path();
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(&list) {
            let _ = fs::write(path, json);
        }
    }

    pub fn get_config(&self) -> AppConfig {
        self.config.lock().unwrap().clone()
    }

    pub fn update_config(&self, mut new_cfg: AppConfig) -> Result<AppConfig, String> {
        new_cfg.sanitize();
        new_cfg.save().map_err(|e| format!("保存配置失败: {}", e))?;
        let mut guard = self.config.lock().unwrap();
        *guard = new_cfg.clone();
        Ok(new_cfg)
    }

    pub fn add_task(&self, mut req: DownloadRequest) -> ProgressSnapshot {
        let cfg = self.get_config();
        if req.save_dir.as_os_str().is_empty() {
            req.save_dir = PathBuf::from(&cfg.download_dir);
        }
        if req.max_threads == 0 {
            req.max_threads = cfg.default_threads;
        }
        req.max_threads = req.max_threads.clamp(1, 64);

        let id = uuid::Uuid::new_v4().to_string()[..8].to_string();
        let snapshot = Arc::new(Mutex::new(ProgressSnapshot::new(id.clone(), &req)));
        let (ctrl_tx, ctrl_rx) = watch::channel(ControlSignal::Run);

        let initial = snapshot.lock().unwrap().clone();
        {
            let mut map = self.tasks.lock().unwrap();
            map.insert(
                id.clone(),
                TaskEntry {
                    req: req.clone(),
                    snapshot: snapshot.clone(),
                    ctrl_tx,
                    checkpoint: None,
                    handover_started: false,
                },
            );
        }

        self.spawn_task_runner(id, req, cfg, snapshot, ctrl_rx, None);
        initial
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
        let task_id_for_cb = id.clone();
        tokio::spawn(async move {
            let res = run_download(id, req, cfg, snapshot, ctrl_rx, resume_from).await;
            match res {
                Ok(DownloadOutcome::Paused(cp)) => {
                    let mut map = mgr.tasks.lock().unwrap();
                    if let Some(entry) = map.get_mut(&task_id_for_cb) {
                        entry.checkpoint = Some(cp);
                    }
                }
                Ok(DownloadOutcome::Completed { used_handover, .. }) => {
                    if used_handover {
                        let mgr_fb = mgr.clone();
                        let tid = task_id_for_cb.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_secs(35)).await;
                            let should_fallback = {
                                let map = mgr_fb.tasks.lock().unwrap();
                                map.get(&tid).map(|e| {
                                    let s = e.snapshot.lock().unwrap();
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
                    if let Ok(raw) = fs::read_to_string(&cp_path) {
                        if let Ok(cp) = serde_json::from_str::<ResumeCheckpoint>(&raw) {
                            let mut map = mgr.tasks.lock().unwrap();
                            if let Some(entry) = map.get_mut(&task_id_for_cb) {
                                entry.checkpoint = Some(cp);
                            }
                        }
                    }
                    mgr.save_history();
                }
            }
        });
    }

    pub fn pause_task(&self, id: &str) -> Result<ProgressSnapshot, String> {
        let map = self.tasks.lock().unwrap();
        let entry = map.get(id).ok_or_else(|| "任务不存在".to_string())?;
        let snap = entry.snapshot.lock().unwrap();
        if !matches!(snap.status, TaskStatus::Running | TaskStatus::Queued) {
            return Err("当前状态无法暂停".to_string());
        }
        let _ = entry.ctrl_tx.send(ControlSignal::Pause);
        Ok(snap.clone())
    }

    /// Gracefully pause all running/queued tasks before engine shutdown or Windows reboot so checkpoints persist on disk!
    pub fn pause_all_for_shutdown(&self) {
        let map = self.tasks.lock().unwrap();
        for entry in map.values() {
            let status = entry.snapshot.lock().unwrap().status;
            if matches!(status, TaskStatus::Running | TaskStatus::Queued) {
                let _ = entry.ctrl_tx.send(ControlSignal::Pause);
            }
        }
    }

    pub fn resume_task(&self, id: &str) -> Result<ProgressSnapshot, String> {
        let cfg = self.get_config();
        let (req, snapshot, cp, ctrl_rx) = {
            let mut map = self.tasks.lock().unwrap();
            let entry = map.get_mut(id).ok_or_else(|| "任务不存在".to_string())?;
            let status = entry.snapshot.lock().unwrap().status;
            let is_resumable = entry.snapshot.lock().unwrap().resumable;
            if status != TaskStatus::Paused && !(status == TaskStatus::Failed && is_resumable) {
                return Err("该任务未处于可续传状态".to_string());
            }
            let cp = entry.checkpoint.clone();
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
                let mut snap = entry.snapshot.lock().unwrap();
                snap.url_expired = true;
                snap.error = Some(
                    "该限时签名链接已过期（断点缓存已保留），请点击「🔄 换链续传」继续下载"
                        .to_string(),
                );
                return Err("原限时签名链接已过期（断点已保留），请点击「🔄 换链续传」继续下载".to_string());
            }
            let cp_taken = entry.checkpoint.take();
            let (new_tx, new_rx) = watch::channel(ControlSignal::Run);
            entry.ctrl_tx = new_tx;
            (entry.req.clone(), entry.snapshot.clone(), cp_taken, new_rx)
        };

        self.spawn_task_runner(id.to_string(), req, cfg, snapshot.clone(), ctrl_rx, cp);
        let out = snapshot.lock().unwrap().clone();
        Ok(out)
    }

    /// Replace an expired/broken URL on a paused or failed resumable task and resume from the exact checkpoint!
    pub async fn replace_url_and_resume(
        &self,
        id: &str,
        new_url: String,
        new_original_url: Option<String>,
        new_referer: Option<String>,
        new_cookie: Option<String>,
        new_ua: Option<String>,
    ) -> Result<ProgressSnapshot, String> {
        let trimmed = new_url.trim().to_string();
        if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") {
            return Err("仅支持 http:// 或 https:// 下载链接".to_string());
        }

        let cfg = self.get_config();
        let (expected_size, fallback_ua, fallback_ref) = {
            let map = self.tasks.lock().unwrap();
            let entry = map.get(id).ok_or_else(|| "任务不存在".to_string())?;
            let snap = entry.snapshot.lock().unwrap();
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
                entry.req.user_agent.clone(),
                entry.req.referer.clone(),
            )
        };

        let ua_to_use = new_ua.clone().or(fallback_ua);
        let ref_to_use = new_referer.clone().or(fallback_ref);

        // Probe new URL & verify remote file size matches existing checkpoint before overwriting!
        let probed_final_url = probe_replacement_url(
            &cfg,
            &trimmed,
            ua_to_use.as_deref(),
            ref_to_use.as_deref(),
            new_cookie.as_deref(),
            expected_size,
        )
        .await?;

        let (req, snapshot, cp, ctrl_rx) = {
            let mut map = self.tasks.lock().unwrap();
            let entry = map.get_mut(id).ok_or_else(|| "任务不存在".to_string())?;
            let mut cp = entry
                .checkpoint
                .take()
                .ok_or_else(|| "断点缓存已不可用".to_string())?;

            cp.url = trimmed.clone();
            cp.original_url = new_original_url.clone().or_else(|| cp.original_url.clone());
            cp.effective_url = probed_final_url.clone();
            if let Some(ref r) = ref_to_use {
                cp.referer = Some(r.clone());
            }
            if let Some(ref u) = ua_to_use {
                cp.user_agent = Some(u.clone());
            }
            save_checkpoint_disk(&cp);

            entry.req.url = trimmed.clone();
            if let Some(o) = new_original_url {
                entry.req.original_url = Some(o);
            }
            if let Some(r) = ref_to_use {
                entry.req.referer = Some(r);
            }
            if let Some(c) = new_cookie {
                entry.req.cookie = Some(c);
            }
            if let Some(u) = ua_to_use {
                entry.req.user_agent = Some(u);
            }

            {
                let mut snap = entry.snapshot.lock().unwrap();
                snap.url = trimmed;
                snap.effective_url = probed_final_url;
                snap.url_expired = false;
                snap.error = None;
                snap.status = TaskStatus::Running;
            }

            let (new_tx, new_rx) = watch::channel(ControlSignal::Run);
            entry.ctrl_tx = new_tx;
            (entry.req.clone(), entry.snapshot.clone(), cp, new_rx)
        };

        self.spawn_task_runner(id.to_string(), req, cfg, snapshot.clone(), ctrl_rx, Some(cp));
        let out = snapshot.lock().unwrap().clone();
        Ok(out)
    }

    pub fn begin_handover_stream(&self, id: &str) -> Result<(PathBuf, String), String> {
        let mut map = self.tasks.lock().unwrap();
        let entry = map.get_mut(id).ok_or_else(|| "任务不存在".to_string())?;
        let snap = entry.snapshot.lock().unwrap();
        let staging = snap
            .staging_path
            .as_ref()
            .ok_or_else(|| "该任务没有待回传的暂存文件".to_string())?;
        let path = PathBuf::from(staging);
        if !path.is_file() {
            return Err("暂存文件不存在或已被清理".to_string());
        }
        entry.handover_started = true;
        Ok((path, snap.filename.clone()))
    }

    pub fn complete_handover(
        &self,
        id: &str,
        browser_path: Option<String>,
    ) -> Result<ProgressSnapshot, String> {
        let (staging_to_delete, updated) = {
            let map = self.tasks.lock().unwrap();
            let entry = map.get(id).ok_or_else(|| "任务不存在".to_string())?;
            let mut snap = entry.snapshot.lock().unwrap();
            let staging = snap.staging_path.take().map(PathBuf::from);
            snap.handover_pending = false;
            snap.status = TaskStatus::Finished;
            if let Some(bp) = browser_path.filter(|s| !s.trim().is_empty()) {
                snap.save_path = bp;
            }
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
            let map = self.tasks.lock().unwrap();
            let entry = map.get(id).ok_or_else(|| "任务不存在".to_string())?;
            let snap = entry.snapshot.lock().unwrap();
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
        if fs::rename(&staging_path, &final_path).is_err() {
            fs::copy(&staging_path, &final_path)
                .map_err(|e| format!("移动暂存文件失败: {}", e))?;
            let _ = fs::remove_file(&staging_path);
        }
        cleanup_staging_dirs(&staging_path);

        let updated = {
            let map = self.tasks.lock().unwrap();
            let entry = map.get(id).ok_or_else(|| "任务不存在".to_string())?;
            let mut snap = entry.snapshot.lock().unwrap();
            snap.status = TaskStatus::Finished;
            snap.handover_pending = false;
            snap.staging_path = None;
            snap.save_path = final_path.to_string_lossy().to_string();
            snap.clone()
        };
        delete_checkpoint_disk(id);
        self.save_history();
        Ok(updated)
    }

    pub fn list_tasks(&self) -> Vec<ProgressSnapshot> {
        let map = self.tasks.lock().unwrap();
        let mut list: Vec<ProgressSnapshot> = map
            .values()
            .map(|e| e.snapshot.lock().unwrap().clone())
            .collect();
        list.sort_by(|a, b| b.created_at.cmp(&a.created_at).then_with(|| b.id.cmp(&a.id)));
        list
    }

    pub fn get_task(&self, id: &str) -> Option<ProgressSnapshot> {
        let map = self.tasks.lock().unwrap();
        map.get(id).map(|e| e.snapshot.lock().unwrap().clone())
    }

    pub fn cancel_task(&self, id: &str) -> bool {
        let paused_temp = {
            let mut map = self.tasks.lock().unwrap();
            let entry = match map.get_mut(id) {
                Some(e) => e,
                None => return false,
            };
            let _ = entry.ctrl_tx.send(ControlSignal::Cancel);
            let mut snap = entry.snapshot.lock().unwrap();
            let cp = entry.checkpoint.take();
            if matches!(snap.status, TaskStatus::Paused | TaskStatus::Failed) {
                snap.status = TaskStatus::Cancelled;
                snap.resumable = false;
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
        true
    }

    pub fn retry_task(&self, id: &str) -> Result<ProgressSnapshot, String> {
        // If this failed task still has a valid resumable checkpoint and non-expired link, resume it directly!
        let can_direct_resume = {
            let map = self.tasks.lock().unwrap();
            map.get(id)
                .map(|e| {
                    let s = e.snapshot.lock().unwrap();
                    s.resumable && e.checkpoint.is_some()
                })
                .unwrap_or(false)
        };
        if can_direct_resume {
            return self.resume_task(id);
        }

        let mut req = {
            let map = self.tasks.lock().unwrap();
            let entry = map.get(id).ok_or_else(|| "任务不存在".to_string())?;
            let status = entry.snapshot.lock().unwrap().status;
            if matches!(status, TaskStatus::Running | TaskStatus::Handover) {
                return Ok(entry.snapshot.lock().unwrap().clone());
            }
            entry.req.clone()
        };

        if let Some(ref orig) = req.original_url {
            if !orig.trim().is_empty() && orig != &req.url {
                req.url = orig.clone();
            }
        } else if is_presigned_url_expired(&req.url) {
            return Err("该临时签名链接已过期（一次性直链），无法直接重试，请点击「来源页」回到原网页重新点击下载".to_string());
        }

        self.remove_task(id);
        Ok(self.add_task(req))
    }

    pub fn remove_task(&self, id: &str) -> bool {
        let cleanup_paths = {
            let mut map = self.tasks.lock().unwrap();
            let mut staged = None;
            let mut paused_tmp = None;
            if let Some(entry) = map.get_mut(id) {
                let _ = entry.ctrl_tx.send(ControlSignal::Cancel);
                staged = entry
                    .snapshot
                    .lock()
                    .unwrap()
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
            return true;
        }
        false
    }

    pub fn clear_inactive(&self) -> usize {
        let removed_ids: Vec<String> = {
            let map = self.tasks.lock().unwrap();
            map.iter()
                .filter_map(|(id, entry)| {
                    let s = entry.snapshot.lock().unwrap();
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

    pub fn open_folder(&self, id: &str) -> Result<(), String> {
        let save_path = {
            let map = self.tasks.lock().unwrap();
            let entry = map.get(id).ok_or_else(|| "任务不存在".to_string())?;
            let snap = entry.snapshot.lock().unwrap();
            if !snap.save_path.is_empty() {
                snap.save_path.clone()
            } else {
                entry.req.save_dir.to_string_lossy().to_string()
            }
        };

        #[cfg(windows)]
        {
            let p = PathBuf::from(&save_path);
            let mut cmd = std::process::Command::new("explorer.exe");
            if p.is_file() {
                cmd.arg(format!("/select,{}", save_path));
            } else {
                cmd.arg(&save_path);
            }
            cmd.spawn()
                .map_err(|e| format!("打开资源管理器失败: {}", e))?;
            Ok(())
        }
        #[cfg(not(windows))]
        {
            let _ = save_path;
            Err("当前系统暂不支持自动打开文件夹".to_string())
        }
    }

    pub fn open_file(&self, id: &str) -> Result<(), String> {
        let save_path = {
            let map = self.tasks.lock().unwrap();
            let entry = map.get(id).ok_or_else(|| "任务不存在".to_string())?;
            let snap = entry.snapshot.lock().unwrap();
            snap.save_path.clone()
        };
        let p = PathBuf::from(&save_path);
        if !p.is_file() {
            return Err("文件不存在或已被移动".to_string());
        }

        #[cfg(windows)]
        {
            std::process::Command::new("explorer.exe")
                .arg(&save_path)
                .spawn()
                .map_err(|e| format!("打开文件失败: {}", e))?;
            Ok(())
        }
        #[cfg(not(windows))]
        {
            Err("当前系统暂不支持自动打开文件".to_string())
        }
    }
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
