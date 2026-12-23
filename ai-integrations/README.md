# 🤖 AI Local Workbench Integrations (MCP + Agent Skill)

**33Turbo v1.1.0+** ships a built-in, zero-dependency **Model Context Protocol (`stdio` MCP)** server inside the single `33Turbo.exe` binary (`33Turbo.exe mcp`).

All downloads started by AI agents automatically reuse your shared local `127.0.0.1:17890` daemon and appear **live** in your Edge / Chrome **33Turbo** extension popup!

---

## Exposed MCP Tools

| Tool | Purpose |
| :--- | :--- |
| `download_file` | Multi-connection HTTP/1.1 + H2 download for files, GitHub Releases, `.m3u8`, and `.mpd` streams (auto-waits and returns `save_path` & average speed) |
| `download_batch` | Enqueue up to 200 URLs into the concurrent download queue |
| `list_tasks` | Inspect active, queued, paused, failed, or completed tasks |
| `control_task` | `pause` / `resume` / `cancel` / `retry` / `start_now` / `delete` a task |
| `inspect_media` | Inspect `.m3u8` / `.mpd` resolutions, codecs, duration & DRM status |
| `speedtest` | Run the 6-second multi-connection no-disk-write bandwidth test |

---

## Quick Setup by AI Workbench

Replace `C:\\Path\\To\\33Turbo.exe` with the actual location of your `33Turbo.exe`.

### 1. Google Antigravity
- **MCP**: Copy [`antigravity/mcp_config.json`](antigravity/mcp_config.json) (or merge `mcpServers.33turbo`) into `~/.gemini/config/mcp_config.json` (or your workspace `.agents/mcp_config.json`).
- **Skill**: Copy [`skills/33turbo/`](skills/33turbo/SKILL.md) into `~/.gemini/config/skills/33turbo/` (or `.agents/skills/33turbo/`).

### 2. DeepSeek Harness (`dsh`)
- **MCP**: Merge [`deepseek-harness/cordis.patch.yml`](deepseek-harness/cordis.patch.yml) into your `cordis.yml` / `cordis.patch.yml`. Tools are automatically registered as `mcp__33turbo__*`.
- **Skill**: Point your skill directory (or `dsh-skills-anywhere`) to [`skills/33turbo/`](skills/33turbo/SKILL.md).

### 3. OpenAI Codex CLI
- **MCP**: Append [`codex/config.toml`](codex/config.toml) to `%USERPROFILE%\.codex\config.toml`.
- **Skill**: Copy [`skills/33turbo/`](skills/33turbo/SKILL.md) into `.agents/skills/33turbo/` (invoke via `$33turbo` or let Codex trigger automatically).

### 4. Claude Code / Cursor / Gemini CLI
Any MCP-compatible client works with the exact same `stdio` command:
```json
{
  "mcpServers": {
    "33turbo": {
      "command": "C:\\Path\\To\\33Turbo.exe",
      "args": ["mcp"]
    }
  }
}
```

## Automatic setup (v1.2.0)

Keep the EXE at its final location. Run `33Turbo.exe setup-ai` to configure detected user profiles or use `--client codex|antigravity|cursor|claude|deepseek` to select one. Restart the client afterwards.

- `setup-ai --check` compares managed settings and Skill content and requests the six tools from a real stdio subprocess. Client approval and discovery are separate.
- `setup-ai --uninstall` restores the original files when unchanged. Locally edited files are retained for manual merging. Backups alongside the originals can contain private configuration. Do not share them.
- Codex uses ~/.codex/config.toml, Antigravity uses ~/.gemini/config/mcp_config.json, Cursor uses ~/.cursor/mcp.json, and Claude Code uses ~/.claude.json. DeepSeek generates ~/.dsh/cordis.patch.yml for import. If your client uses a different layout, use the manual instructions above.
- Pass an array of up to 200 task_ids to control_task for bulk management. For completion progress, call download_file with wait=true and supply an MCP progress token. The optional TURBO_MCP_READONLY environment variable restricts the server to list_tasks. Relative save_dir paths resolve under the configured download directory.
