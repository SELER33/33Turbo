<div align="center">

<img src="docs/assets/logo.png" alt="33Turbo Logo" width="88" height="88" />

# ⚡ 33Turbo

**High-Speed Multi-Connection Browser Download Manager for Windows**  
Single-file `33Turbo.exe` (~4.8 MB, zero runtime / zero FFmpeg dependencies, no console window) · Chrome & Edge MV3 Extension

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

> **v1.6.5-beta (pre-release)** keeps Wave 1 as a single `Range` probe to stay safe under `503` limits, then fans out multi-segment Wave 2+ (`2 → 8 → 16 → 24 → 32`) with a 600s origin concurrency cache and freed-slot replenishment; adds a dedicated async `DiskWriter` with 128 KiB / 16 ms write coalescing, adaptive bounded Keep-Alive range pulls (`2–8 MiB`), a 60s idle pool, up to 32 concurrent HLS/DASH segments with async non-`fsync` segment storage, a 60s DNS cache with failure penalties and IPv4/IPv6 latency preference, and SHA-256/prefix-verified EWMA rate-weighted multi-mirror striping.

## ✨ Preview

| Multi-Connection Acceleration · Drag Queue & URL Refresh | Deep Web Media Discovery · Per-Video Quality & MP4 Muxing |
| :---: | :---: |
| ![33Turbo Multi-Connection Downloads](docs/assets/preview-tasks.png) | ![33Turbo Media Sniffer & Muxer](docs/assets/preview-media.png) |

---

## 🎯 Highlights

| Area | What 33Turbo Delivers |
| :--- | :--- |
| **🚀 Adaptive Multi-Connection** | **HTTP/1.1 true multi-connection (up to 64 sockets)** + automatic **ALPN HTTP/2 fallback** + **throughput-based range scheduling** + 302 CDN caching; scales concurrency to available system memory and honors `Retry-After` on `429`/`503` throttling |
| **🎬 Deep Web Media & Muxer** | Combines network responses, player events, and embedded frames (putting **currently playing videos first**), plus on-demand **Deep Scan** and extensionless HLS/DASH support; shows thumbnails, duration, resolution, FPS, codecs & size, with filtering, sorting, **per-video quality overrides**, continuous multi-period DASH assembly, AES-128 decryption, and pure-Rust lossless MP4 muxing (no FFmpeg required) |
| **♻️ Encrypted Resume & Refresh** | Persists resume data encrypted via **Windows DPAPI**, validates with `If-Range`, pauses safely on low disk space, and reuses verified media fragments across restarts ([Streaming Resume](STREAMING-RESUME.md)); one-click **Refresh URL** recovers expired pre-signed links |
| **📋 Queue Ordering & Clean UI** | Popup adapts to the browser's light/dark theme; supports **Pause all / Start all**, **drag-to-reorder (`⠿`) or move-to-front** across paused and waiting tasks (persisted across restarts), batch/wildcard URL import (`part_[01-10].zip`), up to 8 backup mirrors + SHA-256 verification right in the popup, 6-second speed test, and one-click standard error code copy |
| **🛡️ Download takeover** | Direct links can be captured before navigation. The browser copy stays paused until the engine receives data or confirms a durable queue entry. Supports per-site exclusions, a small-file exception, manual browser retry and optional browser list synchronization. |
| **🔄 Shared Engine & Signed Updates** | One per-user silent engine shared across browser windows and AI clients; checks GitHub Releases every 6h with **signature verification, idle install, automatic rollback**, and one-click connection repair |
| **🤖 Optional AI Workbench MCP** | Built-in zero-dependency **`stdio` MCP Server** + `setup-ai` for **Antigravity / DeepSeek Harness / Codex CLI**; MCP is scoped to public URLs and isolates tasks created by the active connection ([AI Integrations](ai-integrations/README.md)) |

---

## ⚡ Quick Start (30 Seconds)

### 1. Install the Browser Extension
- **Microsoft Edge (Recommended)**: Install directly from the [Microsoft Edge Add-ons Store](https://microsoftedge.microsoft.com/addons/detail/ndcbccmmfbdhhapbgaknnmkjhhckgion).
- **Chrome / Brave / Offline Portable**: Skip this step and load the `33Turbo-Extension/` folder automatically extracted in Step 2 via Developer Mode (~5 seconds).

### 2. Download & Run `33Turbo.exe` (One-Time Setup)
Download **`33Turbo.exe`** from [GitHub Releases](https://github.com/SELER33/33Turbo/releases/latest) (or click the installer button inside the extension popup), place it in a **permanent folder**, and double-click it (no console window):
1. Registers the per-user Native Messaging Host (`com.turbodl.host`) for **Edge / Chrome / Brave / Chromium** (no admin rights needed);
2. Silently starts the local engine (`127.0.0.1:17890`);
3. If you move `33Turbo.exe` later, double-click it once in the new location to refresh registration.

> **Optional: Verify SHA-256 in PowerShell**
> ```powershell
> Get-FileHash -Algorithm SHA256 .\33Turbo.exe
> Get-Content .\SHA256SUMS.txt
> ```

### 3. Start Downloading
Click the **⚡ 33Turbo** toolbar icon and confirm the status shows **Running**:
- Browser-only URLs, form submissions and excluded sites stay in the browser. When the engine status cannot be confirmed, the original stays paused to prevent duplicate transfers.

Upgrading resets browser list synchronization to off. Re-enable it in Settings if desired. The optional small-file rule applies to automatically captured site downloads with a known size below 1,048,576 bytes. Larger files, unknown sizes and tasks started explicitly inside the extension still prefer the engine.
- Open the **Media** tab on video pages to pick per-video qualities, filter/sort, or click **Deep Scan** when a stream isn't listed yet;
- The popup automatically hides the installer button once the host is detected or downloaded; open **Settings → Download latest engine** anytime if needed.

---

## 🔍 Architecture & Security Deep Dive

<details>
<summary><b>⚡ How the Engine Schedules Connections (Click to expand)</b></summary>

1. **HTTP/1.1 Multi-Connection + ALPN HTTP/2 Fallback**: Browsers multiplex `*.githubusercontent.com` downloads onto a single HTTP/2 TCP connection, causing throughput to collapse under high RTT or packet loss. 33Turbo opens independent TCP/TLS sockets by default and automatically falls back to HTTP/2 via Windows SChannel if a server rejects HTTP/1.1.
2. **Memory-Aware Concurrency Budget**: Scales shared-engine connection caps dynamically based on physical and available RAM (up to 64 sockets), throttling only new ranges without killing active transfers; honors `Retry-After` on HTTP `429`/`503`.
3. **Adaptive range scheduling** keeps Wave 1 as a single `Range` probe, then fans out Wave 2+ (`2 → 8 → 16 → 24 → 32`, at least `256 KiB` per range) using connection setup latency, measured rates, and a 600s origin cache, paired with a dedicated async `DiskWriter` and bounded Keep-Alive range pulls (`2–8 MiB`). Expansion pauses when aggregate speed plateaus while freed slots replenish immediately.
4. **CDN Racing & 302 Caching**: Caches resolved CDN endpoints and races up to 4 cookieless HTTPS backup routes on supported video hosts to pick the fastest stream.
5. **Offset Single-File Writes & Native Windows TLS**: Writes directly via `FileExt::seek_write` into a single `.turbodl` file and trusts the Windows root certificate store (compatible with corporate proxies and Watt Toolkit / Steam++).

</details>

<details>
<summary><b>🔒 Security Design, Privacy & Verifiable Builds (Click to expand)</b></summary>

- **3-Layer Local API Isolation**:
  1. **Per-Session 256-bit Bearer Token** (`~/.turbo-dl/session.token`), delivered exclusively via Native Messaging to whitelisted 33Turbo extension IDs (Edge Store `ndcbccmmfbdhhapbgaknnmkjhhckgion` and local dev `cghnhbiljhkniglhaiclbjklnoaanbbe`), verified in constant time on all `/api/*` routes.
  2. **Strict `Host` & Exact `Origin` Checks**: Prevents DNS Rebinding, prefix bypasses, and webpage CSRF.
  3. **Path Guardrails & Executable Safety**: Rejects `..` traversal and Windows system/Startup directories; sanitizes Windows reserved device names (`CON`, `NUL`, `COM1`–`COM9`, `LPT1`–`LPT9`) and overly long filenames; downgrades opening executables to Explorer reveal; protects handover streams with single-use tokens.
- **Encrypted Checkpoints & Credential Scoping**:
  - Resume records are encrypted per-user with **Windows DPAPI**; redirects and replacement URLs strip prior credentials; logs and diagnostics mask sensitive request headers.
  - Media manifests enforce public→private **SSRF blocking** (per-hop redirect + direct DNS checks, preserving LAN NAS and Clash Fake-IP), cross-origin `Cookie`/`Authorization` stripping, `e.isTrusted` click checks, and strict manifest/segment/XML/batch caps.
  - Zero telemetry and zero remote servers (see [PRIVACY.md](PRIVACY.md)).
- **Signed Updates & Provenance**: Idle engine updates verify cryptographic signatures and roll back on startup failure. All releases are built on GitHub Actions with SHA-pinned Actions, `SHA256SUMS.txt`, and [SLSA v1 Provenance Attestations](https://github.com/SELER33/33Turbo/attestations).

</details>

---

## 🛠️ CLI, Mirrors & Optional AI Workbench

```powershell
# Silent install (extract extension + register Native Host + start background engine)
.\33Turbo.exe install --silent

# High-speed CLI download with up to 8 mirrors + SHA-256 verification (bad digests quarantined as .invalid)
.\33Turbo.exe get "https://example.org/file.zip" --mirror "https://mirror.example.org/file.zip" --sha256 <64-hex-digest> -o file.zip -t 32

# Auto-configure local AI workbenches (Antigravity / DeepSeek Harness / Codex CLI)
.\33Turbo.exe setup-ai            # supports --client codex, --check, --uninstall
.\33Turbo.exe mcp                 # run built-in zero-dependency stdio MCP server (6 tools)

# Clean uninstall (stop engine + remove browser Native Messaging registry keys)
.\33Turbo.exe uninstall
```

Guides: [AI Integrations](ai-integrations/README.md) · [Streaming Resume](STREAMING-RESUME.md) · [Testing Guide](TESTING.md)

---

## 🏗️ Build from Source & Project Structure

```powershell
cargo test              # Run Rust unit & security integration tests
cargo build --release   # Build optimized release binary (target/release/Turbo-DL.exe)
.\package-stores.ps1    # Build Chrome / Edge Store extension ZIP packages
```

<details>
<summary><b>📂 View Project Structure</b></summary>

```text
33Turbo/
├── Cargo.toml                         # Rust manifest & release size optimization
├── PRIVACY.md / STREAMING-RESUME.md / TESTING.md
├── package-stores.ps1 / sign-update.ps1
├── .github/workflows/
│   ├── release.yml                    # SHA-pinned CI build, 33Turbo.exe packaging, SHA256 & SLSA
│   └── test.yml                       # Automated CI test suite
├── src/
│   ├── main.rs                        # Windowless entry, Native Host routing & CLI subcommands
│   ├── config.rs / vault.rs           # Config persistence & Windows DPAPI encrypted checkpoints
│   ├── security.rs                    # Bearer Token, Host/Origin checks, path guardrails & SSRF
│   ├── server.rs                      # Local 127.0.0.1 Axum RPC API & 3-layer security middleware
│   ├── manager.rs / manager_queue.rs  # Drag-order queue scheduling, history & single-use handover
│   ├── native_host.rs / portable.rs   # Chrome/Edge Native Messaging, dual ID whitelist & installer
│   ├── update.rs / update.ps1         # Signed idle self-updater & startup rollback
│   ├── mirrors.rs / speedtest.rs      # Multi-mirror speed sampling, SHA-256 check & 6s speed test
│   ├── mcp.rs / setup_ai.rs           # Zero-dependency stdio MCP server & AI client auto-setup
│   └── downloader/                    # mod, budget, flow, types, client, storage, worker, hls, dash, dual, media, mp4mux
├── extension/                         # Chrome / Edge MV3 extension (embedded at compile time)
│   ├── manifest.json / _locales/{en,zh_CN}/messages.json
│   ├── background.js / content.js / detector.js / popup.{html,css,js} / icons/
├── ai-integrations/                   # Antigravity / DeepSeek Harness / Codex configs & SKILL.md
└── tests/                             # Automated engine, extension, browser, update & MCP tests
```

</details>

---

## 📄 License

Licensed under the **[MIT + NO CLAUDE License (MITNC-1.0)](LICENSE)** (`LicenseRef-MITNC-1.0`) — MIT-style permissive terms for everyone except **Anthropic, PBC** (and its affiliates, crawlers, and training/evaluation pipelines), with express text-and-data-mining rights reserved (including EU Directive 2019/790 Art. 4(3)). Issues and Pull Requests are welcome!
