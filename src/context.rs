//! Conversation context with reversible compression.
//!
//! The original messages are never deleted. Two things can hide them from the
//! model: an `absorb` override (one message, replaced by a summary) and a
//! compressed block (a contiguous range of visible entries, replaced by a
//! block whose summary the model writes). Both stay searchable and restorable.

use crate::provider::{Message, ToolFunction, ToolSpec};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredMessage {
    pub seq: u64,
    pub message: Message,
}

/// One entry of the visible sequence. Blocks and messages are both entries,
/// so a range can be folded again on top of an existing block.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Entry {
    Message { seq: u64 },
    Block { block_id: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Block {
    pub id: String,
    pub start_ref: String,
    pub end_ref: String,
    pub start_seq: u64,
    pub end_seq: u64,
    pub topic: String,
    pub summary: String,
    /// The entries that were folded into this block, in order. Restoring the
    /// block puts these back in the visible sequence.
    pub children: Vec<Entry>,
    pub created_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Absorbed {
    pub seq: u64,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Context {
    #[serde(default)]
    pub originals: Vec<StoredMessage>,
    #[serde(default)]
    pub blocks: Vec<Block>,
    #[serde(default)]
    pub visible: Vec<Entry>,
    #[serde(default)]
    pub absorbed: Vec<Absorbed>,
    #[serde(default = "first_seq")]
    pub next_msg: u64,
    #[serde(default = "first_seq")]
    pub next_block: u64,
    #[serde(default)]
    pub context_window: Option<u64>,
    /// Set while the agent is executing the current assistant tool batch.
    /// Folding or absorbing that message would orphan its still-pending tool
    /// results, so it is refused.
    #[serde(skip)]
    pub protected_seq: Option<u64>,
}

fn first_seq() -> u64 {
    1
}

impl Default for Context {
    fn default() -> Self {
        Self {
            originals: Vec::new(),
            blocks: Vec::new(),
            visible: Vec::new(),
            absorbed: Vec::new(),
            next_msg: 1,
            next_block: 1,
            context_window: None,
            protected_seq: None,
        }
    }
}

pub fn message_ref(seq: u64) -> String {
    format!("m{seq:05}")
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

impl Context {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append an original message and make it visible. Returns its sequence.
    pub fn push(&mut self, message: Message) -> u64 {
        let seq = self.next_msg;
        self.next_msg += 1;
        self.originals.push(StoredMessage { seq, message });
        self.visible.push(Entry::Message { seq });
        seq
    }

    pub fn message_count(&self) -> usize {
        self.originals.len()
    }

    pub fn find_message(&self, seq: u64) -> Option<&StoredMessage> {
        self.originals.iter().find(|stored| stored.seq == seq)
    }

    pub fn find_block(&self, block_id: &str) -> Option<&Block> {
        self.blocks.iter().find(|block| block.id == block_id)
    }

    pub fn visible_message(&self, seq: u64) -> bool {
        self.visible
            .iter()
            .any(|entry| matches!(entry, Entry::Message { seq: s } if *s == seq))
    }

    pub fn visible_block(&self, block_id: &str) -> bool {
        self.visible
            .iter()
            .any(|entry| matches!(entry, Entry::Block { block_id: id } if id == block_id))
    }

    fn entry_span(&self, entry: &Entry) -> Option<(u64, u64)> {
        match entry {
            Entry::Message { seq } => Some((*seq, *seq)),
            Entry::Block { block_id } => self
                .find_block(block_id)
                .map(|block| (block.start_seq, block.end_seq)),
        }
    }

    /// The message list sent to the provider. Blocks and absorbed messages
    /// become `user` messages with an explicit label; no system role is ever
    /// produced here.
    pub fn render(&self) -> Vec<Message> {
        let mut out = Vec::new();
        for entry in &self.visible {
            match entry {
                Entry::Message { seq } => {
                    let Some(stored) = self.find_message(*seq) else {
                        continue;
                    };
                    if let Some(absorbed) = self.absorbed.iter().find(|item| item.seq == *seq) {
                        let label = format!(
                            "[absorbed {}]\n{}",
                            message_ref(*seq),
                            absorbed.summary
                        );
                        if stored.message.role == "tool" {
                            // Keep the tool role and id so the assistant tool
                            // call it answers stays valid.
                            out.push(Message::tool(
                                stored.message.tool_call_id.clone().unwrap_or_default(),
                                label,
                            ));
                        } else {
                            out.push(Message::user(label));
                        }
                    } else {
                        out.push(stored.message.clone());
                    }
                }
                Entry::Block { block_id } => {
                    if let Some(block) = self.find_block(block_id) {
                        let topic = if block.topic.is_empty() {
                            String::new()
                        } else {
                            format!(" {}", block.topic)
                        };
                        let text = format!(
                            "[compressed {}–{}{}]\n{}",
                            message_ref(block.start_seq),
                            message_ref(block.end_seq),
                            topic,
                            block.summary
                        );
                        out.push(Message::user(text));
                    }
                }
            }
        }
        out
    }

    pub fn estimated_tokens(&self) -> u64 {
        estimate_messages(&self.render())
    }

    pub fn compressible_ranges(&self) -> Vec<String> {
        let mut spans: Vec<(u64, u64)> = self
            .visible
            .iter()
            .filter_map(|entry| self.entry_span(entry))
            .collect();
        if spans.is_empty() {
            return Vec::new();
        }
        spans.sort_unstable();
        let mut runs: Vec<(u64, u64)> = Vec::new();
        for (start, end) in spans {
            match runs.last_mut() {
                Some((_, last_end)) if start <= *last_end + 1 => {
                    *last_end = (*last_end).max(end);
                }
                _ => runs.push((start, end)),
            }
        }
        runs.into_iter()
            .map(|(start, end)| format!("{}–{}", message_ref(start), message_ref(end)))
            .collect()
    }

    // ------------------------------------------------------------ tool specs

    /// The five context-management tools exposed to the model. They are
    /// handled inside the agent loop because they mutate the context; the
    /// regular tool registry never sees them.
    pub fn compression_specs() -> Vec<ToolSpec> {
        vec![
            tool_spec(
                "context_status",
                "Report the conversation context: estimated visible tokens, visible entries and blocks, and the compressible ranges.",
                json!({"type": "object", "properties": {}}),
            ),
            tool_spec(
                "compress",
                "Fold a visible range of the conversation into one compressed block whose summary you write. `content` is one or more sections; each section starts with a header line `m00150–m00220 topic` (endpoints are visible message refs mNNNNN or block refs bN) followed by the summary. Originals are kept for search_context and decompress. Ranges containing the current assistant message are refused and ranges are extended to keep an assistant tool call together with its results.",
                json!({
                    "type": "object",
                    "properties": {
                        "content": {"type": "string", "description": "One or more `start–end topic` header lines, each followed by its summary text."}
                    },
                    "required": ["content"]
                }),
            ),
            tool_spec(
                "decompress",
                "Restore one currently visible block bN back into the entries it was folded from.",
                json!({
                    "type": "object",
                    "properties": {
                        "block_id": {"type": "string", "description": "A visible block id such as b1."}
                    },
                    "required": ["block_id"]
                }),
            ),
            tool_spec(
                "absorb",
                "Replace one visible message mNNNNN with a short summary you write; the original stays stored and searchable. A tool-calling assistant message cannot be absorbed one by one: compress the whole tool exchange instead.",
                json!({
                    "type": "object",
                    "properties": {
                        "ref": {"type": "string", "description": "A visible message ref such as m00012."},
                        "summary": {"type": "string", "description": "Short replacement summary."}
                    },
                    "required": ["ref", "summary"]
                }),
            ),
            tool_spec(
                "search_context",
                "Search the stored original messages and all block/absorbed summaries for a case-insensitive substring. Returns matching refs, roles, and whether they are visible.",
                json!({
                    "type": "object",
                    "properties": {
                        "query": {"type": "string", "description": "Text to find."},
                        "limit": {"type": "integer", "description": "Maximum results (default 5)."}
                    },
                    "required": ["query"]
                }),
            ),
        ]
    }

    /// Apply a context tool. Returns `None` for names that are not context
    /// tools so the caller can fall back to the regular registry.
    pub fn handle_tool(&mut self, name: &str, args: &Value) -> Option<Result<String, String>> {
        match name {
            "context_status" => Some(Ok(self.status())),
            "compress" => Some(self.tool_compress(args)),
            "decompress" => Some(self.tool_decompress(args)),
            "absorb" => Some(self.tool_absorb(args)),
            "search_context" => Some(self.tool_search(args)),
            _ => None,
        }
    }

    fn tool_compress(&mut self, args: &Value) -> Result<String, String> {
        let content = string_arg(args, "content")?;
        self.compress_content(&content)
    }

    fn tool_decompress(&mut self, args: &Value) -> Result<String, String> {
        let block_id = string_arg(args, "block_id")?;
        self.decompress(&block_id)
    }

    fn tool_absorb(&mut self, args: &Value) -> Result<String, String> {
        let reference = string_arg(args, "ref")?;
        let summary = string_arg(args, "summary")?;
        let seq = self.parse_message_ref(&reference)?;
        self.absorb(seq, &summary)?;
        Ok(format!(
            "absorbed {} into a summary; the original is still searchable",
            message_ref(seq)
        ))
    }

    fn tool_search(&mut self, args: &Value) -> Result<String, String> {
        let query = string_arg(args, "query")?;
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(5)
            .clamp(1, 50) as usize;
        let results = self.search(&query, limit);
        if results.is_empty() {
            Ok(format!("no matches for `{query}`"))
        } else {
            Ok(results.join("\n"))
        }
    }

    // ------------------------------------------------------------ operations

    /// Parse one `content` document and fold every section in order.
    pub fn compress_content(&mut self, content: &str) -> Result<String, String> {
        let sections = parse_sections(content)?;
        let mut messages = Vec::new();
        for section in sections {
            messages.push(self.compress_range(
                &section.start_ref,
                &section.end_ref,
                &section.topic,
                &section.summary,
            )?);
        }
        Ok(messages.join("\n"))
    }

    /// Fold the visible range spanning `start_ref`..`end_ref` into one block.
    pub fn compress_range(
        &mut self,
        start_ref: &str,
        end_ref: &str,
        topic: &str,
        summary: &str,
    ) -> Result<String, String> {
        if summary.trim().is_empty() {
            return Err("block summary must not be empty".into());
        }
        let (mut start, mut end) = self.resolve_range(start_ref, end_ref)?;
        self.expand_range(&mut start, &mut end);
        if let Some(protected) = self.protected_seq {
            if protected >= start && protected <= end {
                return Err(
                    "cannot compress the current assistant message while its tool results are still pending; end the range before it"
                        .into(),
                );
            }
        }

        // The folded entries must be contiguous in the visible sequence.
        let mut first = None;
        let mut last = None;
        for (index, entry) in self.visible.iter().enumerate() {
            if let Some((a, b)) = self.entry_span(entry) {
                if a >= start && b <= end {
                    if first.is_none() {
                        first = Some(index);
                    }
                    last = Some(index);
                }
            }
        }
        let (Some(first), Some(last)) = (first, last) else {
            return Err(format!(
                "no visible entries fall inside {}–{}",
                message_ref(start),
                message_ref(end)
            ));
        };
        for index in first..=last {
            let Some((a, b)) = self.entry_span(&self.visible[index]) else {
                return Err("a block in the range is missing".into());
            };
            if a < start || b > end {
                return Err(format!(
                    "the range is not contiguous: entry {}–{} sits between the selected entries; widen the range to include it or reference the block",
                    message_ref(a),
                    message_ref(b)
                ));
            }
        }

        let id = format!("b{}", self.next_block);
        self.next_block += 1;
        let children: Vec<Entry> = self.visible[first..=last].to_vec();
        let block = Block {
            id: id.clone(),
            start_ref: message_ref(start),
            end_ref: message_ref(end),
            start_seq: start,
            end_seq: end,
            topic: topic.trim().to_string(),
            summary: summary.trim().to_string(),
            children,
            created_at: now_secs(),
        };
        let count = block.children.len();
        self.blocks.push(block);
        self.visible
            .splice(first..=last, [Entry::Block { block_id: id.clone() }]);
        Ok(format!(
            "compressed {}–{} into {id} ({count} entries folded); use decompress to restore or search_context to find the originals",
            message_ref(start),
            message_ref(end)
        ))
    }

    /// Resolve a `mNNNNN` or `bN` reference to its inclusive sequence span.
    fn resolve_range(&self, start_ref: &str, end_ref: &str) -> Result<(u64, u64), String> {
        let (start, _) = self.ref_span(start_ref.trim())?;
        let (_, end) = self.ref_span(end_ref.trim())?;
        if start > end {
            return Err(format!(
                "range start {start_ref} is after range end {end_ref}"
            ));
        }
        Ok((start, end))
    }

    fn ref_span(&self, reference: &str) -> Result<(u64, u64), String> {
        if reference.starts_with('m') {
            let seq = self.parse_message_ref(reference)?;
            if !self.visible_message(seq) {
                return Err(format!(
                    "{reference} is not visible: it is inside a compressed block; reference the block id instead (or decompress it)"
                ));
            }
            Ok((seq, seq))
        } else if reference.starts_with('b') {
            if !is_ref(reference) {
                return Err(format!("invalid block ref `{reference}`"));
            }
            let Some(block) = self.find_block(reference) else {
                return Err(format!("unknown block `{reference}`"));
            };
            if !self.visible_block(reference) {
                return Err(format!(
                    "block {reference} is not currently visible; decompress its parent block first"
                ));
            }
            Ok((block.start_seq, block.end_seq))
        } else {
            Err(format!(
                "invalid ref `{reference}`; expected mNNNNN or bN"
            ))
        }
    }

    fn parse_message_ref(&self, reference: &str) -> Result<u64, String> {
        if !is_ref(reference) || !reference.starts_with('m') {
            return Err(format!(
                "invalid message ref `{reference}`; expected mNNNNN"
            ));
        }
        let seq: u64 = reference[1..]
            .parse()
            .map_err(|_| format!("invalid message ref `{reference}`"))?;
        if self.find_message(seq).is_none() {
            return Err(format!("unknown message `{reference}`"));
        }
        Ok(seq)
    }

    /// Widen a range so it never cuts through an existing block or an
    /// assistant tool-call exchange.
    fn expand_range(&self, start: &mut u64, end: &mut u64) {
        loop {
            let mut changed = false;
            for entry in &self.visible {
                if let Some((a, b)) = self.entry_span(entry) {
                    if overlaps(*start, *end, a, b) && !contains(a, b, *start, *end) {
                        let new_start = (*start).min(a);
                        let new_end = (*end).max(b);
                        if new_start != *start || new_end != *end {
                            *start = new_start;
                            *end = new_end;
                            changed = true;
                        }
                    }
                }
            }
            for (a, b) in self.tool_groups() {
                if overlaps(*start, *end, a, b) && !contains(a, b, *start, *end) {
                    let new_start = (*start).min(a);
                    let new_end = (*end).max(b);
                    if new_start != *start || new_end != *end {
                        *start = new_start;
                        *end = new_end;
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }
    }

    /// [assistant tool call .. last contiguous tool result] spans.
    fn tool_groups(&self) -> Vec<(u64, u64)> {
        let mut groups = Vec::new();
        let mut index = 0;
        while index < self.originals.len() {
            let stored = &self.originals[index];
            let is_call = stored.message.role == "assistant"
                && stored
                    .message
                    .tool_calls
                    .as_ref()
                    .map(|calls| !calls.is_empty())
                    .unwrap_or(false);
            if is_call {
                let start = stored.seq;
                let mut end = start;
                let mut next = index + 1;
                while next < self.originals.len() && self.originals[next].message.role == "tool" {
                    end = self.originals[next].seq;
                    next += 1;
                }
                groups.push((start, end));
                index = next;
            } else {
                index += 1;
            }
        }
        groups
    }

    pub fn absorb(&mut self, seq: u64, summary: &str) -> Result<(), String> {
        if summary.trim().is_empty() {
            return Err("summary must not be empty".into());
        }
        if self.protected_seq == Some(seq) {
            return Err("cannot absorb the current assistant message".into());
        }
        let Some(stored) = self.find_message(seq) else {
            return Err(format!("unknown message {}", message_ref(seq)));
        };
        if !self.visible_message(seq) {
            return Err(format!(
                "{} is not visible; decompress its block first",
                message_ref(seq)
            ));
        }
        if stored.message.role == "assistant" && stored.message.tool_calls.is_some() {
            return Err(format!(
                "{} is a tool-calling assistant message; use compress on the whole tool exchange",
                message_ref(seq)
            ));
        }
        if let Some(existing) = self.absorbed.iter_mut().find(|item| item.seq == seq) {
            existing.summary = summary.trim().to_string();
        } else {
            self.absorbed.push(Absorbed {
                seq,
                summary: summary.trim().to_string(),
            });
        }
        Ok(())
    }

    pub fn decompress(&mut self, block_id: &str) -> Result<String, String> {
        let Some(position) = self
            .visible
            .iter()
            .position(|entry| matches!(entry, Entry::Block { block_id: id } if id == block_id))
        else {
            return Err(format!("block `{block_id}` is not currently visible"));
        };
        let Some(block) = self.find_block(block_id).cloned() else {
            return Err(format!("unknown block `{block_id}`"));
        };
        let restored: Vec<String> = block
            .children
            .iter()
            .map(|entry| match entry {
                Entry::Message { seq } => message_ref(*seq),
                Entry::Block { block_id } => block_id.clone(),
            })
            .collect();
        self.visible.splice(position..=position, block.children);
        Ok(format!(
            "decompressed {block_id} into {} entries: {}",
            restored.len(),
            restored.join(", ")
        ))
    }

    pub fn search(&self, query: &str, limit: usize) -> Vec<String> {
        let needle = query.to_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        let mut found: Vec<(u64, String)> = Vec::new();
        for stored in &self.originals {
            let text = searchable_text(&stored.message);
            if let Some(snippet) = find_snippet(&text, query, &needle) {
                let state = if self.visible_message(stored.seq) {
                    if self.absorbed.iter().any(|item| item.seq == stored.seq) {
                        "visible, absorbed"
                    } else {
                        "visible"
                    }
                } else {
                    "hidden"
                };
                found.push((
                    stored.seq,
                    format!(
                        "{} [{} {}]: {snippet}",
                        message_ref(stored.seq),
                        stored.message.role,
                        state
                    ),
                ));
            }
        }
        for block in &self.blocks {
            let text = format!("{} {}", block.topic, block.summary);
            if let Some(snippet) = find_snippet(&text, query, &needle) {
                let state = if self.visible_block(&block.id) {
                    "visible"
                } else {
                    "hidden"
                };
                found.push((
                    block.start_seq,
                    format!(
                        "{} [block {}, {}–{}, {state}]: {snippet}",
                        block.id, block.topic, block.start_ref, block.end_ref
                    ),
                ));
            }
        }
        found.sort_by_key(|(seq, _)| *seq);
        found.truncate(limit);
        found.into_iter().map(|(_, line)| line).collect()
    }

    pub fn status(&self) -> String {
        let rendered = self.render();
        let tokens = estimate_messages(&rendered);
        let messages = self
            .visible
            .iter()
            .filter(|entry| matches!(entry, Entry::Message { .. }))
            .count();
        let blocks = self.visible.len() - messages;
        let mut lines = Vec::new();
        lines.push(format!("estimated visible tokens: ~{tokens} (chars/4)"));
        match self.context_window {
            Some(window) if window > 0 => lines.push(format!(
                "context window: {window} (~{}% used)",
                tokens.saturating_mul(100) / window
            )),
            _ => lines.push("context window: not set".into()),
        }
        lines.push(format!(
            "visible entries: {} ({messages} messages, {blocks} blocks)",
            self.visible.len()
        ));
        lines.push(format!(
            "stored originals: {} messages; blocks: {}",
            self.originals.len(),
            self.blocks.len()
        ));
        let ranges = self.compressible_ranges();
        if ranges.is_empty() {
            lines.push("compressible range: none".into());
        } else {
            lines.push(format!("compressible range: {}", ranges.join(", ")));
        }
        for entry in &self.visible {
            if let Entry::Block { block_id } = entry {
                if let Some(block) = self.find_block(block_id) {
                    let topic = if block.topic.is_empty() {
                        String::new()
                    } else {
                        format!(" ({})", block.topic)
                    };
                    lines.push(format!(
                        "block {}: {}–{} {}{topic}",
                        block.id, block.start_ref, block.end_ref, block.summary
                    ));
                }
            }
        }
        lines.join("\n")
    }
}

// ------------------------------------------------------------ helpers

fn string_arg(args: &Value, key: &str) -> Result<String, String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("missing string argument `{key}`"))
}

fn tool_spec(name: &str, description: &str, parameters: Value) -> ToolSpec {
    ToolSpec {
        kind: "function",
        function: ToolFunction {
            name: name.to_string(),
            description: description.to_string(),
            parameters,
        },
    }
}

fn is_ref(value: &str) -> bool {
    let mut chars = value.chars();
    match chars.next() {
        Some('m') | Some('b') => {}
        _ => return false,
    }
    let rest = &value[1..];
    !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit())
}

fn overlaps(a_start: u64, a_end: u64, b_start: u64, b_end: u64) -> bool {
    a_start <= b_end && b_start <= a_end
}

fn contains(inner_start: u64, inner_end: u64, outer_start: u64, outer_end: u64) -> bool {
    inner_start >= outer_start && inner_end <= outer_end
}

struct Section {
    start_ref: String,
    end_ref: String,
    topic: String,
    summary: String,
}

/// Parse a `compress` tool document: one header line per section, the lines
/// under it being that section's summary.
fn parse_sections(content: &str) -> Result<Vec<Section>, String> {
    let mut sections: Vec<(String, String, String, Vec<String>)> = Vec::new();
    let mut current: Option<(String, String, String, Vec<String>)> = None;
    for raw in content.lines() {
        if let Some((start, end, topic)) = parse_header(raw) {
            if let Some((s, e, t, lines)) = current.take() {
                sections.push((s, e, t, lines));
            }
            current = Some((start, end, topic, Vec::new()));
        } else if let Some((_, _, _, lines)) = current.as_mut() {
            lines.push(raw.to_string());
        } else if !raw.trim().is_empty() {
            return Err(
                "compressed content must start with a header line like `m00001–m00010 topic`"
                    .into(),
            );
        }
    }
    if let Some((s, e, t, lines)) = current.take() {
        sections.push((s, e, t, lines));
    }
    let sections: Vec<Section> = sections
        .into_iter()
        .map(|(start_ref, end_ref, topic, lines)| Section {
            start_ref,
            end_ref,
            topic,
            summary: lines.join("\n").trim().to_string(),
        })
        .collect();
    if sections.is_empty() {
        return Err("no block headers found in compressed content".into());
    }
    for section in &sections {
        if section.summary.is_empty() {
            return Err(format!(
                "block {}–{} has no summary text below its header",
                section.start_ref, section.end_ref
            ));
        }
    }
    Ok(sections)
}

fn parse_header(line: &str) -> Option<(String, String, String)> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    let separator = line
        .char_indices()
        .find(|(_, c)| matches!(c, '–' | '—' | '-'))?
        .0;
    let start = line[..separator].trim();
    if !is_ref(start) {
        return None;
    }
    let rest = line[separator..].trim_start_matches(['–', '—', '-', ' ', '\t']);
    let mut parts = rest.splitn(2, char::is_whitespace);
    let end = parts.next().unwrap_or("").trim();
    if !is_ref(end) {
        return None;
    }
    let topic = parts.next().unwrap_or("").trim().to_string();
    Some((start.to_string(), end.to_string(), topic))
}

fn searchable_text(message: &Message) -> String {
    let mut text = String::new();
    if let Some(content) = &message.content {
        text.push_str(content);
    }
    if let Some(calls) = &message.tool_calls {
        for call in calls {
            text.push('\n');
            text.push_str(&call.function.name);
            text.push(' ');
            text.push_str(&call.function.arguments.to_string());
        }
    }
    text
}

fn find_snippet(text: &str, query: &str, needle: &str) -> Option<String> {
    let lower = text.to_lowercase();
    let position = lower.find(needle)?;
    let char_position = lower[..position].chars().count();
    let chars: Vec<char> = text.chars().collect();
    let total = chars.len();
    let start = char_position.saturating_sub(40);
    let end = (char_position + query.chars().count() + 80).min(total);
    let mut snippet: String = chars[start..end].iter().collect();
    if start > 0 {
        snippet.insert(0, '…');
    }
    if end < total {
        snippet.push('…');
    }
    Some(snippet.replace('\n', "\\n"))
}

pub fn estimate_messages(messages: &[Message]) -> u64 {
    let chars: usize = messages
        .iter()
        .map(|message| {
            let mut size = message.role.chars().count()
                + message
                    .content
                    .as_ref()
                    .map(|text| text.chars().count())
                    .unwrap_or(0);
            if let Some(calls) = &message.tool_calls {
                size += serde_json::to_string(calls)
                    .map(|text| text.chars().count())
                    .unwrap_or(0);
            }
            size + 8
        })
        .sum();
    (chars / 4) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed(context: &mut Context, count: usize) {
        for index in 0..count {
            context.push(Message::user(format!("message {index}")));
        }
    }

    #[test]
    fn render_has_no_system_role() {
        let mut context = Context::new();
        context.push(Message::user("hi"));
        context.push(Message::assistant(Some("hello".into()), None));
        let rendered = context.render();
        assert!(rendered.iter().all(|message| message.role != "system"));
        assert_eq!(rendered.len(), 2);
    }

    #[test]
    fn compress_and_decompress_round_trip() {
        let mut context = Context::new();
        seed(&mut context, 6);
        let result = context
            .compress_content("m00001–m00003 first\nSummary of the first three.")
            .unwrap();
        assert!(result.contains("b1"));
        assert_eq!(context.visible.len(), 4);
        let rendered = context.render();
        assert_eq!(rendered[0].role, "user");
        assert!(rendered[0]
            .content
            .as_ref()
            .unwrap()
            .starts_with("[compressed m00001–m00003 first]"));
        assert!(context.search("first three", 5)[0].contains("block"));
        let restored = context.decompress("b1").unwrap();
        assert!(restored.contains("m00001"));
        assert_eq!(context.visible.len(), 6);
        assert_eq!(context.render().len(), 6);
    }

    #[test]
    fn nested_compress_and_single_layer_decompress() {
        let mut context = Context::new();
        seed(&mut context, 4);
        context
            .compress_content("m00001–m00002 a\nfirst")
            .unwrap();
        context
            .compress_content("b1–m00004 b\nsecond")
            .unwrap();
        assert_eq!(context.visible.len(), 1);
        let block = context.find_block("b2").unwrap();
        assert!(block.children.iter().any(|entry| matches!(entry, Entry::Block { block_id } if block_id == "b1")));
        context.decompress("b2").unwrap();
        assert_eq!(context.visible.len(), 3);
        assert!(context.visible_block("b1"));
    }

    #[test]
    fn compress_refuses_to_split_tool_exchange() {
        let mut context = Context::new();
        context.push(Message::user("run"));
        let assistant = Message::assistant(
            None,
            Some(vec![crate::provider::ToolCall {
                id: "c1".into(),
                kind: "function".into(),
                function: crate::provider::FunctionCall {
                    name: "read".into(),
                    arguments: json!({"path": "x"}),
                },
            }]),
        );
        context.push(assistant);
        context.push(Message::tool("c1", "contents"));
        context.push(Message::user("next"));
        let result = context
            .compress_content("m00002–m00003 call\nsummary")
            .unwrap();
        assert!(result.contains("m00002–m00003"));
        // Assistant and tool result were folded together.
        assert_eq!(context.visible.len(), 3);
    }

    #[test]
    fn absorb_keeps_tool_role() {
        let mut context = Context::new();
        context.push(Message::user("run"));
        context.push(Message::assistant(
            None,
            Some(vec![crate::provider::ToolCall {
                id: "c1".into(),
                kind: "function".into(),
                function: crate::provider::FunctionCall {
                    name: "read".into(),
                    arguments: json!({"path": "x"}),
                },
            }]),
        ));
        context.push(Message::tool("c1", "a very long tool output"));
        context.absorb(3, "short").unwrap();
        let rendered = context.render();
        assert_eq!(rendered[2].role, "tool");
        assert_eq!(rendered[2].tool_call_id.as_deref(), Some("c1"));
        assert!(rendered[2].content.as_ref().unwrap().contains("short"));
        // Absorbing the tool-calling assistant is refused.
        assert!(context.absorb(2, "nope").is_err());
    }

    #[test]
    fn protected_message_cannot_be_folded() {
        let mut context = Context::new();
        seed(&mut context, 3);
        context.protected_seq = Some(3);
        let error = context
            .compress_content("m00001–m00003 all\nsummary")
            .unwrap_err();
        assert!(error.contains("pending"));
        context
            .compress_content("m00001–m00002 first\nsummary")
            .unwrap();
        assert_eq!(context.visible.len(), 2);
    }

    #[test]
    fn search_finds_originals_hidden_in_blocks() {
        let mut context = Context::new();
        context.push(Message::user("the secret token is abc"));
        context.push(Message::user("other"));
        context
            .compress_content("m00001–m00002 all\nsummary")
            .unwrap();
        let results = context.search("secret", 5);
        assert_eq!(results.len(), 1);
        assert!(results[0].contains("hidden"));
        assert!(context.status().contains("m00001–m00002"));
    }
}
