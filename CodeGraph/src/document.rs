use crate::{DependencyEdge, Error, LanguageId, LanguageParser, ModuleOutline, Result, SemanticProvider, SourceSpan, SymbolId, SymbolKind};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Which portion of a selected symbol should be exposed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadMode {
    /// Entire declaration/definition, including its body.
    Full,
    /// Only the body (`{ ... }`, Python block, Pascal `begin ... end`, etc.).
    Body,
}

/// Source returned after a deliberate symbol load.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoadedSymbol {
    pub id: SymbolId,
    pub name: String,
    pub kind: SymbolKind,
    pub span: SourceSpan,
    pub source: String,
}

/// Parsed source file with private source text and a compact public outline.
///
/// Edits always trigger a full reparse. For an AI editing workflow this is
/// simpler and safer than keeping stale byte ranges after a replacement.
pub struct SourceDocument {
    parser: Arc<dyn LanguageParser>,
    source: String,
    outline: ModuleOutline,
    semantic_providers: Vec<Arc<dyn SemanticProvider>>,
}

impl SourceDocument {
    pub(crate) fn new(
        parser: Arc<dyn LanguageParser>,
        semantic_providers: Vec<Arc<dyn SemanticProvider>>,
        source: String,
    ) -> Result<Self> {
        let mut outline = parser.parse(&source)?;
        // Assign structural IDs before dependency analysis so lightweight
        // method resolution can use the owning class/impl of a routine.
        outline.rebuild_ids();
        parser.analyze_dependencies(&source, &mut outline)?;
        let imports = parser.analyze_imports(&outline.imports);
        outline.rebuild_dependencies_with_imports(imports);
        apply_semantic_providers(&semantic_providers, &source, &mut outline)?;
        Ok(Self {
            parser,
            source,
            outline,
            semantic_providers,
        })
    }

    pub fn language(&self) -> LanguageId {
        self.parser.language()
    }

    pub fn outline(&self) -> &ModuleOutline {
        &self.outline
    }

    /// Resolved symbols used by `id`, without loading any source bodies.
    pub fn dependencies_of(&self, id: &SymbolId) -> Vec<&DependencyEdge> {
        self.outline.dependencies.dependencies_of(id)
    }

    /// Symbols in this module that use `id`, without loading their bodies.
    pub fn dependents_of(&self, id: &SymbolId) -> Vec<&DependencyEdge> {
        self.outline.dependencies.dependents_of(id)
    }

    /// Functions/methods/constructors called by the selected symbol.
    pub fn calls_of(&self, id: &SymbolId) -> Vec<&DependencyEdge> {
        self.outline.dependencies.calls_of(id)
    }

    /// Call edges that can reach the selected symbol.
    pub fn callers_of(&self, id: &SymbolId) -> Vec<&DependencyEdge> {
        self.outline.dependencies.callers_of(id)
    }

    /// Compact dependency summary for one symbol. This does not load source.
    pub fn dependency_text(&self, id: &SymbolId) -> String {
        self.outline.dependencies.to_text_for(id)
    }

    /// Borrow the exact source text for any symbol in this source document.
    ///
    /// For functions this returns the complete declaration/definition, for a
    /// class/struct/enum it returns the complete type declaration including its
    /// body, and for a typedef/type alias it returns the complete alias
    /// declaration. No source text is copied.
    pub fn source_for_symbol(&self, id: &SymbolId) -> Result<&str> {
        let symbol = self.symbol(id)?;
        self.slice(symbol.span)
    }

    /// Borrow only the separately addressable body of a symbol.
    ///
    /// This is mainly useful for functions/methods and compound type
    /// declarations. Symbols such as typedefs normally do not have a body and
    /// return [`Error::BodyUnavailable`].
    pub fn body_source_for_symbol(&self, id: &SymbolId) -> Result<&str> {
        let symbol = self.symbol(id)?;
        let span = symbol
            .body_span
            .ok_or_else(|| Error::BodyUnavailable(id.0.clone()))?;
        self.slice(span)
    }

    /// Borrow the complete source declaration/definition for a callable.
    ///
    /// Accepted kinds are functions, methods, procedures, constructors, and
    /// destructors. The kind is validated so an AI-facing tool cannot
    /// accidentally request a variable or type through the callable API.
    pub fn source_for_callable(&self, id: &SymbolId) -> Result<&str> {
        let symbol = self.symbol(id)?;
        if !symbol.kind.is_callable() || symbol.kind == SymbolKind::ImportedFunction {
            return Err(Error::UnexpectedSymbolKind {
                symbol: id.0.clone(),
                expected: "a source callable",
                actual: symbol.kind.label(),
            });
        }
        self.slice(symbol.span)
    }

    /// Borrow the complete source declaration for a custom type.
    ///
    /// This covers classes, structs, enums, traits/interfaces, and aliases such
    /// as C/C++ `typedef` or Rust `type` declarations.
    pub fn source_for_type(&self, id: &SymbolId) -> Result<&str> {
        let symbol = self.symbol(id)?;
        if !symbol.kind.is_type_definition() {
            return Err(Error::UnexpectedSymbolKind {
                symbol: id.0.clone(),
                expected: "a type definition",
                actual: symbol.kind.label(),
            });
        }
        self.slice(symbol.span)
    }

    /// Borrow the complete declaration for a class specifically.
    pub fn source_for_class(&self, id: &SymbolId) -> Result<&str> {
        let symbol = self.symbol(id)?;
        if symbol.kind != SymbolKind::Class {
            return Err(Error::UnexpectedSymbolKind {
                symbol: id.0.clone(),
                expected: "a class",
                actual: symbol.kind.label(),
            });
        }
        self.slice(symbol.span)
    }

    /// Deliberately expose one selected symbol as an owned value.
    ///
    /// Existing callers can keep using this method. New read-only integrations
    /// should prefer the borrowed `source_for_*` helpers above to avoid an
    /// unnecessary allocation.
    pub fn load_symbol(&self, id: &SymbolId, mode: LoadMode) -> Result<LoadedSymbol> {
        let symbol = self.symbol(id)?;
        let span = self.span_for_mode(symbol, id, mode)?;

        let source = self.slice(span)?.to_owned();
        Ok(LoadedSymbol {
            id: symbol.id.clone(),
            name: symbol.name.clone(),
            kind: symbol.kind,
            span,
            source,
        })
    }

    /// Replace exactly one symbol and immediately rebuild the outline.
    pub fn replace_symbol(
        &mut self,
        id: &SymbolId,
        replacement: &str,
    ) -> Result<&ModuleOutline> {
        let span = self
            .outline
            .find(id)
            .map(|symbol| symbol.span)
            .ok_or_else(|| Error::SymbolNotFound(id.0.clone()))?;

        self.replace_span(span, replacement)?;
        Ok(&self.outline)
    }

    /// Delete exactly one symbol and immediately rebuild the outline.
    pub fn delete_symbol(&mut self, id: &SymbolId) -> Result<&ModuleOutline> {
        let span = self
            .outline
            .find(id)
            .map(|symbol| symbol.span)
            .ok_or_else(|| Error::SymbolNotFound(id.0.clone()))?;

        self.replace_span(span, "")?;
        Ok(&self.outline)
    }

    /// Obtain the complete edited file for saving. AI-facing tools normally
    /// should prefer `outline()` and the selective `source_for_*` methods.
    pub fn source(&self) -> &str {
        &self.source
    }

    pub fn into_source(self) -> String {
        self.source
    }

    fn symbol(&self, id: &SymbolId) -> Result<&crate::Symbol> {
        self.outline
            .find(id)
            .ok_or_else(|| Error::SymbolNotFound(id.0.clone()))
    }

    fn span_for_mode(
        &self,
        symbol: &crate::Symbol,
        id: &SymbolId,
        mode: LoadMode,
    ) -> Result<SourceSpan> {
        match mode {
            LoadMode::Full => Ok(symbol.span),
            LoadMode::Body => symbol
                .body_span
                .ok_or_else(|| Error::BodyUnavailable(id.0.clone())),
        }
    }

    fn replace_span(&mut self, span: SourceSpan, replacement: &str) -> Result<()> {
        if span.start_byte > span.end_byte
            || span.end_byte > self.source.len()
            || !self.source.is_char_boundary(span.start_byte)
            || !self.source.is_char_boundary(span.end_byte)
        {
            return Err(Error::InvalidSourceRange);
        }

        // Parse the edited copy before committing it. A custom parser can
        // reject input, and the document should not be left half-updated.
        let mut edited = self.source.clone();
        edited.replace_range(span.start_byte..span.end_byte, replacement);

        let mut outline = self.parser.parse(&edited)?;
        outline.rebuild_ids();
        self.parser.analyze_dependencies(&edited, &mut outline)?;
        let imports = self.parser.analyze_imports(&outline.imports);
        outline.rebuild_dependencies_with_imports(imports);
        apply_semantic_providers(&self.semantic_providers, &edited, &mut outline)?;

        self.source = edited;
        self.outline = outline;
        Ok(())
    }

    fn slice(&self, span: SourceSpan) -> Result<&str> {
        if span.start_byte > span.end_byte
            || span.end_byte > self.source.len()
            || !self.source.is_char_boundary(span.start_byte)
            || !self.source.is_char_boundary(span.end_byte)
        {
            return Err(Error::InvalidSourceRange);
        }
        Ok(&self.source[span.start_byte..span.end_byte])
    }
}


fn apply_semantic_providers(
    providers: &[Arc<dyn SemanticProvider>],
    source: &str,
    outline: &mut ModuleOutline,
) -> Result<()> {
    for provider in providers {
        let edges = provider.analyze(source, outline)?;
        outline.dependencies.merge_edges(edges);
    }
    Ok(())
}
