<div align="center">

<img src="docs/assets/logo.png" alt="33Turbo Logo" width="88" height="88" />

# ⚡ 33Turbo

**面向 Windows 的开源 Rust 高速多线程浏览器下载器**  
单文件 `33Turbo.exe`（约 4 MB，零运行库 / 零 FFmpeg 依赖，无黑窗） · 原生整合 Chrome / Edge MV3 扩展

**简体中文** | [English](README.en.md)

[![Release](https://img.shields.io/github/v/release/SELER33/33Turbo?style=flat-square&color=2563eb&label=最新版本)](https://github.com/SELER33/33Turbo/releases/latest)
[![Edge Add-ons](https://img.shields.io/badge/Microsoft%20Edge-官方商店已上架-0078d7?style=flat-square&logo=microsoftedge&logoColor=white)](https://microsoftedge.microsoft.com/addons/detail/ndcbccmmfbdhhapbgaknnmkjhhckgion)
[![CI Tests](https://img.shields.io/github/actions/workflow/status/SELER33/33Turbo/test.yml?style=flat-square&label=Tests)](https://github.com/SELER33/33Turbo/actions/workflows/test.yml)
[![Rust](https://img.shields.io/badge/Built%20with-Rust-orange?style=flat-square&logo=rust&logoColor=white)](Cargo.toml)
[![Platform](https://img.shields.io/badge/Platform-Windows%20x64-0ea5e9?style=flat-square)](https://github.com/SELER33/33Turbo/releases/latest)
[![License: MITNC-1.0](https://img.shields.io/badge/License-MITNC--1.0-dc2626?style=flat-square)](LICENSE)

[**🧩 Edge 官方商店安装**](https://microsoftedge.microsoft.com/addons/detail/ndcbccmmfbdhhapbgaknnmkjhhckgion) · [**⬇️ 下载 33Turbo.exe**](https://github.com/SELER33/33Turbo/releases/latest/download/33Turbo.exe) · [**📜 版本更新日志**](https://github.com/SELER33/33Turbo/releases) · [**🔒 隐私政策**](PRIVACY.md)

</div>

---

## ✨ 界面预览

| 多线程并发下载 · 实时分片与换链续传 | 网页音视频嗅探 · 原生无损合流 MP4 |
| :---: | :---: |
| ![33Turbo 多线程下载界面](docs/assets/preview-tasks.png) | ![33Turbo 流媒体嗅探与合流界面](docs/assets/preview-media.png) |

---

## 🎯 核心能力一览

| 模块 | 亮点特性 |
| :--- | :--- |
| **🚀 极速并发引擎** | 默认 **HTTP/1.1 真多连接（最高 64 并发）** + ALPN **HTTP/2 自动回退** + **动态 40% 尾部窃取** + 慢流熔断 + 302 最终 CDN 直连缓存，突破跨境与 GitHub Release 单流限速 |
| **♻️ 断点与换链续传** | 每 2 秒及暂停 / 关机（`WM_ENDSESSION`）原子落盘断点；限时预签名链接过期后，一键 **「🔄 换链续传」** 或手动贴新链继续下载，媒体分片重启后自动校验复用（[媒体恢复说明](STREAMING-RESUME.md)） |
| **🛡️ 高兼容防反爬接管** | 零快捷键极速上手：静态直链前置拦截、动态下载**先探测再取消**（失败无缝交还浏览器）、自动放行 `POST` 表单、主面板一键 **「🚫 此网站不接管」**、可控 **1 GB 回环 / 直落磁盘**分界 |
| **🎬 网页流媒体合流** | 自动嗅探 **HLS (`.m3u8`)**、**MPEG-DASH (`.mpd`)** 与 Bilibili 双轨 `.m4s`，纯 Rust 原生 **AES-128 解密**与 **ISO-BMFF fMP4 无损混流**（无需安装 FFmpeg，检测到本机 FFmpeg 时自动优先） |
| **🔄 多窗口共享与签名更新** | 同 Windows 用户下 Chrome / Edge 多窗口与 MCP 共享同一静默引擎；内置 **6 小时自动版本检查 + 签名校验 + 空闲静默安装 + 启动失败回滚**，并在设置中支持一键修复连接 |
| **🤖 可选 AI 工作台与镜像校验** | 内置零依赖 **`stdio` MCP Server** 与 `setup-ai` 一键接入 **Antigravity / DeepSeek Harness / Codex CLI**；命令行支持 `--mirror`（最多 8 镜像测速回退）与 `--sha256` 完整性校验 |

---

### v1.6.1 STA

修复多节目段 DASH 只保存第一段就显示完成的问题。时间连续、格式相容的单视频轨 TS 分片列表会按顺序保存。无法安全拼接时会提示换来源。尚未结束的直播请等待回放。已选画质但读取失败时自动重试一次，仍失败则暂停本次操作。

### v1.6.0

相比 v1.5.6，「本页媒体」会结合播放器、网络请求和嵌入页面自动更新，正在播放的视频优先显示。还没找到时点「深度嗅探」，检查网页公开的媒体链接、播放器配置、已加载资源和开放的网页组件。可在列表底部暂停本站嗅探。

按需查看缩略图、时长、画质、帧率、编码、预计大小和声音状态。可筛选、排序和展开疑似片段。修复同名不同集误合并、清单大小误过滤和错误页面混入列表。已识别的无后缀 HLS 和 DASH 清单由新版引擎按媒体类型下载。

请同时更新浏览器扩展和引擎。重新加载解压版扩展后刷新原网页。网站登录权限、浏览器可见范围和内容保护会影响识别结果，无法保证识别所有播放器。

### v1.5.6

相较 v1.5.5，「本页媒体」为每条视频显示画质栏。打开该页且引擎在线时，自动读取可见 HLS 和 DASH 视频的画质。可为每条视频单独选画质，批量下载也保留各自的选择。选「跟随统一画质」可恢复默认。仅检测到一个来源时会明确提示。

### v1.5.5

相较 v1.5.4，弹窗统一了圆角和按钮间距，外框随浏览器明暗模式切换。已保存的文件名独占一行，长名称自动换行。下载失败时，点「复制错误码」可复制识别到的 HTTP、Windows 或网络错误码。没有可识别的错误码时会显示「未提供错误码」。

### v1.5.4

加强断点续传与保存前的文件检查，支持限流等待、低磁盘空间暂停和同名文件保护。点「全部暂停」即可一起暂停正在下载和等待的任务。手动重复下载或删除有进度的任务时会提示确认。

### v1.5.3

暂停和等待中的任务现在可以一起排序。选择「下载顺序」，按住 ⠿ 拖动，或点「排最前」。暂停任务不会自动开始。重启引擎后，保存的队列会按原顺序显示为暂停。点「全部开始」即可按顺序分配空闲下载位置。

### v1.5.2

Windows 断点加密，跳转和换链不再携带旧登录信息，日志和诊断隐藏敏感内容。AI 工具仅可访问公网、管理当前连接创建的任务。以前的任务可从浏览器扩展管理。升级后请重新加载扩展并重启 AI 客户端。

### v1.5.1

扩展小窗口的操作统一为按钮。至少有两项排队时，选择「下载顺序」，按住任务左侧的 ⠿ 拖到目标上半部或下半部，蓝线标出放入位置。松开后共享引擎按新顺序启动等待任务，正在下载的文件不受影响。

### v1.5.0

打开扩展小窗口，点测速右边的「全部暂停」或「全部开始」管理队列。错误提示可悬停查看技术详情。「本页媒体」支持勾选、筛选和统一画质。普通文件可在「限速、备用地址与文件校验」中粘贴可信 SHA-256 和最多 8 个备用地址，校验不符的内容会被隔离。

共用 Windows 下载服务按内存分配连接。物理内存 ≤4、≤8、<16、≥16 GiB 的初始上限依次为 12、24、40、64。可用内存低于 512、1024、2048、4096 MiB 时分别限制到 4、8、16、32。取较低值，运行中限制新分段，不强行切断已连接的请求。64 指共享服务的下载并发上限，不代表操作系统线程总数。

### v1.4.0

- **画质与音质**　在「本页媒体」中，同名直链视频可用下拉框切换。HLS 和 DASH 点「选画质」查看网站提供的选项。有多条音轨时可按名称或码率选择。
- **备用线路与限流**　对哔哩哔哩播放信息中提供的 bilivideo.com / bilivideo.cn HTTPS 备用地址，扩展不带 Cookie 并行试读最多四条线路，优先使用最先返回媒体数据的线路，失败则保留原地址。普通文件遇到 HTTP 429、503 时降低并发，按 Retry-After（秒数或 HTTP 日期，最长一天）或指数退避重试。多连接吞吐持续下降时暂缓增加连接，再逐步恢复。

## ⚡ 30 秒快速开始

### 1. 安装浏览器扩展
- **Microsoft Edge（推荐）**：直接前往 [Edge 官方扩展商店](https://microsoftedge.microsoft.com/addons/detail/ndcbccmmfbdhhapbgaknnmkjhhckgion) 点击「获取」。
- **Chrome / Brave / 离线便携使用**：跳过此步，双击第 2 步的 `33Turbo.exe` 后按引导加载同目录自动释放的 `33Turbo-Extension/` 即可（约 5 秒）。

### 2. 下载并双击运行 `33Turbo.exe`（仅需一次）
从 [GitHub Releases](https://github.com/SELER33/33Turbo/releases/latest) 下载 **`33Turbo.exe`**（也可在 Edge 扩展弹窗首页直接点击下载按钮），放入一个**固定文件夹**后双击运行（无 cmd 黑窗）：
1. 自动为 **Edge / Chrome / Brave / Chromium** 注册当前用户 Native Messaging 宿主机（无需管理员权限）；
2. 自动在后台静默启动下载引擎（`127.0.0.1:17890`）；
3. 若移动了 `33Turbo.exe` 所在位置，在新位置重新双击一次即可自动修复路径。

> **可选：PowerShell 校验文件完整性**
> ```powershell
> Get-FileHash -Algorithm SHA256 .\33Turbo.exe
> Get-Content .\SHA256SUMS.txt
> ```

### 3. 开始使用
打开工具栏 **⚡ 33Turbo** 图标看到绿色 **「运行中」** 即可：
- 在任意网页点击下载自动高速接管（遇到反爬或 `POST` 表单自动无缝交还浏览器）；
- 在弹窗支持多行/通配符（如 `part_[01-10].zip`）批量导入、300 条历史搜索、1–10 并发队列调度与 6 秒无落盘多线程测速；
- 播放网页视频后点 **「🎬 本页媒体」** 一键选画质并合成为有声 MP4；
- 扩展检测到本机引擎或完成安装包下载后会自动隐藏首页下载按钮；如需重新获取，前往 **「设置 → 下载最新版引擎」**。

---

## 🔍 技术原理解析与安全架构

<details>
<summary><b>⚡ 为什么比浏览器原生下载快一个数量级？（展开查看调度原理）</b></summary>

1. **优先 HTTP/1.1 真多连接 + HTTP/2 自动回退**：浏览器下载 `*.githubusercontent.com` 时默认走 HTTP/2，将所有请求折叠到单条 TCP 流上，高 RTT / 丢包 / 单流 QoS 下拥塞窗口极易暴跌。33Turbo 默认启用 `.http1_only()` + `pool_max_idle_per_host(256)` 建立最高 **64 条独立 TCP/TLS 连接**聚合带宽，遇到明确拒绝 HTTP/1.1 的站点自动通过 Windows SChannel ALPN 回退至 HTTP/2。
2. **302 最终 CDN 直连缓存**：首线程探测大小并缓存 302 跳转后的真实 CDN 地址（如 `release-assets.githubusercontent.com`），后续分片直连目标节点。
3. **动态 40% 尾部窃取 + 429/503 自适应退避**：速度低于滚动均速 85% 且队列未拥堵时，自动切走最慢分片剩余量的 **40%**（最小 `256 KiB`）交给新连接，避免 99% 长尾卡死；遇到 HTTP 429/503 自动降速并逐步恢复。
4. **慢连接熔断与精确接力**：`6s–25s` 自适应首包超时 + 传输瞬时速度 `< 1 KB/s` 立即断开重连，50ms 内从精确已下偏移接力。
5. **随机偏移单文件直写 + 原生 Windows TLS**：通过 `FileExt::seek_write` 并发写入同一 `.turbodl` 临时文件避免大文件合并内存峰值；自动信任 Windows 系统根证书，无缝兼容 Watt Toolkit (Steam++) 等本地 HTTPS 加速工具。

</details>

<details>
<summary><b>🔒 安全设计、权限透明说明与可复现验证链条（展开查看）</b></summary>

- **本地 API 三层防护**：
  1. **每会话 256-bit Bearer Token**：每次启动写入 `~/.turbo-dl/session.token`，仅允许受信任的 33Turbo 扩展 ID（Edge 官方商店 `ndcbccmmfbdhhapbgaknnmkjhhckgion` 与本地开发版 `cghnhbiljhkniglhaiclbjklnoaanbbe`）经 Native Messaging 领取，所有 `/api/*` 强制常量时间鉴权。
  2. **严格 `Host` 与精确 `Origin` 校验**：精确校验 `127.0.0.1:<port>` / `localhost:<port>`（阻断 DNS Rebinding）与精确扩展 `Origin`（阻断前缀绕过与任意网页 CSRF）。
  3. **路径护栏 & 可执行文件保护**：禁止 `..` 路径穿越与 Windows 系统/自启动目录写入；自动净化 Windows 保留设备名（`CON`/`NUL`/`COM1`–`COM9`/`LPT1`–`LPT9`）与超长文件名；打开 `.exe/.msi/.bat/.ps1/.lnk` 等文件自动降级为资源管理器定位；回环流使用单次有效短时 `handover_token`。
- **流媒体 SSRF、凭据隔离与 DoS 防护**：
  - 公网 `.m3u8` / `.mpd` 清单禁止引用回环、链路本地（`169.254.169.254`）与私有内网地址（手动逐跳校验 3xx 重定向与直连 DNS，兼容局域网 NAS 与 Clash Fake-IP）。
  - `Authorization` 仅限严格同源透传，`Cookie` 仅限同源/同站且禁止 HTTPS→HTTP 降级；前置点击拦截强制校验 `e.isTrusted === true`；对清单体积（8 MiB）、密钥（1 KiB）、分片总数（20,000）、XML 深度（64）和批量导入（200 条）均设硬上限。
- **签名更新与零遥测**：自动更新包强制签名校验并在空闲时安装、启动自检失败自动回滚；所有 Release 由 GitHub Actions 云端构建（CI 依赖均锁定 40 位 Commit SHA），附带 `SHA256SUMS.txt` 与 [SLSA v1 构建溯源证明](https://github.com/SELER33/33Turbo/attestations)。隐私细节见 [PRIVACY.md](PRIVACY.md)。
- **为什么需要 `<all_urls>` 与 `cookies` 权限？** Cookie 仅在用户主动下载需登录站点（如私有 GitHub 仓库、网盘）瞬间透传给本机 `127.0.0.1` 引擎，**绝不写入断点、历史或日志，也绝不上传任何第三方服务器**。

</details>

---

## 🛠️ 命令行、镜像校验与 AI 工作台集成（可选）

### 常用命令行子命令
```powershell
# 静默安装（释放扩展 + 注册宿主机 + 后台启引擎，不弹窗）
.\33Turbo.exe install --silent

# 命令行高速下载 + 多镜像测速回退（最多 8 个）+ SHA-256 完整性校验（不匹配自动隔离为 .invalid）
.\33Turbo.exe get "https://example.org/file.zip" --mirror "https://mirror.example.org/file.zip" --sha256 <64位十六进制摘要> -o file.zip -t 32

# 一键检测并接入本地 AI 工作台（Antigravity / DeepSeek Harness / Codex CLI）
.\33Turbo.exe setup-ai            # 自动配置（可加 --client codex / --check / --uninstall）
.\33Turbo.exe mcp                 # 启动本地 stdio MCP Server（暴露 6 个下载与媒体工具）

# 干净卸载（停止后台引擎 + 清理浏览器 Native Messaging 注册表项）
.\33Turbo.exe uninstall
```

详见：[AI 本地工作台集成指南](ai-integrations/README.md) · [媒体断点恢复说明](STREAMING-RESUME.md) · [测试指南](TESTING.md)

---

## 🏗️ 从源码构建与项目结构

```powershell
cargo test              # 运行全部 Rust 单元测试与安全集成测试
cargo build --release   # 编译优化版单文件二进制（位于 target/release/Turbo-DL.exe）
.\test-local.ps1        # 运行全套 Rust + 扩展 + 引擎 + MCP 回归测试
```

<details>
<summary><b>📂 查看完整项目目录结构</b></summary>

```text
33Turbo/
├── Cargo.toml                         # Rust 项目配置与 Release 体积优化
├── PRIVACY.md / STREAMING-RESUME.md / TESTING.md
├── .github/workflows/
│   ├── release.yml                    # 锁定 SHA 的自动构建、33Turbo.exe 打包、SHA256 与 SLSA 溯源
│   └── test.yml                       # 自动测试流水线
├── src/
│   ├── main.rs                        # 无黑窗入口、Native Host 路由与 CLI 子命令
│   ├── config.rs                      # 配置持久化 (~/.turbo-dl/config.json) 与 Windows 系统代理
│   ├── security.rs                    # Bearer Token、Host/Origin 校验、路径护栏、SSRF 与凭据隔离
│   ├── server.rs                      # 本地 127.0.0.1 Axum RPC API 与三层安全中间件
│   ├── manager.rs                     # 任务队列并发调度、历史持久化、单次 Handover 与安全打开
│   ├── native_host.rs                 # Chrome/Edge Native Messaging 宿主机与双扩展 ID 白名单
│   ├── portable.rs                    # 内嵌扩展自解压、剪贴板引导与干净卸载
│   ├── update.rs / update.ps1         # 签名校验、空闲静默自更新与失败回滚
│   ├── mirrors.rs                     # 多镜像短样本测速回退与 SHA-256 校验隔离
│   ├── mcp.rs / setup_ai.rs           # 零依赖 stdio MCP Server 与 AI 工作台一键配置
│   ├── speedtest.rs                   # 6 秒无落盘多连接实时下载测速
│   └── downloader/                    # mod, types, client, storage, worker, hls, dash, dual, media, mp4mux, tests
├── extension/                         # Chrome / Edge MV3 扩展（编译时内嵌进 exe）
│   ├── manifest.json / _locales/{en,zh_CN}/messages.json
│   ├── background.js / content.js / popup.{html,css,js} / icons/
├── ai-integrations/                   # Antigravity / DeepSeek Harness / Codex 集成配置与 SKILL.md
└── tests/                             # 引擎、扩展、浏览器与 MCP 自动化回归测试套件
```

</details>

---

## 📄 License

本项目采用 **[MIT + NO CLAUDE License (MITNC-1.0)](LICENSE)**（`LicenseRef-MITNC-1.0`）发布：对除 **Anthropic, PBC** 及其关联方、爬虫与训练管线之外的所有个人、开发者与企业授予完整 MIT 宽松授权（含使用、修改、分发与商用），并保留 EU DSM 指令第 4(3) 条文本与数据挖掘权利。欢迎提交 Issue 与 Pull Request！
