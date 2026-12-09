use crate::{DependencyKind, DependencyTarget, ProjectIndex, Symbol, SymbolId, SymbolKind};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};

/// A function-like symbol together with the module that owns it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FunctionLocation {
    pub module: String,
    pub symbol: SymbolId,
}

impl FunctionLocation {
    pub fn new(module: impl Into<String>, symbol: SymbolId) -> Self {
        Self {
            module: module.into(),
            symbol,
        }
    }
}

/// Which direction a call hierarchy is traversed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CallDirection {
    Calls,
    CalledBy,
}

/// One node in a recursive call/caller tree.
///
/// `unresolved_name` is used when CodeGraph can see a call but static analysis
/// cannot yet map it to a concrete function. Such leaves are still useful to a
/// human or AI and should not disappear from the hierarchy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallHierarchyNode {
    pub function: Option<FunctionLocation>,
    pub unresolved_name: Option<String>,
    pub children: Vec<CallHierarchyNode>,
    /// True when expanding this node again would revisit a function already in
    /// the current ancestry. Recursion is therefore shown without looping.
    pub recursive: bool,
}

impl CallHierarchyNode {
    fn resolved(function: FunctionLocation) -> Self {
        Self {
            function: Some(function),
            unresolved_name: None,
            children: Vec::new(),
            recursive: false,
        }
    }

    fn unresolved(name: impl Into<String>) -> Self {
        Self {
            function: None,
            unresolved_name: Some(name.into()),
            children: Vec::new(),
            recursive: false,
        }
    }
}

/// Name selector used by export/report APIs.
///
/// Patterns use a deliberately small wildcard notation:
/// - `*` or an empty pattern: all functions
/// - `save*`: names beginning with `save`
/// - `*save`: names ending with `save`
/// - `*save*`: names containing `save`
/// - `save`: exact name
///
/// Multiple patterns may be separated with commas or semicolons.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FunctionSelector {
    pub pattern: String,
}

impl FunctionSelector {
    pub fn all() -> Self {
        Self {
            pattern: "*".to_owned(),
        }
    }

    pub fn new(pattern: impl Into<String>) -> Self {
        Self {
            pattern: pattern.into(),
        }
    }

    pub fn matches(&self, name: &str) -> bool {
        let patterns: Vec<&str> = self
            .pattern
            .split(|ch| ch == ',' || ch == ';')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .collect();

        if patterns.is_empty() {
            return true;
        }

        let name = name.to_ascii_lowercase();
        patterns
            .into_iter()
            .any(|pattern| wildcard_match(&name, &pattern.to_ascii_lowercase()))
    }
}

/// A coarse export phase suitable for a GUI progress indicator.
///
/// Building the adjacency cache is intentionally separated from rendering so
/// callers can show meaningful progress even for very large binaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExportPhase {
    BuildingGraph,
    RenderingFunctions,
}

/// Progress emitted by the progress-aware export APIs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportProgress {
    pub phase: ExportPhase,
    pub current: usize,
    pub total: usize,
}

impl ProjectIndex {
    /// Locate every callable symbol in the loaded project without loading a
    /// source body or disassembly.
    pub fn functions(&self) -> Vec<FunctionLocation> {
        let mut functions = Vec::new();
        for module in self.modules() {
            collect_functions(&module.name, &module.outline.symbols, &mut functions);
        }
        functions.sort_by(|left, right| {
            left.module
                .cmp(&right.module)
                .then_with(|| left.symbol.as_str().cmp(right.symbol.as_str()))
        });
        functions
    }

    /// Locate functions whose simple names match a compact wildcard selector.
    pub fn functions_matching(&self, selector: &FunctionSelector) -> Vec<FunctionLocation> {
        self.functions()
            .into_iter()
            .filter(|location| {
                self.module(&location.module)
                    .and_then(|module| module.outline.find(&location.symbol))
                    .map(|symbol| selector.matches(&symbol.name))
                    .unwrap_or(false)
            })
            .collect()
    }

    /// Build the complete reachable call hierarchy for one function.
    /// Recursive cycles are retained as leaf nodes marked `recursive`.
    pub fn call_hierarchy(
        &self,
        module: &str,
        symbol: &SymbolId,
    ) -> Option<CallHierarchyNode> {
        self.build_hierarchy(module, symbol, CallDirection::Calls)
    }

    /// Build the complete reachable caller hierarchy for one function.
    /// Recursive cycles are retained as leaf nodes marked `recursive`.
    pub fn caller_hierarchy(
        &self,
        module: &str,
        symbol: &SymbolId,
    ) -> Option<CallHierarchyNode> {
        self.build_hierarchy(module, symbol, CallDirection::CalledBy)
    }

    pub fn build_hierarchy(
        &self,
        module: &str,
        symbol: &SymbolId,
        direction: CallDirection,
    ) -> Option<CallHierarchyNode> {
        let owner = self.module(module)?;
        let root_symbol = owner.outline.find(symbol)?;
        if !is_callable(root_symbol.kind) {
            return None;
        }

        let root = FunctionLocation::new(module, symbol.clone());
        let mut path = HashSet::new();
        path.insert(root.clone());
        Some(self.expand_hierarchy(root, direction, &mut path))
    }

    fn expand_hierarchy(
        &self,
        location: FunctionLocation,
        direction: CallDirection,
        path: &mut HashSet<FunctionLocation>,
    ) -> CallHierarchyNode {
        let mut node = CallHierarchyNode::resolved(location.clone());

        let (targets, unresolved) = match direction {
            CallDirection::Calls => (self.direct_calls(&location), self.unresolved_calls(&location)),
            CallDirection::CalledBy => (self.direct_callers(&location), Vec::new()),
        };

        for target in targets {
            if path.contains(&target) {
                let mut cycle = CallHierarchyNode::resolved(target);
                cycle.recursive = true;
                node.children.push(cycle);
                continue;
            }

            path.insert(target.clone());
            node.children
                .push(self.expand_hierarchy(target.clone(), direction, path));
            path.remove(&target);
        }

        for name in unresolved {
            node.children.push(CallHierarchyNode::unresolved(name));
        }

        node
    }

    /// Direct resolved/candidate callees, including cross-module calls.
    pub fn direct_calls(&self, location: &FunctionLocation) -> Vec<FunctionLocation> {
        let Some(module) = self.module(&location.module) else {
            return Vec::new();
        };

        let mut result = Vec::new();
        let mut seen = HashSet::new();

        for edge in module.outline.dependencies.calls_of(&location.symbol) {
            if let DependencyTarget::Symbol(target) = &edge.target {
                push_if_callable(self, &location.module, target, &mut result, &mut seen);
            }
            for candidate in &edge.candidates {
                push_if_callable(self, &location.module, candidate, &mut result, &mut seen);
            }
        }

        for edge in self.cross_calls_of(&location.module, &location.symbol) {
            push_if_callable(self, &edge.to_module, &edge.to_symbol, &mut result, &mut seen);
        }

        sort_locations(self, &mut result);
        result
    }

    /// Direct callers, including callers from other loaded modules.
    pub fn direct_callers(&self, location: &FunctionLocation) -> Vec<FunctionLocation> {
        let Some(module) = self.module(&location.module) else {
            return Vec::new();
        };

        let mut result = Vec::new();
        let mut seen = HashSet::new();

        for edge in module.outline.dependencies.callers_of(&location.symbol) {
            push_if_callable(self, &location.module, &edge.from, &mut result, &mut seen);
        }

        for edge in self.cross_callers_of(&location.module, &location.symbol) {
            push_if_callable(self, &edge.from_module, &edge.from_symbol, &mut result, &mut seen);
        }

        sort_locations(self, &mut result);
        result
    }

    /// Calls whose names are visible but whose concrete target is not yet
    /// resolved or represented by any candidate/cross-module edge.
    pub fn unresolved_calls(&self, location: &FunctionLocation) -> Vec<String> {
        let Some(module) = self.module(&location.module) else {
            return Vec::new();
        };

        let cross = self.cross_calls_of(&location.module, &location.symbol);
        let mut names = Vec::new();
        let mut seen = HashSet::new();

        for edge in module.outline.dependencies.calls_of(&location.symbol) {
            let DependencyTarget::Name(name) = &edge.target else {
                continue;
            };
            if !edge.candidates.is_empty() {
                continue;
            }

            let resolved_cross = cross.iter().any(|cross_edge| {
                self.module(&cross_edge.to_module)
                    .and_then(|target_module| target_module.outline.find(&cross_edge.to_symbol))
                    .map(|symbol| simple_name(&symbol.name).eq_ignore_ascii_case(simple_name(name)))
                    .unwrap_or(false)
            });
            if resolved_cross {
                continue;
            }

            if seen.insert(name.to_ascii_lowercase()) {
                names.push(name.clone());
            }
        }

        names.sort_by_key(|name| name.to_ascii_lowercase());
        names
    }

    /// Render a function report suitable for saving or handing to an AI.
    ///
    /// The non-progress API delegates to the optimized exporter. The exporter
    /// resolves direct call adjacency once for the whole project and derives
    /// callers by inversion instead of repeatedly rescanning dependency edges
    /// for every root function.
    pub fn export_functions_text(&self, selector: &FunctionSelector) -> String {
        self.export_functions_text_with_progress(selector, |_| {})
    }

    /// Progress-aware version of [`ProjectIndex::export_functions_text`].
    pub fn export_functions_text_with_progress<F>(
        &self,
        selector: &FunctionSelector,
        mut progress: F,
    ) -> String
    where
        F: FnMut(ExportProgress),
    {
        // Enumerate callable symbols once. `ExportGraph` reuses this same list
        // instead of walking every module a second time.
        let all_functions = self.functions();
        let roots: Vec<FunctionLocation> = all_functions
            .iter()
            .filter(|location| {
                self.module(&location.module)
                    .and_then(|module| module.outline.find(&location.symbol))
                    .map(|symbol| selector.matches(&symbol.name))
                    .unwrap_or(false)
            })
            .cloned()
            .collect();
        self.export_locations_text(
            &roots,
            &all_functions,
            &format!("Filter: {}", selector.pattern),
            &mut progress,
        )
    }

    /// Export exactly one selected function, identified by module + symbol ID.
    /// This avoids name ambiguity when several modules contain the same name.
    pub fn export_function_text(&self, location: &FunctionLocation) -> Option<String> {
        self.export_function_text_with_progress(location, |_| {})
    }

    /// Progress-aware version of [`ProjectIndex::export_function_text`].
    pub fn export_function_text_with_progress<F>(
        &self,
        location: &FunctionLocation,
        mut progress: F,
    ) -> Option<String>
    where
        F: FnMut(ExportProgress),
    {
        let module = self.module(&location.module)?;
        let symbol = module.outline.find(&location.symbol)?;
        if !is_callable(symbol.kind) {
            return None;
        }

        let all_functions = self.functions();
        Some(self.export_locations_text(
            std::slice::from_ref(location),
            &all_functions,
            "Selected function",
            &mut progress,
        ))
    }

    fn export_locations_text<F>(
        &self,
        roots: &[FunctionLocation],
        all_functions: &[FunctionLocation],
        selector_label: &str,
        progress: &mut F,
    ) -> String
    where
        F: FnMut(ExportProgress),
    {
        let graph = ExportGraph::build(self, all_functions, progress);

        let mut out = String::from("CODEGRAPH FUNCTION EXPORT\n");
        out.push_str(selector_label);
        out.push('\n');
        out.push_str(&format!("Functions: {}\n", roots.len()));

        if roots.is_empty() {
            progress(ExportProgress {
                phase: ExportPhase::RenderingFunctions,
                current: 0,
                total: 0,
            });
            return out;
        }

        progress(ExportProgress {
            phase: ExportPhase::RenderingFunctions,
            current: 0,
            total: roots.len(),
        });

        // Share expansion state across the whole report. Every function still
        // gets its own section and direct relationships, but a deep subtree that
        // has already been rendered for an earlier root is referenced as
        // `[already expanded]` instead of being walked and printed again. This
        // keeps Export All close to graph-linear work rather than multiplying a
        // full graph traversal by the number of exported roots.
        let mut rendered = ExportRenderState::default();
        for (index, location) in roots.iter().enumerate() {
            render_function_report(&graph, location, &mut out, &mut rendered);
            progress(ExportProgress {
                phase: ExportPhase::RenderingFunctions,
                current: index + 1,
                total: roots.len(),
            });
        }

        out
    }
}

/// Call/caller adjacency resolved once per export operation.
///
/// This is intentionally private: interactive browsing still uses the cheap
/// direct query APIs and its own GUI cache. Exporting many function roots is a
/// different workload where a one-time whole-project adjacency snapshot is much
/// cheaper than recursively rediscovering the same edges for every function.
#[derive(Default)]
struct ExportGraph {
    calls: HashMap<FunctionLocation, Vec<FunctionLocation>>,
    callers: HashMap<FunctionLocation, Vec<FunctionLocation>>,
    unresolved: HashMap<FunctionLocation, Vec<String>>,
    functions: HashMap<FunctionLocation, ExportFunctionInfo>,
    other: HashMap<FunctionLocation, BTreeMap<&'static str, Vec<String>>>,
}

#[derive(Debug, Clone)]
struct ExportFunctionInfo {
    name: String,
    signature: String,
    address: Option<u64>,
}

impl ExportGraph {
    fn build<F>(
        index: &ProjectIndex,
        functions: &[FunctionLocation],
        progress: &mut F,
    ) -> Self
    where
        F: FnMut(ExportProgress),
    {
        let callable: HashSet<FunctionLocation> = functions.iter().cloned().collect();
        let mut graph = Self::default();

        for location in functions {
            graph.calls.entry(location.clone()).or_default();
            graph.callers.entry(location.clone()).or_default();
            if let Some(symbol) = index
                .module(&location.module)
                .and_then(|module| module.outline.find(&location.symbol))
            {
                graph.functions.insert(
                    location.clone(),
                    ExportFunctionInfo {
                        name: symbol.name.clone(),
                        signature: display_signature(symbol),
                        address: symbol.address.map(|address| address.virtual_address),
                    },
                );
            }
        }

        // Export used to call direct_calls()/unresolved_calls() once for every
        // function. Those helpers are ideal for interactive lookup, but doing
        // that for all functions repeatedly scans module/cross-module edge
        // vectors. Here we make one pass over the edges instead.
        let local_edge_count: usize = index
            .modules()
            .map(|module| module.outline.dependencies.edges.len())
            .sum();
        let cross_edge_count = index.cross_symbol_edges().len();
        let total = local_edge_count + cross_edge_count;
        let mut current = 0usize;
        let progress_step = (total / 100).max(1);

        progress(ExportProgress {
            phase: ExportPhase::BuildingGraph,
            current: 0,
            total,
        });

        // Cross-module edges are known targets. Besides adding those calls,
        // remember the simple target names so matching local unresolved-name
        // edges are not also exported as unresolved duplicates.
        let mut resolved_cross_names: HashSet<(FunctionLocation, String)> = HashSet::new();
        for edge in index.cross_symbol_edges() {
            if is_call_kind(edge.kind) {
                let from = FunctionLocation::new(edge.from_module.as_str(), edge.from_symbol.clone());
                let to = FunctionLocation::new(edge.to_module.as_str(), edge.to_symbol.clone());
                if callable.contains(&from) && callable.contains(&to) {
                    graph.calls.entry(from.clone()).or_default().push(to.clone());
                    if let Some(info) = graph.functions.get(&to) {
                        resolved_cross_names.insert((
                            from,
                            simple_name(&info.name).to_ascii_lowercase(),
                        ));
                    }
                }
            }
            current += 1;
            maybe_report_build_progress(progress, current, total, progress_step);
        }

        for module in index.modules() {
            for edge in &module.outline.dependencies.edges {
                let from = FunctionLocation::new(module.name.as_str(), edge.from.clone());
                if is_call_kind(edge.kind) {
                    if callable.contains(&from) {
                        match &edge.target {
                            DependencyTarget::Symbol(target) => {
                                let target = FunctionLocation::new(module.name.as_str(), target.clone());
                                if callable.contains(&target) {
                                    graph.calls.entry(from.clone()).or_default().push(target);
                                }
                            }
                            DependencyTarget::Name(name) => {
                                if edge.candidates.is_empty()
                                    && !resolved_cross_names.contains(&(
                                        from.clone(),
                                        simple_name(name).to_ascii_lowercase(),
                                    ))
                                {
                                    graph
                                        .unresolved
                                        .entry(from.clone())
                                        .or_default()
                                        .push(name.clone());
                                }
                            }
                        }

                        for candidate in &edge.candidates {
                            let target = FunctionLocation::new(module.name.as_str(), candidate.clone());
                            if callable.contains(&target) {
                                graph.calls.entry(from.clone()).or_default().push(target);
                            }
                        }
                    }
                } else if callable.contains(&from) {
                    let label = match &edge.target {
                        DependencyTarget::Symbol(target) => module
                            .outline
                            .find(target)
                            .map(display_signature)
                            .unwrap_or_else(|| target.to_string()),
                        DependencyTarget::Name(name) => name.clone(),
                    };
                    graph
                        .other
                        .entry(from)
                        .or_default()
                        .entry(dependency_kind_label(edge.kind))
                        .or_default()
                        .push(label);
                }
                current += 1;
                maybe_report_build_progress(progress, current, total, progress_step);
            }
        }

        // Normalize outgoing calls and unresolved names once.
        for calls in graph.calls.values_mut() {
            sort_locations(index, calls);
            calls.dedup();
        }
        for unresolved in graph.unresolved.values_mut() {
            unresolved.sort_by_key(|name| name.to_ascii_lowercase());
            unresolved.dedup_by(|left, right| left.eq_ignore_ascii_case(right));
        }
        for groups in graph.other.values_mut() {
            for labels in groups.values_mut() {
                labels.sort();
                labels.dedup();
            }
        }

        // Caller information is simply the reverse of resolved call adjacency.
        for (caller, callees) in &graph.calls {
            for callee in callees {
                graph
                    .callers
                    .entry(callee.clone())
                    .or_default()
                    .push(caller.clone());
            }
        }
        for callers in graph.callers.values_mut() {
            sort_locations(index, callers);
            callers.dedup();
        }

        if current < total || total == 0 {
            progress(ExportProgress {
                phase: ExportPhase::BuildingGraph,
                current: total,
                total,
            });
        }

        graph
    }

    fn targets(&self, location: &FunctionLocation, direction: CallDirection) -> &[FunctionLocation] {
        match direction {
            CallDirection::Calls => self.calls.get(location),
            CallDirection::CalledBy => self.callers.get(location),
        }
        .map(Vec::as_slice)
        .unwrap_or(&[])
    }

    fn unresolved(&self, location: &FunctionLocation) -> &[String] {
        self.unresolved
            .get(location)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
}

fn maybe_report_build_progress<F>(
    progress: &mut F,
    current: usize,
    total: usize,
    step: usize,
) where
    F: FnMut(ExportProgress),
{
    if current == total || current % step == 0 {
        progress(ExportProgress {
            phase: ExportPhase::BuildingGraph,
            current,
            total,
        });
    }
}

#[derive(Default)]
struct ExportRenderState {
    calls_expanded: HashSet<FunctionLocation>,
    callers_expanded: HashSet<FunctionLocation>,
}

fn render_function_report(
    graph: &ExportGraph,
    location: &FunctionLocation,
    out: &mut String,
    rendered: &mut ExportRenderState,
) {
    let Some(info) = graph.functions.get(location) else {
        return;
    };

    out.push_str("\n============================================================\n");
    out.push_str(&info.signature);
    out.push('\n');
    out.push_str(&format!("Module: {}\n", location.module));
    if let Some(address) = info.address {
        out.push_str(&format!("Address: 0x{:X}\n", address));
    }

    out.push_str("\nCALLS\n");
    let mut path = HashSet::new();
    path.insert(location.clone());
    rendered.calls_expanded.insert(location.clone());
    render_cached_children(
        graph,
        location,
        CallDirection::Calls,
        "",
        out,
        &mut path,
        &mut rendered.calls_expanded,
    );

    out.push_str("\nCALLED BY\n");
    path.clear();
    path.insert(location.clone());
    rendered.callers_expanded.insert(location.clone());
    render_cached_children(
        graph,
        location,
        CallDirection::CalledBy,
        "",
        out,
        &mut path,
        &mut rendered.callers_expanded,
    );

    if let Some(other) = graph.other.get(location) {
        if !other.is_empty() {
            out.push_str("\nOTHER DEPENDENCIES\n");
            for (kind, labels) in other {
                out.push_str(&format!("{kind}\n"));
                for (index, label) in labels.iter().enumerate() {
                    let branch = if index + 1 == labels.len() { "└─" } else { "├─" };
                    out.push_str(&format!("  {branch} {label}\n"));
                }
            }
        }
    }
}

fn render_cached_children(
    graph: &ExportGraph,
    location: &FunctionLocation,
    direction: CallDirection,
    prefix: &str,
    out: &mut String,
    path: &mut HashSet<FunctionLocation>,
    expanded: &mut HashSet<FunctionLocation>,
) {
    let targets = graph.targets(location, direction);
    let unresolved = if direction == CallDirection::Calls {
        graph.unresolved(location)
    } else {
        &[]
    };
    let child_count = targets.len() + unresolved.len();

    if child_count == 0 {
        out.push_str(prefix);
        out.push_str("(none)\n");
        return;
    }

    for (position, target) in targets.iter().enumerate() {
        let last = position + 1 == child_count;
        out.push_str(prefix);
        out.push_str(if last { "└─ " } else { "├─ " });
        render_function_label(graph, target, out);

        let recursive = path.contains(target);
        let already_expanded = !recursive && expanded.contains(target);
        if recursive {
            out.push_str("  [recursive]");
        } else if already_expanded {
            out.push_str("  [already expanded]");
        }
        out.push('\n');

        if !recursive && !already_expanded {
            expanded.insert(target.clone());
            path.insert(target.clone());
            let mut child_prefix = prefix.to_owned();
            child_prefix.push_str(if last { "   " } else { "│  " });
            render_cached_children(
                graph,
                target,
                direction,
                &child_prefix,
                out,
                path,
                expanded,
            );
            path.remove(target);
        }
    }

    for (offset, name) in unresolved.iter().enumerate() {
        let position = targets.len() + offset;
        let last = position + 1 == child_count;
        out.push_str(prefix);
        out.push_str(if last { "└─ " } else { "├─ " });
        out.push_str(name);
        out.push_str("  [unresolved]\n");
    }
}

fn render_function_label(graph: &ExportGraph, location: &FunctionLocation, out: &mut String) {
    if let Some(info) = graph.functions.get(location) {
        if let Some(address) = info.address {
            out.push_str(&format!("0x{:X}  ", address));
        }
        out.push_str(&info.signature);
    } else {
        out.push_str(location.symbol.as_str());
    }
    out.push_str(&format!("  [{}]", location.module));
}

fn collect_functions(module: &str, symbols: &[Symbol], out: &mut Vec<FunctionLocation>) {
    for symbol in symbols {
        if is_callable(symbol.kind) {
            out.push(FunctionLocation::new(module, symbol.id.clone()));
        }
        collect_functions(module, &symbol.children, out);
    }
}

fn push_if_callable(
    index: &ProjectIndex,
    module_name: &str,
    id: &SymbolId,
    out: &mut Vec<FunctionLocation>,
    seen: &mut HashSet<FunctionLocation>,
) {
    let Some(module) = index.module(module_name) else {
        return;
    };
    let Some(symbol) = module.outline.find(id) else {
        return;
    };
    if !is_callable(symbol.kind) {
        return;
    }

    let location = FunctionLocation::new(module_name, id.clone());
    if seen.insert(location.clone()) {
        out.push(location);
    }
}

fn sort_locations(index: &ProjectIndex, locations: &mut [FunctionLocation]) {
    locations.sort_by(|left, right| {
        let left_name = index
            .module(&left.module)
            .and_then(|module| module.outline.find(&left.symbol))
            .map(|symbol| symbol.name.as_str())
            .unwrap_or("");
        let right_name = index
            .module(&right.module)
            .and_then(|module| module.outline.find(&right.symbol))
            .map(|symbol| symbol.name.as_str())
            .unwrap_or("");
        left_name
            .to_ascii_lowercase()
            .cmp(&right_name.to_ascii_lowercase())
            .then_with(|| left.module.cmp(&right.module))
            .then_with(|| left.symbol.as_str().cmp(right.symbol.as_str()))
    });
}

fn wildcard_match(name: &str, pattern: &str) -> bool {
    if pattern.is_empty() || pattern == "*" {
        return true;
    }

    let starts = pattern.starts_with('*');
    let ends = pattern.ends_with('*');
    let core = pattern.trim_matches('*');

    match (starts, ends) {
        (true, true) => name.contains(core),
        (true, false) => name.ends_with(core),
        (false, true) => name.starts_with(core),
        (false, false) => name == core,
    }
}

fn display_signature(symbol: &Symbol) -> String {
    let signature = symbol.signature.trim();
    if signature.is_empty() {
        symbol.name.clone()
    } else {
        signature.to_owned()
    }
}

fn simple_name(value: &str) -> &str {
    value
        .rsplit('!')
        .next()
        .unwrap_or(value)
        .rsplit("::")
        .next()
        .unwrap_or(value)
        .rsplit('.')
        .next()
        .unwrap_or(value)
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

fn dependency_kind_label(kind: DependencyKind) -> &'static str {
    match kind {
        DependencyKind::Read => "READS",
        DependencyKind::Write => "WRITES",
        DependencyKind::ReadWrite => "READS / WRITES",
        DependencyKind::TypeReference => "USES TYPES",
        DependencyKind::Import => "IMPORTS",
        DependencyKind::Inheritance => "INHERITS",
        DependencyKind::TraitBound => "TRAIT BOUNDS",
        DependencyKind::Implementation => "IMPLEMENTS",
        DependencyKind::Call | DependencyKind::MethodCall | DependencyKind::Construction => "CALLS",
    }
}

fn is_call_kind(kind: DependencyKind) -> bool {
    matches!(
        kind,
        DependencyKind::Call | DependencyKind::MethodCall | DependencyKind::Construction
    )
}
