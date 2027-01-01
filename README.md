<div align="center">

<img src="docs/assets/logo.png" alt="33Turbo Logo" width="88" height="88" />

# ⚡ 33Turbo

**面向 Windows 的高速多线程浏览器下载器**  
单文件 `33Turbo.exe`（约 4.8 MB，零运行库 / 零 FFmpeg 依赖，无黑窗） · 深度整合 Chrome / Edge MV3 扩展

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

> **v1.6.5-beta（测试预发布版）** 优化高延迟弱网并发爬坡（首波保持单 Range 探测避免触发 `503`，确认 `206` 后二波多段直扩 `2 → 8 → 16 → 24 → 32`、同源 600s 并发缓存与槽位释放即刻补位），加入独立异步 `DiskWriter` 写线程 + 128 KiB / 16 ms 写聚合、自适应有界 Keep-Alive 分块拉取（`2–8 MiB`）、60s 闲置连接池、HLS/DASH 最多 32 并发与异步无 `fsync` 分片落盘、带故障惩罚与 IPv4/IPv6 延迟偏好评分的 60s DNS 缓存，以及经 SHA-256 与前缀核验的多镜像 EWMA 加权联合分片下载。

## ✨ 界面预览

| 多线程并发下载 · 队列拖拽与换链续传 | 网页音视频深度嗅探 · 按视频选画质合流 MP4 |
| :---: | :---: |
| ![33Turbo 多线程下载界面](docs/assets/preview-tasks.png) | ![33Turbo 流媒体嗅探与合流界面](docs/assets/preview-media.png) |

---

## 🎯 核心能力一览

| 模块 | 亮点特性 |
| :--- | :--- |
| **🚀 极速自适应并发** | **HTTP/1.1 真多连接（最高 64 并发）** + ALPN **HTTP/2 自动回退** + **按实测速度动态分段** + 302 CDN 直连缓存；按本机内存自动调节并发上限，遇到 `429`/`503` 遵循 `Retry-After` 智能退避 |
| **🎬 深度网页媒体合流** | 结合网络请求、播放器事件与嵌入框架自动发现媒体（**正在播放优先**），支持「深度嗅探」与无后缀清单识别；展示缩略图/时长/分辨率/帧率/编码/预计大小，支持筛选排序、**按每条视频独立选画质**、多节目段 DASH 连续拼接、AES-128 解密与纯 Rust 无损合流 MP4（无需 FFmpeg） |
| **♻️ 加密断点与换链续传** | 断点记录使用 **Windows DPAPI** 加密落盘，支持 `If-Range` 版本校验、低磁盘空间自动暂停与跨重启媒体分片校验复用（[媒体恢复说明](STREAMING-RESUME.md)）；限时链接过期后一键 **「🔄 换链续传」** 或贴新链继续 |
| **📋 直观队列与现代弹窗** | 扩展弹窗自动跟随浏览器明暗主题；支持「全部暂停 / 全部开始」、暂停与等待任务**同队列拖拽（`⠿`）或置顶排序**（重启保持顺序）、多行/通配符（`part_[01-10].zip`）批量导入、弹窗内填写最多 8 条备用镜像与 SHA-256 校验、6 秒无落盘测速与一键复制标准错误码 |
| **🛡️ 下载接管** | 直链可在点击时接管。浏览器已发起的下载先暂停，在本机收到数据或确认队列保存后取消原任务。支持网站排除、小文件例外、手动改用浏览器及可选的下载列表同步。 |
| **🔄 多窗口共享与签名更新** | 同 Windows 用户下 Chrome / Edge 多窗口与 AI 客户端共享同一静默引擎；支持每 6 小时自动检查新版、**签名验证 + 空闲静默更新 + 启动失败回滚**，并在设置中支持一键修复连接 |
| **🤖 可选 AI 工作台集成** | 内置零依赖 **`stdio` MCP Server** 与 `setup-ai` 一键接入 **Antigravity / DeepSeek Harness / Codex CLI**；MCP 仅限公网地址并隔离当前会话任务，与浏览器管理互不干扰（[AI 集成指南](ai-integrations/README.md)） |

---

## ⚡ 30 秒快速开始

### 1. 安装浏览器扩展
- **Microsoft Edge（推荐）**：直接前往 [Edge 官方扩展商店](https://microsoftedge.microsoft.com/addons/detail/ndcbccmmfbdhhapbgaknnmkjhhckgion) 点击「获取」。
- **Chrome / Brave / 离线便携**：跳过此步，双击第 2 步的 `33Turbo.exe` 后按引导加载同目录释放的 `33Turbo-Extension/` 即可（约 5 秒）。

### 2. 下载并运行 `33Turbo.exe`（仅需一次）
从 [GitHub Releases](https://github.com/SELER33/33Turbo/releases/latest) 下载 **`33Turbo.exe`**（也可在 Edge 扩展弹窗首页直接点击下载按钮），放入**固定目录**后双击运行（无 cmd 黑窗）：
1. 自动为 **Edge / Chrome / Brave / Chromium** 注册当前用户 Native Messaging 宿主机（无需管理员权限）；
2. 自动在后台静默启动本地下载引擎（`127.0.0.1:17890`）；
3. 若日后移动了 `33Turbo.exe` 的位置，在新目录重新双击一次即可自动修复连接。

> **可选：PowerShell 校验文件完整性**
> ```powershell
> Get-FileHash -Algorithm SHA256 .\33Turbo.exe
> Get-Content .\SHA256SUMS.txt
> ```

### 3. 开始高速下载
点击工具栏 **⚡ 33Turbo** 图标看到绿色 **「运行中」** 即可使用：
- 网页下载默认优先交给本机。表单提交、浏览器临时地址和排除的网站仍由浏览器处理。无法确认引擎是否仍在下载时，浏览器原任务保持暂停，防止重复下载。

升级时恢复直接保存的默认设置。需要浏览器下载记录时，请重新开启「下载完成后同步到浏览器下载列表」。小文件例外仅适用于网页自动接管。开启后先等网站返回大小，严格小于 1,048,576 字节的文件留给浏览器，等于阈值或大小未知时优先由本机处理。扩展内手动创建的下载仍由本机处理。
- 播放网页视频后点 **「🎬 本页媒体」** 查看画质、筛选排序并一键合流有声 MP4（未自动发现时可点「深度嗅探」）；
- 扩展确认本机引擎可用或安装包下载完成后，会自动隐藏首页下载按钮；如需重新获取，打开 **「设置 → 下载最新版引擎」**。

---

## 🔍 技术原理解析与安全架构

<details>
<summary><b>⚡ 调度原理：如何跑满带宽并避免 99% 卡死？（展开查看）</b></summary>

1. **优先 HTTP/1.1 真多连接 + HTTP/2 自动回退**：浏览器下载 `*.githubusercontent.com` 等站点时默认将请求复用到单条 HTTP/2 TCP 流，高延迟或丢包环境下吞吐极易骤降。33Turbo 默认建立多条独立 TCP/TLS 连接并行拉取，遇到拒绝 HTTP/1.1 的服务器自动经 Windows SChannel ALPN 回退至 HTTP/2。
2. **内存自适应并发预算**：共享引擎根据物理内存与当前可用内存动态分配并发连接上限（最高 64 连接），仅约束新增分段而不强行切断进行中的传输；遇到 HTTP `429`/`503` 自动遵循 `Retry-After` 退避并逐步恢复。
3. **按连接速度与同源记忆分配剩余内容**。首波保持单个 `Range` 探测以规避服务端限流；确认支持 `206` 后按 `2 → 8 → 16 → 24 → 32` 扇出（每段至少 `256 KiB`），并结合独立异步 `DiskWriter` 与有界 Keep-Alive 分块（`2–8 MiB`）降低建连与落盘抖动。总速度不再明显提高时暂缓扩容，槽位释放即刻补位。
4. **多线路择优与 302 CDN 缓存**：缓存 302 跳转后的真实 CDN 地址；针对哔哩哔哩等提供多条备用 HTTPS 节点的内容，不带 Cookie 并行试读最多 4 条线路优先选用最快节点。
5. **随机偏移单文件直写 + 原生 Windows TLS**：通过 `FileExt::seek_write` 直接写入 `.turbodl` 临时文件避免合并内存峰值，并自动信任 Windows 系统根证书（兼容 Watt Toolkit / Steam++ 等本地加速工具）。

</details>

<details>
<summary><b>🔒 安全设计、隐私保护与构建溯源（展开查看）</b></summary>

- **本地 API 三层隔离**：
  1. **每会话 256-bit Bearer Token**：启动时写入 `~/.turbo-dl/session.token`，仅允许白名单扩展 ID（Edge 官方商店 `ndcbccmmfbdhhapbgaknnmkjhhckgion` 与本地开发版 `cghnhbiljhkniglhaiclbjklnoaanbbe`）通过 Native Messaging 获取，所有 `/api/*` 强制常量时间鉴权。
  2. **严格 `Host` 与精确 `Origin` 校验**：阻断 DNS Rebinding、前缀绕过与任意网页 CSRF。
  3. **路径护栏 & 文件保护**：禁止 `..` 穿越与系统/自启动目录写入；净化 Windows 保留设备名（`CON`/`NUL`/`COM1`–`COM9`/`LPT1`–`LPT9`）与超长文件名；打开可执行文件自动降级为资源管理器定位；回环流使用单次有效 `handover_token`。
- **凭据加密与脱敏**：
  - 断点文件在 Windows 下采用当前用户 **DPAPI 加密**；重定向或换链自动剥离旧凭据，日志与诊断信息自动掩码敏感请求头；
  - 流媒体解析实施公网→内网 **SSRF 拦截**（逐跳校验重定向与直连 DNS，兼容局域网 NAS 与 Clash Fake-IP）、跨源 `Cookie`/`Authorization` 隔离、`e.isTrusted` 真实点击校验与 DoS 体积/分片上限保护；
  - Cookie 仅在下载瞬间传给本机 `127.0.0.1` 引擎，**零遥测、绝不上传任何第三方服务器**（详见 [PRIVACY.md](PRIVACY.md)）。
- **签名自更新与可复现构建**：自动更新包强制签名验证、空闲安装、启动自检失败回滚；所有 Release 由 GitHub Actions 云端构建（依赖锁定 40 位 Commit SHA），附带 `SHA256SUMS.txt` 与 [SLSA v1 构建溯源证明](https://github.com/SELER33/33Turbo/attestations)。

</details>

---

## 🛠️ 命令行、多镜像校验与 AI 工作台（可选）

```powershell
# 静默安装（释放扩展 + 注册宿主机 + 后台启引擎，不弹窗）
.\33Turbo.exe install --silent

# 命令行高速下载 + 多镜像测速回退（最多 8 个）+ SHA-256 校验（不符自动隔离为 .invalid）
.\33Turbo.exe get "https://example.org/file.zip" --mirror "https://mirror.example.org/file.zip" --sha256 <64位十六进制摘要> -o file.zip -t 32

# 一键检测并接入本地 AI 工作台（Antigravity / DeepSeek Harness / Codex CLI）
.\33Turbo.exe setup-ai            # 支持 --client codex / --check / --uninstall
.\33Turbo.exe mcp                 # 启动本地 stdio MCP Server（暴露 6 个工具）

# 干净卸载（停止后台引擎 + 清理浏览器 Native Messaging 注册表项）
.\33Turbo.exe uninstall
```

相关文档：[AI 集成指南](ai-integrations/README.md) · [媒体断点恢复说明](STREAMING-RESUME.md) · [开发与测试指南](TESTING.md)

---

## 🏗️ 从源码构建与项目结构

```powershell
cargo test              # 运行 Rust 单元与安全集成测试
cargo build --release   # 编译 Release 二进制（target/release/Turbo-DL.exe）
.\package-stores.ps1    # 生成 Chrome / Edge 商店上传包
```

<details>
<summary><b>📂 查看项目目录结构</b></summary>

```text
33Turbo/
├── Cargo.toml                         # Rust 项目配置与 Release 体积优化
├── PRIVACY.md / STREAMING-RESUME.md / TESTING.md
├── package-stores.ps1 / sign-update.ps1
├── .github/workflows/
│   ├── release.yml                    # 锁定 SHA 的自动构建、33Turbo.exe 打包、SHA256 与 SLSA 溯源
│   └── test.yml                       # 自动测试流水线
├── src/
│   ├── main.rs                        # 无黑窗入口、Native Host 路由与 CLI 子命令
│   ├── config.rs / vault.rs           # 配置持久化与 Windows DPAPI 断点加密存储
│   ├── security.rs                    # Bearer Token、Host/Origin 校验、路径护栏、SSRF 与凭据隔离
│   ├── server.rs                      # 本地 127.0.0.1 Axum RPC API 与三层安全中间件
│   ├── manager.rs / manager_queue.rs  # 队列拖拽排序、并发调度、历史持久化与单次 Handover
│   ├── native_host.rs / portable.rs   # Chrome/Edge Native Messaging、双 ID 白名单与自解压安装
│   ├── update.rs / update.ps1         # 签名校验、空闲静默自更新与失败回滚
│   ├── mirrors.rs / speedtest.rs      # 多镜像测速回退、SHA-256 隔离与 6 秒无落盘测速
│   ├── mcp.rs / setup_ai.rs           # 零依赖 stdio MCP Server 与 AI 工作台一键配置
│   └── downloader/                    # mod, budget, flow, types, client, storage, worker, hls, dash, dual, media, mp4mux
├── extension/                         # Chrome / Edge MV3 扩展（编译时内嵌进 exe）
│   ├── manifest.json / _locales/{en,zh_CN}/messages.json
│   ├── background.js / content.js / detector.js / popup.{html,css,js} / icons/
├── ai-integrations/                   # Antigravity / DeepSeek Harness / Codex 集成配置与 SKILL.md
└── tests/                             # 引擎、扩展、浏览器、更新与 MCP 回归测试套件
```

</details>

---

## 📄 许可协议

本项目采用 **[MIT + NO CLAUDE License (MITNC-1.0)](LICENSE)**（`LicenseRef-MITNC-1.0`）发布：对除 **Anthropic, PBC** 及其关联方、爬虫与训练管线之外的所有个人、开发者与企业授予完整 MIT 宽松授权（含使用、修改、分发与商用），并保留 EU DSM 指令第 4(3) 条文本与数据挖掘权利。欢迎提交 Issue 与 Pull Request！
