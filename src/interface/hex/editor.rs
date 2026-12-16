use super::*;
use crate::model_changes::ModelChanges;
type Snapshot = (String, Arc<ModelChanges>);
use crate::{app::FindOptions, syntax::SyntaxEngine};
use std::fmt::Write as _;
use std::collections::VecDeque;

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
    pub toolbar: std::cell::RefCell<toolbar::SelectionActions>,
    pub selection: tk::gesture::GestureDrag,
    _scroll: tk::event_controller::EventControllerScroll,
}
impl Page {
    fn populate(
        &self,
        doc: &crate::document::EditorDocument,
        settings: &Settings,
        tx: &Sender,
    ) -> Result {
        let doc_lang = doc.language.clone();
        let theme = SyntaxEngine::theme_for(settings, &doc_lang);

        let buf = tk::text_buffer::TextBuffer::new();
        buf.set_text(&doc.text)?;
        Ui::apply_syntax_tags(&buf, &doc.text, &doc_lang, &theme)?;
        buf.place_cursor(buf.iter_at_line(0))?;
        let changed = self.changed.clone();
        let tx = tx.clone();
        buf.connect_changed(move |c| {
            if c.before.text() != c.after.text() {
                changed.set(true);
                tx.wake();
            }
        });
        self.editor.set_buffer(Some(buf))?;
        self.language.replace(Some(doc_lang));
        self.changed.set(false);
        self.gutter
            .widget()
            .set_visible(settings.show_line_numbers)?;
        self.numbers(&doc.text, settings)
    }
    fn numbers(&self, text: &str, settings: &Settings) -> Result {
        let count = text.bytes().filter(|byte| *byte == b'\n').count() + 1;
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
                .set_size_request(self.gutter_width.get() * self.editor.get_zoom() / 100, -1)?;
            let mut numbers = String::with_capacity(count * (width + 1));
            for i in 1..=count {
                if i > 1 {
                    numbers.push('\n');
                }
                let _ = write!(numbers, "{i:>width$}");
            }
            buf.set_text(&numbers)?;
        }
        Ok(())
    }

    pub fn new(
        id: u64,
        runtime: &ApplicationRuntime,
        clipboard: &tk::text_view::TextViewClipboardServices,
        tx: &Sender,
        prompt: &TextView,
    ) -> Result<Rc<Self>> {
        let code = WidgetBox::new(BoxOrientation::Horizontal, 0);

        let tints = Rc::new(changes::Tints::default());
        let editor = configure_view(tints.clone(), clipboard, true, true)?;
        editor.set_left_margin(10)?;
        let gutter = text_view(clipboard, true, false)?;
        // Keep the first line and its number aligned below the tab strip.
        for view in [&editor, &gutter] {
            view.set_top_margin(8)?;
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
        menu::text_menus(runtime, &[&editor], prompt)?;
        let selection = interaction::setup(&[(&editor, false)], tx)?.remove(0);
        let header = row();
        header
            .widget()
            .set_margins(tk::widget_layout::WidgetMargins {
                left: 8,
                right: 5,
                top: 3,
                bottom: 3,
            })?;
        let title = label(&header, "", false)?;
        title.widget().set_size_request(-1, 28)?;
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
    pub fn push(&mut self, text: String, marks: Arc<ModelChanges>) {
        self.future.clear();
        self.past.push((text, marks));
        if self.past.len() > 80
            || self.past.iter().map(|s| s.0.len()).sum::<usize>() > 16 * 1024 * 1024
        {
            self.past.remove(0);
        }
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
                self.history
                    .entry(old.id)
                    .or_default()
                    .push(old.text.clone(), old.model_changes.clone());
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
    pub(super) fn undo(&mut self, redo: bool) -> Result {
        let doc = self.model.active_document().unwrap();
        let undo = self.history.entry(doc.id).or_default();
        let (from, to) = if redo {
            (&mut undo.future, &mut undo.past)
        } else {
            (&mut undo.past, &mut undo.future)
        };
        if let Some((text, marks)) = from.pop() {
            to.push((doc.text.clone(), doc.model_changes.clone()));
            self.model.sync_active_text(text)?;
            self.model.active_document_mut().unwrap().model_changes = marks;
            self.load_tab()?;
        }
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
        std::thread::spawn(move || {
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
    pub(super) fn update_position(&mut self) -> Result {
        use crate::settings::IndentMode;
        let image = self.page.editor.get_buffer().snapshot();
        let cursor = image.iter_at_mark(image.insert_mark())?;
        let pos = (
            cursor.get_line(&image)? + 1,
            cursor.get_line_offset(&image)? + 1,
        );
        if self.caret == Some(pos) {
            return Ok(());
        }
        self.caret = Some(pos);
        let doc = self.model.active_document().unwrap();
        let indent = match self.model.settings.smart_indent {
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
        self.clear_saved_history(self.model.active_document().unwrap().id);
        self.refresh_changes()
    }
    pub(super) fn clear_saved_history(&mut self, id: u64) {
        if let Some(undo) = self.history.get_mut(&id) {
            for (_, marks) in undo.past.iter_mut().chain(&mut undo.future) {
                if !marks.is_empty() {
                    *marks = Default::default();
                }
            }
        }
    }
    fn sync_all_pages(&mut self) -> Result {
        self.sync()?;
        for page in &self.pages {
            if page.changed.get()
                && let Some(index) = self.model.documents().iter().position(|d| d.id == page.id)
            {
                self.model.sync_text_at(index, page.editor.get_buffer().text())?;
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
                    self.clear_saved_history(doc.id);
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
            if !docs.iter().any(|doc| doc.id == self.pages[i].id) {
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
                        &self.prompt,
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
            self.pages[i].title
                .widget()
                .set_tooltip_text(doc.path.as_ref().and_then(|p| p.to_str()))?;
        }
        if self.page.id != docs[active].id {
            self.page.toolbar.borrow().hide()?;
        }
        self.page = self.pages[active].clone();
        self.key_editor.replace(self.page.editor.clone());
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
        let text = &self.model.active_document().unwrap().text;
        self.page.numbers(text, &self.model.settings)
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
    fn apply_syntax_tags(
        buf: &tk::text_buffer::TextBuffer,
        text: &str,
        language: &str,
        theme: &crate::syntax::Theme,
    ) -> Result {
        let spans: Vec<_> = SyntaxEngine::highlight_with_theme(language, text, theme)
            .into_iter()
            .take(1200)
            .collect();
        if spans.is_empty() {
            return Ok(());
        }
        // Convert byte offsets to char offsets in a single O(N) pass rather than
        // rescanning UTF-8 from byte 0 on every span.
        let mut byte_pos = 0usize;
        let mut char_pos = 0i64;
        let mut chars = text.char_indices().peekable();
        let mut byte_to_char = |target: usize| -> i64 {
            let clamped = target.min(text.len());
            if clamped < byte_pos {
                return text[..clamped].chars().count() as i64;
            }
            while let Some(&(idx, _)) = chars.peek() {
                if idx >= clamped {
                    break;
                }
                chars.next();
                char_pos += 1;
            }
            byte_pos = clamped;
            char_pos
        };
        for span in spans {
            let name = format!("{:?}", span.kind);
            if buf.tag_table().lookup(&name).is_none() {
                let style = theme.style(span.kind);
                let color = style.foreground;
                if let Ok(c) = tk::color::GdkRgba::parse(&color) {
                    buf.create_tag(
                        Some(&name),
                        tk::text_tag::TextTagProperties {
                            font_weight: style.bold.then_some(700),
                            foreground: Some(c.to_profiled(tk::color::RgbProfile::Srgb)?),
                            ..Default::default()
                        },
                    )?;
                } else {
                    continue;
                }
            }
            let start = byte_to_char(span.start);
            let end = byte_to_char(span.end);
            if let (Ok(a), Ok(b)) = (buf.iter_at_offset(start), buf.iter_at_offset(end)) {
                buf.apply_tag_by_name(&name, a, b)?;
            }
        }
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
        if !previous.is_empty() && previous != doc.language {
            let theme = SyntaxEngine::theme_for(&self.model.settings, &doc.language);
            apply_style(&self.styles, &self.model.settings, &theme);
        }
        self.refresh_tabs()?;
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
