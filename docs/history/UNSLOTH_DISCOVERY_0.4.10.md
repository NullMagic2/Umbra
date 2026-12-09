# Umbra Rust 0.4.10 — Unsloth Studio discovery

This build changes Unsloth integration from a single hard-coded request into explicit Studio discovery and authentication.

## Discovery

Umbra probes these candidates in order and de-duplicates them:

1. `UNSLOTH_STUDIO_URL`
2. `UNSLOTH_BASE_URL`
3. the URL saved in Umbra Preferences
4. `http://127.0.0.1:8888`
5. `http://localhost:8888`

Each candidate is checked through Unsloth Studio's `/api/health` (with `/api` as a fallback) before the OpenAI-compatible model endpoint is queried. A saved URL ending in `/v1` is normalized automatically.

The discovered URL is persisted back into Umbra settings. This also recovers old Umbra installations whose migrated LM Studio URL still pointed to port 1234.

## API authentication

Current Unsloth Studio OpenAI-compatible endpoints use Bearer API-key authentication. Umbra now sends `Authorization: Bearer <key>` for `/v1/models` and `/v1/chat/completions`.

The API key can come from:

- Preferences -> General settings -> Local AI and session -> Unsloth API key; or
- the `UNSLOTH_API_KEY` environment variable when the Preferences field is empty.

The Preferences key field is password-masked.

Umbra now distinguishes:

- Studio not found;
- Studio found but an API key is required;
- Studio found but the supplied key was rejected; and
- Studio/model endpoint errors.

## Other UI consistency changes carried in this snapshot

- External-file change detection is always active; the old checkbox is removed.
- The main Umbra window starts centered.
- Preferences, CodeGraph Project, Boilerplate Generator, Find/Replace, and text-prompt windows are centered relative to Umbra.
- Preferences retains the owner-drawn larger tabs, unified background painting, aligned clickable color swatches, automatic source-language detection, and the original-style monospace font preview.
