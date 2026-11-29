# Writing a Local Usage Collector Plugin (Offline Read-Only WASM)

**English** · [简体中文](./writing-collector-plugin.md)

This guide explains how to build offline, strictly read-only WebAssembly (`wasm32-unknown-unknown`) collector plugins for **Agent2API Local Direct Usage Collection**.

For full schema details and review requirements, see [Agent2API Collector Plugin Guide](https://github.com/aimod-cc/Agent2API/blob/main/docs/collector-plugins.md).

---

## 1. Security Model & Hard Limits

- **Zero network**: Host rejects any network capability (`http.*`, `websocket.*`). Local logs and conversations never leave the machine.
- **Strictly read-only**: Only bounded read-only file APIs and read-only SQLite snapshot queries are exposed.
- **Only 4 permitted capabilities**: `wasm.json` `requires` may only pick from:
  1. `collector.fs.v1`
  2. `collector.sqlite.v1`
  3. `clock.v1`
  4. `runtime.platform.v1`
- **Mandatory path allowlist**: `wasm.json` must declare at least one `allowed_roots` entry. Runtime reads are strictly confined to declared roots plus user-configured custom directories.
- **Package limits**: ZIP ≤ **16 MiB**, max **128** entries, `memory_mib` between **8** and **256** (default `128`).

---

## 2. Layout & Manifests

Inside this repository, create `collectors/<slug>/` and add it to root `Cargo.toml`:

```text
collectors/<slug>/
├─ Cargo.toml
├─ pack.json
├─ wasm.json
├─ assets/
│  └─ icon.svg
└─ src/
   └─ lib.rs
```

Reference collectors: [`collectors/claude-code`](../collectors/claude-code), [`collectors/codex`](../collectors/codex), [`collectors/antigravity`](../collectors/antigravity).

### `pack.json`

```json
{
  "id": "agent2api-collector-mytool",
  "name": "MyTool",
  "description": "Collect local model calls and token usage from MyTool logs (offline, read-only).",
  "version": "0.1.0",
  "protocol": 1,
  "category": "local_collector",
  "license": "AGPL-3.0-only",
  "entry": {
    "wasm32-unknown-unknown": "mytool.wasm"
  },
  "icons": "assets",
  "homepage": "https://github.com/ProvidersPlugin/Agent2LocalCollectors"
}
```

### `wasm.json`

```json
{
  "abi": 1,
  "verified": false,
  "requires": [
    "collector.fs.v1",
    "clock.v1",
    "runtime.platform.v1"
  ],
  "allowed_roots": [
    {
      "base": "env_or_home",
      "env": "MYTOOL_CONFIG_DIR",
      "fallbackRel": ".mytool",
      "kind": "dir",
      "label": "MyTool default data directory",
      "wsl": true
    }
  ],
  "memory_mib": 128,
  "concurrency": 2
}
```

Supported `base` values: `home`, `app_config`, `app_data`, `local_app_data`, and `env_or_home` (with `env` + `fallbackRel`). Optional flags include `rel`, `kind` (`dir` | `file`), `label`, `wsl: true`, and `auxiliary: true`.

---

## 3. SDK Contract

Depend on `agent2api-collector-sdk` (`path = "../../sdk"` inside this repo, or via Git in a standalone repo) and register your handler with `export_collector!(handle)`:

- **`collector.info`** (required): Return collector ID, display name, `supportsPreview`, and `supportsBackfillReasoning`.
- **`collector.scan`** (required): Receive `ScanInput` (`roots`, `auxiliaryRoots`, `fileStates`, `forceRescan`, `nowMs`) and return `ScanOutput` (`items: Vec<ScanRecord>`, `fileUpdates: Vec<FileUpdate>`, `hasMore`).
- **`collector.preview`** (optional): Receive `PreviewInput` and return `PreviewOutput` for on-demand conversation transcript preview.
- **`collector.backfill_reasoning`** (optional): Receive `BackfillInput` and return `BackfillOutput` to backfill reasoning fields.

Host helpers exposed by the SDK:
- `sdk::fs::{stat, list_dir, read_text, read_text_range}`
- `sdk::sqlite::query(path, sql, params)` (requires `collector.sqlite.v1`)

---

## 4. Build & Local Verification

Requires Rust 1.88+ (`rustup target add wasm32-unknown-unknown`) and Node.js 20+:

```bash
node scripts/build.mjs --check-only    # Validate manifests and icons
node scripts/build.mjs <slug>          # Build dist/{id}-{version}-wasm32-unknown-unknown.zip
```

Install the generated `.zip` locally via Agent2API → **Plugins → More actions → Install from file** to review the declared `allowed_roots` permission summary and verify incremental scans.

---

## 5. Protocol Changelog

### 2026-11: Optional `ScanRecord.protocol` Field

- **What changed**: Added optional `protocol` string field to `ScanRecord` (e.g. `gemini`, `anthropic`, `responses`, `chat_completions`, `proprietary`) so Agent2API Request Logs display the client's native protocol directly.
- **Effective from**: First Agent2API release after `3.6.1` and updated `agent2api-collector-sdk`.
- **Compatibility & migration**: Fully backward-compatible (`protocol: 1` and `abi: 1` unchanged). Existing plugins omitting `protocol` keep working unchanged (Antigravity / Claude Code / Codex fall back automatically on the host); new plugins should populate `protocol` with the client's native protocol.
