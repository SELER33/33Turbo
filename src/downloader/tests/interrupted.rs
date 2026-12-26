use super::*;

#[tokio::test]
async fn interrupted_transfer_resumes_with_range_and_exact_bytes() {
    // One worker ensures a Range request can only come from retry, not work stealing.
    let payload = Arc::new(
        (0..16 * 1024 * 1024usize)
            .map(|i| ((i * 31 + i / 997) % 251) as u8)
            .collect::<Vec<_>>(),
    );
    let offsets = Arc::new(Mutex::new(Vec::new()));
    let state = (payload.clone(), offsets.clone());
    let app = Router::new()
        .route(
            "/data",
            get(
                |State((data, seen)): State<(Arc<Vec<u8>>, Arc<Mutex<Vec<usize>>>)>,
                 headers: HeaderMap| async move {
                    let offset = headers
                        .get(header::RANGE)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.strip_prefix("bytes="))
                        .and_then(|s| s.split('-').next())
                        .and_then(|s| s.parse::<usize>().ok())
                        .unwrap_or(0);
                    let first = {
                        let mut requests = seen.lock().unwrap();
                        requests.push(offset);
                        requests.len() == 1
                    };
                    let mut response = Response::builder()
                        .header(header::ACCEPT_RANGES, "bytes")
                        .header(header::CONTENT_LENGTH, data.len() - offset);
                    if first {
                        // Send a real prefix, then close the connection before Content-Length.
                        let prefix = bytes_chunk(&data[..262144]);
                        let chunks =
                            futures_util::stream::unfold(Some(prefix), |step| async move {
                                if let Some(prefix) = step {
                                    Some((Ok(prefix), None))
                                } else {
                                    tokio::time::sleep(Duration::from_millis(100)).await;
                                    Some((
                                        Err(std::io::Error::from(
                                            std::io::ErrorKind::ConnectionReset,
                                        )),
                                        None,
                                    ))
                                }
                            });
                        return response.body(Body::from_stream(chunks)).unwrap();
                    }
                    if offset > 0 {
                        response = response.status(StatusCode::PARTIAL_CONTENT).header(
                            header::CONTENT_RANGE,
                            format!("bytes {}-{}/{}", offset, data.len() - 1, data.len()),
                        );
                    }
                    response
                        .body(Body::from(bytes_chunk(&data[offset..])))
                        .unwrap()
                },
            ),
        )
        .with_state(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let id = uuid::Uuid::new_v4().to_string();
    let dir = std::env::temp_dir().join(format!("33turbo-retry-{id}"));
    fs::create_dir(&dir).unwrap();
    let req = DownloadRequest {
        url: format!("http://{addr}/data"),
        original_url: None,
        audio_url: None,
        mcp_owner: None,
        manifest_kind: None,
        variant_id: None,
        sha256: None,
        mirrors: Vec::new(),
        filename: Some("data.bin".into()),
        save_dir: dir.clone(),
        max_threads: 1,
        user_agent: None,
        referer: None,
        cookie: None,
        extra_headers: HashMap::new(),
        speed_limit_bps: 0,
        browser_handover: false,
        handover_max_bytes: DEFAULT_HANDOVER_MAX_BYTES,
    };
    let cfg = AppConfig {
        proxy_mode: "none".into(),
        ..Default::default()
    };
    let snap = Arc::new(Mutex::new(ProgressSnapshot::new(id.clone(), &req)));
    let (_tx, rx) = watch::channel(ControlSignal::Run);
    let result = tokio::time::timeout(
        Duration::from_secs(30),
        run_download(id.clone(), req, cfg, snap, rx, None),
    )
    .await;
    // Simulate an updater restart with a partially written file and expired redirect.
    let update_id = format!("update-{id}");
    let partial = dir.join("33Turbo.exe.turbodl");
    let prefix = 262144;
    fs::write(&partial, &payload[..prefix]).unwrap();
    let url = format!("http://{addr}/data");
    let checkpoint: ResumeCheckpoint = serde_json::from_value(serde_json::json!({
        "task_id":update_id, "url":url, "effective_url":"http://127.0.0.1:1/expired",
        "save_dir":dir, "total_size":payload.len(), "supports_range":true,
        "downloaded":prefix,"max_threads":1,"filename":"33Turbo.exe",
        "temp_path":partial,"final_path":dir.join("33Turbo.exe"),
        "segments":[{"id":0,"start":0,"end":payload.len(),"done":prefix,"state":"downloading"}]
    }))
    .unwrap();
    save_checkpoint_disk(&checkpoint);
    let previous = offsets.lock().unwrap().len();
    let config = AppConfig {
        default_threads: 1,
        proxy_mode: "none".into(),
        ..Default::default()
    };
    let resumed = tokio::time::timeout(
        Duration::from_secs(15),
        crate::update::transfer(update_id.clone(), url, dir.clone(), "33Turbo.exe", config),
    )
    .await;
    delete_checkpoint_disk(&update_id);
    assert!(matches!(resumed, Ok(Ok(()))), "{resumed:?}");
    assert_eq!(offsets.lock().unwrap()[previous], prefix - 65536);
    assert_eq!(
        fs::read(dir.join("33Turbo.exe")).unwrap().as_slice(),
        payload.as_slice()
    );
    server.abort();
    let bytes = fs::read(dir.join("data.bin"));
    fs::remove_dir_all(dir).unwrap();
    delete_checkpoint_disk(&id);
    assert!(matches!(result, Ok(Ok(DownloadOutcome::Completed { .. }))));
    assert!(offsets
        .lock()
        .unwrap()
        .iter()
        .any(|&x| x > 0 && x <= 262144));
    assert!(
        bytes.unwrap().as_slice() == payload.as_slice(),
        "retry changed file content"
    );
}
