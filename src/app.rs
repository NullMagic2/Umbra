use crate::agent::{AgentClient, AgentError, ConversationHistory};
use crate::codegraph_service::{CodeLookup, CodeGraphService, CodeGraphSnapshot, GraphError, IndexStatus, IndexSummary};
use crate::document::{same_path, EditorDocument};
use crate::project::{ProjectConfig, UmbraProjectFile};
use crate::session;
use crate::settings::{AiProvider, Settings};
use crate::validation::ValidationFinding;
use regex::RegexBuilder;
use serde_json::json;
use std::io;
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum AppError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("CodeGraph error: {0}")]
    Graph(#[from] GraphError),
    #[error("agent error: {0}")]
    Agent(#[from] AgentError),
    #[error("no active document")]
    NoActiveDocument,
    #[error("invalid document index {0}")]
    InvalidDocument(usize),
    #[error("find expression is invalid: {0}")]
    InvalidFindExpression(#[from] regex::Error),
}

#[derive(Debug, Clone, Copy)]
pub struct FindOptions {
    pub case_sensitive: bool,
    pub regex: bool,
    pub whole_word: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextMatch {
    pub start: usize,
    pub end: usize,
}

pub struct AppModel {
    pub settings: Settings,
    settings_path: PathBuf,
    documents: Vec<EditorDocument>,
    active: usize,
    next_document_id: u64,
    graph: CodeGraphService,
    pub conversation: ConversationHistory,
    pub validation_findings: Vec<ValidationFinding>,
    pub validation_generation: u64,
}

impl AppModel {
    pub fn load() -> Result<Self, AppError> {
        let (mut settings, path) = Settings::load_or_migrate()?;
        settings.prune_missing_recent_files();
        settings.save_to(&path)?;

        let mut model = Self {
            settings,
            settings_path: path,
            documents: Vec::new(),
            active: 0,
            next_document_id: 1,
            graph: CodeGraphService::new(),
            conversation: ConversationHistory::default(),
            validation_findings: Vec::new(),
            validation_generation: 0,
        };

        if model.settings.reopen_session {
            let _ = model.restore_session();
        }
        if model.settings.autosave_recovery {
            let _ = model.restore_recovery();
        }
        if model.documents.is_empty() {
            let id = model.next_id();
            model.documents.push(EditorDocument::untitled(id));
        }
        Ok(model)
    }

    fn next_id(&mut self) -> u64 {
        let id = self.next_document_id;
        self.next_document_id += 1;
        id
    }

    pub fn documents(&self) -> &[EditorDocument] {
        &self.documents
    }

    pub fn active_index(&self) -> usize {
        self.active
    }

    pub fn active_document(&self) -> Option<&EditorDocument> {
        self.documents.get(self.active)
    }

    pub fn active_document_mut(&mut self) -> Option<&mut EditorDocument> {
        self.documents.get_mut(self.active)
    }

    pub fn new_document(&mut self) -> usize {
        let id = self.next_id();
        self.documents.push(EditorDocument::untitled(id));
        self.active = self.documents.len() - 1;
        let _ = self.persist_session();
        self.active
    }

    pub fn open_document(&mut self, path: impl AsRef<Path>) -> Result<usize, AppError> {
        let path = path.as_ref().to_path_buf();
        if let Some(index) = self
            .documents
            .iter()
            .position(|d| d.path.as_deref().is_some_and(|p| same_path(p, &path)))
        {
            self.active = index;
            return Ok(index);
        }

        let doc = EditorDocument::open(self.next_id(), &path)?;
        if self.documents.len() == 1
            && self.documents[0].path.is_none()
            && self.documents[0].text.is_empty()
            && !self.documents[0].dirty
        {
            self.documents[0] = doc;
            self.active = 0;
        } else {
            self.documents.push(doc);
            self.active = self.documents.len() - 1;
        }

        self.settings.remember_file(path);
        self.save_settings()?;
        let _ = self.persist_session();
        Ok(self.active)
    }

    pub fn activate(&mut self, index: usize) -> Result<(), AppError> {
        if index >= self.documents.len() {
            return Err(AppError::InvalidDocument(index));
        }
        self.active = index;
        let _ = self.persist_session();
        Ok(())
    }

    pub fn has_dirty_documents(&self) -> bool {
        self.documents.iter().any(|d| d.dirty)
    }

    /// Updates the text of document `index` (which need not be the active one).
    pub fn sync_text_at(&mut self, index: usize, text: String) -> Result<(), AppError> {
        self.update_text_at(index, text, false)
    }

    pub fn update_text_at(&mut self, index: usize, text: String, from_model: bool) -> Result<(), AppError> {
        let recovery = self.settings.autosave_recovery;
        let doc = self.documents.get_mut(index).ok_or(AppError::InvalidDocument(index))?;
        doc.update_text(text, from_model);
        if !doc.dirty {
            let _ = session::clear_recovery_for(doc.id, doc.path.as_deref());
        } else if recovery {
            let _ = session::write_recovery(doc);
        }
        Ok(())
    }

    pub fn open_index(&self, path: &Path) -> Option<usize> {
        let normalized = crate::directory_access::normalize(path).ok();
        self.documents.iter().position(|d| d.path.as_deref().is_some_and(|p| {
            same_path(p, path) || normalized.as_ref().is_some_and(|n|
                crate::directory_access::normalize(p).is_ok_and(|candidate| candidate == *n))
        }))
    }

    /// Return the previous version for undo only when the displayed text changed.
    pub fn refresh_clean_document(&mut self, index: usize) -> io::Result<Option<EditorDocument>> {
        let doc = &mut self.documents[index];
        let Some(path) = doc.path.as_ref() else { return Ok(None) };
        if doc.dirty || !doc.changed_externally() {
            return Ok(None);
        }
        let mut disk = EditorDocument::open(doc.id, path)?;
        if disk.text == doc.text {
            doc.last_disk_modified = disk.last_disk_modified;
            doc.encoding = disk.encoding;
            doc.line_ending = disk.line_ending;
            return Ok(None);
        }
        if doc.manual_language {
            disk.set_manual_language(doc.language.clone());
        }
        disk.model_changes = doc.model_changes.model_edit(&doc.text, &disk.text).into();
        self.graph.record_saved(path, &disk.text);
        Ok(Some(std::mem::replace(doc, disk)))
    }

    /// Both edit tools use the editor’s encoding, line endings, recovery and save behavior.
    pub fn apply_ai_edit(&mut self, path: &Path, content: String, save: bool) -> Result<serde_json::Value, String> {
        let path = crate::directory_access::normalize(path).map_err(|e| e.to_string())?;
        let index = match self.open_index(&path) {
            Some(index) => index,
            None => {
                let id = self.next_id();
                let doc = match EditorDocument::open(id, &path) {
                    Ok(doc) => doc,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        let mut doc = EditorDocument::untitled(id);
                        doc.path = Some(path.clone());
                        doc.language = crate::document::language_for_path(&path).to_owned();
                        doc.dirty = true;
                        doc
                    }
                    Err(e) => return Err(e.to_string()),
                };
                self.documents.push(doc);
                self.documents.len() - 1
            }
        };
        if self.documents[index].needs_overwrite_confirmation() {
            return Err(format!("{} has unsaved edits and changed on disk. Resolve the conflict in Umbra first.", path.display()));
        }
        self.update_text_at(index, content, true).map_err(|e| e.to_string())?;
        let error = if save { self.save_document_at(index).err().map(|e| e.to_string()) } else { None };
        let doc = &self.documents[index];
        if doc.dirty {
            let _ = self.graph.index_source_if_changed(&path, &doc.text);
            let _ = self.persist_session();
        }
        let summary = match &error {
            Some(e) => format!("Save failed. Changes are still in the editor. {e}"),
            None if save => "Saved".into(),
            None if doc.dirty => "Pending in Umbra. The user can save the tab.".into(),
            None => "No change.".into(),
        };
        Ok(json!({"ok": error.is_none(), "path": path, "saved": save && error.is_none(),
            "unsaved": doc.dirty, "save_error": error, "editor_tab_synced": true,
            "bytes": doc.text.len(), "total_lines": doc.text.lines().count(), "summary": summary}))
    }

    pub fn sync_active_text(&mut self, text: String) -> Result<(), AppError> {
        self.sync_text_at(self.active, text)
    }

    pub fn refresh_graph_buffers(&mut self) {
        for doc in &self.documents {
            if let Some(path) = &doc.path {
                let _ = self.graph.index_source_if_changed(path, &doc.text);
            }
        }
    }

    pub(crate) fn active_graph_source(
        &self,
    ) -> Option<std::sync::Arc<crate::codegraph_service::ModuleSource>> {
        let doc = self.active_document()?;
        self.graph.matching_source(doc.path.as_deref()?, &doc.text)
    }

    pub fn save_active(&mut self) -> Result<(), AppError> {
        self.save_user_files(&[self.active])
    }

    /// Write a run of confirmed, named tabs without changing the active tab.
    /// Persist metadata once, including any successful prefix on failure.
    pub fn save_user_files(&mut self, indices: &[usize]) -> Result<(), AppError> {
        let recent = self.settings.recent_files.clone();
        let mut wrote_any = false;
        let result = indices.iter().try_for_each(|&index| {
            let (path, written) = self.write_document_at(index)?;
            let doc = &mut self.documents[index];
            if !doc.model_changes.is_empty() {
                doc.model_changes = Default::default();
            }
            if !written {
                return Ok(());
            }
            wrote_any = true;
            if self.settings.max_recent_files > 0 && self.settings.recent_files.first() != Some(&path) {
                self.settings.remember_file(path);
            }
            Ok(())
        });
        if wrote_any {
            let _ = self.persist_session();
        }
        if self.settings.recent_files != recent {
            let settings = self.save_settings();
            result?;
            return settings;
        }
        result
    }

    pub fn save_document_at(&mut self, index: usize) -> Result<PathBuf, AppError> {
        let (path, written) = self.write_document_at(index)?;
        if written {
            let _ = self.persist_session();
        }
        Ok(path)
    }

    fn write_document_at(&mut self, index: usize) -> Result<(PathBuf, bool), AppError> {
        let doc = self.documents.get_mut(index).ok_or(AppError::NoActiveDocument)?;
        let path = doc.path.clone().ok_or(AppError::NoActiveDocument)?;
        let written = doc.save()
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))?;
        if written {
            self.graph.record_saved(&path, &doc.text);
            let _ = session::clear_recovery_for(doc.id, Some(&path));
        }
        Ok((path, written))
    }

    pub fn save_active_as(&mut self, path: impl AsRef<Path>) -> Result<(), AppError> {
        self.save_document_as(self.active, path.as_ref())
    }

    pub fn save_document_as(&mut self, index: usize, path: &Path) -> Result<(), AppError> {
        if self.open_index(path).is_some_and(|other| other != index) {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, "File is open in another tab").into());
        }
        let doc = self
            .documents
            .get_mut(index)
            .ok_or(AppError::InvalidDocument(index))?;
        let old = doc.path.clone();
        doc.save_as(path)?;
        doc.model_changes = Default::default();
        if let Some(old) = old.filter(|old| !same_path(old, path)) {
            let _ = session::clear_recovery_for(doc.id, Some(&old));
            self.graph.remove_path(old);
        }
        self.settings.remember_file(path.to_owned());
        self.graph.record_saved(path, &doc.text);
        let _ = session::clear_recovery_for(doc.id, Some(path));
        let _ = self.persist_session();
        self.save_settings()
    }

    pub fn close_active(&mut self) -> Result<(), AppError> {
        self.close_document_at(self.active)
    }

    pub fn close_document_at(&mut self, index: usize) -> Result<(), AppError> {
        if self.documents.is_empty() || index >= self.documents.len() {
            return Ok(());
        }
        let id = self.documents[index].id;
        let closed = self.documents.remove(index);
        let closed_path = closed.path.clone();
        if closed.dirty {
            if let Some(path) = closed.path {
                self.graph.remove_path(&path);
                if path.is_file() { let _ = self.index_agent_file(&path); }
            }
        }
        let _ = session::clear_recovery_for(id, closed_path.as_deref());
        if self.documents.is_empty() {
            let id = self.next_id();
            self.documents.push(EditorDocument::untitled(id));
            self.active = 0;
        } else if index < self.active {
            self.active = self.active.saturating_sub(1);
        } else if self.active >= self.documents.len() {
            self.active = self.documents.len() - 1;
        }
        let _ = self.persist_session();
        Ok(())
    }

    pub fn open_folder_project(&mut self, folder: PathBuf) -> Result<(), AppError> {
        self.settings.active_project_file = None;
        let mut cfg = ProjectConfig::from_root(folder.clone());
        let key = cfg.profile_key(None);
        if let Some(profile) = self.settings.project_profiles.get(&key) {
            cfg.ignore_entries = profile.ignore_entries.clone();
        }
        self.settings.project = cfg;
        self.settings.remember_folder(folder.clone());
        self.settings.project_root = Some(folder);
        self.validation_findings.clear();
        self.validation_generation = self.validation_generation.wrapping_add(1);
        self.save_settings()
    }

    /// The folders of the open project (folder entries and the project root).
    pub fn project_folders(&self) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = self
            .settings
            .project
            .enabled_entries()
            .filter(|e| e.kind == crate::project::ProjectEntryKind::Folder)
            .map(|e| e.path.clone())
            .collect();
        if let Some(root) = &self.settings.project_root {
            if !out.iter().any(|p| p == root) {
                out.push(root.clone());
            }
        }
        out
    }

    /// The same directory used by shell and file tools and reported to the agent.
    pub fn tool_working_directory(&self) -> Option<PathBuf> {
        let active = self.active_document().and_then(|d| d.path.as_deref());
        let folders = self.project_folders();
        let directory = active
            .and_then(|file| {
                folders.iter().filter(|root| file.starts_with(root))
                    .max_by_key(|root| root.components().count()).cloned()
            })
            .or_else(|| self.settings.project_root.clone().map(|root| {
                if root.is_file() { root.parent().unwrap_or(&root).to_path_buf() } else { root }
            }))
            .or_else(|| folders.first().cloned())
            .or_else(|| active.and_then(Path::parent).map(Path::to_path_buf))?;
        Some(std::path::absolute(&directory).unwrap_or(directory))
    }

    /// Exact, case-preserving identity so approvals never leak between different projects.
    pub fn directory_permission_key(&self) -> String {
        let normalize = |p: &Path| crate::directory_access::normalize(p).unwrap_or_else(|_| p.to_path_buf());
        if let Some(file) = &self.settings.active_project_file {
            return format!("file:{}", normalize(file).display());
        }
        let mut roots: Vec<PathBuf> = self.settings.project.enabled_entries()
            .map(|entry| normalize(&entry.path)).collect();
        if roots.is_empty() {
            roots.extend(self.tool_working_directory().as_deref().map(normalize));
        }
        roots.sort();
        roots.dedup();
        serde_json::to_string(&roots).unwrap_or_default()
    }

    pub fn saved_tool_directories(&self) -> Vec<PathBuf> {
        self.settings.active_profile().directory_grants
            .get(&self.directory_permission_key()).cloned().unwrap_or_default()
    }

    pub fn tool_write_allowed(&self, path: &Path, directory: bool) -> bool {
        self.project_folders().iter().chain(self.saved_tool_directories().iter())
            .any(|root| crate::directory_access::contains(root, path))
            || (!directory && self.documents.iter().filter_map(|d| d.path.as_deref())
                .any(|open| crate::directory_access::normalize(open).ok()
                    .zip(crate::directory_access::normalize(path).ok()).is_some_and(|(a, b)| a == b)))
    }

    /// Drops CodeGraph modules whose files are neither open in a tab nor part of the open
    /// project, so closed files leave the project tree and the AI's view.
    pub fn prune_graph_to_scope(&mut self) {
        let entries: Vec<PathBuf> = self.settings.project.enabled_entries().map(|e| e.path.clone()).collect();
        let open: Vec<PathBuf> = self.documents.iter().filter_map(|d| d.path.clone()).collect();
        let snap = self.graph.snapshot();
        let stale: Vec<PathBuf> = snap
            .module_names()
            .iter()
            .filter_map(|name| snap.module_path(name).map(Path::to_path_buf))
            .filter(|p| {
                !open.iter().any(|o| same_path(o, p))
                    && !entries.iter().any(|e| same_path(e, p) || p.starts_with(e))
            })
            .collect();
        for p in stale {
            self.graph.remove_path(&p);
        }
    }

    /// Whether a folder or .umbra project is open.
    pub fn has_open_project(&self) -> bool {
        self.settings.project_root.is_some()
            || self.settings.active_project_file.is_some()
            || !self.settings.project.entries.is_empty()
    }

    /// Closes the open folder / .umbra project: no project roots, and a CodeGraph index of only
    /// the files open in tabs (which stay open).
    pub fn close_folder_project(&mut self) -> Result<(), AppError> {
        self.settings.active_project_file = None;
        self.settings.project_root = None;
        self.settings.project = ProjectConfig::default();
        self.validation_findings.clear();
        self.validation_generation = self.validation_generation.wrapping_add(1);
        self.graph = CodeGraphService::new();
        self.refresh_graph_buffers();
        self.save_settings()
    }

    pub fn open_umbra_project(&mut self, path: &Path) -> Result<(), AppError> {
        let (cfg, mut profile) = UmbraProjectFile::load(path)?;
        self.settings.active_project_file = Some(path.to_path_buf());
        self.settings.project_root = cfg.primary_root();
        self.settings.project = cfg;
        profile.directory_grants = self.settings.active_profile().directory_grants;
        self.settings.save_active_profile(profile);
        self.validation_findings.clear();
        self.validation_generation = self.validation_generation.wrapping_add(1);
        self.save_settings()
    }

    pub fn save_umbra_project(&mut self, path: &Path) -> Result<(), AppError> {
        let mut profile = self.settings.active_profile();
        let approved = self.saved_tool_directories();
        let file = UmbraProjectFile::from_state(&self.settings.project, &profile, path);
        file.save(path)?;
        self.settings.active_project_file = Some(path.to_path_buf());
        if !approved.is_empty() {
            profile.directory_grants.insert(self.directory_permission_key(), approved);
        }
        self.settings.save_active_profile(profile);
        self.save_settings()
    }

    pub fn flush_on_exit(&self) {
        let _ = self.persist_session();
        session::flush_recovery();
    }

    pub fn build_project_index(config: &ProjectConfig) -> Result<(CodeGraphService, IndexSummary), AppError> {
        let mut graph = CodeGraphService::new();
        let summary = graph.index_workspace(config)?;
        Ok((graph, summary))
    }

    pub fn apply_project_index(&mut self, mut graph: CodeGraphService, config: ProjectConfig) -> Result<(), AppError> {
        for doc in &self.documents {
            if let Some(path) = &doc.path {
                let _ = graph.index_source_if_changed(path, &doc.text);
            }
        }
        self.graph = graph;
        self.settings.project = config;
        self.settings.project_root = self
            .settings
            .project
            .enabled_entries()
            .find(|e| e.path.is_dir())
            .map(|e| e.path.clone());
        self.save_settings()
    }

    /// Installs a background-built graph without touching the saved project settings
    /// (used by automatic indexing of the folder shown in the project tree).
    pub fn apply_graph_only(&mut self, mut graph: CodeGraphService) {
        for doc in &self.documents {
            if let Some(path) = &doc.path {
                let _ = graph.index_source_if_changed(path, &doc.text);
            }
        }
        self.graph = graph;
    }

    fn index_agent_file(&mut self, path: &Path) -> Result<(), serde_json::Value> {
        if !CodeGraphService::supports_path(path) {
            return Err(json!({"ok": false, "status": "unsupported_language", "path": path,
                "error": "CodeGraph supports C, C++, Rust, Pascal and Python source files. This file is not supported; use read_file with a line range for text/configuration files."}));
        }
        let text = if let Some(i) = self.open_index(path) {
            Ok(self.documents[i].text.clone())
        } else {
            std::fs::metadata(path).and_then(|meta| {
                if meta.len() > 4 * 1024 * 1024 {
                    Err(std::io::Error::other("CodeGraph file exceeds 4 MiB; use bounded read_file ranges."))
                } else { std::fs::read_to_string(path) }
            })
        };
        let text = text.map_err(|e| json!({"ok": false, "error": e.to_string(), "path": path}))?;
        if let Err(e) = self.graph.index_source_if_changed(path, &text) {
            return Err(json!({"ok": false, "status": "parse_failed", "error": e.to_string(), "path": path}));
        }
        Ok(())
    }

    pub fn agent_open_code_file(&mut self, path: &Path, lookup: CodeLookup) -> serde_json::Value {
        match self.index_agent_file(path) {
            Ok(()) => self.graph.agent_file(path, &lookup),
            Err(error) => error,
        }
    }

    /// Refresh requested modules so post-edit queries do not serve the request's old snapshot.
    pub fn agent_codegraph_query(&mut self, name: &str, args: &serde_json::Value) -> String {
        let mut modules: Vec<&str> = args.get("modules").and_then(serde_json::Value::as_array)
            .into_iter().flatten().filter_map(serde_json::Value::as_str).collect();
        if let Some(module) = args.get("module").and_then(serde_json::Value::as_str) { modules.push(module); }
        let graph = self.graph.snapshot();
        let paths: Vec<PathBuf> = modules.into_iter().filter_map(|module| graph.module_path(module).map(Path::to_path_buf)).collect();
        for path in paths { let _ = self.index_agent_file(&path); }
        self.refresh_graph_buffers();
        let graph = self.graph.snapshot();
        if name == "codegraph_project_overview" {
            let modules = graph.module_names();
            let page = args["page"].as_u64().unwrap_or(1).max(1).min(100_000) as usize;
            return json!({"ok": true, "page": page, "total_modules": modules.len(),
                "next_page": if page * 50 < modules.len() { Some(page + 1) } else { None },
                "modules": modules.iter().skip((page - 1) * 50).take(50).map(|module|
                json!({"module": module, "file": graph.module_path(module)})).collect::<Vec<_>>(),
                "hint": "Choose a module outline, search symbols, or codegraph_open_file a discovered code file to index it on demand."}).to_string();
        }
        if name == "codegraph_module_outline" {
            if let Some(path) = args["module"].as_str().and_then(|module| graph.module_path(module)).map(Path::to_path_buf) {
                return self.agent_open_code_file(&path, CodeLookup::Outline).to_string();
            }
        }
        graph.tool_result(name, args)
    }

    pub fn graph_snapshot(&self) -> CodeGraphSnapshot {
        self.graph.snapshot()
    }

    pub fn find_definitions(&self, name: &str) -> Vec<(crate::codegraph_service::SymbolHit, Option<String>)> {
        self.graph.snapshot().find_definitions(name)
    }

    /// Path of an indexed module given its key, a path suffix or a unique file name.
    pub fn graph_module_path(&self, module: &str) -> Option<std::path::PathBuf> {
        self.graph.snapshot().module_path(module).map(|p| p.to_path_buf())
    }

    pub fn graph_module_count(&self) -> usize {
        self.graph.module_count()
    }

    pub fn graph_status(&self) -> IndexStatus {
        self.graph.status()
    }

    pub fn active_module_name(&self) -> Option<String> {
        let path = self.active_document()?.path.as_ref()?;
        self.graph
            .module_name_for_path(path)
            .or_else(|| Some(path.to_string_lossy().replace('\\', "/")))
    }

    pub fn make_agent_client(&self) -> Result<AgentClient, AgentError> {
        crate::tools::set_read_file_max_lines(self.settings.read_file_max_lines);
        let mut client = AgentClient::new(
            self.settings.ai_provider,
            self.settings.active_ai_url().to_owned(),
            Some(self.settings.active_ai_api_key().to_owned()),
            self.settings.ai_temperature,
        )?;
        let options = crate::settings::ThinkingOptions::detect(self.settings.active_model_key());
        client.set_thinking(&options, &self.settings);
        client = client.with_compaction(crate::compaction::CompactionConfig {
            enabled: self.settings.auto_compact,
            every_k_tokens: self.settings.compact_every_k_tokens,
            keep_recent_turns: self.settings.compact_keep_recent_turns,
        });
        if self.settings.ai_provider == AiProvider::Strata {
            client = client.with_request_overrides(self.settings.strata_sampling.clone());
        }
        Ok(client.with_enable_thinking(self.settings.ai_enable_thinking))
    }

    /// Resolves an `edit_module` or `compile`/`debug` target from a file path or CodeGraph module name,
    /// reusing any open tab's canonical path so no duplicate tab opens.
    pub fn resolve_edit_target(&self, module: &str) -> Result<PathBuf, String> {
        let cwd = self.tool_working_directory();
        let path = crate::tools::resolve_tool_path(module, cwd.as_deref());
        let found = if path.is_file() || self.open_index(&path).is_some() {
            path
        } else {
            let snap = self.graph.snapshot();
            let key = snap
                .resolve_module_name(module)
                .map_err(|_| format!("Unknown module or path: {module}"))?;
            let p = snap
                .module_path(&key)
                .map(PathBuf::from)
                .ok_or_else(|| format!("module `{module}` has no file"))?;
            if p.is_absolute() {
                p
            } else if let Some(r) = cwd.as_ref().filter(|r| r.join(&p).is_file()) {
                r.join(&p)
            } else {
                std::env::current_dir().map(|d| d.join(&p)).unwrap_or(p)
            }
        };
        let canon = std::fs::canonicalize(&found).unwrap_or_else(|_| found.clone());
        let open = self.documents.iter().filter_map(|d| d.path.clone()).find(|p| {
            std::fs::canonicalize(p).map(|c| c == canon).unwrap_or(false)
        });
        Ok(open.unwrap_or(canon))
    }

    /// Current text of `path`: the open editor buffer if open, else the file on disk.
    pub fn current_file_text(&self, path: &Path) -> Result<String, String> {
        if let Some(i) = self.open_index(path) {
            return Ok(self.documents[i].text.clone());
        }
        EditorDocument::open(0, path)
            .map(|d| d.text)
            .map_err(|e| format!("could not read {}: {e}", path.display()))
    }

    /// Resolves `(target_path, scope_dir, effective_project_root)` for `PrepareBuild`.
    pub fn resolve_build_scope(
        &self,
        target: Option<&str>,
    ) -> Result<(PathBuf, PathBuf, Option<PathBuf>), String> {
        let root = self.tool_working_directory();
        let active = self.active_document().and_then(|d| d.path.clone());
        let path = match crate::devtools::normalize_build_target(target) {
            None => root
                .clone()
                .or(active)
                .ok_or_else(|| {
                    "No project folder or saved file is open; pass `target` or `code`.".to_owned()
                })?,
            Some(t) => {
                let candidate = crate::tools::resolve_tool_path(t, root.as_deref());
                if candidate.is_dir() {
                    candidate
                } else {
                    self.resolve_edit_target(t)?
                }
            }
        };
        let path = std::fs::canonicalize(&path).unwrap_or(path);
        let detected = crate::devtools::detect_project(&path, root.as_deref());
        let scope = match (&root, &detected) {
            (Some(r), _) if path.starts_with(std::fs::canonicalize(r).unwrap_or_else(|_| r.clone())) => {
                r.clone()
            }
            (_, Some(proj)) => proj.root.clone(),
            _ if path.is_dir() => path.clone(),
            _ => path.parent().map(PathBuf::from).unwrap_or_else(|| path.clone()),
        };
        let scope = std::fs::canonicalize(&scope).unwrap_or(scope);
        let effective_root = root.or_else(|| detected.map(|p| p.root));
        Ok((path, scope, effective_root))
    }

    /// Saves all dirty open tabs inside `scope` and returns `(saved_paths, updated_tab_titles)`.
    pub fn save_dirty_in_scope(
        &mut self,
        scope: &Path,
    ) -> Result<(Vec<PathBuf>, Vec<(usize, String)>), String> {
        let mut saved = Vec::new();
        let mut updated = Vec::new();
        for i in 0..self.documents.len() {
            let inside = self.documents[i].dirty
                && self.documents[i].path.as_ref().is_some_and(|p| {
                    crate::directory_access::contains(scope, p)
                        || std::fs::canonicalize(p).unwrap_or_else(|_| p.clone()).starts_with(scope)
                });
            if inside {
                if self.documents[i].needs_overwrite_confirmation() {
                    return Err(format!("{} changed on disk. Resolve the conflict in Umbra before building.", self.documents[i].file_name()));
                }
                let p = self.save_document_at(i).map_err(|e| e.to_string())?;
                saved.push(p);
                updated.push((i, self.documents[i].display_name()));
            }
        }
        Ok((saved, updated))
    }

    /// Formats a line-numbered context snippet around an edited range for `edit_module` responses.
    pub fn format_edit_preview(text: &str, start_line: usize, inserted_lines: usize) -> String {
        let lines: Vec<&str> = text.lines().collect();
        let from = start_line.saturating_sub(3);
        let to = (start_line + inserted_lines + 2).min(lines.len()).min(from + 80);
        lines[from.min(to)..to]
            .iter()
            .enumerate()
            .map(|(i, l)| format!("{:>5} | {l}", from + i + 1))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Builds an `EditorAgentContext` from the current editor state, shared by both frontends.
    pub fn build_agent_context(
        &self,
        selected_text: Option<String>,
        report_dir: Option<PathBuf>,
    ) -> crate::agent::EditorAgentContext {
        let mut settings = self.settings.clone();
        settings.system_prompt = settings.effective_system_prompt().to_owned();
        let active = self.active_document();
        let cwd = self.tool_working_directory();
        crate::agent::EditorAgentContext {
            working_directory: cwd.clone(),
            project_roots: self
                .project_folders()
                .into_iter()
                .map(|p| std::path::absolute(&p).unwrap_or(p))
                .collect(),
            approved_directories: self.saved_tool_directories(),
            open_files: self
                .documents
                .iter()
                .filter_map(|d| d.path.as_ref())
                .map(|p| std::path::absolute(p).unwrap_or_else(|_| p.clone()))
                .collect(),
            active_module: self.active_module_name(),
            active_file_path: active.and_then(|d| {
                d.path
                    .as_ref()
                    .map(|p| std::path::absolute(p).unwrap_or_else(|_| p.clone()).display().to_string())
            }),
            active_file_text: active.map(|d| d.text.clone()),
            active_language: active.map(|d| d.language.clone()),
            selected_text,
            chat_selections: Vec::new(),
            project_key: Some(settings.active_project_key()),
            report_dir: report_dir.or_else(|| cwd.as_deref().map(crate::reports::reports_dir)),
            settings,
        }
    }

    pub fn find_all(&self, needle: &str, options: FindOptions) -> Result<Vec<TextMatch>, AppError> {
        let text = &self.active_document().ok_or(AppError::NoActiveDocument)?.text;
        if needle.is_empty() {
            return Ok(Vec::new());
        }
        let pattern = find_pattern(needle, options);
        let regex = RegexBuilder::new(&pattern)
            .case_insensitive(!options.case_sensitive)
            .build()?;
        Ok(regex
            .find_iter(text)
            .map(|m| TextMatch { start: m.start(), end: m.end() })
            .collect())
    }

    pub fn replace_one(
        &mut self,
        needle: &str,
        replacement: &str,
        options: FindOptions,
        from: usize,
    ) -> Result<Option<TextMatch>, AppError> {
        let text = self.active_document().ok_or(AppError::NoActiveDocument)?.text.clone();
        if needle.is_empty() {
            return Ok(None);
        }
        let pattern = find_pattern(needle, options);
        let regex = RegexBuilder::new(&pattern)
            .case_insensitive(!options.case_sensitive)
            .build()?;
        let hit = regex.find_at(&text, from.min(text.len())).or_else(|| regex.find(&text));
        let Some(hit) = hit else {
            return Ok(None);
        };
        let start = hit.start();
        let end = hit.end();
        let replacement_text = if options.regex {
            regex.replace(&text[start..end], replacement).into_owned()
        } else {
            replacement.to_owned()
        };
        let mut next = text;
        next.replace_range(start..end, &replacement_text);
        self.sync_active_text(next)?;
        Ok(Some(TextMatch { start, end: start + replacement_text.len() }))
    }

    pub fn replace_all(&mut self, needle: &str, replacement: &str, options: FindOptions) -> Result<usize, AppError> {
        let text = self.active_document().ok_or(AppError::NoActiveDocument)?.text.clone();
        if needle.is_empty() {
            return Ok(0);
        }
        let pattern = find_pattern(needle, options);
        let regex = RegexBuilder::new(&pattern)
            .case_insensitive(!options.case_sensitive)
            .build()?;
        let count = regex.find_iter(&text).count();
        if count == 0 {
            return Ok(0);
        }
        let next = if options.regex {
            regex.replace_all(&text, replacement)
        } else {
            regex.replace_all(&text, regex::NoExpand(replacement))
        }.into_owned();
        self.sync_active_text(next)?;
        Ok(count)
    }

    pub fn external_change_pending(&self) -> bool {
        self.active_document().map(EditorDocument::changed_externally).unwrap_or(false)
    }

    pub fn reload_active_from_disk(&mut self) -> Result<(), AppError> {
        let path = self
            .active_document()
            .and_then(|d| d.path.clone())
            .ok_or(AppError::NoActiveDocument)?;
        let id = self.active_document().unwrap().id;
        let doc = EditorDocument::open(id, &path)?;
        self.documents[self.active] = doc;
        let _ = session::clear_recovery_for(id, Some(&path));
        let _ = self.persist_session();
        Ok(())
    }

    pub fn acknowledge_external_change(&mut self) {
        if let Some(doc) = self.active_document_mut() {
            if let Some(path) = &doc.path {
                doc.last_disk_modified = std::fs::metadata(path).and_then(|m| m.modified()).ok();
            }
        }
    }

    pub fn save_settings(&self) -> Result<(), AppError> {
        self.settings.save_to(&self.settings_path)?;
        Ok(())
    }

    pub fn persist_session(&self) -> Result<(), AppError> {
        session::save_session(&self.documents, self.active)?;
        Ok(())
    }

    pub fn clear_conversation(&mut self) {
        self.conversation.clear();
    }

    fn restore_session(&mut self) -> Result<(), AppError> {
        let state = session::load_session()?;
        if !state.tabs.is_empty() {
            for tab in state.tabs {
                if let Some(path) = tab.path {
                    if !path.is_file() {
                        continue;
                    }
                    let id = self.next_id();
                    if let Ok(mut doc) = EditorDocument::open(id, &path) {
                        if let Some(rec_id) = tab.recovery_id {
                            if let Some((_, _, body)) = session::read_recovery_by_id(rec_id) {
                                if doc.text != body {
                                    doc.set_text(body);
                                    if self.settings.autosave_recovery {
                                        let _ = session::write_recovery(&doc);
                                        session::flush_recovery();
                                    }
                                }
                            }
                            if rec_id != doc.id || !doc.dirty {
                                let _ = session::clear_recovery(rec_id);
                            }
                        }
                        if tab.manual_language && !tab.language.is_empty() {
                            doc.set_manual_language(tab.language);
                        }
                        self.documents.push(doc);
                    }
                } else {
                    let id = self.next_id();
                    let mut doc = EditorDocument::untitled(id);
                    if !tab.language.is_empty() && tab.language != "Plain Text" {
                        if tab.manual_language {
                            doc.set_manual_language(tab.language);
                        } else {
                            doc.language = tab.language;
                        }
                    }
                    if let Some(rec_id) = tab.recovery_id {
                        if let Some((_, rec_lang, body)) = session::read_recovery_by_id(rec_id) {
                            doc.set_text(body);
                            if tab.manual_language && !rec_lang.is_empty() {
                                doc.set_manual_language(rec_lang);
                            }
                            if self.settings.autosave_recovery && doc.dirty {
                                let _ = session::write_recovery(&doc);
                                session::flush_recovery();
                            }
                        }
                        if rec_id != doc.id || !doc.dirty {
                            let _ = session::clear_recovery(rec_id);
                        }
                    }
                    self.documents.push(doc);
                }
            }
            if !self.documents.is_empty() {
                self.active = state.active_index.min(self.documents.len() - 1);
            }
            return Ok(());
        }

        for path in state.open_files {
            if !path.is_file() {
                continue;
            }
            let id = self.next_id();
            if let Ok(doc) = EditorDocument::open(id, &path) {
                self.documents.push(doc);
            }
        }
        if let Some(active) = state.active_file {
            if let Some(index) = self
                .documents
                .iter()
                .position(|d| d.path.as_deref().is_some_and(|p| same_path(p, &active)))
            {
                self.active = index;
            }
        }
        Ok(())
    }

    fn restore_recovery(&mut self) -> Result<(), AppError> {
        let mut migrated = false;
        for entry in session::scan_recovery()? {
            if let Some(path) = entry.path {
                if let Some(index) = self
                    .documents
                    .iter()
                    .position(|d| d.path.as_deref().is_some_and(|p| same_path(p, &path)))
                {
                    let doc_id = self.documents[index].id;
                    if self.documents[index].text != entry.body {
                        self.documents[index].set_text(entry.body);
                        let _ = session::write_recovery(&self.documents[index]);
                        session::flush_recovery();
                        migrated = true;
                    }
                    if entry.id != Some(doc_id) || !self.documents[index].dirty {
                        let _ = session::remove_recovery_file(&entry.file);
                        migrated = true;
                    }
                    continue;
                }
                let id = self.next_id();
                let mut doc = if path.is_file() {
                    EditorDocument::open(id, &path).unwrap_or_else(|_| EditorDocument::untitled(id))
                } else {
                    EditorDocument::untitled(id)
                };
                if doc.path.is_some() && doc.text == entry.body {
                    // On-disk contents already match the snapshot; drop the stale recovery file.
                    let _ = session::remove_recovery_file(&entry.file);
                    migrated = true;
                    continue;
                }
                doc.path = Some(path);
                doc.set_text(entry.body);
                if doc.dirty {
                    let _ = session::write_recovery(&doc);
                    session::flush_recovery();
                }
                if entry.id != Some(doc.id) || !doc.dirty {
                    let _ = session::remove_recovery_file(&entry.file);
                    migrated = true;
                }
                self.documents.push(doc);
            } else if let Some(existing) = self
                .documents
                .iter()
                .find(|d| d.path.is_none() && d.text == entry.body)
            {
                if entry.id != Some(existing.id) || !existing.dirty {
                    let _ = session::remove_recovery_file(&entry.file);
                    migrated = true;
                }
            } else {
                let id = self.next_id();
                let mut doc = EditorDocument::untitled(id);
                if !entry.language.is_empty() && entry.language != "Plain Text" {
                    doc.language = entry.language;
                }
                doc.set_text(entry.body);
                if doc.dirty {
                    let _ = session::write_recovery(&doc);
                    session::flush_recovery();
                }
                if entry.id != Some(doc.id) || !doc.dirty {
                    let _ = session::remove_recovery_file(&entry.file);
                    migrated = true;
                }
                self.documents.push(doc);
            }
        }
        if migrated {
            session::flush_recovery();
            let _ = self.persist_session();
        }
        Ok(())
    }
}

fn find_pattern(needle: &str, options: FindOptions) -> String {
    let base = if options.regex {
        needle.to_owned()
    } else {
        regex::escape(needle)
    };
    if options.whole_word {
        format!(r"\b(?:{base})\b")
    } else {
        base
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn model() -> AppModel {
        let dir = tempdir().unwrap();
        let settings_path = dir.path().join("settings.json");
        AppModel {
            settings: Settings::default(),
            settings_path,
            documents: vec![EditorDocument::untitled(1)],
            active: 0,
            next_document_id: 2,
            graph: CodeGraphService::new(),
            conversation: ConversationHistory::default(),
            validation_findings: Vec::new(),
            validation_generation: 0,
        }
    }

    #[test]
    fn codegraph_resolves_aliases_to_the_unsaved_document() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("wiki.py");
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::write(&path, "def old(): pass\n").unwrap();
        let mut m = model();
        m.open_document(&path).unwrap();
        m.sync_active_text("def get_wiki_pages():\n    return 'unsaved'\n".into()).unwrap();
        let outline = m.agent_open_code_file(&dir.path().join("sub/../wiki.py"), CodeLookup::Outline);
        assert_eq!(outline["symbols"][0]["name"], "get_wiki_pages");
        let args = json!({"module": outline["module"], "symbol_id": outline["symbols"][0]["id"]});
        assert!(m.agent_codegraph_query("codegraph_symbol_source", &args).contains("unsaved"));
    }

    #[test]
    fn on_demand_codegraph_returns_outline_then_only_selected_symbol_and_refreshes_edits() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("new_source.rs");
        fs::write(&path, "pub fn needed() -> u32 { 7 }\npub fn unrelated() -> u32 { 91 }\n").unwrap();
        let mut m = model();
        assert!(m.graph_snapshot().is_empty());
        let opened = m.agent_open_code_file(&path, CodeLookup::Outline);
        assert_eq!(opened["ok"], true);
        assert_eq!(opened["status"], "codegraph_outline");
        assert!(opened["content"].is_null(), "opening a code file must not send its entire source");
        let symbol = opened["symbols"].as_array().unwrap().iter().find(|symbol| symbol["name"] == "needed").unwrap();
        let args = json!({"module": opened["module"], "symbol_id": symbol["id"]});
        let source = m.agent_codegraph_query("codegraph_symbol_source", &args);
        assert!(source.contains("{ 7 }"));
        assert!(!source.contains("{ 91 }"));
        fs::write(&path, "pub fn needed() -> u32 { 8 }\npub fn unrelated() -> u32 { 91 }\n").unwrap();
        let refreshed = m.agent_open_code_file(&path, CodeLookup::Outline);
        let symbol = refreshed["symbols"].as_array().unwrap().iter().find(|symbol| symbol["name"] == "needed").unwrap();
        let source = m.agent_codegraph_query("codegraph_symbol_source", &json!({"module":refreshed["module"],"symbol_id":symbol["id"]}));
        assert!(source.contains("{ 8 }"));
        let unsupported = m.agent_open_code_file(&dir.path().join("report.html"), CodeLookup::Outline);
        assert_eq!(unsupported["status"], "unsupported_language");
        let (ok, summary) = crate::agent::summarize_tool_outcome("codegraph_open_file", &unsupported.to_string(), 0);
        assert!(!ok && summary.unwrap().contains("not supported"));
    }

    #[test]
    fn broad_code_reads_return_symbols_and_named_reads_fetch_only_the_definition() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("web_reader.py");
        let mut app = model();
        let mut source = "MAX_PAGE_SIZE = 100\n".to_owned();
        for i in 0..100 {
            source.push_str(&format!("item_{i} = {i}\n"));
        }
        source.push_str("def get_wiki_pages():\n    size = 25\n    return size\n\ndef other():\n    size = 3\n    return size\n");
        fs::write(&path, source).unwrap();
        let mut tools = crate::tools::ToolDirectories::new(Some(dir.path()), &[], &[]);
        let mut call = |name, args| {
            use crate::tools::{AppToolRequest::*, ToolOutput};
            let out = tools.execute(name, &args, crate::settings::ToolExecutionMode::Automatic,
                Some(dir.path()), &std::sync::atomic::AtomicBool::new(false), &mut |_| {}, &mut |_,_| true,
                &mut |request| Ok(ToolOutput::text(match request {
                    OpenCodeFile { path, lookup } => app.agent_open_code_file(&path, lookup),
                    ReadOpenFile { .. } => json!({"open": false}),
                    _ => panic!("unexpected request {request:?}"),
                }.to_string())));
            serde_json::from_str::<serde_json::Value>(&out.content).unwrap()
        };
        let lookup = |name: &str| json!({"path":"web_reader.py","name":name});
        let hit = call("codegraph_get_symbol", lookup("get_wiki_pages"));
        let code = hit["content"].as_str().unwrap();
        assert!(code.contains("size = 25") && !code.contains("other") && !code.contains("item_99"));
        assert!(call("codegraph_get_symbol", lookup("MAX_PAGE_SIZE"))["content"].as_str().unwrap().contains("= 100"));
        let duplicates = call("codegraph_get_symbol", lookup("size"));
        assert_eq!(duplicates["symbols"].as_array().unwrap().len(), 2);
        assert!(duplicates.get("content").is_none());
        assert_eq!(call("codegraph_get_symbol", lookup("unknown"))["ok"], false);

        let mut range = json!({"path":"web_reader.py","start_line":1,"end_line":140});
        let wide = call("read_file", range.clone());
        assert_eq!(wide["status"], "codegraph_outline");
        assert_eq!(wide["symbols_truncated"], true);
        assert!(wide["hint"].as_str().unwrap().contains("codegraph_get_symbol"));
        assert!(wide.get("content").is_none());
        let late = call("read_file", json!({"path":"web_reader.py","start_line":102,"end_line":201}));
        assert_eq!(late["symbols"][0]["name"], "get_wiki_pages");
        assert!(late["symbols"][0].get("signature").is_none());
        range["raw"] = json!(true);
        assert!(call("read_file", range)["content"].as_str().unwrap().contains("def other"));
        let snippet = call("read_file", json!({"path":"web_reader.py","start_line":1,"end_line":2}));
        assert_eq!(snippet["end_line"], 2);
    }

    #[test]
    fn pending_code_is_indexed_from_the_tab_until_explicit_save() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("new/module.rs");
        let mut app = model();
        app.settings_path = dir.path().join("settings.json");
        let mut tools = crate::tools::ToolDirectories::new(Some(dir.path()), &[], &[]);
        tools.save_mode = app.settings.ai_save_mode;
        let mut call = |name, args| {
            use crate::tools::{AppToolRequest::*, ToolOutput};
            let out = tools.execute(name, &args, crate::settings::ToolExecutionMode::Automatic,
                Some(dir.path()), &std::sync::atomic::AtomicBool::new(false), &mut |_| {}, &mut |_,_| true,
                &mut |request| Ok(ToolOutput::text(match request {
                    AuthorizePath { .. } => json!({"allowed":true}),
                    StageFile { path, content, save } => app.apply_ai_edit(&path, content, save)?,
                    OpenCodeFile { path, lookup } => app.agent_open_code_file(&path, lookup),
                    PrepareBuild { save, .. } => {assert!(!save); json!({"error":"test stop"})}
                    _ => panic!("unexpected request {request:?}"),
                }.to_string())));
            serde_json::from_str::<serde_json::Value>(&out.content).unwrap()
        };
        let code = "pub fn value() -> i32 { 73 }\n";
        let write = call("write_file",json!({"path":file,"content":code}));
        assert_eq!(write["unsaved"],true);
        let hit = call("codegraph_get_symbol",json!({"path":"new/module.rs","name":"value"}));
        assert!(hit["content"].as_str().unwrap().contains("{ 73 }"));
        let outline = call("read_file",json!({"path":file}));
        assert_eq!(outline["status"],"codegraph_outline");
        assert!(outline.get("content").is_none());
        assert_eq!(call("control_app",json!({"action":"save_file"}))["saved"],false);
        call("compile",json!({"save_unsaved":true}));
        assert!(!file.parent().unwrap().exists());
        assert_eq!(app.active_index(),0);
        let index=app.open_index(&file).unwrap();
        let source=app.agent_codegraph_query("codegraph_symbol_source",
            &json!({"module":outline["module"],"symbol_id":outline["symbols"][0]["id"]}));
        assert!(source.contains("73"));
        app.save_document_at(index).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(),code);
        app.apply_ai_edit(&file,"fn changed() {}".into(),false).unwrap();
        assert!(app.documents()[index].dirty);
        assert_eq!(fs::read_to_string(&file).unwrap(),code);
    }

    #[test]
    fn tool_cwd_uses_open_project_entries_and_the_active_project_root() {
        let dir = tempdir().unwrap();
        let first = dir.path().join("first");
        let second = dir.path().join("My Tasks/Slate-XTX_7900");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(second.join("src")).unwrap();
        let mut m = model();
        m.settings.project = ProjectConfig::from_root(first.clone());
        m.settings.project.entries.push(crate::project::ProjectEntry { path: second.clone(), ..Default::default() });
        m.documents[0].path = Some(second.join("src/main.rs"));
        assert_eq!(m.tool_working_directory(), Some(second));
        m.documents[0].path = None;
        assert_eq!(m.tool_working_directory(), Some(first));
    }

    #[test]
    fn standalone_open_files_have_a_working_directory_and_write_access() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("source.rs");
        fs::write(&file, "fn main() {}\n").unwrap();
        let mut m = model();
        m.documents[0].path = Some(file.clone());
        assert_eq!(m.tool_working_directory(), Some(dir.path().to_path_buf()));
        assert!(m.tool_write_allowed(&file, false));
        assert!(!m.tool_write_allowed(&dir.path().join("other.rs"), false));
    }

    #[test]
    fn approvals_survive_reopening_a_project_but_are_not_imported_from_project_files() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("project");
        let external = dir.path().join("external");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&external).unwrap();
        let mut m = model();
        m.settings_path = dir.path().join("settings.json");
        m.settings.project = ProjectConfig::from_root(root);
        let mut profile = m.settings.active_profile();
        profile.directory_grants.insert(m.directory_permission_key(), vec![external.clone()]);
        m.settings.save_active_profile(profile);
        let project_file = dir.path().join("project.umbra");
        m.save_umbra_project(&project_file).unwrap();
        m.open_umbra_project(&project_file).unwrap();
        assert_eq!(m.saved_tool_directories(), vec![external]);
        let mut fresh = model();
        fresh.settings_path = dir.path().join("fresh-settings.json");
        fresh.open_umbra_project(&project_file).unwrap();
        assert!(fresh.saved_tool_directories().is_empty());
    }

    #[test]
    fn saved_directory_permissions_are_project_scoped_and_persisted() {
        let dir = tempdir().unwrap();
        let first = dir.path().join("Project");
        let second = dir.path().join("project");
        let external = dir.path().join("Shared assets");
        for path in [&first, &second, &external] { fs::create_dir_all(path).unwrap(); }
        let mut m = model();
        m.settings.project = ProjectConfig::from_root(first.clone());
        let mut profile = m.settings.active_profile();
        profile.directory_grants.insert(m.directory_permission_key(), vec![external.clone()]);
        m.settings.save_active_profile(profile);
        m.settings = serde_json::from_str(&serde_json::to_string(&m.settings).unwrap()).unwrap();
        assert!(m.tool_write_allowed(&external.join("new/file.txt"), false));
        m.settings.project = ProjectConfig::from_root(second);
        assert!(m.saved_tool_directories().is_empty());
        assert!(!m.tool_write_allowed(&external.join("new/file.txt"), false));
        m.settings.project = ProjectConfig::from_root(first);
        assert_eq!(m.saved_tool_directories(), vec![external]);
    }

    #[test]
    fn duplicate_open_reuses_existing_tab() {
        let dir = tempdir().unwrap();
        let p = dir.path().join("a.rs");
        fs::write(&p, "fn main(){}\n").unwrap();
        let mut m = model();
        m.open_document(&p).unwrap();
        m.open_document(&p).unwrap();
        assert_eq!(m.documents.len(), 1);
    }

    #[test]
    fn literal_replace_all_is_case_sensitive_when_requested() {
        let mut m = model();
        m.sync_active_text("foo Foo foo".into()).unwrap();
        let n = m.replace_all("foo", "bar", FindOptions { case_sensitive: true, regex: false, whole_word: false }).unwrap();
        assert_eq!(n, 2);
        assert_eq!(m.active_document().unwrap().text, "bar Foo bar");
    }

    #[test]
    fn whole_word_does_not_match_substrings() {
        let mut m = model();
        m.sync_active_text("cat scatter cat".into()).unwrap();
        let hits = m.find_all("cat", FindOptions { case_sensitive: true, regex: false, whole_word: true }).unwrap();
        assert_eq!(hits.len(), 2);
    }

    #[test]
    fn invalid_regex_is_reported() {
        let m = model();
        assert!(m.find_all("(", FindOptions { case_sensitive: true, regex: true, whole_word: false }).is_err());
    }

    #[test]
    fn failed_save_as_does_not_change_document_path() {
        let dir = tempdir().unwrap();
        let mut m = model();
        m.sync_active_text("fn a(){}".into()).unwrap();
        assert!(m.save_active_as(dir.path()).is_err());
        assert!(m.active_document().unwrap().path.is_none());
    }

    #[test]
    fn command_edits_refresh_clean_tabs_and_preserve_conflicting_drafts() {
        let dir = tempdir().unwrap();
        let launch = dir.path().join("launch.py");
        let other = dir.path().join("browse.py");
        let mut app = model();
        app.settings.autosave_recovery = false;
        for path in [&launch, &other] {
            fs::write(path, "\"\"\"Old header\"\"\"\n").unwrap();
            app.open_document(path).unwrap();
        }
        app.sync_active_text("# My draft\n".into()).unwrap();
        let id = app.documents[0].id;
        app.documents[0].set_manual_language("Plain Text".into());
        for path in [&launch, &other] {
            fs::write(path, "# New header\r\ndef updated(): pass\r\n").unwrap();
            // Replacing a file can also move its modification time backwards.
            let stamp = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
            fs::File::options().write(true).open(path).unwrap().set_modified(stamp).unwrap();
        }

        let previous = app.refresh_clean_document(0).unwrap().unwrap();
        assert_eq!(previous.text, "\"\"\"Old header\"\"\"\n");
        assert_eq!(app.active_index(), 1);
        let doc = &app.documents[0];
        assert_eq!(doc.id, id);
        assert_eq!(doc.language, "Plain Text");
        assert_eq!(doc.line_ending, crate::document::LineEnding::CrLf);
        assert!(!doc.dirty && !doc.changed_externally());
        assert_eq!(app.current_file_text(&launch).unwrap(), "# New header\ndef updated(): pass\n");
        assert_eq!(app.agent_open_code_file(&launch, CodeLookup::Outline)["symbols"][0]["name"], "updated");
        assert!(app.refresh_clean_document(0).unwrap().is_none());

        assert!(app.refresh_clean_document(1).unwrap().is_none());
        assert!(app.active_document().unwrap().needs_overwrite_confirmation());
        assert!(app.apply_ai_edit(&other, "overwrite".into(), true).is_err());
        assert!(app.save_dirty_in_scope(dir.path()).is_err());
        assert_eq!(app.current_file_text(&other).unwrap(), "# My draft\n");
        assert_eq!(fs::read_to_string(&other).unwrap(), "# New header\r\ndef updated(): pass\r\n");
    }

    #[test]
    fn clean_saves_preserve_timestamps_and_external_edits() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("original.txt");
        fs::write(&path, "original").unwrap();
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
        fs::File::options().write(true).open(&path).unwrap().set_modified(old).unwrap();
        let mut app = model();
        app.open_document(&path).unwrap();
        app.sync_active_text("original".into()).unwrap();
        app.save_active().unwrap();
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), old);

        fs::write(&path, "external").unwrap();
        assert!(!app.active_document().unwrap().needs_overwrite_confirmation());
        app.save_active().unwrap();
        app.save_document_at(0).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "external");
        app.sync_active_text("edited".into()).unwrap();
        assert!(app.active_document().unwrap().needs_overwrite_confirmation());
    }

    #[test]
    fn mixed_save_skips_clean_file_and_save_as_still_copies_it() {
        let dir = tempdir().unwrap();
        let mut app = model();
        let first = dir.path().join("first.txt");
        let second = dir.path().join("second.txt");
        let copy = dir.path().join("copy.txt");
        fs::write(&first, "first").unwrap();
        fs::write(&second, "second").unwrap();
        app.open_document(&first).unwrap();
        app.open_document(&second).unwrap();
        fs::remove_file(&second).unwrap();
        app.sync_text_at(0, "updated".into()).unwrap();
        app.save_user_files(&[0, 1]).unwrap();
        assert_eq!(fs::read_to_string(first).unwrap(), "updated");
        assert!(!second.exists());
        assert!(!app.has_dirty_documents());
        app.save_active_as(&copy).unwrap();
        assert_eq!(fs::read_to_string(copy).unwrap(), "second");
    }

    #[test]
    fn save_without_a_path_fails_without_clearing_dirty_state() {
        let mut m = model();
        m.sync_active_text("changed".into()).unwrap();
        assert!(m.save_active().is_err());
        assert!(m.active_document().unwrap().dirty);
        assert!(m.active_document().unwrap().path.is_none());
    }

    #[test]
    fn save_as_removes_old_graph_path() {
        let dir = tempdir().unwrap();
        let first = dir.path().join("first.rs");
        let second = dir.path().join("second.rs");
        let mut m = model();
        m.sync_active_text("fn a(){}".into()).unwrap();
        m.save_active_as(&first).unwrap();
        m.save_active_as(&second).unwrap();
        assert_eq!(m.active_document().unwrap().path.as_ref(), Some(&second));
        let snap = m.graph.snapshot();
        let names = snap.module_names();
        assert_eq!(names.len(), 1);
        assert_eq!(snap.module_path(&names[0]), Some(second.as_path()));
    }

    #[test]
    fn literal_replacement_preserves_dollars_and_word_boundaries() {
        let mut m = model();
        m.sync_active_text("α café CAFÉ caféine".into()).unwrap();
        let options = FindOptions { case_sensitive: false, regex: false, whole_word: true };
        assert_eq!(m.replace_all("café", "$1 $$", options).unwrap(), 2);
        assert_eq!(m.active_document().unwrap().text, "α $1 $$ $1 $$ caféine");
    }

    #[test]
    fn regex_capture_replacement_works() {
        let mut m = model();
        m.sync_active_text("abc-123".into()).unwrap();
        let n = m.replace_all(r"([a-z]+)-(\d+)", "$2:$1", FindOptions { case_sensitive: true, regex: true, whole_word: false }).unwrap();
        assert_eq!(n, 1);
        assert_eq!(m.active_document().unwrap().text, "123:abc");
    }

    #[test]
    fn saving_multiple_tabs_preserves_selection_and_graph_snapshots() {
        let dir = tempdir().unwrap();
        let mut m = model();
        let first = dir.path().join("a.rs");
        let second = dir.path().join("b.rs");
        fs::write(&first, "fn first() {}").unwrap();
        fs::write(&second, "fn second() {}").unwrap();
        m.open_document(&first).unwrap();
        m.open_document(&second).unwrap();
        m.refresh_graph_buffers();
        let old = m.graph_snapshot();
        m.sync_text_at(0, "fn changed() {}".into()).unwrap();
        m.sync_text_at(1, "fn other() {}".into()).unwrap();
        m.save_user_files(&[0, 1]).unwrap();
        assert_eq!(m.active_index(), 1);
        assert!(!m.has_dirty_documents());
        assert_eq!(fs::read_to_string(&first).unwrap(), "fn changed() {}");
        assert_eq!(fs::read_to_string(&second).unwrap(), "fn other() {}");
        assert_eq!(old.find_definitions("first").len(), 1);
        assert!(old.find_definitions("changed").is_empty());
        let new = m.graph_snapshot();
        assert_eq!(new.find_definitions("changed").len(), 1);
        assert_eq!(new.find_definitions("other").len(), 1);
        assert!(new.find_definitions("first").is_empty());
    }

    #[test]
    fn failed_batch_keeps_unwritten_tabs_dirty() {
        let dir = tempdir().unwrap();
        let mut m = model();
        let first = dir.path().join("a.txt");
        m.save_active_as(&first).unwrap();
        m.sync_active_text("written".into()).unwrap();
        m.new_document();
        m.active_document_mut().unwrap().path = Some(dir.path().to_owned());
        m.sync_active_text("unsaved".into()).unwrap();
        m.new_document();
        m.sync_active_text("untitled".into()).unwrap();
        assert!(m.save_user_files(&[0, 1, 2]).is_err());
        assert_eq!(fs::read_to_string(&first).unwrap(), "written");
        assert!(!m.documents()[0].dirty);
        assert!(m.documents()[1].dirty && m.documents()[2].dirty);
        assert!(m.save_document_as(2, &first).is_err());
        assert_eq!(fs::read_to_string(&first).unwrap(), "written");
        m.save_document_as(2, &dir.path().join("new.txt")).unwrap();
        assert!(!m.documents()[2].dirty);
    }

    #[test]
    fn discarded_recovered_file_does_not_return_on_next_launch() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("zombie.py");
        fs::write(&file, "clean on disk\n").unwrap();

        // Simulate a leftover recovery snapshot from a prior session with an old tab ID.
        let mut stale = EditorDocument::open(777, &file).unwrap();
        stale.set_text("discarded edits\n".into());
        session::write_recovery(&stale).unwrap();
        session::flush_recovery();

        // First relaunch restores the snapshot and migrates it off the old ID (777).
        let mut first = model();
        first.settings.autosave_recovery = true;
        first.restore_recovery().unwrap();
        assert!(session::read_recovery_by_id(777).is_none());
        let idx = first.open_index(&file).expect("recovered file should open");
        assert!(first.documents()[idx].dirty);
        assert_eq!(first.documents()[idx].text, "discarded edits\n");

        // User discards changes by closing the tab and exits.
        first.close_document_at(idx).unwrap();
        first.flush_on_exit();

        // Next launch must NOT bring the discarded file or edits back.
        let mut second = model();
        second.settings.autosave_recovery = true;
        second.restore_recovery().unwrap();
        assert!(second.open_index(&file).is_none());
    }
}
