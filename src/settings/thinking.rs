use super::Settings;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingEffort {
    Off,
    Low,
    Medium,
    #[default]
    High,
    XHigh,
    Max,
}

impl ThinkingEffort {
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Low => "Low",
            Self::Medium => "Medium",
            Self::High => "High",
            Self::XHigh => "X-High",
            Self::Max => "Max",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    Qwen4,
    Qwen38,
    NemoChonk,
    Other,
}

impl Family {
    pub fn detect(name: &str) -> Self {
        let lower = name.to_ascii_lowercase();
        if lower.contains("nemochonk") || lower.contains("nemo-chonk") {
            return Self::NemoChonk;
        }
        for (i, _) in lower.match_indices("qwen") {
            let suffix = lower[i + 4..].trim_start_matches(['-', '_', ' ']);
            for (prefix, family) in [
                ("4", Self::Qwen4),
                ("3.8", Self::Qwen38),
                ("3_8", Self::Qwen38),
                ("38", Self::Qwen38),
            ] {
                if suffix
                    .strip_prefix(prefix)
                    .is_some_and(|tail| !tail.starts_with(|c: char| c.is_ascii_digit()))
                {
                    return family;
                }
            }
        }
        Self::Other
    }

    pub fn levels(self) -> &'static [ThinkingEffort] {
        use ThinkingEffort::*;
        match self {
            Self::Qwen4 => &[Off, Low, High, XHigh],
            Self::Qwen38 => &[Off, Low, Medium, XHigh],
            Self::NemoChonk => &[Low, High, Max],
            Self::Other => &[],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThinkingOptions {
    pub family: Family,
    pub levels: Vec<ThinkingEffort>,
}

impl ThinkingOptions {
    pub fn detect<'a>(names: impl IntoIterator<Item = &'a str>) -> Self {
        let family = names
            .into_iter()
            .map(Family::detect)
            .find(|f| *f != Family::Other)
            .unwrap_or(Family::Other);
        Self {
            family,
            levels: family.levels().to_vec(),
        }
    }

    pub fn restrict(&mut self, metadata: &Value) {
        let caps = metadata.get("chat_template_caps").unwrap_or(metadata);
        if caps["supports_reasoning"] == false || caps["supports_reasoning_effort"] == false {
            self.levels.clear();
            return;
        }
        let levels = caps["reasoning_effort_levels"]
            .as_array()
            .filter(|v| !v.is_empty());
        let rejected = caps["reasoning_effort_rejected"].as_array();
        self.levels.retain(|level| {
            if *level == ThinkingEffort::Off {
                // Qwen can also switch off via enable_thinking, outside the list of levels.
                return caps["reasoning_always_on"] != true
                    && caps["supports_thinking_off"] != false;
            }
            let word = serde_json::to_value(level).unwrap();
            levels.is_none_or(|v| v.contains(&word)) && !rejected.is_some_and(|v| v.contains(&word))
        });
    }

    pub fn selected(&self, s: &Settings) -> Option<ThinkingEffort> {
        use ThinkingEffort::*;
        let wanted = match self.family {
            Family::Qwen4 if !s.ai_enable_thinking => Off,
            Family::Qwen4 => s.qwen4_effort,
            Family::Qwen38 => {
                s.qwen38_effort
                    .unwrap_or(if s.ai_enable_thinking { XHigh } else { Off })
            }
            Family::NemoChonk => s.nemochonk_effort,
            Family::Other => return None,
        };
        [wanted, High, Medium, Low, XHigh, Max, Off]
            .into_iter()
            .find(|level| self.levels.contains(level))
    }

    pub fn save(&self, s: &mut Settings, level: ThinkingEffort) {
        if !self.levels.contains(&level) {
            return;
        }
        match self.family {
            Family::Qwen4 => {
                // Keep the other family's legacy default when Qwen 4 switches off.
                s.qwen38_effort.get_or_insert(if s.ai_enable_thinking {
                    ThinkingEffort::XHigh
                } else {
                    ThinkingEffort::Off
                });
                s.ai_enable_thinking = level != ThinkingEffort::Off;
                if s.ai_enable_thinking {
                    s.qwen4_effort = level;
                }
            }
            Family::Qwen38 => s.qwen38_effort = Some(level),
            Family::NemoChonk => s.nemochonk_effort = level,
            Family::Other => {}
        }
    }
}
