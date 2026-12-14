//! Shared string, process, and OpenAI tool-schema helpers used across Umbra modules.

use serde_json::{json, Value};
use std::process::{Command, Stdio};

/// Truncates `text` to at most `max_chars` Unicode scalar values, appending `suffix` if shortened.
pub fn truncate_with_suffix(text: &str, max_chars: usize, suffix: &str) -> String {
    match text.char_indices().nth(max_chars) {
        None => text.to_owned(),
        Some((end, _)) => format!("{}{suffix}", &text[..end]),
    }
}

/// Truncates `text` to `max_chars`, appending `\n… [truncated]` when shortened.
pub fn truncate_block(text: &str, max_chars: usize) -> String {
    truncate_with_suffix(text, max_chars, "\n… [truncated]")
}

/// Truncates `text` to `max_chars`, appending `…` when shortened.
pub fn truncate_ellipsis(text: &str, max_chars: usize) -> String {
    truncate_with_suffix(text, max_chars, "…")
}

/// Builds a standard OpenAI-compatible function tool definition.
pub fn tool_def(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    tool_def_opts(name, description, properties, required, false)
}

/// Builds a strict OpenAI-compatible function tool definition (`additionalProperties: false`).
pub fn strict_tool_def(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    tool_def_opts(name, description, properties, required, true)
}

fn tool_def_opts(
    name: &str,
    description: &str,
    properties: Value,
    required: &[&str],
    strict: bool,
) -> Value {
    let mut params = json!({
        "type": "object",
        "properties": properties,
    });
    if !required.is_empty() {
        params["required"] = json!(required);
    }
    if strict {
        params["additionalProperties"] = json!(false);
    }
    json!({
        "type": "function",
        "function": {
            "name": name,
            "description": description,
            "parameters": params,
        }
    })
}

/// Terminates a process and its process group / tree (`-KILL` when `force`, `-TERM` otherwise).
#[cfg(unix)]
pub fn terminate_process_tree(pid: u32, force: bool) {
    if pid == 0 {
        return;
    }
    let sig = if force { "-KILL" } else { "-TERM" };
    let neg = format!("-{pid}");
    for target in [neg.as_str(), &pid.to_string()] {
        let _ = Command::new("kill")
            .args([sig, target])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

#[cfg(not(unix))]
pub fn terminate_process_tree(pid: u32, _force: bool) {
    if pid == 0 {
        return;
    }
    let _ = Command::new("taskkill")
        .args(["/F", "/T", "/PID", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}
