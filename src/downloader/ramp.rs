//! Measure aggregate throughput with a stable worker count before opening more
//! ranges. Uses RTT-aware settle and sampling windows so TCP slow-start does not
//! trigger false plateau freezes on high-latency links.
use super::types::{Segment, SegmentState, SharedTask};
use super::MIN_SPLIT_SIZE;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Ramp {
    sample: Option<(Instant, Vec<(usize, u64)>)>,
    previous: Option<(usize, u64)>,
    hold_until: Option<Instant>,
    proven_workers: usize,
    skew_probe_used: bool,
}

impl Ramp {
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
                self.hold_until = Some(now + Duration::from_secs(2));
            } else {
                self.proven_workers = self.proven_workers.max(active);
                self.skew_probe_used = false;
            }
        } else if self.proven_workers < active {
            self.proven_workers = active;
        }
        self.hold_until.is_none_or(|t| now >= t)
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
        let setup_ms = st.setup_ms().max(5);
        let proven_target = self.proven_workers.max(1).min(max_threads);

        // Path A: When a worker finishes early and releases a slot below the
        // already-proven concurrency level, immediately replenish it from the
        // largest remaining tails (even during a plateau hold).
        if st.supports_range == Some(true)
            && active < proven_target
            && !st
                .segments
                .iter()
                .any(|s| matches!(s.state, SegmentState::Connecting | SegmentState::Pending))
        {
            let slots = (proven_target - active).min(4);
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
            if slots > 1 && candidates.len() < slots {
                // When fewer downloading segments remain than freed slots (e.g. one
                // slow segment left with a large tail), divide the largest tail evenly.
                if let Some(&(tail_size, seg_idx)) = candidates.first() {
                    let minimum = MIN_SPLIT_SIZE
                        .max(per_stream.saturating_mul(setup_ms) / 1000)
                        .max(per_stream / 20);
                    let remaining = st
                        .segment_undone(seg_idx)
                        .saturating_sub(st.segments[seg_idx].in_flight);
                    let extra_parts = (tail_size / minimum).min((slots + 1 - candidates.len()) as u64) as usize;
                    if extra_parts >= 2 {
                        let available = remaining.saturating_sub(per_stream.saturating_mul(setup_ms) / 1000);
                        let chunk = available / (extra_parts + 1) as u64;
                        if chunk >= minimum {
                            let end = st.segment_end(seg_idx);
                            for p in (1..=extra_parts).rev() {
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
                            self.sample = None;
                            return;
                        }
                    }
                }
            }
            candidates.truncate(slots);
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
        if elapsed < Duration::from_millis(if active == 1 { 50 } else { 100 }) {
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
        if rate == 0
            || rate_cap.is_some_and(|cap| rate >= cap.saturating_mul(9) / 10)
            || !self.growing(now, active, rate, uneven)
        {
            return;
        }

        // Fast Wave 1 only after a real 206 was observed? No: keep the first
        // Range request single so a server returning 503 Retry-After on its first
        // Range request is never hit by a burst of concurrent speculative splits.
        // Once Range 206 is confirmed (active >= 2), grow aggressively up to 8 new
        // handshakes per wave (e.g. 2 -> 8 -> 16 -> 24 -> 32).
        let slots = if active == 1 {
            (max_threads - active).min(1)
        } else {
            (max_threads - active)
                .min(if st.supports_range == Some(true) {
                    active.saturating_mul(3).min(8)
                } else {
                    1
                })
        };
        let per_stream = rate / active as u64;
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
        if !pending.is_empty() {
            self.previous = Some((active, rate));
            self.sample = None;
        }
    }
}

// Leave enough work for the original stream to cover the new request's setup
// time. Ignore tails smaller than 256 KiB or one more round trip of work.
fn split_size(remaining: u64, current: u64, peer: u64, setup_ms: u64) -> Option<u64> {
    let current = current.max(peer / 16).max(1);
    let available = remaining.saturating_sub(current.saturating_mul(setup_ms) / 1000);
    let tail = ((available as u128 * peer as u128) / (current as u128 + peer as u128)) as u64;
    let minimum = MIN_SPLIT_SIZE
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
            connect_total_ms: setup_ms,
            connect_count: 1,
            consecutive_failures: 0,
            total_failures: 0,
            last_error: None,
            fatal_error: None,
            file: None,
            temp_path: None,
            final_path: Some(PathBuf::from("file.bin")),
            filename: "file.bin".into(),
            unknown_size_done: false,
            mirror_pool: Vec::new(),
        }
    }

    #[test]
    fn skip_short_tails_and_account_for_actual_header_latency() {
        let mb = 1 << 20;
        assert_eq!(split_size(2 * mb, 8 * mb, 8 * mb, 200), None);
        assert!(split_size(2 * mb, 8 * mb, 8 * mb, 20).is_some());
        assert_eq!(split_size(MIN_SPLIT_SIZE, 1, 1, 10), None);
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
        assert_eq!(pending.len(), 2, "Wave 2 splits all active streams up to cap");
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
