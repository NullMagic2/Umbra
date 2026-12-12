//! Thread-safe lazy cells for cached font data.

pub(crate) type Once<T> = std::sync::OnceLock<T>;
