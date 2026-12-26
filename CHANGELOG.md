# 更新日志

本文件记录 mini-harness 所有值得注意的变更。

格式基于 [Keep a Changelog 1.1.0](https://keepachangelog.com/zh-CN/1.1.0/)，
版本号遵循 [语义化版本 2.0.0](https://semver.org/lang/zh-CN/)。

## [Unreleased]

### 新增

- 拆分出独立 crate `mini-harness-protocol`（协议常量与分派），`mini_harness::protocol` 路径保持兼容（#11）。

## [0.1.0-alpha.1] - 2026-12-26

首个 alpha 版本：内核 + 插件体系 + 会话 v2。

### 新增

- 插件体系：13 个官方插件（`tool-read`、`tool-write`、`tool-edit`、`tool-bash`、`tool-ls`、`tool-grep`、`tool-find`、`ctx-truncate`、`ctx-summary`、`ctx-compress`、`retry`、`usage`、`permission`），默认启用 7 个；插件协议为 JSON-RPC 2.0 over stdio（NDJSON），开发指南见 [PLUGINS.md](PLUGINS.md)。
- 会话 v2：会话文件改为按条目记录（`seq`）并支持压缩检查点；旧版（v1）会话在恢复时自动迁移；新增 `/context` 上下文报告与 `/export [json] [path]` 会话导出（会话与审计日志合并视图）。
- 库模式：可作为 Rust 库嵌入使用，说明见 [docs/library.md](docs/library.md)。
- CLI：`--provider openai | anthropic | deepseek`、`--base-url`、`--model`、`--plugin`、`--plugin-dir`、`--no-plugins`、`--enable`、`--disable`、`--command` 等选项。
- 官方插件提供自动摘要压缩、可逆压缩、API 重试、权限确认与用量统计。

### 变更

- 首次以 SemVer 预发布版本 `0.1.0-alpha.1` 发布。

[Unreleased]: https://github.com/isostress/mini-harness/compare/v0.1.0-alpha.1...HEAD
[0.1.0-alpha.1]: https://github.com/isostress/mini-harness/releases/tag/v0.1.0-alpha.1
