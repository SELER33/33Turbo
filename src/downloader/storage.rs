use super::types::{ResumeCheckpoint, SegmentState, SharedTask};
use super::CRASH_ROLLBACK_BYTES;
use crate::security::lock_or_recover;
use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Format bytes concisely for user-facing error messages.
pub fn format_bytes_human(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KB", b / KIB)
    } else {
        format!("{} B", bytes)
    }
}

/// Query free disk space available to the current user for `dir` (zero third-party crate dependencies).
#[cfg(windows)]
pub fn available_disk_space(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(
            lpDirectoryName: *const u16,
            lpFreeBytesAvailableToCaller: *mut u64,
            lpTotalNumberOfBytes: *mut u64,
            lpTotalNumberOfFreeBytes: *mut u64,
        ) -> i32;
    }

    let mut probe = dir.to_path_buf();
    while !probe.exists() {
        if !probe.pop() {
            break;
        }
    }
    if !probe.exists() {
        return None;
    }
    let wide: Vec<u16> = probe
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut avail: u64 = 0;
    let mut total: u64 = 0;
    let mut free: u64 = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, &mut free)
    };
    if ok != 0 {
        Some(avail)
    } else {
        None
    }
}

#[cfg(not(windows))]
pub fn available_disk_space(_dir: &Path) -> Option<u64> {
    None
}

/// Pre-check target volume free space before allocating `.turbodl`.
/// Direct write needs `(total - existing_alloc) + 16 MiB`; browser handover (`<= 1 GiB`) needs `2 * total - existing_alloc + 16 MiB`.
pub fn check_disk_space(
    save_dir: &Path,
    total_size: u64,
    existing_temp_bytes: u64,
    use_handover: bool,
) -> Result<(), String> {
    let Some(avail) = available_disk_space(save_dir) else {
        return Ok(());
    };
    check_disk_space_against(avail, total_size, existing_temp_bytes, use_handover)
}

pub(super) fn check_disk_space_against(
    avail_bytes: u64,
    total_size: u64,
    existing_temp_bytes: u64,
    use_handover: bool,
) -> Result<(), String> {
    const BUFFER_BYTES: u64 = 16 * 1024 * 1024;
    let gross = if use_handover {
        total_size.saturating_mul(2)
    } else {
        total_size
    };
    let needed = gross
        .saturating_sub(existing_temp_bytes)
        .saturating_add(BUFFER_BYTES);
    if avail_bytes < needed {
        let mode_note = if use_handover {
            "含浏览器回环双倍缓冲"
        } else {
            "直落磁盘模式"
        };
        return Err(format!(
            "磁盘剩余空间不足：目标磁盘仅剩 {}，本次下载需要至少 {}（{}）",
            format_bytes_human(avail_bytes),
            format_bytes_human(needed),
            mode_note
        ));
    }
    Ok(())
}


pub fn checkpoints_dir() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".turbo-dl")
        .join("checkpoints")
}

pub fn checkpoint_file_path(task_id: &str) -> PathBuf {
    checkpoints_dir().join(format!("{}.json", task_id))
}

pub fn save_checkpoint_disk(cp: &ResumeCheckpoint) {
    let dir = checkpoints_dir();
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let dest = checkpoint_file_path(&cp.task_id);
    let tmp = PathBuf::from(format!("{}.tmp", dest.display()));
    if let Ok(json) = serde_json::to_string_pretty(cp) {
        if fs::write(&tmp, json).is_ok() {
            if dest.exists() {
                let _ = fs::remove_file(&dest);
            }
            let _ = fs::rename(&tmp, &dest);
        }
    }
}

pub fn delete_checkpoint_disk(task_id: &str) {
    let dest = checkpoint_file_path(task_id);
    if dest.exists() {
        let _ = fs::remove_file(&dest);
    }
}

/// Apply conservative 64 KiB rollback on incomplete segments when recovering from an unexpected power-off/reboot.
pub fn apply_crash_rollback(cp: &mut ResumeCheckpoint) {
    let mut new_total_done: u64 = 0;
    for seg in &mut cp.segments {
        if seg.state != SegmentState::Finished && seg.done > 0 {
            let back = seg.done.min(CRASH_ROLLBACK_BYTES);
            seg.done -= back;
        }
        new_total_done += seg.done;
    }
    cp.downloaded = new_total_done;
}


pub(super) fn append_log(line: &str) {
    use std::io::Write;
    let dir = dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".turbo-dl");
    let _ = fs::create_dir_all(&dir);
    let path = dir.join("engine.log");
    // Simple log rotation if > 2 MiB
    if let Ok(meta) = fs::metadata(&path) {
        if meta.len() > 2 * 1024 * 1024 {
            let _ = fs::remove_file(&path);
        }
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let _ = writeln!(f, "[{}] {}", ts, line);
    }
}

pub(super) fn cleanup_temp_file(shared: &Arc<Mutex<SharedTask>>) {
    let temp = {
        let mut st = lock_or_recover(&shared);
        st.file = None;
        st.temp_path.clone()
    };
    if let Some(p) = temp {
        let _ = fs::remove_file(p);
    }
}

pub(super) fn finalize_file(tmp: &Path, fin: &Path) -> Result<PathBuf, String> {
    if fin.exists() {
        let _ = fs::remove_file(fin);
    }
    let mut last_err = None;
    for attempt in 0..8 {
        match fs::rename(tmp, fin) {
            Ok(()) => return Ok(fin.to_path_buf()),
            Err(e) => {
                last_err = Some(e);
                if attempt < 7 {
                    std::thread::sleep(Duration::from_millis(80));
                }
            }
        }
    }
    Err(format!(
        "重命名最终文件失败: {}",
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "unknown error".to_string())
    ))
}

#[cfg(windows)]
pub(super) fn write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = file.seek_write(buf, offset)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "failed to write whole buffer",
            ));
        }
        buf = &buf[n..];
        offset += n as u64;
    }
    Ok(())
}

#[cfg(unix)]
pub(super) fn write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    while !buf.is_empty() {
        let n = file.write_at(buf, offset)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "failed to write whole buffer",
            ));
        }
        buf = &buf[n..];
        offset += n as u64;
    }
    Ok(())
}

pub(super) fn weighted_speed(samples: &VecDeque<u64>) -> u64 {
    if samples.is_empty() {
        return 0;
    }
    let mut num: u128 = 0;
    let mut den: u128 = 0;
    let mut weight = samples.len() as u128;
    for &s in samples {
        num += (s as u128) * weight;
        den += weight;
        weight = weight.saturating_sub(1);
    }
    if den == 0 {
        0
    } else {
        (num / den) as u64
    }
}

pub fn infer_filename_from_url(url: &str) -> String {
    let without_query = url.split('?').next().unwrap_or(url);
    let without_frag = without_query.split('#').next().unwrap_or(without_query);
    let last_seg = without_frag
        .rsplit('/')
        .find(|s| !s.is_empty())
        .unwrap_or("download.bin");
    let decoded = percent_decode(last_seg);
    let cleaned = sanitize_filename(&decoded);
    if cleaned.is_empty() {
        "download.bin".to_string()
    } else {
        cleaned
    }
}

pub(super) fn parse_content_disposition(header: &str) -> Option<String> {
    // Support filename*=UTF-8''... and filename="..."
    for part in header.split(';') {
        let trimmed = part.trim();
        let lower = trimmed.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("filename*=") {
            let orig_rest = &trimmed[trimmed.len() - rest.len()..];
            let val = orig_rest
                .split("''")
                .nth(1)
                .unwrap_or(orig_rest)
                .trim_matches('"');
            let decoded = percent_decode(val);
            if !decoded.trim().is_empty() {
                return Some(decoded);
            }
        }
    }
    for part in header.split(';') {
        let trimmed = part.trim();
        let lower = trimmed.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("filename=") {
            let orig_rest = &trimmed[trimmed.len() - rest.len()..];
            let val = orig_rest.trim().trim_matches('"');
            if !val.is_empty() {
                return Some(percent_decode(val));
            }
        }
    }
    None
}

pub(super) fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (from_hex(bytes[i + 1]), from_hex(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn from_hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            _ => c,
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.');
    if trimmed.is_empty() {
        "download.bin".to_string()
    } else {
        trimmed.to_string()
    }
}

pub(crate) fn unique_target_path(dir: &Path, filename: &str) -> PathBuf {
    let base = dir.join(filename);
    if !base.exists() && !PathBuf::from(format!("{}.turbodl", base.display())).exists() {
        return base;
    }
    let stem = Path::new(filename)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("download");
    let ext = Path::new(filename).extension().and_then(|s| s.to_str());
    for i in 1..=9999 {
        let candidate_name = match ext {
            Some(e) => format!("{} ({}).{}", stem, i, e),
            None => format!("{} ({})", stem, i),
        };
        let candidate = dir.join(candidate_name);
        if !candidate.exists()
            && !PathBuf::from(format!("{}.turbodl", candidate.display())).exists()
        {
            return candidate;
        }
    }
    dir.join(format!("{}_{}", uuid::Uuid::new_v4(), filename))
}
