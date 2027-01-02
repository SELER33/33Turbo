use super::storage::infer_filename_from_url;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::File;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::BASE_CONNECT_TIMEOUT_MS;

/// A manifest can be served by an endpoint without a file extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ManifestKind {
    Hls,
    Dash,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_kind: Option<ManifestKind>,
    #[serde(default)]
    pub mcp_owner: Option<String>,
    pub url: String,
    #[serde(default)]
    pub original_url: Option<String>,
    /// Optional separated audio stream URL (e.g. Bilibili DASH audio .m4s or HLS audio .m3u8) to download & mux into MP4.
    #[serde(default)]
    pub audio_url: Option<String>,
    /// Optional DASH Representation ID selected by user in quality picker.
    #[serde(default)]
    pub variant_id: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub mirrors: Vec<String>,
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

impl DownloadRequest {
    pub fn stream_format(&self) -> Option<ManifestKind> {
        self.manifest_kind.or_else(|| {
            if super::is_hls_url(&self.url) {
                Some(ManifestKind::Hls)
            } else if super::is_dash_url(&self.url) {
                Some(ManifestKind::Dash)
            } else {
                None
            }
        })
    }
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
    #[serde(default)]
    pub mcp_owner: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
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
    Completed { path: PathBuf, used_handover: bool },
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
    #[serde(default)]
    pub browser_retry_allowed: bool,
    #[serde(default)]
    pub expected_sha256: Option<String>,
    #[serde(default)]
    pub retry_seconds: u64,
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
            browser_retry_allowed: req.mcp_owner.is_none() && req.sha256.is_none()
                && req.mirrors.is_empty() && !super::media::is_media(req)
                && !req.extra_headers.keys().any(|h| h.eq_ignore_ascii_case("authorization")),
            expected_sha256: req.sha256.clone(),
            filename: initial_name,
            save_path: String::new(),
            status: TaskStatus::Queued,
            total_size: None,
            downloaded: 0,
            speed_bps: 0,
            retry_seconds: 0,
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
    // Reserved by write_all_at, not yet acknowledged to checkpoints.
    pub(super) in_flight: u64,
    pub(super) state: SegmentState,
    pub(super) fail_count: u32,
    pub(super) next_retry_at: Option<Instant>,
    pub(super) generation: u64,
}

#[derive(Debug, Clone)]
pub(super) struct MirrorSlot {
    pub(super) url: String,
    pub(super) etag: Option<String>,
    pub(super) last_modified: Option<String>,
    pub(super) active: usize,
    pub(super) failures: u32,
    pub(super) healthy: bool,
    pub(super) ewma_bps: u64,
}

pub(super) struct SharedTask {
    pub(super) wake: Arc<tokio::sync::Notify>,
    pub(super) public_only: bool,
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
    pub(super) last_per_stream_bps: u64,
    pub(super) connect_total_ms: u64,
    pub(super) connect_count: u64,
    pub(super) consecutive_failures: usize,
    pub(super) total_failures: usize,
    pub(super) last_error: Option<String>,
    pub(super) fatal_error: Option<String>,
    pub(super) file: Option<Arc<File>>,
    pub(super) disk_writer: Option<Arc<super::io_writer::DiskWriter>>,
    pub(super) temp_path: Option<PathBuf>,
    pub(super) final_path: Option<PathBuf>,
    pub(super) filename: String,
    pub(super) unknown_size_done: bool,
    pub(super) mirror_pool: Vec<MirrorSlot>,
}

impl SharedTask {
    pub(super) fn pick_mirror(
        &mut self,
        is_first: bool,
    ) -> Option<(usize, String, Option<String>, Option<String>)> {
        if self.mirror_pool.is_empty() {
            return None;
        }
        let chosen = if is_first && self.mirror_pool[0].healthy {
            0
        } else {
            let max_ewma = self
                .mirror_pool
                .iter()
                .filter(|m| m.healthy)
                .map(|m| m.ewma_bps)
                .max()
                .unwrap_or(0);
            let idle_threshold = max_ewma / 4;
            let warm_idle = self
                .mirror_pool
                .iter()
                .enumerate()
                .filter(|(_, m)| m.healthy && m.active == 0 && m.ewma_bps >= idle_threshold)
                .max_by_key(|(i, m)| (m.ewma_bps >> m.failures.min(4), std::cmp::Reverse(*i)))
                .map(|(i, _)| i);
            warm_idle.or_else(|| {
                self.mirror_pool
                    .iter()
                    .enumerate()
                    .filter(|(_, m)| m.healthy)
                    .max_by_key(|(i, m)| {
                        let weight = (m.ewma_bps.max(64 * 1024) / (m.active as u64 + 1))
                            >> m.failures.min(4);
                        (
                            weight,
                            std::cmp::Reverse(m.active),
                            std::cmp::Reverse(m.failures),
                            std::cmp::Reverse(*i),
                        )
                    })
                    .map(|(i, _)| i)
            })?
        };
        let slot = &mut self.mirror_pool[chosen];
        slot.active += 1;
        Some((
            chosen,
            slot.url.clone(),
            slot.etag.clone(),
            slot.last_modified.clone(),
        ))
    }

    pub(super) fn note_mirror_rate(&mut self, idx: usize, bps: u64) {
        if let Some(slot) = self.mirror_pool.get_mut(idx) {
            slot.ewma_bps = if slot.ewma_bps == 0 {
                bps
            } else {
                slot.ewma_bps.saturating_mul(7) / 10 + bps.saturating_mul(3) / 10
            };
            slot.failures = slot.failures.saturating_sub(1);
        }
    }

    pub(super) fn fastest_healthy_mirror(&self, exclude_idx: Option<usize>) -> Option<(usize, u64)> {
        self.mirror_pool
            .iter()
            .enumerate()
            .filter(|(i, m)| m.healthy && Some(*i) != exclude_idx)
            .max_by_key(|(_, m)| m.ewma_bps)
            .map(|(i, m)| (i, m.ewma_bps))
    }

    pub(super) fn swap_mirror(
        &mut self,
        old_idx: usize,
        new_idx: usize,
    ) -> Option<(usize, String, Option<String>, Option<String>)> {
        if old_idx == new_idx || !self.mirror_pool.get(new_idx)?.healthy {
            return None;
        }
        if let Some(old_slot) = self.mirror_pool.get_mut(old_idx) {
            old_slot.active = old_slot.active.saturating_sub(1);
        }
        let new_slot = &mut self.mirror_pool[new_idx];
        new_slot.active += 1;
        Some((
            new_idx,
            new_slot.url.clone(),
            new_slot.etag.clone(),
            new_slot.last_modified.clone(),
        ))
    }

    pub(super) fn mark_mirror_unhealthy(&mut self, idx: usize) -> bool {
        if let Some(slot) = self.mirror_pool.get_mut(idx) {
            slot.healthy = false;
        }
        self.mirror_pool.iter().any(|m| m.healthy)
    }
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

    pub(super) fn setup_ms(&self) -> u64 {
        if self.connect_count == 0 {
            100
        } else {
            self.connect_total_ms / self.connect_count
        }
    }

    pub(super) fn connect_timeout_ms(&self) -> u64 {
        self.setup_ms().max(BASE_CONNECT_TIMEOUT_MS)
    }

    // Interior ranges stop at the next segment. Only striped transfers need
    // periodic request boundaries for re-scoring and switching mirrors.
    pub(super) fn range_end(&self, idx: usize, offset: u64, striped: bool) -> Option<u64> {
        if self.supports_range != Some(true) || self.url_expires_at.is_some() {
            return None;
        }
        if !striped {
            return (idx + 1 < self.segments.len()).then(|| self.segment_end(idx));
        }
        let cap = self
            .last_per_stream_bps
            .saturating_mul(4)
            .clamp(4 << 20, 64 << 20);
        Some(self.segment_end(idx).min(offset.saturating_add(cap - 1)))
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
    local: Bucket,
    global: Option<Arc<Bucket>>,
}
struct Bucket {
    rate: u64,
    next: tokio::sync::Mutex<Instant>,
}
impl Bucket {
    fn new(rate: u64) -> Self {
        Self {
            rate,
            next: tokio::sync::Mutex::new(Instant::now()),
        }
    }
    async fn reserve(&self, n: usize) -> Instant {
        if self.rate == 0 {
            return Instant::now();
        }
        let mut next = self.next.lock().await;
        *next = (*next).max(Instant::now()) + Duration::from_secs_f64(n as f64 / self.rate as f64);
        *next
    }
}
impl SpeedLimiter {
    pub(super) fn new(local: u64, global: u64) -> Self {
        static SHARED: std::sync::Mutex<std::sync::Weak<Bucket>> =
            std::sync::Mutex::new(std::sync::Weak::new());
        let global = if global == 0 {
            None
        } else {
            let mut slot = SHARED.lock().unwrap_or_else(|e| e.into_inner());
            let bucket = slot
                .upgrade()
                .filter(|b| b.rate == global)
                .unwrap_or_else(|| Arc::new(Bucket::new(global)));
            *slot = Arc::downgrade(&bucket);
            Some(bucket)
        };
        Self {
            local: Bucket::new(local),
            global,
        }
    }
    pub(super) fn unlimited(&self) -> bool {
        self.global.is_none() && self.local.rate == 0
    }
    pub(super) async fn acquire(&self, mut bytes: usize) {
        if self.global.is_none() && self.local.rate == 0 {
            return;
        }
        // Bound reservations so an entire media fragment cannot block other tasks.
        let rate = [self.local.rate, self.global.as_ref().map_or(0, |b| b.rate)]
            .into_iter()
            .filter(|v| *v > 0)
            .min()
            .unwrap();
        let slice = (rate / 10).clamp(1, 262144) as usize;
        while bytes > 0 {
            let n = bytes.min(slice);
            let mut until = self.local.reserve(n).await;
            if let Some(global) = &self.global {
                until = until.max(global.reserve(n).await);
            }
            tokio::time::sleep_until(until.into()).await;
            bytes -= n;
        }
    }
}
#[test]
fn mirror_pick_prefers_ewma_weighted_and_warms_idle_peers() {
    let mut st = SharedTask {
        wake: Arc::new(tokio::sync::Notify::new()),
        public_only: false,
        original_url: "https://a.example/file.bin".into(),
        effective_url: "https://a.example/file.bin".into(),
        url_expires_at: None,
        split_locked: false,
        dynamic_limit: 8,
        retry_until: None,
        throttled_until: None,
        split_cooldown_until: None,
        last_url_refresh_at: None,
        total_size: Some(10 * 1024 * 1024),
        supports_range: Some(true),
        use_handover: false,
        http2_fallback: false,
        request_http2_fallback: false,
        negotiated_protocol: None,
        etag: None,
        last_modified: None,
        downloaded: 0,
        segments: Vec::new(),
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
        filename: "file.bin".into(),
        unknown_size_done: false,
        mirror_pool: vec![
            MirrorSlot {
                url: "https://fast.example/f".into(),
                etag: None,
                last_modified: None,
                active: 0,
                failures: 0,
                healthy: true,
                ewma_bps: 10 * 1024 * 1024,
            },
            MirrorSlot {
                url: "https://mid.example/f".into(),
                etag: None,
                last_modified: None,
                active: 0,
                failures: 0,
                healthy: true,
                ewma_bps: 4 * 1024 * 1024,
            },
            MirrorSlot {
                url: "https://slow.example/f".into(),
                etag: None,
                last_modified: None,
                active: 0,
                failures: 0,
                healthy: true,
                ewma_bps: 512 * 1024,
            },
        ],
    };

    // First worker picks slot 0; second warms idle slot 1 (>= 25% of max_ewma)
    assert_eq!(st.pick_mirror(true).unwrap().0, 0);
    assert_eq!(st.pick_mirror(false).unwrap().0, 1);
    // Slot 2 is < 25% of max_ewma (512 KiB < 2.5 MiB), so 3rd worker stacks on slot 0 (10/2=5 MiB > 4/2=2 MiB)
    assert_eq!(st.pick_mirror(false).unwrap().0, 0);
    assert_eq!(st.fastest_healthy_mirror(Some(2)), Some((0, 10 * 1024 * 1024)));
    st.note_mirror_rate(2, 12 * 1024 * 1024);
    assert!(st.mirror_pool[2].ewma_bps > 3 * 1024 * 1024);
    let swapped = st.swap_mirror(0, 2).unwrap();
    assert_eq!(swapped.0, 2);
    assert_eq!(st.mirror_pool[0].active, 1);
    assert_eq!(st.mirror_pool[2].active, 1);
}

#[tokio::test]
async fn large_fragment_with_shared_limit_finishes() {
    let a = SpeedLimiter::new(0, 1048576);
    let b = SpeedLimiter::new(0, 1048576);
    assert!(Arc::ptr_eq(
        a.global.as_ref().unwrap(),
        b.global.as_ref().unwrap()
    ));
    let start = Instant::now();
    tokio::time::timeout(Duration::from_secs(4), async {
        tokio::join!(a.acquire(524288), b.acquire(524288));
    })
    .await
    .unwrap();
    assert!(start.elapsed() >= Duration::from_millis(950));
}
