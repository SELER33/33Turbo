//! One fair permit pool for transfers in the shared engine process.
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    OnceLock,
};
use tokio::sync::{Semaphore, SemaphorePermit};
static POOL: OnceLock<Semaphore> = OnceLock::new();
static ACTIVE: AtomicUsize = AtomicUsize::new(0);
fn slots(total: u64, available: u64) -> usize {
    // Small machines with several GiB genuinely free can afford the bounded
    // write queue and more TCP windows. Keep every low-memory cap below.
    let ceiling = match total {
        3..=4 if available >= 2048 => 24,
        0..=4 => 12,
        5..=8 if available >= 3072 => 32,
        5..=8 => 24,
        9..=15 => 40,
        _ => 64,
    };
    ceiling.min(match available {
        0..=511 => 4,
        512..=1023 => 8,
        1024..=2047 => 16,
        2048..=4095 => 32,
        _ => 64,
    })
}
#[cfg(windows)]
fn memory_limit() -> usize {
    #[repr(C)]
    struct Memory {
        length: u32,
        load: u32,
        total: u64,
        free: u64,
        rest: [u64; 5],
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalMemoryStatusEx(p: *mut Memory) -> i32;
    }
    let mut m = Memory {
        length: std::mem::size_of::<Memory>() as u32,
        load: 0,
        total: 0,
        free: 0,
        rest: [0; 5],
    };
    // SAFETY: writable MEMORYSTATUSEX layout, initialized dwLength.
    if unsafe { GlobalMemoryStatusEx(&mut m) } == 0 {
        return 16;
    }
    slots((m.total + (1 << 29)) >> 30, m.free >> 20)
}
#[cfg(target_os = "linux")]
fn memory_limit() -> usize {
    let Ok(info) = std::fs::read_to_string("/proc/meminfo") else {
        return 16;
    };
    let mut total_kib = None;
    let mut avail_kib = None;
    for line in info.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total_kib = rest.split_whitespace().next().and_then(|v| v.parse::<u64>().ok());
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail_kib = rest.split_whitespace().next().and_then(|v| v.parse::<u64>().ok());
        }
    }
    match (total_kib, avail_kib) {
        (Some(t), Some(a)) => slots((t + (1 << 19)) >> 20, a >> 10),
        _ => 16,
    }
}
#[cfg(not(any(windows, target_os = "linux")))]
fn memory_limit() -> usize {
    16
}
pub(crate) fn limit() -> usize {
    static MAX: OnceLock<usize> = OnceLock::new();
    *MAX.get_or_init(memory_limit)
}
fn pool() -> &'static Semaphore {
    POOL.get_or_init(|| Semaphore::new(limit()))
}
pub(crate) async fn permit() -> SemaphorePermit<'static> {
    pool().acquire().await.expect("permanent pool")
}
pub(crate) fn spare() -> Option<SemaphorePermit<'static>> {
    pool().try_acquire().ok()
}
pub(crate) struct Transfer;
impl Transfer {
    pub(crate) fn begin() -> Self {
        ACTIVE.fetch_add(1, Ordering::Relaxed);
        Self
    }
}
impl Drop for Transfer {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, Ordering::Relaxed);
    }
}
pub(crate) fn share() -> usize {
    // Reduce new splits under memory pressure; never abandon in-flight ranges.
    let cap = limit().min(memory_limit());
    let fair = cap.div_ceil(ACTIVE.load(Ordering::Relaxed).max(1));
    // Lend a bounded share of spare slots; every worker still needs a permit.
    fair.saturating_add(pool().available_permits() / 4).min(cap)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn memory_tiers() {
        assert_eq!(slots(32, 8000), 64);
        assert_eq!(slots(8, 5000), 32);
        assert_eq!(slots(8, 3000), 24);
        assert_eq!(slots(4, 2100), 24);
        assert_eq!(slots(4, 1800), 12);
        assert_eq!(slots(8, 800), 8);
        assert_eq!(slots(16, 300), 4);
    }
    #[tokio::test]
    async fn budget_returns_on_drop() {
        let s = Semaphore::new(slots(32, 8192));
        let p = s.acquire_many(64).await.unwrap();
        assert!(s.try_acquire().is_err());
        drop(p);
        assert_eq!(s.available_permits(), 64);
    }
}
