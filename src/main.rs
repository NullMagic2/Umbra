#[cfg(target_os = "linux")]
extern crate hex_toolkit;

mod agent;
mod archive_tools;
mod compaction;
mod context_window;
mod app;
mod boilerplate;
mod codegraph_service;
mod devtools;
mod document;
mod directory_access;
mod editor_logic;
mod model_changes;
mod embeddings;
mod gui_app;
mod i18n;
mod interface;
mod knowledge;
mod milestone_progress;
mod project;
mod screenshot;
mod session;
mod settings;
mod syntax;
mod theme_store;
mod reports;
mod tools;
mod util;
mod validation;
mod wayland_input;
mod web;

use app::AppModel;
use std::env;
use std::path::PathBuf;

fn main() {
    let mut model = match AppModel::load() {
        Ok(m) => m,
        Err(e) => {
            eprintln!("Umbra failed to initialize: {e}");
            return;
        }
    };

    for arg in env::args_os().skip(1) {
        // Recent files and restored tabs must survive a different launch directory.
        let path = std::path::absolute(&arg).unwrap_or_else(|_| PathBuf::from(arg));
        if path.is_file() {
            if let Err(e) = model.open_document(&path) {
                eprintln!("Umbra could not open {}: {e}", path.display());
            }
        }
    }

    if let Err(e) = interface::run(model) {
        eprintln!("Umbra interface failed: {e}");
    }
}
