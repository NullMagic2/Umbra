# Porting notes: Python Umbra → Rust Umbra

## Defects found in the supplied Python source

The supplied top-level Python source was inspected before porting. These are concrete issues the Rust architecture avoids or fixes.

### 1. Current `main.py` is syntactically broken

At line 184 of the supplied `main.py`, a copy of `custom_dialogs.py` begins in the middle of `MainFrame.create_model_bar()` as:

```text
def # File: custom_dialogs.py
```

`python -m py_compile main.py` therefore fails immediately. The separate top-level modules are valid enough to recover the intended behavior, so the Rust port uses those responsibilities rather than copying the corrupt monolith.

### 2. Unsloth Studio is described as optional but is dereferenced unconditionally

`shared_variables.py` catches `ImportError` for `lmstudio` and explicitly says the text editor should remain usable without AI, but immediately afterwards executes `lms.list_downloaded_models('llm')`. If the import failed, `lms` is `None` and startup fails anyway.

**Rust fix:** model servers are looked for only after the window exists, on a worker thread. A failed connection changes the status text; it does not prevent editing files.

### 3. `model_combo` can be disabled before it exists

`MainFrame.create_model_bar()` calls `self.model_combo.Disable()` when no models are found, before constructing `self.model_combo` on the following line.

**Rust fix:** controls are created once when the window is built, then filled in or disabled as asynchronous results arrive.

### 4. Closing a tab can discard unsaved work

The supplied `on_close_tab()` deletes the selected page directly and creates a new empty page if necessary. There is no dirty check or save prompt.

**Rust fix:** documents track dirty state. Closing a dirty tab prompts Save / Don't Save / Cancel; exiting with dirty documents also requires confirmation.

### 5. Settings depend on the process working directory

The Python code sets `SETTINGS_FILE = "umbra_settings.json"`. Launching the application from another working directory can therefore load/create a different settings file.

**Rust fix:** settings are stored in the user's configuration folder: `~/.config/umbra` on Linux (or `$XDG_CONFIG_HOME/umbra`) and `%APPDATA%\Umbra` on Windows. A legacy working-directory file is migrated when appropriate.

### 6. The modeless Find/Replace window keeps a stale editor pointer

`FindReplaceWindow.__init__(parent, editor)` stores `self.editor`. If the user changes tabs while that modeless window remains open, operations can target the editor that was active when the window was created.

**Rust fix:** search operations belong to `AppModel` and resolve the active document when they run, so the dialog never holds on to a particular editor.

### 7. RAG exposes unrestricted file reading to the agent

`rag_tools.py::read_full_file()` accepts an agent-provided path and contains an explicit comment that the project-boundary security check is omitted.

**Rust fix:** code is looked up through CodeGraph by module and symbol. File tools exist, but they are governed by the tool mode and permissions the user sets, and changing anything outside the open project needs a folder grant that the user approves.

### 8. Whole-file line-ending churn on Windows is easy to introduce

An editor control can hand back text with different line endings from the file that was opened.

**Rust fix:** the document model normalizes text to LF internally, remembers the original convention, and restores LF or CRLF on save.

### 9. Network/model work should not own the GUI thread

The original implementation mixes wx events, threads, and ad-hoc asyncio loops across UI/AI modules.

**Rust fix:** model discovery, agent requests, indexing and highlighting run on worker threads. Results are handed back to the interface thread, which is the only one that touches the interface.

## Architectural decisions

### wxDragon for the interface

The first Rust versions drew the interface directly with Win32 and RichEdit, which tied the editor to Windows. The interface now uses wxDragon (wxWidgets), with Scintilla as the text editor, and runs on Linux and Windows. Only `src/interface/wx/` uses interface types; the editor core, the project model and the assistant have none. Notes from the Win32 period are in `docs/history/`.

### CodeGraph is the main source of code context

CodeGraph is kept in the repository under `CodeGraph/` and used as a path dependency. Umbra wraps it rather than exposing the whole library to the assistant; the wrapper offers a small set of bounded queries. Project embeddings and a ChromaDB knowledge base remain available as optional extras for search and documentation.

### No single object that owns everything

The main window owns the widgets and routes commands. It does not own document behavior, the project graph, settings storage or model requests; those stay in their own modules and can be tested without a window.
