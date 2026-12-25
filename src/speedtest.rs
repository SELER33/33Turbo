use crate::config::AppConfig;
use crate::downloader::build_http_client;
use crate::security::lock_or_recover;
use futures_util::StreamExt;
use reqwest::header::{HeaderMap, HeaderValue, USER_AGENT};
use serde::Serialize;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;

const TEST_DURATION_MS: u64 = 6_000;
const TEST_THREADS: usize = 8;

const DEFAULT_TARGETS: &[(&str, &str)] = &[
    (
        "Cloudflare CDN",
        "https://speed.cloudflare.com/__down?bytes=15728640",
    ),
    (
        "Google CDN",
        "https://dl.google.com/android/repository/platform-tools-latest-windows.zip",
    ),
];

#[derive(Debug, Clone, Serialize)]
pub struct SpeedTestSnapshot {
    pub running: bool,
    /// "idle" | "probing" | "testing" | "done" | "failed"
    pub phase: String,
    pub node: String,
    pub current_bps: u64,
    pub avg_bps: u64,
    pub peak_bps: u64,
    pub downloaded_bytes: u64,
    pub elapsed_ms: u64,
    pub duration_ms: u64,
    pub active_threads: usize,
    pub error: Option<String>,
}

impl Default for SpeedTestSnapshot {
    fn default() -> Self {
        Self {
            running: false,
            phase: "idle".to_string(),
            node: String::new(),
            current_bps: 0,
            avg_bps: 0,
            peak_bps: 0,
            downloaded_bytes: 0,
            elapsed_ms: 0,
            duration_ms: TEST_DURATION_MS,
            active_threads: 0,
            error: None,
        }
    }
}

#[derive(Clone)]
pub struct SpeedTestManager {
    snapshot: Arc<Mutex<SpeedTestSnapshot>>,
    cancel_tx: Arc<Mutex<Option<watch::Sender<bool>>>>,
}

impl SpeedTestManager {
    pub fn new() -> Self {
        Self {
            snapshot: Arc::new(Mutex::new(SpeedTestSnapshot::default())),
            cancel_tx: Arc::new(Mutex::new(None)),
        }
    }

    pub fn status(&self) -> SpeedTestSnapshot {
        lock_or_recover(&self.snapshot).clone()
    }

    pub fn stop(&self) -> SpeedTestSnapshot {
        if let Some(tx) = lock_or_recover(&self.cancel_tx).take() {
            let _ = tx.send(true);
        }
        let mut snap = lock_or_recover(&self.snapshot);
        if snap.running {
            snap.running = false;
            snap.active_threads = 0;
            snap.phase = if snap.downloaded_bytes > 0 {
                "done".to_string()
            } else {
                "idle".to_string()
            };
        }
        snap.clone()
    }

    pub fn start(&self, cfg: AppConfig, custom_url: Option<String>) -> SpeedTestSnapshot {
        // Cancel any existing run first
        if let Some(tx) = lock_or_recover(&self.cancel_tx).take() {
            let _ = tx.send(true);
        }

        let (tx, rx) = watch::channel(false);
        *lock_or_recover(&self.cancel_tx) = Some(tx);

        let initial = SpeedTestSnapshot {
            running: true,
            phase: "probing".to_string(),
            node: "连接测速节点...".to_string(),
            current_bps: 0,
            avg_bps: 0,
            peak_bps: 0,
            downloaded_bytes: 0,
            elapsed_ms: 0,
            duration_ms: TEST_DURATION_MS,
            active_threads: 0,
            error: None,
        };
        *lock_or_recover(&self.snapshot) = initial.clone();

        let snap_ref = self.snapshot.clone();
        let cancel_holder = self.cancel_tx.clone();
        tokio::spawn(async move {
            run_speedtest_inner(cfg, custom_url, snap_ref, rx).await;
            *lock_or_recover(&cancel_holder) = None;
        });

        initial
    }
}

async fn run_speedtest_inner(
    cfg: AppConfig,
    custom_url: Option<String>,
    snapshot: Arc<Mutex<SpeedTestSnapshot>>,
    cancel_rx: watch::Receiver<bool>,
) {
    let client = match build_http_client(&cfg) {
        Ok(c) => c,
        Err(e) => {
            let mut s = lock_or_recover(&snapshot);
            s.running = false;
            s.phase = "failed".to_string();
            s.error = Some(e);
            return;
        }
    };

    let targets: Vec<(String, String)> = match custom_url.filter(|u| !u.trim().is_empty()) {
        Some(u) => vec![("自定义节点".to_string(), u)],
        None => DEFAULT_TARGETS
            .iter()
            .map(|(n, u)| (n.to_string(), u.to_string()))
            .collect(),
    };

    // Probe first reachable node quickly (<= 4s each)
    let mut chosen: Option<(String, String)> = None;
    let mut last_err = String::from("无法连接到测速节点");
    for (name, url) in &targets {
        if cfg.public_only && !crate::security::public_url(url) {
            continue;
        }
        if *cancel_rx.borrow() {
            return;
        }
        {
            let mut s = lock_or_recover(&snapshot);
            s.node = format!("探测 {}...", name);
        }
        let mut headers = HeaderMap::new();
        if let Ok(v) = HeaderValue::from_str(&cfg.default_user_agent) {
            headers.insert(USER_AGENT, v);
        }
        let Some(_slot) = crate::downloader::budget::spare() else {
            last_err = "下载正在使用所有连接，请稍后测速".into();
            break;
        };
        let probe = tokio::time::timeout(
            Duration::from_secs(4),
            client.get(url).headers(headers).send(),
        )
        .await;
        match probe {
            Ok(Ok(resp)) if resp.status().is_success() => {
                let final_url = resp.url().to_string();
                drop(resp);
                chosen = Some((name.clone(), final_url));
                break;
            }
            Ok(Ok(resp)) => {
                last_err = format!("{} 返回 HTTP {}", name, resp.status());
            }
            Ok(Err(e)) => {
                last_err = format!("{} 连接失败: {}", name, e);
            }
            Err(_) => {
                last_err = format!("{} 响应超时", name);
            }
        }
    }

    let (node_name, target_url) = match chosen {
        Some(v) => v,
        None => {
            let mut s = lock_or_recover(&snapshot);
            s.running = false;
            s.phase = "failed".to_string();
            s.error = Some(last_err);
            return;
        }
    };

    {
        let mut s = lock_or_recover(&snapshot);
        s.phase = "testing".to_string();
        s.node = node_name.clone();
    }

    let bytes_counter = Arc::new(AtomicU64::new(0));
    let active_counter = Arc::new(AtomicUsize::new(0));
    let (done_tx, done_rx) = watch::channel(false);

    // Spawn TEST_THREADS concurrent HTTP/1.1 streams discarding bytes straight in memory (zero disk writes)
    let mut handles = Vec::with_capacity(TEST_THREADS);
    for _ in 0..TEST_THREADS {
        let c = client.clone();
        let u = target_url.clone();
        let ua = cfg.default_user_agent.clone();
        let bytes = bytes_counter.clone();
        let active = active_counter.clone();
        let c_rx = cancel_rx.clone();
        let d_rx = done_rx.clone();
        handles.push(tokio::spawn(async move {
            let Some(_slot) = crate::downloader::budget::spare() else {
                return;
            };
            active.fetch_add(1, Ordering::Relaxed);
            struct Dec(Arc<AtomicUsize>);
            impl Drop for Dec {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, Ordering::Relaxed);
                }
            }
            let _dec = Dec(active);

            while !*c_rx.borrow() && !*d_rx.borrow() {
                let mut headers = HeaderMap::new();
                if let Ok(v) = HeaderValue::from_str(&ua) {
                    headers.insert(USER_AGENT, v);
                }
                let resp = match tokio::time::timeout(
                    Duration::from_secs(4),
                    c.get(&u).headers(headers).send(),
                )
                .await
                {
                    Ok(Ok(r)) if r.status().is_success() => r,
                    _ => break,
                };
                let mut stream = resp.bytes_stream();
                while !*c_rx.borrow() && !*d_rx.borrow() {
                    match tokio::time::timeout(Duration::from_secs(3), stream.next()).await {
                        Ok(Some(Ok(chunk))) => {
                            bytes.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                        }
                        _ => break,
                    }
                }
            }
        }));
    }

    let started = Instant::now();
    let mut last_tick = started;
    let mut last_bytes: u64 = 0;
    let mut peak_bps: u64 = 0;

    loop {
        tokio::time::sleep(Duration::from_millis(200)).await;
        if *cancel_rx.borrow() {
            let _ = done_tx.send(true);
            for h in handles {
                h.abort();
            }
            return;
        }

        let now = Instant::now();
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let total_bytes = bytes_counter.load(Ordering::Relaxed);
        let dt = now.duration_since(last_tick).as_secs_f64().max(0.05);
        let inst_bps = (((total_bytes.saturating_sub(last_bytes)) as f64) / dt).round() as u64;
        last_bytes = total_bytes;
        last_tick = now;

        if inst_bps > peak_bps {
            peak_bps = inst_bps;
        }
        let elapsed_secs = (elapsed_ms as f64 / 1000.0).max(0.1);
        let avg_bps = ((total_bytes as f64) / elapsed_secs).round() as u64;
        let active = active_counter.load(Ordering::Relaxed);

        {
            let mut s = lock_or_recover(&snapshot);
            s.current_bps = inst_bps;
            s.avg_bps = avg_bps;
            s.peak_bps = peak_bps;
            s.downloaded_bytes = total_bytes;
            s.elapsed_ms = elapsed_ms.min(TEST_DURATION_MS);
            s.active_threads = active;
        }

        if elapsed_ms >= TEST_DURATION_MS || (elapsed_ms >= 800 && active == 0) {
            break;
        }
    }

    let _ = done_tx.send(true);
    for h in handles {
        h.abort();
    }

    let final_bytes = bytes_counter.load(Ordering::Relaxed);
    let final_elapsed_ms = started.elapsed().as_millis().max(1) as u64;
    let final_avg = ((final_bytes as f64) / (final_elapsed_ms as f64 / 1000.0)).round() as u64;

    let mut s = lock_or_recover(&snapshot);
    s.running = false;
    s.active_threads = 0;
    s.downloaded_bytes = final_bytes;
    s.elapsed_ms = final_elapsed_ms.min(TEST_DURATION_MS);
    s.avg_bps = final_avg;
    s.peak_bps = peak_bps.max(final_avg);
    s.current_bps = final_avg;
    if final_bytes == 0 {
        s.phase = "failed".to_string();
        s.error = Some("测速期间未收到有效数据，请检查网络或代理设置".to_string());
    } else {
        s.phase = "done".to_string();
        s.error = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::response::Response;
    use axum::routing::get;
    use axum::Router;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn test_speedtest_local_throughput() {
        let payload = Arc::new(vec![0x5Au8; 512 * 1024]);
        let app = Router::new().route(
            "/speed",
            get({
                let p = payload.clone();
                move || {
                    let data = p.clone();
                    async move {
                        Response::builder()
                            .header("content-length", data.len().to_string())
                            .body(Body::from(data.as_ref().clone()))
                            .unwrap()
                    }
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let mut cfg = AppConfig::default();
        cfg.proxy_mode = "none".to_string();
        let mgr = SpeedTestManager::new();
        mgr.start(cfg, Some(format!("http://{}/speed", addr)));

        tokio::time::sleep(Duration::from_millis(700)).await;
        let snap = mgr.stop();
        assert!(snap.downloaded_bytes > 0, "expected bytes > 0");
        assert!(snap.avg_bps > 0, "expected avg_bps > 0");

        srv.abort();
    }
}
