# 审计与会话

本文覆盖审计日志、`/context`、`/export` 上下文报告、会话格式与数据目录布局。日常用法见 [README.md](../README.md)，配置见 [配置与环境](configuration.md)。

## 审计日志

位置：`<data-dir>/audit/<sessionId>.jsonl`，一行一个 JSON。只有打开会话的模式（REPL、单轮、`--resume` 的命令）会写；`--command` 且没有会话时不写审计。

三类行：

| `type` | 字段 | 说明 |
|---|---|---|
| `request` | `ts`, `seq`, `purpose`, `provider`, `model`, `endpoint`, `params`（`maxTokens`, `stream`）, `tools`（完整工具定义数组）, `messages`（发往模型的完整消息，含 `tool_calls` 与工具结果）, `messageSeqs`（每条消息对应的会话 seq，合成摘要消息为 `null`）, `sessionId` | 每次模型请求 |
| `response` | `ts`, `requestSeq`, `stopReason`, `error`（`null` 或 `{kind, message, status?}`）, `usage`（`inputTokens`, `outputTokens`；失败时为 `null`）, `durationMs` | 每次模型响应（含失败响应） |
| `event` | `ts`, `kind`, `detail` | 钩子/内核事件 |

`event.kind` 常见值：

| `kind` | `detail` | 来源 |
|---|---|---|
| `retry` | `{attempt, kind, status?, delayMs}` | 内核（重试前） |
| `truncation` | `{originalChars, shownChars, toolCallId, toolName}` | `ctx-truncate` |
| `compaction` | `{keptFromSeq, removedMessages, seq, summaryChars}` | 内核（`session.compact`） |
| `message_end` | `{original, final}` | 内核（`message_end` 钩子修改了助手消息时） |
| `plugin_error` | `{plugin, phase, message}` | 内核（插件启动/会话开始失败） |
| `hook_error` | `{event, plugin, error}` | 内核（事件钩子调用失败，不中断回合） |
| 自定义 | 任意 JSON | 插件调用 `audit.logEvent` |

说明：`request.tools` 是完整的 OpenAI 风格 function 定义；`messages` 中的 `tool` 消息含 `tool_call_id`；`seq` 是审计内的请求序号，`messageSeqs` 是会话消息的 `seq`（`null` 表示由 compaction 生成的摘要消息）。失败的请求 `usage` 为 `null`；重试的 `retry` 事件由内核在决定重试后写入。

## `/context`

`/context` 文本由内核直接生成，不调用模型、不修改会话：读取当前会话的 entries 与审计事件，输出窗口占比、消息统计（user/assistant/tool 条数与字符数）、工具定义数量、最近一次请求序号与时间、最近事件以及默认导出路径。最近事件仅展示最近 10 条 `compaction`、`truncation`、`retry`、`message_end` 审计事件，格式为 `HH:MM:SS <kind> <简要说明>`，没有时显示 `事件：无`。命令模式下需要会话：`mini-harness --resume <id> --command context`；无会话时报错 `context 需要会话：请用 --resume <id>（或先 /new）`。

## `/export` 与上下文报告

`/export [json] [path|-]` 生成报告；只支持 JSON 格式。首词为 `json` 时，下一词起（直到行尾）是路径；首词是已知格式词（`md`、`markdown`、`html`、`txt`、`yaml`、`yml`、`csv`、`xml`）时报 `unsupported export format \`<fmt>\`: only \`json\` is supported`；其他首词视为路径。默认写到 `<data-dir>/audit/<sessionId>.report.json`；`-` 打印到 stdout。命令模式下需带会话，例如 `mini-harness --resume <session-id> --command "export json -" | jq .stats`。

报告是“会话 + 审计”的合并视图，顶层字段：

| 字段 | 说明 |
|---|---|
| `schema` | 固定 `"mini-harness.context-report.v1"` |
| `generatedAt` | 生成时间（ISO 8601 UTC） |
| `session` | `{id, provider, model, contextWindow, createdAt, updatedAt}`；`createdAt` / `updatedAt` 为 Unix 秒 |
| `requests` | 请求数组，每项为审计 `request` 行并合并对应 `response`：`{seq, ts, purpose, provider, model, endpoint, params, tools, messages, messageSeqs, response}`；没有响应时 `response` 为 `null` |
| `entries` | 会话 `entries` 原样（消息条目与 compaction 条目） |
| `events` | 审计 `event` 行原样（按时间顺序） |
| `stats` | `{inputTokens, outputTokens, requests, toolCalls}`；`requests` 为请求数，`toolCalls` 为按工具名计数的对象 |

`response` 字段：`{type: "response", requestSeq, ts, stopReason, error, usage: {inputTokens, outputTokens}, durationMs}`。`error` 为 `null` 或 `{kind, message, status?}`。`/export` 会覆盖目标路径；报告包含完整对话与工具输出，注意存放位置权限。

## 会话 v2 与 v1 迁移

会话文件：`<data-dir>/sessions/<sessionId>.json`（会话 id 为时间有序的十六进制字符串，形如 `6b2d6fe3-92f966d5`，由 Unix 秒与微秒/进程号混合生成；文件权限 `0600`，临时文件 + 原子重命名写入）。每次用户提交、工具结果落地、压缩后都会保存。

v2 格式（`schema: 2`）：

```json
{
  "schema": 2,
  "id": "6b2d6fe3-92f966d5",
  "provider": "openai",
  "model": "mock",
  "created_at": 1798139875,
  "updated_at": 1798139875,
  "entries": [
    { "type": "message", "seq": 1, "message": { "role": "user", "content": "m1" } },
    { "type": "message", "seq": 2, "message": { "role": "assistant", "content": "retried ok" } },
    { "type": "compaction", "seq": 3, "summary": "...", "keptFromSeq": 2 }
  ]
}
```

- `entries` 按 `seq` 递增；`message` 条目保存完整内部消息（`role`、`content`，以及按需的 `tool_calls` / `tool_call_id`）。
- 渲染历史时，以**最后一个** compaction 条目为准：一条合成 user 消息 `[Earlier conversation summary]\n<summary>`，加上所有 `seq >= keptFromSeq` 的 message 条目；位于 compaction 之前的原始消息仍保留在文件里（供 `/context`、`/export` 与审计查看），但不再发给模型。
- 会话文件中的 `created_at` / `updated_at` 为 Unix 秒；`provider` / `model` 在恢复时更新为当前选择。

v1 → v2 迁移：

- 读取 `schema` 缺失或为 `1` 的旧会话时，取 `context.originals` 中的消息，按 `seq` 升序转为 message 条目并重新从 1 编号；旧的压缩块/吸收记录（`blocks`、`absorbed`）不迁移（只保留原始消息）；随后以 v2 格式写回。之后再次加载就是普通 v2 会话。
- v1 会话可直接 `--resume <id>` 或 `/resume <id>` 继续；首次恢复时会完成迁移并写回。
- `schema` 大于 2 的会话会报错 `session <id> uses schema <n> but this build understands up to 2`，不会静默丢数据。

`--list-sessions` 按更新时间倒序列出会话，格式与 `/sessions` 相同。

## 数据目录布局

默认数据目录是**可执行文件所在目录**下的 `data/`；`--data-dir <DIR>` 可指定任意目录。首次运行（`--version`/`--help` 除外，包括 `--list-sessions`）时自动创建目录与 `config.json`。

```text
<data-dir>/
├── config.json                        # 配置：contextWindow + 插件开关/设置
├── sessions/
│   └── <sessionId>.json               # 会话 v2（0600）
├── audit/
│   ├── <sessionId>.jsonl              # 逐行审计：request / response / event
│   └── <sessionId>.report.json        # /export 默认输出（按需生成）
└── plugins/
    ├── usage/<sessionId>.json         # usage 插件按会话累计用量（启用 usage 时）
    └── ctx-compress/<sessionId>.json  # ctx-compress 压缩状态（启用 ctx-compress 时）
```

- 目录不存在时自动创建；`--version` 与 `--help` 不创建任何文件。会话、审计与插件状态都在 `<data-dir>` 内；迁移时复制整个目录即可。
- 不建议把数据目录放在多用户可写的位置：审计与报告包含完整对话，会话文件虽为 `0600`，`config.json` 与审计文件沿用系统 umask（通常 `0644`）。

## 相关文档

[README.md](../README.md)（安装、CLI、工具、安全、开发与测试） · [配置与环境](configuration.md) · [上下文、重试与权限](context-and-retry.md) · [已知限制](known-limits.md)
