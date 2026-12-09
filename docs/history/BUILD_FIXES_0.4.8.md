# Umbra Rust 0.4.8 build fix

This maintenance release fixes the Windows font-enumeration build failure seen with `windows` / windows-rs 0.62.x.

## Changes

- `TEXTMETRICW::tmPitchAndFamily` is a typed `TMPF_FLAGS` value in windows-rs 0.62.x. The fixed-width-font filter now masks and compares using `TMPF_FLAGS` rather than integer literals.
- Removed the unused `SetFocus` import from `main_window.rs`.
- No UI or behavior was removed. The font picker still filters variable-pitch fonts and keeps fixed-width faces, matching the intended Python picker behavior.
