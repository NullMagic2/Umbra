# Umbra 0.4.0 — native Windows visual modernization

This pass changes the actual `windows-rs` frontend rather than producing a design mockup.

## Shared style layer

`src/interface/windows/style.rs` owns the common shell typography and drawing rules. Native shell controls use Segoe UI Variable Text (with normal Windows font substitution when unavailable), Explorer common-control theming, and owner-drawn rounded buttons for primary/action controls.

## Black-area repaint fix

Top-level and custom dialog client areas explicitly paint the light application background on `WM_ERASEBKGND`. The dark editor remains independently theme-controlled by the syntax/theme subsystem. This prevents uncovered/resized client regions from retaining the black fallback areas visible in early native builds.

## Responsive layout

The main window measures the current client rectangle on every layout pass. The editor retains a usable minimum width, the agent pane grows/shrinks within bounds, provider text yields space before the model combo, agent actions wrap when required, and the prompt field receives remaining width after Ask/Stop. Status content is split between operational state and editor metadata.

## Windows resources

`resources/windows/umbra.ico` and `umbra-icon.png` contain the Umbra application mark. The runtime loads the ICO for the native window class. `umbra-code-editor.exe.manifest` enables Common Controls v6 and Per-Monitor-v2 DPI awareness when copied beside the release executable.

## Preferences and utility windows

Preferences, Find/Replace, CodeGraph Project, Boilerplate Generator, and the text prompt use the shared native style. Preferences also exposes arbitrary 1–16-space indentation widths and a Max Recent Files setting where `0` disables history.

## Build note

The packaging environment does not include Cargo/rustc. Run `build.bat` on Windows for the authoritative compile/test pass.
