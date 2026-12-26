#![cfg_attr(windows, windows_subsystem = "windows")]

mod config;
mod downloader;
mod manager;
mod mcp;
mod mirrors;
mod native_host;
mod portable;
mod security;
mod server;
mod setup_ai;
mod speedtest;
mod update;
mod vault;

use clap::{Parser, Subcommand};
use config::AppConfig;
use downloader::{ControlSignal, DownloadOutcome, DownloadRequest, ProgressSnapshot};
use manager::DownloadManager;
use native_host::TRUSTED_EXTENSION_IDS;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;

#[derive(Parser)]
#[command(
    name = "33Turbo",
    version,
    about = "33Turbo single-file high-speed downloader (Rust HTTP/1.1 engine + embedded Chrome/Edge MV3 extension)"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    #[command(hide = true)]
    FetchUpdate { target: String },
    /// 安装、检查或卸载 AI 工作台集成
    SetupAi {
        #[arg(long,default_value="auto",value_parser=["auto","codex","cursor","claude","antigravity","deepseek"])]
        client: String,
        #[arg(long, conflicts_with = "uninstall")]
        check: bool,
        #[arg(long)]
        uninstall: bool,
    },
    /// 一键可移植安装：释放内置浏览器扩展 + 注册 Chrome/Edge 宿主机 + 静默启动引擎
    Install {
        /// 本地监听端口（仅绑定 127.0.0.1）
        #[arg(short, long)]
        port: Option<u16>,
        /// 静默模式（不弹出安装引导对话框）
        #[arg(long)]
        silent: bool,
    },
    /// 干净卸载：停止后台引擎并移除 Chrome / Edge 本机消息注册表项
    Uninstall,
    /// 启动本地静默后台服务（无 cmd 窗口，供浏览器扩展调用）
    Serve {
        /// 本地监听端口（仅绑定 127.0.0.1）
        #[arg(short, long)]
        port: Option<u16>,
        /// 默认保存目录
        #[arg(short, long)]
        dir: Option<String>,
        /// 默认并发线程数 (1-64)
        #[arg(short, long)]
        threads: Option<usize>,
    },
    /// 仅注册 Chrome / Edge Native Messaging 宿主机
    RegisterHost {
        /// 允许连接的浏览器扩展 ID（可多次传入，默认已包含固定 ID）
        #[arg(short, long)]
        extension_id: Vec<String>,
    },
    /// 启动本地 MCP (Model Context Protocol) stdio 服务（供 Antigravity / DeepSeek Harness / Codex 等 AI 工作台调用）
    Mcp {
        /// 指定连接的本地 33Turbo 引擎端口（默认读取配置 17890）
        #[arg(short, long)]
        port: Option<u16>,
    },
    /// 命令行直接高速下载单个 URL
    Get {
        /// 下载链接
        url: String,
        /// 输出文件路径或目录
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// 并发线程数 (1-64)
        #[arg(short, long)]
        threads: Option<usize>,
        /// 自定义 User-Agent
        #[arg(long)]
        ua: Option<String>,
        /// 自定义 Referer
        #[arg(long)]
        referer: Option<String>,
        /// 自定义 Cookie
        #[arg(long)]
        cookie: Option<String>,
        /// 禁用系统代理直连
        #[arg(long)]
        no_proxy: bool,
        /// 期望的 SHA-256
        #[arg(long)]
        sha256: Option<String>,
        /// 备用镜像，可重复指定，须同时提供 --sha256
        #[arg(long)]
        mirror: Vec<String>,
    },
}

/// On Windows GUI-subsystem builds, attach to an existing parent console only for explicit CLI commands
/// so stdout/stderr appear in PowerShell/cmd, while double-clicking or `serve` never flashes a cmd window.
#[cfg(windows)]
fn attach_parent_console_if_cli() {
    extern "system" {
        fn AttachConsole(dw_process_id: u32) -> i32;
    }
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

#[cfg(not(windows))]
fn attach_parent_console_if_cli() {}

fn main() {
    // Detect Chrome / Edge Native Messaging launch BEFORE clap argument parsing:
    // Chrome/Edge passes `chrome-extension://<id>/` (and on Windows `--parent-window=<hwnd>`) as args.
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let is_native_host = raw_args.iter().any(|a| {
        a.starts_with("chrome-extension://")
            || a.starts_with("extension://")
            || a == "--native-host"
    });
    if is_native_host {
        native_host::run_native_host();
        return;
    }

    // Only attach to parent console if user explicitly invokes CLI subcommands / help flags.
    let wants_console = raw_args.iter().any(|a| {
        matches!(
            a.as_str(),
            "get"
                | "setup-ai"
                | "install"
                | "uninstall"
                | "register-host"
                | "-h"
                | "--help"
                | "-V"
                | "--version"
        )
    });
    if wants_console {
        attach_parent_console_if_cli();
    }

    let cli = Cli::parse();
    let mut cfg = AppConfig::load();

    match cli.command {
        Some(Commands::FetchUpdate { target }) => {
            if update::fetch(&target, cfg).is_err() {
                std::process::exit(1);
            }
        }
        // Double-clicking the portable single-file executable (no arguments):
        // auto-extract embedded extension, register Native Host, silently start engine, and show native guide dialog.
        None => match portable::perform_portable_install(None) {
            Ok(outcome) => {
                portable::show_portable_setup_guide(&outcome);
            }
            Err(e) => {
                portable::show_error_dialog("33Turbo 安装失败", &e);
                std::process::exit(1);
            }
        },
        Some(Commands::Install { port, silent }) => {
            match portable::perform_portable_install(port) {
                Ok(outcome) => {
                    println!("33Turbo 安装完成！");
                    println!("  扩展目录   : {}", outcome.extension_dir.display());
                    println!("  宿主机清单 : {}", outcome.manifest_path.display());
                    println!(
                        "  引擎状态   : {} (127.0.0.1:{})",
                        if outcome.engine_running {
                            "运行中"
                        } else {
                            "未就绪"
                        },
                        outcome.port
                    );
                    if outcome.already_installed_here {
                        println!("  说明       : 已同步更新扩展文件与当前路径注册表。");
                    }
                    if !silent {
                        portable::show_portable_setup_guide(&outcome);
                    }
                }
                Err(e) => {
                    eprintln!("{}", downloader::media::redact(&format!("安装失败: {}", e)));
                    if !silent {
                        portable::show_error_dialog("33Turbo 安装失败", &e);
                    }
                    std::process::exit(1);
                }
            }
        }
        Some(Commands::Uninstall) => match portable::perform_uninstall() {
            Ok(()) => {
                println!("33Turbo 已卸载：已停止后台引擎并清理 Chrome / Edge Native Messaging 注册表项。");
            }
            Err(e) => {
                eprintln!("{}", downloader::media::redact(&format!("卸载失败: {}", e)));
                std::process::exit(1);
            }
        },
        Some(Commands::RegisterHost { mut extension_id }) => {
            for &trusted in TRUSTED_EXTENSION_IDS.iter().rev() {
                if !extension_id.iter().any(|id| id == trusted) {
                    extension_id.insert(0, trusted.to_string());
                }
            }
            match native_host::register_native_host(&extension_id) {
                Ok(manifest_path) => {
                    println!("Native Messaging Host 注册成功！");
                    println!("  清单路径 : {}", manifest_path.display());
                    println!("  允许扩展 : {}", extension_id.join(", "));
                }
                Err(e) => {
                    eprintln!("{}", downloader::media::redact(&format!("注册失败: {}", e)));
                    std::process::exit(1);
                }
            }
        }
        Some(Commands::Mcp { port }) => {
            mcp::run_mcp_stdio(port);
        }
        Some(Commands::Serve { port, dir, threads }) => {
            if let Some(p) = port {
                cfg.port = p;
            }
            if let Some(d) = dir {
                cfg.download_dir = d;
            }
            if let Some(t) = threads {
                cfg.default_threads = t.clamp(1, 64);
            }
            cfg.sanitize();
            let port = cfg.port;
            let session_token = security::generate_random_hex_token();
            let _owner = match security::claim_engine() {
                Ok(Some(file)) => file,
                Ok(None) => return,
                Err(e) => {
                    eprintln!(
                        "{}",
                        downloader::media::redact(&format!("Cannot acquire engine lock: {e}"))
                    );
                    std::process::exit(1);
                }
            };
            let _ =
                std::fs::remove_file(security::session_token_path().with_file_name("engine.port"));
            let mgr = DownloadManager::new(cfg);
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("failed to build tokio runtime");
            if let Err(e) = rt.block_on(server::run_server(mgr, port, session_token)) {
                eprintln!("{}", downloader::media::redact(&format!("[Error] {}", e)));
                std::process::exit(1);
            }
            security::remove_session_token();
        }
        Some(Commands::SetupAi {
            client,
            check,
            uninstall,
        }) => {
            if let Err(e) = setup_ai::run(
                &client,
                if check {
                    "check"
                } else if uninstall {
                    "uninstall"
                } else {
                    "install"
                },
            ) {
                eprintln!("{}", downloader::media::redact(&format!("{e}")));
                std::process::exit(1);
            }
        }
        Some(Commands::Get {
            url,
            output,
            threads,
            ua,
            referer,
            cookie,
            no_proxy,
            mirror,
            sha256,
        }) => {
            if no_proxy {
                cfg.proxy_mode = "none".to_string();
            }
            let (save_dir, filename) = match output {
                Some(p) if p.is_dir() => (p, None),
                Some(p) => (
                    p.parent()
                        .filter(|par| !par.as_os_str().is_empty())
                        .map(|par| par.to_path_buf())
                        .unwrap_or_else(|| PathBuf::from(".")),
                    p.file_name().map(|n| n.to_string_lossy().to_string()),
                ),
                None => (PathBuf::from(&cfg.download_dir), None),
            };
            let req = DownloadRequest {
                url,
                original_url: None,
                audio_url: None,
                mcp_owner: None,
                manifest_kind: None,
                variant_id: None,
                sha256: None,
                mirrors: Vec::new(),
                filename,
                save_dir,
                max_threads: threads.unwrap_or(cfg.default_threads).clamp(1, 64),
                user_agent: ua,
                referer,
                cookie,
                extra_headers: std::collections::HashMap::new(),
                speed_limit_bps: cfg.speed_limit_bps,
                browser_handover: false,
                handover_max_bytes: 0,
            };

            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("failed to build tokio runtime");
            rt.block_on(run_cli_get(req, cfg, mirror, sha256));
        }
    }
}

async fn run_cli_get(
    req: DownloadRequest,
    cfg: AppConfig,
    mirror: Vec<String>,
    sha256: Option<String>,
) {
    let snapshot = Arc::new(Mutex::new(ProgressSnapshot::new("cli".to_string(), &req)));
    let (ctrl_tx, ctrl_rx) = watch::channel(ControlSignal::Run);
    let started = Instant::now();

    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            let _ = ctrl_tx.send(ControlSignal::Cancel);
        }
    });

    let snap_printer = snapshot.clone();
    let printer = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(400)).await;
            let s = security::lock_or_recover(&snap_printer).clone();
            let pct = s
                .total_size
                .filter(|&t| t > 0)
                .map(|t| format!("{:5.1}%", (s.downloaded as f64 / t as f64) * 100.0))
                .unwrap_or_else(|| "  ?.?%".to_string());
            print!(
                "\r[{}] {} / {} | {}/s | 线程 {}/{} | 分片 {}   ",
                pct,
                fmt_bytes(s.downloaded),
                s.total_size
                    .map(fmt_bytes)
                    .unwrap_or_else(|| "?".to_string()),
                fmt_bytes(s.speed_bps),
                s.active_threads,
                s.max_threads,
                s.segments.len()
            );
            let _ = std::io::stdout().flush();
        }
    });

    match mirrors::transfer(req, cfg, snapshot.clone(), ctrl_rx, mirror, sha256).await {
        Ok(DownloadOutcome::Completed { path, .. }) => {
            printer.abort();
            let elapsed = started.elapsed().as_secs_f64().max(0.001);
            let s = security::lock_or_recover(&snapshot).clone();
            let avg = ((s.downloaded as f64) / elapsed).round() as u64;
            println!(
                "\n完成！保存至: {}\n大小: {} | 耗时: {:.2}s | 平均速度: {}/s | 分片数: {}",
                path.display(),
                fmt_bytes(s.downloaded),
                elapsed,
                fmt_bytes(avg),
                s.segments.len()
            );
        }
        Ok(DownloadOutcome::Paused(_)) => {
            printer.abort();
            println!("\n下载已暂停。");
        }
        Err(e) => {
            printer.abort();
            eprintln!(
                "{}",
                downloader::media::redact(&format!("\n下载失败: {}", e))
            );
            std::process::exit(1);
        }
    }
}

fn fmt_bytes(b: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if b == 0 {
        return "0 B".to_string();
    }
    let idx = ((b as f64).log(1024.0).floor() as usize).min(UNITS.len() - 1);
    let val = (b as f64) / 1024_f64.powi(idx as i32);
    if idx == 0 {
        format!("{} B", b)
    } else {
        format!("{:.2} {}", val, UNITS[idx])
    }
}

#[cfg(test)]
mod test_dirs {
    use std::path::PathBuf;
    use std::sync::OnceLock;

    // Never use the installed downloader's history, logs or checkpoints in unit tests.
    pub fn home_dir() -> Option<PathBuf> {
        static ROOT: OnceLock<PathBuf> = OnceLock::new();
        Some(
            ROOT.get_or_init(|| {
                let exe = std::env::current_exe().expect("locate test executable");
                exe.parent()
                    .expect("test build directory")
                    .join(format!("test-home-{}", uuid::Uuid::new_v4()))
            })
            .clone(),
        )
    }

    pub fn download_dir() -> Option<PathBuf> {
        home_dir().map(|home| home.join("Downloads"))
    }
}

#[test]
fn test_state_is_separate_from_installed_downloader() {
    let root = test_dirs::home_dir().expect("test state root");
    assert_ne!(Some(root.clone()), dirs::home_dir());
    assert!(AppConfig::config_path().starts_with(&root));
    assert!(downloader::checkpoints_dir().starts_with(&root));
}

#[cfg(all(not(test), debug_assertions))]
mod debug_dirs {
    pub fn home_dir() -> Option<std::path::PathBuf> {
        std::env::var_os("TURBO_TEST_HOME")
            .map(std::path::PathBuf::from)
            .or_else(dirs::home_dir)
    }
    pub fn download_dir() -> Option<std::path::PathBuf> {
        std::env::var_os("TURBO_TEST_HOME")
            .map(|h| std::path::PathBuf::from(h).join("Downloads"))
            .or_else(dirs::download_dir)
    }
}
