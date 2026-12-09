use super::common::{
    assignment_like_signature, compact_import, compact_node, make_symbol, parse_tree,
    python_declared_or_inferred_type, python_function_info, signature_before, text,
};
use crate::{DependencyKind, DispatchKind, LanguageId, LanguageParser, ModuleOutline, Resolution, Result, Symbol, SymbolKind, SymbolReference, TypeInfo};
use tree_sitter::Node;

/// Structural parser for Python source files.
#[derive(Debug, Default, Clone, Copy)]
pub struct PythonParser;

impl LanguageParser for PythonParser {
    fn language(&self) -> LanguageId {
        LanguageId::Python
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["py", "pyw"]
    }

    fn parse(&self, source: &str) -> Result<ModuleOutline> {
        let language = tree_sitter_python::LANGUAGE.into();
        let tree = parse_tree(source, language, "Python")?;
        let root = tree.root_node();

        let mut outline = ModuleOutline::new(LanguageId::Python);
        outline.has_syntax_errors = root.has_error();
        parse_scope(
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
    Class,
    Routine,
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
            "import_statement" | "import_from_statement" if matches!(scope, Scope::Module) => {
                imports.push(compact_import(child, source));
            }
            "function_definition" => symbols.push(parse_function(child, child, source, scope)),
            "class_definition" => symbols.push(parse_class(child, child, source)),
            "decorated_definition" => {
                if let Some(definition) = decorated_target(child) {
                    match definition.kind() {
                        "function_definition" => {
                            symbols.push(parse_function(child, definition, source, scope));
                        }
                        "class_definition" => symbols.push(parse_class(child, definition, source)),
                        _ => {}
                    }
                }
            }
            "expression_statement" => {
                if let Some(symbol) = parse_assignment(child, source, scope) {
                    symbols.push(symbol);
                }
            }
            _ => {}
        }
    }
}

fn parse_function(
    full_node: Node<'_>,
    definition: Node<'_>,
    source: &str,
    scope: Scope,
) -> Symbol {
    let name = definition
        .child_by_field_name("name")
        .map(|node| text(node, source).to_owned())
        .unwrap_or_else(|| "<anonymous>".to_owned());
    let body = definition.child_by_field_name("body");
    let signature = body
        .map(|body| signature_before(definition, body, source))
        .unwrap_or_else(|| compact_node(full_node, source));
    let kind = if matches!(scope, Scope::Class) {
        SymbolKind::Method
    } else {
        SymbolKind::Function
    };

    let children = body
        .map(|body| parse_local_variables(body, source))
        .unwrap_or_default();

    let info = python_function_info(&signature);
    make_symbol(full_node, name, kind, signature, body, children)
        .with_function_info(info)
}


fn parse_local_variables(node: Node<'_>, source: &str) -> Vec<Symbol> {
    let mut locals = Vec::new();
    collect_local_variables(node, source, &mut locals);
    locals
}

fn collect_local_variables(node: Node<'_>, source: &str, locals: &mut Vec<Symbol>) {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        match child.kind() {
            "expression_statement" => {
                if let Some(symbol) = parse_assignment(child, source, Scope::Routine) {
                    locals.push(symbol);
                }
            }
            "for_statement" => {
                if let Some(left) = child.child_by_field_name("left") {
                    if left.kind() == "identifier" {
                        let name = text(left, source).to_owned();
                        locals.push(
                            make_symbol(
                                left,
                                name.clone(),
                                SymbolKind::LocalVariable,
                                format!("{name}: unknown  (for target)"),
                                None,
                                Vec::new(),
                            )
                            .with_variable_type(TypeInfo::unknown()),
                        );
                    }
                }
                collect_local_variables(child, source, locals);
                continue;
            }
            // Nested functions, classes and lambdas own separate local scopes.
            "function_definition" | "class_definition" | "lambda" => continue,
            _ => {}
        }
        collect_local_variables(child, source, locals);
    }
}

fn parse_class(full_node: Node<'_>, definition: Node<'_>, source: &str) -> Symbol {
    let name = definition
        .child_by_field_name("name")
        .map(|node| text(node, source).to_owned())
        .unwrap_or_else(|| "<class>".to_owned());
    let body = definition.child_by_field_name("body");
    let signature = body
        .map(|body| signature_before(definition, body, source))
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
        );
    }

    let mut symbol = make_symbol(
        full_node,
        name,
        SymbolKind::Class,
        signature,
        body,
        children,
    );
    add_python_bases(&mut symbol);
    symbol
}

fn parse_assignment(node: Node<'_>, source: &str, scope: Scope) -> Option<Symbol> {
    let assignment = node.named_child(0)?;
    if assignment.kind() != "assignment" {
        return None;
    }

    let left = assignment.child_by_field_name("left")?;
    if left.kind() != "identifier" {
        // Tuple unpacking and attributes are deliberately not treated as one
        // editable global. They can still be reached by loading the parent
        // function/class when needed.
        return None;
    }

    let name = text(left, source).to_owned();
    let value = assignment.child_by_field_name("right");
    let signature = assignment_like_signature(node, value, source);
    let kind = match scope {
        Scope::Class => SymbolKind::Field,
        Scope::Routine => SymbolKind::LocalVariable,
        Scope::Module if looks_like_constant(&name) => SymbolKind::Constant,
        Scope::Module => SymbolKind::GlobalVariable,
    };

    let type_info = python_declared_or_inferred_type(assignment, &name, source);
    let display_signature = if type_info.name.is_some() {
        format!("{name}: {} = …", type_info.display_name())
    } else {
        signature
    };

    Some(
        make_symbol(
            node,
            name,
            kind,
            display_signature,
            None,
            Vec::new(),
        )
        .with_variable_type(type_info),
    )
}

fn decorated_target(node: Node<'_>) -> Option<Node<'_>> {
    let mut cursor = node.walk();

    // Keep the iterator temporary out of the block's final expression.
    // `named_children` borrows `cursor`, so returning the `.find(...)` call
    // directly would make Rust keep that temporary alive until after `cursor`
    // is dropped (E0597). Storing the result first gives the iterator a clear
    // drop point while preserving the returned Tree-sitter node.
    let target = node
        .named_children(&mut cursor)
        .find(|child| matches!(child.kind(), "function_definition" | "class_definition"));

    target
}

fn looks_like_constant(name: &str) -> bool {
    let mut saw_letter = false;
    for ch in name.chars() {
        if ch.is_ascii_lowercase() {
            return false;
        }
        if ch.is_ascii_uppercase() {
            saw_letter = true;
        }
    }
    saw_letter
}


fn add_python_bases(symbol: &mut Symbol) {
    let signature = symbol.signature.clone();
    let Some(open) = signature.find('(') else {
        return;
    };
    let Some(close_rel) = signature[open + 1..].find(')') else {
        return;
    };
    let close = open + 1 + close_rel;
    for base in signature[open + 1..close].split(',') {
        let name = base.trim().split('[').next().unwrap_or(base.trim()).trim();
        if name.is_empty() || name.contains('=') {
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
