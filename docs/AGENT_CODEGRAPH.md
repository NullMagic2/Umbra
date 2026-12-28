# What the assistant can see and do

Umbra gives the model structure first and text second. Instead of sending whole files, it offers tools that return outlines, single symbols and relationships, and the model asks for what it needs.

## How context reaches the model

1. Umbra indexes the project with CodeGraph. Supported languages are Rust, Python, C, C++ and Pascal.
2. Open buffers are indexed from memory before a request, so unsaved text is what the model sees.
3. The system prompt lists the indexed modules. The user turn carries the working folder, open files, the active file's outline and the current selection.
4. Everything else is fetched through tools.

For a known definition, call `codegraph_get_symbol` with the project-relative path and exact name. Otherwise use the outline or search to identify the symbol, then fetch its source or relationships.

## CodeGraph tools

These are always available, even with other tools switched off.

| Tool | Returns |
|---|---|
| `codegraph_get_symbol` | One definition by file path and name, or matching IDs and locations for ambiguous names. |
| `codegraph_open_file` | Indexes one file on demand and returns its outline with symbol IDs. |
| `codegraph_project_overview` | Indexed modules, 50 per page. |
| `codegraph_module_outline` | The symbol tree of one module. |
| `codegraph_search_symbols` | Symbols matching a name or signature, with file and line range. |
| `codegraph_symbol_source` | The exact source of one symbol, with a file and line citation. |
| `codegraph_dependencies` | Incoming and outgoing relationships of a symbol. |
| `codegraph_dependencies_at_depth` | Callers or callees at an exact distance, paginated. |
| `codegraph_focus` | A symbol's source with its direct callers and callees. |
| `codegraph_types` | Type definitions across the project or one module. |
| `codegraph_compare_types` | Differences between type definitions. |

When a project is indexed the model also gets `research_tool` (a focused question answered by an isolated worker), `trace_tool` (a bounded dependency trace) and `check_memory` (a memory and lifetime review of one symbol).

## Other tools

Offered only when the tool mode is not Off and the matching permission is on.

| Permission | Tools |
|---|---|
| Files | `read_file`, `write_file`, `list_directory`, `inspect_archive`, `extract_archive`, `create_archive`, `delete_path` |
| Commands | `run_command` |
| Editor control | `edit_module`, `control_app`, `take_screenshot` |
| Build tools | `toolchains`, `compile`, `debug`, `profile` |
| Internet | `web_search`, `fetch_url` |
| GUI control | `gui_app` |

Independent tools include `update_progress` (milestone status), `validate_tool` (project validation criteria), `generate_report` (a workflow report), and, when enabled in Preferences, `project_semantic_search`, `project_exact_search` and the `knowledge_*` documentation lookups.

## Rules the tools follow

- **Reading.** For indexed source, `read_file` returns an outline by default. Ranges of up to 60 lines return text. Wider or open-ended ranges return matching symbol names and line numbers when available. For exact text across multiple definitions, set `raw: true` with explicit line bounds. The configured read limit still applies. Unsupported and symbol-free files fall back to bounded text.
- **Editing.** `edit_module` changes a line range and `write_file` replaces a document. Both update the editor and index. Check `saved` and `unsaved` before relying on the disk version. The saving preference applies to every model. Manual saving is the default. Ask before saving lets the user decide on each edit.
- **Builds.** When saving is manual or requires a prompt, builds leave pending tabs alone. Commands and build tools see only the disk version.
- **Commands.** `run_command` runs in the open project by default. Other folders are chosen by an ID returned from `list_directory` or `request_directory_access`.
- **Folders outside the project.** Changing files there needs `request_directory_access`, which asks the user. A refusal must be respected.
- **Manual mode.** Every tool call is shown for approval first; edits are shown as a diff.
- **Tool results are the record.** Umbra passes each result to the model unchanged and shows its outcome in the transcript.
