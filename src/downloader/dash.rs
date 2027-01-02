use super::client::{
    build_media_http_client, fetch_media_bytes_safe, read_bounded_bytes, send_media_request_safe,
    should_use_browser_handover, MAX_MEDIA_MANIFEST_BYTES, MAX_MEDIA_SEGMENTS,
    MAX_MEDIA_SEGMENT_BYTES,
};
use super::dual::run_dual_av_download;
use super::mp4mux::mux_av_to_mp4;
use super::run_http_download;
use super::storage::{
    append_log, check_disk_space, delete_checkpoint_disk, finalize_file, infer_filename_from_url,
    sanitize_filename, unique_target_path, weighted_speed,
};
use super::types::{
    ControlSignal, DownloadOutcome, DownloadRequest, ProgressSnapshot, SegmentState, SegmentView,
    SpeedLimiter, TaskStatus,
};
use crate::config::{resolve_proxy_url, AppConfig};
use crate::security::{
    lock_or_recover, scope_media_credentials, validate_media_subresource_url_async,
    validate_media_subresource_url_sync,
};
use reqwest::{Client, StatusCode};
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{watch, Semaphore};
use url::Url;

#[derive(Debug, Clone, Serialize)]
pub struct DashVariant {
    pub id: String,
    pub label: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub frame_rate: Option<f64>,
    pub bandwidth: Option<u64>,
    pub codecs: Option<String>,
    pub segment_count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct DashInspectResult {
    pub drm_protected: bool,
    pub total_duration_secs: f64,
    pub has_audio: bool,
    pub audio_options: Vec<serde_json::Value>,
    pub variants: Vec<DashVariant>,
}

#[derive(Debug, Clone)]
struct DashSegment {
    url: String,
    byte_range: Option<(u64, u64)>,
}

#[derive(Debug, Clone)]
enum DashTrackSource {
    SingleFile {
        url: String,
    },
    Segmented {
        init_url: Option<String>,
        segments: Vec<DashSegment>,
    },
}

#[derive(Debug, Clone)]
struct DashTrack {
    id: String,
    width: Option<u32>,
    height: Option<u32>,
    frame_rate: Option<f64>,
    bandwidth: Option<u64>,
    codecs: Option<String>,
    source: DashTrackSource,
}

#[derive(Debug, Clone)]
struct ParsedMpd {
    drm_protected: bool,
    total_duration_secs: f64,
    video_tracks: Vec<DashTrack>,
    audio_tracks: Vec<DashTrack>,
}

/// Returns true if URL clearly points to an MPEG-DASH `.mpd` manifest.
pub fn is_dash_url(raw_url: &str) -> bool {
    if let Ok(parsed) = Url::parse(raw_url) {
        if parsed.path().to_ascii_lowercase().ends_with(".mpd") {
            return true;
        }
    }
    raw_url
        .split(['?', '#'])
        .next()
        .unwrap_or(raw_url)
        .to_ascii_lowercase()
        .ends_with(".mpd")
}

// ---------------------------------------------------------------------------
// Minimal zero-dependency XML tree parser sufficient for MPEG-DASH MPD files
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct XmlNode {
    name: String,
    attrs: HashMap<String, String>,
    text: String,
    children: Vec<XmlNode>,
}

impl XmlNode {
    fn attr(&self, key: &str) -> Option<&str> {
        self.attrs.get(key).map(|s| s.as_str())
    }

    fn child(&self, local_name: &str) -> Option<&XmlNode> {
        self.children.iter().find(|c| c.name == local_name)
    }

    fn children_named<'a>(&'a self, local_name: &'a str) -> impl Iterator<Item = &'a XmlNode> {
        self.children.iter().filter(move |c| c.name == local_name)
    }
}

fn decode_xml_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    input
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

fn strip_ns(name: &str) -> String {
    match name.rsplit_once(':') {
        Some((_, local)) => local.to_string(),
        None => name.to_string(),
    }
}

fn parse_xml_attrs(raw: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let k_start = i;
        while i < bytes.len() && bytes[i] != b'=' && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let key = strip_ns(&raw[k_start..i]);
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let quote = bytes[i];
        if quote == b'"' || quote == b'\'' {
            i += 1;
            let v_start = i;
            while i < bytes.len() && bytes[i] != quote {
                i += 1;
            }
            let val = decode_xml_entities(&raw[v_start..i]);
            if i < bytes.len() {
                i += 1;
            }
            if !key.is_empty() {
                map.insert(key, val);
            }
        } else {
            let v_start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            let val = decode_xml_entities(&raw[v_start..i]);
            if !key.is_empty() {
                map.insert(key, val);
            }
        }
    }
    map
}

const MAX_XML_DEPTH: usize = 64;
const MAX_XML_NODES: usize = 50_000;

fn parse_xml_document(src: &str) -> Result<XmlNode, String> {
    let s = src.trim_start_matches('\u{feff}');
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut stack: Vec<XmlNode> = Vec::new();
    let mut root: Option<XmlNode> = None;
    let mut node_count: usize = 0;

    while i < bytes.len() {
        if bytes[i] == b'<' {
            // Comment <!-- ... -->
            if s[i..].starts_with("<!--") {
                if let Some(end) = s[i + 4..].find("-->") {
                    i += 4 + end + 3;
                    continue;
                } else {
                    break;
                }
            }
            // CDATA <![CDATA[ ... ]]>
            if s[i..].starts_with("<![CDATA[") {
                if let Some(end) = s[i + 9..].find("]]>") {
                    if let Some(top) = stack.last_mut() {
                        top.text.push_str(&s[i + 9..i + 9 + end]);
                    }
                    i += 9 + end + 3;
                    continue;
                } else {
                    break;
                }
            }
            // Processing instruction <?...?> or <!DOCTYPE ...>
            if s[i..].starts_with("<?") || s[i..].starts_with("<!") {
                if let Some(end) = s[i + 2..].find('>') {
                    i += 2 + end + 1;
                    continue;
                } else {
                    break;
                }
            }

            // Find closing '>' respecting quoted attribute values
            let mut j = i + 1;
            let mut in_quote: Option<u8> = None;
            while j < bytes.len() {
                let c = bytes[j];
                if let Some(q) = in_quote {
                    if c == q {
                        in_quote = None;
                    }
                } else if c == b'"' || c == b'\'' {
                    in_quote = Some(c);
                } else if c == b'>' {
                    break;
                }
                j += 1;
            }
            if j >= bytes.len() {
                break;
            }
            let tag_inner = s[i + 1..j].trim();
            i = j + 1;

            if let Some(close_name) = tag_inner.strip_prefix('/') {
                let target = strip_ns(close_name.trim());
                if let Some(node) = stack.pop() {
                    if node.name == target || !stack.is_empty() {
                        if let Some(parent) = stack.last_mut() {
                            parent.children.push(node);
                        } else {
                            root = Some(node);
                        }
                    } else {
                        root = Some(node);
                    }
                }
            } else {
                let self_closing = tag_inner.ends_with('/');
                let clean = if self_closing {
                    tag_inner[..tag_inner.len() - 1].trim()
                } else {
                    tag_inner
                };
                let split_idx = clean
                    .find(|c: char| c.is_ascii_whitespace())
                    .unwrap_or(clean.len());
                let name = strip_ns(&clean[..split_idx]);
                let attrs = if split_idx < clean.len() {
                    parse_xml_attrs(&clean[split_idx..])
                } else {
                    HashMap::new()
                };
                node_count += 1;
                if node_count > MAX_XML_NODES {
                    return Err(format!(
                        "MPD XML 节点总数超过安全上限 ({})，已拒绝解析",
                        MAX_XML_NODES
                    ));
                }
                let node = XmlNode {
                    name,
                    attrs,
                    text: String::new(),
                    children: Vec::new(),
                };
                if self_closing {
                    if let Some(parent) = stack.last_mut() {
                        parent.children.push(node);
                    } else {
                        root = Some(node);
                    }
                } else {
                    if stack.len() >= MAX_XML_DEPTH {
                        return Err(format!(
                            "MPD XML 嵌套深度超过安全上限 ({})，已拒绝解析",
                            MAX_XML_DEPTH
                        ));
                    }
                    stack.push(node);
                }
            }
        } else {
            let next_lt = s[i..].find('<').map(|p| i + p).unwrap_or(bytes.len());
            let chunk = &s[i..next_lt];
            if let Some(top) = stack.last_mut() {
                if !chunk.trim().is_empty() {
                    top.text.push_str(&decode_xml_entities(chunk.trim()));
                }
            }
            i = next_lt;
        }
    }

    while let Some(node) = stack.pop() {
        if let Some(parent) = stack.last_mut() {
            parent.children.push(node);
        } else {
            root = Some(node);
        }
    }

    root.ok_or_else(|| "无效的 MPD XML 文档".to_string())
}

// ---------------------------------------------------------------------------
// MPEG-DASH MPD parsing helpers
// ---------------------------------------------------------------------------

/// Parse ISO-8601 duration string (e.g. `PT1H2M3.5S`, `PT180S`, `P0DT0H5M12.2S`) into seconds.
fn parse_iso8601_duration(raw: &str) -> Option<f64> {
    let s = raw.trim().strip_prefix('P')?;
    let mut total = 0.0f64;
    let mut in_time = false;
    let mut num_buf = String::new();
    for ch in s.chars() {
        if ch == 'T' {
            in_time = true;
            num_buf.clear();
            continue;
        }
        if ch.is_ascii_digit() || ch == '.' {
            num_buf.push(ch);
            continue;
        }
        let val = num_buf.parse::<f64>().ok()?;
        num_buf.clear();
        match (in_time, ch) {
            (false, 'D') => total += val * 86_400.0,
            (true, 'H') => total += val * 3600.0,
            (true, 'M') => total += val * 60.0,
            (true, 'S') => total += val,
            _ => {}
        }
    }
    if total > 0.0 {
        Some(total)
    } else {
        None
    }
}

fn resolve_dash_url(manifest_anchor_url: &str, base: &str, rel: &str) -> Result<String, String> {
    let trimmed = rel.trim();
    let candidate = if trimmed.is_empty() {
        base.to_string()
    } else if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        let b = Url::parse(base).map_err(|e| format!("无效基础 URL: {}", e))?;
        b.join(trimmed)
            .map(|u| u.to_string())
            .map_err(|e| format!("解析 DASH URL 失败 ({}): {}", trimmed, e))?
    };
    validate_media_subresource_url_sync(manifest_anchor_url, &candidate)?;
    Ok(candidate)
}

fn apply_base_url(
    manifest_anchor_url: &str,
    parent_base: &str,
    node: &XmlNode,
) -> Result<String, String> {
    if let Some(b) = node.child("BaseURL") {
        let t = b.text.trim();
        if !t.is_empty() {
            return resolve_dash_url(manifest_anchor_url, parent_base, t);
        }
    }
    Ok(parent_base.to_string())
}

fn has_drm_protection(node: &XmlNode) -> bool {
    for cp in node.children_named("ContentProtection") {
        let scheme = cp.attr("schemeIdUri").unwrap_or("").to_ascii_lowercase();
        let val = cp.attr("value").unwrap_or("").to_ascii_lowercase();
        if scheme.contains("edef8ba9-79d6-4ace-a3c8-27dcd51d21ed") // Widevine
            || scheme.contains("9a04f079-9840-4286-ab92-e65be0885f95") // PlayReady
            || scheme.contains("94ce86fb-07ff-4f43-adb8-93d2fa968ca2") // FairPlay
            || (scheme.contains("mp4protection") && (val.contains("cenc") || val.contains("cbcs")))
        {
            return true;
        }
    }
    false
}

/// Expand MPEG-DASH template tokens: `$RepresentationID$`, `$Bandwidth$`, `$Number$`, `$Number%05d$`, `$Time$`, `$$`.
fn expand_dash_template(
    template: &str,
    rep_id: &str,
    bandwidth: u64,
    number: u64,
    time: u64,
) -> String {
    let mut out = String::with_capacity(template.len() + 16);
    let chars: Vec<char> = template.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '$' {
            if i + 1 < chars.len() && chars[i + 1] == '$' {
                out.push('$');
                i += 2;
                continue;
            }
            if let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == '$') {
                let token: String = chars[i + 1..i + 1 + rel_end].iter().collect();
                i = i + 1 + rel_end + 1;
                if token == "RepresentationID" {
                    out.push_str(rep_id);
                } else if token == "Bandwidth" {
                    out.push_str(&bandwidth.to_string());
                } else if let Some(fmt_val) = format_dash_numeric_token(&token, "Number", number) {
                    out.push_str(&fmt_val);
                } else if let Some(fmt_val) = format_dash_numeric_token(&token, "Time", time) {
                    out.push_str(&fmt_val);
                } else {
                    out.push('$');
                    out.push_str(&token);
                    out.push('$');
                }
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn format_dash_numeric_token(token: &str, prefix: &str, value: u64) -> Option<String> {
    if token == prefix {
        return Some(value.to_string());
    }
    let rest = token.strip_prefix(prefix)?;
    let fmt = rest.strip_prefix('%')?;
    // Handle `%05d`, `%5d`, `%d`, `%04x`
    let width_str = fmt.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let zero_pad = width_str.starts_with('0');
    let width = width_str
        .trim_start_matches('0')
        .parse::<usize>()
        .unwrap_or(0);
    let is_hex = fmt.ends_with('x') || fmt.ends_with('X');
    let raw = if fmt.ends_with('X') {
        format!("{:X}", value)
    } else if is_hex {
        format!("{:x}", value)
    } else {
        value.to_string()
    };
    if width > raw.len() {
        let pad_char = if zero_pad { '0' } else { ' ' };
        let mut padded = String::with_capacity(width);
        for _ in 0..(width - raw.len()) {
            padded.push(pad_char);
        }
        padded.push_str(&raw);
        Some(padded)
    } else {
        Some(raw)
    }
}

fn parse_byte_range(raw: &str) -> Option<(u64, u64)> {
    let (a, b) = raw.trim().split_once('-')?;
    Some((a.trim().parse::<u64>().ok()?, b.trim().parse::<u64>().ok()?))
}

fn build_track_source_from_template(
    manifest_anchor_url: &str,
    tmpl: &XmlNode,
    base_url: &str,
    rep_id: &str,
    bandwidth: u64,
    total_duration_secs: f64,
) -> Result<DashTrackSource, String> {
    let timescale = tmpl
        .attr("timescale")
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(1);
    let start_number = tmpl
        .attr("startNumber")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(1);

    let init_url = if let Some(init_tmpl) = tmpl.attr("initialization") {
        let expanded = expand_dash_template(init_tmpl, rep_id, bandwidth, start_number, 0);
        Some(resolve_dash_url(manifest_anchor_url, base_url, &expanded)?)
    } else {
        None
    };

    let media_tmpl = tmpl
        .attr("media")
        .ok_or_else(|| "DASH SegmentTemplate 缺少 media 属性".to_string())?;

    let mut segments = Vec::new();
    if let Some(timeline) = tmpl.child("SegmentTimeline") {
        let mut cur_time: u64 = 0;
        let mut cur_num: u64 = start_number;
        let total_ticks = (total_duration_secs * timescale as f64).round() as u64;

        for s_node in timeline.children_named("S") {
            if let Some(t) = s_node.attr("t").and_then(|v| v.parse::<u64>().ok()) {
                cur_time = t;
            }
            let d = s_node
                .attr("d")
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
            if d == 0 {
                continue;
            }
            let r_raw = s_node
                .attr("r")
                .and_then(|v| v.parse::<i64>().ok())
                .unwrap_or(0);
            let repeat_count: u64 = if r_raw < 0 {
                if total_ticks > cur_time {
                    ((total_ticks - cur_time) + d - 1) / d
                } else {
                    1
                }
            } else {
                (r_raw as u64).saturating_add(1)
            };

            let remaining = MAX_MEDIA_SEGMENTS.saturating_sub(segments.len()) as u64;
            if repeat_count > remaining {
                return Err(format!(
                    "DASH 分片总数超过安全上限 ({} 片)，已拒绝解析",
                    MAX_MEDIA_SEGMENTS
                ));
            }
            for _ in 0..repeat_count {
                let expanded =
                    expand_dash_template(media_tmpl, rep_id, bandwidth, cur_num, cur_time);
                let url = resolve_dash_url(manifest_anchor_url, base_url, &expanded)?;
                segments.push(DashSegment {
                    url,
                    byte_range: None,
                });
                cur_time = cur_time.saturating_add(d);
                cur_num = cur_num.saturating_add(1);
            }
        }
    } else {
        let seg_dur = tmpl
            .attr("duration")
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|&v| v > 0)
            .ok_or_else(|| "DASH SegmentTemplate 缺少 duration 或 SegmentTimeline".to_string())?;
        let count = if total_duration_secs > 0.0 {
            let raw_count = ((total_duration_secs * timescale as f64) / seg_dur as f64).ceil();
            if raw_count > MAX_MEDIA_SEGMENTS as f64 {
                return Err(format!(
                    "DASH 分片总数超过安全上限 ({} 片)，已拒绝解析",
                    MAX_MEDIA_SEGMENTS
                ));
            }
            raw_count.max(1.0) as u64
        } else {
            return Err(
                "DASH 清单缺少总时长 (mediaPresentationDuration)，无法计算分片数量".to_string(),
            );
        };
        for idx in 0..count {
            let num = start_number.saturating_add(idx);
            let time = idx.saturating_mul(seg_dur);
            let expanded = expand_dash_template(media_tmpl, rep_id, bandwidth, num, time);
            let url = resolve_dash_url(manifest_anchor_url, base_url, &expanded)?;
            segments.push(DashSegment {
                url,
                byte_range: None,
            });
        }
    }

    if segments.is_empty() {
        return Err("DASH SegmentTemplate 未展开出任何分片".to_string());
    }
    Ok(DashTrackSource::Segmented { init_url, segments })
}

fn build_track_source_from_list(
    manifest_anchor_url: &str,
    list: &XmlNode,
    base_url: &str,
) -> Result<DashTrackSource, String> {
    let init_url = list
        .child("Initialization")
        .and_then(|n| n.attr("sourceURL"))
        .map(|s| resolve_dash_url(manifest_anchor_url, base_url, s))
        .transpose()?;

    let mut segments = Vec::new();
    for seg_node in list.children_named("SegmentURL") {
        if segments.len() >= MAX_MEDIA_SEGMENTS {
            return Err(format!(
                "DASH SegmentList 分片总数超过安全上限 ({} 片)，已拒绝解析",
                MAX_MEDIA_SEGMENTS
            ));
        }
        let media = seg_node.attr("media").unwrap_or("");
        let url = resolve_dash_url(manifest_anchor_url, base_url, media)?;
        let byte_range = seg_node.attr("mediaRange").and_then(parse_byte_range);
        segments.push(DashSegment { url, byte_range });
    }
    if segments.is_empty() {
        return Err("DASH SegmentList 中未找到 SegmentURL".to_string());
    }
    Ok(DashTrackSource::Segmented { init_url, segments })
}

fn parse_mpd(
    manifest_anchor_url: &str,
    manifest_url: &str,
    xml_text: &str,
) -> Result<ParsedMpd, String> {
    let mpd = parse_xml_document(xml_text)?;
    if mpd.name != "MPD" {
        return Err(format!("根元素不是 <MPD>（实际为 <{}>）", mpd.name));
    }

    let mpd_base = apply_base_url(manifest_anchor_url, manifest_url, &mpd)?;
    let mpd_duration = mpd
        .attr("mediaPresentationDuration")
        .and_then(parse_iso8601_duration)
        .unwrap_or(0.0);

    let mut drm_protected = has_drm_protection(&mpd);
    let mut video_tracks = Vec::new();
    let mut audio_tracks = Vec::new();
    let mut total_duration = mpd_duration;

    if mpd.attr("type") == Some("dynamic") {
        return Err("直播尚未结束，请等回放发布后再下载。".into());
    }
    // Only concatenate explicitly timed, contiguous transport stream lists.
    // Independent MP4 tracks need timestamp rebasing and cannot be byte-joined.
    let multi = mpd.children_named("Period").count() > 1;
    let unsupported = "此视频分成多个节目段，暂时无法完整保存。请换一个视频来源。";
    let mut elapsed = 0.0_f64;
    let mut joined: Option<DashTrack> = None;
    for period in mpd.children_named("Period") {
        let period_base = apply_base_url(manifest_anchor_url, &mpd_base, period)?;
        let period_dur = period
            .attr("duration")
            .and_then(parse_iso8601_duration)
            .unwrap_or(mpd_duration);
        if multi {
            let start = match period.attr("start") {
                None => elapsed,
                Some("PT0S" | "PT0.0S" | "PT0.000S") => 0.0,
                Some(value) => parse_iso8601_duration(value).ok_or(unsupported)?,
            };
            if period.attr("duration").and_then(parse_iso8601_duration).is_none()
                || period_dur <= 0.0 || (start - elapsed).abs() > 0.001
                || period.children_named("AdaptationSet").count() != 1
            {
                return Err(unsupported.into());
            }
            elapsed += period_dur;
        }
        if total_duration <= 0.0 && period_dur > 0.0 {
            total_duration = period_dur;
        }

        for aset in period.children_named("AdaptationSet") {
            if has_drm_protection(aset) {
                drm_protected = true;
            }
            let aset_base = apply_base_url(manifest_anchor_url, &period_base, aset)?;
            let aset_mime = aset.attr("mimeType").unwrap_or("");
            let aset_ctype = aset.attr("contentType").unwrap_or("");
            let aset_codecs = aset.attr("codecs");
            let aset_tmpl = aset.child("SegmentTemplate");
            let aset_list = aset.child("SegmentList");

            for rep in aset.children_named("Representation") {
                if has_drm_protection(rep) {
                    drm_protected = true;
                }
                let rep_base = apply_base_url(manifest_anchor_url, &aset_base, rep)?;
                let rep_id = rep.attr("id").map(|s| s.to_string()).unwrap_or_else(|| {
                    format!("rep{}", video_tracks.len() + audio_tracks.len() + 1)
                });
                let mime = rep
                    .attr("mimeType")
                    .unwrap_or(aset_mime)
                    .to_ascii_lowercase();
                let ctype = rep
                    .attr("contentType")
                    .unwrap_or(aset_ctype)
                    .to_ascii_lowercase();
                let codecs = rep.attr("codecs").or(aset_codecs).map(|s| s.to_string());
                let bandwidth = rep.attr("bandwidth").and_then(|s| s.parse::<u64>().ok());
                let width = rep
                    .attr("width")
                    .or_else(|| aset.attr("width"))
                    .and_then(|s| s.parse::<u32>().ok());
                let height = rep
                    .attr("height")
                    .or_else(|| aset.attr("height"))
                    .and_then(|s| s.parse::<u32>().ok());

                let codecs_low = codecs.as_deref().unwrap_or("").to_ascii_lowercase();
                let is_audio = ctype == "audio"
                    || mime.starts_with("audio/")
                    || codecs_low.starts_with("mp4a")
                    || codecs_low.starts_with("opus")
                    || codecs_low.starts_with("ec-3")
                    || codecs_low.starts_with("ac-3");
                let is_video = ctype == "video"
                    || mime.starts_with("video/")
                    || width.is_some()
                    || height.is_some()
                    || codecs_low.starts_with("avc")
                    || codecs_low.starts_with("hev")
                    || codecs_low.starts_with("hvc")
                    || codecs_low.starts_with("av01")
                    || codecs_low.starts_with("vp0");

                if !is_audio && !is_video {
                    // Skip subtitle / thumbnail AdaptationSets
                    continue;
                }

                if multi && (rep.child("SegmentTemplate").or(aset_tmpl).is_some()
                    || rep.child("SegmentList").or(aset_list).is_none()) {
                    return Err(unsupported.into());
                }
                let source = if let Some(tmpl) = rep.child("SegmentTemplate").or(aset_tmpl) {
                    match build_track_source_from_template(
                        manifest_anchor_url,
                        tmpl,
                        &rep_base,
                        &rep_id,
                        bandwidth.unwrap_or(0),
                        period_dur.max(mpd_duration),
                    ) {
                        Ok(src) => src,
                        Err(e) if e.starts_with("安全拦截") || e.contains("超过安全上限") =>
                        {
                            return Err(e);
                        }
                        Err(_) => continue,
                    }
                } else if let Some(list) = rep.child("SegmentList").or(aset_list) {
                    match build_track_source_from_list(manifest_anchor_url, list, &rep_base) {
                        Ok(src) => src,
                        Err(e) if e.starts_with("安全拦截") || e.contains("超过安全上限") =>
                        {
                            return Err(e);
                        }
                        Err(_) => continue,
                    }
                } else if rep_base != manifest_url {
                    validate_media_subresource_url_sync(manifest_anchor_url, &rep_base)?;
                    DashTrackSource::SingleFile { url: rep_base }
                } else {
                    continue;
                };

                let frame_rate = rep.attr("frameRate").or_else(|| aset.attr("frameRate"))
                    .and_then(|v| {
                        let (n, d) = v.split_once('/').unwrap_or((v, "1"));
                        Some(n.parse::<f64>().ok()? / d.parse::<f64>().ok()?)
                    }).filter(|v| v.is_finite() && *v > 0.0);
                let track = DashTrack {
                    frame_rate,
                    id: rep_id,
                    width,
                    height,
                    bandwidth,
                    codecs,
                    source,
                };
                if is_audio {
                    audio_tracks.push(track);
                } else {
                    video_tracks.push(track);
                }
            }
        }
        if multi {
            if video_tracks.len() != 1 || !audio_tracks.is_empty() {
                return Err(unsupported.into());
            }
            let mut next = video_tracks.pop().ok_or(unsupported)?;
            let DashTrackSource::Segmented { init_url: None, segments } = &mut next.source else {
                return Err(unsupported.into());
            };
            if segments.is_empty() || segments.iter().any(|s| !s.url.split('?').next().unwrap_or("").ends_with(".ts")) {
                return Err(unsupported.into());
            }
            if let Some(prev) = joined.as_mut() {
                if prev.width != next.width || prev.height != next.height || prev.codecs != next.codecs
                    || prev.frame_rate != next.frame_rate {
                    return Err(unsupported.into());
                }
                let DashTrackSource::Segmented { segments: all, .. } = &mut prev.source else {
                    return Err(unsupported.into());
                };
                if all.len() + segments.len() > MAX_MEDIA_SEGMENTS {
                    return Err(unsupported.into());
                }
                all.append(segments);
            } else {
                joined = Some(next);
            }
        }
    }
    if let Some(track) = joined {
        if mpd_duration > 0.0 && (mpd_duration - elapsed).abs() > 0.001 {
            return Err(unsupported.into());
        }
        total_duration = elapsed;
        video_tracks.push(track);
    }

    // Sort video tracks: highest height, then prefer H.264/avc1 on tie, then highest bandwidth
    video_tracks.sort_by(|a, b| {
        b.height
            .unwrap_or(0)
            .cmp(&a.height.unwrap_or(0))
            .then_with(|| {
                let a_avc = a
                    .codecs
                    .as_deref()
                    .unwrap_or("")
                    .to_ascii_lowercase()
                    .contains("avc");
                let b_avc = b
                    .codecs
                    .as_deref()
                    .unwrap_or("")
                    .to_ascii_lowercase()
                    .contains("avc");
                b_avc.cmp(&a_avc)
            })
            .then_with(|| b.bandwidth.unwrap_or(0).cmp(&a.bandwidth.unwrap_or(0)))
    });

    // Sort audio tracks: prefer AAC (mp4a) for universal MP4 compatibility, then highest bandwidth
    audio_tracks.sort_by(|a, b| {
        let a_aac = a
            .codecs
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase()
            .contains("mp4a");
        let b_aac = b
            .codecs
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase()
            .contains("mp4a");
        b_aac
            .cmp(&a_aac)
            .then_with(|| b.bandwidth.unwrap_or(0).cmp(&a.bandwidth.unwrap_or(0)))
    });

    if video_tracks.is_empty() && audio_tracks.is_empty() {
        return Err("MPD 清单中未找到可下载的视频或音频轨道".to_string());
    }

    Ok(ParsedMpd {
        drm_protected,
        total_duration_secs: total_duration,
        video_tracks,
        audio_tracks,
    })
}

fn codec_short_tag(codecs: Option<&str>) -> &'static str {
    let low = codecs.unwrap_or("").to_ascii_lowercase();
    if low.contains("avc") {
        "H.264"
    } else if low.contains("hev") || low.contains("hvc") {
        "HEVC"
    } else if low.contains("av01") {
        "AV1"
    } else if low.contains("vp09") || low.contains("vp9") {
        "VP9"
    } else if low.contains("mp4a") {
        "AAC"
    } else if low.contains("opus") {
        "Opus"
    } else {
        ""
    }
}

async fn fetch_mpd_text(
    client: &mut Client,
    cfg: &AppConfig,
    manifest_anchor_url: &str,
    url: &str,
    ua: &str,
    referer: Option<&str>,
    cookie: Option<&str>,
    extra: &HashMap<String, String>,
) -> Result<(String, String, String), String> {
    let (bytes, final_url, proto) = fetch_media_bytes_safe(
        client,
        cfg,
        manifest_anchor_url,
        url,
        ua,
        referer,
        cookie,
        extra,
        None,
        15,
        MAX_MEDIA_MANIFEST_BYTES,
        "MPD 清单",
    )
    .await?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    Ok((text, final_url, proto))
}

/// Inspect a DASH `.mpd` URL so the browser extension can display quality variants before downloading.
pub async fn inspect_dash_mpd(
    cfg: &AppConfig,
    url: &str,
    ua: Option<&str>,
    referer: Option<&str>,
    cookie: Option<&str>,
    extra_headers: &HashMap<String, String>,
) -> Result<DashInspectResult, String> {
    let mut client = build_media_http_client(cfg)?;
    let effective_ua = ua
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&cfg.default_user_agent);
    let (xml, final_url, _) = fetch_mpd_text(
        &mut client,
        cfg,
        url,
        url,
        effective_ua,
        referer,
        cookie,
        extra_headers,
    )
    .await?;
    let parsed = parse_mpd(url, &final_url, &xml)?;

    let has_audio = !parsed.audio_tracks.is_empty();
    let variants: Vec<DashVariant> = parsed
        .video_tracks
        .iter()
        .map(|t| {
            let res_str = match (t.width, t.height) {
                (Some(w), Some(h)) => format!("{}x{}", w, h),
                (None, Some(h)) => format!("{}P", h),
                _ => t.id.clone(),
            };
            let bw_str = t
                .bandwidth
                .map(|b| format!("{:.1} Mbps", b as f64 / 1_000_000.0))
                .unwrap_or_default();
            let ctag = codec_short_tag(t.codecs.as_deref());
            let mut label = if bw_str.is_empty() {
                res_str
            } else {
                format!("{} · {}", res_str, bw_str)
            };
            if !ctag.is_empty() {
                label.push_str(&format!(" ({})", ctag));
            }
            let seg_count = match &t.source {
                DashTrackSource::SingleFile { .. } => 1,
                DashTrackSource::Segmented { segments, .. } => segments.len(),
            };
            DashVariant {
                id: t.id.clone(),
                label,
                width: t.width,
                height: t.height,
                frame_rate: t.frame_rate,
                bandwidth: t.bandwidth,
                codecs: t.codecs.clone(),
                segment_count: seg_count,
            }
        })
        .collect();

    Ok(DashInspectResult {
        drm_protected: parsed.drm_protected,
        total_duration_secs: parsed.total_duration_secs,
        has_audio,
        audio_options: parsed.audio_tracks.iter().map(|t| serde_json::json!({
            "id": t.id, "bandwidth": t.bandwidth, "label": format!("{} {} {}", t.bandwidth.map(|b| format!("{} kbps", b / 1000)).unwrap_or_default(), t.codecs.as_deref().unwrap_or(""), t.id)
        })).collect(),
        variants,
    })
}

fn resolve_dash_output_name(req_filename: Option<&str>, url: &str, audio_only: bool) -> String {
    let ext = if audio_only { "m4a" } else { "mp4" };
    let base = req_filename
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| infer_filename_from_url(url));
    let safe = sanitize_filename(&base);
    let low = safe.to_ascii_lowercase();
    if low.ends_with(".mpd") {
        let stem = &safe[..safe.len() - 4];
        format!("{}.{}", if stem.is_empty() { "video" } else { stem }, ext)
    } else if low.ends_with(".mp4") || low.ends_with(".m4a") || low.ends_with(".mkv") {
        safe
    } else {
        format!("{}.{}", safe, ext)
    }
}

/// Download a segmented DASH track (`init_url` + N segments) concurrently and concatenate into `out_path`.
#[allow(clippy::too_many_arguments)]
async fn download_segmented_dash_track(
    client: Arc<Client>,
    using_proxy: bool,
    manifest_anchor_url: &str,
    manifest_key: &str,
    init_url: Option<String>,
    segments: Vec<DashSegment>,
    work_dir: &Path,
    prefix: &str,
    out_path: &Path,
    req: &DownloadRequest,
    ua: &str,
    sem: Arc<Semaphore>,
    limiter: Arc<SpeedLimiter>,
    downloaded_bytes: Arc<AtomicU64>,
    completed_segs: Arc<AtomicUsize>,
    active_workers: Arc<AtomicUsize>,
    ctrl_rx: watch::Receiver<ControlSignal>,
) -> Result<(), String> {
    let init_path = if let Some(ref iu) = init_url {
        let _track = sem.acquire().await.map_err(|e| e.to_string())?;
        let _slot = super::budget::permit().await;
        let (resp, _) = send_media_request_safe(
            &client,
            using_proxy,
            req.mcp_owner.is_some(),
            manifest_anchor_url,
            iu,
            ua,
            req.referer.as_deref(),
            req.cookie.as_deref(),
            &req.extra_headers,
            None,
            15,
        )
        .await
        .map_err(|e| format!("拉取 DASH 初始化段失败: {}", e))?;
        if !resp.status().is_success() {
            return Err(format!("DASH 初始化段返回 HTTP {}", resp.status()));
        }
        let bytes = read_bounded_bytes(resp, MAX_MEDIA_SEGMENT_BYTES, 20, "DASH 初始化段").await?;
        let ip = work_dir.join(format!("{}_init.seg", prefix));
        super::media::atomic(&ip, &bytes).map_err(|e| format!("写入初始化段失败: {}", e))?;
        downloaded_bytes.fetch_add(bytes.len() as u64, Ordering::Relaxed);
        Some(ip)
    } else {
        None
    };

    let track_key =
        super::media::manifest_key(manifest_key.as_bytes(), init_path.as_deref(), true)?;
    let seg_count = segments.len();
    let first_err: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let mut handles = tokio::task::JoinSet::new();

    for (idx, seg) in segments.into_iter().enumerate() {
        let permit = match sem.clone().acquire_owned().await {
            Ok(p) => p,
            Err(_) => break,
        };
        while let Some(result) = handles.try_join_next() {
            result.map_err(|_| "视频片段下载中断，请重试".to_string())?;
        }
        if *ctrl_rx.borrow() != ControlSignal::Run || lock_or_recover(&first_err).is_some() {
            drop(permit);
            break;
        }
        let seg_path = work_dir.join(format!("{}_{:06}.seg", prefix, idx));
        let cache_key = super::media::hash(
            format!(
                "{track_key} {prefix} {idx} {} {:?}",
                seg.url, seg.byte_range
            )
            .as_bytes(),
        );
        if let Some(len) = super::media::valid(&seg_path, &cache_key) {
            downloaded_bytes.fetch_add(len, Ordering::Relaxed);
            completed_segs.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        let c_ref = client.clone();
        let req_c = req.clone();
        let ua_c = ua.to_string();
        let anchor_c = manifest_anchor_url.to_string();
        let lim_c = limiter.clone();
        let bytes_c = downloaded_bytes.clone();
        let done_c = completed_segs.clone();
        let act_c = active_workers.clone();
        let err_c = first_err.clone();
        let ctrl_c = ctrl_rx.clone();

        handles.spawn(async move {
            let _permit = permit;
            act_c.fetch_add(1, Ordering::Relaxed);
            struct Dec(Arc<AtomicUsize>);
            impl Drop for Dec {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, Ordering::Relaxed);
                }
            }
            let _dec = Dec(act_c);

            let mut last_err = String::new();
            for attempt in 0..5u32 {
                if *ctrl_c.borrow() != ControlSignal::Run || lock_or_recover(&err_c).is_some() {
                    return;
                }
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
                let data = match resp_res {
                    Ok((r, _)) if r.status().is_success() => {
                        if super::flow::html(&r) {
                            last_err = "网站返回了网页，请回到原网页重新获取视频".into();
                            break;
                        }
                        _buffer = tokio::select! {
                            permit = super::flow::buffer(&r) => permit,
                            _ = cancelled.changed() => return,
                        };
                        match read_bounded_bytes(r, MAX_MEDIA_SEGMENT_BYTES, 20, "DASH 分片").await
                        {
                            Ok(b) => b,
                            Err(e) => {
                                last_err = e;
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
                    Ok((r, _)) => {
                        if matches!(r.status().as_u16(), 429 | 503) {
                            let until = super::flow::defer(&r, req_c.mcp_owner.is_some(), attempt);
                            last_err = format!("网站限流 HTTP {}", r.status());
                            drop(r);
                            drop(slot);
                            if attempt == 4 { break; }
                            tokio::select! {
                                _ = tokio::time::sleep_until(until.into()) => {},
                                _ = cancelled.changed() => return,
                            }
                            continue;
                        }
                        last_err = format!("DASH 分片 #{} 返回 HTTP {}", idx + 1, r.status());
                        if r.status() == StatusCode::NOT_FOUND || r.status() == StatusCode::GONE {
                            break;
                        }
                        drop(slot);
                        tokio::time::sleep(Duration::from_millis(350 * (attempt as u64 + 1))).await;
                        continue;
                    }
                    Err(e) => {
                        last_err = e;
                        if last_err.starts_with("安全拦截") {
                            break;
                        }
                        drop(slot);
                        tokio::time::sleep(Duration::from_millis(350 * (attempt as u64 + 1))).await;
                        continue;
                    }
                };
                drop(slot);
                tokio::select! {
                    _=lim_c.acquire(data.len())=>{},
                    _=cancelled.changed()=>return,
                }
                let store_path = seg_path.clone();
                let store_key = cache_key.clone();
                let store_res = tokio::task::spawn_blocking(move || {
                    super::media::store(&store_path, &store_key, &data)
                        .map(|()| data.len() as u64)
                })
                .await
                .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())));
                let stored_len = match store_res {
                    Ok(n) => n,
                    Err(e) => {
                        last_err = format!("写入 DASH 缓存分片失败: {}", e);
                        break;
                    }
                };
                bytes_c.fetch_add(stored_len, Ordering::Relaxed);
                done_c.fetch_add(1, Ordering::Relaxed);
                return;
            }
            let mut g = lock_or_recover(&err_c);
            if g.is_none() {
                *g = Some(if last_err.is_empty() {
                    format!("DASH 分片 #{} 下载失败", idx + 1)
                } else {
                    last_err
                });
            }
        });
    }

    while let Some(result) = handles.join_next().await {
        result.map_err(|_| "视频片段下载中断，请重试".to_string())?;
    }

    if *ctrl_rx.borrow() != ControlSignal::Run {
        return Err("下载已取消".to_string());
    }
    if let Some(e) = lock_or_recover(&first_err).clone() {
        return Err(e);
    }

    // Concatenate init + segments sequentially into `out_path`
    if out_path.is_symlink() {
        return Err("轨道缓存路径不安全".into());
    }
    {
        let out_c = out_path.to_path_buf();
        let work_c = work_dir.to_path_buf();
        let prefix_c = prefix.to_string();
        let init_c = init_path.clone();
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            let out_file =
                File::create(&out_c).map_err(|e| format!("创建轨道文件失败: {}", e))?;
            let mut writer = BufWriter::with_capacity(512 * 1024, out_file);
            let mut buf = vec![0u8; 512 * 1024];
            let mut expected_len = 0_u64;
            let mut append = |src: &Path| -> Result<(), String> {
                let f = File::open(src).map_err(|e| format!("打开分片失败: {}", e))?;
                let len = f.metadata().map_err(|e| e.to_string())?.len();
                if len == 0 {
                    return Err("视频缺少片段，无法完整保存。请重试。".into());
                }
                expected_len += len;
                let mut r = f;
                loop {
                    let n = r
                        .read(&mut buf)
                        .map_err(|e| format!("读取分片失败: {}", e))?;
                    if n == 0 {
                        break;
                    }
                    writer
                        .write_all(&buf[..n])
                        .map_err(|e| format!("写入轨道文件失败: {}", e))?;
                }
                Ok(())
            };
            if let Some(ref ip) = init_c {
                append(ip)?;
            }
            for idx in 0..seg_count {
                let sp = work_c.join(format!("{}_{:06}.seg", prefix_c, idx));
                append(&sp)?;
            }
            writer
                .flush()
                .map_err(|e| format!("刷新轨道文件失败: {}", e))?;
            if expected_len == 0
                || fs::metadata(&out_c).map_err(|e| e.to_string())?.len() != expected_len
            {
                return Err("视频缺少片段，无法完整保存。请重试。".into());
            }
            Ok(())
        })
        .await
        .map_err(|e| format!("合并轨道任务异常: {}", e))??;
    }
    Ok(())
}

/// Download a general MPEG-DASH (`.mpd`) stream:
/// - Supports `SegmentBase` (single-file), `SegmentTemplate` (`$Number$`/`$Time$`/`SegmentTimeline`), and `SegmentList`
/// - Concurrently pulls best (or user-selected `variant_id`) video track + best audio track
/// - Losslessly muxes into a single playable `.mp4` with audio via FFmpeg (if present) or pure-Rust `mp4mux`!
pub async fn run_dash_download(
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

    {
        let mut snap = lock_or_recover(&snapshot_lock);
        snap.status = TaskStatus::Running;
        snap.error = None;
        snap.url_expired = false;
        snap.protocol = Some("DASH 解析中".to_string());
    }

    let (xml, final_url, proto_label) = fetch_mpd_text(
        &mut client,
        &cfg,
        &manifest_anchor_url,
        &req.url,
        &ua,
        req.referer.as_deref(),
        req.cookie.as_deref(),
        &req.extra_headers,
    )
    .await
    .map_err(|e| {
        let msg = format!("拉取 DASH MPD 清单失败: {}", e);
        let mut snap = lock_or_recover(&snapshot_lock);
        snap.status = TaskStatus::Failed;
        snap.error = Some(msg.clone());
        msg
    })?;

    let parsed = parse_mpd(&manifest_anchor_url, &final_url, &xml).map_err(|e| {
        let mut snap = lock_or_recover(&snapshot_lock);
        snap.status = TaskStatus::Failed;
        snap.error = Some(e.clone());
        e
    })?;

    if parsed.drm_protected {
        let msg = "该 DASH 视频受 DRM 版权保护（Widevine/PlayReady/CENC），不支持绕过 DRM 下载"
            .to_string();
        let mut snap = lock_or_recover(&snapshot_lock);
        snap.status = TaskStatus::Failed;
        snap.error = Some(msg.clone());
        return Err(msg);
    }

    // Pick requested variant_id or default highest quality video + best audio
    let pair = req
        .variant_id
        .as_deref()
        .and_then(|v| v.strip_prefix("tracks:"))
        .and_then(|v| serde_json::from_str::<[String; 2]>(v).ok());
    let video_id = pair.as_ref().map(|p| &p[0]).or(req.variant_id.as_ref());
    let chosen_video = if let Some(vid) = video_id {
        parsed
            .video_tracks
            .iter()
            .find(|t| t.id == *vid)
            .cloned()
            .ok_or("所选画质已失效，请刷新页面重新选择")?
            .into()
    } else {
        parsed.video_tracks.first().cloned()
    };
    let chosen_audio = if let Some([_, audio]) = pair {
        Some(
            parsed
                .audio_tracks
                .iter()
                .find(|t| t.id == audio)
                .cloned()
                .ok_or("所选音轨已失效，请刷新页面重新选择")?,
        )
    } else {
        parsed.audio_tracks.first().cloned()
    };

    // Fast path: SingleFile DASH (SegmentBase / direct BaseURL .m4s/.mp4) -> reuse full Range engine!
    match (&chosen_video, &chosen_audio) {
        (
            Some(DashTrack {
                source: DashTrackSource::SingleFile { url: v_url },
                ..
            }),
            Some(DashTrack {
                source: DashTrackSource::SingleFile { url: a_url },
                ..
            }),
        ) => {
            validate_media_subresource_url_async(&manifest_anchor_url, v_url, using_proxy).await?;
            validate_media_subresource_url_async(&manifest_anchor_url, a_url, using_proxy).await?;
            let (v_ck, v_extra) = scope_media_credentials(
                &manifest_anchor_url,
                v_url,
                req.cookie.as_deref(),
                &req.extra_headers,
            );
            let (a_ck, a_extra) =
                scope_media_credentials(&manifest_anchor_url, a_url, v_ck, &v_extra);
            append_log(&format!(
                "[{}] DASH SingleFile dual-track ({} + {}) -> run_dual_av_download",
                task_id, v_url, a_url
            ));
            let mut sub_req = req.clone();
            sub_req.url = v_url.clone();
            sub_req.audio_url = None;
            sub_req.cookie = a_ck.map(|s| s.to_string());
            sub_req.extra_headers = a_extra;
            sub_req.filename = Some(resolve_dash_output_name(
                req.filename.as_deref(),
                &req.url,
                false,
            ));
            return run_dual_av_download(
                task_id,
                sub_req,
                a_url.clone(),
                cfg,
                snapshot_lock,
                ctrl_rx,
            )
            .await;
        }
        (
            Some(DashTrack {
                source: DashTrackSource::SingleFile { url: v_url },
                ..
            }),
            None,
        ) => {
            validate_media_subresource_url_async(&manifest_anchor_url, v_url, using_proxy).await?;
            let (ck, extra) = scope_media_credentials(
                &manifest_anchor_url,
                v_url,
                req.cookie.as_deref(),
                &req.extra_headers,
            );
            let mut sub_req = req.clone();
            sub_req.url = v_url.clone();
            sub_req.cookie = ck.map(|s| s.to_string());
            sub_req.extra_headers = extra;
            sub_req.filename = Some(resolve_dash_output_name(
                req.filename.as_deref(),
                &req.url,
                false,
            ));
            let cp = super::media::http_checkpoint(&task_id, &sub_req);
            return run_http_download(task_id, sub_req, cfg, snapshot_lock, ctrl_rx, cp).await;
        }
        (
            None,
            Some(DashTrack {
                source: DashTrackSource::SingleFile { url: a_url },
                ..
            }),
        ) => {
            validate_media_subresource_url_async(&manifest_anchor_url, a_url, using_proxy).await?;
            let (ck, extra) = scope_media_credentials(
                &manifest_anchor_url,
                a_url,
                req.cookie.as_deref(),
                &req.extra_headers,
            );
            let mut sub_req = req.clone();
            sub_req.url = a_url.clone();
            sub_req.cookie = ck.map(|s| s.to_string());
            sub_req.extra_headers = extra;
            sub_req.filename = Some(resolve_dash_output_name(
                req.filename.as_deref(),
                &req.url,
                true,
            ));
            let cp = super::media::http_checkpoint(&task_id, &sub_req);
            return run_http_download(task_id, sub_req, cfg, snapshot_lock, ctrl_rx, cp).await;
        }
        _ => {}
    }

    // Segmented DASH (SegmentTemplate / SegmentList)
    let audio_only = chosen_video.is_none();
    let mut final_filename = resolve_dash_output_name(req.filename.as_deref(), &req.url, audio_only);
    if chosen_audio.is_none() {
        if let Some(DashTrack { source: DashTrackSource::Segmented { init_url: None, segments }, .. }) = &chosen_video {
            if segments.iter().all(|s| s.url.split('?').next().unwrap_or("").ends_with(".ts")) {
                final_filename = Path::new(&final_filename).with_extension("ts").to_string_lossy().into_owned();
            }
        }
    }
    let work_dir = req.save_dir.join(format!(".turbodl-dash-{}", task_id));
    super::media::prepare(&work_dir, &task_id)?;
    let manifest_key = super::media::manifest_key(
        xml.as_bytes(),
        None,
        !xml.to_ascii_lowercase().contains("dynamic"),
    )?;

    let v_seg_total = match chosen_video.as_ref().map(|t| &t.source) {
        Some(DashTrackSource::Segmented { segments, .. }) => segments.len(),
        Some(DashTrackSource::SingleFile { .. }) => 1,
        None => 0,
    };
    let a_seg_total = match chosen_audio.as_ref().map(|t| &t.source) {
        Some(DashTrackSource::Segmented { segments, .. }) => segments.len(),
        Some(DashTrackSource::SingleFile { .. }) => 1,
        None => 0,
    };
    let all_seg_total = (v_seg_total + a_seg_total).max(1);

    {
        let mut snap = lock_or_recover(&snapshot_lock);
        snap.effective_url = final_url;
        snap.filename = final_filename.clone();
        snap.protocol = Some(format!("DASH · {}", proto_label));
    }

    let concurrency = req.max_threads.clamp(1, 32).min(super::budget::share());
    // Let either track borrow idle slots while preserving the combined task limit.
    let track_slots = Arc::new(Semaphore::new(concurrency));
    let limiter = Arc::new(SpeedLimiter::new(req.speed_limit_bps, cfg.speed_limit_bps));
    let downloaded_bytes = Arc::new(AtomicU64::new(0));
    let completed_segs = Arc::new(AtomicUsize::new(0));
    let active_workers = Arc::new(AtomicUsize::new(0));
    let client_arc = Arc::new(client);

    // Live progress ticker while tracks download
    let tick_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let tick_done_c = tick_done.clone();
    let tick_snap = snapshot_lock.clone();
    let tick_bytes = downloaded_bytes.clone();
    let tick_segs = completed_segs.clone();
    let tick_act = active_workers.clone();
    let ticker = tokio::spawn(async move {
        let mut last_t = Instant::now();
        let mut last_b = 0u64;
        let mut samples: VecDeque<u64> = VecDeque::with_capacity(20);
        while !tick_done_c.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(120)).await;
            let cur_b = tick_bytes.load(Ordering::Relaxed);
            let done_s = tick_segs.load(Ordering::Relaxed);
            let act = tick_act.load(Ordering::Relaxed);
            let now = Instant::now();
            let dt = now.duration_since(last_t).as_secs_f64();
            if dt >= 0.2 {
                let inst = ((cur_b.saturating_sub(last_b) as f64) / dt).round() as u64;
                last_b = cur_b;
                last_t = now;
                samples.push_front(inst);
                if samples.len() > 20 {
                    samples.pop_back();
                }
            }
            let est_total = if done_s > 0 {
                ((cur_b as f64 / done_s as f64) * all_seg_total as f64).round() as u64
            } else {
                0
            };
            let mut snap = lock_or_recover(&tick_snap);
            snap.downloaded = cur_b;
            snap.total_size = if est_total > 0 {
                Some(est_total.max(cur_b))
            } else {
                None
            };
            snap.speed_bps = weighted_speed(&samples);
            snap.active_threads = act;
            snap.segments = vec![SegmentView {
                id: 0,
                start: 0,
                end: all_seg_total.saturating_sub(1) as u64,
                done: done_s.min(all_seg_total) as u64,
                state: if done_s >= all_seg_total {
                    SegmentState::Finished
                } else {
                    SegmentState::Downloading
                },
            }];
        }
    });

    let video_out = work_dir.join("video.m4s");
    let audio_out = work_dir.join("audio.m4s");

    let v_fut = async {
        match chosen_video {
            Some(DashTrack {
                source: DashTrackSource::Segmented { init_url, segments },
                ..
            }) => {
                download_segmented_dash_track(
                    client_arc.clone(),
                    using_proxy,
                    &manifest_anchor_url,
                    &manifest_key,
                    init_url,
                    segments,
                    &work_dir,
                    "v",
                    &video_out,
                    &req,
                    &ua,
                    track_slots.clone(),
                    limiter.clone(),
                    downloaded_bytes.clone(),
                    completed_segs.clone(),
                    active_workers.clone(),
                    ctrl_rx.clone(),
                )
                .await?;
                Ok::<Option<PathBuf>, String>(Some(video_out.clone()))
            }
            Some(DashTrack {
                source: DashTrackSource::SingleFile { url },
                ..
            }) => {
                download_segmented_dash_track(
                    client_arc.clone(),
                    using_proxy,
                    &manifest_anchor_url,
                    &manifest_key,
                    None,
                    vec![DashSegment {
                        url,
                        byte_range: None,
                    }],
                    &work_dir,
                    "v",
                    &video_out,
                    &req,
                    &ua,
                    track_slots.clone(),
                    limiter.clone(),
                    downloaded_bytes.clone(),
                    completed_segs.clone(),
                    active_workers.clone(),
                    ctrl_rx.clone(),
                )
                .await?;
                Ok(Some(video_out.clone()))
            }
            None => Ok(None),
        }
    };

    let a_fut = async {
        match chosen_audio {
            Some(DashTrack {
                source: DashTrackSource::Segmented { init_url, segments },
                ..
            }) => {
                download_segmented_dash_track(
                    client_arc.clone(),
                    using_proxy,
                    &manifest_anchor_url,
                    &manifest_key,
                    init_url,
                    segments,
                    &work_dir,
                    "a",
                    &audio_out,
                    &req,
                    &ua,
                    track_slots.clone(),
                    limiter.clone(),
                    downloaded_bytes.clone(),
                    completed_segs.clone(),
                    active_workers.clone(),
                    ctrl_rx.clone(),
                )
                .await?;
                Ok::<Option<PathBuf>, String>(Some(audio_out.clone()))
            }
            Some(DashTrack {
                source: DashTrackSource::SingleFile { url },
                ..
            }) => {
                download_segmented_dash_track(
                    client_arc.clone(),
                    using_proxy,
                    &manifest_anchor_url,
                    &manifest_key,
                    None,
                    vec![DashSegment {
                        url,
                        byte_range: None,
                    }],
                    &work_dir,
                    "a",
                    &audio_out,
                    &req,
                    &ua,
                    track_slots.clone(),
                    limiter.clone(),
                    downloaded_bytes.clone(),
                    completed_segs.clone(),
                    active_workers.clone(),
                    ctrl_rx.clone(),
                )
                .await?;
                Ok(Some(audio_out.clone()))
            }
            None => Ok(None),
        }
    };

    let (v_res, a_res) = tokio::join!(v_fut, a_fut);
    tick_done.store(true, Ordering::Relaxed);
    ticker.abort();

    if *ctrl_rx.borrow() == ControlSignal::Cancel {
        let mut snap = lock_or_recover(&snapshot_lock);
        snap.status = TaskStatus::Cancelled;
        snap.active_threads = 0;
        snap.speed_bps = 0;
        return Err("下载已取消".to_string());
    }

    let v_path = match v_res {
        Ok(p) => p,
        Err(e) => {
            let mut snap = lock_or_recover(&snapshot_lock);
            snap.status = TaskStatus::Failed;
            snap.active_threads = 0;
            snap.speed_bps = 0;
            snap.error = Some(e.clone());
            return Err(e);
        }
    };
    let a_path = match a_res {
        Ok(p) => p,
        Err(e) => {
            let mut snap = lock_or_recover(&snapshot_lock);
            snap.status = TaskStatus::Failed;
            snap.active_threads = 0;
            snap.speed_bps = 0;
            snap.error = Some(e.clone());
            return Err(e);
        }
    };

    let combined_bytes = v_path
        .as_ref()
        .and_then(|p| fs::metadata(p).ok())
        .map(|m| m.len())
        .unwrap_or(0)
        + a_path
            .as_ref()
            .and_then(|p| fs::metadata(p).ok())
            .map(|m| m.len())
            .unwrap_or(0);

    let use_handover = should_use_browser_handover(
        req.browser_handover,
        req.handover_max_bytes,
        Some(combined_bytes),
    );
    if let Err(space_err) = check_disk_space(&req.save_dir, combined_bytes, 0, use_handover) {
        let mut snap = lock_or_recover(&snapshot_lock);
        snap.status = TaskStatus::Failed;
        snap.error = Some(space_err.clone());
        return Err(space_err);
    }

    let target_dir = if use_handover {
        req.save_dir
            .join(".turbodl-staging")
            .join(uuid::Uuid::new_v4().to_string()[..8].to_string())
    } else {
        req.save_dir.clone()
    };
    fs::create_dir_all(&target_dir).map_err(|e| format!("创建目标目录失败: {}", e))?;
    let final_path = unique_target_path(&target_dir, &final_filename);
    let temp_out = work_dir.join(format!("output.{}.tmp", uuid::Uuid::new_v4()));

    let proto_done = match (v_path, a_path) {
        (Some(vp), Some(ap)) => {
            {
                let mut snap = lock_or_recover(&snapshot_lock);
                snap.protocol = Some("DASH 合成 MP4...".to_string());
                snap.active_threads = 0;
                snap.speed_bps = 0;
            }
            let out_c = temp_out.clone();
            let engine = tokio::task::spawn_blocking(move || mux_av_to_mp4(&vp, &ap, &out_c))
                .await
                .map_err(|e| format!("DASH 合流线程异常: {}", e))?
                .map_err(|e| {
                    let _ = fs::remove_file(&temp_out);
                    let mut snap = lock_or_recover(&snapshot_lock);
                    snap.status = TaskStatus::Failed;
                    snap.error = Some(format!("DASH 音视频合成 MP4 失败: {}", e));
                    format!("DASH 音视频合成 MP4 失败: {}", e)
                })?;
            format!("DASH · {}", engine)
        }
        (Some(only), None) | (None, Some(only)) => {
            if fs::rename(&only, &temp_out).is_err() {
                fs::copy(&only, &temp_out).map_err(|e| format!("保存 DASH 文件失败: {}", e))?;
            }
            "DASH · MP4".to_string()
        }
        (None, None) => {
            return Err("未获取到有效音视频流".to_string());
        }
    };

    if *ctrl_rx.borrow() != ControlSignal::Run {
        return Err("DASH 合并已中断".into());
    }
    if fs::metadata(&temp_out).map_err(|e| e.to_string())?.len() == 0 {
        return Err("视频缺少片段，无法完整保存。请重试。".into());
    }
    let final_done = finalize_file(&temp_out, &final_path)?;
    let _ = fs::remove_dir_all(&work_dir);
    delete_checkpoint_disk(&task_id);

    let final_len = fs::metadata(&final_done)
        .map(|m| m.len())
        .unwrap_or(combined_bytes);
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
        snap.protocol = Some(proto_done);
        snap.segments = vec![SegmentView {
            id: 0,
            start: 0,
            end: final_len.saturating_sub(1),
            done: final_len,
            state: SegmentState::Finished,
        }];
    }

    Ok(DownloadOutcome::Completed {
        path: final_done,
        used_handover: use_handover,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_mpd_segment_template_timeline_and_drm() {
        assert_eq!(parse_iso8601_duration("PT1H2M3.5S"), Some(3723.5));
        assert_eq!(parse_iso8601_duration("PT10S"), Some(10.0));
        assert_eq!(
            expand_dash_template(
                "seg_$RepresentationID$_$Number%04d$_$Time$.m4s",
                "v1080",
                4000,
                7,
                12000
            ),
            "seg_v1080_0007_12000.m4s"
        );

        let mpd_xml = r#"<?xml version="1.0" encoding="utf-8"?>
        <MPD mediaPresentationDuration="PT8S" xmlns="urn:mpeg:dash:schema:mpd:2011">
          <Period>
            <AdaptationSet mimeType="video/mp4">
              <SegmentTemplate timescale="1000" initialization="init_$RepresentationID$.mp4" media="chunk_$RepresentationID$_$Number%03d$.m4s" startNumber="1">
                <SegmentTimeline>
                  <S t="0" d="4000" r="1"/>
                </SegmentTimeline>
              </SegmentTemplate>
              <Representation id="720p" width="1280" height="720" bandwidth="2000000" codecs="avc1.64001f"/>
              <Representation id="1080p" width="1920" height="1080" bandwidth="4500000" codecs="avc1.640028"/>
            </AdaptationSet>
            <AdaptationSet mimeType="audio/mp4">
              <SegmentTemplate timescale="48000" duration="192000" initialization="init_$RepresentationID$.mp4" media="chunk_$RepresentationID$_$Number$.m4s" startNumber="1"/>
              <Representation id="aac" bandwidth="128000" codecs="mp4a.40.2"/>
            </AdaptationSet>
          </Period>
        </MPD>"#;

        let parsed = parse_mpd(
            "https://cdn.example.com/dash/stream.mpd",
            "https://cdn.example.com/dash/stream.mpd",
            mpd_xml,
        )
        .unwrap();
        assert!(!parsed.drm_protected);
        assert_eq!(parsed.video_tracks.len(), 2);
        assert_eq!(parsed.video_tracks[0].id, "1080p");
        assert_eq!(parsed.audio_tracks.len(), 1);

        match &parsed.video_tracks[0].source {
            DashTrackSource::Segmented { init_url, segments } => {
                assert_eq!(
                    init_url.as_deref(),
                    Some("https://cdn.example.com/dash/init_1080p.mp4")
                );
                assert_eq!(segments.len(), 2);
                assert_eq!(
                    segments[0].url,
                    "https://cdn.example.com/dash/chunk_1080p_001.m4s"
                );
                assert_eq!(
                    segments[1].url,
                    "https://cdn.example.com/dash/chunk_1080p_002.m4s"
                );
            }
            _ => panic!("expected segmented video"),
        }

        // DRM detection check
        let drm_xml = r#"<MPD mediaPresentationDuration="PT10S"><Period><AdaptationSet mimeType="video/mp4"><ContentProtection schemeIdUri="urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed"/><Representation id="v1" bandwidth="1000"><BaseURL>v.mp4</BaseURL></Representation></AdaptationSet></Period></MPD>"#;
        let drm_parsed = parse_mpd(
            "https://cdn.example.com/drm.mpd",
            "https://cdn.example.com/drm.mpd",
            drm_xml,
        )
        .unwrap();
        assert!(drm_parsed.drm_protected);
    }

    #[tokio::test]
    async fn test_dash_end_to_end_segmented_dual_track_mux_to_mp4() {
        use axum::response::IntoResponse;
        use axum::routing::get;
        use axum::Router;
        use tokio::net::TcpListener;

        fn make_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
            let len = (8 + payload.len()) as u32;
            let mut out = Vec::with_capacity(len as usize);
            out.extend_from_slice(&len.to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(payload);
            out
        }
        fn wrap(kind: &[u8; 4], parts: &[&[u8]]) -> Vec<u8> {
            let payload: usize = parts.iter().map(|p| p.len()).sum();
            let mut out = Vec::with_capacity(8 + payload);
            out.extend_from_slice(&((8 + payload) as u32).to_be_bytes());
            out.extend_from_slice(kind);
            for p in parts {
                out.extend_from_slice(p);
            }
            out
        }
        fn make_init(timescale: u32) -> Vec<u8> {
            let ftyp = make_box(b"ftyp", b"iso5\x00\x00\x00\x01iso5dash");
            let mut mvhd_p = vec![0u8; 100];
            mvhd_p[12..16].copy_from_slice(&1000u32.to_be_bytes());
            mvhd_p[16..20].copy_from_slice(&4000u32.to_be_bytes());
            mvhd_p[96..100].copy_from_slice(&2u32.to_be_bytes());
            let mvhd = make_box(b"mvhd", &mvhd_p);
            let mut tkhd_p = vec![0u8; 84];
            tkhd_p[12..16].copy_from_slice(&1u32.to_be_bytes());
            let tkhd = make_box(b"tkhd", &tkhd_p);
            let mut mdhd_p = vec![0u8; 24];
            mdhd_p[12..16].copy_from_slice(&timescale.to_be_bytes());
            let mdia = wrap(b"mdia", &[&make_box(b"mdhd", &mdhd_p)]);
            let trak = wrap(b"trak", &[&tkhd, &mdia]);
            let mut trex_p = vec![0u8; 24];
            trex_p[4..8].copy_from_slice(&1u32.to_be_bytes());
            trex_p[8..12].copy_from_slice(&1u32.to_be_bytes());
            let mvex = wrap(b"mvex", &[&make_box(b"trex", &trex_p)]);
            let moov = wrap(b"moov", &[&mvhd, &trak, &mvex]);
            [ftyp, moov].concat()
        }
        fn make_frag(seq: u32, dt: u32, marker: u8) -> Vec<u8> {
            let mut mfhd_p = vec![0u8; 8];
            mfhd_p[4..8].copy_from_slice(&seq.to_be_bytes());
            let mut tfhd_p = vec![0u8; 8];
            tfhd_p[4..8].copy_from_slice(&1u32.to_be_bytes());
            let mut tfdt_p = vec![0u8; 8];
            tfdt_p[4..8].copy_from_slice(&dt.to_be_bytes());
            let traf = wrap(
                b"traf",
                &[&make_box(b"tfhd", &tfhd_p), &make_box(b"tfdt", &tfdt_p)],
            );
            let moof = wrap(b"moof", &[&make_box(b"mfhd", &mfhd_p), &traf]);
            let mdat = make_box(b"mdat", &[marker; 64]);
            [moof, mdat].concat()
        }

        let v_init = Arc::new(make_init(1000));
        let a_init = Arc::new(make_init(48000));
        let v_seg1 = Arc::new(make_frag(1, 0, 0x11));
        let a_seg1 = Arc::new(make_frag(1, 0, 0x22));

        let vi = v_init.clone();
        let ai = a_init.clone();
        let vs = v_seg1.clone();
        let as_ = a_seg1.clone();

        let app = Router::new()
            .route(
                "/manifest.mpd",
                get(|| async {
                    r#"<?xml version="1.0"?>
                    <MPD mediaPresentationDuration="PT4S">
                      <Period>
                        <AdaptationSet mimeType="video/mp4">
                          <SegmentTemplate timescale="1000" duration="4000" initialization="/init_$RepresentationID$.mp4" media="/seg_$RepresentationID$_$Number$.m4s" startNumber="1"/>
                          <Representation id="v1080" width="1920" height="1080" bandwidth="4000000" codecs="avc1.640028"/>
                        </AdaptationSet>
                        <AdaptationSet mimeType="audio/mp4">
                          <SegmentTemplate timescale="48000" duration="192000" initialization="/init_$RepresentationID$.mp4" media="/seg_$RepresentationID$_$Number$.m4s" startNumber="1"/>
                          <Representation id="a256" bandwidth="256000" codecs="mp4a.40.2"/>
                          <Representation id="a128" bandwidth="128000" codecs="mp4a.40.2"/>
                        </AdaptationSet>
                      </Period>
                    </MPD>"#
                }),
            )
            .route("/init_v1080.mp4", get(move || { let b = vi.clone(); async move { b.as_ref().clone().into_response() } }))
            .route("/init_a128.mp4", get(move || { let b = ai.clone(); async move { b.as_ref().clone().into_response() } }))
            .route("/seg_v1080_1.m4s", get(move || { let b = vs.clone(); async move { b.as_ref().clone().into_response() } }))
            .route("/seg_a128_1.m4s", get(move || { let b = as_.clone(); async move { b.as_ref().clone().into_response() } }));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let tmp = std::env::temp_dir().join(format!("turbo_dl_dash_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&tmp).unwrap();
        let mut cfg = AppConfig::default();
        cfg.proxy_mode = "none".to_string();

        // 1. Inspect MPD
        let inspect = inspect_dash_mpd(
            &cfg,
            &format!("http://{}/manifest.mpd", addr),
            None,
            None,
            None,
            &HashMap::new(),
        )
        .await
        .unwrap();
        assert!(!inspect.drm_protected);
        assert!(inspect.has_audio);
        assert_eq!(inspect.variants.len(), 1);
        assert_eq!(inspect.variants[0].id, "v1080");
        assert_eq!(inspect.audio_options.len(), 2);

        // 2. Download & mux into playable dual-track MP4
        let req = DownloadRequest {
            url: format!("http://{}/manifest.mpd", addr),
            original_url: None,
            audio_url: None,
            mcp_owner: None,
            manifest_kind: None,
            variant_id: Some(r#"tracks:["v1080","a128"]"#.to_string()),
            sha256: None,
            mirrors: Vec::new(),
            filename: Some("dash_movie".to_string()),
            save_dir: tmp.clone(),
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
            "dash-e2e".to_string(),
            &req,
        )));
        let (_tx, rx) = watch::channel(ControlSignal::Run);
        let outcome = run_dash_download("dash-e2e".to_string(), req, cfg, snap.clone(), rx)
            .await
            .expect("DASH dual-track download & mux should succeed");
        let out_path = match outcome {
            DownloadOutcome::Completed { path, .. } => path,
            DownloadOutcome::Paused(_) => panic!("unexpected pause"),
        };
        assert!(out_path.to_string_lossy().ends_with(".mp4"));
        let out_bytes = fs::read(&out_path).unwrap();
        // Verify merged MP4 starts with ftyp and contains 2 tracks (video + audio)
        assert_eq!(&out_bytes[4..8], b"ftyp");
        assert!(out_bytes.windows(4).filter(|w| *w == b"trak").count() == 2);
        assert_eq!(lock_or_recover(&snap).status, TaskStatus::Finished);

        srv.abort();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_dash_ssrf_xml_depth_and_segment_limit_rejected() {
        // 1. Public MPD referencing cloud metadata via BaseURL -> SSRF blocked
        let ssrf_mpd = r#"<MPD mediaPresentationDuration="PT4S"><BaseURL>http://169.254.169.254/latest/</BaseURL><Period><AdaptationSet mimeType="video/mp4"><Representation id="v1" bandwidth="1000"><BaseURL>meta-data</BaseURL></Representation></AdaptationSet></Period></MPD>"#;
        let err = parse_mpd(
            "https://public.example.com/video.mpd",
            "https://public.example.com/video.mpd",
            ssrf_mpd,
        )
        .unwrap_err();
        assert!(err.starts_with("安全拦截"), "unexpected err: {}", err);

        // 2. Multiple <S> elements exceeding global 20,000 segment cap -> rejected
        let bomb_mpd = r#"<MPD mediaPresentationDuration="PT100000S"><Period><AdaptationSet mimeType="video/mp4"><SegmentTemplate timescale="1" media="seg_$Number$.m4s"><SegmentTimeline><S t="0" d="1" r="15000"/><S d="1" r="15000"/></SegmentTimeline></SegmentTemplate><Representation id="v1" bandwidth="1000"/></AdaptationSet></Period></MPD>"#;
        let bomb_err = parse_mpd(
            "https://public.example.com/bomb.mpd",
            "https://public.example.com/bomb.mpd",
            bomb_mpd,
        )
        .unwrap_err();
        assert!(
            bomb_err.contains("超过安全上限"),
            "unexpected err: {}",
            bomb_err
        );

        // 3. Deeply nested XML (> 64 levels) -> rejected
        let mut deep_xml = String::new();
        for _ in 0..80 {
            deep_xml.push_str("<a>");
        }
        for _ in 0..80 {
            deep_xml.push_str("</a>");
        }
        let depth_err = parse_xml_document(&deep_xml).unwrap_err();
        assert!(
            depth_err.contains("超过安全上限"),
            "unexpected err: {}",
            depth_err
        );
    }
}
