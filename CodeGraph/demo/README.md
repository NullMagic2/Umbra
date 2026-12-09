# CodeGraph wxDragon demo

This is the native **Rust + wxDragon** browser for CodeGraph.


## v0.6.11 library update

The demo UI is unchanged. The embedded CodeGraph library now exposes selective source retrieval for functions/classes/custom types through the new `SourceDocument::source_for_*` APIs.

## v0.6.10 build fix

The export progress gauge now uses the wxDragon 0.9.18 builder API (`with_range(100)`), fixing the Windows compile error from v0.6.3.

## Open source or binaries

Use **Open File...** or **Open Directory...**. The demo accepts:

- C / C++
- Rust
- Pascal / Delphi / Free Pascal
- Python
- PE32 x86 `.exe` / `.dll`
- PE32+ x86-64 `.exe` / `.dll`

A directory may contain a mixture of source and supported binaries.

## Source view

Source modules show functions/methods/procedures using full signatures, typed globals/locals/fields, classes/structs/records, enums, traits/interfaces, aliases, and module dependencies.

Selecting a callable immediately builds only the first level of the lower-right dependency tree:

```text
function signature
├─ CALLS
│  └─ called_function(...)
│     └─ deeper_function(...)
├─ CALLED BY
│  └─ caller(...)
│     └─ caller_of_caller(...)
└─ OTHER DEPENDENCIES
   ├─ READS
   ├─ WRITES
   └─ USES TYPES
```

Expand any called/caller function node to load the next level. This continues for as many levels as you choose, so the complete hierarchy remains navigable without blocking the GUI by constructing it all at once. Recursive call cycles are shown with `[recursive]` and stop at that leaf. Already-expanded levels remain in the tree, and direct call/caller lookups are cached until a new project is opened. Module selection lists the module's functions without eagerly computing dependencies for every function.

## Export functions

The toolbar provides **Export All Functions...** and **Export Matching...**. The filter box uses small wildcard patterns such as `s*` (starts with s), `*parse*` (contains parse), or `save*;load*` (multiple ranges).

Exporting is performed on a **background Rust thread**. The wxWidgets GUI thread stays available for painting, moving/resizing the window, and browsing the already-loaded tree while the report is generated. A native progress gauge in the toolbar reports both call-graph analysis and function rendering progress. Progress messages are throttled to visible percentage changes so a large export does not flood the GUI event queue.

**Export All** is also substantially cheaper internally: CodeGraph scans dependency edges once to build direct call adjacency, derives callers by reversing that graph, and shares one subtree-expansion cache across the whole report. A deep subtree is therefore rendered once and later references are shown as `[already expanded]` instead of traversing and printing it again for every function section.

Exports are plain-text CodeGraph reports containing full signatures plus Calls/Called by trees and other dependencies.

### Export one selected function

Right-click any function, method, procedure, constructor/destructor, or recovered/imported binary function in the main project tree. The demo immediately opens the save dialog for **that exact symbol**, then generates its report on the same background export worker. This uses module + symbol identity, so duplicate function names in different files are not ambiguous.

## Reverse-engineering view

Selecting a PE module shows image architecture/base/entry point, sections, imports, and exports. Recovered functions and data references appear in the same symbol tree used for source code.

Selecting a recovered binary function shows:

- virtual address, RVA and file offset,
- recovered function size,
- inferred simple stack locals,
- calls and callers, including selectable imported APIs,
- recovered data reads/writes,
- basic-block count,
- selective NASM-style disassembly.

Unknown binary parameter/return types stay explicitly **unknown** rather than being guessed.

## Native interface

The demo uses wxDragon native controls and system colours. No custom grey client-area colour is hard-coded.

## Build

From the repository root on Windows:

```text
build.bat
```

On Linux:

```bash
./build.sh
```

Both build the full workspace and publish `CodeGraph-Demo[.exe]` at the repository root. Use `clean.bat` / `./clean.sh` for ordinary development cleanup.
