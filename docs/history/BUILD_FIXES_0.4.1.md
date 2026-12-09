# Umbra 0.4.1 — Windows owner-draw build fix

This patch fixes the four Rust compiler errors reported by the first 0.4.0 modern-UI build.

## Cause

`dialogs.rs` imported `windows::Win32::UI::WindowsAndMessaging::*` inside `prompt_proc`. That local wildcard import introduced the Win32 `BS_OWNERDRAW` constant as an `i32`, shadowing Umbra's module-level `u32` button-style constant. The mixed `u32 | i32` expression then failed with E0308/E0277.

## Fix

The prompt dialog now uses an unambiguous Umbra-owned `PROMPT_OWNERDRAW: u32` constant. Both OK and Cancel button style expressions remain entirely `u32`.

The Python-compatible theme tests in this branch already retain the corrected `r##"..."##` delimiters introduced after 0.3.0.
