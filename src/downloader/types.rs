use super::storage::infer_filename_from_url;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::File;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::BASE_CONNECT_TIMEOUT_MS;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadRequest {
    pub url: String,
    #[serde(default)]
    pub original_url: Option<String>,
    /// Optional separated audio stream URL (e.g. Bilibili DASH audio .m4s or HLS audio .m3u8) to download & mux into MP4.
    #[serde(default)]
    pub audio_url: Option<String>,
    /// Optional DASH Representation ID selected by user in quality picker.
    #[serde(default)]
    pub variant_id: Option<String>,
    pub filename: Option<String>,
    pub save_dir: PathBuf,
    pub max_threads: usize,
    pub user_agent: Option<String>,
    pub referer: Option<String>,
    pub cookie: Option<String>,
    #[serde(default)]
    pub extra_headers: HashMap<String, String>,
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
    #[serde(default)]
    pub extra_headers: HashMap<String, String>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handover_token: Option<String>,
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
            handover_token: None,
            staging_path: None,
            finished_at: None,
            avg_speed_bps: None,
            file_exists: None,
            protocol: None,
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct Segment {
    pub(super) id: usize,
    pub(super) start: u64,
    pub(super) done: u64,
    pub(super) state: SegmentState,
    pub(super) fail_count: u32,
    pub(super) next_retry_at: Option<Instant>,
    pub(super) generation: u64,
}

pub(super) struct SharedTask {
    pub(super) original_url: String,
    pub(super) effective_url: String,
    pub(super) url_expires_at: Option<Instant>,
    pub(super) split_locked: bool,
    pub(super) dynamic_limit: usize,
    pub(super) retry_until: Option<Instant>,
    pub(super) throttled_until: Option<Instant>,
    pub(super) split_cooldown_until: Option<Instant>,
    pub(super) last_url_refresh_at: Option<Instant>,
    pub(super) total_size: Option<u64>,
    pub(super) supports_range: Option<bool>,
    pub(super) use_handover: bool,
    pub(super) http2_fallback: bool,
    pub(super) request_http2_fallback: bool,
    pub(super) negotiated_protocol: Option<String>,
    pub(super) etag: Option<String>,
    pub(super) last_modified: Option<String>,
    pub(super) downloaded: u64,
    pub(super) segments: Vec<Segment>,
    pub(super) next_segment_id: usize,
    pub(super) active_workers: usize,
    pub(super) connect_total_ms: u64,
    pub(super) connect_count: u64,
    pub(super) consecutive_failures: usize,
    pub(super) total_failures: usize,
    pub(super) last_error: Option<String>,
    pub(super) fatal_error: Option<String>,
    pub(super) file: Option<Arc<File>>,
    pub(super) temp_path: Option<PathBuf>,
    pub(super) final_path: Option<PathBuf>,
    pub(super) filename: String,
    pub(super) unknown_size_done: bool,
}

impl SharedTask {
    pub(super) fn segment_end(&self, idx: usize) -> u64 {
        if idx + 1 < self.segments.len() {
            self.segments[idx + 1].start.saturating_sub(1)
        } else if let Some(total) = self.total_size {
            total.saturating_sub(1)
        } else {
            u64::MAX - 1
        }
    }

    pub(super) fn segment_undone(&self, idx: usize) -> u64 {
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

    pub(super) fn avg_connect_ms(&self) -> u64 {
        if self.connect_count == 0 {
            BASE_CONNECT_TIMEOUT_MS
        } else {
            (self.connect_total_ms / self.connect_count).max(BASE_CONNECT_TIMEOUT_MS)
        }
    }

    pub(super) fn find_segment_index(&self, seg_id: usize, gen: u64) -> Option<usize> {
        self.segments
            .iter()
            .position(|s| s.id == seg_id && s.generation == gen)
    }

    pub(super) fn is_complete(&self) -> bool {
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

    pub(super) fn to_segment_views(&self) -> Vec<SegmentView> {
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

pub(super) struct SpeedLimiter {
    pub(super) limit_bps: u64,
    pub(super) state: tokio::sync::Mutex<(f64, Instant)>,
}

impl SpeedLimiter {
    pub(super) fn new(limit_bps: u64) -> Self {
        Self {
            limit_bps,
            state: tokio::sync::Mutex::new((limit_bps as f64 * 0.1, Instant::now())),
        }
    }

    pub(super) async fn acquire(&self, bytes: usize) {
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
