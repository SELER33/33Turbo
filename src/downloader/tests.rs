use super::*;
use super::client::{
    parse_compact_iso8601_utc, parse_extended_iso8601_utc, parse_presigned_url_expiry,
};
use super::storage::{available_disk_space, check_disk_space_against};
use super::types::SegmentView;
use std::collections::HashMap;
use std::fs;
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::watch;
    use axum::body::Body;
    use axum::extract::State;
    use axum::http::{header, HeaderMap, StatusCode};
    use axum::response::{IntoResponse, Redirect, Response};
    use axum::routing::get;
    use axum::Router;
    use std::sync::Arc;
    use tokio::net::TcpListener;

    async fn redirect_handler() -> impl IntoResponse {
        Redirect::temporary("/cdn/payload.bin")
    }

    async fn payload_handler(State(data): State<Arc<Vec<u8>>>, headers: HeaderMap) -> Response {
        let total = data.len();
        let (start, status) = if let Some(range_hdr) = headers.get(header::RANGE) {
            let s = range_hdr.to_str().unwrap_or("");
            let start = s
                .strip_prefix("bytes=")
                .and_then(|r| r.split('-').next())
                .and_then(|n| n.parse::<usize>().ok())
                .unwrap_or(0)
                .min(total);
            (start, StatusCode::PARTIAL_CONTENT)
        } else {
            (0, StatusCode::OK)
        };

        let slice = data[start..].to_vec();
        let len = slice.len();
        // Throttle streaming slightly in chunks so the 50ms scheduler definitely exercises multi-thread 40% splitting.
        let chunk_stream = futures_util::stream::unfold((slice, 0usize), |(buf, pos)| async move {
            if pos >= buf.len() {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(8)).await;
            let end = (pos + 32 * 1024).min(buf.len());
            let chunk = bytes_chunk(&buf[pos..end]);
            Some((Ok::<_, std::io::Error>(chunk), (buf, end)))
        });

        let mut builder = Response::builder()
            .status(status)
            .header(header::CONTENT_LENGTH, len.to_string())
            .header(header::ACCEPT_RANGES, "bytes");
        if status == StatusCode::PARTIAL_CONTENT {
            builder = builder.header(
                header::CONTENT_RANGE,
                format!("bytes {}-{}/{}", start, total - 1, total),
            );
        }
        builder.body(Body::from_stream(chunk_stream)).unwrap()
    }

    fn bytes_chunk(slice: &[u8]) -> axum::body::Bytes {
        axum::body::Bytes::copy_from_slice(slice)
    }

    #[tokio::test]
    async fn test_redirect_and_multithread_work_stealing() {
        // 2 MiB deterministic test payload
        let payload: Vec<u8> = (0..(2 * 1024 * 1024))
            .map(|i| ((i * 31 + 17) % 251) as u8)
            .collect();
        let expected = payload.clone();

        let app = Router::new()
            .route("/releases/download/v1/payload.bin", get(redirect_handler))
            .route("/cdn/payload.bin", get(payload_handler))
            .with_state(Arc::new(payload));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let tmp_dir = std::env::temp_dir().join(format!("turbo_dl_test_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&tmp_dir).unwrap();

        let url = format!("http://{}/releases/download/v1/payload.bin", addr);
        let req = DownloadRequest {
            url: url.clone(),
            original_url: None,
            audio_url: None,
            mcp_owner: None,
            manifest_kind: None,
            variant_id: None,
            sha256: None,
            mirrors: Vec::new(),
            filename: Some("test_out.bin".to_string()),
            save_dir: tmp_dir.clone(),
            max_threads: 8,
            user_agent: None,
            referer: None,
            cookie: None,
            extra_headers: HashMap::new(),
            speed_limit_bps: 0,
            browser_handover: false,
            handover_max_bytes: DEFAULT_HANDOVER_MAX_BYTES,
        };
        let mut cfg = AppConfig::default();
        cfg.proxy_mode = "none".to_string();

        let snapshot = Arc::new(Mutex::new(ProgressSnapshot::new("test-1".to_string(), &req)));
        let (_tx, rx) = watch::channel(ControlSignal::Run);

        let outcome = run_download("test-1".to_string(), req, cfg, snapshot.clone(), rx, None)
            .await
            .expect("download should succeed");
        let out_path = match outcome {
            DownloadOutcome::Completed { path, .. } => path,
            DownloadOutcome::Paused(_) => panic!("unexpected pause"),
        };

        let downloaded = fs::read(&out_path).unwrap();
        assert_eq!(downloaded.len(), expected.len());
        assert_eq!(downloaded, expected, "downloaded bytes must match 100%");

        let snap = snapshot.lock().unwrap().clone();
        assert_eq!(snap.status, TaskStatus::Finished);
        assert!(
            snap.effective_url.ends_with("/cdn/payload.bin"),
            "effective_url should cache 302 target, got {}",
            snap.effective_url
        );
        assert!(
            snap.segments.len() > 1,
            "should split into multiple segments via 40% work-stealing, got {}",
            snap.segments.len()
        );

        server_handle.abort();
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn test_expiring_signed_url_403_reclaim_and_complete() {
        // Reproduces Cloudflare R2 / itch.io X-Amz-Expires=60:
        // Initial requests succeed; after 220ms EVERY new request returns 403 Forbidden,
        // while already-open connections keep streaming to EOF.
        let payload: Vec<u8> = (0..(1536 * 1024))
            .map(|i| ((i * 19 + 5) % 251) as u8)
            .collect();
        let expected = payload.clone();
        let started = Instant::now();

        let state = Arc::new((payload, started));
        let handler = |State(st): State<Arc<(Vec<u8>, Instant)>>, headers: HeaderMap| async move {
            let (ref data, t0) = *st;
            if t0.elapsed() > Duration::from_millis(220) {
                return (StatusCode::FORBIDDEN, "Signature Expired").into_response();
            }
            let total = data.len();
            let (start, status) = if let Some(range_hdr) = headers.get(header::RANGE) {
                let s = range_hdr.to_str().unwrap_or("");
                let start = s
                    .strip_prefix("bytes=")
                    .and_then(|r| r.split('-').next())
                    .and_then(|n| n.parse::<usize>().ok())
                    .unwrap_or(0)
                    .min(total);
                (start, StatusCode::PARTIAL_CONTENT)
            } else {
                (0, StatusCode::OK)
            };
            let slice = data[start..].to_vec();
            let len = slice.len();
            let chunk_stream = futures_util::stream::unfold((slice, 0usize), |(buf, pos)| async move {
                if pos >= buf.len() {
                    return None;
                }
                tokio::time::sleep(Duration::from_millis(12)).await;
                let end = (pos + 24 * 1024).min(buf.len());
                let chunk = bytes_chunk(&buf[pos..end]);
                Some((Ok::<_, std::io::Error>(chunk), (buf, end)))
            });
            let mut builder = Response::builder()
                .status(status)
                .header(header::CONTENT_LENGTH, len.to_string())
                .header(header::ACCEPT_RANGES, "bytes");
            if status == StatusCode::PARTIAL_CONTENT {
                builder = builder.header(
                    header::CONTENT_RANGE,
                    format!("bytes {}-{}/{}", start, total - 1, total),
                );
            }
            builder.body(Body::from_stream(chunk_stream)).unwrap()
        };

        let app = Router::new()
            .route("/signed/big.zip", get(handler))
            .with_state(state);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let tmp_dir = std::env::temp_dir().join(format!("turbo_dl_403_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&tmp_dir).unwrap();

        let req = DownloadRequest {
            url: format!("http://{}/signed/big.zip", addr),
            original_url: None,
            audio_url: None,
            mcp_owner: None,
            manifest_kind: None,
            variant_id: None,
            sha256: None,
            mirrors: Vec::new(),
            filename: Some("big.zip".to_string()),
            save_dir: tmp_dir.clone(),
            max_threads: 8,
            user_agent: None,
            referer: None,
            cookie: None,
            extra_headers: HashMap::new(),
            speed_limit_bps: 0,
            browser_handover: false,
            handover_max_bytes: DEFAULT_HANDOVER_MAX_BYTES,
        };
        let mut cfg = AppConfig::default();
        cfg.proxy_mode = "none".to_string();
        let snapshot = Arc::new(Mutex::new(ProgressSnapshot::new("test-403".to_string(), &req)));
        let (_tx, rx) = watch::channel(ControlSignal::Run);

        let outcome = run_download("test-403".to_string(), req, cfg, snapshot.clone(), rx, None)
            .await
            .expect("download must survive 403 on late splits via reclaim and finish 100%");
        let out_path = match outcome {
            DownloadOutcome::Completed { path, .. } => path,
            DownloadOutcome::Paused(_) => panic!("unexpected pause"),
        };
        let downloaded = fs::read(&out_path).unwrap();
        assert_eq!(downloaded, expected);
        assert_eq!(snapshot.lock().unwrap().status, TaskStatus::Finished);

        server_handle.abort();
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_parse_presigned_url_expiry() {
        let now_unix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        let future_ts = now_unix + 120;
        let url_oss = format!("https://cdn.example.com/a.zip?Expires={}&Signature=abc", future_ts);
        let exp = parse_presigned_url_expiry(&url_oss).expect("should parse unix Expires");
        let rem = exp.saturating_duration_since(Instant::now()).as_secs();
        assert!((110..=125).contains(&rem), "unexpected remaining secs: {}", rem);

        // Verify compact ISO8601 date math (1970-01-02T00:00:00Z = 86400)
        assert_eq!(parse_compact_iso8601_utc("19700102T000000Z"), Some(86400));
        assert_eq!(parse_extended_iso8601_utc("1970-01-02T00:00:00Z"), Some(86400));
    }

    #[tokio::test]
    async fn test_pause_and_resume_preserves_bytes() {
        let payload: Vec<u8> = (0..(1024 * 1024))
            .map(|i| ((i * 13 + 3) % 251) as u8)
            .collect();
        let expected = payload.clone();

        let app = Router::new()
            .route("/cdn/payload.bin", get(payload_handler))
            .with_state(Arc::new(payload));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let tmp_dir = std::env::temp_dir().join(format!("turbo_dl_pause_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&tmp_dir).unwrap();

        let req = DownloadRequest {
            url: format!("http://{}/cdn/payload.bin", addr),
            original_url: None,
            audio_url: None,
            mcp_owner: None,
            manifest_kind: None,
            variant_id: None,
            sha256: None,
            mirrors: Vec::new(),
            filename: Some("pausable.bin".to_string()),
            save_dir: tmp_dir.clone(),
            max_threads: 4,
            user_agent: None,
            referer: None,
            cookie: None,
            extra_headers: HashMap::new(),
            speed_limit_bps: 0,
            browser_handover: false,
            handover_max_bytes: DEFAULT_HANDOVER_MAX_BYTES,
        };
        let mut cfg = AppConfig::default();
        cfg.proxy_mode = "none".to_string();
        let snapshot = Arc::new(Mutex::new(ProgressSnapshot::new("test-pause".to_string(), &req)));

        // Phase 1: Download briefly then Pause
        let (tx1, rx1) = watch::channel(ControlSignal::Run);
        let tx_pause = tx1.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(180)).await;
            let _ = tx_pause.send(ControlSignal::Pause);
        });
        let outcome1 = run_download("test-pause".to_string(), req.clone(), cfg.clone(), snapshot.clone(), rx1, None)
            .await
            .expect("pause should return checkpoint cleanly");
        let mut cp = match outcome1 {
            DownloadOutcome::Paused(c) => c,
            DownloadOutcome::Completed { .. } => panic!("expected pause before completion"),
        };
        assert!(cp.downloaded > 0, "should have downloaded some bytes before pausing");
        assert!(cp.temp_path.is_file(), "temp file must remain on disk while paused");
        assert_eq!(snapshot.lock().unwrap().status, TaskStatus::Paused);

        // Simulate reboot crash-recovery rollback (64 KiB) + JSON serde round-trip
        let json = serde_json::to_string(&cp).unwrap();
        cp = serde_json::from_str(&json).unwrap();
        apply_crash_rollback(&mut cp);

        // Phase 2: Resume from checkpoint and verify 100% byte-exact completion
        let (_tx2, rx2) = watch::channel(ControlSignal::Run);
        let outcome2 = run_download("test-pause".to_string(), req, cfg, snapshot.clone(), rx2, Some(cp))
            .await
            .expect("resume should finish cleanly");
        let out_path = match outcome2 {
            DownloadOutcome::Completed { path, .. } => path,
            DownloadOutcome::Paused(_) => panic!("expected completion on resume"),
        };
        assert_eq!(fs::read(&out_path).unwrap(), expected);
        assert_eq!(snapshot.lock().unwrap().status, TaskStatus::Finished);
        delete_checkpoint_disk("test-pause");

        server_handle.abort();
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_handover_1gb_cutoff() {
        let one_gib = DEFAULT_HANDOVER_MAX_BYTES;
        assert!(should_use_browser_handover(true, one_gib, Some(one_gib)));
        assert!(!should_use_browser_handover(true, one_gib, Some(one_gib + 1)));
        assert!(should_use_browser_handover(true, 0, Some(5 * one_gib)));
        assert!(!should_use_browser_handover(false, one_gib, Some(1024)));
    }

    #[test]
    fn test_disk_space_precheck() {
        let gib = 1024 * 1024 * 1024u64;
        // Direct write: 5 GiB free is enough for 4 GiB file + 16 MiB buffer
        assert!(check_disk_space_against(5 * gib, 4 * gib, 0, false).is_ok());
        // Direct write: 3 GiB free is NOT enough for 4 GiB file
        let err = check_disk_space_against(3 * gib, 4 * gib, 0, false).unwrap_err();
        assert!(err.contains("磁盘剩余空间不足"));
        // Handover requires 2x file size + buffer: 1.5 GiB free fails for 1 GiB file, succeeds for 500 MiB
        assert!(check_disk_space_against(1500 * 1024 * 1024, gib, 0, true).is_err());
        assert!(check_disk_space_against(1500 * 1024 * 1024, 500 * 1024 * 1024, 0, true).is_ok());
        // Live Windows disk check returns Some(>0) on temp_dir
        #[cfg(windows)]
        {
            let avail = available_disk_space(&std::env::temp_dir());
            assert!(avail.unwrap_or(0) > 0);
        }
    }

    #[tokio::test]
    async fn test_http2_fallback_on_426_upgrade_required() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let payload = Arc::new(vec![0x5Au8; 64 * 1024]);
        let payload_clone = payload.clone();

        // First request (HTTP/1.1 probe) returns 426 Upgrade Required; second request (fallback client) succeeds.
        let app = Router::new().route(
            "/h2only.bin",
            get(move || {
                let h = hits_clone.clone();
                let data = payload_clone.clone();
                async move {
                    let n = h.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        (StatusCode::UPGRADE_REQUIRED, "HTTP/2 required").into_response()
                    } else {
                        (
                            StatusCode::OK,
                            [(axum::http::header::CONTENT_LENGTH, data.len().to_string())],
                            data.as_ref().clone(),
                        )
                            .into_response()
                    }
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let tmp_dir = std::env::temp_dir().join(format!("turbo_dl_h2_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&tmp_dir).unwrap();
        let req = DownloadRequest {
            url: format!("http://{}/h2only.bin", addr),
            original_url: None,
            audio_url: None,
            mcp_owner: None,
            manifest_kind: None,
            variant_id: None,
            sha256: None,
            mirrors: Vec::new(),
            filename: Some("h2only.bin".to_string()),
            save_dir: tmp_dir.clone(),
            max_threads: 2,
            user_agent: None,
            referer: None,
            cookie: None,
            extra_headers: HashMap::new(),
            speed_limit_bps: 0,
            browser_handover: false,
            handover_max_bytes: 0,
        };
        let mut cfg = AppConfig::default();
        cfg.proxy_mode = "none".to_string();
        let snapshot = Arc::new(Mutex::new(ProgressSnapshot::new("test-h2".to_string(), &req)));
        let (_tx, rx) = watch::channel(ControlSignal::Run);
        let outcome = run_download("test-h2".to_string(), req, cfg, snapshot.clone(), rx, None)
            .await
            .expect("HTTP/2 fallback should recover from 426 Upgrade Required");
        let out_path = match outcome {
            DownloadOutcome::Completed { path, .. } => path,
            DownloadOutcome::Paused(_) => panic!("unexpected pause"),
        };
        assert!(hits.load(Ordering::SeqCst) >= 2);
        assert_eq!(fs::read(&out_path).unwrap(), *payload);
        assert!(snapshot.lock().unwrap().protocol.is_some());

        srv.abort();
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn test_extra_headers_forwarding_and_sanitization() {
        use super::client::strip_sensitive_headers;
        let seen_origin = Arc::new(Mutex::new(String::new()));
        let seen_sec_fetch = Arc::new(Mutex::new(String::new()));
        let seen_origin_c = seen_origin.clone();
        let seen_sec_fetch_c = seen_sec_fetch.clone();
        let payload = Arc::new(vec![0x77u8; 32 * 1024]);
        let payload_c = payload.clone();

        let app = Router::new().route(
            "/protected.bin",
            get(move |headers: HeaderMap| {
                let so = seen_origin_c.clone();
                let sf = seen_sec_fetch_c.clone();
                let data = payload_c.clone();
                async move {
                    if let Some(v) = headers.get("origin").and_then(|x| x.to_str().ok()) {
                        *so.lock().unwrap() = v.to_string();
                    }
                    if let Some(v) = headers.get("sec-fetch-site").and_then(|x| x.to_str().ok()) {
                        *sf.lock().unwrap() = v.to_string();
                    }
                    // Reject if origin header wasn't forwarded!
                    if headers.get("origin").and_then(|x| x.to_str().ok()) != Some("https://cdn-site.example") {
                        return (StatusCode::FORBIDDEN, "hotlink denied").into_response();
                    }
                    (
                        StatusCode::OK,
                        [(header::CONTENT_LENGTH, data.len().to_string())],
                        data.as_ref().clone(),
                    )
                        .into_response()
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let mut extra = HashMap::new();
        extra.insert("origin".to_string(), "https://cdn-site.example".to_string());
        extra.insert("sec-fetch-site".to_string(), "same-origin".to_string());
        extra.insert("authorization".to_string(), "Bearer secret-token".to_string());
        // Forbidden headers must be ignored
        extra.insert("host".to_string(), "evil.example".to_string());

        // Checkpoint sanitization must strip `authorization` and `host`, keeping `origin` & `sec-fetch-site`
        let persisted = strip_sensitive_headers(&extra);
        assert!(!persisted.contains_key("authorization"));
        assert!(!persisted.contains_key("host"));
        assert_eq!(persisted.get("origin").map(|s| s.as_str()), Some("https://cdn-site.example"));

        let tmp_dir = std::env::temp_dir().join(format!("turbo_dl_hdr_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&tmp_dir).unwrap();
        let req = DownloadRequest {
            url: format!("http://{}/protected.bin", addr),
            original_url: None,
            audio_url: None,
            mcp_owner: None,
            manifest_kind: None,
            variant_id: None,
            sha256: None,
            mirrors: Vec::new(),
            filename: Some("protected.bin".to_string()),
            save_dir: tmp_dir.clone(),
            max_threads: 2,
            user_agent: None,
            referer: None,
            cookie: None,
            extra_headers: extra,
            speed_limit_bps: 0,
            browser_handover: false,
            handover_max_bytes: 0,
        };
        let mut cfg = AppConfig::default();
        cfg.proxy_mode = "none".to_string();
        let snapshot = Arc::new(Mutex::new(ProgressSnapshot::new("test-hdr".to_string(), &req)));
        let (_tx, rx) = watch::channel(ControlSignal::Run);
        let outcome = run_download("test-hdr".to_string(), req, cfg, snapshot, rx, None)
            .await
            .expect("download with forwarded Origin/Sec-Fetch headers should succeed");
        let out_path = match outcome {
            DownloadOutcome::Completed { path, .. } => path,
            DownloadOutcome::Paused(_) => panic!("unexpected pause"),
        };
        assert_eq!(fs::read(&out_path).unwrap(), *payload);
        assert_eq!(seen_origin.lock().unwrap().as_str(), "https://cdn-site.example");
        assert_eq!(seen_sec_fetch.lock().unwrap().as_str(), "same-origin");

        srv.abort();
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn test_probe_replacement_url_identity_and_sampling() {
        let size = 64 * 1024usize;
        let orig: Vec<u8> = (0..size).map(|i| ((i * 29 + 7) % 251) as u8).collect();
        let mut diff_all = orig.clone();
        for b in &mut diff_all {
            *b ^= 0x55;
        }
        // Same head (0..16 KiB) and middle, but different tail (last 4 KiB)
        let mut same_head_diff_tail = orig.clone();
        for b in &mut same_head_diff_tail[size - 1024..] {
            *b ^= 0xAA;
        }
        // Same head (0..4 KiB) and tail (last 4 KiB), different middle (around 32 KiB)
        let mut diff_mid = orig.clone();
        diff_mid[32 * 1024] ^= 0xFF;

        let make_route = |data: Vec<u8>, etag: Option<&'static str>, lm: Option<&'static str>| {
            let d = Arc::new(data);
            get(move |headers: HeaderMap| {
                let bytes = d.clone();
                async move {
                    let total = bytes.len();
                    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok()).unwrap_or("");
                    let (a, b) = range.strip_prefix("bytes=").unwrap().split_once('-').unwrap();
                    let s: usize = a.parse().unwrap();
                    let e: usize = b.parse::<usize>().unwrap().min(total - 1);
                    let mut resp = Response::builder()
                        .status(StatusCode::PARTIAL_CONTENT)
                        .header(header::CONTENT_RANGE, format!("bytes {s}-{e}/{total}"))
                        .header(header::CONTENT_LENGTH, (e - s + 1).to_string());
                    if let Some(et) = etag {
                        resp = resp.header(header::ETAG, et);
                    }
                    if let Some(l) = lm {
                        resp = resp.header(header::LAST_MODIFIED, l);
                    }
                    resp.body(Body::from(bytes[s..=e].to_vec())).unwrap()
                }
            })
        };

        let lm = "Wed, 21 Oct 2015 07:28:00 GMT";
        let app = Router::new()
            .route("/no_val_diff", make_route(diff_all.clone(), None, None))
            .route("/no_val_same_prefix", make_route(same_head_diff_tail.clone(), None, None))
            .route("/no_val_same", make_route(orig.clone(), None, None))
            .route("/weak_etag", make_route(orig.clone(), Some("W/\"1\""), None))
            .route("/strong_same_bad_mid", make_route(diff_mid.clone(), Some("\"v1\""), Some(lm)))
            .route("/strong_mismatch", make_route(orig.clone(), Some("\"v2\""), Some(lm)))
            .route("/strong_ok", make_route(orig.clone(), Some("\"v1\""), Some(lm)))
            .route("/lm_ok", make_route(orig.clone(), None, Some(lm)));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let tmp_dir = std::env::temp_dir().join(format!("turbo_dl_repl_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&tmp_dir).unwrap();
        let temp_file = tmp_dir.join("part.turbodl");
        fs::write(&temp_file, &orig).unwrap();

        let cfg = AppConfig {
            proxy_mode: "none".to_string(),
            ..Default::default()
        };
        let segs_full = vec![SegmentView {
            id: 0,
            start: 0,
            end: size as u64 - 1,
            done: size as u64,
            state: SegmentState::Error,
        }];
        let segs_head = vec![SegmentView {
            id: 0,
            start: 0,
            end: size as u64 - 1,
            done: 16 * 1024,
            state: SegmentState::Error,
        }];
        let no_hdrs = HashMap::new();

        // 1. No validator + same-length different content -> rejected
        let c1 = ReplacementCheck {
            expected_size: Some(size as u64),
            expected_etag: None,
            expected_last_modified: None,
            has_sha256: false,
            downloaded: 16 * 1024,
            temp_path: &temp_file,
            segments: &segs_head,
        };
        assert!(probe_replacement_url(&cfg, &format!("http://{addr}/no_val_diff"), None, None, None, &no_hdrs, &c1).await.is_err());

        // 2. No validator + same prefix + no sha256 -> rejected (missing reliable validator)
        let err2 = probe_replacement_url(&cfg, &format!("http://{addr}/no_val_same_prefix"), None, None, None, &no_hdrs, &c1)
            .await
            .unwrap_err();
        assert!(err2.contains("版本标识"), "unexpected err2: {err2}");

        // 3. Weak ETag only + no sha256 -> rejected
        let c3 = ReplacementCheck {
            expected_etag: Some("W/\"1\""),
            ..c1
        };
        let err3 = probe_replacement_url(&cfg, &format!("http://{addr}/weak_etag"), None, None, None, &no_hdrs, &c3)
            .await
            .unwrap_err();
        assert!(err3.contains("版本标识"), "unexpected err3: {err3}");

        // 4. Matching strong ETag but corrupted middle byte -> caught by multi-point sample check!
        let c4 = ReplacementCheck {
            expected_size: Some(size as u64),
            expected_etag: Some("\"v1\""),
            expected_last_modified: Some(lm),
            has_sha256: false,
            downloaded: size as u64,
            temp_path: &temp_file,
            segments: &segs_full,
        };
        let err4 = probe_replacement_url(&cfg, &format!("http://{addr}/strong_same_bad_mid"), None, None, None, &no_hdrs, &c4)
            .await
            .unwrap_err();
        assert!(err4.contains("不一致"), "unexpected err4: {err4}");

        // 5. Mismatched strong ETag -> rejected
        let err5 = probe_replacement_url(&cfg, &format!("http://{addr}/strong_mismatch"), None, None, None, &no_hdrs, &c4)
            .await
            .unwrap_err();
        assert!(err5.contains("ETag"), "unexpected err5: {err5}");

        // 6. Matching strong ETag + matching content -> accepted
        let ok = probe_replacement_url(&cfg, &format!("http://{addr}/strong_ok"), None, None, None, &no_hdrs, &c4)
            .await
            .expect("matching strong ETag and sampled bytes should pass");
        assert_eq!(ok.etag.as_deref(), Some("\"v1\""));

        // 7. Consistent Last-Modified (no ETag) + matching content -> accepted
        let c7 = ReplacementCheck {
            expected_etag: None,
            expected_last_modified: Some(lm),
            ..c4
        };
        assert!(probe_replacement_url(&cfg, &format!("http://{addr}/lm_ok"), None, None, None, &no_hdrs, &c7).await.is_ok());

        // 8. No validator + has_sha256 = true: matching samples pass, mismatching content fails immediately
        let c8 = ReplacementCheck {
            has_sha256: true,
            ..c1
        };
        assert!(probe_replacement_url(&cfg, &format!("http://{addr}/no_val_same"), None, None, None, &no_hdrs, &c8).await.is_ok());
        assert!(probe_replacement_url(&cfg, &format!("http://{addr}/no_val_diff"), None, None, None, &no_hdrs, &c8).await.is_err());

        srv.abort();
        let _ = fs::remove_dir_all(&tmp_dir);
    }

mod interrupted;
