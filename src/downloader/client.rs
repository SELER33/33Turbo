use super::storage::percent_decode;
use super::types::SegmentView;
use crate::config::{resolve_proxy_url, AppConfig};
use crate::security::{scope_media_credentials, validate_media_subresource_url_async};
use reqwest::header::{
    HeaderMap, HeaderName, HeaderValue, ACCEPT_ENCODING, CONTENT_RANGE, COOKIE, ETAG,
    LAST_MODIFIED, LOCATION, RANGE, REFERER, USER_AGENT,
};
use reqwest::{Client, Proxy, Response, StatusCode};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use url::Url;

const ALLOWED_EXTRA_HEADERS: &[&str] = &[
    "origin",
    "accept",
    "accept-language",
    "sec-fetch-site",
    "sec-fetch-mode",
    "sec-fetch-dest",
    "sec-ch-ua",
    "sec-ch-ua-mobile",
    "sec-ch-ua-platform",
    "authorization",
    "dnt",
    "upgrade-insecure-requests",
    "x-requested-with",
    "pragma",
    "cache-control",
];

/// Sanitize and apply browser-captured extra headers (whitelisted to prevent Host/Range/Cookie injection).
pub(crate) fn apply_safe_extra_headers(headers: &mut HeaderMap, extra: &HashMap<String, String>) {
    let mut applied = 0usize;
    for (k, v) in extra {
        if applied >= 20 {
            break;
        }
        let lower = k.trim().to_ascii_lowercase();
        if !ALLOWED_EXTRA_HEADERS.contains(&lower.as_str()) {
            continue;
        }
        let clean_v = v.trim();
        if clean_v.is_empty()
            || clean_v.len() > 2048
            || clean_v.contains('\r')
            || clean_v.contains('\n')
        {
            continue;
        }
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(lower.as_bytes()),
            HeaderValue::from_str(clean_v),
        ) {
            headers.insert(name, val);
            applied += 1;
        }
    }
}

/// Strip sensitive auth headers before persisting a checkpoint to disk.
pub(crate) fn strip_sensitive_headers(extra: &HashMap<String, String>) -> HashMap<String, String> {
    extra
        .iter()
        .filter(|(k, _)| {
            let low = k.trim().to_ascii_lowercase();
            low != "authorization"
                && low != "cookie"
                && ALLOWED_EXTRA_HEADERS.contains(&low.as_str())
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// Build an HTTP/1.1-only reqwest client so each concurrent worker opens a real independent TCP/TLS connection.
/// Using HTTP/2 would multiplex all range requests onto a single TCP stream, defeating mainland China speedup.
pub fn build_http_client(cfg: &AppConfig) -> Result<Client, String> {
    build_http_client_inner(cfg, true, true)
}

/// Build an HTTP/1.1 client with automatic redirects disabled so HLS/DASH sub-resources validate
/// every redirect hop against SSRF rules and strip cross-origin/cross-site credentials per hop.
pub(super) fn build_media_http_client(cfg: &AppConfig) -> Result<Client, String> {
    build_http_client_inner(cfg, true, false)
}

/// Build an HTTP/2-capable client with automatic redirects disabled for HLS/DASH fallback.
pub(super) fn build_media_http2_client(cfg: &AppConfig) -> Result<Client, String> {
    build_http_client_inner(cfg, false, false)
}

fn origin_ref(raw: &str, target: &str) -> Option<String> {
    let r = Url::parse(raw).ok()?;
    if !matches!(r.scheme(), "http" | "https")
        || (r.scheme() == "https" && !target.starts_with("https://"))
    {
        return None;
    }
    Some(format!("{}/", r.origin().ascii_serialization()))
}

// The caller validates the first URL. Never replay credentials after a redirect.
pub(super) async fn send_file(
    client: &Client,
    raw: &str,
    mut headers: HeaderMap,
    public_only: bool,
) -> Result<Response, reqwest::Error> {
    let mut current = raw.to_owned();
    for hop in 0.. {
        if hop > 0 {
            super::flow::wait(&current, public_only).await;
        }
        let resp = client.get(&current).headers(headers.clone()).send().await?;
        if !matches!(resp.status().as_u16(), 301 | 302 | 303 | 307 | 308) || hop >= 10 {
            return Ok(resp);
        }
        let Some(next) = resp
            .headers()
            .get(LOCATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| resp.url().join(v).ok())
        else {
            return Ok(resp);
        };
        if !matches!(next.scheme(), "http" | "https")
            || !next.username().is_empty()
            || next.password().is_some()
            || (public_only && !crate::security::public_url(next.as_str()))
        {
            return Ok(resp);
        }
        for name in [
            "cookie",
            "authorization",
            "proxy-authorization",
            "referer",
            "origin",
        ] {
            headers.remove(name);
        }
        current = next.into();
    }
    unreachable!()
}

fn build_http_client_inner(
    cfg: &AppConfig,
    http1_only: bool,
    follow_redirects: bool,
) -> Result<Client, String> {
    // Only share direct pools with identical DNS, redirect and protocol policies.
    let proxy = if cfg.public_only {
        None
    } else {
        resolve_proxy_url(cfg)
    };
    type Pool = std::sync::Mutex<HashMap<(bool, bool, bool), Client>>;
    static DIRECT: std::sync::OnceLock<Pool> = std::sync::OnceLock::new();
    let pool = DIRECT.get_or_init(Default::default);
    let key = (cfg.public_only, http1_only, follow_redirects);
    if proxy.is_none() {
        if let Some(c) = crate::security::lock_or_recover(pool).get(&key) {
            return Ok(c.clone());
        }
    }
    let mut builder = Client::builder()
        .pool_max_idle_per_host(super::budget::limit().min(32))
        .pool_idle_timeout(std::time::Duration::from_secs(20))
        .tcp_nodelay(true)
        .referer(false)
        .redirect(if follow_redirects && cfg.public_only {
            reqwest::redirect::Policy::custom(|a| {
                if a.previous().len() < 10 && crate::security::public_url(a.url().as_str()) {
                    a.follow()
                } else {
                    a.stop()
                }
            })
        } else if follow_redirects {
            reqwest::redirect::Policy::limited(10)
        } else {
            reqwest::redirect::Policy::none()
        });

    if http1_only {
        builder = builder.http1_only();
    } else {
        builder = builder
            .http2_adaptive_window(true)
            .http2_initial_stream_window_size(Some(2 * 1024 * 1024))
            .http2_initial_connection_window_size(Some(8 * 1024 * 1024))
            .http2_max_frame_size(Some(64 * 1024));
    }

    if cfg.public_only {
        builder = builder
            .no_proxy()
            .dns_resolver(std::sync::Arc::new(super::dns::SmartDnsResolver::new(true)));
    } else if let Some(proxy_url) = &proxy {
        let proxy = Proxy::all(proxy_url.as_str())
            .map_err(|e| format!("无效代理地址 ({}): {}", proxy_url, e))?;
        builder = builder.proxy(proxy);
    } else {
        builder = builder
            .no_proxy()
            .dns_resolver(std::sync::Arc::new(super::dns::SmartDnsResolver::new(false)));
    }

    let c = builder
        .build()
        .map_err(|e| format!("初始化 HTTP 客户端失败: {}", e))?;
    if proxy.is_none() {
        crate::security::lock_or_recover(pool).insert(key, c.clone());
    }
    Ok(c)
}

pub(super) const MAX_MEDIA_MANIFEST_BYTES: usize = 8 * 1024 * 1024; // 8 MiB
pub(super) const MAX_HLS_KEY_BYTES: usize = 1024; // 1 KiB (AES-128 key is 16 bytes)
pub(super) const MAX_MEDIA_SEGMENT_BYTES: usize = 256 * 1024 * 1024; // 256 MiB per segment
pub(super) const MAX_MEDIA_SEGMENTS: usize = 20_000;

/// Build request headers for a media URL (`target_url`) scoped to `manifest_url`:
/// - `Authorization` only sent on exact Same-Origin
/// - `Cookie` only sent on same origin and path (no HTTPS -> HTTP downgrade)
/// - Anti-hotlink headers (`User-Agent`, `Referer`, whitelisted extra headers) preserved
pub(super) fn build_scoped_media_headers(
    manifest_url: &str,
    target_url: &str,
    ua: &str,
    referer: Option<&str>,
    cookie: Option<&str>,
    extra: &HashMap<String, String>,
    byte_range: Option<(u64, u64)>,
) -> HeaderMap {
    let (scoped_cookie, scoped_extra) =
        scope_media_credentials(manifest_url, target_url, cookie, extra);
    let mut headers = HeaderMap::new();
    apply_safe_extra_headers(&mut headers, &scoped_extra);
    if let Ok(v) = HeaderValue::from_str(ua) {
        headers.insert(USER_AGENT, v);
    }
    if let Some(r) = referer.and_then(|v| origin_ref(v, target_url)) {
        if let Ok(v) = HeaderValue::from_str(r.trim()) {
            headers.insert(REFERER, v);
        }
    }
    if let Some(c) = scoped_cookie.filter(|s| !s.trim().is_empty()) {
        if let Ok(v) = HeaderValue::from_str(c.trim()) {
            headers.insert(COOKIE, v);
        }
    }
    if let Some((start, end)) = byte_range {
        if let Ok(v) = HeaderValue::from_str(&format!("bytes={}-{}", start, end)) {
            headers.insert(RANGE, v);
        }
    }
    headers
}

/// Stream a response body up to `max_bytes` within `timeout_secs` to prevent unbounded OOM DoS.
pub(super) async fn read_bounded_bytes(
    mut resp: Response,
    max_bytes: usize,
    timeout_secs: u64,
    label: &str,
) -> Result<Vec<u8>, String> {
    if let Some(cl) = resp.content_length() {
        if cl > max_bytes as u64 {
            return Err(format!(
                "{} 体积 ({} B) 超过安全上限 ({} B)，已拒绝下载",
                label, cl, max_bytes
            ));
        }
    }
    let cap = resp
        .content_length()
        .map(|n| (n as usize).min(max_bytes).min(4 * 1024 * 1024))
        .unwrap_or(8 * 1024);
    let read_fut = async move {
        let mut buf = Vec::with_capacity(cap);
        while let Some(chunk) = resp.chunk().await.map_err(|e| format_error_chain(&e))? {
            if buf.len().saturating_add(chunk.len()) > max_bytes {
                return Err(format!(
                    "{} 响应体超过安全上限 ({} B)，已中止读取",
                    label, max_bytes
                ));
            }
            buf.extend_from_slice(&chunk);
        }
        Ok::<Vec<u8>, String>(buf)
    };
    tokio::time::timeout(Duration::from_secs(timeout_secs), read_fut)
        .await
        .map_err(|_| format!("读取{}超时 ({}s)", label, timeout_secs))?
}

/// Send an HTTP GET for an HLS/DASH resource with manual redirect handling (up to 5 hops):
/// validates SSRF (including DNS resolution when not behind an HTTP proxy) and re-scopes
/// `Cookie` & `Authorization` headers on EVERY hop.
#[allow(clippy::too_many_arguments)]
pub(super) async fn send_media_request_safe(
    client: &Client,
    using_proxy: bool,
    public_only: bool,
    manifest_url: &str,
    target_url: &str,
    ua: &str,
    referer: Option<&str>,
    cookie: Option<&str>,
    extra: &HashMap<String, String>,
    byte_range: Option<(u64, u64)>,
    timeout_secs: u64,
) -> Result<(Response, String), String> {
    const MAX_REDIRECTS: usize = 5;
    let mut current_url = target_url.to_string();

    for hop in 0..=MAX_REDIRECTS {
        if public_only && !crate::security::public_url(&current_url) {
            return Err("仅允许访问公网下载地址".into());
        }
        validate_media_subresource_url_async(manifest_url, &current_url, using_proxy).await?;
        let mut headers = build_scoped_media_headers(
            manifest_url,
            &current_url,
            ua,
            referer,
            cookie,
            extra,
            byte_range,
        );
        if hop > 0 {
            headers.remove(COOKIE);
            headers.remove("authorization");
            headers.remove(REFERER);
        }
        let resp = tokio::time::timeout(
            Duration::from_secs(timeout_secs),
            client.get(&current_url).headers(headers).send(),
        )
        .await
        .map_err(|_| format!("请求超时 ({}s)", timeout_secs))?
        .map_err(|e| format_error_chain(&e))?;

        if resp.status().is_redirection() {
            if hop >= MAX_REDIRECTS {
                return Err("重定向次数超过安全上限 (5 次)".to_string());
            }
            let loc = resp
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| format!("重定向响应 ({}) 缺少 Location 头", resp.status()))?;
            let base = Url::parse(&current_url).map_err(|e| format!("无效 URL: {}", e))?;
            let next = base
                .join(loc.trim())
                .map_err(|e| format!("无效重定向目标 ({}): {}", loc, e))?;
            current_url = next.to_string();
            continue;
        }

        return Ok((resp, current_url));
    }

    Err("重定向次数超过安全上限".to_string())
}

/// Fetch a bounded HLS/DASH payload (manifest, key, init segment) with SSRF/credential guards
/// and automatic HTTP/2 fallback when the remote rejects HTTP/1.1.
#[allow(clippy::too_many_arguments)]
pub(super) async fn fetch_media_bytes_safe(
    client: &mut Client,
    cfg: &AppConfig,
    manifest_url: &str,
    target_url: &str,
    ua: &str,
    referer: Option<&str>,
    cookie: Option<&str>,
    extra: &HashMap<String, String>,
    byte_range: Option<(u64, u64)>,
    timeout_secs: u64,
    max_bytes: usize,
    label: &str,
) -> Result<(Vec<u8>, String, String), String> {
    let using_proxy = resolve_proxy_url(cfg).is_some();
    super::flow::wait(target_url, cfg.public_only).await;
    let _slot = super::budget::permit().await;
    let attempt = |c: Client| {
        let m_url = manifest_url.to_string();
        let t_url = target_url.to_string();
        let ua_s = ua.to_string();
        let ref_s = referer.map(|s| s.to_string());
        let ck_s = cookie.map(|s| s.to_string());
        let ex = extra.clone();
        let lbl = label.to_string();
        async move {
            let (resp, final_url) = send_media_request_safe(
                &c,
                using_proxy,
                cfg.public_only,
                &m_url,
                &t_url,
                &ua_s,
                ref_s.as_deref(),
                ck_s.as_deref(),
                &ex,
                byte_range,
                timeout_secs,
            )
            .await?;
            let status = resp.status();
            if matches!(resp.status().as_u16(), 429 | 503) {
                super::flow::defer(&resp, cfg.public_only, 0);
            }
            let proto = version_label(resp.version());
            if !status.is_success() {
                return Err(format!("HTTP {}", status.as_u16()));
            }
            if let Some((rs, re)) = byte_range {
                if status != StatusCode::PARTIAL_CONTENT {
                    return Err(format!(
                        "服务器不支持分段读取（返回 HTTP {}）",
                        status.as_u16()
                    ));
                }
                if let Some(cr) = resp.headers().get(CONTENT_RANGE).and_then(|v| v.to_str().ok()) {
                    match parse_content_range_bounds(Some(cr)) {
                        Some((got_s, got_e, _)) if got_s == rs && got_e == re => {}
                        _ => return Err("服务器返回的分段偏移与请求不一致".to_string()),
                    }
                }
            }
            let body = read_bounded_bytes(resp, max_bytes, timeout_secs.max(15), &lbl).await?;
            if let Some((rs, re)) = byte_range {
                let expected_len = re.saturating_sub(rs).saturating_add(1);
                if body.len() as u64 != expected_len {
                    return Err("服务器返回的分段长度与预期不一致".to_string());
                }
            }
            Ok((body, final_url, proto))
        }
    };

    match attempt(client.clone()).await {
        Ok(v) => Ok(v),
        Err(err1) => {
            // Never fallback to H2 if the request was intentionally blocked by our security/size/range guard
            if err1.starts_with("安全拦截")
                || err1.contains("超过安全上限")
                || err1.contains("分段偏移")
                || err1.contains("分段长度")
                || err1.contains("不支持分段读取")
            {
                return Err(err1);
            }
            let should_try_h2 = err1.contains("HTTP 426")
                || err1.contains("HTTP 505")
                || err1.contains("HTTP 400")
                || err1.contains("HTTP 403")
                || is_http2_fallback_error(&err1);
            if should_try_h2 {
                if let Ok(h2) = build_media_http2_client(cfg) {
                    if let Ok(v) = attempt(h2.clone()).await {
                        *client = h2;
                        return Ok(v);
                    }
                }
            }
            Err(err1)
        }
    }
}

pub(super) fn version_label(v: reqwest::Version) -> String {
    match v {
        reqwest::Version::HTTP_09 => "HTTP/0.9".to_string(),
        reqwest::Version::HTTP_10 => "HTTP/1.0".to_string(),
        reqwest::Version::HTTP_11 => "HTTP/1.1".to_string(),
        reqwest::Version::HTTP_2 => "HTTP/2".to_string(),
        reqwest::Version::HTTP_3 => "HTTP/3".to_string(),
        _ => "HTTP".to_string(),
    }
}

pub(super) fn is_http2_fallback_error(detail: &str) -> bool {
    let low = detail.to_ascii_lowercase();
    low.contains("http2")
        || low.contains("http/2")
        || low.contains("h2")
        || low.contains("alpn")
        || low.contains("upgrade required")
        || low.contains("invalid http version")
        || low.contains("protocol error")
}

pub struct ReplacementCheck<'a> {
    pub expected_size: Option<u64>,
    pub expected_etag: Option<&'a str>,
    pub expected_last_modified: Option<&'a str>,
    pub has_sha256: bool,
    pub downloaded: u64,
    pub temp_path: &'a Path,
    pub segments: &'a [SegmentView],
}

#[derive(Debug, Clone)]
pub struct ReplacementProbeResult {
    pub final_url: String,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

const REPLACEMENT_SAMPLE_BYTES: u64 = 4096;

fn is_strong_etag(v: &str) -> bool {
    let t = v.trim();
    t.len() >= 2 && t.starts_with('"') && t.ends_with('"')
}

fn is_valid_last_modified(v: &str) -> bool {
    httpdate::parse_http_date(v.trim()).is_ok()
}

fn collect_local_samples(
    temp_path: &Path,
    segments: &[SegmentView],
    total_size: Option<u64>,
) -> Result<Vec<(u64, Vec<u8>)>, String> {
    let mut file = File::open(temp_path).map_err(|e| format!("无法打开断点缓存文件: {}", e))?;
    let file_len = file
        .metadata()
        .map_err(|e| format!("读取断点缓存大小失败: {}", e))?
        .len();
    let cap = total_size.unwrap_or(u64::MAX).min(file_len);

    let mut intervals: Vec<(u64, u64)> = segments
        .iter()
        .filter(|s| s.done > 0)
        .filter_map(|s| {
            let start = s.start;
            let end = s.start.saturating_add(s.done).min(cap);
            (start < end).then_some((start, end))
        })
        .collect();
    if intervals.is_empty() {
        return Ok(Vec::new());
    }
    intervals.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(intervals.len());
    for (s, e) in intervals {
        if let Some(last) = merged.last_mut() {
            if s <= last.1 {
                last.1 = last.1.max(e);
                continue;
            }
        }
        merged.push((s, e));
    }

    let mut windows: Vec<(u64, u64)> = Vec::new();
    let push_unique = |list: &mut Vec<(u64, u64)>, w: (u64, u64)| {
        if w.0 < w.1 && !list.iter().any(|existing| w.0 < existing.1 && existing.0 < w.1) {
            list.push(w);
        }
    };

    // 1. Head of earliest downloaded interval
    let first = merged[0];
    push_unique(
        &mut windows,
        (first.0, first.0.saturating_add(REPLACEMENT_SAMPLE_BYTES).min(first.1)),
    );

    // 2. Tail of latest downloaded interval
    let last = *merged.last().unwrap();
    push_unique(
        &mut windows,
        (last.1.saturating_sub(REPLACEMENT_SAMPLE_BYTES).max(last.0), last.1),
    );

    // 3. Middle of total downloaded bytes
    let total_dl: u64 = merged.iter().map(|(s, e)| e - s).sum();
    let target = total_dl / 2;
    let mut acc = 0u64;
    for &(s, e) in &merged {
        let len = e - s;
        if acc + len > target {
            let center = s + (target - acc);
            let half = REPLACEMENT_SAMPLE_BYTES / 2;
            let ws = center.saturating_sub(half).max(s);
            let we = ws.saturating_add(REPLACEMENT_SAMPLE_BYTES).min(e);
            push_unique(&mut windows, (ws, we));
            break;
        }
        acc += len;
    }

    let mut samples = Vec::with_capacity(windows.len());
    for (ws, we) in windows {
        let len = (we - ws) as usize;
        let mut buf = vec![0u8; len];
        file.seek(SeekFrom::Start(ws))
            .map_err(|e| format!("定位断点缓存失败: {}", e))?;
        file.read_exact(&mut buf)
            .map_err(|e| format!("读取断点缓存校验样本失败: {}", e))?;
        samples.push((ws, buf));
    }
    Ok(samples)
}

async fn send_replacement_probe_request(
    client: &mut Client,
    cfg: &AppConfig,
    url: &str,
    headers: &HeaderMap,
) -> Result<Response, String> {
    let mut resp = match tokio::time::timeout(
        Duration::from_secs(12),
        send_file(client, url, headers.clone(), cfg.public_only),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            let detail = format_error_chain(&e);
            if is_http2_fallback_error(&detail) {
                let h2_client = build_media_http2_client(cfg)?;
                let r = tokio::time::timeout(
                    Duration::from_secs(12),
                    send_file(&h2_client, url, headers.clone(), cfg.public_only),
                )
                .await
                .map_err(|_| "探测新链接超时 (12s)".to_string())?
                .map_err(|e2| format!("无法连接新链接: {}", format_error_chain(&e2)))?;
                *client = h2_client;
                r
            } else {
                return Err(format!("无法连接新链接: {}", detail));
            }
        }
        Err(_) => return Err("探测新链接超时 (12s)".to_string()),
    };

    if matches!(
        resp.status(),
        StatusCode::UPGRADE_REQUIRED
            | StatusCode::HTTP_VERSION_NOT_SUPPORTED
            | StatusCode::BAD_REQUEST
    ) || (resp.status() == StatusCode::FORBIDDEN && !is_presigned_url_expired(url))
    {
        if let Ok(h2_client) = build_media_http2_client(cfg) {
            if let Ok(Ok(r2)) = tokio::time::timeout(
                Duration::from_secs(12),
                send_file(&h2_client, url, headers.clone(), cfg.public_only),
            )
            .await
            {
                if r2.status().is_success() {
                    *client = h2_client;
                    resp = r2;
                }
            }
        }
    }
    Ok(resp)
}

/// Probe a replacement URL (e.g. fresh itch.io R2 / GitHub signed URL) to verify total file size,
/// reliable version validators (strong ETag or consistent Last-Modified), Range support, and
/// multi-point byte equality against already-downloaded bytes in `temp_path`.
pub async fn probe_replacement_url(
    cfg: &AppConfig,
    url: &str,
    ua: Option<&str>,
    referer: Option<&str>,
    cookie: Option<&str>,
    extra_headers: &HashMap<String, String>,
    check: &ReplacementCheck<'_>,
) -> Result<ReplacementProbeResult, String> {
    if cfg.public_only && !crate::security::public_url(url) {
        return Err("仅允许访问公网下载地址".into());
    }
    let has_downloaded = check.downloaded > 0 || check.segments.iter().any(|s| s.done > 0);
    let samples = if has_downloaded {
        let collected = collect_local_samples(check.temp_path, check.segments, check.expected_size)?;
        if collected.is_empty() {
            return Err("本地断点缓存无可校验内容，为防止损坏已拒绝换链，请重新下载".into());
        }
        collected
    } else {
        Vec::new()
    };

    let mut client = build_media_http_client(cfg)?;
    let mut base_headers = HeaderMap::new();
    apply_safe_extra_headers(&mut base_headers, extra_headers);
    let effective_ua = ua
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&cfg.default_user_agent);
    if let Ok(v) = HeaderValue::from_str(effective_ua) {
        base_headers.insert(USER_AGENT, v);
    }
    if let Some(r) = referer.and_then(|v| origin_ref(v, url)) {
        if let Ok(v) = HeaderValue::from_str(r.trim()) {
            base_headers.insert(REFERER, v);
        }
    }
    if let Some(c) = cookie.filter(|s| !s.trim().is_empty()) {
        if let Ok(v) = HeaderValue::from_str(c.trim()) {
            base_headers.insert(COOKIE, v);
        }
    }
    base_headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));

    let (first_start, first_end_incl) = if let Some((s, bytes)) = samples.first() {
        (*s, s.saturating_add(bytes.len() as u64).saturating_sub(1))
    } else {
        (0, 0)
    };
    let mut headers = base_headers.clone();
    headers.insert(
        RANGE,
        HeaderValue::from_str(&format!("bytes={}-{}", first_start, first_end_incl))
            .map_err(|_| "无效的校验 Range 范围".to_string())?,
    );

    let resp = send_replacement_probe_request(&mut client, cfg, url, &headers).await?;
    if !resp.status().is_success() {
        return Err(format!("新链接返回 HTTP 错误 {}", resp.status()));
    }
    if has_downloaded && super::flow::html(&resp) {
        return Err("新链接返回了网页内容，请先登录或重新获取下载链接".into());
    }

    let bounds = parse_content_range_bounds(
        resp.headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok()),
    );
    let remote_total = bounds
        .map(|(_, _, t)| t)
        .or_else(|| parse_total_from_content_range(
            resp.headers()
                .get(CONTENT_RANGE)
                .and_then(|v| v.to_str().ok()),
        ))
        .or_else(|| {
            if resp.status() == StatusCode::OK {
                resp.content_length()
            } else {
                None
            }
        });

    if let Some(exp) = check.expected_size {
        let Some(got) = remote_total else {
            return Err("新链接未返回文件总大小，无法确认与原任务一致，已拒绝换链".into());
        };
        if exp != got {
            return Err(format!(
                "新链接文件大小（{} B）与原任务（{} B）不一致，为防止文件损坏已拒绝换链",
                got, exp
            ));
        }
    }

    if has_downloaded {
        if resp.status() != StatusCode::PARTIAL_CONTENT {
            return Err("新链接不支持断点分段续传（Range），无法换链续传".into());
        }
        match bounds {
            Some((gs, ge, _)) if gs == first_start && ge == first_end_incl => {}
            _ => {
                return Err("新链接返回的分段偏移与校验请求不一致，已拒绝换链".into());
            }
        }
    }

    let resp_etag = resp
        .headers()
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let resp_last_mod = resp
        .headers()
        .get(LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    if let (Some(old), Some(new)) = (check.expected_etag, resp_etag.as_deref()) {
        if old.trim() != new {
            return Err("新链接的 ETag 与原任务不一致，为防止拼接错误内容已拒绝换链".into());
        }
    }
    if let (Some(old), Some(new)) = (check.expected_last_modified, resp_last_mod.as_deref()) {
        if old.trim() != new {
            return Err(
                "新链接的 Last-Modified 与原任务不一致，为防止拼接错误内容已拒绝换链".into(),
            );
        }
    }

    if has_downloaded && !check.has_sha256 {
        let old_strong_etag = check
            .expected_etag
            .filter(|v| is_strong_etag(v))
            .map(str::trim);
        let new_strong_etag = resp_etag
            .as_deref()
            .filter(|v| is_strong_etag(v))
            .map(str::trim);
        let old_valid_lm = check
            .expected_last_modified
            .filter(|v| is_valid_last_modified(v))
            .map(str::trim);
        let new_valid_lm = resp_last_mod
            .as_deref()
            .filter(|v| is_valid_last_modified(v))
            .map(str::trim);

        if old_strong_etag.is_some() && new_strong_etag.is_none() {
            return Err(
                "新链接缺少可靠的强 ETag 版本标识，无法确认与原文件一致，已拒绝换链".into(),
            );
        }
        let reliable_match = (old_strong_etag.is_some() && old_strong_etag == new_strong_etag)
            || (old_strong_etag.is_none()
                && old_valid_lm.is_some()
                && old_valid_lm == new_valid_lm);
        if !reliable_match {
            return Err("服务器未提供可靠的文件版本标识（强 ETag 或一致的 Last-Modified），为防止同长度不同内容文件被错误拼接，已拒绝换链，请重新下载".into());
        }
    }

    let final_url = resp.url().to_string();

    if has_downloaded {
        let first_body = read_bounded_bytes(
            resp,
            samples[0].1.len().saturating_add(64),
            12,
            "换链校验样本",
        )
        .await?;
        if first_body != samples[0].1 {
            return Err(
                "新链接文件内容与本地已下载断点缓存不一致，为防止文件损坏已拒绝换链".into(),
            );
        }

        for (s_start, expected_bytes) in &samples[1..] {
            let s_end_incl = s_start
                .saturating_add(expected_bytes.len() as u64)
                .saturating_sub(1);
            let mut sh = base_headers.clone();
            sh.insert(
                RANGE,
                HeaderValue::from_str(&format!("bytes={}-{}", s_start, s_end_incl))
                    .map_err(|_| "无效的校验 Range 范围".to_string())?,
            );
            let s_resp = send_replacement_probe_request(&mut client, cfg, &final_url, &sh).await?;
            if s_resp.status() != StatusCode::PARTIAL_CONTENT {
                return Err("新链接在分段校验时不支持断点续传，已拒绝换链".into());
            }
            if super::flow::html(&s_resp) {
                return Err("新链接返回了网页内容，已拒绝换链".into());
            }
            match parse_content_range_bounds(
                s_resp
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok()),
            ) {
                Some((gs, ge, gt))
                    if gs == *s_start
                        && ge == s_end_incl
                        && check.expected_size.is_none_or(|exp| exp == gt) => {}
                _ => {
                    return Err("新链接分段校验偏移或总大小异常，已拒绝换链".into());
                }
            }
            let s_etag = s_resp
                .headers()
                .get(ETAG)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.trim());
            let s_lm = s_resp
                .headers()
                .get(LAST_MODIFIED)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.trim());
            if let (Some(a), Some(b)) = (resp_etag.as_deref(), s_etag) {
                if a != b {
                    return Err("新链接在校验过程中 ETag 发生变化，已拒绝换链".into());
                }
            }
            if let (Some(a), Some(b)) = (resp_last_mod.as_deref(), s_lm) {
                if a != b {
                    return Err("新链接在校验过程中 Last-Modified 发生变化，已拒绝换链".into());
                }
            }
            let body = read_bounded_bytes(
                s_resp,
                expected_bytes.len().saturating_add(64),
                12,
                "换链校验样本",
            )
            .await?;
            if body != *expected_bytes {
                return Err(
                    "新链接文件内容与本地已下载断点缓存不一致，为防止文件损坏已拒绝换链".into(),
                );
            }
        }
    }

    Ok(ReplacementProbeResult {
        final_url,
        etag: resp_etag,
        last_modified: resp_last_mod,
    })
}

pub(super) fn parse_content_range_bounds(header: Option<&str>) -> Option<(u64, u64, u64)> {
    parse_file_range(header, None)
}

pub(super) fn parse_file_range(
    header: Option<&str>,
    known_total: Option<u64>,
) -> Option<(u64, u64, u64)> {
    let h = header?.trim();
    let rest = if h.get(..6)?.eq_ignore_ascii_case("bytes ") {
        &h[6..]
    } else {
        return None;
    };
    let (range_part, total_str) = rest.split_once('/')?;
    let (start_str, end_str) = range_part.trim().split_once('-')?;
    let start = start_str.trim().parse::<u64>().ok()?;
    let end = end_str.trim().parse::<u64>().ok()?;
    let total = match total_str.trim() {
        "*" => known_total?,
        n => n.parse::<u64>().ok()?,
    };
    if start > end || end >= total {
        return None;
    }
    Some((start, end, total))
}

pub(super) fn parse_total_from_content_range(header: Option<&str>) -> Option<u64> {
    let h = header?;
    // Format: "bytes 0-0/2755957777"
    let (_, total_str) = h.rsplit_once('/')?;
    total_str.trim().parse::<u64>().ok()
}

pub fn should_use_browser_handover(
    browser_handover: bool,
    handover_max_bytes: u64,
    file_size: Option<u64>,
) -> bool {
    if !browser_handover {
        return false;
    }
    if handover_max_bytes == 0 {
        return true;
    }
    match file_size {
        Some(sz) => sz <= handover_max_bytes,
        None => true,
    }
}

pub fn is_presigned_url_expired(url: &str) -> bool {
    parse_presigned_url_expiry(url)
        .map(|exp| Instant::now() >= exp)
        .unwrap_or(false)
}

/// Probe permanent `original_url` (e.g. GitHub release link) to obtain a freshly signed 302 CDN URL.
pub(super) async fn refresh_redirected_url(
    client: &Client,
    original_url: &str,
    public_only: bool,
    ua: &str,
    referer: Option<&str>,
    cookie: Option<&str>,
) -> Option<String> {
    if public_only && !crate::security::public_url(original_url) {
        return None;
    }
    let mut headers = HeaderMap::new();
    if let Ok(v) = HeaderValue::from_str(ua) {
        headers.insert(USER_AGENT, v);
    }
    if let Some(r) = referer.and_then(|v| origin_ref(v, original_url)) {
        if let Ok(v) = HeaderValue::from_str(r.trim()) {
            headers.insert(REFERER, v);
        }
    }
    if let Some(c) = cookie.filter(|s| !s.trim().is_empty()) {
        if let Ok(v) = HeaderValue::from_str(c.trim()) {
            headers.insert(COOKIE, v);
        }
    }
    headers.insert(RANGE, HeaderValue::from_static("bytes=0-0"));

    let resp = tokio::time::timeout(
        Duration::from_secs(10),
        send_file(client, original_url, headers, public_only),
    )
    .await
    .ok()?
    .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let refreshed = resp.url().to_string();
    if refreshed != original_url {
        Some(refreshed)
    } else {
        None
    }
}

/// Parse expiration Instant from common cloud pre-signed URLs:
/// - AWS S3 / Cloudflare R2 / MinIO: `X-Amz-Date=YYYYMMDDTHHMMSSZ` + `X-Amz-Expires=<secs>`
/// - Azure Blob SAS (GitHub release-assets): `se=YYYY-MM-DDTHH:MM:SSZ`
/// - S3v2 / Aliyun OSS / Qiniu: `Expires=<unix_ts>` or `e=<unix_ts>`
pub(super) fn parse_presigned_url_expiry(url: &str) -> Option<Instant> {
    let query = url.split('?').nth(1)?;
    let query = query.split('#').next().unwrap_or(query);

    let mut amz_date: Option<String> = None;
    let mut amz_expires: Option<u64> = None;
    let mut unix_expires: Option<u64> = None;
    let mut azure_se: Option<String> = None;

    for pair in query.split('&') {
        let (k, v) = pair.split_once('=')?;
        let key = k.to_ascii_lowercase();
        let val = percent_decode(v);
        match key.as_str() {
            "x-amz-date" => amz_date = Some(val),
            "x-amz-expires" => amz_expires = val.parse::<u64>().ok(),
            "expires" | "e" => {
                if let Ok(ts) = val.parse::<u64>() {
                    if ts > 1_600_000_000 {
                        unix_expires = Some(ts);
                    }
                }
            }
            "se" => azure_se = Some(val),
            _ => {}
        }
    }

    let expire_unix: u64 = if let (Some(d), Some(ttl)) = (amz_date, amz_expires) {
        parse_compact_iso8601_utc(&d)?.saturating_add(ttl)
    } else if let Some(se) = azure_se {
        parse_extended_iso8601_utc(&se)?
    } else if let Some(ts) = unix_expires {
        ts
    } else {
        return None;
    };

    let now_unix = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    let remaining = expire_unix.saturating_sub(now_unix);
    Some(Instant::now() + Duration::from_secs(remaining))
}

pub(super) fn parse_compact_iso8601_utc(s: &str) -> Option<u64> {
    // Format: YYYYMMDDTHHMMSSZ (16 chars)
    let b = s.as_bytes();
    if b.len() < 15 || b[8] != b'T' {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    let month: u32 = s[4..6].parse().ok()?;
    let day: u32 = s[6..8].parse().ok()?;
    let hour: u32 = s[9..11].parse().ok()?;
    let min: u32 = s[11..13].parse().ok()?;
    let sec: u32 = s[13..15].parse().ok()?;
    ymd_hms_to_unix(year, month, day, hour, min, sec)
}

pub(super) fn parse_extended_iso8601_utc(s: &str) -> Option<u64> {
    // Format: YYYY-MM-DDTHH:MM:SSZ (at least 19 chars)
    if s.len() < 19 {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    let month: u32 = s[5..7].parse().ok()?;
    let day: u32 = s[8..10].parse().ok()?;
    let hour: u32 = s[11..13].parse().ok()?;
    let min: u32 = s[14..16].parse().ok()?;
    let sec: u32 = s[17..19].parse().ok()?;
    ymd_hms_to_unix(year, month, day, hour, min, sec)
}

fn ymd_hms_to_unix(year: i64, month: u32, day: u32, hour: u32, min: u32, sec: u32) -> Option<u64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 59 {
        return None;
    }
    // Howard Hinnant's civil-from-days inverse algorithm (days since 1970-01-01)
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + (day as u64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + (doe as i64) - 719468;
    if days < 0 {
        return None;
    }
    Some((days as u64) * 86400 + (hour as u64) * 3600 + (min as u64) * 60 + (sec as u64))
}

pub(super) fn format_error_chain(err: &dyn std::error::Error) -> String {
    let mut parts = vec![err.to_string()];
    let mut cur = err.source();
    while let Some(src) = cur {
        let s = src.to_string();
        if !parts.last().map(|p| p == &s).unwrap_or(false) {
            parts.push(s);
        }
        cur = src.source();
    }
    parts.join(" -> ")
}
