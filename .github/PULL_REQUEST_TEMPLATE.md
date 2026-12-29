<!--
提交前请先阅读仓库内的提 PR 指南：.agents/skills/pr-guide/SKILL.md
Before opening a PR, please read .agents/skills/pr-guide/SKILL.md.
注意：本仓库已关闭 Issues，问题讨论请前往 aimod-cc/Agent2API Issues；PR 目标分支必须选 beta。
-->

## 改动说明 / Summary

<!-- 说明涉及哪个本机采集插件（collectors/<id>）、解决了什么问题及核心实现 -->
- 目标插件 / Target collector:

## 关联主程序 Issue / Related Main Repo Issue

- Related:

## 验证情况 / Verification

- [ ] 已通过清单与资源校验（`node scripts/build.mjs --check-only`）
- [ ] 已通过目标采集器 WASM 构建（`node scripts/build.mjs <collector-id>`，且未提交 `dist/`）
- [ ] 已运行并补充相关单元测试（测试样本均为脱敏模拟数据）

验证说明：

## 提交前自查 / Pre-Submission Checklist

- [ ] 本 PR 目标分支（base）为 **`beta`**（非 `main`）
- [ ] 只聚焦单一目标采集插件/问题，未顺手改动无关插件，未提交 `dist/` 产物，且**未擅自修改版本号**
- [ ] 严格遵守「彻底断网、严格只读、最小目录白名单」安全边界，未提交个人真实日志
- [ ] Commit 记录中不包含 AI 的 `Co-Authored-By` trailer
- [ ] 我已亲自审阅全部 diff 并对本次提交负责（如正文由 AI 生成或代笔，已在末尾单独一行附注固定落款）
