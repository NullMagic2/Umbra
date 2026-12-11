# Umbra Code Editor

Umbra is a native code editor written entirely in Rust, built as a lighter alternative to large IDEs. It starts fast, runs as a single executable, and comes with a coding assistant that talks to models running on your own machine.

![Umbra Code Editor: project tree, editor and AI agent panel](docs/umbra-interface.png)

## What it does

**Editing**

- Tabbed Scintilla-based editor with line numbers, smart indentation, bracket matching, go to line, and find/replace with regex support.
- Syntax highlighting for Rust, Python, C, C++, C#, Java, JavaScript, TypeScript, JSON, TOML, YAML, HTML, CSS, Markdown and Pascal.
- Themes are plain JSON files you can edit, copy and override per language.
- Reads and writes UTF-8, UTF-8 with BOM, UTF-16 and Windows-1252, and keeps each file's line endings.
- Reopens your last session, keeps recovery snapshots, and notices when a file changes on disk.
- Interface available in English, Portuguese, Spanish and Greek.

**Understanding a project**

- A project tree that lists folders, files and the symbols inside each source file.
- CodeGraph, a bundled structural indexer, parses Rust, Python, C, C++ and Pascal so the editor and the assistant can look up functions, types and who calls what without reading whole files.
- Workflow reports that explain a file or a function: its role, variables, flow, callers and callees.

**AI assistant**

- Works with local model servers: Strata, Unsloth Studio and llama.cpp, through their OpenAI-compatible API. Nothing is sent to a cloud service unless you point it at one.
- Explain, refactor, fix, document or validate the selected code from a floating action bar.
- An agent that can read and edit your project, run commands, compile, debug and profile, search the web, and control the editor itself. Edits are saved to disk and can be undone.
- You decide how much it may do: tools can be off, ask before every action, or run automatically, and each group of tools (files, commands, editing, build tools, internet, GUI control) has its own switch.
- Access to folders outside the open project is asked for explicitly and can be remembered per project.
- Validation criteria you define per project, with findings listed in their own panel.
- Optional project embeddings and a local ChromaDB knowledge base for documentation lookups.
- Image attachments for models that support vision.

## Installing on Debian, Ubuntu or Linux Mint

Download the package for your system from the [latest release](https://github.com/NullMagic2/Umbra/releases/latest). There is one each for Debian 13, Ubuntu 26.04 and Linux Mint 22.3.

```bash
sudo apt install ./umbra-code-editor_*_amd64.deb
umbra-code-editor
```

To build the package yourself, run `./build_deb.sh`. A package only installs on systems at least as new as the one it was built on.

## Building from source

### Linux

Install Rust, CMake, a C++ compiler and the GTK3 development libraries:

```bash
sudo apt install build-essential cmake pkg-config libclang-dev libssl-dev dpkg-dev \
    libgtk-3-dev libwebkit2gtk-4.1-dev libsoup-3.0-dev \
    libgl1-mesa-dev libegl1-mesa-dev libglu1-mesa-dev \
    libxkbcommon-dev libwayland-dev libx11-dev libxtst-dev libsm-dev libice-dev \
    libpng-dev libjpeg-dev libexpat1-dev libtiff-dev zlib1g-dev
```

Then:

```bash
./build.sh              # runs the tests and builds ./umbra-code-editor
./build.sh --skip-tests # faster rebuild
./clean_build.sh        # removes the build cache and the executable
./umbra-code-editor
```

Build files are kept under `~/.cache/umbra-code-editor/cargo-target` (override with `CARGO_TARGET_DIR`). The first build compiles wxWidgets and takes a while.

### Windows

With the stable Rust MSVC toolchain and the Windows SDK installed:

```bat
build.bat
```

## Connecting a model

Open **Tools → Preferences → General settings** and choose a provider. Umbra looks for a running server on the usual local ports and lists its models in the agent panel.

| Provider | Default address | Environment variables |
|---|---|---|
| Strata | `http://127.0.0.1:8080`, `http://127.0.0.1:47831` | `STRATA_URL`, `STRATA_BASE_URL` |
| Unsloth Studio | `http://127.0.0.1:8888` | `UNSLOTH_STUDIO_URL`, `UNSLOTH_BASE_URL` |
| llama.cpp | `http://127.0.0.1:8080` | `LLAMACPP_URL`, `LLAMA_CPP_URL` |

Each provider keeps its own address and optional API key.

The same page has the assistant's temperature and the number of lines one file read returns. A request has no limit on tool calls: it runs until the model answers or you press Cancel. For Strata it also has three anti-loop (DRY) values that Umbra sends with each request: strength, growth and free tokens. A strong anti-repetition penalty stops a model from copying paths, numbers and code out of the conversation, so the defaults are gentle; set strength to 0 to switch it off.

## Model adapters

`Adapters/Qwen4/Umbra-Adapter.gguf` is a LoRA adapter for Qwen4-35B-A3B in GGUF format. Load it in a server that supports GGUF LoRA adapters, alongside the base model.

## Settings and themes

Settings, sessions and recovery files live in `~/.config/umbra` on Linux (or `$XDG_CONFIG_HOME/umbra`) and in `%APPDATA%\Umbra` on Windows.

Themes are read from the `syntax_highlight_modules` folder next to the executable. Edit them in **Preferences → Syntax highlighting** or directly as JSON; see [docs/THEME_ARCHITECTURE.md](docs/THEME_ARCHITECTURE.md).

## Source layout

- `src/` holds the editor core, the agent and its tools; `src/interface/wx/` is the user interface, built with [wxDragon](https://crates.io/crates/wxdragon) (wxWidgets).
- `CodeGraph/` is the structural indexer, a separate crate.
- `syntax_highlight_modules/` holds the language definitions and themes.
- `Adapters/` holds optional model adapters.
- `docs/` has design notes ([feature map](docs/IMPLEMENTATION_STATUS.md), [assistant tools](docs/AGENT_CODEGRAPH.md)); [PROJECT_TREE.md](PROJECT_TREE.md) maps the source files.

## Tests

```bash
cargo test
```

Tests that need a window or a running model server are skipped by default. To run the window test with a virtual display:

```bash
xvfb-run -a cargo test agent_bridge -- --ignored --test-threads=1
```

## License

Umbra Code Editor is released under the [MIT License](LICENSE).
