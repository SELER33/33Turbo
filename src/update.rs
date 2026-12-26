fn version(value: &str) -> Option<[u32; 3]> {
    let mut parts = value.split('.');
    let mut result = [0; 3];
    for item in &mut result {
        let part = parts.next()?;
        *item = part.parse().ok()?;
        if item.to_string() != part {
            return None;
        }
    }
    parts.next().is_none().then_some(result)
}

pub fn start(target: &str, port: u16) -> Result<(), String> {
    if version(target) <= version(env!("CARGO_PKG_VERSION")) {
        return Err("仅支持更新到更高的稳定版本".into());
    }
    launch(target, port).map_err(|_| "请先运行正式版 33Turbo.exe 完成安装或修复".into())
}

#[cfg(windows)]
fn launch(target: &str, port: u16) -> std::io::Result<()> {
    use std::{
        fs,
        os::windows::process::CommandExt,
        process::{Command, Stdio},
    };
    let exe = std::env::current_exe()?;
    let manifest = crate::security::session_token_path().with_file_name("com.turbodl.host.json");
    let host: serde_json::Value = serde_json::from_slice(&fs::read(manifest)?)?;
    if host["path"].as_str() != exe.to_str() || cfg!(debug_assertions) {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    let shell = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_default())
        .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    Command::new(shell)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            include_str!("update.ps1"),
        ])
        .env("TURBO_UPDATE_EXE", exe)
        .env("TURBO_UPDATE_VERSION", target)
        .env("TURBO_UPDATE_PORT", port.to_string())
        .env("TURBO_UPDATE_PID", std::process::id().to_string())
        .env("TURBO_UPDATE_KEY", include_str!("update-public.xml"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(0x08000000)
        .spawn()?;
    Ok(())
}

#[cfg(not(windows))]
fn launch(_: &str, _: u16) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[test]
fn stable_updates_only() {
    assert!(version("1.10.0") > version("1.9.9"));
    for invalid in [
        "1.3",
        "01.4.0",
        "1.3.1-beta",
        "1.4.0/other",
        "1.4.0.1",
        "+1.4.0",
    ] {
        assert_eq!(version(invalid), None);
    }
    assert!(start("1.2.0", 17890).is_err());
}

#[tokio::main]
pub async fn fetch(target: &str, cfg: crate::config::AppConfig) -> Result<(), String> {
    if version(target) <= version(env!("CARGO_PKG_VERSION")) {
        return Err("Invalid update version".into());
    }
    let dir = crate::security::session_token_path()
        .with_file_name("updates")
        .join(target);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    for name in ["33Turbo.exe.sig", "33Turbo.exe"] {
        let url = format!("https://github.com/SELER33/33Turbo/releases/download/v{target}/{name}");
        transfer(
            format!("update-{target}-{name}"),
            url,
            dir.clone(),
            name,
            cfg.clone(),
        )
        .await?;
    }
    Ok(())
}

pub(crate) async fn transfer(
    id: String,
    url: String,
    dir: std::path::PathBuf,
    name: &str,
    cfg: crate::config::AppConfig,
) -> Result<(), String> {
    use crate::downloader::{
        apply_crash_rollback, checkpoint_file_path, run_download, ControlSignal, DownloadOutcome,
        DownloadRequest, ProgressSnapshot, ResumeCheckpoint,
    };
    use std::{
        fs,
        sync::{Arc, Mutex},
    };
    let dest = dir.join(name);
    let partial = dir.join(format!("{name}.turbodl"));
    let mut resume = fs::read(checkpoint_file_path(&id))
        .ok()
        .and_then(|data| crate::vault::decode::<ResumeCheckpoint>(&data))
        .filter(|cp| {
            cp.task_id == id
                && cp.url == url
                && cp.save_dir == dir
                && cp.final_path == dest
                && cp.temp_path == partial
                && !partial.is_symlink()
                && partial.is_file()
                && cp.supports_range == Some(true)
                && cp.total_size.is_some()
                && !cp.segments.is_empty()
        });
    if let Some(cp) = resume.as_mut() {
        // GitHub's redirect may have expired. Resolve the stable release URL again.
        cp.effective_url = url.clone();
        apply_crash_rollback(cp);
    } else if partial.exists() {
        fs::remove_file(&partial).map_err(|e| e.to_string())?;
    }
    if dest.exists() {
        fs::remove_file(&dest).map_err(|e| e.to_string())?;
    }
    let req = DownloadRequest {
        url,
        original_url: None,
        audio_url: None,
        mcp_owner: None,
        manifest_kind: None,
        variant_id: None,
        sha256: None,
        mirrors: Vec::new(),
        filename: Some(name.into()),
        save_dir: dir,
        max_threads: cfg.default_threads.clamp(1, 8),
        user_agent: None,
        referer: None,
        cookie: None,
        extra_headers: Default::default(),
        speed_limit_bps: cfg.speed_limit_bps,
        browser_handover: false,
        handover_max_bytes: 0,
    };
    let snap = Arc::new(Mutex::new(ProgressSnapshot::new(id.clone(), &req)));
    let (_tx, rx) = tokio::sync::watch::channel(ControlSignal::Run);
    match run_download(id, req, cfg, snap, rx, resume).await? {
        DownloadOutcome::Completed { path, .. } if path == dest => Ok(()),
        _ => Err("Update transfer incomplete".into()),
    }
}
