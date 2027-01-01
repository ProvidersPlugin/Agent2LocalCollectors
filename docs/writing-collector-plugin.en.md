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
  "id": "mytool-collector",
  "name": "MyTool",
  "description": "Collect local model calls and token usage from MyTool logs (offline, read-only).",
  "version": "0.1.0",
  "protocol": 1,
  "category": "local_collector",
  "collector": {
    "id": "mytool",
    "name": "MyTool",
    "defaultEnabled": true,
    "pathHint": "e.g. ~/.mytool",
    "pathNote": "Supports MyTool root directory or sessions subdirectory"
  },
  "entry": {
    "wasm32-unknown-unknown": "mytool.wasm"
  },
  "icons": "assets",
  "homepage": "https://github.com/owner/mytool-collector"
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

### Third-Party Distribution

- **GitHub Topic Auto-Discovery**: Keep `pack.json` (`"category": "local_collector"`, `protocol: 1`, required `collector: { id, name }`) and `wasm.json` (`abi: 1`, zero `origins`, only read-only caps, non-empty `allowed_roots`) at the repo root, publish a formal GitHub Release attaching `*-wasm32-unknown-unknown.zip` (≤ 16 MiB, ≤ 128 entries), and add topic **`agent2api-plugin`**.
- **Direct GitHub Install & Custom Plugin Source**: Users can install from `owner/repo` directly or subscribe via a `schemaVersion: 2` HTTPS catalog JSON (see [Plugin Development Overview](https://github.com/aimod-cc/Agent2API/blob/main/docs/plugin-development.md)).

---

## 5. Protocol Changelog

### `3.8.0` — Optional Allowlisted Creator `funding` Links

- **What changed**: `pack.json` accepts optional `funding` links (string, `{ "url", "label"? }`, or up to 3 allowlisted sponsorship URLs across GitHub Sponsors, Afdian, Ko-fi, Buy Me a Coffee, Open Collective, Patreon, Liberapay, Polar; with `.github/FUNDING.yml` fallback during community discovery). Rendered inside the collector details dialog only, respecting admin-side hide overrides.
- **Effective from**: Agent2API `3.8.0` (built-in Skill `1.0.18`).
- **Compatibility & migration**: **100% backward-compatible** with existing collector plugins; older hosts safely ignore `funding`.

### `3.7.7` / Later Releases — Optional `min_app_version` / `minAppVersion` in `pack.json` & Release-Level Compatibility Metadata

- **What changed**: Added optional `min_app_version` / `minAppVersion` (valid semver string) in `pack.json`, alongside release-level `abi`, `requires`, and `minAppVersion` in admin feeds, website `/api/plugins/catalog`, and `community-plugins.json` (taking the semver max of explicit and feature-derived minimums) so clients can gate incompatible downloads and skip auto-updates before fetching. **Never add unsupported top-level fields to `wasm.json`** (older hosts reject unknown top-level keys during strict manifest validation).
- **Effective from**: Client pre-download gating and auto-update skipping take effect in Agent2API `3.7.7` and later releases (admin catalog feeds support it immediately).
- **Compatibility & migration**: 100% backward-compatible with existing collector plugins (all new fields are optional; existing plugins need no changes and older clients ignore new catalog fields).

### After `3.6.2-beta.2`: Unified Third-Party Distribution Support

- **What changed**: Local usage collectors (`local_collector`) are now supported across `#agent2api-plugin` auto-discovery, direct GitHub installation, and `schemaVersion: 2` custom plugin sources, enforcing zero-network, read-only capability caps, `allowed_roots`, and two-step user confirmation.
- **Effective from**: First Agent2API release after `3.6.2-beta.2` and unified community catalog (`community-plugins.json`).
- **Compatibility & migration**: Fully backward-compatible (`protocol: 1`, `abi: 1` unchanged). Existing collector repos keeping `pack.json` and `wasm.json` at the repo root only need a formal ZIP Release and topic `agent2api-plugin` (or a `schemaVersion: 2` catalog entry).

### 2026-11: Optional `ScanRecord.protocol` Field

- **What changed**: Added optional `protocol` string field to `ScanRecord` (e.g. `gemini`, `anthropic`, `responses`, `chat_completions`, `proprietary`) so Agent2API Request Logs display the client's native protocol directly.
- **Effective from**: First Agent2API release after `3.6.1` and updated `agent2api-collector-sdk`.
- **Compatibility & migration**: Fully backward-compatible (`protocol: 1` and `abi: 1` unchanged). Existing plugins omitting `protocol` keep working unchanged (Antigravity / Claude Code / Codex fall back automatically on the host); new plugins should populate `protocol` with the client's native protocol.
