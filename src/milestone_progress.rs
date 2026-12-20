//! Structured milestone updates from the agent; percentages reflect completed milestones.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MilestoneStatus { Pending, InProgress, Completed, Blocked }

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Milestone {
    pub label: String,
    pub status: MilestoneStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProgressUpdate {
    pub title: String,
    pub milestones: Vec<Milestone>,
    #[serde(default)]
    pub message: String,
}

impl ProgressUpdate {
    pub fn normalize_args(args: &Value) -> Value {
        let mut args = args.clone();
        for milestone in args.get_mut("milestones").and_then(Value::as_array_mut).into_iter().flatten() {
            if let Some(status) = milestone["status"].as_str() {
                let status = match status.trim().to_ascii_lowercase().as_str() {
                    "done" | "finished" | "complete" | "completed" => "completed",
                    "running" | "active" | "in_progress" => "in_progress",
                    "pending" => "pending", "blocked" => "blocked", _ => continue,
                };
                milestone["status"] = json!(status);
            }
        }
        args
    }

    pub fn parse(args: &Value) -> Result<Self, String> {
        let mut update: Self = serde_json::from_value(Self::normalize_args(args)).map_err(|e| e.to_string())?;
        update.title = update.title.trim().to_owned();
        update.message = update.message.trim().to_owned();
        if update.title.is_empty() || update.title.chars().count() > 120 {
            return Err("Use a task title of 1–120 characters.".into());
        }
        if update.milestones.is_empty() || update.milestones.len() > 20 {
            return Err("Supply 1–20 milestones.".into());
        }
        if update.message.chars().count() > 500 {
            return Err("Keep the progress message within 500 characters.".into());
        }
        let mut labels = HashSet::new();
        for milestone in &mut update.milestones {
            milestone.label = milestone.label.trim().to_owned();
            if milestone.label.is_empty() || milestone.label.chars().count() > 180 {
                return Err("Milestone labels must contain 1–180 characters.".into());
            }
            if !labels.insert(milestone.label.clone()) {
                return Err("Milestone labels must be unique.".into());
            }
        }
        Ok(update)
    }

    pub fn checklist(&self) -> String {
        self.milestones.iter().map(|milestone| {
            let marker = match milestone.status {
                MilestoneStatus::Pending => "[ ]", MilestoneStatus::InProgress => "[>]",
                MilestoneStatus::Completed => "[✓]", MilestoneStatus::Blocked => "[!]",
            };
            format!("{marker} {}", milestone.label)
        }).collect::<Vec<_>>().join("\n")
    }

    pub fn completed(&self) -> usize {
        self.milestones.iter().filter(|m| m.status == MilestoneStatus::Completed).count()
    }

    pub fn percent(&self) -> i32 {
        (self.completed() * 100 / self.milestones.len().max(1)) as i32
    }
}

pub fn tool_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "update_progress",
            "description": "Open or update a small live milestone progress window for the current task. For multi-step work, send an initial plan and update it as each milestone starts, finishes or becomes blocked. Always send the full current list, retaining completed milestones. Mark a milestone completed only after its work is actually verified; do not claim tests completed if they did not run. This display tool works even when computer tools are disabled.",
            "parameters": {
                "type": "object",
                "properties": {
                    "title": {"type": "string", "maxLength": 120},
                    "message": {"type": "string", "maxLength": 500, "description": "Current activity or a short blocker."},
                    "milestones": {"type": "array", "minItems": 1, "maxItems": 20, "items": {
                        "type": "object", "properties": {
                            "label": {"type": "string", "maxLength": 180},
                            "status": {"type": "string", "enum": ["pending", "in_progress", "completed", "blocked"]}
                        }, "required": ["label", "status"], "additionalProperties": false
                    }}
                }, "required": ["title", "milestones"], "additionalProperties": false
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conventional_status_aliases_are_normalized_without_inventing_empty_statuses() {
        for (alias,canonical) in [("done","completed"),("finished","completed"),("running","in_progress")] {
            let args=json!({"title":"Task","milestones":[{"label":"Implement feature","status":alias}]});
            assert_eq!(ProgressUpdate::normalize_args(&args)["milestones"][0]["status"],canonical);
            assert!(ProgressUpdate::parse(&args).is_ok());
        }
        assert!(ProgressUpdate::parse(&json!({"title":"Task","milestones":[{"label":"Feature","status":""}]})).is_err());
        assert!(ProgressUpdate::parse(&json!([])).is_err());
    }

    #[test]
    fn progress_counts_only_completed_milestones() {
        let update = ProgressUpdate::parse(&json!({"title": "Check project", "milestones": [
            {"label": "Inspect", "status": "completed"},
            {"label": "Fix", "status": "in_progress"},
            {"label": "Test", "status": "blocked"}
        ]})).unwrap();
        assert_eq!(update.completed(), 1);
        assert_eq!(update.percent(), 33);
        assert_eq!(update.checklist(), "[✓] Inspect\n[>] Fix\n[!] Test");
    }

    #[test]
    fn empty_duplicate_and_unknown_status_updates_are_rejected() {
        assert!(ProgressUpdate::parse(&json!({"title": "Task", "milestones": []})).is_err());
        assert!(ProgressUpdate::parse(&json!({"title": "Task", "milestones": [
            {"label": "Test", "status": "pending"}, {"label": " Test ", "status": "completed"}
        ]})).is_err());
        assert!(ProgressUpdate::parse(&json!({"title": "Task", "milestones": [
            {"label": "Test", "status": "almost_done"}
        ]})).is_err());
    }
}
