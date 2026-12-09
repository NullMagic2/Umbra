# Umbra Rust 0.4.11 — native Windows colors and Unsloth detection

This build layers two corrections over 0.4.10.

## Native Windows surfaces

The Windows frontend no longer hard-codes a light-blue / off-white shell palette for top-level windows and dialogs. `interface/windows/style.rs` now resolves the dialog face, text, borders, disabled text, selection accent, and selection text from the active Windows system colors at paint time.

This applies to the main shell and all native dialogs that use the shared style layer. Editor syntax themes remain independent: a dark editor can still sit inside a native Windows-colored shell.

Preferences now uses two owner-drawn button tabs instead of `SysTabControl32`. This removes the stock tab page-frame separator. The selected tab blends into the native dialog background; the inactive tab is derived from the native face/shadow colors so it is slightly darker.

## Unsloth Studio discovery

Unsloth Studio's standard local launch port is 8888. Umbra tries the configured address, `UNSLOTH_STUDIO_URL`, `UNSLOTH_BASE_URL`, and the standard loopback candidates.

Discovery now probes the OpenAI-compatible endpoint Umbra actually uses (`/v1/models`) in addition to Studio health routes. HTTP 401/403 responses count as successful Studio detection because they indicate that Studio is present but an API key is required. Model discovery then reports the API-key requirement explicitly rather than incorrectly saying Studio was not found.
