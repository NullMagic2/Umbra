use super::common::{
    c_like_function_info, c_like_variable_type, compact_import, compact_node, declaration_declarators,
    declaration_names, declarator_name, last_path_component, make_symbol, parse_tree, signature_before, text,
};
use crate::{DependencyKind, DispatchKind, LanguageId, LanguageParser, ModuleOutline, Resolution, Result, SourceSpan, Symbol, SymbolKind, SymbolReference, TypeInfo};
use tree_sitter::Node;

/// Structural parser for C++ source files.
#[derive(Debug, Default, Clone, Copy)]
pub struct CppParser;

impl LanguageParser for CppParser {
    fn language(&self) -> LanguageId {
        LanguageId::Cpp
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["cpp", "cc", "cxx", "hpp", "hh", "hxx"]
    }

    fn parse(&self, source: &str) -> Result<ModuleOutline> {
        let language = tree_sitter_cpp::LANGUAGE.into();
        let tree = parse_tree(source, language, "C++")?;
        let root = tree.root_node();

        let mut outline = ModuleOutline::new(LanguageId::Cpp);
        outline.has_syntax_errors = root.has_error();
        parse_scope(
            root,
            source,
            &mut outline.imports,
            &mut outline.symbols,
            Scope::Module,
            None,
        );
        Ok(outline)
    }
}

#[derive(Clone, Copy)]
enum Scope {
    Module,
    Namespace,
    Class,
}

fn parse_scope(
    node: Node<'_>,
    source: &str,
    imports: &mut Vec<String>,
    symbols: &mut Vec<Symbol>,
    scope: Scope,
    class_name: Option<&str>,
) {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        match child.kind() {
            "preproc_include" if !matches!(scope, Scope::Class) => {
                imports.push(compact_import(child, source));
            }
            "function_definition" => {
                symbols.push(parse_function(child, child, source, scope, class_name));
            }
            "template_declaration" => {
                if let Some(symbol) = parse_template(child, source, scope, class_name) {
                    symbols.push(symbol);
                }
            }
            "namespace_definition" => symbols.push(parse_namespace(child, source)),
            "declaration" | "field_declaration" => {
                symbols.extend(parse_declaration(child, source, scope, class_name));
            }
            "class_specifier" => symbols.push(parse_class(child, child, source, SymbolKind::Class)),
            "struct_specifier" => symbols.push(parse_class(child, child, source, SymbolKind::Struct)),
            "enum_specifier" => symbols.push(parse_enum(child, child, source)),
            "alias_declaration" | "type_definition" => {
                symbols.push(parse_type_alias(child, source));
            }
            _ => {}
        }
    }
}

fn parse_function(
    full_node: Node<'_>,
    function: Node<'_>,
    source: &str,
    scope: Scope,
    class_name: Option<&str>,
) -> Symbol {
    let declarator = function.child_by_field_name("declarator");
    let name = declarator
        .and_then(|node| declarator_name(node, source))
        .unwrap_or_else(|| "<anonymous>".to_owned());
    let body = function.child_by_field_name("body");
    let signature = body
        .map(|body| signature_before(full_node, body, source))
        .unwrap_or_else(|| compact_node(full_node, source));
    let kind = callable_kind(&name, scope, class_name);
    let children = body
        .map(|body| parse_local_declarations(body, source))
        .unwrap_or_default();

    let info = c_like_function_info(&signature, &name, kind);
    make_symbol(full_node, name, kind, signature, body, children)
        .with_function_info(info)
}


fn parse_local_declarations(node: Node<'_>, source: &str) -> Vec<Symbol> {
    let mut locals = Vec::new();
    collect_local_declarations(node, source, &mut locals);
    locals
}

fn collect_local_declarations(node: Node<'_>, source: &str, locals: &mut Vec<Symbol>) {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if child.kind() == "declaration" {
            if let Some(function_declarator) = find_descendant(child, "function_declarator") {
                let name = declarator_name(function_declarator, source)
                    .unwrap_or_else(|| "<local>".to_owned());
                if looks_like_function_pointer(child, &name, source) {
                    locals.extend(parse_variable_symbols(child, source, SymbolKind::LocalVariable));
                }
                continue;
            }

            locals.extend(parse_variable_symbols(child, source, SymbolKind::LocalVariable));
            continue;
        }

        // Lambda bodies and local class bodies have their own scopes. Their
        // declarations should not be attributed to the surrounding function.
        if !matches!(child.kind(), "lambda_expression" | "class_specifier" | "struct_specifier") {
            collect_local_declarations(child, source, locals);
        }
    }
}

fn parse_template(
    template: Node<'_>,
    source: &str,
    scope: Scope,
    class_name: Option<&str>,
) -> Option<Symbol> {
    let mut cursor = template.walk();
    let target = template.named_children(&mut cursor).find(|node| {
        matches!(
            node.kind(),
            "function_definition"
                | "declaration"
                | "class_specifier"
                | "struct_specifier"
                | "enum_specifier"
        )
    })?;

    let mut symbol = match target.kind() {
        "function_definition" => parse_function(template, target, source, scope, class_name),
        "class_specifier" => parse_class(template, target, source, SymbolKind::Class),
        "struct_specifier" => parse_class(template, target, source, SymbolKind::Struct),
        "enum_specifier" => parse_enum(template, target, source),
        "declaration" => parse_declaration(target, source, scope, class_name).into_iter().next()?,
        _ => return None,
    };

    // `parse_declaration` used the inner declaration span. A template is one
    // source construct, so replacement/deletion should include the template
    // prefix as well.
    symbol.span = SourceSpan::from_node(template);
    if let Some(body) = target.child_by_field_name("body") {
        symbol.signature = signature_before(template, body, source);
    } else {
        symbol.signature = compact_node(template, source);
    }
    if matches!(
        symbol.kind,
        SymbolKind::Function
            | SymbolKind::Method
            | SymbolKind::Constructor
            | SymbolKind::Destructor
    ) {
        symbol.set_function_info(c_like_function_info(
            &symbol.signature,
            &symbol.name,
            symbol.kind,
        ));
    }
    Some(symbol)
}

fn parse_namespace(node: Node<'_>, source: &str) -> Symbol {
    let name = node
        .child_by_field_name("name")
        .map(|node| text(node, source).to_owned())
        .unwrap_or_else(|| "<anonymous>".to_owned());
    let body = node.child_by_field_name("body");
    let signature = body
        .map(|body| signature_before(node, body, source))
        .unwrap_or_else(|| compact_node(node, source));

    let mut children = Vec::new();
    let mut ignored_imports = Vec::new();
    if let Some(body) = body {
        parse_scope(
            body,
            source,
            &mut ignored_imports,
            &mut children,
            Scope::Namespace,
            None,
        );
    }

    make_symbol(
        node,
        name,
        SymbolKind::Namespace,
        signature,
        body,
        children,
    )
}

fn parse_declaration(
    node: Node<'_>,
    source: &str,
    scope: Scope,
    class_name: Option<&str>,
) -> Vec<Symbol> {
    if let Some(class) = find_descendant(node, "class_specifier") {
        return vec![parse_class(node, class, source, SymbolKind::Class)];
    }
    if let Some(structure) = find_descendant(node, "struct_specifier") {
        return vec![parse_class(node, structure, source, SymbolKind::Struct)];
    }
    if let Some(enumeration) = find_descendant(node, "enum_specifier") {
        return vec![parse_enum(node, enumeration, source)];
    }

    if let Some(function_declarator) = find_descendant(node, "function_declarator") {
        let name = declarator_name(function_declarator, source)
            .unwrap_or_else(|| "<function>".to_owned());
        if looks_like_function_pointer(node, &name, source) {
            let kind = if matches!(scope, Scope::Class) {
                SymbolKind::Field
            } else {
                SymbolKind::GlobalVariable
            };
            return parse_variable_symbols(node, source, kind);
        }
        let kind = callable_kind(&name, scope, class_name);
        let signature = compact_node(node, source);
        let info = c_like_function_info(&signature, &name, kind);
        return vec![make_symbol(
            node,
            name,
            kind,
            signature,
            None,
            Vec::new(),
        )
        .with_function_info(info)];
    }

    let names = declaration_names(node, source);
    if names.is_empty() {
        return Vec::new();
    }

    let kind = if matches!(scope, Scope::Class) {
        SymbolKind::Field
    } else {
        SymbolKind::GlobalVariable
    };
    parse_variable_symbols(node, source, kind)
}

fn parse_class(
    full_node: Node<'_>,
    class: Node<'_>,
    source: &str,
    kind: SymbolKind,
) -> Symbol {
    let name = class
        .child_by_field_name("name")
        .map(|node| text(node, source).to_owned())
        .unwrap_or_else(|| "<anonymous>".to_owned());
    let body = class.child_by_field_name("body");
    let signature = body
        .map(|body| signature_before(full_node, body, source))
        .unwrap_or_else(|| compact_node(full_node, source));

    let mut children = Vec::new();
    let mut ignored_imports = Vec::new();
    if let Some(body) = body {
        parse_scope(
            body,
            source,
            &mut ignored_imports,
            &mut children,
            Scope::Class,
            Some(&name),
        );
    }

    let mut symbol = make_symbol(full_node, name, kind, signature, body, children);
    add_cpp_bases(&mut symbol);
    symbol
}

fn parse_enum(full_node: Node<'_>, enumeration: Node<'_>, source: &str) -> Symbol {
    let name = enumeration
        .child_by_field_name("name")
        .map(|node| text(node, source).to_owned())
        .unwrap_or_else(|| "<anonymous>".to_owned());
    let body = enumeration.child_by_field_name("body");
    let signature = body
        .map(|body| signature_before(full_node, body, source))
        .unwrap_or_else(|| compact_node(full_node, source));

    make_symbol(
        full_node,
        name,
        SymbolKind::Enum,
        signature,
        body,
        Vec::new(),
    )
}

fn parse_type_alias(node: Node<'_>, source: &str) -> Symbol {
    let name = node
        .child_by_field_name("name")
        .or_else(|| node.child_by_field_name("declarator"))
        .and_then(|node| declarator_name(node, source))
        .unwrap_or_else(|| "<type>".to_owned());

    let signature = compact_node(node, source);
    let target = if let Some((_, rhs)) = signature.split_once('=') {
        rhs.trim().trim_end_matches(';')
    } else {
        ""
    };
    let target_info = if target.is_empty() { TypeInfo::unknown() } else { TypeInfo::declared(target) };
    make_symbol(
        node,
        name,
        SymbolKind::TypeAlias,
        signature,
        None,
        Vec::new(),
    )
    .with_type_alias_target(target_info)
}

fn parse_variable_symbols(node: Node<'_>, source: &str, kind: SymbolKind) -> Vec<Symbol> {
    let declarators = declaration_declarators(node);
    let mut symbols = Vec::new();
    for declarator in declarators {
        let Some(name) = declarator_name(declarator, source) else { continue; };
        let type_info = c_like_variable_type(node, declarator, &name, source);
        let mut signature = format!("{} {}", type_info.display_name(), name);
        if text(declarator, source).contains('=') {
            signature.push_str(" = …");
        }
        symbols.push(
            make_symbol(node, name, kind, signature, None, Vec::new())
                .with_variable_type(type_info),
        );
    }
    symbols
}

fn callable_kind(name: &str, scope: Scope, class_name: Option<&str>) -> SymbolKind {
    let simple = last_path_component(name);
    if let Some(class_name) = class_name {
        if simple == class_name {
            return SymbolKind::Constructor;
        }
        if simple == format!("~{class_name}") {
            return SymbolKind::Destructor;
        }
    }

    if matches!(scope, Scope::Class) || name.contains("::") {
        SymbolKind::Method
    } else {
        SymbolKind::Function
    }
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


fn add_cpp_bases(symbol: &mut Symbol) {
    let signature = symbol.signature.clone();
    let Some(colon) = signature.find(':') else {
        return;
    };
    let bases = signature[colon + 1..].trim().trim_end_matches('{').trim();
    for base in bases.split(',') {
        let mut words = base.split_whitespace().filter(|word| {
            !matches!(*word, "public" | "protected" | "private" | "virtual" | "final")
        });
        let Some(raw) = words.next_back() else {
            continue;
        };
        let name = raw.split('<').next().unwrap_or(raw).trim_matches('&').trim_matches('*');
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


fn looks_like_function_pointer(node: Node<'_>, name: &str, source: &str) -> bool {
    let compact: String = text(node, source).chars().filter(|ch| !ch.is_whitespace()).collect();
    compact.contains(&format!("(*{name})"))
        || compact.contains(&format!("(*{name}"))
        || compact.contains(&format!("::*{name}"))
}
