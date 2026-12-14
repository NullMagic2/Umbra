//! Module: hex_toolkit.vector_path
//! Purpose: Own path geometry, curve flattening and robust fill evaluation.
//! Created: 2026-10-05
//! Architecture: Checked commands become owned flattened contours. Curve math uses f64;
//! dyadic integer signs classify stored binary64 lines without epsilon. Filled contours use
//! half-plane clipping for rectangles and horizontal arrangements for two-path intersection.
//! https://www.w3.org/TR/SVG2/painting.html#FillRuleProperty
//! https://www.w3.org/TR/SVG2/paths.html
//! Robust-predicate motivation: https://www.cs.cmu.edu/~quake/robust.html

#![deny(unsafe_code)]

use std::cmp::Ordering;
use std::fmt;

/// Maximum absolute coordinate; keeps curve arithmetic and exact predicates in range.
pub const MAX_PATH_COORDINATE: f64 = 1_000_000_000_000.0;
/// Maximum adaptive de Casteljau subdivision depth.
pub const MAX_PATH_FLATTEN_DEPTH: u8 = 32;
/// Smallest supported positive flattening tolerance, in caller path units.
pub const MIN_PATH_FLATTEN_TOLERANCE: f64 = 1.0e-12;
/// Default flatness tolerance, in caller path units, without guessing output scale.
pub const DEFAULT_PATH_FLATTEN_TOLERANCE: f64 = 0.25;

const DEFAULT_SUBDIVISION_DEPTH: u8 = 24;
const MIDPOINT_PARAMETER: f64 = 0.5;
const FRACTION_BITS: u32 = 52;
const EXPONENT_MASK: u64 = 0x7ff;
const SIGN_BIT: u32 = u64::BITS - 1;
const EXPONENT_BIAS: i32 = 1023;
const SUBNORMAL_EXPONENT: i32 = -1074;
const PRODUCT_BASE_EXPONENT: i32 = 2 * SUBNORMAL_EXPONENT;
// Coordinates are below 2^40, so six products stay below bit 2^84; base 2^-2148 needs under 2232
// bits. These 2304 bits keep even products of the smallest binary64 subnormal coordinates.
const ORIENTATION_LIMBS: usize = 36;
const LIMB_BITS: usize = u64::BITS as usize;

/// Explicit local geometry or precision failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PathError {
    NonFiniteCoordinate,
    CoordinateLimit,
    /// A drawing/close command has no preceding Move.
    MissingMove,
    /// Flattening tolerance/depth is outside the explicit supported policy.
    InvalidFlattenOptions,
    /// Flatness is still above tolerance at the selected subdivision depth.
    SubdivisionLimit,
    /// Binary64 geometry cannot resolve the required subdivision or fill intersection.
    PrecisionLimit,
}

impl fmt::Display for PathError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "vector path rejected: {self:?}")
    }
}

impl std::error::Error for PathError {}

/// Finite bounded binary64 coordinate pair; fields cannot bypass validation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PathPoint {
    x: f64,
    y: f64,
}

impl PathPoint {
    /// Validate a caller point without rounding/quantizing it to a pixel grid.
    pub fn new(x: f64, y: f64) -> Result<Self, PathError> {
        if !x.is_finite() || !y.is_finite() {
            return Err(PathError::NonFiniteCoordinate);
        }
        if x.abs() > MAX_PATH_COORDINATE || y.abs() > MAX_PATH_COORDINATE {
            return Err(PathError::CoordinateLimit);
        }
        Ok(Self { x, y })
    }

    pub const fn x(self) -> f64 {
        self.x
    }

    pub const fn y(self) -> f64 {
        self.y
    }

    fn interpolate(self, other: Self, t: f64) -> Self {
        // Convex interpolation is finite under the coordinate cap. Clamp only
        // floating rounding overshoot to the exact endpoint interval.
        Self {
            x: (self.x * (1.0 - t) + other.x * t).clamp(self.x.min(other.x), self.x.max(other.x)),
            y: (self.y * (1.0 - t) + other.y * t).clamp(self.y.min(other.y), self.y.max(other.y)),
        }
    }
}

/// Ordered absolute-coordinate commands. Curve points are already validated.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PathCommand {
    /// Start a new subpath, retaining any previous move-only contour.
    Move(PathPoint),
    Line(PathPoint),
    Quadratic {
        control: PathPoint,
        end: PathPoint,
    },
    Cubic {
        control_one: PathPoint,
        control_two: PathPoint,
        end: PathPoint,
    },
    /// Close the active subpath and restore its start as current point; repeated Close is a no-op.
    /// A later drawing command begins a new contour there unless an explicit Move intervenes.
    Close,
}

#[derive(Clone, Copy, Default)]
struct Cursor {
    current: Option<PathPoint>,
    start: Option<PathPoint>,
}

impl Cursor {
    fn apply(self, command: PathCommand) -> Result<Self, PathError> {
        match command {
            PathCommand::Move(point) => Ok(Self {
                current: Some(point),
                start: Some(point),
            }),
            PathCommand::Line(end)
            | PathCommand::Quadratic { end, .. }
            | PathCommand::Cubic { end, .. } => {
                self.current.ok_or(PathError::MissingMove)?;
                Ok(Self {
                    current: Some(end),
                    start: self.start,
                })
            }
            PathCommand::Close => Ok(Self {
                current: Some(self.start.ok_or(PathError::MissingMove)?),
                start: self.start,
            }),
        }
    }
}

// Visit validated commands with the current point that precedes each drawing command.
fn for_each_segment(commands: &[PathCommand], mut visit: impl FnMut(PathCommand, PathPoint)) {
    let mut cursor = Cursor::default();
    for command in commands {
        let next = cursor.apply(*command).unwrap_or_default();
        if let Some(start) = cursor.current.or(next.current) {
            visit(*command, start);
        }
        cursor = next;
    }
}

/// Mutable checked command accumulator. A rejected push leaves its geometry unchanged.
#[derive(Default)]
pub struct PathBuilder {
    commands: Vec<PathCommand>,
    cursor: Cursor,
}

impl PathBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append an already validated command after checking current-point rules.
    pub fn push(&mut self, command: PathCommand) -> Result<(), PathError> {
        self.cursor = self.cursor.apply(command)?;
        self.commands.push(command);
        Ok(())
    }

    pub fn commands(&self) -> &[PathCommand] {
        &self.commands
    }

    /// Copy an immutable snapshot. Later builder edits do not affect it.
    pub fn snapshot(&self) -> PathSnapshot {
        PathSnapshot {
            commands: self.commands.clone(),
        }
    }

    /// Remove every command/current point while retaining builder capacity.
    pub fn clear(&mut self) {
        self.commands.clear();
        self.cursor = Cursor::default();
    }
}

/// Immutable owned commands, without borrowed builders or implicit mutable sharing.
#[derive(Clone, Debug)]
pub struct PathSnapshot {
    commands: Vec<PathCommand>,
}

impl PathSnapshot {
    /// Validate ordered commands before publishing.
    pub fn from_commands(commands: Vec<PathCommand>) -> Result<Self, PathError> {
        let mut cursor = Cursor::default();
        for command in &commands {
            cursor = cursor.apply(*command)?;
        }
        Ok(Self { commands })
    }

    /// Transform curve control points before flattening, in destination units, keeping command
    /// order. A coordinate outside the path domain publishes nothing partial.
    pub fn transformed(
        &self,
        transform: crate::vector_transform::VectorTransform,
    ) -> Result<Self, crate::vector_transform::VectorTransformError> {
        let commands = self
            .commands
            .iter()
            .map(|command| {
                Ok(match *command {
                    PathCommand::Move(point) => PathCommand::Move(transform.apply(point)?),
                    PathCommand::Line(point) => PathCommand::Line(transform.apply(point)?),
                    PathCommand::Quadratic { control, end } => PathCommand::Quadratic {
                        control: transform.apply(control)?,
                        end: transform.apply(end)?,
                    },
                    PathCommand::Cubic {
                        control_one,
                        control_two,
                        end,
                    } => PathCommand::Cubic {
                        control_one: transform.apply(control_one)?,
                        control_two: transform.apply(control_two)?,
                        end: transform.apply(end)?,
                    },
                    PathCommand::Close => PathCommand::Close,
                })
            })
            .collect::<Result<_, _>>()?;
        Ok(Self { commands })
    }

    pub fn commands(&self) -> &[PathCommand] {
        &self.commands
    }

    /// Conservative control hull bounds, including move-only contour points.
    /// Bezier geometry lies within these bounds; no root solver is involved.
    pub fn control_bounds(&self) -> Option<PathBounds> {
        let mut bounds = None;
        for command in &self.commands {
            match *command {
                PathCommand::Move(point) | PathCommand::Line(point) => extend(&mut bounds, point),
                PathCommand::Quadratic { control, end } => {
                    extend(&mut bounds, control);
                    extend(&mut bounds, end);
                }
                PathCommand::Cubic {
                    control_one,
                    control_two,
                    end,
                } => {
                    extend(&mut bounds, control_one);
                    extend(&mut bounds, control_two);
                    extend(&mut bounds, end);
                }
                PathCommand::Close => {}
            }
        }
        bounds
    }

    /// Analytic derivative-root estimate of curve bounds via f64 de Casteljau; not certified
    /// outward rounding (use control bounds to cull safely). Empty command streams return None.
    pub fn curve_bounds(&self) -> Option<PathBounds> {
        let mut bounds = None;
        for_each_segment(&self.commands, |command, start| match command {
            PathCommand::Move(point) | PathCommand::Line(point) => extend(&mut bounds, point),
            PathCommand::Quadratic { control, end } => {
                let points = [start, control, end];
                extend(&mut bounds, end);
                for values in [
                    [points[0].x, points[1].x, points[2].x],
                    [points[0].y, points[1].y, points[2].y],
                ] {
                    let numerator = values[0] - values[1];
                    let denominator = values[0] - 2.0 * values[1] + values[2];
                    if numerator != 0.0
                        && numerator.is_sign_positive() == denominator.is_sign_positive()
                        && numerator.abs() < denominator.abs()
                    {
                        extend(
                            &mut bounds,
                            quadratic_point(points, numerator / denominator),
                        );
                    }
                }
            }
            PathCommand::Cubic {
                control_one,
                control_two,
                end,
            } => {
                let points = [start, control_one, control_two, end];
                extend(&mut bounds, end);
                for values in [
                    [points[0].x, points[1].x, points[2].x, points[3].x],
                    [points[0].y, points[1].y, points[2].y, points[3].y],
                ] {
                    for root in cubic_extrema(values).into_iter().flatten() {
                        extend(&mut bounds, cubic_point(points, root));
                    }
                }
            }
            PathCommand::Close => {}
        });
        bounds
    }

    /// Deterministic left-before-right adaptive line contours; output stays private until success,
    /// so failure returns no partial path. Tolerance is a chord criterion, not a certified bound.
    pub fn flatten(&self, options: FlattenOptions) -> Result<FlattenedPath, PathError> {
        options.validate()?;
        let mut work = FlattenWork {
            options,
            path: FlattenedPath::empty(options.tolerance),
            first: None,
        };
        let mut result = Ok(());
        for_each_segment(&self.commands, |command, start| {
            if result.is_err() {
                return;
            }
            if !matches!(command, PathCommand::Move(_) | PathCommand::Close) {
                work.ensure_begin(start);
            }
            result = match command {
                PathCommand::Move(point) => {
                    work.finish(false);
                    work.begin(point);
                    Ok(())
                }
                PathCommand::Line(end) => {
                    work.append(end);
                    Ok(())
                }
                PathCommand::Quadratic { control, end } => {
                    work.curve(Curve::Quadratic([start, control, end]), 0)
                }
                PathCommand::Cubic {
                    control_one,
                    control_two,
                    end,
                } => work.curve(Curve::Cubic([start, control_one, control_two, end]), 0),
                PathCommand::Close => {
                    work.finish(true);
                    Ok(())
                }
            };
        });
        result?;
        work.finish(false);
        Ok(work.path)
    }
}

/// Finite axis-aligned bounds without integer pixel snapping or stroke expansion.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PathBounds {
    minimum: PathPoint,
    maximum: PathPoint,
}

impl PathBounds {
    pub fn from_corners(minimum: PathPoint, maximum: PathPoint) -> Option<Self> {
        (minimum.x <= maximum.x && minimum.y <= maximum.y).then_some(Self { minimum, maximum })
    }

    pub const fn minimum(self) -> PathPoint {
        self.minimum
    }

    pub const fn maximum(self) -> PathPoint {
        self.maximum
    }

    pub fn union(self, other: Self) -> Self {
        Self {
            minimum: PathPoint {
                x: self.minimum.x.min(other.minimum.x),
                y: self.minimum.y.min(other.minimum.y),
            },
            maximum: PathPoint {
                x: self.maximum.x.max(other.maximum.x),
                y: self.maximum.y.max(other.maximum.y),
            },
        }
    }
}

fn extend(bounds: &mut Option<PathBounds>, point: PathPoint) {
    let next = PathBounds {
        minimum: point,
        maximum: point,
    };
    *bounds = Some(bounds.map_or(next, |bounds| bounds.union(next)));
}

fn quadratic_point(points: [PathPoint; 3], t: f64) -> PathPoint {
    points[0]
        .interpolate(points[1], t)
        .interpolate(points[1].interpolate(points[2], t), t)
}

fn cubic_point(points: [PathPoint; 4], t: f64) -> PathPoint {
    quadratic_point([points[0], points[1], points[2]], t)
        .interpolate(quadratic_point([points[1], points[2], points[3]], t), t)
}

fn root(value: f64) -> Option<f64> {
    (value > 0.0 && value < 1.0).then_some(value)
}

fn cubic_extrema(points: [f64; 4]) -> [Option<f64>; 2] {
    let mut a = -points[0] + 3.0 * points[1] - 3.0 * points[2] + points[3];
    let mut b = 2.0 * (points[0] - 2.0 * points[1] + points[2]);
    let mut c = points[1] - points[0];
    let scale = a.abs().max(b.abs()).max(c.abs());
    if scale == 0.0 {
        return [None, None];
    }
    a /= scale;
    b /= scale;
    c /= scale;
    if a == 0.0 {
        return [if b == 0.0 { None } else { root(-c / b) }, None];
    }
    let discriminant = b * b - 4.0 * a * c;
    if discriminant < 0.0 {
        return [None, None];
    }
    let q = -0.5 * (b + discriminant.sqrt().copysign(b));
    if q == 0.0 {
        return [root(-b / (2.0 * a)), None];
    }
    [root(q / a), root(c / q)]
}

/// Explicit tolerance/depth settings, validated before any output is generated.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FlattenOptions {
    /// Positive f64 flatness tolerance in path coordinates, independent of scale.
    pub tolerance: f64,
    /// Maximum subdivisions of an individual input curve.
    pub maximum_depth: u8,
}

impl Default for FlattenOptions {
    fn default() -> Self {
        Self {
            tolerance: DEFAULT_PATH_FLATTEN_TOLERANCE,
            maximum_depth: DEFAULT_SUBDIVISION_DEPTH,
        }
    }
}

impl FlattenOptions {
    /// Validate tolerance/depth without allocating geometry or executing a renderer.
    pub fn validate(self) -> Result<(), PathError> {
        if !self.tolerance.is_finite()
            || self.tolerance < MIN_PATH_FLATTEN_TOLERANCE
            || self.tolerance > MAX_PATH_COORDINATE
            || self.maximum_depth == 0
            || self.maximum_depth > MAX_PATH_FLATTEN_DEPTH
        {
            return Err(PathError::InvalidFlattenOptions);
        }
        Ok(())
    }
}

/// Contiguous preserved subpath descriptor; no nested per-contour allocation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PathContour {
    first: usize,
    count: usize,
    closed: bool,
}

impl PathContour {
    pub const fn first_point(self) -> usize {
        self.first
    }

    /// Number of retained vertices, including duplicates/degenerate line endpoints.
    pub const fn point_count(self) -> usize {
        self.count
    }

    pub const fn is_closed(self) -> bool {
        self.closed
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Curve {
    Quadratic([PathPoint; 3]),
    Cubic([PathPoint; 4]),
}

impl Curve {
    fn end(self) -> PathPoint {
        match self {
            Self::Quadratic(points) => points[2],
            Self::Cubic(points) => points[3],
        }
    }

    fn flat(self, tolerance: f64) -> bool {
        let points = match &self {
            Self::Quadratic(p) => p.as_slice(),
            Self::Cubic(p) => p.as_slice(),
        };
        let start = points[0];
        let end = self.end();
        let dx = end.x - start.x;
        let dy = end.y - start.y;
        let length2 = dx * dx + dy * dy;
        // Coordinates are bounded by MAX_PATH_COORDINATE. Compare squared
        // distances to the segment without normalizing it for every control.
        points[1..points.len() - 1].iter().all(|p| {
            let x = p.x - start.x;
            let y = p.y - start.y;
            let t = if length2 == 0.0 {
                0.0
            } else {
                ((x * dx + y * dy) / length2).clamp(0.0, 1.0)
            };
            let (x, y) = (x - t * dx, y - t * dy);
            x * x + y * y <= tolerance * tolerance
        })
    }

    fn split(self) -> (Self, Self) {
        let half = |a: PathPoint, b| a.interpolate(b, MIDPOINT_PARAMETER);
        match self {
            Self::Quadratic(points) => {
                let a = half(points[0], points[1]);
                let b = half(points[1], points[2]);
                let middle = half(a, b);
                (
                    Self::Quadratic([points[0], a, middle]),
                    Self::Quadratic([middle, b, points[2]]),
                )
            }
            Self::Cubic(points) => {
                let a = half(points[0], points[1]);
                let b = half(points[1], points[2]);
                let c = half(points[2], points[3]);
                let d = half(a, b);
                let e = half(b, c);
                let middle = half(d, e);
                (
                    Self::Cubic([points[0], a, d, middle]),
                    Self::Cubic([middle, e, c, points[3]]),
                )
            }
        }
    }
}

struct FlattenWork {
    options: FlattenOptions,
    path: FlattenedPath,
    first: Option<usize>,
}

impl FlattenWork {
    fn begin(&mut self, point: PathPoint) {
        self.first = Some(self.path.points.len());
        self.path.push_point(point);
    }

    fn ensure_begin(&mut self, point: PathPoint) {
        if self.first.is_none() {
            self.begin(point);
        }
    }

    fn append(&mut self, point: PathPoint) {
        self.path.edge_count += 1;
        self.path.push_point(point);
    }

    fn finish(&mut self, closed: bool) {
        if let Some(first) = self.first.take() {
            let count = self.path.points.len() - first;
            // Filling implicitly closes open multi-point contours. Explicitly
            // closed move-only contours retain one degenerate closure edge.
            if count > 1 || closed {
                self.path.edge_count += 1;
            }
            self.path.contours.push(PathContour {
                first,
                count,
                closed,
            });
        }
    }

    // FlattenOptions bounds recursion by MAX_PATH_FLATTEN_DEPTH. Visit the
    // left branch first without allocating a work stack for each glyph.
    fn curve(&mut self, curve: Curve, depth: u8) -> Result<(), PathError> {
        if curve.flat(self.options.tolerance) {
            self.append(curve.end());
            return Ok(());
        }
        if depth >= self.options.maximum_depth {
            return Err(PathError::SubdivisionLimit);
        }
        let (left, right) = curve.split();
        if left == curve || right == curve {
            return Err(PathError::PrecisionLimit);
        }
        self.curve(left, depth + 1)?;
        self.curve(right, depth + 1)
    }
}

/// Physical order of a display's color stripes for subpixel coverage, horizontal or vertical.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PathSubpixelOrder {
    Rgb,
    Bgr,
    Vrgb,
    Vbgr,
}

/// Per-path coverage policy: Area follows the scene sampling, Center samples each pixel center
/// once (aliased glyphs) and Subpixel filters stripe coverage into separate color channels.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum PathCoverageMask {
    #[default]
    Area,
    Center,
    Subpixel(PathSubpixelOrder),
}

/// Owned line geometry preserving contour order, orientation and degenerate points.
#[derive(Debug)]
pub struct FlattenedPath {
    points: Vec<PathPoint>,
    contours: Vec<PathContour>,
    edge_count: usize,
    tolerance: f64,
    bounds: Option<PathBounds>,
    coverage_mask: PathCoverageMask,
    pub(crate) glyph_origin: Option<PathPoint>,
    // Nonzero for an unmodified cached glyph outline: equal ids at equal scale
    // and subpixel phase rasterize to the same coverage mask.
    pub(crate) glyph_shape: u64,
}

impl FlattenedPath {
    fn empty(tolerance: f64) -> Self {
        Self {
            points: Vec::new(),
            contours: Vec::new(),
            edge_count: 0,
            tolerance,
            bounds: None,
            coverage_mask: PathCoverageMask::Area,
            glyph_origin: None,
            glyph_shape: 0,
        }
    }

    /// The same contours moved by a whole-path offset. Bounds move with the points, so a
    /// cached glyph outline can be placed without flattening its curves again.
    pub(crate) fn translated(&self, dx: f64, dy: f64) -> Result<Self, PathError> {
        let move_point = |point: &PathPoint| PathPoint::new(point.x + dx, point.y + dy);
        let mut points = Vec::with_capacity(self.points.len());
        for point in &self.points {
            points.push(move_point(point)?);
        }
        let bounds = match &self.bounds {
            Some(bounds) => Some(PathBounds {
                minimum: move_point(&bounds.minimum)?,
                maximum: move_point(&bounds.maximum)?,
            }),
            None => None,
        };
        Ok(Self {
            points,
            contours: self.contours.clone(),
            edge_count: self.edge_count,
            tolerance: self.tolerance,
            bounds,
            coverage_mask: self.coverage_mask,
            glyph_origin: self.glyph_origin.as_ref().map(move_point).transpose()?,
            glyph_shape: self.glyph_shape,
        })
    }

    /// Every closed contour grown outward by dx and dy on each side (holes shrink), as
    /// FT_Outline_EmboldenXY does: vertices move along the bisector of their two edges.
    pub(crate) fn emboldened(&self, dx: f64, dy: f64) -> Result<Self, PathError> {
        let contour_points =
            |contour: &PathContour| &self.points[contour.first..contour.first + contour.count];
        let mut twice = 0.0;
        for contour in &self.contours {
            let points = contour_points(contour);
            for (index, point) in points.iter().enumerate() {
                let next = points[(index + 1) % points.len()];
                twice += point.x * next.y - next.x * point.y;
            }
        }
        // The larger (outer) contours decide which side of an edge is outside.
        let side = if twice >= 0.0 { 1.0 } else { -1.0 };
        let unit = |from: PathPoint, to: PathPoint| {
            let (x, y) = (to.x - from.x, to.y - from.y);
            let length = x.hypot(y);
            (length > 0.0).then(|| (x / length, y / length))
        };
        let mut path = Self::empty(self.tolerance).with_coverage_mask(self.coverage_mask);
        path.points.reserve_exact(self.points.len());
        for contour in &self.contours {
            let points = contour_points(contour);
            let count = points.len();
            for (index, point) in points.iter().enumerate() {
                let incoming = (1..count)
                    .find_map(|step| unit(points[(index + count - step) % count], *point));
                let outgoing =
                    (1..count).find_map(|step| unit(*point, points[(index + step) % count]));
                let moved = match (incoming, outgoing) {
                    (Some(a), Some(b)) if contour.closed => {
                        // Exact mitre up to a right-angle spike, shortened beyond it.
                        let reach = side / (1.0 + a.0 * b.0 + a.1 * b.1).max(0.5);
                        PathPoint::new(
                            point.x + (a.1 + b.1) * reach * dx,
                            point.y - (a.0 + b.0) * reach * dy,
                        )?
                    }
                    _ => *point,
                };
                path.push_point(moved);
            }
        }
        path.contours.clone_from(&self.contours);
        path.edge_count = self.edge_count;
        path.glyph_origin = self.glyph_origin;
        Ok(path)
    }

    /// The same geometry carrying a rasterizer coverage policy; transforms and clips keep it.
    pub fn with_coverage_mask(mut self, mask: PathCoverageMask) -> Self {
        self.coverage_mask = mask;
        self
    }

    pub const fn coverage_mask(&self) -> PathCoverageMask {
        self.coverage_mask
    }

    fn push_point(&mut self, point: PathPoint) {
        extend(&mut self.bounds, point);
        self.points.push(point);
    }

    // Append one closed polygon contour; every vertex starts one fill edge.
    fn push_closed(&mut self, points: &[PathPoint]) {
        self.contours.push(PathContour {
            first: self.points.len(),
            count: points.len(),
            closed: true,
        });
        self.edge_count += points.len();
        for point in points {
            self.push_point(*point);
        }
    }

    /// Independently owned affine copy keeping contour and closure order; vertices are validated
    /// before publication. Tolerance is scaled by a conservative norm estimate; not reflattening.
    pub fn transformed(
        &self,
        transform: crate::vector_transform::VectorTransform,
    ) -> Result<Self, crate::vector_transform::VectorTransformError> {
        let norm = transform.deviation_scale()?;
        let tolerance = self.tolerance * norm;
        if !tolerance.is_finite() || (self.tolerance > 0.0 && norm > 0.0 && tolerance == 0.0) {
            return Err(crate::vector_transform::VectorTransformError::ArithmeticOverflow);
        }
        let mut path = Self::empty(tolerance).with_coverage_mask(self.coverage_mask);
        path.points.reserve_exact(self.points.len());
        for point in &self.points {
            path.push_point(transform.apply(*point)?);
        }
        path.glyph_origin = self.glyph_origin.map(|p| transform.apply(p)).transpose()?;
        path.glyph_shape = self.glyph_shape;
        path.contours.clone_from(&self.contours);
        path.edge_count = self.edge_count;
        Ok(path)
    }

    // Clip filled contours to a convex rectangle keeping winding and implicit closure; degenerate
    // contours carry no area. Tolerance is unchanged; intersections use binary64 math.
    pub(crate) fn clipped_fill(&self, clip: PathBounds) -> Result<Self, PathError> {
        let mut result = Self::empty(self.tolerance).with_coverage_mask(self.coverage_mask);
        result.glyph_origin = self.glyph_origin;
        let minimum = clip.minimum;
        let maximum = clip.maximum;
        if minimum.x >= maximum.x || minimum.y >= maximum.y {
            return Ok(result);
        }
        for contour in &self.contours {
            if contour.count < 3 {
                continue;
            }
            let mut current = self.points[contour.first..contour.first + contour.count].to_vec();
            for (axis, edge, keep_above) in [
                (0, minimum.x, true),
                (0, maximum.x, false),
                (1, minimum.y, true),
                (1, maximum.y, false),
            ] {
                let Some(&last) = current.last() else {
                    break;
                };
                let coordinate = |point: PathPoint| if axis == 0 { point.x } else { point.y };
                let inside = |point| {
                    if keep_above {
                        coordinate(point) >= edge
                    } else {
                        coordinate(point) <= edge
                    }
                };
                let mut output = Vec::with_capacity(current.len());
                let mut previous = last;
                let mut previous_inside = inside(previous);
                for point in current.iter().copied() {
                    let point_inside = inside(point);
                    if previous_inside != point_inside {
                        let denominator = coordinate(point) - coordinate(previous);
                        let fraction = (edge - coordinate(previous)) / denominator;
                        if denominator == 0.0 || !(0.0..=1.0).contains(&fraction) {
                            return Err(PathError::PrecisionLimit);
                        }
                        output.push(if axis == 0 {
                            PathPoint::new(edge, previous.y + (point.y - previous.y) * fraction)?
                        } else {
                            PathPoint::new(previous.x + (point.x - previous.x) * fraction, edge)?
                        });
                    }
                    if point_inside {
                        output.push(point);
                    }
                    previous = point;
                    previous_inside = point_inside;
                }
                current = output;
            }
            if current.len() >= 3 {
                result.push_closed(&current);
            }
        }
        Ok(result)
    }

    // Intersect two filled line paths by a horizontal arrangement, giving consistently oriented
    // nonzero trapezoids. New intersections use binary64 and refuse unresolved precision.
    pub(crate) fn intersected_fill(
        &self,
        other: &Self,
        rule: PathFillRule,
        other_rule: PathFillRule,
    ) -> Result<Self, PathError> {
        let mut result =
            Self::empty(self.tolerance.max(other.tolerance)).with_coverage_mask(self.coverage_mask);
        let (Some(a), Some(b)) = (self.bounds, other.bounds) else {
            return Ok(result);
        };
        if a.minimum.x >= b.maximum.x
            || b.minimum.x >= a.maximum.x
            || a.minimum.y >= b.maximum.y
            || b.minimum.y >= a.maximum.y
        {
            return Ok(result);
        }
        let mut edges = Vec::new();
        let mut cuts = Vec::new();
        for (operand, path) in [self, other].into_iter().enumerate() {
            for edge in path.fill_edges() {
                if edge.start.y == edge.end.y {
                    continue;
                }
                let (lower, upper, winding) = if edge.start.y < edge.end.y {
                    (edge.start, edge.end, 1)
                } else {
                    (edge.end, edge.start, -1)
                };
                edges.push(FillIntersectionEdge {
                    lower,
                    upper,
                    winding,
                    operand,
                    line: edges.len(),
                });
                cuts.extend([lower.y, upper.y]);
            }
        }
        let mut parents: Vec<usize> = (0..edges.len()).collect();
        for a in 0..edges.len() {
            for b in a + 1..edges.len() {
                match crossing(edges[a], edges[b])? {
                    FillIntersectionCrossing::None => {}
                    FillIntersectionCrossing::Collinear => {
                        let a = fill_intersection_root(&mut parents, a);
                        let b = fill_intersection_root(&mut parents, b);
                        if a != b {
                            parents[b] = a;
                        }
                    }
                    FillIntersectionCrossing::Point(point) => cuts.push(point.y),
                }
            }
        }
        for (index, edge) in edges.iter_mut().enumerate() {
            edge.line = fill_intersection_root(&mut parents, index);
        }
        cuts.sort_unstable_by(f64::total_cmp);
        cuts.dedup();
        let mut samples = Vec::with_capacity(edges.len());
        let mut line_x = vec![None; edges.len()];
        let rules = [rule, other_rule];
        let inside = |winding: [i32; 2], parity: [bool; 2]| {
            rules
                .into_iter()
                .enumerate()
                .all(|(operand, rule)| match rule {
                    PathFillRule::NonZero => winding[operand] != 0,
                    PathFillRule::EvenOdd => parity[operand],
                })
        };
        for band in cuts.windows(2) {
            let [low, high] = [band[0], band[1]];
            let middle = low + (high - low) * MIDPOINT_PARAMETER;
            if middle <= low || middle >= high {
                return Err(PathError::PrecisionLimit);
            }
            samples.clear();
            line_x.fill(None);
            for (index, edge) in edges.iter().enumerate() {
                if edge.lower.y < middle && middle < edge.upper.y {
                    let x = *line_x[edge.line].get_or_insert_with(|| edge.x_at(middle));
                    samples.push((x, index));
                }
            }
            samples.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
            let mut winding = [0_i32; 2];
            let mut parity = [false; 2];
            let mut first = 0;
            let mut left = None;
            while first < samples.len() {
                let (x, sample_edge) = samples[first];
                let before = inside(winding, parity);
                let mut end = first;
                while end < samples.len() && samples[end].0 == x {
                    let edge = edges[samples[end].1];
                    if edge.line != edges[sample_edge].line {
                        return Err(PathError::PrecisionLimit);
                    }
                    winding[edge.operand] += edge.winding;
                    parity[edge.operand] = !parity[edge.operand];
                    end += 1;
                }
                let after = inside(winding, parity);
                if !before && after {
                    left = Some(sample_edge);
                }
                if before && !after {
                    let left = left.take().ok_or(PathError::PrecisionLimit)?;
                    fill_intersection_trapezoid(&mut result, &edges, left, sample_edge, low, high)?;
                }
                first = end;
            }
            if left.is_some() || winding != [0; 2] || parity != [false; 2] {
                return Err(PathError::PrecisionLimit);
            }
        }
        Ok(result)
    }

    pub fn points(&self) -> &[PathPoint] {
        &self.points
    }

    pub fn contours(&self) -> &[PathContour] {
        &self.contours
    }

    /// Borrow one exact subpath's vertices, including duplicated endpoints.
    pub fn contour_points(&self, index: usize) -> Option<&[PathPoint]> {
        self.contours
            .get(index)
            .map(|contour| &self.points[contour.first..contour.first + contour.count])
    }

    /// Count fill edges, including implicit open-subpath closure and degeneracies.
    pub const fn fill_edge_count(&self) -> usize {
        self.edge_count
    }

    pub const fn tolerance(&self) -> f64 {
        self.tolerance
    }

    /// Exact min/max of the stored vertices, without curve or stroke expansion.
    pub const fn bounds(&self) -> Option<PathBounds> {
        self.bounds
    }

    /// Iterate all fill edges, implicitly closing open subpaths with multiple points.
    pub fn fill_edges(&self) -> PathEdges<'_> {
        PathEdges {
            path: self,
            contour: 0,
            point: 0,
            implicit_close: true,
        }
    }

    /// Iterate drawing edges, closing only subpaths terminated by explicit Close.
    /// This does not implement stroke width, caps, joins or raster coverage.
    pub fn drawing_edges(&self) -> PathEdges<'_> {
        PathEdges {
            path: self,
            contour: 0,
            point: 0,
            implicit_close: false,
        }
    }

    /// Exact winding/parity of stored line geometry with half-open vertical crossing rules;
    /// Boundary uses exact binary64 orientation, no epsilon. Beziers are not evaluated exactly.
    pub fn evaluate(&self, point: PathPoint, rule: PathFillRule) -> PathPointEvaluation {
        let mut winding = 0i32;
        let mut boundary = false;
        for edge in self.fill_edges() {
            boundary |= add_crossing(edge.start, edge.end, point, &mut winding);
        }
        // Each crossing changes the winding by one in either direction.
        let parity = winding & 1 != 0;
        let inside = match rule {
            PathFillRule::NonZero => winding != 0,
            PathFillRule::EvenOdd => parity,
        };
        PathPointEvaluation {
            winding,
            parity,
            location: if boundary {
                PathPointLocation::Boundary
            } else if inside {
                PathPointLocation::Inside
            } else {
                PathPointLocation::Outside
            },
        }
    }
}

// Canonical upward edges share one line identifier when their exact binary64
// supporting lines coincide. Winding retains the original contour direction.
#[derive(Clone, Copy)]
struct FillIntersectionEdge {
    lower: PathPoint,
    upper: PathPoint,
    winding: i32,
    operand: usize,
    line: usize,
}

impl FillIntersectionEdge {
    fn x_at(self, y: f64) -> f64 {
        if y <= self.lower.y {
            self.lower.x
        } else if y >= self.upper.y {
            self.upper.x
        } else {
            self.lower
                .interpolate(
                    self.upper,
                    (y - self.lower.y) / (self.upper.y - self.lower.y),
                )
                .x
        }
    }
}

enum FillIntersectionCrossing {
    None,
    Collinear,
    Point(PathPoint),
}

fn crossing(
    a: FillIntersectionEdge,
    b: FillIntersectionEdge,
) -> Result<FillIntersectionCrossing, PathError> {
    if a.upper.y <= b.lower.y
        || b.upper.y <= a.lower.y
        || a.lower.x.max(a.upper.x) < b.lower.x.min(b.upper.x)
        || b.lower.x.max(b.upper.x) < a.lower.x.min(a.upper.x)
    {
        return Ok(FillIntersectionCrossing::None);
    }
    let b_lower = exact_orientation(a.lower, a.upper, b.lower);
    let b_upper = exact_orientation(a.lower, a.upper, b.upper);
    if b_lower == PathOrientation::Collinear && b_upper == PathOrientation::Collinear {
        return Ok(FillIntersectionCrossing::Collinear);
    }
    let a_lower = exact_orientation(b.lower, b.upper, a.lower);
    let a_upper = exact_orientation(b.lower, b.upper, a.upper);
    if [b_lower, b_upper, a_lower, a_upper].contains(&PathOrientation::Collinear)
        || b_lower == b_upper
        || a_lower == a_upper
    {
        return Ok(FillIntersectionCrossing::None);
    }
    let rx = a.upper.x - a.lower.x;
    let ry = a.upper.y - a.lower.y;
    let sx = b.upper.x - b.lower.x;
    let sy = b.upper.y - b.lower.y;
    let qx = b.lower.x - a.lower.x;
    let qy = b.lower.y - a.lower.y;
    let t = (qx * sy - qy * sx) / (rx * sy - ry * sx);
    if !t.is_finite() || t <= 0.0 || t >= 1.0 {
        return Err(PathError::PrecisionLimit);
    }
    let point = a.lower.interpolate(a.upper, t);
    if point.y <= a.lower.y.max(b.lower.y)
        || point.y >= a.upper.y.min(b.upper.y)
        || point.x < a.lower.x.min(a.upper.x).max(b.lower.x.min(b.upper.x))
        || point.x > a.lower.x.max(a.upper.x).min(b.lower.x.max(b.upper.x))
    {
        return Err(PathError::PrecisionLimit);
    }
    Ok(FillIntersectionCrossing::Point(point))
}

fn fill_intersection_root(parents: &mut [usize], mut index: usize) -> usize {
    while parents[index] != index {
        let parent = parents[index];
        parents[index] = parents[parent];
        index = parent;
    }
    index
}

fn fill_intersection_trapezoid(
    result: &mut FlattenedPath,
    edges: &[FillIntersectionEdge],
    left: usize,
    right: usize,
    low: f64,
    high: f64,
) -> Result<(), PathError> {
    let mut top = [edges[left].x_at(low), edges[right].x_at(low)];
    let mut bottom = [edges[left].x_at(high), edges[right].x_at(high)];
    let (first, second) = (edges[left.min(right)], edges[left.max(right)]);
    if let FillIntersectionCrossing::Point(point) = crossing(first, second)? {
        if point.y == low {
            top = [point.x; 2];
        }
        if point.y == high {
            bottom = [point.x; 2];
        }
    }
    if top[0] > top[1] || bottom[0] > bottom[1] {
        return Err(PathError::PrecisionLimit);
    }
    if top[0] == top[1] && bottom[0] == bottom[1] {
        return Ok(());
    }
    result.push_closed(&[
        PathPoint::new(top[0], low)?,
        PathPoint::new(top[1], low)?,
        PathPoint::new(bottom[1], high)?,
        PathPoint::new(bottom[0], high)?,
    ]);
    Ok(())
}

/// One ordered edge, retaining which contour and whether it closes that contour.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PathEdge {
    pub start: PathPoint,
    pub end: PathPoint,
    pub contour: usize,
    /// True for explicit or implicit closure, including degenerate closure edges.
    pub closing: bool,
}

/// Allocation-free iterator over checked contiguous contour geometry.
pub struct PathEdges<'a> {
    path: &'a FlattenedPath,
    contour: usize,
    point: usize,
    implicit_close: bool,
}

impl Iterator for PathEdges<'_> {
    type Item = PathEdge;
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let contour = self.path.contours.get(self.contour)?;
            let close = contour.closed || (self.implicit_close && contour.count > 1);
            let edges = contour.count - 1 + usize::from(close);
            if self.point >= edges {
                self.contour += 1;
                self.point = 0;
                continue;
            }
            let closing = self.point == contour.count - 1;
            let start = self.path.points[contour.first + self.point];
            let end = self.path.points[contour.first + if closing { 0 } else { self.point + 1 }];
            self.point += 1;
            return Some(PathEdge {
                start,
                end,
                contour: self.contour,
                closing,
            });
        }
    }
}

/// Supported geometric fill rules, independent of paints and pixel coverage.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PathFillRule {
    /// Inside when signed crossing winding is nonzero; contour orientation matters.
    #[default]
    NonZero,
    /// Inside when crossing count is odd, independent of contour orientation.
    EvenOdd,
}

/// Exact classification of one stored line-geometry query point.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PathPointLocation {
    Inside,
    Outside,
    /// Point lies exactly on a retained edge, including degenerate closed edges.
    Boundary,
}

/// Raw half-open crossing evidence, including when location is Boundary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PathPointEvaluation {
    /// Signed upward-minus-downward crossing winding, with Cartesian orientation.
    pub winding: i32,
    /// Odd crossing count; holes/order are evaluated across every contour.
    pub parity: bool,
    pub location: PathPointLocation,
}

/// Sign of the exact Cartesian determinant for stored binary64 coordinates.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PathOrientation {
    Left,
    Right,
    /// Exact binary64 determinant is zero, without a floating epsilon.
    Collinear,
}

fn dyadic(value: f64) -> (u64, i32, bool) {
    let bits = value.to_bits();
    let exponent = ((bits >> FRACTION_BITS) & EXPONENT_MASK) as i32;
    let fraction = bits & ((1u64 << FRACTION_BITS) - 1);
    if exponent == 0 {
        (fraction, SUBNORMAL_EXPONENT, bits >> SIGN_BIT != 0)
    } else {
        (
            fraction | (1u64 << FRACTION_BITS),
            exponent - EXPONENT_BIAS - FRACTION_BITS as i32,
            bits >> SIGN_BIT != 0,
        )
    }
}

fn add_word(values: &mut [u64; ORIENTATION_LIMBS], mut index: usize, mut word: u64) {
    while word != 0 {
        let sum = u128::from(values[index]) + u128::from(word);
        values[index] = sum as u64;
        word = (sum >> LIMB_BITS) as u64;
        index += 1;
    }
}

fn product(
    positive: &mut [u64; ORIENTATION_LIMBS],
    negative: &mut [u64; ORIENTATION_LIMBS],
    left: f64,
    right: f64,
    subtract: bool,
) {
    let (left, left_exponent, left_negative) = dyadic(left);
    let (right, right_exponent, right_negative) = dyadic(right);
    let value = u128::from(left) * u128::from(right);
    if value == 0 {
        return;
    }
    let shift = (left_exponent + right_exponent - PRODUCT_BASE_EXPONENT) as usize;
    let index = shift / LIMB_BITS;
    let offset = shift % LIMB_BITS;
    let low = value as u64;
    let high = (value >> LIMB_BITS) as u64;
    let words = if offset == 0 {
        [low, high, 0]
    } else {
        [
            low << offset,
            (high << offset) | (low >> (LIMB_BITS - offset)),
            high >> (LIMB_BITS - offset),
        ]
    };
    let target = if left_negative ^ right_negative ^ subtract {
        negative
    } else {
        positive
    };
    for (word_index, word) in words.into_iter().enumerate() {
        add_word(target, index + word_index, word);
    }
}

/// Count a crossing of the positive x ray, returning true for a boundary hit.
/// Both endpoints belong to the boundary. Only the lower one counts for winding.
#[inline]
pub(crate) fn add_crossing(a: PathPoint, b: PathPoint, p: PathPoint, winding: &mut i32) -> bool {
    let (low, high, step) = if a.y <= b.y { (a, b, 1) } else { (b, a, -1) };
    if p.y < low.y || p.y > high.y || (p.x > low.x && p.x > high.x) {
        return false;
    }
    // Wholly rightward edges cross without a determinant. Inside the edge
    // bounds, horizontal and vertical segments always contain the sample.
    if p.x >= low.x || p.x >= high.x {
        if low.x == high.x || low.y == high.y {
            return true;
        }
        match exact_orientation(low, high, p) {
            PathOrientation::Collinear => return true,
            PathOrientation::Right => return false,
            PathOrientation::Left => {}
        }
    }
    if p.y < high.y {
        *winding += step;
    }
    false
}

/// Exact sign for bounded binary64 points. Each product rounds two differences
/// and one multiply. Allow four full epsilons of relative error including the
/// final subtraction, with a floor for underflow. Close calls use exact integers.
#[inline]
pub fn exact_orientation(a: PathPoint, b: PathPoint, c: PathPoint) -> PathOrientation {
    const SIGN_ERROR: f64 = 4.0 * f64::EPSILON;
    let left = (a.x - c.x) * (b.y - c.y);
    let right = (a.y - c.y) * (b.x - c.x);
    let det = left - right;
    let error = SIGN_ERROR * (left.abs() + right.abs()) + f64::MIN_POSITIVE;
    if det > error {
        PathOrientation::Left
    } else if det < -error {
        PathOrientation::Right
    } else {
        dyadic_orientation(a, b, c)
    }
}

fn dyadic_orientation(a: PathPoint, b: PathPoint, c: PathPoint) -> PathOrientation {
    let mut positive = [0u64; ORIENTATION_LIMBS];
    let mut negative = [0u64; ORIENTATION_LIMBS];
    // det = ax*by + bx*cy + cx*ay - ay*bx - by*cx - cy*ax.
    for (left, right, subtract) in [
        (a.x, b.y, false),
        (b.x, c.y, false),
        (c.x, a.y, false),
        (a.y, b.x, true),
        (b.y, c.x, true),
        (c.y, a.x, true),
    ] {
        product(&mut positive, &mut negative, left, right, subtract);
    }
    for index in (0..ORIENTATION_LIMBS).rev() {
        match positive[index].cmp(&negative[index]) {
            Ordering::Greater => return PathOrientation::Left,
            Ordering::Less => return PathOrientation::Right,
            Ordering::Equal => {}
        }
    }
    PathOrientation::Collinear
}
