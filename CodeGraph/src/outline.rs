use crate::{DependencyGraph, ImportDependency, LanguageId, SymbolReference};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;

/// Stable-enough identifier for a symbol inside the current parse.
///
/// IDs are based on the structural path, for example:
/// `class:Editor/method:save`. Duplicate names receive `#2`, `#3`, ...
/// suffixes. After an edit the file is reparsed and callers should use the
/// newly returned outline.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SymbolId(pub String);

impl SymbolId {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for SymbolId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for SymbolId {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl fmt::Display for SymbolId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Byte and line range of one source construct.
///
/// Byte offsets are half-open (`start_byte..end_byte`). Line numbers are
/// one-based and inclusive for display purposes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceSpan {
    pub start_byte: usize,
    pub end_byte: usize,
    pub start_line: usize,
    pub end_line: usize,
}

impl SourceSpan {
    pub fn new(start_byte: usize, end_byte: usize, start_line: usize, end_line: usize) -> Self {
        Self {
            start_byte,
            end_byte,
            start_line,
            end_line,
        }
    }

    /// File-byte range used by binary symbols. Binary locations do not have
    /// meaningful source lines, so both line values are zero.
    pub fn binary(start_byte: usize, end_byte: usize) -> Self {
        Self::new(start_byte, end_byte, 0, 0)
    }

    pub(crate) fn from_node(node: tree_sitter::Node<'_>) -> Self {
        Self {
            start_byte: node.start_byte(),
            end_byte: node.end_byte(),
            start_line: node.start_position().row + 1,
            end_line: node.end_position().row + 1,
        }
    }
}

/// Optional virtual/file address attached to a symbol recovered from a binary.
/// Source-language symbols leave this unset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SymbolAddress {
    /// Preferred runtime virtual address (image base + RVA for PE images).
    pub virtual_address: u64,
    /// Relative virtual address inside the image when the format provides one.
    pub rva: u64,
    /// Offset in the file backing this symbol, when it can be mapped.
    pub file_offset: Option<u64>,
}

impl SymbolAddress {
    pub fn new(virtual_address: u64, rva: u64, file_offset: Option<u64>) -> Self {
        Self {
            virtual_address,
            rva,
            file_offset,
        }
    }
}

/// Language-neutral kinds used in the compact outline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolKind {
    GlobalVariable,
    LocalVariable,
    Constant,
    Function,
    /// Callable imported through a binary image's import table.
    ImportedFunction,
    Method,
    Procedure,
    Constructor,
    Destructor,
    Class,
    Struct,
    Enum,
    Trait,
    Interface,
    Impl,
    Namespace,
    Module,
    TypeAlias,
    Field,
    Property,
}


/// Where a symbol's type information came from.
///
/// The distinction matters for dynamic languages and for lightweight parsing:
/// callers can prefer declared/semantic types while still using weaker inferred
/// types as hints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TypeResolution {
    Declared,
    Inferred,
    Semantic,
    Runtime,
    Unknown,
}

impl Default for TypeResolution {
    fn default() -> Self {
        Self::Unknown
    }
}

/// Type attached to a variable, parameter, field, or return value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TypeInfo {
    pub name: Option<String>,
    pub resolution: TypeResolution,
}

impl TypeInfo {
    pub fn declared(name: impl Into<String>) -> Self {
        Self {
            name: Some(name.into()),
            resolution: TypeResolution::Declared,
        }
    }

    pub fn inferred(name: impl Into<String>) -> Self {
        Self {
            name: Some(name.into()),
            resolution: TypeResolution::Inferred,
        }
    }

    pub fn unknown() -> Self {
        Self::default()
    }

    pub fn display_name(&self) -> &str {
        self.name.as_deref().unwrap_or("unknown")
    }
}

/// One function/method parameter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParameterInfo {
    pub name: String,
    pub type_info: TypeInfo,
}

impl ParameterInfo {
    pub fn new(name: impl Into<String>, type_info: TypeInfo) -> Self {
        Self {
            name: name.into(),
            type_info,
        }
    }
}

/// Structured information for a callable. `signature` on [`Symbol`] remains
/// the exact compact source declaration used for display.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct FunctionInfo {
    pub return_type: TypeInfo,
    pub parameters: Vec<ParameterInfo>,
}

/// Structured information for a variable-like symbol.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct VariableInfo {
    pub type_info: TypeInfo,
}

/// Language-neutral extra information attached to a symbol.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum SymbolDetails {
    #[default]
    None,
    Function(FunctionInfo),
    Variable(VariableInfo),
    TypeAlias { target_type: TypeInfo },
}

impl SymbolKind {
    /// True for symbols that can be invoked as routines.
    ///
    /// This includes imported binary functions for graph/navigation purposes.
    /// `SourceDocument::source_for_callable()` separately rejects imports,
    /// because they have no source declaration in the current document.
    pub fn is_callable(self) -> bool {
        matches!(
            self,
            Self::Function
                | Self::ImportedFunction
                | Self::Method
                | Self::Procedure
                | Self::Constructor
                | Self::Destructor
        )
    }

    /// True for declarations that define or alias a user-visible type.
    ///
    /// This includes C/C++ typedefs (`TypeAlias`), Rust type aliases, classes,
    /// structs, enums, traits, and interfaces.
    pub fn is_type_definition(self) -> bool {
        matches!(
            self,
            Self::Class
                | Self::Struct
                | Self::Enum
                | Self::Trait
                | Self::Interface
                | Self::TypeAlias
        )
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::GlobalVariable => "global",
            Self::LocalVariable => "local",
            Self::Constant => "const",
            Self::Function => "function",
            Self::ImportedFunction => "import",
            Self::Method => "method",
            Self::Procedure => "procedure",
            Self::Constructor => "constructor",
            Self::Destructor => "destructor",
            Self::Class => "class",
            Self::Struct => "struct",
            Self::Enum => "enum",
            Self::Trait => "trait",
            Self::Interface => "interface",
            Self::Impl => "impl",
            Self::Namespace => "namespace",
            Self::Module => "module",
            Self::TypeAlias => "type",
            Self::Field => "field",
            Self::Property => "property",
        }
    }
}

/// One item in a module outline.
///
/// `signature` is intentionally compact and never contains the function body.
/// `span` is kept so the source can later be loaded or edited precisely.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Symbol {
    pub id: SymbolId,
    pub name: String,
    pub kind: SymbolKind,
    pub signature: String,
    pub span: SourceSpan,
    pub body_span: Option<SourceSpan>,
    /// Runtime/file address for symbols recovered from a binary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<SymbolAddress>,
    /// Structured callable/variable/type information used without loading the
    /// symbol body. Older/custom parsers may leave this as `None`.
    #[serde(default)]
    pub details: SymbolDetails,
    /// Names used by this declaration/definition. These are resolved after
    /// structural IDs are assigned and are not rendered in the compact tree.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub references: Vec<SymbolReference>,
    pub children: Vec<Symbol>,
}

impl Symbol {
    pub fn new(
        name: impl Into<String>,
        kind: SymbolKind,
        signature: impl Into<String>,
        span: SourceSpan,
        body_span: Option<SourceSpan>,
        children: Vec<Symbol>,
    ) -> Self {
        Self {
            id: SymbolId(String::new()),
            name: name.into(),
            kind,
            signature: signature.into(),
            span,
            body_span,
            address: None,
            details: SymbolDetails::None,
            references: Vec::new(),
            children,
        }
    }

    pub fn with_function_info(mut self, info: FunctionInfo) -> Self {
        self.details = SymbolDetails::Function(info);
        self
    }

    pub fn with_address(mut self, address: SymbolAddress) -> Self {
        self.address = Some(address);
        self
    }

    pub fn set_function_info(&mut self, info: FunctionInfo) {
        self.details = SymbolDetails::Function(info);
    }

    pub fn with_variable_type(mut self, type_info: TypeInfo) -> Self {
        self.details = SymbolDetails::Variable(VariableInfo { type_info });
        self
    }

    pub fn with_type_alias_target(mut self, target_type: TypeInfo) -> Self {
        self.details = SymbolDetails::TypeAlias { target_type };
        self
    }

    pub fn function_info(&self) -> Option<&FunctionInfo> {
        match &self.details {
            SymbolDetails::Function(info) => Some(info),
            _ => None,
        }
    }

    pub fn variable_info(&self) -> Option<&VariableInfo> {
        match &self.details {
            SymbolDetails::Variable(info) => Some(info),
            _ => None,
        }
    }

    pub fn type_info(&self) -> Option<&TypeInfo> {
        match &self.details {
            SymbolDetails::Variable(info) => Some(&info.type_info),
            SymbolDetails::TypeAlias { target_type } => Some(target_type),
            _ => None,
        }
    }

    pub fn find(&self, id: &SymbolId) -> Option<&Symbol> {
        if &self.id == id {
            return Some(self);
        }
        self.children.iter().find_map(|child| child.find(id))
    }
}

/// Compact structural representation of one source module.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModuleOutline {
    pub language: LanguageId,
    pub imports: Vec<String>,
    pub symbols: Vec<Symbol>,
    /// Tree-sitter can recover from malformed code. We retain the useful
    /// outline and expose whether recovery was needed.
    pub has_syntax_errors: bool,
    /// Resolved dependency information. It is rebuilt after every parse/edit.
    #[serde(default)]
    pub dependencies: DependencyGraph,
}

impl ModuleOutline {
    pub fn new(language: LanguageId) -> Self {
        Self {
            language,
            imports: Vec::new(),
            symbols: Vec::new(),
            has_syntax_errors: false,
            dependencies: DependencyGraph::default(),
        }
    }

    pub fn find(&self, id: &SymbolId) -> Option<&Symbol> {
        self.symbols.iter().find_map(|symbol| symbol.find(id))
    }

    /// Assign readable structural IDs after a parser has built the tree.
    pub fn rebuild_ids(&mut self) {
        assign_ids_in_scope(&mut self.symbols, "");
    }

    /// Rebuild symbol and import dependency edges from parser-collected references.
    pub fn rebuild_dependencies(&mut self) {
        self.dependencies = DependencyGraph::build(self);
    }

    /// Rebuild dependencies using import targets supplied by a parser.
    pub fn rebuild_dependencies_with_imports(&mut self, imports: Vec<ImportDependency>) {
        self.dependencies = DependencyGraph::build_with_imports(self, imports);
    }

    /// Finalize a parser-produced outline before it is exposed to callers.
    pub fn finalize(&mut self) {
        self.rebuild_ids();
        self.rebuild_dependencies();
    }

    /// Human-readable tree intended to be cheap enough for an AI prompt.
    /// Local variables are retained in the outline but omitted here so merely
    /// viewing a module does not expand every function's implementation detail.
    pub fn to_text_tree(&self) -> String {
        self.render_text_tree(false)
    }

    /// Detailed structural tree including local variables. Useful for source
    /// browsers and demos after a caller has intentionally chosen more detail.
    pub fn to_text_tree_with_locals(&self) -> String {
        self.render_text_tree(true)
    }

    fn render_text_tree(&self, include_locals: bool) -> String {
        let mut out = format!("{} module", self.language);
        if self.has_syntax_errors {
            out.push_str("  [syntax recovery used]");
        }

        if !self.imports.is_empty() {
            out.push_str("\nimports: ");
            out.push_str(&self.imports.join(", "));
        }

        let visible: Vec<&Symbol> = self
            .symbols
            .iter()
            .filter(|symbol| include_locals || symbol.kind != SymbolKind::LocalVariable)
            .collect();
        for (index, symbol) in visible.iter().enumerate() {
            render_symbol(
                &mut out,
                symbol,
                "",
                index + 1 == visible.len(),
                include_locals,
            );
        }
        out
    }
}

fn assign_ids_in_scope(symbols: &mut [Symbol], parent: &str) {
    let mut counts: HashMap<String, usize> = HashMap::new();

    for symbol in symbols {
        let base_name = format!("{}:{}", symbol.kind.label(), clean_id_part(&symbol.name));
        let count = counts.entry(base_name.clone()).or_insert(0);
        *count += 1;

        let local = if *count == 1 {
            base_name
        } else {
            format!("{}#{}", base_name, count)
        };

        let full = if parent.is_empty() {
            local
        } else {
            format!("{parent}/{local}")
        };

        symbol.id = SymbolId(full.clone());
        assign_ids_in_scope(&mut symbol.children, &full);
    }
}

fn clean_id_part(name: &str) -> String {
    name.trim().replace('/', "_")
}

fn render_symbol(
    out: &mut String,
    symbol: &Symbol,
    prefix: &str,
    last: bool,
    include_locals: bool,
) {
    out.push('\n');
    out.push_str(prefix);
    out.push_str(if last { "└─ " } else { "├─ " });
    out.push_str(&symbol.signature);
    out.push_str("  [");
    out.push_str(&symbol.id.0);
    out.push(']');

    let mut child_prefix = String::with_capacity(prefix.len() + 3);
    child_prefix.push_str(prefix);
    child_prefix.push_str(if last { "   " } else { "│  " });

    let visible: Vec<&Symbol> = symbol
        .children
        .iter()
        .filter(|child| include_locals || child.kind != SymbolKind::LocalVariable)
        .collect();
    for (index, child) in visible.iter().enumerate() {
        render_symbol(
            out,
            child,
            &child_prefix,
            index + 1 == visible.len(),
            include_locals,
        );
    }
}
