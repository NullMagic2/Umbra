use super::*;
use crate::embeddings;

fn hint(page: &WidgetBox, text: &str, width: usize) -> Result<WidgetBox> {
    let block = WidgetBox::new(BoxOrientation::Vertical, 0);
    let mut line = String::new();
    for word in text.split_whitespace() {
        if line.chars().count() + 1 + word.chars().count() > width && !line.is_empty() {
            label(&block, &line, false)?
                .widget()
                .set_size_request(-1, 19)?;
            line.clear();
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    label(&block, &line, false)?
        .widget()
        .set_size_request(-1, 19)?;
    add(page, block.clone(), false)?;
    Ok(block)
}

pub(super) fn permissions(
    page: &WidgetBox,
    s: &Settings,
) -> Result<impl Fn() -> settings::ToolPermissions + use<>> {
    let lang = s.ui_language;
    let p = &s.tool_permissions;
    page.set_spacing(0)?;
    hint(page, tr(lang, "perm.hint"), 101)?;
    let permission = |key, detail, width, on| -> Result<CheckButton> {
        let b = tick(page, tr(lang, key), on)?;
        b.widget().set_margins(margins(4, 0, 14, 2))?;
        hint(page, tr(lang, detail), width)?
            .widget()
            .set_margins(margins(24, 0, 0, 0))?;
        Ok(b)
    };
    let dev = permission("perm.compile", "perm.compile_detail", 95, p.compile_debug)?;
    let web = permission("perm.internet", "perm.internet_detail", 90, p.internet)?;
    let commands = permission("perm.commands", "perm.commands_detail", 90, p.commands)?;
    let files = permission("perm.files", "perm.files_detail", 90, p.files)?;
    let control = permission("perm.editor", "perm.editor_detail", 90, p.editor_control)?;
    let gui = permission("perm.gui", "perm.gui_detail", 91, p.gui_control)?;
    Ok(move || settings::ToolPermissions {
        commands: commands.is_active(),
        files: files.is_active(),
        editor_control: control.is_active(),
        compile_debug: dev.is_active(),
        internet: web.is_active(),
        gui_control: gui.is_active(),
    })
}

impl Ui {
    pub(super) fn prompt_pages(
        &self,
        system: &WidgetBox,
        report: &WidgetBox,
        dialog: &Prompt,
    ) -> Result<impl Fn(&mut Settings, &mut crate::project::ProjectProfile) + use<>> {
        let s = &self.model.settings;
        let profile = s.active_profile();
        let toolbar = line(system)?;
        toolbar.set_spacing(7)?;
        label(&toolbar, "Preset:", false)?;
        label(
            system,
            "System prompt sent to the AI agent (saved to project profile  .umbra when active):",
            false,
        )?
        .widget()
        .set_size_request(-1, 19)?;
        let prompt = self.pref_text(system, &profile.system_prompt)?;
        let presets = Rc::new(RefCell::new(profile.prompt_presets));
        let names = {
            let presets = presets.clone();
            move || {
                let mut keys = presets.borrow().keys().cloned().collect::<Vec<_>>();
                keys.sort();
                keys.insert(0, "(Active / Custom)".into());
                keys
            }
        };
        let buffer = prompt.get_buffer();
        let values = presets.clone();
        let custom = profile.system_prompt;
        let keys = names.clone();
        let choice = menu_button(&self.runtime, "(Active / Custom)", names, move |i| {
            let _ = buffer.set_text(values.borrow().get(&keys()[i]).unwrap_or(&custom));
        })?;
        add(&toolbar, choice.clone(), true)?;
        let (items, text, selector, ask) = (
            presets.clone(),
            prompt.get_buffer(),
            choice.clone(),
            dialog.clone(),
        );
        action_button(&toolbar, "Save preset…", 117, move || {
            let (items, text, selector) = (items.clone(), text.text(), selector.clone());
            ask.ask("Preset name", Some(""), "Save", move |name| {
                if name.is_empty() || name == "(Active / Custom)" {
                    return Err("Enter a preset name".into());
                }
                items.borrow_mut().insert(name.into(), text.clone());
                selector.set_label(name)?;
                Ok(())
            });
        })?;
        let (items, selector) = (presets.clone(), choice.clone());
        action_button(&toolbar, "Remove preset", 127, move || {
            items.borrow_mut().remove(&selector.label());
            let _ = selector.set_label("(Active / Custom)");
        })?;
        let buffer = prompt.get_buffer();
        action_button(&toolbar, "Restore default", 129, move || {
            let _ = choice.set_label("(Active / Custom)");
            let _ = buffer.set_text(settings::DEFAULT_SYSTEM_PROMPT);
        })?;
        hint(report, tr(s.ui_language, "prefs.report_prompt_hint"), 93)?;
        let report_prompt = self.pref_text(report, &s.report_prompt)?;
        let toolbar = line(report)?;
        label(&toolbar, "", true)?;
        let buffer = report_prompt.get_buffer();
        action_button(
            &toolbar,
            tr(s.ui_language, "report.restore_default"),
            129,
            move || {
                let _ = buffer.set_text(crate::reports::DEFAULT_REPORT_PROMPT);
            },
        )?;
        Ok(
            move |s: &mut Settings, profile: &mut crate::project::ProjectProfile| {
                let text = prompt.get_buffer().text();
                if text != profile.system_prompt {
                    s.system_prompt = text.clone();
                    profile.system_prompt = text;
                }
                if *presets.borrow() != profile.prompt_presets {
                    profile.prompt_presets = presets.borrow().clone();
                    s.prompt_presets = profile.prompt_presets.clone();
                }
                s.report_prompt = report_prompt.get_buffer().text();
            },
        )
    }

    pub(super) fn project_access(
        &self,
        page: &WidgetBox,
        dialog: &Prompt,
    ) -> Result<Rc<RefCell<Vec<PathBuf>>>> {
        let project = self.model.has_open_project();
        label(page, "Grants access to given directories.", false)?;
        let paths = Rc::new(RefCell::new(self.model.saved_tool_directories()));
        let list = list(page)?;
        let index = Rc::new(Cell::new(None));
        let refresh = {
            let (paths, index) = (paths.clone(), index.clone());
            move || {
                let selected = index.clone();
                let labels = paths
                    .borrow()
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>();
                populate(&list, &labels, index.get(), move |i| selected.set(Some(i)))
            }
        };
        refresh()?;
        let toolbar = line(page)?;
        toolbar.set_spacing(8)?;
        let (dest, ask, reload, selected) = (
            paths.clone(),
            dialog.clone(),
            refresh.clone(),
            index.clone(),
        );
        let insert = action_button(&toolbar, "Add directory…", 128, move || {
            let (dest, reload, selected) = (dest.clone(), reload.clone(), selected.clone());
            ask.ask(
                "Directory to allow for this project",
                Some(""),
                "Add",
                move |text| {
                    let p = Path::new(text);
                    if !p.is_absolute() || !p.is_dir() {
                        return Err("Enter an existing absolute directory path".into());
                    }
                    let path = crate::directory_access::normalize(p)?;
                    if !dest.borrow().contains(&path) {
                        selected.set(Some(dest.borrow().len()));
                        dest.borrow_mut().push(path);
                        reload()?;
                    }
                    Ok(())
                },
            );
        })?;
        let dest = paths.clone();
        let remove = action_button(&toolbar, "Remove selected", 140, move || {
            if let Some(i) = index.take() {
                dest.borrow_mut().remove(i);
                let _ = refresh();
            }
        })?;
        for b in [insert, remove] {
            b.widget().set_sensitive(project)?;
        }
        Ok(paths)
    }

    pub(super) fn embedding_options(
        &self,
        page: &WidgetBox,
        dialog: &Prompt,
    ) -> Result<impl Fn() -> Result<settings::ProjectEmbeddingConfig> + use<>> {
        let s = &self.model.settings;
        let pe = &s.project_embeddings;
        let enabled = tick(
            page,
            "Enable Project Embeddings (separate from Documents / ChromaDB)",
            pe.enabled,
        )?;
        let hybrid = tick(
            page,
            "Hybrid retrieval (exact + BM25 + semantic via Reciprocal Rank Fusion)",
            pe.hybrid_search,
        )?;
        let debug = tick(
            page,
            "Include retrieval debug details in tool results",
            pe.show_debug,
        )?;
        let grid = column();
        grid.widget().set_margins(margins(0, 0, 8, 10))?;
        add(page, grid.clone(), false)?;
        let field = |title| field_row(&grid, title, 230);
        let model_row = field("Embedding model:")?;
        let combo = WidgetBox::new(BoxOrientation::Horizontal, 0);
        panel::frame(&combo.widget(), panel::Frame::Choice)?;
        combo.widget().set_size_request(-1, 34)?;
        let model = self.entry(&combo, &pe.model)?;
        model.widget().set_name(Some("prefEntry"))?;
        model.widget().set_margins(margins(5, 0, 2, 2))?;
        add(&model_row, combo.clone(), true)?;
        let choices = Rc::new(RefCell::new(Vec::<String>::new()));
        let (items, values, target) = (choices.clone(), choices.clone(), model.clone());
        let arrow = Button::new("");
        bind_menu(
            &self.runtime,
            &arrow,
            move || items.borrow().clone(),
            move |i| {
                if let Some(name) = values.borrow().get(i) {
                    let _ = target.set_text(name);
                }
            },
        )?;
        arrow.widget().set_name(Some("comboArrow"))?;
        arrow.widget().set_size_request(34, 34)?;
        arrow.widget().connect_draw(|d| {
            let a = d.widget.allocation();
            if let Ok(rect) = PixelRect::new(a.x.into(), a.y.into(), 1, a.height.max(0) as u32) {
                let _ = d.context.fill(rect, Pixel::new(199, 199, 199, 255));
            }
            false
        })?;
        add(&combo, arrow, false)?;
        let url = self.input(
            &field("Custom URL (blank = Unsloth Studio):")?,
            &pe.custom_url,
            -1,
        )?;
        let key = self.input(
            &field("Custom API key (blank = inherit):")?,
            &pe.custom_api_key,
            -1,
        )?;
        key.set_visibility(false);
        let max = self.input(&field("Max results:")?, &pe.max_results.to_string(), 72)?;
        let min = self.input(
            &field("Min cosine (semantic-only):")?,
            &format!("{:.2}", pe.min_cosine),
            72,
        )?;
        let actions = line(page)?;
        let status = label(page, "", false)?;
        status.set_ellipsize(tk::TextEllipsizeMode::End)?;
        status.set_width_chars(1)?;
        let settings = s.clone();
        let connection = {
            let (key, url, model, enabled, hybrid) = (
                key.clone(),
                url.clone(),
                model.clone(),
                enabled.clone(),
                hybrid.clone(),
            );
            move || {
                let mut s = settings.clone();
                let pe = &mut s.project_embeddings;
                pe.model = model.editable().text();
                pe.custom_url = url.editable().text();
                pe.custom_api_key = key.editable().text();
                pe.enabled = enabled.is_active();
                pe.hybrid_search = hybrid.is_active();
                s
            }
        };
        let (runtime, info, target, config) = (
            self.runtime.clone(),
            status.clone(),
            model.clone(),
            connection.clone(),
        );
        action_button(&model_row, "Refresh models", 130, move || {
            let s = config();
            let url = s.effective_project_embedding_url();
            let key = s.effective_project_embedding_key();
            let _ = info.set_text("Discovering embedding models…");
            let (choices, target) = (choices.clone(), target.clone());
            background_task(
                &runtime,
                &info,
                move || embeddings::discover_embedding_models(&url, &key),
                move |list| {
                    if target.editable().text().is_empty()
                        && let Some(first) = list.first()
                    {
                        let _ = target.set_text(first);
                    }
                    let msg = format!("Found {} embedding model(s).", list.len());
                    choices.replace(list);
                    msg
                },
            );
        })?;
        let project = s.active_project_key();
        let (runtime, info, pk, tx) = (
            self.runtime.clone(),
            status.clone(),
            project.clone(),
            self.tx.clone(),
        );
        action_button(&actions, "Build / update index", 156, move || {
            let s = connection();
            let _ = info.set_text("Building project embeddings…");
            let (sender, receiver) = mpsc::channel();
            let _ = tx.send(Box::new(move |ui| {
                let _ = sender.send(ui.model.graph_snapshot());
                Ok(())
            }));
            let pk = pk.clone();
            background_task(
                &runtime,
                &info,
                move || {
                    let snapshot = receiver.recv().map_err(|e| e.to_string())?;
                    embeddings::build_or_update_project_embeddings(&pk, &snapshot, &s)
                },
                |stats| {
                    format!(
                        "Indexed {} chunks ({} reused, {} newly embedded) with {}",
                        stats.total_chunks, stats.reused_chunks, stats.embedded_chunks, stats.model
                    )
                },
            );
        })?;
        for (title, all) in [
            ("Clear current project", false),
            ("Clear all project caches", true),
        ] {
            let (info, pk, ask) = (status.clone(), project.clone(), dialog.clone());
            action_button(&actions, title, if all { 171 } else { 161 }, move || {
                let (info, pk) = (info.clone(), pk.clone());
                ask.ask(
                    if all {
                        "Clear all project embedding caches?"
                    } else {
                        "Clear this project's embedding cache?"
                    },
                    None,
                    "Clear",
                    move |_| {
                        let count = if all {
                            embeddings::clear_all_project_caches()?
                        } else {
                            usize::from(embeddings::clear_project_cache(&pk)?)
                        };
                        info.set_text(format!("Cleared {count} embedding cache file(s)."))?;
                        Ok(())
                    },
                );
            })?;
        }
        let initial = pe.min_cosine;
        Ok(move || {
            let cosine = min.get_text()?;
            Ok(settings::ProjectEmbeddingConfig {
                enabled: enabled.is_active(),
                hybrid_search: hybrid.is_active(),
                show_debug: debug.is_active(),
                model: model.get_text()?.trim().into(),
                custom_url: url.get_text()?.trim().into(),
                custom_api_key: key.get_text()?,
                max_results: max
                    .get_text()?
                    .parse()
                    .map_err(|_| "Check max results in Project embeddings")?,
                min_cosine: if cosine == format!("{initial:.2}") {
                    initial
                } else {
                    cosine
                        .parse()
                        .map_err(|_| "Check min cosine in Project embeddings")?
                },
            })
        })
    }
}

fn background_task<T: Send + 'static>(
    runtime: &ApplicationRuntime,
    label: &Label,
    work: impl FnOnce() -> std::result::Result<T, String> + Send + 'static,
    done: impl Fn(T) -> String + 'static,
) {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(work());
    });
    let status = label.clone();
    let _ = runtime.main_loop().timeout_add(100, move || {
        if status.widget().is_destroyed() {
            return false;
        }
        let message = match rx.try_recv() {
            Ok(Ok(result)) => done(result),
            Ok(Err(e)) => e,
            Err(mpsc::TryRecvError::Empty) => return true,
            Err(_) => "Embedding task stopped".into(),
        };
        let _ = status.set_text(message);
        false
    });
}
