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
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, &mut free) };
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
    let mut safe = cp.clone();
    safe.extra_headers = super::client::strip_sensitive_headers(&safe.extra_headers);
    safe.referer = None;
    if safe.task_id.starts_with("update-")
        || safe.task_id.ends_with("-a")
        || safe.task_id.ends_with("-v")
    {
        safe.url = super::media::clean_url(&safe.url);
        safe.original_url = None;
        safe.effective_url = safe.url.clone();
        safe.referer = None;
        safe.user_agent = None;
        safe.extra_headers.clear();
    }
    if let Ok(json) = serde_json::to_vec(&safe) {
        if let Err(e) =
            crate::vault::seal(&json).and_then(|encrypted| super::media::atomic(&dest, &encrypted))
        {
            append_log(&format!("断点写入失败: {e}"));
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
        let _ = writeln!(f, "[{}] {}", ts, super::media::redact(line));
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

// Publish without replacing a file created between path selection and commit.
#[cfg(windows)]
fn publish(tmp: &Path, fin: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileW(from: *const u16, to: *const u16) -> i32;
    }
    let wide = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    let (a, b) = (wide(tmp), wide(fin));
    // SAFETY: both NUL-terminated buffers live until MoveFileW returns.
    if unsafe { MoveFileW(a.as_ptr(), b.as_ptr()) } == 0 {
        let error = std::io::Error::last_os_error();
        // Count sharing/lock violations even if a later retry succeeds.
        #[cfg(debug_assertions)]
        if std::env::var_os("TURBO_TEST_HOME").is_some()
            && matches!(error.raw_os_error(), Some(32 | 33))
        {
            eprintln!("TURBO_TEST_MOVE_CONFLICT");
        }
        return Err(error);
    }
    Ok(())
}
#[cfg(not(windows))]
fn publish(tmp: &Path, fin: &Path) -> std::io::Result<()> {
    fs::hard_link(tmp, fin)?;
    let _ = fs::remove_file(tmp);
    Ok(())
}

pub(crate) fn finalize_file(tmp: &Path, fin: &Path) -> Result<PathBuf, String> {
    let mut dest = fin.to_path_buf();
    for attempt in 0..8 {
        match publish(tmp, &dest) {
            Ok(()) => return Ok(dest),
            Err(e) if attempt == 7 => {
                return Err(format!("无法保存文件，请关闭占用它的程序后重试：{e}"))
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists || dest.exists() => {
                dest = unique_target_path(
                    fin.parent().ok_or("保存目录无效")?,
                    fin.file_name()
                        .and_then(|n| n.to_str())
                        .ok_or("文件名无效")?,
                );
            }
            Err(_) => std::thread::sleep(Duration::from_millis(80)),
        }
    }
    unreachable!()
}

pub(crate) fn deliver_staged(source: &Path, dest: &Path) -> Result<PathBuf, String> {
    if let Ok(path) = finalize_file(source, dest) {
        return Ok(path);
    }
    let tmp = dest.with_file_name(format!(".{}.partial", uuid::Uuid::new_v4()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(|e| e.to_string())?;
    let copy = (|| -> std::io::Result<()> {
        let mut input = fs::File::open(source)?;
        let expected = input.metadata()?.len();
        let copied = std::io::copy(&mut input, &mut file)?;
        file.sync_all()?;
        if copied != expected || file.metadata()?.len() != expected {
            return Err(std::io::Error::other("文件尚未完整保存"));
        }
        Ok(())
    })();
    drop(file);
    let result = copy
        .map_err(|e| e.to_string())
        .and_then(|_| finalize_file(&tmp, dest));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    } else {
        let _ = fs::remove_file(source);
    }
    result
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

const MAX_FILENAME_CHARS: usize = 180;

fn is_windows_reserved_device_name(stem: &str) -> bool {
    let upper = stem.trim().to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn split_filename_ext(name: &str) -> (&str, &str) {
    let low = name.to_ascii_lowercase();
    for compound in [".tar.gz", ".tar.xz", ".tar.bz2", ".tar.zst"] {
        if low.ends_with(compound) && name.len() > compound.len() {
            let cut = name.len() - compound.len();
            return (&name[..cut], &name[cut..]);
        }
    }
    if let Some(dot) = name.rfind('.') {
        let ext = &name[dot..];
        let ext_chars = ext.chars().count();
        if dot > 0 && ext_chars > 1 && ext_chars <= 16 {
            return (&name[..dot], ext);
        }
    }
    (name, "")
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
    let trimmed = cleaned.trim_matches(|c: char| c == '.' || c.is_whitespace());
    if trimmed.is_empty() {
        return "download.bin".to_string();
    }

    // Preserve extension while truncating overly long filenames (UTF-8 char safe) to stay within Windows MAX_PATH
    let mut safe = if trimmed.chars().count() > MAX_FILENAME_CHARS {
        let (stem, ext) = split_filename_ext(trimmed);
        let ext_chars = ext.chars().count();
        let max_stem = MAX_FILENAME_CHARS.saturating_sub(ext_chars).max(1);
        let trunc_stem: String = stem.chars().take(max_stem).collect();
        let trunc_stem = trunc_stem.trim_end_matches(|c: char| c == '.' || c.is_whitespace());
        if trunc_stem.is_empty() {
            format!("download{}", ext)
        } else {
            format!("{}{}", trunc_stem, ext)
        }
    } else {
        trimmed.to_string()
    };

    // Guard against Windows reserved DOS device names (e.g. CON, NUL, PRN, AUX, COM1..9, LPT1..9),
    // including variants with extensions or trailing spaces before the first dot like `CON.mp4` or `nul .txt`.
    let base_before_dot = safe.split('.').next().unwrap_or(&safe);
    if is_windows_reserved_device_name(base_before_dot) {
        safe = format!("_{}", safe);
        if safe.chars().count() > MAX_FILENAME_CHARS {
            let (stem, ext) = split_filename_ext(&safe);
            let max_stem = MAX_FILENAME_CHARS
                .saturating_sub(ext.chars().count())
                .max(2);
            let trunc_stem: String = stem.chars().take(max_stem).collect();
            safe = format!(
                "{}{}",
                trunc_stem.trim_end_matches(|c: char| c == '.' || c.is_whitespace()),
                ext
            );
        }
    }

    let final_clean = safe.trim_matches(|c: char| c == '.' || c.is_whitespace());
    if final_clean.is_empty() {
        "download.bin".to_string()
    } else {
        final_clean.to_string()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sanitize_filename_windows_reserved_and_max_length() {
        assert_eq!(sanitize_filename("CON"), "_CON");
        assert_eq!(sanitize_filename("con.mp4"), "_con.mp4");
        assert_eq!(sanitize_filename("NUL.txt"), "_NUL.txt");
        assert_eq!(sanitize_filename("COM1.tar.gz"), "_COM1.tar.gz");
        assert_eq!(sanitize_filename("lpt9 .zip"), "_lpt9 .zip");
        assert_eq!(sanitize_filename("normal_name...   "), "normal_name");
        assert_eq!(sanitize_filename("   ...  "), "download.bin");

        let long_stem = "测".repeat(250);
        let long_mp4 = sanitize_filename(&format!("{}.mp4", long_stem));
        assert!(long_mp4.chars().count() <= MAX_FILENAME_CHARS);
        assert!(long_mp4.ends_with(".mp4"));

        let long_targz = sanitize_filename(&format!("{}.tar.gz", "a".repeat(250)));
        assert!(long_targz.chars().count() <= MAX_FILENAME_CHARS);
        assert!(long_targz.ends_with(".tar.gz"));
    }
}

#[cfg(all(not(test), debug_assertions))]
use crate::debug_dirs as dirs;
#[cfg(test)]
use crate::test_dirs as dirs;
