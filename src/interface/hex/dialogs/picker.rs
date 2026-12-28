use super::*;
use std::cell::RefCell;
use tk::{
    dialog::ResponseId,
    file_chooser::{FileChooserAction, FileChooserDesktopSettings, FileChooserNative, FileLocation},
    file_filter::{FileFilter, FilterMimeDatabase},
};

#[derive(Clone)]
pub(super) struct Picker {
    parent: tk::window::WeakWindow,
    clipboard: tk::text_view::TextViewClipboardServices,
    folder: PathBuf,
    tx: Sender,
}

impl Picker {
    pub(super) fn new(ui: &Ui, parent: &Window) -> Self {
        Self {
            parent: parent.downgrade(),
            clipboard: ui.clipboard.clone(),
            folder: ui.folder.clone(),
            tx: ui.tx.clone(),
        }
    }

    pub(super) fn in_folder(mut self, folder: &Path) -> Self {
        if folder.is_dir() {
            self.folder = folder.to_owned();
        }
        self
    }

    pub(super) fn prompt(
        &self,
        title: &str,
        action: FileChooserAction,
        apply: impl FnOnce(PathBuf) -> Result + 'static,
    ) {
        if let Err(e) = self.choose(title, action, None, apply) {
            let message = e.to_string();
            let _ = self.tx.send(Box::new(move |_| Err(message.into())));
        }
    }

    pub(super) fn choose(
        &self,
        title: &str,
        action: FileChooserAction,
        suggested: Option<&Path>,
        apply: impl FnOnce(PathBuf) -> Result + 'static,
    ) -> Result {
        self.choose_many(title, action, suggested, false, move |mut paths| {
            if let Some(path) = paths.drain(..).next() {
                apply(path)
            } else {
                Ok(())
            }
        })
    }

    pub(super) fn choose_many(
        &self,
        title: &str,
        action: FileChooserAction,
        suggested: Option<&Path>,
        multiple: bool,
        apply: impl FnOnce(Vec<PathBuf>) -> Result + 'static,
    ) -> Result {
        let Some(parent) = self.parent.upgrade() else {
            return Ok(());
        };
        let native = FileChooserNative::with_desktop(
            Some(title),
            Some(&parent),
            action,
            self.clipboard.context.clone(),
            FilterMimeDatabase::new(),
            FileChooserDesktopSettings {
                clipboard: Some(self.clipboard.clipboard.clone()),
                ..Default::default()
            },
        )?;
        native.native_dialog().set_modal(true)?;
        native.set_accept_label(Some(match action {
            FileChooserAction::Save => "Save",
            FileChooserAction::SelectFolder => "Select folder",
            _ => "Open",
        }));
        native.set_cancel_label(Some("Cancel"));
        let window = native.fallback_dialog().window();
        disarm_window_control_focus(&window);
        window.set_default_size(1080, 680);
        window.set_destroy_with_parent(true);
        let chooser = native.chooser();
        if multiple {
            chooser.set_select_multiple(true)?;
        }
        let dialog = native.fallback_dialog().dialog();
        pad(&dialog.get_vbox(), 10)?;
        if let Some(accept) = dialog.get_widget_for_response(ResponseId::ACCEPT) {
            accept.widget_state().set_name(Some("primary"))?;
        }
        chooser
            .places_sidebar()
            .widget()
            .set_margins(tk::widget_layout::WidgetMargins {
                right: 10,
                ..Default::default()
            });
        entry_menu(&chooser.search_entry(), &parent)?;
        let filter = |name: &str, patterns: &[&str]| -> Result {
            let filter = FileFilter::new();
            filter.set_name(Some(name));
            for p in patterns {
                filter.add_pattern(p);
            }
            chooser.add_filter(&filter)?;
            Ok(())
        };
        match title {
            "Open project" | "Save project as" => filter("Umbra projects", &["*.umbra"])?,
            "Attach image" => filter(
                "Images",
                &["*.png", "*.jpg", "*.jpeg", "*.gif", "*.bmp", "*.webp"],
            )?,
            _ => (),
        }
        if action != FileChooserAction::SelectFolder {
            filter("All files", &["*"])?;
        }
        let folder = suggested
            .and_then(Path::parent)
            .filter(|p| p.is_dir())
            .unwrap_or(&self.folder);
        native.set_current_folder(folder)?;
        if let Some(suggested) = suggested.filter(|p| p.exists()) {
            let _ = chooser.set_filename(suggested);
        }
        let tx = self.tx.clone();
        let apply = RefCell::new(Some(apply));
        let dialog_handle = native.clone();
        native.native_dialog().connect_response(move |(_, resp)| {
            let Some(apply) = apply.borrow_mut().take() else {
                return;
            };
            let accepted = *resp == ResponseId::ACCEPT;
            let result: std::result::Result<Vec<PathBuf>, tk::ToolkitError> = if accepted {
                if multiple {
                    dialog_handle.get_uris().and_then(|uris| {
                        let paths: Vec<PathBuf> = uris
                            .into_iter()
                            .filter_map(|u| FileLocation::from_uri(&u).ok().map(|l| l.path().to_path_buf()))
                            .collect();
                        if paths.is_empty() {
                            dialog_handle.get_filename().map(|p| p.into_iter().collect())
                        } else {
                            Ok(paths)
                        }
                    })
                } else {
                    dialog_handle.get_filename().map(|p| p.into_iter().collect())
                }
            } else {
                Ok(Vec::new())
            };
            let _ = dialog_handle.destroy();
            let result = match result {
                Ok(paths) if !paths.is_empty() => apply(paths),
                Ok(_) => Ok(()),
                Err(e) => Err(e.into()),
            };
            if let Err(e) = result {
                let message = e.to_string();
                let _ = tx.send(Box::new(move |_| Err(message.into())));
            }
        });
        native.show()?;
        if action != FileChooserAction::Save {
            let _ = window.set_focus(Some(&OwnedWidget::new(chooser.tree_view())));
        }
        Ok(())
    }
}

pub(super) fn entry_menu(entry: &Entry, parent: &Window) -> Result {
    use tk::menu::{Menu, MenuEnvironment, MenuItem, SeparatorMenuItem};
    let env = MenuEnvironment::default();
    env.set_window_environment(&parent.environment());
    let menu = Menu::new(&env)?;
    menu.attach_to_widget(&entry.widget(), None)?;
    menu::history_items(&menu, field_history::entry(entry)?)?;
    let item = |title: &str,
                f: fn(&Entry) -> std::result::Result<(), tk::ToolkitError>|
     -> Result<MenuItem> {
        let item = MenuItem::new_with_label(title)?;
        let weak = entry.downgrade();
        item.connect_activate(move |_| {
            if let Some(entry) = weak.upgrade() {
                let _ = entry.widget().grab_focus();
                let _ = f(&entry);
            }
        });
        menu.shell().append(&item)?;
        Ok(item)
    };
    let cut = item("Cut", Entry::cut_clipboard)?;
    let copy = item("Copy", Entry::copy_clipboard)?;
    item("Paste", Entry::paste_clipboard)?;
    menu.shell()
        .append(&SeparatorMenuItem::new()?.menu_item())?;
    item("Select all", |e| {
        e.editable().select_region(0, None);
        Ok(())
    })?;
    menu.widget().show_all()?;
    let weak = entry.downgrade();
    entry.widget().connect_specific_event(
        tk::widget::WidgetEventKind::ButtonPress,
        move |event| {
            if !is_context_menu_event(&event.event) {
                return false;
            }
            let Some(entry) = weak.upgrade() else {
                return false;
            };
            let _ = entry.widget().grab_focus();
            let selected =
                entry.get_visibility() && entry.editable().get_selection_bounds().selected;
            let _ = cut.widget().set_sensitive(selected);
            let _ = copy.widget().set_sensitive(selected);
            menu.popup_at_pointer(Some(&event.event)).is_ok()
        },
    )?;
    Ok(())
}
