use super::{checkpoints_dir, DownloadRequest};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

pub fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
pub fn file_hash(path: &Path) -> io::Result<String> {
    use io::Read;
    let mut f = fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(format!("{:x}", h.finalize()))
}
pub fn atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut f = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_data()?;
        drop(f);
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}
pub fn atomic_fast(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut f = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp)?;
        f.write_all(bytes)?;
        drop(f);
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}
pub fn manifest_key(manifest: &[u8], init: Option<&Path>, stable: bool) -> Result<String, String> {
    let mut key = hash(manifest);
    if !stable {
        key.push_str(&uuid::Uuid::new_v4().to_string());
    }
    if let Some(p) = init {
        key.push_str(&file_hash(p).map_err(|e| e.to_string())?);
    }
    Ok(key)
}
fn receipt(p: &Path) -> PathBuf {
    p.with_file_name(format!(
        "{}.verified",
        p.file_name().unwrap_or_default().to_string_lossy()
    ))
}
pub fn mark(p: &Path, key: &str) -> io::Result<()> {
    let sum = file_hash(p)?;
    atomic(&receipt(p), format!("{key} {sum}").as_bytes())
}
pub fn store(p: &Path, key: &str, data: &[u8]) -> io::Result<()> {
    if data.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "空分片"));
    }
    if let Some(dir) = p.parent() {
        super::storage::check_disk_space(dir, data.len() as u64, 0, false)
            .map_err(io::Error::other)?;
    }
    atomic_fast(p, data)?;
    atomic_fast(&receipt(p), format!("{key} {}", hash(data)).as_bytes())
}
pub fn valid(p: &Path, key: &str) -> Option<u64> {
    let m = p.symlink_metadata().ok()?;
    if !m.is_file() || m.len() == 0 {
        return None;
    }
    let r = receipt(p);
    if r.symlink_metadata().ok()?.len() > 512 {
        return None;
    }
    let text = fs::read_to_string(r).ok()?;
    let (saved, digest) = text.split_once(' ')?;
    if saved != key || file_hash(p).ok()? != digest {
        return None;
    }
    Some(m.len())
}
pub fn is_media(req: &DownloadRequest) -> bool {
    req.stream_format().is_some() || req.audio_url.is_some()
}
fn index(id: &str) -> PathBuf {
    checkpoints_dir()
        .join("media-v1")
        .join(format!("{id}.json"))
}
pub fn safe_id(id: &str) -> bool {
    (8..=36).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}
pub fn clean_url(raw: &str) -> String {
    if let Ok(mut u) = url::Url::parse(raw) {
        u.set_query(None);
        u.set_fragment(None);
        let _ = u.set_username("");
        let _ = u.set_password(None);
        u.to_string()
    } else {
        String::new()
    }
}
pub fn save(id: &str, req: &DownloadRequest) -> Result<(), String> {
    if !safe_id(id) {
        return Err("无效任务编号".into());
    }
    let mut r = req.clone();
    r.extra_headers.clear();
    r.cookie = None;
    r.referer = None;
    r.original_url = None;
    r.user_agent = None;
    let refresh = clean_url(&r.url) != r.url
        || req.cookie.is_some()
        || req.referer.is_some()
        || !req.extra_headers.is_empty()
        || r.audio_url.as_ref().is_some_and(|a| clean_url(a) != *a);
    r.url = clean_url(&r.url);
    r.audio_url = r.audio_url.map(|s| clean_url(&s));
    let p = index(id);
    fs::create_dir_all(checkpoints_dir().join("media-v1")).map_err(|e| e.to_string())?;
    atomic(
        &p,
        &crate::vault::seal(&serde_json::to_vec(&(r, refresh)).map_err(|e| e.to_string())?)
            .map_err(|_| "无法加密媒体断点")?,
    )
    .map_err(|e| format!("无法保存媒体断点: {e}"))
}
pub fn restore() -> Vec<(String, DownloadRequest, bool)> {
    let mut result = Vec::new();
    if let Ok(files) = fs::read_dir(checkpoints_dir().join("media-v1")) {
        for file in files.flatten() {
            let p = file.path();
            let id = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            if !safe_id(id)
                || p != index(id)
                || p.is_symlink()
                || !file.file_type().is_ok_and(|t| t.is_file())
                || !file.metadata().is_ok_and(|m| m.len() < 1048576)
            {
                continue;
            }
            let Ok(bytes) = fs::read(&p) else { continue };
            if let Some((r, refresh)) = crate::vault::decode::<(DownloadRequest, bool)>(&bytes) {
                if is_media(&r) && r.save_dir.is_absolute() && clean_url(&r.url) == r.url {
                    if crate::vault::legacy(&bytes) {
                        if let Ok(sealed) = crate::vault::seal(&bytes) {
                            let _ = atomic(&p, &sealed);
                        }
                    }
                    result.push((id.into(), r, refresh));
                }
            }
        }
    }
    result
}
pub fn forget(id: &str) {
    if !safe_id(id) {
        return;
    }
    let _ = fs::remove_file(index(id));
    for suffix in ["-a", "-v"] {
        super::delete_checkpoint_disk(&format!("{id}{suffix}"));
    }
}
pub fn discard(id: &str, dir: &Path) {
    if !safe_id(id) {
        return;
    }
    forget(id);
    for kind in ["av", "dash", "hls"] {
        let p = dir.join(format!(".turbodl-{kind}-{id}"));
        if p.symlink_metadata()
            .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
            && p.join(".owner").is_file()
            && fs::read_to_string(p.join(".owner")).ok().as_deref() == Some(id)
        {
            let _ = fs::remove_dir_all(p);
        }
    }
}
pub fn prepare(dir: &Path, id: &str) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("无法创建媒体缓存目录: {e}"))?;
    if dir.is_symlink() {
        return Err("缓存路径不能是链接".into());
    }
    let owner = dir.join(".owner");
    if owner.exists() {
        if fs::read_to_string(&owner).ok().as_deref() != Some(id) {
            return Err("缓存归属不匹配".into());
        }
    } else if fs::read_dir(dir)
        .map_err(|e| e.to_string())?
        .next()
        .is_some()
    {
        return Err("缓存目录已存在且未通过归属校验".into());
    } else {
        atomic(&owner, id.as_bytes()).map_err(|e| e.to_string())?;
    }
    for entry in fs::read_dir(dir).map_err(|e| e.to_string())?.flatten() {
        let p = entry.path();
        let n = entry.file_name();
        let name = n.to_string_lossy();
        if name.ends_with(".tmp")
            && name
                .trim_end_matches(".tmp")
                .rsplit('.')
                .next()
                .is_some_and(|v| uuid::Uuid::parse_str(v).is_ok())
            && entry.file_type().is_ok_and(|t| t.is_file())
        {
            let _ = fs::remove_file(p);
        }
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_corruption_and_changed_playlist() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        prepare(&dir, "abcd1234").unwrap();
        let p = dir.join("00001.seg");
        store(&p, "a", b"hello").unwrap();
        assert_eq!(valid(&p, "a"), Some(5));
        assert_eq!(valid(&p, "b"), None);
        fs::write(&p, b"HELLO").unwrap();
        assert_eq!(valid(&p, "a"), None);
        fs::remove_dir_all(dir).unwrap();
    }
}

pub fn redact(line: &str) -> String {
    let low = line.to_ascii_lowercase();
    if [
        "cookie",
        "authorization",
        "bearer ",
        "token",
        "signature",
        "password",
        "credential",
        "api-key",
        "api_key",
        "apikey",
        "secret",
        "session",
        "private",
        "referer",
        "set-cookie",
        "://",
        ":\\",
        "/users/",
        "/home/",
        "passwd",
        "pwd=",
        "access-key",
        "userprofile",
        "\\\\",
        "sid=",
        "auth=",
        "sig=",
        "key=",
        "?",
        "http://",
        "https://",
    ]
    .iter()
    .any(|v| low.contains(v))
    {
        return "[敏感请求信息已隐藏]".into();
    }
    line.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(1024)
        .collect()
}

pub fn http_checkpoint(id: &str, req: &DownloadRequest) -> Option<super::ResumeCheckpoint> {
    let mut cp = fs::read(super::checkpoint_file_path(id))
        .ok()
        .and_then(|b| crate::vault::decode::<super::ResumeCheckpoint>(&b))
        .filter(|c| {
            c.task_id == id
                && c.url == req.url
                && c.temp_path.parent() == Some(req.save_dir.as_path())
                && c.final_path.parent() == Some(req.save_dir.as_path())
                && c.temp_path.is_file()
                && !c.temp_path.is_symlink()
        });
    if let Some(c) = &mut cp {
        super::apply_crash_rollback(c);
    }
    cp
}

#[test]
fn diagnostic_privacy() {
    for s in [
        "Cookie: sid=SAMPLE",
        "Authorization: Bearer SAMPLE",
        "https://host/SAMPLE",
        "X-API-Key: SAMPLE",
        r"C:\Users\SAMPLE\file",
        "signature=SAMPLE",
        "password=SAMPLE",
        "?q=SAMPLE",
    ] {
        assert!(!redact(s).contains("SAMPLE"));
    }
    assert_eq!(redact("HTTP 429\nretry"), "HTTP 429 retry");
}
