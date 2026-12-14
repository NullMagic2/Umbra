//! Automatic & on-demand conversation compaction for Umbra's AI agent.
//!
//! Combines and improves on Polystrata / Polystrata-Gamma's compaction pipeline:
//! - **Tier 1 (zero-cost pre-pass):** Deterministic head+tail middle pruning of old oversized
//!   tool results (`> 8192` chars) and offloading old inline base64 images.
//! - **Tier 2 (KV-cache-preserving LLM state ledger):** Keeps the exact system prompt, tool
//!   definitions, and conversation prefix intact and appends a structured state-ledger
//!   checkpoint instruction as the final user turn (preserving the user's language, merging
//!   prior `<compacted-summary>` checkpoints, folding oversized prefixes in tool-pair-safe
//!   chunks, and verifying strict size reduction).
//! - **Tier 3 (smart extractive fallback):** When the LLM call fails, times out, or is
//!   unavailable, builds a deterministic TF-IDF + signal-word + recency extractive ledger
//!   so compaction never fails or drops key file paths, errors, or user intent.

use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};

pub const DEFAULT_COMPACT_EVERY_K_TOKENS: usize = 32;
pub const MIN_COMPACT_EVERY_K_TOKENS: usize = 4;
pub const MAX_COMPACT_EVERY_K_TOKENS: usize = 512;
pub const DEFAULT_COMPACT_KEEP_RECENT_TURNS: usize = 4;
pub const MIN_COMPACT_KEEP_RECENT_TURNS: usize = 1;
pub const MAX_COMPACT_KEEP_RECENT_TURNS: usize = 20;

const TOOL_PRUNE_THRESHOLD_CHARS: usize = 8192;
const TOOL_PRUNE_HEAD_CHARS: usize = 4096;
const TOOL_PRUNE_TAIL_CHARS: usize = 1024;
const MIN_SOURCE_TOKENS: usize = 256;
const MIN_SUMMARY_TOKENS: usize = 256;
const WINDOW_SLACK_TOKENS: usize = 1024;
const MESSAGE_OVERHEAD_TOKENS: usize = 4;
const CHECKPOINT_HEADER: &str =
    "[Compacted conversation checkpoint — earlier turns summarized below]";

/// Structured state-ledger compaction instruction appended as the final user message so
/// inference servers reuse the cached KV prefix of the conversation being summarized.
pub const COMPACTION_INSTRUCTION: &str = "\
Compact the earlier conversation above into a single structured checkpoint wrapped inside \
<compacted-summary>...</compacted-summary> tags. Do not call any tools and do not answer \
the user's task — only produce the checkpoint.

Rules:
- Write in the same language the user used in the conversation.
- Organize as a concise Markdown state ledger with these sections:
  1. **Goal & Constraints** (user's primary request, requirements, preferences)
  2. **Touched Files & Symbols** (exact file paths, line numbers, functions/types edited or inspected)
  3. **Verified Checks & Evidence** (commands run, builds/tests/benchmarks and their exact outcomes)
  4. **Errors, Fixes & Dead Ends (Do Not Repeat)** (failures encountered, root causes, what was fixed, approaches ruled out)
  5. **Current State & Next Step** (what is already done vs. still pending)
- If an earlier `<compacted-summary>` already exists in the conversation, merge its still-relevant \
facts cleanly into the new ledger instead of nesting or repeating it verbatim.
- Preserve exact file paths, symbol names, commands, numbers, and error messages.
- Distinguish actions that actually ran from proposed or incomplete steps so completed work is not replayed.
- Summarize conclusions directly without reproducing internal chain-of-thought reasoning.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionConfig {
    pub enabled: bool,
    pub every_k_tokens: usize,
    pub keep_recent_turns: usize,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            every_k_tokens: DEFAULT_COMPACT_EVERY_K_TOKENS,
            keep_recent_turns: DEFAULT_COMPACT_KEEP_RECENT_TURNS,
        }
    }
}

impl CompactionConfig {
    pub fn normalized(self) -> Self {
        Self {
            enabled: self.enabled,
            every_k_tokens: self
                .every_k_tokens
                .clamp(MIN_COMPACT_EVERY_K_TOKENS, MAX_COMPACT_EVERY_K_TOKENS),
            keep_recent_turns: self
                .keep_recent_turns
                .clamp(MIN_COMPACT_KEEP_RECENT_TURNS, MAX_COMPACT_KEEP_RECENT_TURNS),
        }
    }

    /// Effective token threshold combining the user's "every X thousand tokens" setting with
    /// the loaded model's real context window so smaller models are never overrun.
    pub fn effective_threshold(self, model_window: usize) -> usize {
        let cfg = self.normalized();
        let user_target = cfg.every_k_tokens.saturating_mul(1000);
        if model_window == 0 {
            return user_target;
        }
        let window_cap = ((model_window as u64 * 80) / 100) as usize;
        let window_safe = if model_window > WINDOW_SLACK_TOKENS * 2 {
            window_cap.min(model_window.saturating_sub(WINDOW_SLACK_TOKENS))
        } else {
            window_cap
        };
        user_target.min(window_safe.max(1024))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionReport {
    pub before_tokens: usize,
    pub after_tokens: usize,
    pub compacted_messages: usize,
    pub pruned_tool_results: usize,
    pub offloaded_images: usize,
    pub used_llm: bool,
}

impl CompactionReport {
    pub fn summary_line(&self) -> String {
        let mode = if self.used_llm {
            "summarized"
        } else {
            "extractive fallback"
        };
        format!(
            "Compacted conversation: {} → {} tokens ({} earlier messages, {mode}).",
            format_tokens(self.before_tokens),
            format_tokens(self.after_tokens),
            self.compacted_messages,
        )
    }
}

pub fn format_tokens(tokens: usize) -> String {
    if tokens >= 1000 {
        format!("{:.1}k", tokens as f64 / 1000.0)
    } else {
        tokens.to_string()
    }
}

/// Detects whether a provider error indicates context window overflow for automatic recovery.
pub fn is_context_overflow_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("context_length")
        || lower.contains("context length")
        || lower.contains("context window")
        || lower.contains("exceeds the context")
        || lower.contains("too many tokens")
        || lower.contains("maximum context")
        || lower.contains("leaves no room to answer")
        || lower.contains("prompt is too long")
        || lower.contains("n_ctx")
}

/// Estimates tokens for a single OpenAI-format message using calibrated `bytes_per_token`,
/// excluding base64 image payload bytes and pricing each image separately.
pub fn estimate_message_tokens(msg: &Value, bytes_per_token: f64) -> usize {
    let bpt = bytes_per_token.clamp(0.5, 16.0);
    let (bytes, images) = crate::context_window::estimate_size(msg);
    ((bytes as f64 / bpt) * 1.05).ceil() as usize + images * 1024 + MESSAGE_OVERHEAD_TOKENS
}

pub fn estimate_messages_tokens(messages: &[Value], bytes_per_token: f64) -> usize {
    messages
        .iter()
        .map(|m| estimate_message_tokens(m, bytes_per_token))
        .sum()
}

/// Fingerprint of a message slice to avoid repeatedly retrying an unchanged range that failed
/// to shrink.
pub fn slice_fingerprint(messages: &[Value]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    messages.len().hash(&mut hasher);
    for msg in messages {
        msg.get("role").and_then(Value::as_str).hash(&mut hasher);
        if let Some(s) = msg.get("content").and_then(Value::as_str) {
            s.len().hash(&mut hasher);
            s.get(..s.floor_char_boundary(64)).hash(&mut hasher);
        } else if let Some(arr) = msg.get("content").and_then(Value::as_array) {
            arr.len().hash(&mut hasher);
        }
        if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) {
            calls.len().hash(&mut hasher);
        }
    }
    hasher.finish()
}

/// Returns true if every assistant `tool_call` in `slice` has been matched by a `tool` result
/// (no dangling open tool calls at the end of `slice`).
pub fn is_tool_pair_balanced(slice: &[Value]) -> bool {
    let mut open: isize = 0;
    for msg in slice {
        match msg.get("role").and_then(Value::as_str) {
            Some("assistant") => {
                if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) {
                    open += calls.len() as isize;
                }
            }
            Some("tool") => {
                open = (open - 1).max(0);
            }
            _ => {}
        }
    }
    open == 0
}

fn is_genuine_user_turn(msg: &Value) -> bool {
    if msg.get("role").and_then(Value::as_str) != Some("user") {
        return false;
    }
    if let Some(text) = msg.get("content").and_then(Value::as_str) {
        if text.starts_with(CHECKPOINT_HEADER)
            || text.starts_with("Attached image(s) captured by the tool above")
        {
            return false;
        }
    } else if let Some(arr) = msg.get("content").and_then(Value::as_array) {
        let is_tool_capture = arr.iter().any(|part| {
            part.get("text")
                .and_then(Value::as_str)
                .is_some_and(|t| t.starts_with("Attached image(s) captured by the tool above"))
        });
        if is_tool_capture {
            return false;
        }
    }
    true
}

/// Finds a tool-pair-safe split index `split` in `messages` (where `messages[0]` is `system`):
/// - `messages[1..split]` will be summarized into a checkpoint.
/// - `messages[split..]` keeps the last `keep_recent_turns` genuine user turns verbatim.
/// Returns `None` if there are not enough earlier messages to safely compact.
pub fn find_compaction_split(messages: &[Value], keep_recent_turns: usize) -> Option<usize> {
    if messages.len() <= 3 {
        return None;
    }
    let keep = keep_recent_turns.max(1);
    let user_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .skip(1)
        .filter(|(_, m)| is_genuine_user_turn(m))
        .map(|(idx, _)| idx)
        .collect();

    let mut split = if user_indices.len() > keep {
        user_indices[user_indices.len() - keep]
    } else if messages.len() > 6 {
        // Long single-turn agent tool loop: compact earlier tool steps while keeping the
        // current user prompt (index 1) intact? No — preserve the latest ~4 messages verbatim
        // and compact earlier tool steps after the initial user turn, or fallback to latest tail.
        let candidate = messages.len().saturating_sub(4);
        if candidate > 2 {
            candidate
        } else {
            return None;
        }
    } else {
        return None;
    };

    // Never split between an assistant tool_call and its tool result(s).
    while split > 2 && !is_tool_pair_balanced(&messages[1..split]) {
        split -= 1;
    }
    if split <= 2 || !is_tool_pair_balanced(&messages[1..split]) {
        return None;
    }
    // Also make sure the kept tail doesn't start with an orphaned `tool` message.
    while split < messages.len()
        && messages[split].get("role").and_then(Value::as_str) == Some("tool")
    {
        split += 1;
    }
    if split <= 2 || split >= messages.len() || !is_tool_pair_balanced(&messages[1..split]) {
        return None;
    }
    Some(split)
}

/// Tier 1a: Deterministically prunes the middle of old oversized `tool` messages before
/// `protect_tail_from`, keeping `4096` head chars and `1024` tail chars (UTF-8 safe).
pub fn prune_old_tool_results(messages: &mut [Value], protect_tail_from: usize) -> usize {
    let limit = protect_tail_from.min(messages.len());
    let mut pruned = 0usize;
    for msg in messages.iter_mut().take(limit).skip(1) {
        if msg.get("role").and_then(Value::as_str) != Some("tool") {
            continue;
        }
        let Some(text) = msg.get("content").and_then(Value::as_str) else {
            continue;
        };
        if text.contains("pruned from middle of earlier tool result") {
            continue;
        }
        let char_count = text.chars().count();
        if char_count <= TOOL_PRUNE_THRESHOLD_CHARS {
            continue;
        }
        let head: String = text.chars().take(TOOL_PRUNE_HEAD_CHARS).collect();
        let tail: String = text
            .chars()
            .skip(char_count.saturating_sub(TOOL_PRUNE_TAIL_CHARS))
            .collect();
        let omitted = char_count.saturating_sub(TOOL_PRUNE_HEAD_CHARS + TOOL_PRUNE_TAIL_CHARS);
        msg["content"] = Value::String(format!(
            "{head}\n\n[... {omitted} characters pruned from middle of earlier tool result ...]\n\n{tail}"
        ));
        pruned += 1;
    }
    pruned
}

/// Tier 1b: Replaces inline base64 `image_url` blocks in messages before `protect_tail_from`
/// with compact text placeholders so old images do not bloat context across turns.
pub fn offload_old_images(messages: &mut [Value], protect_tail_from: usize) -> usize {
    let limit = protect_tail_from.min(messages.len());
    let mut offloaded = 0usize;
    for msg in messages.iter_mut().take(limit).skip(1) {
        let Some(parts) = msg.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        for part in parts.iter_mut() {
            if part.get("type").and_then(Value::as_str) == Some("image_url") {
                *part = json!({
                    "type": "text",
                    "text": "[Previously attached image omitted during compaction]"
                });
                offloaded += 1;
            }
        }
    }
    offloaded
}

/// Clips a single message's text content (60% head / 40% tail) ONLY for the copy sent to the
/// summarizer when a single giant message exceeds the chunk budget.
pub fn clip_message_for_summarizer(
    msg: &Value,
    max_tokens: usize,
    bytes_per_token: f64,
) -> Value {
    if estimate_message_tokens(msg, bytes_per_token) <= max_tokens {
        return msg.clone();
    }
    let mut cloned = msg.clone();
    let max_chars = ((max_tokens as f64) * bytes_per_token.clamp(1.0, 6.0))
        .round()
        .max(400.0) as usize;
    let clip_str = |s: &str| -> String {
        let total = s.chars().count();
        if total <= max_chars {
            return s.to_owned();
        }
        let head_n = ((max_chars as f64) * 0.6).ceil() as usize;
        let tail_n = max_chars.saturating_sub(head_n);
        let omitted = total.saturating_sub(head_n + tail_n);
        let head: String = s.chars().take(head_n).collect();
        let tail: String = s.chars().skip(total.saturating_sub(tail_n)).collect();
        format!(
            "{head}\n\n[… {omitted} characters omitted from middle for summarization …]\n\n{tail}"
        )
    };
    if let Some(text) = cloned.get("content").and_then(Value::as_str) {
        cloned["content"] = Value::String(clip_str(text));
    } else if let Some(parts) = cloned.get_mut("content").and_then(Value::as_array_mut) {
        for part in parts.iter_mut() {
            if let Some(text) = part.get("text").and_then(Value::as_str) {
                part["text"] = Value::String(clip_str(text));
            }
        }
    }
    cloned
}

/// Splits a prefix slice into tool-pair-safe chunks that each fit within `chunk_budget` tokens.
pub fn split_for_summarizer(
    prefix: &[Value],
    chunk_budget: usize,
    bytes_per_token: f64,
) -> Vec<Vec<Value>> {
    let room = chunk_budget.max(1024);
    let single_limit = (room * 4) / 5;
    let sized: Vec<Value> = prefix
        .iter()
        .map(|m| clip_message_for_summarizer(m, single_limit, bytes_per_token))
        .collect();
    let costs: Vec<usize> = sized
        .iter()
        .map(|m| estimate_message_tokens(m, bytes_per_token))
        .collect();

    let mut chunks = Vec::new();
    let mut start = 0usize;
    let mut used = 0usize;
    for i in 0..sized.len() {
        if i > start && used + costs[i] > room {
            let mut cut = i;
            while cut > start + 1 && !is_tool_pair_balanced(&sized[start..cut]) {
                cut -= 1;
            }
            if !is_tool_pair_balanced(&sized[start..cut]) {
                cut = i;
            }
            chunks.push(sized[start..cut].to_vec());
            start = cut;
            used = costs[start..i].iter().sum();
        }
        used += costs[i];
    }
    if start < sized.len() {
        chunks.push(sized[start..].to_vec());
    }
    chunks
}

/// Extracts the inner summary body (unwrapping `<compacted-summary>` tags if present) and
/// validates it is non-empty and strictly smaller than the shadowed prefix.
pub fn normalize_and_validate_summary(
    raw: &str,
    prefix_tokens: usize,
    bytes_per_token: f64,
) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let body = if let Some(start) = trimmed.find("<compacted-summary>") {
        let after = &trimmed[start + "<compacted-summary>".len()..];
        let inner = if let Some(end) = after.rfind("</compacted-summary>") {
            &after[..end]
        } else {
            after
        };
        inner.trim()
    } else {
        trimmed
    };
    if body.is_empty() {
        return None;
    }
    let checkpoint = format_checkpoint_message(body);
    let summary_tokens = estimate_message_tokens(&checkpoint, bytes_per_token);
    if summary_tokens >= prefix_tokens {
        return None;
    }
    Some(body.to_owned())
}

pub fn format_checkpoint_message(summary_body: &str) -> Value {
    json!({
        "role": "user",
        "content": format!(
            "{CHECKPOINT_HEADER}\n\n<compacted-summary>\n{}\n</compacted-summary>",
            summary_body.trim()
        )
    })
}

/// Returns whether automatic pressure compaction should run, including Polystrata-Gamma's
/// fixed-overhead and minimum-source anti-thrash guards.
pub fn should_auto_compact(
    messages: &[Value],
    total_tokens: usize,
    threshold: usize,
    keep_recent_turns: usize,
    bytes_per_token: f64,
) -> Option<usize> {
    if total_tokens < threshold {
        return None;
    }
    let split = find_compaction_split(messages, keep_recent_turns)?;
    let prefix_tokens = estimate_messages_tokens(&messages[1..split], bytes_per_token);
    if prefix_tokens < MIN_SOURCE_TOKENS {
        return None;
    }
    let all_conv_tokens = estimate_messages_tokens(&messages[1..], bytes_per_token);
    let fixed_overhead = total_tokens.saturating_sub(all_conv_tokens);
    if fixed_overhead > 0 && fixed_overhead.saturating_add(MIN_SUMMARY_TOKENS) >= threshold {
        return None;
    }
    Some(split)
}

/// Tier 3: Deterministic extractive state-ledger fallback modeled on Polystrata-Gamma's
/// `context-optimizer` (`builtinSelect`): scores excerpts by TF-IDF overlap with the current
/// task + engineering signal words + recency + pinned user goals and extracts touched paths.
pub fn extractive_fallback_summary(prefix: &[Value], focus_text: &str, max_chars: usize) -> String {
    let budget = max_chars.clamp(1200, 12000);
    let mut user_goals: Vec<String> = Vec::new();
    let mut tool_actions: Vec<String> = Vec::new();
    let mut candidates: Vec<(usize, String, String)> = Vec::new();
    let mut touched_paths: Vec<String> = Vec::new();
    let mut seen_paths: HashSet<String> = HashSet::new();

    for (idx, msg) in prefix.iter().enumerate() {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("note");
        let text = extract_text(msg);
        for path in extract_paths(&text) {
            if seen_paths.insert(path.clone()) && touched_paths.len() < 24 {
                touched_paths.push(path);
            }
        }
        if role == "assistant" {
            if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) {
                for call in calls {
                    let name = call
                        .pointer("/function/name")
                        .and_then(Value::as_str)
                        .unwrap_or("tool");
                    let args = call
                        .pointer("/function/arguments")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    for path in extract_paths(args) {
                        if seen_paths.insert(path.clone()) && touched_paths.len() < 24 {
                            touched_paths.push(path);
                        }
                    }
                    let short_args = truncate_chars(args.trim(), 120);
                    let entry = if short_args.is_empty() {
                        name.to_owned()
                    } else {
                        format!("{name}({short_args})")
                    };
                    if tool_actions.len() < 20 {
                        tool_actions.push(entry);
                    }
                }
            }
        }
        if !text.trim().is_empty() {
            if role == "user" && !text.starts_with(CHECKPOINT_HEADER) {
                user_goals.push(truncate_chars(text.trim(), 300));
            } else {
                candidates.push((idx, role.to_owned(), truncate_chars(text.trim(), 420)));
            }
        }
    }

    let focus_terms = tokenize_terms(focus_text);
    let mut df: HashMap<String, usize> = HashMap::new();
    let cand_terms: Vec<HashSet<String>> = candidates
        .iter()
        .map(|(_, _, text)| {
            let terms = tokenize_terms(text);
            for t in &terms {
                if focus_terms.contains(t) {
                    *df.entry(t.clone()).or_insert(0) += 1;
                }
            }
            terms
        })
        .collect();

    let total = candidates.len().max(1) as f64;
    let mut scored: Vec<(usize, f64)> = candidates
        .iter()
        .enumerate()
        .map(|(i, (_, role, text))| {
            let lex: f64 = cand_terms[i]
                .iter()
                .filter(|t| focus_terms.contains(*t))
                .map(|t| 1.0 / (*df.get(t).unwrap_or(&1) as f64))
                .sum();
            let recency = (i + 1) as f64 / total;
            let signal = if has_engineering_signal(text) {
                0.35
            } else {
                0.0
            };
            let role_boost = if role == "assistant" { 0.15 } else { 0.05 };
            (i, lex * 2.5 + signal + role_boost + recency * 0.25)
        })
        .collect();
    scored.sort_by(|a, b| b.1.total_cmp(&a.1));

    let mut picked: Vec<usize> = scored.into_iter().take(8).map(|(i, _)| i).collect();
    picked.sort_unstable();

    let mut out = String::new();
    out.push_str("### 1. Goal & Constraints\n");
    if user_goals.is_empty() {
        out.push_str("- (Continued from earlier turns)\n");
    } else {
        for goal in user_goals.iter().take(4) {
            out.push_str(&format!("- {}\n", goal.replace('\n', " ")));
        }
    }

    out.push_str("\n### 2. Touched Files & Symbols\n");
    if touched_paths.is_empty() {
        out.push_str("- (No explicit file paths recorded)\n");
    } else {
        for path in &touched_paths {
            out.push_str(&format!("- `{path}`\n"));
        }
    }

    out.push_str("\n### 3. Verified Checks & Tool Actions\n");
    if tool_actions.is_empty() {
        out.push_str("- (No tool executions recorded in compacted range)\n");
    } else {
        for action in tool_actions.iter().rev().take(10).rev() {
            out.push_str(&format!("- `{action}`\n"));
        }
    }

    out.push_str("\n### 4. Key Evidence & Earlier Context\n");
    if picked.is_empty() {
        out.push_str("- (Earlier turns compacted)\n");
    } else {
        for i in picked {
            let (_, role, text) = &candidates[i];
            let line = format!("- **{role}**: {}\n", text.replace('\n', " "));
            if out.len() + line.len() > budget {
                break;
            }
            out.push_str(&line);
        }
    }

    out.push_str("\n### 5. Current State & Next Step\n");
    out.push_str("- Continue from the verbatim recent turns below without repeating completed work.\n");
    truncate_chars(&out, budget)
}

/// Replaces `messages[1..split]` with a single structured `<compacted-summary>` checkpoint,
/// keeping `messages[0]` (system) and `messages[split..]` (recent turns) verbatim.
pub fn replace_prefix_with_checkpoint(messages: &mut Vec<Value>, split: usize, summary_body: &str) {
    if split <= 1 || split > messages.len() {
        return;
    }
    let tail: Vec<Value> = messages.drain(split..).collect();
    messages.truncate(1);
    messages.push(format_checkpoint_message(summary_body));
    messages.extend(tail);
}

/// Runs the full 3-tier compaction pipeline in place on `messages` (`messages[0]` = system):
/// 1. Prunes oversized old tool outputs and offloads old base64 images before `split`.
/// 2. Calls `summarize_fn` on the KV-cache-preserving prefix (chunk-folded if oversized).
/// 3. Falls back cleanly to deterministic extractive ledger if `summarize_fn` fails or does not shrink.
pub fn compact_messages_with<F>(
    messages: &mut Vec<Value>,
    split: usize,
    model_window: usize,
    bytes_per_token: f64,
    mut summarize_fn: F,
) -> Option<CompactionReport>
where
    F: FnMut(&[Value]) -> Result<String, String>,
{
    if split <= 2 || split >= messages.len() {
        return None;
    }
    let before_tokens = estimate_messages_tokens(messages, bytes_per_token);
    let pruned_tool_results = prune_old_tool_results(messages, split);
    let offloaded_images = offload_old_images(messages, split);
    let prefix = &messages[1..split];
    let prefix_tokens = estimate_messages_tokens(prefix, bytes_per_token);
    let compacted_messages = prefix.len();

    let focus_text = messages[split..]
        .iter()
        .rev()
        .find(|m| is_genuine_user_turn(m))
        .map(extract_text)
        .unwrap_or_default();

    let system = messages[0].clone();
    let chunk_budget = if model_window > WINDOW_SLACK_TOKENS * 2 {
        model_window
            .saturating_sub(WINDOW_SLACK_TOKENS * 2)
            .saturating_sub(estimate_message_tokens(&system, bytes_per_token))
            .max(2048)
    } else {
        usize::MAX / 2
    };

    let chunks = if prefix_tokens > chunk_budget {
        split_for_summarizer(prefix, chunk_budget, bytes_per_token)
    } else {
        vec![prefix.to_vec()]
    };

    let mut running_summary: Option<String> = None;
    let mut llm_ok = true;
    for chunk in &chunks {
        let mut req_msgs = Vec::with_capacity(chunk.len() + 3);
        req_msgs.push(system.clone());
        if let Some(prev) = &running_summary {
            req_msgs.push(format_checkpoint_message(prev));
        }
        req_msgs.extend(chunk.iter().cloned());
        req_msgs.push(json!({
            "role": "user",
            "content": COMPACTION_INSTRUCTION
        }));
        match summarize_fn(&req_msgs) {
            Ok(raw) => {
                let chunk_tokens = estimate_messages_tokens(chunk, bytes_per_token)
                    + running_summary
                        .as_ref()
                        .map_or(0, |s| estimate_message_tokens(&format_checkpoint_message(s), bytes_per_token));
                if let Some(valid) =
                    normalize_and_validate_summary(&raw, chunk_tokens.max(MIN_SOURCE_TOKENS), bytes_per_token)
                {
                    running_summary = Some(valid);
                } else {
                    llm_ok = false;
                    break;
                }
            }
            Err(_) => {
                llm_ok = false;
                break;
            }
        }
    }

    let (summary_body, used_llm) = match running_summary {
        Some(body) if llm_ok => {
            let candidate_tokens =
                estimate_message_tokens(&format_checkpoint_message(&body), bytes_per_token);
            if candidate_tokens < prefix_tokens {
                (body, true)
            } else {
                let fallback =
                    extractive_fallback_summary(prefix, &focus_text, (prefix_tokens * 2).min(6000));
                (fallback, false)
            }
        }
        _ => {
            let fallback =
                extractive_fallback_summary(prefix, &focus_text, (prefix_tokens * 2).min(6000));
            (fallback, false)
        }
    };

    replace_prefix_with_checkpoint(messages, split, &summary_body);
    let after_tokens = estimate_messages_tokens(messages, bytes_per_token);
    Some(CompactionReport {
        before_tokens,
        after_tokens,
        compacted_messages,
        pruned_tool_results,
        offloaded_images,
        used_llm,
    })
}

fn extract_text(msg: &Value) -> String {
    if let Some(s) = msg.get("content").and_then(Value::as_str) {
        return s.to_owned();
    }
    if let Some(arr) = msg.get("content").and_then(Value::as_array) {
        let mut out = String::new();
        for part in arr {
            if let Some(text) = part.get("text").and_then(Value::as_str) {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(text);
            }
        }
        return out;
    }
    String::new()
}

fn tokenize_terms(text: &str) -> HashSet<String> {
    let mut set = HashSet::new();
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            for lc in ch.to_lowercase() {
                cur.push(lc);
            }
        } else {
            if cur.len() >= 4 {
                set.insert(std::mem::take(&mut cur));
            } else {
                cur.clear();
            }
        }
    }
    if cur.len() >= 4 {
        set.insert(cur);
    }
    set
}

fn has_engineering_signal(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("error")
        || lower.contains("fail")
        || lower.contains("pass")
        || lower.contains("fixed")
        || lower.contains("created")
        || lower.contains("updated")
        || lower.contains("exception")
        || lower.contains("panic")
        || lower.contains("warning")
        || lower.contains(".rs:")
        || lower.contains(".py:")
        || lower.contains(".ts:")
        || lower.contains(".js:")
}

fn extract_paths(text: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for raw in text.split_whitespace() {
        let token = raw.trim_matches(|c: char| {
            matches!(
                c,
                '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | ':'
            )
        });
        if token.len() < 4 || token.len() > 180 || token.starts_with("http") {
            continue;
        }
        if (token.contains('/') || token.ends_with(".rs") || token.ends_with(".toml"))
            && token.contains('.')
            && !token.contains("..")
            && token
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | ':'))
        {
            paths.push(token.to_owned());
        }
    }
    paths
}

fn truncate_chars(text: &str, max: usize) -> String {
    let mut iter = text.chars();
    let prefix: String = iter.by_ref().take(max).collect();
    if iter.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_threshold_respects_user_k_and_model_window() {
        let cfg = CompactionConfig {
            enabled: true,
            every_k_tokens: 32,
            keep_recent_turns: 4,
        };
        assert_eq!(cfg.effective_threshold(0), 32_000);
        assert_eq!(cfg.effective_threshold(131_072), 32_000);
        assert_eq!(cfg.effective_threshold(16_384), 13_107);
    }

    #[test]
    fn split_preserves_recent_turns_and_tool_pairs() {
        let messages = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "turn 1"}),
            json!({"role": "assistant", "tool_calls": [{"id": "c1", "function": {"name": "read_file", "arguments": "{}"}}]}),
            json!({"role": "tool", "tool_call_id": "c1", "content": "file body"}),
            json!({"role": "assistant", "content": "done 1"}),
            json!({"role": "user", "content": "turn 2"}),
            json!({"role": "assistant", "content": "done 2"}),
            json!({"role": "user", "content": "turn 3"}),
            json!({"role": "assistant", "content": "done 3"}),
        ];
        let split = find_compaction_split(&messages, 2).expect("should find split");
        assert_eq!(split, 5);
        assert!(is_tool_pair_balanced(&messages[1..split]));
        assert_eq!(messages[split]["content"], "turn 2");
    }

    #[test]
    fn tier1_prunes_oversized_tool_results_and_offloads_old_images() {
        let big = "A".repeat(5000) + &"B".repeat(5000) + &"C".repeat(2000);
        let mut messages = vec![
            json!({"role": "system", "content": "sys"}),
            json!({
                "role": "user",
                "content": [
                    {"type": "text", "text": "Look at this"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
                ]
            }),
            json!({"role": "tool", "tool_call_id": "c1", "content": big}),
            json!({
                "role": "user",
                "content": [
                    {"type": "text", "text": "Current image"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,BBBB"}}
                ]
            }),
        ];
        let pruned = prune_old_tool_results(&mut messages, 3);
        let offloaded = offload_old_images(&mut messages, 3);
        assert_eq!(pruned, 1);
        assert_eq!(offloaded, 1);
        assert!(messages[2]["content"].as_str().unwrap().contains("pruned from middle"));
        assert_eq!(messages[1]["content"][1]["type"], "text");
        // Current turn image at index 3 stays intact!
        assert_eq!(messages[3]["content"][1]["type"], "image_url");
    }

    #[test]
    fn compact_messages_uses_llm_and_falls_back_cleanly() {
        let mut messages = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": format!("Please fix src/widget/frame.rs {}", "details ".repeat(300))}),
            json!({"role": "assistant", "content": format!("Fixed frame.rs {}", "trace ".repeat(300))}),
            json!({"role": "user", "content": "Now update src/settings.rs"}),
            json!({"role": "assistant", "content": "Done"}),
            json!({"role": "user", "content": "Latest question"}),
        ];
        let split = find_compaction_split(&messages, 1).unwrap();
        let report = compact_messages_with(&mut messages, split, 65536, 3.5, |_req| {
            Ok("<compacted-summary>\n### 1. Goal\nFixed frame.rs and settings.rs\n</compacted-summary>".to_owned())
        })
        .unwrap();
        assert!(report.used_llm);
        assert!(report.after_tokens < report.before_tokens);
        assert_eq!(messages.len(), 3);
        assert!(messages[1]["content"].as_str().unwrap().contains("<compacted-summary>"));
        assert_eq!(messages[2]["content"], "Latest question");

        // Now verify graceful extractive fallback when LLM call fails!
        let mut fallback_msgs = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": format!("Investigate src/paned.rs error {}", "x ".repeat(400))}),
            json!({"role": "assistant", "content": format!("Root cause in src/paned.rs:42 {}", "y ".repeat(400))}),
            json!({"role": "user", "content": "Check src/paned.rs again"}),
        ];
        let split2 = find_compaction_split(&fallback_msgs, 1).unwrap();
        let report2 = compact_messages_with(&mut fallback_msgs, split2, 65536, 3.5, |_| {
            Err("timeout".to_owned())
        })
        .unwrap();
        assert!(!report2.used_llm);
        assert!(report2.after_tokens < report2.before_tokens);
        assert!(fallback_msgs[1]["content"].as_str().unwrap().contains("src/paned.rs"));
    }

    #[test]
    fn anti_thrash_guard_skips_when_fixed_overhead_exceeds_threshold() {
        let tiny_conv = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "a ".repeat(400)}),
            json!({"role": "assistant", "content": "b ".repeat(400)}),
            json!({"role": "user", "content": "current"}),
        ];
        // Fixed system+tools overhead (~4300) already exceeds the 4000-token threshold:
        assert!(should_auto_compact(&tiny_conv, 4800, 4000, 1, 3.5).is_none());

        // Large conversation (~6500 tokens) with low fixed overhead (~500) triggers cleanly:
        let big_conv = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "a ".repeat(5500)}),
            json!({"role": "assistant", "content": "b ".repeat(5500)}),
            json!({"role": "user", "content": "current"}),
        ];
        let conv_tokens = estimate_messages_tokens(&big_conv[1..], 3.5);
        assert_eq!(
            should_auto_compact(&big_conv, conv_tokens + 500, 4000, 1, 3.5),
            Some(3)
        );
    }
}
