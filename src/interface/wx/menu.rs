use crate::app::AppModel;
use crate::i18n::tr;
use crate::theme_store::{canonical_key_for_language, ThemeStore};
use wxdragon::prelude::*;

pub const ID_FILE_NEW: Id = 1000;
pub const ID_FILE_OPEN: Id = 1001;
pub const ID_FILE_OPEN_FOLDER: Id = 1008;
pub const ID_FILE_OPEN_PROJECT: Id = 1009;
pub const ID_FILE_CLOSE_FOLDER: Id = 1012;
pub const ID_FILE_SAVE: Id = 1002;
pub const ID_FILE_SAVE_ALL: Id = 1013;
pub const ID_FILE_SAVE_AS: Id = 1003;
pub const ID_FILE_SAVE_PROJECT: Id = 1010;
pub const ID_FILE_CLOSE: Id = 1004;
pub const ID_FILE_CLOSE_ALL: Id = 1011;
pub const ID_FILE_PROJECT: Id = 1005;
pub const ID_FILE_EXIT: Id = 1006;
pub const ID_FILE_BOILERPLATE: Id = 1007;

pub const ID_EDIT_UNDO: Id = 1100;
pub const ID_EDIT_REDO: Id = 1101;
pub const ID_EDIT_CUT: Id = 1102;
pub const ID_EDIT_COPY: Id = 1103;
pub const ID_EDIT_PASTE: Id = 1104;
pub const ID_EDIT_SELECT_ALL: Id = 1105;
pub const ID_EDIT_FIND: Id = 1106;
pub const ID_EDIT_REPLACE: Id = 1107;
pub const ID_EDIT_GOTO_LINE: Id = 1108;

pub const ID_VIEW_TOGGLE_AGENT: Id = 1150;
pub const ID_VIEW_LINE_NUMBERS: Id = 1152;
pub const ID_VIEW_TOGGLE_PROJECT: Id = 1153;
pub const ID_VIEW_TOGGLE_VALIDATION: Id = 1154;

pub const ID_TOOLS_PREFERENCES: Id = 1160;
pub const ID_TOOLS_IGNORE_LIST: Id = 1161;
pub const ID_TOOLS_VALIDATE: Id = 1162;
pub const ID_TOOLS_DOCUMENTS: Id = 1163;

pub const ID_AI_REFRESH_MODELS: Id = 1170;
pub const ID_AI_CLEAR_HISTORY: Id = 1171;
pub const ID_AI_EXPLAIN: Id = 1172;
pub const ID_AI_REFACTOR: Id = 1173;
pub const ID_AI_FIX: Id = 1174;
pub const ID_AI_DOCUMENT: Id = 1175;
pub const ID_AI_LOAD_MODEL: Id = 1176;
pub const ID_AI_STOP_MODEL: Id = 1177;

pub const ID_HELP_ABOUT: Id = 1190;

pub const ID_RECENT_BASE: Id = 1200;
pub const MAX_RECENT_MENU: Id = 20;
pub const ID_RECENT_FOLDER_BASE: Id = 1230;

pub const ID_LANG_BASE: Id = 1300;
pub const ID_THEME_VARIANT_BASE: Id = 1400;

/// Built-in languages displayed in the Language menu (checked to reflect active document).
pub const MENU_LANGUAGES: &[&str] = &[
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
];

/// Returns the list of named theme variants available for the Language menu.
pub fn menu_theme_variants(language: &str) -> Vec<(String, String)> {
    let Some(store) = ThemeStore::discover() else {
        return Vec::new();
    };
    let Ok(choices) = store.list_all_themes(language) else {
        return Vec::new();
    };
    choices
        .into_iter()
        .map(|c| (c.display_name, c.safe_name))
        .collect()
}

pub fn build_menu_bar(model: &AppModel) -> MenuBar {
    let lang = model.settings.ui_language;
    let active_lang = model
        .active_document()
        .map(|d| d.language.clone())
        .unwrap_or_else(|| "Plain text".to_owned());

    let recent = Menu::builder().build();
    if model.settings.recent_files.is_empty() {
        recent.append(
            ID_RECENT_BASE + MAX_RECENT_MENU,
            "(No recent files)",
            "",
            ItemKind::Normal,
        );
        recent.enable_item(ID_RECENT_BASE + MAX_RECENT_MENU, false);
    } else {
        for (index, path) in model
            .settings
            .recent_files
            .iter()
            .take(MAX_RECENT_MENU as usize)
            .enumerate()
        {
            let label = format!("{}  {}", index + 1, path.display());
            recent.append(ID_RECENT_BASE + index as Id, &label, "", ItemKind::Normal);
        }
    }

    let recent_folders = Menu::builder().build();
    if model.settings.recent_folders.is_empty() {
        recent_folders.append(
            ID_RECENT_FOLDER_BASE + MAX_RECENT_MENU,
            tr(lang, "file.no_recent_folders"),
            "",
            ItemKind::Normal,
        );
        recent_folders.enable_item(ID_RECENT_FOLDER_BASE + MAX_RECENT_MENU, false);
    } else {
        for (index, path) in model.settings.recent_folders.iter().take(MAX_RECENT_MENU as usize).enumerate() {
            let label = format!("{}  {}", index + 1, path.display());
            recent_folders.append(ID_RECENT_FOLDER_BASE + index as Id, &label, "", ItemKind::Normal);
        }
    }

    let file = Menu::builder()
        .append_item(ID_FILE_NEW, tr(lang, "file.new"), "Create a new document")
        .append_item(ID_FILE_OPEN, tr(lang, "file.open"), "Open an existing file")
        .append_item(
            ID_FILE_OPEN_FOLDER,
            tr(lang, "file.open_folder"),
            "Open a folder in the Project Tree and index it with CodeGraph",
        )
        .append_item(
            ID_FILE_OPEN_PROJECT,
            tr(lang, "file.open_project"),
            "Open a saved .umbra project file",
        )
        .append_separator()
        .append_item(ID_FILE_SAVE, tr(lang, "file.save"), "Save the active document")
        .append_item(ID_FILE_SAVE_ALL, tr(lang, "file.save_all"), "Save all modified documents")
        .append_item(
            ID_FILE_SAVE_AS,
            tr(lang, "file.save_as"),
            "Save the active document under a new name",
        )
        .append_item(
            ID_FILE_SAVE_PROJECT,
            tr(lang, "file.save_project"),
            "Save current project roots, ignore list, validation criteria, and prompt presets to a .umbra file",
        )
        .append_separator()
        .append_item(ID_FILE_CLOSE, tr(lang, "file.close"), "Close the active tab")
        .append_item(
            ID_FILE_CLOSE_ALL,
            tr(lang, "file.close_all"),
            "Close all open tabs",
        )
        .append_item(
            ID_FILE_CLOSE_FOLDER,
            tr(lang, "file.close_folder"),
            "Close the open folder or project; open tabs stay open",
        )
        .build();
    file.append_submenu(recent, tr(lang, "file.recent"), "Open a recently used file");
    file.append_submenu(recent_folders, tr(lang, "file.recent_folders"), "Open a recently used folder");
    file.append_separator();
    file.append(ID_FILE_EXIT, tr(lang, "file.quit"), "Exit Umbra", ItemKind::Normal);

    let edit = Menu::builder()
        .append_item(ID_EDIT_UNDO, tr(lang, "edit.undo"), "Undo last edit")
        .append_item(ID_EDIT_REDO, tr(lang, "edit.redo"), "Redo edit")
        .append_separator()
        .append_item(ID_EDIT_CUT, tr(lang, "edit.cut"), "Cut selection")
        .append_item(ID_EDIT_COPY, tr(lang, "edit.copy"), "Copy selection")
        .append_item(ID_EDIT_PASTE, tr(lang, "edit.paste"), "Paste from clipboard")
        .append_item(ID_EDIT_SELECT_ALL, tr(lang, "edit.select_all"), "Select all text")
        .append_separator()
        .append_item(ID_EDIT_FIND, tr(lang, "edit.find"), "Find text")
        .append_item(ID_EDIT_REPLACE, tr(lang, "edit.replace"), "Find and replace text")
        .append_item(ID_EDIT_GOTO_LINE, tr(lang, "edit.goto_line"), "Jump to a line number")
        .build();

    let view = Menu::builder().build();
    if let Some(it) = view.append(
        ID_VIEW_TOGGLE_PROJECT,
        tr(lang, "view.project"),
        "Show or hide project tree",
        ItemKind::Check,
    ) {
        it.check(model.settings.project_visible);
    }
    if let Some(it) = view.append(
        ID_VIEW_TOGGLE_AGENT,
        tr(lang, "view.agent"),
        "Show or hide the AI agent panel",
        ItemKind::Check,
    ) {
        it.check(model.settings.agent_visible);
    }
    if let Some(it) = view.append(
        ID_VIEW_TOGGLE_VALIDATION,
        tr(lang, "view.validation"),
        "Show or hide the Validation Findings panel",
        ItemKind::Check,
    ) {
        it.check(model.settings.validation_visible);
    }
    view.append_separator();
    if let Some(it) = view.append(
        ID_VIEW_LINE_NUMBERS,
        tr(lang, "view.line_numbers"),
        "Show or hide editor line numbers",
        ItemKind::Check,
    ) {
        it.check(model.settings.show_line_numbers);
    }

    // Language menu with checked items for every language & named theme variants
    let language_menu = Menu::builder().build();
    let active_key = canonical_key_for_language(&active_lang);
    for (i, &lang_name) in MENU_LANGUAGES.iter().enumerate() {
        if let Some(it) = language_menu.append(
            ID_LANG_BASE + i as Id,
            lang_name,
            "Switch active document syntax language",
            ItemKind::Check,
        ) {
            it.check(canonical_key_for_language(lang_name) == active_key);
        }
    }
    let variants = menu_theme_variants(&active_lang);
    if !variants.is_empty() {
        language_menu.append_separator();
        let active_theme_key = model
            .settings
            .active_themes
            .get(&active_key)
            .or_else(|| model.settings.active_themes.get("*"))
            .map(String::as_str)
            .unwrap_or("");
        for (i, (label, key)) in variants.iter().take(40).enumerate() {
            if let Some(it) = language_menu.append(
                ID_THEME_VARIANT_BASE + i as Id,
                label,
                "Apply named syntax theme variant",
                ItemKind::Check,
            ) {
                it.check(key == active_theme_key);
            }
        }
    }

    let agent = Menu::builder()
        .append_item(
            ID_AI_REFRESH_MODELS,
            "&Refresh AI models\tF5",
            "Discover local AI server and models",
        )
        .append_item(
            ID_AI_LOAD_MODEL,
            "&Load selected model",
            "Load the currently selected model on the active backend",
        )
        .append_item(
            ID_AI_STOP_MODEL,
            "&Stop / unload model",
            "Unload the currently loaded model from memory",
        )
        .append_item(
            ID_AI_CLEAR_HISTORY,
            "Clear conversation &history",
            "Reset agent conversation history",
        )
        .append_separator()
        .append_item(ID_AI_EXPLAIN, tr(lang, "agent.explain"), "Explain the selected code")
        .append_item(
            ID_AI_REFACTOR,
            tr(lang, "agent.refactor"),
            "Propose a refactored version of the selection",
        )
        .append_item(ID_AI_FIX, tr(lang, "agent.fix"), "Propose bug fixes for the selection")
        .append_item(
            ID_AI_DOCUMENT,
            tr(lang, "agent.document"),
            "Add or improve documentation for the selection",
        )
        .build();

    let tools = Menu::builder()
        .append_item(
            ID_TOOLS_PREFERENCES,
            tr(lang, "tools.preferences"),
            "Configure Umbra settings and themes",
        )
        .append_item(
            ID_TOOLS_IGNORE_LIST,
            tr(lang, "tools.ignore_list"),
            "Manage reversible ignored paths for the Project Tree and CodeGraph",
        )
        .append_item(
            ID_TOOLS_VALIDATE,
            tr(lang, "tools.validate"),
            "Run AI code validation on the active document or selection",
        )
        .append_item(
            ID_TOOLS_DOCUMENTS,
            tr(lang, "tools.documents"),
            "Manage local ChromaDB Knowledge Base documents",
        )
        .append_separator()
        .append_item(
            ID_FILE_PROJECT,
            tr(lang, "tools.project"),
            "Manage CodeGraph indexed folders and files",
        )
        .append_item(
            ID_FILE_BOILERPLATE,
            tr(lang, "tools.boilerplate"),
            "Insert a language boilerplate template",
        )
        .build();

    let help = Menu::builder()
        .append_item(ID_HELP_ABOUT, tr(lang, "help.about"), "About Umbra Code Editor")
        .build();

    MenuBar::builder()
        .append(file, tr(lang, "menu.file"))
        .append(edit, tr(lang, "menu.edit"))
        .append(view, tr(lang, "menu.view"))
        .append(language_menu, tr(lang, "menu.language"))
        .append(agent, tr(lang, "menu.agent"))
        .append(tools, tr(lang, "menu.tools"))
        .append(help, tr(lang, "menu.help"))
        .build()
}
