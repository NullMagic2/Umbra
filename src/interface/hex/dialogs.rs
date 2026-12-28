use super::*;
use crate::settings;
mod commands;
pub(super) use commands::CommandState;
mod progress;
pub(super) use progress::ProgressView;
mod picker;
mod preferences;
use picker::Picker;
use tk::CheckButton;
use tk::file_chooser::FileChooserAction;

fn field(group: &WidgetBox, name: &str) -> Result<WidgetBox> {
    let line = row();
    label(&line, name, false)?
        .widget()
        .set_size_request(184, 32);
    add(group, line.clone(), false)?;
    Ok(line)
}
fn check(group: &WidgetBox, title: &str, on: bool) -> Result<CheckButton> {
    let c = CheckButton::new(title);
    c.button().set_xalign(0.);
    c.set_active(on)?;
    add(group, c.clone(), false)?;
    Ok(c)
}
impl Ui {
    fn dialog_text(&self, code: bool, editable: bool) -> Result<TextView> {
        let view = text_view(&self.clipboard, code, editable)?;
        interaction::selection(&view, None)?;
        let history = editable.then(|| field_history::view(&view, None)).transpose()?;
        menu::text_menu(&self.runtime, &view, history, None)?;
        Ok(view)
    }

    fn entry(&self, line: &WidgetBox, value: &str) -> Result<Entry> {
        let input = Entry::new(value)?;
        input.set_clipboard_services(Some(tk::entry::EntryClipboardServices {
            clipboard: self.clipboard.clipboard.clone(),
            context: self.runtime.context(),
        }))?;
        picker::entry_menu(&input, &self.window)?;
        add(line, input.clone(), true)?;
        Ok(input)
    }
    pub(super) fn dialog(
        &mut self,
        title: &str,
        w: i32,
        h: i32,
    ) -> Result<(tk::dialog::DialogWindow, WidgetBox)> {
        let (dialog, root) = self.dialog_shell(title, w, h)?;
        pad(&root, 18)?;
        label(&root, title, false)?
            .widget()
            .set_name(Some("heading"))?;
        Ok((dialog, root))
    }
    fn dialog_shell(
        &mut self,
        title: &str,
        w: i32,
        h: i32,
    ) -> Result<(tk::dialog::DialogWindow, WidgetBox)> {
        let (dialog, root) = self.make_dialog(title, w, h, true)?;
        self.dialogs.push(dialog.clone());
        Ok((dialog, root))
    }

    fn make_dialog(&self, title: &str, w: i32, h: i32, modal: bool) -> Result<(tk::dialog::DialogWindow, WidgetBox)> {
        let dialog = tk::dialog::DialogWindow::with_environment(
            Some(title),
            false,
            &self.runtime.window_environment(),
        )?;
        let window = dialog.window();
        disarm_window_control_focus(&window);
        let class = self.window.get_wmclass();
        window.set_wmclass(class.name.as_deref(), class.class.as_deref())?;
        window.set_transient_for(Some(&self.window))?;
        window.set_destroy_with_parent(true);
        self.runtime.context().wait_future(
            window.set_icon(self.window.get_icon()), Duration::from_secs(2),
        )??;
        window.set_modal(modal)?;
        window.set_default_size(w, h);
        dialog.get_action_area().widget().set_margin_right(24);
        dialog.get_action_area().widget().set_margin_bottom(10);
        let root = dialog.get_content_area();
        root.set_spacing(8);
        Ok((dialog, root))
    }
    fn footer(
        &self,
        dialog: &tk::dialog::DialogWindow,
        root: &WidgetBox,
        ok: &str,
        apply: impl Fn() -> Result<Job> + 'static,
    ) -> Result {
        self.dialog_buttons(dialog, root, "Cancel", ok, apply)
    }
    fn dialog_buttons(
        &self,
        dialog: &tk::dialog::DialogWindow,
        root: &WidgetBox,
        cancel: &str,
        ok: &str,
        apply: impl Fn() -> Result<Job> + 'static,
    ) -> Result {
        use tk::dialog::ResponseId;
        let error = label(root, "", false)?;
        error.widget().set_no_show_all(true)?;
        error.widget().hide()?;
        dialog.add_button(cancel, ResponseId::CANCEL)?;
        dialog
            .add_button(ok, ResponseId::ACCEPT)?
            .widget()
            .set_name(Some("primary"))?;
        dialog.set_default_response(ResponseId::ACCEPT)?;
        let tx = self.tx.clone();
        dialog.connect_response(move |(dialog, response)| {
            if *response == ResponseId::ACCEPT {
                match apply() {
                    Ok(job) => {
                        let _ = tx.send(job);
                    }
                    Err(e) => {
                        let _ = error.set_text(e.to_string());
                        let _ = error.widget().show();
                        return;
                    }
                }
            }
            dialog.window().widget().destroy();
        });
        let dialog = dialog.window();
        dialog.widget().show_all()?;
        if let Some(e) = dialog.take_native_error() {
            return Err(Box::new(e));
        }
        Ok(())
    }
    pub(super) fn confirm_discard(
        &mut self,
        message: &str,
        discard: &str,
        yes: impl FnOnce(&mut Ui) -> Result + Send + 'static,
    ) -> Result {
        use tk::dialog::ResponseId;
        let (dialog, root) = self.dialog("Unsaved changes", 620, 260)?;
        add(&root, scrolled(self.message_view(message)?)?, true)?;
        let cancel = dialog.add_button("Cancel", ResponseId::CANCEL)?;
        dialog.add_button(discard, ResponseId::ACCEPT)?;
        dialog.set_default_response(ResponseId::CANCEL)?;
        let tx = self.tx.clone();
        let action = std::cell::RefCell::new(Some(Box::new(yes) as Job));
        dialog.connect_response(move |(dialog, response)| {
            if *response == ResponseId::ACCEPT
                && let Some(job) = action.take()
            {
                let _ = tx.send(job);
            }
            dialog.window().widget().destroy();
        });
        let window = dialog.window();
        window.widget().show_all()?;
        window.set_focus(Some(&OwnedWidget::new(cancel)))?;
        if let Some(error) = window.take_native_error() {
            return Err(Box::new(error));
        }
        Ok(())
    }
    pub(super) fn ask_save(
        &mut self,
        file: &str,
        yes: impl FnOnce(&mut Ui) -> Result + Send + 'static,
    ) -> Result {
        self.confirm_with(
            "Save changes to disk?",
            self.message_view(&format!(
                "{file}\nSaving includes any unsaved changes in this file."
            ))?,
            "Keep unsaved",
            "Save now",
            190,
            yes,
        )
    }
    pub(super) fn confirm(
        &mut self,
        title: &str,
        text: &str,
        yes: impl FnOnce(&mut Ui) -> Result + Send + 'static,
    ) -> Result {
        self.confirm_with(
            title,
            self.message_view(text)?,
            "Cancel",
            "Continue",
            360,
            yes,
        )
    }
    pub(super) fn studio_help(&mut self) -> Result {
        self.confirm_with(
            "Unsloth Studio access",
            self.message_view(
                "Studio is running but denied access to its live model list. Downloaded files remain visible.\n\nFor keyless access, check Settings → Keyless API access in Studio. Inference only covers model listing and chat. Alternatively, enter a Studio API key in Umbra Preferences.\n\nUse Refresh after changing Studio settings.",
            )?,
            "Close",
            "Preferences",
            310,
            Self::settings,
        )
    }
    fn message_view(&self, text: &str) -> Result<TextView> {
        let view = self.dialog_text(false, false)?;
        view.get_buffer().set_text(text)?;
        Ok(view)
    }
    pub(super) fn confirm_with(
        &mut self,
        title: &str,
        view: TextView,
        cancel: &str,
        ok: &str,
        height: i32,
        yes: impl FnOnce(&mut Ui) -> Result + Send + 'static,
    ) -> Result {
        let (w, root) = self.dialog(title, if view.get_monospace() { 790 } else { 620 }, height)?;
        add(&root, scrolled(view)?, true)?;
        let job = std::cell::RefCell::new(Some(Box::new(yes) as Job));
        self.dialog_buttons(&w, &root, cancel, ok, move || {
            job.borrow_mut()
                .take()
                .ok_or_else(|| "Already handled".into())
        })
    }
    pub(super) fn path_dialog(&mut self, title: &'static str) -> Result {
        use FileChooserAction::*;
        let project = Path::new("Project.umbra");
        let (action, suggested) = match title {
            "Open folder" => (SelectFolder, None),
            "Save as" => {
                self.sync()?;
                let id = self.model.active_document().unwrap().id;
                return self.choose_save_path(id, Default::default());
            }
            "Save project as" => (
                Save,
                Some(
                    self.model
                        .settings
                        .active_project_file
                        .as_deref()
                        .unwrap_or(project),
                ),
            ),
            _ => (Open, None),
        };
        let tx = self.tx.clone();
        if title == "Attach image" {
            return Picker::new(self, &self.window).choose_many(
                title,
                action,
                suggested,
                true,
                move |paths| {
                    let _ = tx.send(Box::new(move |ui| {
                        let mut attached = Vec::with_capacity(paths.len());
                        for path in paths {
                            attached.push(ImageAttachment::from_file(&path)?);
                        }
                        ui.attach_pasted_images(attached)
                    }));
                    Ok(())
                },
            );
        }
        Picker::new(self, &self.window).choose(title, action, suggested, move |path| {
            let _ = tx.send(Box::new(move |ui| match title {
                "Open project" if !path.extension().is_some_and(|s| s == "umbra") => {
                    Err("Choose an .umbra project".into())
                }
                "Save project as" => {
                    let path = path.with_extension("umbra");
                    if path.exists() {
                        ui.confirm("Replace project?", &path.display().to_string(), move |ui| {
                            Ok(ui.model.save_umbra_project(&path)?)
                        })
                    } else {
                        Ok(ui.model.save_umbra_project(&path)?)
                    }
                }
                "Open folder" if !path.is_dir() => Err("Choose a folder".into()),
                _ => ui.open(&path),
            }));
            Ok(())
        })
    }
    pub(super) fn choose_save_path(&mut self, id: u64, rest: std::collections::VecDeque<u64>) -> Result {
        let index = self
            .model
            .documents()
            .iter()
            .position(|d| d.id == id)
            .ok_or("Tab closed")?;
        let doc = &self.model.documents()[index];
        let title = format!("Save as — {} (tab {})", doc.file_name(), index + 1);
        let tx = self.tx.clone();
        Picker::new(self, &self.window).choose(
            &title,
            FileChooserAction::Save,
            doc.path.as_deref(),
            move |path| {
                let _ = tx.send(Box::new(move |ui| {
                    if path.exists() {
                        ui.confirm("Replace file?", &path.display().to_string(), move |ui| {
                            ui.save_as(id, path, rest)
                        })
                    } else {
                        ui.save_as(id, path, rest)
                    }
                }));
                Ok(())
            },
        )
    }
    fn save_as(&mut self, id: u64, path: PathBuf, rest: std::collections::VecDeque<u64>) -> Result {
        let index = self
            .model
            .documents()
            .iter()
            .position(|d| d.id == id)
            .ok_or("Tab closed")?;
        let result = self.model.save_document_as(index, &path);
        if !self.model.documents()[index].dirty {
            self.mark_history_saved(index);
            self.refresh_recent()?;
            if self.model.active_index() == index {
                self.load_tab_inner(true)?;
            } else {
                self.refresh_tabs()?;
                self.refresh_files()?;
            }
        }
        result?;
        self.save_tabs(rest, None)
    }

    pub(super) fn goto_line(&mut self) -> Result {
        let (w, root) = self.dialog("Go to line", 400, 160)?;
        let input = self.entry(&field(&root, "Line number")?, "")?;
        let focus = input.clone();
        self.footer(&w, &root, "Go", move || {
            let number = input.get_text()?.trim().parse::<usize>()?;
            Ok(Box::new(move |ui| {
                let buf = ui.page.editor.get_buffer();
                if number == 0 || number > buf.line_count() {
                    return Err("Line outside document".into());
                }
                let pos = buf.iter_at_line(number - 1);
                buf.place_cursor(pos)?;
                ui.page.editor.scroll_to_iter(pos, 0.05, true, 0., 0.4)?;
                Ok(())
            }))
        })?;
        w.window().set_focus(Some(&OwnedWidget::new(focus)))?;
        Ok(())
    }
    pub(super) fn find_dialog(&mut self) -> Result {
        // Leave room for the client-side title bar, validation text and action row.
        let (w, root) = self.dialog("Find and replace", 580, 340)?;
        w.window().widget().set_size_request(480, 340);
        let needle = self.entry(
            &field(&root, "Find")?,
            &self.selection().unwrap_or_default(),
        )?;
        let replacement = self.entry(&field(&root, "Replace with")?, "")?;
        let tx = self.tx.clone();
        let flags = row();
        let case = check(&flags, "Match case", false)?;
        let word = check(&flags, "Whole word", false)?;
        let regex = check(&flags, "Regex", false)?;
        add(&root, flags, false)?;
        let options = move || crate::app::FindOptions {
            case_sensitive: case.is_active(),
            regex: regex.is_active(),
            whole_word: word.is_active(),
        };
        let find_options = options.clone();
        let search = needle.clone();
        needle.set_activates_default(true);
        replacement.set_activates_default(true);
        let next = button(&root, "Find next", move || {
            let n = search.get_text().unwrap_or_default();
            let opts = find_options();
            let _ = tx.send(Box::new(move |ui| ui.find(&n, opts)));
        })?;
        self.footer(&w, &root, "Replace all", move || {
            let n = needle.get_text()?;
            let r = replacement.get_text()?;
            let opts = options();
            if n.is_empty() {
                return Err("Enter text to find".into());
            }
            Ok(Box::new(move |ui| {
                let doc = ui.model.active_document().unwrap();
                let (id, text, marks, dirty) = (doc.id, doc.text.clone(), doc.model_changes.clone(), doc.dirty);
                let count = ui.model.replace_all(&n, &r, opts)?;
                if ui.model.active_document().unwrap().text != text {
                    ui.history.entry(id).or_default().push(text, marks, dirty);
                    ui.refresh_edit(ui.model.active_index())?;
                }
                ui.status(format!("Replaced {count} matches"));
                Ok(())
            }))
        })?;
        // Pressing Enter in either field searches. Only an explicit Replace all edits.
        next.widget().set_can_default(true)?;
        w.window().set_default_button(Some(&next))?;
        Ok(())
    }
    pub(super) fn documents_dialog(&mut self) -> Result {
        let (w, root) = self.dialog("Documents", 740, 465)?;
        let kb = &self.model.settings.knowledge_base;
        let url = self.entry(&field(&root, "Chroma URL")?, &kb.chroma_url)?;
        let collection = self.entry(&field(&root, "Collection")?, &kb.collection_name)?;
        let embeddings = self.entry(&field(&root, "Embedding URL")?, &kb.embedding_url)?;
        let model = self.entry(&field(&root, "Embedding model")?, &kb.embedding_model)?;
        let key = self.entry(&field(&root, "Embedding API key")?, &kb.embedding_api_key)?;
        key.set_visibility(false);
        let sources = self.dialog_text(false, true)?;
        let actions = row();
        label(&actions, "Documents · one path per line", true)?;
        let buf = sources.get_buffer();
        for (title, action) in [
            ("Add file", FileChooserAction::Open),
            ("Add folder", FileChooserAction::SelectFolder),
        ] {
            let picker = Picker::new(self, &w.window());
            let dest = buf.clone();
            button(&actions, &format!("{title}…"), move || {
                let dest = dest.clone();
                picker.prompt(title, action, move |path| {
                    let current = dest.text();
                    let path = path.to_str().ok_or("Invalid document path")?;
                    if !current.lines().any(|line| line == path) {
                        let sep = if current.is_empty() || current.ends_with('\n') {
                            ""
                        } else {
                            "\n"
                        };
                        dest.insert(dest.end_iter(), &format!("{sep}{path}"))?;
                    }
                    Ok(())
                });
            })?;
        }
        add(&root, actions, false)?;
        buf.set_text(
            &kb.resources
                .iter()
                .map(|r| r.path.display().to_string())
                .collect::<Vec<_>>()
                .join("\n"),
        )?;
        add(&root, scrolled(sources)?, true)?;
        self.footer(&w, &root, "Save", move || {
            let paths = buf
                .text()
                .lines()
                .filter(|p| !p.trim().is_empty())
                .map(PathBuf::from)
                .collect::<Vec<_>>();
            let (url, collection, embeddings, model, key) = (
                url.get_text()?,
                collection.get_text()?,
                embeddings.get_text()?,
                model.get_text()?,
                key.get_text()?,
            );
            Ok(Box::new(move |ui| {
                let kb = &mut ui.model.settings.knowledge_base;
                kb.chroma_url = url;
                kb.collection_name = collection;
                kb.embedding_url = embeddings;
                kb.embedding_model = model;
                kb.embedding_api_key = key;
                kb.resources = paths
                    .into_iter()
                    .map(|path| {
                        kb.resources
                            .iter()
                            .find(|r| r.path == path)
                            .cloned()
                            .unwrap_or_else(|| settings::KnowledgeResource {
                                is_folder: path.is_dir(),
                                path,
                                ..Default::default()
                            })
                    })
                    .collect();
                Ok(ui.model.save_settings()?)
            }))
        })?;
        w.window().widget().show_all()?;
        Ok(())
    }
}
