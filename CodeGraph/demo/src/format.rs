use crate::model::LoadedProject;
use codegraph::{
    CrossModuleDependencyEdge, DependencyEdge, DependencyKind, DependencyTarget, DispatchKind,
    Resolution, Symbol, SymbolDetails, SymbolId, SymbolKind, TypeInfo, TypeResolution,
};

pub fn project_details(project: &LoadedProject) -> String {
    let syntax_error_files = project
        .files
        .iter()
        .filter(|file| file.document.outline().has_syntax_errors)
        .count();
    let binary_files = project
        .files
        .iter()
        .filter(|file| file.document.binary().is_some())
        .count();
    let source_files = project.files.len().saturating_sub(binary_files);

    format!(
        "PROJECT\n\nPath: {}\nParsed modules: {}\nSource modules: {}\nBinary images: {}\nFiles using parser recovery: {}\n\nSelect a module or symbol in the tree to inspect it.",
        project.requested_path.display(),
        project.files.len(),
        source_files,
        binary_files,
        syntax_error_files,
    )
}

pub fn project_dependencies(project: &LoadedProject) -> String {
    let mut out = String::from("PROJECT DEPENDENCIES\n\nMODULES USED\n");

    if project.index.module_edges().is_empty() {
        out.push_str("  (none resolved)\n");
    } else {
        for edge in project.index.module_edges() {
            out.push_str(&format!(
                "  {}\n      uses {}  ({})\n",
                edge.from_module, edge.to_module, edge.import_name
            ));
        }
    }

    out.push_str("\nCROSS-MODULE CALLS\n");
    let calls: Vec<_> = project
        .index
        .cross_symbol_edges()
        .iter()
        .filter(|edge| is_call_kind(edge.kind))
        .collect();
    if calls.is_empty() {
        out.push_str("  (none resolved)\n");
    } else {
        for edge in calls {
            let from = project
                .symbol(&edge.from_module, &edge.from_symbol)
                .map(dependency_signature)
                .unwrap_or_else(|| edge.from_symbol.to_string());
            let to = project
                .symbol(&edge.to_module, &edge.to_symbol)
                .map(dependency_signature)
                .unwrap_or_else(|| edge.to_symbol.to_string());
            out.push_str(&format!(
                "  {from}\n      [{}] calls\n  {to}\n      [{}]\n\n",
                edge.from_module, edge.to_module
            ));
        }
    }

    out
}

pub fn module_details(project: &LoadedProject, module_name: &str) -> String {
    let Some(file) = project.file(module_name) else {
        return format!("Module no longer exists: {module_name}");
    };
    let outline = file.document.outline();

    if let Some(binary) = file.document.binary() {
        let metadata = binary.metadata();
        let mut out = format!(
            "BINARY MODULE\n\nName: {}\nFile: {}\nFormat: PE\nArchitecture: {}\nKind: {}\nImage base: 0x{:X}\nEntry point: 0x{:X}\nTop-level symbols: {}\n",
            file.module_name,
            file.path.display(),
            metadata.architecture.label(),
            if metadata.is_library { "DLL" } else { "EXE" },
            metadata.image_base,
            metadata.entry_point,
            outline.symbols.len(),
        );

        out.push_str("\nSECTIONS\n");
        for section in &metadata.sections {
            out.push_str(&format!(
                "  {:<10} VA 0x{:X}  size 0x{:X}  {}{}{}\n",
                section.name,
                section.virtual_address,
                section.virtual_size.max(section.file_size),
                if section.readable { "R" } else { "-" },
                if section.writable { "W" } else { "-" },
                if section.executable { "X" } else { "-" },
            ));
        }

        out.push_str("\nIMPORTED LIBRARIES\n");
        if metadata.imports.is_empty() {
            out.push_str("  (none)\n");
        } else {
            let mut libraries = std::collections::BTreeMap::<&str, usize>::new();
            for import in &metadata.imports {
                *libraries.entry(import.library.as_str()).or_default() += 1;
            }
            for (library, count) in libraries {
                out.push_str(&format!("  {library}  ({count} imports)\n"));
            }
        }

        out.push_str("\nEXPORTS\n");
        if metadata.exports.is_empty() {
            out.push_str("  (none)\n");
        } else {
            for export in &metadata.exports {
                out.push_str(&format!("  0x{:X}  {}\n", export.address, export.name));
            }
        }
        return out;
    }

    let mut out = format!(
        "MODULE\n\nName: {}\nFile: {}\nLanguage: {}\nSyntax recovery: {}\nTop-level symbols: {}\n",
        file.module_name,
        file.path.display(),
        outline.language,
        if outline.has_syntax_errors { "yes" } else { "no" },
        outline.symbols.len(),
    );

    out.push_str("\nIMPORTS / INCLUDES\n");
    if outline.imports.is_empty() {
        out.push_str("  (none)\n");
    } else {
        for import in &outline.imports {
            out.push_str(&format!("  {import}\n"));
        }
    }

    out.push_str("\nTOP-LEVEL DECLARATIONS\n");
    if outline.symbols.is_empty() {
        out.push_str("  (none)\n");
    } else {
        for symbol in &outline.symbols {
            out.push_str(&format!("  {}\n", tree_label(symbol)));
        }
    }

    out
}

pub fn module_dependencies(project: &LoadedProject, module_name: &str) -> String {
    let mut out = format!("MODULE DEPENDENCIES\n\n{module_name}\n");

    if let Some(binary) = project.file(module_name).and_then(|file| file.document.binary()) {
        out.push_str("\nIMPORTED LIBRARIES\n");
        let mut libraries = std::collections::BTreeMap::<&str, usize>::new();
        for import in &binary.metadata().imports {
            *libraries.entry(import.library.as_str()).or_default() += 1;
        }
        if libraries.is_empty() {
            out.push_str("  (none)\n");
        } else {
            for (library, count) in libraries {
                out.push_str(&format!("  {library}  ({count} imported symbols)\n"));
            }
        }
    }

    out.push_str("\nDEPENDS ON\n");

    let outgoing = project.index.module_dependencies(module_name);
    if outgoing.is_empty() {
        out.push_str("  (none resolved in loaded project)\n");
    } else {
        for edge in outgoing {
            out.push_str(&format!("  {}\n      import/include: {}\n", edge.to_module, edge.import_name));
        }
    }

    out.push_str("\nUSED BY\n");
    let incoming = project.index.module_dependents(module_name);
    if incoming.is_empty() {
        out.push_str("  (none resolved in loaded project)\n");
    } else {
        for edge in incoming {
            out.push_str(&format!("  {}\n      import/include: {}\n", edge.from_module, edge.import_name));
        }
    }

    out.push_str("\nCALLS INTO OTHER MODULES\n");
    let outgoing_calls: Vec<_> = project
        .index
        .cross_symbol_edges()
        .iter()
        .filter(|edge| edge.from_module == module_name && is_call_kind(edge.kind))
        .collect();
    if outgoing_calls.is_empty() {
        out.push_str("  (none resolved)\n");
    } else {
        for edge in outgoing_calls {
            let from = project
                .symbol(&edge.from_module, &edge.from_symbol)
                .map(dependency_signature)
                .unwrap_or_else(|| edge.from_symbol.to_string());
            let to = project
                .symbol(&edge.to_module, &edge.to_symbol)
                .map(dependency_signature)
                .unwrap_or_else(|| edge.to_symbol.to_string());
            out.push_str(&format!("  {from}\n      -> {to}\n         module: {}\n", edge.to_module));
        }
    }

    out.push_str("\nCALLED FROM OTHER MODULES\n");
    let incoming_calls: Vec<_> = project
        .index
        .cross_symbol_edges()
        .iter()
        .filter(|edge| edge.to_module == module_name && is_call_kind(edge.kind))
        .collect();
    if incoming_calls.is_empty() {
        out.push_str("  (none resolved)\n");
    } else {
        for edge in incoming_calls {
            let from = project
                .symbol(&edge.from_module, &edge.from_symbol)
                .map(dependency_signature)
                .unwrap_or_else(|| edge.from_symbol.to_string());
            let to = project
                .symbol(&edge.to_module, &edge.to_symbol)
                .map(dependency_signature)
                .unwrap_or_else(|| edge.to_symbol.to_string());
            out.push_str(&format!("  {from}\n      -> {to}\n         module: {}\n", edge.from_module));
        }
    }

    out
}

pub fn symbol_details(project: &LoadedProject, module_name: &str, id: &SymbolId) -> String {
    let Some(symbol) = project.symbol(module_name, id) else {
        return format!("Symbol no longer exists: {id}");
    };

    let mut out = format!(
        "{}\n\nName: {}\nKind: {}\nModule: {}\n",
        kind_label(symbol.kind).to_ascii_uppercase(),
        symbol.name,
        kind_label(symbol.kind),
        module_name,
    );
    if symbol.kind == SymbolKind::ImportedFunction {
        append_import_location(&mut out, project, module_name, symbol);
    } else if let Some(address) = symbol.address {
        out.push_str(&format!("Address: 0x{:X}\nRVA: 0x{:X}\n", address.virtual_address, address.rva));
        if let Some(offset) = address.file_offset {
            out.push_str(&format!("File offset: 0x{offset:X}\n"));
        }
    } else {
        out.push_str(&format!("Lines: {}-{}\n", symbol.span.start_line, symbol.span.end_line));
    }

    if !symbol.signature.trim().is_empty() {
        out.push_str("\nSIGNATURE / DECLARATION\n  ");
        out.push_str(symbol.signature.trim());
        out.push('\n');
    }

    match &symbol.details {
        SymbolDetails::Function(info) => {
            out.push_str("\nRETURN TYPE\n  ");
            if info.return_type.name.is_none()
                && matches!(
                    symbol.kind,
                    SymbolKind::Procedure | SymbolKind::Constructor | SymbolKind::Destructor
                )
            {
                out.push_str("(none)");
            } else {
                append_type(&mut out, &info.return_type);
            }
            out.push('\n');

            out.push_str("\nPARAMETERS\n");
            if info.parameters.is_empty() {
                if symbol.address.is_some() || symbol.kind == SymbolKind::ImportedFunction {
                    out.push_str("  (unknown - not recovered from binary)\n");
                } else {
                    out.push_str("  (none)\n");
                }
            } else {
                for parameter in &info.parameters {
                    out.push_str(&format!("  {}: ", parameter.name));
                    append_type(&mut out, &parameter.type_info);
                    out.push('\n');
                }
            }

            out.push_str("\nLOCAL VARIABLES\n");
            let locals: Vec<&Symbol> = symbol
                .children
                .iter()
                .filter(|child| child.kind == SymbolKind::LocalVariable)
                .collect();
            if locals.is_empty() {
                out.push_str("  (none)\n");
            } else {
                for local in locals {
                    out.push_str(&format!("  {}: ", local.name));
                    if let Some(type_info) = local.type_info() {
                        append_type(&mut out, type_info);
                    } else {
                        out.push_str("unknown");
                    }
                    out.push('\n');
                }
            }
        }
        SymbolDetails::Variable(info) => {
            out.push_str("\nTYPE\n  ");
            append_type(&mut out, &info.type_info);
            out.push('\n');
        }
        SymbolDetails::TypeAlias { target_type } => {
            out.push_str("\nALIASES TYPE\n  ");
            append_type(&mut out, target_type);
            out.push('\n');
        }
        SymbolDetails::None => {}
    }

    let non_locals: Vec<&Symbol> = symbol
        .children
        .iter()
        .filter(|child| child.kind != SymbolKind::LocalVariable)
        .collect();
    if !non_locals.is_empty() {
        out.push_str("\nMEMBERS / CONTAINED SYMBOLS\n");
        for child in non_locals {
            append_child(&mut out, child, 1);
        }
    }

    if let Some(binary) = project.file(module_name).and_then(|file| file.document.binary()) {
        if let Some(function) = binary.function(id) {
            out.push_str(&format!("\nBINARY ANALYSIS\n  Function size: {} bytes\n  Basic blocks: {}\n", function.size, function.basic_blocks.len()));
            out.push_str("\nDISASSEMBLY\n");
            for instruction in function.instructions.iter().take(250) {
                let bytes = instruction
                    .bytes
                    .iter()
                    .map(|byte| format!("{byte:02X}"))
                    .collect::<Vec<_>>()
                    .join(" ");
                out.push_str(&format!("  {:016X}  {:<24} {}\n", instruction.address, bytes, instruction.text));
            }
            if function.instructions.len() > 250 {
                out.push_str(&format!("  ... {} more instructions (not shown)\n", function.instructions.len() - 250));
            }
        }
    }

    out
}

pub fn symbol_dependencies(project: &LoadedProject, module_name: &str, id: &SymbolId) -> String {
    let Some(file) = project.file(module_name) else {
        return format!("Module no longer exists: {module_name}");
    };
    let Some(selected) = project.symbol(module_name, id) else {
        return format!("Symbol no longer exists: {id}");
    };

    let mut out = format!("DEPENDENCIES\n\n{}\n\n", dependency_signature(selected));

    // Calls are the most useful dependency view while reading a routine, so
    // keep them separate from reads/type references and show real signatures.
    out.push_str("CALLS\n");
    let same_calls = file.document.calls_of(id);
    let cross_calls = project.index.cross_calls_of(module_name, id);
    let mut shown_calls = 0usize;

    for edge in same_calls {
        if edge.target.symbol().is_none() && cross_edge_resolves(edge, &cross_calls) {
            continue;
        }
        append_same_module_call(&mut out, project, module_name, edge);
        shown_calls += 1;
    }
    for edge in cross_calls {
        append_cross_call(&mut out, project, edge, true);
        shown_calls += 1;
    }
    if shown_calls == 0 {
        out.push_str("  (none)\n");
    }

    out.push_str("\nCALLED BY\n");
    let same_callers = file.document.callers_of(id);
    let cross_callers = project.index.cross_callers_of(module_name, id);
    let mut shown_callers = 0usize;
    for edge in same_callers {
        if let Some(caller) = file.document.outline().find(&edge.from) {
            out.push_str(&format!("  {}\n      module: {}", dependency_signature(caller), module_name));
            append_edge_note(&mut out, edge.dispatch, edge.resolution, edge.occurrences);
            out.push('\n');
            shown_callers += 1;
        }
    }
    for edge in cross_callers {
        append_cross_call(&mut out, project, edge, false);
        shown_callers += 1;
    }
    if shown_callers == 0 {
        out.push_str("  (none)\n");
    }

    let outgoing_other: Vec<_> = file
        .document
        .dependencies_of(id)
        .into_iter()
        .filter(|edge| !is_call_kind(edge.kind))
        .collect();
    if !outgoing_other.is_empty() {
        out.push_str("\nOTHER DEPENDENCIES\n");
        for edge in outgoing_other {
            let target = dependency_target_label(project, module_name, edge);
            out.push_str(&format!(
                "  {:<15} {}\n",
                dependency_kind_label(edge.kind),
                target
            ));
        }
    }

    // For variables/types, callers are not the useful reverse relationship.
    // Show which symbols read/write/reference the selected item instead.
    if !is_callable(selected.kind) {
        let users: Vec<_> = file
            .document
            .dependents_of(id)
            .into_iter()
            .filter(|edge| !is_call_kind(edge.kind))
            .collect();
        if !users.is_empty() {
            out.push_str("\nUSED / REFERENCED BY\n");
            for edge in users {
                let source = file
                    .document
                    .outline()
                    .find(&edge.from)
                    .map(dependency_signature)
                    .unwrap_or_else(|| edge.from.to_string());
                out.push_str(&format!("  {:<15} {}\n", dependency_kind_label(edge.kind), source));
            }
        }
    }

    out
}

pub fn tree_label(symbol: &Symbol) -> String {
    let address = symbol
        .address
        .map(|address| format!("{:X}  ", address.virtual_address))
        .unwrap_or_default();
    if is_callable(symbol.kind) {
        return format!("{address}{}  {}", kind_label(symbol.kind), display_signature(symbol));
    }
    if let Some(type_info) = symbol.type_info() {
        return format!(
            "{address}{}  {}: {}",
            kind_label(symbol.kind),
            symbol.name,
            type_info.display_name()
        );
    }
    if symbol.kind == SymbolKind::TypeAlias {
        if let SymbolDetails::TypeAlias { target_type } = &symbol.details {
            return format!("{address}{}  {} = {}", kind_label(symbol.kind), symbol.name, target_type.display_name());
        }
    }
    format!("{address}{}  {}", kind_label(symbol.kind), symbol.name)
}


fn append_import_location(
    out: &mut String,
    project: &LoadedProject,
    module_name: &str,
    symbol: &Symbol,
) {
    let Some(binary) = project
        .file(module_name)
        .and_then(|file| file.document.binary())
    else {
        out.push_str("Imported symbol metadata is unavailable.\n");
        return;
    };

    let Some(import) = binary.metadata().imports.iter().find(|import| {
        format!("{}!{}", import.library, import.name).eq_ignore_ascii_case(&symbol.name)
    }) else {
        out.push_str("Imported symbol metadata is unavailable.\n");
        return;
    };

    out.push_str(&format!(
        "Library: {}\nImported symbol: {}\nOrdinal/hint: {}\nIAT address: 0x{:X}\nIAT RVA: 0x{:X}\n",
        import.library, import.name, import.ordinal, import.iat_address, import.iat_rva
    ));
    if let Some(offset) = import.file_offset {
        out.push_str(&format!("Import-table file offset: 0x{offset:X}\n"));
    }
}

fn append_same_module_call(
    out: &mut String,
    project: &LoadedProject,
    module_name: &str,
    edge: &DependencyEdge,
) {
    match &edge.target {
        DependencyTarget::Symbol(target_id) => {
            let label = project
                .symbol(module_name, target_id)
                .map(dependency_signature)
                .unwrap_or_else(|| target_id.to_string());
            out.push_str(&format!("  {label}\n      module: {module_name}"));
            append_edge_note(out, edge.dispatch, edge.resolution, edge.occurrences);
            out.push('\n');
        }
        DependencyTarget::Name(name) => {
            // PE imports are represented as named targets so ProjectIndex can
            // still resolve them to an explicitly loaded DLL. Inside the
            // current image, however, they also have a first-class import
            // symbol. Prefer that readable signature over a duplicate
            // "possible targets" block.
            if edge.candidates.len() == 1 {
                if let Some(candidate) = project.symbol(module_name, &edge.candidates[0]) {
                    if candidate.kind == SymbolKind::ImportedFunction {
                        out.push_str(&format!("  {}\n      imported API", display_signature(candidate)));
                        append_edge_note(out, edge.dispatch, edge.resolution, edge.occurrences);
                        out.push('\n');
                        return;
                    }
                }
            }

            out.push_str(&format!("  {name}(...)"));
            append_edge_note(out, edge.dispatch, edge.resolution, edge.occurrences);
            out.push('\n');
            if !edge.candidates.is_empty() {
                out.push_str("      possible targets:\n");
                for candidate in &edge.candidates {
                    let label = project
                        .symbol(module_name, candidate)
                        .map(dependency_signature)
                        .unwrap_or_else(|| candidate.to_string());
                    out.push_str(&format!("        {label}\n"));
                }
            }
        }
    }
}

fn append_cross_call(
    out: &mut String,
    project: &LoadedProject,
    edge: &CrossModuleDependencyEdge,
    outgoing: bool,
) {
    let (module, symbol_id) = if outgoing {
        (&edge.to_module, &edge.to_symbol)
    } else {
        (&edge.from_module, &edge.from_symbol)
    };
    let label = project
        .symbol(module, symbol_id)
        .map(dependency_signature)
        .unwrap_or_else(|| symbol_id.to_string());
    out.push_str(&format!("  {label}\n      module: {module}"));
    append_edge_note(out, edge.dispatch, edge.resolution, 1);
    out.push('\n');
}

fn append_edge_note(
    out: &mut String,
    dispatch: DispatchKind,
    resolution: Resolution,
    occurrences: usize,
) {
    if dispatch != DispatchKind::Direct || resolution != Resolution::Exact || occurrences > 1 {
        out.push_str("  [");
        let mut parts = Vec::new();
        if dispatch != DispatchKind::Direct {
            parts.push(dispatch_label(dispatch).to_owned());
        }
        if resolution != Resolution::Exact {
            parts.push(resolution_label(resolution).to_owned());
        }
        if occurrences > 1 {
            parts.push(format!("{occurrences} calls"));
        }
        out.push_str(&parts.join(", "));
        out.push(']');
    }
}

fn cross_edge_resolves(edge: &DependencyEdge, cross: &[&CrossModuleDependencyEdge]) -> bool {
    let DependencyTarget::Name(name) = &edge.target else {
        return false;
    };
    let wanted = simple_name(name);
    cross.iter().any(|cross_edge| simple_name(cross_edge.to_symbol.as_str()) == wanted)
}

fn dependency_target_label(
    project: &LoadedProject,
    module_name: &str,
    edge: &DependencyEdge,
) -> String {
    match &edge.target {
        DependencyTarget::Symbol(id) => project
            .symbol(module_name, id)
            .map(dependency_signature)
            .unwrap_or_else(|| id.to_string()),
        DependencyTarget::Name(name) => name.clone(),
    }
}

pub fn dependency_signature(symbol: &Symbol) -> String {
    let signature = display_signature(symbol);
    match symbol.address {
        Some(address) => format!("0x{:X}  {signature}", address.virtual_address),
        None => signature,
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

fn append_child(out: &mut String, symbol: &Symbol, depth: usize) {
    out.push_str(&format!("{}{}\n", "  ".repeat(depth), tree_label(symbol)));
    for child in &symbol.children {
        append_child(out, child, depth + 1);
    }
}

fn append_type(out: &mut String, type_info: &TypeInfo) {
    out.push_str(type_info.display_name());
    if type_info.resolution != TypeResolution::Declared && type_info.resolution != TypeResolution::Unknown {
        out.push_str(&format!("  [{}]", type_resolution_label(type_info.resolution)));
    } else if type_info.resolution == TypeResolution::Unknown {
        out.push_str("  [unknown]");
    }
}

fn simple_name(value: &str) -> &str {
    value
        .rsplit('/')
        .next()
        .unwrap_or(value)
        .split_once(':')
        .map(|(_, name)| name)
        .unwrap_or(value)
        .rsplit("::")
        .next()
        .unwrap_or(value)
        .rsplit('.')
        .next()
        .unwrap_or(value)
        .rsplit('!')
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

fn is_call_kind(kind: DependencyKind) -> bool {
    matches!(
        kind,
        DependencyKind::Call | DependencyKind::MethodCall | DependencyKind::Construction
    )
}

pub fn kind_label(kind: SymbolKind) -> &'static str {
    match kind {
        SymbolKind::GlobalVariable => "global",
        SymbolKind::LocalVariable => "local",
        SymbolKind::Constant => "constant",
        SymbolKind::Function => "function",
        SymbolKind::ImportedFunction => "imported function",
        SymbolKind::Method => "method",
        SymbolKind::Procedure => "procedure",
        SymbolKind::Constructor => "constructor",
        SymbolKind::Destructor => "destructor",
        SymbolKind::Class => "class",
        SymbolKind::Struct => "struct",
        SymbolKind::Enum => "enum",
        SymbolKind::Trait => "trait",
        SymbolKind::Interface => "interface",
        SymbolKind::Impl => "impl",
        SymbolKind::Namespace => "namespace",
        SymbolKind::Module => "module",
        SymbolKind::TypeAlias => "typedef/type",
        SymbolKind::Field => "field",
        SymbolKind::Property => "property",
    }
}

fn dependency_kind_label(kind: DependencyKind) -> &'static str {
    match kind {
        DependencyKind::Call => "calls",
        DependencyKind::MethodCall => "method call",
        DependencyKind::Read => "reads",
        DependencyKind::Write => "writes",
        DependencyKind::ReadWrite => "reads/writes",
        DependencyKind::TypeReference => "uses type",
        DependencyKind::Import => "imports",
        DependencyKind::Inheritance => "inherits",
        DependencyKind::TraitBound => "trait bound",
        DependencyKind::Implementation => "implements",
        DependencyKind::Construction => "constructs",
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

fn type_resolution_label(resolution: TypeResolution) -> &'static str {
    match resolution {
        TypeResolution::Declared => "declared",
        TypeResolution::Inferred => "inferred",
        TypeResolution::Semantic => "semantic",
        TypeResolution::Runtime => "runtime",
        TypeResolution::Unknown => "unknown",
    }
}
