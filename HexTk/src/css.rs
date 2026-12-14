//! Module: hex_toolkit.css
//! Purpose: Parse style rules and resolve explicit owned CSS node paths.
//! Created: 2026-10-05
//! Architecture: Caller text becomes immutable CSS rules, resolved by provider priority,
//! specificity and source order before inheritance; owned node paths feed WidgetPaintStyle.
//! Providers recover like GTK: bad statements are reported and skipped; at-rules, color
//! expressions, shorthands and untyped GTK properties parse here; values resolve per cascade.
//! Behavior references: GTK3.24.52 gtkcss*.c and gtkrenderbackground.c, GTK authors,
//! LGPL-2.0-or-later; Rust matching independent. Builtin colors follow gtkcssimagebuiltin.c,
//! copyright 2012 Red Hat Inc., LGPL-2.1-or-later; the builtin-arrow notice keeps attribution.

#![deny(unsafe_code)]

use crate::color::{ProfiledColor, RgbProfile};
pub use crate::css_image::{
    CssBackgroundBox, CssBackgroundBoxes, CssBackgroundImage, CssBackgroundInk, CssBackgroundLayer,
    CssBackgroundRepeat, CssBackgroundSize, CssBlendMode, CssColorStop, CssCrossFadeImage,
    CssFallbackImage, CssGradientDirection, CssIconThemeImage, CssImage, CssImageInk,
    CssImageServices, CssImageSize, CssLegacyGradient, CssLinearGradient, CssPosition,
    CssRadialExtent, CssRadialGradient, CssRadialSize, CssScaledImage, CssUrlImage,
};
use crate::css_image::{
    CssBackgroundImageValue, CssBackgroundTexts, CssImageCompute, CssImageSpec, CssLengthContext,
};
use crate::geometry::{LogicalRect, PixelRect};
use crate::surface::RgbaPixel;
use crate::vector_render::VectorGradientError;
use crate::widget::ButtonRelief;
use crate::widget_paint::{WidgetPaintPadding, WidgetPaintPalette, WidgetPaintStyle};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;

pub const MAX_CSS_BOX_SHADOWS: usize = 16;
const CSS_TRANSFORM_MATRIX_COMPONENTS: usize = 6;
const CSS_TRANSFORM_DEGREES_PER_TURN: f64 = 360.0;
const CSS_TRANSFORM_GRADIANS_PER_TURN: f64 = 400.0;
const CSS_TRANSFORM_RADIANS_PER_TURN: f64 = 2.0 * std::f64::consts::PI;
const CSS_SHADOW_COMPONENTS: usize = 4;
const CSS_SHADOW_TOKENS: usize = 6;
/// Maximum border, padding, radius or shadow magnitude; painters convert these to integers.
pub const MAX_CSS_LENGTH: u32 = 65_536;
/// Initial font size for a path without explicit parent/inherited input.
pub const DEFAULT_CSS_FONT_SIZE: f64 = CSS_INITIAL_FONT_SIZE_POINTS
    * crate::style_values::STYLE_FONT_DEFAULT_DPI
    / crate::style_values::STYLE_FONT_POINTS_PER_INCH;
const HEX_RADIX: u32 = 16;
const SHORT_HEX_EXPANSION: u8 = 17;
const BOX_SIDES: usize = 4;
const CORNER_COUNT: usize = 4;
const OUTLINE_SHORTHAND_COMPONENTS: usize = 3;
const BORDER_IMAGE_SLICE_COMPONENTS: usize = BOX_SIDES + 1;
const BORDER_IMAGE_SHORTHAND_COMPONENTS: usize =
    1 + BORDER_IMAGE_SLICE_COMPONENTS + 1 + BOX_SIDES + CSS_BORDER_IMAGE_AXES;
const PROPERTY_COUNT: usize = TEXT_SHADOW + 1;
const HEX_NIBBLE_BITS: u32 = 4;
const CSS_GREEN_CHANNEL: u8 = 128;
pub(crate) const BUTTON_FLAT_CLASS: &str = "flat";
const CSS_PERCENT_SCALE: f64 = 100.0;
pub(crate) const CSS_RESOURCE_URI_PREFIX: &str = "resource://";
const CSS_URL_FUNCTION_PREFIX: &str = "url(";
const CSS_FULL_TURN: f64 = 360.0;

/// Explicit caller state, independent of native pointer/focus discovery.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CssState {
    pub disabled: bool,
    pub hover: bool,
    pub active: bool,
    pub focus: bool,
    pub selected: bool,
    pub checked: bool,
    pub indeterminate: bool,
    pub backdrop: bool,
    pub drop_active: bool,
    pub link: bool,
    pub visited: bool,
    pub dir_ltr: bool,
    pub dir_rtl: bool,
}

/// Explicit zero-based position among the caller's CSS siblings. Absence is
/// unknown, not an invented only-child observation; construction allocates no list.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CssSiblingPosition {
    index: u32,
    count: u32,
}

impl CssSiblingPosition {
    pub fn new(index: u32, count: u32) -> Result<Self, CssError> {
        if index >= count {
            return Err(CssError::InvalidContext);
        }
        Ok(Self { index, count })
    }

    pub const fn index(self) -> u32 {
        self.index
    }

    pub const fn count(self) -> u32 {
        self.count
    }
}

/// Owned CSS identity. Caller supplies an actual root-to-leaf hierarchy;
/// snapshots do not authenticate widget ownership or create native CSS nodes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CssNode {
    name: String,
    id: Option<String>,
    classes: Vec<String>,
    state: CssState,
    sibling_position: Option<CssSiblingPosition>,
    siblings: Option<Arc<[CssNode]>>,
}

impl CssNode {
    /// Validate ASCII node names and retain UTF-8 IDs (need not match any selector); duplicate
    /// classes are dropped.
    pub fn new(
        name: &str,
        id: Option<&str>,
        classes: &[&str],
        state: CssState,
    ) -> Result<Self, CssError> {
        let mut node = Self {
            name: owned_identifier(name, 0)?,
            id: id.map(owned_node_id).transpose()?,
            classes: Vec::new(),
            state,
            sibling_position: None,
            siblings: None,
        };
        for class in classes {
            node.add_class(class)?;
        }
        Ok(node)
    }

    pub const fn sibling_position(&self) -> Option<CssSiblingPosition> {
        self.sibling_position
    }

    pub fn set_sibling_position(&mut self, position: Option<CssSiblingPosition>) {
        if self.sibling_position != position {
            self.siblings = None;
        }
        self.sibling_position = position;
    }

    /// Captures one complete sibling list without recursive ownership; the selected node keeps its
    /// own state/classes. Sibling predicates use the supplied order, never a bare position.
    pub fn set_siblings(&mut self, siblings: &[CssNode], index: usize) -> Result<(), CssError> {
        self.set_owned_siblings(siblings.to_vec(), index)
    }

    pub(crate) fn set_owned_siblings(
        &mut self,
        mut owned: Vec<CssNode>,
        index: usize,
    ) -> Result<(), CssError> {
        let count = u32::try_from(owned.len()).map_err(|_| CssError::InvalidContext)?;
        if index >= owned.len() {
            return Err(CssError::InvalidContext);
        }
        for (position, node) in owned.iter_mut().enumerate() {
            node.siblings = None;
            node.sibling_position = Some(CssSiblingPosition::new(position as u32, count)?);
        }
        self.sibling_position = Some(CssSiblingPosition::new(index as u32, count)?);
        self.siblings = Some(owned.into());
        Ok(())
    }

    pub(crate) fn inherit_siblings(&mut self, source: &Self) {
        self.sibling_position = source.sibling_position;
        self.siblings = source.siblings.clone();
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }

    pub(crate) fn set_id(&mut self, id: Option<&str>) -> Result<(), CssError> {
        self.id = id.map(owned_node_id).transpose()?;
        Ok(())
    }

    pub fn classes(&self) -> &[String] {
        &self.classes
    }

    /// Class names are UTF-8 without NUL; returns false when already present.
    pub fn add_class(&mut self, class: &str) -> Result<bool, CssError> {
        if class.contains('\0') {
            return Err(CssError::InvalidContext);
        }
        if self.classes.iter().any(|existing| existing == class) {
            return Ok(false);
        }
        self.classes.push(class.to_owned());
        Ok(true)
    }

    pub fn remove_class(&mut self, class: &str) -> bool {
        if let Some(index) = self.classes.iter().position(|existing| existing == class) {
            self.classes.remove(index);
            true
        } else {
            false
        }
    }

    pub const fn state(&self) -> CssState {
        self.state
    }

    /// Change explicit state without reparsing identities or invoking callbacks.
    pub fn set_state(&mut self, state: CssState) {
        self.state = state;
    }
}

/// Byte offset errors refer to the original stylesheet UTF-8 of the reporting document.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CssError {
    /// Unsupported syntax or malformed token at this byte.
    Syntax {
        /// Original token/value context start; normalized value errors may be coarse.
        offset: usize,
    },
    /// Unsupported property, value or selector construct at this byte.
    Unsupported {
        offset: usize,
    },
    /// A number outside the property's accepted range at this byte.
    Limit {
        offset: usize,
    },
    ImageLoad {
        url: Arc<str>,
        base: Option<Arc<str>>,
        message: String,
    },
    /// Resolution requires a nonempty explicit path matching its scopes.
    InvalidContext,
    BackgroundImageRequiresMixedPaint,
    BorderImageRequiresFramePaint,
    RoundedCornersRequireRoundedPaint,
    BoxShadowsRequireShadowPaint,
    AsymmetricBorderRequiresSidePaint,
    FractionalBorderRequiresFractionalPaint,
    BorderStyleRequiresStylePaint,
    InvalidBorderGeometry,
    InvalidShadowGeometry,
    /// A property name GTK3 does not register at this byte.
    UnknownProperty {
        offset: usize,
    },
    UnknownAtRule {
        offset: usize,
    },
    /// An @import target or provider file that could not be loaded or would recurse.
    Import {
        url: Arc<str>,
        message: String,
    },
    /// A @binding-set statement the binding parser rejected.
    BindingSet {
        name: String,
    },
}

impl fmt::Display for CssError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax { offset } => write!(formatter, "malformed CSS at byte {offset}"),
            Self::Unsupported { offset } => write!(formatter, "unsupported CSS at byte {offset}"),
            Self::Limit { offset } => write!(formatter, "CSS value out of range at byte {offset}"),
            Self::ImageLoad { url, message, .. } => {
                write!(
                    formatter,
                    "CSS image '{url}' could not be loaded: {message}"
                )
            }
            Self::InvalidContext => {
                formatter.write_str("invalid explicit CSS path/provider context")
            }
            Self::BackgroundImageRequiresMixedPaint => {
                formatter.write_str("CSS background image requires mixed widget painting")
            }
            Self::BorderImageRequiresFramePaint => {
                write!(formatter, "border image requires the CSS frame painter")
            }
            Self::InvalidShadowGeometry => {
                formatter.write_str("CSS shadow geometry is not representable")
            }
            Self::BoxShadowsRequireShadowPaint => {
                formatter.write_str("CSS box shadows require shadow painting")
            }
            Self::AsymmetricBorderRequiresSidePaint => {
                formatter.write_str("CSS per-side borders require side-aware painting")
            }
            Self::FractionalBorderRequiresFractionalPaint => {
                formatter.write_str("CSS fractional border widths require fractional painting")
            }
            Self::BorderStyleRequiresStylePaint => {
                formatter.write_str("CSS border style requires style-aware painting")
            }
            Self::InvalidBorderGeometry => {
                formatter.write_str("CSS border geometry is not representable")
            }
            Self::UnknownProperty { offset } => {
                write!(formatter, "not a valid CSS property name at byte {offset}")
            }
            Self::UnknownAtRule { offset } => write!(formatter, "unknown @ rule at byte {offset}"),
            Self::Import { url, message } => write!(formatter, "CSS import '{url}': {message}"),
            Self::BindingSet { name } => write!(formatter, "failed to parse binding set {name}"),
            Self::RoundedCornersRequireRoundedPaint => {
                formatter.write_str("CSS corner radii require unsupported rounded widget painting")
            }
        }
    }
}

impl Error for CssError {}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct Specificity {
    ids: u16,
    classes: u16,
    names: u16,
}

#[derive(Clone, Copy, Debug)]
enum Relation {
    Child,
    Descendant,
    Adjacent,
    Sibling,
}

#[derive(Clone, Debug)]
enum Filter {
    Any,
    Name(String),
    Id(String),
    Class(String),
    State(StateFilter),
    Position(PositionFilter),
    Not(Box<Filter>),
}

#[derive(Clone, Copy, Debug)]
enum PositionFilter {
    Forward { a: i32, b: i32 },
    Backward { a: i32, b: i32 },
    Only,
    Sorted,
}

impl PositionFilter {
    fn matches(self, position: Option<CssSiblingPosition>) -> bool {
        if matches!(self, Self::Sorted) {
            return false;
        }
        let Some(position) = position else {
            return false;
        };
        let (a, b, ordinal) = match self {
            Self::Only => return position.count == 1,
            Self::Sorted => return false,
            Self::Forward { a, b } => (a, b, i64::from(position.index) + 1),
            Self::Backward { a, b } => (a, b, i64::from(position.count - position.index)),
        };
        let delta = ordinal - i64::from(b);
        let a = i64::from(a);
        if a == 0 {
            delta == 0
        } else {
            delta % a == 0 && delta / a >= 0
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum StateFilter {
    Disabled,
    Hover,
    Active,
    Focus,
    Selected,
    Checked,
    Indeterminate,
    Backdrop,
    DropActive,
    Link,
    Visited,
    DirLtr,
    DirRtl,
}

impl StateFilter {
    fn matches(self, state: CssState) -> bool {
        match self {
            Self::Disabled => state.disabled,
            Self::Hover => state.hover,
            Self::Active => state.active,
            Self::Focus => state.focus,
            Self::Selected => state.selected,
            Self::Checked => state.checked,
            Self::Indeterminate => state.indeterminate,
            Self::Backdrop => state.backdrop,
            Self::DropActive => state.drop_active,
            Self::Link => state.link,
            Self::Visited => state.visited,
            Self::DirLtr => state.dir_ltr,
            Self::DirRtl => state.dir_rtl,
        }
    }
}

#[derive(Clone, Debug)]
struct Part {
    name: Option<String>,
    filters: Vec<Filter>,
    from_previous: Relation,
}

#[derive(Clone, Debug)]
struct Selector {
    parts: Vec<Part>,
    specificity: Specificity,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum PaintColor {
    Fixed(ProfiledColor),
    Current,
    Expr(CssColorRef),
}

#[derive(Clone, Copy, Debug)]
enum Declaration {
    Color(PaintColor),
    CaretColor {
        secondary: bool,
        value: PaintColor,
    },
    Background(PaintColor),
    BackgroundImage(CssBackgroundImageId),
    BorderImage(CssBorderImageDeclaration),
    BorderImageSource(CssBorderImageValue<Option<CssImageSpecId>>),
    BorderImageSlice(CssBorderImageValue<CssBorderImageSlices>),
    BorderImageWidth(CssBorderImageValue<[CssBorderImageWidthValue; BOX_SIDES]>),
    BorderImageRepeat(CssBorderImageValue<[CssBorderImageRepeat; CSS_BORDER_IMAGE_AXES]>),
    Border([PaintColor; BOX_SIDES]),
    BorderSide(Side, PaintColor),
    BorderWidth([CssBorderWidthValue; BOX_SIDES]),
    BorderWidthSide(Side, CssBorderWidthValue),
    BorderStyle([CssBorderStyleValue; BOX_SIDES]),
    BorderStyleSide(Side, CssBorderStyleValue),
    Outline {
        color: CssOutlineColorValue,
        width: CssBorderWidthValue,
        style: CssBorderStyleValue,
    },
    OutlineColor(CssOutlineColorValue),
    OutlineWidth(CssBorderWidthValue),
    OutlineOffset(CssBorderWidthValue),
    OutlineStyle(CssBorderStyleValue),
    OutlineCornerRadius(Corner, CssOutlineRadiusValue),
    OutlineRadii([CssOutlineRadiusValue; CORNER_COUNT]),
    BorderRadius(CssBorderRadii),
    CornerRadius(Corner, CssCornerRadius),
    MinWidth(CssBorderLength),
    MinHeight(CssBorderLength),
    Padding([CssBorderLength; BOX_SIDES]),
    PaddingSide(Side, CssBorderLength),
    Margin([CssBorderLength; BOX_SIDES]),
    MarginSide(Side, CssBorderLength),
    FontSize(CssFontSize),
    Font(CssFontValueId),
    Opacity(Option<f64>),
    Dpi(CssDpiValue),
    IconEffect(Option<CssIconEffect>),
    IconTransform(CssIconTransformId),
    IconSource(CssIconSourceId),
    KeyBindings(CssBindingValueId),
    BoxShadow(CssShadowValueId),
    IconShadow(CssShadowValueId),
    TextShadow(CssShadowValueId),
    Extra(CssExtraId),
}

#[derive(Clone, Copy, Debug)]
struct CssFontValueId(usize);

#[derive(Clone, Copy, Debug)]
struct CssIconTransformId(usize);

#[derive(Clone, Copy, Debug)]
struct CssIconSourceId(usize);

#[derive(Clone, Debug)]
enum CssIconSourceValue {
    Builtin,
    None,
    Image(CssImageSpecId),
    Inherit,
}

#[derive(Clone, Debug)]
enum CssIconTransformValue {
    Operations(Vec<CssIconTransformOperation>),
    Inherit,
}

#[derive(Clone, Copy, Debug)]
enum CssIconTransformOperation {
    Matrix(crate::vector_transform::VectorTransform),
    Translate([CssBorderLength; 2]),
    Scale([f64; 2]),
    Rotate(CssTransformAngle),
    Skew([CssTransformAngle; 2]),
    SkewX(CssTransformAngle),
    SkewY(CssTransformAngle),
}

#[derive(Clone, Copy, Debug)]
enum CssTransformAngle {
    Degrees(f64),
    Radians(f64),
    Gradians(f64),
    Turns(f64),
}

impl CssTransformAngle {
    fn degrees(self) -> f64 {
        match self {
            Self::Degrees(value) => value,
            Self::Radians(value) => {
                value * CSS_TRANSFORM_DEGREES_PER_TURN / CSS_TRANSFORM_RADIANS_PER_TURN
            }
            Self::Gradians(value) => {
                value * CSS_TRANSFORM_DEGREES_PER_TURN / CSS_TRANSFORM_GRADIANS_PER_TURN
            }
            Self::Turns(value) => value * CSS_TRANSFORM_DEGREES_PER_TURN,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum CssDpiValue {
    Number(f64),
    Initial,
    Inherit,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CssBorderStyle {
    #[default]
    None,
    Hidden,
    Solid,
    Dotted,
    Dashed,
    Double,
    Groove,
    Ridge,
    Inset,
    Outset,
}

impl CssBorderStyle {
    fn suppresses_width(self) -> bool {
        matches!(self, Self::None | Self::Hidden)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CssBorderStyles {
    pub top: CssBorderStyle,
    pub right: CssBorderStyle,
    pub bottom: CssBorderStyle,
    pub left: CssBorderStyle,
}

impl CssBorderStyles {
    pub fn sides(self) -> [CssBorderStyle; BOX_SIDES] {
        [self.top, self.right, self.bottom, self.left]
    }

    fn from_sides([top, right, bottom, left]: [CssBorderStyle; BOX_SIDES]) -> Self {
        Self {
            top,
            right,
            bottom,
            left,
        }
    }
}

/// Computed logical widths retain fractions until a GTK integer query or an
/// explicitly admitted integer painter consumes them. Sides are independent.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CssBorderWidths {
    pub top: f64,
    pub right: f64,
    pub bottom: f64,
    pub left: f64,
}

pub const CSS_BORDER_IMAGE_AXES: usize = 2;

/// Source slice amounts use image pixels or percentages of the corresponding
/// source axis. Painting truncates to pixels before independently clamping sides.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CssBorderImageSlice {
    Pixels(f64),
    Percent(f64),
}

impl CssBorderImageSlice {
    pub(crate) fn value(self) -> f64 {
        match self {
            Self::Pixels(value) | Self::Percent(value) => value,
        }
    }

}

/// Computed widths retain unitless border-width multipliers, logical pixels or
/// percentages of the destination axis. Relative lengths have already resolved.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CssBorderImageWidth {
    Multiplier(f64),
    Pixels(f64),
    Percent(f64),
}

impl CssBorderImageWidth {
    pub(crate) fn value(self) -> f64 {
        match self {
            Self::Multiplier(value) | Self::Pixels(value) | Self::Percent(value) => value,
        }
    }

}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CssBorderImageRepeat {
    #[default]
    Stretch,
    Repeat,
    Round,
    Space,
}

/// Noninherited border-image longhands: sides top/right/bottom/left, repeat horizontal/vertical.
/// GTK's border renderer omits the fill center; resources are owned elsewhere.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CssBorderImageValues {
    pub slices: [CssBorderImageSlice; BOX_SIDES],
    pub widths: [CssBorderImageWidth; BOX_SIDES],
    pub repeat: [CssBorderImageRepeat; CSS_BORDER_IMAGE_AXES],
    pub fill: bool,
}

impl Default for CssBorderImageValues {
    fn default() -> Self {
        Self {
            slices: [CssBorderImageSlice::Percent(CSS_PERCENT_SCALE); BOX_SIDES],
            widths: [CssBorderImageWidth::Multiplier(1.0); BOX_SIDES],
            repeat: [CssBorderImageRepeat::Stretch; CSS_BORDER_IMAGE_AXES],
            fill: false,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum CssBorderImageValue<T> {
    Value(T),
    Initial,
    Inherit,
}

#[derive(Clone, Copy, Debug)]
struct CssBorderImageSlices {
    sides: [CssBorderImageSlice; BOX_SIDES],
    fill: bool,
}

#[derive(Clone, Copy, Debug)]
enum CssBorderImageWidthValue {
    Multiplier(f64),
    Length(CssBorderLength),
    Percent(f64),
}

#[derive(Clone, Copy, Debug)]
struct CssBorderImageDeclaration {
    source: CssBorderImageValue<Option<CssImageSpecId>>,
    slices: CssBorderImageValue<CssBorderImageSlices>,
    widths: CssBorderImageValue<[CssBorderImageWidthValue; BOX_SIDES]>,
    repeat: CssBorderImageValue<[CssBorderImageRepeat; CSS_BORDER_IMAGE_AXES]>,
}

/// Index of a parsed image in its stylesheet's image table.
#[derive(Clone, Copy, Debug)]
struct CssImageSpecId(usize);

/// Index of a parsed background-image value in its stylesheet's table.
#[derive(Clone, Copy, Debug)]
struct CssBackgroundImageId(usize);

#[derive(Clone, Copy, Debug)]
pub(crate) struct CssImageUrlId(pub(crate) usize);

/// URL reference into one immutable stylesheet's image table; priority clones keep it, reparsing
/// creates a new identity. Resolve via the style capture owning the provider and scopes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CssImageReference {
    owner: crate::identity::OwnerId,
    index: usize,
}

/// Computed border-image or icon source: a linear gradient, an unloaded URL reference, or
/// another computed GTK3 image (radial, cross-fade, icon theme, image(), -gtk-scaled ...).
#[derive(Clone, Debug, PartialEq)]
pub enum CssImageSource {
    Gradient(CssLinearGradient),
    Url(CssImageReference),
    Image(CssImage),
}

pub use CssImageSource as CssBorderImageSource;

/// Computed icon image retaining declaring stylesheet, table slot and node-resolved color;
/// inheritance keeps both. Resolve via a current StyleCapture; owns no provider or I/O.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CssIconImageReference {
    owner: crate::identity::OwnerId,
    index: usize,
    color: ProfiledColor,
}

/// Computed builtin colors or a qualified non-builtin image. The stylesheet's
/// initial source is builtin; an absent computed source represents explicit none.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CssIconSource {
    Builtin {
        foreground: ProfiledColor,
        background: ProfiledColor,
    },
    Image(CssIconImageReference),
}

impl CssImageSpecId {
    fn resolve(self, input: &CssImageCompute<'_, '_>) -> Result<CssImageSource, CssError> {
        let spec = input
            .sheet
            .images
            .get(self.0)
            .ok_or(CssError::InvalidContext)?;
        if let CssImageSpec::Url(id) = spec {
            return input.sheet.image_reference(*id).map(CssImageSource::Url);
        }
        Ok(match spec.compute(input)? {
            CssImage::Linear(gradient) => CssImageSource::Gradient(gradient),
            image => CssImageSource::Image(image),
        })
    }
}

/// Decoded CSS URL text and the declaring document identity, without opening a
/// file or resource. The base can be a file/resource URI or a caller path.
#[derive(Clone, Debug)]
pub struct CssImageUrl {
    url: Arc<str>,
    base: Option<Arc<str>>,
    identity: crate::image::ImageSourceId,
    cache: crate::image::ImageSourceCache,
    symbolic_svg: Arc<std::sync::Mutex<crate::css_image::CssSymbolicSvgCache>>,
}

/// Per-stylesheet value tables that declarations index into while parsing.
pub(crate) struct CssValueTables {
    image_urls: Vec<CssImageUrl>,
    images: Vec<CssImageSpec>,
    background_images: Vec<CssBackgroundImageValue>,
    image_cache: crate::image::ImageSourceCache,
    binding_values: Vec<CssBindingValue>,
    shadow_values: Vec<CssShadowValue>,
    font_values: Vec<CssFontValue>,
    icon_transforms: Vec<CssIconTransformValue>,
    icon_sources: Vec<CssIconSourceValue>,
    colors: CssColorTable,
    defined_colors: Vec<(String, CssColorExpr)>,
    extras: Vec<CssExtraValue>,
    keyframes: Vec<CssKeyframes>,
    binding_sets: Vec<CssBindingSetDefinition>,
}

impl Default for CssValueTables {
    fn default() -> Self {
        Self {
            image_urls: Vec::new(),
            images: Vec::new(),
            background_images: Vec::new(),
            image_cache: crate::image::ImageSourceCache::new(),
            binding_values: Vec::new(),
            shadow_values: Vec::new(),
            font_values: Vec::new(),
            icon_transforms: Vec::new(),
            icon_sources: Vec::new(),
            colors: CssColorTable {
                owner: crate::identity::OwnerId::new(),
                exprs: RefCell::new(Vec::new()),
            },
            defined_colors: Vec::new(),
            extras: Vec::new(),
            keyframes: Vec::new(),
            binding_sets: Vec::new(),
        }
    }
}

impl CssValueTables {
    pub(crate) fn colors(&self) -> &CssColorTable {
        &self.colors
    }

    pub(crate) fn push_image_url(&mut self, url: String, base: Option<&Arc<str>>) -> CssImageUrlId {
        let relative = css_uri_scheme(&url).is_none() && !url.starts_with('/');
        let base = match base {
            Some(base) => Some(base.clone()),
            None if relative => css_current_directory_base(),
            None => None,
        };
        self.image_urls.push(CssImageUrl {
            url: Arc::from(url),
            base,
            identity: crate::image::ImageSourceId::new(),
            cache: self.image_cache.clone(),
            symbolic_svg: Arc::default(),
        });
        CssImageUrlId(self.image_urls.len() - 1)
    }

    fn push_image(&mut self, image: CssImageSpec) -> CssImageSpecId {
        self.images.push(image);
        CssImageSpecId(self.images.len() - 1)
    }
}

// GTK's parser resolves url() of a data document against the current directory at parse time;
// the base then names that directory with a trailing slash.
fn css_current_directory_base() -> Option<Arc<str>> {
    let directory = std::env::current_dir().ok()?;
    let location = crate::file_chooser::FileLocation::from_path(&directory).ok()?;
    Some(Arc::from(format!(
        "{}/",
        location.uri().trim_end_matches('/')
    )))
}

impl CssImageUrl {
    /// The -gtk-recolor symbolic SVG document and renders of this URL.
    pub(crate) fn symbolic_svg(
        &self,
    ) -> std::sync::MutexGuard<'_, crate::css_image::CssSymbolicSvgCache> {
        self.symbolic_svg
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn begin_load(
        &self,
        namespace: Option<&crate::image::ImageResourceNamespace>,
        options: crate::png::PngDecodeOptions,
    ) -> Result<crate::image::ImageCacheAdmission, crate::image::ImageError> {
        self.cache.begin(
            self.identity,
            if self.is_resource() { namespace } else { None },
            options,
        )
    }

    pub fn is_resource(&self) -> bool {
        self.scheme()
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("resource"))
            || self.scheme().is_none()
                && self
                    .base()
                    .and_then(css_uri_scheme)
                    .is_some_and(|scheme| scheme.eq_ignore_ascii_case("resource"))
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn base(&self) -> Option<&str> {
        self.base.as_deref()
    }

    pub fn scheme(&self) -> Option<&str> {
        css_uri_scheme(&self.url)
    }
}

pub(crate) fn css_uri_scheme(value: &str) -> Option<&str> {
    let scheme = value.split_once(':')?.0;
    let mut bytes = scheme.bytes();
    bytes.next().filter(|byte| byte.is_ascii_alphabetic())?;
    bytes
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'))
        .then_some(scheme)
}

impl CssBorderWidths {
    pub fn sides(self) -> [f64; BOX_SIDES] {
        [self.top, self.right, self.bottom, self.left]
    }

    fn from_sides([top, right, bottom, left]: [f64; BOX_SIDES]) -> Self {
        Self {
            top,
            right,
            bottom,
            left,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum CssBorderLength {
    Pixels(f64),
    Points(f64),
    Picas(f64),
    Inches(f64),
    Centimeters(f64),
    Millimeters(f64),
    Em(f64),
    Ex(f64),
    Rem(f64),
    Calc(CssCalc),
}

const CSS_POINTS_PER_PICA: f64 = 12.0;
const CSS_INCHES_PER_CENTIMETER: f64 = 0.39370078740157477;
const CSS_INCHES_PER_MILLIMETER: f64 = 0.039370078740157477;
const CSS_X_HEIGHT_FONT_RATIO: f64 = 0.5;

impl CssBorderLength {
    // A negative calc() result clamps to zero at compute time, as CSS range checking.
    fn resolve(self, font_size: f64, default_size: f64, dpi: f64) -> Result<f64, CssError> {
        let value = self.resolve_signed(font_size, default_size, dpi)?;
        if value >= 0.0 {
            Ok(value)
        } else if matches!(self, Self::Calc(_)) {
            Ok(0.0)
        } else {
            Err(CssError::InvalidBorderGeometry)
        }
    }

    fn resolve_signed(self, font_size: f64, default_size: f64, dpi: f64) -> Result<f64, CssError> {
        let value = match self {
            Self::Pixels(value) => value,
            Self::Points(value) => value * dpi / crate::style_values::STYLE_FONT_POINTS_PER_INCH,
            Self::Picas(value) => {
                value * dpi / crate::style_values::STYLE_FONT_POINTS_PER_INCH * CSS_POINTS_PER_PICA
            }
            Self::Inches(value) => value * dpi,
            Self::Centimeters(value) => value * dpi * CSS_INCHES_PER_CENTIMETER,
            Self::Millimeters(value) => value * dpi * CSS_INCHES_PER_MILLIMETER,
            Self::Em(value) => value * font_size,
            Self::Ex(value) => value * CSS_X_HEIGHT_FONT_RATIO * font_size,
            // GTK3 resolves rem against the provider's default size.
            Self::Rem(value) => value * default_size,
            Self::Calc(calc) => calc.length_percent(font_size, default_size, dpi)?.pixels,
        };
        if value.is_finite() && value.abs() <= f64::from(MAX_CSS_LENGTH) {
            Ok(value)
        } else {
            Err(CssError::InvalidBorderGeometry)
        }
    }
}

/// Unit suffixes of CssCalc slots; longer suffixes precede their endings for matching.
const CSS_CALC_UNITS: [&str; CSS_CALC_UNIT_COUNT] = [
    "px", "pt", "pc", "in", "cm", "mm", "rem", "em", "ex", "%", "deg", "grad", "rad", "turn", "ms",
    "s", "",
];
const CSS_CALC_UNIT_COUNT: usize = 17;
const CSS_CALC_LENGTH_UNITS: std::ops::Range<usize> = 0..9;
const CSS_CALC_PERCENT: usize = 9;
const CSS_CALC_ANGLE_UNITS: std::ops::Range<usize> = 10..14;
const CSS_CALC_TIME_UNITS: std::ops::Range<usize> = 14..16;
const CSS_CALC_NUMBER: usize = 16;
const CSS_CALC_FUNCTION: &str = "calc(";
const CSS_DEGREES_PER_GRADIAN: f64 = 0.9;
const CSS_SECONDS_PER_MILLISECOND: f64 = 0.001;

/// Value classes a numeric CSS context admits. A bare number counts as pixels where lengths
/// are admitted and numbers are not, as GTK3's number-as-pixels parse.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CssNumberFlags {
    pub length: bool,
    pub percent: bool,
    pub angle: bool,
    pub time: bool,
    pub number: bool,
}

impl CssNumberFlags {
    pub(crate) const LENGTH: Self = Self {
        length: true,
        percent: false,
        angle: false,
        time: false,
        number: false,
    };

    pub(crate) const LENGTH_PERCENT: Self = Self {
        percent: true,
        ..Self::LENGTH
    };

    pub(crate) const ANGLE: Self = Self {
        length: false,
        percent: false,
        angle: true,
        time: false,
        number: false,
    };

    pub(crate) const TIME: Self = Self {
        length: false,
        percent: false,
        angle: false,
        time: true,
        number: false,
    };

    pub(crate) const NUMBER_PERCENT: Self = Self {
        length: false,
        percent: true,
        angle: false,
        time: false,
        number: true,
    };
}

/// Linear combination of CSS units, the closed form of GTK3 calc(): sums keep one coefficient
/// per unit and products or quotients only scale by plain numbers. Plain values use one slot.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CssCalc {
    terms: [f64; CSS_CALC_UNIT_COUNT],
    used: u32,
}

/// Resolved length-percentage: value = pixels + percent / 100 * reference length.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CssLengthPercent {
    pub pixels: f64,
    pub percent: f64,
}

impl CssLengthPercent {
    pub const fn percent(percent: f64) -> Self {
        Self {
            pixels: 0.0,
            percent,
        }
    }

    pub fn resolve(self, reference: f64) -> f64 {
        self.pixels + self.percent / CSS_PERCENT_SCALE * reference
    }
}

/// Pixel factor of one CssCalc length slot, matching CssBorderLength resolution.
fn css_length_factor(unit: usize, font_size: f64, default_size: f64, dpi: f64) -> f64 {
    let points = dpi / crate::style_values::STYLE_FONT_POINTS_PER_INCH;
    match CSS_CALC_UNITS[unit] {
        "pt" => points,
        "pc" => points * CSS_POINTS_PER_PICA,
        "in" => dpi,
        "cm" => dpi * CSS_INCHES_PER_CENTIMETER,
        "mm" => dpi * CSS_INCHES_PER_MILLIMETER,
        "rem" => default_size,
        "em" => font_size,
        "ex" => CSS_X_HEIGHT_FONT_RATIO * font_size,
        _ => 1.0,
    }
}

impl CssCalc {
    const fn single(unit: usize, value: f64) -> Self {
        let mut terms = [0.0; CSS_CALC_UNIT_COUNT];
        terms[unit] = value;
        Self {
            terms,
            used: 1 << unit,
        }
    }

    pub(crate) const fn percent(value: f64) -> Self {
        Self::single(CSS_CALC_PERCENT, value)
    }

    pub(crate) fn has_percent(self) -> bool {
        self.uses(CSS_CALC_PERCENT..CSS_CALC_PERCENT + 1)
    }

    fn uses(self, units: std::ops::Range<usize>) -> bool {
        units.into_iter().any(|unit| self.used & (1 << unit) != 0)
    }

    fn is_number(self) -> bool {
        self.used == 1 << CSS_CALC_NUMBER
    }

    fn scaled(mut self, factor: f64) -> Self {
        for term in &mut self.terms {
            *term *= factor;
        }
        self
    }

    fn sum(mut self, other: Self, sign: f64) -> Self {
        for (term, value) in self.terms.iter_mut().zip(other.terms) {
            *term += sign * value;
        }
        self.used |= other.used;
        self
    }

    // Lengths and percentages combine; angles, times and plain numbers stay on their own.
    fn admitted(self, flags: CssNumberFlags) -> bool {
        let length = self.uses(CSS_CALC_LENGTH_UNITS);
        let percent = self.uses(CSS_CALC_PERCENT..CSS_CALC_PERCENT + 1);
        let angle = self.uses(CSS_CALC_ANGLE_UNITS);
        let time = self.uses(CSS_CALC_TIME_UNITS);
        let number = self.uses(CSS_CALC_NUMBER..CSS_CALC_UNIT_COUNT);
        let classes = [length || percent, angle, time, number]
            .into_iter()
            .filter(|class| *class)
            .count();
        classes <= 1
            && (!length || flags.length)
            && (!percent || flags.percent)
            && (!angle || flags.angle)
            && (!time || flags.time)
            && (!number || flags.number)
            && self.terms.iter().all(|term| term.is_finite())
    }

    pub(crate) fn is_negative_literal(self) -> bool {
        self.used.count_ones() == 1 && self.terms.iter().any(|term| *term < 0.0)
    }

    /// Pixel and percentage parts against the node font size, provider default size and DPI.
    pub(crate) fn length_percent(
        self,
        font_size: f64,
        default_size: f64,
        dpi: f64,
    ) -> Result<CssLengthPercent, CssError> {
        let pixels = CSS_CALC_LENGTH_UNITS
            .map(|unit| self.terms[unit] * css_length_factor(unit, font_size, default_size, dpi))
            .sum::<f64>();
        let percent = self.terms[CSS_CALC_PERCENT];
        if pixels.is_finite()
            && percent.is_finite()
            && pixels.abs() <= f64::from(MAX_CSS_LENGTH)
            && percent.abs() <= f64::from(MAX_CSS_LENGTH)
        {
            Ok(CssLengthPercent { pixels, percent })
        } else {
            Err(CssError::InvalidBorderGeometry)
        }
    }

    pub(crate) fn degrees(self) -> f64 {
        CSS_CALC_ANGLE_UNITS
            .map(|unit| {
                self.terms[unit]
                    * match CSS_CALC_UNITS[unit] {
                        "grad" => CSS_DEGREES_PER_GRADIAN,
                        "rad" => CSS_FULL_TURN / CSS_TRANSFORM_RADIANS_PER_TURN,
                        "turn" => CSS_FULL_TURN,
                        _ => 1.0,
                    }
            })
            .sum()
    }

    pub(crate) fn seconds(self) -> f64 {
        self.terms[CSS_CALC_TIME_UNITS.start] * CSS_SECONDS_PER_MILLISECOND
            + self.terms[CSS_CALC_TIME_UNITS.start + 1]
    }

    pub(crate) fn number(self) -> f64 {
        self.terms[CSS_CALC_NUMBER] + self.terms[CSS_CALC_PERCENT] / CSS_PERCENT_SCALE
    }
}

pub(crate) fn css_is_calc(value: &str) -> bool {
    value
        .get(..CSS_CALC_FUNCTION.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(CSS_CALC_FUNCTION))
}

/// One numeric CSS value: a dimension, percentage or number token, or calc() with + and -
/// between whitespace, * and / by plain numbers and parentheses. Refused classes are errors.
pub(crate) fn parse_css_numeric(
    value: &str,
    offset: usize,
    flags: CssNumberFlags,
) -> Result<CssCalc, CssError> {
    let value = value.trim();
    let calc = if css_is_calc(value) {
        let mut parser = CssCalcParser {
            bytes: value.as_bytes(),
            position: CSS_CALC_FUNCTION.len(),
            offset,
            flags,
        };
        let calc = parser.sum()?;
        parser.skip_space();
        if parser.bytes.get(parser.position) != Some(&b')')
            || parser.position + 1 != parser.bytes.len()
        {
            return Err(CssError::Syntax { offset });
        }
        calc
    } else {
        css_dimension(value, offset, flags)?
    };
    if calc.admitted(flags) {
        Ok(calc)
    } else {
        Err(CssError::Unsupported { offset })
    }
}

fn css_dimension(token: &str, offset: usize, flags: CssNumberFlags) -> Result<CssCalc, CssError> {
    let lower = token.to_ascii_lowercase();
    let unit = CSS_CALC_UNITS
        .iter()
        .position(|unit| {
            !unit.is_empty()
                && lower.ends_with(unit)
                && lower[..lower.len() - unit.len()]
                    .bytes()
                    .last()
                    .is_some_and(|byte| byte.is_ascii_digit() || byte == b'.')
        })
        .unwrap_or(CSS_CALC_NUMBER);
    let number = decimal_number(&lower[..lower.len() - CSS_CALC_UNITS[unit].len()], offset)?;
    let unit = if unit == CSS_CALC_NUMBER && flags.length && !flags.number {
        0
    } else {
        unit
    };
    Ok(CssCalc::single(unit, number))
}

struct CssCalcParser<'b> {
    bytes: &'b [u8],
    position: usize,
    offset: usize,
    flags: CssNumberFlags,
}

impl CssCalcParser<'_> {
    fn skip_space(&mut self) -> bool {
        let start = self.position;
        while self
            .bytes
            .get(self.position)
            .is_some_and(|byte| byte.is_ascii_whitespace())
        {
            self.position += 1;
        }
        self.position != start
    }

    fn error(&self) -> CssError {
        CssError::Syntax {
            offset: self.offset,
        }
    }

    fn sum(&mut self) -> Result<CssCalc, CssError> {
        let mut value = self.product()?;
        loop {
            let spaced = self.skip_space();
            let sign = match self.bytes.get(self.position) {
                Some(b'+') => 1.0,
                Some(b'-') => -1.0,
                _ => return Ok(value),
            };
            self.position += 1;
            if !spaced || !self.skip_space() {
                return Err(self.error());
            }
            value = value.sum(self.product()?, sign);
        }
    }

    fn product(&mut self) -> Result<CssCalc, CssError> {
        let mut value = self.value()?;
        loop {
            // Whitespace before a sum operator belongs to sum(), which requires it.
            let before = self.position;
            self.skip_space();
            let multiply = match self.bytes.get(self.position) {
                Some(b'*') => true,
                Some(b'/') => false,
                _ => {
                    self.position = before;
                    return Ok(value);
                }
            };
            self.position += 1;
            self.skip_space();
            let other = self.value()?;
            value = if multiply && other.is_number() {
                value.scaled(other.number())
            } else if multiply && value.is_number() {
                other.scaled(value.number())
            } else if !multiply && other.is_number() && other.number() != 0.0 {
                value.scaled(other.number().recip())
            } else {
                return Err(self.error());
            };
        }
    }

    fn value(&mut self) -> Result<CssCalc, CssError> {
        self.skip_space();
        let rest = &self.bytes[self.position..];
        let nested = if rest.first() == Some(&b'(') {
            1
        } else if rest
            .get(..CSS_CALC_FUNCTION.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(CSS_CALC_FUNCTION.as_bytes()))
        {
            CSS_CALC_FUNCTION.len()
        } else {
            0
        };
        if nested != 0 {
            self.position += nested;
            let value = self.sum()?;
            self.skip_space();
            if self.bytes.get(self.position) != Some(&b')') {
                return Err(self.error());
            }
            self.position += 1;
            return Ok(value);
        }
        let start = self.position;
        if matches!(self.bytes.get(self.position), Some(b'+' | b'-')) {
            self.position += 1;
        }
        while self
            .bytes
            .get(self.position)
            .is_some_and(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'%'))
        {
            self.position += 1;
        }
        let token =
            std::str::from_utf8(&self.bytes[start..self.position]).map_err(|_| self.error())?;
        let flags = CssNumberFlags {
            number: true,
            ..self.flags
        };
        css_dimension(token, self.offset, flags)
    }
}

#[derive(Clone, Copy, Debug)]
enum CssBorderWidthValue {
    Length(CssBorderLength),
    Initial,
    Inherit,
}

#[derive(Clone, Copy, Debug)]
enum CssBorderStyleValue {
    Style(CssBorderStyle),
    Initial,
    Inherit,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum CssFontSize {
    Pixels(f64),
    Points(f64),
    Length(CssBorderLength),
    Keyword(f64),
    Parent(f64),
    Calc(CssCalc),
}

#[derive(Clone, Copy, Debug)]
enum CssOutlineColorValue {
    Color(PaintColor),
    Inherit,
    Initial,
}

#[derive(Clone, Copy, Debug)]
enum CssOutlineRadiusValue {
    Radius(CssCornerRadius),
    Inherit,
    Initial,
}

// Settings give initial family/size and screen DPI; the legacy size applies at its own node
// after CSS unless a widget modifier protects it. Descendants inherit that result.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CssFontInputs {
    pub family: String,
    pub size: f64,
    pub absolute_size: bool,
    pub dpi: Option<f64>,
    pub legacy_size: Option<CssFontSize>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct CssStyleInputs {
    pub font: CssFontInputs,
    pub legacy_border_width: Option<u32>,
}

impl Default for CssFontInputs {
    fn default() -> Self {
        Self {
            family: CSS_INITIAL_FONT_FAMILY.to_owned(),
            size: CSS_INITIAL_FONT_SIZE_POINTS,
            absolute_size: false,
            dpi: None,
            legacy_size: None,
        }
    }
}

impl CssFontInputs {
    fn pixels(&self, dpi: f64) -> Result<f64, CssError> {
        if self.absolute_size {
            CssFontSize::Pixels(self.size)
        } else {
            CssFontSize::Points(self.size)
        }
        .pixels(dpi)
    }
}

const CSS_FONT_SIZE_STEP: f64 = 1.2;
const CSS_FONT_SIZE_KEYWORDS: [(&str, f64); 7] = [
    ("xx-small", 3.0 / 5.0),
    ("x-small", 3.0 / 4.0),
    ("small", 8.0 / 9.0),
    ("medium", 1.0),
    ("large", 6.0 / 5.0),
    ("x-large", 3.0 / 2.0),
    ("xx-large", 2.0),
];

// GTK font-size grammar: absolute keywords scale the default size, smaller/larger step the
// parent by 1.2, percentages and em/ex use the parent, rem the default size.
fn font_size_value(value: &str, offset: usize) -> Result<CssFontSize, CssError> {
    let lower = value.to_ascii_lowercase();
    if let Some((_, factor)) = CSS_FONT_SIZE_KEYWORDS
        .iter()
        .find(|(name, _)| *name == lower)
    {
        return Ok(CssFontSize::Keyword(*factor));
    }
    match lower.as_str() {
        "smaller" => return Ok(CssFontSize::Parent(1.0 / CSS_FONT_SIZE_STEP)),
        "larger" => return Ok(CssFontSize::Parent(CSS_FONT_SIZE_STEP)),
        _ => {}
    }
    if css_is_calc(value) {
        return Ok(CssFontSize::Calc(parse_css_numeric(
            value,
            offset,
            CssNumberFlags::LENGTH_PERCENT,
        )?));
    }
    if let Some(number) = lower.strip_suffix('%') {
        let percent = unitless_number(number, offset)?;
        if percent < 0.0 {
            return Err(CssError::Limit { offset });
        }
        return Ok(CssFontSize::Parent(percent / CSS_PERCENT_SCALE));
    }
    Ok(match box_length(value, offset, false)? {
        CssBorderLength::Pixels(size) => CssFontSize::Pixels(size),
        CssBorderLength::Points(size) => CssFontSize::Points(size),
        length => CssFontSize::Length(length),
    })
}

impl CssFontSize {
    fn resolve(self, dpi: f64, parent: f64, default: f64) -> Result<f64, CssError> {
        let pixels = match self {
            Self::Keyword(factor) => default * factor,
            Self::Parent(factor) => parent * factor,
            Self::Length(length) => length.resolve(parent, default, dpi)?,
            Self::Calc(calc) => calc
                .length_percent(parent, default, dpi)?
                .resolve(parent)
                .max(0.0),
            _ => return self.pixels(dpi),
        };
        if !pixels.is_finite() || pixels < 0.0 {
            return Err(CssError::InvalidContext);
        }
        Ok(pixels)
    }

    fn pixels(self, dpi: f64) -> Result<f64, CssError> {
        let pixels = match self {
            Self::Pixels(value) => value,
            Self::Points(value) => value * dpi / crate::style_values::STYLE_FONT_POINTS_PER_INCH,
            _ => return Err(CssError::InvalidContext),
        };
        if !pixels.is_finite() || pixels < 0.0 {
            return Err(CssError::InvalidContext);
        }
        Ok(pixels)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CssFontProperty {
    Family,
    Style,
    Variant,
    Weight,
    Stretch,
}

impl CssFontProperty {
    const NAMES: [&'static str; CSS_FONT_PROPERTY_COUNT] = [
        "font-family",
        "font-style",
        "font-variant",
        "font-weight",
        "font-stretch",
    ];

    fn property(self) -> &'static str {
        Self::NAMES[self.index()]
    }

    fn index(self) -> usize {
        self as usize
    }
}

const CSS_FONT_PROPERTY_COUNT: usize = 5;
const CSS_INITIAL_FONT_FAMILY: &str = "Sans";
const CSS_INITIAL_FONT_SIZE_POINTS: f64 = 10.0;
const CSS_FONT_WEIGHT_NORMAL: i32 = 400;
const CSS_FONT_WEIGHT_BOLD: i32 = 700;
const CSS_FONT_WEIGHT_THIN: i32 = 100;
const CSS_FONT_WEIGHT_HEAVY: i32 = 900;
const CSS_FONT_WEIGHT_MAXIMUM: i32 = 1000;
const CSS_FONT_WEIGHT_STEP: i32 = 100;
const CSS_FONT_BOLDER_THRESHOLD: i32 = 600;
const CSS_FONT_LIGHTER_THRESHOLD: i32 = 500;
const CSS_ESCAPE_HEX_DIGITS: usize = 6;

#[derive(Clone, Debug)]
enum CssFontValue {
    Family(Arc<str>),
    Style(crate::text_attributes::TextFontStyle),
    Variant(crate::text_attributes::TextFontVariant),
    Weight(i32),
    RelativeWeight { bolder: bool },
    Stretch(crate::text_attributes::TextFontStretch),
    Initial(CssFontProperty),
    Inherit(CssFontProperty),
}

impl CssFontValue {
    fn property(&self) -> CssFontProperty {
        match self {
            Self::Family(_) => CssFontProperty::Family,
            Self::Style(_) => CssFontProperty::Style,
            Self::Variant(_) => CssFontProperty::Variant,
            Self::Weight(_) => CssFontProperty::Weight,
            Self::RelativeWeight { .. } => CssFontProperty::Weight,
            Self::Stretch(_) => CssFontProperty::Stretch,
            Self::Initial(property) | Self::Inherit(property) => *property,
        }
    }
}

// Font identity is owned apart from Copy paint scalars; declared fields replace inherited ones.
// Inherit/relative markers keep expression identity for invalidation even if values coincide.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct CssFontProperties {
    pub family: Option<String>,
    pub style: Option<crate::text_attributes::TextFontStyle>,
    pub variant: Option<crate::text_attributes::TextFontVariant>,
    pub weight: Option<i32>,
    pub stretch: Option<crate::text_attributes::TextFontStretch>,
    pub relative_weight: Option<bool>,
    pub inherited_fields: u8,
}

impl CssFontProperties {
    pub(crate) fn has_property(&self, name: &str) -> bool {
        match name {
            "font-family" => self.family.is_some(),
            "font-style" => self.style.is_some(),
            "font-variant" => self.variant.is_some(),
            "font-weight" => self.weight.is_some(),
            "font-stretch" => self.stretch.is_some(),
            _ => false,
        }
    }

    fn copy_property(
        &mut self,
        property: CssFontProperty,
        font: &crate::text_attributes::TextFontDescription,
    ) {
        match property {
            CssFontProperty::Family => self.family = font.family.clone(),
            CssFontProperty::Style => self.style = Some(font.style),
            CssFontProperty::Variant => self.variant = Some(font.variant),
            CssFontProperty::Weight => self.weight = Some(font.weight),
            CssFontProperty::Stretch => self.stretch = Some(font.stretch),
        }
    }

    pub(crate) fn apply(&self, font: &mut crate::text_attributes::TextFontDescription) {
        if let Some(family) = &self.family {
            font.family = Some(family.clone());
        }
        if let Some(style) = self.style {
            font.style = style;
        }
        if let Some(variant) = self.variant {
            font.variant = variant;
        }
        if let Some(weight) = self.weight {
            font.weight = weight;
        }
        if let Some(stretch) = self.stretch {
            font.stretch = stretch;
        }
    }
}

pub(crate) struct CssFontOverride {
    pub priority: u32,
    pub provider: usize,
    pub properties: CssFontProperties,
}

impl CssFontOverride {
    fn rank(&self) -> Rank {
        CssPropertyOverride {
            priority: self.priority,
            provider: self.provider,
            color: None,
            background: None,
            font_size: None,
        }
        .rank()
    }
}

#[derive(Clone, Copy, Debug)]
struct CssShadowValueId(usize);

#[derive(Clone, Debug)]
enum CssShadowValue {
    Inherit,
    Parsed(Vec<ShadowComponents>),
    Resolved(CssBoxShadows),
}

type ShadowLength = CssBorderLength;

#[derive(Clone, Copy, Eq, PartialEq)]
enum CssShadowKind {
    Box,
    Icon,
}

#[derive(Clone, Copy, Debug)]
struct ShadowComponents {
    geometry: [ShadowLength; CSS_SHADOW_COMPONENTS],
    color: PaintColor,
    inset: bool,
}

#[derive(Clone, Copy, Debug)]
struct CssBindingValueId(usize);

#[derive(Clone, Debug)]
enum CssBindingValue {
    Inherit,
    Names(Vec<String>),
}

#[derive(Clone, Copy, Debug)]
enum Corner {
    TopLeft,
    TopRight,
    BottomRight,
    BottomLeft,
}

impl Corner {
    fn index(self) -> usize {
        self as usize
    }

    // True when name is prefix + this corner (top-left, ...) + suffix.
    fn is_property(self, name: &str, prefix: &str, suffix: &str) -> bool {
        let names = ["top-left", "top-right", "bottom-right", "bottom-left"];
        name.strip_prefix(prefix)
            .and_then(|name| name.strip_suffix(suffix))
            == Some(names[self.index()])
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Side {
    Top,
    Right,
    Bottom,
    Left,
}

impl Side {
    const ALL: [Self; BOX_SIDES] = [Self::Top, Self::Right, Self::Bottom, Self::Left];

    fn border_color_index(self) -> usize {
        [
            BORDER,
            BORDER_RIGHT_COLOR,
            BORDER_BOTTOM_COLOR,
            BORDER_LEFT_COLOR,
        ][self.index()]
    }

    fn border_width_index(self) -> usize {
        [
            BORDER_WIDTH,
            BORDER_RIGHT_WIDTH,
            BORDER_BOTTOM_WIDTH,
            BORDER_LEFT_WIDTH,
        ][self.index()]
    }

    // True when name is prefix + this side (top, right, ...) + suffix.
    fn is_property(self, name: &str, prefix: &str, suffix: &str) -> bool {
        let names = ["top", "right", "bottom", "left"];
        name.strip_prefix(prefix)
            .and_then(|name| name.strip_suffix(suffix))
            == Some(names[self.index()])
    }

    pub(crate) fn index(self) -> usize {
        self as usize
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CssSectionType {
    Document,
    Import,
    ColorDefinition,
    BindingSet,
    Ruleset,
    Selector,
    Declaration,
    Value,
    Keyframes,
}

// GTK sections are live while the parser is inside them: a parsing-error handler reads the
// parser's position as their end, and the end is fixed where GTK closes the section. Ends are
// packed as line << 32 | position.
#[derive(Debug)]
struct SectionData {
    type_: CssSectionType,
    file: Option<Arc<str>>,
    parent: Option<CssSection>,
    start_line: u32,
    start_position: u32,
    end: std::sync::atomic::AtomicU64,
    live_end: std::sync::atomic::AtomicU64,
    emitting: std::sync::atomic::AtomicBool,
}

fn pack_section_end((line, position): (u32, u32)) -> u64 {
    (u64::from(line) << u32::BITS) | u64::from(position)
}

fn unpack_section_end(packed: u64) -> (u32, u32) {
    ((packed >> u32::BITS) as u32, packed as u32)
}

/// Parsed immutable source observations; positions are zero-based UTF-8 byte columns.
/// An identity string implies no filesystem read or GFile.
#[derive(Clone, Debug)]
pub struct CssSection(Arc<SectionData>);

impl CssSection {
    fn parsed(
        line_starts: &[usize],
        start: usize,
        end: usize,
        type_: CssSectionType,
        file: Option<Arc<str>>,
        parent: Option<Self>,
    ) -> Self {
        let (start_line, start_position) = source_position(line_starts, start);
        let end = pack_section_end(source_position(line_starts, end));
        Self(Arc::new(SectionData {
            type_,
            file,
            parent,
            start_line,
            start_position,
            end: std::sync::atomic::AtomicU64::new(end),
            live_end: std::sync::atomic::AtomicU64::new(end),
            emitting: std::sync::atomic::AtomicBool::new(false),
        }))
    }

    // Where GTK closes this section; the live end (an error's position) is kept.
    fn close_at(&self, line_starts: &[usize], offset: usize) {
        let end = pack_section_end(source_position(line_starts, offset));
        self.0.end.store(end, std::sync::atomic::Ordering::Relaxed);
    }

    // While its parsing-error is emitted, a section and its ancestors answer the error's
    // position as their end, as GTK's still-open sections do.
    pub(crate) fn set_emitting(&self, emitting: bool) {
        let mut current = Some(self);
        while let Some(section) = current {
            section
                .0
                .emitting
                .store(emitting, std::sync::atomic::Ordering::Relaxed);
            current = section.0.parent.as_ref();
        }
    }

    fn current_end(&self) -> (u32, u32) {
        let ordering = std::sync::atomic::Ordering::Relaxed;
        let packed = if self.0.emitting.load(ordering) {
            self.0.live_end.load(ordering)
        } else {
            self.0.end.load(ordering)
        };
        unpack_section_end(packed)
    }

    pub fn get_start_line(&self) -> u32 {
        self.0.start_line
    }

    pub fn get_start_position(&self) -> u32 {
        self.0.start_position
    }

    pub fn get_end_line(&self) -> u32 {
        self.current_end().0
    }

    pub fn get_end_position(&self) -> u32 {
        self.current_end().1
    }

    pub fn get_file(&self) -> Option<Arc<str>> {
        self.0.file.clone()
    }

    pub fn get_parent(&self) -> Option<Self> {
        self.0.parent.clone()
    }

    pub fn get_section_type(&self) -> CssSectionType {
        self.0.type_
    }

    pub fn retain(&self) -> Self {
        self.clone()
    }

    pub fn release(self) {
        drop(self);
    }
}

fn source_position(line_starts: &[usize], offset: usize) -> (u32, u32) {
    let line = line_starts.partition_point(|start| *start <= offset) - 1;
    (line as u32, (offset - line_starts[line]) as u32)
}

#[derive(Clone, Debug)]
struct Rule {
    selectors: Vec<Selector>,
    declarations: Vec<Declaration>,
    sections: Vec<CssSection>,
}

/// Immutable stylesheet; equal priority resolves by caller provider order, then specificity and
/// rule order. Parsing keeps image URL identities without opening resources.
#[derive(Clone, Debug)]
pub struct CssStylesheet {
    image_owner: crate::identity::OwnerId,
    image_urls: Arc<[CssImageUrl]>,
    images: Arc<[CssImageSpec]>,
    background_images: Arc<[CssBackgroundImageValue]>,
    rules: Arc<[Rule]>,
    binding_values: Arc<[CssBindingValue]>,
    shadow_values: Arc<[CssShadowValue]>,
    font_values: Arc<[CssFontValue]>,
    icon_transforms: Arc<[CssIconTransformValue]>,
    icon_sources: Arc<[CssIconSourceValue]>,
    color_exprs: Arc<[CssColorExpr]>,
    defined_colors: Arc<[(String, CssColorExpr)]>,
    extras: Arc<[CssExtraValue]>,
    keyframes: Arc<[CssKeyframes]>,
    binding_sets: Arc<[CssBindingSetDefinition]>,
    priority: u32,
    selectors: usize,
    uses_sibling_nodes: bool,
    uses_sibling_position: bool,
    uses_opacity: bool,
    document: CssSection,
}

impl Filter {
    fn uses_sibling_position(&self) -> bool {
        match self {
            Self::Position(_) => true,
            Self::Not(inner) => inner.uses_sibling_position(),
            _ => false,
        }
    }
}

impl Selector {
    fn uses_sibling_nodes(&self) -> bool {
        self.parts
            .iter()
            .skip(1)
            .any(|part| matches!(part.from_previous, Relation::Adjacent | Relation::Sibling))
    }

    fn uses_sibling_position(&self) -> bool {
        self.parts
            .iter()
            .any(|part| part.filters.iter().any(Filter::uses_sibling_position))
    }
}

impl CssStylesheet {
    /// Strict parse: the first error GTK would report refuses the whole sheet. Imports refuse.
    pub fn parse(source: &str, priority: u32) -> Result<Self, CssError> {
        Self::parse_with_file(source, priority, None)
    }

    pub fn parse_with_file(
        source: &str,
        priority: u32,
        file: Option<&str>,
    ) -> Result<Self, CssError> {
        let (sheet, issues) = Self::parse_recovering(source, priority, file, None);
        match issues.into_iter().next() {
            Some(issue) => Err(issue.error),
            None => Ok(sheet),
        }
    }

    /// GTK3 provider parsing: invalid statements and declarations are skipped and reported in
    /// source order while valid rules, colors, keyframes and binding sets are kept.
    pub(crate) fn parse_recovering(
        source: &str,
        priority: u32,
        file: Option<&str>,
        loader: Option<&mut CssImportLoader<'_>>,
    ) -> (Self, Vec<CssParseIssue>) {
        let tables = CssValueTables::default();
        let owner = tables.colors.owner;
        let mut document = CssDocumentParser {
            tables,
            rules: Vec::new(),
            selectors: 0,
            issues: Vec::new(),
            files: Vec::new(),
            loader,
        };
        let section = document.parse_document(source, file.map(Arc::from), None);
        let tables = document.tables;
        let uses_sibling_nodes = document
            .rules
            .iter()
            .any(|rule| rule.selectors.iter().any(Selector::uses_sibling_nodes));
        let uses_sibling_position = document
            .rules
            .iter()
            .any(|rule| rule.selectors.iter().any(Selector::uses_sibling_position));
        let uses_opacity = document.rules.iter().any(|rule| {
            rule.declarations
                .iter()
                .any(|decl| matches!(decl, Declaration::Opacity(_)))
        }) || tables.keyframes.iter().any(|kf| {
            kf.frames.iter().any(|(_, decls)| {
                decls
                    .iter()
                    .any(|decl| matches!(decl, Declaration::Opacity(_)))
            })
        });
        let sheet = Self {
            image_owner: owner,
            image_urls: Arc::from(tables.image_urls),
            images: Arc::from(tables.images),
            background_images: Arc::from(tables.background_images),
            rules: Arc::from(document.rules),
            binding_values: Arc::from(tables.binding_values),
            shadow_values: Arc::from(tables.shadow_values),
            font_values: Arc::from(tables.font_values),
            icon_transforms: Arc::from(tables.icon_transforms),
            icon_sources: Arc::from(tables.icon_sources),
            color_exprs: Arc::from(tables.colors.exprs.into_inner()),
            defined_colors: Arc::from(tables.defined_colors),
            extras: Arc::from(tables.extras),
            keyframes: Arc::from(tables.keyframes),
            binding_sets: Arc::from(tables.binding_sets),
            priority,
            selectors: document.selectors,
            uses_sibling_nodes,
            uses_sibling_position,
            uses_opacity,
            document: section,
        };
        (sheet, document.issues)
    }

    pub(crate) fn uses_sibling_nodes(&self) -> bool {
        self.uses_sibling_nodes
    }

    pub(crate) fn uses_sibling_position(&self) -> bool {
        self.uses_sibling_position
    }

    pub(crate) fn uses_opacity(&self) -> bool {
        self.uses_opacity
    }

    /// True when the sheet declares a widget style property (-GtkWidget-focus-line-width).
    pub(crate) fn has_style_properties(&self) -> bool {
        self.extras
            .iter()
            .any(|extra| matches!(extra.name, CssExtraName::Style(_)))
    }

    /// Expression of the last @define-color with this name in this sheet.
    pub(crate) fn defined_color(&self, name: &str) -> Option<&CssColorExpr> {
        self.defined_colors
            .iter()
            .rev()
            .find_map(|(defined, color)| (defined == name).then_some(color))
    }

    /// Distinct @define-color names in definition order.
    pub fn defined_color_names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = Vec::new();
        for (name, _) in self.defined_colors.iter() {
            if !names.contains(&name.as_str()) {
                names.push(name);
            }
        }
        names
    }

    /// Keyframe offsets (0 to 1) of the last @keyframes block with this name, one list per
    /// keyframe, paired with that keyframe's declaration count.
    pub fn keyframes(&self, name: &str) -> Option<Vec<(Vec<f64>, usize)>> {
        let keyframes = self
            .keyframes
            .iter()
            .rev()
            .find(|frames| frames.name == name)?;
        Some(
            keyframes
                .frames
                .iter()
                .map(|(offsets, declarations)| (offsets.clone(), declarations.len()))
                .collect(),
        )
    }

    /// Last @keyframes block of this name: per offset, a sheet copy whose universal rule holds
    /// the keyframe declarations above every provider, and the properties they name.
    pub(crate) fn keyframe_sheets(
        &self,
        name: &str,
    ) -> Option<
        Vec<(
            f64,
            CssStylesheet,
            Vec<crate::css_animation::CssAnimatedProperty>,
        )>,
    > {
        let keyframes = self
            .keyframes
            .iter()
            .rev()
            .find(|frames| frames.name == name)?;
        let universal = Self::parse("* {}", 0)
            .ok()?
            .rules
            .first()?
            .selectors
            .clone();
        let mut sheets = Vec::new();
        for (offsets, declarations) in &keyframes.frames {
            let properties = declarations
                .iter()
                .flat_map(|declaration| self.animated_properties(declaration))
                .collect::<Vec<_>>();
            let rule = Rule {
                selectors: universal.clone(),
                declarations: declarations.clone(),
                sections: vec![self.document.clone(); declarations.len()],
            };
            let sheet = Self {
                rules: Arc::from(vec![rule]),
                priority: u32::MAX,
                ..self.clone()
            };
            for offset in offsets {
                sheets.push((*offset, sheet.clone(), properties.clone()));
            }
        }
        sheets.sort_by(|left, right| left.0.total_cmp(&right.0));
        Some(sheets)
    }

    fn animated_properties(
        &self,
        declaration: &Declaration,
    ) -> Vec<crate::css_animation::CssAnimatedProperty> {
        use crate::css_animation::CssAnimatedProperty as P;
        match declaration {
            Declaration::Color(_) => vec![P::Color],
            Declaration::Background(_) => vec![P::BackgroundColor],
            Declaration::BackgroundImage(_) => vec![P::BackgroundImage],
            Declaration::Border(_) | Declaration::BorderSide(..) => vec![P::BorderColors],
            Declaration::BorderWidth(_) | Declaration::BorderWidthSide(..) => {
                vec![P::BorderWidths]
            }
            Declaration::BorderRadius(_) | Declaration::CornerRadius(..) => vec![P::BorderRadii],
            Declaration::Outline { .. } => vec![P::OutlineColor, P::OutlineWidth],
            Declaration::OutlineColor(_) => vec![P::OutlineColor],
            Declaration::OutlineWidth(_) => vec![P::OutlineWidth],
            Declaration::OutlineOffset(_) => vec![P::OutlineOffset],
            Declaration::Padding(_) | Declaration::PaddingSide(..) => vec![P::Padding],
            Declaration::Margin(_) | Declaration::MarginSide(..) => vec![P::Margin],
            Declaration::MinWidth(_) => vec![P::MinWidth],
            Declaration::MinHeight(_) => vec![P::MinHeight],
            Declaration::Opacity(_) => vec![P::Opacity],
            Declaration::FontSize(_) => vec![P::FontSize],
            Declaration::Dpi(_) => vec![P::Dpi],
            Declaration::BoxShadow(_) => vec![P::BoxShadow],
            Declaration::TextShadow(_) => vec![P::TextShadow],
            Declaration::IconShadow(_) => vec![P::IconShadow],
            Declaration::IconTransform(_) => vec![P::IconTransform],
            Declaration::CaretColor { secondary, .. } => {
                vec![if *secondary {
                    P::SecondaryCaretColor
                } else {
                    P::CaretColor
                }]
            }
            Declaration::Extra(id) => match self.extras.get(id.0).map(|extra| &extra.name) {
                Some(CssExtraName::Known(index)) => P::ALL
                    .into_iter()
                    .filter(|property| property.named(CSS_EXTRA_PROPERTIES[*index].name))
                    .collect(),
                _ => Vec::new(),
            },
            _ => Vec::new(),
        }
    }

    pub fn binding_sets(&self) -> &[CssBindingSetDefinition] {
        &self.binding_sets
    }

    pub fn document_section(&self) -> CssSection {
        self.document.clone()
    }

    pub fn declaration_section(&self, rule: usize, declaration: usize) -> Option<CssSection> {
        self.rules.get(rule)?.sections.get(declaration).cloned()
    }

    pub const fn priority(&self) -> u32 {
        self.priority
    }

    pub fn with_priority(&self, priority: u32) -> Self {
        Self {
            priority,
            ..self.clone()
        }
    }

    pub(crate) fn image_url(&self, reference: CssImageReference) -> Option<&CssImageUrl> {
        (reference.owner == self.image_owner)
            .then(|| self.image_urls.get(reference.index))
            .flatten()
    }

    pub(crate) fn image_reference(&self, id: CssImageUrlId) -> Result<CssImageReference, CssError> {
        self.image_urls.get(id.0).ok_or(CssError::InvalidContext)?;
        Ok(CssImageReference {
            owner: self.image_owner,
            index: id.0,
        })
    }

    pub(crate) fn icon_image_source(
        &self,
        reference: CssIconImageReference,
    ) -> Option<Result<CssImageSource, CssError>> {
        if reference.owner != self.image_owner {
            return None;
        }
        let Some(CssIconSourceValue::Image(id)) = self.icon_sources.get(reference.index) else {
            return Some(Err(CssError::InvalidContext));
        };
        let scope = CssColorScope::new(&[self]);
        let palette = crate::css_image::css_palette("default", reference.color, &scope);
        Some(id.resolve(&CssImageCompute {
            sheet: self,
            color: reference.color,
            scope: &scope,
            lengths: CssLengthContext {
                font_size: DEFAULT_CSS_FONT_SIZE,
                default_size: DEFAULT_CSS_FONT_SIZE,
                dpi: crate::style_values::STYLE_FONT_DEFAULT_DPI,
            },
            palette: &palette,
        }))
    }

    fn image_url_section(&self, reference: CssImageReference) -> Option<CssSection> {
        self.image_url(reference)?;
        for (rule_index, rule) in self.rules.iter().enumerate() {
            for (index, declaration) in rule.declarations.iter().enumerate() {
                let image = |id: &CssImageSpecId| {
                    self.images
                        .get(id.0)
                        .is_some_and(|image| image.uses_url(reference.index))
                };
                let uses = match declaration {
                    Declaration::IconSource(id) => match self.icon_sources.get(id.0) {
                        Some(CssIconSourceValue::Image(id)) => image(id),
                        _ => false,
                    },
                    Declaration::BorderImageSource(CssBorderImageValue::Value(Some(id))) => {
                        image(id)
                    }
                    Declaration::BorderImage(value) => match &value.source {
                        CssBorderImageValue::Value(Some(id)) => image(id),
                        _ => false,
                    },
                    Declaration::BackgroundImage(id) => self
                        .background_images
                        .get(id.0)
                        .is_some_and(|value| value.uses_url(reference.index)),
                    _ => false,
                };
                if uses {
                    return self.declaration_section(rule_index, index);
                }
            }
        }
        None
    }

    /// Install validated resolved shadows through the ordinary universal cascade.
    /// Typed values have no fabricated stylesheet source section.
    pub fn from_box_shadows(shadows: CssBoxShadows, priority: u32) -> Result<Self, CssError> {
        let mut sheet = Self::parse("* {}", priority)?;
        let rules = Arc::get_mut(&mut sheet.rules).ok_or(CssError::InvalidContext)?;
        rules[0]
            .declarations
            .push(Declaration::BoxShadow(CssShadowValueId(0)));
        sheet.shadow_values = Arc::from(vec![CssShadowValue::Resolved(shadows)]);
        Ok(sheet)
    }

    pub fn rule_count(&self) -> usize {
        self.rules.len()
    }

    pub const fn selector_count(&self) -> usize {
        self.selectors
    }
}

/// Failure turning a computed CSS image or background into paint.
#[derive(Debug)]
pub enum CssGradientPaintError {
    Path(crate::vector_path::PathError),
    Gradient(VectorGradientError),
    Transform(crate::vector_transform::VectorTransformError),
    Image(crate::vector_render::VectorImageError),
    Geometry(crate::geometry::GeometryError),
    Vector(crate::vector_render::VectorRenderError),
    Render(crate::renderer::RenderError),
}

impl fmt::Display for CssGradientPaintError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "CSS gradient paint rejected: {self:?}")
    }
}

impl Error for CssGradientPaintError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Path(error) => Some(error),
            Self::Gradient(error) => Some(error),
            Self::Transform(error) => Some(error),
            Self::Image(error) => Some(error),
            Self::Geometry(error) => Some(error),
            Self::Vector(error) => Some(error),
            Self::Render(error) => Some(error),
        }
    }
}

/// Nonnegative radii: logical pixels, percentages of the painted box, or both from calc().
/// Specified em, ex, rem, physical units and calc() keep Calc until compute time resolves them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CssRadiusLength {
    Pixels(f64),
    Percent(f64),
    Mixed(CssLengthPercent),
    Calc(CssCalc),
}

impl CssRadiusLength {
    pub(crate) fn resolve(self, extent: f64) -> f64 {
        match self {
            Self::Pixels(value) => value,
            Self::Percent(value) => value / CSS_PERCENT_SCALE * extent,
            Self::Mixed(length) => length.resolve(extent).max(0.0),
            Self::Calc(calc) => Self::computed(calc, CssLengthContext::DEFAULT).resolve(extent),
        }
    }

    fn is_zero(self) -> bool {
        match self {
            Self::Pixels(value) | Self::Percent(value) => value <= 0.0,
            Self::Mixed(length) => length.pixels <= 0.0 && length.percent <= 0.0,
            Self::Calc(_) => false,
        }
    }

    // Negative calc() results clamp to zero, as CSS range checking.
    fn computed(calc: CssCalc, lengths: CssLengthContext) -> Self {
        let length = calc
            .length_percent(lengths.font_size, lengths.default_size, lengths.dpi)
            .unwrap_or_default();
        match (length.pixels, length.percent) {
            (pixels, percent) if percent == 0.0 => Self::Pixels(pixels.max(0.0)),
            (pixels, percent) if pixels == 0.0 => Self::Percent(percent.max(0.0)),
            _ => Self::Mixed(length),
        }
    }

    fn compute(self, lengths: CssLengthContext) -> Self {
        match self {
            Self::Calc(calc) => Self::computed(calc, lengths),
            value => value,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CssCornerRadius {
    pub x: CssRadiusLength,
    pub y: CssRadiusLength,
}

impl CssCornerRadius {
    pub const ZERO: Self = Self {
        x: CssRadiusLength::Pixels(0.0),
        y: CssRadiusLength::Pixels(0.0),
    };

    pub fn is_right_angle(self) -> bool {
        self.x.is_zero() && self.y.is_zero()
    }

    fn compute(self, lengths: CssLengthContext) -> Self {
        Self {
            x: self.x.compute(lengths),
            y: self.y.compute(lengths),
        }
    }
}

impl Default for CssCornerRadius {
    fn default() -> Self {
        Self::ZERO
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CssBorderRadii {
    pub top_left: CssCornerRadius,
    pub top_right: CssCornerRadius,
    pub bottom_right: CssCornerRadius,
    pub bottom_left: CssCornerRadius,
}

impl CssBorderRadii {
    pub fn is_right_angled(self) -> bool {
        self.corners()
            .into_iter()
            .all(CssCornerRadius::is_right_angle)
    }

    fn corners(self) -> [CssCornerRadius; CORNER_COUNT] {
        [
            self.top_left,
            self.top_right,
            self.bottom_right,
            self.bottom_left,
        ]
    }
}

/// Noninherited CSS focus outline. Width and signed offset remain fractional
/// logical pixels; corner percentages resolve only against the final outer box.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CssOutline {
    pub width: f64,
    pub offset: f64,
    pub style: CssBorderStyle,
    pub color: ProfiledColor,
    pub radii: CssBorderRadii,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CssIconEffect {
    #[default]
    None,
    Highlight,
    Dim,
}

/// One computed -gtk-icon-transform function (gtkcsstransformvalue.c types): lengths in
/// pixels, angles in degrees and matrices as VectorTransform coefficients.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CssTransformFunction {
    Matrix([f64; 6]),
    Translate([f64; 2]),
    Scale([f64; 2]),
    Rotate(f64),
    Skew([f64; 2]),
    SkewX(f64),
    SkewY(f64),
}

impl CssTransformFunction {
    /// The identity function of the same type, which pads the shorter list of a transition.
    pub fn identity(self) -> Self {
        match self {
            Self::Matrix(_) => {
                Self::Matrix(crate::vector_transform::VectorTransform::IDENTITY.coefficients())
            }
            Self::Translate(_) => Self::Translate([0.0; 2]),
            Self::Scale(_) => Self::Scale([1.0; 2]),
            Self::Rotate(_) => Self::Rotate(0.0),
            Self::Skew(_) => Self::Skew([0.0; 2]),
            Self::SkewX(_) => Self::SkewX(0.0),
            Self::SkewY(_) => Self::SkewY(0.0),
        }
    }

    // The pinned implementation feeds computed degree values into tan directly, with x in
    // yx and y in xy. Preserve both details.
    fn matrix(
        self,
    ) -> Result<
        crate::vector_transform::VectorTransform,
        crate::vector_transform::VectorTransformError,
    > {
        use crate::vector_transform::VectorTransform;

        match self {
            Self::Matrix([xx, xy, yx, yy, dx, dy]) => VectorTransform::new(xx, xy, yx, yy, dx, dy),
            Self::Translate([x, y]) => VectorTransform::translation(x, y),
            Self::Scale([x, y]) => VectorTransform::scaling(x, y),
            Self::Rotate(degrees) => VectorTransform::rotation(
                degrees * CSS_TRANSFORM_RADIANS_PER_TURN / CSS_TRANSFORM_DEGREES_PER_TURN,
            ),
            Self::Skew([x, y]) => VectorTransform::new(1.0, y.tan(), x.tan(), 1.0, 0.0, 0.0),
            Self::SkewX(x) => VectorTransform::new(1.0, 0.0, x.tan(), 1.0, 0.0, 0.0),
            Self::SkewY(y) => VectorTransform::new(1.0, y.tan(), 0.0, 1.0, 0.0, 0.0),
        }
    }
}

/// Resolved icon-local transform before the painter's 50%-50% origin adjustment: the computed
/// function list and its matrix; an unavailable matrix suppresses icon ink.
#[derive(Clone, Debug, PartialEq)]
pub struct CssIconTransform {
    matrix: Option<crate::vector_transform::VectorTransform>,
    functions: Arc<[CssTransformFunction]>,
}

impl Default for CssIconTransform {
    fn default() -> Self {
        Self {
            matrix: Some(crate::vector_transform::VectorTransform::IDENTITY),
            functions: Arc::from([]),
        }
    }
}

impl CssIconTransform {
    pub fn matrix(&self) -> Option<crate::vector_transform::VectorTransform> {
        self.matrix
    }

    /// The computed functions in source order; empty for none.
    pub fn functions(&self) -> &[CssTransformFunction] {
        &self.functions
    }

    fn resolve(
        operations: &[CssIconTransformOperation],
        font_size: f64,
        default_size: f64,
        dpi: f64,
    ) -> Result<Self, CssError> {
        let mut functions = Vec::with_capacity(operations.len());
        for operation in operations {
            functions.push(match *operation {
                CssIconTransformOperation::Matrix(matrix) => {
                    CssTransformFunction::Matrix(matrix.coefficients())
                }
                CssIconTransformOperation::Translate([x, y]) => CssTransformFunction::Translate([
                    x.resolve_signed(font_size, default_size, dpi)?,
                    y.resolve_signed(font_size, default_size, dpi)?,
                ]),
                CssIconTransformOperation::Scale(scale) => CssTransformFunction::Scale(scale),
                CssIconTransformOperation::Rotate(angle) => {
                    CssTransformFunction::Rotate(angle.degrees())
                }
                CssIconTransformOperation::Skew([x, y]) => {
                    CssTransformFunction::Skew([x.degrees(), y.degrees()])
                }
                CssIconTransformOperation::SkewX(x) => CssTransformFunction::SkewX(x.degrees()),
                CssIconTransformOperation::SkewY(y) => CssTransformFunction::SkewY(y.degrees()),
            });
        }
        Ok(Self::from_functions(functions.into()))
    }

    /// The transform of a computed function list, as for animated values.
    pub fn from_functions(functions: Arc<[CssTransformFunction]>) -> Self {
        let matrix = css_transform_product(&functions).filter(|matrix| {
            let [xx, xy, yx, yy, _, _] = matrix.coefficients();
            // Cairo's inversion fast path tests diagonal factors separately, so
            // determinant underflow alone must not suppress a pure nonzero scale.
            if xy == 0.0 && yx == 0.0 {
                xx != 0.0 && yy != 0.0
            } else {
                let determinant = xx * yy - yx * xy;
                determinant.is_finite() && determinant != 0.0
            }
        });
        Self { matrix, functions }
    }
}

/// Product of a function list applied in source order; None when a step is not finite.
pub(crate) fn css_transform_product(
    functions: &[CssTransformFunction],
) -> Option<crate::vector_transform::VectorTransform> {
    let mut matrix = crate::vector_transform::VectorTransform::IDENTITY;
    for function in functions {
        matrix = function.matrix().and_then(|step| step.then(matrix)).ok()?;
    }
    Some(matrix)
}

// Resolved logical-pixel shadows keep source order and profile-tagged color. Extent queries ignore
// color and inset entries as GTK does; clip expansion is bounded to GtkBorder's short range.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CssBoxShadow {
    pub horizontal_offset: f64,
    pub vertical_offset: f64,
    pub blur_radius: f64,
    pub spread: f64,
    pub color: ProfiledColor,
    pub inset: bool,
}

impl Default for CssBoxShadow {
    fn default() -> Self {
        Self {
            horizontal_offset: 0.0,
            vertical_offset: 0.0,
            blur_radius: 0.0,
            spread: 0.0,
            color: ProfiledColor::from_pixel(RgbaPixel::TRANSPARENT, RgbProfile::Srgb),
            inset: false,
        }
    }
}

impl CssBoxShadow {
    fn validate(&self) -> Result<(), CssError> {
        if [
            self.horizontal_offset,
            self.vertical_offset,
            self.blur_radius,
            self.spread,
        ]
        .into_iter()
        .any(|value| !value.is_finite() || value.abs() > f64::from(MAX_CSS_LENGTH))
            || self.blur_radius < 0.0
        {
            return Err(CssError::InvalidShadowGeometry);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CssShadowExtents {
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub left: i32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CssBoxShadows {
    values: [CssBoxShadow; MAX_CSS_BOX_SHADOWS],
    count: usize,
}

impl Default for CssBoxShadows {
    fn default() -> Self {
        Self {
            values: [CssBoxShadow::default(); MAX_CSS_BOX_SHADOWS],
            count: 0,
        }
    }
}

impl CssBoxShadows {
    pub fn new(values: &[CssBoxShadow]) -> Result<Self, CssError> {
        if values.len() > MAX_CSS_BOX_SHADOWS {
            return Err(CssError::Limit { offset: 0 });
        }
        let mut result = Self::default();
        for (index, value) in values.iter().enumerate() {
            value.validate()?;
            result.values[index] = *value;
        }
        result.count = values.len();
        Ok(result)
    }

    pub fn shadows(&self) -> &[CssBoxShadow] {
        &self.values[..self.count]
    }

    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn extents(&self) -> Result<CssShadowExtents, CssError> {
        let mut result = CssShadowExtents::default();
        for shadow in self.shadows() {
            shadow.validate()?;
            if shadow.inset {
                continue;
            }
            let radius = f64::from(
                crate::surface::AlphaBlurKernel::new(shadow.blur_radius)
                    .map_err(|_| CssError::InvalidShadowGeometry)?
                    .padding(),
            );
            let extent = |offset: f64| {
                let value = (radius + shadow.spread + offset).ceil().max(0.0);
                if value <= f64::from(i16::MAX) {
                    Ok(value as i32)
                } else {
                    Err(CssError::InvalidShadowGeometry)
                }
            };
            result.top = result.top.max(extent(-shadow.vertical_offset)?);
            result.right = result.right.max(extent(shadow.horizontal_offset)?);
            result.bottom = result.bottom.max(extent(shadow.vertical_offset)?);
            result.left = result.left.max(extent(-shadow.horizontal_offset)?);
        }
        Ok(result)
    }
}

/// Icon shadows share resolved box-shadow geometry but reject inset and spread.
/// The list inherits its resolved parent colors/lengths, and keeps source order.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CssIconShadows(CssBoxShadows);

impl CssIconShadows {
    pub fn new(shadows: &[CssBoxShadow]) -> Result<Self, CssError> {
        if shadows
            .iter()
            .any(|shadow| shadow.inset || shadow.spread != 0.0)
        {
            return Err(CssError::InvalidShadowGeometry);
        }
        CssBoxShadows::new(shadows).map(Self)
    }

    pub fn shadows(&self) -> &[CssBoxShadow] {
        self.0.shadows()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn extents(&self) -> Result<CssShadowExtents, CssError> {
        self.0.extents()
    }
}

/// Signed box insets in whole logical pixels: CSS margins, or a gadget's margin, border and
/// padding totals, which a negative margin can make negative.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CssInsets {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl CssInsets {
    pub const fn horizontal(self) -> i64 {
        self.left as i64 + self.right as i64
    }

    pub const fn vertical(self) -> i64 {
        self.top as i64 + self.bottom as i64
    }

    /// inner_box on a GdkRectangle, saturating at the i32 coordinate range.
    pub fn inner_rectangle(
        self,
        rect: crate::geometry::GdkRectangle,
    ) -> crate::geometry::GdkRectangle {
        let clamp = |value: i64| value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        crate::geometry::GdkRectangle {
            x: clamp(i64::from(rect.x) + i64::from(self.left)),
            y: clamp(i64::from(rect.y) + i64::from(self.top)),
            width: clamp((i64::from(rect.width) - self.horizontal()).max(0)),
            height: clamp((i64::from(rect.height) - self.vertical()).max(0)),
        }
    }

    /// The inner box of an outer box: shrinks by positive and grows by negative insets.
    /// Insets that exceed the size leave an empty box at the start edge.
    pub fn inner_box(
        self,
        margin_box: PixelRect,
    ) -> Result<PixelRect, crate::geometry::GeometryError> {
        let width = (i64::from(margin_box.width()) - self.horizontal()).max(0);
        let height = (i64::from(margin_box.height()) - self.vertical()).max(0);
        PixelRect::new(
            margin_box.x() + i64::from(self.left),
            margin_box.y() + i64::from(self.top),
            u32::try_from(width).map_err(|_| crate::geometry::GeometryError::DimensionTooLarge)?,
            u32::try_from(height).map_err(|_| crate::geometry::GeometryError::DimensionTooLarge)?,
        )
    }
}

/// Effective properties for one node: color, font-size, icon effects/shadows, carets inherit;
/// background, shadows, border, radii, padding, margin, minimum sizes, images reset.
#[derive(Clone, Debug, PartialEq)]
pub struct CssComputedStyle {
    pub minimum_width: u32,
    pub minimum_height: u32,
    pub color: ProfiledColor,
    pub caret_color: ProfiledColor,
    pub secondary_caret_color: ProfiledColor,
    pub background: ProfiledColor,
    /// Layered background images with their per-layer geometry; None when every layer is none.
    pub background_image: Option<CssBackgroundImage>,
    /// background-clip of the last layer: the box the background color fills.
    pub background_clip: CssBackgroundBox,
    pub box_shadows: CssBoxShadows,
    /// Top border color, also used by GTK's deprecated border-color shorthand query.
    pub border: ProfiledColor,
    pub border_right: ProfiledColor,
    pub border_bottom: ProfiledColor,
    pub border_left: ProfiledColor,
    /// Rounded top width for existing integer painters. Width queries retain
    /// all fractions and sides in border_widths; style initially suppresses them.
    pub border_width: u32,
    pub border_widths: CssBorderWidths,
    pub border_styles: CssBorderStyles,
    pub border_radii: CssBorderRadii,
    pub border_image: CssBorderImageValues,
    pub border_image_source: Option<CssBorderImageSource>,
    pub outline: CssOutline,
    /// Noninherited logical insets, zero by default.
    pub padding: WidgetPaintPadding,
    /// Signed: a negative margin grows the border box past the allocation, as GTK gadgets.
    pub margin: CssInsets,
    pub font_size: f64,
    pub dpi: f64,
    pub opacity: f64,
    pub icon_effect: CssIconEffect,
    pub icon_transform: CssIconTransform,
    pub icon_source: Option<CssIconSource>,
    pub icon_shadows: CssIconShadows,
    /// Inherited text-shadow list, sharing the icon-shadow grammar without inset or spread.
    pub text_shadows: CssIconShadows,
    pub text_decoration: CssTextDecoration,
    /// Inherited letter-spacing in pixels.
    pub letter_spacing: f64,
    /// OpenType feature list from font-kerning, font-variant-* and font-feature-settings.
    pub font_features: Option<Arc<str>>,
    pub transitions: Arc<[crate::css_animation::CssTransition]>,
    pub animations: Arc<[crate::css_animation::CssAnimation]>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CssTextDecorationLine {
    #[default]
    None,
    Underline,
    LineThrough,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CssTextDecorationStyle {
    #[default]
    Solid,
    Double,
    Wavy,
}

/// Computed text-decoration longhands; the color resolves currentColor at the node.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CssTextDecoration {
    pub line: CssTextDecorationLine,
    pub style: CssTextDecorationStyle,
    pub color: ProfiledColor,
}

// Effects for the properties represented by CssComputedStyle. Text and font
// effects remain distinct from paint: caret colors affect text but not REDRAW.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct CssStyleChange {
    pub size: bool,
    pub clip: bool,
    pub redraw: bool,
    pub alpha: bool,
    pub font: bool,
    pub text: bool,
}

/// Worker-safe historical CSS inputs. Finish painting with style first, then apply
/// background_image via WidgetPaint::with_background_image; omitting it omits requested CSS.
#[derive(Clone, Debug, PartialEq)]
pub struct CssBackgroundPaintStyle {
    pub style: WidgetPaintStyle,
    pub background_image: Option<CssBackgroundImage>,
}

impl CssComputedStyle {
    pub fn border_colors(&self) -> [ProfiledColor; BOX_SIDES] {
        [
            self.border,
            self.border_right,
            self.border_bottom,
            self.border_left,
        ]
    }

    pub(crate) fn set_uniform_border_color(&mut self, color: ProfiledColor) {
        self.border = color;
        self.border_right = color;
        self.border_bottom = color;
        self.border_left = color;
    }

    pub(crate) fn set_uniform_border_width(&mut self, width: u32) {
        let mut sides = [f64::from(width); BOX_SIDES];
        for (width, style) in sides.iter_mut().zip(self.border_styles.sides()) {
            if style.suppresses_width() {
                *width = 0.0;
            }
        }
        self.border_widths = CssBorderWidths::from_sides(sides);
        self.border_width = self.border_widths.top.round() as u32;
    }

    pub(crate) fn check_uniform_border_paint(&self) -> Result<(), CssError> {
        if self.border_image_source.is_some() {
            return Err(CssError::BorderImageRequiresFramePaint);
        }
        self.check_uniform_border_colors()?;
        let widths = self.border_widths.sides();
        if widths
            .iter()
            .any(|width| !width.is_finite() || *width < 0.0 || *width > f64::from(MAX_CSS_LENGTH))
        {
            return Err(CssError::InvalidBorderGeometry);
        }
        if widths.iter().any(|width| *width != self.border_widths.top) {
            return Err(CssError::AsymmetricBorderRequiresSidePaint);
        }
        if self.border_widths.top != f64::from(self.border_width) {
            return Err(CssError::FractionalBorderRequiresFractionalPaint);
        }
        if self.border_width > 0
            && self
                .border_styles
                .sides()
                .iter()
                .any(|style| *style != CssBorderStyle::Solid)
        {
            return Err(CssError::BorderStyleRequiresStylePaint);
        }
        Ok(())
    }

    fn check_uniform_border_colors(&self) -> Result<(), CssError> {
        if self
            .border_colors()
            .iter()
            .all(|color| *color == self.border)
        {
            Ok(())
        } else {
            Err(CssError::AsymmetricBorderRequiresSidePaint)
        }
    }

    pub(crate) fn changes_from(&self, before: &Self) -> CssStyleChange {
        let font = self.font_size != before.font_size || self.dpi != before.dpi;
        CssStyleChange {
            size: font
                || self.minimum_width != before.minimum_width
                || self.minimum_height != before.minimum_height
                || self.border_widths != before.border_widths
                || self.padding != before.padding
                || self.margin != before.margin,
            clip: self.box_shadows != before.box_shadows
                || self.icon_shadows != before.icon_shadows
                || self.text_shadows != before.text_shadows
                || self.icon_transform != before.icon_transform
                || self.border_image != before.border_image
                || self.border_image_source != before.border_image_source
                || self.outline.width != before.outline.width
                || self.outline.offset != before.outline.offset
                || self.outline.style != before.outline.style,
            redraw: self.color != before.color
                || self.background != before.background
                || self.background_image != before.background_image
                || self.background_clip != before.background_clip
                || self.box_shadows != before.box_shadows
                || self.border_colors() != before.border_colors()
                || self.border_widths != before.border_widths
                || self.border_styles != before.border_styles
                || self.border_radii != before.border_radii
                || self.border_image != before.border_image
                || self.border_image_source != before.border_image_source
                || self.outline != before.outline
                || self.icon_effect != before.icon_effect
                || self.icon_transform != before.icon_transform
                || self.icon_source != before.icon_source
                || self.icon_shadows != before.icon_shadows
                || self.text_shadows != before.text_shadows,
            alpha: self.opacity != before.opacity,
            font,
            text: font
                || self.text_decoration != before.text_decoration
                || self.letter_spacing != before.letter_spacing
                || self.font_features != before.font_features
                || self.color != before.color
                || self.caret_color != before.caret_color
                || self.secondary_caret_color != before.secondary_caret_color,
        }
    }

    /// Apply the computed palette/geometry to the base paint style, keeping its font policy.
    /// Opacity is not multiplied in and fonts are not processed; images, rounded corners refuse.
    pub fn apply_to_paint(&self, base: WidgetPaintStyle) -> Result<WidgetPaintStyle, CssError> {
        if self.background_image.is_some() {
            return Err(CssError::BackgroundImageRequiresMixedPaint);
        }
        self.check_square_paint()?;
        Ok(self.solid_paint_style(base))
    }

    pub fn apply_to_background_paint(
        &self,
        base: WidgetPaintStyle,
    ) -> Result<CssBackgroundPaintStyle, CssError> {
        self.check_square_paint()?;
        Ok(CssBackgroundPaintStyle {
            style: self.solid_paint_style(base),
            background_image: self.background_image.clone(),
        })
    }

    /// GTK gtk_css_style_get_pango_attributes: the text decoration (with its color when it
    /// differs from color), letter-spacing in whole pixels and the font feature list.
    pub fn text_attributes(&self) -> Option<crate::text_attributes::TextTagStyle> {
        use crate::text_attributes::{TextAttributeKey, TextUnderline};
        let mut style = crate::text_attributes::TextTagStyle::default();
        let decoration = self.text_decoration;
        let distinct = (decoration.color != self.color).then_some(decoration.color);
        match decoration.line {
            CssTextDecorationLine::Underline => {
                style.values.underline = match decoration.style {
                    CssTextDecorationStyle::Solid => TextUnderline::Single,
                    CssTextDecorationStyle::Double => TextUnderline::Double,
                    CssTextDecorationStyle::Wavy => TextUnderline::Error,
                };
                style.set_enabled(TextAttributeKey::Underline, true);
                style.values.underline_color = distinct;
                style.set_enabled(TextAttributeKey::UnderlineColor, distinct.is_some());
            }
            CssTextDecorationLine::LineThrough => {
                style.values.strikethrough = true;
                style.set_enabled(TextAttributeKey::Strikethrough, true);
                style.values.strikethrough_color = distinct;
                style.set_enabled(TextAttributeKey::StrikethroughColor, distinct.is_some());
            }
            CssTextDecorationLine::None => {}
        }
        let spacing = self.letter_spacing.trunc() as i32;
        if spacing != 0 {
            style.values.letter_spacing =
                spacing.saturating_mul(crate::text_attributes::TEXT_FONT_SCALE);
            style.set_enabled(TextAttributeKey::LetterSpacing, true);
        }
        if let Some(features) = &self.font_features {
            style.values.font_features = Some(features.to_string());
            style.set_enabled(TextAttributeKey::FontFeatures, true);
        }
        (decoration.line != CssTextDecorationLine::None
            || spacing != 0
            || self.font_features.is_some())
        .then_some(style)
    }

    /// Border, padding and content boxes of a border box, shrunk by this style's border widths
    /// and padding.
    pub fn background_boxes(&self, border_box: LogicalRect) -> CssBackgroundBoxes {
        let padding = self.padding;
        CssBackgroundBoxes::new(
            border_box,
            self.border_widths.sides(),
            [padding.top, padding.right, padding.bottom, padding.left].map(f64::from),
        )
    }

    /// GTK background rendering of a border box: the color in the last layer's clip box, then
    /// image layers bottom to top; rounded corners are left to the caller's shape.
    pub fn background_layers(
        &self,
        border_box: LogicalRect,
    ) -> Result<Vec<CssBackgroundInk>, CssGradientPaintError> {
        crate::css_image::css_background_inks(
            self.background,
            self.background_clip,
            self.background_image.as_ref(),
            &self.background_boxes(border_box),
        )
    }

    /// The image layers alone, for painters that already filled the background color; a blend
    /// group still carries the color it blends against.
    pub fn background_image_layers(
        &self,
        border_box: LogicalRect,
    ) -> Result<Vec<CssBackgroundInk>, CssGradientPaintError> {
        let image = self.background_image.as_ref();
        let color = if image.is_some_and(CssBackgroundImage::has_blend) {
            self.background
        } else {
            ProfiledColor::from_pixel(RgbaPixel::TRANSPARENT, RgbProfile::Srgb)
        };
        crate::css_image::css_background_inks(
            color,
            self.background_clip,
            image,
            &self.background_boxes(border_box),
        )
    }

    /// background_layers as rectangle fills carrying the caller's clip, for square painters.
    pub fn background_fills(
        &self,
        border_box: PixelRect,
        clip: Option<crate::vector_render::VectorClipRect>,
    ) -> Result<Vec<crate::vector_render::VectorClippedPaintFill>, CssGradientPaintError> {
        let area = LogicalRect {
            x: border_box.x() as f64,
            y: border_box.y() as f64,
            width: f64::from(border_box.width()),
            height: f64::from(border_box.height()),
        };
        crate::css_image::css_background_fills(self.background_layers(area)?, clip)
    }

    pub fn background_is_opaque(&self) -> bool {
        self.background.alpha() >= 1.0 && self.border_radii.is_right_angled()
    }

    fn check_square_paint(&self) -> Result<(), CssError> {
        self.check_uniform_border_paint()?;
        if !self.box_shadows.is_empty() {
            return Err(CssError::BoxShadowsRequireShadowPaint);
        }
        if self.border_radii.is_right_angled() {
            Ok(())
        } else {
            Err(CssError::RoundedCornersRequireRoundedPaint)
        }
    }

    fn solid_paint_style(&self, mut base: WidgetPaintStyle) -> WidgetPaintStyle {
        let palette = WidgetPaintPalette {
            background: self.background,
            border: self.border,
            text: self.color,
        };
        base.normal = palette;
        base.disabled = palette;
        base.active = palette;
        base.active_disabled = palette;
        base.border_width = self.border_width;
        base.padding = self.padding;
        base.font_size = self.font_size;
        base
    }
}

pub(crate) fn button_relief_node(
    mut node: CssNode,
    relief: ButtonRelief,
) -> Result<CssNode, CssError> {
    if relief.is_flat() {
        node.add_class(BUTTON_FLAT_CLASS)?;
    } else {
        node.classes.retain(|class| class != BUTTON_FLAT_CLASS);
    }
    Ok(node)
}

/// Pure CSS resolution with no partial publication; paths run root-to-leaf.
/// Higher priority, then later providers, outrank specificity; inheritance recomputed per ancestor.
pub fn resolve_css(
    providers: &[&CssStylesheet],
    path: &[CssNode],
) -> Result<CssComputedStyle, CssError> {
    resolve_css_internal(providers, None, None, None, path, None)
}

/// Resolve provider scopes along a root-to-leaf path; child-only providers cannot rewrite
/// ancestors and inheritance uses the preceding scope.
pub fn resolve_css_scoped(
    providers: &[&[&CssStylesheet]],
    path: &[CssNode],
) -> Result<CssComputedStyle, CssError> {
    if providers.len() != path.len() {
        return Err(CssError::InvalidContext);
    }
    resolve_css_internal(&[], Some(providers), None, None, path, None)
}

// Names are owned only at the final boundary; priority, specificity and declaration order pick
// each node's value, default empty, and only explicit inherit keeps the preceding node's.
pub fn resolve_css_bindings_scoped(
    scopes: &[&[&CssStylesheet]],
    path: &[CssNode],
) -> Result<Vec<String>, CssError> {
    if path.is_empty() || scopes.len() != path.len() {
        return Err(CssError::InvalidContext);
    }
    let mut selected: &[String] = &[];
    for (depth, scope) in scopes.iter().enumerate() {
        let mut winner: Option<(Rank, &CssBindingValue)> = None;
        for (provider_index, provider) in scope.iter().enumerate() {
            for (rule_index, rule) in provider.rules.iter().enumerate() {
                // Match selectors only for the few rules that set key bindings.
                let binds =
                    |declaration: &Declaration| matches!(declaration, Declaration::KeyBindings(_));
                if !rule.declarations.iter().any(binds) {
                    continue;
                }
                let Some(specificity) = rule.specificity(&path[..=depth]) else {
                    continue;
                };
                for (index, declaration) in rule.declarations.iter().enumerate() {
                    let Declaration::KeyBindings(id) = declaration else {
                        continue;
                    };
                    let rank = Rank {
                        priority: provider.priority,
                        provider: provider_index,
                        specificity,
                        rule: rule_index,
                        declaration: index,
                    };
                    if winner.as_ref().is_none_or(|(old, _)| rank >= *old) {
                        winner = Some((rank, &provider.binding_values[id.0]));
                    }
                }
            }
        }
        selected = match winner {
            Some((_, CssBindingValue::Inherit)) => selected,
            Some((_, CssBindingValue::Names(names))) => names,
            None => &[],
        };
    }
    Ok(selected.to_vec())
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct CssPropertyOverride {
    pub priority: u32,
    pub provider: usize,
    pub color: Option<ProfiledColor>,
    pub background: Option<ProfiledColor>,
    pub font_size: Option<f64>,
}

impl CssPropertyOverride {
    fn rank(self) -> Rank {
        Rank {
            priority: self.priority,
            provider: self.provider,
            specificity: Specificity {
                ids: 0,
                classes: 0,
                names: 0,
            },
            rule: 0,
            declaration: 0,
        }
    }
}

/// What one level of the cascade hands to the next. Each level depends only on the path,
/// sheets, overrides and inputs up to it, so a node's cascade can continue from its parent's
/// instead of resolving every ancestor again.
#[derive(Clone)]
pub(crate) struct CssCascade {
    depth: usize,
    result: CssComputedStyle,
    color: ProfiledColor,
    size: f64,
    extras: Vec<Arc<str>>,
    layer_images: Vec<Option<CssImage>>,
}

impl CssCascade {
    /// Number of path nodes resolved.
    pub(crate) fn depth(&self) -> usize {
        self.depth
    }

    pub(crate) fn computed(&self) -> &CssComputedStyle {
        &self.result
    }
}

/// The scoped cascade with overrides, continuing from `resume` when it covers a proper
/// prefix of the path. The caller vouches that the prefix inputs are the ones it was made of.
pub(crate) fn resolve_css_scoped_resuming(
    providers: &[&[&CssStylesheet]],
    overrides: &[Option<CssPropertyOverride>],
    style_inputs: &[CssStyleInputs],
    path: &[CssNode],
    resume: Option<&CssCascade>,
) -> Result<CssCascade, CssError> {
    if providers.len() != path.len()
        || overrides.len() != path.len()
        || style_inputs.len() != path.len()
    {
        return Err(CssError::InvalidContext);
    }
    resolve_css_cascade(
        &[],
        Some(providers),
        Some(overrides),
        Some(style_inputs),
        path,
        None,
        resume,
    )
}

pub(crate) fn resolve_css_scoped_with_final_color(
    providers: &[&[&CssStylesheet]],
    overrides: &[Option<CssPropertyOverride>],
    style_inputs: &[CssStyleInputs],
    path: &[CssNode],
    final_color: Option<ProfiledColor>,
) -> Result<CssComputedStyle, CssError> {
    if providers.len() != path.len()
        || overrides.len() != path.len()
        || style_inputs.len() != path.len()
    {
        return Err(CssError::InvalidContext);
    }
    resolve_css_internal(
        &[],
        Some(providers),
        Some(overrides),
        Some(style_inputs),
        path,
        final_color,
    )
}

pub fn resolve_css_section(
    providers: &[&CssStylesheet],
    path: &[CssNode],
    property: &str,
) -> Result<Option<CssSection>, CssError> {
    resolve_css_section_with_override(providers, path, property, None, None)
}

pub(crate) fn resolve_css_section_with_override(
    providers: &[&CssStylesheet],
    path: &[CssNode],
    property: &str,
    override_: Option<CssPropertyOverride>,
    font_override: Option<&CssFontOverride>,
) -> Result<Option<CssSection>, CssError> {
    if path.is_empty() {
        return Err(CssError::InvalidContext);
    }
    if matches!(
        property,
        "padding"
            | "border-width"
            | "border-style"
            | "border-color"
            | "border-radius"
            | "border-image"
            | "outline"
            | "outline-radius"
            | "-gtk-outline-radius"
    ) {
        return Ok(None);
    }
    let mut winner: Option<(Rank, Option<CssSection>)> = None;
    for (provider_index, provider) in providers.iter().enumerate() {
        for (rule_index, rule) in provider.rules.iter().enumerate() {
            let Some(specificity) = rule.specificity(path) else {
                continue;
            };
            for (index, declaration) in rule.declarations.iter().enumerate() {
                let applies = match (property, declaration) {
                    ("-gtk-icon-shadow" | "icon-shadow", Declaration::IconShadow(_))
                    | ("text-shadow", Declaration::TextShadow(_)) => true,
                    ("-gtk-icon-transform", Declaration::IconTransform(_))
                    | ("-gtk-icon-source", Declaration::IconSource(_)) => true,
                    ("outline-color", Declaration::OutlineColor(_))
                    | ("outline-width", Declaration::OutlineWidth(_))
                    | ("outline-offset", Declaration::OutlineOffset(_))
                    | ("outline-style", Declaration::OutlineStyle(_))
                    | (
                        "outline-color" | "outline-width" | "outline-style",
                        Declaration::Outline { .. },
                    ) => true,
                    (name, Declaration::OutlineRadii(_)) => matches!(
                        name.strip_prefix("-gtk-").unwrap_or(name),
                        "outline-top-left-radius"
                            | "outline-top-right-radius"
                            | "outline-bottom-right-radius"
                            | "outline-bottom-left-radius"
                    ),
                    (name, Declaration::OutlineCornerRadius(corner, _)) => {
                        let name = name.strip_prefix("-gtk-").unwrap_or(name);
                        corner.is_property(name, "outline-", "-radius")
                    }
                    ("color", Declaration::Color(_))
                    | (
                        "caret-color",
                        Declaration::CaretColor {
                            secondary: false, ..
                        },
                    )
                    | (
                        "-gtk-secondary-caret-color",
                        Declaration::CaretColor {
                            secondary: true, ..
                        },
                    )
                    | ("background-color", Declaration::Background(_))
                    | (
                        "border-top-color"
                        | "border-right-color"
                        | "border-bottom-color"
                        | "border-left-color",
                        Declaration::Border(_),
                    )
                    | (
                        "border-top-width"
                        | "border-right-width"
                        | "border-bottom-width"
                        | "border-left-width",
                        Declaration::BorderWidth(_),
                    )
                    | ("background-image", Declaration::BackgroundImage(_))
                    | ("border-image-source", Declaration::BorderImageSource(_))
                    | ("border-image-slice", Declaration::BorderImageSlice(_))
                    | ("border-image-width", Declaration::BorderImageWidth(_))
                    | ("border-image-repeat", Declaration::BorderImageRepeat(_))
                    | (
                        "border-image-source"
                        | "border-image-slice"
                        | "border-image-width"
                        | "border-image-repeat",
                        Declaration::BorderImage(_),
                    )
                    | ("box-shadow", Declaration::BoxShadow(_))
                    | ("-gtk-icon-effect" | "-gtk-image-effect", Declaration::IconEffect(_))
                    | ("font-size", Declaration::FontSize(_))
                    | ("opacity", Declaration::Opacity(_))
                    | ("-gtk-dpi", Declaration::Dpi(_))
                    | ("-gtk-key-bindings" | "gtk-key-bindings", Declaration::KeyBindings(_)) => {
                        true
                    }
                    ("min-width", Declaration::MinWidth(_))
                    | ("min-height", Declaration::MinHeight(_)) => true,
                    (
                        "padding-top" | "padding-right" | "padding-bottom" | "padding-left",
                        Declaration::Padding(_),
                    ) => true,
                    (
                        "margin-top" | "margin-right" | "margin-bottom" | "margin-left",
                        Declaration::Margin(_),
                    ) => true,
                    (
                        "border-top-left-radius"
                        | "border-top-right-radius"
                        | "border-bottom-right-radius"
                        | "border-bottom-left-radius",
                        Declaration::BorderRadius(_),
                    ) => true,
                    (
                        "border-top-style"
                        | "border-right-style"
                        | "border-bottom-style"
                        | "border-left-style",
                        Declaration::BorderStyle(_),
                    ) => true,
                    (name, Declaration::BorderWidthSide(side, _)) => {
                        side.is_property(name, "border-", "-width")
                    }
                    (name, Declaration::BorderStyleSide(side, _)) => {
                        side.is_property(name, "border-", "-style")
                    }
                    (name, Declaration::CornerRadius(corner, _)) => {
                        corner.is_property(name, "border-", "-radius")
                    }
                    (name, Declaration::BorderSide(side, _)) => {
                        side.is_property(name, "border-", "-color")
                    }
                    (name, Declaration::MarginSide(side, _)) => {
                        side.is_property(name, "margin-", "")
                    }
                    (name, Declaration::PaddingSide(side, _)) => {
                        side.is_property(name, "padding-", "")
                    }
                    (name, Declaration::Font(id)) => provider
                        .font_values
                        .get(id.0)
                        .is_some_and(|value| name == value.property().property()),
                    _ => false,
                };
                if applies {
                    let rank = Rank {
                        priority: provider.priority,
                        provider: provider_index,
                        specificity,
                        rule: rule_index,
                        declaration: index,
                    };
                    if winner
                        .as_ref()
                        .is_none_or(|(previous, _)| rank >= *previous)
                    {
                        winner = Some((rank, rule.sections.get(index).cloned()));
                    }
                }
            }
        }
    }
    if let Some(override_) = override_ {
        if override_.provider >= providers.len() {
            return Err(CssError::InvalidContext);
        }
        if matches!(property, "color") && override_.color.is_some()
            || matches!(property, "background-color") && override_.background.is_some()
            || matches!(property, "font-size") && override_.font_size.is_some()
        {
            let rank = override_.rank();
            if winner
                .as_ref()
                .is_none_or(|(previous, _)| rank >= *previous)
            {
                return Ok(None);
            }
        }
    }
    if let Some(override_) = font_override {
        if override_.provider >= providers.len() {
            return Err(CssError::InvalidContext);
        }
        if override_.properties.has_property(property)
            && winner
                .as_ref()
                .is_none_or(|(previous, _)| override_.rank() >= *previous)
        {
            return Ok(None);
        }
    }
    Ok(winner.and_then(|(_, section)| section))
}

pub(crate) fn resolve_css_font_properties(
    providers: &[&CssStylesheet],
    path: &[CssNode],
    inherited: &crate::text_attributes::TextFontDescription,
    initial: &CssFontInputs,
    override_: Option<&CssFontOverride>,
) -> Result<CssFontProperties, CssError> {
    if path.is_empty() {
        return Err(CssError::InvalidContext);
    }
    let mut winners: [Option<(Rank, &CssFontValue)>; CSS_FONT_PROPERTY_COUNT] =
        [None; CSS_FONT_PROPERTY_COUNT];
    for (provider_index, provider) in providers.iter().enumerate() {
        for (rule_index, rule) in provider.rules.iter().enumerate() {
            // Few rules set a font. Match selectors only for those that do.
            let sets_font = |declaration: &Declaration| matches!(declaration, Declaration::Font(_));
            if !rule.declarations.iter().any(sets_font) {
                continue;
            }
            let Some(specificity) = rule.specificity(path) else {
                continue;
            };
            for (index, declaration) in rule.declarations.iter().enumerate() {
                let Declaration::Font(id) = declaration else {
                    continue;
                };
                let value = &provider.font_values[id.0];
                let rank = Rank {
                    priority: provider.priority,
                    provider: provider_index,
                    specificity,
                    rule: rule_index,
                    declaration: index,
                };
                let winner = &mut winners[value.property().index()];
                if winner
                    .as_ref()
                    .is_none_or(|(previous, _)| rank >= *previous)
                {
                    *winner = Some((rank, value));
                }
            }
        }
    }
    let mut properties = CssFontProperties::default();
    for (_, value) in winners.iter().flatten() {
        match value {
            CssFontValue::Family(family) => properties.family = Some(family.to_string()),
            CssFontValue::Style(style) => properties.style = Some(*style),
            CssFontValue::Variant(variant) => properties.variant = Some(*variant),
            CssFontValue::Weight(weight) => properties.weight = Some(*weight),
            CssFontValue::Stretch(stretch) => properties.stretch = Some(*stretch),
            CssFontValue::RelativeWeight { bolder } => {
                properties.relative_weight = Some(*bolder);
                properties.weight = Some(if *bolder {
                    if inherited.weight < CSS_FONT_WEIGHT_NORMAL {
                        CSS_FONT_WEIGHT_NORMAL
                    } else if inherited.weight < CSS_FONT_BOLDER_THRESHOLD {
                        CSS_FONT_WEIGHT_BOLD
                    } else {
                        CSS_FONT_WEIGHT_HEAVY
                    }
                } else if inherited.weight > CSS_FONT_WEIGHT_BOLD {
                    CSS_FONT_WEIGHT_BOLD
                } else if inherited.weight > CSS_FONT_LIGHTER_THRESHOLD {
                    CSS_FONT_WEIGHT_NORMAL
                } else {
                    CSS_FONT_WEIGHT_THIN
                });
            }
            CssFontValue::Initial(property) => properties.copy_property(
                *property,
                &crate::text_attributes::TextFontDescription {
                    family: Some(initial.family.clone()),
                    ..Default::default()
                },
            ),
            CssFontValue::Inherit(property) => {
                properties.inherited_fields |= 1 << property.index();
                properties.copy_property(*property, inherited);
            }
        }
    }
    if let Some(override_) = override_ {
        if override_.provider >= providers.len() {
            return Err(CssError::InvalidContext);
        }
        let rank = override_.rank();
        let applies = |property: CssFontProperty| {
            winners[property.index()]
                .as_ref()
                .is_none_or(|(previous, _)| rank >= *previous)
        };
        if override_.properties.family.is_some() && applies(CssFontProperty::Family) {
            properties.family = override_.properties.family.clone();
            properties.inherited_fields &= !(1 << CssFontProperty::Family.index());
        }
        if override_.properties.style.is_some() && applies(CssFontProperty::Style) {
            properties.style = override_.properties.style;
            properties.inherited_fields &= !(1 << CssFontProperty::Style.index());
        }
        if override_.properties.variant.is_some() && applies(CssFontProperty::Variant) {
            properties.variant = override_.properties.variant;
            properties.inherited_fields &= !(1 << CssFontProperty::Variant.index());
        }
        if override_.properties.weight.is_some() && applies(CssFontProperty::Weight) {
            properties.weight = override_.properties.weight;
            properties.relative_weight = None;
            properties.inherited_fields &= !(1 << CssFontProperty::Weight.index());
        }
        if override_.properties.stretch.is_some() && applies(CssFontProperty::Stretch) {
            properties.stretch = override_.properties.stretch;
            properties.inherited_fields &= !(1 << CssFontProperty::Stretch.index());
        }
    }
    Ok(properties)
}

fn resolve_css_internal(
    providers: &[&CssStylesheet],
    scopes: Option<&[&[&CssStylesheet]]>,
    overrides: Option<&[Option<CssPropertyOverride>]>,
    style_inputs: Option<&[CssStyleInputs]>,
    path: &[CssNode],
    final_color: Option<ProfiledColor>,
) -> Result<CssComputedStyle, CssError> {
    let cascade = resolve_css_cascade(
        providers,
        scopes,
        overrides,
        style_inputs,
        path,
        final_color,
        None,
    )?;
    Ok(cascade.result)
}

fn resolve_css_cascade(
    providers: &[&CssStylesheet],
    scopes: Option<&[&[&CssStylesheet]]>,
    overrides: Option<&[Option<CssPropertyOverride>]>,
    style_inputs: Option<&[CssStyleInputs]>,
    path: &[CssNode],
    final_color: Option<ProfiledColor>,
    resume: Option<&CssCascade>,
) -> Result<CssCascade, CssError> {
    if path.is_empty() {
        return Err(CssError::InvalidContext);
    }
    let black = ProfiledColor::from_pixel(RgbaPixel::BLACK, RgbProfile::Srgb);
    let transparent = ProfiledColor::from_pixel(RgbaPixel::TRANSPARENT, RgbProfile::Srgb);
    let mut inherited_color = black;
    let mut inherited_size = DEFAULT_CSS_FONT_SIZE;
    let mut inherited_opacity = 1.0;
    let mut inherited_dpi = crate::style_values::STYLE_FONT_DEFAULT_DPI;
    let mut inherited_icon_effect = CssIconEffect::None;
    let mut inherited_caret_colors: Option<[ProfiledColor; 2]> = None;
    let mut inherited_shadows = CssBoxShadows::default();
    let mut result = CssComputedStyle {
        minimum_width: 0,
        minimum_height: 0,
        color: black,
        caret_color: black,
        secondary_caret_color: black,
        background: transparent,
        background_image: None,
        background_clip: CssBackgroundBox::Border,
        box_shadows: CssBoxShadows::default(),
        border: black,
        border_right: black,
        border_bottom: black,
        border_left: black,
        border_width: 0,
        border_widths: CssBorderWidths::default(),
        border_styles: CssBorderStyles::default(),
        border_radii: CssBorderRadii::default(),
        border_image: CssBorderImageValues::default(),
        border_image_source: None,
        outline: CssOutline {
            width: 0.0,
            offset: 0.0,
            style: CssBorderStyle::None,
            color: black,
            radii: CssBorderRadii::default(),
        },
        padding: WidgetPaintPadding::default(),
        margin: CssInsets::default(),
        font_size: inherited_size,
        dpi: inherited_dpi,
        opacity: 1.0,
        icon_effect: inherited_icon_effect,
        icon_transform: CssIconTransform::default(),
        icon_source: Some(CssIconSource::Builtin {
            foreground: black,
            background: transparent,
        }),
        icon_shadows: CssIconShadows::default(),
        text_shadows: CssIconShadows::default(),
        text_decoration: CssTextDecoration {
            line: CssTextDecorationLine::None,
            style: CssTextDecorationStyle::Solid,
            color: black,
        },
        letter_spacing: 0.0,
        font_features: None,
        transitions: Vec::new().into(),
        animations: Vec::new().into(),
    };
    let initial_extras = css_extra_initial_values();
    let mut extras = initial_extras.clone();
    let mut inherited_layer_images: Vec<Option<CssImage>> = vec![None];
    let mut first = 1;
    if let Some(resume) = resume.filter(|resume| (1..path.len()).contains(&resume.depth)) {
        // The state the loop below leaves after level resume.depth.
        first = resume.depth + 1;
        result = resume.result.clone();
        inherited_color = resume.color;
        inherited_size = resume.size;
        inherited_dpi = result.dpi;
        inherited_opacity = result.opacity;
        inherited_icon_effect = result.icon_effect;
        inherited_shadows = result.box_shadows;
        inherited_caret_colors = Some([result.caret_color, result.secondary_caret_color]);
        extras = resume.extras.clone();
        inherited_layer_images = resume.layer_images.clone();
    }
    for depth in first..=path.len() {
        let providers = scopes.map_or(providers, |contexts| contexts[depth - 1]);
        let color_scope = CssColorScope::new(providers);
        let mut winners: [Option<Winner>; PROPERTY_COUNT] = [None; PROPERTY_COUNT];
        let mut extra_winners: Vec<Option<(Rank, &CssExtraSpecified)>> =
            vec![None; CSS_EXTRA_PROPERTIES.len()];
        for (provider_index, provider) in providers.iter().enumerate() {
            for (rule_index, rule) in provider.rules.iter().enumerate() {
                let Some(specificity) = rule.specificity(&path[..depth]) else {
                    continue;
                };
                for (declaration_index, declaration) in
                    rule.declarations.iter().copied().enumerate()
                {
                    let rank = Rank {
                        priority: provider.priority,
                        provider: provider_index,
                        specificity,
                        rule: rule_index,
                        declaration: declaration_index,
                    };
                    let mut set = |index: usize, value: Value| {
                        set_winner(&mut winners[index], Winner { rank, value })
                    };
                    match declaration {
                        Declaration::KeyBindings(_) => {}
                        Declaration::Extra(id) => {
                            if let Some(CssExtraValue {
                                name: CssExtraName::Known(index),
                                value,
                            }) = provider.extras.get(id.0)
                            {
                                if extra_winners[*index].is_none_or(|(old, _)| rank >= old) {
                                    extra_winners[*index] = Some((rank, value));
                                }
                            }
                        }
                        Declaration::BoxShadow(value) => set(BOX_SHADOW, Value::BoxShadow(value)),
                        Declaration::IconShadow(value) => {
                            set(ICON_SHADOW, Value::IconShadow(value))
                        }
                        Declaration::TextShadow(value) => {
                            set(TEXT_SHADOW, Value::TextShadow(value))
                        }
                        Declaration::Padding(padding) => {
                            for (side, value) in padding.into_iter().enumerate() {
                                set(PADDING_FIRST + side, Value::Length(value));
                            }
                        }
                        Declaration::PaddingSide(side, value) => {
                            set(PADDING_FIRST + side.index(), Value::Length(value))
                        }
                        Declaration::Margin(margin) => {
                            for (side, value) in margin.into_iter().enumerate() {
                                set(MARGIN_FIRST + side, Value::Length(value));
                            }
                        }
                        Declaration::MarginSide(side, value) => {
                            set(MARGIN_FIRST + side.index(), Value::Length(value))
                        }
                        Declaration::BorderRadius(radii) => {
                            for (corner, value) in radii.corners().into_iter().enumerate() {
                                set(RADIUS_FIRST + corner, Value::Radius(value));
                            }
                        }
                        Declaration::CornerRadius(corner, value) => {
                            set(RADIUS_FIRST + corner.index(), Value::Radius(value))
                        }
                        Declaration::Color(value) => set(COLOR, Value::Color(value)),
                        Declaration::CaretColor { secondary, value } => set(
                            if secondary {
                                SECONDARY_CARET_COLOR
                            } else {
                                CARET_COLOR
                            },
                            Value::Color(value),
                        ),
                        Declaration::Background(value) => set(BACKGROUND, Value::Color(value)),
                        Declaration::BackgroundImage(_) => set(BACKGROUND_IMAGE, Value::Image),
                        Declaration::BorderImage(value) => {
                            for (index, value) in [
                                (BORDER_IMAGE_SOURCE, Value::BorderImageSource),
                                (BORDER_IMAGE_SLICE, Value::BorderImageSlice(value.slices)),
                                (BORDER_IMAGE_WIDTH, Value::BorderImageWidth(value.widths)),
                                (BORDER_IMAGE_REPEAT, Value::BorderImageRepeat(value.repeat)),
                            ] {
                                set(index, value);
                            }
                        }
                        Declaration::BorderImageSlice(value) => {
                            set(BORDER_IMAGE_SLICE, Value::BorderImageSlice(value))
                        }
                        Declaration::BorderImageSource(_) => {
                            set(BORDER_IMAGE_SOURCE, Value::BorderImageSource)
                        }
                        Declaration::BorderImageWidth(value) => {
                            set(BORDER_IMAGE_WIDTH, Value::BorderImageWidth(value))
                        }
                        Declaration::BorderImageRepeat(value) => {
                            set(BORDER_IMAGE_REPEAT, Value::BorderImageRepeat(value))
                        }
                        Declaration::Border(colors) => {
                            for (side, color) in Side::ALL.into_iter().zip(colors) {
                                set(side.border_color_index(), Value::Color(color));
                            }
                        }
                        Declaration::BorderSide(side, color) => {
                            set(side.border_color_index(), Value::Color(color))
                        }
                        Declaration::BorderWidth(values) => {
                            for (side, value) in Side::ALL.into_iter().zip(values) {
                                set(side.border_width_index(), Value::BorderWidth(value));
                            }
                        }
                        Declaration::BorderWidthSide(side, value) => {
                            set(side.border_width_index(), Value::BorderWidth(value))
                        }
                        Declaration::Outline {
                            color,
                            width,
                            style,
                        } => {
                            for (index, value) in [
                                (OUTLINE_COLOR, Value::OutlineColor(color)),
                                (OUTLINE_WIDTH, Value::BorderWidth(width)),
                                (OUTLINE_STYLE, Value::BorderStyle(style)),
                            ] {
                                set(index, value);
                            }
                        }
                        Declaration::OutlineColor(value) => {
                            set(OUTLINE_COLOR, Value::OutlineColor(value))
                        }
                        Declaration::OutlineWidth(value) => {
                            set(OUTLINE_WIDTH, Value::BorderWidth(value))
                        }
                        Declaration::OutlineOffset(value) => {
                            set(OUTLINE_OFFSET, Value::BorderWidth(value))
                        }
                        Declaration::OutlineStyle(value) => {
                            set(OUTLINE_STYLE, Value::BorderStyle(value))
                        }
                        Declaration::OutlineRadii(values) => {
                            for (corner, value) in values.into_iter().enumerate() {
                                set(OUTLINE_RADIUS_FIRST + corner, Value::OutlineRadius(value));
                            }
                        }
                        Declaration::OutlineCornerRadius(corner, value) => set(
                            OUTLINE_RADIUS_FIRST + corner.index(),
                            Value::OutlineRadius(value),
                        ),
                        Declaration::BorderStyle(values) => {
                            for (index, value) in values.into_iter().enumerate() {
                                set(BORDER_STYLE_FIRST + index, Value::BorderStyle(value));
                            }
                        }
                        Declaration::BorderStyleSide(side, value) => {
                            set(BORDER_STYLE_FIRST + side.index(), Value::BorderStyle(value))
                        }
                        Declaration::MinWidth(value) => set(MIN_WIDTH, Value::Length(value)),
                        Declaration::MinHeight(value) => set(MIN_HEIGHT, Value::Length(value)),
                        Declaration::FontSize(value) => set(FONT_SIZE, Value::FontSize(value)),
                        Declaration::Opacity(value) => set(OPACITY, Value::Opacity(value)),
                        Declaration::Dpi(value) => set(DPI, Value::Dpi(value)),
                        Declaration::IconEffect(value) => {
                            set(ICON_EFFECT, Value::IconEffect(value))
                        }
                        Declaration::IconTransform(id) => {
                            set(ICON_TRANSFORM, Value::IconTransform(id))
                        }
                        Declaration::IconSource(id) => set(ICON_SOURCE, Value::IconSource(id)),
                        Declaration::Font(_) => {}
                    }
                }
            }
        }
        if let Some(override_) = overrides.and_then(|overrides| overrides[depth - 1]) {
            if override_.provider >= providers.len() {
                return Err(CssError::InvalidContext);
            }
            let rank = override_.rank();
            if let Some(size) = override_.font_size {
                if !size.is_finite() || size < 0.0 {
                    return Err(CssError::InvalidContext);
                }
                set_winner(
                    &mut winners[FONT_SIZE],
                    Winner {
                        rank,
                        value: Value::FontSize(CssFontSize::Pixels(size)),
                    },
                );
            }
            for (property, color) in [(COLOR, override_.color), (BACKGROUND, override_.background)]
            {
                if let Some(color) = color {
                    set_winner(
                        &mut winners[property],
                        Winner {
                            rank,
                            value: Value::Color(PaintColor::Fixed(color)),
                        },
                    );
                }
            }
        }
        let color = winner_color(
            &color_scope,
            winners[COLOR],
            inherited_color,
            inherited_color,
            black,
        );
        let color = if depth == path.len() {
            final_color.unwrap_or(color)
        } else {
            color
        };
        let initial_dpi = style_inputs
            .and_then(|inputs| inputs.get(depth - 1))
            .and_then(|inputs| inputs.font.dpi)
            .unwrap_or(crate::style_values::STYLE_FONT_DEFAULT_DPI);
        let dpi = match winners[DPI].map(|winner| winner.value) {
            Some(Value::Dpi(CssDpiValue::Number(value))) => value,
            Some(Value::Dpi(CssDpiValue::Initial)) => initial_dpi,
            _ if depth == 1 => initial_dpi,
            _ => inherited_dpi,
        };
        let default_font_size = style_inputs
            .and_then(|inputs| inputs.get(depth - 1))
            .cloned()
            .unwrap_or_default()
            .font
            .pixels(dpi)?;
        let parent_size = if depth == 1 {
            default_font_size
        } else {
            inherited_size
        };
        let font_size = match winners[FONT_SIZE].map(|winner| winner.value) {
            Some(Value::FontSize(value)) => value.resolve(dpi, parent_size, default_font_size)?,
            _ if depth == 1 => style_inputs
                .and_then(|defaults| defaults.get(depth - 1))
                .cloned()
                .unwrap_or_default()
                .font
                .pixels(dpi)?,
            _ => inherited_size,
        };
        let legacy_size = style_inputs
            .and_then(|defaults| defaults.get(depth - 1))
            .and_then(|defaults| defaults.font.legacy_size);
        let modifier_size = overrides
            .and_then(|overrides| overrides.get(depth - 1))
            .and_then(Option::as_ref)
            .and_then(|override_| override_.font_size);
        let font_size = if modifier_size.is_none() {
            match legacy_size {
                Some(size) => size.pixels(dpi)?,
                None => font_size,
            }
        } else {
            font_size
        };
        let mut border_styles = [CssBorderStyle::None; BOX_SIDES];
        let mut border_widths = [0.0; BOX_SIDES];
        let inherited_widths = result.border_widths.sides();
        for side in Side::ALL {
            let index = side.index();
            border_styles[index] =
                match winners[BORDER_STYLE_FIRST + index].map(|winner| winner.value) {
                    Some(Value::BorderStyle(CssBorderStyleValue::Style(style))) => style,
                    Some(Value::BorderStyle(CssBorderStyleValue::Inherit)) => {
                        result.border_styles.sides()[index]
                    }
                    _ => CssBorderStyle::None,
                };
            if !border_styles[index].suppresses_width() {
                border_widths[index] = if let Some(width) = style_inputs
                    .and_then(|inputs| inputs.get(depth - 1))
                    .and_then(|inputs| inputs.legacy_border_width)
                {
                    f64::from(width)
                } else {
                    match winners[side.border_width_index()].map(|winner| winner.value) {
                        Some(Value::BorderWidth(CssBorderWidthValue::Length(length))) => {
                            length.resolve(font_size, default_font_size, dpi)?
                        }
                        Some(Value::BorderWidth(CssBorderWidthValue::Inherit)) => {
                            inherited_widths[index]
                        }
                        _ => 0.0,
                    }
                };
            }
        }
        let border_widths = CssBorderWidths::from_sides(border_widths);
        let outline_style = match winners[OUTLINE_STYLE].map(|winner| winner.value) {
            Some(Value::BorderStyle(CssBorderStyleValue::Style(value))) => value,
            Some(Value::BorderStyle(CssBorderStyleValue::Inherit)) => result.outline.style,
            _ => CssBorderStyle::None,
        };
        let outline_width = if outline_style.suppresses_width() {
            0.0
        } else {
            match winners[OUTLINE_WIDTH].map(|winner| winner.value) {
                Some(Value::BorderWidth(CssBorderWidthValue::Length(value))) => {
                    value.resolve(font_size, default_font_size, dpi)?
                }
                Some(Value::BorderWidth(CssBorderWidthValue::Inherit)) => result.outline.width,
                _ => 0.0,
            }
        };
        let outline_offset = match winners[OUTLINE_OFFSET].map(|winner| winner.value) {
            Some(Value::BorderWidth(CssBorderWidthValue::Length(value))) => {
                value.resolve_signed(font_size, default_font_size, dpi)?
            }
            Some(Value::BorderWidth(CssBorderWidthValue::Inherit)) => result.outline.offset,
            _ => 0.0,
        };
        let outline_color = match winners[OUTLINE_COLOR].map(|winner| winner.value) {
            Some(Value::OutlineColor(CssOutlineColorValue::Color(value))) => {
                color_scope.paint(value, color).unwrap_or(color)
            }
            Some(Value::OutlineColor(CssOutlineColorValue::Inherit)) => result.outline.color,
            _ => color,
        };
        let outline_corner = |corner: Corner| match winners[OUTLINE_RADIUS_FIRST + corner.index()]
            .map(|winner| winner.value)
        {
            Some(Value::OutlineRadius(CssOutlineRadiusValue::Radius(value))) => {
                value.compute(CssLengthContext {
                    font_size,
                    default_size: default_font_size,
                    dpi,
                })
            }
            Some(Value::OutlineRadius(CssOutlineRadiusValue::Inherit)) => {
                result.outline.radii.corners()[corner.index()]
            }
            _ => CssCornerRadius::ZERO,
        };
        let outline = CssOutline {
            width: outline_width,
            offset: outline_offset,
            style: outline_style,
            color: outline_color,
            radii: CssBorderRadii {
                top_left: outline_corner(Corner::TopLeft),
                top_right: outline_corner(Corner::TopRight),
                bottom_right: outline_corner(Corner::BottomRight),
                bottom_left: outline_corner(Corner::BottomLeft),
            },
        };
        let resolve_shadow_winner = |winner: Winner, inherited| {
            let id = match winner.value {
                Value::BoxShadow(id) | Value::IconShadow(id) | Value::TextShadow(id) => id,
                _ => return Err(CssError::InvalidContext),
            };
            let value = &providers[winner.rank.provider].shadow_values[id.0];
            resolve_shadows(
                value,
                inherited,
                color,
                font_size,
                default_font_size,
                dpi,
                &color_scope,
            )
        };
        let box_shadows = match winners[BOX_SHADOW] {
            Some(winner) => resolve_shadow_winner(winner, inherited_shadows)?,
            None => CssBoxShadows::default(),
        };
        let icon_shadows = match winners[ICON_SHADOW] {
            Some(winner) => {
                let shadows = resolve_shadow_winner(winner, result.icon_shadows.0)?;
                CssIconShadows::new(shadows.shadows())?
            }
            None => result.icon_shadows,
        };
        let text_shadows = match winners[TEXT_SHADOW] {
            Some(winner) => {
                let shadows = resolve_shadow_winner(winner, result.text_shadows.0)?;
                CssIconShadows::new(shadows.shadows())?
            }
            None => result.text_shadows,
        };
        let initial_border_image = CssBorderImageValues::default();
        let mut border_image = initial_border_image;
        match winners[BORDER_IMAGE_SLICE].map(|winner| winner.value) {
            Some(Value::BorderImageSlice(CssBorderImageValue::Value(slices))) => {
                border_image.slices = slices.sides;
                border_image.fill = slices.fill;
            }
            Some(Value::BorderImageSlice(CssBorderImageValue::Inherit)) => {
                border_image.slices = result.border_image.slices;
                border_image.fill = result.border_image.fill;
            }
            _ => {}
        }
        border_image.widths = match winners[BORDER_IMAGE_WIDTH].map(|winner| winner.value) {
            Some(Value::BorderImageWidth(CssBorderImageValue::Value(widths))) => {
                let mut resolved = initial_border_image.widths;
                for (target, value) in resolved.iter_mut().zip(widths) {
                    *target = match value {
                        CssBorderImageWidthValue::Multiplier(value) => {
                            CssBorderImageWidth::Multiplier(value)
                        }
                        CssBorderImageWidthValue::Percent(value) => {
                            CssBorderImageWidth::Percent(value)
                        }
                        CssBorderImageWidthValue::Length(length) => CssBorderImageWidth::Pixels(
                            length.resolve(font_size, default_font_size, dpi)?,
                        ),
                    };
                }
                resolved
            }
            Some(Value::BorderImageWidth(CssBorderImageValue::Inherit)) => {
                result.border_image.widths
            }
            _ => initial_border_image.widths,
        };
        border_image.repeat = match winners[BORDER_IMAGE_REPEAT].map(|winner| winner.value) {
            Some(Value::BorderImageRepeat(CssBorderImageValue::Value(repeat))) => repeat,
            Some(Value::BorderImageRepeat(CssBorderImageValue::Inherit)) => {
                result.border_image.repeat
            }
            _ => initial_border_image.repeat,
        };
        extras = css_cascade_extras(&extra_winners, &extras, &initial_extras);
        let lengths = CssLengthContext {
            font_size,
            default_size: default_font_size,
            dpi,
        };
        let palette = crate::css_image::css_palette(
            css_extra_text(&extras, "-gtk-icon-palette"),
            color,
            &color_scope,
        );
        let image_input = |rank: Rank| CssImageCompute {
            sheet: providers[rank.provider],
            color,
            scope: &color_scope,
            lengths,
            palette: &palette,
        };
        let layer_images = match winners[BACKGROUND_IMAGE] {
            Some(winner) => match winning_declaration(winner, providers) {
                Declaration::BackgroundImage(id) => {
                    match providers[winner.rank.provider].background_images.get(id.0) {
                        Some(CssBackgroundImageValue::Layers(layers)) => {
                            let input = image_input(winner.rank);
                            layers
                                .iter()
                                .map(|layer| {
                                    layer
                                        .as_ref()
                                        .map(|image| image.compute(&input))
                                        .transpose()
                                })
                                .collect::<Result<Vec<_>, _>>()?
                        }
                        Some(CssBackgroundImageValue::Inherit) => inherited_layer_images.clone(),
                        Some(CssBackgroundImageValue::Initial) => vec![None],
                        None => return Err(CssError::InvalidContext),
                    }
                }
                _ => return Err(CssError::InvalidContext),
            },
            None => vec![None],
        };
        let (background_image, background_clip) = crate::css_image::css_background_layers(
            layer_images.clone(),
            &CssBackgroundTexts {
                position: css_extra_text(&extras, "background-position"),
                size: css_extra_text(&extras, "background-size"),
                repeat: css_extra_text(&extras, "background-repeat"),
                origin: css_extra_text(&extras, "background-origin"),
                clip: css_extra_text(&extras, "background-clip"),
                blend: css_extra_text(&extras, "background-blend-mode"),
            },
            lengths,
        )?;
        inherited_layer_images = layer_images;
        let text = |name| css_extra_text(&extras, name);
        let (transitions, animations) =
            crate::css_animation::css_animation_lists(&crate::css_animation::CssAnimationTexts {
                transition_property: text("transition-property"),
                transition_duration: text("transition-duration"),
                transition_timing: text("transition-timing-function"),
                transition_delay: text("transition-delay"),
                animation_name: text("animation-name"),
                animation_duration: text("animation-duration"),
                animation_timing: text("animation-timing-function"),
                animation_iterations: text("animation-iteration-count"),
                animation_direction: text("animation-direction"),
                animation_play_state: text("animation-play-state"),
                animation_delay: text("animation-delay"),
                animation_fill: text("animation-fill-mode"),
            });
        let letter_spacing = match css_extra_index("letter-spacing")
            .and_then(|index| extra_winners[index])
            .map(|(_, value)| value)
        {
            Some(CssExtraSpecified::Value(text)) => {
                parse_css_numeric(text, 0, CssNumberFlags::LENGTH)
                    .and_then(|calc| calc.length_percent(font_size, default_font_size, dpi))
                    .map_or(0.0, |length| length.pixels)
            }
            Some(CssExtraSpecified::Initial) => 0.0,
            _ => result.letter_spacing,
        };
        let border_image_source = match winners[BORDER_IMAGE_SOURCE] {
            Some(winner) => {
                let value = match winning_declaration(winner, providers) {
                    Declaration::BorderImageSource(value) => value,
                    Declaration::BorderImage(value) => &value.source,
                    _ => return Err(CssError::InvalidContext),
                };
                match value {
                    CssBorderImageValue::Value(image) => image
                        .map(|image| image.resolve(&image_input(winner.rank)))
                        .transpose()?,
                    CssBorderImageValue::Inherit => result.border_image_source.clone(),
                    CssBorderImageValue::Initial => None,
                }
            }
            None => None,
        };
        let background = winner_color(
            &color_scope,
            winners[BACKGROUND],
            color,
            transparent,
            transparent,
        );
        let builtin_icon = Some(CssIconSource::Builtin {
            foreground: color,
            background,
        });
        let icon_source = match winners[ICON_SOURCE] {
            Some(Winner {
                rank,
                value: Value::IconSource(id),
            }) => {
                let sheet = providers[rank.provider];
                match &sheet.icon_sources[id.0] {
                    CssIconSourceValue::Builtin => builtin_icon,
                    CssIconSourceValue::None => None,
                    CssIconSourceValue::Image(_) => {
                        Some(CssIconSource::Image(CssIconImageReference {
                            owner: sheet.image_owner,
                            index: id.0,
                            color,
                        }))
                    }
                    CssIconSourceValue::Inherit if depth > 1 => result.icon_source,
                    CssIconSourceValue::Inherit => builtin_icon,
                }
            }
            _ => builtin_icon,
        };
        let icon_transform = match winners[ICON_TRANSFORM] {
            Some(Winner {
                rank,
                value: Value::IconTransform(id),
            }) => match &providers[rank.provider].icon_transforms[id.0] {
                CssIconTransformValue::Inherit => result.icon_transform.clone(),
                CssIconTransformValue::Operations(operations) => {
                    CssIconTransform::resolve(operations, font_size, default_font_size, dpi)?
                }
            },
            _ => CssIconTransform::default(),
        };
        result = CssComputedStyle {
            minimum_width: winner_length(winners[MIN_WIDTH], font_size, default_font_size, dpi)?,
            minimum_height: winner_length(winners[MIN_HEIGHT], font_size, default_font_size, dpi)?,
            color,
            caret_color: winner_color(
                &color_scope,
                winners[CARET_COLOR],
                color,
                inherited_caret_colors.map_or(color, |colors| colors[0]),
                color,
            ),
            secondary_caret_color: winner_color(
                &color_scope,
                winners[SECONDARY_CARET_COLOR],
                color,
                inherited_caret_colors.map_or(color, |colors| colors[1]),
                color,
            ),
            background,
            background_image,
            background_clip,
            box_shadows,
            border: winner_color(&color_scope, winners[BORDER], color, color, color),
            border_right: winner_color(
                &color_scope,
                winners[BORDER_RIGHT_COLOR],
                color,
                color,
                color,
            ),
            border_bottom: winner_color(
                &color_scope,
                winners[BORDER_BOTTOM_COLOR],
                color,
                color,
                color,
            ),
            border_left: winner_color(
                &color_scope,
                winners[BORDER_LEFT_COLOR],
                color,
                color,
                color,
            ),
            border_width: border_widths.top.round() as u32,
            border_widths,
            border_styles: CssBorderStyles::from_sides(border_styles),
            border_image,
            border_image_source,
            outline,
            border_radii: CssBorderRadii {
                top_left: winner_radius(winners[RADIUS_FIRST + Corner::TopLeft.index()], lengths),
                top_right: winner_radius(winners[RADIUS_FIRST + Corner::TopRight.index()], lengths),
                bottom_right: winner_radius(
                    winners[RADIUS_FIRST + Corner::BottomRight.index()],
                    lengths,
                ),
                bottom_left: winner_radius(
                    winners[RADIUS_FIRST + Corner::BottomLeft.index()],
                    lengths,
                ),
            },
            padding: WidgetPaintPadding {
                top: winner_length(winners[PADDING_FIRST], font_size, default_font_size, dpi)?,
                right: winner_length(
                    winners[PADDING_FIRST + 1],
                    font_size,
                    default_font_size,
                    dpi,
                )?,
                bottom: winner_length(
                    winners[PADDING_FIRST + 2],
                    font_size,
                    default_font_size,
                    dpi,
                )?,
                left: winner_length(
                    winners[PADDING_FIRST + 3],
                    font_size,
                    default_font_size,
                    dpi,
                )?,
            },
            margin: CssInsets {
                top: winner_margin(winners[MARGIN_FIRST], lengths)?,
                right: winner_margin(winners[MARGIN_FIRST + 1], lengths)?,
                bottom: winner_margin(winners[MARGIN_FIRST + 2], lengths)?,
                left: winner_margin(winners[MARGIN_FIRST + 3], lengths)?,
            },
            font_size,
            dpi,
            opacity: match winners[OPACITY].map(|winner| winner.value) {
                Some(Value::Opacity(None)) => inherited_opacity,
                Some(Value::Opacity(Some(value))) => value,
                _ => 1.0,
            },
            icon_effect: match winners[ICON_EFFECT].map(|winner| winner.value) {
                Some(Value::IconEffect(Some(effect))) => effect,
                _ => inherited_icon_effect,
            },
            icon_transform,
            icon_source,
            icon_shadows,
            text_shadows,
            text_decoration: css_text_decoration(&extras, color, &color_scope),
            letter_spacing,
            font_features: css_font_features(&extras),
            transitions,
            animations,
        };
        inherited_color = color;
        inherited_size = font_size;
        inherited_dpi = result.dpi;
        inherited_opacity = result.opacity;
        inherited_icon_effect = result.icon_effect;
        inherited_shadows = result.box_shadows;
        inherited_caret_colors = Some([result.caret_color, result.secondary_caret_color]);
    }
    Ok(CssCascade {
        depth: path.len(),
        result,
        color: inherited_color,
        size: inherited_size,
        extras,
        layer_images: inherited_layer_images,
    })
}

fn resolve_shadows(
    value: &CssShadowValue,
    inherited: CssBoxShadows,
    color: ProfiledColor,
    font_size: f64,
    default_size: f64,
    dpi: f64,
    scope: &CssColorScope<'_>,
) -> Result<CssBoxShadows, CssError> {
    let transparent = ProfiledColor::from_pixel(RgbaPixel::TRANSPARENT, RgbProfile::Srgb);
    match value {
        CssShadowValue::Inherit => Ok(inherited),
        CssShadowValue::Resolved(value) => Ok(*value),
        CssShadowValue::Parsed(values) => {
            let mut resolved = CssBoxShadows::default();
            for (index, value) in values.iter().enumerate() {
                if index >= MAX_CSS_BOX_SHADOWS {
                    return Err(CssError::InvalidContext);
                }
                let [horizontal, vertical, blur, spread] = value.geometry;
                let length = |value: ShadowLength| {
                    value
                        .resolve_signed(font_size, default_size, dpi)
                        .map_err(|_| CssError::InvalidShadowGeometry)
                };
                let shadow = CssBoxShadow {
                    horizontal_offset: length(horizontal)?,
                    vertical_offset: length(vertical)?,
                    blur_radius: length(blur)?,
                    spread: length(spread)?,
                    color: scope.paint(value.color, color).unwrap_or(transparent),
                    inset: value.inset,
                };
                shadow.validate()?;
                resolved.values[index] = shadow;
                resolved.count += 1;
            }
            Ok(resolved)
        }
    }
}

const COLOR: usize = 0;
const BACKGROUND: usize = 1;
const BORDER: usize = 2;
const BORDER_WIDTH: usize = 3;
const FONT_SIZE: usize = 4;
const BACKGROUND_IMAGE: usize = 5;
const PADDING_FIRST: usize = 6;
const MARGIN_FIRST: usize = PADDING_FIRST + BOX_SIDES;
const MIN_WIDTH: usize = MARGIN_FIRST + BOX_SIDES;
const MIN_HEIGHT: usize = MIN_WIDTH + 1;
const RADIUS_FIRST: usize = MIN_HEIGHT + 1;
const ICON_EFFECT: usize = RADIUS_FIRST + CORNER_COUNT;
const CARET_COLOR: usize = ICON_EFFECT + 1;
const SECONDARY_CARET_COLOR: usize = CARET_COLOR + 1;
const BOX_SHADOW: usize = SECONDARY_CARET_COLOR + 1;
const OPACITY: usize = BOX_SHADOW + 1;
const DPI: usize = OPACITY + 1;
const BORDER_RIGHT_COLOR: usize = DPI + 1;
const BORDER_BOTTOM_COLOR: usize = BORDER_RIGHT_COLOR + 1;
const BORDER_LEFT_COLOR: usize = BORDER_BOTTOM_COLOR + 1;
const BORDER_RIGHT_WIDTH: usize = BORDER_LEFT_COLOR + 1;
const BORDER_BOTTOM_WIDTH: usize = BORDER_RIGHT_WIDTH + 1;
const BORDER_LEFT_WIDTH: usize = BORDER_BOTTOM_WIDTH + 1;
const BORDER_STYLE_FIRST: usize = BORDER_LEFT_WIDTH + 1;
const OUTLINE_COLOR: usize = BORDER_STYLE_FIRST + BOX_SIDES;
const OUTLINE_WIDTH: usize = OUTLINE_COLOR + 1;
const OUTLINE_OFFSET: usize = OUTLINE_WIDTH + 1;
const OUTLINE_STYLE: usize = OUTLINE_OFFSET + 1;
const OUTLINE_RADIUS_FIRST: usize = OUTLINE_STYLE + 1;
const BORDER_IMAGE_SLICE: usize = OUTLINE_RADIUS_FIRST + CORNER_COUNT;
const BORDER_IMAGE_WIDTH: usize = BORDER_IMAGE_SLICE + 1;
const BORDER_IMAGE_REPEAT: usize = BORDER_IMAGE_WIDTH + 1;
const BORDER_IMAGE_SOURCE: usize = BORDER_IMAGE_REPEAT + 1;
const ICON_TRANSFORM: usize = BORDER_IMAGE_SOURCE + 1;
const ICON_SOURCE: usize = ICON_TRANSFORM + 1;
const ICON_SHADOW: usize = ICON_SOURCE + 1;
const TEXT_SHADOW: usize = ICON_SHADOW + 1;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct Rank {
    priority: u32,
    provider: usize,
    specificity: Specificity,
    rule: usize,
    declaration: usize,
}

#[derive(Clone, Copy)]
enum Value {
    Color(PaintColor),
    Length(CssBorderLength),
    BorderWidth(CssBorderWidthValue),
    BorderStyle(CssBorderStyleValue),
    FontSize(CssFontSize),
    Opacity(Option<f64>),
    Dpi(CssDpiValue),
    Image,
    BorderImageSource,
    BorderImageSlice(CssBorderImageValue<CssBorderImageSlices>),
    BorderImageWidth(CssBorderImageValue<[CssBorderImageWidthValue; BOX_SIDES]>),
    BorderImageRepeat(CssBorderImageValue<[CssBorderImageRepeat; CSS_BORDER_IMAGE_AXES]>),
    Radius(CssCornerRadius),
    OutlineRadius(CssOutlineRadiusValue),
    OutlineColor(CssOutlineColorValue),
    IconEffect(Option<CssIconEffect>),
    IconTransform(CssIconTransformId),
    IconSource(CssIconSourceId),
    BoxShadow(CssShadowValueId),
    IconShadow(CssShadowValueId),
    TextShadow(CssShadowValueId),
}

#[derive(Clone, Copy)]
struct Winner {
    rank: Rank,
    value: Value,
}

// Image values stay in immutable provider declarations; a winner's rank identifies its scoped
// provider/rule/declaration, so slots hold no gradient stop arrays.
fn winning_declaration<'a>(winner: Winner, providers: &[&'a CssStylesheet]) -> &'a Declaration {
    let Rank {
        provider,
        rule,
        declaration,
        ..
    } = winner.rank;
    &providers[provider].rules[rule].declarations[declaration]
}

fn set_winner(slot: &mut Option<Winner>, candidate: Winner) {
    if slot
        .as_ref()
        .is_none_or(|winner| candidate.rank >= winner.rank)
    {
        *slot = Some(candidate);
    }
}

// Without a winner the property keeps its unset value (inherited or initial); a color expression
// that cannot resolve computes to the property's initial value, as GTK's color fallback does.
fn winner_color(
    scope: &CssColorScope<'_>,
    winner: Option<Winner>,
    current: ProfiledColor,
    unset: ProfiledColor,
    initial: ProfiledColor,
) -> ProfiledColor {
    match winner.map(|winner| winner.value) {
        Some(Value::Color(color)) => scope.paint(color, current).unwrap_or(initial),
        _ => unset,
    }
}

fn winner_radius(winner: Option<Winner>, lengths: CssLengthContext) -> CssCornerRadius {
    match winner.map(|winner| winner.value) {
        Some(Value::Radius(value)) => value.compute(lengths),
        _ => CssCornerRadius::ZERO,
    }
}

// Margins round to signed whole pixels; negative values survive into the box model.
fn winner_margin(winner: Option<Winner>, lengths: CssLengthContext) -> Result<i32, CssError> {
    match winner.map(|winner| winner.value) {
        Some(Value::Length(value)) => {
            let pixels =
                value.resolve_signed(lengths.font_size, lengths.default_size, lengths.dpi)?;
            let limit = f64::from(MAX_CSS_LENGTH);
            Ok(pixels.round().clamp(-limit, limit) as i32)
        }
        _ => Ok(0),
    }
}

// Box lengths resolve units against the node font size and DPI and round to whole pixels.
fn winner_length(
    winner: Option<Winner>,
    font_size: f64,
    default_size: f64,
    dpi: f64,
) -> Result<u32, CssError> {
    match winner.map(|winner| winner.value) {
        Some(Value::Length(value)) => {
            let pixels = value.resolve_signed(font_size, default_size, dpi)?;
            Ok(pixels.round().clamp(0.0, f64::from(MAX_CSS_LENGTH)) as u32)
        }
        _ => Ok(0),
    }
}

impl Filter {
    fn matches(&self, node: &CssNode) -> bool {
        match self {
            Self::Any => true,
            Self::Name(name) => name == &node.name,
            Self::Id(id) => node.id.as_ref() == Some(id),
            Self::Class(class) => node.classes.contains(class),
            Self::State(state) => state.matches(node.state),
            Self::Position(position) => position.matches(node.sibling_position),
            Self::Not(filter) => !filter.matches(node),
        }
    }
}

impl Part {
    fn matches(&self, node: &CssNode) -> bool {
        self.name.as_ref().is_none_or(|name| name == &node.name)
            && self.filters.iter().all(|filter| filter.matches(node))
    }
}

impl Rule {
    // The highest specificity among this rule's selectors that match the path's last node.
    fn specificity(&self, path: &[CssNode]) -> Option<Specificity> {
        let matching = self
            .selectors
            .iter()
            .filter(|selector| selector.matches(path));
        matching.map(|selector| selector.specificity).max()
    }
}

impl Selector {
    fn matches(&self, path: &[CssNode]) -> bool {
        !path.is_empty() && self.matches_from(self.parts.len() - 1, path, path.len() - 1, None)
    }

    // Matches part against path[depth], or against its sibling at the given index; each recursive
    // call consumes one selector part.
    fn matches_from(
        &self,
        part: usize,
        path: &[CssNode],
        depth: usize,
        sibling: Option<usize>,
    ) -> bool {
        let original = &path[depth];
        let node = match sibling {
            Some(index) => match original
                .siblings
                .as_ref()
                .and_then(|nodes| nodes.get(index))
            {
                Some(node) => node,
                None => return false,
            },
            None => original,
        };
        if !self.parts[part].matches(node) {
            return false;
        }
        if part == 0 {
            return true;
        }
        match self.parts[part].from_previous {
            Relation::Child => depth
                .checked_sub(1)
                .is_some_and(|depth| self.matches_from(part - 1, path, depth, None)),
            Relation::Descendant => (0..depth)
                .rev()
                .any(|depth| self.matches_from(part - 1, path, depth, None)),
            relation @ (Relation::Adjacent | Relation::Sibling) => {
                let index = sibling.or(original
                    .sibling_position
                    .map(|position| position.index as usize));
                let Some(index) = index.filter(|_| original.siblings.is_some()) else {
                    return false;
                };
                let start = if matches!(relation, Relation::Adjacent) {
                    index.saturating_sub(1)
                } else {
                    0
                };
                (start..index)
                    .rev()
                    .any(|sibling| self.matches_from(part - 1, path, depth, Some(sibling)))
            }
        }
    }
}

/// One reported provider error: GTK emits parsing-error with this section and keeps parsing.
#[derive(Clone, Debug)]
pub struct CssParseIssue {
    pub section: CssSection,
    pub error: CssError,
}

/// Opens an @import target from its URL text and the importing file URI (None for data);
/// returns the imported source with its own file URI, or a load message.
pub(crate) type CssImportLoader<'l> =
    dyn FnMut(&str, Option<&str>) -> Result<(String, String), String> + 'l;

const CSS_LIGHTER_FACTOR: f64 = 1.3;
const CSS_DARKER_FACTOR: f64 = 0.7;
const CSS_SHADE_ARGUMENTS: usize = 2;
const CSS_MIX_ARGUMENTS: usize = 3;
const CSS_OPENTYPE_TAG_LENGTH: usize = 4;
const CSS_MILLISECONDS_SUFFIX: &str = "ms";
const CSS_STEPS_ARGUMENTS: usize = 2;
const CSS_BEZIER_ARGUMENTS: usize = 4;
const CSS_BACKGROUND_SIZE_AXES: usize = 2;
/// GTK3.24 positions take one or two keyword or length-percentage values.
const CSS_BACKGROUND_POSITION_TOKENS: usize = 2;
const CSS_SHORTHAND_TOKENS: usize = 64;
const CSS_PERCENT_FULL: f64 = 100.0;

#[derive(Clone, Copy, Debug)]
pub(crate) struct CssColorRef {
    owner: crate::identity::OwnerId,
    index: usize,
}

/// GTK3 color value: literal, currentColor, @name reference or a shade/alpha/mix/win32 function
/// (lighter and darker are shade 1.3 and 0.7). Names resolve through the provider cascade.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum CssColorExpr {
    Fixed(ProfiledColor),
    Current,
    Name(String),
    Shade(Box<Self>, f64),
    Alpha(Box<Self>, f64),
    Mix(Box<Self>, Box<Self>, f64),
    Win32(String, i32),
}

#[derive(Debug)]
pub(crate) struct CssColorTable {
    owner: crate::identity::OwnerId,
    exprs: RefCell<Vec<CssColorExpr>>,
}

impl CssColorTable {
    fn intern(&self, expr: CssColorExpr) -> PaintColor {
        match expr {
            CssColorExpr::Fixed(color) => PaintColor::Fixed(color),
            CssColorExpr::Current => PaintColor::Current,
            expr => {
                let mut exprs = self.exprs.borrow_mut();
                exprs.push(expr);
                PaintColor::Expr(CssColorRef {
                    owner: self.owner,
                    index: exprs.len() - 1,
                })
            }
        }
    }
}

/// Named-color lookup order of one provider cascade: higher priority first, later admission
/// first among equal priorities and the last @define-color of a name within one sheet.
pub(crate) struct CssColorScope<'a> {
    sheets: Vec<&'a CssStylesheet>,
}

impl<'a> CssColorScope<'a> {
    pub(crate) fn new(providers: &[&'a CssStylesheet]) -> Self {
        let mut sheets: Vec<_> = providers.iter().copied().enumerate().collect();
        sheets.sort_by(|(left_index, left), (right_index, right)| {
            (right.priority, right_index).cmp(&(left.priority, left_index))
        });
        Self {
            sheets: sheets.into_iter().map(|(_, sheet)| sheet).collect(),
        }
    }

    pub(crate) fn lookup(&self, name: &str) -> Option<&'a CssColorExpr> {
        self.lookup_with_priority(name).map(|(_, expr)| expr)
    }

    pub(crate) fn lookup_with_priority(&self, name: &str) -> Option<(u32, &'a CssColorExpr)> {
        self.sheets
            .iter()
            .find_map(|sheet| Some((sheet.priority, sheet.defined_color(name)?)))
    }

    /// Missing names and reference cycles yield None, as GTK's failed color resolution.
    pub(crate) fn paint(&self, color: PaintColor, current: ProfiledColor) -> Option<ProfiledColor> {
        match color {
            PaintColor::Fixed(color) => Some(color),
            PaintColor::Current => Some(current),
            PaintColor::Expr(reference) => {
                let sheet = self
                    .sheets
                    .iter()
                    .find(|sheet| sheet.image_owner == reference.owner)?;
                let expr = sheet.color_exprs.get(reference.index)?;
                self.evaluate(expr, current, &mut Vec::new())
            }
        }
    }

    pub(crate) fn evaluate(
        &self,
        expr: &CssColorExpr,
        current: ProfiledColor,
        names: &mut Vec<String>,
    ) -> Option<ProfiledColor> {
        let rgba = |color: ProfiledColor| {
            let color = color.convert(RgbProfile::Srgb).color;
            let [red, green, blue] = color.channels();
            crate::color::GdkRgba::new(red, green, blue, color.alpha())
        };
        let profiled = |color: crate::color::GdkRgba| color.to_profiled(RgbProfile::Srgb).ok();
        match expr {
            CssColorExpr::Fixed(color) => Some(*color),
            CssColorExpr::Current => Some(current),
            CssColorExpr::Name(name) => {
                if names.iter().any(|known| known == name) {
                    return None;
                }
                names.push(name.clone());
                let result = self.evaluate(self.lookup(name)?, current, names);
                names.pop();
                result
            }
            CssColorExpr::Shade(inner, factor) => {
                let color = rgba(self.evaluate(inner, current, names)?);
                profiled(crate::style_values::shade(color, *factor))
            }
            CssColorExpr::Alpha(inner, factor) => {
                let mut color = rgba(self.evaluate(inner, current, names)?);
                color.alpha = (color.alpha * factor).clamp(0.0, 1.0);
                profiled(color)
            }
            CssColorExpr::Mix(first, second, factor) => {
                let first = rgba(self.evaluate(first, current, names)?);
                let second = rgba(self.evaluate(second, current, names)?);
                let mix = |from: f64, to: f64| (from + (to - from) * factor).clamp(0.0, 1.0);
                profiled(crate::color::GdkRgba::new(
                    mix(first.red, second.red),
                    mix(first.green, second.green),
                    mix(first.blue, second.blue),
                    mix(first.alpha, second.alpha),
                ))
            }
            CssColorExpr::Win32(class, id) => {
                profiled(crate::style_values::win32_theme_color(class, *id).ok()?)
            }
        }
    }
}

/// Parsed @keyframes block: each keyframe keeps its offsets (0 to 1) and declarations.
#[derive(Clone, Debug)]
struct CssKeyframes {
    name: String,
    frames: Vec<(Vec<f64>, Vec<Declaration>)>,
}

/// Parsed @binding-set block: GTK binding statements in source order with their sections.
#[derive(Clone, Debug)]
pub struct CssBindingSetDefinition {
    pub name: String,
    pub statements: Vec<(String, CssSection)>,
}

#[derive(Clone, Debug, PartialEq)]
enum CssExtraSpecified {
    Inherit,
    Initial,
    Unset,
    Value(Arc<str>),
}

#[derive(Clone, Debug, PartialEq)]
enum CssExtraName {
    Known(usize),
    Style(Arc<str>),
}

#[derive(Clone, Debug, PartialEq)]
struct CssExtraValue {
    name: CssExtraName,
    value: CssExtraSpecified,
}

#[derive(Clone, Copy, Debug)]
struct CssExtraId(usize);

#[derive(Clone, Copy, Debug)]
enum CssExtraGrammar {
    Keyword(&'static [&'static str]),
    KeywordList(&'static [&'static str]),
    KeywordSet(&'static [&'static str]),
    BackgroundSize,
    BackgroundPosition,
    BackgroundRepeat,
    Length,
    Color,
    Times,
    Timings,
    Names { all: bool },
    Iterations,
    Features { numeric: bool },
    IconTheme,
    Palette,
    Engine,
}

/// GTK3.24 style property registered outside CssComputedStyle; get_property refuses these
/// (GTK registers them without a GValue type), while get_extra_style exposes their text.
struct CssExtraProperty {
    name: &'static str,
    inherited: bool,
    initial: &'static str,
    grammar: CssExtraGrammar,
}

const CSS_BOX_KEYWORDS: &[&str] = &["border-box", "padding-box", "content-box"];
const CSS_BLEND_MODES: &[&str] = &[
    "normal",
    "multiply",
    "screen",
    "overlay",
    "darken",
    "lighten",
    "color-dodge",
    "color-burn",
    "hard-light",
    "soft-light",
    "difference",
    "exclusion",
    "color",
    "hue",
    "saturation",
    "luminosity",
];
const CSS_DECORATION_LINES: &[&str] = &["none", "underline", "line-through"];
const CSS_DECORATION_STYLES: &[&str] = &["solid", "double", "wavy"];
const CSS_DIRECTIONS: &[&str] = &["normal", "reverse", "alternate", "alternate-reverse"];
const CSS_PLAY_STATES: &[&str] = &["running", "paused"];
const CSS_FILL_MODES: &[&str] = &["none", "forwards", "backwards", "both"];
const CSS_TIMING_KEYWORDS: &[&str] = &[
    "ease",
    "linear",
    "ease-in",
    "ease-out",
    "ease-in-out",
    "step-start",
    "step-end",
];
const CSS_BORDER_STYLE_KEYWORDS: &[&str] = &[
    "none", "hidden", "solid", "inset", "outset", "dotted", "dashed", "double", "groove", "ridge",
];
const CSS_FONT_STYLES: &[&str] = &["normal", "italic", "oblique"];
const CSS_FONT_VARIANTS: &[&str] = &["normal", "small-caps"];
const CSS_FONT_WEIGHTS: &[&str] = &[
    "normal", "bold", "bolder", "lighter", "100", "200", "300", "400", "500", "600", "700", "800",
    "900",
];
const CSS_FONT_STRETCHES: &[&str] = &[
    "normal",
    "ultra-condensed",
    "extra-condensed",
    "condensed",
    "semi-condensed",
    "semi-expanded",
    "expanded",
    "extra-expanded",
    "ultra-expanded",
];

const CSS_EXTRA_PROPERTIES: &[CssExtraProperty] = &[
    extra(
        "background-clip",
        false,
        "border-box",
        CssExtraGrammar::KeywordList(CSS_BOX_KEYWORDS),
    ),
    extra(
        "background-origin",
        false,
        "padding-box",
        CssExtraGrammar::KeywordList(CSS_BOX_KEYWORDS),
    ),
    extra(
        "background-size",
        false,
        "auto",
        CssExtraGrammar::BackgroundSize,
    ),
    extra(
        "background-position",
        false,
        "left top",
        CssExtraGrammar::BackgroundPosition,
    ),
    extra(
        "background-repeat",
        false,
        "repeat",
        CssExtraGrammar::BackgroundRepeat,
    ),
    extra(
        "background-blend-mode",
        false,
        "normal",
        CssExtraGrammar::KeywordList(CSS_BLEND_MODES),
    ),
    extra("letter-spacing", true, "0", CssExtraGrammar::Length),
    extra(
        "text-decoration-line",
        false,
        "none",
        CssExtraGrammar::Keyword(CSS_DECORATION_LINES),
    ),
    extra(
        "text-decoration-color",
        false,
        "currentColor",
        CssExtraGrammar::Color,
    ),
    extra(
        "text-decoration-style",
        false,
        "solid",
        CssExtraGrammar::Keyword(CSS_DECORATION_STYLES),
    ),
    extra(
        "font-kerning",
        true,
        "auto",
        CssExtraGrammar::Keyword(&["auto", "normal", "none"]),
    ),
    extra(
        "font-variant-ligatures",
        true,
        "normal",
        CssExtraGrammar::KeywordSet(&[
            "normal",
            "none",
            "common-ligatures",
            "no-common-ligatures",
            "discretionary-ligatures",
            "no-discretionary-ligatures",
            "historical-ligatures",
            "no-historical-ligatures",
            "contextual",
            "no-contextual",
        ]),
    ),
    extra(
        "font-variant-position",
        true,
        "normal",
        CssExtraGrammar::Keyword(&["normal", "sub", "super"]),
    ),
    extra(
        "font-variant-caps",
        true,
        "normal",
        CssExtraGrammar::Keyword(&[
            "normal",
            "small-caps",
            "all-small-caps",
            "petite-caps",
            "all-petite-caps",
            "unicase",
            "titling-caps",
        ]),
    ),
    extra(
        "font-variant-numeric",
        true,
        "normal",
        CssExtraGrammar::KeywordSet(&[
            "normal",
            "lining-nums",
            "oldstyle-nums",
            "proportional-nums",
            "tabular-nums",
            "diagonal-fractions",
            "stacked-fractions",
            "ordinal",
            "slashed-zero",
        ]),
    ),
    extra(
        "font-variant-alternates",
        true,
        "normal",
        CssExtraGrammar::Keyword(&["normal", "historical-forms"]),
    ),
    extra(
        "font-variant-east-asian",
        true,
        "normal",
        CssExtraGrammar::KeywordSet(&[
            "normal",
            "jis78",
            "jis83",
            "jis90",
            "jis04",
            "simplified",
            "traditional",
            "full-width",
            "proportional-width",
            "ruby",
        ]),
    ),
    extra(
        "font-feature-settings",
        true,
        "normal",
        CssExtraGrammar::Features { numeric: false },
    ),
    extra(
        "font-variation-settings",
        true,
        "normal",
        CssExtraGrammar::Features { numeric: true },
    ),
    extra(
        "-gtk-icon-style",
        true,
        "requested",
        CssExtraGrammar::Keyword(&["requested", "full", "regular", "symbolic"]),
    ),
    extra(
        "-gtk-icon-theme",
        true,
        "initial",
        CssExtraGrammar::IconTheme,
    ),
    extra(
        "-gtk-icon-palette",
        true,
        "default",
        CssExtraGrammar::Palette,
    ),
    extra(
        "transition-property",
        false,
        "all",
        CssExtraGrammar::Names { all: true },
    ),
    extra("transition-duration", false, "0s", CssExtraGrammar::Times),
    extra(
        "transition-timing-function",
        false,
        "ease",
        CssExtraGrammar::Timings,
    ),
    extra("transition-delay", false, "0s", CssExtraGrammar::Times),
    extra(
        "animation-name",
        false,
        "none",
        CssExtraGrammar::Names { all: false },
    ),
    extra("animation-duration", false, "0s", CssExtraGrammar::Times),
    extra(
        "animation-timing-function",
        false,
        "ease",
        CssExtraGrammar::Timings,
    ),
    extra(
        "animation-iteration-count",
        false,
        "1",
        CssExtraGrammar::Iterations,
    ),
    extra(
        "animation-direction",
        false,
        "normal",
        CssExtraGrammar::KeywordList(CSS_DIRECTIONS),
    ),
    extra(
        "animation-play-state",
        false,
        "running",
        CssExtraGrammar::KeywordList(CSS_PLAY_STATES),
    ),
    extra("animation-delay", false, "0s", CssExtraGrammar::Times),
    extra(
        "animation-fill-mode",
        false,
        "none",
        CssExtraGrammar::KeywordList(CSS_FILL_MODES),
    ),
    extra("engine", false, "none", CssExtraGrammar::Engine),
];

const fn extra(
    name: &'static str,
    inherited: bool,
    initial: &'static str,
    grammar: CssExtraGrammar,
) -> CssExtraProperty {
    CssExtraProperty {
        name,
        inherited,
        initial,
        grammar,
    }
}

fn css_extra_index(property: &str) -> Option<usize> {
    CSS_EXTRA_PROPERTIES
        .iter()
        .position(|extra| extra.name == property)
}

/// Whether GTK3.24 registers this name as a property or shorthand without a GValue type, so
/// gtk_style_context_get_property refuses it (engine is typed as a GtkThemingEngine).
pub fn css_property_is_untyped(property: &str) -> bool {
    css_extra_index(property).is_some_and(|_| property != "engine")
        || matches!(
            property,
            "background"
                | "border"
                | "border-top"
                | "border-right"
                | "border-bottom"
                | "border-left"
                | "transition"
                | "animation"
                | "text-decoration"
                | "text-shadow"
                | "-gtk-icon-shadow"
                | "-gtk-icon-source"
                | "-gtk-icon-transform"
                | "-gtk-icon-effect"
                | "border-image"
                | "border-image-repeat"
        )
}

/// Cascaded specified text of the properties in CSS_EXTRA_PROPERTIES for one node, with GTK
/// inheritance and initial values, plus matched hyphen-prefixed widget style properties.
#[derive(Clone, Debug, PartialEq)]
pub struct CssExtraStyle {
    values: Vec<Arc<str>>,
    style_properties: BTreeMap<String, (Arc<str>, u32)>,
}

impl CssExtraStyle {
    pub fn value(&self, property: &str) -> Option<&str> {
        css_extra_index(property).and_then(|index| self.values.get(index).map(|value| &**value))
    }

    /// Raw value text of a matched widget style property such as -GtkWidget-focus-line-width.
    pub fn style_property(&self, name: &str) -> Option<&str> {
        self.style_properties.get(name).map(|(value, _)| &**value)
    }

    /// The winning declaration's text and the priority of the provider that declared it.
    pub fn style_property_with_priority(&self, name: &str) -> Option<(&str, u32)> {
        self.style_properties
            .get(name)
            .map(|(value, priority)| (&**value, *priority))
    }
}

fn css_extra_initial_values() -> Vec<Arc<str>> {
    CSS_EXTRA_PROPERTIES
        .iter()
        .map(|property| Arc::from(property.initial))
        .collect()
}

// One depth of the extra-property cascade: winners apply, inherited properties and "inherit"
// copy the parent text, everything else takes the initial text.
fn css_cascade_extras(
    winners: &[Option<(Rank, &CssExtraSpecified)>],
    parent: &[Arc<str>],
    initial: &[Arc<str>],
) -> Vec<Arc<str>> {
    winners
        .iter()
        .enumerate()
        .map(|(index, winner)| match winner.map(|(_, value)| value) {
            Some(CssExtraSpecified::Value(text)) => text.clone(),
            Some(CssExtraSpecified::Inherit) => parent[index].clone(),
            Some(CssExtraSpecified::Unset) | None if CSS_EXTRA_PROPERTIES[index].inherited => {
                parent[index].clone()
            }
            _ => initial[index].clone(),
        })
        .collect()
}

fn css_extra_text<'v>(values: &'v [Arc<str>], property: &str) -> &'v str {
    css_extra_index(property).map_or("", |index| &values[index])
}

fn css_text_decoration(
    extras: &[Arc<str>],
    color: ProfiledColor,
    scope: &CssColorScope<'_>,
) -> CssTextDecoration {
    let line = match css_extra_text(extras, "text-decoration-line") {
        text if text.eq_ignore_ascii_case("underline") => CssTextDecorationLine::Underline,
        text if text.eq_ignore_ascii_case("line-through") => CssTextDecorationLine::LineThrough,
        _ => CssTextDecorationLine::None,
    };
    let style = match css_extra_text(extras, "text-decoration-style") {
        text if text.eq_ignore_ascii_case("double") => CssTextDecorationStyle::Double,
        text if text.eq_ignore_ascii_case("wavy") => CssTextDecorationStyle::Wavy,
        _ => CssTextDecorationStyle::Solid,
    };
    let color = parse_color_expr(css_extra_text(extras, "text-decoration-color"), 0)
        .ok()
        .and_then(|expr| scope.evaluate(&expr, color, &mut Vec::new()))
        .unwrap_or(color);
    CssTextDecoration { line, style, color }
}

/// OpenType feature settings per GTK3.24 gtk_css_style_compute_font_features: kerning, the
/// font-variant-* longhands, then font-feature-settings; None when nothing applies.
fn css_font_features(extras: &[Arc<str>]) -> Option<Arc<str>> {
    const FEATURES: &[(&str, &str, &str)] = &[
        ("font-kerning", "normal", "kern 1"),
        ("font-kerning", "none", "kern 0"),
        (
            "font-variant-ligatures",
            "none",
            "liga 0, clig 0, dlig 0, hlig 0, calt 0",
        ),
        (
            "font-variant-ligatures",
            "common-ligatures",
            "liga 1, clig 1",
        ),
        (
            "font-variant-ligatures",
            "no-common-ligatures",
            "liga 0, clig 0",
        ),
        (
            "font-variant-ligatures",
            "discretionary-ligatures",
            "dlig 1",
        ),
        (
            "font-variant-ligatures",
            "no-discretionary-ligatures",
            "dlig 0",
        ),
        ("font-variant-ligatures", "historical-ligatures", "hlig 1"),
        (
            "font-variant-ligatures",
            "no-historical-ligatures",
            "hlig 0",
        ),
        ("font-variant-ligatures", "contextual", "calt 1"),
        ("font-variant-ligatures", "no-contextual", "calt 0"),
        ("font-variant-position", "sub", "subs 1"),
        ("font-variant-position", "super", "sups 1"),
        ("font-variant-caps", "small-caps", "smcp 1"),
        ("font-variant-caps", "all-small-caps", "c2sc 1, smcp 1"),
        ("font-variant-caps", "petite-caps", "pcap 1"),
        ("font-variant-caps", "all-petite-caps", "c2pc 1, pcap 1"),
        ("font-variant-caps", "unicase", "unic 1"),
        ("font-variant-caps", "titling-caps", "titl 1"),
        ("font-variant-numeric", "lining-nums", "lnum 1"),
        ("font-variant-numeric", "oldstyle-nums", "onum 1"),
        ("font-variant-numeric", "proportional-nums", "pnum 1"),
        ("font-variant-numeric", "tabular-nums", "tnum 1"),
        ("font-variant-numeric", "diagonal-fractions", "frac 1"),
        ("font-variant-numeric", "stacked-fractions", "afrc 1"),
        ("font-variant-numeric", "ordinal", "ordn 1"),
        ("font-variant-numeric", "slashed-zero", "zero 1"),
        ("font-variant-alternates", "historical-forms", "hist 1"),
        ("font-variant-east-asian", "jis78", "jp78 1"),
        ("font-variant-east-asian", "jis83", "jp83 1"),
        ("font-variant-east-asian", "jis90", "jp90 1"),
        ("font-variant-east-asian", "jis04", "jp04 1"),
        ("font-variant-east-asian", "simplified", "smpl 1"),
        ("font-variant-east-asian", "traditional", "trad 1"),
        ("font-variant-east-asian", "full-width", "fwid 1"),
        ("font-variant-east-asian", "proportional-width", "pwid 1"),
        ("font-variant-east-asian", "ruby", "ruby 1"),
    ];
    let mut parts: Vec<String> = Vec::new();
    for (property, keyword, features) in FEATURES {
        if css_extra_text(extras, property)
            .split_whitespace()
            .any(|word| word.eq_ignore_ascii_case(keyword))
        {
            parts.push((*features).to_owned());
        }
    }
    let settings = css_extra_text(extras, "font-feature-settings");
    if !settings.eq_ignore_ascii_case("normal") {
        for item in css_comma_items(settings, 0).unwrap_or_default() {
            let mut words = item.split_whitespace();
            let tag = words.next().unwrap_or_default();
            let value = match words.next() {
                Some(word) if word.eq_ignore_ascii_case("off") => "0",
                Some(word) if word.eq_ignore_ascii_case("on") => "1",
                Some(word) => word,
                None => "1",
            };
            parts.push(format!("{tag} {value}"));
        }
    }
    (!parts.is_empty()).then(|| Arc::from(parts.join(", ")))
}

/// Cascade CSS_EXTRA_PROPERTIES along an explicit path with per-depth provider scopes.
pub fn resolve_css_extras(
    scopes: &[&[&CssStylesheet]],
    path: &[CssNode],
) -> Result<CssExtraStyle, CssError> {
    if path.is_empty() || scopes.len() != path.len() {
        return Err(CssError::InvalidContext);
    }
    let initial = css_extra_initial_values();
    let mut values = initial.clone();
    let mut style_properties = BTreeMap::new();
    for depth in 1..=path.len() {
        let mut winners: Vec<Option<(Rank, &CssExtraSpecified)>> =
            vec![None; CSS_EXTRA_PROPERTIES.len()];
        let mut style_winners: BTreeMap<&str, (Rank, &Arc<str>)> = BTreeMap::new();
        for (provider_index, provider) in scopes[depth - 1].iter().enumerate() {
            for (rule_index, rule) in provider.rules.iter().enumerate() {
                let Some(specificity) = rule.specificity(&path[..depth]) else {
                    continue;
                };
                for (declaration_index, declaration) in rule.declarations.iter().enumerate() {
                    let Declaration::Extra(id) = declaration else {
                        continue;
                    };
                    let Some(extra) = provider.extras.get(id.0) else {
                        continue;
                    };
                    let rank = Rank {
                        priority: provider.priority,
                        provider: provider_index,
                        specificity,
                        rule: rule_index,
                        declaration: declaration_index,
                    };
                    match (&extra.name, &extra.value) {
                        (CssExtraName::Known(index), value) => {
                            if winners[*index].is_none_or(|(old, _)| rank >= old) {
                                winners[*index] = Some((rank, value));
                            }
                        }
                        (CssExtraName::Style(name), CssExtraSpecified::Value(text)) => {
                            if style_winners
                                .get(&**name)
                                .is_none_or(|(old, _)| rank >= *old)
                            {
                                style_winners.insert(&**name, (rank, text));
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        values = css_cascade_extras(&winners, &values, &initial);
        if depth == path.len() {
            style_properties = style_winners
                .into_iter()
                .map(|(name, (rank, text))| (name.to_owned(), (text.clone(), rank.priority)))
                .collect();
        }
    }
    Ok(CssExtraStyle {
        values,
        style_properties,
    })
}

struct CssDocumentParser<'l, 'f> {
    tables: CssValueTables,
    rules: Vec<Rule>,
    selectors: usize,
    issues: Vec<CssParseIssue>,
    files: Vec<Arc<str>>,
    loader: Option<&'l mut CssImportLoader<'f>>,
}

struct CssDocumentContext<'c> {
    lines: &'c [usize],
    file: &'c Option<Arc<str>>,
    document: &'c CssSection,
    length: usize,
}

impl CssDocumentContext<'_> {
    fn section(&self, start: usize, end: usize, type_: CssSectionType) -> CssSection {
        CssSection::parsed(
            self.lines,
            start,
            end,
            type_,
            self.file.clone(),
            Some(self.document.clone()),
        )
    }

    // GTK's open sections when it reports an error at AT: the document from its start, then
    // each nested section from its own start, all live up to AT (outermost first). The
    // document closes at the end of the source; callers close the nested ones.
    fn error_chain(&self, at: usize, nested: &[(usize, CssSectionType)]) -> Vec<CssSection> {
        let document = CssSection::parsed(
            self.lines,
            0,
            at,
            CssSectionType::Document,
            self.file.clone(),
            self.document.get_parent(),
        );
        document.close_at(self.lines, self.length);
        let mut chain = vec![document];
        for (start, type_) in nested {
            let parent = chain.last().cloned();
            chain.push(CssSection::parsed(
                self.lines,
                (*start).min(at),
                at,
                *type_,
                self.file.clone(),
                parent,
            ));
        }
        chain
    }

    fn close(&self, sections: &[CssSection], offset: usize) {
        for section in sections {
            section.close_at(self.lines, offset);
        }
    }
}

// A declaration GTK refuses: the error, the parser's position when GTK reports it and, for a
// value error, where the value section starts.
struct CssDeclarationFailure {
    error: CssError,
    at: usize,
    value_start: Option<usize>,
}

/// Properties GTK parses with its color parser, which reads a name before refusing it.
const CSS_COLOR_PROPERTIES: [&str; 11] = [
    "color",
    "background-color",
    "border-color",
    "border-top-color",
    "border-right-color",
    "border-bottom-color",
    "border-left-color",
    "outline-color",
    "caret-color",
    "-gtk-secondary-caret-color",
    "text-decoration-color",
];

fn css_skip_whitespace(source: &str, offset: usize) -> usize {
    offset
        + source[offset..]
            .bytes()
            .take_while(u8::is_ascii_whitespace)
            .count()
}

// Where GTK's parser stands when a property's value parser refuses: at the refused token,
// except that the color parser first reads a leading name and the whitespace after it.
fn css_value_error_position(
    property: &str,
    source: &str,
    value_start: usize,
    value_end: usize,
    error: &CssError,
) -> usize {
    let bad = match error {
        CssError::Syntax { offset }
        | CssError::Unsupported { offset }
        | CssError::Limit { offset } => *offset,
        _ => value_start,
    }
    .clamp(value_start, value_end);
    if bad != value_start || !CSS_COLOR_PROPERTIES.contains(&property) {
        return bad;
    }
    let rest = &source[value_start..value_end];
    let starts_name = rest.bytes().next().is_some_and(|byte| {
        byte.is_ascii_alphabetic() || byte == b'-' || byte == b'_' || byte >= 0x80
    });
    let name = rest
        .bytes()
        .take_while(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_') || *byte >= 0x80
        })
        .count();
    if !starts_name || rest[name..].starts_with('(') {
        return bad;
    }
    css_skip_whitespace(source, value_start + name).min(value_end.max(value_start + name))
}

fn css_line_starts(source: &str) -> Vec<usize> {
    let mut line_starts = vec![0];
    let bytes = source.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\r' {
            index += 1;
            if bytes.get(index) == Some(&b'\n') {
                index += 1;
            }
            line_starts.push(index);
        } else if bytes[index] == b'\n' {
            index += 1;
            line_starts.push(index);
        } else {
            index += 1;
        }
    }
    line_starts
}

impl CssDocumentParser<'_, '_> {
    fn issue(&mut self, section: CssSection, error: CssError) {
        self.issues.push(CssParseIssue { section, error });
    }

    // Statements are rulesets or at-rules; a failed statement is reported and skipped through
    // its terminating semicolon or block, as GTK resynchronizes.
    fn parse_document(
        &mut self,
        source: &str,
        file: Option<Arc<str>>,
        parent: Option<CssSection>,
    ) -> CssSection {
        let lines = css_line_starts(source);
        let document = CssSection::parsed(
            &lines,
            0,
            source.len(),
            CssSectionType::Document,
            file.clone(),
            parent,
        );
        let pushed = file.clone().map(|file| self.files.push(file)).is_some();
        let context = CssDocumentContext {
            lines: &lines,
            file: &file,
            document: &document,
            length: source.len(),
        };
        let mut parser = Parser { source, offset: 0 };
        loop {
            if let Err(error) = parser.trivia() {
                let section =
                    context.section(parser.offset, source.len(), CssSectionType::Document);
                self.issue(section, error);
                break;
            }
            let Some(byte) = parser.peek() else {
                break;
            };
            let start = parser.offset;
            let result = if byte == b'@' {
                self.at_rule(&mut parser, &context)
            } else {
                self.ruleset(&mut parser, &context)
            };
            if let Err((type_, error)) = result {
                // GTK reports a refused selector in its ruleset and an at-rule on the document
                // (unknown keywords at their '@', never consumed); open sections end there.
                let at = match error {
                    CssError::UnknownAtRule { offset } => offset,
                    _ => parser.offset.max(start),
                };
                let nested = match type_ {
                    CssSectionType::Document => Vec::new(),
                    CssSectionType::Selector => vec![
                        (start, CssSectionType::Ruleset),
                        (start, CssSectionType::Selector),
                    ],
                    other => vec![(start, other)],
                };
                let chain = context.error_chain(at, &nested);
                parser.resync_statement();
                context.close(&chain[1..], css_skip_whitespace(source, parser.offset));
                let section = chain.last().cloned().unwrap_or_else(|| document.clone());
                self.issue(section, error);
            }
        }
        if pushed {
            self.files.pop();
        }
        document
    }

    fn ruleset(
        &mut self,
        parser: &mut Parser<'_>,
        context: &CssDocumentContext<'_>,
    ) -> Result<(), (CssSectionType, CssError)> {
        let rule_start = parser.offset;
        let selector_error = |error| (CssSectionType::Selector, error);
        let mut selectors = Vec::new();
        loop {
            selectors.push(parser.selector().map_err(selector_error)?);
            parser.trivia().map_err(selector_error)?;
            if parser.consume(b',') {
                parser.trivia().map_err(selector_error)?;
                continue;
            }
            parser.require(b'{').map_err(selector_error)?;
            break;
        }
        let (declarations, positions) = self.declaration_block(parser, context, rule_start);
        let ruleset = context.section(rule_start, parser.offset, CssSectionType::Ruleset);
        let section = |start, end, type_, parent| {
            CssSection::parsed(
                context.lines,
                start,
                end,
                type_,
                context.file.clone(),
                Some(parent),
            )
        };
        let sections = positions
            .into_iter()
            .map(|(start, value_start, end)| {
                let declaration = section(start, end, CssSectionType::Declaration, ruleset.clone());
                section(value_start, end, CssSectionType::Value, declaration)
            })
            .collect();
        self.selectors += selectors.len();
        self.rules.push(Rule {
            selectors,
            declarations,
            sections,
        });
        Ok(())
    }

    // Parses declarations up to the closing brace (consumed); a missing brace at end of input
    // is reported and the block is kept, as GTK commits it.
    fn declaration_block(
        &mut self,
        parser: &mut Parser<'_>,
        context: &CssDocumentContext<'_>,
        rule_start: usize,
    ) -> (Vec<Declaration>, Vec<(usize, usize, usize)>) {
        let mut declarations = Vec::new();
        let mut positions = Vec::new();
        // Ruleset sections of errors in this block close with the block, as GTK's does.
        let mut open_rulesets = Vec::new();
        loop {
            if let Err(error) = parser.trivia() {
                let section = context.section(
                    parser.offset,
                    parser.source.len(),
                    CssSectionType::Declaration,
                );
                self.issue(section, error);
                parser.offset = parser.source.len();
                break;
            }
            match parser.peek() {
                None => {
                    let end = parser.offset;
                    let chain = context.error_chain(end, &[(rule_start, CssSectionType::Ruleset)]);
                    context.close(&chain[1..], end);
                    if let Some(section) = chain.last() {
                        self.issue(section.clone(), CssError::Syntax { offset: end });
                    }
                    break;
                }
                Some(b'}') => {
                    parser.offset += 1;
                    break;
                }
                Some(b';') => {
                    parser.offset += 1;
                    continue;
                }
                Some(_) => {}
            }
            let start = parser.offset;
            match self.declaration_entry(parser) {
                Ok((items, value_start)) => {
                    for item in items {
                        declarations.push(item);
                        positions.push((start, value_start, parser.offset));
                    }
                    parser.consume(b';');
                }
                Err(failure) => {
                    // GTK: the value section inside the declaration, inside the ruleset.
                    let mut nested = vec![
                        (rule_start, CssSectionType::Ruleset),
                        (start, CssSectionType::Declaration),
                    ];
                    nested.extend(
                        failure
                            .value_start
                            .map(|value| (value, CssSectionType::Value)),
                    );
                    let chain = context.error_chain(failure.at.max(start), &nested);
                    parser.resync_declaration();
                    let resumed = css_skip_whitespace(parser.source, parser.offset);
                    context.close(&chain[2..], resumed);
                    open_rulesets.push(chain[1].clone());
                    if let Some(section) = chain.last() {
                        self.issue(section.clone(), failure.error);
                    }
                }
            }
        }
        context.close(
            &open_rulesets,
            css_skip_whitespace(parser.source, parser.offset),
        );
        (declarations, positions)
    }

    fn declaration_entry(
        &mut self,
        parser: &mut Parser<'_>,
    ) -> Result<(Vec<Declaration>, usize), CssDeclarationFailure> {
        let plain = |error, at| CssDeclarationFailure {
            error,
            at,
            value_start: None,
        };
        let property_offset = parser.offset;
        let property = parser
            .identifier()
            .map_err(|error| plain(error, parser.offset))?;
        let property_end = parser.offset;
        let separated = parser
            .trivia()
            .and_then(|_| parser.require(b':'))
            .and_then(|_| parser.trivia());
        separated.map_err(|error| plain(error, parser.offset))?;
        let value_offset = parser.offset;
        let value = parser.value().map_err(|error| CssDeclarationFailure {
            at: css_value_error_position(
                &property,
                parser.source,
                value_offset,
                parser.offset,
                &error,
            ),
            error,
            value_start: Some(value_offset),
        })?;
        let value_end = parser.offset;
        let base = self.files.last().cloned();
        let items = declarations_for(
            &property,
            &value,
            property_offset,
            value_offset,
            &mut self.tables,
            base.as_ref(),
        )
        .map_err(|error| match error {
            // GTK looks the name up as soon as it is read.
            CssError::UnknownProperty { .. } => plain(error, property_end),
            error => CssDeclarationFailure {
                at: css_value_error_position(
                    &property,
                    parser.source,
                    value_offset,
                    value_end,
                    &error,
                ),
                error,
                value_start: Some(value_offset),
            },
        })?;
        Ok((items, value_offset))
    }

    fn at_rule(
        &mut self,
        parser: &mut Parser<'_>,
        context: &CssDocumentContext<'_>,
    ) -> Result<(), (CssSectionType, CssError)> {
        let start = parser.offset;
        parser.offset += 1;
        let keyword = parser
            .identifier()
            .map_err(|error| (CssSectionType::Document, error))?;
        match keyword.as_str() {
            "import" => self.import(parser, context, start),
            "define-color" => self
                .define_color(parser)
                .map_err(|error| (CssSectionType::ColorDefinition, error)),
            "binding-set" => self
                .binding_set(parser, context)
                .map_err(|error| (CssSectionType::BindingSet, error)),
            "keyframes" => self
                .keyframes(parser, context)
                .map_err(|error| (CssSectionType::Keyframes, error)),
            _ => Err((
                CssSectionType::Document,
                CssError::UnknownAtRule { offset: start },
            )),
        }
    }

    fn statement_value(parser: &mut Parser<'_>) -> Result<(String, usize), CssError> {
        parser.trivia()?;
        let offset = parser.offset;
        let value = parser.value()?;
        parser.require(b';')?;
        Ok((value.trim().to_owned(), offset))
    }

    // GTK parses imported sheets in place, in the importing provider, and refuses recursion.
    fn import(
        &mut self,
        parser: &mut Parser<'_>,
        context: &CssDocumentContext<'_>,
        start: usize,
    ) -> Result<(), (CssSectionType, CssError)> {
        let import_error = |error| (CssSectionType::Import, error);
        let (value, offset) = Self::statement_value(parser).map_err(import_error)?;
        let url = if value
            .get(..CSS_URL_FUNCTION_PREFIX.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(CSS_URL_FUNCTION_PREFIX))
        {
            css_url_text(&value, offset)
        } else {
            css_string_text(&value, offset)
        }
        .map_err(import_error)?;
        let failure = |message: String| {
            import_error(CssError::Import {
                url: Arc::from(url.as_str()),
                message,
            })
        };
        let Some(loader) = self.loader.as_deref_mut() else {
            return Err(failure("imports require a provider load".to_owned()));
        };
        let (source, file) = loader(&url, context.file.as_deref()).map_err(failure)?;
        if self.files.iter().any(|known| **known == *file) {
            return Err(failure(format!("loading '{file}' would recurse")));
        }
        let section = context.section(start, parser.offset, CssSectionType::Import);
        self.parse_document(&source, Some(Arc::from(file)), Some(section));
        Ok(())
    }

    fn define_color(&mut self, parser: &mut Parser<'_>) -> Result<(), CssError> {
        parser.trivia()?;
        let name = parser.identifier()?;
        let (value, offset) = Self::statement_value(parser)?;
        let color = parse_color_expr(&value, offset)?;
        self.tables.defined_colors.push((name, color));
        Ok(())
    }

    fn binding_set(
        &mut self,
        parser: &mut Parser<'_>,
        context: &CssDocumentContext<'_>,
    ) -> Result<(), CssError> {
        parser.trivia()?;
        let name = parser.identifier()?;
        parser.trivia()?;
        parser.require(b'{')?;
        let mut statements = Vec::new();
        loop {
            parser.trivia()?;
            match parser.peek() {
                None => {
                    return Err(CssError::Syntax {
                        offset: parser.offset,
                    });
                }
                Some(b'}') => {
                    parser.offset += 1;
                    break;
                }
                Some(b';') => {
                    parser.offset += 1;
                    continue;
                }
                Some(_) => {}
            }
            let start = parser.offset;
            let statement = parser.value()?;
            let section = context.section(start, parser.offset, CssSectionType::BindingSet);
            statements.push((statement.trim().to_owned(), section));
            parser.consume(b';');
        }
        self.tables
            .binding_sets
            .push(CssBindingSetDefinition { name, statements });
        Ok(())
    }

    fn keyframes(
        &mut self,
        parser: &mut Parser<'_>,
        context: &CssDocumentContext<'_>,
    ) -> Result<(), CssError> {
        parser.trivia()?;
        let name = parser.identifier()?;
        parser.trivia()?;
        parser.require(b'{')?;
        let mut frames = Vec::new();
        loop {
            parser.trivia()?;
            match parser.peek() {
                None => {
                    return Err(CssError::Syntax {
                        offset: parser.offset,
                    });
                }
                Some(b'}') => {
                    parser.offset += 1;
                    break;
                }
                Some(_) => {}
            }
            let mut offsets = Vec::new();
            loop {
                parser.trivia()?;
                let offset = parser.offset;
                let selector = if parser.peek().is_some_and(|byte| byte.is_ascii_digit()) {
                    let digits = parser.source[offset..]
                        .find(|character: char| !(character.is_ascii_digit() || character == '.'))
                        .unwrap_or(parser.source.len() - offset);
                    parser.offset += digits;
                    parser.require(b'%')?;
                    let percent = decimal_number(&parser.source[offset..offset + digits], offset)?;
                    if percent > CSS_PERCENT_FULL {
                        return Err(CssError::Limit { offset });
                    }
                    percent / CSS_PERCENT_FULL
                } else {
                    match parser.identifier()?.to_ascii_lowercase().as_str() {
                        "from" => 0.0,
                        "to" => 1.0,
                        _ => return Err(CssError::Syntax { offset }),
                    }
                };
                offsets.push(selector);
                parser.trivia()?;
                if !parser.consume(b',') {
                    break;
                }
            }
            parser.require(b'{')?;
            let issues = self.issues.len();
            let block_start = parser.offset;
            let (declarations, _) = self.declaration_block(parser, context, block_start);
            if self.issues.len() != issues {
                let error = self.issues[issues].error.clone();
                self.issues.truncate(issues);
                return Err(error);
            }
            frames.push((offsets, declarations));
        }
        self.tables.keyframes.push(CssKeyframes { name, frames });
        Ok(())
    }
}

pub(crate) fn css_string_text(value: &str, offset: usize) -> Result<String, CssError> {
    let mut characters = value.chars().peekable();
    let quote = characters
        .next()
        .filter(|character| matches!(*character, '\'' | '"'))
        .ok_or(CssError::Syntax { offset })?;
    let mut text = String::new();
    while let Some(character) = characters.next() {
        if character == quote {
            if characters.any(|character| !css_font_space(character)) {
                return Err(CssError::Syntax { offset });
            }
            return Ok(text);
        }
        if character == '\\' {
            if let Some(decoded) = css_font_escape(&mut characters, true, offset)? {
                text.push(decoded);
            }
        } else if character.is_control() {
            return Err(CssError::Syntax { offset });
        } else {
            text.push(character);
        }
    }
    Err(CssError::Syntax { offset })
}

// GTK3 url() accepts a quoted string or unquoted text without spaces, quotes or parentheses.
pub(crate) fn css_url_text(value: &str, offset: usize) -> Result<String, CssError> {
    let body = value
        .get(CSS_URL_FUNCTION_PREFIX.len()..value.len().saturating_sub(1))
        .filter(|_| value.len() > CSS_URL_FUNCTION_PREFIX.len() && value.ends_with(')'))
        .ok_or(CssError::Syntax { offset })?
        .trim();
    if body.starts_with(['\'', '"']) {
        return css_string_text(body, offset);
    }
    if body.is_empty()
        || body.chars().any(|character| {
            matches!(character, '\'' | '"' | '(' | ')') || css_font_space(character)
        })
    {
        return Err(CssError::Syntax { offset });
    }
    let mut characters = body.chars().peekable();
    let mut text = String::new();
    while let Some(character) = characters.next() {
        if character == '\\' {
            text.extend(css_font_escape(&mut characters, false, offset)?);
        } else {
            text.push(character);
        }
    }
    Ok(text)
}

// Splits on top-level commas (outside parentheses and strings).
pub(crate) fn css_comma_items(value: &str, offset: usize) -> Result<Vec<&str>, CssError> {
    let mut items = Vec::new();
    let mut depth = 0usize;
    let mut quote = None;
    let mut escaped = false;
    let mut start = 0;
    for (position, byte) in value.bytes().enumerate() {
        if escaped {
            escaped = false;
        } else if byte == b'\\' {
            escaped = true;
        } else if let Some(active) = quote {
            if byte == active {
                quote = None;
            }
        } else {
            match byte {
                b'\'' | b'"' => quote = Some(byte),
                b'(' => depth += 1,
                b')' => depth = depth.checked_sub(1).ok_or(CssError::Syntax { offset })?,
                b',' if depth == 0 => {
                    items.push(value[start..position].trim());
                    start = position + 1;
                }
                _ => {}
            }
        }
    }
    items.push(value[start..].trim());
    if items.iter().any(|item| item.is_empty()) {
        return Err(CssError::Syntax { offset });
    }
    Ok(items)
}

pub(crate) fn css_function<'v>(value: &'v str) -> Option<(&'v str, &'v str)> {
    let open = value.find('(')?;
    let name = &value[..open];
    if name.is_empty() || !value.ends_with(')') || name.contains(char::is_whitespace) {
        return None;
    }
    Some((name, &value[open + 1..value.len() - 1]))
}

/// GTK3 color grammar; anything else goes through the rgb()/hex/X11 name parsers.
pub(crate) fn parse_color_expr(value: &str, offset: usize) -> Result<CssColorExpr, CssError> {
    let value = value.trim();
    if let Some(name) = value.strip_prefix('@') {
        let mut parser = Parser {
            source: name,
            offset: 0,
        };
        let parsed = parser
            .identifier()
            .map_err(|_| CssError::Syntax { offset })?;
        if parser.offset != name.len() {
            return Err(CssError::Syntax { offset });
        }
        return Ok(CssColorExpr::Name(parsed));
    }
    if let Some((function, arguments)) = css_function(value) {
        let function = function.to_ascii_lowercase();
        let symbolic = matches!(
            function.as_str(),
            "lighter" | "darker" | "shade" | "alpha" | "mix" | "-gtk-win32-color"
        );
        if symbolic {
            let items = css_comma_items(arguments, offset)?;
            let color = |index: usize| parse_color_expr(items[index], offset).map(Box::new);
            let number = |index: usize| decimal_number(items[index], offset);
            let count = |expected: usize| {
                (items.len() == expected)
                    .then_some(())
                    .ok_or(CssError::Syntax { offset })
            };
            return Ok(match function.as_str() {
                "lighter" | "darker" => {
                    count(1)?;
                    let factor = if function == "lighter" {
                        CSS_LIGHTER_FACTOR
                    } else {
                        CSS_DARKER_FACTOR
                    };
                    CssColorExpr::Shade(color(0)?, factor)
                }
                "shade" => {
                    count(CSS_SHADE_ARGUMENTS)?;
                    CssColorExpr::Shade(color(0)?, number(1)?)
                }
                "alpha" => {
                    count(CSS_SHADE_ARGUMENTS)?;
                    CssColorExpr::Alpha(color(0)?, number(1)?)
                }
                "mix" => {
                    count(CSS_MIX_ARGUMENTS)?;
                    CssColorExpr::Mix(color(0)?, color(1)?, number(2)?)
                }
                _ => {
                    count(CSS_SHADE_ARGUMENTS)?;
                    let class = items[0].to_ascii_lowercase();
                    let id = match items[1].parse::<i32>() {
                        Ok(id) => id,
                        Err(_) => crate::style_values::win32_system_color_id(items[1])
                            .ok_or(CssError::Syntax { offset })?,
                    };
                    CssColorExpr::Win32(class, id)
                }
            });
        }
    }
    match parse_literal_color(value, offset) {
        Ok(PaintColor::Fixed(color)) => Ok(CssColorExpr::Fixed(color)),
        Ok(_) => Ok(CssColorExpr::Current),
        Err(error) => crate::color::GdkRgba::parse(value)
            .ok()
            .and_then(|color| color.to_profiled(RgbProfile::Srgb).ok())
            .map(CssColorExpr::Fixed)
            .ok_or(error),
    }
}

fn css_length_token(token: &str, negative: bool) -> bool {
    if token == "0" {
        return true;
    }
    if css_is_calc(token) {
        return parse_css_numeric(token, 0, CssNumberFlags::LENGTH_PERCENT).is_ok();
    }
    let units = ["px", "pt", "pc", "in", "cm", "mm", "rem", "em", "ex", "%"];
    let Some(number) = units.iter().find_map(|unit| {
        token
            .get(token.len().saturating_sub(unit.len())..)
            .filter(|suffix| suffix.eq_ignore_ascii_case(unit))
            .map(|_| &token[..token.len() - unit.len()])
    }) else {
        return token.parse::<f64>().is_ok_and(|number| number == 0.0);
    };
    number
        .parse::<f64>()
        .is_ok_and(|number| number.is_finite() && (negative || number >= 0.0))
}

fn css_time_token(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    let number = lower
        .strip_suffix(CSS_MILLISECONDS_SUFFIX)
        .or_else(|| lower.strip_suffix('s'));
    number.is_some_and(|number| number.parse::<f64>().is_ok_and(f64::is_finite))
}

fn css_timing_token(token: &str, offset: usize) -> Result<bool, CssError> {
    if css_keyword(token, CSS_TIMING_KEYWORDS) {
        return Ok(true);
    }
    let Some((function, arguments)) = css_function(token) else {
        return Ok(false);
    };
    let items = css_comma_items(arguments, offset)?;
    Ok(match function.to_ascii_lowercase().as_str() {
        "steps" => {
            items.len() <= CSS_STEPS_ARGUMENTS
                && items[0].parse::<u32>().is_ok_and(|steps| steps > 0)
                && items
                    .get(1)
                    .is_none_or(|position| css_keyword(position, &["start", "end"]))
        }
        "cubic-bezier" => {
            items.len() == CSS_BEZIER_ARGUMENTS
                && items.iter().enumerate().all(|(index, item)| {
                    item.parse::<f64>().is_ok_and(|number| {
                        number.is_finite() && (index % 2 == 1 || (0.0..=1.0).contains(&number))
                    })
                })
        }
        _ => false,
    })
}

fn css_keyword(token: &str, keywords: &[&str]) -> bool {
    keywords
        .iter()
        .any(|keyword| keyword.eq_ignore_ascii_case(token))
}

fn css_name_token(token: &str) -> bool {
    let mut parser = Parser {
        source: token,
        offset: 0,
    };
    parser.identifier().is_ok() && parser.offset == token.len()
}

fn css_image_token(token: &str) -> bool {
    token.eq_ignore_ascii_case("none")
        || css_function(token).is_some_and(|(function, _)| {
            let function = function.to_ascii_lowercase();
            matches!(
                function.as_str(),
                "url"
                    | "linear-gradient"
                    | "repeating-linear-gradient"
                    | "radial-gradient"
                    | "repeating-radial-gradient"
                    | "-gtk-gradient"
                    | "-gtk-icontheme"
                    | "-gtk-scaled"
                    | "-gtk-recolor"
                    | "-gtk-win32-theme-part"
                    | "cross-fade"
                    | "image"
            )
        })
}

pub(crate) fn css_words(item: &str, offset: usize) -> Result<Vec<&str>, CssError> {
    css_components(item, offset, CSS_SHORTHAND_TOKENS)
}

// Validates one value of a CSS_EXTRA_PROPERTIES grammar.
fn css_extra_valid(grammar: CssExtraGrammar, value: &str, offset: usize) -> Result<bool, CssError> {
    Ok(match grammar {
        CssExtraGrammar::Keyword(keywords) => css_keyword(value, keywords),
        CssExtraGrammar::KeywordList(keywords) => css_comma_items(value, offset)?
            .iter()
            .all(|item| css_keyword(item, keywords)),
        CssExtraGrammar::KeywordSet(keywords) => {
            let tokens = css_words(value, offset)?;
            let exclusive = tokens.len() == 1
                && (tokens[0].eq_ignore_ascii_case("normal")
                    || tokens[0].eq_ignore_ascii_case("none"));
            exclusive
                || tokens.iter().enumerate().all(|(index, token)| {
                    css_keyword(token, keywords)
                        && !css_keyword(token, &["normal", "none"])
                        && !tokens[..index]
                            .iter()
                            .any(|previous| previous.eq_ignore_ascii_case(token))
                })
        }
        CssExtraGrammar::BackgroundSize => {
            let mut valid = true;
            for item in css_comma_items(value, offset)? {
                valid &= crate::css_image::parse_size(item, offset).is_ok();
            }
            valid
        }
        CssExtraGrammar::BackgroundPosition => {
            let mut valid = true;
            for item in css_comma_items(value, offset)? {
                let tokens = css_words(item, offset)?;
                valid &= crate::css_image::parse_position(&tokens, offset).is_ok();
            }
            valid
        }
        CssExtraGrammar::BackgroundRepeat => {
            let mut valid = true;
            for item in css_comma_items(value, offset)? {
                let tokens = css_words(item, offset)?;
                valid &= tokens.len() == 1 && css_keyword(tokens[0], &["repeat-x", "repeat-y"])
                    || (1..=CSS_BACKGROUND_SIZE_AXES).contains(&tokens.len())
                        && tokens.iter().all(|token| {
                            css_keyword(token, &["repeat", "space", "round", "no-repeat"])
                        });
            }
            valid
        }
        CssExtraGrammar::Length => css_length_token(value, true),
        CssExtraGrammar::Color => parse_color_expr(value, offset).is_ok(),
        CssExtraGrammar::Times => css_comma_items(value, offset)?
            .iter()
            .all(|item| css_time_token(item)),
        CssExtraGrammar::Timings => {
            let mut valid = true;
            for item in css_comma_items(value, offset)? {
                valid &= css_timing_token(item, offset)?;
            }
            valid
        }
        CssExtraGrammar::Names { all } => {
            let items = css_comma_items(value, offset)?;
            let single = items.len() == 1
                && (items[0].eq_ignore_ascii_case("none")
                    || all && items[0].eq_ignore_ascii_case("all"));
            single || items.iter().all(|item| css_name_token(item))
        }
        CssExtraGrammar::Iterations => css_comma_items(value, offset)?.iter().all(|item| {
            item.eq_ignore_ascii_case("infinite")
                || item
                    .parse::<f64>()
                    .is_ok_and(|count| count.is_finite() && count >= 0.0)
        }),
        CssExtraGrammar::Features { numeric } => {
            if value.eq_ignore_ascii_case("normal") {
                return Ok(true);
            }
            let mut valid = true;
            for item in css_comma_items(value, offset)? {
                let tokens = css_words(item, offset)?;
                let tag = tokens
                    .first()
                    .and_then(|tag| css_string_text(tag, offset).ok())
                    .is_some_and(|tag| {
                        tag.len() == CSS_OPENTYPE_TAG_LENGTH
                            && tag.bytes().all(|byte| byte.is_ascii_graphic())
                    });
                let setting = if numeric {
                    tokens.len() == 2 && tokens[1].parse::<f64>().is_ok_and(f64::is_finite)
                } else {
                    tokens.len() == 1
                        || tokens.len() == 2
                            && (css_keyword(tokens[1], &["on", "off"])
                                || tokens[1].parse::<u32>().is_ok())
                };
                valid &= tag && setting;
            }
            valid
        }
        CssExtraGrammar::IconTheme => {
            css_string_text(value, offset).is_ok() || css_name_token(value)
        }
        CssExtraGrammar::Palette => {
            if value.eq_ignore_ascii_case("default") {
                return Ok(true);
            }
            let mut valid = true;
            for item in css_comma_items(value, offset)? {
                let (name, color) = item.split_once(char::is_whitespace).unwrap_or((item, ""));
                valid &= css_name_token(name) && parse_color_expr(color, offset).is_ok();
            }
            valid
        }
        CssExtraGrammar::Engine => value.eq_ignore_ascii_case("none") || css_name_token(value),
    })
}

fn css_extra_declaration(
    name: CssExtraName,
    grammar: Option<CssExtraGrammar>,
    value: &str,
    offset: usize,
    tables: &mut CssValueTables,
) -> Result<Declaration, CssError> {
    let specified = match (grammar, value.to_ascii_lowercase().as_str()) {
        (Some(_), "inherit") => CssExtraSpecified::Inherit,
        (Some(_), "initial") => CssExtraSpecified::Initial,
        (Some(_), "unset") => CssExtraSpecified::Unset,
        (Some(grammar), _) => {
            if !css_extra_valid(grammar, value, offset)? {
                return Err(CssError::Unsupported { offset });
            }
            CssExtraSpecified::Value(Arc::from(value))
        }
        (None, _) => CssExtraSpecified::Value(Arc::from(value)),
    };
    tables.extras.push(CssExtraValue {
        name,
        value: specified,
    });
    Ok(Declaration::Extra(CssExtraId(tables.extras.len() - 1)))
}

// Expands GTK3 shorthands into longhand (name, value) pairs; omitted parts take initial values.
fn css_shorthand(
    property: &str,
    value: &str,
    offset: usize,
) -> Result<Option<Vec<(String, String)>>, CssError> {
    let pairs = |items: &[(&str, String)]| {
        items
            .iter()
            .map(|(name, value)| ((*name).to_owned(), value.clone()))
            .collect::<Vec<_>>()
    };
    let keyword_value = value.to_ascii_lowercase();
    let global = matches!(keyword_value.as_str(), "inherit" | "initial" | "unset");
    Ok(Some(match property {
        "border" | "border-top" | "border-right" | "border-bottom" | "border-left" => {
            let (mut width, mut style, mut color) = (None, None, None);
            if !global {
                for token in css_words(value, offset)? {
                    if style.is_none() && css_keyword(token, CSS_BORDER_STYLE_KEYWORDS) {
                        style = Some(token.to_owned());
                    } else if width.is_none() && css_length_token(token, false) {
                        width = Some(token.to_owned());
                    } else if color.is_none() && parse_color_expr(token, offset).is_ok() {
                        color = Some(token.to_owned());
                    } else {
                        return Err(CssError::Syntax { offset });
                    }
                }
            }
            let fallback = |part: Option<String>, initial: &str| {
                part.unwrap_or_else(|| {
                    if global {
                        value.to_owned()
                    } else {
                        initial.to_owned()
                    }
                })
            };
            let side = property.strip_prefix("border");
            let name = |suffix: &str| match side {
                Some("") | None => format!("border-{suffix}"),
                Some(side) => format!("border{side}-{suffix}"),
            };
            vec![
                (name("width"), fallback(width, "0")),
                (name("style"), fallback(style, "none")),
                (name("color"), fallback(color, "currentColor")),
            ]
        }
        "font" => {
            if global {
                return Ok(Some(
                    [
                        "font-style",
                        "font-variant",
                        "font-weight",
                        "font-stretch",
                        "font-size",
                        "font-family",
                    ]
                    .iter()
                    .map(|name| ((*name).to_owned(), value.to_owned()))
                    .collect(),
                ));
            }
            let tokens = css_words(value, offset)?;
            let keyword_sets = [
                CSS_FONT_STYLES,
                CSS_FONT_VARIANTS,
                CSS_FONT_WEIGHTS,
                CSS_FONT_STRETCHES,
            ];
            let mut slots: [Option<&str>; 4] = [None; 4];
            let mut index = 0;
            while index < tokens.len() {
                let slot = (0..slots.len()).find(|slot| {
                    slots[*slot].is_none() && css_keyword(tokens[index], keyword_sets[*slot])
                });
                let Some(slot) = slot else {
                    break;
                };
                slots[slot] = Some(tokens[index]);
                index += 1;
            }
            let size = *tokens.get(index).ok_or(CssError::Syntax { offset })?;
            let size_end = size.as_ptr() as usize - value.as_ptr() as usize + size.len();
            let family = value[size_end..].trim();
            if family.is_empty() {
                return Err(CssError::Syntax { offset });
            }
            let part = |slot: usize| slots[slot].unwrap_or("normal").to_owned();
            pairs(&[
                ("font-style", part(0)),
                ("font-variant", part(1)),
                ("font-weight", part(2)),
                ("font-stretch", part(3)),
                ("font-size", size.to_owned()),
                ("font-family", family.to_owned()),
            ])
        }
        "text-decoration" => {
            let (mut line, mut style, mut color) = (None, None, None);
            if !global {
                for token in css_words(value, offset)? {
                    if line.is_none() && css_keyword(token, CSS_DECORATION_LINES) {
                        line = Some(token.to_owned());
                    } else if style.is_none() && css_keyword(token, CSS_DECORATION_STYLES) {
                        style = Some(token.to_owned());
                    } else if color.is_none() && parse_color_expr(token, offset).is_ok() {
                        color = Some(token.to_owned());
                    } else {
                        return Err(CssError::Syntax { offset });
                    }
                }
            }
            let fallback = |part: Option<String>, initial: &str| {
                part.unwrap_or_else(|| {
                    if global {
                        value.to_owned()
                    } else {
                        initial.to_owned()
                    }
                })
            };
            pairs(&[
                ("text-decoration-line", fallback(line, "none")),
                ("text-decoration-style", fallback(style, "solid")),
                ("text-decoration-color", fallback(color, "currentColor")),
            ])
        }
        "transition" | "animation" => {
            let names: &[&str] = if property == "transition" {
                &[
                    "transition-property",
                    "transition-duration",
                    "transition-timing-function",
                    "transition-delay",
                ]
            } else {
                &[
                    "animation-name",
                    "animation-duration",
                    "animation-timing-function",
                    "animation-delay",
                    "animation-iteration-count",
                    "animation-direction",
                    "animation-play-state",
                    "animation-fill-mode",
                ]
            };
            if global {
                return Ok(Some(
                    names
                        .iter()
                        .map(|name| ((*name).to_owned(), value.to_owned()))
                        .collect(),
                ));
            }
            let mut layers: Vec<Vec<String>> = vec![Vec::new(); names.len()];
            for item in css_comma_items(value, offset)? {
                let mut parts: Vec<Option<String>> = vec![None; names.len()];
                let mut times = 0;
                let animation = property == "animation";
                for token in css_words(item, offset)? {
                    let slot = if css_time_token(token) {
                        times += 1;
                        Some(if times == 1 { 1 } else { 3 })
                    } else if css_timing_token(token, offset)? {
                        Some(2)
                    } else if animation
                        && (token.eq_ignore_ascii_case("infinite") || token.parse::<f64>().is_ok())
                    {
                        Some(4)
                    } else if animation && css_keyword(token, CSS_DIRECTIONS) && parts[5].is_none()
                    {
                        Some(5)
                    } else if animation && css_keyword(token, CSS_PLAY_STATES) {
                        Some(6)
                    } else if animation && css_keyword(token, CSS_FILL_MODES) && parts[7].is_none()
                    {
                        Some(7)
                    } else if css_name_token(token) {
                        Some(0)
                    } else {
                        None
                    };
                    match slot {
                        Some(slot) if parts[slot].is_none() => parts[slot] = Some(token.to_owned()),
                        _ => return Err(CssError::Syntax { offset }),
                    }
                }
                for (slot, part) in parts.into_iter().enumerate() {
                    let initial =
                        CSS_EXTRA_PROPERTIES[css_extra_index(names[slot]).expect("listed")].initial;
                    layers[slot].push(part.unwrap_or_else(|| initial.to_owned()));
                }
            }
            names
                .iter()
                .zip(layers)
                .map(|(name, layer)| ((*name).to_owned(), layer.join(", ")))
                .collect()
        }
        "background" => {
            const NAMES: [&str; 7] = [
                "background-image",
                "background-position",
                "background-size",
                "background-repeat",
                "background-origin",
                "background-clip",
                "background-color",
            ];
            if global {
                return Ok(Some(
                    NAMES
                        .iter()
                        .map(|name| ((*name).to_owned(), value.to_owned()))
                        .collect(),
                ));
            }
            let items = css_comma_items(value, offset)?;
            let mut layers: [Vec<String>; 6] = Default::default();
            let mut color = None;
            for (layer, item) in items.iter().enumerate() {
                let (mut image, mut position, mut size, mut repeat) =
                    (None, Vec::new(), None, Vec::new());
                let mut boxes = Vec::new();
                let tokens = css_separated_components(item, offset, CSS_SHORTHAND_TOKENS, true)?;
                let mut index = 0;
                while index < tokens.len() {
                    let token = tokens[index];
                    if image.is_none() && css_image_token(token) {
                        image = Some(token.to_owned());
                    } else if css_keyword(
                        token,
                        &[
                            "repeat",
                            "repeat-x",
                            "repeat-y",
                            "space",
                            "round",
                            "no-repeat",
                        ],
                    ) {
                        repeat.push(token);
                    } else if css_keyword(token, CSS_BOX_KEYWORDS) {
                        boxes.push(token);
                    } else if css_keyword(token, &["left", "right", "top", "bottom", "center"])
                        || css_length_token(token, true)
                    {
                        position.push(token);
                    } else if token == "/" && !position.is_empty() && size.is_none() {
                        let mut parts = Vec::new();
                        while let Some(next) = tokens.get(index + 1) {
                            if parts.len() < CSS_BACKGROUND_SIZE_AXES
                                && (css_keyword(next, &["auto", "cover", "contain"])
                                    || css_length_token(next, false))
                            {
                                parts.push(*next);
                                index += 1;
                            } else {
                                break;
                            }
                        }
                        if parts.is_empty() {
                            return Err(CssError::Syntax { offset });
                        }
                        size = Some(parts.join(" "));
                    } else if layer + 1 == items.len()
                        && color.is_none()
                        && parse_color_expr(token, offset).is_ok()
                    {
                        color = Some(token.to_owned());
                    } else {
                        return Err(CssError::Syntax { offset });
                    }
                    index += 1;
                }
                if boxes.len() > 2
                    || repeat.len() > 2
                    || position.len() > CSS_BACKGROUND_POSITION_TOKENS
                {
                    return Err(CssError::Syntax { offset });
                }
                let origin = boxes.first().copied().unwrap_or("padding-box");
                let clip = boxes
                    .get(1)
                    .or(boxes.first())
                    .copied()
                    .unwrap_or("border-box");
                let parts = [
                    image.unwrap_or_else(|| "none".to_owned()),
                    if position.is_empty() {
                        "left top".to_owned()
                    } else {
                        position.join(" ")
                    },
                    size.unwrap_or_else(|| "auto".to_owned()),
                    if repeat.is_empty() {
                        "repeat".to_owned()
                    } else {
                        repeat.join(" ")
                    },
                    origin.to_owned(),
                    clip.to_owned(),
                ];
                for (target, part) in layers.iter_mut().zip(parts) {
                    target.push(part);
                }
            }
            let mut result: Vec<(String, String)> = NAMES[..layers.len()]
                .iter()
                .zip(layers)
                .map(|(name, layer)| ((*name).to_owned(), layer.join(", ")))
                .collect();
            result.push((
                NAMES[6].to_owned(),
                color.unwrap_or_else(|| "transparent".to_owned()),
            ));
            result
        }
        _ => return Ok(None),
    }))
}

/// One source declaration becomes declarations for its longhands; unknown hyphen-prefixed
/// names are kept as widget style property text, and other unknown names are errors.
fn declarations_for(
    property: &str,
    value: &str,
    property_offset: usize,
    value_offset: usize,
    tables: &mut CssValueTables,
    base: Option<&Arc<str>>,
) -> Result<Vec<Declaration>, CssError> {
    let trimmed = value.trim();
    if let Some(longhands) = css_shorthand(property, trimmed, value_offset)? {
        let mut declarations = Vec::new();
        for (name, part) in longhands {
            declarations.extend(declarations_for(
                &name,
                &part,
                property_offset,
                value_offset,
                tables,
                base,
            )?);
        }
        return Ok(declarations);
    }
    if let Some(index) = css_extra_index(property) {
        let grammar = CSS_EXTRA_PROPERTIES[index].grammar;
        return Ok(vec![css_extra_declaration(
            CssExtraName::Known(index),
            Some(grammar),
            trimmed,
            value_offset,
            tables,
        )?]);
    }
    match declaration(property, value, property_offset, value_offset, tables, base) {
        Err(CssError::UnknownProperty { .. }) if property.starts_with('-') => {
            Ok(vec![css_extra_declaration(
                CssExtraName::Style(Arc::from(property)),
                None,
                trimmed,
                value_offset,
                tables,
            )?])
        }
        result => result.map(|declaration| vec![declaration]),
    }
}

struct Parser<'a> {
    source: &'a str,
    offset: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<u8> {
        self.source.as_bytes().get(self.offset).copied()
    }

    fn consume(&mut self, byte: u8) -> bool {
        if self.peek() == Some(byte) {
            self.offset += 1;
            true
        } else {
            false
        }
    }

    fn require(&mut self, byte: u8) -> Result<(), CssError> {
        if self.consume(byte) {
            Ok(())
        } else {
            Err(CssError::Syntax {
                offset: self.offset,
            })
        }
    }

    fn comment(&mut self) -> Result<bool, CssError> {
        if !self.source.as_bytes()[self.offset..].starts_with(b"/*") {
            return Ok(false);
        }
        let start = self.offset;
        let Some(end) = self.source[self.offset + 2..].find("*/") else {
            return Err(CssError::Syntax { offset: start });
        };
        self.offset += 2 + end + 2;
        Ok(true)
    }

    fn trivia(&mut self) -> Result<bool, CssError> {
        let mut whitespace = false;
        loop {
            if self.peek().is_some_and(|byte| byte.is_ascii_whitespace()) {
                whitespace = true;
                self.offset += 1;
            } else if !self.comment()? {
                break;
            }
        }
        Ok(whitespace)
    }

    // GTK3 names: optional hyphen, then a letter, underscore, non-ASCII character or escape;
    // escapes decode one to six hex digits (plus one space) or one literal character.
    fn identifier(&mut self) -> Result<String, CssError> {
        let start = self.offset;
        let mut name = String::new();
        if self.consume(b'-') {
            name.push('-');
        }
        let mut first = true;
        while let Some(character) = self.source[self.offset..].chars().next() {
            if character == '\\' {
                let mut characters = self.source[self.offset + 1..].chars().peekable();
                let decoded = css_font_escape(&mut characters, false, start)?
                    .ok_or(CssError::Syntax { offset: start })?;
                let remaining: usize = characters.map(char::len_utf8).sum();
                self.offset = self.source.len() - remaining;
                name.push(decoded);
                first = false;
                continue;
            }
            let accepted = character == '_'
                || !character.is_ascii()
                || character.is_ascii_alphabetic()
                || !first && (character.is_ascii_digit() || character == '-');
            if !accepted {
                break;
            }
            name.push(character);
            self.offset += character.len_utf8();
            first = false;
        }
        if first {
            return Err(CssError::Syntax { offset: start });
        }
        Ok(name)
    }

    fn at_identifier(&self) -> bool {
        let rest = &self.source.as_bytes()[self.offset..];
        let name = rest.strip_prefix(b"-").unwrap_or(rest);
        name.first().is_some_and(|byte| {
            identifier_start(*byte) && *byte != b'-' || *byte == b'\\' || !byte.is_ascii()
        })
    }

    // GTK's integer-n grammar permits trivia around the signs and terms and
    // retains first/last aliases. Checked i32 coefficients use i64 at matching.
    fn nth_position(&mut self, mut backward: bool) -> Result<PositionFilter, CssError> {
        self.trivia()?;
        self.require(b'(')?;
        self.trivia()?;
        let (a, b) = if self.peek().is_some_and(|byte| byte.is_ascii_alphabetic())
            && self.peek() != Some(b'n')
        {
            match self.identifier()?.as_str() {
                "even" => (2, 0),
                "odd" => (2, 1),
                "first" if !backward => (0, 1),
                "last" if !backward => {
                    backward = true;
                    (0, 1)
                }
                _ => {
                    return Err(CssError::Syntax {
                        offset: self.offset,
                    });
                }
            }
        } else {
            let sign = if self.consume(b'-') {
                -1
            } else {
                self.consume(b'+');
                1
            };
            self.trivia()?;
            let coefficient = self.position_magnitude()?;
            self.trivia()?;
            if self.consume(b'n') {
                self.trivia()?;
                let offset_sign = if self.consume(b'-') {
                    -1
                } else {
                    self.consume(b'+');
                    1
                };
                self.trivia()?;
                let offset = self.position_magnitude()?.unwrap_or(0);
                (sign * coefficient.unwrap_or(1), offset_sign * offset)
            } else {
                let value = coefficient.ok_or(CssError::Syntax {
                    offset: self.offset,
                })?;
                (0, sign * value)
            }
        };
        self.trivia()?;
        self.require(b')')?;
        Ok(if backward {
            PositionFilter::Backward { a, b }
        } else {
            PositionFilter::Forward { a, b }
        })
    }

    fn position_magnitude(&mut self) -> Result<Option<i32>, CssError> {
        let start = self.offset;
        let mut value = 0_i32;
        while let Some(byte) = self.peek().filter(u8::is_ascii_digit) {
            value = value
                .checked_mul(10)
                .and_then(|value| value.checked_add(i32::from(byte - b'0')))
                .ok_or(CssError::Limit { offset: start })?;
            self.offset += 1;
        }
        Ok((self.offset != start).then_some(value))
    }

    fn selector_filter(
        &mut self,
        specificity: &mut Specificity,
        allow_negation: bool,
    ) -> Result<Option<Filter>, CssError> {
        let offset = self.offset;
        let filter = match self.peek() {
            Some(b'#') => {
                self.offset += 1;
                specificity.ids += 1;
                Filter::Id(self.identifier()?)
            }
            Some(b'.') => {
                self.offset += 1;
                specificity.classes += 1;
                Filter::Class(self.identifier()?)
            }
            Some(b':') => {
                self.offset += 1;
                let pseudo = self.identifier()?;
                if pseudo == "not" {
                    if !allow_negation {
                        return Err(CssError::Unsupported { offset });
                    }
                    self.require(b'(')?;
                    self.trivia()?;
                    let filter = if self.consume(b'*') {
                        Filter::Any
                    } else if self.at_identifier() {
                        specificity.names += 1;
                        Filter::Name(self.identifier()?)
                    } else {
                        self.selector_filter(specificity, false)?
                            .ok_or(CssError::Syntax {
                                offset: self.offset,
                            })?
                    };
                    self.trivia()?;
                    self.require(b')')?;
                    return Ok(Some(Filter::Not(Box::new(filter))));
                }
                specificity.classes += 1;
                match pseudo.as_str() {
                    "first-child" => Filter::Position(PositionFilter::Forward { a: 0, b: 1 }),
                    "last-child" => Filter::Position(PositionFilter::Backward { a: 0, b: 1 }),
                    "only-child" => Filter::Position(PositionFilter::Only),
                    "sorted" => Filter::Position(PositionFilter::Sorted),
                    "nth-child" => Filter::Position(self.nth_position(false)?),
                    "nth-last-child" => Filter::Position(self.nth_position(true)?),
                    _ => {
                        let state = match pseudo.as_str() {
                            "disabled" | "insensitive" => StateFilter::Disabled,
                            "hover" | "prelight" => StateFilter::Hover,
                            "active" => StateFilter::Active,
                            "focus" | "focused" => StateFilter::Focus,
                            "selected" => StateFilter::Selected,
                            "checked" => StateFilter::Checked,
                            "indeterminate" | "inconsistent" => StateFilter::Indeterminate,
                            "backdrop" => StateFilter::Backdrop,
                            "link" => StateFilter::Link,
                            "visited" => StateFilter::Visited,
                            "dir" => {
                                self.trivia()?;
                                self.require(b'(')?;
                                self.trivia()?;
                                let direction = match self.identifier()?.as_str() {
                                    "ltr" => StateFilter::DirLtr,
                                    "rtl" => StateFilter::DirRtl,
                                    _ => return Err(CssError::Unsupported { offset }),
                                };
                                self.trivia()?;
                                self.require(b')')?;
                                direction
                            }
                            "drop" => {
                                self.trivia()?;
                                self.require(b'(')?;
                                self.trivia()?;
                                if self.identifier()? != "active" {
                                    return Err(CssError::Unsupported { offset });
                                }
                                self.trivia()?;
                                self.require(b')')?;
                                StateFilter::DropActive
                            }
                            _ => return Err(CssError::Unsupported { offset }),
                        };
                        Filter::State(state)
                    }
                }
            }
            _ => return Ok(None),
        };
        Ok(Some(filter))
    }

    fn selector(&mut self) -> Result<Selector, CssError> {
        let mut parts = Vec::new();
        let mut specificity = Specificity {
            ids: 0,
            classes: 0,
            names: 0,
        };
        let mut relation = Relation::Descendant;
        loop {
            let mut filters = Vec::new();
            let universal = self.consume(b'*');
            let name = if universal {
                None
            } else if self.at_identifier() {
                specificity.names += 1;
                Some(self.identifier()?)
            } else {
                None
            };
            let has_type = name.is_some() || universal;
            let whitespace;
            loop {
                if self.trivia()? {
                    whitespace = true;
                    break;
                }
                let Some(filter) = self.selector_filter(&mut specificity, true)? else {
                    whitespace = false;
                    break;
                };
                filters.push(filter);
            }
            if !has_type && filters.is_empty() {
                return Err(CssError::Syntax {
                    offset: self.offset,
                });
            }
            parts.push(Part {
                name,
                filters,
                from_previous: relation,
            });
            let explicit = if self.consume(b'>') {
                Some(Relation::Child)
            } else if self.consume(b'+') {
                Some(Relation::Adjacent)
            } else if self.consume(b'~') {
                Some(Relation::Sibling)
            } else {
                None
            };
            if let Some(next) = explicit {
                relation = next;
                self.trivia()?;
                continue;
            }
            if matches!(self.peek(), Some(b',' | b'{')) {
                break;
            }
            if whitespace {
                relation = Relation::Descendant;
                continue;
            }
            return Err(CssError::Unsupported {
                offset: self.offset,
            });
        }
        Ok(Selector { parts, specificity })
    }

    // Skips a string, comment or balanced bracket group at the cursor; false for other input.
    fn skip_group(&mut self) -> bool {
        let Some(byte) = self.peek() else {
            return false;
        };
        if matches!(byte, b'\'' | b'"') {
            self.offset += 1;
            while let Some(next) = self.peek() {
                self.offset += 1;
                if next == b'\\' {
                    self.offset = (self.offset + 1).min(self.source.len());
                } else if next == byte {
                    break;
                }
            }
            return true;
        }
        if self.comment().unwrap_or_else(|_| {
            self.offset = self.source.len();
            true
        }) {
            return true;
        }
        let close = match byte {
            b'{' => b'}',
            b'(' => b')',
            b'[' => b']',
            _ => return false,
        };
        self.offset += 1;
        while let Some(next) = self.peek() {
            if next == close {
                self.offset += 1;
                break;
            }
            if !self.skip_group() {
                self.offset += self.source[self.offset..]
                    .chars()
                    .next()
                    .map_or(1, char::len_utf8);
            }
        }
        true
    }

    fn skip_character(&mut self) {
        if !self.skip_group() {
            self.offset += self.source[self.offset..]
                .chars()
                .next()
                .map_or(1, char::len_utf8);
        }
    }

    // Declaration recovery: stop after a semicolon or before the enclosing closing brace.
    fn resync_declaration(&mut self) {
        while let Some(byte) = self.peek() {
            match byte {
                b';' => {
                    self.offset += 1;
                    return;
                }
                b'}' => return,
                _ => self.skip_character(),
            }
        }
    }

    // Statement recovery as GTK's resync: stop after a semicolon or a complete block; a stray
    // closing brace is skipped.
    fn resync_statement(&mut self) {
        while let Some(byte) = self.peek() {
            match byte {
                b';' => {
                    self.offset += 1;
                    return;
                }
                b'}' => self.offset += 1,
                b'{' => {
                    self.skip_group();
                    return;
                }
                _ => self.skip_character(),
            }
        }
    }

    fn value(&mut self) -> Result<String, CssError> {
        let mut value = String::new();
        let mut quote = None;
        let mut escaped = false;
        let mut parentheses = 0;
        while let Some(byte) = self.peek() {
            if quote.is_none() && !escaped && parentheses == 0 && matches!(byte, b';' | b'}') {
                break;
            }
            if quote.is_none() && !escaped && self.comment()? {
                value.push(' ');
                continue;
            }
            let start = self.offset;
            let Some(character) = self.source[self.offset..].chars().next() else {
                break;
            };
            self.offset += character.len_utf8();
            value.push(character);
            if let Some(delimiter) = quote {
                if escaped {
                    escaped = false;
                } else if character == '\\' {
                    escaped = true;
                } else if character == delimiter {
                    quote = None;
                }
            } else {
                if escaped {
                    escaped = false;
                    continue;
                }
                match character {
                    '\\' => escaped = true,
                    '\'' | '"' => quote = Some(character),
                    '(' => parentheses += 1,
                    ')' if parentheses != 0 => parentheses -= 1,
                    ')' => return Err(CssError::Syntax { offset: start }),
                    _ => {}
                }
            }
        }
        if value.trim().is_empty() || quote.is_some() || escaped || parentheses != 0 {
            return Err(CssError::Syntax {
                offset: self.offset,
            });
        }
        Ok(value)
    }
}

fn identifier_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || matches!(byte, b'_' | b'-')
}

fn identifier_continue(byte: u8) -> bool {
    identifier_start(byte) || byte.is_ascii_digit()
}

fn validate_identifier(value: &str, offset: usize) -> Result<(), CssError> {
    if !value
        .as_bytes()
        .first()
        .copied()
        .is_some_and(identifier_start)
        || !value.bytes().all(identifier_continue)
    {
        return Err(CssError::Syntax { offset });
    }
    if value.starts_with('-')
        && !value
            .as_bytes()
            .get(1)
            .copied()
            .is_some_and(identifier_start)
    {
        return Err(CssError::Syntax { offset });
    }
    Ok(())
}

fn owned_node_id(value: &str) -> Result<String, CssError> {
    if value.contains('\0') {
        return Err(CssError::InvalidContext);
    }
    Ok(value.to_owned())
}

fn owned_identifier(value: &str, offset: usize) -> Result<String, CssError> {
    validate_identifier(value, offset)?;
    Ok(value.to_owned())
}

// Opacity keeps the finite unclamped number; consumers clamp when deriving group alpha.
// Resets per node unless inherit is explicit; percentages and expressions are unsupported.
fn opacity_number(value: &str, offset: usize) -> Result<Option<f64>, CssError> {
    if value.eq_ignore_ascii_case("inherit") {
        return Ok(None);
    }
    if value.eq_ignore_ascii_case("initial") || value.eq_ignore_ascii_case("unset") {
        return Ok(Some(1.0));
    }
    Ok(Some(unitless_number(value, offset)?))
}

fn dpi_number(value: &str, offset: usize) -> Result<CssDpiValue, CssError> {
    if value.eq_ignore_ascii_case("inherit") || value.eq_ignore_ascii_case("unset") {
        return Ok(CssDpiValue::Inherit);
    }
    if value.eq_ignore_ascii_case("initial") {
        return Ok(CssDpiValue::Initial);
    }
    let number = unitless_number(value, offset)?;
    if number < 0.0 {
        return Err(CssError::Limit { offset });
    }
    Ok(CssDpiValue::Number(number))
}

fn icon_transform_angle(value: &str, offset: usize) -> Result<CssTransformAngle, CssError> {
    if css_is_calc(value) {
        let angle = parse_css_numeric(value, offset, CssNumberFlags::ANGLE)?;
        return Ok(CssTransformAngle::Degrees(angle.degrees()));
    }
    let lower = value.to_ascii_lowercase();
    // Check grad before rad because its suffix contains rad.
    for unit in ["grad", "turn", "deg", "rad"] {
        if let Some(number) = lower.strip_suffix(unit) {
            let number = unitless_number(number, offset)?;
            return Ok(match unit {
                "grad" => CssTransformAngle::Gradians(number),
                "turn" => CssTransformAngle::Turns(number),
                "deg" => CssTransformAngle::Degrees(number),
                _ => CssTransformAngle::Radians(number),
            });
        }
    }
    let number = unitless_number(value, offset)?;
    if number == 0.0 {
        Ok(CssTransformAngle::Degrees(number))
    } else {
        Err(CssError::Unsupported { offset })
    }
}

fn icon_transform_length(value: &str, offset: usize) -> Result<CssBorderLength, CssError> {
    if unitless_number(value, offset).is_ok_and(|number| number != 0.0) {
        return Err(CssError::Unsupported { offset });
    }
    match border_length_value(value, offset, true)? {
        CssBorderWidthValue::Length(length) => Ok(length),
        _ => Err(CssError::Syntax { offset }),
    }
}

fn icon_transform_value(value: &str, offset: usize) -> Result<CssIconTransformValue, CssError> {
    if value.eq_ignore_ascii_case("inherit") {
        return Ok(CssIconTransformValue::Inherit);
    }
    let mut operations = Vec::new();
    if ["none", "initial", "unset"]
        .iter()
        .any(|keyword| value.eq_ignore_ascii_case(keyword))
    {
        return Ok(CssIconTransformValue::Operations(operations));
    }
    let mut remainder = value;
    while !remainder.is_empty() {
        let (name, body) = remainder
            .split_once('(')
            .ok_or(CssError::Syntax { offset })?;
        if !name.bytes().all(|byte| byte.is_ascii_alphabetic()) {
            return Err(CssError::Unsupported { offset });
        }
        let (body, rest) = body.split_once(')').ok_or(CssError::Syntax { offset })?;
        if body.contains('(') {
            return Err(CssError::Unsupported { offset });
        }
        let mut arguments = [""; CSS_TRANSFORM_MATRIX_COMPONENTS];
        let mut count = 0;
        for part in body.split(',') {
            if count == arguments.len() || part.trim().is_empty() {
                return Err(CssError::Syntax { offset });
            }
            arguments[count] = part.trim();
            count += 1;
        }
        let name = name.to_ascii_lowercase();
        let number = |index: usize| unitless_number(arguments[index], offset);
        let length = |index: usize| icon_transform_length(arguments[index], offset);
        let angle = |index: usize| icon_transform_angle(arguments[index], offset);
        let operation = match (name.as_str(), count) {
            ("matrix", CSS_TRANSFORM_MATRIX_COMPONENTS) => {
                // GTK3.24.52 reads xx, xy, x0, yx, yy, y0 in that order.
                let matrix = crate::vector_transform::VectorTransform::new(
                    number(0)?,
                    number(1)?,
                    number(3)?,
                    number(4)?,
                    number(2)?,
                    number(5)?,
                )
                .map_err(|_| CssError::Syntax { offset })?;
                CssIconTransformOperation::Matrix(matrix)
            }
            ("translate", 1 | 2) => CssIconTransformOperation::Translate([
                length(0)?,
                if count == 2 {
                    length(1)?
                } else {
                    CssBorderLength::Pixels(0.0)
                },
            ]),
            ("translatex", 1) => {
                CssIconTransformOperation::Translate([length(0)?, CssBorderLength::Pixels(0.0)])
            }
            ("translatey", 1) => {
                CssIconTransformOperation::Translate([CssBorderLength::Pixels(0.0), length(0)?])
            }
            ("scale", 1 | 2) => {
                let x = number(0)?;
                CssIconTransformOperation::Scale([x, if count == 2 { number(1)? } else { x }])
            }
            ("scalex", 1) => CssIconTransformOperation::Scale([number(0)?, 1.0]),
            ("scaley", 1) => CssIconTransformOperation::Scale([1.0, number(0)?]),
            ("rotate", 1) => CssIconTransformOperation::Rotate(angle(0)?),
            ("skew", 1 | 2) => CssIconTransformOperation::Skew([
                angle(0)?,
                if count == 2 {
                    angle(1)?
                } else {
                    CssTransformAngle::Degrees(0.0)
                },
            ]),
            ("skewx", 1) => CssIconTransformOperation::SkewX(angle(0)?),
            ("skewy", 1) => CssIconTransformOperation::SkewY(angle(0)?),
            _ => return Err(CssError::Unsupported { offset }),
        };
        operations.push(operation);
        remainder = rest.trim_start();
    }
    if operations.is_empty() {
        return Err(CssError::Syntax { offset });
    }
    Ok(CssIconTransformValue::Operations(operations))
}

fn unitless_number(value: &str, offset: usize) -> Result<f64, CssError> {
    if !value
        .bytes()
        .all(|byte| byte.is_ascii_digit() || matches!(byte, b'+' | b'-' | b'.' | b'e' | b'E'))
    {
        return Err(CssError::Unsupported { offset });
    }
    let value = value
        .parse::<f64>()
        .map_err(|_| CssError::Syntax { offset })?;
    if !value.is_finite() {
        return Err(CssError::Limit { offset });
    }
    Ok(value)
}

pub(crate) fn decimal_number(value: &str, offset: usize) -> Result<f64, CssError> {
    let digits = value
        .strip_prefix('+')
        .or_else(|| value.strip_prefix('-'))
        .unwrap_or(value);
    if digits.is_empty()
        || digits.bytes().filter(|byte| *byte == b'.').count() > 1
        || !digits
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.')
        || !digits.bytes().any(|byte| byte.is_ascii_digit())
    {
        return Err(CssError::Syntax { offset });
    }
    let number = value
        .parse::<f64>()
        .map_err(|_| CssError::Syntax { offset })?;
    if !number.is_finite() {
        return Err(CssError::Limit { offset });
    }
    Ok(number)
}

fn shadow_length(token: &str, offset: usize) -> Result<ShadowLength, CssError> {
    match border_length_value(token, offset, true)? {
        CssBorderWidthValue::Length(length) => Ok(length),
        _ => Err(CssError::Syntax { offset }),
    }
}

fn shadow_number_start(token: &str) -> bool {
    css_is_calc(token)
        || token
            .as_bytes()
            .first()
            .is_some_and(|byte| byte.is_ascii_digit() || matches!(*byte, b'+' | b'-' | b'.'))
}

fn css_components(value: &str, offset: usize, limit: usize) -> Result<Vec<&str>, CssError> {
    css_separated_components(value, offset, limit, false)
}

fn css_separated_components(
    value: &str,
    offset: usize,
    limit: usize,
    split_slash: bool,
) -> Result<Vec<&str>, CssError> {
    let mut tokens = Vec::new();
    let mut start = None;
    let mut depth = 0usize;
    let mut quote = None;
    let mut escaped = false;
    for (position, byte) in value.bytes().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if byte == b'\\' {
            escaped = true;
            if start.is_none() {
                start = Some(position);
            }
            continue;
        }
        if let Some(active) = quote {
            if byte == active {
                quote = None;
            }
            continue;
        }
        if matches!(byte, b'\'' | b'"') {
            quote = Some(byte);
            if start.is_none() {
                start = Some(position);
            }
            continue;
        }
        match byte {
            b'(' => depth += 1,
            b')' => {
                depth = depth.checked_sub(1).ok_or(CssError::Syntax { offset })?;
            }
            _ => {}
        }
        if depth == 0 && (byte.is_ascii_whitespace() || split_slash && byte == b'/') {
            if let Some(begin) = start.take() {
                tokens.push(&value[begin..position]);
            }
            if byte == b'/' {
                tokens.push(&value[position..position + 1]);
            }
        } else if start.is_none() {
            start = Some(position);
        }
    }
    if depth != 0 || quote.is_some() || escaped {
        return Err(CssError::Syntax { offset });
    }
    if let Some(begin) = start {
        tokens.push(&value[begin..]);
    }
    if tokens.len() > limit {
        return Err(CssError::Limit { offset });
    }
    Ok(tokens)
}

fn shadow_components(
    value: &str,
    offset: usize,
    kind: CssShadowKind,
    colors: &CssColorTable,
) -> Result<ShadowComponents, CssError> {
    let tokens = css_components(value, offset, CSS_SHADOW_TOKENS)?;
    let mut position = 0usize;
    let mut inset = kind == CssShadowKind::Box
        && tokens
            .first()
            .is_some_and(|token| token.eq_ignore_ascii_case("inset"));
    if inset {
        position += 1;
    }
    let mut geometry = None;
    let mut color = None;
    while let Some(token) = tokens.get(position) {
        if geometry.is_none() && shadow_number_start(token) {
            let mut values = [ShadowLength::Pixels(0.0); CSS_SHADOW_COMPONENTS];
            values[0] = shadow_length(token, offset)?;
            values[1] = shadow_length(
                tokens
                    .get(position + 1)
                    .ok_or(CssError::Syntax { offset })?,
                offset,
            )?;
            position += 2;
            if tokens
                .get(position)
                .is_some_and(|token| shadow_number_start(token))
            {
                values[2] = shadow_length(tokens[position], offset)?;
                // Every length unit scales by a positive factor, so 1px decides the sign.
                if values[2]
                    .resolve_signed(1.0, 1.0, 1.0)
                    .is_ok_and(|blur| blur < 0.0)
                {
                    return Err(CssError::Syntax { offset });
                }
                position += 1;
                if kind == CssShadowKind::Box
                    && tokens
                        .get(position)
                        .is_some_and(|token| shadow_number_start(token))
                {
                    values[3] = shadow_length(tokens[position], offset)?;
                    position += 1;
                }
            }
            geometry = Some(values);
        } else if kind == CssShadowKind::Box
            && !inset
            && token.eq_ignore_ascii_case("inset")
            && geometry.is_some()
        {
            inset = true;
            position += 1;
            if position != tokens.len() {
                return Err(CssError::Syntax { offset });
            }
        } else if color.is_none() {
            color = Some(parse_color(token, offset, colors)?);
            position += 1;
        } else {
            return Err(CssError::Syntax { offset });
        }
    }
    Ok(ShadowComponents {
        geometry: geometry.ok_or(CssError::Syntax { offset })?,
        color: color.unwrap_or(PaintColor::Current),
        inset,
    })
}

fn parse_shadows(
    value: &str,
    offset: usize,
    kind: CssShadowKind,
    colors: &CssColorTable,
) -> Result<CssShadowValue, CssError> {
    if value.eq_ignore_ascii_case("inherit")
        || kind == CssShadowKind::Icon && value.eq_ignore_ascii_case("unset")
    {
        return Ok(CssShadowValue::Inherit);
    }
    if ["none", "initial", "unset"]
        .iter()
        .any(|name| value.eq_ignore_ascii_case(name))
    {
        return Ok(CssShadowValue::Parsed(Vec::new()));
    }
    let mut values = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (position, byte) in value.bytes().enumerate() {
        match byte {
            b'(' => depth += 1,
            b')' => {
                depth = depth.checked_sub(1).ok_or(CssError::Syntax { offset })?;
            }
            b',' if depth == 0 => {
                let shadow = value[start..position].trim();
                values.push(shadow_components(shadow, offset + start, kind, colors)?);
                start = position + 1;
            }
            _ => {}
        }
    }
    if depth != 0 {
        return Err(CssError::Syntax { offset });
    }
    values.push(shadow_components(
        value[start..].trim(),
        offset + start,
        kind,
        colors,
    )?);
    // Resolved shadow lists have fixed storage.
    if values.len() > MAX_CSS_BOX_SHADOWS {
        return Err(CssError::Limit { offset });
    }
    Ok(CssShadowValue::Parsed(values))
}

fn parse_font_property(
    property: &str,
    value: &str,
    offset: usize,
) -> Result<CssFontValue, CssError> {
    use crate::text_attributes::{
        TextFontStretch as Stretch, TextFontStyle as Style, TextFontVariant as Variant,
    };
    let property = match CssFontProperty::NAMES
        .iter()
        .position(|name| *name == property)
    {
        Some(0) => CssFontProperty::Family,
        Some(1) => CssFontProperty::Style,
        Some(2) => CssFontProperty::Variant,
        Some(3) => CssFontProperty::Weight,
        Some(4) => CssFontProperty::Stretch,
        _ => return Err(CssError::Unsupported { offset }),
    };
    let keyword = value.to_ascii_lowercase();
    if keyword == "initial" {
        return Ok(CssFontValue::Initial(property));
    }
    if matches!(keyword.as_str(), "inherit" | "unset") {
        return Ok(CssFontValue::Inherit(property));
    }
    Ok(match (property, keyword.as_str()) {
        (CssFontProperty::Family, _) => {
            CssFontValue::Family(Arc::from(parse_font_families(value, offset)?))
        }
        (CssFontProperty::Style, "normal") => CssFontValue::Style(Style::Normal),
        (CssFontProperty::Style, "italic") => CssFontValue::Style(Style::Italic),
        (CssFontProperty::Style, "oblique") => CssFontValue::Style(Style::Oblique),
        (CssFontProperty::Variant, "normal") => CssFontValue::Variant(Variant::Normal),
        (CssFontProperty::Variant, "small-caps") => CssFontValue::Variant(Variant::SmallCaps),
        (CssFontProperty::Weight, "normal") => CssFontValue::Weight(CSS_FONT_WEIGHT_NORMAL),
        (CssFontProperty::Weight, "bold") => CssFontValue::Weight(CSS_FONT_WEIGHT_BOLD),
        (CssFontProperty::Weight, "bolder" | "lighter") => CssFontValue::RelativeWeight {
            bolder: keyword == "bolder",
        },
        (CssFontProperty::Weight, _) => {
            let weight = keyword
                .parse::<i32>()
                .map_err(|_| CssError::Unsupported { offset })?;
            if !(CSS_FONT_WEIGHT_THIN..=CSS_FONT_WEIGHT_MAXIMUM).contains(&weight)
                || weight % CSS_FONT_WEIGHT_STEP != 0
                || !keyword.bytes().all(|byte| byte.is_ascii_digit())
                || keyword != weight.to_string()
            {
                return Err(CssError::Unsupported { offset });
            }
            CssFontValue::Weight(weight)
        }
        (CssFontProperty::Stretch, name) => CssFontValue::Stretch(match name {
            "ultra-condensed" => Stretch::UltraCondensed,
            "extra-condensed" => Stretch::ExtraCondensed,
            "condensed" => Stretch::Condensed,
            "semi-condensed" => Stretch::SemiCondensed,
            "normal" => Stretch::Normal,
            "semi-expanded" => Stretch::SemiExpanded,
            "expanded" => Stretch::Expanded,
            "extra-expanded" => Stretch::ExtraExpanded,
            "ultra-expanded" => Stretch::UltraExpanded,
            _ => return Err(CssError::Unsupported { offset }),
        }),
        _ => return Err(CssError::Unsupported { offset }),
    })
}

fn css_font_space(character: char) -> bool {
    matches!(character, ' ' | '\t' | '\n' | '\r' | '\u{000c}')
}

fn css_font_escape(
    characters: &mut std::iter::Peekable<std::str::Chars<'_>>,
    quoted: bool,
    offset: usize,
) -> Result<Option<char>, CssError> {
    let Some(character) = characters.next() else {
        return Err(CssError::Syntax { offset });
    };
    if matches!(character, '\n' | '\r' | '\u{000c}') {
        if !quoted {
            return Err(CssError::Syntax { offset });
        }
        if character == '\r' && characters.peek() == Some(&'\n') {
            characters.next();
        }
        return Ok(None);
    }
    let Some(mut scalar) = character.to_digit(HEX_RADIX) else {
        return Ok(Some(character));
    };
    for _ in 1..CSS_ESCAPE_HEX_DIGITS {
        let Some(digit) = characters
            .peek()
            .and_then(|character| character.to_digit(HEX_RADIX))
        else {
            break;
        };
        scalar = scalar * HEX_RADIX + digit;
        characters.next();
    }
    if characters
        .peek()
        .is_some_and(|character| css_font_space(*character))
    {
        let whitespace = characters.next();
        if whitespace == Some('\r') && characters.peek() == Some(&'\n') {
            characters.next();
        }
    }
    Ok(Some(
        char::from_u32(scalar)
            .filter(|character| *character != '\0')
            .unwrap_or('\u{fffd}'),
    ))
}

fn parse_font_families(value: &str, offset: usize) -> Result<String, CssError> {
    let mut characters = value.chars().peekable();
    let mut families = Vec::new();
    loop {
        while characters
            .peek()
            .is_some_and(|character| css_font_space(*character))
        {
            characters.next();
        }
        let mut family = String::new();
        if let Some(quote @ ('\'' | '"')) = characters.peek().copied() {
            characters.next();
            loop {
                match characters.next() {
                    Some(character) if character == quote => break,
                    Some('\\') => {
                        if let Some(character) = css_font_escape(&mut characters, true, offset)? {
                            family.push(character);
                        }
                    }
                    Some(character) if !character.is_control() => family.push(character),
                    _ => return Err(CssError::Syntax { offset }),
                }
            }
        } else {
            let mut token_start = true;
            let mut separator = false;
            while let Some(character) = characters.peek().copied() {
                if character == ',' {
                    break;
                }
                characters.next();
                if css_font_space(character) {
                    separator = !family.is_empty();
                    token_start = true;
                    continue;
                }
                if separator {
                    family.push(' ');
                    separator = false;
                }
                let decoded = if character == '\\' {
                    css_font_escape(&mut characters, false, offset)?
                        .ok_or(CssError::Syntax { offset })?
                } else {
                    if token_start
                        && character == '-'
                        && !characters.peek().is_some_and(|next| {
                            *next == '\\'
                                || *next == '_'
                                || next.is_ascii_alphabetic()
                                || !next.is_ascii() && !next.is_control()
                        })
                    {
                        return Err(CssError::Unsupported { offset });
                    }
                    if !(character == '-'
                        || character == '_'
                        || character.is_ascii_alphabetic()
                        || !character.is_ascii() && !character.is_control()
                        || !token_start && character.is_ascii_digit())
                    {
                        return Err(CssError::Syntax { offset });
                    }
                    character
                };
                family.push(decoded);
                token_start = false;
            }
        }
        // The shared Pango-style family string is comma-separated. Refuse an
        // ambiguous literal comma instead of selecting a different family.
        if family.is_empty()
            || family.contains(',')
            || family.chars().any(char::is_control)
            || family.starts_with(|character: char| character.is_ascii_whitespace())
            || family.ends_with(|character: char| character.is_ascii_whitespace())
        {
            return Err(CssError::Unsupported { offset });
        }
        families.push(family);
        while characters
            .peek()
            .is_some_and(|character| css_font_space(*character))
        {
            characters.next();
        }
        match characters.next() {
            None => break,
            Some(',') => {}
            _ => return Err(CssError::Syntax { offset }),
        }
    }
    Ok(families.join(","))
}

fn border_colors(
    value: &str,
    offset: usize,
    colors: &CssColorTable,
) -> Result<[PaintColor; BOX_SIDES], CssError> {
    let tokens = css_components(value, offset, BOX_SIDES)?;
    let colors = tokens
        .into_iter()
        .map(|token| parse_color(token, offset, colors))
        .collect::<Result<Vec<_>, _>>()?;
    let top = colors.first().copied().ok_or(CssError::Syntax { offset })?;
    let right = colors.get(Side::Right.index()).copied().unwrap_or(top);
    let bottom = colors.get(Side::Bottom.index()).copied().unwrap_or(top);
    let left = colors.get(Side::Left.index()).copied().unwrap_or(right);
    Ok([top, right, bottom, left])
}

fn border_width_value(value: &str, offset: usize) -> Result<CssBorderWidthValue, CssError> {
    border_length_value(value, offset, false)
}

fn border_length_value(
    value: &str,
    offset: usize,
    signed: bool,
) -> Result<CssBorderWidthValue, CssError> {
    let lower = value.to_ascii_lowercase();
    if lower == "inherit" {
        return Ok(CssBorderWidthValue::Inherit);
    }
    if matches!(lower.as_str(), "initial" | "unset") {
        return Ok(CssBorderWidthValue::Initial);
    }
    if css_is_calc(value) {
        let calc = parse_css_numeric(value, offset, CssNumberFlags::LENGTH)?;
        return Ok(CssBorderWidthValue::Length(CssBorderLength::Calc(calc)));
    }
    let units = ["rem", "px", "pt", "pc", "in", "cm", "mm", "em", "ex"];
    let unit = units.into_iter().find(|unit| lower.ends_with(*unit));
    let number = unit.map_or(lower.as_str(), |unit| &lower[..lower.len() - unit.len()]);
    let number = unitless_number(number, offset)?;
    if (!signed && number < 0.0) || number.abs() > f64::from(MAX_CSS_LENGTH) {
        return Err(CssError::Limit { offset });
    }
    let length = match unit {
        None | Some("px") => CssBorderLength::Pixels(number),
        Some("pt") => CssBorderLength::Points(number),
        Some("pc") => CssBorderLength::Picas(number),
        Some("in") => CssBorderLength::Inches(number),
        Some("cm") => CssBorderLength::Centimeters(number),
        Some("mm") => CssBorderLength::Millimeters(number),
        Some("em") => CssBorderLength::Em(number),
        Some("ex") => CssBorderLength::Ex(number),
        Some("rem") => CssBorderLength::Rem(number),
        _ => return Err(CssError::Unsupported { offset }),
    };
    Ok(CssBorderWidthValue::Length(length))
}

fn outline_color(
    value: &str,
    offset: usize,
    colors: &CssColorTable,
) -> Result<CssOutlineColorValue, CssError> {
    Ok(match value.to_ascii_lowercase().as_str() {
        "inherit" => CssOutlineColorValue::Inherit,
        "initial" | "unset" => CssOutlineColorValue::Initial,
        _ => CssOutlineColorValue::Color(parse_color(value, offset, colors)?),
    })
}

fn outline_radius(value: &str, offset: usize) -> Result<CssOutlineRadiusValue, CssError> {
    Ok(match value.to_ascii_lowercase().as_str() {
        "inherit" => CssOutlineRadiusValue::Inherit,
        "initial" | "unset" => CssOutlineRadiusValue::Initial,
        _ => CssOutlineRadiusValue::Radius(corner_radius(value, offset)?),
    })
}

fn outline_shorthand(
    value: &str,
    offset: usize,
    colors: &CssColorTable,
) -> Result<Declaration, CssError> {
    let lower = value.to_ascii_lowercase();
    if matches!(lower.as_str(), "inherit" | "initial" | "unset") {
        return Ok(Declaration::Outline {
            color: outline_color(value, offset, colors)?,
            width: border_width_value(value, offset)?,
            style: border_style_value(value, offset)?,
        });
    }
    let tokens = css_components(value, offset, OUTLINE_SHORTHAND_COMPONENTS)?;
    let mut color = None;
    let mut width = None;
    let mut style = None;
    for token in tokens {
        if matches!(
            token.to_ascii_lowercase().as_str(),
            "inherit" | "initial" | "unset"
        ) {
            return Err(CssError::Syntax { offset });
        }
        if style.is_none() {
            if let Ok(value) = border_style_value(token, offset) {
                style = Some(value);
                continue;
            }
        }
        if width.is_none() {
            if let Ok(value) = border_width_value(token, offset) {
                width = Some(value);
                continue;
            }
        }
        if color.is_none() {
            if let Ok(value) = outline_color(token, offset, colors) {
                color = Some(value);
                continue;
            }
        }
        return Err(CssError::Syntax { offset });
    }
    Ok(Declaration::Outline {
        color: color.unwrap_or(CssOutlineColorValue::Initial),
        width: width.unwrap_or(CssBorderWidthValue::Initial),
        style: style.unwrap_or(CssBorderStyleValue::Initial),
    })
}

fn border_style_value(value: &str, offset: usize) -> Result<CssBorderStyleValue, CssError> {
    Ok(match value.to_ascii_lowercase().as_str() {
        "inherit" => CssBorderStyleValue::Inherit,
        "initial" | "unset" => CssBorderStyleValue::Initial,
        name => CssBorderStyleValue::Style(match name {
            "none" => CssBorderStyle::None,
            "hidden" => CssBorderStyle::Hidden,
            "solid" => CssBorderStyle::Solid,
            "dotted" => CssBorderStyle::Dotted,
            "dashed" => CssBorderStyle::Dashed,
            "double" => CssBorderStyle::Double,
            "groove" => CssBorderStyle::Groove,
            "ridge" => CssBorderStyle::Ridge,
            "inset" => CssBorderStyle::Inset,
            "outset" => CssBorderStyle::Outset,
            _ => return Err(CssError::Unsupported { offset }),
        }),
    })
}

fn border_side_values<T: Copy>(
    value: &str,
    offset: usize,
    parse: fn(&str, usize) -> Result<T, CssError>,
) -> Result<[T; BOX_SIDES], CssError> {
    let tokens = css_components(value, offset, BOX_SIDES)?;
    border_side_tokens(&tokens, offset, parse)
}

fn border_side_tokens<T: Copy>(
    tokens: &[&str],
    offset: usize,
    parse: fn(&str, usize) -> Result<T, CssError>,
) -> Result<[T; BOX_SIDES], CssError> {
    if tokens.len() > BOX_SIDES {
        return Err(CssError::Syntax { offset });
    }
    if tokens.len() > 1
        && tokens.iter().any(|token| {
            token.eq_ignore_ascii_case("inherit")
                || token.eq_ignore_ascii_case("initial")
                || token.eq_ignore_ascii_case("unset")
        })
    {
        return Err(CssError::Syntax { offset });
    }
    let first = tokens.first().ok_or(CssError::Syntax { offset })?;
    let top = parse(first, offset)?;
    let mut values = [top; BOX_SIDES];
    for (index, token) in tokens.iter().enumerate().skip(1) {
        values[index] = parse(token, offset)?;
    }
    if tokens.len() < BOX_SIDES {
        values[Side::Left.index()] = values[Side::Right.index()];
    }
    Ok(values)
}

fn border_image_value<T>(
    value: &str,
    offset: usize,
    parse: impl FnOnce(&str, usize) -> Result<T, CssError>,
) -> Result<CssBorderImageValue<T>, CssError> {
    Ok(match value.to_ascii_lowercase().as_str() {
        "inherit" => CssBorderImageValue::Inherit,
        "initial" | "unset" => CssBorderImageValue::Initial,
        _ => CssBorderImageValue::Value(parse(value, offset)?),
    })
}

fn border_image_number(value: &str, offset: usize) -> Result<f64, CssError> {
    let number = unitless_number(value, offset)?;
    if number < 0.0 || number > f64::from(MAX_CSS_LENGTH) {
        return Err(CssError::Limit { offset });
    }
    Ok(number)
}

// Border-image and icon sources: "none" or any GTK3 image, stored in the sheet's image table.
fn parse_image_source(
    value: &str,
    offset: usize,
    tables: &mut CssValueTables,
    base: Option<&Arc<str>>,
) -> Result<Option<CssImageSpecId>, CssError> {
    if value.trim().eq_ignore_ascii_case("none") {
        return Ok(None);
    }
    let image = crate::css_image::parse_css_image(value, offset, tables, base)?;
    Ok(Some(tables.push_image(image)))
}

fn border_image_slice(value: &str, offset: usize) -> Result<CssBorderImageSlice, CssError> {
    Ok(if let Some(percent) = value.strip_suffix('%') {
        CssBorderImageSlice::Percent(border_image_number(percent, offset)?)
    } else {
        CssBorderImageSlice::Pixels(border_image_number(value, offset)?)
    })
}

fn border_image_slices(value: &str, offset: usize) -> Result<CssBorderImageSlices, CssError> {
    let tokens = css_components(value, offset, BORDER_IMAGE_SLICE_COMPONENTS)?;
    border_image_slice_tokens(&tokens, offset)
}

fn border_image_slice_tokens(
    tokens: &[&str],
    offset: usize,
) -> Result<CssBorderImageSlices, CssError> {
    let leading_fill = tokens
        .first()
        .is_some_and(|token| token.eq_ignore_ascii_case("fill"));
    let trailing_fill = tokens
        .last()
        .is_some_and(|token| token.eq_ignore_ascii_case("fill"));
    if leading_fill && trailing_fill {
        return Err(CssError::Syntax { offset });
    }
    let start = usize::from(leading_fill);
    let end = tokens.len() - usize::from(trailing_fill);
    let sides = border_side_tokens(&tokens[start..end], offset, border_image_slice)?;
    Ok(CssBorderImageSlices {
        sides,
        fill: leading_fill || trailing_fill,
    })
}

fn border_image_width(value: &str, offset: usize) -> Result<CssBorderImageWidthValue, CssError> {
    if let Some(percent) = value.strip_suffix('%') {
        return Ok(CssBorderImageWidthValue::Percent(border_image_number(
            percent, offset,
        )?));
    }
    if unitless_number(value, offset).is_ok() {
        return Ok(CssBorderImageWidthValue::Multiplier(border_image_number(
            value, offset,
        )?));
    }
    match border_width_value(value, offset)? {
        CssBorderWidthValue::Length(length) => Ok(CssBorderImageWidthValue::Length(length)),
        _ => Err(CssError::Syntax { offset }),
    }
}

fn border_image_widths(
    value: &str,
    offset: usize,
) -> Result<[CssBorderImageWidthValue; BOX_SIDES], CssError> {
    border_side_values(value, offset, border_image_width)
}

fn border_image_repeat(
    value: &str,
    offset: usize,
) -> Result<[CssBorderImageRepeat; CSS_BORDER_IMAGE_AXES], CssError> {
    let tokens = css_components(value, offset, CSS_BORDER_IMAGE_AXES)?;
    border_image_repeat_tokens(&tokens, offset)
}

fn border_image_repeat_style(value: &str) -> Option<CssBorderImageRepeat> {
    Some(match value.to_ascii_lowercase().as_str() {
        "stretch" => CssBorderImageRepeat::Stretch,
        "repeat" => CssBorderImageRepeat::Repeat,
        "round" => CssBorderImageRepeat::Round,
        "space" => CssBorderImageRepeat::Space,
        _ => return None,
    })
}

fn border_image_repeat_tokens(
    tokens: &[&str],
    offset: usize,
) -> Result<[CssBorderImageRepeat; CSS_BORDER_IMAGE_AXES], CssError> {
    let mut repeat = [CssBorderImageRepeat::Stretch; CSS_BORDER_IMAGE_AXES];
    if tokens.is_empty() || tokens.len() > CSS_BORDER_IMAGE_AXES {
        return Err(CssError::Syntax { offset });
    }
    for (target, token) in repeat.iter_mut().zip(tokens.iter()) {
        *target = border_image_repeat_style(token).ok_or(CssError::Syntax { offset })?;
    }
    if tokens.len() == 1 {
        repeat[1] = repeat[0];
    }
    Ok(repeat)
}

fn border_image_shorthand(
    value: &str,
    offset: usize,
    tables: &mut CssValueTables,
    base: Option<&Arc<str>>,
) -> Result<CssBorderImageDeclaration, CssError> {
    fn keyword<T>(inherit: bool) -> CssBorderImageValue<T> {
        if inherit {
            CssBorderImageValue::Inherit
        } else {
            CssBorderImageValue::Initial
        }
    }
    let inherit = match value.to_ascii_lowercase().as_str() {
        "inherit" => Some(true),
        "initial" | "unset" => Some(false),
        _ => None,
    };
    if let Some(inherit) = inherit {
        return Ok(CssBorderImageDeclaration {
            source: keyword(inherit),
            slices: keyword(inherit),
            widths: keyword(inherit),
            repeat: keyword(inherit),
        });
    }
    let tokens = css_separated_components(value, offset, BORDER_IMAGE_SHORTHAND_COMPONENTS, true)?;
    if tokens.is_empty() {
        return Err(CssError::Syntax { offset });
    }
    let mut source = None;
    let mut slices = None;
    let mut widths = None;
    let mut repeat = None;
    let mut index = 0;
    while let Some(token) = tokens.get(index) {
        if source.is_none() && (token.eq_ignore_ascii_case("none") || token.contains('(')) {
            source = Some(parse_image_source(token, offset, tables, base)?);
            index += 1;
        } else if repeat.is_none() && border_image_repeat_style(token).is_some() {
            let start = index;
            index += 1;
            if tokens
                .get(index)
                .is_some_and(|token| border_image_repeat_style(token).is_some())
            {
                index += 1;
            }
            repeat = Some(border_image_repeat_tokens(&tokens[start..index], offset)?);
        } else if slices.is_none() {
            let start = index;
            if token.eq_ignore_ascii_case("fill") {
                index += 1;
            }
            let number_start = index;
            while index - number_start < BOX_SIDES
                && tokens
                    .get(index)
                    .is_some_and(|token| border_image_slice(token, offset).is_ok())
            {
                index += 1;
            }
            if tokens
                .get(index)
                .is_some_and(|token| token.eq_ignore_ascii_case("fill"))
            {
                index += 1;
            }
            slices = Some(border_image_slice_tokens(&tokens[start..index], offset)?);
            if tokens.get(index).is_some_and(|token| *token == "/") {
                index += 1;
                let start = index;
                while index - start < BOX_SIDES
                    && tokens
                        .get(index)
                        .is_some_and(|token| border_image_width(token, offset).is_ok())
                {
                    index += 1;
                }
                widths = Some(border_side_tokens(
                    &tokens[start..index],
                    offset,
                    border_image_width,
                )?);
            }
        } else {
            return Err(CssError::Syntax { offset });
        }
    }
    Ok(CssBorderImageDeclaration {
        source: source.map_or(CssBorderImageValue::Initial, CssBorderImageValue::Value),
        slices: slices.map_or(CssBorderImageValue::Initial, CssBorderImageValue::Value),
        widths: widths.map_or(CssBorderImageValue::Initial, CssBorderImageValue::Value),
        repeat: repeat.map_or(CssBorderImageValue::Initial, CssBorderImageValue::Value),
    })
}

fn declaration(
    property: &str,
    value: &str,
    property_offset: usize,
    value_offset: usize,
    tables: &mut CssValueTables,
    base: Option<&Arc<str>>,
) -> Result<Declaration, CssError> {
    let value = value.trim();
    Ok(match property {
        "-gtk-icon-source" => {
            let source = if value.eq_ignore_ascii_case("inherit") {
                CssIconSourceValue::Inherit
            } else if ["builtin", "initial", "unset"]
                .iter()
                .any(|keyword| value.eq_ignore_ascii_case(keyword))
            {
                CssIconSourceValue::Builtin
            } else {
                match parse_image_source(value, value_offset, tables, base)? {
                    None => CssIconSourceValue::None,
                    Some(id) => CssIconSourceValue::Image(id),
                }
            };
            tables.icon_sources.push(source);
            Declaration::IconSource(CssIconSourceId(tables.icon_sources.len() - 1))
        }
        "-gtk-icon-transform" => {
            let transform = icon_transform_value(value, value_offset)?;
            tables.icon_transforms.push(transform);
            Declaration::IconTransform(CssIconTransformId(tables.icon_transforms.len() - 1))
        }
        "font-family" | "font-style" | "font-variant" | "font-weight" | "font-stretch" => {
            let font = parse_font_property(property, value, value_offset)?;
            tables.font_values.push(font);
            Declaration::Font(CssFontValueId(tables.font_values.len() - 1))
        }
        "-gtk-key-bindings" | "gtk-key-bindings" => {
            let names = parse_binding_names(value, value_offset)?;
            tables.binding_values.push(names);
            Declaration::KeyBindings(CssBindingValueId(tables.binding_values.len() - 1))
        }
        "-gtk-icon-shadow" | "icon-shadow" | "box-shadow" | "text-shadow" => {
            let kind = if property == "box-shadow" {
                CssShadowKind::Box
            } else {
                CssShadowKind::Icon
            };
            tables
                .shadow_values
                .push(parse_shadows(value, value_offset, kind, &tables.colors)?);
            let id = CssShadowValueId(tables.shadow_values.len() - 1);
            if kind == CssShadowKind::Box {
                Declaration::BoxShadow(id)
            } else if property == "text-shadow" {
                Declaration::TextShadow(id)
            } else {
                Declaration::IconShadow(id)
            }
        }
        "opacity" => Declaration::Opacity(opacity_number(value, value_offset)?),
        "-gtk-dpi" => Declaration::Dpi(dpi_number(value, value_offset)?),
        "color" => Declaration::Color(parse_color(value, value_offset, &tables.colors)?),
        "caret-color" | "-gtk-secondary-caret-color" => Declaration::CaretColor {
            secondary: property == "-gtk-secondary-caret-color",
            value: parse_color(value, value_offset, &tables.colors)?,
        },
        "background-color" => {
            Declaration::Background(parse_color(value, value_offset, &tables.colors)?)
        }
        "background-image" => {
            let value =
                crate::css_image::parse_background_image(value, value_offset, tables, base)?;
            tables.background_images.push(value);
            Declaration::BackgroundImage(CssBackgroundImageId(tables.background_images.len() - 1))
        }
        "border-image" => {
            Declaration::BorderImage(border_image_shorthand(value, value_offset, tables, base)?)
        }
        "border-image-source" => Declaration::BorderImageSource(border_image_value(
            value,
            value_offset,
            |value, offset| parse_image_source(value, offset, tables, base),
        )?),
        "border-image-slice" => Declaration::BorderImageSlice(border_image_value(
            value,
            value_offset,
            border_image_slices,
        )?),
        "border-image-width" => Declaration::BorderImageWidth(border_image_value(
            value,
            value_offset,
            border_image_widths,
        )?),
        "border-image-repeat" => Declaration::BorderImageRepeat(border_image_value(
            value,
            value_offset,
            border_image_repeat,
        )?),
        "outline-radius" | "-gtk-outline-radius" => {
            let radii = match value.to_ascii_lowercase().as_str() {
                "inherit" => [CssOutlineRadiusValue::Inherit; CORNER_COUNT],
                "initial" | "unset" => [CssOutlineRadiusValue::Initial; CORNER_COUNT],
                _ => border_radii(value, value_offset)?
                    .corners()
                    .map(CssOutlineRadiusValue::Radius),
            };
            Declaration::OutlineRadii(radii)
        }
        "outline" => outline_shorthand(value, value_offset, &tables.colors)?,
        "outline-color" => {
            Declaration::OutlineColor(outline_color(value, value_offset, &tables.colors)?)
        }
        "outline-width" => Declaration::OutlineWidth(border_width_value(value, value_offset)?),
        "outline-offset" => {
            Declaration::OutlineOffset(border_length_value(value, value_offset, true)?)
        }
        "outline-style" => Declaration::OutlineStyle(border_style_value(value, value_offset)?),
        "-gtk-outline-top-left-radius" | "outline-top-left-radius" => {
            Declaration::OutlineCornerRadius(Corner::TopLeft, outline_radius(value, value_offset)?)
        }
        "-gtk-outline-top-right-radius" | "outline-top-right-radius" => {
            Declaration::OutlineCornerRadius(Corner::TopRight, outline_radius(value, value_offset)?)
        }
        "-gtk-outline-bottom-right-radius" | "outline-bottom-right-radius" => {
            Declaration::OutlineCornerRadius(
                Corner::BottomRight,
                outline_radius(value, value_offset)?,
            )
        }
        "-gtk-outline-bottom-left-radius" | "outline-bottom-left-radius" => {
            Declaration::OutlineCornerRadius(
                Corner::BottomLeft,
                outline_radius(value, value_offset)?,
            )
        }
        "border-color" => Declaration::Border(border_colors(value, value_offset, &tables.colors)?),
        "border-top-color" => {
            Declaration::BorderSide(Side::Top, parse_color(value, value_offset, &tables.colors)?)
        }
        "border-right-color" => Declaration::BorderSide(
            Side::Right,
            parse_color(value, value_offset, &tables.colors)?,
        ),
        "border-bottom-color" => Declaration::BorderSide(
            Side::Bottom,
            parse_color(value, value_offset, &tables.colors)?,
        ),
        "border-left-color" => Declaration::BorderSide(
            Side::Left,
            parse_color(value, value_offset, &tables.colors)?,
        ),
        "border-width" => {
            Declaration::BorderWidth(border_side_values(value, value_offset, border_width_value)?)
        }
        "border-top-width" => {
            Declaration::BorderWidthSide(Side::Top, border_width_value(value, value_offset)?)
        }
        "border-right-width" => {
            Declaration::BorderWidthSide(Side::Right, border_width_value(value, value_offset)?)
        }
        "border-bottom-width" => {
            Declaration::BorderWidthSide(Side::Bottom, border_width_value(value, value_offset)?)
        }
        "border-left-width" => {
            Declaration::BorderWidthSide(Side::Left, border_width_value(value, value_offset)?)
        }
        "border-style" => {
            Declaration::BorderStyle(border_side_values(value, value_offset, border_style_value)?)
        }
        "border-top-style" => {
            Declaration::BorderStyleSide(Side::Top, border_style_value(value, value_offset)?)
        }
        "border-right-style" => {
            Declaration::BorderStyleSide(Side::Right, border_style_value(value, value_offset)?)
        }
        "border-bottom-style" => {
            Declaration::BorderStyleSide(Side::Bottom, border_style_value(value, value_offset)?)
        }
        "border-left-style" => {
            Declaration::BorderStyleSide(Side::Left, border_style_value(value, value_offset)?)
        }
        "border-radius" => Declaration::BorderRadius(border_radii(value, value_offset)?),
        "border-top-left-radius" => {
            Declaration::CornerRadius(Corner::TopLeft, corner_radius(value, value_offset)?)
        }
        "border-top-right-radius" => {
            Declaration::CornerRadius(Corner::TopRight, corner_radius(value, value_offset)?)
        }
        "border-bottom-right-radius" => {
            Declaration::CornerRadius(Corner::BottomRight, corner_radius(value, value_offset)?)
        }
        "border-bottom-left-radius" => {
            Declaration::CornerRadius(Corner::BottomLeft, corner_radius(value, value_offset)?)
        }
        "min-width" => Declaration::MinWidth(box_length(value, value_offset, false)?),
        "min-height" => Declaration::MinHeight(box_length(value, value_offset, false)?),
        "padding" => Declaration::Padding(box_lengths(value, value_offset, false)?),
        "padding-top" => {
            Declaration::PaddingSide(Side::Top, box_length(value, value_offset, false)?)
        }
        "padding-right" => {
            Declaration::PaddingSide(Side::Right, box_length(value, value_offset, false)?)
        }
        "padding-bottom" => {
            Declaration::PaddingSide(Side::Bottom, box_length(value, value_offset, false)?)
        }
        "padding-left" => {
            Declaration::PaddingSide(Side::Left, box_length(value, value_offset, false)?)
        }
        "margin" => Declaration::Margin(box_lengths(value, value_offset, true)?),
        "margin-top" => Declaration::MarginSide(Side::Top, box_length(value, value_offset, true)?),
        "margin-right" => {
            Declaration::MarginSide(Side::Right, box_length(value, value_offset, true)?)
        }
        "margin-bottom" => {
            Declaration::MarginSide(Side::Bottom, box_length(value, value_offset, true)?)
        }
        "margin-left" => {
            Declaration::MarginSide(Side::Left, box_length(value, value_offset, true)?)
        }
        "-gtk-icon-effect" | "-gtk-image-effect" => {
            let effect = match value.to_ascii_lowercase().as_str() {
                "none" | "initial" => Some(CssIconEffect::None),
                "highlight" => Some(CssIconEffect::Highlight),
                "dim" => Some(CssIconEffect::Dim),
                "inherit" | "unset" => None,
                _ => {
                    return Err(CssError::Unsupported {
                        offset: value_offset,
                    });
                }
            };
            Declaration::IconEffect(effect)
        }
        "font-size" => Declaration::FontSize(font_size_value(value.trim(), value_offset)?),
        _ => {
            return Err(CssError::UnknownProperty {
                offset: property_offset,
            });
        }
    })
}

fn parse_binding_names(value: &str, offset: usize) -> Result<CssBindingValue, CssError> {
    if value.eq_ignore_ascii_case("inherit") {
        return Ok(CssBindingValue::Inherit);
    }
    if value.eq_ignore_ascii_case("initial") || value.eq_ignore_ascii_case("unset") {
        return Ok(CssBindingValue::Names(Vec::new()));
    }
    let mut names = Vec::new();
    let mut position = 0;
    for part in value.split(',') {
        let name = part.trim();
        let start = offset
            .saturating_add(position)
            .saturating_add(part.len() - part.trim_start().len());
        validate_identifier(name, start)?;
        if !name.eq_ignore_ascii_case("none") {
            names.push(name.to_owned());
        }
        position = position.saturating_add(part.len()).saturating_add(1);
    }
    Ok(CssBindingValue::Names(names))
}

fn radius_length(value: &str, offset: usize) -> Result<CssRadiusLength, CssError> {
    let unit =
        value.trim_start_matches(|c: char| c.is_ascii_digit() || matches!(c, '.' | '+' | '-'));
    if css_is_calc(value) || !unit.is_empty() && unit != "%" && !unit.eq_ignore_ascii_case("px") {
        let calc = parse_css_numeric(value, offset, CssNumberFlags::LENGTH_PERCENT)?;
        if calc.is_negative_literal() {
            return Err(CssError::Limit { offset });
        }
        return Ok(CssRadiusLength::Calc(calc));
    }
    let (number, percent) = if let Some(number) = value.strip_suffix('%') {
        (number, true)
    } else {
        (value.strip_suffix("px").unwrap_or(value), false)
    };
    if number
        .bytes()
        .any(|byte| byte.is_ascii_alphabetic() || byte == b'(')
    {
        return Err(CssError::Unsupported { offset });
    }
    let number = decimal_number(number, offset)?;
    if number < 0.0 || number > f64::from(MAX_CSS_LENGTH) {
        return Err(CssError::Limit { offset });
    }
    Ok(if percent {
        CssRadiusLength::Percent(number)
    } else {
        CssRadiusLength::Pixels(number)
    })
}

fn corner_radius(value: &str, offset: usize) -> Result<CssCornerRadius, CssError> {
    let mut words = value.split_ascii_whitespace();
    let x = radius_length(words.next().ok_or(CssError::Syntax { offset })?, offset)?;
    let y = words
        .next()
        .map(|word| radius_length(word, offset))
        .transpose()?
        .unwrap_or(x);
    if words.next().is_some() {
        return Err(CssError::Syntax { offset });
    }
    Ok(CssCornerRadius { x, y })
}

fn radius_axis(value: &str, offset: usize) -> Result<[CssRadiusLength; CORNER_COUNT], CssError> {
    let mut lengths = [CssRadiusLength::Pixels(0.0); CORNER_COUNT];
    let mut count = 0;
    for word in value.split_ascii_whitespace() {
        if count == CORNER_COUNT {
            return Err(CssError::Syntax { offset });
        }
        lengths[count] = radius_length(word, offset)?;
        count += 1;
    }
    Ok(match count {
        1 => [lengths[0]; CORNER_COUNT],
        2 => [lengths[0], lengths[1], lengths[0], lengths[1]],
        3 => [lengths[0], lengths[1], lengths[2], lengths[1]],
        4 => lengths,
        _ => return Err(CssError::Syntax { offset }),
    })
}

fn border_radii(value: &str, offset: usize) -> Result<CssBorderRadii, CssError> {
    let (horizontal, vertical) = match value.split_once('/') {
        Some((horizontal, vertical)) => {
            if vertical.contains('/') {
                return Err(CssError::Syntax { offset });
            }
            (
                radius_axis(horizontal, offset)?,
                radius_axis(vertical, offset)?,
            )
        }
        None => {
            let horizontal = radius_axis(value, offset)?;
            (horizontal, horizontal)
        }
    };
    let corner = |corner: Corner| CssCornerRadius {
        x: horizontal[corner.index()],
        y: vertical[corner.index()],
    };
    Ok(CssBorderRadii {
        top_left: corner(Corner::TopLeft),
        top_right: corner(Corner::TopRight),
        bottom_right: corner(Corner::BottomRight),
        bottom_left: corner(Corner::BottomLeft),
    })
}

// GTK box lengths: any length unit, unitless numbers as pixels; only margins may be negative.
fn box_length(value: &str, offset: usize, signed: bool) -> Result<CssBorderLength, CssError> {
    match border_length_value(value.trim(), offset, signed)? {
        CssBorderWidthValue::Length(length) => Ok(length),
        _ => Err(CssError::Unsupported { offset }),
    }
}

fn box_lengths(
    value: &str,
    offset: usize,
    signed: bool,
) -> Result<[CssBorderLength; BOX_SIDES], CssError> {
    let mut lengths = [CssBorderLength::Pixels(0.0); BOX_SIDES];
    let mut count = 0;
    for word in value.split_ascii_whitespace() {
        if count == BOX_SIDES {
            return Err(CssError::Syntax { offset });
        }
        lengths[count] = box_length(word, offset, signed)?;
        count += 1;
    }
    Ok(match count {
        1 => [lengths[0]; BOX_SIDES],
        2 => [lengths[0], lengths[1], lengths[0], lengths[1]],
        3 => [lengths[0], lengths[1], lengths[2], lengths[1]],
        4 => lengths,
        _ => return Err(CssError::Syntax { offset }),
    })
}

pub(crate) fn parse_color(
    value: &str,
    offset: usize,
    colors: &CssColorTable,
) -> Result<PaintColor, CssError> {
    Ok(colors.intern(parse_color_expr(value, offset)?))
}

fn parse_literal_color(value: &str, offset: usize) -> Result<PaintColor, CssError> {
    if value.eq_ignore_ascii_case("currentcolor") {
        return Ok(PaintColor::Current);
    }
    if value
        .get(.."rgb".len())
        .is_some_and(|name| name.eq_ignore_ascii_case("rgb"))
    {
        let color = ProfiledColor::parse_rgb_function(value, RgbProfile::Srgb)
            .map_err(|_| CssError::Syntax { offset })?;
        return Ok(PaintColor::Fixed(color));
    }
    let pixel = if let Some(hex) = value.strip_prefix('#') {
        if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(CssError::Syntax { offset });
        }
        let nibble = |index: usize| hex.as_bytes()[index].to_ascii_lowercase();
        let digit = |index| {
            char::from(nibble(index))
                .to_digit(HEX_RADIX)
                .expect("checked hexadecimal") as u8
        };
        let pair = |index| (digit(index) << HEX_NIBBLE_BITS) | digit(index + 1);
        match hex.len() {
            3 => RgbaPixel::new(
                digit(0) * SHORT_HEX_EXPANSION,
                digit(1) * SHORT_HEX_EXPANSION,
                digit(2) * SHORT_HEX_EXPANSION,
                u8::MAX,
            ),
            4 => RgbaPixel::new(
                digit(0) * SHORT_HEX_EXPANSION,
                digit(1) * SHORT_HEX_EXPANSION,
                digit(2) * SHORT_HEX_EXPANSION,
                digit(3) * SHORT_HEX_EXPANSION,
            ),
            6 => RgbaPixel::new(pair(0), pair(2), pair(4), u8::MAX),
            8 => RgbaPixel::new(pair(0), pair(2), pair(4), pair(6)),
            _ => return Err(CssError::Syntax { offset }),
        }
    } else if value.eq_ignore_ascii_case("transparent") {
        RgbaPixel::TRANSPARENT
    } else if value.eq_ignore_ascii_case("black") {
        RgbaPixel::BLACK
    } else if value.eq_ignore_ascii_case("white") {
        RgbaPixel::WHITE
    } else if value.eq_ignore_ascii_case("red") {
        RgbaPixel::new(u8::MAX, 0, 0, u8::MAX)
    } else if value.eq_ignore_ascii_case("green") {
        RgbaPixel::new(0, CSS_GREEN_CHANNEL, 0, u8::MAX)
    } else if value.eq_ignore_ascii_case("blue") {
        RgbaPixel::new(0, 0, u8::MAX, u8::MAX)
    } else {
        return Err(CssError::Unsupported { offset });
    };
    Ok(PaintColor::Fixed(ProfiledColor::from_pixel(
        pixel,
        RgbProfile::Srgb,
    )))
}

#[derive(Clone, Debug)]
pub struct CssParsingError {
    pub revision: u64,
    pub section: CssSection,
    pub error: CssError,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CssProviderError {
    Css(CssError),
    Io(String),
    UnsupportedResource,
    StaleImage,
    InvalidName,
}

impl fmt::Display for CssProviderError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "CSS provider: {self:?}")
    }
}

impl Error for CssProviderError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Css(error) => Some(error),
            _ => None,
        }
    }
}

pub(crate) fn css_image_load_error(url: &CssImageUrl, error: &dyn fmt::Display) -> CssError {
    CssError::ImageLoad {
        url: url.url.clone(),
        base: url.base.clone(),
        message: error.to_string(),
    }
}

pub trait CssProviderClass {
    fn parsing_error(&self, provider: &CssProvider, error: &CssParsingError) {
        if provider.0.parsing_error.is_empty() {
            *provider.0.unhandled_error.borrow_mut() = Some(error.clone());
        }
    }
}

struct DefaultCssProviderClass;

impl CssProviderClass for DefaultCssProviderClass {}

#[derive(Clone, Debug)]
pub struct CssProviderChange {
    pub revision: u64,
    pub stylesheet: Arc<CssStylesheet>,
}

struct CssProviderState {
    revision: u64,
    source: String,
    stylesheet: Arc<CssStylesheet>,
}

struct CssProviderInner {
    state: RefCell<CssProviderState>,
    class: Rc<dyn CssProviderClass>,
    parsing_error: crate::signal::Signal<CssParsingError>,
    changed: crate::signal::Signal<CssProviderChange>,
    unhandled_error: RefCell<Option<CssParsingError>>,
    bindings: RefCell<Option<crate::accelerator::BindingRegistry>>,
    theme_directory: RefCell<Option<std::path::PathBuf>>,
}

// Reloads publish immutable rules before callbacks; observers run after parse-error delivery and
// read current source on reentry. Each admission can use its own priority view of the same rules.
#[derive(Clone)]
pub struct CssProvider(Rc<CssProviderInner>);

#[derive(Clone)]
pub struct WeakCssProvider(std::rc::Weak<CssProviderInner>);

impl WeakCssProvider {
    pub fn upgrade(&self) -> Option<CssProvider> {
        self.0.upgrade().map(CssProvider)
    }
}

impl Default for CssProvider {
    fn default() -> Self {
        Self::new()
    }
}

fn empty_stylesheet(priority: u32) -> CssStylesheet {
    CssStylesheet::parse("", priority).expect("empty CSS")
}

impl CssProvider {
    pub(crate) fn owns_image(&self, reference: CssImageReference) -> bool {
        let state = self.0.state.borrow();
        state.stylesheet.image_url(reference).is_some()
    }

    /// Reports a failed image load through parsing-error delivery; the image must still belong
    /// to the given revision.
    pub(crate) fn report_image_error(
        &self,
        reference: CssImageReference,
        revision: u64,
        error: CssError,
    ) -> Result<(), CssProviderError> {
        let section = {
            let state = self.0.state.borrow();
            if state.revision != revision {
                return Err(CssProviderError::StaleImage);
            }
            state
                .stylesheet
                .image_url_section(reference)
                .ok_or(CssProviderError::StaleImage)?
        };
        self.report_error(&CssParsingError {
            revision,
            section,
            error,
        });
        Ok(())
    }

    pub fn new() -> Self {
        Self::with_class(Rc::new(DefaultCssProviderClass))
    }

    pub fn with_class(class: Rc<dyn CssProviderClass>) -> Self {
        Self(Rc::new(CssProviderInner {
            state: RefCell::new(CssProviderState {
                revision: 0,
                source: String::new(),
                stylesheet: Arc::new(empty_stylesheet(0)),
            }),
            class,
            parsing_error: crate::signal::Signal::new(),
            changed: crate::signal::Signal::new(),
            unhandled_error: RefCell::new(None),
            bindings: RefCell::new(None),
            theme_directory: RefCell::new(None),
        }))
    }

    pub fn same_provider(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    pub fn downgrade(&self) -> WeakCssProvider {
        WeakCssProvider(Rc::downgrade(&self.0))
    }

    pub fn connect_changed(
        &self,
        callback: impl Fn(&CssProviderChange) + 'static,
    ) -> crate::signal::HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, handler: crate::signal::HandlerId) -> bool {
        self.0.changed.disconnect(handler)
    }

    fn emit_changed(&self) {
        let change = {
            let state = self.0.state.borrow();
            CssProviderChange {
                revision: state.revision,
                stylesheet: state.stylesheet.clone(),
            }
        };
        self.0.changed.emit(&change);
    }

    pub fn revision(&self) -> u64 {
        self.0.state.borrow().revision
    }

    pub fn stylesheet(&self) -> Arc<CssStylesheet> {
        self.0.state.borrow().stylesheet.clone()
    }

    pub fn to_string(&self) -> String {
        self.0.state.borrow().source.clone()
    }

    pub fn take_unhandled_error(&self) -> Option<CssParsingError> {
        self.0.unhandled_error.borrow_mut().take()
    }

    pub fn connect_parsing_error(
        &self,
        callback: impl Fn(&CssParsingError) + 'static,
    ) -> crate::signal::HandlerId {
        self.0.parsing_error.connect(callback)
    }

    pub fn disconnect_parsing_error(&self, handler: crate::signal::HandlerId) -> bool {
        self.0.parsing_error.disconnect(handler)
    }

    fn publish(&self, source: String, stylesheet: CssStylesheet) -> u64 {
        let mut state = self.0.state.borrow_mut();
        state.revision += 1;
        state.source = source;
        state.stylesheet = Arc::new(stylesheet);
        state.revision
    }

    // Signal handlers run before the class handler, as for GtkCssProvider::parsing-error.
    fn report_error(&self, error: &CssParsingError) {
        self.0.parsing_error.emit(error);
        let class = self.0.class.clone();
        class.parsing_error(self, error);
    }

    /// gtk_css_provider_load_from_data with a GError: every error is emitted through
    /// parsing-error, then a failed load resets the provider (GTK backwards compatibility).
    pub fn load_from_data(&self, source: &str, priority: u32) -> Result<(), CssProviderError> {
        self.load_source(source, priority, None, None, true)
    }

    /// gtk_css_provider_load_from_data without a GError: errors are only emitted and every
    /// valid statement stays loaded.
    pub fn load_from_data_keeping_valid(&self, source: &str, priority: u32) {
        let _ = self.load_source(source, priority, None, None, false);
    }

    /// Installs later @binding-set blocks into this registry, as GTK installs them globally.
    pub fn set_binding_registry(&self, registry: Option<&crate::accelerator::BindingRegistry>) {
        *self.0.bindings.borrow_mut() = registry.cloned();
    }

    /// Directory of the theme stylesheet loaded by CssProviders::get_named, if any.
    pub fn theme_directory(&self) -> Option<std::path::PathBuf> {
        self.0.theme_directory.borrow().clone()
    }

    fn load_source(
        &self,
        source: &str,
        priority: u32,
        file: Option<&str>,
        resources: Option<&crate::resource_registry::BuilderResources>,
        propagate: bool,
    ) -> Result<(), CssProviderError> {
        let mut loader = |url: &str, base: Option<&str>| css_import_source(url, base, resources);
        let (stylesheet, mut issues) =
            CssStylesheet::parse_recovering(source, priority, file, Some(&mut loader));
        issues.extend(self.install_binding_sets(&stylesheet));
        let revision = self.publish(source.to_owned(), stylesheet);
        *self.0.theme_directory.borrow_mut() = None;
        for issue in &issues {
            issue.section.set_emitting(true);
            self.report_error(&CssParsingError {
                revision,
                section: issue.section.clone(),
                error: issue.error.clone(),
            });
            issue.section.set_emitting(false);
        }
        let first = issues.into_iter().next().filter(|_| propagate);
        if first.is_some() {
            self.publish(String::new(), empty_stylesheet(priority));
        }
        self.emit_changed();
        match first {
            Some(issue) => Err(CssProviderError::Css(issue.error)),
            None => Ok(()),
        }
    }

    // GTK reports a failed statement as a syntax error of its binding-set section.
    fn install_binding_sets(&self, stylesheet: &CssStylesheet) -> Vec<CssParseIssue> {
        let Some(registry) = self.0.bindings.borrow().clone() else {
            return Vec::new();
        };
        let mut issues = Vec::new();
        for definition in stylesheet.binding_sets() {
            let set = match registry.find(&definition.name) {
                Some(set) => set,
                None => match registry.new_set(&definition.name) {
                    Ok(set) => set,
                    Err(_) => continue,
                },
            };
            for (statement, section) in &definition.statements {
                if set.add_signal_from_string(statement).is_err() {
                    issues.push(CssParseIssue {
                        section: section.clone(),
                        error: CssError::BindingSet {
                            name: definition.name.clone(),
                        },
                    });
                }
            }
        }
        issues
    }

    /// gtk_css_provider_load_from_resource from the registered resources; errors are only
    /// emitted and valid rules stay, a missing or non-UTF-8 resource is an empty failed document.
    pub fn load_from_resource(&self, path: &str, priority: u32) -> Result<(), CssProviderError> {
        let registry = crate::resource_registry::ResourceRegistry::get_default();
        let source = registry
            .lookup_data(path)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok());
        self.load_resource_source(path, source, priority, None)
    }

    /// load_from_resource from an explicit bundle ahead of the registered resources; resource
    /// imports of the stylesheet search the bundle first too.
    pub fn load_from_resource_bundle(
        &self,
        resources: &crate::resource_registry::BuilderResources,
        path: &str,
        priority: u32,
    ) -> Result<(), CssProviderError> {
        let source = resources.get(path).map(|source| source.to_string());
        self.load_resource_source(path, source, priority, Some(resources))
    }

    fn load_resource_source(
        &self,
        path: &str,
        source: Option<String>,
        priority: u32,
        bundle: Option<&crate::resource_registry::BuilderResources>,
    ) -> Result<(), CssProviderError> {
        let origin = match crate::file_chooser::encode_uri_path(path.as_bytes()) {
            Ok(escaped) => format!(
                "{CSS_RESOURCE_URI_PREFIX}/{}",
                escaped.trim_start_matches('/')
            ),
            Err(error) => {
                return self.failed_load(CssProviderError::Io(error.to_string()), priority, None);
            }
        };
        let Some(source) = source else {
            return self.failed_load(
                CssProviderError::UnsupportedResource,
                priority,
                Some(&origin),
            );
        };
        let _ = self.load_source(&source, priority, Some(&origin), bundle, false);
        Ok(())
    }

    pub fn load_from_path(
        &self,
        path: &std::path::Path,
        priority: u32,
    ) -> Result<(), CssProviderError> {
        self.load_from_file(path, priority)
    }

    pub fn load_from_file(
        &self,
        path: &std::path::Path,
        priority: u32,
    ) -> Result<(), CssProviderError> {
        self.load_file(path, priority, true)
    }

    /// load_from_file without a GError: errors are only emitted and valid rules stay.
    pub fn load_from_file_keeping_valid(&self, path: &std::path::Path, priority: u32) {
        let _ = self.load_file(path, priority, false);
    }

    fn load_file(
        &self,
        path: &std::path::Path,
        priority: u32,
        propagate: bool,
    ) -> Result<(), CssProviderError> {
        let io = |error: &dyn fmt::Display| CssProviderError::Io(error.to_string());
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            match std::env::current_dir() {
                Ok(directory) => directory.join(path),
                Err(error) => return self.failed_load(io(&error), priority, None),
            }
        };
        let location = match crate::file_chooser::FileLocation::from_path(&absolute) {
            Ok(location) => location,
            Err(error) => return self.failed_load(io(&error), priority, None),
        };
        match std::fs::read_to_string(location.path()) {
            Ok(source) => {
                let result =
                    self.load_source(&source, priority, Some(location.uri()), None, propagate);
                if propagate { result } else { Ok(()) }
            }
            Err(error) => self.failed_load(io(&error), priority, Some(location.uri())),
        }
    }

    // Failed reads reset the provider, emit parsing-error for the empty document of that file,
    // notify observers and return the original failure.
    fn failed_load(
        &self,
        error: CssProviderError,
        priority: u32,
        file: Option<&str>,
    ) -> Result<(), CssProviderError> {
        let revision = self.publish(String::new(), empty_stylesheet(priority));
        *self.0.theme_directory.borrow_mut() = None;
        let section = CssSection::parsed(
            &[0],
            0,
            0,
            CssSectionType::Document,
            file.map(Arc::from),
            None,
        );
        self.report_error(&CssParsingError {
            revision,
            section,
            error: CssError::Import {
                url: Arc::from(file.unwrap_or_default()),
                message: error.to_string(),
            },
        });
        self.emit_changed();
        Err(error)
    }
}

// Resolves an @import URL against the importing document: resource URIs read the bundle, then
// the registered resources; file URIs and paths read the filesystem (data: current directory).
fn css_import_source(
    url: &str,
    base: Option<&str>,
    resources: Option<&crate::resource_registry::BuilderResources>,
) -> Result<(String, String), String> {
    let resource_root = format!("{CSS_RESOURCE_URI_PREFIX}/");
    let absolute = if css_uri_scheme(url).is_some() {
        url.to_owned()
    } else if let Some(base) = base {
        let directory = base.rfind('/').map_or(base, |index| &base[..=index]);
        if url.starts_with('/') {
            let scheme_end = directory.find("://").map_or(0, |index| index + "://".len());
            let authority_end = directory[scheme_end..]
                .find('/')
                .map_or(directory.len(), |index| scheme_end + index);
            format!("{}{url}", &directory[..authority_end])
        } else {
            format!("{directory}{url}")
        }
    } else {
        let directory = std::env::current_dir().map_err(|error| error.to_string())?;
        let location = crate::file_chooser::FileLocation::from_path(&directory.join(url))
            .map_err(|error| error.to_string())?;
        location.uri().to_owned()
    };
    if let Some(path) = absolute.strip_prefix(&resource_root) {
        let path = crate::file_chooser::decode_uri_path(&format!("/{path}"))
            .map_err(|error| error.to_string())?;
        let path = String::from_utf8(path).map_err(|error| error.to_string())?;
        let source = match resources.and_then(|resources| resources.get(&path)) {
            Some(source) => source.to_string(),
            None => {
                let bytes = crate::resource_registry::ResourceRegistry::get_default()
                    .lookup_data(&path)
                    .map_err(|_| format!("resource {path} does not exist"))?;
                String::from_utf8(bytes).map_err(|error| error.to_string())?
            }
        };
        return Ok((source, absolute));
    }
    let location = crate::file_chooser::FileLocation::from_uri(&absolute)
        .map_err(|error| error.to_string())?;
    let source = std::fs::read_to_string(location.path()).map_err(|error| error.to_string())?;
    Ok((source, location.uri().to_owned()))
}

const CSS_DEFAULT_THEME_NAME: &str = "Adwaita";
const CSS_THEME_RESOURCE_PREFIX: &str = "/org/gtk/libgtk/theme";

/// Named theme providers (gtk_css_provider_get_named): one cached provider per "name" or
/// "name-variant" key, loaded from bundled theme resources, then theme directories.
#[derive(Clone)]
pub struct CssProviders {
    default: CssProvider,
    named: Rc<RefCell<BTreeMap<String, CssProvider>>>,
    directories: crate::settings::SettingsDirectories,
    resources: Option<crate::resource_registry::BuilderResources>,
}

impl Default for CssProviders {
    fn default() -> Self {
        Self::new()
    }
}

impl CssProviders {
    pub fn new() -> Self {
        Self::with_locations(
            crate::settings::SettingsDirectories::from_environment(),
            None,
        )
    }

    /// Explicit theme directories and a theme bundle searched under
    /// /org/gtk/libgtk/theme/NAME/gtk[-VARIANT].css before the registered resources.
    pub fn with_locations(
        directories: crate::settings::SettingsDirectories,
        resources: Option<crate::resource_registry::BuilderResources>,
    ) -> Self {
        Self {
            default: CssProvider::new(),
            named: Rc::default(),
            directories,
            resources,
        }
    }

    pub fn get_default(&self) -> CssProvider {
        self.default.clone()
    }

    /// Caches an explicit provider under GTK's named-theme key.
    pub fn register_named(
        &self,
        name: &str,
        variant: Option<&str>,
        provider: &CssProvider,
    ) -> Result<(), CssProviderError> {
        if name.is_empty() || name.contains('\0') || variant.is_some_and(|v| v.contains('\0')) {
            return Err(CssProviderError::InvalidName);
        }
        let previous = self
            .named
            .borrow_mut()
            .insert(css_theme_key(name, variant), provider.clone());
        drop(previous);
        Ok(())
    }

    /// Returns the cached provider, or creates and loads one: a missing variant retries
    /// without it and a missing theme falls back to Adwaita (left empty when absent).
    pub fn get_named(&self, name: &str, variant: Option<&str>) -> Option<CssProvider> {
        if name.is_empty() || name.contains('\0') || variant.is_some_and(|v| v.contains('\0')) {
            return None;
        }
        let key = css_theme_key(name, variant);
        if let Some(provider) = self.named.borrow().get(&key) {
            return Some(provider.clone());
        }
        let provider = CssProvider::new();
        self.load_named(&provider, name, variant);
        self.named.borrow_mut().insert(key, provider.clone());
        Some(provider)
    }

    fn load_named(&self, provider: &CssProvider, name: &str, variant: Option<&str>) {
        let file = variant.map_or_else(
            || "gtk.css".to_owned(),
            |variant| format!("gtk-{variant}.css"),
        );
        let resource = format!("{CSS_THEME_RESOURCE_PREFIX}/{name}/{file}");
        if let Some(resources) = self
            .resources
            .as_ref()
            .filter(|resources| resources.get(&resource).is_some())
        {
            let _ = provider.load_from_resource_bundle(resources, &resource, 0);
            return;
        }
        if crate::resource_registry::ResourceRegistry::get_default().contains(&resource) {
            let _ = provider.load_from_resource(&resource, 0);
            return;
        }
        if let Some(path) = self.directories.find_theme(name, variant) {
            provider.load_from_file_keeping_valid(&path, 0);
            *provider.0.theme_directory.borrow_mut() =
                path.parent().map(std::path::Path::to_path_buf);
            return;
        }
        if variant.is_some() {
            self.load_named(provider, name, None);
        } else if name != CSS_DEFAULT_THEME_NAME {
            self.load_named(provider, CSS_DEFAULT_THEME_NAME, None);
        }
    }
}

fn css_theme_key(name: &str, variant: Option<&str>) -> String {
    variant.map_or_else(|| name.to_owned(), |variant| format!("{name}-{variant}"))
}
