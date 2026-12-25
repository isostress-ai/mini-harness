# 上下文、重试与权限

本文覆盖上下文估算与压缩、重试策略与权限确认。工具列表见 [README.md](../README.md)，插件协议见 [PLUGINS.md](../PLUGINS.md)。

## 估算

每轮请求前估算可见上下文的 token 数：

```text
tokens = max( ceil( (len(JSON(可见消息)) + len(JSON(工具定义))) / 4 ), 最近一次响应上报的 input tokens )
```

字符数按紧凑 JSON 序列化计算（含引号、括号等开销）；空会话（消息与工具定义均为空数组）时结果为 1。`/context` 与 `ctx-summary` 使用该估算；`/status` 的 `context:` 行显示当前估算与窗口占比。

## 自动摘要（`ctx-summary`，默认开启）

- 触发：`context` 事件中，当前用量百分比 `percent >= thresholdPercent`（默认 `80`），且存在可安全切分的旧消息时，调用 `llm.complete`（`purpose: "compact"`）生成摘要。
- 切点：保留最近 `keepRecentMessages`（默认 `6`）条附近的消息；若消息数 `<= keepRecentMessages + 1` 则不切分；不会拆散 assistant 的 `tool_calls` 与其工具结果。
- 写入：向会话追加一条 compaction 条目 `{ "type": "compaction", "seq": <新 seq>, "summary": "...", "keptFromSeq": <保留起始 seq> }`，并记录审计事件 `compaction`（`{keptFromSeq, removedMessages, seq, summaryChars}`）。
- 渲染：模型看到的历史变为一条合成 user 消息 `[Earlier conversation summary]\n<summary>`，后接所有 `seq >= keptFromSeq` 的消息；`/context` 与 `/export` 中仍能看到完整原始 entries。
- 触发时终端提示：`上下文已压缩：N 条旧消息 → 摘要（保留最近 M 条）`。
- 设置：`plugins.settings.ctx-summary` 支持 `thresholdPercent`（默认 80）、`keepRecentMessages`（默认 6）、`summaryMaxTokens`（默认 1024）。
- 手动：`/compact [instructions]` 由同插件提供，忽略阈值立即压缩；`--command compact` 无需 `--resume`，无会话或没有可压缩消息时输出 `没有可压缩的对话` 并正常退出。未启用 `ctx-summary` 时 `/compact` 作为未知命令报错（`unknown command \`/compact\` (try /help)`，`--command` 退出码 2）。

## 可逆压缩（`ctx-compress`，默认关闭）

启用后提供 `context_status` / `compress` / `decompress` / `absorb` / `search_context` 五个工具；`/compress` 是内核内置命令：

- `/compress`（无参数）向模型注入固定指令，要求它调用 `compress` 压缩最早的可用区间；`/compress <range>` 指定区间（如 `m00010–m00030` 或 `b2`）。该命令只注入固定指令，压缩范围内容由模型填写；未启用 `ctx-compress` 时报错 `compress 工具不可用：ctx-compress 插件未启用`。
- 压缩后的区间折叠为摘要，原文仍保留在插件状态文件里，可通过 `decompress` 恢复，或 `search_context` 检索。
- 插件状态以原子写保存；损坏的状态文件会被改名为 `.corrupt` 后重新开始。
- 该插件与 `ctx-summary` 相互独立：前者是模型主动/命令触发的可逆压缩，后者是接近窗口上限时的自动摘要。

## 重试（`retry`，默认开启）

`retry` 插件监听 `provider_error` 事件，决定是否重试及等待时间：

| 错误类型 | 是否重试 | 等待 |
|---|---|---|
| HTTP `429` | 是 | 有 `Retry-After` 时按整数或小数秒解析并换算成毫秒（HTTP-date 形式忽略），否则指数退避 |
| HTTP `5xx` | 是 | 指数退避 |
| 其他 `4xx` | 否 | — |
| 网络错误 / 流中断（`network`、`stream`） | 是 | 指数退避 |
| 响应内容非法（`invalid`） | 否 | — |

指数退避：`min(baseDelayMs × 2^(attempt-1), maxDelayMs)`，默认 `baseDelayMs: 1000`、`maxDelayMs: 30000`、`maxAttempts: 5`；内核外层最多尝试 10 次（硬上限），`delayMs` 限制在 `0..=60000`，`Retry-After` 会被限制在 `0..=maxDelayMs`。每次重试由内核写入审计事件 `retry`（`{attempt, kind, status, delayMs}`）。

`--disable retry` 可关闭重试（此时可重试错误直接以失败结束回合）。

## 权限确认（`permission`，默认关闭）

启用后，在 `tool_call` 事件阶段检查工具名：

- `allow` 列表中的工具直接放行；
- `ask` 列表中的工具请求确认（默认 `["bash", "write", "edit"]`）；
- 其他工具放行。

交互行为：

- REPL：打印 `允许执行 <tool>？` 与参数 JSON 摘要（截断到 300 字符），读取一行输入；`y` / `yes` / `是` 允许，其他输入（含直接回车）拒绝。
- 单轮（`--print`）/ `--command` 模式：没有交互界面，`ui.confirm` 自动返回拒绝；工具结果为错误 `denied by permission plugin (user declined)`，模型会收到该结果并可继续。
- 拒绝时工具不执行，后续 `tool_call` 订阅者也不会收到该事件。

配置示例：

```json
{ "plugins": { "enable": ["permission"], "settings": { "permission": { "ask": ["bash", "write", "edit"], "allow": ["read"] } } } }
```

权限插件是防误操作的确认层，不是安全沙箱；启用 `bash` / `write` / `edit` 本身就意味着允许模型修改文件和执行命令。

## 相关文档

[README.md](../README.md)（工具与 CLI） · [配置与环境](configuration.md) · [审计与会话](audit-and-sessions.md) · [已知限制](known-limits.md)
