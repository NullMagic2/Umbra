use codegraph::{Error, ParserRegistry, Symbol, SymbolKind};

fn find_symbol<'a>(symbols: &'a [Symbol], kind: SymbolKind, name: &str) -> &'a Symbol {
    for symbol in symbols {
        if symbol.kind == kind && symbol.name == name {
            return symbol;
        }
        if let Some(found) = find_symbol_opt(&symbol.children, kind, name) {
            return found;
        }
    }
    panic!("missing {kind:?} {name}");
}

fn find_symbol_opt<'a>(symbols: &'a [Symbol], kind: SymbolKind, name: &str) -> Option<&'a Symbol> {
    for symbol in symbols {
        if symbol.kind == kind && symbol.name == name {
            return Some(symbol);
        }
        if let Some(found) = find_symbol_opt(&symbol.children, kind, name) {
            return Some(found);
        }
    }
    None
}

#[test]
fn retrieves_c_function_and_typedef_source_without_loading_whole_file() {
    let source = r#"
typedef unsigned long Counter;

int add(int a, int b) {
    return a + b;
}

int unrelated(void) {
    return 0;
}
"#;

    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.c", source).unwrap();

    let add = find_symbol(document.outline().symbols.as_slice(), SymbolKind::Function, "add");
    let counter = find_symbol(
        document.outline().symbols.as_slice(),
        SymbolKind::TypeAlias,
        "Counter",
    );

    let function_source = document.source_for_callable(&add.id).unwrap();
    assert!(function_source.starts_with("int add"));
    assert!(function_source.contains("return a + b;"));
    assert!(!function_source.contains("unrelated"));
    assert!(!function_source.contains("typedef"));

    let typedef_source = document.source_for_type(&counter.id).unwrap();
    assert_eq!(typedef_source.trim(), "typedef unsigned long Counter;");

    // The generic API returns the same exact declaration for any symbol kind.
    assert_eq!(document.source_for_symbol(&counter.id).unwrap(), typedef_source);
}

#[test]
fn retrieves_complete_cpp_class_source() {
    let source = r#"
class Worker {
public:
    int run(int value) {
        return value + 1;
    }
private:
    int state;
};

int after_class = 1;
"#;

    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.cpp", source).unwrap();
    let worker = find_symbol(
        document.outline().symbols.as_slice(),
        SymbolKind::Class,
        "Worker",
    );

    let class_source = document.source_for_class(&worker.id).unwrap();
    assert!(class_source.starts_with("class Worker"));
    assert!(class_source.contains("int run(int value)"));
    assert!(class_source.contains("int state;"));
    assert!(!class_source.contains("after_class"));

    assert_eq!(document.source_for_type(&worker.id).unwrap(), class_source);
}

#[test]
fn type_and_callable_helpers_reject_the_wrong_symbol_kind() {
    let source = r#"
typedef int Value;
int run(void) { return 1; }
"#;

    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.c", source).unwrap();
    let value = find_symbol(
        document.outline().symbols.as_slice(),
        SymbolKind::TypeAlias,
        "Value",
    );
    let run = find_symbol(document.outline().symbols.as_slice(), SymbolKind::Function, "run");

    assert!(matches!(
        document.source_for_callable(&value.id),
        Err(Error::UnexpectedSymbolKind { .. })
    ));
    assert!(matches!(
        document.source_for_type(&run.id),
        Err(Error::UnexpectedSymbolKind { .. })
    ));
}

#[test]
fn body_source_stays_separate_from_full_function_source() {
    let source = "int run(void) { return 7; }";
    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.c", source).unwrap();
    let run = find_symbol(document.outline().symbols.as_slice(), SymbolKind::Function, "run");

    assert_eq!(document.source_for_callable(&run.id).unwrap(), source);
    assert_eq!(document.body_source_for_symbol(&run.id).unwrap(), "{ return 7; }");
}

#[test]
fn symbol_kind_reports_callable_and_custom_type_categories() {
    assert!(SymbolKind::Function.is_callable());
    assert!(SymbolKind::Method.is_callable());
    assert!(SymbolKind::TypeAlias.is_type_definition());
    assert!(SymbolKind::Class.is_type_definition());
    assert!(!SymbolKind::GlobalVariable.is_callable());
    assert!(!SymbolKind::GlobalVariable.is_type_definition());
}

