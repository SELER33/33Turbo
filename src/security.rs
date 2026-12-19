use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use crate::native_host::DEFAULT_EXTENSION_ID;

/// Acquire a Mutex without panicking if a worker previously poisoned it.
pub fn lock_or_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Generate a 256-bit cryptographically random hex token using UUID v4 (CSPRNG-backed).
pub fn generate_random_hex_token() -> String {
    format!("{:x}{:x}", uuid::Uuid::new_v4().as_simple(), uuid::Uuid::new_v4().as_simple())
}

pub fn session_token_path() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".turbo-dl")
        .join("session.token")
}

/// Atomically persist the current engine session token inside `~/.turbo-dl/session.token`.
pub fn write_session_token(token: &str) -> io::Result<()> {
    let dest = session_token_path();
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = PathBuf::from(format!("{}.tmp", dest.display()));
    fs::write(&tmp, token.as_bytes())?;
    if dest.exists() {
        let _ = fs::remove_file(&dest);
    }
    fs::rename(&tmp, &dest)
}

pub fn read_session_token() -> Option<String> {
    let raw = fs::read_to_string(session_token_path()).ok()?;
    let trimmed = raw.trim();
    if trimmed.len() >= 32 {
        Some(trimmed.to_string())
    } else {
        None
    }
}

pub fn remove_session_token() {
    let dest = session_token_path();
    if dest.exists() {
        let _ = fs::remove_file(&dest);
    }
}

/// Constant-time equality comparison for bearer / handover tokens.
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Strictly validate HTTP `Host` header against loopback + listening port to block DNS Rebinding.
pub fn is_valid_loopback_host(host: &str, port: u16) -> bool {
    let h = host.trim().to_ascii_lowercase();
    let allowed = [
        format!("127.0.0.1:{}", port),
        format!("localhost:{}", port),
        format!("[::1]:{}", port),
    ];
    allowed.iter().any(|a| h == *a)
}

/// Strictly validate browser `Origin` header via exact equality (no `starts_with` prefix bypass).
pub fn is_allowed_extension_origin(origin: &str) -> bool {
    let o = origin.trim();
    o == format!("chrome-extension://{}", DEFAULT_EXTENSION_ID)
        || o == format!("extension://{}", DEFAULT_EXTENSION_ID)
}

/// Normalize a path lexically without requiring it to exist yet; rejects `..` traversal components.
fn normalize_no_traversal(path: &Path) -> Result<PathBuf, String> {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::ParentDir => {
                return Err("保存路径不允许包含上级目录跳转 (..)".to_string());
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        return Err("保存路径不能为空".to_string());
    }
    Ok(out)
}

/// Canonicalize an existing path or resolve its nearest existing ancestor + remaining suffix.
fn resolve_path_for_check(path: &Path) -> Result<PathBuf, String> {
    let clean = normalize_no_traversal(path)?;
    if clean.exists() {
        return fs::canonicalize(&clean).map_err(|e| format!("无法解析路径: {}", e));
    }
    let mut base = clean.clone();
    let mut tail = Vec::new();
    while !base.exists() {
        if let Some(name) = base.file_name() {
            tail.push(name.to_os_string());
            if !base.pop() {
                break;
            }
        } else {
            break;
        }
    }
    let mut resolved = if base.exists() {
        fs::canonicalize(&base).unwrap_or(base)
    } else {
        clean
    };
    for part in tail.into_iter().rev() {
        resolved.push(part);
    }
    Ok(resolved)
}

fn strip_win_verbatim_lower(p: &Path) -> String {
    let s = p.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
    s.strip_prefix("\\\\?\\").unwrap_or(&s).to_string()
}

fn is_forbidden_system_dir(resolved: &Path) -> bool {
    let s = strip_win_verbatim_lower(resolved);
    let trimmed = s.trim_end_matches('\\');
    // Reject bare drive root like "c:"
    if trimmed.len() == 2 && trimmed.ends_with(':') {
        return true;
    }
    // Reject Windows OS / Program Files / Startup auto-run directories
    let forbidden_prefixes = [
        "c:\\windows",
        "c:\\program files",
        "c:\\program files (x86)",
        "c:\\programdata",
    ];
    for p in forbidden_prefixes {
        if trimmed == p || trimmed.starts_with(&format!("{}\\", p)) {
            return true;
        }
    }
    if trimmed.contains("\\start menu\\programs\\startup")
        || trimmed.ends_with("\\startup")
        || trimmed.contains("\\appdata\\roaming\\microsoft\\windows\\start menu\\programs\\startup")
    {
        return true;
    }
    false
}

/// Validate the global configured `download_dir` when updating engine config.
pub fn validate_download_dir_config(dir: &Path) -> Result<PathBuf, String> {
    let resolved = resolve_path_for_check(dir)?;
    if is_forbidden_system_dir(&resolved) {
        return Err("为防止安全风险，禁止将下载目录设置为系统目录、程序目录或启动项目录".to_string());
    }
    Ok(dir.to_path_buf())
}

/// Validate per-task `save_dir`: must stay inside configured `download_dir` (prevents arbitrary file write).
pub fn validate_task_save_dir(requested: &Path, configured_download_dir: &Path) -> Result<PathBuf, String> {
    let resolved_req = resolve_path_for_check(requested)?;
    if is_forbidden_system_dir(&resolved_req) {
        return Err("拒绝写入受保护的系统或启动目录".to_string());
    }
    let resolved_base = resolve_path_for_check(configured_download_dir)?;
    let req_norm = strip_win_verbatim_lower(&resolved_req);
    let base_norm = strip_win_verbatim_lower(&resolved_base);
    let base_clean = base_norm.trim_end_matches('\\');
    let req_clean = req_norm.trim_end_matches('\\');
    if req_clean == base_clean || req_clean.starts_with(&format!("{}\\", base_clean)) {
        Ok(requested.to_path_buf())
    } else {
        Err("任务保存目录必须位于已配置的默认下载目录内".to_string())
    }
}

/// Returns true if a file extension represents an executable, script, or shortcut that must NOT be
/// directly launched via API (downgraded to Explorer reveal so SmartScreen & user intent apply).
pub fn is_dangerous_executable_path(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "exe"
            | "msi"
            | "msp"
            | "msu"
            | "bat"
            | "cmd"
            | "ps1"
            | "psm1"
            | "vbs"
            | "vbe"
            | "js"
            | "jse"
            | "wsf"
            | "wsh"
            | "scr"
            | "pif"
            | "com"
            | "hta"
            | "lnk"
            | "reg"
            | "dll"
            | "cpl"
            | "jar"
            | "inf"
            | "msc"
            | "chm"
            | "url"
    )
}
