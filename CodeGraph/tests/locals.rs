use codegraph::{ParserRegistry, Symbol, SymbolKind};

fn find_symbol<'a>(symbols: &'a [Symbol], kind: SymbolKind, name: &str) -> &'a Symbol {
    for symbol in symbols {
        if symbol.kind == kind && symbol.name == name {
            return symbol;
        }
        if let Some(found) = find_symbol_optional(&symbol.children, kind, name) {
            return found;
        }
    }
    panic!("missing {kind:?} symbol {name}");
}

fn find_symbol_optional<'a>(
    symbols: &'a [Symbol],
    kind: SymbolKind,
    name: &str,
) -> Option<&'a Symbol> {
    for symbol in symbols {
        if symbol.kind == kind && symbol.name == name {
            return Some(symbol);
        }
        if let Some(found) = find_symbol_optional(&symbol.children, kind, name) {
            return Some(found);
        }
    }
    None
}

#[test]
fn c_function_contains_local_variables() {
    let source = r#"
int total = 1;
int run(int value) {
    int adjusted = value + total;
    return adjusted;
}
"#;
    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.c", source).unwrap();
    let run = find_symbol(&document.outline().symbols, SymbolKind::Function, "run");
    assert!(find_symbol_optional(&run.children, SymbolKind::LocalVariable, "adjusted").is_some());
}

#[test]
fn cpp_method_contains_local_variables() {
    let source = r#"
class Worker {
public:
    int run(int value) {
        int adjusted = value + 1;
        return adjusted;
    }
};
"#;
    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.cpp", source).unwrap();
    let run = find_symbol(&document.outline().symbols, SymbolKind::Method, "run");
    assert!(find_symbol_optional(&run.children, SymbolKind::LocalVariable, "adjusted").is_some());
}

#[test]
fn rust_function_contains_local_variables() {
    let source = r#"
fn run(value: i32) -> i32 {
    let adjusted = value + 1;
    adjusted
}
"#;
    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.rs", source).unwrap();
    let run = find_symbol(&document.outline().symbols, SymbolKind::Function, "run");
    assert!(find_symbol_optional(&run.children, SymbolKind::LocalVariable, "adjusted").is_some());
}

#[test]
fn python_function_contains_local_variables() {
    let source = r#"
def run(value):
    adjusted = value + 1
    return adjusted
"#;
    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.py", source).unwrap();
    let run = find_symbol(&document.outline().symbols, SymbolKind::Function, "run");
    assert!(find_symbol_optional(&run.children, SymbolKind::LocalVariable, "adjusted").is_some());
    assert!(!document.outline().to_text_tree().contains("adjusted"));
    assert!(document.outline().to_text_tree_with_locals().contains("adjusted"));
}

#[test]
fn pascal_function_contains_local_variables() {
    let source = r#"
unit Demo;
interface
function Run(Value: Integer): Integer;
implementation
function Run(Value: Integer): Integer;
var
  Adjusted: Integer;
begin
  Adjusted := Value + 1;
  Run := Adjusted;
end;
end.
"#;
    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.pas", source).unwrap();
    let run = document
        .outline()
        .symbols
        .iter()
        .find(|symbol| symbol.kind == SymbolKind::Function && symbol.body_span.is_some())
        .expect("function definition");
    assert!(find_symbol_optional(&run.children, SymbolKind::LocalVariable, "Adjusted").is_some());
}
