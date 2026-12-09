//! `codegraph` turns source files and executable binaries into compact symbol and dependency graphs.
//!
//! The library is designed for selective analysis: callers can inspect an outline first, then
//! load only the source body, disassembly, or dependency information that becomes relevant.
//!
//! Built-in source parsers are provided for C, C++, Rust, Pascal, and Python. The first binary
//! backend handles PE32/PE32+ x86 and x86-64 images. New source languages and binary backends
//! can be added without changing the shared symbol/dependency model.

pub mod binary;

mod dependency;
mod document;
mod error;
mod language;
mod hierarchy;
mod outline;
mod parser;
mod project;
mod registry;
mod semantic;

pub mod languages;

pub use dependency::{
    analyze_basic_imports, analyze_basic_references, DependencyEdge, DependencyGraph, DependencyKind,
    DependencyOrigin, DependencyTarget, DispatchKind, ImportDependency, Resolution, SymbolReference,
};
pub use document::{LoadMode, LoadedSymbol, SourceDocument};
pub use error::{Error, Result};
pub use language::LanguageId;
pub use hierarchy::{
    CallDirection, CallHierarchyNode, ExportPhase, ExportProgress, FunctionLocation, FunctionSelector,
};
pub use outline::{
    FunctionInfo, ModuleOutline, ParameterInfo, SourceSpan, Symbol, SymbolAddress, SymbolDetails, SymbolId,
    SymbolKind, TypeInfo, TypeResolution, VariableInfo,
};
pub use parser::LanguageParser;
pub use project::{
    CrossModuleDependencyEdge, ModuleDependencyEdge, ProjectIndex, ProjectModule,
};
pub use registry::ParserRegistry;
pub use semantic::{mark_semantic, SemanticProvider};
