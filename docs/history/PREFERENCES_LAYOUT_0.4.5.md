# Umbra Rust 0.4.5 — Preferences layout parity

The native Windows Preferences dialog now follows the original Python Umbra `SettingsWindow` / `SmartSyntaxTab` layout instead of presenting every setting in one flat form.

## General settings tab

- `Indentation Behavior` group
  - Use Spaces
  - Number of spaces (1–16)
  - Use Tabs
  - Disable Smart Indent
- `Editor display` group
  - Show line numbers
  - Max recent files (0 = Off)
- `Local AI and session` group
  - Unsloth Studio URL
  - Tool rounds
  - Temperature
  - Reopen previous session
  - Recovery snapshots
  - Detect external file changes

The third group is Rust-specific; it is deliberately separated so it does not disturb the original Python General-settings alignment.

## Syntax highlighting tab

- `Language selection` group across the top
  - Available modules
  - Visual theme
  - Save as theme…
  - Delete theme
- Three-column content row matching Python's 2:1:1 proportions
  - `Core attributes`
  - `Element styles`
  - `Language Keywords`
- Revert settings / Save as defaults centered below the content row
- OK / Cancel remain dialog-level actions

Theme names are requested by the Save-as-theme prompt, as in the Python workflow, rather than occupying a permanent field in the form.

All geometry remains expressed in 96-DPI logical pixels and is scaled by the existing PerMonitorV2 DPI layer.
