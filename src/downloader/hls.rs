use super::client::{
    build_media_http_client, fetch_media_bytes_safe, read_bounded_bytes, send_media_request_safe,
    should_use_browser_handover, MAX_HLS_KEY_BYTES, MAX_MEDIA_MANIFEST_BYTES, MAX_MEDIA_SEGMENTS,
    MAX_MEDIA_SEGMENT_BYTES,
};
use super::storage::{
    append_log, check_disk_space, delete_checkpoint_disk, finalize_file, infer_filename_from_url,
    sanitize_filename, unique_target_path, weighted_speed,
};
use super::types::{
    ControlSignal, DownloadOutcome, DownloadRequest, ProgressSnapshot, ResumeCheckpoint,
    SegmentState, SegmentView, SpeedLimiter, TaskStatus,
};
use crate::config::{resolve_proxy_url, AppConfig};
use crate::security::{
    lock_or_recover, scope_media_credentials, validate_media_subresource_url_async,
    validate_media_subresource_url_sync,
};
use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
use reqwest::StatusCode;
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::watch;
use tokio::task::JoinSet;
use url::Url;

type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;

#[derive(Debug, Clone, Serialize)]
pub struct HlsVariant {
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_url: Option<String>,
    pub audio_options: Vec<serde_json::Value>,
    pub bandwidth: Option<u64>,
    pub resolution: Option<String>,
    pub frame_rate: Option<f64>,
    pub codecs: Option<String>,
    pub label: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct HlsInspectResult {
    pub is_master: bool,
    pub encrypted: bool,
    pub drm_protected: bool,
    pub is_fmp4: bool,
    pub total_duration_secs: f64,
    pub segment_count: usize,
    pub variants: Vec<HlsVariant>,
    pub suggested_ext: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HlsKeyMethod {
    None,
    Aes128 { uri: String, iv: Option<[u8; 16]> },
    UnsupportedDrm(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HlsInitMap {
    uri: String,
    byte_range: Option<(u64, u64)>,
    key: HlsKeyMethod,
}

#[derive(Debug, Clone)]
struct HlsMediaSegment {
    index: usize,
    sequence: u64,
    url: String,
    byte_range: Option<(u64, u64)>,
    key: HlsKeyMethod,
    init_map: Option<usize>,
    discontinuity_before: bool,
}

#[derive(Debug, Clone)]
enum ParsedPlaylist {
    Master {
        variants: Vec<HlsVariant>,
    },
    Media {
        init_maps: Vec<HlsInitMap>,
        segments: Vec<HlsMediaSegment>,
        total_duration_secs: f64,
        encrypted: bool,
        drm_method: Option<String>,
        is_fmp4: bool,
    },
}

/// Returns true if URL clearly points to an HLS `.m3u8` playlist (ignoring query params/fragments).
pub fn is_hls_url(raw_url: &str) -> bool {
    if let Ok(parsed) = Url::parse(raw_url) {
        let low_path = parsed.path().to_ascii_lowercase();
        if low_path.ends_with(".m3u8") || low_path.ends_with(".m3u") {
            return true;
        }
    }
    let no_q = raw_url
        .split(['?', '#'])
        .next()
        .unwrap_or(raw_url)
        .to_ascii_lowercase();
    no_q.ends_with(".m3u8") || no_q.ends_with(".m3u")
}

fn parse_attribute_list(raw: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i] == b',' || bytes[i] == b' ' || bytes[i] == b'\t') {
            i += 1;
        }
        let key_start = i;
        while i < bytes.len() && bytes[i] != b'=' && bytes[i] != b',' {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            break;
        }
        let key = raw[key_start..i].trim().to_ascii_uppercase();
        i += 1; // skip '='
        let val = if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            let v_start = i;
            while i < bytes.len() && bytes[i] != b'"' {
                i += 1;
            }
            let s = raw[v_start..i].to_string();
            if i < bytes.len() && bytes[i] == b'"' {
                i += 1;
            }
            s
        } else {
            let v_start = i;
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            raw[v_start..i].trim().to_string()
        };
        if !key.is_empty() {
            map.insert(key, val);
        }
    }
    map
}

fn resolve_hls_url(
    manifest_anchor_url: &str,
    base_url: &str,
    relative: &str,
) -> Result<String, String> {
    let trimmed = relative.trim();
    let candidate = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        let base = Url::parse(base_url).map_err(|e| format!("无效基础 URL: {}", e))?;
        base.join(trimmed)
            .map(|u| u.to_string())
            .map_err(|e| format!("解析相对路径失败 ({}): {}", trimmed, e))?
    };
    validate_media_subresource_url_sync(manifest_anchor_url, &candidate)?;
    Ok(candidate)
}

fn parse_hex_iv(raw: &str) -> Option<[u8; 16]> {
    let clean = raw
        .trim()
        .strip_prefix("0x")
        .or_else(|| raw.trim().strip_prefix("0X"))
        .unwrap_or(raw.trim());
    if clean.is_empty() || clean.len() > 32 {
        return None;
    }
    let padded = format!("{:0>32}", clean);
    let mut out = [0u8; 16];
    for idx in 0..16 {
        out[idx] = u8::from_str_radix(&padded[idx * 2..idx * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn parse_map_byterange(raw: &str) -> Result<(u64, u64), String> {
    let parts: Vec<&str> = raw.trim().split('@').collect();
    if parts.is_empty() || parts.len() > 2 {
        return Err(format!("无效的 #EXT-X-MAP BYTERANGE: {}", raw));
    }
    let len = parts[0]
        .trim()
        .parse::<u64>()
        .map_err(|_| format!("无效的 #EXT-X-MAP BYTERANGE 长度: {}", raw))?;
    if len == 0 {
        return Err("#EXT-X-MAP BYTERANGE 长度必须大于 0".to_string());
    }
    // Per RFC 8216 §4.3.2.5, omitted offset on EXT-X-MAP defaults to 0 and must not advance media segment offsets.
    let offset = if parts.len() == 2 {
        parts[1]
            .trim()
            .parse::<u64>()
            .map_err(|_| format!("无效的 #EXT-X-MAP BYTERANGE 偏移: {}", raw))?
    } else {
        0
    };
    let end = offset
        .checked_add(len - 1)
        .ok_or_else(|| "#EXT-X-MAP BYTERANGE 范围溢出".to_string())?;
    Ok((offset, end))
}

fn parse_m3u8(
    manifest_anchor_url: &str,
    base_url: &str,
    text: &str,
) -> Result<ParsedPlaylist, String> {
    let clean_text = text.trim_start_matches('\u{feff}');
    if !clean_text.lines().any(|l| l.trim() == "#EXTM3U") {
        return Err("目标内容不是有效的 M3U8 清单（缺少 #EXTM3U 头）".to_string());
    }

    let lines: Vec<&str> = clean_text.lines().map(|l| l.trim()).collect();

    // 1. Check if Master Playlist (#EXT-X-STREAM-INF)
    if lines.iter().any(|l| l.starts_with("#EXT-X-STREAM-INF:")) {
        // First collect separate audio groups from `#EXT-X-MEDIA:TYPE=AUDIO,...`
        // Priority per group: DEFAULT=YES (2) > AUTOSELECT=YES (1) > first listed (0)
        let mut choices: HashMap<String, Vec<serde_json::Value>> = HashMap::new();
        let mut audio_groups: HashMap<String, (u8, String)> = HashMap::new();
        for line in &lines {
            if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA:") {
                let attrs = parse_attribute_list(rest);
                let media_type = attrs
                    .get("TYPE")
                    .map(|s| s.to_ascii_uppercase())
                    .unwrap_or_default();
                if media_type != "AUDIO" {
                    continue;
                }
                let Some(group_id) = attrs.get("GROUP-ID").filter(|s| !s.is_empty()) else {
                    continue;
                };
                let Some(uri_raw) = attrs.get("URI").filter(|s| !s.is_empty()) else {
                    continue;
                };
                if let Ok(resolved_audio) = resolve_hls_url(manifest_anchor_url, base_url, uri_raw)
                {
                    choices.entry(group_id.clone()).or_default().push(serde_json::json!({
                        "url": resolved_audio, "label": attrs.get("NAME").or_else(|| attrs.get("LANGUAGE")).unwrap_or(group_id)
                    }));
                    let is_default = attrs
                        .get("DEFAULT")
                        .map(|s| s.eq_ignore_ascii_case("YES"))
                        .unwrap_or(false);
                    let is_auto = attrs
                        .get("AUTOSELECT")
                        .map(|s| s.eq_ignore_ascii_case("YES"))
                        .unwrap_or(false);
                    let score = if is_default {
                        2
                    } else if is_auto {
                        1
                    } else {
                        0
                    };
                    let replace = audio_groups
                        .get(group_id)
                        .map(|(old_score, _)| score > *old_score)
                        .unwrap_or(true);
                    if replace {
                        audio_groups.insert(group_id.clone(), (score, resolved_audio));
                    }
                }
            }
        }

        let mut variants = Vec::new();
        let mut i = 0;
        while i < lines.len() {
            let line = lines[i];
            if let Some(rest) = line.strip_prefix("#EXT-X-STREAM-INF:") {
                let attrs = parse_attribute_list(rest);
                let bandwidth = attrs
                    .get("BANDWIDTH")
                    .or_else(|| attrs.get("AVERAGE-BANDWIDTH"))
                    .and_then(|v| v.parse::<u64>().ok());
                let resolution = attrs.get("RESOLUTION").cloned();
                let codecs = attrs.get("CODECS").cloned();
                let name = attrs.get("NAME").cloned();
                let audio_url = attrs
                    .get("AUDIO")
                    .and_then(|gid| audio_groups.get(gid))
                    .map(|(_, u)| u.clone());
                // Next non-empty non-comment line is the variant URI
                let mut j = i + 1;
                while j < lines.len() && (lines[j].is_empty() || lines[j].starts_with('#')) {
                    j += 1;
                }
                if j < lines.len() {
                    let resolved = resolve_hls_url(manifest_anchor_url, base_url, lines[j])?;
                    let bw_txt = bandwidth
                        .map(|b| format!("{:.1} Mbps", b as f64 / 1_000_000.0))
                        .unwrap_or_default();
                    let mut label = match (&resolution, &name, bw_txt.is_empty()) {
                        (Some(res), _, false) => format!("{} · {}", res, bw_txt),
                        (Some(res), _, true) => res.clone(),
                        (None, Some(n), false) => format!("{} · {}", n, bw_txt),
                        (None, Some(n), true) => n.clone(),
                        (None, None, false) => bw_txt,
                        (None, None, true) => format!("流 #{}", variants.len() + 1),
                    };
                    if audio_url.is_some() {
                        label.push_str(" · 合流 MP4");
                    }
                    variants.push(HlsVariant {
                        url: resolved,
                        audio_url,
                        audio_options: attrs
                            .get("AUDIO")
                            .and_then(|g| choices.get(g))
                            .cloned()
                            .unwrap_or_default(),
                        bandwidth,
                        resolution,
                        frame_rate: attrs.get("FRAME-RATE").and_then(|v| v.parse::<f64>().ok())
                            .filter(|n| n.is_finite() && *n > 0.0),
                        codecs,
                        label,
                    });
                    if variants.len() > 256 {
                        return Err("Master M3U8 变体数量超过安全上限 (256)".to_string());
                    }
                    i = j + 1;
                    continue;
                }
            }
            i += 1;
        }
        // Sort highest bandwidth first so default pick is always best quality
        variants.sort_by(|a, b| b.bandwidth.unwrap_or(0).cmp(&a.bandwidth.unwrap_or(0)));
        if variants.is_empty() {
            return Err("Master M3U8 清单中未找到可用的视频流地址".to_string());
        }
        return Ok(ParsedPlaylist::Master { variants });
    }

    // 2. Media Playlist
    let mut media_sequence: u64 = 0;
    let mut current_key = HlsKeyMethod::None;
    let mut init_maps: Vec<HlsInitMap> = Vec::new();
    let mut current_map_idx: Option<usize> = None;
    let mut pending_discontinuity = false;
    let mut next_duration: f64 = 0.0;
    let mut next_byte_range: Option<(u64, u64)> = None;
    let mut last_byte_range_end: u64 = 0;
    let mut segments = Vec::new();
    let mut total_duration = 0.0f64;
    let mut encrypted = false;
    let mut drm_method: Option<String> = None;

    for line in lines {
        if line.is_empty() {
            continue;
        }
        if line == "#EXT-X-DISCONTINUITY" {
            if !segments.is_empty() {
                pending_discontinuity = true;
            }
        } else if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            media_sequence = rest.trim().parse::<u64>().unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("#EXT-X-KEY:") {
            let attrs = parse_attribute_list(rest);
            let method = attrs
                .get("METHOD")
                .map(|s| s.to_ascii_uppercase())
                .unwrap_or_else(|| "NONE".to_string());
            match method.as_str() {
                "NONE" => current_key = HlsKeyMethod::None,
                "AES-128" => {
                    let uri_raw = attrs
                        .get("URI")
                        .ok_or_else(|| "HLS AES-128 缺少密钥 URI".to_string())?;
                    let uri = resolve_hls_url(manifest_anchor_url, base_url, uri_raw)?;
                    let iv = attrs.get("IV").and_then(|v| parse_hex_iv(v));
                    encrypted = true;
                    current_key = HlsKeyMethod::Aes128 { uri, iv };
                }
                other => {
                    encrypted = true;
                    drm_method = Some(other.to_string());
                    current_key = HlsKeyMethod::UnsupportedDrm(other.to_string());
                }
            }
        } else if let Some(rest) = line.strip_prefix("#EXT-X-MAP:") {
            let attrs = parse_attribute_list(rest);
            let uri_raw = attrs
                .get("URI")
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "HLS #EXT-X-MAP 缺少 URI 属性".to_string())?;
            let resolved = resolve_hls_url(manifest_anchor_url, base_url, uri_raw)?;
            let byte_range = match attrs.get("BYTERANGE") {
                Some(raw_br) if !raw_br.trim().is_empty() => Some(parse_map_byterange(raw_br)?),
                _ => None,
            };
            if matches!(current_key, HlsKeyMethod::Aes128 { iv: None, .. }) {
                return Err(
                    "加密的 HLS 初始化分片（#EXT-X-MAP）缺少显式 IV，无法安全解密".to_string(),
                );
            }
            let map = HlsInitMap {
                uri: resolved,
                byte_range,
                key: current_key.clone(),
            };
            let idx = if let Some(pos) = init_maps.iter().position(|m| m == &map) {
                pos
            } else {
                init_maps.push(map);
                init_maps.len() - 1
            };
            current_map_idx = Some(idx);
        } else if let Some(rest) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            let parts: Vec<&str> = rest.trim().split('@').collect();
            if let Ok(len) = parts[0].parse::<u64>() {
                let offset = if parts.len() > 1 {
                    parts[1].parse::<u64>().unwrap_or(last_byte_range_end)
                } else {
                    last_byte_range_end
                };
                if len > 0 {
                    let end = offset.saturating_add(len - 1);
                    last_byte_range_end = end.saturating_add(1);
                    next_byte_range = Some((offset, end));
                }
            }
        } else if let Some(rest) = line.strip_prefix("#EXTINF:") {
            let dur_str = rest.split(',').next().unwrap_or("0").trim();
            next_duration = dur_str.parse::<f64>().unwrap_or(0.0);
        } else if line.starts_with('#') {
            continue;
        } else {
            if segments.len() >= MAX_MEDIA_SEGMENTS {
                return Err(format!(
                    "M3U8 分片总数超过安全上限 ({} 片)，已拒绝解析",
                    MAX_MEDIA_SEGMENTS
                ));
            }
            let seg_url = resolve_hls_url(manifest_anchor_url, base_url, line)?;
            let idx = segments.len();
            let seq = media_sequence.saturating_add(idx as u64);
            total_duration += next_duration;
            segments.push(HlsMediaSegment {
                index: idx,
                sequence: seq,
                url: seg_url,
                byte_range: next_byte_range.take(),
                key: current_key.clone(),
                init_map: current_map_idx,
                discontinuity_before: std::mem::take(&mut pending_discontinuity),
            });
            next_duration = 0.0;
        }
    }

    if segments.is_empty() {
        return Err("M3U8 清单中未找到可下载的媒体分片".to_string());
    }

    let is_fmp4 = !init_maps.is_empty()
        || segments.iter().take(3).any(|s| {
            let p = Url::parse(&s.url)
                .map(|u| u.path().to_ascii_lowercase())
                .unwrap_or_default();
            p.ends_with(".m4s") || p.ends_with(".mp4") || p.ends_with(".m4v")
        });

    Ok(ParsedPlaylist::Media {
        init_maps,
        segments,
        total_duration_secs: total_duration,
        encrypted,
        drm_method,
        is_fmp4,
    })
}

fn decrypt_aes128_cbc(data: &[u8], key: &[u8; 16], iv: &[u8; 16]) -> Result<Vec<u8>, String> {
    if data.is_empty() || data.len() % 16 != 0 {
        return Err(format!(
            "AES-128 分片长度 ({} B) 不是 16 字节对齐，无法解密",
            data.len()
        ));
    }
    let mut buf = data.to_vec();
    let decrypted = Aes128CbcDec::new(key.into(), iv.into())
        .decrypt_padded_mut::<Pkcs7>(&mut buf)
        .map_err(|_| "AES-128 解密失败（密钥或填充不匹配）".to_string())?;
    Ok(decrypted.to_vec())
}

fn sequence_iv(seq: u64) -> [u8; 16] {
    let mut iv = [0u8; 16];
    iv[8..16].copy_from_slice(&seq.to_be_bytes());
    iv
}

/// Inspect an HLS `.m3u8` URL so the browser extension can display quality variants before downloading.
pub async fn inspect_hls_playlist(
    cfg: &AppConfig,
    url: &str,
    ua: Option<&str>,
    referer: Option<&str>,
    cookie: Option<&str>,
    extra_headers: &HashMap<String, String>,
) -> Result<HlsInspectResult, String> {
    let mut client = build_media_http_client(cfg)?;
    let effective_ua = ua
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&cfg.default_user_agent);
    let (bytes, final_url, _) = fetch_media_bytes_safe(
        &mut client,
        cfg,
        url,
        url,
        effective_ua,
        referer,
        cookie,
        extra_headers,
        None,
        12,
        MAX_MEDIA_MANIFEST_BYTES,
        "M3U8 清单",
    )
    .await?;
    let text = String::from_utf8_lossy(&bytes);
    match parse_m3u8(url, &final_url, &text)? {
        ParsedPlaylist::Master { variants } => Ok(HlsInspectResult {
            is_master: true,
            encrypted: false,
            drm_protected: false,
            is_fmp4: false,
            total_duration_secs: 0.0,
            segment_count: 0,
            variants,
            suggested_ext: "ts".to_string(),
        }),
        ParsedPlaylist::Media {
            segments,
            total_duration_secs,
            encrypted,
            drm_method,
            is_fmp4,
            ..
        } => Ok(HlsInspectResult {
            is_master: false,
            encrypted,
            drm_protected: drm_method.is_some(),
            is_fmp4,
            total_duration_secs,
            segment_count: segments.len(),
            variants: Vec::new(),
            suggested_ext: if is_fmp4 {
                "mp4".to_string()
            } else {
                "ts".to_string()
            },
        }),
    }
}

fn resolve_hls_output_name(req_filename: Option<&str>, url: &str, is_fmp4: bool) -> String {
    let target_ext = if is_fmp4 { "mp4" } else { "ts" };
    let base = req_filename
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| infer_filename_from_url(url));
    let safe = sanitize_filename(&base);
    let lower = safe.to_ascii_lowercase();
    if lower.ends_with(".m3u8") {
        let stem = &safe[..safe.len() - 5];
        format!(
            "{}.{}",
            if stem.is_empty() { "video" } else { stem },
            target_ext
        )
    } else if lower.ends_with(".m3u") {
        let stem = &safe[..safe.len() - 4];
        format!(
            "{}.{}",
            if stem.is_empty() { "video" } else { stem },
            target_ext
        )
    } else if lower.ends_with(".mp4") || lower.ends_with(".ts") || lower.ends_with(".mkv") {
        safe
    } else {
        format!("{}.{}", safe, target_ext)
    }
}

fn summarize_hls_segment_views(states: &[SegmentState]) -> Vec<SegmentView> {
    let n = states.len();
    if n == 0 {
        return Vec::new();
    }
    let buckets = n.min(64);
    let mut out = Vec::with_capacity(buckets);
    for b in 0..buckets {
        let lo = b * n / buckets;
        let hi = ((b + 1) * n / buckets).max(lo + 1).min(n);
        let slice = &states[lo..hi];
        let done_cnt = slice
            .iter()
            .filter(|s| **s == SegmentState::Finished)
            .count();
        let state = if done_cnt == slice.len() {
            SegmentState::Finished
        } else if slice.iter().any(|s| *s == SegmentState::Downloading) {
            SegmentState::Downloading
        } else if slice.iter().any(|s| *s == SegmentState::Connecting) {
            SegmentState::Connecting
        } else if slice.iter().any(|s| *s == SegmentState::Error) {
            SegmentState::Error
        } else {
            SegmentState::Pending
        };
        out.push(SegmentView {
            id: b,
            start: lo as u64,
            end: hi.saturating_sub(1) as u64,
            done: done_cnt as u64,
            state,
        });
    }
    out
}

/// Download an HLS `.m3u8` stream natively in pure Rust:
/// - Automatically resolves Master Playlists (picking highest bandwidth variant)
/// - Downloads segments concurrently over HTTP/1.1 (with automatic HTTP/2 fallback)
/// - Natively decrypts `METHOD=AES-128` (explicit or sequence IV)
/// - Losslessly assembles MPEG-TS (`.ts`) or fMP4 (`.mp4`) without external FFmpeg!
pub async fn run_hls_download(
    task_id: String,
    req: DownloadRequest,
    cfg: AppConfig,
    snapshot_lock: Arc<Mutex<ProgressSnapshot>>,
    ctrl_rx: watch::Receiver<ControlSignal>,
) -> Result<DownloadOutcome, String> {
    // Pre-check if Master Playlist specifies a separate `#EXT-X-MEDIA:TYPE=AUDIO` track;
    // if so, route directly to `dual::run_dual_av_download` (no recursion cycle!).
    if let Ok(info) = inspect_hls_playlist(
        &cfg,
        &req.url,
        req.user_agent.as_deref(),
        req.referer.as_deref(),
        req.cookie.as_deref(),
        &req.extra_headers,
    )
    .await
    {
        if info.is_master {
            if let Some(best) = info.variants.first() {
                if let Some(ref sep_audio) = best.audio_url {
                    let using_proxy = resolve_proxy_url(&cfg).is_some();
                    validate_media_subresource_url_async(&req.url, &best.url, using_proxy).await?;
                    validate_media_subresource_url_async(&req.url, sep_audio, using_proxy).await?;
                    append_log(&format!(
                        "[{}] HLS Master Playlist has separate audio track ({} + {}); routing to dual-track MP4 mux",
                        task_id, best.url, sep_audio
                    ));
                    let (v_ck, v_extra) = scope_media_credentials(
                        &req.url,
                        &best.url,
                        req.cookie.as_deref(),
                        &req.extra_headers,
                    );
                    let (a_ck, a_extra) =
                        scope_media_credentials(&req.url, sep_audio, v_ck, &v_extra);
                    let mut video_req = req.clone();
                    video_req.url = best.url.clone();
                    video_req.manifest_kind = Some(super::ManifestKind::Hls);
                    video_req.audio_url = None;
                    video_req.cookie = a_ck.map(|s| s.to_string());
                    video_req.extra_headers = a_extra;
                    return super::dual::run_dual_av_download(
                        task_id,
                        video_req,
                        sep_audio.clone(),
                        cfg,
                        snapshot_lock,
                        ctrl_rx,
                    )
                    .await;
                }
            }
        }
    }
    run_hls_single_track(task_id, req, cfg, snapshot_lock, ctrl_rx).await
}

/// Non-recursive single-track HLS download used both directly and by `dual.rs` when muxing separated HLS video + audio tracks.
pub(super) async fn run_hls_single_track(
    task_id: String,
    req: DownloadRequest,
    cfg: AppConfig,
    snapshot_lock: Arc<Mutex<ProgressSnapshot>>,
    ctrl_rx: watch::Receiver<ControlSignal>,
) -> Result<DownloadOutcome, String> {
    let mut client = build_media_http_client(&cfg)?;
    let using_proxy = resolve_proxy_url(&cfg).is_some();
    let manifest_anchor_url = req.url.clone();
    let started_at = Instant::now();
    let ua = req
        .user_agent
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| cfg.default_user_agent.clone());
    let concurrency = req.max_threads.clamp(1, 32).min(super::budget::share());
    let limiter = Arc::new(SpeedLimiter::new(req.speed_limit_bps, cfg.speed_limit_bps));

    {
        let mut snap = lock_or_recover(&snapshot_lock);
        snap.status = TaskStatus::Running;
        snap.error = None;
        snap.url_expired = false;
        snap.supports_range = Some(true);
    }

    // 1. Fetch & parse playlist (auto-following Master -> highest-bandwidth Media Playlist)
    let (raw_bytes, mut playlist_url, mut proto_label) = fetch_media_bytes_safe(
        &mut client,
        &cfg,
        &manifest_anchor_url,
        &req.url,
        &ua,
        req.referer.as_deref(),
        req.cookie.as_deref(),
        &req.extra_headers,
        None,
        15,
        MAX_MEDIA_MANIFEST_BYTES,
        "M3U8 清单",
    )
    .await
    .map_err(|e| format!("拉取 M3U8 清单失败: {}", e))?;

    let mut manifest = raw_bytes.clone();
    let mut parsed = parse_m3u8(
        &manifest_anchor_url,
        &playlist_url,
        &String::from_utf8_lossy(&raw_bytes),
    )?;
    if let ParsedPlaylist::Master { variants } = parsed {
        let best = &variants[0];
        append_log(&format!(
            "[{}] HLS Master Playlist ({} variants), auto-selected {} -> {}",
            task_id,
            variants.len(),
            best.label,
            best.url
        ));
        let (sub_bytes, sub_url, sub_proto) = fetch_media_bytes_safe(
            &mut client,
            &cfg,
            &manifest_anchor_url,
            &best.url,
            &ua,
            req.referer.as_deref(),
            req.cookie.as_deref(),
            &req.extra_headers,
            None,
            15,
            MAX_MEDIA_MANIFEST_BYTES,
            "子清晰度 M3U8 清单",
        )
        .await
        .map_err(|e| format!("拉取子清晰度 M3U8 失败: {}", e))?;
        manifest = sub_bytes.clone();
        playlist_url = sub_url;
        proto_label = sub_proto;
        parsed = parse_m3u8(
            &manifest_anchor_url,
            &playlist_url,
            &String::from_utf8_lossy(&sub_bytes),
        )?;
    }

    let playlist = String::from_utf8_lossy(&manifest);
    if !playlist.lines().any(|line| line.trim() == "#EXT-X-ENDLIST") {
        return Err("直播尚未结束或视频还在更新，请等回放发布后再下载。".into());
    }
    if playlist.lines().any(|line| line.trim() == "#EXT-X-GAP" || line.trim().starts_with("#EXT-X-SKIP:")) {
        return Err("视频缺少片段，无法完整保存。请稍后重试。".into());
    }
    let (init_maps, segments, _total_duration, _encrypted, drm_method, is_fmp4) = match parsed {
        ParsedPlaylist::Media {
            init_maps,
            segments,
            total_duration_secs,
            encrypted,
            drm_method,
            is_fmp4,
        } => (
            init_maps,
            segments,
            total_duration_secs,
            encrypted,
            drm_method,
            is_fmp4,
        ),
        ParsedPlaylist::Master { .. } => {
            return Err("嵌套过深的 Master M3U8 清单".to_string());
        }
    };

    if let Some(drm) = drm_method {
        let msg = format!(
            "该视频使用 DRM 版权加密（{}），纯解密不支持绕过 DRM 保护",
            drm
        );
        let mut snap = lock_or_recover(&snapshot_lock);
        snap.status = TaskStatus::Failed;
        snap.error = Some(msg.clone());
        return Err(msg);
    }

    let mut used_map_indices: Vec<usize> = Vec::new();
    for seg in &segments {
        if let Some(idx) = seg.init_map {
            if !used_map_indices.contains(&idx) {
                used_map_indices.push(idx);
            }
        }
    }
    if !used_map_indices.is_empty() && segments.iter().any(|s| s.init_map.is_none()) {
        return Err(
            "该 HLS 清单混合了有初始化段和无初始化段的分片，无法安全合并为可播放视频，请换一个视频来源。"
                .into(),
        );
    }
    if (is_fmp4 || !used_map_indices.is_empty())
        && segments.iter().any(|s| s.discontinuity_before)
    {
        return Err(
            "该 HLS 视频包含编码或时间轴切换（#EXT-X-DISCONTINUITY），直接拼接无法保证完整播放，已停止保存，请换一个视频来源。"
                .into(),
        );
    }

    let seg_count = segments.len();
    let final_filename = resolve_hls_output_name(req.filename.as_deref(), &req.url, is_fmp4);
    let seg_dir = req.save_dir.join(format!(".turbodl-hls-{}", task_id));
    super::media::prepare(&seg_dir, &task_id)?;

    {
        let mut snap = lock_or_recover(&snapshot_lock);
        snap.effective_url = playlist_url.clone();
        snap.filename = final_filename.clone();
        snap.protocol = Some(format!("HLS · {}", proto_label));
        snap.total_size = Some(seg_count as u64);
        snap.downloaded = 0;
        snap.segments = summarize_hls_segment_views(&vec![SegmentState::Pending; seg_count]);
    }

    // 2. Pre-fetch all unique AES-128 keys (from both init maps and media segments, bounded to 1 KiB)
    let mut key_cache: HashMap<String, [u8; 16]> = HashMap::new();
    let all_key_refs = used_map_indices
        .iter()
        .map(|&idx| &init_maps[idx].key)
        .chain(segments.iter().map(|s| &s.key));
    for key_method in all_key_refs {
        if let HlsKeyMethod::Aes128 { uri, .. } = key_method {
            if !key_cache.contains_key(uri) {
                let (kbytes, _, _) = fetch_media_bytes_safe(
                    &mut client,
                    &cfg,
                    &manifest_anchor_url,
                    uri,
                    &ua,
                    req.referer.as_deref(),
                    req.cookie.as_deref(),
                    &req.extra_headers,
                    None,
                    12,
                    MAX_HLS_KEY_BYTES,
                    "HLS AES-128 密钥",
                )
                .await
                .map_err(|e| format!("拉取 HLS AES-128 密钥失败: {}", e))?;
                if kbytes.len() != 16 {
                    return Err(format!(
                        "HLS AES-128 密钥长度异常（期望 16 字节，实际 {} 字节）",
                        kbytes.len()
                    ));
                }
                let mut arr = [0u8; 16];
                arr.copy_from_slice(&kbytes);
                key_cache.insert(uri.clone(), arr);
            }
        }
    }
    let key_cache = Arc::new(key_cache);

    // 3. Download, decrypt, compare & validate ALL referenced `#EXT-X-MAP` init segments
    let mut first_init_bytes: Option<Vec<u8>> = None;
    for &idx in &used_map_indices {
        let imap = &init_maps[idx];
        let (raw_init, _, _) = fetch_media_bytes_safe(
            &mut client,
            &cfg,
            &manifest_anchor_url,
            &imap.uri,
            &ua,
            req.referer.as_deref(),
            req.cookie.as_deref(),
            &req.extra_headers,
            imap.byte_range,
            15,
            MAX_MEDIA_SEGMENT_BYTES,
            "fMP4 初始化分片",
        )
        .await
        .map_err(|e| format!("拉取 fMP4 初始化分片失败: {}", e))?;
        let ibytes = match &imap.key {
            HlsKeyMethod::None => raw_init,
            HlsKeyMethod::Aes128 { uri, iv } => {
                let key_bytes = key_cache
                    .get(uri)
                    .ok_or_else(|| "缺少初始化分片对应的 AES-128 解密密钥".to_string())?;
                let iv_bytes = iv.ok_or_else(|| {
                    "加密的 HLS 初始化分片（#EXT-X-MAP）缺少显式 IV，无法安全解密".to_string()
                })?;
                decrypt_aes128_cbc(&raw_init, key_bytes, &iv_bytes)?
            }
            HlsKeyMethod::UnsupportedDrm(m) => {
                return Err(format!("不支持的 DRM 加密方式: {}", m));
            }
        };
        if ibytes.is_empty() {
            return Err("HLS 初始化分片为空，无法安全合并".to_string());
        }
        if let Some(ref prev) = first_init_bytes {
            if prev != &ibytes {
                return Err(
                    "该 HLS 视频包含多个不同的初始化段（#EXT-X-MAP），直接拼接无法保证完整播放，已停止保存，请换一个视频来源。"
                        .into(),
                );
            }
        } else {
            first_init_bytes = Some(ibytes);
        }
    }
    let mut is_ts_init = false;
    let init_path = if let Some(ref ibytes) = first_init_bytes {
        is_ts_init = ibytes.len() % 188 == 0 && ibytes.first() == Some(&0x47);
        if !is_ts_init {
            super::mp4mux::validate_fmp4_init_bytes(ibytes)
                .map_err(|e| format!("HLS 初始化分片格式异常，无法保证正常播放: {}", e))?;
        }
        let p = seg_dir.join("init.seg");
        super::media::atomic(&p, ibytes).map_err(|e| format!("写入初始化分片失败: {}", e))?;
        Some(p)
    } else {
        None
    };

    let manifest_key = super::media::manifest_key(
        &manifest,
        init_path.as_deref(),
        String::from_utf8_lossy(&manifest)
            .lines()
            .any(|l| l.trim() == "#EXT-X-ENDLIST"),
    )?;
    // 4. Keep at most one window of segment workers, including completed handles.
    let seg_states = Arc::new(Mutex::new(vec![SegmentState::Pending; seg_count]));
    let downloaded_bytes = Arc::new(AtomicU64::new(0));
    let completed_segs = Arc::new(AtomicUsize::new(0));
    let first_fatal: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    let client_arc = Arc::new(client);
    let launch = |seg: HlsMediaSegment, handles: &mut JoinSet<()>| {
        let seg_path = seg_dir.join(format!("{:06}.seg", seg.index));
        let cache_key = super::media::hash(
            format!(
                "{manifest_key} {} {} {:?} {:?}",
                seg.index,
                seg.url,
                seg.byte_range,
                match &seg.key {
                    HlsKeyMethod::Aes128 { uri, .. } => key_cache.get(uri),
                    _ => None,
                }
            )
            .as_bytes(),
        );
        if let Some(len) = super::media::valid(&seg_path, &cache_key) {
            downloaded_bytes.fetch_add(len, Ordering::Relaxed);
            completed_segs.fetch_add(1, Ordering::Relaxed);
            lock_or_recover(&seg_states)[seg.index] = SegmentState::Finished;
            return;
        }
        let c_ref = client_arc.clone();
        let req_c = req.clone();
        let ua_c = ua.clone();
        let anchor_c = manifest_anchor_url.clone();
        let keys_c = key_cache.clone();
        let states_c = seg_states.clone();
        let bytes_c = downloaded_bytes.clone();
        let done_c = completed_segs.clone();
        let fatal_c = first_fatal.clone();
        let limiter_c = limiter.clone();
        let ctrl_c = ctrl_rx.clone();

        handles.spawn(async move {
            let mut last_err = String::new();
            for attempt in 0..5u32 {
                if *ctrl_c.borrow() != ControlSignal::Run || lock_or_recover(&fatal_c).is_some() {
                    return;
                }
                lock_or_recover(&states_c)[seg.index] = SegmentState::Connecting;
                let mut cancelled = ctrl_c.clone();
                tokio::select! {
                    _ = super::flow::wait(&seg.url, req_c.mcp_owner.is_some()) => {},
                    _ = cancelled.changed() => return,
                }
                let slot = tokio::select! {
                    slot=super::budget::permit()=>slot,
                    _=cancelled.changed()=>return,
                };
                let request = send_media_request_safe(
                    &c_ref,
                    using_proxy, req_c.mcp_owner.is_some(),
                    &anchor_c,
                    &seg.url,
                    &ua_c,
                    req_c.referer.as_deref(),
                    req_c.cookie.as_deref(),
                    &req_c.extra_headers,
                    seg.byte_range,
                     12,
                );
                let resp_res = tokio::select! {
                    _ = cancelled.changed() => return,
                    result = request => result,
                };
                let _buffer;

                let raw = match resp_res {
                    Ok((resp, _)) if resp.status().is_success() => {
                        if super::flow::html(&resp) {
                            last_err = "网站返回了网页，请回到原网页重新获取视频".into();
                            break;
                        }
                        if let Some((rs, re)) = seg.byte_range {
                            if resp.status() != StatusCode::PARTIAL_CONTENT {
                                last_err = format!(
                                    "服务器不支持分片分段读取（返回 HTTP {}）",
                                    resp.status().as_u16()
                                );
                                lock_or_recover(&states_c)[seg.index] = SegmentState::Error;
                                break;
                            }
                            if let Some(cr) = resp
                                .headers()
                                .get(reqwest::header::CONTENT_RANGE)
                                .and_then(|v| v.to_str().ok())
                            {
                                match super::client::parse_content_range_bounds(Some(cr)) {
                                    Some((gs, ge, _)) if gs == rs && ge == re => {}
                                    _ => {
                                        last_err =
                                            "服务器返回的分片分段偏移与请求不一致".into();
                                        lock_or_recover(&states_c)[seg.index] =
                                            SegmentState::Error;
                                        break;
                                    }
                                }
                            }
                        }
                        _buffer = tokio::select! {
                            permit = super::flow::buffer(&resp) => permit,
                            _ = cancelled.changed() => return,
                        };
                        lock_or_recover(&states_c)[seg.index] = SegmentState::Downloading;
                        match read_bounded_bytes(resp, MAX_MEDIA_SEGMENT_BYTES, 20, "HLS 分片")
                            .await
                        {
                            Ok(b) => {
                                if let Some((rs, re)) = seg.byte_range {
                                    let expected_len = re.saturating_sub(rs).saturating_add(1);
                                    if b.len() as u64 != expected_len {
                                        last_err = "服务器返回的分片分段长度与预期不一致".into();
                                        lock_or_recover(&states_c)[seg.index] =
                                            SegmentState::Error;
                                        break;
                                    }
                                }
                                b
                            }
                            Err(e) => {
                                last_err = e;
                                lock_or_recover(&states_c)[seg.index] = SegmentState::Error;
                                if last_err.contains("超过安全上限") {
                                    break;
                                }
                                drop(slot);
                                tokio::time::sleep(Duration::from_millis(
                                    300 * (attempt as u64 + 1),
                                ))
                                .await;
                                continue;
                            }
                        }
                    }
                    Ok((resp, _)) => {
                        if matches!(resp.status().as_u16(), 429 | 503) {
                            let until = super::flow::defer(&resp, req_c.mcp_owner.is_some(), attempt);
                            last_err = format!("网站限流 HTTP {}", resp.status());
                            drop(resp);
                            drop(slot);
                            if attempt == 4 { break; }
                            tokio::select! {
                                _ = tokio::time::sleep_until(until.into()) => {},
                                _ = cancelled.changed() => return,
                            }
                            continue;
                        }
                        last_err = format!("分片 #{} 返回 HTTP {}", seg.index + 1, resp.status());
                        lock_or_recover(&states_c)[seg.index] = SegmentState::Error;
                        if resp.status() == StatusCode::NOT_FOUND
                            || resp.status() == StatusCode::GONE
                        {
                            break;
                        }
                        drop(slot);
                        tokio::time::sleep(Duration::from_millis(400 * (attempt as u64 + 1))).await;
                        continue;
                    }
                    Err(e) => {
                        last_err = e;
                        lock_or_recover(&states_c)[seg.index] = SegmentState::Error;
                        if last_err.starts_with("安全拦截") {
                            break;
                        }
                        drop(slot);
                        tokio::time::sleep(Duration::from_millis(400 * (attempt as u64 + 1))).await;
                        continue;
                    }
                };

                drop(slot);
                tokio::select! {
                    _=limiter_c.acquire(raw.len())=>{},
                    _=cancelled.changed()=>return,
                }

                let plain = match &seg.key {
                    HlsKeyMethod::None => raw,
                    HlsKeyMethod::Aes128 { uri, iv } => match keys_c.get(uri) {
                        Some(key_bytes) => {
                            let iv_bytes = iv.unwrap_or_else(|| sequence_iv(seg.sequence));
                            match decrypt_aes128_cbc(&raw, key_bytes, &iv_bytes) {
                                Ok(p) => p,
                                Err(e) => {
                                    last_err = e;
                                    break;
                                }
                            }
                        }
                        None => {
                            last_err = "缺少对应 AES-128 解密密钥".to_string();
                            break;
                        }
                    },
                    HlsKeyMethod::UnsupportedDrm(m) => {
                        last_err = format!("不支持的 DRM 加密方式: {}", m);
                        break;
                    }
                };

                let store_path = seg_path.clone();
                let store_key = cache_key.clone();
                let store_res = tokio::task::spawn_blocking(move || {
                    super::media::store(&store_path, &store_key, &plain)
                        .map(|()| plain.len() as u64)
                })
                .await
                .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())));
                let stored_len = match store_res {
                    Ok(n) => n,
                    Err(e) => {
                        last_err = format!("写入缓存分片失败: {e}");
                        break;
                    }
                };
                bytes_c.fetch_add(stored_len, Ordering::Relaxed);
                done_c.fetch_add(1, Ordering::Relaxed);
                lock_or_recover(&states_c)[seg.index] = SegmentState::Finished;
                return;
            }

            let mut f = lock_or_recover(&fatal_c);
            if f.is_none() {
                *f = Some(if last_err.is_empty() {
                    format!("HLS 分片 #{} 下载失败", seg.index + 1)
                } else {
                    last_err
                });
            }
        });
    };

    // 5. Refill on completion. UI ticks never delay the last segment or dispatch.
    let mut handles = JoinSet::new();
    let mut todo = segments.into_iter();
    let mut control = ctrl_rx.clone();
    let mut ticker = tokio::time::interval(Duration::from_millis(100));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_tick = Instant::now();
    let mut last_bytes: u64 = 0;
    let mut speed_samples: VecDeque<u64> = VecDeque::with_capacity(24);

    loop {
        while handles.len() < concurrency
            && *ctrl_rx.borrow() == ControlSignal::Run
            && lock_or_recover(&first_fatal).is_none()
        {
            let Some(seg) = todo.next() else { break };
            launch(seg, &mut handles);
        }
        if !handles.is_empty()
            && *ctrl_rx.borrow() == ControlSignal::Run
            && lock_or_recover(&first_fatal).is_none()
        {
            tokio::select! {
                biased;
                Ok(()) = control.changed() => {},
                _ = ticker.tick() => {},
                result = handles.join_next() => {
                    if let Some(Err(_)) = result {
                        *lock_or_recover(&first_fatal) = Some("视频片段下载中断，请重试".into());
                    } else {
                        continue;
                    }
                }
            }
        }
        let ctrl = *ctrl_rx.borrow();
        let done_n = completed_segs.load(Ordering::Relaxed);
        let cur_bytes = downloaded_bytes.load(Ordering::Relaxed);
        let cur_active = handles.len();

        let now = Instant::now();
        let dt = now.duration_since(last_tick).as_secs_f64();
        if dt >= 0.2 {
            let delta = cur_bytes.saturating_sub(last_bytes);
            let inst = ((delta as f64) / dt).round() as u64;
            last_bytes = cur_bytes;
            last_tick = now;
            speed_samples.push_front(inst);
            if speed_samples.len() > 20 {
                speed_samples.pop_back();
            }
        }
        let speed = weighted_speed(&speed_samples);
        let est_total = if done_n > 0 {
            ((cur_bytes as f64 / done_n as f64) * seg_count as f64).round() as u64
        } else {
            0
        };

        {
            let st_views = summarize_hls_segment_views(&lock_or_recover(&seg_states));
            let mut snap = lock_or_recover(&snapshot_lock);
            snap.downloaded = cur_bytes;
            snap.total_size = if est_total > 0 {
                Some(est_total.max(cur_bytes))
            } else {
                None
            };
            snap.speed_bps = speed;
            snap.active_threads = cur_active;
            snap.segments = st_views;
        }

        if ctrl == ControlSignal::Cancel {
            handles.shutdown().await;
            let _ = fs::remove_dir_all(&seg_dir);
            delete_checkpoint_disk(&task_id);
            let mut snap = lock_or_recover(&snapshot_lock);
            snap.status = TaskStatus::Cancelled;
            snap.active_threads = 0;
            snap.speed_bps = 0;
            snap.resumable = false;
            return Err("下载已取消".to_string());
        }

        if ctrl == ControlSignal::Pause {
            handles.shutdown().await;
            let mut snap = lock_or_recover(&snapshot_lock);
            snap.status = TaskStatus::Paused;
            snap.active_threads = 0;
            snap.speed_bps = 0;
            snap.resumable = true;
            // Re-running this task_id will automatically skip already-saved `.seg` files in `seg_dir`!
            return Ok(DownloadOutcome::Paused(ResumeCheckpoint {
                mcp_owner: req.mcp_owner.clone(),
                sha256: None,
                task_id: task_id.clone(),
                url: req.url.clone(),
                original_url: req.original_url.clone(),
                effective_url: playlist_url,
                referer: req.referer.clone(),
                user_agent: req.user_agent.clone(),
                extra_headers: HashMap::new(),
                save_dir: req.save_dir.clone(),
                total_size: Some(est_total.max(cur_bytes)),
                supports_range: Some(true),
                downloaded: cur_bytes,
                max_threads: concurrency,
                speed_limit_bps: req.speed_limit_bps,
                browser_handover: req.browser_handover,
                handover_max_bytes: req.handover_max_bytes,
                etag: None,
                last_modified: None,
                created_at: snap.created_at,
                filename: final_filename,
                temp_path: seg_dir,
                final_path: PathBuf::new(),
                segments: snap.segments.clone(),
            }));
        }

        let failure = lock_or_recover(&first_fatal).clone();
        if let Some(err) = failure {
            handles.shutdown().await;
            let mut snap = lock_or_recover(&snapshot_lock);
            snap.status = TaskStatus::Failed;
            snap.active_threads = 0;
            snap.speed_bps = 0;
            snap.error = Some(err.clone());
            return Err(err);
        }

        if cur_active == 0 && todo.len() == 0 {
            if done_n != seg_count {
                return Err("视频缺少片段，请重试。".into());
            }
            break;
        }
    }

    // 6. Losslessly assemble all segments in exact order into final `.ts` or `.mp4`!
    let total_assembled_bytes = downloaded_bytes.load(Ordering::Relaxed)
        + init_path
            .as_ref()
            .and_then(|p| fs::metadata(p).ok())
            .map(|m| m.len())
            .unwrap_or(0);

    let use_handover = should_use_browser_handover(
        req.browser_handover,
        req.handover_max_bytes,
        Some(total_assembled_bytes),
    );
    check_disk_space(&req.save_dir, total_assembled_bytes, 0, use_handover)?;

    let target_dir = if use_handover {
        req.save_dir
            .join(".turbodl-staging")
            .join(uuid::Uuid::new_v4().to_string()[..8].to_string())
    } else {
        req.save_dir.clone()
    };
    fs::create_dir_all(&target_dir).map_err(|e| format!("创建目标目录失败: {}", e))?;
    let final_path = unique_target_path(&target_dir, &final_filename);
    let temp_out = seg_dir.join(format!("output.{}.tmp", uuid::Uuid::new_v4()));

    {
        let out_tmp = temp_out.clone();
        let seg_dir_c = seg_dir.clone();
        let init_c = init_path.clone();
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            let out_file =
                File::create(&out_tmp).map_err(|e| format!("创建合并输出文件失败: {}", e))?;
            let mut writer = BufWriter::with_capacity(512 * 1024, out_file);
            let mut copy_buf = vec![0u8; 512 * 1024];

            let mut expected_len = 0_u64;
            let mut append_file = |src: &Path| -> Result<(), String> {
                let f = File::open(src)
                    .map_err(|e| format!("读取分片失败 ({}): {}", src.display(), e))?;
                let len = f.metadata().map_err(|e| e.to_string())?.len();
                if len == 0 {
                    return Err("视频缺少片段，无法完整保存。请重试。".into());
                }
                expected_len += len;
                let mut reader = f;
                loop {
                    let n = reader
                        .read(&mut copy_buf)
                        .map_err(|e| format!("读取分片 IO 错误: {}", e))?;
                    if n == 0 {
                        break;
                    }
                    writer
                        .write_all(&copy_buf[..n])
                        .map_err(|e| format!("写入合并文件失败: {}", e))?;
                }
                Ok(())
            };

            if let Some(ref ip) = init_c {
                append_file(ip)?;
            }
            for idx in 0..seg_count {
                let sp = seg_dir_c.join(format!("{:06}.seg", idx));
                append_file(&sp)?;
            }
            writer
                .flush()
                .map_err(|e| format!("刷新合并文件失败: {}", e))?;
            if expected_len == 0
                || fs::metadata(&out_tmp).map_err(|e| e.to_string())?.len() != expected_len
            {
                return Err("视频缺少片段，无法完整保存。请重试。".into());
            }
            Ok(())
        })
        .await
        .map_err(|e| format!("合并分片任务异常: {}", e))??;
    }

    if *ctrl_rx.borrow() != ControlSignal::Run {
        return Err("媒体合并已中断".into());
    }
    if fs::metadata(&temp_out).map_err(|e| e.to_string())?.len() == 0 {
        return Err("视频缺少片段，无法完整保存。请重试。".into());
    }
    if init_path.is_some() && !is_ts_init {
        let check_path = temp_out.clone();
        tokio::task::spawn_blocking(move || super::mp4mux::validate_assembled_fmp4(&check_path))
            .await
            .map_err(|e| format!("校验视频容器结构异常: {}", e))??;
    }
    let final_done = finalize_file(&temp_out, &final_path)?;
    let _ = fs::remove_dir_all(&seg_dir);
    delete_checkpoint_disk(&task_id);

    let final_len = fs::metadata(&final_done)
        .map(|m| m.len())
        .unwrap_or(total_assembled_bytes);
    let finished_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let elapsed_secs = started_at.elapsed().as_secs_f64().max(0.05);

    {
        let mut snap = lock_or_recover(&snapshot_lock);
        let path_str = final_done.to_string_lossy().to_string();
        if use_handover {
            snap.status = TaskStatus::Handover;
            snap.handover_pending = true;
            snap.staging_path = Some(path_str.clone());
        } else {
            snap.status = TaskStatus::Finished;
            snap.handover_pending = false;
            snap.staging_path = None;
        }
        snap.filename = final_done
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or(final_filename);
        snap.save_path = path_str;
        snap.downloaded = final_len;
        snap.total_size = Some(final_len);
        snap.active_threads = 0;
        snap.speed_bps = 0;
        snap.resumable = false;
        snap.finished_at = Some(finished_ts);
        snap.avg_speed_bps = Some(((final_len as f64) / elapsed_secs).round() as u64);
        snap.file_exists = Some(!use_handover);
        snap.segments = summarize_hls_segment_views(&vec![SegmentState::Finished; seg_count]);
    }

    Ok(DownloadOutcome::Completed {
        path: final_done,
        used_handover: use_handover,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::{BlockEncryptMut, KeyIvInit};

    type Aes128CbcEnc = cbc::Encryptor<aes::Aes128>;

    #[test]
    fn test_parse_hls_master_and_media_with_aes128() {
        let master = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1500000,RESOLUTION=1280x720\n720p/index.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=4500000,RESOLUTION=1920x1080\n1080p/index.m3u8\n";
        let p = parse_m3u8(
            "https://cdn.example.com/v/master.m3u8",
            "https://cdn.example.com/v/master.m3u8",
            master,
        )
        .unwrap();
        match p {
            ParsedPlaylist::Master { variants } => {
                assert_eq!(variants.len(), 2);
                // Highest bandwidth sorted first!
                assert_eq!(
                    variants[0].url,
                    "https://cdn.example.com/v/1080p/index.m3u8"
                );
                assert_eq!(variants[0].resolution.as_deref(), Some("1920x1080"));
            }
            _ => panic!("expected Master playlist"),
        }

        let media = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4.0,\nseg0.ts\n#EXTINF:4.0,\nseg1.ts\n#EXT-X-ENDLIST\n";
        let m = parse_m3u8(
            "https://cdn.example.com/v/1080p/index.m3u8",
            "https://cdn.example.com/v/1080p/index.m3u8",
            media,
        )
        .unwrap();
        match m {
            ParsedPlaylist::Media {
                segments,
                encrypted,
                drm_method,
                is_fmp4,
                ..
            } => {
                assert_eq!(segments.len(), 2);
                assert!(encrypted);
                assert!(drm_method.is_none());
                assert!(!is_fmp4);
                assert_eq!(segments[0].sequence, 10);
                assert_eq!(segments[1].sequence, 11);
                assert_eq!(segments[0].url, "https://cdn.example.com/v/1080p/seg0.ts");
            }
            _ => panic!("expected Media playlist"),
        }
    }

    #[test]
    fn test_aes128_cbc_decrypt_roundtrip() {
        let key: [u8; 16] = *b"0123456789abcdef";
        let iv = sequence_iv(42);
        let plain = b"Hello TurboDL Native Rust HLS AES-128 Stream Segment!";
        let mut buf = vec![0u8; plain.len() + 16];
        buf[..plain.len()].copy_from_slice(plain);
        let ct = Aes128CbcEnc::new(&key.into(), &iv.into())
            .encrypt_padded_mut::<Pkcs7>(&mut buf, plain.len())
            .unwrap();
        let decrypted = decrypt_aes128_cbc(ct, &key, &iv).unwrap();
        assert_eq!(decrypted, plain);
    }

    #[tokio::test]
    async fn test_hls_end_to_end_encrypted_master_to_ts() {
        use axum::response::IntoResponse;
        use axum::routing::get;
        use axum::Router;
        use tokio::net::TcpListener;

        let key: [u8; 16] = *b"turbodl-aes-key!";
        let seg_plain_0: Vec<u8> = (0..2048).map(|i| (i % 251) as u8).collect();
        let seg_plain_1: Vec<u8> = (0..2048).map(|i| ((i * 7 + 3) % 251) as u8).collect();
        let mut expected = Vec::new();
        expected.extend_from_slice(&seg_plain_0);
        expected.extend_from_slice(&seg_plain_1);

        let encrypt = |data: &[u8], seq: u64| -> Vec<u8> {
            let iv = sequence_iv(seq);
            let mut buf = vec![0u8; data.len() + 16];
            buf[..data.len()].copy_from_slice(data);
            Aes128CbcEnc::new(&key.into(), &iv.into())
                .encrypt_padded_mut::<Pkcs7>(&mut buf, data.len())
                .unwrap()
                .to_vec()
        };
        let ct0 = Arc::new(encrypt(&seg_plain_0, 5));
        let ct1 = Arc::new(encrypt(&seg_plain_1, 6));
        let key_arc = Arc::new(key.to_vec());

        let ct0_c = ct0.clone();
        let ct1_c = ct1.clone();
        let key_c = key_arc.clone();

        let app = Router::new()
            .route(
                "/master.m3u8",
                get(|| async {
                    "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360\nlow.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=3200000,RESOLUTION=1920x1080,FRAME-RATE=59.94\nhigh.m3u8\n"
                }),
            )
            .route(
                "/high.m3u8",
                get(|| async {
                    "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:5\n#EXT-X-KEY:METHOD=AES-128,URI=\"/enc.key\"\n#EXTINF:5.0,\n/s0.ts\n#EXTINF:5.0,\n/s1.ts\n#EXT-X-ENDLIST\n"
                }),
            )
            .route(
                "/enc.key",
                get(move || {
                    let k = key_c.clone();
                    async move { k.as_ref().clone().into_response() }
                }),
            )
            .route(
                "/s0.ts",
                get(move || {
                    let b = ct0_c.clone();
                    async move { b.as_ref().clone().into_response() }
                }),
            )
            .route(
                "/s1.ts",
                get(move || {
                    let b = ct1_c.clone();
                    async move { b.as_ref().clone().into_response() }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let tmp_dir = std::env::temp_dir().join(format!("turbo_dl_hls_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&tmp_dir).unwrap();
        let mut cfg = AppConfig::default();
        cfg.proxy_mode = "none".to_string();

        // 1. Inspect master playlist variants
        let inspect = inspect_hls_playlist(
            &cfg,
            &format!("http://{}/master.m3u8", addr),
            None,
            None,
            None,
            &HashMap::new(),
        )
        .await
        .unwrap();
        assert!(inspect.is_master);
        assert_eq!(inspect.variants.len(), 2);
        assert_eq!(inspect.variants[0].resolution.as_deref(), Some("1920x1080"));
        assert_eq!(inspect.variants[0].frame_rate, Some(59.94));

        // 2. Download via run_hls_download (auto-selects 1080p, fetches key, decrypts, assembles .ts)
        let req = DownloadRequest {
            url: format!("http://{}/master.m3u8", addr),
            original_url: None,
            audio_url: None,
            mcp_owner: None,
            manifest_kind: None,
            variant_id: None,
            sha256: None,
            mirrors: Vec::new(),
            filename: Some("demo_video".to_string()),
            save_dir: tmp_dir.clone(),
            max_threads: 4,
            user_agent: None,
            referer: None,
            cookie: None,
            extra_headers: HashMap::new(),
            speed_limit_bps: 0,
            browser_handover: false,
            handover_max_bytes: 0,
        };
        let snap = Arc::new(Mutex::new(ProgressSnapshot::new(
            "hls-e2e".to_string(),
            &req,
        )));
        let (_tx, rx) = watch::channel(ControlSignal::Run);
        let outcome = run_hls_download("hls-e2e".to_string(), req, cfg, snap.clone(), rx)
            .await
            .expect("HLS download should complete cleanly");
        let out_path = match outcome {
            DownloadOutcome::Completed { path, .. } => path,
            DownloadOutcome::Paused(_) => panic!("unexpected pause"),
        };
        assert!(out_path.to_string_lossy().ends_with(".ts"));
        assert_eq!(fs::read(&out_path).unwrap(), expected);
        assert_eq!(lock_or_recover(&snap).status, TaskStatus::Finished);

        srv.abort();
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_parse_hls_master_with_separate_audio_group() {
        let master = concat!(
            "#EXTM3U\n",
            "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aac\",NAME=\"English\",AUTOSELECT=YES,URI=\"audio/en.m3u8\"\n",
            "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aac\",NAME=\"Chinese\",DEFAULT=YES,AUTOSELECT=YES,URI=\"audio/zh.m3u8\"\n",
            "#EXT-X-STREAM-INF:BANDWIDTH=4200000,RESOLUTION=1920x1080,AUDIO=\"aac\"\n",
            "video/1080p.m3u8\n",
            "#EXT-X-STREAM-INF:BANDWIDTH=1800000,RESOLUTION=1280x720,AUDIO=\"aac\"\n",
            "video/720p.m3u8\n",
        );
        let p = parse_m3u8(
            "https://media.example.com/hls/master.m3u8",
            "https://media.example.com/hls/master.m3u8",
            master,
        )
        .unwrap();
        match p {
            ParsedPlaylist::Master { variants } => {
                assert_eq!(variants.len(), 2);
                assert_eq!(
                    variants[0].url,
                    "https://media.example.com/hls/video/1080p.m3u8"
                );
                assert_eq!(variants[0].audio_options.len(), 2);
                assert_eq!(variants[0].audio_options[0]["label"], "English");
                assert_eq!(
                    variants[0].audio_url.as_deref(),
                    Some("https://media.example.com/hls/audio/zh.m3u8")
                );
                assert!(variants[0].label.contains("合流 MP4"));
            }
            _ => panic!("expected master playlist"),
        }
    }

    #[test]
    fn test_hls_ssrf_and_segment_limit_rejected() {
        let ssrf_m3u8 = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"http://127.0.0.1:17890/secret\"\n#EXTINF:4.0,\nseg0.ts\n";
        let err = parse_m3u8(
            "https://public.example.com/video.m3u8",
            "https://public.example.com/video.m3u8",
            ssrf_m3u8,
        )
        .unwrap_err();
        assert!(err.starts_with("安全拦截"), "unexpected err: {}", err);

        let mut huge = String::from("#EXTM3U\n");
        for i in 0..=MAX_MEDIA_SEGMENTS {
            huge.push_str(&format!("#EXTINF:1.0,\nseg_{}.ts\n", i));
        }
        let lim_err = parse_m3u8(
            "https://public.example.com/huge.m3u8",
            "https://public.example.com/huge.m3u8",
            &huge,
        )
        .unwrap_err();
        assert!(
            lim_err.contains("超过安全上限"),
            "unexpected err: {}",
            lim_err
        );
    }

    #[test]
    fn test_parse_hls_map_byterange_and_missing_iv() {
        let media = concat!(
            "#EXTM3U\n",
            "#EXT-X-VERSION:7\n",
            "#EXT-X-MAP:URI=\"all.mp4\",BYTERANGE=\"512@0\"\n",
            "#EXT-X-BYTERANGE:1024@512\n",
            "#EXTINF:2.0,\n",
            "all.mp4\n",
            "#EXT-X-MAP:URI=\"init2.mp4\",BYTERANGE=\"256\"\n",
            "#EXT-X-BYTERANGE:1024\n",
            "#EXTINF:2.0,\n",
            "all.mp4\n",
            "#EXT-X-DISCONTINUITY\n",
            "#EXT-X-BYTERANGE:512\n",
            "#EXTINF:2.0,\n",
            "all.mp4\n",
            "#EXT-X-ENDLIST\n",
        );
        let parsed = parse_m3u8(
            "https://cdn.example.com/v/index.m3u8",
            "https://cdn.example.com/v/index.m3u8",
            media,
        )
        .unwrap();
        match parsed {
            ParsedPlaylist::Media {
                init_maps,
                segments,
                is_fmp4,
                ..
            } => {
                assert!(is_fmp4);
                assert_eq!(init_maps.len(), 2);
                assert_eq!(init_maps[0].byte_range, Some((0, 511)));
                // Omitted offset on #EXT-X-MAP defaults to 0 and must not shift media segments!
                assert_eq!(init_maps[1].byte_range, Some((0, 255)));
                assert_eq!(segments.len(), 3);
                assert_eq!(segments[0].byte_range, Some((512, 1535)));
                assert_eq!(segments[0].init_map, Some(0));
                assert!(!segments[0].discontinuity_before);
                assert_eq!(segments[1].byte_range, Some((1536, 2559)));
                assert_eq!(segments[1].init_map, Some(1));
                assert!(!segments[1].discontinuity_before);
                assert_eq!(segments[2].byte_range, Some((2560, 3071)));
                assert!(segments[2].discontinuity_before);
            }
            _ => panic!("expected Media playlist"),
        }

        let missing_iv = concat!(
            "#EXTM3U\n",
            "#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n",
            "#EXT-X-MAP:URI=\"init.mp4\"\n",
            "#EXTINF:2.0,\n",
            "seg0.m4s\n",
            "#EXT-X-ENDLIST\n",
        );
        let err = parse_m3u8(
            "https://cdn.example.com/v/index.m3u8",
            "https://cdn.example.com/v/index.m3u8",
            missing_iv,
        )
        .unwrap_err();
        assert!(err.contains("缺少显式 IV"), "unexpected err: {err}");
    }

    fn make_fmp4_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let len = (8 + payload.len()) as u32;
        let mut out = Vec::with_capacity(len as usize);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }

    fn make_fmp4_init(timescale: u32) -> Vec<u8> {
        let ftyp = make_fmp4_box(b"ftyp", b"iso5\x00\x00\x00\x01iso5dash");
        let mut mvhd_p = vec![0u8; 100];
        mvhd_p[12..16].copy_from_slice(&timescale.to_be_bytes());
        mvhd_p[96..100].copy_from_slice(&2u32.to_be_bytes());
        let mvhd = make_fmp4_box(b"mvhd", &mvhd_p);
        let mut tkhd_p = vec![0u8; 84];
        tkhd_p[12..16].copy_from_slice(&1u32.to_be_bytes());
        let tkhd = make_fmp4_box(b"tkhd", &tkhd_p);
        let mut mdhd_p = vec![0u8; 24];
        mdhd_p[12..16].copy_from_slice(&timescale.to_be_bytes());
        let mdhd = make_fmp4_box(b"mdhd", &mdhd_p);
        let mdia = make_fmp4_box(b"mdia", &mdhd);
        let mut trak_p = tkhd;
        trak_p.extend_from_slice(&mdia);
        let trak = make_fmp4_box(b"trak", &trak_p);
        let mut moov_p = mvhd;
        moov_p.extend_from_slice(&trak);
        let moov = make_fmp4_box(b"moov", &moov_p);
        let mut out = ftyp;
        out.extend_from_slice(&moov);
        out
    }

    fn make_fmp4_frag(seq: u32, dt: u32, marker: u8) -> Vec<u8> {
        let mut mfhd_p = vec![0u8; 8];
        mfhd_p[4..8].copy_from_slice(&seq.to_be_bytes());
        let mfhd = make_fmp4_box(b"mfhd", &mfhd_p);
        let mut tfhd_p = vec![0u8; 8];
        tfhd_p[4..8].copy_from_slice(&1u32.to_be_bytes());
        let tfhd = make_fmp4_box(b"tfhd", &tfhd_p);
        let mut tfdt_p = vec![0u8; 8];
        tfdt_p[4..8].copy_from_slice(&dt.to_be_bytes());
        let tfdt = make_fmp4_box(b"tfdt", &tfdt_p);
        let mut traf_p = tfhd;
        traf_p.extend_from_slice(&tfdt);
        let traf = make_fmp4_box(b"traf", &traf_p);
        let mut moof_p = mfhd;
        moof_p.extend_from_slice(&traf);
        let moof = make_fmp4_box(b"moof", &moof_p);
        let mdat = make_fmp4_box(b"mdat", &[marker; 64]);
        let mut out = moof;
        out.extend_from_slice(&mdat);
        out
    }

    #[tokio::test]
    async fn test_hls_multi_map_byterange_discontinuity_and_encrypted_init() {
        use axum::http::{header, HeaderMap, Response, StatusCode};
        use axum::response::IntoResponse;
        use axum::routing::get;
        use axum::Router;
        use tokio::net::TcpListener;

        let init1 = Arc::new(make_fmp4_init(1000));
        let init2 = Arc::new(make_fmp4_init(90000));
        let seg0 = Arc::new(make_fmp4_frag(1, 0, 0xAA));
        let seg1 = Arc::new(make_fmp4_frag(2, 2000, 0xBB));
        let mut combined_file = init1.as_ref().clone();
        let s0_start = combined_file.len();
        combined_file.extend_from_slice(&seg0);
        let s0_end = combined_file.len() - 1;
        let s1_start = combined_file.len();
        combined_file.extend_from_slice(&seg1);
        let s1_end = combined_file.len() - 1;
        let init_len = init1.len();
        let combined = Arc::new(combined_file);

        let key: [u8; 16] = *b"hls-init-aes-key";
        let init_iv: [u8; 16] = [
            0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15,
        ];
        let encrypt_with_iv = |data: &[u8], iv: &[u8; 16]| -> Vec<u8> {
            let mut buf = vec![0u8; data.len() + 16];
            buf[..data.len()].copy_from_slice(data);
            Aes128CbcEnc::new(&key.into(), iv.into())
                .encrypt_padded_mut::<Pkcs7>(&mut buf, data.len())
                .unwrap()
                .to_vec()
        };
        let enc_init = Arc::new(encrypt_with_iv(&init1, &init_iv));
        let enc_seg0 = Arc::new(encrypt_with_iv(&seg0, &sequence_iv(0)));
        let key_arc = Arc::new(key.to_vec());

        let m_ok = format!(
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-MAP:URI=\"/combo.mp4?t=1\",BYTERANGE=\"{}@0\"\n#EXT-X-BYTERANGE:{}@{}\n#EXTINF:2.0,\n/combo.mp4\n#EXT-X-MAP:URI=\"/combo.mp4?t=2\",BYTERANGE=\"{}@0\"\n#EXT-X-BYTERANGE:{}@{}\n#EXTINF:2.0,\n/combo.mp4\n#EXT-X-ENDLIST\n",
            init_len,
            s0_end - s0_start + 1,
            s0_start,
            init_len,
            s1_end - s1_start + 1,
            s1_start
        );
        let m_diff = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-MAP:URI=\"/init1.mp4\"\n#EXTINF:2.0,\n/s0.m4s\n#EXT-X-MAP:URI=\"/init2.mp4\"\n#EXTINF:2.0,\n/s1.m4s\n#EXT-X-ENDLIST\n".to_string();
        let m_disc = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-MAP:URI=\"/init1.mp4\"\n#EXTINF:2.0,\n/s0.m4s\n#EXT-X-DISCONTINUITY\n#EXTINF:2.0,\n/s1.m4s\n#EXT-X-ENDLIST\n".to_string();
        let m_enc = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-KEY:METHOD=AES-128,URI=\"/k.bin\",IV=0x000102030405060708090a0b0c0d0e0f\n#EXT-X-MAP:URI=\"/enc_init.mp4\"\n#EXT-X-KEY:METHOD=AES-128,URI=\"/k.bin\"\n#EXTINF:2.0,\n/enc_s0.m4s\n#EXT-X-ENDLIST\n".to_string();

        let combo_c = combined.clone();
        let init1_c = init1.clone();
        let init2_c = init2.clone();
        let seg0_c = seg0.clone();
        let seg1_c = seg1.clone();
        let enc_init_c = enc_init.clone();
        let enc_seg0_c = enc_seg0.clone();
        let key_c = key_arc.clone();

        let app = Router::new()
            .route("/ok.m3u8", get(move || { let m = m_ok.clone(); async move { m } }))
            .route("/diff.m3u8", get(move || { let m = m_diff.clone(); async move { m } }))
            .route("/disc.m3u8", get(move || { let m = m_disc.clone(); async move { m } }))
            .route("/enc.m3u8", get(move || { let m = m_enc.clone(); async move { m } }))
            .route(
                "/combo.mp4",
                get(move |headers: HeaderMap| {
                    let data = combo_c.clone();
                    async move {
                        let total = data.len();
                        if let Some(range) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
                            let (a, b) = range.strip_prefix("bytes=").unwrap().split_once('-').unwrap();
                            let s: usize = a.parse().unwrap();
                            let e: usize = b.parse().unwrap();
                            Response::builder()
                                .status(StatusCode::PARTIAL_CONTENT)
                                .header(header::CONTENT_RANGE, format!("bytes {s}-{e}/{total}"))
                                .header(header::CONTENT_LENGTH, (e - s + 1).to_string())
                                .body(axum::body::Body::from(data[s..=e].to_vec()))
                                .unwrap()
                        } else {
                            data.as_ref().clone().into_response()
                        }
                    }
                }),
            )
            .route("/init1.mp4", get(move || { let b = init1_c.clone(); async move { b.as_ref().clone().into_response() } }))
            .route("/init2.mp4", get(move || { let b = init2_c.clone(); async move { b.as_ref().clone().into_response() } }))
            .route("/s0.m4s", get(move || { let b = seg0_c.clone(); async move { b.as_ref().clone().into_response() } }))
            .route("/s1.m4s", get(move || { let b = seg1_c.clone(); async move { b.as_ref().clone().into_response() } }))
            .route("/enc_init.mp4", get(move || { let b = enc_init_c.clone(); async move { b.as_ref().clone().into_response() } }))
            .route("/enc_s0.m4s", get(move || { let b = enc_seg0_c.clone(); async move { b.as_ref().clone().into_response() } }))
            .route("/k.bin", get(move || { let b = key_c.clone(); async move { b.as_ref().clone().into_response() } }));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let tmp_dir = std::env::temp_dir().join(format!("turbo_dl_hls_map_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&tmp_dir).unwrap();
        let mut cfg = AppConfig::default();
        cfg.proxy_mode = "none".to_string();

        let make_req = |name: &str| DownloadRequest {
            url: format!("http://{addr}/{name}"),
            original_url: None,
            audio_url: None,
            mcp_owner: None,
            manifest_kind: None,
            variant_id: None,
            sha256: None,
            mirrors: Vec::new(),
            filename: Some(format!("test_{name}.mp4")),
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

        // 1. Valid BYTERANGE + repeated identical init map -> succeeds & exact bytes
        let req_ok = make_req("ok.m3u8");
        let snap_ok = Arc::new(Mutex::new(ProgressSnapshot::new("map-ok".into(), &req_ok)));
        let (_tx1, rx1) = watch::channel(ControlSignal::Run);
        let out_ok = run_hls_download("map-ok".into(), req_ok, cfg.clone(), snap_ok, rx1)
            .await
            .expect("identical repeated #EXT-X-MAP with BYTERANGE should succeed");
        if let DownloadOutcome::Completed { path, .. } = out_ok {
            assert_eq!(fs::read(&path).unwrap(), *combined);
        } else {
            panic!("unexpected pause");
        }

        // 2. Different init maps -> rejected
        let req_diff = make_req("diff.m3u8");
        let snap_diff = Arc::new(Mutex::new(ProgressSnapshot::new("map-diff".into(), &req_diff)));
        let (_tx2, rx2) = watch::channel(ControlSignal::Run);
        let err_diff = run_hls_download("map-diff".into(), req_diff, cfg.clone(), snap_diff, rx2)
            .await
            .unwrap_err();
        assert!(err_diff.contains("多个不同的初始化段"), "unexpected err: {err_diff}");

        // 3. Discontinuity on fMP4 -> rejected
        let req_disc = make_req("disc.m3u8");
        let snap_disc = Arc::new(Mutex::new(ProgressSnapshot::new("map-disc".into(), &req_disc)));
        let (_tx3, rx3) = watch::channel(ControlSignal::Run);
        let err_disc = run_hls_download("map-disc".into(), req_disc, cfg.clone(), snap_disc, rx3)
            .await
            .unwrap_err();
        assert!(err_disc.contains("DISCONTINUITY"), "unexpected err: {err_disc}");

        // 4. Encrypted #EXT-X-MAP with explicit IV -> decrypts and validates cleanly
        let req_enc = make_req("enc.m3u8");
        let snap_enc = Arc::new(Mutex::new(ProgressSnapshot::new("map-enc".into(), &req_enc)));
        let (_tx4, rx4) = watch::channel(ControlSignal::Run);
        let out_enc = run_hls_download("map-enc".into(), req_enc, cfg, snap_enc, rx4)
            .await
            .expect("encrypted #EXT-X-MAP with explicit IV should succeed");
        if let DownloadOutcome::Completed { path, .. } = out_enc {
            let mut expected = init1.as_ref().clone();
            expected.extend_from_slice(&seg0);
            assert_eq!(fs::read(&path).unwrap(), expected);
        } else {
            panic!("unexpected pause");
        }

        srv.abort();
        let _ = fs::remove_dir_all(&tmp_dir);
    }
}
