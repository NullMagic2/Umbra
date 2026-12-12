use crate::syntax::{TokenKind, theme_from_config, token_kind_for_python_item};
use crate::theme_store::{ThemeFile, ThemeItemConfig};

pub(super) fn ensure_editable_theme_items(data: &mut ThemeFile) {
    let resolved = theme_from_config(&data.config);
    let existing_kinds: std::collections::HashSet<TokenKind> = data
        .config
        .items
        .iter()
        .filter_map(|(name, item)| token_kind_for_python_item(name, &item.lexer_type))
        .collect();

    let defaults: &[(&str, &str, TokenKind)] = &[
        ("Keyword", "STC_C_WORD", TokenKind::Keyword),
        ("Type", "STC_C_WORD2", TokenKind::Type),
        ("String", "STC_C_STRING", TokenKind::String),
        ("Number", "STC_C_NUMBER", TokenKind::Number),
        ("Comment", "STC_C_COMMENTLINE", TokenKind::Comment),
        ("Function", "STC_P_DEFNAME", TokenKind::Function),
        ("Macro", "STC_C_PREPROCESSOR", TokenKind::Macro),
        ("Operator", "STC_C_OPERATOR", TokenKind::Operator),
        (
            "Preprocessor",
            "STC_C_PREPROCESSOR",
            TokenKind::Preprocessor,
        ),
        ("Attribute", "STC_P_DECORATOR", TokenKind::Attribute),
        (
            "Global Variable",
            "STC_C_GLOBALCLASS",
            TokenKind::GlobalVariable,
        ),
        (
            "Local Variable",
            "STC_C_IDENTIFIER",
            TokenKind::LocalVariable,
        ),
    ];

    for &(label, lexer_type, kind) in defaults {
        if existing_kinds.contains(&kind) || data.config.items.contains_key(label) {
            continue;
        }
        let color = resolved.style(kind).foreground;
        data.config.items.insert(
            label.to_owned(),
            ThemeItemConfig {
                lexer_type: lexer_type.to_owned(),
                color,
                extra: std::collections::HashMap::new(),
            },
        );
    }
}

pub(super) fn monospace_font_choices() -> Vec<String> {
    #[cfg(target_os = "linux")]
    {
        let mut faces = installed_monospace_families();
        if !faces.is_empty() {
            faces.retain(|f| !f.eq_ignore_ascii_case("Monospace"));
            faces.insert(0, "Monospace".to_owned());
            return faces;
        }
    }
    [
        "Monospace",
        "DejaVu Sans Mono",
        "Liberation Mono",
        "Ubuntu Sans Mono",
        "JetBrains Mono",
        "Fira Code",
        "Cascadia Mono",
        "Cascadia Code",
        "Consolas",
        "Courier New",
        "Menlo",
        "Monaco",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect()
}

#[cfg(target_os = "linux")]
fn installed_monospace_families() -> Vec<String> {
    let mut faces: Vec<String> = Vec::new();
    // spacing=mono (100) covers most coding fonts; dual (90) adds ones like Noto Sans Mono CJK.
    for spacing in ["mono", "dual"] {
        let Ok(out) = std::process::Command::new("fc-list")
            .arg(format!(":spacing={spacing}"))
            .arg("family")
            .output()
        else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            // A line may list localized/style aliases: "Noto Sans Mono,Noto Sans Mono Black".
            let Some(family) = line.split(',').next().map(str::trim) else {
                continue;
            };
            let lower = family.to_ascii_lowercase();
            if family.is_empty()
                || family.starts_with('.')
                || lower.contains("emoji")
                || lower.contains("signwriting")
            {
                continue;
            }
            if !faces.iter().any(|f| f.eq_ignore_ascii_case(family)) {
                faces.push(family.to_owned());
            }
        }
    }
    faces.sort_by_key(|f| f.to_ascii_lowercase());
    faces
}

pub(super) fn parse_keywords(text: &str) -> Vec<String> {
    let mut v: Vec<_> = text
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    v.sort_by_key(|s| s.to_ascii_lowercase());
    v.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    v
}
