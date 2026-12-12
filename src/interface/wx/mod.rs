mod agent_panel;
mod dialogs;
mod editor;
mod main_window;
mod menu;
mod project_tree;
mod progress_view;
mod report_view;
mod selection_toolbar;
mod tabs;
mod text_undo;
mod validation_panel;

use crate::agent::{AgentClient, ModelInfo};
use crate::app::AppModel;
use crate::settings::UiAppearance;
use crate::tools::{self, ImageAttachment};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Mutex,
};
use std::thread;
use wxdragon::dc::BlitConfig;
use wxdragon::prelude::*;
use wxdragon::widgets::button::ButtonBitmapPosition;

#[derive(Debug, Clone, Copy)]
pub struct UiPalette {
    pub is_dark: bool,
    pub window_bg: Colour,
    pub panel_bg: Colour,
    pub surface_bg: Colour,
    pub tab_bar_bg: Colour,
    pub tab_active_bg: Colour,
    pub tab_inactive_bg: Colour,
    pub text_fg: Colour,
    pub muted_fg: Colour,
}

impl UiPalette {
    pub fn light() -> Self {
        Self {
            is_dark: false,
            window_bg: Colour::rgb(245, 245, 246),
            panel_bg: Colour::rgb(238, 239, 242),
            surface_bg: Colour::rgb(255, 255, 255),
            tab_bar_bg: Colour::rgb(228, 230, 234),
            tab_active_bg: Colour::rgb(255, 255, 255),
            tab_inactive_bg: Colour::rgb(220, 222, 227),
            text_fg: Colour::rgb(30, 32, 36),
            muted_fg: Colour::rgb(96, 102, 112),
        }
    }

    pub fn dark() -> Self {
        Self {
            is_dark: true,
            window_bg: Colour::rgb(30, 31, 34),
            panel_bg: Colour::rgb(37, 39, 43),
            surface_bg: Colour::rgb(26, 27, 30),
            tab_bar_bg: Colour::rgb(24, 25, 28),
            tab_active_bg: Colour::rgb(46, 49, 56),
            tab_inactive_bg: Colour::rgb(32, 34, 38),
            text_fg: Colour::rgb(232, 234, 238),
            muted_fg: Colour::rgb(156, 162, 174),
        }
    }

    pub fn for_appearance(appearance: UiAppearance) -> Self {
        match appearance {
            UiAppearance::Dark => Self::dark(),
            UiAppearance::Light => Self::light(),
            UiAppearance::System => {
                // Respect GTK_THEME dark preference on Linux when using System appearance.
                let is_dark = std::env::var("GTK_THEME")
                    .ok()
                    .is_some_and(|t| t.to_ascii_lowercase().contains("dark"));
                if is_dark {
                    Self::dark()
                } else {
                    Self::light()
                }
            }
        }
    }
}

pub fn run(model: AppModel) -> Result<(), Box<dyn std::error::Error>> {
    main_window::run(Arc::new(Mutex::new(model)))
}

/// Enumerates installed monospace fonts using fontconfig (`fc-list :mono family`) on Linux,
/// merged with sensible fallback families.
pub fn discover_monospace_fonts() -> Vec<String> {
    let mut set = BTreeSet::new();
    for fallback in [
        "Monospace",
        "DejaVu Sans Mono",
        "Liberation Mono",
        "Ubuntu Sans Mono",
        "Ubuntu Mono",
        "JetBrains Mono",
        "Fira Code",
        "Cascadia Mono",
        "Consolas",
    ] {
        set.insert(fallback.to_owned());
    }
    if cfg!(target_os = "linux") {
        if let Ok(out) = Command::new("fc-list")
            .args([":mono", "family"])
            .stderr(Stdio::null())
            .output()
        {
            if out.status.success() {
                let stdout = String::from_utf8_lossy(&out.stdout);
                for line in stdout.lines() {
                    for family in line.split(',') {
                        let name = family.trim();
                        if !name.is_empty() && !name.eq_ignore_ascii_case("fixedsys") {
                            set.insert(name.to_owned());
                        }
                    }
                }
            }
        }
    }
    let mut list: Vec<String> = set.into_iter().collect();
    // Put "Monospace" first for easy selection.
    if let Some(pos) = list.iter().position(|f| f == "Monospace") {
        let m = list.remove(pos);
        list.insert(0, m);
    }
    list
}

pub fn parse_colour(hex: &str, fallback: Colour) -> Colour {
    let raw = hex.trim().trim_start_matches('#');
    if raw.len() != 6 {
        return fallback;
    }
    let Ok(n) = u32::from_str_radix(raw, 16) else {
        return fallback;
    };
    Colour::rgb(((n >> 16) & 0xff) as u8, ((n >> 8) & 0xff) as u8, (n & 0xff) as u8)
}

pub fn colour_to_hex(c: Colour) -> String {
    format!("#{:02X}{:02X}{:02X}", c.r, c.g, c.b)
}

pub fn make_font(face: &str, size: i32, bold: bool, italic: bool, monospace: bool) -> Option<Font> {
    let mut builder = Font::builder()
        .with_point_size(size.max(4))
        .with_family(if monospace {
            FontFamily::Modern
        } else {
            FontFamily::Default
        })
        .with_weight(if bold { FontWeight::Bold } else { FontWeight::Normal })
        .with_style(if italic { FontStyle::Italic } else { FontStyle::Normal });

    let trimmed = face.trim();
    if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("fixedsys") {
        let resolved = if cfg!(target_os = "linux")
            && monospace
            && !trimmed.contains(',')
            && !trimmed.to_ascii_lowercase().contains("monospace")
        {
            format!("{trimmed}, Monospace")
        } else {
            trimmed.to_owned()
        };
        builder = builder.with_face_name(&resolved);
    } else if cfg!(target_os = "linux") && monospace {
        builder = builder.with_face_name("Monospace");
    }

    builder.build()
}

pub fn show_error(parent: &dyn WxWidget, message: &str) {
    MessageDialog::builder(parent, message, "Umbra")
        .with_style(MessageDialogStyle::OK | MessageDialogStyle::IconError)
        .build()
        .show_modal();
}

pub fn show_localized_error(parent: &dyn WxWidget, lang: crate::settings::UiLanguage, raw: &str) {
    let translated = crate::i18n::translate_error(lang, raw);
    show_error(parent, &translated);
}

/// Applies Light/Dark palette colors cleanly to a dialog and its top-level surfaces.
pub fn style_dialog_surface(dialog: &Dialog, palette: UiPalette) {
    dialog.set_background_color(palette.window_bg);
    dialog.set_foreground_color(palette.text_fg);
    dialog.refresh(true, None);
}

pub fn style_panel_surface(panel: &Panel, palette: UiPalette) {
    panel.set_background_color(palette.panel_bg);
    panel.set_foreground_color(palette.text_fg);
    panel.refresh(true, None);
}

/// Centers a dialog on its parent window while clamping it strictly inside the active screen bounds.
pub fn center_dialog_on_parent(dialog: &Dialog, parent: &dyn WxWidget) {
    let p_pos = parent.get_position();
    let p_size = parent.get_size();
    let d_size = dialog.get_size();
    let (sw, sh) = ScreenDC::new().get_size();
    let max_x = (sw - d_size.width - 12).max(12);
    let max_y = (sh - d_size.height - 40).max(12);
    let desired_x = p_pos.x + (p_size.width - d_size.width) / 2;
    let desired_y = p_pos.y + (p_size.height - d_size.height) / 2;
    dialog.move_window(desired_x.clamp(12, max_x), desired_y.clamp(12, max_y));
}

pub fn show_info(parent: &dyn WxWidget, title: &str, message: &str) {
    MessageDialog::builder(parent, message, title)
        .with_style(MessageDialogStyle::OK | MessageDialogStyle::IconInformation)
        .build()
        .show_modal();
}

pub fn show_about_dialog(parent: &dyn WxWidget) {
    let msg = format!(
        "Umbra Code Editor {}\n\nNative Rust + wxDragon GTK3 code editor with CodeGraph structural indexing, hybrid Project Embeddings, local ChromaDB Knowledge Base, Validation Findings, and local AI support (Unsloth Studio, Strata, llama.cpp).\n\n100% safe Rust UI · Built for Linux.",
        env!("CARGO_PKG_VERSION")
    );
    show_info(parent, "About Umbra Code Editor", &msg);
}

/// Shows a 0–100 numeric progress dialog with Cancel while loading a model on a background worker.
pub fn show_model_load_dialog(
    parent: &dyn WxWidget,
    client: AgentClient,
    model: ModelInfo,
) -> Result<String, String> {
    let dialog = Dialog::builder(parent, &format!("Loading {}", model.id))
        .with_style(DialogStyle::Caption | DialogStyle::StayOnTop)
        .with_size(440, 150)
        .build();
    let root = BoxSizer::builder(Orientation::Vertical).build();
    let status_lbl = StaticText::builder(&dialog)
        .with_label(&format!("Preparing {}… (0%)", model.id))
        .build();
    let gauge = Gauge::builder(&dialog).with_range(100).build();
    gauge.set_value(5);
    let cancel_btn = Button::builder(&dialog).with_id(ID_CANCEL).with_label("Cancel").build();

    let btn_row = BoxSizer::builder(Orientation::Horizontal).build();
    btn_row.add_stretch_spacer(1);
    btn_row.add(&cancel_btn, 0, SizerFlag::AlignCenterVertical, 0);

    root.add(&status_lbl, 0, SizerFlag::Expand | SizerFlag::All, 10);
    root.add(&gauge, 0, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right, 10);
    root.add_sizer(&btn_row, 0, SizerFlag::Expand | SizerFlag::All, 10);
    dialog.set_sizer(root, true);
    center_dialog_on_parent(&dialog, parent);

    let cancel = Arc::new(AtomicBool::new(false));
    {
        let cancel = cancel.clone();
        cancel_btn.on_click(move |_| {
            cancel.store(true, Ordering::Relaxed);
            status_lbl.set_label("Cancelling…");
        });
    }

    let (res_tx, res_rx) = mpsc::channel::<Result<String, String>>();
    let cancel_bg = cancel.clone();
    let dlg_ref = dialog;
    let lbl_ref = status_lbl;
    let gauge_ref = gauge;
    thread::spawn(move || {
        let outcome = client
            .load_model(&model, &cancel_bg, |pct, msg| {
                let text = format!("{msg} ({pct}%)");
                let pct_i = pct as i32;
                wxdragon::call_after(Box::new(move || {
                    if dlg_ref.is_valid() {
                        lbl_ref.set_label(&text);
                        gauge_ref.set_value(pct_i.clamp(0, 100));
                    }
                }));
                wxdragon::wake_up_idle();
            })
            .map_err(|e| e.to_string());
        let _ = res_tx.send(outcome);
        wxdragon::call_after(Box::new(move || {
            if dlg_ref.is_valid() {
                dlg_ref.end_modal(ID_OK);
            }
        }));
        wxdragon::wake_up_idle();
    });

    dialog.show_modal();
    dialog.destroy();
    res_rx
        .try_recv()
        .unwrap_or_else(|_| Err("Model load cancelled.".to_owned()))
}

pub fn confirm_yes_no(parent: &dyn WxWidget, title: &str, message: &str) -> bool {
    MessageDialog::builder(parent, message, title)
        .with_style(MessageDialogStyle::YesNo | MessageDialogStyle::IconWarning)
        .build()
        .show_modal()
        == ID_YES
}

pub fn confirm_yes_no_cancel(parent: &dyn WxWidget, title: &str, message: &str) -> i32 {
    MessageDialog::builder(parent, message, title)
        .with_style(
            MessageDialogStyle::YesNo | MessageDialogStyle::Cancel | MessageDialogStyle::IconWarning,
        )
        .build()
        .show_modal()
}

pub fn prompt_text(parent: &dyn WxWidget, title: &str, prompt: &str, initial: &str) -> Option<String> {
    let dialog = TextEntryDialog::builder(parent, prompt, title)
        .with_default_value(initial)
        .build();
    if dialog.show_modal() == ID_OK {
        dialog.get_value()
    } else {
        None
    }
}

fn all_files_wildcard() -> &'static str {
    if cfg!(windows) {
        "All files (*.*)|*.*"
    } else {
        "All files (*)|*"
    }
}

// --- Remembered dialog locations ---

thread_local! {
    static DIALOG_DIRS: std::cell::RefCell<std::collections::HashMap<String, PathBuf>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
    static DIALOG_DIR_LISTENER: std::cell::RefCell<Option<std::rc::Rc<dyn Fn(&str, &Path)>>> =
        const { std::cell::RefCell::new(None) };
}

/// Seeds the remembered locations (from settings) and sets what to call when one changes.
pub fn init_dialog_dirs(dirs: std::collections::HashMap<String, PathBuf>, on_change: std::rc::Rc<dyn Fn(&str, &Path)>) {
    DIALOG_DIRS.with(|d| *d.borrow_mut() = dirs);
    DIALOG_DIR_LISTENER.with(|l| *l.borrow_mut() = Some(on_change));
}

/// Where a dialog of `kind` should start: its last location if it still exists.
fn dialog_dir(kind: &str) -> String {
    DIALOG_DIRS.with(|d| {
        d.borrow()
            .get(kind)
            .filter(|p| p.is_dir())
            .map(|p| p.display().to_string())
            .unwrap_or_default()
    })
}

/// Remembers `dir` for dialogs of `kind`.
fn remember_dialog_dir(kind: &str, dir: &Path) {
    if !dir.is_dir() {
        return;
    }
    let changed = DIALOG_DIRS.with(|d| d.borrow_mut().insert(kind.to_owned(), dir.to_path_buf()).as_deref() != Some(dir));
    if changed {
        let listener = DIALOG_DIR_LISTENER.with(|l| l.borrow().clone());
        if let Some(f) = listener {
            f(kind, dir);
        }
    }
}

/// Remembers the folder of a chosen file and returns the file.
fn remember_file(kind: &str, path: Option<PathBuf>) -> Option<PathBuf> {
    if let Some(dir) = path.as_deref().and_then(Path::parent) {
        remember_dialog_dir(kind, dir);
    }
    path
}

pub fn pick_open_file(parent: &dyn WxWidget) -> Option<PathBuf> {
    let wildcard = format!(
        "Source files (*.rs;*.py;*.c;*.cpp;*.h;*.hpp;*.cs;*.java;*.js;*.ts;*.json;*.toml;*.yaml;*.html;*.css;*.md;*.pas;*.sh)|*.rs;*.py;*.c;*.cpp;*.h;*.hpp;*.cs;*.java;*.js;*.ts;*.json;*.toml;*.yaml;*.yml;*.html;*.css;*.md;*.pas;*.sh;*.cmake|{}",
        all_files_wildcard()
    );
    let dialog = FileDialog::builder(parent)
        .with_message("Open source file")
        .with_default_dir(&dialog_dir("file"))
        .with_wildcard(&wildcard)
        .with_style(FileDialogStyle::Open | FileDialogStyle::FileMustExist)
        .build();
    if dialog.show_modal() == ID_OK {
        remember_file("file", dialog.get_path().map(PathBuf::from))
    } else {
        None
    }
}

pub fn pick_open_umbra_project(parent: &dyn WxWidget) -> Option<PathBuf> {
    let wildcard = format!("Umbra Project (*.umbra)|*.umbra|{}", all_files_wildcard());
    let dialog = FileDialog::builder(parent)
        .with_message("Open Umbra Project (.umbra)")
        .with_default_dir(&dialog_dir("project"))
        .with_wildcard(&wildcard)
        .with_style(FileDialogStyle::Open | FileDialogStyle::FileMustExist)
        .build();
    if dialog.show_modal() == ID_OK {
        remember_file("project", dialog.get_path().map(PathBuf::from))
    } else {
        None
    }
}

pub fn pick_save_umbra_project(parent: &dyn WxWidget, suggested: &str) -> Option<PathBuf> {
    let wildcard = format!("Umbra Project (*.umbra)|*.umbra|{}", all_files_wildcard());
    let dialog = FileDialog::builder(parent)
        .with_message("Save Umbra Project (.umbra)")
        .with_default_dir(&dialog_dir("project"))
        .with_default_file(suggested)
        .with_wildcard(&wildcard)
        .with_style(FileDialogStyle::Save | FileDialogStyle::OverwritePrompt)
        .build();
    if dialog.show_modal() == ID_OK {
        remember_file("project", dialog.get_path().map(PathBuf::from))
    } else {
        None
    }
}

pub fn pick_save_file(parent: &dyn WxWidget, suggested: &str) -> Option<PathBuf> {
    let dialog = FileDialog::builder(parent)
        .with_message("Save source file")
        .with_default_dir(&dialog_dir("file"))
        .with_default_file(suggested)
        .with_wildcard(all_files_wildcard())
        .with_style(FileDialogStyle::Save | FileDialogStyle::OverwritePrompt)
        .build();
    if dialog.show_modal() == ID_OK {
        remember_file("file", dialog.get_path().map(PathBuf::from))
    } else {
        None
    }
}

pub fn pick_folder(parent: &dyn WxWidget) -> Option<PathBuf> {
    let dialog = DirDialog::builder(parent, "Select project folder", &dialog_dir("folder")).build();
    if dialog.show_modal() == ID_OK {
        let path = dialog.get_path().map(PathBuf::from);
        if let Some(p) = &path {
            remember_dialog_dir("folder", p);
        }
        path
    } else {
        None
    }
}

pub fn copy_to_clipboard(text: &str) -> bool {
    Clipboard::get().set_text(text)
}

pub fn read_clipboard_text() -> Option<String> {
    Clipboard::get().get_text()
}

pub fn pick_image_file(parent: &dyn WxWidget) -> Option<PathBuf> {
    let wildcard = format!(
        "Image files (*.png;*.jpg;*.jpeg;*.webp;*.gif;*.bmp)|*.png;*.jpg;*.jpeg;*.webp;*.gif;*.bmp|{}",
        all_files_wildcard()
    );
    let dialog = FileDialog::builder(parent)
        .with_message("Attach image to agent")
        .with_default_dir(&dialog_dir("image"))
        .with_wildcard(&wildcard)
        .with_style(FileDialogStyle::Open | FileDialogStyle::FileMustExist)
        .build();
    if dialog.show_modal() == ID_OK {
        remember_file("image", dialog.get_path().map(PathBuf::from))
    } else {
        None
    }
}

pub fn read_clipboard_image() -> Option<ImageAttachment> {
    let clipboard = Clipboard::get();
    if let Some(_locker) = clipboard.locker() {
        if clipboard.is_format_supported(DataFormat::BITMAP) {
            let empty = Bitmap::null_bitmap();
            let data = BitmapDataObject::new(&empty);
            if clipboard.get_data(&data) {
                if let Some(bmp) = data.get_bitmap() {
                    let w = bmp.get_width();
                    let h = bmp.get_height();
                    if w > 0 && h > 0 {
                        if let Some(rgba) = bmp.get_rgba_data() {
                            if let Ok(att) =
                                ImageAttachment::from_rgba("clipboard.png", &rgba, w as u32, h as u32)
                            {
                                return Some(att);
                            }
                        }
                    }
                }
            }
        }
        if clipboard.is_format_supported(DataFormat::FILENAME) {
            let data = FileDataObject::new();
            if clipboard.get_data(&data) {
                for raw in data.get_files() {
                    let path = PathBuf::from(raw);
                    if path.is_file() && tools::is_image_path(&path) {
                        if let Ok(att) = ImageAttachment::from_file(&path) {
                            return Some(att);
                        }
                    }
                }
            }
        }
    }

    if cfg!(target_os = "linux") {
        for (cmd, args, mime, label) in [
            ("wl-paste", &["--no-newline", "--type", "image/png"][..], "image/png", "clipboard.png"),
            ("wl-paste", &["--no-newline", "--type", "image/jpeg"][..], "image/jpeg", "clipboard.jpg"),
            ("xclip", &["-selection", "clipboard", "-t", "image/png", "-o"][..], "image/png", "clipboard.png"),
        ] {
            if let Ok(out) = Command::new(cmd).args(args).stderr(Stdio::null()).output() {
                if out.status.success() && !out.stdout.is_empty() {
                    if let Ok(att) = ImageAttachment::from_bytes(label, mime, &out.stdout) {
                        return Some(att);
                    }
                }
            }
        }
    }

    None
}

/// None denies, Some(false) grants this task, Some(true) remembers for this project.
pub fn confirm_directory_access(parent: &dyn WxWidget, path: &Path, reason: &str, can_remember: bool) -> Option<bool> {
    let dialog = Dialog::builder(parent, "Allow directory access for this project?")
        .with_style(DialogStyle::DefaultDialogStyle | DialogStyle::ResizeBorder)
        .with_size(640, 340).build();
    let root = BoxSizer::builder(Orientation::Vertical).build();
    let description = StaticText::builder(&dialog)
        .with_label("Allow the AI to edit files in this directory and its subdirectories?\n\
            Allow once lasts for the current task. Always allow applies only to the current project.\n\
            Shell commands still follow the Tools execution mode.")
        .build();
    description.wrap(590);
    let details = TextCtrl::builder(&dialog)
        .with_style(TextCtrlStyle::MultiLine | TextCtrlStyle::ReadOnly)
        .with_value(&format!("Directory: {}\n\nReason: {reason}", path.display())).build();
    let row = BoxSizer::builder(Orientation::Horizontal).build();
    let deny = Button::builder(&dialog).with_id(ID_CANCEL).with_label("Deny").build();
    let once = Button::builder(&dialog).with_id(ID_OK).with_label("Allow once").build();
    let always = Button::builder(&dialog).with_id(ID_YES).with_label("Always allow for this project").build();
    always.enable(can_remember);
    deny.on_click(move |_| dialog.end_modal(ID_CANCEL));
    once.on_click(move |_| dialog.end_modal(ID_OK));
    always.on_click(move |_| dialog.end_modal(ID_YES));
    row.add_stretch_spacer(1);
    row.add(&deny, 0, SizerFlag::Right, 8);
    row.add(&once, 0, SizerFlag::Right, 8);
    row.add(&always, 0, SizerFlag::AlignCenterVertical, 0);
    root.add(&description, 0, SizerFlag::Expand | SizerFlag::All, 10);
    root.add(&details, 1, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right, 10);
    root.add_sizer(&row, 0, SizerFlag::Expand | SizerFlag::All, 10);
    dialog.set_sizer(root, true);
    center_dialog_on_parent(&dialog, parent);
    let result = dialog.show_modal();
    dialog.destroy();
    match result { ID_OK => Some(false), ID_YES if can_remember => Some(true), _ => None }
}

pub fn confirm_tool_permission(parent: &dyn WxWidget, name: &str, args: &serde_json::Value) -> bool {
    let pretty = serde_json::to_string_pretty(args).unwrap_or_else(|_| args.to_string());
    let summary = if pretty.len() > 800 {
        format!("{}…\n[truncated]", &pretty[..800])
    } else {
        pretty
    };
    let message = format!(
        "The AI agent requests permission to run a tool:\n\nTool: {name}\n\nArguments:\n{summary}\n\nAllow this action?"
    );
    MessageDialog::builder(parent, &message, "Allow AI Tool Execution?")
        .with_style(MessageDialogStyle::YesNo | MessageDialogStyle::IconQuestion)
        .build()
        .show_modal()
        == ID_YES
}

pub fn capture_window_png(frame: &Frame, save_path: &Path) -> Result<(u32, u32, ImageAttachment), String> {
    let size = frame.get_client_size();
    let w = size.width.max(1);
    let h = size.height.max(1);

    let mut bmp = Bitmap::new(w, h).ok_or_else(|| "Failed to allocate screenshot bitmap.".to_owned())?;
    {
        let src = ClientDC::new(frame);
        let mut dst = MemoryDC::new();
        dst.select_object(&mut bmp);
        let ok = dst.blit(&src, BlitConfig::new(0, 0, w, h, 0, 0));
        if !ok {
            let win_src = WindowDC::new(frame);
            let _ = dst.blit(&win_src, BlitConfig::new(0, 0, w, h, 0, 0));
        }
    }

    if let Some(rgba) = bmp.get_rgba_data() {
        let non_empty = rgba.chunks_exact(4).any(|px| px[0] != 0 || px[1] != 0 || px[2] != 0);
        if non_empty {
            let png = tools::encode_rgba_png(&rgba, w as u32, h as u32)?;
            fs::write(save_path, &png).map_err(|e| format!("Failed to save screenshot: {e}"))?;
            let att = ImageAttachment::from_rgba(
                save_path.file_name().and_then(|v| v.to_str()).unwrap_or("umbra.png"),
                &rgba,
                w as u32,
                h as u32,
            )?;
            return Ok((w as u32, h as u32, att));
        }
    }

    capture_linux_screenshot(save_path, true)
}

pub fn capture_screen_png(save_path: &Path) -> Result<(u32, u32, ImageAttachment), String> {
    if !cfg!(target_os = "linux") {
        let screen = ScreenDC::new();
        let (sw, sh) = screen.get_size();
        let w = sw.max(1);
        let h = sh.max(1);
        let mut bmp = Bitmap::new(w, h).ok_or_else(|| "Failed to allocate screen bitmap.".to_owned())?;
        {
            let mut dst = MemoryDC::new();
            dst.select_object(&mut bmp);
            dst.blit(&screen, BlitConfig::new(0, 0, w, h, 0, 0));
        }
        let rgba = bmp.get_rgba_data().ok_or_else(|| "Failed to read screen pixels.".to_owned())?;
        let png = tools::encode_rgba_png(&rgba, w as u32, h as u32)?;
        fs::write(save_path, &png).map_err(|e| format!("Failed to save screenshot: {e}"))?;
        let att = ImageAttachment::from_rgba(
            save_path.file_name().and_then(|v| v.to_str()).unwrap_or("screen.png"),
            &rgba,
            w as u32,
            h as u32,
        )?;
        return Ok((w as u32, h as u32, att));
    }

    capture_linux_screenshot(save_path, false)
}

fn capture_linux_screenshot(save_path: &Path, active_window: bool) -> Result<(u32, u32, ImageAttachment), String> {
    // On GNOME 41+ Wayland, org.gnome.Shell.Screenshot is restricted; use XDG Screenshot Portal first.
    if crate::wayland_input::is_wayland_session() {
        if crate::wayland_input::capture_portal_screenshot(save_path, None, None).is_ok()
            && save_path.is_file()
        {
            let att = ImageAttachment::from_file(save_path)?;
            return Ok((0, 0, att));
        }
    }

    let path_str = save_path.to_string_lossy().into_owned();
    let method = if active_window {
        "org.gnome.Shell.Screenshot.ScreenshotWindow"
    } else {
        "org.gnome.Shell.Screenshot.Screenshot"
    };
    let gdbus_args: Vec<&str> = if active_window {
        vec![
            "call", "--session",
            "--dest", "org.gnome.Shell.Screenshot",
            "--object-path", "/org/gnome/Shell/Screenshot",
            "--method", method,
            "true", "false", "false", &path_str,
        ]
    } else {
        vec![
            "call", "--session",
            "--dest", "org.gnome.Shell.Screenshot",
            "--object-path", "/org/gnome/Shell/Screenshot",
            "--method", method,
            "false", "false", &path_str,
        ]
    };

    let candidates: &[(&str, Vec<&str>)] = &[
        ("gdbus", gdbus_args),
        ("gnome-screenshot", if active_window { vec!["-w", "-f", &path_str] } else { vec!["-f", &path_str] }),
        ("grim", vec![&path_str]),
        ("scrot", if active_window { vec!["-u", &path_str] } else { vec![&path_str] }),
    ];

    for (cmd, args) in candidates {
        if let Ok(out) = Command::new(cmd).args(args).stdout(Stdio::null()).stderr(Stdio::null()).status() {
            if out.success() && save_path.is_file() {
                let att = ImageAttachment::from_file(save_path)?;
                return Ok((0, 0, att));
            }
        }
    }

    if crate::wayland_input::capture_portal_screenshot(save_path, None, None).is_ok()
        && save_path.is_file()
    {
        let att = ImageAttachment::from_file(save_path)?;
        return Ok((0, 0, att));
    }

    Err("Could not capture screenshot on this session (tried XDG Screenshot Portal, wxDC, GNOME Screenshot D-Bus, gnome-screenshot, grim, scrot).".into())
}

pub fn load_yaru_icon(category: &str, name: &str, size: i32, color_hex: &str) -> Option<BitmapBundle> {
    let candidates = [
        format!("/usr/share/icons/Yaru/scalable/{category}/{name}.svg"),
        format!("/usr/share/icons/Adwaita/scalable/{category}/{name}.svg"),
    ];
    for path in candidates {
        if let Ok(raw) = fs::read_to_string(&path) {
            let tinted = raw
                .replace("fill=\"gray\"", &format!("fill=\"{color_hex}\""))
                .replace("fill=\"#808080\"", &format!("fill=\"{color_hex}\""))
                .replace("fill=\"#2e3436\"", &format!("fill=\"{color_hex}\""));
            if let Some(bundle) = BitmapBundle::from_svg_text(&tinted, Size::new(size, size)) {
                return Some(bundle);
            }
        }
    }
    None
}

pub fn apply_yaru_icon(btn: &Button, category: &str, name: &str, tooltip: &str, icon_only: bool) -> bool {
    btn.set_tooltip(tooltip);
    let Some(normal) = load_yaru_icon(category, name, 16, "#3D3D3D") else {
        return false;
    };
    if icon_only {
        btn.set_label("");
    }
    btn.set_bitmap_bundle(&normal, ButtonBitmapPosition::Left);
    if let Some(disabled) = load_yaru_icon(category, name, 16, "#9E9E9E") {
        btn.set_bitmap_bundle_disabled(&disabled);
    }
    true
}
