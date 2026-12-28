# Umbra Code Editor

Umbra is a native code editor written entirely in Rust, built as a lighter alternative to large IDEs. It starts fast, runs as a single executable, and comes with a coding assistant that talks to models running on your own machine.

## Linux desktop

On Linux, Umbra statically links the system HexTk SDK and runs on Wayland, X11 and XWayland. Windows uses wxDragon. See [Architecture and package approval](ARCHITECTURE.md) for the AI dependency policy and build layout.

The HexTk interface has a project and symbol tree on the left, a tabbed editor in the center and Umbra Agent on the right. It includes closable tabs, line numbers, syntax highlighting, undo and redo, find and replace, folder navigation, session recovery and a streaming assistant. Use **Ctrl+,** for Preferences and **Ctrl+Enter** to send a message. Use **Ctrl++** and **Ctrl+−** to zoom text. In file dialogs, click the location or press **Ctrl+L** to edit or copy it. Use **Alt+Left** and **Alt+Right** to navigate folder history.

In text fields, use **Alt+Left** or **Alt+Right** to move one word at a time. Hold the arrow to repeat, or add **Shift** to select by word. These shortcuts work on X11 and Wayland, including in the read-only agent transcript. At the end of a word, **Alt+Left** returns to its start. From the first word’s start, it moves to the end of the previous line’s last word. **Alt+Right** mirrors this, skipping blank lines in either direction.

In **Tools → Preferences → General settings → Indentation**, **Use tabs** inserts a literal tab and **Use spaces** advances to the next tab stop at the chosen width. Enable **Detect indentation from file** to follow the document instead. For ambiguous or single-space indentation, Umbra uses your configured preference. Changing the setting leaves existing text untouched.

An asterisk marks each tab with unsaved changes. Use **Ctrl+S** to save the active file, **Ctrl+Shift+S** for Save As, or **File → Save All** (**Ctrl+Alt+S**) to save every modified tab. Umbra asks for a path for untitled files and confirms before overwriting external edits. Cancelling stops the remaining saves. Files already saved stay saved.

While Umbra Agent is working, **Send** or **Ctrl+Enter** steers the current task with your new instructions.

## Building and running on Linux

Use **Build → Build and Run Settings…** to select a language. Set the default commands and flags for your user account in **System defaults**. Each nonempty **This project** field overrides the corresponding default. Settings stay in your local configuration.

For a Cargo project, select **Rust** in **Build and Run Settings** to choose the **Build profile** and **Build folder**. The same settings appear in **Build → Cargo Targets and Profiles…**, which lists workspace libraries, binaries, examples, tests and benchmarks from offline Cargo metadata. Check the targets you want or leave them unchecked for Cargo defaults. Select **Debug**, **Release** or **Both**. Both builds Debug first and asks which profile to use every time you run. When several executable targets are checked, choose one at launch.

Set **Build folder** to an absolute path or a project-relative path such as `Linux_target`. An empty field uses an unambiguous literal target directory from `build.sh`, then Cargo's configured directory. Detection never runs the script. Custom scripts manage their own profiles and folders.

For Cargo projects, leave **Run command** empty to launch the existing executable from the selected build folder and profile. Run reads offline workspace metadata and never compiles. Use **Build** after source changes or if the executable is missing. An explicit Run command takes precedence, including `cargo run` if you want Cargo to rebuild as needed.

The **Build and Run** window shows live output. You can close it and rebuild while a program is running. Clicking **Build** while the compiler is busy queues one follow-up build. **Build → Show output…** and **Build → Stop** target the active build first, then the running program. Stopping a build also clears its queued rebuild.

Click **Browse…** beside **Build command** or **Run command** to pick any script or executable. Choose each independently. System defaults keep the absolute path. Project commands use a relative path for files inside the project. Selecting a file only fills the field. You can edit the command, including its interpreter, before saving.

For example, choose a Rust project's `scripts/compile.sh` for Build and `scripts/start.py` for Run. Save modified files, then choose **Build → Build** or **Build → Run**. Commands start in the project folder. Executable files run directly. For non-executable scripts, Umbra uses the interpreter on the first `#!` line or recognizes common extensions such as `.sh` and `.py`. Use **Stop** to cancel or **Show output…** to inspect the results.

Use `{file}` or `{root}` as a separate argument for the current file or project directory. Quote arguments containing spaces. Commands run directly. Use a script for shell operators such as pipes.

## Reviewing model edits

Select code and choose **Fix** on the hover panel to review a proposed replacement. The model can look up symbols and unsaved source through CodeGraph during this step. It cannot run commands or write files through the focused edit tools.

A soft green tint marks lines the model added or changed. A red marker shows the gap where it deleted lines. Select **View → Model changes** or use the status bar button to see the previous lines in red alongside their replacements in green. The review is read-only. Typing by hand adds no tints.

Use **Ctrl+Z** to undo an AI edit and **Ctrl+Y** or **Ctrl+Shift+Z** to redo it. Each open tab keeps its own history through **Ctrl+S**. Undo changes the editor buffer. Save again if you want to write the restored text to disk. A new edit after undo starts a new history branch.

The marks stay visible after an automatic save. Explicitly saving or closing the tab clears them.

## Saving assistant edits

Choose **Tools → Preferences → General settings → AI edits**. One choice applies to all models, independently of permission to run a tool.

| Choice | What happens when the assistant edits a file |
|---|---|
| Save automatically | Umbra saves the edited document immediately. |
| Manual saving (default) | The tab shows an asterisk. Review the changes and press **Ctrl+S** to save. |
| Ask before saving | Choose **Save now** or **Keep unsaved** for each edit. Closing the prompt keeps the edit pending. |

These controls apply to `edit_module` and `write_file`. In manual and ask modes, assistant builds use the current files on disk and the assistant cannot force a pending tab to save. External commands and programs can still write files. Recovery snapshots are separate from saving the original file.

When an agent command changes files on disk, Umbra refreshes the affected tabs that have no unsaved edits. You can undo and redo each refresh. If a tab has unsaved edits, Umbra keeps your draft and asks before you overwrite the disk copy.

On Linux, select code in the active tab and type your question in the agent panel. **Selection** above the message box shows the filename and lines that will accompany your message. Clicking in the agent panel keeps the code selection. To clear highlighted conversation text, click elsewhere in the transcript, the message box, or the editor. Use Ctrl+C and Ctrl+V to copy and paste between them. Each time you send, Umbra includes the code that is still highlighted, including unsaved changes. Click in the editor to clear the highlight when you no longer need that context.

## Following the agent

Press **Ctrl+T** to show or hide thinking across the conversation. **Tools** groups start collapsed. Click a **Thinking** or **Tools** heading to expand or collapse that section. Consecutive tool calls share a heading with a count and an exclamation mark if a call failed. Folding only changes what you see.

The first milestone report opens a floating progress window if the editor is active. You can move the window and continue editing while it shows the plan, elapsed time, and current activity. Closing it with × or **Hide** keeps it dismissed until you reopen it. When all milestones are complete, the timer stops and the window shows whether the agent is still running or has finished. Use **Goals** above the message box or **Agent → Task progress** to reopen the window. While the agent runs, **Hide** leaves it working and **Stop task** cancels it. Once the task ends, **Close** dismisses the window. You can still review the last plan through **Goals**.

## CodeGraph and Qwen 4

CodeGraph indexes Rust, Python, C, C++ and Pascal. The assistant can fetch a function, variable, constant or type directly by path and name with `codegraph_get_symbol`. If several definitions match, it can select one by ID. Broad file reads default to an outline. Pending edits are included in the index.

On Linux, choose **Thinking effort** above the message box. Umbra recognizes the model by name or server metadata and remembers your choice for each family. The choice applies to your next message. The backend can limit the available levels.

| Model | Thinking effort |
| --- | --- |
| Qwen 4 | Off, Low, High, X-High |
| Qwen 3.8 | Off, Low, Medium, X-High |
| NemoChonk | Low, High, Max |

For Qwen 4 thinking requests, Umbra carries reasoning through tool calls in the current turn.

## Installing on Debian, Ubuntu or Linux Mint

Download the package for your system from the [latest release](https://github.com/NullMagic2/Umbra/releases/latest). There is one each for Debian 13, Ubuntu 26.04 and Linux Mint 22.3.

```bash
sudo apt install ./umbra-code-editor_*_amd64.deb
umbra-code-editor
```

To build the package yourself, run `./build_deb.sh`. A package only installs on systems at least as new as the one it was built on.

## Building from source

### Linux

Building this version requires [libhextk-dev 0.8.5-2](https://github.com/NullMagic2/HexTk/releases/tag/v0.8.5-2) or later. Install the Rust compiler listed in `/usr/lib/x86_64-linux-gnu/hextk/rustc.txt`, Cargo and a linker. Debian packaging also requires `dpkg-dev`. Release containers prepare the system SDK for their own toolchain before building Umbra. Running the installed editor requires neither Rust nor the SDK.

Then:

```bash
./build.sh              # runs the tests and builds ./umbra-code-editor
./build.sh --skip-tests # faster rebuild
./clean_build.sh        # removes the build cache and the executable
./umbra-code-editor
```

The scripts share Cargo’s target directory (normally `target/`). Set `CARGO_TARGET_DIR` to place it on a native Linux filesystem. Debug and release profiles have separate artifacts.

### Windows

With the stable Rust MSVC toolchain and the Windows SDK installed:

```bat
build.bat
```

## Connecting a model

On Linux, the agent panel checks Unsloth Studio and Strata at startup and every 20 seconds while idle. Open the model list to see each model with its provider. Choosing a model switches the provider for subsequent requests. Unavailable models are hidden. Unloaded models are marked and can be started with **Load**. Use **Refresh** to check immediately.

When a local server is offline or lists no models, Umbra labels downloaded models **on disk**. It checks Unsloth Studio’s models and exports folders, the Hugging Face hub cache (including `HF_HOME` and `HF_HUB_CACHE`), and Polystrata-Gamma / Strata’s installed model manifests (falling back to Strata’s configured `Models` folder when no install manifests exist). When Polystrata-Gamma is running, Umbra merges live `/v1/models` instances with `/api/native` so installed-but-unloaded models stay in sync and can be loaded or stopped directly. Shared cache entries indicate local files, not guaranteed Studio compatibility. Split GGUF downloads appear once all parts are present and nonempty. Selecting a file remembers your choice. Start the provider to use it. If it advertises a different name with no matching file path, choose the live entry.

For Unsloth Studio, Umbra tries the full catalog and falls back to the loaded-model list if the catalog times out. A **Studio detected · Check API access** notice means Studio rejected the request. For keyless model listing and chat, check Studio’s **Keyless API access** setting. **Inference only** covers both. You can also use a Studio API key. Umbra keeps checking while idle, or you can use **Refresh** after a change.

Configure server addresses and API keys under **Tools → Preferences → General settings**. Custom addresses and saved keys stay tied to their configured server. Choose llama.cpp in Preferences to include its models as well.

| Provider | Default address | Environment variables |
|---|---|---|
| Strata | `http://127.0.0.1:8080`, `http://127.0.0.1:47831` | `STRATA_URL`, `STRATA_BASE_URL` |
| Unsloth Studio | `http://127.0.0.1:8888` | `UNSLOTH_STUDIO_URL`, `UNSLOTH_BASE_URL` |
| llama.cpp | `http://127.0.0.1:8080` | `LLAMACPP_URL`, `LLAMA_CPP_URL` |

Each provider keeps its own address and optional API key.

Under **Local AI and session**, set the temperature and line limit for file reads. Selecting Strata also shows its repetition controls. On Linux, **Thinking effort** mirrors the agent panel for supported models.

## Model adapters

`Adapters/Qwen4/Umbra-Adapter.gguf` is a LoRA adapter for Qwen4-35B-A3B in GGUF format. Load it in a server that supports GGUF LoRA adapters, alongside the base model.

## Settings and themes

Settings, sessions and recovery files live in `~/.config/umbra` on Linux (or `$XDG_CONFIG_HOME/umbra`) and in `%APPDATA%\Umbra` on Windows.

Themes are read from the `syntax_highlight_modules` folder next to the executable. Use **Preferences → Syntax highlighting** to choose a theme by language. Select a syntax element to change its color. Edit the primary and secondary keyword lists one word per line. Click **OK** to apply the theme or **Save as theme…** to create a named copy. See [docs/THEME_ARCHITECTURE.md](docs/THEME_ARCHITECTURE.md).

## Source layout

- `src/` holds the editor core, assistant and tools. The Linux interface is in `src/interface/hex/` and the Windows interface is in `src/interface/wx/`.
- `CodeGraph/` is the structural indexer, a separate crate.
- `syntax_highlight_modules/` holds the language definitions and themes.
- `Adapters/` holds optional model adapters.
- `docs/` has design notes ([feature map](docs/IMPLEMENTATION_STATUS.md), [assistant tools](docs/AGENT_CODEGRAPH.md)); [PROJECT_TREE.md](PROJECT_TREE.md) maps the source files.

## Tests

```bash
cargo test
```

The assistant tests use loopback servers and need no running model.

## License

Umbra Code Editor is released under the [MIT License](LICENSE).

The Linux executable statically links [HexTk](https://github.com/NullMagic2/HexTk), distributed under LGPL-2.0-or-later. See the [license](https://github.com/NullMagic2/HexTk/blob/main/LICENSE) and [relinking instructions](ARCHITECTURE.md#linux-build-and-relinking).
