use crate::config::AppConfig;
use crate::security;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const NATIVE_HOST_NAME: &str = "com.turbodl.host";
/// Fixed extension ID for local unpacked/dev builds (`extension/manifest.json` key).
pub const DEFAULT_EXTENSION_ID: &str = "cghnhbiljhkniglhaiclbjklnoaanbbe";
/// Official Microsoft Edge Add-ons Store CRX ID.
pub const EDGE_STORE_EXTENSION_ID: &str = "ndcbccmmfbdhhapbgaknnmkjhhckgion";
/// All trusted TurboDL browser extension IDs allowed for Native Messaging & local API Origin.
pub const TRUSTED_EXTENSION_IDS: &[&str] = &[DEFAULT_EXTENSION_ID, EDGE_STORE_EXTENSION_ID];

#[derive(Debug, Deserialize)]
struct NativeRequest {
    action: String,
    #[serde(default)]
    port: Option<u16>,
}

#[derive(Debug, Serialize)]
struct NativeResponse {
    ok: bool,
    running: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    started: Option<bool>,
    port: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// On Windows, clear HANDLE_FLAG_INHERIT on stdin/stdout/stderr before spawning a detached child
/// so the detached `turbo-dl serve` daemon never holds onto Chrome/Edge's Native Messaging pipe.
#[cfg(windows)]
fn disable_std_handle_inheritance() {
    extern "system" {
        fn GetStdHandle(n_std_handle: u32) -> isize;
        fn SetHandleInformation(h_object: isize, dw_mask: u32, dw_flags: u32) -> i32;
    }
    const STD_INPUT_HANDLE: u32 = (-10i32) as u32;
    const STD_OUTPUT_HANDLE: u32 = (-11i32) as u32;
    const STD_ERROR_HANDLE: u32 = (-12i32) as u32;
    const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;
    unsafe {
        for h_id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            let h = GetStdHandle(h_id);
            if h != 0 && h != -1 {
                let _ = SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

#[cfg(not(windows))]
fn disable_std_handle_inheritance() {}

/// Entry point when Chrome/Edge launches turbo-dl.exe via Native Messaging.
/// Uses 4-byte little-endian length-prefixed UTF-8 JSON framing over stdin/stdout.
pub fn run_native_host() {
    disable_std_handle_inheritance();
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = stdin.lock();
    let mut writer = stdout.lock();

    while let Ok(Some(payload)) = read_framed_message(&mut reader) {
        let resp = match serde_json::from_slice::<NativeRequest>(&payload) {
            Ok(req) => handle_request(req),
            Err(e) => NativeResponse {
                ok: false,
                running: false,
                started: None,
                port: AppConfig::load().port,
                token: None,
                error: Some(format!("无效请求格式: {}", e)),
            },
        };
        if write_framed_message(&mut writer, &resp).is_err() {
            break;
        }
        // Single-shot sendNativeMessage closes stdin immediately; loop handles connectNative too.
    }
}

fn handle_request(req: NativeRequest) -> NativeResponse {
    let cfg = AppConfig::load();
    let port = security::active_port().or(req.port).unwrap_or(cfg.port);

    match req.action.as_str() {
        "status" | "token" => {
            let running = is_port_listening(port);
            let token = if running {
                security::read_session_token()
            } else {
                None
            };
            NativeResponse {
                ok: true,
                running,
                started: None,
                port,
                token,
                error: None,
            }
        }
        "repair" => {
            let trusted = TRUSTED_EXTENSION_IDS.iter().map(|id| id.to_string()).collect::<Vec<_>>();
            if let Err(error) = register_native_host(&trusted) {
                return NativeResponse { ok: false, running: false, started: None, port, token: None, error: Some(error) };
            }
            handle_request(NativeRequest { action: "start".into(), port: Some(port) })
        }
        "start" => {
            if is_port_listening(port) {
                return NativeResponse {
                    ok: true,
                    running: true,
                    started: Some(false),
                    port,
                    token: security::read_session_token(),
                    error: None,
                };
            }
            match spawn_detached_engine(port) {
                Ok(()) => {
                    let ready = wait_for_port(port, Duration::from_millis(3500));
                    let port = security::active_port().unwrap_or(port);
                    let token = if ready {
                        wait_for_session_token(Duration::from_millis(800))
                    } else {
                        None
                    };
                    NativeResponse {
                        ok: ready,
                        running: ready,
                        started: Some(ready),
                        port,
                        token,
                        error: if ready {
                            None
                        } else {
                            Some(format!("引擎启动超时，端口 127.0.0.1:{} 未就绪", port))
                        },
                    }
                }
                Err(e) => NativeResponse {
                    ok: false,
                    running: false,
                    started: Some(false),
                    port,
                    token: None,
                    error: Some(e),
                },
            }
        }
        "stop" => {
            if !is_port_listening(port) {
                return NativeResponse {
                    ok: true,
                    running: false,
                    started: None,
                    port,
                    token: None,
                    error: None,
                };
            }
            let _ = send_local_shutdown(port);
            let stopped = wait_for_port_closed(port, Duration::from_millis(2500));
            NativeResponse {
                ok: stopped,
                running: !stopped,
                started: None,
                port,
                token: None,
                error: if stopped {
                    None
                } else {
                    Some("发送停止信号后引擎仍未退出".to_string())
                },
            }
        }
        other => NativeResponse {
            ok: false,
            running: is_port_listening(port),
            started: None,
            port,
            token: None,
            error: Some(format!("未知操作: {}", other)),
        },
    }
}

pub fn is_port_listening(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&addr, Duration::from_millis(120)).is_ok()
}

pub fn wait_for_port(_port: u16, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if security::active_port().is_some() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(60));
    }
    false
}

fn wait_for_port_closed(port: u16, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if !is_port_listening(port) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(60));
    }
    false
}

pub fn wait_for_session_token(timeout: Duration) -> Option<String> {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if let Some(tok) = security::read_session_token() {
            return Some(tok);
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    security::read_session_token()
}

pub fn send_local_shutdown(port: u16) -> io::Result<()> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(300))?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let auth_header = security::read_session_token()
        .map(|t| format!("Authorization: Bearer {}\r\n", t))
        .unwrap_or_default();
    let req = format!(
        "POST /api/shutdown HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{}Content-Length: 0\r\nConnection: close\r\n\r\n",
        port, auth_header
    );
    stream.write_all(req.as_bytes())?;
    stream.flush()?;
    let mut buf = [0u8; 256];
    let count = stream.read(&mut buf)?;
    if !buf[..count].starts_with(b"HTTP/1.1 200") {
        return Err(io::Error::other("引擎有活动任务或拒绝停止"));
    }
    Ok(())
}

/// Spawn `turbo-dl.exe serve --port <port>` completely detached and without any console window.
pub fn spawn_detached_engine(port: u16) -> Result<(), String> {
    disable_std_handle_inheritance();
    let exe = std::env::current_exe().map_err(|e| format!("无法获取当前程序路径: {}", e))?;
    let mut cmd = Command::new(&exe);
    cmd.arg("serve")
        .arg("--port")
        .arg(port.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // DETACHED_PROCESS (0x00000008) | CREATE_NO_WINDOW (0x08000000) | CREATE_NEW_PROCESS_GROUP (0x00000200)
        const FLAGS: u32 = 0x0000_0008 | 0x0800_0000 | 0x0000_0200;
        cmd.creation_flags(FLAGS);
    }

    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("拉起后台下载引擎失败 ({}): {}", exe.display(), e))
}

pub fn read_framed_message<R: Read>(reader: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > 4 * 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "native messaging payload too large",
        ));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    Ok(Some(buf))
}

pub fn write_framed_message<W: Write, T: Serialize>(writer: &mut W, msg: &T) -> io::Result<()> {
    let data = serde_json::to_vec(msg)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let len = (data.len() as u32).to_le_bytes();
    writer.write_all(&len)?;
    writer.write_all(&data)?;
    writer.flush()
}

/// Write `com.turbodl.host.json` under `~/.turbo-dl/` and register it in Chrome & Edge HKCU registry.
pub fn register_native_host(extension_ids: &[String]) -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法获取可执行文件路径: {}", e))?;
    let exe_str = exe.to_string_lossy().to_string();

    let manifest_dir = dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".turbo-dl");
    fs::create_dir_all(&manifest_dir)
        .map_err(|e| format!("创建目录失败 ({}): {}", manifest_dir.display(), e))?;
    let manifest_path = manifest_dir.join(format!("{}.json", NATIVE_HOST_NAME));

    let origins: Vec<String> = extension_ids
        .iter()
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
        .map(|id| {
            if id.starts_with("chrome-extension://") {
                if id.ends_with('/') {
                    id
                } else {
                    format!("{}/", id)
                }
            } else {
                format!("chrome-extension://{}/", id)
            }
        })
        .collect();

    let manifest = serde_json::json!({
        "name": NATIVE_HOST_NAME,
        "description": "33Turbo Silent Rust Downloader Native Host",
        "path": exe_str,
        "type": "stdio",
        "allowed_origins": origins
    });

    let pretty = serde_json::to_string_pretty(&manifest)
        .map_err(|e| format!("序列化 Native Host 清单失败: {}", e))?;
    fs::write(&manifest_path, pretty)
        .map_err(|e| format!("写入 Native Host 清单失败: {}", e))?;

    #[cfg(windows)]
    {
        use winreg::enums::HKEY_CURRENT_USER;
        use winreg::RegKey;

        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let manifest_str = manifest_path.to_string_lossy().to_string();
        let reg_paths = [
            format!("Software\\Google\\Chrome\\NativeMessagingHosts\\{}", NATIVE_HOST_NAME),
            format!("Software\\Microsoft\\Edge\\NativeMessagingHosts\\{}", NATIVE_HOST_NAME),
            format!("Software\\Chromium\\NativeMessagingHosts\\{}", NATIVE_HOST_NAME),
            format!("Software\\BraveSoftware\\Brave-Browser\\NativeMessagingHosts\\{}", NATIVE_HOST_NAME),
        ];
        for reg_path in &reg_paths {
            let (key, _) = hkcu
                .create_subkey(reg_path)
                .map_err(|e| format!("写入注册表失败 ({}): {}", reg_path, e))?;
            key.set_value("", &manifest_str)
                .map_err(|e| format!("设置注册表默认值失败 ({}): {}", reg_path, e))?;
        }
    }

    Ok(manifest_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn test_native_messaging_framing() {
        let resp = NativeResponse {
            ok: true,
            running: true,
            started: Some(true),
            port: 17890,
            token: Some("deadbeef".to_string()),
            error: None,
        };
        let mut buf = Vec::new();
        write_framed_message(&mut buf, &resp).unwrap();

        let mut cursor = Cursor::new(buf);
        let raw = read_framed_message(&mut cursor).unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["running"], true);
        assert_eq!(v["port"], 17890);
        assert!(read_framed_message(&mut cursor).unwrap().is_none());
    }
}

#[cfg(test)]
use crate::test_dirs as dirs;
#[cfg(all(not(test),debug_assertions))]
use crate::debug_dirs as dirs;
