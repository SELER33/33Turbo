use crate::config::AppConfig;
use crate::native_host::{
    register_native_host, send_local_shutdown, spawn_detached_engine, NATIVE_HOST_NAME,
    TRUSTED_EXTENSION_IDS,
};
use crate::security;
use std::fs;
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

struct EmbeddedAsset {
    rel_path: &'static str,
    bytes: &'static [u8],
}

const EMBEDDED_EXTENSION_FILES: &[EmbeddedAsset] = &[
    EmbeddedAsset {
        rel_path: "manifest.json",
        bytes: include_bytes!("../extension/manifest.json"),
    },
    EmbeddedAsset {
        rel_path: "background.js",
        bytes: include_bytes!("../extension/background.js"),
    },
    EmbeddedAsset {
        rel_path: "content.js",
        bytes: include_bytes!("../extension/content.js"),
    },
    EmbeddedAsset {
        rel_path: "popup.html",
        bytes: include_bytes!("../extension/popup.html"),
    },
    EmbeddedAsset {
        rel_path: "popup.css",
        bytes: include_bytes!("../extension/popup.css"),
    },
    EmbeddedAsset {
        rel_path: "popup.js",
        bytes: include_bytes!("../extension/popup.js"),
    },
    EmbeddedAsset {
        rel_path: "icons/icon-16.png",
        bytes: include_bytes!("../extension/icons/icon-16.png"),
    },
    EmbeddedAsset {
        rel_path: "icons/icon-48.png",
        bytes: include_bytes!("../extension/icons/icon-48.png"),
    },
    EmbeddedAsset {
        rel_path: "icons/icon-128.png",
        bytes: include_bytes!("../extension/icons/icon-128.png"),
    },
    EmbeddedAsset {
        rel_path: "_locales/en/messages.json",
        bytes: include_bytes!("../extension/_locales/en/messages.json"),
    },
    EmbeddedAsset {
        rel_path: "_locales/zh_CN/messages.json",
        bytes: include_bytes!("../extension/_locales/zh_CN/messages.json"),
    },
];

pub struct InstallOutcome {
    pub extension_dir: PathBuf,
    pub manifest_path: PathBuf,
    pub engine_running: bool,
    pub port: u16,
    pub already_installed_here: bool,
}

/// Choose a portable extension directory next to the executable (falls back to ~/.turbo-dl/extension if read-only).
pub fn resolve_portable_extension_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join("33Turbo-Extension");
            if fs::create_dir_all(&candidate).is_ok() {
                let probe = candidate.join(".write_probe");
                if fs::write(&probe, b"ok").is_ok() {
                    let _ = fs::remove_file(&probe);
                    return candidate;
                }
            }
        }
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".turbo-dl")
        .join("extension")
}

/// Extract all embedded browser extension files to `target_dir` idempotently and atomically.
/// Unchanged files are never rewritten so Chrome/Edge never observes a truncated manifest.json.
pub fn extract_extension_to(target_dir: &Path) -> Result<(), String> {
    fs::create_dir_all(target_dir)
        .map_err(|e| format!("创建扩展目录失败 ({}): {}", target_dir.display(), e))?;
    for asset in EMBEDDED_EXTENSION_FILES {
        let dest = target_dir.join(asset.rel_path);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("创建子目录失败 ({}): {}", parent.display(), e))?;
        }
        if let Ok(existing) = fs::read(&dest) {
            if existing == asset.bytes {
                continue;
            }
        }
        let tmp = PathBuf::from(format!("{}.tmp", dest.display()));
        fs::write(&tmp, asset.bytes)
            .map_err(|e| format!("写入临时扩展文件失败 ({}): {}", tmp.display(), e))?;
        fs::rename(&tmp, &dest)
            .map_err(|e| format!("原子更新扩展文件失败 ({}): {}", dest.display(), e))?;
    }
    Ok(())
}

/// Perform one-step portable installation:
/// 1. Extract embedded browser extension files
/// 2. Register Native Messaging Host for Chrome/Edge pointing to current exe path
/// 3. Silently start background engine daemon (no cmd window) if not already running
pub fn perform_portable_install(port_override: Option<u16>) -> Result<InstallOutcome, String> {
    let cfg = AppConfig::load();
    let port = port_override.unwrap_or(cfg.port);
    let ext_dir = resolve_portable_extension_dir();
    let already_installed_here = ext_dir.join("manifest.json").exists();

    extract_extension_to(&ext_dir)?;
    let trusted_ids: Vec<String> = TRUSTED_EXTENSION_IDS
        .iter()
        .map(|id| (*id).to_string())
        .collect();
    let manifest_path = register_native_host(&trusted_ids)?;

    let mut running = is_port_listening(port);
    if !running {
        spawn_detached_engine(port)?;
        running = wait_for_port(port, Duration::from_millis(3500));
    }

    Ok(InstallOutcome {
        extension_dir: ext_dir,
        manifest_path,
        engine_running: running,
        port,
        already_installed_here,
    })
}

/// Cleanly uninstall: stop engine, remove Native Messaging registry entries & manifest file.
pub fn perform_uninstall() -> Result<(), String> {
    let cfg = AppConfig::load();
    if is_port_listening(cfg.port) {
        let _ = send_local_shutdown(cfg.port);
    }
    security::remove_session_token();

    let manifest_path = dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".turbo-dl")
        .join(format!("{}.json", NATIVE_HOST_NAME));
    if manifest_path.exists() {
        let _ = fs::remove_file(&manifest_path);
    }

    #[cfg(windows)]
    {
        use winreg::enums::HKEY_CURRENT_USER;
        use winreg::RegKey;

        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let reg_paths = [
            format!("Software\\Google\\Chrome\\NativeMessagingHosts\\{}", NATIVE_HOST_NAME),
            format!("Software\\Microsoft\\Edge\\NativeMessagingHosts\\{}", NATIVE_HOST_NAME),
            format!("Software\\Chromium\\NativeMessagingHosts\\{}", NATIVE_HOST_NAME),
            format!(
                "Software\\BraveSoftware\\Brave-Browser\\NativeMessagingHosts\\{}",
                NATIVE_HOST_NAME
            ),
        ];
        for p in &reg_paths {
            let _ = hkcu.delete_subkey_all(p);
        }
    }

    Ok(())
}

/// Show native Windows setup completion dialog (zero console window) and copy extension folder path to clipboard.
#[cfg(windows)]
pub fn show_portable_setup_guide(outcome: &InstallOutcome) {
    if !outcome.already_installed_here {
        let answer = show_message_box(
            "33Turbo",
            "本机组件已安装。是否打开 Microsoft Edge 扩展商店？\r\n已安装扩展可直接使用。Chrome 或离线安装请选择“否”查看手动加载步骤。",
            0x0000_0003 | 0x0000_0040,
        );
        if answer == 6 {
            let _ = std::process::Command::new("explorer.exe")
                .arg("https://microsoftedge.microsoft.com/addons/detail/ndcbccmmfbdhhapbgaknnmkjhhckgion")
                .spawn();
            return;
        }
        if answer == 2 {
            return;
        }
    }
    let ext_str = outcome.extension_dir.to_string_lossy().to_string();
    let copied = copy_text_to_clipboard(&ext_str);
    let status_line = if outcome.engine_running {
        format!("✅ 本地 Rust 下载引擎已在后台静默启动（127.0.0.1:{}，无黑窗）", outcome.port)
    } else {
        "⚠️ 本地引擎启动较慢，稍后可在浏览器扩展小窗口中点击「▶ 启动引擎」".to_string()
    };
    let clip_line = if copied {
        "📋 扩展目录路径已自动复制到剪贴板："
    } else {
        "📁 扩展目录路径："
    };
    let msg = format!(
        "{}\r\n✅ Chrome / Edge 一键启停宿主机（Native Messaging）已自动注册\r\n\r\n{}\r\n{}\r\n\r\n首次在浏览器加载扩展（一次性操作，约 5 秒）：\r\n1. 在 Edge / Chrome 地址栏打开 edge://extensions 或 chrome://extensions\r\n2. 开启右上角「开发者模式」\r\n3. 点击「加载已解压的扩展程序」→ 按 Ctrl+V 粘贴路径并确认\r\n\r\n是否现在打开扩展所在文件夹？（若此前已加载过扩展，点「否」直接开始使用）",
        status_line, clip_line, ext_str
    );

    const MB_YESNO: u32 = 0x0000_0004;
    const MB_ICONINFORMATION: u32 = 0x0000_0040;
    const IDYES: i32 = 6;

    if show_message_box("33Turbo 安装向导", &msg, MB_YESNO | MB_ICONINFORMATION) == IDYES {
        let _ = std::process::Command::new("explorer.exe")
            .arg(&ext_str)
            .spawn();
    }
}

#[cfg(not(windows))]
pub fn show_portable_setup_guide(_outcome: &InstallOutcome) {}

#[cfg(windows)]
pub fn show_error_dialog(title: &str, message: &str) {
    const MB_OK: u32 = 0x0000_0000;
    const MB_ICONERROR: u32 = 0x0000_0010;
    let _ = show_message_box(title, message, MB_OK | MB_ICONERROR);
}

#[cfg(not(windows))]
pub fn show_error_dialog(_title: &str, _message: &str) {}

#[cfg(windows)]
fn show_message_box(title: &str, text: &str, flags: u32) -> i32 {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    extern "system" {
        fn MessageBoxW(hwnd: isize, lp_text: *const u16, lp_caption: *const u16, u_type: u32) -> i32;
    }

    let wide_text: Vec<u16> = OsStr::new(text).encode_wide().chain(Some(0)).collect();
    let wide_title: Vec<u16> = OsStr::new(title).encode_wide().chain(Some(0)).collect();
    unsafe { MessageBoxW(0, wide_text.as_ptr(), wide_title.as_ptr(), flags) }
}

#[cfg(windows)]
fn copy_text_to_clipboard(text: &str) -> bool {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    extern "system" {
        fn OpenClipboard(hwnd: isize) -> i32;
        fn EmptyClipboard() -> i32;
        fn SetClipboardData(u_format: u32, h_mem: isize) -> isize;
        fn CloseClipboard() -> i32;
        fn GlobalAlloc(u_flags: u32, dw_bytes: usize) -> isize;
        fn GlobalLock(h_mem: isize) -> *mut u8;
        fn GlobalUnlock(h_mem: isize) -> i32;
        fn GlobalFree(h_mem: isize) -> isize;
    }

    const CF_UNICODETEXT: u32 = 13;
    const GMEM_MOVEABLE: u32 = 0x0002;

    let wide: Vec<u16> = OsStr::new(text).encode_wide().chain(Some(0)).collect();
    let byte_len = wide.len() * 2;

    unsafe {
        if OpenClipboard(0) == 0 {
            return false;
        }
        let _ = EmptyClipboard();
        let h_mem = GlobalAlloc(GMEM_MOVEABLE, byte_len);
        if h_mem == 0 {
            let _ = CloseClipboard();
            return false;
        }
        let ptr = GlobalLock(h_mem);
        if ptr.is_null() {
            let _ = GlobalFree(h_mem);
            let _ = CloseClipboard();
            return false;
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, ptr, byte_len);
        let _ = GlobalUnlock(h_mem);
        let ok = SetClipboardData(CF_UNICODETEXT, h_mem) != 0;
        if !ok {
            let _ = GlobalFree(h_mem);
        }
        let _ = CloseClipboard();
        ok
    }
}

fn is_port_listening(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&addr, Duration::from_millis(120)).is_ok()
}

fn wait_for_port(port: u16, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if is_port_listening(port) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(60));
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_embedded_extension_extraction() {
        let tmp = std::env::temp_dir().join(format!("turbo_dl_ext_test_{}", uuid::Uuid::new_v4()));
        extract_extension_to(&tmp).expect("extract embedded extension should succeed");

        for asset in EMBEDDED_EXTENSION_FILES {
            let extracted = fs::read(tmp.join(asset.rel_path)).expect("extracted file must exist");
            assert_eq!(extracted, asset.bytes, "mismatch for {}", asset.rel_path);
        }
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(tmp.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest["manifest_version"], 3);
        assert!(manifest["key"].as_str().unwrap().len() > 100);

        let _ = fs::remove_dir_all(&tmp);
    }
}

#[cfg(test)]
use crate::test_dirs as dirs;
#[cfg(all(not(test),debug_assertions))]
use crate::debug_dirs as dirs;
