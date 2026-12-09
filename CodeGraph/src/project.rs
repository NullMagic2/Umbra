use crate::{
    DependencyKind, DependencyTarget, DispatchKind, ModuleOutline, Resolution, SourceDocument,
    Symbol, SymbolId,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// One module stored in a project dependency index.
#[derive(Debug, Clone)]
pub struct ProjectModule {
    pub name: String,
    pub outline: ModuleOutline,
    aliases: Vec<String>,
}

/// A resolved dependency between two files/modules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleDependencyEdge {
    pub from_module: String,
    pub to_module: String,
    pub import_name: String,
}

/// A symbol dependency that crosses a module boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrossModuleDependencyEdge {
    pub from_module: String,
    pub from_symbol: SymbolId,
    pub to_module: String,
    pub to_symbol: SymbolId,
    pub kind: DependencyKind,
    pub dispatch: DispatchKind,
    pub resolution: Resolution,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidate_symbols: Vec<SymbolId>,
    /// Explicit C++ template / Rust generic arguments observed at the call site.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub type_arguments: Vec<String>,
}

/// Lightweight project index joining the per-file graphs.
///
/// It does not load source bodies. Named dependency targets are matched only
/// against modules already present in the index.
#[derive(Debug, Clone, Default)]
pub struct ProjectIndex {
    modules: HashMap<String, ProjectModule>,
    module_edges: Vec<ModuleDependencyEdge>,
    cross_symbol_edges: Vec<CrossModuleDependencyEdge>,
}

impl ProjectIndex {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn upsert(&mut self, name: impl Into<String>, document: &SourceDocument) {
        self.upsert_outline(name, document.outline());
    }

    /// Insert any already-built outline, including outlines recovered from binaries.
    pub fn upsert_outline(&mut self, name: impl Into<String>, outline: &ModuleOutline) {
        self.upsert_outline_deferred(name, outline);
        self.rebuild();
    }

    /// Insert an outline without immediately rebuilding cross-module edges.
    /// Call [`ProjectIndex::resolve_all`] once after a batch of inserts.
    pub fn upsert_outline_deferred(&mut self, name: impl Into<String>, outline: &ModuleOutline) {
        let name = name.into();
        let aliases = module_aliases(&name);
        self.modules.insert(
            name.clone(),
            ProjectModule {
                name,
                outline: outline.clone(),
                aliases,
            },
        );
    }

    /// Resolves all cross-module and cross-symbol relationships after batched inserts.
    pub fn resolve_all(&mut self) {
        self.rebuild();
    }

    pub fn upsert_path(&mut self, path: impl AsRef<Path>, document: &SourceDocument) {
        self.upsert(path.as_ref().to_string_lossy().replace('\\', "/"), document);
    }

    pub fn remove(&mut self, name: &str) -> Option<ProjectModule> {
        let removed = self.modules.remove(name);
        if removed.is_some() {
            self.rebuild();
        }
        removed
    }

    pub fn module(&self, name: &str) -> Option<&ProjectModule> {
        self.modules.get(name)
    }

    pub fn modules(&self) -> impl Iterator<Item = &ProjectModule> {
        self.modules.values()
    }

    pub fn module_dependencies(&self, module: &str) -> Vec<&ModuleDependencyEdge> {
        self.module_edges
            .iter()
            .filter(|edge| edge.from_module == module)
            .collect()
    }

    pub fn module_dependents(&self, module: &str) -> Vec<&ModuleDependencyEdge> {
        self.module_edges
            .iter()
            .filter(|edge| edge.to_module == module)
            .collect()
    }

    pub fn cross_dependencies_of(
        &self,
        module: &str,
        symbol: &SymbolId,
    ) -> Vec<&CrossModuleDependencyEdge> {
        self.cross_symbol_edges
            .iter()
            .filter(|edge| edge.from_module == module && &edge.from_symbol == symbol)
            .collect()
    }

    pub fn cross_dependents_of(
        &self,
        module: &str,
        symbol: &SymbolId,
    ) -> Vec<&CrossModuleDependencyEdge> {
        self.cross_symbol_edges
            .iter()
            .filter(|edge| edge.to_module == module && &edge.to_symbol == symbol)
            .collect()
    }

    pub fn cross_calls_of(
        &self,
        module: &str,
        symbol: &SymbolId,
    ) -> Vec<&CrossModuleDependencyEdge> {
        self.cross_symbol_edges
            .iter()
            .filter(|edge| {
                edge.from_module == module
                    && &edge.from_symbol == symbol
                    && matches!(
                        edge.kind,
                        DependencyKind::Call
                            | DependencyKind::MethodCall
                            | DependencyKind::Construction
                    )
            })
            .collect()
    }

    pub fn cross_callers_of(
        &self,
        module: &str,
        symbol: &SymbolId,
    ) -> Vec<&CrossModuleDependencyEdge> {
        self.cross_symbol_edges
            .iter()
            .filter(|edge| {
                edge.to_module == module
                    && &edge.to_symbol == symbol
                    && matches!(
                        edge.kind,
                        DependencyKind::Call
                            | DependencyKind::MethodCall
                            | DependencyKind::Construction
                    )
            })
            .collect()
    }

    pub fn module_edges(&self) -> &[ModuleDependencyEdge] {
        &self.module_edges
    }

    pub fn cross_symbol_edges(&self) -> &[CrossModuleDependencyEdge] {
        &self.cross_symbol_edges
    }

    pub fn to_text(&self) -> String {
        let mut out = String::new();
        for edge in &self.module_edges {
            out.push_str(&edge.from_module);
            out.push_str(" -> ");
            out.push_str(&edge.to_module);
            out.push_str(" [module]\n");
        }
        for edge in &self.cross_symbol_edges {
            out.push_str(&edge.from_module);
            out.push_str("::");
            out.push_str(edge.from_symbol.as_str());
            out.push_str(" -> ");
            out.push_str(&edge.to_module);
            out.push_str("::");
            out.push_str(edge.to_symbol.as_str());
            out.push_str(" [");
            out.push_str(match edge.resolution {
                Resolution::Exact => "exact",
                Resolution::Probable => "probable",
                Resolution::Ambiguous => "ambiguous",
                Resolution::Dynamic => "dynamic",
                Resolution::Unresolved => "unresolved",
            });
            out.push_str("]\n");
        }
        out.trim_end().to_owned()
    }

    fn rebuild(&mut self) {
        self.module_edges.clear();
        self.cross_symbol_edges.clear();

        let alias_map = build_alias_map(&self.modules);
        let mut imported_by_module: HashMap<String, Vec<String>> = HashMap::new();
        let mut seen_module_edges = HashSet::new();

        for (module_name, module) in &self.modules {
            for import in &module.outline.dependencies.imports {
                if let Some(target) = resolve_module(&alias_map, &import.target, module_name) {
                    let key = (module_name.clone(), target.clone(), import.target.clone());
                    if seen_module_edges.insert(key.clone()) {
                        self.module_edges.push(ModuleDependencyEdge {
                            from_module: key.0.clone(),
                            to_module: key.1.clone(),
                            import_name: key.2,
                        });
                    }
                    imported_by_module
                        .entry(module_name.clone())
                        .or_default()
                        .push(target);
                }
            }
        }

        let mut seen_symbol_edges = HashSet::new();
        for (module_name, module) in &self.modules {
            let Some(imported_modules) = imported_by_module.get(module_name) else {
                continue;
            };

            for dependency in &module.outline.dependencies.edges {
                let DependencyTarget::Name(reference_name) = &dependency.target else {
                    continue;
                };

                let mut matches: Vec<(String, &Symbol)> = Vec::new();
                for target_module_name in imported_modules {
                    let Some(target_module) = self.modules.get(target_module_name) else {
                        continue;
                    };
                    for target_symbol in find_exported_symbols(&target_module.outline, reference_name) {
                        matches.push((target_module_name.clone(), target_symbol));
                    }
                }

                if matches.is_empty() {
                    continue;
                }

                let resolution = if dependency.resolution == Resolution::Dynamic {
                    Resolution::Dynamic
                } else if matches.len() == 1 {
                    Resolution::Exact
                } else {
                    Resolution::Ambiguous
                };

                let candidates: Vec<SymbolId> = matches.iter().map(|(_, symbol)| symbol.id.clone()).collect();
                for (target_module_name, target_symbol) in matches {
                    let key = (
                        module_name.clone(),
                        dependency.from.clone(),
                        target_module_name.clone(),
                        target_symbol.id.clone(),
                        dependency.kind,
                        dependency.dispatch,
                    );
                    if seen_symbol_edges.insert(key.clone()) {
                        self.cross_symbol_edges.push(CrossModuleDependencyEdge {
                            from_module: key.0,
                            from_symbol: key.1,
                            to_module: key.2,
                            to_symbol: key.3,
                            kind: key.4,
                            dispatch: key.5,
                            resolution,
                            candidate_symbols: candidates.clone(),
                            type_arguments: dependency.type_arguments.clone(),
                        });
                    }
                }
            }
        }

        self.module_edges.sort_by(|a, b| {
            a.from_module
                .cmp(&b.from_module)
                .then_with(|| a.to_module.cmp(&b.to_module))
        });
        self.cross_symbol_edges.sort_by(|a, b| {
            a.from_module
                .cmp(&b.from_module)
                .then_with(|| a.from_symbol.as_str().cmp(b.from_symbol.as_str()))
                .then_with(|| a.to_module.cmp(&b.to_module))
                .then_with(|| a.to_symbol.as_str().cmp(b.to_symbol.as_str()))
        });
    }
}

fn build_alias_map(modules: &HashMap<String, ProjectModule>) -> HashMap<String, Vec<String>> {
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    for (name, module) in modules {
        for alias in &module.aliases {
            map.entry(alias.to_ascii_lowercase())
                .or_default()
                .push(name.clone());
        }
    }
    map
}

fn resolve_module(
    alias_map: &HashMap<String, Vec<String>>,
    import: &str,
    from_module: &str,
) -> Option<String> {
    if let Some(matches) = alias_map.get(&import.to_ascii_lowercase()) {
        if let Some(found) = matches.iter().find(|candidate| candidate.as_str() != from_module) {
            return Some(found.clone());
        }
    }

    for alias in module_aliases(import) {
        let Some(matches) = alias_map.get(&alias.to_ascii_lowercase()) else {
            continue;
        };
        if let Some(found) = matches.iter().find(|candidate| candidate.as_str() != from_module) {
            return Some(found.clone());
        }
    }
    None
}

fn module_aliases(name: &str) -> Vec<String> {
    let normalized = name.replace('\\', "/");
    let file_name = normalized.rsplit('/').next().unwrap_or(&normalized);
    let stem = file_name.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(file_name);

    let mut aliases = vec![normalized.clone(), file_name.to_owned(), stem.to_owned()];
    if let Some((without_ext, _)) = normalized.rsplit_once('.') {
        aliases.push(without_ext.replace('/', "."));
    }
    aliases.sort();
    aliases.dedup();
    aliases
}

fn find_exported_symbols<'a>(outline: &'a ModuleOutline, reference: &str) -> Vec<&'a Symbol> {
    let wanted = simple_name_for_language(&outline.language, reference);
    let mut matches = Vec::new();
    collect_matching_symbols(&outline.symbols, &outline.language, &wanted, &mut matches);

    // Prefer definitions over matching declarations when both represent the
    // same function. Keep multiple definitions/methods because they are useful
    // candidate targets for overload/dynamic dispatch.
    if matches.iter().any(|symbol| symbol.body_span.is_some()) {
        let definitions: Vec<&Symbol> = matches
            .iter()
            .copied()
            .filter(|symbol| symbol.body_span.is_some())
            .collect();
        if !definitions.is_empty() {
            return definitions;
        }
    }
    matches
}

fn collect_matching_symbols<'a>(
    symbols: &'a [Symbol],
    language: &crate::LanguageId,
    wanted: &str,
    out: &mut Vec<&'a Symbol>,
) {
    for symbol in symbols {
        // Locals are useful inside a function outline, but they are never
        // exported project symbols and must not satisfy cross-module lookup.
        if symbol.kind != crate::SymbolKind::LocalVariable
            && simple_name_for_language(language, &symbol.name) == wanted
        {
            out.push(symbol);
        }
        collect_matching_symbols(&symbol.children, language, wanted, out);
    }
}

fn simple_name_for_language(language: &crate::LanguageId, name: &str) -> String {
    let mut value = simple_name(name);
    if matches!(language, crate::LanguageId::Pascal) {
        value.make_ascii_lowercase();
    }
    value
}

fn simple_name(name: &str) -> String {
    name.trim()
        .rsplit("::")
        .next()
        .unwrap_or(name)
        .rsplit("->")
        .next()
        .unwrap_or(name)
        .rsplit('.')
        .next()
        .unwrap_or(name)
        .rsplit('!')
        .next()
        .unwrap_or(name)
        .trim()
        .to_owned()
}
