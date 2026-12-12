//! Module: hex_toolkit::widget::label
//! Purpose: Concrete Label widget, its class, services, render and measurement types.
//! Created: 2026-10-05
//! Architecture: Label wraps a WidgetState body in LabelInner and paints through
//! LabelRenderServices; mnemonic registration uses the focus module.
//! GTK3.24.52 gtkwidget, gtklabel, gtkbutton and gtkmnemonichash semantics derive
//! from GTK contributors, LGPL-2.0-or-later. Notification ordering follows GLib
//! 2.84 gobject/gsignal, LGPL-2.1-or-later; no legacy implementation is bundled.

use super::*;

pub(super) struct TextState {
    pub(super) widget: WidgetState,
    pub(super) text: RefCell<String>,
    pub(super) changed: Signal<PropertyChange<String>>,
}

impl TextState {
    pub(super) fn get(&self) -> String {
        self.text.borrow().clone()
    }
}

/// Label wrapping policy; actual line construction is an explicit text-layout task.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LabelWrapMode {
    #[default]
    Word,
    /// Break at character boundaries; this does not establish grapheme safety.
    Character,
    WordCharacter,
}

/// Alignment of lines relative to each other, separate from outer xalign; Left and Right follow
/// widget direction in paint as in GTK. Fill keeps the selector; no spacing expansion.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LabelJustification {
    /// Leading line alignment; physical right in RTL.
    #[default]
    Left,
    /// Trailing line alignment; physical left in RTL.
    Right,
    Center,
    Fill,
}

/// Directional display-scalar endpoints: anchor is the selection bound, cursor the active end.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LabelSelection {
    pub anchor: usize,
    pub cursor: usize,
}

impl LabelSelection {
    pub fn bounds(self) -> std::ops::Range<usize> {
        self.anchor.min(self.cursor)..self.anchor.max(self.cursor)
    }

    pub const fn is_empty(self) -> bool {
        self.anchor == self.cursor
    }
}

/// Logical-scalar selection actions, not GTK's Pango grapheme/visual movement. Nonextended Move
/// first collapses a range to the count's edge, then moves; extension keeps the anchor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LabelSelectionAction {
    SelectAll,
    Clear,
    Move {
        count: i32,
        extend: bool,
    },
    Start {
        extend: bool,
    },
    End {
        extend: bool,
    },
    /// GTK move-cursor: grapheme, visual, word and end steps with a signed count.
    Cursor {
        step: crate::entry::EntryMovementStep,
        count: i32,
        extend: bool,
    },
}

/// Explicit display-byte attributes. An end beyond the text denotes its end.
#[derive(Clone, Debug, PartialEq)]
pub struct LabelAttribute {
    pub start_byte: usize,
    pub end_byte: usize,
    pub style: crate::text_attributes::TextTagStyle,
}

/// Shared attribute list; equality is list identity, as for a PangoAttrList property.
#[derive(Clone, Debug)]
pub struct LabelAttributes(pub(super) Arc<[LabelAttribute]>);

impl PartialEq for LabelAttributes {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl LabelAttributes {
    pub fn new(attributes: &[LabelAttribute]) -> Self {
        Self(Arc::from(attributes))
    }

    pub fn entries(&self) -> &[LabelAttribute] {
        &self.0
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LabelLink {
    pub bytes: std::ops::Range<usize>,
    pub uri: String,
    pub title: Option<String>,
    pub visited: bool,
}

// The pointer target indexes the current snapshot's links; commits that replace the text or
// link spans clear it, so a press never retargets to new markup.
#[derive(Clone, Copy, Default)]
struct LabelPointer {
    target: Option<usize>,
    clicked: bool,
}

/// Pointer state used to pick link colors while painting.
#[derive(Clone)]
pub(crate) struct LabelLinkPaintState {
    active: Option<usize>,
    pressed: bool,
    inherited: WidgetStateFlags,
}

impl LabelLinkPaintState {
    pub(crate) fn flags(&self, index: usize, visited: bool) -> crate::widget_path::WidgetPathState {
        use crate::widget_path::WidgetPathState;
        let inherited = WidgetPathState::from_bits(self.inherited.bits())
            .expect("Widget and path state flags share their validated domain");
        let mut state = inherited.union(if visited {
            WidgetPathState::VISITED
        } else {
            WidgetPathState::LINK
        });
        if self.active == Some(index) {
            state = state.union(if self.pressed {
                WidgetPathState::ACTIVE
            } else {
                WidgetPathState::PRELIGHT
            });
        }
        state
    }
}

// Hit regions from the positioned layout of one snapshot at one allocation.
struct LabelLinkGeometry {
    source: Rc<LabelSnapshot>,
    allocation: crate::geometry::GdkRectangle,
    regions: Vec<(usize, crate::gdk_window::GdkWindowRegion)>,
}

impl LabelLinkGeometry {
    fn hit(&self, point: crate::gdk_event::GdkEventPoint) -> Option<usize> {
        let x = point.x + f64::from(self.allocation.x);
        let y = point.y + f64::from(self.allocation.y);
        self.regions
            .iter()
            .find(|(_, region)| {
                region.rectangles().iter().any(|rect| {
                    x >= rect.x() as f64
                        && x < rect.right() as f64
                        && y >= rect.y() as f64
                        && y < rect.bottom() as f64
                })
            })
            .map(|(index, _)| *index)
    }
}

// GTK consumes one pattern byte for each displayed UTF8 scalar and replaces
// markup-derived attributes, leaving separately supplied user attributes intact.
fn label_pattern_attributes(text: &str, pattern: &str) -> LabelAttributes {
    let mut style = crate::text_attributes::TextTagStyle::default();
    style.values.underline = crate::text_attributes::TextUnderline::Low;
    style.set_enabled(crate::text_attributes::TextAttributeKey::Underline, true);
    let mut attributes = Vec::new();
    let mut push = |start_byte, end_byte| {
        attributes.push(LabelAttribute {
            start_byte,
            end_byte,
            style: style.clone(),
        })
    };
    let mut start = None;
    let mut end = 0;
    for ((byte, scalar), mask) in text
        .char_indices()
        .take_while(|(_, scalar)| *scalar != '\0')
        .zip(pattern.bytes().take_while(|byte| *byte != 0))
    {
        if mask == b'_' {
            start.get_or_insert(byte);
            end = byte + scalar.len_utf8();
        } else if let Some(first) = start.take() {
            push(first, end);
        }
    }
    if let Some(first) = start {
        push(first, end);
    }
    LabelAttributes::new(&attributes)
}

pub(crate) fn label_ellipsis_options(
    wrap: bool,
    lines: i32,
    mode: TextEllipsizeMode,
) -> crate::text_layout::TextEllipsisOptions {
    crate::text_layout::TextEllipsisOptions {
        mode,
        maximum_lines_per_paragraph: Some(if wrap && lines > 0 { lines as usize } else { 1 }),
    }
}

// Separators Pango's single paragraph mode keeps in its one paragraph and draws as hex boxes.
const LABEL_PARAGRAPH_SEPARATORS: [char; 4] = ['\r', '\n', '\u{2028}', '\u{2029}'];

fn label_shows_separator_boxes(source: &LabelSnapshot) -> bool {
    source.single_line_mode && source.text.contains(LABEL_PARAGRAPH_SEPARATORS)
}

fn single_line_height(
    source: &LabelSnapshot,
    metrics: LabelFontMetrics,
) -> Result<LabelHeightRequest, LabelPolicyError> {
    if !source.single_line_mode || source.wrap {
        return Err(LabelPolicyError::SingleLineHeightUnavailable);
    }
    let LabelFontMetrics { ascent, descent } = metrics;
    if [ascent, descent]
        .iter()
        .any(|metric| !metric.is_finite() || *metric <= 0.0)
    {
        return Err(LabelPolicyError::InvalidFontMetrics);
    }
    let height = (ascent + descent).ceil();
    if height > crate::layout::MAX_PIXEL_COUNT as f64 {
        return Err(LabelPolicyError::HeightOverflow);
    }
    Ok(LabelHeightRequest {
        minimum: height as u32,
        natural: height as u32,
        baseline: ascent.floor() as i32,
    })
}

// Scalar starts of Pango paragraphs, which end after LF, a CR not before LF, or U+2029;
// single-paragraph mode keeps one paragraph.
fn label_paragraph_starts(text: &str, single_paragraph: bool) -> Vec<usize> {
    let mut starts = vec![0];
    if single_paragraph {
        return starts;
    }
    let mut scalars = text.chars().enumerate().peekable();
    while let Some((index, scalar)) = scalars.next() {
        let next = scalars.peek().map(|(_, next)| *next);
        let ends = match scalar {
            '\n' | '\u{2029}' => true,
            '\r' => next != Some('\n'),
            _ => false,
        };
        if ends && next.is_some() {
            starts.push(index + 1);
        }
    }
    starts
}

// GTK gtk_label_move_logically: count steps over grapheme cursor positions, clamped to the text.
fn label_move_logically(
    source: &LabelSnapshot,
    offset: usize,
    count: i32,
) -> Result<usize, LabelPolicyError> {
    use crate::text_boundaries::TextCursorMap;
    let map = if source.single_line_mode {
        TextCursorMap::for_gtk_paragraph(&source.text, usize::MAX)?
    } else {
        TextCursorMap::for_gtk_text(&source.text, usize::MAX)?
    };
    Ok(map.move_cursor(offset, i64::from(count))?.scalar_offset)
}

// GTK forward/backward word motion: the next Pango word end or previous word start per count.
fn label_move_words(
    source: &LabelSnapshot,
    offset: usize,
    count: i32,
) -> Result<usize, LabelPolicyError> {
    use crate::text_boundaries::{TextWordDefaults, TextWordMap};
    let starts = label_paragraph_starts(&source.text, source.single_line_mode);
    let languages = vec![None; starts.len()];
    let map = TextWordMap::for_gtk_paragraph_starts_with_defaults(
        &source.text,
        usize::MAX,
        &starts,
        &languages,
        None,
        &TextWordDefaults::default(),
    )?;
    let length = map.scalar_count();
    let mut position = offset.min(length);
    for _ in 0..count.max(0) {
        if position == length {
            break;
        }
        position += 1;
        while position < length && !map.flags_at(position)?.end {
            position += 1;
        }
    }
    for _ in count.min(0)..0 {
        if position == 0 {
            break;
        }
        position -= 1;
        while position > 0 && !map.flags_at(position)?.start {
            position -= 1;
        }
    }
    Ok(position)
}

// Byte offset of a display-scalar position, including the end of the text.
fn scalar_byte(text: &str, scalar: usize) -> Option<usize> {
    text.char_indices()
        .map(|(byte, _)| byte)
        .chain([text.len()])
        .nth(scalar)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LabelMarkupAttributeOrigin {
    Parsed,
    Pattern,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LabelSnapshot {
    /// Original source, including mnemonic underscores.
    pub label: Rc<str>,
    pub text: Rc<str>,
    pub use_underline: bool,
    pub use_markup: bool,
    pub track_visited_links: bool,
    pub links: Rc<[LabelLink]>,
    pub markup_attributes: Option<LabelAttributes>,
    pub markup_attribute_origin: LabelMarkupAttributeOrigin,
    pub angle: f64,
    pub pattern: Option<Rc<str>>,
    pub attributes: Option<LabelAttributes>,
    pub underline_positions: Rc<[usize]>,
    /// First marked original scalar, before key-symbol case conversion.
    pub mnemonic: Option<char>,
    pub mnemonic_keyval: u32,
    /// GTK-clamped horizontal fraction; RTL mirroring belongs to layout.
    pub xalign: f32,
    pub yalign: f32,
    pub wrap: bool,
    pub wrap_mode: LabelWrapMode,
    pub single_line_mode: bool,
    pub selectable: bool,
    pub selection: LabelSelection,
    /// Shared ellipsis position; retained source/display text is never truncated.
    pub ellipsize: TextEllipsizeMode,
    /// GTK line-count hint; only positive values override native Pango height.
    pub lines: i32,
    /// Literal signed minimum-width selector; negative values omit the hint.
    pub width_chars: i32,
    /// Literal signed natural-width selector, effective for wrap or ellipsis.
    pub max_width_chars: i32,
    pub justification: LabelJustification,
}

impl LabelSnapshot {
    fn link_at(&self, byte: usize) -> Option<usize> {
        self.links
            .iter()
            .position(|link| link.bytes.start <= byte && byte <= link.bytes.end)
    }

    // The link under a collapsed text cursor.
    fn focus_link(&self) -> Option<usize> {
        if !self.selection.is_empty() {
            return None;
        }
        self.link_at(scalar_byte(&self.text, self.selection.cursor)?)
    }

    /// The style's text attributes over the whole text, then markup and user attributes.
    pub(crate) fn styled_attributes(
        &self,
        css: Option<&crate::text_attributes::TextTagStyle>,
    ) -> Option<LabelAttributes> {
        crate::widget_paint::styled_label_attributes(css, self.effective_attributes())
    }

    pub fn effective_attributes(&self) -> Option<LabelAttributes> {
        let markup = self
            .markup_attributes
            .as_ref()
            .filter(|list| !list.0.is_empty());
        let user = self.attributes.as_ref().filter(|list| !list.0.is_empty());
        match (markup, user) {
            (None, _) => self.attributes.clone(),
            (Some(markup), None) => Some(markup.clone()),
            (Some(markup), Some(user)) => Some(LabelAttributes(
                markup.0.iter().chain(user.0.iter()).cloned().collect(),
            )),
        }
    }

    pub fn effective_angle(&self) -> f64 {
        if self.selectable || !self.links.is_empty() {
            0.0
        } else {
            self.angle
        }
    }

    pub fn rotated_extents(&self, width: f64, height: f64) -> Result<(f64, f64), LabelPolicyError> {
        if !width.is_finite() || !height.is_finite() || width < 0.0 || height < 0.0 {
            return Err(LabelPolicyError::InvalidWidthMetrics);
        }
        let (sine, cosine) = match self.effective_angle() {
            0.0 | 360.0 => (0.0, 1.0),
            90.0 => (1.0, 0.0),
            180.0 => (0.0, -1.0),
            270.0 => (-1.0, 0.0),
            angle => angle.to_radians().sin_cos(),
        };
        let result = (
            width * cosine.abs() + height * sine.abs(),
            width * sine.abs() + height * cosine.abs(),
        );
        if !result.0.is_finite() || !result.1.is_finite() {
            return Err(LabelPolicyError::WidthOverflow);
        }
        Ok(result)
    }

    /// Owned display UTF-8 of the selection, not raw mnemonic source; nonselectable or collapsed
    /// regions return None. Endpoints past the text refuse.
    pub fn selected_text(&self) -> Result<Option<String>, LabelPolicyError> {
        if !self.selectable || self.selection.is_empty() {
            return Ok(None);
        }
        let bounds = self.selection.bounds();
        match (
            scalar_byte(&self.text, bounds.start),
            scalar_byte(&self.text, bounds.end),
        ) {
            (Some(start), Some(end)) => Ok(Some(self.text[start..end].to_owned())),
            _ => Err(LabelPolicyError::SelectionBoundsInvalid),
        }
    }
}

/// Committed text/policy change, delivered after the snapshot is published.
#[derive(Clone, Debug, PartialEq)]
pub struct LabelChange {
    pub before: Rc<LabelSnapshot>,
    pub after: Rc<LabelSnapshot>,
}

/// Rejected Label policy outside the finite GTK property domain.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LabelPolicyError {
    Widget(WidgetError),
    /// Alignment is NaN or infinite; finite values are clamped to [0,1].
    NonfiniteAlignment,
    NonfiniteAngle,
    /// Line count is less than -1.
    InvalidLines,
    /// Approximate font metrics are nonfinite or negative.
    InvalidWidthMetrics,
    /// Snapshot endpoints exceed its display text.
    SelectionBoundsInvalid,
    /// Actual Pango ellipsis spans are unavailable; endpoints are not guessed.
    EllipsizedSelectionUnsupported,
    /// A metric product or rounded request exceeds signed GTK pixel bounds.
    WidthOverflow,
    /// Grapheme or word boundaries could not be computed for the display text.
    CursorBoundaries(crate::text_boundaries::CursorBoundaryError),
    /// Mixed-direction or bidi-control text has no single visual order.
    VisualOrderUnsupported,
    /// The wrapped layout needed for visual order failed; the cause is in take_render_error.
    MissingLayout,
    /// The single-line height route needs single-line mode on and wrapping off.
    SingleLineHeightUnavailable,
    /// Ascent or descent is nonfinite or not positive.
    InvalidFontMetrics,
    /// The rounded height exceeds MAX_PIXEL_COUNT.
    HeightOverflow,
}

/// Caller-resolved font metrics for the single-line height route. Descent is a positive
/// distance below the baseline, unlike the signed descent of TextLineMetrics.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LabelFontMetrics {
    pub ascent: f64,
    pub descent: f64,
}

/// Height request whose minimum and natural are equal, with the baseline from the top.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LabelHeightRequest {
    pub minimum: u32,
    pub natural: u32,
    pub baseline: i32,
}

/// The single-line sizing input and result a capture retains.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LabelSingleLineHeight {
    pub metrics: LabelFontMetrics,
    pub request: LabelHeightRequest,
}

/// A measurement kept with its weak Label, measured source and guarded ancestry; use refuses
/// another Label, any later source commit (even reverted), reparenting, destruction or drop.
#[derive(Clone)]
pub struct LabelCapture<T> {
    label: WeakLabel,
    source: Rc<LabelSnapshot>,
    value: T,
    guard: crate::widget_object::WidgetAncestryGuard,
}

impl<T> LabelCapture<T> {
    pub fn source(&self) -> &LabelSnapshot {
        &self.source
    }

    pub fn value(&self) -> &T {
        &self.value
    }

    pub fn current_for(
        &self,
        label: &Label,
    ) -> Result<&T, crate::widget_object::WidgetAncestryError> {
        use crate::widget_object::WidgetAncestryError;
        let owner = self.label.upgrade().ok_or(WidgetAncestryError::Expired)?;
        if owner.widget().is_destroyed() {
            return Err(WidgetAncestryError::Expired);
        }
        if !Rc::ptr_eq(&owner.inner, &label.inner) {
            return Err(WidgetAncestryError::Foreign);
        }
        if !Rc::ptr_eq(&self.source, &label.snapshot()) {
            return Err(WidgetAncestryError::Stale);
        }
        self.guard.check(&label.widget())?;
        Ok(&self.value)
    }
}

/// Why a guarded Label measurement was not produced.
#[derive(Debug)]
pub enum LabelCaptureError<E> {
    Measure(LabelMeasureError<E>),
    Guard(crate::widget_object::WidgetAncestryError),
}

impl From<crate::text_boundaries::CursorBoundaryError> for LabelPolicyError {
    fn from(error: crate::text_boundaries::CursorBoundaryError) -> Self {
        Self::CursorBoundaries(error)
    }
}

impl std::fmt::Display for LabelPolicyError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "label policy rejected: {self:?}")
    }
}

impl std::error::Error for LabelPolicyError {}

impl From<WidgetError> for LabelPolicyError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

/// Logical font metrics before pixel rounding: GTK takes their maximum, multiplies
/// each active character selector, then rounds widths upward.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LabelWidthMetrics {
    pub approximate_character_width: f64,
    pub approximate_digit_width: f64,
}

/// Pango's sample string for the default language, measured for the approximate character width.
pub const LABEL_WIDTH_SAMPLE_TEXT: &str = "The quick brown fox jumps over the lazy dog.";

/// Digits whose widest advance is Pango's approximate digit width.
pub const LABEL_WIDTH_SAMPLE_DIGITS: &str = "0123456789";

impl LabelWidthMetrics {
    /// Pango approximation for one face and size: the default-language sample advance per
    /// character and the widest single-digit advance; other language samples are not tabulated.
    pub fn from_font(
        font: Arc<crate::font::Font>,
        font_size: f64,
        shaping: &crate::text_run::TextShapingConfig,
        missing_glyphs: crate::text_run::MissingGlyphPolicy,
    ) -> Result<Self, LabelRenderError> {
        let measure = |text: &str| -> Result<f64, LabelRenderError> {
            let origin = crate::vector_path::PathPoint::new(0.0, 0.0)
                .map_err(stage("width metric origin"))?;
            let mut options = crate::text_layout::ShapedTextLayoutOptions::new(
                origin,
                f64::from(MAX_PIXEL_COUNT),
                font_size,
                crate::text_run::TextShapeDirection::LeftToRight,
            );
            options.missing_glyphs = missing_glyphs;
            let layout = crate::text_layout::ShapedTextLayout::from_text_clipped(
                font.clone(),
                text,
                options,
                shaping,
            )
            .map_err(stage("width metric sample"))?;
            Ok(LabelRender::layout_width(&layout))
        };
        let characters = LABEL_WIDTH_SAMPLE_TEXT.chars().count() as f64;
        let mut digit: f64 = 0.0;
        for index in 0..LABEL_WIDTH_SAMPLE_DIGITS.len() {
            digit = digit.max(measure(&LABEL_WIDTH_SAMPLE_DIGITS[index..=index])?);
        }
        Ok(Self {
            approximate_character_width: measure(LABEL_WIDTH_SAMPLE_TEXT)? / characters,
            approximate_digit_width: digit,
        })
    }
}

#[derive(Debug)]
pub enum LabelMeasureError<E> {
    Policy(LabelPolicyError),
    Provider(E),
    /// Provider returned a negative or nonfinite logical width.
    InvalidWidth(f64),
}

impl<E: std::fmt::Debug> std::fmt::Display for LabelMeasureError<E> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "label measurement rejected: {self:?}")
    }
}

impl<E: std::error::Error + 'static> std::error::Error for LabelMeasureError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Policy(error) => Some(error),
            Self::Provider(error) => Some(error),
            Self::InvalidWidth(_) => None,
        }
    }
}

pub trait LabelServices {
    fn copy_text(&self, text: &str) -> Result<(), LabelClassError>;
    fn open_uri(&self, uri: &str) -> Result<bool, LabelClassError>;
}

#[derive(Debug)]
pub enum LabelClassError {
    Widget(WidgetError),
    Policy(LabelPolicyError),
    Render(LabelRenderError),
    MissingService,
    WrongProperty,
}

impl std::fmt::Display for LabelClassError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "label class: {self:?}")
    }
}

impl std::error::Error for LabelClassError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error),
            Self::Policy(error) => Some(error),
            Self::Render(error) => Some(error),
            _ => None,
        }
    }
}

impl From<LabelRenderError> for LabelClassError {
    fn from(error: LabelRenderError) -> Self {
        Self::Render(error)
    }
}

impl From<WidgetError> for LabelClassError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<LabelPolicyError> for LabelClassError {
    fn from(error: LabelPolicyError) -> Self {
        Self::Policy(error)
    }
}

pub trait LabelClass {
    fn activate_current_link(&self, label: &Label) -> Result<(), LabelClassError> {
        label.activate_current_link_default()
    }

    fn activate_link(&self, label: &Label, uri: &str) -> Result<bool, LabelClassError> {
        label.activate_link_default(uri)
    }

    fn copy_clipboard(&self, label: &Label) -> Result<(), LabelClassError> {
        label.copy_clipboard_default()
    }

    fn move_cursor(
        &self,
        label: &Label,
        action: LabelSelectionAction,
    ) -> Result<(), LabelClassError> {
        Ok(label.selection_action(action)?)
    }

    fn populate_popup(
        &self,
        _label: &Label,
        _menu: &crate::menu::Menu,
    ) -> Result<(), LabelClassError> {
        Ok(())
    }
}

struct DefaultLabelClass;

impl LabelClass for DefaultLabelClass {}

#[derive(Clone)]
pub enum LabelAction {
    ActivateCurrentLink,
    CopyClipboard,
    MoveCursor(LabelSelectionAction),
    PopulatePopup(crate::menu::Menu),
}

/// One RUN_LAST action emission: normal handlers, class action and after handlers share a stop
/// flag; recursive emissions have their own.
pub struct LabelActionRequest {
    pub label: Label,
    pub action: LabelAction,
    stopped: Cell<bool>,
}

impl LabelActionRequest {
    pub fn stop_emission(&self) {
        self.stopped.set(true);
    }
}

/// Object-valued property value; equality is exact shared-widget identity.
#[derive(Clone)]
pub struct LabelMnemonicTarget(pub(super) Option<WidgetState>);

impl LabelMnemonicTarget {
    pub fn new(widget: Option<&WidgetState>) -> Self {
        Self(widget.cloned())
    }

    pub fn widget(&self) -> Option<&WidgetState> {
        self.0.as_ref()
    }
}

impl PartialEq for LabelMnemonicTarget {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (None, None) => true,
            (Some(left), Some(right)) => left.shares_state_with(right),
            _ => false,
        }
    }
}

impl Eq for LabelMnemonicTarget {}

impl std::fmt::Debug for LabelMnemonicTarget {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("LabelMnemonicTarget")
            .field(&self.0.as_ref().map(|widget| Rc::as_ptr(&widget.inner)))
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum LabelPropertyValue {
    MnemonicWidget(LabelMnemonicTarget),
    Text(String),
    Bool(bool),
    Number(i32),
    Fraction(f32),
    Angle(f64),
    Pattern(Option<String>),
    Attributes(Option<LabelAttributes>),
    Keyval(u32),
    WrapMode(LabelWrapMode),
    Justification(LabelJustification),
    Ellipsize(TextEllipsizeMode),
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum LabelCommit {
    Value,
    Source,
    Attributes,
    Pattern,
    Justification,
}

const LABEL_CANONICAL_NOTIFY_DETAILS: &[&str] = &[
    "label",
    "use-markup",
    "use-underline",
    "mnemonic-keyval",
    "mnemonic-widget",
    "track-visited-links",
    "angle",
    "pattern",
    "attributes",
    "xalign",
    "yalign",
    "wrap",
    "wrap-mode",
    "single-line-mode",
    "selectable",
    "cursor-position",
    "selection-bound",
    "ellipsize",
    "lines",
    "width-chars",
    "max-width-chars",
    "justify",
];

// Canonical properties notified after typed change delivery, in canonical order.
const LABEL_TRAILING_NOTIFY_DETAILS: [&str; 11] = [
    "mnemonic-keyval",
    "track-visited-links",
    "angle",
    "wrap",
    "wrap-mode",
    "single-line-mode",
    "ellipsize",
    "lines",
    "width-chars",
    "max-width-chars",
    "justify",
];

impl Label {
    pub fn with_class(
        text: impl Into<String>,
        class: Rc<dyn LabelClass>,
        services: Option<Rc<dyn LabelServices>>,
    ) -> Self {
        Self::with_configuration(text, class, services)
    }

    pub fn activate_link(&self, uri: &str) -> Result<bool, LabelClassError> {
        let uri = uri.to_owned();
        if self.inner.activate_link.emit_handled(&uri).is_some() {
            return Ok(true);
        }
        self.inner.class.activate_link(self, &uri)
    }

    pub fn activate_current_link(&self) -> Result<(), LabelClassError> {
        self.emit_label_action(LabelAction::ActivateCurrentLink)
    }

    // A clicked pointer target wins, including one cleared by replacement markup; otherwise the
    // collapsed text cursor is used.
    pub fn get_current_uri(&self) -> Option<String> {
        let source = self.snapshot();
        let pointer = self.inner.pointer.get();
        let index = if pointer.clicked {
            pointer.target
        } else {
            source.focus_link()
        };
        index
            .and_then(|index| source.links.get(index))
            .map(|link| link.uri.clone())
    }

    pub(crate) fn link_paint_state(&self) -> LabelLinkPaintState {
        let pointer = self.inner.pointer.get();
        LabelLinkPaintState {
            active: pointer.target,
            pressed: pointer.clicked,
            inherited: self.widget().get_state_flags(),
        }
    }

    // The input owner resolves an original display byte, never an ellipsis byte or nearest
    // cursor; None clears the target.
    pub fn update_link_pointer(&self, byte: Option<usize>) -> Result<bool, LabelPolicyError> {
        let source = self.snapshot();
        if byte.is_some_and(|byte| !source.text.is_char_boundary(byte)) {
            return Err(LabelPolicyError::SelectionBoundsInvalid);
        }
        let target = byte
            .filter(|_| source.selection.is_empty())
            .and_then(|byte| source.link_at(byte));
        if self.inner.pointer.get().target != target {
            self.inner.pointer.set(LabelPointer {
                target,
                clicked: false,
            });
            self.widget().queue_draw()?;
        }
        Ok(target.is_some())
    }

    pub fn set_link_pointer_pressed(&self, pressed: bool) -> Result<bool, LabelPolicyError> {
        let mut pointer = self.inner.pointer.get();
        if pressed && pointer.target.is_none() {
            return Ok(false);
        }
        pointer.clicked = pressed;
        self.inner.pointer.set(pointer);
        self.widget().queue_draw()?;
        Ok(true)
    }

    pub fn release_link_pointer(&self) -> Result<bool, LabelClassError> {
        let source = self.snapshot();
        let pointer = self.inner.pointer.get();
        let Some(index) = pointer.target.filter(|_| pointer.clicked) else {
            return Ok(false);
        };
        if !source.selection.is_empty() {
            return Ok(false);
        }
        let result = self
            .activate_link(&source.links[index].uri)
            .and_then(|handled| {
                self.finish_link_activation(&source, index, handled)?;
                Ok(handled)
            });
        let mut pointer = self.inner.pointer.get();
        pointer.clicked = false;
        self.inner.pointer.set(pointer);
        if !self.widget().is_destroyed() {
            let _ = self.widget().queue_draw();
        }
        result
    }

    pub fn take_action_error(&self) -> Option<LabelClassError> {
        self.inner.action_error.borrow_mut().take()
    }

    /// Collapse the logical cursor at an existing link's start, including on a
    /// nonselectable label. This does not acquire window/native keyboard focus.
    pub fn set_link_cursor(&self, index: usize) -> Result<(), LabelPolicyError> {
        let source = self.snapshot();
        let cursor = source
            .links
            .get(index)
            .and_then(|link| source.text.get(..link.bytes.start))
            .ok_or(LabelPolicyError::SelectionBoundsInvalid)?
            .chars()
            .count();
        let mut next = (*source).clone();
        next.selection = LabelSelection {
            anchor: cursor,
            cursor,
        };
        Ok(self.commit(next)?)
    }

    pub fn activate_current_link_default(&self) -> Result<(), LabelClassError> {
        let source = self.snapshot();
        if let Some(index) = source.focus_link() {
            let handled = self.activate_link(&source.links[index].uri)?;
            return Ok(self.finish_link_activation(&source, index, handled)?);
        }
        let Some(window) = self.widget().containing_window()? else {
            return Ok(());
        };
        let default = window
            .get_default_widget()
            .map(|target| target.widget_state());
        let is_default = default
            .as_ref()
            .is_some_and(|target| target.shares_state_with(self.widget()));
        let is_focus = window
            .get_focus()
            .is_some_and(|target| target.widget_state().shares_state_with(self.widget()));
        if !is_default
            && !(is_focus
                && default
                    .as_ref()
                    .is_none_or(|target| !target.is_effectively_sensitive()))
        {
            window.activate_default();
        }
        Ok(())
    }

    // A handled activation marks the link visited when that markup is still displayed.
    fn finish_link_activation(
        &self,
        source: &LabelSnapshot,
        index: usize,
        handled: bool,
    ) -> Result<(), WidgetError> {
        let current = self.snapshot();
        if !handled
            || self.widget().is_destroyed()
            || !current.track_visited_links
            || !Rc::ptr_eq(&source.text, &current.text)
            || !Rc::ptr_eq(&source.links, &current.links)
            || source.links.get(index).is_none_or(|link| link.visited)
        {
            return Ok(());
        }
        let mut links = current.links.to_vec();
        links[index].visited = true;
        let mut next = (*current).clone();
        next.links = Rc::from(links);
        self.commit(next)
    }

    fn services(&self) -> Result<&Rc<dyn LabelServices>, LabelClassError> {
        self.inner
            .services
            .as_ref()
            .ok_or(LabelClassError::MissingService)
    }

    pub fn activate_link_default(&self, uri: &str) -> Result<bool, LabelClassError> {
        self.services()?.open_uri(uri)
    }

    pub fn copy_clipboard_default(&self) -> Result<(), LabelClassError> {
        if let Some(text) = self.selected_text()? {
            self.services()?.copy_text(&text)?;
        }
        Ok(())
    }

    pub fn emit_label_action(&self, action: LabelAction) -> Result<(), LabelClassError> {
        let request = LabelActionRequest {
            label: self.clone(),
            action,
            stopped: Cell::new(false),
        };
        let normal = self.inner.actions.snapshot_ids();
        let after = self.inner.actions_after.snapshot_ids();
        let stopped = || request.stopped.get();
        self.inner
            .actions
            .emit_in(&request, &normal, |_, ()| false, stopped);
        if stopped() {
            return Ok(());
        }
        let class = &self.inner.class;
        match &request.action {
            LabelAction::ActivateCurrentLink => class.activate_current_link(self),
            LabelAction::CopyClipboard => class.copy_clipboard(self),
            LabelAction::MoveCursor(action) => class.move_cursor(self, *action),
            LabelAction::PopulatePopup(menu) => class.populate_popup(self, menu),
        }?;
        self.inner
            .actions_after
            .emit_in(&request, &after, |_, ()| false, stopped);
        Ok(())
    }

    pub fn connect_activate_link(&self, callback: impl Fn(&String) -> bool + 'static) -> HandlerId {
        self.inner.activate_link.connect(callback)
    }

    pub fn connect_label_action(&self, callback: impl Fn(&LabelAction) + 'static) -> HandlerId {
        self.connect_label_action_phase(false, move |request| callback(&request.action))
    }

    pub fn connect_label_action_phase(
        &self,
        after: bool,
        callback: impl Fn(&LabelActionRequest) + 'static,
    ) -> HandlerId {
        if after {
            self.inner.actions_after.connect(callback)
        } else {
            self.inner.actions.connect(callback)
        }
    }

    /// Observe canonical Label property notifications by name.
    pub fn connect_property_notify(&self, callback: impl Fn(&'static str) + 'static) -> HandlerId {
        self.widget()
            .connect_notify_details(LABEL_CANONICAL_NOTIFY_DETAILS, move |event| {
                callback(event.name)
            })
    }

    pub fn disconnect_label_handler(&self, handler: HandlerId) -> bool {
        self.widget().disconnect_notify(handler)
            || self.inner.actions.disconnect(handler)
            || self.inner.actions_after.disconnect(handler)
            || self.inner.activate_link.disconnect(handler)
    }

    fn property_of(source: &LabelSnapshot, name: &str) -> Option<LabelPropertyValue> {
        let endpoint = |value: usize| if source.selectable { value as i32 } else { 0 };
        Some(match name {
            "label" => LabelPropertyValue::Text(source.label.to_string()),
            "mnemonic-keyval" => LabelPropertyValue::Keyval(source.mnemonic_keyval),
            "use-underline" => LabelPropertyValue::Bool(source.use_underline),
            "use-markup" => LabelPropertyValue::Bool(source.use_markup),
            "track-visited-links" => LabelPropertyValue::Bool(source.track_visited_links),
            "angle" => LabelPropertyValue::Angle(source.angle),
            "pattern" => LabelPropertyValue::Pattern(source.pattern.as_deref().map(str::to_owned)),
            "attributes" => LabelPropertyValue::Attributes(source.attributes.clone()),
            "xalign" => LabelPropertyValue::Fraction(source.xalign),
            "yalign" => LabelPropertyValue::Fraction(source.yalign),
            "wrap" => LabelPropertyValue::Bool(source.wrap),
            "wrap-mode" => LabelPropertyValue::WrapMode(source.wrap_mode),
            "single-line-mode" => LabelPropertyValue::Bool(source.single_line_mode),
            "selectable" => LabelPropertyValue::Bool(source.selectable),
            "cursor-position" => LabelPropertyValue::Number(endpoint(source.selection.cursor)),
            "selection-bound" => LabelPropertyValue::Number(endpoint(source.selection.anchor)),
            "ellipsize" => LabelPropertyValue::Ellipsize(source.ellipsize),
            "lines" => LabelPropertyValue::Number(source.lines),
            "width-chars" => LabelPropertyValue::Number(source.width_chars),
            "max-width-chars" => LabelPropertyValue::Number(source.max_width_chars),
            "justify" => LabelPropertyValue::Justification(source.justification),
            _ => return None,
        })
    }

    pub fn property(&self, name: &str) -> Option<LabelPropertyValue> {
        match name {
            "pattern" => None,
            "mnemonic-widget" => Some(LabelPropertyValue::MnemonicWidget(LabelMnemonicTarget(
                self.get_mnemonic_widget(),
            ))),
            _ => Self::property_of(&self.snapshot(), name),
        }
    }

    /// Set one property inside a notification freeze; attributes always notify, the write-only
    /// pattern never does.
    pub fn set_property(
        &self,
        name: &str,
        value: LabelPropertyValue,
    ) -> Result<(), LabelClassError> {
        use LabelPropertyValue as V;
        let _freeze = self.widget().freeze_property_notify();
        match (name, value) {
            ("mnemonic-widget", V::MnemonicWidget(value)) => {
                self.set_mnemonic_widget(value.widget())?
            }
            ("label", V::Text(value)) => self.set_label(value)?,
            ("use-underline", V::Bool(value)) => self.set_use_underline(value)?,
            ("use-markup", V::Bool(value)) => self.set_use_markup(value)?,
            ("track-visited-links", V::Bool(value)) => self.set_track_visited_links(value)?,
            ("attributes", V::Attributes(value)) => {
                self.set_attributes(value.as_ref())?;
                self.notify("attributes");
            }
            ("angle", V::Angle(value)) => self.set_angle(value)?,
            // Write-only: GObject notifies only readable properties.
            ("pattern", V::Pattern(value)) => self.set_pattern(value.as_deref())?,
            ("xalign", V::Fraction(value)) => self.set_xalign(value)?,
            ("yalign", V::Fraction(value)) => self.set_yalign(value)?,
            ("wrap", V::Bool(value)) => self.set_line_wrap(value)?,
            ("wrap-mode", V::WrapMode(value)) => self.set_line_wrap_mode(value)?,
            ("single-line-mode", V::Bool(value)) => self.set_single_line_mode(value)?,
            ("selectable", V::Bool(value)) => self.set_selectable(value)?,
            ("ellipsize", V::Ellipsize(value)) => self.set_ellipsize(value)?,
            ("lines", V::Number(value)) => self.set_lines_property(value)?,
            ("width-chars", V::Number(value)) => self.set_width_chars(value)?,
            ("max-width-chars", V::Number(value)) => self.set_max_width_chars(value)?,
            ("justify", V::Justification(value)) => self.set_justify(value)?,
            _ => return Err(LabelClassError::WrongProperty),
        }
        Ok(())
    }
}

/// Shaping/itemization and optional character-width authority for the Label WidgetClass; fonts come
/// from the Widget's FontMap and StyleContext. No font or script discovery.
pub struct LabelRenderServices {
    pub shaping: crate::text_run::TextShapingConfig,
    pub width_metrics: Option<LabelRenderWidthMetrics>,
    pub flatten: crate::vector_path::FlattenOptions,
    pub missing_glyphs: crate::text_run::MissingGlyphPolicy,
    pub selection: crate::widget_paint::WidgetLabelSelectionPolicy,
}

// Shared inherited font/shaping policy for concrete text widgets; width_metrics qualifies Label
// and Entry character hints.
pub type WidgetTextRenderServices = LabelRenderServices;

/// Explicit width-hint metrics replace the font-derived ones while the base face and size match.
pub struct LabelRenderWidthMetrics {
    pub font: Arc<crate::font::Font>,
    pub font_size: f64,
    pub metrics: LabelWidthMetrics,
}

impl LabelRenderServices {
    pub fn new(shaping: crate::text_run::TextShapingConfig) -> Self {
        Self {
            shaping,
            width_metrics: None,
            flatten: crate::vector_path::FlattenOptions::default(),
            missing_glyphs: crate::text_run::MissingGlyphPolicy::Reject,
            selection: crate::widget_paint::WidgetLabelSelectionPolicy::Hidden,
        }
    }
}

/// Class callbacks retain the actual refusal instead of publishing zero requests for missing
/// rendering authority; Widget measurement rejects returned -1 requests.
#[derive(Clone, Debug)]
pub enum LabelRenderError {
    Widget(WidgetError),
    MissingServices,
    MissingFontMap,
    MissingFontDescription,
    UnsupportedPolicy(&'static str),
    Stage {
        stage: &'static str,
        source: Rc<dyn std::error::Error>,
    },
    /// The Label was dropped while its widget class ran.
    Stale,
    /// A pixel extent does not fit GTK's signed integer range.
    Overflow,
}

impl std::fmt::Display for LabelRenderError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "Label rendering: {self:?}")
    }
}

impl std::error::Error for LabelRenderError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error),
            Self::Stage { source, .. } => Some(source.as_ref()),
            _ => None,
        }
    }
}

impl From<WidgetError> for LabelRenderError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

fn stage<E: std::error::Error + 'static>(
    stage: &'static str,
) -> impl FnOnce(E) -> LabelRenderError {
    move |error| LabelRenderError::Stage {
        stage,
        source: Rc::new(error),
    }
}

fn label_render_pixels(value: f64) -> Result<u32, LabelRenderError> {
    if !value.is_finite() || value < 0.0 || value > f64::from(MAX_PIXEL_COUNT) {
        return Err(LabelRenderError::Overflow);
    }
    Ok(value.ceil() as u32)
}

/// The layout Label.get_layout returns: one shaped run for plain text, or the itemized layout
/// paint uses for attributed, tabbed, rotated-wrapped or single-line separator text.
pub enum LabelLayout {
    Shaped(crate::text_layout::ShapedTextLayout),
    Itemized(crate::text_layout::ItemizedTextLayout),
}

// Resolved style, fonts and services for one measurement, hit test or paint of a snapshot.
// Natural measurement and the latest constrained width must coexist:
// height-for-width queries alternate between the two during allocation.
#[derive(Default)]
struct LabelLayoutCache {
    natural: Option<MeasuredLabel>,
    constrained: Option<MeasuredLabel>,
    paint: Option<Rc<PaintedLabel>>,
}

struct MeasuredLabel {
    source: Rc<LabelSnapshot>,
    font: Arc<crate::font::Font>,
    shaping: crate::text_run::TextShapingConfig,
    layout: Rc<crate::text_layout::ShapedTextLayout>,
}

struct PaintedLabel {
    source: Rc<LabelSnapshot>,
    services: Rc<LabelRenderServices>,
    font: Arc<crate::font::Font>,
    base_font: Arc<crate::font::Font>,
    description: crate::text_attributes::TextFontDescription,
    css: crate::css::CssComputedStyle,
    bounds: crate::geometry::PixelRect,
    baseline: i32,
    direction: crate::widget_layout::WidgetLayoutDirection,
    scale: crate::scaling::ScaleFactor,
    flags: WidgetStateFlags,
    fills: Vec<crate::vector_render::VectorClippedFill>,
    linear: bool,
}

struct LabelRender {
    label: Label,
    source: Rc<LabelSnapshot>,
    services: Rc<LabelRenderServices>,
    style: crate::style_context::StyleCapture,
    base_font_description: crate::text_attributes::TextFontDescription,
    base_font: Arc<crate::font::Font>,
    base_font_size: f64,
    font: Arc<crate::font::Font>,
    font_size: f64,
    shaping: crate::text_run::TextShapingConfig,
    direction: crate::text_run::TextShapeDirection,
    rich: Option<LabelRichText>,
}

impl LabelRender {
    fn new(label: Label) -> Result<Self, LabelRenderError> {
        use LabelRenderError::UnsupportedPolicy;
        let source = label.snapshot();
        let services = label
            .effective_render_services()?
            .ok_or(LabelRenderError::MissingServices)?;
        let rotated = source.effective_angle() != 0.0;
        if source.text.contains('\0') {
            return Err(UnsupportedPolicy("embedded NUL"));
        }
        let widget = label.widget();
        widget
            .validate_pending_style()
            .and_then(|()| widget.ensure_style())
            .map_err(stage("style admission"))?;
        let context = widget.get_style_context().map_err(stage("style context"))?;
        // One capture per ancestor serves both the render font and the label's own style.
        let (description, style) = context
            .font_and_capture(context.get_state(), true)
            .map_err(stage("font description"))?;
        let description = description.ok_or(LabelRenderError::MissingFontDescription)?;
        let font_map = widget
            .effective_font_map()?
            .ok_or(LabelRenderError::MissingFontMap)?;
        let base_font = font_map
            .resolve(&description)
            .map_err(stage("font catalog"))?
            .font();
        let base_font_size =
            f64::from(description.size) / f64::from(crate::text_attributes::TEXT_FONT_SCALE);
        if !description.absolute_size || !base_font_size.is_finite() || base_font_size <= 0.0 {
            return Err(UnsupportedPolicy("unresolved logical font size"));
        }
        let resolved = crate::widget_paint::resolve_label_paint_attributes(
            source
                .styled_attributes(style.computed().text_attributes().as_ref())
                .as_ref(),
            &source.text,
            Some(&description),
        );
        let direction = widget_text_render_direction(&source.text, widget.direction());
        let attributed = matches!(
            resolved,
            Err(crate::widget_paint::WidgetPaintError::LabelAttributesUnsupported)
        ) || matches!(direction, Err(UnsupportedPolicy(_)))
            || rotated && (source.wrap || source.ellipsize != TextEllipsizeMode::None)
            || !source.links.is_empty() && source.ellipsize != TextEllipsizeMode::None
            || source.selectable && source.ellipsize != TextEllipsizeMode::None
            || source.text.contains('\t')
            || source.text.contains(crate::text_run::is_boxed_control)
            || label_shows_separator_boxes(&source);
        if attributed {
            let rich = LabelRichText::new(
                &label,
                &source,
                &description,
                base_font_size,
                font_map,
                &services,
            )?;
            return Ok(Self {
                label,
                source,
                style,
                base_font_description: description,
                font: base_font.clone(),
                base_font,
                base_font_size,
                font_size: base_font_size,
                shaping: services.shaping.clone(),
                services,
                direction: crate::text_run::TextShapeDirection::LeftToRight,
                rich: Some(rich),
            });
        }
        let resolved = resolved.map_err(stage("text attributes"))?;
        let direction = direction?;
        let font = if resolved.selects_font {
            let font = resolved
                .values
                .font
                .as_ref()
                .ok_or(LabelRenderError::MissingFontDescription)?;
            font_map
                .resolve(font)
                .map_err(stage("attribute font catalog"))?
                .font()
        } else {
            base_font.clone()
        };
        let font_size = crate::widget_paint::label_paint_font_size(
            base_font_size,
            &resolved.values,
            resolved.size_set,
        )
        .map_err(stage("attribute font size"))?;
        let shaping = resolved.values.shaping_configuration(&services.shaping);
        Ok(Self {
            label,
            source,
            services,
            style,
            base_font_description: description,
            base_font,
            base_font_size,
            font,
            font_size,
            shaping,
            direction,
            rich: None,
        })
    }

    fn insets(&self) -> Result<[i32; 4], LabelRenderError> {
        let css = self.style.computed();
        let mut insets = [0; 4];
        for (target, padding) in insets.iter_mut().zip([
            css.padding.left,
            css.padding.top,
            css.padding.right,
            css.padding.bottom,
        ]) {
            *target = padding
                .checked_add(css.border_width)
                .and_then(|value| i32::try_from(value).ok())
                .ok_or(LabelRenderError::Overflow)?;
        }
        Ok(insets)
    }

    fn padding(&self) -> Result<crate::widget_paint::WidgetPaintPadding, LabelRenderError> {
        let [left, top, right, bottom] = self.insets()?;
        Ok(crate::widget_paint::WidgetPaintPadding {
            left: left as u32,
            top: top as u32,
            right: right as u32,
            bottom: bottom as u32,
        })
    }

    fn bounds(&self) -> Result<crate::geometry::PixelRect, LabelRenderError> {
        let allocation = self.label.widget().allocation();
        crate::geometry::PixelRect::new(
            i64::from(allocation.x),
            i64::from(allocation.y),
            u32::try_from(allocation.width).map_err(|_| LabelRenderError::Overflow)?,
            u32::try_from(allocation.height).map_err(|_| LabelRenderError::Overflow)?,
        )
        .map_err(stage("allocation bounds"))
    }

    fn measured_layout(
        &self,
        width: Option<f64>,
    ) -> Result<Rc<crate::text_layout::ShapedTextLayout>, LabelRenderError> {
        let width =
            width.filter(|_| self.source.wrap || self.source.ellipsize != TextEllipsizeMode::None);
        let cache = &self.label.inner.layouts;
        {
            let slots = cache.borrow();
            let slot = if width.is_some() {
                &slots.constrained
            } else {
                &slots.natural
            };
            if let Some(entry) = slot {
                let options = entry.layout.options();
                if Rc::ptr_eq(&entry.source, &self.source)
                    && Arc::ptr_eq(&entry.font, &self.font)
                    && entry.shaping == self.shaping
                    && options.width == width.unwrap_or(f64::from(MAX_PIXEL_COUNT))
                    && options.font_size == self.font_size
                    && options.direction == self.direction
                    && options.missing_glyphs == self.services.missing_glyphs
                {
                    return Ok(entry.layout.clone());
                }
            }
        }
        let layout = Rc::new(self.layout(width)?);
        let entry = MeasuredLabel {
            source: self.source.clone(),
            font: self.font.clone(),
            shaping: self.shaping.clone(),
            layout: layout.clone(),
        };
        let mut slots = cache.borrow_mut();
        if width.is_some() {
            slots.constrained = Some(entry);
        } else {
            slots.natural = Some(entry);
        }
        Ok(layout)
    }

    fn layout(
        &self,
        width: Option<f64>,
    ) -> Result<crate::text_layout::ShapedTextLayout, LabelRenderError> {
        use crate::text_layout::{ShapedTextLayout, ShapedTextWrapMode};
        let flexible = self.source.wrap || self.source.ellipsize != TextEllipsizeMode::None;
        let origin =
            crate::vector_path::PathPoint::new(0.0, 0.0).map_err(stage("layout origin"))?;
        let mut options = crate::text_layout::ShapedTextLayoutOptions::new(
            origin,
            width
                .filter(|_| flexible)
                .unwrap_or(f64::from(MAX_PIXEL_COUNT)),
            self.font_size,
            self.direction,
        );
        options.missing_glyphs = self.services.missing_glyphs;
        options.wrap = match self.source.wrap_mode {
            _ if !self.source.wrap || width.is_none() => ShapedTextWrapMode::None,
            LabelWrapMode::Word => ShapedTextWrapMode::Word,
            LabelWrapMode::Character => ShapedTextWrapMode::Cluster,
            LabelWrapMode::WordCharacter => ShapedTextWrapMode::WordCluster,
        };
        let font = self.font.clone();
        let text = &self.source.text;
        let layout = if width.is_some() && self.source.ellipsize != TextEllipsizeMode::None {
            let ellipsis =
                label_ellipsis_options(self.source.wrap, self.source.lines, self.source.ellipsize);
            ShapedTextLayout::from_text_ellipsized_clipped(
                font,
                text,
                options,
                &self.shaping,
                ellipsis,
            )
        } else {
            ShapedTextLayout::from_text_clipped(font, text, options, &self.shaping)
        }
        .map_err(stage("text layout"))?;
        if self.source.justification == LabelJustification::Fill {
            return layout.justified().map_err(stage("fill justification"));
        }
        Ok(layout)
    }

    fn layout_width(layout: &crate::text_layout::ShapedTextLayout) -> f64 {
        layout
            .lines()
            .iter()
            .map(|line| line.width())
            .fold(0.0, f64::max)
    }

    fn horizontal(&self) -> Result<RequestedSize, LabelRenderError> {
        let metrics = match &self.services.width_metrics {
            Some(metrics)
                if Arc::ptr_eq(&metrics.font, &self.base_font)
                    && metrics.font_size == self.base_font_size =>
            {
                metrics.metrics
            }
            _ if self.source.width_chars < 0 && self.source.max_width_chars < 0 => {
                LabelWidthMetrics {
                    approximate_character_width: 0.0,
                    approximate_digit_width: 0.0,
                }
            }
            _ => LabelWidthMetrics::from_font(
                self.base_font.clone(),
                self.base_font_size,
                &self.services.shaping,
                self.services.missing_glyphs,
            )?,
        };
        self.label
            .horizontal_request(metrics, |width| -> Result<f64, LabelRenderError> {
                Ok(Self::layout_width(self.measured_layout(width)?.as_ref()))
            })
            .map_err(stage("horizontal request"))
    }

    fn measure(
        &self,
        axis: WidgetLayoutAxis,
        for_size: i32,
    ) -> Result<(crate::widget_layout::WidgetAxisSize, i32), LabelRenderError> {
        if for_size < -1 {
            return Err(LabelRenderError::UnsupportedPolicy("negative constraint"));
        }
        if let Some(rich) = &self.rich {
            return self.rich_measure(rich, axis, for_size);
        }
        let [left, top, right, bottom] = self.insets()?;
        let horizontal = self.horizontal()?;
        let css = self.style.computed();
        let overflow = || LabelRenderError::Overflow;
        if self.source.effective_angle() != 0.0 {
            let height = self.measured_layout(None)?.height();
            let extents = |width: u32| {
                self.source
                    .rotated_extents(f64::from(width), height)
                    .map_err(stage("rotated extents"))
            };
            let minimum = extents(horizontal.minimum())?;
            let natural = extents(horizontal.natural())?;
            let (minimum, natural, css_minimum, insets) = match axis {
                WidgetLayoutAxis::Horizontal => (
                    minimum.0,
                    natural.0,
                    css.minimum_width,
                    left.checked_add(right),
                ),
                WidgetLayoutAxis::Vertical => (
                    minimum.1,
                    natural.1,
                    css.minimum_height,
                    top.checked_add(bottom),
                ),
            };
            let insets = insets.ok_or_else(overflow)?;
            let size = |value| -> Result<i32, LabelRenderError> {
                i32::try_from(label_render_pixels(value)?.max(css_minimum))
                    .ok()
                    .and_then(|value| value.checked_add(insets))
                    .ok_or_else(overflow)
            };
            let request = crate::widget_layout::WidgetAxisSize {
                minimum: size(minimum)?,
                natural: size(natural)?,
            };
            return Ok((request, crate::widget_layout::NO_WIDGET_BASELINE));
        }
        let (minimum, natural, css_minimum, along, baseline) = match axis {
            WidgetLayoutAxis::Horizontal => (
                horizontal.minimum(),
                horizontal.natural(),
                css.minimum_width,
                left.checked_add(right),
                -1,
            ),
            WidgetLayoutAxis::Vertical => {
                let flexible = self.source.wrap || self.source.ellipsize != TextEllipsizeMode::None;
                let width = if flexible && for_size >= 0 {
                    f64::from(for_size.saturating_sub(left).saturating_sub(right).max(0))
                } else {
                    f64::from(horizontal.natural())
                };
                let layout = self.measured_layout(Some(width))?;
                let height = label_render_pixels(layout.height())?;
                let baseline = label_render_pixels(layout.line_metrics().ascent.floor())?
                    .checked_add(top as u32)
                    .and_then(|value| i32::try_from(value).ok())
                    .ok_or_else(overflow)?;
                (
                    height,
                    height,
                    css.minimum_height,
                    top.checked_add(bottom),
                    baseline,
                )
            }
        };
        let along = along.ok_or_else(overflow)?;
        let add = |value: u32| {
            i32::try_from(value.max(css_minimum))
                .ok()
                .and_then(|value| value.checked_add(along))
                .ok_or_else(overflow)
        };
        let size = crate::widget_layout::WidgetAxisSize {
            minimum: add(minimum)?,
            natural: add(natural)?,
        };
        Ok((size, baseline))
    }

    fn link_regions(
        &self,
        layout: Option<&crate::text_layout::ShapedTextLayout>,
    ) -> Result<Vec<(usize, crate::gdk_window::GdkWindowRegion)>, LabelRenderError> {
        use LabelRenderError::UnsupportedPolicy;
        if self.source.effective_angle() != 0.0 {
            return Err(UnsupportedPolicy("rotated hyperlink hit geometry"));
        }
        let Some(layout) = layout else {
            if self.source.text.is_empty() {
                return Ok(Vec::new());
            }
            return Err(UnsupportedPolicy("missing shaped hyperlink layout"));
        };
        if layout.lines().iter().any(|line| line.ellipsis().is_some()) {
            return Err(UnsupportedPolicy("ellipsized hyperlink hit geometry"));
        }
        let mut regions = Vec::with_capacity(self.source.links.len());
        for (index, link) in self.source.links.iter().enumerate() {
            let start = i32::try_from(link.bytes.start).map_err(|_| LabelRenderError::Overflow)?;
            let end = i32::try_from(link.bytes.end).map_err(|_| LabelRenderError::Overflow)?;
            let region = layout
                .get_source_clip_region(&[start..end])
                .map_err(stage("hyperlink layout region"))?;
            regions.push((index, region));
        }
        Ok(regions)
    }

    fn geometry(
        &self,
        regions: Vec<(usize, crate::gdk_window::GdkWindowRegion)>,
    ) -> LabelLinkGeometry {
        LabelLinkGeometry {
            source: self.source.clone(),
            allocation: self.label.widget().allocation(),
            regions,
        }
    }

    // Allocation and content boxes; paint refuses the same nonuniform border colors.
    fn content(
        &self,
    ) -> Result<(crate::geometry::PixelRect, crate::geometry::PixelRect), LabelRenderError> {
        self.style
            .computed()
            .check_uniform_border_paint()
            .map_err(stage("layout border geometry"))?;
        let bounds = self.bounds()?;
        let content =
            crate::widget_paint::inset(bounds, self.padding()?).map_err(stage("layout content"))?;
        Ok((bounds, content))
    }

    // Lay out an unrotated label at the current allocation exactly as paint positions it.
    fn placed_layout(&self) -> Result<crate::text_layout::ShapedTextLayout, LabelRenderError> {
        let (bounds, content) = self.content()?;
        let layout = self.layout(Some(f64::from(content.width())))?;
        crate::widget_paint::position_label_shaped_layout(
            &self.source,
            self.label.widget().direction(),
            bounds,
            content,
            self.label.widget().allocated_baseline(),
            layout,
        )
        .map_err(stage("layout placement"))
    }

    // The painted layout in its own coordinates and the device position of its origin, as
    // gtk_label_get_layout_location computes it; rotated labels use the rotated paint placement.
    fn located_layout(
        &self,
    ) -> Result<
        (
            crate::text_layout::ShapedTextLayout,
            crate::vector_path::PathPoint,
        ),
        LabelRenderError,
    > {
        let origin =
            crate::vector_path::PathPoint::new(0.0, 0.0).map_err(stage("layout origin"))?;
        if self.rich.is_some() {
            return Err(LabelRenderError::UnsupportedPolicy(
                "single-run layout of attributed text",
            ));
        }
        if self.source.effective_angle() == 0.0 {
            let placed = self.placed_layout()?;
            let device = placed.options().origin;
            let local = placed.positioned(origin).map_err(stage("layout origin"))?;
            return Ok((local, device));
        }
        let (_, content) = self.content()?;
        let layout = self.layout(Some(f64::from(content.width())))?;
        crate::widget_paint::rotated_label_layout(
            &self.source,
            self.label.widget().direction(),
            content,
            layout,
        )
        .map_err(stage("rotated layout placement"))
    }

    // Lay out at the current allocation exactly as paint positions it, without painting.
    fn link_geometry(&self) -> Result<LabelLinkGeometry, LabelRenderError> {
        if let Some(rich) = &self.rich {
            let placement = self.rich_placement(rich)?;
            return Ok(self.geometry(self.rich_link_regions(&placement)?));
        }
        if self.source.effective_angle() != 0.0 {
            return self
                .link_regions(None)
                .map(|regions| self.geometry(regions));
        }
        let layout = self.placed_layout()?;
        Ok(self.geometry(self.link_regions(Some(&layout))?))
    }

    // Background and uniform border of the allocation under the text fills, composited in the
    // clipped draw context.
    fn paint_frame(
        &self,
        draw: &WidgetDraw,
        bounds: crate::geometry::PixelRect,
        text: &[crate::vector_render::VectorClippedFill],
        linear: bool,
    ) -> Result<(), LabelRenderError> {
        use crate::vector_render::{VectorClippedFill, VectorCompositing};
        let css = self.style.computed();
        let fill = |rect, color| {
            crate::widget_paint::rectangle_fill(rect, color, self.services.flatten)
                .map(|fill| VectorClippedFill { fill, clip: None })
        };
        let mut fills = vec![fill(bounds, css.background).map_err(stage("background paint"))?];
        let context = WidgetDrawContext {
            clip: draw
                .context
                .clip
                .intersection(bounds)
                .expect("visible bounds were checked above"),
            ..draw.context.clone()
        };
        // CSS background layers (color and images) paint before the border and the text.
        if css.background_image.is_some() {
            let layers = css
                .background_fills(bounds, None)
                .map_err(stage("background image"))?;
            context
                .paint_vector_paints(&layers)
                .map_err(stage("background image"))?;
            fills.clear();
        }
        let border = css
            .border_width
            .min(bounds.width() / 2)
            .min(bounds.height() / 2);
        let inner_height = bounds.height() - border * 2;
        for (x, y, width, height) in [
            (bounds.x(), bounds.y(), bounds.width(), border),
            (
                bounds.x(),
                bounds.bottom() - i64::from(border),
                bounds.width(),
                border,
            ),
            (
                bounds.x(),
                bounds.y() + i64::from(border),
                border,
                inner_height,
            ),
            (
                bounds.right() - i64::from(border),
                bounds.y() + i64::from(border),
                border,
                inner_height,
            ),
        ] {
            if width != 0 && height != 0 {
                let edge = crate::geometry::PixelRect::new(x, y, width, height)
                    .map_err(stage("border bounds"))?;
                fills.push(fill(edge, css.border).map_err(stage("border paint"))?);
            }
        }
        if !linear
            && context
                .paint_gray_text(&fills, text)
                .map_err(stage("grayscale text"))?
        {
            return Ok(());
        }
        fills.extend_from_slice(text);
        context
            .paint_vector_fills_with_compositing(
                &fills,
                if linear {
                    VectorCompositing::LinearSamples
                } else {
                    VectorCompositing::QuantizedLayers
                },
            )
            .map_err(stage("vector paint"))?;
        Ok(())
    }

    fn draw(&self, draw: &WidgetDraw) -> Result<(), LabelRenderError> {
        use crate::vector_render::VectorClippedFill;
        let bounds = self.bounds()?;
        if bounds.is_empty() || draw.context.clip.intersection(bounds).is_none() {
            return Ok(());
        }
        let css = self.style.computed();
        css.check_uniform_border_paint()
            .map_err(stage("border colors"))?;
        let palette = crate::widget_paint::WidgetPaintPalette {
            background: css.background,
            border: css.border,
            text: css.color,
        };
        let style = crate::widget_paint::WidgetPaintStyle {
            normal: palette,
            disabled: palette,
            active: palette,
            active_disabled: palette,
            border_width: 0,
            padding: self.padding()?,
            font_size: self.base_font_size,
            horizontal: crate::widget_paint::WidgetPaintAlignment::Start,
            vertical: crate::widget_paint::WidgetPaintAlignment::Start,
            missing_glyphs: self.services.missing_glyphs,
            kerning: crate::text_run::TextKerningPolicy::Disabled,
        };
        if let Some(rich) = &self.rich {
            let placement = self.rich_placement(rich)?;
            let (text, linear) = self.rich_fills(rich, &placement)?;
            let geometry = if self.source.links.is_empty() {
                None
            } else {
                self.rich_link_regions(&placement)
                    .ok()
                    .map(|regions| self.geometry(regions))
            };
            self.paint_frame(draw, bounds, &text, linear)?;
            self.label.inner.link_geometry.replace(geometry);
            return Ok(());
        }
        // Keep logical outlines, never a clipped bitmap. A new damage clip can
        // expose different glyphs. Selection and links depend on live input.
        let widget = self.label.widget();
        let reusable = !self.source.selectable && self.source.links.is_empty();
        if reusable {
            let cached = self.label.inner.layouts.borrow().paint.clone();
            if let Some(last) = cached {
                if Rc::ptr_eq(&last.source, &self.source)
                    && Rc::ptr_eq(&last.services, &self.services)
                    && Arc::ptr_eq(&last.font, &self.font)
                    && Arc::ptr_eq(&last.base_font, &self.base_font)
                    && last.bounds == bounds
                    && last.baseline == widget.allocated_baseline()
                    && last.direction == widget.direction()
                    && last.flags == widget.get_state_flags()
                    && last.scale == draw.context.device_scale()
                    && last.description == self.base_font_description
                    && last.css == css
                {
                    return self.paint_frame(draw, bounds, &last.fills, last.linear);
                }
            }
        }
        let painted = crate::widget_paint::WidgetPaintSnapshot::capture_label_with_direction(
            &self.label,
            bounds,
            widget.direction(),
        )
        .map_err(stage("paint capture"))?
        .with_label_baseline(if self.source.effective_angle() == 0.0 {
            widget.allocated_baseline()
        } else {
            crate::widget_layout::NO_WIDGET_BASELINE
        })
        .with_label_font_description(&self.base_font_description)
        .map_err(stage("paint font description"))?
        .paint_label_shaped_with_selection(
            self.font.clone(),
            style,
            self.services.flatten,
            self.direction,
            &self.services.shaping,
            0.0,
            self.selection_policy()?,
        )
        .map_err(stage("text paint"))?;
        let mut text = Vec::with_capacity(painted.fills().len());
        for (index, fill) in painted.fills().iter().enumerate() {
            text.push(VectorClippedFill {
                fill: fill.clone(),
                clip: painted
                    .clips()
                    .and_then(|clips| clips.get(index))
                    .copied()
                    .flatten(),
            });
        }
        let linear = painted.requires_linear_samples();
        self.paint_frame(draw, bounds, &text, linear)?;
        if reusable {
            self.label.inner.layouts.borrow_mut().paint = Some(Rc::new(PaintedLabel {
                source: self.source.clone(),
                services: self.services.clone(),
                font: self.font.clone(),
                base_font: self.base_font.clone(),
                description: self.base_font_description.clone(),
                css,
                bounds,
                baseline: widget.allocated_baseline(),
                direction: widget.direction(),
                scale: draw.context.device_scale(),
                flags: widget.get_state_flags(),
                fills: text,
                linear,
            }));
        }
        // Painted geometry also serves pointer hits until the snapshot or allocation changes.
        let geometry = if self.source.links.is_empty() {
            None
        } else {
            self.link_regions(painted.shaped_text_layout())
                .ok()
                .map(|regions| self.geometry(regions))
        };
        self.label.inner.link_geometry.replace(geometry);
        Ok(())
    }
}

// Pango constants for attributed Label rendering: GTK's padding added to rotated ellipsized
// requisitions off right angles, fallback underline thickness per em, strikethrough height per em.
const ROTATION_ELLIPSIZE_PADDING: f64 = 2.0;
const FALLBACK_UNDERLINE_EMS: f64 = 14.0;
const FALLBACK_STRIKETHROUGH_EMS: f64 = 4.0;
const RIGHT_ANGLE_TOLERANCE: f64 = 0.01;

/// Display text cut at every attribute edge: each interval keeps its resolved values and one
/// itemization span (font, em size, shaping, rise); mnemonic characters get low underlines.
struct LabelRichText {
    font_map: crate::font_chooser::FontMap,
    intervals: Vec<(
        std::ops::Range<usize>,
        crate::text_attributes::TextAttributesValues,
    )>,
    spans: Vec<crate::text_layout::ItemizedTextSpan>,
    controls: crate::text_layout::ItemizedControlPolicy,
}

impl LabelRichText {
    fn new(
        label: &Label,
        source: &LabelSnapshot,
        description: &crate::text_attributes::TextFontDescription,
        base_font_size: f64,
        font_map: crate::font_chooser::FontMap,
        services: &LabelRenderServices,
    ) -> Result<Self, LabelRenderError> {
        use crate::text_attributes::{TextAttributeKey, TextAttributesValues, TextUnderline};
        let text: &str = &source.text;
        let css = label
            .widget()
            .get_style_context()
            .ok()
            .and_then(|context| context.capture().ok())
            .and_then(|capture| capture.computed().text_attributes());
        let attributes = source.styled_attributes(css.as_ref());
        let entries = attributes.as_ref().map_or(&[][..], |list| list.entries());
        let invalid = || LabelRenderError::UnsupportedPolicy("attribute range outside UTF-8");
        let mut cuts = vec![0, text.len()];
        let mut styles = Vec::new();
        for entry in entries {
            let start = entry.start_byte.min(text.len());
            let end = entry.end_byte.min(text.len());
            if start >= end {
                continue;
            }
            if !text.is_char_boundary(start) || !text.is_char_boundary(end) {
                return Err(invalid());
            }
            cuts.extend([start, end]);
            styles.push((start..end, Rc::new(entry.style.clone())));
        }
        let mnemonic_visible = label.mnemonics_visible()
            && label.widget().setting_boolean("gtk-enable-mnemonics", true)
            && label.widget().is_effectively_sensitive();
        let mut mnemonic_bytes = Vec::new();
        if mnemonic_visible {
            let scalar_bytes: Vec<_> = text
                .char_indices()
                .map(|(byte, character)| byte..byte + character.len_utf8())
                .collect();
            for position in source.underline_positions.iter() {
                if let Some(bytes) = scalar_bytes.get(*position) {
                    cuts.extend([bytes.start, bytes.end]);
                    mnemonic_bytes.push(bytes.clone());
                }
            }
        }
        cuts.sort_unstable();
        cuts.dedup();
        let base = TextAttributesValues {
            font: Some(description.clone()),
            ..TextAttributesValues::default()
        };
        let mut intervals = Vec::new();
        let mut spans = Vec::new();
        for pair in cuts.windows(2) {
            let bytes = pair[0]..pair[1];
            let active: Vec<_> = styles
                .iter()
                .filter(|(range, _)| range.start <= bytes.start && range.end >= bytes.end)
                .map(|(_, style)| style.clone())
                .collect();
            let mut values = crate::text_attributes::resolve_text_attributes(&base, &active)
                .map_err(stage("text attributes"))?;
            if mnemonic_bytes.contains(&bytes) {
                values.underline = TextUnderline::Low;
            }
            let size_set = active
                .iter()
                .any(|style| style.is_set(TextAttributeKey::Size));
            let font_size =
                crate::widget_paint::label_paint_font_size(base_font_size, &values, size_set)
                    .map_err(stage("attribute font size"))?;
            spans.push(crate::text_layout::ItemizedTextSpan {
                bytes: bytes.clone(),
                description: values.font.clone().unwrap_or_else(|| description.clone()),
                font_size,
                configuration: values.shaping_configuration(&services.shaping),
                rise: f64::from(values.rise) / f64::from(crate::text_attributes::TEXT_FONT_SCALE),
            });
            intervals.push((bytes, values));
        }
        if text.is_empty() {
            spans.clear();
            intervals.clear();
        }
        let controls =
            label_control_policy(source, description, base_font_size, &font_map, services)?;
        Ok(Self {
            font_map,
            intervals,
            spans,
            controls,
        })
    }

    fn values_at(&self, byte: usize) -> Option<&crate::text_attributes::TextAttributesValues> {
        let index = self
            .intervals
            .partition_point(|(bytes, _)| bytes.end <= byte)
            .min(self.intervals.len().checked_sub(1)?);
        self.intervals.get(index).map(|(_, values)| values)
    }
}

// GTK leaves Pango's default tab stops (eight spaces of the label font); control scalars, and
// separators in single line mode, draw as hex boxes in the monospace mini font or label font.
fn label_control_policy(
    source: &LabelSnapshot,
    description: &crate::text_attributes::TextFontDescription,
    font_size: f64,
    font_map: &crate::font_chooser::FontMap,
    services: &LabelRenderServices,
) -> Result<crate::text_layout::ItemizedControlPolicy, LabelRenderError> {
    let mut controls = crate::text_layout::ItemizedControlPolicy::default();
    let tabs = source.text.contains('\t');
    let boxes = label_shows_separator_boxes(source);
    let boxed_controls = source.text.contains(crate::text_run::is_boxed_control);
    if !tabs && !boxes && !boxed_controls {
        return Ok(controls);
    }
    let font = font_map
        .resolve(description)
        .map_err(stage("font catalog"))?
        .font();
    if tabs {
        controls.tabs = Some(
            crate::text_layout::TextTabStops::default_for_font(
                &font,
                font_size,
                services.missing_glyphs,
                &services.shaping,
            )
            .map_err(stage("tab stops"))?,
        );
    }
    if boxes || boxed_controls {
        let monospace = crate::text_attributes::TextFontDescription {
            family: Some(crate::text_run::HEX_BOX_MONOSPACE_FAMILY.to_owned()),
            ..description.clone()
        };
        let mini = font_map
            .resolve(&monospace)
            .map_or_else(|_| font.clone(), |face| face.font());
        let metrics = Arc::new(
            crate::text_run::TextHexBoxMetrics::new(
                &font,
                font_size,
                mini,
                services.shaping.raster,
            )
            .map_err(stage("hex box metrics"))?,
        );
        controls.control_boxes = boxed_controls.then(|| metrics.clone());
        controls.separator_boxes = boxes.then_some(metrics);
    }
    Ok(controls)
}

// Pango fallback decoration metrics for fonts without post/OS2 values, replaced per font.
fn label_decorations(
    font: &crate::font::Font,
    font_size: f64,
    values: &crate::text_attributes::TextAttributesValues,
) -> Result<crate::text_attributes::TextDecorationMetrics, LabelRenderError> {
    let thickness = (font_size / FALLBACK_UNDERLINE_EMS).max(f64::MIN_POSITIVE);
    crate::text_attributes::TextDecorationMetrics::new(
        thickness,
        thickness,
        -font_size / FALLBACK_STRIKETHROUGH_EMS,
        thickness,
    )
    .and_then(|fallback| {
        fallback.for_font(
            font,
            font_size,
            values.underline != crate::text_attributes::TextUnderline::None,
            values.strikethrough,
        )
    })
    .map_err(stage("decoration metrics"))
}

fn label_rectangle(
    [x, y, width, height]: [f64; 4],
    color: crate::color::ProfiledColor,
    flatten: crate::vector_path::FlattenOptions,
) -> Result<crate::vector_render::VectorFill, LabelRenderError> {
    use crate::vector_path::{PathBuilder, PathCommand, PathFillRule, PathPoint};
    let point = |x, y| PathPoint::new(x, y).map_err(stage("rectangle geometry"));
    let mut path = PathBuilder::new();
    for command in [
        PathCommand::Move(point(x, y)?),
        PathCommand::Line(point(x + width, y)?),
        PathCommand::Line(point(x + width, y + height)?),
        PathCommand::Line(point(x, y + height)?),
        PathCommand::Close,
    ] {
        path.push(command).map_err(stage("rectangle geometry"))?;
    }
    Ok(crate::vector_render::VectorFill {
        path: Arc::new(
            path.snapshot()
                .flatten(flatten)
                .map_err(stage("rectangle geometry"))?,
        ),
        color,
        rule: PathFillRule::NonZero,
    })
}

// A laid-out attributed Label in its own coordinates and the transform placing it on the device.
struct LabelRichPlacement {
    layout: crate::text_layout::ItemizedTextLayout,
    transform: crate::vector_transform::VectorTransform,
    origin: (i32, i32),
}

impl LabelRender {
    fn rich_alignment(&self) -> crate::text_layout::TextLineAlignment {
        use crate::text_layout::TextLineAlignment;
        let rtl = self.label.widget().direction()
            == crate::widget_layout::WidgetLayoutDirection::RightToLeft;
        match self.source.justification {
            LabelJustification::Center => TextLineAlignment::Center,
            LabelJustification::Right if !rtl => TextLineAlignment::End,
            LabelJustification::Left | LabelJustification::Fill if rtl => TextLineAlignment::End,
            _ => TextLineAlignment::Start,
        }
    }

    /// Attributed Pango layout at a wrap or ellipsis width; the paragraph base direction comes
    /// from its first strong character with the widget direction as fallback, as auto-dir does.
    fn rich_layout(
        &self,
        rich: &LabelRichText,
        width: Option<f64>,
    ) -> Result<crate::text_layout::ItemizedTextLayout, LabelRenderError> {
        use crate::text_layout::ShapedTextWrapMode;
        let flexible = self.source.wrap || self.source.ellipsize != TextEllipsizeMode::None;
        let origin =
            crate::vector_path::PathPoint::new(0.0, 0.0).map_err(stage("layout origin"))?;
        let mut options =
            crate::text_layout::ItemizedTextLineOptions::new(origin, self.base_font_size);
        options.fallback_direction = match self.label.widget().direction() {
            crate::widget_layout::WidgetLayoutDirection::LeftToRight => {
                crate::text_bidi::TextBidiDirection::LeftToRight
            }
            crate::widget_layout::WidgetLayoutDirection::RightToLeft => {
                crate::text_bidi::TextBidiDirection::RightToLeft
            }
        };
        options.missing_glyphs = self.services.missing_glyphs;
        options.width = width.filter(|_| flexible).map(|width| width.max(0.0));
        options.alignment = self.rich_alignment();
        let wrap = match self.source.wrap_mode {
            _ if !self.source.wrap || options.width.is_none() => ShapedTextWrapMode::None,
            LabelWrapMode::Word => ShapedTextWrapMode::Word,
            LabelWrapMode::Character => ShapedTextWrapMode::Cluster,
            LabelWrapMode::WordCharacter => ShapedTextWrapMode::WordCluster,
        };
        let ellipsis = (options.width.is_some()
            && self.source.ellipsize != TextEllipsizeMode::None)
            .then(|| {
                label_ellipsis_options(self.source.wrap, self.source.lines, self.source.ellipsize)
            });
        let layout = crate::text_layout::ItemizedTextLayout::from_attributed_text_with_controls(
            &rich.font_map,
            &self.base_font_description,
            &self.source.text,
            &rich.spans,
            options,
            0.0,
            wrap,
            ellipsis,
            &self.services.shaping,
            rich.controls.clone(),
        )
        .map_err(stage("attributed layout"))?;
        if self.source.justification == LabelJustification::Fill {
            return layout.justified().map_err(stage("fill justification"));
        }
        Ok(layout)
    }

    // Logical layout rectangle (x, width, height) as pango_layout_get_extents reports it.
    fn rich_extents(layout: &crate::text_layout::ItemizedTextLayout) -> [f64; 3] {
        let left = layout
            .lines()
            .iter()
            .filter_map(|line| {
                line.body
                    .parts()
                    .first()
                    .map(|part| part.run.options().baseline.x() + part.pen_span[0])
            })
            .fold(f64::INFINITY, f64::min);
        let left = if left.is_finite() { left } else { 0.0 };
        [left, layout.width(), layout.height()]
    }

    fn rich_measure(
        &self,
        rich: &LabelRichText,
        axis: WidgetLayoutAxis,
        for_size: i32,
    ) -> Result<(crate::widget_layout::WidgetAxisSize, i32), LabelRenderError> {
        let [left, top, right, bottom] = self.insets()?;
        let overflow = || LabelRenderError::Overflow;
        // A vertical request at a supplied wrap width never needs the
        // natural width. Avoid shaping the paragraph and metric samples twice.
        let horizontal = || {
            let flexible = self.source.wrap || self.source.ellipsize != TextEllipsizeMode::None;
            let metrics =
                if self.source.width_chars > 0 || (flexible && self.source.max_width_chars > 0) {
                    LabelWidthMetrics::from_font(
                        self.base_font.clone(),
                        self.base_font_size,
                        &self.services.shaping,
                        self.services.missing_glyphs,
                    )?
                } else {
                    LabelWidthMetrics {
                        approximate_character_width: 0.0,
                        approximate_digit_width: 0.0,
                    }
                };
            self.label
                .horizontal_request(metrics, |width| -> Result<f64, LabelRenderError> {
                    Ok(self.rich_layout(rich, width)?.width())
                })
                .map_err(stage("horizontal request"))
        };
        let css = self.style.computed();
        let angle = self.source.effective_angle();
        let (css_minimum, insets) = match axis {
            WidgetLayoutAxis::Horizontal => (css.minimum_width, left.checked_add(right)),
            WidgetLayoutAxis::Vertical => (css.minimum_height, top.checked_add(bottom)),
        };
        let insets = insets.ok_or_else(overflow)?;
        let size = |value: f64| -> Result<i32, LabelRenderError> {
            i32::try_from(label_render_pixels(value)?.max(css_minimum))
                .ok()
                .and_then(|value| value.checked_add(insets))
                .ok_or_else(overflow)
        };
        let pair = |minimum: f64, natural: f64| -> Result<_, LabelRenderError> {
            Ok(crate::widget_layout::WidgetAxisSize {
                minimum: size(minimum)?,
                natural: size(natural)?,
            })
        };
        if angle != 0.0 {
            let quarter = matches!(angle, 90.0 | 270.0);
            if self.source.wrap && quarter && axis == WidgetLayoutAxis::Horizontal && for_size >= 0
            {
                let available = for_size.saturating_sub(top).saturating_sub(bottom).max(1);
                let height = self.rich_layout(rich, Some(f64::from(available)))?.height();
                return Ok((
                    pair(height, height)?,
                    crate::widget_layout::NO_WIDGET_BASELINE,
                ));
            }
            let horizontal = horizontal()?;
            let rectangle = |width: u32| -> Result<(f64, f64), LabelRenderError> {
                let height = self.rich_layout(rich, Some(f64::from(width)))?.height();
                let (mut x, mut y) = self
                    .source
                    .rotated_extents(f64::from(width), height)
                    .map_err(stage("rotated extents"))?;
                if self.source.ellipsize != TextEllipsizeMode::None
                    && !matches!(angle, 90.0 | 180.0 | 270.0)
                {
                    x += ROTATION_ELLIPSIZE_PADDING * 2.0;
                    y += ROTATION_ELLIPSIZE_PADDING * 2.0;
                }
                Ok((x, y))
            };
            let minimum = rectangle(horizontal.minimum())?;
            let natural = rectangle(horizontal.natural())?;
            let request = match axis {
                WidgetLayoutAxis::Horizontal => pair(minimum.0, natural.0)?,
                WidgetLayoutAxis::Vertical => pair(minimum.1, natural.1)?,
            };
            return Ok((request, crate::widget_layout::NO_WIDGET_BASELINE));
        }
        match axis {
            WidgetLayoutAxis::Horizontal => {
                let horizontal = horizontal()?;
                Ok((
                    pair(
                        f64::from(horizontal.minimum()),
                        f64::from(horizontal.natural()),
                    )?,
                    -1,
                ))
            }
            WidgetLayoutAxis::Vertical => {
                let flexible = self.source.wrap || self.source.ellipsize != TextEllipsizeMode::None;
                let width = if !flexible {
                    None
                } else if for_size >= 0 {
                    Some(f64::from(
                        for_size.saturating_sub(left).saturating_sub(right).max(0),
                    ))
                } else {
                    Some(f64::from(horizontal()?.natural()))
                };
                let layout = self.rich_layout(rich, width)?;
                let ascent = layout
                    .lines()
                    .first()
                    .map_or(0.0, |line| line.body.line_metrics().ascent);
                let baseline = label_render_pixels(ascent.floor())?
                    .checked_add(top as u32)
                    .and_then(|value| i32::try_from(value).ok())
                    .ok_or_else(overflow)?;
                let height = layout.height();
                Ok((pair(height, height)?, baseline))
            }
        }
    }

    // GTK gtk_label_update_layout_width for a rotated context: the wrap width that keeps the
    // rotated block inside the content allocation.
    fn rotated_wrap_width(
        &self,
        rich: &LabelRichText,
        content: crate::geometry::PixelRect,
    ) -> Result<Option<f64>, LabelRenderError> {
        let width = f64::from(content.width());
        let height = f64::from(content.height());
        let radians = self.source.effective_angle().to_radians();
        let (dy, dx) = radians.sin_cos();
        let natural = self.rich_layout(rich, None)?.width();
        if dy.abs() < RIGHT_ANGLE_TOLERANCE {
            return Ok((natural > width).then_some(width));
        }
        if dx.abs() < RIGHT_ANGLE_TOLERANCE {
            return Ok((natural > height).then_some(height));
        }
        let mut x0 = width / 2.0;
        let mut y0 = x0 * dy / dx;
        let vertical = y0.abs() > height / 2.0;
        if vertical {
            y0 = height / 2.0;
            x0 = y0 * dx / dy;
        }
        let length = 2.0 * x0.hypot(y0);
        let cy = self.rich_layout(rich, Some(length.round()))?.height();
        let x1 = dy * cy / 2.0;
        let y1 = -dx * cy / 2.0;
        if vertical {
            y0 = height / 2.0 + y1 - y0;
            x0 = -y0 * dx / dy;
        } else {
            x0 = width / 2.0 + x1 - x0;
            y0 = -x0 * dy / dx;
        }
        Ok(Some((length - x0.hypot(y0) * 2.0).round().max(0.0)))
    }

    /// Layout at the allocation and its device placement as GTK get_layout_location: baseline or
    /// floor-snapped alignment, top-anchored multiline overflow, rotated logical rectangle.
    fn rich_placement(&self, rich: &LabelRichText) -> Result<LabelRichPlacement, LabelRenderError> {
        use crate::vector_transform::VectorTransform;
        let (bounds, content) = self.content()?;
        let angle = self.source.effective_angle();
        let width = if angle == 0.0 {
            Some(f64::from(content.width()))
        } else {
            self.rotated_wrap_width(rich, content)?
        };
        let layout = self.rich_layout(rich, width)?;
        let [logical_x, logical_width, logical_height] = Self::rich_extents(&layout);
        let xalign = match self.label.widget().direction() {
            crate::widget_layout::WidgetLayoutDirection::LeftToRight => {
                f64::from(self.source.xalign)
            }
            crate::widget_layout::WidgetLayoutDirection::RightToLeft => {
                1.0 - f64::from(self.source.xalign)
            }
        };
        let yalign = f64::from(self.source.yalign);
        let multiline = layout.lines().len() > 1;
        let transform_error = stage("label transform");
        let (transform, low) = if angle == 0.0 {
            (
                VectorTransform::translation(0.0, 0.0).map_err(transform_error)?,
                [logical_x, 0.0],
            )
        } else {
            let rotation = match angle {
                90.0 => VectorTransform::new(0.0, 1.0, -1.0, 0.0, 0.0, 0.0),
                180.0 => VectorTransform::new(-1.0, 0.0, 0.0, -1.0, 0.0, 0.0),
                270.0 => VectorTransform::new(0.0, -1.0, 1.0, 0.0, 0.0, 0.0),
                angle => VectorTransform::rotation(-angle.to_radians()),
            }
            .map_err(stage("label rotation"))?;
            let mut low = [f64::INFINITY; 2];
            for (x, y) in [
                (logical_x, 0.0),
                (logical_x + logical_width, 0.0),
                (logical_x, logical_height),
                (logical_x + logical_width, logical_height),
            ] {
                let point = rotation
                    .apply(crate::vector_path::PathPoint::new(x, y).map_err(stage("rotation"))?)
                    .map_err(stage("rotation"))?;
                low = [low[0].min(point.x()), low[1].min(point.y())];
            }
            (rotation, low)
        };
        let (extent_width, extent_height) = if angle == 0.0 {
            (logical_width, logical_height)
        } else {
            self.source
                .rotated_extents(logical_width, logical_height)
                .map_err(stage("rotated extents"))?
        };
        let x = (content.x() as f64 + (f64::from(content.width()) - extent_width) * xalign
            - low[0])
            .floor();
        let baseline = self.label.widget().allocated_baseline();
        let y = if angle == 0.0 && baseline >= 0 {
            let ascent = layout
                .lines()
                .first()
                .map_or(0.0, |line| line.body.line_metrics().ascent);
            (bounds.y() as f64 + f64::from(baseline) - ascent).floor()
        } else {
            let slack = (f64::from(content.height()) - extent_height) * yalign;
            let slack = if multiline { slack.max(0.0) } else { slack };
            (content.y() as f64 + slack).floor() - low[1]
        };
        let transform = transform
            .then(VectorTransform::translation(x, y).map_err(stage("label translation"))?)
            .map_err(stage("label translation"))?;
        let pixel = |value: f64| {
            (value.is_finite() && value.abs() <= f64::from(i32::MAX))
                .then_some(value as i32)
                .ok_or(LabelRenderError::Overflow)
        };
        Ok(LabelRichPlacement {
            layout,
            transform,
            origin: (pixel(x)?, pixel(y)?),
        })
    }

    // Link byte ranges as device regions of the unrotated placed layout.
    fn rich_link_regions(
        &self,
        placement: &LabelRichPlacement,
    ) -> Result<Vec<(usize, crate::gdk_window::GdkWindowRegion)>, LabelRenderError> {
        use LabelRenderError::UnsupportedPolicy;
        if self.source.effective_angle() != 0.0 {
            return Err(UnsupportedPolicy("rotated hyperlink hit geometry"));
        }
        let (x, y) = placement.origin;
        let mut regions = Vec::with_capacity(self.source.links.len());
        for (index, link) in self.source.links.iter().enumerate() {
            let start = i32::try_from(link.bytes.start).map_err(|_| LabelRenderError::Overflow)?;
            let end = i32::try_from(link.bytes.end).map_err(|_| LabelRenderError::Overflow)?;
            let region = placement
                .layout
                .get_clip_region(x, y, &[start..end])
                .map_err(stage("hyperlink layout region"))?;
            regions.push((index, region));
        }
        Ok(regions)
    }

    /// Device fills: run backgrounds over line height, selection, glyphs, line-joined underlines,
    /// strikethroughs, then selected glyphs repainted clipped in the selection color.
    fn rich_fills(
        &self,
        rich: &LabelRichText,
        placement: &LabelRichPlacement,
    ) -> Result<(Vec<crate::vector_render::VectorClippedFill>, bool), LabelRenderError> {
        use crate::vector_render::{VectorClipRect, VectorClippedFill};
        let flatten = self.services.flatten;
        let foreground = self.style.computed().color;
        let layout = &placement.layout;
        let mut backgrounds = Vec::new();
        let mut glyphs = Vec::new();
        let mut decorations = Vec::new();
        let mut selected_glyphs = Vec::new();
        let policy = self.selection_policy()?;
        let selection = self.rich_selection(layout, placement.origin, policy)?;
        for line in layout.lines() {
            let body = &line.body;
            let offset = line.source.start - body.paragraph_byte_range().start;
            let top = body.options().origin.y();
            let mut underline = crate::text_attributes::TextUnderlineLine::new();
            for part in body.parts() {
                let byte = offset + part.item.bytes.start;
                let values = rich.values_at(byte).cloned().unwrap_or_default();
                let color = values.foreground.unwrap_or(foreground);
                let baseline = part.run.options().baseline;
                let left = baseline.x() + part.pen_span[0];
                let width = part.pen_span[1] - part.pen_span[0];
                if let Some(background) = values.background {
                    backgrounds.push(label_rectangle(
                        [left, top, width, body.height()],
                        background,
                        flatten,
                    )?);
                }
                let fills = part
                    .run
                    .vector_fills(flatten, color)
                    .map_err(stage("glyph paint"))?;
                if let Some((_, selected)) = &selection {
                    selected_glyphs.extend(
                        part.run
                            .vector_fills(flatten, *selected)
                            .map_err(stage("selected glyph paint"))?,
                    );
                }
                glyphs.extend(fills);
                let font_size = part.run.options().font_size;
                let metrics = label_decorations(part.run.font(), font_size, &values)?;
                let ascent = f64::from(part.run.font().metrics().ascent) * font_size
                    / f64::from(part.run.font().units_per_em());
                let descent = f64::from(part.run.font().metrics().descent) * font_size
                    / f64::from(part.run.font().units_per_em());
                let bounds = crate::text_attributes::TextAttributeSpanBox {
                    x: left,
                    top: baseline.y() - ascent,
                    width,
                    height: ascent - descent,
                    baseline: baseline.y(),
                    ink: if values.underline == crate::text_attributes::TextUnderline::None {
                        None
                    } else {
                        part.run.ink_bounds().map_err(stage("underline ink"))?
                    },
                };
                underline
                    .push(&values, bounds, color, metrics, flatten, &mut decorations)
                    .map_err(stage("underline paint"))?;
                if values.strikethrough {
                    decorations.push(label_rectangle(
                        [
                            left,
                            baseline.y() + metrics.strikethrough_top,
                            width,
                            metrics.strikethrough_thickness,
                        ],
                        values.strikethrough_color.unwrap_or(color),
                        flatten,
                    )?);
                }
            }
            underline
                .finish(flatten, &mut decorations)
                .map_err(stage("underline paint"))?;
        }
        let transform = |fill: crate::vector_render::VectorFill| {
            fill.transformed(placement.transform)
                .map_err(stage("label transform"))
        };
        let mut out = Vec::new();
        for fill in backgrounds {
            out.push(VectorClippedFill {
                fill: transform(fill)?,
                clip: None,
            });
        }
        let mut linear = false;
        let mut clips = Vec::new();
        if let Some((region, _)) = &selection {
            let background = match policy {
                crate::widget_paint::WidgetLabelSelectionPolicy::Background(color)
                | crate::widget_paint::WidgetLabelSelectionPolicy::BackgroundAndForeground {
                    background: color,
                    ..
                } => Some(color),
                crate::widget_paint::WidgetLabelSelectionPolicy::Hidden => None,
            };
            for rectangle in region.rectangles() {
                if let Some(color) = background {
                    let fill = crate::widget_paint::rectangle_fill(*rectangle, color, flatten)
                        .map_err(stage("selection paint"))?;
                    out.push(VectorClippedFill { fill, clip: None });
                }
                clips.push(VectorClipRect::from_rect(*rectangle).map_err(stage("selection clip"))?);
            }
        }
        for fill in glyphs.into_iter().chain(decorations) {
            out.push(VectorClippedFill {
                fill: transform(fill)?,
                clip: None,
            });
        }
        if let Some((_, _)) = &selection {
            if matches!(
                policy,
                crate::widget_paint::WidgetLabelSelectionPolicy::BackgroundAndForeground { .. }
            ) {
                linear = true;
                for clip in &clips {
                    for fill in &selected_glyphs {
                        out.push(VectorClippedFill {
                            fill: transform(fill.clone())?,
                            clip: Some(*clip),
                        });
                    }
                }
            }
        }
        Ok((out, linear))
    }

    // GTK paints a selection with the label's selection CSS node in the widget state flags; an
    // explicit service policy other than Hidden overrides that node.
    fn selection_policy(
        &self,
    ) -> Result<crate::widget_paint::WidgetLabelSelectionPolicy, LabelRenderError> {
        use crate::widget_paint::WidgetLabelSelectionPolicy as Policy;
        let policy = self.services.selection;
        if policy != Policy::Hidden || !self.source.selectable || self.source.selection.is_empty() {
            return Ok(policy);
        }
        let widget = self.label.widget();
        let flags = crate::widget_path::WidgetPathState::from_bits(widget.get_state_flags().bits())
            .map_err(|_| LabelRenderError::UnsupportedPolicy("selection state flags"))?;
        let selected = widget
            .get_style_context()
            .map_err(stage("selection style context"))?
            .capture()
            .and_then(|capture| capture.child("selection", &[], flags))
            .map_err(stage("selection style"))?;
        let css = selected.computed();
        Ok(Policy::BackgroundAndForeground {
            background: css.background,
            foreground: css.color,
        })
    }

    // Grapheme clusters with their direction and hit region in widget-parent coordinates, as the
    // painted layout places them; clusters without ink area are omitted.
    fn cluster_regions(
        &self,
    ) -> Result<
        Vec<(
            std::ops::Range<usize>,
            bool,
            crate::gdk_window::GdkWindowRegion,
        )>,
        LabelRenderError,
    > {
        if self.source.effective_angle() != 0.0 {
            return Err(LabelRenderError::UnsupportedPolicy(
                "rotated selection hit geometry",
            ));
        }
        let text = &self.source.text;
        let cursor = crate::text_boundaries::TextCursorMap::for_gtk_text(text, usize::MAX)
            .map_err(stage("selection clusters"))?;
        let boundaries: Vec<usize> = cursor
            .boundaries()
            .iter()
            .map(|boundary| boundary.byte_offset)
            .collect();
        let placement = self
            .rich
            .as_ref()
            .map(|rich| self.rich_placement(rich))
            .transpose()?;
        let plain = match placement {
            Some(_) => None,
            None => Some(self.placed_layout()?),
        };
        let rtl = self.direction == crate::text_run::TextShapeDirection::RightToLeft;
        let mut clusters = Vec::new();
        for pair in boundaries.windows(2) {
            let range = i32::try_from(pair[0]).map_err(|_| LabelRenderError::Overflow)?
                ..i32::try_from(pair[1]).map_err(|_| LabelRenderError::Overflow)?;
            let (region, rtl) = match (&placement, &plain) {
                (Some(placement), _) => {
                    let (x, y) = placement.origin;
                    let region = placement
                        .layout
                        .get_clip_region(x, y, &[range])
                        .map_err(stage("selection hit region"))?;
                    (region, rich_byte_is_rtl(&placement.layout, pair[0]))
                }
                (None, Some(layout)) => (
                    layout
                        .get_source_clip_region(&[range])
                        .map_err(stage("selection hit region"))?,
                    rtl,
                ),
                (None, None) => return Err(LabelRenderError::Stale),
            };
            if !region.rectangles().is_empty() {
                clusters.push((pair[0]..pair[1], rtl, region));
            }
        }
        Ok(clusters)
    }

    // GTK get_layout_index: an allocation-relative point picks the nearest cluster and its leading
    // or trailing cursor position by the half it falls in; the result is a display scalar.
    fn scalar_at(&self, point: crate::gdk_event::GdkEventPoint) -> Result<usize, LabelRenderError> {
        let text = &self.source.text;
        if text.is_empty() {
            return Ok(0);
        }
        let allocation = self.label.widget().allocation();
        let x = point.x + f64::from(allocation.x);
        let y = point.y + f64::from(allocation.y);
        let gap = |value: f64, low: i64, high: i64| {
            if value < low as f64 {
                low as f64 - value
            } else if value >= high as f64 {
                value - high as f64
            } else {
                0.0
            }
        };
        let mut best: Option<((f64, f64), usize)> = None;
        for (bytes, rtl, region) in self.cluster_regions()? {
            for rect in region.rectangles() {
                let key = (
                    gap(y, rect.y(), rect.bottom()),
                    gap(x, rect.x(), rect.right()),
                );
                if best.is_some_and(|(current, _)| current <= key) {
                    continue;
                }
                let center = (rect.x() + rect.right()) as f64 / 2.0;
                let trailing = if rtl { x < center } else { x >= center };
                let byte = if trailing { bytes.end } else { bytes.start };
                best = Some((key, byte));
            }
        }
        let byte = best.map_or(0, |(_, byte)| byte);
        Ok(text[..byte].chars().count())
    }

    // Display-scalar ranges collapsed into an ellipsis by the painted layout.
    fn omitted_scalars(&self) -> Result<Vec<std::ops::Range<usize>>, LabelRenderError> {
        let Some(rich) = &self.rich else {
            return Ok(Vec::new());
        };
        let placement = self.rich_placement(rich)?;
        let text = &self.source.text;
        let scalar = |byte: usize| text.get(..byte).map_or(0, |prefix| prefix.chars().count());
        let mut omitted = Vec::new();
        for line in placement.layout.lines() {
            let base = line.source.start - line.body.paragraph_byte_range().start;
            for part in line.body.parts().iter().filter(|part| part.ellipsis) {
                omitted
                    .push(scalar(base + part.item.bytes.start)..scalar(base + part.item.bytes.end));
            }
        }
        Ok(omitted)
    }

    // Source byte starts of the painted display lines.
    fn line_starts(&self) -> Result<Vec<usize>, LabelRenderError> {
        if let Some(rich) = &self.rich {
            let placement = self.rich_placement(rich)?;
            return Ok(placement
                .layout
                .lines()
                .iter()
                .map(|line| line.source.start)
                .collect());
        }
        let (layout, _) = self.located_layout()?;
        Ok(layout
            .lines()
            .iter()
            .map(|line| line.source_range().start)
            .collect())
    }

    // Selected byte range as a device region with the selected-text color, when the label is
    // selectable, the selection is nonempty and the policy paints it.
    fn rich_selection(
        &self,
        layout: &crate::text_layout::ItemizedTextLayout,
        (x, y): (i32, i32),
        policy: crate::widget_paint::WidgetLabelSelectionPolicy,
    ) -> Result<
        Option<(
            crate::gdk_window::GdkWindowRegion,
            crate::color::ProfiledColor,
        )>,
        LabelRenderError,
    > {
        let selection = self.source.selection;
        if !self.source.selectable || selection.is_empty() {
            return Ok(None);
        }
        let foreground = match policy {
            crate::widget_paint::WidgetLabelSelectionPolicy::Hidden => return Ok(None),
            crate::widget_paint::WidgetLabelSelectionPolicy::Background(_) => {
                self.style.computed().color
            }
            crate::widget_paint::WidgetLabelSelectionPolicy::BackgroundAndForeground {
                foreground,
                ..
            } => foreground,
        };
        let text = layout.text();
        let byte = |scalar: usize| {
            text.char_indices()
                .nth(scalar)
                .map_or(text.len(), |(byte, _)| byte)
        };
        let bounds = selection.bounds();
        let range = i32::try_from(byte(bounds.start)).map_err(|_| LabelRenderError::Overflow)?
            ..i32::try_from(byte(bounds.end)).map_err(|_| LabelRenderError::Overflow)?;
        let region = layout
            .get_clip_region(x, y, &[range])
            .map_err(stage("selection region"))?;
        Ok(Some((region, foreground)))
    }
}

// Whether the itemized part holding a layout byte runs right to left (odd bidi level).
fn rich_byte_is_rtl(layout: &crate::text_layout::ItemizedTextLayout, byte: usize) -> bool {
    layout.lines().iter().any(|line| {
        let base = line.source.start - line.body.paragraph_byte_range().start;
        line.body.parts().iter().any(|part| {
            let bytes = base + part.item.bytes.start..base + part.item.bytes.end;
            bytes.contains(&byte) && part.item.level % 2 != 0
        })
    })
}

// The single-run widget text renderer shapes one script/direction at a time: the bidi authority
// refuses required itemization rather than treating mixed runs as one.
pub(crate) fn widget_text_render_direction(
    text: &str,
    fallback: crate::widget_layout::WidgetLayoutDirection,
) -> Result<crate::text_run::TextShapeDirection, LabelRenderError> {
    use crate::text_bidi::{BidiClass, TextBidiDirection, TextBidiParagraph, bidi_class};
    use LabelRenderError::UnsupportedPolicy;
    let fallback = match fallback {
        crate::widget_layout::WidgetLayoutDirection::LeftToRight => TextBidiDirection::LeftToRight,
        crate::widget_layout::WidgetLayoutDirection::RightToLeft => TextBidiDirection::RightToLeft,
    };
    let mut selected = None;
    for paragraph in text
        .split(['\r', '\n', '\u{2028}', '\u{2029}'])
        .filter(|text| !text.is_empty())
    {
        if paragraph.chars().any(|character| {
            matches!(
                bidi_class(character),
                BidiClass::Lre
                    | BidiClass::Rle
                    | BidiClass::Lro
                    | BidiClass::Rlo
                    | BidiClass::Pdf
                    | BidiClass::Lri
                    | BidiClass::Rli
                    | BidiClass::Fsi
                    | BidiClass::Pdi
            )
        }) {
            return Err(UnsupportedPolicy("bidi control itemization"));
        }
        let direction = paragraph
            .chars()
            .find_map(|character| bidi_class(character).strong_direction())
            .unwrap_or(fallback);
        let resolved = TextBidiParagraph::resolve(paragraph, Some(direction))
            .map_err(stage("bidi admission"))?;
        let expected = match direction {
            TextBidiDirection::LeftToRight => 0,
            TextBidiDirection::RightToLeft => 1,
        };
        if resolved
            .shaping_levels()
            .iter()
            .any(|level| *level != expected)
            || selected.is_some_and(|previous| previous != direction)
        {
            return Err(UnsupportedPolicy("mixed visual-run itemization"));
        }
        selected = Some(direction);
    }
    Ok(match selected.unwrap_or(fallback) {
        TextBidiDirection::LeftToRight => crate::text_run::TextShapeDirection::LeftToRight,
        TextBidiDirection::RightToLeft => crate::text_run::TextShapeDirection::RightToLeft,
    })
}

const LABEL_KEY_LEFT: u32 = 0xff51;
const LABEL_KEY_RIGHT: u32 = 0xff53;
const LABEL_KEY_HOME: u32 = 0xff50;
const LABEL_KEY_END: u32 = 0xff57;
const LABEL_KEY_KP_LEFT: u32 = 0xff96;
const LABEL_KEY_KP_RIGHT: u32 = 0xff98;
const LABEL_KEY_KP_HOME: u32 = 0xff95;
const LABEL_KEY_KP_END: u32 = 0xff9c;
const LABEL_KEY_A: u32 = 0x61;
const LABEL_KEY_B: u32 = 0x62;
const LABEL_KEY_C: u32 = 0x63;
const LABEL_KEY_F: u32 = 0x66;
const LABEL_KEY_SLASH: u32 = 0x2f;
const LABEL_KEY_BACKSLASH: u32 = 0x5c;

// GTK3.24.52 GtkLabel class key bindings for a lower-case keyval and modifier mask. Every
// move-cursor binding also exists with Shift added, which extends the selection.
fn label_key_bindings(keyval: u32, modifiers: u32) -> Vec<LabelAction> {
    use crate::accelerator::{ACCEL_ALT, ACCEL_CONTROL, ACCEL_SHIFT};
    use crate::entry::EntryMovementStep as Step;
    let cursor = |step, count, extend| {
        LabelAction::MoveCursor(LabelSelectionAction::Cursor {
            step,
            count,
            extend,
        })
    };
    match (keyval, modifiers) {
        (LABEL_KEY_A, ACCEL_CONTROL) | (LABEL_KEY_SLASH, ACCEL_CONTROL) => {
            return vec![
                cursor(Step::ParagraphEnds, -1, false),
                cursor(Step::ParagraphEnds, 1, true),
            ];
        }
        (LABEL_KEY_A, mask) if mask == ACCEL_CONTROL | ACCEL_SHIFT => {
            return vec![cursor(Step::ParagraphEnds, 0, false)];
        }
        (LABEL_KEY_BACKSLASH, ACCEL_CONTROL) => {
            return vec![cursor(Step::ParagraphEnds, 0, false)];
        }
        (LABEL_KEY_C, ACCEL_CONTROL) => return vec![LabelAction::CopyClipboard],
        (key, 0) if LABEL_ACTIVATE_LINK_KEYS.contains(&key) => {
            return vec![LabelAction::ActivateCurrentLink];
        }
        _ => {}
    }
    let extend = modifiers & ACCEL_SHIFT != 0;
    let binding = match (keyval, modifiers & !ACCEL_SHIFT) {
        (LABEL_KEY_RIGHT | LABEL_KEY_KP_RIGHT, 0) => (Step::VisualPositions, 1),
        (LABEL_KEY_LEFT | LABEL_KEY_KP_LEFT, 0) => (Step::VisualPositions, -1),
        (LABEL_KEY_F, ACCEL_CONTROL) => (Step::LogicalPositions, 1),
        (LABEL_KEY_B, ACCEL_CONTROL) => (Step::LogicalPositions, -1),
        (LABEL_KEY_RIGHT | LABEL_KEY_KP_RIGHT, ACCEL_CONTROL) => (Step::Words, 1),
        (LABEL_KEY_LEFT | LABEL_KEY_KP_LEFT, ACCEL_CONTROL) => (Step::Words, -1),
        (LABEL_KEY_F, ACCEL_ALT) => (Step::Words, 1),
        (LABEL_KEY_B, ACCEL_ALT) => (Step::Words, -1),
        (LABEL_KEY_HOME | LABEL_KEY_KP_HOME, 0) => (Step::DisplayLineEnds, -1),
        (LABEL_KEY_END | LABEL_KEY_KP_END, 0) => (Step::DisplayLineEnds, 1),
        (LABEL_KEY_HOME | LABEL_KEY_KP_HOME, ACCEL_CONTROL) => (Step::BufferEnds, -1),
        (LABEL_KEY_END | LABEL_KEY_KP_END, ACCEL_CONTROL) => (Step::BufferEnds, 1),
        _ => return Vec::new(),
    };
    vec![cursor(binding.0, binding.1, extend)]
}

// GTK selection constants: the PRIMARY selection, the select-on-focus setting and click counts.
const LABEL_PRIMARY_SELECTION: &str = "PRIMARY";
const LABEL_SELECT_ON_FOCUS_SETTING: &str = "gtk-label-select-on-focus";
const LABEL_WORD_PRESS: u32 = 2;
const LABEL_ALL_PRESS: u32 = 3;

// GtkLabelSelectionInfo pointer state: word-drag mode, a press inside the selection that may
// still collapse it on release, the focus grab of a click, and that press's start point.
#[derive(Clone, Copy, Default)]
struct LabelPointerSelection {
    select_words: bool,
    in_drag: bool,
    in_click: bool,
    drag_start: crate::gdk_event::GdkEventPoint,
}

/// The exclusive drag and multipress gestures GTK attaches while a label is selectable or has
/// links; dropping them disconnects and detaches both.
struct LabelSelectionInput {
    drag: crate::gesture::GestureDrag,
    press: crate::gesture::GestureMultiPress,
    handlers: [HandlerId; 4],
}

impl Drop for LabelSelectionInput {
    fn drop(&mut self) {
        let [begin, update, pressed, released] = self.handlers;
        self.drag.disconnect(begin);
        self.drag.disconnect(update);
        self.press.disconnect(pressed);
        self.press.disconnect(released);
        let _ = self.drag.controller().detach();
        let _ = self.press.controller().detach();
    }
}

// PRIMARY owner payload identifying the claiming label.
struct LabelPrimaryOwner(WeakLabel);

struct LabelWidgetClass(Weak<LabelInner>);

impl LabelWidgetClass {
    fn label(&self) -> Option<Label> {
        self.0.upgrade().map(|inner| Label { inner })
    }

    // Failed measurement returns GTK's invalid -1 request; the cause stays in take_render_error.
    fn measure(
        &self,
        axis: WidgetLayoutAxis,
        for_size: i32,
    ) -> (crate::widget_layout::WidgetAxisSize, i32) {
        self.label()
            .and_then(|label| {
                label
                    .render_with(|render| render.measure(axis, for_size))
                    .ok()
            })
            .unwrap_or((
                crate::widget_layout::WidgetAxisSize {
                    minimum: -1,
                    natural: -1,
                },
                -1,
            ))
    }
}

impl WidgetClass for LabelWidgetClass {
    fn can_draw_directly(&self) -> bool {
        true
    }

    /// GObject dispose disconnects every handler: the action and link signals die with the
    /// label, also mid-emission.
    fn retire_signal_handlers(&self, _widget: &WidgetState) {
        if let Some(label) = self.label() {
            label.inner.actions.disconnect_all();
            label.inner.actions_after.disconnect_all();
            label.inner.activate_link.disconnect_all();
        }
    }

    fn query_tooltip(&self, query: &WidgetTooltipQuery) -> Result<bool, WidgetTooltipError> {
        let label = self.label().ok_or(WidgetTooltipError::Stale)?;
        let source = label.snapshot();
        let index = if source.links.is_empty() {
            None
        } else if query.keyboard {
            source.focus_link()
        } else {
            let point = crate::gdk_event::GdkEventPoint {
                x: f64::from(query.x),
                y: f64::from(query.y),
            };
            label
                .hit_link(point)
                .map_err(WidgetTooltipError::from_source)?
        };
        if let Some(title) = index.and_then(|index| source.links[index].title.as_deref()) {
            query
                .tooltip
                .set_markup(Some(title))
                .map_err(WidgetTooltipError::Content)?;
            return Ok(true);
        }
        query.widget.query_tooltip_default(query)
    }

    fn hierarchy_changed(&self, _event: &WidgetParentEvent) {
        if let Some(label) = self.label() {
            let _ = label.synchronize_mnemonic_registration();
        }
    }

    // GTK drag_data_get answers a selection drag with the selected display text.
    fn drag_data_get(&self, request: &WidgetDragDataRequest) {
        let Some(label) = self.label() else {
            return;
        };
        let Ok(Some(text)) = label.selected_text() else {
            return;
        };
        if let Ok(mut data) = request.data() {
            if data.set_text(&text).is_ok() {
                let _ = request.set_data(data);
            }
        }
    }

    fn destroy(&self, _widget: &WidgetState) {
        if let Some(label) = self.label() {
            label.inner.link_geometry.replace(None);
            label.clear_mnemonic_registration();
            let _ = label.link_mnemonic_widget(None);
        }
    }

    // GTK grab_focus: keyboard focus selects all under gtk-label-select-on-focus, or puts a
    // nonselectable label's cursor on its first unvisited link; a pointer click does neither.
    fn grab_focus(&self, widget: &WidgetState) -> Result<bool, WidgetError> {
        let acquired = widget.grab_focus_default()?;
        if let Some(label) = self.label().filter(|_| acquired) {
            let source = label.snapshot();
            let in_click = label.inner.pointer_selection.get().in_click;
            let result = if in_click || widget.is_destroyed() {
                Ok(())
            } else if source.selectable {
                if widget.setting_boolean(LABEL_SELECT_ON_FOCUS_SETTING, true) {
                    label.select_region(0, -1)
                } else {
                    Ok(())
                }
            } else {
                match source.links.iter().position(|link| !link.visited) {
                    Some(index) => label.set_link_cursor(index),
                    None => Ok(()),
                }
            };
            if let Err(error) = result {
                label.inner.action_error.replace(Some(error.into()));
            }
        }
        Ok(acquired)
    }

    fn motion_notify_event(&self, event: &WidgetEvent) -> bool {
        if let Some(label) = self.label() {
            if let Err(error) = label.track_link_pointer(&event.event) {
                label.inner.render_error.replace(Some(error));
            }
        }
        event.widget.button_event_default(event)
    }

    fn leave_notify_event(&self, event: &WidgetEvent) -> bool {
        if let Some(label) = self.label() {
            let source = label.snapshot();
            if !label.widget().is_destroyed() && (source.selectable || !source.links.is_empty()) {
                // GTK clears the active target on leave but retains its clicked
                // bit until release. URI queries must not fall back to focus.
                let mut pointer = label.inner.pointer.get();
                pointer.target = None;
                label.inner.pointer.set(pointer);
                let _ = label.widget().queue_draw();
            }
        }
        event.widget.button_event_default(event)
    }

    fn key_press_event(&self, event: &WidgetEvent) -> bool {
        use crate::accelerator::{
            ACCEL_ALT, ACCEL_CONTROL, ACCEL_HYPER, ACCEL_META, ACCEL_MOD4, ACCEL_SHIFT, ACCEL_SUPER,
        };
        if event.widget.key_event_default(event) {
            return true;
        }
        let modifiers = event.event.get_state().unwrap_or(0)
            & (ACCEL_SHIFT
                | ACCEL_CONTROL
                | ACCEL_ALT
                | ACCEL_MOD4
                | ACCEL_SUPER
                | ACCEL_HYPER
                | ACCEL_META);
        let Some(keyval) = event.event.get_keyval() else {
            return false;
        };
        let Some(label) = self.label() else {
            return false;
        };
        let actions = label_key_bindings(crate::keysym::lower_keyval(keyval), modifiers);
        if actions.is_empty() {
            return false;
        }
        for action in actions {
            if let Err(error) = label.emit_label_action(action) {
                label.inner.action_error.replace(Some(error));
            }
        }
        true
    }

    fn get_request_mode(&self, _widget: &WidgetState) -> crate::widget_layout::WidgetRequestMode {
        use crate::widget_layout::WidgetRequestMode;
        match self.label().map(|label| label.snapshot()) {
            Some(source) if source.wrap && matches!(source.angle, 90.0 | 270.0) => {
                WidgetRequestMode::WidthForHeight
            }
            Some(source) if source.wrap => WidgetRequestMode::HeightForWidth,
            _ => WidgetRequestMode::ConstantSize,
        }
    }

    fn get_preferred_width(&self, _widget: &WidgetState) -> crate::widget_layout::WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal, -1).0
    }

    fn get_preferred_height(&self, _widget: &WidgetState) -> crate::widget_layout::WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical, -1).0
    }

    fn get_preferred_width_for_height(
        &self,
        _widget: &WidgetState,
        height: i32,
    ) -> crate::widget_layout::WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal, height).0
    }

    fn get_preferred_height_for_width(
        &self,
        _widget: &WidgetState,
        width: i32,
    ) -> crate::widget_layout::WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical, width).0
    }

    fn has_baseline_support(&self, _widget: &WidgetState) -> bool {
        true
    }

    fn get_preferred_height_and_baseline_for_width(
        &self,
        _widget: &WidgetState,
        width: i32,
    ) -> (
        crate::widget_layout::WidgetAxisSize,
        crate::widget_layout::WidgetBaselines,
    ) {
        let (size, baseline) = self.measure(WidgetLayoutAxis::Vertical, width);
        let baselines = crate::widget_layout::WidgetBaselines {
            minimum: baseline,
            natural: baseline,
        };
        (size, baselines)
    }

    fn draw(&self, draw: &WidgetDraw) -> bool {
        let _ = self.draw_checked(draw);
        false
    }

    fn draw_checked(&self, draw: &WidgetDraw) -> Result<bool, WidgetClassError> {
        self.label()
            .ok_or(LabelRenderError::Stale)
            .and_then(|label| label.render_with(|render| render.draw(draw)))
            .map(|()| false)
            .map_err(|error| WidgetClassError::LabelRender(Box::new(error)))
    }
}

impl Label {
    // Resolve render state for one operation; a failure is kept for take_render_error.
    fn render_with<T>(
        &self,
        operation: impl FnOnce(&LabelRender) -> Result<T, LabelRenderError>,
    ) -> Result<T, LabelRenderError> {
        let result = LabelRender::new(self.clone()).and_then(|render| operation(&render));
        if let Err(error) = &result {
            self.inner.render_error.replace(Some(error.clone()));
        }
        result
    }

    // Raw layout extents for composed caption/accelerator consumers. CSS minimum
    // sizes, insets and character-width hints do not replace measured glyph width.
    pub(crate) fn rendered_text_width(&self) -> Result<u32, LabelRenderError> {
        self.render_with(|render| {
            if let Some(rich) = &render.rich {
                return label_render_pixels(render.rich_layout(rich, None)?.width());
            }
            label_render_pixels(LabelRender::layout_width(
                render.measured_layout(None)?.as_ref(),
            ))
        })
    }

    // Allocation-relative hit test, reusing geometry from the last paint when still valid.
    fn hit_link(
        &self,
        point: crate::gdk_event::GdkEventPoint,
    ) -> Result<Option<usize>, LabelRenderError> {
        let allocation = self.widget().allocation();
        if !(0.0..f64::from(allocation.width)).contains(&point.x)
            || !(0.0..f64::from(allocation.height)).contains(&point.y)
        {
            return Ok(None);
        }
        let source = self.snapshot();
        if let Some(geometry) = self.inner.link_geometry.borrow().as_ref() {
            if Rc::ptr_eq(&geometry.source, &source) && geometry.allocation == allocation {
                return Ok(geometry.hit(point));
            }
        }
        let geometry = self.render_with(LabelRender::link_geometry)?;
        let hit = geometry.hit(point);
        self.inner.link_geometry.replace(Some(geometry));
        Ok(hit)
    }

    fn track_link_pointer(
        &self,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<(), LabelRenderError> {
        let source = self.snapshot();
        if source.links.is_empty() {
            return Ok(());
        }
        let byte = if source.selection.is_empty() {
            let coordinates = self
                .widget()
                .event_coordinates()
                .map_err(stage("link event coordinate domain"))?
                .ok_or(LabelRenderError::UnsupportedPolicy(
                    "missing hyperlink event coordinates",
                ))?;
            let point = coordinates
                .point(event, self.widget())
                .map_err(stage("link event coordinates"))?;
            self.hit_link(point)?
                .map(|index| source.links[index].bytes.start)
        } else {
            None
        };
        self.update_link_pointer(byte)
            .map_err(stage("link pointer update"))?;
        Ok(())
    }

    pub fn effective_render_services(
        &self,
    ) -> Result<Option<Rc<LabelRenderServices>>, LabelRenderError> {
        if let Some(services) = self.inner.render_services.borrow().as_ref() {
            return Ok(Some(services.clone()));
        }
        Ok(self.widget().effective_label_render_services()?)
    }

    pub fn set_render_services(
        &self,
        services: Option<LabelRenderServices>,
    ) -> Result<(), LabelRenderError> {
        self.inner.render_services.replace(services.map(Rc::new));
        self.inner.link_geometry.replace(None);
        self.widget().queue_resize()?;
        self.widget().queue_draw()?;
        Ok(())
    }

    pub fn take_render_error(&self) -> Option<LabelRenderError> {
        self.inner.render_error.borrow_mut().take()
    }

    /// GTK get_layout: a fresh layout shaped and aligned as paint uses it, in layout coordinates
    /// with its top-left line box at the origin; rotated labels return it unrotated.
    pub fn get_layout(&self) -> Result<LabelLayout, LabelRenderError> {
        self.render_with(|render| match &render.rich {
            Some(rich) => Ok(LabelLayout::Itemized(render.rich_placement(rich)?.layout)),
            None => render
                .located_layout()
                .map(|(layout, _)| LabelLayout::Shaped(layout)),
        })
    }

    /// GTK get_layout_offsets: floor-rounded widget coordinates, allocation origin included as
    /// for GTK's windowless Label, at which paint places the get_layout origin.
    pub fn get_layout_offsets(&self) -> Result<(i32, i32), LabelRenderError> {
        let rich = self.render_with(|render| {
            render
                .rich
                .as_ref()
                .map(|rich| {
                    render
                        .rich_placement(rich)
                        .map(|placement| placement.origin)
                })
                .transpose()
        })?;
        if let Some(origin) = rich {
            return Ok(origin);
        }
        let (_, origin) = self.render_with(LabelRender::located_layout)?;
        let pixel = |value: f64| {
            let value = value.floor();
            if !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&value) {
                return Err(LabelRenderError::Overflow);
            }
            Ok(value as i32)
        };
        Ok((pixel(origin.x())?, pixel(origin.y())?))
    }
}

pub(super) struct LabelInner {
    pub(super) widget: WidgetState,
    snapshot: RefCell<Rc<LabelSnapshot>>,
    changed: Signal<LabelChange>,
    label_changed: Signal<PropertyChange<String>>,
    text_changed: Signal<PropertyChange<String>>,
    class: Rc<dyn LabelClass>,
    services: Option<Rc<dyn LabelServices>>,
    actions: Signal<LabelActionRequest>,
    actions_after: Signal<LabelActionRequest>,
    action_error: RefCell<Option<LabelClassError>>,
    activate_link: Signal<String, bool>,
    pointer: Cell<LabelPointer>,
    link_geometry: RefCell<Option<LabelLinkGeometry>>,
    pub(super) mnemonic_widget: RefCell<Option<WeakWidgetState>>,
    mnemonics_visible: Cell<bool>,
    mnemonic_window: RefCell<Option<crate::window::WeakWindow>>,
    mnemonic_registration: RefCell<Option<LabelMnemonicRegistration>>,
    last_markup_error: RefCell<Option<crate::text_markup::TextMarkupError>>,
    render_services: RefCell<Option<Rc<LabelRenderServices>>>,
    layouts: RefCell<LabelLayoutCache>,
    render_error: RefCell<Option<LabelRenderError>>,
    selection_input: RefCell<Option<LabelSelectionInput>>,
    pointer_selection: Cell<LabelPointerSelection>,
    primary_owner: RefCell<Option<crate::clipboard::ClipboardOwner>>,
}

impl Drop for LabelInner {
    fn drop(&mut self) {
        if let Some(registration) = self.mnemonic_registration.get_mut().take() {
            let window = registration.window.clone();
            drop(registration);
            invalidate_mnemonic_window(window);
        }
        let target = self.mnemonic_widget.get_mut().take();
        if let Some(target) = target.and_then(|target| target.upgrade()) {
            target.unlink_mnemonic_label(self as *const LabelInner);
        }
        self.widget.destroy();
    }
}

/// Shared Label body with distinct raw/display text and mnemonic policy; UTF-8 stays literal,
/// including NUL. Markup owns style/link spans; unsupported Pango policies give typed errors.
#[derive(Clone)]
pub struct Label {
    pub(super) inner: Rc<LabelInner>,
}

#[derive(Clone)]
pub struct WeakLabel {
    pub(super) inner: Weak<LabelInner>,
}

impl WeakLabel {
    pub fn upgrade(&self) -> Option<Label> {
        self.inner.upgrade().map(|inner| Label { inner })
    }
}

impl Label {
    /// Own literal text with no mnemonic processing and GTK's default policy.
    pub fn new(text: impl Into<String>) -> Self {
        Self::with_configuration(text, Rc::new(DefaultLabelClass), None)
    }

    fn with_configuration(
        text: impl Into<String>,
        class: Rc<dyn LabelClass>,
        services: Option<Rc<dyn LabelServices>>,
    ) -> Self {
        let text = Rc::<str>::from(text.into());
        let snapshot = LabelSnapshot {
            label: text.clone(),
            text,
            use_underline: false,
            use_markup: false,
            track_visited_links: true,
            links: Rc::from([]),
            markup_attributes: None,
            markup_attribute_origin: LabelMarkupAttributeOrigin::Parsed,
            angle: 0.0,
            pattern: None,
            attributes: None,
            underline_positions: Rc::from([]),
            mnemonic: None,
            mnemonic_keyval: crate::keysym::KEYVAL_VOID_SYMBOL,
            xalign: LABEL_CENTER_ALIGNMENT,
            yalign: LABEL_CENTER_ALIGNMENT,
            wrap: false,
            wrap_mode: LabelWrapMode::Word,
            single_line_mode: false,
            selectable: false,
            selection: LabelSelection::default(),
            ellipsize: TextEllipsizeMode::None,
            lines: LABEL_DEFAULT_LINES,
            width_chars: LABEL_DEFAULT_WIDTH_CHARS,
            max_width_chars: LABEL_DEFAULT_WIDTH_CHARS,
            justification: LabelJustification::Left,
        };
        let label = Self {
            inner: Rc::new_cyclic(|weak| LabelInner {
                widget: WidgetState::with_builtin_class(
                    Rc::new(LabelWidgetClass(weak.clone())),
                    "GtkLabel",
                    "label",
                ),
                snapshot: RefCell::new(Rc::new(snapshot)),
                changed: Signal::new(),
                label_changed: Signal::new(),
                text_changed: Signal::new(),
                class,
                services,
                actions: Signal::new(),
                actions_after: Signal::new(),
                action_error: RefCell::new(None),
                activate_link: Signal::new(),
                pointer: Cell::new(LabelPointer::default()),
                link_geometry: RefCell::new(None),
                mnemonic_widget: RefCell::new(None),
                mnemonics_visible: Cell::new(true),
                mnemonic_window: RefCell::new(None),
                mnemonic_registration: RefCell::new(None),
                last_markup_error: RefCell::new(None),
                render_services: RefCell::new(None),
                layouts: RefCell::default(),
                render_error: RefCell::new(None),
                selection_input: RefCell::new(None),
                pointer_selection: Cell::new(LabelPointerSelection::default()),
                primary_owner: RefCell::new(None),
            }),
        };
        let widget = label.widget();
        widget
            .set_has_window(false)
            .expect("fresh windowless Label");
        let body = label.downgrade();
        widget
            .set_owned_body_capture(move || {
                body.upgrade().map(crate::widget_object::OwnedWidget::new)
            })
            .expect("fresh label body capture");
        widget.inner.label_body.replace(Some(label.downgrade()));
        label
    }

    /// A Label drawn as a named CSS subnode of a composite, as GTK gadget nodes such as the
    /// AccelLabel accelerator; the node type derives from GtkLabel under type_name.
    pub(crate) fn new_css_subnode(
        text: impl Into<String>,
        type_name: &str,
        css_name: &str,
    ) -> Self {
        let label = Self::new(text);
        let widget = label.widget();
        let types = crate::widget_path::WidgetPathTypes::new();
        let class = WidgetStyleClass::new(&types, type_name, css_name, Some(&widget.style_class()))
            .expect("fixed composite subnode CSS identity");
        class.0.frozen.set(true);
        widget.inner.styling.class.replace(Some(class));
        widget.inner.styling.builtin_class.set(false);
        label
    }

    /// An empty string keeps GTK's plain defaults; other text is parsed with use-underline set.
    pub fn new_with_mnemonic(text: impl Into<String>) -> Result<Self, WidgetError> {
        let label = Self::new("");
        let text = text.into();
        if !text.is_empty() {
            label.set_text_with_mnemonic(text)?;
        }
        Ok(label)
    }

    pub fn widget(&self) -> &WidgetState {
        &self.inner.widget
    }

    pub fn snapshot(&self) -> Rc<LabelSnapshot> {
        self.inner.snapshot.borrow().clone()
    }

    /// Owned display text, matching GTK get_text rather than raw get_label.
    pub fn text(&self) -> String {
        self.snapshot().text.to_string()
    }

    pub fn label(&self) -> String {
        self.snapshot().label.to_string()
    }

    pub fn use_underline(&self) -> bool {
        self.snapshot().use_underline
    }

    pub fn use_markup(&self) -> bool {
        self.snapshot().use_markup
    }

    pub fn track_visited_links(&self) -> bool {
        self.snapshot().track_visited_links
    }

    pub fn take_markup_error(&self) -> Option<crate::text_markup::TextMarkupError> {
        self.inner.last_markup_error.borrow_mut().take()
    }

    pub fn attributes(&self) -> Option<LabelAttributes> {
        self.snapshot().attributes.clone()
    }

    pub fn set_attributes(&self, attributes: Option<&LabelAttributes>) -> Result<(), WidgetError> {
        let mut next = (*self.snapshot()).clone();
        next.attributes = attributes.cloned();
        self.commit_policy(next, LabelCommit::Attributes)
    }

    pub fn angle(&self) -> f64 {
        self.snapshot().angle
    }

    pub fn set_angle(&self, angle: f64) -> Result<(), LabelPolicyError> {
        if !angle.is_finite() {
            return Err(LabelPolicyError::NonfiniteAngle);
        }
        let mut next = (*self.snapshot()).clone();
        next.angle = if (0.0..=360.0).contains(&angle) {
            angle
        } else {
            angle.rem_euclid(360.0)
        };
        Ok(self.commit(next)?)
    }

    pub fn set_pattern(&self, pattern: Option<&str>) -> Result<(), WidgetError> {
        let mut next = (*self.snapshot()).clone();
        next.pattern = pattern.map(Rc::from);
        let Some(pattern) = pattern else {
            return self.recalculate(next, false);
        };
        next.markup_attributes = Some(label_pattern_attributes(&next.text, pattern));
        next.markup_attribute_origin = LabelMarkupAttributeOrigin::Pattern;
        self.commit_policy(next, LabelCommit::Pattern)
    }

    pub fn mnemonic(&self) -> Option<char> {
        self.snapshot().mnemonic
    }

    pub fn mnemonic_keyval(&self) -> u32 {
        self.snapshot().mnemonic_keyval
    }

    pub fn xalign(&self) -> f32 {
        self.snapshot().xalign
    }

    pub fn yalign(&self) -> f32 {
        self.snapshot().yalign
    }

    pub fn line_wrap(&self) -> bool {
        self.snapshot().wrap
    }

    pub fn line_wrap_mode(&self) -> LabelWrapMode {
        self.snapshot().wrap_mode
    }

    pub fn single_line_mode(&self) -> bool {
        self.snapshot().single_line_mode
    }

    pub fn selectable(&self) -> bool {
        self.snapshot().selectable
    }

    pub fn selection(&self) -> LabelSelection {
        self.snapshot().selection
    }

    pub fn cursor_position(&self) -> usize {
        let source = self.snapshot();
        if source.selectable {
            source.selection.cursor
        } else {
            0
        }
    }

    pub fn selection_bound(&self) -> usize {
        let source = self.snapshot();
        if source.selectable {
            source.selection.anchor
        } else {
            0
        }
    }

    pub fn selection_bounds(&self) -> Option<std::ops::Range<usize>> {
        let source = self.snapshot();
        (source.selectable && !source.selection.is_empty()).then(|| source.selection.bounds())
    }

    pub fn selected_text(&self) -> Result<Option<String>, LabelPolicyError> {
        self.snapshot().selected_text()
    }

    pub fn ellipsize(&self) -> TextEllipsizeMode {
        self.snapshot().ellipsize
    }

    pub fn lines(&self) -> i32 {
        self.snapshot().lines
    }

    /// Literal signed desired width, including negative direct-setter values.
    pub fn width_chars(&self) -> i32 {
        self.snapshot().width_chars
    }

    pub fn max_width_chars(&self) -> i32 {
        self.snapshot().max_width_chars
    }

    pub fn justify(&self) -> LabelJustification {
        self.snapshot().justification
    }

    fn notify(&self, name: &'static str) {
        self.widget().notify_property(name);
    }

    fn notify_changed(
        &self,
        before: &LabelSnapshot,
        after: &LabelSnapshot,
        names: &[&'static str],
    ) {
        for &name in names {
            if Self::property_of(before, name) != Self::property_of(after, name) {
                self.notify(name);
            }
        }
    }

    // Endpoint notifications share one freeze, so the queue delivers them in reverse order.
    fn notify_endpoint_properties(&self, before: &LabelSnapshot, after: &LabelSnapshot) {
        let selectable = before.selectable != after.selectable;
        let cursor = Self::property_of(before, "cursor-position")
            != Self::property_of(after, "cursor-position");
        let bound = Self::property_of(before, "selection-bound")
            != Self::property_of(after, "selection-bound");
        if !selectable && !cursor && !bound {
            return;
        }
        let _freeze = self.widget().freeze_property_notify();
        if selectable {
            for name in ["selectable", "cursor-position", "selection-bound"] {
                self.notify(name);
            }
            return;
        }
        if bound {
            self.notify("selection-bound");
        }
        if cursor {
            self.notify("cursor-position");
        }
    }

    fn commit(&self, next: LabelSnapshot) -> Result<(), WidgetError> {
        self.commit_policy(next, LabelCommit::Value)
    }

    // Publish a snapshot, then notify in GTK setter order. Attribute writes notify even when
    // equal; pattern writes leave the pattern notification to their property wrapper.
    fn commit_policy(
        &self,
        mut next: LabelSnapshot,
        policy: LabelCommit,
    ) -> Result<(), WidgetError> {
        // Terminal destroy: a destroyed label refuses every write before any change or notify.
        self.widget().ensure_live()?;
        let before = self.snapshot();
        if (!next.selectable && (before.selectable || next.links.is_empty()))
            || before.text != next.text
        {
            next.selection = LabelSelection::default();
        }
        if *before == next {
            if policy == LabelCommit::Source {
                self.notify("label");
            }
            if policy == LabelCommit::Attributes {
                self.notify("attributes");
            }
            if matches!(policy, LabelCommit::Attributes | LabelCommit::Pattern) {
                self.widget().queue_resize()?;
            }
            return Ok(());
        }
        let change = |previous: &Rc<str>, current: &Rc<str>| {
            (previous != current).then(|| PropertyChange {
                previous: previous.to_string(),
                current: current.to_string(),
            })
        };
        let raw = change(&before.label, &next.label);
        let display = change(&before.text, &next.text);
        let resize = before.label != next.label
            || before.use_underline != next.use_underline
            || before.use_markup != next.use_markup
            || before.markup_attributes != next.markup_attributes
            || before.links != next.links
            || before.angle != next.angle
            || before.pattern != next.pattern
            || before.attributes != next.attributes
            || before.wrap != next.wrap
            || before.wrap_mode != next.wrap_mode
            || before.single_line_mode != next.single_line_mode
            || before.ellipsize != next.ellipsize
            || before.lines != next.lines
            || before.width_chars != next.width_chars
            || before.max_width_chars != next.max_width_chars
            || before.justification != next.justification;
        let after = Rc::new(next);
        self.inner.snapshot.replace(after.clone());
        if policy == LabelCommit::Justification {
            self.notify("justify");
        }
        if policy == LabelCommit::Attributes {
            self.notify("attributes");
        }
        if policy == LabelCommit::Source || before.label != after.label {
            self.notify("label");
        }
        self.notify_changed(&before, &after, &["use-markup", "use-underline"]);
        if before.mnemonic_keyval != after.mnemonic_keyval {
            self.synchronize_mnemonic_registration()?;
        }
        let same_links = Rc::ptr_eq(&before.text, &after.text)
            && before.links.len() == after.links.len()
            && before
                .links
                .iter()
                .zip(after.links.iter())
                .all(|(a, b)| a.bytes == b.bytes && a.uri == b.uri && a.title == b.title);
        if !same_links {
            let mut pointer = self.inner.pointer.get();
            pointer.target = None;
            self.inner.pointer.set(pointer);
        }
        if before.selectable != after.selectable
            || before.links.is_empty() != after.links.is_empty()
        {
            let interactive = after.selectable || !after.links.is_empty();
            self.widget().set_can_focus(interactive)?;
            self.synchronize_selection_input(interactive);
        }
        if resize {
            self.widget().queue_resize()?;
        }
        self.widget().queue_draw()?;
        let selection_changed = before.selection != after.selection
            || before.text != after.text
            || before.selectable != after.selectable;
        if selection_changed && (before.selectable || after.selectable) {
            self.update_primary_selection(&after);
        }
        self.notify_endpoint_properties(&before, &after);
        // Axis setters queue draw before their notification, then typed observers run.
        self.notify_changed(&before, &after, &["xalign", "yalign"]);
        let event = LabelChange { before, after };
        self.inner.changed.emit(&event);
        let trailing = if policy == LabelCommit::Justification {
            &LABEL_TRAILING_NOTIFY_DETAILS[..LABEL_TRAILING_NOTIFY_DETAILS.len() - 1]
        } else {
            &LABEL_TRAILING_NOTIFY_DETAILS[..]
        };
        self.notify_changed(&event.before, &event.after, trailing);
        if let Some(raw) = raw {
            self.inner.label_changed.emit(&raw);
        }
        if let Some(display) = display {
            self.inner.text_changed.emit(&display);
        }
        Ok(())
    }

    // Raw source and interpretation flags commit even on invalid markup, as in GTK; failed decoding
    // keeps the previous displayed text, clears links and retains a typed error.
    fn recalculate(&self, mut next: LabelSnapshot, raw_notify: bool) -> Result<(), WidgetError> {
        // Terminal destroy: a destroyed label keeps its last state and notifies nothing.
        self.widget().ensure_live()?;
        let _freeze = self.widget().freeze_property_notify();
        let previous = self.snapshot();
        let decoded = if next.use_markup {
            let options = crate::text_markup::TextMarkupOptions {
                accelerator_marker: next.use_underline.then_some('_'),
                allow_links: true,
            };
            crate::text_markup::TextMarkup::parse_with_options(&next.label, options).map(|markup| {
                let attributes: Vec<_> = markup
                    .runs()
                    .iter()
                    .filter(|run| !run.style.is_empty())
                    .map(|run| LabelAttribute {
                        start_byte: run.bytes.start,
                        end_byte: run.bytes.end,
                        style: (*run.style).clone(),
                    })
                    .collect();
                let links: Vec<_> = markup
                    .links()
                    .iter()
                    .map(|link| LabelLink {
                        bytes: link.bytes.clone(),
                        uri: link.uri.clone(),
                        title: link.title.clone(),
                        visited: next.track_visited_links
                            && previous
                                .links
                                .iter()
                                .find(|old| old.uri == link.uri)
                                .is_some_and(|old| old.visited),
                    })
                    .collect();
                let attributes =
                    (!attributes.is_empty()).then(|| LabelAttributes::new(&attributes));
                let positions = markup.underline_positions().to_vec();
                (
                    markup.text().to_owned(),
                    positions,
                    markup.accelerator(),
                    attributes,
                    links,
                )
            })
        } else {
            let (display, positions, mnemonic) = label_parse(&next.label, next.use_underline);
            Ok((display, positions, mnemonic, None, Vec::new()))
        };
        let invalid = match decoded {
            Ok((display, positions, mnemonic, attributes, links)) => {
                next.text = Rc::from(display);
                next.underline_positions = Rc::from(positions);
                next.mnemonic = mnemonic;
                next.mnemonic_keyval = mnemonic
                    .map(|character| {
                        crate::keysym::lower_keyval(crate::keysym::unicode_to_keyval(character))
                    })
                    .unwrap_or(crate::keysym::KEYVAL_VOID_SYMBOL);
                if next.use_markup || next.pattern.is_none() {
                    next.markup_attributes = attributes;
                    next.markup_attribute_origin = LabelMarkupAttributeOrigin::Parsed;
                } else {
                    next.markup_attributes = previous.markup_attributes.clone();
                    next.markup_attribute_origin = previous.markup_attribute_origin;
                }
                next.links = Rc::from(links);
                self.inner.last_markup_error.replace(None);
                false
            }
            Err(error) => {
                next.links = Rc::from([]);
                if !next.use_underline {
                    next.mnemonic = None;
                    next.mnemonic_keyval = crate::keysym::KEYVAL_VOID_SYMBOL;
                }
                self.inner.last_markup_error.replace(Some(error));
                true
            }
        };
        // GTK updates has-tooltip when markup produced links, including a
        // false value for links without titles. No links leave it alone.
        if !invalid && next.use_markup && !next.links.is_empty() {
            self.widget()
                .set_has_tooltip(next.links.iter().any(|link| link.title.is_some()))?;
        }
        let policy = if raw_notify {
            LabelCommit::Source
        } else {
            LabelCommit::Value
        };
        self.commit_policy(next, policy)?;
        self.widget().queue_resize()?;
        if invalid {
            Err(WidgetError::InvalidMarkup)
        } else {
            Ok(())
        }
    }

    fn set_source(
        &self,
        text: String,
        use_underline: bool,
        use_markup: bool,
    ) -> Result<(), WidgetError> {
        let mut next = (*self.snapshot()).clone();
        // GTK takes the source as a C string, so text after an embedded NUL is not part of it.
        let text = text.split('\0').next().unwrap_or_default();
        next.label = Rc::from(text);
        next.use_underline = use_underline;
        next.use_markup = use_markup;
        self.recalculate(next, true)
    }

    pub fn set_text(&self, text: impl Into<String>) -> Result<(), WidgetError> {
        self.set_source(text.into(), false, false)
    }

    pub fn set_label(&self, text: impl Into<String>) -> Result<(), WidgetError> {
        let source = self.snapshot();
        self.set_source(text.into(), source.use_underline, source.use_markup)
    }

    pub fn set_markup(&self, text: impl Into<String>) -> Result<(), WidgetError> {
        self.set_source(text.into(), false, true)
    }

    pub fn set_markup_with_mnemonic(&self, text: impl Into<String>) -> Result<(), WidgetError> {
        self.set_source(text.into(), true, true)
    }

    pub fn set_text_with_mnemonic(&self, text: impl Into<String>) -> Result<(), WidgetError> {
        self.set_source(text.into(), true, false)
    }

    // Interpretation flags reparse the current source only when they actually change.
    fn set_flag(
        &self,
        enabled: bool,
        field: impl FnOnce(&mut LabelSnapshot) -> &mut bool,
    ) -> Result<(), WidgetError> {
        let mut next = (*self.snapshot()).clone();
        let flag = field(&mut next);
        if *flag == enabled {
            return Ok(());
        }
        *flag = enabled;
        self.recalculate(next, false)
    }

    pub fn set_use_markup(&self, enabled: bool) -> Result<(), WidgetError> {
        self.set_flag(enabled, |source| &mut source.use_markup)
    }

    pub fn set_use_underline(&self, enabled: bool) -> Result<(), WidgetError> {
        self.set_flag(enabled, |source| &mut source.use_underline)
    }

    pub fn set_track_visited_links(&self, enabled: bool) -> Result<(), WidgetError> {
        self.set_flag(enabled, |source| &mut source.track_visited_links)
    }

    // Commit a copy of the snapshot changed by one plain property write.
    fn update(&self, change: impl FnOnce(&mut LabelSnapshot)) -> Result<(), WidgetError> {
        let mut next = (*self.snapshot()).clone();
        change(&mut next);
        self.commit(next)
    }

    /// Clamp a finite alignment to [0,1]; it queues draw without resizing.
    pub fn set_xalign(&self, value: f32) -> Result<(), LabelPolicyError> {
        if !value.is_finite() {
            return Err(LabelPolicyError::NonfiniteAlignment);
        }
        Ok(self.update(|next| next.xalign = value.clamp(0.0, 1.0))?)
    }

    pub fn set_yalign(&self, value: f32) -> Result<(), LabelPolicyError> {
        if !value.is_finite() {
            return Err(LabelPolicyError::NonfiniteAlignment);
        }
        Ok(self.update(|next| next.yalign = value.clamp(0.0, 1.0))?)
    }

    pub fn set_line_wrap(&self, enabled: bool) -> Result<(), WidgetError> {
        self.update(|next| next.wrap = enabled)
    }

    pub fn set_line_wrap_mode(&self, mode: LabelWrapMode) -> Result<(), WidgetError> {
        self.update(|next| next.wrap_mode = mode)
    }

    /// Single-paragraph intent preserves wrapping and text.
    pub fn set_single_line_mode(&self, enabled: bool) -> Result<(), WidgetError> {
        self.update(|next| next.single_line_mode = enabled)
    }

    /// Disabling first collapses the endpoints, then changes the policy.
    pub fn set_selectable(&self, selectable: bool) -> Result<(), WidgetError> {
        if !selectable && self.selectable() {
            self.update(|next| next.selection = LabelSelection::default())?;
        }
        self.update(|next| next.selectable = selectable)
    }

    // Display-scalar count for selection edits.
    fn selection_scalars(source: &LabelSnapshot) -> usize {
        source.text.chars().count()
    }

    /// GTK select_region_index in display scalars: endpoints clamp to the text, an endpoint
    /// inside an ellipsized run moves to its edge, and a nonselectable label is unchanged.
    fn select_scalars(&self, anchor: usize, cursor: usize) -> Result<(), LabelPolicyError> {
        let source = self.snapshot();
        if !source.selectable {
            return Ok(());
        }
        let count = Self::selection_scalars(&source);
        let (mut anchor, mut cursor) = (anchor.min(count), cursor.min(count));
        if source.ellipsize != TextEllipsizeMode::None {
            let omitted = self
                .render_with(LabelRender::omitted_scalars)
                .unwrap_or_default();
            let anchor_low = anchor <= cursor;
            for run in omitted {
                let inside = |value: usize| run.start < value && value < run.end;
                let (low, high) = if anchor_low {
                    (&mut anchor, &mut cursor)
                } else {
                    (&mut cursor, &mut anchor)
                };
                if inside(*low) {
                    *low = run.start;
                }
                if inside(*high) {
                    *high = run.end;
                }
            }
        }
        let mut next = (*source).clone();
        next.selection = LabelSelection { anchor, cursor };
        Ok(self.commit(next)?)
    }

    /// Negative offsets mean display-text end, as gtk_label_select_region; positive offsets clamp.
    /// A nonselectable label has no effect.
    pub fn select_region(
        &self,
        start_offset: i32,
        end_offset: i32,
    ) -> Result<(), LabelPolicyError> {
        let source = self.snapshot();
        if !source.selectable {
            return Ok(());
        }
        let count = Self::selection_scalars(&source);
        let offset =
            |offset: i32| usize::try_from(offset).map_or(count, |offset| offset.min(count));
        self.select_scalars(offset(start_offset), offset(end_offset))
    }

    /// Nonselectable actions and zero-count moves do nothing; the commit publishes endpoints
    /// before callbacks.
    pub fn selection_action(&self, action: LabelSelectionAction) -> Result<(), LabelPolicyError> {
        let source = self.snapshot();
        if let LabelSelectionAction::Cursor {
            step,
            count,
            extend,
        } = action
        {
            return self.move_cursor_step(&source, step, count, extend);
        }
        if !source.selectable || matches!(action, LabelSelectionAction::Move { count: 0, .. }) {
            return Ok(());
        }
        let count = Self::selection_scalars(&source);
        let selection = source.selection;
        let next = match action {
            LabelSelectionAction::SelectAll => LabelSelection {
                anchor: 0,
                cursor: count,
            },
            LabelSelectionAction::Clear => LabelSelection {
                anchor: selection.cursor,
                cursor: selection.cursor,
            },
            LabelSelectionAction::Move {
                count: distance,
                extend,
            } => {
                let cursor = if !extend && !selection.is_empty() {
                    if distance < 0 {
                        selection.bounds().start
                    } else {
                        selection.bounds().end
                    }
                } else if distance < 0 {
                    selection
                        .cursor
                        .saturating_sub(distance.unsigned_abs() as usize)
                } else {
                    selection
                        .cursor
                        .saturating_add(distance as usize)
                        .min(count)
                };
                LabelSelection {
                    anchor: if extend { selection.anchor } else { cursor },
                    cursor,
                }
            }
            LabelSelectionAction::Start { extend } => LabelSelection {
                anchor: if extend { selection.anchor } else { 0 },
                cursor: 0,
            },
            LabelSelectionAction::End { extend } => LabelSelection {
                anchor: if extend { selection.anchor } else { count },
                cursor: count,
            },
            LabelSelectionAction::Cursor { .. } => return Ok(()),
        };
        self.select_scalars(next.anchor, next.cursor)
    }

    // GTK3.24.52 gtk_label_move_cursor over grapheme cursor positions and Pango word attributes.
    // Visual steps follow the single resolved paragraph direction; link-only labels move nothing.
    fn move_cursor_step(
        &self,
        source: &LabelSnapshot,
        step: crate::entry::EntryMovementStep,
        count: i32,
        extend: bool,
    ) -> Result<(), LabelPolicyError> {
        use crate::entry::EntryMovementStep as Step;
        if !source.selectable && source.links.is_empty() {
            return Ok(());
        }
        let length = source.text.chars().count();
        let selection = source.selection;
        let old = selection.cursor;
        let mut new = old;
        let mut failed = None;
        let mut bell = false;
        if !selection.is_empty() && !extend {
            let bounds = selection.bounds();
            new = match step {
                Step::VisualPositions => {
                    let end_is_left = self.cursor_is_left_of_anchor(source)?;
                    if (count < 0) == end_is_left {
                        selection.cursor
                    } else {
                        selection.anchor
                    }
                }
                Step::LogicalPositions | Step::Words if count < 0 => bounds.start,
                Step::LogicalPositions | Step::Words => bounds.end,
                Step::DisplayLineEnds | Step::ParagraphEnds | Step::BufferEnds if count < 0 => 0,
                Step::DisplayLineEnds | Step::ParagraphEnds | Step::BufferEnds => length,
                Step::DisplayLines | Step::Paragraphs | Step::Pages | Step::HorizontalPages => old,
            };
        } else {
            match step {
                Step::LogicalPositions => new = label_move_logically(source, old, count)?,
                Step::VisualPositions => {
                    let rtl = self.visual_direction(source)?
                        == crate::text_run::TextShapeDirection::RightToLeft;
                    new = label_move_logically(source, old, if rtl { -count } else { count })?;
                    if new == old && !extend {
                        failed = Some(if count > 0 {
                            WidgetFocusDirection::Right
                        } else {
                            WidgetFocusDirection::Left
                        });
                    }
                    bell = new == old && extend;
                }
                Step::Words => {
                    new = label_move_words(source, old, count)?;
                    bell = new == old;
                }
                Step::DisplayLineEnds | Step::ParagraphEnds | Step::BufferEnds => {
                    new = if count < 0 { 0 } else { length };
                    bell = new == old;
                }
                Step::DisplayLines | Step::Paragraphs | Step::Pages | Step::HorizontalPages => {}
            }
        }
        if let Some(direction) = failed {
            if !self.widget().keynav_failed(direction)? {
                self.widget().get_toplevel()?.child_focus(direction)?;
            }
        }
        if bell {
            let _ = self.widget().request_error_bell();
        }
        if !source.selectable {
            return Ok(());
        }
        self.select_scalars(if extend { selection.anchor } else { new }, new)
    }

    fn visual_direction(
        &self,
        source: &LabelSnapshot,
    ) -> Result<crate::text_run::TextShapeDirection, LabelPolicyError> {
        widget_text_render_direction(&source.text, self.widget().direction())
            .map_err(|_| LabelPolicyError::VisualOrderUnsupported)
    }

    // GTK compares the strong cursors of both endpoints: an earlier display line is left, and
    // within one line the logical order follows the paragraph direction.
    fn cursor_is_left_of_anchor(&self, source: &LabelSnapshot) -> Result<bool, LabelPolicyError> {
        let selection = source.selection;
        let ltr =
            self.visual_direction(source)? == crate::text_run::TextShapeDirection::LeftToRight;
        if ltr {
            return Ok(selection.cursor < selection.anchor);
        }
        let byte = |scalar| {
            scalar_byte(&source.text, scalar).ok_or(LabelPolicyError::SelectionBoundsInvalid)
        };
        let (cursor, anchor) = (byte(selection.cursor)?, byte(selection.anchor)?);
        let starts: Vec<usize> = if source.wrap {
            self.render_with(LabelRender::line_starts)
                .map_err(|_| LabelPolicyError::MissingLayout)?
        } else {
            let text = &source.text;
            label_paragraph_starts(text, source.single_line_mode)
                .into_iter()
                .filter_map(|scalar| scalar_byte(text, scalar))
                .collect()
        };
        let line = |byte| starts.partition_point(|start| *start <= byte);
        let (cursor_line, anchor_line) = (line(cursor), line(anchor));
        if cursor_line != anchor_line {
            return Ok(cursor_line < anchor_line);
        }
        Ok(selection.cursor > selection.anchor)
    }

    pub fn set_ellipsize(&self, mode: TextEllipsizeMode) -> Result<(), WidgetError> {
        self.update(|next| next.ellipsize = mode)
    }

    /// gtk_label_set_lines stores any count: positive values limit ellipsized wrapped
    /// paragraphs, every other value keeps Pango's default height.
    pub fn set_lines(&self, lines: i32) -> Result<(), LabelPolicyError> {
        Ok(self.update(|next| next.lines = lines)?)
    }

    /// The lines property write: GObject rejects values below the pspec minimum of -1.
    pub fn set_lines_property(&self, lines: i32) -> Result<(), LabelPolicyError> {
        if lines < LABEL_DEFAULT_LINES {
            return Err(LabelPolicyError::InvalidLines);
        }
        self.set_lines(lines)
    }

    /// GTK's literal signed width hint; all negative direct values omit it.
    pub fn set_width_chars(&self, width: i32) -> Result<(), WidgetError> {
        self.update(|next| next.width_chars = width)
    }

    /// Natural-width hint for wrap/ellipsis; plain unwrapped labels keep their measured width.
    pub fn set_max_width_chars(&self, width: i32) -> Result<(), WidgetError> {
        self.update(|next| next.max_width_chars = width)
    }

    pub fn set_justify(&self, justification: LabelJustification) -> Result<(), WidgetError> {
        let mut next = (*self.snapshot()).clone();
        next.justification = justification;
        self.commit_policy(next, LabelCommit::Justification)
    }

    /// GTK3.24.52 gtk_label_get_preferred_layout_size width passes: unconstrained, smallest for
    /// wrap/ellipsis, then capped natural. The provider measures the layout width at a constraint.
    pub fn horizontal_request<E>(
        &self,
        metrics: LabelWidthMetrics,
        mut provider: impl FnMut(Option<f64>) -> Result<f64, E>,
    ) -> Result<RequestedSize, LabelMeasureError<E>> {
        let policy = LabelMeasureError::Policy;
        let character = metrics.approximate_character_width;
        let digit = metrics.approximate_digit_width;
        if [character, digit]
            .iter()
            .any(|metric| !metric.is_finite() || *metric < 0.0)
        {
            return Err(policy(LabelPolicyError::InvalidWidthMetrics));
        }
        let source = self.snapshot();
        let flexible = source.wrap || source.ellipsize != TextEllipsizeMode::None;
        let metric = character.max(digit);
        let minimum_hint = metric * f64::from(source.width_chars.max(0));
        let natural_hint = (flexible && source.max_width_chars >= 0)
            .then(|| metric * f64::from(source.max_width_chars));
        let mut measure = |width: Option<f64>| -> Result<f64, LabelMeasureError<E>> {
            let measured = provider(width).map_err(LabelMeasureError::Provider)?;
            if !measured.is_finite() || measured < 0.0 {
                return Err(LabelMeasureError::InvalidWidth(measured));
            }
            Ok(measured.max(minimum_hint))
        };
        let mut natural = measure(None)?;
        let mut minimum = natural;
        if flexible {
            minimum = measure(Some(minimum_hint))?;
            if let Some(hint) = natural_hint.filter(|hint| natural > *hint) {
                natural = measure(Some(minimum.max(hint)))?;
            }
            minimum = minimum.min(natural);
        }
        RequestedSize::new(minimum.ceil() as u32, natural.ceil() as u32)
            .map_err(|_| policy(LabelPolicyError::WidthOverflow))
    }

    /// GTK single-line-mode height, independent of the text: ceil(ascent + descent) minimum and
    /// natural, baseline floor(ascent). Needs single-line mode on and wrapping off.
    pub fn single_line_height_request(
        &self,
        metrics: LabelFontMetrics,
    ) -> Result<LabelHeightRequest, LabelPolicyError> {
        single_line_height(&self.snapshot(), metrics)
    }

    /// single_line_height_request retained with its source, metrics and guarded ancestry.
    pub fn capture_single_line_height(
        &self,
        metrics: LabelFontMetrics,
    ) -> Result<LabelCapture<LabelSingleLineHeight>, LabelPolicyError> {
        let source = self.snapshot();
        let request = single_line_height(&source, metrics)?;
        let guard = crate::widget_object::WidgetAncestryGuard::capture(&self.widget())
            .map_err(|_| LabelPolicyError::Widget(WidgetError::Destroyed))?;
        Ok(LabelCapture {
            label: self.downgrade(),
            source,
            value: LabelSingleLineHeight { metrics, request },
            guard,
        })
    }

    /// horizontal_request with its source retained and rechecked after the provider: a provider
    /// that changed the Label (even back) or its ancestry gets a refusal, not stale sizes.
    pub fn capture_horizontal_request<E>(
        &self,
        metrics: LabelWidthMetrics,
        provider: impl FnMut(Option<f64>) -> Result<f64, E>,
    ) -> Result<LabelCapture<RequestedSize>, LabelCaptureError<E>> {
        let source = self.snapshot();
        let guard = crate::widget_object::WidgetAncestryGuard::capture(&self.widget())
            .map_err(LabelCaptureError::Guard)?;
        let value = self
            .horizontal_request(metrics, provider)
            .map_err(LabelCaptureError::Measure)?;
        let capture = LabelCapture {
            label: self.downgrade(),
            source,
            value,
            guard,
        };
        capture
            .current_for(self)
            .map_err(LabelCaptureError::Guard)?;
        Ok(capture)
    }

    /// Observe committed text/policy changes outside state borrows.
    pub fn connect_changed(&self, callback: impl Fn(&LabelChange) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, id: HandlerId) -> bool {
        self.inner.changed.disconnect(id)
    }

    /// Observe actual raw source changes, after typed change delivery.
    pub fn connect_label_changed(
        &self,
        callback: impl Fn(&PropertyChange<String>) + 'static,
    ) -> HandlerId {
        self.inner.label_changed.connect(callback)
    }

    pub fn disconnect_label_changed(&self, id: HandlerId) -> bool {
        self.inner.label_changed.disconnect(id)
    }

    /// Observe actual processed display changes, retaining previous/current text.
    pub fn connect_text_changed(
        &self,
        callback: impl Fn(&PropertyChange<String>) + 'static,
    ) -> HandlerId {
        self.inner.text_changed.connect(callback)
    }

    pub fn disconnect_text_changed(&self, id: HandlerId) -> bool {
        self.inner.text_changed.disconnect(id)
    }

    pub fn downgrade(&self) -> WeakLabel {
        WeakLabel {
            inner: Rc::downgrade(&self.inner),
        }
    }
}

// GtkLabel pointer selection (gtk_label_drag_gesture_* and gtk_label_multipress_gesture_*) and
// PRIMARY ownership of the selected text.
impl Label {
    // gtk_label_ensure_select_info creates the drag gesture first; the newest controller runs
    // first, so the multipress resets word selection before drag-begin reads it.
    fn synchronize_selection_input(&self, wanted: bool) {
        if !wanted {
            drop(self.inner.selection_input.take());
            return;
        }
        if self.inner.selection_input.borrow().is_some() {
            return;
        }
        let widget = self.widget();
        let (Ok(drag), Ok(press)) = (
            crate::gesture::GestureDrag::new(widget),
            crate::gesture::GestureMultiPress::new(widget),
        ) else {
            return;
        };
        drag.set_exclusive(true);
        press.set_button(crate::gesture::GESTURE_ANY_BUTTON);
        press.set_exclusive(true);
        let source = (self.downgrade(), drag.downgrade());
        let begin = drag.connect_drag_begin(move |start| {
            if let (Some(label), Some(gesture)) = (source.0.upgrade(), source.1.upgrade()) {
                let result = label.selection_drag_begin(&gesture, *start);
                label.record_action(result);
            }
        });
        let source = (self.downgrade(), drag.downgrade());
        let update = drag.connect_drag_update(move |offset| {
            if let (Some(label), Some(gesture)) = (source.0.upgrade(), source.1.upgrade()) {
                let result = label.selection_drag_update(&gesture, *offset);
                label.record_action(result);
            }
        });
        let source = (self.downgrade(), press.downgrade());
        let pressed = press.connect_pressed(move |press| {
            if let (Some(label), Some(gesture)) = (source.0.upgrade(), source.1.upgrade()) {
                let result = label.selection_pressed(&gesture, press);
                label.record_action(result);
            }
        });
        let source = (self.downgrade(), press.downgrade());
        let released = press.connect_released(move |press| {
            if let (Some(label), Some(gesture)) = (source.0.upgrade(), source.1.upgrade()) {
                let result = label.selection_released(&gesture, press);
                label.record_action(result);
            }
        });
        self.inner
            .selection_input
            .replace(Some(LabelSelectionInput {
                drag,
                press,
                handlers: [begin, update, pressed, released],
            }));
    }

    fn record_action(&self, result: Result<(), LabelClassError>) {
        if let Err(error) = result {
            self.inner.action_error.replace(Some(error));
        }
    }

    fn pointer_selection(&self) -> LabelPointerSelection {
        self.inner.pointer_selection.get()
    }

    fn set_pointer_selection(&self, change: impl FnOnce(&mut LabelPointerSelection)) {
        let mut state = self.inner.pointer_selection.get();
        change(&mut state);
        self.inner.pointer_selection.set(state);
    }

    fn scalar_at(&self, point: crate::gdk_event::GdkEventPoint) -> Result<usize, LabelClassError> {
        Ok(self.render_with(|render| render.scalar_at(point))?)
    }

    // Links take the press first: the primary button arms activation, a nonselectable label
    // stops there, and a selectable one grabs focus and selects a word or everything.
    fn selection_pressed(
        &self,
        gesture: &crate::gesture::Gesture,
        press: &crate::gesture::GesturePress,
    ) -> Result<(), LabelClassError> {
        use crate::gesture::EventSequenceState;
        let sequence = gesture.get_current_sequence();
        let button = gesture.get_current_button();
        let source = self.snapshot();
        let link = match self.hit_link(press.position) {
            Ok(index) => index.map(|index| source.links[index].bytes.start),
            Err(_) => None,
        };
        self.update_link_pointer(link)?;
        let _ = gesture.set_sequence_state(sequence, EventSequenceState::Claimed);
        if link.is_some() && button == crate::gdk_event::GDK_BUTTON_PRIMARY {
            self.set_link_pointer_pressed(true)?;
        }
        if !source.selectable {
            if link.is_none() {
                let _ = gesture.set_state(EventSequenceState::Denied);
            }
            return Ok(());
        }
        if button != crate::gdk_event::GDK_BUTTON_PRIMARY {
            return Ok(());
        }
        if !self.widget().has_focus() {
            self.set_pointer_selection(|state| state.in_click = true);
            let focused = self.widget().grab_focus();
            self.set_pointer_selection(|state| state.in_click = false);
            focused?;
        }
        match press.count {
            LABEL_ALL_PRESS => {
                let count = Self::selection_scalars(&self.snapshot());
                self.select_scalars(0, count)?;
            }
            LABEL_WORD_PRESS => {
                self.set_pointer_selection(|state| state.select_words = true);
                self.select_word()?;
            }
            _ => self.set_pointer_selection(|state| state.select_words = false),
        }
        Ok(())
    }

    // A single release inside a selection that was never dragged collapses it there; otherwise
    // a clicked link with no selection activates.
    fn selection_released(
        &self,
        gesture: &crate::gesture::Gesture,
        press: &crate::gesture::GesturePress,
    ) -> Result<(), LabelClassError> {
        if !gesture.handles_sequence(gesture.get_current_sequence()) || press.count != 1 {
            return Ok(());
        }
        if self.pointer_selection().in_drag {
            self.set_pointer_selection(|state| state.in_drag = false);
            let index = self.scalar_at(press.position)?;
            return Ok(self.select_scalars(index, index)?);
        }
        self.release_link_pointer().map(|_| ())
    }

    // Shift extends or truncates an existing range with the anchor opposite the press; a press
    // inside the range may still collapse it on release; any other press starts a new range.
    fn selection_drag_begin(
        &self,
        gesture: &crate::gesture::Gesture,
        start: crate::gdk_event::GdkEventPoint,
    ) -> Result<(), LabelClassError> {
        let source = self.snapshot();
        if !source.selectable {
            let _ = gesture.set_state(crate::gesture::EventSequenceState::Denied);
            return Ok(());
        }
        let index = self.scalar_at(start)?;
        let bounds = source.selection.bounds();
        let (mut min, mut max) = (bounds.start, bounds.end);
        let shift = gesture
            .get_last_event(gesture.get_current_sequence())
            .and_then(|event| event.get_state())
            .is_some_and(|state| state & crate::accelerator::ACCEL_SHIFT != 0);
        if !source.selection.is_empty() && shift {
            if index > min && index < max {
                if index - min > max - index {
                    max = index;
                } else {
                    min = index;
                }
            } else {
                min = min.min(index);
                max = max.max(index);
            }
            if index == min {
                std::mem::swap(&mut min, &mut max);
            }
            return Ok(self.select_scalars(min, max)?);
        }
        if min < max && (min..=max).contains(&index) {
            self.set_pointer_selection(|state| {
                state.in_drag = !state.select_words;
                state.drag_start = start;
            });
            return Ok(());
        }
        Ok(self.select_scalars(index, index)?)
    }

    // Dragging moves the cursor end, by whole words after a double press. A drag that starts
    // inside the selection only clears the pending collapse once it passes the threshold.
    fn selection_drag_update(
        &self,
        gesture: &crate::gesture::Gesture,
        offset: crate::gdk_event::GdkEventPoint,
    ) -> Result<(), LabelClassError> {
        let Some(start) = gesture.get_start_point() else {
            return Ok(());
        };
        let point = crate::gdk_event::GdkEventPoint {
            x: start.x + offset.x,
            y: start.y + offset.y,
        };
        let state = self.pointer_selection();
        if state.in_drag {
            let moved = self.widget().drag_check_threshold(
                state.drag_start.x as i32,
                state.drag_start.y as i32,
                point.x as i32,
                point.y as i32,
            )?;
            if moved {
                self.set_pointer_selection(|state| state.in_drag = false);
                self.begin_selection_drag(gesture, state.drag_start);
            }
            return Ok(());
        }
        let index = self.scalar_at(point)?;
        let source = self.snapshot();
        let selection = source.selection;
        if !state.select_words {
            return Ok(self.select_scalars(selection.anchor, index)?);
        }
        let min = label_move_words(&source, index, -1)?;
        let max = label_move_words(&source, index, 1)?;
        let (mut anchor, mut end) = (selection.anchor, selection.cursor);
        let bounds = selection.bounds();
        if min < bounds.start {
            anchor = min;
            end = bounds.end;
        } else if bounds.end < max {
            anchor = max;
            end = bounds.start;
        } else if anchor == bounds.start {
            if anchor != min {
                anchor = max;
            }
        } else if anchor != max {
            anchor = min;
        }
        Ok(self.select_scalars(anchor, end)?)
    }

    // GTK drags the selected text as a COPY of the text targets from the press point; the data
    // comes from the class drag-data-get, and the drag runs on the widget's event runtime.
    fn begin_selection_drag(
        &self,
        gesture: &crate::gesture::Gesture,
        start: crate::gdk_event::GdkEventPoint,
    ) {
        let widget = self.widget().clone();
        let Some(runtime) = widget.current_event_runtime().ok().flatten() else {
            return;
        };
        let targets = crate::selection_data::SharedTargetList::new(&[]);
        if targets.add_text_targets(0, None).is_err() {
            return;
        }
        let event = gesture.get_last_event(gesture.get_current_sequence());
        let actions = crate::gdk_drag::GdkDragActions::new([crate::gdk_drag::GdkDragAction::Copy]);
        let _ = runtime.context().spawn_local(async move {
            let _ = widget
                .drag_begin_with_coordinates(
                    Some(&targets),
                    actions,
                    crate::gdk_event::GDK_BUTTON_PRIMARY,
                    event.as_ref(),
                    start.x as i32,
                    start.y as i32,
                )
                .await;
        });
    }

    // GTK select_word: the selection grows to the word boundaries around its cursor end.
    fn select_word(&self) -> Result<(), LabelPolicyError> {
        let source = self.snapshot();
        let selection = source.selection;
        let start = label_move_words(&source, selection.cursor, -1)?;
        let end = label_move_words(&source, selection.cursor, 1)?;
        let bounds = selection.bounds();
        self.select_scalars(bounds.start.min(start), bounds.end.max(end))
    }

    // The PRIMARY clipboard of the widget's display (gtk_widget_get_clipboard), when it has one.
    fn primary_clipboard(&self) -> Option<crate::clipboard::Clipboard> {
        let selection =
            crate::selection_data::SelectionTarget::new(LABEL_PRIMARY_SELECTION).ok()?;
        self.widget().get_clipboard(selection).ok()
    }

    fn primary_owner(&self) -> crate::clipboard::ClipboardOwner {
        self.inner
            .primary_owner
            .borrow_mut()
            .get_or_insert_with(|| {
                crate::clipboard::ClipboardOwner::new(LabelPrimaryOwner(self.downgrade()))
            })
            .clone()
    }

    fn owns_primary(&self, clipboard: &crate::clipboard::Clipboard) -> bool {
        clipboard.get_owner().is_some_and(|owner| {
            owner
                .downcast_ref::<LabelPrimaryOwner>()
                .and_then(|owner| owner.0.upgrade())
                .is_some_and(|label| Rc::ptr_eq(&label.inner, &self.inner))
        })
    }

    // GTK select_region_index: a selected range claims PRIMARY with the text targets, served
    // from the current selection; a collapsed one releases a claim this label still holds.
    fn update_primary_selection(&self, source: &LabelSnapshot) {
        use crate::clipboard::{ClipboardClear, ClipboardError, ClipboardGet};
        let Some(clipboard) = self.primary_clipboard() else {
            return;
        };
        let future = if source.selectable && !source.selection.is_empty() {
            let targets = crate::selection_data::TEXT_ENCODING_TARGETS
                .iter()
                .map(|name| crate::selection_data::SelectionTarget::new(name))
                .collect::<Result<Vec<_>, _>>();
            let Ok(targets) = targets else {
                return;
            };
            let codec = |error: &dyn std::fmt::Debug| ClipboardError::Codec(format!("{error:?}"));
            let weak = self.downgrade();
            let get: ClipboardGet = Rc::new(move |clipboard, target, _| {
                let label = weak.upgrade().ok_or(ClipboardError::Closed)?;
                let mut data = crate::selection_data::SelectionData::new(
                    clipboard.get_selection(),
                    target.clone(),
                );
                let text = label.selected_text().map_err(|error| codec(&error))?;
                if let Some(text) = text {
                    data.set_text(&text).map_err(|error| codec(&error))?;
                }
                Ok(data)
            });
            let weak = self.downgrade();
            let clear: ClipboardClear = Rc::new(move |_| {
                if let Some(label) = weak.upgrade() {
                    label.collapse_lost_selection();
                }
            });
            let owner = self.primary_owner();
            let claim = clipboard.set_with_owner(targets, get, Some(clear), &owner);
            Box::pin(async move { claim.await.map(|_| ()) })
                as crate::clipboard::ClipboardFuture<()>
        } else if self.owns_primary(&clipboard) {
            clipboard.clear()
        } else {
            return;
        };
        let _ = clipboard.main_context().spawn_local(async move {
            let _ = future.await;
        });
    }

    // GTK clear_text_callback: losing PRIMARY moves the anchor onto the cursor without notifying.
    fn collapse_lost_selection(&self) {
        let source = self.snapshot();
        if source.selection.is_empty() {
            return;
        }
        let mut next = (*source).clone();
        next.selection.anchor = next.selection.cursor;
        self.inner.snapshot.replace(Rc::new(next));
        let _ = self.widget().queue_draw();
    }
}

/// Strip mnemonic underscores: returns display text, underlined scalar positions and the first
/// marked scalar. A doubled underscore yields a literal one.
pub(super) fn label_parse(source: &str, enabled: bool) -> (String, Vec<usize>, Option<char>) {
    if !enabled {
        return (source.to_owned(), Vec::new(), None);
    }
    let mut text = String::with_capacity(source.len());
    let mut positions = Vec::new();
    let mut pending = false;
    let mut mnemonic = None;
    let mut index = 0usize;
    for character in source.chars() {
        if !pending && character == '_' {
            pending = true;
            continue;
        }
        if pending && character != '_' {
            positions.push(index);
            mnemonic.get_or_insert(character);
        }
        text.push(character);
        index += 1;
        pending = false;
    }
    (text, positions, mnemonic)
}

// Dropping a registration retires only its own admissions, even if a callback re-added the same
// key and target; registry mutations finish before Window key invalidation.
struct LabelMnemonicRegistration {
    bindings: Vec<(WeakWidgetState, WidgetMnemonicAdmission)>,
    window: Option<crate::window::WeakWindow>,
}

impl Drop for LabelMnemonicRegistration {
    fn drop(&mut self) {
        for (root, admission) in &self.bindings {
            if let Some(root) = root.upgrade() {
                root.retire_mnemonic_admission(*admission);
            }
        }
    }
}

fn invalidate_mnemonic_window(window: Option<crate::window::WeakWindow>) {
    if let Some(window) = window.and_then(|window| window.upgrade()) {
        if !window.widget().is_destroyed() {
            let _ = window.invalidate_mnemonic_registry();
        }
    }
}

impl Label {
    pub(super) fn clear_mnemonic_registration(&self) {
        let retired = self.inner.mnemonic_registration.take();
        let window = retired
            .as_ref()
            .and_then(|registration| registration.window.clone());
        drop(retired);
        invalidate_mnemonic_window(window);
    }

    pub(super) fn synchronize_mnemonic_registration(&self) -> Result<(), WidgetError> {
        let retired = self.inner.mnemonic_registration.take();
        let old_window = retired
            .as_ref()
            .and_then(|registration| registration.window.clone());
        drop(retired);
        let result = self.register_mnemonic();
        let new_window = self
            .inner
            .mnemonic_registration
            .borrow()
            .as_ref()
            .and_then(|registration| registration.window.clone());
        invalidate_mnemonic_window(old_window);
        invalidate_mnemonic_window(new_window);
        result
    }

    // Popup Menu has an independent key scope; MenuBar also participates in its
    // actual containing Window. Detached menus stay locally usable.
    fn register_mnemonic(&self) -> Result<(), WidgetError> {
        let window = self.widget().containing_window()?;
        self.synchronize_mnemonic_visibility(window.as_ref())?;
        let key = self.snapshot().mnemonic_keyval;
        if key == crate::keysym::KEYVAL_VOID_SYMBOL {
            return Ok(());
        }
        let mut menu = None;
        let mut current = self.widget().checked_container_parent()?;
        while let Some(parent) = current {
            if parent.has_style_type("GtkMenuShell") {
                menu = Some(parent);
                break;
            }
            current = parent.checked_container_parent()?;
        }
        let mut registration = LabelMnemonicRegistration {
            bindings: Vec::new(),
            window: None,
        };
        if let Some(menu) = &menu {
            let admission = menu.admit_mnemonic_target(key, self.widget())?;
            registration.bindings.push((menu.downgrade(), admission));
        }
        let popup = menu
            .as_ref()
            .is_some_and(|menu| menu.has_style_type("GtkMenu"));
        if let Some(window) = window.filter(|_| !popup) {
            let root = window.widget();
            let admission = root.admit_mnemonic_target(key, self.widget())?;
            registration.bindings.push((root.downgrade(), admission));
            registration.window = Some(window.downgrade());
        }
        if !registration.bindings.is_empty() {
            self.inner.mnemonic_registration.replace(Some(registration));
        }
        Ok(())
    }

    pub(crate) fn mnemonics_visible(&self) -> bool {
        self.inner.mnemonics_visible.get()
    }

    pub(super) fn set_mnemonics_visible(&self, visible: bool) -> Result<(), WidgetError> {
        if self.inner.mnemonics_visible.replace(visible) != visible {
            self.widget().queue_resize()?;
            self.widget().queue_draw()?;
        }
        Ok(())
    }

    // Hierarchy changes initialize from the actual Window. Text/key changes in
    // that same Window must preserve a menubar's local underline override.
    fn synchronize_mnemonic_visibility(
        &self,
        window: Option<&crate::window::Window>,
    ) -> Result<(), WidgetError> {
        let previous = self.inner.mnemonic_window.borrow().clone();
        let previous = previous.and_then(|window| window.upgrade());
        if previous.as_ref().map(crate::window::Window::owner_id)
            == window.map(crate::window::Window::owner_id)
        {
            return Ok(());
        }
        if let Some(window) = window {
            window.ensure_mnemonic_visibility_observer();
        }
        self.inner
            .mnemonic_window
            .replace(window.map(crate::window::Window::downgrade));
        if let Some(window) = window {
            self.set_mnemonics_visible(window.get_mnemonics_visible())?;
        }
        Ok(())
    }

    pub fn get_mnemonic_widget(&self) -> Option<WidgetState> {
        let target = self.inner.mnemonic_widget.borrow().clone();
        target.and_then(|target| target.upgrade())
    }

    pub(super) fn notify_mnemonic_widget(&self) {
        self.notify("mnemonic-widget");
    }

    pub fn set_mnemonic_widget(&self, target: Option<&WidgetState>) -> Result<(), WidgetError> {
        self.widget().ensure_live()?;
        self.link_mnemonic_widget(target)
    }

    // The destroy class handler unlinks through here after the label is marked destroyed.
    fn link_mnemonic_widget(&self, target: Option<&WidgetState>) -> Result<(), WidgetError> {
        if let Some(target) = target {
            target.prepare_mnemonic_label_link()?;
        }
        let previous = self
            .inner
            .mnemonic_widget
            .replace(target.map(WidgetState::downgrade));
        let identity = Rc::as_ptr(&self.inner);
        if let Some(previous) = previous.and_then(|previous| previous.upgrade()) {
            previous.unlink_mnemonic_label(identity);
        }
        if let Some(target) = target {
            target.unlink_mnemonic_label(identity);
            target
                .inner
                .mnemonic_labels
                .borrow_mut()
                .push(self.downgrade());
            target
                .inner
                .mnemonic_target_watchers
                .borrow_mut()
                .push(self.downgrade());
        }
        self.notify_mnemonic_widget();
        Ok(())
    }
}
