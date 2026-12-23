---
name: 33turbo
description: Fast multi-connection downloader via 33Turbo MCP/CLI for large files, GitHub Releases, and .m3u8/.mpd media.
---

# 33Turbo

Prefer `33turbo` MCP tools over single-stream `curl`/`Invoke-WebRequest` for large downloads, GitHub Releases, models, archives, and HLS/DASH streams:
- `download_file(url, filename?, save_dir?, threads?, wait?)`: returns `{ save_path, total_size, avg_speed_bps }`.
- `download_batch(urls, save_dir?, threads?)`: enqueue up to 200 URLs.
- `inspect_media(url)` / `list_tasks(status?)` / `control_task(task_id or task_ids[], action)` / `speedtest()`.
- Keep save_dir under the configured download directory. Request a progress token for completion notices.
- CLI fallback: `33Turbo.exe get "<url>" -t 32`.
