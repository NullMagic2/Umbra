use crate::{analyze_basic_imports, analyze_basic_references, ImportDependency, LanguageId, ModuleOutline, Result};

/// Parser interface implemented once per supported language.
///
/// A parser returns structure only. Source bodies remain in `SourceDocument`
/// until a caller explicitly loads a symbol.
pub trait LanguageParser: Send + Sync {
    fn language(&self) -> LanguageId;
    fn extensions(&self) -> &'static [&'static str];
    fn parse(&self, source: &str) -> Result<ModuleOutline>;

    /// Collect reference candidates used to build symbol dependency edges.
    /// Custom parsers may override this when a language needs more precise
    /// name resolution; the default is intentionally lightweight.
    fn analyze_dependencies(&self, source: &str, outline: &mut ModuleOutline) -> Result<()> {
        let language = outline.language.clone();
        analyze_basic_references(&language, source, outline);
        Ok(())
    }

    /// Convert raw imports/includes collected by the parser into project-level
    /// module targets. Override this for a custom language's import syntax.
    fn analyze_imports(&self, imports: &[String]) -> Vec<ImportDependency> {
        analyze_basic_imports(&self.language(), imports)
    }
}
