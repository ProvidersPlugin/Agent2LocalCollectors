# Agent2LocalCollectors

**English** · [简体中文](./README.zh-CN.md) · [Writing a Collector Plugin](./docs/writing-collector-plugin.en.md)

> [!NOTE]
> Issues are disabled in this repository — please submit all bug reports, plugin issues, and feature discussions in the main repository: [aimod-cc/Agent2API Issues](https://github.com/aimod-cc/Agent2API/issues). Pull requests are welcome; before opening a PR, please read the [PR Guide](./.agents/skills/pr-guide/SKILL.md) (target `beta`).

Offline, read-only WebAssembly (`wasm32-unknown-unknown`) collector plugins for **Agent2API** Local Direct Usage Collection.

## Included Collectors

| Collector | Package ID | Scope | Live Preview |
|---|---|---|---|
| **Antigravity** | `agent2api-collector-antigravity` | Desktop, Multi-Instance Windows, Insiders, `agy` CLI, T3 Code ACP, Orca (`agy-sessions`), WSL | Yes |
| **Claude Code** | `agent2api-collector-claude-code` | `~/.claude` / `$CLAUDE_CONFIG_DIR` / `~/.config/claude` / WSL | Yes |
| **Codex** | `agent2api-collector-codex` | `~/.codex` / `$CODEX_HOME` (CLI, IDE, Desktop) / WSL | Yes |
| **Cline** | `agent2api-collector-cline` | VS Code / Cursor / Windsurf / VSCodium / Trae / Antigravity / Kiro (`saoudrizwan.claude-dev`), `~/.cline` CLI, Remote/WSL | Yes |
| **Gemini CLI** | `agent2api-collector-gemini-cli` | `~/.gemini` / `$GEMINI_CLI_HOME` / `$GEMINI_CONFIG_DIR` / `$GEMINI_DATA_DIR` (JSON & JSONL), WSL | Yes |
| **Kimi CLI** | `agent2api-collector-kimi-cli` | `~/.kimi-code` / `~/.kimi` / `$KIMI_CODE_HOME` / `$KIMI_SHARE_DIR` / `$KIMI_HOME` / `$KIMI_DATA_DIR`, WSL | Yes |
| **OpenCode** | `agent2api-collector-opencode` | `$XDG_DATA_HOME/opencode` / `~/.local/share/opencode` / AppData (SQLite & Legacy JSON), WSL | Yes |
| **Roo Code** | `agent2api-collector-roo-code` | VS Code / Cursor / Windsurf / VSCodium / Trae / Antigravity / Kiro (`rooveterinaryinc.roo-cline`), `~/.roo`, Remote/WSL | Yes |

## Security Model

- Zero network access (`http.*` / `websocket.*` capabilities are rejected by host).
- Zero write access (strictly read-only file and SQLite snapshot queries).
- Every path access is restricted to `allowed_roots` declared in `wasm.json` plus user-configured custom directories.

## Build

```bash
node scripts/build.mjs                 # Build all collectors to dist/
node scripts/build.mjs antigravity     # Build a single collector
node scripts/build.mjs --check-only    # Validate manifests and assets
```
