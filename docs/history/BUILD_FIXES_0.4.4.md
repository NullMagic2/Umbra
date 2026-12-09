# Umbra Rust 0.4.4 build fixes

This patch fixes the splitter-related windows-rs 0.62.2 compile errors introduced in 0.4.3.

- Import `InvalidateRect` from `windows::Win32::Graphics::Gdi`.
- Import `SetCapture` and `ReleaseCapture` from `windows::Win32::UI::Input::KeyboardAndMouse`.
- Pass `Some(cursor)` to `SetCursor`, matching the 0.62.2 signature.
- Preserve the project-tree and dual draggable splitter implementation from 0.4.3.

No behavioral fallback or removal of the splitter feature was used; this is an API-binding correction only.
