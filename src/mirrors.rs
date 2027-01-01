use crate::{
    downloader::{self, ControlSignal, DownloadOutcome, DownloadRequest, ProgressSnapshot},
    AppConfig,
};
use futures_util::{stream::FuturesUnordered, StreamExt};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::watch;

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

pub(crate) async fn rank(cfg: &AppConfig, urls: Vec<String>) -> Result<Vec<String>, String> {
    if urls.len() < 2 {
        return Ok(urls);
    }
    if cfg.public_only && urls.iter().any(|u| !crate::security::public_url(u)) {
        return Err("仅允许访问公网下载地址".into());
    }
    let client = downloader::build_http_client(cfg)?;
    let mut probes = FuturesUnordered::new();
    let mut scores = vec![None; urls.len()];
    for (index, url) in urls.iter().cloned().enumerate() {
        let c = client.clone();
        probes.push(async move {
            downloader::flow::wait(&url, cfg.public_only).await;
            let _slot = downloader::budget::permit().await;
            let t = Instant::now();
            let sample = tokio::time::timeout(Duration::from_secs(4), async {
                let mut r = c
                    .get(&url)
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
                let mut n = 0;
                while n < 65536 {
                    let Some(b) = r.chunk().await.ok()? else {
                        break;
                    };
                    n += b.len();
                }
                Some(n as f64 / t.elapsed().as_secs_f64().max(0.001))
            })
            .await
            .ok()
            .flatten()
            .unwrap_or(0.0);
            let score = if sample > 0. {
                sustained(&url, cfg.public_only, None)
                    .map_or(sample, |avg| sample * 0.35 + avg * 0.65)
            } else {
                0.
            };
            (index, score)
        });
    }
    // Give other mirrors a short chance to report after the first usable
    // sample. Dropping the remaining probes releases their sockets and permits.
    let start = tokio::time::Instant::now();
    let mut deadline = start + Duration::from_secs(4);
    let mut usable = false;
    while let Ok(Some((index, score))) = tokio::time::timeout_at(deadline, probes.next()).await {
        scores[index] = Some(score);
        if !usable && score > 0.0 {
            usable = true;
            let grace = start.elapsed().clamp(Duration::from_millis(100), Duration::from_millis(350));
            deadline = deadline.min(tokio::time::Instant::now() + grace);
        }
    }
    // Preserve unmeasured fallback URLs ahead of known failures.
    let mut results: Vec<_> = urls.into_iter().zip(scores).collect();
    results.sort_by(|a, b| {
        b.1.unwrap_or(f64::MIN_POSITIVE)
            .total_cmp(&a.1.unwrap_or(f64::MIN_POSITIVE))
    });
    Ok(results.into_iter().map(|(u, _)| u).collect())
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
    let mut last = "下载失败".to_string();
    for url in rank(&cfg, urls).await? {
        if *ctrl.borrow() != ControlSignal::Run {
            return Err("下载已取消".into());
        }
        let mut r = req.clone();
        r.url = url;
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
