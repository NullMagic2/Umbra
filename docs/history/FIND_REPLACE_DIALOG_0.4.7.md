# Find and Replace popup — 0.4.7

Umbra's native Windows Find/Replace UI now follows the original Python `find_replace_window.py` structure instead of occupying a row inside the editor.

- Modeless owned popup titled **Find and Replace**.
- Single popup reused by Ctrl+F and Ctrl+H.
- Find, Replace, and Regex fields.
- Match Case, Whole Word, and Wildcards options.
- Find next, Replace, Replace all, and Cancel controls.
- Current editor selection pre-fills Find when the popup is opened.
- Regex and Find inputs remain mutually exclusive; enabling Wildcards clears Regex.
- Wildcards are translated to regex internally (`*` => `.*`, `?` => `.`).
- Python-style regex replacement backreferences such as `\\1` and `\\g<name>` are accepted and translated to the Rust regex replacement syntax.
- Operations are posted back to the main window and therefore always target the **currently active tab**, fixing the stale-editor behavior in the Python implementation when switching tabs while the dialog is open.
- Whole-word matching is handled by the platform-neutral `AppModel` search functions and is covered by a regression test.
