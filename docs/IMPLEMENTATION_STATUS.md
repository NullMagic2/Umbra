# Feature map

Where each feature lives in the source. Paths are relative to `src/`; the user interface is in `interface/wx/`.

| Feature | Main implementation |
|---|---|
| Syntax highlighting and themes | `syntax.rs`, `theme_store.rs`, `interface/wx/editor.rs` |
| Find and replace | `app.rs`, `interface/wx/dialogs.rs` |
| Smart indentation, navigation, bracket matching | `editor_logic.rs`, `interface/wx/editor.rs` |
| Line numbers | Scintilla margin, set up in `interface/wx/editor.rs` |
| Preferences and theme editor | `settings.rs`, `interface/wx/dialogs.rs` |
| Boilerplate generator | `boilerplate.rs`, `interface/wx/dialogs.rs` |
| Menus and shortcuts | `interface/wx/menu.rs` |
| Project definition and project tree | `project.rs`, `interface/wx/project_tree.rs` |
| Structural indexing | `codegraph_service.rs`, the `CodeGraph/` crate |
| Encodings, line endings, external changes | `document.rs` |
| Session reopening and recovery snapshots | `session.rs` |
| Interface languages | `i18n.rs` |
| Model providers, streaming, cancellation | `agent.rs` |
| Conversation history and context fitting | `agent.rs`, `context_window.rs` |
| Selection actions (explain, refactor, fix, document) | `agent.rs`, `interface/wx/selection_toolbar.rs` |
| Agent tools: files, commands, edits | `tools.rs`, `interface/wx/main_window.rs` |
| Agent tools: compile, debug, profile | `devtools.rs` |
| Agent tools: archives, web, external GUI programs | `archive_tools.rs`, `web.rs`, `gui_app.rs`, `wayland_input.rs` |
| Tool modes, permissions, folder grants | `settings.rs`, `directory_access.rs` |
| Milestone progress window | `milestone_progress.rs`, `interface/wx/progress_view.rs` |
| Validation criteria and findings | `validation.rs`, `interface/wx/validation_panel.rs` |
| Workflow reports | `reports.rs`, `interface/wx/report_view.rs` |
| Project embeddings and knowledge base | `embeddings.rs`, `knowledge.rs` |
| Assistant panel | `interface/wx/agent_panel.rs` |

## Design points worth knowing

### One text model, one offset convention

Documents are stored with LF line endings and addressed by UTF-8 byte offsets, which is also what the Scintilla editor uses. The original line-ending style and encoding are remembered and restored on save.

### Indexing does not run on every keystroke

Edits update the document and its recovery snapshot at once. CodeGraph is refreshed from the open buffers before an operation that needs it, and full project indexing runs on a worker thread.

### Selection actions never change code silently

Refactor, fix and document produce a proposed replacement. Umbra shows it as a diff, checks that the selection has not changed in the meantime, and applies it only when accepted.

### Agent edits are real and reversible

`edit_module` changes the open editor buffer and saves the file, so commands and builds see the change. Each edit can be undone and redone from the editor. `write_file` writes to disk and refreshes any open tab for that file.

### The user decides what the agent may do

Tools can be off, ask before each call, or run automatically. Each group of tools has its own switch, and changing files outside the open project requires a folder grant, for one task or remembered per project.

### The interface thread owns the interface

Model discovery, requests, indexing and highlighting run on worker threads and hand their results back to the interface thread.

## Tests

`cargo test` runs the unit tests. Tests that need a window or a running model server are marked ignored; the README shows how to run them.
