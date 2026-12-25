//! `mini-harness` CLI — a thin shell over the kernel library.

use clap::{Parser, ValueEnum};
use mini_harness::agent::split_command;
use mini_harness::util::{env_nonempty, print_line};
use mini_harness::{
    discover_plugins, effective_context_window, generate_id, list_sessions, load_or_create,
    load_session, Agent, Config, Event, PluginManifest, RuntimeOptions, SessionFile,
};
use mini_harness_provider::{AnthropicProvider, OpenAiProvider, Provider};
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

const DEFAULT_STEPS: usize = 50;
const DEFAULT_TIMEOUT_SECS: u64 = 180;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ProviderChoice {
    #[value(name = "openai")]
    Openai,
    #[value(name = "anthropic")]
    Anthropic,
    #[value(name = "deepseek")]
    Deepseek,
}

impl ProviderChoice {
    fn as_str(self) -> &'static str {
        match self {
            Self::Openai => "openai",
            Self::Anthropic => "anthropic",
            Self::Deepseek => "deepseek",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text.to_ascii_lowercase().as_str() {
            "openai" => Some(Self::Openai),
            "anthropic" => Some(Self::Anthropic),
            "deepseek" => Some(Self::Deepseek),
            _ => None,
        }
    }

    fn default_base_url(self) -> &'static str {
        match self {
            Self::Openai => "https://api.openai.com/v1",
            Self::Anthropic => "https://api.anthropic.com",
            Self::Deepseek => "https://api.deepseek.com",
        }
    }

    fn default_key_env(self) -> &'static str {
        match self {
            Self::Openai => "OPENAI_API_KEY",
            Self::Anthropic => "ANTHROPIC_API_KEY",
            Self::Deepseek => "DEEPSEEK_API_KEY",
        }
    }
}

#[derive(Debug, Clone, Parser)]
#[command(
    name = "mini-harness",
    version,
    about = "The minimal agent harness: one binary, your own model, portable data."
)]
struct Cli {
    /// Prompt to send. With a prompt the CLI runs one turn and exits.
    #[arg(value_name = "PROMPT")]
    prompt: Option<String>,

    /// One-turn mode; with no prompt, read the prompt from stdin.
    #[arg(short = 'p', long = "print")]
    print: bool,

    /// Execute one command (like "/help" or "plugins") and exit.
    #[arg(long = "command", value_name = "TEXT")]
    command: Option<String>,

    /// Provider protocol: openai, anthropic or deepseek.
    #[arg(long, value_enum, value_name = "NAME")]
    provider: Option<ProviderChoice>,

    /// Override the provider base URL.
    #[arg(long = "base-url", value_name = "URL")]
    base_url: Option<String>,

    /// Model name (defaults to MINI_MODEL).
    #[arg(long, value_name = "MODEL")]
    model: Option<String>,

    /// Read the API key from this file.
    #[arg(long = "key-file", value_name = "PATH")]
    key_file: Option<PathBuf>,

    /// Environment variable that holds the API key (overrides the provider default).
    #[arg(long = "api-key-env", value_name = "NAME")]
    api_key_env: Option<String>,

    /// Token cap for one assistant message.
    #[arg(long = "max-tokens", value_name = "N")]
    max_tokens: Option<u32>,

    /// Maximum tool-call rounds per turn.
    #[arg(long = "max-steps", value_name = "N", default_value_t = DEFAULT_STEPS)]
    max_steps: usize,

    /// Request timeout in seconds.
    #[arg(
        long = "timeout",
        value_name = "SECS",
        default_value_t = DEFAULT_TIMEOUT_SECS
    )]
    timeout: u64,

    /// Disable streaming and use one non-streaming request per round.
    #[arg(long = "no-stream")]
    no_stream: bool,

    /// Directory for sessions, audit logs, config and plugin state.
    #[arg(long = "data-dir", value_name = "DIR")]
    data_dir: Option<PathBuf>,

    /// Resume a saved session id.
    #[arg(long = "resume", value_name = "ID")]
    resume: Option<String>,

    /// Same as --resume.
    #[arg(long = "session", value_name = "ID")]
    session: Option<String>,

    /// List saved sessions and exit.
    #[arg(long = "list-sessions")]
    list_sessions: bool,

    /// Context window size in tokens (overrides config).
    #[arg(long = "context-window", value_name = "N")]
    context_window: Option<u64>,

    /// Load a plugin from an explicit plugin.json or a directory containing one.
    #[arg(long = "plugin", value_name = "PATH")]
    plugin: Vec<PathBuf>,

    /// Load plugins from this directory (one subdirectory per plugin).
    #[arg(long = "plugin-dir", value_name = "DIR")]
    plugin_dir: Vec<PathBuf>,

    /// Do not load any plugins (no tools, no hooks, no plugin commands).
    #[arg(long = "no-plugins")]
    no_plugins: bool,

    /// Enable a plugin by id (repeatable).
    #[arg(long = "enable", value_name = "ID")]
    enable: Vec<String>,

    /// Disable a plugin by id (repeatable).
    #[arg(long = "disable", value_name = "ID")]
    disable: Vec<String>,
}

/// Startup context shared by all modes.
struct App {
    cli: Cli,
    data_dir: PathBuf,
    config: Config,
    context_window: u64,
    manifests: Vec<PluginManifest>,
    command_mode: bool,
}

fn main() {
    let cli = Cli::parse();
    let okay = match run(cli) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("error: {error}");
            if error == "cancelled" {
                130
            } else {
                1
            }
        }
    };
    std::process::exit(okay);
}

fn run(cli: Cli) -> Result<(), String> {
    let data_dir = cli.data_dir.clone().unwrap_or_else(default_data_dir);
    let config = load_or_create(&data_dir)?;
    if cli.list_sessions {
        return print_sessions(&data_dir);
    }
    let context_window = effective_context_window(cli.context_window, &config);
    let manifests = discover_plugins(&cli.plugin, &cli.plugin_dir, cli.no_plugins)?;
    let command_mode = cli.command.is_some();
    let app = App {
        cli,
        data_dir,
        config,
        context_window,
        manifests,
        command_mode,
    };
    if let Some(text) = app.cli.command.clone() {
        return app.run_command(&text);
    }
    if let Some(prompt) = prompt_from_cli(&app.cli)? {
        return app.run_print(&prompt);
    }
    app.run_repl()
}

// ---------------------------------------------------------------------------
// App: session/provider/plugin plumbing
// ---------------------------------------------------------------------------

impl App {
    fn resume_id(&self) -> Option<String> {
        self.cli.resume.clone().or_else(|| self.cli.session.clone())
    }

    fn read_key(&self, kind: ProviderChoice) -> Result<String, String> {
        if let Some(path) = &self.cli.key_file {
            let key = std::fs::read_to_string(path)
                .map_err(|error| format!("cannot read key file {}: {error}", path.display()))?
                .trim()
                .to_string();
            if key.is_empty() {
                return Err(format!("key file {} is empty", path.display()));
            }
            return Ok(key);
        }
        if let Some(key) = env_nonempty("MINI_API_KEY") {
            return Ok(key);
        }
        if let Some(name) = &self.cli.api_key_env {
            return match env_nonempty(name) {
                Some(key) => Ok(key),
                None => Err(format!(
                    "no API key found: environment variable {name} is empty"
                )),
            };
        }
        if let Some(key) = env_nonempty(kind.default_key_env()) {
            return Ok(key);
        }
        let base_url = self
            .cli
            .base_url
            .clone()
            .unwrap_or_else(|| kind.default_base_url().to_string());
        if mini_harness::util::is_local_url(&base_url) {
            return Ok(String::new());
        }
        Err(format!(
            "no API key found: pass --key-file, set MINI_API_KEY, or set {}",
            kind.default_key_env()
        ))
    }

    fn fallback_model(&self) -> Result<String, String> {
        if let Some(model) = env_nonempty("MINI_MODEL") {
            return Ok(model);
        }
        if self.command_mode {
            return Ok("none".to_string());
        }
        Err("no model: pass --model or set MINI_MODEL".to_string())
    }

    /// Resolve provider, model and endpoint. In `--command` mode the key and
    /// model are optional (session-independent commands need neither).
    fn resolve_provider(
        &self,
        resume_id: Option<&str>,
    ) -> Result<(Box<dyn Provider>, ProviderChoice, String, String), String> {
        let session = match resume_id {
            Some(id) => Some(load_session(&self.data_dir, id)?),
            None => None,
        };
        let kind = match self.cli.provider {
            Some(kind) => kind,
            None => session
                .as_ref()
                .and_then(|s| ProviderChoice::parse(&s.provider))
                .unwrap_or(ProviderChoice::Openai),
        };
        let base_url = self
            .cli
            .base_url
            .clone()
            .unwrap_or_else(|| kind.default_base_url().to_string());
        let key = match self.read_key(kind) {
            Ok(key) => Some(key),
            Err(error) => {
                if self.command_mode {
                    None
                } else {
                    return Err(error);
                }
            }
        };
        let timeout = Duration::from_secs(self.cli.timeout.max(1));
        let (provider, endpoint): (Box<dyn Provider>, String) = match kind {
            ProviderChoice::Openai | ProviderChoice::Deepseek => {
                let provider = OpenAiProvider::new(&base_url, key).with_timeout(timeout);
                let endpoint = provider.endpoint().to_string();
                (Box::new(provider), endpoint)
            }
            ProviderChoice::Anthropic => {
                let provider = AnthropicProvider::new(&base_url, key).with_timeout(timeout);
                let endpoint = provider.endpoint().to_string();
                (Box::new(provider), endpoint)
            }
        };
        let model = if let Some(model) = &self.cli.model {
            model.clone()
        } else if let Some(session) = &session {
            if !session.model.is_empty() {
                session.model.clone()
            } else {
                self.fallback_model()?
            }
        } else {
            self.fallback_model()?
        };
        Ok((provider, kind, model, endpoint))
    }

    fn open_agent(
        &self,
        mode: &str,
        has_ui: bool,
        create_session: bool,
        resume_id: Option<&str>,
    ) -> Result<Agent, String> {
        let (provider, kind, model, endpoint) = self.resolve_provider(resume_id)?;
        let session = if let Some(id) = resume_id {
            let mut session = load_session(&self.data_dir, id)?;
            session.provider = kind.as_str().to_string();
            session.model = model.clone();
            session
        } else if create_session {
            let id = generate_id(&self.data_dir);
            SessionFile::new(&id, kind.as_str(), &model)
        } else {
            SessionFile::new("", kind.as_str(), &model)
        };
        let mut secret_env = vec![kind.default_key_env().to_string()];
        if let Some(name) = &self.cli.api_key_env {
            if !name.is_empty() && !secret_env.iter().any(|existing| existing == name) {
                secret_env.push(name.clone());
            }
        }
        if !secret_env.iter().any(|existing| existing == "MINI_API_KEY") {
            secret_env.push("MINI_API_KEY".to_string());
        }
        let options = RuntimeOptions {
            data_dir: Some(self.data_dir.clone()),
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            mode: mode.to_string(),
            has_ui,
            context_window: self.context_window,
            stream: !self.cli.no_stream,
            max_tokens: self.cli.max_tokens,
            max_steps: self.cli.max_steps,
            audit_enabled: create_session || resume_id.is_some(),
            manifests: self.manifests.clone(),
            plugins_config: self.config.plugins.clone(),
            enable: self.cli.enable.clone(),
            disable: self.cli.disable.clone(),
            secret_env,
        };
        Agent::with_options(
            provider,
            kind.as_str(),
            &model,
            &endpoint,
            session,
            options,
        )
    }

    // -- modes -------------------------------------------------------------

    fn run_command(&self, text: &str) -> Result<(), String> {
        let trimmed = text.trim().trim_start_matches('/');
        let (name, args) = split_command(trimmed);
        if name.is_empty() {
            return Err("--command: empty command".to_string());
        }
        if name == "quit" || name == "exit" {
            return Ok(());
        }
        // `--command` never creates a session implicitly: only an explicit
        // `--resume`/`--session` opens one, and `new`/`resume` create or switch
        // explicitly. Commands like `status`, `context`, `export`, `tools` and
        // unknown commands therefore leave no session or audit files behind.
        let resume = self.resume_id();
        let mut agent = self.open_agent("command", false, false, resume.as_deref())?;
        let cancel = agent.cancel_flag();
        let in_turn = Arc::new(AtomicBool::new(false));
        install_cancel_handler(&cancel, &in_turn);
        let result = handle_command(self, &mut agent, name, args, &cancel, &in_turn, true);
        agent.shutdown();
        match result {
            Ok(()) => Ok(()),
            Err(error) if error.starts_with("unknown command") => {
                eprintln!("error: {error}");
                std::process::exit(2);
            }
            Err(error) if error == "cancelled" => {
                eprintln!("(turn cancelled)");
                std::process::exit(130);
            }
            Err(error) => Err(error),
        }
    }

    fn run_print(&self, prompt: &str) -> Result<(), String> {
        let resume = self.resume_id();
        let mut agent = self.open_agent("print", false, true, resume.as_deref())?;
        let cancel = agent.cancel_flag();
        let in_turn = Arc::new(AtomicBool::new(false));
        install_cancel_handler(&cancel, &in_turn);
        let result = run_turn(&mut agent, prompt, &cancel, &in_turn);
        eprintln!("session: {}", agent.session().id);
        agent.shutdown();
        match result {
            Ok(()) => Ok(()),
            Err(error) if error == "cancelled" => {
                eprintln!("(turn cancelled)");
                std::process::exit(130);
            }
            Err(error) => Err(error),
        }
    }

    fn run_repl(&self) -> Result<(), String> {
        let resume = self.resume_id();
        let mut agent = self.open_agent("repl", true, true, resume.as_deref())?;
        let cancel = agent.cancel_flag();
        let in_turn = Arc::new(AtomicBool::new(false));
        install_cancel_handler(&cancel, &in_turn);
        let plugins = agent.plugins_info();
        let enabled = plugins.iter().filter(|plugin| plugin.enabled).count();
        eprintln!(
            "mini-harness {} · {}/{} · session {} · plugins {}/{}",
            env!("CARGO_PKG_VERSION"),
            agent.provider_name(),
            agent.model(),
            agent.session().id,
            enabled,
            plugins.len()
        );
        let mut stderr = std::io::stderr();
        loop {
            eprint!("> ");
            let _ = stderr.flush();
            let mut line = String::new();
            let read = std::io::stdin()
                .read_line(&mut line)
                .map_err(|error| format!("cannot read input: {error}"))?;
            if read == 0 {
                break;
            }
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if line == "/quit" || line == "/exit" {
                break;
            }
            if let Some(rest) = line.strip_prefix('/') {
                let (name, args) = split_command(rest);
                if name.is_empty() {
                    continue;
                }
                if name == "quit" || name == "exit" {
                    break;
                }
                in_turn.store(true, Ordering::SeqCst);
                let result = handle_command(self, &mut agent, name, args, &cancel, &in_turn, false);
                in_turn.store(false, Ordering::SeqCst);
                cancel.store(false, Ordering::SeqCst);
                match result {
                    Ok(()) => {}
                    Err(error) if error == "cancelled" => eprintln!("(turn cancelled)"),
                    Err(error) => eprintln!("error: {error}"),
                }
            } else {
                match run_turn(&mut agent, line, &cancel, &in_turn) {
                    Ok(()) => {}
                    Err(error) if error == "cancelled" => eprintln!("(turn cancelled)"),
                    Err(error) => eprintln!("error: {error}"),
                }
            }
        }
        agent.shutdown();
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Turn driving and output
// ---------------------------------------------------------------------------

fn install_cancel_handler(cancel: &Arc<AtomicBool>, in_turn: &Arc<AtomicBool>) {
    let cancel = Arc::clone(cancel);
    let in_turn = Arc::clone(in_turn);
    let _ = ctrlc::set_handler(move || {
        if in_turn.load(Ordering::SeqCst) {
            cancel.store(true, Ordering::SeqCst);
            eprintln!("\n(cancelling...)");
        } else {
            eprintln!();
            std::process::exit(130);
        }
    });
}

fn run_turn(
    agent: &mut Agent,
    input: &str,
    cancel: &Arc<AtomicBool>,
    in_turn: &Arc<AtomicBool>,
) -> Result<(), String> {
    cancel.store(false, Ordering::SeqCst);
    in_turn.store(true, Ordering::SeqCst);
    let mut printer = Printer::default();
    let result = agent.run(input, &mut |event| printer.print_event(event));
    in_turn.store(false, Ordering::SeqCst);
    cancel.store(false, Ordering::SeqCst);
    result
}

#[derive(Default)]
struct Printer {
    text_printed: bool,
}

impl Printer {
    fn print_event(&mut self, event: Event) {
        match event {
            Event::Text(text) => {
                print!("{text}");
                let _ = std::io::stdout().flush();
                self.text_printed = true;
            }
            Event::ToolCall { name, arguments } => {
                eprintln!("\n[tool] {name} {}", brief(&arguments, 200));
            }
            Event::ToolResult {
                name,
                content,
                ok,
            } => {
                eprintln!(
                    "[{}] {name}: {}",
                    if ok { "ok" } else { "error" },
                    brief(&content, 200)
                );
            }
            Event::Done { .. } => {
                if self.text_printed {
                    println!();
                    let _ = std::io::stdout().flush();
                    self.text_printed = false;
                }
            }
        }
    }
}

fn brief(text: &str, limit: usize) -> String {
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for (index, ch) in one_line.chars().enumerate() {
        if index >= limit {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

// ---------------------------------------------------------------------------
// Prompt resolution
// ---------------------------------------------------------------------------

fn prompt_from_cli(cli: &Cli) -> Result<Option<String>, String> {
    if let Some(prompt) = &cli.prompt {
        return Ok(Some(prompt.clone()));
    }
    if cli.print {
        let mut input = String::new();
        std::io::stdin()
            .read_to_string(&mut input)
            .map_err(|error| format!("cannot read stdin: {error}"))?;
        let trimmed = input.trim_end_matches(['\r', '\n']).to_string();
        if trimmed.trim().is_empty() {
            return Err("no prompt: pass a prompt argument or pipe text to --print".to_string());
        }
        return Ok(Some(trimmed));
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

fn handle_command(
    app: &App,
    agent: &mut Agent,
    name: &str,
    args: &str,
    cancel: &Arc<AtomicBool>,
    in_turn: &Arc<AtomicBool>,
    via_command: bool,
) -> Result<(), String> {
    match name {
        "help" => {
            print_help(agent);
            Ok(())
        }
        "sessions" => print_sessions(&app.data_dir),
        "status" => {
            print_status(agent);
            Ok(())
        }
        "tools" => {
            print_tools(agent);
            Ok(())
        }
        "plugins" => {
            print_plugins(agent);
            Ok(())
        }
        "new" => {
            let id = generate_id(&app.data_dir);
            agent.start_new_session(&id)?;
            print_line(&format!("new session {id}"));
            Ok(())
        }
        "resume" => {
            let id = args.trim();
            if id.is_empty() {
                return Err("usage: /resume <session-id>".to_string());
            }
            let mut session = load_session(&app.data_dir, id)?;
            let (provider, kind, model, endpoint) = app.resolve_provider(Some(id))?;
            session.provider = kind.as_str().to_string();
            session.model = model.clone();
            agent.resume_session(session, provider, kind.as_str(), &model, &endpoint)?;
            print_line(&format!("resumed session {id}"));
            Ok(())
        }
        "context" => {
            if agent.session().id.is_empty() {
                return Err("context 需要会话：请用 --resume <id>（或先 /new）".to_string());
            }
            print_line(&agent.render_context());
            Ok(())
        }
        "export" => run_export(agent, args),
        "compress" => {
            if !agent.has_tool("compress") {
                return Err("compress 工具不可用：ctx-compress 插件未启用".to_string());
            }
            if agent.session().id.is_empty() {
                return Err("compress 需要会话：请用 --resume <id>（或先 /new）".to_string());
            }
            let instruction = compress_instruction(args);
            run_turn(agent, &instruction, cancel, in_turn)
        }
        "quit" | "exit" => Ok(()),
        other => {
            if agent.has_plugin_command(other) {
                match agent.run_plugin_command(other, args) {
                    Ok(()) => Ok(()),
                    Err(error) if error == "cancelled" => Err("cancelled".to_string()),
                    Err(error) => Err(error),
                }
            } else {
                let prefix = if via_command { "" } else { "/" };
                Err(format!("unknown command `{prefix}{other}` (try /help)"))
            }
        }
    }
}

fn run_export(agent: &Agent, args: &str) -> Result<(), String> {
    let (format, path) = parse_export_args(args)?;
    if format != "json" {
        return Err(format!(
            "unsupported export format `{format}`: only `json` is supported"
        ));
    }
    if agent.session().id.is_empty() {
        return Err("export 需要会话：请用 --resume <id>（或先 /new）".to_string());
    }
    match path.as_deref() {
        Some("-") => {
            let value = agent.build_report_value();
            let text = serde_json::to_string_pretty(&value)
                .map_err(|error| format!("cannot serialize report: {error}"))?;
            println!("{text}");
            Ok(())
        }
        Some(path) => {
            let (written, _value) = agent.export(Some(Path::new(path)))?;
            print_line(&format!("已写出 {}", written.display()));
            Ok(())
        }
        None => {
            let (written, _value) = agent.export(None)?;
            print_line(&format!("已写出 {}", written.display()));
            Ok(())
        }
    }
}

fn parse_export_args(args: &str) -> Result<(String, Option<String>), String> {
    let mut parts = args.split_whitespace();
    let Some(first) = parts.next() else {
        return Ok(("json".to_string(), None));
    };
    if first == "json" {
        let rest: Vec<&str> = parts.collect();
        let path = if rest.is_empty() {
            None
        } else {
            Some(rest.join(" "))
        };
        return Ok(("json".to_string(), path));
    }
    if matches!(
        first,
        "md" | "markdown" | "html" | "txt" | "yaml" | "yml" | "csv" | "xml"
    ) {
        return Err(format!(
            "unsupported export format `{first}`: only `json` is supported"
        ));
    }
    let rest: Vec<&str> = parts.collect();
    let path = if rest.is_empty() {
        first.to_string()
    } else {
        format!("{first} {}", rest.join(" "))
    };
    Ok(("json".to_string(), Some(path)))
}

fn compress_instruction(args: &str) -> String {
    let range = args.trim();
    if range.is_empty() {
        "Call the compress tool to fold the earliest compressible range of this conversation. Put the range and a short topic on the first line of the compress content, then the summary. Keep facts, decisions, file paths, error messages and open tasks. Do not compress anything else.".to_string()
    } else {
        format!(
            "Call the compress tool for the range {range}. Put `{range}` and a short topic on the first line of the compress content, then the summary. Keep facts, decisions, file paths, error messages and open tasks. Do not compress anything else."
        )
    }
}

// ---------------------------------------------------------------------------
// Printing helpers
// ---------------------------------------------------------------------------

fn print_help(agent: &Agent) {
    print_line("commands:");
    for line in [
        "/help                  show this help",
        "/new                   start a fresh session",
        "/resume <id>           switch to a saved session",
        "/sessions              list saved sessions",
        "/status                show session, model, plugins and context usage",
        "/plugins               list plugins and their state",
        "/tools                 list tools currently available to the model",
        "/context               show the context summary (session + audit)",
        "/export [json] [path]  write the context report (default: data/audit/<id>.report.json; `-` = stdout)",
        "/compress [range]      ask the model to compress a range with the ctx-compress tool",
        "/quit                  save and exit",
    ] {
        print_line(line);
    }
    let commands = agent.plugin_commands();
    if !commands.is_empty() {
        print_line("plugin commands:");
        for (name, description) in commands {
            print_line(&format!("  /{name}  {description}"));
        }
    }
    print_line("anything else is sent to the model as a user message.");
}

fn print_status(agent: &Agent) {
    let status = agent.status();
    let session = status["session"].as_str().unwrap_or("");
    let session_label = if session.is_empty() { "(none)" } else { session };
    print_line(&format!("session: {session_label}"));
    print_line(&format!(
        "provider: {}",
        status["provider"].as_str().unwrap_or("?")
    ));
    print_line(&format!("model: {}", status["model"].as_str().unwrap_or("?")));
    if let Some(data_dir) = status["dataDir"].as_str() {
        print_line(&format!("data: {data_dir}"));
    }
    if let Some(mode) = status["mode"].as_str() {
        print_line(&format!("mode: {mode}"));
    }
    let usage = &status["usage"];
    print_line(&format!(
        "context: ~{} tokens / {} ({:.1}%)",
        usage["tokens"].as_u64().unwrap_or(0),
        usage["contextWindow"].as_u64().unwrap_or(0),
        usage["percent"].as_f64().unwrap_or(0.0)
    ));
    let plugins = &status["plugins"];
    print_line(&format!(
        "plugins: {}/{} enabled, {} running",
        plugins["enabled"], plugins["total"], plugins["running"]
    ));
    let tools = status["tools"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    print_line(&format!(
        "tools: {}",
        if tools.is_empty() {
            "(none)".to_string()
        } else {
            tools.join(", ")
        }
    ));
}

fn print_tools(agent: &Agent) {
    let defs = agent.tool_defs();
    if defs.is_empty() {
        print_line("no tools (plugins disabled or none loaded)");
        return;
    }
    for def in defs {
        let name = def
            .get("name")
            .and_then(|value| value.as_str())
            .unwrap_or("?");
        let description = def
            .get("description")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        let first_line = description.lines().next().unwrap_or("");
        print_line(&format!("{name}  {first_line}"));
    }
}

fn print_plugins(agent: &Agent) {
    let plugins = agent.plugins_info();
    let enabled = plugins.iter().filter(|plugin| plugin.enabled).count();
    let running = plugins.iter().filter(|plugin| plugin.status == "running").count();
    print_line(&format!(
        "plugins: {enabled}/{} enabled, {running} running",
        plugins.len()
    ));
    for plugin in &plugins {
        let state = if plugin.enabled {
            plugin.status.to_string()
        } else {
            "disabled".to_string()
        };
        let mut line = format!("  {}  {}  {}  {}", plugin.id, state, plugin.name, plugin.version);
        let mut extra = Vec::new();
        if plugin.tools > 0 {
            extra.push(format!("tools={}", plugin.tools));
        }
        if !plugin.commands.is_empty() {
            extra.push(format!("commands={}", plugin.commands.join(",")));
        }
        if !plugin.events.is_empty() {
            extra.push(format!("events={}", plugin.events.join(",")));
        }
        if !extra.is_empty() {
            line.push_str(&format!("  {}", extra.join(" ")));
        }
        if let Some(error) = &plugin.error {
            line.push_str(&format!("  error: {error}"));
        }
        print_line(&line);
    }
}

fn print_sessions(data_dir: &Path) -> Result<(), String> {
    let sessions = list_sessions(data_dir)?;
    if sessions.is_empty() {
        print_line(&format!(
            "no sessions in {}",
            mini_harness::session::sessions_dir(data_dir).display()
        ));
        return Ok(());
    }
    for session in sessions {
        let preview = brief(&session.first_user, 60);
        print_line(&format!(
            "{}  {}  {}  {} messages  {}",
            session.id, session.provider, session.model, session.messages, preview
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Defaults
// ---------------------------------------------------------------------------

fn default_data_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .map(|dir| dir.join("data"))
        .unwrap_or_else(|| PathBuf::from("data"))
}

#[allow(dead_code)]
fn stdin_is_terminal() -> bool {
    std::io::stdin().is_terminal()
}
