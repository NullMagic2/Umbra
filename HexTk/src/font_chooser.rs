//! Module: hex_toolkit.font_chooser
//! Purpose: Own explicit font catalogs, chooser rows and picker controls.
//! Created: 2026-10-27
//! Architecture: Caller-admitted Rust Font assets replace native font-map discovery. The chooser
//! template stacks a searchable TreeView list page and a tweak page whose feature rows follow
//! the font's GSUB/GPOS tags; shaped DrawingAreas preview. FontSelection drives legacy lists.
//! FontButton reuses its caption Label and one retained CSS provider.
//! References: GTK3.24.52 gtkfontchooser.c, gtkfontchooserwidget.c, gtkfontbutton.c
//! and gtkfontsel.c; GTK contributors, LGPL-2.0-or-later. No legacy bindings.

use crate::action::{WidgetActionGroup, WidgetActionParameter, WidgetActionState};
use crate::adjustment::Adjustment;
use crate::box_layout::BoxOrientation;
use crate::check_button::CheckButton;
use crate::color::{ProfiledColor, RgbProfile};
use crate::drawing_area::{DrawingArea, DrawingAreaDrawControl, DrawingAreaError};
use crate::entry::Entry;
use crate::font::Font;
use crate::grid::{Grid, GridAttachment};
use crate::radio_button::RadioButton;
use crate::scale::{Scale, ScalePosition};
use crate::scrolled_window::ScrolledWindow;
use crate::search_entry::SearchEntry;
use crate::signal::{HandlerId, Signal};
use crate::spin_button::SpinButton;
use crate::stack::Stack;
use crate::text_attributes::{
    TEXT_FONT_SCALE, TextAttributeError, TextAttributeKey, TextFontDescription,
    TextFontDescriptionValue,
};
use crate::text_run::{
    MissingGlyphPolicy, ShapedTextRun, ShapedTextRunOptions, TextShapeDirection, TextShapeFeature,
    TextShapingConfig,
};
use crate::vector_path::{FlattenOptions, PathPoint};
use crate::widget::{Button, Label, WidgetChange, WidgetError, WidgetState};
use crate::widget_box::WidgetBox;
use crate::widget_layout::{WidgetAlignment, WidgetLayoutAxis};
use crate::widget_object::{OwnedWidget, WidgetObject};
use crate::window::Window;
use std::cell::{Cell, RefCell};
use std::fmt;
use std::ops::Deref;
use std::rc::{Rc, Weak};
use std::sync::Arc;

pub const MIN_FONT_CHOOSER_SIZE: f64 = 1.0;
pub const MAX_FONT_CHOOSER_SIZE: f64 = (i32::MAX / TEXT_FONT_SCALE) as f64;
pub const DEFAULT_FONT_CHOOSER_SIZE: f64 = 10.0;
pub const DEFAULT_FONT_BUTTON_SIZE: f64 = 12.0;
pub const DEFAULT_FONT_PREVIEW_TEXT: &str = "The quick brown fox jumps over the lazy dog.";
const FONT_POINTS_PER_INCH: f64 = 72.0;
const DEFAULT_FONT_PREVIEW_DPI: f64 = 96.0;
const FONT_SIZE_STEP: f64 = 1.0;
const FONT_SIZE_PAGE_STEP: f64 = 10.0;
const MAX_FONT_DESCRIPTION_WEIGHT: i32 = 1000;
const FONT_STYLE_MISMATCH_SCORE: u32 = MAX_FONT_DESCRIPTION_WEIGHT as u32 + 1;
const FONT_PREVIEW_MARGIN: f64 = 4.0;
const FONT_PREVIEW_REJECTION: u64 = 1;
const FONT_BUTTON_STYLE_PRIORITY: u32 = 600;
// Pinned FontButton serialization folds semilight/book/ultraheavy into the
// corresponding CSS buckets; unrecognized raw Pango weights emit no rule.
const FONT_BUTTON_CSS_WEIGHTS: &[(i32, i32)] = &[
    (100, 100),
    (200, 200),
    (300, 300),
    (350, 300),
    (380, 400),
    (400, 400),
    (500, 500),
    (600, 600),
    (700, 700),
    (800, 800),
    (900, 900),
    (1000, 900),
];
const FONT_FACE_FIELDS: [TextAttributeKey; 5] = [
    TextAttributeKey::Family,
    TextAttributeKey::Style,
    TextAttributeKey::Variant,
    TextAttributeKey::Weight,
    TextAttributeKey::Stretch,
];
const DEFAULT_FONT_CHOOSER_NAME: &str = "Sans 10";
const DEFAULT_FONT_BUTTON_NAME: &str = "Sans 12";
const FONT_SIZE_CAPTION_DIGITS: i32 = 4;
const FONT_SIZE_CAPTION_MIN_EXPONENT: i32 = -4;
const FONT_SIZE_CAPTION_WIDTH: usize = 2;
const FONT_DIALOG_CANCEL_LABEL: &str = "_Cancel";
const FONT_DIALOG_SELECT_LABEL: &str = "_Select";
const FONT_CHOOSER_GRID_SPACING: u32 = 6;
const FONT_LIST_TITLE_COLUMN: usize = 0;
const FONT_LIST_FONT_COLUMN: usize = 1;
const FONT_LIST_CELL_XPAD: i32 = 20;
const FONT_LIST_CELL_YPAD: i32 = 10;
const FONT_LIST_MIN_WIDTH: i32 = 400;
const FONT_LIST_MIN_HEIGHT: i32 = 300;
const FONT_SEARCH_PLACEHOLDER: &str = "Search font name";
const FONT_EMPTY_ICON: &str = "edit-find-symbolic";
const FONT_EMPTY_ICON_PIXELS: i32 = 72;
const FONT_EMPTY_MARKUP: &str = "<b><big>No Fonts Found</big></b>";
const FONT_DIM_STYLE_CLASS: &str = "dim-label";
const FONT_PAGE_LIST: &str = "list";
const FONT_PAGE_EMPTY: &str = "empty";
const FONT_PAGE_TWEAKS: &str = "tweaks";
const FONT_SIZE_LABEL: &str = "Size";
const FONT_TWEAK_SPACING: i16 = 12;
const FONT_TWEAK_MARGIN: i16 = 12;
const FONT_FEATURE_TITLE_MARGIN: i16 = 10;
const FONT_FEATURE_ROW_SPACING: i16 = 10;
// gtk_font_chooser_widget_update_marks: the slider range and marks for fonts without sizes.
const FONT_SLIDER_SIZES: &[i32] = &[6, 8, 9, 10, 11, 12, 13, 14, 16, 20, 24, 36, 48, 72];

#[derive(Debug)]
pub enum FontChooserError {
    Widget(WidgetError),
    Font(crate::font::FontError),
    Description(TextAttributeError),
    InvalidText,
    InvalidDescription,
    InvalidLanguage,
    NoFont,
    Unsupported,
    ReadOnly,
    Body(FontChooserBodyError),
}

impl fmt::Display for FontChooserError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "font chooser: {self:?}")
    }
}

impl std::error::Error for FontChooserError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error),
            Self::Font(error) => Some(error),
            Self::Description(error) => Some(error),
            Self::Body(error) => Some(error.error()),
            _ => None,
        }
    }
}

/// Failure of an owned body widget, dialog or shaping service.
#[derive(Clone)]
pub struct FontChooserBodyError(Rc<dyn std::error::Error>);

impl FontChooserBodyError {
    pub fn error(&self) -> &(dyn std::error::Error + 'static) {
        self.0.as_ref()
    }
}

impl fmt::Debug for FontChooserBodyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.error(), formatter)
    }
}

impl fmt::Display for FontChooserBodyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self.error(), formatter)
    }
}

impl std::error::Error for FontChooserBodyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.error())
    }
}

impl From<WidgetError> for FontChooserError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<TextAttributeError> for FontChooserError {
    fn from(error: TextAttributeError) -> Self {
        Self::Description(error)
    }
}

fn body_error(error: impl std::error::Error + 'static) -> FontChooserError {
    FontChooserError::Body(FontChooserBodyError(Rc::new(error)))
}

fn valid_text(text: &str) -> Result<(), FontChooserError> {
    if text.contains('\0') {
        Err(FontChooserError::InvalidText)
    } else {
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FontFamily {
    name: String,
}

impl FontFamily {
    pub fn name(&self) -> &str {
        &self.name
    }
}

#[derive(Clone)]
pub struct FontFace {
    family: FontFamily,
    name: String,
    description: TextFontDescription,
    font: FaceFont,
}

/// A face's font: loaded, or an installed face loaded on first use that draws with the
/// substitute (the default sans font) once its file no longer admits.
#[derive(Clone)]
enum FaceFont {
    Loaded(Arc<Font>),
    Installed {
        index: &'static crate::system_fonts::SystemFontIndex,
        face: usize,
        substitute: Arc<Font>,
    },
}

/// Style distance of a candidate face from a wanted description, as the map ranks faces: a style
/// or stretch mismatch outweighs any weight difference.
pub(crate) fn style_distance(candidate: &TextFontDescription, wanted: &TextFontDescription) -> u32 {
    u32::from(candidate.style != wanted.style) * FONT_STYLE_MISMATCH_SCORE
        + candidate.weight.abs_diff(wanted.weight)
        + u32::from(candidate.stretch != wanted.stretch) * FONT_STYLE_MISMATCH_SCORE
}

impl FontFace {
    pub fn new(
        font: Arc<Font>,
        description: TextFontDescription,
        name: &str,
    ) -> Result<Self, FontChooserError> {
        Self::with_font(FaceFont::Loaded(font), description, name)
    }

    pub(crate) fn installed(
        index: &'static crate::system_fonts::SystemFontIndex,
        face: usize,
        substitute: Arc<Font>,
        description: TextFontDescription,
        name: &str,
    ) -> Result<Self, FontChooserError> {
        let font = FaceFont::Installed {
            index,
            face,
            substitute,
        };
        Self::with_font(font, description, name)
    }

    fn with_font(
        font: FaceFont,
        description: TextFontDescription,
        name: &str,
    ) -> Result<Self, FontChooserError> {
        valid_text(name)?;
        let description = TextFontDescriptionValue::from_description(description)?.description;
        if !(0..=MAX_FONT_DESCRIPTION_WEIGHT).contains(&description.weight) {
            return Err(FontChooserError::InvalidDescription);
        }
        let family = description
            .family
            .as_ref()
            .filter(|family| !family.is_empty())
            .ok_or(FontChooserError::InvalidDescription)?;
        valid_text(family)?;
        Ok(Self {
            family: FontFamily {
                name: family.clone(),
            },
            name: name.to_owned(),
            description,
            font,
        })
    }

    /// Build a selectable face from one OpenType naming locale: family/subfamily come from that
    /// font and locale; style, weight, stretch, size are caller-supplied.
    pub fn from_named_font(
        font: Arc<Font>,
        mut description: TextFontDescription,
        platform: u16,
        encoding: u16,
        language: &crate::font::FontNameLanguage,
    ) -> Result<Self, FontChooserError> {
        use crate::font::{
            FONT_NAME_ID_FAMILY, FONT_NAME_ID_SUBFAMILY, FONT_NAME_ID_TYPOGRAPHIC_FAMILY,
            FONT_NAME_ID_TYPOGRAPHIC_SUBFAMILY, FontNameLanguage,
        };
        if matches!(language, FontNameLanguage::UnknownTag(_)) {
            return Err(FontChooserError::NoFont);
        }
        let records = font.name_records().map_err(FontChooserError::Font)?;
        let find = |id| {
            records
                .iter()
                .find(|record| {
                    record.platform == platform
                        && record.encoding == encoding
                        && &record.language == language
                        && record.name_id == id
                        && record.text.as_ref().is_some_and(|text| !text.is_empty())
                })
                .and_then(|record| record.text.as_deref())
        };
        let family = find(FONT_NAME_ID_TYPOGRAPHIC_FAMILY)
            .or_else(|| find(FONT_NAME_ID_FAMILY))
            .ok_or(FontChooserError::NoFont)?;
        let subfamily = find(FONT_NAME_ID_TYPOGRAPHIC_SUBFAMILY)
            .or_else(|| find(FONT_NAME_ID_SUBFAMILY))
            .ok_or(FontChooserError::NoFont)?;
        description.family = Some(family.to_owned());
        Self::new(font, description, subfamily)
    }

    pub fn family(&self) -> &FontFamily {
        &self.family
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn font(&self) -> Arc<Font> {
        match &self.font {
            FaceFont::Loaded(font) => font.clone(),
            FaceFont::Installed {
                index,
                face,
                substitute,
            } => index.face_font(*face).unwrap_or_else(|| substitute.clone()),
        }
    }

    pub(crate) fn style_distance(&self, wanted: &TextFontDescription) -> u32 {
        style_distance(&self.description, wanted)
    }

    pub fn description(&self) -> TextFontDescription {
        self.description.clone()
    }

    fn description_value(&self) -> Result<TextFontDescriptionValue, FontChooserError> {
        Ok(TextFontDescriptionValue::new(
            self.description(),
            &FONT_FACE_FIELDS,
        )?)
    }
}

/// An immutable face catalog. A map built over the installed fonts also finds families it does
/// not list among them and substitutes sans-serif for unknown ones, as fontconfig does.
#[derive(Clone)]
pub struct FontMap(Arc<FontMapCatalog>);

impl FontMap {
    // Stable while any handle to this catalog is alive.
    pub(crate) fn identity(&self) -> usize {
        Arc::as_ptr(&self.0) as usize
    }
}

struct FontMapCatalog {
    faces: Vec<FontFace>,
    installed: Option<&'static crate::system_fonts::SystemFontIndex>,
    families: std::collections::HashMap<String, Vec<usize>>,
}

impl FontMapCatalog {
    // Faces by ASCII-lowercased family name, each list in catalog order.
    fn new(
        faces: Vec<FontFace>,
        installed: Option<&'static crate::system_fonts::SystemFontIndex>,
    ) -> Self {
        let mut families: std::collections::HashMap<String, Vec<usize>> = Default::default();
        for (index, face) in faces.iter().enumerate() {
            families
                .entry(face.family.name.to_ascii_lowercase())
                .or_default()
                .push(index);
        }
        Self {
            faces,
            installed,
            families,
        }
    }

    fn family(&self, name: &str) -> &[usize] {
        let name = name.trim_matches(|character: char| {
            character.is_ascii_whitespace() || character == '\u{b}'
        });
        self.families
            .get(&name.to_ascii_lowercase())
            .map_or(&[], Vec::as_slice)
    }
}

impl fmt::Debug for FontMap {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FontMap")
            .field("faces", &self.0.faces.len())
            .field("installed", &self.0.installed.is_some())
            .finish()
    }
}

impl FontMap {
    pub fn new(faces: Vec<FontFace>) -> Self {
        Self(Arc::new(FontMapCatalog::new(faces, None)))
    }

    /// Put embedded faces first without losing generic families or installed glyph fallback.
    pub fn with_preferred_faces(&self, mut faces: Vec<FontFace>) -> Self {
        faces.extend_from_slice(self.faces());
        Self(Arc::new(FontMapCatalog::new(faces, self.0.installed)))
    }

    pub(crate) fn with_installed(
        faces: Vec<FontFace>,
        installed: &'static crate::system_fonts::SystemFontIndex,
    ) -> Self {
        Self(Arc::new(FontMapCatalog::new(faces, Some(installed))))
    }

    /// The families of the listed faces in catalog order, once each (pango_font_map_list_families);
    /// the installed default map lists every installed family and the generic sans aliases.
    pub fn list_families(&self) -> Vec<FontFamily> {
        let mut seen = std::collections::HashSet::new();
        self.faces()
            .iter()
            .filter(|face| seen.insert(face.family.name.to_ascii_lowercase()))
            .map(|face| face.family.clone())
            .collect()
    }

    /// Per-character fallback for text shaped with this map's fonts: installed maps fall back
    /// to every installed font, as fontconfig sorts them; explicit maps keep their own faces.
    pub fn glyph_fallback(&self) -> Option<crate::text_run::TextFontFallback> {
        self.0
            .installed
            .map(|_| crate::system_fonts::installed_fallback())
    }

    // Chooser selection requires an exact described face. The general map
    // resolver below deliberately remains a separate nearest-face service.
    fn find_chooser_font(
        &self,
        requested: &TextFontDescriptionValue,
    ) -> Result<Option<usize>, FontChooserError> {
        let Some(family) = requested.description.family.as_deref() else {
            return Ok(None);
        };
        for &index in self.0.family(family) {
            let face = &self.faces()[index];
            let mut candidate = face.description_value()?;
            candidate.merge(requested, false);
            if candidate.description.same_font(&requested.description) {
                return Ok(Some(index));
            }
        }
        Ok(None)
    }

    pub fn faces(&self) -> &[FontFace] {
        &self.0.faces
    }

    pub fn same_map(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// First available requested family, nearest style; size is the consumer's policy. An
    /// installed-font map then searches disk and substitutes sans-serif; explicit maps refuse.
    pub fn resolve(&self, description: &TextFontDescription) -> Result<FontFace, FontChooserError> {
        Self::validate_map_description(description)?;
        if let Some(face) = self.resolve_listed(description) {
            return Ok(face);
        }
        let installed = self.0.installed.ok_or(FontChooserError::NoFont)?;
        if let Some(face) = installed.resolve(description) {
            return Ok(face);
        }
        self.resolve_listed(&TextFontDescription {
            family: Some(crate::system_fonts::DEFAULT_SANS_FAMILY.to_owned()),
            ..description.clone()
        })
        .ok_or(FontChooserError::NoFont)
    }

    // The first requested family with listed faces wins; its nearest face, first on ties.
    fn resolve_listed(&self, description: &TextFontDescription) -> Option<FontFace> {
        let nearest = |indices: &mut dyn Iterator<Item = usize>| {
            indices
                .min_by_key(|index| (self.faces()[*index].style_distance(description), *index))
                .map(|index| self.faces()[index].clone())
        };
        match description.family.as_deref() {
            None => nearest(&mut (0..self.faces().len())),
            Some(families) => families
                .split(',')
                .find_map(|family| nearest(&mut self.0.family(family).iter().copied())),
        }
    }

    pub(crate) fn validate_map_description(
        description: &TextFontDescription,
    ) -> Result<(), FontChooserError> {
        if description
            .family
            .as_ref()
            .is_some_and(|name| valid_text(name).is_err())
            || !(0..=MAX_FONT_DESCRIPTION_WEIGHT).contains(&description.weight)
        {
            return Err(FontChooserError::InvalidDescription);
        }
        Ok(())
    }

    /// Requested-family position (None when unrequested) and style distance of one face.
    fn face_rank(&self, description: &TextFontDescription, index: usize) -> (Option<usize>, u32) {
        let face = &self.faces()[index];
        let preference = match description.family.as_deref() {
            None => Some(0),
            Some(families) => families.split(',').position(|family| {
                face.family
                    .name
                    .eq_ignore_ascii_case(family.trim_matches(|character: char| {
                        character.is_ascii_whitespace() || character == '\u{b}'
                    }))
            }),
        };
        (preference, face.style_distance(description))
    }

    // Requested families keep order, unmatched ones follow by style distance and catalog order.
    // Indices borrow this immutable map; faces are not cloned.
    pub(crate) fn ranked_face_indices(
        &self,
        description: &TextFontDescription,
    ) -> Result<Vec<usize>, FontChooserError> {
        Self::validate_map_description(description)?;
        if self.faces().is_empty() {
            return Err(FontChooserError::NoFont);
        }
        if let Some(installed) = self.0.installed {
            return self.ranked_installed(installed, description);
        }
        let mut indices: Vec<usize> = (0..self.faces().len()).collect();
        indices.sort_unstable_by_key(|index| {
            let (preference, distance) = self.face_rank(description, *index);
            (preference.unwrap_or(usize::MAX), distance, *index)
        });
        Ok(indices)
    }
}

impl FontMap {
    // Installed maps rank only the requested families (generic names through their chosen
    // family), then the default sans faces; installed fallback covers other characters.
    fn ranked_installed(
        &self,
        installed: &crate::system_fonts::SystemFontIndex,
        description: &TextFontDescription,
    ) -> Result<Vec<usize>, FontChooserError> {
        let requested = description.family.as_deref().unwrap_or_default();
        let mut ranked: Vec<usize> = Vec::new();
        let names = requested
            .split(',')
            .chain(std::iter::once(crate::system_fonts::DEFAULT_SANS_FAMILY));
        for name in names {
            let mut indices = self.0.family(name).to_vec();
            if indices.is_empty() {
                let trimmed = name.trim_matches(|character: char| {
                    character.is_ascii_whitespace() || character == '\u{b}'
                });
                if let Some(family) = installed.generic_family(trimmed) {
                    indices = self.0.family(&family).to_vec();
                }
            }
            indices.retain(|index| !ranked.contains(index));
            indices.sort_by_key(|index| (self.face_rank(description, *index).1, *index));
            ranked.extend(indices);
        }
        if ranked.is_empty() {
            return Err(FontChooserError::NoFont);
        }
        Ok(ranked)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FontChooserLevel(u32);

impl FontChooserLevel {
    pub const FAMILY: Self = Self(0);
    pub const STYLE: Self = Self(1);
    pub const SIZE: Self = Self(2);
    pub const VARIATIONS: Self = Self(4);
    pub const FEATURES: Self = Self(8);
    pub const DEFAULT: Self = Self(Self::STYLE.0 | Self::SIZE.0);

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

#[derive(Clone, Copy, Debug)]
pub struct FontPreviewPolicy {
    pub script: [u8; 4],
    pub direction: TextShapeDirection,
    pub dpi: f64,
}

impl Default for FontPreviewPolicy {
    fn default() -> Self {
        Self {
            script: *b"Latn",
            direction: TextShapeDirection::LeftToRight,
            dpi: DEFAULT_FONT_PREVIEW_DPI,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FontChooserProperty {
    Font,
    FontDescription,
    FontFeatures,
    Language,
    Level,
    PreviewText,
    ShowPreviewEntry,
    TweakAction,
}

#[derive(Clone)]
pub enum FontChooserValue {
    Text(String),
    Description(TextFontDescription),
    OptionalText(Option<String>),
    DescriptionValue(Option<TextFontDescriptionValue>),
    Level(FontChooserLevel),
    Boolean(bool),
    TweakAction(FontChooserTweakAction),
}

pub type FontFilter = Rc<dyn Fn(&FontFamily, &FontFace) -> bool>;

pub trait FontChooserClass {
    fn get_font_family(&self, chooser: &FontChooser) -> Option<FontFamily> {
        chooser
            .retained_face_default()
            .map(|face| face.family.clone())
    }

    fn get_font_face(&self, chooser: &FontChooser) -> Option<FontFace> {
        chooser.retained_face_default()
    }

    fn get_font_size(&self, chooser: &FontChooser) -> i32 {
        if chooser.selected_face_default().is_some() {
            chooser.font_desc().size
        } else {
            -1
        }
    }

    fn get_font_map(&self, chooser: &FontChooser) -> Option<FontMap> {
        chooser.0.state.borrow().custom_map.clone()
    }

    fn set_font_map(
        &self,
        chooser: &FontChooser,
        map: Option<FontMap>,
    ) -> Result<(), FontChooserError> {
        chooser.set_font_map_default(map)
    }

    fn set_filter_func(
        &self,
        chooser: &FontChooser,
        filter: Option<FontFilter>,
    ) -> Result<(), FontChooserError> {
        chooser.set_filter_func_default(filter)
    }

    fn font_activated(&self, _chooser: &FontChooser, _font: &str) -> Result<(), FontChooserError> {
        Ok(())
    }
}

struct DefaultFontChooserClass;

impl FontChooserClass for DefaultFontChooserClass {}

struct ChooserState {
    custom_map: Option<FontMap>,
    description: TextFontDescriptionValue,
    font_iter: Option<usize>,
    selected: Option<usize>,
    visible: Vec<usize>,
    /// Catalog, level and rows the list model was last filled with.
    listed: Option<(FontMap, FontChooserLevel, Vec<usize>)>,
    language: Option<String>,
    level: FontChooserLevel,
    show_preview_entry: bool,
    features: String,
    /// Font identity, FEATURES bit and language the tweak page was last discovered for.
    features_for: Option<(usize, bool, Option<String>)>,
    has_tweak: bool,
}

enum FontFeatureControl {
    Check(CheckButton),
    Radio(RadioButton),
}

impl FontFeatureControl {
    fn widget(&self) -> WidgetState {
        match self {
            Self::Check(check) => check.widget(),
            Self::Radio(radio) => radio.widget(),
        }
    }

    fn set_label(&self, label: String) -> Result<(), FontChooserError> {
        match self {
            Self::Check(check) => check.set_label(label)?,
            Self::Radio(radio) => radio.set_label(label)?,
        }
        Ok(())
    }
}

/// Shaped example text of one feature row and the font it was discovered in.
struct FontFeatureSample {
    font: Arc<Font>,
    text: String,
    features: Vec<TextShapeFeature>,
}

struct FontFeatureItem {
    tag: [u8; 4],
    control: FontFeatureControl,
    row: WidgetBox,
    example: DrawingArea,
    sample: RefCell<Option<FontFeatureSample>>,
    press: RefCell<Option<crate::event_controller::EventController>>,
}

struct FontFeatureGroup {
    body: WidgetBox,
    radio: bool,
    items: Vec<FontFeatureItem>,
}

struct FontChooserInner {
    body: WidgetBox,
    stack: Stack,
    search: SearchEntry,
    list: crate::tree_view::TreeView,
    list_stack: Stack,
    preview_entry: Entry,
    /// The preview entry's own buffer: the preview text outlives the entry's dispose, as GTK
    /// keeps preview_text apart from its entry.
    preview_buffer: crate::editable::EditableBuffer,
    preview: DrawingArea,
    size: Scale,
    size_spin: SpinButton,
    font_name: Label,
    tweak_entry: Entry,
    tweak_preview: DrawingArea,
    size_label: Label,
    tweak_size: Scale,
    tweak_spin: SpinButton,
    feature_groups: Vec<FontFeatureGroup>,
    tweak_action: WidgetActionGroup,
    default_map: FontMap,
    policy: FontPreviewPolicy,
    class: Rc<dyn FontChooserClass>,
    state: RefCell<ChooserState>,
    filter: RefCell<Option<FontFilter>>,
    /// Set while rows are rebuilt; size-adjustment and list echoes are ignored meanwhile.
    syncing: Cell<bool>,
    rebuild_pending: Cell<bool>,
    property: Signal<FontChooserProperty>,
    catalog_changed: Signal<()>,
    activated: Signal<String>,
    cancel_requested: Signal<()>,
    source_error: RefCell<Option<FontChooserError>>,
}

impl Drop for FontChooserInner {
    fn drop(&mut self) {
        let _ = self.tweak_action.set_enabled(FONT_TWEAK_ACTION, false);
        for group in &self.feature_groups {
            for item in &group.items {
                if let Some(controller) = item.press.take() {
                    let _ = controller.detach();
                }
            }
        }
    }
}

#[derive(Clone)]
pub struct FontChooser(Rc<FontChooserInner>);

/// Attribute fonts in a FontMap as a Pango context resolves them: None or a family-less or
/// unknown family takes the base (CSS) font's families. Shared by TextView and cell text.
pub(crate) struct FontMapTextProvider {
    pub(crate) map: FontMap,
    pub(crate) base: TextFontDescription,
}

impl crate::text_attributes::TextAttributeFontProvider for FontMapTextProvider {
    fn font(
        &self,
        description: Option<&TextFontDescription>,
        _language: Option<&str>,
        _fallback: bool,
    ) -> Result<Arc<Font>, TextAttributeError> {
        let mut wanted = description.cloned().unwrap_or_else(|| self.base.clone());
        if wanted.family.is_none() {
            wanted.family = self.base.family.clone();
        }
        let resolved = self.map.resolve(&wanted).or_else(|_| {
            wanted.family = self.base.family.clone();
            self.map.resolve(&wanted)
        });
        resolved
            .map(|face| face.font())
            .map_err(|error| TextAttributeError::Provider(error.to_string()))
    }

    fn glyph_fallback(&self) -> Option<crate::text_run::TextFontFallback> {
        self.map.glyph_fallback()
    }
}

const FONT_TWEAK_ACTION: &str = "tweak";
const FONT_TWEAK_ACTION_PREFIX: &str = "font";

// This handle owns the real boolean action state and weakly identifies its page
// owner. It may outlive the chooser; retired owners cannot receive activations.
#[derive(Clone)]
pub struct FontChooserTweakAction {
    owner: WeakFontChooser,
    group: WidgetActionGroup,
}

impl FontChooserTweakAction {
    pub const fn name(&self) -> &'static str {
        FONT_TWEAK_ACTION
    }

    pub fn state(&self) -> bool {
        self.group
            .action_info(FONT_TWEAK_ACTION)
            .and_then(|info| info.state)
            .and_then(|state| state.value().downcast_ref::<bool>().copied())
            .unwrap_or(false)
    }

    pub fn enabled(&self) -> bool {
        self.owner
            .upgrade()
            .is_some_and(|chooser| !chooser.widget().is_destroyed())
            && self.group.enabled(FONT_TWEAK_ACTION)
    }

    pub fn activate(&self) -> Result<bool, FontChooserError> {
        if !self.enabled() {
            return Ok(false);
        }
        self.group
            .activate(FONT_TWEAK_ACTION, None)
            .map_err(body_error)
    }

    pub fn change_state(&self, value: bool) -> Result<bool, FontChooserError> {
        let Some(chooser) = self.owner.upgrade().filter(|_| self.enabled()) else {
            return Ok(false);
        };
        chooser.set_tweak_page(value)?;
        Ok(true)
    }

    /// Observe (state, enabled) after each change of the tweak action.
    pub fn connect_changed(&self, callback: impl Fn(bool, bool) + 'static) -> HandlerId {
        let owner = self.owner.clone();
        let group = self.group.downgrade();
        self.group.connect_changed(move |name| {
            if name == FONT_TWEAK_ACTION {
                if let Some(group) = group.upgrade() {
                    let action = FontChooserTweakAction {
                        owner: owner.clone(),
                        group,
                    };
                    callback(action.state(), action.enabled());
                }
            }
        })
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.group.disconnect(handler)
    }
}

#[derive(Clone)]
pub struct WeakFontChooser(Weak<FontChooserInner>);

impl WeakFontChooser {
    pub fn upgrade(&self) -> Option<FontChooser> {
        self.0.upgrade().map(FontChooser)
    }
}

impl WidgetObject for FontChooser {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.body.show_all_children()
    }

    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.body.forall_children()
    }
}

/// Second-button presses return a feature check to its unset (inconsistent) state.
struct FontFeaturePress(crate::check_button::WeakCheckButton);

impl crate::event_controller::EventControllerClass for FontFeaturePress {
    fn handle_event(
        &self,
        _controller: &crate::event_controller::EventController,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<bool, crate::event_controller::ControllerError> {
        let pressed = event.get_event_type() == crate::gdk_event::GdkEventType::ButtonPress
            && event.get_button() == Some(crate::gdk_event::GDK_BUTTON_SECONDARY);
        let Some(check) = self.0.upgrade().filter(|_| pressed) else {
            return Ok(false);
        };
        check
            .set_inconsistent(true)
            .map_err(|_| crate::event_controller::ControllerError::InvalidEvent)?;
        Ok(true)
    }
}

fn show_widgets(widgets: &[WidgetState]) -> Result<(), FontChooserError> {
    for widget in widgets {
        widget.set_visible(true)?;
    }
    Ok(())
}

fn expand(widget: &WidgetState, axis: WidgetLayoutAxis) -> Result<(), FontChooserError> {
    widget.set_expand(axis, true).map_err(body_error)
}

fn grid_cell(left: i32, top: i32, width: u32) -> Result<GridAttachment, FontChooserError> {
    GridAttachment::new(left, top, width, 1).map_err(body_error)
}

fn add_style_class(widget: &WidgetState, class: &str) -> Result<(), FontChooserError> {
    widget
        .get_style_context()
        .map_err(body_error)?
        .add_class(class)
        .map_err(body_error)
}

/// One size Scale and SpinButton pair of the template, marked at the GTK slider sizes.
fn font_size_controls(
    slider: &Adjustment,
    spin: &Adjustment,
) -> Result<(Scale, SpinButton), FontChooserError> {
    let scale = Scale::new(BoxOrientation::Horizontal, Some(slider.clone())).map_err(body_error)?;
    scale.set_draw_value(false).map_err(body_error)?;
    for size in FONT_SLIDER_SIZES {
        scale
            .add_mark(f64::from(*size), ScalePosition::Bottom, None)
            .map_err(body_error)?;
    }
    expand(&scale.widget(), WidgetLayoutAxis::Horizontal)?;
    let spin = SpinButton::new(Some(spin.clone()), 0.0, 0).map_err(body_error)?;
    Ok((scale, spin))
}

/// gtk_font_chooser_widget_populate_features: titled check or radio groups of feature rows,
/// each a homogeneous box of the control and its example; checks start inconsistent.
fn font_feature_groups() -> Result<Vec<FontFeatureGroup>, FontChooserError> {
    let mut groups = Vec::new();
    for spec in &FONT_FEATURE_GROUPS {
        let body = WidgetBox::new(BoxOrientation::Vertical, 0);
        let title = Label::new("");
        title.set_markup(format!("<b>{}</b>", spec.title))?;
        title.set_xalign(0.0).map_err(body_error)?;
        let title_widget = title.widget();
        title_widget
            .set_alignment(WidgetLayoutAxis::Horizontal, WidgetAlignment::Start)
            .map_err(body_error)?;
        title_widget
            .set_margin_top(FONT_FEATURE_TITLE_MARGIN)
            .map_err(body_error)?;
        title_widget
            .set_margin_bottom(FONT_FEATURE_TITLE_MARGIN)
            .map_err(body_error)?;
        title_widget.set_visible(true)?;
        body.add(OwnedWidget::new(title)).map_err(body_error)?;
        let mut items = Vec::new();
        let mut first_radio: Option<RadioButton> = None;
        for name in spec.tags {
            let label = font_feature_display_name(name);
            let control = if spec.radio {
                let radio = match &first_radio {
                    Some(first) => RadioButton::new_from(label, first).map_err(body_error)?,
                    None => RadioButton::new(label),
                };
                first_radio.get_or_insert_with(|| radio.clone());
                FontFeatureControl::Radio(radio)
            } else {
                let check = CheckButton::new(label);
                check.set_inconsistent(true)?;
                FontFeatureControl::Check(check)
            };
            let example = DrawingArea::new();
            let row = WidgetBox::new(BoxOrientation::Horizontal, FONT_FEATURE_ROW_SPACING);
            row.set_homogeneous(true).map_err(body_error)?;
            let control_body = match &control {
                FontFeatureControl::Check(check) => OwnedWidget::new(check.clone()),
                FontFeatureControl::Radio(radio) => OwnedWidget::new(radio.clone()),
            };
            row.add(control_body).map_err(body_error)?;
            row.add(OwnedWidget::new(example.clone()))
                .map_err(body_error)?;
            show_widgets(&[control.widget(), example.widget()])?;
            body.add(OwnedWidget::new(row.clone()))
                .map_err(body_error)?;
            let mut tag = [b' '; 4];
            tag.copy_from_slice(name.as_bytes());
            items.push(FontFeatureItem {
                tag,
                control,
                row,
                example,
                sample: RefCell::new(None),
                press: RefCell::new(None),
            });
        }
        if let Some(FontFeatureControl::Radio(default)) = items.first().map(|item| &item.control) {
            default.set_active(true).map_err(body_error)?;
        }
        groups.push(FontFeatureGroup {
            body,
            radio: spec.radio,
            items,
        });
    }
    Ok(groups)
}

impl FontChooser {
    pub fn new(map: FontMap) -> Result<Self, FontChooserError> {
        Self::with_class(
            map,
            FontPreviewPolicy::default(),
            Rc::new(DefaultFontChooserClass),
        )
    }

    /// gtkfontchooserwidget.ui: a list page (search entry, family/face list or the empty
    /// page, preview, size slider and spin) and a tweak page (name, preview, size, features).
    pub fn with_class(
        map: FontMap,
        policy: FontPreviewPolicy,
        class: Rc<dyn FontChooserClass>,
    ) -> Result<Self, FontChooserError> {
        if !policy.dpi.is_finite()
            || policy.dpi <= 0.0
            || !policy.script.iter().all(u8::is_ascii_alphabetic)
        {
            return Err(FontChooserError::InvalidLanguage);
        }
        let body = WidgetBox::new(BoxOrientation::Vertical, 0);
        body.widget()
            .set_constructed_type("GtkFontChooserWidget", "fontchooser");
        let origin = std::time::Instant::now();
        let search = SearchEntry::new(move || {
            u64::try_from(origin.elapsed().as_nanos()).unwrap_or(u64::MAX)
        })
        .map_err(body_error)?;
        search
            .entry()
            .set_placeholder_text(Some(FONT_SEARCH_PLACEHOLDER))
            .map_err(body_error)?;
        search.entry().set_activates_default(true);
        expand(&search.widget(), WidgetLayoutAxis::Horizontal)?;
        let list = crate::tree_view::TreeView::new().map_err(body_error)?;
        let renderer = crate::cell_renderer::CellRendererText::new();
        renderer
            .renderer()
            .set_padding(FONT_LIST_CELL_XPAD, FONT_LIST_CELL_YPAD)
            .map_err(body_error)?;
        let column = crate::tree_view_column::TreeViewColumn::new_with_attributes(
            "",
            &renderer.renderer(),
            &[
                ("text", FONT_LIST_TITLE_COLUMN),
                ("font", FONT_LIST_FONT_COLUMN),
            ],
        )
        .map_err(body_error)?;
        // GTK's chooser list is fixed-height with a fixed-sizing column, so a list of every
        // installed family measures one row instead of loading every font.
        column
            .set_sizing(crate::tree_view_column::TreeColumnSizing::Fixed)
            .map_err(body_error)?;
        list.append_column(&column).map_err(body_error)?;
        list.set_fixed_height_mode(true).map_err(body_error)?;
        list.set_headers_visible(false).map_err(body_error)?;
        list.set_enable_search(false);
        let scroller = ScrolledWindow::new().map_err(body_error)?;
        scroller
            .set_shadow_type(crate::frame::FrameShadowType::In)
            .map_err(body_error)?;
        scroller
            .widget()
            .set_size_request(FONT_LIST_MIN_WIDTH, FONT_LIST_MIN_HEIGHT)
            .map_err(body_error)?;
        scroller
            .set_policies(crate::scrolled_window::ScrolledWindowPolicies {
                horizontal: crate::scrolled_window::ScrolledWindowPolicy::Never,
                vertical: crate::scrolled_window::ScrolledWindowPolicy::Automatic,
            })
            .map_err(body_error)?;
        scroller
            .set_child(Some(OwnedWidget::new(list.clone())))
            .map_err(body_error)?;
        let empty = Grid::new();
        let empty_icon = crate::image::Image::new();
        empty_icon
            .set_from_icon_name(Some(FONT_EMPTY_ICON), crate::icon_set::IconSize::BUTTON)
            .map_err(body_error)?;
        empty_icon
            .set_pixel_size(FONT_EMPTY_ICON_PIXELS)
            .map_err(body_error)?;
        let empty_label = Label::new("");
        empty_label.set_markup(FONT_EMPTY_MARKUP)?;
        // The concrete owners are attached; their bare widget states carry no owning body.
        for (row, object) in [
            OwnedWidget::new(empty_icon.clone()),
            OwnedWidget::new(empty_label.clone()),
        ]
        .into_iter()
        .enumerate()
        {
            let widget = object.widget_state();
            add_style_class(&widget, FONT_DIM_STYLE_CLASS)?;
            widget.set_visible(true)?;
            empty
                .attach_object(object, grid_cell(0, row as i32, 1)?)
                .map_err(body_error)?;
        }
        for axis in [WidgetLayoutAxis::Horizontal, WidgetLayoutAxis::Vertical] {
            empty
                .widget()
                .set_alignment(axis, WidgetAlignment::Center)
                .map_err(body_error)?;
        }
        let list_stack = Stack::new();
        list_stack
            .add_named(
                OwnedWidget::new(scroller.clone()),
                FONT_PAGE_LIST.to_owned(),
            )
            .map_err(body_error)?;
        list_stack
            .add_named(OwnedWidget::new(empty.clone()), FONT_PAGE_EMPTY.to_owned())
            .map_err(body_error)?;
        expand(&list_stack.widget(), WidgetLayoutAxis::Vertical)?;
        let preview_buffer =
            crate::editable::EditableBuffer::new(DEFAULT_FONT_PREVIEW_TEXT).map_err(body_error)?;
        let preview_entry = Entry::new_with_buffer(&preview_buffer).map_err(body_error)?;
        expand(&preview_entry.widget(), WidgetLayoutAxis::Horizontal)?;
        let preview = DrawingArea::new();
        let slider_adjustment = Adjustment::new(
            DEFAULT_FONT_CHOOSER_SIZE,
            f64::from(FONT_SLIDER_SIZES[0]),
            f64::from(FONT_SLIDER_SIZES[FONT_SLIDER_SIZES.len() - 1]),
            FONT_SIZE_STEP,
            FONT_SIZE_PAGE_STEP,
            0.0,
        )
        .map_err(body_error)?;
        let spin_adjustment = Adjustment::new(
            DEFAULT_FONT_CHOOSER_SIZE,
            MIN_FONT_CHOOSER_SIZE,
            MAX_FONT_CHOOSER_SIZE,
            FONT_SIZE_STEP,
            FONT_SIZE_PAGE_STEP,
            0.0,
        )
        .map_err(body_error)?;
        let (size, size_spin) = font_size_controls(&slider_adjustment, &spin_adjustment)?;
        let grid = Grid::new();
        grid.set_row_spacing(FONT_CHOOSER_GRID_SPACING)
            .map_err(body_error)?;
        grid.set_column_spacing(FONT_CHOOSER_GRID_SPACING)
            .map_err(body_error)?;
        for (object, cell) in [
            (OwnedWidget::new(search.clone()), grid_cell(0, 0, 2)?),
            (OwnedWidget::new(list_stack.clone()), grid_cell(0, 1, 2)?),
            (OwnedWidget::new(preview_entry.clone()), grid_cell(0, 2, 2)?),
            (OwnedWidget::new(preview.clone()), grid_cell(0, 3, 2)?),
            (OwnedWidget::new(size.clone()), grid_cell(0, 4, 1)?),
            (OwnedWidget::new(size_spin.clone()), grid_cell(1, 4, 1)?),
        ] {
            object.widget_state().set_visible(true)?;
            grid.attach_object(object, cell).map_err(body_error)?;
        }
        let font_name = Label::new("");
        font_name.set_xalign(0.0).map_err(body_error)?;
        let tweak_entry = Entry::new(DEFAULT_FONT_PREVIEW_TEXT).map_err(body_error)?;
        let tweak_preview = DrawingArea::new();
        let size_label = Label::new(FONT_SIZE_LABEL);
        let (tweak_size, tweak_spin) = font_size_controls(&slider_adjustment, &spin_adjustment)?;
        let size_row = WidgetBox::new(BoxOrientation::Horizontal, FONT_TWEAK_SPACING);
        for object in [
            OwnedWidget::new(size_label.clone()),
            OwnedWidget::new(tweak_size.clone()),
            OwnedWidget::new(tweak_spin.clone()),
        ] {
            object.widget_state().set_visible(true)?;
            size_row.add(object).map_err(body_error)?;
        }
        let feature_groups = font_feature_groups()?;
        let feature_box = WidgetBox::new(BoxOrientation::Vertical, 0);
        for group in &feature_groups {
            feature_box
                .add(OwnedWidget::new(group.body.clone()))
                .map_err(body_error)?;
        }
        let tweaks = WidgetBox::new(BoxOrientation::Vertical, FONT_TWEAK_SPACING);
        let tweaks_widget = tweaks.widget();
        tweaks_widget
            .set_margin_start(FONT_TWEAK_MARGIN)
            .and_then(|()| tweaks_widget.set_margin_end(FONT_TWEAK_MARGIN))
            .and_then(|()| tweaks_widget.set_margin_top(FONT_TWEAK_MARGIN))
            .and_then(|()| tweaks_widget.set_margin_bottom(FONT_TWEAK_MARGIN))
            .map_err(body_error)?;
        for object in [
            OwnedWidget::new(font_name.clone()),
            OwnedWidget::new(tweak_entry.clone()),
            OwnedWidget::new(tweak_preview.clone()),
            OwnedWidget::new(size_row.clone()),
            OwnedWidget::new(feature_box.clone()),
        ] {
            object.widget_state().set_visible(true)?;
            tweaks.add(object).map_err(body_error)?;
        }
        let tweak_scroller = ScrolledWindow::new().map_err(body_error)?;
        tweak_scroller
            .set_policies(crate::scrolled_window::ScrolledWindowPolicies {
                horizontal: crate::scrolled_window::ScrolledWindowPolicy::Never,
                vertical: crate::scrolled_window::ScrolledWindowPolicy::Automatic,
            })
            .map_err(body_error)?;
        tweak_scroller
            .set_child(Some(OwnedWidget::new(tweaks.clone())))
            .map_err(body_error)?;
        let stack = Stack::new();
        stack
            .add_named(OwnedWidget::new(grid.clone()), FONT_PAGE_LIST.to_owned())
            .map_err(body_error)?;
        stack
            .add_named(
                OwnedWidget::new(tweak_scroller.clone()),
                FONT_PAGE_TWEAKS.to_owned(),
            )
            .map_err(body_error)?;
        body.pack_start(OwnedWidget::new(stack.clone()), true, true, 0)
            .map_err(body_error)?;
        show_widgets(&[
            list.widget(),
            scroller.widget(),
            empty.widget(),
            list_stack.widget(),
            grid.widget(),
            size_row.widget(),
            feature_box.widget(),
            tweaks.widget(),
            tweak_scroller.widget(),
            stack.widget(),
        ])?;
        // GTK's font property default, "Sans 10", when the map resolves it; else its first face.
        let named = TextFontDescriptionValue::from_string(DEFAULT_FONT_CHOOSER_NAME)?;
        let mut description = match map.faces().first() {
            Some(_) if map.find_chooser_font(&named)?.is_some() => named,
            Some(face) => face.description_value()?,
            None => named,
        };
        let size_description = TextFontDescriptionValue::new(
            TextFontDescription {
                size: (DEFAULT_FONT_CHOOSER_SIZE * f64::from(TEXT_FONT_SCALE)) as i32,
                ..TextFontDescription::default()
            },
            &[TextAttributeKey::Size],
        )?;
        description.merge(&size_description, true);
        let font_iter = map.find_chooser_font(&description)?;
        let chooser = Self(Rc::new(FontChooserInner {
            body,
            stack,
            search,
            list,
            list_stack,
            preview_entry,
            preview_buffer,
            preview,
            size,
            size_spin,
            font_name,
            tweak_entry,
            tweak_preview,
            size_label,
            tweak_size,
            tweak_spin,
            feature_groups,
            tweak_action: WidgetActionGroup::new(),
            default_map: map,
            policy,
            class,
            state: RefCell::new(ChooserState {
                custom_map: None,
                description,
                font_iter,
                selected: None,
                visible: Vec::new(),
                listed: None,
                language: Some("und".to_owned()),
                level: FontChooserLevel::DEFAULT,
                show_preview_entry: true,
                features: String::new(),
                features_for: None,
                has_tweak: false,
            }),
            filter: RefCell::new(None),
            syncing: Cell::new(false),
            rebuild_pending: Cell::new(false),
            property: Signal::new(),
            catalog_changed: Signal::new(),
            activated: Signal::new(),
            cancel_requested: Signal::new(),
            source_error: RefCell::new(None),
        }));
        chooser.connect_template(&slider_adjustment, &spin_adjustment)?;
        chooser.connect_features()?;
        chooser.rebuild()?;
        Ok(chooser)
    }

    fn connect_template(
        &self,
        slider: &Adjustment,
        spin: &Adjustment,
    ) -> Result<(), FontChooserError> {
        let weak = self.downgrade();
        self.0
            .tweak_action
            .add_action_with_state(
                FONT_TWEAK_ACTION,
                false,
                WidgetActionParameter::None,
                Some(WidgetActionState::new(false)),
                Rc::new(move |_| {
                    let Some(chooser) = weak.upgrade() else {
                        return Err(crate::action::ActionError::StaleOperation);
                    };
                    let state = chooser.get_tweak_action().state();
                    chooser.set_tweak_page(!state).map_err(|error| {
                        chooser.retain_error(error);
                        crate::action::ActionError::StaleOperation
                    })
                }),
            )
            .map_err(body_error)?;
        self.widget()
            .insert_action_group(FONT_TWEAK_ACTION_PREFIX, Some(self.0.tweak_action.clone()))
            .map_err(body_error)?;
        let weak = self.downgrade();
        self.widget().connect_changed(move |change| {
            if matches!(change, WidgetChange::Destroyed) {
                if let Some(chooser) = weak.upgrade() {
                    // GObject dispose drops every handler, pending ones of an emission included.
                    chooser.0.property.disconnect_all();
                    chooser.0.activated.disconnect_all();
                    if let Err(error) = chooser.0.tweak_action.set_enabled(FONT_TWEAK_ACTION, false)
                    {
                        chooser.retain_error(body_error(error));
                    }
                }
            }
        })?;
        let weak = self.downgrade();
        self.widget().connect_mapping_changed(move |change| {
            if let (true, Some(chooser)) = (change.current, weak.upgrade()) {
                if let Err(error) = chooser.map_reset() {
                    chooser.retain_error(error);
                }
            }
        })?;
        // The two preview entries share one text, as GTK binds preview2 to preview.
        for to_tweak in [true, false] {
            let source = if to_tweak {
                &self.0.preview_entry
            } else {
                &self.0.tweak_entry
            };
            let weak = self.downgrade();
            source.editable().connect_text_changed(move |change| {
                let Some(chooser) = weak.upgrade() else {
                    return;
                };
                let target = if to_tweak {
                    &chooser.0.tweak_entry
                } else {
                    &chooser.0.preview_entry
                };
                let result = if target.editable().text() == change.text {
                    chooser.preview_changed()
                } else {
                    target.set_text(&change.text).map_err(body_error)
                };
                if let Err(error) = result {
                    chooser.retain_error(error);
                }
            });
        }
        for adjustment in [slider, spin] {
            let weak = self.downgrade();
            adjustment.connect_value_changed(move |change| {
                let Some(chooser) = weak.upgrade().filter(|chooser| !chooser.0.syncing.get())
                else {
                    return;
                };
                if let Err(error) = chooser.size_changed(change.value) {
                    chooser.retain_error(error);
                }
            });
        }
        let weak = self.downgrade();
        self.0.search.connect_search_changed(move |_| {
            if let Some(chooser) = weak.upgrade() {
                if let Err(error) = chooser.rebuild() {
                    chooser.retain_error(error);
                }
            }
        });
        let weak = self.downgrade();
        self.0.search.connect_stop_search(move |_| {
            if let Some(chooser) = weak.upgrade() {
                if let Err(error) = chooser.stop_search() {
                    chooser.retain_error(error);
                }
            }
        });
        let weak = self.downgrade();
        self.0.list.get_selection().connect_changed(move |change| {
            let Some(chooser) = weak.upgrade().filter(|chooser| !chooser.0.syncing.get()) else {
                return;
            };
            let row = change
                .selected
                .first()
                .and_then(|path| path.indices().first())
                .and_then(|row| usize::try_from(*row).ok());
            if let Some(row) = row {
                if let Err(error) = chooser.row_selected(row) {
                    chooser.retain_error(error);
                }
            }
        });
        let weak = self.downgrade();
        self.0.list.connect_row_activated(move |_| {
            if let Some(chooser) = weak.upgrade() {
                if let Err(error) = chooser.activate_font() {
                    chooser.retain_error(error);
                }
            }
        });
        for area in [&self.0.preview, &self.0.tweak_preview] {
            let weak = self.downgrade();
            area.connect_draw(move |_, canvas| {
                let Some(chooser) = weak.upgrade() else {
                    return Ok(DrawingAreaDrawControl::Continue);
                };
                let fills = chooser.preview_fills(None, None).map_err(|error| {
                    chooser.retain_error(error);
                    DrawingAreaError::CallbackRejected(FONT_PREVIEW_REJECTION)
                })?;
                for fill in fills {
                    canvas.fill_path(fill.path, fill.color, fill.rule)?;
                }
                Ok(DrawingAreaDrawControl::Handled)
            });
        }
        Ok(())
    }

    // Feature controls recompute font-features; checks leave the unset state on click and
    // return to it on a second-button press, as feat_clicked and feat_pressed do.
    fn connect_features(&self) -> Result<(), FontChooserError> {
        for (group_index, group) in self.0.feature_groups.iter().enumerate() {
            for (item_index, item) in group.items.iter().enumerate() {
                let weak = self.downgrade();
                let changed = move || {
                    if let Some(chooser) = weak.upgrade() {
                        if let Err(error) = chooser.features_changed() {
                            chooser.retain_error(error);
                        }
                    }
                };
                match &item.control {
                    FontFeatureControl::Radio(radio) => {
                        radio.connect_toggled(move |_| changed())?;
                    }
                    FontFeatureControl::Check(check) => {
                        let toggled = changed.clone();
                        check.connect_toggled(move |_| toggled())?;
                        check.connect_presentation_changed(move |_| changed())?;
                        let weak_check = check.downgrade();
                        check.connect_clicked(move |_| {
                            if let Some(check) = weak_check.upgrade() {
                                if check.presentation().inconsistent {
                                    let _ = check
                                        .set_inconsistent(false)
                                        .and_then(|()| check.set_active(true));
                                }
                            }
                        })?;
                        let controller = crate::event_controller::EventController::with_class(
                            &check.widget(),
                            Rc::new(FontFeaturePress(check.downgrade())),
                        )
                        .map_err(body_error)?;
                        item.press.replace(Some(controller));
                    }
                }
                let weak = self.downgrade();
                item.example.connect_draw(move |_, canvas| {
                    let Some(chooser) = weak.upgrade() else {
                        return Ok(DrawingAreaDrawControl::Continue);
                    };
                    let fills =
                        chooser
                            .example_fills(group_index, item_index)
                            .map_err(|error| {
                                chooser.retain_error(error);
                                DrawingAreaError::CallbackRejected(FONT_PREVIEW_REJECTION)
                            })?;
                    for fill in fills {
                        canvas.fill_path(fill.path, fill.color, fill.rule)?;
                    }
                    Ok(DrawingAreaDrawControl::Handled)
                });
            }
        }
        Ok(())
    }

    pub fn widget(&self) -> WidgetState {
        self.0.body.widget()
    }

    pub fn downgrade(&self) -> WeakFontChooser {
        WeakFontChooser(Rc::downgrade(&self.0))
    }

    pub fn preview_entry(&self) -> Entry {
        self.0.preview_entry.clone()
    }

    pub fn preview_area(&self) -> DrawingArea {
        self.0.preview.clone()
    }

    pub fn size_control(&self) -> Scale {
        self.0.size.clone()
    }

    pub fn size_spin_button(&self) -> SpinButton {
        self.0.size_spin.clone()
    }

    pub fn search_entry(&self) -> SearchEntry {
        self.0.search.clone()
    }

    /// The family/face list; its model rows are the visible faces in catalog order.
    pub fn font_list(&self) -> crate::tree_view::TreeView {
        self.0.list.clone()
    }

    /// The template stack with the "list" and "tweaks" pages.
    pub fn page_stack(&self) -> Stack {
        self.0.stack.clone()
    }

    /// The list-area stack showing "list" or the "empty" No Fonts Found page.
    pub fn list_stack(&self) -> Stack {
        self.0.list_stack.clone()
    }

    pub fn get_tweak_action(&self) -> FontChooserTweakAction {
        FontChooserTweakAction {
            owner: self.downgrade(),
            group: self.0.tweak_action.clone(),
        }
    }

    /// change_tweak: show the tweak or list page, focus its entry, then store the state.
    fn set_tweak_page(&self, value: bool) -> Result<(), FontChooserError> {
        self.live()?;
        let (page, entry) = if value {
            (FONT_PAGE_TWEAKS, &self.0.tweak_entry)
        } else {
            (FONT_PAGE_LIST, self.0.search.entry())
        };
        self.0
            .stack
            .set_visible_child_name(page)
            .map_err(body_error)?;
        entry.grab_focus_without_selecting().map_err(body_error)?;
        self.0
            .tweak_action
            .set_state(FONT_TWEAK_ACTION, WidgetActionState::new(value))
            .map_err(body_error)
    }

    /// gtk_font_chooser_widget_map: clear the search, show the list page, reset the tweak state.
    fn map_reset(&self) -> Result<(), FontChooserError> {
        self.0.search.entry().set_text("").map_err(body_error)?;
        self.0
            .stack
            .set_visible_child_name(FONT_PAGE_LIST)
            .map_err(body_error)?;
        self.0
            .tweak_action
            .set_state(FONT_TWEAK_ACTION, WidgetActionState::new(false))
            .map_err(body_error)
    }

    /// stop_search_cb: clear a nonempty search, else ask an enclosing dialog to cancel.
    fn stop_search(&self) -> Result<(), FontChooserError> {
        if self.0.search.entry().editable().text().is_empty() {
            self.0.cancel_requested.emit(&());
            Ok(())
        } else {
            self.0.search.entry().set_text("").map_err(body_error)
        }
    }

    /// cursor_changed_cb: merge the row's face fields, keeping the size, and drop variations.
    fn row_selected(&self, row: usize) -> Result<(), FontChooserError> {
        let map = self.effective_map();
        let index = self.0.state.borrow().visible.get(row).copied();
        let Some(index) = index else {
            return Ok(());
        };
        let value = map.faces()[index].description_value()?;
        self.apply_description(value, false, true)
    }

    /// size_change_cb: either adjustment sets the size, absolute when the font's size is.
    fn size_changed(&self, value: f64) -> Result<(), FontChooserError> {
        let description = TextFontDescriptionValue::new(
            TextFontDescription {
                size: (value * f64::from(TEXT_FONT_SCALE)).round() as i32,
                absolute_size: self.font_desc().absolute_size,
                ..TextFontDescription::default()
            },
            &[TextAttributeKey::Size],
        )?;
        self.set_font_description_value(Some(&description))
    }

    fn live(&self) -> Result<(), FontChooserError> {
        Ok(self.widget().ensure_live()?)
    }

    fn retain_error(&self, error: FontChooserError) {
        self.0.source_error.replace(Some(error));
    }

    /// Take the last failure from a signal-driven update (entry, size, toggles, preview).
    pub fn take_source_error(&self) -> Option<FontChooserError> {
        self.0.source_error.take()
    }

    fn notify(&self, properties: &[FontChooserProperty]) {
        for property in properties {
            self.0.property.emit(property);
        }
    }

    fn effective_map(&self) -> FontMap {
        let custom = self.0.state.borrow().custom_map.clone();
        custom.unwrap_or_else(|| self.0.default_map.clone())
    }

    pub fn font_map(&self) -> Option<FontMap> {
        self.0.class.get_font_map(self)
    }

    pub fn set_font_map(&self, map: Option<FontMap>) -> Result<(), FontChooserError> {
        self.0.class.set_font_map(self, map)
    }

    pub fn set_font_map_default(&self, map: Option<FontMap>) -> Result<(), FontChooserError> {
        self.live()?;
        // gtk_font_chooser_widget_set_font_map returns at once for the map it already uses.
        let unchanged = match (&self.0.state.borrow().custom_map, &map) {
            (None, None) => true,
            (Some(current), Some(next)) => current.same_map(next),
            _ => false,
        };
        if unchanged {
            return Ok(());
        }
        let effective = map.as_ref().unwrap_or(&self.0.default_map);
        let description = self.0.state.borrow().description.clone();
        let font_iter = effective.find_chooser_font(&description)?;
        let retired = {
            let mut state = self.0.state.borrow_mut();
            state.selected = None;
            state.font_iter = font_iter;
            state.visible.clear();
            std::mem::replace(&mut state.custom_map, map)
        };
        drop(retired);
        self.rebuild()
    }

    pub fn set_filter_func(&self, filter: Option<FontFilter>) -> Result<(), FontChooserError> {
        self.0.class.set_filter_func(self, filter)
    }

    pub fn set_filter_func_default(
        &self,
        filter: Option<FontFilter>,
    ) -> Result<(), FontChooserError> {
        self.live()?;
        drop(self.0.filter.replace(filter));
        self.0.state.borrow_mut().listed = None;
        self.rebuild()
    }

    pub fn font_family(&self) -> Option<FontFamily> {
        self.0.class.get_font_family(self)
    }

    pub fn font_face(&self) -> Option<FontFace> {
        self.0.class.get_font_face(self)
    }

    pub fn font_size(&self) -> i32 {
        self.0.class.get_font_size(self)
    }

    pub fn selected_face_default(&self) -> Option<FontFace> {
        let map = self.effective_map();
        let index = self.0.state.borrow().selected?;
        map.faces().get(index).cloned()
    }

    fn retained_face_default(&self) -> Option<FontFace> {
        let map = self.effective_map();
        let index = self.0.state.borrow().font_iter?;
        map.faces().get(index).cloned()
    }

    pub fn visible_faces(&self) -> Vec<FontFace> {
        let map = self.effective_map();
        let state = self.0.state.borrow();
        state
            .visible
            .iter()
            .filter_map(|index| map.faces().get(*index).cloned())
            .collect()
    }

    // Retained policy is available even when filtering or an unknown family leaves no visible
    // selection; GTK-facing getters expose that absence instead of inventing a font.
    pub fn font_desc(&self) -> TextFontDescription {
        self.0.state.borrow().description.description.clone()
    }

    pub fn get_font_desc(&self) -> Option<TextFontDescriptionValue> {
        let state = self.0.state.borrow();
        state.selected.map(|_| state.description.clone())
    }

    pub fn get_font(&self) -> Option<String> {
        self.get_font_desc()
            .map(|value| value.to_description_string())
    }

    pub fn set_font_desc(&self, description: &TextFontDescription) -> Result<(), FontChooserError> {
        let description = TextFontDescriptionValue::from_description(description.clone())?;
        self.set_font_description_value(Some(&description))
    }

    pub fn set_font_description_value(
        &self,
        description: Option<&TextFontDescriptionValue>,
    ) -> Result<(), FontChooserError> {
        let description = match description {
            Some(value) => TextFontDescriptionValue::new(
                value.description.clone(),
                &value.fields().collect::<Vec<_>>(),
            )?,
            None => TextFontDescriptionValue::from_string(DEFAULT_FONT_CHOOSER_NAME)?,
        };
        self.apply_description(description, false, false)
    }

    fn apply_description(
        &self,
        requested: TextFontDescriptionValue,
        replace: bool,
        clear_variations: bool,
    ) -> Result<(), FontChooserError> {
        self.live()?;
        let (mut merged, previous_iter) = {
            let state = self.0.state.borrow();
            if !clear_variations
                && state
                    .description
                    .description
                    .same_font(&requested.description)
            {
                return Ok(());
            }
            (state.description.clone(), state.font_iter)
        };
        let changes_face = replace
            || FONT_FACE_FIELDS
                .iter()
                .any(|field| requested.is_set(*field));
        let font_iter = if changes_face {
            self.effective_map().find_chooser_font(&requested)?
        } else {
            previous_iter
        };
        if replace {
            merged = requested;
        } else {
            if clear_variations {
                merged.unset_fields(&[TextAttributeKey::FontVariations])?;
            }
            merged.merge(&requested, true);
            if requested.is_set(TextAttributeKey::Size) {
                merged.description.size = merged.description.size.clamp(
                    TEXT_FONT_SCALE,
                    (MAX_FONT_CHOOSER_SIZE as i32) * TEXT_FONT_SCALE,
                );
            }
            if requested.is_set(TextAttributeKey::FontVariations)
                && merged.description.variations.as_deref() == Some("")
            {
                // GTK's empty-variations path clears the variant field.
                merged.unset_fields(&[TextAttributeKey::Variant])?;
            }
        }
        {
            let mut state = self.0.state.borrow_mut();
            state.description = merged;
            state.font_iter = font_iter;
            state.selected = font_iter.filter(|index| state.visible.contains(index));
        }
        self.rebuild()?;
        self.notify(&[
            FontChooserProperty::FontDescription,
            FontChooserProperty::Font,
        ]);
        Ok(())
    }

    pub fn font(&self) -> String {
        self.0.state.borrow().description.to_description_string()
    }

    /// The font property is GTK's g_object_set: an equal font still notifies "font".
    pub fn set_font(&self, font: &str) -> Result<(), FontChooserError> {
        valid_text(font)?;
        let description = TextFontDescriptionValue::from_string(font)?;
        self.live()?;
        let same = self
            .0
            .state
            .borrow()
            .description
            .description
            .same_font(&description.description);
        if same {
            self.notify(&[FontChooserProperty::Font]);
            return Ok(());
        }
        self.set_font_description_value(Some(&description))
    }

    pub fn preview_text(&self) -> String {
        self.0.preview_buffer.text()
    }

    pub fn set_preview_text(&self, text: &str) -> Result<(), FontChooserError> {
        valid_text(text)?;
        self.live()?;
        // preview-text is not explicit-notify: an equal write notifies too.
        if self.preview_text() == text {
            self.notify(&[FontChooserProperty::PreviewText]);
            return Ok(());
        }
        self.0.preview_entry.set_text(text).map_err(body_error)?;
        Ok(())
    }

    fn preview_changed(&self) -> Result<(), FontChooserError> {
        self.live()?;
        self.0.preview.queue_draw();
        self.0.tweak_preview.queue_draw();
        self.notify(&[FontChooserProperty::PreviewText]);
        Ok(())
    }

    pub fn show_preview_entry(&self) -> bool {
        self.0.state.borrow().show_preview_entry
    }

    pub fn set_show_preview_entry(&self, show: bool) -> Result<(), FontChooserError> {
        self.live()?;
        if self.show_preview_entry() == show {
            return Ok(());
        }
        self.0.state.borrow_mut().show_preview_entry = show;
        self.0.preview_entry.widget().set_visible(show)?;
        self.notify(&[FontChooserProperty::ShowPreviewEntry]);
        Ok(())
    }

    pub fn language(&self) -> String {
        self.get_language().unwrap_or_default()
    }

    pub fn get_language(&self) -> Option<String> {
        self.0.state.borrow().language.clone()
    }

    pub fn set_language(&self, language: &str) -> Result<(), FontChooserError> {
        self.set_language_value(Some(language))
    }

    pub fn set_language_value(&self, language: Option<&str>) -> Result<(), FontChooserError> {
        self.live()?;
        let language = language
            .map(crate::text_attributes::canonical_language)
            .transpose()
            .map_err(|_| FontChooserError::InvalidLanguage)?;
        if self.get_language() == language {
            return Ok(());
        }
        self.0.state.borrow_mut().language = language;
        self.notify(&[FontChooserProperty::Language]);
        self.live()?;
        self.0.preview.queue_draw();
        self.0.tweak_preview.queue_draw();
        Ok(())
    }

    pub fn level(&self) -> FontChooserLevel {
        self.0.state.borrow().level
    }

    /// Admitted faces never carry variation axes (the font loader refuses fvar), so the
    /// VARIATIONS bit is stored but, as in GTK for axis-free faces, adds no axis controls.
    pub fn set_level(&self, level: FontChooserLevel) -> Result<(), FontChooserError> {
        if self.level() == level {
            return Ok(());
        }
        self.live()?;
        self.0.state.borrow_mut().level = level;
        self.rebuild()?;
        // GTK re-applies the font for the new level: font-desc and font follow level.
        self.notify(&[
            FontChooserProperty::Level,
            FontChooserProperty::FontDescription,
            FontChooserProperty::Font,
        ]);
        Ok(())
    }

    /// The tweak page's settings in the quoted CSS syntax GTK stores, newest group first.
    pub fn font_features(&self) -> String {
        self.0.state.borrow().features.clone()
    }

    /// update_font_features: unset checks and Default radios add nothing; others add "tag" 0/1.
    fn features_changed(&self) -> Result<(), FontChooserError> {
        self.live()?;
        let mut features = String::new();
        let items = self
            .0
            .feature_groups
            .iter()
            .flat_map(|group| group.items.iter());
        for item in items.rev() {
            let value = match &item.control {
                FontFeatureControl::Radio(radio) => {
                    (radio.is_active() && &item.tag != FONT_FEATURE_DEFAULT).then_some(1)
                }
                FontFeatureControl::Check(check) => {
                    let snapshot = check.snapshot();
                    (!snapshot.presentation.inconsistent).then_some(u8::from(snapshot.active))
                }
            };
            if let Some(value) = value {
                if !features.is_empty() {
                    features.push_str(", ");
                }
                let tag = String::from_utf8_lossy(&item.tag);
                features.push_str(&format!("\"{tag}\" {value}"));
            }
        }
        let changed = {
            let mut state = self.0.state.borrow_mut();
            let changed = state.features != features;
            state.features = features;
            changed
        };
        if changed {
            self.notify(&[FontChooserProperty::FontFeatures]);
        }
        self.update_preview_attributes()
    }

    /// gtk_font_chooser_widget_update_preview_attributes: both preview entries carry the font
    /// description and font-features as whole-text attributes; the shaped previews redraw.
    fn update_preview_attributes(&self) -> Result<(), FontChooserError> {
        let (description, features) = {
            let state = self.0.state.borrow();
            (state.description.clone(), state.features.clone())
        };
        let attributes = font_attributes(description, Some(features))?;
        for entry in [&self.0.preview_entry, &self.0.tweak_entry] {
            entry
                .set_attributes(Some(&attributes))
                .map_err(body_error)?;
        }
        self.0.preview.queue_draw();
        self.0.tweak_preview.queue_draw();
        Ok(())
    }

    pub fn property(&self, property: FontChooserProperty) -> FontChooserValue {
        match property {
            FontChooserProperty::Font => FontChooserValue::OptionalText(self.get_font()),
            FontChooserProperty::FontDescription => {
                FontChooserValue::DescriptionValue(self.get_font_desc())
            }
            FontChooserProperty::FontFeatures => FontChooserValue::Text(self.font_features()),
            FontChooserProperty::Language => FontChooserValue::OptionalText(self.get_language()),
            FontChooserProperty::Level => FontChooserValue::Level(self.level()),
            FontChooserProperty::PreviewText => FontChooserValue::Text(self.preview_text()),
            FontChooserProperty::ShowPreviewEntry => {
                FontChooserValue::Boolean(self.show_preview_entry())
            }
            FontChooserProperty::TweakAction => {
                FontChooserValue::TweakAction(self.get_tweak_action())
            }
        }
    }

    pub fn set_property(
        &self,
        property: FontChooserProperty,
        value: FontChooserValue,
    ) -> Result<(), FontChooserError> {
        use FontChooserProperty as Property;
        use FontChooserValue as Value;
        match (property, value) {
            (Property::TweakAction, _) => Err(FontChooserError::ReadOnly),
            (Property::Font, Value::Text(value)) => self.set_font(&value),
            (Property::Font, Value::OptionalText(value)) => {
                self.set_font(value.as_deref().unwrap_or(DEFAULT_FONT_CHOOSER_NAME))
            }
            (Property::FontDescription, Value::Description(value)) => self.set_font_desc(&value),
            (Property::FontDescription, Value::DescriptionValue(value)) => {
                self.set_font_description_value(value.as_ref())
            }
            (Property::Language, Value::Text(value)) => self.set_language(&value),
            (Property::Language, Value::OptionalText(value)) => {
                self.set_language_value(value.as_deref())
            }
            (Property::Level, Value::Level(value)) => self.set_level(value),
            (Property::PreviewText, Value::Text(value)) => self.set_preview_text(&value),
            (Property::ShowPreviewEntry, Value::Boolean(value)) => {
                self.set_show_preview_entry(value)
            }
            _ => Err(FontChooserError::Unsupported),
        }
    }

    pub fn activate_font(&self) -> Result<(), FontChooserError> {
        self.live()?;
        if self.selected_face_default().is_none() {
            return Err(FontChooserError::NoFont);
        }
        self.font_activated(&self.font())
    }

    pub fn font_activated(&self, font: &str) -> Result<(), FontChooserError> {
        self.live()?;
        valid_text(font)?;
        self.0.class.font_activated(self, font)?;
        self.0.activated.emit(&font.to_owned());
        Ok(())
    }

    // Changes made by callbacks during a rebuild request another pass of the outer rebuild.
    fn rebuild(&self) -> Result<(), FontChooserError> {
        self.live()?;
        self.0.rebuild_pending.set(true);
        if self.0.syncing.replace(true) {
            return Ok(());
        }
        let mut result = Ok(());
        while result.is_ok() && self.0.rebuild_pending.replace(false) {
            result = self.rebuild_once();
        }
        self.0.syncing.set(false);
        result
    }

    /// The row title: "Family Face" when the level lists styles, else the family name.
    fn row_title(face: &FontFace, level: FontChooserLevel) -> String {
        if level.contains(FontChooserLevel::STYLE) {
            format!("{} {}", face.family.name, face.name)
        } else {
            face.family.name.clone()
        }
    }

    /// visible_func: the filter function, then every space-separated search term must occur
    /// in the case-folded row title.
    fn visible_rows(&self, map: &FontMap, level: FontChooserLevel) -> Vec<usize> {
        let filter = self.0.filter.borrow().clone();
        let search = self.0.search.entry().editable().text().to_lowercase();
        let mut visible = Vec::new();
        let mut families = std::collections::HashSet::new();
        for (index, face) in map.faces().iter().enumerate() {
            let accepted = filter
                .as_ref()
                .is_none_or(|filter| filter(&face.family, face));
            let name = face.family.name.as_str();
            if !accepted || (!level.contains(FontChooserLevel::STYLE) && families.contains(name)) {
                continue;
            }
            families.insert(name);
            let title = Self::row_title(face, level).to_lowercase();
            if search.split(' ').all(|term| title.contains(term)) {
                visible.push(index);
            }
        }
        visible
    }

    /// Fill the list model when its rows change, then sync selection, pages, sizes and features.
    fn rebuild_once(&self) -> Result<(), FontChooserError> {
        let map = self.effective_map();
        // gtk_font_chooser_widget_set_font_map: the list's Pango context takes the chooser map,
        // so each row's font attribute resolves there.
        self.0
            .list
            .widget()
            .set_font_map(Some(&map))
            .map_err(body_error)?;
        let level = self.level();
        let description = self.font_desc();
        let visible = self.visible_rows(&map, level);
        let unchanged = self.0.state.borrow().listed.as_ref().is_some_and(
            |(listed_map, listed_level, rows)| {
                listed_map.same_map(&map) && *listed_level == level && *rows == visible
            },
        );
        if !unchanged {
            let model = crate::column_store::ColumnListStore::new(&[
                crate::column_store::ColumnType::String,
                crate::column_store::ColumnType::String,
            ])
            .map_err(body_error)?;
            for &index in &visible {
                let face = &map.faces()[index];
                let font = face.description_value()?.to_description_string();
                let values = [
                    (
                        FONT_LIST_TITLE_COLUMN,
                        crate::column_store::ColumnValue::String(Some(Self::row_title(
                            face, level,
                        ))),
                    ),
                    (
                        FONT_LIST_FONT_COLUMN,
                        crate::column_store::ColumnValue::String(Some(font)),
                    ),
                ];
                model.insert_with_values(-1, &values).map_err(body_error)?;
            }
            self.0
                .list
                .set_model(Some(model.model()))
                .map_err(body_error)?;
            self.0.state.borrow_mut().listed = Some((map.clone(), level, visible.clone()));
        }
        let selected = self
            .0
            .state
            .borrow()
            .font_iter
            .filter(|index| visible.contains(index));
        match selected.and_then(|index| visible.iter().position(|row| *row == index)) {
            Some(row) => {
                let path =
                    crate::tree_path::TreePath::from_indices(&[row as i32]).map_err(body_error)?;
                self.0
                    .list
                    .set_cursor(&path, None, false)
                    .map_err(body_error)?;
            }
            None => self
                .0
                .list
                .get_selection()
                .unselect_all()
                .map_err(body_error)?,
        }
        let page = if visible.is_empty() {
            FONT_PAGE_EMPTY
        } else {
            FONT_PAGE_LIST
        };
        self.0
            .list_stack
            .set_visible_child_name(page)
            .map_err(body_error)?;
        let selection_changed = {
            let mut state = self.0.state.borrow_mut();
            let changed = state.selected != selected;
            state.visible = visible;
            state.selected = selected;
            changed
        };
        let show_size = level.contains(FontChooserLevel::SIZE);
        for widget in [
            self.0.size.widget(),
            self.0.size_spin.widget(),
            self.0.size_label.widget().clone(),
            self.0.tweak_size.widget(),
            self.0.tweak_spin.widget(),
        ] {
            widget.set_visible(show_size)?;
        }
        let retained = self.retained_face_default();
        let has_tweak = self.update_feature_page(retained.as_ref())?;
        self.0
            .tweak_action
            .set_enabled(FONT_TWEAK_ACTION, has_tweak)
            .map_err(body_error)?;
        let title = retained
            .as_ref()
            .map(|face| Self::row_title(face, level))
            .unwrap_or_default();
        self.0.font_name.set_text(title)?;
        let points = f64::from(description.size) / f64::from(TEXT_FONT_SCALE);
        self.0
            .size_spin
            .adjustment()
            .set_value(points)
            .map_err(body_error)?;
        let slider = points.clamp(
            f64::from(FONT_SLIDER_SIZES[0]),
            f64::from(FONT_SLIDER_SIZES[FONT_SLIDER_SIZES.len() - 1]),
        );
        self.0
            .size
            .adjustment()
            .set_value(slider)
            .map_err(body_error)?;
        if let Some(face) = &retained {
            let height = self.line_height(&face.font(), points, description.absolute_size);
            for area in [&self.0.preview, &self.0.tweak_preview] {
                area.widget()
                    .set_size_request(-1, height)
                    .map_err(body_error)?;
            }
        }
        self.update_preview_attributes()?;
        self.0.catalog_changed.emit(&());
        if selection_changed {
            self.notify(&[
                FontChooserProperty::Font,
                FontChooserProperty::FontDescription,
            ]);
        }
        Ok(())
    }

    /// The layout half of gtk_font_chooser_widget_update_font_features: rows whose tag the
    /// font's GSUB/GPOS language system lists are shown, relabeled and given examples.
    fn update_feature_page(&self, face: Option<&FontFace>) -> Result<bool, FontChooserError> {
        let features = self.level().contains(FontChooserLevel::FEATURES);
        let language = self.get_language();
        let font = face.map(FontFace::font);
        let key = font
            .as_ref()
            .map(|font| (Arc::as_ptr(font) as usize, features, language.clone()));
        {
            let state = self.0.state.borrow();
            if state.features_for.is_some() && state.features_for == key {
                return Ok(state.has_tweak);
            }
        }
        for group in &self.0.feature_groups {
            group.body.widget().set_visible(false)?;
            for item in &group.items {
                item.row.widget().set_visible(false)?;
            }
        }
        let mut has_tweak = false;
        if let (true, Some(face)) = (features, face) {
            let font = face.font();
            let info = font_layout_info(&font, language.as_deref());
            for group in &self.0.feature_groups {
                for item in &group.items {
                    if !info.tags.contains(&item.tag) {
                        continue;
                    }
                    has_tweak = true;
                    self.show_feature_item(item, &font, &info)?;
                    group.body.widget().set_visible(true)?;
                    if let (true, Some(default)) = (group.radio, group.items.first()) {
                        self.show_feature_item(default, &font, &info)?;
                        if let FontFeatureControl::Radio(radio) = &default.control {
                            radio.set_active(true).map_err(body_error)?;
                        }
                    }
                }
            }
        }
        let mut state = self.0.state.borrow_mut();
        state.features_for = key;
        state.has_tweak = has_tweak;
        Ok(has_tweak)
    }

    /// update_feature_label and update_feature_example for one shown row.
    fn show_feature_item(
        &self,
        item: &FontFeatureItem,
        font: &Arc<Font>,
        info: &FontLayoutInfo,
    ) -> Result<(), FontChooserError> {
        let name = std::str::from_utf8(&item.tag).unwrap_or_default();
        let label = info
            .names
            .iter()
            .find(|(tag, _)| *tag == item.tag)
            .map(|(_, label)| label.clone())
            .unwrap_or_else(|| font_feature_display_name(name));
        item.control.set_label(label)?;
        let sample =
            font_feature_sample(item.tag, info).map(|(text, features)| FontFeatureSample {
                font: font.clone(),
                text,
                features,
            });
        let request = match &sample {
            Some(sample) => {
                let run = self.shape_line(
                    sample.font.clone(),
                    &sample.text,
                    DEFAULT_FONT_CHOOSER_SIZE,
                    false,
                    sample.features.clone(),
                )?;
                let width = run.advance()[0].abs() + 2.0 * FONT_PREVIEW_MARGIN;
                let height = self.line_height(&sample.font, DEFAULT_FONT_CHOOSER_SIZE, false);
                (width.ceil() as i32, height)
            }
            None => (0, 0),
        };
        item.sample.replace(sample);
        item.example
            .widget()
            .set_size_request(request.0, request.1)
            .map_err(body_error)?;
        item.example.queue_draw();
        item.row.widget().set_visible(true)?;
        Ok(())
    }

    fn example_fills(
        &self,
        group: usize,
        item: usize,
    ) -> Result<Vec<crate::vector_render::VectorFill>, FontChooserError> {
        let Some(item) = self
            .0
            .feature_groups
            .get(group)
            .and_then(|group| group.items.get(item))
        else {
            return Ok(Vec::new());
        };
        let sample = item.sample.borrow();
        let Some(sample) = sample.as_ref() else {
            return Ok(Vec::new());
        };
        let run = self.shape_line(
            sample.font.clone(),
            &sample.text,
            DEFAULT_FONT_CHOOSER_SIZE,
            false,
            sample.features.clone(),
        )?;
        let color =
            ProfiledColor::new([0.0, 0.0, 0.0], 1.0, RgbProfile::Srgb).map_err(body_error)?;
        run.vector_fills(FlattenOptions::default(), color)
            .map_err(body_error)
    }

    fn font_pixels(&self, points: f64, absolute: bool) -> f64 {
        if absolute {
            points
        } else {
            points * self.0.policy.dpi / FONT_POINTS_PER_INCH
        }
    }

    /// Ascent plus descent of the font at a size, with the preview margins.
    fn line_height(&self, font: &Font, points: f64, absolute: bool) -> i32 {
        let metrics = font.metrics();
        let extent = f64::from(metrics.ascent) - f64::from(metrics.descent);
        let pixels = extent * self.font_pixels(points, absolute) / f64::from(font.units_per_em());
        (pixels + 2.0 * FONT_PREVIEW_MARGIN).ceil() as i32
    }

    /// Shape one line with this chooser's script, direction, language and dpi; unsupported
    /// characters keep the font's notdef glyph, as Pango draws them.
    fn shape_line(
        &self,
        font: Arc<Font>,
        text: &str,
        points: f64,
        absolute: bool,
        features: Vec<TextShapeFeature>,
    ) -> Result<ShapedTextRun, FontChooserError> {
        let font_size = self.font_pixels(points.max(MIN_FONT_CHOOSER_SIZE), absolute);
        let metrics = font.metrics();
        let baseline = PathPoint::new(
            FONT_PREVIEW_MARGIN,
            FONT_PREVIEW_MARGIN
                + f64::from(metrics.ascent) * font_size / f64::from(font.units_per_em()),
        )
        .map_err(body_error)?;
        let mut options = ShapedTextRunOptions::new(baseline, font_size, self.0.policy.direction);
        options.missing_glyphs = MissingGlyphPolicy::Notdef;
        let mut configuration = TextShapingConfig::new(self.0.policy.script);
        configuration.language = self.get_language();
        configuration.features = features;
        ShapedTextRun::from_text(font, text, options, &configuration).map_err(body_error)
    }

    /// gtk_font_chooser_widget_update_preview_attributes: the description's own features,
    /// then the tweak page's font-features, applied to the selected face.
    fn preview_fills(
        &self,
        text: Option<&str>,
        size: Option<f64>,
    ) -> Result<Vec<crate::vector_render::VectorFill>, FontChooserError> {
        self.live()?;
        let Some(face) = self.selected_face_default() else {
            return Ok(Vec::new());
        };
        let description = self.font_desc();
        let points = size.unwrap_or(f64::from(description.size) / f64::from(TEXT_FONT_SCALE));
        let mut parsed = TextShapingConfig::new(self.0.policy.script);
        if let Some(features) = &description.features {
            crate::text_attributes::append_font_features(&mut parsed, features);
        }
        crate::text_attributes::append_font_features(&mut parsed, &self.font_features());
        let stored = self.preview_text();
        let text = text.unwrap_or(&stored);
        let shaped = self.shape_line(
            face.font(),
            text,
            points,
            description.absolute_size,
            parsed.features,
        )?;
        let color =
            ProfiledColor::new([0.0, 0.0, 0.0], 1.0, RgbProfile::Srgb).map_err(body_error)?;
        shaped
            .vector_fills(FlattenOptions::default(), color)
            .map_err(body_error)
    }

    pub fn connect_property_changed(
        &self,
        callback: impl Fn(&FontChooserProperty) + 'static,
    ) -> HandlerId {
        self.0.property.connect(callback)
    }

    pub fn disconnect_property_changed(&self, handler: HandlerId) -> bool {
        self.0.property.disconnect(handler)
    }

    pub fn connect_font_activated(&self, callback: impl Fn(&String) + 'static) -> HandlerId {
        self.0.activated.connect(callback)
    }

    pub fn disconnect_font_activated(&self, handler: HandlerId) -> bool {
        self.0.activated.disconnect(handler)
    }
}

/// One whole-text attribute carrying a font description and optional font features.
fn font_attributes(
    description: TextFontDescriptionValue,
    features: Option<String>,
) -> Result<crate::widget::LabelAttributes, FontChooserError> {
    use crate::text_attributes::{TextTagStyle, TextTagValue};
    let mut style = TextTagStyle::default();
    style.set_property(
        "font-desc",
        TextTagValue::FontDescription(Some(description)),
    )?;
    if let Some(features) = features {
        style.set_property("font-features", TextTagValue::Text(Some(features)))?;
    }
    Ok(crate::widget::LabelAttributes::new(&[
        crate::widget::LabelAttribute {
            start_byte: 0,
            end_byte: usize::MAX,
            style,
        },
    ]))
}

struct FontFeatureGroupSpec {
    title: &'static str,
    radio: bool,
    tags: &'static [&'static str],
}

const FONT_FEATURE_DEFAULT: &[u8; 4] = b"xxxx";
const FONT_LIGATURE_TAGS: &[&str] = &["liga", "dlig", "hlig", "clig"];
const FONT_LETTER_CASE_TAGS: &[&str] = &["smcp", "c2sc", "pcap", "c2pc", "unic", "cpsp", "case"];
const FONT_NUMBER_CASE_TAGS: &[&str] = &["xxxx", "lnum", "onum"];
const FONT_NUMBER_SPACING_TAGS: &[&str] = &["xxxx", "pnum", "tnum"];
const FONT_NUMBER_FORMAT_TAGS: &[&str] = &["zero", "nalt", "frac"];
const FONT_CHARACTER_VARIANT_TAGS: &[&str] = &[
    "swsh", "cswh", "calt", "falt", "hist", "salt", "jalt", "titl", "rand", "ss01", "ss02", "ss03",
    "ss04", "ss05", "ss06", "ss07", "ss08", "ss09", "ss10", "ss11", "ss12", "ss13", "ss14", "ss15",
    "ss16", "ss17", "ss18", "ss19", "ss20",
];
const FONT_FEATURE_GROUPS: [FontFeatureGroupSpec; 6] = [
    FontFeatureGroupSpec {
        title: "Ligatures",
        radio: false,
        tags: FONT_LIGATURE_TAGS,
    },
    FontFeatureGroupSpec {
        title: "Letter Case",
        radio: false,
        tags: FONT_LETTER_CASE_TAGS,
    },
    FontFeatureGroupSpec {
        title: "Number Case",
        radio: true,
        tags: FONT_NUMBER_CASE_TAGS,
    },
    FontFeatureGroupSpec {
        title: "Number Spacing",
        radio: true,
        tags: FONT_NUMBER_SPACING_TAGS,
    },
    FontFeatureGroupSpec {
        title: "Number Formatting",
        radio: false,
        tags: FONT_NUMBER_FORMAT_TAGS,
    },
    FontFeatureGroupSpec {
        title: "Character Variants",
        radio: false,
        tags: FONT_CHARACTER_VARIANT_TAGS,
    },
];
// OpenType layout registry names used by get_feature_display_name.
const FONT_FEATURE_NAMES: &[(&str, &str)] = &[
    ("liga", "Standard Ligatures"),
    ("dlig", "Discretionary Ligatures"),
    ("hlig", "Historical Ligatures"),
    ("clig", "Contextual Ligatures"),
    ("smcp", "Small Capitals"),
    ("c2sc", "Small Capitals From Capitals"),
    ("pcap", "Petite Capitals"),
    ("c2pc", "Petite Capitals From Capitals"),
    ("unic", "Unicase"),
    ("cpsp", "Capital Spacing"),
    ("case", "Case-Sensitive Forms"),
    ("lnum", "Lining Figures"),
    ("onum", "Oldstyle Figures"),
    ("pnum", "Proportional Figures"),
    ("tnum", "Tabular Figures"),
    ("zero", "Slashed Zero"),
    ("nalt", "Alternate Annotation Forms"),
    ("frac", "Fractions"),
    ("swsh", "Swash"),
    ("cswh", "Contextual Swash"),
    ("calt", "Contextual Alternates"),
    ("falt", "Final Glyph on Line Alternates"),
    ("hist", "Historical Forms"),
    ("salt", "Stylistic Alternates"),
    ("jalt", "Justification Alternates"),
    ("titl", "Titling"),
    ("rand", "Randomize"),
];
const FONT_STYLISTIC_SET_PREFIX: &str = "ss";
const FONT_EXAMPLE_ARROW: &str = " ⟶ ";
const FONT_DIGITS_EXAMPLE: &str = "0123456789";
const FONT_CASE_EXAMPLE: &str = "A-B[Cq]";
const FONT_LETTER_CASE_EXAMPLE: &str = "AaBbCc…";
const FONT_ZERO_EXAMPLE: &str = "0";
const FONT_FRACTION_EXAMPLE: &str = "1/2 2/3 7/8";
const FONT_ANNOTATION_EXAMPLE_CHARS: usize = 3;
const FONT_VARIANT_EXAMPLE_CHARS: usize = 10;
const FONT_EXAMPLE_ELLIPSIS: char = '…';
/// find_affected_text scans the font's mapped Basic Multilingual Plane scalars.
const FONT_EXAMPLE_LAST_SCALAR: u32 = 0xFFFF;
const LAYOUT_DEFAULT_SCRIPT: [u8; 4] = *b"DFLT";
const LAYOUT_SCRIPT_FALLBACKS: [[u8; 4]; 3] = [*b"DFLT", *b"dflt", *b"latn"];
const FONT_NAME_WINDOWS_PLATFORM: u16 = 3;
const FONT_NAME_ENGLISH_US: u16 = 0x0409;

/// get_feature_display_name: Default for xxxx, the registry name, or the tag itself.
fn font_feature_display_name(tag: &str) -> String {
    if tag.as_bytes() == FONT_FEATURE_DEFAULT {
        return "Default".to_owned();
    }
    if let Some(number) = tag
        .strip_prefix(FONT_STYLISTIC_SET_PREFIX)
        .and_then(|number| number.parse::<u32>().ok())
    {
        return format!("Stylistic Set {number}");
    }
    FONT_FEATURE_NAMES
        .iter()
        .find(|(name, _)| *name == tag)
        .map_or_else(|| tag.to_owned(), |(_, label)| (*label).to_owned())
}

/// update_feature_example: digits with the feature on for number case and spacing, else
/// "input ⟶ input" with the feature off then on; ligatures and empty inputs get none.
fn font_feature_sample(
    tag: [u8; 4],
    info: &FontLayoutInfo,
) -> Option<(String, Vec<TextShapeFeature>)> {
    let name = std::str::from_utf8(&tag).ok()?;
    if FONT_NUMBER_CASE_TAGS.contains(&name) || FONT_NUMBER_SPACING_TAGS.contains(&name) {
        let feature = TextShapeFeature {
            tag,
            value: 1,
            bytes: None,
        };
        return Some((FONT_DIGITS_EXAMPLE.to_owned(), vec![feature]));
    }
    let input = if name == "case" {
        FONT_CASE_EXAMPLE.to_owned()
    } else if FONT_LETTER_CASE_TAGS.contains(&name) {
        FONT_LETTER_CASE_EXAMPLE.to_owned()
    } else if name == "zero" {
        FONT_ZERO_EXAMPLE.to_owned()
    } else if name == "frac" {
        FONT_FRACTION_EXAMPLE.to_owned()
    } else if name == "nalt" || FONT_CHARACTER_VARIANT_TAGS.contains(&name) {
        info.affected
            .iter()
            .find(|(affected, _)| *affected == tag)
            .map(|(_, text)| text.clone())?
    } else {
        return None;
    };
    if input.is_empty() {
        return None;
    }
    let text = format!("{input}{FONT_EXAMPLE_ARROW}{input}");
    let features = vec![
        TextShapeFeature {
            tag,
            value: 0,
            bytes: Some(0..input.len()),
        },
        TextShapeFeature {
            tag,
            value: 1,
            bytes: Some(text.len() - input.len()..text.len()),
        },
    ];
    Some((text, features))
}

/// Layout facts the tweak page reads from one font: listed tags, font-named stylistic sets
/// and the characters each variant feature substitutes.
#[derive(Default)]
struct FontLayoutInfo {
    tags: Vec<[u8; 4]>,
    names: Vec<([u8; 4], String)>,
    affected: Vec<([u8; 4], String)>,
}

/// find_language_and_script: the first script whose language system names the chooser
/// language, else the default script and language system.
fn layout_language_system(
    scripts: &[&read_fonts::tables::layout::ScriptList<'_>],
    language: Option<&str>,
) -> ([u8; 4], Option<[u8; 4]>) {
    let primary = language
        .and_then(|language| language.split(['-', '_']).next())
        .filter(|primary| !primary.is_empty() && *primary != "und");
    if let Some(primary) = primary {
        for list in scripts {
            for record in list.script_records() {
                let Ok(script) = record.script(list.offset_data()) else {
                    continue;
                };
                for system in script.lang_sys_records() {
                    let tag = system.lang_sys_tag().to_be_bytes();
                    if String::from_utf8_lossy(&tag)
                        .trim_end()
                        .eq_ignore_ascii_case(primary)
                    {
                        return (record.script_tag().to_be_bytes(), Some(tag));
                    }
                }
            }
        }
    }
    (LAYOUT_DEFAULT_SCRIPT, None)
}

/// Feature tags and indices of one table's language system; a missing script falls back to
/// DFLT, dflt and latn and a missing language system to the default one, as HarfBuzz does.
fn layout_features(
    scripts: &read_fonts::tables::layout::ScriptList<'_>,
    features: &read_fonts::tables::layout::FeatureList<'_>,
    script: [u8; 4],
    language: Option<[u8; 4]>,
) -> Vec<([u8; 4], u16)> {
    let records = scripts.script_records();
    let find = |tag: [u8; 4]| {
        records
            .iter()
            .find(|record| record.script_tag().to_be_bytes() == tag)
    };
    let Some(record) = find(script).or_else(|| {
        LAYOUT_SCRIPT_FALLBACKS
            .into_iter()
            .find_map(|tag| find(tag))
    }) else {
        return Vec::new();
    };
    let Ok(table) = record.script(scripts.offset_data()) else {
        return Vec::new();
    };
    let selected = language
        .and_then(|language| {
            table
                .lang_sys_records()
                .iter()
                .find(|system| system.lang_sys_tag().to_be_bytes() == language)
        })
        .map(|system| system.lang_sys(table.offset_data()));
    let Some(Ok(system)) = selected.or_else(|| table.default_lang_sys()) else {
        return Vec::new();
    };
    system
        .feature_indices()
        .iter()
        .filter_map(|index| {
            let index = index.get();
            features
                .feature_records()
                .get(usize::from(index))
                .map(|record| (record.feature_tag().to_be_bytes(), index))
        })
        .collect()
}

/// hb_ot_name_get_utf8 for one name ID, preferring the Windows US English record.
fn font_name_text(font: &Font, name_id: u16) -> Option<String> {
    let records = font.name_records().ok()?;
    let english = crate::font::FontNameLanguage::Platform(FONT_NAME_ENGLISH_US);
    records
        .iter()
        .filter(|record| {
            record.name_id == name_id && record.text.as_ref().is_some_and(|text| !text.is_empty())
        })
        .min_by_key(|record| {
            !(record.platform == FONT_NAME_WINDOWS_PLATFORM && record.language == english)
        })
        .and_then(|record| record.text.clone())
}

/// Glyphs the single, multiple, alternate, ligature and reverse substitutions of a lookup cover.
fn substitution_coverage(
    subtables: read_fonts::tables::gsub::SubstitutionSubtables<'_>,
    glyphs: &mut std::collections::BTreeSet<u16>,
) {
    use read_fonts::tables::gsub::{SingleSubst, SubstitutionSubtables as Subtables};
    let mut add =
        |coverage: Result<read_fonts::tables::layout::CoverageTable<'_>, read_fonts::ReadError>| {
            if let Ok(coverage) = coverage {
                glyphs.extend(coverage.iter().map(|glyph| glyph.to_u16()));
            }
        };
    match subtables {
        Subtables::Single(list) => {
            for subtable in list.iter().flatten() {
                add(match &subtable {
                    SingleSubst::Format1(table) => table.coverage(),
                    SingleSubst::Format2(table) => table.coverage(),
                });
            }
        }
        Subtables::Multiple(list) => list
            .iter()
            .flatten()
            .for_each(|table| add(table.coverage())),
        Subtables::Alternate(list) => list
            .iter()
            .flatten()
            .for_each(|table| add(table.coverage())),
        Subtables::Ligature(list) => list
            .iter()
            .flatten()
            .for_each(|table| add(table.coverage())),
        Subtables::Reverse(list) => list
            .iter()
            .flatten()
            .for_each(|table| add(table.coverage())),
        _ => {}
    }
}

/// find_affected_text: mapped characters whose nominal glyph the feature's lookups substitute.
fn affected_text(
    font: &Font,
    gsub: &read_fonts::tables::gsub::Gsub<'_>,
    feature: &read_fonts::tables::layout::Feature<'_>,
    limit: usize,
) -> String {
    let mut glyphs = std::collections::BTreeSet::new();
    if let Ok(lookups) = gsub.lookup_list() {
        for index in feature.lookup_list_indices() {
            let lookup = lookups.lookups().get(usize::from(index.get()));
            if let Ok(subtables) = lookup.and_then(|lookup| lookup.subtables()) {
                substitution_coverage(subtables, &mut glyphs);
            }
        }
    }
    let mut text = String::new();
    let mut count = 0;
    for scalar in 0..=FONT_EXAMPLE_LAST_SCALAR {
        let Some(character) = char::from_u32(scalar) else {
            continue;
        };
        let Ok(Some(glyph)) = font.glyph_for_char(character) else {
            continue;
        };
        if glyphs.contains(&glyph.value()) {
            text.push(character);
            count += 1;
            if count == limit {
                text.push(FONT_EXAMPLE_ELLIPSIS);
                break;
            }
        }
    }
    text
}

/// GSUB and GPOS feature tags of the language system GTK selects, with GSUB stylistic-set
/// names and affected characters for the annotation and character-variant rows.
fn font_layout_info(font: &Font, language: Option<&str>) -> FontLayoutInfo {
    use read_fonts::TableProvider;
    let bytes = font.source_bytes();
    let Ok(source) = read_fonts::FontRef::new(&bytes) else {
        return FontLayoutInfo::default();
    };
    let gsub = source.gsub().ok();
    let gpos = source.gpos().ok();
    let gsub_lists = gsub
        .as_ref()
        .and_then(|table| Some((table.script_list().ok()?, table.feature_list().ok()?)));
    let gpos_lists = gpos
        .as_ref()
        .and_then(|table| Some((table.script_list().ok()?, table.feature_list().ok()?)));
    let scripts: Vec<_> = gsub_lists
        .iter()
        .chain(gpos_lists.iter())
        .map(|(scripts, _)| scripts)
        .collect();
    let (script, system) = layout_language_system(&scripts, language);
    let gsub_features = gsub_lists
        .as_ref()
        .map(|(scripts, features)| layout_features(scripts, features, script, system))
        .unwrap_or_default();
    let gpos_features = gpos_lists
        .as_ref()
        .map(|(scripts, features)| layout_features(scripts, features, script, system))
        .unwrap_or_default();
    let mut info = FontLayoutInfo {
        tags: gsub_features
            .iter()
            .chain(gpos_features.iter())
            .map(|(tag, _)| *tag)
            .collect(),
        ..FontLayoutInfo::default()
    };
    let (Some(gsub), Some((_, features))) = (gsub.as_ref(), gsub_lists.as_ref()) else {
        return info;
    };
    for (tag, index) in &gsub_features {
        let Some(record) = features.feature_records().get(usize::from(*index)) else {
            continue;
        };
        let Ok(feature) = record.feature(features.offset_data()) else {
            continue;
        };
        if let Some(Ok(read_fonts::tables::layout::FeatureParams::StylisticSet(params))) =
            feature.feature_params()
        {
            if let Some(name) = font_name_text(font, params.ui_name_id().to_u16()) {
                info.names.push((*tag, name));
            }
        }
        let name = String::from_utf8_lossy(tag);
        let limit = if name == "nalt" {
            Some(FONT_ANNOTATION_EXAMPLE_CHARS)
        } else if FONT_CHARACTER_VARIANT_TAGS.contains(&name.as_ref()) {
            Some(FONT_VARIANT_EXAMPLE_CHARS)
        } else {
            None
        };
        if let Some(limit) = limit {
            if !info.affected.iter().any(|(affected, _)| affected == tag) {
                info.affected
                    .push((*tag, affected_text(font, gsub, &feature, limit)));
            }
        }
    }
    info
}

#[derive(Clone)]
pub struct FontChooserWidget(FontChooser);

impl FontChooserWidget {
    pub fn new(map: FontMap) -> Result<Self, FontChooserError> {
        Ok(Self(FontChooser::new(map)?))
    }
}

impl Deref for FontChooserWidget {
    type Target = FontChooser;
    fn deref(&self) -> &FontChooser {
        &self.0
    }
}

impl WidgetObject for FontChooserWidget {
    fn widget_state(&self) -> WidgetState {
        self.0.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.show_all_children()
    }

    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.forall_children()
    }
}

/// Retain this controller while using its Window projection, as with
/// DialogWindow; it owns response leases and titlebar policy.
#[derive(Clone)]
pub struct FontChooserDialog {
    dialog: crate::dialog::DialogWindow,
    chooser: FontChooser,
    ok: Button,
    cancel: Button,
}

impl FontChooserDialog {
    pub fn new(
        title: Option<&str>,
        parent: Option<&Window>,
        map: FontMap,
    ) -> Result<Self, FontChooserError> {
        let dialog = Self::with_chooser(title, FontChooser::new(map)?)?;
        dialog.set_transient_parent(parent)?;
        Ok(dialog)
    }

    pub fn with_settings(
        title: Option<&str>,
        parent: Option<&Window>,
        map: FontMap,
        settings: &crate::settings::Settings,
    ) -> Result<Self, FontChooserError> {
        let chooser = FontChooser::new(map)?;
        chooser.widget().set_settings(Some(settings.clone()))?;
        let dialog = Self::with_chooser(title, chooser)?;
        dialog.set_transient_parent(parent)?;
        Ok(dialog)
    }

    /// Mirrors the GTK template: header choice from settings, Cancel then default Select,
    /// and font-activated answering OK. Responses never hide the dialog by themselves.
    pub fn with_chooser(
        title: Option<&str>,
        chooser: FontChooser,
    ) -> Result<Self, FontChooserError> {
        let settings = chooser.widget().bound_settings()?;
        let dialog =
            crate::dialog::DialogWindow::with_preferences(title, None, None, settings.as_ref())
                .map_err(body_error)?;
        let window = dialog.window();
        window
            .widget()
            .set_constructed_type("GtkFontChooserDialog", "window");
        let cancel = dialog
            .add_button(FONT_DIALOG_CANCEL_LABEL, crate::dialog::ResponseId::CANCEL)
            .map_err(body_error)?;
        let ok = dialog
            .add_button(FONT_DIALOG_SELECT_LABEL, crate::dialog::ResponseId::OK)
            .map_err(body_error)?;
        dialog
            .get_content_area()
            .pack_start(OwnedWidget::new(chooser.clone()), true, true, 0)
            .map_err(body_error)?;
        chooser.widget().set_visible(true)?;
        dialog
            .set_default_response(crate::dialog::ResponseId::OK)
            .map_err(body_error)?;
        // stop_search_cb: Escape in an empty search activates the dialog's Cancel button.
        let source = chooser.downgrade();
        let weak = cancel.downgrade();
        chooser.0.cancel_requested.connect(move |_| {
            if let (Some(button), Some(chooser)) = (weak.upgrade(), source.upgrade()) {
                if let Err(error) = button.activate() {
                    chooser.retain_error(error.into());
                }
            }
        });
        let source = chooser.downgrade();
        let weak = dialog.downgrade();
        chooser.connect_font_activated(move |_| {
            if let Some(dialog) = weak.upgrade() {
                let result = dialog.response(crate::dialog::ResponseId::OK);
                if let (Err(error), Some(chooser)) = (result, source.upgrade()) {
                    chooser.retain_error(body_error(error));
                }
            }
        });
        Ok(Self {
            dialog,
            chooser,
            ok,
            cancel,
        })
    }

    fn set_transient_parent(&self, parent: Option<&Window>) -> Result<(), FontChooserError> {
        self.window().set_transient_for(parent).map_err(body_error)
    }

    pub fn window(&self) -> Window {
        self.dialog.window()
    }

    pub fn dialog(&self) -> crate::dialog::DialogWindow {
        self.dialog.clone()
    }

    pub fn ok_button(&self) -> Button {
        self.ok.clone()
    }

    pub fn cancel_button(&self) -> Button {
        self.cancel.clone()
    }
}

impl Deref for FontChooserDialog {
    type Target = FontChooser;
    fn deref(&self) -> &FontChooser {
        &self.chooser
    }
}

impl WidgetObject for FontChooserDialog {
    fn widget_state(&self) -> WidgetState {
        self.window().widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.window().show_all_children()
    }

    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.window().forall_children()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FontButtonProperty {
    FontName,
    ShowSize,
    ShowStyle,
    Title,
    UseFont,
    UseSize,
}

const FONT_BUTTON_NOTIFY_DETAILS: &[&str] = &[
    "font-name",
    "show-size",
    "show-style",
    "title",
    "use-font",
    "use-size",
];

impl FontButtonProperty {
    fn notify_name(self) -> &'static str {
        match self {
            Self::FontName => "font-name",
            Self::ShowSize => "show-size",
            Self::ShowStyle => "show-style",
            Self::Title => "title",
            Self::UseFont => "use-font",
            Self::UseSize => "use-size",
        }
    }

    fn from_notify(name: &str) -> Option<Self> {
        Some(match name {
            "font-name" => Self::FontName,
            "show-size" => Self::ShowSize,
            "show-style" => Self::ShowStyle,
            "title" => Self::Title,
            "use-font" => Self::UseFont,
            "use-size" => Self::UseSize,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug)]
pub enum FontButtonValue {
    Text(Option<String>),
    Boolean(bool),
}

pub trait FontButtonClass {
    fn font_set(&self, _button: &FontButton) -> Result<(), FontChooserError> {
        Ok(())
    }
}

struct DefaultFontButtonClass;

impl FontButtonClass for DefaultFontButtonClass {}

fn font_button_css(value: &TextFontDescriptionValue, use_size: bool) -> String {
    use crate::text_attributes::{
        TextFontStretch as Stretch, TextFontStyle as Style, TextFontVariant as Variant,
    };
    let description = &value.description;
    let mut css = String::from("* { ");
    if let Some(family) = description
        .family
        .as_ref()
        .filter(|_| value.is_set(TextAttributeKey::Family))
    {
        css.push_str("font-family: ");
        for (index, family) in family.split(',').enumerate() {
            if index != 0 {
                css.push(',');
            }
            css.push('"');
            for character in family
                .trim_matches(|c: char| c.is_ascii_whitespace())
                .chars()
            {
                match character {
                    '"' | '\\' => {
                        css.push('\\');
                        css.push(character);
                    }
                    character if character.is_control() => {
                        css.push_str(&format!("\\{:x} ", character as u32))
                    }
                    character => css.push(character),
                }
            }
            css.push('"');
        }
        css.push_str("; ");
    }
    let style = match description.style {
        Style::Normal => Some("normal"),
        Style::Oblique => Some("oblique"),
        Style::Italic => Some("italic"),
        Style::Other(_) => None,
    };
    let variant = match description.variant {
        Variant::Normal => Some("normal"),
        Variant::SmallCaps => Some("small-caps"),
        _ => None,
    };
    let weight = FONT_BUTTON_CSS_WEIGHTS
        .iter()
        .find(|(weight, _)| *weight == description.weight)
        .map(|(_, weight)| weight.to_string());
    let stretch = match description.stretch {
        Stretch::UltraCondensed => Some("ultra-condensed"),
        Stretch::ExtraCondensed => Some("extra-condensed"),
        Stretch::Condensed => Some("condensed"),
        Stretch::SemiCondensed => Some("semi-condensed"),
        Stretch::Normal => Some("normal"),
        Stretch::SemiExpanded => Some("semi-expanded"),
        Stretch::Expanded => Some("expanded"),
        Stretch::ExtraExpanded => Some("extra-expanded"),
        Stretch::UltraExpanded => Some("ultra-expanded"),
        Stretch::Other(_) => None,
    };
    for (key, name, rule) in [
        (
            TextAttributeKey::Style,
            "font-style",
            style.map(str::to_owned),
        ),
        (
            TextAttributeKey::Variant,
            "font-variant",
            variant.map(str::to_owned),
        ),
        (TextAttributeKey::Weight, "font-weight", weight),
        (
            TextAttributeKey::Stretch,
            "font-stretch",
            stretch.map(str::to_owned),
        ),
    ] {
        if let Some(rule) = rule.filter(|_| value.is_set(key)) {
            css.push_str(&format!("{name}: {rule}; "));
        }
    }
    if use_size && value.is_set(TextAttributeKey::Size) {
        // The source divides Pango integers before emitting pt, including for
        // absolute descriptions. The CSS cascade resolves those points at DPI.
        css.push_str(&format!(
            "font-size: {}pt; ",
            description.size / TEXT_FONT_SCALE
        ));
    }
    css.push('}');
    css
}

/// Formats a size like C printf "%2.4g": four significant digits, trailing zeros removed,
/// exponent form outside 1e-4..1e4, right-aligned in at least two columns.
fn font_size_caption(value: f64) -> String {
    let text = if value == 0.0 || !value.is_finite() {
        format!("{value}")
    } else {
        let exponent = value.abs().log10().floor() as i32;
        let trim = |text: String| {
            if text.contains('.') {
                text.trim_end_matches('0').trim_end_matches('.').to_owned()
            } else {
                text
            }
        };
        if !(FONT_SIZE_CAPTION_MIN_EXPONENT..FONT_SIZE_CAPTION_DIGITS).contains(&exponent) {
            let formatted = format!("{:.*e}", (FONT_SIZE_CAPTION_DIGITS - 1) as usize, value);
            let (mantissa, power) = formatted
                .split_once('e')
                .unwrap_or((formatted.as_str(), "0"));
            let power: i32 = power.parse().unwrap_or_default();
            let sign = if power < 0 { '-' } else { '+' };
            format!("{}e{sign}{:02}", trim(mantissa.to_owned()), power.abs())
        } else {
            let decimals = (FONT_SIZE_CAPTION_DIGITS - 1 - exponent).max(0) as usize;
            trim(format!("{value:.decimals$}"))
        }
    };
    format!("{text:>width$}", width = FONT_SIZE_CAPTION_WIDTH)
}

struct FontButtonInner {
    body: WidgetBox,
    button: Button,
    font_label: Label,
    size_label: Label,
    caption_body: WidgetBox,
    font_provider: RefCell<Option<crate::css::CssProvider>>,
    chooser: FontChooser,
    class: Rc<dyn FontButtonClass>,
    title: RefCell<Option<String>>,
    show_size: Cell<bool>,
    show_style: Cell<bool>,
    use_font: Cell<bool>,
    use_size: Cell<bool>,
    dialog: RefCell<Option<FontChooserDialog>>,
    font_set: Signal<FontButton>,
    source_error: RefCell<Option<FontChooserError>>,
    /// Set while a dialog result is applied: its notifies follow GTK's response order instead.
    accepting: Cell<bool>,
}

#[derive(Clone)]
pub struct FontButton(Rc<FontButtonInner>);

#[derive(Clone)]
pub struct WeakFontButton(Weak<FontButtonInner>);

impl WeakFontButton {
    pub fn upgrade(&self) -> Option<FontButton> {
        self.0.upgrade().map(FontButton)
    }
}

impl WidgetObject for FontButton {
    fn connect_action_activation(
        &self,
        callback: crate::widget_object::WidgetActivationObserver,
    ) -> Result<
        Option<crate::widget_object::WidgetActivationConnection>,
        crate::widget_object::WidgetActivationError,
    > {
        let source = self.button();
        let handler = source
            .connect_clicked(move |_| callback())
            .map_err(crate::widget_object::WidgetActivationError::Widget)?;
        Ok(Some(crate::widget_object::WidgetActivationConnection::new(
            self.widget(),
            move || {
                source.disconnect_clicked(handler);
            },
        )))
    }

    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.body.show_all_children()
    }

    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.body.forall_children()
    }
}

impl FontButton {
    pub fn new(map: FontMap) -> Result<Self, FontChooserError> {
        Self::with_class(map, Rc::new(DefaultFontButtonClass))
    }

    pub fn new_with_font(map: FontMap, font: &str) -> Result<Self, FontChooserError> {
        let button = Self::new(map)?;
        button.set_font_name(font)?;
        Ok(button)
    }

    pub fn with_class(
        map: FontMap,
        class: Rc<dyn FontButtonClass>,
    ) -> Result<Self, FontChooserError> {
        let chooser = FontChooser::new(map)?;
        chooser.apply_description(
            TextFontDescriptionValue::from_string(DEFAULT_FONT_BUTTON_NAME)?,
            true,
            false,
        )?;
        let body = WidgetBox::new(BoxOrientation::Horizontal, 0);
        let button = Button::new("");
        button
            .widget()
            .set_constructed_type("GtkFontButton", "button");
        let caption_body = WidgetBox::new(BoxOrientation::Horizontal, 0);
        let font_label = Label::new("");
        let size_label = Label::new("");
        caption_body
            .add(OwnedWidget::new(font_label.clone()))
            .map_err(body_error)?;
        caption_body
            .add(OwnedWidget::new(size_label.clone()))
            .map_err(body_error)?;
        font_label.widget().set_no_show_all(true)?;
        size_label.widget().set_no_show_all(true)?;
        button.set_child(Some(&OwnedWidget::new(caption_body.clone())))?;
        body.add(OwnedWidget::new(button.clone()))
            .map_err(body_error)?;
        button.widget().set_visible(true)?;
        caption_body.widget().set_visible(true)?;
        font_label.widget().set_visible(true)?;
        font_label
            .widget()
            .set_font_map(Some(&chooser.effective_map()))?;
        font_label.widget().set_text_render_services(Some(Rc::new(
            crate::widget::LabelRenderServices::new(TextShapingConfig::new(
                chooser.0.policy.script,
            )),
        )))?;
        font_label
            .widget()
            .get_style_context()
            .map_err(body_error)?;
        let owner = Self(Rc::new(FontButtonInner {
            body,
            button,
            font_label,
            size_label,
            caption_body,
            font_provider: RefCell::new(None),
            chooser,
            class,
            title: RefCell::new(Some("Pick a Font".to_owned())),
            show_size: Cell::new(true),
            show_style: Cell::new(true),
            use_font: Cell::new(false),
            use_size: Cell::new(false),
            dialog: RefCell::new(None),
            font_set: Signal::new(),
            source_error: RefCell::new(None),
            accepting: Cell::new(false),
        }));
        let weak = owner.downgrade();
        owner.0.button.connect_clicked(move |_| {
            if let Some(owner) = weak.upgrade() {
                if let Err(error) = owner.open_dialog() {
                    owner.retain_error(error);
                }
            }
        })?;
        let weak = owner.downgrade();
        owner.0.chooser.connect_property_changed(move |property| {
            if !matches!(
                property,
                FontChooserProperty::Font | FontChooserProperty::FontDescription
            ) {
                return;
            }
            if let Some(owner) = weak.upgrade() {
                match owner.synchronize() {
                    // GtkFontButton notifies font-name, font-desc and font (the interface
                    // properties) for one font change, in that order.
                    Ok(())
                        if *property == FontChooserProperty::Font && !owner.0.accepting.get() =>
                    {
                        let widget = owner.widget();
                        let _freeze = widget.freeze_notify();
                        widget.notify_property("font");
                        widget.notify_property("font-desc");
                        owner.notify_property(FontButtonProperty::FontName);
                    }
                    Ok(()) => {}
                    Err(error) => owner.retain_error(error),
                }
            }
        });
        let weak = owner.downgrade();
        owner.0.chooser.0.catalog_changed.connect(move |_| {
            if let Some(owner) = weak.upgrade() {
                if let Err(error) = owner.synchronize() {
                    owner.retain_error(error);
                }
            }
        });
        let weak = owner.downgrade();
        owner.widget().connect_changed(move |change| {
            if matches!(change, WidgetChange::Destroyed) {
                if let Some(owner) = weak.upgrade() {
                    // As GObject's dispose: font-set handlers go, also those pending.
                    owner.0.font_set.disconnect_all();
                    owner.0.chooser.widget().destroy();
                    let dialog = owner.0.dialog.borrow().clone();
                    if let Some(dialog) = dialog {
                        dialog.window().widget().destroy();
                    }
                }
            }
        })?;
        owner.synchronize()?;
        Ok(owner)
    }

    pub fn widget(&self) -> WidgetState {
        self.0.body.widget()
    }

    pub fn button(&self) -> Button {
        self.0.button.clone()
    }

    pub fn chooser(&self) -> FontChooser {
        self.0.chooser.clone()
    }

    pub fn downgrade(&self) -> WeakFontButton {
        WeakFontButton(Rc::downgrade(&self.0))
    }

    fn retain_error(&self, error: FontChooserError) {
        self.0.source_error.replace(Some(error));
    }

    /// Take the last failure from a signal-driven update (click, chooser change, dialog OK).
    pub fn take_source_error(&self) -> Option<FontChooserError> {
        self.0.source_error.take()
    }

    pub fn font_name(&self) -> String {
        self.0.chooser.font()
    }

    pub fn set_font_name(&self, font: &str) -> Result<bool, FontChooserError> {
        self.widget().ensure_live()?;
        valid_text(font)?;
        let value = TextFontDescriptionValue::from_string(font)?;
        self.0.chooser.apply_description(value, true, false)?;
        let dialog = self.0.dialog.borrow().clone();
        if let Some(dialog) = dialog.filter(|dialog| !dialog.window().widget().is_destroyed()) {
            let value = self.0.chooser.0.state.borrow().description.clone();
            dialog.chooser.set_font_description_value(Some(&value))?;
        }
        Ok(true)
    }

    pub fn show_size(&self) -> bool {
        self.0.show_size.get()
    }

    pub fn show_style(&self) -> bool {
        self.0.show_style.get()
    }

    pub fn use_font(&self) -> bool {
        self.0.use_font.get()
    }

    pub fn use_size(&self) -> bool {
        self.0.use_size.get()
    }

    pub fn title(&self) -> Option<String> {
        self.0.title.borrow().clone()
    }

    pub fn set_title(&self, title: Option<&str>) -> Result<(), FontChooserError> {
        self.widget().ensure_live()?;
        if let Some(title) = title {
            valid_text(title)?;
        }
        drop(self.0.title.replace(title.map(str::to_owned)));
        let dialog = self.0.dialog.borrow().clone();
        if let Some(dialog) = dialog {
            dialog.window().set_title(title).map_err(body_error)?;
        }
        self.notify_property(FontButtonProperty::Title);
        Ok(())
    }

    /// Terminal destroy: a destroyed button refuses every flag, the font-request ones too.
    fn set_flag(&self, property: FontButtonProperty, value: bool) -> Result<(), FontChooserError> {
        self.widget().ensure_live()?;
        let flag = match property {
            FontButtonProperty::ShowSize => &self.0.show_size,
            FontButtonProperty::ShowStyle => &self.0.show_style,
            FontButtonProperty::UseFont => &self.0.use_font,
            FontButtonProperty::UseSize => &self.0.use_size,
            _ => return Err(FontChooserError::Unsupported),
        };
        let font_property = matches!(
            property,
            FontButtonProperty::UseFont | FontButtonProperty::UseSize
        );
        if flag.replace(value) == value {
            return Ok(());
        }
        if font_property {
            self.synchronize_font_provider()?;
        } else {
            self.synchronize()?;
        }
        self.notify_property(property);
        Ok(())
    }

    pub fn set_show_size(&self, value: bool) -> Result<(), FontChooserError> {
        self.set_flag(FontButtonProperty::ShowSize, value)
    }

    pub fn set_show_style(&self, value: bool) -> Result<(), FontChooserError> {
        self.set_flag(FontButtonProperty::ShowStyle, value)
    }

    pub fn set_use_font(&self, value: bool) -> Result<(), FontChooserError> {
        self.set_flag(FontButtonProperty::UseFont, value)
    }

    pub fn set_use_size(&self, value: bool) -> Result<(), FontChooserError> {
        self.set_flag(FontButtonProperty::UseSize, value)
    }

    pub fn set_property(
        &self,
        property: FontButtonProperty,
        value: FontButtonValue,
    ) -> Result<(), FontChooserError> {
        let _freeze = self.widget().freeze_property_notify();
        match (property, value) {
            // font-name has no explicit-notify flag: an equal write still notifies it.
            (FontButtonProperty::FontName, FontButtonValue::Text(Some(value))) => {
                self.set_font_name(&value)?;
                self.notify_property(FontButtonProperty::FontName);
                Ok(())
            }
            (FontButtonProperty::Title, FontButtonValue::Text(value)) => {
                self.set_title(value.as_deref())
            }
            (property, FontButtonValue::Boolean(value)) => self.set_flag(property, value),
            _ => Err(FontChooserError::Unsupported),
        }
    }

    pub fn caption_widget(&self) -> WidgetState {
        self.0.font_label.widget().clone()
    }

    pub fn size_label(&self) -> Label {
        self.0.size_label.clone()
    }

    pub fn caption_body(&self) -> WidgetBox {
        self.0.caption_body.clone()
    }

    fn caption(&self) -> String {
        let face = self.0.chooser.selected_face_default();
        let family = face.as_ref().map_or("None", |face| face.family.name());
        if self.show_style() {
            format!("{} {}", family, face.as_ref().map_or("", FontFace::name))
        } else {
            family.to_owned()
        }
    }

    /// Install, reload or remove the caption's retained use-font CSS provider.
    fn synchronize_font_provider(&self) -> Result<(), FontChooserError> {
        let desired = self.use_font().then(|| {
            font_button_css(
                &self.0.chooser.0.state.borrow().description,
                self.use_size(),
            )
        });
        if desired.is_none() && self.0.font_provider.borrow().is_none() {
            return Ok(());
        }
        let label = self.0.font_label.widget();
        let context = if label.is_destroyed() {
            label
                .retained_style_context()
                .ok_or(WidgetError::Destroyed)?
        } else {
            label.get_style_context().map_err(body_error)?
        };
        match desired {
            Some(rule) => {
                let existing = self.0.font_provider.borrow().clone();
                let provider = match existing {
                    Some(provider) => provider,
                    None => {
                        let source = crate::css::CssProvider::new();
                        self.0.font_provider.replace(Some(source.clone()));
                        context.add_css_provider(&source, FONT_BUTTON_STYLE_PRIORITY);
                        source
                    }
                };
                // Reload the original provider, preserving equal-priority insertion
                // order against application providers attached after this one.
                provider
                    .load_from_data(&rule, FONT_BUTTON_STYLE_PRIORITY)
                    .map_err(body_error)?;
            }
            None => {
                let retired = self.0.font_provider.take();
                if let Some(provider) = retired {
                    context.remove_css_provider(&provider);
                }
            }
        }
        if !label.is_destroyed() {
            label.queue_resize().map_err(body_error)?;
            label.queue_draw().map_err(body_error)?;
        }
        Ok(())
    }

    fn synchronize(&self) -> Result<(), FontChooserError> {
        self.widget().ensure_live()?;
        self.0.font_label.set_text(self.caption())?;
        self.0
            .font_label
            .widget()
            .set_font_map(Some(&self.0.chooser.effective_map()))?;
        if self.show_size() {
            let description = self.0.chooser.font_desc();
            self.0.size_label.set_text(format!(
                "{}{}",
                font_size_caption(f64::from(description.size) / f64::from(TEXT_FONT_SCALE)),
                if description.absolute_size { "px" } else { "" }
            ))?;
        }
        self.0.size_label.widget().set_visible(self.show_size())?;
        self.synchronize_font_provider()
    }

    /// GTK clicked handler: a hidden dialog first takes the button font, then is presented.
    /// Responses hide it (OK also applies and emits font-set); deletion keeps it alive.
    pub fn open_dialog(&self) -> Result<FontChooserDialog, FontChooserError> {
        self.widget().ensure_live()?;
        let existing = self.0.dialog.borrow().clone();
        let dialog = match existing.filter(|dialog| !dialog.window().widget().is_destroyed()) {
            Some(dialog) => dialog,
            None => self.create_dialog()?,
        };
        if !dialog.window().widget().is_visible() {
            let value = self.0.chooser.0.state.borrow().description.clone();
            dialog.chooser.set_font_description_value(Some(&value))?;
        }
        dialog.window().widget().set_visible(true)?;
        Ok(dialog)
    }

    fn create_dialog(&self) -> Result<FontChooserDialog, FontChooserError> {
        let chooser = FontChooser::new(self.0.chooser.effective_map())?;
        chooser.set_level(self.0.chooser.level())?;
        chooser.set_language_value(self.0.chooser.get_language().as_deref())?;
        if let Some(settings) = self.widget().bound_settings()? {
            chooser.widget().set_settings(Some(settings))?;
        }
        let dialog = FontChooserDialog::with_chooser(self.title().as_deref(), chooser)?;
        // As gtk_font_button_clicked: a Window toplevel becomes the parent and lends its modality.
        if let Some(parent) = self.widget().containing_window()? {
            dialog.set_transient_parent(Some(&parent))?;
            dialog
                .window()
                .inherit_modality(&parent)
                .map_err(body_error)?;
        }
        let weak = self.downgrade();
        let source = dialog.chooser.downgrade();
        dialog.dialog().connect_response(move |(dialog, response)| {
            let Some(owner) = weak.upgrade() else {
                return;
            };
            let mut result: Result<(), FontChooserError> = dialog
                .window()
                .widget()
                .set_visible(false)
                .map_err(Into::into);
            if *response == crate::dialog::ResponseId::OK {
                result = result.and_then(|()| {
                    source
                        .upgrade()
                        .and_then(|chooser| chooser.get_font_desc())
                        .ok_or(FontChooserError::NoFont)
                        .and_then(|value| owner.accept_font_description_value(&value))
                });
            }
            if let Err(error) = result {
                owner.retain_error(error);
            }
        });
        dialog
            .window()
            .widget()
            .connect_specific_event(crate::widget::WidgetEventKind::Delete, |_| true)?;
        drop(self.0.dialog.replace(Some(dialog.clone())));
        Ok(dialog)
    }

    pub fn accept_font(&self, description: &TextFontDescription) -> Result<(), FontChooserError> {
        let description = TextFontDescriptionValue::from_description(description.clone())?;
        self.accept_font_description_value(&description)
    }

    /// Apply a dialog result, run the class font-set handler, then font-set observers.
    pub fn accept_font_description_value(
        &self,
        description: &TextFontDescriptionValue,
    ) -> Result<(), FontChooserError> {
        let description = TextFontDescriptionValue::new(
            description.description.clone(),
            &description.fields().collect::<Vec<_>>(),
        )?;
        self.widget().ensure_live()?;
        self.0.accepting.set(true);
        let applied = self.0.chooser.apply_description(description, true, false);
        self.0.accepting.set(false);
        applied?;
        self.synchronize()?;
        // GTK's response notifies font, font-desc and font-name, changed or not, unfrozen.
        let widget = self.widget();
        widget.notify_property("font");
        widget.notify_property("font-desc");
        self.notify_property(FontButtonProperty::FontName);
        self.0.class.font_set(self)?;
        self.0.font_set.emit(self);
        Ok(())
    }

    pub fn connect_font_set(&self, callback: impl Fn(&FontButton) + 'static) -> HandlerId {
        self.0.font_set.connect(callback)
    }

    pub fn disconnect_font_set(&self, handler: HandlerId) -> bool {
        self.0.font_set.disconnect(handler)
    }

    pub fn connect_property_changed(
        &self,
        callback: impl Fn(&FontButtonProperty) + 'static,
    ) -> HandlerId {
        self.widget()
            .connect_notify_details(FONT_BUTTON_NOTIFY_DETAILS, move |event| {
                if let Some(property) = FontButtonProperty::from_notify(event.name) {
                    callback(&property);
                }
            })
    }

    pub fn disconnect_property_changed(&self, handler: HandlerId) -> bool {
        self.widget().disconnect_notify(handler)
    }

    fn notify_property(&self, property: FontButtonProperty) {
        self.widget().notify_property(property.notify_name());
    }
}

struct FontSelectionInner {
    body: WidgetBox,
    /// The selection model: catalog, filtering, description and exact-face preview shaping.
    chooser: FontChooser,
    size_entry: Entry,
    preview_entry: Entry,
    /// The preview entry's own buffer, read after the entry's dispose (GTK keeps the text).
    preview_buffer: crate::editable::EditableBuffer,
    preview: DrawingArea,
    lists: [crate::tree_view::TreeView; FONT_SELECTION_LIST_COUNT],
    choices: RefCell<[Vec<FontSelectionChoice>; FONT_SELECTION_LIST_COUNT]>,
    labels: RefCell<[Vec<String>; FONT_SELECTION_LIST_COUNT]>,
    /// The lists no longer reflect the chooser's rows or description.
    lists_dirty: Cell<bool>,
    syncing_lists: Cell<bool>,
    setting_font_name: Cell<bool>,
    /// GTK's selection has no face until a screen loads its lists (screen-changed reloads and
    /// selects the current font, "Sans 10" by default); until then it names DEFAULT_FONT_NAME.
    loaded: Cell<bool>,
    /// A toplevel dialog always has GTK's default screen, even before it is shown.
    toplevel_screen: Cell<bool>,
    font_name_changed: Signal<FontSelection>,
    error: RefCell<Option<FontChooserError>>,
}

const FONT_SELECTION_LIST_COUNT: usize = 3;
const FONT_FAMILY_LIST: usize = 0;
const FONT_FACE_LIST: usize = 1;
const FONT_SIZE_LIST: usize = 2;
const LEGACY_FONT_SIZES: &[i32] = &[
    6, 7, 8, 9, 10, 11, 12, 13, 14, 16, 18, 20, 22, 24, 26, 28, 32, 36, 40, 48, 56, 64, 72,
];
const LEGACY_FONT_SIZE: f64 = 12.0;
const LEGACY_PREVIEW_TEXT: &str = "abcdefghijk ABCDEFGHIJK";
const LEGACY_SELECTION_SPACING: i16 = 12;
const LEGACY_TABLE_ROW_SPACING: u32 = 6;
const LEGACY_TABLE_COLUMN_SPACING: u32 = 12;
const LEGACY_PREVIEW_SPACING: i16 = 6;
const LEGACY_FONT_LIST_WIDTH: i32 = 190;
const LEGACY_FONT_STYLE_LIST_WIDTH: i32 = 170;
const LEGACY_FONT_SIZE_LIST_WIDTH: i32 = 60;
const LEGACY_FONT_LIST_HEIGHT: i32 = 136;
const LEGACY_SIZE_ENTRY_WIDTH: i32 = 20;
const LEGACY_INITIAL_PREVIEW_HEIGHT: i32 = 44;
const LEGACY_MAX_PREVIEW_HEIGHT: i32 = 300;
const LEGACY_MIN_SIZE: f64 = 0.1;
const LEGACY_SIZE_ROUNDING: f64 = 0.5;
const LEGACY_LIST_TITLES: [&str; FONT_SELECTION_LIST_COUNT] = ["Family", "Style", "Size"];
const LEGACY_LIST_LABELS: [&str; FONT_SELECTION_LIST_COUNT] = ["_Family:", "_Style:", "Si_ze:"];
const LEGACY_PREVIEW_LABEL: &str = "_Preview:";

#[derive(Clone)]
enum FontSelectionChoice {
    Family(String),
    Face(TextFontDescription),
    Size(i32),
}

/// atof: the longest leading decimal prefix after spaces, else zero.
fn leading_number(text: &str) -> f64 {
    let text = text.trim_start();
    (0..=text.len())
        .rev()
        .filter(|end| text.is_char_boundary(*end))
        .find_map(|end| text[..end].parse::<f64>().ok())
        .filter(|value| value.is_finite())
        .unwrap_or(0.0)
}

/// One decimal, trailing zeros and a trailing point removed, as the legacy size entry shows.
fn legacy_size_text(size: i32) -> String {
    let text = format!("{:.1}", f64::from(size) / f64::from(TEXT_FONT_SCALE));
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// gtk_font_selection_init list: one text column, no headers, browse selection, in a
/// shadowed scroller of the given width and the shared list height.
fn legacy_font_list(
    title: &str,
    width: i32,
    horizontal: crate::scrolled_window::ScrolledWindowPolicy,
) -> Result<(crate::tree_view::TreeView, ScrolledWindow), FontChooserError> {
    let view = crate::tree_view::TreeView::new().map_err(body_error)?;
    let renderer = crate::cell_renderer::CellRendererText::new();
    let column = crate::tree_view_column::TreeViewColumn::new_with_attributes(
        title,
        &renderer.renderer(),
        &[("text", 0)],
    )
    .map_err(body_error)?;
    view.append_column(&column).map_err(body_error)?;
    view.set_headers_visible(false).map_err(body_error)?;
    view.get_selection()
        .set_mode(crate::list_selection::ListSelectionMode::Browse)
        .map_err(body_error)?;
    let scroller = ScrolledWindow::new().map_err(body_error)?;
    scroller
        .set_shadow_type(crate::frame::FrameShadowType::In)
        .map_err(body_error)?;
    scroller
        .set_policies(crate::scrolled_window::ScrolledWindowPolicies {
            horizontal,
            vertical: crate::scrolled_window::ScrolledWindowPolicy::Always,
        })
        .map_err(body_error)?;
    scroller
        .widget()
        .set_size_request(width, LEGACY_FONT_LIST_HEIGHT)
        .map_err(body_error)?;
    scroller
        .set_child(Some(OwnedWidget::new(view.clone())))
        .map_err(body_error)?;
    show_widgets(&[view.widget(), scroller.widget()])?;
    Ok((view, scroller))
}

fn legacy_label(text: &str, target: &WidgetState) -> Result<Label, FontChooserError> {
    let label = Label::new_with_mnemonic(text)?;
    label.set_mnemonic_widget(Some(target))?;
    label.set_xalign(0.0).map_err(body_error)?;
    label
        .widget()
        .set_alignment(WidgetLayoutAxis::Horizontal, WidgetAlignment::Start)
        .map_err(body_error)?;
    label.widget().set_visible(true)?;
    Ok(label)
}

#[derive(Clone)]
pub struct FontSelection(Rc<FontSelectionInner>);

impl FontSelection {
    /// gtk_font_selection_init: a 3x3 table of mnemonic labels, the size entry and the
    /// family, style and size lists, then the labeled preview entry; 12 points by default.
    pub fn new(map: FontMap) -> Result<Self, FontChooserError> {
        let chooser = FontChooser::new(map)?;
        let body = WidgetBox::new(BoxOrientation::Vertical, LEGACY_SELECTION_SPACING);
        body.widget()
            .set_constructed_type("GtkFontSelection", "box");
        let size_entry = Entry::new("").map_err(body_error)?;
        size_entry
            .widget()
            .set_size_request(LEGACY_SIZE_ENTRY_WIDTH, -1)
            .map_err(body_error)?;
        let automatic = crate::scrolled_window::ScrolledWindowPolicy::Automatic;
        let (family_list, family_scroller) =
            legacy_font_list(LEGACY_LIST_TITLES[0], LEGACY_FONT_LIST_WIDTH, automatic)?;
        let (face_list, face_scroller) = legacy_font_list(
            LEGACY_LIST_TITLES[1],
            LEGACY_FONT_STYLE_LIST_WIDTH,
            automatic,
        )?;
        let (size_list, size_scroller) = legacy_font_list(
            LEGACY_LIST_TITLES[2],
            LEGACY_FONT_SIZE_LIST_WIDTH,
            crate::scrolled_window::ScrolledWindowPolicy::Never,
        )?;
        let table = Grid::new();
        table
            .set_row_spacing(LEGACY_TABLE_ROW_SPACING)
            .map_err(body_error)?;
        table
            .set_column_spacing(LEGACY_TABLE_COLUMN_SPACING)
            .map_err(body_error)?;
        let targets = [
            family_list.widget(),
            face_list.widget(),
            size_entry.widget(),
        ];
        for (column, (text, target)) in LEGACY_LIST_LABELS.iter().zip(&targets).enumerate() {
            let label = legacy_label(text, target)?;
            table
                .attach_object(OwnedWidget::new(label), grid_cell(column as i32, 0, 1)?)
                .map_err(body_error)?;
        }
        let tall = |left| GridAttachment::new(left, 1, 1, 2).map_err(body_error);
        for (object, cell) in [
            (OwnedWidget::new(size_entry.clone()), grid_cell(2, 1, 1)?),
            (OwnedWidget::new(family_scroller.clone()), tall(0)?),
            (OwnedWidget::new(face_scroller.clone()), tall(1)?),
            (OwnedWidget::new(size_scroller.clone()), grid_cell(2, 2, 1)?),
        ] {
            object.widget_state().set_visible(true)?;
            table.attach_object(object, cell).map_err(body_error)?;
        }
        for scroller in [&family_scroller, &face_scroller] {
            expand(&scroller.widget(), WidgetLayoutAxis::Horizontal)?;
            expand(&scroller.widget(), WidgetLayoutAxis::Vertical)?;
        }
        expand(&size_scroller.widget(), WidgetLayoutAxis::Vertical)?;
        let preview_buffer =
            crate::editable::EditableBuffer::new(LEGACY_PREVIEW_TEXT).map_err(body_error)?;
        let preview_entry = Entry::new_with_buffer(&preview_buffer).map_err(body_error)?;
        preview_entry
            .widget()
            .set_size_request(-1, LEGACY_INITIAL_PREVIEW_HEIGHT)
            .map_err(body_error)?;
        let preview = DrawingArea::new();
        let preview_box = WidgetBox::new(BoxOrientation::Vertical, LEGACY_PREVIEW_SPACING);
        let preview_label = legacy_label(LEGACY_PREVIEW_LABEL, &preview_entry.widget())?;
        for object in [
            OwnedWidget::new(preview_label),
            OwnedWidget::new(preview_entry.clone()),
            OwnedWidget::new(preview.clone()),
        ] {
            object.widget_state().set_visible(true)?;
            preview_box
                .pack_start(object, false, true, 0)
                .map_err(body_error)?;
        }
        body.pack_start(OwnedWidget::new(table.clone()), true, true, 0)
            .map_err(body_error)?;
        body.pack_start(OwnedWidget::new(preview_box.clone()), false, true, 0)
            .map_err(body_error)?;
        show_widgets(&[table.widget(), preview_box.widget()])?;
        let selection = Self(Rc::new(FontSelectionInner {
            body,
            chooser,
            size_entry,
            preview_entry,
            preview_buffer,
            preview,
            lists: [family_list, face_list, size_list],
            choices: RefCell::new(std::array::from_fn(|_| Vec::new())),
            labels: RefCell::new(std::array::from_fn(|_| Vec::new())),
            lists_dirty: Cell::new(true),
            syncing_lists: Cell::new(false),
            setting_font_name: Cell::new(false),
            loaded: Cell::new(false),
            toplevel_screen: Cell::new(false),
            font_name_changed: Signal::new(),
            error: RefCell::new(None),
        }));
        selection.connect_lists()?;
        selection.connect_entries()?;
        selection.connect_chooser();
        selection.set_size(
            (LEGACY_FONT_SIZE * f64::from(TEXT_FONT_SCALE)) as i32,
            false,
        )?;
        selection.sync_lists()?;
        selection.refresh_size_and_preview()?;
        Ok(selection)
    }

    fn record(&self, result: Result<(), FontChooserError>) {
        if let Err(error) = result {
            self.0.error.replace(Some(error));
        }
    }

    // Selecting a family keeps the closest style, a style keeps the size, and a size row sets
    // the size; activating any row activates the toplevel's default widget.
    fn connect_lists(&self) -> Result<(), FontChooserError> {
        for index in 0..FONT_SELECTION_LIST_COUNT {
            let weak = Rc::downgrade(&self.0);
            self.0.lists[index]
                .get_selection()
                .connect_changed(move |change| {
                    let Some(inner) = weak.upgrade() else {
                        return;
                    };
                    if inner.syncing_lists.get() || inner.lists_dirty.get() {
                        return;
                    }
                    let row = change
                        .selected
                        .first()
                        .and_then(|path| path.indices().first())
                        .and_then(|row| usize::try_from(*row).ok());
                    let choice =
                        row.and_then(|row| inner.choices.borrow()[index].get(row).cloned());
                    if let Some(choice) = choice {
                        let selection = FontSelection(inner);
                        let result = selection.choose(choice);
                        selection.record(result);
                    }
                });
            let weak = Rc::downgrade(&self.0);
            self.0.lists[index].connect_row_activated(move |_| {
                if let Some(inner) = weak.upgrade() {
                    let selection = FontSelection(inner);
                    let result = selection.activate_default();
                    selection.record(result);
                }
            });
        }
        Ok(())
    }

    fn connect_entries(&self) -> Result<(), FontChooserError> {
        let weak = Rc::downgrade(&self.0);
        self.0.size_entry.connect_activate(move |_| {
            if let Some(inner) = weak.upgrade() {
                let selection = FontSelection(inner);
                let result = selection.size_activated(true);
                selection.record(result);
            }
        });
        let weak = Rc::downgrade(&self.0);
        self.0.size_entry.widget().connect_specific_event(
            crate::widget::WidgetEventKind::FocusOut,
            move |_| {
                if let Some(inner) = weak.upgrade() {
                    let selection = FontSelection(inner);
                    let result = selection.size_activated(false);
                    selection.record(result);
                }
                false
            },
        )?;
        let weak = Rc::downgrade(&self.0);
        self.0
            .preview_entry
            .editable()
            .connect_text_changed(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.preview.queue_draw();
                }
            });
        let weak = Rc::downgrade(&self.0);
        self.0.preview.connect_draw(move |_, canvas| {
            let Some(inner) = weak.upgrade() else {
                return Ok(DrawingAreaDrawControl::Continue);
            };
            let text = inner.preview_entry.editable().text();
            let fills = inner
                .chooser
                .preview_fills(Some(&text), None)
                .map_err(|error| {
                    inner.error.replace(Some(error));
                    DrawingAreaError::CallbackRejected(FONT_PREVIEW_REJECTION)
                })?;
            for fill in fills {
                canvas.fill_path(fill.path, fill.color, fill.rule)?;
            }
            Ok(DrawingAreaDrawControl::Handled)
        });
        Ok(())
    }

    fn connect_chooser(&self) {
        let weak = Rc::downgrade(&self.0);
        self.0.chooser.connect_property_changed(move |property| {
            if *property != FontChooserProperty::FontDescription {
                return;
            }
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let selection = FontSelection(inner.clone());
            inner.lists_dirty.set(true);
            let result = selection
                .sync_lists()
                .and_then(|()| selection.refresh_size_and_preview());
            selection.record(result);
            if !inner.setting_font_name.get() && !selection.widget().is_destroyed() {
                inner.font_name_changed.emit(&selection);
            }
        });
        let weak = Rc::downgrade(&self.0);
        self.0.chooser.0.catalog_changed.connect(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.lists_dirty.set(true);
                let selection = FontSelection(inner);
                let result = selection.sync_lists();
                selection.record(result);
            }
        });
    }

    /// gtk_font_selection_select_family/face/size.
    fn choose(&self, choice: FontSelectionChoice) -> Result<(), FontChooserError> {
        let size = self.0.chooser.font_desc().size;
        match choice {
            FontSelectionChoice::Family(family) => {
                let current = self.0.chooser.font_desc();
                let faces = self.family_faces(&family);
                let face = faces
                    .iter()
                    .find(|face| legacy_same_style(&face.description, &current))
                    .or_else(|| faces.first());
                match face {
                    Some(face) => self.select_face(face, size),
                    None => Ok(()),
                }
            }
            FontSelectionChoice::Face(face) => {
                let family = face.family.clone().unwrap_or_default();
                let faces = self.family_faces(&family);
                match faces
                    .iter()
                    .find(|candidate| legacy_same_style(&candidate.description, &face))
                {
                    Some(face) => self.select_face(face, size),
                    None => Ok(()),
                }
            }
            FontSelectionChoice::Size(points) => self.set_size(points * TEXT_FONT_SCALE, false),
        }
    }

    /// The visible faces of one family in legacy style order.
    fn family_faces(&self, family: &str) -> Vec<FontFace> {
        let mut faces: Vec<FontFace> = self
            .0
            .chooser
            .visible_faces()
            .into_iter()
            .filter(|face| face.family.name.eq_ignore_ascii_case(family))
            .collect();
        faces.sort_by(|left, right| legacy_font_face_key(left).cmp(&legacy_font_face_key(right)));
        faces
    }

    fn select_face(&self, face: &FontFace, size: i32) -> Result<(), FontChooserError> {
        let mut value = face.description_value()?;
        let size = TextFontDescriptionValue::new(
            TextFontDescription {
                size,
                ..TextFontDescription::default()
            },
            &[TextAttributeKey::Size],
        )?;
        value.merge(&size, true);
        self.0.chooser.apply_description(value, true, false)
    }

    /// gtk_font_selection_set_size: a changed size refreshes the entry, size row and preview.
    fn set_size(&self, size: i32, force_refresh: bool) -> Result<(), FontChooserError> {
        let mut description = self.0.chooser.font_desc();
        if description.size == size {
            return if force_refresh {
                self.refresh_size_and_preview()
            } else {
                Ok(())
            };
        }
        description.size = size;
        self.0.chooser.set_font_desc(&description)
    }

    /// gtk_font_selection_size_activate and size_focus_out: MAX(0.1, atof * scale + 0.5);
    /// activating an unchanged size activates the toplevel's default instead.
    fn size_activated(&self, activate: bool) -> Result<(), FontChooserError> {
        let text = self.0.size_entry.editable().text();
        let size = (leading_number(&text) * f64::from(TEXT_FONT_SCALE) + LEGACY_SIZE_ROUNDING)
            .max(LEGACY_MIN_SIZE)
            .min(MAX_FONT_CHOOSER_SIZE * f64::from(TEXT_FONT_SCALE)) as i32;
        if activate && size == self.0.chooser.font_desc().size {
            return self.activate_default();
        }
        self.set_size(size.max(TEXT_FONT_SCALE), true)
    }

    /// list_row_activated: activate the default widget of the toplevel Window.
    fn activate_default(&self) -> Result<(), FontChooserError> {
        if let Some(window) = self.widget().containing_window()? {
            window.activate_default();
        }
        Ok(())
    }

    /// gtk_font_selection_show_available_sizes and update_preview: the entry text, and a
    /// preview grown to the font's height between 44 and 300 pixels.
    fn refresh_size_and_preview(&self) -> Result<(), FontChooserError> {
        let description = self.0.chooser.font_desc();
        let text = legacy_size_text(description.size);
        if self.0.size_entry.editable().text() != text {
            self.0.size_entry.set_text(&text).map_err(body_error)?;
        }
        // gtk_font_selection_update_preview overrides the preview entry's font.
        let font = self.0.chooser.0.state.borrow().description.clone();
        self.0
            .preview_entry
            .set_attributes(Some(&font_attributes(font, None)?))
            .map_err(body_error)?;
        if let Some(face) = self.0.chooser.selected_face_default() {
            let points = f64::from(description.size) / f64::from(TEXT_FONT_SCALE);
            let height = self
                .0
                .chooser
                .line_height(&face.font(), points, description.absolute_size)
                .clamp(LEGACY_INITIAL_PREVIEW_HEIGHT, LEGACY_MAX_PREVIEW_HEIGHT);
            self.0
                .preview
                .widget()
                .set_size_request(-1, height)
                .map_err(body_error)?;
        }
        self.0.preview.queue_draw();
        Ok(())
    }

    pub fn widget(&self) -> WidgetState {
        self.0.body.widget()
    }

    pub fn chooser(&self) -> FontChooser {
        self.0.chooser.clone()
    }

    pub fn family(&self) -> Option<FontFamily> {
        self.load_on_screen();
        self.face_selected().then(|| self.0.chooser.font_family())?
    }

    pub fn face(&self) -> Option<FontFace> {
        self.load_on_screen();
        self.face_selected().then(|| self.0.chooser.font_face())?
    }

    fn has_screen(&self) -> bool {
        self.widget().has_screen() || self.0.toplevel_screen.get()
    }

    // GTK's priv->face: set once a screen loaded the lists, cleared by dispose.
    fn face_selected(&self) -> bool {
        self.0.loaded.get() && !self.widget().is_destroyed()
    }

    /// gtk_font_selection_reload_fonts on the first screen: the lists load and the current
    /// font (the default name before any face) is selected, size included, without notify.
    fn load_on_screen(&self) {
        if self.0.loaded.get() || self.widget().is_destroyed() || !self.has_screen() {
            return;
        }
        self.0.loaded.set(true);
        let result = TextFontDescriptionValue::from_string(DEFAULT_FONT_CHOOSER_NAME)
            .map_err(FontChooserError::from)
            .and_then(|requested| self.select_font_desc(&requested.description).map(drop));
        self.record(result);
    }

    /// gtk_font_selection_select_font_desc: the requested style within the family, else its
    /// first face, at the requested size; false when the family is not listed.
    fn select_font_desc(&self, requested: &TextFontDescription) -> Result<bool, FontChooserError> {
        let faces = requested
            .family
            .as_deref()
            .map(|family| self.family_faces(family))
            .unwrap_or_default();
        let selected = faces
            .iter()
            .find(|face| legacy_same_style(&face.description, requested))
            .or_else(|| faces.first());
        let Some(face) = selected else {
            return Ok(false);
        };
        // Freeze the legacy property's own notification while the concrete chooser updates
        // its rows, size entry and preview synchronously.
        let was_setting = self.0.setting_font_name.replace(true);
        let result = self.select_face(face, requested.size);
        self.0.setting_font_name.set(was_setting);
        result.map(|()| true)
    }

    pub fn size(&self) -> Result<i32, FontChooserError> {
        self.widget().ensure_live()?;
        self.load_on_screen();
        Ok(self.0.chooser.font_desc().size)
    }

    pub fn preview_entry(&self) -> Entry {
        self.0.preview_entry.clone()
    }

    pub fn preview_area(&self) -> DrawingArea {
        self.0.preview.clone()
    }

    pub fn size_entry(&self) -> Entry {
        self.0.size_entry.clone()
    }

    pub fn preview_text(&self) -> String {
        self.0.preview_buffer.text()
    }

    /// The preview entry's change notifies preview-text, so an equal text is silent.
    pub fn set_preview_text(&self, text: &str) -> Result<(), FontChooserError> {
        valid_text(text)?;
        self.widget().ensure_live()?;
        let changed = self.preview_text() != text;
        self.0.preview_entry.set_text(text).map_err(body_error)?;
        if changed {
            self.widget().notify_property("preview-text");
        }
        Ok(())
    }

    pub fn font_name(&self) -> String {
        self.load_on_screen();
        let face = self
            .face_selected()
            .then(|| self.0.chooser.retained_face_default());
        let value = match face.flatten() {
            Some(face) => {
                let mut description = face.description_value().expect("validated admitted face");
                let size = TextFontDescriptionValue::new(
                    TextFontDescription {
                        size: self.0.chooser.font_desc().size,
                        ..TextFontDescription::default()
                    },
                    &[TextAttributeKey::Size],
                )
                .expect("stored nonnegative font size");
                description.merge(&size, true);
                description
            }
            None => TextFontDescriptionValue::from_string(DEFAULT_FONT_CHOOSER_NAME)
                .expect("constant default description"),
        };
        value.to_description_string()
    }

    /// GTK selects the requested style within the family, else its first face; returns
    /// false without a screen, as gtk_font_selection_set_font_name does.
    pub fn set_font_name(&self, font: &str) -> Result<bool, FontChooserError> {
        self.widget().ensure_live()?;
        if !self.has_screen() {
            return Ok(false);
        }
        self.load_on_screen();
        valid_text(font)?;
        let requested = TextFontDescriptionValue::from_string(font)?;
        self.select_font_desc(&requested.description)?;
        self.widget().ensure_live()?;
        self.0.font_name_changed.emit(self);
        self.widget().notify_property("font-name");
        Ok(true)
    }

    pub fn property(&self, name: &str) -> Result<FontChooserValue, FontChooserError> {
        match name {
            "font-name" => Ok(FontChooserValue::Text(self.font_name())),
            "preview-text" => Ok(FontChooserValue::Text(self.preview_text())),
            _ => Err(FontChooserError::Unsupported),
        }
    }

    pub fn set_property(
        &self,
        name: &str,
        value: FontChooserValue,
    ) -> Result<(), FontChooserError> {
        // g_object_set notifies the written property once, even when the setter changed nothing
        // or (font-name without a screen) refused it; the setter's own notify is folded in.
        self.widget().ensure_live()?;
        let notified = match (name, value) {
            ("font-name", FontChooserValue::Text(font)) => {
                if self.set_font_name(&font)? {
                    return Ok(());
                }
                "font-name"
            }
            ("preview-text", FontChooserValue::Text(text)) => {
                let changed = self.preview_text() != text;
                self.set_preview_text(&text)?;
                if changed {
                    return Ok(());
                }
                "preview-text"
            }
            _ => return Err(FontChooserError::Unsupported),
        };
        self.widget().notify_property(notified);
        Ok(())
    }

    pub fn connect_font_name_changed(
        &self,
        callback: impl Fn(&FontSelection) + 'static,
    ) -> HandlerId {
        self.0.font_name_changed.connect(callback)
    }

    pub fn disconnect_font_name_changed(&self, handler: HandlerId) -> bool {
        self.0.font_name_changed.disconnect(handler)
    }

    /// Take the last failure from a list, size-entry or chooser-driven update.
    pub fn take_source_error(&self) -> Option<FontChooserError> {
        self.0.error.take()
    }
}

fn legacy_same_style(face: &TextFontDescription, requested: &TextFontDescription) -> bool {
    face.style.raw() == requested.style.raw()
        && face.variant.raw() == requested.variant.raw()
        && face.weight == requested.weight
        && face.stretch.raw() == requested.stretch.raw()
}

fn legacy_font_face_key(face: &FontFace) -> (&str, i32, i32, i32, i32) {
    let description = &face.description;
    (
        &face.family.name,
        description.weight,
        description.style.raw(),
        description.stretch.raw(),
        description.variant.raw(),
    )
}

impl FontSelection {
    // These are the actual admitted TreeViews, with selection changing the same
    // FontChooser description consumed by the exact-font preview renderer.
    pub fn family_list(&self) -> Result<crate::tree_view::TreeView, FontChooserError> {
        self.sync_lists()?;
        Ok(self.0.lists[FONT_FAMILY_LIST].clone())
    }

    pub fn face_list(&self) -> Result<crate::tree_view::TreeView, FontChooserError> {
        self.sync_lists()?;
        Ok(self.0.lists[FONT_FACE_LIST].clone())
    }

    pub fn size_list(&self) -> Result<crate::tree_view::TreeView, FontChooserError> {
        self.sync_lists()?;
        Ok(self.0.lists[FONT_SIZE_LIST].clone())
    }

    /// Rebuild the family, style and size lists from the chooser when they are dirty.
    fn sync_lists(&self) -> Result<(), FontChooserError> {
        self.0.chooser.live()?;
        if !self.0.lists_dirty.get() || self.0.syncing_lists.replace(true) {
            return Ok(());
        }
        let mut result = Ok(());
        while result.is_ok() && self.0.lists_dirty.get() {
            result = self.fill_lists();
        }
        self.0.syncing_lists.set(false);
        result
    }

    // Models are replaced only when their rows change; the current rows are then reselected,
    // with no selection for a size that has no row.
    fn fill_lists(&self) -> Result<(), FontChooserError> {
        self.0.lists_dirty.set(false);
        let description = self.0.chooser.font_desc();
        let faces = self.0.chooser.visible_faces();
        let mut families = faces
            .iter()
            .map(|face| face.family.name.clone())
            .collect::<Vec<_>>();
        families.sort_by_key(|name| name.to_lowercase());
        families.dedup();
        let family = self
            .0
            .chooser
            .selected_face_default()
            .map(|face| face.family.name.clone())
            .or_else(|| description.family.clone());
        let family_faces = family
            .as_deref()
            .map(|family| self.family_faces(family))
            .unwrap_or_default();
        let choices = [
            families
                .iter()
                .cloned()
                .map(FontSelectionChoice::Family)
                .collect(),
            family_faces
                .iter()
                .map(|face| FontSelectionChoice::Face(face.description()))
                .collect(),
            LEGACY_FONT_SIZES
                .iter()
                .copied()
                .map(FontSelectionChoice::Size)
                .collect(),
        ];
        let labels: [Vec<String>; FONT_SELECTION_LIST_COUNT] = [
            families.clone(),
            family_faces.iter().map(|face| face.name.clone()).collect(),
            LEGACY_FONT_SIZES.iter().map(ToString::to_string).collect(),
        ];
        let selected = [
            family.as_ref().and_then(|family| {
                families
                    .iter()
                    .position(|name| name.eq_ignore_ascii_case(family))
            }),
            family_faces
                .iter()
                .position(|face| legacy_same_style(&face.description, &description)),
            LEGACY_FONT_SIZES
                .iter()
                .position(|size| size * TEXT_FONT_SCALE == description.size),
        ];
        drop(self.0.choices.replace(choices));
        for (index, labels) in labels.into_iter().enumerate() {
            let view = &self.0.lists[index];
            if self.0.labels.borrow()[index] != labels {
                let model = crate::column_store::ColumnListStore::new(&[
                    crate::column_store::ColumnType::String,
                ])
                .map_err(body_error)?;
                for label in &labels {
                    let value = crate::column_store::ColumnValue::String(Some(label.clone()));
                    model
                        .insert_with_values(-1, &[(0, value)])
                        .map_err(body_error)?;
                }
                view.set_model(Some(model.model())).map_err(body_error)?;
                self.0.labels.borrow_mut()[index] = labels;
            }
            match selected[index] {
                Some(row) => {
                    let path = crate::tree_path::TreePath::from_indices(&[row as i32])
                        .map_err(body_error)?;
                    view.set_cursor(&path, None, false).map_err(body_error)?;
                }
                None => view.get_selection().unselect_all().map_err(body_error)?,
            }
        }
        Ok(())
    }
}

impl WidgetObject for FontSelection {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.body.show_all_children()
    }

    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.body.forall_children()
    }
}

const FONT_SELECTION_DIALOG_TITLE: &str = "Font Selection";
const FONT_SELECTION_DIALOG_BORDER: i16 = 5;
const FONT_SELECTION_DIALOG_CONTENT_SPACING: i16 = 2;
const FONT_SELECTION_DIALOG_ACTION_SPACING: i16 = 6;
const FONT_SELECTION_APPLY_LABEL: &str = "_Apply";
const FONT_SELECTION_OK_LABEL: &str = "_OK";

fn set_margins(
    widget: &WidgetState,
    [start, end, top, bottom]: [i16; 4],
) -> Result<(), FontChooserError> {
    widget
        .set_margin_start(start)
        .and_then(|()| widget.set_margin_end(end))
        .and_then(|()| widget.set_margin_top(top))
        .and_then(|()| widget.set_margin_bottom(bottom))
        .map_err(body_error)
}

/// GtkFontSelectionDialog: a resizable dialog titled "Font Selection" holding a bordered
/// FontSelection with Cancel, a hidden Apply and the default OK response button.
#[derive(Clone)]
pub struct FontSelectionDialog {
    dialog: crate::dialog::DialogWindow,
    selection: FontSelection,
    ok: Button,
    cancel: Button,
    apply: Button,
}

impl FontSelectionDialog {
    pub fn new(title: Option<&str>, map: FontMap) -> Result<Self, FontChooserError> {
        use crate::dialog::ResponseId;
        let title = title.unwrap_or(FONT_SELECTION_DIALOG_TITLE);
        let dialog = crate::dialog::DialogWindow::new(Some(title), false).map_err(body_error)?;
        let window = dialog.window();
        window
            .widget()
            .set_constructed_type("GtkFontSelectionDialog", "window");
        window.set_resizable(true);
        // Dialog border 5 and action-area border 5, expressed as margins of the two areas.
        let border = FONT_SELECTION_DIALOG_BORDER;
        let content = dialog.get_content_area();
        content
            .set_spacing(FONT_SELECTION_DIALOG_CONTENT_SPACING)
            .map_err(body_error)?;
        set_margins(&content.widget(), [border, border, border, 0])?;
        let actions = dialog.get_action_area();
        actions
            .set_spacing(FONT_SELECTION_DIALOG_ACTION_SPACING)
            .map_err(body_error)?;
        set_margins(
            &actions.widget(),
            [2 * border, 2 * border, border, 2 * border],
        )?;
        let selection = FontSelection::new(map)?;
        // GTK's toplevel dialog has the default screen from construction, so its selection
        // loads its lists at once.
        selection.0.toplevel_screen.set(true);
        set_margins(&selection.widget(), [border; 4])?;
        selection.widget().set_visible(true)?;
        content
            .pack_start(OwnedWidget::new(selection.clone()), true, true, 0)
            .map_err(body_error)?;
        let cancel = dialog
            .add_button(FONT_DIALOG_CANCEL_LABEL, ResponseId::CANCEL)
            .map_err(body_error)?;
        let apply = dialog
            .add_button(FONT_SELECTION_APPLY_LABEL, ResponseId::APPLY)
            .map_err(body_error)?;
        apply.widget().set_visible(false)?;
        let ok = dialog
            .add_button(FONT_SELECTION_OK_LABEL, ResponseId::OK)
            .map_err(body_error)?;
        dialog
            .set_default_response(ResponseId::OK)
            .map_err(body_error)?;
        Ok(Self {
            dialog,
            selection,
            ok,
            cancel,
            apply,
        })
    }

    pub fn dialog(&self) -> crate::dialog::DialogWindow {
        self.dialog.clone()
    }

    pub fn window(&self) -> Window {
        self.dialog.window()
    }

    pub fn font_selection(&self) -> FontSelection {
        self.selection.clone()
    }

    pub fn ok_button(&self) -> Button {
        self.ok.clone()
    }

    pub fn cancel_button(&self) -> Button {
        self.cancel.clone()
    }

    pub fn apply_button(&self) -> Button {
        self.apply.clone()
    }

    pub fn font_name(&self) -> String {
        self.selection.font_name()
    }

    pub fn set_font_name(&self, font: &str) -> Result<bool, FontChooserError> {
        self.selection.set_font_name(font)
    }

    pub fn preview_text(&self) -> String {
        self.selection.preview_text()
    }

    pub fn set_preview_text(&self, text: &str) -> Result<(), FontChooserError> {
        self.selection.set_preview_text(text)
    }
}

impl WidgetObject for FontSelectionDialog {
    fn widget_state(&self) -> WidgetState {
        self.window().widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.dialog.show_all_children()
    }

    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.dialog.forall_children()
    }
}
