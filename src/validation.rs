use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

pub const MAX_VALIDATION_SOURCE_CHARS: usize = 32_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValidationSeverity {
    #[default]
    Warning,
    Error,
}

impl ValidationSeverity {
    pub fn label(self) -> &'static str {
        match self {
            Self::Warning => "Warning",
            Self::Error => "Error",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ValidationCriterion {
    pub id: String,
    pub name: String,
    pub description: String,
    pub enabled: bool,
    pub severity: ValidationSeverity,
}

impl Default for ValidationCriterion {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            description: String::new(),
            enabled: true,
            severity: ValidationSeverity::Warning,
        }
    }
}

pub fn default_validation_criteria() -> Vec<ValidationCriterion> {
    vec![
        ValidationCriterion {
            id: "correctness".into(),
            name: "Correctness & logic bugs".into(),
            description: "Identify logic errors, off-by-one bugs, unhandled edge cases, and wrong assumptions.".into(),
            enabled: true,
            severity: ValidationSeverity::Error,
        },
        ValidationCriterion {
            id: "error_handling".into(),
            name: "Error handling & panics".into(),
            description: "Flag unsafe unwraps, swallowed errors, or missing failure recovery paths.".into(),
            enabled: true,
            severity: ValidationSeverity::Warning,
        },
        ValidationCriterion {
            id: "memory_resources".into(),
            name: "Resource & lifetime safety".into(),
            description: "Check for leaks, dangling handles, unbounded growth, or lock/deadlock risks.".into(),
            enabled: true,
            severity: ValidationSeverity::Error,
        },
        ValidationCriterion {
            id: "security".into(),
            name: "Security & untrusted input".into(),
            description: "Detect injection risks, path traversal, or unvalidated external input.".into(),
            enabled: true,
            severity: ValidationSeverity::Error,
        },
        ValidationCriterion {
            id: "clarity".into(),
            name: "Maintainability & clarity".into(),
            description: "Spot dead code, duplicated logic, or overly complex control flow.".into(),
            enabled: false,
            severity: ValidationSeverity::Warning,
        },
    ]
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationFinding {
    pub file: String,
    pub line: usize,
    pub severity: ValidationSeverity,
    pub criterion: String,
    pub message: String,
    #[serde(default)]
    pub suggestion: String,
    #[serde(default)]
    pub fingerprint: String,
    #[serde(default)]
    pub ignored: bool,
}

/// Computes a stable fingerprint for a finding against the exact reviewed source so
/// ignored findings stay suppressed only while that source remains unchanged.
pub fn finding_fingerprint(file: &str, source: &str, line: usize, criterion: &str, message: &str) -> String {
    let mut h = DefaultHasher::new();
    file.hash(&mut h);
    source.hash(&mut h);
    line.hash(&mut h);
    criterion.trim().to_ascii_lowercase().hash(&mut h);
    message.trim().to_ascii_lowercase().hash(&mut h);
    format!("{:016x}", h.finish())
}

pub fn build_validation_prompt(
    file_label: &str,
    language: &str,
    source: &str,
    start_line: usize,
    criteria: &[ValidationCriterion],
) -> Result<String, String> {
    if source.chars().count() > MAX_VALIDATION_SOURCE_CHARS {
        return Err(format!(
            "Selection/file exceeds the {MAX_VALIDATION_SOURCE_CHARS}-character validation limit. Select a smaller region."
        ));
    }
    let active: Vec<&ValidationCriterion> = criteria.iter().filter(|c| c.enabled).collect();
    if active.is_empty() {
        return Err("No validation criteria are enabled.".into());
    }

    let mut prompt = format!(
        "Review the following {language} code from `{file_label}` against the enabled criteria.\n\
         This is a static model review, not an executed compiler or test suite.\n\
         Return ONLY a JSON array of findings (or `[]` if none). Each element must be an object with keys:\n\
         - `line` (1-based integer line number in the file)\n\
         - `severity` (\"error\" or \"warning\")\n\
         - `criterion` (criterion name)\n\
         - `message` (concise description of the issue)\n\
         - `suggestion` (optional short fix hint)\n\n\
         Enabled criteria:\n"
    );
    for c in active {
        prompt.push_str(&format!(
            "- [{}] {}: {}\n",
            c.severity.label(),
            c.name,
            c.description
        ));
    }
    prompt.push_str("\nNumbered source:\n```\n");
    for (idx, line) in source.lines().enumerate() {
        prompt.push_str(&format!("{}: {}\n", start_line + idx, line));
    }
    prompt.push_str("```\n");
    Ok(prompt)
}

pub fn parse_validation_findings(raw: &str, default_file: &str, source: &str) -> Vec<ValidationFinding> {
    let json_slice = extract_json_array(raw).unwrap_or(raw.trim());
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(json_slice) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let Some(obj) = item.as_object() else { continue };
        let line = obj.get("line").and_then(Value::as_u64).unwrap_or(1).max(1) as usize;
        let sev = match obj.get("severity").and_then(Value::as_str).unwrap_or("warning").to_ascii_lowercase().as_str() {
            "error" | "high" | "critical" => ValidationSeverity::Error,
            _ => ValidationSeverity::Warning,
        };
        let criterion = obj
            .get("criterion")
            .and_then(Value::as_str)
            .unwrap_or("Validation")
            .trim()
            .to_owned();
        let message = obj
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if message.is_empty() {
            continue;
        }
        let suggestion = obj
            .get("suggestion")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let file = obj
            .get("file")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(default_file)
            .to_owned();
        let fingerprint = finding_fingerprint(&file, source, line, &criterion, &message);
        out.push(ValidationFinding {
            file,
            line,
            severity: sev,
            criterion,
            message,
            suggestion,
            fingerprint,
            ignored: false,
        });
    }
    out
}

fn extract_json_array(text: &str) -> Option<&str> {
    let start = text.find('[')?;
    let end = text.rfind(']')?;
    (end >= start).then_some(&text[start..=end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_fenced_validation_json_and_fingerprints_source() {
        let raw = "Here are the findings:\n```json\n[{\"line\": 4, \"severity\": \"error\", \"criterion\": \"Correctness\", \"message\": \"Possible divide by zero\", \"suggestion\": \"Guard divisor\"}]\n```";
        let src = "fn div(a: i32, b: i32) -> i32 {\n    a / b\n}";
        let findings = parse_validation_findings(raw, "src/math.rs", src);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].line, 4);
        assert_eq!(findings[0].severity, ValidationSeverity::Error);
        assert!(!findings[0].fingerprint.is_empty());

        let edited = parse_validation_findings(raw, "src/math.rs", "fn div(a: i32, b: i32) -> i32 { 0 }");
        assert_ne!(findings[0].fingerprint, edited[0].fingerprint);
    }

    #[test]
    fn validation_prompt_enforces_32k_limit() {
        let huge = "a".repeat(MAX_VALIDATION_SOURCE_CHARS + 1);
        let err = build_validation_prompt("big.rs", "Rust", &huge, 1, &default_validation_criteria()).unwrap_err();
        assert!(err.contains("32000"));
    }
}
