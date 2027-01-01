# 开发用量采集插件（本地只读 WASM）

[English](./writing-collector-plugin.en.md) · **简体中文**

本指南介绍如何为 **Agent2API「本机直连采集」** 开发跨平台、离线、严格只读的 WebAssembly（`wasm32-unknown-unknown`）用量采集插件。

完整的数据结构说明与审核要求，请参阅主仓库文档：[Agent2API 用量采集插件开发指南](https://github.com/aimod-cc/Agent2API/blob/main/docs/collector-plugins.md)。

---

## 1. 安全模型与硬性约束

用量采集插件需要读取本机 AI 客户端的会话与日志目录，因此执行最严格的沙箱隔离：

- **彻底断网**：宿主强制拒绝任何网络能力（`http.*`、`websocket.*` 等），确保用户的本地对话和用量记录绝不离开本机。
- **严格只读**：只允许调用只读文件接口和只读 SQLite 快照查询，不能创建、修改或删除任何文件。
- **仅允许 4 项宿主能力**：`wasm.json` 的 `requires` 只能从以下 4 项中按需选择，声明其他能力会被宿主拒绝加载：
  1. `collector.fs.v1` — 白名单目录内的只读文件与目录遍历
  2. `collector.sqlite.v1` — 白名单内的 SQLite 只读快照查询
  3. `clock.v1` — 获取当前时间戳
  4. `runtime.platform.v1` — 获取操作系统与路径信息
- **目录白名单强制校验**：`wasm.json` 必须声明至少 1 条 `allowed_roots`，运行时只能访问声明的目录以及用户在界面中手动添加的自定义目录。
- **体积与内存限制**：ZIP 包 ≤ **16 MiB**，压缩包内文件条目 ≤ **128**，`memory_mib` 范围为 **8–256**（默认 `128`）。

---

## 2. 环境准备与目录结构

需要 Rust 1.88+（安装 `rustup target add wasm32-unknown-unknown`）与 Node.js 20+。

在本仓库中，每个采集插件位于 `collectors/<slug>/` 下，并将成员加入根 `Cargo.toml`：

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

可直接参考内置实现：[`collectors/claude-code`](../collectors/claude-code)、[`collectors/codex`](../collectors/codex)、[`collectors/antigravity`](../collectors/antigravity)。

---

## 3. 清单文件

### `pack.json`

```json
{
  "id": "agent2api-collector-mytool",
  "name": "MyTool",
  "description": "采集 MyTool 本地会话日志中的模型调用与 Token 用量（离线只读）。",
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

- `category` 必须为 `"local_collector"`，`protocol` 固定为 `1`。
- 可选 `min_app_version` / `minAppVersion`（合法 semver 字符串）用于声明最低主程序版本；**严禁在 `wasm.json` 中新增未支持的顶层字段**（否则旧主程序会因严格校验报「Wasm 权限清单格式无效」）。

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
      "label": "MyTool 默认数据目录",
      "wsl": true
    },
    {
      "base": "app_config",
      "rel": "mytool",
      "kind": "dir",
      "label": "MyTool 配置目录",
      "auxiliary": true
    }
  ],
  "memory_mib": 128,
  "concurrency": 2
}
```

#### `allowed_roots` 支持的 `base` 基准路径

| `base` | 含义 |
| --- | --- |
| `home` | 用户主目录（`~`） |
| `app_config` | 系统应用配置目录（Windows `%APPDATA%` / macOS `~/Library/Application Support` / Linux `~/.config`） |
| `app_data` | 系统应用数据目录 |
| `local_app_data` | 本机应用数据目录（Windows `%LOCALAPPDATA%` 等） |
| `env_or_home` | 优先取 `env` 指定的环境变量路径，未设置时回退到 `home + fallbackRel` |

常用可选字段：`rel`（相对子路径）、`kind`（`dir` / `file`）、`label`（展示给用户的权限说明）、`wsl: true`（在 Windows 上同步扫描 WSL 发行版内同路径）、`auxiliary: true`（辅助配置目录，不作为主数据存在性判断依据）。

---

## 4. SDK 最小实现

### `Cargo.toml`

在本仓库中路径引用 `sdk`：

```toml
[package]
name = "agent2api-collector-mytool"
version = "0.1.0"
edition = "2021"

[lib]
crate-type = ["cdylib"]

[dependencies]
agent2api-collector-sdk = { path = "../../sdk" }
serde = { version = "1", features = ["derive"] }
serde_json = "1"
```

在第三方独立仓库中可通过 Git 引用 `agent2api-collector-sdk`。

### `src/lib.rs`

使用 `export_collector!` 宏导出处理入口，实现核心方法：

- **`collector.info`**（必需）：返回采集器标识、展示名，以及是否支持按需原文预览（`supportsPreview`）与历史推理字段回填（`supportsBackfillReasoning`）。
- **`collector.scan`**（必需）：接收 `ScanInput`（包含探测到的 `roots`、`auxiliaryRoots`、上次文件状态 `fileStates`、`forceRescan` 与 `nowMs`），返回 `ScanOutput`（新增/更新的 `items` 用量记录、推进后的 `fileUpdates` 与 `hasMore`）。
- **`collector.preview`**（可选）：根据 `PreviewInput` 按需只读单条会话原文并返回 `PreviewOutput`（不持久落盘对话正文）。
- **`collector.backfill_reasoning`**（可选）：根据 `BackfillInput` 补齐历史记录的推理档位字段。

```rust
use agent2api_collector_sdk::{
    export_collector, fs, json,
    types::{FileUpdate, ScanInput, ScanOutput, ScanRecord},
    Error, Result, Value,
};

fn handle(method: &str, params: Value) -> Result<Value> {
    match method {
        "collector.info" => Ok(json!({
            "id": "mytool",
            "name": "MyTool",
            "supportsPreview": false,
            "supportsBackfillReasoning": false
        })),
        "collector.scan" => {
            let input: ScanInput = serde_json::from_value(params)
                .map_err(|e| Error::new(format!("扫描参数无效：{e}")))?;
            let out = scan(input);
            serde_json::to_value(out).map_err(|e| Error::new(format!("编码扫描结果失败：{e}")))
        }
        _ => Err(Error::unsupported()),
    }
}

fn scan(input: ScanInput) -> ScanOutput {
    let mut out = ScanOutput::default();
    for root in &input.roots {
        if !root.exists {
            continue;
        }
        let Ok(entries) = fs::list_dir(&root.path, true, Some("jsonl")) else {
            continue;
        };
        for entry in entries {
            if !entry.is_file {
                continue;
            }
            if !input.force_rescan {
                if let Some(prev) = input.file_states.get(&entry.path) {
                    if prev.mtime_ms == entry.mtime_ms && prev.size_bytes == entry.size_bytes {
                        continue;
                    }
                }
            }
            let Ok(text) = fs::read_text(&entry.path, 8 * 1024 * 1024) else {
                continue;
            };
            // 解析 text 中的每条记录并构造 ScanRecord 推入 out.items ...
            let _ = (text, std::any::type_name::<ScanRecord>());
            out.file_updates.push(FileUpdate {
                file_path: entry.path,
                mtime_ms: entry.mtime_ms,
                size_bytes: entry.size_bytes,
                last_step_idx: 0,
            });
        }
    }
    out
}

export_collector!(handle);
```

> 常用只读宿主接口：`fs::stat`、`fs::list_dir`、`fs::read_text`、`fs::read_text_range`；若目标客户端使用 SQLite 存储记录，声明 `collector.sqlite.v1` 后可通过 `sqlite::query(path, sql, params)` 执行只读查询。

---

## 5. 编译、打包与本地测试

```bash
# 仅校验清单与图标
node scripts/build.mjs --check-only

# 构建单个采集插件并输出到 dist/{id}-{version}-wasm32-unknown-unknown.zip
node scripts/build.mjs mytool

# 构建全部采集插件
node scripts/build.mjs
```

### 在 Agent2API 中测试

打开 Agent2API → **插件 → 更多操作 → 从文件安装**（或在 **本机直连采集** 页面导入），选择打包好的 `.zip`。安装确认弹窗会明确列出 `allowed_roots` 与「零网络 / 只读」权限摘要，确认安装后即可在采集页面触发扫描验证结果。

### 第三方独立发布与社区收录

1. **GitHub Topic 自动收录（推荐）**：将 `pack.json`（含 `"category": "local_collector"`、`protocol: 1` 及必填 `"collector": { "id", "name" }`）与 `wasm.json`（`abi: 1`、不含网络能力、`allowed_roots` 非空）放在公开仓库根目录，发布正式 GitHub Release 并上传 `*-wasm32-unknown-unknown.zip`（≤ 16 MiB、≤ 128 个文件），再添加 GitHub Topic **`agent2api-plugin`**。
2. **GitHub 仓库直装**：用户可在安装窗口直接填写 `owner/repo` 或仓库地址，查看预设读取目录和离线只读能力后确认安装。
3. **自建自定义插件源（`schemaVersion: 2`）**：可在公网 HTTPS JSON 清单中发布 `"category": "local_collector"` 条目，格式见[主仓库插件开发总览](https://github.com/aimod-cc/Agent2API/blob/main/docs/plugin-development.md)。

---

## 6. 协议变更记录

### 2027-01（3.8.0）：支持可选白名单创作者赞助入口（`funding`）

- **变更内容**：`pack.json` 新增可选 `funding` 字段（支持单个 URL、`{ "url", "label"? }` 或最多 3 条数组，仅放行 GitHub Sponsors、爱发电、Ko-fi、Buy Me a Coffee、Open Collective、Patreon、Liberapay、Polar 白名单；社区巡检未声明时自动读取 `.github/FUNDING.yml`）。客户端仅在采集插件详情页底部展示「支持作者」入口，管理后台可随时按插件或仓库隐藏。
- **生效版本**：主程序 `3.8.0` 及内置「Agent2API 插件制作」Skill（`1.0.18`）。
- **兼容性与迁移**：**100% 向后兼容旧插件**，旧主程序自动忽略 `funding`。

### 2026-12（3.7.7 / 后续版本）：`pack.json` 支持可选 `min_app_version` / `minAppVersion` 与分发目录版本级兼容元数据

- **变更内容**：`pack.json` 新增可选字段 `min_app_version` / `minAppVersion`（合法 semver 字符串），管理后台、官网 `/api/plugins/catalog` 及社区目录（`community-plugins.json`）同步在版本级输出 `abi`、`requires`、`minAppVersion`（与特征推导值取 semver 最大值），供客户端在下载前做兼容预检拦截与跳过自动更新。**严禁在 `wasm.json` 中新增未支持的顶层字段**（否则旧主程序会因严格校验报「Wasm 权限清单格式无效」）。
- **生效版本**：主程序 `3.7.7` 及后续版本生效客户端预检拦截与跳过自动更新（管理后台目录即刻兼容）。
- **兼容性与迁移**：对既有用量采集插件 **100% 向后兼容**（所有新增字段均为可选，旧插件无需修改，旧客户端忽略目录新字段）。

### 2026-12（3.6.2-beta.2 之后）：开放本机采集插件三方收录与自定义源

- **变更内容**：`#agent2api-plugin` 社区自动收录、GitHub 仓库直装与 `schemaVersion: 2` 自定义插件源全面开放 `local_collector` 插件；巡检器与客户端严格校验零 `origins`、仅允许 4 项离线只读能力以及非空 `allowed_roots`，并在安装/权限扩权前弹出确认预览。
- **生效版本**：主程序 `3.6.2-beta.2` 之后的发布版本及同步更新后的社区巡检服务。
- **兼容性与迁移**：完全向后兼容（`protocol: 1`、`abi: 1` 均不变），已有插件无需修改代码；若需开启第三方分发，保证根目录 `pack.json` / `wasm.json` 规范完整并发布 `*-wasm32-unknown-unknown.zip` 正式 Release、添加 `agent2api-plugin` Topic 即可。

### 2026-11：`ScanRecord` 新增可选 `protocol` 字段

- **变更内容**：`ScanRecord` 新增可选字段 `protocol`（如 `gemini`、`anthropic`、`responses`、`chat_completions`、`proprietary`），用于在 Agent2API 请求日志中直接展示本机直连客户端的原生协议。
- **生效版本**：主程序 `3.6.1` 之后的第一个发布版本与新版 `agent2api-collector-sdk`。
- **兼容性与迁移**：完全向后兼容（`protocol: 1`、`abi: 1` 均不变）。旧插件不传该字段仍可正常运行（Antigravity / Claude Code / Codex 由主程序自动兜底）；新插件按目标客户端原生协议填写 `protocol` 即可。
