# Umbra 0.3.1 build fix

The 0.3.0 theme-architecture snapshot contained four JSON fixtures in `src/theme_store.rs` written with `r#"..."#` raw strings. Theme colors such as `"#FFFFFF"` contain the exact `"#` terminator for a one-hash Rust raw string, so the Rust parser ended those literals early and reported a cascade of 14 syntax errors.

0.3.1 changes those fixtures to two-hash raw strings (`r##"..."##`). This preserves the JSON verbatim while allowing `"#RRGGBB"` color values inside it.

A source scan was also run across `src/**/*.rs` for other one-hash raw strings containing an internal `"#` terminator; none remain.
