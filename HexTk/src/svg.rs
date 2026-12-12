//! Module: hex_toolkit.svg
//! Purpose: Parse and rasterize freedesktop icon-theme SVG documents, including GTK symbolic
//! recoloring, into straight sRGB RGBA8 image pixels.
//! Created: 2026-11-11
//! Architecture: Icon loaders parse once through crate::xml and render many sizes. This module
//! owns the CSS cascade, geometry, paint servers and opacity layers; vector_path/vector_stroke
//! build outlines and vector_cpu rasterizes disjoint shape batches, composited here in
//! premultiplied encoded sRGB like cairo. References: W3C SVG 1.1 and SVG 2 rendering rules;
//! GTK 3.24 gtkicontheme.c symbolic stylesheet semantics, independently implemented.

use crate::color::{GdkRgba, ProfiledColor, RgbProfile};
use crate::geometry::PixelDimensions;
use crate::image::ImagePixels;
use crate::surface::{CpuSurface, MAX_COLOR_CHANNEL, MAX_SURFACE_PIXELS, RgbaPixel};
use crate::vector_cpu::render_vector_cpu;
use crate::vector_path::{
    FlattenOptions, FlattenedPath, MIN_PATH_FLATTEN_TOLERANCE, PathBounds, PathCommand,
    PathFillRule, PathPoint, PathSnapshot,
};
use crate::vector_render::{
    MAX_VECTOR_FILL_JOBS, MAX_VECTOR_GPU_EDGES, MAX_VECTOR_GRADIENT_STOPS,
    MAX_VECTOR_SCENE_GRADIENT_STOPS, VectorCoverage, VectorGradientInterpolation,
    VectorGradientSpread, VectorGradientStop, VectorLinearGradient, VectorPaint, VectorPaintFill,
    VectorRadialGradient, VectorRenderError, VectorScene,
};
use crate::vector_stroke::{
    MAX_STROKE_LENGTH, MIN_STROKE_ARC_TOLERANCE, MIN_STROKE_LENGTH, StrokeCap, StrokeDash,
    StrokeGeometry, StrokeJoin, StrokeOptions,
};
use crate::vector_transform::VectorTransform;
use crate::xml::{MAX_XML_BYTES, Xml, XmlError};
use std::collections::{BTreeMap, HashMap};
use std::f64::consts::{FRAC_PI_2, PI, TAU};
use std::fmt;
use std::sync::Arc;

/// Largest accepted SVG input in bytes; it matches the crate XML parser limit.
pub const MAX_SVG_BYTES: usize = MAX_XML_BYTES;

const SVG_NAMESPACE: &str = "http://www.w3.org/2000/svg";
const XLINK_NAMESPACE: &str = "http://www.w3.org/1999/xlink";
const XMLNS: &str = "xmlns";
const XLINK_PREFIX: &str = "xlink";
const HREF: &str = "href";
const XLINK_HREF: &str = "xlink:href";
const SVG_LOCAL_NAME: &str = "svg";
const SVG_TAG_OPEN: &str = "<svg";
const CSS_MEDIA_TYPE: &str = "text/css";
const PI_OPEN: &str = "<?";
const PI_CLOSE: &str = "?>";
const COMMENT_OPEN: &str = "<!--";
const COMMENT_CLOSE: &str = "-->";
const CDATA_OPEN: &str = "<![CDATA[";
const CDATA_CLOSE: &str = "]]>";
const DOCTYPE_OPEN: &str = "<!DOCTYPE";
const ENTITY_OPEN: &str = "<!ENTITY";
const XML_DECLARATION_OPEN: &str = "<?xml";
const ENCODING_PSEUDO_ATTRIBUTE: &str = "encoding";
const CSS_COMMENT_OPEN: &str = "/*";
const CSS_COMMENT_CLOSE: &str = "*/";
const UTF8_BOM: &[u8] = &[0xef, 0xbb, 0xbf];
const UTF16_LE_BOM: &[u8] = &[0xff, 0xfe];
const UTF16_BE_BOM: &[u8] = &[0xfe, 0xff];
const LATIN1_ENCODINGS: [&str; 4] = ["iso-8859-1", "iso8859-1", "latin1", "latin-1"];

// Input, cascade and traversal bounds; exceeding a render bound fails with LimitExceeded.
const SNIFF_BYTES: usize = 4096;
const MAX_ENTITY_DEFINITIONS: usize = 256;
const MAX_ENTITY_VALUE_BYTES: usize = 65_536;
const MAX_ENTITY_NAME_BYTES: usize = 64;
const MAX_STYLE_RULES: usize = 1024;
const MAX_SELECTOR_COMPOUNDS: usize = 4;
const MAX_TRANSFORM_ARGUMENTS: usize = 6;
const MAX_HREF_CHAIN: usize = 16;
const MAX_USE_DEPTH: usize = 32;
const MAX_RENDER_DEPTH: usize = 256;
const MAX_VISITED_ELEMENTS: usize = 1 << 20;
const MAX_PAINT_OPERATIONS: usize = 65_536;
const MAX_LAYER_DEPTH: usize = 16;
const MAX_LAYER_PIXELS: u64 = 1 << 25;
const MAX_DASH_SEGMENTS: f64 = 16_384.0;
const MAX_TOLERANCE_RETRIES: usize = 6;

// CSS absolute units in px, the librsvg default font size, and geometry policy constants.
const CSS_PIXELS_PER_INCH: f64 = 96.0;
const POINTS_PER_INCH: f64 = 72.0;
const PICAS_PER_INCH: f64 = 6.0;
const MILLIMETERS_PER_INCH: f64 = 25.4;
const CENTIMETERS_PER_INCH: f64 = 2.54;
const DEFAULT_FONT_SIZE: f64 = 16.0;
const EX_PER_EM: f64 = 0.5;
const PERCENT_SCALE: f64 = 100.0;
const HALF: f64 = 0.5;
const ALIGN_MID: f64 = 0.5;
const DEFAULT_MITER_LIMIT: f64 = 4.0;
const DEFAULT_INTRINSIC_SIZE: f64 = 16.0;
const DEVICE_FLATTEN_TOLERANCE: f64 = 0.1;
const TOLERANCE_RETRY_FACTOR: f64 = 2.0;
const ARC_CONTROL_FACTOR: f64 = 4.0 / 3.0;
const ARC_TANGENT_DIVISOR: f64 = 4.0;
const MIN_VISIBLE_ALPHA: f64 = 1.0 / 1024.0;
const MIN_STOP_GAP: f64 = 1.0e-6;
const HEX_RADIX: u32 = 16;
const MAX_HEX_NIBBLE: f64 = 15.0;
const SHORT_HEX_DIGITS: usize = 3;
const SHORT_HEX_ALPHA_DIGITS: usize = 4;
const LONG_HEX_DIGITS: usize = 6;
const LONG_HEX_ALPHA_DIGITS: usize = 8;
const PAIR: usize = 2;
const HEX_PAIR: usize = PAIR;
const RGB_COMPONENTS: usize = 3;
const RGBA_COMPONENTS: usize = 4;
const RESERVED_GRADIENT_STOPS: usize = 2;
const CHANNEL_MAX: f64 = MAX_COLOR_CHANNEL as f64;
const CHANNEL_MAX_F32: f32 = MAX_COLOR_CHANNEL as f32;
const BLACK: [f64; 4] = [0.0, 0.0, 0.0, 1.0];
const TRANSPARENT: [f64; 4] = [0.0; 4];

// GTK symbolic stylesheet: one type rule then warning, error and success class rules, in order.
const PALETTE_RULE_COUNT: usize = 4;
const TYPE_SPECIFICITY: [u32; 3] = [0, 0, 1];
const CLASS_SPECIFICITY: [u32; 3] = [0, 1, 0];
const WARNING_CLASS: &str = "warning";
const ERROR_CLASS: &str = "error";
const SUCCESS_CLASS: &str = "success";

/// Parse, size and render failures; no partial image is returned with an error.
#[derive(Clone, Debug, PartialEq)]
pub enum SvgError {
    TooLarge,
    Encoding,
    Xml { offset: usize, reason: &'static str },
    NotSvg,
    InvalidDimensions,
    InvalidRenderSize,
    LimitExceeded(&'static str),
    Scene(VectorRenderError),
    Raster(String),
}

impl fmt::Display for SvgError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge => write!(formatter, "SVG input exceeds {MAX_SVG_BYTES} bytes"),
            Self::Encoding => write!(formatter, "SVG input has an unsupported text encoding"),
            Self::Xml { offset, reason } => write!(formatter, "SVG XML at {offset}: {reason}"),
            Self::NotSvg => write!(formatter, "document root is not an SVG element"),
            Self::InvalidDimensions => write!(formatter, "SVG width, height or viewBox invalid"),
            Self::InvalidRenderSize => write!(formatter, "SVG render size is empty or too large"),
            Self::LimitExceeded(limit) => write!(formatter, "SVG limit exceeded: {limit}"),
            Self::Scene(error) => write!(formatter, "SVG scene rejected: {error}"),
            Self::Raster(error) => write!(formatter, "SVG rasterization failed: {error}"),
        }
    }
}

impl std::error::Error for SvgError {}

impl From<XmlError> for SvgError {
    fn from(error: XmlError) -> Self {
        match error {
            XmlError::Limit(limit) => Self::LimitExceeded(limit),
            XmlError::Xml { offset, reason } => Self::Xml { offset, reason },
        }
    }
}

/// GTK symbolic colors as straight sRGB r, g, b, a in 0..=1; RGB is quantized to eight bits
/// like gdk_rgba_to_string before it replaces fills.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SvgSymbolicPalette {
    pub foreground: [f64; 4],
    pub success: [f64; 4],
    pub warning: [f64; 4],
    pub error: [f64; 4],
}

/// Immutable parsed document shared cheaply between clones and renders.
#[derive(Clone, Debug)]
pub struct SvgDocument {
    data: Arc<DocumentData>,
}

/// Sniff a BOM, whitespace, XML declaration, comments, processing instructions and doctype,
/// then require an svg root; an unterminated prolog falls back to an early svg tag search.
pub fn is_svg(input: &[u8]) -> bool {
    let text = sniff_text(&input[..input.len().min(SNIFF_BYTES)]);
    match skip_prolog(&text) {
        Some(rest) => root_name_is_svg(rest),
        None => text.contains(SVG_TAG_OPEN),
    }
}

impl SvgDocument {
    /// Decode UTF-8, UTF-16 with BOM or declared Latin-1, expand internal doctype entities, parse
    /// XML and resolve the cascade. Fails on malformed XML or a non-svg root.
    pub fn parse(input: &[u8]) -> Result<Self, SvgError> {
        let text = decode_input(input)?;
        let markup = prepare_markup(&text)?;
        let xml = Xml::parse_namespaced(&markup)?;
        let mut builder = TreeBuilder {
            xml: &xml,
            elements: Vec::new(),
            styles: Vec::new(),
        };
        let root = builder.build(xml.root, None, &NamespaceScope::default());
        let TreeBuilder {
            mut elements,
            styles,
            ..
        } = builder;
        if elements[root].kind != ElementKind::Svg {
            return Err(SvgError::NotSvg);
        }
        let mut ids = HashMap::new();
        for (index, element) in elements.iter().enumerate() {
            if let Some(id) = element.attributes.get("id") {
                ids.entry(id.clone()).or_insert(index);
            }
        }
        let mut rules = Vec::new();
        for style in &styles {
            parse_stylesheet(style, &ids, &mut rules);
        }
        apply_cascade(&mut elements, &rules, &ids);
        let view_box = elements[root]
            .attributes
            .get("viewBox")
            .and_then(|text| parse_view_box(text));
        let aspect = parse_aspect_ratio(elements[root].attributes.get("preserveAspectRatio"));
        let size = intrinsic_size(&elements[root], view_box)?;
        Ok(Self {
            data: Arc::new(DocumentData {
                elements,
                ids,
                root,
                size,
                view_box,
                aspect,
            }),
        })
    }

    /// Width and height in px: absolute width/height attributes, else the viewBox size scaled by
    /// percentages or the other axis ratio, else 16 px, the smallest freedesktop icon size.
    pub fn intrinsic_size(&self) -> (f64, f64) {
        self.data.size
    }

    /// Scale the intrinsic size non-uniformly to exactly width x height device pixels, then map
    /// the viewBox with preserveAspectRatio inside it. A palette applies GTK symbolic fills.
    pub fn render(
        &self,
        width: u32,
        height: u32,
        palette: Option<&SvgSymbolicPalette>,
    ) -> Result<ImagePixels, SvgError> {
        let dimensions =
            PixelDimensions::new(width, height).map_err(|_| SvgError::InvalidRenderSize)?;
        if dimensions.pixel_count() > MAX_SURFACE_PIXELS {
            return Err(SvgError::InvalidRenderSize);
        }
        let data = &*self.data;
        let mut renderer = Renderer::new(data, palette, dimensions)?;
        let (intrinsic_width, intrinsic_height) = data.size;
        let device = Matrix::scaling(
            f64::from(width) / intrinsic_width,
            f64::from(height) / intrinsic_height,
        );
        let (view, viewport) = match data.view_box {
            Some(view_box) => (
                viewport_transform(
                    view_box,
                    data.aspect,
                    0.0,
                    0.0,
                    intrinsic_width,
                    intrinsic_height,
                ),
                Viewport {
                    width: view_box.width,
                    height: view_box.height,
                },
            ),
            None => (
                Matrix::IDENTITY,
                Viewport {
                    width: intrinsic_width,
                    height: intrinsic_height,
                },
            ),
        };
        let root = &data.elements[data.root];
        let style = renderer.element_style(data.root, &Style::initial());
        if style.display {
            let ctm = device.multiply(root.transform).multiply(view);
            renderer.render_group(&style, ctm, viewport, &root.children)?;
        }
        renderer.finish()
    }
}

#[derive(Debug)]
struct DocumentData {
    elements: Vec<Element>,
    ids: HashMap<String, usize>,
    root: usize,
    size: (f64, f64),
    view_box: Option<ViewBox>,
    aspect: AspectRatio,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ElementKind {
    Svg,
    Group,
    Symbol,
    Use,
    Switch,
    Path,
    Rect,
    Circle,
    Ellipse,
    Line,
    Polyline,
    Polygon,
    LinearGradient,
    RadialGradient,
    Stop,
    Style,
    Other,
}

impl ElementKind {
    // Skipped as unsupported: text, image, filter, mask, clipPath, pattern, marker, foreignObject
    // and animation elements; clip-path, mask and filter references are ignored.
    fn from_local_name(name: &str) -> Self {
        match name {
            "svg" => Self::Svg,
            "g" | "a" => Self::Group,
            "symbol" => Self::Symbol,
            "use" => Self::Use,
            "switch" => Self::Switch,
            "path" => Self::Path,
            "rect" => Self::Rect,
            "circle" => Self::Circle,
            "ellipse" => Self::Ellipse,
            "line" => Self::Line,
            "polyline" => Self::Polyline,
            "polygon" => Self::Polygon,
            "linearGradient" => Self::LinearGradient,
            "radialGradient" => Self::RadialGradient,
            "stop" => Self::Stop,
            "style" => Self::Style,
            _ => Self::Other,
        }
    }

    fn is_shape(self) -> bool {
        matches!(
            self,
            Self::Path
                | Self::Rect
                | Self::Circle
                | Self::Ellipse
                | Self::Line
                | Self::Polyline
                | Self::Polygon
        )
    }

    // Elements drawn during traversal; symbols draw only when instantiated by use.
    fn is_graphic(self) -> bool {
        self.is_shape() || matches!(self, Self::Svg | Self::Group | Self::Use | Self::Switch)
    }

    fn is_gradient(self) -> bool {
        matches!(self, Self::LinearGradient | Self::RadialGradient)
    }
}

// One document element with local name, kept SVG/xlink attributes, parsed transform and the
// cascaded specified values; fill_key records the winning fill declaration for the palette.
#[derive(Debug)]
struct Element {
    kind: ElementKind,
    name: String,
    attributes: BTreeMap<String, String>,
    parent: Option<usize>,
    children: Vec<usize>,
    classes: Vec<String>,
    transform: Matrix,
    specified: Vec<(Property, Value)>,
    fill_key: Option<CascadeKey>,
}

#[derive(Clone, Debug)]
struct NamespaceScope {
    default_svg: bool,
    bindings: Vec<(String, String)>,
}

impl Default for NamespaceScope {
    // A missing default namespace declaration is treated as SVG for lenient icon loading.
    fn default() -> Self {
        Self {
            default_svg: true,
            bindings: Vec::new(),
        }
    }
}

impl NamespaceScope {
    fn nested(&self, attributes: &BTreeMap<String, String>) -> Self {
        let mut scope = self.clone();
        for (name, value) in attributes {
            if name == XMLNS {
                scope.default_svg = value == SVG_NAMESPACE;
            } else if let Some((XMLNS, prefix)) = name.split_once(':') {
                scope.bindings.push((prefix.to_owned(), value.clone()));
            }
        }
        scope
    }

    fn uri(&self, prefix: &str) -> Option<&str> {
        self.bindings
            .iter()
            .rev()
            .find(|(bound, _)| bound == prefix)
            .map(|(_, uri)| uri.as_str())
    }
}

struct TreeBuilder<'x> {
    xml: &'x Xml,
    elements: Vec<Element>,
    styles: Vec<String>,
}

impl TreeBuilder<'_> {
    // Pre-order build keeps style sheets in document order; XML depth bounds the recursion.
    fn build(&mut self, node: usize, parent: Option<usize>, scope: &NamespaceScope) -> usize {
        let xml = self.xml;
        let source = &xml.nodes[node];
        let scope = scope.nested(&source.attributes);
        let (in_svg, local) = match source.name.split_once(':') {
            Some((prefix, local)) => (scope.uri(prefix) == Some(SVG_NAMESPACE), local),
            None => (scope.default_svg, source.name.as_str()),
        };
        let kind = if in_svg {
            ElementKind::from_local_name(local)
        } else {
            ElementKind::Other
        };
        let name = if in_svg {
            local.to_owned()
        } else {
            source.name.clone()
        };
        let attributes = element_attributes(&source.attributes, &scope);
        let classes = attributes
            .get("class")
            .map(|text| text.split_whitespace().map(str::to_owned).collect())
            .unwrap_or_default();
        let transform = attributes
            .get("transform")
            .and_then(|text| parse_transform(text))
            .unwrap_or(Matrix::IDENTITY);
        if kind == ElementKind::Style
            && attributes.get("type").is_none_or(|media| {
                media.trim().is_empty() || media.trim().eq_ignore_ascii_case(CSS_MEDIA_TYPE)
            })
        {
            self.styles.push(source.text.clone());
        }
        let index = self.elements.len();
        self.elements.push(Element {
            kind,
            name,
            attributes,
            parent,
            children: Vec::new(),
            classes,
            transform,
            specified: Vec::new(),
            fill_key: None,
        });
        for &child in &source.children {
            let built = self.build(child, Some(index), &scope);
            self.elements[index].children.push(built);
        }
        index
    }
}

// Keep unprefixed attributes and xlink attributes (as xlink:local); drop editor namespaces.
fn element_attributes(
    source: &BTreeMap<String, String>,
    scope: &NamespaceScope,
) -> BTreeMap<String, String> {
    source
        .iter()
        .filter_map(|(name, value)| match name.split_once(':') {
            None => (name != XMLNS).then(|| (name.clone(), value.clone())),
            Some((prefix, local)) => (prefix != XMLNS
                && (prefix == XLINK_PREFIX || scope.uri(prefix) == Some(XLINK_NAMESPACE)))
            .then(|| (format!("{XLINK_PREFIX}:{local}"), value.clone())),
        })
        .collect()
}

impl DocumentData {
    fn reference(&self, element: &Element) -> Option<usize> {
        let target = element
            .attributes
            .get(HREF)
            .or_else(|| element.attributes.get(XLINK_HREF))?;
        self.ids.get(target.trim().strip_prefix('#')?).copied()
    }

    fn is_ancestor(&self, candidate: usize, index: usize) -> bool {
        let mut current = Some(index);
        while let Some(element) = current {
            if element == candidate {
                return true;
            }
            current = self.elements[element].parent;
        }
        false
    }

    // Computed style from the document-tree ancestors, used for gradient stops.
    fn document_style(&self, index: usize) -> Style {
        let mut lineage = vec![index];
        let mut current = index;
        while let Some(parent) = self.elements[current].parent {
            lineage.push(parent);
            current = parent;
        }
        let mut style = Style::initial();
        for &element in lineage.iter().rev() {
            style = Style::derive(&style, &self.elements[element].specified);
        }
        style
    }

    // Gradient href templates, bounded and cycle-free; the first entry is the referenced paint.
    fn gradient_chain(&self, index: usize) -> Vec<usize> {
        let mut chain = vec![index];
        let mut current = index;
        while chain.len() < MAX_HREF_CHAIN {
            let Some(next) = self.reference(&self.elements[current]) else {
                break;
            };
            if chain.contains(&next) || !self.elements[next].kind.is_gradient() {
                break;
            }
            chain.push(next);
            current = next;
        }
        chain
    }

    fn chain_attribute(
        &self,
        chain: &[usize],
        name: &str,
        kind: Option<ElementKind>,
    ) -> Option<&str> {
        chain
            .iter()
            .map(|&index| &self.elements[index])
            .filter(|element| kind.is_none_or(|kind| element.kind == kind))
            .find_map(|element| element.attributes.get(name).map(String::as_str))
    }

    // Stops of the first chain element that has any, with clamped nondecreasing offsets and
    // stop-opacity times the paint opacity folded into alpha.
    fn gradient_stops(&self, chain: &[usize], opacity: f64) -> Vec<(f64, [f64; 4])> {
        let is_stop = |child: usize| self.elements[child].kind == ElementKind::Stop;
        let Some(owner) = chain.iter().find(|&&index| {
            self.elements[index]
                .children
                .iter()
                .any(|&child| is_stop(child))
        }) else {
            return Vec::new();
        };
        let mut stops = Vec::new();
        let mut previous = 0.0;
        for &child in self.elements[*owner]
            .children
            .iter()
            .filter(|&&child| is_stop(child))
        {
            if stops.len() + RESERVED_GRADIENT_STOPS >= MAX_VECTOR_GRADIENT_STOPS {
                break;
            }
            let offset = self.elements[child]
                .attributes
                .get("offset")
                .and_then(|text| parse_fraction(text))
                .unwrap_or(0.0)
                .clamp(0.0, 1.0)
                .max(previous);
            previous = offset;
            let style = self.document_style(child);
            let color = match style.stop_color {
                ColorValue::Current => style.color,
                ColorValue::Rgba(color) => color,
            };
            let [red, green, blue, alpha] = color;
            stops.push((
                offset,
                [red, green, blue, alpha * style.stop_opacity * opacity],
            ));
        }
        stops
    }

    fn resolve_paint(&self, paint: Paint, context: &PaintContext) -> Option<PreparedPaint> {
        match paint {
            Paint::Disabled => None,
            Paint::Color(color) => solid_paint(color, context.opacity),
            Paint::CurrentColor => solid_paint(context.current_color, context.opacity),
            Paint::Server { element, fallback } => {
                if let Some(index) = element {
                    if self.elements[index].kind.is_gradient() {
                        return self.gradient_paint(index, context);
                    }
                }
                match fallback {
                    PaintFallback::Missing | PaintFallback::Disabled => None,
                    PaintFallback::Color(color) => solid_paint(color, context.opacity),
                    PaintFallback::CurrentColor => {
                        solid_paint(context.current_color, context.opacity)
                    }
                }
            }
        }
    }

    // Build a device-space gradient; degenerate geometry paints the last stop color, an empty
    // bounding box with objectBoundingBox units paints nothing.
    fn gradient_paint(&self, index: usize, context: &PaintContext) -> Option<PreparedPaint> {
        let chain = self.gradient_chain(index);
        let stops = self.gradient_stops(&chain, context.opacity);
        let last = stops.last()?.1;
        if stops.len() == 1 {
            return solid_paint(last, 1.0);
        }
        let kind = self.elements[index].kind;
        let user_space = self
            .chain_attribute(&chain, "gradientUnits", None)
            .is_some_and(|units| units.trim() == "userSpaceOnUse");
        let spread = match self
            .chain_attribute(&chain, "spreadMethod", None)
            .map(str::trim)
        {
            Some("reflect") => VectorGradientSpread::Reflect,
            Some("repeat") => VectorGradientSpread::Repeat,
            _ => VectorGradientSpread::Pad,
        };
        let gradient_transform = self
            .chain_attribute(&chain, "gradientTransform", None)
            .and_then(parse_transform)
            .unwrap_or(Matrix::IDENTITY);
        let units = if user_space {
            Matrix::IDENTITY
        } else {
            let bounds = context.bounds?;
            let width = bounds.maximum().x() - bounds.minimum().x();
            let height = bounds.maximum().y() - bounds.minimum().y();
            if width <= 0.0 || height <= 0.0 {
                return None;
            }
            Matrix::new(
                width,
                0.0,
                0.0,
                height,
                bounds.minimum().x(),
                bounds.minimum().y(),
            )
        };
        let transform = context
            .ctm
            .multiply(units)
            .multiply(gradient_transform)
            .vector();
        let coordinate = |name: &str, default: Length, axis: Axis| {
            let length = self
                .chain_attribute(&chain, name, Some(kind))
                .and_then(parse_length)
                .unwrap_or(default);
            match (user_space, length) {
                (true, length) => length.resolve(axis, context.viewport),
                (false, Length::Absolute(value) | Length::Relative(value)) => value,
            }
        };
        let vector_stops = vector_stops(&stops);
        let paint = match (kind, transform, vector_stops) {
            (ElementKind::LinearGradient, Some(transform), Some(stops)) => {
                let start = [
                    coordinate("x1", Length::Relative(0.0), Axis::Horizontal),
                    coordinate("y1", Length::Relative(0.0), Axis::Vertical),
                ];
                let end = [
                    coordinate("x2", Length::Relative(1.0), Axis::Horizontal),
                    coordinate("y2", Length::Relative(0.0), Axis::Vertical),
                ];
                linear_gradient(start, end, spread, stops, transform)
            }
            (ElementKind::RadialGradient, Some(transform), Some(stops)) => {
                let center = [
                    coordinate("cx", Length::Relative(HALF), Axis::Horizontal),
                    coordinate("cy", Length::Relative(HALF), Axis::Vertical),
                ];
                let radius = coordinate("r", Length::Relative(HALF), Axis::Diagonal);
                let focus = [
                    coordinate("fx", Length::Absolute(center[0]), Axis::Horizontal),
                    coordinate("fy", Length::Absolute(center[1]), Axis::Vertical),
                ];
                let focus_radius = coordinate("fr", Length::Absolute(0.0), Axis::Diagonal);
                radial_gradient(
                    center,
                    radius,
                    focus,
                    focus_radius,
                    spread,
                    stops,
                    transform,
                )
            }
            _ => None,
        };
        match paint {
            Some((paint, stops)) => Some(PreparedPaint {
                paint,
                fallback: profiled_color(last)?,
                stops,
            }),
            None => solid_paint(last, 1.0),
        }
    }
}

fn linear_gradient(
    start: [f64; 2],
    end: [f64; 2],
    spread: VectorGradientSpread,
    stops: Vec<VectorGradientStop>,
    transform: VectorTransform,
) -> Option<(VectorPaint, usize)> {
    if start == end {
        return None;
    }
    let count = stops.len();
    let gradient = VectorLinearGradient::new(
        PathPoint::new(start[0], start[1]).ok()?,
        PathPoint::new(end[0], end[1]).ok()?,
        spread,
        stops,
    )
    .ok()?
    .with_interpolation(VectorGradientInterpolation::EncodedSrgb)
    .ok()?
    .transformed(transform)
    .ok()?;
    Some((VectorPaint::LinearGradient(gradient), count))
}

// SVG 1.1 moves a focus outside the end circle onto that circle before building the
// two-circle gradient from the focal circle to the end circle.
fn radial_gradient(
    center: [f64; 2],
    radius: f64,
    focus: [f64; 2],
    focus_radius: f64,
    spread: VectorGradientSpread,
    stops: Vec<VectorGradientStop>,
    transform: VectorTransform,
) -> Option<(VectorPaint, usize)> {
    if !(radius > 0.0) || !(focus_radius >= 0.0) {
        return None;
    }
    let offset = [focus[0] - center[0], focus[1] - center[1]];
    let distance = offset[0].hypot(offset[1]);
    let focus = if distance > radius {
        let scale = radius / distance;
        [center[0] + offset[0] * scale, center[1] + offset[1] * scale]
    } else {
        focus
    };
    let count = stops.len();
    let center_point = PathPoint::new(center[0], center[1]).ok()?;
    let gradient = if focus == center && focus_radius == 0.0 {
        VectorRadialGradient::new(center_point, radius, spread, stops)
    } else {
        VectorRadialGradient::new_two_circle(
            PathPoint::new(focus[0], focus[1]).ok()?,
            focus_radius,
            center_point,
            radius,
            spread,
            stops,
        )
    }
    .ok()?
    .with_interpolation(VectorGradientInterpolation::EncodedSrgb)
    .ok()?
    .transformed(transform)
    .ok()?;
    Some((VectorPaint::RadialGradient(gradient), count))
}

// Renderer stops need offsets 0 and 1 and no subnormal gaps; nearly coincident offsets merge.
fn vector_stops(stops: &[(f64, [f64; 4])]) -> Option<Vec<VectorGradientStop>> {
    let mut output: Vec<VectorGradientStop> =
        Vec::with_capacity(stops.len() + RESERVED_GRADIENT_STOPS);
    for &(offset, color) in stops {
        let offset = match output.last() {
            Some(previous) if offset - previous.offset < MIN_STOP_GAP => previous.offset,
            _ => offset,
        };
        output.push(VectorGradientStop {
            offset,
            color: profiled_color(color)?,
        });
    }
    let first = *output.first()?;
    if first.offset < MIN_STOP_GAP {
        output[0].offset = 0.0;
    } else {
        output.insert(
            0,
            VectorGradientStop {
                offset: 0.0,
                ..first
            },
        );
    }
    let last = *output.last()?;
    let last_index = output.len() - 1;
    if 1.0 - last.offset < MIN_STOP_GAP {
        output[last_index].offset = 1.0;
        for stop in &mut output {
            stop.offset = stop.offset.min(1.0);
        }
    } else {
        output.push(VectorGradientStop {
            offset: 1.0,
            ..last
        });
    }
    (output.len() <= MAX_VECTOR_GRADIENT_STOPS).then_some(output)
}

fn profiled_color(color: [f64; 4]) -> Option<ProfiledColor> {
    let finite = |value: f64| if value.is_finite() { value } else { 0.0 };
    let [red, green, blue, alpha] = color;
    let alpha = finite(alpha).clamp(0.0, 1.0);
    let alpha = if alpha < MIN_VISIBLE_ALPHA {
        0.0
    } else {
        alpha
    };
    let channels = [red, green, blue].map(|value| finite(value).clamp(0.0, 1.0));
    ProfiledColor::new(channels, alpha, RgbProfile::Srgb).ok()
}

fn solid_paint(color: [f64; 4], opacity: f64) -> Option<PreparedPaint> {
    let [red, green, blue, alpha] = color;
    let alpha = alpha * opacity;
    if !(alpha >= MIN_VISIBLE_ALPHA) {
        return None;
    }
    let color = profiled_color([red, green, blue, alpha])?;
    Some(PreparedPaint {
        paint: VectorPaint::Solid(color),
        fallback: color,
        stops: 0,
    })
}

// Paint after server resolution, with a solid fallback used if the renderer refuses a gradient.
#[derive(Debug)]
struct PreparedPaint {
    paint: VectorPaint,
    fallback: ProfiledColor,
    stops: usize,
}

struct PaintContext {
    current_color: [f64; 4],
    opacity: f64,
    bounds: Option<PathBounds>,
    ctm: Matrix,
    viewport: Viewport,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum PaintFallback {
    Missing,
    Disabled,
    Color([f64; 4]),
    CurrentColor,
}

// Specified paint; server references are resolved to element indices at parse time.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Paint {
    Disabled,
    Color([f64; 4]),
    CurrentColor,
    Server {
        element: Option<usize>,
        fallback: PaintFallback,
    },
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum ColorValue {
    Current,
    Rgba([f64; 4]),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Length {
    Absolute(f64),
    Relative(f64),
}

#[derive(Clone, Copy, Debug)]
enum Axis {
    Horizontal,
    Vertical,
    Diagonal,
}

#[derive(Clone, Copy, Debug)]
struct Viewport {
    width: f64,
    height: f64,
}

impl Length {
    // Relative lengths are fractions of the viewport axis or of its normalized diagonal.
    fn resolve(self, axis: Axis, viewport: Viewport) -> f64 {
        match self {
            Self::Absolute(value) => value,
            Self::Relative(fraction) => {
                fraction
                    * match axis {
                        Axis::Horizontal => viewport.width,
                        Axis::Vertical => viewport.height,
                        Axis::Diagonal => ((viewport.width * viewport.width
                            + viewport.height * viewport.height)
                            * HALF)
                            .sqrt(),
                    }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Property {
    Fill,
    FillOpacity,
    FillRule,
    Stroke,
    StrokeWidth,
    StrokeOpacity,
    StrokeLinecap,
    StrokeLinejoin,
    StrokeMiterlimit,
    StrokeDasharray,
    StrokeDashoffset,
    Opacity,
    Color,
    Display,
    Visibility,
    StopColor,
    StopOpacity,
}

const PROPERTY_NAMES: [(&str, Property); 17] = [
    ("fill", Property::Fill),
    ("fill-opacity", Property::FillOpacity),
    ("fill-rule", Property::FillRule),
    ("stroke", Property::Stroke),
    ("stroke-width", Property::StrokeWidth),
    ("stroke-opacity", Property::StrokeOpacity),
    ("stroke-linecap", Property::StrokeLinecap),
    ("stroke-linejoin", Property::StrokeLinejoin),
    ("stroke-miterlimit", Property::StrokeMiterlimit),
    ("stroke-dasharray", Property::StrokeDasharray),
    ("stroke-dashoffset", Property::StrokeDashoffset),
    ("opacity", Property::Opacity),
    ("color", Property::Color),
    ("display", Property::Display),
    ("visibility", Property::Visibility),
    ("stop-color", Property::StopColor),
    ("stop-opacity", Property::StopOpacity),
];

impl Property {
    fn from_name(name: &str) -> Option<Self> {
        PROPERTY_NAMES
            .iter()
            .find(|(known, _)| *known == name)
            .map(|(_, property)| *property)
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Value {
    Inherit,
    Paint(Paint),
    Number(f64),
    Length(Length),
    Rule(PathFillRule),
    Cap(StrokeCap),
    Join(StrokeJoin),
    Dashes(Option<Arc<[Length]>>),
    Color(ColorValue),
    Flag(bool),
}

// Parse one declaration value; None marks it invalid so lower-priority declarations apply.
fn parse_value(property: Property, text: &str, ids: &HashMap<String, usize>) -> Option<Value> {
    let text = text.trim();
    if text.eq_ignore_ascii_case("inherit") {
        return Some(Value::Inherit);
    }
    let keyword = text.to_ascii_lowercase();
    match property {
        Property::Fill | Property::Stroke => parse_paint(text, ids).map(Value::Paint),
        Property::FillOpacity
        | Property::StrokeOpacity
        | Property::Opacity
        | Property::StopOpacity => parse_fraction(text)
            .map(|value| Value::Number(value.clamp(0.0, 1.0))),
        Property::FillRule => match keyword.as_str() {
            "nonzero" => Some(Value::Rule(PathFillRule::NonZero)),
            "evenodd" => Some(Value::Rule(PathFillRule::EvenOdd)),
            _ => None,
        },
        Property::StrokeWidth => parse_length(text)
            .filter(|length| !matches!(length, Length::Absolute(value) | Length::Relative(value) if *value < 0.0))
            .map(Value::Length),
        Property::StrokeDashoffset => parse_length(text).map(Value::Length),
        Property::StrokeLinecap => match keyword.as_str() {
            "butt" => Some(Value::Cap(StrokeCap::Butt)),
            "round" => Some(Value::Cap(StrokeCap::Round)),
            "square" => Some(Value::Cap(StrokeCap::Square)),
            _ => None,
        },
        Property::StrokeLinejoin => match keyword.as_str() {
            "miter" | "miter-clip" | "arcs" => Some(Value::Join(StrokeJoin::Miter)),
            "round" => Some(Value::Join(StrokeJoin::Round)),
            "bevel" => Some(Value::Join(StrokeJoin::Bevel)),
            _ => None,
        },
        Property::StrokeMiterlimit => parse_number(text)
            .filter(|value| *value >= 1.0)
            .map(Value::Number),
        Property::StrokeDasharray => parse_dash_array(text).map(Value::Dashes),
        Property::Color | Property::StopColor => {
            if keyword == "currentcolor" {
                Some(Value::Color(ColorValue::Current))
            } else {
                parse_color(text).map(|color| Value::Color(ColorValue::Rgba(color)))
            }
        }
        Property::Display => {
            if keyword == "none" {
                Some(Value::Flag(false))
            } else {
                is_css_identifier(text).then_some(Value::Flag(true))
            }
        }
        Property::Visibility => match keyword.as_str() {
            "visible" => Some(Value::Flag(true)),
            "hidden" | "collapse" => Some(Value::Flag(false)),
            _ => None,
        },
    }
}

fn is_css_identifier(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn parse_dash_array(text: &str) -> Option<Option<Arc<[Length]>>> {
    if text.eq_ignore_ascii_case("none") {
        return Some(None);
    }
    let lengths = text
        .split(|character: char| character == ',' || character.is_ascii_whitespace())
        .filter(|token| !token.is_empty())
        .map(parse_length)
        .collect::<Option<Vec<_>>>()?;
    if lengths.is_empty()
        || lengths.iter().any(
            |length| matches!(length, Length::Absolute(value) | Length::Relative(value) if *value < 0.0),
        )
    {
        return None;
    }
    Some(Some(lengths.into()))
}

fn parse_paint(text: &str, ids: &HashMap<String, usize>) -> Option<Paint> {
    let keyword = text.to_ascii_lowercase();
    match keyword.as_str() {
        "none" | "context-fill" | "context-stroke" => return Some(Paint::Disabled),
        "currentcolor" => return Some(Paint::CurrentColor),
        _ => {}
    }
    if !keyword.starts_with("url(") {
        return parse_color(text).map(Paint::Color);
    }
    let close = text.find(')')?;
    let reference = text["url(".len()..close]
        .trim()
        .trim_matches(|character| character == '"' || character == '\'');
    let element = reference
        .strip_prefix('#')
        .and_then(|id| ids.get(id).copied());
    let rest = text[close + 1..].trim();
    let fallback = match rest.to_ascii_lowercase().as_str() {
        "" => PaintFallback::Missing,
        "none" => PaintFallback::Disabled,
        "currentcolor" => PaintFallback::CurrentColor,
        _ => PaintFallback::Color(parse_color(rest)?),
    };
    Some(Paint::Server { element, fallback })
}

// CSS colors: transparent, #rgb, #rgba, #rrggbb, #rrggbbaa, rgb() and rgba() with numbers or
// percentages, and named colors through GdkRgba; an icc-color suffix is ignored.
fn parse_color(text: &str) -> Option<[f64; 4]> {
    let text = text.trim();
    let text = text
        .find("icc-color(")
        .map_or(text, |position| text[..position].trim());
    if text.eq_ignore_ascii_case("transparent") {
        return Some(TRANSPARENT);
    }
    if let Some(hex) = text.strip_prefix('#') {
        return parse_hex_color(hex);
    }
    if let Some(open) = text.find('(') {
        let name = text[..open].trim().to_ascii_lowercase();
        let body = text[open + 1..].strip_suffix(')')?;
        return match name.as_str() {
            "rgb" | "rgba" => parse_rgb_function(body),
            _ => None,
        };
    }
    if !text.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return None;
    }
    let color = GdkRgba::parse(text).ok()?;
    Some([color.red, color.green, color.blue, color.alpha])
}

fn parse_hex_color(hex: &str) -> Option<[f64; 4]> {
    let digits = hex
        .chars()
        .map(|character| character.to_digit(HEX_RADIX).map(f64::from))
        .collect::<Option<Vec<_>>>()?;
    let channels: Vec<f64> = match digits.len() {
        SHORT_HEX_DIGITS | SHORT_HEX_ALPHA_DIGITS => {
            digits.iter().map(|digit| digit / MAX_HEX_NIBBLE).collect()
        }
        LONG_HEX_DIGITS | LONG_HEX_ALPHA_DIGITS => digits
            .chunks_exact(HEX_PAIR)
            .map(|pair| (pair[0] * f64::from(HEX_RADIX) + pair[1]) / CHANNEL_MAX)
            .collect(),
        _ => return None,
    };
    let mut color = BLACK;
    color[..channels.len()].copy_from_slice(&channels);
    Some(color)
}

fn parse_rgb_function(body: &str) -> Option<[f64; 4]> {
    let tokens: Vec<&str> = body
        .split(|character: char| {
            character == ',' || character == '/' || character.is_ascii_whitespace()
        })
        .filter(|token| !token.is_empty())
        .collect();
    if tokens.len() != RGB_COMPONENTS && tokens.len() != RGBA_COMPONENTS {
        return None;
    }
    let channel = |token: &str| match token.strip_suffix('%') {
        Some(percent) => parse_number(percent).map(|value| value / PERCENT_SCALE),
        None => parse_number(token).map(|value| value / CHANNEL_MAX),
    };
    let mut color = BLACK;
    for (index, token) in tokens.iter().enumerate() {
        let value = if index == RGB_COMPONENTS {
            parse_fraction(token)?
        } else {
            channel(token)?
        };
        color[index] = value.clamp(0.0, 1.0);
    }
    Some(color)
}

fn parse_number(text: &str) -> Option<f64> {
    let text = text.trim();
    let (value, end) = scan_number(text.as_bytes(), 0)?;
    (end == text.len()).then_some(value)
}

// A number or a percentage, returned as a fraction.
fn parse_fraction(text: &str) -> Option<f64> {
    let text = text.trim();
    match text.strip_suffix('%') {
        Some(percent) => parse_number(percent).map(|value| value / PERCENT_SCALE),
        None => parse_number(text),
    }
}

// SVG lengths: user units, absolute CSS units at 96 px per inch, em and ex at the default
// 16 px font size, and percentages kept relative to the viewport.
fn parse_length(text: &str) -> Option<Length> {
    let text = text.trim();
    let (value, end) = scan_number(text.as_bytes(), 0)?;
    let factor = match text[end..].to_ascii_lowercase().as_str() {
        "" | "px" => 1.0,
        "%" => return Some(Length::Relative(value / PERCENT_SCALE)),
        "pt" => CSS_PIXELS_PER_INCH / POINTS_PER_INCH,
        "pc" => CSS_PIXELS_PER_INCH / PICAS_PER_INCH,
        "mm" => CSS_PIXELS_PER_INCH / MILLIMETERS_PER_INCH,
        "cm" => CSS_PIXELS_PER_INCH / CENTIMETERS_PER_INCH,
        "in" => CSS_PIXELS_PER_INCH,
        "em" => DEFAULT_FONT_SIZE,
        "ex" => DEFAULT_FONT_SIZE * EX_PER_EM,
        _ => return None,
    };
    let value = value * factor;
    value.is_finite().then_some(Length::Absolute(value))
}

fn length_attribute(element: &Element, name: &str) -> Option<Length> {
    element
        .attributes
        .get(name)
        .and_then(|text| parse_length(text))
}

// SVG number grammar: sign, digits with optional fraction, optional exponent; finite only.
fn scan_number(bytes: &[u8], start: usize) -> Option<(f64, usize)> {
    let digits_from = |mut index: usize| {
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
        }
        index
    };
    let mut index = start;
    if matches!(bytes.get(index), Some(b'+' | b'-')) {
        index += 1;
    }
    let integer_end = digits_from(index);
    let mut digits = integer_end - index;
    index = integer_end;
    if bytes.get(index) == Some(&b'.') {
        let fraction_end = digits_from(index + 1);
        if fraction_end > index + 1 || digits > 0 {
            digits += fraction_end - index - 1;
            index = fraction_end;
        }
    }
    if digits == 0 {
        return None;
    }
    if matches!(bytes.get(index), Some(b'e' | b'E')) {
        let mut exponent = index + 1;
        if matches!(bytes.get(exponent), Some(b'+' | b'-')) {
            exponent += 1;
        }
        let exponent_end = digits_from(exponent);
        if exponent_end > exponent {
            index = exponent_end;
        }
    }
    let value: f64 = std::str::from_utf8(&bytes[start..index])
        .ok()?
        .parse()
        .ok()?;
    value.is_finite().then_some((value, index))
}

struct Scanner<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> Scanner<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            bytes: text.as_bytes(),
            position: 0,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.position).copied()
    }

    fn at_end(&self) -> bool {
        self.position >= self.bytes.len()
    }

    fn skip_whitespace(&mut self) {
        while self.peek().is_some_and(|byte| byte.is_ascii_whitespace()) {
            self.position += 1;
        }
    }

    fn skip_separator(&mut self) {
        self.skip_whitespace();
        if self.peek() == Some(b',') {
            self.position += 1;
            self.skip_whitespace();
        }
    }

    fn eat(&mut self, byte: u8) -> bool {
        let matched = self.peek() == Some(byte);
        if matched {
            self.position += 1;
        }
        matched
    }

    fn number(&mut self) -> Option<f64> {
        self.skip_separator();
        let (value, next) = scan_number(self.bytes, self.position)?;
        self.position = next;
        Some(value)
    }

    fn pair(&mut self) -> Option<[f64; 2]> {
        Some([self.number()?, self.number()?])
    }

    fn flag(&mut self) -> Option<bool> {
        self.skip_separator();
        let flag = match self.peek()? {
            b'0' => false,
            b'1' => true,
            _ => return None,
        };
        self.position += 1;
        Some(flag)
    }

    fn identifier(&mut self) -> &'a str {
        let start = self.position;
        while self.peek().is_some_and(|byte| byte.is_ascii_alphabetic()) {
            self.position += 1;
        }
        std::str::from_utf8(&self.bytes[start..self.position]).unwrap_or_default()
    }
}

fn parse_number_list(text: &str) -> Option<Vec<f64>> {
    let mut scanner = Scanner::new(text);
    let mut values = Vec::new();
    loop {
        scanner.skip_separator();
        if scanner.at_end() {
            return Some(values);
        }
        values.push(scanner.number()?);
    }
}

// Affine map x' = xx x + xy y + dx, y' = yx x + yy y + dy; SVG matrix(a b c d e f) order.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Matrix {
    xx: f64,
    yx: f64,
    xy: f64,
    yy: f64,
    dx: f64,
    dy: f64,
}

impl Matrix {
    const IDENTITY: Self = Self::new(1.0, 0.0, 0.0, 1.0, 0.0, 0.0);

    const fn new(xx: f64, yx: f64, xy: f64, yy: f64, dx: f64, dy: f64) -> Self {
        Self {
            xx,
            yx,
            xy,
            yy,
            dx,
            dy,
        }
    }

    const fn translation(dx: f64, dy: f64) -> Self {
        Self::new(1.0, 0.0, 0.0, 1.0, dx, dy)
    }

    const fn scaling(x: f64, y: f64) -> Self {
        Self::new(x, 0.0, 0.0, y, 0.0, 0.0)
    }

    fn rotation(radians: f64) -> Self {
        let (sine, cosine) = radians.sin_cos();
        Self::new(cosine, sine, -sine, cosine, 0.0, 0.0)
    }

    // Composition applying inner first, then self.
    fn multiply(self, inner: Self) -> Self {
        Self {
            xx: self.xx * inner.xx + self.xy * inner.yx,
            yx: self.yx * inner.xx + self.yy * inner.yx,
            xy: self.xx * inner.xy + self.xy * inner.yy,
            yy: self.yx * inner.xy + self.yy * inner.yy,
            dx: self.xx * inner.dx + self.xy * inner.dy + self.dx,
            dy: self.yx * inner.dx + self.yy * inner.dy + self.dy,
        }
    }

    fn vector(self) -> Option<VectorTransform> {
        VectorTransform::new(self.xx, self.xy, self.yx, self.yy, self.dx, self.dy).ok()
    }

    // Frobenius norm, an upper bound of the largest stretch used to scale user tolerances.
    fn norm(self) -> f64 {
        (self.xx * self.xx + self.xy * self.xy + self.yx * self.yx + self.yy * self.yy).sqrt()
    }

    fn is_invertible(self) -> bool {
        let determinant = self.xx * self.yy - self.xy * self.yx;
        determinant.is_finite() && determinant != 0.0
    }
}

// SVG transform lists; any syntax error rejects the whole attribute, like librsvg.
fn parse_transform(text: &str) -> Option<Matrix> {
    let mut scanner = Scanner::new(text);
    let mut matrix = Matrix::IDENTITY;
    loop {
        scanner.skip_separator();
        if scanner.at_end() {
            return Some(matrix);
        }
        let name = scanner.identifier();
        scanner.skip_whitespace();
        if !scanner.eat(b'(') {
            return None;
        }
        let mut arguments = Vec::new();
        loop {
            scanner.skip_separator();
            if scanner.eat(b')') {
                break;
            }
            if arguments.len() == MAX_TRANSFORM_ARGUMENTS {
                return None;
            }
            arguments.push(scanner.number()?);
        }
        let step = match (name, arguments.as_slice()) {
            ("matrix", &[xx, yx, xy, yy, dx, dy]) => Matrix::new(xx, yx, xy, yy, dx, dy),
            ("translate", &[dx]) => Matrix::translation(dx, 0.0),
            ("translate", &[dx, dy]) => Matrix::translation(dx, dy),
            ("scale", &[scale]) => Matrix::scaling(scale, scale),
            ("scale", &[x, y]) => Matrix::scaling(x, y),
            ("rotate", &[angle]) => Matrix::rotation(angle.to_radians()),
            ("rotate", &[angle, x, y]) => Matrix::translation(x, y)
                .multiply(Matrix::rotation(angle.to_radians()))
                .multiply(Matrix::translation(-x, -y)),
            ("skewX", &[angle]) => Matrix::new(1.0, 0.0, angle.to_radians().tan(), 1.0, 0.0, 0.0),
            ("skewY", &[angle]) => Matrix::new(1.0, angle.to_radians().tan(), 0.0, 1.0, 0.0, 0.0),
            _ => return None,
        };
        matrix = matrix.multiply(step);
    }
}

#[derive(Clone, Copy, Debug)]
struct ViewBox {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

// Alignment fractions per axis, or None for preserveAspectRatio none.
#[derive(Clone, Copy, Debug)]
struct AspectRatio {
    align: Option<(f64, f64)>,
    slice: bool,
}

fn parse_view_box(text: &str) -> Option<ViewBox> {
    match parse_number_list(text)?.as_slice() {
        &[x, y, width, height] if width > 0.0 && height > 0.0 => Some(ViewBox {
            x,
            y,
            width,
            height,
        }),
        _ => None,
    }
}

fn parse_aspect_ratio(text: Option<&String>) -> AspectRatio {
    let default = AspectRatio {
        align: Some((ALIGN_MID, ALIGN_MID)),
        slice: false,
    };
    let Some(text) = text else {
        return default;
    };
    let mut tokens = text.split_whitespace().peekable();
    if tokens.peek() == Some(&"defer") {
        tokens.next();
    }
    let fraction = |text: &str| match text {
        "Min" => Some(0.0),
        "Mid" => Some(ALIGN_MID),
        "Max" => Some(1.0),
        _ => None,
    };
    let align = match tokens.next() {
        Some("none") => None,
        Some(token) => {
            let parsed = token
                .strip_prefix('x')
                .and_then(|rest| rest.split_once('Y'))
                .and_then(|(x, y)| Some((fraction(x)?, fraction(y)?)));
            match parsed {
                Some(align) => Some(align),
                None => return default,
            }
        }
        None => return default,
    };
    let slice = match tokens.next() {
        None | Some("meet") => false,
        Some("slice") => true,
        Some(_) => return default,
    };
    AspectRatio { align, slice }
}

fn viewport_transform(
    view_box: ViewBox,
    aspect: AspectRatio,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
) -> Matrix {
    let scale_x = width / view_box.width;
    let scale_y = height / view_box.height;
    let Some((align_x, align_y)) = aspect.align else {
        return Matrix::new(
            scale_x,
            0.0,
            0.0,
            scale_y,
            x - view_box.x * scale_x,
            y - view_box.y * scale_y,
        );
    };
    let scale = if aspect.slice {
        scale_x.max(scale_y)
    } else {
        scale_x.min(scale_y)
    };
    Matrix::new(
        scale,
        0.0,
        0.0,
        scale,
        x + (width - view_box.width * scale) * align_x - view_box.x * scale,
        y + (height - view_box.height * scale) * align_y - view_box.y * scale,
    )
}

// librsvg-style intrinsic size; one absolute axis with a viewBox keeps the viewBox ratio.
fn intrinsic_size(root: &Element, view_box: Option<ViewBox>) -> Result<(f64, f64), SvgError> {
    let width = length_attribute(root, "width");
    let height = length_attribute(root, "height");
    let absolute = |length: Option<Length>| match length {
        Some(Length::Absolute(value)) => Some(value),
        _ => None,
    };
    let relative = |length: Option<Length>, extent: f64| match length {
        Some(Length::Relative(fraction)) => extent * fraction,
        _ => extent,
    };
    let size = match (absolute(width), absolute(height), view_box) {
        (Some(width), Some(height), _) => (width, height),
        (Some(width), None, Some(view_box)) => (width, width * view_box.height / view_box.width),
        (None, Some(height), Some(view_box)) => (height * view_box.width / view_box.height, height),
        (None, None, Some(view_box)) => (
            relative(width, view_box.width),
            relative(height, view_box.height),
        ),
        (width, height, None) => (
            width.unwrap_or(DEFAULT_INTRINSIC_SIZE),
            height.unwrap_or(DEFAULT_INTRINSIC_SIZE),
        ),
    };
    if !(size.0 > 0.0 && size.1 > 0.0 && size.0.is_finite() && size.1.is_finite()) {
        return Err(SvgError::InvalidDimensions);
    }
    Ok(size)
}

// Cascade priority: importance, origin level, selector specificity, then source order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum CascadeLevel {
    Presentation,
    Stylesheet,
    StyleAttribute,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct CascadeKey {
    important: bool,
    level: CascadeLevel,
    specificity: [u32; 3],
    order: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Combinator {
    Descendant,
    Child,
}

#[derive(Debug, Default)]
struct Compound {
    tag: Option<String>,
    id: Option<String>,
    classes: Vec<String>,
}

#[derive(Debug)]
struct Selector {
    compounds: Vec<Compound>,
    combinators: Vec<Combinator>,
    specificity: [u32; 3],
}

#[derive(Debug)]
struct Declaration {
    property: Property,
    value: Value,
    important: bool,
}

#[derive(Debug)]
struct Rule {
    selectors: Vec<Selector>,
    declarations: Vec<Declaration>,
    order: usize,
}

// Rules with type, universal, class and id compounds joined by descendant or child
// combinators; other selector syntax drops the rule, at-rules are skipped.
fn parse_stylesheet(text: &str, ids: &HashMap<String, usize>, rules: &mut Vec<Rule>) {
    let text = strip_css_comments(text);
    let mut rest = text.as_str();
    loop {
        rest = rest.trim_start();
        if rest.is_empty() || rules.len() >= MAX_STYLE_RULES {
            return;
        }
        if rest.starts_with('@') {
            let semicolon = rest.find(';');
            let block = rest.find('{');
            rest = match (semicolon, block) {
                (Some(end), block) if block.is_none_or(|block| end < block) => &rest[end + 1..],
                (_, Some(block)) => skip_css_block(&rest[block..]),
                _ => return,
            };
            continue;
        }
        let Some(open) = rest.find('{') else {
            return;
        };
        let prelude = &rest[..open];
        let body = &rest[open + 1..];
        let close = body.find('}').unwrap_or(body.len());
        rest = body.get(close + 1..).unwrap_or_default();
        let selectors = prelude
            .split(',')
            .map(parse_selector)
            .collect::<Option<Vec<_>>>();
        if let Some(selectors) = selectors {
            rules.push(Rule {
                selectors,
                declarations: parse_declarations(&body[..close], ids),
                order: PALETTE_RULE_COUNT + rules.len(),
            });
        }
    }
}

fn strip_css_comments(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(CSS_COMMENT_OPEN) {
        output.push_str(&rest[..start]);
        output.push(' ');
        let after = &rest[start + CSS_COMMENT_OPEN.len()..];
        rest = after
            .find(CSS_COMMENT_CLOSE)
            .map_or("", |end| &after[end + CSS_COMMENT_CLOSE.len()..]);
    }
    output.push_str(rest);
    output
        .replace(COMMENT_OPEN, " ")
        .replace(COMMENT_CLOSE, " ")
}

// Skip a balanced brace block starting at an opening brace.
fn skip_css_block(text: &str) -> &str {
    let mut depth = 0usize;
    for (index, character) in text.char_indices() {
        match character {
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return &text[index + 1..];
                }
            }
            _ => {}
        }
    }
    ""
}

fn parse_selector(text: &str) -> Option<Selector> {
    let bytes = text.trim().as_bytes();
    let mut compounds: Vec<Compound> = Vec::new();
    let mut combinators = Vec::new();
    let mut current: Option<Compound> = None;
    let mut pending: Option<Combinator> = None;
    let mut position = 0;
    while position < bytes.len() {
        let byte = bytes[position];
        if byte.is_ascii_whitespace() || byte == b'>' {
            if let Some(done) = current.take() {
                compounds.push(done);
            }
            if byte == b'>' {
                if compounds.is_empty() || pending == Some(Combinator::Child) {
                    return None;
                }
                pending = Some(Combinator::Child);
            } else if pending.is_none() && !compounds.is_empty() {
                pending = Some(Combinator::Descendant);
            }
            position += 1;
            continue;
        }
        if current.is_none() {
            if !compounds.is_empty() {
                combinators.push(pending.take().unwrap_or(Combinator::Descendant));
            }
            pending = None;
            current = Some(Compound::default());
        }
        let compound = current.as_mut()?;
        position = match byte {
            b'*' if compound.tag.is_none() && compound.classes.is_empty() => position + 1,
            b'.' => {
                let (name, next) = css_identifier(bytes, position + 1)?;
                compound.classes.push(name);
                next
            }
            b'#' => {
                let (name, next) = css_identifier(bytes, position + 1)?;
                compound.id = Some(name);
                next
            }
            _ if compound.tag.is_none() && compound.classes.is_empty() && compound.id.is_none() => {
                let (name, next) = css_identifier(bytes, position)?;
                compound.tag = Some(name);
                next
            }
            _ => return None,
        };
    }
    match current {
        Some(done) => compounds.push(done),
        None if pending == Some(Combinator::Child) => return None,
        None => {}
    }
    if compounds.is_empty()
        || compounds.len() > MAX_SELECTOR_COMPOUNDS
        || combinators.len() + 1 != compounds.len()
    {
        return None;
    }
    let count = |value: usize| u32::try_from(value).unwrap_or(u32::MAX);
    let specificity = [
        count(compounds.iter().filter(|c| c.id.is_some()).count()),
        count(compounds.iter().map(|c| c.classes.len()).sum()),
        count(compounds.iter().filter(|c| c.tag.is_some()).count()),
    ];
    Some(Selector {
        compounds,
        combinators,
        specificity,
    })
}

fn css_identifier(bytes: &[u8], start: usize) -> Option<(String, usize)> {
    let mut end = start;
    while bytes.get(end).is_some_and(|byte| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | 0x80..=u8::MAX)
    }) {
        end += 1;
    }
    if end == start || bytes[start].is_ascii_digit() {
        return None;
    }
    String::from_utf8(bytes[start..end].to_vec())
        .ok()
        .map(|name| (name, end))
}

fn compound_matches(element: &Element, compound: &Compound) -> bool {
    compound.tag.as_ref().is_none_or(|tag| *tag == element.name)
        && compound
            .id
            .as_ref()
            .is_none_or(|id| element.attributes.get("id") == Some(id))
        && compound
            .classes
            .iter()
            .all(|class| element.classes.contains(class))
}

fn selector_matches(elements: &[Element], index: usize, selector: &Selector, at: usize) -> bool {
    if !compound_matches(&elements[index], &selector.compounds[at]) {
        return false;
    }
    if at == 0 {
        return true;
    }
    let mut ancestor = elements[index].parent;
    match selector.combinators[at - 1] {
        Combinator::Child => {
            ancestor.is_some_and(|parent| selector_matches(elements, parent, selector, at - 1))
        }
        Combinator::Descendant => {
            while let Some(parent) = ancestor {
                if selector_matches(elements, parent, selector, at - 1) {
                    return true;
                }
                ancestor = elements[parent].parent;
            }
            false
        }
    }
}

// Split on semicolons outside parentheses and quotes; names are ASCII case-insensitive.
fn parse_declarations(text: &str, ids: &HashMap<String, usize>) -> Vec<Declaration> {
    let mut pieces = Vec::new();
    let mut depth = 0usize;
    let mut quote = None;
    let mut start = 0;
    for (index, character) in text.char_indices() {
        match (quote, character) {
            (Some(open), _) if character == open => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(character),
            (None, '(') => depth += 1,
            (None, ')') => depth = depth.saturating_sub(1),
            (None, ';') if depth == 0 => {
                pieces.push(&text[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    pieces.push(&text[start..]);
    pieces
        .into_iter()
        .filter_map(|piece| {
            let (name, value) = piece.split_once(':')?;
            let property = Property::from_name(&name.trim().to_ascii_lowercase())?;
            let (value, important) = split_important(value);
            Some(Declaration {
                property,
                value: parse_value(property, value, ids)?,
                important,
            })
        })
        .collect()
}

fn split_important(value: &str) -> (&str, bool) {
    if let Some(position) = value.rfind('!') {
        if value[position + 1..]
            .trim()
            .eq_ignore_ascii_case("important")
        {
            return (value[..position].trim(), true);
        }
    }
    (value.trim(), false)
}

fn apply_cascade(elements: &mut [Element], rules: &[Rule], ids: &HashMap<String, usize>) {
    let cascaded: Vec<_> = (0..elements.len())
        .map(|index| specified_values(elements, index, rules, ids))
        .collect();
    for (element, (specified, fill_key)) in elements.iter_mut().zip(cascaded) {
        element.specified = specified;
        element.fill_key = fill_key;
    }
}

// Winning valid declaration per property from presentation attributes, matching style sheet
// rules and the style attribute.
fn specified_values(
    elements: &[Element],
    index: usize,
    rules: &[Rule],
    ids: &HashMap<String, usize>,
) -> (Vec<(Property, Value)>, Option<CascadeKey>) {
    let element = &elements[index];
    let mut winners: Vec<(Property, CascadeKey, Value)> = Vec::new();
    let mut consider = |property: Property, key: CascadeKey, value: Value| match winners
        .iter_mut()
        .find(|winner| winner.0 == property)
    {
        Some(winner) if key >= winner.1 => *winner = (property, key, value),
        Some(_) => {}
        None => winners.push((property, key, value)),
    };
    for (order, (name, text)) in element.attributes.iter().enumerate() {
        if let Some(property) = Property::from_name(name) {
            if let Some(value) = parse_value(property, text, ids) {
                let key = CascadeKey {
                    important: false,
                    level: CascadeLevel::Presentation,
                    specificity: [0; 3],
                    order,
                };
                consider(property, key, value);
            }
        }
    }
    for rule in rules {
        let specificity = rule
            .selectors
            .iter()
            .filter(|selector| {
                selector_matches(elements, index, selector, selector.compounds.len() - 1)
            })
            .map(|selector| selector.specificity)
            .max();
        let Some(specificity) = specificity else {
            continue;
        };
        for declaration in &rule.declarations {
            let key = CascadeKey {
                important: declaration.important,
                level: CascadeLevel::Stylesheet,
                specificity,
                order: rule.order,
            };
            consider(declaration.property, key, declaration.value.clone());
        }
    }
    if let Some(style) = element.attributes.get("style") {
        for (order, declaration) in parse_declarations(style, ids).into_iter().enumerate() {
            let key = CascadeKey {
                important: declaration.important,
                level: CascadeLevel::StyleAttribute,
                specificity: [0; 3],
                order,
            };
            consider(declaration.property, key, declaration.value);
        }
    }
    let fill_key = winners
        .iter()
        .find(|winner| winner.0 == Property::Fill)
        .map(|winner| winner.1);
    let specified = winners
        .into_iter()
        .map(|(property, _, value)| (property, value))
        .collect();
    (specified, fill_key)
}

// GTK's !important palette rules beat the cascade unless the document's own winning fill
// declaration has a higher key; later class rules beat earlier ones at equal specificity.
fn palette_fill(palette: &SvgSymbolicPalette, element: &Element) -> Option<[f64; 4]> {
    let typed = matches!(
        element.kind,
        ElementKind::Rect | ElementKind::Circle | ElementKind::Path
    );
    let candidates = [
        (typed, TYPE_SPECIFICITY, palette.foreground),
        (
            has_class(element, WARNING_CLASS),
            CLASS_SPECIFICITY,
            palette.warning,
        ),
        (
            has_class(element, ERROR_CLASS),
            CLASS_SPECIFICITY,
            palette.error,
        ),
        (
            has_class(element, SUCCESS_CLASS),
            CLASS_SPECIFICITY,
            palette.success,
        ),
    ];
    let (key, color) = candidates
        .into_iter()
        .enumerate()
        .filter(|(_, (matched, _, _))| *matched)
        .map(|(order, (_, specificity, color))| {
            let key = CascadeKey {
                important: true,
                level: CascadeLevel::Stylesheet,
                specificity,
                order,
            };
            (key, color)
        })
        .max_by_key(|(key, _)| *key)?;
    if element.fill_key.is_some_and(|existing| existing > key) {
        return None;
    }
    let quantize = |value: f64| {
        let value = if value.is_finite() { value } else { 0.0 };
        (value.clamp(0.0, 1.0) * CHANNEL_MAX + HALF).floor() / CHANNEL_MAX
    };
    let [red, green, blue, alpha] = color;
    let alpha = if alpha.is_finite() { alpha } else { 0.0 };
    Some([
        quantize(red),
        quantize(green),
        quantize(blue),
        alpha.clamp(0.0, 1.0),
    ])
}

fn has_class(element: &Element, class: &str) -> bool {
    element.classes.iter().any(|name| name == class)
}

// Computed values; display, opacity, stop-color and stop-opacity are not inherited.
#[derive(Clone, Debug)]
struct Style {
    fill: Paint,
    fill_opacity: f64,
    fill_rule: PathFillRule,
    stroke: Paint,
    stroke_width: Length,
    stroke_opacity: f64,
    cap: StrokeCap,
    join: StrokeJoin,
    miter_limit: f64,
    dashes: Option<Arc<[Length]>>,
    dash_offset: Length,
    color: [f64; 4],
    visible: bool,
    display: bool,
    opacity: f64,
    stop_color: ColorValue,
    stop_opacity: f64,
}

impl Style {
    fn initial() -> Self {
        Self {
            fill: Paint::Color(BLACK),
            fill_opacity: 1.0,
            fill_rule: PathFillRule::NonZero,
            stroke: Paint::Disabled,
            stroke_width: Length::Absolute(1.0),
            stroke_opacity: 1.0,
            cap: StrokeCap::Butt,
            join: StrokeJoin::Miter,
            miter_limit: DEFAULT_MITER_LIMIT,
            dashes: None,
            dash_offset: Length::Absolute(0.0),
            color: BLACK,
            visible: true,
            display: true,
            opacity: 1.0,
            stop_color: ColorValue::Rgba(BLACK),
            stop_opacity: 1.0,
        }
    }

    fn derive(parent: &Self, specified: &[(Property, Value)]) -> Self {
        let mut style = Self {
            display: true,
            opacity: 1.0,
            stop_color: ColorValue::Rgba(BLACK),
            stop_opacity: 1.0,
            ..parent.clone()
        };
        for (property, value) in specified {
            style.apply(*property, value, parent);
        }
        style
    }

    fn apply(&mut self, property: Property, value: &Value, parent: &Self) {
        match (property, value) {
            (_, Value::Inherit) => self.inherit(property, parent),
            (Property::Fill, Value::Paint(paint)) => self.fill = *paint,
            (Property::Stroke, Value::Paint(paint)) => self.stroke = *paint,
            (Property::FillOpacity, Value::Number(value)) => self.fill_opacity = *value,
            (Property::StrokeOpacity, Value::Number(value)) => self.stroke_opacity = *value,
            (Property::Opacity, Value::Number(value)) => self.opacity = *value,
            (Property::StopOpacity, Value::Number(value)) => self.stop_opacity = *value,
            (Property::StrokeMiterlimit, Value::Number(value)) => self.miter_limit = *value,
            (Property::FillRule, Value::Rule(rule)) => self.fill_rule = *rule,
            (Property::StrokeWidth, Value::Length(length)) => self.stroke_width = *length,
            (Property::StrokeDashoffset, Value::Length(length)) => self.dash_offset = *length,
            (Property::StrokeLinecap, Value::Cap(cap)) => self.cap = *cap,
            (Property::StrokeLinejoin, Value::Join(join)) => self.join = *join,
            (Property::StrokeDasharray, Value::Dashes(dashes)) => self.dashes = dashes.clone(),
            (Property::Color, Value::Color(ColorValue::Current)) => self.color = parent.color,
            (Property::Color, Value::Color(ColorValue::Rgba(color))) => self.color = *color,
            (Property::StopColor, Value::Color(color)) => self.stop_color = *color,
            (Property::Display, Value::Flag(flag)) => self.display = *flag,
            (Property::Visibility, Value::Flag(flag)) => self.visible = *flag,
            _ => {}
        }
    }

    fn inherit(&mut self, property: Property, parent: &Self) {
        match property {
            Property::Fill => self.fill = parent.fill,
            Property::FillOpacity => self.fill_opacity = parent.fill_opacity,
            Property::FillRule => self.fill_rule = parent.fill_rule,
            Property::Stroke => self.stroke = parent.stroke,
            Property::StrokeWidth => self.stroke_width = parent.stroke_width,
            Property::StrokeOpacity => self.stroke_opacity = parent.stroke_opacity,
            Property::StrokeLinecap => self.cap = parent.cap,
            Property::StrokeLinejoin => self.join = parent.join,
            Property::StrokeMiterlimit => self.miter_limit = parent.miter_limit,
            Property::StrokeDasharray => self.dashes = parent.dashes.clone(),
            Property::StrokeDashoffset => self.dash_offset = parent.dash_offset,
            Property::Opacity => self.opacity = parent.opacity,
            Property::Color => self.color = parent.color,
            Property::Display => self.display = parent.display,
            Property::Visibility => self.visible = parent.visible,
            Property::StopColor => self.stop_color = parent.stop_color,
            Property::StopOpacity => self.stop_opacity = parent.stop_opacity,
        }
    }
}

// Path construction in user units with SVG current-point, subpath and reflection state.
struct Outline {
    commands: Vec<PathCommand>,
    current: [f64; 2],
    start: [f64; 2],
    cubic_control: Option<[f64; 2]>,
    quadratic_control: Option<[f64; 2]>,
    reopen: bool,
    valid: bool,
}

impl Outline {
    fn new() -> Self {
        Self {
            commands: Vec::new(),
            current: [0.0; 2],
            start: [0.0; 2],
            cubic_control: None,
            quadratic_control: None,
            reopen: false,
            valid: true,
        }
    }

    fn push(&mut self, command: Option<PathCommand>) {
        match command {
            Some(command) if self.valid => self.commands.push(command),
            _ => self.valid = false,
        }
    }

    fn point(point: [f64; 2]) -> Option<PathPoint> {
        PathPoint::new(point[0], point[1]).ok()
    }

    fn move_to(&mut self, point: [f64; 2]) {
        self.push(Self::point(point).map(PathCommand::Move));
        self.current = point;
        self.start = point;
        self.reopen = false;
        self.cubic_control = None;
        self.quadratic_control = None;
    }

    // A drawing command after closepath starts a new subpath at the closed start point.
    fn begin_segment(&mut self) {
        if self.reopen {
            self.reopen = false;
            self.push(Self::point(self.start).map(PathCommand::Move));
        }
    }

    fn line_to(&mut self, point: [f64; 2]) {
        self.begin_segment();
        self.push(Self::point(point).map(PathCommand::Line));
        self.current = point;
        self.cubic_control = None;
        self.quadratic_control = None;
    }

    fn cubic_to(&mut self, first: [f64; 2], second: [f64; 2], end: [f64; 2]) {
        self.begin_segment();
        let command = Self::point(first).and_then(|control_one| {
            Some(PathCommand::Cubic {
                control_one,
                control_two: Self::point(second)?,
                end: Self::point(end)?,
            })
        });
        self.push(command);
        self.current = end;
        self.cubic_control = Some(second);
        self.quadratic_control = None;
    }

    fn quadratic_to(&mut self, control: [f64; 2], end: [f64; 2]) {
        self.begin_segment();
        let command = Self::point(control).and_then(|control| {
            Some(PathCommand::Quadratic {
                control,
                end: Self::point(end)?,
            })
        });
        self.push(command);
        self.current = end;
        self.quadratic_control = Some(control);
        self.cubic_control = None;
    }

    fn close(&mut self) {
        if !self.commands.is_empty() {
            self.push(Some(PathCommand::Close));
        }
        self.current = self.start;
        self.reopen = true;
        self.cubic_control = None;
        self.quadratic_control = None;
    }

    fn reflected(&self, control: Option<[f64; 2]>) -> [f64; 2] {
        control.map_or(self.current, |control| {
            [
                self.current[0] + (self.current[0] - control[0]),
                self.current[1] + (self.current[1] - control[1]),
            ]
        })
    }

    // Endpoint-to-center conversion with radius correction, per the SVG implementation notes.
    fn arc_to(&mut self, radii: [f64; 2], degrees: f64, large: bool, sweep: bool, end: [f64; 2]) {
        let start = self.current;
        if start == end {
            return;
        }
        let (mut rx, mut ry) = (radii[0].abs(), radii[1].abs());
        if rx == 0.0 || ry == 0.0 {
            self.line_to(end);
            return;
        }
        let phi = degrees.to_radians();
        let (sine, cosine) = phi.sin_cos();
        let half_dx = (start[0] - end[0]) * HALF;
        let half_dy = (start[1] - end[1]) * HALF;
        let x1 = cosine * half_dx + sine * half_dy;
        let y1 = -sine * half_dx + cosine * half_dy;
        let lambda = (x1 * x1) / (rx * rx) + (y1 * y1) / (ry * ry);
        if lambda > 1.0 {
            rx *= lambda.sqrt();
            ry *= lambda.sqrt();
        }
        let numerator = rx * rx * ry * ry - rx * rx * y1 * y1 - ry * ry * x1 * x1;
        let denominator = rx * rx * y1 * y1 + ry * ry * x1 * x1;
        let mut coefficient = (numerator / denominator).max(0.0).sqrt();
        if large == sweep {
            coefficient = -coefficient;
        }
        let center_x1 = coefficient * rx * y1 / ry;
        let center_y1 = -coefficient * ry * x1 / rx;
        let center = [
            cosine * center_x1 - sine * center_y1 + (start[0] + end[0]) * HALF,
            sine * center_x1 + cosine * center_y1 + (start[1] + end[1]) * HALF,
        ];
        let angle =
            |ux: f64, uy: f64, vx: f64, vy: f64| (ux * vy - uy * vx).atan2(ux * vx + uy * vy);
        let u = [(x1 - center_x1) / rx, (y1 - center_y1) / ry];
        let v = [(-x1 - center_x1) / rx, (-y1 - center_y1) / ry];
        let theta = angle(1.0, 0.0, u[0], u[1]);
        let mut delta = angle(u[0], u[1], v[0], v[1]);
        if !sweep && delta > 0.0 {
            delta -= TAU;
        } else if sweep && delta < 0.0 {
            delta += TAU;
        }
        self.elliptic_arc(center, [rx, ry], phi, theta, delta, end);
    }

    // Cubic segments of at most a quarter turn; the last one ends exactly at end.
    fn elliptic_arc(
        &mut self,
        center: [f64; 2],
        radii: [f64; 2],
        phi: f64,
        theta: f64,
        delta: f64,
        end: [f64; 2],
    ) {
        if !delta.is_finite() || !theta.is_finite() {
            self.valid = false;
            return;
        }
        let (sine, cosine) = phi.sin_cos();
        let point = |angle: f64| {
            let (s, c) = angle.sin_cos();
            [
                center[0] + radii[0] * c * cosine - radii[1] * s * sine,
                center[1] + radii[0] * c * sine + radii[1] * s * cosine,
            ]
        };
        let derivative = |angle: f64| {
            let (s, c) = angle.sin_cos();
            [
                -radii[0] * s * cosine - radii[1] * c * sine,
                -radii[0] * s * sine + radii[1] * c * cosine,
            ]
        };
        let segments = (delta.abs() / FRAC_PI_2).ceil().max(1.0) as usize;
        let step = delta / segments as f64;
        let factor = ARC_CONTROL_FACTOR * (step / ARC_TANGENT_DIVISOR).tan();
        for segment in 0..segments {
            let from = theta + step * segment as f64;
            let to = from + step;
            let start = point(from);
            let target = if segment + 1 == segments {
                end
            } else {
                point(to)
            };
            let start_tangent = derivative(from);
            let end_tangent = derivative(to);
            self.cubic_to(
                [
                    start[0] + factor * start_tangent[0],
                    start[1] + factor * start_tangent[1],
                ],
                [
                    target[0] - factor * end_tangent[0],
                    target[1] - factor * end_tangent[1],
                ],
                target,
            );
        }
    }
}

// Complete SVG path grammar; parsing stops at the first error and keeps preceding segments.
fn parse_path_data(data: &str) -> Vec<PathCommand> {
    let mut scanner = Scanner::new(data);
    let mut outline = Outline::new();
    let mut previous: Option<u8> = None;
    loop {
        scanner.skip_whitespace();
        let Some(byte) = scanner.peek() else {
            break;
        };
        let command = if byte.is_ascii_alphabetic() {
            scanner.position += 1;
            byte
        } else {
            match previous {
                Some(b'M') => b'L',
                Some(b'm') => b'l',
                Some(b'Z' | b'z') | None => break,
                Some(other) => other,
            }
        };
        if previous.is_none() && !matches!(command, b'M' | b'm') {
            break;
        }
        if !path_command(&mut scanner, &mut outline, command) || !outline.valid {
            break;
        }
        previous = Some(command);
    }
    outline.commands
}

fn path_command(scanner: &mut Scanner<'_>, outline: &mut Outline, command: u8) -> bool {
    let origin = if command.is_ascii_lowercase() {
        outline.current
    } else {
        [0.0; 2]
    };
    let offset = |point: [f64; 2]| [point[0] + origin[0], point[1] + origin[1]];
    match command.to_ascii_uppercase() {
        b'M' => {
            let Some(point) = scanner.pair() else {
                return false;
            };
            outline.move_to(offset(point));
        }
        b'L' => {
            let Some(point) = scanner.pair() else {
                return false;
            };
            outline.line_to(offset(point));
        }
        b'H' => {
            let Some(x) = scanner.number() else {
                return false;
            };
            outline.line_to([x + origin[0], outline.current[1]]);
        }
        b'V' => {
            let Some(y) = scanner.number() else {
                return false;
            };
            outline.line_to([outline.current[0], y + origin[1]]);
        }
        b'C' => {
            let (Some(first), Some(second), Some(end)) =
                (scanner.pair(), scanner.pair(), scanner.pair())
            else {
                return false;
            };
            outline.cubic_to(offset(first), offset(second), offset(end));
        }
        b'S' => {
            let first = outline.reflected(outline.cubic_control);
            let (Some(second), Some(end)) = (scanner.pair(), scanner.pair()) else {
                return false;
            };
            outline.cubic_to(first, offset(second), offset(end));
        }
        b'Q' => {
            let (Some(control), Some(end)) = (scanner.pair(), scanner.pair()) else {
                return false;
            };
            outline.quadratic_to(offset(control), offset(end));
        }
        b'T' => {
            let control = outline.reflected(outline.quadratic_control);
            let Some(end) = scanner.pair() else {
                return false;
            };
            outline.quadratic_to(control, offset(end));
        }
        b'A' => {
            let (Some(rx), Some(ry), Some(angle), Some(large), Some(sweep), Some(end)) = (
                scanner.number(),
                scanner.number(),
                scanner.number(),
                scanner.flag(),
                scanner.flag(),
                scanner.pair(),
            ) else {
                return false;
            };
            outline.arc_to([rx, ry], angle, large, sweep, offset(end));
        }
        b'Z' => outline.close(),
        _ => return false,
    }
    true
}

// Outline of a basic shape in user units; None or empty when the shape is not rendered.
fn shape_outline(element: &Element, viewport: Viewport) -> Option<Vec<PathCommand>> {
    let get = |name: &str, axis: Axis| {
        length_attribute(element, name).map_or(0.0, |length| length.resolve(axis, viewport))
    };
    let radius = |name: &str, axis: Axis| {
        length_attribute(element, name)
            .map(|length| length.resolve(axis, viewport))
            .filter(|value| *value >= 0.0)
    };
    let mut outline = Outline::new();
    match element.kind {
        ElementKind::Path => return Some(parse_path_data(element.attributes.get("d")?)),
        ElementKind::Rect => {
            let (x, y) = (get("x", Axis::Horizontal), get("y", Axis::Vertical));
            let width = get("width", Axis::Horizontal);
            let height = get("height", Axis::Vertical);
            if !(width > 0.0 && height > 0.0) {
                return None;
            }
            let (rx, ry) = match (radius("rx", Axis::Horizontal), radius("ry", Axis::Vertical)) {
                (None, None) => (0.0, 0.0),
                (Some(r), None) | (None, Some(r)) => (r, r),
                (Some(rx), Some(ry)) => (rx, ry),
            };
            let (rx, ry) = ((rx).min(width * HALF), (ry).min(height * HALF));
            if rx > 0.0 && ry > 0.0 {
                rounded_rect(&mut outline, [x, y, width, height], [rx, ry]);
            } else {
                outline.move_to([x, y]);
                outline.line_to([x + width, y]);
                outline.line_to([x + width, y + height]);
                outline.line_to([x, y + height]);
                outline.close();
            }
        }
        ElementKind::Circle | ElementKind::Ellipse => {
            let center = [get("cx", Axis::Horizontal), get("cy", Axis::Vertical)];
            let radii = if element.kind == ElementKind::Circle {
                let r = get("r", Axis::Diagonal);
                [r, r]
            } else {
                match (radius("rx", Axis::Horizontal), radius("ry", Axis::Vertical)) {
                    (Some(rx), Some(ry)) => [rx, ry],
                    (Some(r), None) | (None, Some(r)) => [r, r],
                    (None, None) => return None,
                }
            };
            if !(radii[0] > 0.0 && radii[1] > 0.0) {
                return None;
            }
            let start = [center[0] + radii[0], center[1]];
            outline.move_to(start);
            outline.elliptic_arc(center, radii, 0.0, 0.0, TAU, start);
            outline.close();
        }
        ElementKind::Line => {
            outline.move_to([get("x1", Axis::Horizontal), get("y1", Axis::Vertical)]);
            outline.line_to([get("x2", Axis::Horizontal), get("y2", Axis::Vertical)]);
        }
        ElementKind::Polyline | ElementKind::Polygon => {
            let points = element
                .attributes
                .get("points")
                .map(|text| points_prefix(text))
                .unwrap_or_default();
            let mut pairs = points.chunks_exact(PAIR);
            let first = pairs.next()?;
            outline.move_to([first[0], first[1]]);
            for pair in pairs {
                outline.line_to([pair[0], pair[1]]);
            }
            if element.kind == ElementKind::Polygon {
                outline.close();
            }
        }
        _ => return None,
    }
    outline.valid.then_some(outline.commands)
}

// Numbers of a points list up to the first syntax error.
fn points_prefix(text: &str) -> Vec<f64> {
    let mut scanner = Scanner::new(text);
    let mut values = Vec::new();
    while let Some(value) = scanner.number() {
        values.push(value);
    }
    values
}

fn rounded_rect(outline: &mut Outline, rect: [f64; 4], radii: [f64; 2]) {
    let [x, y, width, height] = rect;
    let [rx, ry] = radii;
    let right = x + width;
    let bottom = y + height;
    outline.move_to([x + rx, y]);
    outline.line_to([right - rx, y]);
    outline.elliptic_arc(
        [right - rx, y + ry],
        radii,
        0.0,
        -FRAC_PI_2,
        FRAC_PI_2,
        [right, y + ry],
    );
    outline.line_to([right, bottom - ry]);
    outline.elliptic_arc(
        [right - rx, bottom - ry],
        radii,
        0.0,
        0.0,
        FRAC_PI_2,
        [right - rx, bottom],
    );
    outline.line_to([x + rx, bottom]);
    outline.elliptic_arc(
        [x + rx, bottom - ry],
        radii,
        0.0,
        FRAC_PI_2,
        FRAC_PI_2,
        [x, bottom - ry],
    );
    outline.line_to([x, y + ry]);
    outline.elliptic_arc([x + rx, y + ry], radii, 0.0, PI, FRAC_PI_2, [x + rx, y]);
    outline.close();
}

// Half-open device pixel rectangle covered by one fill.
#[derive(Clone, Copy, Debug)]
struct PixelArea {
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
}

impl PixelArea {
    fn from_bounds(bounds: PathBounds, dimensions: PixelDimensions) -> Option<Self> {
        let left = bounds.minimum().x().floor().max(0.0);
        let top = bounds.minimum().y().floor().max(0.0);
        let right = bounds
            .maximum()
            .x()
            .ceil()
            .min(f64::from(dimensions.width()));
        let bottom = bounds
            .maximum()
            .y()
            .ceil()
            .min(f64::from(dimensions.height()));
        (left < right && top < bottom).then(|| Self {
            left: left as u32,
            top: top as u32,
            right: right as u32,
            bottom: bottom as u32,
        })
    }

    fn intersects(self, other: Self) -> bool {
        self.left < other.right
            && other.left < self.right
            && self.top < other.bottom
            && other.top < self.bottom
    }

    fn union(self, other: Self) -> Self {
        Self {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }
}

#[derive(Debug)]
struct PendingFill {
    fill: VectorPaintFill,
    area: PixelArea,
    fallback: ProfiledColor,
}

#[derive(Clone, Copy, Debug)]
struct UseSize {
    width: Option<Length>,
    height: Option<Length>,
}

// Render state: layer stack of premultiplied encoded sRGB pixels and a batch of fills whose
// pixel areas are disjoint, so one scene per batch composites like separate cairo fills.
struct Renderer<'a> {
    document: &'a DocumentData,
    palette: Option<&'a SvgSymbolicPalette>,
    dimensions: PixelDimensions,
    canvas: PathBounds,
    layers: Vec<Vec<[f32; 4]>>,
    batch: Vec<PendingFill>,
    batch_edges: usize,
    batch_stops: usize,
    use_stack: Vec<usize>,
    depth: usize,
    visits: usize,
    operations: usize,
}

impl<'a> Renderer<'a> {
    fn new(
        document: &'a DocumentData,
        palette: Option<&'a SvgSymbolicPalette>,
        dimensions: PixelDimensions,
    ) -> Result<Self, SvgError> {
        let corner = |x: f64, y: f64| PathPoint::new(x, y).map_err(|_| SvgError::InvalidRenderSize);
        let canvas = PathBounds::from_corners(
            corner(0.0, 0.0)?,
            corner(
                f64::from(dimensions.width()),
                f64::from(dimensions.height()),
            )?,
        )
        .ok_or(SvgError::InvalidRenderSize)?;
        let pixels =
            usize::try_from(dimensions.pixel_count()).map_err(|_| SvgError::InvalidRenderSize)?;
        Ok(Self {
            document,
            palette,
            dimensions,
            canvas,
            layers: vec![vec![[0.0; 4]; pixels]],
            batch: Vec::new(),
            batch_edges: 0,
            batch_stops: 0,
            use_stack: Vec::new(),
            depth: 0,
            visits: 0,
            operations: 0,
        })
    }

    fn element_style(&self, index: usize, parent: &Style) -> Style {
        let element = &self.document.elements[index];
        let mut style = Style::derive(parent, &element.specified);
        if let Some(palette) = self.palette {
            if let Some(color) = palette_fill(palette, element) {
                style.fill = Paint::Color(color);
            }
        }
        style
    }

    fn render_group(
        &mut self,
        style: &Style,
        ctm: Matrix,
        viewport: Viewport,
        children: &[usize],
    ) -> Result<(), SvgError> {
        if !(style.opacity > 0.0) {
            return Ok(());
        }
        let layered = style.opacity < 1.0;
        if layered {
            self.push_layer()?;
        }
        for &child in children {
            self.render_element(child, style, ctm, viewport, None)?;
        }
        if layered {
            self.pop_layer(style.opacity)?;
        }
        Ok(())
    }

    // Draw one element subtree; instance is set when a use element instantiates the target.
    fn render_element(
        &mut self,
        index: usize,
        parent: &Style,
        ctm: Matrix,
        viewport: Viewport,
        instance: Option<UseSize>,
    ) -> Result<(), SvgError> {
        let document = self.document;
        let element = &document.elements[index];
        let symbol = element.kind == ElementKind::Symbol && instance.is_some();
        if !element.kind.is_graphic() && !symbol {
            return Ok(());
        }
        self.visits += 1;
        if self.visits > MAX_VISITED_ELEMENTS {
            return Err(SvgError::LimitExceeded("visited elements"));
        }
        if self.depth >= MAX_RENDER_DEPTH {
            return Err(SvgError::LimitExceeded("render depth"));
        }
        self.depth += 1;
        let result = self.render_element_body(index, parent, ctm, viewport, instance);
        self.depth -= 1;
        result
    }

    fn render_element_body(
        &mut self,
        index: usize,
        parent: &Style,
        ctm: Matrix,
        viewport: Viewport,
        instance: Option<UseSize>,
    ) -> Result<(), SvgError> {
        let document = self.document;
        let element = &document.elements[index];
        let style = self.element_style(index, parent);
        if !style.display {
            return Ok(());
        }
        let ctm = ctm.multiply(element.transform);
        match element.kind {
            ElementKind::Svg | ElementKind::Symbol => {
                self.render_viewport(index, &style, ctm, viewport, instance)
            }
            ElementKind::Group => self.render_group(&style, ctm, viewport, &element.children),
            ElementKind::Switch => {
                let chosen = element.children.iter().position(|&child| {
                    let candidate = &document.elements[child];
                    candidate.kind.is_graphic()
                        && !candidate.attributes.contains_key("requiredExtensions")
                });
                let children =
                    chosen.map_or(&[][..], |position| &element.children[position..=position]);
                self.render_group(&style, ctm, viewport, children)
            }
            ElementKind::Use => self.render_use(index, &style, ctm, viewport),
            _ => self.render_shape(index, &style, ctm, viewport),
        }
    }

    // Nested svg or use-instantiated symbol: x/y/width/height viewport plus viewBox mapping.
    fn render_viewport(
        &mut self,
        index: usize,
        style: &Style,
        ctm: Matrix,
        viewport: Viewport,
        instance: Option<UseSize>,
    ) -> Result<(), SvgError> {
        let document = self.document;
        let element = &document.elements[index];
        let symbol = element.kind == ElementKind::Symbol;
        let own = |name: &str| {
            if symbol {
                None
            } else {
                length_attribute(element, name)
            }
        };
        let x = own("x").map_or(0.0, |length| length.resolve(Axis::Horizontal, viewport));
        let y = own("y").map_or(0.0, |length| length.resolve(Axis::Vertical, viewport));
        let width = instance
            .and_then(|size| size.width)
            .or_else(|| own("width"))
            .unwrap_or(Length::Relative(1.0))
            .resolve(Axis::Horizontal, viewport);
        let height = instance
            .and_then(|size| size.height)
            .or_else(|| own("height"))
            .unwrap_or(Length::Relative(1.0))
            .resolve(Axis::Vertical, viewport);
        if !(width > 0.0 && height > 0.0) {
            return Ok(());
        }
        let view_box = element
            .attributes
            .get("viewBox")
            .and_then(|text| parse_view_box(text));
        let (transform, inner) = match view_box {
            Some(view_box) => (
                viewport_transform(
                    view_box,
                    parse_aspect_ratio(element.attributes.get("preserveAspectRatio")),
                    x,
                    y,
                    width,
                    height,
                ),
                Viewport {
                    width: view_box.width,
                    height: view_box.height,
                },
            ),
            None => (Matrix::translation(x, y), Viewport { width, height }),
        };
        self.render_group(style, ctm.multiply(transform), inner, &element.children)
    }

    // Local references only; cyclic or overly deep instantiation is skipped without drawing.
    fn render_use(
        &mut self,
        index: usize,
        style: &Style,
        ctm: Matrix,
        viewport: Viewport,
    ) -> Result<(), SvgError> {
        let document = self.document;
        let element = &document.elements[index];
        let Some(target) = document.reference(element) else {
            return Ok(());
        };
        if self.use_stack.contains(&target)
            || self.use_stack.len() >= MAX_USE_DEPTH
            || document.is_ancestor(target, index)
            || !(style.opacity > 0.0)
        {
            return Ok(());
        }
        let x = length_attribute(element, "x")
            .map_or(0.0, |length| length.resolve(Axis::Horizontal, viewport));
        let y = length_attribute(element, "y")
            .map_or(0.0, |length| length.resolve(Axis::Vertical, viewport));
        let size = UseSize {
            width: length_attribute(element, "width"),
            height: length_attribute(element, "height"),
        };
        let layered = style.opacity < 1.0;
        if layered {
            self.push_layer()?;
        }
        self.use_stack.push(target);
        let ctm = ctm.multiply(Matrix::translation(x, y));
        let result = self.render_element(target, style, ctm, viewport, Some(size));
        self.use_stack.pop();
        result?;
        if layered {
            self.pop_layer(style.opacity)?;
        }
        Ok(())
    }

    // Opacity below one with both fill and stroke paints renders through an offscreen layer;
    // with a single paint the opacity scales that paint, which composites identically.
    fn render_shape(
        &mut self,
        index: usize,
        style: &Style,
        ctm: Matrix,
        viewport: Viewport,
    ) -> Result<(), SvgError> {
        if !style.visible || !(style.opacity > 0.0) || !ctm.is_invertible() {
            return Ok(());
        }
        let document = self.document;
        let element = &document.elements[index];
        let Some(commands) = shape_outline(element, viewport) else {
            return Ok(());
        };
        if commands.is_empty() {
            return Ok(());
        }
        let Ok(outline) = PathSnapshot::from_commands(commands) else {
            return Ok(());
        };
        let stroke_width = style.stroke_width.resolve(Axis::Diagonal, viewport);
        let stroked = stroke_width >= MIN_STROKE_LENGTH
            && stroke_width <= MAX_STROKE_LENGTH
            && style.stroke != Paint::Disabled;
        let filled = element.kind != ElementKind::Line && style.fill != Paint::Disabled;
        let layered = style.opacity < 1.0 && stroked && filled;
        let opacity = if layered { 1.0 } else { style.opacity };
        let bounds = outline.curve_bounds();
        let context = |paint_opacity: f64| PaintContext {
            current_color: style.color,
            opacity: paint_opacity * opacity,
            bounds,
            ctm,
            viewport,
        };
        let fill = if element.kind == ElementKind::Line {
            None
        } else {
            document.resolve_paint(style.fill, &context(style.fill_opacity))
        };
        let stroke = if stroked {
            document.resolve_paint(style.stroke, &context(style.stroke_opacity))
        } else {
            None
        };
        if layered {
            self.push_layer()?;
        }
        if let Some(paint) = fill {
            self.fill_outline(&outline, style.fill_rule, paint, ctm)?;
        }
        if let Some(paint) = stroke {
            let options = stroke_options(style, stroke_width, viewport);
            self.stroke_outline(&outline, options, paint, ctm)?;
        }
        if layered {
            self.pop_layer(style.opacity)?;
        }
        Ok(())
    }

    fn fill_outline(
        &mut self,
        outline: &PathSnapshot,
        rule: PathFillRule,
        paint: PreparedPaint,
        ctm: Matrix,
    ) -> Result<(), SvgError> {
        let Some(device) = ctm
            .vector()
            .and_then(|transform| outline.transformed(transform).ok())
        else {
            return Ok(());
        };
        let geometry = self.device_geometry(|tolerance| {
            device
                .flatten(FlattenOptions {
                    tolerance,
                    ..FlattenOptions::default()
                })
                .ok()
        })?;
        match geometry {
            Some((path, area)) => self.enqueue(path, rule, paint, area),
            None => Ok(()),
        }
    }

    // Strokes are built in user space, so non-uniform transforms shape the pen like cairo.
    fn stroke_outline(
        &mut self,
        outline: &PathSnapshot,
        options: StrokeOptions,
        paint: PreparedPaint,
        ctm: Matrix,
    ) -> Result<(), SvgError> {
        let Some(transform) = ctm.vector() else {
            return Ok(());
        };
        let scale = ctm.norm();
        let geometry = self.device_geometry(|tolerance| {
            let user_tolerance = (tolerance / scale).max(MIN_PATH_FLATTEN_TOLERANCE);
            let flattened = outline
                .flatten(FlattenOptions {
                    tolerance: user_tolerance,
                    ..FlattenOptions::default()
                })
                .ok()?;
            let mut options = StrokeOptions {
                arc_tolerance: user_tolerance.max(MIN_STROKE_ARC_TOLERANCE),
                ..options.clone()
            };
            if options.dash.as_ref().is_some_and(|dash| {
                polyline_length(&flattened) / dash.cycle() * dash.intervals().len() as f64
                    > MAX_DASH_SEGMENTS
            }) {
                options.dash = None;
            }
            StrokeGeometry::prepare(&flattened, &options)
                .ok()?
                .into_flattened()
                .transformed(transform)
                .ok()
        })?;
        match geometry {
            Some((path, area)) => self.enqueue(path, PathFillRule::NonZero, paint, area),
            None => Ok(()),
        }
    }

    // Flatten at device tolerance, clip to the canvas and coarsen until the edge limit fits.
    fn device_geometry(
        &self,
        build: impl Fn(f64) -> Option<FlattenedPath>,
    ) -> Result<Option<(FlattenedPath, PixelArea)>, SvgError> {
        let mut tolerance = DEVICE_FLATTEN_TOLERANCE;
        for _ in 0..=MAX_TOLERANCE_RETRIES {
            let Some(path) = build(tolerance) else {
                return Ok(None);
            };
            let Some(bounds) = path.bounds() else {
                return Ok(None);
            };
            let Some(area) = PixelArea::from_bounds(bounds, self.dimensions) else {
                return Ok(None);
            };
            let inside = bounds.minimum().x() >= 0.0
                && bounds.minimum().y() >= 0.0
                && bounds.maximum().x() <= self.canvas.maximum().x()
                && bounds.maximum().y() <= self.canvas.maximum().y();
            let path = if inside {
                path
            } else {
                match path.clipped_fill(self.canvas) {
                    Ok(path) => path,
                    Err(_) => return Ok(None),
                }
            };
            if path.fill_edge_count() == 0 {
                return Ok(None);
            }
            if path.fill_edge_count() <= MAX_VECTOR_GPU_EDGES {
                return Ok(Some((path, area)));
            }
            tolerance *= TOLERANCE_RETRY_FACTOR;
        }
        Err(SvgError::LimitExceeded("path edges"))
    }

    // Queue a fill; an overlapping area or full job, edge or stop budget flushes first.
    fn enqueue(
        &mut self,
        path: FlattenedPath,
        rule: PathFillRule,
        paint: PreparedPaint,
        area: PixelArea,
    ) -> Result<(), SvgError> {
        self.operations += 1;
        if self.operations > MAX_PAINT_OPERATIONS {
            return Err(SvgError::LimitExceeded("paint operations"));
        }
        let edges = path.fill_edge_count();
        if self
            .batch
            .iter()
            .any(|pending| pending.area.intersects(area))
            || self.batch.len() >= MAX_VECTOR_FILL_JOBS
            || self.batch_edges + edges > MAX_VECTOR_GPU_EDGES
            || self.batch_stops + paint.stops > MAX_VECTOR_SCENE_GRADIENT_STOPS
        {
            self.flush()?;
        }
        self.batch_edges += edges;
        self.batch_stops += paint.stops;
        self.batch.push(PendingFill {
            fill: VectorPaintFill {
                path: Arc::new(path),
                paint: paint.paint,
                rule,
            },
            area,
            fallback: paint.fallback,
        });
        Ok(())
    }

    fn flush(&mut self) -> Result<(), SvgError> {
        let pending = std::mem::take(&mut self.batch);
        self.batch_edges = 0;
        self.batch_stops = 0;
        self.draw(pending)
    }

    // Rasterize a batch on a transparent scene cropped to its area. Gradient refusals retry
    // fills one by one, then with the solid fallback color of the refused gradient.
    fn draw(&mut self, pending: Vec<PendingFill>) -> Result<(), SvgError> {
        let Some(area) = pending
            .iter()
            .map(|fill| fill.area)
            .reduce(PixelArea::union)
        else {
            return Ok(());
        };
        let translation = VectorTransform::translation(-f64::from(area.left), -f64::from(area.top))
            .map_err(|_| SvgError::Scene(VectorRenderError::CoordinateLimit))?;
        let fills = pending
            .iter()
            .map(|fill| translated_fill(fill, translation))
            .collect::<Result<Vec<_>, _>>()?;
        let dimensions = PixelDimensions::new(area.right - area.left, area.bottom - area.top)
            .map_err(|_| SvgError::InvalidRenderSize)?;
        let prepared = VectorScene::prepare_paints(
            dimensions,
            RgbaPixel::TRANSPARENT,
            RgbProfile::Srgb,
            VectorCoverage::FourSamples,
            &fills,
        );
        let recoverable = |error: VectorRenderError| {
            matches!(
                error,
                VectorRenderError::Gradient(_)
                    | VectorRenderError::GradientStopLimit
                    | VectorRenderError::PaintUnsupported
            )
        };
        let solid = matches!(
            pending.first().map(|fill| &fill.fill.paint),
            Some(VectorPaint::Solid(_))
        );
        match prepared {
            Ok(scene) => {
                let surface = render_vector_cpu(&scene)
                    .map_err(|error| SvgError::Raster(error.to_string()))?;
                self.composite(&surface, area);
                Ok(())
            }
            Err(error) if recoverable(error) && pending.len() > 1 => {
                for fill in pending {
                    self.draw(vec![fill])?;
                }
                Ok(())
            }
            Err(error) if recoverable(error) && !solid => {
                let fills = pending
                    .into_iter()
                    .map(|mut fill| {
                        fill.fill.paint = VectorPaint::Solid(fill.fallback);
                        fill
                    })
                    .collect();
                self.draw(fills)
            }
            Err(error) => Err(SvgError::Scene(error)),
        }
    }

    // Source-over of straight encoded sRGB scene pixels onto the premultiplied top layer.
    fn composite(&mut self, surface: &CpuSurface, area: PixelArea) {
        let width = self.dimensions.width() as usize;
        let area_width = (area.right - area.left) as usize;
        let Some(layer) = self.layers.last_mut() else {
            return;
        };
        for (offset, pixel) in surface.pixels().iter().enumerate() {
            if pixel.alpha == 0 {
                continue;
            }
            let x = area.left as usize + offset % area_width;
            let y = area.top as usize + offset / area_width;
            let alpha = f32::from(pixel.alpha) / CHANNEL_MAX_F32;
            let source = [
                f32::from(pixel.red) / CHANNEL_MAX_F32 * alpha,
                f32::from(pixel.green) / CHANNEL_MAX_F32 * alpha,
                f32::from(pixel.blue) / CHANNEL_MAX_F32 * alpha,
                alpha,
            ];
            if let Some(target) = layer.get_mut(y * width + x) {
                for (channel, value) in target.iter_mut().zip(source) {
                    *channel = value + *channel * (1.0 - alpha);
                }
            }
        }
    }

    fn push_layer(&mut self) -> Result<(), SvgError> {
        self.flush()?;
        let pixels = self.dimensions.pixel_count();
        if self.layers.len() > MAX_LAYER_DEPTH
            || (self.layers.len() as u64 + 1).saturating_mul(pixels) > MAX_LAYER_PIXELS
        {
            return Err(SvgError::LimitExceeded("opacity layers"));
        }
        let count = usize::try_from(pixels).map_err(|_| SvgError::InvalidRenderSize)?;
        self.layers.push(vec![[0.0; 4]; count]);
        Ok(())
    }

    fn pop_layer(&mut self, opacity: f64) -> Result<(), SvgError> {
        self.flush()?;
        if self.layers.len() < PAIR {
            return Ok(());
        }
        let (Some(layer), Some(target)) = (self.layers.pop(), self.layers.last_mut()) else {
            return Ok(());
        };
        let opacity = opacity.clamp(0.0, 1.0) as f32;
        for (destination, source) in target.iter_mut().zip(layer) {
            let [.., source_alpha] = source;
            let alpha = source_alpha * opacity;
            for (channel, value) in destination.iter_mut().zip(source) {
                *channel = value * opacity + *channel * (1.0 - alpha);
            }
        }
        Ok(())
    }

    fn finish(mut self) -> Result<ImagePixels, SvgError> {
        self.flush()?;
        let layer = std::mem::take(&mut self.layers)
            .into_iter()
            .next()
            .ok_or(SvgError::InvalidRenderSize)?;
        let pixels = layer.into_iter().map(unpremultiply).collect();
        let surface = CpuSurface::from_pixels(self.dimensions, pixels)
            .map_err(|_| SvgError::InvalidRenderSize)?;
        Ok(ImagePixels::new(surface, RgbProfile::Srgb))
    }
}

fn translated_fill(
    fill: &PendingFill,
    translation: VectorTransform,
) -> Result<VectorPaintFill, SvgError> {
    fill.fill
        .transformed(translation)
        .or_else(|_| {
            VectorPaintFill {
                path: Arc::clone(&fill.fill.path),
                paint: VectorPaint::Solid(fill.fallback),
                rule: fill.fill.rule,
            }
            .transformed(translation)
        })
        .map_err(|_| SvgError::Scene(VectorRenderError::CoordinateLimit))
}

fn unpremultiply(pixel: [f32; 4]) -> RgbaPixel {
    let [red, green, blue, alpha] = pixel;
    let alpha = alpha.clamp(0.0, 1.0);
    if !(alpha > 0.0) {
        return RgbaPixel::TRANSPARENT;
    }
    let channel = |value: f32| ((value / alpha).clamp(0.0, 1.0) * CHANNEL_MAX_F32).round() as u8;
    RgbaPixel::new(
        channel(red),
        channel(green),
        channel(blue),
        (alpha * CHANNEL_MAX_F32).round() as u8,
    )
}

// Dash lengths resolve against the viewport diagonal; a nonpositive total draws solid and zero
// entries become the shortest stroker length so round-capped zero dashes still draw dots.
fn stroke_options(style: &Style, width: f64, viewport: Viewport) -> StrokeOptions {
    let dash = style.dashes.as_ref().and_then(|lengths| {
        let values: Vec<f64> = lengths
            .iter()
            .map(|length| length.resolve(Axis::Diagonal, viewport))
            .collect();
        if values.iter().any(|value| !(*value >= 0.0)) || !(values.iter().sum::<f64>() > 0.0) {
            return None;
        }
        let intervals: Vec<f64> = values
            .into_iter()
            .map(|value| value.max(MIN_STROKE_LENGTH))
            .collect();
        StrokeDash::new(
            &intervals,
            style.dash_offset.resolve(Axis::Diagonal, viewport),
        )
        .ok()
    });
    StrokeOptions {
        width,
        cap: style.cap,
        join: style.join,
        miter_limit: style.miter_limit,
        arc_tolerance: DEVICE_FLATTEN_TOLERANCE,
        dash,
    }
}

fn polyline_length(path: &FlattenedPath) -> f64 {
    (0..path.contours().len())
        .filter_map(|index| path.contour_points(index))
        .flat_map(|points| points.windows(PAIR))
        .map(|pair| (pair[1].x() - pair[0].x()).hypot(pair[1].y() - pair[0].y()))
        .sum()
}

fn decode_input(input: &[u8]) -> Result<String, SvgError> {
    if input.len() > MAX_SVG_BYTES {
        return Err(SvgError::TooLarge);
    }
    if let Some(body) = input.strip_prefix(UTF16_LE_BOM) {
        return decode_utf16(body, u16::from_le_bytes);
    }
    if let Some(body) = input.strip_prefix(UTF16_BE_BOM) {
        return decode_utf16(body, u16::from_be_bytes);
    }
    let body = input.strip_prefix(UTF8_BOM).unwrap_or(input);
    match std::str::from_utf8(body) {
        Ok(text) => Ok(text.to_owned()),
        Err(_) if declares_latin1(body) => Ok(body.iter().map(|&byte| char::from(byte)).collect()),
        Err(_) => Err(SvgError::Encoding),
    }
}

fn decode_utf16(body: &[u8], combine: fn([u8; 2]) -> u16) -> Result<String, SvgError> {
    let units = body.chunks_exact(std::mem::size_of::<u16>());
    if !units.remainder().is_empty() {
        return Err(SvgError::Encoding);
    }
    char::decode_utf16(units.map(|pair| combine([pair[0], pair[1]])))
        .collect::<Result<String, _>>()
        .map_err(|_| SvgError::Encoding)
}

fn declares_latin1(body: &[u8]) -> bool {
    let head = String::from_utf8_lossy(&body[..body.len().min(SNIFF_BYTES)]);
    let Some(declaration) = head.strip_prefix(XML_DECLARATION_OPEN) else {
        return false;
    };
    let declaration = declaration
        .find(PI_CLOSE)
        .map_or(declaration, |end| &declaration[..end]);
    let Some(position) = declaration.find(ENCODING_PSEUDO_ATTRIBUTE) else {
        return false;
    };
    let value = declaration[position + ENCODING_PSEUDO_ATTRIBUTE.len()..]
        .trim_start()
        .trim_start_matches('=')
        .trim_start();
    let value = value
        .trim_start_matches(['"', '\''])
        .split(['"', '\''])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    LATIN1_ENCODINGS.contains(&value.as_str())
}

// Drop the XML declaration, processing instructions, comments and doctype, and expand internal
// subset general entities outside CDATA; the output stays within MAX_SVG_BYTES.
fn prepare_markup(text: &str) -> Result<String, SvgError> {
    let mut output = String::with_capacity(text.len());
    let mut entities: Vec<(String, String)> = Vec::new();
    let mut rest = text;
    while let Some(position) = rest.find(['<', '&']) {
        output.push_str(&rest[..position]);
        rest = &rest[position..];
        if rest.starts_with(CDATA_OPEN) {
            let end = rest
                .find(CDATA_CLOSE)
                .map_or(rest.len(), |end| end + CDATA_CLOSE.len());
            output.push_str(&rest[..end]);
            rest = &rest[end..];
        } else if rest.starts_with(COMMENT_OPEN) {
            rest = rest[COMMENT_OPEN.len()..]
                .find(COMMENT_CLOSE)
                .map_or("", |end| {
                    &rest[COMMENT_OPEN.len() + end + COMMENT_CLOSE.len()..]
                });
        } else if rest.starts_with(PI_OPEN) {
            rest = rest
                .find(PI_CLOSE)
                .map_or("", |end| &rest[end + PI_CLOSE.len()..]);
        } else if rest.starts_with(DOCTYPE_OPEN) {
            let Some((end, subset)) = doctype_extent(rest) else {
                return Err(SvgError::Xml {
                    offset: text.len() - rest.len(),
                    reason: "unterminated doctype",
                });
            };
            if let Some(subset) = subset {
                parse_entities(subset, &mut entities);
            }
            rest = &rest[end..];
        } else if let Some((value, length)) = entity_reference(rest, &entities) {
            output.push_str(value);
            rest = &rest[length..];
        } else {
            let character = &rest[..1];
            output.push_str(character);
            rest = &rest[1..];
        }
        if output.len() > MAX_SVG_BYTES {
            return Err(SvgError::TooLarge);
        }
    }
    output.push_str(rest);
    if output.len() > MAX_SVG_BYTES {
        return Err(SvgError::TooLarge);
    }
    Ok(output)
}

// Byte length after the doctype and its internal subset, honoring quoted literals.
fn doctype_extent(text: &str) -> Option<(usize, Option<&str>)> {
    let bytes = text.as_bytes();
    let mut quote = None;
    let mut subset_start = None;
    let mut subset = None;
    for (index, &byte) in bytes.iter().enumerate().skip(DOCTYPE_OPEN.len()) {
        match quote {
            Some(open) if byte == open => quote = None,
            Some(_) => {}
            None => match byte {
                b'"' | b'\'' => quote = Some(byte),
                b'[' if subset_start.is_none() => subset_start = Some(index + 1),
                b']' if subset.is_none() => {
                    if let Some(start) = subset_start {
                        subset = Some(&text[start..index]);
                    }
                }
                b'>' if subset_start.is_none() || subset.is_some() => {
                    return Some((index + 1, subset));
                }
                _ => {}
            },
        }
    }
    None
}

fn parse_entities(subset: &str, entities: &mut Vec<(String, String)>) {
    let mut rest = subset;
    while let Some(position) = rest.find(ENTITY_OPEN) {
        rest = rest[position + ENTITY_OPEN.len()..].trim_start();
        if rest.starts_with('%') {
            continue;
        }
        let name_end = rest
            .find(|character: char| character.is_whitespace())
            .unwrap_or(rest.len());
        let name = &rest[..name_end];
        let after = rest[name_end..].trim_start();
        let Some(quote) = after.chars().next().filter(|c| *c == '"' || *c == '\'') else {
            rest = after;
            continue;
        };
        let body = &after[quote.len_utf8()..];
        let Some(end) = body.find(quote) else {
            return;
        };
        let value = expand_entities(&body[..end], entities);
        if entities.len() < MAX_ENTITY_DEFINITIONS
            && !name.is_empty()
            && value.len() <= MAX_ENTITY_VALUE_BYTES
            && !entities.iter().any(|(known, _)| known == name)
        {
            entities.push((name.to_owned(), value));
        }
        rest = &body[end + quote.len_utf8()..];
    }
}

fn expand_entities(text: &str, entities: &[(String, String)]) -> String {
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(position) = rest.find('&') {
        output.push_str(&rest[..position]);
        rest = &rest[position..];
        match entity_reference(rest, entities) {
            Some((value, length)) => {
                output.push_str(value);
                rest = &rest[length..];
            }
            None => {
                output.push('&');
                rest = &rest[1..];
            }
        }
        if output.len() > MAX_ENTITY_VALUE_BYTES {
            break;
        }
    }
    output.push_str(rest);
    output
}

// A defined general entity reference at the start of text, with its consumed byte length.
fn entity_reference<'e>(text: &str, entities: &'e [(String, String)]) -> Option<(&'e str, usize)> {
    let name = text.strip_prefix('&')?;
    let end = name.find(';')?;
    if end > MAX_ENTITY_NAME_BYTES {
        return None;
    }
    let name = &name[..end];
    entities
        .iter()
        .find(|(known, _)| known == name)
        .map(|(_, value)| (value.as_str(), '&'.len_utf8() + end + ';'.len_utf8()))
}

fn sniff_text(prefix: &[u8]) -> String {
    let utf16 = |body: &[u8], combine: fn([u8; 2]) -> u16| {
        char::decode_utf16(
            body.chunks_exact(std::mem::size_of::<u16>())
                .map(|pair| combine([pair[0], pair[1]])),
        )
        .map(|unit| unit.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
    };
    if let Some(body) = prefix.strip_prefix(UTF16_LE_BOM) {
        return utf16(body, u16::from_le_bytes);
    }
    if let Some(body) = prefix.strip_prefix(UTF16_BE_BOM) {
        return utf16(body, u16::from_be_bytes);
    }
    String::from_utf8_lossy(prefix.strip_prefix(UTF8_BOM).unwrap_or(prefix)).into_owned()
}

fn skip_prolog(text: &str) -> Option<&str> {
    let mut rest = text;
    loop {
        rest = rest.trim_start();
        if rest.starts_with(COMMENT_OPEN) {
            rest = &rest[rest.find(COMMENT_CLOSE)? + COMMENT_CLOSE.len()..];
        } else if rest.starts_with(PI_OPEN) {
            rest = &rest[rest.find(PI_CLOSE)? + PI_CLOSE.len()..];
        } else if rest.starts_with(DOCTYPE_OPEN) {
            rest = &rest[doctype_extent(rest)?.0..];
        } else {
            return Some(rest);
        }
    }
}

fn root_name_is_svg(rest: &str) -> bool {
    let Some(tag) = rest.strip_prefix('<') else {
        return false;
    };
    let end = tag
        .find(|character: char| {
            !(character.is_ascii_alphanumeric() || matches!(character, ':' | '_' | '-' | '.'))
        })
        .unwrap_or(tag.len());
    tag[..end].rsplit(':').next() == Some(SVG_LOCAL_NAME)
}
