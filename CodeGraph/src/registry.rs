use crate::languages::{CParser, CppParser, PascalParser, PythonParser, RustParser};
use crate::{Error, LanguageId, LanguageParser, Result, SemanticProvider, SourceDocument};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

/// Registry of language parsers and file extensions.
///
/// Downstream crates can replace or add languages simply by registering
/// another `LanguageParser` implementation.
pub struct ParserRegistry {
    parsers: HashMap<LanguageId, Arc<dyn LanguageParser>>,
    extensions: HashMap<String, LanguageId>,
    semantic_providers: HashMap<LanguageId, Vec<Arc<dyn SemanticProvider>>>,
}

impl ParserRegistry {
    /// Registry containing the built-in C, C++, Rust, Pascal, and Python parsers.
    pub fn new() -> Self {
        let mut registry = Self::empty();
        registry.register(CParser);
        registry.register(CppParser);
        registry.register(RustParser);
        registry.register(PascalParser);
        registry.register(PythonParser);
        registry
    }

    pub fn with_defaults() -> Self {
        Self::new()
    }

    /// Empty registry for applications that want to supply every parser themselves.
    pub fn empty() -> Self {
        Self {
            parsers: HashMap::new(),
            extensions: HashMap::new(),
            semantic_providers: HashMap::new(),
        }
    }

    pub fn register<P>(&mut self, parser: P)
    where
        P: LanguageParser + 'static,
    {
        self.register_arc(Arc::new(parser));
    }

    pub fn register_arc(&mut self, parser: Arc<dyn LanguageParser>) {
        let language = parser.language();
        for extension in parser.extensions() {
            self.extensions
                .insert(normalize_extension(extension), language.clone());
        }
        self.parsers.insert(language, parser);
    }


    /// Register an optional semantic dependency provider for one language.
    /// Multiple providers may be layered; later, more authoritative edges
    /// replace matching lightweight edges.
    pub fn register_semantic_provider<P>(&mut self, provider: P)
    where
        P: SemanticProvider + 'static,
    {
        self.register_semantic_provider_arc(Arc::new(provider));
    }

    pub fn register_semantic_provider_arc(&mut self, provider: Arc<dyn SemanticProvider>) {
        self.semantic_providers
            .entry(provider.language())
            .or_default()
            .push(provider);
    }

    /// Map or override one file extension. This is useful for ambiguous
    /// extensions such as `.h`, which defaults to C in the built-in registry.
    pub fn map_extension(&mut self, extension: &str, language: LanguageId) {
        self.extensions
            .insert(normalize_extension(extension), language);
    }

    pub fn parse_path(
        &self,
        path: impl AsRef<Path>,
        source: impl Into<String>,
    ) -> Result<SourceDocument> {
        let path = path.as_ref();
        let extension = path
            .extension()
            .and_then(|value| value.to_str())
            .map(normalize_extension)
            .ok_or_else(|| Error::UnknownFileType(path.display().to_string()))?;

        let language = self
            .extensions
            .get(&extension)
            .ok_or_else(|| Error::UnknownFileType(path.display().to_string()))?;

        self.parse_as(language, source)
    }

    pub fn parse_as(
        &self,
        language: &LanguageId,
        source: impl Into<String>,
    ) -> Result<SourceDocument> {
        let parser = self
            .parsers
            .get(language)
            .cloned()
            .ok_or_else(|| Error::UnsupportedLanguage(language.to_string()))?;

        let providers = self
            .semantic_providers
            .get(language)
            .cloned()
            .unwrap_or_default();

        SourceDocument::new(parser, providers, source.into())
    }

    pub fn language_for_path(&self, path: impl AsRef<Path>) -> Option<LanguageId> {
        let extension = path
            .as_ref()
            .extension()?
            .to_str()
            .map(normalize_extension)?;
        self.extensions.get(&extension).cloned()
    }
}

impl Default for ParserRegistry {
    fn default() -> Self {
        Self::new()
    }
}

fn normalize_extension(extension: &str) -> String {
    extension.trim_start_matches('.').to_ascii_lowercase()
}
