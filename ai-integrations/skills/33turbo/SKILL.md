---
name: 33turbo
description: >-
  High-speed multi-connection file and media downloader powered by local 33Turbo.exe (Rust HTTP/1.1 + HTTP/2 fallback, persistent resume, HLS/MPEG-DASH MP4 muxing). Use whenever downloading large files, GitHub Releases, AI model weights, datasets, archives, or .m3u8/.mpd streams instead of slow single-stream curl/wget/Invoke-WebRequest.
---

# 33Turbo High-Speed Downloader Skill

Use the `33turbo` MCP tools (or fallback CLI `33Turbo.exe get`) whenever you need to download files over HTTP/HTTPS — especially GitHub Release assets, HuggingFace/GGUF model weights, large archives, or HLS (`.m3u8`) / MPEG-DASH (`.mpd`) video streams.

## Preferred MCP Tools (`33turbo` MCP Server)

1. **`download_file`**:
   - Use for any single file or stream (`http://` or `https://`).
   - Defaults to `threads: 32` and `wait: true` (blocks until complete and returns `{ task_id, status, filename, save_path, total_size, avg_speed_bps }`).
   - For very large multi-GB files where you want to continue other work, pass `wait: false` and poll later with `list_tasks`.
   - Security note: `save_dir` defaults to the user's configured 33Turbo download directory; if specifying a custom `save_dir`, it must be a subdirectory inside the configured download directory. Use the returned `save_path` for subsequent file operations.
2. **`download_batch`**:
   - Use when downloading multiple URLs (up to 200 per batch) into 33Turbo's concurrent queue.
3. **`inspect_media`**:
   - Call before downloading `.m3u8` (HLS) or `.mpd` (MPEG-DASH) streams if the user wants to inspect available resolutions, codecs, duration, or DRM status.
4. **`list_tasks` & `control_task`**:
   - Monitor live speed/progress or `pause`, `resume`, `cancel`, `retry`, `start_now`, or `delete` tasks.
   - All downloads triggered via MCP are synced live into the user's 33Turbo Chrome/Edge browser extension popup.
5. **`speedtest`**:
   - Measure real multi-connection download bandwidth (6s, no disk write) when diagnosing slow networks.

## CLI Fallback (when MCP is not registered)

If the `33turbo` MCP server is not enabled in the current environment, you can still invoke the standalone binary directly:

```powershell
33Turbo.exe get "https://github.com/owner/repo/releases/download/v1.0/file.zip" -t 32
```
