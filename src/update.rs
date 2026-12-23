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
