//! Command line for mini-harness: one-shot prompt or a line-based REPL.
//!
//! There is no system prompt. The REPL commands and the user's text are sent
//! as ordinary `user` messages; the model decides which tools to call.

use clap::{Parser, ValueEnum};
use mini_harness::{
    generate_id, list_sessions, load_session, session::sessions_dir, Agent, AnthropicProvider,
    Context, Event, OpenAiProvider, Provider,
};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

const DEFAULT_STEPS: usize = 50;
const DEFAULT_TIMEOUT_SECS: u64 = 180;

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
enum ProviderChoice {
    Openai,
    Anthropic,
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

fn parse_provider(name: &str) -> Option<ProviderChoice> {
    match name {
        "openai" => Some(ProviderChoice::Openai),
        "anthropic" => Some(ProviderChoice::Anthropic),
        "deepseek" => Some(ProviderChoice::Deepseek),
        _ => None,
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "mini-harness",
    version,
    about = "A minimal tool-only agent. No built-in system prompt and no skills."
)]
struct Cli {
    /// Prompt text. Without it, start the line-based interactive mode.
    #[arg(value_name = "PROMPT")]
    prompt: Option<String>,

    /// Provider API style.
    #[arg(long, value_enum)]
    provider: Option<ProviderChoice>,

    /// Provider base URL (defaults depend on --provider).
    #[arg(long)]
    base_url: Option<String>,

    /// Model name (or set MINI_MODEL).
    #[arg(long)]
    model: Option<String>,

    /// Environment variable holding the API key.
    #[arg(long)]
    api_key_env: Option<String>,

    /// Read the API key from this file (the only key option allowed in the
    /// project folder).
    #[arg(long)]
    key_file: Option<PathBuf>,

    /// Maximum output tokens for one model response.
    #[arg(long)]
    max_tokens: Option<u32>,

    /// Maximum tool-loop steps per user turn.
    #[arg(long, default_value_t = DEFAULT_STEPS)]
    max_steps: usize,

    /// HTTP timeout in seconds.
    #[arg(long, default_value_t = DEFAULT_TIMEOUT_SECS)]
    timeout: u64,

    /// Disable streaming responses.
    #[arg(long)]
    no_stream: bool,

    /// Data directory containing sessions/ (default: {exe_dir}/data).
    #[arg(long)]
    data_dir: Option<PathBuf>,

    /// Resume a saved session by id.
    #[arg(long)]
    resume: Option<String>,

    /// List saved sessions and exit.
    #[arg(long)]
    list_sessions: bool,

    /// Context window size in tokens (only an estimate; no hard truncation).
    #[arg(long)]
    context_window: Option<u64>,
}

fn main() {
    let cli = Cli::parse();
    if let Err(error) = run(cli) {
        eprintln!("error: {error}");
        std::process::exit(if error == "cancelled" { 130 } else { 1 });
    }
}

fn run(cli: Cli) -> Result<(), String> {
    let data_dir = cli.data_dir.clone().unwrap_or_else(default_data_dir);

    if cli.list_sessions {
        print_sessions(&data_dir);
        return Ok(());
    }

    let mut agent = open_agent(&cli, &data_dir)?;
    let cancel = Arc::new(AtomicBool::new(false));
    let in_turn = Arc::new(AtomicBool::new(false));
    install_cancel_handler(cancel.clone(), in_turn.clone())?;
    agent.cancel = cancel.clone();

    if let Some(prompt) = cli.prompt.clone() {
        agent.save()?;
        run_turn(&mut agent, &prompt, &cancel, &in_turn)?;
        if let Some(id) = agent.session_id() {
            eprintln!("session: {id}");
        }
        return Ok(());
    }

    run_repl(&cli, &data_dir, agent, cancel, in_turn)
}

fn open_agent(cli: &Cli, data_dir: &Path) -> Result<Agent, String> {
    if let Some(id) = &cli.resume {
        let session = load_session(data_dir, id)?;
        let kind = cli
            .provider
            .or_else(|| parse_provider(&session.provider))
            .ok_or_else(|| {
                format!(
                    "session `{}` was saved with unknown provider `{}`; pass --provider",
                    session.id, session.provider
                )
            })?;
        let base_url = cli
            .base_url
            .clone()
            .unwrap_or_else(|| kind.default_base_url().to_string());
        let key = read_key(cli, kind, &base_url)?;
        let provider = build_provider(kind, &base_url, key, cli.timeout);
        let model = cli
            .model
            .clone()
            .unwrap_or_else(|| session.model.clone());
        let mut agent = Agent::from_session(provider, kind.as_str(), session, data_dir.to_path_buf());
        agent.model = model;
        apply_flags(&mut agent, cli);
        Ok(agent)
    } else {
        let kind = cli.provider.unwrap_or(ProviderChoice::Openai);
        let base_url = cli
            .base_url
            .clone()
            .unwrap_or_else(|| kind.default_base_url().to_string());
        let key = read_key(cli, kind, &base_url)?;
        let model = cli
            .model
            .clone()
            .or_else(|| env_nonempty("MINI_MODEL"))
            .ok_or_else(|| "no model: pass --model or set MINI_MODEL".to_string())?;
        let provider = build_provider(kind, &base_url, key, cli.timeout);
        let mut agent = Agent::new(provider, kind.as_str(), &model);
        let id = generate_id(data_dir);
        agent.start_new_session(data_dir.to_path_buf(), id);
        apply_flags(&mut agent, cli);
        agent.save()?;
        Ok(agent)
    }
}

fn apply_flags(agent: &mut Agent, cli: &Cli) {
    agent.max_steps = cli.max_steps;
    agent.stream = !cli.no_stream;
    agent.max_tokens = cli.max_tokens;
    if let Some(window) = cli.context_window {
        agent.context.context_window = Some(window);
    }
}

fn default_data_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(|dir| dir.join("data")))
        .unwrap_or_else(|| PathBuf::from("data"))
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn is_local_url(url: &str) -> bool {
    let lower = url.to_lowercase();
    lower.contains("localhost")
        || lower.contains("127.0.0.1")
        || lower.contains("0.0.0.0")
        || lower.contains("[::1]")
}

fn read_key(cli: &Cli, kind: ProviderChoice, base_url: &str) -> Result<Option<String>, String> {
    if let Some(path) = &cli.key_file {
        let text = std::fs::read_to_string(path)
            .map_err(|error| format!("cannot read key file {}: {error}", path.display()))?;
        let key = text.trim().to_string();
        if key.is_empty() {
            return Err(format!("key file {} is empty", path.display()));
        }
        return Ok(Some(key));
    }
    if let Some(key) = env_nonempty("MINI_API_KEY") {
        return Ok(Some(key));
    }
    if let Some(name) = &cli.api_key_env {
        let key = env_nonempty(name)
            .ok_or_else(|| format!("environment variable `{name}` (from --api-key-env) is not set"))?;
        return Ok(Some(key));
    }
    if let Some(key) = env_nonempty(kind.default_key_env()) {
        return Ok(Some(key));
    }
    if is_local_url(base_url) {
        Ok(None)
    } else {
        Err(format!(
            "no API key found: pass --key-file, set MINI_API_KEY, or set {}",
            kind.default_key_env()
        ))
    }
}

fn build_provider(
    kind: ProviderChoice,
    base_url: &str,
    key: Option<String>,
    timeout_secs: u64,
) -> Box<dyn Provider> {
    let timeout = Duration::from_secs(timeout_secs.max(1));
    match kind {
        ProviderChoice::Anthropic => Box::new(
            AnthropicProvider::new(base_url, key).with_timeout(timeout),
        ),
        ProviderChoice::Openai | ProviderChoice::Deepseek => Box::new(
            OpenAiProvider::new(base_url, key).with_timeout(timeout),
        ),
    }
}

fn install_cancel_handler(
    cancel: Arc<AtomicBool>,
    in_turn: Arc<AtomicBool>,
) -> Result<(), String> {
    ctrlc::set_handler(move || {
        if in_turn.load(Ordering::SeqCst) {
            if cancel.swap(true, Ordering::SeqCst) {
                eprintln!("\n(second interrupt: exiting)");
                std::process::exit(130);
            }
            eprintln!("\n(cancelling current turn; press Ctrl-C again to exit)");
        } else {
            std::process::exit(130);
        }
    })
    .map_err(|error| format!("cannot install Ctrl-C handler: {error}"))
}

fn run_turn(
    agent: &mut Agent,
    input: &str,
    cancel: &Arc<AtomicBool>,
    in_turn: &Arc<AtomicBool>,
) -> Result<(), String> {
    cancel.store(false, Ordering::SeqCst);
    in_turn.store(true, Ordering::SeqCst);
    let mut emit = |event: Event| print_event(event);
    let result = agent.run(input, &mut emit);
    in_turn.store(false, Ordering::SeqCst);
    cancel.store(false, Ordering::SeqCst);
    match &result {
        Ok(()) => {}
        Err(error) if error == "cancelled" => eprintln!("(turn cancelled)"),
        Err(error) => eprintln!("error: {error}"),
    }
    if result.is_ok() {
        warn_context(&agent.context);
    }
    result
}

fn warn_context(context: &Context) {
    if let Some(window) = context.context_window {
        let estimate = context.estimated_tokens();
        if estimate > window {
            eprintln!(
                "note: context estimate ~{estimate} tokens exceeds the {} token window; use /compress to fold older messages.",
                window
            );
        }
    }
}

fn brief(text: &str, max_chars: usize) -> String {
    let single = text.replace('\n', " ");
    if single.chars().count() <= max_chars {
        single
    } else {
        let mut out: String = single.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

fn print_event(event: Event) {
    match event {
        Event::Text(text) => {
            print!("{text}");
            let _ = std::io::stdout().flush();
        }
        Event::ToolCall { name, arguments } => {
            eprintln!("\n[tool] {name} {}", brief(&arguments.to_string(), 200));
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
            println!();
            let _ = std::io::stdout().flush();
        }
    }
}

fn print_sessions(data_dir: &Path) {
    let sessions = match list_sessions(data_dir) {
        Ok(sessions) => sessions,
        Err(error) => {
            eprintln!("error: {error}");
            return;
        }
    };
    if sessions.is_empty() {
        eprintln!("no sessions in {}", sessions_dir(data_dir).display());
        return;
    }
    for session in sessions {
        let first = session
            .first_user
            .unwrap_or_else(|| "(no user message)".to_string());
        println!(
            "{}\tupdated {}\t{} messages\t{} / {}\t{}",
            session.id,
            session.updated_at,
            session.messages,
            session.provider,
            session.model,
            brief(&first, 60)
        );
    }
}

fn print_help() {
    println!(
        "commands:\n  /help            show this help\n  /new             start a fresh session\n  /resume <id>     switch to a saved session\n  /sessions        list sessions in the data directory\n  /status          show session, model and context status\n  /compress [range] ask the model to compress a range (e.g. m00002-m00010)\n  /tools           list tools available to the model\n  /quit            save and exit\n\nanything else is sent to the model as a user message."
    );
}

fn print_tools(agent: &Agent) {
    for spec in agent
        .tools
        .specs()
        .into_iter()
        .chain(Context::compression_specs())
    {
        let description = spec.function.description.lines().next().unwrap_or("");
        println!("{} — {}", spec.function.name, description);
    }
}

fn run_repl(
    cli: &Cli,
    data_dir: &Path,
    mut agent: Agent,
    cancel: Arc<AtomicBool>,
    in_turn: Arc<AtomicBool>,
) -> Result<(), String> {
    loop {
        print!("> ");
        let _ = std::io::stdout().flush();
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
        if let Some(command) = line.strip_prefix('/') {
            if let Err(error) = handle_command(cli, data_dir, &mut agent, command, &cancel, &in_turn)
            {
                eprintln!("error: {error}");
            }
            continue;
        }
        if let Err(error) = run_turn(&mut agent, line, &cancel, &in_turn) {
            if error != "cancelled" {
                // Already reported by run_turn; keep the REPL alive.
            }
        }
    }
    agent.save()
}

fn handle_command(
    cli: &Cli,
    data_dir: &Path,
    agent: &mut Agent,
    command: &str,
    cancel: &Arc<AtomicBool>,
    in_turn: &Arc<AtomicBool>,
) -> Result<(), String> {
    let mut parts = command.splitn(2, char::is_whitespace);
    let name = parts.next().unwrap_or("");
    let rest = parts.next().unwrap_or("").trim();
    match name {
        "help" => print_help(),
        "status" => {
            println!(
                "session: {}\nprovider: {}\nmodel: {}\ntools: {}",
                agent.session_id().unwrap_or("(none)"),
                agent.provider_name,
                agent.model,
                agent
                    .tools
                    .names()
                    .join(", ")
            );
            println!("{}", agent.context.status());
        }
        "sessions" => print_sessions(data_dir),
        "tools" => print_tools(agent),
        "new" => {
            let id = generate_id(data_dir);
            agent.start_new_session(data_dir.to_path_buf(), id.clone());
            if let Some(window) = cli.context_window {
                agent.context.context_window = Some(window);
            }
            agent.save()?;
            println!("new session {id}");
        }
        "resume" => {
            if rest.is_empty() {
                return Err("usage: /resume <session-id>".into());
            }
            let session = load_session(data_dir, rest)?;
            let kind = cli
                .provider
                .or_else(|| parse_provider(&session.provider))
                .ok_or_else(|| {
                    format!(
                        "session `{}` was saved with unknown provider `{}`; pass --provider",
                        session.id, session.provider
                    )
                })?;
            let base_url = cli
                .base_url
                .clone()
                .unwrap_or_else(|| kind.default_base_url().to_string());
            let key = read_key(cli, kind, &base_url)?;
            let provider = build_provider(kind, &base_url, key, cli.timeout);
            let model = cli.model.clone().unwrap_or_else(|| session.model.clone());
            let mut next =
                Agent::from_session(provider, kind.as_str(), session, data_dir.to_path_buf());
            next.model = model;
            apply_flags(&mut next, cli);
            next.cancel = cancel.clone();
            let id = next.session_id().unwrap_or("").to_string();
            *agent = next;
            println!("resumed session {id}");
        }
        "compress" => {
            let instruction = if rest.is_empty() {
                "Call the compress tool to fold the earliest compressible range of this conversation. Put the range and a short topic on the first line of the compress content, then the summary. Keep facts, decisions, file paths, error messages and open tasks. Do not compress anything else.".to_string()
            } else {
                format!(
                    "Call the compress tool for the range {rest}. Put `{rest}` and a short topic on the first line of the compress content, then the summary. Keep facts, decisions, file paths, error messages and open tasks. Do not compress anything else."
                )
            };
            run_turn(agent, &instruction, cancel, in_turn)?;
        }
        other => {
            return Err(format!("unknown command `/{other}` (try /help)"));
        }
    }
    Ok(())
}
