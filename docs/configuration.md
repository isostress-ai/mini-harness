# 配置与环境

本文覆盖环境变量、密钥与模型解析、`config.json`，以及插件的发现与加载。安装与快速上手见 [README.md](../README.md)，插件协议见 [PLUGINS.md](../PLUGINS.md)。

## 环境变量

| 变量 | 作用 |
|---|---|
| `MINI_MODEL` | 未指定 `--model` 且会话没有模型时的模型名 |
| `MINI_API_KEY` | 通用 API key（优先于 provider 默认变量） |
| `OPENAI_API_KEY` / `ANTHROPIC_API_KEY` / `DEEPSEEK_API_KEY` | 对应 provider 的默认 API key |
| `MINI_HARNESS_PLUGIN_DIR` | 未指定 `--plugin-dir` 时的插件目录（默认值 `<可执行文件目录>/plugins` 仍会生效，若该目录存在） |

## 密钥与模型解析顺序

API key（取第一个可用项）：

1. `--key-file <PATH>`；
2. `MINI_API_KEY`；
3. `--api-key-env <NAME>` 指定的环境变量（若显式指定但为空，直接报错，不回退）；
4. provider 默认环境变量（`OPENAI_API_KEY` / `ANTHROPIC_API_KEY` / `DEEPSEEK_API_KEY`）。

若仍没有 key：当 base URL 的 host 精确为 `localhost`、`127.0.0.1`、`0.0.0.0` 或 `[::1]`（忽略大小写与端口）时允许空 key；路径或查询串中出现 localhost 不算。否则启动报错 `no API key found: ...`。

- provider：`--provider` > 恢复会话的 provider > `openai`。
- model：`--model` > 恢复会话的 model > `MINI_MODEL`；交互/单轮模式缺失时报错 `no model: pass --model or set MINI_MODEL`；`--command` 模式回退为 `none`。
- 恢复会话时，会话文件里的 `provider` / `model` 会更新为当前解析结果。

## 配置 `config.json`

位于 `<data-dir>/config.json`，首次运行（`--version`/`--help` 除外，包括 `--list-sessions`）时自动创建，初始内容为默认值：

```json
{
  "contextWindow": 128000,
  "plugins": {
    "enable": [],
    "disable": [],
    "settings": {}
  }
}
```

- `contextWindow`：上下文窗口；`--context-window` 覆盖它。
- `plugins.enable` / `plugins.disable`：按 id 启用/禁用。
- `plugins.settings.<id>`：传给插件的 `settings` 对象，与 manifest 的 `settings` **浅合并**（同名键以配置为准）。未配置的键使用插件内置默认值；需要覆盖时手动加入，例如：

```json
{
  "plugins": {
    "settings": {
      "ctx-truncate": { "maxChars": 30000 },
      "ctx-summary": { "thresholdPercent": 80, "keepRecentMessages": 6, "summaryMaxTokens": 1024 },
      "retry": { "maxAttempts": 5, "baseDelayMs": 1000, "maxDelayMs": 30000 },
      "permission": { "ask": ["bash", "write", "edit"], "allow": [] }
    }
  }
}
```

- 顶层字段未知时忽略；JSON 非法时启动报错。

## 插件发现与加载

- 先加载 `--plugin <PATH>` 显式指定的插件（`plugin.json` 文件或包含它的目录），再扫描插件目录。
- 插件目录来源：`--plugin-dir <DIR>` > `MINI_HARNESS_PLUGIN_DIR` > `<可执行文件目录>/plugins`（仅当该目录存在时）；目录布局为 `<plugin-dir>/<任意子目录>/plugin.json`（每个子目录一个插件）。
- 显式插件按命令行顺序排在最前，扫描到的目录插件按 `(order, 目录名)` 排序后接在后面（两者不合并排序）；插件 id 重复时保留先发现者并告警；manifest 无效或目录缺少 `plugin.json` 时跳过并告警，不中断启动。
- 所有启用的插件按加载顺序依次启动，`initialize` 与 `session_start` 各自超时 10 秒；某个插件初始化失败会标记为 `failed`（记录 `error:` 与审计 `plugin_error`），其余插件继续运行。
- 退出时先向所有运行中的插件发送 `session_shutdown` 事件（超时 5 秒），再 `shutdown` 请求（超时 2 秒）、`exit` 通知并关闭 stdin；等待 1 秒后仍未退出的进程会被杀掉。

## 插件命令与钩子

- 插件的命令（如 `compact`、`usage`）以 `/compact`、`/usage` 出现在 REPL/帮助中，也可作为 `--command compact` 使用；输出通过 `ui.notify` 打印。
- 插件命令名与内置命令或其他插件命令冲突时，该命令被忽略并在 stderr 告警（`command \`<name>\` conflicts and is ignored`）；内置命令包括 `help`、`status`、`sessions`、`tools`、`plugins`、`new`、`resume`、`context`、`export`、`compress`、`quit`。
- 插件的钩子事件按启用顺序执行：`tool_call` 返回 `block: true` 可阻止执行（结果作为工具错误返回，其余情况放行）；`tool_result` 与 `message_end` 可返回 RFC 7386 JSON Merge Patch 修改结果或消息；`context` / `provider_error` 等可返回 `result` 供内核读取。详见 [PLUGINS.md](../PLUGINS.md)。

## 相关文档

[README.md](../README.md)（安装、快速开始、CLI、工具、安全、开发与测试） · [上下文、重试与权限](context-and-retry.md) · [审计与会话](audit-and-sessions.md) · [已知限制](known-limits.md) · [PLUGINS.md](../PLUGINS.md)（插件协议与开发）
