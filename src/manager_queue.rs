use super::*;
use sha2::{Digest, Sha256};
pub(super) struct QueueFile {
    path: PathBuf,
    last: Option<[u8; 32]>,
}
impl QueueFile {
    pub(super) fn new(path: PathBuf) -> Self {
        Self { path, last: None }
    }
}

// File transfers and media already have their own checkpoints. Only store a
// request for jobs which have not yet acquired a checkpoint.
#[derive(serde::Serialize, serde::Deserialize)]
struct Row {
    id: String,
    pending: Option<DownloadRequest>,
}

impl DownloadManager {
    // A browser may discard its paused copy only after a durable queue write.
    pub(crate) fn confirm_queue(&self, id: &str) -> bool {
        let waiting = || {
            let tasks = lock_or_recover(&self.tasks);
            tasks.get(id).is_some_and(|e| {
                let s = lock_or_recover(&e.snapshot);
                let pending = (s.status == TaskStatus::Queued && !e.running_spawned)
                    || (s.status == TaskStatus::Running && s.retry_seconds > 0 && !media::is_media(&e.req));
                pending && !s.resumable
                    && e.req.mcp_owner.is_none() && e.checkpoint.is_none()
            })
        };
        self.queue_file.is_some() && waiting() && self.save_queue().is_ok() && waiting()
    }

    // Serialize writers before taking the snapshot so an older save cannot
    // replace the latest drag. No task lock is held during encryption or I/O.
    pub(super) fn save_queue(&self) -> std::io::Result<()> {
        let Some(file) = &self.queue_file else {
            return Ok(());
        };
        let mut state = lock_or_recover(file);
        let path = &state.path;
        let mut rows: Vec<_> = {
            let map = lock_or_recover(&self.tasks);
            map.iter()
                .filter_map(|(id, e)| {
                    let s = lock_or_recover(&e.snapshot);
                    if !matches!(
                        s.status,
                        TaskStatus::Running | TaskStatus::Queued | TaskStatus::Paused
                    ) && !s.resumable
                    {
                        return None;
                    }
                    let pending = (!s.resumable
                        && e.checkpoint.as_ref().is_none_or(|c| c.total_size.is_none())
                        && (matches!(s.status, TaskStatus::Queued | TaskStatus::Paused)
                            || (s.status == TaskStatus::Running && !media::is_media(&e.req))))
                    .then(|| {
                        let mut r = e.req.clone();
                        r.cookie = None;
                        r.extra_headers.clear();
                        r.referer = None;
                        r.user_agent = None;
                        r
                    });
                    Some((
                        e.queued_order,
                        Row {
                            id: id.clone(),
                            pending,
                        },
                    ))
                })
                .collect()
        };
        rows.sort_by_key(|r| r.0);
        let rows: Vec<_> = rows.into_iter().map(|(_, r)| r).collect();
        if rows.is_empty() && !path.exists() {
            return Ok(());
        }
        fs::create_dir_all(path.parent().unwrap())?;
        let plain = serde_json::to_vec(&rows)?;
        let digest: [u8; 32] = Sha256::digest(&plain).into();
        if state.last == Some(digest) && path.is_file() {
            return Ok(());
        }
        let bytes = crate::vault::seal(&plain)?;
        media::atomic(path, &bytes)?;
        state.last = Some(digest);
        Ok(())
    }

    pub(super) fn restore_queue(&self) {
        let Some(file) = &self.queue_file else { return };
        let path = lock_or_recover(file);
        let rows = fs::read(&path.path)
            .ok()
            .filter(|b| !crate::vault::legacy(b))
            .and_then(|b| crate::vault::decode::<Vec<Row>>(&b))
            .unwrap_or_default();
        let root = PathBuf::from(self.get_config().download_dir);
        let mut map = lock_or_recover(&self.tasks);
        let mut seen = std::collections::HashSet::new();
        for Row { id, pending } in rows {
            if !media::safe_id(&id) || !seen.insert(id.clone()) {
                continue;
            }
            let order = self.next_order.fetch_add(1, Ordering::SeqCst);
            if let Some(entry) = map.get_mut(&id) {
                entry.queued_order = order;
                continue;
            }
            let Some(req) = pending else { continue };
            if crate::security::validate_task_save_dir(&req.save_dir, &root).is_err() {
                continue;
            }
            let mut s = ProgressSnapshot::new(id.clone(), &req);
            s.status = TaskStatus::Paused;
            let (ctrl_tx, _) = watch::channel(ControlSignal::Pause);
            map.insert(
                id,
                TaskEntry {
                    req,
                    snapshot: Arc::new(Mutex::new(s)),
                    ctrl_tx,
                    checkpoint: None,
                    handover_started: false,
                    handover_token: None,
                    running_spawned: false,
                    queued_order: order,
                },
            );
        }
        // Deterministic order for older checkpoints without saved positions.
        let mut legacy: Vec<_> = map
            .iter_mut()
            .filter(|(id, _)| !seen.contains(*id))
            .collect();
        legacy.sort_by_key(|(id, e)| (lock_or_recover(&e.snapshot).created_at, (*id).clone()));
        for (_, e) in legacy {
            e.queued_order = self.next_order.fetch_add(1, Ordering::SeqCst);
        }
    }

    pub(super) fn persist_queue(&self) {
        if self.save_queue().is_err() {
            eprintln!("无法保存下载顺序，请检查磁盘空间和目录权限。");
        }
    }
}
