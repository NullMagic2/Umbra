mod agent;
mod archive_tools;
mod context_window;
mod app;
mod boilerplate;
mod codegraph_service;
mod devtools;
mod document;
mod directory_access;
mod editor_logic;
mod embeddings;
mod gui_app;
mod i18n;
mod interface;
mod knowledge;
mod milestone_progress;
mod project;
mod session;
mod settings;
mod syntax;
mod theme_store;
mod reports;
mod tools;
mod validation;
mod wayland_input;
mod web;

use app::AppModel;
use std::env;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

fn main() {
    let mut model = match AppModel::load() {
        Ok(m) => m,
        Err(e) => {
            eprintln!("Umbra failed to initialize: {e}");
            return;
        }
    };

    for arg in env::args_os().skip(1) {
        let path = PathBuf::from(arg);
        if path.is_file() {
            if let Err(e) = model.open_document(&path) {
                eprintln!("Umbra could not open {}: {e}", path.display());
            }
        }
    }

    if let Err(e) = interface::run(Arc::new(Mutex::new(model))) {
        eprintln!("Umbra interface failed: {e}");
    }
}
