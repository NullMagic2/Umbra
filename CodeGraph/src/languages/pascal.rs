use super::common::{
    assignment_like_signature, compact_import, compact_node, make_symbol, parse_tree,
    pascal_declared_type, pascal_function_info, simple_declared_type_after_colon, text,
};
use crate::{DependencyKind, DispatchKind, LanguageId, LanguageParser, ModuleOutline, Resolution, Result, Symbol, SymbolKind, SymbolReference, TypeInfo};
use tree_sitter::Node;

/// Structural parser for Pascal, Delphi, and Free Pascal source files.
#[derive(Debug, Default, Clone, Copy)]
pub struct PascalParser;

impl LanguageParser for PascalParser {
    fn language(&self) -> LanguageId {
        LanguageId::Pascal
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["pas", "pp", "p", "dpr", "lpr"]
    }

    fn parse(&self, source: &str) -> Result<ModuleOutline> {
        let language = tree_sitter_pascal::LANGUAGE.into();
        let tree = parse_tree(source, language, "Pascal")?;
        let root = tree.root_node();

        let mut outline = ModuleOutline::new(LanguageId::Pascal);
        outline.has_syntax_errors = root.has_error();
        collect_declarations(
            root,
            source,
            &mut outline.imports,
            &mut outline.symbols,
            Scope::Module,
        );
        Ok(outline)
    }
}

#[derive(Clone, Copy)]
enum Scope {
    Module,
    Type,
    Routine,
}

fn collect_declarations(
    node: Node<'_>,
    source: &str,
    imports: &mut Vec<String>,
    symbols: &mut Vec<Symbol>,
    scope: Scope,
) {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        match child.kind() {
            "declUses" if matches!(scope, Scope::Module) => {
                imports.push(compact_import(child, source));
            }
            "defProc" => symbols.push(parse_definition(child, source)),
            "declProc" => symbols.push(parse_routine_declaration(child, source, scope)),
            "declVar" => symbols.extend(parse_variables(child, source, scope)),
            "declConst" if !matches!(scope, Scope::Routine) => {
                symbols.push(parse_constant(child, source, scope));
            }
            "declType" if !matches!(scope, Scope::Routine) => {
                symbols.push(parse_type(child, source));
            }
            "declField" if matches!(scope, Scope::Type) => {
                symbols.extend(parse_fields(child, source));
            }
            "declProp" if matches!(scope, Scope::Type) => {
                symbols.push(parse_property(child, source));
            }
            // These nodes are declaration containers. Recursing only through
            // this whitelist prevents local statement expressions from being
            // mistaken for module globals.
            "root"
            | "program"
            | "library"
            | "unit"
            | "interface"
            | "implementation"
            | "declVars"
            | "declConsts"
            | "declTypes"
            | "declSection" => {
                collect_declarations(child, source, imports, symbols, scope);
            }
            _ => {}
        }
    }
}

fn parse_definition(node: Node<'_>, source: &str) -> Symbol {
    let header = node.child_by_field_name("header");
    let name = header
        .and_then(|header| first_field_text(header, "name", source))
        .unwrap_or_else(|| "<routine>".to_owned());
    let body = node.child_by_field_name("body");
    let signature = header
        .map(|header| compact_node(header, source))
        .unwrap_or_else(|| compact_node(node, source));
    let kind = pascal_callable_kind(&signature, &name, Scope::Module);

    let mut children = Vec::new();
    let mut ignored_imports = Vec::new();
    if let Some(local) = node.child_by_field_name("local") {
        collect_declarations(
            local,
            source,
            &mut ignored_imports,
            &mut children,
            Scope::Routine,
        );
    }

    let info = pascal_function_info(&signature, kind);
    make_symbol(node, name, kind, signature, body, children)
        .with_function_info(info)
}

fn parse_routine_declaration(node: Node<'_>, source: &str, scope: Scope) -> Symbol {
    let name = first_field_text(node, "name", source).unwrap_or_else(|| "<routine>".to_owned());
    let signature = compact_node(node, source);
    let kind = pascal_callable_kind(&signature, &name, scope);

    let info = pascal_function_info(&signature, kind);
    make_symbol(node, name, kind, signature, None, Vec::new())
        .with_function_info(info)
}

fn parse_variables(node: Node<'_>, source: &str, scope: Scope) -> Vec<Symbol> {
    let names = field_texts(node, "name", source);
    let names = if names.is_empty() { vec!["<variable>".to_owned()] } else { names };
    let kind = match scope {
        Scope::Type => SymbolKind::Field,
        Scope::Routine => SymbolKind::LocalVariable,
        Scope::Module => SymbolKind::GlobalVariable,
    };
    let type_info = pascal_declared_type(node, source);

    names
        .into_iter()
        .map(|name| {
            make_symbol(
                node,
                name.clone(),
                kind,
                format!("{name}: {}", type_info.display_name()),
                None,
                Vec::new(),
            )
            .with_variable_type(type_info.clone())
        })
        .collect()
}

fn parse_constant(node: Node<'_>, source: &str, scope: Scope) -> Symbol {
    let name = first_field_text(node, "name", source).unwrap_or_else(|| "<constant>".to_owned());
    let kind = if matches!(scope, Scope::Type) {
        SymbolKind::Field
    } else {
        SymbolKind::Constant
    };

    let type_info = pascal_declared_type(node, source);
    let signature = assignment_like_signature(
        node,
        node.child_by_field_name("defaultValue"),
        source,
    );
    make_symbol(node, name, kind, signature, None, Vec::new())
        .with_variable_type(type_info)
}

fn parse_type(node: Node<'_>, source: &str) -> Symbol {
    let name = first_field_text(node, "name", source).unwrap_or_else(|| "<type>".to_owned());
    let type_node = node.child_by_field_name("type");
    let (kind, body_node) = if let Some(type_node) = type_node {
        if let Some(body) = find_descendant(type_node, "declClass") {
            let header = compact_node(body, source).to_ascii_lowercase();
            let kind = if header.starts_with("record") || header.starts_with("packed record") {
                SymbolKind::Struct
            } else {
                SymbolKind::Class
            };
            (kind, Some(body))
        } else if let Some(body) = find_descendant(type_node, "declIntf") {
            (SymbolKind::Interface, Some(body))
        } else if let Some(body) = find_descendant(type_node, "declEnum") {
            (SymbolKind::Enum, Some(body))
        } else {
            (SymbolKind::TypeAlias, None)
        }
    } else {
        (SymbolKind::TypeAlias, None)
    };

    let mut children = Vec::new();
    if let Some(body_node) = body_node {
        collect_type_members(body_node, source, &mut children);
    }

    let signature = match kind {
        SymbolKind::Class => format!("{name} = class"),
        SymbolKind::Struct => format!("{name} = record"),
        SymbolKind::Interface => format!("{name} = interface"),
        SymbolKind::Enum => format!("{name} = (…)"),
        _ => compact_node(node, source),
    };

    let mut symbol = make_symbol(node, name.clone(), kind, signature.clone(), body_node, children);
    if kind == SymbolKind::TypeAlias {
        let target = signature
            .split_once('=')
            .map(|(_, rhs)| rhs.trim().trim_end_matches(';'))
            .unwrap_or("");
        let type_info = if target.is_empty() { TypeInfo::unknown() } else { TypeInfo::declared(target) };
        symbol = symbol.with_type_alias_target(type_info);
    }
    if let Some(body_node) = body_node {
        add_pascal_ancestry(&mut symbol, body_node, source);
    }
    symbol
}

fn collect_type_members(node: Node<'_>, source: &str, symbols: &mut Vec<Symbol>) {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        match child.kind() {
            "declProc" => symbols.push(parse_routine_declaration(child, source, Scope::Type)),
            "declField" => symbols.extend(parse_fields(child, source)),
            "declProp" => symbols.push(parse_property(child, source)),
            "declVar" => symbols.extend(parse_variables(child, source, Scope::Type)),
            "declConst" => symbols.push(parse_constant(child, source, Scope::Type)),
            "declSection" | "declVars" | "declConsts" | "declTypes" => {
                collect_type_members(child, source, symbols);
            }
            "declType" => symbols.push(parse_type(child, source)),
            _ => {}
        }
    }
}

fn parse_fields(node: Node<'_>, source: &str) -> Vec<Symbol> {
    let names = field_texts(node, "name", source);
    let names = if names.is_empty() { vec!["<field>".to_owned()] } else { names };
    let type_info = pascal_declared_type(node, source);

    names
        .into_iter()
        .map(|name| {
            make_symbol(
                node,
                name.clone(),
                SymbolKind::Field,
                format!("{name}: {}", type_info.display_name()),
                None,
                Vec::new(),
            )
            .with_variable_type(type_info.clone())
        })
        .collect()
}

fn parse_property(node: Node<'_>, source: &str) -> Symbol {
    let name = first_field_text(node, "name", source).unwrap_or_else(|| "<property>".to_owned());
    let type_info = simple_declared_type_after_colon(text(node, source));
    make_symbol(
        node,
        name.clone(),
        SymbolKind::Property,
        compact_node(node, source),
        None,
        Vec::new(),
    )
    .with_variable_type(type_info)
}

fn pascal_callable_kind(signature: &str, name: &str, scope: Scope) -> SymbolKind {
    let lower = signature.to_ascii_lowercase();
    if lower.contains("constructor ") {
        return SymbolKind::Constructor;
    }
    if lower.contains("destructor ") {
        return SymbolKind::Destructor;
    }
    if matches!(scope, Scope::Type) || name.contains('.') {
        return SymbolKind::Method;
    }
    if lower.contains("procedure ") {
        SymbolKind::Procedure
    } else {
        SymbolKind::Function
    }
}

fn first_field_text(node: Node<'_>, field: &str, source: &str) -> Option<String> {
    field_texts(node, field, source).into_iter().next()
}

fn field_texts(node: Node<'_>, field: &str, source: &str) -> Vec<String> {
    let mut cursor = node.walk();
    let values = node
        .children_by_field_name(field, &mut cursor)
        .map(|child| text(child, source).trim().to_owned())
        .collect();
    values
}


fn find_descendant<'tree>(node: Node<'tree>, kind: &str) -> Option<Node<'tree>> {
    if node.kind() == kind {
        return Some(node);
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if let Some(found) = find_descendant(child, kind) {
            return Some(found);
        }
    }
    None
}


fn add_pascal_ancestry(symbol: &mut Symbol, type_body: Node<'_>, source: &str) {
    let header = text(type_body, source);
    let lower = header.to_ascii_lowercase();
    let keyword = if lower.starts_with("class") {
        "class"
    } else if lower.starts_with("interface") {
        "interface"
    } else {
        return;
    };

    let rest = &header[keyword.len()..];
    let Some(open) = rest.find('(') else {
        return;
    };
    let Some(close_rel) = rest[open + 1..].find(')') else {
        return;
    };
    let close = open + 1 + close_rel;
    for base in rest[open + 1..close].split(',') {
        let name = base.trim();
        if name.is_empty() {
            continue;
        }
        symbol.references.push(
            SymbolReference::new(name, DependencyKind::Inheritance, symbol.span)
                .with_dispatch(DispatchKind::Direct)
                .with_resolution(Resolution::Unresolved)
                .from_parser(),
        );
    }
}
