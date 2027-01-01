use crate::{
    downloader::{self, ControlSignal, DownloadOutcome, DownloadRequest, ProgressSnapshot},
    AppConfig,
};
use futures_util::{stream::FuturesUnordered, StreamExt};
use reqwest::StatusCode;
use sha2::{Digest, Sha256};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::watch;

#[derive(Debug, Clone)]
pub(crate) struct MirrorCandidate {
    pub(crate) url: String,
    pub(crate) score: f64,
    pub(crate) measured: bool,
    pub(crate) supports_range: bool,
    pub(crate) total_size: Option<u64>,
    pub(crate) etag: Option<String>,
    pub(crate) last_modified: Option<String>,
    pub(crate) sample_hash: Option<[u8; 32]>,
    pub(crate) sample_len: usize,
}

fn parse_range_total(header: Option<&str>) -> Option<u64> {
    let h = header?.trim();
    let (_, total_str) = h.rsplit_once('/')?;
    total_str.trim().parse::<u64>().ok()
}

// Short-lived throughput samples contain only the origin, never the path or query.
fn sustained(url: &str, public: bool, sample: Option<f64>) -> Option<f64> {
    type Rates = std::collections::HashMap<(bool, String), (Instant, f64)>;
    static RATES: std::sync::OnceLock<Mutex<Rates>> = std::sync::OnceLock::new();
    let key = (
        public,
        url::Url::parse(url).ok()?.origin().ascii_serialization(),
    );
    let mut map = crate::security::lock_or_recover(RATES.get_or_init(Default::default));
    map.retain(|_, (t, _)| t.elapsed() < Duration::from_secs(600));
    let old = map.get(&key).map(|p| p.1);
    if let Some(v) = sample {
        if map.len() >= 128 {
            map.clear()
        }
        map.insert(
            key,
            (Instant::now(), old.map_or(v, |prev| prev * 0.3 + v * 0.7)),
        );
    }
    old
}
pub(crate) fn note_rate(url: &str, public: bool, bytes: u64, seconds: f64) {
    if seconds >= 2. && bytes >= 512 * 1024 {
        sustained(url, public, Some(bytes as f64 / seconds));
    }
}

pub(crate) async fn rank_detailed(
    cfg: &AppConfig,
    urls: Vec<String>,
) -> Result<Vec<MirrorCandidate>, String> {
    if urls.len() < 2 {
        return Ok(urls
            .into_iter()
            .map(|url| MirrorCandidate {
                url,
                score: 0.0,
                measured: false,
                supports_range: false,
                total_size: None,
                etag: None,
                last_modified: None,
                sample_hash: None,
                sample_len: 0,
            })
            .collect());
    }
    if cfg.public_only && urls.iter().any(|u| !crate::security::public_url(u)) {
        return Err("仅允许访问公网下载地址".into());
    }
    let client = downloader::build_http_client(cfg)?;
    let mut probes = FuturesUnordered::new();
    let mut results: Vec<MirrorCandidate> = urls
        .iter()
        .cloned()
        .map(|url| MirrorCandidate {
            url,
            score: 0.0,
            measured: false,
            supports_range: false,
            total_size: None,
            etag: None,
            last_modified: None,
            sample_hash: None,
            sample_len: 0,
        })
        .collect();
    for (index, url) in urls.into_iter().enumerate() {
        let c = client.clone();
        probes.push(async move {
            downloader::flow::wait(&url, cfg.public_only).await;
            let _slot = downloader::budget::permit().await;
            let t = Instant::now();
            let probed = tokio::time::timeout(Duration::from_secs(4), async {
                let mut r = c
                    .get(&url)
                    .header("Accept-Encoding", "identity")
                    .header("Range", "bytes=0-65535")
                    .send()
                    .await
                    .ok()?;
                if matches!(r.status().as_u16(), 429 | 503) {
                    downloader::flow::defer(&r, cfg.public_only, 0);
                }
                if r.headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|v| v.to_ascii_lowercase().starts_with("text/html"))
                    || !r.status().is_success()
                {
                    return None;
                }
                let supports_range = r.status() == StatusCode::PARTIAL_CONTENT;
                let total_size = parse_range_total(
                    r.headers()
                        .get("content-range")
                        .and_then(|v| v.to_str().ok()),
                )
                .or_else(|| {
                    if r.status() == StatusCode::OK {
                        r.content_length()
                    } else {
                        None
                    }
                });
                let etag = r
                    .headers()
                    .get("etag")
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.to_string());
                let last_modified = r
                    .headers()
                    .get("last-modified")
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.to_string());
                let mut hasher = Sha256::new();
                let mut n = 0usize;
                while n < 65536 {
                    let Some(b) = r.chunk().await.ok()? else {
                        break;
                    };
                    let take = b.len().min(65536 - n);
                    hasher.update(&b[..take]);
                    n += take;
                }
                let sample_hash: Option<[u8; 32]> = (n > 0).then(|| hasher.finalize().into());
                let rate = n as f64 / t.elapsed().as_secs_f64().max(0.001);
                Some((
                    rate,
                    supports_range,
                    total_size,
                    etag,
                    last_modified,
                    sample_hash,
                    n,
                ))
            })
            .await
            .ok()
            .flatten();
            match probed {
                Some((sample, supports_range, total_size, etag, last_modified, sample_hash, sample_len)) => {
                    let score = if sample > 0. {
                        sustained(&url, cfg.public_only, None)
                            .map_or(sample, |avg| sample * 0.35 + avg * 0.65)
                    } else {
                        0.
                    };
                    (
                        index,
                        score,
                        supports_range,
                        total_size,
                        etag,
                        last_modified,
                        sample_hash,
                        sample_len,
                    )
                }
                None => (index, 0.0, false, None, None, None, None, 0),
            }
        });
    }
    // Give other mirrors a short chance to report after the first usable
    // sample. Dropping the remaining probes releases their sockets and permits.
    let start = tokio::time::Instant::now();
    let mut deadline = start + Duration::from_secs(4);
    let mut usable = false;
    while let Ok(Some((index, score, supports_range, total_size, etag, last_modified, sample_hash, sample_len))) =
        tokio::time::timeout_at(deadline, probes.next()).await
    {
        let entry = &mut results[index];
        entry.score = score;
        entry.measured = true;
        entry.supports_range = supports_range;
        entry.total_size = total_size;
        entry.etag = etag;
        entry.last_modified = last_modified;
        entry.sample_hash = sample_hash;
        entry.sample_len = sample_len;
        if !usable && score > 0.0 {
            usable = true;
            let grace = start
                .elapsed()
                .clamp(Duration::from_millis(100), Duration::from_millis(350));
            deadline = deadline.min(tokio::time::Instant::now() + grace);
        }
    }
    // Preserve unmeasured fallback URLs ahead of known failures.
    results.sort_by(|a, b| {
        let sa = if a.measured { a.score } else { f64::MIN_POSITIVE };
        let sb = if b.measured { b.score } else { f64::MIN_POSITIVE };
        sb.total_cmp(&sa)
    });
    Ok(results)
}

/// Select verified mirrors eligible for parallel striped range downloads.
/// Requires an end-to-end SHA-256 checksum, identical `total_size`, Range support,
/// and identical probed prefix SHA-256 before striping across hosts.
pub(crate) fn select_stripe_peers(
    ranked: &[MirrorCandidate],
    has_sha256: bool,
) -> Vec<MirrorCandidate> {
    if !has_sha256 || ranked.len() < 2 {
        return Vec::new();
    }
    let best = &ranked[0];
    if !best.measured
        || best.score <= 0.0
        || !best.supports_range
        || !best.total_size.is_some_and(|s| s >= 1024 * 1024)
        || best.sample_len == 0
        || best.sample_hash.is_none()
    {
        return Vec::new();
    }
    let min_score = best.score * 0.1;
    let mut peers = vec![best.clone()];
    for m in &ranked[1..] {
        if m.measured
            && m.score >= min_score
            && m.supports_range
            && m.total_size == best.total_size
            && m.sample_len == best.sample_len
            && m.sample_hash == best.sample_hash
        {
            peers.push(m.clone());
        }
    }
    if peers.len() >= 2 {
        peers
    } else {
        Vec::new()
    }
}

#[allow(dead_code)]
pub(crate) async fn rank(cfg: &AppConfig, urls: Vec<String>) -> Result<Vec<String>, String> {
    Ok(rank_detailed(cfg, urls)
        .await?
        .into_iter()
        .map(|m| m.url)
        .collect())
}
pub async fn transfer(
    req: DownloadRequest,
    cfg: AppConfig,
    snapshot: Arc<Mutex<ProgressSnapshot>>,
    ctrl: watch::Receiver<ControlSignal>,
    mirrors: Vec<String>,
    expected: Option<String>,
) -> Result<DownloadOutcome, String> {
    if expected
        .as_ref()
        .is_some_and(|h| h.len() != 64 || !h.bytes().all(|c| c.is_ascii_hexdigit()))
    {
        return Err("SHA-256 必须为 64 位十六进制".into());
    }
    if mirrors.len() > 8 {
        return Err("最多 8 个备用镜像".into());
    }
    if !mirrors.is_empty()
        && (req.cookie.is_some()
            || req.referer.is_some()
            || expected.is_none()
            || downloader::media::is_media(&req))
    {
        return Err("镜像模式仅支持无凭据的普通文件，必须提供 --sha256".into());
    }
    let mut urls = vec![req.url.clone()];
    for u in mirrors {
        if !url::Url::parse(&u).is_ok_and(|x| {
            matches!(x.scheme(), "http" | "https")
                && x.username().is_empty()
                && x.password().is_none()
        }) {
            return Err("无效镜像地址".into());
        }
        if !urls.contains(&u) {
            urls.push(u);
        }
    }
    let ranked = rank_detailed(&cfg, urls).await?;
    let mut last = "下载失败".to_string();

    // Try verified multi-mirror striped download first when >= 2 matching mirrors are healthy.
    let stripe_peers = select_stripe_peers(&ranked, expected.is_some());
    if stripe_peers.len() >= 2 && *ctrl.borrow() == ControlSignal::Run {
        let mut striped_req = req.clone();
        striped_req.url = stripe_peers[0].url.clone();
        striped_req.sha256 = expected.clone();
        striped_req.mirrors.clear();
        let id = uuid::Uuid::new_v4().to_string();
        match downloader::run_http_download_with_mirrors(
            id,
            striped_req,
            cfg.clone(),
            snapshot.clone(),
            ctrl.clone(),
            None,
            stripe_peers,
        )
        .await
        {
            Ok(out @ DownloadOutcome::Completed { .. }) => {
                if let (Some(want), DownloadOutcome::Completed { path, .. }) = (&expected, &out) {
                    let actual = downloader::media::file_hash(path).map_err(|e| e.to_string())?;
                    if !want.eq_ignore_ascii_case(&actual) {
                        last = "SHA-256 不匹配，文件已隔离".into();
                    } else {
                        println!("SHA-256 OK: {actual}");
                        return Ok(out);
                    }
                } else {
                    return Ok(out);
                }
            }
            Ok(other) => return Ok(other),
            Err(e) => {
                last = e;
            }
        }
    }

    for cand in ranked {
        let url = cand.url;
        if *ctrl.borrow() != ControlSignal::Run {
            return Err("下载已取消".into());
        }
        let mut r = req.clone();
        r.url = url;
        r.sha256 = expected.clone();
        let id = uuid::Uuid::new_v4().to_string();
        match downloader::run_download(
            id.clone(),
            r,
            cfg.clone(),
            snapshot.clone(),
            ctrl.clone(),
            None,
        )
        .await
        {
            Ok(out @ DownloadOutcome::Completed { .. }) => {
                if let (Some(want), DownloadOutcome::Completed { path, .. }) = (&expected, &out) {
                    let actual = downloader::media::file_hash(path).map_err(|e| e.to_string())?;
                    if !want.eq_ignore_ascii_case(&actual) {
                        let quarantine = path.with_extension(format!("{id}.invalid"));
                        std::fs::rename(path, &quarantine)
                            .map_err(|e| format!("校验失败且无法隔离文件: {e}"))?;
                        last = "SHA-256 不匹配，文件已隔离".into();
                        continue;
                    }
                    println!("SHA-256 OK: {actual}");
                }
                return Ok(out);
            }
            Ok(other) => return Ok(other),
            Err(e) => {
                last = e;
            }
        }
    }
    Err(last)
}
