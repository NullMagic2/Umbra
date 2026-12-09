# Umbra 0.2.1 — first Windows build corrections

This compatibility pass is based on the first real Windows/MSVC `build.bat` output from 0.2.0. That build reported 51 compile errors and 574 mostly repetitive Rust-2024 FFI warnings.

## windows-rs 0.62 corrections

- Moved generic edit-control messages (`EM_SETSEL`, `EM_REPLACESEL`, `EM_GETFIRSTVISIBLELINE`, `EM_LINESCROLL`) to `Win32::UI::Controls`.
- Moved RichEdit-specific messages and formatting constants to `Win32::UI::Controls::RichEdit`.
- Updated `CHARFORMAT2W` access to use the inherited `Base` (`CHARFORMATW`) fields.
- Treated `SCF_SELECTION` and locally defined checkbox style/state values as primitive constants rather than tuple structs.
- Moved accelerator flags (`FCONTROL`, `FSHIFT`, `FVIRTKEY`) to `WindowsAndMessaging`.
- Imported `EnableWindow` and `SetFocus` from `Input::KeyboardAndMouse` and `UpdateWindow` from `Graphics::Gdi`.
- Enabled `Win32_UI_Shell_Common`, required by `SHBrowseForFolderW`, `SHGetPathFromIDListW`, and `BROWSEINFOW`.
- Updated the folder picker to the fixed 260-wide-character buffer required by the generated `SHGetPathFromIDListW` binding and releases the returned PIDL.
- Uses the standard numeric `CF_UNICODETEXT` clipboard format identifier instead of importing it from the wrong module.
- Replaced the removed `Error::from_win32()` constructor with `Error::from_thread()`.
- Restored the required `PWSTR` import used by tab item text after import cleanup.

## Rust correctness fixes

- Settings loading now converts JSON parsing to `Option` before falling back to the legacy-settings parser, removing the `Result`/`Option` mismatch.
- Initial untitled-document creation stores `next_id()` before borrowing the document vector, removing the double mutable borrow.
- Single replacement stores the regex match bounds before moving the source string, removing the move-while-borrowed error.

## Warning containment

`src/interface/windows/` is the explicit unsafe Win32 FFI boundary. The Rust-2024 `unsafe_op_in_unsafe_fn` lint is allowed at that module boundary so hundreds of repetitive FFI warnings do not hide actionable build errors. This does not broaden unsafe code into the platform-neutral editor/application modules.

## Verification

All textual patterns corresponding to the supplied 0.2.0 error set are absent after the patch, and required windows-rs features/import locations are present. Cargo/rustc are not installed in the packaging environment, so the next authoritative check is to run `build.bat` on Windows and inspect any second-pass diagnostics.
