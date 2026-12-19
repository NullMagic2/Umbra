use super::*;
use tk::gdk_window::GdkGravity;
use tk::menu::{CheckMenuItem, Menu, MenuEnvironment, MenuItem, SeparatorMenuItem};
use tk::text_view::TextViewAction;

pub(super) fn history_items(menu: &Menu, action: field_history::Action) -> Result {
    for (label, redo) in [("Undo", false), ("Redo", true)] {
        let item = MenuItem::new_with_label(label)?;
        let run = action.clone();
        item.connect_activate(move |_| {
            if let Err(e) = run(redo) {
                eprintln!("Undo/redo failed: {e}");
            }
        });
        menu.shell().append(&item)?;
    }
    menu.shell().append(&SeparatorMenuItem::new()?.menu_item())?;
    Ok(())
}

pub(super) fn text_menu(
    runtime: &ApplicationRuntime,
    view: &TextView,
    history: Option<field_history::Action>,
    prompt: Option<&TextView>,
) -> Result {
    use TextViewAction::{CopyClipboard, CutClipboard, PasteClipboard, SelectAll};
    let env = MenuEnvironment::default();
    env.set_window_environment(&runtime.window_environment());
    let menu = Menu::new(&env)?;
    menu.attach_to_widget(&view.widget(), None)?;
    if let Some(action) = history {
        history_items(&menu, action)?;
    }
    let item = |label: &str, target: &TextView, action| -> Result<MenuItem> {
        let entry = MenuItem::new_with_label(label)?;
        let weak = target.downgrade();
        entry.connect_activate(move |_| {
            if let Some(target) = weak.upgrade() {
                let _ = target.widget().grab_focus();
                let _ = target.emit_action(action, action == SelectAll);
            }
        });
        menu.shell().append(&entry)?;
        Ok(entry)
    };
    let cut = if view.get_editable() {
        Some(item("Cut", view, CutClipboard)?)
    } else {
        None
    };
    let copy = item("Copy", view, CopyClipboard)?;
    if view.get_editable() {
        item("Paste", view, PasteClipboard)?;
    } else if let Some(prompt) = prompt {
        item("Paste into prompt", prompt, PasteClipboard)?;
    }
    menu.shell()
        .append(&SeparatorMenuItem::new()?.menu_item())?;
    item("Select all", view, SelectAll)?;
    menu.widget().show_all()?;
    let weak = view.downgrade();
    view.widget().connect_specific_event(
        tk::widget::WidgetEventKind::ButtonPress,
        move |event| {
            if !event.event.triggers_context_menu() {
                return false;
            }
            let Some(view) = weak.upgrade() else {
                return false;
            };
            let _ = view.widget().grab_focus();
            let selected = view.get_buffer().get_selection_bounds().selected;
            let _ = copy.widget().set_sensitive(selected);
            if let Some(cut) = &cut {
                let _ = cut.widget().set_sensitive(selected);
            }
            menu.popup_at_pointer(Some(&event.event)).is_ok()
        },
    )?;
    Ok(())
}

impl Ui {
    pub(super) fn image_menu(
        &mut self,
        button: Button,
        choices: Vec<String>,
        select: fn(&mut Ui, usize) -> Result,
    ) -> Result {
        let env = MenuEnvironment::default();
        env.set_window_environment(&self.runtime.window_environment());
        let popup = Menu::new(&env)?;
        for (i, title) in choices.iter().enumerate() {
            let tx = self.tx.clone();
            let item = MenuItem::new_with_label(title)?;
            item.connect_activate(move |_| {
                let _ = tx.send(Box::new(move |ui| select(ui, i)));
            });
            popup.shell().append(&item)?;
        }
        popup.widget().show_all()?;
        popup.popup_at_widget(
            &button.widget(),
            GdkGravity::SouthWest,
            GdkGravity::NorthWest,
        )?;
        self.popup = Some(popup);
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct LanguageMenu {
    items: Vec<(&'static str, CheckMenuItem)>,
    syncing: Rc<Cell<bool>>,
}

impl LanguageMenu {
    fn append(&mut self, menu: &Menu, name: &'static str, tx: &Sender) -> Result {
        let check = CheckMenuItem::new_with_label(name)?;
        check.item().widget().set_name(Some("languageChoice"))?;
        let tx = tx.clone();
        let syncing = self.syncing.clone();
        check.item().connect_activate(move |_| {
            // HexTk also emits activate when set_active synchronizes a tab change.
            if !syncing.get() {
                let _ = tx.send(Box::new(move |ui| {
                    ui.model.active_document_mut().unwrap().set_manual_language(name.to_owned());
                    ui.load_tab()
                }));
            }
        });
        menu.shell().append(check.item())?;
        self.items.push((name, check));
        Ok(())
    }

    pub(super) fn select(&self, language: &str) -> Result {
        self.syncing.set(true);
        let result = self.items.iter().try_for_each(|(name, check)| {
            check.set_active(name.eq_ignore_ascii_case(language))
        });
        self.syncing.set(false);
        Ok(result?)
    }
}

pub(super) struct RecentMenus {
    env: MenuEnvironment,
    files: MenuItem,
    folders: MenuItem,
}

impl Ui {
    pub(super) fn refresh_recent(&self) -> Result {
        let s = &self.model.settings;
        for (parent, paths, empty, folder) in [
            (&self.recent.files, &s.recent_files, "file.no_recent", false),
            (
                &self.recent.folders,
                &s.recent_folders,
                "file.no_recent_folders",
                true,
            ),
        ] {
            // A previously displayed popup can retain its old native rows.
            // Attach the complete replacement only once it is ready.
            let menu = Menu::new(&self.recent.env)?;
            for (index, path) in paths
                .iter()
                .filter(|p| if folder { p.is_dir() } else { p.is_file() })
                .take(s.max_recent_files)
                .enumerate()
            {
                let label = format!("{}  {}", index + 1, path.display());
                let item = MenuItem::new_with_label(&label)?;
                let tx = self.tx.clone();
                let path = path.clone();
                item.connect_activate(move |_| {
                    let path = path.clone();
                    let _ = tx.send(Box::new(move |ui| ui.open(&path)));
                });
                menu.shell().append(&item)?;
            }
            if menu.shell().items().is_empty() {
                let item = MenuItem::new_with_label(crate::i18n::tr(s.ui_language, empty))?;
                item.widget().set_sensitive(false)?;
                menu.shell().append(&item)?;
            }
            parent.set_submenu(Some(&menu))?;
            menu.widget().show_all()?;
        }
        Ok(())
    }
}
type Command = fn(&mut Ui) -> Result;
pub(super) const LANGUAGES: &[&str] = &[
        "Plain Text",
        "Rust",
        "Python",
        "C",
        "C++",
        "C#",
        "Java",
        "JavaScript",
        "TypeScript",
        "JSON",
        "TOML",
        "YAML",
        "HTML",
        "CSS",
        "Markdown",
        "Pascal",
    ];

pub(super) fn bar(
    runtime: &ApplicationRuntime,
    tx: &Sender,
    lang: crate::i18n::UiLanguage,
) -> Result<(tk::menu::MenuBar, RecentMenus, LanguageMenu)> {
    let title = |k| crate::i18n::tr(lang, k).replace('&', "");
    let env = MenuEnvironment::default();
    env.set_window_environment(&runtime.window_environment());
    let bar = tk::menu::MenuBar::new(&env);
    bar.widget().set_name(Some("menuBar"))?;
    let submenu = |title: &str| -> Result<Menu> {
        let menu = Menu::new(&env)?;
        let item = MenuItem::new_with_label(title)?;
        item.set_submenu(Some(&menu))?;
        bar.shell().append(&item)?;
        item.widget().show_all()?;
        Ok(menu)
    };
    let section = |title: &str, entries: &[(&str, Command)]| -> Result {
        let menu = submenu(title)?;
        for &(label, command) in entries {
            let item = MenuItem::new_with_label(label)?;
            let tx = tx.clone();
            item.connect_activate(move |_| {
                let _ = tx.send(Box::new(command));
            });
            menu.shell().append(&item)?;
        }
        menu.widget().show_all()?;
        Ok(())
    };
    section(
        &title("menu.file"),
        &[
            ("New                     Ctrl+N", Ui::new_tab),
            ("Open…                 Ctrl+O", |ui| {
                ui.path_dialog("Open file")
            }),
            ("Open folder…", |ui| ui.path_dialog("Open folder")),
            ("Open project…", |ui| ui.path_dialog("Open project")),
            ("Save project as…", |ui| ui.path_dialog("Save project as")),
            ("Close folder", |ui| {
                ui.model.close_folder_project()?;
                ui.refresh_files()
            }),
            ("Save                     Ctrl+S", Ui::save),
            (&title("file.save_all").replace('\t', "        "), Ui::save_all),
            ("Save as…   Ctrl+Shift+S", |ui| ui.path_dialog("Save as")),
            ("Close                    Ctrl+W", Ui::close_tab),
            ("Exit                       Ctrl+Q", Ui::quit),
        ],
    )?;
    let file = bar.shell().items()[0]
        .get_submenu()
        .ok_or("Missing File menu")?;
    let recent = |key, index| -> Result<MenuItem> {
        let item = MenuItem::new_with_label(&format!("{}  ▸", title(key)))?;
        file.shell().insert(&item, index)?;
        item.widget().show_all()?;
        Ok(item)
    };
    let recents = RecentMenus {
        env: env.clone(),
        files: recent("file.recent", 6)?,
        folders: recent("file.recent_folders", 7)?,
    };
    section(
        &title("menu.edit"),
        &[
            ("Undo              Ctrl+Z", |ui| ui.undo(false)),
            ("Redo              Ctrl+Y", |ui| ui.undo(true)),
            ("Cut", |ui| {
                Ok(ui
                    .edit_view()
                    .emit_action(TextViewAction::CutClipboard, false)?)
            }),
            ("Copy", |ui| {
                Ok(ui
                    .edit_view()
                    .emit_action(TextViewAction::CopyClipboard, false)?)
            }),
            ("Paste", |ui| {
                let target = if ui.transcript.widget().is_focus() {
                    ui.prompt.widget().grab_focus()?;
                    &ui.prompt
                } else {
                    ui.edit_view()
                };
                Ok(target.emit_action(TextViewAction::PasteClipboard, false)?)
            }),
            ("Select all", |ui| {
                Ok(ui
                    .edit_view()
                    .emit_action(TextViewAction::SelectAll, true)?)
            }),
            ("Find and replace…", Ui::find_dialog),
            ("Go to line…", Ui::goto_line),
        ],
    )?;
    section(
        &title("menu.view"),
        &[
            ("Project", |ui| toggle(&ui.project)),
            ("Umbra Agent", |ui| toggle(&ui.assistant)),
            ("Line numbers", |ui| {
                let s = &mut ui.model.settings;
                s.show_line_numbers = !s.show_line_numbers;
                ui.page.gutter.widget().set_visible(s.show_line_numbers)?;
                ui.line_numbers()?;
                Ok(ui.model.save_settings()?)
            }),
            ("Model changes", Ui::review_changes),
        ],
    )?;
    let language = submenu(&title("menu.language"))?;
    let mut languages = LanguageMenu::default();
    for &name in LANGUAGES {
        languages.append(&language, name, tx)?;
    }
    language.widget().show_all()?;
    section(
        "Build",
        &[
            ("Build", Ui::build_project),
            ("Run", Ui::run_project),
            ("Stop", Ui::stop_project),
            ("Show output…", Ui::command_output),
            ("Build and Run Settings…", Ui::command_settings),
            ("Cargo Targets and Profiles…", Ui::cargo_settings),
        ],
    )?;
    section(
        &title("menu.agent"),
        &[
            ("Refresh models", Ui::refresh_models),
            ("Load model", |ui| ui.model_lifecycle(true)),
            ("Unload model", |ui| ui.model_lifecycle(false)),
            ("Compact conversation", Ui::compact_conversation),
            ("Clear", Ui::clear_conversation),
        ],
    )?;
    section(
        &title("menu.tools"),
        &[
            ("Documents…", Ui::documents_dialog),
            ("Preferences…", Ui::settings),
        ],
    )?;
    section(
        &title("menu.help"),
        &[("About Umbra", |ui| {
            let (w, root) = ui.dialog("About Umbra", 380, 150)?;
            label(
                &root,
                concat!(
                    "Umbra Code Editor ",
                    env!("CARGO_PKG_VERSION"),
                    "  ·  HexTk"
                ),
                true,
            )?;
            w.window().widget().show_all()?;
            Ok(())
        })],
    )?;
    Ok((bar, recents, languages))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_check_follows_document_without_triggering_a_manual_change() -> Result {
        let event_loop = tk::context::MainLoop::new(tk::context::MainContext::new());
        let (jobs, rx) = mpsc::channel();
        let tx = Sender {
            jobs,
            wake: event_loop.handle(),
            queued: Arc::new(AtomicBool::new(true)),
        };
        let menu = Menu::new(&MenuEnvironment::default())?;
        let mut languages = LanguageMenu::default();
        for name in ["Plain text", "Rust", "Python"] {
            languages.append(&menu, name, &tx)?;
        }
        for (language, index) in [("Rust", 1), ("Plain Text", 0), ("Python", 2)] {
            languages.select(language)?;
            for (i, (_, check)) in languages.items.iter().enumerate() {
                assert_eq!(check.get_active(), i == index);
            }
            assert!(rx.try_recv().is_err());
        }
        languages.items[1].1.item().activate()?;
        assert_eq!(rx.try_iter().count(), 1);
        Ok(())
    }

    #[test]
    fn gtk4_menu_stylesheets_parse_cleanly() {
        let light = include_str!("style.css");
        let dark = format!("{light}\n{}", include_str!("dark.css"));
        let provider = tk::css::CssProvider::new();
        provider
            .load_from_data(light, 0)
            .expect("light style.css must parse cleanly");
        provider
            .load_from_data(&dark, 0)
            .expect("dark.css must parse cleanly");
    }
}
