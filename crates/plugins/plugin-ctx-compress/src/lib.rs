//! `plugin-ctx-compress` — reversible context compression for mini-harness v0.2.
//!
//! Reversible context compression exposed as a plugin.
//! The original messages are never deleted: they live in `raw` (seq → message)
//! and stay searchable. Two things hide them from the model:
//!
//! * an `absorb` override (one message replaced by a summary), and
//! * a compressed block (a contiguous range of visible entries replaced by a
//!   block whose summary the model writes).
//!
//! The plugin subscribes to the `context` event, refreshes `raw` from the
//! non-null `messageSeqs`, projects the visible entries (blocks/absorbed) and
//! returns the rewritten message list. State is persisted atomically to
//! `<data_dir>/plugins/ctx-compress/<sessionId>.json` after every mutation and
//! raw refresh (skipped when `sessionId` is empty); an unreadable or corrupt
//! state file is moved aside to `<path>.corrupt` and a fresh state is started.

use mini_harness_plugin_sdk::{
    run as sdk_run, Ctx, EventOutcome, Host, Init, InitReply, Plugin, ToolCall, ToolDef, ToolOutcome,
};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

/// One entry of the visible sequence. Blocks and messages are both entries,
/// so a range can be folded again on top of an existing block.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Entry {
    Message { seq: u64 },
    Block { block_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Block {
    id: String,
    start_ref: String,
    end_ref: String,
    start_seq: u64,
    end_seq: u64,
    topic: String,
    summary: String,
    /// The entries that were folded into this block, in order. Restoring the
    /// block puts these back in the visible sequence.
    children: Vec<Entry>,
    created_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Absorbed {
    seq: u64,
    summary: String,
}

/// Persistent state of the compression plugin for one session.
#[derive(Debug, Clone, PartialEq)]
struct ContextState {
    /// Original messages by seq; refreshed from `context` events.
    raw: BTreeMap<u64, Value>,
    blocks: Vec<Block>,
    /// Top-level visible entries (blocks and messages), in model order.
    visible: Vec<Entry>,
    absorbed: Vec<Absorbed>,
    next_block: u64,
    /// Last context window reported by the kernel (`usage.contextWindow`).
    context_window: Option<u64>,
    /// Set while the agent is executing the current assistant tool batch.
    /// Folding or absorbing that message would orphan its still-pending tool
    /// results, so it is refused. Not persisted; the plugin cannot see
    /// the in-flight assistant message from `context` events, so this stays
    /// `None` at runtime and exists for tests.
    protected_seq: Option<u64>,
}

impl Default for ContextState {
    fn default() -> Self {
        Self::new()
    }
}

impl ContextState {
    fn new() -> Self {
        Self {
            raw: BTreeMap::new(),
            blocks: Vec::new(),
            visible: Vec::new(),
            absorbed: Vec::new(),
            next_block: 1,
            context_window: None,
            protected_seq: None,
        }
    }

    /// Append an original message and make it visible. Returns its sequence.
    /// Used by unit tests (the runtime fills `raw` from `context` events).
    #[cfg(test)]
    fn push(&mut self, message: Value) -> u64 {
        let seq = self.raw.keys().next_back().copied().unwrap_or(0) + 1;
        self.raw.insert(seq, message);
        self.visible.push(Entry::Message { seq });
        seq
    }

    fn find_message(&self, seq: u64) -> Option<&Value> {
        self.raw.get(&seq)
    }

    fn find_block(&self, block_id: &str) -> Option<&Block> {
        self.blocks.iter().find(|block| block.id == block_id)
    }

    /// The message that must not be folded or absorbed right now: an explicit
    /// protected seq (tests) or, at runtime, a trailing tool-calling assistant
    /// message whose tool results have not been recorded yet.
    fn effective_protected_seq(&self) -> Option<u64> {
        if self.protected_seq.is_some() {
            return self.protected_seq;
        }
        let (seq, message) = self.raw.iter().next_back()?;
        if message_role(message) == "assistant" && has_tool_calls(message) {
            Some(*seq)
        } else {
            None
        }
    }

    fn visible_message(&self, seq: u64) -> bool {
        self.visible
            .iter()
            .any(|entry| matches!(entry, Entry::Message { seq: s } if *s == seq))
    }

    fn visible_block(&self, block_id: &str) -> bool {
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

    /// All original message seqs hidden beneath a block (including nested
    /// blocks), in fold order.
    fn block_leaf_seqs(&self, block_id: &str) -> Vec<u64> {
        let mut out = Vec::new();
        let mut visited = BTreeSet::new();
        self.collect_leaf_seqs(block_id, &mut out, &mut visited);
        out
    }

    fn collect_leaf_seqs(&self, block_id: &str, out: &mut Vec<u64>, visited: &mut BTreeSet<String>) {
        if !visited.insert(block_id.to_string()) {
            return;
        }
        let Some(block) = self.find_block(block_id) else {
            return;
        };
        for child in &block.children {
            match child {
                Entry::Message { seq } => out.push(*seq),
                Entry::Block { block_id } => self.collect_leaf_seqs(block_id, out, visited),
            }
        }
    }

    // ------------------------------------------------------------ context event

    /// Apply one `context` event: keep the leading contiguous null-seq prefix,
    /// refresh `raw` from the remaining non-null seqs, reconcile the visible
    /// entries with the current message list and return the projected list
    /// (`prefix + render(visible)`).
    fn apply_context(&mut self, messages: &[Value], seqs: &[Option<u64>]) -> Vec<Value> {
        let mut prefix_len = 0;
        while prefix_len < messages.len() && seqs.get(prefix_len).cloned().flatten().is_none() {
            prefix_len += 1;
        }
        let mut base_seqs: Vec<u64> = Vec::new();
        let mut seen: BTreeSet<u64> = BTreeSet::new();
        for index in prefix_len..messages.len() {
            if let Some(seq) = seqs.get(index).cloned().flatten() {
                self.raw.insert(seq, messages[index].clone());
                if seen.insert(seq) {
                    base_seqs.push(seq);
                }
            }
        }
        // Nothing but a null-seq prefix (e.g. a kernel compaction summary):
        // pass the messages through untouched and keep the stored state.
        if base_seqs.is_empty() {
            return messages.to_vec();
        }
        base_seqs.sort_unstable();
        self.reconcile_visible(&base_seqs);
        let mut visible: Vec<Value> = messages[..prefix_len].to_vec();
        visible.extend(self.render());
        visible
    }

    /// Rebuild the top-level visible sequence from `base_seqs` and the blocks
    /// that are currently visible. Messages no longer present in the context
    /// (e.g. dropped by kernel compaction) are removed; blocks whose folded
    /// messages are all gone are hidden; new messages are appended in seq order
    /// and blocks are re-inserted at the position of their first folded seq.
    fn reconcile_visible(&mut self, base_seqs: &[u64]) {
        let base_set: BTreeSet<u64> = base_seqs.iter().copied().collect();

        // Only blocks already at the top level and still backed by at least
        // one message in the current context remain active.
        let mut leaf_owner: BTreeMap<u64, String> = BTreeMap::new();
        for entry in &self.visible {
            if let Entry::Block { block_id } = entry {
                let leaves = self.block_leaf_seqs(block_id);
                if leaves.iter().any(|seq| base_set.contains(seq)) {
                    for seq in leaves {
                        leaf_owner.entry(seq).or_insert_with(|| block_id.clone());
                    }
                }
            }
        }

        let mut emitted_blocks: BTreeSet<String> = BTreeSet::new();
        let mut visible: Vec<Entry> = Vec::new();
        for seq in base_seqs {
            if let Some(owner) = leaf_owner.get(seq) {
                if emitted_blocks.insert(owner.clone()) {
                    visible.push(Entry::Block {
                        block_id: owner.clone(),
                    });
                }
                continue;
            }
            visible.push(Entry::Message { seq: *seq });
        }
        self.visible = visible;
    }

    /// The message list produced by the compression layer (without any
    /// null-seq prefix). Blocks and absorbed messages become `user` messages
    /// with an explicit label; no system role is ever produced here.
    fn render(&self) -> Vec<Value> {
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
                        if message_role(stored) == "tool" {
                            // Keep the tool role and id so the assistant tool
                            // call it answers stays valid.
                            let tool_call_id = stored
                                .get("tool_call_id")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            out.push(json!({
                                "role": "tool",
                                "content": label,
                                "tool_call_id": tool_call_id,
                            }));
                        } else {
                            out.push(json!({"role": "user", "content": label}));
                        }
                    } else {
                        out.push(stored.clone());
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
                        out.push(json!({"role": "user", "content": text}));
                    }
                }
            }
        }
        out
    }

    fn estimated_tokens(&self) -> u64 {
        estimate_messages(&self.render())
    }

    fn compressible_ranges(&self) -> Vec<String> {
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

    // ------------------------------------------------------------ tool handlers

    fn handle_tool(&mut self, name: &str, args: &Value) -> Option<Result<String, String>> {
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

    /// Parse one `content` document and fold every section in order. The
    /// document is applied all-or-nothing: a bad later section must not leave
    /// earlier sections folded.
    fn compress_content(&mut self, content: &str) -> Result<String, String> {
        let sections = parse_sections(content)?;
        let snapshot = self.clone();
        let mut messages = Vec::new();
        for section in sections {
            match self.compress_range(
                &section.start_ref,
                &section.end_ref,
                &section.topic,
                &section.summary,
            ) {
                Ok(message) => messages.push(message),
                Err(error) => {
                    *self = snapshot;
                    return Err(error);
                }
            }
        }
        Ok(messages.join("\n"))
    }

    /// Fold the visible range spanning `start_ref`..`end_ref` into one block.
    fn compress_range(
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
        if let Some(protected) = self.effective_protected_seq() {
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
        let originals: Vec<(u64, &Value)> = self.raw.iter().map(|(seq, msg)| (*seq, msg)).collect();
        let mut groups = Vec::new();
        let mut index = 0;
        while index < originals.len() {
            let (seq, message) = originals[index];
            let is_call = message_role(message) == "assistant" && has_tool_calls(message);
            if is_call {
                let start = seq;
                let mut end = start;
                let mut next = index + 1;
                while next < originals.len() && message_role(originals[next].1) == "tool" {
                    end = originals[next].0;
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

    fn absorb(&mut self, seq: u64, summary: &str) -> Result<(), String> {
        if summary.trim().is_empty() {
            return Err("summary must not be empty".into());
        }
        if self.effective_protected_seq() == Some(seq) {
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
        if message_role(stored) == "assistant" && has_tool_calls(stored) {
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

    fn decompress(&mut self, block_id: &str) -> Result<String, String> {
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

    fn search(&self, query: &str, limit: usize) -> Vec<String> {
        let needle = query.to_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        let mut found: Vec<(u64, String)> = Vec::new();
        for (seq, stored) in &self.raw {
            let text = searchable_text(stored);
            let mut hit = find_snippet(&text, query, &needle);
            if hit.is_none() {
                // Also search the absorbed summary stored for this message.
                if let Some(absorbed) = self.absorbed.iter().find(|item| item.seq == *seq) {
                    hit = find_snippet(&absorbed.summary, query, &needle);
                }
            }
            if let Some(snippet) = hit {
                let state = if self.visible_message(*seq) {
                    if self.absorbed.iter().any(|item| item.seq == *seq) {
                        "visible, absorbed"
                    } else {
                        "visible"
                    }
                } else {
                    "hidden"
                };
                found.push((
                    *seq,
                    format!(
                        "{} [{} {}]: {snippet}",
                        message_ref(*seq),
                        message_role(stored),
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

    fn status(&self) -> String {
        let tokens = self.estimated_tokens();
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
            "stored originals: {} messages; blocks: {}; absorbed: {}",
            self.raw.len(),
            self.blocks.len(),
            self.absorbed.len()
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

    // ------------------------------------------------------------ persistence

    fn to_value(&self) -> Value {
        let mut raw = Map::new();
        for (seq, message) in &self.raw {
            raw.insert(seq.to_string(), message.clone());
        }
        json!({
            "schema": 1,
            "raw": Value::Object(raw),
            "blocks": self.blocks.iter().map(block_to_value).collect::<Vec<_>>(),
            "visible": self.visible.iter().map(entry_to_value).collect::<Vec<_>>(),
            "absorbed": self
                .absorbed
                .iter()
                .map(|item| json!({"seq": item.seq, "summary": item.summary}))
                .collect::<Vec<_>>(),
            "next_block": self.next_block,
            "contextWindow": self.context_window,
        })
    }

    fn from_value(value: &Value) -> ContextState {
        let mut state = ContextState::new();
        if let Some(raw) = value.get("raw").and_then(Value::as_object) {
            for (key, message) in raw {
                if let Ok(seq) = key.parse::<u64>() {
                    state.raw.insert(seq, message.clone());
                }
            }
        }
        if let Some(blocks) = value.get("blocks").and_then(Value::as_array) {
            state.blocks = blocks.iter().filter_map(block_from_value).collect();
        }
        if let Some(visible) = value.get("visible").and_then(Value::as_array) {
            state.visible = visible.iter().filter_map(entry_from_value).collect();
        }
        if let Some(absorbed) = value.get("absorbed").and_then(Value::as_array) {
            state.absorbed = absorbed
                .iter()
                .filter_map(|item| {
                    Some(Absorbed {
                        seq: item.get("seq").and_then(Value::as_u64)?,
                        summary: item.get("summary").and_then(Value::as_str)?.to_string(),
                    })
                })
                .collect();
        }
        state.next_block = value
            .get("next_block")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .max(1);
        state.context_window = value
            .get("contextWindow")
            .and_then(Value::as_u64)
            .filter(|window| *window > 0);
        // Never reuse a block id even if the file's `next_block` is stale.
        for block in &state.blocks {
            if let Some(number) = block
                .id
                .strip_prefix('b')
                .and_then(|rest| rest.parse::<u64>().ok())
            {
                state.next_block = state.next_block.max(number + 1);
            }
        }
        state
    }
}

// ---------------------------------------------------------------------------
// Persistence helpers
// ---------------------------------------------------------------------------

fn state_path(data_dir: &str, session_id: &str) -> Option<PathBuf> {
    if data_dir.trim().is_empty() || session_id.trim().is_empty() {
        return None;
    }
    Some(
        PathBuf::from(data_dir)
            .join("plugins")
            .join("ctx-compress")
            .join(format!("{session_id}.json")),
    )
}

/// Write `bytes` to a temporary file next to `path`, sync it to disk, then
/// atomically rename it over `path`. On unix the temporary file is created
/// with mode `0600` so persisted conversation data is not world-readable.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("invalid state path: {}", path.display()))?;
    fs::create_dir_all(parent)
        .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    let file_name = path
        .file_name()
        .ok_or_else(|| format!("invalid state path: {}", path.display()))?;
    let mut temp_name = std::ffi::OsString::from(".");
    temp_name.push(file_name);
    temp_name.push(format!(".{}.tmp", std::process::id()));
    let temp_path = parent.join(temp_name);
    let result = (|| -> std::io::Result<()> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        {
            let mut file = options.open(&temp_path)?;
            file.write_all(bytes)?;
            file.sync_all()?;
        }
        fs::rename(&temp_path, path)?;
        Ok(())
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(&temp_path);
        return Err(format!("cannot write {}: {error}", path.display()));
    }
    Ok(())
}

fn save_state(data_dir: &str, session_id: &str, state: &ContextState) -> Result<(), String> {
    let Some(path) = state_path(data_dir, session_id) else {
        return Ok(());
    };
    let text = serde_json::to_string(&state.to_value())
        .map_err(|error| format!("cannot serialize compression state: {error}"))?;
    write_atomic(&path, text.as_bytes())
}

fn corrupt_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".corrupt");
    PathBuf::from(name)
}

/// Best-effort quarantine of an unreadable or corrupt state file: the original
/// bytes are moved to `<path>.corrupt` instead of being silently overwritten.
fn quarantine_corrupt(path: &Path) {
    let target = corrupt_path(path);
    match fs::rename(path, &target) {
        Ok(()) => eprintln!(
            "ctx-compress: moved unreadable state file {} to {}",
            path.display(),
            target.display()
        ),
        Err(error) => eprintln!(
            "ctx-compress: could not move unreadable state file {} to {}: {error}",
            path.display(),
            target.display()
        ),
    }
}

fn load_state(data_dir: &str, session_id: &str) -> Option<ContextState> {
    let path = state_path(data_dir, session_id)?;
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            eprintln!("ctx-compress: cannot read {}: {error}", path.display());
            quarantine_corrupt(&path);
            return None;
        }
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(value) if value.is_object() => Some(ContextState::from_value(&value)),
        Ok(_) => {
            eprintln!(
                "ctx-compress: state file {} does not contain a JSON object",
                path.display()
            );
            quarantine_corrupt(&path);
            None
        }
        Err(error) => {
            eprintln!("ctx-compress: cannot parse {}: {error}", path.display());
            quarantine_corrupt(&path);
            None
        }
    }
}

fn entry_to_value(entry: &Entry) -> Value {
    match entry {
        Entry::Message { seq } => json!({"kind": "message", "seq": seq}),
        Entry::Block { block_id } => json!({"kind": "block", "block_id": block_id}),
    }
}

fn entry_from_value(value: &Value) -> Option<Entry> {
    match value.get("kind").and_then(Value::as_str)? {
        "message" => Some(Entry::Message {
            seq: value.get("seq").and_then(Value::as_u64)?,
        }),
        "block" => Some(Entry::Block {
            block_id: value.get("block_id").and_then(Value::as_str)?.to_string(),
        }),
        _ => None,
    }
}

fn block_to_value(block: &Block) -> Value {
    json!({
        "id": block.id,
        "start_ref": block.start_ref,
        "end_ref": block.end_ref,
        "start_seq": block.start_seq,
        "end_seq": block.end_seq,
        "topic": block.topic,
        "summary": block.summary,
        "children": block.children.iter().map(entry_to_value).collect::<Vec<_>>(),
        "created_at": block.created_at,
    })
}

fn block_from_value(value: &Value) -> Option<Block> {
    let id = value.get("id").and_then(Value::as_str)?.to_string();
    let start_seq = value.get("start_seq").and_then(Value::as_u64)?;
    let end_seq = value.get("end_seq").and_then(Value::as_u64)?;
    let start_ref = value
        .get("start_ref")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| message_ref(start_seq));
    let end_ref = value
        .get("end_ref")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| message_ref(end_seq));
    let topic = value
        .get("topic")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let summary = value
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let children = value
        .get("children")
        .and_then(Value::as_array)
        .map(|entries| entries.iter().filter_map(entry_from_value).collect())
        .unwrap_or_default();
    let created_at = value
        .get("created_at")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Some(Block {
        id,
        start_ref,
        end_ref,
        start_seq,
        end_seq,
        topic,
        summary,
        children,
        created_at,
    })
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn message_ref(seq: u64) -> String {
    format!("m{seq:05}")
}

fn message_role(message: &Value) -> &str {
    message
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn has_tool_calls(message: &Value) -> bool {
    message
        .get("tool_calls")
        .and_then(Value::as_array)
        .map(|calls| !calls.is_empty())
        .unwrap_or(false)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn string_arg(args: &Value, key: &str) -> Result<String, String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("missing string argument `{key}`"))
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

/// Parse one section header: `start–end topic` (en dash, em dash or ASCII
/// hyphen), or a single endpoint `m00005 topic` for a one-message block.
fn parse_header(line: &str) -> Option<(String, String, String)> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    if let Some(separator) = line
        .char_indices()
        .find(|(_, c)| matches!(c, '–' | '—' | '-'))
        .map(|(index, _)| index)
    {
        let start = line[..separator].trim();
        if is_ref(start) {
            let rest = line[separator..].trim_start_matches(['–', '—', '-', ' ', '\t']);
            let mut parts = rest.splitn(2, char::is_whitespace);
            let end = parts.next().unwrap_or("").trim();
            if is_ref(end) {
                let topic = parts.next().unwrap_or("").trim().to_string();
                return Some((start.to_string(), end.to_string(), topic));
            }
        }
    }
    // Single endpoint: `m00005` or `m00005 topic`. Reject a leading dash after
    // the ref so malformed ranges and bullet lines are not swallowed.
    let mut parts = line.splitn(2, char::is_whitespace);
    let first = parts.next().unwrap_or("").trim();
    let rest = parts.next().unwrap_or("").trim();
    if is_ref(first) && !rest.starts_with(['–', '—', '-']) {
        return Some((first.to_string(), first.to_string(), rest.to_string()));
    }
    None
}

fn searchable_text(message: &Value) -> String {
    let mut text = String::new();
    if let Some(content) = message.get("content").and_then(Value::as_str) {
        text.push_str(content);
    }
    if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
        for call in calls {
            text.push('\n');
            let name = call
                .pointer("/function/name")
                .and_then(Value::as_str)
                .unwrap_or("");
            text.push_str(name);
            text.push(' ');
            if let Some(arguments) = call.pointer("/function/arguments") {
                match arguments {
                    Value::String(arguments) => text.push_str(arguments),
                    other => text.push_str(&other.to_string()),
                }
            }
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

fn estimate_messages(messages: &[Value]) -> u64 {
    let chars: usize = messages
        .iter()
        .map(|message| {
            let mut size = message_role(message).chars().count()
                + message
                    .get("content")
                    .and_then(Value::as_str)
                    .map(|text| text.chars().count())
                    .unwrap_or(0);
            if let Some(calls) = message.get("tool_calls").filter(|value| !value.is_null()) {
                size += serde_json::to_string(calls)
                    .map(|text| text.chars().count())
                    .unwrap_or(0);
            }
            size + 8
        })
        .sum();
    (chars / 4) as u64
}

// ---------------------------------------------------------------------------
// Plugin
// ---------------------------------------------------------------------------

#[derive(Default)]
struct CtxCompressPlugin {
    state: ContextState,
    data_dir: String,
    session_id: String,
}

impl CtxCompressPlugin {
    fn persist(&self) {
        if let Err(error) = save_state(&self.data_dir, &self.session_id, &self.state) {
            eprintln!("ctx-compress: {error}");
        }
    }

    fn handle_context(&mut self, event: &Value) -> Vec<Value> {
        let messages: Vec<Value> = event
            .get("messages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let seqs: Vec<Option<u64>> = event
            .get("messageSeqs")
            .and_then(Value::as_array)
            .map(|array| array.iter().map(Value::as_u64).collect())
            .unwrap_or_default();
        if let Some(window) = event
            .pointer("/usage/contextWindow")
            .and_then(Value::as_u64)
        {
            if window > 0 {
                self.state.context_window = Some(window);
            }
        }
        let visible = self.state.apply_context(&messages, &seqs);
        self.persist();
        visible
    }
}

impl Plugin for CtxCompressPlugin {
    fn initialize(&mut self, init: &Init) -> InitReply {
        self.data_dir = init.data_dir.clone();
        self.session_id = init.session_id.clone();
        if let Some(loaded) = load_state(&self.data_dir, &self.session_id) {
            self.state = loaded;
        }
        InitReply::new()
            .tool(ToolDef::new(
                "context_status",
                "Report the conversation context: estimated visible tokens, visible entries and blocks, and the compressible ranges.",
                json!({"type": "object", "properties": {}}),
            ))
            .tool(ToolDef::new(
                "compress",
                "Fold a visible range of the conversation into one compressed block whose summary you write. `content` is one or more sections; each section starts with a header line `m00150–m00220 topic` (endpoints are visible message refs mNNNNN or block refs bN) followed by the summary. Originals are kept for search_context and decompress. Ranges containing the current assistant message are refused and ranges are extended to keep an assistant tool call together with its results.",
                json!({
                    "type": "object",
                    "properties": {
                        "content": {"type": "string", "description": "One or more `start–end topic` header lines, each followed by its summary text."}
                    },
                    "required": ["content"]
                }),
            ))
            .tool(ToolDef::new(
                "decompress",
                "Restore one currently visible block bN back into the entries it was folded from.",
                json!({
                    "type": "object",
                    "properties": {
                        "block_id": {"type": "string", "description": "A visible block id such as b1."}
                    },
                    "required": ["block_id"]
                }),
            ))
            .tool(ToolDef::new(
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
            ))
            .tool(ToolDef::new(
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
            ))
            .event("context")
    }

    fn tool(&mut self, call: ToolCall, _host: &Host) -> ToolOutcome {
        let Some(result) = self.state.handle_tool(&call.name, &call.params) else {
            return ToolOutcome::err(format!("unknown tool: {}", call.name));
        };
        let outcome = ToolOutcome::from_result(result);
        if !outcome.is_error
            && matches!(
                call.name.as_str(),
                "compress" | "decompress" | "absorb"
            )
        {
            self.persist();
        }
        outcome
    }

    fn event(
        &mut self,
        name: &str,
        event: &Value,
        _ctx: &Ctx,
        _host: &Host,
    ) -> EventOutcome {
        if name == "context" {
            let messages = self.handle_context(event);
            EventOutcome::result(json!({"messages": messages}))
        } else {
            EventOutcome::none()
        }
    }
}

/// Binary entry point used by `mini-harness-ext ctx-compress`.
pub fn run() -> ! {
    sdk_run::<CtxCompressPlugin>()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn user(content: &str) -> Value {
        json!({"role": "user", "content": content})
    }

    fn assistant(content: &str) -> Value {
        json!({"role": "assistant", "content": content})
    }

    fn tool_call_assistant(id: &str) -> Value {
        json!({
            "role": "assistant",
            "tool_calls": [{
                "id": id,
                "type": "function",
                "function": {"name": "read", "arguments": {"path": "x"}}
            }]
        })
    }

    fn tool_result(id: &str, content: &str) -> Value {
        json!({"role": "tool", "content": content, "tool_call_id": id})
    }

    fn seed(context: &mut ContextState, count: usize) {
        for index in 0..count {
            context.push(user(&format!("message {index}")));
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mh-ctx-compress-test-{}-{}",
            std::process::id(),
            name
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn temp_files(dir: &Path) -> Vec<PathBuf> {
        fs::read_dir(dir)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.path())
                    .filter(|path| path.to_string_lossy().ends_with(".tmp"))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn init_for(data_dir: &Path, session_id: &str) -> Init {
        Init {
            protocol_version: 1,
            core_version: "0.1.0-alpha.1".into(),
            cwd: "work".into(),
            data_dir: data_dir.display().to_string(),
            session_id: session_id.into(),
            mode: "repl".into(),
            has_ui: false,
            settings: json!({}),
        }
    }

    fn test_ctx(data_dir: &Path, session_id: &str) -> Ctx {
        Ctx {
            cwd: "work".into(),
            session_id: session_id.into(),
            data_dir: data_dir.display().to_string(),
            mode: "repl".into(),
        }
    }

    fn tool_call(name: &str, params: Value, data_dir: &Path, session_id: &str) -> ToolCall {
        ToolCall {
            tool_call_id: "call-1".into(),
            name: name.into(),
            params,
            ctx: test_ctx(data_dir, session_id),
        }
    }

    // ---- context tests ----

    #[test]
    fn render_has_no_system_role() {
        let mut context = ContextState::new();
        context.push(user("hi"));
        context.push(assistant("hello"));
        let rendered = context.render();
        assert!(rendered.iter().all(|message| message_role(message) != "system"));
        assert_eq!(rendered.len(), 2);
    }

    #[test]
    fn compress_and_decompress_round_trip() {
        let mut context = ContextState::new();
        seed(&mut context, 6);
        let result = context
            .compress_content("m00001–m00003 first\nSummary of the first three.")
            .unwrap();
        assert!(result.contains("b1"));
        assert_eq!(context.visible.len(), 4);
        let rendered = context.render();
        assert_eq!(rendered[0]["role"], "user");
        assert!(rendered[0]["content"]
            .as_str()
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
        let mut context = ContextState::new();
        seed(&mut context, 4);
        context
            .compress_content("m00001–m00002 a\nfirst")
            .unwrap();
        context
            .compress_content("b1–m00004 b\nsecond")
            .unwrap();
        assert_eq!(context.visible.len(), 1);
        let block = context.find_block("b2").unwrap();
        assert!(block
            .children
            .iter()
            .any(|entry| matches!(entry, Entry::Block { block_id } if block_id == "b1")));
        context.decompress("b2").unwrap();
        assert_eq!(context.visible.len(), 3);
        assert!(context.visible_block("b1"));
    }

    #[test]
    fn compress_refuses_to_split_tool_exchange() {
        let mut context = ContextState::new();
        context.push(user("run"));
        context.push(tool_call_assistant("c1"));
        context.push(tool_result("c1", "contents"));
        context.push(user("next"));
        // Asking for only the assistant message widens to include its tool result.
        let result = context
            .compress_content("m00002–m00002 call\nsummary")
            .unwrap();
        assert!(result.contains("m00002–m00003"));
        assert!(result.contains("2 entries folded"));
        assert_eq!(context.visible.len(), 3);
    }

    #[test]
    fn absorb_keeps_tool_role() {
        let mut context = ContextState::new();
        context.push(user("run"));
        context.push(tool_call_assistant("c1"));
        context.push(tool_result("c1", "a very long tool output"));
        context.absorb(3, "short").unwrap();
        let rendered = context.render();
        assert_eq!(rendered[2]["role"], "tool");
        assert_eq!(rendered[2]["tool_call_id"], "c1");
        assert!(rendered[2]["content"]
            .as_str()
            .unwrap()
            .contains("short"));
        // Absorbing the tool-calling assistant is refused.
        assert!(context.absorb(2, "nope").is_err());
    }

    #[test]
    fn protected_message_cannot_be_folded() {
        let mut context = ContextState::new();
        seed(&mut context, 3);
        context.protected_seq = Some(3);
        let error = context
            .compress_content("m00001–m00003 all\nsummary")
            .unwrap_err();
        assert!(error.contains("pending"));
        assert!(context.absorb(3, "summary").is_err());
        context
            .compress_content("m00001–m00002 first\nsummary")
            .unwrap();
        assert_eq!(context.visible.len(), 2);
    }

    #[test]
    fn trailing_tool_calling_assistant_is_protected_at_runtime() {
        let mut context = ContextState::new();
        context.push(user("run"));
        context.push(tool_call_assistant("c1"));
        // No explicit protected_seq: the trailing tool-calling assistant is
        // treated as in flight, so folding or absorbing it is refused.
        let error = context
            .compress_content("m00001–m00002 all\nsummary")
            .unwrap_err();
        assert!(error.contains("pending"));
        assert!(context.absorb(2, "summary").is_err());
        // The user message before it can still be folded.
        context
            .compress_content("m00001–m00001 ask\nsummary")
            .unwrap();
        // Once the tool result is recorded the assistant is no longer in flight.
        context.push(tool_result("c1", "answer"));
        context
            .compress_content("m00002–m00003 exchange\nsummary")
            .unwrap();
        assert!(context.visible_block("b2"));
    }

    #[test]
    fn search_finds_originals_hidden_in_blocks() {
        let mut context = ContextState::new();
        context.push(user("the secret token is abc"));
        context.push(user("other"));
        context
            .compress_content("m00001–m00002 all\nsummary")
            .unwrap();
        let results = context.search("secret", 5);
        assert_eq!(results.len(), 1);
        assert!(results[0].contains("hidden"));
        assert!(context.status().contains("m00001–m00002"));
    }

    // ---- rendering format ----

    #[test]
    fn render_formats_blocks_and_absorbed_exactly() {
        let mut context = ContextState::new();
        context.push(user("a"));
        context.push(user("b"));
        context.push(user("c"));
        context.push(user("d"));
        context
            .compress_content("m00001–m00002\ntopicless summary")
            .unwrap();
        context
            .compress_content("m00004–m00004 with topic\nsum")
            .unwrap();
        let rendered = context.render();
        assert_eq!(
            rendered[0],
            json!({"role": "user", "content": "[compressed m00001–m00002]\ntopicless summary"})
        );
        assert_eq!(rendered[1], json!({"role": "user", "content": "c"}));
        assert_eq!(
            rendered[2],
            json!({"role": "user", "content": "[compressed m00004–m00004 with topic]\nsum"})
        );

        // Absorbed tool message keeps its role and tool_call_id.
        let mut context = ContextState::new();
        context.push(user("run"));
        context.push(tool_call_assistant("c1"));
        context.push(tool_result("c1", "long output"));
        context.absorb(3, "short").unwrap();
        assert_eq!(
            context.render()[2],
            json!({"role": "tool", "content": "[absorbed m00003]\nshort", "tool_call_id": "c1"})
        );
        // Absorbed non-tool message becomes a user message.
        context.absorb(1, "brief").unwrap();
        assert_eq!(
            context.render()[0],
            json!({"role": "user", "content": "[absorbed m00001]\nbrief"})
        );
    }

    // ---- compress parsing / refs ----

    #[test]
    fn compress_accepts_ascii_dash_and_single_refs() {
        let mut context = ContextState::new();
        seed(&mut context, 4);
        let result = context
            .compress_content("m00001-m00002 hyphen\nfirst summary\nm00004 single\nsingle summary")
            .unwrap();
        assert!(result.contains("compressed m00001–m00002 into b1"));
        assert!(result.contains("compressed m00004–m00004 into b2"));
        assert_eq!(context.visible.len(), 3);
        assert!(context.visible_block("b1"));
        assert!(context.visible_block("b2"));
        // `m00003` is still visible between the two blocks.
        assert!(context.visible_message(3));
    }

    #[test]
    fn compress_rejects_bad_documents_and_ranges() {
        let mut context = ContextState::new();
        seed(&mut context, 3);
        assert!(context
            .compress_content("not a header\nsummary")
            .unwrap_err()
            .contains("must start with a header line"));
        assert!(context
            .compress_content("m00001–m00002 topic\n")
            .unwrap_err()
            .contains("no summary text"));
        assert!(context
            .compress_content("m00003–m00001 reverse\nsummary")
            .unwrap_err()
            .contains("is after range end"));
        assert!(context
            .compress_content("m00009–m00009 missing\nsummary")
            .unwrap_err()
            .contains("unknown message"));
    }

    #[test]
    fn multi_section_compress_failure_rolls_back() {
        let mut context = ContextState::new();
        seed(&mut context, 3);
        let error = context
            .compress_content("m00001–m00001 first\nsummary\nm00002–m00009 bad\nsummary")
            .unwrap_err();
        assert!(error.contains("unknown message"));
        // The first section must not have been applied.
        assert_eq!(context.visible.len(), 3);
        assert!(context.blocks.is_empty());
        assert_eq!(context.next_block, 1);
    }

    #[test]
    fn decompress_requires_visible_block() {
        let mut context = ContextState::new();
        seed(&mut context, 2);
        assert!(context.decompress("b9").unwrap_err().contains("not currently visible"));
        context
            .compress_content("m00001–m00002 first\nsummary")
            .unwrap();
        // Fold the block again under b2; b1 is now hidden behind b2.
        context
            .compress_content("b1–b1 again\nsecond")
            .unwrap();
        assert!(context.decompress("b1").unwrap_err().contains("not currently visible"));
        let out = context.decompress("b2").unwrap();
        assert!(out.contains("b1"));
        assert!(context.visible_block("b1"));
    }

    // ---- search / status ----

    #[test]
    fn search_matches_raw_absorbed_summaries_and_blocks() {
        let mut context = ContextState::new();
        context.push(user("hello world"));
        context.push(user("other"));
        context.absorb(1, "unique zebra summary").unwrap();

        // Absorbed summary text is searchable even though the raw text is not.
        let hits = context.search("zebra", 5);
        assert_eq!(hits.len(), 1);
        assert!(hits[0].starts_with("m00001 [user visible, absorbed]"));
        assert!(hits[0].contains("zebra"));

        // Raw text is still searchable after being absorbed.
        let hits = context.search("HELLO", 5);
        assert_eq!(hits.len(), 1);
        assert!(hits[0].contains("hello world"));

        // Block summaries are searchable and report visibility.
        context
            .compress_content("m00001–m00002 topic\nblock summary with kiwi")
            .unwrap();
        let hits = context.search("kiwi", 5);
        assert_eq!(hits.len(), 1);
        assert!(hits[0].contains("block"));
        assert!(hits[0].contains("visible"));
        let hits = context.search("zebra", 5);
        assert_eq!(hits.len(), 1);
        assert!(hits[0].contains("hidden"));

        // No match / empty query.
        assert!(context.search("missing-xyz", 5).is_empty());
        assert!(context.search("", 5).is_empty());
    }

    #[test]
    fn search_respects_limit() {
        let mut context = ContextState::new();
        for index in 0..6 {
            context.push(user(&format!("needle {index}")));
        }
        assert_eq!(context.search("needle", 3).len(), 3);
        assert_eq!(context.search("needle", 50).len(), 6);
    }

    #[test]
    fn status_reports_counts_window_and_ranges() {
        let mut context = ContextState::new();
        context.context_window = Some(1000);
        context.push(user("x"));
        let status = context.status();
        assert!(status.contains("estimated visible tokens: ~"));
        assert!(status.contains("context window: 1000"));
        assert!(status.contains("visible entries: 1 (1 messages, 0 blocks)"));
        assert!(status.contains("stored originals: 1 messages; blocks: 0; absorbed: 0"));
        assert!(status.contains("compressible range: m00001–m00002") || status.contains("m00001–m00001"));
        assert!(status.contains("compressible range: m00001–m00001"));

        let empty = ContextState::new();
        assert!(empty.status().contains("context window: not set"));
        assert!(empty.status().contains("compressible range: none"));

        let mut context = ContextState::new();
        seed(&mut context, 3);
        context
            .compress_content("m00001–m00002 first\nsummary")
            .unwrap();
        context.absorb(3, "brief").unwrap();
        let status = context.status();
        assert!(status.contains("visible entries: 2 (1 messages, 1 blocks)"));
        assert!(status.contains("stored originals: 3 messages; blocks: 1; absorbed: 1"));
        assert!(status.contains("compressible range: m00001–m00003"));
        assert!(status.contains("block b1: m00001–m00002 summary (first)"));
    }

    // ---- context event projection ----

    #[test]
    fn context_event_refreshes_raw_preserves_prefix_and_applies_blocks() {
        let mut state = ContextState::new();
        let prefix = user("[Earlier conversation summary]\nold stuff");

        // First event: leading null-seq prefix + two raw messages.
        let out = state.apply_context(
            &[prefix.clone(), user("a"), user("b")],
            &[None, Some(1), Some(2)],
        );
        assert_eq!(out, vec![prefix.clone(), user("a"), user("b")]);
        assert_eq!(state.raw.len(), 2);

        // A refreshed message for an existing seq replaces the stored one.
        let out = state.apply_context(
            &[prefix.clone(), user("a-updated"), user("b")],
            &[None, Some(1), Some(2)],
        );
        assert_eq!(out, vec![prefix.clone(), user("a-updated"), user("b")]);
        assert_eq!(state.raw.get(&1).unwrap()["content"], "a-updated");

        // Fold m00001–m00002; the next event hides the originals behind b1.
        state
            .compress_content("m00001–m00002 topic\nsummary")
            .unwrap();
        let out = state.apply_context(
            &[prefix.clone(), user("a-updated"), user("b")],
            &[None, Some(1), Some(2)],
        );
        assert_eq!(out.len(), 2);
        assert_eq!(out[0], prefix);
        assert_eq!(
            out[1],
            json!({"role": "user", "content": "[compressed m00001–m00002 topic]\nsummary"})
        );

        // A new message arrives; the block stays at its original position.
        let out = state.apply_context(
            &[prefix.clone(), user("a-updated"), user("b"), user("c")],
            &[None, Some(1), Some(2), Some(3)],
        );
        assert_eq!(out.len(), 3);
        assert_eq!(out[0], prefix);
        assert_eq!(out[1]["content"], "[compressed m00001–m00002 topic]\nsummary");
        assert_eq!(out[2], user("c"));
        assert_eq!(state.raw.len(), 3);
    }

    #[test]
    fn context_event_drops_messages_removed_by_kernel_compaction() {
        let mut state = ContextState::new();
        let prefix = user("[Earlier conversation summary]\ncompacted");
        // m1..m4 seen; block b1 covers m1–m2.
        state.apply_context(
            &[user("a"), user("b"), user("c"), user("d")],
            &[Some(1), Some(2), Some(3), Some(4)],
        );
        state
            .compress_content("m00001–m00002 old\nold summary")
            .unwrap();
        // Kernel compacts everything before m3: the block and m1/m2 disappear.
        let out = state.apply_context(
            &[prefix.clone(), user("c"), user("d")],
            &[None, Some(3), Some(4)],
        );
        assert_eq!(out, vec![prefix.clone(), user("c"), user("d")]);
        assert!(!state.visible_block("b1"));
        // The block is retained for search / status bookkeeping.
        assert!(state.find_block("b1").is_some());
        assert!(state.status().contains("blocks: 1"));
    }

    #[test]
    fn context_event_with_all_null_seqs_does_not_crash() {
        let mut state = ContextState::new();
        let messages = vec![
            user("[Earlier conversation summary]\nonly prefix"),
            assistant("x"),
        ];
        let out = state.apply_context(&messages, &[None, None]);
        assert_eq!(out, messages);
        assert!(state.raw.is_empty());
        assert!(state.visible.is_empty());

        // Empty event and missing messageSeqs are handled leniently.
        assert!(state.apply_context(&[], &[]).is_empty());
        let out = state.apply_context(&messages, &[]);
        assert_eq!(out, messages);

        // Nulls after a real seq are ignored rather than crashing.
        let out = state.apply_context(&[user("real"), user("null")], &[Some(1), None]);
        assert_eq!(out, vec![user("real")]);
    }

    #[test]
    fn context_event_with_all_null_seqs_keeps_existing_state() {
        let mut state = ContextState::new();
        state.apply_context(&[user("a"), user("b")], &[Some(1), Some(2)]);
        state
            .compress_content("m00001–m00002 topic\nsummary")
            .unwrap();
        let prefix_only = vec![user("[Earlier conversation summary]")];
        let out = state.apply_context(&prefix_only, &[None]);
        assert_eq!(out, prefix_only);
        // State is preserved so a later event with the originals still folds.
        assert!(state.visible_block("b1"));
        let out = state.apply_context(&[user("a"), user("b")], &[Some(1), Some(2)]);
        assert_eq!(
            out,
            vec![json!({"role": "user", "content": "[compressed m00001–m00002 topic]\nsummary"})]
        );
    }

    #[test]
    fn context_event_supports_nested_blocks_and_decompress() {
        let mut state = ContextState::new();
        state.apply_context(
            &[user("a"), user("b"), user("c"), user("d")],
            &[Some(1), Some(2), Some(3), Some(4)],
        );
        state
            .compress_content("m00001–m00002 first\nfirst summary")
            .unwrap();
        state.apply_context(
            &[user("a"), user("b"), user("c"), user("d")],
            &[Some(1), Some(2), Some(3), Some(4)],
        );
        state
            .compress_content("b1–m00004 second\nsecond summary")
            .unwrap();
        let out = state.apply_context(
            &[user("a"), user("b"), user("c"), user("d")],
            &[Some(1), Some(2), Some(3), Some(4)],
        );
        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0]["content"],
            "[compressed m00001–m00004 second]\nsecond summary"
        );
        state.decompress("b2").unwrap();
        let out = state.apply_context(
            &[user("a"), user("b"), user("c"), user("d")],
            &[Some(1), Some(2), Some(3), Some(4)],
        );
        assert_eq!(out.len(), 3);
        assert_eq!(
            out[0]["content"],
            "[compressed m00001–m00002 first]\nfirst summary"
        );
        assert_eq!(out[1], user("c"));
        assert_eq!(out[2], user("d"));
    }

    // ---- persistence ----

    #[test]
    fn state_persistence_round_trip() {
        let dir = temp_dir("persist");
        let data_dir = dir.display().to_string();
        let mut state = ContextState::new();
        state.context_window = Some(4096);
        state.push(user("one"));
        state.push(user("two"));
        state.push(tool_call_assistant("c1"));
        state.push(tool_result("c1", "output"));
        state.absorb(4, "call summary").unwrap();
        state
            .compress_content("m00001–m00002 first\nfirst summary\nb1–m00004 second\nsecond summary")
            .unwrap();
        save_state(&data_dir, "sess-1", &state).unwrap();

        let path = dir
            .join("plugins")
            .join("ctx-compress")
            .join("sess-1.json");
        assert!(path.exists(), "state file must be written at {}", path.display());

        let loaded = load_state(&data_dir, "sess-1").unwrap();
        assert_eq!(loaded, state);
        assert_eq!(loaded.render(), state.render());
        assert_eq!(loaded.status(), state.status());
        assert_eq!(loaded.search("second", 5), state.search("second", 5));
        assert_eq!(loaded.next_block, 3);
    }

    #[test]
    fn corrupt_state_is_quarantined_and_fresh_state_used() {
        let dir = temp_dir("corrupt");
        let data_dir = dir.display().to_string();
        let state_dir = dir.join("plugins").join("ctx-compress");
        fs::create_dir_all(&state_dir).unwrap();
        let path = state_dir.join("sess-1.json");
        fs::write(&path, "garbage").unwrap();

        assert!(load_state(&data_dir, "sess-1").is_none());
        assert!(!path.exists(), "corrupt state file must be moved aside");
        let corrupt = corrupt_path(&path);
        assert!(corrupt.exists(), "expected {}", corrupt.display());
        assert_eq!(fs::read_to_string(&corrupt).unwrap(), "garbage");

        // A fresh plugin starts from an empty state and can persist again.
        let mut plugin = CtxCompressPlugin::default();
        plugin.initialize(&init_for(&dir, "sess-1"));
        assert_eq!(plugin.state, ContextState::new());
        let event = json!({
            "type": "context",
            "messages": [user("a")],
            "messageSeqs": [1]
        });
        plugin.event("context", &event, &test_ctx(&dir, "sess-1"), &Host::dummy());
        assert!(path.exists(), "fresh state must be written again");
        assert!(temp_files(&state_dir).is_empty());
        assert!(corrupt.exists());

        // Valid JSON that is not an object is also treated as corrupt.
        let array_path = state_dir.join("sess-2.json");
        fs::write(&array_path, "[1, 2, 3]").unwrap();
        assert!(load_state(&data_dir, "sess-2").is_none());
        assert!(corrupt_path(&array_path).exists());
    }

    #[test]
    fn save_state_is_atomic_and_leaves_no_temporary_file() {
        let dir = temp_dir("atomic");
        let data_dir = dir.display().to_string();
        let state_dir = dir.join("plugins").join("ctx-compress");
        let path = state_dir.join("sess-1.json");
        let mut state = ContextState::new();
        state.push(user("one"));
        save_state(&data_dir, "sess-1", &state).unwrap();
        assert!(path.exists());
        assert!(
            temp_files(&state_dir).is_empty(),
            "temporary file left behind"
        );

        // Overwriting an existing state file is atomic and leaves no residue.
        state.push(user("two"));
        save_state(&data_dir, "sess-1", &state).unwrap();
        assert!(
            temp_files(&state_dir).is_empty(),
            "temporary file left behind"
        );
        assert_eq!(load_state(&data_dir, "sess-1").unwrap(), state);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn persistence_is_skipped_without_session_id() {
        let dir = temp_dir("nosession");
        let mut plugin = CtxCompressPlugin::default();
        plugin.initialize(&init_for(&dir, ""));
        let event = json!({
            "type": "context",
            "messages": [user("a")],
            "messageSeqs": [1],
            "usage": {"tokens": 1, "contextWindow": 100, "percent": 1.0}
        });
        let outcome = plugin.event("context", &event, &test_ctx(&dir, ""), &Host::dummy());
        assert!(outcome.result.is_some());
        assert!(!dir.join("plugins").join("ctx-compress").exists());
    }

    // ---- plugin handshake / tool dispatch / event wiring ----

    #[test]
    fn initialize_declares_five_tools_and_context_event() {
        let dir = temp_dir("init");
        let mut plugin = CtxCompressPlugin::default();
        let reply = plugin.initialize(&init_for(&dir, "s1"));
        let names: Vec<&str> = reply.tools.iter().map(|tool| tool.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "context_status",
                "compress",
                "decompress",
                "absorb",
                "search_context"
            ]
        );
        assert_eq!(reply.events, vec!["context"]);
        assert!(reply.commands.is_empty());
        assert_eq!(plugin.session_id, "s1");
        assert_eq!(plugin.data_dir, dir.display().to_string());
        // Compress declares the content argument as required.
        let compress = reply
            .tools
            .iter()
            .find(|tool| tool.name == "compress")
            .unwrap();
        assert_eq!(compress.parameters["required"], json!(["content"]));
    }

    #[test]
    fn plugin_event_round_trip_and_tool_dispatch() {
        let dir = temp_dir("plugin-flow");
        let mut plugin = CtxCompressPlugin::default();
        plugin.initialize(&init_for(&dir, "s1"));
        let ctx = test_ctx(&dir, "s1");
        let host = Host::dummy();

        let event = json!({
            "type": "context",
            "messages": [user("a"), user("b"), user("c")],
            "messageSeqs": [1, 2, 3],
            "usage": {"tokens": 10, "contextWindow": 2000, "percent": 0.5}
        });
        let outcome = plugin.event("context", &event, &ctx, &host);
        let messages = outcome.result.unwrap()["messages"]
            .as_array()
            .cloned()
            .unwrap();
        assert_eq!(messages, vec![user("a"), user("b"), user("c")]);
        assert!(outcome.patch.is_none());

        // context_status reports the context window from the event usage.
        let status = plugin.tool(tool_call("context_status", json!({}), &dir, "s1"), &host);
        assert!(!status.is_error);
        assert!(status.content.contains("context window: 2000"));
        assert!(status.content.contains("compressible range: m00001–m00003"));

        // compress persists immediately.
        let out = plugin.tool(
            tool_call(
                "compress",
                json!({"content": "m00001–m00002 first\nfirst summary"}),
                &dir,
                "s1",
            ),
            &host,
        );
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("compressed m00001–m00002 into b1"));
        let path = dir.join("plugins").join("ctx-compress").join("s1.json");
        assert!(path.exists());

        // search_context finds folded originals and absorbed summaries.
        let out = plugin.tool(
            tool_call("search_context", json!({"query": "a"}), &dir, "s1"),
            &host,
        );
        assert!(!out.is_error);
        assert!(out.content.contains("m00001"));
        assert!(out.content.contains("hidden"));

        // absorb + decompress mutate state; unknown tools error.
        let out = plugin.tool(
            tool_call("absorb", json!({"ref": "m00003", "summary": "short c"}), &dir, "s1"),
            &host,
        );
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("m00003"));

        let out = plugin.tool(
            tool_call("decompress", json!({"block_id": "b1"}), &dir, "s1"),
            &host,
        );
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("m00001"));

        let out = plugin.tool(tool_call("nope", json!({}), &dir, "s1"), &host);
        assert!(out.is_error);
        assert!(out.content.contains("unknown tool"));

        // The next context event shows the decompressed messages (m3 absorbed).
        let event = json!({
            "type": "context",
            "messages": [user("a"), user("b"), user("c")],
            "messageSeqs": [1, 2, 3],
            "usage": {"tokens": 10, "contextWindow": 2000, "percent": 0.5}
        });
        let outcome = plugin.event("context", &event, &ctx, &host);
        let messages = outcome.result.unwrap()["messages"]
            .as_array()
            .cloned()
            .unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0], user("a"));
        assert_eq!(messages[1], user("b"));
        assert_eq!(
            messages[2],
            json!({"role": "user", "content": "[absorbed m00003]\nshort c"})
        );
    }

    #[test]
    fn plugin_loads_persisted_state_and_continues_block_ids() {
        let dir = temp_dir("reload");
        let ctx = test_ctx(&dir, "s1");
        let host = Host::dummy();
        {
            let mut plugin = CtxCompressPlugin::default();
            plugin.initialize(&init_for(&dir, "s1"));
            let event = json!({
                "type": "context",
                "messages": [user("a"), user("b")],
                "messageSeqs": [1, 2]
            });
            plugin.event("context", &event, &ctx, &host);
            let out = plugin.tool(
                tool_call(
                    "compress",
                    json!({"content": "m00001–m00002 topic\nsummary"}),
                    &dir,
                    "s1",
                ),
                &host,
            );
            assert!(!out.is_error, "{}", out.content);
            assert!(out.content.contains("b1"));
        }
        // A fresh plugin process loads the persisted state during initialize.
        let mut plugin = CtxCompressPlugin::default();
        plugin.initialize(&init_for(&dir, "s1"));
        assert_eq!(plugin.state.blocks.len(), 1);
        assert_eq!(plugin.state.raw.len(), 2);
        let event = json!({
            "type": "context",
            "messages": [user("a"), user("b")],
            "messageSeqs": [1, 2],
            "usage": {"tokens": 10, "contextWindow": 500, "percent": 2.0}
        });
        let outcome = plugin.event("context", &event, &ctx, &host);
        let messages = outcome.result.unwrap()["messages"]
            .as_array()
            .cloned()
            .unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0],
            json!({"role": "user", "content": "[compressed m00001–m00002 topic]\nsummary"})
        );
        // Decompress + recompress continues at b2.
        plugin.tool(
            tool_call("decompress", json!({"block_id": "b1"}), &dir, "s1"),
            &host,
        );
        let out = plugin.tool(
            tool_call(
                "compress",
                json!({"content": "m00001–m00001 one\nagain"}),
                &dir,
                "s1",
            ),
            &host,
        );
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("b2"), "{}", out.content);
    }

    #[test]
    fn event_ignores_unknown_event_names_and_empty_context() {
        let dir = temp_dir("events");
        let mut plugin = CtxCompressPlugin::default();
        plugin.initialize(&init_for(&dir, "s1"));
        let ctx = test_ctx(&dir, "s1");
        let host = Host::dummy();
        let outcome = plugin.event("turn_end", &json!({"type": "turn_end"}), &ctx, &host);
        assert!(outcome.result.is_none());
        assert!(outcome.patch.is_none());

        let outcome = plugin.event("context", &json!({"type": "context"}), &ctx, &host);
        assert_eq!(outcome.result.unwrap(), json!({"messages": []}));
    }
}
