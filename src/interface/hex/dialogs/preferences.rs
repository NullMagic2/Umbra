mod controls;
mod pages;
mod syntax;
use super::*;
use crate::validation::{ValidationCriterion, ValidationSeverity};
use crate::{
    i18n::{UiLanguage, tr},
    settings::{AiProvider, IndentMode, SaveMode, ThinkingEffort, UiAppearance},
};
use controls::*;
use std::cell::RefCell;
use tk::{geometry::PixelRect, surface::RgbaPixel as Pixel, widget_layout::WidgetMargins};

fn line(parent: &WidgetBox) -> Result<WidgetBox> {
    let r = row();
    add(parent, r.clone(), false)?;
    Ok(r)
}
fn group(surface: Pixel, parent: &WidgetBox, name: &str, expand: bool) -> Result<WidgetBox> {
    let outer = WidgetBox::new(BoxOrientation::Vertical, 6);
    outer.widget().connect_draw(move |d| {
        let a = d.widget.allocation();
        let (x, y, w, h) = (a.x, a.y + 9, a.width, a.height - 9);
        if w > 2 && h > 2 {
            for (offset, color) in [(0, Pixel::new(199, 199, 199, 255)), (1, surface)] {
                if let Ok(rect) = PixelRect::new(
                    (x + offset).into(),
                    (y + offset).into(),
                    (w - 2 * offset) as u32,
                    (h - 2 * offset) as u32,
                ) {
                    let _ = d.context.fill(rect, color);
                }
            }
        }
        false
    })?;
    let cap = line(&outer)?;
    let title = row();
    background(&title, surface)?;
    title.widget().set_margin_left(8)?;
    label(&title, name, false)?.widget().set_margins(margins(5, 5, 0, 0))?;
    add(&cap, title, false)?;
    let content = WidgetBox::new(BoxOrientation::Vertical, 6);
    content.widget().set_margins(WidgetMargins {
        left: 12,
        right: 12,
        bottom: 9,
        top: 0,
    })?;
    add(&outer, content.clone(), true)?;
    add(parent, outer, expand)?;
    Ok(content)
}

fn tick(parent: &WidgetBox, title: &str, on: bool) -> Result<CheckButton> {
    let c = check(parent, &format!(" {title}"), on)?;
    c.widget().set_name(Some("tick"))?;
    c.widget().set_size_request(-1, 21)?;
    panel::frame(&c.widget(), panel::Frame::Check)?;
    Ok(c)
}

fn command(parent: &WidgetBox, title: &str, f: impl Fn() + 'static) -> Result {
    action_button(parent, title, 85, f)?;
    Ok(())
}

fn notebook(root: &WidgetBox, pages: &[(&WidgetBox, &str)]) -> Result {
    let book = tk::notebook::Notebook::new();
    book.set_scrollable(true)?;
    for &(page, title) in pages {
        let tab = Label::new(title);
        tab.widget().set_margins(margins(8, 8, 6, 6))?;
        tab.widget().show()?;
        page.widget().set_margins(margins(8, 8, 8, 8))?;
        page.widget().show()?;
        book.append_page(&OwnedWidget::new(page.clone()), &OwnedWidget::new(tab))?;
    }
    add(root, book, true)
}

impl Ui {
    fn criteria(
        &self,
        parent: &WidgetBox,
        initial: Vec<ValidationCriterion>,
    ) -> Result<Rc<RefCell<Vec<ValidationCriterion>>>> {
        const ROW_HEIGHT: i32 = 26;
        let list = WidgetBox::new(BoxOrientation::Vertical, 0);
        background(&list, Pixel::new(255, 255, 255, 255))?;
        let viewport = scrolled(list.clone())?;
        // Keep all five default criteria visible, even with Strata's extra row.
        viewport.set_min_content_height(5 * ROW_HEIGHT)?;
        framed(parent, viewport)?;
        let data = Rc::new(RefCell::new(initial));
        let selection = Rc::new(Cell::new(None));
        let refresh = {
            let (data, selection) = (data.clone(), selection.clone());
            move || -> Result {
                editor::clear(&list)?;
                let rows = Rc::new(RefCell::new(Vec::new()));
                for (i, c) in data.borrow().iter().enumerate() {
                    let r = WidgetBox::new(BoxOrientation::Horizontal, 6);
                    r.widget().set_size_request(-1, ROW_HEIGHT)?;
                    r.widget().set_margin_left(5)?;
                    add(&list, r.clone(), false)?;
                    let check = tick(&r, "", c.enabled)?;
                    check.widget().set_size_request(18, ROW_HEIGHT)?;
                    check.widget().set_name(Some("criterion"))?;
                    let criteria = data.clone();
                    let weak = check.downgrade();
                    check.connect_toggled(move |_| {
                        if let Some(b) = weak.upgrade() {
                            criteria.borrow_mut()[i].enabled = b.is_active();
                        }
                    })?;
                    let text = format!("[{}] {} — {}", c.severity.label(), c.name, c.description);
                    let option = Button::new(editor::short(&text, 124));
                    option.set_xalign(0.)?;
                    option.widget().set_tooltip_text(Some(&text))?;
                    option
                        .widget()
                        .set_name(Some(if selection.get() == Some(i) {
                            "criterionSelected"
                        } else {
                            "criterionRow"
                        }))?;
                    rows.borrow_mut().push(option.downgrade());
                    let (selection, rows) = (selection.clone(), rows.clone());
                    option.connect_clicked(move |_| {
                        selection.set(Some(i));
                        for (j, button) in rows.borrow().iter().enumerate() {
                            if let Some(b) = button.upgrade() {
                                let _ = b.widget().set_name(Some(if j == i {
                                    "criterionSelected"
                                } else {
                                    "criterionRow"
                                }));
                            }
                        }
                    })?;
                    add(&r, option, true)?;
                }
                Ok(())
            }
        };
        refresh()?;
        let actions = line(parent)?;
        let new_row = row();
        add(parent, new_row.clone(), false)?;
        new_row.widget().set_no_show_all(true)?;
        new_row.widget().hide()?;
        let name = self.input(&new_row, "", 200)?;
        name.set_placeholder_text(Some("Criterion title"))?;
        let details = self.input(&new_row, "", -1)?;
        details.set_placeholder_text(Some("What should the validator check?"))?;
        let (a, n) = (actions.downgrade(), new_row.downgrade());
        let adding = move |active: bool| {
            if let (Some(a), Some(n)) = (a.upgrade(), n.upgrade()) {
                let _ = a.widget().set_visible(!active);
                let _ = n.widget().set_visible(active);
            }
        };
        let open = adding.clone();
        command(&actions, "Add criterion…", move || open(true))?;
        let cancel = adding.clone();
        command(&new_row, "Cancel", move || cancel(false))?;
        let change = refresh.clone();
        let edit = {
            let (data, selection) = (data.clone(), selection.clone());
            move |action: fn(&mut Vec<ValidationCriterion>, usize)| {
                if let Some(i) = selection.take() {
                    action(&mut data.borrow_mut(), i);
                    if let Err(e) = change() {
                        eprintln!("{e}");
                    }
                }
            }
        };
        let toggle = edit.clone();
        command(&actions, "Warning / Error", move || {
            toggle(|items, i| {
                items[i].severity = match items[i].severity {
                    ValidationSeverity::Error => ValidationSeverity::Warning,
                    ValidationSeverity::Warning => ValidationSeverity::Error,
                };
            })
        })?;
        command(&actions, "Remove", move || {
            edit(|items, i| {
                items.remove(i);
            })
        })?;
        let reset = refresh.clone();
        let defaults = data.clone();
        let selected = selection.clone();
        command(&actions, "Reset defaults", move || {
            selected.set(None);
            defaults.replace(crate::validation::default_validation_criteria());
            if let Err(e) = reset() {
                eprintln!("{e}");
            }
        })?;
        let items = data.clone();
        command(&new_row, "Add", move || {
            let title = name.get_text().unwrap_or_default().trim().to_owned();
            if title.is_empty() {
                return;
            }
            let description = details.get_text().unwrap_or_default();
            let mut draft = items.borrow_mut();
            selection.set(Some(draft.len()));
            draft.push(ValidationCriterion {
                id: title.to_ascii_lowercase().replace(' ', "_"),
                description: if description.trim().is_empty() {
                    title.clone()
                } else {
                    description
                },
                name: title,
                ..Default::default()
            });
            drop(draft);
            if let Err(e) = refresh() {
                eprintln!("{e}");
            }
            let _ = name.set_text("");
            let _ = details.set_text("");
            adding(false);
        })?;
        Ok(data)
    }

    fn field_height(&self) -> i32 {
        if self
            .window
            .get_screen()
            .is_some_and(|s| s.get_height() < 974.)
        {
            28
        } else {
            34
        }
    }
    fn input(&self, parent: &WidgetBox, value: &str, width: i32) -> Result<Entry> {
        let box_ = row();
        box_.widget().set_size_request(width, self.field_height())?;
        panel::frame(&box_.widget(), panel::Frame::Button)?;
        let entry = self.entry(&box_, value)?;
        entry.set_width_chars(3);
        entry.widget().set_name(Some("prefEntry"))?;
        entry.widget().set_margins(WidgetMargins {
            left: 5,
            right: 5,
            top: 2,
            bottom: 2,
        })?;
        add(parent, box_, width < 0)?;
        Ok(entry)
    }

    fn select(
        &self,
        parent: &WidgetBox,
        items: &[&str],
        index: usize,
        change: impl Fn(usize) + 'static,
    ) -> Result<Rc<Cell<usize>>> {
        let selected = Rc::new(Cell::new(index));
        let value = selected.clone();
        let b = Selector::new(parent, 80)?;
        b.set(
            &items.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            items[index],
        )?;
        b.changed(move |i| {
            value.set(i);
            change(i);
        });
        Ok(selected)
    }
    pub(in crate::interface::hex) fn settings(&mut self) -> Result {
        let s = self.model.settings.clone();
        let lang = s.ui_language;
        let height = (self
            .window
            .get_screen()
            .map_or(800, |s| s.get_height() as i32)
            - 54)
            .clamp(680, 940);
        let width = if lang == UiLanguage::English {
            1040
        } else {
            1180
        };
        let width = self
            .window
            .get_screen()
            .map_or(width, |s| width.min((s.get_width() as i32 - 24).max(960)));
        let (w, root) = self.dialog_shell(tr(lang, "prefs.title"), width, height)?;
        root.widget().set_name(Some("preferences"))?;
        let compact = height < 920;
        root.widget().set_margins(margins(13, 13, 8, 10))?;
        if self.surface.red > 200 {
            w.window().widget().set_name(Some("prefWindow"))?;
        }
        if compact {
            root.set_spacing(4)?;
        }
        let [general, syntax, system, report, perm, access, emb] = &std::array::from_fn(|_| column());
        // On short displays keep the criteria and their actions on General
        // without nesting another scrolling area above them.
        let ai_page = (height < 846).then(column);
        let mut pages = vec![(general, tr(lang, "prefs.general"))];
        if let Some(page) = &ai_page {
            pages.push((page, tr(lang, "prefs.local_ai")));
        }
        pages.extend([
            (syntax, tr(lang, "prefs.syntax")),
            (system, tr(lang, "prefs.system_prompt")),
            (report, tr(lang, "prefs.report_prompt")),
            (perm, tr(lang, "prefs.permissions")),
            (access, "Project access"),
            (emb, tr(lang, "prefs.embeddings")),
        ]);
        notebook(&root, &pages)?;
        general.set_spacing(if compact { 3 } else { 8 })?;
        let top = line(general)?;
        top.set_homogeneous(true)?;
        top.set_spacing(12)?;
        let field = |group: &WidgetBox, title: &str| -> Result<WidgetBox> {
            let r = line(group)?;
            label(&r, title, false)?
                .widget()
                .set_size_request(137, 28)?;
            Ok(r)
        };
        let indent = group(self.surface, &top, "Indentation", true)?;
        let spaces = tk::radio_button::RadioButton::new(" Use spaces");
        let tabs = tk::radio_button::RadioButton::new(" Use tabs");
        let off = tk::radio_button::RadioButton::new(" Disable smart indent");
        tabs.join_group(Some(&spaces))?;
        off.join_group(Some(&spaces))?;
        for b in [&spaces, &tabs, &off] {
            b.button().set_xalign(0.)?;
            b.widget().set_name(Some("indentRadio"))?;
            panel::frame(&b.widget(), panel::Frame::Radio)?;
        }
        indent.set_spacing(if compact { 3 } else { 6 })?;
        for b in [&spaces, &tabs, &off] {
            b.widget().set_size_request(-1, self.field_height())?;
        }
        let space_row = line(&indent)?;
        add(&space_row, spaces.clone(), false)?;
        let count = field_row(&space_row, "Width", 45)?;
        count.widget().set_margin_left(12)?;
        let n = if let IndentMode::Spaces(n) = s.smart_indent {
            n
        } else {
            4
        };
        let spaces_count = self.input(&count, &n.to_string(), 64)?;
        count.widget().set_sensitive(matches!(s.smart_indent, IndentMode::Spaces(_)))?;
        spaces.connect_toggled(move |change| {
            let _ = count.widget().set_sensitive(change.current);
        })?;
        add(&indent, tabs.clone(), false)?;
        add(&indent, off.clone(), false)?;
        match s.smart_indent {
            IndentMode::Spaces(_) => spaces.set_active(true)?,
            IndentMode::Tabs => tabs.set_active(true)?,
            IndentMode::Disabled => off.set_active(true)?,
        }
        let detect = tick(&indent, "Detect indentation from file", s.detect_indentation)?;
        detect.widget().set_size_request(-1, self.field_height())?;
        detect.widget().set_sensitive(!off.is_active())?;
        let toggle = detect.clone();
        off.connect_toggled(move |change| {
            let _ = toggle.widget().set_sensitive(!change.current);
        })?;
        let display = group(
            self.surface,
            &top,
            "Appearance and display",
            true,
        )?;
        let appearance = self.select(
            &field(&display, "UI appearance")?,
            &UiAppearance::ALL.map(|a| a.label()),
            s.appearance.index(),
            |_| {},
        )?;
        let language = self.select(
            &field(&display, "Interface language")?,
            &UiLanguage::ALL.map(|l| l.label()),
            lang.index(),
            |_| {},
        )?;
        let recents = field_row(&display, "Max recent files", 137)?;
        let recent = self.input(&recents, &s.max_recent_files.to_string(), 64)?;
        label(&recents, "0 disables history", false)?.widget().set_margin_left(6)?;
        let lines = tick(&display, "Show line numbers", s.show_line_numbers)?;
        lines.widget().set_size_request(-1, self.field_height())?;
        let ai = group(
            self.surface,
            ai_page.as_ref().unwrap_or(general),
            "Local AI and session",
            false,
        )?;
        if compact {
            display.set_spacing(3)?;
            ai.set_spacing(3)?;
        }
        // Each pair shares the same label and input columns. The shorter
        // numeric controls share a three-column grid across both rows.
        let grid = || -> Result<WidgetBox> {
            let r = line(&ai)?;
            r.set_spacing(18)?;
            r.set_homogeneous(true)?;
            Ok(r)
        };
        let label_width = 137;
        let cell = |grid: &WidgetBox, title: &str| -> Result<WidgetBox> {
            let cell = row();
            label(&cell, title, false)?
                .widget()
                .set_size_request(label_width, 28)?;
            add(grid, cell.clone(), true)?;
            Ok(cell)
        };
        let provider = field_row(&ai, "AI provider", label_width)?;
        let server = self.input(
            &field_row(&ai, "Server URL", label_width)?,
            s.active_ai_url(),
            -1,
        )?;
        let api = field_row(&ai, "API key", label_width)?;
        let key = self.input(&api, s.active_ai_api_key(), -1)?;
        key.set_visibility(false);
        let reveal = key.clone();
        let show = Button::new("Show");
        let weak = show.downgrade();
        show.connect_clicked(move |_| {
            reveal.set_visibility(!reveal.get_visibility());
            if let Some(b) = weak.upgrade() {
                let _ = b.set_label(if reveal.get_visibility() {
                    "Hide"
                } else {
                    "Show"
                });
            }
        })?;
        let show_button = show.downgrade();
        add(&api, panel::control(show, "compact", 62, None)?, false)?;
        let params = grid()?;
        let limit = self.input(
            &cell(&params, "Lines per file read")?,
            &s.read_file_max_lines.to_string(),
            -1,
        )?;
        let temp = self.input(
            &cell(&params, "Temperature")?,
            &format!("{:.2}", s.ai_temperature),
            -1,
        )?;
        let delay = self.input(
            &cell(&params, "Action bar delay (s)")?,
            &(s.selection_toolbar_delay_ms as f64 / 1000.).to_string(),
            -1,
        )?;
        let options = grid()?;
        let save = self.select(
            &cell(&options, "AI edits")?,
            &SaveMode::LABELS,
            s.ai_save_mode as usize,
            |_| {},
        )?;
        let right = row();
        add(&options, right.clone(), true)?;
        let reasoning = cell(&right, "Thinking effort")?;
        reasoning.widget().set_no_show_all(true)?;
        let effort = self.select(
            &reasoning,
            &["Off", "Low", "High", "Extra high"],
            if !s.ai_enable_thinking {
                0
            } else {
                match s.qwen4_effort {
                    ThinkingEffort::Low => 1,
                    ThinkingEffort::High => 2,
                    ThinkingEffort::XHigh => 3,
                }
            },
            |_| {},
        )?;
        let scroll_cell = row();
        add(&options, scroll_cell.clone(), true)?;
        let scroll = tick(&scroll_cell, "Autoscroll", s.autoscroll)?;
        let aliases = self
            .models
            .iter()
            .filter(|m| m.info.qwen4)
            .map(|m| (m.provider, m.info.id.clone()))
            .collect::<Vec<_>>();
        let show_effort = move |settings: &Settings| {
            let id = settings.active_model_key().unwrap_or_default();
            let _ = reasoning
                .widget()
                .set_visible(settings::is_qwen4(id) || aliases.iter().any(|(p, alias)| *p == settings.ai_provider && alias == id));
        };
        show_effort(&s);
        let strata = grid()?;
        let (a, b, c) = settings::strata_dry(&s.strata_sampling);
        let strength = self.input(&cell(&strata, "DRY strength")?, &a.to_string(), -1)?;
        let growth = self.input(&cell(&strata, "Growth")?, &b.to_string(), -1)?;
        let free = self.input(&cell(&strata, "Free tokens")?, &c.to_string(), -1)?;
        strata.widget().set_tooltip_text(Some(
            "Strata repetition penalty. Set strength to 0 to turn it off.",
        ))?;
        strata.widget().set_no_show_all(true)?;
        strata
            .widget()
            .set_visible(s.ai_provider == AiProvider::Strata)?;
        let selected = {
            let (server, key) = (server.clone(), key.clone());
            let preset = s.clone();
            self.select(
                &provider,
                &AiProvider::ALL.map(|p| p.label()),
                s.ai_provider.index(),
                move |i| {
                    let mut active = preset.clone();
                    active.ai_provider = AiProvider::from_index(i);
                    let _ = strata
                        .widget()
                        .set_visible(active.ai_provider == AiProvider::Strata);
                    let _ = server.set_text(active.active_ai_url());
                    key.set_visibility(false);
                    if let Some(b) = show_button.upgrade() {
                        let _ = b.set_label("Show");
                    }
                    let _ = key.set_text(active.active_ai_api_key());
                    show_effort(&active);
                },
            )?
        };
        let compact_row = grid()?;
        let auto_compact = tick(&compact_row, "Auto-compact conversation", s.auto_compact)?;
        let compact_k = self.input(
            &cell(&compact_row, "Every (k tokens)")?,
            &s.compact_every_k_tokens.to_string(), -1,
        )?;
        let compact_keep = self.input(
            &cell(&compact_row, "Keep turns")?,
            &s.compact_keep_recent_turns.to_string(), -1,
        )?;
        compact_row.widget().set_tooltip_text(Some(
            "Summarize older messages after this many thousand tokens and keep the most recent turns.",
        ))?;
        let session = grid()?;
        let reopen = tick(&session, "Reopen previous session", s.reopen_session)?;
        let recover = tick(&session, "Recovery snapshots", s.autosave_recovery)?;
        add(&session, row(), true)?;
        let review = group(
            self.surface,
            general,
            "Validation criteria (project profile)",
            true,
        )?;
        let profile = s.active_profile();
        if compact {
            review.set_spacing(2)?;
        }
        let criteria = self.criteria(&review, profile.validation_criteria.clone())?;
        let dialog = Prompt::new(&w.window(), self);
        let theme_editor = self.syntax_options(syntax, &dialog)?;
        let prompts = self.prompt_pages(system, report, &dialog)?;
        let permissions = pages::permissions(perm, &s)?;
        let dirs = self.project_access(access, &w.window())?;
        let saved = self.model.saved_tool_directories();
        let project_key = self.model.directory_permission_key();
        let embeddings = self.embedding_options(emb, &dialog)?;

        self.footer(&w, &root, "OK", move || {
            let mut edited = s.clone();
            edited.smart_indent = if tabs.is_active() {
                IndentMode::Tabs
            } else if off.is_active() {
                IndentMode::Disabled
            } else {
                IndentMode::Spaces(
                    spaces_count
                        .get_text()?
                        .parse::<u8>()
                        .map_err(|_| "Enter a valid number of spaces")?
                        .clamp(1, 16),
                )
            };
            edited.detect_indentation = detect.is_active();
            edited.max_recent_files = recent
                .get_text()?
                .parse::<usize>()
                .map_err(|_| "Check the recent files limit")?
                .min(10);
            edited.appearance = UiAppearance::from_index(appearance.get());
            edited.ui_language = UiLanguage::from_index(language.get());

            edited.project_embeddings = embeddings()?;
            let mut updated = profile.clone();
            prompts(&mut edited, &mut updated);
            updated.validation_criteria = criteria.borrow().clone();
            if *dirs.borrow() != saved {
                updated
                    .directory_grants
                    .insert(project_key.clone(), dirs.borrow().clone());
            }
            if updated.validation_criteria != profile.validation_criteria
                || updated.system_prompt != profile.system_prompt
                || updated.prompt_presets != profile.prompt_presets
                || *dirs.borrow() != saved
            {
                edited.save_active_profile(updated);
            }
            edited.ai_provider = AiProvider::ALL[selected.get()];
            edited.set_active_ai_url(server.get_text()?.trim().to_string());
            edited.set_active_ai_api_key(key.get_text()?);
            edited.ai_enable_thinking = effort.get() != 0;
            edited.qwen4_effort = match effort.get() {
                1 => ThinkingEffort::Low,
                3 => ThinkingEffort::XHigh,
                _ => ThinkingEffort::High,
            };
            edited.ai_save_mode = SaveMode::ALL[save.get()];
            if temp.get_text()? != format!("{:.2}", s.ai_temperature) {
                edited.ai_temperature = temp.get_text()?.parse::<f32>()?;
            }
            let secs = delay
                .get_text()?
                .trim()
                .replace(',', ".")
                .parse::<f64>()
                .map_err(|_| "Check the action bar delay")?;
            if !secs.is_finite() {
                return Err("Check the action bar delay".into());
            }
            edited.selection_toolbar_delay_ms = ((secs * 1000.).round() as u64)
                .clamp(crate::settings::MIN_TOOLBAR_DELAY_MS, 10_000);
            if !(0.0..=2.0).contains(&edited.ai_temperature) {
                return Err("Use a temperature from 0 to 2".into());
            }

            edited.read_file_max_lines = limit.get_text()?.parse::<usize>()?.clamp(1, 10000);

            edited.autoscroll = scroll.is_active();
            edited.auto_compact = auto_compact.is_active();
            edited.compact_every_k_tokens = compact_k
                .get_text()?
                .trim()
                .parse::<usize>()
                .map_err(|_| "Enter a compaction interval between 4 and 512 (k tokens)")?
                .clamp(
                    crate::compaction::MIN_COMPACT_EVERY_K_TOKENS,
                    crate::compaction::MAX_COMPACT_EVERY_K_TOKENS,
                );
            edited.compact_keep_recent_turns = compact_keep
                .get_text()?
                .trim()
                .parse::<usize>()
                .map_err(|_| "Enter a number of recent turns to keep (1 to 20)")?
                .clamp(
                    crate::compaction::MIN_COMPACT_KEEP_RECENT_TURNS,
                    crate::compaction::MAX_COMPACT_KEEP_RECENT_TURNS,
                );
            edited.reopen_session = reopen.is_active();
            edited.autosave_recovery = recover.is_active();
            edited.show_line_numbers = lines.is_active();
            settings::set_strata_dry(
                &mut edited.strata_sampling,
                &strength.get_text()?,
                &growth.get_text()?,
                &free.get_text()?,
            );
            edited.tool_permissions = permissions();
            let theme_changed = theme_editor.borrow_mut().apply(&mut edited)?;
            Ok(Box::new(move |ui| ui.apply_settings(edited, theme_changed)))
        })?;
        Ok(())
    }
    fn apply_settings(&mut self, mut s: Settings, theme_changed: bool) -> Result {
        let restart = s.appearance != self.model.settings.appearance
            || s.ui_language != self.model.settings.ui_language;
        let changed_provider = s.ai_provider != self.model.settings.ai_provider
            || AiProvider::ALL.iter().any(|&p| {
                s.ai_url_for(p) != self.model.settings.ai_url_for(p)
                    || s.ai_api_key_for(p) != self.model.settings.ai_api_key_for(p)
            });
        if changed_provider {
            self.models.clear();
        }
        // Model discovery may have completed while preferences were open.
        // The panel owns the selection for each provider.
        let live = &self.model.settings;
        s.unsloth_model = live.unsloth_model.clone();
        s.strata_model = live.strata_model.clone();
        s.llama_cpp_model = live.llama_cpp_model.clone();
        s.model_key = s.active_model_key().map(str::to_owned);
        if s.max_recent_files != live.max_recent_files {
            s.prune_missing_recent_files();
        }
        self.model.settings = s;
        self.update_indent();
        self.refresh_recent()?;
        self.model.save_settings()?;
        if theme_changed {
            self.refresh_theme()?;
        }
        self.autoscroll.set_active(self.model.settings.autoscroll)?;
        self.caret = None;
        self.page
            .gutter
            .widget()
            .set_visible(self.model.settings.show_line_numbers)?;
        self.update_model()?;
        self.line_numbers()?;
        if changed_provider {
            self.refresh_models()?;
        } else if restart {
            self.status("Preferences saved. Restart Umbra to apply display changes.");
        } else {
            self.status("Preferences saved");
        }
        Ok(())
    }
}
