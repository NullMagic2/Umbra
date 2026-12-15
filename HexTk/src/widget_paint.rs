//! Module: hex_toolkit.widget_paint
//! Purpose: Turn captured local widget state into actual owned vector/text paint.
//! Created: 2026-10-05
//! Architecture: UI captures freeze widget state, ancestry and bounds; explicit font/style feeds
//! owned vector/text primitives, selection backgrounds and worker scenes. Button raster children
//! become clipped profiled runs (LinearSamples); Label/Entry foreground ranges share intervals.
//! Shaped Entry tabs share stop advances; tabbed ellipsis is a gap. No GPU textures, filtering,
//! GTK theme, automatic ancestor clips, IME, font/shaping discovery or accessibility.

#![deny(unsafe_code)]

use crate::box_layout::BoxOrientation;
use crate::check_button::{
    CheckButton, CheckButtonSnapshot, DEFAULT_CHECK_INDICATOR_GAP, DEFAULT_CHECK_INDICATOR_SIZE,
};
use crate::color::{ColorError, ProfiledColor, RgbProfile};
use crate::css::CssGradientPaintError;
use crate::entry::{
    Entry, EntryDisplayKind, EntryError, EntryProgressGeometry, EntryProgressLayout,
    EntryProgressSnapshot,
};
use crate::expander::{Expander, ExpanderError, ExpanderGeometry};
use crate::font::Font;
use crate::font_chooser::{FontChooserError, FontMap};
use crate::geometry::{GeometryError, PixelDimensions, PixelRect};
use crate::level_bar::{LevelBar, LevelBarError, LevelBarGeometry};
use crate::progress_bar::{
    ProgressBar, ProgressBarEllipsize, ProgressBarError, ProgressBarGeometry,
    ProgressBarLayoutMetrics,
};
use crate::radio_button::RadioButton;
use crate::scale::{
    Scale, ScaleError, ScaleGeometry, ScaleLayoutInput, ScaleLayoutMetrics,
    ScalePresentationSnapshot,
};
use crate::scaling::{ScaleFactor, ScalingError};
use crate::scrollbar::{
    Scrollbar, ScrollbarError, ScrollbarGeometry, ScrollbarLayoutInput, ScrollbarLayoutMetrics,
    ScrollbarSnapshot, ScrollbarStepper,
};
use crate::separator::{Separator, SeparatorError, SeparatorGeometry};
use crate::spin_button::SpinButton;
use crate::spinner::{Spinner, SpinnerError, SpinnerGeometry};
use crate::switch::{Switch, SwitchError, SwitchSnapshot};
use crate::text_attributes::TextAttributeKey;
use crate::text_layout::{
    ShapedPieceLayout, ShapedTextLayout, ShapedTextLayoutOptions, ShapedTextPiece,
    ShapedTextWrapMode, TextEllipsisOptions, TextEllipsizeMode, TextLayout, TextLayoutError,
    TextLayoutOptions, TextLineAlignment, TextUnderlineMarkKind, TextUnderlinePaint,
    TextUnderlineSource, TextUnderlineSpan, TextWrapMode,
};
use crate::text_run::{
    MissingGlyphPolicy, ShapedTextRun, TextKerningPolicy, TextRun, TextRunError,
    TextShapeDirection, TextShapingConfig,
};
use crate::vector_path::{
    FlattenOptions, PathBuilder, PathCommand, PathError, PathFillRule, PathPoint,
};
use crate::vector_render::{
    VectorClipRect, VectorClippedFill, VectorClippedPaintFill, VectorCompositing, VectorCoverage,
    VectorFill, VectorPaint, VectorPaintFill, VectorRenderError,
};
use crate::vector_transform::{LogicalVectorScene, VectorTransform, VectorTransformError};
use crate::widget::{
    Button, ButtonAlignmentSnapshot, ButtonContentError, ButtonContentPaintSnapshot,
    ButtonImagePosition, ButtonRelief, Label, LabelJustification, LabelSelection, LabelSnapshot,
    LabelWrapMode, ToggleButton, WidgetError, WidgetState,
};
use crate::widget_layout::WidgetLayoutDirection;
use std::fmt;
use std::ops::Range;
use std::sync::Arc;

const CENTER_ALIGNMENT_FRACTION: f64 = 0.5;
const INDICATOR_CIRCLE_CONTROL_RATIO: f64 = 0.5522847498307936;
const INDICATOR_HALF: f64 = 0.5;
const INDICATOR_MARK_THIRD: f64 = 1.0 / 3.0;
const INDICATOR_MARK_SIXTH: f64 = 1.0 / 6.0;
const INDICATOR_MARK_QUARTER: f64 = 0.25;
const INDICATOR_MIXED_THICKNESS_PARTS: u32 = 3;
const DIRECTIONAL_ARROW_INSET: f64 = 0.25;
const DIRECTIONAL_ARROW_CENTER: f64 = 0.5;
const INDICATOR_CENTER_PARTS: u32 = 2;
const WINDOW_FOCUS_OUTLINE_WIDTH: u32 = 1;
/// Explicit toolkit indicator outline fallback, without native theme discovery.
pub const DEFAULT_WIDGET_INDICATOR_OUTLINE: u32 = 1;
/// Explicit toolkit mark inset fallback, without GTK icon theme inference.
pub const DEFAULT_WIDGET_INDICATOR_MARK_INSET: u32 = 4;

pub use crate::check_button::CheckIndicatorKind as WidgetIndicatorKind;

/// Explicit logical indicator metrics. Painting requires a positive size,
/// fitting outline and a nonempty inset mark; no CSS gadget measurement occurs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WidgetIndicatorMetrics {
    pub size: u32,
    /// Gap before a nonempty caption; empty captions consume no gap.
    pub gap: u32,
    /// Outline thickness, zero for background-only outline policy.
    pub outline: u32,
    pub mark_inset: u32,
}

impl Default for WidgetIndicatorMetrics {
    fn default() -> Self {
        Self {
            size: DEFAULT_CHECK_INDICATOR_SIZE,
            gap: DEFAULT_CHECK_INDICATOR_GAP,
            outline: DEFAULT_WIDGET_INDICATOR_OUTLINE,
            mark_inset: DEFAULT_WIDGET_INDICATOR_MARK_INSET,
        }
    }
}

/// Plain captured indicator inputs; workers retain no concrete widget handles.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WidgetIndicatorSnapshot {
    pub kind: WidgetIndicatorKind,
    /// Historical active/mixed/indicator/direction values.
    pub state: CheckButtonSnapshot,
    /// Explicit caller metrics, interpreted only when visible indicator painting runs.
    pub metrics: WidgetIndicatorMetrics,
}

/// Concrete local source kind; no native class dispatch is inferred.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WidgetPaintKind {
    Image,
    LevelBar,
    Spinner,
    /// Caller-styled disclosure body and actual allocated triangle; children paint separately.
    Expander,
    Separator,
    Scrollbar,
    Scale,
    /// Numeric entry text using the shared entry paint body; no native arrows.
    SpinButton,
    /// Concrete check with separate square indicator or ordinary toggle mode.
    CheckButton,
    /// Concrete radio with separate circular indicator or ordinary toggle mode.
    RadioButton,
    ProgressBar,
    Switch,
    /// Literal label, emitting text only.
    Label,
    Button,
    ToggleButton,
    Entry,
}

/// Physical-axis text placement within the supplied content rectangle.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WidgetPaintAlignment {
    Start,
    /// Center the horizontal advance or raw hhea ascent/descent line extent.
    Center,
    End,
}

impl WidgetPaintAlignment {
    fn fraction(self) -> f64 {
        match self {
            Self::Start => 0.0,
            Self::Center => CENTER_ALIGNMENT_FRACTION,
            Self::End => 1.0,
        }
    }
}

/// Nonnegative logical content insets inside an optional rectangular border.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WidgetPaintPadding {
    pub left: u32,
    pub top: u32,
    pub right: u32,
    pub bottom: u32,
}

impl WidgetPaintPadding {
    pub const fn uniform(width: u32) -> Self {
        Self {
            left: width,
            top: width,
            right: width,
            bottom: width,
        }
    }
}

/// Fully explicit source-profile paints; conversion belongs to scene preparation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WidgetPaintPalette {
    pub background: ProfiledColor,
    pub border: ProfiledColor,
    pub text: ProfiledColor,
}

/// Caller style with no implied native/default theme. Ordinary buttons use normal
/// or disabled; toggles choose active palettes only when captured active=true.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WidgetPaintStyle {
    pub normal: WidgetPaintPalette,
    pub disabled: WidgetPaintPalette,
    pub active: WidgetPaintPalette,
    pub active_disabled: WidgetPaintPalette,
    /// Logical integer border width; both axis edges must fit the allocation.
    pub border_width: u32,
    /// Logical content insets after border; no widget margins are inferred.
    pub padding: WidgetPaintPadding,
    /// Explicit em size; TextRun enforces its finite positive size domain.
    pub font_size: f64,
    /// Caption line alignment; actual Label captures use their stored block fraction.
    pub horizontal: WidgetPaintAlignment,
    /// Caption block alignment; actual Labels use stored yalign. No final line gap.
    pub vertical: WidgetPaintAlignment,
    /// Explicit existing font glyph-zero versus rejection policy.
    pub missing_glyphs: MissingGlyphPolicy,
    /// Scalar-only legacy kerning; shaped painting uses explicit engine features.
    pub kerning: TextKerningPolicy,
}

impl WidgetPaintStyle {
    fn set_text(&mut self, color: ProfiledColor) {
        for palette in [
            &mut self.normal,
            &mut self.disabled,
            &mut self.active,
            &mut self.active_disabled,
        ] {
            palette.text = color;
        }
    }

    fn palette(self, sensitive: bool, active: bool) -> WidgetPaintPalette {
        match (sensitive, active) {
            (true, false) => self.normal,
            (false, false) => self.disabled,
            (true, true) => self.active,
            (false, true) => self.active_disabled,
        }
    }
}

// Metric attributes stay uniform across the text; color and decoration may vary by interval.
// Face overrides merge with the captured context description before catalog selection.
pub(crate) struct LabelPaintAttributes {
    pub values: crate::text_attributes::TextAttributesValues,
    pub underline_set: bool,
    pub selects_font: bool,
    pub size_set: bool,
    pub requires_shaping: bool,
    strikethrough_set: bool,
    paint_spans: Vec<TextPaintSpan>,
}

impl LabelPaintAttributes {
    // Attribute shaping fields refine a shaped mode; scalar painting cannot honor them.
    fn shaping_override(
        &self,
        mode: PaintTextMode<'_>,
        unsupported: WidgetPaintError,
    ) -> Result<Option<TextShapingConfig>, WidgetPaintError> {
        match mode {
            PaintTextMode::Shaped { configuration, .. } => {
                Ok(Some(self.values.shaping_configuration(configuration)))
            }
            PaintTextMode::Scalar { .. } if self.requires_shaping => Err(unsupported),
            PaintTextMode::Scalar { .. } => Ok(None),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct TextPaintSpan {
    bytes: Range<usize>,
    color: Option<ProfiledColor>,
    underline: Option<crate::text_attributes::TextUnderline>,
    strikethrough: Option<bool>,
}

fn is_decoration(field: TextAttributeKey) -> bool {
    use TextAttributeKey::*;
    matches!(field, Foreground | Underline | Strikethrough)
}

fn is_face(field: TextAttributeKey) -> bool {
    use TextAttributeKey::*;
    matches!(field, Family | Style | Weight | Stretch)
}

fn is_shaping(field: TextAttributeKey) -> bool {
    use TextAttributeKey::*;
    matches!(
        field,
        Language | LetterSpacing | FontFeatures | FontDescriptionFeatures
    )
}

// Paint admits every font-desc field: variant shapes as OpenType features, variations are inert
// on the catalog's static faces, and gravity lays out as South (no vertical layout; Auto agrees).
fn is_paintable(field: TextAttributeKey) -> bool {
    use TextAttributeKey::*;
    is_decoration(field)
        || is_face(field)
        || is_shaping(field)
        || matches!(field, Size | Scale | Variant | FontGravity | FontVariations)
}

fn attribute_error(error: impl fmt::Display) -> WidgetPaintError {
    WidgetPaintError::LabelAttributes(error.to_string())
}

fn normalized_font(
    description: &crate::text_attributes::TextFontDescription,
) -> Result<crate::text_attributes::TextFontDescription, WidgetPaintError> {
    crate::text_attributes::TextFontDescriptionValue::from_description(description.clone())
        .map(|value| value.description)
        .map_err(attribute_error)
}

pub(crate) fn resolve_label_paint_attributes(
    attributes: Option<&crate::widget::LabelAttributes>,
    text: &str,
    base_font: Option<&crate::text_attributes::TextFontDescription>,
) -> Result<LabelPaintAttributes, WidgetPaintError> {
    use crate::text_attributes::{TextAttributesValues, TextDirection, TextUnderline};
    let entries = attributes.map_or(&[][..], |attributes| attributes.entries());
    let mut styles = Vec::new();
    let mut underline_set = false;
    let mut strikethrough_set = false;
    let mut selects_font = false;
    let mut size_set = false;
    let mut requires_shaping = false;
    let mut partial_paint = false;
    for attribute in entries {
        if attribute.start_byte >= text.len() || attribute.start_byte == attribute.end_byte {
            continue;
        }
        let style = &attribute.style;
        let partial = attribute.start_byte != 0 || attribute.end_byte < text.len();
        if style.values.direction != TextDirection::None
            || (partial && style.fields().any(|field| !is_decoration(field)))
            || style.fields().any(|field| !is_paintable(field))
        {
            return Err(WidgetPaintError::LabelAttributesUnsupported);
        }
        partial_paint |= partial && style.fields().any(is_decoration);
        selects_font |= style.fields().any(is_face);
        underline_set |= style.is_set(TextAttributeKey::Underline);
        strikethrough_set |= style.is_set(TextAttributeKey::Strikethrough);
        size_set |= style.is_set(TextAttributeKey::Size);
        requires_shaping |= style.fields().any(is_shaping);
        if !partial {
            styles.push(std::rc::Rc::new(style.clone()));
        }
    }
    if selects_font && base_font.is_none() {
        return Err(WidgetPaintError::LabelAttributesUnsupported);
    }
    let base = TextAttributesValues {
        font: base_font.cloned(),
        ..TextAttributesValues::default()
    };
    if partial_paint {
        for style in &mut styles {
            let style = std::rc::Rc::make_mut(style);
            for key in [
                TextAttributeKey::Foreground,
                TextAttributeKey::Underline,
                TextAttributeKey::Strikethrough,
            ] {
                style.set_enabled(key, false);
            }
        }
    }
    let mut values =
        crate::text_attributes::resolve_text_attributes(&base, &styles).map_err(attribute_error)?;
    let mut paint_spans = if partial_paint {
        text_paint_spans(entries, text)?
    } else {
        Vec::new()
    };
    if let [span] = paint_spans.as_slice() {
        values.foreground = span.color;
        values.underline = span.underline.unwrap_or(TextUnderline::None);
        values.strikethrough = span.strikethrough.unwrap_or(false);
        paint_spans.clear();
    }
    requires_shaping |= values
        .font
        .as_ref()
        .is_some_and(|font| font.features.is_some() || font.variant.opentype_features().is_some());
    Ok(LabelPaintAttributes {
        values,
        underline_set,
        selects_font,
        size_set,
        requires_shaping,
        strikethrough_set,
        paint_spans,
    })
}

// Paint-only ranges keep glyph metrics: exact UTF-8 intervals resolve color, underline and strike
// in order. An explicit None underline differs from an unspecified inherited decoration.
fn text_paint_spans(
    entries: &[crate::widget::LabelAttribute],
    text: &str,
) -> Result<Vec<TextPaintSpan>, WidgetPaintError> {
    use crate::text_attributes::{TextAttributesValues, TextUnderline};
    let mut cuts = vec![0, text.len()];
    let mut styles = Vec::new();
    for entry in entries {
        if !entry.style.fields().any(is_decoration)
            || entry.start_byte >= text.len()
            || entry.start_byte == entry.end_byte
        {
            continue;
        }
        let end = entry.end_byte.min(text.len());
        if !text.is_char_boundary(entry.start_byte) || !text.is_char_boundary(end) {
            return Err(WidgetPaintError::LabelAttributeSource);
        }
        cuts.extend([entry.start_byte, end]);
        styles.push((entry.start_byte..end, std::rc::Rc::new(entry.style.clone())));
    }
    cuts.sort_unstable();
    cuts.dedup();
    let mut spans: Vec<TextPaintSpan> = Vec::new();
    for pair in cuts.windows(2) {
        let selected: Vec<_> = styles
            .iter()
            .filter(|(bytes, _)| bytes.start <= pair[0] && bytes.end >= pair[1])
            .map(|(_, style)| style.clone())
            .collect();
        let values = crate::text_attributes::resolve_text_attributes(
            &TextAttributesValues::default(),
            &selected,
        )
        .map_err(attribute_error)?;
        let sets = |key| selected.iter().any(|style| style.is_set(key));
        let underline = sets(TextAttributeKey::Underline).then_some(values.underline);
        let strikethrough = sets(TextAttributeKey::Strikethrough).then_some(values.strikethrough);
        if underline.is_some_and(|underline| {
            !matches!(
                underline,
                TextUnderline::None
                    | TextUnderline::Single
                    | TextUnderline::Low
                    | TextUnderline::SingleLine
            )
        }) {
            return Err(WidgetPaintError::LabelAttributesUnsupported);
        }
        if let Some(previous) = spans.last_mut() {
            if previous.color == values.foreground
                && previous.underline == underline
                && previous.strikethrough == strikethrough
            {
                previous.bytes.end = pair[1];
                continue;
            }
        }
        spans.push(TextPaintSpan {
            bytes: pair[0]..pair[1],
            color: values.foreground,
            underline,
            strikethrough,
        });
    }
    Ok(spans)
}

pub(crate) fn resolve_entry_paint_attributes(
    attributes: Option<&crate::widget::LabelAttributes>,
    text: &str,
    base_font: Option<&crate::text_attributes::TextFontDescription>,
    placeholder: bool,
) -> Result<LabelPaintAttributes, WidgetPaintError> {
    let entries = attributes.map_or(&[][..], |attributes| attributes.entries());
    if entries
        .iter()
        .any(|attribute| attribute.style.fields().any(|field| !is_paintable(field)))
    {
        return Err(WidgetPaintError::EntryTextAttributes);
    }
    // Placeholder foreground wins after user attributes. Remove only that field
    // before projecting colors; all admitted font/shaping overrides still apply.
    let effective = if placeholder && attributes.is_some() {
        let mut entries = entries.to_vec();
        for entry in &mut entries {
            entry.style.set_enabled(TextAttributeKey::Foreground, false);
        }
        Some(crate::widget::LabelAttributes::new(&entries))
    } else {
        attributes.cloned()
    };
    let resolved = resolve_label_paint_attributes(effective.as_ref(), text, base_font)?;
    if resolved.size_set
        && resolved
            .values
            .font
            .as_ref()
            .is_some_and(|font| font.size <= 0)
    {
        return Err(WidgetPaintError::EntryTextAttributes);
    }
    Ok(resolved)
}

/// The text cut at every attribute edge in order, each piece's covering attributes rebased to
/// span it whole: Pango's separate runs, so a partial font attribute measures piece by piece.
pub(crate) fn label_attribute_pieces(
    attributes: Option<&crate::widget::LabelAttributes>,
    text: &str,
) -> Result<Vec<(Range<usize>, crate::widget::LabelAttributes)>, WidgetPaintError> {
    let entries = attributes.map_or(&[][..], |attributes| attributes.entries());
    let mut cuts = vec![0, text.len()];
    for entry in entries {
        for edge in [entry.start_byte, entry.end_byte] {
            let edge = edge.min(text.len());
            if !text.is_char_boundary(edge) {
                return Err(WidgetPaintError::LabelAttributeSource);
            }
            cuts.push(edge);
        }
    }
    cuts.sort_unstable();
    cuts.dedup();
    Ok(cuts
        .windows(2)
        .map(|pair| {
            let covering: Vec<_> = entries
                .iter()
                .filter(|entry| entry.start_byte <= pair[0] && entry.end_byte >= pair[1])
                .map(|entry| crate::widget::LabelAttribute {
                    start_byte: 0,
                    end_byte: pair[1] - pair[0],
                    style: entry.style.clone(),
                })
                .collect();
            (
                pair[0]..pair[1],
                crate::widget::LabelAttributes::new(&covering),
            )
        })
        .collect())
}

/// The Entry's base text style that its attribute runs refine: context font description and
/// font, em size, shaping policy, font map for face overrides and the placeholder flag.
pub(crate) struct EntryRunBase<'a> {
    pub description: &'a crate::text_attributes::TextFontDescription,
    pub font: &'a Arc<Font>,
    pub font_size: f64,
    pub configuration: &'a TextShapingConfig,
    pub font_map: Option<&'a FontMap>,
    pub placeholder: bool,
}

/// Font, em size, shaping and bidi level (odd: right to left) of one Entry run over its bytes;
/// measuring and painting both resolve and lay out runs here, so they see the same runs.
#[derive(Clone, Debug)]
pub(crate) struct EntryRunStyle {
    pub bytes: Range<usize>,
    pub font: Arc<Font>,
    pub font_size: f64,
    pub configuration: TextShapingConfig,
    pub level: u8,
}

impl EntryRunStyle {
    pub(crate) fn resolve(
        bytes: Range<usize>,
        resolved: &LabelPaintAttributes,
        base: &EntryRunBase<'_>,
    ) -> Result<Self, WidgetPaintError> {
        let font = if resolved.selects_font {
            let description = resolved
                .values
                .font
                .as_ref()
                .ok_or(WidgetPaintError::EntryTextAttributes)?;
            base.font_map
                .ok_or(WidgetPaintError::MissingFontMap)?
                .resolve(description)?
                .font()
        } else {
            base.font.clone()
        };
        Ok(Self {
            bytes,
            font,
            font_size: label_paint_font_size(base.font_size, &resolved.values, resolved.size_set)?,
            configuration: resolved.values.shaping_configuration(base.configuration),
            level: 0,
        })
    }

    /// The run's unwrapped one-paragraph layout of text at the origin in the direction of its
    /// level; tabs use the Entry stops.
    pub(crate) fn layout(
        &self,
        text: &str,
        width: f64,
        missing_glyphs: MissingGlyphPolicy,
        tabs: Option<&crate::text_attributes::TextTabArray>,
    ) -> Result<ShapedTextLayout, WidgetPaintError> {
        let origin = PathPoint::new(0.0, 0.0)?;
        let direction = if self.level % 2 == 1 {
            TextShapeDirection::RightToLeft
        } else {
            TextShapeDirection::LeftToRight
        };
        let mut options = ShapedTextLayoutOptions::new(origin, width, self.font_size, direction);
        options.missing_glyphs = missing_glyphs;
        let font = self.font.clone();
        Ok(if text.contains('\t') {
            ShapedTextLayout::from_text_tabbed_clipped(
                font,
                text,
                options,
                &self.configuration,
                tabs,
            )
        } else {
            ShapedTextLayout::from_text_clipped(font, text, options, &self.configuration)
        }?)
    }
}

/// Pango itemization of one paragraph: attribute runs (else base over the whole text) cut where
/// the bidi level changes, preedit included; None when base alone sits at the paragraph level.
pub(crate) fn entry_bidi_runs(
    text: &str,
    runs: Option<Vec<EntryRunStyle>>,
    base: Option<&EntryRunStyle>,
    direction: TextShapeDirection,
) -> Result<Option<Vec<EntryRunStyle>>, WidgetPaintError> {
    use crate::text_bidi::{TextBidiDirection, TextBidiParagraph};
    let paragraph = match direction {
        TextShapeDirection::LeftToRight => TextBidiDirection::LeftToRight,
        TextShapeDirection::RightToLeft => TextBidiDirection::RightToLeft,
    };
    let paragraph_level = u8::from(paragraph == TextBidiDirection::RightToLeft);
    let levels = TextBidiParagraph::resolve_single_paragraph(text, Some(paragraph), paragraph)
        .map_err(|_| WidgetPaintError::EntryTextAttributes)?
        .logical_line_runs();
    let uniform = levels.iter().all(|run| run.level == paragraph_level);
    let runs = match runs {
        Some(runs) => runs,
        None if uniform => return Ok(None),
        None => vec![EntryRunStyle {
            bytes: 0..text.len(),
            ..base.ok_or(WidgetPaintError::EntryTextAttributes)?.clone()
        }],
    };
    let mut split = Vec::with_capacity(runs.len() + levels.len());
    for run in runs {
        for level in &levels {
            let start = run.bytes.start.max(level.bytes.start);
            let end = run.bytes.end.min(level.bytes.end);
            if start < end {
                split.push(EntryRunStyle {
                    bytes: start..end,
                    level: level.level,
                    ..run.clone()
                });
            }
        }
    }
    Ok(Some(split))
}

/// The Entry line of runs from entry_bidi_runs at the origin: each run laid out in its level's
/// direction, placed in visual order for a paragraph in direction.
pub(crate) fn entry_piece_layout(
    text: &str,
    runs: &[EntryRunStyle],
    width: f64,
    direction: TextShapeDirection,
    missing_glyphs: MissingGlyphPolicy,
    tabs: Option<&crate::text_attributes::TextTabArray>,
    origin: PathPoint,
) -> Result<ShapedPieceLayout, WidgetPaintError> {
    let mut pieces = Vec::with_capacity(runs.len());
    for run in runs {
        let piece = text
            .get(run.bytes.clone())
            .ok_or(WidgetPaintError::LabelAttributeSource)?;
        let layout = run.layout(piece, width, missing_glyphs, tabs)?;
        pieces.push(ShapedTextPiece::new(run.bytes.clone(), run.level, layout)?);
    }
    Ok(ShapedPieceLayout::new(text, pieces, direction, origin)?)
}

/// Entry text runs as Pango itemizes attributes: None when one resolution covers the whole text,
/// or one run per attribute piece when attributes change the font over only part of it.
pub(crate) fn entry_attribute_runs(
    attributes: Option<&crate::widget::LabelAttributes>,
    text: &str,
    base: &EntryRunBase<'_>,
) -> Result<Option<Vec<EntryRunStyle>>, WidgetPaintError> {
    let description = Some(base.description);
    if resolve_entry_paint_attributes(attributes, text, description, base.placeholder).is_ok() {
        return Ok(None);
    }
    label_attribute_pieces(attributes, text)?
        .into_iter()
        .map(|(bytes, covering)| {
            let piece = text
                .get(bytes.clone())
                .ok_or(WidgetPaintError::LabelAttributeSource)?;
            let resolved = resolve_entry_paint_attributes(
                Some(&covering),
                piece,
                description,
                base.placeholder,
            )?;
            EntryRunStyle::resolve(bytes, &resolved, base)
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

pub(crate) fn label_paint_font_size(
    base: f64,
    values: &crate::text_attributes::TextAttributesValues,
    size_set: bool,
) -> Result<f64, WidgetPaintError> {
    const LOGICAL_DPI: f64 = 96.0;
    const POINTS_PER_INCH: f64 = 72.0;
    let size = values
        .font
        .as_ref()
        .filter(|font| size_set && font.size > 0)
        .map_or(base, |font| {
            f64::from(font.size) / f64::from(crate::text_attributes::TEXT_FONT_SCALE)
                * if font.absolute_size {
                    1.0
                } else {
                    LOGICAL_DPI / POINTS_PER_INCH
                }
        })
        * values.font_scale;
    if !size.is_finite() || size < 0.0 {
        return Err(WidgetPaintError::UnsupportedTextMetrics);
    }
    Ok(size)
}

/// Immutable owned UI capture; no Rc widget/model/signal handles cross to workers. Password masking
/// removes cleartext from this snapshot; capture runs no callbacks except the Scale formatter.
#[derive(Clone, Debug)]
pub struct WidgetPaintSnapshot {
    kind: WidgetPaintKind,
    bounds: PixelRect,
    text: String,
    visible: bool,
    sensitive: bool,
    active: bool,
    text_masked: bool,
    focus_visible: bool,
    mnemonics_visible: bool,
    font_map: Option<FontMap>,
    switch: Option<SwitchSnapshot>,
    progress: Option<ProgressBarGeometry>,
    indicator: Option<WidgetIndicatorSnapshot>,
    scale: Option<Arc<ScalePaintSnapshot>>,
    scrollbar: Option<ScrollbarPaintSnapshot>,
    separator: Option<SeparatorPaintSnapshot>,
    expander: Option<ExpanderGeometry>,
    spinner: Option<SpinnerGeometry>,
    level_bar: Option<Arc<LevelBarGeometry>>,
    label: Option<Arc<LabelPaintSnapshot>>,
    button: Option<Arc<ButtonPaintSnapshot>>,
    image: Option<Arc<crate::image::ImageSnapshot>>,
    entry: Option<EntryPaintSnapshot>,
    entry_attributes: Option<crate::widget::LabelAttributes>,
    entry_tabs: Option<crate::text_attributes::TextTabArray>,
    entry_font_description: Option<crate::text_attributes::TextFontDescription>,
    entry_paint_spans: Option<Arc<[TextPaintSpan]>>,
    entry_runs: Option<Arc<[EntryRunStyle]>>,
    entry_progress: Option<EntryProgressPaintSnapshot>,
}

/// Worker-safe Button caption and mark indices; raw alignment is clamped before RTL mirroring.
/// Relief is captured for caller style; hidden caption bytes are suppressed.
#[derive(Clone, Debug, PartialEq)]
pub struct ButtonPaintSnapshot {
    pub source: String,
    pub use_underline: bool,
    pub underline_positions: Vec<usize>,
    pub mnemonic: Option<char>,
    pub mnemonic_keyval: u32,
    pub destroyed: bool,
    pub alignment: ButtonAlignmentSnapshot,
    pub relief: ButtonRelief,
    pub direction: WidgetLayoutDirection,
    pub content: Option<Arc<ButtonContentPaintSnapshot>>,
}

impl ButtonPaintSnapshot {
    fn horizontal_fraction(&self) -> f64 {
        mirrored(
            f64::from(self.alignment.xalign.clamp(0.0, 1.0)),
            self.direction,
        )
    }
}

/// Mirror a start-relative alignment fraction for right-to-left layout.
fn mirrored(fraction: f64, direction: WidgetLayoutDirection) -> f64 {
    match direction {
        WidgetLayoutDirection::LeftToRight => fraction,
        WidgetLayoutDirection::RightToLeft => 1.0 - fraction,
    }
}

/// Worker-safe Entry policy with caller focus/direction, no live handles or raw text. Selection
/// endpoints are layout scalar units (preedit visible, excluded); masking keeps no buffer bytes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EntryPaintSnapshot {
    pub standard_cursor_byte: usize,
    pub kind: EntryDisplayKind,
    pub focused: bool,
    pub selection_anchor: usize,
    pub cursor: usize,
    pub scroll_offset: i32,
    pub allocated_baseline: Option<i32>,
    pub character_count: usize,
    /// Explicit layout direction.
    pub direction: WidgetLayoutDirection,
    /// Stored horizontal fraction before RTL mirroring.
    pub xalign: f32,
    /// Minimum character selector.
    pub width_chars: i32,
    pub max_width_chars: i32,
    pub has_frame: bool,
    pub progress: EntryProgressSnapshot,
    /// Sealed editable owner and revision copied at capture; historical, not a live check.
    pub editable: crate::editable::EditableIdentity,
    /// The Entry's display-policy (visibility, mask, truncation) epoch at capture.
    pub display_revision: u64,
}

impl EntryPaintSnapshot {
    fn horizontal_fraction(self) -> f64 {
        mirrored(f64::from(self.xalign), self.direction)
    }
}

/// Exact Entry progress geometry with explicitly resolved paint color; retains no live Entry or
/// theme/provider. Intrinsic sample clipping survives batch transforms and rational output scaling.
#[derive(Clone, Debug, PartialEq)]
pub struct EntryProgressPaintSnapshot {
    geometry: EntryProgressGeometry,
    color: ProfiledColor,
    chrome: Option<crate::css::CssComputedStyle>,
}

impl EntryProgressPaintSnapshot {
    pub const fn geometry(&self) -> EntryProgressGeometry {
        self.geometry
    }

    pub const fn color(&self) -> ProfiledColor {
        self.color
    }
}

/// Worker-safe Label policy and original mnemonic source; no Rc handles; over 256 lines rejects.
/// Selection endpoints stay historical; unrotated overflow clips to the frame.
#[derive(Clone, Debug)]
pub struct LabelPaintSnapshot {
    /// Original source, including processed mnemonic markers.
    pub source: String,
    pub use_underline: bool,
    pub angle: f64,
    pub pattern: Option<String>,
    pub attributes: Option<crate::widget::LabelAttributes>,
    pub paint_transform: Option<VectorTransform>,
    pub underline_positions: Vec<usize>,
    /// First marked scalar and its separate key-symbol representation.
    pub mnemonic: Option<char>,
    /// Source mnemonic key symbol, without accelerator registration.
    pub mnemonic_keyval: u32,
    /// Finite stored alignment fractions before explicit RTL mirroring.
    pub xalign: f32,
    pub yalign: f32,
    pub wrap: bool,
    pub single_line_mode: bool,
    pub selectable: bool,
    pub selection: LabelSelection,
    pub wrap_mode: LabelWrapMode,
    /// Literal native height-hint property, distinct from actual displayed line count.
    pub lines: i32,
    pub ellipsize: TextEllipsizeMode,
    pub justification: LabelJustification,
    /// Explicit caller-resolved layout direction, independent of shaping direction.
    pub direction: WidgetLayoutDirection,
    base_font_description: Option<crate::text_attributes::TextFontDescription>,
    paint_spans: Arc<[TextPaintSpan]>,
    underline_style: Option<crate::text_attributes::TextUnderline>,
    strikethrough_positions: Arc<[usize]>,
    strikethrough_metrics: Option<crate::text_layout::TextUnderlineMetrics>,
    allocated_baseline: Option<f64>,
    decoration_geometry_clip: Option<VectorClipRect>,
}

impl LabelPaintSnapshot {
    fn capture(
        source: &LabelSnapshot,
        direction: WidgetLayoutDirection,
    ) -> Result<Self, WidgetPaintError> {
        if !source.xalign.is_finite()
            || !source.yalign.is_finite()
            || !(0.0..=1.0).contains(&source.xalign)
            || !(0.0..=1.0).contains(&source.yalign)
        {
            return Err(WidgetPaintError::UnsupportedTextMetrics);
        }
        let pattern_origin =
            source.markup_attribute_origin == crate::widget::LabelMarkupAttributeOrigin::Pattern;
        let underline_positions = if pattern_origin {
            Vec::new()
        } else {
            source.underline_positions.to_vec()
        };
        Ok(Self {
            source: source.label.to_string(),
            use_underline: source.use_underline,
            angle: source.effective_angle(),
            pattern: None,
            attributes: source.effective_attributes(),
            paint_transform: None,
            underline_positions,
            mnemonic: source.mnemonic,
            mnemonic_keyval: source.mnemonic_keyval,
            xalign: source.xalign,
            yalign: source.yalign,
            wrap: source.wrap,
            single_line_mode: source.single_line_mode,
            selectable: source.selectable,
            selection: source.selection,
            wrap_mode: source.wrap_mode,
            lines: source.lines,
            ellipsize: source.ellipsize,
            justification: source.justification,
            direction,
            base_font_description: None,
            paint_spans: Arc::from([]),
            underline_style: None,
            strikethrough_positions: Arc::from([]),
            strikethrough_metrics: None,
            allocated_baseline: None,
            decoration_geometry_clip: None,
        })
    }

    fn horizontal_fraction(&self) -> f64 {
        mirrored(f64::from(self.xalign), self.direction)
    }

    fn layout_origin(
        &self,
        width: f64,
        height: f64,
        ascent: f64,
        bounds: PixelRect,
        content: PixelRect,
    ) -> Result<PathPoint, WidgetPaintError> {
        if !width.is_finite() || width < 0.0 {
            return Err(WidgetPaintError::TextOutsideBounds);
        }
        let x =
            content.x() as f64 + (f64::from(content.width()) - width) * self.horizontal_fraction();
        let y = self.allocated_baseline.map_or_else(
            || content.y() as f64 + (f64::from(content.height()) - height) * f64::from(self.yalign),
            |baseline| bounds.y() as f64 + baseline - ascent,
        );
        PathPoint::new(x, y).map_err(WidgetPaintError::Path)
    }

    fn ellipsis_options(&self) -> TextEllipsisOptions {
        crate::widget::label_ellipsis_options(self.wrap, self.lines, self.ellipsize)
    }

    fn line_alignment(&self) -> Result<TextLineAlignment, WidgetPaintError> {
        let alignment = match (self.justification, self.direction) {
            (LabelJustification::Left, WidgetLayoutDirection::LeftToRight)
            | (LabelJustification::Right, WidgetLayoutDirection::RightToLeft) => {
                TextLineAlignment::Start
            }
            (LabelJustification::Right, WidgetLayoutDirection::LeftToRight)
            | (LabelJustification::Left, WidgetLayoutDirection::RightToLeft) => {
                TextLineAlignment::End
            }
            (LabelJustification::Center, _) => TextLineAlignment::Center,
            (LabelJustification::Fill, WidgetLayoutDirection::LeftToRight) => {
                TextLineAlignment::Start
            }
            (LabelJustification::Fill, WidgetLayoutDirection::RightToLeft) => {
                TextLineAlignment::End
            }
        };
        Ok(alignment)
    }
}

/// Explicit application mnemonic visibility. Existing paint methods remain Hidden;
/// Visible requires an actual Label/Button capture and exact font or application metrics.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum WidgetMnemonicPolicy {
    Window,
    /// Preserve ordinary glyph painting without querying underline metrics.
    #[default]
    Hidden,
    Visible(TextUnderlineSource),
}

/// Actual caller-styled allocated separator body.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SeparatorPaintSnapshot {
    pub geometry: SeparatorGeometry,
}

/// Frozen source policy and resolved scrollbar geometry, without live UI handles.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollbarPaintSnapshot {
    pub snapshot: ScrollbarSnapshot,
    pub geometry: ScrollbarGeometry,
}

fn button_caption_measurement(
    width: f64,
    height: f64,
) -> Result<crate::box_layout::BoxMeasurement, WidgetPaintError> {
    let request = |value: f64| {
        if !value.is_finite()
            || value < 0.0
            || value.ceil() > f64::from(crate::layout::MAX_PIXEL_COUNT)
        {
            return Err(WidgetPaintError::UnsupportedTextMetrics);
        }
        crate::layout::RequestedSize::new(value.ceil() as u32, value.ceil() as u32)
            .map_err(|_| WidgetPaintError::UnsupportedTextMetrics)
    };
    Ok(crate::box_layout::BoxMeasurement {
        horizontal: request(width)?,
        vertical: request(height)?,
    })
}

fn button_caption_bounds(
    content: PixelRect,
    source: &ButtonContentPaintSnapshot,
) -> Result<PixelRect, WidgetPaintError> {
    if source.caption_visible && source.caption_is_widget {
        return Err(WidgetPaintError::ButtonContent(
            ButtonContentError::UnsupportedCaptionWidget,
        ));
    }
    let Some(image) = source.image.as_ref().filter(|_| source.image_visible) else {
        return Ok(content);
    };
    let image = image.measure()?;
    let gap = if source.caption_visible {
        source.spacing
    } else {
        0
    };
    let (width, height) = if matches!(
        source.image_position,
        ButtonImagePosition::Left | ButtonImagePosition::Right
    ) {
        (
            content
                .width()
                .saturating_sub(image.horizontal.natural().saturating_add(gap)),
            content.height(),
        )
    } else {
        (
            content.width(),
            content
                .height()
                .saturating_sub(image.vertical.natural().saturating_add(gap)),
        )
    };
    PixelRect::new(content.x(), content.y(), width, height).map_err(WidgetPaintError::Geometry)
}

// Append clipped raster runs; returns true when any run was emitted, which then requires
// per-sample LinearSamples compositing to avoid seams between runs.
fn append_raster_image(
    fills: &mut Vec<VectorFill>,
    clips: &mut Option<Vec<Option<VectorClipRect>>>,
    image: &crate::image::ImageSnapshot,
    bounds: PixelRect,
    clip: PixelRect,
    flatten: FlattenOptions,
) -> Result<bool, WidgetPaintError> {
    let geometry = image.geometry(bounds, clip)?;
    let (Some(pixels), Some(origin), Some(painted)) =
        (image.storage.pixels(), geometry.image, geometry.painted)
    else {
        return Ok(false);
    };
    let source = PixelRect::new(
        painted.x() - origin.x(),
        painted.y() - origin.y(),
        painted.width(),
        painted.height(),
    )?;
    let origin = PathPoint::new(painted.x() as f64, painted.y() as f64)?;
    let image_fills = raster_pixel_fills(pixels, source, origin, flatten)?;
    let emitted = !image_fills.is_empty();
    push_clipped(
        fills,
        clips,
        image_fills,
        VectorClipRect::from_rect(painted)?,
    );
    Ok(emitted)
}

// Natural content may exceed its allocation; slots keep natural size while image pixels are
// clipped to the allocation. Returns the clip, caption and image rectangles.
fn button_content_geometry(
    source: &ButtonContentPaintSnapshot,
    bounds: PixelRect,
    caption: crate::box_layout::BoxMeasurement,
    direction: WidgetLayoutDirection,
) -> Result<(Option<PixelRect>, Option<PixelRect>, Option<PixelRect>), WidgetPaintError> {
    let image = match source.image.as_ref().filter(|_| source.image_visible) {
        Some(image) => Some(image.measure()?),
        None => None,
    };
    let alignment = (source.alignment.xalign, source.alignment.yalign);
    let (caption, image) = crate::widget::content_geometry(
        bounds,
        caption,
        image,
        source.caption_visible,
        source.image_position,
        source.spacing,
        alignment,
        direction,
    )?;
    let clip = if source.visible {
        bounds.intersection(bounds)
    } else {
        None
    };
    Ok((clip, caption, image))
}

fn append_button_image(
    fills: &mut Vec<VectorFill>,
    clips: &mut Option<Vec<Option<VectorClipRect>>>,
    source: &ButtonContentPaintSnapshot,
    bounds: PixelRect,
    clip: PixelRect,
    flatten: FlattenOptions,
) -> Result<bool, WidgetPaintError> {
    let image = source
        .image
        .as_ref()
        .ok_or(ButtonContentError::StaleCapture)?;
    append_raster_image(fills, clips, image, bounds, clip, flatten)
}

// Image widgets and inline text images share one raster-cell decomposition into horizontal
// equal-color runs. Source profiles stay attached to each run until the scene resolves.
pub(crate) fn raster_pixel_fills(
    pixels: &crate::image::ImagePixels,
    source: PixelRect,
    origin: PathPoint,
    flatten: FlattenOptions,
) -> Result<Vec<VectorFill>, WidgetPaintError> {
    let out_of_bounds = || {
        WidgetPaintError::Image(crate::image::ImageError::Surface(
            crate::surface::SurfaceError::OutOfBounds,
        ))
    };
    if source.intersection(pixels.dimensions().bounds()) != Some(source) && !source.is_empty() {
        return Err(out_of_bounds());
    }
    let mut fills = Vec::new();
    for row in source.y()..source.bottom() {
        let mut column = source.x();
        while column < source.right() {
            let color = pixels
                .surface()
                .pixel(column as u32, row as u32)
                .ok_or_else(out_of_bounds)?;
            let begin = column;
            column += 1;
            while column < source.right()
                && pixels.surface().pixel(column as u32, row as u32) == Some(color)
            {
                column += 1;
            }
            if color.alpha == 0 {
                continue;
            }
            let left = origin.x() + (begin - source.x()) as f64;
            let top = origin.y() + (row - source.y()) as f64;
            let right = left + (column - begin) as f64;
            fills.push(polygon_fill(
                &rect_points(left, top, right, top + 1.0),
                ProfiledColor::from_pixel(color, pixels.profile()),
                flatten,
            )?);
        }
    }
    Ok(fills)
}

fn paint_image_snapshot(
    snapshot: WidgetPaintSnapshot,
    clip: PixelRect,
    flatten: FlattenOptions,
) -> Result<WidgetPaint, WidgetPaintError> {
    let image = snapshot
        .image
        .clone()
        .ok_or(WidgetPaintError::ExpectedImage)?;
    let mut fills = Vec::new();
    let mut clips = None;
    let mut linear_samples = false;
    if let Some(clip) = snapshot
        .bounds
        .intersection(clip)
        .filter(|_| snapshot.visible)
    {
        flatten.validate()?;
        linear_samples = append_raster_image(
            &mut fills,
            &mut clips,
            &image,
            snapshot.bounds,
            clip,
            flatten,
        )?;
    }
    let mut paint = WidgetPaint::new(snapshot, fills, clips);
    paint.linear_samples = linear_samples;
    Ok(paint)
}

impl WidgetPaintSnapshot {
    // A plain record with no widget source: visible, sensitive and without optional parts.
    fn bare(kind: WidgetPaintKind, bounds: PixelRect, text: String) -> Self {
        Self {
            kind,
            bounds,
            text,
            visible: true,
            sensitive: true,
            active: false,
            text_masked: false,
            focus_visible: false,
            mnemonics_visible: false,
            font_map: None,
            switch: None,
            progress: None,
            indicator: None,
            scale: None,
            scrollbar: None,
            separator: None,
            expander: None,
            spinner: None,
            level_bar: None,
            label: None,
            button: None,
            image: None,
            entry: None,
            entry_attributes: None,
            entry_tabs: None,
            entry_font_description: None,
            entry_paint_spans: None,
            entry_runs: None,
            entry_progress: None,
        }
    }

    // Capture a widget that paints no caption text.
    fn capture_plain(
        kind: WidgetPaintKind,
        widget: &WidgetState,
        bounds: PixelRect,
        active: bool,
    ) -> Result<Self, WidgetPaintError> {
        Self::capture(kind, widget, bounds, String::new(), active, false)
    }

    fn capture(
        kind: WidgetPaintKind,
        widget: &WidgetState,
        bounds: PixelRect,
        text: String,
        active: bool,
        text_masked: bool,
    ) -> Result<Self, WidgetPaintError> {
        use crate::widget::WidgetStateFlags;
        let live = !widget.is_destroyed();
        let window = if live {
            widget.containing_window()?
        } else {
            None
        };
        let flags = widget.get_state_flags();
        Ok(Self {
            visible: widget.is_effectively_visible(),
            sensitive: widget.is_effectively_sensitive(),
            active: active
                || flags.contains(WidgetStateFlags::ACTIVE)
                || flags.contains(WidgetStateFlags::CHECKED),
            text_masked,
            focus_visible: live && widget.has_visible_focus()?,
            mnemonics_visible: widget.setting_boolean("gtk-enable-mnemonics", true)
                && widget.is_effectively_sensitive()
                && window
                    .as_ref()
                    .is_some_and(|window| window.get_mnemonics_visible()),
            font_map: if live {
                widget.effective_font_map()?
            } else {
                None
            },
            ..Self::bare(kind, bounds, text)
        })
    }

    pub fn capture_image(
        image: &crate::image::Image,
        bounds: PixelRect,
    ) -> Result<Self, WidgetPaintError> {
        let source = image.prepare_snapshot()?;
        let mut snapshot =
            Self::capture_plain(WidgetPaintKind::Image, &image.widget(), bounds, false)?;
        snapshot.image = Some(Arc::new(source.as_ref().clone()));
        Ok(snapshot)
    }

    /// Prepare an Image leaf without font or theme; frozen pixels use the clipped run form and
    /// source profile. Scene preparation keeps the per-sample compositing policy.
    pub fn paint_image(self, flatten: FlattenOptions) -> Result<WidgetPaint, WidgetPaintError> {
        let clip = self.bounds;
        paint_image_snapshot(self, clip, flatten)
    }

    /// Apply an extra caller clip before raster scanning, keeping the image allocation/alignment.
    /// Later batch clips are preserved but cannot reduce prepared work.
    pub fn paint_image_clipped(
        self,
        clip: PixelRect,
        flatten: FlattenOptions,
    ) -> Result<WidgetPaint, WidgetPaintError> {
        paint_image_snapshot(self, clip, flatten)
    }

    pub fn image(&self) -> Option<&crate::image::ImageSnapshot> {
        self.image.as_deref()
    }

    /// Capture one Label and its ancestry with explicit LTR layout. Source alignment and wrap
    /// policy stay authoritative during painting.
    pub fn capture_label(
        label: &Label,
        logical_bounds: PixelRect,
    ) -> Result<Self, WidgetPaintError> {
        Self::capture_label_with_direction(
            label,
            logical_bounds,
            WidgetLayoutDirection::LeftToRight,
        )
    }

    /// Capture caller-resolved direction for GTK-derived xalign mirroring. This
    /// neither discovers inherited/native direction nor infers it from shaped text.
    pub fn capture_label_with_direction(
        label: &Label,
        logical_bounds: PixelRect,
        direction: WidgetLayoutDirection,
    ) -> Result<Self, WidgetPaintError> {
        use crate::text_attributes::{TextTagStyle, TextUnderline};
        let source = label.snapshot();
        let mut policy = LabelPaintSnapshot::capture(&source, direction)?;
        let css = label
            .widget()
            .get_style_context()
            .ok()
            .and_then(|context| context.capture().ok())
            .and_then(|capture| capture.computed().text_attributes());
        policy.attributes = styled_label_attributes(css.as_ref(), policy.attributes.take());
        if !source.links.is_empty() {
            let pointer = label.link_paint_state();
            let context = label
                .widget()
                .get_style_context()
                .map_err(attribute_error)?;
            let mut colors: Vec<(crate::widget_path::WidgetPathState, ProfiledColor)> = Vec::new();
            let mut attributes = Vec::new();
            // Link appearance precedes markup and application attributes, so
            // explicit foreground/underline attributes retain their precedence.
            for (index, link) in source.links.iter().enumerate() {
                let state = pointer.flags(index, link.visited);
                let color = match colors.iter().find(|(flags, _)| *flags == state) {
                    Some((_, color)) => *color,
                    None => {
                        let color = context
                            .capture_named("link", state)
                            .map_err(attribute_error)?
                            .computed()
                            .color;
                        let color = ProfiledColor::new(color.channels(), 1.0, color.profile())?;
                        colors.push((state, color));
                        color
                    }
                };
                let mut style = TextTagStyle::default();
                style.values.foreground = Some(color);
                style.values.underline = TextUnderline::Single;
                style.set_enabled(TextAttributeKey::Foreground, true);
                style.set_enabled(TextAttributeKey::Underline, true);
                attributes.push(crate::widget::LabelAttribute {
                    start_byte: link.bytes.start,
                    end_byte: link.bytes.end,
                    style,
                });
            }
            if let Some(existing) = &policy.attributes {
                attributes.extend_from_slice(existing.entries());
            }
            policy.attributes = Some(crate::widget::LabelAttributes::new(&attributes));
        }
        let widget = label.widget();
        let mut captured = Self::capture(
            WidgetPaintKind::Label,
            widget,
            logical_bounds,
            source.text.to_string(),
            false,
            false,
        )?;
        captured.mnemonics_visible = label.mnemonics_visible()
            && widget.setting_boolean("gtk-enable-mnemonics", true)
            && widget.is_effectively_sensitive()
            && label
                .get_mnemonic_widget()
                .is_none_or(|target| target.is_effectively_sensitive());
        captured.label = Some(Arc::new(policy));
        Ok(captured)
    }

    pub(crate) fn with_label_baseline(mut self, baseline: i32) -> Self {
        if let Some(label) = &mut self.label {
            Arc::make_mut(label).allocated_baseline =
                (baseline >= 0).then_some(f64::from(baseline));
        }
        self
    }

    // Retain the CSS/context description as the merge base, not a face's own
    // description: attributes can replace one field while inheriting all others.
    pub(crate) fn with_label_font_description(
        mut self,
        description: &crate::text_attributes::TextFontDescription,
    ) -> Result<Self, WidgetPaintError> {
        let label = self.label.as_mut().ok_or(WidgetPaintError::ExpectedLabel)?;
        Arc::make_mut(label).base_font_description = Some(normalized_font(description)?);
        Ok(self)
    }

    pub(crate) fn with_entry_font_description(
        mut self,
        description: &crate::text_attributes::TextFontDescription,
    ) -> Result<Self, WidgetPaintError> {
        if self.entry.is_none() {
            return Err(WidgetPaintError::ExpectedEntry);
        }
        self.entry_font_description = Some(normalized_font(description)?);
        Ok(self)
    }

    /// Capture Button caption and mnemonic metadata with ancestor visibility and pixels.
    /// Hidden captions are omitted from display text; no accelerator or Label is created.
    pub fn capture_button(
        button: &Button,
        logical_bounds: PixelRect,
    ) -> Result<Self, WidgetPaintError> {
        Self::capture_button_with_direction(
            button,
            logical_bounds,
            WidgetLayoutDirection::LeftToRight,
        )
    }

    pub fn capture_button_with_direction(
        button: &Button,
        logical_bounds: PixelRect,
        direction: WidgetLayoutDirection,
    ) -> Result<Self, WidgetPaintError> {
        Self::capture_composed_button(
            WidgetPaintKind::Button,
            button,
            logical_bounds,
            false,
            direction,
        )
    }

    fn capture_composed_button(
        kind: WidgetPaintKind,
        button: &Button,
        bounds: PixelRect,
        active: bool,
        direction: WidgetLayoutDirection,
    ) -> Result<Self, WidgetPaintError> {
        let (source, content) = match button.capture_content() {
            Ok(content) => {
                if content.caption_visible && content.caption_is_widget {
                    return Err(WidgetPaintError::ButtonContent(
                        ButtonContentError::UnsupportedCaptionWidget,
                    ));
                }
                if content.image_visible && content.image_is_widget {
                    return Err(WidgetPaintError::ButtonImageWidgetUnsupported);
                }
                (
                    content.caption.as_ref().clone(),
                    Some(Arc::new(content.to_paint_snapshot())),
                )
            }
            Err(ButtonContentError::Widget(WidgetError::Destroyed)) => {
                (button.capture_caption(), None)
            }
            Err(error) => return Err(WidgetPaintError::ButtonContent(error)),
        };
        let text = if content
            .as_ref()
            .is_none_or(|content| content.caption_visible)
        {
            source.text
        } else {
            String::new()
        };
        let active = active || button.interaction().paint_active();
        let mut snapshot = Self::capture(kind, button.widget(), bounds, text, active, false)?;
        snapshot.button = Some(Arc::new(ButtonPaintSnapshot {
            source: source.label,
            use_underline: source.use_underline,
            underline_positions: source.underline_positions,
            mnemonic: source.mnemonic,
            mnemonic_keyval: source.mnemonic_keyval,
            destroyed: button.widget().is_destroyed(),
            alignment: button.alignment_snapshot(),
            relief: button.relief(),
            direction,
            content,
        }));
        Ok(snapshot)
    }

    /// Capture an owning control's active state through its actual Button body.
    /// The caller supplies resolved direction; no separate indicator is synthesized.
    pub fn capture_button_state(
        button: &Button,
        bounds: PixelRect,
        active: bool,
        direction: WidgetLayoutDirection,
    ) -> Result<Self, WidgetPaintError> {
        Self::capture_composed_button(
            WidgetPaintKind::ToggleButton,
            button,
            bounds,
            active,
            direction,
        )
    }

    pub fn capture_toggle(
        toggle: &ToggleButton,
        logical_bounds: PixelRect,
    ) -> Result<Self, WidgetPaintError> {
        Self::capture_toggle_with_direction(
            toggle,
            logical_bounds,
            WidgetLayoutDirection::LeftToRight,
        )
    }

    pub fn capture_toggle_with_direction(
        toggle: &ToggleButton,
        bounds: PixelRect,
        direction: WidgetLayoutDirection,
    ) -> Result<Self, WidgetPaintError> {
        let mut snapshot = Self::capture_composed_button(
            WidgetPaintKind::ToggleButton,
            &toggle.button(),
            bounds,
            toggle.is_active(),
            direction,
        )?;
        if toggle.get_mode() {
            snapshot.indicator = Some(WidgetIndicatorSnapshot {
                kind: WidgetIndicatorKind::Check,
                state: crate::check_button::CheckButtonSnapshot {
                    active: toggle.is_active(),
                    presentation: crate::check_button::CheckButtonPresentation {
                        draw_indicator: true,
                        inconsistent: toggle.get_inconsistent(),
                        direction,
                    },
                },
                metrics: WidgetIndicatorMetrics::default(),
            });
        }
        Ok(snapshot)
    }

    /// Freeze actual delayed backend/handle state and concrete ancestry. Backend
    /// state chooses the trough palette; animation position chooses the handle.
    pub fn capture_switch(
        switch: &Switch,
        logical_bounds: PixelRect,
    ) -> Result<Self, WidgetPaintError> {
        let state = switch.snapshot();
        let mut snapshot = Self::capture_plain(
            WidgetPaintKind::Switch,
            &switch.widget(),
            logical_bounds,
            state.state,
        )?;
        snapshot.switch = Some(state);
        Ok(snapshot)
    }

    pub const fn switch_state(&self) -> Option<SwitchSnapshot> {
        self.switch
    }

    /// Freeze progress geometry/display text from one committed source snapshot; supplied requests
    /// resolve style/font sizes. No font parsing, frame advancement or theme discovery.
    pub fn capture_progress_bar(
        progress: &ProgressBar,
        logical_bounds: PixelRect,
        metrics: ProgressBarLayoutMetrics,
    ) -> Result<Self, WidgetPaintError> {
        let state = progress.snapshot();
        let mut snapshot = Self::capture(
            WidgetPaintKind::ProgressBar,
            &progress.widget(),
            logical_bounds,
            state.display_text().unwrap_or_default(),
            false,
            false,
        )?;
        if snapshot.visible && !logical_bounds.is_empty() {
            snapshot.progress = Some(state.geometry(logical_bounds, metrics)?);
        }
        Ok(snapshot)
    }

    pub const fn progress_geometry(&self) -> Option<ProgressBarGeometry> {
        self.progress
    }

    /// Capture actual check caption, mixed state and concrete ancestor eligibility.
    /// Existing caption allocation precedes shared text retention bounds.
    pub fn capture_check(
        check: &CheckButton,
        bounds: PixelRect,
        metrics: WidgetIndicatorMetrics,
    ) -> Result<Self, WidgetPaintError> {
        Self::capture_check_indicator(check, bounds, metrics, check.indicator_kind())
    }

    /// Share actual check state and geometry while selecting the indicator shape.
    /// Radio grouping remains the owning control's responsibility.
    pub fn capture_check_indicator(
        check: &CheckButton,
        bounds: PixelRect,
        metrics: WidgetIndicatorMetrics,
        kind: WidgetIndicatorKind,
    ) -> Result<Self, WidgetPaintError> {
        let mut state = check.snapshot();
        let flags = check.widget().get_state_flags();
        state.active |= flags.contains(crate::widget::WidgetStateFlags::ACTIVE)
            || flags.contains(crate::widget::WidgetStateFlags::CHECKED);
        state.presentation.inconsistent |=
            flags.contains(crate::widget::WidgetStateFlags::INCONSISTENT);
        let mut snapshot = Self::capture_composed_button(
            match kind {
                WidgetIndicatorKind::Check => WidgetPaintKind::CheckButton,
                WidgetIndicatorKind::Radio => WidgetPaintKind::RadioButton,
            },
            &check.button(),
            bounds,
            state.active,
            state.presentation.direction,
        )?;
        snapshot.indicator = Some(WidgetIndicatorSnapshot {
            kind,
            state,
            metrics,
        });
        Ok(snapshot)
    }

    /// Capture actual radio caption/indicator state without retaining a group/body.
    pub fn capture_radio(
        radio: &RadioButton,
        bounds: PixelRect,
        metrics: WidgetIndicatorMetrics,
    ) -> Result<Self, WidgetPaintError> {
        let state = radio.snapshot();
        let mut snapshot = Self::capture_composed_button(
            WidgetPaintKind::RadioButton,
            &radio.button(),
            bounds,
            state.active,
            state.presentation.direction,
        )?;
        snapshot.indicator = Some(WidgetIndicatorSnapshot {
            kind: WidgetIndicatorKind::Radio,
            state,
            metrics,
        });
        Ok(snapshot)
    }

    pub const fn indicator(&self) -> Option<WidgetIndicatorSnapshot> {
        self.indicator
    }

    /// Freeze Scale formatting and validated source geometry; formatter callbacks run in Scale's
    /// own snapshot. Caller metrics must match the captured revision and mark identities.
    pub fn capture_scale(
        scale: &Scale,
        input: ScaleLayoutInput,
        metrics: &ScaleLayoutMetrics,
    ) -> Result<Self, WidgetPaintError> {
        let presentation = scale.presentation_snapshot()?;
        let geometry = scale.capture_geometry(&presentation.snapshot, input, metrics)?;
        let text = presentation.value_text.clone().unwrap_or_default();
        let mut snapshot = Self::capture(
            WidgetPaintKind::Scale,
            &scale.widget(),
            input.widget_bounds,
            text,
            false,
            false,
        )?;
        snapshot.scale = Some(Arc::new(ScalePaintSnapshot {
            presentation,
            geometry,
        }));
        Ok(snapshot)
    }

    pub fn scale(&self) -> Option<&ScalePaintSnapshot> {
        self.scale.as_deref()
    }

    /// Capture source scrollbar geometry and ancestry; caller metrics supply minimum requests and
    /// rectangles. No theme discovery, frame advancement, input or native calls.
    pub fn capture_scrollbar(
        scrollbar: &Scrollbar,
        input: ScrollbarLayoutInput,
        metrics: ScrollbarLayoutMetrics,
    ) -> Result<Self, WidgetPaintError> {
        let state = scrollbar.snapshot();
        let mut captured = Self::capture_plain(
            WidgetPaintKind::Scrollbar,
            &scrollbar.widget(),
            input.widget,
            false,
        )?;
        if captured.visible && !input.widget.is_empty() {
            captured.scrollbar = Some(ScrollbarPaintSnapshot {
                snapshot: state,
                geometry: scrollbar.capture_geometry(state, input, metrics)?,
            });
        }
        Ok(captured)
    }

    pub const fn scrollbar(&self) -> Option<ScrollbarPaintSnapshot> {
        self.scrollbar
    }

    /// Capture actual oriented separator requests/geometry without CSS/native
    /// discovery. Empty/concealed captures emit no primitives or font processing.
    pub fn capture_separator(
        separator: &Separator,
        bounds: PixelRect,
        requests: crate::box_layout::BoxMeasurement,
    ) -> Result<Self, WidgetPaintError> {
        let mut captured = Self::capture_plain(
            WidgetPaintKind::Separator,
            &separator.widget(),
            bounds,
            false,
        )?;
        if captured.visible && !bounds.is_empty() {
            captured.separator = Some(SeparatorPaintSnapshot {
                geometry: separator.geometry(bounds, requests)?,
            });
        }
        Ok(captured)
    }

    pub const fn separator(&self) -> Option<SeparatorPaintSnapshot> {
        self.separator
    }

    /// Freeze an allocation into plain worker-owned geometry; label/content stay
    /// separate. No measurement, input or theme discovery.
    pub fn capture_expander(
        expander: &Expander,
        geometry: &ExpanderGeometry,
    ) -> Result<Self, WidgetPaintError> {
        let geometry = *geometry;
        let mut captured = Self::capture_plain(
            WidgetPaintKind::Expander,
            &expander.widget(),
            geometry.bounds,
            geometry.expanded,
        )?;
        captured.expander = Some(geometry);
        Ok(captured)
    }

    pub const fn expander(&self) -> Option<ExpanderGeometry> {
        self.expander
    }

    /// Freeze an exact activity frame and its concrete ancestry before worker paint.
    pub fn capture_spinner(
        spinner: &Spinner,
        geometry: &SpinnerGeometry,
    ) -> Result<Self, WidgetPaintError> {
        let geometry = *geometry;
        let mut captured = Self::capture_plain(
            WidgetPaintKind::Spinner,
            &spinner.widget(),
            geometry.bounds,
            geometry.snapshot.running,
        )?;
        captured.spinner = Some(geometry);
        Ok(captured)
    }

    pub const fn spinner(&self) -> Option<SpinnerGeometry> {
        self.spinner
    }

    /// Freeze an allocation, including physical node identities and threshold classes.
    /// Captures own the geometry; source and ancestor handles stay on UI.
    pub fn capture_level_bar(
        bar: &LevelBar,
        geometry: &LevelBarGeometry,
    ) -> Result<Self, WidgetPaintError> {
        let geometry = geometry.clone();
        let mut captured = Self::capture_plain(
            WidgetPaintKind::LevelBar,
            &bar.widget(),
            geometry.bounds,
            false,
        )?;
        captured.level_bar = Some(Arc::new(geometry));
        Ok(captured)
    }

    pub fn level_bar(&self) -> Option<&LevelBarGeometry> {
        self.level_bar.as_deref()
    }

    /// Paint a LevelBar with one explicit color per physical node, including zero-value nodes.
    /// Rectangles keep source order and root clipping; CSS borders and ancestor clips are external.
    pub fn paint_level_bar(
        self,
        node_colors: &[ProfiledColor],
        flatten: FlattenOptions,
    ) -> Result<WidgetPaint, WidgetPaintError> {
        let geometry = self
            .level_bar
            .clone()
            .ok_or(WidgetPaintError::ExpectedLevelBar)?;
        paint_level_bar(self, &geometry, LevelBarColors::Nodes(node_colors), flatten)
    }

    /// Capture the actual numeric entry display through its shared Entry body.
    /// No implicit update, arrow gadgets, native theme or repeat control is drawn.
    pub fn capture_spin(spin: &SpinButton, bounds: PixelRect) -> Result<Self, WidgetPaintError> {
        Self::capture_spin_with_context(spin, bounds, false, WidgetLayoutDirection::LeftToRight)
    }

    /// Capture the actual Spin Entry with caller focus/direction; native stepper
    /// gadgets remain outside this caption/frame paint slice.
    pub fn capture_spin_with_context(
        spin: &SpinButton,
        bounds: PixelRect,
        focused: bool,
        direction: WidgetLayoutDirection,
    ) -> Result<Self, WidgetPaintError> {
        let mut snapshot =
            Self::capture_entry_with_context(&spin.entry(), bounds, focused, direction)?;
        snapshot.kind = WidgetPaintKind::SpinButton;
        Ok(snapshot)
    }

    /// Capture with explicit default unfocused LTR presentation. Applications with
    /// local focus must use capture_entry_with_context; native focus is not inferred.
    pub fn capture_entry(
        entry: &Entry,
        logical_bounds: PixelRect,
    ) -> Result<Self, WidgetPaintError> {
        Self::capture_entry_with_context(
            entry,
            logical_bounds,
            false,
            WidgetLayoutDirection::LeftToRight,
        )
    }

    /// Freeze Entry display selection with caller focus/direction; masked capture never reads
    /// cleartext. Visible progress needs capture_entry_with_progress.
    pub fn capture_entry_with_context(
        entry: &Entry,
        logical_bounds: PixelRect,
        focused: bool,
        direction: WidgetLayoutDirection,
    ) -> Result<Self, WidgetPaintError> {
        let layout = entry.capture_layout_text(focused, direction)?;
        Self::capture_entry_layout(entry, &layout, logical_bounds)
    }

    pub(crate) fn capture_entry_layout(
        entry: &Entry,
        layout: &crate::entry::EntryLayoutSnapshot,
        logical_bounds: PixelRect,
    ) -> Result<Self, WidgetPaintError> {
        let css = entry
            .widget()
            .get_style_context()
            .ok()
            .and_then(|context| context.capture().ok())
            .and_then(|capture| capture.computed().text_attributes());
        let attributes = styled_label_attributes(css.as_ref(), layout.layout_attributes());
        let source = layout.display();
        let selection = layout.selection();
        let policy = EntryPaintSnapshot {
            standard_cursor_byte: layout.standard_cursor_byte()?,
            kind: source.kind,
            focused: source.focused,
            direction: source.direction,
            selection_anchor: selection.anchor,
            cursor: selection.cursor,
            scroll_offset: entry.get_scroll_offset(),
            allocated_baseline: None,
            character_count: selection.character_count,
            xalign: source.policy.xalign,
            width_chars: source.policy.width_chars,
            max_width_chars: source.policy.max_width_chars,
            has_frame: source.policy.has_frame,
            progress: entry.progress_snapshot(),
            editable: entry.editable().identity(),
            display_revision: entry.presentation_epoch(),
        };
        let mut snapshot = Self::capture(
            WidgetPaintKind::Entry,
            &entry.widget(),
            logical_bounds,
            layout.paint_text().to_owned(),
            false,
            source.kind == EntryDisplayKind::Masked,
        )?;
        snapshot.entry = Some(policy);
        snapshot.entry_attributes = attributes;
        snapshot.entry_tabs = layout.tabs().cloned();
        Ok(snapshot)
    }

    /// Freeze Entry progress for scalar or shaped painting; geometry, clip and color are caller
    /// inputs. Allocation and clip must fit the root bounds; state is checked before publication.
    pub fn capture_entry_with_progress(
        entry: &Entry,
        logical_bounds: PixelRect,
        focused: bool,
        direction: WidgetLayoutDirection,
        layout: EntryProgressLayout,
        color: ProfiledColor,
    ) -> Result<Self, WidgetPaintError> {
        if layout.direction != direction {
            return Err(WidgetPaintError::Entry(EntryError::InvalidProgressGeometry));
        }
        require_inside(logical_bounds, layout.allocation)?;
        require_inside(logical_bounds, layout.clip)?;
        let geometry = entry.progress_snapshot().geometry(layout)?;
        let mut snapshot =
            Self::capture_entry_with_context(entry, logical_bounds, focused, direction)?;
        snapshot.entry_progress = Some(EntryProgressPaintSnapshot {
            geometry,
            color,
            chrome: None,
        });
        Ok(snapshot)
    }

    pub(crate) fn with_entry_progress_style(
        mut self,
        geometry: EntryProgressGeometry,
        style: crate::css::CssComputedStyle,
    ) -> Result<Self, WidgetPaintError> {
        if self.entry.is_none() {
            return Err(WidgetPaintError::ExpectedEntry);
        }
        style.check_uniform_border_paint()?;
        require_inside(self.bounds, geometry.layout().allocation)?;
        require_inside(self.bounds, geometry.layout().clip)?;
        if !style.box_shadows.is_empty() || !style.border_radii.is_right_angled() {
            return Err(WidgetPaintError::EntryProgressChromeUnsupported);
        }
        self.entry_progress = Some(EntryProgressPaintSnapshot {
            geometry,
            color: style.background,
            chrome: Some(style),
        });
        Ok(self)
    }

    pub fn entry_progress_policy(&self) -> Option<EntryProgressPaintSnapshot> {
        self.entry_progress.clone()
    }

    pub const fn kind(&self) -> WidgetPaintKind {
        self.kind
    }

    pub const fn logical_bounds(&self) -> PixelRect {
        self.bounds
    }

    /// Frozen display text; masks hide stored passwords, while IM preedit is visible.
    pub fn display_text(&self) -> &str {
        &self.text
    }

    pub fn font_map(&self) -> Option<&FontMap> {
        self.font_map.as_ref()
    }

    /// Resolve the inherited catalog into a paint font; style pixel size stays unless Label sets
    /// it. Label face attributes merge with this description; no fallback runs are invented.
    pub fn paint_from_font_map(
        self,
        description: &crate::text_attributes::TextFontDescription,
        style: WidgetPaintStyle,
        flatten: FlattenOptions,
    ) -> Result<WidgetPaint, WidgetPaintError> {
        let (font, captured) = self.with_font_map(description)?;
        captured.paint(font, style, flatten)
    }

    pub fn paint_shaped_from_font_map(
        self,
        description: &crate::text_attributes::TextFontDescription,
        style: WidgetPaintStyle,
        flatten: FlattenOptions,
        direction: TextShapeDirection,
        configuration: &TextShapingConfig,
    ) -> Result<WidgetPaint, WidgetPaintError> {
        let (font, captured) = self.with_font_map(description)?;
        captured.paint_shaped(font, style, flatten, direction, configuration)
    }

    fn resolve_font(
        &self,
        description: &crate::text_attributes::TextFontDescription,
    ) -> Result<Arc<Font>, WidgetPaintError> {
        let map = self
            .font_map
            .as_ref()
            .ok_or(WidgetPaintError::MissingFontMap)?;
        Ok(map.resolve(description)?.font())
    }

    fn with_font_map(
        self,
        description: &crate::text_attributes::TextFontDescription,
    ) -> Result<(Arc<Font>, Self), WidgetPaintError> {
        let font = self.resolve_font(description)?;
        let captured = if self.label.is_some() {
            self.with_label_font_description(description)?
        } else {
            self
        };
        Ok((font, captured))
    }

    pub fn label(&self) -> Option<&LabelPaintSnapshot> {
        self.label.as_deref()
    }

    pub fn button(&self) -> Option<&ButtonPaintSnapshot> {
        self.button.as_deref()
    }

    pub(crate) fn with_entry_baseline(mut self, baseline: i32) -> Self {
        if let Some(entry) = &mut self.entry {
            entry.allocated_baseline = (baseline >= 0).then_some(baseline);
        }
        self
    }

    pub fn entry(&self) -> Option<&EntryPaintSnapshot> {
        self.entry.as_ref()
    }

    pub const fn is_visible(&self) -> bool {
        self.visible
    }

    pub const fn is_sensitive(&self) -> bool {
        self.sensitive
    }

    pub const fn is_active(&self) -> bool {
        self.active
    }

    pub const fn is_text_masked(&self) -> bool {
        self.text_masked
    }

    /// Map this exact logical rectangle with the existing nearest-edge input policy.
    /// Antialiased/fractional vector coverage is not identical to a half-open hit box.
    pub fn physical_input_bounds(&self, scale: ScaleFactor) -> Result<PixelRect, WidgetPaintError> {
        scale
            .snap_rect(self.bounds)
            .map_err(WidgetPaintError::Scaling)
    }

    /// Prepare owned logical fills without driver calls; concealed or empty captures skip font
    /// work. Stored Label wrap/alignment override caption policy.
    pub fn paint(
        self,
        font: Arc<Font>,
        style: WidgetPaintStyle,
        flatten: FlattenOptions,
    ) -> Result<WidgetPaint, WidgetPaintError> {
        self.paint_wrapped(font, style, flatten, TextWrapMode::None, 0.0)
    }

    /// Paint hard breaks and optional scalar/whitespace wrapping, unshaped (no Pango, tabs or
    /// bidi). A captured Label's wrap/alignment overrides style; Entries force one unwrapped line.
    pub fn paint_wrapped(
        self,
        font: Arc<Font>,
        style: WidgetPaintStyle,
        flatten: FlattenOptions,
        wrap: TextWrapMode,
        line_spacing: f64,
    ) -> Result<WidgetPaint, WidgetPaintError> {
        self.paint_text(
            font,
            style,
            flatten,
            PaintTextMode::Scalar { wrap, line_spacing },
            WidgetMnemonicPolicy::Window,
            None,
        )
    }

    /// Paint scalar Label text and opt-in selection backgrounds from captured endpoints.
    /// Visible ellipsis or scalar RTL selection refuses; foreground selection needs LinearSamples.
    pub fn paint_label_with_selection(
        self,
        font: Arc<Font>,
        style: WidgetPaintStyle,
        flatten: FlattenOptions,
        line_spacing: f64,
        policy: WidgetLabelSelectionPolicy,
    ) -> Result<WidgetPaint, WidgetPaintError> {
        if self.label.is_none() {
            return Err(WidgetPaintError::ExpectedLabel);
        }
        self.paint_wrapped(font, style, flatten, TextWrapMode::None, line_spacing)?
            .with_label_selection(policy, flatten)
    }

    /// Whole retained clusters get backgrounds; partial-cluster selection refuses without ligature
    /// caret data. Direction/script are caller-resolved; no mixed-bidi itemization.
    pub fn paint_label_shaped_with_selection(
        self,
        font: Arc<Font>,
        style: WidgetPaintStyle,
        flatten: FlattenOptions,
        direction: TextShapeDirection,
        configuration: &TextShapingConfig,
        line_spacing: f64,
        policy: WidgetLabelSelectionPolicy,
    ) -> Result<WidgetPaint, WidgetPaintError> {
        if self.label.is_none() {
            return Err(WidgetPaintError::ExpectedLabel);
        }
        self.paint_shaped_wrapped(
            font,
            style,
            flatten,
            direction,
            configuration,
            ShapedTextWrapMode::None,
            line_spacing,
        )?
        .with_label_selection(policy, flatten)
    }

    /// Shape display bytes with the caller's immutable font, script, language and features.
    /// No bidi itemization, fallback or markup; overflow rejects the whole paint.
    pub fn paint_shaped(
        self,
        font: Arc<Font>,
        style: WidgetPaintStyle,
        flatten: FlattenOptions,
        direction: TextShapeDirection,
        configuration: &TextShapingConfig,
    ) -> Result<WidgetPaint, WidgetPaintError> {
        let mode = PaintTextMode::shaped(direction, configuration);
        self.paint_text(
            font,
            style,
            flatten,
            mode,
            WidgetMnemonicPolicy::Window,
            None,
        )
    }

    /// Shape standalone hard-break/wrapped lines with cluster provenance.
    /// Invalid feature ranges reject; Character/WordCharacter use engine-cluster fallback.
    pub fn paint_shaped_wrapped(
        self,
        font: Arc<Font>,
        style: WidgetPaintStyle,
        flatten: FlattenOptions,
        direction: TextShapeDirection,
        configuration: &TextShapingConfig,
        wrap: ShapedTextWrapMode,
        line_spacing: f64,
    ) -> Result<WidgetPaint, WidgetPaintError> {
        self.paint_text(
            font,
            style,
            flatten,
            PaintTextMode::Shaped {
                direction,
                configuration,
                wrap,
                line_spacing,
            },
            WidgetMnemonicPolicy::Window,
            None,
        )
    }

    /// Paint captured Label/Button mnemonics with caller-selected visibility and metrics.
    /// No native mnemonic discovery; missing or unusable metrics reject.
    pub fn paint_with_mnemonics(
        self,
        font: Arc<Font>,
        style: WidgetPaintStyle,
        flatten: FlattenOptions,
        policy: WidgetMnemonicPolicy,
    ) -> Result<WidgetPaint, WidgetPaintError> {
        self.paint_text(font, style, flatten, PaintTextMode::PLAIN, policy, None)
    }

    /// Shape and paint mnemonic marks over retained clusters; mixed original/synthetic ellipsis
    /// clusters are skipped. Cluster coverage does not claim grapheme/Pango underline equivalence.
    pub fn paint_shaped_with_mnemonics(
        self,
        font: Arc<Font>,
        style: WidgetPaintStyle,
        flatten: FlattenOptions,
        direction: TextShapeDirection,
        configuration: &TextShapingConfig,
        policy: WidgetMnemonicPolicy,
    ) -> Result<WidgetPaint, WidgetPaintError> {
        let mode = PaintTextMode::shaped(direction, configuration);
        self.paint_text(font, style, flatten, mode, policy, None)
    }

    /// Paint an Entry/Spin capture with explicit placeholder foreground (selected placeholder
    /// only). Single-paragraph controls reject; overflow has no implicit cursor scrolling.
    pub fn paint_entry(
        self,
        font: Arc<Font>,
        style: WidgetPaintStyle,
        flatten: FlattenOptions,
        placeholder_color: ProfiledColor,
    ) -> Result<WidgetPaint, WidgetPaintError> {
        self.paint_entry_text(
            font,
            style,
            flatten,
            placeholder_color,
            PaintTextMode::PLAIN,
        )
    }

    /// Shape the same explicit Entry policy with exact caller script/language/font.
    /// Layout direction controls alignment independently of shaping direction.
    pub fn paint_entry_shaped(
        self,
        font: Arc<Font>,
        style: WidgetPaintStyle,
        flatten: FlattenOptions,
        placeholder_color: ProfiledColor,
        direction: TextShapeDirection,
        configuration: &TextShapingConfig,
    ) -> Result<WidgetPaint, WidgetPaintError> {
        let mode = PaintTextMode::shaped(direction, configuration);
        self.paint_entry_text(font, style, flatten, placeholder_color, mode)
    }

    fn paint_entry_text(
        self,
        font: Arc<Font>,
        style: WidgetPaintStyle,
        flatten: FlattenOptions,
        placeholder_color: ProfiledColor,
        mode: PaintTextMode<'_>,
    ) -> Result<WidgetPaint, WidgetPaintError> {
        if self.entry.is_none() {
            return Err(WidgetPaintError::ExpectedEntry);
        }
        let placeholder = Some(placeholder_color);
        self.paint_text(
            font,
            style,
            flatten,
            mode,
            WidgetMnemonicPolicy::Hidden,
            placeholder,
        )
    }

    /// Entry/Spin selection uses captured scalar endpoints over displayed text or masks.
    /// Colors and focus are explicit; captured scrolling clips selection with the text.
    pub fn paint_entry_with_selection(
        self,
        font: Arc<Font>,
        style: WidgetPaintStyle,
        flatten: FlattenOptions,
        placeholder_color: ProfiledColor,
        policy: WidgetTextSelectionPolicy,
    ) -> Result<WidgetPaint, WidgetPaintError> {
        self.paint_entry(font, style, flatten, placeholder_color)?
            .with_entry_selection(policy, flatten)
    }

    /// Caller-resolved horizontal shaping admits whole source clusters, including
    /// RTL. Partial clusters refuse without caret data; mixed bidi is not itemized.
    pub fn paint_entry_shaped_with_selection(
        self,
        font: Arc<Font>,
        style: WidgetPaintStyle,
        flatten: FlattenOptions,
        placeholder_color: ProfiledColor,
        direction: TextShapeDirection,
        configuration: &TextShapingConfig,
        policy: WidgetTextSelectionPolicy,
    ) -> Result<WidgetPaint, WidgetPaintError> {
        self.paint_entry_shaped(
            font,
            style,
            flatten,
            placeholder_color,
            direction,
            configuration,
        )?
        .with_entry_selection(policy, flatten)
    }

    fn paint_text(
        self,
        font: Arc<Font>,
        style: WidgetPaintStyle,
        flatten: FlattenOptions,
        mode: PaintTextMode<'_>,
        mnemonic_policy: WidgetMnemonicPolicy,
        placeholder_color: Option<ProfiledColor>,
    ) -> Result<WidgetPaint, WidgetPaintError> {
        let mnemonic_policy = match mnemonic_policy {
            WidgetMnemonicPolicy::Window
                if self.mnemonics_visible && (self.label.is_some() || self.button.is_some()) =>
            {
                WidgetMnemonicPolicy::Visible(TextUnderlineSource::Font)
            }
            WidgetMnemonicPolicy::Window => WidgetMnemonicPolicy::Hidden,
            policy => policy,
        };
        if matches!(mnemonic_policy, WidgetMnemonicPolicy::Visible(_))
            && self.label.is_none()
            && self.button.is_none()
        {
            return Err(WidgetPaintError::MnemonicCaptionRequired);
        }
        if self.image.is_some() {
            return self.paint_image(flatten);
        }
        let mut clips = None;
        if !self.visible || self.bounds.is_empty() {
            return Ok(WidgetPaint::new(self, Vec::new(), None));
        }
        if !self.text.is_empty()
            && matches!(mode, PaintTextMode::Scalar { .. })
            && self
                .label
                .as_ref()
                .is_some_and(|label| label.justification == LabelJustification::Fill)
        {
            return Err(WidgetPaintError::LabelFillJustificationUnsupported);
        }
        flatten.validate()?;
        let has_entries = |attributes: &Option<crate::widget::LabelAttributes>| {
            attributes
                .as_ref()
                .is_some_and(|attributes| !attributes.entries().is_empty())
        };
        if self.entry.is_some()
            && (self.entry_font_description.is_some() || has_entries(&self.entry_attributes))
        {
            return self.paint_attributed_entry(
                font,
                style,
                flatten,
                mode,
                mnemonic_policy,
                placeholder_color,
            );
        }
        if let Some(label) = &self.label {
            if has_entries(&label.attributes) || label.base_font_description.is_some() {
                return self.paint_attributed_label(
                    font,
                    style,
                    flatten,
                    mode,
                    mnemonic_policy,
                    placeholder_color,
                );
            }
            if label.angle != 0.0 && label.angle != 360.0 {
                return self.paint_rotated_label(
                    font,
                    style,
                    flatten,
                    mode,
                    mnemonic_policy,
                    placeholder_color,
                );
            }
        }
        if let Some(geometry) = self.level_bar.clone() {
            return paint_level_bar(self, &geometry, LevelBarColors::Roles(style), flatten);
        }
        if let Some(geometry) = self.spinner {
            return paint_spinner(self, geometry, style, flatten);
        }
        if let Some(geometry) = self.expander {
            return paint_expander(self, geometry, style, flatten);
        }
        if let Some(scale) = self.scale.clone() {
            return paint_scale(self, &scale, font, style, flatten, mode);
        }
        if let Some(scrollbar) = self.scrollbar {
            return paint_scrollbar(self, scrollbar, style, flatten);
        }
        // Pango renders paragraph separators as visible control glyphs in this policy.
        // Source bytes are kept and that mapping refuses rather than deleting separators.
        if self
            .label
            .as_ref()
            .is_some_and(|label| label.single_line_mode)
            && self
                .text
                .chars()
                .any(|character| matches!(character, '\n' | '\r' | '\u{2028}' | '\u{2029}'))
        {
            return Err(WidgetPaintError::LabelSingleParagraphUnsupported);
        }
        if self.entry.is_some()
            && self.text.chars().any(|character| {
                character.is_control() && character != '\t'
                    || matches!(character, '\u{2028}' | '\u{2029}')
            })
        {
            return Err(WidgetPaintError::EntrySingleParagraphUnsupported);
        }
        if self.entry.is_some_and(|entry| entry.progress.visible()) && self.entry_progress.is_none()
        {
            return Err(WidgetPaintError::EntryProgressGeometryRequired);
        }
        let placeholder = self
            .entry
            .is_some_and(|entry| entry.kind == EntryDisplayKind::Placeholder);
        if placeholder && !self.text.is_empty() && placeholder_color.is_none() {
            return Err(WidgetPaintError::EntryPlaceholderColorRequired);
        }
        let palette = style.palette(self.sensitive, self.active);
        let text_color = if placeholder {
            placeholder_color.unwrap_or(palette.text)
        } else {
            palette.text
        };
        let indicator = self
            .indicator
            .filter(|indicator| indicator.state.presentation.draw_indicator);
        let boxed = self.kind != WidgetPaintKind::Label && indicator.is_none();
        let border_width = if boxed && self.entry.is_none_or(|entry| entry.has_frame) {
            style.border_width
        } else {
            0
        };
        let box_bounds = self
            .progress
            .map_or(self.bounds, |progress| progress.trough);
        let border_inner = inset(box_bounds, WidgetPaintPadding::uniform(border_width))?;
        let mut content = if let Some(progress) = self.progress {
            if self.text.is_empty() {
                border_inner
            } else {
                inset(progress.text.unwrap_or(border_inner), style.padding)?
            }
        } else {
            inset(border_inner, style.padding)?
        };
        let mut fills = Vec::new();
        let mut entry_progress_fill = None;
        if boxed {
            fills = framed_box(
                box_bounds,
                border_width,
                palette.background,
                palette.border,
                flatten,
            )?;
        }
        if let Some(switch) = self.switch {
            let handle = switch.handle_bounds(content)?;
            if !handle.is_empty() {
                fills.push(rectangle_fill(handle, palette.text, flatten)?);
            }
        }
        if let Some(progress) = self.progress {
            if let Some(fill_bounds) = progress.progress.intersection(border_inner) {
                let color = style.palette(self.sensitive, true).background;
                fills.push(rectangle_fill(fill_bounds, color, flatten)?);
            }
        }
        if let Some(progress) = &self.entry_progress {
            if let Some(rect) = progress.geometry.progress().filter(|rect| !rect.is_empty()) {
                let clip = VectorClipRect::from_rect(progress.geometry.layout().clip)?;
                let rect = match &progress.chrome {
                    Some(css) => css.margin.inner_box(rect)?,
                    None => rect,
                };
                if !rect.is_empty() {
                    entry_progress_fill = Some(fills.len());
                    let mut added = vec![rectangle_fill(rect, progress.color, flatten)?];
                    if let Some(css) = progress.chrome.as_ref().filter(|css| css.border_width != 0)
                    {
                        let inner = inset(rect, WidgetPaintPadding::uniform(css.border_width))?;
                        added.push(border_fill(rect, inner, css.border, flatten)?);
                    }
                    push_clipped(&mut fills, &mut clips, added, clip);
                }
            }
        }
        if let Some(indicator) = indicator {
            let (indicator_bounds, caption_bounds) = indicator_geometry(
                content,
                indicator,
                !self.text.is_empty()
                    || self
                        .button
                        .as_ref()
                        .and_then(|button| button.content.as_ref())
                        .is_some_and(|content| content.image_visible),
            )?;
            fills.extend(paint_indicator(
                indicator_bounds,
                indicator,
                palette,
                flatten,
            )?);
            content = caption_bounds;
        }
        let button_source = self
            .button
            .as_ref()
            .and_then(|button| button.content.as_ref())
            .filter(|source| source.image_visible && source.image.is_some())
            .map(|source| {
                let mut source = source.as_ref().clone();
                if !source.alignment.explicit {
                    let direction = self.button.as_ref().expect("captured Button").direction;
                    source.alignment.xalign =
                        mirrored(style.horizontal.fraction(), direction) as f32;
                    source.alignment.yalign = style.vertical.fraction() as f32;
                }
                source
            });
        let group_content = content;
        let caption_bounds = button_source
            .as_ref()
            .map(|source| button_caption_bounds(content, source))
            .transpose()?
            .unwrap_or(content);
        let mut linear_samples = false;
        // Framed entries already draw their focus border around the outer box.
        // An outline in the text viewport overlaps the insertion caret.
        if self.focus_visible && (self.entry.is_none() || style.border_width == 0) && !content.is_empty() {
            let outline = WINDOW_FOCUS_OUTLINE_WIDTH
                .min(content.width() / 2)
                .min(content.height() / 2);
            if outline != 0 {
                let inner = inset(content, WidgetPaintPadding::uniform(outline))?;
                fills.push(border_fill(content, inner, palette.text, flatten)?);
            }
        }
        let mut text_fill_start = fills.len();
        let mut mnemonic_report = None;
        let text_layout = if self.text.is_empty() && self.entry.is_none() {
            if let Some(source) = &button_source {
                let direction = self.button.as_ref().expect("captured Button").direction;
                let (clip, _, image) = button_content_geometry(
                    source,
                    group_content,
                    button_caption_measurement(0.0, 0.0)?,
                    direction,
                )?;
                if let (Some(image), Some(clip)) = (image, clip) {
                    linear_samples |=
                        append_button_image(&mut fills, &mut clips, source, image, clip, flatten)?;
                    text_fill_start = fills.len();
                }
            }
            None
        } else {
            let origin = PathPoint::new(caption_bounds.x() as f64, caption_bounds.y() as f64)?;
            let button = self
                .button
                .as_deref()
                .filter(|button| button.alignment.explicit);
            let alignment = if self.label.is_some()
                || self.entry.is_some()
                || button.is_some()
                || button_source.is_some()
            {
                TextLineAlignment::Start
            } else {
                match style.horizontal {
                    WidgetPaintAlignment::Start => TextLineAlignment::Start,
                    WidgetPaintAlignment::Center => TextLineAlignment::Center,
                    WidgetPaintAlignment::End => TextLineAlignment::End,
                }
            };
            let mode = if self.entry.is_some() || self.progress.is_some() {
                mode.unwrapped_policy()
            } else {
                self.label
                    .as_ref()
                    .map_or(mode, |label| mode.label_policy(label))
            };
            let ellipsis = if placeholder {
                Some(TextEllipsisOptions {
                    mode: TextEllipsizeMode::End,
                    maximum_lines_per_paragraph: Some(1),
                })
            } else if let Some(progress) = self.progress {
                Some(TextEllipsisOptions {
                    mode: match progress.ellipsize {
                        ProgressBarEllipsize::None => TextEllipsizeMode::None,
                        ProgressBarEllipsize::Start => TextEllipsizeMode::Start,
                        ProgressBarEllipsize::Middle => TextEllipsizeMode::Middle,
                        ProgressBarEllipsize::End => TextEllipsizeMode::End,
                    },
                    maximum_lines_per_paragraph: Some(1),
                })
            } else {
                self.label.as_ref().map(|label| label.ellipsis_options())
            };
            let layout_width = if self
                .label
                .as_ref()
                .is_some_and(|label| !label.wrap && label.ellipsize == TextEllipsizeMode::None)
            {
                f64::from(crate::layout::MAX_PIXEL_COUNT)
            } else {
                f64::from(caption_bounds.width())
            };
            let entry_runs = match (self.entry.is_some(), mode) {
                (
                    true,
                    PaintTextMode::Shaped {
                        direction,
                        configuration,
                        ..
                    },
                ) => entry_bidi_runs(
                    &self.text,
                    self.entry_runs.as_deref().map(<[EntryRunStyle]>::to_vec),
                    Some(&EntryRunStyle {
                        bytes: 0..self.text.len(),
                        font: font.clone(),
                        font_size: style.font_size,
                        configuration: configuration.clone(),
                        level: 0,
                    }),
                    direction,
                )?,
                _ => self.entry_runs.as_deref().map(<[EntryRunStyle]>::to_vec),
            };
            let layout = match (entry_runs, mode) {
                (Some(runs), PaintTextMode::Shaped { direction, .. }) => {
                    PaintTextLayout::Pieces(entry_piece_layout(
                        &self.text,
                        &runs,
                        layout_width,
                        direction,
                        style.missing_glyphs,
                        self.entry_tabs.as_ref(),
                        origin,
                    )?)
                }
                (Some(_), PaintTextMode::Scalar { .. }) => {
                    return Err(WidgetPaintError::EntryTextAttributes);
                }
                (None, _) => mode.layout(
                    font,
                    &self.text,
                    origin,
                    layout_width,
                    style,
                    alignment,
                    ellipsis,
                    self.label.is_some(),
                    self.entry.is_some(),
                    self.entry_tabs.as_ref(),
                )?,
            };
            let layout = if self
                .label
                .as_ref()
                .is_some_and(|label| label.justification == LabelJustification::Fill)
            {
                match layout {
                    PaintTextLayout::Shaped(layout) => PaintTextLayout::Shaped(layout.justified()?),
                    PaintTextLayout::Scalar(_) | PaintTextLayout::Pieces(_) => {
                        return Err(WidgetPaintError::LabelFillJustificationUnsupported);
                    }
                }
            } else {
                layout
            };
            if self.label.is_none()
                && self.entry.is_none()
                && layout.height() > f64::from(caption_bounds.height())
            {
                return Err(WidgetPaintError::TextOutsideBounds);
            }
            let composed_caption = if let Some(source) = &button_source {
                let direction = self.button.as_ref().expect("captured Button").direction;
                let (clip, caption, image) = button_content_geometry(
                    source,
                    group_content,
                    button_caption_measurement(layout.width(), layout.height())?,
                    direction,
                )?;
                if let (Some(image), Some(clip)) = (image, clip) {
                    linear_samples |=
                        append_button_image(&mut fills, &mut clips, source, image, clip, flatten)?;
                    text_fill_start = fills.len();
                }
                caption
            } else {
                None
            };
            let label_origin = if composed_caption.is_some() {
                None
            } else {
                self.label
                    .as_ref()
                    .map(|label| {
                        label.layout_origin(
                            layout.width(),
                            layout.height(),
                            layout.ascent(),
                            self.bounds,
                            content,
                        )
                    })
                    .transpose()?
            };
            let (x, vertical) = if let Some(caption) = composed_caption {
                content = caption;
                (caption.x() as f64, 0.0)
            } else if let Some(origin) = label_origin {
                (origin.x(), 0.0)
            } else if let Some(entry) = self.entry {
                let width = layout.width();
                if !width.is_finite() || width < 0.0 {
                    return Err(WidgetPaintError::TextOutsideBounds);
                }
                let viewport = f64::from(content.width());
                let x = if width > viewport {
                    content.x() as f64 - f64::from(entry.scroll_offset)
                } else {
                    content.x() as f64 + (viewport - width) * entry.horizontal_fraction()
                };
                (x, style.vertical.fraction())
            } else if let Some(button) = button {
                let width = layout.width();
                if !width.is_finite() || width < 0.0 || width > f64::from(content.width()) {
                    return Err(WidgetPaintError::TextOutsideBounds);
                }
                (
                    content.x() as f64
                        + (f64::from(content.width()) - width) * button.horizontal_fraction(),
                    f64::from(button.alignment.yalign.clamp(0.0, 1.0)),
                )
            } else {
                (content.x() as f64, style.vertical.fraction())
            };
            let y = if let Some(baseline) = self.entry.and_then(|entry| entry.allocated_baseline) {
                let available = f64::from(content.height()) - layout.height();
                let offset = if available < 0.0 {
                    available / 2.0
                } else {
                    (f64::from(baseline) - layout.ascent()).clamp(0.0, available)
                };
                content.y() as f64 + offset
            } else if let Some(origin) = label_origin {
                origin.y()
            } else if let Some(baseline) = self
                .label
                .as_ref()
                .and_then(|label| label.allocated_baseline)
            {
                self.bounds.y() as f64 + baseline - layout.ascent()
            } else {
                content.y() as f64 + (f64::from(content.height()) - layout.height()) * vertical
            };
            let origin = PathPoint::new(x, y)?;
            let layout = if let Some(label) = &self.label {
                let width = layout.width();
                layout.positioned_with_line_alignment(origin, width, label.line_alignment()?)?
            } else {
                layout.positioned(origin)?
            };
            let glyph_fills = if let Some(label) = self
                .label
                .as_ref()
                .filter(|label| !label.paint_spans.is_empty())
            {
                layout.vector_fills_with_foregrounds(flatten, text_color, &label.paint_spans)?
            } else if let Some(spans) = self.entry_paint_spans.as_deref() {
                layout.vector_fills_with_foregrounds(flatten, text_color, spans)?
            } else {
                layout.vector_fills(flatten, text_color)?
            };
            if self.label.is_none() && self.entry.is_none() {
                for fill in &glyph_fills {
                    if let Some(bounds) = fill.path.bounds() {
                        if bounds.minimum().x() < content.x() as f64
                            || bounds.minimum().y() < content.y() as f64
                            || bounds.maximum().x() > content.right() as f64
                            || bounds.maximum().y() > content.bottom() as f64
                        {
                            return Err(WidgetPaintError::TextOutsideBounds);
                        }
                    }
                }
            }
            if self.label.is_some() || button_source.is_some() || self.entry.is_some() {
                let frame = if self.entry.is_some() {
                    content
                } else if self.label.is_some() {
                    self.bounds
                } else {
                    group_content
                };
                push_clipped(
                    &mut fills,
                    &mut clips,
                    glyph_fills,
                    VectorClipRect::from_rect(frame)?,
                );
            } else {
                fills.extend(glyph_fills);
            }
            if let Some(label) = self
                .label
                .as_ref()
                .filter(|label| !label.strikethrough_positions.is_empty())
            {
                let clip = match label.decoration_geometry_clip {
                    Some(clip) => clip,
                    None => VectorClipRect::from_rect(self.bounds)?,
                };
                let source = TextUnderlineSource::Explicit(
                    label
                        .strikethrough_metrics
                        .ok_or(WidgetPaintError::LabelStrikethroughMetricsUnavailable)?,
                );
                let strike = label_decoration_paint(
                    &layout,
                    Some(label),
                    &label.strikethrough_positions,
                    source,
                    clip,
                    flatten,
                    palette.text,
                )?;
                push_clipped(&mut fills, &mut clips, strike.fills, clip);
            }
            let pattern_positions = self
                .label
                .as_ref()
                .and_then(|label| label.pattern.as_ref())
                .map(|pattern| {
                    pattern
                        .as_bytes()
                        .iter()
                        .zip(self.text.chars())
                        .enumerate()
                        .filter_map(|(index, (byte, _))| (*byte == b'_').then_some(index))
                        .collect::<Vec<_>>()
                });
            let default_underline = match mnemonic_policy {
                WidgetMnemonicPolicy::Visible(source) => source,
                WidgetMnemonicPolicy::Window | WidgetMnemonicPolicy::Hidden => {
                    TextUnderlineSource::Font
                }
            };
            let default_underline =
                if self.label.is_some() && default_underline == TextUnderlineSource::Font {
                    TextUnderlineSource::FontLow
                } else {
                    default_underline
                };
            let underline_source = (pattern_positions.is_some()
                || matches!(mnemonic_policy, WidgetMnemonicPolicy::Visible(_)))
            .then_some(default_underline);
            if let Some(source) = underline_source {
                let positions = if let Some(pattern) = &pattern_positions {
                    pattern.as_slice()
                } else if let Some(label) = &self.label {
                    label.underline_positions.as_slice()
                } else {
                    self.button
                        .as_ref()
                        .expect("admitted captured Button")
                        .underline_positions
                        .as_slice()
                };
                let decoration_frame = if self.label.is_some() {
                    self.bounds
                } else {
                    content
                };
                let mut clip = match self
                    .label
                    .as_ref()
                    .and_then(|label| label.decoration_geometry_clip)
                {
                    Some(clip) => clip,
                    None => VectorClipRect::from_rect(decoration_frame)?,
                };
                if button_source.is_some() {
                    clip = clip.intersection(VectorClipRect::from_rect(group_content)?);
                }
                let underlines = label_underline_paint(
                    &layout,
                    self.label.as_deref(),
                    positions,
                    source,
                    clip,
                    flatten,
                    palette.text,
                )?;
                mnemonic_report = Some((fills.len(), underlines.report));
                if !underlines.fills.is_empty() {
                    push_clipped(&mut fills, &mut clips, underlines.fills, clip);
                }
            }
            Some(layout)
        };
        let mut paint = WidgetPaint::new(self, fills, clips);
        paint.text_layout = text_layout;
        paint.text_content = Some(content);
        paint.text_fill_start = text_fill_start;
        paint.mnemonic_report = mnemonic_report.map(Arc::new);
        paint.entry_progress_fill = entry_progress_fill;
        paint.linear_samples = linear_samples;
        Ok(paint)
    }

    fn paint_attributed_entry(
        mut self,
        font: Arc<Font>,
        mut style: WidgetPaintStyle,
        flatten: FlattenOptions,
        mode: PaintTextMode<'_>,
        mnemonic_policy: WidgetMnemonicPolicy,
        placeholder_color: Option<ProfiledColor>,
    ) -> Result<WidgetPaint, WidgetPaintError> {
        let attributes = self.entry_attributes.take();
        let base_font = self.entry_font_description.take();
        self.entry_paint_spans = None;
        let placeholder = self
            .entry
            .is_some_and(|entry| entry.kind == EntryDisplayKind::Placeholder);
        self.entry_runs = None;
        let resolved = match resolve_entry_paint_attributes(
            attributes.as_ref(),
            &self.text,
            base_font.as_ref(),
            placeholder,
        ) {
            Ok(resolved) => resolved,
            Err(error) => {
                let Some(description) = base_font.as_ref() else {
                    return Err(error);
                };
                let PaintTextMode::Shaped { configuration, .. } = mode else {
                    return Err(error);
                };
                let base = EntryRunBase {
                    description,
                    font: &font,
                    font_size: style.font_size,
                    configuration,
                    font_map: self.font_map.as_ref(),
                    placeholder,
                };
                let runs =
                    entry_attribute_runs(attributes.as_ref(), &self.text, &base)?.ok_or(error)?;
                return self.paint_entry_runs(
                    runs,
                    attributes,
                    base_font,
                    font,
                    style,
                    flatten,
                    mode,
                    mnemonic_policy,
                    placeholder_color,
                );
            }
        };
        let values = &resolved.values;
        let configuration =
            resolved.shaping_override(mode, WidgetPaintError::EntryTextAttributes)?;
        let mode = mode.with_configuration(configuration.as_ref());
        let font = if resolved.selects_font {
            self.resolve_font(
                values
                    .font
                    .as_ref()
                    .ok_or(WidgetPaintError::EntryTextAttributes)?,
            )?
        } else {
            font
        };
        style.font_size = label_paint_font_size(style.font_size, values, resolved.size_set)?;
        if let Some(color) = values.foreground.filter(|_| !placeholder) {
            style.set_text(color);
        }
        let underline = resolved.underline_set.then_some(values.underline);
        let strikethrough = resolved.strikethrough_set.then_some(values.strikethrough);
        let spans: Arc<[TextPaintSpan]> = Arc::from(resolved.paint_spans);
        if !spans.is_empty() {
            self.entry_paint_spans = Some(spans.clone());
        }
        let foreground = if placeholder {
            placeholder_color.unwrap_or(style.palette(self.sensitive, self.active).text)
        } else {
            style.palette(self.sensitive, self.active).text
        };
        let decoration_font = font.clone();
        let mut painted = self.paint_text(
            font,
            style,
            flatten,
            mode,
            mnemonic_policy,
            placeholder_color,
        )?;
        painted.append_entry_decorations(
            &decoration_font,
            style.font_size,
            &spans,
            underline,
            strikethrough,
            flatten,
            foreground,
        )?;
        painted.snapshot.entry_attributes = attributes;
        painted.snapshot.entry_font_description = base_font;
        Ok(painted)
    }

    // Font attributes over part of the text: paint lays out the runs Entry measuring uses, one
    // per attribute piece; color, underline and strikethrough resolve by interval over the text.
    fn paint_entry_runs(
        mut self,
        runs: Vec<EntryRunStyle>,
        attributes: Option<crate::widget::LabelAttributes>,
        base_font: Option<crate::text_attributes::TextFontDescription>,
        font: Arc<Font>,
        style: WidgetPaintStyle,
        flatten: FlattenOptions,
        mode: PaintTextMode<'_>,
        mnemonic_policy: WidgetMnemonicPolicy,
        placeholder_color: Option<ProfiledColor>,
    ) -> Result<WidgetPaint, WidgetPaintError> {
        let placeholder = self
            .entry
            .is_some_and(|entry| entry.kind == EntryDisplayKind::Placeholder);
        let mut entries = attributes
            .as_ref()
            .map_or(Vec::new(), |attributes| attributes.entries().to_vec());
        if placeholder {
            for entry in &mut entries {
                entry.style.set_enabled(TextAttributeKey::Foreground, false);
            }
        }
        let sets = |key| entries.iter().any(|entry| entry.style.is_set(key));
        let underline = sets(TextAttributeKey::Underline)
            .then_some(crate::text_attributes::TextUnderline::None);
        let strikethrough = sets(TextAttributeKey::Strikethrough).then_some(false);
        let spans: Arc<[TextPaintSpan]> = Arc::from(text_paint_spans(&entries, &self.text)?);
        self.entry_paint_spans = Some(spans.clone());
        self.entry_runs = Some(Arc::from(runs));
        let foreground = if placeholder {
            placeholder_color.unwrap_or(style.palette(self.sensitive, self.active).text)
        } else {
            style.palette(self.sensitive, self.active).text
        };
        let mut painted = self.paint_text(
            font.clone(),
            style,
            flatten,
            mode,
            mnemonic_policy,
            placeholder_color,
        )?;
        painted.append_entry_decorations(
            &font,
            style.font_size,
            &spans,
            underline,
            strikethrough,
            flatten,
            foreground,
        )?;
        painted.snapshot.entry_attributes = attributes;
        painted.snapshot.entry_font_description = base_font;
        Ok(painted)
    }

    fn paint_attributed_label(
        mut self,
        font: Arc<Font>,
        mut style: WidgetPaintStyle,
        flatten: FlattenOptions,
        mode: PaintTextMode<'_>,
        mnemonic_policy: WidgetMnemonicPolicy,
        placeholder_color: Option<ProfiledColor>,
    ) -> Result<WidgetPaint, WidgetPaintError> {
        use crate::text_attributes::TextUnderline;
        let original = self
            .label
            .as_deref()
            .ok_or(WidgetPaintError::ExpectedLabel)?
            .clone();
        let resolved = resolve_label_paint_attributes(
            original.attributes.as_ref(),
            &self.text,
            original.base_font_description.as_ref(),
        )?;
        let values = &resolved.values;
        let configuration =
            resolved.shaping_override(mode, WidgetPaintError::LabelAttributesUnsupported)?;
        let mode = mode.with_configuration(configuration.as_ref());
        let font = if resolved.selects_font {
            let description = values
                .font
                .as_ref()
                .ok_or(WidgetPaintError::LabelAttributesUnsupported)?;
            self.resolve_font(description)?
        } else {
            font
        };
        style.font_size = label_paint_font_size(style.font_size, values, resolved.size_set)?;
        if let Some(foreground) = values
            .foreground
            .filter(|_| resolved.paint_spans.is_empty())
        {
            style.set_text(foreground);
        }
        let mut policy = original.clone();
        policy.attributes = None;
        policy.base_font_description = None;
        policy.underline_style =
            (resolved.underline_set && resolved.paint_spans.is_empty()).then_some(values.underline);
        policy.paint_spans = Arc::from(resolved.paint_spans);
        policy.strikethrough_positions = Arc::from([]);
        policy.strikethrough_metrics = None;
        if resolved.strikethrough_set && style.font_size > 0.0 {
            let positions = label_strikethrough_positions(
                &policy.paint_spans,
                &self.text,
                values.strikethrough,
            )?;
            if !positions.is_empty() {
                policy.strikethrough_metrics = Some(strikethrough_metrics(&font, style.font_size)?);
                policy.strikethrough_positions = Arc::from(positions);
            }
        }
        if policy
            .paint_spans
            .iter()
            .any(|span| span.underline.is_some())
        {
            policy.pattern = Some(label_underline_pattern(
                &policy.paint_spans,
                &self.text,
                &original,
                mnemonic_policy,
            )?);
        } else if resolved.underline_set {
            policy.pattern = Some(if values.underline == TextUnderline::None {
                String::new()
            } else {
                "_".repeat(self.text.chars().count())
            });
        }
        self.label = Some(Arc::new(policy));
        let mut painted = self.paint_text(
            font,
            style,
            flatten,
            mode,
            mnemonic_policy,
            placeholder_color,
        )?;
        let mut restored = original;
        restored.paint_transform = painted
            .snapshot
            .label
            .as_ref()
            .and_then(|label| label.paint_transform);
        painted.snapshot.label = Some(Arc::new(restored));
        Ok(painted)
    }

    fn paint_rotated_label(
        self,
        font: Arc<Font>,
        style: WidgetPaintStyle,
        flatten: FlattenOptions,
        mode: PaintTextMode<'_>,
        mnemonic_policy: WidgetMnemonicPolicy,
        placeholder_color: Option<ProfiledColor>,
    ) -> Result<WidgetPaint, WidgetPaintError> {
        let original = self;
        let source = original
            .label
            .as_deref()
            .ok_or(WidgetPaintError::ExpectedLabel)?;
        if source.wrap || source.ellipsize != TextEllipsizeMode::None {
            return Err(WidgetPaintError::LabelRotatedLayoutUnsupported);
        }
        let content = inset(original.bounds, style.padding)?;
        let diagonal = f64::from(content.width())
            .hypot(f64::from(content.height()))
            .ceil()
            .max(1.0);
        if diagonal > f64::from(i32::MAX) {
            return Err(WidgetPaintError::TextOutsideBounds);
        }
        let mut intermediate = original.clone();
        intermediate.bounds = PixelRect::new(0, 0, diagonal as u32, diagonal as u32)?;
        let mut policy = source.clone();
        policy.angle = 0.0;
        policy.xalign = mirrored(0.0, source.direction) as f32;
        policy.yalign = 0.0;
        policy.allocated_baseline = None;
        // Decorations must survive the temporary canvas before rotation. Final
        // frame clips are applied to transformed paths, including underallocation.
        let limit = crate::vector_render::MAX_VECTOR_GPU_COORDINATE;
        policy.decoration_geometry_clip = Some(VectorClipRect::new(-limit, -limit, limit, limit)?);
        intermediate.label = Some(Arc::new(policy));
        let mut unrotated_style = style;
        unrotated_style.padding = WidgetPaintPadding::default();
        let mut painted = intermediate.paint_text(
            font,
            unrotated_style,
            flatten,
            mode,
            mnemonic_policy,
            placeholder_color,
        )?;
        let (width, height) = painted
            .text_layout
            .as_ref()
            .map_or((0.0, 0.0), |layout| (layout.width(), layout.height()));
        let multiline = painted
            .text_layout
            .as_ref()
            .is_some_and(|layout| layout.line_count() > 1);
        let transform = rotated_label_transform(source, content, width, height, multiline)?;
        for fill in &mut painted.fills {
            *fill = fill.transformed(transform)?;
        }
        let clip = VectorClipRect::from_rect(original.bounds)?;
        painted.clips = Some(vec![Some(clip); painted.fills.len()]);
        painted.text_content = Some(content);
        painted.snapshot = original;
        let mut policy = painted
            .snapshot
            .label
            .as_deref()
            .expect("Label rotation source")
            .clone();
        policy.paint_transform = Some(transform);
        painted.snapshot.label = Some(Arc::new(policy));
        Ok(painted)
    }
}

// Rotation plus floor-snapped translation placing an unrotated width x height layout box in
// content, as GTK get_layout_location does for a rotated Pango context.
fn rotated_label_transform(
    source: &LabelPaintSnapshot,
    content: PixelRect,
    width: f64,
    height: f64,
    multiline: bool,
) -> Result<VectorTransform, WidgetPaintError> {
    let rotation = match source.angle {
        90.0 => VectorTransform::new(0.0, 1.0, -1.0, 0.0, 0.0, 0.0),
        180.0 => VectorTransform::new(-1.0, 0.0, 0.0, -1.0, 0.0, 0.0),
        270.0 => VectorTransform::new(0.0, -1.0, 1.0, 0.0, 0.0, 0.0),
        angle => VectorTransform::rotation(-angle.to_radians()),
    }?;
    let mut low = [f64::INFINITY; 2];
    let mut high = [f64::NEG_INFINITY; 2];
    for (x, y) in [(0.0, 0.0), (width, 0.0), (0.0, height), (width, height)] {
        let point = rotation.apply(PathPoint::new(x, y)?)?;
        low[0] = low[0].min(point.x());
        low[1] = low[1].min(point.y());
        high[0] = high[0].max(point.x());
        high[1] = high[1].max(point.y());
    }
    let extent = [high[0] - low[0], high[1] - low[1]];
    let vertical = (f64::from(content.height()) - extent[1]) * f64::from(source.yalign);
    let vertical = if multiline {
        vertical.max(0.0)
    } else {
        vertical
    };
    Ok(rotation.then(VectorTransform::translation(
        (content.x() as f64
            + (f64::from(content.width()) - extent[0]) * source.horizontal_fraction()
            - low[0])
            .floor(),
        (content.y() as f64 + vertical).floor() - low[1],
    )?)?)
}

/// A rotated Label layout in its own coordinates, with the device position of its origin under
/// the rotated paint transform.
pub(crate) fn rotated_label_layout(
    source: &LabelSnapshot,
    direction: WidgetLayoutDirection,
    content: PixelRect,
    layout: ShapedTextLayout,
) -> Result<(ShapedTextLayout, PathPoint), WidgetPaintError> {
    let policy = LabelPaintSnapshot::capture(source, direction)?;
    let wrapped = PaintTextLayout::Shaped(layout);
    let width = wrapped.width();
    let multiline = wrapped.line_count() > 1;
    let transform = rotated_label_transform(&policy, content, width, wrapped.height(), multiline)?;
    let origin = PathPoint::new(0.0, 0.0)?;
    let device = transform.apply(origin)?;
    match wrapped.positioned_with_line_alignment(origin, width, policy.line_alignment()?)? {
        PaintTextLayout::Shaped(layout) => Ok((layout, device)),
        _ => unreachable!("positioning retains the shaped layout kind"),
    }
}

// Layout and input share the exact Label block/baseline/line placement used by
// painting. This consumes an already shaped layout without preparing glyph ink.
pub(crate) fn position_label_shaped_layout(
    source: &LabelSnapshot,
    direction: WidgetLayoutDirection,
    bounds: PixelRect,
    content: PixelRect,
    baseline: i32,
    layout: ShapedTextLayout,
) -> Result<ShapedTextLayout, WidgetPaintError> {
    let mut policy = LabelPaintSnapshot::capture(source, direction)?;
    policy.allocated_baseline = (baseline >= 0).then_some(f64::from(baseline));
    let wrapped = PaintTextLayout::Shaped(layout);
    let width = wrapped.width();
    let origin =
        policy.layout_origin(width, wrapped.height(), wrapped.ascent(), bounds, content)?;
    match wrapped.positioned_with_line_alignment(origin, width, policy.line_alignment()?)? {
        PaintTextLayout::Shaped(layout) => Ok(layout),
        _ => unreachable!("positioning retains the shaped layout kind"),
    }
}

#[derive(Clone, Copy)]
enum PaintTextMode<'a> {
    Scalar {
        wrap: TextWrapMode,
        line_spacing: f64,
    },
    Shaped {
        direction: TextShapeDirection,
        configuration: &'a TextShapingConfig,
        wrap: ShapedTextWrapMode,
        line_spacing: f64,
    },
}

enum PaintTextLayout {
    Scalar(TextLayout),
    Shaped(ShapedTextLayout),
    /// Entry runs from font attributes over part of the text, on one line.
    Pieces(ShapedPieceLayout),
}

impl<'a> PaintTextMode<'a> {
    fn with_configuration(self, configuration: Option<&'a TextShapingConfig>) -> Self {
        match (self, configuration) {
            (
                Self::Shaped {
                    direction,
                    wrap,
                    line_spacing,
                    ..
                },
                Some(configuration),
            ) => Self::Shaped {
                direction,
                configuration,
                wrap,
                line_spacing,
            },
            (mode, _) => mode,
        }
    }

    const PLAIN: Self = Self::Scalar {
        wrap: TextWrapMode::None,
        line_spacing: 0.0,
    };

    fn shaped(direction: TextShapeDirection, configuration: &'a TextShapingConfig) -> Self {
        Self::Shaped {
            direction,
            configuration,
            wrap: ShapedTextWrapMode::None,
            line_spacing: 0.0,
        }
    }

    fn unwrapped_policy(self) -> Self {
        match self {
            Self::Scalar { .. } => Self::PLAIN,
            Self::Shaped {
                direction,
                configuration,
                ..
            } => Self::shaped(direction, configuration),
        }
    }

    fn label_policy(self, label: &LabelPaintSnapshot) -> Self {
        match self {
            Self::Scalar { line_spacing, .. } => {
                let wrap = if !label.wrap {
                    TextWrapMode::None
                } else {
                    match label.wrap_mode {
                        LabelWrapMode::Word => TextWrapMode::Word,
                        LabelWrapMode::Character => TextWrapMode::Character,
                        LabelWrapMode::WordCharacter => TextWrapMode::WordCharacter,
                    }
                };
                Self::Scalar { wrap, line_spacing }
            }
            Self::Shaped {
                direction,
                configuration,
                line_spacing,
                ..
            } => {
                let wrap = if !label.wrap {
                    ShapedTextWrapMode::None
                } else {
                    match label.wrap_mode {
                        LabelWrapMode::Word => ShapedTextWrapMode::Word,
                        LabelWrapMode::Character => ShapedTextWrapMode::Cluster,
                        LabelWrapMode::WordCharacter => ShapedTextWrapMode::WordCluster,
                    }
                };
                Self::Shaped {
                    direction,
                    configuration,
                    wrap,
                    line_spacing,
                }
            }
        }
    }

    fn layout(
        self,
        font: Arc<Font>,
        text: &str,
        origin: PathPoint,
        width: f64,
        style: WidgetPaintStyle,
        alignment: TextLineAlignment,
        ellipsis: Option<TextEllipsisOptions>,
        retain_ellipsis_marker: bool,
        clip_overflow: bool,
        tabs: Option<&crate::text_attributes::TextTabArray>,
    ) -> Result<PaintTextLayout, WidgetPaintError> {
        match self {
            Self::Scalar { wrap, line_spacing } => {
                let options = TextLayoutOptions {
                    origin,
                    width,
                    font_size: style.font_size,
                    missing_glyphs: style.missing_glyphs,
                    kerning: style.kerning,
                    wrap,
                    alignment,
                    line_spacing,
                };
                let layout = match ellipsis {
                    Some(ellipsis) if retain_ellipsis_marker => {
                        TextLayout::from_text_ellipsized_clipped(font, text, options, ellipsis)
                    }
                    Some(ellipsis) => {
                        TextLayout::from_text_ellipsized(font, text, options, ellipsis)
                    }
                    None if clip_overflow => TextLayout::from_text_clipped(font, text, options),
                    None => TextLayout::from_text(font, text, options),
                };
                Ok(PaintTextLayout::Scalar(layout?))
            }
            Self::Shaped {
                direction,
                configuration,
                wrap,
                line_spacing,
            } => {
                let options = ShapedTextLayoutOptions {
                    origin,
                    width,
                    font_size: style.font_size,
                    direction,
                    missing_glyphs: style.missing_glyphs,
                    wrap,
                    alignment,
                    line_spacing,
                };
                let layout = if clip_overflow && text.contains('\t') {
                    if ellipsis.is_some_and(|value| value.mode != TextEllipsizeMode::None) {
                        return Err(WidgetPaintError::EntryTabStops);
                    }
                    ShapedTextLayout::from_text_tabbed_clipped(
                        font,
                        text,
                        options,
                        configuration,
                        tabs,
                    )
                } else {
                    match ellipsis {
                        Some(ellipsis) if retain_ellipsis_marker => {
                            ShapedTextLayout::from_text_ellipsized_clipped(
                                font,
                                text,
                                options,
                                configuration,
                                ellipsis,
                            )
                        }
                        Some(ellipsis) => ShapedTextLayout::from_text_ellipsized(
                            font,
                            text,
                            options,
                            configuration,
                            ellipsis,
                        ),
                        None if clip_overflow => {
                            ShapedTextLayout::from_text_clipped(font, text, options, configuration)
                        }
                        None => ShapedTextLayout::from_text(font, text, options, configuration),
                    }
                };
                Ok(PaintTextLayout::Shaped(layout?))
            }
        }
    }
}

// Scalar and shaped layouts expose the same positioned-line API; dispatch one body over either
// and a separate body over the Entry pieces.
macro_rules! each_layout {
    ($value:expr, $layout:ident => $body:expr, $pieces:ident => $other:expr) => {
        match $value {
            PaintTextLayout::Scalar($layout) => $body,
            PaintTextLayout::Shaped($layout) => $body,
            PaintTextLayout::Pieces($pieces) => $other,
        }
    };
}

impl PaintTextLayout {
    fn text(&self) -> &str {
        each_layout!(self, layout => layout.text(), pieces => pieces.text())
    }

    fn vector_fills_with_foregrounds(
        &self,
        flatten: FlattenOptions,
        default: ProfiledColor,
        spans: &[TextPaintSpan],
    ) -> Result<Vec<VectorFill>, WidgetPaintError> {
        let mut fills = Vec::new();
        let mut colored = |offset: usize, line: &crate::text_layout::ShapedTextLayoutLine| {
            let colors = (0..line.run().glyphs().len())
                .map(|index| {
                    let source = line
                        .glyph_source_range(index)
                        .ok_or(WidgetPaintError::LabelAttributeSource)?;
                    label_foreground_color(
                        spans,
                        default,
                        offset + source.start..offset + source.end,
                    )
                })
                .collect::<Result<Vec<_>, _>>()?;
            fills.extend(line.run().vector_fills_with_colors(flatten, &colors)?);
            Ok::<_, WidgetPaintError>(())
        };
        match self {
            Self::Scalar(layout) => {
                for line in layout.lines() {
                    let colors = (0..line.run().glyphs().len())
                        .map(|index| {
                            let source = line
                                .glyph_source_range(index)
                                .ok_or(WidgetPaintError::LabelAttributeSource)?;
                            label_foreground_color(spans, default, source)
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    fills.extend(line.run().vector_fills_with_colors(flatten, &colors)?);
                }
            }
            Self::Shaped(layout) => {
                for line in layout.lines() {
                    colored(0, line)?;
                }
            }
            Self::Pieces(pieces) => {
                for piece in pieces.pieces() {
                    for line in piece.layout().lines() {
                        colored(piece.bytes().start, line)?;
                    }
                }
            }
        }
        Ok(fills)
    }

    fn ascent(&self) -> f64 {
        each_layout!(
            self,
            layout => layout.line_metrics().ascent,
            pieces => pieces.line_metrics().ascent
        )
    }

    fn mnemonic_underlines(
        &self,
        positions: &[usize],
        source: TextUnderlineSource,
        clip: VectorClipRect,
        flatten: FlattenOptions,
        color: ProfiledColor,
    ) -> Result<TextUnderlinePaint, WidgetPaintError> {
        Ok(each_layout!(
            self,
            layout => layout.mnemonic_underlines(positions, source, clip, flatten, color),
            _pieces => return Err(WidgetPaintError::EntryTextAttributes)
        )?)
    }

    fn mnemonic_underlines_styled(
        &self,
        positions: &[usize],
        source: TextUnderlineSource,
        styles: &[TextUnderlineSpan],
        clip: VectorClipRect,
        flatten: FlattenOptions,
        color: ProfiledColor,
    ) -> Result<TextUnderlinePaint, WidgetPaintError> {
        Ok(each_layout!(
            self,
            layout =>
                layout.mnemonic_underlines_styled(positions, source, styles, clip, flatten, color),
            _pieces => return Err(WidgetPaintError::EntryTextAttributes)
        )?)
    }

    fn line_count(&self) -> usize {
        each_layout!(self, layout => layout.lines().len(), _pieces => 1)
    }

    fn width(&self) -> f64 {
        match self {
            Self::Scalar(layout) => layout
                .lines()
                .iter()
                .map(|line| line.run().advance())
                .fold(0.0, f64::max),
            Self::Shaped(layout) => layout
                .lines()
                .iter()
                .map(|line| line.width())
                .fold(0.0, f64::max),
            Self::Pieces(pieces) => pieces.width(),
        }
    }

    fn height(&self) -> f64 {
        each_layout!(self, layout => layout.height(), pieces => pieces.height())
    }

    fn origin(&self) -> PathPoint {
        each_layout!(self, layout => layout.options().origin, pieces => pieces.origin())
    }

    fn positioned(self, origin: PathPoint) -> Result<Self, WidgetPaintError> {
        Ok(match self {
            Self::Scalar(layout) => Self::Scalar(layout.positioned(origin)?),
            Self::Shaped(layout) => Self::Shaped(layout.positioned(origin)?),
            Self::Pieces(pieces) => Self::Pieces(pieces.positioned(origin)?),
        })
    }

    fn positioned_with_line_alignment(
        self,
        origin: PathPoint,
        width: f64,
        alignment: TextLineAlignment,
    ) -> Result<Self, WidgetPaintError> {
        Ok(match self {
            Self::Scalar(layout) => {
                Self::Scalar(layout.positioned_with_line_alignment(origin, width, alignment)?)
            }
            Self::Shaped(layout) => {
                Self::Shaped(layout.positioned_with_line_alignment(origin, width, alignment)?)
            }
            Self::Pieces(_) => return Err(WidgetPaintError::EntryTextAttributes),
        })
    }

    fn vector_fills(
        &self,
        flatten: FlattenOptions,
        color: ProfiledColor,
    ) -> Result<Vec<VectorFill>, WidgetPaintError> {
        Ok(each_layout!(
            self,
            layout => layout.vector_fills(flatten, color),
            pieces => pieces.vector_fills(flatten, color)
        )?)
    }

    fn cursor_positions(
        &self,
        byte: usize,
    ) -> Result<crate::text_layout::TextLineCursorGeometry, WidgetPaintError> {
        Ok(each_layout!(
            self,
            layout => layout.line_cursor_positions(0, byte),
            pieces => pieces.line_cursor_positions(byte)
        )?)
    }
}

// Pango draws decorations per run: each Entry piece underlines and strikes its own scalars with
// its own font metrics, with the paint spans' styles and colors rebased to the piece.
fn entry_piece_decorations(
    pieces: &ShapedPieceLayout,
    spans: &[TextPaintSpan],
    underline: Option<crate::text_attributes::TextUnderline>,
    strikethrough: Option<bool>,
    clip: VectorClipRect,
    flatten: FlattenOptions,
    foreground: ProfiledColor,
) -> Result<Vec<TextUnderlinePaint>, WidgetPaintError> {
    let text = pieces.text();
    let underlined = match underline {
        Some(default) => text_underline_positions(spans, text, default)?,
        None => Vec::new(),
    };
    let struck = match strikethrough {
        Some(default) => label_strikethrough_positions(spans, text, default)?,
        None => Vec::new(),
    };
    let mut painted = Vec::new();
    let mut first_scalar = 0;
    for piece in pieces.pieces() {
        let bytes = piece.bytes();
        let scalars = first_scalar..first_scalar + text[bytes.clone()].chars().count();
        first_scalar = scalars.end;
        let local = |positions: &[usize]| -> Vec<usize> {
            positions
                .iter()
                .filter(|position| scalars.contains(position))
                .map(|position| position - scalars.start)
                .collect()
        };
        let rebased = |styles: Vec<TextUnderlineSpan>| -> Vec<TextUnderlineSpan> {
            styles
                .into_iter()
                .filter_map(|style| {
                    let start = style.bytes.start.max(bytes.start);
                    let end = style.bytes.end.min(bytes.end);
                    (start < end).then(|| TextUnderlineSpan {
                        bytes: start - bytes.start..end - bytes.start,
                        ..style
                    })
                })
                .collect()
        };
        let layout = piece.layout();
        let font_size = layout.options().font_size;
        if font_size <= 0.0 {
            continue;
        }
        let positions = local(&underlined);
        if let Some(default) = underline.filter(|_| !positions.is_empty()) {
            let source = label_underline_source(default, TextUnderlineSource::Font);
            let styles = rebased(underline_spans(spans, source, foreground));
            painted.push(layout.mnemonic_underlines_styled(
                &positions, source, &styles, clip, flatten, foreground,
            )?);
        }
        let positions = local(&struck);
        if !positions.is_empty() {
            let line = layout
                .lines()
                .first()
                .ok_or(WidgetPaintError::LabelAttributeSource)?;
            let metrics = strikethrough_metrics(line.run().font(), font_size)?;
            let source = TextUnderlineSource::Explicit(metrics);
            let styles = spans
                .iter()
                .map(|span| TextUnderlineSpan {
                    bytes: span.bytes.clone(),
                    source,
                    color: span.color.unwrap_or(foreground),
                })
                .collect();
            painted.push(layout.mnemonic_underlines_styled(
                &positions,
                source,
                &rebased(styles),
                clip,
                flatten,
                foreground,
            )?);
        }
    }
    Ok(painted)
}

fn underline_spans(
    spans: &[TextPaintSpan],
    source: TextUnderlineSource,
    foreground: ProfiledColor,
) -> Vec<TextUnderlineSpan> {
    spans
        .iter()
        .map(|span| TextUnderlineSpan {
            bytes: span.bytes.clone(),
            source: span
                .underline
                .map_or(source, |style| label_underline_source(style, source)),
            color: span.color.unwrap_or(foreground),
        })
        .collect()
}

// Resolve underline policy before geometry so shared LOW fills never need a
// later per-mark recolor, which would overwrite colors or repeat alpha blending.
fn label_underline_paint(
    layout: &PaintTextLayout,
    label: Option<&LabelPaintSnapshot>,
    positions: &[usize],
    source: TextUnderlineSource,
    clip: VectorClipRect,
    flatten: FlattenOptions,
    foreground: ProfiledColor,
) -> Result<TextUnderlinePaint, WidgetPaintError> {
    let source = label
        .and_then(|label| label.underline_style)
        .map_or(source, |style| label_underline_source(style, source));
    let spans = label.map_or(&[][..], |label| label.paint_spans.as_ref());
    let styles = underline_spans(spans, source, foreground);
    layout.mnemonic_underlines_styled(positions, source, &styles, clip, flatten, foreground)
}

fn label_underline_source(
    style: crate::text_attributes::TextUnderline,
    inherited: TextUnderlineSource,
) -> TextUnderlineSource {
    use crate::text_attributes::TextUnderline;
    match style {
        TextUnderline::Low => TextUnderlineSource::FontLow,
        TextUnderline::Single => TextUnderlineSource::Font,
        TextUnderline::SingleLine => TextUnderlineSource::FontLine,
        TextUnderline::Double => TextUnderlineSource::FontDouble,
        TextUnderline::DoubleLine => TextUnderlineSource::FontDoubleLine,
        TextUnderline::Error => TextUnderlineSource::FontError,
        TextUnderline::ErrorLine => TextUnderlineSource::FontErrorLine,
        _ => inherited,
    }
}

fn label_decoration_paint(
    layout: &PaintTextLayout,
    label: Option<&LabelPaintSnapshot>,
    positions: &[usize],
    source: TextUnderlineSource,
    clip: VectorClipRect,
    flatten: FlattenOptions,
    foreground: ProfiledColor,
) -> Result<TextUnderlinePaint, WidgetPaintError> {
    let mut painted = layout.mnemonic_underlines(positions, source, clip, flatten, foreground)?;
    if let Some(label) = label.filter(|label| !label.paint_spans.is_empty()) {
        for mark in painted
            .report
            .marks
            .iter()
            .filter(|mark| mark.kind == TextUnderlineMarkKind::Rendered)
        {
            let color = label_foreground_color(
                &label.paint_spans,
                foreground,
                mark.source_cluster
                    .clone()
                    .ok_or(WidgetPaintError::LabelAttributeSource)?,
            )?;
            for fill in painted
                .fills
                .get_mut(mark.fills.clone())
                .ok_or(WidgetPaintError::LabelAttributeSource)?
            {
                fill.color = color;
            }
        }
    }
    Ok(painted)
}

fn label_foreground_color(
    spans: &[TextPaintSpan],
    default: ProfiledColor,
    source: Range<usize>,
) -> Result<ProfiledColor, WidgetPaintError> {
    Ok(label_paint_span(spans, source)?.color.unwrap_or(default))
}

fn label_paint_span(
    spans: &[TextPaintSpan],
    source: Range<usize>,
) -> Result<&TextPaintSpan, WidgetPaintError> {
    let index = spans.partition_point(|span| span.bytes.end <= source.start);
    let span = spans
        .get(index)
        .filter(|span| span.bytes.start <= source.start)
        .ok_or(WidgetPaintError::LabelAttributeSource)?;
    if source.end > span.bytes.end {
        return Err(WidgetPaintError::LabelAttributeCluster { source });
    }
    Ok(span)
}

fn label_underline_pattern(
    spans: &[TextPaintSpan],
    text: &str,
    original: &LabelPaintSnapshot,
    mnemonic: WidgetMnemonicPolicy,
) -> Result<String, WidgetPaintError> {
    let mut pattern = vec![b' '; text.chars().count()];
    if let Some(original) = original.pattern.as_deref() {
        for (destination, source) in pattern.iter_mut().zip(original.as_bytes()) {
            if *source == b'_' {
                *destination = b'_';
            }
        }
    } else if matches!(mnemonic, WidgetMnemonicPolicy::Visible(_)) {
        for &scalar in &original.underline_positions {
            *pattern.get_mut(scalar).ok_or(WidgetPaintError::TextLayout(
                TextLayoutError::InvalidUnderlineMark {
                    scalar_index: scalar,
                },
            ))? = b'_';
        }
    }
    for (scalar, (byte, character)) in text.char_indices().enumerate() {
        let span = label_paint_span(spans, byte..byte + character.len_utf8())?;
        if let Some(underline) = span.underline {
            let none = underline == crate::text_attributes::TextUnderline::None;
            pattern[scalar] = if none { b' ' } else { b'_' };
        }
    }
    String::from_utf8(pattern).map_err(|_| WidgetPaintError::LabelAttributeSource)
}

// Scalar indices whose covering paint span, or the uniform policy without spans, is decorated.
fn decorated_positions(
    spans: &[TextPaintSpan],
    text: &str,
    enabled: impl Fn(Option<&TextPaintSpan>) -> bool,
) -> Result<Vec<usize>, WidgetPaintError> {
    let mut positions = Vec::new();
    for (scalar, (byte, character)) in text.char_indices().enumerate() {
        let span = if spans.is_empty() {
            None
        } else {
            Some(label_paint_span(spans, byte..byte + character.len_utf8())?)
        };
        if enabled(span) {
            positions.push(scalar);
        }
    }
    Ok(positions)
}

fn text_underline_positions(
    spans: &[TextPaintSpan],
    text: &str,
    default: crate::text_attributes::TextUnderline,
) -> Result<Vec<usize>, WidgetPaintError> {
    decorated_positions(spans, text, |span| {
        span.and_then(|span| span.underline).unwrap_or(default)
            != crate::text_attributes::TextUnderline::None
    })
}

fn label_strikethrough_positions(
    spans: &[TextPaintSpan],
    text: &str,
    uniform: bool,
) -> Result<Vec<usize>, WidgetPaintError> {
    decorated_positions(spans, text, |span| {
        span.and_then(|span| span.strikethrough).unwrap_or(uniform)
    })
}

fn strikethrough_metrics(
    font: &Font,
    font_size: f64,
) -> Result<crate::text_layout::TextUnderlineMetrics, WidgetPaintError> {
    let metrics = font
        .strikethrough_metrics()
        .map_err(|error| WidgetPaintError::Text(TextRunError::Font(error)))?
        .ok_or(WidgetPaintError::LabelStrikethroughMetricsUnavailable)?;
    let scale = font_size / f64::from(font.units_per_em());
    Ok(crate::text_layout::TextUnderlineMetrics::new(
        -f64::from(metrics.position) * scale,
        f64::from(metrics.thickness) * scale,
    )?)
}

/// Historical selection background; ordinary painting is unchanged; caret and bidi itemization stay
/// separate. Foreground partitions ink into disjoint clips and needs per-sample LinearSamples.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum WidgetLabelSelectionPolicy {
    #[default]
    Hidden,
    Background(ProfiledColor),
    BackgroundAndForeground {
        background: ProfiledColor,
        foreground: ProfiledColor,
    },
}

/// Shared explicit color policy; the Label spelling remains source-compatible.
pub type WidgetTextSelectionPolicy = WidgetLabelSelectionPolicy;

struct TextSelectionSource {
    selection: LabelSelection,
    enabled: bool,
    direction: WidgetLayoutDirection,
    ellipsize: TextEllipsizeMode,
}

// Shared scene preparation API. Each owner supplies requires_linear_samples and prepare_target;
// required LinearSamples refuse other explicit compositing, and are selected by default.
macro_rules! scene_methods {
    () => {
        pub fn validate_compositing(
            &self,
            compositing: VectorCompositing,
        ) -> Result<(), WidgetPaintError> {
            if self.requires_linear_samples() && compositing != VectorCompositing::LinearSamples {
                return Err(WidgetPaintError::LinearSamplesRequired);
            }
            Ok(())
        }

        pub fn prepare_scene_with_compositing(
            &self,
            dimensions: PixelDimensions,
            background: ProfiledColor,
            scale: ScaleFactor,
            output_profile: RgbProfile,
            coverage: VectorCoverage,
            compositing: VectorCompositing,
        ) -> Result<LogicalVectorScene, WidgetPaintError> {
            self.validate_compositing(compositing)?;
            self.prepare_scene(dimensions, background, scale, output_profile, coverage)
                .map(|scene| scene.with_compositing(compositing))
        }

        /// Reuse shared rational scale, color conversion and vector preparation; no rasterizer,
        /// font discovery, system display access or scene submission occurs.
        pub fn prepare_scene(
            &self,
            dimensions: PixelDimensions,
            background: ProfiledColor,
            scale: ScaleFactor,
            output_profile: RgbProfile,
            coverage: VectorCoverage,
        ) -> Result<LogicalVectorScene, WidgetPaintError> {
            let target = SceneTarget {
                dimensions,
                background,
                scale,
                output_profile,
                coverage,
            };
            self.prepare_target(target, None)
        }

        /// Apply one caller logical clip to every ordered fill, per shared CPU/GPU coverage
        /// sample. Winding geometry is not trimmed.
        pub fn prepare_scene_clipped(
            &self,
            dimensions: PixelDimensions,
            background: ProfiledColor,
            scale: ScaleFactor,
            output_profile: RgbProfile,
            coverage: VectorCoverage,
            clip: VectorClipRect,
        ) -> Result<LogicalVectorScene, WidgetPaintError> {
            let target = SceneTarget {
                dimensions,
                background,
                scale,
                output_profile,
                coverage,
            };
            self.prepare_target(target, Some(clip))
        }
    };
}

/// Prepared owned logical primitives immune to later UI mutation; workers keep owned text and Arc
/// handles. Intrinsic clips, when present, align one-to-one with fills.
pub struct WidgetPaint {
    snapshot: WidgetPaintSnapshot,
    fills: Vec<VectorFill>,
    clips: Option<Vec<Option<VectorClipRect>>>,
    text_layout: Option<PaintTextLayout>,
    text_content: Option<PixelRect>,
    text_fill_start: usize,
    entry_progress_fill: Option<usize>,
    selection_painted: bool,
    /// Raster runs and selection fragments need per-sample LinearSamples compositing.
    linear_samples: bool,
    /// First pre-selection fill of the mnemonic underlines and their mark report.
    mnemonic_report: Option<Arc<(usize, crate::text_layout::TextUnderlineReport)>>,
    selection_history: Option<Arc<WidgetSelectionPaintHistory>>,
}

/// How a selection paint treated one original text fill.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WidgetSelectionFragmentPolicy {
    /// Background-only selection: the fill moved unchanged.
    Unchanged,
    /// A foreground piece inside the selected regions, recolored.
    Selected,
    /// A foreground piece outside them, keeping its original color.
    Unselected,
}

/// One final fill produced from one original text fill; pieces share the original path.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WidgetSelectionFragment {
    pub original_fill: usize,
    pub fill: usize,
    pub policy: WidgetSelectionFragmentPolicy,
}

/// Owned record of the one selection paint: the selected display bytes, the final indices of
/// the region background fills and every text fill fragment. Fills before the text keep theirs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WidgetSelectionPaintHistory {
    pub display_bytes: Range<usize>,
    pub background_fills: Range<usize>,
    pub text_fill_start: usize,
    pub fragments: Vec<WidgetSelectionFragment>,
}

impl WidgetSelectionPaintHistory {
    /// Final fill indices produced from one original fill index.
    pub fn final_fills(&self, original: usize) -> Vec<usize> {
        if original < self.text_fill_start {
            return vec![original];
        }
        self.fragments
            .iter()
            .filter(|fragment| fragment.original_fill == original)
            .map(|fragment| fragment.fill)
            .collect()
    }
}

/// One painted mnemonic mark: its pre-selection report and original fill indices, plus the final
/// fills after any selection partition. Duplicate marks share their underline fills.
#[derive(Clone, Debug, PartialEq)]
pub struct WidgetMnemonicMarkHistory {
    pub mark: crate::text_layout::TextUnderlineMark,
    pub original_fills: Range<usize>,
    pub final_fills: Vec<usize>,
}

impl WidgetPaint {
    fn new(
        snapshot: WidgetPaintSnapshot,
        fills: Vec<VectorFill>,
        mut clips: Option<Vec<Option<VectorClipRect>>>,
    ) -> Self {
        if let Some(clips) = &mut clips {
            clips.resize(fills.len(), None);
        }
        Self {
            snapshot,
            fills,
            clips,
            text_layout: None,
            text_content: None,
            text_fill_start: 0,
            entry_progress_fill: None,
            selection_painted: false,
            linear_samples: false,
            mnemonic_report: None,
            selection_history: None,
        }
    }

    /// The applied selection paint, if any selection was painted.
    pub fn selection_history(&self) -> Option<&WidgetSelectionPaintHistory> {
        self.selection_history.as_deref()
    }

    /// Mnemonic mark histories of a Label or Button caption paint; empty without marks.
    pub fn mnemonic_history(&self) -> Vec<WidgetMnemonicMarkHistory> {
        let Some(report) = self.mnemonic_report.as_deref() else {
            return Vec::new();
        };
        let (offset, report) = report;
        report
            .marks
            .iter()
            .map(|mark| {
                let original_fills = offset + mark.fills.start..offset + mark.fills.end;
                let final_fills = match self.selection_history.as_deref() {
                    Some(history) => original_fills
                        .clone()
                        .flat_map(|index| history.final_fills(index))
                        .collect(),
                    None => original_fills.clone().collect(),
                };
                WidgetMnemonicMarkHistory {
                    mark: mark.clone(),
                    original_fills,
                    final_fills,
                }
            })
            .collect()
    }

    fn clip(&self, index: usize) -> Option<VectorClipRect> {
        self.clips.as_ref().and_then(|clips| clips[index])
    }

    fn clipped_paints(&self) -> Vec<VectorClippedPaintFill> {
        self.fills
            .iter()
            .enumerate()
            .map(|(index, fill)| VectorClippedPaintFill {
                fill: VectorPaintFill::from(fill.clone()),
                clip: self.clip(index),
            })
            .collect()
    }

    /// Insert CSS image layers, clipped to their areas, after the main box fill (Button/Entry
    /// kinds) and a styled Entry progress fill; the result keeps an original fill index map.
    pub fn with_background_image(
        self,
        style: Option<&crate::css::CssComputedStyle>,
    ) -> Result<WidgetBackgroundPaint, WidgetPaintError> {
        self.try_with_background_image(style)
            .map_err(|refusal| refusal.error)
    }

    /// with_background_image that hands the unchanged paint back with a refusal.
    pub fn try_with_background_image(
        self,
        style: Option<&crate::css::CssComputedStyle>,
    ) -> Result<WidgetBackgroundPaint, WidgetBackgroundRefusal> {
        match self.background_parts(style) {
            Ok((paints, original_fill_indices, image_fill)) => Ok(WidgetBackgroundPaint {
                image: style.and_then(|style| style.background_image.clone()),
                source: self,
                paints,
                original_fill_indices,
                image_fill,
            }),
            Err(error) => Err(WidgetBackgroundRefusal { error, paint: self }),
        }
    }

    #[allow(clippy::type_complexity)]
    fn background_parts(
        &self,
        style: Option<&crate::css::CssComputedStyle>,
    ) -> Result<(Vec<VectorClippedPaintFill>, Vec<usize>, Option<usize>), WidgetPaintError> {
        let style = style.filter(|style| style.background_image.is_some());
        if style.is_some()
            && !matches!(
                self.snapshot.kind,
                WidgetPaintKind::Button
                    | WidgetPaintKind::ToggleButton
                    | WidgetPaintKind::Entry
                    | WidgetPaintKind::SpinButton
            )
        {
            return Err(WidgetPaintError::BackgroundImageUnsupported);
        }
        let mut images = Vec::new();
        if let Some(style) =
            style.filter(|_| self.snapshot.visible && !self.snapshot.bounds.is_empty())
        {
            for ink in style.background_image_layers(logical_rect(self.snapshot.bounds))? {
                images.push((0, ink));
            }
        }
        if let (Some(index), Some(progress)) =
            (self.entry_progress_fill, &self.snapshot.entry_progress)
        {
            if let Some(chrome) = progress
                .chrome
                .as_ref()
                .filter(|chrome| chrome.background_image.is_some())
            {
                let bounds = progress
                    .geometry
                    .progress()
                    .ok_or(WidgetPaintError::EntryProgressGeometryRequired)?;
                let bounds = logical_rect(chrome.margin.inner_box(bounds)?);
                for ink in chrome.background_image_layers(bounds)? {
                    images.push((index, ink));
                }
            }
        }
        let mut paints = Vec::new();
        let mut original_fill_indices = Vec::new();
        let mut image_fill = None;
        for (index, fill) in self.fills.iter().enumerate() {
            let clip = self.clip(index);
            original_fill_indices.push(paints.len());
            paints.push(VectorClippedPaintFill {
                fill: VectorPaintFill::from(fill.clone()),
                clip,
            });
            for (_, ink) in images.iter().filter(|(source, _)| *source == index) {
                if index == 0 && image_fill.is_none() {
                    image_fill = Some(paints.len());
                }
                let area = crate::css_image::css_ink_clip(ink)?;
                let fill = VectorPaintFill {
                    path: Arc::clone(&fill.path),
                    rule: fill.rule,
                    paint: ink.paint.clone(),
                };
                paints.push(VectorClippedPaintFill {
                    fill,
                    clip: Some(clip.map_or(area, |clip| clip.intersection(area))),
                });
            }
        }
        if images.iter().any(|(index, _)| *index >= self.fills.len()) {
            return Err(WidgetPaintError::BackgroundImageUnsupported);
        }
        Ok((paints, original_fill_indices, image_fill))
    }

    // Build untrimmed decoration geometry before scroll translation; its clip is the fixed Entry
    // text viewport. The same selection partition can replace foreground without drawing it twice.
    fn append_entry_decorations(
        &mut self,
        font: &Font,
        font_size: f64,
        spans: &[TextPaintSpan],
        underline: Option<crate::text_attributes::TextUnderline>,
        strikethrough: Option<bool>,
        flatten: FlattenOptions,
        foreground: ProfiledColor,
    ) -> Result<(), WidgetPaintError> {
        if underline.is_none() && strikethrough.is_none() {
            return Ok(());
        }
        let Some(layout) = self.text_layout.as_ref() else {
            return Ok(());
        };
        let content = VectorClipRect::from_rect(
            self.text_content
                .ok_or(WidgetPaintError::EntrySelectionSource)?,
        )?;
        let limit = crate::vector_render::MAX_VECTOR_GPU_COORDINATE;
        let geometry_clip = VectorClipRect::new(-limit, -limit, limit, limit)?;
        let mut decorations = Vec::new();
        if let PaintTextLayout::Pieces(pieces) = layout {
            let decorations = entry_piece_decorations(
                pieces,
                spans,
                underline,
                strikethrough,
                geometry_clip,
                flatten,
                foreground,
            )?;
            for decoration in decorations {
                push_clipped(&mut self.fills, &mut self.clips, decoration.fills, content);
            }
            return Ok(());
        }
        if let Some(default) = underline.filter(|_| font_size > 0.0) {
            let positions = text_underline_positions(spans, layout.text(), default)?;
            if !positions.is_empty() {
                let source = label_underline_source(default, TextUnderlineSource::Font);
                let styles = underline_spans(spans, source, foreground);
                decorations.push(layout.mnemonic_underlines_styled(
                    &positions,
                    source,
                    &styles,
                    geometry_clip,
                    flatten,
                    foreground,
                )?);
            }
        }
        if let Some(default) = strikethrough {
            let positions = label_strikethrough_positions(spans, layout.text(), default)?;
            if !positions.is_empty() && font_size > 0.0 {
                let source = TextUnderlineSource::Explicit(strikethrough_metrics(font, font_size)?);
                let styles: Vec<_> = spans
                    .iter()
                    .map(|span| TextUnderlineSpan {
                        bytes: span.bytes.clone(),
                        source,
                        color: span.color.unwrap_or(foreground),
                    })
                    .collect();
                decorations.push(layout.mnemonic_underlines_styled(
                    &positions,
                    source,
                    &styles,
                    geometry_clip,
                    flatten,
                    foreground,
                )?);
            }
        }
        for decoration in decorations {
            push_clipped(&mut self.fills, &mut self.clips, decoration.fills, content);
        }
        Ok(())
    }

    // Apply before selection/background-image composition: only glyph fills and layout move.
    // No reshaping; the caller qualifies a live offset.
    pub fn with_entry_scroll_offset(mut self, offset: i32) -> Result<Self, WidgetPaintError> {
        let policy = self
            .snapshot
            .entry
            .as_mut()
            .ok_or(WidgetPaintError::ExpectedEntry)?;
        if self.selection_painted {
            return Err(WidgetPaintError::EntryScrollAfterSelection);
        }
        policy.scroll_offset = offset;
        if policy.kind == EntryDisplayKind::Placeholder {
            return Ok(self);
        }
        let Some(layout) = self.text_layout.take() else {
            return Ok(self);
        };
        let content = self
            .text_content
            .ok_or(WidgetPaintError::EntrySelectionSource)?;
        if layout.line_count() != 1 {
            return Err(WidgetPaintError::EntrySelectionSource);
        }
        let previous = layout.origin();
        let origin = PathPoint::new(content.x() as f64 - f64::from(offset), previous.y())?;
        let dx = origin.x() - previous.x();
        if dx == 0.0 {
            self.text_layout = Some(layout);
            return Ok(self);
        }
        let transform = VectorTransform::translation(dx, 0.0)?;
        for fill in &mut self.fills[self.text_fill_start..] {
            *fill = fill.transformed(transform)?;
        }
        self.text_layout = Some(layout.positioned(origin)?);
        Ok(self)
    }

    pub fn entry_cursor_geometry(
        &self,
    ) -> Result<Option<crate::text_layout::TextLineCursorGeometry>, WidgetPaintError> {
        let policy = self
            .snapshot
            .entry
            .as_ref()
            .ok_or(WidgetPaintError::ExpectedEntry)?;
        let Some(layout) = self.text_layout.as_ref() else {
            return Ok(None);
        };
        if policy.kind == EntryDisplayKind::Placeholder {
            return Ok(None);
        }
        if layout.line_count() != 1 {
            return Err(WidgetPaintError::EntrySingleParagraphUnsupported);
        }
        Ok(Some(layout.cursor_positions(policy.standard_cursor_byte)?))
    }

    // Source-qualified logical glyph positions supply scroll metrics; hint text has no editable
    // line width. No native resources, callbacks or new shaping; mixed bidi stays external.
    pub fn entry_scroll_geometry(
        &self,
    ) -> Result<crate::entry::EntryScrollGeometry, WidgetPaintError> {
        let policy = self
            .snapshot
            .entry
            .as_ref()
            .ok_or(WidgetPaintError::ExpectedEntry)?;
        let viewport_width = self
            .text_content
            .ok_or(WidgetPaintError::EntrySelectionSource)?
            .width();
        let viewport_width = i32::try_from(viewport_width)
            .map_err(|_| WidgetPaintError::Entry(EntryError::InvalidDisplayMetrics))?;
        let mut geometry = crate::entry::EntryScrollGeometry {
            text_width: 0,
            viewport_width,
            strong_cursor_x: 0,
            weak_cursor_x: 0,
            dragged_selection_bound_x: None,
        };
        if policy.kind == EntryDisplayKind::Placeholder || self.snapshot.text.is_empty() {
            return Ok(geometry);
        }
        let layout = self
            .text_layout
            .as_ref()
            .ok_or(WidgetPaintError::EntrySelectionSource)?;
        if layout.line_count() != 1 {
            return Err(WidgetPaintError::EntrySingleParagraphUnsupported);
        }
        let cursor = layout
            .cursor_positions(policy.standard_cursor_byte)?
            .scroll_pixels()?;
        geometry.text_width = cursor.line_width;
        geometry.strong_cursor_x = cursor.strong_x;
        geometry.weak_cursor_x = cursor.weak_x;
        Ok(geometry)
    }

    /// Apply once to a prepared Label; ellipsis, scalar RTL and partial clusters refuse if visible.
    /// Foreground selection replaces each glyph with disjoint clipped copies.
    pub fn with_label_selection(
        self,
        policy: WidgetLabelSelectionPolicy,
        flatten: FlattenOptions,
    ) -> Result<Self, WidgetPaintError> {
        let label = self
            .snapshot
            .label
            .as_deref()
            .ok_or(WidgetPaintError::ExpectedLabel)?;
        let source = TextSelectionSource {
            selection: label.selection,
            enabled: label.selectable,
            direction: label.direction,
            ellipsize: label.ellipsize,
        };
        self.with_text_selection(policy, flatten, source)
    }

    /// Apply once to an Entry/Spin paint: selection backgrounds precede only text paths.
    /// Adapts gtkentry.c gtk_entry_draw_text (GTK 3.24.52) with caller-shaped clusters.
    pub fn with_entry_selection(
        self,
        policy: WidgetTextSelectionPolicy,
        flatten: FlattenOptions,
    ) -> Result<Self, WidgetPaintError> {
        let entry = self.snapshot.entry.ok_or(WidgetPaintError::ExpectedEntry)?;
        if entry.selection_anchor > entry.character_count || entry.cursor > entry.character_count {
            return Err(WidgetPaintError::EntrySelectionSource);
        }
        let source = TextSelectionSource {
            selection: LabelSelection {
                anchor: entry.selection_anchor,
                cursor: entry.cursor,
            },
            enabled: entry.kind != EntryDisplayKind::Placeholder,
            direction: entry.direction,
            ellipsize: TextEllipsizeMode::None,
        };
        self.with_text_selection(policy, flatten, source)
    }

    fn with_text_selection(
        mut self,
        policy: WidgetTextSelectionPolicy,
        flatten: FlattenOptions,
        source: TextSelectionSource,
    ) -> Result<Self, WidgetPaintError> {
        if self.selection_painted {
            return Err(WidgetPaintError::LabelSelectionAlreadyPainted);
        }
        self.selection_painted = true;
        let (background, foreground) = match policy {
            WidgetLabelSelectionPolicy::Hidden => return Ok(self),
            WidgetLabelSelectionPolicy::Background(color) => (color, None),
            WidgetLabelSelectionPolicy::BackgroundAndForeground {
                background,
                foreground,
            } => (background, Some(foreground)),
        };
        if !source.enabled
            || source.selection.is_empty()
            || !self.snapshot.visible
            || self.snapshot.bounds.is_empty()
        {
            return Ok(self);
        }
        if source.ellipsize != TextEllipsizeMode::None {
            return Err(WidgetPaintError::LabelSelectionEllipsisUnsupported);
        }
        let layout = self
            .text_layout
            .as_ref()
            .ok_or(WidgetPaintError::LabelSelectionSource)?;
        flatten.validate()?;
        let bytes = selection_bytes(layout.text(), source.selection)?;
        let clip = VectorClipRect::from_rect(
            self.text_content
                .ok_or(WidgetPaintError::LabelSelectionSource)?,
        )?;
        let mut spans = SelectionSpans {
            clip,
            spans: Vec::new(),
        };
        match layout {
            PaintTextLayout::Scalar(layout) => {
                if source.direction != WidgetLayoutDirection::LeftToRight {
                    return Err(WidgetPaintError::LabelSelectionDirectionUnsupported);
                }
                spans.scalar(layout, &bytes)?;
            }
            PaintTextLayout::Shaped(layout) => {
                spans.shaped(layout, &bytes, 0, layout.line_metrics())?;
            }
            PaintTextLayout::Pieces(pieces) => {
                for piece in pieces.pieces() {
                    let range = piece.bytes();
                    let start = bytes.start.clamp(range.start, range.end);
                    let end = bytes.end.clamp(range.start, range.end);
                    if start < end {
                        let local = start - range.start..end - range.start;
                        spans.shaped(piece.layout(), &local, range.start, pieces.line_metrics())?;
                    }
                }
            }
        }
        let regions = spans.regions()?;
        if regions.is_empty() {
            return Ok(self);
        }
        let mut fills = self.fills[..self.text_fill_start].to_vec();
        let mut clips: Vec<_> = (0..self.text_fill_start)
            .map(|index| self.clip(index))
            .collect();
        let mut fragments = Vec::new();
        // With foreground recoloring, background samples match the selected ink mask exactly,
        // including shared line boundaries where winding alone admits both path edges.
        for region in &regions {
            fills.push(selection_rectangle(*region, background, flatten)?);
            clips.push(Some(if foreground.is_some() { *region } else { clip }));
        }
        let background_fills = self.text_fill_start..fills.len();
        let mut linear_samples = self.linear_samples;
        for (index, fill) in self.fills.iter().enumerate().skip(self.text_fill_start) {
            match foreground {
                None => {
                    fragments.push(WidgetSelectionFragment {
                        original_fill: index,
                        fill: fills.len(),
                        policy: WidgetSelectionFragmentPolicy::Unchanged,
                    });
                    fills.push(fill.clone());
                    clips.push(self.clip(index));
                }
                Some(foreground) => {
                    let local = merge_clip(self.clip(index), Some(clip)).expect("content clip");
                    for (piece, selected) in partition_clip(local, &regions)? {
                        let color = if selected { foreground } else { fill.color };
                        let policy = if selected {
                            WidgetSelectionFragmentPolicy::Selected
                        } else {
                            WidgetSelectionFragmentPolicy::Unselected
                        };
                        fragments.push(WidgetSelectionFragment {
                            original_fill: index,
                            fill: fills.len(),
                            policy,
                        });
                        fills.push(VectorFill {
                            path: Arc::clone(&fill.path),
                            color,
                            rule: fill.rule,
                        });
                        clips.push(Some(piece));
                        linear_samples = true;
                    }
                }
            }
        }
        // The whole partitioned paint must stay within one scene's job and edge admission; a
        // refusal publishes nothing (the paint is consumed by this once-only operation).
        admit_fill_work(&fills)?;
        self.linear_samples = linear_samples;
        self.fills = fills;
        self.clips = Some(clips);
        self.selection_history = Some(Arc::new(WidgetSelectionPaintHistory {
            display_bytes: bytes,
            background_fills,
            text_fill_start: self.text_fill_start,
            fragments,
        }));
        Ok(self)
    }

    /// Raw fill consumers must keep intrinsic clips and this policy; image runs and selection
    /// fragments need LinearSamples. Preparation selects it; an incompatible policy refuses.
    pub fn requires_linear_samples(&self) -> bool {
        self.linear_samples
    }

    fn prepare_target(
        &self,
        target: SceneTarget,
        clip: Option<VectorClipRect>,
    ) -> Result<LogicalVectorScene, WidgetPaintError> {
        let clips = (0..self.fills.len()).map(|index| merge_clip(self.clip(index), clip));
        let scene = LogicalVectorScene::prepare_clipped(
            target.dimensions,
            target.background,
            target.scale,
            target.output_profile,
            target.coverage,
            &clipped_fills(&self.fills, clips),
        )?;
        Ok(required_compositing(scene, self.linear_samples))
    }

    scene_methods!();

    pub fn snapshot(&self) -> &WidgetPaintSnapshot {
        &self.snapshot
    }

    /// Ordered logical geometry. Intrinsic primitive clips are separate; use
    /// prepare_scene or WidgetPaintBatch append to retain them when rendering.
    pub fn fills(&self) -> &[VectorFill] {
        &self.fills
    }

    pub fn clips(&self) -> Option<&[Option<VectorClipRect>]> {
        self.clips.as_deref()
    }

    /// Positioned unshaped single-line display; multiline or shaped painting returns None.
    /// Scale exposes only its value-label layout; mark labels stay in fills.
    pub fn text_run(&self) -> Option<&TextRun> {
        self.text_layout()
            .filter(|layout| layout.lines().len() == 1)
            .map(|layout| layout.lines()[0].run())
    }

    pub fn text_layout(&self) -> Option<&TextLayout> {
        match self.text_layout.as_ref() {
            Some(PaintTextLayout::Scalar(layout)) => Some(layout),
            _ => None,
        }
    }

    pub fn shaped_text_run(&self) -> Option<&ShapedTextRun> {
        self.shaped_text_layout()
            .filter(|layout| layout.lines().len() == 1)
            .map(|layout| layout.lines()[0].run())
    }

    pub fn shaped_text_layout(&self) -> Option<&ShapedTextLayout> {
        match self.text_layout.as_ref() {
            Some(PaintTextLayout::Shaped(layout)) => Some(layout),
            _ => None,
        }
    }

    pub fn into_shaped_text_layout(self) -> Option<ShapedTextLayout> {
        match self.text_layout {
            Some(PaintTextLayout::Shaped(layout)) => Some(layout),
            _ => None,
        }
    }

    /// The painted shaped layout as pieces: a uniform layout is one piece, Entry font runs over
    /// part of the text are several. None for scalar or text-free paints.
    pub fn into_shaped_piece_layout(self) -> Option<ShapedPieceLayout> {
        match self.text_layout {
            Some(PaintTextLayout::Shaped(layout)) => Some(ShapedPieceLayout::single(layout)),
            Some(PaintTextLayout::Pieces(pieces)) => Some(pieces),
            _ => None,
        }
    }

    /// Text of the painted shaped layout, uniform or in pieces.
    pub(crate) fn shaped_layout_text(&self) -> Option<&str> {
        match self.text_layout.as_ref() {
            Some(PaintTextLayout::Shaped(layout)) => Some(layout.text()),
            Some(PaintTextLayout::Pieces(pieces)) => Some(pieces.text()),
            _ => None,
        }
    }

    /// Line cursor geometry at a byte of the painted shaped layout, uniform or in pieces.
    pub(crate) fn shaped_cursor_positions(
        &self,
        byte: usize,
    ) -> Result<crate::text_layout::TextLineCursorGeometry, WidgetPaintError> {
        match self.text_layout.as_ref() {
            Some(PaintTextLayout::Shaped(layout)) => Ok(layout.line_cursor_positions(0, byte)?),
            Some(PaintTextLayout::Pieces(pieces)) => Ok(pieces.line_cursor_positions(byte)?),
            _ => Err(WidgetPaintError::EntrySelectionSource),
        }
    }
}

/// A refused background construction with the consumed paint returned unchanged.
pub struct WidgetBackgroundRefusal {
    pub error: WidgetPaintError,
    pub paint: WidgetPaint,
}

impl fmt::Debug for WidgetBackgroundRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WidgetBackgroundRefusal")
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

/// Ordered mixed paint keeping the original WidgetPaint; original_fill_indices maps each source
/// fill to its paint index and image_fill locates the first main box image layer.
pub struct WidgetBackgroundPaint {
    pub source: WidgetPaint,
    pub image: Option<crate::css::CssBackgroundImage>,
    pub paints: Vec<VectorClippedPaintFill>,
    pub original_fill_indices: Vec<usize>,
    pub image_fill: Option<usize>,
}

impl WidgetBackgroundPaint {
    pub fn paints(&self) -> &[VectorClippedPaintFill] {
        &self.paints
    }

    pub fn requires_linear_samples(&self) -> bool {
        self.source.linear_samples
    }

    fn prepare_target(
        &self,
        target: SceneTarget,
        clip: Option<VectorClipRect>,
    ) -> Result<LogicalVectorScene, WidgetPaintError> {
        target.prepare(&self.paints, clip, self.requires_linear_samples())
    }

    scene_methods!();
}

/// Ordered solid/mixed accumulation; paint order and child clips determine compositing.
/// One selected foreground or raster run makes the whole batch need LinearSamples.
#[derive(Default)]
pub struct WidgetPaintBatch {
    paints: Vec<VectorClippedPaintFill>,
    fills: Vec<VectorFill>,
    clips: Vec<Option<VectorClipRect>>,
    requires_linear_samples: bool,
    items: Vec<WidgetPaintBatchItem>,
    edges: usize,
    gradient_stops: usize,
}

/// One append: its batch paint range, where each source (or original) fill landed, the first
/// main image layer, its sample policy and the explicit transform and destination clip.
#[derive(Clone, Debug, PartialEq)]
pub struct WidgetPaintBatchItem {
    pub paints: Range<usize>,
    pub source_fills: Vec<usize>,
    pub image_fill: Option<usize>,
    pub linear_samples: bool,
    pub transform: Option<VectorTransform>,
    pub clip: Option<VectorClipRect>,
}

// Aggregate scene work of paints: path edges and gradient stops.
fn paint_work(paints: &[VectorClippedPaintFill]) -> (usize, usize) {
    let mut work = (0, 0);
    for paint in paints {
        work.0 += paint.fill.path.fill_edge_count();
        match &paint.fill.paint {
            VectorPaint::LinearGradient(gradient) => work.1 += gradient.stops().len(),
            VectorPaint::RadialGradient(gradient) => work.1 += gradient.stops().len(),
            VectorPaint::Image(_) | VectorPaint::Solid(_) => {}
        }
    }
    work
}

impl WidgetPaintBatch {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn append(&mut self, paint: &WidgetPaint) -> Result<(), WidgetPaintError> {
        let source = BatchSource::paint(paint);
        self.push(paint.clipped_paints(), source, None, None)
    }

    pub fn append_clipped(
        &mut self,
        paint: &WidgetPaint,
        clip: VectorClipRect,
    ) -> Result<(), WidgetPaintError> {
        let source = BatchSource::paint(paint);
        self.push(paint.clipped_paints(), source, None, Some(clip))
    }

    /// Paths, gradient fields and intrinsic half-open clips move together before the destination
    /// clip. Unsupported clip transforms refuse; input routing must use this same transform.
    pub fn append_transformed_clipped(
        &mut self,
        paint: &WidgetPaint,
        transform: VectorTransform,
        clip: VectorClipRect,
    ) -> Result<(), WidgetPaintError> {
        let source = BatchSource::paint(paint);
        self.push(paint.clipped_paints(), source, Some(transform), Some(clip))
    }

    pub fn append_background(
        &mut self,
        paint: &WidgetBackgroundPaint,
    ) -> Result<(), WidgetPaintError> {
        let source = BatchSource::background(paint);
        self.push(paint.paints.clone(), source, None, None)
    }

    pub fn append_background_clipped(
        &mut self,
        paint: &WidgetBackgroundPaint,
        clip: VectorClipRect,
    ) -> Result<(), WidgetPaintError> {
        let source = BatchSource::background(paint);
        self.push(paint.paints.clone(), source, None, Some(clip))
    }

    pub fn append_background_transformed_clipped(
        &mut self,
        paint: &WidgetBackgroundPaint,
        transform: VectorTransform,
        clip: VectorClipRect,
    ) -> Result<(), WidgetPaintError> {
        let source = BatchSource::background(paint);
        self.push(paint.paints.clone(), source, Some(transform), Some(clip))
    }

    /// Per-append records in append order.
    pub fn items(&self) -> &[WidgetPaintBatchItem] {
        &self.items
    }

    // Transform and admit every paint (jobs, edges and gradient stops against one scene's
    // limits) before publishing any, so a refusal leaves the batch intact.
    fn push(
        &mut self,
        paints: Vec<VectorClippedPaintFill>,
        source: BatchSource,
        transform: Option<VectorTransform>,
        clip: Option<VectorClipRect>,
    ) -> Result<(), WidgetPaintError> {
        let linear_samples = source.linear_samples;
        let paints = paints
            .into_iter()
            .map(|paint| {
                let mut paint = match transform {
                    Some(transform) => paint.transformed(transform)?,
                    None => paint,
                };
                paint.clip = merge_clip(paint.clip, clip);
                Ok(paint)
            })
            .collect::<Result<Vec<_>, WidgetPaintError>>()?;
        let (edges, stops) = paint_work(&paints);
        let (edges, stops) = (self.edges + edges, self.gradient_stops + stops);
        let refusal =
            if self.paints.len() + paints.len() > crate::vector_render::MAX_VECTOR_FILL_JOBS {
                Some(VectorRenderError::JobLimit)
            } else if edges > crate::vector_render::MAX_VECTOR_GPU_EDGES {
                Some(VectorRenderError::EdgeLimit)
            } else if stops > crate::vector_render::MAX_VECTOR_SCENE_GRADIENT_STOPS {
                Some(VectorRenderError::GradientStopLimit)
            } else {
                None
            };
        if let Some(refusal) = refusal {
            return Err(WidgetPaintError::WorkLimit(refusal));
        }
        let start = self.paints.len();
        self.items.push(WidgetPaintBatchItem {
            paints: start..start + paints.len(),
            source_fills: source.fills.iter().map(|index| start + index).collect(),
            image_fill: source.image_fill.map(|index| start + index),
            linear_samples,
            transform,
            clip,
        });
        (self.edges, self.gradient_stops) = (edges, stops);
        for paint in paints {
            if let VectorPaint::Solid(color) = &paint.fill.paint {
                self.fills.push(VectorFill {
                    path: Arc::clone(&paint.fill.path),
                    color: *color,
                    rule: paint.fill.rule,
                });
            }
            self.clips.push(paint.clip);
            self.paints.push(paint);
        }
        self.requires_linear_samples |= linear_samples;
        Ok(())
    }

    pub fn paints(&self) -> &[VectorClippedPaintFill] {
        &self.paints
    }

    /// Refuse any mixed inventory, including wholly clipped images, rather than
    /// returning an incomplete list. For all-solid batches order/indices are exact.
    pub fn fills(&self) -> Result<&[VectorFill], WidgetPaintError> {
        if self.fills.len() != self.paints.len() {
            return Err(WidgetPaintError::MixedPaintInventory);
        }
        Ok(&self.fills)
    }

    /// One clip per paint; None admits all samples; Some(empty) admits none.
    pub fn clips(&self) -> &[Option<VectorClipRect>] {
        &self.clips
    }

    pub fn requires_linear_samples(&self) -> bool {
        self.requires_linear_samples
    }

    fn prepare_target(
        &self,
        target: SceneTarget,
        clip: Option<VectorClipRect>,
    ) -> Result<LogicalVectorScene, WidgetPaintError> {
        target.prepare(&self.paints, clip, self.requires_linear_samples)
    }

    scene_methods!();
}

// The source-side facts one append records: original fill positions within its paints.
struct BatchSource {
    fills: Vec<usize>,
    image_fill: Option<usize>,
    linear_samples: bool,
}

impl BatchSource {
    fn paint(paint: &WidgetPaint) -> Self {
        Self {
            fills: (0..paint.fills.len()).collect(),
            image_fill: None,
            linear_samples: paint.linear_samples,
        }
    }

    fn background(paint: &WidgetBackgroundPaint) -> Self {
        Self {
            fills: paint.original_fill_indices.clone(),
            image_fill: paint.image_fill,
            linear_samples: paint.requires_linear_samples(),
        }
    }
}

struct SceneTarget {
    dimensions: PixelDimensions,
    background: ProfiledColor,
    scale: ScaleFactor,
    output_profile: RgbProfile,
    coverage: VectorCoverage,
}

impl SceneTarget {
    fn prepare(
        self,
        paints: &[VectorClippedPaintFill],
        clip: Option<VectorClipRect>,
        linear_samples: bool,
    ) -> Result<LogicalVectorScene, WidgetPaintError> {
        let clipped: Vec<_>;
        let paints = match clip {
            Some(clip) => {
                clipped = paints
                    .iter()
                    .cloned()
                    .map(|paint| paint.with_clip(clip))
                    .collect();
                &clipped
            }
            None => paints,
        };
        let scene = LogicalVectorScene::prepare_clipped_paints(
            self.dimensions,
            self.background,
            self.scale,
            self.output_profile,
            self.coverage,
            paints,
        )?;
        Ok(required_compositing(scene, linear_samples))
    }
}

fn required_compositing(scene: LogicalVectorScene, required: bool) -> LogicalVectorScene {
    if required {
        scene.with_compositing(VectorCompositing::LinearSamples)
    } else {
        scene
    }
}

fn merge_clip(
    local: Option<VectorClipRect>,
    outer: Option<VectorClipRect>,
) -> Option<VectorClipRect> {
    match (local, outer) {
        (Some(local), Some(outer)) => Some(local.intersection(outer)),
        (Some(local), None) => Some(local),
        (None, outer) => outer,
    }
}

fn clipped_fills(
    fills: &[VectorFill],
    clips: impl Iterator<Item = Option<VectorClipRect>>,
) -> Vec<VectorClippedFill> {
    fills
        .iter()
        .zip(clips)
        .map(|(fill, clip)| VectorClippedFill {
            fill: fill.clone(),
            clip,
        })
        .collect()
}

/// Capture, layout, glyph, geometry and scene errors.
#[derive(Debug)]
pub enum WidgetPaintError {
    Widget(WidgetError),
    Css(crate::css::CssError),
    MissingFontMap,
    FontMap(FontChooserError),
    MixedPaintInventory,
    BackgroundImageUnsupported,
    CssGradient(CssGradientPaintError),
    /// Fill justification requires the shaped glyph-advance path.
    LabelFillJustificationUnsupported,
    LabelRotatedLayoutUnsupported,
    LabelAttributesUnsupported,
    LabelAttributeSource,
    LabelStrikethroughMetricsUnavailable,
    LabelAttributeCluster {
        source: Range<usize>,
    },
    LabelAttributes(String),
    ExpectedLabel,
    ExpectedImage,
    LabelSelectionAlreadyPainted,
    LabelSelectionSource,
    LabelSelectionDirectionUnsupported,
    LabelSelectionEllipsisUnsupported,
    LabelSelectionPartialCluster {
        selection: Range<usize>,
        cluster: Range<usize>,
    },
    LabelSelectionPenUnsupported,
    Entry(EntryError),
    ExpectedEntry,
    EntrySelectionSource,
    EntryScrollAfterSelection,
    EntryTextAttributes,
    EntryTabStops,
    /// Visible Entry progress requires caller-resolved allocation/minimum/clip/color.
    EntryProgressGeometryRequired,
    EntryProgressChromeUnsupported,
    EntryPlaceholderColorRequired,
    /// Entry single-paragraph control/separator representation is not implemented.
    EntrySingleParagraphUnsupported,
    LabelSingleParagraphUnsupported,
    MnemonicCaptionRequired,
    ButtonContent(ButtonContentError),
    /// Only Image bodies in a Button image slot paint through the raster path.
    ButtonImageWidgetUnsupported,
    Image(crate::image::ImageError),
    LinearSamplesRequired,
    LevelBar(LevelBarError),
    ExpectedLevelBar,
    /// Explicit colors do not cover exactly the captured physical node set.
    LevelBarNodeColors,
    Spinner(SpinnerError),
    Color(ColorError),
    Expander(ExpanderError),
    Separator(SeparatorError),
    Scrollbar(ScrollbarError),
    /// Intrinsic logical clip construction exceeded the shared finite clip domain.
    Clip(VectorRenderError),
    Scale(ScaleError),
    IndicatorMetrics,
    ProgressBar(ProgressBarError),
    Switch(SwitchError),
    InsetsDoNotFit,
    /// Font line/advance metrics or captured finite Label fractions are unsupported.
    UnsupportedTextMetrics,
    TextOutsideBounds,
    Geometry(GeometryError),
    Scaling(ScalingError),
    Path(PathError),
    Text(TextRunError),
    TextLayout(TextLayoutError),
    CursorGeometry(crate::text_layout::TextClipError),
    Transform(VectorTransformError),
    /// Aggregate job, edge, gradient-stop or texel admission refused before publication.
    WorkLimit(VectorRenderError),
}

impl fmt::Display for WidgetPaintError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "widget paint rejected: {self:?}")
    }
}

impl std::error::Error for WidgetPaintError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Css(error) => Some(error),
            Self::CursorGeometry(error) => Some(error),
            Self::Entry(error) => Some(error),
            Self::TextLayout(error) => Some(error),
            _ => None,
        }
    }
}

macro_rules! paint_error_from {
    ($($variant:ident($source:ty)),* $(,)?) => {$(
        impl From<$source> for WidgetPaintError {
            fn from(error: $source) -> Self {
                Self::$variant(error)
            }
        }
    )*};
}

paint_error_from!(
    Widget(WidgetError),
    Css(crate::css::CssError),
    FontMap(FontChooserError),
    CssGradient(CssGradientPaintError),
    Entry(EntryError),
    ButtonContent(ButtonContentError),
    Image(crate::image::ImageError),
    LevelBar(LevelBarError),
    Spinner(SpinnerError),
    Color(ColorError),
    Expander(ExpanderError),
    Separator(SeparatorError),
    Scrollbar(ScrollbarError),
    Clip(VectorRenderError),
    Scale(ScaleError),
    ProgressBar(ProgressBarError),
    Switch(SwitchError),
    Geometry(GeometryError),
    Scaling(ScalingError),
    Path(PathError),
    Text(TextRunError),
    CursorGeometry(crate::text_layout::TextClipError),
    Transform(VectorTransformError),
);

impl From<TextLayoutError> for WidgetPaintError {
    fn from(error: TextLayoutError) -> Self {
        match error {
            TextLayoutError::LineTooWide => Self::TextOutsideBounds,
            TextLayoutError::InvalidMetrics => Self::UnsupportedTextMetrics,
            TextLayoutError::Run(error) => Self::Text(error),
            error => Self::TextLayout(error),
        }
    }
}

/// The style's text attributes over the whole text, then the widget's own attributes, as GTK
/// merges gtk_css_style_get_pango_attributes before label and entry attribute lists.
pub(crate) fn styled_label_attributes(
    css: Option<&crate::text_attributes::TextTagStyle>,
    attributes: Option<crate::widget::LabelAttributes>,
) -> Option<crate::widget::LabelAttributes> {
    let Some(css) = css else {
        return attributes;
    };
    let mut entries = vec![crate::widget::LabelAttribute {
        start_byte: 0,
        end_byte: usize::MAX,
        style: css.clone(),
    }];
    if let Some(list) = attributes {
        entries.extend(list.entries().iter().cloned());
    }
    Some(crate::widget::LabelAttributes::new(&entries))
}

fn logical_rect(bounds: PixelRect) -> crate::geometry::LogicalRect {
    crate::geometry::LogicalRect {
        x: bounds.x() as f64,
        y: bounds.y() as f64,
        width: f64::from(bounds.width()),
        height: f64::from(bounds.height()),
    }
}

pub(crate) fn inset(
    bounds: PixelRect,
    padding: WidgetPaintPadding,
) -> Result<PixelRect, WidgetPaintError> {
    let width = padding
        .left
        .checked_add(padding.right)
        .and_then(|sum| bounds.width().checked_sub(sum));
    let height = padding
        .top
        .checked_add(padding.bottom)
        .and_then(|sum| bounds.height().checked_sub(sum));
    let (Some(width), Some(height)) = (width, height) else {
        return Err(WidgetPaintError::InsetsDoNotFit);
    };
    let x = bounds.x() + i64::from(padding.left);
    let y = bounds.y() + i64::from(padding.top);
    Ok(PixelRect::new(x, y, width, height)?)
}

// Retained TextLayout already bounds the complete UTF-8/scalar source; the selection
// needs its byte extent. A scalar index equal to the count maps to the text end.
fn selection_bytes(
    text: &str,
    selection: LabelSelection,
) -> Result<Range<usize>, WidgetPaintError> {
    let bounds = selection.bounds();
    let byte_at = |scalar: usize| {
        text.char_indices()
            .map(|(byte, _)| byte)
            .chain([text.len()])
            .nth(scalar)
            .ok_or(WidgetPaintError::LabelSelectionSource)
    };
    Ok(byte_at(bounds.start)?..byte_at(bounds.end)?)
}

// Split one path clip into mutually exclusive half-open pieces, flagged when inside a selected
// region. A tightened bounding box would make maximum edges exclusive, so exact domains stay.
fn partition_clip(
    clip: VectorClipRect,
    regions: &[VectorClipRect],
) -> Result<Vec<(VectorClipRect, bool)>, WidgetPaintError> {
    let mut pieces = Vec::new();
    if clip.is_empty() {
        return Ok(pieces);
    }
    let mut pending = vec![clip];
    for region in regions {
        let mut next = Vec::new();
        let mut keep = |[left, top, right, bottom]: [f64; 4]| -> Result<(), WidgetPaintError> {
            if left < right && top < bottom {
                next.push(VectorClipRect::new(left, top, right, bottom)?);
            }
            Ok(())
        };
        for remainder in &pending {
            let selected = remainder.intersection(*region);
            if selected.is_empty() {
                keep(remainder.bounds())?;
                continue;
            }
            pieces.push((selected, true));
            let [left, top, right, bottom] = remainder.bounds();
            let [x0, y0, x1, y1] = selected.bounds();
            keep([left, top, x0, bottom])?;
            keep([x1, top, right, bottom])?;
            keep([x0, top, x1, y0])?;
            keep([x0, y1, x1, bottom])?;
        }
        pending = next;
        if pending.is_empty() {
            break;
        }
    }
    pieces.extend(pending.into_iter().map(|remainder| (remainder, false)));
    Ok(pieces)
}

// Selected glyph extents per line, clamped to the content clip.
struct SelectionSpans {
    clip: VectorClipRect,
    spans: Vec<(usize, VectorClipRect)>,
}

impl SelectionSpans {
    fn append(&mut self, line: usize, interval: [f64; 4]) -> Result<(), WidgetPaintError> {
        let [left, top, right, bottom] = interval;
        if !left.is_finite() || !right.is_finite() || left > right {
            return Err(WidgetPaintError::LabelSelectionPenUnsupported);
        }
        if !top.is_finite() || !bottom.is_finite() || top > bottom {
            return Err(WidgetPaintError::UnsupportedTextMetrics);
        }
        let limits = self.clip.bounds();
        let (left, right) = (left.max(limits[0]), right.min(limits[2]));
        let (top, bottom) = (top.max(limits[1]), bottom.min(limits[3]));
        if left < right && top < bottom {
            self.spans
                .push((line, VectorClipRect::new(left, top, right, bottom)?));
        }
        Ok(())
    }

    // Merge touching or overlapping spans on one line with equal vertical extent.
    fn regions(mut self) -> Result<Vec<VectorClipRect>, WidgetPaintError> {
        self.spans
            .sort_unstable_by(|(left_line, left), (right_line, right)| {
                left_line
                    .cmp(right_line)
                    .then_with(|| left.bounds()[0].total_cmp(&right.bounds()[0]))
                    .then_with(|| left.bounds()[2].total_cmp(&right.bounds()[2]))
            });
        let mut regions = Vec::new();
        let mut first = 0;
        while first < self.spans.len() {
            let (line, span) = self.spans[first];
            let [left, top, mut right, bottom] = span.bounds();
            let mut end = first + 1;
            while let Some((next_line, next)) = self.spans.get(end) {
                let [next_left, next_top, next_right, next_bottom] = next.bounds();
                if *next_line != line
                    || next_left > right
                    || next_top != top
                    || next_bottom != bottom
                {
                    break;
                }
                right = right.max(next_right);
                end += 1;
            }
            regions.push(VectorClipRect::new(left, top, right, bottom)?);
            first = end;
        }
        Ok(regions)
    }

    fn scalar(
        &mut self,
        layout: &TextLayout,
        bytes: &Range<usize>,
    ) -> Result<(), WidgetPaintError> {
        let metrics = layout.line_metrics();
        for (line_index, line) in layout.lines().iter().enumerate() {
            if line.ellipsis().is_some() {
                return Err(WidgetPaintError::LabelSelectionEllipsisUnsupported);
            }
            let mut extent: Option<(f64, f64)> = None;
            let mut previous: Option<f64> = None;
            for (index, glyph) in line.run().glyphs().iter().enumerate() {
                let x = glyph.baseline.x();
                let end = x + glyph.advance;
                if !x.is_finite()
                    || !end.is_finite()
                    || glyph.advance < 0.0
                    || previous.is_some_and(|previous| x < previous)
                {
                    return Err(WidgetPaintError::LabelSelectionPenUnsupported);
                }
                previous = Some(x);
                let source = line
                    .glyph_source_range(index)
                    .ok_or(WidgetPaintError::LabelSelectionSource)?;
                if source.start >= bytes.end || source.end <= bytes.start {
                    continue;
                }
                extent = Some(match extent {
                    Some((left, right)) => (left, right.max(end)),
                    None => (x, end),
                });
            }
            let Some((left, right)) = extent else {
                continue;
            };
            let baseline = line.run().options().baseline.y();
            self.append(
                line_index,
                [
                    left,
                    baseline - metrics.ascent,
                    right,
                    baseline - metrics.descent,
                ],
            )?;
        }
        Ok(())
    }

    // Selected clusters of one shaped layout whose bytes start at offset in the painted text;
    // the selection spans the given line box vertically.
    fn shaped(
        &mut self,
        layout: &ShapedTextLayout,
        bytes: &Range<usize>,
        offset: usize,
        metrics: crate::text_run::TextLineMetrics,
    ) -> Result<(), WidgetPaintError> {
        for (line_index, line) in layout.lines().iter().enumerate() {
            if line.ellipsis().is_some() {
                return Err(WidgetPaintError::LabelSelectionEllipsisUnsupported);
            }
            let run = line.run();
            let baseline = run.options().baseline;
            let glyphs = run.glyphs();
            let mut index = 0;
            let mut pen = 0.0f64;
            while index < glyphs.len() {
                let first = index;
                let cluster = glyphs[first].source.byte_cluster;
                let mut minimum = pen;
                let mut maximum = pen;
                // Glyph baselines include ink offsets. Reconstruct the actual
                // signed pen instead; cluster order is sealed by the retained run.
                while index < glyphs.len() && glyphs[index].source.byte_cluster == cluster {
                    pen += run
                        .glyph_advance(index)
                        .ok_or(WidgetPaintError::LabelSelectionPenUnsupported)?[0];
                    if !pen.is_finite() {
                        return Err(WidgetPaintError::LabelSelectionPenUnsupported);
                    }
                    minimum = minimum.min(pen);
                    maximum = maximum.max(pen);
                    index += 1;
                }
                let source = line
                    .glyph_source_range(first)
                    .ok_or(WidgetPaintError::LabelSelectionSource)?;
                if source.start >= bytes.end || source.end <= bytes.start {
                    continue;
                }
                if source.start < bytes.start || source.end > bytes.end {
                    return Err(WidgetPaintError::LabelSelectionPartialCluster {
                        selection: offset + bytes.start..offset + bytes.end,
                        cluster: offset + source.start..offset + source.end,
                    });
                }
                self.append(
                    line_index,
                    [
                        baseline.x() + minimum,
                        baseline.y() - metrics.ascent,
                        baseline.x() + maximum,
                        baseline.y() - metrics.descent,
                    ],
                )?;
            }
        }
        Ok(())
    }
}

fn selection_rectangle(
    bounds: VectorClipRect,
    color: ProfiledColor,
    flatten: FlattenOptions,
) -> Result<VectorFill, WidgetPaintError> {
    let [left, top, right, bottom] = bounds.bounds();
    polygon_fill(&rect_points(left, top, right, bottom), color, flatten)
}

fn rect_points(left: f64, top: f64, right: f64, bottom: f64) -> [(f64, f64); 4] {
    [(left, top), (right, top), (right, bottom), (left, bottom)]
}

fn pixel_rect_points(bounds: PixelRect) -> [(f64, f64); 4] {
    let (left, top) = (bounds.x() as f64, bounds.y() as f64);
    rect_points(left, top, bounds.right() as f64, bounds.bottom() as f64)
}

fn append_polygon(
    builder: &mut PathBuilder,
    points: &[(f64, f64)],
) -> Result<(), WidgetPaintError> {
    for (index, &(x, y)) in points.iter().enumerate() {
        let point = PathPoint::new(x, y)?;
        builder.push(if index == 0 {
            PathCommand::Move(point)
        } else {
            PathCommand::Line(point)
        })?;
    }
    builder.push(PathCommand::Close)?;
    Ok(())
}

fn finish_fill(
    builder: PathBuilder,
    color: ProfiledColor,
    rule: PathFillRule,
    flatten: FlattenOptions,
) -> Result<VectorFill, WidgetPaintError> {
    Ok(VectorFill {
        path: Arc::new(builder.snapshot().flatten(flatten)?),
        color,
        rule,
    })
}

pub(crate) fn polygon_fill(
    points: &[(f64, f64)],
    color: ProfiledColor,
    flatten: FlattenOptions,
) -> Result<VectorFill, WidgetPaintError> {
    let mut builder = PathBuilder::new();
    append_polygon(&mut builder, points)?;
    finish_fill(builder, color, PathFillRule::NonZero, flatten)
}

pub(crate) fn rectangle_fill(
    bounds: PixelRect,
    color: ProfiledColor,
    flatten: FlattenOptions,
) -> Result<VectorFill, WidgetPaintError> {
    polygon_fill(&pixel_rect_points(bounds), color, flatten)
}

fn border_fill(
    outer: PixelRect,
    inner: PixelRect,
    color: ProfiledColor,
    flatten: FlattenOptions,
) -> Result<VectorFill, WidgetPaintError> {
    let mut builder = PathBuilder::new();
    append_polygon(&mut builder, &pixel_rect_points(outer))?;
    if !inner.is_empty() {
        append_polygon(&mut builder, &pixel_rect_points(inner))?;
    }
    finish_fill(builder, color, PathFillRule::EvenOdd, flatten)
}

// Background rectangle plus an even-odd border ring when the border width is nonzero.
fn framed_box(
    bounds: PixelRect,
    border_width: u32,
    background: ProfiledColor,
    border: ProfiledColor,
    flatten: FlattenOptions,
) -> Result<Vec<VectorFill>, WidgetPaintError> {
    let inner = inset(bounds, WidgetPaintPadding::uniform(border_width))?;
    let mut fills = vec![rectangle_fill(bounds, background, flatten)?];
    if border_width != 0 {
        fills.push(border_fill(bounds, inner, border, flatten)?);
    }
    Ok(fills)
}

// Append fills sharing one intrinsic clip; earlier unclipped fills get explicit None entries.
fn admit_fill_work(fills: &[VectorFill]) -> Result<(), WidgetPaintError> {
    if fills.len() > crate::vector_render::MAX_VECTOR_FILL_JOBS {
        return Err(WidgetPaintError::WorkLimit(VectorRenderError::JobLimit));
    }
    let edges: usize = fills.iter().map(|fill| fill.path.fill_edge_count()).sum();
    if edges > crate::vector_render::MAX_VECTOR_GPU_EDGES {
        return Err(WidgetPaintError::WorkLimit(VectorRenderError::EdgeLimit));
    }
    Ok(())
}

fn push_clipped(
    fills: &mut Vec<VectorFill>,
    clips: &mut Option<Vec<Option<VectorClipRect>>>,
    added: Vec<VectorFill>,
    clip: VectorClipRect,
) {
    let list = clips.get_or_insert_with(Vec::new);
    list.resize(fills.len(), None);
    list.extend(std::iter::repeat_n(Some(clip), added.len()));
    fills.extend(added);
}

fn paint_expander(
    snapshot: WidgetPaintSnapshot,
    geometry: ExpanderGeometry,
    style: WidgetPaintStyle,
    flatten: FlattenOptions,
) -> Result<WidgetPaint, WidgetPaintError> {
    let clip = VectorClipRect::from_rect(geometry.bounds)?;
    let title_clip = VectorClipRect::from_rect(geometry.title)?.intersection(clip);
    let palette = style.palette(snapshot.sensitive, geometry.expanded);
    let mut fills = framed_box(
        geometry.bounds,
        style.border_width,
        palette.background,
        palette.border,
        flatten,
    )?;
    let mut clips = vec![Some(clip); fills.len()];
    if !geometry.arrow.is_empty() {
        let points = geometry.triangle()?.map(|point| (point.x(), point.y()));
        fills.push(polygon_fill(&points, palette.text, flatten)?);
        clips.push(Some(title_clip));
    }
    Ok(WidgetPaint::new(snapshot, fills, Some(clips)))
}

fn paint_spinner(
    snapshot: WidgetPaintSnapshot,
    geometry: SpinnerGeometry,
    style: WidgetPaintStyle,
    flatten: FlattenOptions,
) -> Result<WidgetPaint, WidgetPaintError> {
    let foreground = style.palette(snapshot.sensitive, false).text;
    let (fills, clips) = geometry
        .vector_fills(foreground, flatten)?
        .into_iter()
        .map(|prepared| (prepared.fill, prepared.clip))
        .unzip();
    Ok(WidgetPaint::new(snapshot, fills, Some(clips)))
}

enum LevelBarColors<'a> {
    Roles(WidgetPaintStyle),
    Nodes(&'a [ProfiledColor]),
}

fn paint_level_bar(
    snapshot: WidgetPaintSnapshot,
    geometry: &LevelBarGeometry,
    colors: LevelBarColors<'_>,
    flatten: FlattenOptions,
) -> Result<WidgetPaint, WidgetPaintError> {
    if let LevelBarColors::Nodes(nodes) = &colors {
        if nodes.len() != geometry.node_count {
            return Err(WidgetPaintError::LevelBarNodeColors);
        }
    }
    if !snapshot.visible || snapshot.bounds.is_empty() {
        return Ok(WidgetPaint::new(snapshot, Vec::new(), None));
    }
    let clip = VectorClipRect::from_rect(geometry.bounds)?;
    let mut fills = Vec::new();
    for primitive in geometry.primitives(flatten)? {
        let color = match &colors {
            LevelBarColors::Roles(style) => {
                style
                    .palette(snapshot.sensitive, primitive.filled)
                    .background
            }
            LevelBarColors::Nodes(nodes) => *nodes
                .get(primitive.node_index)
                .ok_or(WidgetPaintError::LevelBarNodeColors)?,
        };
        fills.push(VectorFill {
            path: primitive.path,
            color,
            rule: PathFillRule::NonZero,
        });
    }
    let clips = vec![Some(clip); fills.len()];
    Ok(WidgetPaint::new(snapshot, fills, Some(clips)))
}

// Place a square indicator vertically centered at the start edge (end edge for RTL); the
// caption takes the remaining width after an optional gap.
fn indicator_geometry(
    content: PixelRect,
    indicator: WidgetIndicatorSnapshot,
    caption: bool,
) -> Result<(PixelRect, PixelRect), WidgetPaintError> {
    let metrics = indicator.metrics;
    let gap = if caption { metrics.gap } else { 0 };
    let occupied = metrics.size.checked_add(gap);
    let caption_width = occupied.and_then(|occupied| content.width().checked_sub(occupied));
    let (Some(occupied), Some(caption_width)) = (occupied, caption_width) else {
        return Err(WidgetPaintError::IndicatorMetrics);
    };
    if metrics.size == 0
        || u64::from(metrics.outline) * 2 > u64::from(metrics.size)
        || u64::from(metrics.mark_inset) * 2 >= u64::from(metrics.size)
        || metrics.size > content.height()
    {
        return Err(WidgetPaintError::IndicatorMetrics);
    }
    let y = content.y() + i64::from((content.height() - metrics.size) / INDICATOR_CENTER_PARTS);
    let (indicator_x, caption_x) = match indicator.state.presentation.direction {
        WidgetLayoutDirection::LeftToRight => (content.x(), content.x() + i64::from(occupied)),
        WidgetLayoutDirection::RightToLeft => {
            (content.right() - i64::from(metrics.size), content.x())
        }
    };
    Ok((
        PixelRect::new(indicator_x, y, metrics.size, metrics.size)?,
        PixelRect::new(caption_x, content.y(), caption_width, content.height())?,
    ))
}

// Plain indicator inputs are shared by real controls and non-Widget cell
// renderers. CSS resolves the outer frame and independent inner dimensions.
#[derive(Clone, Copy)]
pub(crate) struct CellIndicatorPaint {
    pub kind: WidgetIndicatorKind,
    pub active: bool,
    pub inconsistent: bool,
    pub metrics: WidgetIndicatorMetrics,
}

pub(crate) fn paint_cell_indicator(
    bounds: PixelRect,
    indicator: CellIndicatorPaint,
    style: WidgetPaintStyle,
    flatten: FlattenOptions,
) -> Result<Vec<VectorFill>, WidgetPaintError> {
    if bounds.is_empty() {
        return Ok(Vec::new());
    }
    let palette = style.normal;
    let mut fills = framed_box(
        bounds,
        style.border_width,
        palette.background,
        palette.border,
        flatten,
    )?;
    let inner = inset(bounds, WidgetPaintPadding::uniform(style.border_width))?;
    let content = inset(inner, style.padding)?;
    if !content.is_empty() {
        let mut indicator = indicator;
        let minimum_axis = content.width().min(content.height());
        let metrics = &mut indicator.metrics;
        metrics.outline = metrics.outline.min(minimum_axis / INDICATOR_CENTER_PARTS);
        metrics.mark_inset = metrics
            .mark_inset
            .min((minimum_axis - 1) / INDICATOR_CENTER_PARTS);
        fills.extend(paint_indicator_body(content, indicator, palette, flatten)?);
    }
    Ok(fills)
}

fn paint_indicator(
    bounds: PixelRect,
    indicator: WidgetIndicatorSnapshot,
    palette: WidgetPaintPalette,
    flatten: FlattenOptions,
) -> Result<Vec<VectorFill>, WidgetPaintError> {
    let indicator = CellIndicatorPaint {
        kind: indicator.kind,
        active: indicator.state.active,
        inconsistent: indicator.state.presentation.inconsistent,
        metrics: indicator.metrics,
    };
    paint_indicator_body(bounds, indicator, palette, flatten)
}

fn paint_indicator_body(
    bounds: PixelRect,
    indicator: CellIndicatorPaint,
    palette: WidgetPaintPalette,
    flatten: FlattenOptions,
) -> Result<Vec<VectorFill>, WidgetPaintError> {
    let radio = indicator.kind == WidgetIndicatorKind::Radio;
    let mut fills = vec![if radio {
        circle_fill(bounds, None, palette.background, flatten)?
    } else {
        rectangle_fill(bounds, palette.background, flatten)?
    }];
    if indicator.metrics.outline != 0 {
        let inner = inset(
            bounds,
            WidgetPaintPadding::uniform(indicator.metrics.outline),
        )?;
        fills.push(if radio {
            circle_fill(bounds, Some(inner), palette.border, flatten)?
        } else {
            border_fill(bounds, inner, palette.border, flatten)?
        });
    }
    if indicator.inconsistent || indicator.active {
        let mark = inset(
            bounds,
            WidgetPaintPadding::uniform(indicator.metrics.mark_inset),
        )?;
        fills.push(if indicator.inconsistent {
            let height = (mark.height() / INDICATOR_MIXED_THICKNESS_PARTS).max(1);
            let y = mark.y() + i64::from((mark.height() - height) / INDICATOR_CENTER_PARTS);
            rectangle_fill(
                PixelRect::new(mark.x(), y, mark.width(), height)?,
                palette.text,
                flatten,
            )?
        } else if radio {
            circle_fill(mark, None, palette.text, flatten)?
        } else {
            check_mark_fill(mark, palette.text, flatten)?
        });
    }
    Ok(fills)
}

// Four cubic Bezier quadrants approximate the ellipse inscribed in the bounds.
fn append_circle(builder: &mut PathBuilder, bounds: PixelRect) -> Result<(), WidgetPaintError> {
    let radius_x = f64::from(bounds.width()) * INDICATOR_HALF;
    let radius_y = f64::from(bounds.height()) * INDICATOR_HALF;
    let center_x = bounds.x() as f64 + radius_x;
    let center_y = bounds.y() as f64 + radius_y;
    let control_x = radius_x * INDICATOR_CIRCLE_CONTROL_RATIO;
    let control_y = radius_y * INDICATOR_CIRCLE_CONTROL_RATIO;
    builder.push(PathCommand::Move(PathPoint::new(
        center_x + radius_x,
        center_y,
    )?))?;
    for ((x1, y1), (x2, y2), (x, y)) in [
        (
            (center_x + radius_x, center_y + control_y),
            (center_x + control_x, center_y + radius_y),
            (center_x, center_y + radius_y),
        ),
        (
            (center_x - control_x, center_y + radius_y),
            (center_x - radius_x, center_y + control_y),
            (center_x - radius_x, center_y),
        ),
        (
            (center_x - radius_x, center_y - control_y),
            (center_x - control_x, center_y - radius_y),
            (center_x, center_y - radius_y),
        ),
        (
            (center_x + control_x, center_y - radius_y),
            (center_x + radius_x, center_y - control_y),
            (center_x + radius_x, center_y),
        ),
    ] {
        builder.push(PathCommand::Cubic {
            control_one: PathPoint::new(x1, y1)?,
            control_two: PathPoint::new(x2, y2)?,
            end: PathPoint::new(x, y)?,
        })?;
    }
    builder.push(PathCommand::Close)?;
    Ok(())
}

fn circle_fill(
    bounds: PixelRect,
    hole: Option<PixelRect>,
    color: ProfiledColor,
    flatten: FlattenOptions,
) -> Result<VectorFill, WidgetPaintError> {
    let mut builder = PathBuilder::new();
    append_circle(&mut builder, bounds)?;
    if let Some(hole) = hole.filter(|hole| !hole.is_empty()) {
        append_circle(&mut builder, hole)?;
    }
    let rule = if hole.is_some() {
        PathFillRule::EvenOdd
    } else {
        PathFillRule::NonZero
    };
    finish_fill(builder, color, rule, flatten)
}

fn check_mark_fill(
    bounds: PixelRect,
    color: ProfiledColor,
    flatten: FlattenOptions,
) -> Result<VectorFill, WidgetPaintError> {
    let width = f64::from(bounds.width());
    let height = f64::from(bounds.height());
    let points = [
        (0.0, height * INDICATOR_HALF),
        (width * INDICATOR_MARK_THIRD, height),
        (width, height * INDICATOR_MARK_QUARTER),
        (width * (1.0 - INDICATOR_MARK_SIXTH), 0.0),
        (
            width * INDICATOR_MARK_THIRD,
            height * (1.0 - INDICATOR_MARK_THIRD),
        ),
        (width * INDICATOR_MARK_SIXTH, height * INDICATOR_MARK_THIRD),
    ]
    .map(|(x, y)| (bounds.x() as f64 + x, bounds.y() as f64 + y));
    polygon_fill(&points, color, flatten)
}

/// Immutable actual scale presentation and layout, without a widget/formatter handle.
#[derive(Clone, Debug)]
pub struct ScalePaintSnapshot {
    pub presentation: ScalePresentationSnapshot,
    pub geometry: ScaleGeometry,
}

fn paint_scrollbar(
    snapshot: WidgetPaintSnapshot,
    scrollbar: ScrollbarPaintSnapshot,
    style: WidgetPaintStyle,
    flatten: FlattenOptions,
) -> Result<WidgetPaint, WidgetPaintError> {
    let geometry = scrollbar.geometry;
    let widget_clip = VectorClipRect::from_rect(geometry.widget)?;
    let thumb_clip = VectorClipRect::from_rect(geometry.trough)?.intersection(widget_clip);
    let palette = style.palette(snapshot.sensitive, false);
    let border = style.border_width;
    let mut boxes = vec![(geometry.trough, palette.background, border, widget_clip)];
    if let Some(fill) = geometry.fill_level {
        boxes.push((
            fill,
            style.palette(snapshot.sensitive, true).background,
            0,
            thumb_clip,
        ));
    }
    boxes.push((geometry.thumb, palette.text, border, thumb_clip));
    let mut fills = Vec::new();
    let mut clips = Some(Vec::new());
    for (bounds, background, width, clip) in boxes {
        if !bounds.is_empty() {
            let added = framed_box(bounds, width, background, palette.border, flatten)?;
            push_clipped(&mut fills, &mut clips, added, clip);
        }
    }
    for stepper in geometry.steppers.iter().flatten() {
        let palette = style.palette(snapshot.sensitive && stepper.sensitive, false);
        let bounds = stepper.bounds;
        if bounds.is_empty() {
            continue;
        }
        let mut added = framed_box(bounds, border, palette.background, palette.border, flatten)?;
        let content = inset(
            inset(bounds, WidgetPaintPadding::uniform(border))?,
            style.padding,
        )?;
        if !content.is_empty() {
            let backward = matches!(
                stepper.stepper,
                ScrollbarStepper::BackwardLeading | ScrollbarStepper::BackwardTrailing
            );
            added.push(directional_arrow_fill(
                content,
                geometry.orientation,
                backward,
                palette.text,
                flatten,
            )?);
        }
        push_clipped(&mut fills, &mut clips, added, widget_clip);
    }
    Ok(WidgetPaint::new(snapshot, fills, clips))
}

pub(crate) fn directional_arrow_fill(
    bounds: PixelRect,
    orientation: BoxOrientation,
    backward: bool,
    color: ProfiledColor,
    flatten: FlattenOptions,
) -> Result<VectorFill, WidgetPaintError> {
    let x = bounds.x() as f64;
    let y = bounds.y() as f64;
    let width = f64::from(bounds.width());
    let height = f64::from(bounds.height());
    let left = x + width * DIRECTIONAL_ARROW_INSET;
    let right = x + width * (1.0 - DIRECTIONAL_ARROW_INSET);
    let top = y + height * DIRECTIONAL_ARROW_INSET;
    let bottom = y + height * (1.0 - DIRECTIONAL_ARROW_INSET);
    let center_x = x + width * DIRECTIONAL_ARROW_CENTER;
    let center_y = y + height * DIRECTIONAL_ARROW_CENTER;
    let points = match (orientation, backward) {
        (BoxOrientation::Horizontal, true) => [(left, center_y), (right, top), (right, bottom)],
        (BoxOrientation::Horizontal, false) => [(right, center_y), (left, bottom), (left, top)],
        (BoxOrientation::Vertical, true) => [(center_x, top), (left, bottom), (right, bottom)],
        (BoxOrientation::Vertical, false) => [(center_x, bottom), (right, top), (left, top)],
    };
    polygon_fill(&points, color, flatten)
}

// Scale paints trough, fill level, highlight and slider boxes, mark ticks and labels, then the
// value label. Mark allocations may overflow in the source; this painter rejects them.
fn paint_scale(
    snapshot: WidgetPaintSnapshot,
    scale: &ScalePaintSnapshot,
    font: Arc<Font>,
    style: WidgetPaintStyle,
    flatten: FlattenOptions,
    mode: PaintTextMode<'_>,
) -> Result<WidgetPaint, WidgetPaintError> {
    let normal = style.palette(snapshot.sensitive, false);
    let selected = style.palette(snapshot.sensitive, true);
    let geometry = &scale.geometry;
    let mut fills = Vec::new();
    for (bounds, palette, border) in [
        (Some(geometry.trough), normal, true),
        (geometry.fill_level, selected, false),
        (geometry.highlight, selected, false),
        (geometry.slider, selected, true),
    ] {
        let Some(bounds) = bounds else {
            continue;
        };
        require_inside(snapshot.bounds, bounds)?;
        if !bounds.is_empty() {
            let width = if border { style.border_width } else { 0 };
            fills.extend(framed_box(
                bounds,
                width,
                palette.background,
                palette.border,
                flatten,
            )?);
        }
    }
    let caption = |bounds: PixelRect, text: &str, font: Arc<Font>| {
        require_inside(snapshot.bounds, bounds)?;
        // The same text-paint policy runs over the owned label bytes, without a live widget.
        let caption = WidgetPaintSnapshot {
            sensitive: snapshot.sensitive,
            ..WidgetPaintSnapshot::bare(WidgetPaintKind::Label, bounds, text.to_owned())
        };
        caption.paint_text(
            font,
            style,
            flatten,
            mode,
            WidgetMnemonicPolicy::Hidden,
            None,
        )
    };
    for mark_geometry in &geometry.marks {
        require_inside(snapshot.bounds, mark_geometry.indicator)?;
        if !mark_geometry.indicator.is_empty() {
            fills.push(rectangle_fill(
                mark_geometry.indicator,
                normal.border,
                flatten,
            )?);
        }
        let label = scale
            .presentation
            .snapshot
            .marks
            .iter()
            .find(|mark| mark.id == mark_geometry.id)
            .and_then(|mark| mark.label.as_deref());
        if let (Some(bounds), Some(text)) = (mark_geometry.label, label) {
            fills.extend(caption(bounds, text, font.clone())?.fills);
        }
    }
    let mut text_layout = None;
    if let (Some(bounds), Some(text)) = (
        geometry.value_label,
        scale.presentation.value_text.as_deref(),
    ) {
        let paint = caption(bounds, text, font)?;
        fills.extend(paint.fills);
        text_layout = paint.text_layout;
    }
    let mut paint = WidgetPaint::new(snapshot, fills, None);
    paint.text_layout = text_layout;
    Ok(paint)
}

fn require_inside(outer: PixelRect, inner: PixelRect) -> Result<(), WidgetPaintError> {
    if !inner.is_empty()
        && (inner.x() < outer.x()
            || inner.y() < outer.y()
            || inner.right() > outer.right()
            || inner.bottom() > outer.bottom())
    {
        return Err(WidgetPaintError::TextOutsideBounds);
    }
    Ok(())
}
