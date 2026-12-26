# 库模式

`mini-harness` crate 既提供 CLI/REPL 二进制，也作为库 facade（`mini_harness`），CLI 只是其薄封装。内部实现拆分为 `mini-harness-runtime`（`agent`）、`mini-harness-host`（`plugin_host`）、`mini-harness-session`（`session`）、`mini-harness-protocol`（`protocol`）、`mini-harness-core`（`config` / `estimate` / `util`）以及 `mini-harness-provider`、`mini-harness-report` 等库 crate；facade 重新导出上述五个别名模块（`agent` / `plugin_host` / `session` / `protocol` 与 `config` / `estimate` / `util`）及常用类型，因此 `mini_harness::*` 路径与下例保持不变（各 crate 职责见 [README.md](../README.md) 的“开发与测试”一节）。最小用法无需插件与数据目录。在 `Cargo.toml` 中依赖 `mini-harness` 与 `mini-harness-provider`（本地路径为 `crates/mini-harness` 与 `crates/mini-harness-provider`）：

```rust
use mini_harness::{Agent, Event};
use mini_harness_provider::OpenAiProvider;

fn main() -> Result<(), String> {
    let provider = OpenAiProvider::new("https://api.openai.com/v1", std::env::var("OPENAI_API_KEY").ok());
    // Agent::new(provider, provider_name, model)：无插件、无 data dir、单轮/REPL 的最小运行时
    let mut agent = Agent::new(Box::new(provider), "openai", "gpt-4o-mini");
    agent.run("只回答 ok", &mut |event| match event {
        Event::Text(text) => print!("{text}"),
        Event::ToolCall { name, arguments } => eprintln!("[tool] {name} {arguments}"),
        Event::ToolResult { name, content, ok } => eprintln!("[{}] {name}: {content}", if ok { "ok" } else { "error" }),
        Event::Done { message, steps } => eprintln!("\ndone: {message} ({steps} steps)"),
    })?;
    agent.shutdown();
    Ok(())
}
```

- `Agent::run(&mut self, input: &str, emit: &mut dyn FnMut(Event)) -> Result<(), String>` 运行一轮；`Event` 为 `Text(String)`、`ToolCall { name, arguments }`、`ToolResult { name, content, ok }`、`Done { message, steps }`。
- 需要插件、会话、审计、上下文窗口等完整能力时使用 `Agent::with_options(...)` 与 `RuntimeOptions`（字段：`data_dir`、`cwd`、`mode`、`has_ui`、`context_window`、`stream`、`max_tokens`、`max_steps`、`audit_enabled`、`manifests`、`plugins_config`、`enable`、`disable`、`secret_env`）。`secret_env` 中的环境变量名（以及下划线后缀规则）不会传给插件。插件宿主相关的公开类型（`Manager`、`Conn`、`HostApi`、`discover_plugins`、`load_manifest` 等）由 `mini_harness::plugin_host` 导出；crate 根导出 `PROTOCOL_VERSION`、`DEFAULT_MAX_RETRY_ATTEMPTS`、`DEFAULT_CONTEXT_WINDOW` 及 `INIT_TIMEOUT_MS`/`TOOL_TIMEOUT_MS`/`EVENT_TIMEOUT_MS`/`COMMAND_TIMEOUT_MS`/`SHUTDOWN_TIMEOUT_MS`；`SESSION_START_TIMEOUT_MS` 与 `SESSION_SHUTDOWN_TIMEOUT_MS` 定义在 `mini_harness::plugin_host` 模块中。
- 会话读写：`session::{list_sessions, load_session, save_session, SessionEntry, SessionFile, SessionSummary, generate_id}`。
- 最小示例默认不加载任何插件，因此没有工具；要提供工具请用完整选项或自己的 `Provider` 实现（`mini_harness_provider::Provider`）。

## 相关文档

[README.md](../README.md)（安装与开发） · [配置与环境](configuration.md) · [审计与会话](audit-and-sessions.md) · [PLUGINS.md](../PLUGINS.md)
