//! Module: hex_toolkit.vector_stroke
//! Purpose: Build fillable stroke geometry from immutable line contours.
//! Created: 2026-10-05
//! Architecture: Produces consistently oriented NonZero primitives to avoid double blending.
//! Caller units cover geometry, width, dashes and tolerance; transform/stroke order is explicit.
//! Legacy line consumers use Cairo1.18.4 dash and endpoint-cap rules, including zero intervals.
//! Provenance: cairo-stroke-dash.c and cairo-path-stroke.c, University of Southern California,
//! Carl Worth and Chris Wilson, LGPL-2.1 or MPL-1.1.
//! Reference: https://www.w3.org/TR/SVG2/painting.html#StrokeShape

#![deny(unsafe_code)]

use crate::vector_path::{
    FlattenOptions, FlattenedPath, PathBuilder, PathCommand, PathError, PathFillRule,
    PathOrientation, PathPoint, PathSnapshot, exact_orientation,
};
use std::f64::consts::{FRAC_PI_2, PI, TAU};
use std::fmt;

/// Largest supported width and dash interval in caller units.
pub const MAX_STROKE_LENGTH: f64 = 1.0e6;
/// Smallest positive width/dash interval; zero width is separately supported.
pub const MIN_STROKE_LENGTH: f64 = 1.0e-6;
/// Nonzero segments shorter than this fail instead of guessing a tangent.
pub const MIN_STROKE_SEGMENT_LENGTH: f64 = 1.0e-9;
/// Smallest positive arc approximation tolerance in caller units.
pub const MIN_STROKE_ARC_TOLERANCE: f64 = 1.0e-9;
const DEFAULT_STROKE_WIDTH: f64 = 1.0;
const DEFAULT_MITER_LIMIT: f64 = 10.0;
const DEFAULT_ARC_TOLERANCE: f64 = 0.25;
const MAX_DASH_PHASE: f64 = 1.0e12;
const MIN_CIRCLE_SEGMENTS: usize = 4;
const CAIRO_FIXED_FRACTION_BITS: u32 = 8;
const CAIRO_DASH_STEP_ERROR: f64 = 1.0 / (2.0 * (1_u32 << CAIRO_FIXED_FRACTION_BITS) as f64);

/// Explicit end-of-run shape.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum StrokeCap {
    /// Stop at the endpoint's perpendicular plane.
    #[default]
    Butt,
    /// Add an approximated radius-half-width semicircle.
    Round,
    /// Extend by half-width along the endpoint tangent.
    Square,
}

/// Explicit outer-corner shape; inner corners are covered by segment union.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum StrokeJoin {
    /// Intersect offset edges, falling back to bevel above the miter limit.
    #[default]
    Miter,
    /// Add an approximated circular outer sector.
    Round,
    /// Connect the two outer offsets directly.
    Bevel,
}

/// Failure with no partially returned stroke geometry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StrokeError {
    InvalidOptions,
    /// Unsupported pattern/domain, including a zero-total or nonline zero-dash pattern.
    UnsupportedDash,
    /// Numeric direction, splitting or offsets stopped making useful progress.
    PrecisionLimit,
    Path(PathError),
}

impl fmt::Display for StrokeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "vector stroke rejected: {self:?}")
    }
}

impl std::error::Error for StrokeError {}

impl From<PathError> for StrokeError {
    fn from(error: PathError) -> Self {
        Self::Path(error)
    }
}

/// Owned nonnegative dash intervals with positive total, even count and finite phase;
/// empty is solid. Zero intervals are supported by the legacy line consumer only.
#[derive(Clone, Debug)]
pub struct StrokeDash {
    intervals: Vec<f64>,
    phase: f64,
    cycle: f64,
}

impl StrokeDash {
    /// Copy intervals and repeat odd-count patterns once; positive phase advances into the cycle,
    /// negative wraps backward. The same normalized phase starts each source contour.
    pub fn new(intervals: &[f64], phase: f64) -> Result<Self, StrokeError> {
        if !phase.is_finite() || phase.abs() > MAX_DASH_PHASE {
            return Err(StrokeError::InvalidOptions);
        }
        if intervals.iter().any(|length| {
            !length.is_finite()
                || *length < 0.0
                || (*length != 0.0 && *length < MIN_STROKE_LENGTH)
                || *length > MAX_STROKE_LENGTH
        }) {
            return Err(StrokeError::UnsupportedDash);
        }
        let repetitions = if intervals.len() % 2 == 0 { 1 } else { 2 };
        let copied = intervals.repeat(repetitions);
        let cycle = copied.iter().sum::<f64>();
        if !copied.is_empty() && cycle == 0.0 {
            return Err(StrokeError::UnsupportedDash);
        }
        Ok(Self {
            intervals: copied,
            phase: if cycle == 0.0 {
                0.0
            } else {
                phase.rem_euclid(cycle)
            },
            cycle,
        })
    }

    /// Borrow normalized even-count nonnegative intervals; empty denotes solid.
    pub fn intervals(&self) -> &[f64] {
        &self.intervals
    }

    /// Read the normalized nonnegative phase in caller path units.
    pub const fn phase(&self) -> f64 {
        self.phase
    }

    /// Read total repeated cycle length; zero denotes solid.
    pub const fn cycle(&self) -> f64 {
        self.cycle
    }
}

/// Caller-unit stroke options; validation occurs before any output allocation.
#[derive(Clone, Debug)]
pub struct StrokeOptions {
    /// Zero means no ink. Positive width must satisfy the explicit supported range.
    pub width: f64,
    pub cap: StrokeCap,
    pub join: StrokeJoin,
    /// Miter-tip distance divided by half-width; must be in the supported range.
    pub miter_limit: f64,
    /// Maximum numeric circular sagitta criterion in caller path units.
    pub arc_tolerance: f64,
    /// Optional positive dash pattern, with per-contour phase reset.
    pub dash: Option<StrokeDash>,
}

impl Default for StrokeOptions {
    fn default() -> Self {
        Self {
            width: DEFAULT_STROKE_WIDTH,
            cap: StrokeCap::Butt,
            join: StrokeJoin::Miter,
            miter_limit: DEFAULT_MITER_LIMIT,
            arc_tolerance: DEFAULT_ARC_TOLERANCE,
            dash: None,
        }
    }
}

impl StrokeOptions {
    fn validate(&self) -> Result<(), StrokeError> {
        if !self.width.is_finite()
            || self.width < 0.0
            || self.width > MAX_STROKE_LENGTH
            || (self.width != 0.0 && self.width < MIN_STROKE_LENGTH)
            || !self.miter_limit.is_finite()
            || self.miter_limit < 1.0
            || !self.arc_tolerance.is_finite()
            || !(MIN_STROKE_ARC_TOLERANCE..=MAX_STROKE_LENGTH).contains(&self.arc_tolerance)
        {
            return Err(StrokeError::InvalidOptions);
        }
        Ok(())
    }
}

/// One owned stroke-as-fill, to be painted once with NonZero winding.
/// EvenOdd would cancel overlapping union pieces and is not supported here.
#[derive(Debug)]
pub struct StrokeGeometry {
    path: PathSnapshot,
    flattened: FlattenedPath,
}

impl StrokeGeometry {
    /// Build stroke geometry without borrowing the path after return;
    /// units are the input coordinates. Round arithmetic is f64; no partial result on failure.
    pub fn prepare(source: &FlattenedPath, options: &StrokeOptions) -> Result<Self, StrokeError> {
        options.validate()?;
        if options
            .dash
            .as_ref()
            .is_some_and(|dash| dash.intervals.contains(&0.0))
        {
            return Err(StrokeError::UnsupportedDash);
        }
        let mut work = StrokeWork::new(options);
        if options.width != 0.0 {
            for (index, contour) in source.contours().iter().enumerate() {
                let original = source.contour_points(index).unwrap_or_default();
                if original.len() == 1 && !contour.is_closed() {
                    continue;
                }
                let mut points = Vec::with_capacity(original.len());
                for point in original {
                    if points.last() != Some(point) {
                        points.push(*point);
                    }
                }
                if contour.is_closed() && points.len() > 1 && points.last() == points.first() {
                    points.pop();
                }
                if points.len() == 1 {
                    let on = options
                        .dash
                        .as_ref()
                        .filter(|dash| !dash.intervals.is_empty())
                        .map_or(true, |dash| DashCursor::new(dash).on());
                    if on && options.cap == StrokeCap::Round {
                        work.circle(points[0])?;
                    }
                    // A move-only path has no stroke; for zero-length paths Cairo supplies a round
                    // dot. Butt/square emit no ink here (indeterminate tangent).
                    continue;
                }
                if let Some(dash) = options
                    .dash
                    .as_ref()
                    .filter(|dash| !dash.intervals.is_empty())
                {
                    for run in work.dashed_runs(&points, contour.is_closed(), dash)? {
                        work.stroke_run(&run)?;
                    }
                } else {
                    work.stroke_run(&Run {
                        points,
                        closed: contour.is_closed(),
                    })?;
                }
            }
        }
        work.finish()
    }

    pub(crate) fn prepare_cairo_line(
        start: PathPoint,
        end: PathPoint,
        options: &StrokeOptions,
    ) -> Result<Self, StrokeError> {
        options.validate()?;
        let mut work = StrokeWork::new(options);
        if options.width != 0.0 {
            if start == end {
                let on = options
                    .dash
                    .as_ref()
                    .filter(|dash| !dash.intervals.is_empty())
                    .is_none_or(|dash| DashCursor::new(dash).on());
                if on && options.cap == StrokeCap::Round {
                    work.circle(start)?;
                }
            } else {
                work.cairo_line(start, end)?;
            }
        }
        work.finish()
    }

    pub fn path(&self) -> &PathSnapshot {
        &self.path
    }

    pub fn flattened(&self) -> &FlattenedPath {
        &self.flattened
    }

    pub fn into_flattened(self) -> FlattenedPath {
        self.flattened
    }

    /// Required union fill rule; all generated pieces have positive orientation.
    pub const fn fill_rule(&self) -> PathFillRule {
        PathFillRule::NonZero
    }
}

#[derive(Clone, Copy)]
struct Direction {
    x: f64,
    y: f64,
}

impl Direction {
    fn between(start: PathPoint, end: PathPoint) -> Result<(Self, f64), StrokeError> {
        let x = end.x() - start.x();
        let y = end.y() - start.y();
        let length = x.hypot(y);
        if length < MIN_STROKE_SEGMENT_LENGTH {
            return Err(StrokeError::PrecisionLimit);
        }
        Ok((
            Self {
                x: x / length,
                y: y / length,
            },
            length,
        ))
    }

    fn normal(self, side: f64) -> Self {
        Self {
            x: -self.y * side,
            y: self.x * side,
        }
    }

    fn offset(self, center: PathPoint, distance: f64) -> Result<PathPoint, StrokeError> {
        let point = PathPoint::new(
            center.x() + self.x * distance,
            center.y() + self.y * distance,
        )?;
        if distance != 0.0 && point == center {
            return Err(StrokeError::PrecisionLimit);
        }
        Ok(point)
    }
}

struct Run {
    points: Vec<PathPoint>,
    closed: bool,
}

fn finish_run(runs: &mut Vec<Run>, active: &mut Vec<PathPoint>) {
    if !active.is_empty() {
        runs.push(Run {
            points: std::mem::take(active),
            closed: false,
        });
    }
}

struct DashCursor<'a> {
    dash: &'a StrokeDash,
    index: usize,
    remaining: f64,
}

impl<'a> DashCursor<'a> {
    fn new(dash: &'a StrokeDash) -> Self {
        let mut phase = dash.phase;
        let mut index = 0usize;
        while phase > 0.0 && phase >= dash.intervals[index] {
            phase -= dash.intervals[index];
            index = (index + 1) % dash.intervals.len();
        }
        Self {
            dash,
            index,
            remaining: dash.intervals[index] - phase,
        }
    }

    fn on(&self) -> bool {
        self.index % 2 == 0
    }

    fn advance(&mut self) {
        self.index = (self.index + 1) % self.dash.intervals.len();
        self.remaining = self.dash.intervals[self.index];
    }

    fn cairo_step(&mut self, step: f64) {
        self.remaining -= step;
        if self.remaining < CAIRO_DASH_STEP_ERROR {
            self.index = (self.index + 1) % self.dash.intervals.len();
            self.remaining += self.dash.intervals[self.index];
        }
    }
}

struct StrokeWork<'a> {
    options: &'a StrokeOptions,
    radius: f64,
    builder: PathBuilder,
}

fn point_push(points: &mut Vec<PathPoint>, point: PathPoint) {
    if points.last() != Some(&point) {
        points.push(point);
    }
}

impl<'a> StrokeWork<'a> {
    fn new(options: &'a StrokeOptions) -> Self {
        Self {
            options,
            radius: options.width * 0.5,
            builder: PathBuilder::new(),
        }
    }

    fn finish(self) -> Result<StrokeGeometry, StrokeError> {
        let path = self.builder.snapshot();
        let flattened = path.flatten(FlattenOptions::default())?;
        Ok(StrokeGeometry { path, flattened })
    }

    fn cairo_line(&mut self, start: PathPoint, end: PathPoint) -> Result<(), StrokeError> {
        let (direction, length) = Direction::between(start, end)?;
        let options = self.options;
        let Some(dash) = options
            .dash
            .as_ref()
            .filter(|dash| !dash.intervals.is_empty())
        else {
            self.rectangle(start, end, direction)?;
            self.cap(start, direction, true)?;
            return self.cap(end, direction, false);
        };
        let mut cursor = DashCursor::new(dash);
        let mut remaining = length;
        let mut point = start;
        let mut ending_on_face = false;
        while remaining > 0.0 {
            let step = cursor.remaining.min(remaining);
            let next_remaining = remaining - step;
            if step < 0.0 || (step > 0.0 && next_remaining >= remaining) {
                return Err(StrokeError::PrecisionLimit);
            }
            let next = if next_remaining == 0.0 {
                end
            } else {
                let fraction = (length - next_remaining) / length;
                PathPoint::new(
                    start.x() * (1.0 - fraction) + end.x() * fraction,
                    start.y() * (1.0 - fraction) + end.y() * fraction,
                )?
            };
            if step > 0.0 && next == point {
                return Err(StrokeError::PrecisionLimit);
            }
            if cursor.on() {
                self.rectangle(point, next, direction)?;
                // Zero on intervals have a known line tangent, so square caps form a full square
                // and round caps a disk. No indeterminate zero-length subpath arises.
                self.cap(point, direction, true)?;
                self.cap(next, direction, false)?;
                ending_on_face = next_remaining == 0.0;
            } else {
                ending_on_face = false;
            }
            cursor.cairo_step(step);
            remaining = next_remaining;
            point = next;
        }
        if cursor.on() && !ending_on_face {
            // Cairo preserves the face of a transition onto the next dash at
            // the exact path endpoint, including the otherwise degenerate caps.
            self.cap(end, direction, true)?;
            self.cap(end, direction, false)?;
        }
        Ok(())
    }

    fn dashed_runs(
        &mut self,
        points: &[PathPoint],
        closed: bool,
        dash: &StrokeDash,
    ) -> Result<Vec<Run>, StrokeError> {
        let mut cursor = DashCursor::new(dash);
        let mut runs = Vec::new();
        let mut active = Vec::new();
        let segments = points.len() - 1 + usize::from(closed);
        for index in 0..segments {
            let a = points[index];
            let b = points[(index + 1) % points.len()];
            let (_, length) = Direction::between(a, b)?;
            let mut along = 0.0;
            let mut start = a;
            while along < length {
                let remaining = length - along;
                let step = remaining.min(cursor.remaining);
                let next = along + step;
                if step <= 0.0 || next <= along {
                    return Err(StrokeError::PrecisionLimit);
                }
                let segment_done = step >= remaining;
                let dash_done = step >= cursor.remaining;
                let end = if segment_done {
                    b
                } else {
                    let t = next / length;
                    PathPoint::new(a.x() * (1.0 - t) + b.x() * t, a.y() * (1.0 - t) + b.y() * t)?
                };
                if end == start {
                    return Err(StrokeError::PrecisionLimit);
                }
                if cursor.on() {
                    point_push(&mut active, start);
                    point_push(&mut active, end);
                }
                if dash_done {
                    if cursor.on() {
                        finish_run(&mut runs, &mut active);
                    }
                    cursor.advance();
                } else {
                    cursor.remaining -= step;
                }
                along = if segment_done { length } else { next };
                start = end;
            }
        }
        finish_run(&mut runs, &mut active);
        if closed && !runs.is_empty() {
            let begins_at_seam = runs[0].points.first() == points.first();
            let ends_at_seam = runs.last().and_then(|run| run.points.last()) == points.first();
            if begins_at_seam && ends_at_seam {
                if runs.len() == 1 {
                    let run = &mut runs[0];
                    run.points.pop();
                    run.closed = true;
                } else {
                    let first = runs.remove(0);
                    let mut last = runs.pop().ok_or(StrokeError::PrecisionLimit)?;
                    last.points.extend(first.points.into_iter().skip(1));
                    runs.push(last);
                }
            }
        }
        Ok(runs)
    }

    fn polygon(&mut self, points: &[PathPoint]) -> Result<(), StrokeError> {
        let mut orientation = PathOrientation::Collinear;
        // Every emitted primitive is convex (a sector sweeps at most pi); exact fan signs set
        // orientation. No arbitrary corner sign for near-degenerate rounded polygons.
        for index in 1..points.len() - 1 {
            let sign = exact_orientation(points[0], points[index], points[index + 1]);
            if sign == PathOrientation::Collinear {
                continue;
            }
            if orientation != PathOrientation::Collinear && orientation != sign {
                return Err(StrokeError::PrecisionLimit);
            }
            orientation = sign;
        }
        if orientation == PathOrientation::Collinear {
            return Ok(());
        }
        let reversed = orientation == PathOrientation::Right;
        let first = if reversed { points.len() - 1 } else { 0 };
        self.builder.push(PathCommand::Move(points[first]))?;
        for position in 1..points.len() {
            let index = if reversed {
                points.len() - 1 - position
            } else {
                position
            };
            self.builder.push(PathCommand::Line(points[index]))?;
        }
        self.builder.push(PathCommand::Close)?;
        Ok(())
    }

    fn rectangle(
        &mut self,
        a: PathPoint,
        b: PathPoint,
        direction: Direction,
    ) -> Result<(), StrokeError> {
        let normal = direction.normal(1.0);
        self.polygon(&[
            normal.offset(a, self.radius)?,
            normal.offset(a, -self.radius)?,
            normal.offset(b, -self.radius)?,
            normal.offset(b, self.radius)?,
        ])
    }

    fn arc_count(&self, angle: f64) -> Result<usize, StrokeError> {
        // Sagitta = 2r sin(theta/4)^2. This form avoids subtracting a tiny
        // tolerance/radius ratio from one before acos. Numeric, not certified.
        let maximum_angle = (4.0
            * (self.options.arc_tolerance / (2.0 * self.radius))
                .min(1.0)
                .sqrt()
                .asin())
        .min(FRAC_PI_2);
        if !maximum_angle.is_finite() || maximum_angle <= 0.0 {
            return Err(StrokeError::PrecisionLimit);
        }
        Ok(((angle.abs() / maximum_angle).ceil() as usize).max(1))
    }

    fn arc(
        &mut self,
        center: PathPoint,
        start: Direction,
        end: Direction,
        sweep: f64,
    ) -> Result<(), StrokeError> {
        let count = self.arc_count(sweep)?;
        let mut points = Vec::with_capacity(count + 2);
        points.push(center);
        points.push(start.offset(center, self.radius)?);
        let angle = start.y.atan2(start.x);
        for index in 1..count {
            let theta = angle + sweep * index as f64 / count as f64;
            points.push(
                Direction {
                    x: theta.cos(),
                    y: theta.sin(),
                }
                .offset(center, self.radius)?,
            );
        }
        points.push(end.offset(center, self.radius)?);
        self.polygon(&points)
    }

    fn circle(&mut self, center: PathPoint) -> Result<(), StrokeError> {
        let count = self.arc_count(TAU)?.max(MIN_CIRCLE_SEGMENTS);
        let points = (0..count)
            .map(|index| {
                let theta = TAU * index as f64 / count as f64;
                Direction {
                    x: theta.cos(),
                    y: theta.sin(),
                }
                .offset(center, self.radius)
            })
            .collect::<Result<Vec<_>, _>>()?;
        self.polygon(&points)
    }

    fn join(
        &mut self,
        previous: PathPoint,
        center: PathPoint,
        next: PathPoint,
    ) -> Result<(), StrokeError> {
        let (incoming, _) = Direction::between(previous, center)?;
        let (outgoing, _) = Direction::between(center, next)?;
        let orientation = exact_orientation(previous, center, next);
        let dot = (incoming.x * outgoing.x + incoming.y * outgoing.y).clamp(-1.0, 1.0);
        if orientation == PathOrientation::Collinear {
            if dot >= 0.0 {
                return Ok(());
            }
            if self.options.join == StrokeJoin::Round {
                return self.circle(center);
            }
            return Ok(());
        }
        // A left turn's outer side is right; a right turn's outer side is left.
        let side = if orientation == PathOrientation::Left {
            -1.0
        } else {
            1.0
        };
        let a = incoming.normal(side);
        let b = outgoing.normal(side);
        let outer_a = a.offset(center, self.radius)?;
        let outer_b = b.offset(center, self.radius)?;
        match self.options.join {
            StrokeJoin::Bevel => self.polygon(&[center, outer_a, outer_b]),
            StrokeJoin::Round => {
                let cross = incoming.x * outgoing.y - incoming.y * outgoing.x;
                let sweep = cross.atan2(dot);
                if sweep == 0.0 || (sweep > 0.0) != (orientation == PathOrientation::Left) {
                    return Err(StrokeError::PrecisionLimit);
                }
                self.arc(center, a, b, sweep)
            }
            StrokeJoin::Miter => {
                let denominator = 1.0 + dot;
                // Tip offset is r(n_in+n_out)/(1+dot), so its length/r
                // gives the conventional miter-length/stroke-width ratio.
                if denominator > 0.0 {
                    let x = (a.x + b.x) / denominator;
                    let y = (a.y + b.y) / denominator;
                    let ratio = x.hypot(y);
                    if ratio.is_finite() && ratio <= self.options.miter_limit {
                        let tip = PathPoint::new(
                            center.x() + x * self.radius,
                            center.y() + y * self.radius,
                        )?;
                        return self.polygon(&[center, outer_a, tip, outer_b]);
                    }
                }
                self.polygon(&[center, outer_a, outer_b])
            }
        }
    }

    fn cap(
        &mut self,
        center: PathPoint,
        direction: Direction,
        start: bool,
    ) -> Result<(), StrokeError> {
        match self.options.cap {
            StrokeCap::Butt => Ok(()),
            StrokeCap::Square => {
                let extension =
                    direction.offset(center, if start { -self.radius } else { self.radius })?;
                self.rectangle(center, extension, direction)
            }
            StrokeCap::Round => self.arc(
                center,
                direction.normal(if start { 1.0 } else { -1.0 }),
                direction.normal(if start { -1.0 } else { 1.0 }),
                PI,
            ),
        }
    }

    fn stroke_run(&mut self, run: &Run) -> Result<(), StrokeError> {
        if run.points.len() < 2 {
            return Err(StrokeError::PrecisionLimit);
        }
        let count = run.points.len();
        let segments = count - 1 + usize::from(run.closed);
        for index in 0..segments {
            let a = run.points[index];
            let b = run.points[(index + 1) % count];
            let (direction, _) = Direction::between(a, b)?;
            self.rectangle(a, b, direction)?;
        }
        if run.closed {
            for index in 0..count {
                self.join(
                    run.points[(index + count - 1) % count],
                    run.points[index],
                    run.points[(index + 1) % count],
                )?;
            }
        } else {
            for index in 1..count - 1 {
                self.join(
                    run.points[index - 1],
                    run.points[index],
                    run.points[index + 1],
                )?;
            }
            let (start_direction, _) = Direction::between(run.points[0], run.points[1])?;
            let (end_direction, _) =
                Direction::between(run.points[count - 2], run.points[count - 1])?;
            self.cap(run.points[0], start_direction, true)?;
            self.cap(run.points[count - 1], end_direction, false)?;
        }
        Ok(())
    }
}
