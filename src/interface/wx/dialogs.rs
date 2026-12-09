use super::{
    center_dialog_on_parent, colour_to_hex, make_font, parse_colour, pick_folder, pick_open_file,
    prompt_text, show_error, style_dialog_surface, style_panel_surface, UiPalette,
};
use crate::app::{AppModel, FindOptions};
use crate::boilerplate::{self, BoilerplateSpec};
use crate::embeddings;
use crate::i18n::tr;
use crate::knowledge;
use crate::project::{IgnoreEntry, ProjectEntry, ProjectEntryKind};
use crate::settings::{
    default_editor_font_face, AiProvider, IndentMode, KnowledgeResource, UiAppearance, UiLanguage,
    DEFAULT_AGENT_TOOL_ROUNDS, DEFAULT_SYSTEM_PROMPT,
};
use crate::syntax::{theme_from_config, token_kind_for_python_item, Theme, TokenKind};
use crate::theme_store::{canonical_key_for_language, ThemeChoice, ThemeFile, ThemeItemConfig, ThemeStore};
use crate::validation::ValidationCriterion;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use wxdragon::prelude::*;

pub type ThemePreviewCallback = Rc<dyn Fn(&str, &Theme, &HashMap<String, String>)>;
pub type UiPreviewCallback = Rc<dyn Fn(UiAppearance, UiLanguage)>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FindDialogAction {
    FindNext,
    Replace,
    ReplaceAll,
}

#[derive(Debug, Clone)]
pub struct FindDialogRequest {
    pub action: FindDialogAction,
    pub needle: String,
    pub replacement: String,
    pub options: FindOptions,
}

pub fn confirm_diff(parent: &dyn WxWidget, title: &str, diff: &str) -> bool {
    let dialog = Dialog::builder(parent, title)
        .with_style(DialogStyle::DefaultDialogStyle | DialogStyle::ResizeBorder)
        .with_size(680, 480)
        .build();

    let root = BoxSizer::builder(Orientation::Vertical).build();
    let label = StaticText::builder(&dialog).with_label("Review proposed change:").build();
    let preview = TextCtrl::builder(&dialog)
        .with_style(TextCtrlStyle::MultiLine | TextCtrlStyle::ReadOnly | TextCtrlStyle::DontWrap)
        .with_value(diff)
        .build();
    super::text_undo::attach(&preview);
    if let Some(font) = make_font(default_editor_font_face(), 10, false, false, true) {
        preview.set_font(&font);
    }

    let buttons = BoxSizer::builder(Orientation::Horizontal).build();
    let apply_btn = Button::builder(&dialog).with_id(ID_OK).with_label("Apply").build();
    let reject_btn = Button::builder(&dialog).with_id(ID_CANCEL).with_label("Reject").build();
    buttons.add_stretch_spacer(1);
    buttons.add(&apply_btn, 0, SizerFlag::Right, 8);
    buttons.add(&reject_btn, 0, SizerFlag::AlignCenterVertical, 0);

    let dlg_ok = dialog;
    apply_btn.on_click(move |_| dlg_ok.end_modal(ID_OK));
    let dlg_cancel = dialog;
    reject_btn.on_click(move |_| dlg_cancel.end_modal(ID_CANCEL));

    root.add(&label, 0, SizerFlag::All, 8);
    root.add(&preview, 1, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right, 8);
    root.add_sizer(&buttons, 0, SizerFlag::Expand | SizerFlag::All, 8);
    dialog.set_sizer(root, true);
    center_dialog_on_parent(&dialog, parent);

    let accepted = dialog.show_modal() == ID_OK;
    dialog.destroy();
    accepted
}

pub fn show_boilerplate_dialog(parent: &dyn WxWidget, model: &Arc<Mutex<AppModel>>) -> Option<String> {
    let dialog = Dialog::builder(parent, "Boilerplate Generator")
        .with_style(DialogStyle::DefaultDialogStyle | DialogStyle::ResizeBorder)
        .with_size(520, 320)
        .build();

    let langs = model
        .lock()
        .map(|m| m.settings.boilerplate_languages.clone())
        .unwrap_or_else(|_| boilerplate::languages());
    let last_lang = model.lock().ok().and_then(|m| m.settings.last_boilerplate_lang.clone());
    let initial_sel = last_lang
        .as_deref()
        .and_then(|l| langs.iter().position(|v| v.eq_ignore_ascii_case(l)))
        .unwrap_or(0) as u32;

    let root = BoxSizer::builder(Orientation::Vertical).build();
    let grid = FlexGridSizer::builder(3, 2).with_hgap(8).with_vgap(8).build();
    grid.add_growable_col(1, 1);
    grid.add_growable_row(2, 1);

    let lang_choice = Choice::builder(&dialog).with_choices(langs.clone()).with_selection(Some(initial_sel)).build();
    let name_edit = TextCtrl::builder(&dialog).with_value("app").build();
    super::text_undo::attach(&name_edit);
    let desc_edit = TextCtrl::builder(&dialog).with_style(TextCtrlStyle::MultiLine).build();
    super::text_undo::attach(&desc_edit);

    grid.add(&StaticText::builder(&dialog).with_label("Language:").build(), 0, SizerFlag::AlignCenterVertical, 0);
    grid.add(&lang_choice, 1, SizerFlag::Expand, 0);
    grid.add(&StaticText::builder(&dialog).with_label("Name:").build(), 0, SizerFlag::AlignCenterVertical, 0);
    grid.add(&name_edit, 1, SizerFlag::Expand, 0);
    grid.add(&StaticText::builder(&dialog).with_label("Description:").build(), 0, SizerFlag::Top, 4);
    grid.add(&desc_edit, 1, SizerFlag::Expand, 0);

    let buttons = BoxSizer::builder(Orientation::Horizontal).build();
    let cancel_btn = Button::builder(&dialog).with_id(ID_CANCEL).with_label("Cancel").build();
    let insert_btn = Button::builder(&dialog).with_id(ID_OK).with_label("Insert into document").build();
    buttons.add_stretch_spacer(1);
    buttons.add(&cancel_btn, 0, SizerFlag::Right, 8);
    buttons.add(&insert_btn, 0, SizerFlag::AlignCenterVertical, 0);

    let dlg_ok = dialog;
    insert_btn.on_click(move |_| dlg_ok.end_modal(ID_OK));
    let dlg_cancel = dialog;
    cancel_btn.on_click(move |_| dlg_cancel.end_modal(ID_CANCEL));

    root.add_sizer(&grid, 1, SizerFlag::Expand | SizerFlag::All, 12);
    root.add_sizer(&buttons, 0, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right | SizerFlag::Bottom, 12);
    dialog.set_sizer(root, true);
    center_dialog_on_parent(&dialog, parent);

    let result = if dialog.show_modal() == ID_OK {
        let language = lang_choice.get_string_selection().unwrap_or_else(|| "Rust".into());
        let spec = BoilerplateSpec {
            language: language.clone(),
            name: name_edit.get_value(),
            description: desc_edit.get_value(),
        };
        if let Ok(mut m) = model.lock() {
            m.settings.last_boilerplate_lang = Some(language);
            let _ = m.save_settings();
        }
        Some(boilerplate::generate(&spec))
    } else {
        None
    };

    dialog.destroy();
    result
}

pub fn show_project_dialog(parent: &dyn WxWidget, model: &Arc<Mutex<AppModel>>) -> (bool, bool) {
    let dialog = Dialog::builder(parent, "CodeGraph Project")
        .with_style(DialogStyle::DefaultDialogStyle | DialogStyle::ResizeBorder)
        .with_size(740, 480)
        .build();

    let root = BoxSizer::builder(Orientation::Vertical).build();
    let list = ListBox::builder(&dialog).build();

    let action_row = WrapSizer::builder(Orientation::Horizontal).build();
    let add_folder = Button::builder(&dialog).with_label("Add folder…").build();
    let add_file = Button::builder(&dialog).with_label("Add file…").build();
    let remove_btn = Button::builder(&dialog).with_label("Remove").build();
    let toggle_enabled = Button::builder(&dialog).with_label("Enable / disable").build();
    let toggle_recursive = Button::builder(&dialog).with_label("Toggle recursive").build();
    let recursive_check = CheckBox::builder(&dialog).with_label("New folders recursive").with_value(true).build();
    for btn in [&add_folder, &add_file, &remove_btn, &toggle_enabled, &toggle_recursive] {
        action_row.add(btn, 0, SizerFlag::Right | SizerFlag::Bottom, 6);
    }
    action_row.add(&recursive_check, 0, SizerFlag::AlignCenterVertical | SizerFlag::Left, 6);

    let excludes_label = StaticText::builder(&dialog)
        .with_label("Exclusions (semicolon-separated folder/path fragments):")
        .build();
    let excludes = TextCtrl::builder(&dialog).build();
    super::text_undo::attach(&excludes);
    let status = StaticText::builder(&dialog).with_label("").build();

    let footer = BoxSizer::builder(Orientation::Horizontal).build();
    let reindex_btn = Button::builder(&dialog).with_label("Re-index").build();
    let close_btn = Button::builder(&dialog).with_id(ID_OK).with_label("Close").build();
    footer.add(&status, 1, SizerFlag::AlignCenterVertical | SizerFlag::Right, 8);
    footer.add(&reindex_btn, 0, SizerFlag::Right, 8);
    footer.add(&close_btn, 0, SizerFlag::AlignCenterVertical, 0);

    root.add(&list, 1, SizerFlag::Expand | SizerFlag::All, 10);
    root.add_sizer(&action_row, 0, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right, 10);
    root.add(&excludes_label, 0, SizerFlag::Left | SizerFlag::Right | SizerFlag::Top, 10);
    root.add(&excludes, 0, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right | SizerFlag::Top, 6);
    root.add_sizer(&footer, 0, SizerFlag::Expand | SizerFlag::All, 10);
    dialog.set_sizer(root, true);
    center_dialog_on_parent(&dialog, parent);

    let changed = Rc::new(RefCell::new(false));
    let reindex = Rc::new(RefCell::new(false));

    let refresh_ui = {
        let model = model.clone();
        move || {
            list.clear();
            if let Ok(m) = model.lock() {
                for e in &m.settings.project.entries {
                    let kind = if e.kind == ProjectEntryKind::Folder { "Folder" } else { "File" };
                    let enabled = if e.enabled { "✓" } else { "×" };
                    let suffix = if e.kind == ProjectEntryKind::Folder && e.recursive { " (recursive)" } else { "" };
                    list.append(&format!("{enabled} [{kind}] {}{suffix}", e.path.display()));
                }
                excludes.set_value(&m.settings.project.exclusions.join("; "));
                let st = m.graph_status();
                status.set_label(&format!("Indexed modules: {} | Roots: {}", st.modules, st.roots.len()));
            }
        }
    };
    refresh_ui();

    let save_excludes = {
        let model = model.clone();
        move || {
            let values: Vec<String> = excludes
                .get_value()
                .split(';')
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
                .collect();
            if let Ok(mut m) = model.lock() {
                m.settings.project.exclusions = values;
                let _ = m.save_settings();
            }
        }
    };

    {
        let model = model.clone();
        let refresh = refresh_ui.clone();
        let changed = changed.clone();
        add_folder.on_click(move |_| {
            if let Some(path) = pick_folder(&dialog) {
                if let Ok(mut m) = model.lock() {
                    m.settings.project.entries.push(ProjectEntry {
                        path,
                        kind: ProjectEntryKind::Folder,
                        enabled: true,
                        recursive: recursive_check.is_checked(),
                    });
                    let _ = m.save_settings();
                }
                *changed.borrow_mut() = true;
                refresh();
            }
        });
    }

    {
        let model = model.clone();
        let refresh = refresh_ui.clone();
        let changed = changed.clone();
        add_file.on_click(move |_| {
            if let Some(path) = pick_open_file(&dialog) {
                if let Ok(mut m) = model.lock() {
                    m.settings.project.entries.push(ProjectEntry {
                        path,
                        kind: ProjectEntryKind::File,
                        enabled: true,
                        recursive: false,
                    });
                    let _ = m.save_settings();
                }
                *changed.borrow_mut() = true;
                refresh();
            }
        });
    }

    {
        let model = model.clone();
        let refresh = refresh_ui.clone();
        let changed = changed.clone();
        remove_btn.on_click(move |_| {
            if let Some(index) = list.get_selection() {
                if let Ok(mut m) = model.lock() {
                    let i = index as usize;
                    if i < m.settings.project.entries.len() {
                        m.settings.project.entries.remove(i);
                        let _ = m.save_settings();
                        *changed.borrow_mut() = true;
                    }
                }
                refresh();
            }
        });
    }

    {
        let model = model.clone();
        let refresh = refresh_ui.clone();
        let changed = changed.clone();
        toggle_enabled.on_click(move |_| {
            if let Some(index) = list.get_selection() {
                if let Ok(mut m) = model.lock() {
                    if let Some(e) = m.settings.project.entries.get_mut(index as usize) {
                        e.enabled = !e.enabled;
                        let _ = m.save_settings();
                        *changed.borrow_mut() = true;
                    }
                }
                refresh();
            }
        });
    }

    {
        let model = model.clone();
        let refresh = refresh_ui.clone();
        let changed = changed.clone();
        toggle_recursive.on_click(move |_| {
            if let Some(index) = list.get_selection() {
                if let Ok(mut m) = model.lock() {
                    if let Some(e) = m.settings.project.entries.get_mut(index as usize) {
                        if e.kind == ProjectEntryKind::Folder {
                            e.recursive = !e.recursive;
                            let _ = m.save_settings();
                            *changed.borrow_mut() = true;
                        }
                    }
                }
                refresh();
            }
        });
    }

    {
        let save = save_excludes.clone();
        let changed = changed.clone();
        let reindex = reindex.clone();
        reindex_btn.on_click(move |_| {
            save();
            *changed.borrow_mut() = true;
            *reindex.borrow_mut() = true;
            dialog.end_modal(ID_OK);
        });
    }

    {
        let save = save_excludes.clone();
        close_btn.on_click(move |_| {
            save();
            dialog.end_modal(ID_OK);
        });
    }

    dialog.show_modal();
    save_excludes();
    dialog.destroy();
    (*changed.borrow(), *reindex.borrow())
}

pub fn show_find_replace_dialog(
    parent: &dyn WxWidget,
    initial_selection: &str,
    on_request: Rc<dyn Fn(FindDialogRequest)>,
) {
    let dialog = Dialog::builder(parent, "Find and Replace")
        .with_style(DialogStyle::DefaultDialogStyle | DialogStyle::ResizeBorder)
        .build();

    let root = BoxSizer::builder(Orientation::Vertical).build();
    let grid = FlexGridSizer::builder(3, 2).with_hgap(8).with_vgap(8).build();
    grid.add_growable_col(1, 1);

    let find_edit = TextCtrl::builder(&dialog).with_value(initial_selection).build();
    super::text_undo::attach(&find_edit);
    let replace_edit = TextCtrl::builder(&dialog).build();
    super::text_undo::attach(&replace_edit);
    let regex_edit = TextCtrl::builder(&dialog).build();
    super::text_undo::attach(&regex_edit);

    grid.add(&StaticText::builder(&dialog).with_label("Find:").build(), 0, SizerFlag::AlignCenterVertical, 0);
    grid.add(&find_edit, 1, SizerFlag::Expand, 0);
    grid.add(&StaticText::builder(&dialog).with_label("Replace:").build(), 0, SizerFlag::AlignCenterVertical, 0);
    grid.add(&replace_edit, 1, SizerFlag::Expand, 0);
    grid.add(&StaticText::builder(&dialog).with_label("Regex:").build(), 0, SizerFlag::AlignCenterVertical, 0);
    grid.add(&regex_edit, 1, SizerFlag::Expand, 0);

    let opts = BoxSizer::builder(Orientation::Horizontal).build();
    let match_case = CheckBox::builder(&dialog).with_label("Match Case").build();
    let whole_word = CheckBox::builder(&dialog).with_label("Whole Word").build();
    let wildcard = CheckBox::builder(&dialog).with_label("Wildcards").build();
    opts.add(&match_case, 0, SizerFlag::Right, 12);
    opts.add(&whole_word, 0, SizerFlag::Right, 12);
    opts.add(&wildcard, 0, SizerFlag::AlignCenterVertical, 0);

    let btns = BoxSizer::builder(Orientation::Horizontal).build();
    let find_next = Button::builder(&dialog).with_label("Find next").build();
    let replace_one = Button::builder(&dialog).with_label("Replace").build();
    let replace_all = Button::builder(&dialog).with_label("Replace all").build();
    let close_btn = Button::builder(&dialog).with_id(ID_CANCEL).with_label("Close").build();
    btns.add(&find_next, 0, SizerFlag::Right, 6);
    btns.add(&replace_one, 0, SizerFlag::Right, 6);
    btns.add(&replace_all, 0, SizerFlag::Right, 6);
    btns.add_stretch_spacer(1);
    btns.add(&close_btn, 0, SizerFlag::AlignCenterVertical, 0);

    root.add_sizer(&grid, 0, SizerFlag::Expand | SizerFlag::All, 12);
    root.add_sizer(&opts, 0, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right | SizerFlag::Bottom, 12);
    root.add_stretch_spacer(1);
    root.add_sizer(&btns, 0, SizerFlag::Expand | SizerFlag::All, 12);
    dialog.set_sizer(root, true);
    // Size to the contents (fonts and themes vary), never smaller than what fits.
    dialog.fit();
    let fitted = dialog.get_size();
    dialog.set_min_size(fitted);
    dialog.set_size(Size::new(fitted.width.max(dialog.from_dip_int(520)), fitted.height));
    center_dialog_on_parent(&dialog, parent);

    let updating = Rc::new(RefCell::new(false));
    {
        let updating = updating.clone();
        find_edit.on_text_changed(move |_| {
            if *updating.borrow() || find_edit.get_value().is_empty() { return; }
            *updating.borrow_mut() = true;
            regex_edit.set_value("");
            *updating.borrow_mut() = false;
        });
    }
    {
        let updating = updating.clone();
        regex_edit.on_text_changed(move |_| {
            if *updating.borrow() || regex_edit.get_value().is_empty() { return; }
            *updating.borrow_mut() = true;
            find_edit.set_value("");
            wildcard.set_value(false);
            *updating.borrow_mut() = false;
        });
    }
    {
        let updating = updating.clone();
        wildcard.on_toggled(move |_| {
            if wildcard.is_checked() {
                *updating.borrow_mut() = true;
                regex_edit.set_value("");
                *updating.borrow_mut() = false;
            }
        });
    }

    let make_request = move |action: FindDialogAction| -> Option<FindDialogRequest> {
        let regex_text = regex_edit.get_value();
        let use_wildcard = wildcard.is_checked();
        let (needle, is_regex) = if !regex_text.is_empty() {
            (regex_text, true)
        } else {
            let plain = find_edit.get_value();
            if use_wildcard { (wildcard_to_regex(&plain), true) } else { (plain, false) }
        };
        if needle.is_empty() {
            return None;
        }
        let mut replacement = replace_edit.get_value();
        if is_regex {
            replacement = if use_wildcard {
                replacement.replace('$', "$$")
            } else {
                python_replacement_to_rust(&replacement)
            };
        }
        Some(FindDialogRequest {
            action,
            needle,
            replacement,
            options: FindOptions {
                case_sensitive: match_case.is_checked(),
                regex: is_regex,
                whole_word: whole_word.is_checked(),
            },
        })
    };

    for (button, action) in [
        (find_next, FindDialogAction::FindNext),
        (replace_one, FindDialogAction::Replace),
        (replace_all, FindDialogAction::ReplaceAll),
    ] {
        let on_request = on_request.clone();
        let make = make_request.clone();
        button.on_click(move |_| {
            if let Some(req) = make(action) {
                on_request(req);
            }
        });
    }

    close_btn.on_click(move |_| dialog.end_modal(ID_CANCEL));
    dialog.show_modal();
    dialog.destroy();
}

pub fn open_preferences_window(
    parent: &dyn WxWidget,
    model: &Arc<Mutex<AppModel>>,
    on_live_preview: ThemePreviewCallback,
    on_ui_preview: UiPreviewCallback,
    on_finished: Rc<dyn Fn(bool)>,
) -> Dialog {
    let (detected_lang, initial_settings, project_key) = model
        .lock()
        .map(|m| {
            let lang = m
                .active_document()
                .map(|d| d.language.clone())
                .unwrap_or_else(|| "Plain Text".into());
            let pk = m.settings.active_project_key();
            (lang, m.settings.clone(), pk)
        })
        .unwrap_or_else(|_| ("Plain Text".into(), Default::default(), "default".into()));
    let ui_lang = initial_settings.ui_language;

    let dialog = Dialog::builder(parent, tr(ui_lang, "prefs.title"))
        .with_style(DialogStyle::DefaultDialogStyle | DialogStyle::ResizeBorder)
        .with_size(1040, 760)
        .build();

    let root = BoxSizer::builder(Orientation::Vertical).build();
    let notebook = Notebook::builder(&dialog).build();

    // --- GENERAL SETTINGS TAB ---
    let general_page = Panel::builder(&notebook).build();
    let general_root = BoxSizer::builder(Orientation::Vertical).build();

    let top_row = BoxSizer::builder(Orientation::Horizontal).build();

    let indent_box = StaticBoxSizerBuilder::new_with_label(Orientation::Vertical, &general_page, "Indentation Behavior").build();
    let indent_spaces = RadioButton::builder(&general_page).with_label("Use Spaces").first_in_group().build();
    let spaces_row = BoxSizer::builder(Orientation::Horizontal).build();
    let indent_count = TextCtrl::builder(&general_page).with_size(Size::new(64, -1)).build();
    super::text_undo::attach(&indent_count);
    spaces_row.add_spacer(20);
    spaces_row.add(&StaticText::builder(&general_page).with_label("Number of spaces:").build(), 0, SizerFlag::AlignCenterVertical | SizerFlag::Right, 6);
    spaces_row.add(&indent_count, 0, SizerFlag::AlignCenterVertical, 0);
    let indent_tabs = RadioButton::builder(&general_page).with_label("Use Tabs").build();
    let indent_off = RadioButton::builder(&general_page).with_label("Disable Smart Indent").build();
    indent_box.add(&indent_spaces, 0, SizerFlag::All, 4);
    indent_box.add_sizer(&spaces_row, 0, SizerFlag::Left | SizerFlag::Right | SizerFlag::Bottom, 4);
    indent_box.add(&indent_tabs, 0, SizerFlag::All, 4);
    indent_box.add(&indent_off, 0, SizerFlag::All, 4);

    let display_box = StaticBoxSizerBuilder::new_with_label(Orientation::Vertical, &general_page, "Appearance, language, and display").build();
    let ui_grid = FlexGridSizer::builder(2, 2).with_hgap(8).with_vgap(6).build();
    ui_grid.add_growable_col(1, 1);
    let appearance_choice = Choice::builder(&general_page)
        .with_choices(UiAppearance::ALL.iter().map(|a| a.label().to_owned()).collect())
        .with_selection(Some(initial_settings.appearance.index() as u32))
        .build();
    let ui_lang_choice = Choice::builder(&general_page)
        .with_choices(UiLanguage::ALL.iter().map(|l| l.label().to_owned()).collect())
        .with_selection(Some(initial_settings.ui_language.index() as u32))
        .build();
    ui_grid.add(&StaticText::builder(&general_page).with_label("UI appearance:").build(), 0, SizerFlag::AlignCenterVertical, 0);
    ui_grid.add(&appearance_choice, 1, SizerFlag::Expand, 0);
    ui_grid.add(&StaticText::builder(&general_page).with_label("Interface language:").build(), 0, SizerFlag::AlignCenterVertical, 0);
    ui_grid.add(&ui_lang_choice, 1, SizerFlag::Expand, 0);

    let lines_check = CheckBox::builder(&general_page).with_label("Show line numbers").build();
    let recent_row = BoxSizer::builder(Orientation::Horizontal).build();
    let max_recent = TextCtrl::builder(&general_page).with_size(Size::new(64, -1)).build();
    super::text_undo::attach(&max_recent);
    recent_row.add(&StaticText::builder(&general_page).with_label("Max recent files:").build(), 0, SizerFlag::AlignCenterVertical | SizerFlag::Right, 6);
    recent_row.add(&max_recent, 0, SizerFlag::Right, 6);
    recent_row.add(&StaticText::builder(&general_page).with_label("0 = Off").build(), 0, SizerFlag::AlignCenterVertical, 0);
    display_box.add_sizer(&ui_grid, 0, SizerFlag::Expand | SizerFlag::All, 6);
    display_box.add(&lines_check, 0, SizerFlag::Left | SizerFlag::Right | SizerFlag::Bottom, 6);
    display_box.add_sizer(&recent_row, 0, SizerFlag::Left | SizerFlag::Right | SizerFlag::Bottom, 6);

    top_row.add_sizer(&indent_box, 1, SizerFlag::Expand | SizerFlag::Right, 8);
    top_row.add_sizer(&display_box, 1, SizerFlag::Expand, 0);

    // Live UI appearance & language preview
    {
        let on_ui = on_ui_preview.clone();
        appearance_choice.on_selection_changed(move |_| {
            let app = UiAppearance::from_index(appearance_choice.get_selection().unwrap_or(0) as usize);
            let lang = UiLanguage::from_index(ui_lang_choice.get_selection().unwrap_or(0) as usize);
            on_ui(app, lang);
        });
    }
    {
        let on_ui = on_ui_preview.clone();
        ui_lang_choice.on_selection_changed(move |_| {
            let app = UiAppearance::from_index(appearance_choice.get_selection().unwrap_or(0) as usize);
            let lang = UiLanguage::from_index(ui_lang_choice.get_selection().unwrap_or(0) as usize);
            on_ui(app, lang);
        });
    }

    let ai_box = StaticBoxSizerBuilder::new_with_label(Orientation::Vertical, &general_page, "Local AI and session").build();
    let ai_grid = FlexGridSizer::builder(4, 2).with_hgap(10).with_vgap(6).build();
    ai_grid.add_growable_col(1, 1);

    let provider_choice = Choice::builder(&general_page)
        .with_choices(AiProvider::ALL.iter().map(|p| p.label().to_owned()).collect())
        .with_selection(Some(initial_settings.ai_provider.index() as u32))
        .build();
    let url_label = StaticText::builder(&general_page).with_label("Unsloth Studio URL:").build();
    let url_edit = TextCtrl::builder(&general_page).build();
    super::text_undo::attach(&url_edit);
    let key_label = StaticText::builder(&general_page).with_label("Unsloth API key:").build();
    let key_row = BoxSizer::builder(Orientation::Horizontal).build();
    let key_edit_masked = TextCtrl::builder(&general_page).with_style(TextCtrlStyle::Password).build();
    super::text_undo::attach(&key_edit_masked);
    let key_edit_plain = TextCtrl::builder(&general_page).build();
    super::text_undo::attach(&key_edit_plain);
    key_edit_plain.show(false);
    let key_eye_btn = Button::builder(&general_page)
        .with_label("Show")
        .with_style(ButtonStyle::ExactFit)
        .build();
    key_row.add(&key_edit_masked, 1, SizerFlag::Expand | SizerFlag::Right, 4);
    key_row.add(&key_edit_plain, 1, SizerFlag::Expand | SizerFlag::Right, 4);
    key_row.add(&key_eye_btn, 0, SizerFlag::AlignCenterVertical, 0);
    let ai_hint = StaticText::builder(&general_page).with_label("").build();

    let key_visible = Rc::new(Cell::new(false));
    {
        let key_visible = key_visible.clone();
        key_eye_btn.on_click(move |_| {
            let now_visible = !key_visible.get();
            key_visible.set(now_visible);
            if now_visible {
                key_edit_plain.set_value(&key_edit_masked.get_value());
                key_edit_masked.show(false);
                key_edit_plain.show(true);
                key_eye_btn.set_label("Hide");
            } else {
                key_edit_masked.set_value(&key_edit_plain.get_value());
                key_edit_plain.show(false);
                key_edit_masked.show(true);
                key_eye_btn.set_label("Show");
            }
            general_page.layout();
        });
    }

    let get_key_value = {
        let key_visible = key_visible.clone();
        move || -> String {
            if key_visible.get() {
                key_edit_plain.get_value()
            } else {
                key_edit_masked.get_value()
            }
        }
    };
    let set_key_value = move |val: &str| {
        key_edit_masked.set_value(val);
        key_edit_plain.set_value(val);
    };

    ai_grid.add(&StaticText::builder(&general_page).with_label("AI provider:").build(), 0, SizerFlag::AlignCenterVertical, 0);
    ai_grid.add(&provider_choice, 0, SizerFlag::AlignLeft, 0);
    ai_grid.add(&url_label, 0, SizerFlag::AlignCenterVertical, 0);
    ai_grid.add(&url_edit, 1, SizerFlag::Expand, 0);
    ai_grid.add(&key_label, 0, SizerFlag::AlignCenterVertical, 0);
    ai_grid.add_sizer(&key_row, 1, SizerFlag::Expand, 0);
    ai_grid.add_spacer(1);
    ai_grid.add(&ai_hint, 1, SizerFlag::Expand, 0);

    let params_row = BoxSizer::builder(Orientation::Horizontal).build();
    let rounds_edit = TextCtrl::builder(&general_page).with_size(Size::new(56, -1)).build();
    super::text_undo::attach(&rounds_edit);
    let temp_edit = TextCtrl::builder(&general_page).with_size(Size::new(64, -1)).build();
    super::text_undo::attach(&temp_edit);
    let idle_edit = TextCtrl::builder(&general_page).with_size(Size::new(64, -1)).build();
    super::text_undo::attach(&idle_edit);
    params_row.add(&StaticText::builder(&general_page).with_label("Tool rounds:").build(), 0, SizerFlag::AlignCenterVertical | SizerFlag::Right, 4);
    params_row.add(&rounds_edit, 0, SizerFlag::Right, 12);
    params_row.add(&StaticText::builder(&general_page).with_label("Temperature:").build(), 0, SizerFlag::AlignCenterVertical | SizerFlag::Right, 4);
    params_row.add(&temp_edit, 0, SizerFlag::Right, 12);
    params_row.add(&StaticText::builder(&general_page).with_label("Action bar delay (s):").build(), 0, SizerFlag::AlignCenterVertical | SizerFlag::Right, 4);
    params_row.add(&idle_edit, 0, SizerFlag::AlignCenterVertical, 0);

    // Strata only: Umbra sends these with each request, overriding the server's own DRY values.
    let dry_row = BoxSizer::builder(Orientation::Horizontal).build();
    let dry_strength_edit = TextCtrl::builder(&general_page).with_size(Size::new(56, -1)).build();
    super::text_undo::attach(&dry_strength_edit);
    let dry_growth_edit = TextCtrl::builder(&general_page).with_size(Size::new(56, -1)).build();
    super::text_undo::attach(&dry_growth_edit);
    let dry_free_edit = TextCtrl::builder(&general_page).with_size(Size::new(56, -1)).build();
    super::text_undo::attach(&dry_free_edit);
    dry_row.add(&StaticText::builder(&general_page).with_label("Strata anti-loop (DRY)  strength, 0 = off:").build(), 0, SizerFlag::AlignCenterVertical | SizerFlag::Right, 4);
    dry_row.add(&dry_strength_edit, 0, SizerFlag::Right, 12);
    dry_row.add(&StaticText::builder(&general_page).with_label("Growth:").build(), 0, SizerFlag::AlignCenterVertical | SizerFlag::Right, 4);
    dry_row.add(&dry_growth_edit, 0, SizerFlag::Right, 12);
    dry_row.add(&StaticText::builder(&general_page).with_label("Free tokens:").build(), 0, SizerFlag::AlignCenterVertical | SizerFlag::Right, 4);
    dry_row.add(&dry_free_edit, 0, SizerFlag::AlignCenterVertical, 0);
    let dry_hint = StaticText::builder(&general_page)
        .with_label("Penalty for repeating text already in the conversation: strength x growth^(repeated tokens - free tokens). High strength or few free tokens stops the model from copying paths, numbers and code.")
        .build();
    dry_hint.wrap(620);

    let session_row = BoxSizer::builder(Orientation::Horizontal).build();
    let reopen_check = CheckBox::builder(&general_page).with_label("Reopen previous session").build();
    let recovery_check = CheckBox::builder(&general_page).with_label("Recovery snapshots").build();
    session_row.add(&reopen_check, 0, SizerFlag::Right, 16);
    session_row.add(&recovery_check, 0, SizerFlag::AlignCenterVertical, 0);

    ai_box.add_sizer(&ai_grid, 0, SizerFlag::Expand | SizerFlag::All, 6);
    ai_box.add_sizer(&params_row, 0, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right | SizerFlag::Bottom, 6);
    ai_box.add_sizer(&dry_row, 0, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right | SizerFlag::Bottom, 6);
    ai_box.add(&dry_hint, 0, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right | SizerFlag::Bottom, 6);
    ai_box.add_sizer(&session_row, 0, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right | SizerFlag::Bottom, 6);

    // Validation criteria editor inside General tab
    let val_box = StaticBoxSizerBuilder::new_with_label(Orientation::Vertical, &general_page, "Validation criteria (project profile)").build();
    let val_list = CheckListBox::builder(&general_page).build();
    let val_btns = BoxSizer::builder(Orientation::Horizontal).build();
    let val_add_btn = Button::builder(&general_page).with_label("Add criterion…").build();
    let val_sev_btn = Button::builder(&general_page)
        .with_label(tr(ui_lang, "common.toggle_severity"))
        .build();
    let val_remove_btn = Button::builder(&general_page)
        .with_label(tr(ui_lang, "common.remove"))
        .build();
    let val_reset_btn = Button::builder(&general_page)
        .with_label(tr(ui_lang, "common.reset_defaults"))
        .build();
    val_btns.add(&val_add_btn, 0, SizerFlag::Right, 6);
    val_btns.add(&val_sev_btn, 0, SizerFlag::Right, 6);
    val_btns.add(&val_remove_btn, 0, SizerFlag::Right, 6);
    val_btns.add(&val_reset_btn, 0, SizerFlag::AlignCenterVertical, 0);
    val_box.add(&val_list, 1, SizerFlag::Expand | SizerFlag::All, 6);
    val_box.add_sizer(&val_btns, 0, SizerFlag::Left | SizerFlag::Right | SizerFlag::Bottom, 6);

    let criteria_draft = Rc::new(RefCell::new(
        initial_settings
            .active_profile()
            .validation_criteria,
    ));
    let refresh_criteria_ui = {
        let criteria_draft = criteria_draft.clone();
        move || {
            val_list.clear();
            for (i, c) in criteria_draft.borrow().iter().enumerate() {
                val_list.append(&format!("[{}] {} — {}", c.severity.label(), c.name, c.description));
                val_list.check(i as u32, c.enabled);
            }
        }
    };
    refresh_criteria_ui();
    {
        let criteria_draft = criteria_draft.clone();
        val_list.on_toggled(move |ev| {
            if let Some(i) = ev.get_selection() {
                if let Some(c) = criteria_draft.borrow_mut().get_mut(i as usize) {
                    c.enabled = val_list.is_checked(i);
                }
            }
        });
    }
    {
        let criteria_draft = criteria_draft.clone();
        let refresh = refresh_criteria_ui.clone();
        val_add_btn.on_click(move |_| {
            let Some(title) = prompt_text(&dialog, "Add validation criterion", "Criterion title:", "") else { return };
            let title = title.trim().to_owned();
            if title.is_empty() { return; }
            let desc = prompt_text(&dialog, "Criterion description", "What should the validator check?", &title)
                .unwrap_or_else(|| title.clone());
            let id = title.to_ascii_lowercase().replace(' ', "_");
            criteria_draft.borrow_mut().push(ValidationCriterion {
                id,
                name: title,
                description: desc,
                severity: crate::validation::ValidationSeverity::Warning,
                enabled: true,
            });
            refresh();
        });
    }
    {
        let criteria_draft = criteria_draft.clone();
        let refresh = refresh_criteria_ui.clone();
        val_sev_btn.on_click(move |_| {
            if let Some(i) = val_list.get_selection() {
                let idx = i as usize;
                if let Some(c) = criteria_draft.borrow_mut().get_mut(idx) {
                    c.severity = match c.severity {
                        crate::validation::ValidationSeverity::Warning => {
                            crate::validation::ValidationSeverity::Error
                        }
                        crate::validation::ValidationSeverity::Error => {
                            crate::validation::ValidationSeverity::Warning
                        }
                    };
                }
                refresh();
                val_list.set_selection(i, true);
            }
        });
    }
    {
        let criteria_draft = criteria_draft.clone();
        let refresh = refresh_criteria_ui.clone();
        val_remove_btn.on_click(move |_| {
            if let Some(i) = val_list.get_selection() {
                let idx = i as usize;
                let mut list = criteria_draft.borrow_mut();
                if idx < list.len() {
                    list.remove(idx);
                }
                drop(list);
                refresh();
            }
        });
    }
    {
        let criteria_draft = criteria_draft.clone();
        let refresh = refresh_criteria_ui.clone();
        val_reset_btn.on_click(move |_| {
            *criteria_draft.borrow_mut() = crate::validation::default_validation_criteria();
            refresh();
        });
    }

    general_root.add_sizer(&top_row, 0, SizerFlag::Expand | SizerFlag::All, 8);
    general_root.add_sizer(&ai_box, 0, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right | SizerFlag::Bottom, 8);
    general_root.add_sizer(&val_box, 1, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right | SizerFlag::Bottom, 8);
    general_page.set_sizer(general_root, true);

    // Populate initial general values
    lines_check.set_value(initial_settings.show_line_numbers);
    max_recent.set_value(&initial_settings.max_recent_files.to_string());
    rounds_edit.set_value(&initial_settings.agent_tool_rounds.to_string());
    temp_edit.set_value(&format!("{:.2}", initial_settings.ai_temperature));
    {
        let (strength, growth, free_tokens) = crate::settings::strata_dry(&initial_settings.strata_sampling);
        dry_strength_edit.set_value(&strength.to_string());
        dry_growth_edit.set_value(&growth.to_string());
        dry_free_edit.set_value(&free_tokens.to_string());
    }
    idle_edit.set_value(&format_seconds(initial_settings.selection_toolbar_delay_ms));
    reopen_check.set_value(initial_settings.reopen_session);
    recovery_check.set_value(initial_settings.autosave_recovery);
    match initial_settings.smart_indent {
        IndentMode::Disabled => {
            indent_off.set_value(true);
            indent_count.set_value("4");
            indent_count.enable(false);
        }
        IndentMode::Tabs => {
            indent_tabs.set_value(true);
            indent_count.set_value("4");
            indent_count.enable(false);
        }
        IndentMode::Spaces(n) => {
            indent_spaces.set_value(true);
            indent_count.set_value(&n.clamp(1, 16).to_string());
            indent_count.enable(true);
        }
    }

    indent_spaces.on_selected(move |_| indent_count.enable(true));
    indent_tabs.on_selected(move |_| indent_count.enable(false));
    indent_off.on_selected(move |_| indent_count.enable(false));

    #[derive(Clone)]
    struct AiDraft {
        provider: AiProvider,
        unsloth_url: String,
        unsloth_key: String,
        strata_url: String,
        strata_key: String,
        llama_cpp_url: String,
        llama_cpp_key: String,
    }
    let ai_draft = Rc::new(RefCell::new(AiDraft {
        provider: initial_settings.ai_provider,
        unsloth_url: initial_settings.unsloth_studio_url.clone(),
        unsloth_key: initial_settings.unsloth_api_key.clone(),
        strata_url: initial_settings.strata_url.clone(),
        strata_key: initial_settings.strata_api_key.clone(),
        llama_cpp_url: initial_settings.llama_cpp_url.clone(),
        llama_cpp_key: initial_settings.llama_cpp_api_key.clone(),
    }));

    let apply_provider_ui = {
        let ai_draft = ai_draft.clone();
        move || {
            let d = ai_draft.borrow();
            match d.provider {
                AiProvider::UnslothStudio => {
                    url_label.set_label("Unsloth Studio URL:");
                    key_label.set_label("Unsloth API key:");
                    url_edit.set_value(&d.unsloth_url);
                    set_key_value(&d.unsloth_key);
                    ai_hint.set_label("Leave blank to use UNSLOTH_API_KEY; auto-detected on port 8888.");
                }
                AiProvider::Strata => {
                    url_label.set_label("Strata URL:");
                    key_label.set_label("Strata API key:");
                    url_edit.set_value(&d.strata_url);
                    set_key_value(&d.strata_key);
                    ai_hint.set_label("Optional (or set STRATA_API_KEY); auto-detected on ports 8080 / 47831.");
                }
                AiProvider::LlamaCpp => {
                    url_label.set_label("llama.cpp URL:");
                    key_label.set_label("llama.cpp API key:");
                    url_edit.set_value(&d.llama_cpp_url);
                    set_key_value(&d.llama_cpp_key);
                    ai_hint.set_label("Supports router-mode (/models/load, /models/unload) & single-model llama-server on port 8080.");
                }
            }
            general_page.layout();
        }
    };
    apply_provider_ui();

    let flush_provider_draft = {
        let ai_draft = ai_draft.clone();
        let get_key = get_key_value.clone();
        move || {
            let mut d = ai_draft.borrow_mut();
            let key = get_key();
            match d.provider {
                AiProvider::UnslothStudio => {
                    d.unsloth_url = url_edit.get_value();
                    d.unsloth_key = key;
                }
                AiProvider::Strata => {
                    d.strata_url = url_edit.get_value();
                    d.strata_key = key;
                }
                AiProvider::LlamaCpp => {
                    d.llama_cpp_url = url_edit.get_value();
                    d.llama_cpp_key = key;
                }
            }
        }
    };

    {
        let flush = flush_provider_draft.clone();
        let apply = apply_provider_ui.clone();
        let ai_draft = ai_draft.clone();
        provider_choice.on_selection_changed(move |_| {
            flush();
            let idx = provider_choice.get_selection().unwrap_or(0) as usize;
            ai_draft.borrow_mut().provider = AiProvider::from_index(idx);
            apply();
        });
    }

    // --- SYNTAX HIGHLIGHTING TAB ---
    let syntax_page = Panel::builder(&notebook).build();
    let syntax_root = BoxSizer::builder(Orientation::Vertical).build();

    let language_choices = build_language_choices(&detected_lang);
    let initial_lang_idx = find_language_index(&language_choices, &detected_lang);

    let lang_box = StaticBoxSizerBuilder::new_with_label(Orientation::Horizontal, &syntax_page, "Language and theme").build();
    let lang_choice = Choice::builder(&syntax_page)
        .with_choices(language_choices)
        .with_selection(Some(initial_lang_idx as u32))
        .build();
    let theme_choice = Choice::builder(&syntax_page).build();
    let save_theme_btn = Button::builder(&syntax_page).with_label("Save as theme…").build();
    let delete_theme_btn = Button::builder(&syntax_page).with_label("Delete theme").build();
    // Inner row so the controls get padding from the static box border.
    let lang_row = BoxSizer::builder(Orientation::Horizontal).build();
    lang_row.add(&StaticText::builder(&syntax_page).with_label("Language:").build(), 0, SizerFlag::AlignCenterVertical | SizerFlag::Right, 6);
    lang_row.add(&lang_choice, 1, SizerFlag::AlignCenterVertical | SizerFlag::Right, 12);
    lang_row.add(&StaticText::builder(&syntax_page).with_label("Theme:").build(), 0, SizerFlag::AlignCenterVertical | SizerFlag::Right, 6);
    lang_row.add(&theme_choice, 1, SizerFlag::AlignCenterVertical | SizerFlag::Right, 8);
    lang_row.add(&save_theme_btn, 0, SizerFlag::AlignCenterVertical | SizerFlag::Right, 6);
    lang_row.add(&delete_theme_btn, 0, SizerFlag::AlignCenterVertical, 0);
    lang_box.add_sizer(&lang_row, 1, SizerFlag::Expand | SizerFlag::All, 8);

    let columns = BoxSizer::builder(Orientation::Horizontal).build();

    // Column 1: Core attributes
    let core_box = StaticBoxSizerBuilder::new_with_label(Orientation::Vertical, &syntax_page, "Core attributes").build();
    let color_grid = FlexGridSizer::builder(3, 4).with_hgap(8).with_vgap(6).build();
    let bg_pick = ColourPickerCtrl::builder(&syntax_page).build();
    let fg_pick = ColourPickerCtrl::builder(&syntax_page).build();
    let gutter_fg_pick = ColourPickerCtrl::builder(&syntax_page).build();
    let gutter_bg_pick = ColourPickerCtrl::builder(&syntax_page).build();
    let ai_color_pick = ColourPickerCtrl::builder(&syntax_page).build();
    let editor_size = TextCtrl::builder(&syntax_page).with_size(Size::new(56, -1)).build();
    super::text_undo::attach(&editor_size);
    let ai_size = TextCtrl::builder(&syntax_page).with_size(Size::new(56, -1)).build();
    super::text_undo::attach(&ai_size);

    color_grid.add(&StaticText::builder(&syntax_page).with_label("Background:").build(), 0, SizerFlag::AlignCenterVertical, 0);
    color_grid.add(&bg_pick, 0, SizerFlag::AlignCenterVertical, 0);
    color_grid.add(&StaticText::builder(&syntax_page).with_label("Text:").build(), 0, SizerFlag::AlignCenterVertical, 0);
    color_grid.add(&fg_pick, 0, SizerFlag::AlignCenterVertical, 0);
    color_grid.add(&StaticText::builder(&syntax_page).with_label("Line no.:").build(), 0, SizerFlag::AlignCenterVertical, 0);
    color_grid.add(&gutter_fg_pick, 0, SizerFlag::AlignCenterVertical, 0);
    color_grid.add(&StaticText::builder(&syntax_page).with_label("Line no. bg:").build(), 0, SizerFlag::AlignCenterVertical, 0);
    color_grid.add(&gutter_bg_pick, 0, SizerFlag::AlignCenterVertical, 0);
    color_grid.add(&StaticText::builder(&syntax_page).with_label("AI panel:").build(), 0, SizerFlag::AlignCenterVertical, 0);
    color_grid.add(&ai_color_pick, 0, SizerFlag::AlignCenterVertical, 0);
    color_grid.add(&StaticText::builder(&syntax_page).with_label("AI font px:").build(), 0, SizerFlag::AlignCenterVertical, 0);
    color_grid.add(&ai_size, 0, SizerFlag::AlignCenterVertical, 0);

    let font_flags = BoxSizer::builder(Orientation::Horizontal).build();
    let edit_bold = CheckBox::builder(&syntax_page).with_label("Editor bold").build();
    let edit_italic = CheckBox::builder(&syntax_page).with_label("Editor italic").build();
    let ln_bold = CheckBox::builder(&syntax_page).with_label("Ln bold").build();
    let ln_italic = CheckBox::builder(&syntax_page).with_label("Ln italic").build();
    let ai_bold = CheckBox::builder(&syntax_page).with_label("AI bold").build();
    let ai_italic = CheckBox::builder(&syntax_page).with_label("AI italic").build();
    font_flags.add(&StaticText::builder(&syntax_page).with_label("Font px:").build(), 0, SizerFlag::AlignCenterVertical | SizerFlag::Right, 4);
    font_flags.add(&editor_size, 0, SizerFlag::AlignCenterVertical | SizerFlag::Right, 12);
    font_flags.add(&edit_bold, 0, SizerFlag::AlignCenterVertical | SizerFlag::Right, 12);
    font_flags.add(&edit_italic, 0, SizerFlag::AlignCenterVertical, 0);

    let font_flags2 = BoxSizer::builder(Orientation::Horizontal).build();
    font_flags2.add(&ln_bold, 0, SizerFlag::AlignCenterVertical | SizerFlag::Right, 12);
    font_flags2.add(&ln_italic, 0, SizerFlag::AlignCenterVertical | SizerFlag::Right, 12);
    font_flags2.add(&ai_bold, 0, SizerFlag::AlignCenterVertical | SizerFlag::Right, 12);
    font_flags2.add(&ai_italic, 0, SizerFlag::AlignCenterVertical, 0);

    let font_choices = monospace_font_choices();
    let font_list = ListBox::builder(&syntax_page).with_choices(font_choices).build();
    // Without a minimum height this stretchable list collapses to nothing when larger UI fonts
    // make everything above it taller, leaving no way to pick a font family.
    font_list.set_min_size(Size::new(-1, syntax_page.from_dip_int(150)));
    let font_preview = StaticText::builder(&syntax_page).with_label("Sample Text 0123 () => {}").build();

    core_box.add_sizer(&color_grid, 0, SizerFlag::All, 6);
    core_box.add_sizer(&font_flags, 0, SizerFlag::Left | SizerFlag::Right | SizerFlag::Bottom, 6);
    core_box.add_sizer(&font_flags2, 0, SizerFlag::Left | SizerFlag::Right | SizerFlag::Bottom, 6);
    core_box.add(&StaticText::builder(&syntax_page).with_label("Monospace font:").build(), 0, SizerFlag::Left | SizerFlag::Top, 6);
    core_box.add(&font_list, 1, SizerFlag::Expand | SizerFlag::All, 6);
    core_box.add(&font_preview, 0, SizerFlag::All, 6);

    // Column 2: Element styles
    let elem_box = StaticBoxSizerBuilder::new_with_label(Orientation::Vertical, &syntax_page, "Element styles").build();
    let element_list = ListBox::builder(&syntax_page).build();
    element_list.set_min_size(Size::new(-1, syntax_page.from_dip_int(150)));
    let elem_color_row = BoxSizer::builder(Orientation::Horizontal).build();
    let element_pick = ColourPickerCtrl::builder(&syntax_page).build();
    elem_color_row.add(&StaticText::builder(&syntax_page).with_label("Element color:").build(), 0, SizerFlag::AlignCenterVertical | SizerFlag::Right, 8);
    elem_color_row.add(&element_pick, 0, SizerFlag::AlignCenterVertical, 0);
    elem_box.add(&element_list, 1, SizerFlag::Expand | SizerFlag::All, 6);
    elem_box.add_sizer(&elem_color_row, 0, SizerFlag::All, 6);

    // Column 3: Language keywords
    let kw_box = StaticBoxSizerBuilder::new_with_label(Orientation::Vertical, &syntax_page, "Language Keywords").build();
    let primary_kw = TextCtrl::builder(&syntax_page).with_style(TextCtrlStyle::MultiLine).build();
    super::text_undo::attach(&primary_kw);
    let secondary_kw = TextCtrl::builder(&syntax_page).with_style(TextCtrlStyle::MultiLine).build();
    super::text_undo::attach(&secondary_kw);
    kw_box.add(&StaticText::builder(&syntax_page).with_label("Primary Keywords:").build(), 0, SizerFlag::Left | SizerFlag::Top, 6);
    kw_box.add(&primary_kw, 1, SizerFlag::Expand | SizerFlag::All, 6);
    kw_box.add(&StaticText::builder(&syntax_page).with_label("Secondary Keywords:").build(), 0, SizerFlag::Left | SizerFlag::Top, 4);
    kw_box.add(&secondary_kw, 1, SizerFlag::Expand | SizerFlag::All, 6);

    columns.add_sizer(&core_box, 2, SizerFlag::Expand | SizerFlag::Right, 8);
    columns.add_sizer(&elem_box, 1, SizerFlag::Expand | SizerFlag::Right, 8);
    columns.add_sizer(&kw_box, 1, SizerFlag::Expand, 0);

    let theme_footer = BoxSizer::builder(Orientation::Horizontal).build();
    let revert_btn = Button::builder(&syntax_page).with_label("Revert settings").build();
    let save_defaults_btn = Button::builder(&syntax_page).with_label("Save as defaults").build();
    theme_footer.add_stretch_spacer(1);
    theme_footer.add(&revert_btn, 0, SizerFlag::Right, 8);
    theme_footer.add(&save_defaults_btn, 0, SizerFlag::AlignCenterVertical, 0);
    theme_footer.add_stretch_spacer(1);

    syntax_root.add_sizer(&lang_box, 0, SizerFlag::Expand | SizerFlag::All, 8);
    syntax_root.add_sizer(&columns, 1, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right, 8);
    syntax_root.add_sizer(&theme_footer, 0, SizerFlag::Expand | SizerFlag::All, 8);
    syntax_page.set_sizer(syntax_root, true);

    // --- SYSTEM PROMPT TAB ---
    let prompt_page = Panel::builder(&notebook).build();
    let prompt_root = BoxSizer::builder(Orientation::Vertical).build();
    let preset_row = BoxSizer::builder(Orientation::Horizontal).build();
    let preset_choice = Choice::builder(&prompt_page).build();
    let save_preset_btn = Button::builder(&prompt_page).with_label("Save preset…").build();
    let remove_preset_btn = Button::builder(&prompt_page).with_label("Remove preset").build();
    let restore_default_btn = Button::builder(&prompt_page).with_label("Restore default").build();
    preset_row.add(&StaticText::builder(&prompt_page).with_label("Preset:").build(), 0, SizerFlag::AlignCenterVertical | SizerFlag::Right, 6);
    preset_row.add(&preset_choice, 1, SizerFlag::Expand | SizerFlag::Right, 8);
    preset_row.add(&save_preset_btn, 0, SizerFlag::Right, 6);
    preset_row.add(&remove_preset_btn, 0, SizerFlag::Right, 6);
    preset_row.add(&restore_default_btn, 0, SizerFlag::AlignCenterVertical, 0);

    let active_prof = initial_settings.active_profile();
    let initial_prompt = if !active_prof.system_prompt.trim().is_empty() {
        active_prof.system_prompt.clone()
    } else {
        initial_settings.system_prompt.clone()
    };
    let prompt_edit = TextCtrl::builder(&prompt_page)
        .with_style(TextCtrlStyle::MultiLine)
        .with_value(&initial_prompt)
        .build();
    super::text_undo::attach(&prompt_edit);
    let presets_draft = Rc::new(RefCell::new({
        let mut p = initial_settings.prompt_presets.clone();
        for (k, v) in active_prof.prompt_presets {
            p.insert(k, v);
        }
        p
    }));
    let refresh_presets_ui = {
        let presets_draft = presets_draft.clone();
        move || {
            preset_choice.clear();
            preset_choice.append("(Active / Custom)");
            let mut keys: Vec<String> = presets_draft.borrow().keys().cloned().collect();
            keys.sort();
            for k in keys {
                preset_choice.append(&k);
            }
            preset_choice.set_selection(0);
        }
    };
    refresh_presets_ui();
    {
        let presets_draft = presets_draft.clone();
        preset_choice.on_selection_changed(move |_| {
            if let Some(name) = preset_choice.get_string_selection() {
                if let Some(body) = presets_draft.borrow().get(&name) {
                    prompt_edit.set_value(body);
                }
            }
        });
    }
    {
        let presets_draft = presets_draft.clone();
        let refresh = refresh_presets_ui.clone();
        save_preset_btn.on_click(move |_| {
            let Some(name) = prompt_text(&dialog, "Save system prompt preset", "Preset name:", "") else { return };
            let name = name.trim().to_owned();
            if name.is_empty() { return; }
            presets_draft.borrow_mut().insert(name, prompt_edit.get_value());
            refresh();
        });
    }
    {
        let presets_draft = presets_draft.clone();
        let refresh = refresh_presets_ui.clone();
        remove_preset_btn.on_click(move |_| {
            if let Some(name) = preset_choice.get_string_selection() {
                if presets_draft.borrow_mut().remove(&name).is_some() {
                    refresh();
                }
            }
        });
    }
    restore_default_btn.on_click(move |_| {
        prompt_edit.set_value(DEFAULT_SYSTEM_PROMPT);
    });

    prompt_root.add_sizer(&preset_row, 0, SizerFlag::Expand | SizerFlag::All, 10);
    prompt_root.add(&StaticText::builder(&prompt_page).with_label("System prompt sent to the AI agent (saved to project profile & .umbra when active):").build(), 0, SizerFlag::Left | SizerFlag::Right | SizerFlag::Bottom, 10);
    prompt_root.add(&prompt_edit, 1, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right | SizerFlag::Bottom, 10);
    prompt_page.set_sizer(prompt_root, true);

    // --- REPORT PROMPT TAB ---
    let report_page = Panel::builder(&notebook).build();
    let report_root = BoxSizer::builder(Orientation::Vertical).build();
    let report_hint = StaticText::builder(&report_page)
        .with_label(tr(ui_lang, "prefs.report_prompt_hint"))
        .build();
    report_hint.wrap(560);
    let report_edit = TextCtrl::builder(&report_page)
        .with_style(TextCtrlStyle::MultiLine)
        .with_value(&initial_settings.report_prompt)
        .build();
    super::text_undo::attach(&report_edit);
    let report_restore_btn = Button::builder(&report_page).with_label(tr(ui_lang, "report.restore_default")).build();
    report_restore_btn.on_click(move |_| report_edit.set_value(crate::reports::DEFAULT_REPORT_PROMPT));
    report_root.add(&report_hint, 0, SizerFlag::Expand | SizerFlag::All, 10);
    report_root.add(&report_edit, 1, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right, 10);
    report_root.add(&report_restore_btn, 0, SizerFlag::AlignRight | SizerFlag::All, 10);
    report_page.set_sizer(report_root, true);

    // --- PERMISSIONS TAB ---
    let perm_page = Panel::builder(&notebook).build();
    let perm_root = BoxSizer::builder(Orientation::Vertical).build();
    let perm_hint = StaticText::builder(&perm_page).with_label(tr(ui_lang, "perm.hint")).build();
    perm_hint.wrap(620);
    perm_root.add(&perm_hint, 0, SizerFlag::Expand | SizerFlag::All, 10);
    let perms0 = initial_settings.tool_permissions;
    let perm_box = |label_key: &'static str, detail_key: &'static str, on: bool| -> CheckBox {
        let cb = CheckBox::builder(&perm_page).with_label(tr(ui_lang, label_key)).build();
        cb.set_value(on);
        perm_root.add(&cb, 0, SizerFlag::Left | SizerFlag::Right | SizerFlag::Top, 10);
        let detail = StaticText::builder(&perm_page).with_label(tr(ui_lang, detail_key)).build();
        detail.wrap(580);
        perm_root.add(&detail, 0, SizerFlag::Left | SizerFlag::Right | SizerFlag::Bottom, 34);
        cb
    };
    let perm_compile = perm_box("perm.compile", "perm.compile_detail", perms0.compile_debug);
    let perm_internet = perm_box("perm.internet", "perm.internet_detail", perms0.internet);
    let perm_commands = perm_box("perm.commands", "perm.commands_detail", perms0.commands);
    let perm_files = perm_box("perm.files", "perm.files_detail", perms0.files);
    let perm_editor = perm_box("perm.editor", "perm.editor_detail", perms0.editor_control);
    let perm_gui = perm_box("perm.gui", "perm.gui_detail", perms0.gui_control);
    perm_page.set_sizer(perm_root, true);

    // Directory approvals belong to the current project, independently of global tool switches.
    let (directory_project_key, approved_directories, has_directory_project) = model.lock()
        .map(|m| (m.directory_permission_key(), m.saved_tool_directories(), m.has_open_project()))
        .unwrap_or_default();
    let directories_draft = Rc::new(RefCell::new(approved_directories));
    let access_page = Panel::builder(&notebook).build();
    let access_root = BoxSizer::builder(Orientation::Vertical).build();
    let access_hint = StaticText::builder(&access_page).with_label(
        "Directory access for the current project only. Opened project folders and individually opened files \
         are available automatically. Additional approved directories include their subdirectories. \
         Remove a directory here to require approval again. Without an open project, approvals last for one task. \
         Shell commands still follow Tools mode; directory grants are not an operating-system sandbox.").build();
    access_hint.wrap(600);
    let directory_list = ListBox::builder(&access_page)
        .with_choices(directories_draft.borrow().iter().map(|p| p.display().to_string()).collect()).build();
    let directory_buttons = BoxSizer::builder(Orientation::Horizontal).build();
    let add_directory = Button::builder(&access_page).with_label("Add directory…").build();
    let remove_directory = Button::builder(&access_page).with_label("Remove selected").build();
    add_directory.enable(has_directory_project);
    remove_directory.enable(has_directory_project);
    {
        let draft = directories_draft.clone();
        add_directory.on_click(move |_| {
            if let Some(path) = pick_folder(&dialog) {
                let Ok(path) = crate::directory_access::normalize(&path) else { return };
                if !draft.borrow().contains(&path) {
                    directory_list.append(&path.display().to_string());
                    draft.borrow_mut().push(path);
                }
            }
        });
    }
    {
        let draft = directories_draft.clone();
        remove_directory.on_click(move |_| {
            if let Some(index) = directory_list.get_selection() {
                directory_list.delete(index);
                draft.borrow_mut().remove(index as usize);
            }
        });
    }
    directory_buttons.add(&add_directory, 0, SizerFlag::Right, 8);
    directory_buttons.add(&remove_directory, 0, SizerFlag::AlignCenterVertical, 0);
    access_root.add(&access_hint, 0, SizerFlag::Expand | SizerFlag::All, 10);
    access_root.add(&directory_list, 1, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right, 10);
    access_root.add_sizer(&directory_buttons, 0, SizerFlag::All, 10);
    access_page.set_sizer(access_root, true);

    // --- PROJECT EMBEDDINGS TAB ---
    let emb_page = Panel::builder(&notebook).build();
    let emb_root = BoxSizer::builder(Orientation::Vertical).build();
    let pe = &initial_settings.project_embeddings;

    let emb_enabled = CheckBox::builder(&emb_page).with_label("Enable Project Embeddings (separate from Documents / ChromaDB)").with_value(pe.enabled).build();
    let emb_hybrid = CheckBox::builder(&emb_page).with_label("Hybrid retrieval (exact + BM25 + semantic via Reciprocal Rank Fusion)").with_value(pe.hybrid_search).build();
    let emb_debug = CheckBox::builder(&emb_page).with_label("Include retrieval debug details in tool results").with_value(pe.show_debug).build();

    let emb_grid = FlexGridSizer::builder(5, 2).with_hgap(8).with_vgap(8).build();
    emb_grid.add_growable_col(1, 1);

    let emb_model_row = BoxSizer::builder(Orientation::Horizontal).build();
    let emb_model_combo = ComboBox::builder(&emb_page).with_value(&pe.model).build();
    let emb_refresh_btn = Button::builder(&emb_page).with_label("Refresh models").build();
    emb_model_row.add(&emb_model_combo, 1, SizerFlag::Expand | SizerFlag::Right, 6);
    emb_model_row.add(&emb_refresh_btn, 0, SizerFlag::AlignCenterVertical, 0);

    let emb_url_edit = TextCtrl::builder(&emb_page).with_value(&pe.custom_url).build();
    super::text_undo::attach(&emb_url_edit);
    let emb_key_edit = TextCtrl::builder(&emb_page).with_style(TextCtrlStyle::Password).with_value(&pe.custom_api_key).build();
    super::text_undo::attach(&emb_key_edit);
    let emb_max_edit = TextCtrl::builder(&emb_page).with_value(&pe.max_results.to_string()).with_size(Size::new(72, -1)).build();
    super::text_undo::attach(&emb_max_edit);
    let emb_cos_edit = TextCtrl::builder(&emb_page).with_value(&format!("{:.2}", pe.min_cosine)).with_size(Size::new(72, -1)).build();
    super::text_undo::attach(&emb_cos_edit);

    emb_grid.add(&StaticText::builder(&emb_page).with_label("Embedding model:").build(), 0, SizerFlag::AlignCenterVertical, 0);
    emb_grid.add_sizer(&emb_model_row, 1, SizerFlag::Expand, 0);
    emb_grid.add(&StaticText::builder(&emb_page).with_label("Custom URL (blank = Unsloth Studio):").build(), 0, SizerFlag::AlignCenterVertical, 0);
    emb_grid.add(&emb_url_edit, 1, SizerFlag::Expand, 0);
    emb_grid.add(&StaticText::builder(&emb_page).with_label("Custom API key (blank = inherit):").build(), 0, SizerFlag::AlignCenterVertical, 0);
    emb_grid.add(&emb_key_edit, 1, SizerFlag::Expand, 0);
    emb_grid.add(&StaticText::builder(&emb_page).with_label("Max results:").build(), 0, SizerFlag::AlignCenterVertical, 0);
    emb_grid.add(&emb_max_edit, 0, SizerFlag::AlignLeft, 0);
    emb_grid.add(&StaticText::builder(&emb_page).with_label("Min cosine (semantic-only):").build(), 0, SizerFlag::AlignCenterVertical, 0);
    emb_grid.add(&emb_cos_edit, 0, SizerFlag::AlignLeft, 0);

    let emb_actions = BoxSizer::builder(Orientation::Horizontal).build();
    let emb_build_btn = Button::builder(&emb_page).with_label("Build / update index").build();
    let emb_clear_one_btn = Button::builder(&emb_page).with_label("Clear current project").build();
    let emb_clear_all_btn = Button::builder(&emb_page).with_label("Clear all project caches").build();
    let emb_status_lbl = StaticText::builder(&emb_page).with_label("").build();
    emb_actions.add(&emb_build_btn, 0, SizerFlag::Right, 6);
    emb_actions.add(&emb_clear_one_btn, 0, SizerFlag::Right, 6);
    emb_actions.add(&emb_clear_all_btn, 0, SizerFlag::AlignCenterVertical, 0);

    emb_root.add(&emb_enabled, 0, SizerFlag::All, 8);
    emb_root.add(&emb_hybrid, 0, SizerFlag::Left | SizerFlag::Right | SizerFlag::Bottom, 8);
    emb_root.add(&emb_debug, 0, SizerFlag::Left | SizerFlag::Right | SizerFlag::Bottom, 8);
    emb_root.add_sizer(&emb_grid, 0, SizerFlag::Expand | SizerFlag::All, 10);
    emb_root.add_sizer(&emb_actions, 0, SizerFlag::Expand | SizerFlag::All, 10);
    emb_root.add(&emb_status_lbl, 0, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right, 10);
    emb_page.set_sizer(emb_root, true);

    {
        let model = model.clone();
        emb_refresh_btn.on_click(move |_| {
            let (url, key) = {
                let custom_u = emb_url_edit.get_value();
                let custom_k = emb_key_edit.get_value();
                if let Ok(m) = model.lock() {
                    let u = if custom_u.trim().is_empty() { m.settings.effective_project_embedding_url() } else { custom_u };
                    let k = if custom_k.trim().is_empty() { m.settings.effective_project_embedding_key() } else { custom_k };
                    (u, k)
                } else {
                    (custom_u, custom_k)
                }
            };
            emb_status_lbl.set_label("Discovering embedding models…");
            let combo = emb_model_combo;
            let status = emb_status_lbl;
            std::thread::spawn(move || {
                let res = embeddings::discover_embedding_models(&url, &key);
                wxdragon::call_after(Box::new(move || {
                    match res {
                        Ok(list) => {
                            let prev = combo.get_value();
                            combo.clear();
                            for item in &list {
                                combo.append(item);
                            }
                            if !prev.is_empty() {
                                combo.set_value(&prev);
                            } else if let Some(first) = list.first() {
                                combo.set_value(first);
                            }
                            status.set_label(&format!("Found {} embedding model(s).", list.len()));
                        }
                        Err(e) => status.set_label(&format!("Discovery error: {e}")),
                    }
                }));
                wxdragon::wake_up_idle();
            });
        });
    }
    {
        let model = model.clone();
        let pk = project_key.clone();
        emb_build_btn.on_click(move |_| {
            let Ok((snap, mut s)) = model.lock().map(|m| (m.graph_snapshot(), m.settings.clone())) else { return };
            s.project_embeddings.enabled = emb_enabled.is_checked();
            s.project_embeddings.hybrid_search = emb_hybrid.is_checked();
            s.project_embeddings.model = emb_model_combo.get_value();
            s.project_embeddings.custom_url = emb_url_edit.get_value();
            s.project_embeddings.custom_api_key = emb_key_edit.get_value();
            emb_status_lbl.set_label("Building project embeddings in background…");
            let status = emb_status_lbl;
            let key = pk.clone();
            std::thread::spawn(move || {
                let res = embeddings::build_or_update_project_embeddings(&key, &snap, &s);
                wxdragon::call_after(Box::new(move || match res {
                    Ok(stats) => status.set_label(&format!(
                        "Indexed {} chunks ({} reused, {} newly embedded) with {}",
                        stats.total_chunks, stats.reused_chunks, stats.embedded_chunks, stats.model
                    )),
                    Err(e) => status.set_label(&format!("Error: {e}")),
                }));
                wxdragon::wake_up_idle();
            });
        });
    }
    {
        let pk = project_key.clone();
        emb_clear_one_btn.on_click(move |_| match embeddings::clear_project_cache(&pk) {
            Ok(true) => emb_status_lbl.set_label("Cleared embedding cache for current project."),
            Ok(false) => emb_status_lbl.set_label("No cached embeddings found for current project."),
            Err(e) => emb_status_lbl.set_label(&format!("Error: {e}")),
        });
    }
    emb_clear_all_btn.on_click(move |_| match embeddings::clear_all_project_caches() {
        Ok(n) => emb_status_lbl.set_label(&format!("Cleared {n} project embedding cache file(s).")),
        Err(e) => emb_status_lbl.set_label(&format!("Error: {e}")),
    });

    notebook.add_page(&general_page, tr(ui_lang, "prefs.general"), true, None);
    notebook.add_page(&syntax_page, tr(ui_lang, "prefs.syntax"), false, None);
    notebook.add_page(&prompt_page, tr(ui_lang, "prefs.system_prompt"), false, None);
    notebook.add_page(&report_page, tr(ui_lang, "prefs.report_prompt"), false, None);
    notebook.add_page(&perm_page, tr(ui_lang, "prefs.permissions"), false, None);
    notebook.add_page(&access_page, "Project access", false, None);
    notebook.add_page(&emb_page, tr(ui_lang, "prefs.embeddings"), false, None);

    let init_palette = UiPalette::for_appearance(initial_settings.appearance);
    style_dialog_surface(&dialog, init_palette);
    for page in [&general_page, &syntax_page, &prompt_page, &report_page, &perm_page, &access_page, &emb_page] {
        style_panel_surface(page, init_palette);
    }

    // Live-theme the open Preferences window itself when the user switches Light/Dark.
    {
        let on_ui = on_ui_preview.clone();
        let gp = general_page;
        let sp = syntax_page;
        let pp = prompt_page;
        let rp = report_page;
        let ep = emb_page;
        appearance_choice.on_selection_changed(move |_| {
            let app = UiAppearance::from_index(appearance_choice.get_selection().unwrap_or(0) as usize);
            let lang = UiLanguage::from_index(ui_lang_choice.get_selection().unwrap_or(0) as usize);
            let pal = UiPalette::for_appearance(app);
            style_dialog_surface(&dialog, pal);
            for p in [&gp, &sp, &pp, &rp, &ep] {
                style_panel_surface(p, pal);
            }
            on_ui(app, lang);
        });
    }

    // Theme editor state
    struct ThemeDraft {
        active_themes: std::collections::HashMap<String, String>,
        pending_overrides: std::collections::HashMap<PathBuf, ThemeFile>,
        choices: Vec<ThemeChoice>,
        data: Option<ThemeFile>,
        loaded_snapshot: Option<serde_json::Value>,
        base_path: Option<PathBuf>,
        current_element: Option<String>,
        dirty: bool,
        disk_theme_changed: bool,
        loading: bool,
    }
    let theme_draft = Rc::new(RefCell::new(ThemeDraft {
        active_themes: initial_settings.active_themes.clone(),
        pending_overrides: std::collections::HashMap::new(),
        choices: Vec::new(),
        data: None,
        loaded_snapshot: None,
        base_path: None,
        current_element: None,
        dirty: false,
        disk_theme_changed: false,
        loading: false,
    }));

    let selected_language = {
        let detected_lang = detected_lang.clone();
        move || -> String {
            lang_choice
                .get_string_selection()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| detected_lang.clone())
        }
    };

    let selected_theme_safe = {
        let theme_draft = theme_draft.clone();
        move || -> Option<String> {
            let i = theme_choice.get_selection().unwrap_or(0) as usize;
            if i == 0 { None } else { theme_draft.borrow().choices.get(i - 1).map(|t| t.safe_name.clone()) }
        }
    };

    let store_element_with_colour = {
        let theme_draft = theme_draft.clone();
        move |colour: Colour| {
            let mut td = theme_draft.borrow_mut();
            let Some(name) = td.current_element.clone() else { return };
            let hex = colour_to_hex(colour);
            if let Some(data) = &mut td.data {
                if let Some(item) = data.config.items.get_mut(&name) {
                    if !item.color.eq_ignore_ascii_case(&hex) {
                        item.color = hex;
                        if !td.loading {
                            td.dirty = true;
                        }
                    }
                }
            }
        }
    };

    let store_current_element = {
        let store_with = store_element_with_colour.clone();
        move || {
            store_with(element_pick.get_colour());
        }
    };

    let load_element_color = {
        let theme_draft = theme_draft.clone();
        move || {
            let Some(name) = element_list.get_string_selection() else {
                theme_draft.borrow_mut().current_element = None;
                return;
            };
            let color = theme_draft
                .borrow()
                .data
                .as_ref()
                .and_then(|d| d.config.items.get(&name))
                .map(|i| parse_colour(&i.color, Colour::rgb(212, 212, 212)))
                .unwrap_or(Colour::rgb(212, 212, 212));
            element_pick.set_colour(color);
            theme_draft.borrow_mut().current_element = Some(name);
        }
    };

    let apply_controls_to_theme = move |data: &mut ThemeFile| {
        let c = &mut data.config;
        if let Some(face) = font_list.get_string_selection() {
            if !face.is_empty() {
                c.font_face = face;
            }
        }
        c.font_size = editor_size.get_value().parse::<i32>().unwrap_or(c.font_size.max(10)).clamp(4, 100);
        c.font_bold = edit_bold.is_checked();
        c.font_italic = edit_italic.is_checked();
        c.background_color = colour_to_hex(bg_pick.get_colour());
        c.text_color = colour_to_hex(fg_pick.get_colour());
        c.line_number_background = colour_to_hex(gutter_bg_pick.get_colour());
        c.line_number_color = colour_to_hex(gutter_fg_pick.get_colour());
        c.line_number_bold = ln_bold.is_checked();
        c.line_number_italic = ln_italic.is_checked();
        c.ai_panel_color = colour_to_hex(ai_color_pick.get_colour());
        c.ai_panel_size = ai_size.get_value().parse::<i32>().unwrap_or(c.font_size.max(10)).clamp(4, 100);
        c.ai_panel_bold = ai_bold.is_checked();
        c.ai_panel_italic = ai_italic.is_checked();
        c.keywords.insert("0".into(), parse_keywords(&primary_kw.get_value()));
        c.keywords.insert("1".into(), parse_keywords(&secondary_kw.get_value()));
    };

    let flush_dirty_override = {
        let theme_draft = theme_draft.clone();
        let store_elem = store_current_element.clone();
        move || {
            store_elem();
            let mut td = theme_draft.borrow_mut();
            if let (Some(base), Some(mut candidate)) = (td.base_path.clone(), td.data.clone()) {
                apply_controls_to_theme(&mut candidate);
                let candidate_val = serde_json::to_value(&candidate).ok();
                let changed = td.dirty
                    || match (&td.loaded_snapshot, &candidate_val) {
                        (Some(before), Some(after)) => before != after,
                        _ => false,
                    };
                if changed {
                    td.pending_overrides.insert(base, candidate.clone());
                    td.data = Some(candidate);
                    td.loaded_snapshot = candidate_val;
                }
            }
            td.dirty = false;
        }
    };

    let record_theme_selection = {
        let theme_draft = theme_draft.clone();
        let selected_lang = selected_language.clone();
        let selected_safe = selected_theme_safe.clone();
        move || {
            let lang = selected_lang();
            let key = canonical_key_for_language(&lang);
            // Resolve the selection before borrowing mutably: selected_safe() borrows
            // theme_draft itself, and doing it under borrow_mut() panicked, which aborted
            // the theme dropdown handler before it could load or preview the new theme.
            let selected = selected_safe();
            let mut td = theme_draft.borrow_mut();
            if let Some(name) = selected {
                td.active_themes.remove(&lang);
                td.active_themes.remove(&lang.to_ascii_lowercase());
                td.active_themes.insert(key, name);
            } else {
                td.active_themes.remove(&key);
                td.active_themes.remove(&lang);
                td.active_themes.remove(&lang.to_ascii_lowercase());
                if td.active_themes.contains_key("*") {
                    td.active_themes.insert(key, "Default".into());
                }
            }
        }
    };

    let load_theme_fields = {
        let model = model.clone();
        let selected_lang = selected_language.clone();
        let theme_draft = theme_draft.clone();
        let selected_safe = selected_theme_safe.clone();
        let load_elem = load_element_color.clone();
        move || {
            let Some(store) = ThemeStore::discover() else { return };
            let lang = selected_lang();
            let mut temp = match model.lock() {
                Ok(m) => m.settings.clone(),
                Err(_) => return,
            };
            temp.active_themes = theme_draft.borrow().active_themes.clone();
            let key = canonical_key_for_language(&lang);
            if let Some(name) = selected_safe() {
                temp.active_themes.insert(key, name);
            } else {
                temp.active_themes.remove(&key);
                temp.active_themes.remove(&lang);
                temp.active_themes.remove(&lang.to_ascii_lowercase());
                temp.active_themes.remove("*");
            }
            let Ok(Some(resolved)) = store.resolve(&temp, &lang) else { return };
            let mut data = theme_draft
                .borrow()
                .pending_overrides
                .get(&resolved.base_path)
                .cloned()
                .unwrap_or(resolved.data);
            ensure_editable_theme_items(&mut data);

            theme_draft.borrow_mut().loading = true;
            let c = &data.config;

            let face = if c.font_face.is_empty() {
                default_editor_font_face()
            } else {
                &c.font_face
            };
            if !select_listbox_text(&font_list, face) {
                font_list.append(face);
                let _ = select_listbox_text(&font_list, face);
            }
            if let Some(f) = make_font(face, 12, false, false, true) {
                font_preview.set_font(&f);
            }
            editor_size.set_value(&c.font_size.max(4).to_string());
            edit_bold.set_value(c.font_bold);
            edit_italic.set_value(c.font_italic);
            bg_pick.set_colour(parse_colour(&c.background_color, Colour::rgb(30, 30, 30)));
            fg_pick.set_colour(parse_colour(&c.text_color, Colour::rgb(212, 212, 212)));
            gutter_bg_pick.set_colour(parse_colour(&c.line_number_background, Colour::rgb(37, 37, 38)));
            gutter_fg_pick.set_colour(parse_colour(&c.line_number_color, Colour::rgb(133, 133, 133)));
            ln_bold.set_value(c.line_number_bold);
            ln_italic.set_value(c.line_number_italic);
            let ai_hex = if c.ai_panel_color.is_empty() { &c.text_color } else { &c.ai_panel_color };
            ai_color_pick.set_colour(parse_colour(ai_hex, Colour::rgb(212, 212, 212)));
            ai_size.set_value(&if c.ai_panel_size > 0 { c.ai_panel_size } else { c.font_size.max(4) }.to_string());
            ai_bold.set_value(c.ai_panel_bold);
            ai_italic.set_value(c.ai_panel_italic);
            primary_kw.set_value(&keyword_text(c.keywords.get("0")));
            secondary_kw.set_value(&keyword_text(c.keywords.get("1")));

            element_list.clear();
            let mut names: Vec<_> = c.items.keys().cloned().collect();
            names.sort_by_key(|v| v.to_ascii_lowercase());
            for name in &names {
                element_list.append(name);
            }
            if !names.is_empty() {
                element_list.set_selection(0, true);
            }

            let mut normalized = data.clone();
            apply_controls_to_theme(&mut normalized);
            let snapshot = serde_json::to_value(&normalized).ok();

            let can_delete = {
                let mut td = theme_draft.borrow_mut();
                td.base_path = Some(resolved.base_path);
                td.data = Some(data);
                td.loaded_snapshot = snapshot;
                td.current_element = None;
                td.dirty = false;
                td.loading = false;
                let sel = theme_choice.get_selection().unwrap_or(0) as usize;
                sel > 0 && td.choices.get(sel - 1).is_some_and(|t| t.path.is_file())
            };
            load_elem();
            delete_theme_btn.enable(can_delete);
        }
    };

    let reload_theme_list = {
        let selected_lang = selected_language.clone();
        let theme_draft = theme_draft.clone();
        let load_fields = load_theme_fields.clone();
        move || {
            let lang = selected_lang();
            theme_choice.clear();
            theme_choice.append("Default");
            let mut choices = Vec::new();
            if let Some(store) = ThemeStore::discover() {
                if let Ok(themes) = store.list_all_themes(&lang) {
                    for t in themes {
                        theme_choice.append(&t.display_name);
                        choices.push(t);
                    }
                }
            }
            let key = canonical_key_for_language(&lang);
            let active = {
                let td = theme_draft.borrow();
                let per_lang = td
                    .active_themes
                    .get(&key)
                    .or_else(|| td.active_themes.get(&lang))
                    .or_else(|| td.active_themes.get(&lang.to_ascii_lowercase()));
                match per_lang {
                    Some(name) if name.is_empty() || name.eq_ignore_ascii_case("default") => None,
                    Some(name) => Some(name.clone()),
                    None => td
                        .active_themes
                        .get("*")
                        .filter(|name| !name.is_empty() && !name.eq_ignore_ascii_case("default"))
                        .cloned(),
                }
            };
            let index = active
                .as_ref()
                .and_then(|name| {
                    choices.iter().position(|t| {
                        t.safe_name.eq_ignore_ascii_case(name)
                            || t.display_name.eq_ignore_ascii_case(name)
                    })
                })
                .map(|i| i + 1)
                .unwrap_or(0) as u32;
            theme_draft.borrow_mut().choices = choices;
            theme_choice.set_selection(index);
            load_fields();
        }
    };
    reload_theme_list();

    let mark_theme_dirty = {
        let theme_draft = theme_draft.clone();
        move || -> bool {
            let mut td = theme_draft.borrow_mut();
            if !td.loading {
                td.dirty = true;
                true
            } else {
                false
            }
        }
    };

    let emit_live_preview = {
        let theme_draft = theme_draft.clone();
        let selected_lang = selected_language.clone();
        let store_elem = store_current_element.clone();
        let on_preview = on_live_preview.clone();
        move || {
            if theme_draft.borrow().loading {
                return;
            }
            store_elem();
            let payload = {
                let td = theme_draft.borrow();
                td.data.clone().map(|mut candidate| {
                    apply_controls_to_theme(&mut candidate);
                    (
                        selected_lang(),
                        theme_from_config(&candidate.config),
                        td.active_themes.clone(),
                    )
                })
            };
            if let Some((lang, theme, active_themes)) = payload {
                on_preview(&lang, &theme, &active_themes);
            }
        }
    };

    {
        let flush = flush_dirty_override.clone();
        let reload = reload_theme_list.clone();
        let preview = emit_live_preview.clone();
        lang_choice.on_selection_changed(move |_| {
            flush();
            reload();
            preview();
        });
    }
    {
        let flush = flush_dirty_override.clone();
        let record = record_theme_selection.clone();
        let load_fields = load_theme_fields.clone();
        let preview = emit_live_preview.clone();
        theme_choice.on_selection_changed(move |_| {
            flush();
            record();
            load_fields();
            preview();
        });
    }
    {
        let store_elem = store_current_element.clone();
        let load_elem = load_element_color.clone();
        element_list.on_selection_changed(move |_| {
            store_elem();
            load_elem();
        });
    }
    {
        let store_with = store_element_with_colour.clone();
        let mark = mark_theme_dirty.clone();
        let preview = emit_live_preview.clone();
        element_pick.on_colour_changed(move |evt| {
            let colour = evt.get_colour().unwrap_or_else(|| element_pick.get_colour());
            store_with(colour);
            if mark() {
                preview();
            }
        });
    }
    for picker in [bg_pick, fg_pick, gutter_fg_pick, gutter_bg_pick, ai_color_pick] {
        let mark = mark_theme_dirty.clone();
        let preview = emit_live_preview.clone();
        picker.on_colour_changed(move |evt| {
            if let Some(c) = evt.get_colour() {
                if picker.get_colour() != c {
                    picker.set_colour(c);
                }
            }
            if mark() {
                preview();
            }
        });
    }
    for cb in [&edit_bold, &edit_italic, &ln_bold, &ln_italic, &ai_bold, &ai_italic] {
        let mark = mark_theme_dirty.clone();
        let preview = emit_live_preview.clone();
        cb.on_toggled(move |_| {
            if mark() {
                preview();
            }
        });
    }
    for edit in [&editor_size, &ai_size, &primary_kw, &secondary_kw] {
        let mark = mark_theme_dirty.clone();
        let preview = emit_live_preview.clone();
        edit.on_text_changed(move |_| {
            if mark() {
                preview();
            }
        });
    }
    {
        let mark = mark_theme_dirty.clone();
        let preview = emit_live_preview.clone();
        font_list.on_selection_changed(move |_| {
            let changed = mark();
            if let Some(face) = font_list.get_string_selection() {
                if let Some(f) = make_font(&face, 12, false, false, true) {
                    font_preview.set_font(&f);
                    font_preview.refresh(true, None);
                }
            }
            if changed {
                preview();
            }
        });
    }

    {
        let model = model.clone();
        let selected_lang = selected_language.clone();
        let theme_draft = theme_draft.clone();
        let store_elem = store_current_element.clone();
        let reload = reload_theme_list.clone();
        let preview = emit_live_preview.clone();
        save_theme_btn.on_click(move |_| {
            store_elem();
            let lang = selected_lang();
            let suggested = theme_choice.get_string_selection().unwrap_or_else(|| "Custom".into());
            let Some(display) = prompt_text(&dialog, "Save as theme", "Theme name:", &suggested) else { return };
            if display.trim().is_empty() { return; }
            let Some(store) = ThemeStore::discover() else { return };
            let Some(mut data) = theme_draft.borrow().data.clone() else { return };
            apply_controls_to_theme(&mut data);
            data.config.name = canonical_key_for_language(&lang);
            data.config.friendly_name = lang.clone();
            let saved_name = if let Ok(mut m) = model.lock() {
                let res = store.save_theme_data(&mut m.settings, &lang, display.trim(), &data).ok().flatten();
                if res.is_some() {
                    let _ = m.save_settings();
                }
                res
            } else {
                None
            };
            if let Some(safe) = saved_name {
                let mut td = theme_draft.borrow_mut();
                let key = canonical_key_for_language(&lang);
                td.active_themes.insert(key, safe);
                if let Some(base) = td.base_path.clone() {
                    td.pending_overrides.remove(&base);
                }
                td.dirty = false;
                td.disk_theme_changed = true;
            }
            reload();
            preview();
        });
    }

    {
        let model = model.clone();
        let selected_lang = selected_language.clone();
        let theme_draft = theme_draft.clone();
        let selected_safe = selected_theme_safe.clone();
        let reload = reload_theme_list.clone();
        let preview = emit_live_preview.clone();
        delete_theme_btn.on_click(move |_| {
            let Some(name) = selected_safe() else { return };
            let lang = selected_lang();
            let Some(store) = ThemeStore::discover() else { return };
            if let Ok(mut m) = model.lock() {
                let _ = store.delete_theme(&mut m.settings, &lang, &name);
                let _ = m.save_settings();
            }
            {
                let mut td = theme_draft.borrow_mut();
                td.active_themes.retain(|_, v| !v.eq_ignore_ascii_case(&name));
                if let Some(base) = td.base_path.clone() {
                    td.pending_overrides.remove(&base);
                }
                td.dirty = false;
                td.disk_theme_changed = true;
            }
            reload();
            preview();
        });
    }

    {
        let theme_draft = theme_draft.clone();
        let load_fields = load_theme_fields.clone();
        let preview = emit_live_preview.clone();
        revert_btn.on_click(move |_| {
            let Some(store) = ThemeStore::discover() else { return };
            let Some(base) = theme_draft.borrow().base_path.clone() else { return };
            {
                let mut td = theme_draft.borrow_mut();
                td.pending_overrides.remove(&base);
                td.disk_theme_changed = true;
            }
            let _ = store.revert_override(&base);
            load_fields();
            preview();
        });
    }

    {
        let theme_draft = theme_draft.clone();
        let store_elem = store_current_element.clone();
        let load_fields = load_theme_fields.clone();
        let preview = emit_live_preview.clone();
        save_defaults_btn.on_click(move |_| {
            store_elem();
            let Some(store) = ThemeStore::discover() else { return };
            let Some(base) = theme_draft.borrow().base_path.clone() else { return };
            let Some(mut data) = theme_draft.borrow().data.clone() else { return };
            apply_controls_to_theme(&mut data);
            if store.write_override(&base, &data).is_ok() {
                let _ = store.commit_override(&base);
            }
            {
                let mut td = theme_draft.borrow_mut();
                td.pending_overrides.remove(&base);
                td.disk_theme_changed = true;
            }
            load_fields();
            preview();
        });
    }

    // Bottom OK / Cancel (modeless window — never blocks the main editor)
    let buttons = BoxSizer::builder(Orientation::Horizontal).build();
    let ok_btn = Button::builder(&dialog).with_id(ID_OK).with_label(tr(ui_lang, "common.ok")).build();
    let cancel_btn = Button::builder(&dialog).with_id(ID_CANCEL).with_label(tr(ui_lang, "common.cancel")).build();
    buttons.add_stretch_spacer(1);
    buttons.add(&ok_btn, 0, SizerFlag::Right, 8);
    buttons.add(&cancel_btn, 0, SizerFlag::AlignCenterVertical, 0);

    let finished = Rc::new(Cell::new(false));

    {
        let finished = finished.clone();
        let model = model.clone();
        let ai_draft = ai_draft.clone();
        let theme_draft = theme_draft.clone();
        let detected_lang = detected_lang.clone();
        let on_finished = on_finished.clone();
        let flush_override = flush_dirty_override.clone();
        let record_theme = record_theme_selection.clone();
        let flush_provider = flush_provider_draft.clone();
        let selected_lang = selected_language.clone();
        ok_btn.on_click(move |_| {
            if finished.replace(true) {
                return;
            }
            flush_override();
            record_theme();
            flush_provider();
            let chosen_lang = selected_lang();
            let draft = ai_draft.borrow().clone();
            let active_themes = theme_draft.borrow().active_themes.clone();
            let pending_overrides = theme_draft.borrow().pending_overrides.clone();

            let mut override_error: Option<String> = None;
            if !pending_overrides.is_empty() {
                if let Some(store) = ThemeStore::discover() {
                    for (base, data) in &pending_overrides {
                        if let Err(err) = store.write_override(base, data) {
                            override_error = Some(format!("Failed to save theme colors: {err}"));
                        }
                    }
                } else {
                    override_error = Some("Failed to locate theme directory for saving colors.".into());
                }
            }

            if let Ok(mut m) = model.lock() {
                let provider_changed = m.settings.ai_provider != draft.provider;
                m.settings.appearance = UiAppearance::from_index(appearance_choice.get_selection().unwrap_or(0) as usize);
                m.settings.ui_language = UiLanguage::from_index(ui_lang_choice.get_selection().unwrap_or(0) as usize);
                m.settings.show_line_numbers = lines_check.is_checked();
                m.settings.ai_provider = draft.provider;
                m.settings.unsloth_studio_url = draft.unsloth_url.clone();
                m.settings.unsloth_api_key = draft.unsloth_key.clone();
                m.settings.strata_url = draft.strata_url.clone();
                m.settings.strata_api_key = draft.strata_key.clone();
                m.settings.llama_cpp_url = draft.llama_cpp_url.clone();
                m.settings.llama_cpp_api_key = draft.llama_cpp_key.clone();
                if provider_changed {
                    m.settings.model_key = m.settings.active_model_key().map(str::to_owned);
                }
                m.settings.agent_tool_rounds = rounds_edit
                    .get_value()
                    .parse::<usize>()
                    .unwrap_or(DEFAULT_AGENT_TOOL_ROUNDS)
                    .clamp(1, 32);
                m.settings.ai_temperature = temp_edit.get_value().parse::<f32>().unwrap_or(0.2).clamp(0.0, 2.0);
                crate::settings::set_strata_dry(&mut m.settings.strata_sampling, &dry_strength_edit.get_value(),
                    &dry_growth_edit.get_value(), &dry_free_edit.get_value());
                m.settings.selection_toolbar_delay_ms = parse_seconds_to_ms(&idle_edit.get_value())
                    .unwrap_or(m.settings.selection_toolbar_delay_ms)
                    .clamp(250, 10_000);
                m.settings.reopen_session = reopen_check.is_checked();
                m.settings.autosave_recovery = recovery_check.is_checked();
                m.settings.detect_external_changes = true;
                m.settings.max_recent_files = max_recent.get_value().parse::<usize>().unwrap_or(10).min(10);
                m.settings.smart_indent = if indent_tabs.get_value() {
                    IndentMode::Tabs
                } else if indent_off.get_value() {
                    IndentMode::Disabled
                } else {
                    IndentMode::Spaces(indent_count.get_value().parse::<u8>().unwrap_or(4).clamp(1, 16))
                };

                // Save system prompt & presets (global + active project profile)
                let edited_prompt = prompt_edit.get_value();
                m.settings.system_prompt = edited_prompt.clone();
                m.settings.prompt_presets = presets_draft.borrow().clone();
                m.settings.report_prompt = match report_edit.get_value() {
                    t if t.trim().is_empty() => crate::reports::DEFAULT_REPORT_PROMPT.to_owned(),
                    t => t,
                };
                m.settings.tool_permissions = crate::settings::ToolPermissions {
                    commands: perm_commands.is_checked(),
                    files: perm_files.is_checked(),
                    editor_control: perm_editor.is_checked(),
                    compile_debug: perm_compile.is_checked(),
                    internet: perm_internet.is_checked(),
                    gui_control: perm_gui.is_checked(),
                };

                // Save Project Embeddings config
                m.settings.project_embeddings.enabled = emb_enabled.is_checked();
                m.settings.project_embeddings.hybrid_search = emb_hybrid.is_checked();
                m.settings.project_embeddings.show_debug = emb_debug.is_checked();
                m.settings.project_embeddings.model = emb_model_combo.get_value();
                m.settings.project_embeddings.custom_url = emb_url_edit.get_value();
                m.settings.project_embeddings.custom_api_key = emb_key_edit.get_value();
                m.settings.project_embeddings.max_results = emb_max_edit.get_value().parse::<usize>().unwrap_or(10).clamp(1, 50);
                m.settings.project_embeddings.min_cosine = emb_cos_edit.get_value().parse::<f32>().unwrap_or(0.90).clamp(0.0, 1.0);

                // Save project profile (validation criteria + system prompt + presets)
                let mut prof = m.settings.active_profile();
                if has_directory_project && m.directory_permission_key() == directory_project_key {
                    prof.directory_grants.insert(directory_project_key.clone(), directories_draft.borrow().clone());
                }
                prof.validation_criteria = criteria_draft.borrow().clone();
                prof.system_prompt = edited_prompt;
                prof.prompt_presets = presets_draft.borrow().clone();
                m.settings.save_active_profile(prof);

                m.settings.active_themes = active_themes;

                if !chosen_lang.eq_ignore_ascii_case(&detected_lang) {
                    if let Some(doc) = m.active_document_mut() {
                        if doc.path.is_none() {
                            doc.set_manual_language(chosen_lang);
                        }
                    }
                }

                if let Err(err) = m.save_settings() {
                    if override_error.is_none() {
                        override_error = Some(format!("Failed to save settings: {err}"));
                    }
                }
            }

            if let Some(err) = override_error {
                show_error(&dialog, &err);
            }

            on_finished(true);
            dialog.destroy();
        });
    }

    {
        let finished = finished.clone();
        let theme_draft = theme_draft.clone();
        let on_finished = on_finished.clone();
        cancel_btn.on_click(move |_| {
            if finished.replace(true) {
                return;
            }
            let disk_theme_changed = theme_draft.borrow().disk_theme_changed;
            on_finished(disk_theme_changed);
            dialog.destroy();
        });
    }

    {
        let finished = finished.clone();
        let theme_draft = theme_draft.clone();
        let on_finished = on_finished.clone();
        dialog.on_close(move |event| {
            event.skip(false);
            if !finished.replace(true) {
                let disk_theme_changed = theme_draft.borrow().disk_theme_changed;
                on_finished(disk_theme_changed);
            }
            dialog.destroy();
        });
    }

    root.add(&notebook, 1, SizerFlag::Expand | SizerFlag::All, 8);
    root.add_sizer(&buttons, 0, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right | SizerFlag::Bottom, 10);
    dialog.set_sizer(root, true);
    // Grow to the content's natural size (larger fonts / HiDPI), but never beyond the screen.
    {
        let best = dialog.get_best_size();
        let mut w = best.width.max(1040);
        let mut h = best.height.max(760);
        if let Some(display) = wxdragon::display::Display::from_window(parent) {
            let area = display.client_area();
            w = w.min(area.width);
            h = h.min(area.height);
        }
        dialog.set_size(Size::new(w, h));
        dialog.set_min_size(Size::new(w.min(900), h.min(640)));
    }
    center_dialog_on_parent(&dialog, parent);
    dialog.show(true);
    dialog.raise();
    dialog
}

fn ensure_editable_theme_items(data: &mut ThemeFile) {
    let resolved = theme_from_config(&data.config);
    let existing_kinds: std::collections::HashSet<TokenKind> = data
        .config
        .items
        .iter()
        .filter_map(|(name, item)| token_kind_for_python_item(name, &item.lexer_type))
        .collect();

    let defaults: &[(&str, &str, TokenKind)] = &[
        ("Keyword", "STC_C_WORD", TokenKind::Keyword),
        ("Type", "STC_C_WORD2", TokenKind::Type),
        ("String", "STC_C_STRING", TokenKind::String),
        ("Number", "STC_C_NUMBER", TokenKind::Number),
        ("Comment", "STC_C_COMMENTLINE", TokenKind::Comment),
        ("Function", "STC_P_DEFNAME", TokenKind::Function),
        ("Macro", "STC_C_PREPROCESSOR", TokenKind::Macro),
        ("Operator", "STC_C_OPERATOR", TokenKind::Operator),
        ("Preprocessor", "STC_C_PREPROCESSOR", TokenKind::Preprocessor),
        ("Attribute", "STC_P_DECORATOR", TokenKind::Attribute),
        ("Global Variable", "STC_C_GLOBALCLASS", TokenKind::GlobalVariable),
        ("Local Variable", "STC_C_IDENTIFIER", TokenKind::LocalVariable),
    ];

    for &(label, lexer_type, kind) in defaults {
        if existing_kinds.contains(&kind) || data.config.items.contains_key(label) {
            continue;
        }
        let color = resolved.style(kind).foreground;
        data.config.items.insert(
            label.to_owned(),
            ThemeItemConfig {
                lexer_type: lexer_type.to_owned(),
                color,
                extra: std::collections::HashMap::new(),
            },
        );
    }
}

fn build_language_choices(detected_lang: &str) -> Vec<String> {
    const BUILTIN: &[&str] = &[
        "Plain Text",
        "C",
        "C#",
        "C++",
        "CSS",
        "HTML",
        "Java",
        "JavaScript",
        "JSON",
        "Markdown",
        "Pascal",
        "Python",
        "Rust",
        "TOML",
        "TypeScript",
        "YAML",
    ];
    let mut out: Vec<String> = BUILTIN.iter().map(|s| (*s).to_owned()).collect();
    if let Some(store) = ThemeStore::discover() {
        if let Ok(discovered) = store.list_languages() {
            for lang in discovered {
                let key = canonical_key_for_language(&lang);
                let exists = out.iter().any(|existing| {
                    existing.eq_ignore_ascii_case(&lang) || canonical_key_for_language(existing) == key
                });
                if !exists && !lang.trim().is_empty() {
                    out.push(lang);
                }
            }
        }
    }
    if !detected_lang.trim().is_empty() {
        let key = canonical_key_for_language(detected_lang);
        let exists = out.iter().any(|existing| {
            existing.eq_ignore_ascii_case(detected_lang) || canonical_key_for_language(existing) == key
        });
        if !exists {
            out.push(detected_lang.to_owned());
        }
    }
    if let Some(pos) = out.iter().position(|s| s.eq_ignore_ascii_case("Plain Text")) {
        let plain = out.remove(pos);
        out.sort_by(|a, b| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()));
        out.insert(0, plain);
    } else {
        out.sort_by(|a, b| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()));
    }
    out
}

fn find_language_index(choices: &[String], target: &str) -> usize {
    if let Some(i) = choices.iter().position(|s| s.eq_ignore_ascii_case(target)) {
        return i;
    }
    let key = canonical_key_for_language(target);
    choices
        .iter()
        .position(|s| canonical_key_for_language(s) == key)
        .unwrap_or(0)
}

/// Fonts offered in the theme editor's monospace picker.
///
/// On Linux the list comes from fontconfig so it only contains faces that are
/// actually installed. A hard-coded list of popular coding fonts used to be
/// shown instead; picking one that was not installed silently fell back to
/// `Monospace`, so the editor looked unchanged and the font appeared not to
/// apply.
/// `2000` → "2", `1500` → "1.5".
fn format_seconds(ms: u64) -> String {
    let s = format!("{:.2}", ms as f64 / 1000.0);
    s.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// Accepts "2", "1.5" or "1,5" (seconds) and returns milliseconds.
fn parse_seconds_to_ms(text: &str) -> Option<u64> {
    let secs: f64 = text.trim().replace(',', ".").parse().ok()?;
    (secs.is_finite() && secs >= 0.0).then(|| (secs * 1000.0).round() as u64)
}

fn monospace_font_choices() -> Vec<String> {
    #[cfg(target_os = "linux")]
    {
        let mut faces = installed_monospace_families();
        if !faces.is_empty() {
            faces.retain(|f| !f.eq_ignore_ascii_case("Monospace"));
            faces.insert(0, "Monospace".to_owned());
            return faces;
        }
    }
    [
        "Monospace", "DejaVu Sans Mono", "Liberation Mono", "Ubuntu Sans Mono", "JetBrains Mono",
        "Fira Code", "Cascadia Mono", "Cascadia Code", "Consolas", "Courier New", "Menlo", "Monaco",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect()
}

#[cfg(target_os = "linux")]
fn installed_monospace_families() -> Vec<String> {
    let mut faces: Vec<String> = Vec::new();
    // spacing=mono (100) covers most coding fonts; dual (90) adds ones like Noto Sans Mono CJK.
    for spacing in ["mono", "dual"] {
        let Ok(out) = std::process::Command::new("fc-list")
            .arg(format!(":spacing={spacing}"))
            .arg("family")
            .output()
        else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            // A line may list localized/style aliases: "Noto Sans Mono,Noto Sans Mono Black".
            let Some(family) = line.split(',').next().map(str::trim) else { continue };
            let lower = family.to_ascii_lowercase();
            if family.is_empty() || family.starts_with('.') || lower.contains("emoji") || lower.contains("signwriting") {
                continue;
            }
            if !faces.iter().any(|f| f.eq_ignore_ascii_case(family)) {
                faces.push(family.to_owned());
            }
        }
    }
    faces.sort_by_key(|f| f.to_ascii_lowercase());
    faces
}

fn select_listbox_text(lb: &ListBox, target: &str) -> bool {
    let count = lb.get_count();
    for i in 0..count {
        if lb.get_string(i).is_some_and(|s| s.eq_ignore_ascii_case(target)) {
            lb.set_selection(i, true);
            return true;
        }
    }
    false
}

fn keyword_text(words: Option<&Vec<String>>) -> String {
    words.map(|v| v.join("\n")).unwrap_or_default()
}

fn parse_keywords(text: &str) -> Vec<String> {
    let mut v: Vec<_> = text.lines().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect();
    v.sort_by_key(|s| s.to_ascii_lowercase());
    v.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    v
}

fn wildcard_to_regex(value: &str) -> String {
    regex::escape(value).replace(r"\*", ".*").replace(r"\?", ".")
}

fn python_replacement_to_rust(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() {
            if chars[i + 1].is_ascii_digit() {
                out.push('$');
                out.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if chars[i + 1] == 'g' && i + 2 < chars.len() && chars[i + 2] == '<' {
                let mut j = i + 3;
                while j < chars.len() && chars[j] != '>' {
                    j += 1;
                }
                if j < chars.len() {
                    out.push_str("${");
                    for c in &chars[i + 3..j] {
                        out.push(*c);
                    }
                    out.push('}');
                    i = j + 1;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Reversible project Ignore List dialog (`Tools -> Ignore List…`).
/// Checked entries are actively ignored by both the Project Tree and CodeGraph.
pub fn show_ignore_list_dialog(parent: &dyn WxWidget, model: &Arc<Mutex<AppModel>>) -> bool {
    let (ui_lang, appearance) = model
        .lock()
        .map(|m| (m.settings.ui_language, m.settings.appearance))
        .unwrap_or_default();
    let dialog = Dialog::builder(parent, tr(ui_lang, "dlg.ignore_title"))
        .with_style(DialogStyle::DefaultDialogStyle | DialogStyle::ResizeBorder)
        .with_size(640, 420)
        .build();
    let root = BoxSizer::builder(Orientation::Vertical).build();
    let hint = StaticText::builder(&dialog)
        .with_label("Checked paths are hidden from the Project Tree and excluded from CodeGraph indexing (uncheck to restore):")
        .build();
    let list = CheckListBox::builder(&dialog).build();

    let actions = BoxSizer::builder(Orientation::Horizontal).build();
    let add_folder = Button::builder(&dialog).with_label(tr(ui_lang, "common.add_folder")).build();
    let add_file = Button::builder(&dialog).with_label(tr(ui_lang, "common.add_file")).build();
    let remove_btn = Button::builder(&dialog).with_label(tr(ui_lang, "common.remove")).build();
    let ok_btn = Button::builder(&dialog).with_id(ID_OK).with_label(tr(ui_lang, "common.save")).build();
    let cancel_btn = Button::builder(&dialog).with_id(ID_CANCEL).with_label(tr(ui_lang, "common.cancel")).build();
    actions.add(&add_folder, 0, SizerFlag::Right, 6);
    actions.add(&add_file, 0, SizerFlag::Right, 6);
    actions.add(&remove_btn, 0, SizerFlag::Right, 6);
    actions.add_stretch_spacer(1);
    actions.add(&ok_btn, 0, SizerFlag::Right, 6);
    actions.add(&cancel_btn, 0, SizerFlag::AlignCenterVertical, 0);

    root.add(&hint, 0, SizerFlag::Expand | SizerFlag::All, 10);
    root.add(&list, 1, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right, 10);
    root.add_sizer(&actions, 0, SizerFlag::Expand | SizerFlag::All, 10);
    dialog.set_sizer(root, true);
    style_dialog_surface(&dialog, UiPalette::for_appearance(appearance));
    center_dialog_on_parent(&dialog, parent);

    let entries = Rc::new(RefCell::new(
        model
            .lock()
            .map(|m| m.settings.project.ignore_entries.clone())
            .unwrap_or_default(),
    ));
    let refresh = {
        let entries = entries.clone();
        move || {
            list.clear();
            for (i, e) in entries.borrow().iter().enumerate() {
                list.append(&e.path.display().to_string());
                list.check(i as u32, e.ignored);
            }
        }
    };
    refresh();

    {
        let entries = entries.clone();
        list.on_toggled(move |ev| {
            if let Some(i) = ev.get_selection() {
                if let Some(entry) = entries.borrow_mut().get_mut(i as usize) {
                    entry.ignored = list.is_checked(i);
                }
            }
        });
    }
    {
        let entries = entries.clone();
        let refresh = refresh.clone();
        add_folder.on_click(move |_| {
            if let Some(path) = pick_folder(&dialog) {
                entries.borrow_mut().push(IgnoreEntry { path, ignored: true });
                refresh();
            }
        });
    }
    {
        let entries = entries.clone();
        let refresh = refresh.clone();
        add_file.on_click(move |_| {
            if let Some(path) = pick_open_file(&dialog) {
                entries.borrow_mut().push(IgnoreEntry { path, ignored: true });
                refresh();
            }
        });
    }
    {
        let entries = entries.clone();
        let refresh = refresh.clone();
        remove_btn.on_click(move |_| {
            if let Some(i) = list.get_selection() {
                let mut v = entries.borrow_mut();
                if (i as usize) < v.len() {
                    v.remove(i as usize);
                }
                drop(v);
                refresh();
            }
        });
    }

    let dlg_ok = dialog;
    ok_btn.on_click(move |_| dlg_ok.end_modal(ID_OK));
    let dlg_cancel = dialog;
    cancel_btn.on_click(move |_| dlg_cancel.end_modal(ID_CANCEL));

    let changed = if dialog.show_modal() == ID_OK {
        if let Ok(mut m) = model.lock() {
            m.settings.project.ignore_entries = entries.borrow().clone();
            let mut prof = m.settings.active_profile();
            prof.ignore_entries = m.settings.project.ignore_entries.clone();
            m.settings.save_active_profile(prof);
            let _ = m.save_settings();
        }
        true
    } else {
        false
    };
    dialog.destroy();
    changed
}

/// Local ChromaDB Knowledge Base Documents manager (`Tools -> Documents…` / Agent `Documents` button).
pub fn show_documents_dialog(parent: &dyn WxWidget, model: &Arc<Mutex<AppModel>>) -> bool {
    let (ui_lang, appearance, kb_init) = model
        .lock()
        .map(|m| (m.settings.ui_language, m.settings.appearance, m.settings.knowledge_base.clone()))
        .unwrap_or_default();
    let dialog = Dialog::builder(parent, tr(ui_lang, "dlg.documents_title"))
        .with_style(DialogStyle::DefaultDialogStyle | DialogStyle::ResizeBorder)
        .with_size(760, 560)
        .build();

    let root = BoxSizer::builder(Orientation::Vertical).build();
    let grid = FlexGridSizer::builder(6, 2).with_hgap(8).with_vgap(6).build();
    grid.add_growable_col(1, 1);

    let chroma_edit = TextCtrl::builder(&dialog).with_value(&kb_init.chroma_url).build();
    super::text_undo::attach(&chroma_edit);
    let col_edit = TextCtrl::builder(&dialog).with_value(&kb_init.collection_name).build();
    super::text_undo::attach(&col_edit);
    let emb_url_edit = TextCtrl::builder(&dialog).with_value(&kb_init.embedding_url).build();
    super::text_undo::attach(&emb_url_edit);
    let emb_model_edit = TextCtrl::builder(&dialog).with_value(&kb_init.embedding_model).build();
    super::text_undo::attach(&emb_model_edit);
    let emb_key_edit = TextCtrl::builder(&dialog)
        .with_style(TextCtrlStyle::Password)
        .with_value(&kb_init.embedding_api_key)
        .build();
    super::text_undo::attach(&emb_key_edit);

    let limits_row = BoxSizer::builder(Orientation::Horizontal).build();
    let max_entries_edit = TextCtrl::builder(&dialog)
        .with_value(&kb_init.max_entries.to_string())
        .with_size(Size::new(56, -1))
        .build();
    super::text_undo::attach(&max_entries_edit);
    let min_cos_edit = TextCtrl::builder(&dialog)
        .with_value(&format!("{:.2}", kb_init.min_cosine))
        .with_size(Size::new(64, -1))
        .build();
    super::text_undo::attach(&min_cos_edit);
    let subagent_check = CheckBox::builder(&dialog)
        .with_label("Enable retrieval subagent (knowledge_research)")
        .with_value(kb_init.use_retrieval_subagent)
        .build();
    limits_row.add(&StaticText::builder(&dialog).with_label("Max entries (1-20):").build(), 0, SizerFlag::AlignCenterVertical | SizerFlag::Right, 4);
    limits_row.add(&max_entries_edit, 0, SizerFlag::Right, 10);
    limits_row.add(&StaticText::builder(&dialog).with_label("Min cosine (0-1):").build(), 0, SizerFlag::AlignCenterVertical | SizerFlag::Right, 4);
    limits_row.add(&min_cos_edit, 0, SizerFlag::Right, 10);
    limits_row.add(&subagent_check, 0, SizerFlag::AlignCenterVertical, 0);

    grid.add(&StaticText::builder(&dialog).with_label("ChromaDB URL:").build(), 0, SizerFlag::AlignCenterVertical, 0);
    grid.add(&chroma_edit, 1, SizerFlag::Expand, 0);
    grid.add(&StaticText::builder(&dialog).with_label("Collection name:").build(), 0, SizerFlag::AlignCenterVertical, 0);
    grid.add(&col_edit, 1, SizerFlag::Expand, 0);
    grid.add(&StaticText::builder(&dialog).with_label("Embedding API URL:").build(), 0, SizerFlag::AlignCenterVertical, 0);
    grid.add(&emb_url_edit, 1, SizerFlag::Expand, 0);
    grid.add(&StaticText::builder(&dialog).with_label("Embedding model:").build(), 0, SizerFlag::AlignCenterVertical, 0);
    grid.add(&emb_model_edit, 1, SizerFlag::Expand, 0);
    grid.add(&StaticText::builder(&dialog).with_label("Embedding API key:").build(), 0, SizerFlag::AlignCenterVertical, 0);
    grid.add(&emb_key_edit, 1, SizerFlag::Expand, 0);
    grid.add(&StaticText::builder(&dialog).with_label("Retrieval:").build(), 0, SizerFlag::AlignCenterVertical, 0);
    grid.add_sizer(&limits_row, 1, SizerFlag::Expand, 0);

    let res_list = CheckListBox::builder(&dialog).build();
    let res_btns = BoxSizer::builder(Orientation::Horizontal).build();
    let add_file = Button::builder(&dialog).with_label("Add file…").build();
    let add_folder = Button::builder(&dialog).with_label("Add folder…").build();
    let add_url = Button::builder(&dialog).with_label("Add URL…").build();
    let toggle_rec = Button::builder(&dialog).with_label("Toggle recursive").build();
    let remove_btn = Button::builder(&dialog).with_label("Remove").build();
    for b in [&add_file, &add_folder, &add_url, &toggle_rec, &remove_btn] {
        res_btns.add(b, 0, SizerFlag::Right, 6);
    }

    let status_lbl = StaticText::builder(&dialog).with_label("").build();
    let footer = BoxSizer::builder(Orientation::Horizontal).build();
    let index_btn = Button::builder(&dialog).with_label(tr(ui_lang, "dlg.process_index")).build();
    let wipe_btn = Button::builder(&dialog).with_label(tr(ui_lang, "dlg.wipe_collection")).build();
    let save_btn = Button::builder(&dialog).with_id(ID_OK).with_label(tr(ui_lang, "common.save")).build();
    let cancel_btn = Button::builder(&dialog).with_id(ID_CANCEL).with_label(tr(ui_lang, "common.cancel")).build();
    footer.add(&index_btn, 0, SizerFlag::Right, 6);
    footer.add(&wipe_btn, 0, SizerFlag::Right, 6);
    footer.add_stretch_spacer(1);
    footer.add(&save_btn, 0, SizerFlag::Right, 6);
    footer.add(&cancel_btn, 0, SizerFlag::AlignCenterVertical, 0);

    root.add_sizer(&grid, 0, SizerFlag::Expand | SizerFlag::All, 10);
    root.add(&StaticText::builder(&dialog).with_label("Knowledge resources (checked = enabled for indexing and retrieval):").build(), 0, SizerFlag::Left | SizerFlag::Right, 10);
    root.add(&res_list, 1, SizerFlag::Expand | SizerFlag::All, 10);
    root.add_sizer(&res_btns, 0, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right, 10);
    root.add(&status_lbl, 0, SizerFlag::Expand | SizerFlag::All, 8);
    root.add_sizer(&footer, 0, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right | SizerFlag::Bottom, 10);
    dialog.set_sizer(root, true);
    style_dialog_surface(&dialog, UiPalette::for_appearance(appearance));
    center_dialog_on_parent(&dialog, parent);

    let resources = Rc::new(RefCell::new(kb_init.resources));
    let refresh_res = {
        let resources = resources.clone();
        move || {
            res_list.clear();
            for (i, r) in resources.borrow().iter().enumerate() {
                let rec = if r.recursive { " [recursive]" } else { "" };
                res_list.append(&format!("{} (priority {}){rec}", r.path.display(), r.priority));
                res_list.check(i as u32, r.enabled);
            }
        }
    };
    refresh_res();

    {
        let resources = resources.clone();
        res_list.on_toggled(move |ev| {
            if let Some(i) = ev.get_selection() {
                if let Some(r) = resources.borrow_mut().get_mut(i as usize) {
                    r.enabled = res_list.is_checked(i);
                }
            }
        });
    }
    {
        let resources = resources.clone();
        let refresh = refresh_res.clone();
        add_file.on_click(move |_| {
            if let Some(path) = pick_open_file(&dialog) {
                resources.borrow_mut().push(KnowledgeResource {
                    path,
                    is_folder: false,
                    enabled: true,
                    recursive: false,
                    priority: 0,
                });
                refresh();
            }
        });
    }
    {
        let resources = resources.clone();
        let refresh = refresh_res.clone();
        add_folder.on_click(move |_| {
            if let Some(path) = pick_folder(&dialog) {
                resources.borrow_mut().push(KnowledgeResource {
                    path,
                    is_folder: true,
                    enabled: true,
                    recursive: true,
                    priority: 0,
                });
                refresh();
            }
        });
    }
    {
        let resources = resources.clone();
        let refresh = refresh_res.clone();
        add_url.on_click(move |_| {
            if let Some(url) = prompt_text(&dialog, "Add documentation URL", "URL (http:// or https://):", "https://") {
                let u = url.trim().to_owned();
                if !u.is_empty() {
                    resources.borrow_mut().push(KnowledgeResource {
                        path: PathBuf::from(u),
                        is_folder: false,
                        enabled: true,
                        recursive: false,
                        priority: 0,
                    });
                    refresh();
                }
            }
        });
    }
    {
        let resources = resources.clone();
        let refresh = refresh_res.clone();
        toggle_rec.on_click(move |_| {
            if let Some(i) = res_list.get_selection() {
                if let Some(r) = resources.borrow_mut().get_mut(i as usize) {
                    r.recursive = !r.recursive;
                }
                refresh();
            }
        });
    }
    {
        let resources = resources.clone();
        let refresh = refresh_res.clone();
        remove_btn.on_click(move |_| {
            if let Some(i) = res_list.get_selection() {
                let mut v = resources.borrow_mut();
                if (i as usize) < v.len() {
                    v.remove(i as usize);
                }
                drop(v);
                refresh();
            }
        });
    }

    let collect_cfg = {
        let resources = resources.clone();
        move || crate::settings::KnowledgeBaseConfig {
            chroma_url: chroma_edit.get_value(),
            collection_name: col_edit.get_value(),
            embedding_url: emb_url_edit.get_value(),
            embedding_model: emb_model_edit.get_value(),
            embedding_api_key: emb_key_edit.get_value(),
            max_entries: max_entries_edit.get_value().parse::<usize>().unwrap_or(6).clamp(1, 20),
            min_cosine: min_cos_edit.get_value().parse::<f32>().unwrap_or(0.0).clamp(0.0, 1.0),
            use_retrieval_subagent: subagent_check.is_checked(),
            resources: resources.borrow().clone(),
        }
    };

    {
        let collect = collect_cfg.clone();
        index_btn.on_click(move |_| {
            let cfg = collect();
            status_lbl.set_label("Indexing enabled resources into ChromaDB…");
            let status = status_lbl;
            std::thread::spawn(move || {
                let res = knowledge::index_resources(&cfg);
                wxdragon::call_after(Box::new(move || match res {
                    Ok(rep) => status.set_label(&format!(
                        "Indexed {} file(s) / {} chunk(s) into '{}'.",
                        rep.files_indexed, rep.chunks_upserted, rep.collection
                    )),
                    Err(e) => status.set_label(&format!("Index error: {e}")),
                }));
                wxdragon::wake_up_idle();
            });
        });
    }
    {
        let collect = collect_cfg.clone();
        wipe_btn.on_click(move |_| {
            let cfg = collect();
            match knowledge::wipe_collection(&cfg.chroma_url, &cfg.collection_name) {
                Ok(()) => status_lbl.set_label(&format!("Wiped collection '{}'.", cfg.collection_name)),
                Err(e) => status_lbl.set_label(&format!("Wipe error: {e}")),
            }
        });
    }

    let dlg_ok = dialog;
    save_btn.on_click(move |_| dlg_ok.end_modal(ID_OK));
    let dlg_cancel = dialog;
    cancel_btn.on_click(move |_| dlg_cancel.end_modal(ID_CANCEL));

    let saved = if dialog.show_modal() == ID_OK {
        let cfg = collect_cfg();
        if let Ok(mut m) = model.lock() {
            m.settings.knowledge_base = cfg;
            let _ = m.save_settings();
        }
        true
    } else {
        false
    };
    dialog.destroy();
    saved
}

/// Compact checklist dialog shown before Fix so the user can choose which validation criteria apply.
pub fn show_fix_criteria_dialog(
    parent: &dyn WxWidget,
    criteria: &[ValidationCriterion],
    ui_lang: UiLanguage,
    appearance: UiAppearance,
) -> Option<Vec<ValidationCriterion>> {
    let dialog = Dialog::builder(parent, tr(ui_lang, "dlg.fix_criteria_title"))
        .with_style(DialogStyle::DefaultDialogStyle | DialogStyle::ResizeBorder)
        .with_size(520, 340)
        .build();
    let root = BoxSizer::builder(Orientation::Vertical).build();
    let label = StaticText::builder(&dialog)
        .with_label("Select criteria to validate and fix before generating the diff:")
        .build();
    let list = CheckListBox::builder(&dialog).build();
    for (i, c) in criteria.iter().enumerate() {
        list.append(&format!("[{}] {} — {}", c.severity.label(), c.name, c.description));
        list.check(i as u32, c.enabled);
    }
    let btns = BoxSizer::builder(Orientation::Horizontal).build();
    let ok_btn = Button::builder(&dialog).with_id(ID_OK).with_label(tr(ui_lang, "dlg.fix_apply_btn")).build();
    let cancel_btn = Button::builder(&dialog).with_id(ID_CANCEL).with_label(tr(ui_lang, "common.cancel")).build();
    btns.add_stretch_spacer(1);
    btns.add(&ok_btn, 0, SizerFlag::Right, 8);
    btns.add(&cancel_btn, 0, SizerFlag::AlignCenterVertical, 0);

    let dlg_ok = dialog;
    ok_btn.on_click(move |_| dlg_ok.end_modal(ID_OK));
    let dlg_cancel = dialog;
    cancel_btn.on_click(move |_| dlg_cancel.end_modal(ID_CANCEL));

    root.add(&label, 0, SizerFlag::Expand | SizerFlag::All, 10);
    root.add(&list, 1, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right, 10);
    root.add_sizer(&btns, 0, SizerFlag::Expand | SizerFlag::All, 10);
    dialog.set_sizer(root, true);
    style_dialog_surface(&dialog, UiPalette::for_appearance(appearance));
    center_dialog_on_parent(&dialog, parent);

    let result = if dialog.show_modal() == ID_OK {
        let mut selected = criteria.to_vec();
        for (i, c) in selected.iter_mut().enumerate() {
            c.enabled = list.is_checked(i as u32);
        }
        Some(selected)
    } else {
        None
    };
    dialog.destroy();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard_translation() {
        assert_eq!(wildcard_to_regex("a*.rs"), r"a.*\.rs");
        assert_eq!(wildcard_to_regex("file?.txt"), r"file.\.txt");
    }

    #[test]
    fn python_backrefs_are_accepted() {
        assert_eq!(python_replacement_to_rust(r"\2:\1"), "$2:$1");
        assert_eq!(python_replacement_to_rust(r"\g<name>"), "${name}");
    }
}

/// What the user chose in the report prompt editor.
pub enum ReportPromptChoice {
    Save(String),
    SaveAndRegenerate(String),
}

/// Edits the report prompt. `can_regenerate` adds a "Save and regenerate" button.
pub fn edit_report_prompt(
    parent: &dyn WxWidget,
    current: &str,
    can_regenerate: bool,
    ui_lang: UiLanguage,
    appearance: UiAppearance,
) -> Option<ReportPromptChoice> {
    const ID_REGEN: i32 = 7041;
    let dialog = Dialog::builder(parent, tr(ui_lang, "prefs.report_prompt"))
        .with_style(DialogStyle::DefaultDialogStyle | DialogStyle::ResizeBorder)
        .with_size(720, 460)
        .build();
    let root = BoxSizer::builder(Orientation::Vertical).build();
    let hint = StaticText::builder(&dialog).with_label(tr(ui_lang, "prefs.report_prompt_hint")).build();
    hint.wrap(690);
    let edit = TextCtrl::builder(&dialog)
        .with_style(TextCtrlStyle::MultiLine)
        .with_value(current)
        .build();
    super::text_undo::attach(&edit);

    let buttons = BoxSizer::builder(Orientation::Horizontal).build();
    let restore_btn = Button::builder(&dialog).with_label(tr(ui_lang, "report.restore_default")).build();
    let regen_btn = Button::builder(&dialog).with_label(tr(ui_lang, "report.save_regenerate")).build();
    let save_btn = Button::builder(&dialog).with_id(ID_OK).with_label(tr(ui_lang, "report.save")).build();
    let cancel_btn = Button::builder(&dialog).with_id(ID_CANCEL).with_label(tr(ui_lang, "report.cancel")).build();
    buttons.add(&restore_btn, 0, SizerFlag::AlignCenterVertical, 0);
    buttons.add_stretch_spacer(1);
    buttons.add(&regen_btn, 0, SizerFlag::Right, 6);
    buttons.add(&save_btn, 0, SizerFlag::Right, 6);
    buttons.add(&cancel_btn, 0, SizerFlag::AlignCenterVertical, 0);
    regen_btn.show(can_regenerate);

    restore_btn.on_click(move |_| edit.set_value(crate::reports::DEFAULT_REPORT_PROMPT));
    let d = dialog;
    regen_btn.on_click(move |_| d.end_modal(ID_REGEN));
    let d = dialog;
    save_btn.on_click(move |_| d.end_modal(ID_OK));
    let d = dialog;
    cancel_btn.on_click(move |_| d.end_modal(ID_CANCEL));

    root.add(&hint, 0, SizerFlag::Expand | SizerFlag::All, 10);
    root.add(&edit, 1, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right, 10);
    root.add_sizer(&buttons, 0, SizerFlag::Expand | SizerFlag::All, 10);
    dialog.set_sizer(root, true);
    style_dialog_surface(&dialog, UiPalette::for_appearance(appearance));
    center_dialog_on_parent(&dialog, parent);

    let result = dialog.show_modal();
    let text = edit.get_value();
    dialog.destroy();
    match result {
        ID_OK => Some(ReportPromptChoice::Save(text)),
        ID_REGEN => Some(ReportPromptChoice::SaveAndRegenerate(text)),
        _ => None,
    }
}
