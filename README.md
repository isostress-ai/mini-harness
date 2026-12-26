# mini-harness

**mini-harness** 是一个命令行 AI 编程 agent：内核负责对话循环与插件宿主，工具、上下文管理、重试、权限与用量等能力由插件提供；模型服务通过兼容协议接入。当前版本：**0.1.0-alpha.1**（插件体系、会话 v2、审计与导出）。

- 仓库：<https://github.com/isostress/mini-harness>
- 插件协议与开发：[PLUGINS.md](PLUGINS.md)
- 安全策略：[SECURITY.md](SECURITY.md)
- 许可：MIT

## 文档

- [配置与环境](docs/configuration.md)：环境变量、密钥与模型解析、`config.json`、插件发现与加载
- [上下文、重试与权限](docs/context-and-retry.md)：估算、自动摘要、可逆压缩、重试与权限确认
- [审计与会话](docs/audit-and-sessions.md)：审计日志、`/context`、`/export`、会话 v2 与 v1 迁移、数据目录布局
- [库模式](docs/library.md)
- [构建与发布](docs/build-and-release.md)：打包脚本与校验
- [从旧版升级](docs/upgrading.md)
- [已知限制](docs/known-limits.md)
- [插件协议与开发](PLUGINS.md)
- [安全策略](SECURITY.md)

## 目录

[特性](#特性) · [安装与构建](#安装与构建) · [快速开始](#快速开始) · [命令行选项](#命令行选项) · [运行模式与输出](#运行模式与输出) · [REPL 与命令](#repl-与命令) · [插件体系](#插件体系) · [工具](#工具) · [安全说明](#安全说明) · [开发与测试](#开发与测试) · [帮助与参与](#帮助与参与) · [已知限制](#已知限制) · [许可](#许可)

## 特性

- **插件化**：13 个官方插件各自运行在独立子进程中，通过 stdin/stdout 上的 JSON-RPC（NDJSON）与内核通信；任意语言都可以写插件（见 [PLUGINS.md](PLUGINS.md)）。
- **默认启用的官方插件**：`read`、`write`、`edit`、`bash` 四个工具，以及上下文截断（`ctx-truncate`）、自动摘要（`ctx-summary`）、重试（`retry`）三个行为插件。其余 6 个插件（列目录、内容搜索、文件查找、压缩工具集、用量统计、权限确认）默认关闭，按需开启。
- **Provider 协议**：Anthropic Messages 与 Chat Completions；可用 `--base-url` 接入兼容协议的本地服务。
- **数据目录与审计**：会话、审计日志、配置、插件状态集中在一个数据目录（默认 `<可执行文件目录>/data`，可用 `--data-dir` 指定）；每次模型请求/响应与钩子事件写入 JSONL 审计日志，`/export` 导出上下文报告。
- **会话 v2**：消息与压缩记录统一为带 `seq` 的 entries；兼容读取旧版（schema 1）的会话文件并自动迁移。
- **命令模式**：`--command` 可以执行 `/help`、`plugins`、`/export json -`、`/compact` 等命令后直接退出。

## 安装与构建

### 环境要求

- Rust stable 工具链（`cargo` / `rustc`）。
- 运行时依赖系统的 `bash`（`bash` 工具）与 `grep`（启用 `grep` 工具时；GNU/BSD 选项差异未验证）。

### 从源码构建

```bash
cargo build --release --workspace
```

产物：

| 文件 | 说明 |
|---|---|
| `target/release/mini-harness` | 主程序：CLI + REPL 入口；同 crate 也是 `mini_harness` 库 facade，重新导出运行时、插件宿主、会话等库 crate |
| `target/release/mini-harness-ext` | 官方插件统一入口：`mini-harness-ext <plugin-id>` |
| `plugins/<id>/plugin.json` | 13 个官方插件的 manifest（供运行时发现） |

从仓库直接运行时，插件默认从**可执行文件所在目录**的 `plugins/` 加载；`target/release/` 下没有 `plugins/`，因此需要加 `--plugin-dir plugins`（如 `cargo run --release -- --plugin-dir plugins "你好"`），或使用打包脚本产出的发行包。

### 打包发行版

```bash
./scripts/package.sh
```

脚本会构建并组装 `dist/mini-harness-<version>-<os>-<arch>/` 与 `.tar.gz`，自检二进制不含本机路径，生成 `.sha256` 校验文件，并做冒烟测试。打包步骤、路径重映射与可复现性说明见 [构建与发布](docs/build-and-release.md)。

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
# 兼容 OpenAI 协议的本地服务（localhost 不需要 key）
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

密钥、模型与 provider 的解析顺序、环境变量与 `config.json` 见 [配置与环境](docs/configuration.md)。

## 命令行选项

`mini-harness [OPTIONS] [PROMPT]`

| 选项 | 说明 |
|---|---|
| `[PROMPT]` | 提示词。给出位置参数时运行一轮后退出 |
| `-p`, `--print` | 单轮模式；没有位置参数时从 stdin 读取提示词 |
| `--command <TEXT>` | 执行一条命令（如 `"/help"`、`"plugins"`、`"/export json -"`）后退出；命令名前的 `/` 可省略 |
| `--provider <NAME>` | provider 选项：`openai`、`anthropic`、`deepseek`（默认 `openai`，或沿用恢复会话的 provider） |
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
| `--no-plugins` | 不加载任何插件；工具、钩子与插件命令均不可用 |
| `--enable <ID>` | 按 id 启用插件（可重复） |
| `--disable <ID>` | 按 id 禁用插件（可重复） |
| `-h`, `--help` | 打印帮助 |
| `-V`, `--version` | 打印版本（`mini-harness 0.1.0-alpha.1`） |

## 运行模式与输出

| 模式 | 触发 | 行为 |
|---|---|---|
| 命令模式 | `--command <TEXT>` | 不进入模型循环；执行一条内置/插件命令后退出。不会隐式创建会话；只有 `--resume` / `--session` 或 `new` / `resume` 命令才打开会话。`context`、`export`、`compress` 需要会话，缺少时报错；`compact` 为插件命令，无会话时输出 `没有可压缩的对话` 并正常退出 |
| 单轮模式（print） | 位置参数 `PROMPT`，或 `-p` / `--print` | 运行一轮后退出。`--print` 且没有位置参数时从 stdin 读完整提示词（去掉末尾换行；为空报错 `no prompt: pass a prompt argument or pipe text to --print`）；位置参数优先于 stdin |
| REPL 模式 | 既无 `--command` 也无 `--print`/提示词 | 进入交互循环，保存会话，`/quit` 或 `/exit`（或 EOF）退出 |

输出约定：

- assistant 文本写到 **stdout**；banner、提示符、工具轨迹（`[tool]`、`[ok]`、`[error]`）、`session: <id>`、错误提示写到 **stderr**。`--command` 的正常输出（帮助、插件列表、报告等）写到 stdout，错误以 `error: ...` 写到 stderr。
- 单轮/REPL 结束后 stderr 打印 `session: <id>`，可用 `--resume <id>` 继续。
- 退出码：`0` 成功；`1` 启动或运行错误（缺 key、缺模型、插件启用 id 未知、命令失败等）；`2` 命令行用法错误（如未知 `--command`、非法参数）；`130` 被 Ctrl-C 取消。
- `Ctrl-C`：模型回合进行中按一次取消当前回合（打印 `(cancelling...)`，回到提示符；单轮模式打印 `(turn cancelled)` 并以 `130` 退出）；REPL 空闲时退出（`130`）。工具执行期间取消立即生效；模型请求阻塞期间需等请求返回或超时（默认 180 秒）后才结束。`bash` 主命令退出后若有后台子进程仍持有管道，最多多等约 1 秒并终止进程组，见[已知限制](docs/known-limits.md)。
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
| `/export [json] [path\|-]` | 导出上下文报告（仅支持 `json`；默认写到 `<data-dir>/audit/<sessionId>.report.json`；`-` 打印到 stdout；首词为 `json` 时下一词起是路径，首词为 `md`/`markdown`/`html`/`txt`/`yaml`/`yml`/`csv`/`xml` 时报不支持，其余首词视为路径） |
| `/compress [range]` | 让模型调用 `ctx-compress` 工具压缩指定范围（或最早的压缩区间）；需要启用 `ctx-compress`，否则报错 `compress 工具不可用：ctx-compress 插件未启用` |
| `/quit` | 保存并退出；`/exit` 是别名 |
| `/compact [instructions]` | 插件命令（`ctx-summary`，默认启用）：立即把较旧消息总结并压缩为一条 compaction 记录 |
| `/usage` | 插件命令（`usage` 插件，默认关闭）：显示本会话累计 token 用量 |
| 其他文本 | 作为用户消息发给模型 |

`--command` 接受同样的命令名（可带或不带 `/`），例如：

```bash
mini-harness --command help
mini-harness --command "export json -" --resume <session-id>
mini-harness --resume <session-id> --command compact
```

`--command` 中未知命令报错 `unknown command \`<name>\` (try /help)` 并以 `2` 退出；`quit` / `exit` 在命令模式下为空操作。`/compress` 在命令模式下需要启用 `ctx-compress` 并带 `--resume`。

`/plugins` 实际输出示例（节选；实际会列出全部 13 个插件）：

```text
plugins: 7/13 enabled, 7 running
  ctx-summary  running  context summary  0.1.0-alpha.1  commands=compact events=context
  ctx-truncate  running  context truncation  0.1.0-alpha.1  events=tool_result
  permission  disabled  permission  0.1.0-alpha.1
  tool-find  disabled  find  0.1.0-alpha.1
  ctx-compress  disabled  context compression  0.1.0-alpha.1
```

每行格式为 `  <id>  <state>  <name>  <version>  [tools=N] [commands=a,b] [events=x,y] [error: ...]`；`state` 为 `running`、`failed`、`exited`（启动后中途退出）或 `disabled`。排序与加载顺序见 [配置与环境](docs/configuration.md)。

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
| `tool-find` | 关 | 按通配符查找文件与目录 | 工具 `find` |
| `ctx-truncate` | 开 | 截断过长的工具结果 | 事件 `tool_result` |
| `ctx-summary` | 开 | 上下文接近上限时自动摘要；`/compact` | 命令 `compact`；事件 `context` |
| `ctx-compress` | 关 | 可选的可逆上下文压缩工具集（配合内核内置 `/compress`） | 工具 `context_status` / `compress` / `decompress` / `absorb` / `search_context`；事件 `context` |
| `retry` | 开 | 对可重试错误退避重试 | 事件 `provider_error` |
| `permission` | 关 | 执行部分工具前请求确认 | 事件 `tool_call` |
| `usage` | 关 | 按会话统计 token 用量；`/usage` | 命令 `usage`；事件 `turn_end` |

开启/关闭方式（优先级从低到高）：

1. manifest 的 `defaultEnabled`；
2. `config.json` 的 `plugins.enable` / `plugins.disable`；
3. 命令行 `--enable <ID>` / `--disable <ID>`。

`--enable` / `--disable` 指定了不存在的插件 id 时启动报错（`error: unknown plugin id \`<id>\``，退出码 1）；`config.json` 里的未知 id 仅告警。

插件发现与加载顺序、超时、`config.json` 的 `settings` 浅合并以及插件命令/钩子行为见 [配置与环境](docs/configuration.md)。

## 工具

默认启用的 4 个工具：

| 工具 | 参数（JSON Schema） | 行为 |
|---|---|---|
| `read` | `{ "path": string, "offset"?: integer, "limit"?: integer }` | 读取文件并返回带行号的内容；`offset` 从 1 开始（默认 1），`limit` 默认 2000 行；空文件返回 `(empty file)`，`offset` 超出末行时返回 `(offset N is past the last line; file has M lines)` |
| `write` | `{ "path": string, "content": string }` | 写入或覆盖文件，自动创建父目录 |
| `edit` | `{ "path": string, "oldText": string, "newText": string, "replace_all"?: boolean }` | 精确替换文本；默认要求唯一匹配，多处匹配时报错提示补充上下文或设置 `replace_all`；`replace_all: true` 时替换全部。同时接受 `old_string` / `new_string` 作为别名 |
| `bash` | `{ "command": string, "timeout"?: integer }` | 通过 `bash -lc` 执行命令；`timeout` 单位秒，默认 120（最小 1）；合并 stdout 与 stderr；无输出时返回 `(no output)`；非零退出追加 `[exit code: N]`；超时终止进程组并追加 `[exit code: 124]`；被信号终止追加 `[terminated by signal]`；取消时终止进程组；主命令退出后最多等 0.5 秒让 stdout/stderr 关闭，若后台子进程仍持有管道则向进程组发送 SIGKILL 并再等最多 0.5 秒；逃逸出进程组的后代不会被杀或等待；超过 30000 字符截断并追加 `... (output truncated)` |

可选工具（需启用对应插件）：

| 工具 | 插件 | 参数 | 行为 |
|---|---|---|---|
| `ls` | `tool-ls` | `{ "path"?: string }` | 列出目录（默认当前目录；最多 500 项，超出时追加 `... (N more entries)`） |
| `grep` | `tool-grep` | `{ "pattern": string, "path"?: string }` | 调用系统 `grep -rnE` 按扩展正则搜索文件内容（无 `include` 参数；`pattern` 为必填；最多 30000 字符） |
| `find` | `tool-find` | `{ "pattern": string, "path"?: string }` | 按通配符查找文件与目录（匹配相对路径或文件名；`*` 可跨 `/`；最多 1000 项，跳过 `.git`） |
| `context_status` | `ctx-compress` | `{}` | 报告当前上下文估算、可见消息与可压缩区间 |
| `compress` | `ctx-compress` | `{ "content": string }` | 按区间摘要压缩（可逆；原始内容保留供 search/decompress） |
| `decompress` | `ctx-compress` | `{ "block_id": string }` | 恢复已压缩块（如 `b1`） |
| `absorb` | `ctx-compress` | `{ "ref": string, "summary": string }` | 吸收单条可见消息 |
| `search_context` | `ctx-compress` | `{ "query": string, "limit"?: integer }` | 在压缩块摘要与被折叠原文中搜索 |

`ctx-compress` 默认关闭；启用后提供上述五个工具，内核内置的 `/compress` 命令通过本插件的 `compress` 工具执行压缩；日常对话不依赖它。其持久化状态在 `<data-dir>/plugins/ctx-compress/<sessionId>.json`（原子写入；读取失败时旧文件改名为 `.corrupt` 后重新开始）。

工具调用失败（未知工具、插件拒绝、插件不可用等）会以 `isError: true` 的工具结果返回给模型，模型可以继续下一步，不会中断回合。

工具结果在写入会话前会经过 `ctx-truncate`（默认 `maxChars: 30000`）：若字符数超过上限，内容变为 `<前 maxChars 字符>\n\n[已截断：原始 N 字符，显示前 M 字符]`，并记录审计事件 `truncation`（`{originalChars, shownChars, toolCallId, toolName}`）。上下文估算、自动摘要与重试、权限等行为见 [上下文、重试与权限](docs/context-and-retry.md)。

## 安全说明

- **API key 仅在进程内存中**：key 不写入会话、审计、配置或导出报告，也不作为命令行参数传给插件。key 由 `--key-file`、`MINI_API_KEY`、`--api-key-env` 或 provider 默认环境变量提供。
- **插件环境白名单**：内核启动插件时清空环境变量，只传入白名单：`PATH`、`HOME`、`TMPDIR`、`TMP`、`TEMP`、`LANG`、`LC_ALL`、`LC_CTYPE`、`LC_MESSAGES`、`USER`、`LOGNAME`、`SHELL`（Windows 额外有 `SYSTEMROOT`、`WINDIR`、`COMSPEC`、`PATHEXT`、`USERPROFILE`、`APPDATA`、`LOCALAPPDATA`、`PROGRAMDATA`、`NUMBER_OF_PROCESSORS`），加上 manifest 的 `env` 字段显式列出的变量名。随后会过滤密钥变量：`MINI_API_KEY`、`OPENAI_API_KEY`、`ANTHROPIC_API_KEY`、`DEEPSEEK_API_KEY`、`--api-key-env` 指定的变量名，以及任何以 `_API_KEY`、`_SECRET`、`_TOKEN` 结尾的名字（大小写不敏感）即使写在 manifest 的 `env` 中也不会注入。插件与内核以同一用户运行，仍可通过文件系统或 `/proc/<ppid>/environ` 读取宿主环境，因此环境白名单不是隔离边界。
- **插件是受信任代码**：插件以当前用户权限运行，可读写文件、访问网络、启动子进程；官方插件只做其声明的事（如 `bash` 执行命令、`read` 读文件），第三方插件请只加载你信任的来源。插件的 stdout 仅用于协议，日志请写 stderr（内核会加 `[<id>]` 前缀转发）。
- **权限边界**：`bash`、`write`、`edit` 以当前用户权限执行；权限插件只是确认层，不提供隔离。不要把 mini-harness 当作不可信代码的隔离环境。
- **本地免 key 判定**：只有当 base URL 的 host 精确为 `localhost`、`127.0.0.1`、`0.0.0.0` 或 `[::1]`（忽略大小写与端口）时才允许空 key；路径、查询串或 host 前缀里出现 localhost 不算，其他地址仍必须有 key。
- **磁盘隐私**：会话、审计、报告、插件状态包含完整对话与工具输出；共享机器上请注意数据目录权限与备份策略。`/export` 后报告默认落在 `audit/` 下，不会自动清理。
- **漏洞报告**：请勿在公开 issue 中披露安全问题；请使用 GitHub 私密漏洞报告（仓库 **Security** → **Report a vulnerability**），详见 [SECURITY.md](SECURITY.md)。

## 开发与测试

仓库是 Cargo workspace（`resolver = "2"`）：内核拆分为多个库 crate，由 `crates/mini-harness` 作为 facade 与 CLI/REPL 入口统一导出，库用户仍使用 `mini_harness::*` 路径。各 crate：

- `crates/mini-harness`：facade + CLI/REPL（bin + lib）；重新导出 `agent`、`plugin_host`、`session`、`protocol` 与 `config` / `estimate` / `util`，以及常用类型和超时常量。
- `crates/mini-harness-runtime`：对话循环、agent、事件、取消、审计与 `session.compact` 压缩落盘（`mini_harness::agent`）。
- `crates/mini-harness-host`：插件发现、启动、JSON-RPC 传输与超时（`mini_harness::plugin_host`）。
- `crates/mini-harness-core`：配置、上下文估算与通用工具（`mini_harness::config` / `estimate` / `util`）。
- `crates/mini-harness-session`：会话读写、schema 2 与 v1 迁移（`mini_harness::session`）。
- `crates/mini-harness-protocol`：协议常量、JSON-RPC envelope、manifest 与 patch（`mini_harness::protocol`）。
- `crates/mini-harness-provider`：OpenAI / Anthropic / DeepSeek provider。
- `crates/mini-harness-report`：审计日志读写、`/context` 摘要与 `/export` 报告生成。
- `crates/mini-harness-ext`：官方插件统一入口。
- `crates/plugin-sdk`：插件 Rust SDK。
- `crates/plugins/plugin-*`：13 个官方插件；运行时发现使用 `plugins/<id>/plugin.json`。

发行包脚本为 `scripts/package.sh`；新增插件指引见下。

常用命令：

```bash
cargo build --workspace               # 先构建 workspace（集成测试会调用 target/debug/mini-harness-ext）
cargo test --workspace                # 运行单元/集成测试（含 mock HTTP 与插件宿主测试）
cargo build --release --workspace     # 构建发布二进制
cargo run --release -- --plugin-dir plugins --command plugins
./scripts/package.sh                  # 打包并验证发行包
```

- 新增官方插件：在 `crates/plugins/` 新建 crate，在 `crates/mini-harness-ext/src/main.rs` 注册分发分支，并在 `plugins/<id>/plugin.json` 提供 manifest。
- 新增第三方插件：不需要改内核；按 [PLUGINS.md](PLUGINS.md) 写 manifest 与可执行文件，用 `--plugin` / `--plugin-dir` 加载即可。
- 测试覆盖：provider 解析与流式/非流式、工具参数、会话 v1/v2 读写与迁移、审计与报告、插件发现/初始化/钩子/超时/错误处理、重试、截断、摘要、权限、用量、ctx-compress 压缩往返等。
- CI 在 push 到 `main` 与 PR 时运行 `cargo build --workspace --locked` 与 `cargo test --workspace --locked`（`.github/workflows/ci.yml`）；依赖更新由 Dependabot 每周检查（`.github/dependabot.yml`）。
- `main` 分支启用了保护规则：改动需通过 PR 合入、`build-and-test` 检查通过并保持线性历史，禁止强推与删除；管理员无绕过权限。
- 文档随代码同步更新：`README.md`、`PLUGINS.md` 与 `docs/` 下的文档。

## 帮助与参与

- **问题与建议**：使用 GitHub Issues 反馈缺陷或功能建议；提问时请附上命令、版本与最小复现步骤。
- **安全问题**：不要在公开 issue 中披露；请使用私密漏洞报告，见 [SECURITY.md](SECURITY.md)。
- **维护者**：仓库由 isostress 维护。
- **参与开发**：先开 issue 说明要解决的问题；分支提交、开 PR 合入。每个 PR 只解决一个问题，保持改动小而聚焦；改动需通过 CI（`build-and-test`、CodeQL）并保持线性历史（见上节）。
- **本地检查**：提交前运行 `cargo build --workspace` 与 `cargo test --workspace`；不要提交密钥、个人路径、内部文档或生成物（`target/`、`dist/`、`data/`）。
- **贡献许可**：通过 PR 提交的贡献按 MIT 许可发布。

## 已知限制

- **无沙箱**：`bash`、`write`、`edit` 与插件均以当前用户权限运行，权限插件只是确认层；不要把 mini-harness 当作不可信代码的隔离环境。
- **单进程单会话**：无 TUI、无后台任务、无多会话并行、无会话锁；同一会话并发写入可能互相覆盖。
- **上下文窗口不是硬限制**：内核不自动截断到窗口内；超出窗口且未启用压缩时由 provider 报错。
- **模型请求阻塞期间取消不立即生效**：需等响应返回或超时（默认 180 秒）；工具执行期间取消立即生效。
- **`bash` 与 `grep` 依赖系统命令**：`bash`（`bash -lc`）与系统 `grep`；Windows 未验证。
- **审计与报告只增不减**：不自动轮转/清理；报告含完整对话与工具输出，仅支持 JSON。

完整列表见 [已知限制](docs/known-limits.md)。

## 许可

MIT。详见 `Cargo.toml` 与各 crate 的 `license` 字段。
