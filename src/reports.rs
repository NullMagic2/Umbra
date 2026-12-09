//! Workflow reports: a structured JSON document per symbol or module, rendered by Umbra.
//!
//! The model only fills in facts (summary, role, variables, flow steps, relations, risks); Umbra
//! owns the layout. Each report is saved as `<project dir>/reports/<name>.json` (the source of
//! truth) plus `<name>.html` (rendered from it, for the browser). The native report view reads
//! the JSON.
//!
//! The project tree's "HTML workflow" action runs its own pipeline (see
//! `AgentClient::generate_workflow_report`); the chat agent has a `save_report` tool it uses when
//! the user asks for a report.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub const REPORTS_DIR: &str = "reports";

/// The reports folder for `project_dir` (the project root, or the file's folder without one).
pub fn reports_dir(project_dir: &Path) -> PathBuf {
    project_dir.join(REPORTS_DIR)
}

/// A safe report base name (no extension): letters, digits, `-` and `_` only. Never contains a
/// path separator, so it cannot escape the reports folder.
pub fn sanitize_base_name(name: &str) -> String {
    let trimmed = name.trim();
    let base = [".html", ".htm", ".json"]
        .iter()
        .find_map(|ext| trimmed.strip_suffix(ext))
        .unwrap_or(trimmed);
    let mut out = String::with_capacity(base.len());
    for ch in base.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    let out = out.trim_matches('_').to_owned();
    let out = if out.is_empty() { "report".to_owned() } else { out };
    // Keep names comfortably below file system limits.
    out.chars().take(120).collect()
}

/// Base name for a file (`main_rs`) or one of its symbols (`main_rs__build`).
pub fn report_base_name(file: &Path, symbol: Option<&str>) -> String {
    let file_part = file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "module".to_owned());
    match symbol {
        Some(sym) => sanitize_base_name(&format!("{file_part}__{sym}")),
        None => sanitize_base_name(&file_part),
    }
}

/// The JSON report path for a base name inside `dir`.
pub fn json_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{}.json", sanitize_base_name(name)))
}

/// The rendered HTML next to a JSON report.
pub fn html_path_for(json: &Path) -> PathBuf {
    json.with_extension("html")
}

// --- The report document ---

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct VarEntry {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: String,
    pub purpose: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Branch {
    pub when: String,
    /// 1-based step number this branch jumps to (0 = leaves the flow).
    pub goto: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct FlowStep {
    pub step: String,
    pub detail: String,
    /// input, process, decision, call, output or side_effect.
    pub kind: String,
    pub branches: Vec<Branch>,
    /// 1-based line where this step happens.
    pub line: Option<usize>,
    /// Function or method that contains this step.
    pub symbol: String,
    /// File of this step when it is not the report's file (relative to the project folder).
    pub file: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Relation {
    pub symbol: String,
    pub module: String,
    /// caller, callee, reads, writes or uses.
    pub relation: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Risk {
    /// low, medium or high.
    pub severity: String,
    pub issue: String,
    pub line: Option<usize>,
    pub suggestion: String,
}

/// One workflow report. The first block is filled in by Umbra, the rest by the model.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct WorkflowReport {
    pub subject: String,
    pub kind: String,
    pub module: String,
    pub file: String,
    pub line: usize,
    pub generated_unix: u64,
    pub model: String,

    pub title: String,
    pub summary: String,
    pub role: String,
    pub globals: Vec<VarEntry>,
    pub locals: Vec<VarEntry>,
    pub flow: Vec<FlowStep>,
    pub relations: Vec<Relation>,
    pub risks: Vec<Risk>,
    pub notes: Vec<String>,
}

/// JSON schema of the model-written part (used for the prompt and the chat tool).
pub fn content_schema() -> Value {
    let var = serde_json::json!({
        "type": "object",
        "properties": {
            "name": {"type": "string"},
            "type": {"type": "string"},
            "purpose": {"type": "string", "description": "How it is used here."}
        },
        "required": ["name", "type", "purpose"]
    });
    serde_json::json!({
        "type": "object",
        "properties": {
            "title": {"type": "string", "description": "Short report title."},
            "summary": {"type": "string", "description": "Two or three short, plain sentences: what it does."},
            "role": {"type": "string", "description": "Two or three short, plain sentences: why it exists and where it fits in the project."},
            "globals": {"type": "array", "items": var, "description": "Globals, constants, statics and struct fields it reads or writes. Empty if none."},
            "locals": {"type": "array", "items": var, "description": "Important local variables."},
            "flow": {
                "type": "array",
                "description": "4 to 12 steps in execution order, entry to exit.",
                "items": {
                    "type": "object",
                    "properties": {
                        "step": {"type": "string", "description": "Short label, at most 8 words."},
                        "detail": {"type": "string", "description": "One sentence."},
                        "line": {"type": "integer", "description": "1-based line number in the file where this step happens, taken from the numbered source."},
                        "symbol": {"type": "string", "description": "Name of the function or method that contains this line."},
                        "file": {"type": "string", "description": "Only when the step is in another file: its path as shown in the context."},
                        "branches": {
                            "type": "array",
                            "description": "Only where the code branches (if, match, loop condition): where each outcome continues.",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "when": {"type": "string"},
                                    "goto": {"type": "integer", "description": "1-based step number, 0 to leave the flow."}
                                },
                                "required": ["when", "goto"]
                            }
                        }
                    },
                    "required": ["step", "detail", "line", "symbol"]
                }
            },
            "relations": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "symbol": {"type": "string"},
                        "module": {"type": "string"},
                        "relation": {"type": "string", "enum": ["caller", "callee", "reads", "writes", "uses"]}
                    },
                    "required": ["symbol", "module", "relation"]
                }
            },
            "risks": {
                "type": "array",
                "description": "Error handling gaps, edge cases, possible leaks, performance concerns.",
                "items": {
                    "type": "object",
                    "properties": {
                        "severity": {"type": "string", "enum": ["low", "medium", "high"]},
                        "issue": {"type": "string"},
                        "line": {"type": "integer"},
                        "suggestion": {"type": "string"}
                    },
                    "required": ["severity", "issue"]
                }
            },
            "notes": {"type": "array", "items": {"type": "string"}}
        },
        "required": ["title", "summary", "role", "globals", "locals", "flow", "relations", "risks"]
    })
}

/// The editable part of the report instructions (Preferences > Report prompt): tone, length
/// and focus. Used by the tree workflow and the chat agent's `save_report` tool.
pub const DEFAULT_REPORT_PROMPT: &str = "\
Write in plain, simple language: short sentences, everyday words.
Explain what the given data structure does locally and in relation to the code.
Don't focus so much on the data type. Instead, think: what does that data type do?
Avoid jargon. Think the user may not be an expert programmer.
For example, don't say: \"this an enum which interacts with the handle x [...]\"
Instead, prefer: \"this variable describes when x is available or not.\"
Keep each step detail, variable purpose and risk to one short sentence.
Do not list callers and callees in the prose; they go in the relations list.
Only state what the code shows; never invent symbols.";

/// Earlier default report prompts; saved copies of these are replaced by the current default.
pub const LEGACY_REPORT_PROMPTS: &[&str] = &["\
Write in plain, simple language: short sentences, everyday words, one idea per sentence.
Explain what the code does before how it does it. Avoid jargon.
Keep the summary and the role to two or three short sentences each.
Keep each step detail, variable purpose and risk to one short sentence.
Do not list callers and callees in the prose; they go in the relations list.
Only state what the code shows; never invent symbols."];

/// Fixed rules that keep the JSON usable, whatever the editable prompt says.
pub const STRUCTURE_RULES: &str = "\
Use empty arrays when a section has nothing. Keep flow step labels short (at most 8 words); put the explanation in `detail`. \
Give every flow step the line number (from the numbered source) and the function where it happens. \
Add `branches` only where the code really branches (if, match, loop condition) and the outcomes continue at different steps, \
giving the 1-based step each outcome continues at.";

/// The full instructions: the user's report prompt (or the default) plus the fixed rules.
pub fn instructions(report_prompt: &str) -> String {
    let prompt = if report_prompt.trim().is_empty() { DEFAULT_REPORT_PROMPT } else { report_prompt.trim() };
    format!("Report instructions:\n{prompt}\n\n{STRUCTURE_RULES}")
}

fn text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.trim().to_owned(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|i| text(Some(i)))
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" "),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn field(v: &Value, keys: &[&str]) -> String {
    keys.iter().map(|k| text(v.get(*k))).find(|s| !s.is_empty()).unwrap_or_default()
}

fn number(v: Option<&Value>) -> Option<usize> {
    match v? {
        Value::Number(n) => n.as_u64().map(|n| n as usize),
        Value::String(s) => s.trim().trim_start_matches("step").trim().parse().ok(),
        _ => None,
    }
}

fn list<'a>(v: &'a Value, keys: &[&str]) -> &'a [Value] {
    keys.iter()
        .find_map(|k| v.get(*k).and_then(Value::as_array))
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn vars(v: &Value, keys: &[&str]) -> Vec<VarEntry> {
    list(v, keys)
        .iter()
        .filter_map(|item| {
            let entry = match item {
                Value::String(s) => VarEntry { name: s.trim().to_owned(), ..Default::default() },
                _ => VarEntry {
                    name: field(item, &["name", "variable", "symbol"]),
                    ty: field(item, &["type", "ty", "data_type"]),
                    purpose: field(item, &["purpose", "usage", "description", "use"]),
                },
            };
            (!entry.name.is_empty()).then_some(entry)
        })
        .collect()
}

impl WorkflowReport {
    /// Reads the model-written fields from loosely shaped JSON (alternative key names, strings
    /// where numbers were expected, plain strings where objects were expected). Umbra's own
    /// fields are read too, so this also loads saved reports.
    pub fn from_value(v: &Value) -> Self {
        let flow = list(v, &["flow", "steps", "flow_steps"])
            .iter()
            .filter_map(|item| {
                let step = match item {
                    Value::String(s) => FlowStep { step: s.trim().to_owned(), ..Default::default() },
                    _ => FlowStep {
                        step: field(item, &["step", "label", "name", "title"]),
                        detail: field(item, &["detail", "description", "details"]),
                        kind: field(item, &["kind", "type"]).to_ascii_lowercase(),
                        branches: list(item, &["branches", "outcomes"])
                            .iter()
                            .map(|b| Branch {
                                when: field(b, &["when", "condition", "label"]),
                                goto: number(b.get("goto").or_else(|| b.get("step"))).unwrap_or(0),
                            })
                            .filter(|b| !b.when.is_empty())
                            .collect(),
                        line: number(item.get("line")).filter(|l| *l > 0),
                        symbol: field(item, &["symbol", "function", "in"]),
                        file: field(item, &["file", "path"]),
                    },
                };
                (!step.step.is_empty()).then_some(step)
            })
            .collect();
        let relations = list(v, &["relations", "callers_and_callees", "dependencies"])
            .iter()
            .map(|r| Relation {
                symbol: field(r, &["symbol", "name"]),
                module: field(r, &["module", "file"]),
                relation: field(r, &["relation", "kind", "type"]).to_ascii_lowercase(),
            })
            .filter(|r| !r.symbol.is_empty())
            .collect();
        let risks = list(v, &["risks", "notes_and_risks", "issues"])
            .iter()
            .map(|r| match r {
                Value::String(s) => Risk { severity: "low".into(), issue: s.trim().to_owned(), ..Default::default() },
                _ => Risk {
                    severity: field(r, &["severity", "level"]).to_ascii_lowercase(),
                    issue: field(r, &["issue", "description", "risk", "problem"]),
                    line: number(r.get("line")),
                    suggestion: field(r, &["suggestion", "fix", "mitigation"]),
                },
            })
            .filter(|r| !r.issue.is_empty())
            .collect();
        let notes = list(v, &["notes"]).iter().map(|n| text(Some(n))).filter(|s| !s.is_empty()).collect();
        Self {
            subject: field(v, &["subject"]),
            kind: field(v, &["kind"]),
            module: field(v, &["module"]),
            file: field(v, &["file"]),
            line: number(v.get("line")).unwrap_or(0),
            generated_unix: v.get("generated_unix").and_then(Value::as_u64).unwrap_or(0),
            model: field(v, &["model"]),
            title: field(v, &["title"]),
            summary: field(v, &["summary", "overview"]),
            role: field(v, &["role", "role_in_project", "role_in_the_project"]),
            globals: vars(v, &["globals", "global_variables", "key_global_variables"]),
            locals: vars(v, &["locals", "local_variables", "key_local_variables"]),
            flow,
            relations,
            risks,
            notes,
        }
    }

    /// Parses the model's answer: the outermost JSON object in it, ignoring fences and prose.
    pub fn parse_answer(answer: &str) -> Option<Self> {
        let start = answer.find('{')?;
        let end = answer.rfind('}')?;
        if end <= start {
            return None;
        }
        let raw = &answer[start..=end];
        let value = serde_json::from_str::<Value>(raw)
            .or_else(|_| crate::agent::parse_tool_arguments(raw))
            .ok()?;
        let report = Self::from_value(&value);
        report.has_content().then_some(report)
    }

    /// True when the model filled in enough to be worth showing.
    pub fn has_content(&self) -> bool {
        !self.summary.is_empty() || !self.flow.is_empty()
    }

    pub fn display_title(&self) -> String {
        if !self.title.is_empty() {
            self.title.clone()
        } else if !self.subject.is_empty() {
            format!("Workflow: {}", self.subject)
        } else {
            "Workflow report".to_owned()
        }
    }

    /// "file:line" (or just the file) for the header.
    pub fn location(&self) -> String {
        match (self.file.is_empty(), self.line) {
            (true, _) => String::new(),
            (false, 0) => self.file.clone(),
            (false, l) => format!("{}:{l}", self.file),
        }
    }

    /// "generated <date> with <model>" for the header.
    pub fn provenance(&self) -> String {
        let mut parts = Vec::new();
        if self.generated_unix > 0 {
            parts.push(format!("generated {}", format_utc(self.generated_unix)));
        }
        if !self.model.is_empty() {
            parts.push(format!("with {}", self.model));
        }
        parts.join(" ")
    }
}

/// `YYYY-MM-DD HH:MM UTC` without a date crate.
fn format_utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Civil-from-days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02} UTC", rem / 3600, (rem % 3600) / 60)
}

// --- Flow diagram (SVG) ---

fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        let word: String = word.chars().take(width).collect();
        if !line.is_empty() && line.chars().count() + 1 + word.chars().count() > width {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(&word);
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

/// Link to a line of a project file, relative to the report (which sits in `<project>/reports/`).
/// In the report window the link opens the file in the editor; in a browser it opens the file.
pub fn source_link(file: &str, line: usize) -> String {
    let encode = |p: &str| p.replace('%', "%25").replace(' ', "%20").replace('#', "%23").replace('?', "%3F");
    if file.starts_with('/') {
        format!("file://{}#L{line}", encode(file))
    } else {
        format!("../{}#L{line}", encode(file))
    }
}

fn short_text(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        let mut t: String = text.chars().take(max - 1).collect();
        t.push('…');
        t
    }
}

// Layout (px). Text widths are estimated from character counts.
const BOX_X: i32 = 16;
const BOX_W: i32 = 520;
const BOX_PAD: i32 = 12;
const TAG_H: i32 = 18;
const LABEL_LINE: i32 = 20;
const DETAIL_LINE: i32 = 17;
const GAP: i32 = 46;
const PILL_STEP: i32 = 22;
const LANE_FIRST: i32 = 40;
const LANE_STEP: i32 = 26;
const LABEL_CHARS: usize = 50;
const DETAIL_CHARS: usize = 72;
const PILL_CHARS: usize = 44;

/// Draws the flow as an SVG flowchart: one box per step top to bottom, joined by arrows. Each
/// box shows its kind, and where in the code it happens as a link (`report_file` is used for
/// steps without a file of their own). Decision branches that jump elsewhere run along lanes
/// to the right and enter their target step from the side; branches that leave the flow end in
/// an "exit" marker.
pub fn flow_svg(steps: &[FlowStep], report_file: &str) -> String {
    if steps.is_empty() {
        return "<p class=\"muted\">No flow steps.</p>".to_owned();
    }
    // Branches: those continuing at the next step label the down arrow; others get a lane.
    struct Jump {
        from: usize,
        to: Option<usize>,
        when: String,
        order: usize,
    }
    let mut jumps = Vec::new();
    let mut next_labels: Vec<Vec<String>> = vec![Vec::new(); steps.len()];
    for (i, s) in steps.iter().enumerate() {
        let mut order = 0;
        for b in &s.branches {
            let target = (b.goto >= 1 && b.goto <= steps.len()).then(|| b.goto - 1);
            if target == Some(i + 1) {
                next_labels[i].push(b.when.clone());
            } else {
                jumps.push(Jump { from: i, to: target, when: b.when.clone(), order });
                order += 1;
            }
        }
    }

    struct Node {
        y: i32,
        h: i32,
        label: Vec<String>,
        detail: Vec<String>,
    }
    let mut nodes = Vec::new();
    let mut y = 12;
    for (i, s) in steps.iter().enumerate() {
        let label = wrap(&s.step, LABEL_CHARS);
        let detail = wrap(&s.detail, DETAIL_CHARS);
        let h = BOX_PAD * 2
            + TAG_H
            + label.len().max(1) as i32 * LABEL_LINE
            + if detail.is_empty() { 0 } else { 4 + detail.len() as i32 * DETAIL_LINE };
        nodes.push(Node { y, h, label, detail });
        let extra = (next_labels[i].len() as i32 - 1).max(0) * PILL_STEP;
        y += h + GAP + extra;
    }
    let bottom = nodes.last().map(|n| n.y + n.h).unwrap_or(0) + 12;

    let lanes = jumps.iter().filter(|j| j.to.is_some()).count() as i32;
    let right = BOX_X + BOX_W;
    let lane_x = |k: i32| right + LANE_FIRST + k * LANE_STEP;
    let has_exit = jumps.iter().any(|j| j.to.is_none());
    let pill_w = |text: &str| short_text(text, PILL_CHARS).chars().count() as i32 * 7 + 14;
    // Exit markers sit past the lanes and past their own labels.
    let exit_x = jumps
        .iter()
        .filter(|j| j.to.is_none())
        .map(|j| right + 6 + pill_w(&j.when) + 14)
        .max()
        .unwrap_or(0)
        .max(lane_x(lanes) + 10);
    let cx = BOX_X + BOX_W / 2;
    let pill_room = jumps
        .iter()
        .map(|j| match j.to {
            Some(t) => right + 6 + pill_w(&format!("{} → step {}", j.when, t + 1)) + 8,
            None => right + 6 + pill_w(&j.when) + 8,
        })
        .chain(next_labels.iter().flatten().map(|l| cx + 10 + pill_w(l) + 8))
        .max()
        .unwrap_or(0);
    let width = if has_exit { exit_x + 64 } else { lane_x(lanes.max(0)) + 16 }.max(pill_room).max(right + 16);

    let mut out = format!(
        "<svg class=\"flow\" xmlns=\"http://www.w3.org/2000/svg\" width=\"{width}\" height=\"{bottom}\" viewBox=\"0 0 {width} {bottom}\" role=\"img\" aria-label=\"Flow diagram\">\n\
         <defs><marker id=\"arr\" viewBox=\"0 0 10 10\" refX=\"9\" refY=\"5\" markerWidth=\"7\" markerHeight=\"7\" orient=\"auto-start-reverse\"><path d=\"M0,0 L10,5 L0,10 z\" class=\"arrowhead\"/></marker></defs>\n"
    );
    let pill = |out: &mut String, x: i32, y: i32, text: &str| {
        let text = short_text(text, PILL_CHARS);
        out.push_str(&format!(
            "<g class=\"pill\"><title>{}</title><rect x=\"{x}\" y=\"{}\" width=\"{}\" height=\"18\" rx=\"9\"/><text x=\"{}\" y=\"{}\">{}</text></g>\n",
            escape_html(&text),
            y - 9,
            pill_w(&text),
            x + 7,
            y + 4,
            escape_html(&text)
        ));
    };

    // Main chain arrows, with one label per outcome that continues at the next step.
    for i in 0..nodes.len().saturating_sub(1) {
        let y1 = nodes[i].y + nodes[i].h;
        let y2 = nodes[i + 1].y;
        out.push_str(&format!(
            "<line class=\"edge\" x1=\"{cx}\" y1=\"{y1}\" x2=\"{cx}\" y2=\"{}\" marker-end=\"url(#arr)\"/>\n",
            y2 - 1
        ));
        let n = next_labels[i].len() as i32;
        let first = (y1 + y2) / 2 - (n - 1) * PILL_STEP / 2;
        for (k, label) in next_labels[i].iter().enumerate() {
            pill(&mut out, cx + 10, first + k as i32 * PILL_STEP, label);
        }
    }

    // Boxes, coloured by the function they are in.
    const FN_COLOURS: [&str; 6] = ["#3b82f6", "#8b5cf6", "#16a34a", "#d97706", "#db2777", "#0891b2"];
    let mut functions: Vec<&str> = Vec::new();
    for (i, (n, s)) in nodes.iter().zip(steps).enumerate() {
        let rx = if s.branches.is_empty() { 6 } else { 16 };
        let key = s.symbol.trim_end_matches("()");
        let idx = functions.iter().position(|f| *f == key).unwrap_or_else(|| {
            functions.push(key);
            functions.len() - 1
        });
        let colour = FN_COLOURS[idx % FN_COLOURS.len()];
        out.push_str(&format!(
            "<g class=\"node\" style=\"--kind:{colour}\"><rect x=\"{BOX_X}\" y=\"{}\" width=\"{BOX_W}\" height=\"{}\" rx=\"{rx}\"/>\n",
            n.y, n.h
        ));
        let tx = BOX_X + BOX_PAD;
        let mut ty = n.y + BOX_PAD + 12;
        // Header: "1  count_words() · small.rs:24", the location linked to that line.
        let file = if s.file.is_empty() { report_file } else { s.file.as_str() };
        let file_name = std::path::Path::new(file)
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut loc = String::new();
        if !s.symbol.is_empty() {
            loc.push_str(&format!("{}()", s.symbol.trim_end_matches("()")));
        }
        let place = match s.line {
            Some(l) if !file_name.is_empty() => format!("{file_name}:{l}"),
            Some(l) => format!("line {l}"),
            None => file_name.clone(),
        };
        if !place.is_empty() {
            if !loc.is_empty() {
                loc.push_str(" · ");
            }
            loc.push_str(&place);
        }
        out.push_str(&format!("<text class=\"num\" x=\"{tx}\" y=\"{ty}\">{}</text>\n", i + 1));
        if !loc.is_empty() {
            let text = format!(
                "<text class=\"loc\" x=\"{}\" y=\"{ty}\">{}</text>",
                tx + 22,
                escape_html(&short_text(&loc, 64))
            );
            match s.line {
                Some(l) if !file.is_empty() => out.push_str(&format!(
                    "<a href=\"{}\"><title>Open {} at line {l}</title>{text}</a>\n",
                    escape_html(&source_link(file, l)),
                    escape_html(file)
                )),
                _ => out.push_str(&format!("{text}\n")),
            }
        }
        ty += TAG_H - 12 + 15;
        for line in &n.label {
            out.push_str(&format!("<text class=\"label\" x=\"{tx}\" y=\"{ty}\">{}</text>\n", escape_html(line)));
            ty += LABEL_LINE;
        }
        if !n.detail.is_empty() {
            ty += 2;
            for line in &n.detail {
                out.push_str(&format!("<text class=\"detail\" x=\"{tx}\" y=\"{ty}\">{}</text>\n", escape_html(line)));
                ty += DETAIL_LINE;
            }
        }
        out.push_str("</g>\n");
    }

    // Jumps along the lanes.
    let mut lane = 0;
    for j in &jumps {
        let from = &nodes[j.from];
        let sy = from.y + 18 + j.order as i32 * PILL_STEP;
        match j.to {
            Some(t) => {
                let to = &nodes[t];
                let ty = to.y + to.h - 14 - lane * 6;
                let lx = lane_x(lane);
                out.push_str(&format!(
                    "<path class=\"edge jump\" d=\"M{right},{sy} H{lx} V{ty} H{}\" marker-end=\"url(#arr)\"/>\n",
                    right + 1
                ));
                pill(&mut out, right + 6, sy, &format!("{} → step {}", j.when, t + 1));
                lane += 1;
            }
            None => {
                out.push_str(&format!(
                    "<path class=\"edge jump\" d=\"M{right},{sy} H{exit_x}\" marker-end=\"url(#arr)\"/>\n\
                     <g class=\"exit\"><rect x=\"{}\" y=\"{}\" width=\"52\" height=\"20\" rx=\"10\"/><text x=\"{}\" y=\"{}\">exit</text></g>\n",
                    exit_x + 2,
                    sy - 10,
                    exit_x + 14,
                    sy + 4
                ));
                pill(&mut out, right + 6, sy, &j.when);
            }
        }
    }
    out.push_str("</svg>");
    out
}

// --- Call tree (SVG) ---

/// Splits CodeGraph-style ids into (kind, readable name):
/// "function:tlabel" → ("function", "tlabel"), "impl Counter/method:new" → ("method", "Counter::new").
/// Plain names have no kind.
fn split_kind(symbol: &str) -> (String, String) {
    let (parent, last) = match symbol.rsplit_once('/') {
        Some((p, l)) => (Some(p), l),
        None => (None, symbol),
    };
    let (kind, name) = match last.split_once(':') {
        Some((k, n)) if !k.is_empty() && !n.is_empty() && !n.starts_with(':') && k.chars().all(|c| c.is_ascii_alphabetic() || c == '_') => {
            (k.to_owned(), n.to_owned())
        }
        _ => return (String::new(), symbol.to_owned()),
    };
    let name = match parent {
        Some(p) => {
            let owner = p.rsplit(' ').next().unwrap_or(p);
            let owner = owner.rsplit_once(':').map(|(_, o)| o).unwrap_or(owner);
            format!("{owner}::{name}")
        }
        None => name,
    };
    (kind, name)
}

/// Draws callers on the left, the subject in the middle and callees (and other things it uses)
/// on the right, with arrows in the direction of the call.
pub fn call_tree_svg(subject: &str, relations: &[Relation]) -> String {
    const NODE_W: i32 = 230;
    const NODE_H: i32 = 46;
    const ROW: i32 = 58;
    const COL_GAP: i32 = 110;
    const TOP: i32 = 30;
    let callers: Vec<&Relation> = relations.iter().filter(|r| r.relation == "caller").collect();
    let others: Vec<&Relation> = relations.iter().filter(|r| r.relation != "caller").collect();
    let rows = callers.len().max(others.len()).max(1) as i32;
    let height = TOP + rows * ROW + 4;
    let has_left = !callers.is_empty();
    let has_right = !others.is_empty();
    let x_left = 8;
    let x_mid = if has_left { x_left + NODE_W + COL_GAP } else { x_left };
    let x_right = x_mid + NODE_W + COL_GAP;
    let width = if has_right { x_right + NODE_W + 8 } else { x_mid + NODE_W + 8 };
    let col_y = |count: usize, i: usize| TOP + (rows - count as i32) * ROW / 2 + i as i32 * ROW;
    let mid_y = TOP + (rows * ROW - ROW) / 2;

    let mut out = format!(
        "<svg class=\"flow calls\" xmlns=\"http://www.w3.org/2000/svg\" width=\"{width}\" height=\"{height}\" viewBox=\"0 0 {width} {height}\" role=\"img\" aria-label=\"Callers and callees\">\n\
         <defs><marker id=\"carr\" viewBox=\"0 0 10 10\" refX=\"9\" refY=\"5\" markerWidth=\"7\" markerHeight=\"7\" orient=\"auto\"><path d=\"M0,0 L10,5 L0,10 z\" class=\"arrowhead\"/></marker></defs>\n"
    );
    if has_left {
        out.push_str(&format!("<text class=\"colhead\" x=\"{x_left}\" y=\"16\">CALLERS</text>\n"));
    }
    if has_right {
        out.push_str(&format!("<text class=\"colhead\" x=\"{x_right}\" y=\"16\">CALLEES AND USES</text>\n"));
    }
    let node = |out: &mut String, x: i32, y: i32, rel: Option<&Relation>, title: &str, class: &str| {
        let (kind, name) = split_kind(title);
        let name: String = name.chars().take(28).collect();
        let sub = match rel {
            Some(r) => {
                let mut parts = Vec::new();
                if r.relation != "caller" && r.relation != "callee" && !r.relation.is_empty() {
                    parts.push(r.relation.clone());
                }
                if !r.module.is_empty() {
                    parts.push(r.module.clone());
                }
                parts.join(" · ")
            }
            None => String::new(),
        };
        let _ = &kind;
        let sub: String = sub.chars().take(36).collect();
        out.push_str(&format!(
            "<g class=\"node {class}\"><rect x=\"{x}\" y=\"{y}\" width=\"{NODE_W}\" height=\"{NODE_H}\" rx=\"6\"/>\
             <text class=\"label\" x=\"{}\" y=\"{}\">{}</text><text class=\"detail\" x=\"{}\" y=\"{}\">{}</text></g>\n",
            x + 10,
            y + 20,
            escape_html(&name),
            x + 10,
            y + 37,
            escape_html(&sub)
        ));
    };
    let edge = |out: &mut String, x1: i32, y1: i32, x2: i32, y2: i32| {
        let mx = (x1 + x2) / 2;
        out.push_str(&format!(
            "<path class=\"edge\" d=\"M{x1},{y1} C{mx},{y1} {mx},{y2} {},{y2}\" marker-end=\"url(#carr)\"/>\n",
            x2 - 1
        ));
    };
    let cy = mid_y + NODE_H / 2;
    for (i, r) in callers.iter().enumerate() {
        let y = col_y(callers.len(), i);
        edge(&mut out, x_left + NODE_W, y + NODE_H / 2, x_mid, cy);
        node(&mut out, x_left, y, Some(r), &r.symbol, "k-call");
    }
    for (i, r) in others.iter().enumerate() {
        let y = col_y(others.len(), i);
        edge(&mut out, x_mid + NODE_W, cy, x_right, y + NODE_H / 2);
        let class = match r.relation.as_str() {
            "callee" => "k-output",
            "writes" => "k-effect",
            "reads" => "k-input",
            _ => "k-process",
        };
        node(&mut out, x_right, y, Some(r), &r.symbol, class);
    }
    node(&mut out, x_mid, mid_y, None, subject, "k-decision subject");
    out.push_str("</svg>");
    out
}

// --- HTML ---

pub fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

fn html_var_table(out: &mut String, vars: &[VarEntry]) {
    if vars.is_empty() {
        out.push_str("<p class=\"muted\">None.</p>\n");
        return;
    }
    out.push_str("<table><tr><th>Name</th><th>Type</th><th>Purpose</th></tr>\n");
    for v in vars {
        out.push_str(&format!(
            "<tr><td><code>{}</code></td><td><code>{}</code></td><td>{}</td></tr>\n",
            escape_html(&v.name),
            escape_html(&v.ty),
            escape_html(&v.purpose)
        ));
    }
    out.push_str("</table>\n");
}

const HTML_STYLE: &str = "\
:root{--bg:#ffffff;--fg:#1d2330;--muted:#5f6b7a;--line:#d9dee6;--code:#f3f5f8;--accent:#3b6fd8;--high:#c0392b;--medium:#b9770e;--low:#2e7d32}
@media (prefers-color-scheme: dark){:root{--bg:#16191f;--fg:#dde3ec;--muted:#8d98a8;--line:#2c323c;--code:#1f242c;--accent:#7aa2f7;--high:#ef6b5e;--medium:#e0a84f;--low:#6cc070}}
body{background:var(--bg);color:var(--fg);font:15px/1.55 system-ui,-apple-system,'Segoe UI',sans-serif;max-width:960px;margin:0 auto;padding:24px 16px 48px}
h1{font-size:1.6em;margin:0 0 4px}h2{font-size:1.15em;margin:28px 0 8px;padding-bottom:4px;border-bottom:1px solid var(--line)}
.meta{color:var(--muted);font-size:.9em}.muted{color:var(--muted)}
code,pre{font-family:ui-monospace,'JetBrains Mono','DejaVu Sans Mono',monospace;font-size:.92em}
code{background:var(--code);padding:1px 4px;border-radius:3px}
pre{background:var(--code);padding:14px;border-radius:6px;overflow-x:auto;line-height:1.3}
table{border-collapse:collapse;width:100%;margin:6px 0}th,td{border:1px solid var(--line);padding:6px 8px;text-align:left;vertical-align:top}th{background:var(--code)}
ol li{margin:4px 0}
.flow-wrap{overflow-x:auto;padding:4px 0}
svg.flow{display:block;font-family:system-ui,-apple-system,'Segoe UI',sans-serif}
svg.flow .node rect{fill:var(--code);stroke:var(--kind,var(--muted));stroke-width:1.6}
svg.flow .loc{fill:var(--kind,var(--accent));font-size:12.5px;font-weight:600}svg.flow .num{fill:var(--muted);font-size:12.5px;font-weight:700}svg.flow a:hover .loc{text-decoration:underline}
a.src{color:var(--accent);text-decoration:none}a.src:hover{text-decoration:underline}
svg.flow .node .label{fill:var(--fg);font-size:14.5px;font-weight:600}
svg.flow .node .detail{fill:var(--muted);font-size:12.5px}
svg.flow .edge{stroke:var(--muted);stroke-width:1.5;fill:none}svg.flow .edge.jump{stroke:#d97706;stroke-dasharray:5 3}
svg.flow .arrowhead{fill:var(--muted)}
svg.flow .pill rect{fill:var(--bg);stroke:var(--line)}svg.flow .pill text{fill:var(--fg);font-size:11.5px}
svg.flow .colhead{fill:var(--muted);font-size:11px;font-weight:700;letter-spacing:.08em}
svg.flow .subject rect{stroke-width:2.4}
svg.flow .k-process{--kind:var(--muted)}svg.flow .k-input{--kind:#3b82f6}svg.flow .k-decision{--kind:#d97706}
svg.flow .k-call{--kind:#8b5cf6}svg.flow .k-output{--kind:#16a34a}svg.flow .k-effect{--kind:#dc2626}
svg.flow .exit rect{fill:var(--bg);stroke:#d97706}svg.flow .exit text{fill:#d97706;font-size:12px;font-weight:600}.sev{font-weight:600;text-transform:uppercase;font-size:.8em}.sev.high{color:var(--high)}.sev.medium{color:var(--medium)}.sev.low{color:var(--low)}";

/// Renders the report as a self-contained HTML page (light and dark).
pub fn render_html(r: &WorkflowReport) -> String {
    let mut out = String::new();
    let title = escape_html(&r.display_title());
    out.push_str(&format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n<title>{title}</title>\n<style>\n{HTML_STYLE}\n</style>\n</head>\n<body>\n<h1>{title}</h1>\n"
    ));
    let mut meta = Vec::new();
    if !r.kind.is_empty() || !r.subject.is_empty() {
        meta.push(format!("{} <code>{}</code>", escape_html(&r.kind), escape_html(&r.subject)));
    }
    if !r.module.is_empty() {
        meta.push(format!("module <code>{}</code>", escape_html(&r.module)));
    }
    if !r.location().is_empty() {
        meta.push(escape_html(&r.location()));
    }
    if !r.provenance().is_empty() {
        meta.push(escape_html(&r.provenance()));
    }
    out.push_str(&format!("<p class=\"meta\">{}</p>\n", meta.join(" · ")));

    out.push_str("<h2>Summary</h2>\n");
    out.push_str(&format!("<p>{}</p>\n", escape_html(&r.summary)));
    out.push_str("<h2>Role in the project</h2>\n");
    out.push_str(&format!("<p>{}</p>\n", escape_html(&r.role)));
    out.push_str("<h2>Key global variables</h2>\n");
    html_var_table(&mut out, &r.globals);
    out.push_str("<h2>Key local variables</h2>\n");
    html_var_table(&mut out, &r.locals);
    out.push_str("<h2>Flow diagram</h2>\n");
    out.push_str(&format!("<div class=\"flow-wrap\">{}</div>\n", flow_svg(&r.flow, &r.file)));
    out.push_str("<h2>Callers and callees</h2>\n");
    if r.relations.is_empty() {
        out.push_str("<p class=\"muted\">None found.</p>\n");
    } else {
        let center = if r.subject.is_empty() { r.display_title() } else { r.subject.clone() };
        out.push_str(&format!("<div class=\"flow-wrap\">{}</div>\n", call_tree_svg(&center, &r.relations)));
    }
    out.push_str("<h2>Notes and risks</h2>\n");
    if r.risks.is_empty() && r.notes.is_empty() {
        out.push_str("<p class=\"muted\">None noted.</p>\n");
    }
    if !r.risks.is_empty() {
        out.push_str("<ul>\n");
        for risk in &r.risks {
            let sev = match risk.severity.as_str() {
                "high" | "medium" | "low" => risk.severity.as_str(),
                _ => "low",
            };
            out.push_str(&format!("<li><span class=\"sev {sev}\">{sev}</span> {}", escape_html(&risk.issue)));
            if let Some(line) = risk.line {
                if r.file.is_empty() {
                    out.push_str(&format!(" <span class=\"muted\">(line {line})</span>"));
                } else {
                    out.push_str(&format!(
                        " <a class=\"src\" href=\"{}\">(line {line})</a>",
                        escape_html(&source_link(&r.file, line))
                    ));
                }
            }
            if !risk.suggestion.is_empty() {
                out.push_str(&format!("<br><span class=\"muted\">Suggestion:</span> {}", escape_html(&risk.suggestion)));
            }
            out.push_str("</li>\n");
        }
        out.push_str("</ul>\n");
    }
    for note in &r.notes {
        out.push_str(&format!("<p>{}</p>\n", escape_html(note)));
    }
    out.push_str("</body>\n</html>\n");
    out
}

/// A small page in the report style, for the report window while a report is generated or
/// after it failed.
pub fn status_page(title: &str, message: &str, lines: &[String], error: bool) -> String {
    let mut out = format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<style>\n{HTML_STYLE}\n</style>\n</head>\n<body>\n<h1{}>{}</h1>\n",
        if error { " style=\"color:var(--high)\"" } else { "" },
        escape_html(title)
    );
    if !message.is_empty() {
        out.push_str(&format!("<p>{}</p>\n", escape_html(message)));
    }
    if !lines.is_empty() {
        out.push_str("<ul class=\"muted\">\n");
        for l in lines {
            out.push_str(&format!("<li>{}</li>\n", escape_html(l)));
        }
        out.push_str("</ul>\n");
    }
    out.push_str("</body>\n</html>\n");
    out
}

// --- Saving and loading ---

/// Saves `report` as `dir/<name>.json` plus the rendered `dir/<name>.html`, creating the folder.
/// Returns the JSON path.
pub fn save(dir: &Path, name: &str, report: &WorkflowReport) -> io::Result<PathBuf> {
    fs::create_dir_all(dir)?;
    // Files are shown relative to the project folder (the reports folder's parent).
    let mut owned;
    let mut report = report;
    if let Some(project) = dir.parent() {
        if let Ok(rel) = Path::new(&report.file).strip_prefix(project) {
            owned = report.clone();
            owned.file = rel.display().to_string();
            report = &owned;
        }
    }
    let json = json_path(dir, name);
    let text = serde_json::to_string_pretty(report).map_err(io::Error::other)?;
    fs::write(&json, text)?;
    fs::write(html_path_for(&json), render_html(report))?;
    Ok(json)
}

/// Loads a saved JSON report.
pub fn load(path: &Path) -> io::Result<WorkflowReport> {
    let text = fs::read_to_string(path)?;
    let value: Value = serde_json::from_str(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(WorkflowReport::from_value(&value))
}

/// Seconds since the Unix epoch.
pub fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_safe() {
        assert_eq!(sanitize_base_name("../../etc/passwd"), "etc_passwd");
        assert_eq!(sanitize_base_name("flow of config.html"), "flow_of_config");
        assert_eq!(sanitize_base_name("x.json"), "x");
        assert_eq!(sanitize_base_name(""), "report");
        assert_eq!(report_base_name(Path::new("/p/src/main.rs"), Some("build")), "main_rs__build");
        assert_eq!(report_base_name(Path::new("/p/src/main.rs"), None), "main_rs");
        assert_eq!(json_path(Path::new("/r"), "a b"), Path::new("/r/a_b.json"));
    }

    #[test]
    fn loose_answers_parse() {
        let answer = r#"Here you go:
```json
{"title":"T","summary":"Does x.","role":"Core","globals":["CONFIG"],
 "locals":[{"name":"n","type":"usize","usage":"counter"}],
 "flow":[{"step":"Start","detail":"d","kind":"input"},
         {"label":"Valid?","kind":"decision","branches":[{"when":"no","goto":"4"}]},
         "Work", {"step":"Return","kind":"output"}],
 "relations":[{"name":"main","module":"main","relation":"caller"}],
 "risks":["unchecked unwrap"]}
```"#;
        let r = WorkflowReport::parse_answer(answer).unwrap();
        assert_eq!(r.globals[0].name, "CONFIG");
        assert_eq!(r.locals[0].purpose, "counter");
        assert_eq!(r.flow.len(), 4);
        assert_eq!(r.flow[1].branches[0].goto, 4);
        assert_eq!(r.relations[0].symbol, "main");
        assert_eq!(r.risks[0].issue, "unchecked unwrap");
        assert!(WorkflowReport::parse_answer("no json").is_none());
        assert!(WorkflowReport::parse_answer("{\"title\":\"only\"}").is_none());
    }

    #[test]
    fn diagram_draws_svg_boxes_and_branches() {
        let steps = vec![
            FlowStep { step: "Read input".into(), kind: "input".into(), ..Default::default() },
            FlowStep {
                step: "Valid?".into(),
                kind: "decision".into(),
                branches: vec![Branch { when: "no".into(), goto: 0 }],
                ..Default::default()
            },
        ];
        let d = flow_svg(&steps, "small.rs");
        assert!(d.starts_with("<svg") && d.ends_with("</svg>"));
        assert!(d.contains(">Read input</text>"));
        assert!(d.contains(">exit</text>"));
        assert!(!d.contains("INPUT"));
        assert_eq!(source_link("src/a b.rs", 7), "../src/a%20b.rs#L7");
        let rels = vec![
            Relation { symbol: "function:card".into(), module: "src/main.rs".into(), relation: "caller".into() },
            Relation { symbol: "push".into(), module: "std".into(), relation: "callee".into() },
        ];
        let t = call_tree_svg("label", &rels);
        assert!(t.contains(">card</text>") && t.contains(">CALLERS</text>") && t.contains(">label</text>"));
        assert_eq!(split_kind("impl Counter/method:new"), ("method".into(), "Counter::new".into()));
        assert_eq!(split_kind("std::mem::take"), (String::new(), "std::mem::take".into()));
    }

    #[test]
    fn save_and_load_round_trip() {
        let dir = std::env::temp_dir().join(format!("umbra-report-test-{}", std::process::id()));
        let report = WorkflowReport {
            subject: "build".into(),
            summary: "Builds <things> & more".into(),
            flow: vec![FlowStep { step: "Go".into(), ..Default::default() }],
            risks: vec![Risk { severity: "high".into(), issue: "x".into(), line: Some(3), suggestion: String::new() }],
            ..Default::default()
        };
        let path = save(&dir, "a b", &report).unwrap();
        assert!(path.ends_with("a_b.json"));
        assert_eq!(load(&path).unwrap(), report);
        let html = fs::read_to_string(html_path_for(&path)).unwrap();
        assert!(html.contains("Builds &lt;things&gt; &amp; more"));
        let _ = fs::remove_dir_all(&dir);
    }
}
