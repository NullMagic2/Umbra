# HexTk

**HexTk (Hex Toolkit)** is a lightweight pure-Rust GUI toolkit implementing GTK 3-style
widgets and desktop behavior on X11/XWayland, with direct system Vulkan and OpenGL/EGL 2D
hardware acceleration, smooth CPU fallback, exact fractional HiDPI scaling, and lightweight
PCM audio playback—with no native GTK dependency and no runtime shader-compiler crates.

## Highlights in 0.5.1

- **Streamlined architecture:** Removed bundled window-manager, desktop-environment, full
  ALSA/PulseAudio mixer, printing, and XML builder stacks (~55k+ lines of non-toolkit code)
  and dropped heavy `ash`, `naga`, and `serde_json` dependencies.
- **Hardware 2D GPU widget acceleration (Vulkan default → OpenGL/EGL → CPU):**
  - Precompiled Vulkan 1.0 SPIR-V 2D pipeline (SDF rounded boxes, solid rectangles,
    persistent `1024×1024` glyph atlas, and `2048×2048` RGBA image atlas) with partial-damage
    dynamic scissor updates.
  - Matching OpenGL/EGL 2D FBO renderer and fast analytical CPU fallback.
- **Programmatic hardware acceleration API:** Switch backends live at runtime (globally or
  per-window) without restarting via `set_gpu_preference`, `gpu_preference`,
  `reset_gpu_preference`, `available_gpu_backends`, and `Window::set_gpu_preference`.
- **Refined widget UX & paint latency:**
  - Uniform rounded hover accents, focus-gated input triggers, instant blur dismissal for
    popups, and seamless hover-switching across menubar menus.
  - Immediate Frame-0 painting on map and CSS-synced X11 window backgrounds to eliminate
    black/blank flashes during window and menu transitions.
- **High DPI:** Rational per-output scales, logical/physical coordinate handling, and
  density-aware rendering.

## Programmatic GPU Acceleration

HexTk defaults to hardware **Vulkan**, falls back to hardware **OpenGL/EGL**, and falls back
smoothly to **CPU** rendering when no hardware GPU is available. You can override the backend
via `HEXTK_GPU=auto|vulkan|opengl|cpu` or programmatically at runtime:

```rust
use hex_toolkit::{
    available_gpu_backends, gpu_preference, reset_gpu_preference, set_gpu_preference,
    GpuBackendKind, GpuPreference,
};

// Switch process-wide at runtime (open windows switch on their next frame):
set_gpu_preference(GpuPreference::Vulkan); // Vulkan (CPU fallback if unavailable)
set_gpu_preference(GpuPreference::OpenGl); // OpenGL/EGL (CPU fallback if unavailable)
set_gpu_preference(GpuPreference::Auto);   // Auto hardware GPU: Vulkan -> OpenGL/EGL -> CPU
set_gpu_preference(GpuPreference::Cpu);    // Smooth CPU rendering
reset_gpu_preference();                    // Return to HEXTK_GPU env / Auto

// Inspect available backends or override a single window:
let backends = available_gpu_backends();
window.set_gpu_preference(Some(GpuPreference::OpenGl));
let active: GpuBackendKind = window.active_gpu_backend();
```

## Getting Started

Install Rust 1.85+ (Rust 2024 edition), then clone and build:

```sh
git clone https://github.com/NullMagic2/HexTk.git
cd HexTk
cargo build --locked
cargo test --locked
```

The Cargo package is named `hex-toolkit`; its library crate is imported as `hex_toolkit`.

## Debian / Ubuntu Packaging (`libhextk-dev`)

On Ubuntu 24.04 / 26.04, Linux Mint 22+, or Debian 13+, install `libhextk-dev_0.5.1-1_all.deb`
from the [GitHub Releases](https://github.com/NullMagic2/HexTk/releases):

```sh
sudo apt install ./libhextk-dev_0.5.1-1_all.deb
```

Copy `/usr/share/doc/libhextk-dev/examples/cargo-config.toml` into your project's
`.cargo/config.toml` and add `hex-toolkit = "=0.5.1"` to `Cargo.toml` to build completely
offline against `/usr/share/hextk/rust-vendor`.

## License

Licensed under the LGPL-2.0-or-later. See [LICENSE](LICENSE) and [COPYING](COPYING).
