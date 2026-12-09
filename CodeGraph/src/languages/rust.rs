use super::common::{
    assignment_like_signature, compact_import, compact_node, make_symbol, parse_tree,
    rust_declared_or_inferred_type, rust_field_type, rust_function_info, signature_before, text,
};
use crate::{DependencyKind, DispatchKind, LanguageId, LanguageParser, ModuleOutline, Resolution, Result, Symbol, SymbolKind, SymbolReference, TypeInfo};
use tree_sitter::Node;

/// Structural parser for Rust source files.
#[derive(Debug, Default, Clone, Copy)]
pub struct RustParser;

impl LanguageParser for RustParser {
    fn language(&self) -> LanguageId {
        LanguageId::Rust
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["rs"]
    }

    fn parse(&self, source: &str) -> Result<ModuleOutline> {
        let language = tree_sitter_rust::LANGUAGE.into();
        let tree = parse_tree(source, language, "Rust")?;
        let root = tree.root_node();

        let mut outline = ModuleOutline::new(LanguageId::Rust);
        outline.has_syntax_errors = root.has_error();
        parse_scope(root, source, &mut outline.imports, &mut outline.symbols, Scope::Module);
        Ok(outline)
    }
}

#[derive(Clone, Copy)]
enum Scope {
    Module,
    Impl,
    Trait,
}

fn parse_scope(
    node: Node<'_>,
    source: &str,
    imports: &mut Vec<String>,
    symbols: &mut Vec<Symbol>,
    scope: Scope,
) {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        match child.kind() {
            "use_declaration" if matches!(scope, Scope::Module) => {
                imports.push(compact_import(child, source));
            }
            "function_item" => symbols.push(parse_function(child, source, scope)),
            "function_signature_item" => symbols.push(parse_function_signature(child, source, scope)),
            "struct_item" => symbols.push(parse_named_type(child, source, SymbolKind::Struct)),
            "enum_item" => symbols.push(parse_named_type(child, source, SymbolKind::Enum)),
            "trait_item" => symbols.push(parse_trait(child, source)),
            "impl_item" => symbols.push(parse_impl(child, source)),
            "type_item" => symbols.push(parse_named_type(child, source, SymbolKind::TypeAlias)),
            "const_item" => symbols.push(parse_value(child, source, SymbolKind::Constant)),
            "static_item" => symbols.push(parse_value(child, source, SymbolKind::GlobalVariable)),
            "mod_item" => {
                if matches!(scope, Scope::Module) && child.child_by_field_name("body").is_none() {
                    imports.push(compact_import(child, source));
                }
                symbols.push(parse_module(child, source));
            }
            _ => {}
        }
    }
}

fn parse_function(node: Node<'_>, source: &str, scope: Scope) -> Symbol {
    let name = node
        .child_by_field_name("name")
        .map(|node| text(node, source).to_owned())
        .unwrap_or_else(|| "<anonymous>".to_owned());
    let body = node.child_by_field_name("body");
    let signature = body
        .map(|body| signature_before(node, body, source))
        .unwrap_or_else(|| compact_node(node, source));
    let kind = if matches!(scope, Scope::Impl | Scope::Trait) {
        SymbolKind::Method
    } else {
        SymbolKind::Function
    };

    let children = body
        .map(|body| parse_local_variables(body, source))
        .unwrap_or_default();
    let info = rust_function_info(&signature);
    let mut symbol = make_symbol(node, name, kind, signature, body, children)
        .with_function_info(info);
    add_rust_trait_bounds(&mut symbol);
    symbol
}


fn parse_local_variables(node: Node<'_>, source: &str) -> Vec<Symbol> {
    let mut locals = Vec::new();
    collect_local_variables(node, source, &mut locals);
    locals
}

fn collect_local_variables(node: Node<'_>, source: &str, locals: &mut Vec<Symbol>) {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if child.kind() == "let_declaration" {
            let pattern = child
                .child_by_field_name("pattern")
                .or_else(|| child.named_child(0));
            if let Some(pattern) = pattern {
                let raw_name = text(pattern, source).trim();
                let name = raw_name
                    .trim_start_matches("mut ")
                    .trim_start_matches("ref ")
                    .trim()
                    .to_owned();
                if !name.is_empty() && name.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_') {
                    let type_info = rust_declared_or_inferred_type(child, source);
                    let mut signature = format!("let {name}: {}", type_info.display_name());
                    if child.child_by_field_name("value").is_some() {
                        signature.push_str(" = …");
                    }
                    locals.push(
                        make_symbol(
                            child,
                            name,
                            SymbolKind::LocalVariable,
                            signature,
                            None,
                            Vec::new(),
                        )
                        .with_variable_type(type_info),
                    );
                }
            }
            continue;
        }

        // A closure or nested item owns its own local scope.
        if !matches!(child.kind(), "closure_expression" | "function_item") {
            collect_local_variables(child, source, locals);
        }
    }
}

fn parse_function_signature(node: Node<'_>, source: &str, scope: Scope) -> Symbol {
    let name = node
        .child_by_field_name("name")
        .map(|node| text(node, source).to_owned())
        .unwrap_or_else(|| "<anonymous>".to_owned());
    let kind = if matches!(scope, Scope::Trait | Scope::Impl) {
        SymbolKind::Method
    } else {
        SymbolKind::Function
    };

    let signature = compact_node(node, source);
    let info = rust_function_info(&signature);
    let mut symbol = make_symbol(
        node,
        name,
        kind,
        signature,
        None,
        Vec::new(),
    )
    .with_function_info(info);
    add_rust_trait_bounds(&mut symbol);
    symbol
}

fn parse_named_type(node: Node<'_>, source: &str, kind: SymbolKind) -> Symbol {
    let name = node
        .child_by_field_name("name")
        .map(|node| text(node, source).to_owned())
        .unwrap_or_else(|| "<anonymous>".to_owned());
    let body = node.child_by_field_name("body");
    let signature = body
        .map(|body| signature_before(node, body, source))
        .unwrap_or_else(|| compact_node(node, source));
    let children = body
        .map(|body| parse_fields(body, source))
        .unwrap_or_default();

    let symbol = make_symbol(node, name.clone(), kind, signature.clone(), body, children);
    if kind == SymbolKind::TypeAlias {
        let target = signature
            .split_once('=')
            .map(|(_, rhs)| rhs.trim().trim_end_matches(';'))
            .unwrap_or("");
        let target_info = if target.is_empty() { TypeInfo::unknown() } else { TypeInfo::declared(target) };
        symbol.with_type_alias_target(target_info)
    } else {
        symbol
    }
}

fn parse_fields(body: Node<'_>, source: &str) -> Vec<Symbol> {
    let mut fields = Vec::new();
    let mut cursor = body.walk();
    for child in body.named_children(&mut cursor) {
        if child.kind() != "field_declaration" {
            continue;
        }

        let name = child
            .child_by_field_name("name")
            .map(|name| text(name, source).to_owned())
            .unwrap_or_else(|| "<field>".to_owned());
        let type_info = rust_field_type(child, source);
        fields.push(
            make_symbol(
                child,
                name.clone(),
                SymbolKind::Field,
                format!("{name}: {}", type_info.display_name()),
                None,
                Vec::new(),
            )
            .with_variable_type(type_info),
        );
    }
    fields
}

fn parse_trait(node: Node<'_>, source: &str) -> Symbol {
    let name = node
        .child_by_field_name("name")
        .map(|node| text(node, source).to_owned())
        .unwrap_or_else(|| "<trait>".to_owned());
    let body = node.child_by_field_name("body");
    let mut children = Vec::new();
    let mut ignored_imports = Vec::new();
    if let Some(body) = body {
        parse_scope(body, source, &mut ignored_imports, &mut children, Scope::Trait);
    }
    let signature = body
        .map(|body| signature_before(node, body, source))
        .unwrap_or_else(|| compact_node(node, source));

    let mut symbol = make_symbol(node, name, SymbolKind::Trait, signature, body, children);
    add_rust_supertraits(&mut symbol);
    add_rust_trait_bounds(&mut symbol);
    symbol
}

fn parse_impl(node: Node<'_>, source: &str) -> Symbol {
    let body = node.child_by_field_name("body");
    let signature = body
        .map(|body| signature_before(node, body, source))
        .unwrap_or_else(|| compact_node(node, source));
    let name = signature.trim_end_matches('{').trim().to_owned();

    let mut children = Vec::new();
    let mut ignored_imports = Vec::new();
    if let Some(body) = body {
        parse_scope(body, source, &mut ignored_imports, &mut children, Scope::Impl);
    }

    let mut symbol = make_symbol(node, name, SymbolKind::Impl, signature, body, children);
    add_rust_impl_relationships(&mut symbol);
    add_rust_trait_bounds(&mut symbol);
    symbol
}

fn parse_module(node: Node<'_>, source: &str) -> Symbol {
    let name = node
        .child_by_field_name("name")
        .map(|node| text(node, source).to_owned())
        .unwrap_or_else(|| "<module>".to_owned());
    let body = node.child_by_field_name("body");
    let mut children = Vec::new();
    let mut ignored_imports = Vec::new();
    if let Some(body) = body {
        parse_scope(body, source, &mut ignored_imports, &mut children, Scope::Module);
    }
    let signature = body
        .map(|body| signature_before(node, body, source))
        .unwrap_or_else(|| compact_node(node, source));

    make_symbol(node, name, SymbolKind::Module, signature, body, children)
}

fn parse_value(node: Node<'_>, source: &str, kind: SymbolKind) -> Symbol {
    let name = node
        .child_by_field_name("name")
        .map(|node| text(node, source).to_owned())
        .unwrap_or_else(|| "<value>".to_owned());
    let value = node.child_by_field_name("value");
    let type_info = rust_field_type(node, source);
    let signature = if type_info.name.is_some() {
        format!("{} {name}: {} = …", if kind == SymbolKind::Constant { "const" } else { "static" }, type_info.display_name())
    } else {
        assignment_like_signature(node, value, source)
    };

    make_symbol(node, name, kind, signature, None, Vec::new())
        .with_variable_type(type_info)
}


fn add_rust_supertraits(symbol: &mut Symbol) {
    let signature = symbol.signature.clone();
    let header = signature.trim_end_matches('{').trim();
    let Some(colon) = header.find(':') else {
        return;
    };
    let tail = header[colon + 1..].split(" where ").next().unwrap_or("");
    for bound in tail.split('+') {
        push_rust_trait_reference(symbol, bound, DependencyKind::TraitBound);
    }
}

fn add_rust_impl_relationships(symbol: &mut Symbol) {
    let signature = symbol.signature.clone();
    let header = signature.trim_end_matches('{').trim();
    let mut rest = header.strip_prefix("impl").unwrap_or(header).trim();
    if rest.starts_with('<') {
        if let Some(end) = matching_angle_end(rest) {
            rest = rest[end + 1..].trim();
        }
    }
    rest = rest.split(" where ").next().unwrap_or(rest).trim();

    if let Some((trait_part, type_part)) = rest.split_once(" for ") {
        push_rust_trait_reference(symbol, trait_part, DependencyKind::Implementation);
        push_rust_type_reference(symbol, type_part, DependencyKind::TypeReference);
    } else {
        push_rust_type_reference(symbol, rest, DependencyKind::TypeReference);
    }
}

fn add_rust_trait_bounds(symbol: &mut Symbol) {
    let signature = symbol.signature.clone();
    if let Some(open) = signature.find('<') {
        if let Some(end_rel) = matching_angle_end(&signature[open..]) {
            let end = open + end_rel;
            for parameter in signature[open + 1..end].split(',') {
                if let Some((_, bounds)) = parameter.split_once(':') {
                    for bound in bounds.split('+') {
                        push_rust_trait_reference(symbol, bound, DependencyKind::TraitBound);
                    }
                }
            }
        }
    }

    if let Some((_, where_clause)) = signature.split_once(" where ") {
        for clause in where_clause.trim_end_matches('{').split(',') {
            if let Some((_, bounds)) = clause.split_once(':') {
                for bound in bounds.split('+') {
                    push_rust_trait_reference(symbol, bound, DependencyKind::TraitBound);
                }
            }
        }
    }
}

fn push_rust_trait_reference(symbol: &mut Symbol, raw: &str, kind: DependencyKind) {
    let name = clean_rust_type(raw);
    if name.is_empty() || matches!(name.as_str(), "Sized" | "Send" | "Sync" | "'static") {
        return;
    }
    symbol.references.push(
        SymbolReference::new(name, kind, symbol.span)
            .with_dispatch(DispatchKind::Trait)
            .with_resolution(Resolution::Unresolved)
            .from_parser(),
    );
}

fn push_rust_type_reference(symbol: &mut Symbol, raw: &str, kind: DependencyKind) {
    let name = clean_rust_type(raw);
    if name.is_empty() {
        return;
    }
    symbol.references.push(
        SymbolReference::new(name, kind, symbol.span)
            .with_resolution(Resolution::Unresolved)
            .from_parser(),
    );
}

fn clean_rust_type(raw: &str) -> String {
    raw.trim()
        .trim_start_matches('&')
        .trim_start_matches("mut ")
        .split('<')
        .next()
        .unwrap_or(raw.trim())
        .trim()
        .to_owned()
}

fn matching_angle_end(text: &str) -> Option<usize> {
    let mut depth = 0usize;
    for (index, ch) in text.char_indices() {
        match ch {
            '<' => depth += 1,
            '>' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}
