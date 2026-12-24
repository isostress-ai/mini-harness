# mini-harness

仓库：<https://github.com/isostress-ai/mini-harness>

极简的 Rust 命令行 agent：**只提供工具，不提供提示词，不携带 skill**。

- 代码里没有任何系统提示词字符串，不读取 `AGENTS.md` / `CLAUDE.md`，没有 skill 发现逻辑。
- 模型只看到 `user`、`assistant`、`tool` 三种消息；两个 provider 在发送前都会拒绝 `system` 角色。
- 工具包括内置的 `read` / `bash` / `edit` / `write` / `grep` / `find` / `ls`，以及一组上下文压缩工具（见下）。
- 模型与工具都由调用方接入；库模式不自动发送任何提示。

## 目录

```
Cargo.toml
src/main.rs            命令行、REPL、按键处理、密钥读取
src/lib.rs             库入口与导出
src/agent.rs           工具循环、事件流、会话保存
src/provider.rs        公共消息类型与 Provider trait
src/provider/openai.rs OpenAI 兼容接口（含 DeepSeek），SSE 装配 + 非流式
src/provider/anthropic.rs Anthropic Messages 接口，SSE 装配 + 非流式
src/context.rs         上下文压缩模型与工具
src/session.rs         会话 JSON 读写（原子替换、0600 权限）
src/tools.rs           7 个内置工具
tests/common/mod.rs    mock HTTP 服务器
tests/integration.rs   集成测试（SSE、工具循环、Anthropic、错误、压缩、CLI、REPL）
```

## 构建与测试

```sh
export PATH="$HOME/.cargo/bin:$PATH"
cargo test          # 17 个单元测试 + 7 个集成测试
cargo build --release
```

产物：`target/release/mini-harness`。也可以直接 `cargo run -- ...`。

## 快速开始

```sh
# OpenAI
export OPENAI_API_KEY=...
./target/release/mini-harness --provider openai --model gpt-4o-mini "列出当前目录"

# DeepSeek（默认基址 https://api.deepseek.com，OpenAI 兼容）
export DEEPSEEK_API_KEY=...
./target/release/mini-harness --provider deepseek --model deepseek-chat "看一下 Cargo.toml"

# Anthropic
export ANTHROPIC_API_KEY=...
./target/release/mini-harness --provider anthropic --model claude-sonnet-4-5 "总结 README.md"

# 本地 OpenAI 兼容服务：本机地址不要求密钥
./target/release/mini-harness --base-url http://127.0.0.1:8080/v1 --model local "hello"
```

不带 PROMPT 启动行式 REPL：

```
> /status
> /compress
> /quit
```

### 常用参数

| 参数 | 说明 |
|---|---|
| `--provider openai\|anthropic\|deepseek` | 接口类型，默认 `openai` |
| `--base-url URL` | 覆盖基址；OpenAI/DeepSeek 自动补 `/chat/completions`，Anthropic 自动补 `/v1/messages` |
| `--model NAME` | 模型名；新建会话必填，也可用环境变量 `MINI_MODEL` |
| `--api-key-env VAR` | 指定读取密钥的环境变量名 |
| `--key-file PATH` | 从文件读取密钥 |
| `--max-tokens N` | 单次回复最大输出 token |
| `--max-steps N` | 每轮最多工具步数，默认 50 |
| `--timeout SECS` | HTTP 超时，默认 180 |
| `--no-stream` | 关闭流式 |
| `--data-dir DIR` | 会话目录所在的数据目录，默认 `{可执行文件所在目录}/data` |
| `--resume ID` | 继续一个已保存会话（可再带一个新 PROMPT，或进入 REPL） |
| `--list-sessions` | 列出会话后退出 |
| `--context-window N` | 上下文窗口估计值，只用于 `/status` 和超限提示，不会硬截断 |

密钥优先级：`--key-file` > `MINI_API_KEY` > `--api-key-env` > 各 provider 默认变量
（`OPENAI_API_KEY` / `ANTHROPIC_API_KEY` / `DEEPSEEK_API_KEY`）。
`--base-url` 为本机地址（localhost / 127.0.0.1 / 0.0.0.0 / [::1]）时允许不提供密钥。
密钥不会写入会话文件。

## REPL

| 命令 | 作用 |
|---|---|
| `/help` | 帮助 |
| `/status` | 会话 id、provider、model、工具、上下文状态 |
| `/new` | 清空对话，生成新会话 id |
| `/resume <id>` | 切换到已保存会话（重新解析 provider / 密钥 / 模型） |
| `/sessions` | 列出当前 data 目录里的会话 |
| `/compress [range]` | 让模型调用 `compress` 工具折叠一段对话；range 形如 `m00002–m00010` |
| `/tools` | 列出模型可见的工具 |
| `/quit` / `/exit` | 保存并退出 |

普通输入按一轮对话处理；`/compress` 只是往对话里注入一条普通 `user` 消息，要求模型
自己调用 `compress`，不会偷偷加系统提示。Ctrl-C 取消当前轮，第二次 Ctrl-C 退出。

## 会话与可搬移

会话保存在数据目录的 `sessions/<id>.json`：

- 单个 JSON 文件、schema 版本化、原始消息全量保留；写入采用临时文件 + fsync + rename 原子替换。
- 文件权限 0600（Unix），不含密钥、不含系统提示。
- `id` 由时间与进程信息生成并查重，读入时校验字符集，拒绝路径穿越。
- **可整体搬走**：把可执行文件和 `data/` 目录一起拷走即可，不需要系统级注册或额外安装；
  卸载只需删除这两样（默认不写用户主目录）。

## 上下文压缩

`context.rs` 实现一套分层、可回退、可搜索的上下文管理，模型通过工具显式调用：

| 工具 | 作用 |
|---|---|
| `context_status` | 当前可见消息/块、可压缩范围、token 估算 |
| `compress` | 把一段可见范围折叠成一个块；`content` 每段以 `m00150–m00220 topic` 开头，下面写摘要 |
| `decompress` | 把块恢复成它的直接子项（只展开一层；子块仍是块） |
| `absorb` | 把单条消息替换成摘要（工具消息保持 `tool` 角色与 `tool_call_id`） |
| `search_context` | 在原始消息、块摘要里检索，返回可见/隐藏与片段 |

规则与细节：

- 原始消息永不删除；块、absorb 只是让它们暂时对模型不可见。
- 折叠范围会自动扩到整个块或整个 `assistant` 工具调用 + 其 `tool` 结果，避免拆散交换。
- 正在执行当前轮工具调用时，当前 assistant 消息受保护，不能被折叠或 absorb。
- 压缩没有“自动触发”：是否折叠由模型或用户通过 `/compress` 决定；`--context-window`
  只做估算与超限提示。
- 摘要内容由模型生成，所以摘要里可能遗漏细节——`search_context` 与 `decompress`
  能找回原文。

## 已知限制

- 没有自动压缩、重试/限流、上下文硬截断、TUI 或权限确认（按计划范围）。
- 会话文件没有锁；同一个 data 目录不要同时跑多个写入进程。
- 非流式响应会在收到完整回复后一次性打印；流式响应按 delta 打印。
- 真实模型冒烟：已在真实 OpenAI 兼容接口上验证工具调用、流式输出和会话续聊。
  本地 mock HTTP 测试覆盖 SSE 拆分、Anthropic 请求结构、压缩、报错等细节。
