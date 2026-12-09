# CodeGraph

**CodeGraph** (`codegraph`) is a Rust library for turning source code **and executable binaries** into a compact, language-neutral graph of symbols, types, and dependencies.

Its main purpose is selective analysis: an AI or debugger can inspect a structural outline first, ask what one function calls or what calls it, and load only the source body or disassembly that is actually needed.

CodeGraph has no inference-backend dependency. It is intended to be the analysis layer underneath an AI debugging/reverse-engineering host.


## v0.6.11 selective source retrieval

- Adds zero-copy `SourceDocument::source_for_symbol()` for any source-backed symbol.
- Adds `source_for_callable()` for functions, methods, procedures, constructors, and destructors.
- Adds `source_for_type()` for classes, structs, enums, traits/interfaces, and aliases such as C/C++ `typedef` and Rust `type`.
- Adds `source_for_class()` for callers that specifically need a class declaration.
- Adds `body_source_for_symbol()` when only a separately addressable body is needed.
- Adds `SymbolKind::is_callable()` and `SymbolKind::is_type_definition()` helpers.
- Keeps `load_symbol()` compatible; it now shares the same validated source-span path internally.

Example:

```rust
let document = registry.parse_path("types.h", source)?;
let typedef_id = /* obtain from document.outline() */;
let declaration = document.source_for_type(&typedef_id)?;
// declaration contains the exact typedef/type declaration from the file.
```

## v0.6.10 build fix

- Uses wxDragon `GaugeBuilder::with_range(100)` for the export progress gauge.
- Removes the obsolete C declaration helper/import that produced unused-code warnings.
- Removes the unused duplicate address field from the internal decoded-function record.

## Supported inputs

### Source languages

- C
- C++
- Rust
- Pascal / Delphi / Free Pascal
- Python

Each source language has its own parser module under `src/languages/`. New languages implement `LanguageParser` and register with `ParserRegistry`.

### Executable binaries

The 0.6 series adds the first reverse-engineering backend:

- Windows PE32 (`.exe` / `.dll`) on x86
- Windows PE32+ (`.exe` / `.dll`) on x86-64

The binary implementation is kept separate under `src/binary/`:

```text
src/binary/
├── mod.rs       common binary document/model
├── pe.rs        PE image parsing and symbol construction
└── x86.rs       x86/x64 decoding and lightweight recovery
```

The public symbol/dependency representation is shared with source analysis. A function recovered from a binary can therefore be queried with the same `calls_of()`, `callers_of()`, `dependencies_of()`, and `dependents_of()` APIs as a function parsed from source.

## Reverse-engineering model

CodeGraph does not try to decompile a complete executable into C before it becomes useful. It recovers a navigable graph directly from the binary.

For a selected binary function the model can contain:

```text
FUNCTION

00401230  unknown load_level(...)

RETURN TYPE
  unknown

PARAMETERS
  unknown

LOCAL VARIABLES
  local_20: u32  [inferred]
  local_28: u64  [inferred]

CALLS
  KERNEL32.dll!CreateFileW(...)  [indirect]
  00401820  unknown sub_00401820(...)

CALLED BY
  00401100  unknown sub_00401100(...)

OTHER DEPENDENCIES
  reads   global_00408000
  writes  global_00408020
```

The PE backend currently recovers:

- image architecture, base address, entry point, and DLL/EXE status,
- sections and their R/W/X characteristics,
- imported libraries/functions as first-class callable symbols,
- exports,
- entry/export/direct-call function candidates,
- direct calls and callers,
- calls through the PE import address table, so imported APIs also have `CALLED BY` navigation,
- unresolved indirect calls without inventing a target,
- simple non-code memory reads/writes as recovered globals,
- simple EBP/RBP-relative stack locals with width-based inferred types,
- basic-block boundaries from direct branches,
- NASM-style disassembly for each recovered function.

This analysis is intentionally conservative. Function signatures, parameter types, return types, class information, and indirect targets are left unknown unless CodeGraph has evidence for them. Future semantic/debugger providers can refine the same graph without changing the AI-facing representation.

## Selective binary access

Opening an executable does **not** mean its disassembly has to be placed in model context. The outline and dependency graph can be inspected independently:

```rust
use codegraph::binary::BinaryDocument;

let binary = BinaryDocument::from_path("program.exe")?;

for symbol in &binary.outline().symbols {
    println!("{}", symbol.signature);
}
```

Then a caller can select exactly one recovered routine:

```rust
let calls = binary.calls_of(&function_id);
let callers = binary.callers_of(&function_id);

let instructions = binary.disassembly_of(&function_id);
let blocks = binary.basic_blocks_of(&function_id);
let raw_bytes = binary.bytes_of(&function_id)?;
```

This follows the same context-management rule as source code: **the graph guides retrieval; it does not automatically expand dependencies into context.**

## Structured source signatures and types

For source files, CodeGraph keeps both the compact declaration and structured callable/variable metadata.

```c
int foo(int a, int b) {
    float average = 0.0f;
    return a + b;
}
```

is represented approximately as:

```text
function int foo(int a, int b)
  return: int
  parameters:
    a: int
    b: int
  locals:
    average: float
```

`TypeInfo` records both a type name and where the information came from:

- `Declared` — explicitly present in source,
- `Inferred` — recovered through lightweight analysis,
- `Semantic` — supplied by a semantic provider,
- `Runtime` — supplied by debugger/runtime evidence,
- `Unknown` — CodeGraph does not guess.

The public metadata types are `FunctionInfo`, `ParameterInfo`, `VariableInfo`, `TypeInfo`, `TypeResolution`, and `SymbolDetails`.

## Source stays selective

Given:

```python
RETRIES = 3

def open_socket(host: str) -> Socket:
    ...

def connect(host: str) -> Socket:
    return open_socket(host)
```

an AI can first receive only the module/symbol outline and dependency relationships:

```rust
let calls = document.calls_of(&SymbolId::from("function:connect"));
```

Only after choosing a relevant symbol does it request source. Read-only callers can borrow the exact span without copying the file:

```rust
let function_source = document.source_for_callable(
    &SymbolId::from("function:open_socket"),
)?;

let type_source = document.source_for_type(
    &SymbolId::from("type:SocketHandle"),
)?;
```

`source_for_type()` covers classes, structs, enums, traits/interfaces, and aliases such as C/C++ `typedef` and Rust `type`. `source_for_class()` is available when the caller specifically expects a class. `source_for_symbol()` works for any source-backed symbol, while `body_source_for_symbol()` returns only the separately addressable body when one exists.

The existing owned API remains available when the source must outlive the document borrow:

```rust
let loaded = document.load_symbol(
    &SymbolId::from("function:open_socket"),
    LoadMode::Full,
)?;
```

Edits use the same structural IDs:

```rust
document.replace_symbol(
    &SymbolId::from("function:connect"),
    "def connect(host: str) -> Socket:\n    return connect_with_timeout(host, 5)",
)?;
```

`delete_symbol()` removes one selected declaration/definition. Every edit reparses the module and rebuilds structural IDs and dependencies before the new state is committed.

## Dependency navigation

The common navigation API is deliberately simple:

```rust
document.calls_of(&function_id);      // what this routine calls
document.callers_of(&function_id);    // what calls this routine
document.dependencies_of(&symbol_id); // all outgoing relationships
document.dependents_of(&symbol_id);   // all incoming relationships
```

`BinaryDocument` exposes the same four methods. `ProjectIndex` joins loaded modules and provides cross-module relationships such as `cross_calls_of()` and `cross_callers_of()`.

Dependency edges retain certainty and dispatch metadata (`Direct`, `Virtual`, `Indirect`, `Dynamic`, `Exact`, `Probable`, etc.) so CodeGraph can distinguish an observed target from a candidate instead of presenting guesses as facts.

## Complete call/caller hierarchies

CodeGraph provides recursive project-wide call trees. They work for both source functions and recovered binary routines:

```rust
let calls = project.call_hierarchy("src/main.rs", &function_id);
let callers = project.caller_hierarchy("src/main.rs", &function_id);
```

The hierarchy follows same-module and resolved cross-module calls until the reachable graph is exhausted. Recursive cycles remain visible as explicit `[recursive]` leaves rather than being expanded forever. Unresolved call names are also retained as leaves instead of being silently discarded.

The lightweight direct forms are available as `direct_calls()` and `direct_callers()`.

## Responsive hierarchy browsing

The library still supports complete recursive hierarchies through `call_hierarchy()` and `caller_hierarchy()`. The wxDragon demo deliberately does not build those trees all at once on the UI thread: selection shows one direct level and deeper branches are populated only when expanded.

## Optimized and progress-aware export

Large exports use a separate path from interactive browsing. CodeGraph now resolves the project's direct call adjacency **once per export**, then builds the reverse caller graph by inverting those edges. The exporter now scans the local and cross-module dependency edges once to construct call adjacency, then derives callers by reversing that graph. Earlier versions could rescan edge vectors once per function, which became particularly expensive for large PE images.

The progress-aware API reports two phases:

```rust
use codegraph::{ExportPhase, FunctionSelector};

let report = project.export_functions_text_with_progress(
    &FunctionSelector::all(),
    |progress| match progress.phase {
        ExportPhase::BuildingGraph => { /* update analysis progress */ }
        ExportPhase::RenderingFunctions => { /* update rendering progress */ }
    },
);
```

When a hierarchy reaches the same already-rendered subtree through a second path, the text exporter retains that relationship but marks it `[already expanded]` instead of rendering the identical subtree again. The expansion cache is shared across all function sections in one export, so Export All does not traverse the same deep subtree again for every root. Recursive ancestry is still marked `[recursive]`.

A single symbol can be exported without relying on its name:

```rust
let text = project.export_function_text(&location);
```

This is useful for GUI context actions and avoids ambiguity when several modules define the same function name.

When a function is selected, the demo queries only its direct callees and callers. Each resolved function node contains a cheap expansion placeholder. wxDragon's tree item-expanding event then loads exactly one additional level when the user opens that node. Direct-neighbour results are cached until another project is loaded.

The main project tree is also opened only at the project root instead of calling `expand_all()` over every symbol.

## Function export and filtering

`ProjectIndex` can export a human-readable function report using the same tree notation:

```rust
use codegraph::FunctionSelector;

let all = project.export_functions_text(&FunctionSelector::all());
let starting_with_s = project.export_functions_text(&FunctionSelector::new("s*"));
```

Supported compact filters are:

- `*` — all functions
- `s*` — names starting with `s`
- `*parse` — names ending with `parse`
- `*parse*` — names containing `parse`
- `save` — exact function name
- `save*;load*` or `save*,load*` — multiple ranges

Each exported function includes its module/signature, `CALLS` and `CALLED BY` relationships, and non-call dependencies such as reads, writes and type uses. Deep hierarchy branches are expanded once per report; later references to an already-rendered branch are marked `[already expanded]`. Source bodies and binary disassembly remain selective and are not dumped automatically.

## wxDragon demo

The `demo/` crate is a native Rust + wxDragon browser. **Open File...** and **Open Directory...** now accept both supported source files and PE `.exe`/`.dll` images.

For source it shows signatures, variables/types, classes/structs and source dependencies. The dependency pane is a native tree. Selecting a callable shows the first **CALLS** and **CALLED BY** level immediately; deeper levels are materialized only when their function node is expanded. This keeps selection responsive even when the reachable graph is very large. Expanded levels are retained, and direct call/caller lookups are cached for the lifetime of the loaded project. Selecting a module lists its functions without eagerly constructing thousands of dependency subtrees. The toolbar also provides **Export All Functions...** and a wildcard-filtered **Export Matching...** action.

For a PE image it additionally shows:

- architecture, image base and entry point,
- section layout,
- imported libraries,
- exports,
- recovered functions and globals in the same tree,
- calls / called-by relationships,
- selective disassembly for the selected function.

The GUI uses native wxDragon widgets/system colours rather than a custom theme.

## Build and cleanup

CodeGraph is a Cargo workspace containing the library and wxDragon demo.

### Windows

```text
build.bat
```

The finished interface is copied to:

```text
CodeGraph-Demo.exe
```

Clean generated output with:

```text
clean.bat
```

The Windows build keeps Cargo/CMake intermediates under `%LOCALAPPDATA%\CodeGraph\cargo-target` so wxDragon's CMake build does not inherit an excessively long checkout path.

### Linux

```bash
./build.sh
```

The finished interface is copied to:

```text
CodeGraph-Demo
```

Clean with:

```bash
./clean.sh
```

Linux build output is kept under `$XDG_CACHE_HOME/codegraph/cargo-target` or `~/.cache/codegraph/cargo-target`.

### Final binary-only cleanup

After building and verifying the application, the destructive distribution scripts remove the source/build tree and leave only the already-built demo executable:

```text
strip_source.bat
```

```bash
./strip_source.sh
```

Use `/FORCE` on Windows or `--force` on Linux to skip the confirmation prompt.

## Current binary-analysis scope

The 0.6 binary backend is deliberately a foundation, not a replacement for a mature decompiler. It does not yet perform compiler-grade function-boundary recovery, PDB/DWARF symbol loading, full data-flow/type propagation, C++ RTTI/vtable reconstruction, or dynamic debugger tracing. Those can be layered onto the same `BinaryDocument`/dependency representation in later stages without changing how the model navigates CodeGraph.
