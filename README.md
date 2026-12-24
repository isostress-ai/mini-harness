# mini-harness

> 一个二进制、你自己的模型、可移植的数据目录。

**mini-harness** 是一个极简的命令行编程 agent。它不注入 system prompt，不附带 skills，也不内置 MCP；内核只保留最小循环——把对话发给模型、执行模型请求的工具、把结果交还模型——其余能力（工具、上下文压缩、重试、权限、用量）全部由插件提供。模型可以是 OpenAI、Anthropic、DeepSeek，也可以是任何兼容 OpenAI 协议的本地服务。

当前版本：**0.2.0-alpha.1**（插件体系、会话 v2、审计与导出）。

- 仓库：<https://github.com/isostress-ai/mini-harness>
- 协议与插件开发：[PLUGINS.md](PLUGINS.md)
- 许可：MIT

## 目录

- [特性](#特性)
- [安装与构建](#安装与构建)
- [快速开始](#快速开始)
- [命令行选项](#命令行选项)
- [运行模式与输出](#运行模式与输出)
- [REPL 与命令](#repl-与命令)
- [插件体系](#插件体系)
- [工具](#工具)
- [上下文估算与压缩](#上下文估算与压缩)
- [重试与权限](#重试与权限)
- [审计、`/context` 与 `/export`](#审计context-与-export)
- [会话 v2 与 v1 迁移](#会话-v2-与-v1-迁移)
- [数据目录布局](#数据目录布局)
- [安全说明](#安全说明)
- [库模式](#库模式)
- [开发与测试](#开发与测试)
- [从旧版升级](#从旧版升级)
- [已知限制](#已知限制)

## 特性

- **最小内核**：没有 system prompt、没有 skills、没有隐藏工具。模型看到什么，完全由会话消息、启用的插件和它们的工具 schema 决定。
- **插件化**：13 个官方插件各自运行在独立子进程中，通过 stdin/stdout 上的 JSON-RPC（NDJSON）与内核通信；任意语言都可以写插件（见 [PLUGINS.md](PLUGINS.md)）。
- **默认开箱可用**：默认启用 `read` / `write` / `edit` / `bash` 四个工具，以及上下文截断、自动摘要、重试三个行为插件。其余 6 个插件（`ls` / `grep` / `find`、压缩工具集、用量统计、权限确认）默认关闭，按需开启。
- **可移植数据目录**：会话、审计日志、配置、插件状态都放在一个目录里（默认 `<可执行文件目录>/data`），`--data-dir` 可整体搬走。
- **可审计**：每次模型请求/响应、每次钩子事件都写入 JSONL 审计日志；`/export` 导出上下文报告。
- **会话 v2**：消息与压缩记录统一为带 `seq` 的 entries；兼容读取旧版（schema 1）的会话文件并自动迁移。
- **会话无关的命令模式**：`--command` 可以执行 `/help`、`plugins`、`/export json -`、`/compact` 等命令后直接退出，适合脚本化与冒烟测试。
- **三种 provider 协议**：`openai`、`anthropic`、`deepseek`；本地端点（`localhost` / `127.0.0.1`）无需 API key。

## 安装与构建

### 环境要求

- Rust stable 工具链（`cargo` / `rustc`）。
- 运行时无需额外依赖。`bash` 工具依赖系统的 `bash` 与 `timeout` 命令（Linux 自带；macOS 默认没有 `timeout`，见[已知限制](#已知限制)）。

### 从源码构建

```bash
cargo build --release --workspace
```

产物：

| 文件 | 说明 |
|---|---|
| `target/release/mini-harness` | 主程序（内核 + CLI + REPL + 库） |
| `target/release/mini-harness-ext` | 官方插件统一入口：`mini-harness-ext <plugin-id>` |
| `plugins/<id>/plugin.json` | 13 个官方插件的 manifest（供运行时发现） |

从仓库直接运行时，插件默认从**可执行文件所在目录**的 `plugins/` 加载；`target/release/` 下没有 `plugins/`，所以要么加 `--plugin-dir plugins`，要么用打包脚本产出的发行包：

```bash
cargo run --release -- --plugin-dir plugins "你好"
```

### 打包发行版

```bash
./scripts/package.sh
```

脚本会：

1. 执行 `cargo build --release --workspace`；
2. 清空并重建 `dist/`；
3. 把 `mini-harness`、`mini-harness-ext`、`plugins/`、`README.md`、`PLUGINS.md`、`LICENSE` 复制到 `dist/mini-harness-<version>-<os>-<arch>/`；
4. 打出 `dist/mini-harness-<version>-<os>-<arch>.tar.gz`。

`<version>` 取自 `crates/mini-harness/Cargo.toml` 的 `[package] version`；`<os>` / `<arch>` 取自 `uname -s` / `uname -m`（如 `linux-x86_64`）。脚本可重复执行，每次都会重建 `dist/`。

发行包使用方法：

```bash
tar xzf mini-harness-0.2.0-alpha.1-linux-x86_64.tar.gz
cd mini-harness-0.2.0-alpha.1-linux-x86_64
./mini-harness --version          # mini-harness 0.2.0-alpha.1
./mini-harness --command plugins  # 应显示 7/13 enabled, 7 running
./mini-harness --command help
```

发行包里 `mini-harness` 与 `plugins/` 同级，所以无需 `--plugin-dir`；数据默认落在可执行文件旁的 `data/`（`<exe_dir>/data`，在发行包目录内即 `./data/`），整个目录可以拷到别的机器继续用。

## 快速开始

```bash
export OPENAI_API_KEY=sk-...
./mini-harness --model <model> "用 read 工具看一下 README.md 的前 20 行"
```

其他 provider：

```bash
# DeepSeek
export DEEPSEEK_API_KEY=sk-...
./mini-harness --provider deepseek --model deepseek-chat "解释一下 lib.rs"

# Anthropic
export ANTHROPIC_API_KEY=sk-ant-...
./mini-harness --provider anthropic --model <claude-model> "总结这个仓库"

# 任意兼容 OpenAI 的本地服务（localhost 不需要 key）
./mini-harness --provider openai --base-url http://127.0.0.1:8000/v1 --model local-model "hi"
```

交互式 REPL：

```bash
./mini-harness --model <model>
# > 读一下 Cargo.toml
# > /context
# > /quit
```

单轮、脚本与命令模式：

```bash
echo "只回答 ok" | ./mini-harness --print --model <model>
./mini-harness --command plugins
./mini-harness --resume <session-id> --command "export json -"
./mini-harness --no-plugins --model <model> "不调用工具，直接回答"
```

不设 `--plugin-dir` 时，仓库内请这样运行以加载插件：`cargo run --release -- --plugin-dir plugins ...`，或直接使用打包后的 `dist/.../mini-harness`。

## 命令行选项

`mini-harness [OPTIONS] [PROMPT]`

| 选项 | 说明 |
|---|---|
| `[PROMPT]` | 提示词。给出位置参数时运行一轮后退出 |
| `-p`, `--print` | 单轮模式；没有位置参数时从 stdin 读取提示词 |
| `--command <TEXT>` | 执行一条命令（如 `"/help"`、`"plugins"`、`"/export json -"`）后退出；命令名前的 `/` 可省略 |
| `--provider <NAME>` | provider 协议：`openai`、`anthropic`、`deepseek`（默认 `openai`，或沿用恢复会话的 provider） |
| `--base-url <URL>` | 覆盖 provider 的 base URL |
| `--model <MODEL>` | 模型名（未指定时回退到 `MINI_MODEL` / 会话保存的模型） |
| `--key-file <PATH>` | 从文件读取 API key（去除首尾空白；空文件报错） |
| `--api-key-env <NAME>` | 从指定环境变量读取 API key（优先于 provider 默认变量） |
| `--max-tokens <N>` | 单条 assistant 消息的 token 上限 |
| `--max-steps <N>` | 每轮最多工具调用轮数，默认 `50` |
| `--timeout <SECS>` | 请求超时（秒），默认 `180` |
| `--no-stream` | 关闭流式，每轮使用一次非流式请求 |
| `--data-dir <DIR>` | 会话、审计、配置、插件状态所在目录（默认 `<可执行文件目录>/data`） |
| `--resume <ID>` | 恢复指定会话 |
| `--session <ID>` | 同 `--resume` |
| `--list-sessions` | 列出已保存会话后退出（不加载插件、不需要模型/密钥） |
| `--context-window <N>` | 上下文窗口大小（token），覆盖 `config.json`（默认 `128000`） |
| `--plugin <PATH>` | 从显式 `plugin.json` 或包含它的目录加载插件（可重复；优先于目录发现） |
| `--plugin-dir <DIR>` | 从该目录加载插件：每个子目录一个插件（默认 `<可执行文件目录>/plugins`；也可用 `MINI_HARNESS_PLUGIN_DIR`） |
| `--no-plugins` | 不加载任何插件：没有工具、没有钩子、没有插件命令 |
| `--enable <ID>` | 按 id 启用插件（可重复） |
| `--disable <ID>` | 按 id 禁用插件（可重复） |
| `-h`, `--help` | 打印帮助 |
| `-V`, `--version` | 打印版本（`mini-harness 0.2.0-alpha.1`） |

### 环境变量

| 变量 | 作用 |
|---|---|
| `MINI_MODEL` | 未指定 `--model` 且会话没有模型时的模型名 |
| `MINI_API_KEY` | 通用 API key（优先于 provider 默认变量） |
| `OPENAI_API_KEY` / `ANTHROPIC_API_KEY` / `DEEPSEEK_API_KEY` | 对应 provider 的默认 API key |
| `MINI_HARNESS_PLUGIN_DIR` | 未指定 `--plugin-dir` 时的插件目录（默认值 `<可执行文件目录>/plugins` 仍会生效，若该目录存在） |

### 密钥与模型解析顺序

API key（取第一个可用项）：

1. `--key-file <PATH>`；
2. `MINI_API_KEY`；
3. `--api-key-env <NAME>` 指定的环境变量（若显式指定但为空，直接报错，不回退）；
4. provider 默认环境变量（`OPENAI_API_KEY` / `ANTHROPIC_API_KEY` / `DEEPSEEK_API_KEY`）。

若仍没有 key：当 base URL 指向本机（`localhost`、`127.0.0.1`、`0.0.0.0`、`[::1]`）时允许空 key；否则启动报错 `no API key found: ...`。

- provider：`--provider` > 恢复会话的 provider > `openai`。
- model：`--model` > 恢复会话的 model > `MINI_MODEL`；交互/单轮模式缺失时报错 `no model: pass --model or set MINI_MODEL`；`--command` 模式回退为 `none`。
- 恢复会话时，会话文件里的 `provider` / `model` 会更新为当前解析结果。

## 运行模式与输出

| 模式 | 触发 | 行为 |
|---|---|---|
| 命令模式 | `--command <TEXT>` | 不进入模型循环；执行一条内置/插件命令后退出。不会隐式创建会话；只有 `--resume` / `--session` 或 `new` / `resume` 命令才打开会话。`context`、`export`、`compact`、`compress` 需要会话，缺少时报错 |
| 单轮模式（print） | 位置参数 `PROMPT`，或 `-p` / `--print` | 运行一轮后退出。`--print` 且没有位置参数时从 stdin 读完整提示词（去掉末尾换行；为空报错 `no prompt: pass a prompt argument or pipe text to --print`）；位置参数优先于 stdin |
| REPL 模式 | 既无 `--command` 也无 `--print`/提示词 | 进入交互循环，保存会话，`/quit` 或 `/exit`（或 EOF）退出 |

输出约定：

- assistant 文本写到 **stdout**；banner、提示符、工具轨迹（`[tool]`、`[ok]`、`[error]`）、`session: <id>`、错误提示写到 **stderr**。`--command` 的正常输出（帮助、插件列表、报告等）写到 stdout，错误以 `error: ...` 写到 stderr。
- 单轮/REPL 结束后 stderr 打印 `session: <id>`，可用 `--resume <id>` 继续。
- 退出码：`0` 成功；`1` 启动或运行错误（缺 key、缺模型、插件启用 id 未知、命令失败等）；`2` 命令行用法错误（如未知 `--command`、非法参数）；`130` 被 Ctrl-C 取消。
- `Ctrl-C`：模型回合进行中按一次取消当前回合（打印 `(cancelling...)`，回到提示符；单轮模式打印 `(turn cancelled)` 并以 `130` 退出）；REPL 空闲时退出（`130`）。
- `--list-sessions` 在插件发现之前执行并直接退出，不受插件/密钥影响。

## REPL 与命令

`/help` 输出（默认 7 插件下的实际文案）：

```text
commands:
/help                  show this help
/new                   start a fresh session
/resume <id>           switch to a saved session
/sessions              list saved sessions
/status                show session, model, plugins and context usage
/plugins               list plugins and their state
/tools                 list tools currently available to the model
/context               show the context summary (session + audit)
/export [json] [path]  write the context report (default: data/audit/<id>.report.json; `-` = stdout)
/compress [range]      ask the model to compress a range with the ctx-compress tool
/quit                  save and exit
plugin commands:
  /compact  Summarize older messages and compact the context
anything else is sent to the model as a user message.
```

| 命令 | 说明 |
|---|---|
| `/help` | 显示帮助 |
| `/new` | 新建会话（输出 `new session <id>`） |
| `/resume <id>` | 切换到已保存会话 |
| `/sessions` | 列出已保存会话；每行 `<id>  <provider>  <model>  <N> messages  <首条 user 消息>` |
| `/status` | 当前会话、provider、model、数据目录、模式、上下文用量、插件与工具概况 |
| `/plugins` | 列出全部已发现插件及其状态、提供的工具/命令/事件 |
| `/tools` | 列出模型当前可见的工具 |
| `/context` | 显示上下文摘要（消息数、字符数、估算用量、最近事件、导出路径） |
| `/export [json] [path\|-]` | 导出上下文报告（仅支持 `json`；默认写到 `<data-dir>/audit/<sessionId>.report.json`；`-` 打印到 stdout；首词不是 `json` 时视为路径） |
| `/compress [range]` | 让模型调用 `ctx-compress` 工具压缩指定范围（或最早的压缩区间）；需要启用 `ctx-compress`，否则报错 `compress 工具不可用：ctx-compress 插件未启用` |
| `/quit` | 保存并退出；`/exit` 是别名 |
| `/compact [instructions]` | 插件命令（`ctx-summary`，默认启用）：立即把较旧消息总结并压缩为一条 compaction 记录 |
| `/usage` | 插件命令（`usage` 插件，默认关闭）：显示本会话累计 token 用量 |
| 其他文本 | 作为用户消息发给模型 |

`--command` 接受同样的命令名（可带或不带 `/`），例如：

```bash
mini-harness --command help
mini-harness --command plugins
mini-harness --command "export json -" --resume <session-id>
mini-harness --resume <session-id> --command compact
mini-harness --command "new"
```

`--command` 中未知命令报错 `unknown command \`<name>\` (try /help)` 并以 `2` 退出；`quit` / `exit` 在命令模式下为空操作。`/compress` 在命令模式下需要 `--resume`。

`/plugins` 实际输出示例：

```text
plugins: 7/13 enabled, 7 running
  ctx-summary  running  context summary  0.2.0-alpha.1  commands=compact events=context
  ctx-truncate  running  context truncation  0.2.0-alpha.1  events=tool_result
  permission  disabled  permission  0.2.0-alpha.1
  retry  running  retry  0.2.0-alpha.1  events=provider_error
  tool-bash  running  bash  0.2.0-alpha.1  tools=1
  tool-edit  running  edit  0.2.0-alpha.1  tools=1
  tool-find  disabled  find  0.2.0-alpha.1
  tool-grep  disabled  grep  0.2.0-alpha.1
  tool-ls  disabled  ls  0.2.0-alpha.1
  tool-read  running  read  0.2.0-alpha.1  tools=1
  tool-write  running  write  0.2.0-alpha.1  tools=1
  usage  disabled  usage  0.2.0-alpha.1
  ctx-compress  disabled  context compression  0.2.0-alpha.1
```

每行格式为 `  <id>  <state>  <name>  <version>  [tools=N] [commands=a,b] [events=x,y] [error: ...]`；`state` 为 `running`、`failed`、`exited`（启动后中途退出）或 `disabled`。排序按 `order` 再按目录名（`ctx-compress` 的 `order` 为 10，因此排在最后）。

`/sessions`（与 `--list-sessions` 同格式）示例：

```text
6b2d6fed-e89eaec8  openai  mock  0 messages
```

`/status` 示例（无会话的命令模式）：

```text
session: (none)
provider: openai
model: none
data: /path/to/data
mode: command
context: ~1 tokens / 128000 (0.0%)
plugins: 7/13 enabled, 7 running
tools: bash, edit, read, write
```

`/context` 示例（含一次自动摘要事件）：

```text
上下文：467 / 128000 tokens（0.4%）
消息 7 条｜工具定义 4 个｜本轮请求 #5（2026-12-24T19:15:41Z）
  user      4 条   179 字符
  assistant 3 条   159 字符
  tool      0 条   0 字符
事件：19:15:41 compaction 保留 seq 5 起（移除 4 条）
导出：/export json <data-dir>/audit/<id>.report.json
```

## 插件体系

插件是独立子进程，内核通过 stdin/stdout 上的 JSON-RPC 2.0（每行一个 JSON）与它们通信。官方 13 个插件共用一个可执行文件 `mini-harness-ext`，以 `mini-harness-ext <plugin-id>` 形式启动；第三方插件可以是任意语言的脚本或可执行文件。完整协议、SDK 与示例见 **[PLUGINS.md](PLUGINS.md)**。

### 官方插件与默认开关

| 插件 id | 默认 | 作用 | 提供的工具 / 命令 / 事件 |
|---|---|---|---|
| `tool-read` | 开 | 读取文件（带行号） | 工具 `read` |
| `tool-write` | 开 | 写入/覆盖文件 | 工具 `write` |
| `tool-edit` | 开 | 精确替换文本 | 工具 `edit` |
| `tool-bash` | 开 | 执行 bash 命令 | 工具 `bash` |
| `tool-ls` | 关 | 列目录 | 工具 `ls` |
| `tool-grep` | 关 | 正则搜索文件内容 | 工具 `grep` |
| `tool-find` | 关 | 按通配符查找文件 | 工具 `find` |
| `ctx-truncate` | 开 | 截断过长的工具结果 | 事件 `tool_result` |
| `ctx-summary` | 开 | 上下文接近上限时自动摘要；`/compact` | 命令 `compact`；事件 `context` |
| `ctx-compress` | 关 | 可选的可逆上下文压缩工具集与 `/compress` | 工具 `context_status` / `compress` / `decompress` / `absorb` / `search_context`；事件 `context` |
| `retry` | 开 | 对可重试错误退避重试 | 事件 `provider_error` |
| `permission` | 关 | 执行部分工具前请求确认 | 事件 `tool_call` |
| `usage` | 关 | 按会话统计 token 用量；`/usage` | 命令 `usage`；事件 `turn_end` |

默认启用 7 个：`tool-read`、`tool-write`、`tool-edit`、`tool-bash`、`ctx-truncate`、`ctx-summary`、`retry`。默认关闭 6 个：`tool-ls`、`tool-grep`、`tool-find`、`ctx-compress`、`usage`、`permission`。

开启/关闭方式（优先级从低到高）：

1. manifest 的 `defaultEnabled`；
2. `config.json` 的 `plugins.enable` / `plugins.disable`；
3. 命令行 `--enable <ID>` / `--disable <ID>`。

`--enable` / `--disable` 指定了不存在的插件 id 时启动报错（`error: unknown plugin id \`<id>\``，退出码 1）；`config.json` 里的未知 id 仅告警。

### 插件发现与加载

- 先加载 `--plugin <PATH>` 显式指定的插件（`plugin.json` 文件或包含它的目录），再扫描插件目录。
- 插件目录来源：`--plugin-dir <DIR>` > `MINI_HARNESS_PLUGIN_DIR` > `<可执行文件目录>/plugins`（仅当该目录存在时）。
- 目录布局：`<plugin-dir>/<任意子目录>/plugin.json`（每个子目录一个插件）。
- 发现后按 `(order, 目录名)` 排序；插件 id 重复时保留先发现者并告警；manifest 无效或目录缺少 `plugin.json` 时跳过并告警，不中断启动。
- 所有启用的插件并行启动，初始化超时 10 秒；某个插件初始化失败会标记为 `failed`（记录 `error:` 与审计 `plugin_error`），其余插件继续运行。
- 退出时先向所有运行中的插件发送 `session_shutdown` 事件，再 `shutdown` 请求、`exit` 通知并关闭 stdin；等待 1 秒后仍未退出的进程会被杀掉。

### 配置 `config.json`

位于 `<data-dir>/config.json`，首次需要时自动创建：

```json
{
  "contextWindow": 128000,
  "plugins": {
    "enable": [],
    "disable": [],
    "settings": {
      "ctx-truncate": { "maxChars": 30000 },
      "ctx-summary": { "thresholdPercent": 80, "keepRecentMessages": 6 },
      "retry": { "maxAttempts": 5, "baseDelayMs": 1000, "maxDelayMs": 30000 },
      "permission": { "ask": ["bash", "write", "edit"], "allow": [] }
    }
  }
}
```

- `contextWindow`：上下文窗口；`--context-window` 覆盖它。
- `plugins.enable` / `plugins.disable`：按 id 启用/禁用。
- `plugins.settings.<id>`：传给插件的 `settings` 对象，与 manifest 的 `settings` **浅合并**（同名键以配置为准）。
- 顶层字段未知时忽略；JSON 非法时启动报错。

### 插件命令与钩子

- 插件的命令（如 `compact`、`usage`）以 `/compact`、`/usage` 出现在 REPL/帮助中，也可作为 `--command compact` 使用；输出通过 `ui.notify` 打印。
- 插件的钩子事件按启用顺序执行：`tool_call` 返回 `block: true` 可阻止执行（结果作为工具错误返回，其余情况放行）；`tool_result` 与 `message_end` 可返回 RFC 7386 JSON Merge Patch 修改结果或消息；`context` / `provider_error` 等可返回 `result` 供内核读取。详见 [PLUGINS.md](PLUGINS.md)。
- 插件进程崩溃后，其提供的工具调用会失败并作为工具错误返回给模型，内核与其他插件继续运行；插件不会自动重启。

## 工具

默认启用的 4 个工具：

| 工具 | 参数（JSON Schema） | 行为 |
|---|---|---|
| `read` | `{ "path": string, "offset"?: integer, "limit"?: integer }` | 读取文件并返回带行号的内容；`offset` 从 1 开始（默认 1），`limit` 默认 2000 行 |
| `write` | `{ "path": string, "content": string }` | 写入或覆盖文件，自动创建父目录 |
| `edit` | `{ "path": string, "oldText": string, "newText": string, "replace_all"?: boolean }` | 精确替换文本；默认替换第一处，`replace_all: true` 替换全部。同时接受 `old_string` / `new_string` 作为别名 |
| `bash` | `{ "command": string, "timeout"?: integer }` | 通过 `bash -lc` 执行命令；`timeout` 单位秒，默认 120（最小 1）；合并 stdout 与 stderr；无输出时返回 `(no output)`；非零退出追加 `[exit code: N]`；超过 30000 字符截断并追加 `... (output truncated)` |

可选工具（需启用对应插件）：

| 工具 | 插件 | 参数 | 行为 |
|---|---|---|---|
| `ls` | `tool-ls` | `{ "path"?: string }` | 列出目录（默认当前目录） |
| `grep` | `tool-grep` | `{ "pattern": string, "path"?: string }` | 按扩展正则搜索文件内容（无 `include` 参数；`pattern` 为必填） |
| `find` | `tool-find` | `{ "pattern": string, "path"?: string }` | 按通配符查找文件；`*` 可跨 `/` |
| `context_status` | `ctx-compress` | `{}` | 报告当前上下文估算、可见消息与可压缩区间 |
| `compress` | `ctx-compress` | `{ "content": string }` | 按区间摘要压缩（可逆；原始内容保留供 search/decompress） |
| `decompress` | `ctx-compress` | `{ "block_id": string }` | 恢复已压缩块（如 `b1`） |
| `absorb` | `ctx-compress` | `{ "ref": string, "summary": string }` | 吸收单条可见消息 |
| `search_context` | `ctx-compress` | `{ "query": string, "limit"?: integer }` | 在压缩块摘要与被折叠原文中搜索 |

`ctx-compress` 默认关闭；启用后，只有 `/compress` 命令需要它，日常对话可完全不用。其持久化状态在 `<data-dir>/plugins/ctx-compress/<sessionId>.json`。

工具调用失败（未知工具、插件拒绝、插件不可用等）会以 `isError: true` 的工具结果返回给模型，模型可以继续下一步，不会中断回合。

工具结果在写入会话前会经过 `ctx-truncate`（默认 `maxChars: 30000`）：若字符数超过上限，内容变为 `<前 maxChars 字符>\n\n[已截断：原始 N 字符，显示前 M 字符]`，并记录审计事件 `truncation`（`{originalChars, shownChars, toolCallId, toolName}`）。

## 上下文估算与压缩

### 估算

每轮请求前估算可见上下文的 token 数：

```text
tokens = max( ceil( (字符数(所有可见消息) + 字符数(工具定义)) / 4 ), 最近一次请求的 input tokens )
```

`/context` 与 `ctx-summary` 使用该估算；`/status` 的 `context:` 行显示当前估算与窗口占比。

### 自动摘要（`ctx-summary`，默认开启）

- 触发：`context` 事件中，当前用量百分比 `percent >= thresholdPercent`（默认 `80`），且存在可安全切分的旧消息时，调用 `llm.complete`（`purpose: "compact"`）生成摘要。
- 切点：保留最近 `keepRecentMessages`（默认 `6`）条附近的消息；若消息数 `<= keepRecentMessages + 1` 则不切分；不会拆散 assistant 的 `tool_calls` 与其工具结果。
- 写入：向会话追加一条 compaction 条目 `{ "type": "compaction", "seq": <新 seq>, "summary": "...", "keptFromSeq": <保留起始 seq> }`，并记录审计事件 `compaction`（`{keptFromSeq, removedMessages, seq, summaryChars}`）。
- 渲染：模型看到的历史变为一条合成 user 消息 `[Earlier conversation summary]\n<summary>`，后接所有 `seq >= keptFromSeq` 的消息；`/context` 与 `/export` 中仍能看到完整原始 entries。
- 触发时终端提示：`上下文已压缩：N 条旧消息 → 摘要（保留最近 M 条）`。
- 设置：`plugins.settings.ctx-summary` 支持 `thresholdPercent`（默认 80）、`keepRecentMessages`（默认 6）、`summaryMaxTokens`（默认 1024）。

### 手动 `/compact`

`/compact [instructions]` 由 `ctx-summary` 提供：忽略阈值，立即对当前会话做一次摘要压缩；也可用 `mini-harness --resume <id> --command compact`。没有可压缩消息时输出 `没有可压缩的对话`。`/compact` 不可用时报错 `compact 命令不可用：ctx-summary 插件未启用`。

### 可逆压缩（`ctx-compress`，默认关闭）

启用后提供 `context_status` / `compress` / `decompress` / `absorb` / `search_context` 五个工具与 `/compress [range]` 命令：

- `/compress`（无参数）向模型注入固定指令，要求它调用 `compress` 压缩最早的可用区间；`/compress <range>` 指定区间（如 `m00010–m00030` 或 `b2`）。该命令本身不偷偷加 system prompt，压缩范围内容由模型填写。
- 压缩后的区间折叠为摘要，原文仍保留在插件状态文件里，可通过 `decompress` 恢复，或 `search_context` 检索。
- 该插件与 `ctx-summary` 相互独立：前者是模型主动/命令触发的可逆压缩，后者是接近窗口上限时的自动摘要。

## 重试与权限

### 重试（`retry`，默认开启）

`retry` 插件监听 `provider_error` 事件，决定是否重试及等待时间：

| 错误类型 | 是否重试 | 等待 |
|---|---|---|
| HTTP `429` | 是 | 有 `Retry-After`（毫秒）时用该值，否则指数退避 |
| HTTP `5xx` | 是 | 指数退避 |
| 其他 `4xx` | 否 | — |
| 网络错误 / 流中断（`network`、`stream`） | 是 | 指数退避 |
| 响应内容非法（`invalid`） | 否 | — |

指数退避：`min(baseDelayMs × 2^(attempt-1), maxDelayMs)`，默认 `baseDelayMs: 1000`、`maxDelayMs: 30000`、`maxAttempts: 5`；内核另有第 10 次尝试的硬上限；`Retry-After` 会被限制在 `0..=maxDelayMs`。每次重试写入审计事件 `retry`（`{attempt, kind, status, delayMs}`）。

```json
{"type":"event","ts":"...","kind":"retry","detail":{"attempt":1,"delayMs":1000,"kind":"http","status":429}}
```

`--disable retry` 可关闭重试（此时可重试错误直接以失败结束回合）。

### 权限确认（`permission`，默认关闭）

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

## 审计、`/context` 与 `/export`

### 审计日志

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
| `plugin_error` | `{plugin, phase, message}` | 内核（插件启动/会话开始失败） |
| `hook_error` | `{event, plugin, error}` | 内核（事件钩子调用失败，不中断回合） |
| 自定义 | 任意 JSON | 插件调用 `audit.logEvent` |

真实样例（`--no-stream`、默认 7 插件，一次 429 重试后成功；`tools` 只保留了一个定义并省略其余）：

```json
{"type":"request","ts":"2026-12-24T19:28:59Z","seq":1,"purpose":"agent","provider":"openai","model":"mock","endpoint":"http://127.0.0.1:18093/v1/chat/completions","params":{"maxTokens":null,"stream":false},"tools":[{"type":"function","function":{"name":"bash","description":"Run a bash command and return its combined output.","parameters":{"type":"object",...}}}],"messages":[{"role":"user","content":"hi"}],"messageSeqs":[1],"sessionId":"6b2d727b-448c9427"}
{"type":"response","ts":"2026-12-24T19:28:59Z","requestSeq":1,"stopReason":"error","error":{"kind":"http","message":"API returned HTTP 429: {\"error\":{\"message\":\"rate limited\"}}","status":429},"usage":null,"durationMs":1}
{"type":"event","ts":"2026-12-24T19:28:59Z","kind":"retry","detail":{"attempt":1,"kind":"http","status":429,"delayMs":1000}}
{"type":"request","ts":"2026-12-24T19:29:00Z","seq":2,"purpose":"agent","provider":"openai","model":"mock","endpoint":"http://127.0.0.1:18093/v1/chat/completions","params":{"maxTokens":null,"stream":false},"tools":[...],"messages":[{"role":"user","content":"hi"}],"messageSeqs":[1],"sessionId":"6b2d727b-448c9427"}
{"type":"response","ts":"2026-12-24T19:29:00Z","requestSeq":2,"stopReason":"stop","error":null,"usage":{"inputTokens":5,"outputTokens":2},"durationMs":0}
```

说明：`request.tools` 是完整的 OpenAI 风格 function 定义；`messages` 中的 `tool` 消息含 `tool_call_id`；`seq` 是审计内的请求序号，`messageSeqs` 是会话消息的 `seq`（`null` 表示由 compaction 生成的摘要消息）。失败的请求 `usage` 为 `null`；重试的 `retry` 事件由 `retry` 插件在决定重试后写入。

### `/context`

`/context` 文本由内核直接生成，不调用模型、不修改会话：读取当前会话的 entries 与审计事件，输出窗口占比、消息统计（user/assistant/tool 条数与字符数）、工具定义数量、最近一次请求序号与时间、最近事件（`HH:MM:SS <kind> <简要说明>`）以及默认导出路径。命令模式下需要会话：`mini-harness --resume <id> --command context`；无会话时报错 `context 需要会话：请用 --resume <id>（或先 /new）`。

### `/export` 与上下文报告

`/export [json] [path|-]` 生成报告；只支持 JSON 格式（其他格式报 `unsupported export format \`<fmt>\`: only \`json\` is supported`）：

```text
/export                          # 写到 <data-dir>/audit/<sessionId>.report.json
/export json report.json         # 写到指定路径
/export json -                   # 打印到 stdout
/export report.json              # 首词不是格式/`json` 时按路径处理
```

命令模式下需带会话：

```bash
mini-harness --resume <session-id> --command "export json -" | jq .stats
```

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

`response` 字段：`{type: "response", requestSeq, ts, stopReason, error, usage: {inputTokens, outputTokens}, durationMs}`。`error` 为 `null` 或 `{kind, message, status?}`。

报告示例（节选）：

```json
{
  "schema": "mini-harness.context-report.v1",
  "generatedAt": "2026-12-24T19:17:30Z",
  "session": {
    "id": "6b2d727b-448c9427",
    "provider": "openai",
    "model": "mock",
    "contextWindow": 128000,
    "createdAt": 1798140539,
    "updatedAt": 1798140540
  },
  "stats": { "inputTokens": 5, "outputTokens": 2, "requests": 2, "toolCalls": {} },
  "requests": [
    {
      "seq": 1,
      "ts": "2026-12-24T19:28:59Z",
      "purpose": "agent",
      "provider": "openai",
      "model": "mock",
      "endpoint": "http://127.0.0.1:18093/v1/chat/completions",
      "params": { "maxTokens": null, "stream": false },
      "tools": [],
      "messages": [{ "role": "user", "content": "hi" }],
      "messageSeqs": [1],
      "response": {
        "type": "response",
        "requestSeq": 1,
        "ts": "2026-12-24T19:28:59Z",
        "stopReason": "error",
        "error": { "kind": "http", "message": "API returned HTTP 429: {\"error\":{\"message\":\"rate limited\"}}", "status": 429 },
        "usage": null,
        "durationMs": 1
      }
    }
  ],
  "entries": [
    { "type": "message", "seq": 1, "message": { "role": "user", "content": "hi" } },
    { "type": "message", "seq": 2, "message": { "role": "assistant", "content": "retried ok" } }
  ],
  "events": [
    { "detail": { "attempt": 1, "delayMs": 1000, "kind": "http", "status": 429 }, "kind": "retry", "ts": "2026-12-24T19:28:59Z", "type": "event" }
  ]
}
```

为便于阅读，示例省略了第二个请求（重试成功，`response.usage` 为 `{"inputTokens":5,"outputTokens":2}`）以及 `tools` 中的完整工具定义（实际为 `bash`、`edit`、`read`、`write` 等完整 OpenAI 风格 function 定义）。`/export` 会覆盖目标路径；报告包含完整对话与工具输出，注意存放位置权限。

## 会话 v2 与 v1 迁移

会话文件：`<data-dir>/sessions/<sessionId>.json`（会话 id 为时间有序的 UUID 形式；文件权限 `0600`，原子写入）。每次用户提交、工具结果落地、压缩后都会保存。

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
    { "type": "message", "seq": 3, "message": { "role": "user", "content": "m2" } },
    { "type": "message", "seq": 4, "message": { "role": "assistant", "content": "retried ok" } },
    { "type": "compaction", "seq": 5, "summary": "...", "keptFromSeq": 4 }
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

`--list-sessions` 示例（按更新时间倒序）：

```text
6b2d6fed-eb562ef4  openai  mock  0 messages
6b2d6fed-e89eaec8  openai  mock  0 messages
```

## 数据目录布局

默认数据目录是**可执行文件所在目录**下的 `data/`（便于整包拷贝）；`--data-dir <DIR>` 可指定任意目录。首次写入时自动创建目录与 `config.json`。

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

- 目录不存在时自动创建；`--version` 不创建任何文件。
- 把整个 `<data-dir>` 拷到另一台机器即可带走会话、审计与插件状态。
- 不建议把数据目录放在多用户可写的位置：审计与报告包含完整对话，会话文件虽为 `0600`，`config.json` 与审计文件沿用系统 umask（通常 `0644`）。

## 安全说明

- **API key 不落盘**：key 只保存在进程内存中，不写入会话、审计、配置或导出报告，也不作为命令行参数传给插件。key 由 `--key-file`、`MINI_API_KEY`、`--api-key-env` 或 provider 默认环境变量提供。
- **插件环境白名单**：内核启动插件时清空环境变量，只传入白名单：`PATH`、`HOME`、`TMPDIR`、`TMP`、`TEMP`、`LANG`、`LC_ALL`、`LC_CTYPE`、`LC_MESSAGES`、`USER`、`LOGNAME`、`SHELL`（Windows 额外有 `SYSTEMROOT`、`WINDIR`、`COMSPEC`、`PATHEXT`、`USERPROFILE`、`APPDATA`、`LOCALAPPDATA`、`PROGRAMDATA`、`NUMBER_OF_PROCESSORS`），加上 manifest 的 `env` 字段显式列出的变量名。因此默认情况下插件拿不到 `*_API_KEY`；只有你在 manifest 的 `env` 中显式声明某个变量名，它才会继承该变量。
- **插件是受信任代码**：插件以当前用户权限运行，可读写文件、访问网络、启动子进程；官方插件只做其声明的事（如 `bash` 执行命令、`read` 读文件），第三方插件请只加载你信任的来源。插件的 stdout 仅用于协议，日志请写 stderr（内核会加 `[<id>]` 前缀转发）。
- **无沙箱**：`bash`、`write`、`edit` 以当前用户权限执行；权限插件只是确认层，不提供隔离。不要把 mini-harness 当作不可信代码的隔离环境。
- **本地免 key 判定**：只有当 base URL 的 host 是 `localhost`、`127.0.0.1`、`0.0.0.0` 或 `[::1]` 时才允许空 key；其他地址仍必须有 key。
- **磁盘隐私**：会话、审计、报告、插件状态包含完整对话与工具输出；共享机器上请注意数据目录权限与备份策略。`/export` 后报告默认落在 `audit/` 下，不会自动清理。

## 库模式

`mini-harness` crate 同时是库（`mini_harness`），CLI 只是其薄封装。最小用法无需插件与数据目录：

```toml
# Cargo.toml
[dependencies]
mini-harness = { path = "crates/mini-harness" }
mini-harness-provider = { path = "crates/mini-harness-provider" }
```

```rust
use mini_harness::{Agent, Event};
use mini_harness_provider::OpenAiProvider;

fn main() -> Result<(), String> {
    let provider = OpenAiProvider::new(
        "https://api.openai.com/v1",
        std::env::var("OPENAI_API_KEY").ok(),
    );
    // Agent::new(provider, provider_name, model)：无插件、无 data dir、单轮/REPL 的最小运行时
    let mut agent = Agent::new(Box::new(provider), "openai", "gpt-4o-mini");

    agent.run("只回答 ok", &mut |event| match event {
        Event::Text(text) => print!("{text}"),
        Event::ToolCall { name, arguments } => eprintln!("[tool] {name} {arguments}"),
        Event::ToolResult { name, content, ok } => {
            eprintln!("[{}] {name}: {content}", if ok { "ok" } else { "error" });
        }
        Event::Done { message, steps } => eprintln!("\ndone: {message} ({steps} steps)"),
    })?;

    agent.shutdown();
    Ok(())
}
```

- `Agent::run(&mut self, input: &str, emit: &mut dyn FnMut(Event)) -> Result<(), String>` 运行一轮；`Event` 为 `Text(String)`、`ToolCall { name, arguments }`、`ToolResult { name, content, ok }`、`Done { message, steps }`。
- 需要插件、会话、审计、上下文窗口等完整能力时使用 `Agent::with_options(...)` 与 `RuntimeOptions`（字段：`data_dir`、`cwd`、`mode`、`has_ui`、`context_window`、`stream`、`max_tokens`、`max_steps`、`audit_enabled`、`manifests`、`plugins_config`、`enable`、`disable`）。插件宿主相关的公开类型（`Manager`、`Conn`、`HostApi`、`discover_plugins`、`load_manifest` 等）由 `mini_harness::plugin_host` 导出，协议常量（`PROTOCOL_VERSION`、各超时）由 crate 根导出。
- 会话读写：`session::{list_sessions, load_session, save_session, SessionEntry, SessionFile, SessionSummary, generate_id}`。
- 最小示例默认不加载任何插件，因此没有工具；要提供工具请用完整选项或自己的 `Provider` 实现（`mini_harness_provider::Provider`）。

## 开发与测试

仓库是 Cargo workspace（`resolver = "2"`）：

```text
crates/
├── mini-harness/              # 内核、CLI、REPL、插件宿主、会话、审计（bin + lib）
├── mini-harness-ext/          # 官方插件统一入口（按 id 分发到各插件 crate）
├── plugin-sdk/                # 第三方/官方插件 SDK（Rust）
├── mini-harness-provider/     # OpenAI / Anthropic / DeepSeek provider
├── mini-harness-report/       # /export 报告生成
└── plugins/plugin-*/          # 13 个官方插件
plugins/<id>/plugin.json       # 官方插件 manifest（运行时发现用）
scripts/package.sh             # 发行包脚本
```

常用命令：

```bash
export PATH="$HOME/.cargo/bin:$PATH"

cargo build --release --workspace     # 构建全部二进制
cargo test --workspace                # 运行单元/集成测试（含 mock HTTP 与插件宿主测试）
cargo run --release -- --plugin-dir plugins --command plugins
./scripts/package.sh                  # 打包并验证发行包
```

- 新增官方插件：在 `crates/plugins/` 新建 crate，在 `crates/mini-harness-ext/src/main.rs` 注册分发分支，并在 `plugins/<id>/plugin.json` 提供 manifest。
- 新增第三方插件：不需要改内核；按 [PLUGINS.md](PLUGINS.md) 写 manifest 与可执行文件，用 `--plugin` / `--plugin-dir` 加载即可。
- 测试覆盖：provider 解析与流式/非流式、工具参数、会话 v1/v2 读写与迁移、审计与报告、插件发现/初始化/钩子/超时/错误处理、重试、截断、摘要、权限、用量、ctx-compress 压缩往返等。`cargo test --workspace` 当前全部通过。

## 从旧版升级

本版本保持数据目录与 key/模型解析习惯不变，可以原地升级：

1. **会话**：旧版会话文件（schema 1）可直接 `--resume <id>` 或 `/resume <id>`；首次恢复时自动迁移为 v2 并写回。旧的压缩块不迁移，只保留原始消息；无需手动转换。
2. **数据目录**：继续使用原来的 `data/`（或 `--data-dir`）；首次运行会生成 `config.json`。`sessions/` 与 `audit/` 自动创建。
3. **工具默认集变化**：
   - `read` / `write` / `edit` / `bash` 仍默认提供；
   - `ls` / `grep` / `find` 改为默认关闭，需要时加 `--enable tool-ls`、`--enable tool-grep`、`--enable tool-find`；
   - 旧版的上下文压缩工具改为可选插件 `ctx-compress`（默认关闭），`/compress` 需要先 `--enable ctx-compress`；默认由 `ctx-summary` 在接近窗口上限时自动摘要，也可手动 `/compact`。
4. **命令行为**：
   - `/compress` 改为“让模型调用 `ctx-compress` 工具压缩指定/最早区间”，不再是内核直接压缩；
   - 新增 `/plugins`、`/context`、`/export`、`/compact`、`/usage`（需启用 `usage`）；`/quit` / `/exit` 保留；
   - 新增 `--command`（会话无关地执行命令后退出）与 `-p/--print`（单轮；无提示词时读 stdin；旧版直接传位置参数的单轮行为保留）；
   - `--resume <id>` 保留，新增同义 `--session <id>`；`--list-sessions` 保留。
5. **新增内容**：插件体系（`--plugin`、`--plugin-dir`、`--no-plugins`、`--enable`、`--disable`）、`config.json`、审计日志 `data/audit/<id>.jsonl`、`/export` 上下文报告、会话 v2、`--max-steps`（默认 50）、`--timeout`（默认 180）。
6. **权限与重试**：默认不弹确认（`permission` 默认关闭）；重试默认开启（`retry`），429/5xx/网络/流错误会退避重试，可用 `--disable retry` 关闭。
7. **构建布局**：源码从仓库根迁入 `crates/*`（workspace）；产物路径仍为 `target/release/mini-harness`。从源码目录运行时插件需要 `--plugin-dir plugins`，发行包中二进制与 `plugins/` 同级，默认即可发现。
8. **不兼容变更**：会话文件写为 schema 2（旧版二进制无法读取新会话）；默认工具少了 `ls`/`grep`/`find` 与压缩工具。

## 已知限制

- **没有 system prompt、skills、MCP、内置搜索**：这是设计取舍；行为与安全性完全取决于你启用的插件与模型。
- **无 TUI、无多会话并行、无会话锁**：同一会话同时在两个进程中恢复并写入可能互相覆盖；并发使用请用不同会话。
- **上下文窗口不是硬限制**：没有自动截断到窗口内的兜底；未启用压缩且超出窗口时由 provider 报错。`ctx-summary` 在达到 `thresholdPercent`（默认 80%）时自动摘要；`/compact` 手动触发。
- **自动摘要/压缩会额外调用模型**：摘要请求也走同一个 provider，并计入用量与审计（`purpose: "compact"`）；摘要质量取决于模型。消息数不超过 `keepRecentMessages + 1` 时不会切分；切点不会拆散 `tool_calls` 与工具结果。
- **`ctx-compress` 默认关闭且状态按数据目录保存**：`/compress` 需要启用它；压缩块状态文件在 `plugins/ctx-compress/<sessionId>.json`，删除数据目录会丢失可恢复的原文。
- **权限插件只覆盖 `tool_call`**：不拦截插件自己的后台行为；print/命令模式默认拒绝询问类操作。它是确认层而非沙箱。
- **`bash` 工具依赖 `bash` 与 `timeout`**：缺少 GNU `timeout` 的系统（如默认 macOS）上执行会失败；Windows 未验证（`bash -lc` 不可用）。
- **`grep` 不支持 `include` 过滤**：只接受 `pattern` 与 `path`（按实现）；需要过滤时请用 `find` 或 `bash`。
- **审计与报告只增不减**：不自动轮转/清理；`/export` 会覆盖目标文件；报告含完整对话与工具输出。
- **导出仅 JSON**：不支持 Markdown/HTML 等格式。
- **v1 迁移不保留旧压缩块**：只保留 `context.originals` 的消息；迁移在首次恢复时写回，之后不可逆。
- **插件不自动重启**：插件崩溃后其工具调用失败并作为工具错误返回，其他功能继续；需要重启进程恢复。
- **`--plugin` 路径不存在时仅告警跳过**：不会中止启动（显式 `--enable` 未知 id 才会报错退出）。
- **会话 id 校验**：`--resume`/`/resume` 接受合法 id；非法或不存在会报错。
- **流式默认开启**：`--no-stream` 用于调试/兼容；流式下错误可能发生在已输出部分文本之后。
- **工具结果截断是文本级**：`ctx-truncate` 按字符截断（默认 30000），不做结构化裁剪；`bash` 另有 30000 字符的自身上限。
- **单进程单会话 REPL**：`/new`、`/resume` 切换当前会话；没有后台任务或并行回合。
- **`--command` 不隐式建会话**：`/context`、`/export`、`/compact`、`/compress` 在命令模式下必须带 `--resume`（或先用 `new` 再继续则需另行恢复）。

## 许可

MIT。详见 `Cargo.toml` 与各 crate 的 `license` 字段。
