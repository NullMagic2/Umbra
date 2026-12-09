# Umbra 0.4.2 — DPI and Python theme parity

## DPI correction

0.4.2 makes DPI scaling an explicit runtime behavior instead of relying only on the external manifest.

- Calls `SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)` before the main HWND is created.
- Keeps shell geometry in 96-DPI logical pixels and scales it with `GetDpiForWindow` at the HWND boundary.
- Caches the Segoe UI Variable Text UI font per monitor DPI.
- Handles `WM_DPICHANGED` in the main window, accepts the suggested Windows rectangle, reapplies DPI-specific fonts, and reflows controls.
- Scales Preferences, CodeGraph Project, Boilerplate Generator, Find/Replace, agent controls, and text prompt geometry from the owning HWND's DPI.
- Keeps theme font sizes as Python-Umbra logical pixel sizes and converts them to RichEdit twips consistently.

## Python Preferences/theme settings ported

The native Rust Preferences window now exposes the theme settings present in the Python `settings_window.py` / `general_settings_tab.py` implementation:

- Language and visual-theme selection (`Default` plus named themes).
- Save current appearance as a named theme and delete a named theme.
- Editor font face and editor font size (4–100 px).
- Editor background and text colors.
- Editor font bold and italic.
- Line-number foreground/background colors.
- Line-number bold and italic.
- AI-panel foreground color and font size (4–100 px).
- AI-panel bold and italic.
- Max AI output tokens (256–32768).
- Arbitrary lexer element selection and per-element color editing.
- Primary and secondary keyword lists.
- Non-destructive `color_override/` editing.
- Revert current override.
- Save current override into the language default / active theme.
- Python-style smart indentation: off, tabs, or 1–16 spaces.
- Show line numbers.
- Max recent files, including 0 = Off, with the Python limit of 10.

The external directory structure remains compatible with Python Umbra:

```
syntax_highlight_modules/
├── plain_text.json
├── alternate_themes/
├── color_override/
└── themes/<language>/
```

Unknown JSON properties and unknown lexer-item properties remain preserved by the Rust serializer.

## Theme application

Theme keyword slots `0` and `1` now supplement the Rust tokenization engine, so keyword edits in Preferences affect highlighting rather than only being persisted to JSON. Python lexer `items` are mapped to the closest semantic RichEdit token class while the original item and `lexer_type` data remain intact in JSON.
