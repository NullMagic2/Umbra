use super::{
    agent_panel::AgentPanel,
    capture_screen_png,
    capture_window_png,
    confirm_tool_permission,
    confirm_yes_no,
    confirm_yes_no_cancel,
    dialogs::{self, FindDialogAction, FindDialogRequest},
    editor,
    menu::{self, *},
    pick_folder,
    pick_image_file,
    pick_open_file,
    pick_open_umbra_project,
    pick_save_file,
    pick_save_umbra_project,
    project_tree::{ProjectTree, TreeItemPayload},
    prompt_text,
    selection_toolbar::{SelectionToolbar, ToolbarAction},
    show_about_dialog,
    show_error,
    show_info,
    show_localized_error,
    show_model_load_dialog,
    tabs::EditorTabs,
    validation_panel::ValidationPanel,
    UiPalette,
};
use crate::agent::{
    self, AgentClient, AgentError, AgentEvent, ConversationHistory, EditProposal,
    EditorAgentContext, FocusedEditAction, ModelInfo,
};
use crate::app::{AppModel, FindOptions};
use crate::codegraph_service::{CodeGraphService, CodeGraphSnapshot, IndexSummary};
use crate::editor_logic::{self, Selection};
use crate::i18n::tr;
use crate::project::ProjectConfig;
use crate::settings::{AiProvider, IndentMode, ToolExecutionMode, UiAppearance, UiLanguage};
use crate::syntax::{SyntaxEngine, SyntaxWorkerPool};
use crate::tools::{self, AppToolRequest, ImageAttachment, ToolOutput};
use crate::validation::{ValidationCriterion, ValidationFinding};
use serde_json::json;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Mutex,
};
use std::thread;
use std::time::{Duration, Instant};
use wxdragon::prelude::*;

const MAX_AI_UNDO_ENTRIES: usize = 100;
const SYMBOL_REFRESH_DEBOUNCE: Duration = Duration::from_millis(500);

// Project tree right-click actions (popup menu ids).
const ID_TREE_EXPLAIN: Id = 1500;
const ID_TREE_REFACTOR: Id = 1501;
const ID_TREE_LEAKS: Id = 1502;
const ID_TREE_REPORT_OPEN: Id = 1503;
const ID_TREE_REPORT_NEW: Id = 1504;

// AI panel right-click context menu ids.
const ID_AGENT_OUT_COPY: Id = 1510;
const ID_AGENT_OUT_COPY_ALL: Id = 1511;
const ID_AGENT_OUT_SELECT_ALL: Id = 1512;
const ID_AGENT_IN_CUT: Id = 1513;
const ID_AGENT_IN_COPY: Id = 1514;
const ID_AGENT_IN_PASTE: Id = 1515;
const ID_AGENT_IN_SELECT_ALL: Id = 1516;

/// The project folder that owns `file`: the deepest enabled project folder containing it, else
/// the project root, else the file's own folder. Without a file: the project root or first
/// project folder.
fn project_dir_for(settings: &crate::settings::Settings, file: Option<&std::path::Path>) -> Option<PathBuf> {
    let folders: Vec<PathBuf> = settings
        .project
        .enabled_entries()
        .filter(|e| e.kind == crate::project::ProjectEntryKind::Folder && e.path.is_dir())
        .map(|e| e.path.clone())
        .collect();
    match file {
        Some(file) => folders
            .iter()
            .filter(|dir| file.starts_with(dir))
            .max_by_key(|dir| dir.components().count())
            .cloned()
            .or_else(|| settings.project_root.clone().filter(|root| file.starts_with(root)))
            .or_else(|| file.parent().map(PathBuf::from)),
        None => settings.project_root.clone().or_else(|| folders.first().cloned()),
    }
}

/// Opens a report's rendered HTML in the default browser.
fn open_report_in_browser(json: &std::path::Path) -> bool {
    let html = crate::reports::html_path_for(json);
    wxdragon::utils::launch_default_application(&html.to_string_lossy())
}

thread_local! {
    /// Editors with a change still to be handled (see `bind_editor_events`).
    static DEFERRED_CHANGES: RefCell<std::collections::HashSet<usize>> = RefCell::new(std::collections::HashSet::new());
    static UI: RefCell<Option<Rc<RefCell<UiController>>>> = const { RefCell::new(None) };
}

fn get_ui() -> Option<Rc<RefCell<UiController>>> {
    UI.with(|slot| slot.borrow().clone())
}

fn with_ui<R>(f: impl FnOnce(&mut UiController) -> R) -> Option<R> {
    let ctrl = get_ui()?;
    ctrl.try_borrow_mut().ok().map(|mut ui| f(&mut ui))
}

fn run_on_ui(f: impl FnOnce() + Send + 'static) {
    wxdragon::call_after(Box::new(f));
    wxdragon::wake_up_idle();
}

enum AsyncModels {
    Models {
        provider: AiProvider,
        base_url: String,
        models: Vec<ModelInfo>,
    },
    NeedsKey {
        provider: AiProvider,
        base_url: String,
        message: String,
    },
    Error {
        provider: AiProvider,
        message: String,
    },
}

/// Coalescing single-flight bridge from background AI threads to the wx UI thread.
///
/// Adjacent `Reasoning`, `Delta`, and `Progress` events are merged in place inside the queue,
/// and at most ONE `call_after` callback is ever scheduled at a time. This prevents rapid LLM
/// streams from flooding `wxdragon`'s main-thread queue or starving paint/input/cancel events.
struct StreamBatcher {
    forward_deltas: bool,
    queue: Arc<Mutex<VecDeque<AgentEvent>>>,
    scheduled: Arc<AtomicBool>,
}

impl StreamBatcher {
    fn new(forward_deltas: bool) -> Self {
        Self {
            forward_deltas,
            queue: Arc::new(Mutex::new(VecDeque::new())),
            scheduled: Arc::new(AtomicBool::new(false)),
        }
    }

    fn push(&mut self, event: AgentEvent) {
        if !self.forward_deltas && matches!(event, AgentEvent::Delta(_)) {
            return;
        }
        if let Ok(mut q) = self.queue.lock() {
            match (q.back_mut(), event) {
                (Some(AgentEvent::Reasoning(prev)), AgentEvent::Reasoning(chunk)) => {
                    prev.push_str(&chunk);
                }
                (Some(AgentEvent::Delta(prev)), AgentEvent::Delta(chunk)) => {
                    prev.push_str(&chunk);
                }
                (Some(AgentEvent::Progress(prev)), AgentEvent::Progress(msg)) => {
                    *prev = msg;
                }
                (_, ev) => q.push_back(ev),
            }
        }
        self.schedule_drain();
    }

    fn flush(&mut self) {
        self.schedule_drain();
    }

    fn schedule_drain(&self) {
        if self.scheduled.swap(true, Ordering::AcqRel) {
            return;
        }
        let queue = Arc::clone(&self.queue);
        let scheduled = Arc::clone(&self.scheduled);
        run_on_ui(move || {
            drain_stream_queue(queue, scheduled);
        });
    }
}

fn drain_stream_queue(queue: Arc<Mutex<VecDeque<AgentEvent>>>, scheduled: Arc<AtomicBool>) {
    let events: Vec<AgentEvent> = queue
        .lock()
        .map(|mut q| q.drain(..).collect())
        .unwrap_or_default();
    scheduled.store(false, Ordering::Release);

    if !events.is_empty() {
        with_ui(|ui| {
            let mut status_update: Option<String> = None;
            let mut forwarded = Vec::with_capacity(events.len());
            for ev in events {
                match ev {
                    AgentEvent::MilestoneProgress(update) => {
                        ui.show_milestone_progress(update);
                    }
                    AgentEvent::ValidationFindings(findings) => {
                        ui.apply_validation_findings(findings);
                    }
                    AgentEvent::ReportSaved(path) => {
                        status_update = Some(format!("Report saved: {}", path.display()));
                        forwarded.push(AgentEvent::ReportSaved(path));
                    }
                    AgentEvent::Progress(msg) => {
                        if let Some(view) = &ui.progress_view { view.set_activity(&msg); }
                        if msg.starts_with("Compiling")
                            || msg.starts_with("Profiling")
                            || msg.starts_with("Debugging")
                            || msg.starts_with("Running command")
                            || msg.starts_with("Compiler ")
                            || msg.starts_with("Profiler ")
                            || msg.starts_with("Debugger ")
                            || msg.starts_with("Waiting for AI")
                        {
                            status_update = Some(msg.clone());
                        }
                        forwarded.push(AgentEvent::Progress(msg));
                    }
                    AgentEvent::ToolStarted { name, args } => {
                        if name != "update_progress" {
                            if let Some(view) = &ui.progress_view {
                                view.set_activity(&agent::tool_running_label(&name, 0));
                            }
                        }
                        forwarded.push(AgentEvent::ToolStarted { name, args });
                    }
                    AgentEvent::ToolFinished {
                        name,
                        ok,
                        elapsed_secs,
                        summary,
                    } => {
                        if name != "update_progress" {
                            if let Some(view) = &ui.progress_view {
                                view.set_activity(summary.as_deref().unwrap_or(if ok { "Step finished. Waiting for AI…" } else { "Step failed. Waiting for AI…" }));
                            }
                        }
                        if matches!(name.as_str(), "compile" | "profile" | "debug" | "run_command") {
                            let status_msg = summary.clone().unwrap_or_else(|| {
                                let label = match name.as_str() {
                                    "compile" => "Compiling",
                                    "profile" => "Profiling",
                                    "debug" => "Debugging",
                                    _ => "Command",
                                };
                                let state = if ok { "finished" } else { "failed" };
                                format!("{label} {state} ({elapsed_secs}s)")
                            });
                            status_update = Some(status_msg);
                        }
                        forwarded.push(AgentEvent::ToolFinished {
                            name,
                            ok,
                            elapsed_secs,
                            summary,
                        });
                    }
                    other => forwarded.push(other),
                }
            }
            if let Some(status) = status_update {
                ui.set_status(&status);
            }
            if !forwarded.is_empty() {
                ui.agent.stream_events_batch(forwarded);
            }
        });
    }

    // If new events arrived while we were rendering, schedule one follow-up pass.
    let has_more = queue.lock().map(|q| !q.is_empty()).unwrap_or(false);
    if has_more && !scheduled.swap(true, Ordering::AcqRel) {
        run_on_ui(move || {
            drain_stream_queue(queue, scheduled);
        });
    }
}

struct UiController {
    progress_view: Option<super::progress_view::ProgressView>,
    /// Temporary directory grants, paired with the exact project identity.
    task_directory_grants: Vec<(String, PathBuf)>,
    frame: Frame,
    status_bar: StatusBar,
    outer_split: SplitterWindow,
    inner_split: SplitterWindow,
    editor_val_split: SplitterWindow,
    tabs: EditorTabs,
    editors: Vec<StyledTextCtrl>,
    editor_revisions: Vec<u64>,
    /// AI edits that Ctrl+Z / Ctrl+Y can undo / redo while the focus is outside the editor.
    ai_undo: Vec<AiEdit>,
    ai_redo: Vec<AiEdit>,
    /// The lines around the last AI edit, numbered (returned to the model).
    last_edit_preview: String,
    project_tree: ProjectTree,
    validation_panel: ValidationPanel,
    selection_toolbar: SelectionToolbar,
    agent: AgentPanel,
    syntax_pool: SyntaxWorkerPool,
    model: Arc<Mutex<AppModel>>,
    models: Vec<ModelInfo>,
    project_visible: bool,
    agent_visible: bool,
    validation_visible: bool,
    initial_layout_applied: bool,
    loading_editor: bool,
    index_busy: bool,
    auto_indexed_key: Option<String>,
    last_tree_scope: Option<String>,
    frame_active: bool,
    preferences_window: Option<Dialog>,
    pending_symbol_refresh: Option<(PathBuf, String, u64, Instant)>,
    symbol_refresh_gen: u64,
    last_pointer_client: Option<Point>,
    /// The project tree item whose right-click menu is open.
    tree_context: Option<TreeItemPayload>,
    /// Open workflow report windows.
    report_views: Vec<super::report_view::ReportView>,
    /// Message waiting to be sent immediately as soon as an interrupted agent turn unwinds.
    pending_force_send: Option<(String, String, Vec<ImageAttachment>)>,
    last_ui_activity: Instant,
    toolbar_armed: bool,
    _tick_timer: Timer<Frame>,
}

impl UiController {
    fn show_milestone_progress(&mut self, update: crate::milestone_progress::ProgressUpdate) {
        if !self.agent.busy { return; }
        if self.progress_view.is_none() {
            let view = super::progress_view::ProgressView::create(&self.frame);
            view.stop_btn.on_click(|_| {
                with_ui(|ui| {
                    ui.pending_force_send = None;
                    ui.agent.cancel();
                    if let Some(view) = &ui.progress_view { view.set_activity("Cancelling…"); }
                    ui.set_status("Cancelling agent request…");
                });
            });
            let palette = self.model.lock().map(|m| UiPalette::for_appearance(m.settings.appearance))
                .unwrap_or_else(|_| UiPalette::light());
            view.apply_colors(palette.panel_bg, palette.text_fg);
            self.progress_view = Some(view);
        }
        if let Some(view) = &mut self.progress_view { view.update(update); }
    }

    fn authorize_tool_path(&mut self, path: PathBuf, directory: bool, reason: &str) -> Result<serde_json::Value, String> {
        let path = crate::directory_access::normalize(&path).map_err(|e| e.to_string())?;
        if directory && path.is_file() {
            return Err(format!("{} is a file, not a directory.", path.display()));
        }
        let (key, allowed, can_remember) = {
            let m = self.model.lock().map_err(|_| "editor state lock poisoned".to_owned())?;
            (m.directory_permission_key(), m.tool_write_allowed(&path, directory), m.has_open_project())
        };
        if allowed || self.task_directory_grants.iter()
            .any(|(project, root)| project == &key && crate::directory_access::contains(root, &path)) {
            return Ok(json!({"ok": true, "allowed": true, "path": path}));
        }
        let requested = if directory { path.clone() } else {
            path.parent().ok_or("The file has no parent directory.")?.to_path_buf()
        };
        let Some(remember) = super::confirm_directory_access(&self.frame, &requested, reason, can_remember) else {
            return Ok(json!({"ok": false, "allowed": false, "status": "denied", "path": requested}));
        };
        if remember {
            let mut m = self.model.lock().map_err(|_| "editor state lock poisoned".to_owned())?;
            if m.directory_permission_key() != key {
                return Err("The project changed while permission was being requested. Retry for the current project.".into());
            }
            let previous = m.settings.active_profile();
            let mut profile = previous.clone();
            let grants = profile.directory_grants.entry(key.clone()).or_default();
            if !grants.contains(&requested) { grants.push(requested.clone()); }
            m.settings.save_active_profile(profile);
            if let Err(e) = m.save_settings() {
                m.settings.save_active_profile(previous);
                return Err(format!("Could not save the project directory permission: {e}"));
            }
        } else {
            self.task_directory_grants.push((key, requested.clone()));
        }
        Ok(json!({"ok": true, "allowed": true, "path": requested, "remembered_for_project": remember}))
    }

    fn active_editor(&self) -> Option<StyledTextCtrl> {
        let index = self.model.lock().ok().map(|m| m.active_index())?;
        self.editors.get(index).copied()
    }

    fn sync_active_editor(&mut self) -> Result<(), String> {
        let Some(stc) = self.active_editor() else {
            return Ok(());
        };
        let text = stc.get_text();
        let mut m = self
            .model
            .lock()
            .map_err(|_| "Internal editor state lock is poisoned.".to_owned())?;
        m.sync_active_text(text).map_err(|e| e.to_string())
    }

    fn apply_ui_appearance_and_language(&mut self, appearance: UiAppearance, lang: UiLanguage) {
        let palette = UiPalette::for_appearance(appearance);
        self.frame.set_background_color(palette.window_bg);
        if let Some(view) = &self.progress_view { view.apply_colors(palette.panel_bg, palette.text_fg); }
        self.tabs.apply_palette(palette);
        self.project_tree.apply_palette(palette);
        self.project_tree.set_header_label(tr(lang, "panel.project"));
        self.validation_panel.apply_palette(palette);
        self.validation_panel.apply_language(lang);
        self.selection_toolbar.apply_palette(palette);
        self.selection_toolbar.apply_language(lang);
        self.agent.apply_palette(palette);
        self.agent.apply_language(lang);
        self.rebuild_menu();
        self.frame.refresh(true, None);
    }

    fn rebuild_tabs(&mut self) {
        self.loading_editor = true;
        self.selection_toolbar.hide();
        self.tabs.clear();
        self.editors.clear();
        self.editor_revisions.clear();
        // New editors start without undo history.
        self.ai_undo.clear();
        self.ai_redo.clear();

        let (docs, active, settings) = match self.model.lock() {
            Ok(m) => (
                m.documents()
                    .iter()
                    .map(|d| (d.display_name(), d.text.clone(), d.language.clone()))
                    .collect::<Vec<_>>(),
                m.active_index(),
                m.settings.clone(),
            ),
            Err(_) => {
                self.loading_editor = false;
                return;
            }
        };

        for (index, (title, text, language)) in docs.into_iter().enumerate() {
            let stc = editor::create_editor(self.tabs.page_host());
            stc.set_text(&text);
            editor::apply_theme_and_syntax(&stc, &language, &text, &settings);
            stc.empty_undo_buffer();
            bind_editor_events(stc);
            self.tabs.add_page(stc, &title, index == active);
            self.editors.push(stc);
            self.editor_revisions.push(1);
        }

        if let Some(lang) = self
            .model
            .lock()
            .ok()
            .and_then(|m| m.active_document().map(|d| d.language.clone()))
        {
            let theme = SyntaxEngine::theme_for(&settings, &lang);
            self.agent.apply_theme(&theme, &settings.editor_font_face);
        }

        self.loading_editor = false;
        self.update_validation_markers_for_active();
        self.rebuild_menu();
        self.update_title();
        self.update_status();
        // Without a folder/project the tree lists the open files, so follow opens/closes.
        self.refresh_project_tree_if_scope_changed();
    }

    fn refresh_active_editor_from_model(&mut self, preserve_sel: Option<Selection>) {
        let Some(stc) = self.active_editor() else { return };
        let (text, language, settings) = match self.model.lock() {
            Ok(m) => match m.active_document() {
                Some(d) => (d.text.clone(), d.language.clone(), m.settings.clone()),
                None => return,
            },
            Err(_) => return,
        };
        self.loading_editor = true;
        stc.set_text(&text);
        editor::apply_theme_and_syntax(&stc, &language, &text, &settings);
        if let Some(sel) = preserve_sel {
            editor::set_selection(&stc, sel);
        }
        self.loading_editor = false;
        self.update_active_tab_label();
        self.update_validation_markers_for_active();
        self.update_title();
        self.update_status();
    }

    fn apply_theme_to_all_editors(&mut self) {
        let (docs, active_lang, settings) = match self.model.lock() {
            Ok(m) => (
                m.documents()
                    .iter()
                    .map(|d| (d.language.clone(), d.text.clone()))
                    .collect::<Vec<_>>(),
                m.active_document()
                    .map(|d| d.language.clone())
                    .unwrap_or_else(|| "Plain Text".into()),
                m.settings.clone(),
            ),
            Err(_) => return,
        };
        for (stc, (lang, text)) in self.editors.iter().zip(docs.iter()) {
            editor::apply_theme_and_syntax(stc, lang, text, &settings);
            stc.update();
        }
        let theme = SyntaxEngine::theme_for(&settings, &active_lang);
        self.agent.apply_theme(&theme, &settings.editor_font_face);
        self.agent.output.update();
        self.update_validation_markers_for_active();
        self.frame.refresh(true, None);
        self.frame.update();
    }

    fn preview_theme(
        &mut self,
        edited_lang: &str,
        edited_theme: &crate::syntax::Theme,
        active_themes: &std::collections::HashMap<String, String>,
    ) {
        let (docs, active_idx, mut settings) = match self.model.lock() {
            Ok(m) => (
                m.documents()
                    .iter()
                    .map(|d| (d.language.clone(), d.text.clone(), d.path.is_none()))
                    .collect::<Vec<_>>(),
                m.active_index(),
                m.settings.clone(),
            ),
            Err(_) => return,
        };
        settings.active_themes = active_themes.clone();
        let edited_key = crate::theme_store::canonical_key_for_language(edited_lang);

        for (idx, (stc, (lang, text, is_untitled))) in
            self.editors.iter().zip(docs.iter()).enumerate()
        {
            let matches_lang = crate::theme_store::canonical_key_for_language(lang) == edited_key;
            if matches_lang || idx == active_idx {
                let effective_lang = if idx == active_idx && *is_untitled {
                    edited_lang
                } else {
                    lang.as_str()
                };
                editor::apply_theme(stc, edited_theme, &settings);
                editor::apply_syntax_only(stc, effective_lang, text, edited_theme);
                stc.refresh(true, None);
                stc.update();
            } else {
                editor::apply_theme_and_syntax(stc, lang, text, &settings);
                stc.update();
            }
        }

        self.agent.apply_theme(edited_theme, &settings.editor_font_face);
        self.agent.output.update();
        self.agent.panel.refresh(true, None);
        self.agent.panel.update();
        self.frame.refresh(true, None);
        self.frame.update();
    }

    fn on_editor_changed(&mut self, stc: StyledTextCtrl) {
        if self.loading_editor {
            return;
        }
        if self
            .active_editor()
            .is_none_or(|cur| cur.handle_ptr() != stc.handle_ptr())
        {
            return;
        }
        self.note_editor_activity();

        let (was_dirty, prev_lang, active_idx, active_path) = self
            .model
            .lock()
            .ok()
            .and_then(|m| {
                m.active_document()
                    .map(|d| (d.dirty, d.language.clone(), m.active_index(), d.path.clone()))
            })
            .unwrap_or_else(|| (false, String::new(), 0, None));
        if self.sync_active_editor().is_err() {
            return;
        }

        // Editing clears stale validation highlights and advances validation generation
        // so any in-flight validation request for older text is discarded on completion.
        editor::clear_validation_lines(&stc);
        if let Ok(mut m) = self.model.lock() {
            m.validation_generation = m.validation_generation.wrapping_add(1);
        }
        if let Some(path) = active_path {
            self.symbol_refresh_gen = self.symbol_refresh_gen.wrapping_add(1);
            let text_snap = stc.get_text();
            self.pending_symbol_refresh =
                Some((path, text_snap, self.symbol_refresh_gen, Instant::now()));
        }

        let mut agent_theme_update = None;
        if let Ok(m) = self.model.lock() {
            if let Some(doc) = m.active_document() {
                let theme = SyntaxEngine::theme_for(&m.settings, &doc.language);
                if doc.language != prev_lang {
                    editor::apply_theme(&stc, &theme, &m.settings);
                    editor::apply_syntax_only(&stc, &doc.language, &doc.text, &theme);
                    agent_theme_update = Some((theme, m.settings.editor_font_face.clone()));
                } else {
                    let font_size = theme.font_size.unwrap_or(m.settings.editor_font_size).max(6);
                    editor::update_line_number_margin(&stc, m.settings.show_line_numbers, font_size);
                    // Use background syntax worker pool for larger files (>12KB); instant for small files.
                    if doc.text.len() > 12_000 {
                        if let Some(rev) = self.editor_revisions.get_mut(active_idx) {
                            *rev = rev.wrapping_add(1);
                            let r = *rev;
                            if let Some(cached) = self.syntax_pool.request(
                                active_idx as u64,
                                r,
                                &doc.language,
                                &doc.text,
                                &theme,
                            ) {
                                editor::apply_spans(&stc, doc.text.len(), &cached);
                            }
                        }
                    } else {
                        editor::apply_syntax_only(&stc, &doc.language, &doc.text, &theme);
                    }
                }
            }
        }
        if let Some((theme, fallback_face)) = agent_theme_update {
            self.agent.apply_theme(&theme, &fallback_face);
        }
        if !was_dirty {
            self.update_active_tab_label();
            self.update_title();
        }
        self.update_status();
    }

    fn on_tick(&mut self) {
        if let Some(view) = &mut self.progress_view { view.tick(); }
        // 0. Flush any throttled AI transcript streaming update.
        self.agent.flush_dirty_transcript();

        // 1. Poll background ProjectTree directory enumerations
        if let Ok(m) = self.model.lock() {
            let snap = m.graph_snapshot();
            self.project_tree.poll_background_loads(Some(&snap));
        }

        // 2. Poll background syntax highlighting worker pool (discards stale revisions)
        for res in self.syntax_pool.poll() {
            let idx = res.tab_key as usize;
            if self.editor_revisions.get(idx).copied() == Some(res.revision) {
                if let Some(stc) = self.editors.get(idx) {
                    let total = stc.get_length().max(0) as usize;
                    editor::apply_spans(stc, total, &res.spans);
                }
            }
        }

        // 3. 500ms debounced CodeGraph symbol parse on a background worker thread
        if let Some((path, text_snap, rev, when)) = self.pending_symbol_refresh.clone() {
            if when.elapsed() >= SYMBOL_REFRESH_DEBOUNCE {
                self.pending_symbol_refresh = None;
                thread::spawn(move || {
                    let module = crate::codegraph_service::parse_symbols_for_buffer(&path, text_snap);
                    run_on_ui(move || {
                        with_ui(|ui| {
                            if ui.symbol_refresh_gen == rev {
                                ui.project_tree.refresh_symbols_for_path(&path, module.as_ref());
                                if let Ok(mut m) = ui.model.lock() {
                                    m.refresh_graph_buffers();
                                }
                            }
                        });
                    });
                });
            }
        }

        // 4. Floating selection / autocomplete bar near the mouse pointer after an idle delay
        if self.toolbar_armed && !self.agent.busy {
            let idle_ms = self
                .model
                .lock()
                .map(|m| m.settings.selection_toolbar_delay_ms)
                .unwrap_or(700);
            if self.last_ui_activity.elapsed() >= Duration::from_millis(idle_ms) {
                self.toolbar_armed = false;
                if let Some(stc) = self.active_editor() {
                    let sel = editor::selection(&stc);
                    let has_selection = sel.end > sel.start;
                    let has_content = stc.get_length() > 0;
                    // Offer actions while the user is working in this editor: either it holds
                    // keyboard focus in the active main window, or the pointer rests over it
                    // (no click needed). Never while Preferences is open.
                    let preferences_open = self.preferences_window.as_ref().is_some_and(|d| d.is_valid() && d.is_shown());
                    let hovering = self.last_pointer_client;
                    let focused = self.frame_active && stc.has_focus();
                    if !preferences_open && (focused || hovering.is_some()) && (has_selection || has_content) {
                        let editor_bg = self
                            .model
                            .lock()
                            .ok()
                            .and_then(|m| {
                                m.active_document().map(|d| {
                                    let theme = SyntaxEngine::theme_for(&m.settings, &d.language);
                                    super::parse_colour(&theme.background, Colour::rgb(30, 30, 30))
                                })
                            })
                            .unwrap_or(Colour::rgb(30, 30, 30));
                        self.selection_toolbar.show_near(has_selection, &stc, editor_bg, hovering);
                    }
                }
            }
        }
    }

    fn apply_validation_findings(&mut self, findings: Vec<ValidationFinding>) {
        let lang = self
            .model
            .lock()
            .map(|mut m| {
                m.validation_findings = findings.clone();
                m.settings.ui_language
            })
            .unwrap_or_default();
        self.validation_panel.set_findings(findings, lang);
        if !self.validation_visible {
            self.toggle_validation_panel();
        }
        self.update_validation_markers_for_active();
    }

    fn update_validation_markers_for_active(&self) {
        let Some(stc) = self.active_editor() else { return };
        let (file_key, is_dark) = self
            .model
            .lock()
            .ok()
            .and_then(|m| {
                let doc = m.active_document()?;
                let path = doc
                    .path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "Untitled".to_owned());
                let theme = SyntaxEngine::theme_for(&m.settings, &doc.language);
                Some((path, editor::is_dark_hex(&theme.background)))
            })
            .unwrap_or_else(|| ("Untitled".to_owned(), true));
        let lines = self.validation_panel.active_lines_for_file(&file_key);
        editor::set_validation_lines(&stc, &lines, is_dark);
    }

    fn update_active_tab_label(&self) {
        if let Ok(m) = self.model.lock() {
            let idx = m.active_index();
            let title = m
                .active_document()
                .map(|d| d.display_name())
                .unwrap_or_else(|| "Untitled".into());
            self.tabs.set_page_text(idx, &title);
        }
    }

    fn update_title(&self) {
        let name = self
            .model
            .lock()
            .ok()
            .and_then(|m| m.active_document().map(|d| d.display_name()))
            .unwrap_or_else(|| "Umbra".into());
        self.frame.set_title(&format!("{name} — Umbra Code Editor 0.7"));
    }

    /// Hides the floating bar and restarts its idle timer.
    fn note_editor_activity(&mut self) {
        self.selection_toolbar.hide();
        self.last_ui_activity = Instant::now();
        self.toolbar_armed = true;
    }

    fn set_status(&self, message: &str) {
        self.status_bar.set_status_text(message, 0);
    }

    fn update_status(&self) {
        let (line, col) = if let Some(stc) = self.active_editor() {
            let pos = stc.get_current_pos().max(0) as usize;
            let text = stc.get_text();
            editor_logic::line_col(&text, pos)
        } else {
            (1, 1)
        };

        let (message, meta) = self
            .model
            .lock()
            .ok()
            .and_then(|m| {
                m.active_document().map(|d| {
                    (
                        format!("CodeGraph: {} modules", m.graph_module_count()),
                        format!(
                            "Ln {line}, Col {col}   |   {}   |   {}   |   {}",
                            d.encoding.label(),
                            d.language,
                            indent_label(&m.settings.smart_indent)
                        ),
                    )
                })
            })
            .unwrap_or_else(|| ("Ready".into(), format!("Ln {line}, Col {col}")));

        self.status_bar.set_status_text(&message, 0);
        self.status_bar.set_status_text(&meta, 1);
    }

    fn update_provider_label(&self) {
        let label = self
            .model
            .lock()
            .map(|m| m.settings.ai_provider.api_label())
            .unwrap_or("Unsloth Studio API");
        self.agent.provider_label.set_label(label);
        self.agent.panel.layout();
    }

    fn rebuild_menu(&self) {
        if let Ok(m) = self.model.lock() {
            self.frame.set_menu_bar(menu::build_menu_bar(&m));
        }
    }

    /// Rebuilds the project tree only when the project configuration or the fallback folder
    /// (the active file's directory when no project is configured) differs from the last build.
    fn refresh_project_tree_if_scope_changed(&mut self) {
        let key = self.project_tree_scope_key();
        if key != self.last_tree_scope {
            self.refresh_project_tree();
        }
    }

    fn project_tree_scope_key(&self) -> Option<String> {
        serde_json::to_string(&self.effective_project_config()?).ok()
    }

    /// What the project tree shows: the configured folder/project when there is one; otherwise
    /// only the files open in the editor (never their whole parent folder).
    fn effective_project_config(&self) -> Option<ProjectConfig> {
        let m = self.model.lock().ok()?;
        let cfg = &m.settings.project;
        if cfg.enabled_entries().any(|e| e.path.exists()) {
            return Some(cfg.clone());
        }
        let mut files = ProjectConfig {
            exclusions: crate::project::default_exclusions(),
            ..ProjectConfig::default()
        };
        for path in m.documents().iter().filter_map(|d| d.path.as_ref()) {
            if path.is_file() && !files.entries.iter().any(|e| crate::document::same_path(&e.path, path)) {
                files.entries.push(crate::project::ProjectEntry {
                    path: path.clone(),
                    kind: crate::project::ProjectEntryKind::File,
                    enabled: true,
                    recursive: false,
                });
            }
        }
        Some(files)
    }

    fn refresh_project_tree(&mut self) {
        self.last_tree_scope = self.project_tree_scope_key();
        let Some(config) = self.effective_project_config() else { return };
        let Ok(graph) = self.model.lock().map(|m| m.graph_snapshot()) else { return };
        self.project_tree.refresh(&config, Some(&graph));
        self.auto_index_project(&config);
    }

    /// Indexes the folder shown in the project tree with CodeGraph in the background, so every
    /// module gets its symbol outline without a manual Tools → CodeGraph Project run.
    fn auto_index_project(&mut self, config: &ProjectConfig) {
        if self.index_busy || config.enabled_entries().next().is_none() {
            return;
        }
        let cfg = config.clone();
        let key = cfg
            .enabled_entries()
            .map(|e| e.path.display().to_string())
            .collect::<Vec<_>>()
            .join("|");
        if self.auto_indexed_key.as_deref() == Some(key.as_str()) {
            return;
        }
        self.auto_indexed_key = Some(key);
        self.index_busy = true;
        self.set_status("CodeGraph: indexing project in background…");
        thread::spawn(move || {
            let result = AppModel::build_project_index(&cfg).map_err(|e| e.to_string());
            run_on_ui(move || {
                with_ui(|ui| {
                    ui.index_busy = false;
                    match result {
                        Ok((graph, summary)) => {
                            let snap = ui.model.lock().ok().map(|mut m| {
                                m.apply_graph_only(graph);
                                m.graph_snapshot()
                            });
                            if let Some(snap) = snap {
                                ui.project_tree.refresh_all_symbols(&snap);
                            }
                            ui.update_status();
                            if summary.indexed_files > 0 {
                                ui.set_status(&format!(
                                    "CodeGraph finished indexing ({} files)",
                                    summary.indexed_files
                                ));
                            }
                            // Files may have been opened/closed while indexing: catch up.
                            if let Some(cfg) = ui.effective_project_config() {
                                ui.auto_index_project(&cfg);
                            }
                        }
                        Err(e) => {
                            ui.auto_indexed_key = None;
                            ui.set_status(&format!("CodeGraph indexing failed: {e}"));
                        }
                    }
                });
            });
        });
    }

    fn apply_pane_proportions(&self) {
        let total_w = self.outer_split.get_client_size().width;
        if total_w < 400 {
            return;
        }
        let (saved_tree, saved_agent) = self
            .model
            .lock()
            .map(|m| (m.settings.project_pane_width, m.settings.agent_pane_width))
            .unwrap_or((None, None));

        let tree_w = if self.project_visible {
            let max_tree = (total_w - 420).max(120);
            saved_tree
                .unwrap_or_else(|| (total_w * 14 / 100).clamp(150, 280))
                .clamp(120, max_tree)
        } else {
            0
        };
        if self.project_visible {
            self.outer_split.set_sash_position(tree_w, true);
        }

        if self.agent_visible {
            let remaining = (total_w - tree_w).max(400);
            let max_agent = (remaining - 260).max(200);
            let default_agent = (total_w * 25 / 100).clamp(260, 520);
            let agent_w = saved_agent.unwrap_or(default_agent).clamp(200, max_agent);
            let editor_w = (remaining - agent_w).max(260);
            self.inner_split.set_sash_position(editor_w, true);
        }

        if self.validation_visible {
            let h = self.editor_val_split.get_client_size().height;
            if h > 260 {
                self.editor_val_split.set_sash_position((h - 170).max(160), true);
            }
        }
        self.refresh_workspace_layout();
    }

    fn handle_window_resize(&self) {
        let total_w = self.outer_split.get_client_size().width;
        if total_w >= 400 {
            if self.project_visible {
                let max_tree = (total_w - 420).max(120);
                let cur_tree = self.outer_split.sash_position();
                let clamped = cur_tree.clamp(120, max_tree);
                if clamped != cur_tree {
                    self.outer_split.set_sash_position(clamped, true);
                }
            }
            if self.agent_visible {
                let inner_w = self.inner_split.get_client_size().width;
                if inner_w >= 420 {
                    let cur_sash = self.inner_split.sash_position();
                    let clamped = cur_sash.clamp(220, (inner_w - 200).max(220));
                    if clamped != cur_sash {
                        self.inner_split.set_sash_position(clamped, true);
                    }
                }
            }
        }
        self.refresh_workspace_layout();
    }

    fn refresh_workspace_layout(&self) {
        self.outer_split.layout();
        self.inner_split.layout();
        self.editor_val_split.layout();
        self.agent.panel.layout();
        self.outer_split.refresh(true, None);
        self.inner_split.refresh(true, None);
        self.editor_val_split.refresh(true, None);
        self.agent.panel.refresh(true, None);
        self.agent.output.refresh(true, None);
    }

    fn save_window_layout(&self) {
        let size = self.frame.get_size();
        let tree_w = if self.project_visible {
            let pos = self.outer_split.sash_position();
            (pos >= 100).then_some(pos)
        } else {
            None
        };
        let agent_w = if self.agent_visible {
            let inner_w = self.inner_split.get_client_size().width;
            let sash = self.inner_split.sash_position();
            let width = inner_w - sash;
            (width >= 180).then_some(width)
        } else {
            None
        };

        if let Ok(mut m) = self.model.lock() {
            if size.width >= 400 && size.height >= 300 {
                m.settings.window_width = Some(size.width);
                m.settings.window_height = Some(size.height);
            }
            if let Some(w) = tree_w {
                m.settings.project_pane_width = Some(w);
            }
            if let Some(w) = agent_w {
                m.settings.agent_pane_width = Some(w);
            }
            m.settings.project_visible = self.project_visible;
            m.settings.agent_visible = self.agent_visible;
            m.settings.validation_visible = self.validation_visible;
            let _ = m.save_settings();
        }
    }

    fn toggle_project_tree(&mut self) {
        self.save_window_layout();
        self.project_visible = !self.project_visible;
        if self.project_visible {
            self.project_tree.panel.show(true);
            let total_w = self.outer_split.get_client_size().width.max(1000);
            let tree_w = self
                .model
                .lock()
                .ok()
                .and_then(|m| m.settings.project_pane_width)
                .unwrap_or_else(|| (total_w * 14 / 100).clamp(150, 280));
            self.outer_split
                .split_vertically(&self.project_tree.panel, &self.inner_split, tree_w);
        } else {
            self.outer_split.unsplit(Some(&self.project_tree.panel));
        }
        self.apply_pane_proportions();
        self.save_window_layout();
        self.rebuild_menu();
    }

    fn toggle_agent_panel(&mut self) {
        self.save_window_layout();
        self.agent_visible = !self.agent_visible;
        if self.agent_visible {
            self.agent.panel.show(true);
            let inner_w = self.inner_split.get_client_size().width.max(800);
            let agent_w = self
                .model
                .lock()
                .ok()
                .and_then(|m| m.settings.agent_pane_width)
                .unwrap_or_else(|| (inner_w * 25 / 100).clamp(260, 520));
            let sash = (inner_w - agent_w).max(260);
            self.inner_split
                .split_vertically(&self.editor_val_split, &self.agent.panel, sash);
            self.apply_pane_proportions();
        } else {
            self.inner_split.unsplit(Some(&self.agent.panel));
        }
        self.save_window_layout();
        self.rebuild_menu();
    }

    fn toggle_validation_panel(&mut self) {
        self.validation_visible = !self.validation_visible;
        if self.validation_visible {
            self.validation_panel.panel.show(true);
            let h = self.editor_val_split.get_client_size().height.max(400);
            self.editor_val_split.split_horizontally(
                &self.tabs.panel,
                &self.validation_panel.panel,
                (h - 170).max(160),
            );
        } else {
            self.editor_val_split
                .unsplit(Some(&self.validation_panel.panel));
        }
        self.save_window_layout();
        self.rebuild_menu();
    }

    fn toggle_line_numbers(&mut self) {
        if let Ok(mut m) = self.model.lock() {
            m.settings.show_line_numbers = !m.settings.show_line_numbers;
            let _ = m.save_settings();
        }
        self.apply_theme_to_all_editors();
        self.rebuild_menu();
    }

    fn refresh_models_async(&mut self) {
        let provider = self
            .model
            .lock()
            .map(|m| m.settings.ai_provider)
            .unwrap_or_default();
        self.set_status(&format!("Detecting {}…", provider.label()));
        let model = self.model.clone();
        thread::spawn(move || {
            let settings = match model.lock() {
                Ok(m) => m.settings.clone(),
                Err(_) => {
                    run_on_ui(move || {
                        with_ui(|ui| {
                            ui.models_ready(AsyncModels::Error {
                                provider,
                                message: "Internal editor state lock is poisoned.".into(),
                            })
                        });
                    });
                    return;
                }
            };
            let active_provider = settings.ai_provider;
            let result = match AgentClient::discover(
                active_provider,
                settings.active_ai_url().to_owned(),
                Some(settings.active_ai_api_key().to_owned()),
                settings.ai_temperature,
            ) {
                Ok(client) => {
                    let base = client.base_url().to_owned();
                    match client.list_models() {
                        Ok(models) => AsyncModels::Models {
                            provider: active_provider,
                            base_url: base,
                            models,
                        },
                        Err(AgentError::AuthenticationRequired { message, .. }) => {
                            AsyncModels::NeedsKey {
                                provider: active_provider,
                                base_url: base,
                                message,
                            }
                        }
                        Err(e) => AsyncModels::Error {
                            provider: active_provider,
                            message: format!(
                                "{} detected at {base}, but model discovery failed: {e}",
                                active_provider.label()
                            ),
                        },
                    }
                }
                Err(e) => AsyncModels::Error {
                    provider: active_provider,
                    message: e.to_string(),
                },
            };
            run_on_ui(move || {
                with_ui(|ui| ui.models_ready(result));
            });
        });
    }

    fn models_ready(&mut self, result: AsyncModels) {
        let current_provider = self
            .model
            .lock()
            .map(|m| m.settings.ai_provider)
            .unwrap_or_default();
        self.agent.model_choice.clear();
        match result {
            AsyncModels::Models {
                provider,
                base_url,
                models,
            } => {
                if provider != current_provider {
                    return;
                }
                if let Ok(mut m) = self.model.lock() {
                    if m.settings.active_ai_url() != base_url {
                        m.settings.set_active_ai_url(base_url.clone());
                        let _ = m.save_settings();
                    }
                }
                self.models = models;
                for info in &self.models {
                    self.agent.model_choice.append(&info.id);
                }
                let configured = self
                    .model
                    .lock()
                    .ok()
                    .and_then(|m| m.settings.active_model_key().map(str::to_owned));
                let matched = configured
                    .as_ref()
                    .and_then(|n| self.models.iter().position(|v| v.id == *n));
                let selected = matched.or_else(|| self.models.iter().position(|model|model.loaded)).or_else(|| (!self.models.is_empty()).then_some(0));
                if let Some(i) = selected {
                    self.agent.model_choice.set_selection(i as u32);
                    let supports_vision = self.models[i].supports_vision;
                    self.agent.set_vision_enabled(supports_vision);
                    if matched.is_none() {
                        self.select_model(i);
                    }
                } else {
                    self.agent.set_vision_enabled(false);
                }
                self.set_status(&format!(
                    "{} detected at {base_url}: {} model(s) available",
                    provider.label(),
                    self.models.len()
                ));
            }
            AsyncModels::NeedsKey {
                provider,
                base_url,
                message,
            } => {
                if provider != current_provider {
                    return;
                }
                self.models.clear();
                self.agent.set_vision_enabled(false);
                if let Ok(mut m) = self.model.lock() {
                    if m.settings.active_ai_url() != base_url {
                        m.settings.set_active_ai_url(base_url);
                        let _ = m.save_settings();
                    }
                }
                self.set_status(&message);
            }
            AsyncModels::Error { provider, message } => {
                if provider != current_provider {
                    return;
                }
                self.models.clear();
                self.agent.set_vision_enabled(false);
                self.set_status(&format!("{} detection failed: {message}", provider.label()));
            }
        }
    }

    fn selected_model_info(&self) -> Option<ModelInfo> {
        let idx = self.agent.model_choice.get_selection().map(|v| v as usize)?;
        self.models.get(idx).cloned()
    }

    fn select_model(&mut self, index: usize) {
        let Some(info) = self.models.get(index).cloned() else {
            return;
        };
        if let Ok(mut m) = self.model.lock() {
            m.settings.set_active_model_key(Some(info.id.clone()));
            let _ = m.save_settings();
        }
        self.agent.set_vision_enabled(info.supports_vision);
        let vision_tag = if info.supports_vision { " (vision)" } else { "" };
        self.set_status(&format!("Model: {}{vision_tag}", info.id));
    }

    fn current_model_supports_vision(&self) -> bool {
        self.selected_model_info()
            .map(|m| m.supports_vision)
            .unwrap_or(false)
    }

    fn set_tool_mode(&mut self, mode: ToolExecutionMode) {
        if let Ok(mut m) = self.model.lock() {
            m.settings.tool_execution_mode = mode;
            let _ = m.save_settings();
        }
        self.set_status(&format!("AI tools mode: {}", mode.label()));
    }

    /// Ctrl+Z / Ctrl+Y outside the code editor: undo (or redo) the AI's last edit in its tab.
    /// Only when the focus is not in an editor (there the editor's own undo applies), the
    /// prompt box is empty, and the file still holds exactly the AI's result (or, for redo,
    /// what was there before), so nothing the user typed since is undone.
    fn step_ai_edit(&mut self, redo: bool) -> bool {
        if self.editors.iter().any(|e| e.has_focus()) {
            return false;
        }
        if self.agent.input.has_focus() && !self.agent.input.get_value().is_empty() {
            return false;
        }
        let stack = if redo { &mut self.ai_redo } else { &mut self.ai_undo };
        let Some(edit) = stack.pop() else { return false };
        let Some(stc) = self.editors.get(edit.index).copied() else {
            self.ai_undo.clear();
            self.ai_redo.clear();
            return false;
        };
        let expected = if redo { edit.before } else { edit.after };
        if text_hash(&stc.get_text()) != expected {
            // The file changed since: leave undo to the editor itself.
            self.ai_undo.clear();
            self.ai_redo.clear();
            return false;
        }
        if redo {
            stc.redo();
            self.ai_undo.push(edit);
        } else {
            stc.undo();
            self.ai_redo.push(edit);
        }
        let text = stc.get_text();
        let title = self.model.lock().ok().and_then(|mut m| {
            m.sync_text_at(edit.index, text).ok()?;
            m.documents().get(edit.index).map(|d| d.display_name())
        });
        if let Some(title) = title {
            self.tabs.set_page_text(edit.index, &title);
        }
        self.update_title();
        self.set_status(if redo { "Redid the AI edit" } else { "Undid the AI edit" });
        true
    }

    /// The file an `edit_module` call targets: an existing file path (absolute or relative to
    /// the project root), else a CodeGraph module name.
    /// Resolves a `compile`/`debug` target (folder, module or file; the project when `None`)
    /// and, when `save`, saves open tabs with unsaved changes inside the build's folder.
    fn prepare_build(&mut self, target: Option<&str>, save: bool) -> Result<serde_json::Value, String> {
        let target = crate::devtools::normalize_build_target(target);
        let (root, active) = {
            let m = self.model.lock().map_err(|_| "editor state lock poisoned".to_owned())?;
            let root = m.tool_working_directory();
            (root, m.active_document().and_then(|d| d.path.clone()))
        };
        let path = match target {
            None => root
                .clone()
                .or(active)
                .ok_or_else(|| "No project folder or saved file is open; pass `target` or `code`.".to_owned())?,
            Some(t) => {
                let p = PathBuf::from(t);
                let as_dir = if p.is_absolute() { Some(p.clone()) } else { root.as_ref().map(|r| r.join(&p)) };
                match as_dir.filter(|d| d.is_dir()) {
                    Some(d) => d,
                    None => self.resolve_edit_target(t)?,
                }
            }
        };
        let path = std::fs::canonicalize(&path).unwrap_or(path);
        let detected = crate::devtools::detect_project(&path, root.as_deref());
        // A project build compiles more than the one file: save everything in the project.
        let scope = match (&root, &detected) {
            (Some(r), _) if path.starts_with(std::fs::canonicalize(r).unwrap_or(r.clone())) => r.clone(),
            (_, Some(proj)) => proj.root.clone(),
            _ if path.is_dir() => path.clone(),
            _ => path.parent().map(PathBuf::from).unwrap_or_else(|| path.clone()),
        };
        let scope = std::fs::canonicalize(&scope).unwrap_or(scope);
        let effective_root = root.or_else(|| detected.map(|p| p.root));
        if self.authorize_tool_path(scope.clone(), true, "Build, debug or profile this target directory.")?["allowed"] != true {
            return Err("Directory access was denied. The build was not started.".into());
        }
        let mut saved = Vec::new();
        let mut updated_tabs: Vec<(usize, String)> = Vec::new();
        if save {
            let texts: Vec<String> = self.editors.iter().map(|e| e.get_text()).collect();
            let mut m = self.model.lock().map_err(|_| "editor state lock poisoned".to_owned())?;
            for (i, text) in texts.into_iter().enumerate() {
                let inside = m.documents().get(i).and_then(|d| d.path.clone()).is_some_and(|p| {
                    std::fs::canonicalize(&p).unwrap_or(p).starts_with(&scope)
                });
                if !inside {
                    continue;
                }
                let _ = m.sync_text_at(i, text);
                if m.documents()[i].dirty {
                    let p = m.save_document_at(i).map_err(|e| e.to_string())?;
                    saved.push(p.display().to_string());
                    if let Some(doc) = m.documents().get(i) {
                        updated_tabs.push((i, doc.display_name()));
                    }
                }
            }
        }
        if !updated_tabs.is_empty() {
            // Update tab labels in place instead of rebuilding all editors so AI undo history,
            // caret positions, and scroll state stay intact across compiles.
            for (i, title) in updated_tabs {
                self.tabs.set_page_text(i, &title);
            }
            self.update_title();
            self.update_status();
        }
        Ok(json!({
            "target": path.display().to_string(),
            "project_root": effective_root.map(|r| r.display().to_string()),
            "saved": saved,
        }))
    }

    fn resolve_edit_target(&self, module: &str) -> Result<PathBuf, String> {
        let m = self.model.lock().map_err(|_| "editor state lock poisoned".to_owned())?;
        let as_path = PathBuf::from(module);
        let root = m.settings.project_root.clone();
        let found = if as_path.is_absolute() && as_path.is_file() {
            as_path
        } else if let Some(p) = root.as_ref().map(|r| r.join(&as_path)).filter(|p| p.is_file()) {
            p
        } else {
            let snap = m.graph_snapshot();
            let key = snap.resolve_module_name(module).map_err(|e| e.to_string())?;
            let p = snap
                .module_path(&key)
                .map(PathBuf::from)
                .ok_or_else(|| format!("module `{module}` has no file"))?;
            if p.is_absolute() {
                p
            } else if let Some(r) = root.as_ref().filter(|r| r.join(&p).is_file()) {
                r.join(&p)
            } else {
                std::env::current_dir().map(|d| d.join(&p)).unwrap_or(p)
            }
        };
        // Reuse the open tab's path when it is the same file, so no second tab opens.
        let canon = std::fs::canonicalize(&found).unwrap_or_else(|_| found.clone());
        let open = m.documents().iter().filter_map(|d| d.path.clone()).find(|p| {
            std::fs::canonicalize(p).map(|c| c == canon).unwrap_or(false)
        });
        Ok(open.unwrap_or(canon))
    }

    /// Current text of `path`: the open editor buffer if it is open, else the file on disk.
    fn current_text_of(&mut self, path: &std::path::Path) -> Result<String, String> {
        let _ = self.sync_active_editor();
        let m = self.model.lock().map_err(|_| "editor state lock poisoned".to_owned())?;
        if let Some(doc) = m
            .documents()
            .iter()
            .find(|d| d.path.as_deref().is_some_and(|p| crate::document::same_path(p, path)))
        {
            return Ok(doc.text.clone());
        }
        std::fs::read_to_string(path).map_err(|e| format!("could not read {}: {e}", path.display()))
    }

    /// Diff preview of an `edit_module` call, for the approval dialog.
    fn preview_module_edit(&mut self, args: &serde_json::Value) -> Result<(String, String), String> {
        let (module, start, end, code) = tools::edit_module_args(args)?;
        let path = self.resolve_edit_target(&module)?;
        let old = self.current_text_of(&path)?;
        let new = splice_lines(&old, start, end, &code)?;
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let what = if code.is_empty() {
            format!("delete lines {start}-{end}")
        } else if end + 1 == start {
            format!("insert before line {start}")
        } else {
            format!("lines {start}-{end}")
        };
        Ok((
            format!("AI edit: {name}, {what}"),
            crate::editor_logic::unified_diff(&old, &new),
        ))
    }

    fn find_open_tab_for_path(&self, raw_path: &str) -> Option<(usize, PathBuf)> {
        let m = self.model.lock().ok()?;
        let as_path = PathBuf::from(raw_path);
        let candidate = if as_path.is_absolute() {
            as_path
        } else if let Some(root) = &m.settings.project_root {
            root.join(&as_path)
        } else {
            as_path
        };
        let canon = std::fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.clone());
        for (idx, doc) in m.documents().iter().enumerate() {
            let Some(p) = &doc.path else { continue };
            let p_canon = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
            if crate::document::same_path(&p_canon, &canon) || crate::document::same_path(p, &candidate) {
                return Some((idx, p.clone()));
            }
        }
        None
    }

    fn handle_app_tool_request(&mut self, req: AppToolRequest) -> Result<ToolOutput, String> {
        match req {
            AppToolRequest::OpenCodeFile { path } => {
                let _ = self.sync_active_editor();
                let mut m = self.model.lock().map_err(|_| "editor state lock poisoned".to_owned())?;
                Ok(ToolOutput::text(m.agent_open_code_file(&path).to_string()))
            }
            AppToolRequest::QueryCodeGraph { name, args } => {
                let _ = self.sync_active_editor();
                let mut m = self.model.lock().map_err(|_| "editor state lock poisoned".to_owned())?;
                Ok(ToolOutput::text(m.agent_codegraph_query(&name, &args)))
            }
            AppToolRequest::ConfirmDelete { path, permanent } => {
                let message = format!("{}\n\n{}\n\nDeleting a directory includes everything inside it.",
                    if permanent { "Permanently delete this exact target? This cannot be undone." } else { "Move this exact target to Trash?" }, path.display());
                let allowed = MessageDialog::builder(&self.frame, &message, "AI deletion request").with_style(MessageDialogStyle::YesNo | MessageDialogStyle::NoDefault | MessageDialogStyle::IconWarning)
                    .build().show_modal() == ID_YES;
                Ok(ToolOutput::text(json!({"allowed": allowed}).to_string()))
            }
            AppToolRequest::AuthorizePath { path, directory, reason } => {
                Ok(ToolOutput::text(self.authorize_tool_path(path, directory, &reason)?.to_string()))
            }
            AppToolRequest::ReadOpenFile { path } => {
                let Some((index, doc_path)) = self.find_open_tab_for_path(&path) else {
                    return Ok(ToolOutput::text(json!({"open": false}).to_string()));
                };
                let text = self
                    .editors
                    .get(index)
                    .map(|stc| stc.get_text())
                    .or_else(|| {
                        self.model
                            .lock()
                            .ok()
                            .and_then(|m| m.documents().get(index).map(|d| d.text.clone()))
                    })
                    .unwrap_or_default();
                let unsaved = self
                    .model
                    .lock()
                    .ok()
                    .and_then(|m| {
                        m.documents()
                            .get(index)
                            .map(|d| d.dirty || d.text != text)
                    })
                    .unwrap_or(false);
                Ok(ToolOutput::text(
                    json!({
                        "open": true,
                        "path": doc_path.display().to_string(),
                        "unsaved": unsaved,
                        "content": text,
                    })
                    .to_string(),
                ))
            }
            AppToolRequest::SyncWrittenFile { path, content } => {
                let Some((index, _doc_path)) = self.find_open_tab_for_path(&path) else {
                    return Ok(ToolOutput::text(json!({"synced": false}).to_string()));
                };
                let input_had_focus = self.agent.input.has_focus();
                if let Some(stc) = self.editors.get(index).copied() {
                    let pos = stc.get_current_pos();
                    self.loading_editor = true;
                    stc.set_text(&content);
                    let len = stc.get_length().max(0);
                    stc.goto_pos(pos.clamp(0, len));
                    stc.ensure_caret_visible();
                    self.loading_editor = false;
                }
                let title = {
                    let mut m = self.model.lock().map_err(|_| "editor state lock poisoned".to_owned())?;
                    m.sync_saved_disk_text_at(index, content).map_err(|e| e.to_string())?;
                    m.documents().get(index).map(|d| d.display_name()).unwrap_or_default()
                };
                self.tabs.set_page_text(index, &title);
                self.update_title();
                self.update_status();
                if input_had_focus {
                    self.agent.input.set_focus();
                }
                Ok(ToolOutput::text(json!({"synced": true}).to_string()))
            }
            AppToolRequest::PrepareBuild { target, save } => {
                let answer = match self.prepare_build(target.as_deref(), save) {
                    Ok(v) => v,
                    Err(e) => json!({"error": e}),
                };
                Ok(ToolOutput::text(answer.to_string()))
            }
            AppToolRequest::EditModule { module, start_line, end_line, code } => {
                let path = self.resolve_edit_target(&module)?;
                if self.authorize_tool_path(path.clone(), false, "Edit this source file with edit_module.")?["allowed"] != true {
                    return Err("Directory access was denied. The file was not edited.".into());
                }
                let old = self.current_text_of(&path)?;
                // Validates the range against the current text.
                splice_lines(&old, start_line, end_line, &code)?;
                // Leave the user where they are: same tab, caret, selection, view and focus.
                let input_had_focus = self.agent.input.has_focus();
                let open_index = |ui: &Self| -> Option<usize> {
                    let m = ui.model.lock().ok()?;
                    m.documents()
                        .iter()
                        .position(|d| d.path.as_deref().is_some_and(|p| crate::document::same_path(p, &path)))
                };
                let index = match open_index(self) {
                    Some(i) => i,
                    None => {
                        // Not open yet: add it as a background tab and stay on the current one.
                        let _ = self.sync_active_editor();
                        let keep = self.active_editor().map(|e| (e.get_selection(), e.get_current_pos()));
                        {
                            let mut m = self.model.lock().map_err(|_| "editor state lock poisoned".to_owned())?;
                            let prev = m.active_index();
                            m.open_document(&path).map_err(|e| e.to_string())?;
                            let _ = m.activate(prev);
                        }
                        self.rebuild_tabs();
                        self.rebuild_menu();
                        if let (Some(e), Some(((a, b), pos))) = (self.active_editor(), keep) {
                            let anchor = if pos == a { b } else { a };
                            e.set_selection(anchor, pos);
                            e.ensure_caret_visible();
                        }
                        open_index(self).ok_or("could not open the file")?
                    }
                };
                let stc = self.editors.get(index).copied().ok_or("no editor for that file")?;
                let line_count = stc.get_line_count().max(1) as usize;
                let len = stc.get_length();
                let start_pos = if start_line > line_count { len } else { stc.position_from_line(start_line as i32 - 1) };
                let end_pos = if end_line + 1 == start_line {
                    start_pos
                } else if end_line >= line_count {
                    len
                } else {
                    stc.position_from_line(end_line as i32)
                };
                // Scintilla positions are UTF-8 byte offsets into the buffer.
                let buffer = stc.get_text();
                let byte = |p: i32| (p.max(0) as usize).min(buffer.len());
                let replaced = buffer.get(byte(start_pos)..byte(end_pos)).unwrap_or("");
                let mut text = code.clone();
                // Whole lines in, whole lines out: keep the line break that ended the range.
                // Empty code deletes the lines outright.
                let needs_break = replaced.ends_with('\n') || (end_pos == start_pos && start_pos < len);
                if !text.is_empty() && needs_break && !text.ends_with('\n') {
                    text.push('\n');
                }
                if !text.is_empty() && start_pos == len && len > 0 && !buffer.ends_with('\n') {
                    text.insert(0, '\n');
                }
                // Scintilla keeps the caret on its text and the view still when the change is
                // above the visible lines, so nothing is moved here.
                let before_hash = text_hash(&stc.get_text());
                stc.set_target_start(start_pos);
                stc.set_target_end(end_pos);
                stc.replace_target(&text);
                let new_text = stc.get_text();
                self.ai_undo.push(AiEdit { index, before: before_hash, after: text_hash(&new_text) });
                if self.ai_undo.len() > MAX_AI_UNDO_ENTRIES {
                    let excess = self.ai_undo.len() - MAX_AI_UNDO_ENTRIES;
                    self.ai_undo.drain(..excess);
                }
                self.ai_redo.clear();
                // Write the edit to disk so the file, shell commands and builds all see it.
                let (title, save_error) = {
                    let mut m = self.model.lock().map_err(|_| "editor state lock poisoned".to_owned())?;
                    m.sync_text_at(index, new_text).map_err(|e| e.to_string())?;
                    let save_error = m.save_document_at(index).err().map(|e| e.to_string());
                    (m.documents().get(index).map(|d| d.display_name()).unwrap_or_default(), save_error)
                };
                self.tabs.set_page_text(index, &title);
                self.update_title();
                self.update_status();
                if input_had_focus {
                    self.agent.input.set_focus();
                }
                let new_lines = code.lines().count();
                // The edited region as it is now, so the model can see the result (CodeGraph
                // live lookups also refresh this file on demand).
                let total_lines = {
                    let t = self
                        .model
                        .lock()
                        .ok()
                        .and_then(|m| m.documents().get(index).map(|d| d.text.clone()))
                        .unwrap_or_default();
                    let lines: Vec<&str> = t.lines().collect();
                    let from = start_line.saturating_sub(3);
                    let to = (start_line + new_lines + 2).min(lines.len());
                    self.last_edit_preview = lines[from.min(to)..to]
                        .iter()
                        .enumerate()
                        .map(|(i, l)| format!("{:>5} | {l}", from + i + 1))
                        .collect::<Vec<_>>()
                        .join("\n");
                    lines.len()
                };
                Ok(ToolOutput::text(
                    json!({
                        "ok": true,
                        "file": path.display().to_string(),
                        "action": if code.is_empty() { "deleted" } else if end_line + 1 == start_line { "inserted" } else { "replaced" },
                        "replaced_lines": if end_line + 1 == start_line { "none (inserted)".to_owned() } else { format!("{start_line}-{end_line}") },
                        "inserted_lines": new_lines,
                        "total_lines": total_lines,
                        "new_range": format!("{start_line}-{}", start_line + new_lines.max(1) - 1),
                        "now": self.last_edit_preview,
                        "saved": save_error.is_none(),
                        "save_error": save_error,
                        "note": "Line numbers after this range have shifted; look them up again before another edit of this file."
                    })
                    .to_string(),
                ))
            }
            AppToolRequest::GetState => {
                let _ = self.sync_active_editor();
                let size = self.frame.get_size();
                let (tabs, active_idx, active_lang, active_path, dirty, text_len) = self
                    .model
                    .lock()
                    .map(|m| {
                        let tabs: Vec<String> =
                            m.documents().iter().map(|d| d.display_name()).collect();
                        let active = m.active_document();
                        (
                            tabs,
                            m.active_index(),
                            active.map(|d| d.language.clone()).unwrap_or_default(),
                            active.and_then(|d| d.path.as_ref().map(|p| p.display().to_string())),
                            active.map(|d| d.dirty).unwrap_or(false),
                            active.map(|d| d.text.len()).unwrap_or(0),
                        )
                    })
                    .map_err(|_| "editor state lock poisoned".to_owned())?;
                let workspace = self.model.lock()
                    .map_err(|_| "editor state lock poisoned".to_owned())?;
                Ok(ToolOutput::text(
                    json!({
                        "ok": true,
                        "cwd": workspace.tool_working_directory(),
                        "project_roots": workspace.project_folders().into_iter()
                            .map(|p| std::path::absolute(&p).unwrap_or(p)).collect::<Vec<_>>(),
                        "approved_directories": workspace.saved_tool_directories(),
                        "open_files": workspace.documents().iter().filter_map(|d| d.path.as_ref())
                            .map(|p| std::path::absolute(p).unwrap_or_else(|_| p.clone())).collect::<Vec<_>>(),
                        "window_size": { "width": size.width, "height": size.height },
                        "project_visible": self.project_visible,
                        "agent_visible": self.agent_visible,
                        "validation_visible": self.validation_visible,
                        "tabs": tabs,
                        "active_tab_index": active_idx,
                        "active_language": active_lang,
                        "active_path": active_path,
                        "dirty": dirty,
                        "text_bytes": text_len,
                    })
                    .to_string(),
                ))
            }
            AppToolRequest::OpenFile { path } => {
                let _ = self.sync_active_editor();
                self.model
                    .lock()
                    .map_err(|_| "editor state lock poisoned".to_owned())?
                    .open_document(&path)
                    .map_err(|e| e.to_string())?;
                self.rebuild_tabs();
                self.rebuild_menu();
                self.refresh_project_tree();
                Ok(ToolOutput::text(json!({"ok": true, "opened": path}).to_string()))
            }
            AppToolRequest::NewTab => {
                let _ = self.sync_active_editor();
                let idx = self
                    .model
                    .lock()
                    .map_err(|_| "editor state lock poisoned".to_owned())?
                    .new_document();
                self.rebuild_tabs();
                Ok(ToolOutput::text(json!({"ok": true, "tab_index": idx}).to_string()))
            }
            AppToolRequest::SwitchTab { index } => {
                let _ = self.sync_active_editor();
                self.model
                    .lock()
                    .map_err(|_| "editor state lock poisoned".to_owned())?
                    .activate(index)
                    .map_err(|e| e.to_string())?;
                self.tabs.set_selection(index);
                self.apply_theme_to_all_editors();
                self.update_title();
                self.update_status();
                Ok(ToolOutput::text(
                    json!({"ok": true, "active_tab_index": index}).to_string(),
                ))
            }
            AppToolRequest::SetText { text } => {
                self.model
                    .lock()
                    .map_err(|_| "editor state lock poisoned".to_owned())?
                    .sync_active_text(text)
                    .map_err(|e| e.to_string())?;
                self.refresh_active_editor_from_model(None);
                Ok(ToolOutput::text(json!({"ok": true}).to_string()))
            }
            AppToolRequest::GetText { start_line, end_line } => {
                let _ = self.sync_active_editor();
                let text = self
                    .model
                    .lock()
                    .map_err(|_| "editor state lock poisoned".to_owned())?
                    .active_document()
                    .map(|d| d.text.clone())
                    .unwrap_or_default();
                let lines: Vec<&str> = text.lines().collect();
                let start = start_line.unwrap_or(1).max(1);
                let end = end_line.unwrap_or(lines.len()).min(lines.len());
                let mut out = String::new();
                if start <= end && start <= lines.len() {
                    for (i, line) in lines[start - 1..end].iter().enumerate() {
                        out.push_str(&format!("{}: {}\n", start + i, line));
                        if out.len() >= 12_000 {
                            out.push_str("… [truncated]\n");
                            break;
                        }
                    }
                }
                Ok(ToolOutput::text(
                    json!({"ok": true, "total_lines": lines.len(), "content": out}).to_string(),
                ))
            }
            AppToolRequest::SaveFile => {
                let _ = self.sync_active_editor();
                let saved = {
                    let mut m = self
                        .model
                        .lock()
                        .map_err(|_| "editor state lock poisoned".to_owned())?;
                    m.save_active().map_err(|e| e.to_string())?;
                    m.active_document()
                        .and_then(|d| d.path.as_ref().map(|p| p.display().to_string()))
                        .unwrap_or_default()
                };
                self.update_active_tab_label();
                self.update_title();
                self.update_status();
                Ok(ToolOutput::text(json!({"ok": true, "saved": saved}).to_string()))
            }
            AppToolRequest::SetTheme { theme } => {
                {
                    let mut m = self
                        .model
                        .lock()
                        .map_err(|_| "editor state lock poisoned".to_owned())?;
                    let lang = m
                        .active_document()
                        .map(|d| d.language.clone())
                        .unwrap_or_else(|| "Plain Text".into());
                    let key = crate::theme_store::canonical_key_for_language(&lang);
                    if theme.eq_ignore_ascii_case("default") {
                        m.settings.active_themes.remove(&key);
                        m.settings.active_themes.remove(&lang);
                        m.settings.active_themes.remove("*");
                    } else {
                        m.settings.active_themes.insert(key, theme.clone());
                        m.settings.active_themes.insert("*".into(), theme.clone());
                    }
                    let _ = m.save_settings();
                }
                self.apply_theme_to_all_editors();
                Ok(ToolOutput::text(json!({"ok": true, "theme": theme}).to_string()))
            }
            AppToolRequest::TogglePanel { panel } => {
                match panel.as_str() {
                    "project" => self.toggle_project_tree(),
                    "agent" => self.toggle_agent_panel(),
                    "validation" => self.toggle_validation_panel(),
                    "line_numbers" => self.toggle_line_numbers(),
                    other => return Err(format!("Unknown panel '{other}'")),
                }
                Ok(ToolOutput::text(
                    json!({"ok": true, "toggled": panel}).to_string(),
                ))
            }
            AppToolRequest::ResizeWindow { width, height } => {
                let w = width.clamp(720, 3840);
                let h = height.clamp(480, 2160);
                self.frame.set_size(Size::new(w, h));
                self.handle_window_resize();
                self.save_window_layout();
                Ok(ToolOutput::text(
                    json!({"ok": true, "width": w, "height": h}).to_string(),
                ))
            }
            AppToolRequest::FindText { needle } => {
                let _ = self.sync_active_editor();
                let opts = FindOptions {
                    case_sensitive: false,
                    regex: false,
                    whole_word: false,
                };
                let matches = self
                    .model
                    .lock()
                    .map_err(|_| "editor state lock poisoned".to_owned())?
                    .find_all(&needle, opts)
                    .map_err(|e| e.to_string())?;
                if let Some(first) = matches.first() {
                    if let Some(stc) = self.active_editor() {
                        editor::set_selection(&stc, Selection { start: first.start, end: first.end });
                    }
                    Ok(ToolOutput::text(
                        json!({"ok": true, "found": true, "count": matches.len(), "start": first.start, "end": first.end}).to_string(),
                    ))
                } else {
                    Ok(ToolOutput::text(
                        json!({"ok": true, "found": false, "count": 0}).to_string(),
                    ))
                }
            }
            AppToolRequest::ScreenshotWindow { save_path } => {
                self.refresh_workspace_layout();
                let (w, h, att) = capture_window_png(&self.frame, &save_path)?;
                Ok(ToolOutput {
                    content: json!({
                        "ok": true,
                        "target": "umbra",
                        "path": save_path.display().to_string(),
                        "width": w,
                        "height": h,
                    })
                    .to_string(),
                    attached_image: Some(att),
                })
            }
            AppToolRequest::ScreenshotScreen { save_path } => {
                let (w, h, att) = capture_screen_png(&save_path)?;
                Ok(ToolOutput {
                    content: json!({
                        "ok": true,
                        "target": "screen",
                        "path": save_path.display().to_string(),
                        "width": w,
                        "height": h,
                    })
                    .to_string(),
                    attached_image: Some(att),
                })
            }
        }
    }

    fn prepare_agent_request(
        &mut self,
        selected_text: Option<String>,
    ) -> Result<
        (
            AgentClient,
            Option<String>,
            CodeGraphSnapshot,
            EditorAgentContext,
            ConversationHistory,
        ),
        String,
    > {
        let context_window = self.selected_model_info().and_then(|model| model.context_window);
        self.model
            .lock()
            .map_err(|_| "editor state lock poisoned".to_owned())
            .and_then(|mut m| {
                m.refresh_graph_buffers();
                let client = m.make_agent_client().map_err(|e| e.to_string())?;
                client.set_context_window(context_window);
                let active_doc = m.active_document();
                let active_file_path = active_doc
                    .and_then(|d| d.path.as_ref().map(|p| std::path::absolute(p).unwrap_or_else(|_| p.clone()).display().to_string()));
                let active_file_text = active_doc.map(|d| d.text.clone());
                let active_language = active_doc.map(|d| d.language.clone());
                let project_key = m.settings.active_project_key();
                let report_dir = project_dir_for(
                    &m.settings,
                    active_doc.and_then(|d| d.path.as_deref()),
                )
                .map(|dir| crate::reports::reports_dir(&dir));
                let mut settings = m.settings.clone();
                settings.system_prompt = settings.effective_system_prompt().to_owned();
                Ok((
                    client,
                    m.settings.active_model_key().map(str::to_owned),
                    m.graph_snapshot(),
                    EditorAgentContext {
                        working_directory: m.tool_working_directory(),
                        approved_directories: m.saved_tool_directories(),
                        project_roots: m.project_folders().into_iter()
                            .map(|p| std::path::absolute(&p).unwrap_or(p)).collect(),
                        open_files: m.documents().iter().filter_map(|d| d.path.as_ref())
                            .map(|p| std::path::absolute(p).unwrap_or_else(|_| p.clone())).collect(),
                        active_module: m.active_module_name(),
                        active_file_path,
                        active_file_text,
                        active_language,
                        selected_text,
                        project_key: Some(project_key),
                        report_dir,
                        settings,
                    },
                    m.conversation.clone(),
                ))
            })
    }

    fn dispatch_pending_force_send(&mut self) -> bool {
        let Some((prompt, shown, images)) = self.pending_force_send.take() else {
            return false;
        };
        run_on_ui(move || {
            run_agent_prompt(prompt, shown, images, false);
        });
        true
    }

    fn finish_agent_ask(&mut self, result: Result<String, String>, history: ConversationHistory) {
        if let Some(view) = &mut self.progress_view { view.finish(&result); }
        self.task_directory_grants.clear();
        self.agent.finish();
        let lang = self
            .model
            .lock()
            .map(|mut m| {
                m.conversation = history;
                m.settings.ui_language
            })
            .unwrap_or_default();
        let interrupting = self.pending_force_send.is_some();
        match result {
            Ok(_) => {
                if !interrupting {
                    self.set_status("Agent response complete");
                }
            }
            Err(e) if e.to_ascii_lowercase().contains("cancel") => {
                if interrupting {
                    self.agent.append_status_note(
                        "Interrupted by new message.",
                        "Interrupted by new message.",
                    );
                } else {
                    let note = tr(lang, "err.cancelled");
                    self.agent.append_status_note(note, note);
                    self.set_status("Agent request cancelled");
                }
            }
            Err(e) => {
                if !interrupting {
                    self.agent.append_error(&e);
                    self.set_status("Agent request failed");
                    if e.contains("is not loaded. Umbra will refresh the model list") { self.refresh_models_async(); }
                }
            }
        }
        if interrupting {
            self.set_status("Sending your message now…");
            self.dispatch_pending_force_send();
        }
    }

    /// Report file for a tree item: `<project dir>/reports/<file>__<symbol>.json`.
    fn report_target_for(&self, payload: &TreeItemPayload) -> Option<PathBuf> {
        let (path, symbol) = match payload {
            TreeItemPayload::Symbol { path, name, .. } => (path, Some(name.as_str())),
            TreeItemPayload::Module(path) | TreeItemPayload::File(path) => (path, None),
            TreeItemPayload::Directory(_) => return None,
        };
        let m = self.model.lock().ok()?;
        let dir = project_dir_for(&m.settings, Some(path))?;
        let name = crate::reports::report_base_name(path, symbol);
        Some(crate::reports::json_path(&crate::reports::reports_dir(&dir), &name))
    }
}

// --- Modal-safe flows ---

fn active_ui_lang() -> UiLanguage {
    with_ui(|ui| {
        ui.model
            .lock()
            .map(|m| m.settings.ui_language)
            .unwrap_or_default()
    })
    .unwrap_or_default()
}

fn ui_frame() -> Option<Frame> {
    with_ui(|ui| ui.frame)
}

fn sync_or_show_error() -> bool {
    let err = with_ui(|ui| ui.sync_active_editor().err()).flatten();
    if let Some(msg) = err {
        if let Some(frame) = ui_frame() {
            show_error(&frame, &msg);
        }
        return false;
    }
    true
}

fn select_tab_flow(index: usize) {
    let switched = with_ui(|ui| {
        if ui.loading_editor {
            return false;
        }
        let cur = ui.model.lock().ok().map(|m| m.active_index());
        if cur == Some(index) {
            return false;
        }
        ui.selection_toolbar.hide();
        if ui.sync_active_editor().is_err() {
            return false;
        }
        if ui
            .model
            .lock()
            .ok()
            .and_then(|mut m| m.activate(index).ok())
            .is_some()
        {
            ui.tabs.set_selection(index);
            if let Ok(m) = ui.model.lock() {
                if let Some(doc) = m.active_document() {
                    let theme = SyntaxEngine::theme_for(&m.settings, &doc.language);
                    ui.agent.apply_theme(&theme, &m.settings.editor_font_face);
                }
            }
            ui.update_validation_markers_for_active();
            ui.rebuild_menu();
            ui.update_title();
            ui.update_status();
            true
        } else {
            false
        }
    })
    .unwrap_or(false);
    if switched {
        check_external_change_flow();
    }
}

fn open_file_flow(explicit: Option<PathBuf>) {
    open_file_at_line_flow(explicit, None);
}

fn open_file_at_line_flow(explicit: Option<PathBuf>, goto_line: Option<usize>) {
    if !sync_or_show_error() {
        return;
    }
    let Some(frame) = ui_frame() else { return };
    let Some(path) = explicit.or_else(|| pick_open_file(&frame)) else {
        return;
    };

    let err = with_ui(|ui| {
        let res = ui
            .model
            .lock()
            .map_err(|_| "editor state lock poisoned".to_owned())
            .and_then(|mut m| m.open_document(&path).map(|_| ()).map_err(|e| e.to_string()));
        match res {
            Ok(()) => {
                ui.rebuild_menu();
                // Rebuilding the tree would collapse everything the user expanded; only do it
                // when opening this file changes what the tree shows.
                ui.refresh_project_tree_if_scope_changed();
                ui.rebuild_tabs();
                if let Some(line) = goto_line {
                    if let Some(stc) = ui.active_editor() {
                        stc.goto_line(line.saturating_sub(1) as i32);
                        stc.ensure_caret_visible();
                        ui.update_status();
                    }
                }
                None
            }
            Err(e) => Some(e),
        }
    })
    .flatten();

    if let Some(msg) = err {
        show_error(&frame, &msg);
    }
}

/// Opens `path` (or switches to its tab) at the CodeGraph symbol whose declaration starts at
/// byte offset `byte`, scrolls it into view and highlights that whole line.
fn open_file_at_symbol_flow(path: PathBuf, line: usize, byte: usize, _name: String) {
    open_file_at_line_flow(Some(path), Some(line));
    with_ui(|ui| {
        let Some(stc) = ui.active_editor() else { return };
        let len = stc.get_length().max(0);
        let line_idx = stc.line_from_position((byte as i32).min(len)).max(0);
        highlight_line(&stc, line_idx);
        ui.update_status();
    });
}

/// Opens `path` and highlights its 1-based `line`, like a click on a symbol in the tree.
fn open_file_highlight_line_flow(path: PathBuf, line: usize) {
    open_file_at_line_flow(Some(path), Some(line));
    with_ui(|ui| {
        let Some(stc) = ui.active_editor() else { return };
        let last = (stc.get_line_count() - 1).max(0);
        highlight_line(&stc, (line.saturating_sub(1) as i32).min(last));
        ui.update_status();
    });
}

/// Selects the visible text of line `line_idx` (0-based), scrolls to it and focuses the editor.
fn highlight_line(stc: &StyledTextCtrl, line_idx: i32) {
    let start = stc.position_from_line(line_idx).max(0);
    // Line length includes the line ending; highlight only the visible text.
    let text = stc.get_line_text(line_idx);
    let visible = text.trim_end_matches(['\r', '\n']).len() as i32;
    stc.goto_line(line_idx);
    // Anchor at the end, caret at the start, so a long line doesn't scroll sideways:
    // goto_pos puts both at the end, set_current_pos then moves only the caret.
    stc.goto_pos(start + visible);
    stc.set_current_pos(start);
    stc.scroll_to_column(0);
    stc.ensure_caret_visible();
    stc.set_focus();
}

fn open_folder_flow() {
    let Some(frame) = ui_frame() else { return };
    let Some(folder) = pick_folder(&frame) else { return };
    open_folder_path_flow(folder);
}

/// Opens `folder` in the Project Tree (from Open Folder or Recent Folders) and indexes it.
fn open_folder_path_flow(folder: PathBuf) {
    let Some(frame) = ui_frame() else { return };
    if !folder.is_dir() {
        with_ui(|ui| {
            if let Ok(mut m) = ui.model.lock() {
                m.settings.recent_folders.retain(|p| p != &folder);
                let _ = m.save_settings();
            }
            ui.rebuild_menu();
        });
        show_error(&frame, &format!("The folder no longer exists:\n{}", folder.display()));
        return;
    }
    let err = with_ui(|ui| {
        let res = ui
            .model
            .lock()
            .map_err(|_| "lock poisoned".to_owned())
            .and_then(|mut m| m.open_folder_project(folder.clone()).map_err(|e| e.to_string()));
        match res {
            Ok(()) => {
                if !ui.project_visible {
                    ui.toggle_project_tree();
                }
                ui.refresh_project_tree();
                ui.rebuild_menu();
                ui.set_status(&format!("Opened folder: {}", folder.display()));
                None
            }
            Err(e) => Some(e),
        }
    })
    .flatten();
    if let Some(msg) = err {
        show_error(&frame, &msg);
    } else {
        start_project_index_flow();
    }
}

/// File > Close Folder: closes the tabs of files inside the open folder (asking about unsaved
/// ones; Cancel keeps a tab open), then the folder or .umbra project itself. Tabs that stay
/// open keep their CodeGraph entries.
fn close_folder_flow() {
    if !sync_or_show_error() {
        return;
    }
    let state = with_ui(|ui| {
        if ui.index_busy {
            ui.set_status("Wait for CodeGraph indexing to finish, then close the folder");
            return None;
        }
        let m = ui.model.lock().ok()?;
        if !m.has_open_project() {
            drop(m);
            ui.set_status("No folder is open");
            return None;
        }
        Some((ui.frame, m.project_folders()))
    })
    .flatten();
    let Some((frame, folders)) = state else { return };
    let in_folder = move |p: &std::path::Path| folders.iter().any(|f| p.starts_with(f));

    // Close clean tabs of the folder silently (right to left so indices stay valid).
    let in_folder_clean = in_folder.clone();
    with_ui(|ui| {
        if let Ok(mut m) = ui.model.lock() {
            let mut i = m.documents().len();
            while i > 0 {
                i -= 1;
                let close = m
                    .documents()
                    .get(i)
                    .is_some_and(|d| !d.dirty && d.path.as_deref().is_some_and(&in_folder_clean));
                if close {
                    let _ = m.close_document_at(i);
                }
            }
        }
        ui.rebuild_tabs();
    });

    // Ask about each unsaved tab of the folder; Cancel keeps it open.
    let mut kept: Vec<u64> = Vec::new();
    loop {
        let next = with_ui(|ui| {
            ui.model.lock().ok().and_then(|m| {
                m.documents()
                    .iter()
                    .enumerate()
                    .find(|(_, d)| {
                        d.dirty && !kept.contains(&d.id) && d.path.as_deref().is_some_and(&in_folder)
                    })
                    .map(|(i, d)| (i, d.id, d.display_name().trim_end_matches(" *").trim_end_matches('*').trim().to_owned()))
            })
        })
        .flatten();
        let Some((idx, id, title)) = next else { break };
        select_tab_flow(idx);
        let msg = format!(
            "'{title}' has unsaved changes. Save it before closing the folder?\n\nCancel keeps this tab open."
        );
        match confirm_yes_no_cancel(&frame, "Close Folder", &msg) {
            r if r == ID_YES => {
                if !save_file_flow(false) {
                    kept.push(id);
                    continue;
                }
            }
            r if r == ID_NO => {}
            _ => {
                kept.push(id);
                continue;
            }
        }
        with_ui(|ui| {
            if let Ok(mut m) = ui.model.lock() {
                let _ = m.close_active();
            }
            ui.rebuild_tabs();
        });
    }

    with_ui(|ui| {
        let res = ui
            .model
            .lock()
            .map_err(|_| "lock poisoned".to_owned())
            .and_then(|mut m| m.close_folder_project().map_err(|e| e.to_string()));
        ui.rebuild_tabs();
        ui.refresh_project_tree();
        match res {
            Ok(()) if kept.is_empty() => ui.set_status("Folder closed"),
            Ok(()) => ui.set_status(&format!("Folder closed; {} unsaved tab(s) kept open", kept.len())),
            Err(e) => ui.set_status(&format!("Could not close the folder: {e}")),
        }
    });
}

fn open_umbra_project_flow() {
    let Some(frame) = ui_frame() else { return };
    let Some(path) = pick_open_umbra_project(&frame) else { return };
    let err = with_ui(|ui| {
        let res = ui
            .model
            .lock()
            .map_err(|_| "lock poisoned".to_owned())
            .and_then(|mut m| m.open_umbra_project(&path).map_err(|e| e.to_string()));
        match res {
            Ok(()) => {
                if !ui.project_visible {
                    ui.toggle_project_tree();
                }
                ui.refresh_project_tree();
                ui.set_status(&format!("Opened project: {}", path.display()));
                None
            }
            Err(e) => Some(e),
        }
    })
    .flatten();
    if let Some(msg) = err {
        show_error(&frame, &msg);
    } else {
        start_project_index_flow();
    }
}

fn save_umbra_project_flow() {
    let Some(frame) = ui_frame() else { return };
    let suggested = with_ui(|ui| {
        ui.model
            .lock()
            .ok()
            .and_then(|m| {
                m.settings
                    .active_project_file
                    .as_ref()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "project.umbra".to_owned())
    })
    .unwrap_or_else(|| "project.umbra".to_owned());
    let Some(mut path) = pick_save_umbra_project(&frame, &suggested) else {
        return;
    };
    if path.extension().is_none() {
        path.set_extension("umbra");
    }
    let err = with_ui(|ui| {
        ui.model
            .lock()
            .map_err(|_| "lock poisoned".to_owned())
            .and_then(|mut m| m.save_umbra_project(&path).map_err(|e| e.to_string()))
            .err()
    })
    .flatten();
    if let Some(msg) = err {
        show_error(&frame, &msg);
    } else {
        with_ui(|ui| ui.set_status(&format!("Saved project: {}", path.display())));
    }
}

fn save_file_flow(force_as: bool) -> bool {
    if !sync_or_show_error() {
        return false;
    }
    let Some((frame, current)) = with_ui(|ui| {
        let cur = ui
            .model
            .lock()
            .ok()
            .and_then(|m| m.active_document().and_then(|d| d.path.clone()));
        (ui.frame, cur)
    }) else {
        return false;
    };

    let target = if force_as || current.is_none() {
        let suggested = current
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("untitled.rs");
        let Some(path) = pick_save_file(&frame, suggested) else {
            return false;
        };
        Some(path)
    } else {
        None
    };

    let err = with_ui(|ui| {
        let res = if let Some(path) = target {
            ui.model
                .lock()
                .map_err(|_| "editor state lock poisoned".to_owned())
                .and_then(|mut m| m.save_active_as(path).map_err(|e| e.to_string()))
        } else {
            ui.model
                .lock()
                .map_err(|_| "editor state lock poisoned".to_owned())
                .and_then(|mut m| m.save_active().map_err(|e| e.to_string()))
        };
        match res {
            Ok(()) => {
                ui.rebuild_menu();
                ui.update_active_tab_label();
                ui.update_title();
                ui.update_status();
                None
            }
            Err(e) => Some(e),
        }
    })
    .flatten();

    if let Some(msg) = err {
        show_error(&frame, &msg);
        false
    } else {
        true
    }
}

fn close_tab_at_flow(target_idx: Option<usize>) {
    if !sync_or_show_error() {
        return;
    }
    if let Some(idx) = target_idx {
        select_tab_flow(idx);
    }
    let Some((frame, dirty, title)) = with_ui(|ui| {
        let info = ui
            .model
            .lock()
            .ok()
            .and_then(|m| m.active_document().map(|d| (d.dirty, d.display_name())))
            .unwrap_or((false, "Untitled".into()));
        (ui.frame, info.0, info.1)
    }) else {
        return;
    };

    if dirty {
        let msg = format!("Save changes to '{title}' before closing it?");
        match confirm_yes_no_cancel(&frame, "Umbra", &msg) {
            id if id == ID_YES => {
                if !save_file_flow(false) {
                    return;
                }
            }
            id if id == ID_NO => {}
            _ => return,
        }
    }

    with_ui(|ui| {
        if let Ok(mut m) = ui.model.lock() {
            let _ = m.close_active();
            m.prune_graph_to_scope();
        }
        ui.rebuild_tabs();
        ui.refresh_project_tree();
    });
}

/// `File -> Close All`: closes clean tabs first, then prompts Save / Discard / Cancel per dirty tab,
/// leaving one empty Untitled tab open.
fn close_all_tabs_flow() {
    if !sync_or_show_error() {
        return;
    }
    // Phase 1: Close all clean tabs silently (from right to left so indices stay valid).
    with_ui(|ui| {
        if let Ok(mut m) = ui.model.lock() {
            let mut i = m.documents().len();
            while i > 0 {
                i -= 1;
                let is_clean = m.documents().get(i).is_some_and(|d| !d.dirty);
                if is_clean && m.documents().len() > 1 {
                    let _ = m.close_document_at(i);
                }
            }
        }
        ui.rebuild_tabs();
    });

    // Phase 2: Prompt per remaining dirty tab (Save / Discard / Cancel).
    loop {
        let Some((frame, dirty_info)) = with_ui(|ui| {
            let info = ui.model.lock().ok().and_then(|m| {
                m.documents()
                    .iter()
                    .enumerate()
                    .find(|(_, d)| d.dirty)
                    .map(|(i, d)| (i, d.display_name()))
            });
            (ui.frame, info)
        }) else {
            return;
        };
        let Some((idx, title)) = dirty_info else {
            break;
        };
        select_tab_flow(idx);
        let msg = format!("Save changes to '{title}' before closing all tabs?");
        match confirm_yes_no_cancel(&frame, "Close All", &msg) {
            id if id == ID_YES => {
                if !save_file_flow(false) {
                    return;
                }
            }
            id if id == ID_NO => {}
            _ => return, // Cancel aborts remaining tabs
        }
        with_ui(|ui| {
            if let Ok(mut m) = ui.model.lock() {
                let _ = m.close_active();
            }
            ui.rebuild_tabs();
        });
    }

    // Ensure only a single clean Untitled tab remains.
    with_ui(|ui| {
        if let Ok(mut m) = ui.model.lock() {
            while m.documents().len() > 1 {
                let last = m.documents().len() - 1;
                let _ = m.close_document_at(last);
            }
            if m.active_document().is_some_and(|d| d.path.is_some() || !d.text.is_empty()) {
                let _ = m.close_active();
            }
            m.prune_graph_to_scope();
        }
        ui.rebuild_tabs();
        ui.refresh_project_tree();
    });
}

fn goto_line_flow() {
    let Some((frame, current_line)) = with_ui(|ui| {
        let line = ui
            .active_editor()
            .map(|s| (s.get_current_line() + 1).max(1))
            .unwrap_or(1);
        (ui.frame, line)
    }) else {
        return;
    };
    let Some(value) = prompt_text(&frame, "Go to line", "Line number:", &current_line.to_string())
    else {
        return;
    };
    if let Ok(line) = value.trim().parse::<usize>() {
        with_ui(|ui| {
            if let Some(stc) = ui.active_editor() {
                stc.goto_line(line.saturating_sub(1) as i32);
                stc.ensure_caret_visible();
                ui.update_status();
            }
        });
    }
}

fn find_request_flow(request: FindDialogRequest) {
    if !sync_or_show_error() {
        return;
    }
    let Some(frame) = ui_frame() else { return };

    match request.action {
        FindDialogAction::FindNext => {
            let outcome = with_ui(|ui| {
                let stc = ui.active_editor()?;
                let current = editor::selection(&stc);
                let result = ui
                    .model
                    .lock()
                    .map_err(|_| "lock poisoned".to_owned())
                    .and_then(|m| {
                        m.find_all(&request.needle, request.options)
                            .map_err(|e| e.to_string())
                    });
                match result {
                    Ok(matches) => {
                        if let Some(hit) = matches
                            .iter()
                            .copied()
                            .find(|m| m.start >= current.end)
                            .or_else(|| matches.first().copied())
                        {
                            editor::set_selection(&stc, Selection { start: hit.start, end: hit.end });
                            let line = stc.line_from_position(hit.start as i32);
                            stc.scroll_to_line((line - 3).max(0));
                            stc.ensure_caret_visible();
                            ui.update_status();
                            Some(Ok(true))
                        } else {
                            Some(Ok(false))
                        }
                    }
                    Err(e) => Some(Err(e)),
                }
            })
            .flatten();
            match outcome {
                Some(Ok(false)) => show_info(&frame, "Find", "No matches found."),
                Some(Err(e)) => show_error(&frame, &e),
                _ => {}
            }
        }
        FindDialogAction::Replace => {
            let outcome = with_ui(|ui| {
                let stc = ui.active_editor()?;
                let from = editor::selection(&stc).start;
                let result = ui
                    .model
                    .lock()
                    .map_err(|_| "lock poisoned".to_owned())
                    .and_then(|mut m| {
                        m.replace_one(&request.needle, &request.replacement, request.options, from)
                            .map_err(|e| e.to_string())
                    });
                match result {
                    Ok(Some(hit)) => {
                        ui.refresh_active_editor_from_model(Some(Selection {
                            start: hit.start,
                            end: hit.end,
                        }));
                        Some(Ok(true))
                    }
                    Ok(None) => Some(Ok(false)),
                    Err(e) => Some(Err(e)),
                }
            })
            .flatten();
            match outcome {
                Some(Ok(true)) => find_request_flow(FindDialogRequest {
                    action: FindDialogAction::FindNext,
                    ..request
                }),
                Some(Ok(false)) => show_info(&frame, "Replace", "No matches found."),
                Some(Err(e)) => show_error(&frame, &e),
                _ => {}
            }
        }
        FindDialogAction::ReplaceAll => {
            let outcome = with_ui(|ui| {
                let result = ui
                    .model
                    .lock()
                    .map_err(|_| "lock poisoned".to_owned())
                    .and_then(|mut m| {
                        m.replace_all(&request.needle, &request.replacement, request.options)
                            .map_err(|e| e.to_string())
                    });
                match result {
                    Ok(n) => {
                        ui.refresh_active_editor_from_model(None);
                        let msg = format!("Replaced {n} occurrence(s).");
                        ui.set_status(&msg);
                        Ok(msg)
                    }
                    Err(e) => Err(e),
                }
            });
            match outcome {
                Some(Ok(msg)) => show_info(&frame, "Replace all", &msg),
                Some(Err(e)) => show_error(&frame, &e),
                None => {}
            }
        }
    }
}

fn check_external_change_flow() {
    let Some((frame, pending, dirty)) = with_ui(|ui| {
        let pending = ui
            .model
            .lock()
            .map(|m| m.external_change_pending())
            .unwrap_or(false);
        let dirty = ui
            .model
            .lock()
            .ok()
            .and_then(|m| m.active_document().map(|d| d.dirty))
            .unwrap_or(false);
        (ui.frame, pending, dirty)
    }) else {
        return;
    };
    if !pending {
        return;
    }

    let message = if dirty {
        "The file changed on disk and this tab also has unsaved edits. Reload from disk and discard the tab edits?"
    } else {
        "The file changed on disk. Reload it now?"
    };
    if confirm_yes_no(&frame, "External file change", message) {
        let err = with_ui(|ui| {
            let res = ui
                .model
                .lock()
                .map_err(|_| "lock poisoned".to_owned())
                .and_then(|mut m| m.reload_active_from_disk().map_err(|e| e.to_string()));
            match res {
                Ok(()) => {
                    ui.refresh_active_editor_from_model(None);
                    None
                }
                Err(e) => Some(e),
            }
        })
        .flatten();
        if let Some(msg) = err {
            show_error(&frame, &msg);
        }
    } else {
        with_ui(|ui| {
            if let Ok(mut m) = ui.model.lock() {
                m.acknowledge_external_change();
            }
        });
    }
}

fn confirm_exit_flow() -> bool {
    if !sync_or_show_error() {
        return false;
    }
    let Some((frame, dirty)) = with_ui(|ui| {
        let _ = ui.model.lock().map(|m| {
            let _ = m.persist_session();
            m.flush_on_exit();
        });
        let dirty = ui
            .model
            .lock()
            .map(|m| m.has_dirty_documents())
            .unwrap_or(true);
        (ui.frame, dirty)
    }) else {
        return true;
    };
    !dirty
        || confirm_yes_no(
            &frame,
            "Umbra",
            "One or more documents have unsaved changes. Exit Umbra without saving them?",
        )
}

fn load_model_flow() {
    let Some((frame, client_res, model_info)) = with_ui(|ui| {
        let info = ui.selected_model_info();
        let client = ui
            .model
            .lock()
            .map_err(|_| "lock poisoned".to_owned())
            .and_then(|m| m.make_agent_client().map_err(|e| e.to_string()));
        (ui.frame, client, info)
    }) else {
        return;
    };
    let Some(info) = model_info else {
        show_info(&frame, "Load model", "Select a model first (click Refresh to discover models).");
        return;
    };
    let client = match client_res {
        Ok(c) => c,
        Err(e) => {
            show_error(&frame, &e);
            return;
        }
    };
    match show_model_load_dialog(&frame, client, info) {
        Ok(msg) => {
            with_ui(|ui| ui.set_status(&msg));
        }
        Err(e) => show_localized_error(&frame, active_ui_lang(), &e),
    }
}

fn stop_model_flow() {
    let Some((frame, client_res, model_info)) = with_ui(|ui| {
        let info = ui.selected_model_info();
        let client = ui
            .model
            .lock()
            .map_err(|_| "lock poisoned".to_owned())
            .and_then(|m| m.make_agent_client().map_err(|e| e.to_string()));
        (ui.frame, client, info)
    }) else {
        return;
    };
    let Some(info) = model_info else {
        show_info(&frame, "Stop model", "No model selected.");
        return;
    };
    let client = match client_res {
        Ok(c) => c,
        Err(e) => {
            show_error(&frame, &e);
            return;
        }
    };
    with_ui(|ui| ui.set_status(&format!("Stopping {}…", info.id)));
    thread::spawn(move || {
        let res = client.unload_model(&info).map_err(|e| e.to_string());
        run_on_ui(move || match res {
            Ok(msg) => {
                with_ui(|ui| ui.set_status(&msg));
            }
            Err(e) => {
                if let Some(f) = ui_frame() {
                    show_error(&f, &e);
                }
            }
        });
    });
}

fn validate_active_flow() {
    if !sync_or_show_error() {
        return;
    }
    let Some(frame) = ui_frame() else { return };
    let prepared = with_ui(|ui| {
        if ui.agent.busy {
            return None;
        }
        let stc = ui.active_editor()?;
        let selected = editor::selected_text(&stc);
        match ui.prepare_agent_request(selected.clone()) {
            Ok((client, model, _snap, context, _history)) => {
                let code_text = selected
                    .or_else(|| context.active_file_text.clone())
                    .unwrap_or_default();
                let file_path = context
                    .active_file_path
                    .clone()
                    .unwrap_or_else(|| "Untitled".to_owned());
                let lang = context
                    .active_language
                    .clone()
                    .unwrap_or_else(|| "Plain text".to_owned());
                let prof = context.settings.active_profile();
                let validation_gen = ui
                    .model
                    .lock()
                    .map(|m| m.validation_generation)
                    .unwrap_or(0);
                let cancel = agent::shared_cancel_flag();
                ui.agent.begin(cancel.clone());
                ui.set_status("Validating code against project criteria…");
                Some(Ok((
                    client,
                    model,
                    file_path,
                    lang,
                    code_text,
                    prof.validation_criteria,
                    prof.ignored_findings,
                    validation_gen,
                    cancel,
                )))
            }
            Err(e) => Some(Err(e)),
        }
    })
    .flatten();

    let Some(prepared) = prepared else { return };
    let (client, model, file_path, lang, code_text, criteria, ignored, validation_gen, cancel) =
        match prepared {
            Ok(v) => v,
            Err(e) => {
                show_error(&frame, &e);
                return;
            }
        };

    thread::spawn(move || {
        let mut batcher = StreamBatcher::new(false);
        let res = client
            .validate_code(
                model.as_deref(),
                &file_path,
                &lang,
                &code_text,
                &criteria,
                &ignored,
                &cancel,
                |ev| batcher.push(ev),
            )
            .map_err(|e| e.to_string());
        batcher.flush();
        run_on_ui(move || {
            let interrupted = with_ui(|ui| {
                ui.agent.finish();
                ui.dispatch_pending_force_send()
            })
            .unwrap_or(false);
            if interrupted {
                return;
            }
            let still_fresh = with_ui(|ui| {
                ui.model
                    .lock()
                    .map(|m| m.validation_generation == validation_gen)
                    .unwrap_or(false)
            })
            .unwrap_or(false);
            if !still_fresh {
                with_ui(|ui| ui.set_status("Validation results discarded because the buffer changed"));
                return;
            }
            match res {
                Ok(findings) => {
                    let count = findings.len();
                    with_ui(|ui| {
                        ui.apply_validation_findings(findings);
                        ui.set_status(&format!("Validation complete: {count} finding(s)"));
                    });
                }
                Err(e) if e.to_ascii_lowercase().contains("cancel") => {
                    with_ui(|ui| {
                        let lang = ui
                            .model
                            .lock()
                            .map(|m| m.settings.ui_language)
                            .unwrap_or_default();
                        let note = tr(lang, "err.cancelled");
                        ui.agent.append_status_note(note, note);
                        ui.set_status("Validation cancelled");
                    });
                }
                Err(e) => {
                    if let Some(f) = ui_frame() {
                        show_localized_error(&f, active_ui_lang(), &e);
                    }
                }
            }
        });
    });
}

fn autocomplete_caret_flow() {
    if !sync_or_show_error() {
        return;
    }
    let Some(frame) = ui_frame() else { return };
    let prepared = with_ui(|ui| {
        if ui.agent.busy {
            return None;
        }
        let stc = ui.active_editor()?;
        let text = stc.get_text();
        let caret = stc.get_current_pos().max(0) as usize;
        let clamped = caret.min(text.len());
        // Ensure UTF-8 boundary
        let mut split = clamped;
        while split > 0 && !text.is_char_boundary(split) {
            split -= 1;
        }
        let prefix = text[..split].to_owned();
        let suffix = text[split..].to_owned();
        let snapshot_hash = crate::embeddings::text_hash(&text);
        match ui.prepare_agent_request(None) {
            Ok((client, model, snap, context, _history)) => {
                let lang = context
                    .active_language
                    .unwrap_or_else(|| "Plain text".to_owned());
                let active_mod = context.active_module;
                let cancel = agent::shared_cancel_flag();
                ui.agent.begin(cancel.clone());
                ui.set_status("Generating autocomplete at caret…");
                Some(Ok((
                    client,
                    model,
                    snap,
                    active_mod,
                    lang,
                    prefix,
                    suffix,
                    split,
                    snapshot_hash,
                    cancel,
                )))
            }
            Err(e) => Some(Err(e)),
        }
    })
    .flatten();

    let Some(prepared) = prepared else { return };
    let (client, model, snap, active_mod, lang, prefix, suffix, caret, orig_hash, cancel) =
        match prepared {
            Ok(v) => v,
            Err(e) => {
                show_error(&frame, &e);
                return;
            }
        };

    thread::spawn(move || {
        let res = client
            .autocomplete_at_caret(
                model.as_deref(),
                &lang,
                Some(&snap),
                active_mod.as_deref(),
                &prefix,
                &suffix,
                &cancel,
            )
            .map_err(|e| e.to_string());
        run_on_ui(move || {
            with_ui(|ui| {
                ui.agent.finish();
                if ui.dispatch_pending_force_send() {
                    return;
                }
                match res {
                    Ok(snippet) if !snippet.is_empty() => {
                        if let Some(stc) = ui.active_editor() {
                            let cur_text = stc.get_text();
                            let cur_caret = stc.get_current_pos().max(0) as usize;
                            // Insert undoably ONLY if document & caret have not changed!
                            if crate::embeddings::text_hash(&cur_text) == orig_hash
                                && cur_caret == caret
                            {
                                stc.insert_text(caret as i32, &snippet);
                                let new_pos = (caret + snippet.len()) as i32;
                                stc.goto_pos(new_pos);
                                stc.ensure_caret_visible();
                                ui.set_status("Autocomplete inserted (Ctrl+Z to undo)");
                            } else {
                                ui.set_status("Autocomplete discarded because buffer or caret changed");
                            }
                        }
                    }
                    Ok(_) => ui.set_status("No autocomplete suggestion"),
                    Err(e) => ui.set_status(&format!("Autocomplete failed: {e}")),
                }
            });
        });
    });
}

fn attach_image_flow() {
    let Some((frame, vision_ok)) = with_ui(|ui| (ui.frame, ui.agent.vision_enabled())) else {
        return;
    };
    if !vision_ok {
        show_info(
            &frame,
            "Image attachments",
            "Select a vision-capable model to attach images.",
        );
        return;
    }
    let Some(path) = pick_image_file(&frame) else {
        return;
    };
    match ImageAttachment::from_file(&path) {
        Ok(att) => {
            with_ui(|ui| {
                let label = att.label.clone();
                if ui.agent.add_image(att) {
                    ui.set_status(&format!("Attached image: {label}"));
                }
            });
        }
        Err(e) => show_error(&frame, &e),
    }
}

fn ask_agent_flow() {
    if !sync_or_show_error() {
        return;
    }
    let gathered = with_ui(|ui| {
        if ui.agent.busy && ui.agent.queued_messages.is_none() {
            ui.set_status("The agent is busy; wait for the current answer or cancel it");
            return None;
        }
        let prompt = ui.agent.input.get_value().trim().to_owned();
        let images = if ui.current_model_supports_vision() {
            ui.agent.take_images()
        } else {
            Vec::new()
        };
        if prompt.is_empty() && images.is_empty() {
            return None;
        }
        let effective_prompt = if prompt.is_empty() {
            "Describe and analyze the attached image(s).".to_owned()
        } else {
            prompt
        };
        Some((effective_prompt, images))
    })
    .flatten();
    if let Some((prompt, images)) = gathered {
        run_agent_prompt(prompt.clone(), prompt, images, true);
    }
}

fn force_send_agent_flow() {
    if !sync_or_show_error() {
        return;
    }
    let action = with_ui(|ui| {
        let typed = ui.agent.input.get_value().trim().to_owned();
        let typed_images = if ui.current_model_supports_vision() {
            ui.agent.take_images()
        } else {
            Vec::new()
        };
        let queued = ui.agent.take_queued_messages();

        let mut parts: Vec<String> = Vec::new();
        let mut images: Vec<ImageAttachment> = Vec::new();
        for q in queued {
            if !q.prompt.trim().is_empty() {
                parts.push(q.prompt.trim().to_owned());
            }
            images.extend(q.images);
        }
        if !typed.is_empty() {
            parts.push(typed);
        }
        images.extend(typed_images);

        if parts.is_empty() && images.is_empty() {
            return None;
        }
        let combined = if parts.is_empty() {
            "Describe and analyze the attached image(s).".to_owned()
        } else {
            parts.join("\n\n")
        };

        if !ui.agent.busy {
            return Some((combined, images, false));
        }

        ui.agent.input.set_value("");
        ui.pending_force_send = Some((combined.clone(), combined, images));
        ui.agent.interrupt_for_force_send();
        ui.set_status("Interrupting current step to send your message…");
        Some((String::new(), Vec::new(), true))
    })
    .flatten();

    if let Some((prompt, images, false)) = action {
        run_agent_prompt(prompt.clone(), prompt, images, true);
    }
}

/// Sends `prompt` to the agent (shown in the transcript as `shown`). `clear_input` empties the
/// prompt box (for prompts typed there).
fn run_agent_prompt(prompt: String, shown: String, images: Vec<ImageAttachment>, clear_input: bool) {
    if !sync_or_show_error() {
        return;
    }
    let Some(frame) = ui_frame() else { return };

    let prepared = with_ui(|ui| {
        if ui.agent.busy {
            if ui.agent.enqueue_user_message(prompt.clone(), shown.clone(), images.clone()) {
                if clear_input {
                    ui.agent.input.set_value("");
                }
                ui.set_status("Message queued: it will be sent to the AI after the current step");
                return None;
            }
            ui.set_status("The agent is busy; wait for the current answer or cancel it");
            return None;
        }
        let supports_vision = ui.current_model_supports_vision();
        let effective_prompt = prompt;
        let tool_mode = ui
            .model
            .lock()
            .map(|m| m.settings.tool_execution_mode)
            .unwrap_or_default();
        let selection = ui.active_editor().and_then(|stc| editor::selected_text(&stc));
        match ui.prepare_agent_request(selection) {
            Ok((client, model, snapshot, context, history)) => {
                let default_cwd = context.working_directory.clone();
                ui.task_directory_grants.clear();
                if let Some(view) = &mut ui.progress_view { view.begin_message(); }
                if clear_input {
                    ui.agent.input.set_value("");
                }
                ui.agent.append_user(&shown, images.len());
                let cancel = agent::shared_cancel_flag();
                let queued = agent::shared_message_queue();
                ui.agent.begin_with_queue(cancel.clone(), queued.clone());
                ui.set_status("Agent is generating response…");
                Some(Ok((
                    client,
                    model,
                    supports_vision,
                    snapshot,
                    context,
                    history,
                    effective_prompt,
                    images,
                    tool_mode,
                    default_cwd,
                    cancel,
                    queued,
                )))
            }
            Err(e) => Some(Err(e)),
        }
    })
    .flatten();

    let Some(prepared) = prepared else { return };
    let (
        client,
        model,
        supports_vision,
        snapshot,
        context,
        mut history,
        prompt,
        images,
        tool_mode,
        default_cwd,
        cancel,
        queued,
    ) = match prepared {
        Ok(v) => v,
        Err(e) => {
            show_error(&frame, &e);
            return;
        }
    };

    thread::spawn(move || {
        let mut batcher = StreamBatcher::new(true);
        let cancel_for_tools = cancel.clone();
        let mut directories = tools::ToolDirectories::new(
            default_cwd.as_deref(), &context.project_roots, &context.approved_directories,
        );
        let result = client
            .ask_streaming(
                model.as_deref(),
                supports_vision,
                &snapshot,
                &context,
                &mut history,
                &prompt,
                &images,
                tool_mode,
                &cancel,
                &queued,
                |event| batcher.push(event),
                |tool_name, args, emit| {
                    let mut approve = |name: &str, tool_args: &serde_json::Value| -> bool {
                        let (tx, rx) = mpsc::channel();
                        let name_owned = name.to_owned();
                        let args_owned = tool_args.clone();
                        run_on_ui(move || {
                            let allowed = if name_owned == "edit_module" {
                                // Show the change as a diff instead of raw arguments.
                                match with_ui(|ui| ui.preview_module_edit(&args_owned)) {
                                    Some(Ok((title, diff))) => ui_frame()
                                        .map(|f| dialogs::confirm_diff(&f, &title, &diff))
                                        .unwrap_or(false),
                                    // Invalid edits are allowed through so the tool reports the error.
                                    _ => true,
                                }
                            } else {
                                ui_frame()
                                    .map(|f| confirm_tool_permission(&f, &name_owned, &args_owned))
                                    .unwrap_or(false)
                            };
                            let _ = tx.send(allowed);
                        });
                        rx.recv().unwrap_or(false)
                    };
                    let mut app_bridge = |req: AppToolRequest| -> Result<ToolOutput, String> {
                        let (tx, rx) = mpsc::channel();
                        run_on_ui(move || {
                            let res = with_ui(|ui| ui.handle_app_tool_request(req))
                                .unwrap_or_else(|| Err("UI controller unavailable.".into()));
                            let _ = tx.send(res);
                        });
                        rx.recv()
                            .unwrap_or_else(|_| Err("UI thread closed before responding.".into()))
                    };
                    if tool_name == "codegraph_open_file" {
                        return tools::open_code_file_tool(args, default_cwd.as_deref(), &mut app_bridge);
                    }
                    if tool_name.starts_with("codegraph_") {
                        return app_bridge(AppToolRequest::QueryCodeGraph { name: tool_name.to_owned(), args: args.clone() })
                            .unwrap_or_else(|e| ToolOutput::text(format!("ERROR: {e}")));
                    }
                    let mut on_progress = |msg: String| emit(AgentEvent::Progress(msg));
                    directories.execute(
                        tool_name,
                        args,
                        tool_mode,
                        default_cwd.as_deref(),
                        &cancel_for_tools,
                        &mut on_progress,
                        &mut approve,
                        &mut app_bridge,
                    )
                },
            )
            .map_err(|e| e.to_string());
        batcher.flush();
        run_on_ui(move || {
            with_ui(|ui| ui.finish_agent_ask(result, history));
        });
    });
}

/// Runs a project tree right-click action on the item stored in `tree_context`.
fn tree_action_flow(id: Id) {
    let Some((payload, report, module)) = with_ui(|ui| {
        let payload = ui.tree_context.clone()?;
        let report = ui.report_target_for(&payload)?;
        let path = match &payload {
            TreeItemPayload::Symbol { path, .. } | TreeItemPayload::Module(path) | TreeItemPayload::File(path) => path.clone(),
            TreeItemPayload::Directory(_) => return None,
        };
        let module = ui
            .model
            .lock()
            .ok()
            .and_then(|m| m.graph_snapshot().module_name_for_path(&path))
            .unwrap_or_else(|| path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
        Some((payload, report, module))
    })
    .flatten() else {
        return;
    };

    let (path, symbol) = match &payload {
        TreeItemPayload::Symbol { path, line, name, kind, id, .. } => {
            (path.clone(), Some((name.clone(), kind.clone(), id.clone(), *line)))
        }
        TreeItemPayload::Module(path) | TreeItemPayload::File(path) => (path.clone(), None),
        TreeItemPayload::Directory(_) => return,
    };
    let subject = match &symbol {
        Some((name, kind, id, line)) => format!(
            "the {kind} `{name}` (symbol_id `{id}`) in module `{module}` ({}, line {line})",
            path.display()
        ),
        None => format!("the module `{module}` ({})", path.display()),
    };
    let short = symbol
        .as_ref()
        .map(|(name, ..)| format!("`{name}`"))
        .unwrap_or_else(|| format!("`{module}`"));

    match id {
        ID_TREE_EXPLAIN => run_agent_prompt(
            format!(
                "Explain {subject}. Look it up with the CodeGraph tools first, then describe what it does and its role in the project."
            ),
            format!("Explain {short}"),
            Vec::new(),
            false,
        ),
        ID_TREE_LEAKS => {
            let how = match &symbol {
                Some((_, _, sym_id, _)) => format!(
                    "Use the check_memory tool with module `{module}` and symbol_id `{sym_id}`, then confirm each finding in the source."
                ),
                None => "Go through its functions with the CodeGraph tools (use check_memory on the ones that allocate, open or hold resources) and confirm each finding in the source.".to_owned(),
            };
            run_agent_prompt(
                format!(
                    "Check {subject} for memory and resource leaks: allocations never freed, handles or files left open, reference cycles, unbounded growth, and cleanup skipped on error paths. {how} Report each problem with its line and a suggested fix, or say clearly that none were found."
                ),
                format!("Check {short} for leaks"),
                Vec::new(),
                false,
            );
        }
        ID_TREE_REFACTOR => {
            if let TreeItemPayload::Symbol { path, line, byte, end_byte, name, .. } = payload {
                open_file_at_symbol_flow(path, line, byte, name);
                with_ui(|ui| {
                    if let Some(stc) = ui.active_editor() {
                        let len = stc.get_length().max(0);
                        let start = (byte as i32).min(len);
                        let end = (end_byte as i32).clamp(start, len);
                        stc.set_selection(start, end);
                    }
                });
                focused_edit_flow(FocusedEditAction::Refactor);
            }
        }
        ID_TREE_REPORT_OPEN | ID_TREE_REPORT_NEW => {
            let subject = crate::agent::ReportSubject {
                module: module.clone(),
                path: path.clone(),
                symbol: symbol.clone(),
            };
            if id == ID_TREE_REPORT_OPEN {
                open_report_view(report, Some(subject));
            } else {
                generate_report_flow(report, subject);
            }
        }
        _ => {}
    }
}

/// The open report window for `json`, if any.
fn report_view_index(ui: &mut UiController, json: &std::path::Path) -> Option<usize> {
    ui.report_views.retain(|v| v.frame.is_valid());
    ui.report_views.iter().position(|v| v.json_path == json)
}

/// Brings up the report window for `json` (creating it if needed). Returns false without a
/// main window.
fn ensure_report_view(json: &std::path::Path, subject: Option<crate::agent::ReportSubject>) -> bool {
    let Some(frame) = ui_frame() else { return false };
    let created = with_ui(|ui| {
        if let Some(i) = report_view_index(ui, json) {
            let view = &mut ui.report_views[i];
            if subject.is_some() {
                view.subject = subject.clone();
            }
            view.raise();
            return None;
        }
        let lang = ui.model.lock().map(|m| m.settings.ui_language).unwrap_or_default();
        let view = super::report_view::ReportView::create(&frame, json.to_path_buf(), subject.clone(), lang);
        let handles = (
            view.frame.clone(),
            view.open_btn.clone(),
            view.regen_btn.clone(),
            view.stop_btn.clone(),
            view.prompt_btn.clone(),
            view.web.clone(),
        );
        ui.report_views.push(view);
        Some(handles)
    });
    let Some(created) = created else { return false };
    if let Some((view_frame, open_btn, regen_btn, stop_btn, prompt_btn, web)) = created {
        // Code links in the report ("small.rs:24 · in count_words") open the file in the
        // editor instead of navigating the report window away.
        {
            use wxdragon::event::WebViewEvents;
            web.on_navigating(move |ev| {
                let Some((path, line)) = ev.get_url().as_deref().and_then(parse_source_link) else {
                    return;
                };
                ev.event.event.veto();
                run_on_ui(move || {
                    if !path.is_file() {
                        with_ui(|ui| ui.set_status(&format!("File not found: {}", path.display())));
                        return;
                    }
                    open_file_at_line_flow(Some(path), Some(line));
                    if let Some(frame) = ui_frame() {
                        frame.raise();
                    }
                });
            });
        }
        {
            let path = json.to_path_buf();
            prompt_btn.on_click(move |_| {
                let path = path.clone();
                run_on_ui(move || edit_report_prompt_flow(path));
            });
        }
        let path = json.to_path_buf();
        {
            let path = path.clone();
            open_btn.on_click(move |_| {
                if !open_report_in_browser(&path) {
                    with_ui(|ui| ui.set_status(&format!("Could not open {}", path.display())));
                }
            });
        }
        {
            let path = path.clone();
            regen_btn.on_click(move |_| {
                let path = path.clone();
                run_on_ui(move || {
                    let subject = with_ui(|ui| {
                        report_view_index(ui, &path).and_then(|i| ui.report_views[i].subject.clone())
                    })
                    .flatten();
                    if let Some(subject) = subject {
                        generate_report_flow(path, subject);
                    }
                });
            });
        }
        {
            let path = path.clone();
            stop_btn.on_click(move |_| {
                with_ui(|ui| {
                    if let Some(i) = report_view_index(ui, &path) {
                        ui.report_views[i].stop();
                    }
                });
            });
        }
        view_frame.on_close(move |ev| {
            ev.skip(true);
            let path = path.clone();
            run_on_ui(move || {
                with_ui(|ui| {
                    if let Some(i) = report_view_index(ui, &path) {
                        // A generation in progress keeps running and still saves the report.
                        ui.report_views.remove(i);
                    }
                });
            });
        });
    }
    true
}

/// "Edit prompt…" in a report window: edits the report prompt setting, then optionally
/// regenerates that report with it.
fn edit_report_prompt_flow(json: PathBuf) {
    let Some((parent, current, subject, lang, appearance)) = with_ui(|ui| {
        let i = report_view_index(ui, &json)?;
        let view = &ui.report_views[i];
        let (current, lang, appearance) = ui
            .model
            .lock()
            .map(|m| (m.settings.report_prompt.clone(), m.settings.ui_language, m.settings.appearance))
            .ok()?;
        Some((view.frame.clone(), current, view.subject.clone(), lang, appearance))
    })
    .flatten() else {
        return;
    };
    let busy = with_ui(|ui| report_view_index(ui, &json).is_some_and(|i| ui.report_views[i].is_generating()))
        .unwrap_or(false);
    let choice = dialogs::edit_report_prompt(&parent, &current, subject.is_some() && !busy, lang, appearance);
    let (text, regenerate) = match choice {
        Some(dialogs::ReportPromptChoice::Save(t)) => (t, false),
        Some(dialogs::ReportPromptChoice::SaveAndRegenerate(t)) => (t, true),
        None => return,
    };
    with_ui(|ui| {
        if let Ok(mut m) = ui.model.lock() {
            m.settings.report_prompt = if text.trim().is_empty() {
                crate::reports::DEFAULT_REPORT_PROMPT.to_owned()
            } else {
                text
            };
            let _ = m.save_settings();
        }
        ui.set_status("Report prompt saved");
    });
    if regenerate {
        if let Some(subject) = subject {
            generate_report_flow(json, subject);
        }
    }
}

/// An AI edit that Ctrl+Z / Ctrl+Y can step from outside the editor: the editor (tab index)
/// and hashes of its text before and after.
#[derive(Clone, Copy)]
struct AiEdit {
    index: usize,
    before: u64,
    after: u64,
}

fn text_hash(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

/// Hides the floating bar shortly after the pointer left the editor or the bar, unless it is
/// now on the bar or back in the editor by then.
fn schedule_bar_leave_check() {
    thread::spawn(|| {
        thread::sleep(Duration::from_millis(200));
        run_on_ui(|| {
            with_ui(|ui| {
                if ui.selection_toolbar.is_visible()
                    && !ui.selection_toolbar.pointer_on_bar()
                    && ui.last_pointer_client.is_none()
                {
                    ui.toolbar_armed = false;
                    ui.selection_toolbar.hide();
                }
            });
        });
    });
}

/// `text` with lines `start..=end` (1-based) replaced by `code`; `end == start - 1` inserts
/// before `start`. Errors when the range is outside the text.
fn splice_lines(text: &str, start: usize, end: usize, code: &str) -> Result<String, String> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let n = lines.len();
    if start == 0 || start > n + 1 {
        return Err(format!("start_line {start} is outside the file (it has {n} lines)."));
    }
    if end + 1 < start || end > n {
        return Err(format!("end_line {end} is invalid for start_line {start} (the file has {n} lines)."));
    }
    let mut out: String = lines[..start - 1].concat();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(code);
    let rest = lines[end.max(start - 1)..].concat();
    if !rest.is_empty() && !code.is_empty() && !code.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&rest);
    Ok(out)
}

/// `file:///path/to/x.rs#L24` → (path, 24). Reports link code lines this way; the report page
/// itself (`.html`) and links without a line are left alone.
fn parse_source_link(url: &str) -> Option<(PathBuf, usize)> {
    let rest = url.strip_prefix("file://")?;
    let (path, frag) = rest.split_once('#')?;
    let line = frag.strip_prefix('L')?.parse::<usize>().ok().filter(|l| *l > 0)?;
    if path.ends_with(".html") {
        return None;
    }
    let mut bytes = Vec::with_capacity(path.len());
    let raw = path.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%' && i + 2 < raw.len() {
            if let Ok(b) = u8::from_str_radix(&path[i + 1..i + 3], 16) {
                bytes.push(b);
                i += 3;
                continue;
            }
        }
        bytes.push(raw[i]);
        i += 1;
    }
    Some((PathBuf::from(String::from_utf8_lossy(&bytes).into_owned()), line))
}

/// Shows a saved report in its window. Re-renders the HTML from the JSON first, so reports
/// saved by older versions pick up the current layout.
fn open_report_view(json: PathBuf, subject: Option<crate::agent::ReportSubject>) {
    let report = match crate::reports::load(&json) {
        Ok(r) => r,
        Err(e) => {
            with_ui(|ui| ui.set_status(&format!("Could not read {}: {e}", json.display())));
            return;
        }
    };
    let html = crate::reports::html_path_for(&json);
    if let Err(e) = std::fs::write(&html, crate::reports::render_html(&report)) {
        with_ui(|ui| ui.set_status(&format!("Could not write {}: {e}", html.display())));
    }
    if !ensure_report_view(&json, subject) {
        return;
    }
    with_ui(|ui| {
        if let Some(i) = report_view_index(ui, &json) {
            if !ui.report_views[i].is_generating() {
                ui.report_views[i].show_report();
            }
        }
    });
}

/// The tree's "HTML workflow": its own pipeline (not the chat). Collects the code context,
/// asks the model for a structured JSON report, saves it as JSON + HTML and shows it in the
/// report window, which displays progress meanwhile.
fn generate_report_flow(json: PathBuf, subject: crate::agent::ReportSubject) {
    if !sync_or_show_error() {
        return;
    }
    let busy = with_ui(|ui| report_view_index(ui, &json).is_some_and(|i| ui.report_views[i].is_generating()))
        .unwrap_or(false);
    if busy {
        ensure_report_view(&json, None);
        return;
    }
    let prepared = with_ui(|ui| ui.prepare_agent_request(None)).unwrap_or_else(|| Err("UI unavailable".into()));
    let (client, model, snapshot, report_prompt) = match prepared {
        Ok((client, model, snapshot, context, _)) => (client, model, snapshot, context.settings.report_prompt),
        Err(e) => {
            if let Some(frame) = ui_frame() {
                show_error(&frame, &e);
            }
            return;
        }
    };
    if !ensure_report_view(&json, Some(subject.clone())) {
        return;
    }
    let cancel = agent::shared_cancel_flag();
    with_ui(|ui| {
        if let Some(i) = report_view_index(ui, &json) {
            ui.report_views[i].begin(cancel.clone());
        }
        ui.set_status("Generating workflow report…");
    });

    thread::spawn(move || {
        let progress = |line: String, json: &PathBuf| {
            let json = json.clone();
            run_on_ui(move || {
                with_ui(|ui| {
                    if let Some(i) = report_view_index(ui, &json) {
                        ui.report_views[i].push_progress(line);
                    }
                });
            });
        };
        let result = client
            .generate_workflow_report(model.as_deref(), &snapshot, &subject, None, &report_prompt, &cancel, |event| match event {
                AgentEvent::Progress(msg) => progress(msg, &json),
                _ => {}
            })
            .map_err(|e| e.to_string())
            .and_then(|mut report| {
                let dir = json.parent().map(PathBuf::from).unwrap_or_default();
                // Show the file relative to the project folder (the reports folder's parent).
                if let Some(project) = dir.parent() {
                    if let Ok(rel) = std::path::Path::new(&report.file).strip_prefix(project) {
                        report.file = rel.display().to_string();
                    }
                }
                let name = json.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                crate::reports::save(&dir, &name, &report)
                    .map(|_| report)
                    .map_err(|e| format!("Could not save the report: {e}"))
            });
        run_on_ui(move || {
            with_ui(|ui| {
                let view = report_view_index(ui, &json);
                match result {
                    Ok(_) => {
                        if let Some(i) = view {
                            ui.report_views[i].show_report();
                        }
                        ui.set_status(&format!("Report saved: {}", json.display()));
                    }
                    Err(e) => {
                        let cancelled = e.to_ascii_lowercase().contains("cancel");
                        if let Some(i) = view {
                            ui.report_views[i].show_error(if cancelled { "Stopped." } else { &e });
                        }
                        ui.set_status(if cancelled { "Report cancelled" } else { "Report failed" });
                    }
                }
            });
        });
    });
}

fn focused_edit_flow(action: FocusedEditAction) {
    if !sync_or_show_error() {
        return;
    }
    let Some(frame) = ui_frame() else { return };

    // For Fix, let the user select validation criteria before generating the diff!
    let chosen_criteria: Option<Vec<ValidationCriterion>> = if action == FocusedEditAction::Fix {
        let (base_criteria, ui_lang, appearance) = with_ui(|ui| {
            ui.model
                .lock()
                .map(|m| {
                    (
                        m.settings.active_profile().validation_criteria,
                        m.settings.ui_language,
                        m.settings.appearance,
                    )
                })
                .unwrap_or_else(|_| {
                    (
                        crate::validation::default_validation_criteria(),
                        UiLanguage::English,
                        UiAppearance::System,
                    )
                })
        })
        .unwrap_or_else(|| {
            (
                crate::validation::default_validation_criteria(),
                UiLanguage::English,
                UiAppearance::System,
            )
        });
        let Some(picked) =
            dialogs::show_fix_criteria_dialog(&frame, &base_criteria, ui_lang, appearance)
        else {
            return;
        };
        Some(picked)
    } else {
        None
    };

    let prepared = with_ui(|ui| {
        if ui.agent.busy {
            return None;
        }
        let stc = ui.active_editor()?;
        let selection_range = editor::selection(&stc);
        let Some(selected) = editor::selected_text(&stc) else {
            ui.set_status("Select code before using focused AI actions");
            return None;
        };
        match ui.prepare_agent_request(Some(selected)) {
            Ok((client, model, snapshot, context, history)) => {
                ui.agent.append_user(&format!("{} selection", action.label()), 0);
                let cancel = agent::shared_cancel_flag();
                ui.agent.begin(cancel.clone());
                ui.set_status(&format!("Agent: {} selection…", action.label()));
                Some(Ok((
                    client,
                    model,
                    snapshot,
                    context,
                    history,
                    cancel,
                    selection_range,
                )))
            }
            Err(e) => Some(Err(e)),
        }
    })
    .flatten();

    let Some(prepared) = prepared else { return };
    let (client, model, snapshot, context, mut history, cancel, selection_range) = match prepared {
        Ok(v) => v,
        Err(e) => {
            show_error(&frame, &e);
            return;
        }
    };

    thread::spawn(move || {
        let mut batcher = StreamBatcher::new(false);
        let result = client
            .propose_edit(
                model.as_deref(),
                &snapshot,
                &context,
                &mut history,
                action,
                chosen_criteria.as_deref(),
                &cancel,
                |event| batcher.push(event),
            )
            .map_err(|e| e.to_string());
        batcher.flush();
        run_on_ui(move || finish_edit_proposal_flow(result, history, selection_range));
    });
}

fn finish_edit_proposal_flow(
    result: Result<EditProposal, String>,
    history: ConversationHistory,
    selection: Selection,
) {
    let Some(frame) = ui_frame() else { return };

    let proposal = with_ui(|ui| {
        ui.agent.finish();
        if let Ok(mut m) = ui.model.lock() {
            m.conversation = history;
        }
        match result {
            Ok(p) if p.action == FocusedEditAction::Explain => {
                ui.agent.stream_event(AgentEvent::Delta(p.explanation));
                ui.agent.stream_event(AgentEvent::Done);
                ui.set_status("Explanation complete");
                None
            }
            Ok(p) => {
                if !p.validation_findings.is_empty() {
                    ui.apply_validation_findings(p.validation_findings.clone());
                }
                ui.agent.stream_event(AgentEvent::Delta(format!(
                    "\nProposed {} edit generated.\n",
                    p.action.label()
                )));
                let current = ui.active_editor().map(|s| s.get_text()).unwrap_or_default();
                Some((p, current))
            }
            Err(e) if e.to_ascii_lowercase().contains("cancel") => {
                let lang = ui
                    .model
                    .lock()
                    .map(|m| m.settings.ui_language)
                    .unwrap_or_default();
                if ui.pending_force_send.is_some() {
                    ui.agent.append_status_note(
                        "Interrupted by new message.",
                        "Interrupted by new message.",
                    );
                    ui.dispatch_pending_force_send();
                } else {
                    let note = tr(lang, "err.cancelled");
                    ui.agent.append_status_note(note, note);
                    ui.set_status("Agent request cancelled");
                }
                None
            }
            Err(e) => {
                ui.agent.append_error(&e);
                ui.set_status("Focused AI action failed");
                ui.dispatch_pending_force_send();
                None
            }
        }
    })
    .flatten();

    let Some((p, current)) = proposal else { return };
    if !current
        .get(selection.start..selection.end)
        .is_some_and(|v| v == p.original)
    {
        show_error(
            &frame,
            "The selection changed while the agent was working. The proposal was not applied.",
        );
        return;
    }

    if dialogs::confirm_diff(&frame, &format!("{} selection", p.action.label()), &p.diff) {
        let mut next = current;
        next.replace_range(selection.start..selection.end, &p.replacement);
        let new_sel = Selection {
            start: selection.start,
            end: selection.start + p.replacement.len(),
        };
        with_ui(|ui| {
            if let Ok(mut m) = ui.model.lock() {
                let _ = m.sync_active_text(next);
            }
            ui.refresh_active_editor_from_model(Some(new_sel));
            ui.set_status("AI edit applied");
        });
    } else {
        with_ui(|ui| ui.set_status("AI edit rejected"));
    }
}

fn start_project_index_flow() {
    if !sync_or_show_error() {
        return;
    }
    let Some(frame) = ui_frame() else { return };

    let config = with_ui(|ui| {
        if ui.index_busy {
            return None;
        }
        let mut cfg = ui
            .model
            .lock()
            .map(|m| m.settings.project.clone())
            .unwrap_or_default();
        if cfg.entries.is_empty() {
            let parent = ui.model.lock().ok().and_then(|m| {
                m.active_document()
                    .and_then(|d| d.path.as_ref())
                    .and_then(|p| p.parent())
                    .map(PathBuf::from)
            });
            if let Some(parent) = parent {
                cfg = ProjectConfig::from_root(parent);
            } else {
                return Some(Err("Add a folder or file in CodeGraph Project first."));
            }
        }
        ui.index_busy = true;
        ui.set_status("Indexing CodeGraph project in background…");
        Some(Ok(cfg))
    })
    .flatten();

    let Some(config) = config else { return };
    let config = match config {
        Ok(c) => c,
        Err(msg) => {
            show_error(&frame, msg);
            return;
        }
    };

    thread::spawn(move || {
        let result = AppModel::build_project_index(&config)
            .map(|(graph, summary)| (graph, summary, config))
            .map_err(|e| e.to_string());
        run_on_ui(move || finish_project_index_flow(result));
    });
}

fn finish_project_index_flow(result: Result<(CodeGraphService, IndexSummary, ProjectConfig), String>) {
    let Some(frame) = ui_frame() else { return };
    let err = with_ui(|ui| {
        ui.index_busy = false;
        match result {
            Ok((graph, summary, config)) => {
                let apply = ui
                    .model
                    .lock()
                    .map_err(|_| "lock poisoned".to_owned())
                    .and_then(|mut m| {
                        m.apply_project_index(graph, config)
                            .map_err(|e| e.to_string())?;
                        Ok(m.graph_snapshot())
                    });
                match apply {
                    Ok(snap) => {
                        ui.project_tree.refresh_all_symbols(&snap);
                        ui.set_status(&format!(
                            "CodeGraph: {} indexed, {} skipped, {} parse failures",
                            summary.indexed_files, summary.skipped_files, summary.parse_failures
                        ));
                        None
                    }
                    Err(e) => Some(e),
                }
            }
            Err(e) => {
                ui.set_status("CodeGraph indexing failed");
                Some(e)
            }
        }
    })
    .flatten();

    if let Some(msg) = err {
        show_error(&frame, &msg);
    }
}

fn dispatch_menu(id: Id) {
    match id {
        ID_TREE_EXPLAIN | ID_TREE_REFACTOR | ID_TREE_LEAKS | ID_TREE_REPORT_OPEN | ID_TREE_REPORT_NEW => {
            // Run after the popup menu has closed.
            run_on_ui(move || tree_action_flow(id));
        }
        ID_FILE_NEW => {
            if !sync_or_show_error() {
                return;
            }
            with_ui(|ui| {
                if let Ok(mut m) = ui.model.lock() {
                    m.new_document();
                }
                ui.rebuild_tabs();
            });
        }
        ID_FILE_OPEN => open_file_flow(None),
        ID_FILE_OPEN_FOLDER => open_folder_flow(),
        ID_FILE_OPEN_PROJECT => open_umbra_project_flow(),
        ID_FILE_CLOSE_FOLDER => close_folder_flow(),
        ID_FILE_SAVE => {
            save_file_flow(false);
        }
        ID_FILE_SAVE_AS => {
            save_file_flow(true);
        }
        ID_FILE_SAVE_PROJECT => save_umbra_project_flow(),
        ID_FILE_CLOSE => close_tab_at_flow(None),
        ID_FILE_CLOSE_ALL => close_all_tabs_flow(),
        ID_FILE_EXIT => {
            if let Some(frame) = ui_frame() {
                frame.close(false);
            }
        }

        // The menu accelerators fire before the focused widget sees Ctrl+Z / Ctrl+Y, so route
        // them to whichever text box has focus (e.g. the agent input) before the code editor.
        ID_EDIT_UNDO => {
            if with_ui(|ui| ui.step_ai_edit(false)).unwrap_or(false) {
                return;
            }
            if !super::text_undo::undo_focused() {
                with_ui(|ui| {
                    if let Some(s) = ui.active_editor() {
                        s.undo();
                    }
                });
            }
        }
        ID_EDIT_REDO => {
            if with_ui(|ui| ui.step_ai_edit(true)).unwrap_or(false) {
                return;
            }
            if super::text_undo::redo_focused() {
                return;
            }
            with_ui(|ui| {
                if let Some(s) = ui.active_editor() {
                    s.redo();
                }
            });
        }
        ID_EDIT_CUT => {
            with_ui(|ui| {
                if ui.agent.input.has_focus() {
                    let _ = ui.agent.cut_input_selection();
                } else if ui.agent.output.has_focus() {
                    // Transcript is read-only: fall back to copying the selection.
                    let _ = ui.agent.copy_output_selection();
                } else if let Some(s) = ui.active_editor() {
                    s.cut();
                }
            });
        }
        ID_EDIT_COPY => {
            with_ui(|ui| {
                if ui.agent.output.has_focus() {
                    if ui.agent.copy_output_selection() {
                        ui.set_status("Copied selection from AI panel");
                    }
                } else if ui.agent.input.has_focus() {
                    let _ = ui.agent.copy_input_selection();
                } else if let Some(s) = ui.active_editor() {
                    s.copy();
                }
            });
        }
        ID_EDIT_PASTE => {
            with_ui(|ui| {
                if ui.agent.input.has_focus() {
                    if let Some(msg) = ui.agent.paste_into_input() {
                        ui.set_status(&msg);
                    }
                } else if ui.agent.output.has_focus() {
                    // Transcript is read-only: focus prompt box and paste there instead of pasting into code!
                    ui.agent.input.set_focus();
                    if let Some(msg) = ui.agent.paste_into_input() {
                        ui.set_status(&msg);
                    }
                } else if let Some(s) = ui.active_editor() {
                    s.paste();
                }
            });
        }
        ID_EDIT_SELECT_ALL => {
            with_ui(|ui| {
                if ui.agent.output.has_focus() {
                    ui.agent.select_all_output();
                } else if ui.agent.input.has_focus() {
                    ui.agent.select_all_input();
                } else if let Some(s) = ui.active_editor() {
                    s.select_all();
                }
            });
        }
        ID_AGENT_OUT_COPY => {
            with_ui(|ui| {
                if ui.agent.copy_output_selection() {
                    ui.set_status("Copied selection from AI panel");
                }
            });
        }
        ID_AGENT_OUT_COPY_ALL => {
            with_ui(|ui| {
                if ui.agent.copy_all_output() {
                    ui.set_status("Copied AI transcript");
                }
            });
        }
        ID_AGENT_OUT_SELECT_ALL => {
            with_ui(|ui| ui.agent.select_all_output());
        }
        ID_AGENT_IN_CUT => {
            with_ui(|ui| {
                let _ = ui.agent.cut_input_selection();
            });
        }
        ID_AGENT_IN_COPY => {
            with_ui(|ui| {
                let _ = ui.agent.copy_input_selection();
            });
        }
        ID_AGENT_IN_PASTE => {
            with_ui(|ui| {
                if let Some(msg) = ui.agent.paste_into_input() {
                    ui.set_status(&msg);
                }
            });
        }
        ID_AGENT_IN_SELECT_ALL => {
            with_ui(|ui| ui.agent.select_all_input());
        }
        ID_EDIT_FIND | ID_EDIT_REPLACE => {
            let Some((frame, sel)) = with_ui(|ui| {
                let sel = ui
                    .active_editor()
                    .and_then(|s| editor::selected_text(&s))
                    .unwrap_or_default();
                (ui.frame, sel)
            }) else {
                return;
            };
            let on_req: Rc<dyn Fn(FindDialogRequest)> = Rc::new(find_request_flow);
            dialogs::show_find_replace_dialog(&frame, &sel, on_req);
        }
        ID_EDIT_GOTO_LINE => goto_line_flow(),

        ID_VIEW_TOGGLE_PROJECT => {
            with_ui(|ui| ui.toggle_project_tree());
        }
        ID_VIEW_TOGGLE_AGENT => {
            with_ui(|ui| ui.toggle_agent_panel());
        }
        ID_VIEW_TOGGLE_VALIDATION => {
            with_ui(|ui| ui.toggle_validation_panel());
        }
        ID_VIEW_LINE_NUMBERS => {
            with_ui(|ui| ui.toggle_line_numbers());
        }

        ID_TOOLS_PREFERENCES => {
            let existing =
                with_ui(|ui| ui.preferences_window.filter(|win| win.is_valid())).flatten();
            if let Some(win) = existing {
                win.show(true);
                win.raise();
                return;
            }
            let Some((frame, model)) = with_ui(|ui| (ui.frame, ui.model.clone())) else {
                return;
            };
            let on_preview: dialogs::ThemePreviewCallback = Rc::new(|lang, theme, active_themes| {
                with_ui(|ui| ui.preview_theme(lang, theme, active_themes));
            });
            let on_ui_preview: dialogs::UiPreviewCallback = Rc::new(|appearance, lang| {
                with_ui(|ui| ui.apply_ui_appearance_and_language(appearance, lang));
            });
            let on_finished: Rc<dyn Fn(bool)> = Rc::new(|applied| {
                with_ui(|ui| {
                    ui.preferences_window = None;
                    let (appearance, lang) = ui
                        .model
                        .lock()
                        .map(|m| (m.settings.appearance, m.settings.ui_language))
                        .unwrap_or_default();
                    ui.apply_ui_appearance_and_language(appearance, lang);
                    if applied {
                        ui.update_provider_label();
                        ui.refresh_project_tree();
                        ui.apply_theme_to_all_editors();
                        ui.refresh_models_async();
                        ui.update_status();
                    } else {
                        ui.apply_theme_to_all_editors();
                    }
                });
            });
            let win = dialogs::open_preferences_window(
                &frame,
                &model,
                on_preview,
                on_ui_preview,
                on_finished,
            );
            with_ui(|ui| {
                ui.preferences_window = Some(win);
            });
        }
        ID_TOOLS_IGNORE_LIST => {
            let Some((frame, model)) = with_ui(|ui| (ui.frame, ui.model.clone())) else {
                return;
            };
            if dialogs::show_ignore_list_dialog(&frame, &model) {
                with_ui(|ui| ui.refresh_project_tree());
                start_project_index_flow();
            }
        }
        ID_TOOLS_VALIDATE => validate_active_flow(),
        ID_TOOLS_DOCUMENTS => {
            let Some((frame, model)) = with_ui(|ui| (ui.frame, ui.model.clone())) else {
                return;
            };
            let _ = dialogs::show_documents_dialog(&frame, &model);
        }
        ID_FILE_PROJECT => {
            let Some((frame, model)) = with_ui(|ui| (ui.frame, ui.model.clone())) else {
                return;
            };
            let (changed, reindex) = dialogs::show_project_dialog(&frame, &model);
            if changed {
                with_ui(|ui| ui.refresh_project_tree());
            }
            if reindex {
                start_project_index_flow();
            }
        }
        ID_FILE_BOILERPLATE => {
            let Some((frame, model)) = with_ui(|ui| (ui.frame, ui.model.clone())) else {
                return;
            };
            if let Some(generated) = dialogs::show_boilerplate_dialog(&frame, &model) {
                with_ui(|ui| {
                    if let Some(stc) = ui.active_editor() {
                        let sel = editor::selection(&stc);
                        let mut text = stc.get_text();
                        let start = sel.start.min(text.len());
                        let end = sel.end.min(text.len()).max(start);
                        text.replace_range(start..end, &generated);
                        let inserted = Selection {
                            start,
                            end: start + generated.len(),
                        };
                        if let Ok(mut m) = ui.model.lock() {
                            let _ = m.sync_active_text(text);
                        }
                        ui.refresh_active_editor_from_model(Some(inserted));
                    }
                });
            }
        }

        ID_AI_REFRESH_MODELS => {
            with_ui(|ui| ui.refresh_models_async());
        }
        ID_AI_LOAD_MODEL => load_model_flow(),
        ID_AI_STOP_MODEL => stop_model_flow(),
        ID_AI_CLEAR_HISTORY => {
            with_ui(|ui| {
                if let Ok(mut m) = ui.model.lock() {
                    m.clear_conversation();
                }
                ui.agent.clear();
                ui.set_status("Agent conversation history cleared");
            });
        }
        ID_AI_EXPLAIN => focused_edit_flow(FocusedEditAction::Explain),
        ID_AI_REFACTOR => focused_edit_flow(FocusedEditAction::Refactor),
        ID_AI_FIX => focused_edit_flow(FocusedEditAction::Fix),
        ID_AI_DOCUMENT => focused_edit_flow(FocusedEditAction::Document),

        ID_HELP_ABOUT => {
            if let Some(frame) = ui_frame() {
                show_about_dialog(&frame);
            }
        }

        // Language menu selections
        id if (ID_LANG_BASE..ID_LANG_BASE + MENU_LANGUAGES.len() as Id).contains(&id) => {
            let idx = (id - ID_LANG_BASE) as usize;
            if let Some(&lang) = MENU_LANGUAGES.get(idx) {
                with_ui(|ui| {
                    if let Ok(mut m) = ui.model.lock() {
                        if let Some(doc) = m.active_document_mut() {
                            doc.set_manual_language(lang.to_owned());
                        }
                        let _ = m.persist_session();
                    }
                    ui.apply_theme_to_all_editors();
                    ui.rebuild_menu();
                    ui.update_status();
                });
            }
        }

        // Named theme variant selections in Language menu
        id if (ID_THEME_VARIANT_BASE..ID_THEME_VARIANT_BASE + 40).contains(&id) => {
            let idx = (id - ID_THEME_VARIANT_BASE) as usize;
            with_ui(|ui| {
                let active_lang = ui
                    .model
                    .lock()
                    .ok()
                    .and_then(|m| m.active_document().map(|d| d.language.clone()))
                    .unwrap_or_else(|| "Plain text".to_owned());
                let variants = menu::menu_theme_variants(&active_lang);
                if let Some((_label, key)) = variants.get(idx) {
                    if let Ok(mut m) = ui.model.lock() {
                        let lang_key = crate::theme_store::canonical_key_for_language(&active_lang);
                        m.settings.active_themes.insert(lang_key, key.clone());
                        let _ = m.save_settings();
                    }
                    ui.apply_theme_to_all_editors();
                    ui.rebuild_menu();
                }
            });
        }

        id if (ID_RECENT_FOLDER_BASE..ID_RECENT_FOLDER_BASE + MAX_RECENT_MENU).contains(&id) => {
            let index = (id - ID_RECENT_FOLDER_BASE) as usize;
            let folder = with_ui(|ui| ui.model.lock().ok().and_then(|m| m.settings.recent_folders.get(index).cloned()))
                .flatten();
            if let Some(folder) = folder {
                open_folder_path_flow(folder);
            }
        }
        id if (ID_RECENT_BASE..ID_RECENT_BASE + MAX_RECENT_MENU).contains(&id) => {
            let index = (id - ID_RECENT_BASE) as usize;
            let path = with_ui(|ui| {
                ui.model
                    .lock()
                    .ok()
                    .and_then(|m| m.settings.recent_files.get(index).cloned())
            })
            .flatten();
            if let Some(path) = path {
                open_file_flow(Some(path));
            }
        }
        _ => {}
    }
}

fn bind_editor_events(stc: StyledTextCtrl) {
    stc.on_stc_change(move |_| {
        // Changes made while the UI state is busy (menu Undo/Redo/Cut/Paste, AI edits) would
        // skip highlighting and syncing: handle those right after, once per editor.
        if with_ui(|ui| ui.on_editor_changed(stc)).is_none() {
            let key = stc.handle_ptr() as usize;
            let first = DEFERRED_CHANGES.with(|d| d.borrow_mut().insert(key));
            if first {
                run_on_ui(move || {
                    DEFERRED_CHANGES.with(|d| d.borrow_mut().remove(&key));
                    with_ui(|ui| ui.on_editor_changed(stc));
                });
            }
        }
    });
    // Floating bar rules: any editor activity (typing, caret/selection/scroll change, clicks,
    // wheel, pointer movement) hides it and restarts the idle timer; it reappears only once the
    // editor has been idle for `selection_toolbar_delay_ms` (default 700 ms).
    stc.on_stc_update_ui(move |_| {
        with_ui(|ui| {
            ui.note_editor_activity();
            ui.update_status();
        });
    });
    stc.on_kill_focus(move |ev| {
        ev.skip(true);
        with_ui(|ui| {
            // Clicking the bar itself must not dismiss it before the click lands.
            if !ui.selection_toolbar.contains_pointer() {
                ui.toolbar_armed = false;
                ui.selection_toolbar.hide();
            }
        });
    });
    stc.on_mouse_wheel(move |ev| {
        ev.skip(true);
        with_ui(|ui| ui.note_editor_activity());
    });
    {
        let last = std::cell::Cell::new(None::<Point>);
        stc.on_mouse_motion(move |ev| {
            ev.skip(true);
            let pt = match &ev {
                WindowEventData::MouseMotion(m) => m.get_position(),
                _ => None,
            };
            if last.replace(pt) != pt {
                // While the bar is up, moving toward it must not make it disappear.
                with_ui(|ui| {
                    // Remember where the pointer rests: hovering over the editor shows the bar.
                    ui.last_pointer_client = pt;
                    if !ui.selection_toolbar.is_visible() {
                        ui.note_editor_activity();
                    }
                });
            }
        });
    }
    stc.on_mouse_leave(move |ev| {
        ev.skip(true);
        with_ui(|ui| {
            // Leaving the editor cancels a pending hover and hides the bar, unless the pointer
            // left by moving onto the bar itself (it is a child window of the editor).
            ui.last_pointer_client = None;
            if ui.selection_toolbar.is_visible() {
                // The pointer may be on its way onto the bar (a child window of the editor,
                // so entering it counts as leaving the editor): decide a moment later.
                schedule_bar_leave_check();
            } else {
                ui.toolbar_armed = false;
            }
        });
    });
    stc.on_mouse_left_down(move |ev| {
        ev.skip(true);
        with_ui(|ui| ui.note_editor_activity());
    });
    stc.on_mouse_left_up(move |ev| {
        ev.skip(true);
        let pt = match &ev {
            WindowEventData::MouseButton(m) => m.get_position(),
            _ => None,
        };
        with_ui(|ui| {
            ui.last_pointer_client = pt;
            ui.note_editor_activity();
        });
    });
    stc.on_key_down(move |event| {
        let (code, shift) = match &event {
            WindowEventData::Keyboard(kb) => match kb.get_key_code() {
                Some(code) => (code, kb.shift_down()),
                None => {
                    event.skip(true);
                    return;
                }
            },
            _ => return,
        };
        with_ui(|ui| {
            ui.last_pointer_client = None;
            ui.note_editor_activity();
        });
        let mut handled = false;
        with_ui(|ui| {
            let (settings, lang) = match ui.model.lock() {
                Ok(m) => (
                    m.settings.clone(),
                    m.active_document()
                        .map(|d| d.language.clone())
                        .unwrap_or_else(|| "Plain Text".into()),
                ),
                Err(_) => return,
            };
            if let Some(edit) = editor::handle_smart_key(&stc, code, shift, &settings, &lang) {
                handled = true;
                if let Ok(mut m) = ui.model.lock() {
                    let _ = m.sync_active_text(edit.text);
                }
                ui.refresh_active_editor_from_model(Some(edit.selection));
            }
        });
        if !handled {
            event.skip(true);
        }
    });
}

pub fn run(model: Arc<Mutex<AppModel>>) -> Result<(), Box<dyn std::error::Error>> {
    wxdragon::main(move |_| {
        let (
            win_w,
            win_h,
            init_project_visible,
            init_agent_visible,
            init_validation_visible,
            init_tool_mode,
            init_autoscroll,
            init_appearance,
            init_lang,
        ) = model
            .lock()
            .map(|m| {
                (
                    m.settings.window_width.unwrap_or(1420).clamp(720, 7680),
                    m.settings.window_height.unwrap_or(860).clamp(480, 4320),
                    m.settings.project_visible,
                    m.settings.agent_visible,
                    m.settings.validation_visible,
                    m.settings.tool_execution_mode,
                    m.settings.autoscroll,
                    m.settings.appearance,
                    m.settings.ui_language,
                )
            })
            .unwrap_or((
                1420,
                860,
                true,
                true,
                false,
                ToolExecutionMode::Manual,
                true,
                UiAppearance::System,
                UiLanguage::English,
            ));

        let frame = Frame::builder()
            .with_title("Umbra Code Editor 0.7")
            .with_size(Size::new(win_w, win_h))
            .build();

        let status_bar = StatusBar::builder(&frame)
            .with_fields_count(2)
            .with_status_widths(vec![-2, -1])
            .build();
        frame.set_existing_status_bar(Some(&status_bar));

        let split_style = SplitterWindowStyle::LiveUpdate | SplitterWindowStyle::ThinSash;
        let outer_split = SplitterWindow::builder(&frame)
            .with_style(split_style)
            .build();
        outer_split.set_minimum_pane_size(120);

        let project_tree = ProjectTree::create(&outer_split);
        let inner_split = SplitterWindow::builder(&outer_split)
            .with_style(split_style)
            .build();
        inner_split.set_minimum_pane_size(200);

        let editor_val_split = SplitterWindow::builder(&inner_split)
            .with_style(split_style)
            .build();
        editor_val_split.set_minimum_pane_size(120);

        let tabs = EditorTabs::create(
            &editor_val_split,
            Rc::new(select_tab_flow),
            Rc::new(|idx| close_tab_at_flow(Some(idx))),
        );

        let validation_panel = ValidationPanel::create(
            &editor_val_split,
            Rc::new(|idx| {
                let target = with_ui(|ui| {
                    ui.validation_panel
                        .finding(idx)
                        .map(|f| (f.file.clone(), f.line))
                })
                .flatten();
                if let Some((path, line)) = target {
                    let p = PathBuf::from(&path);
                    if p.is_file() {
                        open_file_at_line_flow(Some(p), Some(line));
                    } else {
                        with_ui(|ui| {
                            if let Some(stc) = ui.active_editor() {
                                stc.goto_line(line.saturating_sub(1) as i32);
                                stc.ensure_caret_visible();
                                ui.update_status();
                            }
                        });
                    }
                }
            }),
            Rc::new(|idx, ignored| {
                with_ui(|ui| {
                    let fp_opt = ui.validation_panel.finding(idx).map(|f| f.fingerprint.clone());
                    if let (Some(fp), Ok(mut m)) = (fp_opt, ui.model.lock()) {
                        let mut prof = m.settings.active_profile();
                        if ignored {
                            prof.ignored_findings.insert(fp.clone());
                        } else {
                            prof.ignored_findings.remove(&fp);
                        }
                        m.settings.save_active_profile(prof);
                        let _ = m.save_settings();
                        if let Some(f) = m.validation_findings.get_mut(idx) {
                            f.ignored = ignored;
                        }
                        let updated = m.validation_findings.clone();
                        let lang = m.settings.ui_language;
                        drop(m);
                        ui.validation_panel.set_findings(updated, lang);
                        ui.update_validation_markers_for_active();
                    }
                });
            }),
        );

        let selection_toolbar = SelectionToolbar::create(
            Rc::new(|act| match act {
                ToolbarAction::Explain => focused_edit_flow(FocusedEditAction::Explain),
                ToolbarAction::Refactor => focused_edit_flow(FocusedEditAction::Refactor),
                ToolbarAction::Fix => focused_edit_flow(FocusedEditAction::Fix),
                ToolbarAction::Document => focused_edit_flow(FocusedEditAction::Document),
                ToolbarAction::Validate => validate_active_flow(),
                ToolbarAction::Autocomplete => autocomplete_caret_flow(),
            }),
        );
        selection_toolbar.set_on_leave(Rc::new(schedule_bar_leave_check));

        let agent = AgentPanel::create(&inner_split, init_autoscroll, init_lang);
        agent.set_tool_mode(init_tool_mode);

        editor_val_split.split_horizontally(
            &tabs.panel,
            &validation_panel.panel,
            (win_h - 190).max(200),
        );
        if !init_validation_visible {
            editor_val_split.unsplit(Some(&validation_panel.panel));
        }

        inner_split.split_vertically(&editor_val_split, &agent.panel, (win_w * 65 / 100).max(260));
        outer_split.split_vertically(
            &project_tree.panel,
            &inner_split,
            (win_w * 14 / 100).clamp(150, 280),
        );
        if !init_project_visible {
            outer_split.unsplit(Some(&project_tree.panel));
        }
        if !init_agent_visible {
            inner_split.unsplit(Some(&agent.panel));
        }

        let root_sizer = BoxSizer::builder(Orientation::Vertical).build();
        root_sizer.add(&outer_split, 1, SizerFlag::Expand, 0);
        frame.set_sizer(root_sizer, true);

        let tree_widget = project_tree.tree;
        let val_revalidate_btn = validation_panel.revalidate_btn;
        let val_close_btn = validation_panel.close_btn;
        let model_choice = agent.model_choice;
        let refresh_btn = agent.refresh_models;
        let load_model_btn = agent.load_model_btn;
        let stop_model_btn = agent.stop_model_btn;
        let tool_mode_choice = agent.tool_mode_choice;
        let documents_btn = agent.documents_btn;
        let attach_image_btn = agent.attach_image_btn;
        let clear_images_btn = agent.clear_images_btn;
        let autoscroll_check = agent.autoscroll_check;
        let clear_chat_btn = agent.clear_chat_btn;
        let agent_output = agent.output;
        let input_edit = agent.input;
        let send_btn = agent.send_btn;
        let send_now_btn = agent.send_now_btn;
        let stop_btn = agent.stop_btn;

        let tick_timer = Timer::new(&frame);
        tick_timer.on_tick(|_| {
            with_ui(|ui| ui.on_tick());
        });
        let _ = tick_timer.start(100, false);

        let ctrl = Rc::new(RefCell::new(UiController {
            progress_view: None,
            task_directory_grants: Vec::new(),
            frame,
            status_bar,
            outer_split,
            inner_split,
            editor_val_split,
            tabs,
            editors: Vec::new(),
            editor_revisions: Vec::new(),
            ai_undo: Vec::new(),
            ai_redo: Vec::new(),
            last_edit_preview: String::new(),
            project_tree,
            validation_panel,
            selection_toolbar,
            agent,
            syntax_pool: SyntaxWorkerPool::new(),
            model,
            models: Vec::new(),
            project_visible: init_project_visible,
            agent_visible: init_agent_visible,
            validation_visible: init_validation_visible,
            initial_layout_applied: false,
            loading_editor: false,
            index_busy: false,
            auto_indexed_key: None,
            last_tree_scope: None,
            frame_active: true,
            preferences_window: None,
            pending_symbol_refresh: None,
            symbol_refresh_gen: 0,
            last_pointer_client: None,
            tree_context: None,
            report_views: Vec::new(),
            pending_force_send: None,
            last_ui_activity: Instant::now(),
            toolbar_armed: false,
            _tick_timer: tick_timer,
        }));

        UI.with(|slot| *slot.borrow_mut() = Some(ctrl.clone()));
        // Open/save dialogs start where the same kind of dialog was last used.
        {
            let model = ctrl.borrow().model.clone();
            let dirs = model.lock().map(|m| {
                let mut d = m.settings.dialog_dirs.clone();
                // Sensible first defaults: the latest recent file's folder and the project folder.
                if !d.contains_key("file") {
                    if let Some(dir) = m.settings.recent_files.first().and_then(|p| p.parent()) {
                        d.insert("file".into(), dir.to_path_buf());
                    }
                }
                if !d.contains_key("folder") {
                    if let Some(root) = &m.settings.project_root {
                        d.insert("folder".into(), root.clone());
                    }
                }
                d
            });
            let model_for_dirs = model.clone();
            super::init_dialog_dirs(
                dirs.unwrap_or_default(),
                Rc::new(move |kind: &str, dir: &std::path::Path| {
                    if let Ok(mut m) = model_for_dirs.lock() {
                        m.settings.dialog_dirs.insert(kind.to_owned(), dir.to_path_buf());
                        let _ = m.save_settings();
                    }
                }),
            );
        }

        {
            let mut ui = ctrl.borrow_mut();
            ui.apply_ui_appearance_and_language(init_appearance, init_lang);
            ui.update_provider_label();
            ui.refresh_project_tree();
            ui.rebuild_tabs();
            ui.refresh_models_async();
        }

        frame.on_menu(|event| {
            // wxDragon defaults to skipping events. Once dispatched, consume the command so
            // GTK cannot continue processing the same accelerator as a native edit action.
            event.skip(false);
            dispatch_menu(event.get_id());
        });

        frame.on_size(|event| {
            event.skip(true);
            with_ui(|ui| {
                ui.selection_toolbar.hide();
                if !ui.initial_layout_applied && ui.outer_split.get_client_size().width >= 400 {
                    ui.initial_layout_applied = true;
                    run_on_ui(|| {
                        with_ui(|ui| ui.apply_pane_proportions());
                    });
                } else {
                    run_on_ui(|| {
                        with_ui(|ui| ui.handle_window_resize());
                    });
                }
            });
        });

        outer_split.on_sash_position_changed(|event| {
            event.skip(true);
            run_on_ui(|| {
                with_ui(|ui| ui.refresh_workspace_layout());
            });
        });
        inner_split.on_sash_position_changed(|event| {
            event.skip(true);
            run_on_ui(|| {
                with_ui(|ui| ui.refresh_workspace_layout());
            });
        });
        editor_val_split.on_sash_position_changed(|event| {
            event.skip(true);
            run_on_ui(|| {
                with_ui(|ui| ui.refresh_workspace_layout());
            });
        });

        frame.on_activate(|event| {
            if let WindowEventData::Activate(act) = event {
                with_ui(|ui| {
                    ui.frame_active = act.is_active();
                    if act.is_active() {
                        // Coming back from another window (e.g. Preferences) is not editor
                        // activity: wait for the user to work in the editor again.
                        ui.toolbar_armed = false;
                    } else {
                        ui.selection_toolbar.hide();
                    }
                });
                if act.is_active() {
                    check_external_change_flow();
                }
            }
        });

        frame.on_close(|event| {
            if !confirm_exit_flow() {
                if let WindowEventData::General(raw) = event {
                    raw.veto();
                }
            } else {
                with_ui(|ui| {
                    ui.selection_toolbar.hide();
                    ui.save_window_layout();
                });
                UI.with(|slot| *slot.borrow_mut() = None);
            }
        });

        let _drop_target = FileDropTarget::builder(&frame)
            .with_on_drop_files(|files, _, _| {
                for path in files {
                    open_file_flow(Some(PathBuf::from(path)));
                }
                true
            })
            .build();

        tree_widget.on_item_expanding(|event| {
            if let Some(item) = event.get_item() {
                with_ui(|ui| ui.project_tree.ensure_loaded(&item));
            }
        });

        tree_widget.on_item_activated(|event| {
            let payload = event
                .get_item()
                .and_then(|item| with_ui(|ui| ui.project_tree.payload_for_item(&item)).flatten());
            match payload {
                Some(TreeItemPayload::File(path)) if path.is_file() => {
                    open_file_flow(Some(path));
                }
                Some(TreeItemPayload::Module(path)) if path.is_file() => {
                    open_file_flow(Some(path));
                }
                Some(TreeItemPayload::Symbol { path, line, byte, name, .. }) if path.is_file() => {
                    open_file_at_symbol_flow(path, line, byte, name);
                }
                _ => {}
            }
        });

        // Right-click on a file, module or symbol: AI actions and its HTML workflow report.
        tree_widget.on_item_right_click(move |event| {
            let Some(item) = event.get_item() else { return };
            tree_widget.select_item(&item);
            let Some((payload, report, lang)) = with_ui(|ui| {
                let payload = ui.project_tree.payload_for_item(&item)?;
                let report = ui.report_target_for(&payload)?;
                ui.tree_context = Some(payload.clone());
                let lang = ui.model.lock().map(|m| m.settings.ui_language).unwrap_or_default();
                Some((payload, report, lang))
            })
            .flatten() else {
                return;
            };
            let is_symbol = matches!(payload, TreeItemPayload::Symbol { .. });
            let mut builder = Menu::builder().append_item(ID_TREE_EXPLAIN, tr(lang, "tree.explain"), "");
            if is_symbol {
                builder = builder.append_item(ID_TREE_REFACTOR, tr(lang, "tree.refactor"), "");
            }
            builder = builder
                .append_item(ID_TREE_LEAKS, tr(lang, "tree.leaks"), "")
                .append_separator();
            builder = if report.is_file() {
                builder
                    .append_item(ID_TREE_REPORT_OPEN, tr(lang, "tree.report_open"), "")
                    .append_item(ID_TREE_REPORT_NEW, tr(lang, "tree.report_regen"), "")
            } else {
                builder.append_item(ID_TREE_REPORT_NEW, tr(lang, "tree.report_new"), "")
            };
            let mut menu = builder.build();
            tree_widget.popup_menu(&mut menu, None);
        });

        val_revalidate_btn.on_click(|_| validate_active_flow());
        val_close_btn.on_click(|_| {
            with_ui(|ui| {
                if ui.validation_visible {
                    ui.toggle_validation_panel();
                }
            });
        });

        model_choice.on_selection_changed(|event| {
            if let Some(sel) = event.get_selection() {
                if sel >= 0 {
                    with_ui(|ui| ui.select_model(sel as usize));
                }
            }
        });

        refresh_btn.on_click(|_| {
            with_ui(|ui| ui.refresh_models_async());
        });
        load_model_btn.on_click(|_| load_model_flow());
        stop_model_btn.on_click(|_| stop_model_flow());
        documents_btn.on_click(|_| dispatch_menu(ID_TOOLS_DOCUMENTS));

        tool_mode_choice.on_selection_changed(|event| {
            if let Some(sel) = event.get_selection() {
                if sel >= 0 {
                    with_ui(|ui| ui.set_tool_mode(ToolExecutionMode::from_index(sel as usize)));
                }
            }
        });
        attach_image_btn.on_click(|_| attach_image_flow());
        clear_images_btn.on_click(|_| {
            with_ui(|ui| {
                ui.agent.clear_images();
                ui.set_status("Cleared attached images");
            });
        });

        autoscroll_check.on_toggled(move |_| {
            let checked = autoscroll_check.is_checked();
            with_ui(|ui| {
                ui.agent.set_autoscroll(checked);
                if let Ok(mut m) = ui.model.lock() {
                    m.settings.autoscroll = checked;
                    let _ = m.save_settings();
                }
            });
        });
        clear_chat_btn.on_click(|_| dispatch_menu(ID_AI_CLEAR_HISTORY));
        // Handle AI shortcuts before menu accelerators and native GTK text bindings.
        // KEY_DOWN is too late: an accelerator may already have pasted (and moved focus
        // from the transcript to the prompt) before the key reaches the text control.
        // Ctrl+C / Ctrl+A / Ctrl+V and Ctrl+/Ctrl-/Ctrl+0 zoom inside the AI transcript.
        agent_output.on_char_hook(|event| {
            let mut handled = false;
            if let WindowEventData::Keyboard(kb) = &event {
                if kb.control_down() || kb.cmd_down() {
                    match kb.get_key_code().unwrap_or(0) {
                        // Ctrl+C -> copy selected text from AI transcript
                        67 | 99 => {
                            handled = true;
                            with_ui(|ui| {
                                if ui.agent.copy_output_selection() {
                                    ui.set_status("Copied selection from AI panel");
                                }
                            });
                        }
                        // Ctrl+A -> select all in AI transcript
                        65 | 97 => {
                            handled = true;
                            with_ui(|ui| ui.agent.select_all_output());
                        }
                        // Ctrl+V -> paste into AI prompt box
                        86 | 118 => {
                            handled = true;
                            with_ui(|ui| {
                                ui.agent.input.set_focus();
                                if let Some(msg) = ui.agent.paste_into_input() {
                                    ui.set_status(&msg);
                                }
                            });
                        }
                        // '+', '=', WXK_ADD, WXK_NUMPAD_ADD
                        43 | 61 | 388 | 392 => {
                            handled = true;
                            with_ui(|ui| ui.agent.zoom(1));
                        }
                        // '-', '_', WXK_SUBTRACT, WXK_NUMPAD_SUBTRACT
                        45 | 95 | 390 | 394 => {
                            handled = true;
                            with_ui(|ui| ui.agent.zoom(-1));
                        }
                        // '0', WXK_NUMPAD0
                        48 | 324 => {
                            handled = true;
                            with_ui(|ui| ui.agent.zoom(0));
                        }
                        _ => {}
                    }
                }
            }
            // Consuming CHAR_HOOK suppresses the accelerator, KEY_DOWN and native paste.
            // Let unrelated keys continue through the normal text control handlers.
            event.skip(!handled);
        });
        agent_output.on_mouse_right_up(move |_| {
            let has_sel = with_ui(|ui| ui.agent.has_output_selection()).unwrap_or(false);
            let mut builder = Menu::builder();
            if has_sel {
                builder = builder.append_item(ID_AGENT_OUT_COPY, "Copy", "");
            }
            builder = builder
                .append_item(ID_AGENT_OUT_COPY_ALL, "Copy All", "")
                .append_separator()
                .append_item(ID_AGENT_OUT_SELECT_ALL, "Select All", "");
            let mut menu = builder.build();
            agent_output.popup_menu(&mut menu, None);
        });
        agent_output.on_mouse_left_up(|ev| {
            ev.skip(true);
            run_on_ui(|| {
                let link = with_ui(|ui| {
                    let link = ui.agent.report_link_at_caret();
                    if link.is_none() {
                        let _ = ui.agent.toggle_thinking_at_caret();
                    }
                    link
                })
                .flatten();
                if let Some(json) = link {
                    open_report_view(json, None);
                    return;
                }
                let reference = with_ui(|ui| ui.agent.reference_at_caret()).flatten();
                if let Some((word, line)) = reference {
                    let target = with_ui(|ui| ui.model.lock().ok().and_then(|m| resolve_code_reference(&m, &word, &line)))
                        .flatten();
                    match target {
                        Some(CodeTarget::Symbol { path, line, byte, name }) => open_file_at_symbol_flow(path, line, byte, name),
                        Some(CodeTarget::Line { path, line }) => open_file_highlight_line_flow(path, line),
                        Some(CodeTarget::Report(json)) => open_report_view(json, None),
                        Some(CodeTarget::Browser(page)) => {
                            if !open_report_in_browser(&page) {
                                open_file_highlight_line_flow(page, 1);
                            }
                        }
                        None => {}
                    }
                }
            });
        });

        input_edit.on_char_hook(|event| {
            let mut handled = false;
            if let WindowEventData::Keyboard(key) = &event {
                let code = key.get_key_code().unwrap_or(0);
                let ctrl = key.control_down() || key.cmd_down();
                // Ctrl+Enter force-sends immediately (interrupts the active step/tool when busy).
                if ctrl && (code == 13 || code == 370) {
                    handled = true;
                    run_on_ui(|| force_send_agent_flow());
                } else if ctrl && (code == b'C' as i32 || code == b'c' as i32) {
                    handled = true;
                    with_ui(|ui| {
                        let _ = ui.agent.copy_input_selection();
                    });
                } else if ctrl && (code == b'X' as i32 || code == b'x' as i32) {
                    handled = true;
                    with_ui(|ui| {
                        let _ = ui.agent.cut_input_selection();
                    });
                } else if ctrl && (code == b'V' as i32 || code == b'v' as i32) {
                    handled = true;
                    with_ui(|ui| {
                        if let Some(msg) = ui.agent.paste_into_input() {
                            ui.set_status(&msg);
                        }
                    });
                } else if ctrl && (code == b'A' as i32 || code == b'a' as i32) {
                    handled = true;
                    with_ui(|ui| ui.agent.select_all_input());
                }
            }
            // Consume handled shortcuts before either the Edit menu or GTK can paste again.
            event.skip(!handled);
        });
        input_edit.on_mouse_right_up(move |_| {
            let has_sel = with_ui(|ui| ui.agent.has_input_selection()).unwrap_or(false);
            let mut builder = Menu::builder();
            if has_sel {
                builder = builder
                    .append_item(ID_AGENT_IN_CUT, "Cut", "")
                    .append_item(ID_AGENT_IN_COPY, "Copy", "");
            }
            builder = builder
                .append_item(ID_AGENT_IN_PASTE, "Paste", "")
                .append_separator()
                .append_item(ID_AGENT_IN_SELECT_ALL, "Select All", "");
            let mut menu = builder.build();
            input_edit.popup_menu(&mut menu, None);
        });
        send_btn.on_click(|_| ask_agent_flow());
        send_now_btn.on_click(|_| force_send_agent_flow());
        input_edit.on_text_enter(|_| ask_agent_flow());
        stop_btn.on_click(|_| {
            with_ui(|ui| {
                ui.pending_force_send = None;
                ui.agent.cancel();
                ui.set_status("Cancelling agent request…");
            });
        });

        frame.center_on_screen();
        frame.show(true);
        run_on_ui(|| {
            with_ui(|ui| ui.apply_pane_proportions());
        });
    })
}

fn indent_label(mode: &IndentMode) -> String {
    match mode {
        IndentMode::Disabled => "Indent: off".into(),
        IndentMode::Tabs => "Tabs".into(),
        IndentMode::Spaces(n) => format!("Spaces: {n}"),
    }
}

#[cfg(test)]
mod splice_tests {
    use super::splice_lines;

    #[test]
    fn replaces_inserts_and_appends() {
        let t = "a\nb\nc\n";
        assert_eq!(splice_lines(t, 2, 2, "B").unwrap(), "a\nB\nc\n");
        assert_eq!(splice_lines(t, 2, 3, "X\nY\nZ\n").unwrap(), "a\nX\nY\nZ\n");
        assert_eq!(splice_lines(t, 2, 1, "new").unwrap(), "a\nnew\nb\nc\n");
        assert_eq!(splice_lines(t, 4, 3, "d").unwrap(), "a\nb\nc\nd");
        assert_eq!(splice_lines("a\nb", 3, 2, "c").unwrap(), "a\nb\nc");
        assert_eq!(splice_lines(t, 2, 2, "").unwrap(), "a\nc\n");
        assert_eq!(splice_lines(t, 1, 3, "").unwrap(), "");
        assert!(splice_lines(t, 6, 6, "x").is_err());
        assert!(splice_lines(t, 2, 0, "x").is_err());
    }
}

/// Where a code reference clicked in the AI panel points.
enum CodeTarget {
    Symbol { path: PathBuf, line: usize, byte: usize, name: String },
    Line { path: PathBuf, line: usize },
    Report(PathBuf),
    /// An HTML page that is not a Umbra report: the default browser shows it.
    Browser(PathBuf),
}

/// First number after "line"/"lines"/"linha"/"línea"/"γραμμή"/"L" in `text`.
fn mentioned_line(text: &str) -> Option<usize> {
    let lower = text.to_lowercase();
    for key in ["line ", "lines ", "linha ", "linhas ", "línea ", "líneas ", "γραμμή ", "γραμμές ", ":l", "#l"] {
        if let Some(i) = lower.find(key) {
            let digits: String = lower[i + key.len()..].chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(n) = digits.parse::<usize>() {
                if n > 0 {
                    return Some(n);
                }
            }
        }
    }
    None
}

/// Resolves a word clicked in the AI panel to project code: `file:line` / `file#L12`, a module
/// file name (with a "line N" nearby), or a function / data type the CodeGraph knows
/// (`name`, `Type::name`, `Type.name`). `context` is the transcript line around the word and
/// picks among same-named symbols (the module or line it mentions).
fn resolve_code_reference(m: &crate::app::AppModel, word: &str, context: &str) -> Option<CodeTarget> {
    let find_file = |p: &str| -> Option<PathBuf> {
        if let Some(path) = m.graph_module_path(p) {
            return Some(path);
        }
        let candidate = PathBuf::from(p);
        if candidate.is_absolute() && candidate.is_file() {
            return Some(candidate);
        }
        // Project folders, their reports folders, and the open file's folder (and its reports).
        let active = m.active_document().and_then(|d| d.path.clone());
        let mut dirs = m.project_folders();
        dirs.extend(project_dir_for(&m.settings, active.as_deref()));
        dirs.extend(active.as_ref().and_then(|a| a.parent().map(PathBuf::from)));
        let reports: Vec<PathBuf> = dirs.iter().map(|d| crate::reports::reports_dir(d)).collect();
        dirs.extend(reports);
        dirs.into_iter().map(|d| d.join(p)).find(|f| f.is_file())
    };

    // A workflow report (its .html or .json): open it in the report window.
    let lower = word.to_ascii_lowercase();
    if lower.ends_with(".html") || lower.ends_with(".json") {
        if let Some(path) = find_file(word) {
            let json = path.with_extension("json");
            if json.is_file() && crate::reports::load(&json).is_ok() {
                return Some(CodeTarget::Report(json));
            }
            if lower.ends_with(".html") {
                return Some(CodeTarget::Browser(path));
            }
        }
    }

    // `path:line` or `path#Lline`.
    let split = word
        .rsplit_once("#L")
        .or_else(|| word.rsplit_once(':'))
        .filter(|(p, n)| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) && p.contains('.'));
    if let Some((p, n)) = split {
        let p = p.trim_end_matches(":L").trim_end_matches(':');
        if let (Some(path), Ok(line)) = (find_file(p), n.parse::<usize>()) {
            return Some(CodeTarget::Line { path, line: line.max(1) });
        }
    }

    // A module file name, e.g. `src/agent.rs` ("… src/agent.rs, line 640").
    let looks_like_file = word.rsplit_once('.').is_some_and(|(stem, ext)| {
        !stem.is_empty() && (1..=5).contains(&ext.len()) && ext.chars().all(|c| c.is_ascii_alphanumeric())
    });
    if looks_like_file && !word.contains("::") {
        if let Some(path) = find_file(word) {
            return Some(CodeTarget::Line { path, line: mentioned_line(context).unwrap_or(1) });
        }
    }

    // A function or data type.
    let segments: Vec<&str> = word.split([':', '.', '/', '\\', '#']).filter(|s| !s.is_empty()).collect();
    let name = *segments.last()?;
    let qualifier = segments.len().checked_sub(2).map(|i| segments[i]);
    let hits = m.find_definitions(name);
    let line_hint = mentioned_line(context);
    let context_lower = context.to_lowercase();
    let (hit, _) = hits
        .into_iter()
        .map(|(hit, parent)| {
            let mut score = 0;
            if qualifier.is_some() && parent.as_deref() == qualifier {
                score += 4;
            }
            if let Some(n) = line_hint {
                if (hit.start_line..=hit.end_line.max(hit.start_line)).contains(&n) {
                    score += 3;
                }
            }
            let file_name = std::path::Path::new(&hit.file)
                .file_name()
                .map(|f| f.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            if !file_name.is_empty() && context_lower.contains(&file_name) {
                score += 2;
            }
            (hit, score)
        })
        .enumerate()
        .max_by_key(|(i, (_, score))| (*score, std::cmp::Reverse(*i)))
        .map(|(_, v)| v)?;
    Some(CodeTarget::Symbol {
        path: PathBuf::from(&hit.file),
        line: hit.start_line,
        byte: hit.start_byte,
        name: hit.name,
    })
}

#[cfg(test)]
mod tool_bridge_tests {
    use super::*;
    use std::cell::Cell;

    /// Runs `body` on the UI thread against a real window opened on a scratch project.
    fn with_test_ui(body: impl FnOnce(&mut UiController, &std::path::Path) + 'static) {
        let mut body=Some(body);
        let temp=tempfile::tempdir().unwrap();
        let root=temp.path().join("My Tasks/Project");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/power.rs"),"pub fn power() -> u32 { 0 }\n").unwrap();
        let model=Arc::new(Mutex::new(AppModel::tool_test_model(root.clone())));
        let checked=Rc::new(Cell::new(false));let check_in_loop=checked.clone();
        let timers=Rc::new(RefCell::new(None));let timers_in_loop=timers.clone();
        wxdragon::main(move |app| {
            let frame=Frame::builder().with_title("Umbra native tool edit regression").with_size(Size::new(960,700)).build();
            let status_bar=StatusBar::builder(&frame).with_fields_count(2).build();frame.set_existing_status_bar(Some(&status_bar));
            let outer_split=SplitterWindow::builder(&frame).build();
            let project_tree=ProjectTree::create(&outer_split);
            let inner_split=SplitterWindow::builder(&outer_split).build();
            let editor_val_split=SplitterWindow::builder(&inner_split).build();
            let tabs=EditorTabs::create(&editor_val_split,Rc::new(|_|{}),Rc::new(|_|{}));
            let validation_panel=ValidationPanel::create(&editor_val_split,Rc::new(|_|{}),Rc::new(|_,_|{}));
            let selection_toolbar=SelectionToolbar::create(Rc::new(|_|{}));
            let agent=AgentPanel::create(&inner_split,true,UiLanguage::English);
            editor_val_split.split_horizontally(&tabs.panel,&validation_panel.panel,460);
            inner_split.split_vertically(&editor_val_split,&agent.panel,600);
            outer_split.split_vertically(&project_tree.panel,&inner_split,180);
            let tick_timer=Timer::new(&frame);
            let init_project_visible=true;let init_agent_visible=true;let init_validation_visible=false;
        let ctrl = Rc::new(RefCell::new(UiController {
            progress_view: None,
            task_directory_grants: Vec::new(),
            frame,
            status_bar,
            outer_split,
            inner_split,
            editor_val_split,
            tabs,
            editors: Vec::new(),
            editor_revisions: Vec::new(),
            ai_undo: Vec::new(),
            ai_redo: Vec::new(),
            last_edit_preview: String::new(),
            project_tree,
            validation_panel,
            selection_toolbar,
            agent,
            syntax_pool: SyntaxWorkerPool::new(),
            model,
            models: Vec::new(),
            project_visible: init_project_visible,
            agent_visible: init_agent_visible,
            validation_visible: init_validation_visible,
            initial_layout_applied: false,
            loading_editor: false,
            index_busy: false,
            auto_indexed_key: None,
            last_tree_scope: None,
            frame_active: true,
            preferences_window: None,
            pending_symbol_refresh: None,
            symbol_refresh_gen: 0,
            last_pointer_client: None,
            tree_context: None,
            report_views: Vec::new(),
            pending_force_send: None,
            last_ui_activity: Instant::now(),
            toolbar_armed: false,
            _tick_timer: tick_timer,
        }));

            UI.with(|slot|*slot.borrow_mut()=Some(ctrl.clone()));
            ctrl.borrow_mut().rebuild_tabs();frame.show(true);
            let timer=Timer::new(&frame);
            timer.on_tick(move |_| {
                let result=std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    (body.take().unwrap())(&mut ctrl.borrow_mut(),&root);
                    check_in_loop.set(true);
                }));
                if result.is_err(){check_in_loop.set(false);}
                UI.with(|slot|*slot.borrow_mut()=None);
                frame.destroy();app.exit_main_loop();
            });
            timer.start(300,true);timers_in_loop.borrow_mut().replace(timer);
        }).unwrap();
        timers.borrow_mut().take();assert!(checked.get(),"The UI test body did not complete");
    }

    #[test]
    #[ignore = "requires GTK; run under xvfb-run with --test-threads=1"]
    fn agent_bridge_edits_unlisted_code_creates_new_files_and_saves_changes() {
        with_test_ui(|ui,root| {
            let mut directories=tools::ToolDirectories::new(Some(root),&[],&[]);
            let mut bridge=|request|ui.handle_app_tool_request(request);
            let mut execute=|name:&str,args:serde_json::Value| {
                let out=directories.execute(name,&args,ToolExecutionMode::Automatic,Some(root),
                    &AtomicBool::new(false),&mut |_|{},&mut |_,_|true,&mut bridge);
                serde_json::from_str::<serde_json::Value>(&out.content).unwrap()
            };
            let listed=execute("list_directory",json!({}));
            assert!(listed["files"].as_array().unwrap().iter().all(|name|name!="power.rs"));
            let edited=execute("edit_module",json!({"module":"src/power.rs","action":"replace","start_line":1,"end_line":1,"code":"pub fn power() -> u32 { 42 }"}));
            assert_eq!(edited["ok"],true,"{edited}");
            let created=execute("write_file",json!({"path":"src/new_feature.rs","content":"pub const CREATED: bool = true;\n"}));
            assert_eq!(created["ok"],true,"{created}");
            let report=execute("write_file",json!({"path":"notes/milestones.md","content":"PM01: implementation pending verification\n"}));
            assert_eq!(report["ok"],true,"{report}");
            assert_eq!(edited["saved"],true,"{edited}");
            assert!(std::fs::read_to_string(root.join("src/power.rs")).unwrap().contains("{ 42 }"));
            assert!(std::fs::read_to_string(root.join("src/new_feature.rs")).unwrap().contains("CREATED"));
            assert!(root.join("notes/milestones.md").is_file());
        });
    }

    /// End-to-end check against a real model server:
    /// `UMBRA_LIVE_URL=http://127.0.0.1:47831 UMBRA_LIVE_MODEL=<id> xvfb-run -a cargo test live_model -- --ignored --nocapture`
    #[test]
    #[ignore = "requires GTK and a running model server (UMBRA_LIVE_URL, UMBRA_LIVE_MODEL)"]
    fn live_model_edits_a_file_on_disk_when_asked() {
        let url=std::env::var("UMBRA_LIVE_URL").expect("set UMBRA_LIVE_URL");
        let model_id=std::env::var("UMBRA_LIVE_MODEL").expect("set UMBRA_LIVE_MODEL");
        with_test_ui(move |ui,root| {
            let (snapshot,settings)={let m=ui.model.lock().unwrap();(m.graph_snapshot(),m.settings.clone())};
            let context=EditorAgentContext {working_directory:Some(root.to_path_buf()),project_roots:vec![root.to_path_buf()],settings,..Default::default()};
            let client=AgentClient::new(crate::settings::AiProvider::Strata,url,None,0.2).unwrap()
                .with_request_overrides(crate::settings::default_strata_sampling());
            let cancel=AtomicBool::new(false);let queue=agent::shared_message_queue();
            let mut history=ConversationHistory::default();let mut directories=tools::ToolDirectories::new(Some(root),&[],&[]);
            let answer=client.ask_streaming(Some(&model_id),false,&snapshot,&context,&mut history,
                "In src/power.rs, change the power function so it returns 42 instead of 0, then tell me what you changed.",
                &[],ToolExecutionMode::Automatic,&cancel,&queue,
                |event| match event {
                    AgentEvent::ToolStarted{name,args}=>eprintln!("tool> {name}({args})"),
                    AgentEvent::ToolFinished{name,ok,summary,..}=>eprintln!("tool< {name} ok={ok} {}",summary.unwrap_or_default()),
                    _=>{}
                },
                |name,args,_| {
                    let mut bridge=|request|ui.handle_app_tool_request(request);
                    if name=="codegraph_open_file" {return tools::open_code_file_tool(args,Some(root),&mut bridge);}
                    if name.starts_with("codegraph_") {
                        return bridge(AppToolRequest::QueryCodeGraph{name:name.to_owned(),args:args.clone()}).unwrap_or_else(|e|ToolOutput::text(format!("ERROR: {e}")));
                    }
                    directories.execute(name,args,ToolExecutionMode::Automatic,Some(root),&cancel,&mut |_|{},&mut |_,_|true,&mut bridge)
                }).unwrap();
            eprintln!("answer> {answer}");
            let on_disk=std::fs::read_to_string(root.join("src/power.rs")).unwrap();
            eprintln!("disk> {on_disk}");
            // Layout is the model's choice; the code must be the requested function.
            assert_eq!(on_disk.split_whitespace().collect::<String>(),"pubfnpower()->u32{42}","the model said: {answer}\nbut the file on disk is: {on_disk}");
        });
    }
}
