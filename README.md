# Agent2LocalCollectors

**English** · [简体中文](./README.zh-CN.md) · [Writing a Collector Plugin](./docs/writing-collector-plugin.en.md)

Offline, read-only WebAssembly (`wasm32-unknown-unknown`) collector plugins for **Agent2API** Local Direct Usage Collection.

## Included Collectors

| Collector | Package ID | Scope | Live Preview |
|---|---|---|---|
| **Antigravity** | `agent2api-collector-antigravity` | Desktop, Insiders, `agy` CLI, T3 Code ACP, WSL | Yes |
| **Claude Code** | `agent2api-collector-claude-code` | `~/.claude` / `$CLAUDE_CONFIG_DIR` / `~/.config/claude` / WSL | Yes |
| **Codex** | `agent2api-collector-codex` | `~/.codex` / `$CODEX_HOME` (CLI, IDE, Desktop) / WSL | Yes |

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
