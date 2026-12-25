//! Keep retries for the same origin together without retaining signed URLs.
use crate::security::lock_or_recover;
use reqwest::Response;
use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::{Semaphore, SemaphorePermit};
type Key = (bool, String);
fn key(raw: &str, public: bool) -> Option<Key> {
    let url = url::Url::parse(raw).ok()?;
    Some((public, url.origin().ascii_serialization()))
}
fn delays() -> &'static Mutex<HashMap<Key, Instant>> {
    static DELAYS: OnceLock<Mutex<HashMap<Key, Instant>>> = OnceLock::new();
    DELAYS.get_or_init(Default::default)
}
pub(super) fn defer(resp: &Response, public: bool, attempt: u32) -> Instant {
    let now = Instant::now();
    let delay = resp
        .headers()
        .get("retry-after")
        .and_then(|h| h.to_str().ok())
        .and_then(|v| {
            v.trim().parse::<u64>().ok().or_else(|| {
                httpdate::parse_http_date(v)
                    .ok()?
                    .duration_since(SystemTime::now())
                    .ok()
                    .map(|d| d.as_secs() + 1)
            })
        })
        .unwrap_or(2u64 << attempt.min(5))
        .clamp(1, 86400);
    let until = now + Duration::from_secs(delay);
    let Some(k) = key(resp.url().as_str(), public) else {
        return until;
    };
    let mut map = lock_or_recover(delays());
    map.retain(|_, t| *t > now);
    if map.len() >= 512 && !map.contains_key(&k) {
        return until;
    }
    let deadline = map.entry(k).or_insert(until);
    *deadline = (*deadline).max(until);
    *deadline
}
pub(super) async fn wait(raw: &str, public: bool) {
    let Some(k) = key(raw, public) else { return };
    loop {
        let deadline = lock_or_recover(delays()).get(&k).copied();
        match deadline {
            Some(t) if t > Instant::now() => tokio::time::sleep_until(t.into()).await,
            _ => return,
        }
    }
}

// Reserve before buffering. Unknown lengths count as a full-sized segment.
// The permit stays with the buffers through rate limiting, decryption and storage.
pub(super) async fn buffer(resp: &Response) -> SemaphorePermit<'static> {
    static RAM: OnceLock<Semaphore> = OnceLock::new();
    let ram = RAM.get_or_init(|| {
        Semaphore::new(match super::budget::limit() {
            0..=12 => 256,
            13..=24 => 384,
            _ => 512,
        })
    });
    let mb = resp
        .content_length()
        .unwrap_or(256 << 20)
        .div_ceil(1 << 20)
        .clamp(1, 256);
    ram.acquire_many(mb as u32)
        .await
        .expect("permanent media pool")
}

pub(super) fn html(resp: &Response) -> bool {
    resp.headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            matches!(
                v.split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase()
                    .as_str(),
                "text/html" | "application/xhtml+xml"
            )
        })
}
