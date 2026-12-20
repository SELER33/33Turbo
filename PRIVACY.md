# Privacy Policy / 隐私政策 — TurboDL

Last Updated / 更新日期: 2026-12-20

## Overview / 概述

**TurboDL** is a local multi-connection download manager companion extension for Microsoft Edge and Chrome. It communicates exclusively with the user's own local native engine (`Turbo-DL.exe`) listening on loopback `127.0.0.1`.

**TurboDL** 是一款配合本机多线程下载引擎（`Turbo-DL.exe`）使用的浏览器下载助手扩展，仅与用户本机回环地址 `127.0.0.1` 通信。

---

## 1. Data Collection & Transmission / 数据收集与传输

- **Zero Telemetry / 零遥测**：TurboDL does **not** collect, track, sell, or transmit any browsing history, analytics, crash reports, or personal information to the developer or any third-party server.
- **Local-Only Processing / 仅本机处理**：All communication happens strictly between the browser extension and the local `Turbo-DL.exe` process running on `127.0.0.1` (authenticated via a per-session 256-bit random Bearer Token delivered over Chrome/Edge Native Messaging).

---

## 2. How Permissions Are Used / 权限使用说明

| Permission | Purpose / 用途 |
| :--- | :--- |
| `downloads` | Detect and take over browser downloads as configured by the user, and optionally sync completed files back into the browser's download list. / 按用户设置接管浏览器下载，并在完成后同步回浏览器下载列表。 |
| `cookies` & `<all_urls>` | Read session cookies only at the moment a user initiates a download from an authenticated site (e.g., private GitHub releases or cloud drives) and pass them strictly to the local `127.0.0.1` engine so the download succeeds. **Cookies are never written to disk, checkpoints, history, or logs, and are stripped automatically on cross-site media sub-resources.** / 仅在用户发起需登录站点的下载瞬间读取必要 Cookie 并传给本机 `127.0.0.1` 引擎；绝不写入磁盘断点、历史记录或日志，跨源流媒体子资源会自动剥离凭据。 |
| `webRequest` | Read-only observation of HTTP request headers (anti-hotlink `Referer`/`Origin`), HTTP methods (`POST` pass-through), and media stream URLs (`.m3u8`/`.mpd`/video/audio) so users can inspect and download media from the current tab. / 只读观察防盗链请求头、请求方法（自动放行 `POST` 表单下载）以及当前标签页的音视频流地址。 |
| `nativeMessaging` | Launch, stop, and exchange the per-session authentication token with the user's local `Turbo-DL.exe` engine (`com.turbodl.host`). / 与本机 `Turbo-DL.exe` 通信，实现一键静默启停引擎与下发每会话随机令牌。 |
| `storage` | Store extension preferences in `chrome.storage.local` and temporary session state (detected tab media & session token) in memory-only `chrome.storage.session`. / 保存扩展设置及仅驻留内存的会话状态。 |
| `contextMenus` & `notifications` & `activeTab` & `alarms` | Provide right-click "Download with TurboDL", download completion notifications, one-click current-site blacklist toggle, and background handover cleanup. / 提供右键加速下载、下载完成通知、一键拉黑当前站点及后台同步监控。 |

---

## 3. Data Storage & Retention / 数据存储与保留

- All settings, download history, and resume checkpoints are stored locally on the user's computer (`chrome.storage.local` and `~/.turbo-dl/`).
- Sensitive credentials (`Cookie`, `Authorization`) are strictly kept in memory during active transfer and are **never** persisted to checkpoints, history, or log files.
- Uninstalling the extension and running `Turbo-DL.exe uninstall` removes all local registration data.

---

## 4. Open Source & Contact / 开源与联系方式

TurboDL is open-source software. You can audit the complete source code or report privacy/security questions via GitHub Issues:

- Repository: https://github.com/SELER33/turbo-dl
- Issues / Contact: https://github.com/SELER33/turbo-dl/issues
