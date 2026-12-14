use super::*;
use tk::gdk_window::GdkGravity;
use tk::menu::{Menu, MenuEnvironment, MenuItem, SeparatorMenuItem};
use tk::text_view::TextViewAction;

pub(super) fn text_menus(
    runtime: &ApplicationRuntime,
    editor: &TextView,
    prompt: &TextView,
    transcript: &TextView,
) -> Result {
    use TextViewAction::{CopyClipboard, CutClipboard, PasteClipboard, SelectAll};
    let env = MenuEnvironment::default();
    env.set_window_environment(&runtime.window_environment());
    for view in [editor, prompt, transcript] {
        let menu = Menu::new(&env)?;
        menu.attach_to_widget(&view.widget(), None)?;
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
        } else {
            item("Paste into prompt", prompt, PasteClipboard)?;
        }
        menu.shell().append(&SeparatorMenuItem::new()?.menu_item())?;
        item("Select all", view, SelectAll)?;
        menu.widget().show_all()?;
        let weak = view.downgrade();
        view.widget().connect_specific_event(tk::widget::WidgetEventKind::ButtonPress, move |event| {
            if !event.event.triggers_context_menu() {
                return false;
            }
            let Some(view) = weak.upgrade() else { return false };
            let _ = view.widget().grab_focus();
            let selected = view.get_buffer().get_selection_bounds().selected;
            let _ = copy.widget().set_sensitive(selected);
            if let Some(cut) = &cut {
                let _ = cut.widget().set_sensitive(selected);
            }
            menu.popup_at_pointer(Some(&event.event)).is_ok()
        })?;
    }
    Ok(())
}

impl Ui {
    pub(super) fn dropdown(
        &mut self,
        button: Button,
        choices: Vec<String>,
        separator_at: usize,
        select: fn(&mut Ui, usize) -> Result,
    ) -> Result {
        let env = MenuEnvironment::default();
        env.set_window_environment(&self.runtime.window_environment());
        let popup = Menu::new(&env)?;
        for (i, title) in choices.iter().enumerate() {
            if i > 0 && i == separator_at {
                popup.shell().append(&SeparatorMenuItem::new()?.menu_item())?;
            }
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
    pub(super) fn tools_dialog(&mut self) -> Result {
        self.dropdown(
            self.tools.clone(),
            ToolExecutionMode::ALL
                .iter()
                .map(|m| m.label().to_owned())
                .collect(),
            0,
            |ui, i| {
                ui.model.settings.tool_execution_mode = ToolExecutionMode::from_index(i);
                ui.model.save_settings()?;
                ui.update_model()
            },
        )
    }
    pub(super) fn show_model_menu(&mut self, loaded: usize) -> Result {
        self.dropdown(
            self.model_button.clone(),
            self.models.iter().map(|m| m.id.clone()).collect(),
            loaded,
            |ui, i| {
                let model = ui.models.get(i).ok_or("Refresh the model list")?;
                ui.model
                    .settings
                    .set_active_model_key(Some(model.id.clone()));
                ui.model.save_settings()?;
                ui.update_model()
            },
        )
    }
}

type Command = fn(&mut Ui) -> Result;
pub(super) fn bar(
    runtime: &ApplicationRuntime,
    tx: &Sender,
    lang: crate::i18n::UiLanguage,
) -> Result<WidgetBox> {
    let title = |k| crate::i18n::tr(lang, k).replace('&', "");
    let env = MenuEnvironment::default();
    env.set_window_environment(&runtime.window_environment());
    let bar = WidgetBox::new(BoxOrientation::Horizontal, 2);
    bar.widget().set_name(Some("menuBar"))?;
    let submenu = |title: &str| -> Result<Menu> {
        let menu = Menu::new(&env)?;
        let popup = menu.clone();
        let item = Button::new(title);
        item.widget().set_name(Some("menuTitle"))?;
        item.widget().set_focus_on_click(false)?;
        menu.attach_to_widget(&item.widget(), None)?;
        let anchor = item.widget().downgrade();
        // The title of the open menu stays highlighted until the menu closes (including
        // when switched by hovering another menubar title).
        let open_title = anchor.clone();
        menu.connect_popped_up(move |_| {
            if let Some(w) = open_title.upgrade() {
                let _ = w.set_name(Some("openMenuTitle"));
            }
        });
        let title = anchor.clone();
        menu.shell().connect_deactivate(move |_| {
            if let Some(w) = title.upgrade() {
                let _ = w.set_name(Some("menuTitle"));
            }
        });
        item.connect_clicked(move |_| {
            if let Some(w) = anchor.upgrade() {
                let _ = w.set_name(Some("openMenuTitle"));
                if let Err(e) =
                    popup.popup_at_widget(&w, GdkGravity::SouthWest, GdkGravity::NorthWest)
                {
                    let _ = w.set_name(Some("menuTitle"));
                    eprintln!("{e}");
                }
            }
        })?;
        add(&bar, item, false)?;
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
            ("Save as…   Ctrl+Shift+S", |ui| ui.path_dialog("Save as")),
            ("Close                    Ctrl+W", Ui::close_tab),
            ("Exit                       Ctrl+Q", Ui::quit),
        ],
    )?;
    section(
        &title("menu.edit"),
        &[
            ("Undo", |ui| ui.undo(false)),
            ("Redo", |ui| ui.undo(true)),
            ("Cut", |ui| {
                Ok(ui.edit_view().emit_action(TextViewAction::CutClipboard, false)?)
            }),
            ("Copy", |ui| {
                Ok(ui.edit_view().emit_action(TextViewAction::CopyClipboard, false)?)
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
                Ok(ui.edit_view().emit_action(TextViewAction::SelectAll, true)?)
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
                ui.gutter.widget().set_visible(s.show_line_numbers)?;
                ui.line_numbers()?;
                Ok(ui.model.save_settings()?)
            }),
            ("Model changes", Ui::review_changes),
        ],
    )?;
    let language = submenu(&title("menu.language"))?;
    for name in [
        "Plain text",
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
    ] {
        let item = MenuItem::new_with_label(name)?;
        let tx = tx.clone();
        item.connect_activate(move |_| {
            let _ = tx.send(Box::new(move |ui| {
                ui.model
                    .active_document_mut()
                    .unwrap()
                    .set_manual_language(name.to_owned());
                ui.load_tab()
            }));
        });
        language.shell().append(&item)?;
    }
    language.widget().show_all()?;
    section(
        &title("menu.agent"),
        &[
            ("Select model…", Ui::model_dialog),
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
            w.widget().show_all()?;
            Ok(())
        })],
    )?;
    Ok(bar)
}

#[cfg(test)]
mod tests {
    use super::*;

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
