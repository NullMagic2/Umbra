# Umbra architecture

## Package approval

**AI assistants must obtain the user's explicit permission before adding any package or dependency to a project.** This applies to work on Umbra itself and to projects opened in Umbra. It covers package manager commands, manifest edits, build and test dependencies, and copying third-party code or binaries into the project.

If permission is missing, name the proposed package, explain why it is needed and wait for approval. Access to the shell, write access to files and automatic tool execution do not grant permission. Use existing dependencies when they meet the need.

The agent appends this instruction to both the default and custom system prompts in `src/agent.rs`. This is an instruction to the model. The tool permission settings separately control which operations can run.

## Components

- `src/main.rs` starts the platform interface. Linux uses the HexTk widgets in `src/interface/hex/` on Wayland and X11. Windows uses wxDragon in `src/interface/wx/`.
- `src/agent.rs` assembles model requests and runs the tool loop. The local `CodeGraph/` crate provides structural code indexing and retrieval.

## Linux build and relinking

Umbra statically links the system HexTk SDK on Linux x86-64. Install libhextk-dev 0.6.0-10 or later before building. The SDK includes HexTk and its dependency sources in `/usr/share/hextk/rust-vendor/`. Keep the toolkit outside Umbra.

`build.rs` checks the native compiler against `/usr/lib/x86_64-linux-gnu/hextk/rustc.txt` and points Rust at the installed static library and its dependencies. The Windows build skips this step. The installed editor can run without the SDK.

To relink with a modified HexTk, build and install a replacement SDK with the same Rust compiler, extract Umbra’s packaged `source.tar.gz` and run `./build.sh` there. Replacing the SDK alone leaves existing editor executables unchanged.

## Linux rendering

Umbra uses HexTk’s automatic renderer selection. Hardware Vulkan takes priority, followed by OpenGL and a software fallback. Set `HEXTK_GPU=cpu` only for diagnostics. On Wayland, the three Paned dividers share the window’s renderer. Rectangular child windows submit clipped drawing commands to the parent. Text views use the glyph atlas for ordinary editor and transcript content. Shaped surfaces and embedded images can still use software rendering.

Distribution builders can set `HEXTK_SDK_ROOT` to the absolute path of an extracted system SDK package outside the source tree. Leave it unset for the installed SDK.
