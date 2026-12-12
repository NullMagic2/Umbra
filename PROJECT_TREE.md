# Project tree

```text
Umbra/
|
|-- Cargo.toml                     Package manifest for both platforms and local crates.
|-- LICENSE                        MIT license.
|-- README.md                      What Umbra is, how to build it and how to connect a model.
|-- PROJECT_TREE.md                This map.
|-- build.sh                       Linux: runs the tests, builds the release binary, publishes ./umbra-code-editor.
|-- build_deb.sh                   Linux: builds and packages an Ubuntu/Debian .deb.
|-- clean_build.sh                 Linux: removes the build cache and the executable.
|-- build.bat                      Windows: tests, release build, copies themes and resources beside the EXE.
|
|-- Adapters/
|   `-- Qwen4/                     Optional LoRA adapter for Qwen4-35B-A3B (GGUF).
|
|-- HexTk/                         Bundled Linux toolkit and relinking notes in UMBRA.md.
|-- HarfRust/                      Patched text shaping library supplied with HexTk.
|-- bitflags/                      Local version used by HarfRust.
|-- CodeGraph/                     Structural source indexer, an independent crate (MIT).
|   |-- src/                       Parsers, outlines, symbols, dependency and project graph.
|   |-- src/languages/             Rust, Python, C, C++ and Pascal front ends.
|   |-- tests/                     CodeGraph's own tests.
|   `-- demo/                      Small demo program and sample sources.
|
|-- docs/
|   |-- umbra-interface.png        Screenshot used by the README.
|   |-- IMPLEMENTATION_STATUS.md   Feature-to-module map.
|   |-- AGENT_CODEGRAPH.md         The tools the assistant can call and the rules they follow.
|   |-- THEME_ARCHITECTURE.md      Theme file layout and resolution order.
|   |-- PORTING_NOTES.md           Why the Rust design differs from the original Python editor.
|   `-- history/                   Release notes for the retired Win32 interface (0.2 to 0.4).
|
|-- resources/
|   |-- linux/                     Desktop launcher entry.
|   `-- windows/                   Icon and application manifest.
|
|-- scripts/                       Helper scripts for local embedding and ChromaDB setups.
|
|-- syntax_highlight_modules/      Language definitions and themes, shipped beside the executable.
|   |-- <language>.json            One definition per language.
|   |-- themes/                    Named themes, some grouped by language.
|   |-- alternate_themes/          Extra named themes.
|   `-- color_override/            Non-destructive overrides written by Preferences.
|
`-- src/
    |-- main.rs                    Process start: loads the application model and opens the window.
    |
    |   Editor core (no UI types)
    |-- app.rs                     Application model: open documents, save, search, session, index handoff.
    |-- document.rs                Text, encodings, line endings, dirty state, disk-change tracking.
    |-- editor_logic.rs            Indentation, selection transforms, navigation, unified diff.
    |-- syntax.rs                  Tokenizers and the background highlighting workers.
    |-- theme_store.rs             Theme discovery, resolution, overrides, save and delete.
    |-- settings.rs                User settings, defaults and migration of older settings files.
    |-- session.rs                 Session reopening, recovery snapshots, config directory.
    |-- project.rs                 Project definition: folders, files, recursion, exclusions.
    |-- boilerplate.rs             Language boilerplate templates.
    |-- i18n.rs                    Interface strings: English, Portuguese, Spanish, Greek.
    |
    |   Project understanding
    |-- codegraph_service.rs       Indexing, snapshots and the bounded queries offered to the assistant.
    |-- embeddings.rs              Optional project embeddings and hybrid search.
    |-- knowledge.rs               Optional local ChromaDB documentation lookups.
    |-- reports.rs                 Workflow reports: generation, storage, HTML rendering.
    |-- validation.rs              Validation criteria and findings.
    |
    |   Assistant
    |-- agent.rs                   Model client, streaming, the tool loop, prompts, conversation history.
    |-- context_window.rs          Fits each request to the loaded model's context size.
    |-- milestone_progress.rs      The progress tool's data and validation.
    |-- tools.rs                   File, command, edit, screenshot and editor-control tools.
    |-- directory_access.rs        Per-project grants for folders outside the project.
    |-- devtools.rs                Compile, debug, profile and toolchain detection.
    |-- archive_tools.rs           Inspect, extract, create archives; delete paths (archive_helper.py).
    |-- web.rs                     Web search and page fetching.
    |-- gui_app.rs                 Launching and driving external GUI programs.
    |-- wayland_input.rs           Pointer and keyboard injection backends on Linux.
    |
    `-- interface/
        |-- mod.rs                 Front end entry point.
        |-- hex/                   Linux HexTk window, editor, assistant and dialogs.
        `-- wx/                    Windows wxDragon interface.
            |-- mod.rs             Shared palette, helpers, window capture.
            |-- main_window.rs     Main frame, layout, command routing, bridge between agent tools and the UI.
            |-- editor.rs          Scintilla editor setup, styling, selection helpers.
            |-- tabs.rs            Editor tab strip.
            |-- menu.rs            Menus and command identifiers.
            |-- project_tree.rs    Project tree with folders, files and symbols.
            |-- agent_panel.rs     Assistant panel: transcript, streaming, tool notes, attachments.
            |-- selection_toolbar.rs  Floating action bar over the editor.
            |-- validation_panel.rs   Findings list.
            |-- progress_view.rs   Milestone progress popup.
            |-- report_view.rs     Workflow report window.
            |-- dialogs.rs         Preferences, find and replace, project manager, boilerplate, diff confirmation.
            `-- text_undo.rs       Undo and redo for plain text boxes.
```
