use thiserror::Error;

/// Errors returned by source parsing/editing and binary analysis.
#[derive(Debug, Error)]
pub enum Error {
    #[error("no parser is registered for language '{0}'")]
    UnsupportedLanguage(String),

    #[error("could not determine the language for '{0}'")]
    UnknownFileType(String),

    #[error("failed to configure the {language} parser: {message}")]
    ParserSetup {
        language: String,
        message: String,
    },

    #[error("the parser did not return a syntax tree")]
    ParseCancelled,

    #[error("symbol '{0}' was not found")]
    SymbolNotFound(String),

    #[error("symbol '{0}' has no separately addressable body")]
    BodyUnavailable(String),

    #[error("symbol '{symbol}' is a {actual}, not {expected}")]
    UnexpectedSymbolKind {
        symbol: String,
        expected: &'static str,
        actual: &'static str,
    },

    #[error("parser returned an invalid UTF-8 byte range")]
    InvalidSourceRange,

    #[error("could not read '{path}': {message}")]
    Io { path: String, message: String },

    #[error("could not parse binary: {0}")]
    BinaryParse(String),

    #[error("binary architecture is not supported: {0}")]
    UnsupportedBinaryArchitecture(String),
}

pub type Result<T> = std::result::Result<T, Error>;
