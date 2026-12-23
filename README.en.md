# ⚡ 33Turbo

**English** | [简体中文](README.md)

A **single-file portable Windows download manager** that fuses a **Rust high-speed multi-connection HTTP/1.1 + HTTP/2 engine** with an embedded **Chrome / Edge MV3 browser extension** (~**4.1 MiB** standalone `33Turbo.exe`, zero runtime dependencies, zero console window).

Designed to solve slow single-stream browser downloads on GitHub Releases, large AI model weights, and high-latency/lossy networks, 33Turbo implements an enhanced PCL2 `ModNet`-style dynamic work-stealing scheduler with all visual controls tucked neatly inside the browser extension popup.

## What's new in v1.3.2

Browser and MCP clients share a single per-user engine across ports. Active downloads, queued work, file delivery and speed tests block shutdown. Close legacy engines before upgrading.

Starting with updates from 1.3.1, the installed engine downloads the signature and package first, with parallel ranges and resume where supported. A failed or timed-out transfer or invalid package triggers a system download. Signature verification remains mandatory.

Queued probes preserve browser downloads. The popup shows component versions and offers connection repair. Run the new EXE once to upgrade older installations, restart the engine when idle and reload unpacked extensions. Store extensions update through their stores. By default, the extension checks GitHub every six hours while the Windows engine is online. Disable automatic updates in Settings. The Windows PowerShell updater verifies the signed version and SHA-256, waits for idle, checks health and attempts rollback on failure.

- Resume managed HLS VOD, static DASH and dual-track downloads after restart. Verified fragments are reused. A new URL or authorization may be required.
- Run `33Turbo.exe setup-ai` from a permanent location. Add `--check` to diagnose the integration or `--uninstall` to restore managed files. See [AI integrations](ai-integrations/README.md).
- For public files, pass `--sha256 <trusted-hex-digest>` and up to eight `--mirror <url>` arguments to `get`. Mirrors are sampled and tried in order. Each fallback starts a new transfer. A bad digest quarantines the file with an .invalid suffix.
- Unconfirmed browser takeovers fall back to the browser. HTTP 429/503 responses temporarily reduce concurrency.

---

## Why Is It an Order of Magnitude Faster Than Browser Downloads?

1. **HTTP/1.1 True Multi-Connection + Automatic ALPN HTTP/2 Fallback**
   - Browsers default to HTTP/2 for `*.githubusercontent.com` and most CDNs, multiplexing requests over a **single TCP connection** whose congestion window collapses under high RTT, packet loss, or per-flow QoS throttling.
   - 33Turbo defaults to `.http1_only()` + `pool_max_idle_per_host(256)`, opening up to **64 genuine independent TCP/TLS connections** to aggregate bandwidth. When a server explicitly requires HTTP/2 (`426`/`505`/ALPN rejection), it automatically falls back to HTTP/2 via Windows SChannel.
2. **302 Final CDN URL Caching**
   - The first worker probes without `Range` to discover total size and caches the resolved 302 CDN endpoint (e.g., `release-assets.githubusercontent.com`) for all subsequent segment workers, avoiding repeated handshakes against rate-limited front doors.
3. **Dynamic 40% Tail Work-Stealing & Adaptive Concurrency**
   - Maintains an offset-ordered segment list: whenever throughput dips below 85% of the rolling average and handshakes aren't congested, 33Turbo splits **40%** off the largest remaining segment (minimum `256 KiB`) and dispatches a fresh connection — eliminating "stuck at 99%" tails.
4. **Aggressive Slow-Connection Circuit Breaker**
   - Adaptive `6s–25s` first-byte timeout plus mid-transfer stall detection (`< 1 KB/s`) immediately aborts sluggish sockets and reconnects within 50ms at the exact downloaded byte offset.
5. **Direct Offset Single-File Writes + Native Windows TLS (SChannel)**
   - Writes concurrently into a single `.turbodl` file via `FileExt::seek_write` (no temporary chunk-merging memory spikes on multi-GB files).
   - Trusts the Windows system root certificate store natively, working seamlessly with corporate proxies and local TLS accelerators such as Watt Toolkit (Steam++).

---

## Key Features

- **Single-File Portable (`33Turbo.exe`)**: All MV3 extension assets are compiled directly into `33Turbo.exe` (~**3.6 MB**) via `include_bytes!`. Copy it to any PC or USB drive and double-click to auto-extract the extension and refresh Native Messaging registration.
- **Silent No-Console Engine & One-Click Toggle**: Built with `windows_subsystem = "windows"` and Chrome/Edge Native Messaging (`com.turbodl.host`). Start/stop the background engine directly from the extension popup, with optional auto-wake on download detection.
- **Cross-Reboot Persistent Resume & Expired URL Refresh**:
  - Atomically saves checkpoints to `~/.turbo-dl/checkpoints/*.json` every 2 seconds as well as on pause, error, and Windows shutdown (`WM_ENDSESSION`), restoring across reboots with a 64 KiB safety rollback and `Content-Range` size verification.
  - When short-lived pre-signed links expire (e.g., S3/R2/Azure SAS), resume from the exact checkpoint via one-click **Refresh URL** (auto-captures the fresh link from the origin page) or manual **Paste New URL**.
- **Configurable 1 GB Browser-Handover / Direct-Write Cutoff**: Optionally syncs completed files back into the browser's native `Ctrl+J` download list (`≤ 1 GB` synced by default, `> 1 GB` written directly to disk to avoid double disk I/O).
- **Queue Scheduling, Batch Wildcard Import, History & Built-in Speed Test**:
  - Max concurrent downloads (1–10) with "Start Now" priority override;
  - Multi-line & numeric wildcard batch import (`part_[01-10].zip`);
  - Persistent 300-item searchable download history, Windows `GetDiskFreeSpaceExW` free-space pre-check, and a no-disk-write multi-connection speed test inside the popup.
- **Zero-Shortcut Anti-Bot Compatible Takeover**:
  - Forwards real browser anti-hotlink headers (`Origin`, `Sec-Fetch-*`, `Accept-Language`), automatically passes `POST` form exports through to the browser;
  - **Pre-click direct link interception** captures high-confidence static archive/installer links before the browser consumes single-use signed URLs;
  - **Probe-before-cancel fallback**: pauses the browser download first, verifies `200`/`206` from the Rust engine before cancelling, and seamlessly hands back to the browser on strict anti-bot rejections;
  - **One-click site exclusion** right in the popup plus customizable excluded extensions.
- **Web Media Sniffer + Pure-Rust Native HLS / MPEG-DASH / MP4 Muxer (Zero FFmpeg Dependency)**:
  - Automatically sniffs `.m3u8` (HLS), `.mpd` (MPEG-DASH), dual-track Bilibili DASH streams, and direct audio/video links in the active tab (persisted in `chrome.storage.session` across MV3 worker sleep);
  - Native pure-Rust **HLS Master/Media** engine (separate `#EXT-X-MEDIA:TYPE=AUDIO` track muxing + `AES-128-CBC` decryption) and **MPEG-DASH `.mpd`** engine (`SegmentBase`, `SegmentTemplate` `$Number$`/`$Time$`/`SegmentTimeline`, `SegmentList`, and DRM detection);
  - Built-in **pure-Rust ISO-BMFF fMP4 dual-track lossless muxer** (automatically uses local `ffmpeg` `-c copy -movflags +faststart` if installed, or muxes playable audio+video `.mp4` natively with zero external tools).
- **Native AI Local Workbench Support (v1.1.0+, MCP Server + Agent Skill)**:
  - Built-in pure-Rust zero-dependency **Model Context Protocol (`stdio` MCP)** server via `33Turbo.exe mcp` — works out-of-the-box with **Antigravity**, **DeepSeek Harness (`dsh`)**, **OpenAI Codex CLI**, Claude Code, and Cursor;
  - Exposes 6 structured tools (`download_file`, `download_batch`, `list_tasks`, `control_task`, `inspect_media`, `speedtest`), auto-wakes the shared local daemon, and syncs live progress to your browser popup. See [ai-integrations/README.md](ai-integrations/README.md).

---

## Security & Privacy Architecture

- **3-Layer Local API Hardening**:
  1. **Per-Session 256-bit Bearer Token**: Generated on every engine start into `~/.turbo-dl/session.token`, delivered only to whitelisted 33Turbo extension IDs (official Microsoft Edge Add-ons Store ID `ndcbccmmfbdhhapbgaknnmkjhhckgion` and local unpacked ID `cghnhbiljhkniglhaiclbjklnoaanbbe`) via Native Messaging, stored in memory-only `chrome.storage.session`, and verified in constant time on all `/api/*` routes.
  2. **Strict `Host` & Exact `Origin` Checks**: Enforces exact loopback `Host` (`127.0.0.1:<port>` / `localhost:<port>`) against DNS Rebinding and exact extension `Origin` matching against prefix bypasses and webpage CSRF.
  3. **Path Guardrails & Executable Protection**: Constrains per-task `save_dir` inside the configured download folder, rejects `..` traversal and Windows system/Program Files/Startup directories, sanitizes Windows reserved device names (`CON`/`PRN`/`AUX`/`NUL`/`COM1`–`COM9`/`LPT1`–`LPT9`) and overly long filenames, downgrades opening high-risk executables (`.exe`/`.msi`/`.bat`/`.ps1`/`.lnk`, etc.) to Explorer reveal, and protects browser handover streams with single-use short-lived tokens.
- **Media SSRF, Credential Isolation & DoS Protection**:
  - **SSRF Isolation**: Public `.m3u8`/`.mpd` manifests are blocked from fetching loopback, link-local (`169.254.169.254`), or private LAN IP sub-resources across every manual redirect hop and direct DNS resolution (while preserving local LAN NAS playback).
  - **Cross-Origin Credential Isolation**: `Authorization` is forwarded strictly on exact Same-Origin; `Cookie` is forwarded only on Same-Origin/Same-Site (blocking HTTPS→HTTP downgrade) and stripped on third-party hosts.
  - **Trusted Clicks & Resource Caps**: Pre-click interception enforces `e.isTrusted === true`; streaming bounds cap manifests (`8 MiB`), AES keys (`1 KiB`), segments (`256 MiB`, max `20,000` segments), XML depth (`64`), XML nodes (`50,000`), and batch API imports (`200` URLs/request).
- **Privacy & Verification**: Zero telemetry, zero ads, zero remote servers (see [PRIVACY.md](PRIVACY.md)). Every release includes `SHA256SUMS.txt` and GitHub Actions SLSA build provenance attestations with all Actions pinned to 40-char commit SHAs.

---

## Quick Start (Pre-Built Binary)

### 1. Download `33Turbo.exe` and Verify Checksum
Download `33Turbo.exe` (~**3.6 MB**) and `SHA256SUMS.txt` from [GitHub Releases](../../releases/latest) into any folder (or USB drive). Verify integrity with PowerShell:

```powershell
Get-FileHash -Algorithm SHA256 .\33Turbo.exe
Get-Content .\SHA256SUMS.txt
```

### 2. Double-Click `33Turbo.exe` (One-Step Setup)
Double-clicking runs with **no console window** and automatically:
1. Extracts the embedded `33Turbo-Extension/` folder next to `33Turbo.exe`;
2. Registers the Native Messaging Host (`com.turbodl.host`) for **Chrome / Edge / Brave / Chromium** pointing to the current `33Turbo.exe` path;
3. Silently starts the local engine on `127.0.0.1:17890`;
4. Copies the extension folder path to your clipboard and shows a quick setup guide.

### 3. Install the Browser Extension
- **Option A (Edge Add-ons Store)**: Install directly from Microsoft Edge Add-ons (once listed) — `33Turbo.exe` natively trusts the official Edge Store extension ID.
- **Option B (Offline / Developer Mode, ~5 seconds)**:
  1. Open `edge://extensions` or `chrome://extensions`;
  2. Enable **Developer mode**;
  3. Click **Load unpacked** → press `Ctrl+V` to paste the copied extension path and confirm;
  4. Click the **⚡ 33Turbo** toolbar icon to see **Running**.

---

## Build from Source & CLI Commands

```powershell
# Run all unit & security integration tests
cargo test

# Build optimized single-file 33Turbo.exe
cargo build --release
```

Optional CLI subcommands:

```powershell
# Silent install (extract extension + register Native Host + start engine without dialog)
.\33Turbo.exe install --silent

# Clean uninstall (stop engine + remove browser Native Messaging registry keys)
.\33Turbo.exe uninstall

# Direct multi-connection CLI download
.\33Turbo.exe get "https://github.com/owner/repo/releases/download/v1.0/app.zip" -t 32

# Run as a local stdio MCP server (for Antigravity, DeepSeek Harness, Codex CLI, etc.)
.\33Turbo.exe mcp
```

---

## Project Structure

```text
turbo-dl/
├── Cargo.toml
├── PRIVACY.md                     # Bilingual privacy policy for Edge/Chrome Web Store
├── README.md / README.en.md       # Chinese & English documentation
├── .github/workflows/release.yml  # SHA-pinned CI build, SHA256SUMS.txt & SLSA attestation
├── src/
│   ├── main.rs                    # Windowless entry, Native Host routing, CLI subcommands
│   ├── config.rs                  # Config persistence (~/.turbo-dl/config.json) & system proxy
│   ├── security.rs                # Bearer Token, Host/Origin checks, SSRF & credential isolation
│   ├── downloader/
│   │   ├── mod.rs                 # Core scheduler (40% stealing, checkpoints, H2 fallback)
│   │   ├── hls.rs                 # Pure-Rust native HLS (.m3u8) engine + AES-128 decryption
│   │   ├── dash.rs                # Pure-Rust native MPEG-DASH (.mpd) parser & dual-track engine
│   │   ├── dual.rs                # Concurrent audio/video dual-track download coordinator
│   │   ├── mp4mux.rs              # Pure-Rust ISO-BMFF fMP4 lossless dual-track muxer
│   │   ├── types.rs               # Task request, snapshot, checkpoint, segment & rate limiter
│   │   ├── client.rs              # HTTP/1.1 & H2 clients, bounded safe media fetch, URL expiry
│   │   ├── storage.rs             # Disk pre-check, atomic checkpoints, filename sanitization
│   │   ├── worker.rs              # Per-segment worker, 403/stall breaker & zero-byte reclaim
│   │   └── tests.rs               # Downloader unit & integration tests
│   ├── manager.rs                 # Queue concurrency, history, single-use handover tokens
│   ├── server.rs                  # Local 127.0.0.1 Axum RPC API & 3-layer security middleware
│   ├── speedtest.rs               # No-disk-write multi-connection live speed test
│   ├── native_host.rs             # Chrome/Edge Native Messaging protocol & token delivery
│   └── portable.rs                # Embedded extension extraction, guide dialog & uninstall
└── extension/                     # Chrome / Edge MV3 browser extension (embedded at build time)
    ├── manifest.json
    ├── background.js
    ├── content.js                 # Trusted pre-click interceptor & page media scanner
    ├── popup.html / popup.css / popup.js
    └── icons/
```

## License

[MIT](LICENSE)
