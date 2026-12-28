use super::*;
use std::any::TypeId;
use tk::column_store::{ColumnBoxed, ColumnIter, ColumnTreeStore, ColumnType, ColumnValue};
use tk::tree_view::{TreeRowEvent, TreeView};

#[derive(Clone)]
enum Target {
    Directory(PathBuf, bool),
    More(PathBuf, usize),
    File(PathBuf),
    Document(u64),
    Symbol(String, usize, bool),
    None,
}

impl Target {
    fn handle(self, ui: &mut Ui, expand: Option<bool>) -> Result {
        match self {
            Self::Directory(path, root) => {
                let open = expand.unwrap_or_else(|| root == ui.toggled_dirs.contains(&path));
                if open != root {
                    ui.toggled_dirs.insert(path.clone());
                } else {
                    ui.toggled_dirs.remove(&path);
                }
                ui.folder = path;
                ui.refresh_files()
            }
            Self::More(path, limit) => {
                ui.directory_rows.insert(path, limit);
                ui.refresh_files()
            }
            Self::File(path) if expand.is_none() => ui.open(&path),
            Self::Document(id) if expand.is_none() => {
                if let Some(index) = ui.model.documents().iter().position(|doc| doc.id == id) {
                    ui.activate(index)?;
                }
                Ok(())
            }
            Self::Symbol(id, line, branch) => {
                if let Some(open) = expand {
                    if open {
                        ui.expanded.insert(id);
                    } else {
                        ui.expanded.remove(&id);
                    }
                    return Ok(());
                }
                if branch {
                    if !ui.expanded.remove(&id) {
                        ui.expanded.insert(id);
                    }
                    ui.refresh_files()?;
                }
                let editor = &ui.page.editor;
                let buf = editor.get_buffer();
                let at = buf.iter_at_line(line);
                buf.place_cursor(at)?;
                editor.scroll_to_iter(at, 0.05, true, 0., 0.3)?;
                editor.widget().grab_focus()?;
                Ok(())
            }
            _ => Ok(()),
        }
    }
}
pub(super) struct ProjectTree {
    pub view: TreeView,
    restoring: Rc<Cell<bool>>,
    shown_outline: std::cell::RefCell<Option<crate::codegraph_service::ModuleTree>>,
}
impl ProjectTree {
    pub(super) fn update_document_label(
        &self,
        index: usize,
        doc: &crate::document::EditorDocument,
    ) -> Result {
        let Some(model) = self.view.get_model() else {
            return Ok(());
        };
        let mut row = ColumnIter::invalid();
        if model.iter_nth_child(&mut row, None, index)?
            && let ColumnValue::Boxed {
                value: Some(value), ..
            } = model.get_value(&row, 2)?
            && matches!(value.downcast_ref::<Target>(), Some(Target::Document(id)) if *id == doc.id)
        {
            model.set_value(&row, 0, ColumnValue::String(Some(doc.display_name())))?;
        }
        Ok(())
    }

    pub fn new(tx: &Sender) -> Result<Self> {
        let view = TreeView::new()?;
        view.set_headers_visible(false)?;
        view.set_activate_on_single_click(true);
        let column = tk::TreeViewColumn::new_with_attributes(
            "",
            &tk::CellRendererText::new().renderer(),
            &[("text", 0)],
        )?;
        view.append_column(&column)?;
        view.set_tooltip_column(1)?;
        let restoring = Rc::new(Cell::new(false));
        let handler = |expand: Option<bool>| {
            let guard = restoring.clone();
            let tx = tx.clone();
            move |event: &TreeRowEvent| {
                if guard.get() {
                    return;
                }
                if let Ok(ColumnValue::Boxed {
                    value: Some(value), ..
                }) = event.model.get_value(&event.iter, 2)
                    && let Some(target) = value.downcast_ref::<Target>().cloned()
                {
                    let _ = tx.send(Box::new(move |ui| target.handle(ui, expand)));
                }
            }
        };
        // Navigation in the project pane follows the TreeView cursor. Ignore
        // the cursor it restores while replacing the backing model.
        let guard = restoring.clone();
        view.connect_cursor_changed(move |view| {
            if !guard.get()
                && let Ok((Some(path), column)) = view.get_cursor()
            {
                let _ = view.row_activated(&path, column.as_ref());
            }
        });
        view.connect_row_activated(handler(None));
        view.connect_row_expanded(handler(Some(true)));
        view.connect_row_collapsed(handler(Some(false)));
        Ok(Self { view, restoring, shown_outline: Default::default() })
    }
}
struct Rows<'a> {
    ui: &'a Ui,
    store: ColumnTreeStore,
    open: Vec<ColumnIter>,
    active: Option<ColumnIter>,
    active_path: Option<PathBuf>,
}
impl Rows<'_> {
    fn add(
        &self,
        parent: Option<&ColumnIter>,
        name: String,
        tip: Option<String>,
        target: Target,
    ) -> Result<ColumnIter> {
        Ok(self.store.insert_with_values(
            parent,
            -1,
            &[
                (0, ColumnValue::String(Some(name))),
                (1, ColumnValue::String(tip)),
                (
                    2,
                    ColumnValue::Boxed {
                        type_: TypeId::of::<Target>(),
                        value: Some(ColumnBoxed::new(target)),
                    },
                ),
            ],
        )?)
    }
    fn outline(&mut self, parent: ColumnIter) -> Result {
        self.active = Some(parent.clone());
        let doc = self.ui.model.active_document().unwrap();
        let tree = if let Some(source) = self.ui.model.active_graph_source() {
            source.tree()
        } else {
            doc.path.as_deref().and_then(|path| {
                crate::codegraph_service::parse_symbols_for_buffer(path, doc.text.clone())
            })
        };
        if let Some(tree) = &tree {
            self.open.push(parent.clone());
            for node in &tree.symbols {
                self.symbol(&parent, node)?;
            }
        }
        self.ui.sidebar.shown_outline.replace(tree);
        Ok(())
    }
    fn symbol(
        &mut self,
        parent: &ColumnIter,
        node: &crate::codegraph_service::TreeSymbol,
    ) -> Result {
        let open = self.ui.expanded.contains(&node.id);
        let row = self.add(
            Some(parent),
            format!("{} {}", node.kind_label.to_lowercase(), node.name),
            Some(node.signature.clone()),
            Target::Symbol(
                node.id.clone(),
                node.start_line.saturating_sub(1),
                !node.children.is_empty(),
            ),
        )?;
        if open {
            self.open.push(row.clone());
        }
        for child in &node.children {
            self.symbol(&row, child)?;
        }
        Ok(())
    }
    fn entry(&mut self, parent: Option<&ColumnIter>, path: PathBuf) -> Result {
        let name = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy()
            .into_owned();
        let tip = Some(path.display().to_string());
        let root = parent.is_none();
        if !path.is_dir() {
            let active = self.active.is_none() && self.active_path.as_ref() == Some(&path);
            let row = self.add(parent, name, tip, Target::File(path))?;
            if active {
                self.outline(row)?;
            }
            return Ok(());
        }
        let row = self.add(parent, name, tip, Target::Directory(path.clone(), root))?;
        if root == self.ui.toggled_dirs.contains(&path) {
            // Advertise an expander without walking unopened subdirectories.
            self.add(Some(&row), "Loading…".into(), None, Target::None)?;
            return Ok(());
        }
        self.open.push(row.clone());
        let Ok(entries) = std::fs::read_dir(&path) else {
            self.add(Some(&row), "Unavailable".into(), None, Target::None)?;
            return Ok(());
        };
        let mut files = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| !self.ui.model.settings.project.excludes(p))
            .collect::<Vec<_>>();
        files.sort_by_cached_key(|p| {
            (
                !p.is_dir(),
                p.file_name().unwrap_or_default().to_ascii_lowercase(),
            )
        });
        const PAGE: usize = 200;
        let limit = self.ui.directory_rows.get(&path).copied().unwrap_or(PAGE);
        // Keep paging bounded even when a restored tab is far down the list.
        let mut more = false;
        for (index, file) in files.into_iter().enumerate() {
            if index >= limit
                && !self
                    .active_path
                    .as_ref()
                    .is_some_and(|p| p.starts_with(&file))
            {
                more = true;
                continue;
            }
            self.entry(Some(&row), file)?;
        }
        if more {
            self.add(
                Some(&row),
                "Show more…".into(),
                None,
                Target::More(path, limit + PAGE),
            )?;
        }
        Ok(())
    }
}

// Resolve aliases once per root. Tree rows keep the spelling of the project
// directory even when the file was opened via a relative path or a symlink.
fn project_path(root: &Path, file: &Path) -> Option<PathBuf> {
    if let Ok(relative) = file.strip_prefix(root)
        && !relative
            .components()
            .any(|c| c == std::path::Component::ParentDir)
    {
        return Some(file.to_owned());
    }
    let file = crate::directory_access::normalize(file).ok()?;
    let base = crate::directory_access::normalize(root).ok()?;
    let relative = file.strip_prefix(base).ok()?;
    Some(if relative.as_os_str().is_empty() {
        root.to_owned()
    } else {
        root.join(relative)
    })
}

impl Ui {
    pub(super) fn reveal_active_file(&mut self) -> Result {
        if let Some(file) = self.model.active_document().and_then(|d| d.path.as_deref()) {
            for root in self.model.project_folders() {
                if let Some(target) = project_path(&root, file) {
                    self.toggled_dirs.remove(&root);
                    for dir in target.ancestors().skip(1).take_while(|dir| *dir != root) {
                        self.toggled_dirs.insert(dir.to_owned());
                    }
                }
            }
        }
        self.rebuild_files(true)
    }

    pub(super) fn refresh_saved_outline(&self) -> Result {
        let Some(source) = self.model.active_graph_source() else {
            return Ok(());
        };
        let tx = self.tx.clone();
        std::thread::Builder::new()
            .name("umbra-outline".into())
            .spawn(move || {
                let tree = source.tree();
                let _ = tx.send(Box::new(move |ui| {
                    if ui
                        .model
                        .active_graph_source()
                        .is_some_and(|active| Arc::ptr_eq(&active, &source))
                        && *ui.sidebar.shown_outline.borrow() != tree
                    {
                        ui.refresh_files()?;
                    }
                    Ok(())
                }));
            })?;
        Ok(())
    }

    pub(super) fn refresh_files(&self) -> Result {
        self.rebuild_files(false)
    }

    fn rebuild_files(&self, reveal: bool) -> Result {
        let mut rows = Rows {
            ui: self,
            store: ColumnTreeStore::new(&[
                ColumnType::String,
                ColumnType::String,
                ColumnType::Boxed(TypeId::of::<Target>()),
            ])?,
            open: Vec::new(),
            active: None,
            active_path: None,
        };
        let files = self
            .model
            .settings
            .project
            .enabled_entries()
            .filter(|e| e.kind == crate::project::ProjectEntryKind::File)
            .map(|e| e.path.clone());
        let mut paths = self
            .model
            .project_folders()
            .into_iter()
            .chain(files)
            .peekable();
        if paths.peek().is_none() {
            for (i, doc) in self.model.documents().iter().enumerate() {
                let row = rows.add(
                    None,
                    doc.display_name(),
                    doc.path.as_ref().map(|p| p.display().to_string()),
                    Target::Document(doc.id),
                )?;
                if i == self.model.active_index() {
                    rows.outline(row)?;
                }
            }
        }
        for path in paths {
            rows.active_path = self
                .model
                .active_document()
                .and_then(|doc| doc.path.as_deref())
                .and_then(|file| project_path(&path, file));
            rows.entry(None, path)?;
        }
        let view = &self.sidebar.view;
        self.sidebar.restoring.set(true);
        let result = (|| {
            view.set_model(Some(rows.store.model()))?;
            for iter in rows.open {
                view.expand_row(&rows.store.model().get_path(&iter)?, false)?;
            }
            if let Some(row) = rows.active {
                let path = rows.store.model().get_path(&row)?;
                view.set_cursor(&path, None, false)?;
                if reveal && let Ok(area) = view.get_cell_area(Some(&path), None) {
                    let vadj = view.get_vadjustment();
                    let top = f64::from(area.y);
                    let bottom = top + f64::from(area.height);
                    let cur = vadj.get_value();
                    let page = vadj.get_page_size();
                    if top < cur {
                        let _ = vadj.set_value(top);
                    } else if page > 0.0 && bottom > cur + page {
                        let _ = vadj.set_value(bottom - page);
                    }
                }
            }
            Ok(())
        })();
        self.sidebar.restoring.set(false);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_row_uses_the_full_project_path() {
        let root = std::env::current_dir().unwrap();
        let file = Path::new("src/../src/interface/hex/mod.rs");
        assert_eq!(
            project_path(&root, file),
            Some(root.join("src/interface/hex/mod.rs"))
        );
        assert_eq!(project_path(&root.join("src/other"), file), None);
        assert_eq!(
            project_path(&root, &root.join("src/../Cargo.toml")),
            Some(root.join("Cargo.toml"))
        );
        assert_eq!(
            project_path(Path::new("Cargo.toml"), &root.join("Cargo.toml")),
            Some("Cargo.toml".into())
        );
    }
}
