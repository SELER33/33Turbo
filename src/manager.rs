use crate::config::AppConfig;
use crate::downloader::{run_download, DownloadRequest, ProgressSnapshot, TaskStatus};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

struct TaskEntry {
    req: DownloadRequest,
    snapshot: Arc<Mutex<ProgressSnapshot>>,
    cancel_tx: watch::Sender<bool>,
}

#[derive(Clone)]
pub struct DownloadManager {
    config: Arc<Mutex<AppConfig>>,
    tasks: Arc<Mutex<HashMap<String, TaskEntry>>>,
}

impl DownloadManager {
    pub fn new(config: AppConfig) -> Self {
        Self {
            config: Arc::new(Mutex::new(config)),
            tasks: Arc::new(Mutex::new(HashMap::new())),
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
                },
            );
        }

        tokio::spawn(async move {
            let _ = run_download(id, req, cfg, snapshot, cancel_rx).await;
        });

        initial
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
            if status == TaskStatus::Running {
                return Some(entry.snapshot.lock().unwrap().clone());
            }
            entry.req.clone()
        };
        Some(self.add_task(req))
    }

    pub fn remove_task(&self, id: &str) -> bool {
        let mut map = self.tasks.lock().unwrap();
        if let Some(entry) = map.get(id) {
            let _ = entry.cancel_tx.send(true);
        }
        map.remove(id).is_some()
    }

    pub fn clear_inactive(&self) -> usize {
        let mut map = self.tasks.lock().unwrap();
        let before = map.len();
        map.retain(|_, entry| {
            let status = entry.snapshot.lock().unwrap().status;
            matches!(status, TaskStatus::Queued | TaskStatus::Running)
        });
        before.saturating_sub(map.len())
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
}
