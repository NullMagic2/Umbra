use crate::{app::FindOptions, syntax::SyntaxEngine};
use std::fmt::Write as _;
use std::collections::VecDeque;

use super::*;
use crate::model_changes::ModelChanges;
use crate::document::EditorDocument;

pub(super) fn changed_text<'a>(old: &str, text: &'a str) -> (std::ops::Range<usize>, &'a str) {
    let prefix = old.bytes().zip(text.bytes())
        .take_while(|(a, b)| a == b).count();
    let start = old.floor_char_boundary(prefix);
    let suffix = old[start..].bytes().rev().zip(text[start..].bytes().rev())
        .take_while(|(a, b)| a == b).count();
    let end = old.ceil_char_boundary(old.len() - suffix);
    let new_end = text.len() - (old.len() - end);
    (start..end, &text[start..new_end])
}

// Keep marks, tags and the current viewport outside the changed range.
pub(super) fn update_buffer(buf: &tk::TextBuffer, text: &str) -> Result {
    let image = buf.snapshot();
    let (range, replacement) = changed_text(image.text(), text);
    if !range.is_empty() || !replacement.is_empty() {
        let start = image.iter_at_byte(range.start)?;
        let end = image.iter_at_byte(range.end)?;
        buf.replace(start, end, replacement)?;
    }
    Ok(())
}

// A real tab is already one native Backspace. For soft tabs, delete up to
// the previous stop without consuming any text to the right of the caret.
pub(super) fn indent_backspace(view: &TextView, mode: &crate::settings::IndentMode) -> Result<bool> {
    let width = crate::editor_logic::indent_unit(mode).len();
    if width <= 1 {
        return Ok(false);
    }
    let buf = view.get_buffer();
    let sel = buf.get_selection_bounds();
    if sel.selected || sel.start.offset() == 0 {
        return Ok(false);
    }
    let image = buf.snapshot();
    let prev = image.iter_at_offset(sel.start.offset() as i64 - 1)?;
    if image.text_between(prev, sel.start)? != " " {
        return Ok(false);
    }
    let first = image.iter_at_line(sel.start.get_line(&image)?);
    let prefix = buf.get_text(first, prev, true)?;
    if !prefix.bytes().all(|b| matches!(b, b' ' | b'\t')) {
        return Ok(false);
    }
    // The space just before the caret always goes. Stop at a preceding hard tab.
    let count = prefix.bytes().rev().take_while(|&b| b == b' ').count() % width + 1;
    view.delete_from_cursor(tk::entry::EntryDeleteType::Characters, -(count as i32))?;
    Ok(true)
}

// Only replace the touched lines. Keep a selection ending at column one
// outside the next line, and preserve the direction of a reversed selection.
pub(super) fn tab_key(view: &TextView, mode: &crate::settings::IndentMode, back: bool) -> Result {
    use crate::editor_logic::{Selection, tab};
    let buf = view.get_buffer();
    let image = buf.snapshot();
    let sel = buf.get_selection_bounds();
    let first = image.iter_at_line(sel.start.get_line(&image)?);
    if !sel.selected && !back {
        let prefix = buf.get_text(first, sel.start, true)?;
        view.commit_text(crate::editor_logic::tab_insert(&prefix, mode))?;
        return Ok(());
    }

    let last = if sel.selected && sel.end.starts_line(&image)? {
        image.iter_at_offset(sel.end.offset() as i64 - 1)?
    } else if sel.end.ends_line(&image)? {
        sel.end
    } else {
        image.forward_to_line_end(sel.end)?
    };
    let block = buf.get_text(first, last, true)?;
    let edit = tab(&block, Selection { start: 0, end: block.len() }, mode, back);
    if edit.text == block {
        return Ok(());
    }
    let reverse = buf.cursor_position() == sel.start.offset();
    let end = buf.replace(first, last, &edit.text)?;
    let start = buf.iter_at_offset(first.offset() as i64)?;
    if !sel.selected {
        let removed = last.offset() - end.offset();
        let caret = sel.start.offset().saturating_sub(removed).max(start.offset());
        buf.place_cursor(buf.iter_at_offset(caret as i64)?)?;
    } else if reverse {
        buf.select_range(start, end)?;
    } else {
        buf.select_range(end, start)?;
    }
    view.scroll_mark_onscreen(buf.insert_mark())?;
    Ok(())
}

struct Snapshot {
    text: String,
    marks: Arc<ModelChanges>,
    dirty: bool,
}

impl From<&EditorDocument> for Snapshot {
    fn from(doc: &EditorDocument) -> Self {
        Self { text: doc.text.clone(), marks: doc.model_changes.clone(), dirty: doc.dirty }
    }
}

// Cache the label's inputs only. Send reads the live editor range.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct ChatSelection {
    document: u64,
    revision: u64,
    range: tk::TextSelection,
}

impl ChatSelection {
    pub(super) fn location(&self, page: &Page, file: &str) -> Result<String> {
        let image = page.editor.get_buffer().snapshot();
        let first = image.iter_at_offset(self.range.start as i64)?.get_line(&image)? + 1;
        // An end at column zero belongs to the preceding selected line.
        let last = image.iter_at_offset(self.range.end as i64 - 1)?.get_line(&image)? + 1;
        Ok(if first == last {
            format!("{file}:{first}")
        } else {
            format!("{file}:{first}-{last}")
        })
    }

    pub(super) fn text(&self, page: &Page) -> Result<String> {
        let buf = page.editor.get_buffer();
        let start = buf.iter_at_offset(self.range.start as i64)?;
        let end = buf.iter_at_offset(self.range.end as i64)?;
        Ok(buf.get_text(start, end, true)?)
    }
}

pub(super) struct Page {
    id: u64,
    pub editor: TextView,
    pub tints: Rc<changes::Tints>,
    pub gutter: TextView,
    gutter_width: Rc<Cell<i32>>,
    code: WidgetBox,
    header: WidgetBox,
    title: Label,
    language: std::cell::RefCell<Option<String>>,
    changed: Rc<Cell<bool>>,
    syntax_due: Rc<Cell<Option<std::time::Instant>>>,
    syntax_revision: Rc<Cell<u64>>,
    theme: std::cell::RefCell<crate::syntax::Theme>,
    pub toolbar: std::cell::RefCell<toolbar::SelectionActions>,
    pub selection: tk::gesture::GestureDrag,
    _scroll: tk::event_controller::EventControllerScroll,
}
pub(super) fn document_history(tx: &Sender) -> field_history::Action {
    let sender = tx.clone();
    Rc::new(move |redo| {
        let _ = sender.send(Box::new(move |ui| ui.undo_document(redo)));
        Ok(())
    })
}

impl Page {
    pub(super) fn syntax_due(&self) -> Option<std::time::Instant> {
        self.syntax_due.get()
    }
    fn populate(
        &self,
        doc: &crate::document::EditorDocument,
        settings: &Settings,
        tx: &Sender,
    ) -> Result {
        let doc_lang = doc.language.clone();
        let theme = SyntaxEngine::theme_for(settings, &doc_lang);

        let buf = tk::TextBuffer::new();
        buf.set_text(&doc.text)?;
        Ui::apply_syntax_tags(&buf, &doc.text, &doc_lang, &theme)?;
        buf.place_cursor(buf.iter_at_line(0))?;
        self.theme.replace(theme);
        self.syntax_due.set(None);
        let due = self.syntax_due.clone();
        let revision = self.syntax_revision.clone();
        revision.set(revision.get() + 1);
        let changed = self.changed.clone();
        let tx = tx.clone();
        buf.connect_committed(move |c| {
            if c.before.text_generation() != c.after.text_generation()
                && c.before.text() != c.after.text()
            {
                changed.set(true);
                revision.set(revision.get() + 1);
                due.set(Some(std::time::Instant::now() + Duration::from_millis(120)));
                tx.wake();
            } else if c.before.cursor_position() != c.after.cursor_position()
                || c.before.iter_at_mark(c.before.selection_bound_mark()).ok().map(|i| i.offset())
                    != c.after.iter_at_mark(c.after.selection_bound_mark()).ok().map(|i| i.offset())
            {
                // Coalesce the position label with the pending selection redraw.
                tx.wake();
            }
        });
        self.editor.set_buffer(Some(buf))?;
        self.language.replace(Some(doc_lang));
        self.changed.set(false);
        self.gutter
            .widget()
            .set_visible(settings.show_line_numbers)?;
        self.numbers(settings)
    }
    fn numbers(&self, settings: &Settings) -> Result {
        let count = self.editor.get_buffer().line_count();
        let buf = self.gutter.get_buffer();
        // The gutter holds one number per line and no trailing newline.
        let shown = if buf.character_count() == 0 {
            0
        } else {
            buf.line_count()
        };
        if settings.show_line_numbers && shown != count {
            let width = count.to_string().len().max(2);
            self.gutter_width
                .set((width as i32 + 1) * (settings.editor_font_size as i32 + 5) * 2 / 3 + 3);
            self.gutter
                .widget()
                .set_size_request(self.gutter_width.get() * self.editor.get_zoom() / 100, -1);
            let mut numbers = String::with_capacity(count * (width + 1));
            for i in 1..=count {
                if i > 1 {
                    numbers.push('\n');
                }
                let _ = write!(numbers, "{i:>width$}");
            }
            update_buffer(&buf, &numbers)?;
        }
        Ok(())
    }

    pub fn new(
        id: u64,
        runtime: &ApplicationRuntime,
        clipboard: &tk::text_view::TextViewClipboardServices,
        tx: &Sender,
    ) -> Result<Rc<Self>> {
        let code = WidgetBox::new(BoxOrientation::Horizontal, 0);

        let tints = Rc::new(changes::Tints::default());
        let editor = configure_view(tints.clone(), clipboard, true, true)?;
        editor.set_left_margin(10);
        let gutter = text_view(clipboard, true, false)?;
        // Keep the first line and its number aligned below the tab strip.
        for view in [&editor, &gutter] {
            view.set_top_margin(8);
        }
        gutter.widget().set_name(Some("gutter"))?;
        gutter.set_cursor_visible(false)?;
        gutter.widget().set_can_focus(false)?;
        let gutter_width = Rc::new(Cell::new(0));
        let width = gutter_width.clone();
        let source = editor.downgrade();
        let numbers = gutter.downgrade();
        editor.connect_property_notify(move |name| {
            if name == "zoom"
                && let (Some(source), Some(numbers)) = (source.upgrade(), numbers.upgrade())
            {
                let zoom = source.get_zoom();
                let _ = numbers.set_zoom(zoom);
                let _ = numbers
                    .widget()
                    .set_size_request(width.get() * zoom / 100, -1);
            }
        });
        add(&code, gutter.clone(), false)?;
        editor.widget().set_name(Some("source"))?;
        let toolbar = toolbar::SelectionActions::new(&code, &editor, tx)?;
        gutter.set_vadjustment(Some(editor.get_vadjustment()))?;
        use tk::event_controller::{ControllerScrollFlags, EventControllerScroll};
        let gutter_scroll =
            EventControllerScroll::new(&gutter.widget(), ControllerScrollFlags::VERTICAL)?;
        let vertical = editor.get_vadjustment();
        gutter_scroll.connect_scroll(move |d| {
            let _ = vertical.set_value(vertical.get_value() + d.y * 54.);
        });
        menu::text_menu(runtime, &editor, Some(document_history(tx)), None)?;
        let selection = interaction::independent_selection(&editor, None)?;
        let header = row();
        header
            .widget()
            .set_margins(tk::widget_layout::WidgetMargins {
                left: 8,
                right: 5,
                top: 3,
                bottom: 3,
            });
        let title = label(&header, "", false)?;
        title.widget().set_size_request(-1, 28);
        let close = action(&header, "×", tx, move |ui| {
            if let Some(index) = ui.model.documents().iter().position(|doc| doc.id == id) {
                ui.activate(index)?;
                ui.close_tab()?;
            }
            Ok(())
        })?;
        close.set_focus_on_click(false)?;
        close.widget().set_name(Some("documentClose"))?;
        close.widget().set_tooltip_text(Some("Close document"))?;
        header.widget().show_all()?;
        code.widget().show_all()?;
        Ok(Rc::new(Self {
            id,
            editor,
            gutter,
            gutter_width,
            tints,
            code,
            header,
            title,
            language: Default::default(),
            changed: Default::default(),
            syntax_due: Default::default(),
            syntax_revision: Default::default(),
            theme: Default::default(),
            toolbar: toolbar.into(),
            selection,
            _scroll: gutter_scroll,
        }))
    }
}

#[derive(Default)]
pub(super) struct Undo {
    past: Vec<Snapshot>,
    future: Vec<Snapshot>,
}
impl Undo {
    pub fn record(&mut self, doc: &EditorDocument) {
        self.push(doc.text.clone(), doc.model_changes.clone(), doc.dirty);
    }

    pub fn push(&mut self, text: String, marks: Arc<ModelChanges>, dirty: bool) {
        self.future.clear();
        // Always keep the most recent edit, even when one file exceeds the budget.
        while !self.past.is_empty() && (self.past.len() >= 80
            || self.past.iter().map(|s| s.text.len()).sum::<usize>() + text.len() > 16 * 1024 * 1024)
        {
            self.past.remove(0);
        }
        self.past.push(Snapshot { text, marks, dirty });
    }

    pub(super) fn saved(&mut self, saved_text: &str) {
        // A file can return to the same content through different edits.
        for state in self.past.iter_mut().chain(&mut self.future) {
            state.dirty = state.text != saved_text;
            if !state.marks.is_empty() {
                state.marks = Default::default();
            }
        }
    }

    fn step(&mut self, doc: &mut EditorDocument, redo: bool) -> Option<usize> {
        let (from, to) = if redo {
            (&mut self.future, &mut self.past)
        } else {
            (&mut self.past, &mut self.future)
        };
        let state = from.pop()?;
        let offset = doc.text.chars().zip(state.text.chars()).take_while(|(a, b)| a == b).count();
        to.push(Snapshot::from(&*doc));
        doc.set_text(state.text);
        doc.model_changes = state.marks;
        doc.dirty = state.dirty;
        Some(offset)
    }
}
pub(super) fn clear(parent: &WidgetBox) -> Result {
    for child in parent.snapshot().children {
        parent.remove(child.id)?;
    }
    Ok(())
}
pub(super) fn short(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_owned()
    } else {
        crate::util::truncate_ellipsis(s, n.saturating_sub(1))
    }
}
fn tab_caption(doc: &crate::document::EditorDocument) -> String {
    let name = short(doc.file_name(), 16);
    if doc.dirty { format!("* {name}") } else { name }
}

impl Ui {
    pub(super) fn sync(&mut self) -> Result {
        if self.page.changed.replace(false) {
            let text = self.page.editor.get_buffer().text();
            let old = self.model.active_document().unwrap();
            if old.text != text {
                let update_tabs = !old.dirty;
                // A paste into a blank tab can establish its first indentation style.
                if old.text.is_empty() || text.is_empty() {
                    self.update_indent();
                    self.caret = None;
                }
                self.history
                    .entry(old.id)
                    .or_default()
                    .record(old);
                self.model.sync_active_text(text)?;
                if update_tabs {
                    self.refresh_caption(self.model.active_index())?;
                }
                self.languages.select(&self.model.active_document().unwrap().language)?;
                self.line_numbers()?;
                self.refresh_changes()?;
            }
        }
        Ok(())
    }
    pub(super) fn refresh_edit(&mut self, index: usize) -> Result {
        let doc = &self.model.documents()[index];
        let Some(page) = self.pages.get(index).filter(|p| p.id == doc.id) else {
            return self.refresh_tabs();
        };
        self.refresh_caption(index)?;
        let active = index == self.model.active_index();
        if page.language.borrow().as_ref() != Some(&doc.language) {
            if active {
                return self.load_tab();
            }
            return page.populate(doc, &self.model.settings, &self.tx);
        }
        update_buffer(&page.editor.get_buffer(), &doc.text)?;
        // The normal commit handler schedules syntax work. The model already
        // owns this edit, so don't record it again as keyboard input.
        page.changed.set(false);
        page.numbers(&self.model.settings)?;
        if active {
            self.refresh_changes()?;
            self.update_indent();
            self.caret = None;
            self.update_position()?;
        }
        Ok(())
    }

    pub(super) fn undo(&mut self, redo: bool) -> Result {
        if self.prompt.widget().is_focus() {
            return (self.prompt_history)(redo);
        }
        self.undo_document(redo)
    }

    fn undo_document(&mut self, redo: bool) -> Result {
        self.sync()?;
        let recovery = self.model.settings.autosave_recovery;
        let doc = self.model.active_document_mut().unwrap();
        let Some(offset) = self.history.entry(doc.id).or_default().step(doc, redo) else {
            return Ok(());
        };
        if !doc.dirty {
            let _ = crate::session::clear_recovery_for(doc.id, doc.path.as_deref());
        } else if recovery {
            let _ = crate::session::write_recovery(doc);
        }
        self.refresh_edit(self.model.active_index())?;
        let buf = self.page.editor.get_buffer();
        let pos = buf.iter_at_offset(offset as i64)?;
        buf.place_cursor(pos)?;
        self.page.editor.scroll_to_iter(pos, 0.05, false, 0., 0.)?;
        Ok(())
    }
    pub(super) fn new_tab(&mut self) -> Result {
        self.sync()?;
        self.model.new_document();
        self.load_tab()?;
        Ok(())
    }
    pub(super) fn open(&mut self, path: &Path) -> Result {
        if path.is_dir() || path.extension().is_some_and(|s| s == "umbra") {
            if self.cancel.is_some() {
                return Err("Stop the current task before changing projects.".into());
            }
            if path.is_dir() {
                self.model.open_folder_project(path.into())?;
            } else {
                self.model.open_umbra_project(path)?;
            }
            self.folder = self
                .model
                .tool_working_directory()
                .unwrap_or(std::env::current_dir()?);
            self.toggled_dirs.clear();
            self.directory_rows.clear();
            self.refresh_recent()?;
            self.index();
            self.reveal_active_file()?;
        } else {
            if let Some(i) = self.model.open_index(path) {
                return self.activate(i);
            }
            self.sync()?;
            self.model.open_document(path)?;
            self.refresh_recent()?;
            self.load_tab()?;
        }
        Ok(())
    }
    pub(super) fn index(&self) {
        if !self.model.has_open_project() {
            return;
        }
        let config = self.model.settings.project.clone();
        let key = self.model.settings.active_project_key();
        let tx = self.tx.clone();
        let _ = tk::submit_io(move || {
            let graph = AppModel::build_project_index(&config);
            let _ = tx.send(Box::new(move |ui| {
                if ui.model.settings.active_project_key() == key {
                    ui.model.apply_graph_only(graph?.0);
                    ui.status(format!(
                        "CodeGraph   ·   {} modules",
                        ui.model.graph_module_count()
                    ));
                }
                Ok(())
            }));
        });
    }
    pub(super) fn update_indent(&self) {
        let settings = &self.model.settings;
        let mode = if settings.detect_indentation {
            let text = self.page.editor.get_buffer().snapshot();
            crate::editor_logic::document_indent(text.text(), &settings.smart_indent)
        } else {
            settings.smart_indent.clone()
        };
        self.indent.replace(mode);
    }

    pub(super) fn update_chat_selection(&mut self) -> Result {
        let document = self.page.id;
        let revision = self.page.syntax_revision.get();
        let range = self.page.editor.get_buffer().selection_bounds();
        let next = (!range.is_empty()).then_some(ChatSelection { document, revision, range });
        if self.chat_selection != next {
            self.chat_selection = next;
            self.update_attachment_status()?;
        }
        Ok(())
    }

    pub(super) fn update_position(&mut self) -> Result {
        self.update_chat_selection()?;
        use crate::settings::IndentMode;
        let image = self.page.editor.get_buffer().snapshot();
        let cursor = image.iter_at_mark(image.insert_mark())?;
        let line = cursor.get_line(&image)?;
        let col = cursor.offset().saturating_sub(image.iter_at_line(line).offset());
        let pos = (line + 1, col + 1);
        if self.caret == Some(pos) {
            return Ok(());
        }
        self.caret = Some(pos);
        let doc = self.model.active_document().unwrap();
        let indent = match *self.indent.borrow() {
            IndentMode::Spaces(n) => format!("Spaces: {n}"),
            IndentMode::Tabs => "Tabs".to_owned(),
            IndentMode::Disabled => "Indent off".to_owned(),
        };
        self.position.set_text(format!(
            "Ln {}, Col {}   |   {}   |   {}   |   {}    ",
            pos.0,
            pos.1,
            doc.encoding.label(),
            doc.language,
            indent
        ))?;
        Ok(())
    }
    pub(super) fn clear_saved_marks(&mut self) -> Result {
        self.mark_history_saved(self.model.active_index());
        self.refresh_changes()
    }
    pub(super) fn mark_history_saved(&mut self, index: usize) {
        let doc = &self.model.documents()[index];
        if let Some(undo) = self.history.get_mut(&doc.id) {
            undo.saved(&doc.text);
        }
    }
    pub(super) fn sync_all_pages(&mut self) -> Result {
        self.sync()?;
        for page in &self.pages {
            if page.changed.get()
                && let Some(index) = self.model.documents().iter().position(|d| d.id == page.id)
            {
                let text = page.editor.get_buffer().text();
                let doc = &self.model.documents()[index];
                if text != doc.text {
                    self.history.entry(doc.id).or_default().record(doc);
                    self.model.sync_text_at(index, text)?;
                }
                page.changed.set(false);
            }
        }
        Ok(())
    }

    pub(super) fn save(&mut self) -> Result {
        self.sync()?;
        let doc = self.model.active_document().unwrap();
        if !doc.dirty && doc.path.is_some() {
            // Explicit Save also acknowledges review marks left by automatic saves.
            if !doc.model_changes.is_empty() {
                self.model.save_active()?;
                self.clear_saved_marks()?;
            }
            self.status("No unsaved changes");
            return Ok(());
        }
        self.save_tabs(VecDeque::from([doc.id]), None)
    }

    pub(super) fn save_all(&mut self) -> Result {
        self.sync_all_pages()?;
        let ids: VecDeque<_> = self
            .model
            .documents()
            .iter()
            .filter(|d| d.dirty)
            .map(|d| d.id)
            .collect();
        if ids.is_empty() {
            self.status("No unsaved changes");
            return Ok(());
        }
        self.save_tabs(ids, None)
    }

    // Stop at each modal prompt. Only acceptance continues the queue. Resolve
    // identities again after a dialog so a tab switch can't redirect a save.
    pub(super) fn save_tabs(&mut self, mut ids: VecDeque<u64>, confirmed: Option<(u64, PathBuf)>) -> Result {
        let mut indices = Vec::new();
        while let Some(&id) = ids.front() {
            let Some(index) = self.model.documents().iter().position(|d| d.id == id) else {
                ids.pop_front();
                continue;
            };
            let doc = &self.model.documents()[index];
            let Some(path) = doc.path.as_ref() else { break };
            if !doc.dirty {
                ids.pop_front();
                continue;
            }
            if !confirmed.as_ref().is_some_and(|(key, p)| *key == id && p == path)
                && doc.needs_overwrite_confirmation()
            {
                break;
            }
            indices.push(index);
            ids.pop_front();
        }
        if !indices.is_empty() {
            let recent = self.model.settings.recent_files.clone();
            let result = self.model.save_user_files(&indices);
            for &index in &indices {
                let doc = &self.model.documents()[index];
                if !doc.dirty {
                    self.mark_history_saved(index);
                }
                self.refresh_caption(index)?;
            }
            if recent != self.model.settings.recent_files {
                self.refresh_recent()?;
            }
            if indices.contains(&self.model.active_index()) {
                self.refresh_changes()?;
                self.refresh_saved_outline()?;
            }
            result?;
        }
        if let Some(&id) = ids.front() {
            let doc = self.model.documents().iter().find(|d| d.id == id).unwrap();
            let Some(path) = doc.path.clone() else {
                ids.pop_front();
                return self.choose_save_path(id, ids);
            };
            return self.confirm(
                "File changed on disk",
                &format!("Overwrite the version of {} on disk?", path.display()),
                move |ui| ui.save_tabs(ids, Some((id, path))),
            );
        }
        self.status("Saved");
        Ok(())
    }

    pub(super) fn close_tab(&mut self) -> Result {
        self.sync()?;
        let doc = self.model.active_document().unwrap();
        if doc.dirty {
            let id = doc.id;
            self.confirm_discard(
                &format!("Discard changes to {}?", doc.display_name()),
                "Discard changes",
                move |ui| {
                    if let Some(index) = ui.model.documents().iter().position(|doc| doc.id == id) {
                        ui.activate(index)?;
                        ui.discard()?;
                    }
                    Ok(())
                },
            )
        } else {
            self.discard()
        }
    }
    fn discard(&mut self) -> Result {
        let id = self.model.active_document().unwrap().id;
        self.history.remove(&id);

        self.model.close_active()?;
        self.load_tab_inner(true)?;
        Ok(())
    }
    pub(super) fn quit(&mut self) -> Result {
        // A close can arrive in the same event batch as an edit or a page
        // switch. Flush pending buffers by document identity before deciding.
        if self
            .dialogs
            .iter()
            .any(|d| !d.window().widget().is_destroyed())
        {
            return Ok(());
        }
        self.sync_all_pages()?;
        if !self.model.has_dirty_documents() {
            return self.exit();
        }
        self.refresh_tabs()?;
        let dirty = self
            .model
            .documents()
            .iter()
            .filter(|doc| doc.dirty)
            .map(|doc| {
                doc.path
                    .as_ref()
                    .map_or_else(|| doc.display_name(), |p| p.display().to_string())
            })
            .collect::<Vec<_>>()
            .join("\n");
        self.confirm_discard(
            &format!("Quitting will discard unsaved changes in these documents:\n\n{dirty}"),
            "Discard and quit",
            |ui| {
                for i in (0..ui.model.documents().len()).rev() {
                    if ui.model.documents()[i].dirty {
                        ui.model.close_document_at(i)?;
                    }
                }
                ui.exit()
            },
        )
    }
    fn exit(&mut self) -> Result {
        if let Some(c) = &self.cancel {
            c.store(true, Ordering::Relaxed);
        }
        let size = self.window.widget().allocation();
        for (pane, width) in [
            (&self.project, &mut self.model.settings.project_pane_width),
            (&self.assistant, &mut self.model.settings.agent_pane_width),
        ] {
            if pane.widget().is_visible() {
                *width = Some(pane.widget().allocation().width);
            }
        }
        self.model.settings.window_width = Some(size.width);
        self.model.settings.window_height = Some(size.height);
        self.model.save_settings()?;
        self.stop_project()?;
        self.model.flush_on_exit();
        self.window.widget().destroy();
        Ok(())
    }
    // Editing or saving a tab does not change notebook membership.
    fn refresh_caption(&self, index: usize) -> Result {
        let doc = &self.model.documents()[index];
        if index == self.model.active_index() {
            self.window
                .set_title(Some(&format!("{} — Umbra Code Editor 0.7", doc.display_name())))?;
        }
        let Some(page) = self.pages.get(index).filter(|page| page.id == doc.id) else {
            return Ok(());
        };
        let path = doc.path.as_deref().and_then(Path::to_str);
        let title = page.title.widget();
        if title.get_tooltip_text().as_deref() != path {
            title.set_tooltip_text(path)?;
        }
        let name = tab_caption(doc);
        if page.title.text() != name {
            page.title.set_text(&name)?;
            self.sidebar.update_document_label(index, doc)?;
        }
        Ok(())
    }

    pub(super) fn refresh_tabs(&mut self) -> Result {
        self.syncing_tabs.set(true);
        let result = self.update_pages();
        self.syncing_tabs.set(false);
        result
    }
    fn update_pages(&mut self) -> Result {
        let active = self.model.active_index();
        let docs = self.model.documents();
        self.languages.select(&docs[active].language)?;
        for i in (0..self.pages.len()).rev() {
            let id = self.pages[i].id;
            if docs.get(i).is_none_or(|doc| doc.id != id) && !docs.iter().any(|doc| doc.id == id) {
                self.tabs
                    .remove_page(self.tabs.nth_page(i as i32).unwrap().id)?;
                self.pages.remove(i);
            }
        }
        for (i, doc) in docs.iter().enumerate() {
            if self.pages.get(i).is_none_or(|page| page.id != doc.id) {
                let page = if doc.id == self.page.id {
                    self.page.clone()
                } else {
                    Page::new(
                        doc.id,
                        &self.runtime,
                        &self.clipboard,
                        &self.tx,
                    )?
                };
                page.populate(doc, &self.model.settings, &self.tx)?;
                self.tabs.insert_page(
                    &OwnedWidget::new(page.code.clone()),
                    &OwnedWidget::new(page.header.clone()),
                    i as i32,
                )?;
                self.pages.insert(i, page);
            }
            self.refresh_caption(i)?;
        }
        if self.page.id != docs[active].id {
            self.page.toolbar.borrow().hide()?;
        }
        self.page = self.pages[active].clone();
        self.input_page.replace(self.page.clone());
        self.update_indent();
        if self.tabs.current_page() != active as i32 {
            self.tabs.set_current_page(active as i32)?;
        }
        Ok(())
    }
    pub(super) fn activate(&mut self, i: usize) -> Result {
        if i == self.model.active_index() {
            return Ok(());
        }
        self.sync()?;
        self.model.activate(i)?;
        self.expanded.clear();
        self.load_tab_inner(true)
    }
    pub(super) fn line_numbers(&self) -> Result {
        self.page.numbers(&self.model.settings)
    }
    pub(super) fn refresh_theme(&mut self) -> Result {
        let old = self.page.editor.get_buffer();
        let offset = |mark| -> Result<i64> {
            Ok(old
                .iter_at_mark_object(&mark)?
                .get_offset(&old.snapshot())? as i64)
        };
        let cursor = offset(old.get_insert())?;
        let bound = offset(old.get_selection_bound())?;
        let top = self.page.editor.get_vadjustment().get_value();
        let left = self.page.editor.get_hadjustment().get_value();
        let theme = SyntaxEngine::theme_for(&self.model.settings, &self.language.borrow());
        apply_style(&self.styles, &self.model.settings, &theme);
        for page in &self.pages {
            page.language.take();
        }
        self.load_tab()?;
        let buf = self.page.editor.get_buffer();
        buf.select_range(buf.iter_at_offset(cursor)?, buf.iter_at_offset(bound)?)?;
        self.page.editor.get_vadjustment().set_value(top)?;
        self.page.editor.get_hadjustment().set_value(left)?;
        Ok(())
    }
    // Poll on the existing UI timer. Selection and caret changes never
    // schedule a parse, and an edit or reload invalidates outstanding work.
    pub(super) fn refresh_syntax(&self) -> Result {
        for result in self.syntax.poll() {
            if let Some(page) = self.pages.iter().find(|page| {
                page.id == result.tab_key && page.syntax_revision.get() == result.revision
            }) {
                Self::apply_spans(
                    &page.editor.get_buffer(),
                    result.spans,
                    &page.theme.borrow(),
                )?;
            }
        }
        let page = &self.page;
        if page
            .syntax_due
            .get()
            .is_some_and(|due| due <= std::time::Instant::now())
        {
            page.syntax_due.set(None);
            let buf = page.editor.get_buffer();
            let theme = page.theme.borrow();
            if let Some(spans) = self.syntax.request(
                page.id,
                page.syntax_revision.get(),
                &self.language.borrow(),
                buf.snapshot().text(),
                &theme,
            ) {
                Self::apply_spans(&buf, spans, &theme)?;
            }
        }
        Ok(())
    }

    fn apply_syntax_tags(
        buf: &tk::TextBuffer,
        text: &str,
        language: &str,
        theme: &crate::syntax::Theme,
    ) -> Result {
        let spans = SyntaxEngine::highlight_with_theme(language, text, theme);
        Self::apply_spans(buf, spans, theme)
    }

    fn apply_spans(
        buf: &tk::TextBuffer,
        spans: Vec<crate::syntax::StyleSpan>,
        theme: &crate::syntax::Theme,
    ) -> Result {
        let image = buf.snapshot();
        let mut tags = HashMap::new();
        let mut ranges = Vec::with_capacity(spans.len());
        for span in spans {
            let handle = match tags.entry(span.kind) {
                std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let name = format!("{:?}", span.kind);
                    if let Some(handle) = buf.tag_table().lookup(&name) {
                        *entry.insert(handle)
                    } else {
                        let style = theme.style(span.kind);
                        let Ok(color) = tk::color::GdkRgba::parse(&style.foreground) else {
                            continue;
                        };
                        let tag = buf.create_tag(
                            Some(&name),
                            tk::TextTagProperties {
                                font_weight: style.bold.then_some(700),
                                foreground: Some(tk::color::ProfiledColor::new(
                                    [color.red, color.green, color.blue],
                                    color.alpha,
                                    tk::color::RgbProfile::Srgb,
                                )?),
                                ..Default::default()
                            },
                        )?;
                        *entry.insert(tag.admission().ok_or("Missing syntax tag")?)
                    }
                }
            };
            ranges.push(tk::TextTagRange {
                tag: handle,
                range: tk::TextSelection {
                    start: image.iter_at_byte(span.start)?.offset(),
                    end: image.iter_at_byte(span.end)?.offset(),
                },
            });
        }
        buf.set_tag_ranges(ranges)?;
        Ok(())
    }
    pub(super) fn load_tab(&mut self) -> Result {
        self.load_tab_inner(false)
    }
    pub(super) fn load_tab_inner(&mut self, retain_view: bool) -> Result {
        let doc = self.model.active_document().unwrap();
        let existing = self.pages.iter().find(|page| page.id == doc.id);
        if let Some(page) = existing
            && (!retain_view
                || page.language.borrow().as_ref() != Some(&doc.language)
                || page.editor.get_buffer().snapshot().text() != doc.text)
        {
            page.populate(doc, &self.model.settings, &self.tx)?;
        }
        let previous = self.language.replace(doc.language.clone());
        let language_changed = !previous.is_empty() && previous != doc.language;
        self.refresh_tabs()?;
        if language_changed {
            apply_style(&self.styles, &self.model.settings, &self.page.theme.borrow());
        }
        self.refresh_changes()?;
        self.page
            .gutter
            .widget()
            .set_visible(self.model.settings.show_line_numbers)?;
        self.reveal_active_file()?;
        self.page.changed.set(false);
        self.line_numbers()?;
        self.caret = None;
        self.update_position()?;
        self.status("");
        if self.window.widget().is_visible() {
            self.window
                .set_focus(Some(&OwnedWidget::new(self.page.editor.clone())))?;
        }
        Ok(())
    }
    pub(super) fn find(&mut self, needle: &str, options: FindOptions) -> Result {
        let buf = self.page.editor.get_buffer();
        let hits = self.model.find_all(needle, options)?;
        let pos = buf
            .get_text(buf.bounds().0, buf.get_selection_bounds().end, true)?
            .len();
        if let Some(hit) = hits
            .iter()
            .find(|h| h.start >= pos)
            .or_else(|| hits.first())
        {
            let a = buf.iter_at_byte(hit.start)?;
            buf.select_range(buf.iter_at_byte(hit.end)?, a)?;
            self.page.editor.scroll_to_iter(a, 0.05, true, 0., 0.4)?;
        }
        self.status(format!("{} matches", hits.len()));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_edits_preserve_unchanged_unicode_and_skip_identical_text() -> Result {
        let buf = tk::TextBuffer::new();
        for (before, after, replacement) in [
            ("αé尾", "αè尾", "è"),
            ("a😀b", "a🠀b", "🠀"),
            ("α尾", "α🦀尾", "🦀"),
            ("α🦀尾", "α尾", ""),
            ("αα", "α", ""),
            ("", "α", "α"),
            ("α", "", ""),
        ] {
            buf.set_text(before)?;
            let generation = buf.snapshot().text_generation();
            assert_eq!(changed_text(before, after).1, replacement);
            update_buffer(&buf, after)?;
            update_buffer(&buf, after)?;
            assert_eq!(buf.snapshot().text(), after);
            assert_eq!(buf.snapshot().text_generation(), generation + 1);
        }
        Ok(())
    }

    #[test]
    fn saved_ai_edits_round_trip_without_writing_during_undo() -> Result {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("demo.rs");
        std::fs::write(&path, "// café\nfn before() {}")?;
        let mut doc = EditorDocument::open(1, &path)?;
        let mut undo = Undo::default();
        undo.record(&doc);
        doc.update_text("// café\nfn after() {}".into(), true);
        doc.save()?;
        undo.saved(&doc.text);
        assert_eq!(undo.step(&mut doc, false), Some("// café\nfn ".chars().count()));
        assert!(doc.dirty && doc.text.contains("before"));
        assert!(std::fs::read_to_string(&path)?.contains("after"));
        assert!(undo.step(&mut doc, true).is_some());
        assert!(!doc.dirty && doc.text.contains("after"));
        undo.step(&mut doc, false).unwrap();
        doc.save()?;
        undo.saved(&doc.text);
        undo.step(&mut doc, true).unwrap();
        assert!(doc.dirty && doc.text.contains("after"));
        assert!(std::fs::read_to_string(&path)?.contains("before"));
        Ok(())
    }

    #[test]
    fn ai_edit_preserves_user_draft_and_branches_after_undo() {
        let mut doc = EditorDocument::untitled(1);
        let mut undo = Undo::default();
        doc.set_text("user draft".into());
        undo.record(&doc);
        doc.update_text("AI revision".into(), true);
        undo.step(&mut doc, false).unwrap();
        assert_eq!(doc.text, "user draft");
        assert!(doc.dirty && doc.model_changes.is_empty());
        undo.step(&mut doc, true).unwrap();
        assert_eq!(doc.text, "AI revision");
        assert!(!doc.model_changes.is_empty());
        undo.step(&mut doc, false).unwrap();
        undo.record(&doc);
        doc.set_text("different revision".into());
        assert_eq!(undo.step(&mut doc, true), None);
        assert_eq!(doc.text, "different revision");
    }

    #[test]
    fn backspace_uses_previous_stop_and_preserves_text_after_caret() -> Result {
        use crate::settings::IndentMode;
        let view = TextView::new()?;
        let buf = view.get_buffer();
        for (prefix, width, expected) in [
            ("        ", 4, "    "), ("      ", 4, "    "), ("  ", 4, ""),
            ("    ", 2, "  "), ("      ", 3, "   "), ("\t    ", 4, "\t"),
        ] {
            buf.set_text(&format!("λ\n{prefix}  café"))?;
            buf.place_cursor(buf.iter_at_offset((2 + prefix.len()) as i64)?)?;
            assert!(indent_backspace(&view, &IndentMode::Spaces(width))?);
            assert_eq!(buf.text(), format!("λ\n{expected}  café"));
            assert_eq!(buf.cursor_position(), 2 + expected.len());
        }
        Ok(())
    }

    #[test]
    fn backspace_defers_native_edits_outside_soft_indentation() -> Result {
        use crate::settings::IndentMode;
        let view = TextView::new()?;
        let buf = view.get_buffer();
        let mode = IndentMode::Spaces(4);
        for (text, indent) in [
            ("", &mode), ("code    ", &mode), ("λ\n", &mode), ("\t", &mode),
            ("    ", &IndentMode::Disabled), ("\t", &IndentMode::Tabs),
        ] {
            buf.set_text(text)?;
            buf.place_cursor(buf.end_iter())?;
            assert!(!indent_backspace(&view, indent)?);
            assert_eq!(buf.text(), text);
        }
        buf.set_text("    text")?;
        buf.select_range(buf.iter_at_offset(4)?, buf.iter_at_offset(2)?)?;
        assert!(!indent_backspace(&view, &mode)?);
        assert!(buf.get_selection_bounds().selected);
        Ok(())
    }

    #[test]
    fn tab_indents_only_selected_lines_and_preserves_blank_lines() -> Result {
        use crate::settings::IndentMode;
        let view = TextView::new()?;
        let buf = view.get_buffer();
        let code = "α\n\nnext";
        buf.set_text(code)?;
        buf.select_range(buf.start_iter(), buf.iter_at_line(2))?;
        let spaces = IndentMode::Spaces(2);
        tab_key(&view, &spaces, false)?;
        assert_eq!(buf.text(), "  α\n  \nnext");
        assert_eq!(buf.cursor_position(), 0);
        tab_key(&view, &spaces, true)?;
        assert_eq!(buf.text(), code);
        Ok(())
    }

    #[test]
    fn python_comment_retyped_at_offset_zero_recovers_its_color() -> Result {
        let buf = tk::TextBuffer::new();
        let theme = Default::default();
        let code = "# Web reader λ\n# Second comment\n";
        buf.set_text(code)?;
        Ui::apply_syntax_tags(&buf, code, "Python", &theme)?;
        let tag = buf.tag_table().lookup("Comment").unwrap();
        buf.delete(buf.start_iter(), buf.iter_at_offset(1)?)?;
        buf.insert(buf.start_iter(), "#")?;
        buf.place_cursor(buf.iter_at_offset(1)?)?;
        Ui::apply_syntax_tags(&buf, code, "Python", &theme)?;
        assert!(buf.snapshot().has_tag(buf.start_iter(), tag)?);
        assert!(buf.snapshot().has_tag(buf.iter_at_line(1), tag)?);
        assert_eq!(buf.cursor_position(), 1);
        buf.set_text("plain")?;
        Ui::apply_syntax_tags(&buf, "plain", "Python", &theme)?;
        assert!(buf.snapshot().tag_intervals().is_empty());
        Ok(())
    }

    #[test]
    fn rust_highlighting_reaches_the_last_line_after_many_tokens() -> Result {
        let mut code = "let x = 42; // café λ\n".repeat(500);
        let offset = code.chars().count();
        code.push_str("let folder_chip = Button::new_with_label(\"Archbuilder ▾\");");
        let buf = tk::TextBuffer::new();
        buf.set_text(&code)?;
        Ui::apply_syntax_tags(&buf, &code, "Rust", &Default::default())?;
        let image = buf.snapshot();
        for (name, index) in [("Keyword", offset), ("String", code.chars().count() - 4)] {
            let tag = buf.tag_table().lookup(name).unwrap();
            assert!(image.has_tag(buf.iter_at_offset(index as i64)?, tag)?);
        }
        Ok(())
    }

    #[test]
    fn dirty_marker_survives_truncation_and_is_never_duplicated() {
        let mut doc = crate::document::EditorDocument::untitled(5);
        for path in [None, Some("main.rs"), Some("éxample_with_a_long_filename.rs")] {
            doc.path = path.map(PathBuf::from);
            doc.dirty = false;
            let clean = tab_caption(&doc);
            assert!(!clean.contains('*'));
            doc.dirty = true;
            assert_eq!(tab_caption(&doc), format!("* {clean}"));
        }
    }
}
