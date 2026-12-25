# 从旧版升级

本版本保持数据目录与 key/模型解析习惯不变，可以原地升级：

1. **会话**：旧版会话文件（schema 1）可直接 `--resume <id>` 或 `/resume <id>`；首次恢复时自动迁移为 v2 并写回。旧的压缩块不迁移，只保留原始消息；无需手动转换。
2. **数据目录**：继续使用原来的 `data/`（或 `--data-dir`）；首次运行会生成 `config.json`。`sessions/` 与 `audit/` 自动创建。
3. **工具默认集变化**：`read` / `write` / `edit` / `bash` 仍默认提供；`ls` / `grep` / `find` 改为默认关闭，需要时加 `--enable tool-ls`、`--enable tool-grep`、`--enable tool-find`；旧版的上下文压缩工具改为可选插件 `ctx-compress`（默认关闭），`/compress` 需要先 `--enable ctx-compress`；默认由 `ctx-summary` 在接近窗口上限时自动摘要，也可手动 `/compact`。
4. **命令行为**：`/compress` 改为“让模型调用 `ctx-compress` 工具压缩指定/最早区间”，不再是内核直接压缩；新增 `/plugins`、`/context`、`/export`、`/compact`、`/usage`（需启用 `usage`），`/quit` / `/exit` 保留；新增 `--command`（会话无关地执行命令后退出）与 `-p/--print`（单轮；无提示词时读 stdin；旧版直接传位置参数的单轮行为保留）；`--resume <id>` 保留，新增同义 `--session <id>`，`--list-sessions` 保留。
5. **新增内容**：插件体系（`--plugin`、`--plugin-dir`、`--no-plugins`、`--enable`、`--disable`）、`config.json`、审计日志 `data/audit/<id>.jsonl`、`/export` 上下文报告、会话 v2、`--max-steps`（默认 50）、`--timeout`（默认 180）。
6. **权限与重试**：默认不弹确认（`permission` 默认关闭）；重试默认开启（`retry`），429/5xx/网络/流错误会退避重试，可用 `--disable retry` 关闭。
7. **构建布局**：源码从仓库根迁入 `crates/*`（workspace）；产物路径仍为 `target/release/mini-harness`。从源码目录运行时插件需要 `--plugin-dir plugins`，发行包中二进制与 `plugins/` 同级，默认即可发现。
8. **不兼容变更**：会话文件写为 schema 2（旧版二进制无法读取新会话）；默认工具少了 `ls`/`grep`/`find` 与压缩工具。

## 相关文档

[README.md](../README.md) · [审计与会话](audit-and-sessions.md)（会话 v2 与 v1 迁移） · [配置与环境](configuration.md) · [已知限制](known-limits.md)
