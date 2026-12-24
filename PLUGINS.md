# mini-harness 插件开发指南

本文面向想为 mini-harness 编写插件（工具、斜杠命令、事件钩子）的开发者，完整说明插件协议（协议版本 **1**，对应 mini-harness **0.2.0-alpha.1**）、manifest 字段、内核与插件之间的全部方法与事件、错误与超时语义，并给出两个可以直接跑通的第三方插件示例（Python 与 Rust SDK）。

只使用 mini-harness 的读者看 [README.md](README.md) 即可；本文假定你了解 JSON-RPC 2.0 与进程间 stdin/stdout 通信。

目录：

- [1. 插件能做什么](#1-插件能做什么)
- [2. 五分钟上手：最小第三方插件（Python）](#2-五分钟上手最小第三方插件python)
- [3. 目录、发现与启用](#3-目录发现与启用)
- [4. manifest（`plugin.json`）字段](#4-manifestpluginjson字段)
- [5. 协议基础与生命周期](#5-协议基础与生命周期)
- [6. 内核 → 插件：方法全表](#6-内核--插件方法全表)
- [7. 插件 → 内核：方法全表](#7-插件--内核方法全表)
- [8. 事件与返回值的 patch 语义](#8-事件与返回值的-patch-语义)
- [9. 错误码、超时、取消与故障处理](#9-错误码超时取消与故障处理)
- [10. 环境变量、安全与密钥](#10-环境变量安全与密钥)
- [11. 用 Rust SDK 写插件](#11-用-rust-sdk-写插件)
- [12. 调试与排错](#12-调试与排错)
- [13. 最佳实践与协议限制](#13-最佳实践与协议限制)
- [14. 官方插件与参考实现](#14-官方插件与参考实现)

## 1. 插件能做什么

mini-harness 的内核只保留对话循环、工具调度、会话、审计、上下文估算、权限/重试的**通用机制**；具体能力由插件提供。一个插件是**独立子进程**，通过 stdin/stdout 与内核交换 JSON-RPC 2.0 消息（每行一个 JSON，即 NDJSON）。插件可以：

- **注册工具**：向模型暴露一个或多个函数工具（如 `read`、`bash`）；内核把模型的工具调用转发给插件执行，插件返回文本结果。
- **注册命令**：在 REPL / `--command` 中提供 `/mycmd`（如官方 `ctx-summary` 提供 `/compact`、`usage` 提供 `/usage`）。
- **订阅事件**：在关键时机被内核调用，读取上下文、修改工具结果或消息、阻止工具调用、决定是否重试失败的模型请求、在回合结束时统计用量等。

插件可以是任意语言的可执行文件或脚本；官方 13 个插件是 Rust 写的，共用一个入口 `mini-harness-ext <plugin-id>`（见 `plugins/<id>/plugin.json`）。本仓库的 `crates/plugin-sdk` 提供 Rust SDK；Python 等语言按本文协议手写约 100 行即可。

设计上的几个事实：

- **故障隔离**：插件崩溃或初始化失败不会带崩内核，其他插件继续工作；但插件**不会自动重启**，其工具在本次运行内不可用。
- **不共享内存**：内核与插件只通过下文定义的 JSON-RPC 方法与事件通信；插件无法直接访问内核的会话/审计状态，只能通过 host 方法读取或请求修改。
- **默认启用规则由 manifest 决定**：`defaultEnabled` 默认为 `true`，所以第三方插件放入插件目录后默认会启用；不想默认启用就设为 `false`，由 `--enable` 或 `config.json` 打开。

## 2. 五分钟上手：最小第三方插件（Python）

下面这个 `demo-echo` 插件注册了：工具 `echo`、命令 `/demo`、`tool_result` 事件钩子，并演示了调用 host 方法（`ctx.getContextUsage`、`ctx.getContext`）、发通知（`ui.notify`、`audit.logEvent`）。

```
my-plugin/
├── plugin.json      # manifest：告诉内核如何启动插件
└── plugin.py        # 插件本体（可执行脚本）
```

`plugin.json`：

```json
{
  "id": "demo-echo",
  "name": "demo echo",
  "version": "0.1.0",
  "description": "Example third-party plugin: echo tool, /demo command, tool_result hook",
  "command": "./plugin.py",
  "args": [],
  "defaultEnabled": true,
  "order": 0,
  "env": [],
  "settings": { "prefix": "echo" }
}
```

`plugin.py`（完整可运行；只依赖 Python 3 标准库）：

```python
#!/usr/bin/env python3
"""Minimal third-party mini-harness plugin: JSON-RPC 2.0 over stdio (NDJSON)."""
import json
import sys

prefix = "echo"

def send(message):
    sys.stdout.write(json.dumps(message, ensure_ascii=False) + "\n")
    sys.stdout.flush()

def reply(req_id, result):
    send({"jsonrpc": "2.0", "id": req_id, "result": result})

def error(req_id, code, message):
    send({"jsonrpc": "2.0", "id": req_id, "error": {"code": code, "message": message}})

def notify(method, params):
    send({"jsonrpc": "2.0", "method": method, "params": params})

def call_host(req_id, method, params):
    """Send a host request and wait for the response with the same id."""
    send({"jsonrpc": "2.0", "id": req_id, "method": method, "params": params})
    while True:
        line = sys.stdin.readline()
        if not line:
            raise SystemExit(0)
        message = json.loads(line)
        if message.get("id") == req_id and ("result" in message or "error" in message):
            if "error" in message:
                raise RuntimeError(message["error"].get("message", "host error"))
            return message["result"]
        handle_notification(message)

def handle_notification(message):
    # Kernel notifications (initialized, $/cancelRequest, exit, ...) can be
    # ignored by a minimal plugin. The `exit` notification ends the process
    # once the kernel has closed the session.
    if message.get("method") == "exit":
        raise SystemExit(0)

def main():
    global prefix
    host_id = 0
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        message = json.loads(line)
        method = message.get("method")
        req_id = message.get("id")
        params = message.get("params") or {}

        if method is None:
            handle_notification(message)
            continue
        if method == "initialize":
            prefix = (params.get("settings") or {}).get("prefix", "echo")
            reply(req_id, {
                "protocolVersion": 1,
                "tools": [{
                    "name": "echo",
                    "description": "Echo the given text back, prefixed.",
                    "parameters": {
                        "type": "object",
                        "properties": {"text": {"type": "string", "description": "Text to echo."}},
                        "required": ["text"],
                    },
                }],
                "commands": [{"name": "demo", "description": "Show context usage and plugin info"}],
                "events": ["tool_result"],
            })
        elif method == "tool.execute":
            if params.get("name") != "echo":
                reply(req_id, {"content": "unknown tool: %s" % params.get("name"), "isError": True})
                continue
            text = (params.get("params") or {}).get("text", "")
            notify("audit.logEvent", {
                "kind": "demo_tool",
                "detail": {"toolCallId": params.get("toolCallId"), "chars": len(text)},
            })
            reply(req_id, {"content": "%s: %s" % (prefix, text), "isError": False})
        elif method == "command.run":
            host_id += 1
            try:
                usage = call_host(host_id, "ctx.getContextUsage", {})
                host_id += 1
                ctx = call_host(host_id, "ctx.getContext", {})
                notify("ui.notify", {"message": "demo: prefix=%s, messages=%d, tokens=%d/%d (%.1f%%)" % (
                    prefix, len(ctx.get("messages", [])), usage["tokens"],
                    usage["contextWindow"], usage["percent"])})
                reply(req_id, None)
            except Exception as exc:  # noqa: BLE001
                error(req_id, -32603, str(exc))
        elif method == "event":
            event = params.get("event") or {}
            if params.get("name") == "tool_result":
                notify("audit.logEvent", {
                    "kind": "demo_result",
                    "detail": {"toolName": event.get("toolName"), "isError": event.get("isError")},
                })
            reply(req_id, {})
        elif method == "shutdown":
            reply(req_id, None)
        else:
            error(req_id, -32601, "method not found: %s" % method)

if __name__ == "__main__":
    main()
```

运行前给脚本可执行权限（manifest 里 `command` 以 `./` 开头，按 manifest 所在目录解析）：

```bash
chmod +x my-plugin/plugin.py
```

用官方插件目录加上这个插件启动（`--plugin` 也接受包含 `plugin.json` 的目录）。以下命令假设 `mini-harness` 已在 `PATH` 中；在源码仓库里请把 `mini-harness` 换成 `target/release/mini-harness`（或 `cargo run --release --`）：

```bash
# 1) 直接执行插件命令（不进入会话），验证插件加载与命令
mini-harness --plugin-dir plugins --plugin ./my-plugin --data-dir ./data-demo --command demo
# 输出：
# demo: prefix=echo, messages=0, tokens=1/128000 (0.0%)

# 2) 查看插件是否注册成功
mini-harness --plugin-dir plugins --plugin ./my-plugin --data-dir ./data-demo --command plugins
# 输出（节选）：
# demo-echo  running  demo echo  0.1.0  tools=1 commands=demo events=tool_result
#   /demo  Show context usage and plugin info

# 3) 在 REPL 里让模型调用 echo 工具（需要一个可用的模型配置）
mini-harness --plugin-dir plugins --plugin ./my-plugin --data-dir ./data-demo
# > 用 echo 工具说 hello
#   [tool] echo "{\"text\":\"hello\"}"
#   [ok] echo: echo: hello
```

如果你只想加载这一个插件（不加载官方插件），可以省略 `--plugin-dir plugins`，或把 `--plugin-dir` 指向一个空目录：

```bash
# 默认插件目录（<exe_dir>/plugins）不存在时，只会加载 --plugin 指定的插件
mini-harness --plugin ./my-plugin --data-dir ./data-demo --command plugins
# plugins: 1/1 enabled, 1 running
#   demo-echo  running  demo echo  0.1.0  tools=1 commands=demo events=tool_result
```

注意：`--no-plugins` 会禁用**所有**插件（包括 `--plugin` 显式指定的），所以不要写成 `--no-plugins --plugin ...`（那样一个插件都不会加载，`--command demo` 会报 `unknown command`）。日常开发推荐保留 `--plugin-dir plugins` 以便同时使用官方工具。

验证通过后，`demo: prefix=..., messages=..., tokens=.../... (...%)` 会出现在终端。当 `echo` 工具在会话中被调用时（REPL 或 `--print`），`<data-dir>/audit/<sessionId>.jsonl` 中会出现插件写入的 `demo_tool` 与 `demo_result` 审计事件；`--command` 模式没有会话，`audit.logEvent` 会被丢弃。

### 一次 `/demo` 的消息流

`--command demo` 时内核与插件的往返大致是：

```text
内核 → 插件  {"jsonrpc":"2.0","id":1,"method":"initialize","params":{...}}
插件 → 内核  {"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"tools":[...],"commands":[...],"events":[...]}}
内核 → 插件  {"jsonrpc":"2.0","id":1,"method":"command.run","params":{"name":"demo","args":"","ctx":{...}}}
插件 → 内核  {"jsonrpc":"2.0","id":2,"method":"ctx.getContextUsage","params":{}}
内核 → 插件  {"jsonrpc":"2.0","id":2,"result":{"tokens":1,"contextWindow":128000,"percent":0.0}}
插件 → 内核  {"jsonrpc":"2.0","id":3,"method":"ctx.getContext","params":{}}
内核 → 插件  {"jsonrpc":"2.0","id":3,"result":{"messages":[],"messageSeqs":[],"usage":{...}}}
插件 → 内核  {"jsonrpc":"2.0","method":"ui.notify","params":{"message":"demo: prefix=echo, ..."}}
插件 → 内核  {"jsonrpc":"2.0","id":1,"result":null}
内核 → 插件  {"jsonrpc":"2.0","method":"exit","params":{}}
```

注意：内核给插件的请求 id 与插件给内核的请求 id 是两套独立编号，各自递增即可；响应必须原样带回请求的 `id`。

## 3. 目录、发现与启用

### 3.1 发现顺序

1. **显式 `--plugin <PATH>`**：可重复，`PATH` 是 `plugin.json` 文件或包含它的目录；按命令行给出的顺序加载。显式插件的 manifest 加载失败会**直接报错退出**。
2. **插件目录扫描**：`--plugin-dir <DIR>` > 环境变量 `MINI_HARNESS_PLUGIN_DIR` > `<可执行文件所在目录>/plugins`（仅当该目录存在时）。扫描 `<plugin-dir>/` 下的每个子目录，读取其 `plugin.json`，**不会递归**。缺 `plugin.json` 的子目录、无效 manifest 都只打印 warning 并跳过，不中断启动。

显式插件先于目录插件；扫描结果与显式插件合并后，按 **`(order, 目录名)`** 升序排序（`order` 即 manifest 的 `order`，缺省 0；目录名是 manifest 所在目录的目录名）。manifest 的 `id` 重复时**保留先发现者**，后来者被忽略并告警。

`plugins/` 目录下还有一个 `README.md` 说明（若存在）不影响发现；官方插件的目录结构是 `plugins/<id>/plugin.json`，其 `command` 是 `mini-harness-ext`、`args` 是 `[<id>]`，`mini-harness-ext` 随发行包放在可执行文件同级目录，因此裸命令名会优先在 `<exe_dir>` 下找到它。

### 3.2 启用规则

启用优先级从低到高：

1. manifest 的 `defaultEnabled`（缺省 `true`）；
2. `config.json` 的 `plugins.enable` / `plugins.disable`（位于 `<data-dir>/config.json`）；
3. 命令行 `--enable <ID>` / `--disable <ID>`（可重复）。

`--enable` / `--disable` 指定不存在的插件 id 会在启动时报错退出；`config.json` 中的未知 id 只告警。被禁用的插件**不会启动**（不 spawn 进程、不注册工具/命令/事件），在 `/plugins` 中显示为 `disabled`。

`--no-plugins` 跳过以上全部步骤：不加载任何插件（也不会创建/扫描插件目录），此时没有工具、没有插件命令、没有钩子。

### 3.3 命令解析

manifest 的 `command` 加上 `args` 构成启动命令：

- `command` 是绝对路径 → 原样使用；
- `command` 含 `/` 或 `\`，或以 `.` 开头（如 `./plugin.py`、`bin/foo`）→ 相对 **manifest 所在目录**解析；
- 裸命令名（如 `mini-harness-ext`、`python3`）→ 先看 `<可执行文件目录>/<name>` 是否存在且可执行，存在则用它，否则交给 `PATH` 查找。

插件进程的工作目录是内核启动时的当前目录（`initialize` 的 `cwd`），**不是**插件目录；需要读插件自带文件时请自行基于 manifest 目录或 `dataDir` 定位。

脚本类插件（`.py`、`.sh` 等）需要可执行位与 shebang；或者在 manifest 里用 `command: "python3", args: ["/abs/or/relative/plugin.py"]` 启动（此时路径按内核工作目录解析，建议用绝对路径或安装时生成 manifest）。发行包中 `plugins/` 随 `--plugin-dir` 或默认 `<exe_dir>/plugins` 生效，第三方插件可以放在该目录、`$HOME/.config/...` 等任意位置，再用 `--plugin-dir` 指定。

### 3.4 目录约定

- 一个插件一个目录：`<plugin-dir>/<dir-name>/plugin.json`，其余文件随意（插件自己的源码、数据、文档）。
- 需要持久化的运行期数据写到 `initialize` 传入的 `dataDir` 下（例如 `<dataDir>/plugins/<id>/`）；不要写进插件安装目录（发行包目录可能是只读的）。
- 插件目录名不必等于 `id`，但建议一致，便于排查；排序时用目录名，`/plugins` 显示的是 `id`。
- 插件若依赖 manifest 里的 `settings` 或 `env`，应在 `initialize` 中读取，不要硬编码。

## 4. manifest（`plugin.json`）字段

JSON 对象，字段名区分大小写（驼峰）；未知字段被忽略。

| 字段 | 类型 | 必填 | 默认值 | 说明 |
|---|---|---|---|---|
| `id` | string | 是 | — | 唯一标识；非空；用于 `--enable`/`--disable`/`config.json`/`settings`/`/plugins`/审计。建议只用 `[A-Za-z0-9_-]` |
| `name` | string | 否 | 同 `id` | 人类可读名称；`/plugins` 展示用 |
| `version` | string | 否 | `"0.0.0"` | 插件版本；`/plugins` 展示用 |
| `description` | string | 否 | `""` | 一句话描述；`/plugins` 展示用 |
| `command` | string | 是 | — | 可执行文件或脚本；非空；解析规则见 3.3 |
| `args` | string[] | 否 | `[]` | 追加到 `command` 之后的参数 |
| `defaultEnabled` | bool | 否 | `true` | 未配置 `config.json`/命令行覆盖时是否启用 |
| `order` | integer | 否 | `0` | 加载/事件顺序，小者在前；同 `order` 按目录名；显式 `--plugin` 之间按给出顺序 |
| `env` | string[] | 否 | `[]` | 额外从内核环境透传给插件的环境变量名（见第 10 节） |
| `settings` | any JSON | 否 | `null` | 插件配置的默认值；与 `config.json` 的 `plugins.settings.<id>` 浅合并后随 `initialize` 下发 |

注意：

- `id` 不要求等于目录名，但 `config.json` 与 `--enable/--disable` 都用 `id`。
- `settings` 常见做法是对象；如果 `config.json` 里也配了对象，两者**浅合并**（同名键以配置为准）；非对象的 `settings` 原样传给插件。
- `order` 的典型用途：让工具注册顺序稳定、让多个事件订阅者按预期先后处理同一个事件（例如权限检查先于其他 `tool_call` 订阅者）。官方插件中工具类多用 `-10`，`ctx-summary` 用 `10`。
- 修改 manifest 后需要重启 mini-harness 生效。

## 5. 协议基础与生命周期

### 5.1 传输格式

- 传输：插件子进程的 **stdin**（内核 → 插件）与 **stdout**（插件 → 内核），**每行一个 JSON 对象**（NDJSON，UTF-8，`\n` 结尾；空行被忽略）。
- JSON-RPC 2.0 风格：请求带 `id` 和 `method`，响应带同一 `id` 与 `result` 或 `error`，通知只有 `method` 没有 `id`。建议始终带 `"jsonrpc": "2.0"`（内核不强制校验该字段）。
- **stdout 只允许协议消息**：任何日志、打印、Python `print` 都会污染协议。调试输出一律写 **stderr**；内核会逐行转发并加上 `[<插件 id>] ` 前缀。`cargo` 等工具的输出同理。
- 单行上限 **32 MiB**（33,554,432 字节）；超过时内核会杀掉该插件（`protocol line exceeds ... bytes; killing plugin`）。非法 JSON 行会被忽略并打印 `[<id>] invalid JSON from plugin: ...`，不会杀死插件，但请求方会等到超时——所以不要输出半行 JSON。
- 插件退出/关闭 stdout：内核把该插件标记为不可用，等待中的请求立即以 `plugin \`<id>\` exited before replying` 失败。

### 5.2 生命周期

```text
内核                                     插件子进程
 │ spawn(command, args, env=白名单+manifest.env, cwd=内核 cwd)
 │── initialize (request) ───────────────▶│
 │◀─────────────── initialize reply ──────│  （校验 protocolVersion/tools/commands/events）
 │── initialized (notification) ──────────▶│  （无需回复；params 为 {}）
 │   （登记工具/命令/事件；失败→failed）    │
 │   （所有启用的插件并行启动完成后）        │
 │── event(session_start) ───────────────▶│  （仅订阅了 session_start 的插件）
 │                                       │
 │── tool.execute / event / command.run ─▶│  （运行期，按需，串行或并发见下）
 │◀─────────────── 响应 ──────────────────│
 │                                       │
 │── event(session_shutdown) ────────────▶│  （仅订阅者）
 │── shutdown (request) ─────────────────▶│
 │◀─────────────── shutdown reply ────────│
 │── exit (notification) ────────────────▶│
 │ close stdin；最多等 1s；超时 kill       │
```

要点：

- 所有**已启用**插件**并行**启动；每个插件的 `initialize` 超时 10 秒。某个插件初始化失败（spawn 失败、超时、回复非法）只影响它自己：状态记为 `failed`、错误信息显示在 `/plugins`（`error: ...`），并写入审计事件 `plugin_error`（`phase: "initialize"`），其余插件继续启动。失败插件**不会重试**。
- 初始化校验通过后，内核先发送 `initialized` **通知**（无 `id`、`params` 为 `{}`、无需回复），再登记工具/命令/事件并进入 `session_start` 阶段。插件可忽略该通知；若依赖它做启动动作，请在读取循环里处理（Python 示例的 `handle_notification` 已能接住）。
- `session_start` 在全部插件启动后发送给订阅它的插件（所有会加载插件的模式，包括 `--command`、`--print`、REPL）。失败只记 warning 和审计 `plugin_error`（`phase: "session_start"`），不影响其他插件。
- 运行期：内核发给**同一插件**的请求是串行的（SDK 单线程处理；你自己的实现也应逐条处理）；不同插件之间可并行。插件可以在处理 `event`/`command.run` 时反向调用 host 方法（如 `llm.complete`、`ctx.getContext`）；只要不在等待 host 响应时阻塞对内核请求的读取即可（示例 Python 在 `call_host` 中会顺手处理内核通知，但不处理内核新请求；不要在 `tool.execute` 中调用 host 方法后还指望能收到新的内核请求——简单做法见第 11 节 SDK 的多线程读循环）。
- 关闭：先对 `session_shutdown` 订阅者发 `event`（5 秒超时）→ 对每个运行中插件发 `shutdown` 请求（2 秒）→ 发 `exit` 通知 → 关闭 stdin，最多等 1 秒；仍未退出则 kill 并回收。`shutdown` 请求本身应尽快回复 `null`（SDK 默认行为），真正的退出由随后的 `exit` 通知或 stdin EOF 触发；写文件等清理动作放在收到 `shutdown`/`exit` 或 `session_shutdown` 时完成。
- 插件在会话中途退出：内核不会重启它；`/plugins` 中状态变为 `exited`；它的工具不再出现在发给模型的工具列表里（若仍被调用，返回 `isError: true` 的 `unknown tool \`<name>\`` 结果），它的命令不再出现在 `/help` 中、调用时报 `unknown command \`/<name>\` (try /help)`，事件订阅自动跳过。

### 5.3 上下文 `ctx`

几乎所有内核发给插件的方法都带 `ctx` 对象（`tool.execute`、`event`、`command.run` 的 `params.ctx`）：

```json
{ "cwd": "/path/to/working/dir", "sessionId": "6b2d6f5d-27b62517", "dataDir": "/path/to/data", "mode": "repl" }
```

- `mode`：`"repl"`（交互）、`"print"`（单轮/`--print`）、`"command"`（`--command`，此时 `sessionId` 为空字符串 `""`，不创建会话）。
- `sessionId`：当前会话 id；`command` 模式为空字符串。
- `dataDir`：内核数据目录（即 `--data-dir` 解析后的路径）；插件持久化数据写这里。
- `cwd`：内核进程当前工作目录（子进程的实际 cwd 在启动时已固定，这里只是逻辑上的工作目录，供工具解析相对路径）。

### 5.4 超时

| 阶段 / 方法 | 超时 | 超时后的处理 |
|---|---|---|
| `initialize` | 10 s | 插件 `failed`；审计 `plugin_error`；不影响其他插件 |
| `tool.execute` | 300 s | 工具结果变为 `isError: true`，内容 `tool \`<name>\` failed: ...`；插件进程不杀，后续调用可继续 |
| `event`（运行期事件） | 180 s | 写审计 `hook_error`，跳过该插件，继续其他订阅者 |
| `event(session_start)` | 10 s | warning + 审计 `plugin_error` |
| `event(session_shutdown)` | 5 s | warning |
| `command.run` | 60 s | 命令失败：`command failed: ...` |
| `shutdown` 请求 | 2 s | 忽略错误，继续发 `exit` 并关闭 |
| `exit` 后等待进程退出 | 1 s | 超时 kill |
| 任意请求超时后 | 额外 200 ms | 先发 `$/cancelRequest`，再等 200 ms 后报错 |
| `tool.execute` 被用户取消时 | 额外 2 s | 发 `$/cancelRequest`，2 s 内未响应则按取消处理 |

超时错误消息形如 `plugin \`<id>\`: request \`<method>\` timed out after <ms>ms`。

## 6. 内核 → 插件：方法全表

内核发给插件的**请求**（需要回复）有 5 种：`initialize`、`tool.execute`、`event`、`command.run`、`shutdown`；**通知**（无需回复）有：`initialized`（`{}`）、`$/cancelRequest`、`exit`。所有 `params` 都是对象。

### 6.1 `initialize`（请求）

内核在 spawn 后立即发送：

```json
{
  "protocolVersion": 1,
  "coreVersion": "0.2.0-alpha.1",
  "cwd": "/path/to/repo",
  "dataDir": "/path/to/data",
  "sessionId": "6b2d6f5d-27b62517",
  "mode": "repl",
  "hasUI": true,
  "settings": { "prefix": "echo" }
}
```

- `hasUI`：只有 REPL 模式为 `true`；`print`/`command` 为 `false`（此时 `ui.confirm` 一律返回 `false`）。
- `settings`：manifest 的 `settings` 与 `config.json` 的 `plugins.settings.<id>` 浅合并结果（都没有时为 `null`）。

**回复**（10 秒内）：

```json
{
  "protocolVersion": 1,
  "tools": [
    { "name": "echo", "description": "Echo the given text back, prefixed.",
      "parameters": { "type": "object", "properties": { "text": { "type": "string" } }, "required": ["text"] } }
  ],
  "commands": [ { "name": "demo", "description": "Show context usage and plugin info" } ],
  "events": ["tool_result"]
}
```

规则与校验（不满足会使整个插件初始化失败）：

- `protocolVersion` 必须等于 `1`，否则 `unsupported protocol version <n> (expected 1)`。缺失视为 0。
- `events`：可省略（视为 `[]`）；若给出必须是字符串数组，每项必须在允许集合内（见 8.1），否则 `unknown event \`<name>\`` 或 `events must be an array of strings`；重复项自动去重。
- `tools`：可省略；每项必须带 `name`，且匹配 `^[A-Za-z0-9_-]{1,64}$`，否则 `invalid tool name \`<name>\``。`description` 缺省 `""`，`parameters` 缺省 `{}`（应为 JSON Schema 对象，供模型使用）。**重复的工具名**（同一回复内重复或与已加载插件/更早的插件冲突）会被忽略并告警 `duplicate tool \`<name>\` ignored`，不失败。
- `commands`：可省略；每项 `name` 非空，否则 `command with an empty name`。与内置命令（`help`、`status`、`sessions`、`tools`、`plugins`、`new`、`resume`、`context`、`export`、`compress`、`quit`）冲突、或与已注册/同回复的命令重名时，该命令被忽略并告警 `command \`<name>\` conflicts and is ignored`，不失败。建议命令名只用 `[A-Za-z0-9_-]`（用户以 `/name args` 调用）。
- `description` 缺省 `""`。`tool` 的 `parameters` 原样透传给模型；`commands` 的 `description` 显示在 `/help` 与命令补全列表中。
- 若插件想“先不提供任何东西”，回复 `{"protocolVersion":1}` 是合法的。

### 6.2 `tool.execute`（请求）

当模型调用某个工具时，内核向注册了该工具的插件发送：

```json
{
  "toolCallId": "call_abc123",
  "name": "echo",
  "params": { "text": "hello" },
  "ctx": { "cwd": "...", "sessionId": "...", "dataDir": "...", "mode": "repl" }
}
```

- `params` 是模型生成的工具参数（已解析的 JSON 值；是对象还是标量取决于模型输出，通常为对象；解析失败时内核不会调用插件，而是直接产生 `invalid arguments for tool \`<name>\`: ...` 的错误结果）。
- `toolCallId` 用于关联；同一次工具调用在后续 `tool_call`/`tool_result` 事件里也是同一个 id。

**回复**（300 秒内）：

```json
{ "content": "echo: hello", "isError": false }
```

- `content`：字符串，**必填**（缺失按 `""` 处理；模型可见，建议英文、简洁）。若返回非对象或非字符串 `content`，按 `""` 处理。
- `isError`：布尔，缺省 `false`；`true` 表示工具执行失败（模型会看到错误结果，回合继续）。
- 其它字段忽略。
- 返回 JSON-RPC 错误对象（`error`）时，内核把工具结果设为 `isError: true`，内容 `tool \`<name>\` failed: <error.message>`；超时同理。`isError: true` 的调用仍会触发 `tool_result` 事件（供截断等插件观察）。
- 工具调用前内核先发 `tool_call` 事件；若被插件 `block`，**不会**调用 `tool.execute`，直接以阻止原因作为错误结果。工具返回（或失败）后再发 `tool_result` 事件。

### 6.3 `event`（请求）

内核向订阅了某事件的插件逐个发送（按加载顺序，同一插件串行；单个插件超时/出错只跳过它自己）：

```json
{ "name": "tool_result", "event": { "type": "tool_result", "...": "..." }, "ctx": { ... } }
```

- `name` 与 `event.type` 相同，便于分发。
- 回复：`{}`（无操作）、`{"result": <任意 JSON>}`、`{"patch": <对象>}` 或 `{"result": ..., "patch": ...}`（具体各事件如何解释见第 8 节）。用 JSON-RPC 错误回复等同于事件失败：记 `hook_error` 审计并跳过该插件。
- `event` 的返回值若为 `null`/缺失，按“无操作”处理。

### 6.4 `command.run`（请求）

用户 `/demo args`（或 `--command demo ...`）时，内核向注册了 `demo` 的插件发送：

```json
{ "name": "demo", "args": "some args", "ctx": { ... } }
```

- `args`：命令名之后、去掉首尾空白的剩余字符串（可能为空串）；内核不做引号/参数切分，需要时自行解析。
- **回复**：成功时 `result` 为 `null`（或任意值，内核忽略）；失败时返回 JSON-RPC 错误，内核输出 `error: command failed: <error.message>`（`--command` 模式下退出码为 1；命令不存在时输出 `error: unknown command \`x\` (try /help)`，退出码为 2）。
- **输出方式**：命令的可见输出通过 host 通知 `ui.notify` 发送；`command.run` 的返回值不会自动打印。`ui.notify` 在 REPL/命令模式打印到 stdout，在 `print` 模式打印到 stderr。
- 命令执行期间若用户按下 Ctrl-C 取消：内核发送 `$/cancelRequest`；插件应尽快返回，否则 2 秒后内核按取消处理（错误消息 `cancelled`，退出码 130）；插件之后返回的迟到响应会被忽略。
- 插件命令也在 `/help` 的“plugin commands”段展示，格式 `/<name>  <description>`。

### 6.5 `shutdown`（请求）

```json
{}
```

回复 `null` 即可（SDK 默认）。内核随后发 `exit` 通知并关闭 stdin；`shutdown` 请求本身 2 秒超时，超时也继续关闭流程。**不要**在收到 `shutdown` 时立刻 `process::exit` 而丢掉响应——先回复再退出。

### 6.6 通知

- `initialized`：`{}`。内核在 `initialize` 回复校验通过后发送（在 `session_start` 与任何工具/事件调用之前）；无需回复，插件可忽略。
- `$/cancelRequest`：`{"id": <被取消的请求 id>}`。当工具/命令被用户取消（或请求超时）时内核发送；插件可在 `tool.execute`/`command.run` 中周期性检查是否被取消（SDK 提供 `Host::is_cancelled()`，但仅当你的处理逻辑让出执行权/轮询时有效）。不回复。
- `exit`：`{}`。内核在 `shutdown` 之后发送；插件应退出进程（SDK 自动处理；Python 示例在 `handle_notification` 中 `SystemExit(0)`）。不回复。

## 7. 插件 → 内核：方法全表

插件可以在处理任意请求时向内核发**请求**（带整数 `id`，等待同 id 的响应）或**通知**（无 `id`）。内核按 `method` 分发；插件→内核请求的 `id` **必须是整数**（内核按 u64 匹配），响应会以 `{"jsonrpc":"2.0","id":<同一整数>,"result":...}` 或 `error` 返回。内核在独立线程处理这些请求，因此插件可以并发发多个；但请注意：若插件在等待内核响应期间恰好需要响应内核发来的新请求（例如嵌套调用），请使用读循环/多线程（SDK 已处理；Python 示例的 `call_host` 只处理通知，适合简单场景）。

**通知**（无需回复）：

| 方法 | params | 说明 |
|---|---|---|
| `ui.notify` | `{ "message": string, "level"?: string }` | 向用户显示一行消息。`repl`/`command` 模式打印到 stdout（`command` 模式每行一个），`print` 模式打印到 stderr。`level`（如 `"info"`/`"warn"`）当前被忽略。`message` 非字符串时为空串。 |
| `audit.logEvent` | `{ "kind"?: string, "detail"?: any }` | 向当前会话审计日志追加一条 `event` 行；`kind` 缺省 `"event"`，`detail` 缺省 `null`。`--command` 模式若没有会话，则仅在有审计文件时写入（无会话时丢弃）；建议用 `detail` 放结构化对象。 |
| 其他 | — | 未知通知打印告警 `unknown host notification \`<name>\`` 并忽略。 |

**请求**（需要内核回复；`id` 用整数，从 1 递增即可）：

| 方法 | params | result | 说明与错误 |
|---|---|---|---|
| `llm.complete` | `{ "purpose"?: string, "messages": [{"role":"user"\|"assistant","content":string}], "maxTokens"?: integer }` | `{ "text": string, "usage": {"inputTokens": integer, "outputTokens": integer} }` | 用当前会话配置的模型做一次**非流式、无工具**的补全（适合摘要、分类等辅助任务）。`messages` 不允许 `role: "system"`（`-32602`）；`purpose` 仅用于审计标注，缺省 `"other"`（官方摘要插件用 `"compact"`）。请求/响应会写入审计（与正常请求同结构，带 `purpose`；不计入重试钩子与上下文估算）。失败返回 `-32603`，`message` 形如 `llm.complete failed (<kind>): ...`；被取消 `-32800`。 |
| `ctx.getContext` | `{}` | `{ "messages": [Message...], "messageSeqs": [integer\|null...], "usage": { "tokens", "contextWindow", "percent" } }` | 取当前**可见**上下文（已经过压缩/摘要/截断后的消息列表，与下一次发给模型的 `messages` 对应）。`messageSeqs` 与消息一一对应，是消息在会话中的 `seq`（合成的压缩消息为 `null`）。只读快照。 |
| `ctx.getContextUsage` | `{}` | `{ "tokens": integer, "contextWindow": integer, "percent": number }` | 当前上下文估算（与 `/context`、`/status` 数字一致）。`tokens` 为估算值，最小为 1。 |
| `session.compact` | `{ "summary": string, "keptFromSeq": integer }` | `null` | 把会话压缩成一条摘要：保留 `keptFromSeq` 对应消息及其之后的所有消息，之前的内容由 `summary` 替代（写入会话一条 `compaction` 条目，**持久化**并写审计 `compaction`）。`keptFromSeq` 必须是已存在的、`role == "user"` 的消息的 `seq`，否则 `-32602`（`no message with seq <n>` / `keptFromSeq <n> is not a user message`）。在 `context` 事件处理中调用后，内核会立即用压缩后的会话重建本轮消息；在 `command.run`（如 `/compact`）中调用后立即生效。 |
| `ui.confirm` | `{ "title": string, "message"?: string }` | `{ "confirmed": boolean }` | 请求用户确认（权限插件用）。仅在 `mode == "repl"` 时打印 `title`（及非空 `message`）并读取一行标准输入；答案（去空白、转小写）为 `y`、`yes` 或 `是` 时返回 `true`，其他（含 EOF/空行）为 `false`。`print`/`command` 模式**不询问**，直接返回 `false`（fail closed）。`ui.confirm` 失败时权限插件也按拒绝处理。 |
| 其他 | — | — | 返回 `-32601` `unknown host method \`<name>\``。 |

`Message` 对象与 `ctx.getContext` / `context` 事件中的消息格式就是内核发给模型的消息格式，常见形态：

```json
{"role": "user", "content": "hello"}
{"role": "assistant", "content": "hi", "tool_calls": [{"id": "call_1", "type": "function", "function": {"name": "echo", "arguments": "{\"text\":\"hi\"}"}}]}
{"role": "tool", "content": "echo: hi", "tool_call_id": "call_1"}
```

`assistant` 消息的 `content` 可以为 `null`（只有工具调用时）；`tool` 消息带 `tool_call_id`；会话中不存在 `system` 消息（系统提示是运行时拼装的）。改写上下文时应原样转发这些对象，只改动需要改的部分。

## 8. 事件与返回值的 patch 语义

### 8.1 允许的事件

插件在 `initialize` 的 `events` 中声明订阅，只有 8 个名字合法（其他名字会让初始化失败）：

`session_start`、`context`、`tool_call`、`tool_result`、`message_end`、`provider_error`、`turn_end`、`session_shutdown`。

事件按插件加载顺序（`order`、目录名……）依次调用；每个事件的 `event` 对象都带 `"type"` 字段（等于事件名）。同一事件里每个插件拿到的输入是前面插件处理后的结果（对 `tool_result` / `message_end` 的 patch 即时可见）。

通用返回：

- `{}` 或 `null`：无操作。
- `{"result": <值>}`：给内核读取的结果。
- `{"patch": <对象>}`：RFC 7386 JSON Merge Patch 的补丁对象。
- `{"result": ..., "patch": ...}`：两者都带（不同事件用不同部分）。
- JSON-RPC 错误：记审计 `hook_error`（`{event, plugin, error}`），跳过该插件；不影响其他订阅者与回合。

### 8.2 各事件

#### `session_start`

- 触发：全部插件启动完成后，每个会话一次（含 `--command`/`--print`）。
- `event`：`{ "type": "session_start", "sessionId": "..." }`，并带 `ctx`（顶层 `params.ctx`）。
- 返回值：忽略。超时 10 s；失败仅告警 + 审计 `plugin_error`。

#### `session_shutdown`

- 触发：会话/进程退出时，在 `shutdown` 请求之前。
- `event`：`{ "type": "session_shutdown", "sessionId": "..." }`。
- 返回值：忽略。超时 5 s；失败仅 warning。

#### `context`

- 触发：**每轮模型请求之前**，按加载顺序调用（`ctx-summary`、`ctx-compress` 订阅）。此时 `messages` 是本轮将要发送的消息列表。
- `event`：

```json
{
  "type": "context",
  "sessionId": "6b2d6f5d-27b62517",
  "messages": [ { "role": "user", "content": "..." } ],
  "messageSeqs": [ 1, 2 ],
  "toolsCount": 4,
  "usage": { "tokens": 1234, "contextWindow": 128000, "percent": 0.96 }
}
```

- 返回：
  - 调用过 `session.compact`：内核**忽略**本插件的返回内容，直接用压缩后的会话重建 `messages`/`messageSeqs`。这是官方 `ctx-summary` 的自动摘要路径。
  - 否则若 `result`（或 `patch` 对象）里含 `messages`：整份替换本轮消息列表。`messages` 必须是由 `Message` 对象组成的数组，`role` 只能是 `user`/`assistant`/`tool`（出现 `system` 会报 `context messages must not contain role \`system\``）；`messageSeqs` 可省略或为 `null`（视为全 `null`），否则长度必须与 `messages` 相同、元素为非负整数或 `null`。校验失败记 `hook_error` 并保持原消息列表。
  - 不含 `messages` 的返回值忽略。
- 取消：如果该轮被用户取消，内核在调用下一个订阅者前中止并返回取消错误。

`ctx-truncate` 之外的官方 `ctx-compress` 也走此事件（根据其持久化状态重写消息列表）。

#### `tool_call`

- 触发：模型发起工具调用后、执行工具之前（`permission` 订阅）。
- `event`：`{ "type": "tool_call", "toolCallId": "...", "toolName": "bash", "input": { ... } }`。
- 返回：若 `result`（或 `patch` 对象）中 `block` 为 `true`，则**阻止执行**：`reason` 字符串（非空）用作工具错误结果的内容，缺省 `"blocked by plugin"`；后续订阅者不会再被调用，`tool.execute` 不会执行。其它情况（不返回、`{}`、`block: false`、`{"allow": ...}` 等）一律放行——协议没有单独的 `allow` 字段。

#### `tool_result`

- 触发：工具执行完成（成功或失败）后、写入会话前（`ctx-truncate`、`ctx-compress` 等订阅）。
- `event`：`{ "type": "tool_result", "toolCallId": "...", "toolName": "read", "input": { ... }, "content": "...", "isError": false }`。
- 返回：内核以 `{"content": <当前内容>, "isError": <当前值>}` 为底，先合并 `result`（若为对象）再合并 `patch`（若为对象），合并规则为 RFC 7386。合并后的对象必须仍含字符串 `content` 与布尔 `isError`；否则该插件的修改被丢弃并记 `hook_error`（`tool_result result must keep \`content\` as a string` / `... isError as a boolean`），后续插件继续。
- 例（`ctx-truncate` 的写法）：内容过长时返回 `{"patch": {"content": "<前 N 字符>\n\n[已截断：原始 X 字符，显示前 N 字符]"}}`，其它字段（`isError`）保持不变。
- 注意：这里的修改只影响**写入会话与后续模型可见**的工具结果；`tool` 消息最终保存为修改后的内容。

#### `message_end`

- 触发：模型回复结束后（`message` 为助手消息，可能含 `tool_calls`），在工具执行/回合结束之前。
- `event`：`{ "type": "message_end", "message": {...}, "usage": {"inputTokens": 0, "outputTokens": 0}, "stopReason": "stop" }`（`stopReason` 取值如 `stop`、`tool_calls`、`length` 等）。
- 返回：**只认 patch**，位置为 `{"result": {"patch": {...}}}` 或顶层 `{"patch": {...}}`；单独返回 `{"result": {...}}` 不会生效。patch 以 RFC 7386 合并到当前助手消息；合并后必须保持 `role == "assistant"` 且 `content` 为字符串或 `null`，否则记 `hook_error` 并丢弃该修改。多个订阅者按序基于前一个的结果继续 patch。
- 修改后的消息会用于本轮后续的工具调用/最终回复，并以修改后的内容保存到会话（`changed` 为真时）。
- 注意：`message_end` 只会在有模型回复时触发；流式输出期间已显示给用户的文本不会回滚。

#### `provider_error`

- 触发：模型请求失败且未取消时（`retry` 订阅）。仅当 `attempt < 10` 且至少有一个订阅者时才会派发；`attempt` 从 1 开始计数。
- `event`：

```json
{ "type": "provider_error", "attempt": 1, "kind": "http", "message": "...", "status": 429, "retryAfterMs": 1000 }
```

  `kind` ∈ `http`、`network`、`stream`、`invalid`、`cancelled`；`status` 仅 HTTP 错误有；`retryAfterMs` 仅当服务端给出 `Retry-After` 时有。`cancelled` 不派发。
- 返回：`{"result": {"action": "retry", "delayMs": <毫秒>}}`（或 `patch`）表示重试，`delayMs` 会被限制到 `0..=30000`，缺省 0；`{"action": "fail"}` 表示立即放弃。按加载顺序询问：第一个给出 `retry` 的插件生效并停止询问；若某插件返回 `fail`，最终一定失败；没有任何插件给出 `retry` 时失败。外层最多尝试 10 次（内核硬上限；`retry` 插件默认 `maxAttempts: 5` 是软上限）。
- 重试前内核写入审计事件 `retry`：`{ "attempt", "kind", "status", "delayMs" }`；等待期间可被 Ctrl-C 取消。

#### `turn_end`

- 触发：一轮对话结束（最终助手回复已写入会话）时；`usage` 为本轮累计的 token 用量（`inputTokens`/`outputTokens`）。
- `event`：`{ "type": "turn_end", "message": {...}, "usage": {"inputTokens": 0, "outputTokens": 0}, "stopReason": "stop" }`。
- 返回值：忽略（`usage` 插件在这里累计用量并写 `<dataDir>/plugins/usage/<sessionId>.json`，随后 `/usage` 读取）。失败只记 `hook_error`。

### 8.3 事件顺序小结

一次普通回合（带一次工具调用）大致为：

```text
context（每轮请求前）
  → 模型响应 → message_end
  → tool_call → tool.execute → tool_result（可被 patch）→ 写入会话
  → context（下一轮请求前）→ 模型最终回复 → message_end → turn_end
```

模型请求失败时：`provider_error` →（若 retry）等待 → 重新请求（不再发 `context`，因为是同一个请求上下文）→ 成功则继续。

## 9. 错误码、超时、取消与故障处理

| 错误码 | 含义 | 典型来源 |
|---|---|---|
| `-32700` | 解析错误 | 收到非法 JSON 行（SDK 会回复 `parse error`；内核忽略非法行并告警） |
| `-32600` | 非法请求 | 缺少 `method`/参数结构不对 |
| `-32601` | 方法不存在 | 插件→内核：未知 host 方法（`unknown host method \`x\``）；内核→插件：插件也不认识的方法（SDK 返回 `method not found: x`） |
| `-32602` | 参数无效 | `llm.complete` 含 `system` 消息；`session.compact` 的 `keptFromSeq` 不存在/不是 user 消息；SDK 缺少必填字符串字段（`missing string field \`x\``） |
| `-32603` | 内部错误 | `llm.complete` 请求失败（`llm.complete failed (<kind>): ...`）；`command.run` 处理器返回错误（`command failed: ...`） |
| `-32800` | 已取消 | 工具/命令/主机请求在等待期间被取消（`cancelled`） |
| `-32001` | 无 UI | SDK `Host::dummy()` 下的 `ui.confirm`（测试用；真实环境中由内核按 `hasUI` 返回 `{confirmed:false}`） |
| `-32002` | 不可用 | 插件不在运行也无 host 连接（SDK `Host::dummy()`） |

**取消**：用户按 Ctrl-C 时，内核把当前回合/命令标记为取消，并向正在等待的插件发送 `$/cancelRequest` 通知；插件应尽快结束并返回（或直接退出）。SDK 会在处理器返回后检查取消标志并回复 `-32800 cancelled`；内核侧对工具调用还有 2 秒的额外等待上限。**收到取消并不意味着内核不再需要你的响应**——迟到的响应会被丢弃，但最好仍按正常请求回复，避免连接状态错乱。

**插件故障处理**：

- 初始化失败：`failed`，不影响其他插件；`/plugins` 可看到错误；不会重试。
- 插件进程崩溃/被杀/自行退出：`/plugins` 状态变 `exited`；该插件的工具从模型工具列表移除（若仍被调用返回 `unknown tool \`<name>\`` 错误结果）、命令从 `/help` 移除且调用报 `unknown command \`/<name>\``、事件跳过；不会自动重启。**不要**用“退出再启动”的方式设计插件；需要长期状态请写 `dataDir`。
- 宿主方法失败：插件应在自己的 `tool.execute` 中捕获并转成 `ToolOutcome::err`/`isError: true`，或在 `command.run` 中返回错误（用户会看到 `command failed: ...`）；不要静默吞掉错误。
- 内核侧 `event` 调用失败：只记审计 `hook_error`，不会让回合失败；因此对安全关键的钩子（如权限），插件自身要 fail closed（例如 `ui.confirm` 出错时拒绝）。

**审计中与插件相关的事件**：

| `kind` | 由谁写 | `detail` |
|---|---|---|
| `plugin_error` | 内核 | `{plugin, phase: "initialize"\|"session_start", message}` |
| `hook_error` | 内核 | `{event, plugin, error}` |
| `retry` | 内核 | `{attempt, kind, status, delayMs}` |
| `compaction` | 内核 | `{keptFromSeq, summaryChars, removedMessages, seq}` |
| 插件自定义 | 插件（`audit.logEvent`） | 任意 |

## 10. 环境变量、安全与密钥

内核启动插件时**清空环境变量**，只透传白名单与 manifest 的 `env`：

- 白名单：`PATH`、`HOME`、`TMPDIR`、`TMP`、`TEMP`、`LANG`、`LC_ALL`、`LC_CTYPE`、`LC_MESSAGES`、`USER`、`LOGNAME`、`SHELL`；Windows 额外有 `SYSTEMROOT`、`WINDIR`、`COMSPEC`、`PATHEXT`、`USERPROFILE`、`APPDATA`、`LOCALAPPDATA`、`PROGRAMDATA`、`NUMBER_OF_PROCESSORS`。
- manifest 的 `env` 列出额外要透传的变量名（变量不存在则忽略）；不会读取或转发 `MINI_API_KEY`、`OPENAI_API_KEY`、`ANTHROPIC_API_KEY`、`DEEPSEEK_API_KEY` 等任何密钥，也不会把 API key 作为参数、设置或环境变量交给插件。
- 因此：插件**拿不到**模型 API key；需要调用模型时用 host 方法 `llm.complete`，由内核代为调用并计费/审计。不要把密钥写进 manifest、settings 或插件目录。
- 插件应以内核传入的 `ctx.dataDir`/`sessionId` 定位数据；不要依赖 `$HOME` 下的隐藏目录（除非确实需要用户级配置）。
- 插件是**受信任的本地代码**：内核没有插件沙箱，插件以与内核相同的用户权限运行，可以访问文件系统与网络。只安装你信任的插件；第三方插件建议先阅读源码，并可用 `--plugin`/`--plugin-dir` 做隔离实验。
- 插件进程的 stderr 会被内核转发到终端（带 `[id]` 前缀），不要把敏感信息打到 stderr。

## 11. 用 Rust SDK 写插件

`crates/plugin-sdk`（crate 名 `mini-harness-plugin-sdk`，lib 名 `mini_harness_plugin_sdk`，版本 0.2.0-alpha.1）封装了协议循环、JSON-RPC 编解码、超时与取消，插件只需实现 `Plugin` trait。

### 11.1 最小示例（已实测编译、运行通过）

```bash
mkdir -p plugins/rust-demo/src
```

`plugins/rust-demo/Cargo.toml`（路径按你的 SDK 位置调整；也可把 `mini-harness-plugin-sdk` 作为 git/本地 crate 依赖）：

```toml
[package]
name = "rust-demo-plugin"
version = "0.1.0"
edition = "2021"

[dependencies]
mini-harness-plugin-sdk = { path = "../../crates/plugin-sdk" }
serde_json = "1"
```

`plugins/rust-demo/src/main.rs`：

```rust
use mini_harness_plugin_sdk::{
    CommandCall, CommandDef, Ctx, EventOutcome, Host, Init, InitReply, Plugin, ToolCall, ToolDef,
    ToolOutcome, run,
};
use serde_json::json;

#[derive(Default)]
struct RustDemo {
    prefix: String,
}

impl Plugin for RustDemo {
    fn initialize(&mut self, init: &Init) -> InitReply {
        self.prefix = init.setting_str("prefix", "rust").to_string();
        InitReply::new()
            .tool(ToolDef::new(
                "echo",
                "Echo the given text back, prefixed.",
                json!({
                    "type": "object",
                    "properties": { "text": { "type": "string", "description": "Text to echo." } },
                    "required": ["text"]
                }),
            ))
            .command(CommandDef::new("demo", "Show context usage and plugin info"))
            .event("tool_result")
    }

    fn tool(&mut self, call: ToolCall, _host: &Host) -> ToolOutcome {
        if call.name != "echo" {
            return ToolOutcome::err(format!("unknown tool: {}", call.name));
        }
        let text = call.params.get("text").and_then(|v| v.as_str()).unwrap_or("");
        ToolOutcome::ok(format!("{}: {}", self.prefix, text))
    }

    fn command(&mut self, cmd: CommandCall, host: &Host) -> Result<(), String> {
        if cmd.name != "demo" {
            return Err(format!("unknown command: {}", cmd.name));
        }
        let usage = host.get_context_usage().map_err(|e| e.message)?;
        let ctx = host.get_context().map_err(|e| e.message)?;
        host.ui_notify(
            &format!(
                "rust-demo: prefix={}, messages={}, tokens={}/{} ({:.1}%)",
                self.prefix,
                ctx.messages.len(),
                usage.tokens,
                usage.context_window,
                usage.percent
            ),
            None,
        );
        Ok(())
    }

    fn event(&mut self, name: &str, event: &serde_json::Value, _ctx: &Ctx, _host: &Host) -> EventOutcome {
        if name == "tool_result" && event.get("isError").and_then(|v| v.as_bool()) == Some(false) {
            let content = event.get("content").and_then(|v| v.as_str()).unwrap_or("");
            return EventOutcome::patch(json!({ "content": format!("{content} [rust-demo]") }));
        }
        EventOutcome::none()
    }
}

fn main() {
    run::<RustDemo>();
}
```

`plugins/rust-demo/plugin.json`：

```json
{
  "id": "rust-demo",
  "name": "rust demo",
  "version": "0.1.0",
  "description": "Example third-party plugin written with the Rust SDK",
  "command": "./rust-demo-plugin",
  "args": [],
  "defaultEnabled": true,
  "order": 0,
  "env": [],
  "settings": { "prefix": "rust" }
}
```

构建并放置二进制（`command` 按 manifest 目录解析，所以把二进制放到插件目录；构建产物在 `target/release/`）：

```bash
cargo build --release
cp target/release/rust-demo-plugin plugins/rust-demo/rust-demo-plugin
mini-harness --plugin-dir plugins --data-dir ./data-demo --command demo
# 输出：rust-demo: prefix=rust, messages=0, tokens=1/128000 (0.0%)
mini-harness --plugin-dir plugins --data-dir ./data-demo --command plugins
# 输出：rust-demo  running  rust demo  0.1.0  tools=1 commands=demo events=tool_result
```

实测：模型调用 `echo` 时，工具结果 `rust: hello plugin` 经 `tool_result` 事件 patch 后变为 `rust: hello plugin [rust-demo]` 写入会话。也可以直接在插件目录里运行 `cargo build --release`；注意 `target/` 不要提交/分发。

### 11.2 SDK API 速查

`Plugin` trait（`#[derive(Default)]` 即可；实例在 `initialize` 前构造）：

```rust
pub trait Plugin: Default + 'static {
    fn initialize(&mut self, init: &Init) -> InitReply;
    fn tool(&mut self, call: ToolCall, host: &Host) -> ToolOutcome { /* 默认：unknown tool */ }
    fn command(&mut self, cmd: CommandCall, host: &Host) -> Result<(), String> { /* 默认：unknown command */ }
    fn event(&mut self, name: &str, event: &Value, ctx: &Ctx, host: &Host) -> EventOutcome { /* 默认：none */ }
}
```

`run::<P>() -> !`：启动 SDK 协议循环；读线程负责 stdin 与 host 响应，主线程串行处理内核请求；`shutdown` 返回 `null` 但不退出，进程在收到 `exit` 通知或 stdin EOF 时退出；`$/cancelRequest` 会设置取消标志，处理器返回后若已取消则回复 `-32800`。

| 类型 | 关键字段 / 方法 |
|---|---|
| `Init` | `protocol_version`、`core_version`、`cwd`、`data_dir`、`session_id`、`mode`、`has_ui`、`settings`；`setting_str(key, default)`、`setting_u64`、`setting_f64`、`setting_bool`、`setting_string_array(key)`（缺失/类型不符时回退默认值） |
| `InitReply` | `InitReply::new().tool(ToolDef::new(name, desc, params)).command(CommandDef::new(name, desc)).event(name)` |
| `ToolCall` | `tool_call_id`、`name`、`params: Value`、`ctx` |
| `ToolOutcome` | `ToolOutcome::ok(content)`、`err(content)`、`from_result(Result<String, String>)`、`with_details(details)`；序列化为 `{content, isError?, details?}` |
| `CommandCall` | `name`、`args` |
| `EventOutcome` | `none()`、`result(v)`、`patch(v)`、`result_and_patch(result, patch)`；`message_end` 用 `patch` 或 `result_and_patch(_, patch)` |
| `Ctx` | `cwd`、`session_id`、`data_dir`、`mode` |
| `Host` | `llm_complete(purpose, &[LlmMessage], max_tokens: Option<u32>) -> Result<LlmResponse, HostError>`；`get_context() -> Result<ContextSnapshot, HostError>`；`get_context_usage() -> Result<ContextUsage, HostError>`；`session_compact(summary, kept_from_seq) -> Result<(), HostError>`；`ui_confirm(title, message: Option<&str>) -> Result<bool, HostError>`；`ui_notify(message, level: Option<&str>)`；`audit_log_event(kind, &Value)`；`is_cancelled() -> bool`；`Host::dummy()`（单元测试用，host 调用返回 `-32002`） |
| 辅助类型 | `LlmMessage::user/assistant`；`LlmResponse { text, usage: Option<Usage> }`；`Usage { input_tokens, output_tokens }`；`ContextUsage { tokens, context_window, percent }`；`ContextSnapshot { messages: Vec<Value>, message_seqs: Vec<Option<u64>>, usage }`；`HostError { code: i64, message: String }` |

注意：SDK 的 `Host` 请求是同步的，且插件主线程是单线程串行处理内核请求的，所以**长耗时的 `tool`/`event`/`command` 处理会阻塞该插件收到的后续请求**（包含内核的取消通知只会设置标志，若处理器不轮询 `is_cancelled()`，取消要等处理器返回后才生效）。官方 `tool-bash` 因此把阻塞执行放在子线程并轮询取消标志；做长耗时工具时可参考 `crates/plugins/plugin-tool-bash/src/lib.rs`。

## 12. 调试与排错

1. **先看 stderr**：插件写 stderr 的内容会以 `[<id>] ` 前缀实时出现在终端（REPL/print/command 模式均是）。把关键分支、初始化参数、返回的 patch 打到 stderr 是最快的调试方式。
2. **`/plugins`（或 `--command plugins`）**：确认插件是否被发现、是否 `running`、注册的工具/命令/事件数量；`failed` 时会显示 `error: ...`（初始化失败原因）。
3. **`/tools`（或 `--command tools`）**：确认工具已注册。`/tools` 会逐个打印工具名与描述；`/status` 的 `tools:` 行会列出当前可用工具名（如 `tools: bash, edit, read, write`）。工具数与模型实际可用的工具也可在 `/plugins` 的 `tools=N` 中交叉核对。
4. **`/help`（或 `--command help`）**：确认插件命令出现在 `plugin commands` 段；没有出现通常是命令名与内置/其他插件冲突（stderr 有 `command ... conflicts and is ignored` 告警）。
5. **审计日志**：`<dataDir>/audit/<sessionId>.jsonl`。`event` 行里可看到 `plugin_error`、`hook_error`、`retry`、`compaction` 以及插件 `audit.logEvent` 写入的事件；`request`/`response` 行可核对模型请求与工具调用内容。`--command` 模式下只有 `--resume`/`--session` 或 `/new` 创建会话后才会有审计文件。
6. **手动验证协议**：不启动内核，直接用一行 JSON 喂给插件，看它是否按协议回复：

   ```bash
   printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"coreVersion":"0.2.0-alpha.1","cwd":".","dataDir":"./data","sessionId":"s1","mode":"repl","hasUI":true,"settings":null}}' | ./my-plugin/plugin.py
   ```

   应看到一行 `initialize` 响应；同样可手测 `tool.execute`、`shutdown`。
7. **常见坑**：
   - 用 `print()`/`console.log` 写 stdout 导致协议行损坏 → 改写到 stderr。
   - 忘记 `flush`（Python 缓冲）→ 内核一直等；每次输出后 `flush`。
   - 插件在 `shutdown` 时直接退出、没回复 → 内核等 2 秒后继续，不影响功能但拖慢退出。
   - 相对 `command` 路径误以为相对内核 cwd → 实际相对 manifest 所在目录（裸命令名才查 `<exe_dir>`/PATH）。
   - `--plugin` 指定目录时，manifest 里的 `command` 仍按该 manifest 所在目录解析；脚本没有执行位会 spawn 失败并显示 `failed`。
   - 事件返回 `{"result": {...}}` 却期待 `message_end` 生效 → `message_end` 只认 `patch`（或 `result.patch`）。
   - 修改工具结果时漏掉 `isError` 类型（例如设成字符串）→ 修改被丢弃并记 `hook_error`。
   - 在 `tool.execute` 中调用 `ui.confirm` 或 `llm.complete` 没问题，但不要在等待 host 响应时阻塞对内核消息的读取（SDK 已用读线程处理；手写 Python 若在 handler 里调用 host 方法，需要像示例一样边等边处理通知，或者使用独立读线程）。

## 13. 最佳实践与协议限制

- **工具结果面向模型**：`content` 用简洁英文，避免冗长堆砌；需要给用户看的说明放 `ui.notify`。工具失败用 `isError: true` 或 `ToolOutcome::err`，把可操作的错误信息写进 `content`，不要直接让插件崩溃。
- **工具名与命令名**：工具名保持 `^[A-Za-z0-9_-]{1,64}$` 且全局唯一（前缀化，如 `mytool_*`）；命令名避开内置命令（`help`、`status`、`sessions`、`tools`、`plugins`、`new`、`resume`、`context`、`export`、`compress`、`quit`）和 `exit`。
- **事件处理要快**：`context`/`tool_result` 等钩子有 180 秒超时，且按加载序同步执行；耗时操作（如调用 `llm.complete`）应设合理上限并处理失败。`context` 事件里调用 `session.compact` 后不要同时返回 `messages`（会被忽略）。
- **权限插件是建议的安全边界**：`permission` 默认关闭；启用后对 `ask` 列表中的工具（默认 `bash`/`write`/`edit`，可配置）逐一 `ui.confirm`，非 REPL 模式自动拒绝。第三方插件若提供危险工具，建议同时提供/建议用户启用权限插件，或在自己的 `tool_call` 钩子里做限制。
- **`order` 的使用**：多个插件订阅同一事件时按 `(order, 目录名)` 排序；对同一事件，先运行的插件结果会传给后运行的插件。
- **持久化**：写到 `<dataDir>/plugins/<你的 id>/`（必要时 `create_dir_all`）；文件名按 `sessionId` 区分；写临时文件再 rename，避免半写。不要依赖进程退出时保存（崩溃会丢）。
- **不要在插件里缓存配置/密钥**：`settings` 在启动时下发；密钥通过 `llm.complete` 间接使用，插件不应尝试读取环境变量中的密钥（内核也不会传）。
- **协议版本**：`initialize` 必须回 `protocolVersion: 1`；内核 `coreVersion` 当前为 `0.2.0-alpha.1`，未来协议升级会提高版本号，届时内核会拒绝不匹配的插件（`unsupported protocol version`）。插件应检查 `coreVersion` 以兼容未来变化，但不要因小版本差异拒绝初始化。
- **兼容性检查**：不要在 `initialize` 回复中注册成百上千个工具/命令（会进入模型请求与 `/help` 输出）；工具 schema 保持精简。
- **协议限制**：不支持插件间直接通信；不支持插件向内核注册新的 host 方法；不支持热重载（改插件需重启内核）；内核不会向插件推送模型流式增量（`message_end` 在整条助手消息完成后触发）；`context` 里不能出现 `system` 消息；同一插件的内核请求串行处理。

## 14. 官方插件与参考实现

官方 13 个插件位于 `plugins/<id>/plugin.json`，Rust 源码在 `crates/plugins/plugin-<id>/src/lib.rs`，由 `mini-harness-ext <id>` 统一分发（`crates/mini-harness-ext/src/main.rs`）。按用途可作参考：

| 插件 | 源码 | 可参考的点 |
|---|---|---|
| `tool-read` / `tool-write` / `tool-edit` / `tool-bash` / `tool-ls` / `tool-grep` / `tool-find` | `crates/plugins/plugin-tool-*/src/lib.rs` | 工具注册、参数校验、`ToolOutcome::err`、超时与取消（`tool-bash`）、输出截断 |
| `ctx-truncate` | `crates/plugins/plugin-ctx-truncate/src/lib.rs` | `tool_result` 的 patch 写法、`settings`（`maxChars`）、`audit.logEvent` |
| `ctx-summary` | `crates/plugins/plugin-ctx-summary/src/lib.rs` | `context` 事件、`llm.complete`、`session.compact`、`/compact` 命令、状态持久化 |
| `ctx-compress` | `crates/plugins/plugin-ctx-compress/src/lib.rs` | 复杂 `context` 重写、可逆压缩工具集、`/compress` |
| `retry` | `crates/plugins/plugin-retry/src/lib.rs` | `provider_error` 的 `action`/`delayMs`、`Retry-After`、`settings` |
| `permission` | `crates/plugins/plugin-permission/src/lib.rs` | `tool_call` 阻止、`ui.confirm` fail closed、`ask`/`allow` 配置 |
| `usage` | `crates/plugins/plugin-usage/src/lib.rs` | `turn_end` 统计、按会话写文件、`/usage` 命令 |

官方插件的行为、默认开关与 `settings` 含义见 [README.md](README.md) 的“插件体系”与各功能章节；插件作者可以直接运行 `mini-harness --enable usage --enable permission --command plugins` 观察启用后的 `/plugins` 输出，或阅读上述源码。

---

相关文档：[README.md](README.md)（安装、CLI、工具、审计、性能与测试）、[`crates/plugin-sdk/src/lib.rs`](crates/plugin-sdk/src/lib.rs)（SDK 源码与文档注释）。
