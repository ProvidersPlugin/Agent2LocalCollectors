# Agent2LocalCollectors

[English](./README.md) · **简体中文** · [开发用量采集插件](./docs/writing-collector-plugin.md)

> [!NOTE]
> 本仓库已关闭 Issues，所有 Bug 反馈、插件异常与方案讨论请统一前往主程序仓库提交：[aimod-cc/Agent2API Issues](https://github.com/aimod-cc/Agent2API/issues)。欢迎按规范提交 PR，动手前请先阅读 [提 PR 指南](./.agents/skills/pr-guide/SKILL.md)（目标分支选 `beta`）。

面向 **Agent2API**「本机直连采集」的跨平台离线只读 WebAssembly 采集插件仓库。

## 内置采集插件

| 客户端 | 插件包 ID | 覆盖范围 | 按需预览对话原文 |
|---|---|---|---|
| **Antigravity** | `agent2api-collector-antigravity` | 桌面版、多开窗口、Insiders、`agy` CLI、T3 Code ACP、Orca (`agy-sessions`)、WSL | 支持 |
| **Claude Code** | `agent2api-collector-claude-code` | `~/.claude`、`$CLAUDE_CONFIG_DIR`、`~/.config/claude`、WSL | 支持 |
| **Codex** | `agent2api-collector-codex` | `~/.codex`、`$CODEX_HOME`（CLI、插件与桌面版）、WSL | 支持 |
| **Cline** | `agent2api-collector-cline` | VS Code / Cursor / Windsurf / VSCodium / Trae / Antigravity / Kiro（`saoudrizwan.claude-dev`）、`~/.cline` CLI、Remote / WSL | 支持 |
| **Gemini CLI** | `agent2api-collector-gemini-cli` | `~/.gemini`、`$GEMINI_CLI_HOME`、`$GEMINI_CONFIG_DIR`、`$GEMINI_DATA_DIR`（JSON 与 JSONL）、WSL | 支持 |
| **Kimi CLI** | `agent2api-collector-kimi-cli` | `~/.kimi-code`、`~/.kimi`、`$KIMI_CODE_HOME`、`$KIMI_SHARE_DIR`、`$KIMI_HOME`、`$KIMI_DATA_DIR`、WSL | 支持 |
| **OpenCode** | `agent2api-collector-opencode` | `$XDG_DATA_HOME/opencode`、`~/.local/share/opencode`、AppData（SQLite 与旧版 JSON）、WSL | 支持 |
| **Roo Code** | `agent2api-collector-roo-code` | VS Code / Cursor / Windsurf / VSCodium / Trae / Antigravity / Kiro（`rooveterinaryinc.roo-cline`）、`~/.roo`、Remote / WSL | 支持 |

## 安全边界

- **彻底断网**：沙箱禁止申请任何联网权限，对话原文不会离开本机。
- **严格只读**：只开放受限只读文件接口与 SQLite 只读快照查询，无法修改或删除任何本地文件。
- **目录白名单**：只能访问 `wasm.json` 中声明的目录与用户手动添加的自定义目录。

## 本地构建

```bash
node scripts/build.mjs                 # 构建全部采集插件并输出到 dist/
node scripts/build.mjs claude-code     # 仅构建单个插件
node scripts/build.mjs --check-only    # 仅校验清单与图标
```
