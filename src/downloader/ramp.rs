//! Measure aggregate throughput with a stable worker count before opening more
//! ranges. The scheduler's 150 ms UI average includes setup time and is too
//! slow to use as feedback for short transfers.
use super::types::{Segment, SegmentState, SharedTask};
use super::MIN_SPLIT_SIZE;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Ramp {
    sample: Option<(Instant, Vec<(usize, u64)>)>,
    previous: Option<(usize, u64)>,
    hold_until: Option<Instant>,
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
                self.hold_until = Some(now + Duration::from_secs(4));
            }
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
        if active == 0
            || st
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

        // Probe unknown Range support with exactly one request. After a 206,
        // grow by at most one extra worker per live stream and four handshakes.
        let slots = (max_threads - active)
            .min(active)
            .min(if st.supports_range == Some(true) {
                4
            } else {
                1
            });
        let per_stream = rate / active as u64;
        let setup_ms = st.setup_ms().max(5);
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
        r.previous = Some((2, 1800));
        assert!(!r.growing(t, 4, 1850, false));
        assert!(!r.growing(t + Duration::from_secs(2), 4, 1840, false));
        assert!(r.growing(t + Duration::from_secs(4), 4, 1840, false));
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
}
