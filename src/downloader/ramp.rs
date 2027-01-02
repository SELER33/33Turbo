//! Measure aggregate throughput with a stable worker count before opening more
//! ranges. Keep sampling short on high-latency links and limit speculative
//! requests on fast links where the next range may cost more than it saves.
use super::types::{Segment, SegmentState, SharedTask};
use super::MIN_SPLIT_SIZE;
use crate::security::lock_or_recover;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const ORIGIN_CACHE_TTL: Duration = Duration::from_secs(600);
const ORIGIN_CACHE_MAX_ENTRIES: usize = 128;

type OriginCache = Mutex<HashMap<(bool, String), (Instant, usize)>>;

fn origin_cache() -> &'static OriginCache {
    static CACHE: OnceLock<OriginCache> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn origin_key(url: &str, public_only: bool) -> Option<(bool, String)> {
    Some((
        public_only,
        url::Url::parse(url).ok()?.origin().ascii_serialization(),
    ))
}

pub(super) fn remember_origin(url: &str, public_only: bool, proven_workers: usize) {
    let Some(key) = origin_key(url, public_only) else {
        return;
    };
    let clamped = proven_workers.clamp(1, 32);
    let now = Instant::now();
    let mut map = lock_or_recover(origin_cache());
    if map.len() >= ORIGIN_CACHE_MAX_ENTRIES {
        map.retain(|_, (ts, _)| now.saturating_duration_since(*ts) < ORIGIN_CACHE_TTL);
        if map.len() >= ORIGIN_CACHE_MAX_ENTRIES {
            map.clear();
        }
    }
    map.insert(key, (now, clamped));
}

pub(super) fn forget_origin(url: &str, public_only: bool) {
    let Some(key) = origin_key(url, public_only) else {
        return;
    };
    lock_or_recover(origin_cache()).remove(&key);
}

#[derive(Default)]
pub(super) struct Ramp {
    sample: Option<(Instant, Vec<(usize, u64)>)>,
    previous: Option<(usize, u64)>,
    hold_until: Option<Instant>,
    plateau_count: u8,
    fast_link: bool,
    // A single slow sample can be the file system absorbing a large write.
    slow_windows: u8,
    proven_workers: usize,
    origin_seeded: bool,
    skew_probe_used: bool,
}

impl Ramp {
    pub(super) fn for_origin(url: &str, public_only: bool) -> Self {
        let mut ramp = Self::default();
        if let Some(key) = origin_key(url, public_only) {
            let now = Instant::now();
            let mut map = lock_or_recover(origin_cache());
            if let Some((ts, hint)) = map.get(&key).copied() {
                if now.saturating_duration_since(ts) < ORIGIN_CACHE_TTL {
                    let capped = hint.clamp(1, 8);
                    if capped >= 2 {
                        ramp.proven_workers = capped;
                        ramp.origin_seeded = true;
                    }
                } else {
                    map.remove(&key);
                }
            }
        }
        ramp
    }

    pub(super) fn proven_workers(&self) -> usize {
        self.proven_workers
    }
    fn growing(&mut self, now: Instant, active: usize, rate: u64, uneven: bool) -> bool {
        if let Some((old_count, old_rate)) = self.previous.take() {
            // Less than 12% gain (or half the ideal gain for a small increment)
            // usually means a shared bottleneck. Never cancel useful streams.
            let gain = (active.saturating_sub(old_count) * 50 / old_count).min(12);
            if active > old_count && rate < old_rate.saturating_mul(100 + gain as u64) / 100 {
                // One unusually slow connection can hide a real gain. Allow
                // one extra measurement, never a sequence of unbounded probes.
                if uneven && !self.skew_probe_used {
                    self.skew_probe_used = true;
                    return true;
                }
                // A sharp drop is not evidence of a stable bandwidth ceiling.
                self.plateau_count = if rate >= old_rate.saturating_mul(4) / 5 {
                    (self.plateau_count + 1).min(3)
                } else {
                    0
                };
                let seconds = 2u64 << self.plateau_count.saturating_sub(1);
                self.hold_until = Some(now + Duration::from_secs(seconds));
            } else if active > old_count {
                self.plateau_count = 0;
                self.hold_until = None;
                self.proven_workers = self.proven_workers.max(active);
                self.skew_probe_used = false;
            }
        } else if self.proven_workers == 0 {
            self.proven_workers = active;
        }
        self.hold_until.is_none_or(|t| now >= t)
    }

    fn wave_slots(&self, st: &SharedTask, slots: usize) -> usize {
        if !self.fast_link {
            return slots.min(8);
        }
        // Bound new speculative ranges, not retries or restored segments.
        let budget: usize = if st.total_size.is_some_and(|n| n <= 128 << 20) {
            2
        } else {
            4
        };
        slots.min(2).min(budget.saturating_sub(st.segments.len()))
    }

    pub(super) fn schedule(
        &mut self,
        st: &mut SharedTask,
        now: Instant,
        max_threads: usize,
        rate_cap: Option<u64>,
        pending: &mut Vec<(usize, u64, bool)>,
    ) {
        let active = st.active_workers;
        if active == 0 {
            self.sample = None;
            return;
        }
        if active >= 2 {
            self.origin_seeded = false;
        }
        let setup_ms = st.setup_ms().max(5);
        let proven_target = self.proven_workers.max(1).min(max_threads);

        // Path A: When a worker finishes early and releases a slot below the
        // already-proven concurrency level (or warm origin cache once Range 206
        // is confirmed at active >= 2), immediately replenish it from the largest tails.
        if st.supports_range == Some(true)
            && (!self.origin_seeded || active >= 2)
            && active < proven_target
            && !st
                .segments
                .iter()
                .any(|s| matches!(s.state, SegmentState::Connecting | SegmentState::Pending))
        {
            let slots = self.wave_slots(st, proven_target - active);
            let per_stream = self
                .sample
                .as_ref()
                .and_then(|(started, counts)| {
                    let dt = now.saturating_duration_since(*started).as_secs_f64();
                    if dt < 0.02 {
                        return None;
                    }
                    let mut sum = 0u64;
                    let mut n = 0u64;
                    for (id, prev_done) in counts {
                        if let Some(s) = st.segments.iter().find(|x| x.id == *id) {
                            sum += s.done.saturating_sub(*prev_done);
                            n += 1;
                        }
                    }
                    (n > 0 && sum > 0).then(|| ((sum as f64 / dt) as u64 / n).max(1))
                })
                .unwrap_or_else(|| (MIN_SPLIT_SIZE * 2).max(1));

            let mut candidates: Vec<_> = st
                .segments
                .iter()
                .enumerate()
                .filter(|(_, s)| s.state == SegmentState::Downloading)
                .filter_map(|(i, s)| {
                    let remaining = st.segment_undone(i).saturating_sub(s.in_flight);
                    split_size(remaining, per_stream, per_stream, setup_ms).map(|size| (size, i))
                })
                .collect();
            candidates.sort_unstable_by(|a, b| b.cmp(a));
            subdivide_top_candidates(st, &candidates, slots, per_stream, setup_ms, pending);
            if !pending.is_empty() {
                self.sample = None;
                return;
            }
        }

        // Path B: Throughput-measured expansion past current active count.
        if st
            .segments
            .iter()
            .filter(|s| s.state == SegmentState::Downloading && s.done != 0)
            .count()
            != active
        {
            self.sample = None;
            return;
        }
        let live = || {
            st.segments
                .iter()
                .enumerate()
                .filter(|(_, s)| s.state == SegmentState::Downloading)
        };
        let snapshot = || live().map(|(_, s)| (s.id, s.done)).collect::<Vec<_>>();
        let (start, counts) = self.sample.get_or_insert_with(|| (now, snapshot()));
        if counts.len() != active
            || !live()
                .zip(counts.iter())
                .all(|((_, s), (id, _))| s.id == *id)
        {
            self.sample = Some((now, snapshot()));
            return;
        }
        let elapsed = now.saturating_duration_since(*start);
        let sample_ms = if active == 1 || (setup_ms >= 80 && !self.fast_link) {
            50
        } else {
            100
        };
        if elapsed < Duration::from_millis(sample_ms) {
            return;
        }
        *start = now;
        let rates: Vec<_> = live()
            .zip(counts.iter_mut())
            .map(|((i, s), (_, last))| {
                let bytes = s.done.saturating_sub(*last);
                *last = s.done;
                (i, (bytes as f64 / elapsed.as_secs_f64()) as u64)
            })
            .collect();
        let rate = rates.iter().map(|v| v.1).sum::<u64>();
        let peak = rates.iter().map(|v| v.1).max().unwrap_or(0);
        let uneven = rates.iter().any(|v| v.1 < peak / 2);
        let per_stream = rate / active as u64;
        // Hysteresis prevents a successful split from immediately disabling
        // the guard when the same aggregate bandwidth is shared by more peers.
        if setup_ms <= 25 && per_stream >= 32 << 20 {
            self.fast_link = true;
            self.slow_windows = 0;
        } else if self.fast_link {
            self.slow_windows = if rate < 24 << 20 || setup_ms > 60 {
                self.slow_windows.saturating_add(1)
            } else {
                0
            };
            if self.slow_windows >= 3 {
                self.fast_link = false;
            }
        }
        // Finish short, already fast transfers sequentially. On long ones
        // require a measured gain before going beyond the first range probe.
        if self.fast_link
            && active == 1
            && st.mirror_pool.is_empty()
            && (st.segments.iter().any(|s| s.in_flight >= 1024 * 1024)
                || st
                    .total_size
                    .is_some_and(|n| n.saturating_sub(st.downloaded) <= rate))
        {
            return;
        }
        let scaling = self.previous.is_some_and(|(old_count, old_rate)| {
            active > old_count && rate >= old_rate.saturating_add(old_rate / 2)
        });
        if rate == 0
            || rate_cap.is_some_and(|cap| rate >= cap.saturating_mul(9) / 10)
            || !self.growing(now, active, rate, uneven)
        {
            return;
        }

        // A single initial probe preserves Retry-After semantics.
        let step = if active >= 2 && st.supports_range == Some(true) {
            active.saturating_mul(3)
        } else {
            1
        };
        let free = (max_threads - active).min(step);
        let slots = if active >= 8
            && scaling
            && !uneven
            && setup_ms >= 60
            && !self.fast_link
            && rate_cap.is_none()
            && st.supports_range == Some(true)
            && st.total_failures == 0
            && st.throttled_until.is_none()
        {
            // Save a full round trip only after two successful waves. Never
            // use this path on an unproven, shared or throttled origin.
            free.min(16)
        } else {
            self.wave_slots(st, free)
        };
        if slots == 0 {
            return;
        }
        let mut candidates: Vec<_> = rates
            .into_iter()
            .filter_map(|(i, measured)| {
                let remaining = st
                    .segment_undone(i)
                    .saturating_sub(st.segments[i].in_flight);
                let (current, peer) = if measured < peak / 2 {
                    (measured, peak)
                } else {
                    (per_stream, per_stream)
                };
                split_size(remaining, current, peer, setup_ms).map(|size| (size, i))
            })
            .collect();
        candidates.sort_unstable_by(|a, b| b.cmp(a));
        if active >= 2 && st.supports_range == Some(true) {
            subdivide_top_candidates(st, &candidates, slots, per_stream, setup_ms, pending);
        } else {
            candidates.truncate(slots);
            // Insert at descending indices so earlier entries cannot shift.
            candidates.sort_unstable_by_key(|&(_, i)| std::cmp::Reverse(i));
            for (size, i) in candidates {
                let start = st.segment_end(i) + 1 - size;
                let id = st.next_segment_id;
                st.next_segment_id += 1;
                st.segments.insert(
                    i + 1,
                    Segment {
                        id,
                        start,
                        done: 0,
                        in_flight: 0,
                        state: SegmentState::Pending,
                        fail_count: 0,
                        next_retry_at: None,
                        generation: 0,
                    },
                );
                pending.push((id, 0, false));
            }
        }
        if !pending.is_empty() {
            self.previous = Some((active, rate));
            self.sample = None;
        }
    }
}

/// Shared by Path A (freed-slot replenishment) and Path B (Wave 2+ multi-segment fan-out).
/// Allocates up to `slots` new splits across the largest eligible tails while keeping
/// every piece >= `minimum` and leaving `setup_ms` of lead work for the live stream.
fn subdivide_top_candidates(
    st: &mut SharedTask,
    candidates: &[(u64, usize)],
    slots: usize,
    per_stream: u64,
    setup_ms: u64,
    pending: &mut Vec<(usize, u64, bool)>,
) {
    if candidates.is_empty() || slots == 0 {
        return;
    }
    let lead = per_stream.saturating_mul(setup_ms) / 1000;
    let minimum = min_piece(per_stream).max(lead).max(per_stream / 20);
    let take_n = candidates.len().min(slots);
    let mut plan: Vec<(usize, u64, u64, usize)> = candidates[..take_n]
        .iter()
        .map(|&(tail_size, seg_idx)| {
            let remaining = st
                .segment_undone(seg_idx)
                .saturating_sub(st.segments[seg_idx].in_flight);
            let available = remaining.saturating_sub(lead);
            (seg_idx, tail_size, available, 1usize)
        })
        .collect();
    let mut total_splits = plan.len();
    while total_splits < slots {
        let best = plan
            .iter()
            .enumerate()
            .filter_map(|(k, &(_, _, available, extra))| {
                let next_extra = extra + 1;
                let chunk = available / (next_extra + 1) as u64;
                (chunk >= minimum).then_some((chunk, k))
            })
            .max_by_key(|&(chunk, _)| chunk);
        let Some((_, k)) = best else { break };
        plan[k].3 += 1;
        total_splits += 1;
    }
    // Insert at descending segment indices so earlier entries cannot shift.
    plan.sort_unstable_by_key(|&(seg_idx, _, _, _)| std::cmp::Reverse(seg_idx));
    for (seg_idx, tail_size, available, extra) in plan {
        let end = st.segment_end(seg_idx);
        if extra == 1 {
            let start = end + 1 - tail_size;
            let id = st.next_segment_id;
            st.next_segment_id += 1;
            st.segments.insert(
                seg_idx + 1,
                Segment {
                    id,
                    start,
                    done: 0,
                    in_flight: 0,
                    state: SegmentState::Pending,
                    fail_count: 0,
                    next_retry_at: None,
                    generation: 0,
                },
            );
            pending.push((id, 0, false));
        } else {
            let chunk = available / (extra + 1) as u64;
            // Iterate ascending so each insert at `seg_idx + 1` pushes larger starts right,
            // keeping `st.segments` strictly sorted by ascending `start`.
            for p in 1..=extra {
                let start = end + 1 - chunk * p as u64;
                let id = st.next_segment_id;
                st.next_segment_id += 1;
                st.segments.insert(
                    seg_idx + 1,
                    Segment {
                        id,
                        start,
                        done: 0,
                        in_flight: 0,
                        state: SegmentState::Pending,
                        fail_count: 0,
                        next_retry_at: None,
                        generation: 0,
                    },
                );
                pending.push((id, 0, false));
            }
        }
    }
}

fn min_piece(rate: u64) -> u64 {
    // At 128 KiB/s a 256 KiB tail costs two seconds. Keep the RTT guard.
    if (32 * 1024..384 * 1024).contains(&rate) {
        MIN_SPLIT_SIZE / 2
    } else {
        MIN_SPLIT_SIZE
    }
}

// Leave enough work for the original stream to cover the request's setup.
fn split_size(remaining: u64, current: u64, peer: u64, setup_ms: u64) -> Option<u64> {
    let current = current.max(peer / 16).max(1);
    let available = remaining.saturating_sub(current.saturating_mul(setup_ms) / 1000);
    let tail = ((available as u128 * peer as u128) / (current as u128 + peer as u128)) as u64;
    let minimum = min_piece(peer)
        .max(peer.saturating_mul(setup_ms) / 1000)
        .max(peer / 20);
    (tail >= minimum).then_some(tail)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Arc;

    fn make_task(total: u64, setup_ms: u64, supports_range: Option<bool>) -> SharedTask {
        SharedTask {
            wake: Arc::new(tokio::sync::Notify::new()),
            public_only: false,
            original_url: "https://example.com/file.bin".into(),
            effective_url: "https://example.com/file.bin".into(),
            url_expires_at: None,
            split_locked: false,
            dynamic_limit: 32,
            retry_until: None,
            throttled_until: None,
            split_cooldown_until: None,
            last_url_refresh_at: None,
            total_size: Some(total),
            supports_range,
            use_handover: false,
            http2_fallback: false,
            request_http2_fallback: false,
            negotiated_protocol: None,
            etag: None,
            last_modified: None,
            downloaded: 0,
            segments: vec![Segment {
                id: 0,
                start: 0,
                done: 128 * 1024,
                in_flight: 0,
                state: SegmentState::Downloading,
                fail_count: 0,
                next_retry_at: None,
                generation: 0,
            }],
            next_segment_id: 1,
            active_workers: 1,
            last_per_stream_bps: 0,
            connect_total_ms: setup_ms,
            connect_count: 1,
            consecutive_failures: 0,
            total_failures: 0,
            last_error: None,
            fatal_error: None,
            file: None,
            disk_writer: None,
            temp_path: None,
            final_path: Some(PathBuf::from("file.bin")),
            filename: "file.bin".into(),
            unknown_size_done: false,
            mirror_pool: Vec::new(),
        }
    }

    #[test]
    fn range_boundaries_depend_on_source_and_link_lifetime() {
        let mb = 1u64 << 20;
        let mut st = make_task(1 << 30, 5, Some(true));
        let mut tail = st.segments[0].clone();
        tail.start = 512 * mb;
        tail.id = 1;
        st.segments.push(tail);
        assert_eq!(st.range_end(0, mb, false), Some(512 * mb - 1));
        assert_eq!(st.range_end(1, 512 * mb, false), None);
        for (bps, size) in [(0, 4), (mb / 2, 4), (3 * mb, 12), (u64::MAX, 64)] {
            st.last_per_stream_bps = bps;
            assert_eq!(st.range_end(1, 512 * mb, true), Some((512 + size) * mb - 1));
        }
        assert_eq!(st.range_end(0, 510 * mb, true), Some(512 * mb - 1));
        st.url_expires_at = Some(Instant::now() + Duration::from_secs(30));
        assert_eq!(st.range_end(0, mb, true), None);
        assert_eq!(st.range_end(0, mb, false), None);
        st.url_expires_at = None;
        st.supports_range = Some(false);
        assert_eq!(st.range_end(0, mb, false), None);
    }

    #[test]
    fn plateau_backoff_is_bounded_and_resets_on_recovery_or_drop() {
        let mut t = Instant::now();
        let mut r = Ramp::default();
        r.proven_workers = 2;
        for seconds in [2, 4, 8, 8] {
            r.previous = Some((2, 1000));
            assert!(!r.growing(t, 4, 1020, false));
            assert_eq!(r.hold_until, Some(t + Duration::from_secs(seconds)));
            t += Duration::from_secs(seconds);
            assert!(r.growing(t, 4, 1020, false));
            assert_eq!(r.proven_workers(), 2);
        }
        r.previous = Some((4, 1020));
        assert!(!r.growing(t, 6, 600, false));
        assert_eq!(r.hold_until, Some(t + Duration::from_secs(2)));
        assert_eq!(r.plateau_count, 0);
        t += Duration::from_secs(2);
        r.previous = Some((6, 600));
        assert!(r.growing(t, 8, 950, false));
        assert_eq!(r.proven_workers(), 8);
        assert!(r.hold_until.is_none());
    }

    #[test]
    fn fast_local_growth_is_bounded_even_with_a_warm_origin_hint() {
        let mb = 1u64 << 20;
        let mut st = make_task(1024 * mb, 5, Some(true));
        let mut r = Ramp::default();
        r.origin_seeded = true;
        r.proven_workers = 8;
        let t = Instant::now();
        let mut pending = Vec::new();
        r.schedule(&mut st, t, 32, None, &mut pending);
        st.segments[0].done += 12 * mb;
        r.schedule(
            &mut st,
            t + Duration::from_millis(60),
            32,
            None,
            &mut pending,
        );
        assert_eq!(pending.len(), 1);
        assert!(r.fast_link);
        for step in 1..=4 {
            st.active_workers = st.segments.len();
            for seg in &mut st.segments {
                seg.state = SegmentState::Downloading;
                seg.done += mb;
            }
            pending.clear();
            r.schedule(
                &mut st,
                t + Duration::from_millis(60 + step * 10),
                32,
                None,
                &mut pending,
            );
            assert!(pending.len() <= 2);
        }
        assert_eq!(st.segments.len(), 4);
        assert!(st
            .segments
            .windows(2)
            .all(|w| w[0].start + w[0].done < w[1].start));
    }

    #[test]
    fn fast_short_or_write_bound_transfers_stay_sequential() {
        let mb = 1u64 << 20;
        for (size, backlog) in [(96 * mb, 0), (1024 * mb, 2 * mb)] {
            let mut st = make_task(size, 6, Some(true));
            st.segments[0].in_flight = backlog;
            let mut ramp = Ramp::default();
            let start = Instant::now();
            let mut pending = Vec::new();
            ramp.schedule(&mut st, start, 32, None, &mut pending);
            st.segments[0].done += 12 * mb;
            st.downloaded = st.segments[0].done;
            ramp.schedule(
                &mut st,
                start + Duration::from_millis(60),
                32,
                None,
                &mut pending,
            );
            assert!(ramp.fast_link && pending.is_empty());
            // Release pressure and slow down. The first probe is still a single Range.
            st.segments[0].in_flight = 0;
            st.segments[0].done += mb;
            st.downloaded = st.segments[0].done;
            ramp.schedule(
                &mut st,
                start + Duration::from_millis(160),
                32,
                None,
                &mut pending,
            );
            assert_eq!(pending.len(), 1);
        }
    }

    #[test]
    fn large_waves_require_measured_scaling_and_a_healthy_origin() {
        for (failures, cap, expected) in [(0, None, 16), (1, None, 8), (0, Some(64 << 20), 8)] {
            let mut st = make_task(128 << 20, 220, Some(true));
            let base = st.segments[0].clone();
            st.segments = (0..8)
                .map(|id| Segment {
                    id,
                    start: (id as u64) * (16 << 20),
                    ..base.clone()
                })
                .collect();
            st.next_segment_id = 8;
            st.active_workers = 8;
            st.total_failures = failures;
            let mut ramp = Ramp {
                previous: Some((2, 4 << 20)),
                ..Ramp::default()
            };
            let start = Instant::now();
            let mut pending = Vec::new();
            ramp.schedule(&mut st, start, 32, cap, &mut pending);
            for seg in &mut st.segments {
                seg.done += 128 * 1024;
            }
            ramp.schedule(
                &mut st,
                start + Duration::from_millis(65),
                32,
                cap,
                &mut pending,
            );
            assert_eq!(pending.len(), expected);
            assert!(st
                .segments
                .windows(2)
                .all(|p| p[0].start + p[0].done < p[1].start));
        }
    }

    #[test]
    fn skip_short_tails_and_account_for_actual_header_latency() {
        let mb = 1 << 20;
        assert_eq!(split_size(2 * mb, 8 * mb, 8 * mb, 200), None);
        assert!(split_size(2 * mb, 8 * mb, 8 * mb, 20).is_some());
        assert_eq!(split_size(MIN_SPLIT_SIZE, 1, 1, 10), None);
        assert!(split_size(384 * 1024, 128 * 1024, 128 * 1024, 220).is_some());
        assert!(split_size(384 * 1024, 128 * 1024, 128 * 1024, 2000).is_none());
        assert!(split_size(8 * mb, mb, 8 * mb, 50).unwrap() > 6 * mb);
        assert!(split_size(8 * mb, 0, 8 * mb, 50).unwrap() < 8 * mb);
    }
    #[test]
    fn growth_pauses_on_plateaus_then_rechecks() {
        let t = Instant::now();
        let mut r = Ramp::default();
        r.previous = Some((1, 1000));
        assert!(r.growing(t, 2, 1800, false));
        assert_eq!(r.proven_workers, 2);
        r.previous = Some((2, 1800));
        assert!(!r.growing(t, 4, 1850, false));
        assert!(!r.growing(t + Duration::from_secs(1), 4, 1840, false));
        assert!(r.growing(t + Duration::from_secs(2), 4, 1840, false));
    }
    #[test]
    fn uneven_links_only_get_one_extra_probe() {
        let t = Instant::now();
        let mut r = Ramp::default();
        r.previous = Some((1, 1000));
        assert!(r.growing(t, 2, 1050, true));
        r.previous = Some((2, 1050));
        assert!(!r.growing(t, 4, 1090, true));
    }
    #[test]
    fn wave_one_probes_single_range_then_wave_two_expands_fast() {
        let mut st = make_task(66 * 1024 * 1024, 220, Some(true));
        let mut ramp = Ramp::default();
        let t0 = Instant::now();
        let mut pending = Vec::new();
        ramp.schedule(&mut st, t0, 32, None, &mut pending);
        assert!(pending.is_empty());
        // Simulate 2 MiB/s over 100 ms (~200 KiB): Wave 1 sends exactly 1 Range probe (1 -> 2)
        st.segments[0].done += 200 * 1024;
        ramp.schedule(&mut st, t0 + Duration::from_millis(100), 32, None, &mut pending);
        assert_eq!(pending.len(), 1, "Wave 1 must send a single Range probe");
        assert_eq!(st.segments.len(), 2);

        // Once Wave 1 probe is Downloading with real data, Wave 2 can expand immediately
        st.active_workers = 2;
        st.segments[1].state = SegmentState::Downloading;
        st.segments[1].done = 128 * 1024;
        pending.clear();
        let t_sample = t0 + Duration::from_millis(150);
        ramp.schedule(&mut st, t_sample, 32, None, &mut pending);
        assert!(pending.is_empty(), "first call captures wave 2 baseline");
        st.segments[0].done += 250 * 1024;
        st.segments[1].done += 250 * 1024;
        ramp.schedule(&mut st, t_sample + Duration::from_millis(120), 32, None, &mut pending);
        assert_eq!(pending.len(), 6, "Wave 2 fans out directly from 2 -> 8 workers on large tails");
        assert_eq!(st.segments.len(), 8);
        assert!(
            st.segments.windows(2).all(|w| w[0].start < w[1].start),
            "segments must stay strictly sorted by ascending start"
        );
    }
    #[test]
    fn origin_cache_remembers_and_forgets_and_keeps_wave_one_single() {
        let origin = "https://origin-cache-test.example/assets/archive.zip?sig=secret";
        forget_origin(origin, true);
        remember_origin(origin, true, 16);
        let mut ramp = Ramp::for_origin("https://origin-cache-test.example/other.bin", true);
        assert_eq!(ramp.proven_workers(), 8, "origin hint must be capped at 8");
        assert!(ramp.origin_seeded);

        // Wave 1 must still emit a single Range probe for 503 safety
        let mut st = make_task(64 * 1024 * 1024, 60, Some(true));
        let t0 = Instant::now();
        let mut pending = Vec::new();
        ramp.schedule(&mut st, t0, 32, None, &mut pending);
        assert!(pending.is_empty(), "seeded origin waits for Wave 1 before fanning out");

        // Once active >= 2 confirms Range 206, Path A fans out directly up to origin hint
        st.active_workers = 2;
        st.segments.push(Segment {
            id: 1,
            start: 32 * 1024 * 1024,
            done: 128 * 1024,
            in_flight: 0,
            state: SegmentState::Downloading,
            fail_count: 0,
            next_retry_at: None,
            generation: 0,
        });
        st.next_segment_id = 2;
        ramp.schedule(&mut st, t0 + Duration::from_millis(20), 32, None, &mut pending);
        assert_eq!(pending.len(), 6, "after Wave 1 confirms 206, fan out 2 -> 8");
        assert!(
            st.segments.windows(2).all(|w| w[0].start < w[1].start),
            "segments must stay strictly sorted by ascending start"
        );

        forget_origin("https://origin-cache-test.example/reset.bin", true);
        let reset = Ramp::for_origin(origin, true);
        assert_eq!(reset.proven_workers(), 0);
        assert!(!reset.origin_seeded);
    }
    #[test]
    fn replenishes_freed_slots_below_proven_workers_during_hold() {
        let mut st = make_task(64 * 1024 * 1024, 60, Some(true));
        st.segments[0].done = 2 * 1024 * 1024;
        let mut ramp = Ramp::default();
        let t0 = Instant::now();
        ramp.proven_workers = 4;
        ramp.hold_until = Some(t0 + Duration::from_secs(2));
        let mut pending = Vec::new();
        ramp.schedule(&mut st, t0, 32, None, &mut pending);
        assert_eq!(pending.len(), 3, "should immediately refill freed slots up to proven_workers");
    }
}
