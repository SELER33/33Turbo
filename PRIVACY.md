# Privacy Policy / 隐私政策 — 33Turbo

Last Updated / 更新日期: 2026-12-26

## Overview / 概述

**33Turbo** is a local multi-connection download manager companion extension for Microsoft Edge and Chrome. It controls downloads through the user's own local native engine (`33Turbo.exe`) listening on loopback `127.0.0.1`.

**33Turbo** 是一款配合本机多线程下载引擎（`33Turbo.exe`）使用的浏览器下载助手扩展，通过用户本机回环地址 `127.0.0.1` 通信。

---

**Updates / 更新** — When enabled, the extension checks GitHub Releases every six hours while the engine is online. GitHub receives ordinary network metadata such as IP and user agent. The engine retrieves the signature and package from GitHub. No download URLs, cookies or task history are included in update checks. Disable automatic updates in Settings. / 引擎在线时默认每六小时查询 GitHub 发行版，GitHub 可见 IP 和客户端标识等网络信息。更新仅请求版本、签名及安装包，不附带下载链接、Cookie 或历史记录。可在设置中关闭自动更新。

## 1. Data Collection & Transmission / 数据收集与传输

- **Zero Telemetry / 零遥测**：33Turbo does **not** collect, track, sell, or transmit any browsing history, analytics, crash reports, or personal information to the developer or any third-party server.
- **Local-Only Processing / 仅本机处理**：Download control messages pass between the browser extension and the local `33Turbo.exe` process running on `127.0.0.1` (authenticated via a per-session 256-bit random Bearer Token delivered over Chrome/Edge Native Messaging).

---

## 2. How Permissions Are Used / 权限使用说明

| Permission | Purpose / 用途 |
| :--- | :--- |
| `downloads` | Detect and take over browser downloads as configured by the user, and optionally sync completed files back into the browser's download list. / 按用户设置接管浏览器下载，并在完成后同步回浏览器下载列表。 |
| `cookies` & `<all_urls>` | Read site cookies for media manifest inspection and user-initiated downloads and pass them strictly to the local `127.0.0.1` engine so the download succeeds. **Cookies are never written to disk, checkpoints, history, or logs, and are stripped automatically on cross-site media sub-resources.** / 读取媒体清单或发起下载时读取必要的站点 Cookie 并传给本机 `127.0.0.1` 引擎；绝不写入磁盘断点、历史记录或日志，跨源流媒体子资源会自动剥离凭据。 |
| `webRequest` | Read-only observation of HTTP request headers (anti-hotlink `Referer`/`Origin`), HTTP methods (`POST` pass-through), and media stream URLs (`.m3u8`/`.mpd`/video/audio) so users can inspect and download media from the current tab. / 只读观察防盗链请求头、请求方法（自动放行 `POST` 表单下载）以及当前标签页的音视频流地址。 |
| `nativeMessaging` | Launch, stop, and exchange the per-session authentication token with the user's local `33Turbo.exe` engine (`com.turbodl.host`). / 与本机 `33Turbo.exe` 通信，实现一键静默启停引擎与下发每会话随机令牌。 |
| `storage` | Store extension preferences in `chrome.storage.local` and temporary session state (detected tab media & session token) in memory-only `chrome.storage.session`. / 保存扩展设置及仅驻留内存的会话状态。 |
| `contextMenus` & `notifications` & `activeTab` & `alarms` | Provide right-click "Download with 33Turbo", download completion notifications, one-click current-site blacklist toggle, and background handover cleanup. / 提供右键加速下载、下载完成通知、一键拉黑当前站点及后台同步监控。 |

---

## 3. Data Storage & Retention / 数据存储与保留

- All settings, download history, and resume checkpoints are stored locally on the user's computer (`chrome.storage.local` and `~/.turbo-dl/`).
- Sensitive credentials (`Cookie`, `Authorization`) are strictly kept in memory during active transfer and are **never** persisted to checkpoints, history, or log files.
- Uninstalling the extension and running `33Turbo.exe uninstall` removes all local registration data.

---

## 4. Open Source & Contact / 开源与联系方式

33Turbo is open-source software. You can audit the complete source code or report privacy/security questions via GitHub Issues:

- Repository: https://github.com/SELER33/33Turbo
- Issues / Contact: https://github.com/SELER33/33Turbo/issues

## v1.5.0

近期保存目录和画质偏好保存在本机。下载普通文件时，用户提供的备用地址会收到不带原网站 Cookie 的试读请求。校验在本机完成。导出地址会去掉查询参数和片段，链接路径仍可能包含私人信息，分享前请检查。

## v1.5.2

普通文件断点和媒体任务索引由 Windows 当前用户 DPAPI 加密。断点可能包含恢复下载所需的临时链接。下载文件、分片和历史记录没有整体加密。旧日志及备份不会自动清理。仅在同源同路径发送原 Cookie，跳转不转发登录凭据。部分网站可能需要回到原网页重新开始。MCP 使用公网直连，每个新版 MCP 进程仅管理自己创建的任务。浏览器仍可管理全部任务。

Windows user-scoped DPAPI protects file checkpoints and media task indexes. Resume data can contain temporary URLs. Downloaded files, fragments and history remain readable. Existing logs and backups are not retroactively sanitized. Original cookies require the same origin and path. Redirects lose credentials. Some sites may require a fresh download from the original page. Updated MCP clients connect directly to public destinations and only manage tasks from their own process. The browser manages all tasks. This boundary does not protect against software running with the same Windows user's privileges.

## v1.5.3

队列顺序和没有断点的等待请求使用当前 Windows 用户的 DPAPI 在本地加密保存。恢复下载所需的链接可能含临时参数。队列文件不保存 Cookie、来源页和额外请求头。

The local queue stores ordered task IDs and pending requests without checkpoints under current-user Windows DPAPI protection. Links can contain temporary parameters. Cookies, referrers and extra request headers are omitted.

## v1.5.4

普通文件在首个断点写入前也由本机加密队列保留恢复信息，不记录 Cookie、来源页和额外请求头。镜像测速记录仅在内存中使用来源站点与速度，最长 10 分钟。扩展弹窗在本机检查历史文件是否仍在原位置。

Ordinary transfers can recover from the encrypted queue before their first checkpoint. Cookies, referrers and extra headers are omitted. Mirror performance samples use origins and rates in memory for up to ten minutes. The popup checks saved file locations locally.

## v1.5.5

扩展在本地检测浏览器的明暗偏好。点击「复制错误码」只会把识别到的错误码写入剪贴板，不复制完整报错、下载链接或文件名。

The popup reads the browser’s color preference locally. Copy error code writes only the recognized code to the clipboard, excluding full error messages, download URLs and filenames.

## v1.5.6

打开「本页媒体」且本地引擎在线时，引擎会向对应媒体服务器请求可见视频的 HLS 或 DASH 清单以读取画质。请求沿用原有的来源页和 Cookie 限制。单条画质选择仅保留在本次弹窗中。

With the engine online, opening the media tab requests playlists or manifests for visible HLS and DASH videos from their media servers. Existing referrer and cookie restrictions apply. Per-video choices last only for the current popup session.

## v1.6.3 STB

接管统计只在扩展本地按原因累计次数，不包含网址、文件名、请求头或登录信息。选择「用浏览器下载」会让浏览器使用原网址重新获取文件，浏览器可能保存下载记录。点击「文件夹」时，Windows 在本机定位对应的资源管理器窗口并短暂前置。

Takeover counts are stored locally by category without URLs, filenames, request headers or credentials. Manual browser retry sends the original URL to the browser, which may retain download history. Opening a folder uses Windows locally to locate and briefly raise the matching Explorer window.

## v1.6.0

「本页媒体」在浏览器允许访问的网页和嵌入页面中观察播放器和请求。可用时在本机从视频帧生成缩略图。页面来源、媒体地址及元数据可能包含临时参数，仅在本地会话使用。会话缓存不保存画面和请求头。可暂停本站嗅探并清空该页列表，暂停选择保存在扩展本地设置。

点击「深度嗅探」会检查网页链接、播放器配置、开放的网页组件及资源加载记录。对当前页近期已成功加载的可疑媒体，每次最多向 4 个同源、不含查询参数的 HTTPS 地址请求前 2048 字节，不携带 Cookie 或授权头，不跟随重定向。此限制适用于文件头检查，读取画质清单及实际下载沿用原有站点凭据规则。

The extension observes media elements and requests on permitted pages and frames. It creates thumbnails locally where the browser permits frame access. Session data can include temporary media URLs. The session snapshot excludes thumbnails and request headers. Pausing a site clears its current list and stores that preference locally.

Manual deep scans examine links, player settings, open shadow roots and resource timing. A scan can request the first 2048 bytes of up to four recently observed same-origin HTTPS media candidates without query strings. These probes omit credentials and reject redirects. Playlist inspection and downloads use the existing site credential rules.
