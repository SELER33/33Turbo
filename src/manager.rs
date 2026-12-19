use crate::config::AppConfig;
use crate::downloader::{
    run_download, sanitize_filename, unique_target_path, DownloadRequest, ProgressSnapshot,
    TaskStatus,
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
    cancel_tx: watch::Sender<bool>,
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
            if matches!(snap.status, TaskStatus::Running | TaskStatus::Queued | TaskStatus::Handover) {
                continue;
            }
            snap.active_threads = 0;
            snap.speed_bps = 0;
            snap.handover_pending = false;
            snap.staging_path = None;
            let (cancel_tx, _) = watch::channel(true);
            let req = DownloadRequest {
                url: snap.url.clone(),
                original_url: None,
                filename: Some(snap.filename.clone()),
                save_dir: PathBuf::from(&cfg.download_dir),
                max_threads: snap.max_threads.clamp(1, 64),
                user_agent: None,
                referer: None,
                cookie: None,
                speed_limit_bps: cfg.speed_limit_bps,
                browser_handover: false,
            };
            map.insert(
                snap.id.clone(),
                TaskEntry {
                    req,
                    snapshot: Arc::new(Mutex::new(snap)),
                    cancel_tx,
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
                )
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
        let (cancel_tx, cancel_rx) = watch::channel(false);

        let initial = snapshot.lock().unwrap().clone();
        {
            let mut map = self.tasks.lock().unwrap();
            map.insert(
                id.clone(),
                TaskEntry {
                    req: req.clone(),
                    snapshot: snapshot.clone(),
                    cancel_tx,
                    handover_started: false,
                },
            );
        }

        let mgr = self.clone();
        let task_id_for_cb = id.clone();
        let wants_handover = req.browser_handover;
        tokio::spawn(async move {
            let res = run_download(id, req, cfg, snapshot, cancel_rx).await;
            if res.is_ok() && wants_handover {
                // Safety fallback: if browser never picks up staged file within 35s (e.g. browser closed),
                // move file directly to download_dir so user never loses the downloaded file.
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
        });

        initial
    }

    /// Return (staging_file_path, filename) for streaming to browser's native downloads API,
    /// and mark `handover_started = true` so the safety fallback won't move the file mid-stream.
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

    /// Mark browser handover complete: remove staging file & update `save_path` to the final browser path.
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
        self.save_history();
        Ok(updated)
    }

    /// Fallback: move staged file directly into target `save_dir` and mark Finished.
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
        if let Err(_) = fs::rename(&staging_path, &final_path) {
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
        let map = self.tasks.lock().unwrap();
        if let Some(entry) = map.get(id) {
            let _ = entry.cancel_tx.send(true);
            return true;
        }
        false
    }

    pub fn retry_task(&self, id: &str) -> Option<ProgressSnapshot> {
        let req = {
            let map = self.tasks.lock().unwrap();
            let entry = map.get(id)?;
            let status = entry.snapshot.lock().unwrap().status;
            if matches!(status, TaskStatus::Running | TaskStatus::Handover) {
                return Some(entry.snapshot.lock().unwrap().clone());
            }
            entry.req.clone()
        };
        Some(self.add_task(req))
    }

    pub fn remove_task(&self, id: &str) -> bool {
        let removed_staging = {
            let mut map = self.tasks.lock().unwrap();
            let mut staged = None;
            if let Some(entry) = map.get(id) {
                let _ = entry.cancel_tx.send(true);
                staged = entry.snapshot.lock().unwrap().staging_path.clone().map(PathBuf::from);
            }
            if map.remove(id).is_some() {
                Some(staged)
            } else {
                None
            }
        };
        if let Some(opt_staged) = removed_staging {
            if let Some(p) = opt_staged {
                cleanup_staging_file(&p);
            }
            self.save_history();
            return true;
        }
        false
    }

    pub fn clear_inactive(&self) -> usize {
        let removed = {
            let mut map = self.tasks.lock().unwrap();
            let before = map.len();
            map.retain(|_, entry| {
                let status = entry.snapshot.lock().unwrap().status;
                matches!(
                    status,
                    TaskStatus::Queued | TaskStatus::Running | TaskStatus::Handover
                )
            });
            before.saturating_sub(map.len())
        };
        if removed > 0 {
            self.save_history();
        }
        removed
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
