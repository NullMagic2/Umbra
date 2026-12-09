use codegraph::{DependencyEdge, DependencyKind, DependencyOrigin, DependencyTarget, DispatchKind, LanguageId, LoadMode, ParserRegistry, Resolution, SemanticProvider, Symbol, SymbolId, SymbolKind};

fn contains_symbol(symbols: &[Symbol], kind: SymbolKind, name: &str) -> bool {
    symbols.iter().any(|symbol| {
        (symbol.kind == kind && symbol.name == name)
            || contains_symbol(&symbol.children, kind, name)
    })
}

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

fn targets(edge: &codegraph::DependencyEdge, id: &SymbolId) -> bool {
    edge.target.symbol() == Some(id) || edge.candidates.iter().any(|candidate| candidate == id)
}

#[test]
fn detects_builtin_languages() {
    let registry = ParserRegistry::new();
    assert_eq!(registry.language_for_path("main.c"), Some(LanguageId::C));
    assert_eq!(registry.language_for_path("main.cpp"), Some(LanguageId::Cpp));
    assert_eq!(registry.language_for_path("main.rs"), Some(LanguageId::Rust));
    assert_eq!(registry.language_for_path("main.pas"), Some(LanguageId::Pascal));
    assert_eq!(registry.language_for_path("main.py"), Some(LanguageId::Python));
}

#[test]
fn can_override_an_ambiguous_extension() {
    let mut registry = ParserRegistry::new();
    assert_eq!(registry.language_for_path("thing.h"), Some(LanguageId::C));
    registry.map_extension("h", LanguageId::Cpp);
    assert_eq!(registry.language_for_path("thing.h"), Some(LanguageId::Cpp));
}

#[test]
fn parses_c_structure() {
    let source = r#"
#include <stdio.h>

int retry_limit = 3;
int parse_line(const char *line);

struct Config {
    int retries;
};

int add(int a, int b) {
    return a + b;
}
"#;
    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.c", source).unwrap();
    let outline = document.outline();

    assert_eq!(outline.imports.len(), 1);
    assert!(contains_symbol(&outline.symbols, SymbolKind::GlobalVariable, "retry_limit"));
    assert!(contains_symbol(&outline.symbols, SymbolKind::Function, "parse_line"));
    assert!(contains_symbol(&outline.symbols, SymbolKind::Struct, "Config"));
    assert!(contains_symbol(&outline.symbols, SymbolKind::Field, "retries"));
    assert!(contains_symbol(&outline.symbols, SymbolKind::Function, "add"));
    assert!(!outline.to_text_tree().contains("return a + b"));
}

#[test]
fn parses_cpp_class_tree() {
    let source = r#"
#include <string>

class Greeter {
public:
    void greet() {
        message = "hello";
    }
private:
    std::string message;
};

int version = 1;
"#;
    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.cpp", source).unwrap();
    let outline = document.outline();

    assert!(contains_symbol(&outline.symbols, SymbolKind::Class, "Greeter"));
    assert!(contains_symbol(&outline.symbols, SymbolKind::Method, "greet"));
    assert!(contains_symbol(&outline.symbols, SymbolKind::GlobalVariable, "version"));
}

#[test]
fn parses_rust_impl_tree() {
    let source = r#"
use std::path::Path;

const RETRIES: usize = 3;

struct App {
    retries: usize,
}

impl App {
    fn run(&self) -> usize {
        RETRIES
    }
}

fn main() {}
"#;
    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.rs", source).unwrap();
    let outline = document.outline();

    assert!(contains_symbol(&outline.symbols, SymbolKind::Constant, "RETRIES"));
    assert!(contains_symbol(&outline.symbols, SymbolKind::Struct, "App"));
    assert!(contains_symbol(&outline.symbols, SymbolKind::Field, "retries"));
    assert!(contains_symbol(&outline.symbols, SymbolKind::Method, "run"));
    assert!(contains_symbol(&outline.symbols, SymbolKind::Function, "main"));
}

#[test]
fn parses_pascal_unit_tree() {
    let source = r#"
unit Demo;

interface

var
  Count: Integer;

procedure Run;

type
  TWorker = class
  public
    procedure Work;
  end;

implementation

procedure Run;
begin
  Count := Count + 1;
end;

procedure TWorker.Work;
begin
end;

end.
"#;
    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.pas", source).unwrap();
    let outline = document.outline();

    assert!(contains_symbol(&outline.symbols, SymbolKind::GlobalVariable, "Count"));
    assert!(contains_symbol(&outline.symbols, SymbolKind::Procedure, "Run"));
    assert!(contains_symbol(&outline.symbols, SymbolKind::Class, "TWorker"));
    assert!(contains_symbol(&outline.symbols, SymbolKind::Method, "Work"));
}

#[test]
fn parses_python_and_edits_one_function() {
    let source = r#"
RETRIES = 3
name = "demo"

def add(a: int, b: int) -> int:
    return a + b

class Worker:
    def run(self):
        return add(1, 2)
"#;
    let registry = ParserRegistry::new();
    let mut document = registry.parse_path("demo.py", source).unwrap();

    assert!(contains_symbol(document.outline().symbols.as_slice(), SymbolKind::Constant, "RETRIES"));
    assert!(contains_symbol(document.outline().symbols.as_slice(), SymbolKind::GlobalVariable, "name"));
    assert!(contains_symbol(document.outline().symbols.as_slice(), SymbolKind::Method, "run"));

    let add_id = find_symbol(&document.outline().symbols, SymbolKind::Function, "add")
        .id
        .clone();
    let loaded = document.load_symbol(&add_id, LoadMode::Full).unwrap();
    assert!(loaded.source.contains("return a + b"));
    assert!(!loaded.source.contains("class Worker"));

    document
        .replace_symbol(
            &add_id,
            "def add(a: int, b: int) -> int:\n    return a - b",
        )
        .unwrap();
    assert!(document.source().contains("return a - b"));

    let new_add_id = find_symbol(&document.outline().symbols, SymbolKind::Function, "add")
        .id
        .clone();
    document.delete_symbol(&new_add_id).unwrap();
    assert!(!document.source().contains("def add"));
    assert!(document.source().contains("class Worker"));
}

#[test]
fn builds_c_symbol_dependencies() {
    let source = r#"
int limit = 3;

int helper(int value) {
    return value + 1;
}

int run(void) {
    return helper(limit);
}
"#;
    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.c", source).unwrap();
    let run = find_symbol(&document.outline().symbols, SymbolKind::Function, "run");
    let helper = find_symbol(&document.outline().symbols, SymbolKind::Function, "helper");
    let limit = find_symbol(&document.outline().symbols, SymbolKind::GlobalVariable, "limit");
    let deps = document.dependencies_of(&run.id);

    assert!(deps.iter().any(|edge| targets(edge, &helper.id)));
    assert!(deps.iter().any(|edge| targets(edge, &limit.id)));
}

#[test]
fn builds_cpp_method_dependencies() {
    let source = r#"
int retry_limit = 2;
int helper() { return 1; }

class Worker {
public:
    int run() {
        return helper() + retry_limit;
    }
};
"#;
    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.cpp", source).unwrap();
    let run = find_symbol(&document.outline().symbols, SymbolKind::Method, "run");
    let helper = find_symbol(&document.outline().symbols, SymbolKind::Function, "helper");
    let deps = document.dependencies_of(&run.id);

    assert!(deps.iter().any(|edge| targets(edge, &helper.id)));
}

#[test]
fn builds_rust_symbol_dependencies() {
    let source = r#"
const RETRIES: usize = 3;
fn helper() -> usize { 1 }
fn run() -> usize { helper() + RETRIES }
"#;
    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.rs", source).unwrap();
    let run = find_symbol(&document.outline().symbols, SymbolKind::Function, "run");
    let helper = find_symbol(&document.outline().symbols, SymbolKind::Function, "helper");
    let retries = find_symbol(&document.outline().symbols, SymbolKind::Constant, "RETRIES");
    let deps = document.dependencies_of(&run.id);

    assert!(deps.iter().any(|edge| targets(edge, &helper.id)));
    assert!(deps.iter().any(|edge| targets(edge, &retries.id)));
}

#[test]
fn builds_pascal_symbol_dependencies() {
    let source = r#"
unit Demo;
interface
var Count: Integer;
procedure Helper;
procedure Run;
implementation
procedure Helper;
begin
end;
procedure Run;
begin
  Helper;
  Count := Count + 1;
end;
end.
"#;
    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.pas", source).unwrap();
    let run = document
        .outline()
        .symbols
        .iter()
        .filter(|symbol| symbol.name == "Run" && symbol.body_span.is_some())
        .next()
        .expect("Run definition");
    let count = find_symbol(&document.outline().symbols, SymbolKind::GlobalVariable, "Count");
    let deps = document.dependencies_of(&run.id);

    assert!(deps.iter().any(|edge| targets(edge, &count.id)));
}

#[test]
fn builds_python_symbol_dependencies() {
    let source = r#"
RETRIES = 3

def helper():
    return 1

def run():
    return helper() + RETRIES
"#;
    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.py", source).unwrap();
    let run = find_symbol(&document.outline().symbols, SymbolKind::Function, "run");
    let helper = find_symbol(&document.outline().symbols, SymbolKind::Function, "helper");
    let retries = find_symbol(&document.outline().symbols, SymbolKind::Constant, "RETRIES");
    let deps = document.dependencies_of(&run.id);

    assert!(deps.iter().any(|edge| targets(edge, &helper.id)));
    assert!(deps.iter().any(|edge| targets(edge, &retries.id)));
}

#[test]
fn resolves_project_module_and_cross_module_dependencies() {
    let registry = ParserRegistry::new();
    let a = registry
        .parse_path(
            "a.py",
            "import b\n\ndef run():\n    return b.helper()\n",
        )
        .unwrap();
    let b = registry
        .parse_path("b.py", "def helper():\n    return 42\n")
        .unwrap();

    let run_id = find_symbol(&a.outline().symbols, SymbolKind::Function, "run")
        .id
        .clone();
    let helper_id = find_symbol(&b.outline().symbols, SymbolKind::Function, "helper")
        .id
        .clone();

    let mut project = codegraph::ProjectIndex::new();
    project.upsert("a.py", &a);
    project.upsert("b.py", &b);

    assert!(project
        .module_dependencies("a.py")
        .iter()
        .any(|edge| edge.to_module == "b.py"));
    assert!(project
        .cross_dependencies_of("a.py", &run_id)
        .iter()
        .any(|edge| edge.to_module == "b.py" && edge.to_symbol == helper_id));
}

#[test]
fn dependency_graph_is_rebuilt_after_edit() {
    let source = "def helper():\n    return 1\n\ndef run():\n    return helper()\n";
    let registry = ParserRegistry::new();
    let mut document = registry.parse_path("demo.py", source).unwrap();

    let run_id = find_symbol(&document.outline().symbols, SymbolKind::Function, "run")
        .id
        .clone();
    let helper_id = find_symbol(&document.outline().symbols, SymbolKind::Function, "helper")
        .id
        .clone();
    assert!(document
        .dependencies_of(&run_id)
        .iter()
        .any(|edge| targets(edge, &helper_id)));

    document
        .replace_symbol(&run_id, "def run():\n    return 0")
        .unwrap();

    let new_run_id = find_symbol(&document.outline().symbols, SymbolKind::Function, "run")
        .id
        .clone();
    assert!(!document
        .dependencies_of(&new_run_id)
        .iter()
        .any(|edge| targets(edge, &helper_id)));
}


#[test]
fn classifies_reads_and_writes() {
    let source = r#"
int counter = 0;
void tick(void) {
    counter += 1;
}
"#;
    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.c", source).unwrap();
    let tick = find_symbol(&document.outline().symbols, SymbolKind::Function, "tick");
    let counter = find_symbol(&document.outline().symbols, SymbolKind::GlobalVariable, "counter");
    let deps = document.dependencies_of(&tick.id);

    assert!(deps.iter().any(|edge| {
        targets(edge, &counter.id) && edge.kind == DependencyKind::ReadWrite
    }));
}

#[test]
fn tracks_cpp_inheritance_and_virtual_candidates() {
    let source = r#"
class Shape {
public:
    virtual void draw() {}
};

class Circle : public Shape {
public:
    void draw() {}
};

void render(Shape* shape) {
    shape->draw();
}
"#;
    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.cpp", source).unwrap();
    let shape = find_symbol(&document.outline().symbols, SymbolKind::Class, "Shape");
    let circle = find_symbol(&document.outline().symbols, SymbolKind::Class, "Circle");
    let render = find_symbol(&document.outline().symbols, SymbolKind::Function, "render");

    assert!(document.dependencies_of(&circle.id).iter().any(|edge| {
        targets(edge, &shape.id) && edge.kind == DependencyKind::Inheritance
    }));

    let draw_call = document
        .dependencies_of(&render.id)
        .into_iter()
        .find(|edge| edge.kind == DependencyKind::MethodCall)
        .expect("render should call draw");
    assert_eq!(draw_call.dispatch, DispatchKind::Virtual);
    assert_eq!(draw_call.resolution, Resolution::Ambiguous);
    assert!(draw_call.candidates.len() >= 2);
}

#[test]
fn tracks_rust_trait_bounds_impls_and_trait_dispatch() {
    let source = r#"
trait Draw {
    fn draw(&self);
}

struct Circle;

impl Draw for Circle {
    fn draw(&self) {}
}

fn render<T: Draw>(value: &T) {
    value.draw();
}
"#;
    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.rs", source).unwrap();
    let draw_trait = find_symbol(&document.outline().symbols, SymbolKind::Trait, "Draw");
    let render = find_symbol(&document.outline().symbols, SymbolKind::Function, "render");
    let impl_symbol = document
        .outline()
        .symbols
        .iter()
        .find(|symbol| symbol.kind == SymbolKind::Impl)
        .expect("impl");

    assert!(document.dependencies_of(&render.id).iter().any(|edge| {
        targets(edge, &draw_trait.id) && edge.kind == DependencyKind::TraitBound
    }));
    assert!(document.dependencies_of(&impl_symbol.id).iter().any(|edge| {
        targets(edge, &draw_trait.id) && edge.kind == DependencyKind::Implementation
    }));
    assert!(document.dependencies_of(&render.id).iter().any(|edge| {
        edge.kind == DependencyKind::MethodCall && edge.dispatch == DispatchKind::Trait
    }));
}

#[test]
fn keeps_python_dispatch_dynamic_with_candidates() {
    let source = r#"
class File:
    def save(self):
        pass

class Database:
    def save(self):
        pass

def run(obj):
    obj.save()
"#;
    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.py", source).unwrap();
    let run = find_symbol(&document.outline().symbols, SymbolKind::Function, "run");
    let edge = document
        .dependencies_of(&run.id)
        .into_iter()
        .find(|edge| edge.kind == DependencyKind::MethodCall)
        .expect("dynamic save call");

    assert_eq!(edge.dispatch, DispatchKind::Dynamic);
    assert_eq!(edge.resolution, Resolution::Dynamic);
    assert!(matches!(edge.target, DependencyTarget::Name(_)));
    assert!(edge.candidates.len() >= 2);
}

#[test]
fn recognizes_c_function_pointer_calls_as_indirect() {
    let source = r#"
void handler(int value) {}
void (*callback)(int);

void configure(void) {
    callback = handler;
}

void run(void) {
    callback(1);
}
"#;
    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.c", source).unwrap();
    let callback = find_symbol(&document.outline().symbols, SymbolKind::GlobalVariable, "callback");
    let handler = find_symbol(&document.outline().symbols, SymbolKind::Function, "handler");
    let run = find_symbol(&document.outline().symbols, SymbolKind::Function, "run");
    let edge = document
        .dependencies_of(&run.id)
        .into_iter()
        .find(|edge| targets(edge, &callback.id))
        .expect("callback dependency");

    assert_eq!(edge.dispatch, DispatchKind::Indirect);
    assert!(edge.candidates.iter().any(|candidate| candidate == &handler.id));
}


struct ExactPythonProvider;

impl SemanticProvider for ExactPythonProvider {
    fn language(&self) -> LanguageId {
        LanguageId::Python
    }

    fn analyze(
        &self,
        _source: &str,
        _outline: &codegraph::ModuleOutline,
    ) -> codegraph::Result<Vec<DependencyEdge>> {
        Ok(vec![DependencyEdge {
            from: SymbolId::from("function:run"),
            target: DependencyTarget::Symbol(SymbolId::from("function:helper")),
            kind: DependencyKind::Call,
            dispatch: DispatchKind::Direct,
            resolution: Resolution::Exact,
            candidates: vec![SymbolId::from("function:helper")],
            type_arguments: Vec::new(),
            occurrences: 1,
            origin: DependencyOrigin::Semantic,
        }])
    }
}

#[test]
fn semantic_provider_can_add_exact_edges() {
    let mut registry = ParserRegistry::new();
    registry.register_semantic_provider(ExactPythonProvider);
    let document = registry
        .parse_path(
            "demo.py",
            "def helper():\n    return 1\n\ndef run():\n    return 0\n",
        )
        .unwrap();

    let run = find_symbol(&document.outline().symbols, SymbolKind::Function, "run");
    let helper = find_symbol(&document.outline().symbols, SymbolKind::Function, "helper");
    assert!(document.dependencies_of(&run.id).iter().any(|edge| {
        targets(edge, &helper.id)
            && edge.origin == DependencyOrigin::Semantic
            && edge.resolution == Resolution::Exact
    }));
}


#[test]
fn keeps_cpp_template_arguments_on_call_edges() {
    let source = r#"
template <typename T>
T first(T value) {
    return value;
}

int run() {
    return first<int>(1);
}
"#;
    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.cpp", source).unwrap();
    let run = find_symbol(&document.outline().symbols, SymbolKind::Function, "run");
    let first = find_symbol(&document.outline().symbols, SymbolKind::Function, "first");
    let edge = document
        .dependencies_of(&run.id)
        .into_iter()
        .find(|edge| targets(edge, &first.id))
        .expect("template call");

    assert_eq!(edge.kind, DependencyKind::Call);
    assert_eq!(edge.type_arguments, vec!["int"]);
    assert_eq!(edge.resolution, Resolution::Probable);
}

#[test]
fn keeps_rust_turbofish_arguments_on_call_edges() {
    let source = r#"
fn identity<T>(value: T) -> T {
    value
}

fn run() -> u32 {
    identity::<u32>(1)
}
"#;
    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.rs", source).unwrap();
    let run = find_symbol(&document.outline().symbols, SymbolKind::Function, "run");
    let identity = find_symbol(&document.outline().symbols, SymbolKind::Function, "identity");
    let edge = document
        .dependencies_of(&run.id)
        .into_iter()
        .find(|edge| targets(edge, &identity.id))
        .expect("generic call");

    assert_eq!(edge.kind, DependencyKind::Call);
    assert_eq!(edge.type_arguments, vec!["u32"]);
    assert_eq!(edge.resolution, Resolution::Probable);
}
