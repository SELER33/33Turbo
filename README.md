# ⚡ 33Turbo

**简体中文** | [English](README.en.md)

**33Turbo 是一款面向 Windows 的开源浏览器下载器。** 在 Chrome 或 Edge 里点击下载，就能从扩展面板查看进度、暂停、继续或打开文件。下载引擎在后台运行。

- **大文件下载**　服务器支持分段时，可用多个连接并行下载。传输中断后可从断点继续，临时链接过期后可换链续传。
- **批量下载**　一次粘贴多条链接，在同一个队列里管理任务。
- **音视频下载**　识别网页中的 HLS 点播和静态 DASH 资源，重启后复用校验通过的分片，支持将独立音视频轨合并为 MP4。

[下载 33Turbo.exe](https://github.com/SELER33/33Turbo/releases/latest/download/33Turbo.exe) · [查看各版本更新说明](https://github.com/SELER33/33Turbo/releases)

## 快速开始（单文件免编译）

### 1. 获取 `33Turbo.exe` 并核验校验和
从本仓库 [Releases](../../releases) 下载 `33Turbo.exe`与 `SHA256SUMS.txt`，将引擎放在固定目录后再运行。移动文件后，请在新目录重新运行一次以修复连接。可用 PowerShell 校验完整性：

```powershell
Get-FileHash -Algorithm SHA256 .\33Turbo.exe
Get-Content .\SHA256SUMS.txt
```

### 2. 双击 `33Turbo.exe`（一次性安装）
双击后**不会弹出黑窗**，程序会自动完成：
1. 在同目录释放内嵌的 `33Turbo-Extension/` 浏览器扩展；
2. 自动为 **Chrome / Edge / Brave / Chromium** 注册 Native Messaging 宿主机（指向当前 `33Turbo.exe` 路径）；
3. 自动在后台静默启动下载引擎（默认监听 `127.0.0.1:17890`）；
4. 自动将 `33Turbo-Extension` 路径复制到剪贴板并弹出安装引导对话框。

### 3. 手动加载扩展（已从商店安装可跳过）
> 说明：受 Windows 正式版 Chrome / Edge 官方安全策略限制，未上架官方商店的离线扩展需由用户手动加载一次。

1. 打开 `edge://extensions` 或 `chrome://extensions`；
2. 开启右上角 **开发者模式**；
3. 点击 **加载已解压的扩展程序** → `Ctrl+V` 粘贴剪贴板中的扩展路径并确认；
4. 点击工具栏 **⚡ 33Turbo** 图标即可看到引擎 **运行中**。

---

## 任务管理与更新

扩展检测到已安装的引擎或确认安装包下载完成后，会隐藏首页下载按钮。首次下载后，请把 `33Turbo.exe` 放入固定目录并运行一次。需要重新下载时，打开扩展的「设置」→「下载最新版引擎」。

同一 Windows 用户的浏览器窗口共用一个下载引擎。停止引擎前，请先暂停下载，等待文件交付和测速完成。接管失败时，扩展会尝试恢复浏览器下载。媒体重启续传的适用范围见[媒体恢复说明](STREAMING-RESUME.md)。

在扩展设置中可以修复连接、检查版本或关闭自动更新。引擎在线时，扩展默认每 6 小时检查一次 GitHub 稳定版。更新包通过签名验证后会在空闲时安装，新版启动检查失败时会尝试回滚。

## 核心特性

- **单文件便携**：全部浏览器扩展资源通过 `include_bytes!` 编译进单个 `33Turbo.exe`，复制到任意电脑或 U 盘，双击即可自动释放并刷新注册表路径。
- **无黑窗静默引擎 + 浏览器一键启停**：采用 `windows_subsystem = "windows"` + Chrome/Edge Native Messaging 宿主机（`com.turbodl.host`），点击扩展弹窗的 **「▶ 启动引擎 / ⏹ 停止」** 即可静默启停后台引擎，支持探测到下载时自动唤醒。
- **跨重启持久化断点续传 + 过期链接换链续传**：
  - 每 2 秒及暂停/失败/系统关机（`WM_ENDSESSION`）时原子落盘断点至 `~/.turbo-dl/checkpoints/*.json`，引擎重启后自动恢复并执行 64 KiB 安全回退与 `Content-Range` 大小校验；
  - 限时预签名链接过期后支持一键 **「🔄 换链续传」**（自动打开原网页捕获新链接）或手动 **「贴新链」** 接着原断点继续下载。
- **可控 1 GB 回环 / 直落磁盘**：支持切换将已完成文件同步进浏览器原生 `Ctrl+J` 下载列表，默认 `≤ 1 GB` 同步到浏览器、`> 1 GB` 直接落盘，避免大文件双倍磁盘占用。
- **队列并发、批量导入、历史检索与磁盘预检**：支持最大同时下载任务数（1–10）排队与插队、多行/通配符（`part_[01-10].zip`）批量入队、300 条持久化历史筛选搜索、Windows `GetDiskFreeSpaceExW` 空间预检，以及弹窗内置无落盘多连接下载测速。
- **高兼容防反爬接管（零快捷键、极速上手）**：
  - 自动透传浏览器真实防盗链请求头（`Origin` / `Sec-Fetch-*` / `Accept-Language` 等），并自动识别 `POST` 表单导出下载直接放行给浏览器原生完成；
  - **点击直链前置拦截**：对页面上明确的大文件直链（`.zip`/`.7z`/`.iso`/`.exe` 等）在浏览器发出首包前直接接管，避免一次性直链被二次消耗；
  - **先校验、后取消、失败无缝交还**：接管动态下载时先暂停浏览器下载，确认引擎首包 `200`/`206` 正常后再取消；一旦遇到强反爬 403 或一次性令牌失效，自动恢复浏览器原生下载；
  - **主面板一键拉黑当前站点**：无需记任何快捷键，打开弹窗点击 **「🚫 此网站不接管」** 即可将当前站点加入黑名单，并支持自定义排除后缀（默认排除 `.torrent`/`.html`/`.m3u8`）。
- **网页音视频嗅探 + 纯 Rust 原生 HLS (`.m3u8`) / MPEG-DASH (`.mpd`) / Bilibili 有声 MP4 引擎（零 FFmpeg 依赖）**：
  - 播放网页视频/音频时自动捕获 `.m3u8`、通用 `.mpd` (MPEG-DASH)、Bilibili DASH 音视频双轨与直链音视频，状态持久化至 `chrome.storage.session` 不受 MV3 休眠影响，在弹窗 **「🎬 本页媒体」** 一键下载或点 **「选画质」**；
  - 纯 Rust 原生解析 **HLS Master/Media**（含 `#EXT-X-MEDIA:TYPE=AUDIO` 分离音轨自动合流、`AES-128-CBC` 解密）与 **MPEG-DASH `.mpd`**（覆盖 `SegmentBase` / `SegmentTemplate` `$Number$`/`$Time$`/`SegmentTimeline` / `SegmentList` 与 DRM 识别）；
  - 内置**纯 Rust ISO-BMFF fMP4 双轨无损混流器**（检测到本机 `ffmpeg` 时优先 `-c copy -movflags +faststart`，未装 FFmpeg 时零依赖原生合成标准可播放的有声 `.mp4`）。

## 下载引擎如何调度连接？

1. **优先 HTTP/1.1 真多连接 + HTTP/2 自动回退**
   - 浏览器下载 `*.githubusercontent.com` 时默认走 HTTP/2，会把同域名请求折叠复用到 **1 条 TCP 连接**上；在大陆跨境高 RTT + 丢包/单流 QoS 限速环境下，单条 TCP 拥塞窗口极易暴跌。
   - 33Turbo 默认启用 `.http1_only()` + `pool_max_idle_per_host(256)`，实打实并行建立最高 **64 条独立 TCP/TLS 连接**聚合带宽；遇到明确要求 HTTP/2 的少数站点（如 `426`/`505`/协议拒绝）时，自动通过 Windows SChannel ALPN 回退至 HTTP/2。
2. **302 最终 CDN 地址缓存**
   - 首线程不带 `Range` 直接 `GET` 探测文件大小，自动将 302 跳转后的真实 CDN 链接（如 `release-assets.githubusercontent.com`）缓存给所有后续分片线程直连，避免反复握手易阻断的 `github.com` 入口。
3. **动态 40% 尾部窃取 + 自适应扩容**
   - 维护按起始偏移有序的分片链表：当全局速度低于历史均速 85% 且握手队列未拥堵时，自动寻找剩余量最大（最慢）的线程，从其尾部切走 **40%**（最小片 `256 KiB`）交给新连接，避免“99% 长尾卡死”。
4. **激进的慢连接熔断与断点接力**
   - `6s~25s` 自适应首包超时 + 传输中瞬时速度 `< 1 KB/s` 立即主动断开慢连接，50ms 内在精确已下载偏移处拉起新连接接力。
5. **随机偏移直写单文件 + Windows 原生 TLS（SChannel）**
   - 在 Windows 上使用 `FileExt::seek_write` 直接并发写入同一 `.turbodl` 临时文件，无 2 GiB 分片合并内存溢出风险；
   - 自动信任 Windows 系统根证书存储，完美兼容 Watt Toolkit（Steam++）等本地 HTTPS 加速工具。

---

## 安全设计与权限说明

- **本地 API 三层防护（v0.4.1+）**：
  1. **每会话随机 Bearer Token**：引擎每次启动生成 256-bit 随机令牌并写入 `~/.turbo-dl/session.token`，仅允许受信任的 33Turbo 扩展 ID（Microsoft Edge 官方商店版 `ndcbccmmfbdhhapbgaknnmkjhhckgion` 与本地开发版 `cghnhbiljhkniglhaiclbjklnoaanbbe`）通过 Chrome/Edge Native Messaging 获取并保存在内存态 `chrome.storage.session`，所有 `/api/*` 请求强制常量时间鉴权（阻断任意网页 CSRF 与未授权访问）。
  2. **严格 `Host` 与 `Origin` 校验**：精确校验 `Host` 必须为 `127.0.0.1:<port>` / `localhost:<port>`（阻断 DNS Rebinding）；精确比对 `Origin` 必须等于本扩展 ID（阻断 `localhost.evil.com` 等前缀绕过）。
  3. **路径护栏 & 可执行文件保护**：任务 `save_dir` 限制在已配置的默认下载目录内并禁止 `..` 路径穿越；全局配置禁止设置为 Windows 系统/程序/自启动目录；文件名自动净化 Windows 保留设备名（`CON`/`NUL`/`COM1`–`COM9`/`LPT1`–`LPT9`）并限制最大长度；点击打开 `.exe/.msi/.bat/.ps1/.lnk` 等高危可执行文件时自动降级为资源管理器定位，绝不静默执行；浏览器回环流使用单次有效、短时过期的随机 `handover_token`。
- **流媒体安全与 DoS 防护（v0.6.1+）**：
  1. **HLS / DASH 内网 SSRF 拦截**：公网清单引用的子播放列表、密钥、`#EXT-X-MAP`、`<BaseURL>` 及分片（含每跳 3xx 重定向与 DNS 解析结果）均禁止访问回环、链路本地（如 `169.254.169.254`）与内网私有 IP；同时保留用户主动下载局域网 NAS 清单的兼容性。
  2. **跨源凭据隔离**：拉取流媒体子资源及跨源重定向时，`Authorization` 仅限严格同源发送，`Cookie` 仅限同源/同站（且禁止 HTTPS→HTTP 降级）发送，彻底杜绝第三方域名窃取登录态。
  3. **真实用户点击校验 & 内存上限**：前置点击拦截仅响应 `e.isTrusted === true` 的真实用户点击；清单（8 MiB）、AES 密钥（1 KiB）、分片总数（20,000 片）、XML 嵌套深度（64 层）及批量导入（200 条/次）均设有严格上限。
- **扩展权限透明说明**：为支持全站大文件接管时透传登录态（如 GitHub 私有仓库、itch.io 付费包等），扩展申请了 `<all_urls>` 与 `cookies` 权限。Cookie 仅在接管下载瞬间透传给本地 `127.0.0.1` 引擎，**绝不写入断点文件、历史记录或日志文件，也不会上传至任何第三方服务器**。
- **校验与签名说明**：每个 Release 均附带 `SHA256SUMS.txt` 校验和文件及 GitHub Actions SLSA 构建溯源证明（CI 依赖均固定至 40 位 Commit SHA）。本项目为个人开源项目，未购买商业 Authenticode 代码签名证书；如遇 Windows SmartScreen 提示，可核对 `SHA256SUMS.txt` 或自行从源码执行 `cargo build --release` 构建。

---

## 扩展能力与命令行工具

- **AI 工作台**　将 EXE 放在固定位置，运行 `33Turbo.exe setup-ai` 检测并配置客户端。通过 `--client codex` 等参数指定单个客户端，`--check` 检查连接，`--uninstall` 撤销本工具管理的配置。详见 [AI 集成指南](ai-integrations/README.md)。
- **镜像与完整性**　运行 `33Turbo.exe get "https://example.org/file.zip" --mirror "https://mirror.example.org/file.zip" --sha256 <期望值> -o file.zip`。请把期望值替换为可信发布方给出的 64 位十六进制摘要。可重复传入最多 8 个备用镜像。程序按短样本速度尝试来源，失败后从另一个来源重新下载。镜像模式限无凭据的普通文件，校验不通过的文件会改名为 .invalid。

- **AI 本地工作台原生兼容（v1.1.0+，MCP Server + Agent Skill）**：
  - `33Turbo.exe mcp` 内置纯 Rust 零依赖 **Model Context Protocol (`stdio` MCP)** 服务，原生支持 **Antigravity**、**DeepSeek Harness (`dsh`)**、**OpenAI Codex CLI**（以及 Claude Code / Cursor）；
  - 暴露 `download_file`、`download_batch`、`list_tasks`、`control_task`、`inspect_media`、`speedtest` 6 个标准工具，自动静默拉起共享守护引擎并与 Edge/Chrome 弹窗实时同步进度；详见 [ai-integrations/README.md](ai-integrations/README.md)。

---

## 从源码构建与命令行模式

```powershell
# 运行全部单元测试与安全集成测试
cargo test

# 编译单文件可移植 Release 版本
cargo build --release
```

支持的可选命令行子命令：

```powershell
# 静默安装（释放扩展 + 注册宿主机 + 后台启引擎，不弹窗）
.\33Turbo.exe install --silent

# 干净卸载（停止后台引擎 + 清理浏览器 Native Messaging 注册表项）
.\33Turbo.exe uninstall

# 命令行直接多线程高速下载单个 URL
.\33Turbo.exe get "https://github.com/owner/repo/releases/download/v1.0/app.zip" -t 32

# 作为本地 stdio MCP Server 启动（供 Antigravity / DeepSeek Harness / Codex 调用）
.\33Turbo.exe mcp
```

---

## 项目结构

```text
turbo-dl/
├── Cargo.toml
├── .github/workflows/release.yml  # 固定 SHA 的 CI 自动构建、SHA256 与 SLSA 溯源发布
├── src/
│   ├── main.rs                    # 无黑窗入口、Native Host 路由、CLI 子命令
│   ├── config.rs                  # 配置持久化 (~/.turbo-dl/config.json) 与 Windows 系统代理读取
│   ├── security.rs                # Bearer Token、常量时间校验、Host/Origin 防护、路径护栏与锁恢复
│   ├── downloader/
│   │   ├── mod.rs                 # 核心调度主循环（40% 窃取、断点定时落盘、H2 自动切换、HLS 路由）
│   │   ├── hls.rs                 # 纯 Rust 原生 HLS (M3U8) 引擎（含分离音轨合流、AES-128 解密）
│   │   ├── dash.rs                # 纯 Rust 原生 MPEG-DASH (MPD) 解析与双轨并发合流引擎
│   │   ├── dual.rs                # 音视频双轨并发高速下载与进度聚合调度
│   │   ├── mp4mux.rs              # 纯 Rust ISO-BMFF fMP4 双轨无损混流器（零依赖合成有声 MP4）
│   │   ├── types.rs               # 请求、进度快照、断点、分片与限速器定义
│   │   ├── client.rs              # HTTP/1.1 & ALPN HTTP/2 客户端、预签名过期解析与换链探测
│   │   ├── storage.rs             # 磁盘空间预检、原子断点持久化、崩溃回退与 seek_write
│   │   ├── worker.rs              # 单分片下载协程、403/慢连接熔断与零字节回收
│   │   └── tests.rs               # 下载器单元与集成测试
│   ├── manager.rs                 # 任务队列并发调度、历史持久化、单次 Handover Token 与安全打开
│   ├── server.rs                  # 本地 127.0.0.1 Axum RPC API、三层安全中间件与安全测试
│   ├── speedtest.rs               # 无落盘多连接实时下载测速
│   ├── native_host.rs             # Chrome/Edge Native Messaging 协议与会话令牌安全下发
│   └── portable.rs                # 内嵌扩展自解压、剪贴板/引导弹窗与一键卸载
└── extension/                     # Chrome / Edge MV3 浏览器扩展（编译时内嵌进 exe）
    ├── manifest.json
    ├── background.js
    ├── content.js                 # 静态大文件直链前置拦截（零快捷键、零二次消耗）
    ├── popup.html / popup.css / popup.js
    └── icons/
```

## License

[MIT](LICENSE)
