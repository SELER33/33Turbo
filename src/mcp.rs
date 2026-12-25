use crate::config::AppConfig;
use crate::downloader::is_dash_url;
use crate::native_host::{
    is_port_listening, spawn_detached_engine, wait_for_port, wait_for_session_token,
};
use crate::security;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use reqwest::{Client, Method, StatusCode};
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::time::{Duration, Instant};

const SUPPORTED_PROTOCOLS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
const DEFAULT_PROTOCOL: &str = "2024-11-05";

/// Run the Model Context Protocol (MCP) JSON-RPC 2.0 server over stdio.
/// Compatible with Antigravity, DeepSeek Harness (`dsh`), OpenAI Codex CLI, Claude Code, and Cursor.
/// Automatically wakes and connects to the shared local `127.0.0.1:<port>` 33Turbo daemon so all
/// AI-initiated downloads appear live in the browser extension popup as well.
pub fn run_mcp_stdio(port_override: Option<u16>) {
    let cfg = AppConfig::load();
    let port = port_override.unwrap_or(cfg.port);

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(
                io::stderr(),
                "[33Turbo MCP] Tokio runtime init failed: {}",
                crate::downloader::media::redact(&e.to_string())
            );
            std::process::exit(1);
        }
    };

    let client = match Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            let _ = writeln!(
                io::stderr(),
                "[33Turbo MCP] HTTP client init failed: {}",
                crate::downloader::media::redact(&e.to_string())
            );
            std::process::exit(1);
        }
    };

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = io::BufReader::new(stdin.lock());
    let mut writer = stdout.lock();
    let mut line = String::new();

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break, // EOF
            Ok(_) => {}
            Err(_) => break,
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err_resp = json_rpc_error(Value::Null, -32700, &format!("Parse error: {}", e));
                if write_json_line(&mut writer, &err_resp).is_err() {
                    break;
                }
                continue;
            }
        };

        let progress = req
            .pointer("/params/_meta/progressToken")
            .filter(|v| v.is_string() || v.is_number())
            .cloned();
        let maybe_resp = rt.block_on(handle_jsonrpc_message(&client, port, req));
        if let Some(resp) = maybe_resp {
            if let Some(token) = progress {
                if let Some(text) = resp
                    .pointer("/result/content/0/text")
                    .and_then(Value::as_str)
                {
                    if serde_json::from_str::<Value>(text).is_ok_and(|v| v["status"] == "finished")
                    {
                        let _ = write_json_line(
                            &mut writer,
                            &json!({"jsonrpc":"2.0","method":"notifications/progress","params":{"progressToken":token,"progress":1,"total":1,"message":"33Turbo 下载完成"}}),
                        );
                    }
                }
            }
            if write_json_line(&mut writer, &resp).is_err() {
                break;
            }
        }
    }
}

fn write_json_line<W: Write>(writer: &mut W, value: &Value) -> io::Result<()> {
    let encoded =
        serde_json::to_string(value).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    writer.write_all(encoded.as_bytes())?;
    writer.write_all(b"\n")?;
    writer.flush()
}

fn json_rpc_result(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn json_rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

fn tool_ok(payload: Value) -> Value {
    let text = serde_json::to_string(&payload).unwrap_or_else(|_| payload.to_string());
    json!({
        "content": [{
            "type": "text",
            "text": text
        }],
        "isError": false
    })
}

fn tool_err(message: &str) -> Value {
    json!({
        "content": [{
            "type": "text",
            "text": crate::downloader::media::redact(message)
        }],
        "isError": true
    })
}

pub(crate) fn mcp_tools_schema() -> Value {
    json!([
        {
            "name": "download_file",
            "description": "Fast multi-connection download (files, GitHub Releases, .m3u8/.mpd).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string" },
                    "filename": { "type": "string" },
                    "save_dir": { "type": "string", "description": "Subdir inside download_dir" },
                    "threads": { "type": "integer", "minimum": 1, "maximum": 64 },
                    "referer": { "type": "string" },
                    "wait": { "type": "boolean", "description": "Wait until done (default true)" },
                    "timeout_secs": { "type": "integer", "minimum": 5, "maximum": 3600 }
                },
                "required": ["url"]
            }
        },
        {
            "name": "download_batch",
            "description": "Enqueue up to 200 URLs.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "urls": { "type": "array", "items": { "type": "string" }, "minItems": 1, "maxItems": 200 },
                    "save_dir": { "type": "string" },
                    "threads": { "type": "integer", "minimum": 1, "maximum": 64 }
                },
                "required": ["urls"]
            }
        },
        {
            "name": "list_tasks",
            "description": "List only tasks created by this MCP connection. Use the browser extension for earlier tasks.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "status": { "type": "string", "enum": ["all", "running", "queued", "paused", "finished", "failed", "cancelled"] },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100 }
                }
            }
        },
        {
            "name": "control_task",
            "description": "Control task_id or task_ids.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task_id": { "type": "string" },
                    "task_ids": { "type":"array", "items":{"type":"string"}, "maxItems":200 },
                    "action": { "type": "string", "enum": ["pause", "resume", "cancel", "retry", "start_now", "delete"] }
                },
                "required": ["action"], "oneOf":[{"required":["task_id"]},{"required":["task_ids"]}]
            }
        },
        {
            "name": "inspect_media",
            "description": "Inspect .m3u8/.mpd variants and DRM.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string" },
                    "referer": { "type": "string" }
                },
                "required": ["url"]
            }
        },
        {
            "name": "speedtest",
            "description": "6s multi-connection bandwidth test.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "wait": { "type": "boolean" }
                }
            }
        }
    ])
}

pub(crate) async fn handle_jsonrpc_message(
    client: &Client,
    port: u16,
    req: Value,
) -> Option<Value> {
    let id = req.get("id").cloned();
    let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or(Value::Null);

    // JSON-RPC 2.0 notifications have no "id" and MUST NOT receive a response
    let is_notification =
        id.is_none() || matches!(id, Some(Value::Null)) && method.starts_with("notifications/");
    if method.starts_with("notifications/") || is_notification {
        return None;
    }
    let req_id = id.unwrap_or(Value::Null);

    match method {
        "initialize" => {
            let client_ver = params
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or(DEFAULT_PROTOCOL);
            let negotiated = if SUPPORTED_PROTOCOLS.contains(&client_ver) {
                client_ver
            } else {
                DEFAULT_PROTOCOL
            };
            Some(json_rpc_result(
                req_id,
                json!({
                    "protocolVersion": negotiated,
                    "capabilities": {
                        "tools": {
                            "listChanged": false
                        }
                    },
                    "serverInfo": {
                        "name": "33turbo",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }),
            ))
        }
        "ping" => Some(json_rpc_result(req_id, json!({}))),
        "tools/list" => Some(json_rpc_result(
            req_id,
            json!({ "tools": mcp_tools_schema() }),
        )),
        "tools/call" => {
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let res = dispatch_tool_call(client, port, name, args).await;
            Some(json_rpc_result(req_id, res))
        }
        _ => Some(json_rpc_error(
            req_id,
            -32601,
            &format!("Method not found: {}", method),
        )),
    }
}

fn ensure_engine_and_token(port: u16) -> Result<String, String> {
    if !is_port_listening(port) {
        spawn_detached_engine(port)?;
        if !wait_for_port(port, Duration::from_secs(5)) {
            return Err(format!(
                "无法自动启动本地 33Turbo 引擎 (127.0.0.1:{})",
                port
            ));
        }
    }
    wait_for_session_token(Duration::from_secs(3)).ok_or_else(|| {
        "无法读取 ~/.turbo-dl/session.token，请确认本地 33Turbo 引擎已运行".to_string()
    })
}

async fn api_request(
    client: &Client,
    port: u16,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> Result<(StatusCode, Value), String> {
    let port = security::active_port().unwrap_or(port);
    let mut token = ensure_engine_and_token(port)?;
    let port = security::active_port().unwrap_or(port);
    let url = format!("http://127.0.0.1:{}{}", port, path);

    static OWNER: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let owner = OWNER.get_or_init(|| uuid::Uuid::new_v4().to_string());
    if method != Method::GET {
        let check = client
            .get(format!("http://127.0.0.1:{port}/api/health"))
            .bearer_auth(&token)
            .header("x-33turbo-mcp", owner)
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .map_err(|_| "无法确认本机引擎版本")?;
        if check
            .headers()
            .get("x-33turbo-isolation")
            .and_then(|v| v.to_str().ok())
            != Some("1")
        {
            return Err("请将下载引擎升级至 1.5.2 或更新版本".into());
        }
    }
    for attempt in 0..2u8 {
        let mut req = client
            .request(method.clone(), &url)
            .header("x-33turbo-mcp", owner)
            .header(AUTHORIZATION, format!("Bearer {}", token));
        if let Some(ref b) = body {
            let text = serde_json::to_string(b).map_err(|e| format!("序列化请求失败: {}", e))?;
            req = req.header(CONTENT_TYPE, "application/json").body(text);
        }
        let resp = tokio::time::timeout(Duration::from_secs(30), req.send())
            .await
            .map_err(|_| "连接本地 33Turbo 引擎超时".to_string())?
            .map_err(|e| format!("请求本地 33Turbo 引擎失败: {}", e))?;

        let status = resp.status();
        if status.is_success()
            && resp
                .headers()
                .get("x-33turbo-isolation")
                .and_then(|v| v.to_str().ok())
                != Some("1")
        {
            return Err("引擎未启用任务隔离，请更新引擎".into());
        }
        if status == StatusCode::UNAUTHORIZED && attempt == 0 {
            if let Some(fresh) = security::read_session_token() {
                token = fresh;
                continue;
            }
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| format!("读取引擎响应失败: {}", e))?;
        let val = if bytes.is_empty() {
            json!({})
        } else {
            serde_json::from_slice::<Value>(&bytes)
                .unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(&bytes).to_string() }))
        };
        return Ok((status, val));
    }
    Err("本地引擎鉴权失败 (401)".to_string())
}

fn extract_api_error(status: StatusCode, body: &Value) -> String {
    if let Some(e) = body.get("error").and_then(|v| v.as_str()) {
        format!("HTTP {}: {}", status.as_u16(), e)
    } else {
        format!("HTTP {}", status.as_u16())
    }
}

async fn dispatch_tool_call(client: &Client, port: u16, name: &str, args: Value) -> Value {
    if std::env::var_os("TURBO_MCP_READONLY").is_some() && name != "list_tasks" {
        return tool_err("MCP 已启用只读模式");
    }
    let mut args = args;
    if matches!(name, "download_file" | "download_batch") {
        if let Some(raw) = args
            .get("save_dir")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            let base = std::path::PathBuf::from(AppConfig::load().download_dir);
            let target = base.join(raw);
            if crate::security::validate_task_save_dir(&target, &base).is_err() {
                return tool_err("保存路径必须在下载目录内");
            }
            args["save_dir"] = json!(target);
        }
    }
    match name {
        "download_file" => handle_download_file(client, port, args).await,
        "download_batch" => handle_download_batch(client, port, args).await,
        "list_tasks" => handle_list_tasks(client, port, args).await,
        "control_task" => {
            if let Some(ids) = args.get("task_ids") {
                let Some(ids) = ids.as_array() else {
                    return tool_err("task_ids 必须为数组");
                };
                if args.get("task_id").is_some()
                    || ids.is_empty()
                    || ids.len() > 200
                    || ids.iter().any(|i| {
                        !i.as_str().is_some_and(|s| {
                            !s.is_empty()
                                && s.bytes()
                                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                        })
                    })
                {
                    return tool_err("请提供 1–200 个有效任务 ID");
                }
                let mut results = Vec::new();
                let mut seen = std::collections::HashSet::new();
                for id in ids {
                    if !seen.insert(id) {
                        continue;
                    }
                    let r = handle_control_task(
                        client,
                        port,
                        json!({"task_id":id,"action":args["action"]}),
                    )
                    .await;
                    if r["isError"] == true {
                        results.push(json!({"task_id":id,"error":r["content"][0]["text"]}));
                    } else {
                        results.push(json!({"task_id":id,"ok":true}));
                    }
                }
                tool_ok(json!({"tasks":results}))
            } else {
                handle_control_task(client, port, args).await
            }
        }
        "inspect_media" => handle_inspect_media(client, port, args).await,
        "speedtest" => handle_speedtest(client, port, args).await,
        _ => tool_err(&format!("未知工具: {}", name)),
    }
}

async fn handle_download_file(client: &Client, port: u16, args: Value) -> Value {
    let url = args
        .get("url")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .unwrap_or("");
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return tool_err("参数 url 必须是有效的 HTTP 或 HTTPS 链接");
    }

    let threads = args
        .get("threads")
        .and_then(|v| v.as_u64())
        .map(|n| (n as usize).clamp(1, 64))
        .unwrap_or(32);
    let wait = args.get("wait").and_then(|v| v.as_bool()).unwrap_or(true);
    let timeout_secs = args
        .get("timeout_secs")
        .and_then(|v| v.as_u64())
        .unwrap_or(600)
        .clamp(5, 3600);

    let mut payload = json!({
        "url": url,
        "threads": threads,
        "browser_handover": false,
        "handover_max_bytes": 0
    });
    if let Some(obj) = payload.as_object_mut() {
        if let Some(f) = args
            .get("filename")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
        {
            obj.insert("filename".to_string(), json!(f.trim()));
        }
        if let Some(d) = args
            .get("save_dir")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
        {
            obj.insert("save_dir".to_string(), json!(d.trim()));
        }
        if let Some(r) = args
            .get("referer")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
        {
            obj.insert("referer".to_string(), json!(r.trim()));
        }
    }

    let (status, created) =
        match api_request(client, port, Method::POST, "/api/tasks", Some(payload)).await {
            Ok(v) => v,
            Err(e) => return tool_err(&e),
        };
    if !status.is_success() {
        return tool_err(&extract_api_error(status, &created));
    }

    let task_id = created
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    if !wait || task_id.is_empty() {
        return tool_ok(json!({
            "task_id": task_id,
            "status": created.get("status").cloned().unwrap_or(json!("queued")),
            "filename": created.get("filename").cloned().unwrap_or(Value::Null),
            "message": "任务已提交至 33Turbo 引擎后台下载（可在浏览器弹窗查看实时进度）"
        }));
    }

    let started = Instant::now();
    let deadline = Duration::from_secs(timeout_secs);
    while started.elapsed() < deadline {
        tokio::time::sleep(Duration::from_millis(350)).await;
        let (st, list) = match api_request(client, port, Method::GET, "/api/tasks", None).await {
            Ok(v) => v,
            Err(e) => return tool_err(&e),
        };
        if !st.is_success() {
            return tool_err(&extract_api_error(st, &list));
        }
        if let Some(arr) = list.as_array() {
            if let Some(task) = arr
                .iter()
                .find(|t| t.get("id").and_then(|v| v.as_str()) == Some(task_id.as_str()))
            {
                let cur_status = task.get("status").and_then(|v| v.as_str()).unwrap_or("");
                match cur_status {
                    "finished" => {
                        return tool_ok(json!({
                            "task_id": task_id,
                            "status": "finished",
                            "filename": task.get("filename").cloned().unwrap_or(Value::Null),
                            "save_path": task.get("save_path").cloned().unwrap_or(Value::Null),
                            "total_size": task.get("total_size").cloned().unwrap_or(Value::Null),
                            "downloaded": task.get("downloaded").cloned().unwrap_or(Value::Null),
                            "avg_speed_bps": task.get("avg_speed_bps").cloned().unwrap_or(Value::Null),
                            "protocol": task.get("protocol").cloned().unwrap_or(Value::Null)
                        }));
                    }
                    "failed" | "cancelled" => {
                        let err_msg = task
                            .get("error")
                            .and_then(|v| v.as_str())
                            .unwrap_or("下载未完成");
                        return tool_err(&format!(
                            "任务 {} 状态 {}: {}",
                            task_id, cur_status, err_msg
                        ));
                    }
                    "paused" => {
                        return tool_ok(json!({
                            "task_id": task_id,
                            "status": "paused",
                            "filename": task.get("filename").cloned().unwrap_or(Value::Null),
                            "downloaded": task.get("downloaded").cloned().unwrap_or(Value::Null),
                            "total_size": task.get("total_size").cloned().unwrap_or(Value::Null),
                            "message": "任务已暂停并保留断点缓存，可用 control_task(resume) 继续"
                        }));
                    }
                    _ => {}
                }
            }
        }
    }

    tool_ok(json!({
        "task_id": task_id,
        "status": "running",
        "timed_out_waiting": true,
        "message": format!("等待超过 {} 秒，任务仍在 33Turbo 后台高速下载中，可用 list_tasks 查询进度", timeout_secs)
    }))
}

async fn handle_download_batch(client: &Client, port: u16, args: Value) -> Value {
    let urls: Vec<String> = args
        .get("urls")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();

    if urls
        .iter()
        .any(|u| !url::Url::parse(u).is_ok_and(|p| matches!(p.scheme(), "http" | "https")))
    {
        return tool_err("仅支持 HTTP(S) 地址");
    }
    if urls.is_empty() {
        return tool_err("参数 urls 不能为空");
    }
    if urls.len() > 200 {
        return tool_err("单次批量下载最多支持 200 条 URL");
    }

    let threads = args
        .get("threads")
        .and_then(|v| v.as_u64())
        .map(|n| (n as usize).clamp(1, 64))
        .unwrap_or(32);

    let mut payload = json!({
        "urls": urls,
        "threads": threads,
        "browser_handover": false,
        "handover_max_bytes": 0
    });
    if let Some(obj) = payload.as_object_mut() {
        if let Some(d) = args
            .get("save_dir")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
        {
            obj.insert("save_dir".to_string(), json!(d.trim()));
        }
    }

    let (status, resp) = match api_request(
        client,
        port,
        Method::POST,
        "/api/tasks/batch",
        Some(payload),
    )
    .await
    {
        Ok(v) => v,
        Err(e) => return tool_err(&e),
    };
    if !status.is_success() {
        return tool_err(&extract_api_error(status, &resp));
    }

    let summary_tasks: Vec<Value> = resp
        .get("tasks")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .map(|t| {
                    json!({
                        "task_id": t.get("id").cloned().unwrap_or(Value::Null),
                        "filename": t.get("filename").cloned().unwrap_or(Value::Null),
                        "status": t.get("status").cloned().unwrap_or(Value::Null)
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    tool_ok(json!({
        "count": summary_tasks.len(),
        "tasks": summary_tasks
    }))
}

async fn handle_list_tasks(client: &Client, port: u16, args: Value) -> Value {
    let filter = args
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("all")
        .to_ascii_lowercase();
    let limit = args
        .get("limit")
        .and_then(|v| v.as_u64())
        .unwrap_or(20)
        .clamp(1, 100) as usize;

    let (status, resp) = match api_request(client, port, Method::GET, "/api/tasks", None).await {
        Ok(v) => v,
        Err(e) => return tool_err(&e),
    };
    if !status.is_success() {
        return tool_err(&extract_api_error(status, &resp));
    }

    let tasks: Vec<Value> = resp
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter(|t| {
                    filter == "all"
                        || t.get("status")
                            .and_then(|v| v.as_str())
                            .map(|s| s.eq_ignore_ascii_case(&filter))
                            .unwrap_or(false)
                })
                .take(limit)
                .map(|t| {
                    json!({
                        "task_id": t.get("id").cloned().unwrap_or(Value::Null),
                        "status": t.get("status").cloned().unwrap_or(Value::Null),
                        "filename": t.get("filename").cloned().unwrap_or(Value::Null),
                        "save_path": t.get("save_path").cloned().unwrap_or(Value::Null),
                        "downloaded": t.get("downloaded").cloned().unwrap_or(Value::Null),
                        "total_size": t.get("total_size").cloned().unwrap_or(Value::Null),
                        "speed_bps": t.get("speed_bps").cloned().unwrap_or(Value::Null),
                        "avg_speed_bps": t.get("avg_speed_bps").cloned().unwrap_or(Value::Null),
                        "active_threads": t.get("active_threads").cloned().unwrap_or(Value::Null),
                        "error": t.get("error").and_then(Value::as_str).map(|e|json!(crate::downloader::media::redact(e))).unwrap_or(Value::Null)
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    tool_ok(json!({
        "count": tasks.len(),
        "tasks": tasks
    }))
}

async fn handle_control_task(client: &Client, port: u16, args: Value) -> Value {
    let task_id = args
        .get("task_id")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .unwrap_or("");
    let action = args
        .get("action")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();

    if task_id.is_empty()
        || !task_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return tool_err("无效的 task_id");
    }

    let (method, path) = match action.as_str() {
        "pause" => (Method::POST, format!("/api/tasks/{}/pause", task_id)),
        "resume" => (Method::POST, format!("/api/tasks/{}/resume", task_id)),
        "cancel" => (Method::POST, format!("/api/tasks/{}/cancel", task_id)),
        "retry" => (Method::POST, format!("/api/tasks/{}/retry", task_id)),
        "start_now" => (Method::POST, format!("/api/tasks/{}/start-now", task_id)),
        "delete" => (Method::DELETE, format!("/api/tasks/{}", task_id)),
        _ => {
            return tool_err(
                "不支持的 action（允许: pause, resume, cancel, retry, start_now, delete）",
            )
        }
    };

    let (status, resp) = match api_request(client, port, method, &path, None).await {
        Ok(v) => v,
        Err(e) => return tool_err(&e),
    };
    if !status.is_success() {
        return tool_err(&extract_api_error(status, &resp));
    }

    tool_ok(json!({
        "ok": true,
        "task_id": task_id,
        "action": action,
        "status": resp.get("status")
    }))
}

async fn handle_inspect_media(client: &Client, port: u16, args: Value) -> Value {
    let url = args
        .get("url")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .unwrap_or("");
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return tool_err("参数 url 必须是有效的 HTTP 或 HTTPS 媒体清单链接");
    }
    let endpoint = if is_dash_url(url) {
        "/api/dash/inspect"
    } else {
        "/api/hls/inspect"
    };
    let mut payload = json!({ "url": url });
    if let Some(r) = args
        .get("referer")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
    {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("referer".to_string(), json!(r.trim()));
        }
    }

    let (status, resp) =
        match api_request(client, port, Method::POST, endpoint, Some(payload)).await {
            Ok(v) => v,
            Err(e) => return tool_err(&e),
        };
    if !status.is_success() {
        return tool_err(&extract_api_error(status, &resp));
    }
    tool_ok(resp)
}

fn speedtest_target() -> Option<Value> {
    #[cfg(debug_assertions)]
    if std::env::var_os("TURBO_TEST_HOME").is_some() {
        if let Ok(u) = std::env::var("TURBO_TEST_SPEED_URL") {
            if u.starts_with("http://127.0.0.1:") {
                return Some(json!({"url":u}));
            }
        }
    }
    None
}
async fn handle_speedtest(client: &Client, port: u16, args: Value) -> Value {
    let wait = args.get("wait").and_then(|v| v.as_bool()).unwrap_or(true);
    let (status, started_snap) = match api_request(
        client,
        port,
        Method::POST,
        "/api/speedtest/start",
        speedtest_target(),
    )
    .await
    {
        Ok(v) => v,
        Err(e) => return tool_err(&e),
    };
    if !status.is_success() {
        return tool_err(&extract_api_error(status, &started_snap));
    }
    if !wait {
        return tool_ok(started_snap);
    }

    let begin = Instant::now();
    while begin.elapsed() < Duration::from_secs(15) {
        tokio::time::sleep(Duration::from_millis(400)).await;
        let (st, snap) = match api_request(client, port, Method::GET, "/api/speedtest", None).await
        {
            Ok(v) => v,
            Err(e) => return tool_err(&e),
        };
        if !st.is_success() {
            return tool_err(&extract_api_error(st, &snap));
        }
        let phase = snap.get("phase").and_then(|v| v.as_str()).unwrap_or("");
        if phase == "done" || phase == "error" {
            return tool_ok(snap);
        }
    }
    tool_ok(json!({
        "phase": "testing",
        "message": "测速仍在进行中，可稍后重试"
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_mcp_protocol_initialize_ping_and_tools_list() {
        let client = Client::builder().no_proxy().build().unwrap();

        // 1. initialize negotiates supported version
        let init_resp = handle_jsonrpc_message(
            &client,
            17890,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "protocolVersion": "2025-03-26" }
            }),
        )
        .await
        .expect("initialize should return a response");
        assert_eq!(init_resp["id"], 1);
        assert_eq!(init_resp["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(init_resp["result"]["serverInfo"]["name"], "33turbo");

        // 2. notifications/initialized returns None (strict JSON-RPC 2.0 notification rule)
        let notif_resp = handle_jsonrpc_message(
            &client,
            17890,
            json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized"
            }),
        )
        .await;
        assert!(notif_resp.is_none());

        // 3. ping returns empty object
        let ping_resp = handle_jsonrpc_message(
            &client,
            17890,
            json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }),
        )
        .await
        .unwrap();
        assert_eq!(ping_resp["id"], 2);
        assert!(ping_resp["result"].is_object());

        // 4. tools/list returns all 6 expected tools
        let list_resp = handle_jsonrpc_message(
            &client,
            17890,
            json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list" }),
        )
        .await
        .unwrap();
        let tools = list_resp["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 6);
        let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        for expected in [
            "download_file",
            "download_batch",
            "list_tasks",
            "control_task",
            "inspect_media",
            "speedtest",
        ] {
            assert!(names.contains(&expected), "missing tool {}", expected);
        }

        // 5. Unknown method returns -32601
        let unk = handle_jsonrpc_message(
            &client,
            17890,
            json!({ "jsonrpc": "2.0", "id": 4, "method": "nope/unknown" }),
        )
        .await
        .unwrap();
        assert_eq!(unk["error"]["code"], -32601);
    }

    #[tokio::test]
    async fn test_mcp_tool_validation_blocks_bad_inputs() {
        let client = Client::builder().no_proxy().build().unwrap();

        let bad_scheme = dispatch_tool_call(
            &client,
            17890,
            "download_file",
            json!({ "url": "file:///C:/Windows/win.ini" }),
        )
        .await;
        assert_eq!(bad_scheme["isError"], true);

        let bad_id = dispatch_tool_call(
            &client,
            17890,
            "control_task",
            json!({ "task_id": "../evil", "action": "cancel" }),
        )
        .await;
        assert_eq!(bad_id["isError"], true);

        let too_many = dispatch_tool_call(
            &client,
            17890,
            "download_batch",
            json!({ "urls": vec!["https://example.com/a.bin"; 201] }),
        )
        .await;
        assert_eq!(too_many["isError"], true);
    }
}
