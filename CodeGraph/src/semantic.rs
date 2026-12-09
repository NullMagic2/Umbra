use crate::{DependencyEdge, DependencyOrigin, LanguageId, ModuleOutline, Result};

/// Optional high-precision dependency provider.
///
/// A host can bridge Clang, rust-analyzer, Pyright, debugger observations, or
/// another semantic engine through this trait. The core crate stays small and
/// none of those tools become mandatory dependencies.
pub trait SemanticProvider: Send + Sync {
    fn language(&self) -> LanguageId;

    /// Return dependency edges using symbol IDs from `outline`.
    ///
    /// Providers should normally set `origin` to `Semantic` or `Runtime`.
    fn analyze(&self, source: &str, outline: &ModuleOutline) -> Result<Vec<DependencyEdge>>;
}

/// Convenience helper for providers that produce semantic edges.
pub fn mark_semantic(mut edges: Vec<DependencyEdge>) -> Vec<DependencyEdge> {
    for edge in &mut edges {
        edge.origin = DependencyOrigin::Semantic;
    }
    edges
}
