use super::UiPalette;
use crate::codegraph_service::{CodeGraphSnapshot, ModuleTree, TreeSymbol};
use crate::document::same_path;
use crate::project::{ProjectConfig, ProjectEntryKind};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use wxdragon::prelude::*;

#[derive(Debug, Clone)]
pub enum TreeItemPayload {
    Directory(PathBuf),
    File(PathBuf),
    /// The `file.rs [rust]` module node CodeGraph produced for a file.
    Module(PathBuf),
    /// A CodeGraph symbol: double-click opens `path` and selects `name` at `byte`.
    /// `end_byte`, `kind`, `signature` and `id` feed the right-click actions.
    Symbol {
        path: PathBuf,
        line: usize,
        byte: usize,
        end_byte: usize,
        name: String,
        kind: String,
        signature: String,
        id: String,
    },
}

pub struct DirScanResult {
    pub generation: u64,
    pub dir: PathBuf,
    pub children: Vec<(PathBuf, bool)>,
}

pub struct ProjectTree {
    pub panel: Panel,
    pub header: StaticText,
    pub tree: TreeCtrl,
    config: ProjectConfig,
    loaded_dirs: HashSet<PathBuf>,
    /// Standalone file entries whose outline is shown expanded.
    expanded_files: HashSet<PathBuf>,
    generation: u64,
    dir_tx: mpsc::Sender<DirScanResult>,
    dir_rx: mpsc::Receiver<DirScanResult>,
}

impl ProjectTree {
    pub fn create(parent: &dyn WxWidget) -> Self {
        let panel = Panel::builder(parent).build();
        let sizer = BoxSizer::builder(Orientation::Vertical).build();

        let header = StaticText::builder(&panel).with_label("PROJECT").build();
        // wxTR_FULL_ROW_HIGHLIGHT (0x2000, not exposed by wxDragon): the selection bar spans the
        // whole row instead of hugging each label, so it has the same shape for every item.
        const TR_FULL_ROW_HIGHLIGHT: i64 = 0x2000;
        let tree_style = TreeCtrlStyle::from_bits_retain(
            // Not TreeCtrlStyle::Default: on GTK it includes wxTR_NO_LINES. Connector lines make
            // the module/symbol outline read like CodeGraph's ├─ / └─ text tree.
            (TreeCtrlStyle::HasButtons
                | TreeCtrlStyle::LinesAtRoot
                | TreeCtrlStyle::HideRoot
                | TreeCtrlStyle::Single)
                .bits()
                | TR_FULL_ROW_HIGHLIGHT
                | PanelStyle::BorderNone.bits(),
        );
        let tree = TreeCtrl::builder(&panel).with_style(tree_style).build();

        sizer.add(&header, 0, SizerFlag::Expand | SizerFlag::All, 6);
        sizer.add(
            &tree,
            1,
            SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right | SizerFlag::Bottom,
            4,
        );
        panel.set_sizer(sizer, true);

        let (dir_tx, dir_rx) = mpsc::channel();
        Self {
            panel,
            header,
            tree,
            config: ProjectConfig::default(),
            loaded_dirs: HashSet::new(),
            expanded_files: HashSet::new(),
            generation: 0,
            dir_tx,
            dir_rx,
        }
    }

    pub fn apply_palette(&self, palette: UiPalette) {
        self.panel.set_background_color(palette.panel_bg);
        self.header.set_foreground_color(palette.muted_fg);
        self.tree.set_background_color(palette.surface_bg);
        self.tree.set_foreground_color(palette.text_fg);
        self.panel.refresh(true, None);
    }

    pub fn set_header_label(&self, label: &str) {
        self.header.set_label(label);
    }

    /// Rebuilds the tree from `config`: folder entries list their modules, file entries show
    /// just that file. Top-level file entries start expanded to their CodeGraph outline.
    pub fn refresh(&mut self, config: &ProjectConfig, graph: Option<&CodeGraphSnapshot>) {
        self.generation = self.generation.wrapping_add(1);
        self.config = config.clone();
        self.loaded_dirs.clear();
        self.expanded_files.clear();
        self.tree.delete_all_items();

        let Some(root) = self.tree.add_root("Workspace", None, None) else {
            return;
        };

        let mut inserted = false;
        for entry in config.enabled_entries() {
            if !entry.path.exists() {
                continue;
            }
            inserted = true;
            let is_dir = matches!(entry.kind, ProjectEntryKind::Folder) && entry.path.is_dir();
            if !is_dir {
                self.expanded_files.insert(entry.path.clone());
            }
            if let Some(node) = self.append_path(&root, &entry.path, is_dir, graph) {
                if is_dir {
                    self.request_load_dir(&node, &entry.path);
                }
            }
        }

        if !inserted {
            let _ = self
                .tree
                .append_item(&root, "No project configured", None, None);
        }
    }

    /// Triggers background enumeration when a directory node is expanded.
    pub fn ensure_loaded(&mut self, item: &TreeItemId) {
        let Some(TreeItemPayload::Directory(dir)) = self.payload_for_item(item) else {
            return;
        };
        self.request_load_dir(item, &dir);
    }

    fn request_load_dir(&mut self, _item: &TreeItemId, dir: &Path) {
        if !dir.is_dir() || !self.loaded_dirs.insert(dir.to_path_buf()) {
            return;
        }
        let tx = self.dir_tx.clone();
        let generation = self.generation;
        let dir_owned = dir.to_path_buf();
        let config = self.config.clone();
        thread::spawn(move || {
            let Ok(read) = fs::read_dir(&dir_owned) else {
                return;
            };
            let mut children: Vec<(PathBuf, bool)> = read
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| !config.excludes(p))
                .map(|p| {
                    let is_dir = p.is_dir();
                    (p, is_dir)
                })
                .collect();
            children.sort_by(|a, b| {
                b.1.cmp(&a.1).then_with(|| {
                    file_label(&a.0)
                        .to_ascii_lowercase()
                        .cmp(&file_label(&b.0).to_ascii_lowercase())
                })
            });
            let _ = tx.send(DirScanResult {
                generation,
                dir: dir_owned,
                children,
            });
        });
    }

    /// Drains ready background directory listings, discarding stale generations.
    pub fn poll_background_loads(&mut self, graph: Option<&CodeGraphSnapshot>) {
        while let Ok(res) = self.dir_rx.try_recv() {
            if res.generation != self.generation {
                continue;
            }
            let Some(parent_item) = self.find_dir_item(&res.dir) else {
                continue;
            };
            self.tree.delete_children(&parent_item);
            for (child, is_dir) in res.children {
                self.append_path(&parent_item, &child, is_dir, graph);
            }
        }
    }

    /// Refreshes CodeGraph symbol children under an already-loaded file node (used after
    /// background CodeGraph indexing finishes or after debounced editor typing stops).
    pub fn refresh_symbols_for_path(&self, path: &Path, module: Option<&ModuleTree>) {
        let Some(file_item) = self.find_file_item(path) else {
            return;
        };
        self.fill_file_outline(&file_item, path, module);
    }

    /// Replaces a file node's children with its CodeGraph outline, keeping it expanded if it was.
    fn fill_file_outline(&self, file_item: &TreeItemId, path: &Path, module: Option<&ModuleTree>) {
        let was_expanded = self.tree.is_expanded(file_item);
        self.tree.delete_children(file_item);
        let Some(module) = module else { return };
        let label = format!("{} [{}]", file_label(path), module.language);
        if let Some(module_item) = self.tree.append_item_with_data(
            file_item,
            &label,
            TreeItemPayload::Module(path.to_path_buf()),
            None,
            None,
        ) {
            self.append_symbols(&module_item, path, &module.symbols);
            if was_expanded || self.expanded_files.contains(path) {
                self.tree.expand(file_item);
                self.tree.expand(&module_item);
            }
        }
    }

    /// Refreshes CodeGraph symbol children for every loaded file node in the tree.
    pub fn refresh_all_symbols(&self, graph: &CodeGraphSnapshot) {
        let Some(root) = self.tree.get_root_item() else {
            return;
        };
        self.refresh_symbols_recursive(&root, graph);
    }

    fn refresh_symbols_recursive(&self, item: &TreeItemId, graph: &CodeGraphSnapshot) {
        let mut child_opt = self.tree.get_first_child(item);
        while let Some((child, mut cookie)) = child_opt {
            match self.payload_for_item(&child) {
                Some(TreeItemPayload::File(path)) => {
                    self.fill_file_outline(&child, &path, graph.module_tree_for_path(&path).as_ref());
                }
                Some(TreeItemPayload::Directory(_)) => {
                    self.refresh_symbols_recursive(&child, graph);
                }
                _ => {}
            }
            child_opt = self
                .tree
                .get_next_child(item, &mut cookie)
                .map(|next| (next, cookie));
        }
    }

    pub fn payload_for_item(&self, item: &TreeItemId) -> Option<TreeItemPayload> {
        self.tree
            .get_custom_data_direct(item)
            .and_then(|data| data.downcast_ref::<TreeItemPayload>().cloned())
    }

    fn append_path(
        &self,
        parent: &TreeItemId,
        path: &Path,
        is_dir: bool,
        graph: Option<&CodeGraphSnapshot>,
    ) -> Option<TreeItemId> {
        let payload = if is_dir {
            TreeItemPayload::Directory(path.to_path_buf())
        } else {
            TreeItemPayload::File(path.to_path_buf())
        };
        let item = self
            .tree
            .append_item_with_data(parent, &file_label(path), payload, None, None)?;
        if is_dir {
            self.tree.set_item_has_children(&item, true);
        } else if let Some(module) = graph.and_then(|g| g.module_tree_for_path(path)) {
            self.fill_file_outline(&item, path, Some(&module));
        }
        Some(item)
    }

    fn append_symbols(&self, parent: &TreeItemId, path: &Path, symbols: &[TreeSymbol]) {
        for sym in symbols {
            if let Some(node) = self.tree.append_item_with_data(
                parent,
                &symbol_label(sym),
                TreeItemPayload::Symbol {
                    path: path.to_path_buf(),
                    line: sym.start_line,
                    byte: sym.start_byte,
                    end_byte: sym.end_byte,
                    name: sym.name.clone(),
                    kind: sym.kind_label.clone(),
                    signature: sym.signature.clone(),
                    id: sym.id.clone(),
                },
                None,
                None,
            ) {
                if !sym.children.is_empty() {
                    self.append_symbols(&node, path, &sym.children);
                }
            }
        }
    }

    fn find_dir_item(&self, target: &Path) -> Option<TreeItemId> {
        let root = self.tree.get_root_item()?;
        self.find_item_matching(&root, &|p| {
            matches!(p, TreeItemPayload::Directory(d) if same_path(d, target))
        })
    }

    fn find_file_item(&self, target: &Path) -> Option<TreeItemId> {
        let root = self.tree.get_root_item()?;
        self.find_item_matching(&root, &|p| {
            matches!(p, TreeItemPayload::File(f) if same_path(f, target))
        })
    }

    fn find_item_matching(
        &self,
        parent: &TreeItemId,
        pred: &dyn Fn(&TreeItemPayload) -> bool,
    ) -> Option<TreeItemId> {
        let mut child_opt = self.tree.get_first_child(parent);
        while let Some((child, mut cookie)) = child_opt {
            if let Some(payload) = self.payload_for_item(&child) {
                if pred(&payload) {
                    return Some(child);
                }
                if matches!(payload, TreeItemPayload::Directory(_)) {
                    if let Some(found) = self.find_item_matching(&child, pred) {
                        return Some(found);
                    }
                }
            }
            child_opt = self
                .tree
                .get_next_child(parent, &mut cookie)
                .map(|next| (next, cookie));
        }
        None
    }
}

/// CodeGraph-style label: `kind signature` for callables and variables (e.g.
/// `method pub fn new(value: impl Into<String>) -> Self`, `local let app: App = …`) and
/// `kind name` for types and containers (e.g. `struct SymbolId`, `impl impl Display for Id`).
fn symbol_label(sym: &TreeSymbol) -> String {
    const MAX: usize = 140;
    let detail = if (sym.is_callable || sym.is_value) && !sym.signature.is_empty() {
        sym.signature.as_str()
    } else {
        sym.name.as_str()
    };
    let mut label = format!("{} {}", sym.kind_label, detail);
    if label.chars().count() > MAX {
        label = label.chars().take(MAX - 1).collect::<String>() + "…";
    }
    label
}

fn file_label(path: &Path) -> String {
    path.file_name()
        .and_then(|v| v.to_str())
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| path.display().to_string())
}
