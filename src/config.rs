use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

pub const DEFAULT_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/136.0.0.0 Safari/537.36 Edg/136.0.0.0";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    #[serde(skip)]
    pub public_only: bool,
    pub classify: bool,
    pub port: u16,
    pub download_dir: String,
    pub default_threads: usize,
    pub max_concurrent_tasks: usize,
    pub speed_limit_bps: u64,
    /// "system" | "none" | "custom"
    pub proxy_mode: String,
    pub custom_proxy: String,
    pub default_user_agent: String,
}

impl Default for AppConfig {
    fn default() -> Self {
        let download_dir = dirs::download_dir()
            .unwrap_or_else(|| PathBuf::from("./downloads"))
            .to_string_lossy()
            .to_string();
        Self {
            public_only: false,
            classify: false,
            port: 17890,
            download_dir,
            default_threads: 32,
            max_concurrent_tasks: 3,
            speed_limit_bps: 0,
            proxy_mode: "system".to_string(),
            custom_proxy: String::new(),
            default_user_agent: DEFAULT_UA.to_string(),
        }
    }
}

impl AppConfig {
    pub fn config_path() -> PathBuf {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".turbo-dl")
            .join("config.json")
    }

    pub fn load() -> Self {
        let path = Self::config_path();
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(mut cfg) = serde_json::from_str::<AppConfig>(&raw) {
                cfg.sanitize();
                return cfg;
            }
        }
        Self::default()
    }

    pub fn restrict_network(&mut self) {
        self.public_only = true;
        self.proxy_mode = "none".into();
        self.custom_proxy.clear();
    }

    pub fn sanitize(&mut self) {
        self.default_threads = self.default_threads.clamp(1, 64);
        self.max_concurrent_tasks = self.max_concurrent_tasks.clamp(1, 10);
        if self.port == 0 {
            self.port = 17890;
        }
        if !matches!(self.proxy_mode.as_str(), "system" | "none" | "custom") {
            self.proxy_mode = "system".to_string();
        }
        if self.download_dir.trim().is_empty() {
            self.download_dir = Self::default().download_dir;
        }
        if self.default_user_agent.trim().is_empty() {
            self.default_user_agent = DEFAULT_UA.to_string();
        }
    }

    pub fn save(&self) -> std::io::Result<()> {
        let path = Self::config_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        fs::write(path, json)
    }
}

/// Resolve effective proxy URL based on AppConfig.
pub fn resolve_proxy_url(cfg: &AppConfig) -> Option<String> {
    match cfg.proxy_mode.as_str() {
        "none" => None,
        "custom" => {
            let trimmed = cfg.custom_proxy.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(normalize_proxy_url(trimmed))
            }
        }
        _ => read_system_proxy(),
    }
}

fn normalize_proxy_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("http://{}", trimmed)
    }
}

#[cfg(windows)]
fn read_system_proxy() -> Option<String> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let key = hkcu
        .open_subkey("Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings")
        .ok()?;
    let enabled: u32 = key.get_value("ProxyEnable").unwrap_or(0);
    if enabled == 0 {
        return None;
    }
    let server: String = key.get_value("ProxyServer").ok()?;
    parse_windows_proxy_server(&server)
}

#[cfg(not(windows))]
fn read_system_proxy() -> Option<String> {
    std::env::var("HTTPS_PROXY")
        .or_else(|_| std::env::var("https_proxy"))
        .or_else(|_| std::env::var("HTTP_PROXY"))
        .or_else(|_| std::env::var("http_proxy"))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(|s| normalize_proxy_url(&s))
}

#[allow(dead_code)]
fn parse_windows_proxy_server(server: &str) -> Option<String> {
    let s = server.trim();
    if s.is_empty() {
        return None;
    }
    if !s.contains('=') {
        return Some(normalize_proxy_url(s));
    }
    // Format like: "http=127.0.0.1:7890;https=127.0.0.1:7890"
    let mut http_val: Option<String> = None;
    let mut https_val: Option<String> = None;
    for part in s.split(';') {
        if let Some((k, v)) = part.split_once('=') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            if val.is_empty() {
                continue;
            }
            if key == "https" {
                https_val = Some(normalize_proxy_url(val));
            } else if key == "http" {
                http_val = Some(normalize_proxy_url(val));
            }
        }
    }
    https_val.or(http_val)
}

#[cfg(all(not(test), debug_assertions))]
use crate::debug_dirs as dirs;
#[cfg(test)]
use crate::test_dirs as dirs;
