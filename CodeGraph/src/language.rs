use serde::{Deserialize, Serialize};
use std::fmt;

/// Identifier used by the parser registry.
///
/// `Custom` keeps the public API extensible without forcing every downstream
/// language into this crate's enum.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LanguageId {
    C,
    Cpp,
    Rust,
    Pascal,
    Python,
    Custom(String),
}

impl LanguageId {
    pub fn as_str(&self) -> &str {
        match self {
            Self::C => "c",
            Self::Cpp => "cpp",
            Self::Rust => "rust",
            Self::Pascal => "pascal",
            Self::Python => "python",
            Self::Custom(name) => name.as_str(),
        }
    }
}

impl fmt::Display for LanguageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
