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
use tk::{
    gdk_window::GdkGravity,
    geometry::PixelRect,
    menu::{Menu, MenuEnvironment, MenuItem},
    surface::RgbaPixel as Pixel,
    widget_layout::WidgetMargins,
};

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
    label(&title, &format!("{name}  "), false)?;
    add(&cap, title, false)?;
    let content = WidgetBox::new(BoxOrientation::Vertical, 6);
    content.widget().set_margins(WidgetMargins {
        left: 7,
        right: 7,
        bottom: 7,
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

fn notebook(root: &WidgetBox, pages: &[WidgetBox; 7], lang: UiLanguage, surface: Pixel) -> Result {
    let frame = WidgetBox::new(BoxOrientation::Vertical, 0);
    background(&frame, Pixel::new(199, 199, 199, 255))?;
    add(root, frame.clone(), true)?;
    let nav = WidgetBox::new(BoxOrientation::Horizontal, 0);
    nav.widget().set_margins(margins(1, 1, 1, 1))?;
    let spacer = row();
    spacer.widget().set_size_request(4, -1)?;
    add(&nav, spacer, false)?;
    background(&nav, Pixel::new(245, 245, 245, 255))?;
    add(&frame, nav.clone(), false)?;
    let names = [
        "prefs.general",
        "prefs.syntax",
        "prefs.system_prompt",
        "prefs.report_prompt",
        "prefs.permissions",
        "Project access",
        "prefs.embeddings",
    ];
    let buttons = names.map(|k| {
        Button::new(if k == "Project access" {
            k
        } else {
            tr(lang, k)
        })
    });
    for (i, b) in buttons.iter().enumerate() {
        b.widget().set_size_request(
            if lang == UiLanguage::English {
                [133, 141, 134, 124, 110, 117, 155][i]
            } else {
                -1
            },
            36,
        )?;
        if let Some(caption) = b.caption_label() {
            caption.set_ellipsize(tk::TextEllipsizeMode::End)?;
            caption.set_max_width_chars(23)?;
        }
        b.widget()
            .set_name(Some(if i == 0 { "currentPrefTab" } else { "prefTab" }))?;
        b.widget().connect_draw(|d| {
            if d.widget.name().as_deref() == Some("currentPrefTab") {
                let a = d.widget.allocation();
                if let Ok(r) = PixelRect::new(
                    (a.x + 4).into(),
                    (a.y + a.height - 2).into(),
                    (a.width - 8).max(0) as u32,
                    3,
                ) {
                    let _ = d.context.fill(r, Pixel::new(233, 84, 32, 255));
                }
            }
            false
        })?;
        let tabs = buttons.each_ref().map(|b| b.widget().downgrade());
        let pages = pages.each_ref().map(|p| p.widget().downgrade());
        b.connect_clicked(move |_| {
            for (j, tab) in tabs.iter().enumerate() {
                if let Some(tab) = tab.upgrade() {
                    let target = if j == i { "currentPrefTab" } else { "prefTab" };
                    if tab.name().as_deref() != Some(target) {
                        let _ = tab.set_name(Some(target));
                    }
                }
                if let Some(page) = pages[j].upgrade() {
                    let show = i == j;
                    if page.is_visible() != show {
                        let _ = page.set_visible(show);
                    }
                }
            }
        })?;
        add(&nav, b.clone(), false)?;
    }
    let body = column();
    body.widget().set_margins(margins(1, 1, 0, 1))?;
    background(&body, surface)?;
    add(&frame, body.clone(), true)?;
    for (i, page) in pages.iter().enumerate() {
        let gap = if i < 2 { 8 } else { 10 };
        page.widget().set_margins(margins(gap, gap, gap, gap))?;
        page.set_spacing(gap)?;
        add(&body, page.clone(), true)?;
    }
    Ok(())
}

impl Ui {
    fn criteria(
        &self,
        parent: &WidgetBox,
        initial: Vec<ValidationCriterion>,
    ) -> Result<Rc<RefCell<Vec<ValidationCriterion>>>> {
        let list = WidgetBox::new(
            BoxOrientation::Vertical,
            if self
                .window
                .get_screen()
                .is_some_and(|s| s.get_height() < 890.)
            {
                0
            } else {
                5
            },
        );
        pad(&list, 3)?;
        let viewport = tk::ScrolledWindow::new()?;
        viewport.set_child(Some(OwnedWidget::new(list.clone())))?;
        framed(parent, viewport)?;
        let data = Rc::new(RefCell::new(initial));
        let selection = Rc::new(Cell::new(None));
        let refresh = {
            let (data, selection) = (data.clone(), selection.clone());
            move || -> Result {
                editor::clear(&list)?;
                let rows = Rc::new(RefCell::new(Vec::new()));
                for (i, c) in data.borrow().iter().enumerate() {
                    let r = WidgetBox::new(BoxOrientation::Horizontal, 3);
                    add(&list, r.clone(), false)?;
                    let check = tick(&r, "", c.enabled)?;
                    check.widget().set_size_request(17, 20)?;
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
            .is_some_and(|s| s.get_height() < 854.)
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
        let b = self.picker(items, items[index], move |i| {
            value.set(i);
            change(i);
        })?;
        add(parent, b, true)?;
        Ok(selected)
    }
    fn picker(
        &self,
        items: &[&str],
        title: &str,
        change: impl Fn(usize) + 'static,
    ) -> Result<Button> {
        let options = items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let b = menu_button(&self.runtime, title, move || options.clone(), change)?;
        b.widget().set_size_request(80, self.field_height())?;
        Ok(b)
    }
    pub(in crate::interface::hex) fn settings(&mut self) -> Result {
        let s = self.model.settings.clone();
        let lang = s.ui_language;
        let height = (self
            .window
            .get_screen()
            .map_or(800, |s| s.get_height() as i32)
            - 54)
            .clamp(680, 850);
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
        let compact = height < 800;
        root.widget().set_margins(margins(13, 13, 8, 10))?;
        if self.surface.red > 200 {
            w.widget().set_name(Some("prefWindow"))?;
        }
        if compact {
            root.set_spacing(4)?;
        }
        let pages = std::array::from_fn(|_| column());
        notebook(&root, &pages, lang, self.surface)?;
        let [general, syntax, system, report, perm, access, emb] = &pages;
        general.set_spacing(if compact { 3 } else { 8 })?;
        let top = line(general)?;
        top.set_homogeneous(true)?;
        top.set_spacing(8)?;
        let field = |group: &WidgetBox, title: &str| -> Result<WidgetBox> {
            let r = line(group)?;
            label(&r, title, false)?
                .widget()
                .set_size_request(125, 28)?;
            Ok(r)
        };
        let indent = group(self.surface, &top, "Indentation Behavior", true)?;
        let spaces = tk::radio_button::RadioButton::new(" Use Spaces");
        let tabs = tk::radio_button::RadioButton::new(" Use Tabs");
        let off = tk::radio_button::RadioButton::new(" Disable Smart Indent");
        tabs.join_group(Some(&spaces))?;
        off.join_group(Some(&spaces))?;
        for b in [&spaces, &tabs, &off] {
            b.button().set_xalign(0.)?;
            b.widget().set_name(Some("indentRadio"))?;
            panel::frame(&b.widget(), panel::Frame::Radio)?;
        }
        indent.set_spacing(if compact { 3 } else { 10 })?;
        add(&indent, spaces.clone(), false)?;
        let count = field_row(&indent, "     Number of spaces:", 135)?;
        let n = if let IndentMode::Spaces(n) = s.smart_indent {
            n
        } else {
            4
        };
        let spaces_count = self.input(&count, &n.to_string(), 64)?;
        add(&indent, tabs.clone(), false)?;
        add(&indent, off.clone(), false)?;
        match s.smart_indent {
            IndentMode::Spaces(_) => spaces.set_active(true)?,
            IndentMode::Tabs => tabs.set_active(true)?,
            IndentMode::Disabled => off.set_active(true)?,
        }
        let display = group(
            self.surface,
            &top,
            "Appearance, language, and display",
            true,
        )?;
        let appearance = self.select(
            &field(&display, "UI appearance:")?,
            &UiAppearance::ALL.map(|a| a.label()),
            s.appearance.index(),
            |_| {},
        )?;
        let language = self.select(
            &field(&display, "Interface language:")?,
            &UiLanguage::ALL.map(|l| l.label()),
            lang.index(),
            |_| {},
        )?;
        let lines = tick(&display, "Show line numbers", s.show_line_numbers)?;
        let recents = field_row(&display, "Max recent files:", 102)?;
        let recent = self.input(&recents, &s.max_recent_files.to_string(), 64)?;
        label(&recents, "0 = Off", false)?;
        let ai = group(self.surface, general, "Local AI and session", false)?;
        if compact {
            display.set_spacing(3)?;
            ai.set_spacing(3)?;
        }
        // Each pair shares the same label and input columns. The shorter
        // numeric controls share a three-column grid across both rows.
        let grid = || -> Result<WidgetBox> {
            let r = line(&ai)?;
            r.set_spacing(24)?;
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
        let providers = grid()?;
        let provider = cell(&providers, "AI provider:")?;
        let model = self.input(
            &cell(&providers, "Model:")?,
            s.active_model_key().unwrap_or(""),
            -1,
        )?;
        let server = self.input(
            &field_row(&ai, "Server URL:", label_width)?,
            s.active_ai_url(),
            -1,
        )?;
        let api = field_row(&ai, "API key:", label_width)?;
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
            &cell(&params, "Lines per file read:")?,
            &s.read_file_max_lines.to_string(),
            -1,
        )?;
        let temp = self.input(
            &cell(&params, "Temperature:")?,
            &format!("{:.2}", s.ai_temperature),
            -1,
        )?;
        let delay = self.input(
            &cell(&params, "Action bar delay (s):")?,
            &(s.selection_toolbar_delay_ms as f64 / 1000.).to_string(),
            -1,
        )?;
        let options = grid()?;
        let save = self.select(
            &cell(&options, "AI edits:")?,
            &SaveMode::LABELS,
            s.ai_save_mode as usize,
            |_| {},
        )?;
        let right = row();
        add(&options, right.clone(), true)?;
        let reasoning = cell(&right, "Thinking effort:")?;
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
            .filter(|m| m.qwen4)
            .map(|m| m.id.clone())
            .collect::<Vec<_>>();
        let model_text = model.downgrade();
        let show_effort = move || {
            let Some(input) = model_text.upgrade() else {
                return;
            };
            let id = input.editable().text();
            let _ = reasoning
                .widget()
                .set_visible(settings::is_qwen4(&id) || aliases.iter().any(|alias| alias == &id));
        };
        let update = show_effort.clone();
        model.connect_property_notify(move |e| {
            if e.property == tk::entry::EntryProperty::Text {
                update()
            }
        });
        let strata = grid()?;
        let (a, b, c) = settings::strata_dry(&s.strata_sampling);
        let strength = self.input(&cell(&strata, "DRY strength:")?, &a.to_string(), -1)?;
        let growth = self.input(&cell(&strata, "Growth:")?, &b.to_string(), -1)?;
        let free = self.input(&cell(&strata, "Free tokens:")?, &c.to_string(), -1)?;
        strata.widget().set_tooltip_text(Some(
            "Strata repetition penalty. Set strength to 0 to turn it off.",
        ))?;
        strata.widget().set_no_show_all(true)?;
        strata
            .widget()
            .set_visible(s.ai_provider == AiProvider::Strata)?;
        let selected = {
            let (server, key, model) = (server.clone(), key.clone(), model.clone());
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
                    let _ = model.set_text(active.active_model_key().unwrap_or(""));
                },
            )?
        };
        let compact_row = line(&ai)?;
        compact_row.set_spacing(10)?;
        let auto_compact = tick(&compact_row, "Auto-compact conversation", s.auto_compact)?;
        label(&compact_row, "Every (k tokens):", false)?;
        let compact_k = self.input(&compact_row, &s.compact_every_k_tokens.to_string(), 58)?;
        label(&compact_row, "Keep turns:", false)?;
        let compact_keep = self.input(&compact_row, &s.compact_keep_recent_turns.to_string(), 46)?;
        compact_row.widget().set_tooltip_text(Some(
            "Automatically summarizes older conversation turns every N thousand tokens into a structured state ledger while keeping recent turns verbatim.",
        ))?;
        let session = line(&ai)?;
        session.set_spacing(20)?;
        let reopen = tick(&session, "Reopen previous session", s.reopen_session)?;
        let recover = tick(&session, "Recovery snapshots", s.autosave_recovery)?;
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
        let dialog = Prompt::new(&w, self);
        let theme_editor = self.syntax_options(syntax, &dialog)?;
        let prompts = self.prompt_pages(system, report, &dialog)?;
        let permissions = pages::permissions(perm, &s)?;
        let dirs = self.project_access(access, &w)?;
        let saved = self.model.saved_tool_directories();
        let project_key = self.model.directory_permission_key();
        let embeddings = self.embedding_options(emb, &dialog)?;
        for page in &pages[1..] {
            page.widget().show_all()?;
            page.widget().set_no_show_all(true)?;
            page.widget().hide()?;
        }
        show_effort();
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
            let id = model.get_text()?.trim().to_owned();
            edited.set_active_model_key((!id.is_empty()).then_some(id));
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
            edited.selection_toolbar_delay_ms = (secs * 1000.).round().clamp(250., 10000.) as u64;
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
    fn apply_settings(&mut self, s: Settings, theme_changed: bool) -> Result {
        let restart = s.appearance != self.model.settings.appearance
            || s.ui_language != self.model.settings.ui_language;
        let changed_provider = s.ai_provider != self.model.settings.ai_provider
            || s.active_ai_url() != self.model.settings.active_ai_url()
            || s.active_ai_api_key() != self.model.settings.active_ai_api_key();
        if changed_provider {
            self.models.clear();
        }
        self.indent.replace(s.smart_indent.clone());
        self.model.settings = s;
        self.model.save_settings()?;
        if theme_changed {
            self.refresh_theme()?;
        }
        self.autoscroll.set_active(self.model.settings.autoscroll)?;
        self.caret = None;
        self.gutter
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
