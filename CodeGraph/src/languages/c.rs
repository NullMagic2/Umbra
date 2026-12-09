use super::common::{
    c_like_function_info, c_like_variable_type, compact_import, compact_node, declaration_declarators,
    declaration_names, declarator_name, make_symbol, parse_tree, signature_before, text,
};
use crate::{LanguageId, LanguageParser, ModuleOutline, Result, Symbol, SymbolKind, TypeInfo};
use tree_sitter::Node;

/// Structural parser for C source files.
#[derive(Debug, Default, Clone, Copy)]
pub struct CParser;

impl LanguageParser for CParser {
    fn language(&self) -> LanguageId {
        LanguageId::C
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["c", "h"]
    }

    fn parse(&self, source: &str) -> Result<ModuleOutline> {
        let language = tree_sitter_c::LANGUAGE.into();
        let tree = parse_tree(source, language, "C")?;
        let root = tree.root_node();

        let mut outline = ModuleOutline::new(LanguageId::C);
        outline.has_syntax_errors = root.has_error();

        let mut cursor = root.walk();
        for node in root.named_children(&mut cursor) {
            match node.kind() {
                "preproc_include" => outline.imports.push(compact_import(node, source)),
                "function_definition" => outline.symbols.push(parse_function(node, source)),
                "declaration" => outline.symbols.extend(parse_declaration(node, source)),
                "type_definition" => outline.symbols.push(parse_typedef(node, source)),
                _ => {}
            }
        }

        Ok(outline)
    }
}

fn parse_function(node: Node<'_>, source: &str) -> Symbol {
    let declarator = node.child_by_field_name("declarator");
    let name = declarator
        .and_then(|node| declarator_name(node, source))
        .unwrap_or_else(|| "<anonymous>".to_owned());
    let body = node.child_by_field_name("body");
    let signature = body
        .map(|body| signature_before(node, body, source))
        .unwrap_or_else(|| compact_node(node, source));

    let children = body
        .map(|body| parse_local_declarations(body, source))
        .unwrap_or_default();

    let info = c_like_function_info(&signature, &name, SymbolKind::Function);
    make_symbol(node, name, SymbolKind::Function, signature, body, children)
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
            // A block-scope function declaration is not a local variable, but
            // a function-pointer declaration is.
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

        // C has no standard nested functions. Avoid descending into any parser
        // recovery node that looks like one so its declarations do not become
        // locals of the outer routine.
        if child.kind() != "function_definition" {
            collect_local_declarations(child, source, locals);
        }
    }
}

fn parse_declaration(node: Node<'_>, source: &str) -> Vec<Symbol> {
    // Function prototypes are declarations too. Keep them in the same
    // function namespace as definitions, but without a body span.
    if let Some(function_declarator) = find_descendant(node, "function_declarator") {
        let name = declarator_name(function_declarator, source)
            .unwrap_or_else(|| "<function>".to_owned());
        if looks_like_function_pointer(node, &name, source) {
            return parse_variable_symbols(node, source, SymbolKind::GlobalVariable);
        }
        let signature = compact_node(node, source);
        let info = c_like_function_info(&signature, &name, SymbolKind::Function);
        return vec![make_symbol(
            node,
            name,
            SymbolKind::Function,
            signature,
            None,
            Vec::new(),
        )
        .with_function_info(info)];
    }

    let names = declaration_names(node, source);
    if !names.is_empty() {
        return parse_variable_symbols(node, source, SymbolKind::GlobalVariable);
    }

    // A standalone `struct Foo { ... };` or `enum Foo { ... };` is a type
    // declaration rather than a global variable.
    if let Some(specifier) = find_descendant(node, "struct_specifier") {
        let name = specifier
            .child_by_field_name("name")
            .map(|name| text(name, source).to_owned())
            .unwrap_or_else(|| "<anonymous>".to_owned());
        let body = specifier.child_by_field_name("body");
        let signature = body
            .map(|body| signature_before(node, body, source))
            .unwrap_or_else(|| compact_node(specifier, source));
        let children = body
            .map(|body| parse_struct_fields(body, source))
            .unwrap_or_default();
        return vec![make_symbol(
            node,
            name,
            SymbolKind::Struct,
            signature,
            body,
            children,
        )];
    }

    if let Some(specifier) = find_descendant(node, "enum_specifier") {
        let name = specifier
            .child_by_field_name("name")
            .map(|name| text(name, source).to_owned())
            .unwrap_or_else(|| "<anonymous>".to_owned());
        let body = specifier.child_by_field_name("body");
        let signature = body
            .map(|body| signature_before(node, body, source))
            .unwrap_or_else(|| compact_node(specifier, source));
        return vec![make_symbol(
            node,
            name,
            SymbolKind::Enum,
            signature,
            body,
            Vec::new(),
        )];
    }

    Vec::new()
}

fn parse_typedef(node: Node<'_>, source: &str) -> Symbol {
    let name = node
        .child_by_field_name("declarator")
        .and_then(|node| declarator_name(node, source))
        .unwrap_or_else(|| "<type>".to_owned());

    let signature = if let Some(body) = find_descendant(node, "field_declaration_list") {
        // Avoid leaking a complete anonymous struct/union body into the
        // outline. The alias name is the useful part at this level.
        let prefix = signature_before(node, body, source);
        format!("{prefix} … {name}")
    } else {
        compact_node(node, source)
    };

    let target = signature
        .trim_start_matches("typedef")
        .trim()
        .trim_end_matches(';')
        .trim_end_matches(name.as_str())
        .trim();
    let target_info = if target.is_empty() {
        TypeInfo::unknown()
    } else {
        TypeInfo::declared(target)
    };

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

fn parse_struct_fields(body: Node<'_>, source: &str) -> Vec<Symbol> {
    let mut fields = Vec::new();
    let mut cursor = body.walk();
    for child in body.named_children(&mut cursor) {
        if child.kind() != "field_declaration" {
            continue;
        }

        fields.extend(parse_variable_symbols(child, source, SymbolKind::Field));
    }
    fields
}

fn parse_variable_symbols(node: Node<'_>, source: &str, kind: SymbolKind) -> Vec<Symbol> {
    let declarators = declaration_declarators(node);
    if declarators.is_empty() {
        return Vec::new();
    }

    let mut symbols = Vec::new();
    for declarator in declarators {
        let Some(name) = declarator_name(declarator, source) else {
            continue;
        };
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


fn looks_like_function_pointer(node: Node<'_>, name: &str, source: &str) -> bool {
    let compact: String = text(node, source).chars().filter(|ch| !ch.is_whitespace()).collect();
    compact.contains(&format!("(*{name})")) || compact.contains(&format!("(*{name}"))
}
