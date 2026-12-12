//! Module: hex_toolkit.entry
//! Purpose: Compose local widget state, Unicode cursor editing and Entry controls.
//! Created: 2026-10-05
//! Architecture: EditableModel owns editing; WidgetState gates input. Actions, display, progress,
//! popup, clipboard and icon-drag services take explicit focus, direction, clock and metrics.
//! Default activation finds the final-root Window unless a weak Button override is bound.
//! Native focus, IME, CSS/font discovery stay external; masking does not secure stored text.
//! Provenance: GTK3.24.52 gtkentry.c, GTK Team, LGPL-2.0-or-later; progress tracker
//! derives from gtkprogresstracker.c, Endless Mobile, LGPL-2.1-or-later.

use crate::editable::{
    EditableBuffer, EditableBufferReplacementChange, EditableChange, EditableEndpointRequest,
    EditableError, EditableModel, EditableSnapshot, MAX_EDITABLE_CHARACTERS,
};
use crate::geometry::{GdkRectangle, PixelRect};
use crate::identity::OwnerId;
use crate::layout::{MAX_PIXEL_COUNT, RequestedSize};
use crate::signal::{HandledSignal, HandlerId, Signal};
use crate::widget::{Button, PropertyChange, WeakButton, WidgetChange, WidgetError, WidgetState};
use crate::widget_layout::{WidgetLayoutAxis, WidgetLayoutDirection};
use std::cell::{Cell, RefCell};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::rc::{Rc, Weak};

mod paste;
pub use paste::*;

/// Obscured glyph used until a font map lets find_invisible_char check coverage.
pub const DEFAULT_ENTRY_MASK_CHARACTER: char = '\u{2022}';
/// find_invisible_char candidates: black circle, bullet, heavy and sixteen-pointed asterisks.
const ENTRY_INVISIBLE_CANDIDATES: [char; 4] = ['\u{25CF}', '\u{2022}', '\u{2731}', '\u{273A}'];
const ENTRY_FALLBACK_INVISIBLE_CHAR: char = '*';
/// GTK's ordinary Entry core fallback width in logical pixels, before CSS/base policy.
pub const DEFAULT_ENTRY_WIDTH: u32 = 150;
/// Entry activity starts with this clamped fraction of the available width.
pub const DEFAULT_ENTRY_PROGRESS_PULSE_STEP: f64 = 0.1;
/// Nanoseconds per source Entry tracker iteration.
pub const ENTRY_PROGRESS_TRACKER_DURATION_NS: u64 = 1_000_000_000;
/// Movement is skipped after this many pulse intervals, without resetting cadence.
pub const ENTRY_PROGRESS_TIMEOUT_INTERVALS: u32 = 3;
pub const ENTRY_ICON_COUNT: usize = 2;
const ENTRY_POPUP_MENU_KEYVAL: u32 = 0xff67;
const ENTRY_POPUP_F10_KEYVAL: u32 = 0xffc7;
const ENTRY_CURSOR_BEFORE_PIXELS: i32 = 1;
const ENTRY_CURSOR_AFTER_PIXELS: i32 = ENTRY_CURSOR_BEFORE_PIXELS + 1;
const ENTRY_READ_ONLY_STYLE_CLASS: &str = "read-only";
const ENTRY_ATTRIBUTE_INDEX_TO_END: usize = u32::MAX as usize;
const ENTRY_UNALLOCATED_EXTENT: i32 = -1;
const ENTRY_EMPTY_ALLOCATION: GdkRectangle = GdkRectangle {
    x: 0,
    y: 0,
    width: 0,
    height: 0,
};
const ENTRY_PLACEHOLDER_CHANNEL: f64 = 0.5;
const ENTRY_MIN_CARET_WIDTH: f64 = 1.0;
const ENTRY_ICON_DRAG_BUTTON: u32 = 1;
const ENTRY_NS_PER_US: u64 = 1000;
/// Presses that select the whole line, as GTK's triple click.
const ENTRY_LINE_PRESSES: u32 = 3;
/// gtk_entry_realize's text_area interests beyond the widget's own event mask; GTK 3.24 selects
/// no motion hint there (V/probes/gdk-fix-xi2/hintmask_probe.c).
const ENTRY_TEXT_AREA_EVENTS: crate::gdk_event::GdkEventMask =
    crate::gdk_event::GdkEventMask::BUTTON_PRESS
        .union(crate::gdk_event::GdkEventMask::BUTTON_RELEASE)
        .union(crate::gdk_event::GdkEventMask::BUTTON1_MOTION)
        .union(crate::gdk_event::GdkEventMask::BUTTON3_MOTION)
        .union(crate::gdk_event::GdkEventMask::POINTER_MOTION)
        .union(crate::gdk_event::GdkEventMask::ENTER_NOTIFY)
        .union(crate::gdk_event::GdkEventMask::LEAVE_NOTIFY);
/// Smallest native extent of the text area window; X windows cannot be empty.
const ENTRY_TEXT_AREA_MIN_EXTENT: i32 = 1;
/// The cursor name GTK gives a sensitive Entry's text area and plain icons.
const ENTRY_TEXT_CURSOR: &str = "text";

/// Advisory GTK input purpose. Values do not filter text or alter masking;
/// native input methods and on-screen keyboard behavior remain external.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(i32)]
pub enum EntryInputPurpose {
    #[default]
    FreeForm = 0,
    Alpha = 1,
    Digits = 2,
    Number = 3,
    Phone = 4,
    Url = 5,
    Email = 6,
    Name = 7,
    Password = 8,
    Pin = 9,
    Terminal = 10,
}

impl EntryInputPurpose {
    /// Admit only the pinned GTK enum domain; unknown values are preserved in the error.
    pub fn from_raw(value: i32) -> Result<Self, EntryError> {
        Ok(match value {
            0 => Self::FreeForm,
            1 => Self::Alpha,
            2 => Self::Digits,
            3 => Self::Number,
            4 => Self::Phone,
            5 => Self::Url,
            6 => Self::Email,
            7 => Self::Name,
            8 => Self::Password,
            9 => Self::Pin,
            10 => Self::Terminal,
            _ => return Err(EntryError::UnknownInputPurpose(value)),
        })
    }

    pub const fn raw(self) -> i32 {
        self as i32
    }
}

/// Validated advisory GTK hint bits. Contradictory known combinations are retained;
/// they do not transform text, discover IME capabilities or enable native UI.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EntryInputHints {
    bits: u32,
}

impl EntryInputHints {
    pub const NONE: Self = Self { bits: 0 };
    pub const SPELLCHECK: Self = Self { bits: 1 << 0 };
    pub const NO_SPELLCHECK: Self = Self { bits: 1 << 1 };
    pub const WORD_COMPLETION: Self = Self { bits: 1 << 2 };
    pub const LOWERCASE: Self = Self { bits: 1 << 3 };
    pub const UPPERCASE_CHARS: Self = Self { bits: 1 << 4 };
    pub const UPPERCASE_WORDS: Self = Self { bits: 1 << 5 };
    pub const UPPERCASE_SENTENCES: Self = Self { bits: 1 << 6 };
    pub const INHIBIT_OSK: Self = Self { bits: 1 << 7 };
    pub const VERTICAL_WRITING: Self = Self { bits: 1 << 8 };
    pub const EMOJI: Self = Self { bits: 1 << 9 };
    pub const NO_EMOJI: Self = Self { bits: 1 << 10 };
    /// Entire pinned known-bit domain, without conflict normalization.
    pub const ALL_KNOWN: Self = Self {
        bits: (1 << 11) - 1,
    };

    /// Reject unknown bits, retaining the complete requested mask in the error.
    pub fn from_bits(bits: u32) -> Result<Self, EntryError> {
        let unknown = bits & !Self::ALL_KNOWN.bits;
        if unknown != 0 {
            return Err(EntryError::UnknownInputHints { bits, unknown });
        }
        Ok(Self { bits })
    }

    pub const fn bits(self) -> u32 {
        self.bits
    }

    pub const fn contains(self, hints: Self) -> bool {
        self.bits & hints.bits == hints.bits
    }

    pub const fn union(self, hints: Self) -> Self {
        Self {
            bits: self.bits | hints.bits,
        }
    }
}

impl std::ops::BitOr for EntryInputHints {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        self.union(rhs)
    }
}

/// Input purpose, hints and caps-lock warning permission; no text or native context.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EntryInputPolicySnapshot {
    pub purpose: EntryInputPurpose,
    pub hints: EntryInputHints,
    pub caps_lock_warning: bool,
}

impl Default for EntryInputPolicySnapshot {
    fn default() -> Self {
        Self {
            purpose: EntryInputPurpose::FreeForm,
            hints: EntryInputHints::NONE,
            caps_lock_warning: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryInputPolicyChangeKind {
    Purpose,
    Hints,
    CapsLockWarning,
}

/// Changed-only input policy commit, delivered after the property notification.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EntryInputPolicyChange {
    pub kind: EntryInputPolicyChangeKind,
    pub before: EntryInputPolicySnapshot,
    pub after: EntryInputPolicySnapshot,
}

/// Caller-clock activity history. Zero pulse/frame times preserve GTK's startup
/// sentinels; the first nonzero frame anchors rather than advancing the tracker.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EntryProgressActivity {
    pub position: f64,
    /// True when traveling toward zero.
    pub backward: bool,
    pub previous_pulse_ns: u64,
    pub latest_pulse_ns: u64,
    pub last_frame_ns: u64,
    pub iteration: f64,
    pub last_iteration: f64,
}

/// Entry progress state: the pulse step is clamped (unlike ProgressBar) and sizes the activity
/// block; the fraction is in [0,1] and resets to zero on entering activity.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EntryProgressSnapshot {
    pub fraction: f64,
    pub pulse_step: f64,
    pub activity: Option<EntryProgressActivity>,
    /// Last accepted timestamp on the common caller clock.
    pub last_observed_time_ns: Option<u64>,
}

impl Default for EntryProgressSnapshot {
    fn default() -> Self {
        Self {
            fraction: 0.0,
            pulse_step: DEFAULT_ENTRY_PROGRESS_PULSE_STEP,
            activity: None,
            last_observed_time_ns: None,
        }
    }
}

impl EntryProgressSnapshot {
    /// Whether the source progress gadget is visible, independently of base visibility.
    pub fn visible(&self) -> bool {
        self.activity.is_some() || self.fraction > 0.0
    }

    /// Gadget geometry from resolved metrics: determinate width rounds ties-to-even, activity uses
    /// floor/ceil unmirrored; extra width stays signed. No CSS is read.
    pub fn geometry(
        &self,
        layout: EntryProgressLayout,
    ) -> Result<EntryProgressGeometry, EntryError> {
        check_progress_rect(layout.allocation)?;
        check_progress_rect(layout.clip)?;
        if layout.minimum_width > i32::MAX as u32 {
            return Err(EntryError::InvalidProgressGeometry);
        }
        let mut progress = None;
        if self.visible() {
            let minimum = f64::from(layout.minimum_width);
            let extra = f64::from(layout.allocation.width()) - minimum;
            let (offset, width) = match self.activity {
                Some(activity) => (
                    (activity.position * extra).floor(),
                    minimum + (self.pulse_step * extra).ceil(),
                ),
                None => {
                    let width = minimum + (self.fraction * extra).round_ties_even();
                    match layout.direction {
                        WidgetLayoutDirection::RightToLeft => {
                            (f64::from(layout.allocation.width()) - width, width)
                        }
                        WidgetLayoutDirection::LeftToRight => (0.0, width),
                    }
                }
            };
            if width < 0.0 || width > f64::from(i32::MAX) {
                return Err(EntryError::InvalidProgressGeometry);
            }
            let rect = PixelRect::new(
                layout.allocation.x() + offset as i64,
                layout.allocation.y(),
                width as u32,
                layout.allocation.height(),
            )
            .map_err(|_| EntryError::InvalidProgressGeometry)?;
            check_progress_rect(rect)?;
            progress = Some(rect);
        }
        Ok(EntryProgressGeometry {
            source: *self,
            layout,
            progress,
        })
    }
}

/// Caller-resolved progress allocation, minimum width and sample clip in logical pixels; the
/// minimum is for this allocation height. CSS allocation and clip discovery are caller duties.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EntryProgressLayout {
    /// Source gadget's content allocation, before its own style inset.
    pub allocation: PixelRect,
    /// Explicit paint clip; it does not change the source allocation formula.
    pub clip: PixelRect,
    pub minimum_width: u32,
    /// Direction affects determinate growth only.
    pub direction: WidgetLayoutDirection,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EntryProgressGeometry {
    source: EntryProgressSnapshot,
    layout: EntryProgressLayout,
    progress: Option<PixelRect>,
}

impl EntryProgressGeometry {
    pub const fn source(&self) -> EntryProgressSnapshot {
        self.source
    }

    pub const fn layout(&self) -> EntryProgressLayout {
        self.layout
    }

    pub const fn progress(&self) -> Option<PixelRect> {
        self.progress
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryProgressChangeKind {
    /// Determinate setter, including activity exit.
    Fraction,
    PulseStep,
    Pulse,
    Frame,
}

/// Source property notified by a progress change.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryProgressProperty {
    Fraction,
    PulseStep,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EntryProgressChange {
    pub kind: EntryProgressChangeKind,
    pub before: EntryProgressSnapshot,
    pub after: EntryProgressSnapshot,
    pub notified: Option<EntryProgressProperty>,
}

fn check_progress_rect(rect: PixelRect) -> Result<(), EntryError> {
    let fits = |value: i64| i32::try_from(value).is_ok();
    if rect.width() > i32::MAX as u32
        || rect.height() > i32::MAX as u32
        || !fits(rect.x())
        || !fits(rect.y())
        || !fits(rect.right())
        || !fits(rect.bottom())
    {
        return Err(EntryError::InvalidProgressGeometry);
    }
    Ok(())
}

/// Presentation and horizontal requisition policy: nullable and empty placeholders differ, negative
/// direct widths select GTK's default. Alignment in [0,1], mirrored only for explicit RTL.
#[derive(Clone, Debug, PartialEq)]
pub struct EntryDisplayPolicy {
    pub placeholder_text: Option<String>,
    pub xalign: f32,
    /// Minimum character count, or a negative fallback selector.
    pub width_chars: i32,
    /// Natural character count, or a negative minimum-width selector.
    pub max_width_chars: i32,
    pub has_frame: bool,
}

impl Default for EntryDisplayPolicy {
    fn default() -> Self {
        Self {
            placeholder_text: None,
            xalign: 0.0,
            width_chars: -1,
            max_width_chars: -1,
            has_frame: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryDisplayChangeKind {
    PlaceholderText,
    Alignment,
    WidthChars,
    MaxWidthChars,
    HasFrame,
}

#[derive(Clone, Debug, PartialEq)]
pub struct EntryDisplayChange {
    pub kind: EntryDisplayChangeKind,
    pub previous: EntryDisplayPolicy,
    pub current: EntryDisplayPolicy,
}

/// Display source selected using explicit local focus and current buffer emptiness.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryDisplayKind {
    Text,
    Masked,
    /// Empty, unfocused Entry with a non-null placeholder, even when obscured.
    Placeholder,
}

/// Display capture with no cleartext when masked; focus and direction are caller observations.
/// Endpoints and count are Unicode scalars.
#[derive(Clone, Debug, PartialEq)]
pub struct EntryDisplaySnapshot {
    pub policy: EntryDisplayPolicy,
    pub presentation: EntryPresentation,
    pub kind: EntryDisplayKind,
    pub text: String,
    pub focused: bool,
    pub selection_anchor: usize,
    pub cursor: usize,
    pub character_count: usize,
    pub direction: WidgetLayoutDirection,
}

impl EntryDisplaySnapshot {
    /// Fraction positioning a fitting text block; overflowing cursor scrolling is external.
    pub fn horizontal_fraction(&self) -> f64 {
        match self.direction {
            WidgetLayoutDirection::LeftToRight => f64::from(self.policy.xalign),
            WidgetLayoutDirection::RightToLeft => 1.0 - f64::from(self.policy.xalign),
        }
    }

    /// Visible selected text; obscured, placeholder or collapsed sources return None.
    pub fn selected_text(&self) -> Option<String> {
        if self.kind != EntryDisplayKind::Text
            || !self.presentation.text_visible
            || self.selection_anchor == self.cursor
        {
            return None;
        }
        let start = self.selection_anchor.min(self.cursor);
        let end = self.selection_anchor.max(self.cursor);
        let byte = |index| scalar_byte(&self.text, index);
        Some(self.text[byte(start)..byte(end)].to_owned())
    }
}

/// Byte offset of a scalar index, clamped to the end of the text.
fn scalar_byte(text: &str, index: usize) -> usize {
    text.char_indices()
        .nth(index)
        .map_or(text.len(), |(byte, _)| byte)
}

/// Layout text with preedit inserted at the cursor; blank feedback keeps the space or star
/// fallback while paint gets an empty string. Placeholder layout keeps raw preedit length.
#[derive(Clone, Debug, PartialEq)]
pub struct EntryLayoutSnapshot {
    display: EntryDisplaySnapshot,
    text: String,
    preedit: crate::im_context::ImPreedit,
    insertion_byte: usize,
    index_preedit_bytes: usize,
    invisible_character_set: bool,
    attributes: Option<crate::widget::LabelAttributes>,
    tabs: Option<crate::text_attributes::TextTabArray>,
}

/// Paint selection in layout scalars; explicit blank feedback has no visible selection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EntryLayoutSelection {
    pub anchor: usize,
    pub cursor: usize,
    pub character_count: usize,
}

/// Cursor geometry from this Entry's laid-out cursor and font metrics, in adjustment pixels.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EntryCursorAdjustmentGeometry {
    pub content_x: i32,
    pub layout_x: i32,
    pub cursor_x: i32,
    pub approximate_character_width: i32,
}

/// Logical integer pixels from the displayed layout; a dragged selection handle replaces both
/// cursors. Layout engines resolve bidi carets; scrolling never guesses them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EntryScrollGeometry {
    pub text_width: i32,
    pub viewport_width: i32,
    pub strong_cursor_x: i32,
    pub weak_cursor_x: i32,
    pub dragged_selection_bound_x: Option<i32>,
}

impl EntryLayoutSnapshot {
    pub(crate) fn standard_cursor_byte(&self) -> Result<usize, EntryError> {
        if self.display.kind == EntryDisplayKind::Placeholder || self.suppresses_text_paint() {
            return Ok(0);
        }
        let scalar = self.display.cursor + self.preedit.cursor_characters;
        if scalar > self.text.chars().count() {
            return Err(EntryError::InvalidCursorBoundary);
        }
        Ok(scalar_byte(&self.text, scalar))
    }

    pub fn display(&self) -> &EntryDisplaySnapshot {
        &self.display
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub(crate) fn suppresses_text_paint(&self) -> bool {
        self.display.kind == EntryDisplayKind::Masked
            && self.display.presentation.mask_character == '\0'
            && self.invisible_character_set
    }

    pub(crate) fn paint_text(&self) -> &str {
        if self.suppresses_text_paint() {
            ""
        } else {
            &self.text
        }
    }

    pub fn preedit(&self) -> &crate::im_context::ImPreedit {
        &self.preedit
    }

    pub fn attributes(&self) -> Option<&crate::widget::LabelAttributes> {
        self.attributes.as_ref()
    }

    pub fn tabs(&self) -> Option<&crate::text_attributes::TextTabArray> {
        self.tabs.as_ref()
    }

    pub fn preedit_byte_range(&self) -> std::ops::Range<usize> {
        self.insertion_byte..self.insertion_byte + self.preedit.text.len()
    }

    // Splice display-byte ranges as Pango does: stretch covering attributes, shift later ranges,
    // overlay IM ranges. User list and IM snapshots stay unchanged.
    pub fn layout_attributes(&self) -> Option<crate::widget::LabelAttributes> {
        if self.suppresses_text_paint() {
            return None;
        }
        let length = self.preedit.text.len();
        if length == 0 {
            return self.attributes.clone();
        }
        let add = |index: usize, amount: usize| {
            index
                .saturating_add(amount)
                .min(ENTRY_ATTRIBUTE_INDEX_TO_END)
        };
        let insertion = self.insertion_byte;
        let end = add(insertion, length);
        let base = self
            .attributes
            .as_ref()
            .map_or(&[][..], |list| list.entries());
        let mut entries: Vec<_> = base
            .iter()
            .map(|attribute| {
                let mut attribute = attribute.clone();
                if attribute.start_byte > insertion {
                    attribute.start_byte = add(attribute.start_byte, length);
                    attribute.end_byte = add(attribute.end_byte, length);
                } else if attribute.end_byte > insertion {
                    attribute.end_byte = add(attribute.end_byte, length);
                }
                attribute
            })
            .collect();
        for attribute in &self.preedit.attributes {
            let start_byte = add(attribute.start_byte, insertion).min(end);
            let end_byte = add(attribute.end_byte, insertion).min(end);
            if start_byte < end_byte {
                entries.push(crate::widget::LabelAttribute {
                    start_byte,
                    end_byte,
                    style: attribute.style.clone(),
                });
            }
        }
        (!entries.is_empty()).then(|| crate::widget::LabelAttributes::new(&entries))
    }

    pub fn layout_index_to_text_index(&self, index: i32) -> Result<i32, EntryError> {
        let index = i64::from(index);
        let start = self.insertion_byte as i64;
        let length = self.index_preedit_bytes as i64;
        let result = if index < start || length == 0 {
            index
        } else if index >= start + length {
            index - length
        } else {
            start
        };
        i32::try_from(result).map_err(|_| EntryError::InvalidDisplayMetrics)
    }

    pub fn text_index_to_layout_index(&self, index: i32) -> Result<i32, EntryError> {
        let mut result = i64::from(index);
        if result > self.insertion_byte as i64 {
            result += self.index_preedit_bytes as i64;
        }
        i32::try_from(result).map_err(|_| EntryError::InvalidDisplayMetrics)
    }

    pub fn selection(&self) -> EntryLayoutSelection {
        if self.suppresses_text_paint() {
            return EntryLayoutSelection {
                anchor: 0,
                cursor: 0,
                character_count: 0,
            };
        }
        let source = &self.display;
        let count = self.preedit.text.chars().count();
        let (anchor, cursor) = if source.selection_anchor == source.cursor {
            let cursor = source.cursor + self.preedit.cursor_characters;
            (cursor, cursor)
        } else if source.selection_anchor > source.cursor {
            (source.selection_anchor + count, source.cursor + count)
        } else {
            (source.selection_anchor, source.cursor)
        };
        EntryLayoutSelection {
            anchor,
            cursor,
            character_count: source.character_count + count,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryClipboardKind {
    Copy,
    Cut,
}

/// Copy/cut action payload with the display state captured at admission.
#[derive(Clone, Debug, PartialEq)]
pub struct EntryClipboardRequest {
    pub kind: EntryClipboardKind,
    pub display: EntryDisplaySnapshot,
    pub editable: bool,
}

/// Resolved Entry-core metrics in logical pixels: font widths approximate, icon widths totals,
/// Spin minimum applies only to the caller-resolved Spin body. CSS and margins excluded.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EntryHorizontalMetrics {
    pub approximate_character_width: f64,
    pub approximate_digit_width: f64,
    pub icon_width: u32,
    pub spin_minimum: Option<u32>,
}

/// Logical cursor navigation; visible text shares the GTK boundary profile.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryCursorMovement {
    Backward,
    Forward,
    Start,
    End,
}

/// Obscured text repeats the selected scalar; zero suppresses painting, automatic zero uses the
/// star fallback. Named setters accept any scalar including zero.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EntryPresentation {
    pub text_visible: bool,
    pub mask_character: char,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EntryInvisibleCharacterSnapshot {
    pub character: char,
    pub explicitly_set: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryInvisibleCharacterChangeKind {
    Explicit,
    Character,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EntryInvisibleCharacterChange {
    pub kind: EntryInvisibleCharacterChangeKind,
    pub before: EntryInvisibleCharacterSnapshot,
    pub after: EntryInvisibleCharacterSnapshot,
}

/// Activation payload; actual text is deliberately not redacted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EntryActivation {
    pub editable: EditableSnapshot,
    pub presentation: EntryPresentation,
}

/// Run-last overwrite request; callbacks may return true to suppress the default toggle.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EntryOverwriteRequest {
    pub overwrite_mode: bool,
    pub editable: EditableSnapshot,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryDirectionControl {
    Continue,
    Stop,
}

/// Source GtkDeleteType choices; line and paragraph operations address the whole Entry buffer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryDeleteType {
    Characters,
    Words,
    WordEnds,
    DisplayLines,
    DisplayLineEnds,
    Paragraphs,
    /// Cursor to the selected end, even when count is zero.
    ParagraphEnds,
    Whitespace,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EntryDeleteRequest {
    pub kind: EntryDeleteType,
    pub count: i32,
    pub editable: EditableSnapshot,
    pub presentation: EntryPresentation,
}

/// GtkMovementStep selectors; line and page steps leave a single-line Entry cursor in place.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryMovementStep {
    LogicalPositions,
    VisualPositions,
    Words,
    DisplayLines,
    DisplayLineEnds,
    Paragraphs,
    ParagraphEnds,
    Pages,
    BufferEnds,
    HorizontalPages,
}

/// Movement payload; the caller supplies the resolved direction used for word-count reversal.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EntryMoveRequest {
    pub step: EntryMovementStep,
    pub count: i32,
    pub extend_selection: bool,
    pub resolved_direction: WidgetLayoutDirection,
    pub editable: EditableSnapshot,
    pub presentation: EntryPresentation,
}

/// Why activate_default did or did not ask the containing Window to activate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryWindowActivationCondition {
    Admitted,
    /// The default is this Entry, so activation would loop back to it.
    DefaultIsEntry,
    /// This Entry has focus and the default is missing or insensitive.
    FocusedWithoutSensitiveDefault,
}

/// One containing-Window activation: the Window and default target captured before it, the
/// Window's full report (None when the condition refused it) and the summary copied once.
#[derive(Clone)]
pub struct EntryWindowActivation {
    pub window: crate::window::Window,
    pub default: Option<crate::window::WindowDefaultTarget>,
    pub condition: EntryWindowActivationCondition,
    pub activated: Option<bool>,
    pub report: Option<crate::window::WindowDefaultActivation>,
    pub summary: EntryWindowSummary,
}

/// Widget-free copy of one containing-Window activation history, fixed when it completes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EntryWindowSummary {
    pub condition: EntryWindowActivationCondition,
    pub window: Option<crate::window::WindowDefaultSummary>,
}

/// Rejected user action or presentation value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryError {
    Widget(WidgetError),
    CursorBlink(crate::cursor_blink::CursorBlinkError),
    BlinkController,
    Editable(EditableError),
    /// NUL and control characters cannot serve as a display mask.
    InvalidMask,
    CursorBoundary(crate::text_boundaries::CursorBoundaryError),
    /// A supplied overwrite endpoint must follow the cursor within current text.
    InvalidCursorBoundary,
    /// Visual movement over mixed-direction text needs Pango run-order cursor traversal.
    VisualLayoutRequired,
    ClipboardUnavailable,
    ClipboardDisplayMismatch,
    /// Alignment must be finite before source clamping.
    InvalidAlignment,
    /// Logical metrics are nonfinite, negative or outside the supported pixel domain.
    InvalidDisplayMetrics,
    /// Character multiplication or request exceeds the signed pixel domain.
    DisplayRequestOverflow,
    AllocationGeometryUnavailable,
    UnknownInputPurpose(i32),
    /// Unsupported hint mask: bits retains the request and unknown its unrecognized portion.
    UnknownInputHints {
        bits: u32,
        unknown: u32,
    },
    /// Progress inputs must be finite before clamping.
    InvalidProgressValue,
    /// Pulse and frame times must not move backward on the common caller clock.
    ProgressClockBackwards,
    ProgressInactive,
    /// Resolved geometry lies outside the finite signed GTK pixel domain.
    InvalidProgressGeometry,
    InvalidProperty,
    InputMethod,
    /// The exact CSS failure remains available through take_style_error.
    Style,
    /// No emoji chooser is configured for insert-emoji.
    EmojiChooserUnavailable,
    /// An icon setter rejected its image content.
    IconContent,
    /// The pointer gesture controller refused installation or a sequence claim.
    PointerGesture,
    /// The enable-emoji-completion popover could not be built.
    EmojiCompletion,
    /// A text drag or drop step failed; take_interaction_error keeps the detail.
    DragAndDrop,
    /// An icon input window could not be created, shown or hidden (detail as for drags).
    IconWindow,
    /// A touch handle, magnifier or selection bubble step failed (detail as for drags).
    TouchSelection,
}

impl fmt::Display for EntryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "entry error: {self:?}")
    }
}

impl std::error::Error for EntryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error),
            Self::CursorBlink(error) => Some(error),
            Self::Editable(error) => Some(error),
            Self::CursorBoundary(error) => Some(error),
            _ => None,
        }
    }
}

impl From<WidgetError> for EntryError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<EditableError> for EntryError {
    fn from(error: EditableError) -> Self {
        Self::Editable(error)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryTextActionKind {
    InsertAtCursor,
    Backspace,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryTextActionPhase {
    Ordinary,
    After,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EntryTextActionRequest {
    pub kind: EntryTextActionKind,
    pub text: String,
    pub source: EditableSnapshot,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryPopupKind {
    ContextMenu,
    Touch,
}

#[derive(Clone)]
pub struct EntryPopupTrigger {
    pub kind: EntryPopupKind,
    pub event: Option<crate::gdk_event::GdkEvent>,
}

#[derive(Debug)]
pub enum EntryPopupError {
    Entry(EntryError),
    Popover(crate::popover::PopoverError),
    MissingProvider,
    InvalidPopup,
}

impl fmt::Display for EntryPopupError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "Entry popup: {self:?}")
    }
}

impl std::error::Error for EntryPopupError {}

impl From<EntryError> for EntryPopupError {
    fn from(error: EntryError) -> Self {
        Self::Entry(error)
    }
}

impl From<crate::popover::PopoverError> for EntryPopupError {
    fn from(error: crate::popover::PopoverError) -> Self {
        Self::Popover(error)
    }
}

/// Provider returns a hidden popup anchored to this Entry (Menu for context, any widget for touch).
/// It owns menu policy, clipboard probing, localization and placement; capture the Entry weakly.
pub type EntryPopupProvider =
    Rc<dyn Fn(&Entry, &EntryPopupTrigger) -> Result<crate::popover::Popover, EntryPopupError>>;

/// Normal, run-last class and after handlers see the same owner; stopping does not cancel
/// presentation, destroying the popup or Entry does.
pub struct EntryPopupRequest {
    pub entry: Entry,
    pub popup: crate::widget_object::OwnedWidget,
    pub kind: Option<EntryPopupKind>,
    pub trigger_event: Option<crate::gdk_event::GdkEvent>,
    stopped: Rc<Cell<bool>>,
}

impl EntryPopupRequest {
    pub fn stop_emission(&self) {
        self.stopped.set(true);
    }
}

/// Returning true is a handled class action, false chains the default. Popup population is void and
/// runs between normal and after handlers.
pub trait EntryClass {
    fn get_frame_size(&self, entry: &Entry) -> Result<GdkRectangle, EntryError> {
        entry.get_frame_size_default()
    }

    fn get_text_area_size(&self, entry: &Entry) -> Result<GdkRectangle, EntryError> {
        entry.get_text_area_size_default()
    }

    fn populate_popup(&self, _entry: &Entry, _popup: &crate::widget_object::OwnedWidget) {}

    fn preedit_changed(&self, _entry: &Entry, _text: &str) {}

    fn icon_press(&self, _entry: &Entry, _event: &EntryIconEvent) {}

    fn icon_release(&self, _entry: &Entry, _event: &EntryIconEvent) {}

    /// False chains the inherited default activation.
    fn activate(&self, _entry: &Entry, _event: &EntryActivation) -> bool {
        false
    }

    fn insert_at_cursor(&self, _entry: &Entry, _event: &EntryTextActionRequest) -> bool {
        false
    }

    fn backspace(&self, _entry: &Entry, _event: &EntryTextActionRequest) -> bool {
        false
    }

    fn toggle_overwrite(&self, _entry: &Entry, _event: &EntryOverwriteRequest) -> bool {
        false
    }

    fn toggle_direction(&self, _entry: &Entry, _direction: WidgetLayoutDirection) -> bool {
        false
    }

    fn delete_from_cursor(&self, _entry: &Entry, _event: &EntryDeleteRequest) -> bool {
        false
    }

    fn move_cursor(&self, _entry: &Entry, _event: &EntryMoveRequest) -> bool {
        false
    }

    fn copy_clipboard(&self, _entry: &Entry, _event: &EntryClipboardRequest) -> bool {
        false
    }

    fn cut_clipboard(&self, _entry: &Entry, _event: &EntryClipboardRequest) -> bool {
        false
    }

    fn paste_clipboard(&self, _entry: &Entry) -> bool {
        false
    }

    fn insert_emoji(&self, _entry: &Entry) -> bool {
        false
    }

    /// Text minimum width while width-chars is unset (gtk_entry_measure asks GtkSpinButton for
    /// its formatted bounds width); None keeps DEFAULT_ENTRY_WIDTH.
    fn text_minimum_width(&self, _entry: &Entry) -> Option<u32> {
        None
    }
}

struct DefaultEntryClass;

impl EntryClass for DefaultEntryClass {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryProperty {
    Attributes,
    Tabs,
    Completion,
    ActivatesDefault,
    Buffer,
    CapsLockWarning,
    CursorPosition,
    Editable,
    ShowEmojiIcon,
    EnableEmojiCompletion,
    HasFrame,
    InnerBorder,
    InputHints,
    InputPurpose,
    ImModule,
    InvisibleChar,
    InvisibleCharSet,
    MaxLength,
    MaxWidthChars,
    OverwriteMode,
    PlaceholderText,
    PopulateAll,
    ProgressFraction,
    ProgressPulseStep,
    ScrollOffset,
    SelectionBound,
    ShadowType,
    Text,
    TextLength,
    TruncateMultiline,
    Visibility,
    WidthChars,
    Xalign,
}

const ENTRY_PROPERTY_METADATA: &[(EntryProperty, &str)] = &[
    (EntryProperty::Attributes, "attributes"),
    (EntryProperty::Tabs, "tabs"),
    (EntryProperty::Completion, "completion"),
    (EntryProperty::ActivatesDefault, "activates-default"),
    (EntryProperty::Buffer, "buffer"),
    (EntryProperty::CapsLockWarning, "caps-lock-warning"),
    (EntryProperty::CursorPosition, "cursor-position"),
    (EntryProperty::Editable, "editable"),
    (EntryProperty::ShowEmojiIcon, "show-emoji-icon"),
    (
        EntryProperty::EnableEmojiCompletion,
        "enable-emoji-completion",
    ),
    (EntryProperty::HasFrame, "has-frame"),
    (EntryProperty::InnerBorder, "inner-border"),
    (EntryProperty::InputHints, "input-hints"),
    (EntryProperty::InputPurpose, "input-purpose"),
    (EntryProperty::ImModule, "im-module"),
    (EntryProperty::InvisibleChar, "invisible-char"),
    (EntryProperty::InvisibleCharSet, "invisible-char-set"),
    (EntryProperty::MaxLength, "max-length"),
    (EntryProperty::MaxWidthChars, "max-width-chars"),
    (EntryProperty::OverwriteMode, "overwrite-mode"),
    (EntryProperty::PlaceholderText, "placeholder-text"),
    (EntryProperty::PopulateAll, "populate-all"),
    (EntryProperty::ProgressFraction, "progress-fraction"),
    (EntryProperty::ProgressPulseStep, "progress-pulse-step"),
    (EntryProperty::ScrollOffset, "scroll-offset"),
    (EntryProperty::SelectionBound, "selection-bound"),
    (EntryProperty::ShadowType, "shadow-type"),
    (EntryProperty::Text, "text"),
    (EntryProperty::TextLength, "text-length"),
    (EntryProperty::TruncateMultiline, "truncate-multiline"),
    (EntryProperty::Visibility, "visibility"),
    (EntryProperty::WidthChars, "width-chars"),
    (EntryProperty::Xalign, "xalign"),
];

const ENTRY_NOTIFY_DETAILS: [&str; ENTRY_PROPERTY_METADATA.len()] = {
    let mut names = [""; ENTRY_PROPERTY_METADATA.len()];
    let mut index = 0;
    while index < names.len() {
        names[index] = ENTRY_PROPERTY_METADATA[index].1;
        index += 1;
    }
    names
};

impl EntryProperty {
    fn name(self) -> &'static str {
        ENTRY_PROPERTY_METADATA
            .iter()
            .find(|(property, _)| *property == self)
            .expect("known Entry property")
            .1
    }

    fn from_name(name: &str) -> Option<Self> {
        ENTRY_PROPERTY_METADATA
            .iter()
            .find(|(_, candidate)| *candidate == name)
            .map(|(property, _)| *property)
    }
}

#[derive(Clone)]
pub enum EntryPropertyValue {
    Attributes(Option<crate::widget::LabelAttributes>),
    Tabs(Option<crate::text_attributes::TextTabArray>),
    Completion(Option<crate::entry_completion::EntryCompletion>),
    ActivatesDefault(bool),
    Buffer(Option<EditableBuffer>),
    CapsLockWarning(bool),
    CursorPosition(usize),
    Editable(bool),
    ShowEmojiIcon(bool),
    EnableEmojiCompletion(bool),
    HasFrame(bool),
    InnerBorder(Option<crate::widget_layout::Border>),
    InputHints(EntryInputHints),
    InputPurpose(EntryInputPurpose),
    ImModule(Option<String>),
    InvisibleChar(char),
    InvisibleCharSet(bool),
    MaxLength(i32),
    MaxWidthChars(i32),
    OverwriteMode(bool),
    PlaceholderText(Option<String>),
    PopulateAll(bool),
    ProgressFraction(f64),
    ProgressPulseStep(f64),
    ScrollOffset(i32),
    SelectionBound(usize),
    ShadowType(crate::frame::FrameShadowType),
    Text(String),
    TextLength(usize),
    TruncateMultiline(bool),
    Visibility(bool),
    WidthChars(i32),
    Xalign(f32),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EntryPropertyNotification {
    pub property: EntryProperty,
}

/// Stack of active emissions so stop_* calls reach the innermost one.
#[derive(Default)]
struct StopStack(RefCell<Vec<Rc<Cell<bool>>>>);

struct StopFrame<'a> {
    stack: &'a StopStack,
    stopped: Rc<Cell<bool>>,
}

impl StopStack {
    fn enter(&self) -> StopFrame<'_> {
        let stopped = Rc::new(Cell::new(false));
        self.0.borrow_mut().push(stopped.clone());
        StopFrame {
            stack: self,
            stopped,
        }
    }

    fn stop(&self) -> bool {
        let top = self.0.borrow().last().cloned();
        top.map(|stopped| stopped.set(true)).is_some()
    }
}

impl Drop for StopFrame<'_> {
    fn drop(&mut self) {
        let mut frames = self.stack.0.borrow_mut();
        if let Some(index) = frames
            .iter()
            .rposition(|frame| Rc::ptr_eq(frame, &self.stopped))
        {
            frames.remove(index);
        }
    }
}

/// Resets a reentrancy flag when the guarded section ends.
struct FlagGuard<'a>(&'a Cell<bool>);

impl<'a> FlagGuard<'a> {
    /// None when the flag is already set.
    fn enter(flag: &'a Cell<bool>) -> Option<Self> {
        (!flag.replace(true)).then_some(Self(flag))
    }
}

impl Drop for FlagGuard<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

/// Emit a handled signal to a fixed membership snapshot until a handler or stop() handles it.
fn emit_handled_in<T>(
    signal: &HandledSignal<T>,
    value: &T,
    ids: &[HandlerId],
    stopped: &Cell<bool>,
) {
    signal.emit_in(
        value,
        ids,
        |_, handled| {
            if handled {
                stopped.set(true);
            }
            handled
        },
        || stopped.get(),
    );
}

struct Inner {
    widget: WidgetState,
    editable: EditableModel,
    class: RefCell<Option<Rc<dyn EntryClass>>>,
    search_owner: RefCell<Option<crate::search_entry::WeakSearchEntry>>,
    allocation: EntryAllocation,
    display: RefCell<EntryDisplayPolicy>,
    display_changed: Signal<EntryDisplayChange>,
    presentation: Cell<EntryPresentation>,
    presentation_changed: Signal<PropertyChange<EntryPresentation>>,
    invisible_character_set: Cell<bool>,
    invisible_character_changed: Signal<EntryInvisibleCharacterChange>,
    attributes: RefCell<Option<crate::widget::LabelAttributes>>,
    tabs: RefCell<Option<crate::text_attributes::TextTabArray>>,
    inner_border: Cell<Option<crate::widget_layout::Border>>,
    shadow_type: Cell<crate::frame::FrameShadowType>,
    scroll_offset: Cell<i32>,
    recompute_pending: Cell<bool>,
    /// Open scopes that hold the edit-driven recompute until they end (GTK recomputes after
    /// set_positions thaws and after the buffer's text and length notifications).
    recompute_deferrals: Cell<u32>,
    recompute_wanted: Cell<bool>,
    recomputing: Cell<bool>,
    styling: Cell<bool>,
    password_hint: Cell<Option<usize>>,
    password_hint_timer: RefCell<Option<crate::context::RuntimeTimer>>,
    cursor_hadjustment: RefCell<Option<crate::adjustment::Adjustment>>,
    adjusting_cursor: Cell<bool>,
    input_policy: Cell<EntryInputPolicySnapshot>,
    input_policy_changed: Signal<EntryInputPolicyChange>,
    input_method: RefCell<Option<EntryInputMethod>>,
    im_module: RefCell<Option<String>>,
    need_im_reset: Cell<bool>,
    preedit: RefCell<crate::im_context::ImPreedit>,
    preedit_changed: Signal<String>,
    truncate_multiline: Cell<bool>,
    truncate_multiline_changed: Signal<PropertyChange<bool>>,
    /// Advances on every effective visibility, mask or truncate-multiline change.
    presentation_epoch: Cell<u64>,
    overwrite_mode: Cell<bool>,
    overwrite_mode_changed: Signal<PropertyChange<bool>>,
    activates_default: Cell<bool>,
    activates_default_changed: Signal<PropertyChange<bool>>,
    default_button: RefCell<Option<WeakButton>>,
    insert_action: HandledSignal<EntryTextActionRequest>,
    insert_action_after: HandledSignal<EntryTextActionRequest>,
    insert_frames: StopStack,
    backspace_action: HandledSignal<EntryTextActionRequest>,
    backspace_action_after: HandledSignal<EntryTextActionRequest>,
    backspace_frames: StopStack,
    toggle_overwrite: HandledSignal<EntryOverwriteRequest>,
    toggle_direction: HandledSignal<WidgetLayoutDirection>,
    delete_from_cursor: HandledSignal<EntryDeleteRequest>,
    move_cursor: HandledSignal<EntryMoveRequest>,
    copy_clipboard: HandledSignal<EntryClipboardRequest>,
    cut_clipboard: HandledSignal<EntryClipboardRequest>,
    insert_emoji: HandledSignal<()>,
    emoji: RefCell<EntryEmojiState>,
    icon_provider: RefCell<Option<Rc<dyn crate::image::ImageIconProvider>>>,
    word_defaults: std::cell::OnceCell<Rc<crate::text_boundaries::TextWordDefaults>>,
    activated: Signal<EntryActivation>,
    activated_after: Signal<EntryActivation>,
    activation_frames: StopStack,
    clipboard: EntryClipboardState,
    progress: Cell<EntryProgressSnapshot>,
    progress_changed: Signal<EntryProgressChange>,
    progress_tick: Cell<Option<crate::widget::WidgetTickId>>,
    completion: RefCell<Option<crate::entry_completion::EntryCompletion>>,
    completion_handler: Cell<Option<HandlerId>>,
    completion_insert_handler: Cell<Option<HandlerId>>,
    selecting_on_focus: Cell<bool>,
    suppress_focus_selection: Cell<bool>,
    /// Set while the class grab-focus runs; it selects after the focus moves.
    grabbing_focus: Cell<bool>,
    /// Set while the entry's own dispose clears its state after the destroy (destroyed()).
    disposing: Cell<bool>,
    blink: EntryCursorBlink,
    pointer: EntryPointer,
    text_area: RefCell<Option<EntryInputWindow>>,
    icon_windows: RefCell<EntryIconWindows>,
    icons: RefCell<EntryIcons>,
    icon_input: Signal<EntryIconEvent>,
    icon_drag_requested: Signal<EntryIconDragRequest>,
    popup: EntryPopupState,
    runtime_error: Cell<Option<EntryError>>,
    render_error: RefCell<Option<EntryRenderError>>,
    style_error: RefCell<Option<crate::widget::WidgetStyleError>>,
    im_effect_error: RefCell<Option<crate::im_context::ImError>>,
}

/// Shared entry: editable() permits programmatic hidden/read-only edits; user operations
/// require eligible concrete ancestry. Optional WidgetTree routing adds logical ancestry.
#[derive(Clone)]
pub struct Entry {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakEntry {
    inner: Weak<Inner>,
}

impl WeakEntry {
    pub fn upgrade(&self) -> Option<Entry> {
        self.inner.upgrade().map(|inner| Entry { inner })
    }
}

macro_rules! entry_signals {
    ($($connect:ident, $disconnect:ident, [$($field:tt)+]: $payload:ty $(=> $ret:ty)?;)*) => {
        /// Allocated icon rectangles, indexed by icon position.
type EntryIconAreas = [Option<GdkRectangle>; ENTRY_ICON_COUNT];

impl Entry {
            $(
                pub fn $connect(&self, callback: impl Fn(&$payload) $(-> $ret)? + 'static) -> HandlerId {
                    self.inner.$($field)+.connect(callback)
                }

                pub fn $disconnect(&self, id: HandlerId) -> bool {
                    self.inner.$($field)+.disconnect(id)
                }
            )*
        }
    };
}

entry_signals! {
    connect_input_policy_changed, disconnect_input_policy_changed,
        [input_policy_changed]: EntryInputPolicyChange;
    connect_progress_changed, disconnect_progress_changed,
        [progress_changed]: EntryProgressChange;
    connect_display_changed, disconnect_display_changed,
        [display_changed]: EntryDisplayChange;
    connect_invisible_character_changed, disconnect_invisible_character_changed,
        [invisible_character_changed]: EntryInvisibleCharacterChange;
    connect_presentation_changed, disconnect_presentation_changed,
        [presentation_changed]: PropertyChange<EntryPresentation>;
    connect_truncate_multiline_changed, disconnect_truncate_multiline_changed,
        [truncate_multiline_changed]: PropertyChange<bool>;
    connect_overwrite_mode_changed, disconnect_overwrite_mode_changed,
        [overwrite_mode_changed]: PropertyChange<bool>;
    connect_activates_default_changed, disconnect_activates_default_changed,
        [activates_default_changed]: PropertyChange<bool>;
    connect_delete_from_cursor, disconnect_delete_from_cursor,
        [delete_from_cursor]: EntryDeleteRequest => bool;
    connect_move_cursor, disconnect_move_cursor, [move_cursor]: EntryMoveRequest => bool;
    connect_toggle_overwrite, disconnect_toggle_overwrite,
        [toggle_overwrite]: EntryOverwriteRequest => bool;
    connect_copy_clipboard, disconnect_copy_clipboard,
        [copy_clipboard]: EntryClipboardRequest => bool;
    connect_cut_clipboard, disconnect_cut_clipboard,
        [cut_clipboard]: EntryClipboardRequest => bool;
    connect_preedit_changed, disconnect_preedit_changed, [preedit_changed]: String;
    connect_icon_drag_requested, disconnect_icon_drag_requested,
        [icon_drag_requested]: EntryIconDragRequest;
    connect_clipboard_after, disconnect_clipboard_after,
        [clipboard.after]: EntryClipboardOperation;
    connect_clipboard_completed, disconnect_clipboard_completed,
        [clipboard.completed]: EntryClipboardCompletion;
}

impl Entry {
    /// Construct a hidden, sensitive Entry; EditableModel applies its capacity and rejects NUL.
    pub fn new(text: &str) -> Result<Self, EntryError> {
        Self::with_model(EditableModel::new(text)?)
    }

    pub fn new_lazy() -> Result<Self, EntryError> {
        Self::with_model(EditableModel::new_without_buffer())
    }

    /// Share only the supplied text and limit authority; this Entry starts with zero endpoints,
    /// editable=true and local policies.
    pub fn new_with_buffer(buffer: &EditableBuffer) -> Result<Self, EntryError> {
        Self::with_model(EditableModel::new_with_buffer(buffer)?)
    }

    fn with_model(editable: EditableModel) -> Result<Self, EntryError> {
        Self::with_model_class(editable, |class| class)
    }

    /// Subclass constructor: wrap receives the Entry widget class and returns the installed
    /// class, which chains to it as a GTK subclass chains to its parent class.
    pub(crate) fn with_class_wrapper(
        text: &str,
        wrap: impl FnOnce(Rc<dyn crate::widget::WidgetClass>) -> Rc<dyn crate::widget::WidgetClass>,
    ) -> Result<Self, EntryError> {
        Self::with_model_class(EditableModel::new(text)?, wrap)
    }

    fn with_model_class(
        editable: EditableModel,
        wrap: impl FnOnce(Rc<dyn crate::widget::WidgetClass>) -> Rc<dyn crate::widget::WidgetClass>,
    ) -> Result<Self, EntryError> {
        let entry = Self {
            inner: Rc::new_cyclic(|weak| Inner {
                widget: WidgetState::with_builtin_class(
                    wrap(Rc::new(EntryWidgetClass(weak.clone()))),
                    "GtkEntry",
                    "entry",
                ),
                editable,
                class: RefCell::new(None),
                search_owner: RefCell::new(None),
                allocation: EntryAllocation::default(),
                display: RefCell::new(EntryDisplayPolicy::default()),
                display_changed: Signal::new(),
                presentation: Cell::new(EntryPresentation {
                    text_visible: true,
                    mask_character: DEFAULT_ENTRY_MASK_CHARACTER,
                }),
                presentation_changed: Signal::new(),
                invisible_character_set: Cell::new(false),
                invisible_character_changed: Signal::new(),
                attributes: RefCell::new(None),
                tabs: RefCell::new(None),
                inner_border: Cell::new(None),
                shadow_type: Cell::new(crate::frame::FrameShadowType::In),
                scroll_offset: Cell::new(0),
                recompute_pending: Cell::new(false),
                recompute_deferrals: Cell::new(0),
                recompute_wanted: Cell::new(false),
                recomputing: Cell::new(false),
                styling: Cell::new(false),
                password_hint: Cell::new(None),
                password_hint_timer: RefCell::new(None),
                cursor_hadjustment: RefCell::new(None),
                adjusting_cursor: Cell::new(false),
                input_policy: Cell::new(EntryInputPolicySnapshot::default()),
                input_policy_changed: Signal::new(),
                input_method: RefCell::new(None),
                im_module: RefCell::new(None),
                need_im_reset: Cell::new(false),
                preedit: RefCell::new(crate::im_context::ImPreedit::default()),
                preedit_changed: Signal::new(),
                truncate_multiline: Cell::new(false),
                truncate_multiline_changed: Signal::new(),
                presentation_epoch: Cell::new(0),
                overwrite_mode: Cell::new(false),
                overwrite_mode_changed: Signal::new(),
                activates_default: Cell::new(false),
                activates_default_changed: Signal::new(),
                default_button: RefCell::new(None),
                insert_action: HandledSignal::new(),
                insert_action_after: HandledSignal::new(),
                insert_frames: StopStack::default(),
                backspace_action: HandledSignal::new(),
                backspace_action_after: HandledSignal::new(),
                backspace_frames: StopStack::default(),
                toggle_overwrite: HandledSignal::new(),
                toggle_direction: HandledSignal::new(),
                delete_from_cursor: HandledSignal::new(),
                move_cursor: HandledSignal::new(),
                copy_clipboard: HandledSignal::new(),
                cut_clipboard: HandledSignal::new(),
                insert_emoji: HandledSignal::new(),
                emoji: RefCell::new(EntryEmojiState::default()),
                icon_provider: RefCell::new(None),
                word_defaults: std::cell::OnceCell::new(),
                activated: Signal::new(),
                activated_after: Signal::new(),
                activation_frames: StopStack::default(),
                clipboard: EntryClipboardState::default(),
                progress: Cell::new(EntryProgressSnapshot::default()),
                progress_changed: Signal::new(),
                progress_tick: Cell::new(None),
                completion: RefCell::new(None),
                completion_handler: Cell::new(None),
                completion_insert_handler: Cell::new(None),
                selecting_on_focus: Cell::new(false),
                suppress_focus_selection: Cell::new(false),
                grabbing_focus: Cell::new(false),
                disposing: Cell::new(false),
                blink: EntryCursorBlink::default(),
                pointer: EntryPointer::default(),
                text_area: RefCell::new(None),
                icon_windows: RefCell::new(Default::default()),
                icons: RefCell::new(EntryIcons::default()),
                icon_input: Signal::new(),
                icon_drag_requested: Signal::new(),
                popup: EntryPopupState::default(),
                runtime_error: Cell::new(None),
                render_error: RefCell::new(None),
                style_error: RefCell::new(None),
                im_effect_error: RefCell::new(None),
            }),
        };
        entry
            .editable()
            .set_class(Some(Rc::new(EntryEditableClass(entry.downgrade()))));
        let body = entry.downgrade();
        entry.widget().set_owned_body_capture(move || {
            body.upgrade().map(crate::widget_object::OwnedWidget::new)
        })?;
        entry.editable_style_context()?;
        let weak = entry.downgrade();
        entry.widget().connect_changed(move |change| {
            if let (WidgetChange::Destroyed, Some(entry)) = (change, weak.upgrade()) {
                entry.destroyed();
            }
        })?;
        entry.attach_editable_forwarders();
        entry.set_input_method(&crate::im_context::ImMulticontext::default().context())?;
        let weak = entry.downgrade();
        entry.widget().connect_property_notify(move |event| {
            if event.name != "is-focus"
                || !matches!(event.value, crate::widget::WidgetPropertyValue::Bool(true))
            {
                return;
            }
            let Some(entry) = weak.upgrade() else { return };
            if entry.inner.suppress_focus_selection.get() || entry.inner.grabbing_focus.get() {
                return;
            }
            let Some(_guard) = FlagGuard::enter(&entry.inner.selecting_on_focus) else {
                return;
            };
            if entry
                .widget()
                .setting_boolean("gtk-entry-select-on-focus", true)
            {
                entry.editable().select_region(0, None);
            }
        });
        let weak = entry.downgrade();
        entry.widget().connect_size_allocate(move |_| {
            let Some(entry) = weak.upgrade() else { return };
            if let Some(completion) = entry.get_completion() {
                let owned = completion
                    .get_entry()
                    .is_some_and(|owner| owner.widget().shares_state_with(&entry.widget()));
                if owned && completion.apply_popup_width().is_err() {
                    entry.record(Err(EntryError::InvalidProperty));
                }
            }
            entry.recompute();
            entry.refresh_cursor_adjustment();
        })?;
        // gtk_entry_init makes every Entry, and so SpinButton and SearchEntry, focusable.
        entry.widget().set_can_focus(true)?;
        entry.install_cursor_blink()?;
        entry.install_key_bindings()?;
        entry.install_pointer_input()?;
        entry.install_drag_destination()?;
        Ok(entry)
    }

    fn destroyed(&self) {
        let _disposing = FlagGuard::enter(&self.inner.disposing);
        {
            let mut icons = self.inner.icons.borrow_mut();
            icons.dragging = None;
            icons.drag_press = None;
        }
        self.inner.clipboard.cancel();
        self.release_touch_selection();
        drop(self.inner.password_hint_timer.take());
        drop(self.inner.blink.scheduler.take());
        drop(self.inner.default_button.take());
        let mut progress = self.inner.progress.get();
        progress.activity = None;
        self.inner.progress.set(progress);
        if let Some(id) = self.inner.progress_tick.take() {
            self.widget().remove_tick_callback(id);
        }
        // gtk_entry_dispose clears both icons, unbinds the completion (no notification), zeroes
        // the cursor and swaps in an empty buffer of its own.
        for position in EntryIconPosition::ALL {
            let set = self.get_icon_storage_type(position) != crate::image::ImageStorageType::Empty;
            if set {
                self.replace_icon(position, crate::image::Image::new());
            }
        }
        if let Some(completion) = self.inner.completion.take() {
            let unbound = self.unbind_completion(&completion);
            self.record(unbound);
        }
        let editable = &self.inner.editable;
        // The swap emits no "changed": GTK's set_buffer(NULL) only notifies.
        editable.retire_signal_handlers();
        self.record(
            editable
                .assign_endpoint_positions(0, 0)
                .map_err(EntryError::from),
        );
        let fresh = EditableBuffer::new("").map_err(EntryError::from);
        match fresh {
            Ok(buffer) => drop(editable.replace_buffer(Some(&buffer))),
            Err(error) => self.record(Err(error)),
        }
        editable.retire_owner();
    }

    pub fn widget(&self) -> WidgetState {
        self.inner.widget.clone()
    }

    /// Obtain shared application editing state, including raw text snapshots.
    pub fn editable(&self) -> EditableModel {
        self.inner.editable.clone()
    }

    pub fn downgrade(&self) -> WeakEntry {
        WeakEntry {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn set_class(&self, class: Option<Rc<dyn EntryClass>>) {
        drop(self.inner.class.replace(class));
    }

    fn class(&self) -> Rc<dyn EntryClass> {
        let class = self.inner.class.borrow().clone();
        class.unwrap_or_else(|| Rc::new(DefaultEntryClass))
    }

    fn record(&self, result: Result<(), EntryError>) {
        if let Err(error) = result {
            self.inner.runtime_error.set(Some(error));
        }
    }

    /// Keep a subclass failure for take_runtime_error.
    pub(crate) fn record_error(&self, result: Result<(), EntryError>) {
        self.record(result);
    }

    pub fn take_runtime_error(&self) -> Option<EntryError> {
        self.inner.runtime_error.take()
    }

    fn error_bell(&self) {
        let _ = self.widget().request_error_bell();
    }

    fn ensure_live(&self) -> Result<(), EntryError> {
        Ok(self.inner.widget.ensure_live()?)
    }

    fn ensure_interactive(&self) -> Result<(), EntryError> {
        Ok(self.inner.widget.ensure_interactive()?)
    }

    /// Terminal destroy (HexTk design, tests/widgets): a destroyed entry refuses every public
    /// write before any change or notify; only its own dispose (destroyed()) still clears state.
    fn write_refused(&self) -> bool {
        self.widget().is_destroyed() && !self.inner.disposing.get()
    }

    fn ensure_writable(&self) -> Result<(), EntryError> {
        if self.write_refused() {
            return Err(EntryError::Widget(WidgetError::Destroyed));
        }
        Ok(())
    }

    fn ensure_editing_interactive(&self) -> Result<(), EntryError> {
        self.ensure_interactive()?;
        self.get_buffer()?;
        self.ensure_interactive()
    }

    // A derived SearchEntry shares this exact base body. Its reverse identity is
    // weak so a retained Entry cannot keep a retired derived class alive.
    pub(crate) fn bind_search_owner(
        &self,
        owner: &crate::search_entry::SearchEntry,
    ) -> Result<(), EntryError> {
        if !self.widget().shares_state_with(&owner.widget()) {
            return Err(EntryError::InvalidProperty);
        }
        self.inner.search_owner.replace(Some(owner.downgrade()));
        Ok(())
    }

    pub(crate) fn search_owner(&self) -> Option<crate::search_entry::SearchEntry> {
        let owner = self.inner.search_owner.borrow().clone();
        owner.and_then(|owner| owner.upgrade())
    }

    fn attach_editable_forwarders(&self) {
        let weak = self.downgrade();
        self.editable().connect_change(move |event| {
            let Some(entry) = weak.upgrade() else { return };
            let editable_property = entry.editable().editable_property_delivery()
                && event.kind == crate::editable::EditableChangeKind::EditableChanged;
            let (before, after) = (&event.before, &event.after);
            if !editable_property {
                let _ = if before.text != after.text {
                    entry.widget().queue_resize()
                } else {
                    entry.widget().queue_draw()
                };
            }
            let canonical = entry.editable().canonical_buffer_delivery();
            for (changed, property) in [
                (!canonical && before.text != after.text, EntryProperty::Text),
                (
                    !canonical && before.character_count != after.character_count,
                    EntryProperty::TextLength,
                ),
                (before.cursor != after.cursor, EntryProperty::CursorPosition),
                (
                    before.selection_anchor != after.selection_anchor,
                    EntryProperty::SelectionBound,
                ),
                (
                    !editable_property && before.editable != after.editable,
                    EntryProperty::Editable,
                ),
            ] {
                if changed {
                    entry.notify_property(property);
                }
            }
            match event.kind {
                crate::editable::EditableChangeKind::Inserted {
                    position,
                    characters,
                } => entry.note_password_hint(position, characters),
                crate::editable::EditableChangeKind::Deleted(_) => {
                    entry.update_primary_selection();
                    entry.clear_password_hint();
                }
                _ => {}
            }
            let moved =
                before.cursor != after.cursor || before.selection_anchor != after.selection_anchor;
            if moved {
                entry.refresh_cursor_adjustment();
            }
            let text_notified =
                event.kind == crate::editable::EditableChangeKind::BufferTextNotified;
            if text_notified && before.text != after.text {
                // gtk_entry's inserted/deleted-text handlers recompute after the buffer's
                // RUN_FIRST text and length notifications; the edit's end runs it.
                entry.inner.recompute_wanted.set(true);
            } else if moved
                || before.text != after.text
                || event.kind == crate::editable::EditableChangeKind::BufferReplaced
            {
                entry.request_recompute();
            }
        });
        let weak = self.downgrade();
        self.editable().connect_buffer_notify(move |property| {
            let Some(entry) = weak.upgrade() else { return };
            match property {
                crate::editable::EditableBufferProperty::Text => {
                    entry.notify_property(EntryProperty::Text)
                }
                crate::editable::EditableBufferProperty::Length => {
                    entry.notify_property(EntryProperty::TextLength)
                }
                crate::editable::EditableBufferProperty::MaxLength => {}
            }
        });
        let weak = self.downgrade();
        self.editable().connect_buffer_edited(move || {
            if let Some(entry) = weak.upgrade() {
                entry.flush_recompute();
            }
        });
        let weak = self.downgrade();
        self.editable().connect_max_length_changed(move |_| {
            if let Some(entry) = weak.upgrade() {
                entry.notify_property(EntryProperty::MaxLength);
            }
        });
        let weak = self.downgrade();
        self.editable().connect_buffer_replaced(move |_| {
            if let Some(entry) = weak.upgrade() {
                entry.inner.clipboard.cancel();
                entry.notify_property(EntryProperty::Buffer);
            }
        });
    }

    fn notify_property(&self, property: EntryProperty) {
        self.widget().notify_property(property.name());
    }

    /// Typed observers share the Widget registry, detail filters and freeze/thaw order.
    pub fn connect_property_notify(
        &self,
        callback: impl Fn(&EntryPropertyNotification) + 'static,
    ) -> HandlerId {
        self.widget()
            .connect_notify_details(&ENTRY_NOTIFY_DETAILS, move |event| {
                if let Some(property) = EntryProperty::from_name(event.name) {
                    callback(&EntryPropertyNotification { property });
                }
            })
    }

    pub fn disconnect_property_notify(&self, handler: HandlerId) -> bool {
        self.widget().disconnect_notify(handler)
    }

    pub fn property(&self, property: EntryProperty) -> Result<EntryPropertyValue, EntryError> {
        use EntryPropertyValue as V;
        Ok(match property {
            EntryProperty::Attributes => V::Attributes(self.get_attributes()),
            EntryProperty::Tabs => V::Tabs(self.get_tabs()),
            EntryProperty::PopulateAll => V::PopulateAll(self.get_populate_all()),
            EntryProperty::Completion => V::Completion(self.get_completion()),
            EntryProperty::ActivatesDefault => V::ActivatesDefault(self.activates_default()),
            EntryProperty::Buffer => V::Buffer(Some(self.get_buffer()?)),
            EntryProperty::CapsLockWarning => V::CapsLockWarning(self.get_caps_lock_warning()),
            EntryProperty::CursorPosition => V::CursorPosition(self.editable().get_position()),
            EntryProperty::Editable => V::Editable(self.editable().get_editable()),
            EntryProperty::ShowEmojiIcon => V::ShowEmojiIcon(self.show_emoji_icon()),
            EntryProperty::EnableEmojiCompletion => {
                V::EnableEmojiCompletion(self.get_enable_emoji_completion())
            }
            EntryProperty::HasFrame => V::HasFrame(self.has_frame()),
            EntryProperty::InnerBorder => V::InnerBorder(self.get_inner_border()),
            EntryProperty::InputHints => V::InputHints(self.get_input_hints()),
            EntryProperty::ImModule => V::ImModule(self.get_im_module()),
            EntryProperty::InputPurpose => V::InputPurpose(self.get_input_purpose()),
            EntryProperty::InvisibleChar => V::InvisibleChar(self.get_invisible_char()),
            EntryProperty::InvisibleCharSet => V::InvisibleCharSet(self.get_invisible_char_set()),
            EntryProperty::MaxLength => V::MaxLength(self.get_max_length()? as i32),
            EntryProperty::MaxWidthChars => V::MaxWidthChars(self.max_width_chars()),
            EntryProperty::OverwriteMode => V::OverwriteMode(self.overwrite_mode()),
            EntryProperty::PlaceholderText => V::PlaceholderText(self.placeholder_text()),
            EntryProperty::ProgressFraction => V::ProgressFraction(self.get_progress_fraction()),
            EntryProperty::ProgressPulseStep => {
                V::ProgressPulseStep(self.get_progress_pulse_step())
            }
            EntryProperty::ScrollOffset => V::ScrollOffset(self.get_scroll_offset()),
            EntryProperty::SelectionBound => {
                V::SelectionBound(self.editable().snapshot().selection_anchor)
            }
            EntryProperty::ShadowType => V::ShadowType(self.get_shadow_type()),
            EntryProperty::Text => V::Text(self.get_text()?),
            EntryProperty::TextLength => V::TextLength(self.text_length()?),
            EntryProperty::TruncateMultiline => V::TruncateMultiline(self.truncate_multiline()),
            EntryProperty::Visibility => V::Visibility(self.get_visibility()),
            EntryProperty::WidthChars => V::WidthChars(self.width_chars()),
            EntryProperty::Xalign => V::Xalign(self.alignment()),
        })
    }

    /// Property assignment validates the GObject parameter domain; direct setters clamp instead.
    pub fn set_property(&self, value: EntryPropertyValue) -> Result<(), EntryError> {
        use EntryPropertyValue as V;
        self.ensure_writable()?;
        let _freeze = self.widget().freeze_notify();
        match value {
            V::Attributes(value) => self.set_attributes(value.as_ref())?,
            V::Tabs(value) => self.set_tabs(value.as_ref())?,
            V::PopulateAll(value) => self.set_populate_all(value),
            V::Completion(value) => {
                self.set_completion(value.as_ref())?;
            }
            V::ActivatesDefault(value) => self.set_activates_default(value),
            V::Buffer(value) => self.set_buffer_optional(value.as_ref())?,
            V::CapsLockWarning(value) => self.set_caps_lock_warning(value),
            V::Editable(value) => {
                self.editable().set_editable(value);
            }
            V::ShowEmojiIcon(value) => self.set_show_emoji_icon(value)?,
            V::EnableEmojiCompletion(value) => self.set_enable_emoji_completion(value)?,
            V::HasFrame(value) => self.set_has_frame(value),
            V::InnerBorder(value) => self.set_inner_border(value.as_ref()),
            V::ImModule(value) => self.set_im_module(value.as_deref())?,
            V::InputHints(value) => self.set_input_hints(value),
            V::InputPurpose(value) => self.set_input_purpose(value),
            V::InvisibleChar(value) => self.set_invisible_char(value),
            // This GTK property lacks explicit-notify, so assignment always notifies it.
            V::InvisibleCharSet(set) => {
                if set {
                    self.set_invisible_char(self.get_invisible_char());
                } else {
                    self.unset_invisible_char();
                }
                self.notify_property(EntryProperty::InvisibleCharSet);
            }
            V::MaxLength(value) if (0..=MAX_EDITABLE_CHARACTERS as i32).contains(&value) => {
                self.set_max_length(value)?
            }
            V::MaxWidthChars(value) if value >= -1 => self.set_max_width_chars(value),
            V::OverwriteMode(value) => self.set_overwrite_mode(value),
            V::PlaceholderText(value) => self.set_placeholder_text(value.as_deref())?,
            V::ProgressFraction(value) => self.set_progress_fraction(value)?,
            V::ProgressPulseStep(value) => self.set_progress_pulse_step(value)?,
            V::ShadowType(value) => self.set_shadow_type(value),
            V::Text(value) => self.set_text(&value)?,
            V::TruncateMultiline(value) => self.set_truncate_multiline(value),
            V::Visibility(value) => self.set_visibility(value),
            V::WidthChars(value) if value >= -1 => self.set_width_chars(value),
            V::Xalign(value) if (0.0..=1.0).contains(&value) => self.set_alignment(value)?,
            _ => return Err(EntryError::InvalidProperty),
        }
        Ok(())
    }

    // GTK3.24 retains this deprecated value and always notifies, while CSS owns
    // actual text padding. Raw signed widths are kept without applying geometry.
    pub fn set_inner_border(&self, border: Option<&crate::widget_layout::Border>) {
        if self.write_refused() {
            return;
        }
        self.inner.inner_border.set(border.copied());
        self.notify_property(EntryProperty::InnerBorder);
    }

    pub fn get_inner_border(&self) -> Option<crate::widget_layout::Border> {
        self.inner.inner_border.get()
    }

    // GTK3.20+ retains shadow-type but CSS owns the actual border.
    pub fn set_shadow_type(&self, shadow: crate::frame::FrameShadowType) {
        if self.write_refused() {
            return;
        }
        if self.inner.shadow_type.replace(shadow) != shadow {
            self.notify_property(EntryProperty::ShadowType);
        }
    }

    pub fn get_shadow_type(&self) -> crate::frame::FrameShadowType {
        self.inner.shadow_type.get()
    }

    pub fn input_policy_snapshot(&self) -> EntryInputPolicySnapshot {
        self.inner.input_policy.get()
    }

    pub fn get_input_purpose(&self) -> EntryInputPurpose {
        self.inner.input_policy.get().purpose
    }

    pub fn get_input_hints(&self) -> EntryInputHints {
        self.inner.input_policy.get().hints
    }

    pub fn get_caps_lock_warning(&self) -> bool {
        self.inner.input_policy.get().caps_lock_warning
    }

    /// Advisory purpose; editing, masking and native input-method behavior are independent.
    pub fn set_input_purpose(&self, purpose: EntryInputPurpose) {
        self.commit_input_policy(EntryInputPolicyChangeKind::Purpose, |policy| {
            policy.purpose = purpose
        });
    }

    pub fn set_input_hints(&self, hints: EntryInputHints) {
        self.commit_input_policy(EntryInputPolicyChangeKind::Hints, |policy| {
            policy.hints = hints
        });
    }

    /// Does not refresh caps feedback or resynchronize IM purpose/hints.
    pub fn set_caps_lock_warning(&self, enabled: bool) {
        self.commit_input_policy(EntryInputPolicyChangeKind::CapsLockWarning, |policy| {
            policy.caps_lock_warning = enabled
        });
    }

    fn commit_input_policy(
        &self,
        kind: EntryInputPolicyChangeKind,
        update: impl FnOnce(&mut EntryInputPolicySnapshot),
    ) {
        if self.write_refused() {
            return;
        }
        let before = self.inner.input_policy.get();
        let mut after = before;
        update(&mut after);
        if before == after {
            return;
        }
        self.inner.input_policy.set(after);
        self.notify_property(match kind {
            EntryInputPolicyChangeKind::Purpose => EntryProperty::InputPurpose,
            EntryInputPolicyChangeKind::Hints => EntryProperty::InputHints,
            EntryInputPolicyChangeKind::CapsLockWarning => EntryProperty::CapsLockWarning,
        });
        self.inner
            .input_policy_changed
            .emit(&EntryInputPolicyChange {
                kind,
                before,
                after,
            });
    }

    pub fn display_policy(&self) -> EntryDisplayPolicy {
        self.inner.display.borrow().clone()
    }

    pub fn placeholder_text(&self) -> Option<String> {
        self.inner.display.borrow().placeholder_text.clone()
    }

    pub fn alignment(&self) -> f32 {
        self.inner.display.borrow().xalign
    }

    /// Stored direct minimum character selector, including arbitrary negative values.
    pub fn width_chars(&self) -> i32 {
        self.inner.display.borrow().width_chars
    }

    /// Stored direct natural character selector, including arbitrary negative values.
    pub fn max_width_chars(&self) -> i32 {
        self.inner.display.borrow().max_width_chars
    }

    pub fn has_frame(&self) -> bool {
        self.inner.display.borrow().has_frame
    }

    /// Nullable hint independent of actual text; None and Some(empty) are distinct.
    pub fn set_placeholder_text(&self, text: Option<&str>) -> Result<(), EntryError> {
        if text.is_some_and(|text| text.contains('\0')) {
            return Err(EntryError::Editable(EditableError::EmbeddedNul));
        }
        self.commit_display(EntryDisplayChangeKind::PlaceholderText, |policy| {
            policy.placeholder_text = text.map(str::to_owned)
        });
        Ok(())
    }

    /// Clamp finite alignment like GTK's direct setter; nonfinite values reject.
    pub fn set_alignment(&self, alignment: f32) -> Result<(), EntryError> {
        if !alignment.is_finite() {
            return Err(EntryError::InvalidAlignment);
        }
        self.commit_display(EntryDisplayChangeKind::Alignment, |policy| {
            policy.xalign = alignment.clamp(0.0, 1.0)
        });
        Ok(())
    }

    /// Every negative value selects the fallback width.
    pub fn set_width_chars(&self, width: i32) {
        self.commit_display(EntryDisplayChangeKind::WidthChars, |policy| {
            policy.width_chars = width
        });
    }

    /// A negative natural selector uses the minimum.
    pub fn set_max_width_chars(&self, width: i32) {
        self.commit_display(EntryDisplayChangeKind::MaxWidthChars, |policy| {
            policy.max_width_chars = width
        });
    }

    /// Frame intent only; host CSS and native windows are not changed.
    pub fn set_has_frame(&self, framed: bool) {
        self.commit_display(EntryDisplayChangeKind::HasFrame, |policy| {
            policy.has_frame = framed
        });
    }

    fn commit_display(
        &self,
        kind: EntryDisplayChangeKind,
        edit: impl FnOnce(&mut EntryDisplayPolicy),
    ) {
        if self.write_refused() {
            return;
        }
        let previous = self.display_policy();
        let mut current = previous.clone();
        edit(&mut current);
        if previous == current {
            return;
        }
        self.inner.display.replace(current.clone());
        let _ = self.widget().queue_resize();
        if matches!(
            kind,
            EntryDisplayChangeKind::Alignment | EntryDisplayChangeKind::PlaceholderText
        ) {
            self.recompute();
        }
        self.notify_property(match kind {
            EntryDisplayChangeKind::PlaceholderText => EntryProperty::PlaceholderText,
            EntryDisplayChangeKind::Alignment => EntryProperty::Xalign,
            EntryDisplayChangeKind::WidthChars => EntryProperty::WidthChars,
            EntryDisplayChangeKind::MaxWidthChars => EntryProperty::MaxWidthChars,
            EntryDisplayChangeKind::HasFrame => EntryProperty::HasFrame,
        });
        self.inner.display_changed.emit(&EntryDisplayChange {
            kind,
            previous,
            current,
        });
    }

    pub fn presentation(&self) -> EntryPresentation {
        self.inner.presentation.get()
    }

    /// NUL and control characters are rejected as an explicit mask.
    pub fn set_presentation(&self, presentation: EntryPresentation) -> Result<(), EntryError> {
        self.ensure_writable()?;
        if presentation.mask_character == '\0' || presentation.mask_character.is_control() {
            return Err(EntryError::InvalidMask);
        }
        self.commit_presentation(presentation);
        Ok(())
    }

    fn commit_presentation(&self, current: EntryPresentation) {
        if self.write_refused() {
            return;
        }
        let previous = self.inner.presentation.replace(current);
        if previous != current {
            self.announce_presentation(previous, current);
        }
    }

    /// gtk_entry_set_visibility and set_invisible_char notify before they recompute.
    fn announce_presentation(&self, previous: EntryPresentation, current: EntryPresentation) {
        self.advance_presentation_epoch();
        if previous.text_visible != current.text_visible {
            self.notify_property(EntryProperty::Visibility);
        }
        if previous.mask_character != current.mask_character {
            self.notify_property(EntryProperty::InvisibleChar);
        }
        let _ = self.widget().queue_resize();
        self.request_recompute();
        self.inner
            .presentation_changed
            .emit(&PropertyChange { previous, current });
    }

    /// Owned display text: obscured entries repeat the mask once per scalar. Actual text remains
    /// retained and can appear in text or activation snapshots.
    pub fn display_text(&self) -> String {
        let presentation = self.presentation();
        if presentation.text_visible {
            self.inner.editable.text()
        } else if presentation.mask_character == '\0' {
            String::new()
        } else {
            self.masked_text(presentation.mask_character)
        }
    }

    /// One mask per scalar, except a live password hint shows its typed character.
    fn masked_text(&self, mask: char) -> String {
        let hint = self.inner.password_hint.get();
        self.inner
            .editable
            .text()
            .chars()
            .enumerate()
            .map(
                |(index, character)| {
                    if Some(index) == hint { character } else { mask }
                },
            )
            .collect()
    }

    /// buffer_inserted_text: one scalar inserted into an obscured entry stays readable until
    /// gtk-entry-password-hint-timeout milliseconds pass on the blink runtime.
    fn note_password_hint(&self, position: usize, characters: usize) {
        if characters != 1 || self.presentation().text_visible {
            return;
        }
        let timeout = self
            .widget()
            .setting_integer("gtk-entry-password-hint-timeout", 0);
        let (Ok(timeout @ 1..), Some(service)) = (u64::try_from(timeout), self.timing_service())
        else {
            return;
        };
        let weak = self.downgrade();
        let expired = service.timeout(timeout, move || {
            if let Some(entry) = weak.upgrade() {
                entry.inner.password_hint.set(None);
                entry.recompute();
            }
        });
        if let Ok(timer) = expired {
            self.inner.password_hint.set(Some(position));
            drop(self.inner.password_hint_timer.replace(Some(timer)));
        }
    }

    /// buffer_deleted_text disables a pending password hint.
    fn clear_password_hint(&self) {
        if !self.presentation().text_visible {
            self.inner.password_hint.set(None);
            drop(self.inner.password_hint_timer.take());
        }
    }

    /// The cursor blink's timing service, else the one of the entry's window runtime, so
    /// delays (search, completion, password hint) run before the entry saw any event.
    pub(crate) fn timing_service(&self) -> Option<crate::context::RuntimeTimingService> {
        let blink = self
            .inner
            .blink
            .scheduler
            .borrow()
            .as_ref()
            .and_then(|blink| blink.timing_service().upgrade());
        blink.or_else(|| {
            self.widget()
                .timer_event_runtime()
                .ok()??
                .timing_service()?
                .upgrade()
        })
    }

    pub fn get_visibility(&self) -> bool {
        self.presentation().text_visible
    }

    pub fn set_visibility(&self, visible: bool) {
        self.commit_presentation(EntryPresentation {
            text_visible: visible,
            ..self.presentation()
        });
    }

    pub fn connect_visibility_changed(
        &self,
        callback: impl Fn(&PropertyChange<bool>) + 'static,
    ) -> HandlerId {
        self.connect_presentation_changed(move |change| {
            if change.previous.text_visible != change.current.text_visible {
                callback(&PropertyChange {
                    previous: change.previous.text_visible,
                    current: change.current.text_visible,
                });
            }
        })
    }

    pub fn disconnect_visibility_changed(&self, id: HandlerId) -> bool {
        self.disconnect_presentation_changed(id)
    }

    pub fn get_invisible_char(&self) -> char {
        self.presentation().mask_character
    }

    pub fn get_invisible_char_set(&self) -> bool {
        self.inner.invisible_character_set.get()
    }

    pub fn invisible_character_snapshot(&self) -> EntryInvisibleCharacterSnapshot {
        EntryInvisibleCharacterSnapshot {
            character: self.get_invisible_char(),
            explicitly_set: self.get_invisible_char_set(),
        }
    }

    /// Set delivers the explicit-flag change before the character change.
    pub fn set_invisible_char(&self, character: char) {
        self.mutate_invisible_character(character, false);
    }

    /// Reset to the character find_invisible_char picks for the current font.
    pub fn unset_invisible_char(&self) {
        let character = self
            .find_invisible_char()
            .unwrap_or(DEFAULT_ENTRY_MASK_CHARACTER);
        self.unset_invisible_char_with_default(character);
    }

    /// find_invisible_char: the first candidate the resolved primary font maps, else an asterisk.
    /// None when this Entry has no font map or resolved font description.
    fn find_invisible_char(&self) -> Option<char> {
        let context = self.editable_style_context().ok()?;
        let description = context.get_font_for_render(context.get_state()).ok()??;
        let font = self
            .widget()
            .effective_font_map()
            .ok()??
            .resolve(&description)
            .ok()?
            .font();
        Some(
            ENTRY_INVISIBLE_CANDIDATES
                .into_iter()
                .find(|candidate| matches!(font.glyph_for_char(*candidate), Ok(Some(_))))
                .unwrap_or(ENTRY_FALLBACK_INVISIBLE_CHAR),
        )
    }

    /// gtk_entry_update_cached_style_values: an unset invisible character follows the font.
    fn update_cached_style_values(&self) {
        if self.get_invisible_char_set() {
            return;
        }
        if let Some(character) = self.find_invisible_char() {
            self.replace_mask_character(character);
        }
    }

    /// Reset clears the flag silently, delivers any character change, then the flag change.
    pub fn unset_invisible_char_with_default(&self, character: char) {
        self.mutate_invisible_character(character, true);
    }

    fn mutate_invisible_character(&self, character: char, reset: bool) {
        if self.write_refused() {
            return;
        }
        // gtk_entry_unset_invisible_char recomputes after both notifications.
        self.deferring_recompute(|| self.mutate_invisible_character_now(character, reset));
    }

    fn mutate_invisible_character_now(&self, character: char, reset: bool) {
        let before = self.invisible_character_snapshot();
        if reset && !before.explicitly_set {
            return;
        }
        let explicit = (before.explicitly_set == reset).then(|| {
            self.inner.invisible_character_set.set(!reset);
            EntryInvisibleCharacterChange {
                kind: EntryInvisibleCharacterChangeKind::Explicit,
                before,
                after: self.invisible_character_snapshot(),
            }
        });
        if let (false, Some(change)) = (reset, explicit) {
            self.emit_invisible_change(change);
        }
        self.replace_mask_character(character);
        if let (true, Some(change)) = (reset, explicit) {
            self.emit_invisible_change(change);
        }
    }

    fn replace_mask_character(&self, character: char) {
        let previous = self.presentation();
        if previous.mask_character == character {
            return;
        }
        let before = self.invisible_character_snapshot();
        let current = EntryPresentation {
            mask_character: character,
            ..previous
        };
        self.inner.presentation.set(current);
        self.emit_invisible_change(EntryInvisibleCharacterChange {
            kind: EntryInvisibleCharacterChangeKind::Character,
            before,
            after: self.invisible_character_snapshot(),
        });
        self.announce_presentation(previous, current);
    }

    fn emit_invisible_change(&self, change: EntryInvisibleCharacterChange) {
        if change.before.explicitly_set != change.after.explicitly_set {
            self.notify_property(EntryProperty::InvisibleCharSet);
        }
        self.inner.invisible_character_changed.emit(&change);
    }

    pub fn truncate_multiline(&self) -> bool {
        self.inner.truncate_multiline.get()
    }

    /// Paste policy only; no text, cursor or clipboard service changes.
    pub fn set_truncate_multiline(&self, truncate: bool) {
        if self.inner.truncate_multiline.get() != truncate && !self.write_refused() {
            self.advance_presentation_epoch();
        }
        self.commit_flag(
            &self.inner.truncate_multiline,
            &self.inner.truncate_multiline_changed,
            EntryProperty::TruncateMultiline,
            truncate,
        );
    }

    pub fn overwrite_mode(&self) -> bool {
        self.inner.overwrite_mode.get()
    }

    /// No text or selection changes here; native cursor redraw and blink are not scheduled.
    pub fn set_overwrite_mode(&self, overwrite: bool) {
        self.commit_flag(
            &self.inner.overwrite_mode,
            &self.inner.overwrite_mode_changed,
            EntryProperty::OverwriteMode,
            overwrite,
        );
    }

    pub fn activates_default(&self) -> bool {
        self.inner.activates_default.get()
    }

    /// GTK's default-false selector; no editing, resize or drawing effects.
    pub fn set_activates_default(&self, activates: bool) {
        self.commit_flag(
            &self.inner.activates_default,
            &self.inner.activates_default_changed,
            EntryProperty::ActivatesDefault,
            activates,
        );
    }

    fn commit_flag(
        &self,
        cell: &Cell<bool>,
        signal: &Signal<PropertyChange<bool>>,
        property: EntryProperty,
        current: bool,
    ) {
        if self.write_refused() {
            return;
        }
        let previous = cell.replace(current);
        if previous != current {
            self.notify_property(property);
            signal.emit(&PropertyChange { previous, current });
        }
    }

    pub fn get_attributes(&self) -> Option<crate::widget::LabelAttributes> {
        self.inner.attributes.borrow().clone()
    }

    pub fn get_tabs(&self) -> Option<crate::text_attributes::TextTabArray> {
        self.inner.tabs.borrow().clone()
    }

    /// Every assignment notifies, even an equal value or None.
    pub fn set_attributes(
        &self,
        attributes: Option<&crate::widget::LabelAttributes>,
    ) -> Result<(), EntryError> {
        self.ensure_writable()?;
        drop(self.inner.attributes.replace(attributes.cloned()));
        self.text_style_changed(EntryProperty::Attributes)
    }

    pub fn set_tabs(
        &self,
        tabs: Option<&crate::text_attributes::TextTabArray>,
    ) -> Result<(), EntryError> {
        self.ensure_writable()?;
        drop(self.inner.tabs.replace(tabs.cloned()));
        self.text_style_changed(EntryProperty::Tabs)
    }

    fn text_style_changed(&self, property: EntryProperty) -> Result<(), EntryError> {
        self.notify_property(property);
        self.recompute();
        self.widget().queue_resize()?;
        Ok(())
    }
}

// The owning Entry groups property/changed notifications around each buffer operation; a retained
// model still edits without its Entry.
struct EntryEditableClass(WeakEntry);

impl EntryEditableClass {
    fn endpoint(&self, model: &EditableModel, request: EditableEndpointRequest) {
        let Some(entry) = self.0.upgrade() else {
            match request {
                EditableEndpointRequest::Position(position) => {
                    model.set_position_default(position);
                }
                EditableEndpointRequest::Selection { start, end } => {
                    model.select_region_default(start, end);
                }
                EditableEndpointRequest::SelectionSigned { start, end } => {
                    model.select_region_signed_default(start, end);
                }
            }
            return;
        };
        let result = entry.set_positions(model, request);
        entry.record(result);
    }
}

impl crate::editable::EditableClass for EntryEditableClass {
    fn set_position(&self, model: &EditableModel, position: Option<usize>) {
        self.endpoint(model, EditableEndpointRequest::Position(position))
    }

    fn set_selection_bounds(&self, model: &EditableModel, start: usize, end: Option<usize>) {
        self.endpoint(model, EditableEndpointRequest::Selection { start, end })
    }

    fn set_selection_bounds_signed(&self, model: &EditableModel, start: i32, end: i32) {
        self.endpoint(
            model,
            EditableEndpointRequest::SelectionSigned { start, end },
        )
    }

    fn set_editable(&self, model: &EditableModel, editable: bool) {
        match self.0.upgrade() {
            Some(entry) => {
                let result = entry.set_editable_default(model, editable);
                entry.record(result);
            }
            None => {
                model.set_editable_default(editable);
            }
        }
    }

    fn insert_text(
        &self,
        model: &EditableModel,
        position: usize,
        text: &str,
    ) -> Result<usize, EditableError> {
        let Some(entry) = self.0.upgrade() else {
            return model.insert_text_default(position, text);
        };
        let end = entry.buffer_phase(model, || model.insert_text_default(position, text))?;
        if end.saturating_sub(position) != text.chars().count() {
            entry.error_bell();
        }
        Ok(end)
    }

    fn delete_text(
        &self,
        model: &EditableModel,
        start: usize,
        end: Option<usize>,
    ) -> Result<(), EditableError> {
        match self.0.upgrade() {
            Some(entry) => entry.buffer_phase(model, || model.delete_text_default(start, end)),
            None => model.delete_text_default(start, end),
        }
    }
}

impl Entry {
    /// Inspection does not force buffer creation; endpoints and editable policy are model state.
    pub fn peek_buffer(&self) -> Option<EditableBuffer> {
        self.inner.editable.peek_buffer()
    }

    /// Like gtk_entry_get_buffer, a missing buffer is created through set_buffer.
    pub fn get_buffer(&self) -> Result<EditableBuffer, EntryError> {
        if let Some(buffer) = self.peek_buffer() {
            return Ok(buffer);
        }
        self.set_buffer_optional(Some(&EditableBuffer::new("")?))?;
        Ok(self.inner.editable.buffer()?)
    }

    pub fn set_buffer(&self, buffer: &EditableBuffer) -> Result<(), EntryError> {
        self.set_buffer_optional(Some(buffer))
    }

    /// gtk_entry_set_buffer: one freeze notifies buffer, text, lengths and masking, then the
    /// cursor moves to 0; with no buffer that move first installs a fresh one the same way.
    pub fn set_buffer_optional(&self, buffer: Option<&EditableBuffer>) -> Result<(), EntryError> {
        self.ensure_writable()?;
        // The replacement's own recompute requests merge into the one trailing pass.
        self.deferring_recompute(|| self.set_buffer_now(buffer))
    }

    fn set_buffer_now(&self, buffer: Option<&EditableBuffer>) -> Result<(), EntryError> {
        {
            // Queued before the replacement's own text notifications, as in gtk_entry_set_buffer.
            let _freeze = self.widget().freeze_notify();
            for property in [
                EntryProperty::Buffer,
                EntryProperty::Text,
                EntryProperty::TextLength,
                EntryProperty::MaxLength,
                EntryProperty::Visibility,
                EntryProperty::InvisibleChar,
                EntryProperty::InvisibleCharSet,
            ] {
                self.notify_property(property);
            }
            self.inner.editable.replace_buffer_checked(buffer)?;
        }
        if self.peek_buffer().is_none() {
            return self.set_buffer_now(Some(&EditableBuffer::new("")?));
        }
        self.inner.editable.set_position(Some(0));
        self.inner.recompute_wanted.set(true);
        Ok(())
    }

    pub fn connect_buffer_changed(
        &self,
        callback: impl Fn(&EditableBufferReplacementChange) + 'static,
    ) -> HandlerId {
        self.inner.editable.connect_buffer_replaced(callback)
    }

    pub fn disconnect_buffer_changed(&self, handler: HandlerId) -> bool {
        self.inner.editable.disconnect_buffer_replaced(handler)
    }

    pub fn get_text(&self) -> Result<String, EntryError> {
        Ok(self.get_buffer()?.text())
    }

    pub fn get_max_length(&self) -> Result<usize, EntryError> {
        Ok(self.get_buffer()?.get_max_length())
    }

    pub fn text_length(&self) -> Result<usize, EntryError> {
        Ok(self.get_buffer()?.length())
    }

    /// Delegates clamping, deletion and the limit to the acquired buffer.
    pub fn set_max_length(&self, maximum: i32) -> Result<(), EntryError> {
        self.ensure_writable()?;
        self.get_buffer()?.set_max_length_clamped(maximum);
        Ok(())
    }

    pub fn connect_max_length_changed(
        &self,
        callback: impl Fn(&EditableChange) + 'static,
    ) -> HandlerId {
        self.inner.editable.connect_max_length_changed(callback)
    }

    pub fn disconnect_max_length_changed(&self, id: HandlerId) -> bool {
        self.inner.editable.disconnect_max_length_changed(id)
    }

    /// Run one buffer phase with text-changed and property notifications frozen.
    fn buffer_phase<T>(
        &self,
        model: &EditableModel,
        phase: impl FnOnce() -> Result<T, EditableError>,
    ) -> Result<T, EditableError> {
        let _changed = model.freeze_text_changed();
        let _freeze = self.widget().freeze_notify();
        let result = phase();
        self.flush_recompute();
        result
    }

    /// Equal text is a no-op; otherwise delete and insert run as separate Editable phases, so
    /// callback vetoes affect the next phase. Allowed on hidden/read-only bodies.
    pub fn set_text(&self, text: &str) -> Result<(), EntryError> {
        self.ensure_writable()?;
        if text.contains('\0') {
            return Err(EntryError::Editable(EditableError::EmbeddedNul));
        }
        if self.get_buffer()?.text() == text {
            return Ok(());
        }
        let _blocked = self
            .inner
            .completion_handler
            .get()
            .and_then(|handler| self.editable().block_text_changed(handler));
        let _changed = self.editable().freeze_text_changed();
        let _freeze = self.widget().freeze_notify();
        self.editable().delete_text(0, None)?;
        self.editable().insert_text(0, text)?;
        Ok(())
    }

    /// Resolve endpoints against the buffer length, reset the IM context and commit both endpoints
    /// under one notification freeze, as gtk_entry_set_positions does.
    fn set_positions(
        &self,
        model: &EditableModel,
        request: EditableEndpointRequest,
    ) -> Result<(), EntryError> {
        let length = model.buffer()?.length();
        let clamp = |value: usize| value.min(length);
        let signed = |value: i32| usize::try_from(value).map_or(length, clamp);
        let (cursor, anchor) = match request {
            EditableEndpointRequest::Position(position) => {
                let position = clamp(position.unwrap_or(length));
                (position, position)
            }
            EditableEndpointRequest::Selection { start, end } => {
                (clamp(end.unwrap_or(length)), clamp(start))
            }
            EditableEndpointRequest::SelectionSigned { start, end } => (signed(end), signed(start)),
        };
        let current = model.snapshot();
        let unchanged = current.cursor == cursor && current.selection_anchor == anchor;
        let position_request = matches!(request, EditableEndpointRequest::Position(_));
        if position_request && unchanged {
            return Ok(());
        }
        self.reset_im_context()?;
        // gtk_entry_set_positions recomputes after its notify thaw.
        self.deferring_recompute(|| {
            let _freeze = self.widget().freeze_notify();
            model.assign_endpoint_positions(cursor, anchor)
        })?;
        if !unchanged {
            self.widget().queue_draw()?;
        }
        if !position_request {
            self.update_primary_selection();
        }
        Ok(())
    }

    fn set_editable_default(
        &self,
        model: &EditableModel,
        editable: bool,
    ) -> Result<(), EntryError> {
        let _freeze = self.widget().freeze_notify();
        if model.get_editable() == editable {
            model.set_editable_default(editable);
            return Ok(());
        }
        if !editable {
            self.reset_im_context()?;
            if self.widget().has_focus() {
                self.input_method_effect(|context| context.focus_out())?;
            }
            drop(self.inner.preedit.take());
        }
        // GTK3.24.52's actual branch direction: enabling adds the read-only class and
        // disabling removes it, despite the class name.
        let style = self.editable_style_context()?;
        if editable {
            style
                .add_class(ENTRY_READ_ONLY_STYLE_CLASS)
                .map_err(|error| {
                    self.style_failure(crate::widget::WidgetStyleError::Context(error))
                })?;
        } else {
            style.remove_class(ENTRY_READ_ONLY_STYLE_CLASS);
        }
        let event = model.commit_editable(editable)?;
        let focus = if editable && self.widget().has_focus() {
            self.input_method_effect(|context| context.focus_in())
        } else {
            Ok(())
        };
        model.publish_editable(&event, true);
        // The outer assignment notifies even when a CSS callback already installed the flag.
        self.notify_property(EntryProperty::Editable);
        if !self.widget().is_destroyed() {
            self.widget().queue_draw()?;
        }
        focus
    }

    /// Interactive admission precedes dispatch; the default keeps selected text, inserts at the
    /// captured cursor and then sets the returned position. Read-only insertion is a no-op.
    pub fn insert_at_cursor(&self, text: &str) -> Result<(), EntryError> {
        self.ensure_editing_interactive()?;
        self.text_action(EntryTextActionKind::InsertAtCursor, text)
    }

    /// Delete the selection or apply the pinned GTK paragraph's backspace policy.
    pub fn backspace(&self) -> Result<(), EntryError> {
        self.ensure_editing_interactive()?;
        self.text_action(EntryTextActionKind::Backspace, "")
    }

    fn text_action(&self, kind: EntryTextActionKind, text: &str) -> Result<(), EntryError> {
        if text.contains('\0') {
            return Err(EntryError::Editable(EditableError::EmbeddedNul));
        }
        let request = EntryTextActionRequest {
            kind,
            text: text.to_owned(),
            source: self.editable().snapshot(),
        };
        let normal = self.text_action_signal(kind, EntryTextActionPhase::Ordinary);
        let after = self.text_action_signal(kind, EntryTextActionPhase::After);
        let (normal_ids, after_ids) = (normal.snapshot_ids(), after.snapshot_ids());
        let frame = self.text_action_frames(kind).enter();
        emit_handled_in(normal, &request, &normal_ids, &frame.stopped);
        if frame.stopped.get() {
            return Ok(());
        }
        let class = self.class();
        let handled = match kind {
            EntryTextActionKind::InsertAtCursor => class.insert_at_cursor(self, &request),
            EntryTextActionKind::Backspace => class.backspace(self, &request),
        };
        let result = match (handled, kind) {
            (true, _) => Ok(()),
            (false, EntryTextActionKind::InsertAtCursor) => self.insert_at_cursor_default(text),
            (false, EntryTextActionKind::Backspace) => self.backspace_default(),
        };
        if !frame.stopped.get() {
            emit_handled_in(after, &request, &after_ids, &frame.stopped);
        }
        result
    }

    fn text_action_signal(
        &self,
        kind: EntryTextActionKind,
        phase: EntryTextActionPhase,
    ) -> &HandledSignal<EntryTextActionRequest> {
        match (kind, phase) {
            (EntryTextActionKind::InsertAtCursor, EntryTextActionPhase::Ordinary) => {
                &self.inner.insert_action
            }
            (EntryTextActionKind::InsertAtCursor, EntryTextActionPhase::After) => {
                &self.inner.insert_action_after
            }
            (EntryTextActionKind::Backspace, EntryTextActionPhase::Ordinary) => {
                &self.inner.backspace_action
            }
            (EntryTextActionKind::Backspace, EntryTextActionPhase::After) => {
                &self.inner.backspace_action_after
            }
        }
    }

    fn text_action_frames(&self, kind: EntryTextActionKind) -> &StopStack {
        match kind {
            EntryTextActionKind::InsertAtCursor => &self.inner.insert_frames,
            EntryTextActionKind::Backspace => &self.inner.backspace_frames,
        }
    }

    pub fn stop_text_action_emission(&self, kind: EntryTextActionKind) -> bool {
        self.text_action_frames(kind).stop()
    }

    /// Void observers; only stopping the signal suppresses later handlers.
    pub fn connect_text_action(
        &self,
        kind: EntryTextActionKind,
        phase: EntryTextActionPhase,
        callback: impl Fn(&EntryTextActionRequest) + 'static,
    ) -> HandlerId {
        self.text_action_signal(kind, phase)
            .connect(move |request| {
                callback(request);
                false
            })
    }

    pub fn connect_text_action_after(
        &self,
        kind: EntryTextActionKind,
        callback: impl Fn(&EntryTextActionRequest) -> bool + 'static,
    ) -> HandlerId {
        self.text_action_signal(kind, EntryTextActionPhase::After)
            .connect(callback)
    }

    pub fn connect_insert_at_cursor(
        &self,
        callback: impl Fn(&EntryTextActionRequest) -> bool + 'static,
    ) -> HandlerId {
        self.inner.insert_action.connect(callback)
    }

    pub fn disconnect_insert_at_cursor(&self, handler: HandlerId) -> bool {
        self.inner.insert_action.disconnect(handler)
            || self.inner.insert_action_after.disconnect(handler)
    }

    pub fn connect_backspace(
        &self,
        callback: impl Fn(&EntryTextActionRequest) -> bool + 'static,
    ) -> HandlerId {
        self.inner.backspace_action.connect(callback)
    }

    pub fn disconnect_backspace(&self, handler: HandlerId) -> bool {
        self.inner.backspace_action.disconnect(handler)
            || self.inner.backspace_action_after.disconnect(handler)
    }

    /// Resets the IM context, inserts at the captured position and moves the cursor after it.
    pub fn insert_at_cursor_default(&self, text: &str) -> Result<(), EntryError> {
        self.ensure_writable()?;
        if text.contains('\0') {
            return Err(EntryError::Editable(EditableError::EmbeddedNul));
        }
        let editable = self.editable();
        if !editable.get_editable() {
            return Ok(());
        }
        let position = editable.get_position();
        self.reset_im_context()?;
        let position = editable.insert_text(position, text)?;
        editable.set_position(Some(position));
        Ok(())
    }

    // gtk_entry_backspace: IM reset, read-only bell, selection deletion, then the previous cursor
    // interval; a combining cluster keeps its NFD prefix without the last mark.
    pub fn backspace_default(&self) -> Result<(), EntryError> {
        self.ensure_editing_interactive()?;
        self.reset_im_context()?;
        let before = self.editable().snapshot();
        if !before.editable {
            self.error_bell();
            return Err(EntryError::Editable(EditableError::ReadOnly));
        }
        if !before.selection_bounds().is_empty() {
            self.editable().delete_selection()?;
            return Ok(());
        }
        let previous = self.move_logically(&before, before.cursor, -1)?;
        if previous >= before.cursor {
            self.error_bell();
            return self.pend_cursor_blink();
        }
        let mut prefix = None;
        if self.presentation().text_visible {
            let map = crate::text_boundaries::TextCursorMap::for_gtk_paragraph(
                &before.text,
                MAX_EDITABLE_CHARACTERS,
            )
            .map_err(EntryError::CursorBoundary)?;
            if map
                .backspace_deletes_character(before.cursor)
                .map_err(EntryError::CursorBoundary)?
            {
                let range =
                    scalar_byte(&before.text, previous)..scalar_byte(&before.text, before.cursor);
                let mut normalized = crate::unicode_normalization::normalize(
                    &before.text[range],
                    crate::unicode_normalization::NormalizationForm::Nfd,
                );
                normalized.pop();
                prefix = Some(normalized).filter(|prefix| !prefix.is_empty());
            }
        }
        let editable = self.editable();
        editable.delete_text(previous, Some(before.cursor))?;
        if let Some(prefix) = prefix {
            let position = editable.insert_text(editable.get_position(), &prefix)?;
            editable.set_position(Some(position));
        }
        self.pend_cursor_blink()
    }

    /// Commit typing, replacing the selection first; with no selection overwrite removes one
    /// following cursor interval (one scalar if obscured). Capacity is computed after deletion.
    pub fn commit_text(&self, text: &str) -> Result<(), EntryError> {
        self.commit_text_inner(text, None)
    }

    /// As commit_text with the caller-resolved next cursor endpoint for visible overwrite.
    pub fn commit_text_with_cursor_boundary(
        &self,
        text: &str,
        next_cursor: usize,
    ) -> Result<(), EntryError> {
        self.commit_text_inner(text, Some(next_cursor))
    }

    fn commit_text_inner(&self, text: &str, next_cursor: Option<usize>) -> Result<(), EntryError> {
        if text.contains('\0') {
            return Err(EntryError::Editable(EditableError::EmbeddedNul));
        }
        self.ensure_editing_interactive()?;
        self.commit_text_prepared(text, next_cursor)
    }

    // The IM binding may commit to a hidden Entry (TreeView typeahead); public typing keeps
    // the interactive admission policy.
    pub(crate) fn commit_input_method_text(&self, text: &str) -> Result<(), EntryError> {
        self.ensure_live()?;
        if text.contains('\0') {
            return Err(EntryError::Editable(EditableError::EmbeddedNul));
        }
        self.get_buffer()?;
        self.commit_text_prepared(text, None)
    }

    fn commit_text_prepared(
        &self,
        text: &str,
        next_cursor: Option<usize>,
    ) -> Result<(), EntryError> {
        let current = self.inner.editable.snapshot();
        if !current.editable {
            return Err(EntryError::Editable(EditableError::ReadOnly));
        }
        self.inner.need_im_reset.set(false);
        let mut overwrite_end = None;
        if self.overwrite_mode()
            && current.cursor == current.selection_anchor
            && current.cursor < current.character_count
        {
            let end = match (self.presentation().text_visible, next_cursor) {
                (false, _) => current.cursor + 1,
                (true, Some(next_cursor)) => next_cursor,
                (true, None) => entry_cursor_boundary(&current, 1)?,
            };
            if end <= current.cursor || end > current.character_count {
                return Err(EntryError::InvalidCursorBoundary);
            }
            overwrite_end = Some(end);
        }
        // gtk_entry_enter_text: the deletion and the insertion each emit changed, then the
        // cursor moves through set_position (selection-bound notifies before cursor-position).
        let model = &self.inner.editable;
        let selection = current.selection_bounds();
        if !selection.is_empty() {
            model.delete_text(selection.start, Some(selection.end))?;
        } else if let Some(end) = overwrite_end {
            model.delete_text(current.cursor, Some(end))?;
        }
        let end = model.insert_text(model.get_position(), text)?;
        model.set_position(Some(end));
        Ok(())
    }

    /// User replacement of the current selection, with read-only checks.
    pub fn replace_selection(&self, text: &str) -> Result<(), EntryError> {
        if text.contains('\0') {
            return Err(EntryError::Editable(EditableError::EmbeddedNul));
        }
        self.ensure_editing_interactive()?;
        self.inner.editable.replace_selection(text)?;
        Ok(())
    }

    /// Paste UTF-8 at the selection; with truncate-multiline only the first line is inserted.
    pub fn paste_text(&self, text: &str) -> Result<(), EntryError> {
        if text.contains('\0') {
            return Err(EntryError::Editable(EditableError::EmbeddedNul));
        }
        self.ensure_editing_interactive()?;
        let text = first_line(text, self.truncate_multiline());
        self.inner.editable.replace_selection(text)?;
        Ok(())
    }

    /// Delete the selection or one following scalar as one user operation.
    pub fn delete_forward(&self) -> Result<(), EntryError> {
        self.ensure_editing_interactive()?;
        self.inner.editable.delete_forward()?;
        Ok(())
    }

    /// Move between logical cursor positions, keeping the anchor when extending; obscured text
    /// moves one scalar. Without extension a selection collapses to its edge.
    pub fn move_cursor(
        &self,
        movement: EntryCursorMovement,
        extend: bool,
    ) -> Result<(), EntryError> {
        self.ensure_editing_interactive()?;
        let current = self.inner.editable.snapshot();
        let selection = current.selection_bounds();
        let step = |count: i64| -> Result<usize, EntryError> {
            if self.presentation().text_visible {
                entry_cursor_boundary(&current, count)
            } else {
                Ok(clamp_scalar(&current, count))
            }
        };
        let cursor = match movement {
            EntryCursorMovement::Backward if !extend && !selection.is_empty() => selection.start,
            EntryCursorMovement::Forward if !extend && !selection.is_empty() => selection.end,
            EntryCursorMovement::Backward => step(-1)?,
            EntryCursorMovement::Forward => step(1)?,
            EntryCursorMovement::Start => 0,
            EntryCursorMovement::End => current.character_count,
        };
        self.move_endpoints(&current, cursor, extend);
        Ok(())
    }

    fn move_endpoints(&self, current: &EditableSnapshot, cursor: usize, extend: bool) {
        if extend {
            self.inner
                .editable
                .select_region(current.selection_anchor, Some(cursor));
        } else {
            self.inner.editable.set_position(Some(cursor));
        }
    }

    /// Select all current scalars; read-only text may still be selected.
    pub fn select_all(&self) -> Result<(), EntryError> {
        self.ensure_editing_interactive()?;
        self.inner.editable.select_region(0, None);
        Ok(())
    }

    /// Run-last deletion: a selection wins; line/paragraph ends with a negative count delete
    /// backward, others forward. Read-only text rings the bell and refuses.
    pub fn delete_from_cursor(&self, kind: EntryDeleteType, count: i32) -> Result<(), EntryError> {
        self.ensure_editing_interactive()?;
        let request = EntryDeleteRequest {
            kind,
            count,
            editable: self.editable().snapshot(),
            presentation: self.presentation(),
        };
        if self
            .inner
            .delete_from_cursor
            .emit_handled(&request)
            .is_some()
            || self.class().delete_from_cursor(self, &request)
        {
            return Ok(());
        }
        self.ensure_interactive()?;
        self.delete_default(kind, count)
    }

    // gtk_entry_delete_from_cursor: IM reset, read-only bell, selection deletion, then the typed
    // interval through the Editable interface; an unchanged byte length rings the bell.
    fn delete_default(&self, kind: EntryDeleteType, count: i32) -> Result<(), EntryError> {
        self.reset_im_context()?;
        let before = self.inner.editable.snapshot();
        if !before.editable {
            self.error_bell();
            return Err(EntryError::Editable(EditableError::ReadOnly));
        }
        if !before.selection_bounds().is_empty() {
            self.inner.editable.delete_selection()?;
            return Ok(());
        }
        let cursor = before.cursor;
        let (start, end) = match kind {
            EntryDeleteType::Characters => {
                let end = self.move_logically(&before, cursor, i64::from(count))?;
                (cursor.min(end), cursor.max(end))
            }
            EntryDeleteType::Words | EntryDeleteType::WordEnds => {
                let words = self.word_map(&before)?;
                let (mut start, mut end) = (cursor, cursor);
                if kind == EntryDeleteType::Words && count < 0 {
                    end = words.forward(words.backward(end));
                } else if kind == EntryDeleteType::Words && count > 0 {
                    start = words.backward(words.forward(start));
                }
                start = words.repeat(start, count.min(0));
                end = words.repeat(end, count.max(0));
                (start, end)
            }
            EntryDeleteType::DisplayLineEnds | EntryDeleteType::ParagraphEnds if count < 0 => {
                (0, cursor)
            }
            EntryDeleteType::DisplayLineEnds | EntryDeleteType::ParagraphEnds => {
                (cursor, before.character_count)
            }
            EntryDeleteType::DisplayLines | EntryDeleteType::Paragraphs => {
                (0, before.character_count)
            }
            EntryDeleteType::Whitespace => self.whitespace_around(&before),
        };
        if start != end || kind != EntryDeleteType::Whitespace {
            self.inner.editable.delete_text(start, Some(end))?;
        }
        if self.inner.editable.snapshot().text.len() == before.text.len() {
            self.error_bell();
        }
        self.pend_cursor_blink()
    }

    /// GTK movement after handled hooks; read-only text can move.
    pub fn move_cursor_action(
        &self,
        step: EntryMovementStep,
        count: i32,
        extend_selection: bool,
        resolved_direction: WidgetLayoutDirection,
    ) -> Result<(), EntryError> {
        self.ensure_editing_interactive()?;
        let request = EntryMoveRequest {
            step,
            count,
            extend_selection,
            resolved_direction,
            editable: self.editable().snapshot(),
            presentation: self.presentation(),
        };
        if self.inner.move_cursor.emit_handled(&request).is_some()
            || self.class().move_cursor(self, &request)
        {
            return Ok(());
        }
        self.ensure_interactive()?;
        self.move_default(step, count, extend_selection, resolved_direction)
    }

    // gtk_entry_move_cursor: a selection collapses to its directional edge, otherwise the step
    // moves the cursor; failed visual moves request keyboard navigation or ring the bell.
    fn move_default(
        &self,
        step: EntryMovementStep,
        count: i32,
        extend_selection: bool,
        resolved_direction: WidgetLayoutDirection,
    ) -> Result<(), EntryError> {
        use EntryMovementStep as Step;
        self.reset_im_context()?;
        let current = self.inner.editable.snapshot();
        let (low, high) = (
            current.cursor.min(current.selection_anchor),
            current.cursor.max(current.selection_anchor),
        );
        // Widen before reversing so i32::MIN has defined behavior.
        let word_count = match resolved_direction {
            WidgetLayoutDirection::RightToLeft => -i64::from(count),
            WidgetLayoutDirection::LeftToRight => i64::from(count),
        };
        let ends = if count < 0 {
            0
        } else {
            current.character_count
        };
        let mut bell = false;
        let cursor = if current.cursor != current.selection_anchor && !extend_selection {
            match step {
                Step::VisualPositions => {
                    // get_better_cursor_x: keep whichever endpoint lies further in the motion.
                    let (visual, rtl) = self.visual_clusters(&current)?;
                    let x = |position| Self::visual_boundary(&visual, rtl, position);
                    let (cursor_x, bound_x) = (x(current.cursor), x(current.selection_anchor));
                    let keep_cursor = if count <= 0 {
                        cursor_x < bound_x
                    } else {
                        cursor_x > bound_x
                    };
                    if keep_cursor {
                        current.cursor
                    } else {
                        current.selection_anchor
                    }
                }
                Step::Words if word_count < 0 => low,
                Step::LogicalPositions if count < 0 => low,
                Step::Words | Step::LogicalPositions => high,
                Step::DisplayLineEnds | Step::ParagraphEnds | Step::BufferEnds => ends,
                Step::DisplayLines | Step::Paragraphs | Step::Pages | Step::HorizontalPages => {
                    current.cursor
                }
            }
        } else {
            match step {
                Step::LogicalPositions => {
                    self.move_logically(&current, current.cursor, i64::from(count))?
                }
                Step::VisualPositions => {
                    let cursor = self.move_visually(&current, count)?;
                    if cursor == current.cursor && extend_selection {
                        bell = true;
                    } else if cursor == current.cursor {
                        self.navigate_from_failed_move(count)?;
                    }
                    cursor
                }
                Step::Words => {
                    let steps = match resolved_direction {
                        WidgetLayoutDirection::RightToLeft => count.saturating_neg(),
                        WidgetLayoutDirection::LeftToRight => count,
                    };
                    let cursor = self.word_map(&current)?.repeat(current.cursor, steps);
                    bell = cursor == current.cursor;
                    cursor
                }
                Step::DisplayLineEnds | Step::ParagraphEnds | Step::BufferEnds => {
                    bell = ends == current.cursor;
                    ends
                }
                Step::DisplayLines | Step::Paragraphs | Step::Pages | Step::HorizontalPages => {
                    current.cursor
                }
            }
        };
        if bell {
            self.error_bell();
        }
        self.move_endpoints(&current, cursor, extend_selection);
        self.pend_cursor_blink()
    }

    /// Run-last overwrite toggle, even on read-only text; no property notification is emitted.
    pub fn toggle_overwrite(&self) -> Result<(), EntryError> {
        self.ensure_interactive()?;
        let request = EntryOverwriteRequest {
            overwrite_mode: self.overwrite_mode(),
            editable: self.editable().snapshot(),
        };
        if self.inner.toggle_overwrite.emit_handled(&request).is_some()
            || self.class().toggle_overwrite(self, &request)
        {
            return Ok(());
        }
        self.ensure_interactive()?;
        self.inner.overwrite_mode.set(!self.overwrite_mode());
        Ok(())
    }

    /// Run-last direction toggle; text, selection and IME state are unchanged.
    pub fn toggle_direction(&self) -> Result<(), EntryError> {
        self.ensure_writable()?;
        let from = self.widget().direction();
        if self.inner.toggle_direction.emit_handled(&from).is_some()
            || self.class().toggle_direction(self, from)
        {
            return Ok(());
        }
        self.toggle_direction_default()
    }

    pub fn toggle_direction_default(&self) -> Result<(), EntryError> {
        self.ensure_writable()?;
        let direction = match self.widget().direction() {
            WidgetLayoutDirection::LeftToRight => WidgetLayoutDirection::RightToLeft,
            WidgetLayoutDirection::RightToLeft => WidgetLayoutDirection::LeftToRight,
        };
        self.widget().set_direction(Some(direction))?;
        Ok(())
    }

    /// Stop ends emission before later observers and the run-last class/default.
    pub fn connect_toggle_direction(
        &self,
        callback: impl Fn(&WidgetLayoutDirection) -> EntryDirectionControl + 'static,
    ) -> HandlerId {
        self.inner
            .toggle_direction
            .connect(move |direction| callback(direction) == EntryDirectionControl::Stop)
    }

    pub fn disconnect_toggle_direction(&self, handler: HandlerId) -> bool {
        self.inner.toggle_direction.disconnect(handler)
    }

    /// Bind without owning or reparenting the Button. Hidden or insensitive targets may be bound;
    /// activation needs sensitivity, not visibility.
    pub fn bind_default_button(&self, button: Option<&Button>) -> Result<(), EntryError> {
        self.ensure_writable()?;
        if button.is_some_and(|button| button.widget().is_destroyed()) {
            return Err(EntryError::Widget(WidgetError::Destroyed));
        }
        drop(
            self.inner
                .default_button
                .replace(button.map(Button::downgrade)),
        );
        Ok(())
    }

    pub fn default_button(&self) -> Option<Button> {
        let binding = self.inner.default_button.borrow().clone();
        binding.and_then(|button| button.upgrade())
    }

    /// Run-last activation, even on a hidden or read-only Entry; stop_activate ends the emission.
    pub fn activate(&self) -> Result<(), EntryError> {
        let event = EntryActivation {
            editable: self.inner.editable.snapshot(),
            presentation: self.presentation(),
        };
        let normal_ids = self.inner.activated.snapshot_ids();
        let after_ids = self.inner.activated_after.snapshot_ids();
        let frame = self.inner.activation_frames.enter();
        let stopped = || frame.stopped.get();
        self.inner
            .activated
            .emit_in(&event, &normal_ids, |_, ()| false, stopped);
        if stopped() {
            return Ok(());
        }
        let result = if self.class().activate(self, &event) {
            Ok(())
        } else {
            self.activate_default()
        };
        if !stopped() {
            self.inner
                .activated_after
                .emit_in(&event, &after_ids, |_, ()| false, stopped);
        }
        result
    }

    /// Inherited activation: a bound Button override wins and never falls back; otherwise the
    /// containing Window activates its default unless that would loop back to this Entry.
    pub fn activate_default(&self) -> Result<(), EntryError> {
        if !self.activates_default() {
            return Ok(());
        }
        self.ensure_live()?;
        if self.inner.default_button.borrow().is_some() {
            let Some(target) = self.default_button() else {
                return Ok(());
            };
            if !target.widget().is_effectively_sensitive() {
                return Err(EntryError::Widget(WidgetError::Insensitive));
            }
            target.emit_action(crate::widget::ButtonAction::Activate)?;
            return Ok(());
        }
        self.activate_containing_window().map(drop)
    }

    /// activate_default's containing-Window half, reported (None without a Window): Window and
    /// default captured before activation, the selection condition and the Window's result.
    pub fn activate_containing_window(&self) -> Result<Option<EntryWindowActivation>, EntryError> {
        let Some(window) = self.widget().containing_window()? else {
            return Ok(None);
        };
        let default = window.get_default_widget();
        let is_entry = |state: &WidgetState| state.shares_state_with(&self.widget());
        let default_is_entry = default
            .as_ref()
            .is_some_and(|selected| is_entry(&selected.widget_state()));
        let focus_is_entry = window
            .get_focus()
            .is_some_and(|selected| is_entry(&selected.widget_state()));
        let default_sensitive = default
            .as_ref()
            .is_some_and(|selected| selected.widget_state().is_sensitive());
        let condition = if default_is_entry {
            EntryWindowActivationCondition::DefaultIsEntry
        } else if focus_is_entry && !default_sensitive {
            EntryWindowActivationCondition::FocusedWithoutSensitiveDefault
        } else {
            EntryWindowActivationCondition::Admitted
        };
        let report = (condition == EntryWindowActivationCondition::Admitted)
            .then(|| window.activate_reported(crate::window::WindowActivationKind::Default));
        let summary = EntryWindowSummary {
            condition,
            window: report.as_ref().map(|report| report.summary),
        };
        Ok(Some(EntryWindowActivation {
            window,
            default,
            condition,
            activated: report.as_ref().map(|report| report.summary.accepted),
            report,
            summary,
        }))
    }

    pub fn connect_activate(&self, callback: impl Fn(&EntryActivation) + 'static) -> HandlerId {
        self.inner.activated.connect(callback)
    }

    pub fn connect_activate_after(
        &self,
        callback: impl Fn(&EntryActivation) + 'static,
    ) -> HandlerId {
        self.inner.activated_after.connect(callback)
    }

    pub fn disconnect_activate(&self, id: HandlerId) -> bool {
        self.inner.activated.disconnect(id) || self.inner.activated_after.disconnect(id)
    }

    pub fn set_activate_handler_blocked(&self, id: HandlerId, blocked: bool) -> bool {
        self.inner.activated.set_blocked(id, blocked)
            || self.inner.activated_after.set_blocked(id, blocked)
    }

    pub fn stop_activate(&self) -> bool {
        self.inner.activation_frames.stop()
    }
}

fn entry_cursor_boundary(source: &EditableSnapshot, count: i64) -> Result<usize, EntryError> {
    crate::text_boundaries::TextCursorMap::for_gtk_paragraph(&source.text, MAX_EDITABLE_CHARACTERS)
        .and_then(|map| map.move_cursor(source.cursor, count))
        .map(|boundary| boundary.scalar_offset)
        .map_err(EntryError::CursorBoundary)
}

/// Scalar movement used for obscured text, clamped to the text.
fn clamp_scalar(source: &EditableSnapshot, count: i64) -> usize {
    (source.cursor as i64 + count).clamp(0, source.character_count as i64) as usize
}

fn first_line(text: &str, truncate: bool) -> &str {
    match text.find(['\r', '\n']) {
        Some(end) if truncate => &text[..end],
        _ => text,
    }
}

fn accept_progress_time(
    snapshot: &mut EntryProgressSnapshot,
    now_ns: u64,
) -> Result<(), EntryError> {
    if snapshot
        .last_observed_time_ns
        .is_some_and(|previous| now_ns < previous)
    {
        return Err(EntryError::ProgressClockBackwards);
    }
    snapshot.last_observed_time_ns = Some(now_ns);
    Ok(())
}

/// Progress edit outcome: the notified property and whether allocation is requested.
type ProgressEdit = (Option<EntryProgressProperty>, bool);

impl Entry {
    pub fn progress_snapshot(&self) -> EntryProgressSnapshot {
        self.inner.progress.get()
    }

    pub fn get_progress_fraction(&self) -> f64 {
        self.inner.progress.get().fraction
    }

    pub fn get_progress_pulse_step(&self) -> f64 {
        self.inner.progress.get().pulse_step
    }

    fn progress_commit(
        &self,
        kind: EntryProgressChangeKind,
        edit: impl FnOnce(&mut EntryProgressSnapshot) -> Result<ProgressEdit, EntryError>,
    ) -> Result<(), EntryError> {
        self.ensure_writable()?;
        let before = self.inner.progress.get();
        let mut after = before;
        let (notified, allocate) = edit(&mut after)?;
        let changed = before != after;
        if changed {
            self.inner.progress.set(after);
        }
        if allocate {
            let _ = self.widget().queue_allocate();
            let _ = self.widget().queue_draw();
        }
        let tick = self.synchronize_progress_tick();
        self.record(tick);
        if changed {
            match notified {
                Some(EntryProgressProperty::Fraction) => {
                    self.notify_property(EntryProperty::ProgressFraction)
                }
                Some(EntryProgressProperty::PulseStep) => {
                    self.notify_property(EntryProperty::ProgressPulseStep)
                }
                None => {}
            }
            self.inner.progress_changed.emit(&EntryProgressChange {
                kind,
                before,
                after,
                notified,
            });
        }
        Ok(())
    }

    /// Clamp a finite fraction and stop activity. A former activity always notifies and requests
    /// allocation (GTK -1 sentinel); otherwise only unequal fractions do.
    pub fn set_progress_fraction(&self, fraction: f64) -> Result<(), EntryError> {
        if !fraction.is_finite() {
            return Err(EntryError::InvalidProgressValue);
        }
        self.progress_commit(EntryProgressChangeKind::Fraction, |snapshot| {
            let fraction = fraction.clamp(0.0, 1.0);
            let notify = snapshot.activity.is_some() || snapshot.fraction != fraction;
            snapshot.activity = None;
            snapshot.fraction = fraction;
            Ok((notify.then_some(EntryProgressProperty::Fraction), notify))
        })
    }

    /// Clamp a finite step to [0,1]; no allocation request or activity restart.
    pub fn set_progress_pulse_step(&self, step: f64) -> Result<(), EntryError> {
        if !step.is_finite() {
            return Err(EntryError::InvalidProgressValue);
        }
        self.progress_commit(EntryProgressChangeKind::PulseStep, |snapshot| {
            let step = step.clamp(0.0, 1.0);
            let notify = snapshot.pulse_step != step;
            snapshot.pulse_step = step;
            Ok((notify.then_some(EntryProgressProperty::PulseStep), false))
        })
    }

    /// Enter activity or update cadence on the common clock; the stored fraction resets silently
    /// and the position starts at zero even in RTL.
    pub fn progress_pulse(&self, now_ns: u64) -> Result<(), EntryError> {
        self.progress_commit(EntryProgressChangeKind::Pulse, |snapshot| {
            accept_progress_time(snapshot, now_ns)?;
            if snapshot.activity.is_none() {
                snapshot.fraction = 0.0;
            }
            let activity = snapshot.activity.get_or_insert(EntryProgressActivity {
                position: 0.0,
                backward: false,
                previous_pulse_ns: 0,
                latest_pulse_ns: 0,
                last_frame_ns: 0,
                iteration: 0.0,
                last_iteration: 0.0,
            });
            if activity.latest_pulse_ns != now_ns {
                activity.previous_pulse_ns = activity.latest_pulse_ns;
                activity.latest_pulse_ns = now_ns;
            }
            Ok((None, false))
        })
    }

    /// Advance the activity with caller frame timestamps (GTK zero tracker sentinel kept); frames
    /// later than the cadence timeout skip movement.
    pub fn advance_progress_frame(&self, now_ns: u64) -> Result<(), EntryError> {
        self.progress_commit(EntryProgressChangeKind::Frame, |snapshot| {
            accept_progress_time(snapshot, now_ns)?;
            let step = snapshot.pulse_step;
            let Some(activity) = snapshot.activity.as_mut() else {
                return Err(EntryError::ProgressInactive);
            };
            if activity.previous_pulse_ns == 0 && activity.latest_pulse_ns == 0 {
                return Ok((None, false));
            }
            let duration = ENTRY_PROGRESS_TRACKER_DURATION_NS as f64;
            if activity.last_frame_ns != 0 {
                activity.iteration += (now_ns - activity.last_frame_ns) as f64 / duration;
            }
            activity.last_frame_ns = now_ns;
            let pulse_iterations =
                (activity.latest_pulse_ns - activity.previous_pulse_ns) as f64 / duration;
            let current_iterations = (now_ns - activity.previous_pulse_ns) as f64 / duration;
            let displacement = step * (activity.iteration - activity.last_iteration)
                / pulse_iterations.max(current_iterations);
            activity.last_iteration = activity.iteration;
            if current_iterations > f64::from(ENTRY_PROGRESS_TIMEOUT_INTERVALS) * pulse_iterations {
                return Ok((None, false));
            }
            if activity.backward {
                activity.position -= displacement;
                if activity.position < 0.0 {
                    activity.position = 0.0;
                    activity.backward = false;
                }
            } else {
                activity.position += displacement;
                if activity.position > 1.0 - step {
                    activity.position = 1.0 - step;
                    activity.backward = true;
                }
            }
            Ok((None, true))
        })
    }

    pub fn progress_pulse_now(&self) -> Result<(), EntryError> {
        let time = self
            .widget()
            .attached_frame_clock()
            .and_then(|clock| clock.get_frame_time().ok())
            .and_then(|time| u64::try_from(time).ok())
            .and_then(|time| time.checked_mul(ENTRY_NS_PER_US))
            .ok_or(EntryError::InvalidProgressValue)?;
        self.progress_pulse(time)
    }

    fn synchronize_progress_tick(&self) -> Result<(), EntryError> {
        if self.progress_snapshot().activity.is_none() || self.widget().is_destroyed() {
            if let Some(id) = self.inner.progress_tick.take() {
                self.widget().remove_tick_callback(id);
            }
            return Ok(());
        }
        if self.inner.progress_tick.get().is_some() {
            return Ok(());
        }
        let weak = self.downgrade();
        let id = self.widget().add_tick_callback(move |tick| {
            let Some(entry) = weak.upgrade() else {
                return false;
            };
            let frame_time = tick
                .clock
                .get_frame_time()
                .ok()
                .and_then(|time| u64::try_from(time).ok())
                .and_then(|time| time.checked_mul(ENTRY_NS_PER_US));
            if let (Some(time), Some(_)) = (frame_time, entry.progress_snapshot().activity) {
                let result = entry.advance_progress_frame(time);
                entry.record(result);
            }
            let active =
                entry.progress_snapshot().activity.is_some() && !entry.widget().is_destroyed();
            if !active {
                entry.inner.progress_tick.set(None);
            }
            active
        })?;
        self.inner.progress_tick.set(Some(id));
        Ok(())
    }
}

#[derive(Default)]
struct EntryCursorBlink {
    scheduler: RefCell<Option<crate::cursor_blink::CursorBlink>>,
    inherited: RefCell<Option<crate::context::WeakRuntimeTimingService>>,
    explicit: Cell<bool>,
    hidden: Cell<bool>,
    controller: RefCell<Option<crate::event_controller::EventController>>,
    controller_error: RefCell<Option<crate::event_controller::ControllerError>>,
}

struct EntryBlinkController(WeakEntry);

impl crate::event_controller::EventControllerClass for EntryBlinkController {
    fn set_runtime_timing(
        &self,
        _controller: &crate::event_controller::EventController,
        service: crate::context::WeakRuntimeTimingService,
    ) -> Result<(), crate::event_controller::ControllerError> {
        if let Some(entry) = self.0.upgrade() {
            let result = entry.bind_cursor_blink_service(service);
            entry.record(result);
        }
        Ok(())
    }
}

impl Entry {
    fn install_cursor_blink(&self) -> Result<(), EntryError> {
        let weak = self.downgrade();
        self.widget().connect_settings_changed(move |_| {
            if let Some(entry) = weak.upgrade() {
                entry.record(entry.refresh_cursor_blink());
            }
        })?;
        let weak = self.downgrade();
        self.widget().connect_property_notify(move |event| {
            if !matches!(event.name, "has-focus" | "is-focus") {
                return;
            }
            if let Some(entry) = weak.upgrade() {
                if event.name == "has-focus" && entry.widget().has_focus() {
                    entry.reset_blink_time();
                }
                if event.name == "has-focus" && !entry.widget().has_focus() {
                    entry.dismiss_touch_selection();
                }
                // GTK's focus handlers restart the blink and redraw; they do not recompute.
                entry.record(entry.refresh_cursor_blink());
                entry.record(
                    entry
                        .widget()
                        .queue_draw()
                        .map(drop)
                        .map_err(EntryError::Widget),
                );
            }
        });
        let weak = self.downgrade();
        self.editable().connect_change(move |_| {
            if let Some(entry) = weak.upgrade() {
                entry.record(entry.refresh_cursor_blink());
            }
        });
        let controller = crate::event_controller::EventController::with_class(
            &self.widget(),
            Rc::new(EntryBlinkController(self.downgrade())),
        )
        .map_err(|error| {
            self.inner.blink.controller_error.replace(Some(error));
            EntryError::BlinkController
        })?;
        self.inner.blink.controller.replace(Some(controller));
        self.refresh_cursor_blink()
    }

    fn blink_callback(&self) -> impl Fn(crate::cursor_blink::CursorBlinkSnapshot) + 'static {
        let weak = self.downgrade();
        move |snapshot| {
            if let Some(entry) = weak
                .upgrade()
                .filter(|entry| !entry.widget().is_destroyed())
            {
                entry.publish_cursor_phase(snapshot.visible);
            }
        }
    }

    fn publish_cursor_phase(&self, visible: bool) {
        if self.inner.blink.hidden.replace(!visible) == !visible {
            return;
        }
        let image = self.editable().snapshot();
        if self.widget().has_focus() && image.cursor == image.selection_anchor {
            self.record(
                self.widget()
                    .queue_draw()
                    .map(drop)
                    .map_err(EntryError::Widget),
            );
        }
    }

    pub fn set_cursor_blink_main_loop(
        &self,
        main_loop: Option<crate::context::MainLoop>,
    ) -> Result<(), EntryError> {
        drop(self.inner.blink.scheduler.take());
        self.inner.blink.explicit.set(main_loop.is_some());
        match main_loop {
            Some(main_loop) => {
                let blink =
                    crate::cursor_blink::CursorBlink::for_entry(main_loop, self.blink_callback());
                self.inner.blink.scheduler.replace(Some(blink));
            }
            None => {
                let inherited = self.inner.blink.inherited.borrow().clone();
                if let Some(service) = inherited {
                    return self.bind_cursor_blink_service(service);
                }
            }
        }
        self.refresh_cursor_blink()
    }

    fn bind_cursor_blink_service(
        &self,
        service: crate::context::WeakRuntimeTimingService,
    ) -> Result<(), EntryError> {
        self.inner.blink.inherited.replace(Some(service.clone()));
        if self.inner.blink.explicit.get() {
            return Ok(());
        }
        let same = self
            .inner
            .blink
            .scheduler
            .borrow()
            .as_ref()
            .is_some_and(|blink| blink.timing_service().same_service(&service));
        if !same {
            drop(self.inner.blink.scheduler.take());
            let blink = crate::cursor_blink::CursorBlink::entry_with_service(
                service,
                self.blink_callback(),
            );
            self.inner.blink.scheduler.replace(Some(blink));
        }
        self.refresh_cursor_blink()
    }

    fn refresh_cursor_blink(&self) -> Result<(), EntryError> {
        let widget = self.widget();
        let setting = |name, default: u64| {
            u64::try_from(widget.setting_integer(name, default as i64))
                .map_err(|_| EntryError::InvalidProperty)
        };
        let policy = crate::cursor_blink::CursorBlinkPolicy {
            enabled: widget.setting_boolean("gtk-cursor-blink", true),
            cycle_milliseconds: setting(
                "gtk-cursor-blink-time",
                crate::cursor_blink::DEFAULT_CURSOR_BLINK_TIME_MS,
            )?,
            timeout_seconds: setting(
                "gtk-cursor-blink-timeout",
                crate::cursor_blink::DEFAULT_CURSOR_BLINK_TIMEOUT_SECONDS,
            )?,
        };
        let image = self.editable().snapshot();
        let gate = crate::cursor_blink::CursorBlinkGate {
            visible: true,
            editable: widget.has_focus()
                && image.editable
                && image.cursor == image.selection_anchor,
        };
        let scheduler = self.inner.blink.scheduler.borrow().clone();
        match scheduler {
            Some(blink) => blink.check(policy, gate).map_err(EntryError::CursorBlink),
            None => {
                self.publish_cursor_phase(true);
                Ok(())
            }
        }
    }

    pub fn cursor_blink_snapshot(&self) -> Option<crate::cursor_blink::CursorBlinkSnapshot> {
        let scheduler = self.inner.blink.scheduler.borrow();
        scheduler.as_ref().map(|blink| blink.snapshot())
    }

    fn reset_blink_time(&self) {
        if let Some(blink) = self.inner.blink.scheduler.borrow().as_ref() {
            blink.reset_elapsed();
        }
    }

    pub fn pend_cursor_blink(&self) -> Result<(), EntryError> {
        self.refresh_cursor_blink()?;
        let scheduler = self.inner.blink.scheduler.borrow().clone();
        if let Some(blink) = scheduler {
            blink.pend().map_err(EntryError::CursorBlink)?;
        }
        Ok(())
    }

    pub fn reset_cursor_blink(&self) -> Result<(), EntryError> {
        self.reset_blink_time();
        self.pend_cursor_blink()
    }

    pub fn take_cursor_blink_error(&self) -> Option<crate::cursor_blink::CursorBlinkError> {
        let scheduler = self.inner.blink.scheduler.borrow();
        scheduler.as_ref().and_then(|blink| blink.take_error())
    }

    pub fn take_blink_controller_error(&self) -> Option<crate::event_controller::ControllerError> {
        self.inner.blink.controller_error.take()
    }
}

// Replacing an input method drops the old binding and its preedit handler first.
struct EntryInputMethod {
    binding: crate::im_context::ImEntryBinding,
    preedit_handler: HandlerId,
}

impl Drop for EntryInputMethod {
    fn drop(&mut self) {
        self.binding.context().disconnect(self.preedit_handler);
        let _ = self.binding.context().set_client_window(None);
    }
}

impl Entry {
    pub(crate) fn editable_style_context(
        &self,
    ) -> Result<crate::style_context::StyleContext, EntryError> {
        if self.widget().is_destroyed() {
            return self
                .widget()
                .retained_style_context()
                .ok_or(EntryError::Style);
        }
        self.widget()
            .get_style_context()
            .map_err(|error| self.style_failure(error))
    }

    fn style_failure(&self, error: crate::widget::WidgetStyleError) -> EntryError {
        self.inner.style_error.replace(Some(error));
        EntryError::Style
    }

    pub fn take_style_error(&self) -> Option<crate::widget::WidgetStyleError> {
        self.inner.style_error.take()
    }

    pub fn take_input_method_effect_error(&self) -> Option<crate::im_context::ImError> {
        self.inner.im_effect_error.take()
    }

    fn input_method_effect(
        &self,
        effect: impl FnOnce(&crate::im_context::ImContext) -> Result<(), crate::im_context::ImError>,
    ) -> Result<(), EntryError> {
        let context = self
            .inner
            .input_method
            .borrow()
            .as_ref()
            .map(|method| method.binding.context())
            .ok_or(EntryError::InputMethod)?;
        effect(&context).map_err(|error| {
            self.inner.im_effect_error.replace(Some(error));
            EntryError::InputMethod
        })
    }

    pub fn get_im_module(&self) -> Option<String> {
        self.inner.im_module.borrow().clone()
    }

    /// The override commits and notifies even when the multicontext delegate rejects it; that
    /// failure is kept for take_input_method_effect_error.
    pub fn set_im_module(&self, id: Option<&str>) -> Result<(), EntryError> {
        self.ensure_writable()?;
        if id.is_some_and(|id| id.contains('\0')) {
            return Err(EntryError::InputMethod);
        }
        self.inner.im_module.replace(id.map(str::to_owned));
        let context = self
            .inner
            .input_method
            .borrow()
            .as_ref()
            .map(|method| method.binding.context());
        let delegate = context
            .and_then(|context| context.as_multicontext())
            .map(|context| context.set_context_id(id));
        if let Some(Err(error)) = delegate {
            self.inner.im_effect_error.replace(Some(error));
        }
        // GTK's context switch recomputes before the property notifies.
        self.recompute();
        self.notify_property(EntryProperty::ImModule);
        Ok(())
    }

    pub fn set_input_method_registry(
        &self,
        registry: &crate::im_context::ImModuleRegistry,
    ) -> Result<(), EntryError> {
        self.set_input_method(&crate::im_context::ImMulticontext::new(registry.clone()).context())
    }

    pub fn set_input_method(
        &self,
        context: &crate::im_context::ImContext,
    ) -> Result<(), EntryError> {
        self.inner.need_im_reset.set(false);
        drop(self.inner.input_method.take());
        if let (Some(multi), Some(module)) = (context.as_multicontext(), self.get_im_module()) {
            multi
                .set_context_id(Some(&module))
                .map_err(|_| EntryError::InputMethod)?;
        }
        let weak = self.downgrade();
        let admission = Rc::new(move || {
            weak.upgrade()
                .is_some_and(|entry| !entry.widget().is_destroyed())
        });
        let binding = context
            .bind_entry_guarded(self, admission)
            .map_err(|_| EntryError::InputMethod)?;
        let weak = self.downgrade();
        let weak_context = context.downgrade();
        let preedit_handler = context.connect_preedit_changed(move |_| {
            let (Some(entry), Some(context)) = (weak.upgrade(), weak_context.upgrade()) else {
                return;
            };
            if entry.editable().get_editable() {
                entry.record(entry.refresh_preedit(&context));
            }
        });
        self.inner.input_method.replace(Some(EntryInputMethod {
            binding,
            preedit_handler,
        }));
        self.sync_im_client_window();
        self.refresh_preedit(context)?;
        // Only a realized entry has a caret to push to the new context; GTK runs no recompute
        // while constructing an entry, so its buffer stays lazy until first use.
        if self.widget().get_realized() {
            self.recompute();
        }
        Ok(())
    }

    pub fn input_method(&self) -> Result<crate::im_context::ImContext, EntryError> {
        let current = self
            .inner
            .input_method
            .borrow()
            .as_ref()
            .map(|method| method.binding.context());
        if let Some(context) = current {
            return Ok(context);
        }
        let context = crate::im_context::ImMulticontext::default().context();
        self.set_input_method(&context)?;
        Ok(context)
    }

    /// Whether this live Entry is currently bound to the context.
    pub(crate) fn uses_input_method(&self, context: &crate::im_context::ImContext) -> bool {
        !self.widget().is_destroyed()
            && self
                .inner
                .input_method
                .borrow()
                .as_ref()
                .is_some_and(|method| method.binding.context().shares_context_with(context))
    }

    fn refresh_preedit(&self, context: &crate::im_context::ImContext) -> Result<(), EntryError> {
        if !self.uses_input_method(context) {
            return Ok(());
        }
        let preedit = context
            .get_preedit_string()
            .map_err(|_| EntryError::InputMethod)?;
        if *self.inner.preedit.borrow() == preedit {
            return Ok(());
        }
        let text = preedit.text.clone();
        self.inner.preedit.replace(preedit);
        self.widget().queue_resize()?;
        self.recompute();
        self.class().preedit_changed(self, &text);
        self.inner.preedit_changed.emit(&text);
        Ok(())
    }

    pub fn preedit(&self) -> crate::im_context::ImPreedit {
        self.inner.preedit.borrow().clone()
    }

    pub fn im_context_filter_keypress(
        &self,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<bool, EntryError> {
        // gtk_entry_im_context_filter_keypress filters a read-only entry's keys too; only its
        // commit is dropped, by the input method binding.
        self.ensure_interactive()?;
        self.input_method()?
            .filter_keypress(event)
            .map_err(|_| EntryError::InputMethod)
    }

    /// Reset only pending native key/focus activity. Clearing before dispatch keeps activity
    /// admitted during provider callbacks pending for the next reset.
    pub fn reset_im_context(&self) -> Result<(), EntryError> {
        if !self.inner.need_im_reset.replace(false) {
            return Ok(());
        }
        self.input_method_effect(|context| context.reset())
    }

    pub(crate) fn note_input_method_activity(&self, context: &crate::im_context::ImContext) {
        if self.uses_input_method(context) {
            self.inner.need_im_reset.set(true);
        }
    }

    /// Chains straight to the parent grab-focus, as GTK: no grab-focus emission, no selection
    /// and no has-focus notification.
    pub fn grab_focus_without_selecting(&self) -> Result<bool, EntryError> {
        // GTK reaches gtk_widget_grab_focus through the window, which ignores insensitive widgets.
        if !self.widget().is_destroyed() && !self.widget().is_effectively_sensitive() {
            return Ok(false);
        }
        let previous = self.inner.suppress_focus_selection.replace(true);
        let result = self.widget().grab_focus_default();
        self.inner.suppress_focus_selection.set(previous);
        Ok(result?)
    }

    /// gtk_entry_grab_focus: the parent grab-focus, then select-on-focus selects everything.
    fn grab_focus_selecting(&self) -> Result<bool, WidgetError> {
        let previous = self.inner.grabbing_focus.replace(true);
        let result = self.widget().grab_focus_default();
        self.inner.grabbing_focus.set(previous);
        let selects = self.editable().get_editable()
            && !self.inner.suppress_focus_selection.get()
            && self
                .widget()
                .setting_boolean("gtk-entry-select-on-focus", true);
        if selects && !self.widget().is_destroyed() {
            self.editable().select_region(0, None);
        }
        result
    }

    /// Disconnects the entry's completion handlers and clears the completion's entry.
    fn unbind_completion(
        &self,
        completion: &crate::entry_completion::EntryCompletion,
    ) -> Result<(), EntryError> {
        if let Some(handler) = self.inner.completion_handler.take() {
            self.editable().disconnect_text_changed(handler);
        }
        if let Some(handler) = self.inner.completion_insert_handler.take() {
            self.editable().disconnect_change(handler);
        }
        completion
            .set_entry(None)
            .map_err(|_| EntryError::InvalidProperty)
    }

    pub fn get_completion(&self) -> Option<crate::entry_completion::EntryCompletion> {
        self.inner.completion.borrow().clone()
    }

    /// Returns whether the completion changed; a completion bound to another Entry moves here,
    /// that Entry keeping its reference, as in GTK.
    pub fn set_completion(
        &self,
        completion: Option<&crate::entry_completion::EntryCompletion>,
    ) -> Result<bool, EntryError> {
        self.ensure_writable()?;
        let before = self.get_completion();
        let same = match (&before, completion) {
            (Some(before), Some(completion)) => before.same_completion(completion),
            (None, None) => true,
            _ => false,
        };
        if same {
            return Ok(false);
        }
        if let Some(before) = &before {
            self.unbind_completion(before)?;
        }
        if let Some(completion) = completion {
            completion
                .set_entry(Some(self))
                .map_err(|_| EntryError::InvalidProperty)?;
            let weak = self.downgrade();
            let handler = self.editable().connect_text_changed(move |_| {
                if let Some(entry) = weak.upgrade() {
                    if let Some(completion) = entry.get_completion() {
                        completion.entry_changed(&entry);
                    }
                }
            });
            self.inner.completion_handler.set(Some(handler));
            let weak = self.downgrade();
            let handler = self.editable().connect_change(move |change| {
                let inserted = matches!(
                    change.kind,
                    crate::editable::EditableChangeKind::Inserted { .. }
                );
                if let (true, Some(entry)) = (inserted, weak.upgrade()) {
                    if let Some(completion) = entry.get_completion() {
                        completion.entry_inserted(&entry);
                    }
                }
            });
            self.inner.completion_insert_handler.set(Some(handler));
        }
        drop(self.inner.completion.replace(completion.cloned()));
        // gtk_entry_set_completion returns before its notify when the completion is removed.
        if completion.is_some() {
            self.notify_property(EntryProperty::Completion);
        }
        Ok(true)
    }
}

// The gadget's last outer allocation and current CSS determine frame queries; the text rectangle is
// a separate commit preceding native placement. Icon queries resolve current CSS margins.
struct EntryAllocation {
    outer: Cell<GdkRectangle>,
    baseline: Cell<i32>,
    text: Cell<Option<GdkRectangle>>,
    text_baseline: Cell<i32>,
    icons: Cell<Option<[Option<GdkRectangle>; ENTRY_ICON_COUNT]>>,
}

impl Default for EntryAllocation {
    fn default() -> Self {
        Self {
            outer: Cell::new(unallocated_rectangle()),
            baseline: Cell::new(crate::widget_layout::NO_WIDGET_BASELINE),
            text: Cell::new(Some(ENTRY_EMPTY_ALLOCATION)),
            text_baseline: Cell::new(crate::widget_layout::NO_WIDGET_BASELINE),
            icons: Cell::new(Some([None; ENTRY_ICON_COUNT])),
        }
    }
}

const fn unallocated_rectangle() -> GdkRectangle {
    GdkRectangle {
        width: ENTRY_UNALLOCATED_EXTENT,
        height: ENTRY_UNALLOCATED_EXTENT,
        ..ENTRY_EMPTY_ALLOCATION
    }
}

fn pixel(value: i64) -> Result<i32, EntryError> {
    i32::try_from(value).map_err(|_| EntryError::InvalidDisplayMetrics)
}

/// Left, top, right and bottom margin plus border plus padding.
fn box_insets(css: &crate::css::CssComputedStyle) -> [i64; 4] {
    let border = i64::from(css.border_width);
    [
        i64::from(css.margin.left) + border + i64::from(css.padding.left),
        i64::from(css.margin.top) + border + i64::from(css.padding.top),
        i64::from(css.margin.right) + border + i64::from(css.padding.right),
        i64::from(css.margin.bottom) + border + i64::from(css.padding.bottom),
    ]
}

fn icon_on_right(position: EntryIconPosition, direction: WidgetLayoutDirection) -> bool {
    match direction {
        WidgetLayoutDirection::LeftToRight => position == EntryIconPosition::Secondary,
        WidgetLayoutDirection::RightToLeft => position == EntryIconPosition::Primary,
    }
}

impl Entry {
    pub fn get_frame_size(&self) -> Result<GdkRectangle, EntryError> {
        self.class().get_frame_size(self)
    }

    pub fn get_text_area_size(&self) -> Result<GdkRectangle, EntryError> {
        self.class().get_text_area_size(self)
    }

    /// GTK reads its gadget's content allocation: empty while the entry is hidden (or was never
    /// shown), and never negative for an allocation smaller than the CSS insets.
    pub fn get_frame_size_default(&self) -> Result<GdkRectangle, EntryError> {
        self.widget().ensure_live()?;
        if !self.widget().is_visible() {
            return Ok(ENTRY_EMPTY_ALLOCATION);
        }
        let mut frame = self.frame_geometry()?.0;
        frame.width = frame.width.max(0);
        frame.height = frame.height.max(0);
        Ok(frame)
    }

    pub fn get_text_area_size_default(&self) -> Result<GdkRectangle, EntryError> {
        let (mut frame, baseline) = self.frame_geometry()?;
        let widget = self.widget().allocation();
        frame.x = pixel(i64::from(frame.x) - i64::from(widget.x))?;
        frame.y = pixel(i64::from(frame.y) - i64::from(widget.y))?;
        self.inner.allocation.text_baseline.set(baseline);
        Ok(frame)
    }

    pub fn get_text_area(&self) -> Result<GdkRectangle, EntryError> {
        if !self.widget().get_realized() {
            return Ok(ENTRY_EMPTY_ALLOCATION);
        }
        let mut rectangle = self
            .inner
            .allocation
            .text
            .get()
            .ok_or(EntryError::AllocationGeometryUnavailable)?;
        let widget = self.widget().allocation();
        rectangle.x = pixel(i64::from(rectangle.x) - i64::from(widget.x))?;
        rectangle.y = pixel(i64::from(rectangle.y) - i64::from(widget.y))?;
        Ok(rectangle)
    }

    pub fn text_area_baseline(&self) -> i32 {
        self.inner.allocation.text_baseline.get()
    }

    fn style_capture(&self) -> Result<crate::style_context::StyleCapture, EntryError> {
        self.widget()
            .ensure_computed_style()
            .map_err(|error| self.style_failure(error))?;
        self.editable_style_context()?
            .capture()
            .map_err(|error| self.style_failure(error.into()))
    }

    fn path_state(
        &self,
        sensitive: bool,
    ) -> Result<crate::widget_path::WidgetPathState, EntryError> {
        use crate::widget_path::WidgetPathState;
        let mut bits = self.widget().get_state_flags().bits();
        if !sensitive {
            bits |= WidgetPathState::INSENSITIVE.bits();
        }
        WidgetPathState::from_bits(bits).map_err(|_| EntryError::InvalidDisplayMetrics)
    }

    /// gtk_css_gadget_get_content_allocation: the retained allocation (kept while hidden) minus
    /// current CSS insets, unclamped, with its baseline; a too-small allocation reads negative.
    fn frame_geometry(&self) -> Result<(GdkRectangle, i32), EntryError> {
        let [left, top, right, bottom] = box_insets(&self.style_capture()?.computed());
        let state = &self.inner.allocation;
        let outer = state.outer.get();
        let allocation = GdkRectangle {
            x: pixel(i64::from(outer.x) + left)?,
            y: pixel(i64::from(outer.y) + top)?,
            width: pixel(i64::from(outer.width) - left - right)?,
            height: pixel(i64::from(outer.height) - top - bottom)?,
        };
        let baseline = match state.baseline.get() {
            baseline if baseline >= 0 => pixel(i64::from(baseline) - top)?,
            _ => crate::widget_layout::NO_WIDGET_BASELINE,
        };
        Ok((allocation, baseline))
    }

    fn icon_allocation_style(
        &self,
        position: EntryIconPosition,
        sensitive: bool,
    ) -> Result<crate::style_context::StyleCapture, EntryError> {
        use crate::widget_path::WidgetPathState;
        let flags = self.path_state(sensitive)?;
        let hover = WidgetPathState::PRELIGHT.bits() | WidgetPathState::DROP_ACTIVE.bits();
        let mut bits = flags.bits() & !hover;
        if !flags.contains(WidgetPathState::INSENSITIVE)
            && self.inner.icons.borrow().prelight[position.index()]
        {
            bits |= WidgetPathState::PRELIGHT.bits();
        }
        let flags =
            WidgetPathState::from_bits(bits).map_err(|_| EntryError::InvalidDisplayMetrics)?;
        let side = if icon_on_right(position, self.widget().direction()) {
            "right"
        } else {
            "left"
        };
        self.style_capture()?
            .child("image", &[side], flags)
            .map_err(|error| self.style_failure(error.into()))
    }

    pub fn get_icon_at_pos(&self, x: i32, y: i32) -> Result<Option<EntryIconPosition>, EntryError> {
        for position in EntryIconPosition::ALL {
            let area = self.allocated_icon_area(position)?;
            if area.width > 0
                && area.height > 0
                && x >= area.x
                && y >= area.y
                && i64::from(x) < i64::from(area.x) + i64::from(area.width)
                && i64::from(y) < i64::from(area.y) + i64::from(area.height)
            {
                return Ok(Some(position));
            }
        }
        Ok(None)
    }

    fn query_allocated_icon_tooltip(
        &self,
        query: &crate::widget::WidgetTooltipQuery,
    ) -> Result<bool, crate::widget::WidgetTooltipError> {
        use crate::widget::WidgetTooltipError;
        if !query.widget.shares_state_with(&self.widget()) {
            return Err(WidgetTooltipError::Stale);
        }
        if query.keyboard {
            return query.widget.query_tooltip_default(query);
        }
        match self
            .get_icon_at_pos(query.x, query.y)
            .map_err(WidgetTooltipError::from_source)?
        {
            Some(position) => self
                .present_icon_tooltip(position, &query.tooltip)
                .map_err(WidgetTooltipError::Content),
            None => query.widget.query_tooltip_default(query),
        }
    }

    // Like the source gadget query, this translates the last outer box using
    // current margins and the Widget's current origin, without reallocating it.
    pub fn allocated_icon_area(
        &self,
        position: EntryIconPosition,
    ) -> Result<GdkRectangle, EntryError> {
        let (created, sensitive) = {
            let icons = self.inner.icons.borrow();
            let slot = &icons.slots[position.index()];
            (slot.created, slot.sensitive)
        };
        if !created {
            return Ok(ENTRY_EMPTY_ALLOCATION);
        }
        let outer = self
            .inner
            .allocation
            .icons
            .get()
            .and_then(|boxes| boxes[position.index()])
            .ok_or(EntryError::AllocationGeometryUnavailable)?;
        let margin = self
            .icon_allocation_style(position, sensitive)?
            .computed()
            .margin;
        let widget = self.widget().allocation();
        let (left, top) = (i64::from(margin.left), i64::from(margin.top));
        let (right, bottom) = (i64::from(margin.right), i64::from(margin.bottom));
        Ok(GdkRectangle {
            x: pixel(i64::from(outer.x) + left - i64::from(widget.x))?,
            y: pixel(i64::from(outer.y) + top - i64::from(widget.y))?,
            width: pixel((i64::from(outer.width) - left - right).max(0))?,
            height: pixel((i64::from(outer.height) - top - bottom).max(0))?,
        })
    }

    fn allocate_geometry(
        &self,
        allocation: GdkRectangle,
        baseline: i32,
    ) -> Result<(), crate::widget::WidgetClassError> {
        let widget = self.widget();
        widget.set_allocation(allocation)?;
        if !widget.is_visible() {
            return Ok(());
        }
        let state = &self.inner.allocation;
        state.outer.set(allocation);
        state.baseline.set(baseline);
        state
            .text_baseline
            .set(crate::widget_layout::NO_WIDGET_BASELINE);
        match self.allocate_icons(allocation) {
            Ok((text, boxes)) => {
                state.icons.set(Some(boxes));
                state.text.set(Some(text));
                Ok(())
            }
            Err(error) => {
                state.text.set(None);
                state.icons.set(None);
                self.record(Err(error));
                Err(crate::widget::WidgetClassError::InvalidRequest)
            }
        }
    }

    /// Place created icons at the text area ends and return the remaining text rectangle.
    fn allocate_icons(
        &self,
        allocation: GdkRectangle,
    ) -> Result<(GdkRectangle, EntryIconAreas), EntryError> {
        let mut text = self.get_text_area_size()?;
        text.x = pixel(i64::from(text.x) + i64::from(allocation.x))?;
        text.y = pixel(i64::from(text.y) + i64::from(allocation.y))?;
        let slots = self.inner.icons.borrow().slots.clone();
        let direction = self.widget().direction();
        let mut boxes = [None; ENTRY_ICON_COUNT];
        for position in EntryIconPosition::ALL {
            let slot = &slots[position.index()];
            if !slot.created {
                continue;
            }
            let style = self.icon_allocation_style(position, slot.sensitive)?;
            let [width, height] = entry_icon_natural_size(
                &entry_icon_measure_snapshot(&slot.image),
                style.computed(),
            )?;
            let x = if icon_on_right(position, direction) {
                pixel(i64::from(text.x) + i64::from(text.width) - i64::from(width))?
            } else {
                let x = text.x;
                text.x = pixel(i64::from(text.x) + i64::from(width))?;
                x
            };
            let y = pixel(i64::from(text.y) + (i64::from(text.height) - i64::from(height)) / 2)?;
            text.width = pixel(i64::from(text.width) - i64::from(width))?;
            boxes[position.index()] = Some(GdkRectangle {
                x,
                y,
                width,
                height,
            });
        }
        Ok((text, boxes))
    }

    pub fn take_render_error(&self) -> Option<EntryRenderError> {
        self.inner.render_error.take()
    }

    pub fn get_scroll_offset(&self) -> i32 {
        self.inner.scroll_offset.get()
    }

    /// GTK get_layout: the painted display layout (preedit, placeholder) with its line box at the
    /// origin; a font attribute over part of the text gives one piece per attribute run.
    pub fn get_layout(&self) -> Result<crate::text_layout::ShapedPieceLayout, EntryRenderError> {
        EntryRenderer::new(self.clone(), true)?
            .located_layout()
            .map(|(layout, _)| layout)
    }

    /// GTK get_layout_offsets: text-area origin plus the scrolled, vertically placed layout
    /// position, in the allocation coordinates paint uses.
    pub fn get_layout_offsets(&self) -> Result<(i32, i32), EntryRenderError> {
        EntryRenderer::new(self.clone(), true)?
            .located_layout()
            .map(|(_, offsets)| offsets)
    }

    /// An edit-driven recompute: held while a deferring scope is open, else run now.
    fn request_recompute(&self) {
        self.inner.recompute_wanted.set(true);
        self.flush_recompute();
    }

    /// Runs a held recompute once no deferring scope is open.
    fn flush_recompute(&self) {
        if self.inner.recompute_deferrals.get() == 0 && self.inner.recompute_wanted.replace(false) {
            self.recompute();
        }
    }

    /// Holds edit-driven recomputes for the scope, then runs a held one.
    fn deferring_recompute<T>(&self, scope: impl FnOnce() -> T) -> T {
        let deferrals = &self.inner.recompute_deferrals;
        deferrals.set(deferrals.get() + 1);
        let result = scope();
        deferrals.set(deferrals.get() - 1);
        self.flush_recompute();
        result
    }

    /// gtk_entry_recompute (3.24.52) runs at once: its IM cursor update lays the text out,
    /// creating a lazy buffer, and a realized entry adjusts its scroll offset.
    fn recompute(&self) {
        self.record(self.refresh_cursor_blink());
        if self.widget().is_destroyed() {
            return;
        }
        if self.peek_buffer().is_none() {
            let created = self.get_buffer().map(drop);
            self.record(created);
        }
        self.inner.recompute_pending.set(true);
        // Inside style resolution the next draw's scroll phase covers the pass.
        if self.inner.styling.get() {
            self.inner.recompute_pending.set(false);
            return;
        }
        self.run_recompute();
    }

    /// Realized entries adjust scrolling (notifying scroll-offset every pass), redraw and move
    /// the IM cursor; requests made during a pass run one more pass.
    fn run_recompute(&self) {
        let Some(_running) = FlagGuard::enter(&self.inner.recomputing) else {
            return;
        };
        while self.inner.recompute_pending.replace(false) {
            let widget = self.widget();
            if widget.is_destroyed() || !widget.get_realized() {
                return;
            }
            let previous = self.get_scroll_offset();
            let result =
                EntryRenderer::new(self.clone(), true).and_then(|renderer| renderer.recompute());
            if let Err(error) = result {
                self.inner.render_error.replace(Some(error));
            }
            // gtk_entry_adjust_scroll notifies scroll-offset even when it is unchanged.
            if self.get_scroll_offset() == previous {
                self.notify_property(EntryProperty::ScrollOffset);
            }
            self.record(widget.queue_draw().map(drop).map_err(EntryError::Widget));
            let mode = self
                .text_handle()
                .map_or(crate::text_handle::TextHandleMode::None, |handle| {
                    handle.get_mode()
                });
            if mode != crate::text_handle::TextHandleMode::None {
                let result = self.update_handles(mode);
                self.keep_interaction(result);
            }
        }
    }

    pub fn get_cursor_hadjustment(&self) -> Option<crate::adjustment::Adjustment> {
        self.inner.cursor_hadjustment.borrow().clone()
    }

    pub fn set_cursor_hadjustment(&self, adjustment: Option<&crate::adjustment::Adjustment>) {
        if self.write_refused() {
            return;
        }
        drop(self.inner.cursor_hadjustment.replace(adjustment.cloned()));
    }

    fn refresh_cursor_adjustment(&self) {
        if self.get_cursor_hadjustment().is_none() {
            return;
        }
        let Some(_guard) = FlagGuard::enter(&self.inner.adjusting_cursor) else {
            return;
        };
        let result = EntryRenderer::new(self.clone(), true)
            .and_then(|renderer| renderer.follow_cursor_adjustment());
        if let Err(error) = result {
            self.inner.render_error.replace(Some(error));
        }
    }

    /// Keep the cursor plus one approximate character visible in the bound adjustment.
    fn clamp_cursor_hadjustment(
        &self,
        adjustment: &crate::adjustment::Adjustment,
        geometry: EntryCursorAdjustmentGeometry,
    ) -> Result<(), crate::adjustment::AdjustmentError> {
        let x = i64::from(geometry.content_x)
            + i64::from(geometry.layout_x)
            + i64::from(geometry.cursor_x);
        let width = i64::from(geometry.approximate_character_width);
        let lower = x - width - i64::from(ENTRY_CURSOR_BEFORE_PIXELS);
        let upper = x + width + i64::from(ENTRY_CURSOR_AFTER_PIXELS);
        adjustment.clamp_page(lower as f64, upper as f64)?;
        Ok(())
    }

    /// Follow the realized scroll phase: keep the strong and then the weak cursor visible, or
    /// align fitting text by xalign. A changed offset notifies and queues a draw.
    fn adjust_scroll(
        &self,
        layout: &EntryLayoutSnapshot,
        geometry: EntryScrollGeometry,
    ) -> Result<i32, EntryError> {
        let previous = self.get_scroll_offset();
        if geometry.text_width < 0 || geometry.viewport_width < 0 {
            return Err(EntryError::InvalidDisplayMetrics);
        }
        let width = i64::from(geometry.viewport_width);
        let text_width = i64::from(geometry.text_width);
        let (minimum, maximum) = if text_width > width {
            (0, text_width - width)
        } else {
            let alignment = match layout.display.direction {
                WidgetLayoutDirection::LeftToRight => layout.display.policy.xalign,
                WidgetLayoutDirection::RightToLeft => 1.0_f32 - layout.display.policy.xalign,
            };
            let aligned = ((text_width - width) as f32 * alignment) as i64;
            (aligned, aligned)
        };
        let mut offset = i64::from(previous).clamp(minimum, maximum);
        let (strong, weak) = match geometry.dragged_selection_bound_x {
            Some(bound) => (i64::from(bound), i64::from(bound)),
            None => (
                i64::from(geometry.strong_cursor_x),
                i64::from(geometry.weak_cursor_x),
            ),
        };
        let mut strong_visible = strong - offset;
        if strong_visible < 0 {
            offset += strong_visible;
            strong_visible = 0;
        } else if strong_visible > width {
            offset += strong_visible - width;
            strong_visible = width;
        }
        let weak_visible = weak - offset;
        if weak_visible < 0 && strong_visible - weak_visible <= width {
            offset += weak_visible;
        } else if weak_visible > width && strong_visible - (weak_visible - width) >= 0 {
            offset += weak_visible - width;
        }
        let offset = pixel(offset)?;
        if offset != previous {
            self.inner.scroll_offset.set(offset);
            self.notify_property(EntryProperty::ScrollOffset);
            self.widget().queue_draw()?;
        }
        Ok(offset)
    }

    /// Scroll a prepared paint by the realized offset; unrealized entries keep the paint as is.
    fn scroll_paint(
        &self,
        layout: &EntryLayoutSnapshot,
        paint: crate::widget_paint::WidgetPaint,
    ) -> Result<crate::widget_paint::WidgetPaint, EntryRenderError> {
        if !self.widget().get_realized() {
            return Ok(paint);
        }
        let geometry = paint
            .entry_scroll_geometry()
            .map_err(|error| entry_render_failure("scroll geometry", error))?;
        let offset = self
            .adjust_scroll(layout, geometry)
            .map_err(EntryRenderError::Entry)?;
        paint
            .with_entry_scroll_offset(offset)
            .map_err(|error| entry_render_failure("scroll translation", error))
    }

    fn display_snapshot(
        &self,
        focused: bool,
        direction: WidgetLayoutDirection,
    ) -> EntryDisplaySnapshot {
        let policy = self.display_policy();
        let presentation = self.presentation();
        let editable = &self.inner.editable;
        let length = editable.length();
        let cursor = editable.get_position();
        let bounds = editable.selection_bounds();
        let anchor = if cursor == bounds.start {
            bounds.end
        } else {
            bounds.start
        };
        let blank = presentation.mask_character == '\0' && self.get_invisible_char_set();
        let (kind, text) = match &policy.placeholder_text {
            Some(placeholder) if !focused && length == 0 => {
                (EntryDisplayKind::Placeholder, placeholder.clone())
            }
            _ if presentation.text_visible => (EntryDisplayKind::Text, editable.text()),
            _ if blank => (EntryDisplayKind::Masked, String::new()),
            _ => {
                let mask = match presentation.mask_character {
                    '\0' => '*',
                    mask => mask,
                };
                (EntryDisplayKind::Masked, self.masked_text(mask))
            }
        };
        let blank = blank && kind == EntryDisplayKind::Masked;
        let hide = |value: usize| if blank { 0 } else { value };
        EntryDisplaySnapshot {
            policy,
            presentation,
            kind,
            text,
            focused,
            direction,
            selection_anchor: hide(anchor),
            cursor: hide(cursor),
            character_count: hide(length),
        }
    }

    /// Display text with the current preedit spliced in at the cursor.
    pub(crate) fn capture_layout_text(
        &self,
        focused: bool,
        direction: WidgetLayoutDirection,
    ) -> Result<EntryLayoutSnapshot, EntryError> {
        self.get_buffer()?;
        let context = self.input_method()?;
        self.refresh_preedit(&context)?;
        let display = self.display_snapshot(focused, direction);
        let raw_preedit = self.preedit();
        let index_preedit_bytes = raw_preedit.text.len();
        let preedit = if display.kind == EntryDisplayKind::Placeholder {
            crate::im_context::ImPreedit::default()
        } else {
            raw_preedit
        };
        let invisible_character_set = self.get_invisible_char_set();
        let blank =
            display.kind == EntryDisplayKind::Masked && display.presentation.mask_character == '\0';
        let (mut text, cursor) = if blank {
            let mask = if invisible_character_set { ' ' } else { '*' };
            let editable = &self.inner.editable;
            (
                std::iter::repeat_n(mask, editable.length()).collect(),
                editable.get_position(),
            )
        } else {
            (display.text.clone(), display.cursor)
        };
        let insertion_byte = scalar_byte(&text, cursor);
        text.insert_str(insertion_byte, &preedit.text);
        Ok(EntryLayoutSnapshot {
            display,
            text,
            preedit,
            insertion_byte,
            index_preedit_bytes,
            invisible_character_set,
            attributes: self.get_attributes(),
            tabs: self.get_tabs(),
        })
    }

    fn index_layout(&self) -> Result<EntryLayoutSnapshot, EntryError> {
        self.capture_layout_text(self.widget().has_focus(), self.widget().direction())
    }

    pub fn layout_index_to_text_index(&self, index: i32) -> Result<i32, EntryError> {
        self.index_layout()?.layout_index_to_text_index(index)
    }

    pub fn text_index_to_layout_index(&self, index: i32) -> Result<i32, EntryError> {
        self.index_layout()?.text_index_to_layout_index(index)
    }

    /// GTK's core horizontal request from approximate metrics, loading no font; invalid or
    /// overflowing input rejects.
    pub fn horizontal_request(
        &self,
        metrics: EntryHorizontalMetrics,
    ) -> Result<RequestedSize, EntryError> {
        let invalid =
            |width: f64| !width.is_finite() || width < 0.0 || width > f64::from(MAX_PIXEL_COUNT);
        if invalid(metrics.approximate_character_width)
            || invalid(metrics.approximate_digit_width)
            || metrics.icon_width > MAX_PIXEL_COUNT
            || metrics
                .spin_minimum
                .is_some_and(|width| width > MAX_PIXEL_COUNT)
        {
            return Err(EntryError::InvalidDisplayMetrics);
        }
        let character = metrics
            .approximate_character_width
            .max(metrics.approximate_digit_width)
            .ceil() as u64;
        let multiply = |count: i32| -> Result<u32, EntryError> {
            character
                .checked_mul(count as u64)
                .filter(|size| *size <= u64::from(MAX_PIXEL_COUNT))
                .map(|size| size as u32)
                .ok_or(EntryError::DisplayRequestOverflow)
        };
        let (width_chars, max_width_chars) = (self.width_chars(), self.max_width_chars());
        let minimum = if width_chars < 0 {
            metrics.spin_minimum.unwrap_or(DEFAULT_ENTRY_WIDTH)
        } else {
            multiply(width_chars)?
        }
        .max(metrics.icon_width);
        let natural = if max_width_chars < 0 {
            minimum
        } else {
            multiply(max_width_chars)?
        }
        .max(minimum);
        RequestedSize::new(minimum, natural).map_err(|_| EntryError::DisplayRequestOverflow)
    }
}

// Menu-sized pixbufs are forced per axis without enlarging source dimensions; named icons reserve
// menu space before pixels exist and empty slots keep their CSS box.
fn entry_icon_natural_size(
    image: &crate::image::ImageSnapshot,
    css: crate::css::CssComputedStyle,
) -> Result<[i32; 2], EntryError> {
    let dimensions = entry_icon_pixel_size(image)?;
    let [left, top, right, bottom] = box_insets(&css);
    let width = dimensions[0].max(i64::from(css.minimum_width)) + left + right;
    let height = dimensions[1].max(i64::from(css.minimum_height)) + top + bottom;
    Ok([pixel(width)?, pixel(height)?])
}

/// Icon pixel extent drawn by the force-scaled menu icon helper, before CSS insets.
fn entry_icon_pixel_size(image: &crate::image::ImageSnapshot) -> Result<[i64; 2], EntryError> {
    let menu = crate::icon_set::IconSizes::new()
        .lookup(crate::icon_set::IconSize::MENU)
        .ok_or(EntryError::AllocationGeometryUnavailable)?;
    Ok(match image.origin.as_ref() {
        Some(crate::image::ImageOrigin::Icon(
            crate::image::ImageIcon::Name(_) | crate::image::ImageIcon::Gicon(_),
        )) => [i64::from(menu.0), i64::from(menu.1)],
        Some(crate::image::ImageOrigin::Icon(crate::image::ImageIcon::Stock(_))) => image
            .storage
            .pixels()
            .map_or([i64::from(menu.0), i64::from(menu.1)], |pixels| {
                let size = pixels.dimensions();
                [i64::from(size.width()), i64::from(size.height())]
            }),
        _ => image.storage.pixels().map_or([0, 0], |pixels| {
            let size = pixels.dimensions();
            [
                i64::from(size.width()).min(i64::from(menu.0)),
                i64::from(size.height()).min(i64::from(menu.1)),
            ]
        }),
    })
}

/// Stock sizes come from their rendered pixels, as the icon helper loads them to measure; a
/// stock icon that cannot render keeps the menu size.
fn entry_icon_measure_snapshot(image: &crate::image::Image) -> Rc<crate::image::ImageSnapshot> {
    let snapshot = image.snapshot();
    let pending_stock = matches!(
        snapshot.origin,
        Some(crate::image::ImageOrigin::Icon(
            crate::image::ImageIcon::Stock(_)
        ))
    ) && snapshot.storage.pixels().is_none();
    if pending_stock {
        image.prepare_snapshot().unwrap_or(snapshot)
    } else {
        snapshot
    }
}

#[derive(Debug)]
pub enum EntryRenderError {
    Entry(EntryError),
    TextContext(Rc<crate::widget::WidgetTextContextError>),
    Color(crate::color::ColorError),
    MissingServices,
    MissingFontMap,
    MissingFontDescription,
    UnsupportedPolicy(&'static str),
    Stage {
        stage: &'static str,
        source: Box<dyn std::error::Error>,
    },
}

impl fmt::Display for EntryRenderError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "Entry rendering: {self:?}")
    }
}

impl std::error::Error for EntryRenderError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Entry(error) => Some(error),
            Self::TextContext(error) => Some(error.as_ref()),
            Self::Stage { source, .. } => Some(source.as_ref()),
            _ => None,
        }
    }
}

fn entry_render_failure(
    stage: &'static str,
    source: impl std::error::Error + 'static,
) -> EntryRenderError {
    EntryRenderError::Stage {
        stage,
        source: Box::new(source),
    }
}

/// gtk_entry_create_layout's base direction: the first strong character of the display text
/// (gdk_find_base_dir), else the widget direction. Mixed text is itemized by bidi level later.
fn entry_paragraph_direction(
    text: &str,
    fallback: WidgetLayoutDirection,
) -> crate::text_run::TextShapeDirection {
    match crate::text_bidi::layout_base_direction(text) {
        Some(crate::text_bidi::TextBidiDirection::LeftToRight) => {
            crate::text_run::TextShapeDirection::LeftToRight
        }
        Some(crate::text_bidi::TextBidiDirection::RightToLeft) => {
            crate::text_run::TextShapeDirection::RightToLeft
        }
        None => shape_direction(fallback),
    }
}

fn shape_direction(direction: WidgetLayoutDirection) -> crate::text_run::TextShapeDirection {
    match direction {
        WidgetLayoutDirection::LeftToRight => crate::text_run::TextShapeDirection::LeftToRight,
        WidgetLayoutDirection::RightToLeft => crate::text_run::TextShapeDirection::RightToLeft,
    }
}

/// A pointer hit: the nearest cursor position and, on the line, the grapheme under the pointer.
#[derive(Clone, Copy, Debug)]
struct EntryHit {
    position: usize,
    grapheme: Option<usize>,
}

/// pango_layout_line_x_to_index on one shaped line: grapheme byte, its scalar count for a trailing
/// half, and whether x is on the line; clusters split evenly, off-line x snaps to the near end.
fn layout_x_to_index(
    layout: &crate::text_layout::ShapedTextLayout,
    x: f64,
) -> Result<(usize, usize, bool), EntryRenderError> {
    let text = layout.text();
    let Some(line) = layout.lines().first() else {
        return Ok((0, 0, false));
    };
    let run = line.run();
    let origin = run.options().baseline.x();
    let rtl = run.options().direction == crate::text_run::TextShapeDirection::RightToLeft;
    let cursor_map = crate::text_boundaries::TextCursorMap::for_gtk_text(text, usize::MAX)
        .map_err(|error| EntryRenderError::Entry(EntryError::CursorBoundary(error)))?;
    let stops: Vec<usize> = cursor_map
        .boundaries()
        .iter()
        .map(|boundary| boundary.byte_offset)
        .collect();
    let glyphs = run.glyphs();
    // Visual graphemes as (left, right, byte start, scalar count).
    let mut graphemes = Vec::new();
    let (mut index, mut pen) = (0, 0.0f64);
    while index < glyphs.len() {
        let first = index;
        let start_pen = pen;
        while index < glyphs.len()
            && glyphs[index].source.byte_cluster == glyphs[first].source.byte_cluster
        {
            pen += run.glyph_advance(index).map_or(0.0, |advance| advance[0]);
            index += 1;
        }
        let Some(range) = line.glyph_source_range(first) else {
            continue;
        };
        let (left, right) = (origin + start_pen.min(pen), origin + start_pen.max(pen));
        let mut bounds: Vec<usize> = stops
            .iter()
            .copied()
            .filter(|stop| *stop > range.start && *stop < range.end)
            .collect();
        bounds.insert(0, range.start);
        bounds.push(range.end);
        let width = (right - left) / (bounds.len() - 1) as f64;
        let mut parts: Vec<_> = bounds
            .windows(2)
            .enumerate()
            .map(|(order, pair)| {
                let count = text
                    .get(pair[0]..pair[1])
                    .map_or(0, |part| part.chars().count());
                let step = width * order as f64;
                let (low, high) = if rtl {
                    (right - step - width, right - step)
                } else {
                    (left + step, left + step + width)
                };
                (low, high, pair[0], count)
            })
            .collect();
        graphemes.append(&mut parts);
    }
    graphemes.sort_by(|a, b| a.0.total_cmp(&b.0));
    let (Some(first), Some(last)) = (graphemes.first().copied(), graphemes.last().copied()) else {
        return Ok((0, 0, false));
    };
    let edge = |(_, _, byte, count): (f64, f64, usize, usize), right: bool| {
        (byte, if right != rtl { count } else { 0 }, false)
    };
    if x < first.0 {
        return Ok(edge(first, false));
    }
    if x >= last.1 {
        return Ok(edge(last, true));
    }
    let hit = graphemes
        .iter()
        .copied()
        .find(|(low, high, _, _)| x >= *low && x < *high)
        .unwrap_or(last);
    let middle = (hit.0 + hit.1) / 2.0;
    let trailing = if (x >= middle) != rtl { hit.3 } else { 0 };
    Ok((hit.2, trailing, true))
}

// Single-paragraph layouts admit tab as the only control glyph.
fn refuse_control_glyphs(text: &str) -> Result<(), EntryRenderError> {
    if text.chars().any(|character| {
        character.is_control() && character != '\t' || matches!(character, '\u{2028}' | '\u{2029}')
    }) {
        return Err(EntryRenderError::UnsupportedPolicy(
            "single-paragraph control glyph requisition",
        ));
    }
    Ok(())
}

// Scroll-pixel cursor positions at a byte of a paint's shaped layout, uniform or in pieces.
fn shaped_cursor_pixels(
    paint: &crate::widget_paint::WidgetPaint,
    byte: usize,
) -> Result<crate::text_layout::TextLineCursorPixels, crate::widget_paint::WidgetPaintError> {
    Ok(paint.shaped_cursor_positions(byte)?.scroll_pixels()?)
}

/// Style, font and text services resolved once for one measure, draw or cursor-follow pass.
struct EntryRenderer {
    entry: Entry,
    source: Option<EntryLayoutSnapshot>,
    progress: EntryProgressSnapshot,
    services: Rc<crate::widget::WidgetTextRenderServices>,
    context: crate::style_context::StyleContext,
    style: crate::style_context::StyleCapture,
    font_map: crate::font_chooser::FontMap,
    font: std::sync::Arc<crate::font::Font>,
    font_description: crate::text_attributes::TextFontDescription,
    font_size: f64,
    direction: crate::text_run::TextShapeDirection,
}

impl EntryRenderer {
    fn new(entry: Entry, with_layout: bool) -> Result<Self, EntryRenderError> {
        let widget = entry.widget();
        widget
            .ensure_computed_style()
            .map_err(|error| entry_render_failure("style admission", error))?;
        widget
            .get_pango_context()
            .map_err(EntryRenderError::TextContext)?;
        let services = widget
            .effective_text_render_services()
            .map_err(|error| entry_render_failure("text services", error))?
            .ok_or(EntryRenderError::MissingServices)?;
        let context = entry
            .editable_style_context()
            .map_err(EntryRenderError::Entry)?;
        let style = context
            .capture()
            .map_err(|error| entry_render_failure("computed style", error))?;
        let font_description = context
            .get_font_for_render(context.get_state())
            .map_err(|error| entry_render_failure("font description", error))?
            .ok_or(EntryRenderError::MissingFontDescription)?;
        let font_size =
            f64::from(font_description.size) / f64::from(crate::text_attributes::TEXT_FONT_SCALE);
        if !font_description.absolute_size || !font_size.is_finite() || font_size <= 0.0 {
            return Err(EntryRenderError::UnsupportedPolicy(
                "unresolved logical font size",
            ));
        }
        let font_map = widget
            .effective_font_map()
            .map_err(|error| entry_render_failure("font catalog", error))?
            .ok_or(EntryRenderError::MissingFontMap)?;
        let font = font_map
            .resolve(&font_description)
            .map_err(|error| entry_render_failure("font face", error))?
            .font();
        let mut direction = shape_direction(widget.direction());
        let mut source = None;
        if with_layout {
            let mut layout = entry
                .capture_layout_text(widget.has_focus(), widget.direction())
                .map_err(EntryRenderError::Entry)?;
            direction = entry_paragraph_direction(layout.paint_text(), widget.direction());
            layout.display.direction = match direction {
                crate::text_run::TextShapeDirection::LeftToRight => {
                    WidgetLayoutDirection::LeftToRight
                }
                crate::text_run::TextShapeDirection::RightToLeft => {
                    WidgetLayoutDirection::RightToLeft
                }
            };
            source = Some(layout);
        }
        Ok(Self {
            progress: entry.progress_snapshot(),
            entry,
            source,
            services,
            context,
            style,
            font_map,
            font,
            font_description,
            font_size,
            direction,
        })
    }

    fn layout(&self) -> Result<&EntryLayoutSnapshot, EntryRenderError> {
        self.source
            .as_ref()
            .ok_or(EntryRenderError::UnsupportedPolicy(
                "no text layout captured",
            ))
    }

    fn child_style(
        &self,
        name: &'static str,
        classes: &[&str],
    ) -> Result<crate::style_context::StyleCapture, EntryRenderError> {
        let flags = self
            .entry
            .path_state(true)
            .map_err(EntryRenderError::Entry)?;
        self.context
            .capture()
            .and_then(|capture| capture.child(name, classes, flags))
            .map_err(|error| entry_render_failure(name, error))
    }

    fn progress_style(&self) -> Result<crate::style_context::StyleCapture, EntryRenderError> {
        let classes: &[&str] = if self.progress.activity.is_some() {
            &["pulse"]
        } else {
            &[]
        };
        self.child_style("progress", classes)
    }

    /// Approximate character and digit widths: explicit service metrics while their face and
    /// size match the resolved font, otherwise measured from that font as GtkLabel does.
    fn width_metrics(&self) -> Result<(f64, f64), EntryRenderError> {
        let explicit = self.services.width_metrics.as_ref().filter(|metrics| {
            std::sync::Arc::ptr_eq(&metrics.font, &self.font) && metrics.font_size == self.font_size
        });
        let metrics = match explicit {
            Some(metrics) => metrics.metrics,
            None => crate::widget::LabelWidthMetrics::from_font(
                self.font.clone(),
                self.font_size,
                &self.services.shaping,
                self.services.missing_glyphs,
            )
            .map_err(|error| entry_render_failure("font width metrics", error))?,
        };
        Ok((
            metrics.approximate_character_width,
            metrics.approximate_digit_width,
        ))
    }

    fn measure(
        &self,
        axis: WidgetLayoutAxis,
        for_size: i32,
    ) -> Result<(crate::widget_layout::WidgetAxisSize, i32), EntryRenderError> {
        let css = self.style.computed();
        let [left, top, right, bottom] = box_insets(&css);
        let (along, opposite, css_minimum) = match axis {
            WidgetLayoutAxis::Horizontal => (left + right, top + bottom, css.minimum_width),
            WidgetLayoutAxis::Vertical => (top + bottom, left + right, css.minimum_height),
        };
        let content_for_size = if for_size < 0 {
            -1
        } else {
            pixel((i64::from(for_size) - opposite).max(0)).map_err(EntryRenderError::Entry)?
        };
        let mut icon_width = 0i64;
        let mut icon_height = 0i32;
        let slots = self.entry.inner.icons.borrow().slots.clone();
        for position in EntryIconPosition::ALL {
            let slot = &slots[position.index()];
            if !slot.created {
                continue;
            }
            let style = self
                .entry
                .icon_allocation_style(position, slot.sensitive)
                .map_err(EntryRenderError::Entry)?;
            let [width, height] = entry_icon_natural_size(
                &entry_icon_measure_snapshot(&slot.image),
                style.computed(),
            )
            .map_err(EntryRenderError::Entry)?;
            icon_width += i64::from(width);
            icon_height = icon_height.max(height);
        }
        let icon_width = u32::try_from(icon_width)
            .map_err(|_| EntryRenderError::Entry(EntryError::DisplayRequestOverflow))?;
        let (mut minimum, mut natural, baseline) = match axis {
            WidgetLayoutAxis::Horizontal => {
                let width_chars = self.entry.width_chars();
                let max_width_chars = self.entry.max_width_chars();
                let text_minimum = self.entry.class().text_minimum_width(&self.entry);
                if width_chars > 0 || max_width_chars > 0 {
                    let (character, digit) = self.width_metrics()?;
                    let size = self
                        .entry
                        .horizontal_request(EntryHorizontalMetrics {
                            approximate_character_width: character,
                            approximate_digit_width: digit,
                            icon_width,
                            spin_minimum: text_minimum,
                        })
                        .map_err(EntryRenderError::Entry)?;
                    (i64::from(size.minimum()), i64::from(size.natural()), -1)
                } else {
                    let minimum = if width_chars < 0 {
                        text_minimum.unwrap_or(DEFAULT_ENTRY_WIDTH)
                    } else {
                        0
                    };
                    let minimum = minimum.max(icon_width);
                    let natural = if max_width_chars < 0 { minimum } else { 0 }.max(minimum);
                    (i64::from(minimum), i64::from(natural), -1)
                }
            }
            WidgetLayoutAxis::Vertical => {
                let (height, baseline) = self.text_height(content_for_size, icon_height)?;
                (height, height, baseline)
            }
        };
        if self.progress.visible() {
            let progress = self.progress_style()?;
            let css = progress.computed();
            let [left, top, right, bottom] = box_insets(&css);
            let size = match axis {
                WidgetLayoutAxis::Horizontal => i64::from(css.minimum_width) + left + right,
                WidgetLayoutAxis::Vertical => i64::from(css.minimum_height) + top + bottom,
            };
            minimum = minimum.max(size);
            natural = natural.max(size);
        }
        let forced_minimum = minimum.max(i64::from(css_minimum));
        let forced_natural = natural.max(i64::from(css_minimum));
        let baseline = if baseline < 0 {
            -1
        } else {
            pixel((baseline + (forced_minimum - minimum) / 2 + top).max(0))
                .map_err(EntryRenderError::Entry)?
        };
        let outer = |value: i64| -> Result<i32, EntryRenderError> {
            value
                .checked_add(along)
                .filter(|value| (0..=i64::from(MAX_PIXEL_COUNT)).contains(value))
                .map(|value| value as i32)
                .ok_or(EntryRenderError::Entry(EntryError::DisplayRequestOverflow))
        };
        let size = crate::widget_layout::WidgetAxisSize {
            minimum: outer(forced_minimum)?,
            natural: outer(forced_natural)?,
        };
        Ok((size, baseline))
    }

    /// Single-line text height and baseline, centered against the tallest icon.
    fn text_height(
        &self,
        for_width: i32,
        icon_height: i32,
    ) -> Result<(i64, i64), EntryRenderError> {
        let source = self.layout()?;
        let text = if source.display.kind == EntryDisplayKind::Placeholder {
            ""
        } else {
            source.paint_text()
        };
        let width = if for_width < 0 {
            f64::from(MAX_PIXEL_COUNT)
        } else {
            f64::from(for_width)
        };
        let mut height: f64 = 0.0;
        let mut ascent = f64::NEG_INFINITY;
        let mut descent = f64::INFINITY;
        for piece in self.piece_layout(text, width)?.pieces() {
            let layout = piece.layout();
            let metrics = layout.line_metrics();
            height = height.max(layout.height());
            ascent = ascent.max(metrics.ascent);
            descent = descent.min(metrics.descent);
        }
        let units = i64::from(crate::text_run::TEXT_LAYOUT_UNITS);
        let pixels = |value: f64, nearest: bool| -> Result<i64, EntryRenderError> {
            if !value.is_finite() || value.abs() > f64::from(MAX_PIXEL_COUNT) {
                return Err(EntryRenderError::Entry(EntryError::InvalidDisplayMetrics));
            }
            let fixed = (value * units as f64 + 0.5).floor() as i64;
            Ok(if nearest {
                (fixed + units / 2).div_euclid(units)
            } else {
                fixed / units
            })
        };
        let text_height = (height.ceil() as i64).max(pixels(ascent - descent, true)?);
        let baseline = pixels(ascent, false)? + (i64::from(icon_height) - text_height).max(0) / 2;
        Ok((text_height.max(i64::from(icon_height)), baseline))
    }

    fn layout_attributes(
        &self,
    ) -> Result<Option<crate::widget::LabelAttributes>, EntryRenderError> {
        Ok(crate::widget_paint::styled_label_attributes(
            self.style.computed().text_attributes().as_ref(),
            self.layout()?.layout_attributes(),
        ))
    }

    fn run_base(&self, placeholder: bool) -> crate::widget_paint::EntryRunBase<'_> {
        crate::widget_paint::EntryRunBase {
            description: &self.font_description,
            font: &self.font,
            font_size: self.font_size,
            configuration: &self.services.shaping,
            font_map: Some(&self.font_map),
            placeholder,
        }
    }

    /// The line as measuring and paint lay it out: one layout, or pieces where attributes change
    /// the font over part of the paint text or the bidi level changes (Pango's separate runs).
    fn piece_layout(
        &self,
        text: &str,
        width: f64,
    ) -> Result<crate::text_layout::ShapedPieceLayout, EntryRenderError> {
        let source = self.layout()?;
        let placeholder = source.display.kind == EntryDisplayKind::Placeholder;
        let runs = if text == source.paint_text() {
            crate::widget_paint::entry_attribute_runs(
                self.layout_attributes()?.as_ref(),
                text,
                &self.run_base(placeholder),
            )
            .map_err(|error| entry_render_failure("requisition attribute runs", error))?
        } else {
            None
        };
        let base = match runs {
            Some(_) => None,
            None => Some(self.whole_run_style(text)?),
        };
        let runs = crate::widget_paint::entry_bidi_runs(text, runs, base.as_ref(), self.direction)
            .map_err(|error| entry_render_failure("bidi runs", error))?;
        refuse_control_glyphs(text)?;
        let Some(runs) = runs else {
            let style = base.ok_or(EntryRenderError::UnsupportedPolicy("uniform entry run"))?;
            return Ok(crate::text_layout::ShapedPieceLayout::single(
                style
                    .layout(text, width, self.services.missing_glyphs, source.tabs())
                    .map_err(|error| entry_render_failure("text layout", error))?,
            ));
        };
        let origin = crate::vector_path::PathPoint::new(0.0, 0.0)
            .map_err(|error| entry_render_failure("layout origin", error))?;
        crate::widget_paint::entry_piece_layout(
            text,
            &runs,
            width,
            self.direction,
            self.services.missing_glyphs,
            source.tabs(),
            origin,
        )
        .map_err(|error| entry_render_failure("text layout", error))
    }

    /// One run over text with the attributes resolved over the whole paint text, at the
    /// paragraph level.
    fn whole_run_style(
        &self,
        text: &str,
    ) -> Result<crate::widget_paint::EntryRunStyle, EntryRenderError> {
        let source = self.layout()?;
        let placeholder = source.display.kind == EntryDisplayKind::Placeholder;
        let resolved = crate::widget_paint::resolve_entry_paint_attributes(
            self.layout_attributes()?.as_ref(),
            source.paint_text(),
            Some(&self.font_description),
            placeholder,
        )
        .map_err(|error| entry_render_failure("requisition attributes", error))?;
        let mut style = crate::widget_paint::EntryRunStyle::resolve(
            0..text.len(),
            &resolved,
            &self.run_base(placeholder),
        )
        .map_err(|error| entry_render_failure("requisition font", error))?;
        style.level = u8::from(self.direction == crate::text_run::TextShapeDirection::RightToLeft);
        Ok(style)
    }

    /// Outer content box inside margins and the allocated text rectangle.
    fn allocated_text_geometry(&self) -> Result<(PixelRect, PixelRect), EntryRenderError> {
        let css = self.style.computed();
        let outer = self.entry.inner.allocation.outer.get();
        let margin = css.margin;
        let width = i64::from(outer.width) - i64::from(margin.left) - i64::from(margin.right);
        let height = i64::from(outer.height) - i64::from(margin.top) - i64::from(margin.bottom);
        let bounds = PixelRect::new(
            i64::from(outer.x) + i64::from(margin.left),
            i64::from(outer.y) + i64::from(margin.top),
            width.max(0) as u32,
            height.max(0) as u32,
        )
        .map_err(|error| entry_render_failure("paint bounds", error))?;
        let text = self
            .entry
            .inner
            .allocation
            .text
            .get()
            .ok_or(EntryRenderError::Entry(
                EntryError::AllocationGeometryUnavailable,
            ))?;
        let extent = |value: i32| {
            u32::try_from(value).map_err(|error| entry_render_failure("text extent", error))
        };
        let text = PixelRect::new(
            i64::from(text.x),
            i64::from(text.y),
            extent(text.width)?,
            extent(text.height)?,
        )
        .map_err(|error| entry_render_failure("text bounds", error))?;
        Ok((bounds, text))
    }

    fn text_paint_style(
        &self,
        bounds: PixelRect,
        text: PixelRect,
    ) -> Result<crate::widget_paint::WidgetPaintStyle, EntryRenderError> {
        let css = self.style.computed();
        css.check_uniform_border_paint()
            .map_err(|error| entry_render_failure("border colors", error))?;
        let border = if self.entry.has_frame() {
            css.border_width
        } else {
            0
        };
        let inset = |value: i64| -> Result<u32, EntryRenderError> {
            u32::try_from(value - i64::from(border)).map_err(|_| {
                EntryRenderError::UnsupportedPolicy("text allocation outside Entry chrome")
            })
        };
        // Text and selection are composited over the rounded frame below.
        let rounded = !css.border_radii.is_right_angled();
        let clear = crate::color::ProfiledColor::from_pixel(
            crate::surface::RgbaPixel::TRANSPARENT,
            crate::color::RgbProfile::Srgb,
        );
        let palette = crate::widget_paint::WidgetPaintPalette {
            background: if rounded { clear } else { css.background },
            border: if rounded { clear } else { css.border },
            text: css.color,
        };
        Ok(crate::widget_paint::WidgetPaintStyle {
            normal: palette,
            disabled: palette,
            active: palette,
            active_disabled: palette,
            border_width: border,
            padding: crate::widget_paint::WidgetPaintPadding {
                left: inset(text.x() - bounds.x())?,
                top: inset(text.y() - bounds.y())?,
                right: inset(bounds.right() - text.right())?,
                bottom: inset(bounds.bottom() - text.bottom())?,
            },
            font_size: self.font_size,
            horizontal: crate::widget_paint::WidgetPaintAlignment::Start,
            vertical: crate::widget_paint::WidgetPaintAlignment::Center,
            missing_glyphs: self.services.missing_glyphs,
            kerning: crate::text_run::TextKerningPolicy::Disabled,
        })
    }

    fn prepare_text_paint(
        &self,
        snapshot: crate::widget_paint::WidgetPaintSnapshot,
        bounds: PixelRect,
        text: PixelRect,
        placeholder: crate::color::ProfiledColor,
    ) -> Result<crate::widget_paint::WidgetPaint, EntryRenderError> {
        let style = self.text_paint_style(bounds, text)?;
        snapshot
            .with_entry_font_description(&self.font_description)
            .map_err(|error| entry_render_failure("text base description", error))?
            .paint_entry_shaped(
                self.font.clone(),
                style,
                self.services.flatten,
                placeholder,
                self.direction,
                &self.services.shaping,
            )
            .map_err(|error| entry_render_failure("text paint", error))
    }

    fn capture_paint(
        &self,
        bounds: PixelRect,
    ) -> Result<crate::widget_paint::WidgetPaintSnapshot, EntryRenderError> {
        Ok(
            crate::widget_paint::WidgetPaintSnapshot::capture_entry_layout(
                &self.entry,
                self.layout()?,
                bounds,
            )
            .map_err(|error| entry_render_failure("paint capture", error))?
            .with_entry_baseline(self.entry.text_area_baseline()),
        )
    }

    // Endpoint updates use the existing scroll position; scrolling is a later draw phase.
    fn follow_cursor_adjustment(&self) -> Result<(), EntryRenderError> {
        let Some(adjustment) = self.entry.get_cursor_hadjustment() else {
            return Ok(());
        };
        let (bounds, text) = self.allocated_text_geometry()?;
        let paint = self
            .text_paint(bounds, text, self.style.computed().color)?
            .with_entry_scroll_offset(self.entry.get_scroll_offset())
            .map_err(|error| entry_render_failure("adjustment layout position", error))?;
        let (width, _) = self.width_metrics()?;
        if width.trunc() > f64::from(i32::MAX) {
            return Err(EntryRenderError::Entry(EntryError::InvalidDisplayMetrics));
        }
        let cursor = paint
            .entry_scroll_geometry()
            .map_err(|error| entry_render_failure("adjustment cursor geometry", error))?;
        let geometry = EntryCursorAdjustmentGeometry {
            content_x: pixel(text.x()).map_err(EntryRenderError::Entry)?,
            layout_x: -self.entry.get_scroll_offset(),
            cursor_x: cursor.strong_cursor_x,
            approximate_character_width: width.trunc() as i32,
        };
        self.entry
            .clamp_cursor_hadjustment(&adjustment, geometry)
            .map_err(|error| entry_render_failure("cursor adjustment", error))
    }

    /// Recompute phase: adjust the scroll offset from a fresh layout, then give the input method
    /// the strong cursor clamped into the text area, as update_im_cursor_location does.
    fn recompute(&self) -> Result<(), EntryRenderError> {
        let source = self.layout()?;
        let (bounds, text) = self.allocated_text_geometry()?;
        let paint = self.text_paint(bounds, text, self.style.computed().color)?;
        let mut geometry = paint
            .entry_scroll_geometry()
            .map_err(|error| entry_render_failure("recompute geometry", error))?;
        geometry.dragged_selection_bound_x = self.dragged_bound_x(source, &paint)?;
        let offset = self
            .entry
            .adjust_scroll(source, geometry)
            .map_err(EntryRenderError::Entry)?;
        // The allocated text area, as GTK's IM cursor update reads it: a recompute does not run
        // the get_text_area_size vfunc again.
        let area = self
            .entry
            .get_text_area()
            .or_else(|_| self.entry.get_text_area_size_default())
            .map_err(EntryRenderError::Entry)?;
        let x = (i64::from(geometry.strong_cursor_x) - i64::from(offset))
            .clamp(0, i64::from(area.width.max(0)));
        let location = GdkRectangle {
            x: pixel(x).map_err(EntryRenderError::Entry)?,
            y: 0,
            width: 0,
            height: area.height.max(0),
        };
        self.entry
            .input_method_effect(|context| context.set_cursor_location(location))
            .map_err(EntryRenderError::Entry)
    }

    /// Unscrolled text paint at the current allocation, with progress geometry when visible.
    fn text_paint(
        &self,
        bounds: PixelRect,
        text: PixelRect,
        color: crate::color::ProfiledColor,
    ) -> Result<crate::widget_paint::WidgetPaint, EntryRenderError> {
        let mut snapshot = self.capture_paint(bounds)?;
        if self.progress.visible() {
            let css = self.style.computed();
            let progress = self.progress_style()?;
            let progress_css = progress.computed();
            if !progress_css.box_shadows.is_empty() || !progress_css.border_radii.is_right_angled()
            {
                return Err(EntryRenderError::UnsupportedPolicy(
                    "rounded or shadowed Entry progress",
                ));
            }
            let border = u64::from(css.border_width);
            let horizontal =
                u64::from(css.padding.left) + u64::from(css.padding.right) + 2 * border;
            let vertical = u64::from(css.padding.top) + u64::from(css.padding.bottom) + 2 * border;
            let extent = |value: u64| {
                u32::try_from(value).map_err(|error| entry_render_failure("progress extent", error))
            };
            let allocation = PixelRect::new(
                bounds.x() + i64::from(css.padding.left) + i64::from(css.border_width),
                bounds.y() + i64::from(css.padding.top) + i64::from(css.border_width),
                extent(u64::from(bounds.width()).saturating_sub(horizontal))?,
                extent(u64::from(bounds.height()).saturating_sub(vertical))?,
            )
            .map_err(|error| entry_render_failure("progress allocation", error))?;
            let [left, _, right, _] = box_insets(&progress_css);
            let minimum = i64::from(progress_css.minimum_width) + left + right;
            let geometry = self
                .progress
                .geometry(EntryProgressLayout {
                    allocation,
                    clip: bounds,
                    minimum_width: extent(minimum as u64)?,
                    direction: self.entry.widget().direction(),
                })
                .map_err(EntryRenderError::Entry)?;
            snapshot = snapshot
                .with_entry_progress_style(geometry, progress_css)
                .map_err(|error| entry_render_failure("progress capture", error))?;
        }
        self.prepare_text_paint(snapshot, bounds, text, color)
    }

    /// The painted layout at the origin and its floored widget-space origin, scrolled by the
    /// current offset; unallocated or hidden entries lay out at the text-area origin.
    fn located_layout(
        &self,
    ) -> Result<(crate::text_layout::ShapedPieceLayout, (i32, i32)), EntryRenderError> {
        let origin = crate::vector_path::PathPoint::new(0.0, 0.0)
            .map_err(|error| entry_render_failure("layout origin", error))?;
        let (bounds, text) = self.allocated_text_geometry()?;
        let paint = self
            .text_paint(bounds, text, self.style.computed().color)?
            .with_entry_scroll_offset(self.entry.get_scroll_offset())
            .map_err(|error| entry_render_failure("layout position", error))?;
        if let Some(layout) = paint.into_shaped_piece_layout() {
            let device = layout.origin();
            let floor = |value: f64| pixel(value.floor() as i64).map_err(EntryRenderError::Entry);
            let offsets = (floor(device.x())?, floor(device.y())?);
            let local = layout
                .positioned(origin)
                .map_err(|error| entry_render_failure("layout origin", error))?;
            return Ok((local, offsets));
        }
        let source = self.layout()?;
        let layout = self.piece_layout(source.paint_text(), f64::from(MAX_PIXEL_COUNT))?;
        let x = text.x() - i64::from(self.entry.get_scroll_offset());
        Ok((
            layout,
            (
                pixel(x).map_err(EntryRenderError::Entry)?,
                pixel(text.y()).map_err(EntryRenderError::Entry)?,
            ),
        ))
    }

    /// While a selection handle on the selection bound is dragged, scrolling follows the bound.
    fn dragged_bound_x(
        &self,
        source: &EntryLayoutSnapshot,
        paint: &crate::widget_paint::WidgetPaint,
    ) -> Result<Option<i32>, EntryRenderError> {
        use crate::text_handle::{TextHandleMode, TextHandlePosition};
        let Some(handle) = self.entry.text_handle() else {
            return Ok(None);
        };
        if handle.get_mode() != TextHandleMode::Selection {
            return Ok(None);
        }
        let current = self.entry.editable().snapshot();
        let (cursor, bound) = (current.cursor, current.selection_anchor);
        let dragged_end = if handle.get_is_dragged(TextHandlePosition::SELECTION_END) {
            Some(cursor.max(bound))
        } else if handle.get_is_dragged(TextHandlePosition::SelectionStart) {
            Some(cursor.min(bound))
        } else {
            None
        };
        let (Some(end), Some(text)) = (dragged_end, paint.shaped_layout_text()) else {
            return Ok(None);
        };
        if end != bound || bound == cursor {
            return Ok(None);
        }
        let byte = scalar_byte(text, source.selection().anchor);
        let pixels = shaped_cursor_pixels(paint, byte)
            .map_err(|error| entry_render_failure("selection bound", error))?;
        Ok(Some(pixels.strong_x))
    }

    /// Cursor and selection-bound x in text-area pixels (layout position minus scroll) and the
    /// resolved direction, as gtk_entry_get_cursor_locations feeds handles and the bubble.
    fn cursor_locations(&self) -> Result<EntryCursorLocations, EntryRenderError> {
        let source = self.layout()?;
        let (bounds, text) = self.allocated_text_geometry()?;
        let paint = self.text_paint(bounds, text, self.style.computed().color)?;
        let direction = match self.direction {
            crate::text_run::TextShapeDirection::LeftToRight => WidgetLayoutDirection::LeftToRight,
            crate::text_run::TextShapeDirection::RightToLeft => WidgetLayoutDirection::RightToLeft,
        };
        let offset = self.entry.get_scroll_offset();
        let Some(text) = paint.shaped_layout_text() else {
            return Ok(EntryCursorLocations {
                cursor: -offset,
                bound: -offset,
                direction,
            });
        };
        let cursor_byte = source
            .standard_cursor_byte()
            .map_err(EntryRenderError::Entry)?;
        let bound_byte = scalar_byte(text, source.selection().anchor);
        let x = |byte: usize| -> Result<i32, EntryRenderError> {
            let pixels = shaped_cursor_pixels(&paint, byte.min(text.len()))
                .map_err(|error| entry_render_failure("cursor location", error))?;
            Ok(pixels.strong_x.saturating_sub(offset))
        };
        Ok(EntryCursorLocations {
            cursor: x(cursor_byte)?,
            bound: x(bound_byte)?,
            direction,
        })
    }

    /// _gtk_text_util_create_drag_icon (see drag_icon_layout) in the Entry text color, with the
    /// widget x of the selection's first pixel.
    fn drag_icon(&self, text: &str) -> Result<(crate::surface::CpuSurface, i32), EntryRenderError> {
        let source = self.layout()?;
        let (bounds, area) = self.allocated_text_geometry()?;
        let paint = self.text_paint(bounds, area, self.style.computed().color)?;
        let offset = self.entry.get_scroll_offset();
        let selection = source.selection();
        let selection_x = match paint.shaped_layout_text() {
            Some(text) => {
                let x = |scalar: usize| -> Result<i32, EntryRenderError> {
                    let byte = scalar_byte(text, scalar);
                    Ok(shaped_cursor_pixels(&paint, byte)
                        .map_err(|error| entry_render_failure("drag range", error))?
                        .strong_x)
                };
                x(selection.anchor)?.min(x(selection.cursor)?)
            }
            None => 0,
        };
        let allocation = self.entry.widget().allocation();
        let text_x = pixel(area.x() - i64::from(allocation.x)).map_err(EntryRenderError::Entry)?;
        let selection_x = text_x + selection_x - offset;
        let layout = self.drag_icon_layout(text)?;
        let width = layout
            .lines()
            .iter()
            .map(|line| line.width())
            .fold(0.0_f64, f64::max)
            .ceil()
            .max(1.0);
        let height = layout.height().ceil().max(1.0);
        let dimensions = crate::geometry::PixelDimensions::new(width as u32, height as u32)
            .map_err(|error| entry_render_failure("drag icon size", error))?;
        let surface =
            crate::surface::CpuSurface::new(dimensions, crate::surface::RgbaPixel::TRANSPARENT)
                .map_err(|error| entry_render_failure("drag icon surface", error))?;
        let target = Rc::new(RefCell::new(surface));
        let fills = layout
            .vector_fills(self.services.flatten, self.style.computed().color)
            .map_err(|error| entry_render_failure("drag icon text", error))?;
        crate::widget::WidgetDrawContext::new(target.clone(), dimensions.bounds())
            .paint_vector_paints(&crate::cell_renderer::CellPaint::from_fills(fills).clipped_fills)
            .map_err(|error| entry_render_failure("drag icon paint", error))?;
        let surface = target.borrow().clone();
        Ok((surface, selection_x))
    }

    /// Wrapped at word or cluster boundaries within 250 pixels; seven or more lines keep the
    /// first and last three around an ellipsis.
    fn drag_icon_layout(
        &self,
        text: &str,
    ) -> Result<crate::text_layout::ShapedTextLayout, EntryRenderError> {
        let build = |text: &str, width: f64, wrap| {
            let origin = crate::vector_path::PathPoint::new(0.0, 0.0)
                .map_err(|error| entry_render_failure("drag icon origin", error))?;
            let mut options = crate::text_layout::ShapedTextLayoutOptions::new(
                origin,
                width,
                self.font_size,
                self.direction,
            );
            options.missing_glyphs = self.services.missing_glyphs;
            options.wrap = wrap;
            crate::text_layout::ShapedTextLayout::from_text_clipped(
                self.font.clone(),
                text,
                options,
                &self.services.shaping,
            )
            .map_err(|error| entry_render_failure("drag icon layout", error))
        };
        let natural = build(text, f64::from(MAX_PIXEL_COUNT), Default::default())?;
        let natural_width = natural
            .lines()
            .iter()
            .map(|line| line.width())
            .fold(0.0_f64, f64::max);
        let width = natural_width.min(ENTRY_DRAG_ICON_MAX_WIDTH);
        let wrap = crate::text_layout::ShapedTextWrapMode::WordCluster;
        let layout = build(text, width, wrap)?;
        let lines = layout.lines();
        if lines.len() < ENTRY_DRAG_ICON_MAX_LINES {
            return Ok(layout);
        }
        let kept = ENTRY_DRAG_ICON_MAX_LINES / 2;
        let mut limited = String::new();
        for line in &lines[..kept] {
            limited.push_str(text.get(line.source_range()).unwrap_or_default());
        }
        limited.push_str(ENTRY_DRAG_ICON_ELLIPSIS);
        for line in &lines[lines.len() - kept..] {
            limited.push_str(text.get(line.source_range()).unwrap_or_default());
        }
        build(&limited, width, wrap)
    }

    /// gtk_entry_find_position for a widget-relative x: the display position nearest x over
    /// the painted layout with preedit bytes folded onto the cursor, plus the grapheme under x.
    fn hit_test(&self, widget_x: f64) -> Result<EntryHit, EntryRenderError> {
        let source = self.layout()?;
        let (layout, (offset_x, _)) = self.located_layout()?;
        let allocation = self.entry.widget().allocation();
        let x = widget_x + f64::from(allocation.x) - f64::from(offset_x);
        let text = layout.text();
        let piece = layout.piece_at_x(x);
        let (local, mut trailing, on_line) = layout_x_to_index(piece.layout(), x)?;
        let mut index = piece.bytes().start + local;
        let preedit = source.preedit_byte_range();
        let folded = !preedit.is_empty()
            && source.display.kind != EntryDisplayKind::Placeholder
            && preedit.end <= text.len();
        let mut display = text.to_owned();
        if folded {
            if index >= preedit.end {
                index -= preedit.len();
            } else if index >= preedit.start {
                index = preedit.start;
                trailing = 0;
            }
            display.replace_range(preedit.clone(), "");
        }
        let before = display.get(..index.min(display.len())).unwrap_or_default();
        let grapheme = before.chars().count();
        Ok(EntryHit {
            position: grapheme + trailing,
            grapheme: on_line.then_some(grapheme),
        })
    }

    fn draw(&self, draw: &crate::widget::WidgetDraw) -> Result<(), EntryRenderError> {
        let source = self.layout()?;
        let css = self.style.computed();
        let placeholder = if source.display.kind == EntryDisplayKind::Placeholder {
            let fallback = crate::color::ProfiledColor::new(
                [ENTRY_PLACEHOLDER_CHANNEL; 3],
                1.0,
                crate::color::RgbProfile::Srgb,
            )
            .map_err(EntryRenderError::Color)?;
            self.context
                .lookup_color("placeholder_text_color")
                .map_err(|error| entry_render_failure("placeholder color", error))?
                .unwrap_or(fallback)
        } else {
            css.color
        };
        let collapsed = source.display.selection_anchor == source.display.cursor;
        let caret = source.display.focused && self.entry.editable().get_editable() && collapsed;
        let caret_aspect = if caret || self.entry.inner.pointer.dnd_position.get().is_some() {
            match self
                .context
                .get_style_property("cursor-aspect-ratio")
                .map_err(|error| entry_render_failure("cursor aspect", error))?
            {
                crate::style_values::StyleValue::Number(value)
                    if value.is_finite() && value >= 0.0 =>
                {
                    value
                }
                _ => return Err(EntryRenderError::UnsupportedPolicy("cursor aspect value")),
            }
        } else {
            0.0
        };
        if !css.box_shadows.is_empty() {
            return Err(EntryRenderError::UnsupportedPolicy("shadowed Entry chrome"));
        }
        let (bounds, text) = self.allocated_text_geometry()?;
        if bounds.is_empty() || draw.context.clip.intersection(bounds).is_none() {
            return Ok(());
        }
        let painted = self.text_paint(bounds, text, placeholder)?;
        let mut painted = self.entry.scroll_paint(source, painted)?;
        let cursor = if caret && !self.entry.inner.blink.hidden.get() {
            painted
                .entry_cursor_geometry()
                .map_err(|error| entry_render_failure("cursor geometry", error))?
        } else {
            None
        };
        // gtk_entry_render draws the drop cursor at the drag-and-drop position.
        let dnd_cursor = match (
            self.entry.inner.pointer.dnd_position.get(),
            painted.shaped_layout_text(),
        ) {
            (Some(position), Some(text)) => Some(
                painted
                    .shaped_cursor_positions(scalar_byte(text, position))
                    .map_err(|error| entry_render_failure("drop cursor", error))?,
            ),
            _ => None,
        };
        if !collapsed && source.display.kind != EntryDisplayKind::Placeholder {
            let selection = self.child_style("selection", &[])?;
            let selected = selection.computed();
            if selected.background_image.is_some() || !selected.box_shadows.is_empty() {
                return Err(EntryRenderError::UnsupportedPolicy(
                    "selection background image or shadow",
                ));
            }
            painted = painted
                .with_entry_selection(
                    crate::widget_paint::WidgetTextSelectionPolicy::BackgroundAndForeground {
                        background: selected.background,
                        foreground: selected.color,
                    },
                    self.services.flatten,
                )
                .map_err(|error| entry_render_failure("selection paint", error))?;
        }
        let rounded = !css.border_radii.is_right_angled();
        if rounded {
            let border = if self.entry.has_frame() {
                css.border_width
            } else {
                0
            };
            let fills =
                crate::scale::ScalePainter::rounded_fills(&css, bounds, draw.context.clip, border)
                    .map_err(|error| entry_render_failure("rounded frame", error))?;
            draw.context
                .paint_vector_paints(&fills)
                .map_err(|error| entry_render_failure("rounded paint", error))?;
        }
        let mut mixed = painted
            .with_background_image((!rounded).then_some(&css))
            .map_err(|error| entry_render_failure("background paint", error))?;
        for cursor in dnd_cursor.into_iter().chain(cursor) {
            let caret_width = (cursor.height * caret_aspect)
                .ceil()
                .max(ENTRY_MIN_CARET_WIDTH);
            if !caret_width.is_finite()
                || caret_width > f64::from(MAX_PIXEL_COUNT)
                || cursor.height > f64::from(MAX_PIXEL_COUNT)
            {
                return Err(EntryRenderError::UnsupportedPolicy("cursor pixel extent"));
            }
            let clip = crate::vector_render::VectorClipRect::from_rect(text)
                .map_err(|error| entry_render_failure("cursor clip", error))?;
            let mut stems = vec![(cursor.strong_x, css.caret_color)];
            if cursor.weak_x != cursor.strong_x {
                stems.push((cursor.weak_x, css.secondary_caret_color));
            }
            for (x, color) in stems {
                let rectangle = PixelRect::new(
                    x.floor() as i64,
                    cursor.top.floor() as i64,
                    caret_width as u32,
                    cursor.height.ceil() as u32,
                )
                .map_err(|error| entry_render_failure("cursor bounds", error))?;
                let fill =
                    crate::widget_paint::rectangle_fill(rectangle, color, self.services.flatten)
                        .map_err(|error| entry_render_failure("cursor paint", error))?;
                mixed
                    .paints
                    .push(crate::vector_render::VectorClippedPaintFill {
                        fill: fill.into(),
                        clip: Some(clip),
                    });
            }
        }
        let mut icons = self.icon_gadgets()?;
        for icon in &mut icons {
            mixed.paints.append(&mut icon.chrome);
        }
        let mut context = draw.context.clone();
        context.clip = context
            .clip
            .intersection(bounds)
            .ok_or(EntryRenderError::UnsupportedPolicy("empty paint clip"))?;
        context
            .paint_vector_paints_with_compositing(
                &mixed.paints,
                crate::vector_render::VectorCompositing::LinearSamples,
            )
            .map_err(|error| entry_render_failure("vector output", error))?;
        for icon in icons {
            if let Some(image) = icon.image {
                context
                    .paint_image(&image, icon.content)
                    .map_err(|error| entry_render_failure("icon output", error))?;
            }
        }
        Ok(())
    }

    /// Icon gadgets drawn after text as in gtk_entry_render: CSS background, uniform border, then
    /// force-scaled pixels with the state icon effect; unresolved sources record their failure.
    fn icon_gadgets(&self) -> Result<Vec<EntryIconGadget>, EntryRenderError> {
        let boxes = self.entry.inner.allocation.icons.get();
        let slots = self.entry.inner.icons.borrow().slots.clone();
        let mut gadgets = Vec::new();
        for position in EntryIconPosition::ALL {
            let slot = &slots[position.index()];
            let Some(outer) = boxes.and_then(|boxes| boxes[position.index()]) else {
                continue;
            };
            if !slot.created || outer.width <= 0 || outer.height <= 0 {
                continue;
            }
            let style = self
                .entry
                .icon_allocation_style(position, slot.sensitive)
                .map_err(EntryRenderError::Entry)?;
            let css = style.computed();
            if !css.box_shadows.is_empty()
                || !css.border_radii.is_right_angled()
                || css.background_image.is_some()
                || !css.icon_shadows.is_empty()
                || css.icon_transform.matrix()
                    != Some(crate::vector_transform::VectorTransform::IDENTITY)
            {
                return Err(EntryRenderError::UnsupportedPolicy(
                    "Entry icon gadget shadow, radius, image or transform",
                ));
            }
            css.check_uniform_border_paint()
                .map_err(|error| entry_render_failure("icon border colors", error))?;
            let inset = |rect: PixelRect, sides: [i64; 4]| {
                let [left, top, right, bottom] = sides;
                let width = (i64::from(rect.width()) - left - right).max(0) as u32;
                let height = (i64::from(rect.height()) - top - bottom).max(0) as u32;
                PixelRect::new(rect.x() + left, rect.y() + top, width, height)
                    .map_err(|error| entry_render_failure("icon box", error))
            };
            let margin = css.margin;
            let outer = PixelRect::new(
                i64::from(outer.x),
                i64::from(outer.y),
                outer.width as u32,
                outer.height as u32,
            )
            .map_err(|error| entry_render_failure("icon allocation", error))?;
            let border_box = inset(
                outer,
                [margin.left, margin.top, margin.right, margin.bottom].map(i64::from),
            )?;
            let border = css.border_width;
            let padding_box = inset(border_box, [i64::from(border); 4])?;
            let padding = css.padding;
            let content = inset(
                padding_box,
                [padding.left, padding.top, padding.right, padding.bottom].map(i64::from),
            )?;
            let mut chrome = vec![self.icon_fill(border_box, css.background)?];
            if border > 0 {
                let (x, y) = (border_box.x(), border_box.y());
                let (width, height) = (border_box.width(), border_box.height());
                let side = border.min(width).min(height);
                for (x, y, width, height) in [
                    (x, y, width, side),
                    (x, border_box.bottom() - i64::from(side), width, side),
                    (x, y, side, height),
                    (border_box.right() - i64::from(side), y, side, height),
                ] {
                    let rect = PixelRect::new(x, y, width, height)
                        .map_err(|error| entry_render_failure("icon border", error))?;
                    chrome.push(self.icon_fill(rect, css.border)?);
                }
            }
            let pixels = match self.icon_pixels(&slot.image, css.icon_effect) {
                Ok(pixels) => pixels,
                Err(error) => {
                    self.entry.inner.render_error.replace(Some(error));
                    None
                }
            };
            gadgets.push(EntryIconGadget {
                chrome,
                image: pixels.map(crate::image::ImageSnapshot::from_pixels),
                content,
            });
        }
        Ok(gadgets)
    }

    fn icon_fill(
        &self,
        rect: PixelRect,
        color: crate::color::ProfiledColor,
    ) -> Result<crate::vector_render::VectorClippedPaintFill, EntryRenderError> {
        let fill = crate::widget_paint::rectangle_fill(rect, color, self.services.flatten)
            .map_err(|error| entry_render_failure("icon chrome paint", error))?;
        Ok(crate::vector_render::VectorClippedPaintFill {
            fill: fill.into(),
            clip: None,
        })
    }

    /// Resolve the slot image, force-scale it to its menu extent and apply the CSS icon effect.
    fn icon_pixels(
        &self,
        image: &crate::image::Image,
        effect: crate::css::CssIconEffect,
    ) -> Result<Option<std::sync::Arc<crate::image::ImagePixels>>, EntryRenderError> {
        let snapshot = image
            .prepare_snapshot()
            .map_err(|error| entry_render_failure("icon source", error))?;
        let Some(pixels) = snapshot.storage.pixels().cloned() else {
            return Ok(None);
        };
        let [width, height] = entry_icon_pixel_size(&snapshot).map_err(EntryRenderError::Entry)?;
        if width <= 0 || height <= 0 {
            return Ok(None);
        }
        let pixels = crate::image::scale_icon_pixels(pixels, width as u32, height as u32)
            .map_err(|error| entry_render_failure("icon scale", error))?;
        crate::icon_set::apply_icon_effect(pixels, effect)
            .map(Some)
            .map_err(|error| entry_render_failure("icon effect", error))
    }
}

struct EntryIconGadget {
    chrome: Vec<crate::vector_render::VectorClippedPaintFill>,
    image: Option<crate::image::ImageSnapshot>,
    content: PixelRect,
}

struct EntryWidgetClass(Weak<Inner>);

impl EntryWidgetClass {
    fn entry(&self) -> Option<Entry> {
        self.0.upgrade().map(|inner| Entry { inner })
    }

    fn measure(
        &self,
        axis: WidgetLayoutAxis,
        for_size: i32,
    ) -> (crate::widget_layout::WidgetAxisSize, i32) {
        let unmeasured = (
            crate::widget_layout::WidgetAxisSize {
                minimum: -1,
                natural: -1,
            },
            -1,
        );
        let Some(entry) = self.entry() else {
            return unmeasured;
        };
        let with_layout = matches!(axis, WidgetLayoutAxis::Vertical);
        match EntryRenderer::new(entry.clone(), with_layout)
            .and_then(|renderer| renderer.measure(axis, for_size))
        {
            Ok(measured) => measured,
            Err(error) => {
                entry.inner.render_error.replace(Some(error));
                unmeasured
            }
        }
    }

    fn dispatch_popup(&self, event: &crate::widget::WidgetEvent) -> bool {
        self.entry()
            .is_some_and(|entry| entry.popup_for_event(&event.event))
    }
}

impl crate::widget::WidgetClass for EntryWidgetClass {
    fn grab_focus(&self, widget: &WidgetState) -> Result<bool, WidgetError> {
        match self.entry() {
            Some(entry) => entry.grab_focus_selecting(),
            None => widget.grab_focus_default(),
        }
    }

    /// gtk_entry_mnemonic_activate: a mnemonic only focuses the entry, never activates it.
    fn mnemonic_activate(
        &self,
        widget: &WidgetState,
        _group_cycling: bool,
    ) -> Result<bool, WidgetError> {
        widget.grab_focus()?;
        Ok(true)
    }

    /// gtk_entry_realize creates the text area input window, then adjusts the scroll and
    /// publishes any selection to PRIMARY.
    fn realize(&self, widget: &WidgetState) -> Result<(), crate::widget::WidgetNativeError> {
        widget.realize_default()?;
        if let Some(entry) = self.entry() {
            entry.realize_text_area()?;
            for position in EntryIconPosition::ALL {
                entry.realize_icon_window(position)?;
            }
            entry.update_cursors()?;
            entry.recompute();
            entry.update_primary_selection();
        }
        Ok(())
    }

    // gtk_entry_state_flags_changed: a sensitivity change updates the realized cursors.
    fn state_flags_changed(&self, change: &crate::widget::WidgetStateFlagsChange) {
        let insensitive = crate::widget::WidgetStateFlags::INSENSITIVE;
        let toggled = change.previous.contains(insensitive) != change.current.contains(insensitive);
        if let (true, true, Some(entry)) = (toggled, change.widget.get_realized(), self.entry()) {
            let updated = entry.update_cursors();
            entry.record(
                updated.map_err(|error| entry.interaction_failure(EntryError::IconWindow, error)),
            );
        }
    }

    fn map<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let first = widget.map_default().await?;
            if let Some(entry) = self.entry() {
                entry.show_input_windows().await?;
            }
            Ok(first)
        })
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let mut first = None;
            if let Some(entry) = self.entry() {
                first = entry.hide_input_windows().await?;
            }
            Ok(first.or(widget.unmap_default().await?))
        })
    }

    fn unrealize<'a>(
        &'a self,
        widget: &'a WidgetState,
    ) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let mut first = None;
            if let Some(entry) = self.entry() {
                first = entry.unrealize_input_windows().await?;
            }
            Ok(first.or(widget.unrealize_default().await?))
        })
    }

    fn style_updated(&self, _widget: &WidgetState) {
        if let Some(entry) = self.entry() {
            let _styling = FlagGuard::enter(&entry.inner.styling);
            entry.update_cached_style_values();
            entry.recompute();
        }
    }

    /// GObject dispose disconnects every handler: the action, clipboard, popup, preedit and
    /// icon signals die with the entry, also mid-emission.
    fn retire_signal_handlers(&self, _widget: &WidgetState) {
        if let Some(entry) = self.entry() {
            let inner = &entry.inner;
            inner.activated.disconnect_all();
            inner.activated_after.disconnect_all();
            inner.insert_action.disconnect_all();
            inner.insert_action_after.disconnect_all();
            inner.backspace_action.disconnect_all();
            inner.backspace_action_after.disconnect_all();
            inner.toggle_overwrite.disconnect_all();
            inner.toggle_direction.disconnect_all();
            inner.delete_from_cursor.disconnect_all();
            inner.move_cursor.disconnect_all();
            inner.copy_clipboard.disconnect_all();
            inner.cut_clipboard.disconnect_all();
            inner.insert_emoji.disconnect_all();
            inner.preedit_changed.disconnect_all();
            inner.popup.normal.disconnect_all();
            inner.popup.after.disconnect_all();
            inner.clipboard.paste.disconnect_all();
            inner.clipboard.after.disconnect_all();
            inner.icon_input.disconnect_all();
            inner.icon_drag_requested.disconnect_all();
            inner.editable.retire_signal_handlers();
        }
    }

    fn query_tooltip(
        &self,
        query: &crate::widget::WidgetTooltipQuery,
    ) -> Result<bool, crate::widget::WidgetTooltipError> {
        self.entry()
            .ok_or(crate::widget::WidgetTooltipError::Stale)?
            .query_allocated_icon_tooltip(query)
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
        (
            size,
            crate::widget_layout::WidgetBaselines {
                minimum: baseline,
                natural: baseline,
            },
        )
    }

    fn draw_checked(
        &self,
        draw: &crate::widget::WidgetDraw,
    ) -> Result<bool, crate::widget::WidgetClassError> {
        let entry = self
            .entry()
            .ok_or(crate::widget::WidgetClassError::StaleOperation)?;
        EntryRenderer::new(entry, true)
            .and_then(|renderer| renderer.draw(draw))
            .map(|()| false)
            .map_err(|error| crate::widget::WidgetClassError::Drawing(Box::new(error)))
    }

    fn size_allocate(
        &self,
        _widget: &WidgetState,
        allocation: GdkRectangle,
        baseline: i32,
    ) -> Result<(), crate::widget::WidgetClassError> {
        let entry = self
            .entry()
            .ok_or(crate::widget::WidgetClassError::StaleOperation)?;
        entry.allocate_geometry(allocation, baseline)?;
        entry
            .place_input_windows()
            .map_err(|error| crate::widget::WidgetClassError::Native(Box::new(error)))
    }

    fn drag_begin(&self, event: &crate::widget::WidgetDragSourceEvent) {
        if let Some(entry) = self.entry() {
            let result = entry.drag_begin_text(event);
            entry.keep_interaction(result);
        }
    }

    fn drag_data_get(&self, request: &crate::widget::WidgetDragDataRequest) {
        if let Some(entry) = self.entry() {
            let result = entry.drag_data_get_text(request);
            entry.keep_interaction(result);
        }
    }

    fn drag_data_delete(&self, _event: &crate::widget::WidgetDragSourceEvent) {
        if let Some(entry) = self.entry() {
            let result = entry.drag_data_delete_text();
            entry.keep_interaction(result);
        }
    }

    fn drag_motion(&self, event: &crate::widget::WidgetDragDestinationEvent) -> bool {
        if let Some(entry) = self.entry() {
            let result = entry.drag_motion_text(event);
            entry.keep_interaction(result);
        }
        true
    }

    fn drag_leave(&self, _event: &crate::widget::WidgetDragLeave) {
        if let Some(entry) = self.entry() {
            let result = entry.drag_leave_text();
            entry.keep_interaction(result);
        }
    }

    fn drag_drop(&self, event: &crate::widget::WidgetDragDestinationEvent) -> bool {
        if let Some(entry) = self.entry() {
            let result = entry.drag_drop_text(event);
            entry.keep_interaction(result);
        }
        true
    }

    fn drag_data_received(&self, event: &crate::widget::WidgetDragDataReceived) {
        if let Some(entry) = self.entry() {
            let result = entry.drag_data_received_text(event);
            entry.keep_interaction(result);
        }
    }

    fn drag_end(&self, _event: &crate::widget::WidgetDragSourceEvent) {
        if let Some(entry) = self.entry() {
            let mut icons = entry.inner.icons.borrow_mut();
            icons.dragging = None;
            icons.drag_press = None;
        }
    }

    fn popup_menu(&self, _widget: &WidgetState) -> Result<bool, WidgetError> {
        let Some(entry) = self.entry() else {
            return Ok(false);
        };
        if entry.inner.popup.provider.borrow().is_none() {
            return Ok(false);
        }
        if let Err(error) = entry.request_popup(EntryPopupKind::ContextMenu) {
            entry.inner.popup.last_error.replace(Some(error));
        }
        Ok(true)
    }

    /// gtk_entry_event: icon-window events end here.
    fn event(&self, event: &crate::widget::WidgetEvent) -> bool {
        self.entry()
            .is_some_and(|entry| entry.icon_window_event(&event.event))
    }

    fn enter_notify_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        if let Some(entry) = self.entry() {
            entry.icon_window_crossing(&event.event, true);
        }
        event.widget.button_event_default(event)
    }

    fn leave_notify_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        if let Some(entry) = self.entry() {
            entry.icon_window_crossing(&event.event, false);
        }
        event.widget.button_event_default(event)
    }

    fn button_press_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        if let Some(entry) = self.entry() {
            entry.reset_blink_time();
        }
        let handled = event.widget.dispatch_event_controllers(
            &event.event,
            crate::event_controller::PropagationPhase::Bubble,
        );
        if !handled && !event.widget.is_destroyed() && event.event.triggers_context_menu() {
            return self.dispatch_popup(event);
        }
        handled
    }

    fn key_press_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        use crate::accelerator::{
            ACCEL_ALT, ACCEL_CONTROL, ACCEL_HYPER, ACCEL_META, ACCEL_MOD4, ACCEL_SHIFT, ACCEL_SUPER,
        };
        if let Some(entry) = self.entry() {
            entry.record(entry.reset_cursor_blink());
            let result = entry.selection_bubble_unset();
            entry.keep_interaction(result);
            if !event.event.send_event() {
                entry.set_handle_mode(crate::text_handle::TextHandleMode::None);
            }
            // The completion's key-press-event handler runs before the class handler.
            let completion = entry.get_completion();
            if let (Some(completion), Some(keyval)) = (completion, event.event.get_keyval()) {
                match completion.key_press(&entry, keyval) {
                    Ok(true) => return true,
                    Ok(false) => {}
                    Err(_) => entry.record(Err(EntryError::InvalidProperty)),
                }
            }
        }
        let handled = event.widget.key_event_default(event);
        if handled || event.widget.is_destroyed() {
            return handled;
        }
        let modifiers = event.event.get_state().unwrap_or(0)
            & (ACCEL_SHIFT
                | ACCEL_CONTROL
                | ACCEL_ALT
                | ACCEL_MOD4
                | ACCEL_SUPER
                | ACCEL_HYPER
                | ACCEL_META);
        let popup_key = match event.event.get_keyval() {
            Some(ENTRY_POPUP_MENU_KEYVAL) => modifiers == 0,
            Some(ENTRY_POPUP_F10_KEYVAL) => modifiers == ACCEL_SHIFT,
            _ => false,
        };
        if popup_key && self.dispatch_popup(event) {
            return true;
        }
        if event.widget.is_destroyed() {
            return false;
        }
        self.entry()
            .and_then(|entry| entry.search_owner())
            .is_some_and(|search| search.dispatch_binding_event(&event.event))
    }
}

#[derive(Default)]
struct EntryPopupState {
    populate_all: Cell<bool>,
    normal: Signal<EntryPopupRequest>,
    after: Signal<EntryPopupRequest>,
    active: StopStack,
    triggers: RefCell<Vec<crate::gdk_event::GdkEvent>>,
    provider: RefCell<Option<EntryPopupProvider>>,
    current: RefCell<Option<crate::popover::Popover>>,
    last_error: RefCell<Option<EntryPopupError>>,
}

impl Drop for EntryPopupState {
    fn drop(&mut self) {
        if let Some(popup) = self.current.get_mut().take() {
            if !popup.widget().is_destroyed() && popup.widget().is_visible() {
                let _ = popup.popdown();
            }
        }
    }
}

impl Entry {
    pub fn get_populate_all(&self) -> bool {
        self.inner.popup.populate_all.get()
    }

    pub fn set_populate_all(&self, populate: bool) {
        if self.write_refused() {
            return;
        }
        if self.inner.popup.populate_all.replace(populate) != populate {
            self.notify_property(EntryProperty::PopulateAll);
        }
    }

    pub fn connect_populate_popup(
        &self,
        after: bool,
        callback: impl Fn(&EntryPopupRequest) + 'static,
    ) -> HandlerId {
        if after {
            self.inner.popup.after.connect(callback)
        } else {
            self.inner.popup.normal.connect(callback)
        }
    }

    pub fn disconnect_populate_popup(&self, handler: HandlerId) -> bool {
        self.inner.popup.normal.disconnect(handler) || self.inner.popup.after.disconnect(handler)
    }

    pub fn stop_popup_emission(&self) -> bool {
        self.inner.popup.active.stop()
    }

    pub fn emit_populate_popup(
        &self,
        popup: &crate::widget_object::OwnedWidget,
    ) -> Result<(), EntryError> {
        self.emit_popup_population(popup, None)
    }

    /// Normal handlers, the class and after handlers; destroying the Entry or popup ends it.
    fn emit_popup_population(
        &self,
        popup: &crate::widget_object::OwnedWidget,
        kind: Option<EntryPopupKind>,
    ) -> Result<(), EntryError> {
        popup.widget_state().ensure_live()?;
        let state = &self.inner.popup;
        let (normal_ids, after_ids) = (state.normal.snapshot_ids(), state.after.snapshot_ids());
        let frame = state.active.enter();
        let request = EntryPopupRequest {
            entry: self.clone(),
            popup: popup.clone(),
            kind,
            trigger_event: state.triggers.borrow().last().cloned(),
            stopped: frame.stopped.clone(),
        };
        let interrupted = || {
            request.stopped.get()
                || self.widget().is_destroyed()
                || popup.widget_state().is_destroyed()
        };
        state
            .normal
            .emit_in(&request, &normal_ids, |_, ()| false, interrupted);
        if !interrupted() {
            self.class().populate_popup(self, popup);
        }
        if !interrupted() {
            state
                .after
                .emit_in(&request, &after_ids, |_, ()| false, interrupted);
        }
        Ok(())
    }

    /// The popup-menu action forwards only while a provider is installed; replacing it pops down
    /// the previous popup.
    pub fn set_popup_provider(
        &self,
        provider: Option<EntryPopupProvider>,
    ) -> Result<(), EntryPopupError> {
        drop(self.inner.popup.provider.replace(provider));
        let popup = self.inner.popup.current.take();
        if let Some(popup) = popup {
            if !popup.widget().is_destroyed() && popup.widget().is_visible() {
                popup.popdown()?;
            }
        }
        Ok(())
    }

    pub fn request_popup(&self, kind: EntryPopupKind) -> Result<(), EntryPopupError> {
        let provider = self.inner.popup.provider.borrow().clone();
        let provider = provider.ok_or(EntryPopupError::MissingProvider)?;
        let trigger = EntryPopupTrigger {
            kind,
            event: self.inner.popup.triggers.borrow().last().cloned(),
        };
        let popup = provider(self, &trigger)?;
        self.show_popup(&popup, kind)
    }

    /// Populate and present a hidden popup anchored to this Entry; a context menu must hold a Menu.
    pub fn show_popup(
        &self,
        popup: &crate::popover::Popover,
        kind: EntryPopupKind,
    ) -> Result<(), EntryPopupError> {
        self.ensure_live()?;
        let child = popup.child().ok_or(EntryPopupError::InvalidPopup)?;
        let anchored = |popup: &crate::popover::Popover| {
            popup
                .get_relative_to()
                .is_some_and(|anchor| anchor.shares_state_with(&self.widget()))
        };
        if popup.widget().is_destroyed()
            || popup.widget().is_visible()
            || child.widget_state().is_destroyed()
            || (kind == EntryPopupKind::ContextMenu
                && child.downcast_ref::<crate::menu::Menu>().is_none())
            || !anchored(popup)
        {
            return Err(EntryPopupError::InvalidPopup);
        }
        let previous = self.inner.popup.current.replace(Some(popup.clone()));
        if let Some(old) = previous {
            if !old.widget().shares_state_with(&popup.widget())
                && !old.widget().is_destroyed()
                && old.widget().is_visible()
            {
                old.popdown()?;
            }
        }
        let current = || {
            !self.widget().is_destroyed()
                && !popup.widget().is_destroyed()
                && !child.widget_state().is_destroyed()
                && anchored(popup)
        };
        if current() && (kind == EntryPopupKind::ContextMenu || self.get_populate_all()) {
            self.emit_popup_population(&child, Some(kind))?;
        }
        if current() {
            popup.popup()?;
        }
        Ok(())
    }

    pub(crate) fn current_popup(&self) -> Option<crate::popover::Popover> {
        self.inner.popup.current.borrow().clone()
    }

    pub fn take_popup_error(&self) -> Option<EntryPopupError> {
        self.inner.popup.last_error.take()
    }
}

#[derive(Clone)]
pub struct EntryClipboardServices {
    pub clipboard: crate::clipboard::Clipboard,
    pub context: crate::context::MainContext,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EntryClipboardRequestId(OwnerId);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryClipboardOperation {
    Copy,
    Cut,
    Paste,
    PastePrimary { position: usize },
}

impl From<EntryClipboardKind> for EntryClipboardOperation {
    fn from(value: EntryClipboardKind) -> Self {
        match value {
            EntryClipboardKind::Copy => Self::Copy,
            EntryClipboardKind::Cut => Self::Cut,
        }
    }
}

#[derive(Debug)]
pub enum EntryClipboardError {
    Entry(EntryError),
    Transport(crate::clipboard::ClipboardError),
}

/// Asynchronous transport outcome: ownership claimed for copy/cut, text received for pastes.
#[derive(Debug)]
pub struct EntryClipboardCompletion {
    pub request: EntryClipboardRequestId,
    pub operation: EntryClipboardOperation,
    pub result: Result<bool, EntryClipboardError>,
}

// Dropping an armed task cancels its transport; a completing task disarms itself first.
struct EntryClipboardTask {
    request: EntryClipboardRequestId,
    context: crate::context::MainContext,
    task: crate::context::TaskId,
    armed: bool,
}

impl Drop for EntryClipboardTask {
    fn drop(&mut self) {
        if self.armed {
            self.context.cancel(self.task);
        }
    }
}

#[derive(Default)]
struct EntryClipboardState {
    services: RefCell<Option<Rc<EntryClipboardServices>>>,
    primary_services: RefCell<Option<Rc<EntryClipboardServices>>>,
    primary_owner: RefCell<Option<crate::clipboard::ClipboardOwner>>,
    primary_busy: Cell<bool>,
    primary_dirty: Cell<bool>,
    // The entry's own release of PRIMARY is running; its clear callback then keeps the selection.
    primary_releasing: Cell<bool>,
    tasks: RefCell<Vec<EntryClipboardTask>>,
    completed: Signal<EntryClipboardCompletion>,
    paste: HandledSignal<()>,
    after: Signal<EntryClipboardOperation>,
    emissions: StopStack,
}

impl EntryClipboardState {
    fn cancel(&self) {
        drop(self.tasks.take());
    }
}

enum EntryClipboardTransportResult {
    Ownership(bool),
    Text(Option<String>),
}

type EntryClipboardFuture = Pin<
    Box<
        dyn Future<
            Output = Result<EntryClipboardTransportResult, crate::clipboard::ClipboardError>,
        >,
    >,
>;

impl Entry {
    pub fn stop_clipboard_action(&self) -> bool {
        self.inner.clipboard.emissions.stop()
    }

    pub fn set_clipboard_services(
        &self,
        services: Option<EntryClipboardServices>,
    ) -> Result<(), EntryError> {
        self.set_selection_services(services, false)
    }

    pub fn set_primary_selection_services(
        &self,
        services: Option<EntryClipboardServices>,
    ) -> Result<(), EntryError> {
        self.set_selection_services(services, true)
    }

    pub fn set_primary_selection_clipboard(
        &self,
        clipboard: Option<crate::clipboard::Clipboard>,
    ) -> Result<(), EntryError> {
        self.set_primary_selection_services(clipboard.map(|clipboard| EntryClipboardServices {
            context: clipboard.main_context(),
            clipboard,
        }))
    }

    /// Services must serve this Entry's display and the matching selection; rebinding cancels
    /// pending requests.
    fn set_selection_services(
        &self,
        services: Option<EntryClipboardServices>,
        primary: bool,
    ) -> Result<(), EntryError> {
        if let Some(services) = &services {
            let display = services.clipboard.get_display();
            if display.is_closed() {
                return Err(EntryError::ClipboardUnavailable);
            }
            let selection = if primary { "PRIMARY" } else { "CLIPBOARD" };
            let same_display = match self.widget().get_display() {
                Ok(current) => current == display,
                Err(crate::widget::WidgetNativeError::MissingWindow) => true,
                Err(_) => false,
            };
            if services.clipboard.get_selection().name() != selection || !same_display {
                return Err(EntryError::ClipboardDisplayMismatch);
            }
        }
        self.inner.clipboard.cancel();
        let slot = if primary {
            &self.inner.clipboard.primary_services
        } else {
            &self.inner.clipboard.services
        };
        drop(slot.replace(services.map(Rc::new)));
        Ok(())
    }

    fn primary_owner(&self) -> crate::clipboard::ClipboardOwner {
        self.inner
            .clipboard
            .primary_owner
            .borrow_mut()
            .get_or_insert_with(|| crate::clipboard::ClipboardOwner::new(self.downgrade()))
            .clone()
    }

    /// gtk_entry_update_primary_selection: a realized entry with a selection claims PRIMARY,
    /// serving the selected display text on request; otherwise it releases a claim it holds.
    fn update_primary_selection(&self) {
        if !self.widget().get_realized() {
            return;
        }
        let Some(services) = self.selection_services(true) else {
            return;
        };
        let state = &self.inner.clipboard;
        if state.primary_busy.get() {
            state.primary_dirty.set(true);
            return;
        }
        let clipboard = services.clipboard.clone();
        let owner = self.primary_owner();
        let bounds = self.editable().selection_bounds();
        let weak = self.downgrade();
        let work: Pin<Box<dyn Future<Output = ()>>> = if bounds.start != bounds.end {
            let targets = crate::selection_data::TEXT_ENCODING_TARGETS
                .iter()
                .map(|name| crate::selection_data::SelectionTarget::new(name))
                .collect::<Result<Vec<_>, _>>();
            let Ok(targets) = targets else {
                return;
            };
            let source = weak.clone();
            let get: crate::clipboard::ClipboardGet = Rc::new(move |clipboard, target, _| {
                use crate::clipboard::ClipboardError;
                let entry = source.upgrade().ok_or(ClipboardError::Closed)?;
                let display = entry.display_snapshot(true, WidgetLayoutDirection::LeftToRight);
                let start = display.selection_anchor.min(display.cursor);
                let end = display.selection_anchor.max(display.cursor);
                if start == end || display.kind == EntryDisplayKind::Placeholder {
                    return Err(ClipboardError::Unavailable);
                }
                let byte = |index| scalar_byte(&display.text, index);
                let mut data = crate::selection_data::SelectionData::new(
                    clipboard.get_selection(),
                    target.clone(),
                );
                data.set_text(&display.text[byte(start)..byte(end)])
                    .map_err(|error| ClipboardError::Codec(format!("{error:?}")))?;
                Ok(data)
            });
            let source = weak.clone();
            // Claims complete in request order, so one landing while this entry's own claim for a
            // live selection is pending was requested earlier: GTK's synchronous order keeps it.
            let clear: crate::clipboard::ClipboardClear = Rc::new(move |_| {
                let entry = source.upgrade().filter(|entry| {
                    let state = &entry.inner.clipboard;
                    let bounds = entry.editable().selection_bounds();
                    !state.primary_releasing.get()
                        && !(state.primary_busy.get() && bounds.start != bounds.end)
                });
                if let Some(entry) = entry {
                    entry.deselect_at_cursor();
                }
            });
            let claim = clipboard.set_with_owner(targets, get, Some(clear), &owner);
            let source = weak.clone();
            Box::pin(async move {
                if let (Ok(false), Some(entry)) = (claim.await, source.upgrade()) {
                    entry.deselect_at_cursor();
                }
            })
        } else {
            let request = clipboard.request_owner();
            Box::pin(async move {
                let ours = request.await.ok().flatten().is_some_and(|current| {
                    current
                        .downcast_ref::<WeakEntry>()
                        .is_some_and(|entry| entry.inner.ptr_eq(&weak.inner))
                });
                // GTK clears synchronously while nothing is selected, so primary_clear_cb collapses
                // nothing; a selection made while this release runs must survive it as well.
                let releasing = |active| {
                    if let Some(entry) = weak.upgrade() {
                        entry.inner.clipboard.primary_releasing.set(active);
                    }
                };
                if ours {
                    releasing(true);
                    let _ = clipboard.clear().await;
                    releasing(false);
                }
            })
        };
        state.primary_busy.set(true);
        let source = self.downgrade();
        services.context.spawn_local(async move {
            work.await;
            if let Some(entry) = source.upgrade() {
                let state = &entry.inner.clipboard;
                state.primary_busy.set(false);
                if state.primary_dirty.replace(false) {
                    entry.update_primary_selection();
                }
            }
        });
    }

    /// primary_clear_cb: losing PRIMARY collapses the selection onto the cursor.
    fn deselect_at_cursor(&self) {
        let cursor = self.editable().get_position();
        self.editable().select_region(cursor, Some(cursor));
    }

    fn clipboard_services(
        &self,
        operation: EntryClipboardOperation,
    ) -> Option<Rc<EntryClipboardServices>> {
        self.selection_services(matches!(
            operation,
            EntryClipboardOperation::PastePrimary { .. }
        ))
    }

    // Installed services, else gtk_widget_get_clipboard for CLIPBOARD or PRIMARY on the
    // widget's display, served on that clipboard's main context.
    fn selection_services(&self, primary: bool) -> Option<Rc<EntryClipboardServices>> {
        let slot = if primary {
            &self.inner.clipboard.primary_services
        } else {
            &self.inner.clipboard.services
        };
        if let Some(services) = slot.borrow().clone() {
            return Some(services);
        }
        let name = if primary { "PRIMARY" } else { "CLIPBOARD" };
        let selection = crate::selection_data::SelectionTarget::new(name).ok()?;
        let clipboard = self.widget().get_clipboard(selection).ok()?;
        Some(Rc::new(EntryClipboardServices {
            context: clipboard.main_context(),
            clipboard,
        }))
    }

    /// A disabled setting admits no request or position change. The caller supplies the
    /// hit-tested scalar position.
    pub fn paste_primary_at(
        &self,
        position: usize,
    ) -> Result<Option<EntryClipboardRequestId>, EntryError> {
        self.ensure_interactive()?;
        if !self.widget().setting_boolean(
            crate::settings::ENABLE_PRIMARY_PASTE_SETTING,
            crate::settings::DEFAULT_ENABLE_PRIMARY_PASTE,
        ) {
            return Ok(None);
        }
        self.ensure_editing_interactive()?;
        if !self.editable().get_editable() {
            self.error_bell();
            return Err(EntryError::Editable(EditableError::ReadOnly));
        }
        let position = position.min(self.editable().length());
        self.schedule_clipboard(EntryClipboardOperation::PastePrimary { position }, None)
            .map(Some)
    }

    /// Spawn the transport on the services' main context; completion edits and notifies only if
    /// the request was not cancelled meanwhile.
    fn schedule_clipboard(
        &self,
        operation: EntryClipboardOperation,
        text: Option<&str>,
    ) -> Result<EntryClipboardRequestId, EntryError> {
        let services = self
            .clipboard_services(operation)
            .ok_or(EntryError::ClipboardUnavailable)?;
        let future: EntryClipboardFuture = match operation {
            EntryClipboardOperation::Copy | EntryClipboardOperation::Cut => {
                let text = text.ok_or(EntryError::ClipboardUnavailable)?;
                let future = services.clipboard.set_text(text);
                Box::pin(async move { future.await.map(EntryClipboardTransportResult::Ownership) })
            }
            EntryClipboardOperation::Paste | EntryClipboardOperation::PastePrimary { .. } => {
                let future = services.clipboard.request_text();
                Box::pin(async move { future.await.map(EntryClipboardTransportResult::Text) })
            }
        };
        let request = EntryClipboardRequestId(OwnerId::new());
        let weak = self.downgrade();
        let task = services.context.spawn_local(async move {
            let result = future.await;
            let Some(entry) = weak.upgrade() else { return };
            let pending = {
                let mut tasks = entry.inner.clipboard.tasks.borrow_mut();
                let index = tasks.iter().position(|task| task.request == request);
                index.map(|index| tasks.remove(index))
            };
            let Some(mut pending) = pending else { return };
            pending.armed = false;
            drop(pending);
            if !entry.widget().is_destroyed() {
                entry.finish_clipboard(request, operation, result);
            }
        });
        self.inner
            .clipboard
            .tasks
            .borrow_mut()
            .push(EntryClipboardTask {
                request,
                context: services.context.clone(),
                task,
                armed: true,
            });
        Ok(request)
    }

    fn finish_clipboard(
        &self,
        request: EntryClipboardRequestId,
        operation: EntryClipboardOperation,
        result: Result<EntryClipboardTransportResult, crate::clipboard::ClipboardError>,
    ) {
        let result = match result {
            Err(error) => Err(EntryClipboardError::Transport(error)),
            Ok(EntryClipboardTransportResult::Ownership(claimed)) => Ok(claimed),
            Ok(EntryClipboardTransportResult::Text(text)) => {
                let pasted = match (operation, text.as_deref()) {
                    (EntryClipboardOperation::PastePrimary { position }, text) => {
                        self.receive_primary(text, position)
                    }
                    (_, Some(text)) => self.receive_paste(text),
                    (_, None) => Ok(()),
                };
                pasted
                    .map(|()| text.is_some())
                    .map_err(EntryClipboardError::Entry)
            }
        };
        self.inner
            .clipboard
            .completed
            .emit(&EntryClipboardCompletion {
                request,
                operation,
                result,
            });
    }

    /// A PRIMARY position outside the live selection collapses it before the text is pasted,
    /// even when no text arrives.
    fn receive_primary(&self, text: Option<&str>, position: usize) -> Result<(), EntryError> {
        let bounds = self.editable().get_selection_bounds().bounds;
        let (start, end) = (bounds.start.min(bounds.end), bounds.start.max(bounds.end));
        if !(start..=end).contains(&position) {
            self.editable().select_region(position, Some(position));
        }
        match text {
            Some(text) => self.receive_paste(text),
            None => Ok(()),
        }
    }

    // paste_received: an open completion popup closes and, unless the selection ends at the
    // text end, its changed handler is blocked; the edit is one notify and changed group.
    fn receive_paste(&self, text: &str) -> Result<(), EntryError> {
        let text = text.split('\0').next().unwrap_or("");
        let text = first_line(text, self.truncate_multiline());
        let editable = self.editable();
        let snapshot = editable.snapshot();
        let at_end = snapshot.character_count == snapshot.cursor.max(snapshot.selection_anchor);
        let mut _blocked = None;
        if let Some(completion) = self.get_completion() {
            if completion.popup_control().is_some() {
                completion.dismiss_popup();
            }
            if let (false, Some(handler)) = (at_end, self.inner.completion_handler.get()) {
                _blocked = editable.block_text_changed(handler);
            }
        }
        // end_change thaws notifications before the grouped changed emission.
        let _batch = editable.freeze_text_changed();
        let _freeze = self.widget().freeze_notify();
        let selection = editable.get_selection_bounds();
        if selection.selected {
            editable.delete_text(selection.bounds.start, Some(selection.bounds.end))?;
        }
        let position = editable.insert_text(editable.get_position(), text)?;
        editable.set_position(Some(position));
        Ok(())
    }

    pub fn copy_clipboard(&self) -> Result<(), EntryError> {
        self.clipboard_action(EntryClipboardKind::Copy)
    }

    pub fn cut_clipboard(&self) -> Result<(), EntryError> {
        self.clipboard_action(EntryClipboardKind::Cut)
    }

    fn clipboard_request(&self, kind: EntryClipboardKind) -> EntryClipboardRequest {
        EntryClipboardRequest {
            kind,
            display: self.display_snapshot(true, WidgetLayoutDirection::LeftToRight),
            editable: self.inner.editable.get_editable(),
        }
    }

    /// Handled action hooks precede the run-last class and default; after handlers run unless
    /// the action was handled or stopped.
    fn clipboard_action(&self, kind: EntryClipboardKind) -> Result<(), EntryError> {
        let request = self.clipboard_request(kind);
        let signal = match kind {
            EntryClipboardKind::Copy => &self.inner.copy_clipboard,
            EntryClipboardKind::Cut => &self.inner.cut_clipboard,
        };
        let (ids, after_ids) = (
            signal.snapshot_ids(),
            self.inner.clipboard.after.snapshot_ids(),
        );
        let frame = self.inner.clipboard.emissions.enter();
        let current = || !frame.stopped.get() && !self.widget().is_destroyed();
        emit_handled_in(signal, &request, &ids, &frame.stopped);
        if !current() {
            return Ok(());
        }
        let class = self.class();
        let handled = match kind {
            EntryClipboardKind::Copy => class.copy_clipboard(self, &request),
            EntryClipboardKind::Cut => class.cut_clipboard(self, &request),
        };
        let result = if handled || !current() {
            Ok(())
        } else {
            self.clipboard_default(kind)
        };
        if current() {
            self.inner.clipboard.after.emit_in(
                &EntryClipboardOperation::from(kind),
                &after_ids,
                |_, ()| false,
                || !current(),
            );
        }
        result
    }

    /// Cut schedules the copy transport before its local deletion; a missing transport is kept as
    /// a runtime error without blocking the deletion.
    fn clipboard_default(&self, kind: EntryClipboardKind) -> Result<(), EntryError> {
        let request = self.clipboard_request(kind);
        let display = &request.display;
        let selected = display.selection_anchor != display.cursor;
        if let Some(text) = display.selected_text() {
            let scheduled = self.schedule_clipboard(kind.into(), Some(&text));
            self.record(scheduled.map(drop));
        }
        let obscured = !display.presentation.text_visible || display.kind != EntryDisplayKind::Text;
        match kind {
            EntryClipboardKind::Copy => {
                if selected && obscured {
                    self.error_bell();
                }
            }
            EntryClipboardKind::Cut if !display.presentation.text_visible => self.error_bell(),
            EntryClipboardKind::Cut if !request.editable => {
                self.error_bell();
                return Err(EntryError::Editable(EditableError::ReadOnly));
            }
            EntryClipboardKind::Cut if selected => {
                let start = display.selection_anchor.min(display.cursor);
                let end = display.selection_anchor.max(display.cursor);
                self.inner.editable.delete_text(start, Some(end))?;
            }
            EntryClipboardKind::Cut => {}
        }
        Ok(())
    }

    pub fn paste_clipboard(&self) -> Result<(), EntryError> {
        let state = &self.inner.clipboard;
        let (ids, after_ids) = (state.paste.snapshot_ids(), state.after.snapshot_ids());
        let frame = state.emissions.enter();
        let current = || !frame.stopped.get() && !self.widget().is_destroyed();
        emit_handled_in(&state.paste, &(), &ids, &frame.stopped);
        if !current() {
            return Ok(());
        }
        let mut result = Ok(());
        if !self.class().paste_clipboard(self) && current() {
            result = if self.editable().get_editable() {
                self.schedule_clipboard(EntryClipboardOperation::Paste, None)
                    .map(drop)
            } else {
                self.error_bell();
                Err(EntryError::Editable(EditableError::ReadOnly))
            };
        }
        if current() {
            state.after.emit_in(
                &EntryClipboardOperation::Paste,
                &after_ids,
                |_, ()| false,
                || !current(),
            );
        }
        result
    }

    pub fn connect_paste_clipboard(&self, callback: impl Fn() -> bool + 'static) -> HandlerId {
        self.inner.clipboard.paste.connect(move |_| callback())
    }

    pub fn disconnect_paste_clipboard(&self, id: HandlerId) -> bool {
        self.inner.clipboard.paste.disconnect(id)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryIconPosition {
    Primary,
    Secondary,
}

impl EntryIconPosition {
    const ALL: [Self; ENTRY_ICON_COUNT] = [Self::Primary, Self::Secondary];

    fn index(self) -> usize {
        self as usize
    }

    fn prefix(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Secondary => "secondary",
        }
    }
}

#[derive(Clone)]
struct EntryIcon {
    created: bool,
    image: crate::image::Image,
    sensitive: bool,
    activatable: bool,
    tooltip_markup: Option<String>,
    tooltip_literal: Option<String>,
    drag_source: Option<EntryIconDragSource>,
}

impl Default for EntryIcon {
    fn default() -> Self {
        Self {
            created: false,
            image: crate::image::Image::new(),
            sensitive: true,
            activatable: true,
            tooltip_markup: None,
            tooltip_literal: None,
            drag_source: None,
        }
    }
}

#[derive(Default)]
// pressed and drag_press serve the explicit dispatch API; window_press and prelight are each
// icon window's EntryIconInfo pressed/start/device and prelight state.
struct EntryIcons {
    slots: [EntryIcon; ENTRY_ICON_COUNT],
    pressed: Option<EntryIconPosition>,
    drag_press: Option<EntryIconDragPress>,
    dragging: Option<EntryIconPosition>,
    window_press: [Option<EntryIconDragPress>; ENTRY_ICON_COUNT],
    prelight: [bool; ENTRY_ICON_COUNT],
}

#[derive(Clone)]
struct EntryIconDragSource {
    targets: Option<crate::selection_data::SharedTargetList>,
    actions: crate::gdk_drag::GdkDragActions,
}

#[derive(Clone)]
struct EntryIconDragPress {
    position: EntryIconPosition,
    start: [i32; 2],
    device: Option<crate::gdk_device::WeakGdkDevice>,
}

struct EntryIconDragRequestInner {
    owner: WeakEntry,
    position: EntryIconPosition,
    request: crate::widget::WidgetDragRequest,
}

// A threshold-qualified drag request; beginning it marks the icon as the current drag source
// until drag end or a failed start.
#[derive(Clone)]
pub struct EntryIconDragRequest(Rc<EntryIconDragRequestInner>);

impl EntryIconDragRequest {
    pub fn position(&self) -> EntryIconPosition {
        self.0.position
    }

    pub fn targets(&self) -> &[crate::selection_data::SelectionTargetEntry] {
        self.0.request.targets()
    }

    pub fn actions(&self) -> crate::gdk_drag::GdkDragActions {
        self.0.request.actions()
    }

    pub fn event(&self) -> &crate::gdk_event::GdkEvent {
        self.0.request.event()
    }

    pub async fn begin(
        &self,
        offers: Vec<crate::gdk_drag::GdkDragOffer>,
        icon: Option<&crate::gdk_window::GdkWindow>,
    ) -> Result<crate::widget::WidgetDragContext, crate::widget::WidgetDragError> {
        self.begin_source(Some(offers), icon).await
    }

    pub async fn begin_with_callbacks(
        &self,
        icon: Option<&crate::gdk_window::GdkWindow>,
    ) -> Result<crate::widget::WidgetDragContext, crate::widget::WidgetDragError> {
        self.begin_source(None, icon).await
    }

    async fn begin_source(
        &self,
        offers: Option<Vec<crate::gdk_drag::GdkDragOffer>>,
        icon: Option<&crate::gdk_window::GdkWindow>,
    ) -> Result<crate::widget::WidgetDragContext, crate::widget::WidgetDragError> {
        let owner = self
            .0
            .owner
            .upgrade()
            .ok_or(crate::widget::WidgetDragError::StaleRequest)?;
        owner
            .widget()
            .ensure_live()
            .map_err(crate::widget::WidgetDragError::Widget)?;
        owner.inner.icons.borrow_mut().dragging = Some(self.0.position);
        drop(owner);
        let result = match offers {
            Some(offers) => self.0.request.begin(offers, icon).await,
            None => self.0.request.begin_with_callbacks(icon).await,
        };
        if let (Err(_), Some(owner)) = (&result, self.0.owner.upgrade()) {
            let mut icons = owner.inner.icons.borrow_mut();
            if icons.dragging == Some(self.0.position) {
                icons.dragging = None;
            }
        }
        result
    }
}

#[derive(Clone, Debug)]
pub struct EntryIconChange {
    pub position: EntryIconPosition,
    pub property: &'static str,
}

#[derive(Clone)]
pub struct EntryIconEvent {
    pub position: EntryIconPosition,
    pub pressed: bool,
    pub event: crate::gdk_event::GdkEvent,
}

#[derive(Debug)]
pub enum EntryIconError {
    Entry(EntryError),
    Image(crate::image::ImageError),
    InvalidTooltip,
    InvalidEvent,
    Drag(Box<crate::widget::WidgetDragError>),
}

impl fmt::Display for EntryIconError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "entry icon: {self:?}")
    }
}

impl std::error::Error for EntryIconError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Entry(error) => Some(error),
            Self::Image(error) => Some(error),
            Self::Drag(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl From<EntryError> for EntryIconError {
    fn from(value: EntryError) -> Self {
        Self::Entry(value)
    }
}

impl From<crate::image::ImageError> for EntryIconError {
    fn from(value: crate::image::ImageError) -> Self {
        Self::Image(value)
    }
}

impl From<WidgetError> for EntryIconError {
    fn from(value: WidgetError) -> Self {
        Self::Entry(EntryError::Widget(value))
    }
}

const ENTRY_ICON_PROPERTIES: [&str; 9] = [
    "activatable",
    "sensitive",
    "name",
    "stock",
    "pixbuf",
    "gicon",
    "storage-type",
    "tooltip-text",
    "tooltip-markup",
];

const ENTRY_ICON_NOTIFY_DETAILS: [&str; 2 * ENTRY_ICON_PROPERTIES.len()] = [
    "primary-icon-activatable",
    "primary-icon-sensitive",
    "primary-icon-name",
    "primary-icon-stock",
    "primary-icon-pixbuf",
    "primary-icon-gicon",
    "primary-icon-storage-type",
    "primary-icon-tooltip-text",
    "primary-icon-tooltip-markup",
    "secondary-icon-activatable",
    "secondary-icon-sensitive",
    "secondary-icon-name",
    "secondary-icon-stock",
    "secondary-icon-pixbuf",
    "secondary-icon-gicon",
    "secondary-icon-storage-type",
    "secondary-icon-tooltip-text",
    "secondary-icon-tooltip-markup",
];

#[derive(Clone)]
pub enum EntryIconPropertyValue {
    Bool(bool),
    Text(Option<String>),
    Pixbuf(Option<std::sync::Arc<crate::image::ImagePixels>>),
    Gicon(Option<std::sync::Arc<crate::image::ImageGicon>>),
    Storage(crate::image::ImageStorageType),
}

/// The icon property that names a storage type; empty storage has none.
fn icon_storage_property(storage: crate::image::ImageStorageType) -> Option<&'static str> {
    use crate::image::ImageStorageType as Storage;
    match storage {
        Storage::Empty => None,
        Storage::IconName => Some("name"),
        Storage::Stock => Some("stock"),
        Storage::Gicon => Some("gicon"),
        _ => Some("pixbuf"),
    }
}

/// Split "primary-icon-name" into its position and static property name.
fn icon_property_name(name: &str) -> Option<(EntryIconPosition, &'static str)> {
    let (position, property) = EntryIconPosition::ALL.into_iter().find_map(|position| {
        name.strip_prefix(position.prefix())?
            .strip_prefix("-icon-")
            .map(|property| (position, property))
    })?;
    let property = ENTRY_ICON_PROPERTIES
        .into_iter()
        .find(|known| *known == property)?;
    Some((position, property))
}

impl Entry {
    // Target ownership is shared and nullable; running drags keep their source icon.
    pub fn set_icon_drag_source(
        &self,
        position: EntryIconPosition,
        targets: Option<&crate::selection_data::SharedTargetList>,
        actions: crate::gdk_drag::GdkDragActions,
    ) {
        if self.write_refused() {
            return;
        }
        self.ensure_icon_slot(position);
        let source = EntryIconDragSource {
            targets: targets.cloned(),
            actions,
        };
        let previous = self.inner.icons.borrow_mut().slots[position.index()]
            .drag_source
            .replace(source);
        drop(previous);
    }

    pub fn get_current_icon_drag_source(&self) -> Option<EntryIconPosition> {
        self.inner.icons.borrow().dragging
    }

    // construct_icon_info: the first icon property creates the slot, and its input window
    // when the Entry is realized.
    fn ensure_icon_slot(&self, position: EntryIconPosition) {
        {
            let mut icons = self.inner.icons.borrow_mut();
            let slot = &mut icons.slots[position.index()];
            if slot.created {
                return;
            }
            slot.created = true;
        }
        let allocation = &self.inner.allocation;
        if let Some(mut boxes) = allocation.icons.get() {
            boxes[position.index()] = Some(unallocated_rectangle());
            allocation.icons.set(Some(boxes));
        }
        self.record(self.sync_icon_window(position));
    }

    fn icon_image(&self, position: EntryIconPosition) -> crate::image::Image {
        self.inner.icons.borrow().slots[position.index()]
            .image
            .clone()
    }

    // Like gtk_entry_clear_icon followed by the setter: within one notify freeze, the old storage
    // property, then the new one, each with storage-type; a visible Entry queues a resize.
    fn replace_icon(&self, position: EntryIconPosition, image: crate::image::Image) {
        if self.write_refused() {
            return;
        }
        self.ensure_icon_slot(position);
        let _freeze = self.widget().freeze_notify();
        let added = icon_storage_property(image.storage_type());
        let previous = {
            let mut icons = self.inner.icons.borrow_mut();
            icons.pressed = None;
            icons.drag_press = None;
            std::mem::replace(&mut icons.slots[position.index()].image, image)
        };
        let removed = icon_storage_property(previous.storage_type());
        drop(previous);
        for property in [removed, added].into_iter().flatten() {
            self.emit_icon_change(position, property);
            self.emit_icon_change(position, "storage-type");
        }
        self.record(self.sync_icon_window(position));
        if self.widget().is_visible() {
            self.record(self.widget().queue_resize().map_err(EntryError::from));
        }
    }

    /// A fresh menu-sized Image configured by the setter before it replaces the slot; without an
    /// explicit provider it resolves through the Entry's icon provider.
    fn replace_icon_with(
        &self,
        position: EntryIconPosition,
        provider: Option<Rc<dyn crate::image::ImageIconProvider>>,
        configure: impl FnOnce(&crate::image::Image) -> Result<(), crate::image::ImageError>,
    ) -> Result<(), EntryIconError> {
        self.ensure_writable()?;
        let image = crate::image::Image::new();
        image.set_icon_provider(provider.or_else(|| self.icon_provider()))?;
        configure(&image)?;
        self.replace_icon(position, image);
        Ok(())
    }

    pub fn set_icon_from_pixbuf(
        &self,
        position: EntryIconPosition,
        pixels: Option<std::sync::Arc<crate::image::ImagePixels>>,
    ) {
        self.replace_icon(position, crate::image::Image::new_from_pixbuf(pixels));
    }

    pub fn set_icon_from_icon_name(
        &self,
        position: EntryIconPosition,
        name: Option<&str>,
        provider: Option<Rc<dyn crate::image::ImageIconProvider>>,
    ) -> Result<(), EntryIconError> {
        self.replace_icon_with(position, provider, |image| {
            image.set_from_icon_name(name, crate::icon_set::IconSize::MENU)?;
            Ok(())
        })
    }

    pub fn set_icon_from_gicon(
        &self,
        position: EntryIconPosition,
        icon: Option<std::sync::Arc<crate::image::ImageGicon>>,
        provider: Option<Rc<dyn crate::image::ImageIconProvider>>,
    ) -> Result<(), EntryIconError> {
        self.replace_icon_with(position, provider, |image| {
            image.set_from_gicon(icon, crate::icon_set::IconSize::MENU)?;
            Ok(())
        })
    }

    pub fn set_icon_from_stock(
        &self,
        position: EntryIconPosition,
        stock: Option<&str>,
        provider: Option<Rc<dyn crate::image::ImageIconProvider>>,
    ) -> Result<(), EntryIconError> {
        self.replace_icon_with(position, provider, |image| {
            image.set_from_stock(stock, crate::icon_set::IconSize::MENU)?;
            Ok(())
        })
    }

    pub fn get_icon_storage_type(
        &self,
        position: EntryIconPosition,
    ) -> crate::image::ImageStorageType {
        self.icon_image(position).storage_type()
    }

    pub fn get_icon_pixbuf(
        &self,
        position: EntryIconPosition,
    ) -> Option<std::sync::Arc<crate::image::ImagePixels>> {
        self.icon_image(position).pixels()
    }

    pub fn get_icon_name(&self, position: EntryIconPosition) -> Option<std::sync::Arc<str>> {
        self.icon_image(position).get_icon_name().0
    }

    pub fn get_icon_gicon(
        &self,
        position: EntryIconPosition,
    ) -> Option<std::sync::Arc<crate::image::ImageGicon>> {
        self.icon_image(position).get_gicon().0
    }

    pub fn get_icon_stock(&self, position: EntryIconPosition) -> Option<std::sync::Arc<str>> {
        self.icon_image(position).get_stock().0
    }

    pub fn get_icon_activatable(&self, position: EntryIconPosition) -> bool {
        self.inner.icons.borrow().slots[position.index()].activatable
    }

    pub fn get_icon_sensitive(&self, position: EntryIconPosition) -> bool {
        self.inner.icons.borrow().slots[position.index()].sensitive
    }

    pub fn set_icon_sensitive(&self, position: EntryIconPosition, value: bool) {
        self.icon_flag(position, "sensitive", value, |slot| &mut slot.sensitive);
    }

    pub fn set_icon_activatable(&self, position: EntryIconPosition, value: bool) {
        self.icon_flag(position, "activatable", value, |slot| &mut slot.activatable);
    }

    fn icon_flag(
        &self,
        position: EntryIconPosition,
        property: &'static str,
        value: bool,
        flag: impl FnOnce(&mut EntryIcon) -> &mut bool,
    ) {
        if self.write_refused() {
            return;
        }
        self.ensure_icon_slot(position);
        {
            let mut icons = self.inner.icons.borrow_mut();
            if std::mem::replace(flag(&mut icons.slots[position.index()]), value) == value {
                return;
            }
            icons.pressed = None;
            icons.drag_press = None;
            if property == "sensitive" {
                icons.window_press[position.index()] = None;
                icons.prelight[position.index()] = false;
            }
        }
        if property == "sensitive" {
            self.record(self.widget().queue_draw().map_err(EntryError::from));
        }
        if self.widget().get_realized() {
            let updated = self.update_cursors();
            self.record(
                updated.map_err(|error| self.interaction_failure(EntryError::IconWindow, error)),
            );
        }
        self.emit_icon_change(position, property);
    }

    // Icon content is owned as markup (invalid markup from the setter included); literal input is
    // escaped once and empty clears. Only the requested property emits, even if equal.
    pub fn set_icon_tooltip_text(
        &self,
        position: EntryIconPosition,
        text: Option<&str>,
    ) -> Result<(), EntryIconError> {
        self.set_icon_tooltip(position, text, false)
    }

    pub fn set_icon_tooltip_markup(
        &self,
        position: EntryIconPosition,
        markup: Option<&str>,
    ) -> Result<(), EntryIconError> {
        self.set_icon_tooltip(position, markup, true)
    }

    fn set_icon_tooltip(
        &self,
        position: EntryIconPosition,
        value: Option<&str>,
        marked_up: bool,
    ) -> Result<(), EntryIconError> {
        self.ensure_writable()?;
        if value.is_some_and(|value| value.contains('\0')) {
            return Err(EntryIconError::InvalidTooltip);
        }
        self.ensure_icon_slot(position);
        let value = value.filter(|value| !value.is_empty());
        let markup = value.map(|value| {
            if marked_up {
                value.to_owned()
            } else {
                crate::text_markup::escape_text(value)
            }
        });
        let literal = value
            .filter(|_| !marked_up)
            .map(|value| value.replace("\r\n", "\n").replace('\r', "\n"));
        let enabled = {
            let mut icons = self.inner.icons.borrow_mut();
            let slot = &mut icons.slots[position.index()];
            slot.tooltip_markup = markup;
            slot.tooltip_literal = literal;
            icons.slots.iter().any(|icon| icon.tooltip_markup.is_some())
        };
        self.widget()
            .set_has_tooltip(enabled || self.widget().get_tooltip_text().is_some())?;
        let property = if marked_up {
            "tooltip-markup"
        } else {
            "tooltip-text"
        };
        self.emit_icon_change(position, property);
        Ok(())
    }

    pub fn get_icon_tooltip_text(&self, position: EntryIconPosition) -> Option<String> {
        let icons = self.inner.icons.borrow();
        let icon = &icons.slots[position.index()];
        icon.tooltip_literal.clone().or_else(|| {
            let markup = icon.tooltip_markup.as_deref()?;
            crate::text_markup::TextMarkup::parse_for_text(markup)
                .ok()
                .map(crate::text_markup::TextMarkup::into_text)
        })
    }

    pub fn get_icon_tooltip_markup(&self, position: EntryIconPosition) -> Option<String> {
        self.inner.icons.borrow().slots[position.index()]
            .tooltip_markup
            .clone()
    }

    fn present_icon_tooltip(
        &self,
        position: EntryIconPosition,
        tooltip: &crate::tooltip::Tooltip,
    ) -> Result<bool, crate::tooltip::TooltipError> {
        match self.get_icon_tooltip_markup(position) {
            Some(markup) => tooltip.set_markup(Some(&markup)).map(|_| true),
            None => Ok(false),
        }
    }

    /// Press or release over an allocated icon: a sensitive activatable icon emits icon events
    /// and its class hook; button 1 over a sensitive icon arms a possible drag.
    pub fn dispatch_icon_button(
        &self,
        event: &crate::gdk_event::GdkEvent,
        x: i32,
        y: i32,
        pressed: bool,
    ) -> Result<bool, EntryIconError> {
        self.ensure_interactive()?;
        let expected = if pressed {
            crate::gdk_event::GdkEventType::ButtonPress
        } else {
            crate::gdk_event::GdkEventType::ButtonRelease
        };
        if event.get_event_type() != expected {
            return Err(EntryIconError::InvalidEvent);
        }
        let hit = self.get_icon_at_pos(x, y)?;
        let position = {
            let mut icons = self.inner.icons.borrow_mut();
            if pressed {
                let sensitive = hit.filter(|hit| icons.slots[hit.index()].sensitive);
                let activatable = sensitive.filter(|hit| icons.slots[hit.index()].activatable);
                icons.drag_press = sensitive
                    .filter(|_| event.get_button() == Some(ENTRY_ICON_DRAG_BUTTON))
                    .map(|position| EntryIconDragPress {
                        position,
                        start: [x, y],
                        device: event.get_device().map(|device| device.downgrade()),
                    });
                icons.pressed = activatable;
                activatable
            } else {
                icons.drag_press = None;
                icons.pressed.take()
            }
        };
        let Some(position) = position else {
            return Ok(false);
        };
        self.emit_icon_event(position, pressed, event);
        Ok(true)
    }

    // icon-press or icon-release: connected handlers, then the class hook of a live Entry.
    fn emit_icon_event(
        &self,
        position: EntryIconPosition,
        pressed: bool,
        event: &crate::gdk_event::GdkEvent,
    ) {
        let event = EntryIconEvent {
            position,
            pressed,
            event: event.clone(),
        };
        self.inner.icon_input.emit(&event);
        if !self.widget().is_destroyed() {
            let class = self.class();
            if pressed {
                class.icon_press(self, &event);
            } else {
                class.icon_release(self, &event);
            }
        }
    }

    /// Button-1 motion past the drag threshold from an armed icon press creates a drag request
    /// for observers; the caller begins it.
    pub fn dispatch_icon_drag_motion(
        &self,
        event: &crate::gdk_event::GdkEvent,
        x: i32,
        y: i32,
    ) -> Result<Option<EntryIconDragRequest>, EntryIconError> {
        self.ensure_interactive()?;
        if event.get_event_type() != crate::gdk_event::GdkEventType::MotionNotify {
            return Err(EntryIconError::InvalidEvent);
        }
        let Some(press) = self.inner.icons.borrow().drag_press.clone() else {
            return Ok(None);
        };
        let device = press.device.as_ref().and_then(|device| device.upgrade());
        if device.is_none()
            || device != event.get_device()
            || event.get_state().unwrap_or(0) & crate::gdk_event::GDK_BUTTON1_MASK == 0
        {
            self.inner.icons.borrow_mut().drag_press = None;
            return Ok(None);
        }
        let [start_x, start_y] = press.start;
        if !self.widget().drag_check_threshold(start_x, start_y, x, y)? {
            return Ok(None);
        }
        let Some(request) = self.icon_drag_request(event, press.position, press.start)? else {
            return Ok(None);
        };
        self.inner.icons.borrow_mut().drag_press = None;
        self.inner.icon_drag_requested.emit(&request);
        Ok(Some(request))
    }

    // A custom drag request for the icon's drag source from the press point, admitted while the
    // Entry lives and the icon keeps a source; None without targets.
    fn icon_drag_request(
        &self,
        event: &crate::gdk_event::GdkEvent,
        position: EntryIconPosition,
        start: [i32; 2],
    ) -> Result<Option<EntryIconDragRequest>, EntryIconError> {
        let [start_x, start_y] = start;
        let source = self.inner.icons.borrow().slots[position.index()]
            .drag_source
            .clone();
        let Some(EntryIconDragSource {
            targets: Some(targets),
            actions,
        }) = source
        else {
            return Ok(None);
        };
        let drag_error = |error| EntryIconError::Drag(Box::new(error));
        let targets = targets.to_table();
        let owner = self.downgrade();
        let admission = Rc::new(move || {
            owner.upgrade().is_some_and(|entry| {
                !entry.widget().is_destroyed()
                    && entry.inner.icons.borrow().slots[position.index()]
                        .drag_source
                        .is_some()
            })
        });
        let request = self
            .widget()
            .custom_drag_request(
                event,
                ENTRY_ICON_DRAG_BUTTON,
                crate::gdk_event::GdkEventPoint {
                    x: f64::from(start_x),
                    y: f64::from(start_y),
                },
                targets,
                actions,
                admission,
            )
            .map_err(drag_error)?;
        Ok(Some(EntryIconDragRequest(Rc::new(
            EntryIconDragRequestInner {
                owner: self.downgrade(),
                position,
                request,
            },
        ))))
    }

    fn emit_icon_change(&self, position: EntryIconPosition, property: &str) {
        self.ensure_icon_slot(position);
        let index = ENTRY_ICON_PROPERTIES
            .iter()
            .position(|known| *known == property)
            .expect("known Entry icon property");
        let name =
            ENTRY_ICON_NOTIFY_DETAILS[position.index() * ENTRY_ICON_PROPERTIES.len() + index];
        self.widget().notify_property(name);
    }

    /// Icon observers share the base notification queue, including frozen notifications.
    pub fn connect_icon_changed(&self, callback: impl Fn(&EntryIconChange) + 'static) -> HandlerId {
        self.widget()
            .connect_notify_details(&ENTRY_ICON_NOTIFY_DETAILS, move |event| {
                if let Some((position, property)) = icon_property_name(event.name) {
                    callback(&EntryIconChange { position, property });
                }
            })
    }

    pub fn connect_icon_button(&self, callback: impl Fn(&EntryIconEvent) + 'static) -> HandlerId {
        self.inner.icon_input.connect(callback)
    }

    pub fn disconnect_icon_handler(&self, id: HandlerId) -> bool {
        self.widget().disconnect_notify(id) || self.inner.icon_input.disconnect(id)
    }

    pub fn icon_property(&self, name: &str) -> Option<EntryIconPropertyValue> {
        use EntryIconPropertyValue as V;
        let (position, property) = icon_property_name(name)?;
        Some(match property {
            "activatable" => V::Bool(self.get_icon_activatable(position)),
            "sensitive" => V::Bool(self.get_icon_sensitive(position)),
            "name" => V::Text(self.get_icon_name(position).map(|name| name.to_string())),
            "stock" => V::Text(self.get_icon_stock(position).map(|name| name.to_string())),
            "pixbuf" => V::Pixbuf(self.get_icon_pixbuf(position)),
            "gicon" => V::Gicon(self.get_icon_gicon(position)),
            "storage-type" => V::Storage(self.get_icon_storage_type(position)),
            "tooltip-text" => V::Text(self.get_icon_tooltip_text(position)),
            _ => V::Text(self.get_icon_tooltip_markup(position)),
        })
    }

    pub fn set_icon_property(
        &self,
        name: &str,
        value: EntryIconPropertyValue,
        provider: Option<Rc<dyn crate::image::ImageIconProvider>>,
    ) -> Result<(), EntryIconError> {
        use EntryIconPropertyValue as V;
        let (position, property) = icon_property_name(name).ok_or(EntryError::InvalidProperty)?;
        self.ensure_writable()?;

        // One notify freeze per write, as g_object_set_property holds.
        let _freeze = self.widget().freeze_notify();
        match (property, value) {
            ("activatable", V::Bool(value)) => self.set_icon_activatable(position, value),
            ("sensitive", V::Bool(value)) => self.set_icon_sensitive(position, value),
            ("name", V::Text(value)) => {
                self.set_icon_from_icon_name(position, value.as_deref(), provider)?
            }
            ("stock", V::Text(value)) => {
                self.set_icon_from_stock(position, value.as_deref(), provider)?
            }
            ("pixbuf", V::Pixbuf(value)) => self.set_icon_from_pixbuf(position, value),
            ("gicon", V::Gicon(value)) => self.set_icon_from_gicon(position, value, provider)?,
            ("tooltip-text", V::Text(value)) => {
                self.set_icon_tooltip_text(position, value.as_deref())?
            }
            ("tooltip-markup", V::Text(value)) => {
                self.set_icon_tooltip_markup(position, value.as_deref())?
            }
            _ => return Err(EntryError::InvalidProperty.into()),
        }
        Ok(())
    }
}

const ENTRY_EMOJI_ICON_NAME: &str = "face-smile-symbolic";
const ENTRY_EMOJI_TOOLTIP: &str = "Insert Emoji";

#[derive(Default)]
struct EntryEmojiState {
    show_icon: bool,
    icon_handler: Option<HandlerId>,
    chooser: Option<EntryEmojiChooser>,
    completion: Option<crate::emoji_completion::EmojiCompletion>,
}

/// The chooser that the insert-emoji default presents. GTK3 creates a private popover relative
/// to the Entry; here root identifies that chooser for the ancestor check and present pops it up.
#[derive(Clone)]
pub struct EntryEmojiChooser {
    pub root: WidgetState,
    pub present: Rc<dyn Fn(&EntryEmojiRequest) -> Result<(), EntryError>>,
}

/// One chooser presentation: the secondary icon area is the pointing rectangle while the emoji
/// icon is shown; pick inserts the chosen emoji as the chooser's emoji-picked handler does.
pub struct EntryEmojiRequest {
    pub entry: WeakEntry,
    pub pointing_to: Option<GdkRectangle>,
}

impl EntryEmojiRequest {
    pub fn pick(&self, text: &str) -> Result<(), EntryError> {
        self.entry
            .upgrade()
            .ok_or(EntryError::Widget(WidgetError::Destroyed))?
            .insert_picked_emoji(text)
    }
}

fn entry_icon_failure(error: EntryIconError) -> EntryError {
    match error {
        EntryIconError::Entry(error) => error,
        _ => EntryError::IconContent,
    }
}

impl Entry {
    pub fn set_emoji_chooser(&self, chooser: Option<EntryEmojiChooser>) {
        let previous = std::mem::replace(&mut self.inner.emoji.borrow_mut().chooser, chooser);
        drop(previous);
    }

    pub fn emoji_chooser(&self) -> Option<EntryEmojiChooser> {
        self.inner.emoji.borrow().chooser.clone()
    }

    /// Default named-icon provider for icon setters given none, such as the emoji icon.
    pub fn set_icon_provider(&self, provider: Option<Rc<dyn crate::image::ImageIconProvider>>) {
        drop(self.inner.icon_provider.replace(provider));
    }

    pub fn icon_provider(&self) -> Option<Rc<dyn crate::image::ImageIconProvider>> {
        self.inner.icon_provider.borrow().clone()
    }

    pub fn show_emoji_icon(&self) -> bool {
        self.inner.emoji.borrow().show_icon
    }

    pub fn get_enable_emoji_completion(&self) -> bool {
        self.inner.emoji.borrow().completion.is_some()
    }

    /// The completion popover attached while enable-emoji-completion is set.
    pub fn emoji_completion(&self) -> Option<crate::emoji_completion::EmojiCompletion> {
        self.inner.emoji.borrow().completion.clone()
    }

    /// Enabling attaches a new emoji completion popover and disabling drops it; a change
    /// notifies enable-emoji-completion.
    pub fn set_enable_emoji_completion(&self, enable: bool) -> Result<(), EntryError> {
        self.ensure_writable()?;
        if self.get_enable_emoji_completion() == enable {
            return Ok(());
        }
        let completion = if enable {
            Some(
                crate::emoji_completion::EmojiCompletion::new(self)
                    .map_err(|_| EntryError::EmojiCompletion)?,
            )
        } else {
            None
        };
        let previous = std::mem::replace(&mut self.inner.emoji.borrow_mut().completion, completion);
        drop(previous);
        self.notify_property(EntryProperty::EnableEmojiCompletion);
        Ok(())
    }

    /// Showing installs the activatable face-smile secondary icon with its tooltip and an
    /// icon-press handler that presents the chooser; hiding clears that icon and handler.
    pub fn set_show_emoji_icon(&self, show: bool) -> Result<(), EntryError> {
        self.ensure_writable()?;
        if self.show_emoji_icon() == show {
            return Ok(());
        }
        self.inner.emoji.borrow_mut().show_icon = show;
        let position = EntryIconPosition::Secondary;
        let _freeze = self.widget().freeze_notify();
        if show {
            self.set_icon_from_icon_name(position, Some(ENTRY_EMOJI_ICON_NAME), None)
                .map_err(entry_icon_failure)?;
            self.set_icon_sensitive(position, true);
            self.set_icon_activatable(position, true);
            self.set_icon_tooltip_text(position, Some(ENTRY_EMOJI_TOOLTIP))
                .map_err(entry_icon_failure)?;
            let weak = self.downgrade();
            let handler = self.inner.icon_input.connect(move |event| {
                let Some(entry) = weak.upgrade() else { return };
                if event.pressed && event.position == EntryIconPosition::Secondary {
                    entry.record(entry.insert_emoji_default());
                }
            });
            self.inner.emoji.borrow_mut().icon_handler = Some(handler);
        } else {
            let handler = self.inner.emoji.borrow_mut().icon_handler.take();
            if let Some(handler) = handler {
                self.inner.icon_input.disconnect(handler);
            }
            self.set_icon_from_icon_name(position, None, None)
                .map_err(entry_icon_failure)?;
            self.set_icon_sensitive(position, true);
            self.set_icon_activatable(position, true);
            self.set_icon_tooltip_text(position, None)
                .map_err(entry_icon_failure)?;
        }
        self.notify_property(EntryProperty::ShowEmojiIcon);
        Ok(self.widget().queue_resize()?)
    }

    /// Run-last insert-emoji action; a handled callback or class hook replaces the default.
    pub fn insert_emoji(&self) -> Result<(), EntryError> {
        self.ensure_writable()?;
        if self.inner.insert_emoji.emit_handled(&()).is_some() || self.class().insert_emoji(self) {
            return Ok(());
        }
        self.insert_emoji_default()
    }

    pub fn connect_insert_emoji(&self, callback: impl Fn() -> bool + 'static) -> HandlerId {
        self.inner.insert_emoji.connect(move |()| callback())
    }

    pub fn disconnect_insert_emoji(&self, handler: HandlerId) -> bool {
        self.inner.insert_emoji.disconnect(handler)
    }

    /// Present the configured chooser unless this Entry lies inside it, pointing at the emoji
    /// icon when that icon is shown.
    pub fn insert_emoji_default(&self) -> Result<(), EntryError> {
        let chooser = self
            .emoji_chooser()
            .ok_or(EntryError::EmojiChooserUnavailable)?;
        if self.widget().is_ancestor(&chooser.root)? {
            return Ok(());
        }
        let pointing_to = if self.show_emoji_icon() {
            Some(self.allocated_icon_area(EntryIconPosition::Secondary)?)
        } else {
            None
        };
        (chooser.present)(&EntryEmojiRequest {
            entry: self.downgrade(),
            pointing_to,
        })
    }

    /// The emoji-picked handler: one grouped change deletes the selection, inserts at the cursor
    /// through the Editable interface and places the cursor after the emoji.
    pub fn insert_picked_emoji(&self, text: &str) -> Result<(), EntryError> {
        self.ensure_writable()?;
        if text.contains('\0') {
            return Err(EntryError::Editable(EditableError::EmbeddedNul));
        }
        let editable = self.editable();
        // end_change thaws notifications before the grouped changed emission.
        let _batch = editable.freeze_text_changed();
        let _freeze = self.widget().freeze_notify();
        let selection = editable.selection_bounds();
        if !selection.is_empty() {
            editable.delete_text(selection.start, Some(selection.end))?;
        }
        let position = editable.insert_text(editable.get_position(), text)?;
        editable.set_position(Some(position));
        Ok(())
    }
}

/// Pango word boundaries of the undisplayed text; obscured text has none to reveal, so word
/// motion reaches its ends.
struct EntryWords {
    map: Option<crate::text_boundaries::TextWordMap>,
    length: usize,
    white: Vec<bool>,
}

impl EntryWords {
    fn flags(&self, map: &crate::text_boundaries::TextWordMap, offset: usize) -> (bool, bool) {
        map.flags_at(offset)
            .map_or((false, false), |flags| (flags.start, flags.end))
    }

    /// gtk_entry_move_forward_word without whitespace stops.
    fn forward(&self, start: usize) -> usize {
        self.forward_stopping(start, false)
    }

    /// gtk_entry_move_backward_word without whitespace stops.
    fn backward(&self, start: usize) -> usize {
        self.backward_stopping(start, false)
    }

    /// gtk_entry_move_forward_word; allow_whitespace also stops at a white scalar.
    fn forward_stopping(&self, start: usize, allow_whitespace: bool) -> usize {
        let Some(map) = &self.map else {
            return self.length;
        };
        if start >= self.length {
            return start;
        }
        let white = |position: usize| allow_whitespace && self.white.get(position) == Some(&true);
        let mut position = start + 1;
        while position < self.length && !self.flags(map, position).1 && !white(position) {
            position += 1;
        }
        position
    }

    /// gtk_entry_move_backward_word; allow_whitespace also stops at a white scalar.
    fn backward_stopping(&self, start: usize, allow_whitespace: bool) -> usize {
        let Some(map) = &self.map else {
            return 0;
        };
        if start == 0 {
            return 0;
        }
        let white = |position: usize| allow_whitespace && self.white.get(position) == Some(&true);
        let mut position = start - 1;
        while position > 0 && !self.flags(map, position).0 && !white(position) {
            position -= 1;
        }
        position
    }

    /// Repeated word steps; positive counts move forward and a stalled step ends the loop.
    fn repeat(&self, start: usize, count: i32) -> usize {
        let mut position = start;
        for _ in 0..count.unsigned_abs() {
            let next = if count > 0 {
                self.forward(position)
            } else {
                self.backward(position)
            };
            if next == position {
                break;
            }
            position = next;
        }
        position
    }
}

/// g_unichar_isspace, Pango's is_white: Rust whitespace without VT and NEL.
fn entry_is_white(character: char) -> bool {
    character.is_whitespace() && !matches!(character, '\u{b}' | '\u{85}')
}

impl Entry {
    fn display_blank(&self) -> bool {
        let presentation = self.presentation();
        !presentation.text_visible
            && presentation.mask_character == '\0'
            && self.get_invisible_char_set()
    }

    /// Scalars of the undisplayed layout text: the text, its mask, or nothing when blank.
    fn layout_scalars(&self, source: &EditableSnapshot) -> Vec<char> {
        let presentation = self.presentation();
        if presentation.text_visible {
            source.text.chars().collect()
        } else if self.display_blank() {
            Vec::new()
        } else {
            let mask = match presentation.mask_character {
                '\0' => '*',
                mask => mask,
            };
            vec![mask; source.character_count]
        }
    }

    /// gtk_entry_move_logically: cursor positions of visible text, scalars when obscured.
    fn move_logically(
        &self,
        source: &EditableSnapshot,
        start: usize,
        count: i64,
    ) -> Result<usize, EntryError> {
        if !self.presentation().text_visible {
            let end = (start as i64).saturating_add(count);
            return Ok(end.clamp(0, source.character_count as i64) as usize);
        }
        crate::text_boundaries::TextCursorMap::for_gtk_paragraph(
            &source.text,
            MAX_EDITABLE_CHARACTERS,
        )
        .and_then(|map| map.move_cursor(start, count))
        .map(|boundary| boundary.scalar_offset)
        .map_err(EntryError::CursorBoundary)
    }

    fn word_map(&self, source: &EditableSnapshot) -> Result<EntryWords, EntryError> {
        let length = source.character_count;
        if !self.presentation().text_visible {
            return Ok(EntryWords {
                map: None,
                length,
                white: Vec::new(),
            });
        }
        let defaults = self
            .inner
            .word_defaults
            .get_or_init(|| Rc::new(crate::text_boundaries::TextWordDefaults::from_environment()))
            .clone();
        let map = crate::text_boundaries::TextWordMap::for_gtk_paragraph_starts_with_defaults(
            &source.text,
            MAX_EDITABLE_CHARACTERS,
            &[0],
            &[None],
            None,
            &defaults,
        )
        .map_err(EntryError::CursorBoundary)?;
        Ok(EntryWords {
            map: Some(map),
            length,
            white: source.text.chars().map(entry_is_white).collect(),
        })
    }

    /// gtk_entry_delete_whitespace's interval of display whitespace around the cursor.
    fn whitespace_around(&self, source: &EditableSnapshot) -> (usize, usize) {
        let scalars = self.layout_scalars(source);
        let white = |index: usize| scalars.get(index).copied().is_some_and(entry_is_white);
        let (mut start, mut end) = (source.cursor, source.cursor);
        while start > 0 && white(start - 1) {
            start -= 1;
        }
        while end < scalars.len() && white(end) {
            end += 1;
        }
        (start, end)
    }

    /// Resolved layout direction when every display scalar shares the paragraph level parity; the
    /// paragraph follows its first strong scalar, else the widget direction.
    fn uniform_visual_direction(
        &self,
        source: &EditableSnapshot,
    ) -> Result<WidgetLayoutDirection, EntryError> {
        use crate::text_bidi::TextBidiDirection;
        let text: String = self.layout_scalars(source).into_iter().collect();
        let fallback = match self.widget().direction() {
            WidgetLayoutDirection::LeftToRight => TextBidiDirection::LeftToRight,
            WidgetLayoutDirection::RightToLeft => TextBidiDirection::RightToLeft,
        };
        let base = crate::text_bidi::layout_base_direction(&text).unwrap_or(fallback);
        let paragraph = crate::text_bidi::TextBidiParagraph::resolve(&text, Some(base))
            .map_err(|_| EntryError::VisualLayoutRequired)?;
        let rtl = paragraph.paragraph_direction() == TextBidiDirection::RightToLeft;
        if paragraph
            .levels()
            .iter()
            .flatten()
            .any(|level| (level % 2 == 1) != rtl)
        {
            return Err(EntryError::VisualLayoutRequired);
        }
        Ok(if rtl {
            WidgetLayoutDirection::RightToLeft
        } else {
            WidgetLayoutDirection::LeftToRight
        })
    }

    /// gtk_entry_move_visually: one-direction text steps by clusters, reversed for right-to-left;
    /// mixed text walks the bidi visual order. A blank display moves the cursor to its start.
    fn move_visually(&self, source: &EditableSnapshot, count: i32) -> Result<usize, EntryError> {
        if self.display_blank() {
            return Ok(0);
        }
        let logical = match self.uniform_visual_direction(source) {
            Ok(WidgetLayoutDirection::LeftToRight) => i64::from(count),
            Ok(WidgetLayoutDirection::RightToLeft) => -i64::from(count),
            Err(EntryError::VisualLayoutRequired) => {
                return self.move_mixed_visually(source, count);
            }
            Err(error) => return Err(error),
        };
        self.move_logically(source, source.cursor, logical)
    }

    /// Display clusters in visual order as (logical start, end, right-to-left) after L2
    /// reordering, clipped to each bidi run, plus the paragraph direction.
    fn visual_clusters(
        &self,
        source: &EditableSnapshot,
    ) -> Result<(Vec<(usize, usize, bool)>, bool), EntryError> {
        use crate::text_bidi::{TextBidiDirection, TextBidiParagraph};
        let text: String = self.layout_scalars(source).into_iter().collect();
        let length = text.chars().count();
        let fallback = match self.widget().direction() {
            WidgetLayoutDirection::LeftToRight => TextBidiDirection::LeftToRight,
            WidgetLayoutDirection::RightToLeft => TextBidiDirection::RightToLeft,
        };
        let base = crate::text_bidi::layout_base_direction(&text).unwrap_or(fallback);
        let paragraph = TextBidiParagraph::resolve(&text, Some(base))
            .map_err(|_| EntryError::VisualLayoutRequired)?;
        let runs = paragraph
            .visual_runs(0..length)
            .map_err(|_| EntryError::VisualLayoutRequired)?;
        let cursor_map = crate::text_boundaries::TextCursorMap::for_gtk_text(&text, usize::MAX)
            .map_err(EntryError::CursorBoundary)?;
        let stops: Vec<usize> = cursor_map
            .boundaries()
            .iter()
            .map(|boundary| boundary.scalar_offset)
            .collect();
        let mut visual = Vec::with_capacity(stops.len());
        for run in &runs {
            let rtl = run.direction() == TextBidiDirection::RightToLeft;
            let mut clusters: Vec<_> = stops
                .windows(2)
                .filter_map(|pair| {
                    let start = pair[0].max(run.scalars.start);
                    let end = pair[1].min(run.scalars.end);
                    (start < end).then_some((start, end, rtl))
                })
                .collect();
            if rtl {
                clusters.reverse();
            }
            visual.append(&mut clusters);
        }
        let rtl = paragraph.paragraph_direction() == TextBidiDirection::RightToLeft;
        Ok((visual, rtl))
    }

    /// Visual boundary index of a logical position: the leading edge of the cluster it starts,
    /// or the paragraph end for the text end.
    fn visual_boundary(visual: &[(usize, usize, bool)], rtl: bool, position: usize) -> usize {
        match visual.iter().position(|(start, _, _)| *start == position) {
            Some(index) if visual[index].2 => index + 1,
            Some(index) => index,
            None if rtl => 0,
            None => visual.len(),
        }
    }

    // Mixed-direction text: the cursor is a boundary in the visual order of the L2-reordered
    // runs; each step crosses one grapheme cluster and maps back to its neighbour's logical edge.
    fn move_mixed_visually(
        &self,
        source: &EditableSnapshot,
        count: i32,
    ) -> Result<usize, EntryError> {
        if let Some(position) = self.move_by_strong_cursors(source, count) {
            return Ok(position);
        }
        let (visual, rtl) = self.visual_clusters(source)?;
        let boundary = Self::visual_boundary(&visual, rtl, source.cursor);
        let target = (boundary as i64 + i64::from(count)).clamp(0, visual.len() as i64) as usize;
        Ok(if let Some(&(start, end, rtl)) = visual.get(target) {
            if rtl { end } else { start }
        } else if let Some(&(start, end, rtl)) = visual.last() {
            if rtl { start } else { end }
        } else {
            0
        })
    }

    // pango_layout_move_cursor_visually: each step takes the next strong cursor in pixel order;
    // None without a layout or with a preedit (not cursor positions) leaves the cluster walk.
    fn move_by_strong_cursors(&self, source: &EditableSnapshot, count: i32) -> Option<usize> {
        let layout = self.get_layout().ok()?;
        let text = layout.text();
        let boundaries = crate::text_boundaries::TextCursorMap::for_gtk_text(text, usize::MAX)
            .ok()?
            .boundaries()
            .iter()
            .map(|boundary| (boundary.scalar_offset, boundary.byte_offset))
            .collect::<Vec<_>>();
        if text.chars().count() != source.text.chars().count() {
            return None;
        }
        let mut stops = Vec::with_capacity(boundaries.len());
        for (scalar, byte) in boundaries {
            stops.push((layout.line_cursor_positions(byte).ok()?.strong_x, scalar));
        }
        stops.sort_by(|first, second| first.0.total_cmp(&second.0).then(first.1.cmp(&second.1)));
        let current = stops
            .iter()
            .position(|(_, scalar)| *scalar == source.cursor)?;
        let target = (current as i64 + i64::from(count)).clamp(0, stops.len() as i64 - 1);
        Some(stops[target as usize].1)
    }

    /// A visual move that could not leave the cursor offers keyboard navigation, then moves focus
    /// within the toplevel.
    fn navigate_from_failed_move(&self, count: i32) -> Result<(), EntryError> {
        let direction = if count > 0 {
            crate::widget::WidgetFocusDirection::Right
        } else {
            crate::widget::WidgetFocusDirection::Left
        };
        if !self.widget().keynav_failed(direction)? {
            self.widget().get_toplevel()?.child_focus(direction)?;
        }
        Ok(())
    }
}

// The text_area and EntryIconInfo windows: input-only children moved on allocate, shown on map
// (icons only with an image), destroyed on unrealize; icon events reach gtk_entry_event.
struct EntryInputWindow {
    window: crate::gdk_window::GdkWindow,
}

impl Drop for EntryInputWindow {
    fn drop(&mut self) {
        let _ = self.window.destroy_queued();
    }
}

type EntryIconWindows = [Option<EntryInputWindow>; ENTRY_ICON_COUNT];

fn move_input_window(
    window: &crate::gdk_window::GdkWindow,
    geometry: GdkRectangle,
) -> Result<(), crate::widget::WidgetNativeError> {
    window
        .native_display()
        .worker()
        .wait_native(window.move_resize(
            f64::from(geometry.x),
            f64::from(geometry.y),
            f64::from(geometry.width),
            f64::from(geometry.height),
        ))
        .map_err(crate::gdk_window::GdkWindowError::Worker)??;
    Ok(())
}

impl Entry {
    /// The realized text area input window, as GTK's priv->text_area.
    pub(crate) fn text_area_window(&self) -> Option<crate::gdk_window::GdkWindow> {
        let area = self.inner.text_area.borrow();
        area.as_ref().map(|area| area.window.clone())
    }

    /// The realized input window of one icon, as EntryIconInfo's window.
    pub(crate) fn icon_window(
        &self,
        position: EntryIconPosition,
    ) -> Option<crate::gdk_window::GdkWindow> {
        let windows = self.inner.icon_windows.borrow();
        windows[position.index()]
            .as_ref()
            .map(|icon| icon.window.clone())
    }

    // The text allocation in widget-window coordinates, never narrower than one pixel.
    fn text_area_geometry(&self) -> GdkRectangle {
        let text = self
            .inner
            .allocation
            .text
            .get()
            .unwrap_or(ENTRY_EMPTY_ALLOCATION);
        GdkRectangle {
            width: text.width.max(ENTRY_TEXT_AREA_MIN_EXTENT),
            height: text.height.max(ENTRY_TEXT_AREA_MIN_EXTENT),
            ..text
        }
    }

    // The icon's border box (gtk_entry_get_icon_area) moved into widget-window coordinates; an
    // unallocated icon keeps the minimum extent at the window origin.
    fn icon_window_geometry(&self, position: EntryIconPosition) -> GdkRectangle {
        let area = self
            .allocated_icon_area(position)
            .unwrap_or(ENTRY_EMPTY_ALLOCATION);
        let origin = self.widget().allocation();
        GdkRectangle {
            x: area.x.saturating_add(origin.x),
            y: area.y.saturating_add(origin.y),
            width: area.width.max(ENTRY_TEXT_AREA_MIN_EXTENT),
            height: area.height.max(ENTRY_TEXT_AREA_MIN_EXTENT),
        }
    }

    // One input-only child of the widget window with the text area's event interests, registered
    // with the Entry; None for a realized Entry without a widget window (no parent yet).
    fn create_input_window(
        &self,
        geometry: GdkRectangle,
    ) -> Result<Option<EntryInputWindow>, crate::widget::WidgetNativeError> {
        let widget = self.widget();
        let Some(parent) = widget.get_window() else {
            return Ok(None);
        };
        let events = widget.get_events().union(ENTRY_TEXT_AREA_EVENTS);
        let backend = parent.native_display();
        let created = backend
            .worker()
            .wait_native(backend.create_child_logical(&parent, geometry, events, true))
            .map_err(crate::gdk_window::GdkWindowError::Worker)??;
        let input = EntryInputWindow {
            window: created.window,
        };
        widget.register_window(input.window.clone())?;
        Ok(Some(input))
    }

    // IM rectangles are logical text-area coordinates. Bind their actual input window so
    // native providers can apply that window's current scale and root origin exactly once.
    fn sync_im_client_window(&self) {
        let context = self
            .inner
            .input_method
            .borrow()
            .as_ref()
            .map(|method| method.binding.context());
        let Some(context) = context else {
            return;
        };
        let client = self.text_area_window().and_then(|window| {
            crate::gdk_device::GdkDeviceWindow::new(
                &window.get_display(),
                u64::from(window.native_window().id()),
            )
            .ok()
        });
        if let Err(error) = context.set_client_window(client.as_ref()) {
            self.inner.im_effect_error.replace(Some(error));
        }
    }

    fn realize_text_area(&self) -> Result<(), crate::widget::WidgetNativeError> {
        if self.inner.text_area.borrow().is_some() {
            return Ok(());
        }
        let area = self.create_input_window(self.text_area_geometry())?;
        self.inner.text_area.replace(area);
        self.sync_im_client_window();
        Ok(())
    }

    /// realize_icon_info: a created icon of a realized Entry gets its input window; returns
    /// whether one was created.
    fn realize_icon_window(
        &self,
        position: EntryIconPosition,
    ) -> Result<bool, crate::widget::WidgetNativeError> {
        let created = self.inner.icons.borrow().slots[position.index()].created;
        if !created || !self.widget().get_realized() || self.icon_window(position).is_some() {
            return Ok(false);
        }
        let window = self.create_input_window(self.icon_window_geometry(position))?;
        let realized = window.is_some();
        self.inner.icon_windows.borrow_mut()[position.index()] = window;
        Ok(realized)
    }

    /// update_cursors and gtk_entry_realize: a sensitive Entry's text area and its icons that are
    /// insensitive or neither activatable nor drag sources show "text"; others inherit.
    fn update_cursors(&self) -> Result<(), crate::widget::WidgetNativeError> {
        let sensitive = self.widget().is_effectively_sensitive();
        let text_cursor = |window: &crate::gdk_window::GdkWindow| {
            let theme = crate::gdk_desktop::GdkCursorTheme::default();
            crate::gdk_desktop::GdkCursor::new_from_name(
                &window.get_display(),
                ENTRY_TEXT_CURSOR,
                &theme,
            )
            .ok()
        };
        let mut windows = Vec::new();
        if let Some(window) = self.text_area_window() {
            windows.push((window, sensitive));
        }
        for position in EntryIconPosition::ALL {
            let Some(window) = self.icon_window(position) else {
                continue;
            };
            let icons = self.inner.icons.borrow();
            let slot = &icons.slots[position.index()];
            let drag_source = slot
                .drag_source
                .as_ref()
                .is_some_and(|source| source.targets.is_some());
            let plain = !slot.sensitive || (!slot.activatable && !drag_source);
            windows.push((window, sensitive && plain));
        }
        for (window, text) in windows {
            let cursor = text.then(|| text_cursor(&window)).flatten();
            window
                .native_display()
                .worker()
                .wait_native(window.set_cursor(cursor.as_ref()))
                .map_err(crate::gdk_window::GdkWindowError::Worker)??;
        }
        Ok(())
    }

    fn place_input_windows(&self) -> Result<(), crate::widget::WidgetNativeError> {
        if !self.widget().is_visible() {
            return Ok(());
        }
        if let Some(window) = self.text_area_window() {
            move_input_window(&window, self.text_area_geometry())?;
        }
        for position in EntryIconPosition::ALL {
            if let Some(window) = self.icon_window(position) {
                move_input_window(&window, self.icon_window_geometry(position))?;
            }
        }
        Ok(())
    }

    fn icon_shows_image(&self, position: EntryIconPosition) -> bool {
        self.inner.icons.borrow().slots[position.index()]
            .image
            .storage_type()
            != crate::image::ImageStorageType::Empty
    }

    // gtk_entry_map: the text area, then the icon windows whose icon shows an image.
    async fn show_input_windows(&self) -> Result<(), crate::widget::WidgetNativeError> {
        if let Some(window) = self.text_area_window() {
            window.show().await?;
        }
        for position in EntryIconPosition::ALL {
            if let Some(window) = self
                .icon_window(position)
                .filter(|_| self.icon_shows_image(position))
            {
                window.show().await?;
            }
        }
        Ok(())
    }

    // gtk_entry_unmap: icon windows, then the text area; returns the first unmap request.
    async fn hide_input_windows(
        &self,
    ) -> Result<Option<crate::x11::X11Request>, crate::widget::WidgetNativeError> {
        let mut first = None;
        let icons = EntryIconPosition::ALL
            .into_iter()
            .filter_map(|position| self.icon_window(position));
        let windows: Vec<_> = icons.chain(self.text_area_window()).collect();
        for window in windows {
            let request = window.hide().await?;
            first.get_or_insert(request);
        }
        Ok(first)
    }

    async fn unrealize_input_windows(
        &self,
    ) -> Result<Option<crate::x11::X11Request>, crate::widget::WidgetNativeError> {
        let context = self
            .inner
            .input_method
            .borrow()
            .as_ref()
            .map(|method| method.binding.context());
        if let Some(context) = context {
            if let Err(error) = context.set_client_window(None) {
                self.inner.im_effect_error.replace(Some(error));
            }
        }
        let icons = std::mem::take(&mut *self.inner.icon_windows.borrow_mut());
        let retired: Vec<_> = icons
            .into_iter()
            .flatten()
            .chain(self.inner.text_area.take())
            .collect();
        let widget = self.widget();
        let mut first = None;
        for input in retired {
            if widget.owns_registered_window(&input.window) {
                widget.unregister_window(&input.window)?;
            }
            first = first.or(input.window.destroy().await?);
        }
        Ok(first)
    }

    // gtk_entry_clear_icon hides the icon window; a setter on a mapped Entry shows it unraised.
    // A created icon of a realized Entry first gets its window and queues a resize.
    fn sync_icon_window(&self, position: EntryIconPosition) -> Result<(), EntryError> {
        let realized = self
            .realize_icon_window(position)
            .map_err(|error| self.interaction_failure(EntryError::IconWindow, error))?;
        if realized {
            self.widget().queue_resize()?;
        }
        let Some(window) = self.icon_window(position) else {
            return Ok(());
        };
        let worker = window.native_display().worker();
        let result = if !self.icon_shows_image(position) {
            worker.wait_native(window.hide()).map(|done| done.map(drop))
        } else if self.widget().get_mapped() {
            worker
                .wait_native(window.show_unraised())
                .map(|done| done.map(drop))
        } else {
            return Ok(());
        };
        match result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(self.interaction_failure(EntryError::IconWindow, error)),
            Err(error) => Err(self.interaction_failure(EntryError::IconWindow, error)),
        }
    }

    // An icon-window point in widget coordinates, as the drag threshold and drag start use.
    fn icon_point_in_widget(&self, position: EntryIconPosition, point: [f64; 2]) -> [i32; 2] {
        let area = self
            .allocated_icon_area(position)
            .unwrap_or(ENTRY_EMPTY_ALLOCATION);
        [
            (point[0] + f64::from(area.x)).floor() as i32,
            (point[1] + f64::from(area.y)).floor() as i32,
        ]
    }

    /// The icon whose input window received the event.
    fn icon_for_event(&self, event: &crate::gdk_event::GdkEvent) -> Option<EntryIconPosition> {
        let source = event.get_native_window_owner()?;
        EntryIconPosition::ALL.into_iter().find(|position| {
            self.icon_window(*position)
                .is_some_and(|window| window.shares_object_with(&source))
        })
    }

    /// should_prelight: a created icon that is activatable or a drag source and not pressed
    /// (the icon-prelight style property keeps its TRUE default).
    fn icon_should_prelight(&self, position: EntryIconPosition) -> bool {
        let icons = self.inner.icons.borrow();
        let slot = &icons.slots[position.index()];
        let drag_source = slot
            .drag_source
            .as_ref()
            .is_some_and(|source| source.targets.is_some());
        slot.created
            && (slot.activatable || drag_source)
            && icons.window_press[position.index()].is_none()
    }

    // update_icon_state: the icon gadget redraws with or without the prelight state.
    fn set_icon_prelight(&self, position: EntryIconPosition, prelight: bool) {
        let changed = {
            let mut icons = self.inner.icons.borrow_mut();
            std::mem::replace(&mut icons.prelight[position.index()], prelight) != prelight
        };
        if changed {
            self.record(self.widget().queue_draw().map_err(EntryError::from));
        }
    }

    /// gtk_entry_enter/leave_notify on icon windows: a prelightable icon follows the pointer; a
    /// grab leave forgets the press, as the release may never arrive.
    fn icon_window_crossing(&self, event: &crate::gdk_event::GdkEvent, entered: bool) {
        let Some(position) = self.icon_for_event(event) else {
            return;
        };
        if let crate::gdk_event::GdkEventPayload::Crossing { mode, .. } = event.payload() {
            let grab = [
                crate::gdk_event::GdkCrossingMode::Grab as u32,
                crate::gdk_event::GdkCrossingMode::GtkGrab as u32,
            ];
            if !entered && grab.contains(mode) {
                self.inner.icons.borrow_mut().window_press[position.index()] = None;
            }
        }
        if self.icon_should_prelight(position) {
            self.set_icon_prelight(position, entered);
        }
    }

    /// gtk_entry_event on icon windows: insensitive icons swallow all; presses and releases emit
    /// icon-press/icon-release when activatable, motion may begin the icon drag; others propagate.
    fn icon_window_event(&self, event: &crate::gdk_event::GdkEvent) -> bool {
        use crate::gdk_event::GdkEventType as T;
        let Some(position) = self.icon_for_event(event) else {
            return false;
        };
        let (sensitive, activatable) = {
            let icons = self.inner.icons.borrow();
            let slot = &icons.slots[position.index()];
            (slot.sensitive, slot.activatable)
        };
        if !sensitive {
            return true;
        }
        let point = event
            .get_coords()
            .map_or([0.0; 2], |point| [point.x, point.y]);
        match event.get_event_type() {
            T::ButtonPress | T::DoubleButtonPress | T::TripleButtonPress | T::TouchBegin => {
                if event.get_event_type() == T::TouchBegin
                    && self.inner.icons.borrow().window_press[position.index()].is_some()
                {
                    return true;
                }
                if self.icon_should_prelight(position) {
                    self.set_icon_prelight(position, false);
                }
                let start = self.icon_point_in_widget(position, point);
                self.inner.icons.borrow_mut().window_press[position.index()] =
                    Some(EntryIconDragPress {
                        position,
                        start,
                        device: event.get_device().map(|device| device.downgrade()),
                    });
                if activatable {
                    self.emit_icon_event(position, true, event);
                }
            }
            T::MotionNotify | T::TouchUpdate => self.icon_window_motion(position, event, point),
            T::ButtonRelease | T::TouchEnd => {
                self.inner.icons.borrow_mut().window_press[position.index()] = None;
                let extent = self.icon_window_geometry(position);
                let inside = point[0] >= 0.0
                    && point[1] >= 0.0
                    && point[0] < f64::from(extent.width)
                    && point[1] < f64::from(extent.height);
                if inside && self.icon_should_prelight(position) {
                    self.set_icon_prelight(position, true);
                }
                if activatable {
                    self.emit_icon_event(position, false, event);
                }
            }
            _ => return false,
        }
        true
    }

    // The motion arm of gtk_entry_event: gtk_drag_begin_with_coordinates from the press point
    // with button 1, the icon's targets and actions; the press ends when the drag starts.
    fn icon_window_motion(
        &self,
        position: EntryIconPosition,
        event: &crate::gdk_event::GdkEvent,
        point: [f64; 2],
    ) {
        let Some(press) = self.inner.icons.borrow().window_press[position.index()].clone() else {
            return;
        };
        let same_device =
            press.device.as_ref().and_then(|device| device.upgrade()) == event.get_device();
        if !same_device {
            return;
        }
        let [x, y] = self.icon_point_in_widget(position, point);
        let [start_x, start_y] = press.start;
        match self.widget().drag_check_threshold(start_x, start_y, x, y) {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => return self.record(Err(error.into())),
        }
        let request = match self.icon_drag_request(event, position, press.start) {
            Ok(Some(request)) => request,
            Ok(None) => return,
            Err(error) => return self.keep_interaction(Err(self.drag_error(error))),
        };
        self.inner.icons.borrow_mut().window_press[position.index()] = None;
        self.spawn_interaction(async move {
            request
                .begin_with_callbacks(None)
                .await
                .map(drop)
                .map_err(interaction_detail)
        });
    }
}

// gtk_entry_init's multipress and drag gestures with the press state they share, the text
// drag-and-drop positions and the touch handles, magnifier and selection bubble.
#[derive(Default)]
struct EntryPointer {
    gestures: RefCell<Vec<crate::gesture::Gesture>>,
    in_drag: Cell<bool>,
    drag_start_x: Cell<f64>,
    drag_start_y: Cell<f64>,
    select_words: Cell<bool>,
    select_lines: Cell<bool>,
    dnd_position: Cell<Option<usize>>,
    drop_position: Cell<Option<usize>>,
    text_handle: RefCell<Option<crate::text_handle::TextHandle>>,
    cursor_handle_dragged: Cell<bool>,
    selection_handle_dragged: Cell<bool>,
    handle_place_time: Cell<Option<std::time::Instant>>,
    magnifier: RefCell<Option<(crate::popover::Popover, crate::magnifier::Magnifier)>>,
    bubble: RefCell<Option<crate::popover::Popover>>,
    bubble_timer: RefCell<Option<crate::context::RuntimeTimer>>,
    interaction_error: RefCell<Option<String>>,
}

impl Entry {
    // gtk_entry_init creates the drag gesture before the multipress; the newest controller runs
    // first, so a press is placed before the drag sees it.
    fn install_pointer_input(&self) -> Result<(), EntryError> {
        let gesture_error = |_| EntryError::PointerGesture;
        let drag = crate::gesture::GestureDrag::new(&self.widget()).map_err(gesture_error)?;
        drag.set_exclusive(true);
        let (weak, gesture) = (self.downgrade(), drag.downgrade());
        drag.connect_drag_update(move |offset| {
            if let (Some(entry), Some(gesture)) = (weak.upgrade(), gesture.upgrade()) {
                let result = entry.pointer_drag_update(&gesture, offset);
                entry.record(result);
            }
        });
        let (weak, gesture) = (self.downgrade(), drag.downgrade());
        drag.connect_drag_end(move |_| {
            if let (Some(entry), Some(gesture)) = (weak.upgrade(), gesture.upgrade()) {
                let result = entry.pointer_drag_end(&gesture);
                entry.record(result);
            }
        });
        let press =
            crate::gesture::GestureMultiPress::new(&self.widget()).map_err(gesture_error)?;
        press.set_button(crate::gesture::GESTURE_ANY_BUTTON);
        press.set_exclusive(true);
        let (weak, gesture) = (self.downgrade(), press.downgrade());
        press.connect_pressed(move |event| {
            if let (Some(entry), Some(gesture)) = (weak.upgrade(), gesture.upgrade()) {
                let result = entry.pointer_pressed(&gesture, event);
                entry.record(result);
            }
        });
        self.inner
            .pointer
            .gestures
            .replace(vec![press.gesture(), drag.gesture()]);
        Ok(())
    }

    fn hit_test(&self, widget_x: f64) -> Result<EntryHit, EntryError> {
        EntryRenderer::new(self.clone(), true)
            .and_then(|renderer| renderer.hit_test(widget_x))
            .map_err(|error| {
                self.inner.render_error.replace(Some(error));
                EntryError::AllocationGeometryUnavailable
            })
    }

    /// gtk_entry_multipress_gesture_pressed: claim primary, middle and secondary presses, focus
    /// without select-on-focus, then pop up, paste PRIMARY or place/extend the selection.
    fn pointer_pressed(
        &self,
        gesture: &crate::gesture::Gesture,
        press: &crate::gesture::GesturePress,
    ) -> Result<(), EntryError> {
        use crate::gdk_event::{GDK_BUTTON_MIDDLE, GDK_BUTTON_PRIMARY, GDK_BUTTON_SECONDARY};
        let button = gesture.get_current_button();
        if ![GDK_BUTTON_PRIMARY, GDK_BUTTON_MIDDLE, GDK_BUTTON_SECONDARY].contains(&button) {
            return Ok(());
        }
        let sequence = gesture.get_current_sequence();
        let Some(event) = gesture.get_last_event(sequence) else {
            return Ok(());
        };
        // Icons keep their own press handling, as GTK's separate icon windows do.
        let (x, y) = (press.position.x.floor(), press.position.y.floor());
        if self
            .get_icon_at_pos(x as i32, y as i32)
            .ok()
            .flatten()
            .is_some()
        {
            return Ok(());
        }
        gesture
            .set_sequence_state(sequence, crate::gesture::EventSequenceState::Claimed)
            .map_err(|_| EntryError::PointerGesture)?;
        self.reset_blink_time();
        if !self.widget().has_focus() {
            self.grab_focus_without_selecting()?;
        }
        let touch = entry_touch_event(&event);
        if touch {
            self.ensure_text_handles();
        }
        let pointer = &self.inner.pointer;
        pointer.in_drag.set(false);
        pointer.select_words.set(false);
        pointer.select_lines.set(false);
        if event.triggers_context_menu() {
            self.popup_for_event(&event);
            return Ok(());
        }
        let hit = self.hit_test(press.position.x)?;
        if press.count == 1 && button == GDK_BUTTON_MIDDLE {
            if self.widget().setting_boolean(
                crate::settings::ENABLE_PRIMARY_PASTE_SETTING,
                crate::settings::DEFAULT_ENABLE_PRIMARY_PASTE,
            ) {
                self.paste_primary_at(hit.position)?;
            }
        } else if button == GDK_BUTTON_PRIMARY {
            let shift = event.get_state().unwrap_or(0) & crate::accelerator::ACCEL_SHIFT != 0;
            let mode = self.primary_press(hit, press, shift, touch)?;
            if touch {
                self.update_handles(mode)?;
            }
        }
        if press.count >= ENTRY_LINE_PRESSES {
            gesture
                .controller()
                .reset()
                .map_err(|_| EntryError::PointerGesture)?;
        }
        Ok(())
    }

    /// Primary press: shift extends by the clicked unit; otherwise one press arms a drag (a touch
    /// toggles the bubble) or moves, two select a word, three all. Returns the touch handle mode.
    fn primary_press(
        &self,
        hit: EntryHit,
        press: &crate::gesture::GesturePress,
        extend: bool,
        touch: bool,
    ) -> Result<crate::text_handle::TextHandleMode, EntryError> {
        use crate::text_handle::TextHandleMode;
        let pointer = &self.inner.pointer;
        let model = self.editable();
        let current = model.snapshot();
        let mut mode = match (touch, current.cursor != current.selection_anchor) {
            (false, _) => TextHandleMode::None,
            (true, true) => TextHandleMode::Selection,
            (true, false) => TextHandleMode::Cursor,
        };
        let position = hit.position.min(current.character_count);
        let mut start = current.cursor.min(current.selection_anchor);
        let mut end = current.cursor.max(current.selection_anchor);
        let inside = hit
            .grapheme
            .is_some_and(|index| (start..end).contains(&index));
        if press.count == 1 && inside && touch {
            if self.selection_bubble_visible() {
                self.selection_bubble_unset()?;
            } else {
                self.selection_bubble_set();
            }
            return Ok(mode);
        }
        if press.count == 1 && !inside {
            self.selection_bubble_unset()?;
        }
        if !extend {
            match press.count {
                1 if inside => {
                    pointer.in_drag.set(true);
                    pointer.drag_start_x.set(press.position.x);
                    pointer.drag_start_y.set(press.position.y);
                }
                1 => {
                    model.set_position(Some(position));
                    pointer
                        .handle_place_time
                        .set(Some(std::time::Instant::now()));
                }
                2 => {
                    pointer.select_words.set(true);
                    self.select_word()?;
                    if touch {
                        mode = TextHandleMode::Selection;
                    }
                }
                ENTRY_LINE_PRESSES => {
                    pointer.select_lines.set(true);
                    model.select_region(0, None);
                    if touch {
                        mode = TextHandleMode::Selection;
                    }
                }
                _ => {}
            }
            return Ok(mode);
        }
        self.reset_im_context()?;
        if start == end {
            (start, end) = (current.cursor, current.cursor);
        }
        if touch && press.count > 1 {
            mode = TextHandleMode::Selection;
        }
        if position > start && position < end {
            if position - start > end - position {
                model.select_region(end, Some(position));
            } else {
                model.select_region(start, Some(position));
            }
            return Ok(mode);
        }
        let (unit_start, unit_end) = match press.count {
            2 => {
                self.select_word()?;
                let selected = model.snapshot();
                (selected.cursor, selected.selection_anchor)
            }
            ENTRY_LINE_PRESSES => {
                model.select_region(0, None);
                let selected = model.snapshot();
                (selected.cursor, selected.selection_anchor)
            }
            _ => (position, position),
        };
        let extend_to_left = if position <= start {
            true
        } else if position >= end {
            false
        } else {
            current.cursor == start
        };
        if extend_to_left {
            model.select_region(end, Some(unit_start));
        } else {
            model.select_region(start, Some(unit_end));
        }
        Ok(mode)
    }

    /// gtk_entry_select_word: whitespace-stopping word edges around the cursor.
    fn select_word(&self) -> Result<(), EntryError> {
        let current = self.editable().snapshot();
        let words = self.word_map(&current)?;
        let start = words.backward_stopping(current.cursor, true);
        let end = words.forward_stopping(current.cursor, true);
        self.editable().select_region(start, Some(end));
        Ok(())
    }

    /// gtk_entry_drag_gesture_update: line selections stay; a press inside the selection disarms
    /// past the drag threshold; otherwise the cursor follows, by words after a double press.
    fn pointer_drag_update(
        &self,
        gesture: &crate::gesture::Gesture,
        offset: &crate::gdk_event::GdkEventPoint,
    ) -> Result<(), EntryError> {
        let pointer = &self.inner.pointer;
        let Some(start) = gesture.get_start_point() else {
            return Ok(());
        };
        if pointer.select_lines.get() {
            return Ok(());
        }
        let (x, y) = (start.x + offset.x, start.y + offset.y);
        if pointer.in_drag.get() {
            let pixel = |value: f64| value.round() as i32;
            if self.get_visibility()
                && self.widget().drag_check_threshold(
                    pixel(start.x),
                    pixel(start.y),
                    pixel(x),
                    pixel(y),
                )?
            {
                self.begin_selection_drag(gesture);
                pointer.in_drag.set(false);
            }
            return Ok(());
        }
        let model = self.editable();
        let current = model.snapshot();
        let area = self.get_text_area_size()?;
        let position = if y < 0.0 {
            0
        } else if y >= f64::from(area.height) {
            current.character_count
        } else {
            self.hit_test(x)?.position.min(current.character_count)
        };
        if !pointer.select_words.get() {
            model.select_region(current.selection_anchor, Some(position));
            return self.touch_drag_update(gesture, x);
        }
        let words = self.word_map(&current)?;
        let minimum = words.backward_stopping(position, true);
        let maximum = words.forward_stopping(position, true);
        let old_minimum = current.cursor.min(current.selection_anchor);
        let old_maximum = current.cursor.max(current.selection_anchor);
        let (mut cursor, mut bound) = (current.cursor, current.selection_anchor);
        if minimum < old_minimum {
            (cursor, bound) = (minimum, old_maximum);
        } else if old_maximum < maximum {
            (cursor, bound) = (maximum, old_minimum);
        } else if cursor == old_minimum {
            if current.cursor != minimum {
                cursor = maximum;
            }
        } else if current.cursor != maximum {
            cursor = minimum;
        }
        model.select_region(bound, Some(cursor));
        self.touch_drag_update(gesture, x)
    }

    /// Touch drags place the cursor or selection handles and show the magnifier at the point.
    fn touch_drag_update(
        &self,
        gesture: &crate::gesture::Gesture,
        x: f64,
    ) -> Result<(), EntryError> {
        let touch = gesture
            .get_last_event(gesture.get_current_sequence())
            .is_some_and(|event| entry_touch_event(&event));
        if !touch {
            return Ok(());
        }
        self.ensure_text_handles();
        let current = self.editable().snapshot();
        let mode = if current.cursor == current.selection_anchor {
            crate::text_handle::TextHandleMode::Cursor
        } else {
            crate::text_handle::TextHandleMode::Selection
        };
        self.update_handles(mode)?;
        self.show_magnifier(x.round() as i32)
    }

    /// gtk_entry_drag_gesture_end: hide the magnifier, place the cursor for an undragged press in
    /// the selection, show the cursor handle for a touch without selection, republish PRIMARY.
    fn pointer_drag_end(&self, gesture: &crate::gesture::Gesture) -> Result<(), EntryError> {
        let pointer = &self.inner.pointer;
        let in_drag = pointer.in_drag.replace(false);
        self.hide_magnifier()?;
        let sequence = gesture.get_current_sequence();
        if !gesture.handles_sequence(sequence) {
            return Ok(());
        }
        let touch = gesture
            .get_last_event(sequence)
            .is_some_and(|event| entry_touch_event(&event));
        if in_drag {
            let position = self.hit_test(pointer.drag_start_x.get())?.position;
            self.editable().set_position(Some(position));
        }
        if touch && !self.editable().get_selection_bounds().selected {
            self.update_handles(crate::text_handle::TextHandleMode::Cursor)?;
        }
        self.update_primary_selection();
        Ok(())
    }

    /// Run popup-menu with the triggering event recorded for popup placement.
    fn popup_for_event(&self, event: &crate::gdk_event::GdkEvent) -> bool {
        self.inner.popup.triggers.borrow_mut().push(event.clone());
        let result = self.widget().popup_menu();
        drop(self.inner.popup.triggers.borrow_mut().pop());
        result.unwrap_or_else(|error| {
            self.inner
                .popup
                .last_error
                .replace(Some(EntryPopupError::Entry(EntryError::Widget(error))));
            true
        })
    }
}

/// _gtk_text_util_create_drag_icon limits: wrap width and line count of the dragged text.
const ENTRY_DRAG_ICON_MAX_WIDTH: f64 = 250.0;
const ENTRY_DRAG_ICON_MAX_LINES: usize = 7;
const ENTRY_DRAG_ICON_ELLIPSIS: &str = "\u{2026}";
/// gtk_entry_selection_bubble_popup_set delay and the bubble's box spacing and margin.
const ENTRY_BUBBLE_DELAY_MS: u64 = 50;
const ENTRY_BUBBLE_SPACING: i16 = 5;
const ENTRY_BUBBLE_MARGIN: i16 = 10;
const ENTRY_BUBBLE_POINTING_PADDING: i32 = 5;
const ENTRY_TOUCH_SELECTION_CLASS: &str = "touch-selection";
const ENTRY_IMAGE_BUTTON_CLASS: &str = "image-button";
/// gtk_entry_ensure_magnifier: size request, magnification, style class and border.
const ENTRY_MAGNIFIER_WIDTH: i32 = 100;
const ENTRY_MAGNIFIER_HEIGHT: i32 = 60;
const ENTRY_MAGNIFICATION: f64 = 2.0;
const ENTRY_MAGNIFIER_CLASS: &str = "magnifier";
const ENTRY_MAGNIFIER_BORDER: i16 = 4;
/// GTK_DEBUG flags under which gtk_simulate_touchscreen treats every pointer as a touchscreen.
const ENTRY_DEBUG_ENVIRONMENT: &str = "GTK_DEBUG";
const ENTRY_DEBUG_TOUCHSCREEN: &str = "touchscreen";
const ENTRY_DEBUG_ALL: &str = "all";
const ENTRY_DEBUG_SEPARATORS: [char; 4] = [':', ',', ' ', ';'];
const HALF_EXTENT: i32 = 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum EntryBubbleAction {
    SelectAll,
    Cut,
    Copy,
    Paste,
}

impl EntryBubbleAction {
    fn label(self) -> &'static str {
        match self {
            Self::SelectAll => "Select all",
            Self::Cut => "Cut",
            Self::Copy => "Copy",
            Self::Paste => "Paste",
        }
    }

    fn icon(self) -> &'static str {
        match self {
            Self::SelectAll => "edit-select-all-symbolic",
            Self::Cut => "edit-cut-symbolic",
            Self::Copy => "edit-copy-symbolic",
            Self::Paste => "edit-paste-symbolic",
        }
    }
}

/// gtk_simulate_touchscreen or a touchscreen source device.
fn entry_touch_event(event: &crate::gdk_event::GdkEvent) -> bool {
    let simulated = std::env::var(ENTRY_DEBUG_ENVIRONMENT).is_ok_and(|flags| {
        flags
            .split(ENTRY_DEBUG_SEPARATORS)
            .any(|flag| flag == ENTRY_DEBUG_TOUCHSCREEN || flag == ENTRY_DEBUG_ALL)
    });
    simulated
        || event.get_source_device().is_some_and(|device| {
            device.get_source() == crate::gdk_device::GdkInputSource::Touchscreen
        })
}

fn interaction_detail(error: impl fmt::Debug) -> String {
    format!("{error:?}")
}

fn drag_actions(context: &crate::widget::WidgetDragDataContext) -> crate::gdk_drag::GdkDragActions {
    match context {
        crate::widget::WidgetDragDataContext::Source(source) => source.native().get_actions(),
        crate::widget::WidgetDragDataContext::Destination(drop) => drop.get_actions(),
    }
}

impl Entry {
    /// gtk_entry_init: a text drop site with highlight defaults only; the class handlers answer
    /// motion status, request the data and finish drops themselves.
    fn install_drag_destination(&self) -> Result<(), EntryError> {
        use crate::gdk_drag::{GdkDragAction, GdkDragActions};
        let widget = self.widget();
        widget
            .drag_dest_set(
                crate::widget::WidgetDragDefaults::HIGHLIGHT,
                None,
                GdkDragActions::new([GdkDragAction::Copy, GdkDragAction::Move]),
            )
            .map_err(|error| self.drag_error(error))?;
        widget
            .drag_dest_add_text_targets(None)
            .map_err(|error| self.drag_error(error))
    }

    /// Failures from drags, touch handles, the magnifier and the selection bubble.
    pub fn take_interaction_error(&self) -> Option<String> {
        self.inner.pointer.interaction_error.borrow_mut().take()
    }

    // A failure keeps the first detail recorded for it.
    fn keep_interaction(&self, result: Result<(), EntryError>) {
        if let Err(error) = result {
            let mut slot = self.inner.pointer.interaction_error.borrow_mut();
            if slot.is_none() {
                *slot = Some(format!("{error:?}"));
            }
        }
    }

    fn interaction_failure(&self, kind: EntryError, error: impl fmt::Debug) -> EntryError {
        self.inner
            .pointer
            .interaction_error
            .replace(Some(interaction_detail(error)));
        kind
    }

    fn drag_error(&self, error: impl fmt::Debug) -> EntryError {
        self.interaction_failure(EntryError::DragAndDrop, error)
    }

    fn touch_error(&self, error: impl fmt::Debug) -> EntryError {
        self.interaction_failure(EntryError::TouchSelection, error)
    }

    fn spawn_interaction(
        &self,
        task: impl std::future::Future<Output = Result<(), String>> + 'static,
    ) {
        let Ok(Some(runtime)) = self.widget().current_event_runtime() else {
            return;
        };
        let weak = self.downgrade();
        let _ = runtime.context().spawn_local(async move {
            if let (Err(detail), Some(entry)) = (task.await, weak.upgrade()) {
                entry.inner.pointer.interaction_error.replace(Some(detail));
            }
        });
    }

    /// gtk_entry_drag_gesture_update past the threshold: the selected text is dragged as COPY,
    /// plus MOVE when editable, with the text targets from the press point.
    fn begin_selection_drag(&self, gesture: &crate::gesture::Gesture) {
        use crate::gdk_drag::{GdkDragAction, GdkDragActions};
        let targets = crate::selection_data::SharedTargetList::new(&[]);
        if let Err(error) = targets.add_text_targets(0, None) {
            self.keep_interaction(Err(self.drag_error(error)));
            return;
        }
        let actions = if self.editable().get_editable() {
            GdkDragActions::new([GdkDragAction::Copy, GdkDragAction::Move])
        } else {
            GdkDragActions::new([GdkDragAction::Copy])
        };
        let event = gesture.get_last_event(gesture.get_current_sequence());
        let button = gesture.get_current_button();
        let pointer = &self.inner.pointer;
        let (x, y) = (pointer.drag_start_x.get(), pointer.drag_start_y.get());
        let widget = self.widget();
        self.spawn_interaction(async move {
            widget
                .drag_begin_with_coordinates(
                    Some(&targets),
                    actions,
                    button,
                    event.as_ref(),
                    x.round() as i32,
                    y.round() as i32,
                )
                .await
                .map(drop)
                .map_err(interaction_detail)
        });
    }

    /// gtk_entry_drag_begin: an icon drag keeps its own icon; a text drag shows the selected text
    /// with the press point as hotspot, measured from the selection's first pixel.
    fn drag_begin_text(
        &self,
        event: &crate::widget::WidgetDragSourceEvent,
    ) -> Result<(), EntryError> {
        if self.get_current_icon_drag_source().is_some() {
            return Ok(());
        }
        let model = self.editable();
        let bounds = model.get_selection_bounds();
        if !bounds.selected {
            return Ok(());
        }
        let text = model.get_chars(bounds.bounds.start, Some(bounds.bounds.end))?;
        let renderer = EntryRenderer::new(self.clone(), true).map_err(|error| {
            self.inner.render_error.replace(Some(error));
            EntryError::AllocationGeometryUnavailable
        })?;
        let (surface, selection_x) = renderer.drag_icon(&text).map_err(|error| {
            self.inner.render_error.replace(Some(error));
            EntryError::AllocationGeometryUnavailable
        })?;
        let text_area = self.get_text_area()?;
        let pointer = &self.inner.pointer;
        let offset = (
            -(pointer.drag_start_x.get() - f64::from(selection_x)),
            -(pointer.drag_start_y.get() - f64::from(text_area.y)),
        );
        let context = event.context.native().clone();
        self.spawn_interaction(async move {
            crate::widget::drag_set_icon_surface(&context, &surface, offset)
                .await
                .map_err(interaction_detail)
        });
        Ok(())
    }

    /// gtk_entry_drag_data_get: a text drag serves the displayed selected text; an icon drag
    /// leaves the data to its own handlers.
    fn drag_data_get_text(
        &self,
        request: &crate::widget::WidgetDragDataRequest,
    ) -> Result<(), EntryError> {
        if self.get_current_icon_drag_source().is_some() {
            return Ok(());
        }
        let bounds = self.editable().get_selection_bounds();
        if !bounds.selected {
            return Ok(());
        }
        let (start, end) = (bounds.bounds.start, bounds.bounds.end);
        let text: String = self
            .display_text()
            .chars()
            .skip(start)
            .take(end - start)
            .collect();
        let mut data = request.data().map_err(|error| self.drag_error(error))?;
        data.set_text(&text)
            .map_err(|error| self.drag_error(error))?;
        request
            .set_data(data)
            .map_err(|error| self.drag_error(error))
    }

    /// gtk_entry_drag_data_delete: a MOVE removes the dragged selection from an editable Entry.
    fn drag_data_delete_text(&self) -> Result<(), EntryError> {
        if self.get_current_icon_drag_source().is_some() {
            return Ok(());
        }
        let model = self.editable();
        let bounds = model.get_selection_bounds();
        if model.get_editable() && bounds.selected {
            model.delete_text(bounds.bounds.start, Some(bounds.bounds.end))?;
        }
        Ok(())
    }

    /// gtk_entry_drag_motion: an editable Entry with a text target marks drops outside the
    /// selection (MOVE for its own drag), refusing its own selection; status and highlight follow.
    fn drag_motion_text(
        &self,
        event: &crate::widget::WidgetDragDestinationEvent,
    ) -> Result<(), EntryError> {
        use crate::gdk_drag::GdkDragAction;
        let widget = self.widget();
        let pointer = &self.inner.pointer;
        let old = pointer.dnd_position.get();
        let target = widget
            .drag_dest_find_target(&event.context, None)
            .map_err(|error| self.drag_error(error))?;
        let mut suggested = event.context.get_suggested_action();
        let own = event
            .context
            .source()
            .and_then(|source| source.source_widget())
            .is_some_and(|source| source.shares_state_with(&widget));
        if self.editable().get_editable() && target.is_some() {
            let position = self.hit_test(event.position.x)?.position;
            let bounds = self.editable().get_selection_bounds();
            if !bounds.selected || position < bounds.bounds.start || position > bounds.bounds.end {
                if own && drag_actions(&event.context).contains(GdkDragAction::Move) {
                    suggested = Some(GdkDragAction::Move);
                }
                pointer.dnd_position.set(Some(position));
            } else {
                if own {
                    suggested = None;
                }
                pointer.dnd_position.set(None);
            }
        } else {
            suggested = None;
            pointer.dnd_position.set(None);
        }
        if let crate::widget::WidgetDragDataContext::Destination(drop) = &event.context {
            let (drop, time) = (drop.clone(), event.time);
            self.spawn_interaction(async move {
                drop.drag_status(suggested, time)
                    .await
                    .map_err(interaction_detail)
            });
        }
        if suggested.is_none() {
            widget.drag_unhighlight()?;
        } else {
            widget.drag_highlight()?;
        }
        if pointer.dnd_position.get() != old {
            widget.queue_draw()?;
        }
        Ok(())
    }

    /// gtk_entry_drag_leave: the drop marker goes and the highlight is removed.
    fn drag_leave_text(&self) -> Result<(), EntryError> {
        self.inner.pointer.dnd_position.set(None);
        let widget = self.widget();
        widget.drag_unhighlight()?;
        widget.queue_draw()?;
        Ok(())
    }

    /// gtk_entry_drag_drop: remembers the drop position and requests the first text target from
    /// an editable Entry, or finishes the drop as failed.
    fn drag_drop_text(
        &self,
        event: &crate::widget::WidgetDragDestinationEvent,
    ) -> Result<(), EntryError> {
        let widget = self.widget();
        let target = if self.editable().get_editable() {
            widget
                .drag_dest_find_target(&event.context, None)
                .map_err(|error| self.drag_error(error))?
        } else {
            None
        };
        let position = self.hit_test(event.position.x).map(|hit| hit.position);
        self.inner
            .pointer
            .drop_position
            .set(position.as_ref().ok().copied());
        let crate::widget::WidgetDragDataContext::Destination(drop) = &event.context else {
            return position.map(|_| ());
        };
        let service = widget
            .drop_selection_service(drop)
            .ok_or_else(|| self.drag_error("drop without a selection service"))?;
        let (drop, time) = (drop.clone(), event.time);
        match target {
            Some(entry) => {
                let transfer = widget
                    .drag_get_data(&drop, &service, entry.target, event.position, time)
                    .map_err(|error| self.drag_error(error))?;
                self.spawn_interaction(async move { transfer.await.map_err(interaction_detail) });
            }
            None => self.spawn_interaction(async move {
                drop.finish(&service, false, false, time)
                    .await
                    .map_err(interaction_detail)
            }),
        }
        position.map(|_| ())
    }

    /// gtk_entry_drag_data_received: insert dropped text at the point, or replace the selection
    /// in one change when dropped inside it; then finish the drop, deleting at the source on MOVE.
    fn drag_data_received_text(
        &self,
        event: &crate::widget::WidgetDragDataReceived,
    ) -> Result<(), EntryError> {
        let model = self.editable();
        let text = event
            .data()
            .ok()
            .and_then(|data| data.text().ok())
            .filter(|_| model.get_editable());
        let inserted = match &text {
            Some(text) => self.insert_dropped_text(text, event.event.position.x),
            None => Ok(()),
        };
        let success = text.is_some() && inserted.is_ok();
        if let crate::widget::WidgetDragDataContext::Destination(drop) = &event.event.context {
            let service = self
                .widget()
                .drop_selection_service(drop)
                .ok_or_else(|| self.drag_error("drop without a selection service"))?;
            let delete =
                success && drop.get_selected_action() == Some(crate::gdk_drag::GdkDragAction::Move);
            let (drop, time) = (drop.clone(), event.event.time);
            self.spawn_interaction(async move {
                drop.finish(&service, success, delete, time)
                    .await
                    .map_err(interaction_detail)
            });
        }
        inserted
    }

    fn insert_dropped_text(&self, text: &str, x: f64) -> Result<(), EntryError> {
        let model = self.editable();
        let position = self.hit_test(x)?.position;
        let bounds = model.get_selection_bounds();
        let (start, end) = (bounds.bounds.start, bounds.bounds.end);
        if !bounds.selected || position < start || position > end {
            model.insert_text(position, text)?;
        } else {
            let _change = model.freeze_text_changed();
            model.delete_text(start, Some(end))?;
            model.insert_text(start, text)?;
        }
        Ok(())
    }

    fn text_handle(&self) -> Option<crate::text_handle::TextHandle> {
        self.inner.pointer.text_handle.borrow().clone()
    }

    /// gtk_entry_ensure_text_handles: drag-started clears the dragged flags, handle-dragged
    /// moves the cursor or selection end, drag-finished selects a word or shows the bubble.
    fn ensure_text_handles(&self) -> crate::text_handle::TextHandle {
        if let Some(handle) = self.text_handle() {
            return handle;
        }
        let handle = crate::text_handle::TextHandle::new(&self.widget());
        let weak = self.downgrade();
        handle.connect_drag_started(move |_| {
            if let Some(entry) = weak.upgrade() {
                entry.inner.pointer.cursor_handle_dragged.set(false);
                entry.inner.pointer.selection_handle_dragged.set(false);
            }
        });
        let weak = self.downgrade();
        handle.connect_handle_dragged(move |drag| {
            if let Some(entry) = weak.upgrade() {
                let result = entry.handle_dragged(drag);
                entry.keep_interaction(result);
            }
        });
        let weak = self.downgrade();
        handle.connect_drag_finished(move |_| {
            if let Some(entry) = weak.upgrade() {
                let result = entry.handle_drag_finished();
                entry.keep_interaction(result);
            }
        });
        self.inner.pointer.text_handle.replace(Some(handle.clone()));
        handle
    }

    fn set_handle_mode(&self, mode: crate::text_handle::TextHandleMode) {
        if let Some(handle) = self.text_handle() {
            handle.set_mode(mode);
        }
    }

    /// gtk_entry_update_handles: the cursor handle, or both selection handles, at the laid-out
    /// cursor and selection-bound positions on the bottom edge of the text area.
    fn update_handles(&self, mode: crate::text_handle::TextHandleMode) -> Result<(), EntryError> {
        use crate::text_handle::{TextHandleMode, TextHandlePosition};
        let Some(handle) = self.text_handle() else {
            return Ok(());
        };
        handle.set_mode(mode);
        if mode == TextHandleMode::None {
            return Ok(());
        }
        let locations = self.cursor_locations()?;
        let text = self.get_text_area()?;
        if mode == TextHandleMode::Selection {
            let current = self.editable().snapshot();
            let (start, end) = if current.selection_anchor > current.cursor {
                (locations.cursor, locations.bound)
            } else {
                (locations.bound, locations.cursor)
            };
            self.move_handle(
                &handle,
                TextHandlePosition::SelectionStart,
                start,
                text,
                locations,
            );
            self.move_handle(
                &handle,
                TextHandlePosition::SELECTION_END,
                end,
                text,
                locations,
            );
        } else {
            self.move_handle(
                &handle,
                TextHandlePosition::Cursor,
                locations.cursor,
                text,
                locations,
            );
        }
        Ok(())
    }

    /// gtk_entry_move_handle: a handle that is not dragged hides once it leaves the text area.
    fn move_handle(
        &self,
        handle: &crate::text_handle::TextHandle,
        position: crate::text_handle::TextHandlePosition,
        x: i32,
        text: GdkRectangle,
        locations: EntryCursorLocations,
    ) {
        if !handle.get_is_dragged(position) && (x < 0 || x > text.width) {
            handle.set_visible(position, false);
            return;
        }
        handle.set_visible(position, true);
        handle.set_position(
            position,
            GdkRectangle {
                x: x.saturating_add(text.x),
                y: text.y,
                width: 1,
                height: text.height,
            },
        );
        handle.set_direction(position, locations.direction);
        if let Some(error) = handle.take_error() {
            self.keep_interaction(Err(self.touch_error(error)));
        }
    }

    fn cursor_locations(&self) -> Result<EntryCursorLocations, EntryError> {
        EntryRenderer::new(self.clone(), true)
            .and_then(|renderer| renderer.cursor_locations())
            .map_err(|error| {
                self.inner.render_error.replace(Some(error));
                EntryError::AllocationGeometryUnavailable
            })
    }

    /// gtk_entry_handle_dragged: the cursor handle moves the cursor; a selection handle moves its
    /// end, keeping at least one character selected. The magnifier follows the handle.
    fn handle_dragged(&self, drag: &crate::text_handle::TextHandleDrag) -> Result<(), EntryError> {
        use crate::text_handle::{TextHandleMode, TextHandlePosition};
        self.selection_bubble_unset()?;
        let Some(handle) = self.text_handle() else {
            return Ok(());
        };
        let mode = handle.get_mode();
        let model = self.editable();
        let current = model.snapshot();
        let length = current.character_count;
        let (mut cursor, mut bound) = (current.cursor, current.selection_anchor);
        let position = self.hit_test(f64::from(drag.x))?.position.min(length);
        let cursor_is_max = mode == TextHandleMode::Cursor || cursor >= bound;
        if drag.position == TextHandlePosition::SELECTION_END {
            let mut value = position;
            if mode == TextHandleMode::Selection {
                let minimum = if cursor_is_max { bound } else { cursor };
                value = value.max(minimum + 1).min(length);
            }
            if cursor_is_max {
                cursor = value;
            } else {
                bound = value;
            }
        } else if mode == TextHandleMode::Selection {
            let maximum = if cursor_is_max { cursor } else { bound };
            let value = position.min(maximum.saturating_sub(1));
            if cursor_is_max {
                bound = value;
            } else {
                cursor = value;
            }
        }
        if cursor != current.cursor || bound != current.selection_anchor {
            let pointer = &self.inner.pointer;
            if mode == TextHandleMode::Cursor {
                pointer.cursor_handle_dragged.set(true);
                model.set_position(Some(cursor));
            } else {
                pointer.selection_handle_dragged.set(true);
                model.select_region(bound, Some(cursor));
            }
            self.update_handles(mode)?;
        }
        self.show_magnifier(drag.x)
    }

    /// gtk_entry_handle_drag_finished: an undragged handle tapped within the double-click time of
    /// placing the cursor selects the word, otherwise shows the selection bubble.
    fn handle_drag_finished(&self) -> Result<(), EntryError> {
        let pointer = &self.inner.pointer;
        if !pointer.cursor_handle_dragged.get() && !pointer.selection_handle_dragged.get() {
            let double_click = self.widget().setting_integer(
                "gtk-double-click-time",
                i64::from(crate::settings::DEFAULT_DOUBLE_CLICK_MILLISECONDS),
            );
            let limit = std::time::Duration::from_millis(u64::try_from(double_click).unwrap_or(0));
            let recent = pointer
                .handle_place_time
                .get()
                .is_some_and(|placed| placed.elapsed() < limit);
            if recent {
                self.select_word()?;
                self.update_handles(crate::text_handle::TextHandleMode::Selection)?;
            } else {
                self.selection_bubble_set();
            }
        }
        self.hide_magnifier()
    }

    /// gtk_entry_ensure_magnifier: a non-modal "magnifier" Popover holding a 100x60 Magnifier of
    /// this Entry at twice the size, inside a 4 pixel border.
    fn ensure_magnifier(
        &self,
    ) -> Result<(crate::popover::Popover, crate::magnifier::Magnifier), EntryError> {
        if let Some(pair) = self.inner.pointer.magnifier.borrow().clone() {
            return Ok(pair);
        }
        let magnifier = crate::magnifier::Magnifier::new(&self.widget())
            .map_err(|error| self.touch_error(error))?;
        let widget = magnifier.widget();
        widget
            .set_size_request(ENTRY_MAGNIFIER_WIDTH, ENTRY_MAGNIFIER_HEIGHT)
            .map_err(|error| self.touch_error(error))?;
        widget
            .set_margins(crate::widget_layout::WidgetMargins {
                left: ENTRY_MAGNIFIER_BORDER,
                right: ENTRY_MAGNIFIER_BORDER,
                top: ENTRY_MAGNIFIER_BORDER,
                bottom: ENTRY_MAGNIFIER_BORDER,
            })
            .map_err(|error| self.touch_error(error))?;
        magnifier
            .set_magnification(ENTRY_MAGNIFICATION)
            .map_err(|error| self.touch_error(error))?;
        widget.show()?;
        let popover = crate::popover::Popover::new(Some(&self.widget()))
            .map_err(|error| self.touch_error(error))?;
        popover
            .widget()
            .get_style_context()
            .map_err(|error| self.touch_error(error))?
            .add_class(ENTRY_MAGNIFIER_CLASS)
            .map_err(|error| self.touch_error(error))?;
        popover
            .set_modal(false)
            .map_err(|error| self.touch_error(error))?;
        popover
            .set_child(Some(&crate::widget_object::OwnedWidget::new(
                magnifier.clone(),
            )))
            .map_err(|error| self.touch_error(error))?;
        let pair = (popover, magnifier);
        self.inner.pointer.magnifier.replace(Some(pair.clone()));
        Ok(pair)
    }

    /// gtk_entry_show_magnifier: the magnifier centers the text-area middle at x and points at it.
    fn show_magnifier(&self, x: i32) -> Result<(), EntryError> {
        let (popover, magnifier) = self.ensure_magnifier()?;
        let text = self.get_text_area()?;
        let rectangle = GdkRectangle {
            x,
            y: text.y,
            width: 1,
            height: text.height,
        };
        magnifier
            .set_coords(
                f64::from(rectangle.x),
                f64::from(rectangle.y + rectangle.height / HALF_EXTENT),
            )
            .map_err(|error| self.touch_error(error))?;
        popover
            .set_pointing_to(Some(rectangle))
            .map_err(|error| self.touch_error(error))?;
        popover.popup().map_err(|error| self.touch_error(error))
    }

    fn hide_magnifier(&self) -> Result<(), EntryError> {
        let popover = self
            .inner
            .pointer
            .magnifier
            .borrow()
            .as_ref()
            .map(|(popover, _)| popover.clone());
        if let Some(popover) = popover {
            popover.popdown().map_err(|error| self.touch_error(error))?;
        }
        Ok(())
    }

    /// gtk_entry_selection_bubble_popup_set: the bubble shows after a short delay on the Entry's
    /// runtime, at once without one.
    fn selection_bubble_set(&self) {
        let Some(service) = self.timing_service() else {
            let result = self.show_selection_bubble();
            self.keep_interaction(result);
            return;
        };
        let weak = self.downgrade();
        let scheduled = service.timeout(ENTRY_BUBBLE_DELAY_MS, move || {
            if let Some(entry) = weak.upgrade() {
                let result = entry.show_selection_bubble();
                entry.keep_interaction(result);
            }
        });
        match scheduled {
            Ok(timer) => drop(self.inner.pointer.bubble_timer.replace(Some(timer))),
            Err(error) => self.keep_interaction(Err(self.touch_error(error))),
        }
    }

    /// gtk_entry_selection_bubble_popup_unset: hides the bubble and cancels a pending one.
    fn selection_bubble_unset(&self) -> Result<(), EntryError> {
        drop(self.inner.pointer.bubble_timer.take());
        let bubble = self.inner.pointer.bubble.borrow().clone();
        if let Some(bubble) = bubble {
            bubble.widget().hide()?;
        }
        Ok(())
    }

    fn selection_bubble_visible(&self) -> bool {
        self.inner
            .pointer
            .bubble
            .borrow()
            .as_ref()
            .is_some_and(|bubble| bubble.widget().is_visible())
    }

    /// gtk_entry_selection_bubble_popup_show: a fresh non-modal "touch-selection" Popover below
    /// the cursor or selection with the Select all, Cut, Copy and Paste buttons that apply.
    fn show_selection_bubble(&self) -> Result<(), EntryError> {
        use crate::box_layout::BoxOrientation;
        drop(self.inner.pointer.bubble_timer.take());
        let model = self.editable();
        let bounds = model.get_selection_bounds();
        let editable = model.get_editable();
        if !bounds.selected && !editable {
            return Ok(());
        }
        if let Some(old) = self.inner.pointer.bubble.take() {
            old.widget().destroy();
        }
        let popover = crate::popover::Popover::new(Some(&self.widget()))
            .map_err(|error| self.touch_error(error))?;
        popover
            .widget()
            .get_style_context()
            .map_err(|error| self.touch_error(error))?
            .add_class(ENTRY_TOUCH_SELECTION_CLASS)
            .map_err(|error| self.touch_error(error))?;
        popover
            .set_position(crate::popover::PopoverPosition::Bottom)
            .map_err(|error| self.touch_error(error))?;
        popover
            .set_modal(false)
            .map_err(|error| self.touch_error(error))?;
        let weak = self.downgrade();
        popover
            .widget()
            .connect_notify(Some("visible"), move |event| {
                if let Some(entry) = weak.upgrade() {
                    entry.show_or_hide_handles(event.widget.is_visible());
                }
            });
        let content =
            crate::widget_box::WidgetBox::new(BoxOrientation::Vertical, ENTRY_BUBBLE_SPACING);
        content
            .widget()
            .set_margins(crate::widget_layout::WidgetMargins {
                left: ENTRY_BUBBLE_MARGIN,
                right: ENTRY_BUBBLE_MARGIN,
                top: ENTRY_BUBBLE_MARGIN,
                bottom: ENTRY_BUBBLE_MARGIN,
            })
            .map_err(|error| self.touch_error(error))?;
        content.widget().show()?;
        let toolbar =
            crate::widget_box::WidgetBox::new(BoxOrientation::Horizontal, ENTRY_BUBBLE_SPACING);
        toolbar.widget().show()?;
        popover
            .set_child(Some(&crate::widget_object::OwnedWidget::new(
                content.clone(),
            )))
            .map_err(|error| self.touch_error(error))?;
        content
            .add(crate::widget_object::OwnedWidget::new(toolbar.clone()))
            .map_err(|error| self.touch_error(error))?;
        let text = model.text();
        let length = model.length();
        // GTK compares the selection end with the byte length of the text.
        let all_selected = bounds.bounds.start == 0 && bounds.bounds.end == text.len();
        let visible = self.get_visibility();
        let mut actions = Vec::new();
        if !all_selected && length > 0 {
            actions.push(EntryBubbleAction::SelectAll);
        }
        if editable && bounds.selected && visible {
            actions.push(EntryBubbleAction::Cut);
        }
        if bounds.selected && visible {
            actions.push(EntryBubbleAction::Copy);
        }
        if editable {
            actions.push(EntryBubbleAction::Paste);
        }
        let translations = crate::localization::TranslationContext::new();
        for action in actions {
            self.append_bubble_action(&toolbar, action, &translations)?;
        }
        if self.get_populate_all() {
            self.emit_popup_population(
                &crate::widget_object::OwnedWidget::new(content.clone()),
                Some(EntryPopupKind::Touch),
            )?;
        }
        let area = self.get_text_area()?;
        let locations = self.cursor_locations()?;
        let start_x = locations.cursor.clamp(0, area.width.max(0));
        let mut rectangle = GdkRectangle {
            x: area.x + start_x,
            y: area.y,
            width: 0,
            height: area.height,
        };
        if bounds.selected {
            let end_x = locations.bound.clamp(0, area.width.max(0));
            rectangle.x = area.x + start_x.min(end_x);
            rectangle.width = (end_x - start_x).abs();
        }
        rectangle.x -= ENTRY_BUBBLE_POINTING_PADDING;
        rectangle.y -= ENTRY_BUBBLE_POINTING_PADDING;
        rectangle.width += HALF_EXTENT * ENTRY_BUBBLE_POINTING_PADDING;
        rectangle.height += HALF_EXTENT * ENTRY_BUBBLE_POINTING_PADDING;
        popover
            .set_pointing_to(Some(rectangle))
            .map_err(|error| self.touch_error(error))?;
        self.inner.pointer.bubble.replace(Some(popover.clone()));
        popover.widget().show()?;
        Ok(())
    }

    /// append_bubble_action: a menu-size symbolic image button without focus-on-click, its label
    /// as tooltip; clicking hides the bubble and runs the action.
    fn append_bubble_action(
        &self,
        toolbar: &crate::widget_box::WidgetBox,
        action: EntryBubbleAction,
        translations: &crate::localization::TranslationContext,
    ) -> Result<(), EntryError> {
        let image = crate::image::Image::new();
        image
            .set_from_icon_name(Some(action.icon()), crate::icon_set::IconSize::MENU)
            .map_err(|error| self.touch_error(error))?;
        image.widget().show()?;
        let button = Button::new_empty();
        button.set_image(Some(&image))?;
        button.set_focus_on_click(false)?;
        let label = translations
            .translate(
                Some(crate::localization::GTK_COMPAT_TRANSLATION_DOMAIN),
                action.label(),
            )
            .unwrap_or_else(|_| action.label().to_owned());
        button.widget().set_tooltip_text(Some(&label))?;
        button
            .widget()
            .get_style_context()
            .map_err(|error| self.touch_error(error))?
            .add_class(ENTRY_IMAGE_BUTTON_CLASS)
            .map_err(|error| self.touch_error(error))?;
        let weak = self.downgrade();
        button.connect_clicked(move |_| {
            if let Some(entry) = weak.upgrade() {
                let result = entry.activate_bubble_action(action);
                entry.keep_interaction(result);
            }
        })?;
        button.widget().show()?;
        toolbar
            .add(crate::widget_object::OwnedWidget::new(button))
            .map_err(|error| self.touch_error(error))?;
        Ok(())
    }

    // activate_bubble_cb: hide the bubble, then select all or emit the clipboard signal.
    fn activate_bubble_action(&self, action: EntryBubbleAction) -> Result<(), EntryError> {
        let bubble = self.inner.pointer.bubble.borrow().clone();
        if let Some(bubble) = bubble {
            bubble.widget().hide()?;
        }
        match action {
            EntryBubbleAction::SelectAll => self.select_all(),
            EntryBubbleAction::Cut => self.cut_clipboard(),
            EntryBubbleAction::Copy => self.copy_clipboard(),
            EntryBubbleAction::Paste => self.paste_clipboard(),
        }
    }

    /// show_or_hide_handles: the touch handles hide while the bubble is visible.
    fn show_or_hide_handles(&self, bubble_visible: bool) {
        use crate::text_handle::{TextHandleMode, TextHandlePosition};
        let Some(handle) = self.text_handle() else {
            return;
        };
        match handle.get_mode() {
            TextHandleMode::Cursor => {
                handle.set_visible(TextHandlePosition::Cursor, !bubble_visible)
            }
            TextHandleMode::Selection => {
                handle.set_visible(TextHandlePosition::SelectionStart, !bubble_visible);
                handle.set_visible(TextHandlePosition::SELECTION_END, !bubble_visible);
            }
            TextHandleMode::None => {}
        }
    }

    /// Key presses and focus loss pop the bubble down and clear the handle mode.
    fn dismiss_touch_selection(&self) {
        let result = self.selection_bubble_unset();
        self.keep_interaction(result);
        self.set_handle_mode(crate::text_handle::TextHandleMode::None);
    }

    fn release_touch_selection(&self) {
        drop(self.inner.pointer.bubble_timer.take());
        if let Some(bubble) = self.inner.pointer.bubble.take() {
            bubble.widget().destroy();
        }
        if let Some((popover, magnifier)) = self.inner.pointer.magnifier.take() {
            popover.widget().destroy();
            magnifier.widget().destroy();
        }
        drop(self.inner.pointer.text_handle.take());
    }
}

/// gtk_entry_get_cursor_locations for the standard cursor and the selection bound, minus the
/// scroll offset (text-area x), with the resolved layout direction.
#[derive(Clone, Copy, Debug)]
struct EntryCursorLocations {
    cursor: i32,
    bound: i32,
    direction: WidgetLayoutDirection,
}

const ENTRY_BINDING_SET: &str = "GtkEntry";

/// GtkMovementStep values in GTK enum order with their nicks.
const ENTRY_MOVEMENT_NICKS: [(EntryMovementStep, &str); 10] = [
    (EntryMovementStep::LogicalPositions, "logical-positions"),
    (EntryMovementStep::VisualPositions, "visual-positions"),
    (EntryMovementStep::Words, "words"),
    (EntryMovementStep::DisplayLines, "display-lines"),
    (EntryMovementStep::DisplayLineEnds, "display-line-ends"),
    (EntryMovementStep::Paragraphs, "paragraphs"),
    (EntryMovementStep::ParagraphEnds, "paragraph-ends"),
    (EntryMovementStep::Pages, "pages"),
    (EntryMovementStep::BufferEnds, "buffer-ends"),
    (EntryMovementStep::HorizontalPages, "horizontal-pages"),
];

/// GtkDeleteType values in GTK enum order with their nicks.
const ENTRY_DELETE_NICKS: [(EntryDeleteType, &str); 8] = [
    (EntryDeleteType::Characters, "chars"),
    (EntryDeleteType::WordEnds, "word-ends"),
    (EntryDeleteType::Words, "words"),
    (EntryDeleteType::DisplayLines, "display-lines"),
    (EntryDeleteType::DisplayLineEnds, "display-line-ends"),
    (EntryDeleteType::ParagraphEnds, "paragraph-ends"),
    (EntryDeleteType::Paragraphs, "paragraphs"),
    (EntryDeleteType::Whitespace, "whitespace"),
];

const NO_MODIFIER: u32 = 0;
const CONTROL: u32 = crate::accelerator::ACCEL_CONTROL;
const SHIFT: u32 = crate::accelerator::ACCEL_SHIFT;

/// gtk_entry_class_init move bindings; each also binds its Shift variant extending the selection.
const ENTRY_MOVE_BINDINGS: [(&str, u32, EntryMovementStep, i64); 16] = [
    ("Right", NO_MODIFIER, EntryMovementStep::VisualPositions, 1),
    ("Left", NO_MODIFIER, EntryMovementStep::VisualPositions, -1),
    (
        "KP_Right",
        NO_MODIFIER,
        EntryMovementStep::VisualPositions,
        1,
    ),
    (
        "KP_Left",
        NO_MODIFIER,
        EntryMovementStep::VisualPositions,
        -1,
    ),
    ("Right", CONTROL, EntryMovementStep::Words, 1),
    ("Left", CONTROL, EntryMovementStep::Words, -1),
    ("KP_Right", CONTROL, EntryMovementStep::Words, 1),
    ("KP_Left", CONTROL, EntryMovementStep::Words, -1),
    ("Home", NO_MODIFIER, EntryMovementStep::DisplayLineEnds, -1),
    ("End", NO_MODIFIER, EntryMovementStep::DisplayLineEnds, 1),
    (
        "KP_Home",
        NO_MODIFIER,
        EntryMovementStep::DisplayLineEnds,
        -1,
    ),
    ("KP_End", NO_MODIFIER, EntryMovementStep::DisplayLineEnds, 1),
    ("Home", CONTROL, EntryMovementStep::BufferEnds, -1),
    ("End", CONTROL, EntryMovementStep::BufferEnds, 1),
    ("KP_Home", CONTROL, EntryMovementStep::BufferEnds, -1),
    ("KP_End", CONTROL, EntryMovementStep::BufferEnds, 1),
];

/// Argument-free action bindings: activation, backspace, clipboard, overwrite and emoji.
const ENTRY_ACTION_BINDINGS: [(&str, u32, &str); 19] = [
    ("Return", NO_MODIFIER, "activate"),
    ("ISO_Enter", NO_MODIFIER, "activate"),
    ("KP_Enter", NO_MODIFIER, "activate"),
    ("BackSpace", NO_MODIFIER, "backspace"),
    ("BackSpace", SHIFT, "backspace"),
    ("x", CONTROL, "cut-clipboard"),
    ("c", CONTROL, "copy-clipboard"),
    ("v", CONTROL, "paste-clipboard"),
    ("Delete", SHIFT, "cut-clipboard"),
    ("Insert", CONTROL, "copy-clipboard"),
    ("Insert", SHIFT, "paste-clipboard"),
    ("KP_Delete", SHIFT, "cut-clipboard"),
    ("KP_Insert", CONTROL, "copy-clipboard"),
    ("KP_Insert", SHIFT, "paste-clipboard"),
    ("Insert", NO_MODIFIER, "toggle-overwrite"),
    ("KP_Insert", NO_MODIFIER, "toggle-overwrite"),
    ("period", CONTROL, "insert-emoji"),
    ("semicolon", CONTROL, "insert-emoji"),
    ("a", CONTROL | SHIFT, "unselect-all"),
];

/// delete-from-cursor bindings with their GtkDeleteType and count.
const ENTRY_DELETE_BINDINGS: [(&str, u32, EntryDeleteType, i64); 5] = [
    ("Delete", NO_MODIFIER, EntryDeleteType::Characters, 1),
    ("KP_Delete", NO_MODIFIER, EntryDeleteType::Characters, 1),
    ("Delete", CONTROL, EntryDeleteType::WordEnds, 1),
    ("KP_Delete", CONTROL, EntryDeleteType::WordEnds, 1),
    ("BackSpace", CONTROL, EntryDeleteType::WordEnds, -1),
];

/// An enum argument given as its index, nick or GTK value name.
fn binding_enum<T: Copy>(
    table: &[(T, &str)],
    prefix: &str,
    argument: &crate::accelerator::BindingArgument,
) -> Option<T> {
    use crate::accelerator::BindingArgument as Argument;
    match argument {
        Argument::Integer(index) => table
            .get(usize::try_from(*index).ok()?)
            .map(|(value, _)| *value),
        Argument::Identifier(name) | Argument::String(name) => {
            let nick = match name.strip_prefix(prefix) {
                Some(rest) => rest.to_ascii_lowercase().replace('_', "-"),
                None => name.clone(),
            };
            table
                .iter()
                .find(|(_, candidate)| *candidate == nick)
                .map(|(value, _)| *value)
        }
        _ => None,
    }
}

struct EntryBindingTarget(WeakEntry);

impl crate::accelerator::BindingTarget for EntryBindingTarget {
    fn emit_binding_action(
        &self,
        signal: &crate::accelerator::BindingSignal,
    ) -> Result<bool, crate::accelerator::BindingError> {
        let entry = self
            .0
            .upgrade()
            .ok_or(crate::accelerator::BindingError::Destroyed)?;
        Ok(match entry.emit_binding_signal(signal) {
            Some(result) => {
                entry.record(result);
                true
            }
            None => false,
        })
    }

    fn binding_sets(&self) -> Vec<String> {
        vec![ENTRY_BINDING_SET.to_owned()]
    }
}

impl Entry {
    /// Install the GtkEntry class binding set for this Entry's key handling.
    fn install_key_bindings(&self) -> Result<(), EntryError> {
        use crate::accelerator::BindingArgument as Argument;
        let registry = crate::accelerator::BindingRegistry::new(
            crate::accelerator::AcceleratorPolicy::default(),
        );
        let set = registry
            .new_set(ENTRY_BINDING_SET)
            .map_err(|_| EntryError::InvalidProperty)?;
        let key = crate::keysym::keyval_from_name;
        let movement = |step: EntryMovementStep, count: i64, extend: bool| {
            let nick = ENTRY_MOVEMENT_NICKS
                .iter()
                .find(|(candidate, _)| *candidate == step)
                .map_or("", |(_, nick)| nick);
            [
                Argument::Identifier(nick.to_owned()),
                Argument::Integer(count),
                Argument::Boolean(extend),
            ]
        };
        for (name, modifiers, step, count) in ENTRY_MOVE_BINDINGS {
            set.add_signal(
                key(name),
                modifiers,
                "move-cursor",
                &movement(step, count, false),
            );
            set.add_signal(
                key(name),
                modifiers | SHIFT,
                "move-cursor",
                &movement(step, count, true),
            );
        }
        for name in ["a", "slash"] {
            let buffer = EntryMovementStep::BufferEnds;
            set.add_signal(
                key(name),
                CONTROL,
                "move-cursor",
                &movement(buffer, -1, false),
            );
            set.add_signal(
                key(name),
                CONTROL,
                "move-cursor",
                &movement(buffer, 1, true),
            );
        }
        let unselect = movement(EntryMovementStep::VisualPositions, 0, false);
        set.add_signal(key("backslash"), CONTROL, "move-cursor", &unselect);
        for (name, modifiers, signal) in ENTRY_ACTION_BINDINGS {
            match signal {
                "unselect-all" => set.add_signal(key(name), modifiers, "move-cursor", &unselect),
                _ => set.add_signal(key(name), modifiers, signal, &[]),
            }
        }
        for (name, modifiers, kind, count) in ENTRY_DELETE_BINDINGS {
            let nick = ENTRY_DELETE_NICKS
                .iter()
                .find(|(candidate, _)| *candidate == kind)
                .map_or("", |(_, nick)| nick);
            set.add_signal(
                key(name),
                modifiers,
                "delete-from-cursor",
                &[
                    Argument::Identifier(nick.to_owned()),
                    Argument::Integer(count),
                ],
            );
        }
        let target: Rc<dyn crate::accelerator::BindingTarget> =
            Rc::new(EntryBindingTarget(self.downgrade()));
        Ok(self.widget().set_key_bindings(Some((registry, target)))?)
    }

    /// Emit a bound action signal by name. None marks a name or argument list that is not an
    /// Entry action, so the binding lookup continues as for an unmatched GTK signal.
    fn emit_binding_signal(
        &self,
        signal: &crate::accelerator::BindingSignal,
    ) -> Option<Result<(), EntryError>> {
        use crate::accelerator::BindingArgument as Argument;
        let integer = |argument: &Argument| match argument {
            Argument::Integer(value) => i32::try_from(*value).ok(),
            _ => None,
        };
        let boolean = |argument: &Argument| match argument {
            Argument::Boolean(value) => Some(*value),
            Argument::Integer(value) => Some(*value != 0),
            _ => None,
        };
        Some(match (signal.name.as_str(), signal.arguments.as_slice()) {
            ("move-cursor", [step, count, extend]) => self.move_cursor_action(
                binding_enum(&ENTRY_MOVEMENT_NICKS, "GTK_MOVEMENT_", step)?,
                integer(count)?,
                boolean(extend)?,
                self.widget().direction(),
            ),
            ("delete-from-cursor", [kind, count]) => self.delete_from_cursor(
                binding_enum(&ENTRY_DELETE_NICKS, "GTK_DELETE_", kind)?,
                integer(count)?,
            ),
            ("insert-at-cursor", [Argument::String(text)]) => self.insert_at_cursor(text),
            ("backspace", []) => self.backspace(),
            ("activate", []) => self.activate(),
            ("cut-clipboard", []) => self.cut_clipboard(),
            ("copy-clipboard", []) => self.copy_clipboard(),
            ("paste-clipboard", []) => self.paste_clipboard(),
            ("toggle-overwrite", []) => self.toggle_overwrite(),
            ("insert-emoji", []) => self.insert_emoji(),
            _ => return None,
        })
    }
}
