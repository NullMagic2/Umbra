use crate::document::same_path;
use crate::project::{ProjectConfig, ProjectEntryKind};
use codegraph::{ModuleOutline, ParserRegistry, ProjectIndex, Symbol, SymbolId, SymbolKind};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use thiserror::Error;

const MAX_SOURCE_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_TOOL_OVERVIEW_CHARS: usize = 16_000;
const MAX_TOOL_OUTLINE_CHARS: usize = 12_000;
const MAX_TOOL_SOURCE_CHARS: usize = 16_000;
const MAX_TOOL_DEPS_CHARS: usize = 12_000;
const MAX_TOOL_SEARCH_HITS: usize = 30;
const MAX_ADJACENT_COMMENT_CHARS: usize = 4_000;
const DEPTH_PAGE_SIZE: usize = 10;
const DEPTH_TRAVERSAL_CAP: usize = 2_048;

#[derive(Debug, Error)]
pub enum GraphError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("CodeGraph error: {0}")]
    CodeGraph(#[from] codegraph::Error),
    #[error("unknown indexed module: {0}")]
    UnknownModule(String),
    #[error("ambiguous module '{query}': matches {candidates}")]
    AmbiguousModule { query: String, candidates: String },
    #[error("unknown symbol {symbol} in {module}")]
    UnknownSymbol { module: String, symbol: String },
    #[error("invalid CodeGraph source span {start}..{end}")]
    InvalidSpan { start: usize, end: usize },
    #[error("project contains no enabled source entries")]
    EmptyProject,
}

#[derive(Debug, Clone)]
pub enum CodeLookup {
    Outline,
    Name(String),
    Lines { start: usize, end: usize },
}

pub struct CodeGraphService {
    registry: ParserRegistry,
    modules: HashMap<String, Arc<ModuleSource>>,
    project: Arc<OnceLock<ProjectIndex>>,
    roots: Vec<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct CodeGraphSnapshot {
    modules: HashMap<String, Arc<ModuleSnapshot>>,
    project: Arc<OnceLock<ProjectIndex>>,
}

#[derive(Debug, Clone)]
struct ModuleSnapshot {
    path: PathBuf,
    source: Arc<str>,
    outline: ModuleOutline,
}

// Saved text is immediately authoritative. The sidebar worker and graph
// queries share one parse of that exact version, even if another save follows.
pub(crate) struct ModuleSource {
    path: PathBuf,
    source: Arc<str>,
    parsed: OnceLock<Option<Arc<ModuleSnapshot>>>,
}

impl ModuleSource {
    fn parse(&self, registry: &ParserRegistry) -> Result<Arc<ModuleSnapshot>, GraphError> {
        let document = registry.parse_path(&self.path, self.source.to_string())?;
        Ok(Arc::new(ModuleSnapshot {
            path: self.path.clone(),
            source: self.source.clone(),
            outline: document.outline().clone(),
        }))
    }

    fn parsed(&self) -> Option<&Arc<ModuleSnapshot>> {
        self.parsed
            .get_or_init(|| self.parse(&ParserRegistry::with_defaults()).ok())
            .as_ref()
    }

    pub(crate) fn tree(&self) -> Option<ModuleTree> {
        self.parsed().map(|m| module_tree(&m.outline))
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SymbolHit {
    pub module: String,
    pub file: String,
    pub id: String,
    pub name: String,
    pub kind: String,
    pub signature: String,
    pub start_line: usize,
    pub end_line: usize,
    /// Byte offset of the declaration (for the editor; not sent to the AI).
    #[serde(skip)]
    pub start_byte: usize,
}

/// Hierarchical symbol node exposed to the Project Tree UI (straight from CodeGraph's outline).
#[derive(Debug, Clone, PartialEq)]
pub struct TreeSymbol {
    pub name: String,
    /// CodeGraph's own kind label ("function", "method", "struct", "local", …).
    pub kind_label: String,
    /// CodeGraph's one-line declaration signature.
    pub signature: String,
    pub start_line: usize,
    pub start_byte: usize,
    pub end_byte: usize,
    /// CodeGraph symbol id (what the `codegraph_*` agent tools take as `symbol_id`).
    pub id: String,
    pub is_callable: bool,
    pub is_value: bool,
    pub children: Vec<TreeSymbol>,
}

/// One module's CodeGraph outline: its language and top-level symbols.
#[derive(Debug, Clone, PartialEq)]
pub struct ModuleTree {
    pub language: String,
    pub symbols: Vec<TreeSymbol>,
}

/// Extracted source chunk shared with the Project Embeddings indexer.
#[derive(Debug, Clone)]
pub struct IndexedChunkSource {
    pub module: String,
    pub path: PathBuf,
    pub symbol_id: Option<String>,
    pub symbol_name: Option<String>,
    pub kind: String,
    pub start_line: usize,
    pub end_line: usize,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct IndexSummary {
    pub roots: Vec<PathBuf>,
    pub indexed_files: usize,
    pub skipped_files: usize,
    pub parse_failures: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct IndexStatus {
    pub modules: usize,
    pub roots: Vec<PathBuf>,
}

impl CodeGraphService {
    pub fn new() -> Self {
        Self {
            registry: ParserRegistry::with_defaults(),
            modules: HashMap::new(),
            project: Arc::default(),
            roots: Vec::new(),
        }
    }

    pub fn index_workspace(&mut self, config: &ProjectConfig) -> Result<IndexSummary, GraphError> {
        self.modules.clear();
        self.project = Arc::default();
        self.roots.clear();
        let mut summary = IndexSummary::default();
        for entry in config.enabled_entries() {
            let path = entry.path.canonicalize()?;
            if entry.kind == ProjectEntryKind::Folder {
                self.roots.push(path.clone());
                summary.roots.push(path.clone());
                self.scan_folder(&path, entry.recursive, config, &mut summary)?;
            } else {
                if let Some(parent) = path.parent() {
                    if !self.roots.iter().any(|r| r == parent) {
                        self.roots.push(parent.to_path_buf());
                    }
                }
                summary.roots.push(path.clone());
                self.scan_file_deferred(&path, config, &mut summary)?;
            }
        }
        if summary.roots.is_empty() {
            return Err(GraphError::EmptyProject);
        }
        Ok(summary)
    }

    fn scan_folder(
        &mut self,
        root: &Path,
        recursive: bool,
        config: &ProjectConfig,
        summary: &mut IndexSummary,
    ) -> Result<(), GraphError> {
        let mut stack = vec![root.to_path_buf()];
        while let Some(directory) = stack.pop() {
            let Ok(entries) = fs::read_dir(&directory) else {
                continue;
            };
            let mut batch: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|v| v.path())).collect();
            batch.sort();
            for path in batch {
                if config.excludes(&path) {
                    summary.skipped_files += 1;
                    continue;
                }
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if meta.file_type().is_symlink() {
                    continue;
                }
                if meta.is_dir() {
                    if recursive {
                        stack.push(path);
                    }
                    continue;
                }
                if meta.is_file() {
                    self.scan_file_deferred(&path, config, summary)?;
                }
            }
        }
        Ok(())
    }

    fn scan_file_deferred(
        &mut self,
        path: &Path,
        config: &ProjectConfig,
        summary: &mut IndexSummary,
    ) -> Result<(), GraphError> {
        if config.excludes(path) || self.registry.language_for_path(path).is_none() {
            summary.skipped_files += 1;
            return Ok(());
        }
        let metadata = match fs::metadata(path) {
            Ok(m) => m,
            Err(_) => {
                summary.skipped_files += 1;
                return Ok(());
            }
        };
        if metadata.len() > MAX_SOURCE_FILE_BYTES {
            summary.skipped_files += 1;
            return Ok(());
        }
        match fs::read_to_string(path) {
            Ok(source) => match self.index_source(path, source) {
                Ok(true) => summary.indexed_files += 1,
                Ok(false) => summary.skipped_files += 1,
                Err(_) => summary.parse_failures += 1,
            },
            Err(_) => summary.skipped_files += 1,
        }
        Ok(())
    }

    pub fn supports_path(path: &Path) -> bool {
        static REGISTRY: std::sync::OnceLock<ParserRegistry> = std::sync::OnceLock::new();
        REGISTRY.get_or_init(ParserRegistry::default).language_for_path(path).is_some()
    }

    pub fn index_source_if_changed(
        &mut self,
        path: impl AsRef<Path>,
        source: &str,
    ) -> Result<bool, GraphError> {
        let path = path.as_ref();
        if self.registry.language_for_path(path).is_none() {
            return Ok(false);
        }
        let key = self.module_key(path);
        if let Some(existing) = self.modules.get(&key) {
            if existing.source.as_ref() == source {
                return Ok(false);
            }
        }
        self.index_source(path, source.to_owned())
    }

    pub fn index_source(&mut self, path: impl AsRef<Path>, source: String) -> Result<bool, GraphError> {
        let path = path.as_ref();
        if self.registry.language_for_path(path).is_none() {
            return Ok(false);
        }
        let module = ModuleSource {
            path: path.to_owned(),
            source: source.into(),
            parsed: OnceLock::new(),
        };
        let parsed = module.parse(&self.registry)?;
        let _ = module.parsed.set(Some(parsed));
        self.modules.insert(self.module_key(path), Arc::new(module));
        self.project = Arc::default();
        Ok(true)
    }

    pub fn record_saved(&mut self, path: &Path, text: &str) {
        if self.registry.language_for_path(path).is_none() {
            return;
        }
        let key = self.module_key(path);
        if self.modules.get(&key).is_some_and(|m| m.source.as_ref() == text) {
            return;
        }
        self.modules.insert(
            key,
            Arc::new(ModuleSource {
                path: path.to_owned(),
                source: text.into(),
                parsed: OnceLock::new(),
            }),
        );
        self.project = Arc::default();
    }

    pub(crate) fn matching_source(&self, path: &Path, text: &str) -> Option<Arc<ModuleSource>> {
        self.modules
            .get(&self.module_key(path))
            .filter(|m| m.source.as_ref() == text)
            .cloned()
    }

    // Use the same key as index_source_if_changed. A tab opened from a
    // relative path and an absolute tool request can share one parsed buffer.
    pub(crate) fn agent_file(&self, path: &Path, lookup: &CodeLookup) -> Value {
        let module = self.module_key(path);
        let Some(file) = self.modules.get(&module).and_then(|m| m.parsed()) else {
            return json!({"ok": false, "error": "File was not indexed.", "path": path});
        };

        // Filter before limiting the outline so late definitions and nested locals are reachable.
        fn collect<'a>(nodes: &'a [Symbol], lookup: &CodeLookup, hits: &mut Vec<&'a Symbol>) {
            for node in nodes {
                if hits.len() > 100 { break; }
                let include = match lookup {
                    CodeLookup::Outline => true,
                    CodeLookup::Name(name) => *name == node.name,
                    CodeLookup::Lines { start, end } => node.span.start_line <= *end && node.span.end_line >= *start,
                };
                if include {
                    hits.push(node);
                }
                collect(&node.children, lookup, hits);
            }
        }
        let mut hits = Vec::new();
        collect(&file.outline.symbols, lookup, &mut hits);
        if let CodeLookup::Name(name) = lookup {
            match hits.as_slice() {
                [] => return json!({"ok": false, "path": path, "error": format!("No definition named {name}. Use codegraph_open_file to check the names.")}),
                [symbol] => return match symbol_source(file, &module, symbol, false) {
                    Ok(source) => json!({"ok": true, "module": module, "symbol_id": symbol.id.as_str(),
                        "content": truncate_utf8(source, MAX_TOOL_SOURCE_CHARS, "\n… [symbol source truncated]"),
                        "summary": format!("{}:{}-{} · {name}", path.display(), symbol.span.start_line, symbol.span.end_line)}),
                    Err(e) => json!({"ok": false, "error": e.to_string()}),
                },
                _ => {}
            }
        }
        if let CodeLookup::Lines { .. } = lookup {
            let symbols: Vec<_> = hits.iter().take(100).map(|s| json!({
                "name": s.name, "start_line": s.span.start_line, "end_line": s.span.end_line
            })).collect();
            return json!({"ok": true, "status": "codegraph_outline", "path": path, "module": module,
                "symbols": symbols, "symbols_truncated": hits.len() > 100,
                "summary": format!("CodeGraph definitions in range: {}", path.display()),
                "hint": "Call codegraph_get_symbol with this path and a name. For exact text spanning definitions, supply start_line, end_line and raw=true to read_file."});
        }
        let symbols: Vec<_> = hits.iter().take(100).map(|s| json!({
            "id": s.id.as_str(), "name": s.name, "kind": s.kind.label(),
            "signature": s.signature.chars().take(240).collect::<String>(),
            "start_line": s.span.start_line, "end_line": s.span.end_line
        })).collect();
        if let CodeLookup::Name(name) = lookup {
            return json!({"ok": false, "module": module, "symbols": symbols, "symbols_truncated": hits.len() > 100,
                "error": format!("Multiple definitions named {name}. Choose an id by line and call codegraph_symbol_source with module and symbol_id.")});
        }
        json!({"ok": true, "status": "codegraph_outline", "path": path, "module": module,
            "symbols": symbols, "symbols_truncated": hits.len() > 100,
            "summary": format!("CodeGraph outline: {}", path.display()),
            "hint": "Next call codegraph_get_symbol with this path and one name, or codegraph_symbol_source with module and symbol_id. Use codegraph_search_symbols for missing names."})
    }

    pub fn remove_path(&mut self, path: impl AsRef<Path>) {
        if self.modules.remove(&self.module_key(path.as_ref())).is_some() {
            self.project = Arc::default();
        }
    }

    pub fn snapshot(&self) -> CodeGraphSnapshot {
        CodeGraphSnapshot {
            modules: self
                .modules
                .iter()
                .filter_map(|(key, m)| Some((key.clone(), m.parsed()?.clone())))
                .collect(),
            project: Arc::clone(&self.project),
        }
    }

    pub fn module_count(&self) -> usize {
        self.modules.len()
    }

    pub fn status(&self) -> IndexStatus {
        IndexStatus {
            modules: self.modules.len(),
            roots: self.roots.clone(),
        }
    }

    pub fn module_name_for_path(&self, path: &Path) -> Option<String> {
        self.modules
            .iter()
            .find(|(_, d)| same_path(&d.path, path))
            .map(|(name, _)| name.clone())
    }

    fn module_key(&self, path: &Path) -> String {
        let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let best = self
            .roots
            .iter()
            .filter_map(|root| canonical.strip_prefix(root).ok().map(|rel| (root, rel)))
            .max_by_key(|(root, _)| root.components().count());
        if let Some((root, rel)) = best {
            let label = root.file_name().and_then(|v| v.to_str()).unwrap_or("project");
            format!("{label}/{}", rel.to_string_lossy().replace('\\', "/"))
        } else {
            canonical.to_string_lossy().replace('\\', "/")
        }
    }
}

impl Default for CodeGraphService {
    fn default() -> Self {
        Self::new()
    }
}

impl CodeGraphSnapshot {
    // Resolve cross-file edges once per graph version, only when queried.
    fn project(&self) -> &ProjectIndex {
        self.project.get_or_init(|| {
            let mut project = ProjectIndex::new();
            for (name, module) in &self.modules {
                project.upsert_outline_deferred(name, &module.outline);
            }
            project.resolve_all();
            project
        })
    }

    pub fn is_empty(&self) -> bool {
        self.modules.is_empty()
    }

    pub fn module_names(&self) -> Vec<String> {
        let mut names = self.modules.keys().cloned().collect::<Vec<_>>();
        names.sort();
        names
    }

    pub fn module_path(&self, module: &str) -> Option<&Path> {
        self.resolve_module_name(module)
            .ok()
            .and_then(|k| self.modules.get(&k).map(|m| m.path.as_path()))
    }

    /// The module key CodeGraph uses for `path` (what the agent tools take as `module`).
    pub fn module_name_for_path(&self, path: &Path) -> Option<String> {
        self.modules
            .iter()
            .find(|(_, d)| same_path(&d.path, path))
            .map(|(name, _)| name.clone())
    }

    pub fn module_tree_for_path(&self, path: &Path) -> Option<ModuleTree> {
        let (_, module) = self.modules.iter().find(|(_, d)| same_path(&d.path, path))?;
        Some(module_tree(&module.outline))
    }

    /// Deterministically resolves a module reference (exact key, normalized suffix, or unique basename).
    pub fn resolve_module_name(&self, query: &str) -> Result<String, GraphError> {
        let norm = query.trim().replace('\\', "/");
        if self.modules.contains_key(&norm) {
            return Ok(norm);
        }
        let mut suffix_matches: Vec<String> = self
            .modules
            .keys()
            .filter(|k| {
                k.as_str() == norm
                    || k.ends_with(&format!("/{norm}"))
                    || self
                        .modules
                        .get(*k)
                        .is_some_and(|m| m.path.to_string_lossy().replace('\\', "/").ends_with(&norm))
            })
            .cloned()
            .collect();
        suffix_matches.sort();
        if suffix_matches.len() == 1 {
            return Ok(suffix_matches.remove(0));
        }
        if suffix_matches.len() > 1 {
            return Err(GraphError::AmbiguousModule {
                query: query.to_owned(),
                candidates: suffix_matches.join(", "),
            });
        }
        let mut stem_matches: Vec<String> = self
            .modules
            .keys()
            .filter(|k| {
                Path::new(k)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|stem| stem.eq_ignore_ascii_case(&norm))
            })
            .cloned()
            .collect();
        stem_matches.sort();
        if stem_matches.len() == 1 {
            return Ok(stem_matches.remove(0));
        }
        if stem_matches.len() > 1 {
            return Err(GraphError::AmbiguousModule {
                query: query.to_owned(),
                candidates: stem_matches.join(", "),
            });
        }
        Err(GraphError::UnknownModule(query.to_owned()))
    }

    pub fn project_overview(&self) -> String {
        let mut out = String::new();
        for name in self.module_names() {
            if let Some(module) = self.modules.get(&name) {
                out.push_str(&format!("MODULE {name} ({})\n", module.path.display()));
                out.push_str(&module.outline.to_text_tree());
                out.push_str("\n\n");
            }
        }
        let relationships = self.project().to_text();
        if !relationships.is_empty() {
            out.push_str("PROJECT RELATIONSHIPS\n");
            out.push_str(&relationships);
            out.push('\n');
        }
        out.trim().to_owned()
    }

    pub fn compact_overview(&self, max_chars: usize) -> String {
        truncate_utf8(
            self.project_overview(),
            max_chars,
            "\n… [CodeGraph overview truncated; use module/symbol tools]",
        )
    }

    pub fn outline_for(&self, module: &str) -> Result<String, GraphError> {
        let key = self.resolve_module_name(module)?;
        let m = &self.modules[&key];
        Ok(format!(
            "FILE: {} (module: {key})\n{}",
            m.path.display(),
            m.outline.to_text_tree_with_locals()
        ))
    }

    pub fn compact_outline_for(&self, module: &str, max_chars: usize) -> Result<String, GraphError> {
        let key = self.resolve_module_name(module)?;
        let m = &self.modules[&key];
        Ok(truncate_utf8(
            format!("FILE: {} (module: {key})\n{}", m.path.display(), m.outline.to_text_tree()),
            max_chars,
            "\n… [outline truncated; call codegraph_module_outline for full details]",
        ))
    }

    pub fn search_symbols(&self, query: &str, limit: usize) -> Vec<SymbolHit> {
        let needle = query.to_ascii_lowercase();
        let mut hits = Vec::new();
        for module_name in self.module_names() {
            if let Some(module) = self.modules.get(&module_name) {
                let file = module.path.display().to_string();
                collect_symbol_hits(
                    &module_name,
                    &file,
                    &module.outline.symbols,
                    &needle,
                    &mut hits,
                    limit,
                );
            }
            if hits.len() >= limit {
                break;
            }
        }
        hits
    }

    /// Project functions and data types named exactly `name`, each with the name of the symbol it is nested in (e.g. its impl or class).
    pub fn find_definitions(&self, name: &str) -> Vec<(SymbolHit, Option<String>)> {
        fn walk(
            module: &str,
            file: &str,
            symbols: &[Symbol],
            parent: Option<&Symbol>,
            name: &str,
            out: &mut Vec<(SymbolHit, Option<String>)>,
        ) {
            for symbol in symbols {
                let wanted = matches!(
                    symbol.kind,
                    SymbolKind::Function
                        | SymbolKind::Method
                        | SymbolKind::Procedure
                        | SymbolKind::Constructor
                        | SymbolKind::Destructor
                        | SymbolKind::Class
                        | SymbolKind::Struct
                        | SymbolKind::Enum
                        | SymbolKind::Trait
                        | SymbolKind::Interface
                        | SymbolKind::TypeAlias
                        | SymbolKind::Constant
                );
                if wanted && symbol.name == name {
                    let parent_name = parent.map(|p| {
                        // An impl block's name is its signature ("impl Display for Foo"); keep the type.
                        p.name.rsplit(' ').next().unwrap_or(&p.name).to_owned()
                    });
                    out.push((
                        SymbolHit {
                            module: module.to_owned(),
                            file: file.to_owned(),
                            id: symbol.id.as_str().to_owned(),
                            name: symbol.name.clone(),
                            kind: format!("{:?}", symbol.kind),
                            signature: symbol.signature.clone(),
                            start_line: symbol.span.start_line,
                            end_line: symbol.span.end_line,
                            start_byte: symbol.span.start_byte,
                        },
                        parent_name,
                    ));
                }
                walk(module, file, &symbol.children, Some(symbol), name, out);
            }
        }
        let mut out = Vec::new();
        for module_name in self.module_names() {
            if let Some(module) = self.modules.get(&module_name) {
                let file = module.path.display().to_string();
                walk(&module_name, &file, &module.outline.symbols, None, name, &mut out);
            }
        }
        out
    }

    /// Returns symbol source with file/line citation and bounded adjacent comments above & below.
    pub fn symbol_source_with_context(
        &self,
        module: &str,
        symbol_id: &str,
        body_only: bool,
    ) -> Result<String, GraphError> {
        let key = self.resolve_module_name(module)?;
        let m = &self.modules[&key];
        let id = SymbolId::from(symbol_id);
        let symbol = m.outline.find(&id).ok_or_else(|| GraphError::UnknownSymbol {
            module: key.clone(),
            symbol: symbol_id.to_owned(),
        })?;
        symbol_source(m, &key, symbol, body_only)
    }

    pub fn dependencies(&self, module: &str, symbol_id: &str) -> Result<Value, GraphError> {
        let key = self.resolve_module_name(module)?;
        let m = &self.modules[&key];
        let id = SymbolId::from(symbol_id);
        let sym = m.outline.find(&id).ok_or_else(|| GraphError::UnknownSymbol {
            module: key.clone(),
            symbol: symbol_id.to_owned(),
        })?;
        let local_outgoing = m
            .outline
            .dependencies
            .dependencies_of(&id)
            .into_iter()
            .map(|e| format_dependency_with_lines(e, m))
            .collect::<Vec<_>>();
        let local_incoming = m
            .outline
            .dependencies
            .dependents_of(&id)
            .into_iter()
            .map(|e| format_dependency_with_lines(e, m))
            .collect::<Vec<_>>();
        let cross_outgoing = self
            .project()
            .cross_dependencies_of(&key, &id)
            .into_iter()
            .map(|e| self.format_cross_outgoing(e))
            .collect::<Vec<_>>();
        let cross_incoming = self
            .project()
            .cross_dependents_of(&key, &id)
            .into_iter()
            .map(|e| self.format_cross_incoming(e))
            .collect::<Vec<_>>();
        Ok(json!({
            "module": key,
            "file": m.path.display().to_string(),
            "symbol": symbol_id,
            "name": sym.name,
            "line": sym.span.start_line,
            "outgoing": local_outgoing,
            "incoming": local_incoming,
            "cross_module_outgoing": cross_outgoing,
            "cross_module_incoming": cross_incoming,
        }))
    }

    /// Breadth-first graph traversal returning symbols at exact shortest distance `depth` (1..=16).
    pub fn dependencies_at_depth(
        &self,
        module: &str,
        symbol_id: &str,
        direction: &str,
        depth: usize,
        page: usize,
    ) -> Result<Value, GraphError> {
        let key = self.resolve_module_name(module)?;
        let m = &self.modules[&key];
        let start_id = SymbolId::from(symbol_id);
        if m.outline.find(&start_id).is_none() {
            return Err(GraphError::UnknownSymbol {
                module: key,
                symbol: symbol_id.to_owned(),
            });
        }
        let target_depth = depth.clamp(1, 16);
        let dir = direction.trim().to_ascii_lowercase();
        let follow_out = dir == "callees" || dir == "outgoing" || dir == "both";
        let follow_in = dir == "callers" || dir == "incoming" || dir == "both";

        let mut visited: HashSet<(String, String)> = HashSet::new();
        let mut queue: VecDeque<(String, String, usize)> = VecDeque::new();
        visited.insert((key.clone(), symbol_id.to_owned()));
        queue.push_back((key.clone(), symbol_id.to_owned(), 0));

        let mut at_depth: Vec<Value> = Vec::new();
        let mut capped = false;

        while let Some((cur_mod, cur_sym, dist)) = queue.pop_front() {
            if dist >= target_depth {
                continue;
            }
            let next_dist = dist + 1;
            let mut neighbors: Vec<(String, String, &'static str)> = Vec::new();
            let cur_id = SymbolId::from(cur_sym.as_str());
            if let Some(cm) = self.modules.get(&cur_mod) {
                if follow_out {
                    for e in cm.outline.dependencies.dependencies_of(&cur_id) {
                        if let codegraph::DependencyTarget::Symbol(tid) = &e.target {
                            neighbors.push((cur_mod.clone(), tid.as_str().to_owned(), "callee"));
                        }
                    }
                    for e in self.project().cross_dependencies_of(&cur_mod, &cur_id) {
                        neighbors.push((
                            e.to_module.clone(),
                            e.to_symbol.as_str().to_owned(),
                            "callee",
                        ));
                    }
                }
                if follow_in {
                    for e in cm.outline.dependencies.dependents_of(&cur_id) {
                        neighbors.push((cur_mod.clone(), e.from.as_str().to_owned(), "caller"));
                    }
                    for e in self.project().cross_dependents_of(&cur_mod, &cur_id) {
                        neighbors.push((
                            e.from_module.clone(),
                            e.from_symbol.as_str().to_owned(),
                            "caller",
                        ));
                    }
                }
            }
            for (nm, ns, rel) in neighbors {
                if visited.len() >= DEPTH_TRAVERSAL_CAP {
                    capped = true;
                    break;
                }
                if visited.insert((nm.clone(), ns.clone())) {
                    if next_dist == target_depth {
                        let (file, name, line) = self.describe_symbol(&nm, &ns);
                        at_depth.push(json!({
                            "module": nm,
                            "file": file,
                            "symbol_id": ns,
                            "name": name,
                            "line": line,
                            "relation": rel,
                            "distance": next_dist,
                        }));
                    } else {
                        queue.push_back((nm, ns, next_dist));
                    }
                }
            }
            if capped {
                break;
            }
        }

        let total = at_depth.len();
        let page = page.max(1);
        let start = (page - 1).saturating_mul(DEPTH_PAGE_SIZE);
        let items: Vec<Value> = at_depth.into_iter().skip(start).take(DEPTH_PAGE_SIZE).collect();
        let total_pages = total.div_ceil(DEPTH_PAGE_SIZE).max(1);
        Ok(json!({
            "root_module": key,
            "root_symbol": symbol_id,
            "direction": dir,
            "depth": target_depth,
            "page": page,
            "total_pages": total_pages,
            "total_matches": total,
            "traversal_capped": capped,
            "items": items,
        }))
    }

    /// Focused neighborhood view: target source+citation, direct callers, direct callees, and public entry points.
    pub fn focus(&self, module: &str, symbol_id: &str) -> Result<Value, GraphError> {
        let key = self.resolve_module_name(module)?;
        let m = &self.modules[&key];
        let id = SymbolId::from(symbol_id);
        let sym = m.outline.find(&id).ok_or_else(|| GraphError::UnknownSymbol {
            module: key.clone(),
            symbol: symbol_id.to_owned(),
        })?;
        let source = truncate_utf8(
            self.symbol_source_with_context(&key, symbol_id, false)?,
            6_000,
            "\n… [truncated]",
        );
        let deps = self.dependencies(&key, symbol_id)?;
        let entry_points: Vec<Value> = m
            .outline
            .symbols
            .iter()
            .filter(|s| {
                s.name == "main"
                    || s.signature.contains("pub ")
                    || matches!(s.kind, SymbolKind::Function | SymbolKind::Method)
            })
            .take(15)
            .map(|s| {
                json!({
                    "symbol_id": s.id.as_str(),
                    "name": s.name,
                    "kind": format!("{:?}", s.kind),
                    "line": s.span.start_line,
                })
            })
            .collect();
        Ok(json!({
            "module": key,
            "file": m.path.display().to_string(),
            "symbol_id": symbol_id,
            "name": sym.name,
            "lines": format!("{}-{}", sym.span.start_line, sym.span.end_line),
            "source": source,
            "dependencies": deps,
            "module_entry_points": entry_points,
        }))
    }

    /// Paginated exact type definitions across the project or a single module.
    pub fn types(&self, module: Option<&str>, query: Option<&str>, page: usize) -> Result<Value, GraphError> {
        let needle = query.unwrap_or("").trim().to_ascii_lowercase();
        let target_modules: Vec<String> = if let Some(m) = module.filter(|s| !s.trim().is_empty()) {
            vec![self.resolve_module_name(m)?]
        } else {
            self.module_names()
        };
        let mut items = Vec::new();
        for mod_name in target_modules {
            if let Some(m) = self.modules.get(&mod_name) {
                collect_type_symbols(&mod_name, &m.path, &m.outline.symbols, &needle, &mut items);
            }
        }
        let total = items.len();
        let page = page.max(1);
        let start = (page - 1).saturating_mul(DEPTH_PAGE_SIZE);
        let page_items: Vec<Value> = items.into_iter().skip(start).take(DEPTH_PAGE_SIZE).collect();
        Ok(json!({
            "page": page,
            "total_pages": total.div_ceil(DEPTH_PAGE_SIZE).max(1),
            "total_types": total,
            "types": page_items,
        }))
    }

    /// Compares type definitions & spellings across 2–4 resolved modules.
    pub fn compare_types(&self, module_queries: &[String]) -> Result<Value, GraphError> {
        if module_queries.len() < 2 || module_queries.len() > 4 {
            return Err(GraphError::UnknownModule(
                "codegraph_compare_types requires between 2 and 4 modules".to_owned(),
            ));
        }
        let mut resolved = Vec::new();
        for q in module_queries {
            resolved.push(self.resolve_module_name(q)?);
        }
        // Map normalized type name -> list of (module, file, exact_name, kind, signature, line)
        let mut by_lower: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        for mod_name in &resolved {
            if let Some(m) = self.modules.get(mod_name) {
                let mut found = Vec::new();
                collect_type_symbols(mod_name, &m.path, &m.outline.symbols, "", &mut found);
                for item in found {
                    let key = item["name"].as_str().unwrap_or("").to_ascii_lowercase();
                    by_lower.entry(key).or_default().push(item);
                }
            }
        }
        let mut shared = Vec::new();
        let mut spelling_diffs = Vec::new();
        let mut unique_only = Vec::new();
        for (_lower, entries) in by_lower {
            let distinct_modules: HashSet<&str> = entries
                .iter()
                .filter_map(|e| e["module"].as_str())
                .collect();
            if distinct_modules.len() > 1 {
                let exact_names: HashSet<&str> = entries
                    .iter()
                    .filter_map(|e| e["name"].as_str())
                    .collect();
                let sigs: HashSet<&str> = entries
                    .iter()
                    .filter_map(|e| e["signature"].as_str())
                    .collect();
                if exact_names.len() == 1 && sigs.len() == 1 {
                    shared.push(json!({"entries": entries}));
                } else {
                    spelling_diffs.push(json!({"entries": entries}));
                }
            } else if let Some(only) = entries.into_iter().next() {
                unique_only.push(only);
            }
        }
        Ok(json!({
            "modules": resolved,
            "matching_types": shared,
            "differing_spellings_or_signatures": spelling_diffs,
            "module_unique_types_count": unique_only.len(),
            "module_unique_types_sample": unique_only.into_iter().take(20).collect::<Vec<_>>(),
        }))
    }

    /// Exact literal text search across all indexed project files with 1-based line citations.
    pub fn exact_search(&self, query: &str, case_sensitive: bool, max_results: usize) -> Value {
        let needle = query.trim();
        if needle.is_empty() {
            return json!({"error": "query must not be empty", "matches": []});
        }
        let limit = max_results.clamp(1, 100);
        let needle_cmp = if case_sensitive {
            needle.to_owned()
        } else {
            needle.to_ascii_lowercase()
        };
        let mut matches = Vec::new();
        for mod_name in self.module_names() {
            let Some(m) = self.modules.get(&mod_name) else {
                continue;
            };
            for (idx, line) in m.source.lines().enumerate() {
                let found = if case_sensitive {
                    line.contains(&needle_cmp)
                } else {
                    line.to_ascii_lowercase().contains(&needle_cmp)
                };
                if found {
                    matches.push(json!({
                        "module": mod_name,
                        "file": m.path.display().to_string(),
                        "line": idx + 1,
                        "text": truncate_utf8(line.trim().to_owned(), 240, "…"),
                    }));
                    if matches.len() >= limit {
                        break;
                    }
                }
            }
            if matches.len() >= limit {
                break;
            }
        }
        json!({
            "query": needle,
            "case_sensitive": case_sensitive,
            "count": matches.len(),
            "matches": matches,
        })
    }

    /// Extracts semantic/lexical chunks from all indexed modules for Project Embeddings.
    pub fn export_embedding_chunks(&self) -> Vec<IndexedChunkSource> {
        let mut out = Vec::new();
        for mod_name in self.module_names() {
            let Some(m) = self.modules.get(&mod_name) else {
                continue;
            };
            let before = out.len();
            collect_symbol_chunks(&mod_name, m, &m.outline.symbols, &mut out);
            // If a file had no extracted top-level symbols, chunk the whole file by lines.
            if out.len() == before && !m.source.trim().is_empty() {
                let line_count = m.source.lines().count().max(1);
                out.push(IndexedChunkSource {
                    module: mod_name.clone(),
                    path: m.path.clone(),
                    symbol_id: None,
                    symbol_name: None,
                    kind: "file".to_owned(),
                    start_line: 1,
                    end_line: line_count,
                    text: m.source.to_string(),
                });
            }
        }
        out
    }

    fn describe_symbol(&self, module: &str, symbol_id: &str) -> (String, String, usize) {
        if let Some(m) = self.modules.get(module) {
            let file = m.path.display().to_string();
            if let Some(sym) = m.outline.find(&SymbolId::from(symbol_id)) {
                return (file, sym.name.clone(), sym.span.start_line);
            }
            return (file, symbol_id.to_owned(), 1);
        }
        (module.to_owned(), symbol_id.to_owned(), 1)
    }

    fn format_cross_outgoing(&self, e: &codegraph::CrossModuleDependencyEdge) -> Value {
        let (file, name, line) = self.describe_symbol(&e.to_module, e.to_symbol.as_str());
        json!({
            "kind": format!("{:?}", e.kind),
            "to_module": e.to_module.as_str(),
            "to_file": file,
            "to_symbol": e.to_symbol.as_str(),
            "to_name": name,
            "to_line": line,
            "resolution": format!("{:?}", e.resolution),
            "dispatch": format!("{:?}", e.dispatch),
        })
    }

    fn format_cross_incoming(&self, e: &codegraph::CrossModuleDependencyEdge) -> Value {
        let (file, name, line) = self.describe_symbol(&e.from_module, e.from_symbol.as_str());
        json!({
            "kind": format!("{:?}", e.kind),
            "from_module": e.from_module.as_str(),
            "from_file": file,
            "from_symbol": e.from_symbol.as_str(),
            "from_name": name,
            "from_line": line,
            "resolution": format!("{:?}", e.resolution),
            "dispatch": format!("{:?}", e.dispatch),
        })
    }

    pub fn tool_result(&self, name: &str, arguments: &Value) -> String {
        let result: Result<String, String> = match name {
            "codegraph_project_overview" => Ok(self.compact_overview(MAX_TOOL_OVERVIEW_CHARS)),
            "codegraph_module_outline" => arguments
                .get("module")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing string argument 'module'".to_owned())
                .and_then(|m| {
                    self.outline_for(m)
                        .map(|o| truncate_utf8(o, MAX_TOOL_OUTLINE_CHARS, "\n… [outline truncated]"))
                        .map_err(|e| e.to_string())
                }),
            "codegraph_search_symbols" => arguments
                .get("query")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing string argument 'query'".to_owned())
                .and_then(|q| {
                    serde_json::to_string(&self.search_symbols(q, MAX_TOOL_SEARCH_HITS))
                        .map_err(|e| e.to_string())
                }),
            "codegraph_symbol_source" => {
                let module = arguments
                    .get("module")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing string argument 'module'".to_owned());
                let symbol = arguments
                    .get("symbol_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing string argument 'symbol_id'".to_owned());
                let body = arguments
                    .get("body_only")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                module.and_then(|m| {
                    symbol.and_then(|s| {
                        self.symbol_source_with_context(m, s, body)
                            .map(|src| {
                                truncate_utf8(src, MAX_TOOL_SOURCE_CHARS, "\n… [symbol source truncated]")
                            })
                            .map_err(|e| e.to_string())
                    })
                })
            }
            "codegraph_dependencies" => {
                let module = arguments
                    .get("module")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing string argument 'module'".to_owned());
                let symbol = arguments
                    .get("symbol_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing string argument 'symbol_id'".to_owned());
                module.and_then(|m| {
                    symbol.and_then(|s| {
                        self.dependencies(m, s)
                            .map_err(|e| e.to_string())
                            .and_then(|v| {
                                serde_json::to_string(&v)
                                    .map(|s| {
                                        truncate_utf8(s, MAX_TOOL_DEPS_CHARS, "\n… [dependencies truncated]")
                                    })
                                    .map_err(|e| e.to_string())
                            })
                    })
                })
            }
            "codegraph_dependencies_at_depth" => {
                let module = arguments
                    .get("module")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing string argument 'module'".to_owned());
                let symbol = arguments
                    .get("symbol_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing string argument 'symbol_id'".to_owned());
                let direction = arguments
                    .get("direction")
                    .and_then(Value::as_str)
                    .unwrap_or("both");
                let depth = arguments.get("depth").and_then(Value::as_u64).unwrap_or(1) as usize;
                let page = arguments.get("page").and_then(Value::as_u64).unwrap_or(1) as usize;
                module.and_then(|m| {
                    symbol.and_then(|s| {
                        self.dependencies_at_depth(m, s, direction, depth, page)
                            .map_err(|e| e.to_string())
                            .and_then(|v| serde_json::to_string(&v).map_err(|e| e.to_string()))
                    })
                })
            }
            "codegraph_focus" => {
                let module = arguments
                    .get("module")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing string argument 'module'".to_owned());
                let symbol = arguments
                    .get("symbol_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing string argument 'symbol_id'".to_owned());
                module.and_then(|m| {
                    symbol.and_then(|s| {
                        self.focus(m, s)
                            .map_err(|e| e.to_string())
                            .and_then(|v| {
                                serde_json::to_string(&v)
                                    .map(|s| truncate_utf8(s, MAX_TOOL_SOURCE_CHARS, "\n… [focus truncated]"))
                                    .map_err(|e| e.to_string())
                            })
                    })
                })
            }
            "codegraph_types" => {
                let module = arguments.get("module").and_then(Value::as_str);
                let query = arguments.get("query").and_then(Value::as_str);
                let page = arguments.get("page").and_then(Value::as_u64).unwrap_or(1) as usize;
                self.types(module, query, page)
                    .map_err(|e| e.to_string())
                    .and_then(|v| serde_json::to_string(&v).map_err(|e| e.to_string()))
            }
            "codegraph_compare_types" => {
                let modules: Vec<String> = arguments
                    .get("modules")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                self.compare_types(&modules)
                    .map_err(|e| e.to_string())
                    .and_then(|v| serde_json::to_string(&v).map_err(|e| e.to_string()))
            }
            "project_exact_search" => {
                let query = arguments
                    .get("query")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing string argument 'query'".to_owned());
                let case_sensitive = arguments
                    .get("case_sensitive")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let max_results = arguments
                    .get("max_results")
                    .and_then(Value::as_u64)
                    .unwrap_or(20) as usize;
                query.and_then(|q| {
                    serde_json::to_string(&self.exact_search(q, case_sensitive, max_results))
                        .map_err(|e| e.to_string())
                })
            }
            _ => Err(format!("unknown tool: {name}")),
        };
        result.unwrap_or_else(|e| format!("ERROR: {e}"))
    }
}

/// Parses a single source buffer on a worker thread and returns its hierarchical tree symbols.
pub fn parse_symbols_for_buffer(path: &Path, source: String) -> Option<ModuleTree> {
    let registry = ParserRegistry::with_defaults();
    registry.language_for_path(path)?;
    registry
        .parse_path(path, source)
        .ok()
        .map(|doc| module_tree(doc.outline()))
}

fn module_tree(outline: &codegraph::ModuleOutline) -> ModuleTree {
    ModuleTree {
        language: outline.language.as_str().to_owned(),
        symbols: to_tree_symbols(&outline.symbols),
    }
}

fn to_tree_symbols(symbols: &[Symbol]) -> Vec<TreeSymbol> {
    use codegraph::SymbolKind as K;
    symbols
        .iter()
        .map(|s| TreeSymbol {
            name: s.name.clone(),
            kind_label: s.kind.label().to_owned(),
            signature: s.signature.split_whitespace().collect::<Vec<_>>().join(" "),
            start_line: s.span.start_line,
            start_byte: s.span.start_byte,
            end_byte: s.span.end_byte,
            id: s.id.as_str().to_owned(),
            is_callable: matches!(
                s.kind,
                K::Function | K::Method | K::Procedure | K::Constructor | K::Destructor | K::ImportedFunction
            ),
            is_value: matches!(
                s.kind,
                K::GlobalVariable | K::LocalVariable | K::Constant | K::Field | K::Property
            ),
            children: to_tree_symbols(&s.children),
        })
        .collect()
}

fn collect_symbol_hits(
    module: &str,
    file: &str,
    symbols: &[Symbol],
    needle: &str,
    out: &mut Vec<SymbolHit>,
    limit: usize,
) {
    for symbol in symbols {
        if out.len() >= limit {
            return;
        }
        if needle.is_empty()
            || symbol.name.to_ascii_lowercase().contains(needle)
            || symbol.signature.to_ascii_lowercase().contains(needle)
        {
            out.push(SymbolHit {
                module: module.to_owned(),
                file: file.to_owned(),
                id: symbol.id.as_str().to_owned(),
                name: symbol.name.clone(),
                kind: format!("{:?}", symbol.kind),
                signature: symbol.signature.clone(),
                start_line: symbol.span.start_line,
                end_line: symbol.span.end_line,
                start_byte: symbol.span.start_byte,
            });
        }
        collect_symbol_hits(module, file, &symbol.children, needle, out, limit);
    }
}

fn is_type_kind(kind: SymbolKind) -> bool {
    matches!(
        kind,
        SymbolKind::Struct
            | SymbolKind::Enum
            | SymbolKind::Class
            | SymbolKind::Interface
            | SymbolKind::Trait
            | SymbolKind::TypeAlias
    )
}

fn collect_type_symbols(
    module: &str,
    path: &Path,
    symbols: &[Symbol],
    needle: &str,
    out: &mut Vec<Value>,
) {
    for s in symbols {
        if is_type_kind(s.kind)
            && (needle.is_empty()
                || s.name.to_ascii_lowercase().contains(needle)
                || s.signature.to_ascii_lowercase().contains(needle))
        {
            out.push(json!({
                "module": module,
                "file": path.display().to_string(),
                "symbol_id": s.id.as_str(),
                "name": s.name,
                "kind": format!("{:?}", s.kind),
                "signature": s.signature,
                "start_line": s.span.start_line,
                "end_line": s.span.end_line,
            }));
        }
        collect_type_symbols(module, path, &s.children, needle, out);
    }
}

fn collect_symbol_chunks(
    module: &str,
    snapshot: &ModuleSnapshot,
    symbols: &[Symbol],
    out: &mut Vec<IndexedChunkSource>,
) {
    for s in symbols {
        if let Ok(slice) = source_slice(&snapshot.source, s.span.start_byte, s.span.end_byte) {
            if !slice.trim().is_empty() {
                out.push(IndexedChunkSource {
                    module: module.to_owned(),
                    path: snapshot.path.clone(),
                    symbol_id: Some(s.id.as_str().to_owned()),
                    symbol_name: Some(s.name.clone()),
                    kind: format!("{:?}", s.kind),
                    start_line: s.span.start_line,
                    end_line: s.span.end_line,
                    text: slice.to_owned(),
                });
            }
        }
        if !s.children.is_empty() {
            collect_symbol_chunks(module, snapshot, &s.children, out);
        }
    }
}

fn is_comment_line(line: &str) -> bool {
    let t = line.trim();
    t.starts_with("//")
        || t.starts_with('#')
        || t.starts_with("/*")
        || t.starts_with('*')
        || t.starts_with("*/")
        || t.starts_with("--")
        || t.starts_with("<!--")
}

/// Extracts comments immediately above and below a 1-based line range, allowing
/// at most one blank line between the comment block and the symbol, bounded to
/// `MAX_ADJACENT_COMMENT_CHARS` on each side.
pub fn adjacent_comments(source: &str, start_line: usize, end_line: usize) -> (String, String) {
    let lines: Vec<&str> = source.lines().collect();
    if lines.is_empty() {
        return (String::new(), String::new());
    }

    // Above
    let mut above_lines = Vec::new();
    let mut idx = start_line.saturating_sub(2) as isize;
    let mut blanks_seen = 0usize;
    let mut started_comments = false;
    while idx >= 0 {
        let line = lines[idx as usize];
        if line.trim().is_empty() {
            if started_comments || blanks_seen >= 1 {
                break;
            }
            blanks_seen += 1;
        } else if is_comment_line(line) {
            started_comments = true;
            above_lines.push(line);
        } else {
            break;
        }
        idx -= 1;
    }
    above_lines.reverse();
    let above = truncate_utf8(above_lines.join("\n"), MAX_ADJACENT_COMMENT_CHARS, "…");

    // Below
    let mut below_lines = Vec::new();
    let mut j = end_line;
    let mut blanks_below = 0usize;
    let mut started_below = false;
    while j < lines.len() {
        let line = lines[j];
        if line.trim().is_empty() {
            if started_below || blanks_below >= 1 {
                break;
            }
            blanks_below += 1;
        } else if is_comment_line(line) {
            started_below = true;
            below_lines.push(line);
        } else {
            break;
        }
        j += 1;
    }
    let below = truncate_utf8(below_lines.join("\n"), MAX_ADJACENT_COMMENT_CHARS, "…");
    (above, below)
}

fn format_dependency_with_lines(edge: &codegraph::DependencyEdge, m: &ModuleSnapshot) -> Value {
    let from_line = m
        .outline
        .find(&edge.from)
        .map(|s| s.span.start_line)
        .unwrap_or(1);
    let target = match &edge.target {
        codegraph::DependencyTarget::Symbol(id) => {
            let line = m.outline.find(id).map(|s| s.span.start_line).unwrap_or(1);
            json!({"symbol": id.as_str(), "line": line})
        }
        codegraph::DependencyTarget::Name(name) => json!({"name": name}),
    };
    json!({
        "from": edge.from.as_str(),
        "from_line": from_line,
        "target": target,
        "kind": format!("{:?}", edge.kind),
        "dispatch": format!("{:?}", edge.dispatch),
        "resolution": format!("{:?}", edge.resolution),
        "occurrences": edge.occurrences,
    })
}

fn symbol_source(m: &ModuleSnapshot, key: &str, symbol: &Symbol, body_only: bool) -> Result<String, GraphError> {
    let span = if body_only { symbol.body_span.unwrap_or(symbol.span) } else { symbol.span };
    let body = source_slice(&m.source, span.start_byte, span.end_byte)?;
    let (above, below) = adjacent_comments(&m.source, symbol.span.start_line, symbol.span.end_line);
    let mut out = format!(
        "// Citation: {}:{}-{} (module: {key}, symbol: {})\n",
        m.path.display(),
        span.start_line,
        span.end_line,
        symbol.name
    );
    if !above.is_empty() {
        out.push_str("// [Adjacent comment above]\n");
        out.push_str(&above);
        out.push('\n');
    }
    out.push_str(body);
    if !below.is_empty() {
        out.push_str("\n// [Adjacent comment below]\n");
        out.push_str(&below);
    }
    Ok(out)
}

fn source_slice(source: &str, start: usize, end: usize) -> Result<&str, GraphError> {
    source.get(start..end).ok_or(GraphError::InvalidSpan { start, end })
}

fn truncate_utf8(text: String, max_chars: usize, notice: &str) -> String {
    if text.chars().count() <= max_chars {
        text
    } else {
        crate::util::truncate_with_suffix(&text, max_chars, notice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn agent_retrieval_is_symbol_scoped_with_comments_and_citations() {
        let mut s = CodeGraphService::new();
        s.index_source(
            "sample.rs",
            "// Adds two numbers\n\npub fn add(a:i32,b:i32)->i32{a+b}\n// trailing note\nfn main(){let _=add(1,2);}\n".into(),
        )
        .unwrap();
        let snap = s.snapshot();
        let hit = snap.search_symbols("add", 10).into_iter().next().unwrap();
        let ctx = snap.symbol_source_with_context(&hit.module, &hit.id, false).unwrap();
        assert!(ctx.contains("fn add"));
        assert!(!ctx.contains("fn main"));
        assert!(ctx.contains("Citation:"));
        assert!(ctx.contains("Adds two numbers"));
        assert!(ctx.contains("trailing note"));
    }

    #[test]
    fn saves_defer_parsing_and_reuse_only_matching_graph_versions() {
        let mut graph = CodeGraphService::new();
        let file = Path::new("saved.rs");
        let first = "fn first() {}";
        graph.record_saved(file, first);
        let source = graph.matching_source(file, first).unwrap();
        assert!(source.parsed.get().is_none());
        let tree = source.tree().unwrap();
        assert_eq!(tree.symbols[0].name, "first");
        let old = graph.snapshot();
        assert!(graph.project.get().is_none());
        old.project();
        graph.record_saved(file, first);
        assert!(Arc::ptr_eq(&old.project, &graph.snapshot().project));
        graph.record_saved(file, "fn second() {}");
        assert!(graph.matching_source(file, first).is_none());
        assert!(graph.project.get().is_none());
        assert_eq!(graph.snapshot().module_tree_for_path(file).unwrap().symbols[0].name, "second");
        assert_eq!(old.module_tree_for_path(file).unwrap(), tree);
    }

    #[test]
    fn index_source_if_changed_skips_identical_content() {
        let mut s = CodeGraphService::new();
        assert!(s.index_source_if_changed("sample.rs", "fn a(){}").unwrap());
        assert!(!s.index_source_if_changed("sample.rs", "fn a(){}").unwrap());
        assert!(s.index_source_if_changed("sample.rs", "fn b(){}").unwrap());
    }

    #[test]
    fn unknown_agent_tool_fails_closed() {
        let s = CodeGraphService::new();
        assert!(s.snapshot().tool_result("read_full_file", &json!({})).starts_with("ERROR: unknown tool"));
        assert!(s.snapshot().tool_result("codegraph_symbol_source", &json!({"module": "x"})).starts_with("ERROR:"));
    }

    #[test]
    fn depth_focus_types_compare_and_exact_search_work() {
        let mut s = CodeGraphService::new();
        s.index_source("a.rs", "pub struct User { pub id: u32 }\nfn helper() -> u32 { 1 }\npub fn mid() -> u32 { helper() }\npub fn entry() -> u32 { mid() }\n".into()).unwrap();
        s.index_source("b.rs", "pub struct User { pub id: u64 }\npub struct Account { pub active: bool }\n".into()).unwrap();
        let snap = s.snapshot();

        let entry = snap.search_symbols("entry", 5).into_iter().next().unwrap();
        let d2 = snap.dependencies_at_depth(&entry.module, &entry.id, "callees", 2, 1).unwrap();
        assert_eq!(d2["depth"], 2);
        assert!(d2["items"].as_array().unwrap().iter().any(|i| i["name"] == "helper"));

        let focus = snap.focus(&entry.module, &entry.id).unwrap();
        assert!(focus["source"].as_str().unwrap().contains("fn entry"));

        let types = snap.types(None, Some("user"), 1).unwrap();
        assert_eq!(types["total_types"], 2);

        let cmp = snap.compare_types(&["a.rs".into(), "b.rs".into()]).unwrap();
        assert!(!cmp["differing_spellings_or_signatures"].as_array().unwrap().is_empty()
            || !cmp["matching_types"].as_array().unwrap().is_empty());

        let exact = snap.exact_search("Account", true, 10);
        assert_eq!(exact["count"], 1);
    }

    #[test]
    fn workspace_reindex_respects_exclusions() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("a.rs"), "fn a(){}").unwrap();
        fs::create_dir(dir.path().join("target")).unwrap();
        fs::write(dir.path().join("target").join("ignored.rs"), "fn ignored(){}").unwrap();
        let cfg = ProjectConfig::from_root(dir.path().to_path_buf());
        let mut service = CodeGraphService::new();
        let summary = service.index_workspace(&cfg).unwrap();
        assert_eq!(summary.indexed_files, 1);
        fs::write(dir.path().join("b.rs"), "fn b(){}").unwrap();
        let summary = service.index_workspace(&cfg).unwrap();
        assert_eq!(summary.indexed_files, 2);
        assert_eq!(service.module_count(), 2);
    }
}
