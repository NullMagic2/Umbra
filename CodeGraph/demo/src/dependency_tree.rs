use crate::format;
use crate::model::LoadedProject;
use codegraph::{
    CallDirection, DependencyKind, DependencyTarget, FunctionLocation, Symbol, SymbolId, SymbolKind,
};
use std::collections::{BTreeMap, HashMap};
use wxdragon::prelude::*;

const LAZY_PLACEHOLDER: &str = "(expand to load next level)";

/// Small GUI-side cache for direct call graph queries.
///
/// The project graph does not change while a project is open, so there is no
/// reason to repeatedly resolve the same direct callers/callees every time a
/// tree item is collapsed and expanded. The cache is deliberately kept in the
/// demo rather than in CodeGraph's core model: it is a presentation concern.
#[derive(Default)]
pub struct DependencyCache {
    calls: HashMap<FunctionLocation, DirectCalls>,
    callers: HashMap<FunctionLocation, Vec<FunctionLocation>>,
}

#[derive(Clone, Default)]
struct DirectCalls {
    targets: Vec<FunctionLocation>,
    unresolved: Vec<String>,
}

impl DependencyCache {
    pub fn clear(&mut self) {
        self.calls.clear();
        self.callers.clear();
    }

    fn calls(&mut self, project: &LoadedProject, location: &FunctionLocation) -> DirectCalls {
        if let Some(cached) = self.calls.get(location) {
            return cached.clone();
        }

        let value = DirectCalls {
            targets: project.index.direct_calls(location),
            unresolved: project.index.unresolved_calls(location),
        };
        self.calls.insert(location.clone(), value.clone());
        value
    }

    fn callers(
        &mut self,
        project: &LoadedProject,
        location: &FunctionLocation,
    ) -> Vec<FunctionLocation> {
        if let Some(cached) = self.callers.get(location) {
            return cached.clone();
        }

        let value = project.index.direct_callers(location);
        self.callers.insert(location.clone(), value.clone());
        value
    }
}

/// Custom data attached only to function nodes that have not had their next
/// call-graph level materialized yet.
#[derive(Clone)]
pub struct LazyDependencyNode {
    location: FunctionLocation,
    direction: CallDirection,
    /// The already-visible path from the originally selected function to this
    /// node. It lets us mark cycles without recursively traversing the graph.
    path: Vec<FunctionLocation>,
}

/// Rebuild the dependency TreeCtrl for the project root.
///
/// Only the project/module levels are expanded. Expanding every module here is
/// surprisingly expensive on large source trees and especially large PE files.
pub fn show_project(tree: TreeCtrl, project: &LoadedProject) {
    reset_tree(tree);
    let Some(root) = tree.add_root("PROJECT DEPENDENCIES", None, None) else {
        return;
    };

    if let Some(modules) = tree.append_item(&root, "MODULES", None, None) {
        for file in &project.files {
            if let Some(module) = tree.append_item(&modules, &file.module_name, None, None) {
                append_module_edges(tree, &module, project, &file.module_name);
            }
        }
        tree.expand(&modules);
    }

    tree.expand(&root);
}

/// Rebuild the dependency TreeCtrl for one module.
///
/// A module can contain thousands of recovered binary functions. We therefore
/// list the functions without eagerly building a dependency subtree for every
/// one. Selecting a function in the main tree gives the full lazy call view.
pub fn show_module(tree: TreeCtrl, project: &LoadedProject, module_name: &str) {
    reset_tree(tree);
    let Some(root) = tree.add_root(module_name, None, None) else {
        return;
    };

    append_module_edges(tree, &root, project, module_name);

    if let Some(file) = project.file(module_name) {
        if let Some(functions) = tree.append_item(&root, "FUNCTIONS", None, None) {
            let mut callable = Vec::new();
            collect_callable(&file.document.outline().symbols, &mut callable);
            for symbol in callable {
                let label = format::dependency_signature(symbol);
                let _ = tree.append_item(&functions, &label, None, None);
            }
        }
    }

    tree.expand(&root);
}

/// Show one selected symbol. For callable symbols only the first Calls / Called
/// by level is computed immediately. Deeper levels are populated when the user
/// expands a function node in the dependency tree.
pub fn show_symbol(
    tree: TreeCtrl,
    project: &LoadedProject,
    cache: &mut DependencyCache,
    module_name: &str,
    id: &SymbolId,
) {
    reset_tree(tree);
    let Some(symbol) = project.symbol(module_name, id) else {
        let _ = tree.add_root("Symbol no longer exists", None, None);
        return;
    };

    let label = format::dependency_signature(symbol);
    let Some(root) = tree.add_root(&label, None, None) else {
        return;
    };

    if is_callable(symbol.kind) {
        let location = FunctionLocation::new(module_name, id.clone());

        if let Some(calls) = tree.append_item(&root, "CALLS", None, None) {
            populate_direction_children(
                tree,
                &calls,
                project,
                cache,
                &location,
                CallDirection::Calls,
                &[location.clone()],
            );
            tree.expand(&calls);
        }

        if let Some(callers) = tree.append_item(&root, "CALLED BY", None, None) {
            populate_direction_children(
                tree,
                &callers,
                project,
                cache,
                &location,
                CallDirection::CalledBy,
                &[location.clone()],
            );
            tree.expand(&callers);
        }
    }

    append_other_dependencies(tree, &root, project, module_name, id, symbol.kind);
    tree.expand(&root);
}

/// Called from TreeCtrl's item-expanding event. It replaces the single cheap
/// placeholder child with exactly one more graph level. Nothing below that
/// level is traversed until the user expands it too.
pub fn expand_lazy_item(
    tree: TreeCtrl,
    item: &TreeItemId,
    project: &LoadedProject,
    cache: &mut DependencyCache,
) {
    let Some(data) = tree.get_custom_data(item) else {
        return;
    };
    let Some(node) = data.downcast_ref::<LazyDependencyNode>() else {
        return;
    };
    let node = node.clone();

    // A lazy item starts with one marker child. After it has been populated,
    // subsequent collapse/expand operations are free: the already-created
    // children are simply reused.
    let Some((first_child, _)) = tree.get_first_child(item) else {
        return;
    };
    if tree.get_item_text(&first_child).as_deref() != Some(LAZY_PLACEHOLDER) {
        return;
    }

    tree.delete_children(item);
    populate_direction_children(
        tree,
        item,
        project,
        cache,
        &node.location,
        node.direction,
        &node.path,
    );
}

fn populate_direction_children(
    tree: TreeCtrl,
    parent: &TreeItemId,
    project: &LoadedProject,
    cache: &mut DependencyCache,
    location: &FunctionLocation,
    direction: CallDirection,
    path: &[FunctionLocation],
) {
    let (targets, unresolved) = match direction {
        CallDirection::Calls => {
            let calls = cache.calls(project, location);
            (calls.targets, calls.unresolved)
        }
        CallDirection::CalledBy => (cache.callers(project, location), Vec::new()),
    };

    if targets.is_empty() && unresolved.is_empty() {
        let _ = tree.append_item(parent, "(none)", None, None);
        return;
    }

    for target in targets {
        append_lazy_function(tree, parent, project, target, direction, path);
    }

    for name in unresolved {
        let _ = tree.append_item(parent, &format!("{name}  [unresolved]"), None, None);
    }
}

fn append_lazy_function(
    tree: TreeCtrl,
    parent: &TreeItemId,
    project: &LoadedProject,
    location: FunctionLocation,
    direction: CallDirection,
    path: &[FunctionLocation],
) {
    let recursive = path.contains(&location);
    let mut label = function_location_label(project, &location);
    if recursive {
        label.push_str("  [recursive]");
        let _ = tree.append_item(parent, &label, None, None);
        return;
    }

    let mut next_path = path.to_vec();
    next_path.push(location.clone());

    let Some(item) = tree.append_item_with_data(
        parent,
        &label,
        LazyDependencyNode {
            location,
            direction,
            path: next_path,
        },
        None,
        None,
    ) else {
        return;
    };

    // The marker is intentionally cheap. It gives wxTreeCtrl an expansion
    // button without forcing us to ask whether the child itself has children.
    let _ = tree.append_item(&item, LAZY_PLACEHOLDER, None, None);
}

fn reset_tree(tree: TreeCtrl) {
    // Dependency nodes contain Rust custom data. Clear that store before
    // replacing the whole tree so repeated selections do not retain stale
    // lazy-node payloads.
    tree.cleanup_custom_data();
    tree.delete_all_items();
}

fn append_module_edges(
    tree: TreeCtrl,
    parent: &TreeItemId,
    project: &LoadedProject,
    module_name: &str,
) {
    if let Some(depends) = tree.append_item(parent, "DEPENDS ON", None, None) {
        let edges = project.index.module_dependencies(module_name);
        if edges.is_empty() {
            let _ = tree.append_item(&depends, "(none resolved)", None, None);
        } else {
            for edge in edges {
                let label = format!("{}  [{}]", edge.to_module, edge.import_name);
                let _ = tree.append_item(&depends, &label, None, None);
            }
        }
    }

    if let Some(used_by) = tree.append_item(parent, "USED BY", None, None) {
        let edges = project.index.module_dependents(module_name);
        if edges.is_empty() {
            let _ = tree.append_item(&used_by, "(none resolved)", None, None);
        } else {
            for edge in edges {
                let label = format!("{}  [{}]", edge.from_module, edge.import_name);
                let _ = tree.append_item(&used_by, &label, None, None);
            }
        }
    }
}

fn append_other_dependencies(
    tree: TreeCtrl,
    parent: &TreeItemId,
    project: &LoadedProject,
    module_name: &str,
    id: &SymbolId,
    kind: SymbolKind,
) {
    let Some(file) = project.file(module_name) else {
        return;
    };

    let mut groups: BTreeMap<&'static str, Vec<String>> = BTreeMap::new();
    for edge in file.document.dependencies_of(id) {
        if is_call_kind(edge.kind) {
            continue;
        }
        let target = match &edge.target {
            DependencyTarget::Symbol(target) => project
                .symbol(module_name, target)
                .map(format::dependency_signature)
                .unwrap_or_else(|| target.to_string()),
            DependencyTarget::Name(name) => name.clone(),
        };
        groups.entry(dependency_group(edge.kind)).or_default().push(target);
    }

    if !groups.is_empty() {
        if let Some(other) = tree.append_item(parent, "OTHER DEPENDENCIES", None, None) {
            for (group, mut entries) in groups {
                entries.sort();
                entries.dedup();
                if let Some(group_item) = tree.append_item(&other, group, None, None) {
                    for entry in entries {
                        let _ = tree.append_item(&group_item, &entry, None, None);
                    }
                }
            }
        }
    }

    if !is_callable(kind) {
        let users: Vec<_> = file
            .document
            .dependents_of(id)
            .into_iter()
            .filter(|edge| !is_call_kind(edge.kind))
            .collect();
        if !users.is_empty() {
            if let Some(used) = tree.append_item(parent, "USED / REFERENCED BY", None, None) {
                for edge in users {
                    let label = file
                        .document
                        .outline()
                        .find(&edge.from)
                        .map(format::dependency_signature)
                        .unwrap_or_else(|| edge.from.to_string());
                    let _ = tree.append_item(&used, &label, None, None);
                }
            }
        }
    }
}

fn function_location_label(project: &LoadedProject, location: &FunctionLocation) -> String {
    let signature = project
        .symbol(&location.module, &location.symbol)
        .map(format::dependency_signature)
        .unwrap_or_else(|| location.symbol.to_string());
    format!("{signature}  [{}]", location.module)
}

fn collect_callable<'a>(symbols: &'a [Symbol], out: &mut Vec<&'a Symbol>) {
    for symbol in symbols {
        if is_callable(symbol.kind) {
            out.push(symbol);
        }
        collect_callable(&symbol.children, out);
    }
}

fn dependency_group(kind: DependencyKind) -> &'static str {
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

fn is_call_kind(kind: DependencyKind) -> bool {
    matches!(
        kind,
        DependencyKind::Call | DependencyKind::MethodCall | DependencyKind::Construction
    )
}
