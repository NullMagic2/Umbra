//! Built-in language parsers.
//!
//! Each language lives in its own module. Shared Tree-sitter mechanics are
//! intentionally kept in `common`; language-specific node interpretation stays
//! local to the parser that understands it.

mod c;
mod common;
mod cpp;
mod pascal;
mod python;
mod rust;

pub use c::CParser;
pub use cpp::CppParser;
pub use pascal::PascalParser;
pub use python::PythonParser;
pub use rust::RustParser;
