use codegraph::{
    ExportPhase, FunctionLocation, FunctionSelector, ParserRegistry, ProjectIndex, Symbol, SymbolKind,
};

fn find_function<'a>(symbols: &'a [Symbol], name: &str) -> &'a Symbol {
    for symbol in symbols {
        if matches!(
            symbol.kind,
            SymbolKind::Function
                | SymbolKind::Method
                | SymbolKind::Procedure
                | SymbolKind::Constructor
                | SymbolKind::Destructor
        ) && symbol.name == name
        {
            return symbol;
        }
        if let Some(found) = find_optional(&symbol.children, name) {
            return found;
        }
    }
    panic!("missing function {name}");
}

fn find_optional<'a>(symbols: &'a [Symbol], name: &str) -> Option<&'a Symbol> {
    for symbol in symbols {
        if matches!(
            symbol.kind,
            SymbolKind::Function
                | SymbolKind::Method
                | SymbolKind::Procedure
                | SymbolKind::Constructor
                | SymbolKind::Destructor
        ) && symbol.name == name
        {
            return Some(symbol);
        }
        if let Some(found) = find_optional(&symbol.children, name) {
            return Some(found);
        }
    }
    None
}

#[test]
fn call_hierarchy_is_recursive_and_cycle_safe() {
    let source = r#"
def start():
    middle()

def middle():
    finish()

def finish():
    start()
"#;
    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.py", source).unwrap();
    let start = find_function(&document.outline().symbols, "start");

    let mut index = ProjectIndex::new();
    index.upsert("demo.py", &document);

    let hierarchy = index.call_hierarchy("demo.py", &start.id).unwrap();
    assert_eq!(hierarchy.children.len(), 1);
    let middle = &hierarchy.children[0];
    assert_eq!(middle.children.len(), 1);
    let finish = &middle.children[0];
    assert_eq!(finish.children.len(), 1);
    assert!(finish.children[0].recursive);
}

#[test]
fn caller_hierarchy_walks_back_to_roots() {
    let source = r#"
def first():
    second()

def second():
    third()

def third():
    return 3
"#;
    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.py", source).unwrap();
    let third = find_function(&document.outline().symbols, "third");

    let mut index = ProjectIndex::new();
    index.upsert("demo.py", &document);

    let hierarchy = index.caller_hierarchy("demo.py", &third.id).unwrap();
    assert_eq!(hierarchy.children.len(), 1);
    assert_eq!(hierarchy.children[0].children.len(), 1);
}

#[test]
fn function_selector_supports_prefix_and_multiple_patterns() {
    assert!(FunctionSelector::new("s*").matches("save"));
    assert!(!FunctionSelector::new("s*").matches("load"));
    assert!(FunctionSelector::new("save*;load*").matches("load_file"));
    assert!(FunctionSelector::new("*parse*").matches("try_parse_file"));
}

#[test]
fn exported_function_report_keeps_tree_notation() {
    let source = r#"
def start():
    step()

def step():
    return 1
"#;
    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.py", source).unwrap();
    let mut index = ProjectIndex::new();
    index.upsert("demo.py", &document);

    let report = index.export_functions_text(&FunctionSelector::new("s*"));
    assert!(report.contains("def start():"));
    assert!(report.contains("CALLS"));
    assert!(report.contains("└─"));
}


#[test]
fn progress_export_reports_graph_and_rendering_phases() {
    let source = r#"
def start():
    step()

def step():
    return 1
"#;
    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.py", source).unwrap();
    let mut index = ProjectIndex::new();
    index.upsert("demo.py", &document);

    let mut phases = Vec::new();
    let report = index.export_functions_text_with_progress(
        &FunctionSelector::all(),
        |progress| phases.push(progress.phase),
    );

    assert!(report.contains("Functions: 2"));
    assert!(phases.contains(&ExportPhase::BuildingGraph));
    assert!(phases.contains(&ExportPhase::RenderingFunctions));
}

#[test]
fn selected_function_export_uses_exact_location() {
    let source = r#"
def start():
    step()

def step():
    return 1
"#;
    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.py", source).unwrap();
    let start = find_function(&document.outline().symbols, "start");
    let mut index = ProjectIndex::new();
    index.upsert("demo.py", &document);

    let location = FunctionLocation::new("demo.py", start.id.clone());
    let report = index.export_function_text(&location).unwrap();

    assert!(report.contains("Selected function"));
    assert!(report.contains("Functions: 1"));
    assert!(report.contains("def start():"));
}


#[test]
fn export_all_reuses_subtrees_across_function_sections() {
    let source = r#"
def alpha():
    shared()

def beta():
    shared()

def shared():
    leaf()

def leaf():
    return 1
"#;
    let registry = ParserRegistry::new();
    let document = registry.parse_path("demo.py", source).unwrap();
    let mut index = ProjectIndex::new();
    index.upsert("demo.py", &document);

    let report = index.export_functions_text(&FunctionSelector::all());
    assert!(report.contains("[already expanded]"));
    assert!(report.contains("def alpha():"));
    assert!(report.contains("def beta():"));
}
