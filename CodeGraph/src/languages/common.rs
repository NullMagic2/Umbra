use crate::{Error, FunctionInfo, ParameterInfo, Result, SourceSpan, Symbol, SymbolKind, TypeInfo};
use tree_sitter::{Language, Node, Parser, Tree};

pub(crate) const MAX_SIGNATURE_CHARS: usize = 512;
pub(crate) const MAX_IMPORT_CHARS: usize = 256;

pub(crate) fn parse_tree(source: &str, language: Language, name: &str) -> Result<Tree> {
    let mut parser = Parser::new();
    parser
        .set_language(&language)
        .map_err(|error| Error::ParserSetup {
            language: name.to_owned(),
            message: error.to_string(),
        })?;

    parser.parse(source, None).ok_or(Error::ParseCancelled)
}

pub(crate) fn text<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    &source[node.start_byte()..node.end_byte()]
}

pub(crate) fn compact_text(value: &str, max_chars: usize) -> String {
    let collapsed = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }

    let mut shortened = collapsed.chars().take(max_chars.saturating_sub(1)).collect::<String>();
    shortened.push('…');
    shortened
}

pub(crate) fn signature_before(node: Node<'_>, body: Node<'_>, source: &str) -> String {
    compact_text(
        &source[node.start_byte()..body.start_byte()],
        MAX_SIGNATURE_CHARS,
    )
}

pub(crate) fn compact_node(node: Node<'_>, source: &str) -> String {
    compact_text(text(node, source), MAX_SIGNATURE_CHARS)
}

pub(crate) fn compact_import(node: Node<'_>, source: &str) -> String {
    compact_text(text(node, source), MAX_IMPORT_CHARS)
}

pub(crate) fn make_symbol(
    node: Node<'_>,
    name: impl Into<String>,
    kind: SymbolKind,
    signature: impl Into<String>,
    body: Option<Node<'_>>,
    children: Vec<Symbol>,
) -> Symbol {
    Symbol::new(
        name,
        kind,
        signature,
        SourceSpan::from_node(node),
        body.map(SourceSpan::from_node),
        children,
    )
}

/// Find the identifier ultimately wrapped by a C/C++ declarator.
pub(crate) fn declarator_name(node: Node<'_>, source: &str) -> Option<String> {
    match node.kind() {
        "identifier" | "field_identifier" | "type_identifier" | "destructor_name"
        | "operator_name" => return Some(text(node, source).trim().to_owned()),
        "qualified_identifier" | "scoped_identifier" => {
            return Some(text(node, source).trim().to_owned())
        }
        _ => {}
    }

    if let Some(inner) = node.child_by_field_name("declarator") {
        if let Some(name) = declarator_name(inner, source) {
            return Some(name);
        }
    }

    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if let Some(name) = declarator_name(child, source) {
            return Some(name);
        }
    }
    None
}

pub(crate) fn declaration_names(node: Node<'_>, source: &str) -> Vec<String> {
    let mut cursor = node.walk();

    // Tree-sitter child iterators borrow their cursor. Store the collected
    // value in a local so the iterator is dropped before `cursor` leaves scope.
    let names = node
        .children_by_field_name("declarator", &mut cursor)
        .filter_map(|child| declarator_name(child, source))
        .collect();

    names
}



pub(crate) fn assignment_like_signature(
    node: Node<'_>,
    value: Option<Node<'_>>,
    source: &str,
) -> String {
    if let Some(value) = value {
        let mut prefix = source[node.start_byte()..value.start_byte()].trim_end().to_owned();
        prefix.push(' ');
        prefix.push('…');
        compact_text(&prefix, MAX_SIGNATURE_CHARS)
    } else {
        compact_node(node, source)
    }
}

pub(crate) fn last_path_component(name: &str) -> &str {
    name.rsplit("::")
        .next()
        .unwrap_or(name)
        .rsplit('.')
        .next()
        .unwrap_or(name)
}


// ---------------------------------------------------------------------------
// Lightweight type/signature extraction
// ---------------------------------------------------------------------------

/// Return the declarator nodes belonging to a C/C++ declaration.
pub(crate) fn declaration_declarators<'tree>(node: Node<'tree>) -> Vec<Node<'tree>> {
    let mut cursor = node.walk();
    let declarators = node
        .children_by_field_name("declarator", &mut cursor)
        .collect();
    declarators
}

/// Extract a declared C/C++ variable type while preserving pointer/reference/
/// array syntax attached to the individual declarator.
pub(crate) fn c_like_variable_type(
    declaration: Node<'_>,
    declarator: Node<'_>,
    name: &str,
    source: &str,
) -> TypeInfo {
    let declarators = declaration_declarators(declaration);
    let Some(first) = declarators.first().copied() else {
        return TypeInfo::unknown();
    };

    let base = source[declaration.start_byte()..first.start_byte()]
        .trim()
        .trim_start_matches("typedef")
        .trim();
    let actual = unwrap_c_like_declarator(declarator);
    let raw = text(actual, source);
    let shape = remove_identifier_once(strip_top_level_initializer(raw), name);
    let combined = compact_text(&format!("{base} {shape}"), MAX_SIGNATURE_CHARS);
    let cleaned = combined
        .trim()
        .trim_end_matches(';')
        .trim_end_matches(',')
        .trim()
        .to_owned();

    if cleaned.is_empty() {
        TypeInfo::unknown()
    } else {
        TypeInfo::declared(cleaned)
    }
}

fn unwrap_c_like_declarator(mut node: Node<'_>) -> Node<'_> {
    // `init_declarator` wraps the actual declarator in current C/C++ grammars.
    // Following the named `declarator` field also works for parenthesized and
    // pointer declarators while preserving their source span.
    while matches!(node.kind(), "init_declarator") {
        let Some(inner) = node.child_by_field_name("declarator") else {
            break;
        };
        node = inner;
    }
    node
}

/// Function metadata for ordinary C/C++ declarations and definitions.
pub(crate) fn c_like_function_info(
    signature: &str,
    name: &str,
    kind: SymbolKind,
) -> FunctionInfo {
    let parameters = callable_parameter_text(signature, name)
        .map(|raw| {
            split_top_level(raw, &[','])
                .into_iter()
                .filter_map(|part| parse_c_like_parameter(&part))
                .collect()
        })
        .unwrap_or_default();

    let return_type = if matches!(kind, SymbolKind::Constructor | SymbolKind::Destructor) {
        TypeInfo::unknown()
    } else {
        c_like_return_type(signature, name)
            .map(TypeInfo::declared)
            .unwrap_or_else(TypeInfo::unknown)
    };

    FunctionInfo {
        return_type,
        parameters,
    }
}

fn c_like_return_type(signature: &str, name: &str) -> Option<String> {
    let signature = signature.trim().trim_end_matches(';').trim();
    let name_pos = signature.rfind(name)?;

    // C++ trailing-return syntax: `auto foo() -> Result`.
    if let Some((_, close)) = callable_parameter_bounds(signature, name) {
        let tail = signature[close + 1..].trim();
        if let Some(rest) = tail.strip_prefix("->") {
            let ty = rest
                .split(" requires ")
                .next()
                .unwrap_or(rest)
                .trim()
                .trim_end_matches(';')
                .trim();
            if !ty.is_empty() {
                return Some(ty.to_owned());
            }
        }
    }

    let mut prefix = signature[..name_pos].trim();
    // Discard one or more C++ template prefixes. They constrain the function
    // but are not themselves its return type.
    while prefix.starts_with("template") {
        let Some(open) = prefix.find('<') else { break };
        let Some(close) = matching_delimiter(prefix, open, '<', '>') else { break };
        prefix = prefix[close + 1..].trim_start();
    }

    let mut words: Vec<&str> = prefix.split_whitespace().collect();
    while words.first().is_some_and(|word| {
        matches!(
            *word,
            "static"
                | "inline"
                | "extern"
                | "virtual"
                | "friend"
                | "constexpr"
                | "consteval"
                | "constinit"
                | "explicit"
                | "register"
                | "__inline"
                | "__inline__"
        )
    }) {
        words.remove(0);
    }
    if words.first() == Some(&"\"C\"") || words.first() == Some(&"\"C++\"") {
        words.remove(0);
    }
    let ty = words.join(" ");
    if ty.is_empty() { None } else { Some(ty) }
}

fn parse_c_like_parameter(raw: &str) -> Option<ParameterInfo> {
    let raw = strip_top_level_default(raw).trim();
    if raw.is_empty() || raw == "void" || raw == "..." {
        return None;
    }

    if let Some(name) = c_function_pointer_parameter_name(raw) {
        let ty = remove_identifier_once(raw, &name);
        return Some(ParameterInfo::new(name, declared_or_unknown(&ty)));
    }

    let identifiers = identifier_tokens(raw);
    let Some(candidate) = identifiers.last().cloned() else {
        return Some(ParameterInfo::new("<unnamed>", TypeInfo::declared(raw)));
    };

    // Unnamed prototype parameters such as `unsigned int`, `Foo`, or
    // `const Foo&` contain only a type. Do not invent a parameter name.
    let all_type_words = identifiers.iter().all(|word| c_type_component(word));
    if identifiers.len() == 1
        || all_type_words
        || raw.trim_end().ends_with('&')
        || raw.trim_end().ends_with('*')
    {
        return Some(ParameterInfo::new("<unnamed>", TypeInfo::declared(raw)));
    }

    let ty = remove_identifier_once(raw, &candidate);
    Some(ParameterInfo::new(candidate, declared_or_unknown(&ty)))
}

fn c_function_pointer_parameter_name(raw: &str) -> Option<String> {
    let compact: String = raw.chars().filter(|ch| !ch.is_whitespace()).collect();
    let start = compact.find("(*")? + 2;
    let tail = &compact[start..];
    let name: String = tail
        .chars()
        .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
        .collect();
    (!name.is_empty()).then_some(name)
}

fn c_type_component(word: &str) -> bool {
    matches!(
        word,
        "void"
            | "char"
            | "short"
            | "int"
            | "long"
            | "float"
            | "double"
            | "signed"
            | "unsigned"
            | "bool"
            | "wchar_t"
            | "size_t"
            | "auto"
            | "const"
            | "volatile"
            | "struct"
            | "class"
            | "enum"
            | "typename"
    )
}

pub(crate) fn rust_function_info(signature: &str) -> FunctionInfo {
    let Some(fn_pos) = signature.find("fn ") else {
        return FunctionInfo::default();
    };
    let after_fn = &signature[fn_pos + 3..];
    let name_len = after_fn
        .char_indices()
        .take_while(|(_, ch)| ch.is_ascii_alphanumeric() || *ch == '_')
        .last()
        .map(|(i, ch)| i + ch.len_utf8())
        .unwrap_or(0);
    let name = &after_fn[..name_len];

    let parameters = callable_parameter_text(signature, name)
        .map(|raw| {
            split_top_level(raw, &[','])
                .into_iter()
                .filter_map(|part| parse_rust_parameter(&part))
                .collect()
        })
        .unwrap_or_default();

    let return_type = callable_parameter_bounds(signature, name)
        .and_then(|(_, close)| {
            let tail = signature[close + 1..].trim();
            let rest = tail.strip_prefix("->")?;
            let ty = rest
                .split(" where ")
                .next()
                .unwrap_or(rest)
                .trim()
                .trim_end_matches(';')
                .trim();
            (!ty.is_empty()).then_some(TypeInfo::declared(ty))
        })
        .unwrap_or_else(|| TypeInfo::inferred("()"));

    FunctionInfo { return_type, parameters }
}

fn parse_rust_parameter(raw: &str) -> Option<ParameterInfo> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }

    if raw.ends_with("self") {
        let type_name = if raw.starts_with("&mut") {
            "&mut Self"
        } else if raw.starts_with('&') {
            "&Self"
        } else {
            "Self"
        };
        return Some(ParameterInfo::new("self", TypeInfo::inferred(type_name)));
    }

    let (left, right) = split_once_top_level(raw, ':')?;
    let name = left
        .trim()
        .trim_start_matches("mut ")
        .trim_start_matches("ref ")
        .trim()
        .to_owned();
    let ty = right.trim();
    if name.is_empty() {
        None
    } else {
        Some(ParameterInfo::new(name, declared_or_unknown(ty)))
    }
}

pub(crate) fn python_function_info(signature: &str) -> FunctionInfo {
    let Some(def_pos) = signature.find("def ") else {
        return FunctionInfo::default();
    };
    let after_def = &signature[def_pos + 4..];
    let name_len = after_def
        .char_indices()
        .take_while(|(_, ch)| ch.is_ascii_alphanumeric() || *ch == '_')
        .last()
        .map(|(i, ch)| i + ch.len_utf8())
        .unwrap_or(0);
    let name = &after_def[..name_len];

    let parameters = callable_parameter_text(signature, name)
        .map(|raw| {
            split_top_level(raw, &[','])
                .into_iter()
                .filter_map(|part| parse_python_parameter(&part))
                .collect()
        })
        .unwrap_or_default();

    let return_type = callable_parameter_bounds(signature, name)
        .and_then(|(_, close)| {
            let tail = signature[close + 1..].trim();
            let rest = tail.strip_prefix("->")?;
            let ty = rest.trim().trim_end_matches(':').trim();
            (!ty.is_empty()).then_some(TypeInfo::declared(ty))
        })
        .unwrap_or_else(TypeInfo::unknown);

    FunctionInfo { return_type, parameters }
}

fn parse_python_parameter(raw: &str) -> Option<ParameterInfo> {
    let raw = raw.trim();
    if raw.is_empty() || matches!(raw, "/" | "*") {
        return None;
    }
    let raw_no_default = strip_top_level_default(raw).trim();
    let (left, annotation) = split_once_top_level(raw_no_default, ':')
        .map(|(left, right)| (left, Some(right)))
        .unwrap_or((raw_no_default, None));
    let name = left.trim().trim_start_matches("**").trim_start_matches('*').trim();
    if name.is_empty() {
        return None;
    }
    let type_info = annotation
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(TypeInfo::declared)
        .unwrap_or_else(TypeInfo::unknown);
    Some(ParameterInfo::new(name, type_info))
}

pub(crate) fn pascal_function_info(signature: &str, kind: SymbolKind) -> FunctionInfo {
    let lower = signature.to_ascii_lowercase();
    let keyword = if let Some(pos) = lower.find("function ") {
        (pos, "function")
    } else if let Some(pos) = lower.find("procedure ") {
        (pos, "procedure")
    } else if let Some(pos) = lower.find("constructor ") {
        (pos, "constructor")
    } else if let Some(pos) = lower.find("destructor ") {
        (pos, "destructor")
    } else {
        return FunctionInfo::default();
    };

    let after_keyword = &signature[keyword.0 + keyword.1.len()..];
    let open_rel = after_keyword.find('(');
    let parameters = open_rel
        .and_then(|open| matching_delimiter(after_keyword, open, '(', ')').map(|close| (open, close)))
        .map(|(open, close)| parse_pascal_parameters(&after_keyword[open + 1..close]))
        .unwrap_or_default();

    let return_type = if kind == SymbolKind::Function {
        let search = if let Some(open) = open_rel {
            if let Some(close) = matching_delimiter(after_keyword, open, '(', ')') {
                &after_keyword[close + 1..]
            } else {
                after_keyword
            }
        } else {
            // Skip the routine name before looking for the return colon.
            after_keyword
                .find(|ch: char| ch == ':' || ch == ';')
                .map(|pos| &after_keyword[pos..])
                .unwrap_or("")
        };
        search
            .find(':')
            .map(|colon| {
                search[colon + 1..]
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
            })
            .filter(|ty| !ty.is_empty())
            .map(TypeInfo::declared)
            .unwrap_or_else(TypeInfo::unknown)
    } else {
        TypeInfo::unknown()
    };

    FunctionInfo { return_type, parameters }
}

fn parse_pascal_parameters(raw: &str) -> Vec<ParameterInfo> {
    let mut out = Vec::new();
    for group in split_top_level(raw, &[';']) {
        let Some((left, right)) = split_once_top_level(&group, ':') else {
            continue;
        };
        let ty = right.trim();
        let mut names = left.trim();
        for modifier in ["const ", "var ", "out ", "constref "] {
            if names.to_ascii_lowercase().starts_with(modifier) {
                names = names[modifier.len()..].trim_start();
                break;
            }
        }
        for name in names.split(',').map(str::trim).filter(|name| !name.is_empty()) {
            out.push(ParameterInfo::new(name, declared_or_unknown(ty)));
        }
    }
    out
}

pub(crate) fn rust_declared_or_inferred_type(
    declaration: Node<'_>,
    source: &str,
) -> TypeInfo {
    if let Some(ty) = declaration.child_by_field_name("type") {
        let value = text(ty, source).trim();
        if !value.is_empty() {
            return TypeInfo::declared(value);
        }
    }
    declaration
        .child_by_field_name("value")
        .and_then(|value| infer_rust_expression_type(text(value, source)))
        .map(TypeInfo::inferred)
        .unwrap_or_else(TypeInfo::unknown)
}

pub(crate) fn python_declared_or_inferred_type(
    assignment: Node<'_>,
    name: &str,
    source: &str,
) -> TypeInfo {
    if let Some(ty) = assignment.child_by_field_name("type") {
        let value = text(ty, source).trim();
        if !value.is_empty() {
            return TypeInfo::declared(value);
        }
    }

    // Fallback for grammars that keep annotation syntax under the left side.
    let raw = text(assignment, source);
    if let Some(equal) = top_level_char(raw, '=') {
        let left = raw[..equal].trim();
        if let Some(colon) = top_level_char(left, ':') {
            let annotation = left[colon + 1..].trim();
            if !annotation.is_empty() {
                return TypeInfo::declared(annotation);
            }
        }
    }

    assignment
        .child_by_field_name("right")
        .and_then(|value| infer_python_expression_type(text(value, source)))
        .map(TypeInfo::inferred)
        .unwrap_or_else(|| {
            let _ = name;
            TypeInfo::unknown()
        })
}

pub(crate) fn pascal_declared_type(node: Node<'_>, source: &str) -> TypeInfo {
    if let Some(ty) = node.child_by_field_name("type") {
        let value = text(ty, source).trim();
        if !value.is_empty() {
            return TypeInfo::declared(value);
        }
    }
    let raw = text(node, source);
    let before_default = raw
        .split(":=")
        .next()
        .unwrap_or(raw)
        .split('=')
        .next()
        .unwrap_or(raw);
    let Some(colon) = top_level_char(before_default, ':') else {
        return TypeInfo::unknown();
    };
    let ty = before_default[colon + 1..].trim().trim_end_matches(';').trim();
    if ty.is_empty() { TypeInfo::unknown() } else { TypeInfo::declared(ty) }
}

pub(crate) fn rust_field_type(node: Node<'_>, source: &str) -> TypeInfo {
    node.child_by_field_name("type")
        .map(|ty| text(ty, source).trim())
        .filter(|ty| !ty.is_empty())
        .map(TypeInfo::declared)
        .unwrap_or_else(|| {
            let raw = text(node, source);
            split_once_top_level(raw, ':')
                .map(|(_, ty)| TypeInfo::declared(ty.trim().trim_end_matches(',')))
                .unwrap_or_else(TypeInfo::unknown)
        })
}

pub(crate) fn simple_declared_type_after_colon(raw: &str) -> TypeInfo {
    split_once_top_level(raw, ':')
        .map(|(_, ty)| ty.trim().trim_end_matches(';').trim_end_matches(',').trim())
        .filter(|ty| !ty.is_empty())
        .map(TypeInfo::declared)
        .unwrap_or_else(TypeInfo::unknown)
}

fn infer_rust_expression_type(raw: &str) -> Option<String> {
    let value = raw.trim();
    infer_constructor_name(value, "::new")
        .or_else(|| infer_constructor_name(value, "::default"))
        .or_else(|| {
            let open = value.find('{')?;
            let name = value[..open].trim();
            valid_type_path(name).then(|| name.to_owned())
        })
        .or_else(|| infer_rust_literal_type(value))
}

fn infer_rust_literal_type(value: &str) -> Option<String> {
    let value = value.trim();
    if value.starts_with('"') {
        return Some("&str".to_owned());
    }
    if matches!(value, "true" | "false") {
        return Some("bool".to_owned());
    }
    for suffix in [
        "usize", "isize", "u128", "i128", "u64", "i64", "u32", "i32", "u16",
        "i16", "u8", "i8", "f64", "f32",
    ] {
        if value.ends_with(suffix) {
            return Some(suffix.to_owned());
        }
    }
    None
}

fn infer_python_expression_type(raw: &str) -> Option<String> {
    let value = raw.trim();
    if let Some(open) = value.find('(') {
        let callee = value[..open].trim();
        if valid_type_path(callee)
            && callee
                .rsplit('.')
                .next()
                .and_then(|name| name.chars().next())
                .is_some_and(|ch| ch.is_ascii_uppercase())
        {
            return Some(callee.to_owned());
        }
    }
    infer_literal_type(value, true)
}

fn infer_constructor_name(value: &str, suffix: &str) -> Option<String> {
    let pos = value.find(suffix)?;
    let candidate = value[..pos].trim();
    valid_type_path(candidate).then(|| candidate.to_owned())
}

fn infer_literal_type(value: &str, python: bool) -> Option<String> {
    if value.starts_with('"') || value.starts_with('\'') {
        return Some("str".to_owned());
    }
    if python && matches!(value, "True" | "False") {
        return Some("bool".to_owned());
    }
    if value.starts_with('[') && python {
        return Some("list".to_owned());
    }
    if value.starts_with('{') && python {
        return Some("dict".to_owned());
    }
    if value.parse::<i128>().is_ok() {
        return Some("int".to_owned());
    }
    if value.parse::<f64>().is_ok() {
        return Some("float".to_owned());
    }
    None
}

fn valid_type_path(value: &str) -> bool {
    !value.is_empty()
        && value.chars().all(|ch| {
            ch.is_ascii_alphanumeric() || matches!(ch, '_' | ':' | '.' | '<' | '>' | ',' | ' ')
        })
}

fn declared_or_unknown(value: &str) -> TypeInfo {
    let value = compact_text(value.trim(), MAX_SIGNATURE_CHARS);
    if value.is_empty() {
        TypeInfo::unknown()
    } else {
        TypeInfo::declared(value)
    }
}

fn callable_parameter_text<'a>(signature: &'a str, name: &str) -> Option<&'a str> {
    let (open, close) = callable_parameter_bounds(signature, name)?;
    Some(&signature[open + 1..close])
}

fn callable_parameter_bounds(signature: &str, name: &str) -> Option<(usize, usize)> {
    let name_pos = signature.rfind(name)?;
    let open_rel = signature[name_pos + name.len()..].find('(')?;
    let open = name_pos + name.len() + open_rel;
    let close = matching_delimiter(signature, open, '(', ')')?;
    Some((open, close))
}

pub(crate) fn split_top_level(input: &str, separators: &[char]) -> Vec<String> {
    let mut result = Vec::new();
    let mut start = 0usize;
    let mut round = 0usize;
    let mut square = 0usize;
    let mut curly = 0usize;
    let mut angle = 0usize;
    let mut quote: Option<char> = None;
    let mut escaped = false;

    for (index, ch) in input.char_indices() {
        if let Some(current) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == current {
                quote = None;
            }
            continue;
        }

        match ch {
            '\'' | '"' => quote = Some(ch),
            '(' => round += 1,
            ')' => round = round.saturating_sub(1),
            '[' => square += 1,
            ']' => square = square.saturating_sub(1),
            '{' => curly += 1,
            '}' => curly = curly.saturating_sub(1),
            '<' => angle += 1,
            '>' => angle = angle.saturating_sub(1),
            _ if separators.contains(&ch) && round == 0 && square == 0 && curly == 0 && angle == 0 => {
                result.push(input[start..index].trim().to_owned());
                start = index + ch.len_utf8();
            }
            _ => {}
        }
    }
    result.push(input[start..].trim().to_owned());
    result
}

fn split_once_top_level(input: &str, separator: char) -> Option<(&str, &str)> {
    let index = top_level_char(input, separator)?;
    Some((&input[..index], &input[index + separator.len_utf8()..]))
}

fn top_level_char(input: &str, separator: char) -> Option<usize> {
    let mut round = 0usize;
    let mut square = 0usize;
    let mut curly = 0usize;
    let mut angle = 0usize;
    let mut quote: Option<char> = None;
    let mut escaped = false;

    for (index, ch) in input.char_indices() {
        if let Some(current) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == current {
                quote = None;
            }
            continue;
        }
        match ch {
            '\'' | '"' => quote = Some(ch),
            '(' => round += 1,
            ')' => round = round.saturating_sub(1),
            '[' => square += 1,
            ']' => square = square.saturating_sub(1),
            '{' => curly += 1,
            '}' => curly = curly.saturating_sub(1),
            '<' => angle += 1,
            '>' => angle = angle.saturating_sub(1),
            _ if ch == separator && round == 0 && square == 0 && curly == 0 && angle == 0 => return Some(index),
            _ => {}
        }
    }
    None
}

fn strip_top_level_default(input: &str) -> &str {
    top_level_char(input, '=')
        .map(|index| &input[..index])
        .unwrap_or(input)
}

fn strip_top_level_initializer(input: &str) -> &str {
    strip_top_level_default(input)
}

fn matching_delimiter(input: &str, open: usize, open_ch: char, close_ch: char) -> Option<usize> {
    let mut depth = 0usize;
    for (offset, ch) in input[open..].char_indices() {
        if ch == open_ch {
            depth += 1;
        } else if ch == close_ch {
            depth = depth.checked_sub(1)?;
            if depth == 0 {
                return Some(open + offset);
            }
        }
    }
    None
}

fn identifier_tokens(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            out.push(input[start..i].to_owned());
        } else {
            i += 1;
        }
    }
    out
}

fn remove_identifier_once(input: &str, name: &str) -> String {
    let bytes = input.as_bytes();
    let name_bytes = name.as_bytes();
    if name_bytes.is_empty() || name_bytes.len() > bytes.len() {
        return input.trim().to_owned();
    }
    for start in (0..=bytes.len() - name_bytes.len()).rev() {
        if &bytes[start..start + name_bytes.len()] != name_bytes {
            continue;
        }
        let before_ok = start == 0 || !(bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_');
        let end = start + name_bytes.len();
        let after_ok = end == bytes.len() || !(bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_');
        if before_ok && after_ok {
            let mut result = String::with_capacity(input.len());
            result.push_str(&input[..start]);
            result.push_str(&input[end..]);
            return compact_text(result.trim(), MAX_SIGNATURE_CHARS);
        }
    }
    input.trim().to_owned()
}
