# Theme architecture

Themes are ordinary JSON files in the same layout the original Python Umbra used, so its themes and overrides can be copied in directly. Nothing about a theme is stored in `settings.json` except which one is active.

## Directory layout

```text
syntax_highlight_modules/
├── plain_text.json
├── alternate_themes/
├── color_override/
└── themes/
    ├── C++/
    ├── Python/
    └── Rust/
```

The files shipped in this directory are copied from the Python Umbra project. They remain ordinary editable JSON files beside the release executable.

## Resolution order

The resolver follows the Python implementation:

```text
active named theme:
    named-theme override
    -> named-theme JSON

no active named theme:
    language/default override
    -> language/default JSON
    -> plain_text.json
```

For a nested theme such as:

```text
themes/Python/Harvest_78.json
```

its user override is:

```text
color_override/Python_Harvest_78_override.json
```

This preserves the Python naming convention and lets existing Python themes/overrides be copied directly into the Rust editor.

## JSON compatibility

`ThemeStore` reads the Python schema under the `config` object, including:

- `name`, `friendly_name`, `lexer_id`, `extensions`
- background/text colors
- font face, size, bold and italic
- independent line-number colors/bold/italic
- keyword slots
- arbitrary `items` with `lexer_type` and `color`
- AI-panel color/font metadata

Unknown fields are retained with `serde(flatten)` so newer or experimental Python theme properties survive a Rust load/edit/save round trip.

## Editing behavior

Preferences edits are non-destructive by default. Pressing **OK** writes/updates the corresponding file under `color_override/`, leaving the factory/named theme JSON unchanged.

**Save / update custom theme** writes a real JSON file under `themes/<language>/` and activates it for that language. **Delete custom theme** removes the selected theme and its override.

`syntax_highlight_modules/` is shipped next to the executable (the Debian package installs it under `/usr/share/umbra-code-editor/`); no theme data is compiled into the executable.
