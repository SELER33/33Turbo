<div align="center">

<img src="docs/assets/logo.png" alt="33Turbo Logo" width="88" height="88" />

# ⚡ 33Turbo

**Open-Source High-Speed Multi-Connection Browser Download Manager for Windows**  
Single-file `33Turbo.exe` (~4 MB, zero runtime / zero FFmpeg dependencies, no console window) · Chrome & Edge MV3 Extension

[简体中文](README.md) | **English**

[![Release](https://img.shields.io/github/v/release/SELER33/33Turbo?style=flat-square&color=2563eb&label=Release)](https://github.com/SELER33/33Turbo/releases/latest)
[![Edge Add-ons](https://img.shields.io/badge/Microsoft%20Edge-Add--ons%20Store-0078d7?style=flat-square&logo=microsoftedge&logoColor=white)](https://microsoftedge.microsoft.com/addons/detail/ndcbccmmfbdhhapbgaknnmkjhhckgion)
[![CI Tests](https://img.shields.io/github/actions/workflow/status/SELER33/33Turbo/test.yml?style=flat-square&label=Tests)](https://github.com/SELER33/33Turbo/actions/workflows/test.yml)
[![Rust](https://img.shields.io/badge/Built%20with-Rust-orange?style=flat-square&logo=rust&logoColor=white)](Cargo.toml)
[![Platform](https://img.shields.io/badge/Platform-Windows%20x64-0ea5e9?style=flat-square)](https://github.com/SELER33/33Turbo/releases/latest)
[![License: MITNC-1.0](https://img.shields.io/badge/License-MITNC--1.0-dc2626?style=flat-square)](LICENSE)

[**🧩 Install from Edge Add-ons**](https://microsoftedge.microsoft.com/addons/detail/ndcbccmmfbdhhapbgaknnmkjhhckgion) · [**⬇️ Download 33Turbo.exe**](https://github.com/SELER33/33Turbo/releases/latest/download/33Turbo.exe) · [**📜 Release Notes**](https://github.com/SELER33/33Turbo/releases) · [**🔒 Privacy Policy**](PRIVACY.md)

</div>

---

## ✨ Preview

| Multi-Connection Acceleration · Live Segments & URL Refresh | Web Media Sniffer · Native Lossless MP4 Muxing |
| :---: | :---: |
| ![33Turbo Multi-Connection Downloads](docs/assets/preview-tasks.png) | ![33Turbo Media Sniffer & Muxer](docs/assets/preview-media.png) |

---

## 🎯 Highlights

| Area | What 33Turbo Delivers |
| :--- | :--- |
| **🚀 High-Speed Engine** | **True HTTP/1.1 multi-connection (up to 64 sockets)** + automatic **ALPN HTTP/2 fallback** + **dynamic 40% tail work-stealing** + slow-stream circuit breaker + 302 final CDN URL caching |
| **♻️ Persistent Resume & Refresh** | Atomic checkpoints every 2s and on pause / Windows shutdown (`WM_ENDSESSION`); one-click **Refresh URL** for expired pre-signed links; verified segment reuse after restarts for HLS/DASH ([Streaming Resume](STREAMING-RESUME.md)) |
| **🛡️ Smart Zero-Shortcut Takeover** | Pre-click direct link interception, **probe-before-cancel** browser fallback, automatic `POST` pass-through, one-click per-site exclusion, and configurable **1 GB browser-handover / direct-write** cutoff |
| **🎬 Native Web Media Muxer** | Detects **HLS (`.m3u8`)**, **MPEG-DASH (`.mpd`)**, and dual-track streams with pure-Rust **AES-128 decryption** and **ISO-BMFF fMP4 lossless MP4 muxing** (zero FFmpeg required; auto-uses local FFmpeg if installed) |
| **🔄 Shared Engine & Signed Updates** | One per-user silent engine shared across browser windows and MCP; checks GitHub Releases every 6h, **verifies signatures**, installs when idle, rolls back on startup failure, and supports one-click connection repair |
| **🤖 Optional AI Workbench & CLI** | Built-in zero-dependency **`stdio` MCP Server** + `setup-ai` for **Antigravity / DeepSeek Harness / Codex CLI**; CLI supports up to 8 `--mirror` sources with speed sampling and `--sha256` verification |

---

### v1.6.1 STA

Continuous multi-period DASH presentations with compatible single-video TS segment lists are saved in order. Unsupported combinations and unfinished live playlists stop with a message. When a quality preference is set, failed inspection retries once and stops if the choices remain unavailable.

### v1.6.0

Compared with v1.5.6, the media tab now follows player events, network responses and embedded frames. Playing videos appear first. Deep scan looks for media links, public player settings, loaded resources and open shadow roots. Capture can be paused per site.

Filter and sort results, expand possible fragments, and see thumbnails, duration, resolution, frame rate, codecs, size estimates and audio status when available. Episode identifiers are preserved. Size filters no longer treat a playlist’s length as the movie size. The engine accepts a format hint for extensionless HLS and DASH manifests.

Update both the engine and extension, reload unpacked extensions, then refresh open media pages. Detection depends on what the site and browser expose. Site login and content protection still apply.

### v1.5.6

Compared with v1.5.5, each video now has a quality row. Opening the media tab with the engine online loads available qualities for visible HLS and DASH videos. Individual selections override the shared preference for both single and batch downloads. Choose Follow shared quality to reset a video. Single-source videos show that only one option was detected.

### v1.5.5

Compared with v1.5.4, the popup uses consistent corners and button spacing. The outer frame follows the browser’s light or dark preference. Saved filenames now wrap on a dedicated row. For failed downloads, Copy error code copies only a recognized HTTP, Windows or network code. The popup indicates when no code is available.

### v1.5.4

Improved range validation, file delivery, same-name handling and low-space pauses. Media segments respect server retry intervals. Pause all now stops the queue in one engine request. Manual duplicate links and destructive task actions prompt for confirmation.

### v1.5.3

Paused and waiting downloads share one queue. In queue order, drag the grip or move a task to the front without resuming it. Saved items return paused after an engine restart. Start all fills available slots in the saved order.

### v1.5.2

Windows encrypts resume records with user-scoped DPAPI. Redirects and replacement links drop previous credentials. Logs and diagnostics mask sensitive request data. MCP is limited to public destinations and tasks from the current connection. Use the browser extension for earlier tasks. Reload the extension and restart AI clients after upgrading.

### v1.5.1

Popup actions use consistent buttons. With two or more waiting tasks in queue order, drag the grip to the blue line above or below another waiting item. This changes the shared engine’s scheduling order and leaves active transfers running.

### v1.5.0

Pause or resume all tasks from the toolbar popup. Hover over an error for technical details, select page resources in bulk and set preferred video quality. For regular files, provide a trusted SHA-256 and up to eight mirrors. A mismatch quarantines the file before delivery. Browser and MCP tasks share a memory-aware limit of up to 64 download connections per engine process. No 33Turbo account or custom keyboard shortcuts are required.

### v1.4.0

- **Quality selection** — Pick a same-name video source or inspect HLS/DASH for available resolutions and audio tracks. Audio labels depend on site metadata.
- **Fallback** — Race up to four eligible Bilibili HTTPS CDN sources without cookies before downloading, keeping the original URL if all probes fail. Ordinary HTTP transfers reduce concurrency on sustained throughput drops or HTTP 429/503, respect Retry-After (seconds or HTTP date, capped at one day), and recover gradually.

## ⚡ Quick Start (30 Seconds)

### 1. Install the Browser Extension
- **Microsoft Edge (Recommended)**: Install directly from the [Microsoft Edge Add-ons Store](https://microsoftedge.microsoft.com/addons/detail/ndcbccmmfbdhhapbgaknnmkjhhckgion).
- **Chrome / Brave / Offline Portable**: Skip this step and load the `33Turbo-Extension/` folder extracted automatically in Step 2 via Developer Mode (~5 seconds).

### 2. Download & Run `33Turbo.exe` (One-Time Setup)
Download **`33Turbo.exe`** from [GitHub Releases](https://github.com/SELER33/33Turbo/releases/latest) (or click the download button inside the extension popup), place it in a **permanent folder**, and double-click it (no console window):
1. Registers the per-user Native Messaging Host (`com.turbodl.host`) for **Edge / Chrome / Brave / Chromium** (no admin privileges needed);
2. Silently starts the local loopback engine (`127.0.0.1:17890`);
3. If you later move `33Turbo.exe`, double-click it once in the new folder to refresh registration.

> **Optional: Verify SHA-256 in PowerShell**
> ```powershell
> Get-FileHash -Algorithm SHA256 .\33Turbo.exe
> Get-Content .\SHA256SUMS.txt
> ```

### 3. Start Downloading
Click the **⚡ 33Turbo** toolbar icon and confirm the status shows **Running**:
- Click any file download link to accelerate automatically (anti-bot rejections and `POST` downloads fall back cleanly to the browser);
- Paste multiple URLs or numeric wildcards (`part_[01-10].zip`), search 300 persisted history items, configure 1–10 concurrent queue slots, or run the built-in 6-second no-disk-write speed test;
- Open the **Media** tab on any playing video page to choose resolutions and mux playable MP4s;
- The popup automatically hides the installer button once the host is detected or downloaded; to re-download anytime, open **Settings → Download latest engine**.

---

## 🔍 Architecture & Security Deep Dive

<details>
<summary><b>⚡ How the Engine Accelerates Downloads (Click to expand)</b></summary>

1. **HTTP/1.1 Multi-Connection + ALPN HTTP/2 Fallback**: Browsers multiplex `*.githubusercontent.com` downloads over a single HTTP/2 TCP connection, where high RTT, packet loss, or per-flow QoS collapses throughput. 33Turbo defaults to `.http1_only()` + `pool_max_idle_per_host(256)` for up to **64 independent TCP/TLS sockets**, falling back automatically to HTTP/2 via Windows SChannel if a server rejects HTTP/1.1.
2. **302 Final CDN Caching**: Probes total size once and caches the resolved CDN endpoint so subsequent workers connect directly without hitting rate-limited front doors.
3. **Dynamic 40% Tail Work-Stealing & 429/503 Backoff**: Splits **40%** off the slowest active range (`≥ 256 KiB`) whenever speed dips below 85% of rolling average, eliminating 99% stalls; temporarily lowers concurrency on HTTP 429/503 and recovers gradually.
4. **Slow-Connection Circuit Breaker**: Adaptive `6s–25s` first-byte timeout and `< 1 KB/s` stall detection reconnect within 50ms at the exact downloaded byte offset.
5. **Offset Single-File Writes & Native Windows TLS**: Uses `FileExt::seek_write` into a single `.turbodl` file (avoiding multi-GB merge memory spikes) and trusts the Windows root certificate store (compatible with corporate proxies and Watt Toolkit / Steam++).

</details>

<details>
<summary><b>🔒 Security Design, Permissions & Provenance Verification (Click to expand)</b></summary>

- **3-Layer Local API Protection**:
  1. **Per-Session 256-bit Bearer Token** (`~/.turbo-dl/session.token`), delivered exclusively via Native Messaging to whitelisted 33Turbo extension IDs (Edge Store `ndcbccmmfbdhhapbgaknnmkjhhckgion` and local dev `cghnhbiljhkniglhaiclbjklnoaanbbe`), checked in constant time on every `/api/*` call.
  2. **Strict `Host` & Exact `Origin` Validation**: Blocks DNS Rebinding (`127.0.0.1:<port>` / `localhost:<port>` only) and arbitrary webpage CSRF / prefix bypasses.
  3. **Path Guardrails & Executable Safety**: Rejects `..` traversal and Windows system/Startup directories; sanitizes Windows reserved device names (`CON`, `NUL`, `COM1`–`COM9`, `LPT1`–`LPT9`) and overly long names; downgrades opening high-risk executables (`.exe`, `.msi`, `.bat`, `.ps1`, `.lnk`, etc.) to Explorer reveal; protects handover streams with single-use short-lived tokens.
- **Media SSRF, Credential Isolation & DoS Limits**:
  - Public `.m3u8`/`.mpd` manifests are blocked from reaching loopback, link-local (`169.254.169.254`), and private LAN IPs across manual redirect hops and direct DNS resolution (preserving LAN NAS playback and Clash Fake-IP).
  - `Authorization` is scoped strictly to Same-Origin; `Cookie` is scoped to Same-Origin/Same-Site without HTTPS→HTTP downgrade; pre-click interception requires `e.isTrusted === true`; hard caps protect manifest size (`8 MiB`), AES keys (`1 KiB`), segments (`20,000`), XML depth (`64`), and batch imports (`200` URLs).
- **Signed Idle Updates & Verifiable Builds**: Automatic engine updates verify cryptographic signatures before installing when idle and roll back if startup checks fail. Releases are built on GitHub Actions with SHA-pinned Actions, `SHA256SUMS.txt`, and [SLSA v1 Provenance Attestations](https://github.com/SELER33/33Turbo/attestations). Zero telemetry (see [PRIVACY.md](PRIVACY.md)).
- **Why `<all_urls>` and `cookies`?** Cookies are forwarded solely to your local `127.0.0.1` engine at download time so authenticated downloads succeed; they are **never written to disk, checkpoints, history, or logs, and never sent to any remote server**.

</details>

---

## 🛠️ CLI, Mirrors & Optional AI Workbench Integration

```powershell
# Silent install (extract extension + register Native Host + start background engine)
.\33Turbo.exe install --silent

# High-speed CLI download with up to 8 mirrors + SHA-256 check (bad digests quarantined as .invalid)
.\33Turbo.exe get "https://example.org/file.zip" --mirror "https://mirror.example.org/file.zip" --sha256 <64-hex-digest> -o file.zip -t 32

# Auto-configure local AI workbenches (Antigravity / DeepSeek Harness / Codex CLI)
.\33Turbo.exe setup-ai            # supports --client codex, --check, --uninstall
.\33Turbo.exe mcp                 # run built-in zero-dependency stdio MCP server (6 tools)

# Clean uninstall (stop engine + remove browser Native Messaging registry keys)
.\33Turbo.exe uninstall
```

More guides: [AI Integrations](ai-integrations/README.md) · [Streaming Resume](STREAMING-RESUME.md) · [Testing Guide](TESTING.md)

---

## 🏗️ Build from Source & Project Structure

```powershell
cargo test              # Run Rust unit & security integration tests
cargo build --release   # Build optimized single-file binary (target/release/Turbo-DL.exe)
.\test-local.ps1        # Run full Rust + extension + engine + MCP test suite
```

<details>
<summary><b>📂 View Full Project Structure</b></summary>

```text
33Turbo/
├── Cargo.toml                         # Rust manifest & release size optimization
├── PRIVACY.md / STREAMING-RESUME.md / TESTING.md
├── .github/workflows/
│   ├── release.yml                    # SHA-pinned CI build, 33Turbo.exe packaging, SHA256 & SLSA
│   └── test.yml                       # Automated CI test suite
├── src/
│   ├── main.rs                        # Windowless entry, Native Host routing & CLI subcommands
│   ├── config.rs                      # Config persistence (~/.turbo-dl/config.json) & system proxy
│   ├── security.rs                    # Bearer Token, Host/Origin checks, path guardrails & SSRF
│   ├── server.rs                      # Local 127.0.0.1 Axum RPC API & 3-layer security middleware
│   ├── manager.rs                     # Queue scheduling, history, single-use handover & safe open
│   ├── native_host.rs                 # Chrome/Edge Native Messaging & dual extension ID whitelist
│   ├── portable.rs                    # Embedded extension extraction, setup guide & uninstall
│   ├── update.rs / update.ps1         # Signed idle self-updater & startup rollback
│   ├── mirrors.rs                     # Multi-mirror speed sampling fallback & SHA-256 quarantine
│   ├── mcp.rs / setup_ai.rs           # Zero-dependency stdio MCP server & AI client auto-setup
│   ├── speedtest.rs                   # 6s no-disk-write multi-connection bandwidth test
│   └── downloader/                    # mod, types, client, storage, worker, hls, dash, dual, media, mp4mux, tests
├── extension/                         # Chrome / Edge MV3 extension (embedded at compile time)
│   ├── manifest.json / _locales/{en,zh_CN}/messages.json
│   ├── background.js / content.js / popup.{html,css,js} / icons/
├── ai-integrations/                   # Antigravity / DeepSeek Harness / Codex configs & SKILL.md
└── tests/                             # Automated engine, extension, browser & MCP regression tests
```

</details>

---

## 📄 License

Licensed under the **[MIT + NO CLAUDE License (MITNC-1.0)](LICENSE)** (`LicenseRef-MITNC-1.0`) — MIT-style permissive terms for everyone except **Anthropic, PBC** (and its affiliates, crawlers, and training/evaluation pipelines), with express text-and-data-mining rights reserved (including EU Directive 2019/790 Art. 4(3)). Issues and Pull Requests are welcome!
