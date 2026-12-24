//! The tool loop. There is no system prompt here: the model only sees the
//! user's messages, its own tool calls, tool results and compressed blocks.

use crate::context::{now_secs, Context};
use crate::provider::{ChatRequest, Message, Provider, StreamEvent};
use crate::session::{save_session, SessionFile, SCHEMA_VERSION};
use crate::tools::ToolRegistry;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[derive(Debug, Clone)]
pub enum Event {
    /// A streamed text delta from the assistant.
    Text(String),
    ToolCall {
        name: String,
        arguments: Value,
    },
    ToolResult {
        name: String,
        content: String,
        ok: bool,
    },
    Done {
        message: Message,
        steps: usize,
    },
}

#[derive(Debug, Clone)]
pub struct SessionRef {
    pub data_dir: PathBuf,
    pub id: String,
    pub created_at: u64,
}

pub struct Agent {
    pub provider: Box<dyn Provider>,
    pub provider_name: String,
    pub model: String,
    pub tools: ToolRegistry,
    pub context: Context,
    pub max_steps: usize,
    pub stream: bool,
    pub max_tokens: Option<u32>,
    pub cancel: Arc<AtomicBool>,
    pub session: Option<SessionRef>,
}

impl Agent {
    pub fn new(provider: Box<dyn Provider>, provider_name: &str, model: &str) -> Self {
        Self {
            provider,
            provider_name: provider_name.to_string(),
            model: model.to_string(),
            tools: ToolRegistry::pi_tools(),
            context: Context::new(),
            max_steps: 50,
            stream: true,
            max_tokens: None,
            cancel: Arc::new(AtomicBool::new(false)),
            session: None,
        }
    }

    /// Rebuild an agent from a stored session. The caller builds the provider
    /// for the session's provider kind.
    pub fn from_session(
        provider: Box<dyn Provider>,
        provider_name: &str,
        session: SessionFile,
        data_dir: PathBuf,
    ) -> Self {
        let mut agent = Self::new(provider, provider_name, &session.model);
        agent.context = session.context;
        agent.session = Some(SessionRef {
            data_dir,
            id: session.id,
            created_at: session.created_at,
        });
        agent
    }

    /// Attach a fresh session id and clear the conversation.
    pub fn start_new_session(&mut self, data_dir: PathBuf, id: String) {
        self.context = Context::new();
        self.session = Some(SessionRef {
            data_dir,
            id,
            created_at: now_secs(),
        });
    }

    pub fn session_id(&self) -> Option<&str> {
        self.session.as_ref().map(|session| session.id.as_str())
    }

    pub fn save(&self) -> Result<(), String> {
        let Some(session) = &self.session else {
            return Ok(());
        };
        let file = SessionFile {
            schema: SCHEMA_VERSION,
            id: session.id.clone(),
            provider: self.provider_name.clone(),
            model: self.model.clone(),
            created_at: session.created_at,
            updated_at: now_secs(),
            context: self.context.clone(),
        };
        save_session(&session.data_dir, &file)
    }

    /// Run one user input to completion (final assistant answer or error).
    pub fn run(
        &mut self,
        input: &str,
        emit: &mut dyn FnMut(Event),
    ) -> Result<(), String> {
        let input = input.trim();
        if input.is_empty() {
            return Err("empty input".into());
        }
        self.context.push(Message::user(input));
        self.save()?;

        let mut steps = 0;
        while steps < self.max_steps {
            steps += 1;
            if self.cancel.load(Ordering::SeqCst) {
                return Err("cancelled".into());
            }

            let messages = self.context.render();
            let mut specs = self.tools.specs();
            specs.extend(Context::compression_specs());
            let cancel = self.cancel.clone();
            let mut streamed_text = String::new();
            let response = self.provider.chat(
                ChatRequest {
                    model: &self.model,
                    messages: &messages,
                    tools: &specs,
                    stream: self.stream,
                    max_tokens: self.max_tokens,
                    cancel: &cancel,
                },
                &mut |event| match event {
                    StreamEvent::TextDelta(text) => {
                        streamed_text.push_str(&text);
                        emit(Event::Text(text));
                    }
                },
            );
            let assistant = match response {
                Ok(message) => message,
                Err(error) => {
                    self.context.protected_seq = None;
                    return Err(error);
                }
            };
            // Non-streaming responses never went through the delta callback.
            if streamed_text.is_empty() {
                if let Some(content) = &assistant.content {
                    if !content.is_empty() {
                        emit(Event::Text(content.clone()));
                    }
                }
            }

            let calls = assistant.tool_calls.clone().unwrap_or_default();
            let assistant_seq = self.context.push(assistant.clone());
            self.save()?;
            if calls.is_empty() {
                emit(Event::Done {
                    message: assistant,
                    steps,
                });
                return Ok(());
            }

            // Protect the assistant message whose tool results are still
            // pending: a compression tool call inside this batch must not fold
            // it or the tool messages would be orphaned.
            self.context.protected_seq = Some(assistant_seq);
            for call in &calls {
                if self.cancel.load(Ordering::SeqCst) {
                    self.context.protected_seq = None;
                    return Err("cancelled".into());
                }
                let name = call.function.name.clone();
                let arguments = call.function.arguments.clone();
                emit(Event::ToolCall {
                    name: name.clone(),
                    arguments: arguments.clone(),
                });
                let result = match call.function.arguments_json() {
                    Ok(args) => match self.context.handle_tool(&name, &args) {
                        Some(result) => result,
                        None => self.tools.call(&name, &args),
                    },
                    Err(error) => Err(error),
                };
                let (content, ok) = match result {
                    Ok(text) => (text, true),
                    Err(error) => (format!("error: {error}"), false),
                };
                emit(Event::ToolResult {
                    name: name.clone(),
                    content: content.clone(),
                    ok,
                });
                self.context.push(Message::tool(call.id.clone(), content));
            }
            self.context.protected_seq = None;
            self.save()?;
        }

        self.context.protected_seq = None;
        Err(format!(
            "stopped after {} steps without a final answer (raise --max-steps)",
            self.max_steps
        ))
    }
}
