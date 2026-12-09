use codegraph::{ParserRegistry, Symbol, SymbolDetails, SymbolKind, TypeResolution};

fn find_symbol<'a>(symbols: &'a [Symbol], kind: SymbolKind, name: &str) -> &'a Symbol {
    for symbol in symbols {
        if symbol.kind == kind && symbol.name == name {
            return symbol;
        }
        if let Some(found) = find_optional(&symbol.children, kind, name) {
            return found;
        }
    }
    panic!("missing {kind:?} {name}");
}

fn find_optional<'a>(symbols: &'a [Symbol], kind: SymbolKind, name: &str) -> Option<&'a Symbol> {
    for symbol in symbols {
        if symbol.kind == kind && symbol.name == name {
            return Some(symbol);
        }
        if let Some(found) = find_optional(&symbol.children, kind, name) {
            return Some(found);
        }
    }
    None
}

#[test]
fn c_functions_and_locals_have_types() {
    let source = r#"
int add(int a, int b) {
    float average = 0.0f;
    return a + b;
}
"#;
    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.c", source).unwrap();
    let add = find_symbol(&document.outline().symbols, SymbolKind::Function, "add");
    let info = add.function_info().expect("function info");
    assert_eq!(info.return_type.name.as_deref(), Some("int"));
    assert_eq!(info.parameters.len(), 2);
    assert_eq!(info.parameters[0].name, "a");
    assert_eq!(info.parameters[0].type_info.name.as_deref(), Some("int"));

    let average = find_symbol(&add.children, SymbolKind::LocalVariable, "average");
    assert_eq!(average.type_info().and_then(|ty| ty.name.as_deref()), Some("float"));
}

#[test]
fn rust_functions_have_structured_signatures_and_inferred_locals() {
    let source = r#"
struct Parser;
impl Parser { fn new() -> Self { Parser } }

fn run(value: i32) -> Result<i32, Error> {
    let parser = Parser::new();
    let count: usize = 2;
    Ok(value + count as i32)
}
"#;
    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.rs", source).unwrap();
    let run = find_symbol(&document.outline().symbols, SymbolKind::Function, "run");
    let info = run.function_info().expect("function info");
    assert_eq!(info.return_type.name.as_deref(), Some("Result<i32, Error>"));
    assert_eq!(info.parameters[0].name, "value");
    assert_eq!(info.parameters[0].type_info.name.as_deref(), Some("i32"));

    let parser = find_symbol(&run.children, SymbolKind::LocalVariable, "parser");
    assert_eq!(parser.type_info().and_then(|ty| ty.name.as_deref()), Some("Parser"));
    assert_eq!(parser.type_info().unwrap().resolution, TypeResolution::Inferred);

    let count = find_symbol(&run.children, SymbolKind::LocalVariable, "count");
    assert_eq!(count.type_info().and_then(|ty| ty.name.as_deref()), Some("usize"));
    assert_eq!(count.type_info().unwrap().resolution, TypeResolution::Declared);
}

#[test]
fn python_annotations_and_simple_constructor_inference_are_retained() {
    let source = r#"
class Result:
    pass

def process(value: int, name: str) -> Result:
    count: int = 0
    result = Result()
    return result
"#;
    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.py", source).unwrap();
    let process = find_symbol(&document.outline().symbols, SymbolKind::Function, "process");
    let info = process.function_info().expect("function info");
    assert_eq!(info.return_type.name.as_deref(), Some("Result"));
    assert_eq!(info.parameters[0].type_info.name.as_deref(), Some("int"));
    assert_eq!(info.parameters[1].type_info.name.as_deref(), Some("str"));

    let count = find_symbol(&process.children, SymbolKind::LocalVariable, "count");
    assert_eq!(count.type_info().and_then(|ty| ty.name.as_deref()), Some("int"));

    let result = find_symbol(&process.children, SymbolKind::LocalVariable, "result");
    assert_eq!(result.type_info().and_then(|ty| ty.name.as_deref()), Some("Result"));
    assert_eq!(result.type_info().unwrap().resolution, TypeResolution::Inferred);
}

#[test]
fn pascal_function_and_local_types_are_retained() {
    let source = r#"
unit Demo;
interface
function Add(A, B: Integer): Integer;
implementation
function Add(A, B: Integer): Integer;
var
  ResultValue: Integer;
begin
  ResultValue := A + B;
  Add := ResultValue;
end;
end.
"#;
    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.pas", source).unwrap();
    let add = document
        .outline()
        .symbols
        .iter()
        .find(|symbol| symbol.kind == SymbolKind::Function && symbol.body_span.is_some())
        .expect("definition");
    let info = add.function_info().expect("function info");
    assert_eq!(info.return_type.name.as_deref(), Some("Integer"));
    assert_eq!(info.parameters.len(), 2);
    assert_eq!(info.parameters[0].type_info.name.as_deref(), Some("Integer"));

    let local = find_symbol(&add.children, SymbolKind::LocalVariable, "ResultValue");
    assert_eq!(local.type_info().and_then(|ty| ty.name.as_deref()), Some("Integer"));
}

#[test]
fn symbol_details_enum_is_populated_for_variables() {
    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.py", "VALUE: int = 3\n").unwrap();
    let value = find_symbol(&document.outline().symbols, SymbolKind::Constant, "VALUE");
    assert!(matches!(value.details, SymbolDetails::Variable(_)));
}
