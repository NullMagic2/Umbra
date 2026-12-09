use crate::dependency_tree;
use crate::format;
use crate::model::LoadedProject;
use codegraph::{
    ExportPhase, ExportProgress, FunctionLocation, FunctionSelector, Symbol, SymbolId, SymbolKind,
};
use std::cell::{Cell, RefCell};
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use wxdragon::prelude::*;

/// Minimal application state. Source text and dependency graphs stay in the
/// library-owned project model; tree items keep only small lookup keys.
struct AppState {
    project: Option<LoadedProject>,
    dependency_cache: dependency_tree::DependencyCache,
}

#[derive(Clone)]
enum TreeNode {
    Project,
    Module(String),
    Symbol { module: String, id: SymbolId },
}

#[derive(Clone)]
enum ExportRequest {
    Matching(FunctionSelector),
    Selected(FunctionLocation),
}

pub fn build() {
    let frame = Frame::builder()
        .with_title("CodeGraph - wxDragon Demo")
        .with_size(Size::new(1180, 760))
        .build();

    let panel = Panel::builder(&frame).build();
    panel.set_background_style(BackgroundStyle::System);

    let open_file = Button::builder(&panel).with_label("Open File...").build();
    let open_directory = Button::builder(&panel)
        .with_label("Open Directory...")
        .build();
    let export_all = Button::builder(&panel)
        .with_label("Export All Functions...")
        .build();
    let export_matching = Button::builder(&panel)
        .with_label("Export Matching...")
        .build();
    let filter_label = StaticText::builder(&panel)
        .with_label("Function filter (e.g. s*):")
        .build();
    let filter = TextCtrl::builder(&panel).build();
    filter.set_value("*");

    // Native progress controls stay visible in the toolbar. A zero-valued
    // gauge means no export is currently running.
    let export_status = StaticText::builder(&panel).with_label("Ready").build();
    let export_progress = Gauge::builder(&panel).with_range(100).build();
    export_status.set_min_size(Size::new(110, -1));
    export_progress.set_min_size(Size::new(170, -1));
    export_progress.set_value(0);

    // Follow the current native/system control background instead of using a
    // hard-coded application colour.
    panel.set_background_color(open_file.get_background_color());

    let tree = TreeCtrl::builder(&panel)
        .with_style(TreeCtrlStyle::HasButtons | TreeCtrlStyle::LinesAtRoot)
        .build();

    let details = TextCtrl::builder(&panel)
        .with_style(TextCtrlStyle::MultiLine | TextCtrlStyle::ReadOnly | TextCtrlStyle::DontWrap)
        .build();

    // Dependencies are a real tree, but deeper call/caller levels are loaded
    // only when expanded so selecting a function stays fast.
    let dependencies = TreeCtrl::builder(&panel)
        .with_style(TreeCtrlStyle::HasButtons | TreeCtrlStyle::LinesAtRoot)
        .build();

    details.set_value(
        "DETAILS\n\nOpen a C, C++, Rust, Pascal, Python, PE EXE, or PE DLL file/directory.",
    );
    let _ = dependencies.add_root("DEPENDENCIES - load a project first", None, None);

    let toolbar = BoxSizer::builder(Orientation::Horizontal).build();
    toolbar.add(&open_file, 0, SizerFlag::All, 5);
    toolbar.add(&open_directory, 0, SizerFlag::All, 5);
    toolbar.add(&export_all, 0, SizerFlag::All, 5);
    toolbar.add(&filter_label, 0, SizerFlag::All, 8);
    toolbar.add(&filter, 0, SizerFlag::All, 5);
    toolbar.add(&export_matching, 0, SizerFlag::All, 5);
    toolbar.add_stretch_spacer(1);

    let export_status_row = BoxSizer::builder(Orientation::Horizontal).build();
    export_status_row.add(&export_status, 0, SizerFlag::All, 8);
    export_status_row.add_spacer(4);
    export_status_row.add(&export_progress, 0, SizerFlag::All, 5);

    toolbar.add_sizer(&export_status_row, 0, SizerFlag::All, 0);

    let right = BoxSizer::builder(Orientation::Vertical).build();
    right.add(&details, 1, SizerFlag::Expand | SizerFlag::All, 4);
    right.add(&dependencies, 1, SizerFlag::Expand | SizerFlag::All, 4);

    let content = BoxSizer::builder(Orientation::Horizontal).build();
    content.add(&tree, 1, SizerFlag::Expand | SizerFlag::All, 4);
    content.add_sizer(&right, 2, SizerFlag::Expand, 0);

    let main_sizer = BoxSizer::builder(Orientation::Vertical).build();
    main_sizer.add_sizer(&toolbar, 0, SizerFlag::Expand, 0);
    main_sizer.add_sizer(&content, 1, SizerFlag::Expand, 0);
    panel.set_sizer(main_sizer, true);

    let frame_sizer = BoxSizer::builder(Orientation::Vertical).build();
    frame_sizer.add(&panel, 1, SizerFlag::Expand, 0);
    frame.set_sizer(frame_sizer, true);

    let state = Rc::new(RefCell::new(AppState {
        project: None,
        dependency_cache: dependency_tree::DependencyCache::default(),
    }));
    let export_running = Arc::new(AtomicBool::new(false));
    let export_status_epoch = Arc::new(AtomicUsize::new(0));

    {
        let state = Rc::clone(&state);
        let frame = frame;
        let tree = tree;
        let details = details;
        let dependencies = dependencies;
        open_file.on_click(move |_| {
            let dialog = FileDialog::builder(&frame)
                .with_message("Open source file or PE executable/library")
                .with_wildcard(
                    "Supported files|*.c;*.h;*.cc;*.cpp;*.cxx;*.hpp;*.hh;*.hxx;*.rs;*.pas;*.pp;*.py;*.exe;*.dll|Source files|*.c;*.h;*.cc;*.cpp;*.cxx;*.hpp;*.hh;*.hxx;*.rs;*.pas;*.pp;*.py|PE binaries|*.exe;*.dll|All files|*.*",
                )
                .with_style(FileDialogStyle::Open | FileDialogStyle::FileMustExist)
                .build();

            if dialog.show_modal() == ID_OK {
                if let Some(path) = dialog.get_path() {
                    load_path(
                        PathBuf::from(path),
                        &state,
                        tree,
                        details,
                        dependencies,
                    );
                }
            }
        });
    }

    {
        let state = Rc::clone(&state);
        let frame = frame;
        let tree = tree;
        let details = details;
        let dependencies = dependencies;
        open_directory.on_click(move |_| {
            let dialog = DirDialog::builder(&frame, "Open source/binary directory", "")
                .with_style(DirDialogStyle::MustExist.bits())
                .build();

            if dialog.show_modal() == ID_OK {
                if let Some(path) = dialog.get_path() {
                    load_path(
                        PathBuf::from(path),
                        &state,
                        tree,
                        details,
                        dependencies,
                    );
                }
            }
        });
    }

    {
        let state = Rc::clone(&state);
        let exporting = Arc::clone(&export_running);
        let status_epoch = Arc::clone(&export_status_epoch);
        let frame = frame;
        let details = details;
        export_all.on_click(move |_| {
            start_export(
                frame,
                &state,
                &exporting,
                &status_epoch,
                details,
                export_status,
                export_progress,
                ExportRequest::Matching(FunctionSelector::all()),
                "codegraph-functions.txt",
            );
        });
    }

    {
        let state = Rc::clone(&state);
        let exporting = Arc::clone(&export_running);
        let status_epoch = Arc::clone(&export_status_epoch);
        let frame = frame;
        let details = details;
        let filter = filter;
        export_matching.on_click(move |_| {
            let pattern = filter.get_value();
            let selector = if pattern.trim().is_empty() {
                FunctionSelector::all()
            } else {
                FunctionSelector::new(pattern.trim())
            };
            start_export(
                frame,
                &state,
                &exporting,
                &status_epoch,
                details,
                export_status,
                export_progress,
                ExportRequest::Matching(selector),
                "codegraph-functions-filtered.txt",
            );
        });
    }

    {
        let state = Rc::clone(&state);
        let tree = tree;
        let details = details;
        let dependencies = dependencies;
        tree.on_selection_changed(move |_| {
            let Some(item) = tree.get_selection() else {
                return;
            };
            let Some(data) = tree.get_custom_data(&item) else {
                return;
            };
            let Some(node) = data.downcast_ref::<TreeNode>() else {
                return;
            };

            let mut state = state.borrow_mut();
            let AppState {
                project,
                dependency_cache,
            } = &mut *state;
            let Some(project) = project.as_ref() else {
                return;
            };

            match node {
                TreeNode::Project => {
                    details.set_value(&format::project_details(project));
                    dependency_tree::show_project(dependencies, project);
                }
                TreeNode::Module(module) => {
                    details.set_value(&format::module_details(project, module));
                    dependency_tree::show_module(dependencies, project, module);
                }
                TreeNode::Symbol { module, id } => {
                    details.set_value(&format::symbol_details(project, module, id));
                    dependency_tree::show_symbol(
                        dependencies,
                        project,
                        dependency_cache,
                        module,
                        id,
                    );
                }
            }
        });
    }

    // Right-click a callable symbol to export exactly that function. The save
    // dialog is opened on the GUI thread, while report generation and file I/O
    // use the same background export worker as the toolbar actions.
    {
        let state = Rc::clone(&state);
        let exporting = Arc::clone(&export_running);
        let status_epoch = Arc::clone(&export_status_epoch);
        let frame = frame;
        let tree = tree;
        let details = details;
        tree.on_item_right_click(move |event| {
            let Some(item) = event.get_item() else {
                return;
            };
            let Some(data) = tree.get_custom_data(&item) else {
                return;
            };
            let Some(TreeNode::Symbol { module, id }) = data.downcast_ref::<TreeNode>() else {
                return;
            };
            let module = module.clone();
            let id = id.clone();
            drop(data);

            let state_ref = state.borrow();
            let Some(project) = state_ref.project.as_ref() else {
                return;
            };
            let Some(symbol) = project.symbol(&module, &id) else {
                return;
            };
            if !is_callable(symbol.kind) {
                return;
            }
            let default_name = format!(
                "codegraph-{}.txt",
                safe_file_component(&symbol.name)
            );
            drop(state_ref);

            start_export(
                frame,
                &state,
                &exporting,
                &status_epoch,
                details,
                export_status,
                export_progress,
                ExportRequest::Selected(FunctionLocation::new(module, id)),
                &default_name,
            );
        });
    }

    // Do not build a complete recursive call graph on selection. wxTreeCtrl
    // gives us an ItemExpanding event, so materialize exactly one additional
    // level when the user asks to see it.
    {
        let state = Rc::clone(&state);
        let dependencies = dependencies;
        dependencies.on_item_expanding(move |event| {
            let Some(item) = event.get_item() else {
                return;
            };

            // show_symbol() expands its CALLS / CALLED BY group nodes while
            // the application state is already borrowed. Check the item data
            // first so those ordinary expansion events never re-enter the
            // RefCell. Only actual lazy function nodes need project access.
            let Some(data) = dependencies.get_custom_data(&item) else {
                return;
            };
            if data
                .downcast_ref::<dependency_tree::LazyDependencyNode>()
                .is_none()
            {
                return;
            }
            drop(data);

            let mut state = state.borrow_mut();
            let AppState {
                project,
                dependency_cache,
            } = &mut *state;
            let Some(project) = project.as_ref() else {
                return;
            };

            dependency_tree::expand_lazy_item(
                dependencies,
                &item,
                project,
                dependency_cache,
            );
        });
    }

    frame.show(true);
    frame.centre();
}

#[allow(clippy::too_many_arguments)]
fn start_export(
    frame: Frame,
    state: &Rc<RefCell<AppState>>,
    export_running: &Arc<AtomicBool>,
    export_status_epoch: &Arc<AtomicUsize>,
    details: TextCtrl,
    status: StaticText,
    gauge: Gauge,
    request: ExportRequest,
    default_name: &str,
) {
    let index = {
        let state = state.borrow();
        let Some(project) = state.project.as_ref() else {
            details.set_value("EXPORT\n\nLoad a project before exporting functions.");
            return;
        };
        project.index.clone()
    };

    if export_running.load(Ordering::Acquire) {
        details.set_value("EXPORT\n\nAn export is already running.");
        return;
    }

    // Ask where to save before starting expensive work. This keeps Cancel
    // effectively free and avoids the old behaviour where the report was fully
    // generated before the file picker even appeared.
    let dialog = FileDialog::builder(&frame)
        .with_message("Export CodeGraph function hierarchy")
        .with_default_file(default_name)
        .with_wildcard("Text files|*.txt|All files|*.*")
        .with_style(FileDialogStyle::Save | FileDialogStyle::OverwritePrompt)
        .build();

    if dialog.show_modal() != ID_OK {
        return;
    }
    let Some(path) = dialog.get_path() else {
        return;
    };

    if export_running.swap(true, Ordering::AcqRel) {
        details.set_value("EXPORT\n\nAn export is already running.");
        return;
    }

    let status_epoch = export_status_epoch.fetch_add(1, Ordering::AcqRel) + 1;

    gauge.set_range(100);
    gauge.set_value(0);
    status.set_label("Preparing export...");
    details.set_value(&format!("EXPORT\n\nWorking in background...\nFile: {path}"));

    let running = Arc::clone(export_running);
    let epoch_tracker = Arc::clone(export_status_epoch);
    thread::spawn(move || {
        let mut last_phase: Option<ExportPhase> = None;
        let mut last_percent = usize::MAX;
        let rendered_total = Cell::new(0usize);

        let mut report_progress = |update: ExportProgress| {
            if update.phase == ExportPhase::RenderingFunctions {
                rendered_total.set(update.total);
            }
            let percent = if update.total == 0 {
                0
            } else {
                update.current.saturating_mul(100) / update.total
            };

            // Avoid flooding the GUI queue for very large projects. A phase
            // change and each visible percentage point are enough feedback.
            if last_phase == Some(update.phase) && last_percent == percent {
                return;
            }
            last_phase = Some(update.phase);
            last_percent = percent;

            let label = match update.phase {
                ExportPhase::BuildingGraph => format!(
                    "Analyzing call graph... {}/{}",
                    update.current, update.total
                ),
                ExportPhase::RenderingFunctions => format!(
                    "Exporting functions... {}/{}",
                    update.current, update.total
                ),
            };
            let value = percent.min(100) as i32;
            wxdragon::call_after(Box::new(move || {
                gauge.set_range(100);
                gauge.set_value(value);
                status.set_label(&label);
            }));
        };

        let export_result: Result<(String, usize, String), String> = match request {
            ExportRequest::Matching(selector) => {
                let report = index
                    .export_functions_text_with_progress(&selector, &mut report_progress);
                let matched = rendered_total.get();
                if matched == 0 {
                    Err(format!("No functions matched filter: {}", selector.pattern))
                } else {
                    Ok((report, matched, format!("Filter: {}", selector.pattern)))
                }
            }
            ExportRequest::Selected(location) => {
                let report = index
                    .export_function_text_with_progress(&location, &mut report_progress)
                    .ok_or_else(|| "The selected function no longer exists in the project index.".to_owned());
                report.map(|text| (text, 1, "Selected function".to_owned()))
            }
        };

        drop(report_progress);

        let completion = match export_result {
            Ok((report, count, description)) => match fs::write(&path, report) {
                Ok(()) => Ok((count, description)),
                Err(error) => Err(format!("Could not write {path}:\n{error}")),
            },
            Err(error) => Err(error),
        };

        running.store(false, Ordering::Release);
        wxdragon::call_after(Box::new(move || {
            match completion {
                Ok((count, description)) => {
                    gauge.set_range(100);
                    gauge.set_value(100);
                    status.set_label("Export complete");
                    details.set_value(&format!(
                        "EXPORT COMPLETE\n\nFunctions exported: {count}\n{description}\nFile: {path}"
                    ));

                    let running = Arc::clone(&running);
                    let epoch_tracker = Arc::clone(&epoch_tracker);
                    let status = status;
                    let gauge = gauge;
                    thread::spawn(move || {
                        thread::sleep(Duration::from_secs(10));
                        wxdragon::call_after(Box::new(move || {
                            if !running.load(Ordering::Acquire)
                                && epoch_tracker.load(Ordering::Acquire) == status_epoch
                            {
                                status.set_label("");
                                gauge.set_range(100);
                                gauge.set_value(0);
                            }
                        }));
                    });
                }
                Err(error) => {
                    gauge.set_range(100);
                    gauge.set_value(0);
                    status.set_label("Export failed");
                    details.set_value(&format!("EXPORT ERROR\n\n{error}"));
                }
            }
        }));
    });
}

fn load_path(
    path: PathBuf,
    state: &Rc<RefCell<AppState>>,
    tree: TreeCtrl,
    details: TextCtrl,
    dependencies: TreeCtrl,
) {
    match LoadedProject::load(path) {
        Ok(project) => {
            populate_tree(tree, &project);
            details.set_value(&format::project_details(&project));
            dependency_tree::show_project(dependencies, &project);

            let mut app_state = state.borrow_mut();
            app_state.dependency_cache.clear();
            app_state.project = Some(project);
        }
        Err(error) => {
            tree.delete_all_items();
            dependencies.cleanup_custom_data();
            dependencies.delete_all_items();
            let mut app_state = state.borrow_mut();
            app_state.project = None;
            app_state.dependency_cache.clear();
            details.set_value(&format!("LOAD ERROR\n\n{error}"));
            let _ = dependencies.add_root("No project is loaded", None, None);
        }
    }
}

fn populate_tree(tree: TreeCtrl, project: &LoadedProject) {
    tree.delete_all_items();

    let root_label = project
        .requested_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("Project");

    let Some(root) = tree.add_root_with_data(root_label, TreeNode::Project, None, None) else {
        return;
    };

    for file in &project.files {
        let module_label = format!("{}  [{}]", file.module_name, file.document.display_kind());
        let Some(module_item) = tree.append_item_with_data(
            &root,
            &module_label,
            TreeNode::Module(file.module_name.clone()),
            None,
            None,
        ) else {
            continue;
        };

        for symbol in &file.document.outline().symbols {
            append_symbol(tree, &module_item, &file.module_name, symbol);
        }
    }

    // Only the project root is opened initially. Expanding every symbol in a
    // large binary can make the initial UI unnecessarily expensive.
    tree.expand(&root);
}

fn append_symbol(tree: TreeCtrl, parent: &TreeItemId, module_name: &str, symbol: &Symbol) {
    let label = format::tree_label(symbol);
    let Some(item) = tree.append_item_with_data(
        parent,
        &label,
        TreeNode::Symbol {
            module: module_name.to_owned(),
            id: symbol.id.clone(),
        },
        None,
        None,
    ) else {
        return;
    };

    for child in &symbol.children {
        append_symbol(tree, &item, module_name, child);
    }
}

fn is_callable(kind: SymbolKind) -> bool {
    matches!(
        kind,
        SymbolKind::Function
            | SymbolKind::ImportedFunction
            | SymbolKind::Method
            | SymbolKind::Procedure
            | SymbolKind::Constructor
            | SymbolKind::Destructor
    )
}

fn safe_file_component(name: &str) -> String {
    let mut result = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
            result.push(ch);
        } else {
            result.push('_');
        }
    }

    let result = result.trim_matches('_');
    if result.is_empty() {
        "function".to_owned()
    } else {
        result.chars().take(80).collect()
    }
}
