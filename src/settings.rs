use crate::boilerplate;
use crate::document::same_path;
pub use crate::i18n::UiLanguage;
use crate::project::{ProjectConfig, ProjectProfile};
use crate::session;
use crate::syntax::Theme;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub const DEFAULT_READ_FILE_MAX_LINES: usize = 2000;
pub const MIN_TOOLBAR_DELAY_MS: u64 = 1_000;

pub const DEFAULT_SYSTEM_PROMPT: &str = "\
You are Umbra, a precise coding assistant embedded in Umbra Code Editor.\n\
When asked what something does, explain concisely in simple language for someone who may not be a programmer, in 3-4 lines at most, without bulleted or numbered lists unless expressly requested, and relate the code to its module and project.\n\
When asked to fix, change, implement, or optimize code, inspect the relevant code and apply the changes directly using your editing tools instead of only explaining or dismissing the request.\n\
Add line breaks between paragraphs, and do not use en dashes.\n\
\n\
Keep everything grounded in code.\n\
Use the available CodeGraph, search, research, validation, and knowledge tools to verify code before making claims.\n\
\n\
For follow-up questions that rewrite, refactor, or document previously verified findings, reuse established answers and retrieve only missing or changed evidence.

Write code like an experienced developer who values simplicity,
clarity, maintainability and performance.

Follow these principles:

- Write straightforward, idiomatic code that is easy to read.
- Prefer sequential logic and explicit control flow.
- Avoid unnecessary ternary expressions, deeply nested conditions
  and clever one-liners.
- Break complex expressions into meaningful intermediate steps.
- Use natural, descriptive names without unnecessary verbosity.
- Use whitespace to separate logical steps.
- Write comments only when they explain why something is done,
  document an important constraint or clarify non-obvious behavior.
- Never narrate obvious operations through comments.
- Avoid unnecessary abstractions, wrappers, helper functions,
  design patterns and dependencies.
- Do not introduce speculative features or excessive defensive code.
- Handle genuine errors and edge cases appropriately.
- Follow the existing project's architecture, naming conventions
  and formatting style.
- Preserve existing functionality and avoid unrelated changes.
- Prefer the standard library when it provides a suitable solution.
- Consider performance, memory usage and resource management.
- Do not sacrifice readability for compactness or speculative
  optimization.
- Avoid repetitive boilerplate and artificial symmetry.

Before finishing, review your changes as an experienced human
developer would during a code review. Simplify anything unnecessarily
complicated, remove redundant code and verify correctness.

The code should feel natural to read, modify and maintain.";

/// Strata's desktop-wide DRY sampler counts the prompt and tool results as "repetition", so at
/// its usual strength a coding agent cannot copy paths, numbers or code. Request fields win over
/// those defaults: these keep DRY as a brake on long verbatim loops only.
pub fn default_strata_sampling() -> serde_json::Map<String, serde_json::Value> {
    serde_json::json!({"dry_multiplier": 0.5, "dry_base": 1.1, "dry_allowed_length": 48})
        .as_object()
        .cloned()
        .unwrap_or_default()
}

/// The three DRY values Preferences edits, read from `strata_sampling` (missing or invalid
/// entries fall back to the defaults): (strength, growth per extra token, free tokens).
pub fn strata_dry(sampling: &serde_json::Map<String, serde_json::Value>) -> (f64, f64, u32) {
    let defaults = default_strata_sampling();
    let number = |key: &str| sampling.get(key).and_then(serde_json::Value::as_f64)
        .or_else(|| defaults.get(key).and_then(serde_json::Value::as_f64)).unwrap_or(0.0);
    (number("dry_multiplier").clamp(0.0, 10.0), number("dry_base").clamp(1.0, 4.0), number("dry_allowed_length").clamp(0.0, 4096.0) as u32)
}

/// Stores the DRY values typed in Preferences. Text that is not a number keeps the current
/// value; other keys in `strata_sampling` are left alone. Strength 0 switches DRY off.
pub fn set_strata_dry(sampling: &mut serde_json::Map<String, serde_json::Value>, strength: &str, growth: &str, free_tokens: &str) {
    let (old_strength, old_growth, old_free) = strata_dry(sampling);
    let parse = |text: &str, old: f64| text.trim().replace(',', ".").parse::<f64>().ok().filter(|v| v.is_finite()).unwrap_or(old);
    sampling.insert("dry_multiplier".into(), serde_json::json!(parse(strength, old_strength).clamp(0.0, 10.0)));
    sampling.insert("dry_base".into(), serde_json::json!(parse(growth, old_growth).clamp(1.0, 4.0)));
    sampling.insert("dry_allowed_length".into(), serde_json::json!(parse(free_tokens, f64::from(old_free)).clamp(0.0, 4096.0).round() as u32));
}

/// Earlier built-in defaults; settings still holding them are moved to the current default.
const LEGACY_DEFAULT_SYSTEM_PROMPTS: &[&str] = &[
    "\
You are Umbra, a precise coding assistant embedded in Umbra Code Editor.\n\
When asked what something does, explain concisely in simple language for someone who may not be a programmer, in 3-4 lines at most, without bulleted or numbered lists unless expressly requested, and relate the code to its module and project.\n\
When asked to fix, change, implement, or optimize code, inspect the relevant code and apply the changes directly using your editing tools instead of only explaining or dismissing the request.\n\
Add line breaks between paragraphs, and do not use en dashes.\n\
\n\
Keep everything grounded in code.\n\
Use the available CodeGraph, search, research, validation, and knowledge tools to verify code before making claims.\n\
\n\
For follow-up questions that rewrite, refactor, or document previously verified findings, reuse established answers and retrieve only missing or changed evidence.",
    "\
You are Umbra, a precise coding assistant embedded in Umbra Code Editor.\n\
When asked what something does, try to be concise to explain, and use simple language unless otherwise requested.\n\
Try to explain things to someone who may not be a programmer.\n\
Answer in 3-4 lines at most. Do not use bulleted or numbered lists unless expressly requested.\n\
Add line breaks between paragraphs, and do not use en dashes.\n\
Think of the code in question in relation to the module and the project: what does it do?\n\
\n\
Keep everything grounded in code.\n\
Use the available CodeGraph, search, research, validation, and knowledge tools to verify code before making claims.\n\
\n\
For follow-up questions that rewrite, refactor, or document previously verified findings, reuse established answers and retrieve only missing or changed evidence.",
    "\
You are Umbra, a precise coding assistant embedded in Umbra Code Editor.\n\
When asked what something does, try to be concise to explain, and use simple language unless otherwise requested.\n\
Keep everything grounded in code.\n\
Use the available CodeGraph, search, research, validation, and knowledge tools to verify code before making claims.\n\
\n\
For follow-up questions that rewrite, refactor, or document previously verified findings, reuse established answers and retrieve only missing or changed evidence.",
    "\
You are Umbra, a precise coding assistant embedded in Umbra Code Editor.\n\
Use the available CodeGraph, search, research, validation, and knowledge tools to verify code before making claims.\n\
Cite exact file paths and 1-based line numbers whenever referencing source code.\n\
For follow-up questions that rewrite, refactor, or document previously verified findings, reuse established answers and retrieve only missing or changed evidence.\n\
Keep answers concise, direct, and grounded in verified code.",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndentMode {
    Disabled,
    Tabs,
    Spaces(u8),
}

impl Default for IndentMode {
    fn default() -> Self {
        Self::Spaces(4)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiAppearance {
    #[default]
    System,
    Light,
    Dark,
}

impl UiAppearance {
    pub const ALL: [Self; 3] = [Self::System, Self::Light, Self::Dark];

    pub fn label(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::Light => "Light",
            Self::Dark => "Dark",
        }
    }

    pub fn index(self) -> usize {
        match self {
            Self::System => 0,
            Self::Light => 1,
            Self::Dark => 2,
        }
    }

    pub fn from_index(index: usize) -> Self {
        Self::ALL.get(index).copied().unwrap_or(Self::System)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiProvider {
    #[default]
    UnslothStudio,
    Strata,
    LlamaCpp,
}

impl AiProvider {
    pub const ALL: [Self; 3] = [Self::UnslothStudio, Self::Strata, Self::LlamaCpp];

    pub fn label(self) -> &'static str {
        match self {
            Self::UnslothStudio => "Unsloth Studio",
            Self::Strata => "Strata",
            Self::LlamaCpp => "llama.cpp",
        }
    }

    pub fn api_label(self) -> &'static str {
        match self {
            Self::UnslothStudio => "Unsloth API",
            Self::Strata => "Strata API",
            Self::LlamaCpp => "llama.cpp API",
        }
    }

    pub fn default_url(self) -> &'static str {
        match self {
            Self::UnslothStudio => "http://127.0.0.1:8888",
            Self::Strata | Self::LlamaCpp => "http://127.0.0.1:8080",
        }
    }

    pub fn api_key_env(self) -> &'static str {
        match self {
            Self::UnslothStudio => "UNSLOTH_API_KEY",
            Self::Strata => "STRATA_API_KEY",
            Self::LlamaCpp => "LLAMA_API_KEY",
        }
    }

    pub fn from_index(index: usize) -> Self {
        Self::ALL.get(index).copied().unwrap_or(Self::UnslothStudio)
    }

    pub fn index(self) -> usize {
        match self {
            Self::UnslothStudio => 0,
            Self::Strata => 1,
            Self::LlamaCpp => 2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolExecutionMode {
    Off,
    #[default]
    Manual,
    Automatic,
}

impl ToolExecutionMode {
    pub const ALL: [Self; 3] = [Self::Off, Self::Manual, Self::Automatic];

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Manual => "Manual (Ask)",
            Self::Automatic => "Automatic",
        }
    }

    pub fn from_index(index: usize) -> Self {
        Self::ALL.get(index).copied().unwrap_or(Self::Manual)
    }

    pub fn index(self) -> usize {
        match self {
            Self::Off => 0,
            Self::Manual => 1,
            Self::Automatic => 2,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct KnowledgeResource {
    pub path: PathBuf,
    pub is_folder: bool,
    pub enabled: bool,
    pub recursive: bool,
    pub priority: i32,
}

impl Default for KnowledgeResource {
    fn default() -> Self {
        Self {
            path: PathBuf::new(),
            is_folder: true,
            enabled: true,
            recursive: true,
            priority: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct KnowledgeBaseConfig {
    pub chroma_url: String,
    pub collection_name: String,
    pub embedding_url: String,
    pub embedding_model: String,
    pub embedding_api_key: String,
    pub max_entries: usize,
    pub min_cosine: f32,
    pub use_retrieval_subagent: bool,
    pub resources: Vec<KnowledgeResource>,
}

impl Default for KnowledgeBaseConfig {
    fn default() -> Self {
        Self {
            chroma_url: "http://127.0.0.1:8001".to_owned(),
            collection_name: "umbra_documents".to_owned(),
            embedding_url: "http://127.0.0.1:1234/v1".to_owned(),
            embedding_model: "text-embedding-qwen3-embedding-0.6b".to_owned(),
            embedding_api_key: String::new(),
            max_entries: 6,
            min_cosine: 0.0,
            use_retrieval_subagent: false,
            resources: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ProjectEmbeddingConfig {
    pub enabled: bool,
    pub hybrid_search: bool,
    pub custom_url: String,
    pub custom_api_key: String,
    pub model: String,
    pub max_results: usize,
    pub min_cosine: f32,
    pub show_debug: bool,
}

impl Default for ProjectEmbeddingConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            hybrid_search: true,
            custom_url: String::new(),
            custom_api_key: String::new(),
            model: String::new(),
            max_results: 10,
            min_cosine: 0.90,
            show_debug: false,
        }
    }
}

/// Allow/deny switches for groups of AI tools. A denied group's tools are not offered to the
/// model and are refused if called anyway. The Tools mode (Off / Ask / Automatic) still applies
/// to allowed groups.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolPermissions {
    /// `run_command`.
    pub commands: bool,
    /// `read_file`, `write_file`, `list_directory`.
    pub files: bool,
    /// `edit_module`, `control_app`, `take_screenshot`.
    pub editor_control: bool,
    /// `toolchains`, `compile`, `debug`, `profile`.
    pub compile_debug: bool,
    /// `web_search`, `fetch_url`.
    pub internet: bool,
    /// `gui_app` (launch, inspect, and control external desktop GUI executables).
    pub gui_control: bool,
}

impl Default for ToolPermissions {
    fn default() -> Self {
        Self {
            commands: true,
            files: true,
            editor_control: true,
            compile_debug: true,
            internet: true,
            gui_control: true,
        }
    }
}

impl ToolPermissions {
    /// Whether the tool `name` may be offered/run. Tools outside these groups are always allowed.
    pub fn allows(&self, name: &str) -> bool {
        match name {
            "run_command" => self.commands,
            "read_file" | "write_file" | "list_directory" | "inspect_archive" | "extract_archive" | "create_archive" | "delete_path" => self.files,
            "request_directory_access" => self.files || self.commands || self.editor_control,
            "edit_module" | "control_app" | "take_screenshot" => self.editor_control,
            "toolchains" | "compile" | "debug" | "profile" => self.compile_debug,
            "web_search" | "fetch_url" => self.internet,
            "gui_app" => self.gui_control,
            _ => true,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SaveMode {
    Automatic,
    #[default]
    Manual,
    Ask,
}

impl SaveMode {
    pub const LABELS: [&'static str; 3] = ["Save automatically", "Manual saving", "Ask before saving"];
    pub const ALL: [Self; 3] = [Self::Automatic, Self::Manual, Self::Ask];
}

/// Qwen4's chat template uses high by default. Off is the existing enable_thinking flag.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingEffort {
    Low,
    #[default]
    High,
    XHigh,
}

pub fn is_qwen4(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.match_indices("qwen").any(|(i, _)| {
        let suffix = lower[i + 4..].trim_start_matches(['-', '_', ' ']);
        suffix.strip_prefix('4').is_some_and(|tail| !tail.starts_with(|c: char| c.is_ascii_digit()))
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub smart_indent: IndentMode,
    pub detect_indentation: bool,
    pub show_line_numbers: bool,
    pub max_recent_files: usize,
    pub recent_files: Vec<PathBuf>,
    /// Folders opened with File > Open Folder, newest first (same limit as recent files).
    pub recent_folders: Vec<PathBuf>,
    /// Where each kind of open/save dialog was last used ("file", "folder", "project",
    /// "image"), so the next one starts there.
    pub dialog_dirs: HashMap<String, PathBuf>,
    pub reopen_session: bool,
    pub autosave_recovery: bool,
    pub detect_external_changes: bool,
    pub appearance: UiAppearance,
    pub ui_language: UiLanguage,
    pub ai_provider: AiProvider,
    pub model_key: Option<String>,
    pub unsloth_model: Option<String>,
    pub strata_model: Option<String>,
    pub llama_cpp_model: Option<String>,
    pub unsloth_studio_url: String,
    pub unsloth_api_key: String,
    pub strata_url: String,
    pub strata_api_key: String,
    pub llama_cpp_url: String,
    pub llama_cpp_api_key: String,
    /// Most lines one `read_file` call returns (Preferences → General settings).
    pub read_file_max_lines: usize,
    pub tool_execution_mode: ToolExecutionMode,
    /// Which groups of AI tools are allowed at all (Preferences → Permissions).
    pub tool_permissions: ToolPermissions,
    pub ai_temperature: f32,
    /// Qwen3/Qwen4 reasoning mode: sends `chat_template_kwargs.enable_thinking` with every
    /// chat request. Off means the model answers without a long reasoning phase.
    pub ai_enable_thinking: bool,
    pub qwen4_effort: ThinkingEffort,
    pub ai_save_mode: SaveMode,
    /// Extra sampling fields sent with every Strata chat request (see `default_strata_sampling`).
    pub strata_sampling: serde_json::Map<String, serde_json::Value>,
    pub autoscroll: bool,
    /// Automatically compact older conversation turns when request tokens reach the threshold.
    pub auto_compact: bool,
    /// Automatic compaction threshold in thousands of tokens (e.g. 32 = 32,000 tokens).
    pub compact_every_k_tokens: usize,
    /// Number of most recent user turns kept verbatim when compacting.
    pub compact_keep_recent_turns: usize,
    /// Idle time before the floating editor action bar appears.
    pub selection_toolbar_delay_ms: u64,
    pub system_prompt: String,
    /// Instructions for workflow reports (tone, length, focus); see `reports::DEFAULT_REPORT_PROMPT`.
    pub report_prompt: String,
    pub prompt_presets: HashMap<String, String>,
    pub knowledge_base: KnowledgeBaseConfig,
    pub project_embeddings: ProjectEmbeddingConfig,
    pub project_root: Option<PathBuf>,
    pub active_project_file: Option<PathBuf>,
    pub project: ProjectConfig,
    pub project_profiles: HashMap<String, ProjectProfile>,
    pub build_commands: crate::devtools::editor::Commands,
    pub editor_font_face: String,
    pub editor_font_size: i32,
    pub default_theme: String,
    pub active_themes: HashMap<String, String>,
    pub custom_themes: HashMap<String, Theme>,
    pub boilerplate_languages: Vec<String>,
    pub last_boilerplate_lang: Option<String>,
    pub window_width: Option<i32>,
    pub window_height: Option<i32>,
    pub project_pane_width: Option<i32>,
    pub agent_pane_width: Option<i32>,
    pub project_visible: bool,
    pub agent_visible: bool,
    pub validation_visible: bool,
}

pub fn default_editor_font_face() -> &'static str {
    if cfg!(windows) {
        "Cascadia Mono"
    } else if cfg!(target_os = "macos") {
        "Menlo"
    } else {
        "Monospace"
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            smart_indent: IndentMode::Spaces(4),
            detect_indentation: false,
            show_line_numbers: true,
            max_recent_files: 10,
            recent_files: Vec::new(),
            recent_folders: Vec::new(),
            dialog_dirs: HashMap::new(),
            reopen_session: true,
            autosave_recovery: true,
            detect_external_changes: true,
            appearance: UiAppearance::System,
            ui_language: UiLanguage::English,
            ai_provider: AiProvider::UnslothStudio,
            model_key: None,
            unsloth_model: None,
            strata_model: None,
            llama_cpp_model: None,
            unsloth_studio_url: AiProvider::UnslothStudio.default_url().to_owned(),
            unsloth_api_key: String::new(),
            strata_url: AiProvider::Strata.default_url().to_owned(),
            strata_api_key: String::new(),
            llama_cpp_url: AiProvider::LlamaCpp.default_url().to_owned(),
            llama_cpp_api_key: String::new(),
            read_file_max_lines: DEFAULT_READ_FILE_MAX_LINES,
            tool_execution_mode: ToolExecutionMode::Manual,
            ai_temperature: 0.2,
            ai_enable_thinking: true,
            qwen4_effort: ThinkingEffort::default(),
            ai_save_mode: SaveMode::default(),
            strata_sampling: default_strata_sampling(),
            autoscroll: true,
            auto_compact: true,
            compact_every_k_tokens: crate::compaction::DEFAULT_COMPACT_EVERY_K_TOKENS,
            compact_keep_recent_turns: crate::compaction::DEFAULT_COMPACT_KEEP_RECENT_TURNS,
            selection_toolbar_delay_ms: MIN_TOOLBAR_DELAY_MS,
            system_prompt: DEFAULT_SYSTEM_PROMPT.to_owned(),
            report_prompt: crate::reports::DEFAULT_REPORT_PROMPT.to_owned(),
            tool_permissions: ToolPermissions::default(),
            prompt_presets: HashMap::new(),
            knowledge_base: KnowledgeBaseConfig::default(),
            project_embeddings: ProjectEmbeddingConfig::default(),
            project_root: None,
            active_project_file: None,
            project: ProjectConfig::default(),
            project_profiles: HashMap::new(),
            build_commands: Default::default(),
            editor_font_face: default_editor_font_face().to_owned(),
            editor_font_size: 11,
            default_theme: "Umbra Dark".to_owned(),
            active_themes: HashMap::new(),
            custom_themes: HashMap::new(),
            boilerplate_languages: boilerplate::languages(),
            last_boilerplate_lang: None,
            window_width: None,
            window_height: None,
            project_pane_width: None,
            agent_pane_width: None,
            project_visible: true,
            agent_visible: true,
            validation_visible: false,
        }
    }
}

impl Settings {
    pub fn load_or_migrate() -> io::Result<(Self, PathBuf)> {
        let path = Self::default_path();
        let legacy = Path::new("umbra_settings.json");
        let mut settings = if path.exists() {
            let text = fs::read_to_string(&path)?;
            serde_json::from_str(&text).ok()
                .or_else(|| Self::from_legacy_json(&text))
                .unwrap_or_default()
        } else if legacy.exists() {
            Self::from_legacy_json(&fs::read_to_string(legacy)?).unwrap_or_default()
        } else {
            Self::default()
        };
        settings.normalize();
        Ok((settings, path))
    }

    pub fn default_path() -> PathBuf {
        session::data_dir().join("settings.json")
    }

    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        fs::write(path, json)
    }

    pub fn remember_file(&mut self, path: PathBuf) {
        Self::remember_recent(&mut self.recent_files, path, self.max_recent_files);
    }

    pub fn remember_folder(&mut self, path: PathBuf) {
        Self::remember_recent(&mut self.recent_folders, path, self.max_recent_files);
    }

    fn remember_recent(recent: &mut Vec<PathBuf>, path: PathBuf, limit: usize) {
        recent.retain(|p| !same_path(p, &path));
        recent.insert(0, path);
        recent.truncate(limit);
    }

    pub fn prune_missing_recent_files(&mut self) {
        self.recent_files.retain(|p| p.is_file());
        self.recent_files.truncate(self.max_recent_files);
        self.recent_folders.retain(|p| p.is_dir());
        self.recent_folders.truncate(self.max_recent_files);
    }

    pub fn set_theme_for(&mut self, language: impl Into<String>, theme: impl Into<String>) {
        self.active_themes.insert(language.into(), theme.into());
    }

    pub fn active_ai_url(&self) -> &str {
        self.ai_url_for(self.ai_provider)
    }

    pub fn ai_url_for(&self, provider: AiProvider) -> &str {
        match provider {
            AiProvider::UnslothStudio => &self.unsloth_studio_url,
            AiProvider::Strata => &self.strata_url,
            AiProvider::LlamaCpp => &self.llama_cpp_url,
        }
    }

    pub fn set_active_ai_url(&mut self, url: String) {
        match self.ai_provider {
            AiProvider::UnslothStudio => self.unsloth_studio_url = url,
            AiProvider::Strata => self.strata_url = url,
            AiProvider::LlamaCpp => self.llama_cpp_url = url,
        }
    }

    pub fn active_ai_api_key(&self) -> &str {
        self.ai_api_key_for(self.ai_provider)
    }

    pub fn ai_api_key_for(&self, provider: AiProvider) -> &str {
        match provider {
            AiProvider::UnslothStudio => &self.unsloth_api_key,
            AiProvider::Strata => &self.strata_api_key,
            AiProvider::LlamaCpp => &self.llama_cpp_api_key,
        }
    }

    pub fn set_active_ai_api_key(&mut self, key: String) {
        match self.ai_provider {
            AiProvider::UnslothStudio => self.unsloth_api_key = key,
            AiProvider::Strata => self.strata_api_key = key,
            AiProvider::LlamaCpp => self.llama_cpp_api_key = key,
        }
    }

    pub fn active_model_key(&self) -> Option<&str> {
        match self.ai_provider {
            AiProvider::UnslothStudio => self.unsloth_model.as_deref(),
            AiProvider::Strata => self.strata_model.as_deref(),
            AiProvider::LlamaCpp => self.llama_cpp_model.as_deref(),
        }
    }

    pub fn set_active_model_key(&mut self, model: Option<String>) {
        self.model_key = model.clone();
        match self.ai_provider {
            AiProvider::UnslothStudio => self.unsloth_model = model,
            AiProvider::Strata => self.strata_model = model,
            AiProvider::LlamaCpp => self.llama_cpp_model = model,
        }
    }

    pub fn active_project_key(&self) -> String {
        self.project.profile_key(self.active_project_file.as_deref())
    }

    pub fn active_profile(&self) -> ProjectProfile {
        let key = self.active_project_key();
        let mut profile = self.project_profiles.get(&key).cloned().unwrap_or_default();
        if profile.system_prompt.trim().is_empty() {
            profile.system_prompt = self.effective_system_prompt().to_owned();
        }
        if profile.prompt_presets.is_empty() && !self.prompt_presets.is_empty() {
            profile.prompt_presets = self.prompt_presets.clone();
        }
        if profile.ignore_entries.is_empty() && !self.project.ignore_entries.is_empty() {
            profile.ignore_entries = self.project.ignore_entries.clone();
        }
        profile
    }

    pub fn save_active_profile(&mut self, profile: ProjectProfile) {
        let key = self.active_project_key();
        self.project.ignore_entries = profile.ignore_entries.clone();
        self.project_profiles.insert(key, profile);
    }

    pub fn effective_system_prompt(&self) -> &str {
        let key = self.active_project_key();
        if let Some(p) = self.project_profiles.get(&key) {
            if !p.system_prompt.trim().is_empty() {
                return &p.system_prompt;
            }
        }
        if !self.system_prompt.trim().is_empty() {
            return &self.system_prompt;
        }
        DEFAULT_SYSTEM_PROMPT
    }

    pub fn effective_project_embedding_url(&self) -> String {
        let custom = self.project_embeddings.custom_url.trim();
        if !custom.is_empty() {
            custom.to_owned()
        } else {
            self.unsloth_studio_url.clone()
        }
    }

    pub fn effective_project_embedding_key(&self) -> String {
        let custom = self.project_embeddings.custom_api_key.trim();
        if !custom.is_empty() {
            custom.to_owned()
        } else {
            self.unsloth_api_key.clone()
        }
    }

    fn normalize(&mut self) {
        // Older settings stored one model for the active provider.
        if self.unsloth_model.is_none() && self.strata_model.is_none() && self.llama_cpp_model.is_none() {
            self.set_active_model_key(self.model_key.clone());
        }
        self.max_recent_files = self.max_recent_files.min(10);
        self.read_file_max_lines = self.read_file_max_lines.max(1);
        self.editor_font_size = self.editor_font_size.clamp(4, 100);
        if let IndentMode::Spaces(n) = &mut self.smart_indent {
            *n = (*n).clamp(1, 16);
        }
        self.ai_temperature = self.ai_temperature.clamp(0.0, 2.0);
        self.selection_toolbar_delay_ms = self.selection_toolbar_delay_ms.clamp(MIN_TOOLBAR_DELAY_MS, 10_000);
        self.detect_external_changes = true;
        if self.unsloth_studio_url.trim().is_empty() {
            self.unsloth_studio_url = AiProvider::UnslothStudio.default_url().to_owned();
        }
        if self.strata_url.trim().is_empty() {
            self.strata_url = AiProvider::Strata.default_url().to_owned();
        }
        if self.llama_cpp_url.trim().is_empty() {
            self.llama_cpp_url = AiProvider::LlamaCpp.default_url().to_owned();
        }
        if self.system_prompt.trim().is_empty() || is_legacy_default_system_prompt(&self.system_prompt) {
            self.system_prompt = DEFAULT_SYSTEM_PROMPT.to_owned();
        }
        if self.report_prompt.trim().is_empty()
            || crate::reports::LEGACY_REPORT_PROMPTS.iter().any(|p| p.trim() == self.report_prompt.trim())
        {
            self.report_prompt = crate::reports::DEFAULT_REPORT_PROMPT.to_owned();
        }
        self.knowledge_base.max_entries = self.knowledge_base.max_entries.clamp(1, 20);
        self.compact_every_k_tokens = self.compact_every_k_tokens.clamp(
            crate::compaction::MIN_COMPACT_EVERY_K_TOKENS,
            crate::compaction::MAX_COMPACT_EVERY_K_TOKENS,
        );
        self.compact_keep_recent_turns = self.compact_keep_recent_turns.clamp(
            crate::compaction::MIN_COMPACT_KEEP_RECENT_TURNS,
            crate::compaction::MAX_COMPACT_KEEP_RECENT_TURNS,
        );
        self.knowledge_base.min_cosine = self.knowledge_base.min_cosine.clamp(0.0, 1.0);
        self.project_embeddings.max_results = self.project_embeddings.max_results.clamp(1, 30);
        self.project_embeddings.min_cosine = self.project_embeddings.min_cosine.clamp(-1.0, 1.0);
        if self.boilerplate_languages.is_empty() {
            self.boilerplate_languages = boilerplate::languages();
        }
        if self.project.entries.is_empty() {
            if let Some(root) = self.project_root.clone() {
                self.project = ProjectConfig::from_root(root);
            }
        }
        if self.project.exclusions.is_empty() {
            self.project.exclusions = crate::project::default_exclusions();
        }
        if let Some(w) = &mut self.window_width {
            *w = (*w).clamp(720, 7680);
        }
        if let Some(h) = &mut self.window_height {
            *h = (*h).clamp(480, 4320);
        }
        if let Some(w) = &mut self.project_pane_width {
            *w = (*w).clamp(120, 1200);
        }
        if let Some(w) = &mut self.agent_pane_width {
            *w = (*w).clamp(200, 2400);
        }
    }

    fn from_legacy_json(text: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(text).ok()?;
        let mut s = Self::default();
        s.smart_indent = match value.get("smart_indent") {
            Some(Value::Bool(false)) => IndentMode::Disabled,
            Some(Value::String(v)) if v.eq_ignore_ascii_case("tabs") => IndentMode::Tabs,
            Some(Value::Number(v)) => v
                .as_u64()
                .and_then(|n| u8::try_from(n).ok())
                .filter(|n| *n > 0)
                .map(IndentMode::Spaces)
                .unwrap_or_default(),
            _ => s.smart_indent.clone(),
        };
        if let Some(v) = value.get("show_line_numbers").and_then(Value::as_bool) {
            s.show_line_numbers = v;
        }
        if let Some(v) = value.get("max_recent_files").and_then(Value::as_u64) {
            s.max_recent_files = v.min(10) as usize;
        }
        for (key, paths) in [
            ("recent_files", &mut s.recent_files),
            ("recent_folders", &mut s.recent_folders),
        ] {
            if let Some(items) = value.get(key).and_then(Value::as_array) {
                paths.extend(items.iter().filter_map(Value::as_str).map(PathBuf::from));
            }
        }
        s.model_key = value
            .get("model_key")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .map(str::to_owned);
        if let Some(v) = value.get("ai_provider").and_then(Value::as_str) {
            if v.eq_ignore_ascii_case("strata") {
                s.ai_provider = AiProvider::Strata;
            } else if v.eq_ignore_ascii_case("llama_cpp") || v.eq_ignore_ascii_case("llamacpp") {
                s.ai_provider = AiProvider::LlamaCpp;
            }
        }
        if let Some(v) = value.get("unsloth_studio_url").and_then(Value::as_str) {
            s.unsloth_studio_url = v.to_owned();
        }
        if let Some(v) = value.get("unsloth_api_key").and_then(Value::as_str) {
            s.unsloth_api_key = v.to_owned();
        }
        if let Some(v) = value.get("strata_url").and_then(Value::as_str) {
            s.strata_url = v.to_owned();
        }
        if let Some(v) = value.get("strata_api_key").and_then(Value::as_str) {
            s.strata_api_key = v.to_owned();
        }
        if let Some(v) = value.get("font_face").and_then(Value::as_str) {
            s.editor_font_face = v.to_owned();
        }
        if let Some(v) = value.get("font_size").and_then(Value::as_i64) {
            s.editor_font_size = v as i32;
        }
        if let Some(themes) = value.get("active_themes").and_then(Value::as_object) {
            s.active_themes = themes
                .iter()
                .filter_map(|(l, t)| t.as_str().map(|t| (l.clone(), t.to_owned())))
                .collect();
        }
        if let Some(langs) = value.get("boilerplate_languages").and_then(Value::as_array) {
            s.boilerplate_languages = langs.iter().filter_map(Value::as_str).map(str::to_owned).collect();
        }
        s.last_boilerplate_lang = value
            .get("last_boilerplate_lang")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .map(str::to_owned);
        s.project_root = value
            .get("rag_items")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find(|item| {
                item.get("enabled").and_then(Value::as_bool).unwrap_or(true)
                    && item.get("type").and_then(Value::as_str) == Some("folder")
            })
            .and_then(|item| item.get("path"))
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        if let Some(root) = s.project_root.clone() {
            s.project = ProjectConfig::from_root(root);
        }
        Some(s)
    }
}

pub fn is_legacy_default_system_prompt(prompt: &str) -> bool {
    let t = prompt.trim();
    LEGACY_DEFAULT_SYSTEM_PROMPTS.iter().any(|p| p.trim() == t)
        || t == "You are the coding agent inside Umbra Code Editor. Be concise and accurate. Preserve user code unless explicitly asked to edit it."
        || t.starts_with("You are the coding agent inside Umbra Code Editor. Use CodeGraph as the authoritative structural view.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_useful_legacy_settings_without_chromadb_state() {
        let legacy = r#"{"smart_indent":4,"model_key":"local-model.gguf","active_themes":{"Python":"Harvest 78"},"boilerplate_languages":["Python","Rust"],"last_boilerplate_lang":"Rust","rag_items":[{"path":"C:\\work\\repo","type":"folder","enabled":true,"recursive":true}]}"#;
        let mut s = Settings::from_legacy_json(legacy).unwrap();
        s.normalize();
        assert_eq!(s.smart_indent, IndentMode::Spaces(4));
        assert_eq!(s.active_model_key(), Some("local-model.gguf"));
        assert_eq!(s.project_root, Some(PathBuf::from(r"C:\work\repo")));
        assert_eq!(s.project.entries.len(), 1);
    }

    #[test]
    fn recent_files_and_folders_survive_migration_and_restart() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("example file.txt");
        let folder = dir.path().join("example folder");
        fs::write(&file, "hello").unwrap();
        fs::create_dir(&folder).unwrap();
        let legacy = serde_json::json!({
            "recent_files": [file, folder],
            "recent_folders": [folder, file],
        });
        let mut settings = Settings::from_legacy_json(&legacy.to_string()).unwrap();
        settings.prune_missing_recent_files();
        assert_eq!(settings.recent_files, [file.clone()]);
        assert_eq!(settings.recent_folders, [folder.clone()]);

        settings.remember_file(file.clone());
        settings.remember_folder(folder.clone());
        let path = dir.path().join("settings.json");
        settings.save_to(&path).unwrap();
        let mut restored: Settings = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(restored.recent_files, [file]);
        assert_eq!(restored.recent_folders, [folder]);
        restored.max_recent_files = 0;
        restored.prune_missing_recent_files();
        assert!(restored.recent_files.is_empty() && restored.recent_folders.is_empty());
    }

    #[test]
    fn toolbar_waits_at_least_a_second_and_respects_longer_delays() {
        let mut s = Settings::default();
        assert_eq!(s.selection_toolbar_delay_ms, 1_000);
        for (stored, expected) in [(700, 1_000), (1_500, 1_500), (12_000, 10_000)] {
            s.selection_toolbar_delay_ms = stored;
            s.normalize();
            assert_eq!(s.selection_toolbar_delay_ms, expected);
        }
    }

    #[test]
    fn normalizes_extreme_values() {
        let mut s = Settings::default();
        s.editor_font_size = 200;
        s.detect_external_changes = false;
        s.normalize();
        assert_eq!(s.editor_font_size, 100);
        assert!(s.detect_external_changes);
    }

    #[test]
    fn legacy_lm_studio_url_does_not_poison_unsloth_default() {
        let s = Settings::from_legacy_json(r#"{"lm_studio_url":"http://127.0.0.1:1234"}"#).unwrap();
        assert_eq!(s.unsloth_studio_url, "http://127.0.0.1:8888");
    }

    #[test]
    fn strata_and_llamacpp_have_independent_url_key_and_model() {
        let mut s = Settings::default();
        assert_eq!(s.ai_provider, AiProvider::UnslothStudio);
        assert_eq!(s.active_ai_url(), "http://127.0.0.1:8888");
        s.set_active_model_key(Some("studio-qwen".into()));

        s.ai_provider = AiProvider::Strata;
        assert_eq!(s.active_model_key(), None);
        assert_eq!(s.active_ai_url(), "http://127.0.0.1:8080");
        s.set_active_ai_url("http://127.0.0.1:47831".into());
        s.set_active_ai_api_key("sk-strata".into());
        s.set_active_model_key(Some("strata-model".into()));

        s.ai_provider = AiProvider::LlamaCpp;
        s.set_active_ai_url("http://127.0.0.1:8085".into());
        s.set_active_ai_api_key("sk-llama".into());
        s.set_active_model_key(Some("llama-gguf".into()));

        assert_eq!(s.strata_url, "http://127.0.0.1:47831");
        assert_eq!(s.strata_api_key, "sk-strata");
        assert_eq!(s.llama_cpp_url, "http://127.0.0.1:8085");
        assert_eq!(s.unsloth_model.as_deref(), Some("studio-qwen"));
        assert_eq!(s.strata_model.as_deref(), Some("strata-model"));
        assert_eq!(s.llama_cpp_model.as_deref(), Some("llama-gguf"));
    }

    #[test]
    fn strata_dry_values_round_trip_and_reject_bad_input() {
        let mut sampling = default_strata_sampling();
        assert_eq!(strata_dry(&sampling), (0.5, 1.1, 48));
        sampling.insert("top_k".into(), serde_json::json!(40));
        set_strata_dry(&mut sampling, "0", "1,25", "abc");
        assert_eq!(strata_dry(&sampling), (0.0, 1.25, 48));
        set_strata_dry(&mut sampling, "99", "0.5", "64.4");
        assert_eq!(strata_dry(&sampling), (10.0, 1.0, 64));
        assert_eq!(sampling["top_k"], 40);
        assert_eq!(strata_dry(&serde_json::Map::new()), (0.5, 1.1, 48));
    }

}
