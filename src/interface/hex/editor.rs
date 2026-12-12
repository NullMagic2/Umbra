use super::*;
use crate::model_changes::ModelChanges;
type Snapshot = (String, Arc<ModelChanges>);
use crate::{app::FindOptions, syntax::SyntaxEngine};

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
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n - 1).collect::<String>())
    }
}
impl Ui {
    pub(super) fn sync(&mut self) -> Result {
        if self.changed.replace(false) {
            let text = self.editor.get_buffer().text();
            let old = self.model.active_document().unwrap();
            if old.text != text {
                let update_tabs = !old.dirty;
                self.history
                    .entry(old.id)
                    .or_default()
                    .push(old.text.clone(), old.model_changes.clone());
                self.model.sync_active_text(text)?;
                if update_tabs {
                    self.refresh_tabs()?;
                }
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
        self.model.new_document();
        self.load_tab()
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
            self.index();
            self.refresh_files()?;
        } else {
            if let Some(i) = self.model.open_index(path) {
                self.model.activate(i)?;
            } else {
                self.model.open_document(path)?;
            }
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
    pub(super) fn refresh_files(&self) -> Result {
        clear(&self.sidebar)?;
        let roots = self.model.project_folders();
        let files = self
            .model
            .settings
            .project
            .enabled_entries()
            .filter(|entry| entry.kind == crate::project::ProjectEntryKind::File)
            .map(|entry| entry.path.clone())
            .collect::<Vec<_>>();
        if roots.is_empty() && files.is_empty() {
            for (i, doc) in self.model.documents().iter().enumerate() {
                let active = i == self.model.active_index();
                let name = short(&doc.display_name(), 21);
                self.tree_item(
                    &format!("{} {name}", if active { "⌄" } else { "›" }),
                    move |ui| ui.activate(i),
                )?;
                if active {
                    self.outline(0)?;
                }
            }
        }
        for path in roots.into_iter().chain(files) {
            self.project_entry(path, 0)?;
        }
        Ok(())
    }
    fn tree_item(
        &self,
        title: &str,
        run: impl Fn(&mut Ui) -> Result + Send + Sync + 'static,
    ) -> Result<Button> {
        let item = action(&self.sidebar, title, &self.tx, run)?;
        item.set_xalign(0.)?;
        item.widget().set_name(Some("treeitem"))?;
        Ok(item)
    }
    fn outline(&self, depth: usize) -> Result {
        let doc = self.model.active_document().unwrap();
        let Some(path) = doc.path.as_deref() else {
            return Ok(());
        };
        let Some(tree) = crate::codegraph_service::parse_symbols_for_buffer(path, doc.text.clone())
        else {
            return Ok(());
        };
        let prefix = "    ".repeat(depth + 1);
        let title = short(&format!("{} [{}]", doc.display_name(), tree.language), 21);
        label(&self.sidebar, &format!("{prefix}⌄ {title}"), false)?
            .widget()
            .set_size_request(-1, 25)?;
        for node in tree.symbols {
            self.tree_node(node, depth)?;
        }
        Ok(())
    }
    fn project_entry(&self, path: PathBuf, depth: usize) -> Result {
        let name = short(&path.file_name().unwrap_or_default().to_string_lossy(), 21);
        let prefix = "    ".repeat(depth);
        if !path.is_dir() {
            let active = self.model.active_document().and_then(|d| d.path.as_ref()) == Some(&path);
            let mark = if active { "⌄" } else { "  " };
            self.tree_item(&format!("{prefix}{mark} {name}"), move |ui| ui.open(&path))?;
            if active {
                self.outline(depth)?;
            }
            return Ok(());
        }
        let expanded = (depth == 0) != self.toggled_dirs.contains(&path);
        let dir = path.clone();
        let mark = if expanded { "⌄" } else { "›" };
        self.tree_item(&format!("{prefix}{mark} {name}"), move |ui| {
            if !ui.toggled_dirs.remove(&dir) {
                ui.toggled_dirs.insert(dir.clone());
            }
            ui.folder = dir.clone();
            ui.refresh_files()
        })?;
        if !expanded {
            return Ok(());
        }
        let Ok(entries) = std::fs::read_dir(&path) else {
            label(&self.sidebar, &format!("{prefix}    Unavailable"), false)?;
            return Ok(());
        };
        let mut files = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| !self.model.settings.project.excludes(path))
            .collect::<Vec<_>>();
        files.sort_by_cached_key(|path| {
            (
                !path.is_dir(),
                path.file_name().unwrap_or_default().to_ascii_lowercase(),
            )
        });
        const PAGE: usize = 200;
        let limit = self.directory_rows.get(&path).copied().unwrap_or(PAGE);
        let more = files.len() > limit;
        for file in files.into_iter().take(limit) {
            self.project_entry(file, depth + 1)?;
        }
        if more {
            self.tree_item(&format!("{prefix}    Show more…"), move |ui| {
                ui.directory_rows.insert(path.clone(), limit + PAGE);
                ui.refresh_files()
            })?;
        }
        Ok(())
    }
    fn tree_node(&self, node: crate::codegraph_service::TreeSymbol, depth: usize) -> Result {
        let prefix = "    ".repeat(depth + 2);
        let id = node.id;
        let branch = !node.children.is_empty();
        let expanded = self.expanded.contains(&id);
        let mark = if !branch {
            "  "
        } else if expanded {
            "⌄ "
        } else {
            "› "
        };
        let line = node.start_line.saturating_sub(1);
        let title = short(
            &format!("{} {}", node.kind_label.to_lowercase(), node.name),
            19usize.saturating_sub(depth * 2).max(8),
        );
        let name = format!("{prefix}{mark}{title}");
        let b = self.tree_item(&name, move |ui| {
            if branch {
                if !ui.expanded.remove(&id) {
                    ui.expanded.insert(id.clone());
                }
                ui.refresh_files()?;
            }
            let buf = ui.editor.get_buffer();
            let iter = buf.iter_at_line(line);
            buf.place_cursor(iter)?;
            ui.editor.scroll_to_iter(iter, 0.05, true, 0., 0.3)?;
            ui.window
                .set_focus(Some(&OwnedWidget::new(ui.editor.clone())))?;
            Ok(())
        })?;
        b.widget().set_tooltip_text(Some(&node.signature))?;
        if expanded {
            for child in node.children {
                self.tree_node(child, depth + 1)?;
            }
        }
        Ok(())
    }
    pub(super) fn update_position(&mut self) -> Result {
        use crate::settings::IndentMode;
        let image = self.editor.get_buffer().snapshot();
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
        let id = self.model.active_document().unwrap().id;
        if let Some(undo) = self.history.get_mut(&id) {
            for (_, marks) in undo.past.iter_mut().chain(&mut undo.future) {
                if !marks.is_empty() {
                    *marks = Default::default();
                }
            }
        }
        self.refresh_changes()
    }
    pub(super) fn save(&mut self) -> Result {
        let doc = self.model.active_document().unwrap();
        if doc.path.is_none() {
            return self.path_dialog("Save as");
        }
        if doc.changed_externally()
            || doc.last_disk_modified.is_none() && doc.path.as_ref().unwrap().exists()
        {
            return self.confirm(
                "File changed on disk",
                "Overwrite the version on disk?",
                |ui| ui.save_now(),
            );
        }
        self.save_now()
    }
    fn save_now(&mut self) -> Result {
        self.model.save_active()?;
        self.refresh_tabs()?;
        self.clear_saved_marks()?;
        self.status("Saved");
        self.refresh_files()
    }
    pub(super) fn close_tab(&mut self) -> Result {
        if self.model.active_document().unwrap().dirty {
            self.confirm(
                "Unsaved changes",
                "Discard this tab’s changes?",
                Ui::discard,
            )
        } else {
            self.discard()
        }
    }
    fn discard(&mut self) -> Result {
        self.history
            .remove(&self.model.active_document().unwrap().id);
        self.model.close_active()?;
        self.load_tab()
    }
    pub(super) fn quit(&mut self) -> Result {
        if self.model.has_dirty_documents() {
            return self.confirm(
                "Unsaved changes",
                "Quit and discard all unsaved changes?",
                |ui| {
                    for i in (0..ui.model.documents().len()).rev() {
                        if ui.model.documents()[i].dirty {
                            ui.model.close_document_at(i)?;
                        }
                    }
                    ui.exit()
                },
            );
        }
        self.exit()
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
    pub(super) fn refresh_tabs(&self) -> Result {
        clear(&self.tabs)?;
        let active = self.model.active_index();
        let docs = self.model.documents();
        let title = docs[active].display_name();
        self.window
            .set_title(Some(&format!("{title} — Umbra Code Editor 0.7")))?;
        let start = active.saturating_sub(2).min(docs.len().saturating_sub(4));
        if start > 0 {
            action(&self.tabs, "‹", &self.tx, move |ui| {
                ui.activate(start - 1)
            })?;
        }
        for (i, doc) in docs.iter().enumerate().skip(start).take(4) {
            let name = short(
                doc.path
                    .as_ref()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .unwrap_or("Untitled"),
                13,
            );
            let slot = WidgetBox::new(BoxOrientation::Vertical, 0);
            slot.widget()
                .set_margins(tk::widget_layout::WidgetMargins {
                    top: 7,
                    left: if i == start { 6 } else { 0 },
                    right: 0,
                    bottom: 0,
                })?;
            if i == active {
                let line = WidgetBox::new(BoxOrientation::Horizontal, 0);
                line.widget().set_size_request(-1, 2)?;
                background(&line, tk::surface::RgbaPixel::new(55, 113, 216, 255))?;
                add(&slot, line, false)?;
            }
            let tab = WidgetBox::new(BoxOrientation::Horizontal, 0);
            let b = action(
                &tab,
                &format!("{name}{}", if doc.dirty { " *" } else { "" }),
                &self.tx,
                move |ui| ui.activate(i),
            )?;
            let close = action(&tab, "×", &self.tx, move |ui| {
                if ui.model.active_index() != i {
                    ui.activate(i)?;
                }
                ui.close_tab()
            })?;
            b.widget()
                .set_name(Some(if i == active { "selectedTab" } else { "tab" }))?;
            close.widget().set_name(Some(if i == active {
                "selectedClose"
            } else {
                "closeTab"
            }))?;
            add(&slot, tab, true)?;
            add(&self.tabs, slot, false)?;
        }
        if start + 4 < docs.len() {
            action(&self.tabs, "›", &self.tx, move |ui| {
                ui.activate(start + 4)
            })?;
        }
        Ok(())
    }
    pub(super) fn activate(&mut self, i: usize) -> Result {
        self.model.activate(i)?;
        self.expanded.clear();
        self.load_tab()
    }
    pub(super) fn line_numbers(&self) -> Result {
        let count = self
            .model
            .active_document()
            .unwrap()
            .text
            .split('\n')
            .count();
        let buf = self.gutter.get_buffer();
        if self.model.settings.show_line_numbers && buf.text().lines().count() != count {
            let width = count.to_string().len().max(2);
            self.gutter.widget().set_size_request(
                (width as i32 + 1) * (self.model.settings.editor_font_size as i32 + 5) * 2 / 3 + 3,
                -1,
            )?;
            buf.set_text(
                &(1..=count)
                    .map(|i| format!("{i:>width$}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
            )?;
        }
        Ok(())
    }
    pub(super) fn refresh_theme(&mut self) -> Result {
        let old = self.editor.get_buffer();
        let offset = |mark| -> Result<i64> {
            Ok(old
                .iter_at_mark_object(&mark)?
                .get_offset(&old.snapshot())? as i64)
        };
        let cursor = offset(old.get_insert())?;
        let bound = offset(old.get_selection_bound())?;
        let top = self.editor.get_vadjustment().get_value();
        let left = self.editor.get_hadjustment().get_value();
        let theme = SyntaxEngine::theme_for(&self.model.settings, &self.language.borrow());
        apply_style(&self.styles, &self.model.settings, &theme);
        self.load_tab()?;
        let buf = self.editor.get_buffer();
        buf.select_range(buf.iter_at_offset(cursor)?, buf.iter_at_offset(bound)?)?;
        self.editor.get_vadjustment().set_value(top)?;
        self.editor.get_hadjustment().set_value(left)?;
        Ok(())
    }
    pub(super) fn load_tab(&mut self) -> Result {
        self.refresh_tabs()?;
        self.refresh_changes()?;
        let doc = self.model.active_document().unwrap();
        let previous = self.language.replace(doc.language.clone());
        let buf = tk::text_buffer::TextBuffer::new();
        buf.set_text(&doc.text)?;
        let theme = SyntaxEngine::theme_for(&self.model.settings, &doc.language);
        if !previous.is_empty() && previous != doc.language {
            apply_style(&self.styles, &self.model.settings, &theme);
        }
        let spans = SyntaxEngine::highlight_with_theme(&doc.language, &doc.text, &theme);
        for span in spans.into_iter().take(1200) {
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
            if let (Ok(a), Ok(b)) = (buf.iter_at_byte(span.start), buf.iter_at_byte(span.end)) {
                buf.apply_tag_by_name(&name, a, b)?;
            }
        }
        buf.place_cursor(buf.iter_at_line(0))?;
        let changed = self.changed.clone();
        buf.connect_changed(move |c| {
            if c.before.text() != c.after.text() {
                changed.set(true)
            }
        });
        self.editor.set_buffer(Some(buf))?;
        self.changed.set(false);
        self.line_numbers()?;
        self.caret = None;
        self.update_position()?;
        self.refresh_files()?;
        self.status("");
        if self.window.widget().is_visible() {
            self.window
                .set_focus(Some(&OwnedWidget::new(self.editor.clone())))?;
        }
        Ok(())
    }
    pub(super) fn find(&mut self, needle: &str, options: FindOptions) -> Result {
        let buf = self.editor.get_buffer();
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
            self.editor.scroll_to_iter(a, 0.05, true, 0., 0.4)?;
        }
        self.status(format!("{} matches", hits.len()));
        Ok(())
    }
}
