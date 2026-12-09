use crate::{LanguageId, ModuleOutline, SourceSpan, Symbol, SymbolId, SymbolKind};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// What relationship one symbol has with another value, callable, or type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DependencyKind {
    Call,
    MethodCall,
    Read,
    Write,
    ReadWrite,
    TypeReference,
    Import,
    Inheritance,
    TraitBound,
    Implementation,
    Construction,
}

/// How a call target is selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchKind {
    Direct,
    Method,
    Virtual,
    Trait,
    Indirect,
    Dynamic,
}

/// How certain the library is about a dependency target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Resolution {
    Exact,
    Probable,
    Ambiguous,
    Dynamic,
    Unresolved,
}

/// Where a dependency came from. Semantic/runtime providers can later refine
/// the lightweight syntax-derived graph without changing its public shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DependencyOrigin {
    Syntax,
    Parser,
    Semantic,
    Runtime,
}

/// A local dependency target. Project-level resolution can later turn a named
/// target into a symbol in another source module.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum DependencyTarget {
    Symbol(SymbolId),
    Name(String),
}

impl DependencyTarget {
    pub fn symbol(&self) -> Option<&SymbolId> {
        match self {
            Self::Symbol(id) => Some(id),
            Self::Name(_) => None,
        }
    }

    pub fn name(&self) -> Option<&str> {
        match self {
            Self::Symbol(_) => None,
            Self::Name(name) => Some(name),
        }
    }
}

/// A name observed while parsing one declaration or definition.
///
/// Language parsers may provide dispatch/resolution hints and candidate names.
/// The common scanner fills the same structure for ordinary calls and reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolReference {
    pub name: String,
    pub kind: DependencyKind,
    pub span: SourceSpan,
    pub dispatch: DispatchKind,
    pub resolution: Resolution,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidate_names: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub type_arguments: Vec<String>,
    pub origin: DependencyOrigin,
}

impl SymbolReference {
    pub fn new(name: impl Into<String>, kind: DependencyKind, span: SourceSpan) -> Self {
        Self {
            name: name.into(),
            kind,
            span,
            dispatch: DispatchKind::Direct,
            resolution: Resolution::Unresolved,
            candidate_names: Vec::new(),
            type_arguments: Vec::new(),
            origin: DependencyOrigin::Syntax,
        }
    }

    pub fn with_dispatch(mut self, dispatch: DispatchKind) -> Self {
        self.dispatch = dispatch;
        self
    }

    pub fn with_resolution(mut self, resolution: Resolution) -> Self {
        self.resolution = resolution;
        self
    }

    pub fn with_candidates<I, S>(mut self, candidates: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.candidate_names = candidates.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_type_arguments<I, S>(mut self, arguments: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.type_arguments = arguments.into_iter().map(Into::into).collect();
        self
    }

    pub fn from_parser(mut self) -> Self {
        self.origin = DependencyOrigin::Parser;
        self
    }
}

/// One dependency relationship discovered for a symbol.
///
/// `target` may remain a name when static analysis cannot select one symbol.
/// `candidates` then gives the model useful next places to inspect without
/// pretending that one of them is definitely called at runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DependencyEdge {
    pub from: SymbolId,
    pub target: DependencyTarget,
    pub kind: DependencyKind,
    pub dispatch: DispatchKind,
    pub resolution: Resolution,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<SymbolId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub type_arguments: Vec<String>,
    pub occurrences: usize,
    pub origin: DependencyOrigin,
}

impl DependencyEdge {
    pub fn to_symbol(&self) -> Option<&SymbolId> {
        self.target.symbol()
    }
}

/// A module imported or included by the current source file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportDependency {
    pub target: String,
    pub raw: String,
}

/// Dependency information for one parsed source module.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DependencyGraph {
    pub edges: Vec<DependencyEdge>,
    pub imports: Vec<ImportDependency>,
}

impl DependencyGraph {
    pub(crate) fn build(outline: &ModuleOutline) -> Self {
        Self::build_with_imports(
            outline,
            analyze_basic_imports(&outline.language, &outline.imports),
        )
    }

    pub(crate) fn build_with_imports(
        outline: &ModuleOutline,
        imports: Vec<ImportDependency>,
    ) -> Self {
        let mut symbols = Vec::new();
        collect_symbols(&outline.symbols, &mut symbols);
        let index = SymbolIndex::new(&outline.language, &symbols);

        let mut edges = Vec::new();
        for symbol in &symbols {
            for reference in &symbol.references {
                edges.push(resolve_reference(&outline.language, symbol, reference, &index));
            }
        }

        fold_edges(&mut edges);
        Self { edges, imports }
    }

    pub fn dependencies_of(&self, id: &SymbolId) -> Vec<&DependencyEdge> {
        self.edges.iter().filter(|edge| &edge.from == id).collect()
    }

    pub fn dependents_of(&self, id: &SymbolId) -> Vec<&DependencyEdge> {
        self.edges
            .iter()
            .filter(|edge| edge.target.symbol() == Some(id) || edge.candidates.iter().any(|candidate| candidate == id))
            .collect()
    }

    /// Callable targets reached by `id`. This is a filtered view of the full
    /// dependency graph and does not load any source bodies.
    pub fn calls_of(&self, id: &SymbolId) -> Vec<&DependencyEdge> {
        self.edges
            .iter()
            .filter(|edge| &edge.from == id && is_call_edge(edge.kind))
            .collect()
    }

    /// Call edges whose resolved/candidate target includes `id`.
    pub fn callers_of(&self, id: &SymbolId) -> Vec<&DependencyEdge> {
        self.edges
            .iter()
            .filter(|edge| {
                is_call_edge(edge.kind)
                    && (edge.target.symbol() == Some(id)
                        || edge.candidates.iter().any(|candidate| candidate == id))
            })
            .collect()
    }

    pub fn unresolved_of(&self, id: &SymbolId) -> Vec<&DependencyEdge> {
        self.edges
            .iter()
            .filter(|edge| &edge.from == id && edge.target.symbol().is_none())
            .collect()
    }

    /// Render dependencies for one selected symbol only. This is the preferred
    /// AI-facing form when a module has a large dependency graph.
    pub fn to_text_for(&self, id: &SymbolId) -> String {
        let mut out = String::new();
        for edge in self.edges.iter().filter(|edge| &edge.from == id) {
            if is_low_value_unresolved(edge) {
                continue;
            }
            render_edge(&mut out, edge);
        }
        out.trim_end().to_owned()
    }

    /// Merge dependencies produced by an optional semantic/runtime provider.
    /// More authoritative edges replace syntax edges with the same source and
    /// effective target.
    pub(crate) fn merge_edges(&mut self, incoming: Vec<DependencyEdge>) {
        for edge in incoming {
            if self.edges.iter().any(|existing| {
                same_effective_dependency(existing, &edge)
                    && origin_rank(existing.origin) > origin_rank(edge.origin)
            }) {
                continue;
            }
            self.edges.retain(|existing| {
                !same_effective_dependency(existing, &edge)
                    || origin_rank(existing.origin) > origin_rank(edge.origin)
            });
            self.edges.push(edge);
        }
        fold_edges(&mut self.edges);
    }

    /// Compact dependency list intended for AI context.
    pub fn to_text(&self) -> String {
        let mut out = String::new();

        if !self.imports.is_empty() {
            out.push_str("module imports:\n");
            for import in &self.imports {
                out.push_str("  -> ");
                out.push_str(&import.target);
                out.push('\n');
            }
        }

        if !self.edges.is_empty() {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str("symbol dependencies:\n");
            for edge in &self.edges {
                if is_low_value_unresolved(edge) {
                    continue;
                }
                out.push_str("  ");
                render_edge(&mut out, edge);
            }
        }

        out.trim_end().to_owned()
    }
}

fn render_edge(out: &mut String, edge: &DependencyEdge) {
    out.push_str(edge.from.as_str());
    out.push_str(" -> ");
    match &edge.target {
        DependencyTarget::Symbol(id) => out.push_str(id.as_str()),
        DependencyTarget::Name(name) => out.push_str(name),
    }
    if !edge.type_arguments.is_empty() {
        out.push('<');
        out.push_str(&edge.type_arguments.join(", "));
        out.push('>');
    }
    out.push_str(" [");
    out.push_str(kind_label(edge.kind));
    out.push_str(", ");
    out.push_str(dispatch_label(edge.dispatch));
    out.push_str(", ");
    out.push_str(resolution_label(edge.resolution));
    out.push(']');
    if !edge.candidates.is_empty() && edge.resolution != Resolution::Exact {
        out.push_str(" candidates=");
        out.push_str(
            &edge
                .candidates
                .iter()
                .map(|id| id.as_str())
                .collect::<Vec<_>>()
                .join(","),
        );
    }
    out.push('\n');
}

fn is_call_edge(kind: DependencyKind) -> bool {
    matches!(
        kind,
        DependencyKind::Call | DependencyKind::MethodCall | DependencyKind::Construction
    )
}

fn is_low_value_unresolved(edge: &DependencyEdge) -> bool {
    edge.resolution == Resolution::Unresolved
        && edge.target.symbol().is_none()
        && edge.candidates.is_empty()
        && matches!(
            edge.kind,
            DependencyKind::Read | DependencyKind::Write | DependencyKind::ReadWrite
        )
}

fn resolve_reference(
    language: &LanguageId,
    from: &Symbol,
    reference: &SymbolReference,
    index: &SymbolIndex<'_>,
) -> DependencyEdge {
    let mut candidates = index.resolve_all(from, &reference.name);

    // A parser/scanner may know the receiver type of `value.method()` even when
    // it cannot perform full compiler-grade dispatch. Qualified candidate names
    // let the lightweight index narrow same-name methods to the owning type.
    if reference.kind == DependencyKind::MethodCall && !reference.candidate_names.is_empty() {
        let mut typed = Vec::new();
        for candidate_name in &reference.candidate_names {
            typed.extend(index.resolve_all(from, candidate_name));
        }
        typed.sort_by_key(|symbol| symbol.id.as_str());
        typed.dedup_by(|left, right| left.id == right.id);
        if !typed.is_empty() {
            candidates = typed;
        }
    }

    let recursive_call = matches!(reference.kind, DependencyKind::Call | DependencyKind::MethodCall)
        && is_callable(from);
    if !recursive_call {
        candidates.retain(|candidate| candidate.id != from.id);
    }
    let mut candidate_ids: Vec<SymbolId> = candidates.iter().map(|symbol| symbol.id.clone()).collect();
    candidate_ids.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    candidate_ids.dedup();

    let mut dispatch = reference.dispatch;
    let mut kind = reference.kind;
    let mut resolution = reference.resolution;

    // Calls through a variable/field are indirect calls. A common example is
    // a C function pointer named `callback`.
    if matches!(kind, DependencyKind::Call | DependencyKind::MethodCall) {
        if (candidates.len() == 1 && !is_callable(candidates[0]) && !is_type(candidates[0]))
            || (candidates.is_empty() && !reference.candidate_names.is_empty())
        {
            dispatch = DispatchKind::Indirect;
            resolution = if reference.candidate_names.is_empty() {
                Resolution::Unresolved
            } else {
                Resolution::Probable
            };
        }

        if candidates.len() == 1 && is_type(candidates[0]) {
            kind = DependencyKind::Construction;
        }
    }

    if dispatch == DispatchKind::Method {
        dispatch = refine_method_dispatch(language, &candidates, dispatch);
    }

    let mut indirect_candidates = Vec::new();
    for name in &reference.candidate_names {
        for candidate in index.resolve_all(from, name) {
            if is_callable(candidate) {
                indirect_candidates.push(candidate.id.clone());
            }
        }
    }
    if dispatch == DispatchKind::Indirect {
        candidate_ids = indirect_candidates;
    } else if !indirect_candidates.is_empty() {
        candidate_ids.extend(indirect_candidates);
    }
    candidate_ids.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    candidate_ids.dedup();

    let target = match choose_primary_target(from, &candidates, dispatch, resolution) {
        Some(symbol) if dispatch != DispatchKind::Dynamic => DependencyTarget::Symbol(symbol.id.clone()),
        _ => DependencyTarget::Name(reference.name.clone()),
    };

    resolution = refine_resolution(
        language,
        reference,
        dispatch,
        &candidates,
        &candidate_ids,
        target.symbol().is_some(),
    );

    DependencyEdge {
        from: from.id.clone(),
        target,
        kind,
        dispatch,
        resolution,
        candidates: candidate_ids,
        type_arguments: reference.type_arguments.clone(),
        occurrences: 1,
        origin: reference.origin,
    }
}

fn choose_primary_target<'a>(
    from: &Symbol,
    candidates: &[&'a Symbol],
    dispatch: DispatchKind,
    resolution_hint: Resolution,
) -> Option<&'a Symbol> {
    if candidates.is_empty() || dispatch == DispatchKind::Dynamic || resolution_hint == Resolution::Dynamic {
        return None;
    }
    if candidates.len() == 1 {
        return Some(candidates[0]);
    }

    candidates.iter().copied().max_by_key(|candidate| {
        (
            common_scope_depth(from.id.as_str(), candidate.id.as_str()),
            candidate.body_span.is_some(),
        )
    })
}

fn refine_method_dispatch(
    language: &LanguageId,
    candidates: &[&Symbol],
    fallback: DispatchKind,
) -> DispatchKind {
    match language {
        LanguageId::Python => DispatchKind::Dynamic,
        LanguageId::Rust => {
            if candidates.iter().any(|symbol| symbol.id.as_str().contains("trait:")) {
                DispatchKind::Trait
            } else {
                fallback
            }
        }
        LanguageId::Cpp => {
            if candidates.iter().any(|symbol| {
                let signature = symbol.signature.to_ascii_lowercase();
                signature.contains("virtual ") || signature.contains("= 0")
            }) {
                DispatchKind::Virtual
            } else {
                fallback
            }
        }
        LanguageId::Pascal => {
            if candidates.iter().any(|symbol| {
                let signature = symbol.signature.to_ascii_lowercase();
                signature.contains("virtual")
                    || signature.contains("dynamic")
                    || signature.contains("override")
            }) {
                DispatchKind::Virtual
            } else {
                fallback
            }
        }
        _ => fallback,
    }
}

fn refine_resolution(
    language: &LanguageId,
    reference: &SymbolReference,
    dispatch: DispatchKind,
    candidates: &[&Symbol],
    candidate_ids: &[SymbolId],
    has_primary: bool,
) -> Resolution {
    if reference.resolution == Resolution::Dynamic || dispatch == DispatchKind::Dynamic {
        return Resolution::Dynamic;
    }
    if reference.resolution == Resolution::Exact && has_primary {
        return Resolution::Exact;
    }
    if reference.resolution == Resolution::Probable && has_primary {
        return Resolution::Probable;
    }
    if dispatch == DispatchKind::Indirect {
        return match candidate_ids.len() {
            0 => Resolution::Unresolved,
            1 => Resolution::Probable,
            _ => Resolution::Ambiguous,
        };
    }
    if candidates.is_empty() {
        return reference.resolution;
    }
    if candidates.len() == 1
        && matches!(reference.kind, DependencyKind::Call | DependencyKind::MethodCall)
        && looks_generic(candidates[0])
    {
        return Resolution::Probable;
    }
    if candidates.len() == 1 {
        return match dispatch {
            DispatchKind::Direct => Resolution::Exact,
            DispatchKind::Method | DispatchKind::Trait | DispatchKind::Virtual => Resolution::Probable,
            DispatchKind::Indirect => Resolution::Ambiguous,
            DispatchKind::Dynamic => Resolution::Dynamic,
        };
    }

    // Pascal is case-insensitive, but multiple same-name methods are still
    // overload candidates rather than an exact static choice.
    let _ = language;
    Resolution::Ambiguous
}

fn looks_generic(symbol: &Symbol) -> bool {
    let signature = symbol.signature.trim_start();
    signature.starts_with("template")
        || signature.contains("fn ") && signature.contains('<')
}

struct SymbolIndex<'a> {
    language: &'a LanguageId,
    by_name: HashMap<String, Vec<&'a Symbol>>,
    by_qualified_name: HashMap<String, Vec<&'a Symbol>>,
}

impl<'a> SymbolIndex<'a> {
    fn new(language: &'a LanguageId, symbols: &[&'a Symbol]) -> Self {
        let mut by_name: HashMap<String, Vec<&'a Symbol>> = HashMap::new();
        let mut by_qualified_name: HashMap<String, Vec<&'a Symbol>> = HashMap::new();
        for symbol in symbols {
            // Local variables are scoped to their owning routine. Keeping them
            // out of the module-wide name index prevents one function's local
            // from being mistaken for another function's dependency.
            if symbol.kind == SymbolKind::LocalVariable {
                continue;
            }
            for alias in symbol_aliases(symbol) {
                by_name
                    .entry(normalize_name(language, &alias))
                    .or_default()
                    .push(*symbol);
            }
            if let Some(qualified) = qualified_symbol_name(symbol) {
                by_qualified_name
                    .entry(normalize_qualified_name(language, &qualified))
                    .or_default()
                    .push(*symbol);
            }
        }
        Self { language, by_name, by_qualified_name }
    }

    fn resolve_all(&self, from: &Symbol, name: &str) -> Vec<&'a Symbol> {
        let qualified = normalize_qualified_name(self.language, name);
        let values = if name.contains("::") {
            self.by_qualified_name.get(&qualified)
        } else {
            self.by_name.get(&normalize_name(self.language, name))
        };
        let Some(values) = values else {
            return Vec::new();
        };

        let mut candidates = values.clone();
        candidates.sort_by_key(|candidate| {
            std::cmp::Reverse((
                common_scope_depth(from.id.as_str(), candidate.id.as_str()),
                candidate.body_span.is_some(),
            ))
        });
        candidates
    }
}

fn collect_symbols<'a>(symbols: &'a [Symbol], out: &mut Vec<&'a Symbol>) {
    for symbol in symbols {
        out.push(symbol);
        collect_symbols(&symbol.children, out);
    }
}

fn symbol_aliases(symbol: &Symbol) -> Vec<String> {
    let mut aliases = vec![symbol.name.trim().to_owned()];

    if symbol.name.contains(',') {
        aliases.extend(
            symbol
                .name
                .split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(ToOwned::to_owned),
        );
    }

    if let Some(last) = symbol
        .name
        .rsplit("::")
        .next()
        .and_then(|part| part.rsplit('.').next())
    {
        aliases.push(last.trim_start_matches('~').to_owned());
    }

    aliases.sort();
    aliases.dedup();
    aliases
}

fn qualified_symbol_name(symbol: &Symbol) -> Option<String> {
    if !matches!(
        symbol.kind,
        SymbolKind::Method | SymbolKind::Constructor | SymbolKind::Destructor
    ) {
        return None;
    }
    let mut parts = symbol.id.as_str().split('/').collect::<Vec<_>>();
    if parts.len() < 2 {
        return None;
    }
    parts.pop();
    let owner_segment = parts.last()?;
    let (_, owner_raw) = owner_segment.split_once(':')?;
    let owner = if owner_segment.starts_with("impl:") {
        rust_impl_owner(owner_raw)
    } else {
        owner_raw.trim().to_owned()
    };
    if owner.is_empty() {
        None
    } else {
        Some(format!("{owner}::{}", symbol.name.trim_start_matches('~')))
    }
}

fn rust_impl_owner(raw: &str) -> String {
    let mut value = raw.trim().strip_prefix("impl").unwrap_or(raw.trim()).trim();
    if value.starts_with('<') {
        let mut depth = 0usize;
        let mut end = None;
        for (index, ch) in value.char_indices() {
            match ch {
                '<' => depth += 1,
                '>' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 { end = Some(index); break; }
                }
                _ => {}
            }
        }
        if let Some(end) = end {
            value = value[end + 1..].trim();
        }
    }
    value = value.split(" where ").next().unwrap_or(value).trim();
    value
        .split_once(" for ")
        .map(|(_, ty)| ty.trim())
        .unwrap_or(value)
        .split('<')
        .next()
        .unwrap_or(value)
        .trim()
        .to_owned()
}

fn normalize_qualified_name(language: &LanguageId, name: &str) -> String {
    let mut value = name
        .trim()
        .replace("->", "::")
        .replace('.', "::")
        .replace(' ', "");
    if matches!(language, LanguageId::Pascal) {
        value.make_ascii_lowercase();
    }
    value
}

pub(crate) fn normalize_name(language: &LanguageId, name: &str) -> String {
    let mut value = name
        .trim()
        .trim_start_matches('&')
        .trim_start_matches('*')
        .to_owned();

    if let Some(last) = value
        .rsplit("::")
        .next()
        .and_then(|part| part.rsplit("->").next())
        .and_then(|part| part.rsplit('.').next())
    {
        value = last.trim().to_owned();
    }

    if matches!(language, LanguageId::Pascal) {
        value.make_ascii_lowercase();
    }
    value
}

fn common_scope_depth(a: &str, b: &str) -> usize {
    a.split('/')
        .zip(b.split('/'))
        .take_while(|(left, right)| left == right)
        .count()
}

fn is_callable(symbol: &Symbol) -> bool {
    use SymbolKind::*;
    matches!(symbol.kind, Function | ImportedFunction | Method | Procedure | Constructor | Destructor)
}

fn is_type(symbol: &Symbol) -> bool {
    use SymbolKind::*;
    matches!(symbol.kind, Class | Struct | Enum | Trait | Interface | TypeAlias)
}

/// Normalize raw import/include declarations for the built-in languages.
pub fn analyze_basic_imports(language: &LanguageId, imports: &[String]) -> Vec<ImportDependency> {
    let mut out = Vec::new();
    for raw in imports {
        for target in import_targets(language, raw) {
            if target.is_empty() {
                continue;
            }
            if !out.iter().any(|item: &ImportDependency| item.target == target) {
                out.push(ImportDependency {
                    target,
                    raw: raw.clone(),
                });
            }
        }
    }
    out
}

fn import_targets(language: &LanguageId, raw: &str) -> Vec<String> {
    match language {
        LanguageId::C | LanguageId::Cpp => {
            let start = match (raw.find('<'), raw.find('"')) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
            if let Some(start) = start {
                let opener = raw.as_bytes()[start] as char;
                let closer = if opener == '<' { '>' } else { '"' };
                if let Some(end) = raw[start + 1..].find(closer) {
                    return vec![raw[start + 1..start + 1 + end].trim().to_owned()];
                }
            }
            Vec::new()
        }
        LanguageId::Rust => {
            let raw = raw.trim().trim_end_matches(';');
            if let Some(rest) = raw.strip_prefix("use ") {
                let parts: Vec<&str> = rest
                    .trim()
                    .split("::")
                    .map(|part| part.trim_matches(|ch: char| ch == '{' || ch.is_whitespace()))
                    .filter(|part| !part.is_empty())
                    .collect();
                if let Some(root) = parts.first() {
                    if matches!(*root, "crate" | "self" | "super") {
                        if let Some(local_module) = parts.get(1) {
                            return vec![(*local_module).to_owned()];
                        }
                    } else {
                        return vec![(*root).to_owned()];
                    }
                }
            }
            if let Some(rest) = raw.strip_prefix("mod ") {
                return vec![rest.trim().to_owned()];
            }
            Vec::new()
        }
        LanguageId::Python => {
            let raw = raw.trim();
            if let Some(rest) = raw.strip_prefix("from ") {
                let mut parts = rest.split_whitespace();
                let module = parts.next().unwrap_or("");
                let module = module.trim_start_matches('.');
                if !module.is_empty() {
                    return vec![module.to_owned()];
                }
                if parts.next() == Some("import") {
                    return parts
                        .flat_map(|part| part.split(','))
                        .map(str::trim)
                        .filter(|part| !part.is_empty())
                        .map(ToOwned::to_owned)
                        .collect();
                }
            }
            if let Some(rest) = raw.strip_prefix("import ") {
                return rest
                    .split(',')
                    .filter_map(|part| part.split_whitespace().next())
                    .map(ToOwned::to_owned)
                    .collect();
            }
            Vec::new()
        }
        LanguageId::Pascal => {
            let lower = raw.to_ascii_lowercase();
            let Some(pos) = lower.find("uses") else {
                return Vec::new();
            };
            raw[pos + 4..]
                .trim()
                .trim_end_matches(';')
                .split(',')
                .filter_map(|entry| entry.split_whitespace().next())
                .map(|entry| entry.trim_matches(|ch| ch == '\'' || ch == '"').to_owned())
                .collect()
        }
        LanguageId::Custom(_) => Vec::new(),
    }
}

/// Populate lightweight references without exposing the source to callers.
///
/// This pass recognizes qualified calls, member calls, reads/writes and simple
/// C/C++ callback assignments. Language parsers can add richer references for
/// inheritance/traits/types before this function runs; those are preserved.
pub fn analyze_basic_references(language: &LanguageId, source: &str, outline: &mut ModuleOutline) {
    let bindings = collect_indirect_bindings(language, source);
    analyze_symbol_list(language, source, &bindings, &mut outline.symbols);
}

fn analyze_symbol_list(
    language: &LanguageId,
    source: &str,
    bindings: &HashMap<String, Vec<String>>,
    symbols: &mut [Symbol],
) {
    for symbol in symbols {
        if should_analyze_symbol(symbol) {
            if let Some((text, base_byte, base_line)) = analysis_text(symbol, source) {
                let mut scanned = scan_references(language, text, base_byte, base_line);
                let own_names: Vec<String> = symbol_aliases(symbol)
                    .into_iter()
                    .map(|name| normalize_name(language, &name))
                    .collect();
                let parameters: Vec<String> = symbol
                    .function_info()
                    .map(|info| info.parameters.iter().map(|parameter| parameter.name.clone()).collect())
                    .unwrap_or_else(|| parameter_names(language, &symbol.signature))
                    .into_iter()
                    .map(|name| normalize_name(language, &name))
                    .collect();
                let variable_types = callable_variable_types(language, symbol);
                let local_names = if is_callable(symbol) {
                    collect_local_names(language, &symbol.children)
                } else {
                    Vec::new()
                };
                scanned.retain(|reference| {
                    let normalized = normalize_name(language, &reference.name);
                    let own_reference = own_names.contains(&normalized);
                    let simple_name = !reference.name.contains('.')
                        && !reference.name.contains("->")
                        && !reference.name.contains("::");
                    let parameter_reference = simple_name && parameters.contains(&normalized);
                    let local_reference = simple_name
                        && local_names.contains(&normalized)
                        && !matches!(reference.kind, DependencyKind::Call | DependencyKind::MethodCall);
                    (!own_reference
                        || (is_callable(symbol)
                            && matches!(reference.kind, DependencyKind::Call | DependencyKind::MethodCall)))
                        && !parameter_reference
                        && !local_reference
                });
                for reference in &mut scanned {
                    if matches!(reference.kind, DependencyKind::Call | DependencyKind::MethodCall) {
                        let key = normalize_name(language, &reference.name);
                        if let Some(candidates) = bindings.get(&key) {
                            reference.candidate_names.extend(candidates.iter().cloned());
                        }
                    }
                    if reference.kind == DependencyKind::MethodCall {
                        if let Some((receiver, method)) = split_member_reference(&reference.name) {
                            let receiver_key = normalize_name(language, receiver);
                            if let Some(type_name) = variable_types.get(&receiver_key) {
                                reference
                                    .candidate_names
                                    .push(format!("{}::{method}", base_type_name(type_name)));
                            }
                        }
                    }
                }
                symbol.references.extend(scanned);
            }

            add_signature_type_references(language, symbol);
        }
        analyze_symbol_list(language, source, bindings, &mut symbol.children);
    }
}

fn callable_variable_types(language: &LanguageId, symbol: &Symbol) -> HashMap<String, String> {
    let mut result = HashMap::new();
    if let Some(info) = symbol.function_info() {
        for parameter in &info.parameters {
            if let Some(type_name) = &parameter.type_info.name {
                result.insert(normalize_name(language, &parameter.name), type_name.clone());
            }
        }
    }
    collect_local_types(language, &symbol.children, &mut result);

    if let Some(owner) = owner_type_from_symbol(symbol) {
        for receiver in ["self", "this"] {
            result.entry(normalize_name(language, receiver)).or_insert_with(|| owner.clone());
        }
    }
    result
}

fn collect_local_types(
    language: &LanguageId,
    symbols: &[Symbol],
    out: &mut HashMap<String, String>,
) {
    for symbol in symbols {
        if symbol.kind == SymbolKind::LocalVariable {
            if let Some(type_name) = symbol.type_info().and_then(|info| info.name.as_ref()) {
                out.insert(normalize_name(language, &symbol.name), type_name.clone());
            }
        }
        collect_local_types(language, &symbol.children, out);
    }
}

fn owner_type_from_symbol(symbol: &Symbol) -> Option<String> {
    let mut parts = symbol.id.as_str().split('/').collect::<Vec<_>>();
    if parts.len() < 2 { return None; }
    parts.pop();
    let owner = *parts.last()?;
    let (_, raw) = owner.split_once(':')?;
    if owner.starts_with("impl:") {
        Some(rust_impl_owner(raw))
    } else if matches!(
        owner.split_once(':').map(|(kind, _)| kind),
        Some("class" | "struct" | "trait" | "interface")
    ) {
        Some(raw.to_owned())
    } else {
        None
    }
}

fn split_member_reference(name: &str) -> Option<(&str, &str)> {
    let dot = name.rfind('.');
    let arrow = name.rfind("->");
    let (pos, width) = match (dot, arrow) {
        (Some(dot), Some(arrow)) if arrow > dot => (arrow, 2),
        (Some(dot), _) => (dot, 1),
        (None, Some(arrow)) => (arrow, 2),
        (None, None) => return None,
    };
    let receiver = name[..pos].trim();
    let method = name[pos + width..].trim();
    if receiver.is_empty() || method.is_empty() { None } else { Some((receiver, method)) }
}

fn base_type_name(raw: &str) -> String {
    let mut value = raw.trim();
    for prefix in ["const ", "volatile ", "mut ", "ref "] {
        value = value.strip_prefix(prefix).unwrap_or(value).trim();
    }
    value = value.trim_start_matches('&').trim_start_matches('*').trim();
    value = value.trim_end_matches('&').trim_end_matches('*').trim();
    if let Some(open) = value.find('<') {
        value = value[..open].trim();
    }
    value
        .rsplit("::")
        .next()
        .unwrap_or(value)
        .trim()
        .to_owned()
}

fn collect_local_names(language: &LanguageId, symbols: &[Symbol]) -> Vec<String> {
    let mut names = Vec::new();
    for symbol in symbols {
        if symbol.kind == SymbolKind::LocalVariable {
            names.extend(
                symbol_aliases(symbol)
                    .into_iter()
                    .map(|name| normalize_name(language, &name)),
            );
        }
        collect_local_names_into(language, &symbol.children, &mut names);
    }
    names.sort();
    names.dedup();
    names
}

fn collect_local_names_into(language: &LanguageId, symbols: &[Symbol], out: &mut Vec<String>) {
    for symbol in symbols {
        if symbol.kind == SymbolKind::LocalVariable {
            out.extend(
                symbol_aliases(symbol)
                    .into_iter()
                    .map(|name| normalize_name(language, &name)),
            );
        }
        collect_local_names_into(language, &symbol.children, out);
    }
}

fn analysis_text<'a>(symbol: &Symbol, source: &'a str) -> Option<(&'a str, usize, usize)> {
    if is_callable(symbol) {
        let span = symbol.body_span?;
        let text = source.get(span.start_byte..span.end_byte)?;
        return Some((text, span.start_byte, span.start_line));
    }

    if symbol.kind == SymbolKind::Property {
        let text = source.get(symbol.span.start_byte..symbol.span.end_byte)?;
        return Some((text, symbol.span.start_byte, symbol.span.start_line));
    }

    if !matches!(
        symbol.kind,
        SymbolKind::GlobalVariable | SymbolKind::LocalVariable | SymbolKind::Constant | SymbolKind::Field
    ) {
        return None;
    }

    let full = source.get(symbol.span.start_byte..symbol.span.end_byte)?;
    let equal = full.find('=')?;
    // Do not treat comparisons accidentally found in an unusual declaration as
    // initializer starts.
    if full.as_bytes().get(equal + 1) == Some(&b'=') {
        return None;
    }
    let start_in_full = equal + 1;
    let text = &full[start_in_full..];
    let base_byte = symbol.span.start_byte + start_in_full;
    let base_line = symbol.span.start_line + full[..start_in_full].bytes().filter(|byte| *byte == b'\n').count();
    Some((text, base_byte, base_line))
}

fn should_analyze_symbol(symbol: &Symbol) -> bool {
    use SymbolKind::*;
    if is_callable(symbol) && symbol.body_span.is_none() {
        return true; // signature type references still matter.
    }

    matches!(
        symbol.kind,
        GlobalVariable
            | LocalVariable
            | Constant
            | Function
            | ImportedFunction
            | Method
            | Procedure
            | Constructor
            | Destructor
            | TypeAlias
            | Field
            | Property
            | Class
            | Struct
            | Enum
            | Trait
            | Interface
            | Impl
    )
}

fn add_signature_type_references(language: &LanguageId, symbol: &mut Symbol) {
    // Callable bodies are scanned separately, but their parameter/return types
    // live only in the compact signature. This intentionally favors likely type
    // identifiers and leaves compiler-grade generic resolution to providers.
    let words = identifier_words(&symbol.signature);
    for word in words {
        if is_keyword(language, &word) || word == symbol.name || looks_like_builtin_type(language, &word) {
            continue;
        }

        let likely_type = match language {
            LanguageId::C | LanguageId::Cpp => word.chars().next().is_some_and(|ch| ch.is_ascii_uppercase()),
            LanguageId::Rust => word.chars().next().is_some_and(|ch| ch.is_ascii_uppercase()),
            LanguageId::Python => word.chars().next().is_some_and(|ch| ch.is_ascii_uppercase()),
            LanguageId::Pascal => {
                let lower = word.to_ascii_lowercase();
                lower.starts_with('t') || lower.starts_with('i') || word.chars().next().is_some_and(|ch| ch.is_ascii_uppercase())
            }
            LanguageId::Custom(_) => false,
        };

        if likely_type && !symbol.references.iter().any(|reference| {
            reference.kind == DependencyKind::TypeReference && reference.name == word
        }) {
            symbol.references.push(
                SymbolReference::new(word, DependencyKind::TypeReference, symbol.span)
                    .with_resolution(Resolution::Unresolved),
            );
        }
    }
}

fn scan_references(
    language: &LanguageId,
    text: &str,
    base_byte: usize,
    base_line: usize,
) -> Vec<SymbolReference> {
    let bytes = text.as_bytes();
    let mut refs = Vec::new();
    let mut i = 0usize;
    let mut line = base_line;

    while i < bytes.len() {
        if skip_non_code(language, bytes, &mut i, &mut line) {
            continue;
        }
        if i >= bytes.len() {
            break;
        }

        if bytes[i] == b'\n' {
            line += 1;
            i += 1;
            continue;
        }

        if !is_identifier_start(bytes[i]) {
            i += 1;
            continue;
        }

        let start = i;
        let start_line = line;
        let (mut name, mut end) = read_identifier(text, i);
        i = end;

        if is_keyword(language, &name) {
            continue;
        }

        // Preserve qualified/member names so dispatch can be classified, while
        // resolution later still compares their final component.
        loop {
            let mut cursor = skip_spaces(bytes, i);
            let separator = if bytes.get(cursor..cursor + 2) == Some(b"::") {
                cursor += 2;
                "::"
            } else if bytes.get(cursor..cursor + 2) == Some(b"->") {
                cursor += 2;
                "->"
            } else if bytes.get(cursor) == Some(&b'.') {
                cursor += 1;
                "."
            } else {
                break;
            };

            cursor = skip_spaces(bytes, cursor);
            if cursor >= bytes.len() || !is_identifier_start(bytes[cursor]) {
                break;
            }
            let (part, part_end) = read_identifier(text, cursor);
            name.push_str(separator);
            name.push_str(&part);
            end = part_end;
            i = part_end;
        }

        // Preserve explicit C++ template arguments and Rust turbofish arguments
        // as metadata on the call edge. We only accept an angle list when it is
        // immediately followed by a call, which avoids treating comparisons like
        // `a < b` as generic syntax.
        let mut type_arguments = Vec::new();
        if let Some((arguments, generic_end)) =
            parse_explicit_type_arguments(language, text, bytes, i)
        {
            type_arguments = arguments;
            i = generic_end;
            end = generic_end;
        }

        let after = skip_spaces(bytes, i);
        let is_call = bytes.get(after) == Some(&b'(');
        let member_call = name.contains('.') || name.contains("->");

        let mut kind = if is_call {
            if member_call {
                DependencyKind::MethodCall
            } else {
                DependencyKind::Call
            }
        } else {
            classify_access(bytes, start, after)
        };

        let mut dispatch = if is_call {
            if member_call {
                match language {
                    LanguageId::Python => DispatchKind::Dynamic,
                    _ => DispatchKind::Method,
                }
            } else {
                DispatchKind::Direct
            }
        } else {
            DispatchKind::Direct
        };

        let mut resolution = if dispatch == DispatchKind::Dynamic {
            Resolution::Dynamic
        } else {
            Resolution::Unresolved
        };

        // C++/Rust qualified calls such as `Type::method()` are statically
        // named, unlike `obj.method()` / `ptr->method()`.
        if is_call && name.contains("::") && !member_call {
            dispatch = DispatchKind::Direct;
            resolution = Resolution::Unresolved;
        }

        // Calling a Python class name is construction when it resolves to a
        // class; the resolver upgrades the kind once it sees the target.
        if !is_call && matches!(kind, DependencyKind::Read) && name.is_empty() {
            kind = DependencyKind::Read;
        }

        let mut reference = SymbolReference::new(
            name,
            kind,
            SourceSpan::new(base_byte + start, base_byte + end, start_line, start_line),
        )
        .with_dispatch(dispatch)
        .with_resolution(resolution);

        if !type_arguments.is_empty() {
            reference = reference.with_type_arguments(type_arguments);
        }

        refs.push(
            reference,
        );
    }

    refs
}

fn classify_access(bytes: &[u8], start: usize, after: usize) -> DependencyKind {
    let before = bytes[..start].iter().rev().copied().find(|b| !b.is_ascii_whitespace());
    let before2 = if start >= 2 { Some(&bytes[start - 2..start]) } else { None };
    let after2 = bytes.get(after..after + 2);

    if before2 == Some(b"++")
        || before2 == Some(b"--")
        || after2 == Some(b"++")
        || after2 == Some(b"--")
    {
        return DependencyKind::ReadWrite;
    }

    if after2 == Some(b"+=")
        || after2 == Some(b"-=")
        || after2 == Some(b"*=")
        || after2 == Some(b"/=")
        || after2 == Some(b"%=")
        || after2 == Some(b"&=")
        || after2 == Some(b"|=")
        || after2 == Some(b"^=")
    {
        return DependencyKind::ReadWrite;
    }

    if bytes.get(after) == Some(&b'=') && bytes.get(after + 1) != Some(&b'=') && before != Some(b'=') {
        return DependencyKind::Write;
    }

    DependencyKind::Read
}

fn collect_indirect_bindings(language: &LanguageId, source: &str) -> HashMap<String, Vec<String>> {
    if !matches!(language, LanguageId::C | LanguageId::Cpp) {
        return HashMap::new();
    }

    let bytes = source.as_bytes();
    let mut result: HashMap<String, Vec<String>> = HashMap::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'=' || bytes.get(i + 1) == Some(&b'=') || (i > 0 && bytes[i - 1] == b'=') {
            i += 1;
            continue;
        }

        let Some(left) = previous_identifier(source, i) else {
            i += 1;
            continue;
        };
        let mut right_start = skip_spaces(bytes, i + 1);
        if bytes.get(right_start) == Some(&b'&') {
            right_start = skip_spaces(bytes, right_start + 1);
        }
        if right_start >= bytes.len() || !is_identifier_start(bytes[right_start]) {
            i += 1;
            continue;
        }
        let (right, end) = read_identifier(source, right_start);
        let key = normalize_name(language, &left);
        result.entry(key).or_default().push(right);
        i = end;
    }

    for values in result.values_mut() {
        values.sort();
        values.dedup();
    }
    result
}

fn previous_identifier(text: &str, before: usize) -> Option<String> {
    let bytes = text.as_bytes();
    let mut end = before;
    while end > 0 && bytes[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    while end > 0 && matches!(bytes[end - 1], b')' | b']') {
        return None;
    }
    let mut start = end;
    while start > 0 && is_identifier_continue(bytes[start - 1]) {
        start -= 1;
    }
    (start < end).then(|| text[start..end].to_owned())
}

fn parameter_names(language: &LanguageId, signature: &str) -> Vec<String> {
    let Some(open) = signature.find('(') else {
        return Vec::new();
    };
    let Some(close_rel) = signature[open + 1..].find(')') else {
        return Vec::new();
    };
    let params = &signature[open + 1..open + 1 + close_rel];
    let separators: &[char] = if matches!(language, LanguageId::Pascal) {
        &[',', ';']
    } else {
        &[',']
    };

    let mut out = Vec::new();
    for parameter in params.split(separators) {
        let parameter = parameter.trim();
        if parameter.is_empty() || parameter == "void" || parameter == "..." {
            continue;
        }

        let name = match language {
            LanguageId::Python | LanguageId::Rust => {
                parameter
                    .split(|ch| ch == ':' || ch == '=')
                    .next()
                    .unwrap_or(parameter)
                    .trim()
                    .trim_start_matches('&')
                    .trim_start_matches("mut ")
                    .trim_start_matches('*')
                    .to_owned()
            }
            LanguageId::Pascal => {
                parameter
                    .split(':')
                    .next()
                    .unwrap_or(parameter)
                    .split_whitespace()
                    .last()
                    .unwrap_or("")
                    .to_owned()
            }
            LanguageId::C | LanguageId::Cpp => {
                identifier_words(parameter).into_iter().last().unwrap_or_default()
            }
            LanguageId::Custom(_) => String::new(),
        };

        if !name.is_empty() && !is_keyword(language, &name) {
            out.push(name);
        }
    }
    out
}

fn identifier_words(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if !is_identifier_start(bytes[i]) {
            i += 1;
            continue;
        }
        let (word, end) = read_identifier(text, i);
        out.push(word);
        i = end;
    }
    out
}

/// Parse explicit generic arguments at a call site.
///
/// Supported lightweight forms are C++ `foo<int>(...)` and Rust
/// `foo::<u32>(...)` / `Type::method::<T>(...)`. Nested angle brackets are
/// retained textually; exact overload/trait/template resolution belongs to an
/// optional semantic provider.
fn parse_explicit_type_arguments(
    language: &LanguageId,
    text: &str,
    bytes: &[u8],
    after_name: usize,
) -> Option<(Vec<String>, usize)> {
    if !matches!(language, LanguageId::Cpp | LanguageId::Rust) {
        return None;
    }

    let mut cursor = skip_spaces(bytes, after_name);

    // Rust's turbofish syntax places `::` between the callable name and `<`.
    if matches!(language, LanguageId::Rust)
        && bytes.get(cursor..cursor.saturating_add(2)) == Some(b"::")
    {
        cursor += 2;
        cursor = skip_spaces(bytes, cursor);
    }

    if bytes.get(cursor) != Some(&b'<') {
        return None;
    }

    let close = find_matching_angle(bytes, cursor)?;
    let after = skip_spaces(bytes, close + 1);
    if bytes.get(after) != Some(&b'(') {
        return None;
    }

    let raw = &text[cursor + 1..close];
    let arguments = split_type_arguments(raw);
    if arguments.is_empty() {
        return None;
    }

    Some((arguments, close + 1))
}

fn find_matching_angle(bytes: &[u8], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut index = open;

    while index < bytes.len() {
        match bytes[index] {
            b'<' => depth += 1,
            b'>' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(index);
                }
            }
            b'\'' | b'"' => {
                // Skip quoted material so a `>` inside a literal cannot close
                // the generic list. This is intentionally small and local.
                let quote = bytes[index];
                index += 1;
                while index < bytes.len() {
                    if bytes[index] == b'\\' {
                        index = (index + 2).min(bytes.len());
                        continue;
                    }
                    if bytes[index] == quote {
                        break;
                    }
                    index += 1;
                }
            }
            _ => {}
        }
        index += 1;
    }
    None
}

fn split_type_arguments(raw: &str) -> Vec<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut angle = 0usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;

    for (index, byte) in bytes.iter().copied().enumerate() {
        match byte {
            b'<' => angle += 1,
            b'>' => angle = angle.saturating_sub(1),
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b',' if angle == 0 && paren == 0 && bracket == 0 => {
                let item = raw[start..index].trim();
                if !item.is_empty() {
                    out.push(item.to_owned());
                }
                start = index + 1;
            }
            _ => {}
        }
    }

    let item = raw[start..].trim();
    if !item.is_empty() {
        out.push(item.to_owned());
    }
    out
}

fn read_identifier(text: &str, start: usize) -> (String, usize) {
    let bytes = text.as_bytes();
    let mut end = start + 1;
    while end < bytes.len() && is_identifier_continue(bytes[end]) {
        end += 1;
    }
    (text[start..end].to_owned(), end)
}

fn skip_spaces(bytes: &[u8], mut index: usize) -> usize {
    while index < bytes.len() && bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    index
}

fn skip_non_code(language: &LanguageId, bytes: &[u8], index: &mut usize, line: &mut usize) -> bool {
    let i = *index;
    if i >= bytes.len() {
        return false;
    }

    if matches!(language, LanguageId::C | LanguageId::Cpp | LanguageId::Rust | LanguageId::Pascal)
        && bytes.get(i..i + 2) == Some(b"//")
    {
        *index += 2;
        while *index < bytes.len() && bytes[*index] != b'\n' {
            *index += 1;
        }
        return true;
    }
    if matches!(language, LanguageId::Python) && bytes[i] == b'#' {
        while *index < bytes.len() && bytes[*index] != b'\n' {
            *index += 1;
        }
        return true;
    }
    if matches!(language, LanguageId::C | LanguageId::Cpp | LanguageId::Rust)
        && bytes.get(i..i + 2) == Some(b"/*")
    {
        *index += 2;
        while *index + 1 < bytes.len() {
            if bytes[*index] == b'\n' {
                *line += 1;
            }
            if bytes.get(*index..*index + 2) == Some(b"*/") {
                *index += 2;
                break;
            }
            *index += 1;
        }
        return true;
    }
    if matches!(language, LanguageId::Pascal) && bytes[i] == b'{' {
        *index += 1;
        while *index < bytes.len() && bytes[*index] != b'}' {
            if bytes[*index] == b'\n' {
                *line += 1;
            }
            *index += 1;
        }
        *index = (*index + 1).min(bytes.len());
        return true;
    }
    if matches!(language, LanguageId::Pascal) && bytes.get(i..i + 2) == Some(b"(*") {
        *index += 2;
        while *index + 1 < bytes.len() {
            if bytes[*index] == b'\n' {
                *line += 1;
            }
            if bytes.get(*index..*index + 2) == Some(b"*)") {
                *index += 2;
                break;
            }
            *index += 1;
        }
        return true;
    }
    if bytes[i] == b'\'' || bytes[i] == b'"' {
        let quote = bytes[i];
        *index += 1;
        while *index < bytes.len() {
            if bytes[*index] == b'\n' {
                *line += 1;
            }
            if bytes[*index] == b'\\' && !matches!(language, LanguageId::Pascal) {
                *index = (*index + 2).min(bytes.len());
                continue;
            }
            if bytes[*index] == quote {
                if matches!(language, LanguageId::Pascal)
                    && bytes.get(*index + 1) == Some(&quote)
                {
                    *index += 2;
                    continue;
                }
                *index += 1;
                break;
            }
            *index += 1;
        }
        return true;
    }
    false
}

fn is_identifier_start(byte: u8) -> bool {
    byte == b'_' || byte.is_ascii_alphabetic()
}

fn is_identifier_continue(byte: u8) -> bool {
    byte == b'_' || byte.is_ascii_alphanumeric()
}

fn looks_like_builtin_type(language: &LanguageId, value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    match language {
        LanguageId::C | LanguageId::Cpp => matches!(
            lower.as_str(),
            "void" | "bool" | "char" | "short" | "int" | "long" | "float" | "double" | "signed" | "unsigned" | "size_t"
        ),
        LanguageId::Rust => matches!(
            value,
            "bool" | "char" | "str" | "String" | "usize" | "isize" | "u8" | "u16" | "u32" | "u64" | "u128" | "i8" | "i16" | "i32" | "i64" | "i128" | "f32" | "f64" | "Self"
        ),
        LanguageId::Python => matches!(value, "int" | "float" | "str" | "bytes" | "bool" | "list" | "dict" | "set" | "tuple" | "object" | "None"),
        LanguageId::Pascal => matches!(
            lower.as_str(),
            "integer" | "cardinal" | "byte" | "word" | "longint" | "int64" | "boolean" | "char" | "string" | "real" | "single" | "double" | "extended" | "pointer"
        ),
        LanguageId::Custom(_) => false,
    }
}

fn is_keyword(language: &LanguageId, value: &str) -> bool {
    let value = if matches!(language, LanguageId::Pascal) {
        value.to_ascii_lowercase()
    } else {
        value.to_owned()
    };

    let common = ["true", "false", "null", "none"];
    if common.contains(&value.as_str()) {
        return true;
    }

    match language {
        LanguageId::C | LanguageId::Cpp => matches!(
            value.as_str(),
            "auto" | "break" | "case" | "char" | "class" | "const" | "continue"
                | "default" | "delete" | "do" | "double" | "else" | "enum" | "extern"
                | "float" | "for" | "goto" | "if" | "inline" | "int" | "long" | "namespace"
                | "new" | "operator" | "private" | "protected" | "public" | "register"
                | "return" | "short" | "signed" | "sizeof" | "static" | "struct" | "switch"
                | "template" | "this" | "throw" | "try" | "typedef" | "typename" | "union"
                | "unsigned" | "using" | "virtual" | "void" | "volatile" | "while"
        ),
        LanguageId::Rust => matches!(
            value.as_str(),
            "as" | "async" | "await" | "break" | "const" | "continue" | "crate" | "dyn"
                | "else" | "enum" | "extern" | "false" | "fn" | "for" | "if" | "impl" | "in"
                | "let" | "loop" | "match" | "mod" | "move" | "mut" | "pub" | "ref" | "return"
                | "self" | "Self" | "static" | "struct" | "super" | "trait" | "true" | "type"
                | "unsafe" | "use" | "where" | "while"
        ),
        LanguageId::Python => matches!(
            value.as_str(),
            "and" | "as" | "assert" | "async" | "await" | "break" | "class" | "continue"
                | "def" | "del" | "elif" | "else" | "except" | "finally" | "for" | "from"
                | "global" | "if" | "import" | "in" | "is" | "lambda" | "nonlocal" | "not"
                | "or" | "pass" | "raise" | "return" | "try" | "while" | "with" | "yield"
                | "True" | "False" | "None"
        ),
        LanguageId::Pascal => matches!(
            value.as_str(),
            "and" | "array" | "begin" | "case" | "class" | "const" | "constructor" | "destructor"
                | "div" | "do" | "downto" | "else" | "end" | "except" | "file" | "finally"
                | "for" | "function" | "goto" | "if" | "implementation" | "in" | "interface"
                | "mod" | "nil" | "not" | "of" | "or" | "procedure" | "program" | "record"
                | "repeat" | "set" | "then" | "to" | "type" | "unit" | "until" | "uses" | "var"
                | "while" | "with" | "xor"
        ),
        LanguageId::Custom(_) => false,
    }
}

fn fold_edges(edges: &mut Vec<DependencyEdge>) {
    let mut folded: Vec<DependencyEdge> = Vec::new();
    for edge in edges.drain(..) {
        if let Some(existing) = folded.iter_mut().find(|existing| edge_key(existing) == edge_key(&edge)) {
            existing.occurrences += edge.occurrences;
            for candidate in edge.candidates {
                if !existing.candidates.contains(&candidate) {
                    existing.candidates.push(candidate);
                }
            }
            if origin_rank(edge.origin) > origin_rank(existing.origin) {
                existing.origin = edge.origin;
                existing.resolution = edge.resolution;
                existing.dispatch = edge.dispatch;
            }
        } else {
            folded.push(edge);
        }
    }
    for edge in &mut folded {
        edge.candidates.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        edge.candidates.dedup();
    }
    folded.sort_by(|a, b| {
        a.from
            .as_str()
            .cmp(b.from.as_str())
            .then_with(|| target_text(&a.target).cmp(&target_text(&b.target)))
            .then_with(|| kind_label(a.kind).cmp(kind_label(b.kind)))
    });
    *edges = folded;
}

fn same_effective_dependency(left: &DependencyEdge, right: &DependencyEdge) -> bool {
    left.from == right.from
        && left.kind == right.kind
        && left.type_arguments == right.type_arguments
        && simple_target_name(&left.target) == simple_target_name(&right.target)
}

fn simple_target_name(target: &DependencyTarget) -> String {
    let raw = match target {
        DependencyTarget::Symbol(id) => id.as_str(),
        DependencyTarget::Name(name) => name.as_str(),
    };
    let last = raw
        .rsplit('/')
        .next()
        .unwrap_or(raw)
        .rsplit("::")
        .next()
        .unwrap_or(raw)
        .rsplit("->")
        .next()
        .unwrap_or(raw)
        .rsplit('.')
        .next()
        .unwrap_or(raw);
    last.split_once(':').map(|(_, name)| name).unwrap_or(last).to_owned()
}

fn edge_key(edge: &DependencyEdge) -> (String, String, DependencyKind, String) {
    (
        edge.from.as_str().to_owned(),
        target_text(&edge.target),
        edge.kind,
        edge.type_arguments.join(","),
    )
}

fn target_text(target: &DependencyTarget) -> String {
    match target {
        DependencyTarget::Symbol(id) => id.as_str().to_owned(),
        DependencyTarget::Name(name) => name.clone(),
    }
}

fn origin_rank(origin: DependencyOrigin) -> u8 {
    match origin {
        DependencyOrigin::Syntax => 0,
        DependencyOrigin::Parser => 1,
        DependencyOrigin::Semantic => 2,
        DependencyOrigin::Runtime => 3,
    }
}

fn kind_label(kind: DependencyKind) -> &'static str {
    match kind {
        DependencyKind::Call => "call",
        DependencyKind::MethodCall => "method_call",
        DependencyKind::Read => "read",
        DependencyKind::Write => "write",
        DependencyKind::ReadWrite => "read_write",
        DependencyKind::TypeReference => "type",
        DependencyKind::Import => "import",
        DependencyKind::Inheritance => "inheritance",
        DependencyKind::TraitBound => "trait_bound",
        DependencyKind::Implementation => "implementation",
        DependencyKind::Construction => "construction",
    }
}

fn dispatch_label(dispatch: DispatchKind) -> &'static str {
    match dispatch {
        DispatchKind::Direct => "direct",
        DispatchKind::Method => "method",
        DispatchKind::Virtual => "virtual",
        DispatchKind::Trait => "trait",
        DispatchKind::Indirect => "indirect",
        DispatchKind::Dynamic => "dynamic",
    }
}

fn resolution_label(resolution: Resolution) -> &'static str {
    match resolution {
        Resolution::Exact => "exact",
        Resolution::Probable => "probable",
        Resolution::Ambiguous => "ambiguous",
        Resolution::Dynamic => "dynamic",
        Resolution::Unresolved => "unresolved",
    }
}
