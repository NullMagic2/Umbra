# Umbra 0.4.3 — project tree and draggable splitters

The native Windows workspace now has three independently useful regions:

- **Project tree** on the left. It is backed by the CodeGraph project configuration, respects enabled roots and exclusions, lazily expands folders, and opens files on double-click. When no project has been configured, it uses the active document's parent directory as a temporary navigation root.
- **Editor** in the center.
- **Umbra Agent** on the right.

Both vertical separators are interactive. Drag the left separator to resize the project tree and the right separator to resize the agent panel. Widths are stored as 96-DPI logical units while the application is running, so monitor-DPI changes do not distort the requested proportions. Minimum editor/project/agent widths are enforced and the existing responsive agent controls continue to compress/wrap when horizontal space becomes limited.

`View > Toggle project tree` (`Ctrl+B`) hides or restores the sidebar.

Preferences is now explicitly exposed as **Tools > Preferences…** (`Ctrl+,`). The Tools menu also contains **CodeGraph Project…** and **New from Boilerplate…**.
