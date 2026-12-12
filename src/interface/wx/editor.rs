use super::{make_font, parse_colour};
use crate::editor_logic::{self, Selection};
use crate::settings::{IndentMode, Settings};
use crate::syntax::{StyleSpan, SyntaxEngine, Theme, TokenKind};
use wxdragon::prelude::*;

/// Scintilla built-in style slots.
const STYLE_DEFAULT: i32 = 32;
const STYLE_LINENUMBER: i32 = 33;
/// Marker number used for translucent red validation finding line highlights.
const MARKER_VALIDATION_LINE: i32 = 4;

fn style_id(kind: TokenKind) -> i32 {
    match kind {
        TokenKind::Plain => 0,
        TokenKind::Keyword => 1,
        TokenKind::Type => 2,
        TokenKind::String => 3,
        TokenKind::Number => 4,
        TokenKind::Comment => 5,
        TokenKind::Function => 6,
        TokenKind::Macro => 7,
        TokenKind::Operator => 8,
        TokenKind::Preprocessor => 9,
        TokenKind::Attribute => 10,
        TokenKind::Heading => 11,
        TokenKind::Link => 12,
        TokenKind::GlobalVariable => 13,
        TokenKind::LocalVariable => 14,
    }
}

pub fn create_editor(parent: &dyn WxWidget) -> StyledTextCtrl {
    let stc = StyledTextCtrl::builder(parent)
        .with_style(StyledTextCtrlStyle::from_bits_retain(PanelStyle::BorderNone.bits()))
        .build();
    stc.set_lexer_typed(Lexer::Null);
    stc.set_margin_type(0, MarginType::Number);
    stc.set_margin_line_numbers(0, true);
    // Margin 1 pads the right side of line numbers inside the gutter;
    // Margin 2 adds DPI-scaled breathing room between the gutter and code text.
    stc.set_margin_type(1, MarginType::Symbol);
    stc.set_margin_type(2, MarginType::Back);
    stc.set_caret_width(2);
    stc.marker_define_symbol(
        MARKER_VALIDATION_LINE,
        MarkerSymbol::Background,
        Colour::rgb(255, 255, 255),
        Colour::rgb(110, 32, 32),
    );
    stc
}

/// Computes DPI-scaled line-number gutter width and separator gap.
pub fn update_line_number_margin(stc: &StyledTextCtrl, show_line_numbers: bool, font_size: i32) {
    let dip = |px: i32| stc.from_dip_int(px).max(px);
    if show_line_numbers {
        let lines = stc.get_line_count().max(1);
        let digits = lines.to_string().len().max(2) as i32;
        let char_w = (font_size * 7 / 10).max(7);
        let number_w = dip((digits * char_w + 10).clamp(28, 108));
        stc.set_margin_width(0, number_w);
        stc.set_margin_width(1, dip(6));
        stc.set_margin_width(2, dip(10));
    } else {
        stc.set_margin_width(0, 0);
        stc.set_margin_width(1, 0);
        stc.set_margin_width(2, dip(6));
    }
}

/// Highlights 1-based line numbers with a red tint for active validation findings.
pub fn set_validation_lines(stc: &StyledTextCtrl, one_based_lines: &[usize], is_dark_bg: bool) {
    let bg = if is_dark_bg {
        Colour::rgb(96, 32, 36)
    } else {
        Colour::rgb(255, 214, 214)
    };
    stc.marker_define_symbol(
        MARKER_VALIDATION_LINE,
        MarkerSymbol::Background,
        Colour::rgb(220, 48, 48),
        bg,
    );
    stc.marker_delete_all(MARKER_VALIDATION_LINE);
    let max_lines = stc.get_line_count().max(0) as usize;
    for &line in one_based_lines {
        if line >= 1 && line <= max_lines {
            stc.marker_add((line - 1) as i32, MARKER_VALIDATION_LINE);
        }
    }
}

pub fn clear_validation_lines(stc: &StyledTextCtrl) {
    stc.marker_delete_all(MARKER_VALIDATION_LINE);
}

pub fn model_marks(stc: &StyledTextCtrl, marks: &crate::model_changes::ModelChanges, dark: bool, preview: bool) {
    const ADDED: i32 = 5;
    const REMOVED: i32 = 6;
    stc.marker_delete_all(ADDED);
    stc.marker_delete_all(REMOVED);
    if marks.is_empty() { return; }
    let green = if dark { Colour::rgb(32, 61, 47) } else { Colour::rgb(231, 246, 235) };
    let red = if dark { Colour::rgb(116, 56, 60) } else { Colour::rgb(255, 229, 231) };
    stc.marker_define_symbol(ADDED, MarkerSymbol::Background, green, green);
    let symbol = if preview { MarkerSymbol::Background } else { MarkerSymbol::Underline };
    stc.marker_define_symbol(REMOVED, symbol, red, red);
    for &i in &marks.added { stc.marker_add(i as i32, ADDED); }
    for &i in marks.removed.keys() {
        if preview || !marks.added.contains(&i) {
            let row = if preview { i } else { i.saturating_sub(1) };
            stc.marker_add(row as i32, REMOVED);
        }
    }
}

pub fn selection(stc: &StyledTextCtrl) -> Selection {
    let (a, b) = stc.get_selection();
    let start = a.min(b).max(0) as usize;
    let end = a.max(b).max(0) as usize;
    Selection { start, end }
}

pub fn set_selection(stc: &StyledTextCtrl, sel: Selection) {
    stc.set_selection(sel.start as i32, sel.end as i32);
    stc.ensure_caret_visible();
}

pub fn selected_text(stc: &StyledTextCtrl) -> Option<String> {
    let text = stc.get_selected_text();
    (!text.is_empty()).then_some(text)
}

pub fn apply_theme_and_syntax(stc: &StyledTextCtrl, language: &str, text: &str, settings: &Settings) {
    let theme = SyntaxEngine::theme_for(settings, language);
    apply_theme(stc, &theme, settings);
    apply_syntax_only(stc, language, text, &theme);
    stc.refresh(true, None);
}

/// Blends `a` and `b` linearly by `t` in `[0.0, 1.0]`.
fn blend_colour(a: Colour, b: Colour, t: f32) -> Colour {
    let mix = |x: u8, y: u8| -> u8 {
        ((x as f32) * (1.0 - t) + (y as f32) * t).round().clamp(0.0, 255.0) as u8
    };
    Colour::rgb(mix(a.r, b.r), mix(a.g, b.g), mix(a.b, b.b))
}

pub fn is_dark_hex(hex: &str) -> bool {
    let c = parse_colour(hex, Colour::rgb(30, 30, 30));
    (0.299 * c.r as f32 + 0.587 * c.g as f32 + 0.114 * c.b as f32) < 140.0
}

pub fn apply_theme(stc: &StyledTextCtrl, theme: &Theme, settings: &Settings) {
    let face = theme.font_face.as_deref().unwrap_or(&settings.editor_font_face);
    let size = theme.font_size.unwrap_or(settings.editor_font_size).max(6);
    let bg = parse_colour(&theme.background, Colour::rgb(30, 30, 30));
    let fg = parse_colour(&theme.foreground, Colour::rgb(212, 212, 212));
    let gutter_bg = parse_colour(&theme.gutter_background, Colour::rgb(37, 37, 38));
    let gutter_fg = parse_colour(&theme.gutter_foreground, Colour::rgb(133, 133, 133));

    stc.style_set_background(STYLE_DEFAULT, bg);
    stc.style_set_foreground(STYLE_DEFAULT, fg);
    stc.style_set_size(STYLE_DEFAULT, size);
    stc.style_set_bold(STYLE_DEFAULT, theme.font_bold);
    stc.style_set_italic(STYLE_DEFAULT, theme.font_italic);
    if let Some(font) = make_font(face, size, theme.font_bold, theme.font_italic, true) {
        stc.style_set_font(STYLE_DEFAULT, &font);
    }
    stc.style_clear_all();

    stc.style_set_background(STYLE_LINENUMBER, gutter_bg);
    stc.style_set_foreground(STYLE_LINENUMBER, gutter_fg);
    stc.style_set_size(STYLE_LINENUMBER, size);
    stc.style_set_bold(STYLE_LINENUMBER, theme.line_number_bold);
    stc.style_set_italic(STYLE_LINENUMBER, theme.line_number_italic);
    if let Some(font) = make_font(face, size, theme.line_number_bold, theme.line_number_italic, true) {
        stc.style_set_font(STYLE_LINENUMBER, &font);
    }

    // Subtle caret-line highlight computed as a gentle shift toward the inverse of background.
    let inv = Colour::rgb(255 - bg.r, 255 - bg.g, 255 - bg.b);
    stc.set_caret_line_visible(true);
    stc.set_caret_line_background(blend_colour(bg, inv, 0.06));

    let kinds = [
        TokenKind::Plain, TokenKind::Keyword, TokenKind::Type, TokenKind::String,
        TokenKind::Number, TokenKind::Comment, TokenKind::Function, TokenKind::Macro,
        TokenKind::Operator, TokenKind::Preprocessor, TokenKind::Attribute,
        TokenKind::Heading, TokenKind::Link, TokenKind::GlobalVariable, TokenKind::LocalVariable,
    ];
    for kind in kinds {
        let id = style_id(kind);
        let style = theme.style(kind);
        stc.style_set_background(id, bg);
        stc.style_set_foreground(id, parse_colour(&style.foreground, fg));
        stc.style_set_bold(id, theme.font_bold || style.bold);
        stc.style_set_italic(id, theme.font_italic || style.italic);
    }

    update_line_number_margin(stc, settings.show_line_numbers, size);

    match settings.smart_indent {
        IndentMode::Disabled => {
            stc.set_use_tabs(false);
            stc.set_tab_width(4);
            stc.set_indent(4);
        }
        IndentMode::Tabs => {
            stc.set_use_tabs(true);
            stc.set_tab_width(4);
            stc.set_indent(4);
        }
        IndentMode::Spaces(n) => {
            let width = i32::from(n.clamp(1, 16));
            stc.set_use_tabs(false);
            stc.set_tab_width(width);
            stc.set_indent(width);
        }
    }
}

pub fn apply_spans(stc: &StyledTextCtrl, total_bytes: usize, spans: &[StyleSpan]) {
    stc.start_styling(0);
    stc.set_styling(total_bytes as i32, style_id(TokenKind::Plain));
    for span in spans {
        if span.end > span.start && span.end <= total_bytes {
            stc.start_styling(span.start as i32);
            stc.set_styling((span.end - span.start) as i32, style_id(span.kind));
        }
    }
}

pub fn apply_syntax_only(stc: &StyledTextCtrl, language: &str, text: &str, theme: &Theme) {
    let spans = SyntaxEngine::highlight_with_theme(language, text, theme);
    apply_spans(stc, text.len(), &spans);
}

pub fn handle_smart_key(
    stc: &StyledTextCtrl,
    key_code: i32,
    shift_down: bool,
    settings: &Settings,
    language: &str,
) -> Option<editor_logic::EditResult> {
    if key_code != WXK_RETURN && key_code != WXK_TAB {
        return None;
    }
    if key_code == WXK_RETURN && matches!(settings.smart_indent, IndentMode::Disabled) {
        return None;
    }

    let text = stc.get_text();
    let sel = selection(stc);
    let result = if key_code == WXK_RETURN {
        let (base, caret) = if sel.start != sel.end && sel.end <= text.len() {
            let mut trimmed = text.clone();
            trimmed.replace_range(sel.start..sel.end, "");
            (trimmed, sel.start)
        } else {
            (text, sel.start)
        };
        editor_logic::smart_newline(&base, caret, &settings.smart_indent, language)
    } else {
        editor_logic::tab(&text, sel, &settings.smart_indent, shift_down)
    };
    Some(result)
}
