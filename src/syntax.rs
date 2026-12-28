use crate::settings::Settings;
use crate::theme_store::{canonical_key_for_language, ThemeConfig, ThemeStore};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenKind {
    Plain,
    Keyword,
    Type,
    String,
    Number,
    Comment,
    Function,
    Macro,
    Operator,
    Preprocessor,
    Attribute,
    Heading,
    Link,
    GlobalVariable,
    LocalVariable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StyleSpan {
    pub start: usize,
    pub end: usize,
    pub kind: TokenKind,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ThemeStyle {
    pub foreground: String,
    pub bold: bool,
    pub italic: bool,
}

impl Default for ThemeStyle {
    fn default() -> Self {
        Self { foreground: "#D4D4D4".to_owned(), bold: false, italic: false }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Theme {
    pub name: String,
    pub background: String,
    pub foreground: String,
    pub selection_background: String,
    pub caret: String,
    pub gutter_background: String,
    pub gutter_foreground: String,
    pub font_face: Option<String>,
    pub font_size: Option<i32>,
    pub font_bold: bool,
    pub font_italic: bool,
    pub line_number_bold: bool,
    pub line_number_italic: bool,
    pub ai_panel_color: Option<String>,
    pub ai_panel_font_face: Option<String>,
    pub ai_panel_size: Option<i32>,
    pub ai_panel_bold: bool,
    pub ai_panel_italic: bool,
    pub lexer_id: Option<String>,
    pub language: Option<String>,
    pub keywords: HashMap<String, Vec<String>>,
    pub styles: HashMap<TokenKind, ThemeStyle>,
}

impl Default for Theme {
    fn default() -> Self { dark_theme() }
}

impl Theme {
    pub fn style(&self, kind: TokenKind) -> ThemeStyle {
        self.styles.get(&kind).cloned().unwrap_or_else(|| ThemeStyle {
            foreground: self.foreground.clone(),
            ..ThemeStyle::default()
        })
    }
}

pub struct SyntaxEngine;

impl SyntaxEngine {
    pub fn highlight(language: &str, text: &str) -> Vec<StyleSpan> {
        match language {
            "Rust" => rust(text),
            "Python" => python(text),
            "C" | "C++" | "Java" | "C#" => c_family(text),
            "JavaScript" | "TypeScript" => javascript(text),
            "JSON" => json(text),
            "TOML" | "YAML" => config(text),
            "HTML" | "CSS" => markup(text),
            "Markdown" => markdown(text),
            "Pascal" => pascal(text),
            _ => Vec::new(),
        }
    }

    pub fn highlight_with_theme(language:&str,text:&str,theme:&Theme)->Vec<StyleSpan>{
        let mut spans=Self::highlight(language,text);
        let apply_theme_keywords = match theme.language.as_deref() {
            None => true,
            Some(theme_lang) => {
                let tk = canonical_key_for_language(theme_lang);
                tk == "text" || tk == canonical_key_for_language(language)
            }
        };
        if apply_theme_keywords {
            if let Some(words)=theme.keywords.get("0"){spans.extend(keyword_list_spans(text,words,TokenKind::Keyword));}
            if let Some(words)=theme.keywords.get("1"){spans.extend(keyword_list_spans(text,words,TokenKind::Type));}
        }
        normalize(spans)
    }

    pub fn theme_for(settings: &Settings, language: &str) -> Theme {
        if let Some(store) = ThemeStore::discover() {
            if let Ok(Some(resolved)) = store.resolve(settings, language) {
                return theme_from_config(&resolved.data.config);
            }
        }
        let selected = settings
            .active_themes
            .get(language)
            .or_else(|| settings.active_themes.get(&language.to_ascii_lowercase()))
            .or_else(|| settings.active_themes.get("*"));
        if let Some(name) = selected {
            if let Some(theme) = settings.custom_themes.get(name) {
                return theme.clone();
            }
        }
        dark_theme()
    }
}

fn dark_theme() -> Theme {
    theme("Umbra Dark", "#1E1E1E", "#D4D4D4", "#264F78", "#FFFFFF", "#181818", "#858585", [
        (TokenKind::Keyword, "#569CD6", true, false), (TokenKind::Type, "#4EC9B0", false, false),
        (TokenKind::String, "#CE9178", false, false), (TokenKind::Number, "#B5CEA8", false, false),
        (TokenKind::Comment, "#6A9955", false, true), (TokenKind::Function, "#DCDCAA", false, false),
        (TokenKind::Macro, "#C586C0", false, false), (TokenKind::Operator, "#D4D4D4", false, false),
        (TokenKind::Preprocessor, "#C586C0", false, false), (TokenKind::Attribute, "#D7BA7D", false, false),
        (TokenKind::Heading, "#4FC1FF", true, false), (TokenKind::Link, "#3794FF", false, true),
        (TokenKind::GlobalVariable, "#4FC1FF", false, false), (TokenKind::LocalVariable, "#9CDCFE", false, false),
    ])
}

fn theme<const N: usize>(name: &str, bg: &str, fg: &str, sel: &str, caret: &str, gutter_bg: &str, gutter_fg: &str,
                         styles: [(TokenKind, &str, bool, bool); N]) -> Theme {
    Theme {
        name: name.to_owned(), background: bg.to_owned(), foreground: fg.to_owned(),
        selection_background: sel.to_owned(), caret: caret.to_owned(),
        gutter_background: gutter_bg.to_owned(), gutter_foreground: gutter_fg.to_owned(),
        font_face: None, font_size: None, font_bold: false, font_italic: false,
        line_number_bold: false, line_number_italic: false,
        ai_panel_color: None, ai_panel_font_face: None, ai_panel_size: None, ai_panel_bold: false, ai_panel_italic: false,
        lexer_id: None, language: None, keywords: HashMap::new(),
        styles: styles.into_iter().map(|(kind, foreground, bold, italic)| (kind, ThemeStyle { foreground: foreground.to_owned(), bold, italic })).collect(),
    }
}

fn hex_luminance(hex: &str) -> f32 {
    let raw = hex.trim().trim_start_matches('#');
    let Ok(n) = u32::from_str_radix(raw, 16) else {
        return 30.0;
    };
    let r = ((n >> 16) & 255) as f32;
    let g = ((n >> 8) & 255) as f32;
    let b = (n & 255) as f32;
    0.299 * r + 0.587 * g + 0.114 * b
}

fn default_palette_styles(bg: &str, fg: &str) -> HashMap<TokenKind, ThemeStyle> {
    let light = hex_luminance(bg) >= 140.0;
    let entries: &[(TokenKind, &str, bool, bool)] = if light {
        &[
            (TokenKind::Keyword, "#0000FF", true, false),
            (TokenKind::Type, "#267F99", false, false),
            (TokenKind::String, "#A31515", false, false),
            (TokenKind::Number, "#098658", false, false),
            (TokenKind::Comment, "#008000", false, true),
            (TokenKind::Function, "#795E26", false, false),
            (TokenKind::Macro, "#AF00DB", false, false),
            (TokenKind::Operator, fg, false, false),
            (TokenKind::Preprocessor, "#AF00DB", false, false),
            (TokenKind::Attribute, "#795E26", false, false),
            (TokenKind::Heading, "#005CC5", true, false),
            (TokenKind::Link, "#0366D6", false, true),
            (TokenKind::GlobalVariable, "#0070C1", false, false),
            (TokenKind::LocalVariable, "#001080", false, false),
        ]
    } else {
        &[
            (TokenKind::Keyword, "#569CD6", true, false),
            (TokenKind::Type, "#4EC9B0", false, false),
            (TokenKind::String, "#CE9178", false, false),
            (TokenKind::Number, "#B5CEA8", false, false),
            (TokenKind::Comment, "#6A9955", false, true),
            (TokenKind::Function, "#DCDCAA", false, false),
            (TokenKind::Macro, "#C586C0", false, false),
            (TokenKind::Operator, fg, false, false),
            (TokenKind::Preprocessor, "#C586C0", false, false),
            (TokenKind::Attribute, "#D7BA7D", false, false),
            (TokenKind::Heading, "#4FC1FF", true, false),
            (TokenKind::Link, "#3794FF", false, true),
            (TokenKind::GlobalVariable, "#4FC1FF", false, false),
            (TokenKind::LocalVariable, "#9CDCFE", false, false),
        ]
    };
    entries
        .iter()
        .map(|&(kind, color, bold, italic)| {
            (kind, ThemeStyle { foreground: color.to_owned(), bold, italic })
        })
        .collect()
}

pub fn theme_from_config(c: &ThemeConfig) -> Theme {
    let bg=if c.background_color.is_empty(){"#1E1E1E"}else{&c.background_color};
    let fg=if c.text_color.is_empty(){"#D4D4D4"}else{&c.text_color};
    let gutter_bg=if c.line_number_background.is_empty(){bg}else{&c.line_number_background};
    let gutter_fg=if c.line_number_color.is_empty(){fg}else{&c.line_number_color};
    let mut styles = default_palette_styles(bg, fg);
    styles.insert(TokenKind::Plain, ThemeStyle { foreground: fg.to_owned(), bold: c.font_bold, italic: c.font_italic });
    let mut theme=Theme{
        name: if c.friendly_name.is_empty(){c.name.clone()}else{c.friendly_name.clone()},
        background:bg.to_owned(),foreground:fg.to_owned(),selection_background:"#264F78".into(),caret:invert_hex(bg),
        gutter_background:gutter_bg.to_owned(),gutter_foreground:gutter_fg.to_owned(),
        font_face:(!c.font_face.is_empty()).then(||c.font_face.clone()),font_size:(c.font_size>0).then_some(c.font_size),
        font_bold:c.font_bold,font_italic:c.font_italic,line_number_bold:c.line_number_bold,line_number_italic:c.line_number_italic,
        ai_panel_color:(!c.ai_panel_color.is_empty()).then(||c.ai_panel_color.clone()),ai_panel_font_face:(!c.ai_panel_font_face.is_empty()).then(||c.ai_panel_font_face.clone()),ai_panel_size:(c.ai_panel_size>0).then_some(c.ai_panel_size),
        ai_panel_bold:c.ai_panel_bold,ai_panel_italic:c.ai_panel_italic,lexer_id:(!c.lexer_id.is_empty()).then(||c.lexer_id.clone()),
        language:(!c.name.is_empty()).then(||c.name.clone()),
        keywords:c.keywords.clone(),styles,
    };
    for (name,item) in &c.items {
        if item.color.is_empty(){continue;}
        if let Some(kind)=token_kind_for_python_item(name,&item.lexer_type){
            let existing = theme.styles.get(&kind).cloned();
            theme.styles.insert(kind, ThemeStyle {
                foreground: item.color.clone(),
                bold: existing.as_ref().is_some_and(|s| s.bold),
                italic: existing.as_ref().is_some_and(|s| s.italic),
            });
        }
    }
    theme
}

pub fn token_kind_for_python_item(name:&str,lexer:&str)->Option<TokenKind>{
    let name_l = name.to_ascii_lowercase();
    let s = format!("{name_l} {}", lexer.to_ascii_lowercase());
    if name_l.contains("global") { Some(TokenKind::GlobalVariable) }
    else if name_l.contains("local") { Some(TokenKind::LocalVariable) }
    else if name_l.contains("macro") { Some(TokenKind::Macro) }
    else if s.contains("comment") { Some(TokenKind::Comment) }
    else if s.contains("string") { Some(TokenKind::String) }
    else if s.contains("number") { Some(TokenKind::Number) }
    else if s.contains("preprocessor") { Some(TokenKind::Preprocessor) }
    else if s.contains("operator") { Some(TokenKind::Operator) }
    else if s.contains("defname") || s.contains("function") { Some(TokenKind::Function) }
    else if s.contains("classname") || s.contains("class name") || s.contains("word2") || s.contains("secondary") || s.contains("type") { Some(TokenKind::Type) }
    else if s.contains("word") || s.contains("keyword") || s.contains("primary") { Some(TokenKind::Keyword) }
    else if s.contains("decorator") || s.contains("attribute") { Some(TokenKind::Attribute) }
    else if s.contains("identifier") || s.contains("default") { Some(TokenKind::Plain) }
    else { None }
}

pub fn invert_hex(hex:&str)->String{
    let raw=hex.trim_start_matches('#');
    let Ok(n)=u32::from_str_radix(raw,16) else{return "#FFFFFF".into()};
    format!("#{:02X}{:02X}{:02X}",255-((n>>16)&255),255-((n>>8)&255),255-(n&255))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RustTokKind {
    Comment,
    String,
    Char,
    Lifetime,
    Number,
    Ident,
    RawIdent,
    Punct,
}

#[derive(Debug, Clone, Copy)]
struct RustTok {
    start: usize,
    end: usize,
    kind: RustTokKind,
}

impl RustTok {
    fn text<'a>(&self, src: &'a str) -> &'a str {
        &src[self.start..self.end]
    }

    fn ident_name<'a>(&self, src: &'a str) -> &'a str {
        let s = self.text(src);
        if self.kind == RustTokKind::RawIdent {
            s.strip_prefix("r#").unwrap_or(s)
        } else {
            s
        }
    }
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_rust_keyword(s: &str) -> bool {
    matches!(
        s,
        "as" | "async" | "await" | "break" | "const" | "continue" | "crate" | "dyn"
            | "else" | "enum" | "extern" | "false" | "fn" | "for" | "if" | "impl"
            | "in" | "let" | "loop" | "match" | "mod" | "move" | "mut" | "pub"
            | "ref" | "return" | "self" | "Self" | "static" | "struct" | "super"
            | "trait" | "true" | "try" | "type" | "unsafe" | "use" | "where"
            | "while" | "yield"
    )
}

fn is_rust_primitive_type(s: &str) -> bool {
    matches!(
        s,
        "bool" | "char" | "str" | "usize" | "isize"
            | "u8" | "u16" | "u32" | "u64" | "u128"
            | "i8" | "i16" | "i32" | "i64" | "i128"
            | "f32" | "f64"
    )
}

fn is_pascal_case(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else { return false };
    first.is_ascii_uppercase() && chars.any(|c| c.is_ascii_lowercase())
}

fn is_screaming_snake(s: &str) -> bool {
    s.len() >= 2
        && s.bytes().any(|b| b.is_ascii_uppercase())
        && s.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

fn scan_quoted_string(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i = (i + 2).min(bytes.len());
            continue;
        }
        if bytes[i] == b'"' {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn scan_raw_string(bytes: &[u8], quote_pos: usize, hashes: usize) -> usize {
    let mut i = quote_pos + 1;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let mut h = 0;
            while h < hashes && i + 1 + h < bytes.len() && bytes[i + 1 + h] == b'#' {
                h += 1;
            }
            if h == hashes {
                return i + 1 + hashes;
            }
        }
        i += 1;
    }
    bytes.len()
}

fn scan_char_literal(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = start + 1;
    if i >= bytes.len() || bytes[i] == b'\n' || bytes[i] == b'\'' {
        return None;
    }
    if bytes[i] == b'\\' {
        i += 1;
        if i >= bytes.len() {
            return None;
        }
        match bytes[i] {
            b'x' => {
                i += 1;
                if i + 2 <= bytes.len() && bytes[i].is_ascii_hexdigit() && bytes[i + 1].is_ascii_hexdigit() {
                    i += 2;
                } else {
                    return None;
                }
            }
            b'u' if i + 1 < bytes.len() && bytes[i + 1] == b'{' => {
                i += 2;
                let hex_start = i;
                while i < bytes.len() && (bytes[i].is_ascii_hexdigit() || bytes[i] == b'_') {
                    i += 1;
                }
                if i == hex_start || i >= bytes.len() || bytes[i] != b'}' {
                    return None;
                }
                i += 1;
            }
            _ => {
                let ch = text[i..].chars().next()?;
                i += ch.len_utf8();
            }
        }
    } else {
        let ch = text[i..].chars().next()?;
        i += ch.len_utf8();
    }
    (i < bytes.len() && bytes[i] == b'\'').then_some(i + 1)
}

fn tokenize_rust(text: &str) -> Vec<RustTok> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut out = Vec::new();
    let mut i = 0;

    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }

        // Line comment
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            let start = i;
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            out.push(RustTok { start, end: i, kind: RustTokKind::Comment });
            continue;
        }

        // Nested block comment
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            let start = i;
            i += 2;
            let mut depth = 1usize;
            while i < len && depth > 0 {
                if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            out.push(RustTok { start, end: i, kind: RustTokKind::Comment });
            continue;
        }

        // Prefixed strings/chars/raw idents: b"...", c"...", b'...', r"...", r#"..."#, br#"..."#, cr#"..."#, r#ident
        if b == b'b' || b == b'c' || b == b'r' {
            let start = i;
            // b"..." or c"..."
            if (b == b'b' || b == b'c') && i + 1 < len && bytes[i + 1] == b'"' {
                let end = scan_quoted_string(bytes, i + 1);
                out.push(RustTok { start, end, kind: RustTokKind::String });
                i = end;
                continue;
            }
            // b'...'
            if b == b'b' && i + 1 < len && bytes[i + 1] == b'\'' {
                if let Some(end) = scan_char_literal(text, i + 1) {
                    out.push(RustTok { start, end, kind: RustTokKind::Char });
                    i = end;
                    continue;
                }
            }
            // r#*"..."#* / br#*"..."#* / cr#*"..."#*
            let r_pos = if b == b'r' {
                Some(i)
            } else if i + 1 < len && bytes[i + 1] == b'r' {
                Some(i + 1)
            } else {
                None
            };
            if let Some(rp) = r_pos {
                let mut p = rp + 1;
                while p < len && bytes[p] == b'#' {
                    p += 1;
                }
                let hashes = p - (rp + 1);
                if p < len && bytes[p] == b'"' {
                    let end = scan_raw_string(bytes, p, hashes);
                    out.push(RustTok { start, end, kind: RustTokKind::String });
                    i = end;
                    continue;
                }
                // Raw identifier: r#ident
                if b == b'r' && hashes == 1 && p < len && is_ident_start(bytes[p]) {
                    p += 1;
                    while p < len && is_ident_continue(bytes[p]) {
                        p += 1;
                    }
                    out.push(RustTok { start, end: p, kind: RustTokKind::RawIdent });
                    i = p;
                    continue;
                }
            }
        }

        // Standard double-quoted string
        if b == b'"' {
            let start = i;
            let end = scan_quoted_string(bytes, i);
            out.push(RustTok { start, end, kind: RustTokKind::String });
            i = end;
            continue;
        }

        // Char literal or lifetime
        if b == b'\'' {
            let start = i;
            if let Some(end) = scan_char_literal(text, i) {
                out.push(RustTok { start, end, kind: RustTokKind::Char });
                i = end;
                continue;
            }
            if i + 1 < len && is_ident_start(bytes[i + 1]) {
                i += 2;
                while i < len && is_ident_continue(bytes[i]) {
                    i += 1;
                }
                out.push(RustTok { start, end: i, kind: RustTokKind::Lifetime });
                continue;
            }
            out.push(RustTok { start, end: i + 1, kind: RustTokKind::Punct });
            i += 1;
            continue;
        }

        // Numeric literal
        if b.is_ascii_digit() {
            let start = i;
            if b == b'0' && i + 1 < len && matches!(bytes[i + 1], b'x' | b'X' | b'o' | b'O' | b'b' | b'B') {
                i += 2;
                while i < len && (bytes[i].is_ascii_hexdigit() || bytes[i] == b'_') {
                    i += 1;
                }
            } else {
                i += 1;
                while i < len && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                    i += 1;
                }
                if i + 1 < len && bytes[i] == b'.' && bytes[i + 1].is_ascii_digit() {
                    i += 2;
                    while i < len && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                        i += 1;
                    }
                }
                if i < len && matches!(bytes[i], b'e' | b'E') {
                    let exp_start = i;
                    i += 1;
                    if i < len && matches!(bytes[i], b'+' | b'-') {
                        i += 1;
                    }
                    let digits_start = i;
                    while i < len && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                        i += 1;
                    }
                    if i == digits_start {
                        i = exp_start;
                    }
                }
            }
            // Optional numeric type suffix (u32, usize, f64, _i64, etc.)
            if i < len && is_ident_start(bytes[i]) {
                i += 1;
                while i < len && is_ident_continue(bytes[i]) {
                    i += 1;
                }
            }
            out.push(RustTok { start, end: i, kind: RustTokKind::Number });
            continue;
        }

        // Identifier
        if is_ident_start(b) {
            let start = i;
            i += 1;
            while i < len && is_ident_continue(bytes[i]) {
                i += 1;
            }
            out.push(RustTok { start, end: i, kind: RustTokKind::Ident });
            continue;
        }

        // Non-ASCII UTF-8 character
        if b >= 0x80 {
            let start = i;
            let ch = text[i..].chars().next().unwrap();
            i += ch.len_utf8();
            if ch.is_alphabetic() {
                while i < len {
                    let next = text[i..].chars().next().unwrap();
                    if next.is_alphanumeric() || next == '_' {
                        i += next.len_utf8();
                    } else {
                        break;
                    }
                }
                out.push(RustTok { start, end: i, kind: RustTokKind::Ident });
            }
            continue;
        }

        // Multi-char operators & punctuation
        let start = i;
        let rest = &text[i..];
        let step = if rest.starts_with("..=") || rest.starts_with("<<=") || rest.starts_with(">>=") {
            3
        } else if rest.starts_with("::")
            || rest.starts_with("->")
            || rest.starts_with("=>")
            || rest.starts_with("..")
            || rest.starts_with("==")
            || rest.starts_with("!=")
            || rest.starts_with("<=")
            || rest.starts_with(">=")
            || rest.starts_with("&&")
            || rest.starts_with("||")
            || rest.starts_with("+=")
            || rest.starts_with("-=")
            || rest.starts_with("*=")
            || rest.starts_with("/=")
            || rest.starts_with("%=")
            || rest.starts_with("&=")
            || rest.starts_with("|=")
            || rest.starts_with("^=")
            || rest.starts_with("<<")
            || rest.starts_with(">>")
        {
            2
        } else {
            1
        };
        i += step;
        out.push(RustTok { start, end: i, kind: RustTokKind::Punct });
    }
    out
}

fn next_code_idx(tokens: &[RustTok], mut idx: usize) -> Option<usize> {
    while idx < tokens.len() {
        if tokens[idx].kind != RustTokKind::Comment {
            return Some(idx);
        }
        idx += 1;
    }
    None
}

fn prev_code_idx(tokens: &[RustTok], idx: usize) -> Option<usize> {
    let mut i = idx;
    while i > 0 {
        i -= 1;
        if tokens[i].kind != RustTokKind::Comment {
            return Some(i);
        }
    }
    None
}

fn is_rust_operator_punct(s: &str) -> bool {
    matches!(
        s,
        "+" | "-" | "*" | "/" | "%" | "=" | "==" | "!=" | "<" | ">" | "<=" | ">="
            | "&&" | "||" | "!" | "&" | "|" | "^" | "<<" | ">>"
            | "+=" | "-=" | "*=" | "/=" | "%=" | "&=" | "|=" | "^=" | "<<=" | ">>="
            | "->" | "=>" | ".." | "..=" | "?"
    )
}

/// Collects local variable binding `(token_index, name)` pairs from a Rust pattern
/// starting at `start` until a depth-0 token in `stop_at` is reached.
fn collect_pattern_bindings<'a>(
    text: &'a str,
    tokens: &[RustTok],
    start: usize,
    stop_at: &[&str],
) -> (Vec<(usize, &'a str)>, usize) {
    let mut out = Vec::new();
    let mut i = start;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;

    while i < tokens.len() {
        let tok = tokens[i];
        if tok.kind == RustTokKind::Comment {
            i += 1;
            continue;
        }
        let s = tok.text(text);
        let depth = paren + bracket + brace;
        if depth == 0 && stop_at.contains(&s) {
            break;
        }
        match s {
            "(" => { paren += 1; i += 1; continue; }
            ")" => { if paren == 0 { break; } paren -= 1; i += 1; continue; }
            "[" => { bracket += 1; i += 1; continue; }
            "]" => { if bracket == 0 { break; } bracket -= 1; i += 1; continue; }
            "{" => { brace += 1; i += 1; continue; }
            "}" => { if brace == 0 { break; } brace -= 1; i += 1; continue; }
            _ => {}
        }

        if matches!(tok.kind, RustTokKind::Ident | RustTokKind::RawIdent) {
            let name = tok.ident_name(text);
            let is_kw = tok.kind == RustTokKind::Ident && is_rust_keyword(name);
            if !is_kw && name != "_" && !is_pascal_case(name) && !is_screaming_snake(name) {
                let prev_txt = prev_code_idx(tokens, i).map(|p| tokens[p].text(text));
                let next_txt = next_code_idx(tokens, i + 1).map(|n| tokens[n].text(text));
                let is_path_segment = matches!(next_txt, Some("::")) || matches!(prev_txt, Some("::"));
                // Inside `{ field: local_binding }`, `field` before `:` is a field name, not a binding.
                let is_struct_field_label = brace > 0 && matches!(next_txt, Some(":"));
                // Tuple-struct / unit-struct pattern or macro call is not a binding.
                let is_call_or_macro = matches!(next_txt, Some("(") | Some("!"));
                if !is_path_segment && !is_struct_field_label && !is_call_or_macro {
                    out.push((i, name));
                }
            }
        }
        i += 1;
    }

    (out, i)
}

/// Collects parameter bindings from a `fn` parameter list `( ... )` starting at `open_paren_idx`.
fn collect_fn_param_bindings<'a>(
    text: &'a str,
    tokens: &[RustTok],
    open_paren_idx: usize,
) -> Vec<(usize, &'a str)> {
    let mut out = Vec::new();
    let mut i = open_paren_idx + 1;
    while i < tokens.len() {
        let Some(cur) = next_code_idx(tokens, i) else { break };
        if tokens[cur].text(text) == ")" {
            break;
        }
        let (bindings, next_i) = collect_pattern_bindings(text, tokens, cur, &[":", ",", ")"]);
        out.extend(bindings);
        i = next_i;
        // Skip the parameter's type annotation up to the next top-level `,` or `)`
        let mut p = 0usize;
        let mut b = 0usize;
        let mut c = 0usize;
        let mut a = 0usize;
        while i < tokens.len() {
            if tokens[i].kind == RustTokKind::Comment {
                i += 1;
                continue;
            }
            let s = tokens[i].text(text);
            let d = p + b + c + a;
            if d == 0 && s == ")" {
                return out;
            }
            if d == 0 && s == "," {
                i += 1;
                break;
            }
            match s {
                "(" => p += 1,
                ")" => p = p.saturating_sub(1),
                "[" => b += 1,
                "]" => b = b.saturating_sub(1),
                "{" => c += 1,
                "}" => c = c.saturating_sub(1),
                "<" => a += 1,
                ">" => a = a.saturating_sub(1),
                ">>" => a = a.saturating_sub(2),
                _ => {}
            }
            i += 1;
        }
    }
    out
}

/// Checks if a `|` at `bar_idx` starts a Rust closure parameter list `|...|`,
/// returning `(bindings, closing_bar_idx)` if so.
fn try_parse_closure_params<'a>(
    text: &'a str,
    tokens: &[RustTok],
    bar_idx: usize,
) -> Option<(Vec<(usize, &'a str)>, usize)> {
    let prev_txt = prev_code_idx(tokens, bar_idx).map(|p| tokens[p].text(text));
    let can_start_closure = match prev_txt {
        None => true,
        Some(s) => matches!(
            s,
            "move" | "async" | "(" | "[" | "{" | "," | ";" | "=" | "=>" | "->"
                | "return" | "break" | "in" | ":" | "?" | "&&" | "||" | ".."
        ),
    };
    if !can_start_closure {
        return None;
    }

    // Find matching closing `|` without crossing `;` or unmatched delimiters.
    let mut i = bar_idx + 1;
    let mut p = 0usize;
    let mut b = 0usize;
    let mut c = 0usize;
    let mut close_bar = None;
    while i < tokens.len() {
        if tokens[i].kind == RustTokKind::Comment {
            i += 1;
            continue;
        }
        let s = tokens[i].text(text);
        let d = p + b + c;
        if d == 0 {
            if s == "|" {
                close_bar = Some(i);
                break;
            }
            if matches!(s, ";" | ")" | "]" | "}") {
                return None;
            }
        }
        match s {
            "(" => p += 1,
            ")" => p = p.saturating_sub(1),
            "[" => b += 1,
            "]" => b = b.saturating_sub(1),
            "{" => c += 1,
            "}" => c = c.saturating_sub(1),
            _ => {}
        }
        i += 1;
    }
    let close_idx = close_bar?;

    let mut out = Vec::new();
    let mut cur = bar_idx + 1;
    while cur < close_idx {
        let Some(pos) = next_code_idx(tokens, cur) else { break };
        if pos >= close_idx {
            break;
        }
        let (bindings, next_i) = collect_pattern_bindings(text, tokens, pos, &[":", ",", "|"]);
        out.extend(bindings);
        cur = next_i;
        let mut dp = 0usize;
        let mut db = 0usize;
        let mut dc = 0usize;
        let mut da = 0usize;
        while cur < close_idx {
            if tokens[cur].kind == RustTokKind::Comment {
                cur += 1;
                continue;
            }
            let s = tokens[cur].text(text);
            let d = dp + db + dc + da;
            if d == 0 && s == "," {
                cur += 1;
                break;
            }
            match s {
                "(" => dp += 1,
                ")" => dp = dp.saturating_sub(1),
                "[" => db += 1,
                "]" => db = db.saturating_sub(1),
                "{" => dc += 1,
                "}" => dc = dc.saturating_sub(1),
                "<" => da += 1,
                ">" => da = da.saturating_sub(1),
                ">>" => da = da.saturating_sub(2),
                _ => {}
            }
            cur += 1;
        }
    }

    Some((out, close_idx))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RustScopeKind {
    Block,
    MatchBody,
    Expr { depth: usize },
}

struct RustScope<'a> {
    kind: RustScopeKind,
    locals: HashSet<&'a str>,
}

fn rust(text: &str) -> Vec<StyleSpan> {
    let tokens = tokenize_rust(text);
    let mut spans = Vec::with_capacity(tokens.len());

    // Pass 2: collect all file/module/impl `const` and `static` declarations as globals.
    let mut globals: HashSet<&str> = HashSet::new();
    let mut global_decl_indices: HashSet<usize> = HashSet::new();
    for i in 0..tokens.len() {
        if tokens[i].kind != RustTokKind::Ident {
            continue;
        }
        let kw = tokens[i].text(text);
        if kw == "static" {
            let Some(mut n) = next_code_idx(&tokens, i + 1) else { continue };
            if tokens[n].kind == RustTokKind::Ident && tokens[n].text(text) == "mut" {
                let Some(n2) = next_code_idx(&tokens, n + 1) else { continue };
                n = n2;
            }
            if matches!(tokens[n].kind, RustTokKind::Ident | RustTokKind::RawIdent) {
                let name = tokens[n].ident_name(text);
                if name != "_" && !(tokens[n].kind == RustTokKind::Ident && is_rust_keyword(name)) {
                    globals.insert(name);
                    global_decl_indices.insert(n);
                }
            }
        } else if kw == "const" {
            let prev_txt = prev_code_idx(&tokens, i).map(|p| tokens[p].text(text));
            if matches!(prev_txt, Some("*") | Some("raw")) {
                continue;
            }
            let Some(n) = next_code_idx(&tokens, i + 1) else { continue };
            if matches!(tokens[n].kind, RustTokKind::Ident | RustTokKind::RawIdent) {
                let name = tokens[n].ident_name(text);
                if name != "_"
                    && !(tokens[n].kind == RustTokKind::Ident
                        && (is_rust_keyword(name) || matches!(name, "fn" | "unsafe" | "extern")))
                {
                    globals.insert(name);
                    global_decl_indices.insert(n);
                }
            }
        }
    }

    // Pass 3: lexical scope tracking + token classification.
    let mut scopes: Vec<RustScope<'_>> = vec![RustScope {
        kind: RustScopeKind::Block,
        locals: HashSet::new(),
    }];
    let mut pending_block_locals: Vec<&str> = Vec::new();
    let mut pending_match_arm_locals: Vec<&str> = Vec::new();
    let mut local_decl_indices: HashSet<usize> = HashSet::new();
    let mut expect_match_brace = false;
    let mut brace_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut attr_bracket_depth: Option<usize> = None;
    let mut expect_match_arm_pattern = false;

    let mut i = 0usize;
    while i < tokens.len() {
        let tok = tokens[i];
        let s = tok.text(text);

        // Comments, strings, chars, lifetimes, numbers
        match tok.kind {
            RustTokKind::Comment => {
                spans.push(StyleSpan { start: tok.start, end: tok.end, kind: TokenKind::Comment });
                i += 1;
                continue;
            }
            RustTokKind::String | RustTokKind::Char => {
                spans.push(StyleSpan { start: tok.start, end: tok.end, kind: TokenKind::String });
                i += 1;
                continue;
            }
            RustTokKind::Lifetime => {
                spans.push(StyleSpan { start: tok.start, end: tok.end, kind: TokenKind::Attribute });
                i += 1;
                continue;
            }
            RustTokKind::Number => {
                let kind = if attr_bracket_depth.is_some() { TokenKind::Attribute } else { TokenKind::Number };
                spans.push(StyleSpan { start: tok.start, end: tok.end, kind });
                i += 1;
                continue;
            }
            _ => {}
        }

        // Inside `#[...]` / `#![...]` attribute
        if let Some(target_depth) = attr_bracket_depth {
            if s == "[" {
                bracket_depth += 1;
            } else if s == "]" {
                bracket_depth = bracket_depth.saturating_sub(1);
                if bracket_depth == target_depth {
                    attr_bracket_depth = None;
                }
            }
            spans.push(StyleSpan { start: tok.start, end: tok.end, kind: TokenKind::Attribute });
            i += 1;
            continue;
        }

        // Attribute start: `#[` or `#![`
        if s == "#" {
            let next1 = next_code_idx(&tokens, i + 1);
            let is_outer = next1.is_some_and(|n| tokens[n].text(text) == "[");
            let is_inner = next1.is_some_and(|n| {
                tokens[n].text(text) == "!"
                    && next_code_idx(&tokens, n + 1).is_some_and(|n2| tokens[n2].text(text) == "[")
            });
            if is_outer || is_inner {
                attr_bracket_depth = Some(bracket_depth);
                spans.push(StyleSpan { start: tok.start, end: tok.end, kind: TokenKind::Attribute });
                i += 1;
                continue;
            }
        }

        // Match arm pattern scan when at the start of an arm inside a `MatchBody`
        if expect_match_arm_pattern
            && scopes.last().is_some_and(|sc| sc.kind == RustScopeKind::MatchBody)
            && s != "}"
        {
            expect_match_arm_pattern = false;
            // Verify there is an `=>` at this arm depth before `;` or `}`
            let mut scan = i;
            let mut dp = 0usize;
            let mut db = 0usize;
            let mut dc = 0usize;
            let mut has_arrow = false;
            while scan < tokens.len() {
                if tokens[scan].kind == RustTokKind::Comment {
                    scan += 1;
                    continue;
                }
                let t = tokens[scan].text(text);
                let d = dp + db + dc;
                if d == 0 {
                    if t == "=>" {
                        has_arrow = true;
                        break;
                    }
                    if matches!(t, ";" | "}") {
                        break;
                    }
                }
                match t {
                    "(" => dp += 1,
                    ")" => dp = dp.saturating_sub(1),
                    "[" => db += 1,
                    "]" => db = db.saturating_sub(1),
                    "{" => dc += 1,
                    "}" => dc = dc.saturating_sub(1),
                    _ => {}
                }
                scan += 1;
            }
            if has_arrow {
                let (bindings, _) = collect_pattern_bindings(text, &tokens, i, &["=>", "if"]);
                for (b_idx, name) in bindings {
                    local_decl_indices.insert(b_idx);
                    pending_match_arm_locals.push(name);
                }
            }
        }

        // Handle punctuation & scope transitions
        if tok.kind == RustTokKind::Punct {
            let cur_depth = brace_depth + paren_depth + bracket_depth;
            if s == "{" {
                brace_depth += 1;
                let mut locals = HashSet::new();
                for name in pending_block_locals.drain(..) {
                    locals.insert(name);
                }
                let kind = if expect_match_brace {
                    expect_match_brace = false;
                    expect_match_arm_pattern = true;
                    RustScopeKind::MatchBody
                } else {
                    RustScopeKind::Block
                };
                scopes.push(RustScope { kind, locals });
            } else if s == "}" {
                // Close any single-expression scopes first, then pop the matching block scope.
                while let Some(top) = scopes.last() {
                    if matches!(top.kind, RustScopeKind::Expr { depth } if depth >= cur_depth) {
                        scopes.pop();
                    } else {
                        break;
                    }
                }
                if scopes.len() > 1 {
                    if let Some(top) = scopes.last() {
                        if matches!(top.kind, RustScopeKind::Block | RustScopeKind::MatchBody) {
                            scopes.pop();
                        }
                    }
                }
                brace_depth = brace_depth.saturating_sub(1);
                if scopes.last().is_some_and(|sc| sc.kind == RustScopeKind::MatchBody) {
                    expect_match_arm_pattern = true;
                }
            } else if s == "(" {
                paren_depth += 1;
            } else if s == ")" {
                while let Some(top) = scopes.last() {
                    if matches!(top.kind, RustScopeKind::Expr { depth } if depth >= cur_depth) {
                        scopes.pop();
                    } else {
                        break;
                    }
                }
                paren_depth = paren_depth.saturating_sub(1);
            } else if s == "[" {
                bracket_depth += 1;
            } else if s == "]" {
                while let Some(top) = scopes.last() {
                    if matches!(top.kind, RustScopeKind::Expr { depth } if depth >= cur_depth) {
                        scopes.pop();
                    } else {
                        break;
                    }
                }
                bracket_depth = bracket_depth.saturating_sub(1);
            } else if s == ";" {
                pending_block_locals.clear();
                pending_match_arm_locals.clear();
                while let Some(top) = scopes.last() {
                    if matches!(top.kind, RustScopeKind::Expr { depth } if depth >= cur_depth) {
                        scopes.pop();
                    } else {
                        break;
                    }
                }
            } else if s == "," {
                while let Some(top) = scopes.last() {
                    if matches!(top.kind, RustScopeKind::Expr { depth } if depth >= cur_depth) {
                        scopes.pop();
                    } else {
                        break;
                    }
                }
                if scopes.last().is_some_and(|sc| sc.kind == RustScopeKind::MatchBody) {
                    expect_match_arm_pattern = true;
                }
            } else if s == "=>" {
                let arm_locals: HashSet<&str> = pending_match_arm_locals.drain(..).collect();
                if !arm_locals.is_empty() {
                    let next_is_brace = next_code_idx(&tokens, i + 1)
                        .is_some_and(|n| tokens[n].text(text) == "{");
                    if next_is_brace {
                        pending_block_locals.extend(arm_locals);
                    } else {
                        scopes.push(RustScope {
                            kind: RustScopeKind::Expr { depth: cur_depth },
                            locals: arm_locals,
                        });
                    }
                }
            } else if s == "|" {
                if let Some((bindings, close_idx)) = try_parse_closure_params(text, &tokens, i) {
                    let mut locals = HashSet::new();
                    for (b_idx, name) in bindings {
                        local_decl_indices.insert(b_idx);
                        locals.insert(name);
                    }
                    if !locals.is_empty() {
                        // Look past optional `-> RetType` to see whether body starts with `{`
                        let mut body_start = next_code_idx(&tokens, close_idx + 1);
                        if body_start.is_some_and(|n| tokens[n].text(text) == "->") {
                            let mut p = body_start.unwrap() + 1;
                            while p < tokens.len() && tokens[p].text(text) != "{" && tokens[p].text(text) != ";" {
                                p += 1;
                            }
                            body_start = next_code_idx(&tokens, p);
                        }
                        if body_start.is_some_and(|n| tokens[n].text(text) == "{") {
                            pending_block_locals.extend(locals);
                        } else {
                            scopes.push(RustScope {
                                kind: RustScopeKind::Expr { depth: cur_depth },
                                locals,
                            });
                        }
                    }
                }
            }

            if is_rust_operator_punct(s) {
                spans.push(StyleSpan { start: tok.start, end: tok.end, kind: TokenKind::Operator });
            }
            i += 1;
            continue;
        }

        // Identifiers & Keywords
        let name = tok.ident_name(text);
        let is_raw = tok.kind == RustTokKind::RawIdent;
        let prev_idx = prev_code_idx(&tokens, i);
        let next_idx = next_code_idx(&tokens, i + 1);
        let prev_txt = prev_idx.map(|p| tokens[p].text(text));
        let next_txt = next_idx.map(|n| tokens[n].text(text));

        // 1. Handle binding-introducing keywords
        if !is_raw && s == "let" {
            spans.push(StyleSpan { start: tok.start, end: tok.end, kind: TokenKind::Keyword });
            let is_cond_let = matches!(prev_txt, Some("if") | Some("while") | Some("&&"));
            if let Some(pat_start) = next_idx {
                let (bindings, _) = collect_pattern_bindings(text, &tokens, pat_start, &[":", "=", ";"]);
                for (b_idx, b_name) in bindings {
                    local_decl_indices.insert(b_idx);
                    if is_cond_let {
                        pending_block_locals.push(b_name);
                    } else if let Some(scope) = scopes.last_mut() {
                        scope.locals.insert(b_name);
                    }
                }
            }
            i += 1;
            continue;
        }

        if !is_raw && s == "for" {
            spans.push(StyleSpan { start: tok.start, end: tok.end, kind: TokenKind::Keyword });
            // Distinguish `for pat in iter` from `impl Trait for Type` / HRTB `for<'a>`
            let is_hrtb = matches!(next_txt, Some("<"));
            if !is_hrtb {
                if let Some(pat_start) = next_idx {
                    let (bindings, end_i) = collect_pattern_bindings(text, &tokens, pat_start, &["in", "{", ";"]);
                    if end_i < tokens.len() && tokens[end_i].text(text) == "in" {
                        for (b_idx, b_name) in bindings {
                            local_decl_indices.insert(b_idx);
                            pending_block_locals.push(b_name);
                        }
                    }
                }
            }
            i += 1;
            continue;
        }

        if !is_raw && s == "match" {
            spans.push(StyleSpan { start: tok.start, end: tok.end, kind: TokenKind::Keyword });
            expect_match_brace = true;
            i += 1;
            continue;
        }

        if !is_raw && s == "fn" {
            spans.push(StyleSpan { start: tok.start, end: tok.end, kind: TokenKind::Keyword });
            // Find parameter list `(` of `fn name<...>(params)` (ignore `fn(i32)` function pointer types)
            if let Some(fn_name_idx) = next_idx {
                if matches!(tokens[fn_name_idx].kind, RustTokKind::Ident | RustTokKind::RawIdent) {
                    let mut p = fn_name_idx + 1;
                    let mut angle = 0usize;
                    while p < tokens.len() {
                        if tokens[p].kind == RustTokKind::Comment {
                            p += 1;
                            continue;
                        }
                        let t = tokens[p].text(text);
                        if angle == 0 && t == "(" {
                            let bindings = collect_fn_param_bindings(text, &tokens, p);
                            for (b_idx, b_name) in bindings {
                                local_decl_indices.insert(b_idx);
                                pending_block_locals.push(b_name);
                            }
                            break;
                        }
                        match t {
                            "<" => angle += 1,
                            ">" => angle = angle.saturating_sub(1),
                            ">>" => angle = angle.saturating_sub(2),
                            "{" | ";" => break,
                            _ => {}
                        }
                        p += 1;
                    }
                }
            }
            i += 1;
            continue;
        }

        // Weak keyword `union Name`
        if !is_raw && s == "union" && next_idx.is_some_and(|n| matches!(tokens[n].kind, RustTokKind::Ident | RustTokKind::RawIdent)) {
            spans.push(StyleSpan { start: tok.start, end: tok.end, kind: TokenKind::Keyword });
            i += 1;
            continue;
        }

        // 2. Macro invocation: `ident!` followed by `(`, `[`, `{`, or `macro_rules! ident`
        if let Some(bang_idx) = next_idx {
            if tokens[bang_idx].text(text) == "!" && tokens[bang_idx].start == tok.end {
                let after_bang = next_code_idx(&tokens, bang_idx + 1).map(|n| tokens[n].text(text));
                let is_macro = matches!(after_bang, Some("(") | Some("[") | Some("{"))
                    || (name == "macro_rules" && after_bang.is_some());
                if is_macro {
                    let kind = if name == "macro_rules" { TokenKind::Keyword } else { TokenKind::Macro };
                    spans.push(StyleSpan { start: tok.start, end: tokens[bang_idx].end, kind });
                    i = bang_idx + 1;
                    continue;
                }
            }
        }

        // 3. Explicit binding declarations
        if local_decl_indices.contains(&i) {
            spans.push(StyleSpan { start: tok.start, end: tok.end, kind: TokenKind::LocalVariable });
            i += 1;
            continue;
        }
        if global_decl_indices.contains(&i) {
            spans.push(StyleSpan { start: tok.start, end: tok.end, kind: TokenKind::GlobalVariable });
            i += 1;
            continue;
        }

        // 4. Rust keywords (including `.await`)
        if !is_raw && is_rust_keyword(s) {
            spans.push(StyleSpan { start: tok.start, end: tok.end, kind: TokenKind::Keyword });
            i += 1;
            continue;
        }

        // 5. Function name declaration
        if matches!(prev_txt, Some("fn")) {
            spans.push(StyleSpan { start: tok.start, end: tok.end, kind: TokenKind::Function });
            i += 1;
            continue;
        }

        // 6. Type declaration or primitive/PascalCase type
        if matches!(prev_txt, Some("struct") | Some("enum") | Some("trait") | Some("type") | Some("union"))
            || (!is_raw && is_rust_primitive_type(s))
            || is_pascal_case(name)
        {
            spans.push(StyleSpan { start: tok.start, end: tok.end, kind: TokenKind::Type });
            i += 1;
            continue;
        }

        // 7. Function or method call: `foo(...)` or `foo::<...>(...)`
        let is_call = matches!(next_txt, Some("("))
            || (matches!(next_txt, Some("::"))
                && next_idx
                    .and_then(|n| next_code_idx(&tokens, n + 1))
                    .is_some_and(|n2| tokens[n2].text(text) == "<"));
        if is_call {
            spans.push(StyleSpan { start: tok.start, end: tok.end, kind: TokenKind::Function });
            i += 1;
            continue;
        }

        // 8. Field accesses (`.field`), module path prefixes (`foo::`), and struct field labels (`field: val`)
        let is_member_access = matches!(prev_txt, Some("."));
        let is_path_prefix = matches!(next_txt, Some("::"));
        let is_struct_field_init = matches!(next_txt, Some(":"));
        let is_path_qualified = matches!(prev_txt, Some("::"));

        // 9. Local variable usage (active lexical scope, unless member/path/field label)
        if !is_member_access && !is_path_prefix && !is_path_qualified && !is_struct_field_init {
            let in_local_scope = scopes.iter().rev().any(|sc| sc.locals.contains(name))
                || pending_match_arm_locals.contains(&name)
                || pending_block_locals.contains(&name);
            if in_local_scope {
                spans.push(StyleSpan { start: tok.start, end: tok.end, kind: TokenKind::LocalVariable });
                i += 1;
                continue;
            }
        }

        // 10. Global variable usage (declared `const`/`static` or `SCREAMING_SNAKE_CASE` constant)
        if !is_member_access && !is_path_prefix && !is_struct_field_init {
            if globals.contains(name) || is_screaming_snake(name) {
                spans.push(StyleSpan { start: tok.start, end: tok.end, kind: TokenKind::GlobalVariable });
                i += 1;
                continue;
            }
        }

        i += 1;
    }

    spans
}

fn python(text: &str) -> Vec<StyleSpan> {
    generic_code(text,
        r"\b(?:and|as|assert|async|await|break|class|continue|def|del|elif|else|except|False|finally|for|from|global|if|import|in|is|lambda|None|nonlocal|not|or|pass|raise|return|True|try|while|with|yield)\b",
        r"\b(?:bool|bytes|dict|float|frozenset|int|list|object|set|str|tuple|type)\b",
        r"(?m)#[^\n]*", r#"(?s)(?:[rubfRUBF]{0,2})(?:\"\"\".*?\"\"\"|'''.*?'''|\"(?:\\.|[^\"\\])*\"|'(?:\\.|[^'\\])*')"#, None)
}

fn c_family(text: &str) -> Vec<StyleSpan> {
    let mut spans = generic_code(text,
        r"\b(?:auto|break|case|catch|class|const|constexpr|continue|default|delete|do|else|enum|extern|false|for|friend|if|inline|namespace|new|nullptr|private|protected|public|return|sizeof|static|struct|switch|template|this|throw|true|try|typedef|typename|union|using|virtual|volatile|while)\b",
        r"\b(?:bool|char|double|float|int|long|short|signed|unsigned|void|wchar_t|string|size_t)\b",
        r"(?m)//[^\n]*|(?s)/\*.*?\*/", r#"(?s)\"(?:\\.|[^\"\\])*\"|'(?:\\.|[^'\\])*'"#, None);
    spans.extend(regex_spans(text, r"(?m)^\s*#[A-Za-z_]+[^\n]*", TokenKind::Preprocessor));
    normalize(spans)
}

fn javascript(text: &str) -> Vec<StyleSpan> {
    generic_code(text,
        r"\b(?:async|await|break|case|catch|class|const|continue|debugger|default|delete|do|else|export|extends|false|finally|for|from|function|get|if|import|in|instanceof|let|new|null|of|return|set|static|super|switch|this|throw|true|try|typeof|undefined|var|void|while|with|yield)\b",
        r"\b(?:Array|Boolean|Date|Error|Map|Number|Object|Promise|RegExp|Set|String|Symbol|WeakMap|WeakSet)\b",
        r"(?m)//[^\n]*|(?s)/\*.*?\*/", r#"(?s)`(?:\\.|[^`\\])*`|\"(?:\\.|[^\"\\])*\"|'(?:\\.|[^'\\])*'"#, None)
}

fn json(text: &str) -> Vec<StyleSpan> {
    let mut spans = regex_capture_spans(text, r#"(\"(?:\\.|[^\"\\])*\")\s*:"#, 1, TokenKind::Keyword);
    spans.extend(regex_spans(text, r#"\"(?:\\.|[^\"\\])*\""#, TokenKind::String));
    spans.extend(regex_spans(text, r"\b-?(?:0|[1-9]\d*)(?:\.\d+)?(?:[eE][+-]?\d+)?\b", TokenKind::Number));
    spans.extend(regex_spans(text, r"\b(?:true|false|null)\b", TokenKind::Keyword));
    normalize(spans)
}

fn config(text: &str) -> Vec<StyleSpan> {
    let mut spans = scan_comments_and_strings(
        text,
        r"(?m)#[^\n]*",
        r#"(?s)\"(?:\\.|[^\"\\])*\"|'(?:\\.|[^'\\])*'"#,
    );
    spans.extend(regex_capture_spans(text, r"(?m)^\s*([A-Za-z0-9_.-]+)\s*[:=]", 1, TokenKind::Keyword));
    spans.extend(regex_spans(text, r"\b-?\d+(?:\.\d+)?\b", TokenKind::Number));
    normalize(spans)
}

fn markup(text: &str) -> Vec<StyleSpan> {
    let mut spans = scan_comments_and_strings(
        text,
        r"(?s)<!--.*?-->|/\*.*?\*/",
        r#"(?s)\"(?:\\.|[^\"\\])*\"|'(?:\\.|[^'\\])*'"#,
    );
    spans.extend(regex_spans(text, r"</?[A-Za-z][A-Za-z0-9:_-]*", TokenKind::Keyword));
    spans.extend(regex_capture_spans(text, r"\b([A-Za-z_:][-A-Za-z0-9_:.]*)\s*=", 1, TokenKind::Attribute));
    spans.extend(regex_spans(text, r"#[0-9A-Fa-f]{3,8}\b|\b\d+(?:\.\d+)?(?:px|em|rem|%|vh|vw)?\b", TokenKind::Number));
    normalize(spans)
}

fn markdown(text: &str) -> Vec<StyleSpan> {
    let mut spans = regex_spans(text, r"(?m)^#{1,6}[^\n]*", TokenKind::Heading);
    spans.extend(regex_spans(text, r"\[[^\]]+\]\([^\)]+\)", TokenKind::Link));
    spans.extend(regex_spans(text, r"(?s)```.*?```|`[^`\n]+`", TokenKind::String));
    normalize(spans)
}

fn pascal(text: &str) -> Vec<StyleSpan> {
    generic_code(text,
        r"(?i)\b(?:and|array|asm|begin|case|class|const|constructor|destructor|div|do|downto|else|end|except|exports|file|finalization|finally|for|function|goto|if|implementation|in|inherited|initialization|inline|interface|label|mod|nil|not|object|of|operator|or|packed|procedure|program|property|raise|record|repeat|resourcestring|set|shl|shr|then|threadvar|to|try|type|unit|until|uses|var|while|with|xor)\b",
        r"(?i)\b(?:Boolean|Byte|Char|Double|Extended|Integer|LongInt|Pointer|Real|ShortInt|Single|SmallInt|String|Word)\b",
        r"(?s)\{.*?\}|\(\*.*?\*\)|(?m)//[^\n]*", r#"'(?:''|[^'])*'"#, None)
}

fn generic_code(
    text: &str,
    keywords: &str,
    types: &str,
    comments: &str,
    strings: &str,
    macros: Option<&str>,
) -> Vec<StyleSpan> {
    // Scan comments and strings together in one left-to-right pass so a string
    // containing `//` or `#` is never split by a comment, and a quote inside a
    // comment never opens an unterminated string across the rest of the file.
    let mut spans = scan_comments_and_strings(text, comments, strings);
    spans.extend(regex_spans(text, keywords, TokenKind::Keyword));
    spans.extend(regex_spans(text, types, TokenKind::Type));
    spans.extend(regex_spans(text, r"\b(?:0x[0-9A-Fa-f]+|0b[01]+|\d+(?:\.\d+)?)\b", TokenKind::Number));
    spans.extend(regex_capture_spans(text, r"\b([A-Za-z_][A-Za-z0-9_]*)\s*\(", 1, TokenKind::Function));
    if let Some(pattern) = macros {
        spans.extend(regex_spans(text, pattern, TokenKind::Macro));
    }
    normalize(spans)
}

fn scan_comments_and_strings(text: &str, comments: &str, strings: &str) -> Vec<StyleSpan> {
    let combined = format!("(?P<c>{comments})|(?P<s>{strings})");
    let Some(re) = compiled_regex(&combined) else {
        let mut fallback = regex_spans(text, comments, TokenKind::Comment);
        fallback.extend(regex_spans(text, strings, TokenKind::String));
        return fallback;
    };
    let mut out = Vec::new();
    for caps in re.captures_iter(text) {
        if let Some(m) = caps.name("c") {
            out.push(StyleSpan { start: m.start(), end: m.end(), kind: TokenKind::Comment });
        } else if let Some(m) = caps.name("s") {
            out.push(StyleSpan { start: m.start(), end: m.end(), kind: TokenKind::String });
        }
    }
    out
}

/// Content-hash helper for caching highlighted spans without extra dependencies.
pub fn content_hash(language: &str, theme_name: &str, text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    language.hash(&mut h);
    theme_name.hash(&mut h);
    text.hash(&mut h);
    h.finish()
}

/// Result produced asynchronously by [`SyntaxWorkerPool`].
#[derive(Debug, Clone)]
pub struct SyntaxResult {
    pub tab_key: u64,
    pub revision: u64,
    pub hash: u64,
    pub spans: Vec<StyleSpan>,
}

struct SyntaxJob {
    tab_key: u64,
    revision: u64,
    language: String,
    text: String,
    theme: Theme,
}

/// Bounded (max 2 worker threads) background syntax highlighter with per-tab
/// content-hash caching and stale-revision discard.
pub struct SyntaxWorkerPool {
    tx: std::sync::mpsc::Sender<SyntaxJob>,
    rx: std::sync::mpsc::Receiver<SyntaxResult>,
    latest_revision: std::sync::Arc<Mutex<HashMap<u64, u64>>>,
    cache: Mutex<HashMap<u64, (u64, Vec<StyleSpan>)>>,
}

impl SyntaxWorkerPool {
    pub fn new() -> Self {
        Self::with_wake(|| {})
    }

    pub fn with_wake(wake: impl Fn() + Send + Sync + 'static) -> Self {
        let (job_tx, job_rx) = std::sync::mpsc::channel::<SyntaxJob>();
        let (res_tx, res_rx) = std::sync::mpsc::channel::<SyntaxResult>();
        let shared_rx = std::sync::Arc::new(Mutex::new(job_rx));
        let latest_revision: std::sync::Arc<Mutex<HashMap<u64, u64>>> =
            std::sync::Arc::new(Mutex::new(HashMap::new()));
        let wake: std::sync::Arc<dyn Fn() + Send + Sync> = std::sync::Arc::new(wake);

        for idx in 0..2 {
            let rx = std::sync::Arc::clone(&shared_rx);
            let tx = res_tx.clone();
            let revisions = std::sync::Arc::clone(&latest_revision);
            let wake = std::sync::Arc::clone(&wake);
            let _ = std::thread::Builder::new()
                .name(format!("umbra-syntax-{idx}"))
                .spawn(move || loop {
                    let job = {
                        let Ok(guard) = rx.lock() else { break };
                        guard.recv()
                    };
                    let Ok(job) = job else { break };
                    let is_stale = revisions
                        .lock()
                        .ok()
                        .and_then(|map| map.get(&job.tab_key).copied())
                        .is_some_and(|latest| latest > job.revision);
                    if is_stale {
                        continue;
                    }
                    let hash = content_hash(&job.language, &job.theme.name, &job.text);
                    let spans = SyntaxEngine::highlight_with_theme(&job.language, &job.text, &job.theme);
                    let still_current = revisions
                        .lock()
                        .ok()
                        .and_then(|map| map.get(&job.tab_key).copied())
                        .is_none_or(|latest| latest <= job.revision);
                    if still_current
                        && tx
                            .send(SyntaxResult {
                                tab_key: job.tab_key,
                                revision: job.revision,
                                hash,
                                spans,
                            })
                            .is_ok()
                    {
                        wake();
                    }
                });
        }

        Self {
            tx: job_tx,
            rx: res_rx,
            latest_revision,
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// Returns cached spans immediately if content+language+theme match;
    /// otherwise queues a background job and returns `None`.
    pub fn request(&self, tab_key: u64, revision: u64, language: &str, text: &str, theme: &Theme) -> Option<Vec<StyleSpan>> {
        let hash = content_hash(language, &theme.name, text);
        if let Ok(cache) = self.cache.lock() {
            if let Some((cached_hash, spans)) = cache.get(&tab_key) {
                if *cached_hash == hash {
                    return Some(spans.clone());
                }
            }
        }
        if let Ok(mut rev) = self.latest_revision.lock() {
            rev.insert(tab_key, revision);
        }
        let _ = self.tx.send(SyntaxJob {
            tab_key,
            revision,
            language: language.to_owned(),
            text: text.to_owned(),
            theme: theme.clone(),
        });
        None
    }

    /// Drains ready results, updating the per-tab cache and discarding stale revisions.
    pub fn poll(&self) -> Vec<SyntaxResult> {
        let mut ready = Vec::new();
        while let Ok(res) = self.rx.try_recv() {
            let is_stale = self
                .latest_revision
                .lock()
                .ok()
                .and_then(|map| map.get(&res.tab_key).copied())
                .is_some_and(|latest| latest > res.revision);
            if is_stale {
                continue;
            }
            if let Ok(mut cache) = self.cache.lock() {
                if cache.len() > 64 {
                    cache.clear();
                }
                cache.insert(res.tab_key, (res.hash, res.spans.clone()));
            }
            ready.push(res);
        }
        ready
    }
}

impl Default for SyntaxWorkerPool {
    fn default() -> Self {
        Self::new()
    }
}

fn keyword_list_spans(text:&str,words:&[String],kind:TokenKind)->Vec<StyleSpan>{
    let clean:Vec<_>=words.iter().map(|w|w.trim()).filter(|w|!w.is_empty()).map(regex::escape).collect();
    if clean.is_empty(){return Vec::new();}
    let pattern=format!(r"\b(?:{})\b",clean.join("|"));
    regex_spans(text,&pattern,kind)
}

fn compiled_regex(pattern: &str) -> Option<Regex> {
    static CACHE: OnceLock<Mutex<HashMap<String, Regex>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(map) = cache.lock() {
        if let Some(existing) = map.get(pattern) {
            return Some(existing.clone());
        }
    }
    let compiled = Regex::new(pattern).ok()?;
    if let Ok(mut map) = cache.lock() {
        if map.len() > 256 { map.clear(); }
        map.insert(pattern.to_owned(), compiled.clone());
    }
    Some(compiled)
}

fn regex_spans(text: &str, pattern: &str, kind: TokenKind) -> Vec<StyleSpan> {
    compiled_regex(pattern)
        .map(|regex| regex.find_iter(text).map(|m| StyleSpan { start: m.start(), end: m.end(), kind }).collect())
        .unwrap_or_default()
}

fn regex_capture_spans(text: &str, pattern: &str, group: usize, kind: TokenKind) -> Vec<StyleSpan> {
    compiled_regex(pattern)
        .map(|regex| regex.captures_iter(text).filter_map(|caps| caps.get(group)).map(|m| StyleSpan { start: m.start(), end: m.end(), kind }).collect())
        .unwrap_or_default()
}

fn normalize(mut spans: Vec<StyleSpan>) -> Vec<StyleSpan> {
    spans.sort_by_key(|s| (s.start, std::cmp::Reverse(s.end), priority(s.kind)));
    let mut out: Vec<StyleSpan> = Vec::with_capacity(spans.len());
    let mut active: Vec<(usize, u8)> = Vec::new();
    for span in spans {
        if span.start >= span.end {
            continue;
        }
        let prio = priority(span.kind);
        active.retain(|&(end, _)| end > span.start);
        if active.iter().any(|&(end, existing_prio)| end >= span.end && existing_prio <= prio) {
            continue;
        }
        active.push((span.end, prio));
        out.push(span);
    }
    out
}

fn priority(kind: TokenKind) -> u8 {
    match kind {
        TokenKind::Comment => 0,
        TokenKind::String => 1,
        TokenKind::Attribute | TokenKind::Preprocessor => 2,
        TokenKind::Keyword | TokenKind::Macro => 3,
        TokenKind::Type | TokenKind::Number => 4,
        TokenKind::Function => 5,
        TokenKind::GlobalVariable => 6,
        TokenKind::LocalVariable => 7,
        TokenKind::Operator => 8,
        TokenKind::Heading | TokenKind::Link => 5,
        TokenKind::Plain => 9,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_highlighting_finds_keywords_strings_and_comments() {
        let code = "fn main() { // hello\n let s = \"world\"; }";
        let spans = SyntaxEngine::highlight("Rust", code);
        assert!(spans.iter().any(|s| s.kind == TokenKind::Keyword && &code[s.start..s.end] == "fn"));
        assert!(spans.iter().any(|s| s.kind == TokenKind::Keyword && &code[s.start..s.end] == "let"));
        assert!(spans.iter().any(|s| s.kind == TokenKind::String && &code[s.start..s.end] == "\"world\""));
        assert!(spans.iter().any(|s| s.kind == TokenKind::Comment));
    }

    #[test]
    fn rust_highlights_globals_locals_keywords_and_respects_scopes() {
        let code = r##"
pub const MAX_TOKENS: u32 = 4096;
static mut GLOBAL_STATE: usize = 0;

#[derive(Debug)]
pub const fn helper(base: usize) -> usize {
    base + MAX_TOKENS as usize
}

pub async fn compute(input: &str, mut scale: usize) -> usize {
    let url = "http://127.0.0.1:8080"; // don't break "strings"
    let (first, mut total) = (1_000usize, GLOBAL_STATE);
    for idx in 0..scale {
        if let Some(digit) = input.len().checked_add(idx) {
            total += digit + first + ID_OK;
        }
    }
    let doubled = [total].iter().map(|v| v * 2).next().unwrap_or(0);
    match Some(doubled) {
        Some(val) if val > 0 => val + helper(scale) + url.len(),
        None => 0,
    }
}
"##;
        let spans = SyntaxEngine::highlight("Rust", code);
        let kinds_of = |needle: &str| -> Vec<TokenKind> {
            spans
                .iter()
                .filter(|s| &code[s.start..s.end] == needle)
                .map(|s| s.kind)
                .collect()
        };

        // Keywords properly highlighted (including `const`, `static`, `async`, `pub`, `let`, `mut`, `for`, `in`, `if`, `match`)
        for kw in ["pub", "const", "static", "mut", "fn", "async", "let", "for", "in", "if", "match", "as"] {
            assert!(
                kinds_of(kw).iter().all(|&k| k == TokenKind::Keyword) && !kinds_of(kw).is_empty(),
                "expected keyword `{kw}`, got {:?}",
                kinds_of(kw)
            );
        }

        // Global variables (declarations + usages + SCREAMING_SNAKE_CASE imported constants)
        assert_eq!(kinds_of("MAX_TOKENS"), vec![TokenKind::GlobalVariable, TokenKind::GlobalVariable]);
        assert_eq!(kinds_of("GLOBAL_STATE"), vec![TokenKind::GlobalVariable, TokenKind::GlobalVariable]);
        assert_eq!(kinds_of("ID_OK"), vec![TokenKind::GlobalVariable]);

        // `const fn helper` must be Function, NOT GlobalVariable
        assert_eq!(kinds_of("helper"), vec![TokenKind::Function, TokenKind::Function]);

        // Local variables (params, let, tuple destructuring, for, if let, closure, match arm & guard)
        assert_eq!(kinds_of("base"), vec![TokenKind::LocalVariable, TokenKind::LocalVariable]);
        assert_eq!(kinds_of("input"), vec![TokenKind::LocalVariable, TokenKind::LocalVariable]);
        assert_eq!(kinds_of("scale"), vec![TokenKind::LocalVariable, TokenKind::LocalVariable, TokenKind::LocalVariable]);
        assert_eq!(kinds_of("url"), vec![TokenKind::LocalVariable, TokenKind::LocalVariable]);
        assert_eq!(kinds_of("first"), vec![TokenKind::LocalVariable, TokenKind::LocalVariable]);
        assert_eq!(kinds_of("total"), vec![TokenKind::LocalVariable, TokenKind::LocalVariable, TokenKind::LocalVariable]);
        assert_eq!(kinds_of("idx"), vec![TokenKind::LocalVariable, TokenKind::LocalVariable]);
        assert_eq!(kinds_of("digit"), vec![TokenKind::LocalVariable, TokenKind::LocalVariable]);
        assert_eq!(kinds_of("v"), vec![TokenKind::LocalVariable, TokenKind::LocalVariable]);
        assert_eq!(kinds_of("val"), vec![TokenKind::LocalVariable, TokenKind::LocalVariable, TokenKind::LocalVariable]);

        // URL string is NOT split by `//` comment inside quotes
        assert_eq!(kinds_of("\"http://127.0.0.1:8080\""), vec![TokenKind::String]);
        // Attribute & numbers
        assert!(spans.iter().any(|s| s.kind == TokenKind::Attribute && &code[s.start..s.end] == "derive"));
        assert_eq!(kinds_of("1_000usize"), vec![TokenKind::Number]);
    }

    #[test]
    fn rust_does_not_falsely_highlight_fields_or_neq_as_locals_or_macros() {
        let code = "fn f(len: usize, items: Foo) { let ok = items.len != 0 && len != 1; println!(\"{}\", ok); }";
        let spans = SyntaxEngine::highlight("Rust", code);
        let len_spans: Vec<_> = spans
            .iter()
            .filter(|s| &code[s.start..s.end] == "len")
            .collect();
        // Parameter `len` and standalone `len` are LocalVariable; `items.len` field access is NOT.
        assert_eq!(len_spans.len(), 2);
        assert!(len_spans.iter().all(|s| s.kind == TokenKind::LocalVariable));
        assert!(spans.iter().any(|s| s.kind == TokenKind::Macro && &code[s.start..s.end] == "println!"));
        assert!(!spans.iter().any(|s| s.kind == TokenKind::Macro && &code[s.start..s.end] == "len!"));
    }

    #[test]
    fn shipped_json_themes_are_valid_and_resolvable() {
        let store = ThemeStore::at(std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("syntax_highlight_modules"));
        let themes = store.list_all_themes("Plain Text").unwrap();
        for expected in ["Umbra Dark", "Umbra Light", "Green Retro", "Harvest 78"] {
            assert!(
                themes.iter().any(|t| t.display_name.eq_ignore_ascii_case(expected)),
                "missing JSON theme: {expected}"
            );
            let mut settings = Settings::default();
            settings.active_themes.insert("*".into(), expected.into());
            let resolved = store.resolve(&settings, "Rust").unwrap().unwrap();
            let theme = theme_from_config(&resolved.data.config);
            assert!(!theme.background.is_empty());
            assert!(!theme.foreground.is_empty());
            assert_ne!(theme.style(TokenKind::Keyword).foreground, theme.foreground);
            assert_ne!(theme.style(TokenKind::GlobalVariable).foreground, theme.style(TokenKind::LocalVariable).foreground);
        }

        // Default Rust module resolves with distinct colors for keywords, macros, globals, and locals
        let default_rust = store.resolve(&Settings::default(), "Rust").unwrap().unwrap();
        let rust_theme = theme_from_config(&default_rust.data.config);
        assert_ne!(rust_theme.style(TokenKind::Keyword).foreground, rust_theme.foreground);
        assert_ne!(rust_theme.style(TokenKind::Macro).foreground, rust_theme.foreground);
        assert_ne!(rust_theme.style(TokenKind::GlobalVariable).foreground, rust_theme.style(TokenKind::LocalVariable).foreground);
    }

    #[test]
    fn theme_color_overrides_apply_to_resolved_styles() {
        let dir = tempfile::tempdir().unwrap();
        let store = ThemeStore::at(dir.path());
        let src = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("syntax_highlight_modules")
            .join("rust.json");
        let dst = dir.path().join("rust.json");
        std::fs::copy(&src, &dst).unwrap();

        let mut resolved = store.resolve(&Settings::default(), "Rust").unwrap().unwrap();
        resolved.data.config.background_color = "#101820".into();
        resolved.data.config.text_color = "#F0F4F8".into();
        resolved.data.config.items.get_mut("Keyword").unwrap().color = "#FF3366".into();
        resolved.data.config.items.get_mut("Global Variable").unwrap().color = "#00FFAA".into();
        resolved.data.config.items.get_mut("Local Variable").unwrap().color = "#FFD700".into();
        store.write_override(&resolved.base_path, &resolved.data).unwrap();

        let after = store.resolve(&Settings::default(), "Rust").unwrap().unwrap();
        let theme = theme_from_config(&after.data.config);
        assert_eq!(theme.background, "#101820");
        assert_eq!(theme.foreground, "#F0F4F8");
        assert_eq!(theme.style(TokenKind::Keyword).foreground, "#FF3366");
        assert_eq!(theme.style(TokenKind::GlobalVariable).foreground, "#00FFAA");
        assert_eq!(theme.style(TokenKind::LocalVariable).foreground, "#FFD700");
    }

    #[test]
    fn theme_keyword_lists_extend_highlighting() {
        let mut theme=Theme::default();
        theme.keywords.insert("0".into(),vec!["umbra_magic".into()]);
        theme.keywords.insert("1".into(),vec!["UmbraType".into()]);
        let text="umbra_magic value: UmbraType";
        let spans=SyntaxEngine::highlight_with_theme("Plain text",text,&theme);
        assert!(spans.iter().any(|s|s.kind==TokenKind::Keyword&&&text[s.start..s.end]=="umbra_magic"));
        assert!(spans.iter().any(|s|s.kind==TokenKind::Type&&&text[s.start..s.end]=="UmbraType"));
    }

    #[test]
    fn unified_comment_and_string_scanner_prevents_corruption() {
        let cpp = "const char* u = \"http://example.com\"; // don't break \"quotes\"\nint x = 1;";
        let spans = SyntaxEngine::highlight("C++", cpp);
        assert!(spans.iter().any(|s| s.kind == TokenKind::String && &cpp[s.start..s.end] == "\"http://example.com\""));
        assert!(spans.iter().any(|s| s.kind == TokenKind::Comment && cpp[s.start..s.end].contains("don't break")));
        assert!(spans.iter().any(|s| s.kind == TokenKind::Type && &cpp[s.start..s.end] == "int"));

        let py = "x = \"not # a comment\" # don't break 'strings'\ndef ok(): pass";
        let py_spans = SyntaxEngine::highlight("Python", py);
        assert!(py_spans.iter().any(|s| s.kind == TokenKind::String && &py[s.start..s.end] == "\"not # a comment\""));
        assert!(py_spans.iter().any(|s| s.kind == TokenKind::Keyword && &py[s.start..s.end] == "def"));
    }

    #[test]
    fn syntax_worker_pool_caches_and_discards_stale() {
        let pool = SyntaxWorkerPool::new();
        let theme = Theme::default();
        assert!(pool.request(1, 1, "Rust", "fn old() {}", &theme).is_none());
        assert!(pool.request(1, 2, "Rust", "fn fresh() {}", &theme).is_none());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut got = None;
        while std::time::Instant::now() < deadline {
            for r in pool.poll() {
                got = Some(r);
            }
            if got.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let res = got.expect("worker result");
        assert_eq!(res.revision, 2);
        // Cache hit on identical content/language/theme
        assert!(pool.request(1, 3, "Rust", "fn fresh() {}", &theme).is_some());
    }
}
