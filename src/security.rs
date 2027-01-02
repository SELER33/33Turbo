use std::collections::HashMap;
use std::fs;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;
use url::{Host, Url};

use crate::native_host::TRUSTED_EXTENSION_IDS;

/// Acquire a Mutex without panicking if a worker previously poisoned it.
pub fn lock_or_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Generate a 256-bit cryptographically random hex token using UUID v4 (CSPRNG-backed).
pub fn generate_random_hex_token() -> String {
    format!(
        "{:x}{:x}",
        uuid::Uuid::new_v4().as_simple(),
        uuid::Uuid::new_v4().as_simple()
    )
}

// Windows releases this exclusive file lock even after abnormal termination.
pub fn claim_engine() -> io::Result<Option<fs::File>> {
    let path = session_token_path().with_file_name("engine.lock");
    fs::create_dir_all(path.parent().unwrap())?;
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(e)) => Err(e),
    }
}

pub fn active_port() -> Option<u16> {
    let path = session_token_path().with_file_name("engine.port");
    let port = fs::read_to_string(path).ok()?.trim().parse().ok()?;
    if !crate::native_host::is_port_listening(port) || claim_engine().ok()?.is_some() {
        return None;
    }
    Some(port)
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
    TRUSTED_EXTENSION_IDS
        .iter()
        .any(|id| o == format!("chrome-extension://{}", id) || o == format!("extension://{}", id))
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
        return Err(
            "为防止安全风险，禁止将下载目录设置为系统目录、程序目录或启动项目录".to_string(),
        );
    }
    Ok(dir.to_path_buf())
}

/// Validate per-task `save_dir`: must stay inside configured `download_dir` (prevents arbitrary file write).
pub fn validate_task_save_dir(
    requested: &Path,
    configured_download_dir: &Path,
) -> Result<PathBuf, String> {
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

/// Returns true if an IPv4 address is loopback, private LAN, link-local (incl. cloud metadata),
/// CGNAT, multicast, broadcast, unspecified, or reserved.
/// Note: intentionally does NOT block `198.18.0.0/15` because Clash/Mihomo/Surge TUN Fake-IP
/// drivers commonly map public domains into `198.18.0.0/15` on Windows.
pub fn is_private_or_local_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || o[0] == 0 // "this" network 0.0.0.0/8
        || (o[0] == 100 && (o[1] & 0b1100_0000) == 64) // CGNAT 100.64.0.0/10
        || (o[0] == 192 && o[1] == 0 && o[2] == 0) // IETF protocol assignments 192.0.0.0/24
        || o[0] >= 240 // Reserved 240.0.0.0/4
}

/// Returns true if an IPv6 address is loopback, unspecified, ULA (`fc00::/7`), link-local (`fe80::/10`),
/// site-local (`fec0::/10`), multicast, or wraps a private/local IPv4 address.
pub fn is_private_or_local_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_private_or_local_ipv4(v4);
    }
    #[allow(deprecated)]
    if let Some(v4) = ip.to_ipv4() {
        if !ip.is_unspecified() && !ip.is_loopback() {
            return is_private_or_local_ipv4(v4);
        }
    }
    let s0 = ip.segments()[0];
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (s0 & 0xfe00) == 0xfc00 // Unique local fc00::/7
        || (s0 & 0xffc0) == 0xfe80 // Link-local fe80::/10
        || (s0 & 0xffc0) == 0xfec0 // Deprecated site-local fec0::/10
}

pub fn is_private_or_local_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_private_or_local_ipv4(v4),
        IpAddr::V6(v6) => is_private_or_local_ipv6(v6),
    }
}

fn is_link_local_metadata_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_link_local(),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                v4.is_link_local()
            } else {
                (v6.segments()[0] & 0xffc0) == 0xfe80
            }
        }
    }
}

pub fn is_local_or_private_hostname(host: &str) -> bool {
    let h = host
        .trim()
        .trim_end_matches('.')
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    if h.is_empty() {
        return true;
    }
    if h == "localhost"
        || h.ends_with(".localhost")
        || h.ends_with(".local")
        || h.ends_with(".internal")
        || h == "metadata.google.internal"
        || h == "instance-data"
    {
        return true;
    }
    if let Ok(ip) = h.parse::<IpAddr>() {
        return is_private_or_local_ip(ip);
    }
    false
}

/// Static URL classification (scheme + host/IP literal, no DNS lookup).
pub fn is_private_or_local_url(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(v4)) => is_private_or_local_ipv4(v4),
        Some(Host::Ipv6(v6)) => is_private_or_local_ipv6(v6),
        Some(Host::Domain(d)) => is_local_or_private_hostname(d),
        None => true,
    }
}

fn is_link_local_metadata_url(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(v4)) => v4.is_link_local(),
        Some(Host::Ipv6(v6)) => is_link_local_metadata_ip(IpAddr::V6(v6)),
        Some(Host::Domain(d)) => {
            let low = d.trim_end_matches('.').to_ascii_lowercase();
            low == "metadata.google.internal" || low == "metadata.azure.internal"
        }
        None => false,
    }
}

/// Synchronously validate a sub-resource URL referenced inside an HLS/DASH manifest.
/// - Only `http://` and `https://` schemes are allowed.
/// - If the top-level manifest is public, blocks all loopback/private/link-local/internal sub-resources.
/// - Even for LAN manifests (e.g. home NAS), blocks cross-host cloud link-local metadata endpoints (`169.254.0.0/16`).
pub fn validate_media_subresource_url_sync(
    manifest_url: &str,
    target_url: &str,
) -> Result<Url, String> {
    let target = Url::parse(target_url).map_err(|e| format!("无效的媒体子资源 URL: {}", e))?;
    if target.scheme() != "http" && target.scheme() != "https" {
        return Err(format!(
            "安全拦截：不支持的媒体子资源协议 ({})",
            target.scheme()
        ));
    }
    let manifest = Url::parse(manifest_url).map_err(|e| format!("无效的清单 URL: {}", e))?;
    let manifest_is_private = is_private_or_local_url(&manifest);

    if !manifest_is_private && is_private_or_local_url(&target) {
        return Err(format!(
            "安全拦截：公网流媒体清单禁止访问本机或内网地址 ({})",
            target.host_str().unwrap_or("unknown")
        ));
    }
    if is_link_local_metadata_url(&target) && !is_same_origin(&manifest, &target) {
        return Err(format!(
            "安全拦截：禁止流媒体清单访问链路本地元数据地址 ({})",
            target.host_str().unwrap_or("unknown")
        ));
    }
    Ok(target)
}

/// Async SSRF validation including DNS resolution check when connecting directly (no HTTP proxy),
/// stopping DNS Rebinding / `localtest.me -> 127.0.0.1` bypasses on public manifests.
pub async fn validate_media_subresource_url_async(
    manifest_url: &str,
    target_url: &str,
    using_proxy: bool,
) -> Result<Url, String> {
    let target = validate_media_subresource_url_sync(manifest_url, target_url)?;
    let manifest = Url::parse(manifest_url).map_err(|e| format!("无效的清单 URL: {}", e))?;
    if !using_proxy && !is_private_or_local_url(&manifest) {
        if let Some(Host::Domain(domain)) = target.host() {
            let port = target.port_or_known_default().unwrap_or(80);
            if let Ok(Ok(addrs)) = tokio::time::timeout(
                Duration::from_secs(4),
                tokio::net::lookup_host((domain, port)),
            )
            .await
            {
                for sa in addrs {
                    if is_private_or_local_ip(sa.ip()) {
                        return Err(format!(
                            "安全拦截：公网流媒体子资源域名 {} 解析到本机或内网 IP ({})，已阻止 SSRF 风险",
                            domain,
                            sa.ip()
                        ));
                    }
                }
            }
        }
    }
    Ok(target)
}

/// Exact Same-Origin check (`scheme + host + port`).
pub fn is_same_origin(a: &Url, b: &Url) -> bool {
    a.scheme().eq_ignore_ascii_case(b.scheme())
        && a.port_or_known_default() == b.port_or_known_default()
        && match (a.host_str(), b.host_str()) {
            (Some(ha), Some(hb)) => ha.eq_ignore_ascii_case(hb),
            _ => false,
        }
}

pub(crate) fn public_ip(ip: IpAddr) -> bool {
    if is_private_or_local_ip(ip) {
        return false;
    }
    match ip {
        IpAddr::V4(a) => {
            !a.is_documentation()
                && !a.is_multicast()
                && !matches!(
                    a.octets(),
                    [0 | 224..=255, ..]
                        | [192, 0, 0 | 2, _]
                        | [192, 88, 99, _]
                        | [198, 18 | 19, ..]
                        | [100, 64..=127, ..]
                )
        }
        IpAddr::V6(a) => {
            matches!(a.segments(), [0x2000..=0x3fff, ..])
                && !matches!(
                    a.segments(),
                    [0x2001, 0..=0x1ff | 0xdb8, ..] | [0x2002, ..] | [0x3fff, ..]
                )
        }
    }
}

pub fn public_url(raw: &str) -> bool {
    let Ok(u) = Url::parse(raw) else { return false };
    if !matches!(u.scheme(), "http" | "https") || !u.username().is_empty() || u.password().is_some()
    {
        return false;
    }
    #[cfg(debug_assertions)]
    if u.host_str() == Some("127.0.0.1")
        && std::env::var_os("TURBO_TEST_HOME").is_some()
        && std::env::var("TURBO_TEST_PUBLIC_ORIGIN").ok() == Some(u.origin().ascii_serialization())
    {
        return true;
    }
    match u.host() {
        Some(Host::Ipv4(a)) => public_ip(a.into()),
        Some(Host::Ipv6(a)) => public_ip(a.into()),
        Some(Host::Domain(d)) => {
            d.trim_end_matches('.').contains('.') && !is_private_or_local_url(&u)
        }
        None => false,
    }
}
#[cfg(test)]
#[allow(dead_code)]
pub struct PublicDns;
#[cfg(test)]
impl reqwest::dns::Resolve for PublicDns {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let addresses: Vec<_> = tokio::net::lookup_host((name.as_str(), 0)).await?.collect();
            if addresses.is_empty() || addresses.iter().any(|a| !public_ip(a.ip())) {
                return Err("Only public internet addresses are allowed".into());
            }
            Ok(Box::new(addresses.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

pub fn scope_media_credentials<'a>(
    manifest_url: &str,
    target_url: &str,
    cookie: Option<&'a str>,
    extra_headers: &HashMap<String, String>,
) -> (Option<&'a str>, HashMap<String, String>) {
    let (same_origin, same_path) = match (Url::parse(manifest_url), Url::parse(target_url)) {
        (Ok(m), Ok(t)) => (
            is_same_origin(&m, &t),
            is_same_origin(&m, &t) && m.path() == t.path(),
        ),
        _ => (false, false),
    };

    let scoped_cookie = if same_path { cookie } else { None };
    let scoped_extra = extra_headers
        .iter()
        .filter(|(k, _)| {
            let low = k.trim().to_ascii_lowercase();
            if low == "authorization" || low == "proxy-authorization" {
                same_origin
            } else if low == "cookie" {
                same_path
            } else {
                true
            }
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    (scoped_cookie, scoped_extra)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_media_ssrf_blocks_public_to_private_and_allows_lan_nas() {
        let pub_manifest = "https://video.example.com/hls/master.m3u8";
        for bad in [
            "http://127.0.0.1:17890/api/health",
            "http://localhost:8080/key.bin",
            "http://169.254.169.254/latest/meta-data/",
            "http://192.168.1.1/admin",
            "http://10.0.0.1/seg.ts",
            "http://172.16.0.5/seg.ts",
            "http://[::1]:8080/seg.ts",
            "http://[::ffff:127.0.0.1]/seg.ts",
            "file:///C:/Windows/win.ini",
        ] {
            let err = validate_media_subresource_url_sync(pub_manifest, bad)
                .expect_err(&format!("should block {}", bad));
            assert!(
                err.starts_with("安全拦截"),
                "unexpected err for {}: {}",
                bad,
                err
            );
        }

        // Public -> Public allowed
        assert!(validate_media_subresource_url_sync(
            pub_manifest,
            "https://cdn.othervideo.net/chunk_001.ts"
        )
        .is_ok());

        // LAN NAS manifest -> same LAN allowed, but cloud link-local metadata still blocked
        let lan_manifest = "http://192.168.1.10:8080/live/stream.m3u8";
        assert!(validate_media_subresource_url_sync(
            lan_manifest,
            "http://192.168.1.10:8080/live/seg0.ts"
        )
        .is_ok());
        assert!(validate_media_subresource_url_sync(
            lan_manifest,
            "http://169.254.169.254/latest/meta-data/"
        )
        .is_err());

        // Clash/Mihomo TUN Fake-IP (198.18.0.0/15) must NOT be falsely blocked
        assert!(!is_private_or_local_ipv4(Ipv4Addr::new(198, 18, 0, 42)));
    }

    #[test]
    fn test_media_credential_scoping_same_origin_and_same_path() {
        let mut extra = HashMap::new();
        extra.insert("authorization".to_string(), "Bearer secret-jwt".to_string());
        extra.insert("origin".to_string(), "https://www.example.com".to_string());

        let manifest = "https://www.example.com/watch/master.m3u8";

        // 1. Exact Same-Origin: keeps Cookie + Authorization
        let (ck1, ex1) = scope_media_credentials(
            manifest,
            "https://www.example.com/watch/master.m3u8",
            Some("sid=abc"),
            &extra,
        );
        assert_eq!(ck1, Some("sid=abc"));
        assert_eq!(
            ex1.get("authorization").map(|s| s.as_str()),
            Some("Bearer secret-jwt")
        );

        // 2. Same-Site subdomain: strips Cookie and Authorization
        let (ck2, ex2) = scope_media_credentials(
            manifest,
            "https://cdn.example.com/seg0.ts",
            Some("sid=abc"),
            &extra,
        );
        assert_eq!(ck2, None);
        assert!(!ex2.contains_key("authorization"));
        assert_eq!(
            ex2.get("origin").map(|s| s.as_str()),
            Some("https://www.example.com")
        );

        // 3. HTTPS -> HTTP downgrade on Same-Site: strips BOTH Cookie and Authorization
        let (ck3, ex3) = scope_media_credentials(
            manifest,
            "http://cdn.example.com/seg0.ts",
            Some("sid=abc"),
            &extra,
        );
        assert_eq!(ck3, None);
        assert!(!ex3.contains_key("authorization"));

        // 4. Cross-site third-party host: strips BOTH Cookie and Authorization
        let (ck4, ex4) = scope_media_credentials(
            manifest,
            "https://evil.attacker.org/steal.key",
            Some("sid=abc"),
            &extra,
        );
        assert_eq!(ck4, None);
        assert!(!ex4.contains_key("authorization"));
        assert!(ex4.contains_key("origin"));

        // 5. Multi-part public suffix (co.uk): distinct domains must NOT share Cookie
        let (ck5, _) = scope_media_credentials(
            "https://site-a.co.uk/m.m3u8",
            "https://site-b.co.uk/seg.ts",
            Some("sid=abc"),
            &extra,
        );
        assert_eq!(ck5, None);
    }
}

#[cfg(all(not(test), debug_assertions))]
use crate::debug_dirs as dirs;
#[cfg(test)]
use crate::test_dirs as dirs;

#[test]
fn mcp_public_destinations() {
    for u in [
        "http://127.1",
        "http://[::ffff:127.0.0.1]",
        "http://[fc00::1]",
        "http://[2002:abcd::1]",
        "http://localhost.",
        "http://192.168.1.1",
        "http://100.64.0.1",
        "http://198.18.1.2",
        "http://169.254.169.254",
        "http://user@example.org",
        "file:///x",
    ] {
        assert!(!public_url(u), "{u}");
    }
    assert!(public_url("https://example.org/path"));
    assert!(public_url("https://8.8.8.8"));
    let m = "https://www.example.org/a";
    assert!(
        scope_media_credentials(m, "https://www.example.org/b", Some("x"), &HashMap::new())
            .0
            .is_none()
    );
}
