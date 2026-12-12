//! Module: hex_toolkit.grid_layout
//! Purpose: Measure and allocate bounded integer grid tracks from owned requests.
//! Created: 2026-10-05
//! Architecture: Immutable attachment/measurement captures produce signed tracks and logical
//! rectangles. Contextual measurement and presentation are separate; no widget callbacks run.
//! Behavioral provenance: GTK 3.24.52 gtk/gtkgrid.c and gtk/gtksizerequest.c,
//! Matthias Clasen/GTK Team and the attributed natural-allocation authors,
//! LGPL-2.0-or-later. Independently translated static track algorithms; no C code.
//! Context-dependent/native widget measurement, CSS gadgets and native presentation
//! are outside this implementation.

use crate::geometry::PixelRect;
use crate::grid::{
    GridAttachment, GridAxis, GridBaselinePosition, GridChildId, GridSnapshot, MAX_GRID_SPACING,
};
use crate::layout::{MAX_PIXEL_COUNT, RequestedSize, distribute_natural_allocation};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// GTK allocates at least one logical pixel to a visible child on either axis.
pub const MIN_GRID_CHILD_ALLOCATION: u32 = 1;
const GTK_GRID_NO_BASELINE: i64 = -1;

/// Direction of logical horizontal placement; child order is never reversed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum GridLayoutDirection {
    #[default]
    LeftToRight,
    RightToLeft,
}

/// Paired minimum/natural child baselines, relative to the corresponding height.
/// Both values must fit their height requests; validation occurs during capture.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GridChildBaselines {
    /// Baseline for the child's minimum-height request.
    pub minimum: u32,
    pub natural: u32,
}

/// Caller-provided measurements and expansion flags for one attachment: exactly one request per
/// attached child, hidden ones included, already width-for-height adjusted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GridChildRequest {
    pub id: GridChildId,
    /// Validated minimum/natural logical width.
    pub width: RequestedSize,
    /// Validated minimum/natural logical height.
    pub height: RequestedSize,
    /// Caller-computed horizontal expansion, without querying a native widget.
    pub horizontal_expand: bool,
    pub vertical_expand: bool,
    /// Optional paired vertical baselines; spanning rows ignore these as GTK does.
    pub baselines: Option<GridChildBaselines>,
}

/// Validation failures; no partial placements are returned.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GridLayoutError {
    /// The structural snapshot repeats an identity or the requests repeat one.
    DuplicateChild,
    UnknownChild,
    /// An attached child has no request, including a hidden child.
    MissingChildRequest,
    /// A spacing field exceeds the supported GTK3 grid property range.
    InvalidSpacing,
    /// A child baseline exceeds its height request, or a parent baseline exceeds
    /// the signed logical-pixel range. A parent baseline may exceed parent height.
    InvalidBaseline,
    /// A signed coordinate or signed-range logical size cannot be represented.
    ArithmeticOverflow,
}

impl fmt::Display for GridLayoutError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "grid layout error: {self:?}")
    }
}

impl std::error::Error for GridLayoutError {}

/// Frozen aggregate requests and optional baselines of the configured baseline row.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GridMeasurement {
    /// Aggregate logical width, including GTK's empty homogeneous track requests.
    pub width: GridRequestedSize,
    pub height: GridRequestedSize,
    /// Minimum-height baseline from the configured row, if that row has one.
    pub minimum_baseline: Option<u32>,
    /// Natural-height baseline from the configured row, if that row has one.
    pub natural_baseline: Option<u32>,
}

/// Source-derived grid request that may have natural below minimum, unlike a validated
/// RequestedSize; preserves GTK's intermediate passes. Only the layout engine builds these.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GridRequestedSize {
    minimum: u32,
    natural: u32,
}

impl GridRequestedSize {
    /// Raw minimum logical size produced by the grid algorithm.
    pub const fn minimum(self) -> u32 {
        self.minimum
    }

    /// Raw natural logical size; it can be smaller than minimum.
    pub const fn natural(self) -> u32 {
        self.natural
    }
}

/// Read-only static track request, useful for an independently inspected layout.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GridTrackRequest {
    /// Signed logical row or column index.
    pub index: i32,
    /// Raw minimum/natural logical sizes, without normalizing natural below minimum.
    pub size: GridRequestedSize,
    pub empty: bool,
    /// This track receives surplus allocation after natural sizes are reached.
    pub expand: bool,
    /// Minimum above/below-baseline parts after row-policy adjustment.
    pub minimum_baseline_parts: Option<(u32, u32)>,
    /// Natural above/below-baseline parts after row-policy adjustment.
    pub natural_baseline_parts: Option<(u32, u32)>,
}

/// Owned allocation of one track, relative to the parent rectangle's origin.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GridTrackAllocation {
    /// Signed logical row or column index.
    pub index: i32,
    /// Signed track offset before horizontal RTL mirroring of child rectangles.
    pub offset: i64,
    /// Raw allocated logical extent; it can be negative for undersized homogeneous
    /// tracks. Visible child rectangles apply GTK's one-pixel floor separately.
    pub size: i64,
    /// Whether the allocation's GTK expansion pass considered this track empty.
    pub empty: bool,
    /// Raw row-local baseline; it can be negative or exceed an undersized row.
    /// None denotes GTK's minus-one sentinel or the absence of baseline data.
    pub baseline: Option<i64>,
}

/// Owned allocation keyed by the stable attachment identity.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GridChildAllocation {
    pub id: GridChildId,
    /// Logical child rectangle, including the parent's origin. Undersized parents
    /// can yield rectangles outside their bounds; no implicit clipping is applied.
    pub rect: PixelRect,
    /// Raw child-local baseline for single-row attachments, possibly outside its height; spanning
    /// rows and GTK's minus-one sentinel get None. No later alignment adjustment.
    pub baseline: Option<i64>,
}

/// Complete owned placement result, with children in captured newest-first order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GridAllocation {
    pub bounds: PixelRect,
    /// Supplied parent-local baseline; ignored if its configured row has no baseline.
    pub baseline: Option<u32>,
    /// Captured visible, live children only; overlap is permitted by GtkGrid.
    pub children: Vec<GridChildAllocation>,
    /// Columns in increasing signed cell-index order.
    pub columns: Vec<GridTrackAllocation>,
    /// Rows in increasing signed cell-index order.
    pub rows: Vec<GridTrackAllocation>,
}

#[derive(Clone)]
struct Child {
    request: GridChildRequest,
    attachment: GridAttachment,
    visible: bool,
    live: bool,
}

impl Child {
    fn span(&self, axis: GridAxis) -> (i32, u32) {
        match axis {
            GridAxis::Columns => (self.attachment.left(), self.attachment.width()),
            GridAxis::Rows => (self.attachment.top(), self.attachment.height()),
        }
    }

    fn size(&self, axis: GridAxis) -> RequestedSize {
        match axis {
            GridAxis::Columns => self.request.width,
            GridAxis::Rows => self.request.height,
        }
    }

    fn expands(&self, axis: GridAxis) -> bool {
        match axis {
            GridAxis::Columns => self.request.horizontal_expand,
            GridAxis::Rows => self.request.vertical_expand,
        }
    }

    fn participates(&self) -> bool {
        self.live && self.visible
    }
}

#[derive(Clone, Copy, Default)]
struct RawTrackRequest {
    minimum: u32,
    natural: u32,
}

impl RawTrackRequest {
    fn snapshot(self) -> GridRequestedSize {
        GridRequestedSize {
            minimum: self.minimum,
            natural: self.natural,
        }
    }
}

#[derive(Clone, Default)]
struct Track {
    request: RawTrackRequest,
    minimum_parts: Option<(u32, u32)>,
    natural_parts: Option<(u32, u32)>,
    expand: bool,
    empty: bool,
    need_expand: bool,
}

#[derive(Clone)]
struct AxisTracks {
    start: i32,
    axis: GridAxis,
    spacing: u32,
    homogeneous: bool,
    tracks: Vec<Track>,
    requisition_expand: Vec<bool>,
}

/// Immutable static GtkGrid track policy with caller-owned measurements; capture reads visibility
/// once and keeps no widget handles. Rectangles can escape undersized parents; caller clips.
#[derive(Clone)]
pub struct GridLayout {
    baseline_row: i32,
    children: Vec<Child>,
    columns: AxisTracks,
    rows: AxisTracks,
    row_baselines: BTreeMap<i32, GridBaselinePosition>,
    measurement: GridMeasurement,
}

impl GridLayout {
    /// Captures, validates and measures both axes without mutating Grid or widgets; requests must
    /// match attachments. Destroyed children keep their index but add no space or expansion.
    pub fn new(
        snapshot: &GridSnapshot,
        requests: &[GridChildRequest],
    ) -> Result<Self, GridLayoutError> {
        if snapshot.row_spacing > MAX_GRID_SPACING || snapshot.column_spacing > MAX_GRID_SPACING {
            return Err(GridLayoutError::InvalidSpacing);
        }
        let mut request_map = BTreeMap::new();
        for request in requests {
            if request_map.insert(request.id, *request).is_some() {
                return Err(GridLayoutError::DuplicateChild);
            }
            if let Some(baseline) = request.baselines {
                if baseline.minimum > request.height.minimum()
                    || baseline.natural > request.height.natural()
                {
                    return Err(GridLayoutError::InvalidBaseline);
                }
            }
        }
        let mut seen = BTreeSet::new();
        let mut children = Vec::with_capacity(snapshot.children.len());
        for child in &snapshot.children {
            if !seen.insert(child.id) {
                return Err(GridLayoutError::DuplicateChild);
            }
            let request = request_map
                .remove(&child.id)
                .ok_or(GridLayoutError::MissingChildRequest)?;
            children.push(Child {
                request,
                attachment: child.attachment,
                visible: child.widget.is_visible(),
                live: !child.widget.is_destroyed(),
            });
        }
        if !request_map.is_empty() {
            return Err(GridLayoutError::UnknownChild);
        }
        let columns = AxisTracks::measure(
            GridAxis::Columns,
            snapshot.column_spacing,
            snapshot.column_homogeneous,
            &children,
            &snapshot.row_baselines,
        )?;
        let rows = AxisTracks::measure(
            GridAxis::Rows,
            snapshot.row_spacing,
            snapshot.row_homogeneous,
            &children,
            &snapshot.row_baselines,
        )?;
        let (width, _, _) = columns.sum(snapshot.baseline_row)?;
        let (height, minimum_baseline, natural_baseline) = rows.sum(snapshot.baseline_row)?;
        Ok(Self {
            baseline_row: snapshot.baseline_row,
            children,
            columns,
            rows,
            row_baselines: snapshot.row_baselines.clone(),
            measurement: GridMeasurement {
                width,
                height,
                minimum_baseline,
                natural_baseline,
            },
        })
    }

    /// Return the frozen aggregate minimum/natural requests and baseline pair.
    pub const fn measurement(&self) -> GridMeasurement {
        self.measurement
    }

    /// Return owned raw track requests in increasing signed-index order. Natural
    /// below minimum is preserved and does not prevent snapshot inspection.
    pub fn track_requests(&self, axis: GridAxis) -> Vec<GridTrackRequest> {
        let tracks = match axis {
            GridAxis::Columns => &self.columns,
            GridAxis::Rows => &self.rows,
        };
        tracks
            .tracks
            .iter()
            .enumerate()
            .map(|(offset, track)| GridTrackRequest {
                index: tracks.index(offset),
                size: track.request.snapshot(),
                empty: track.empty,
                expand: track.expand,
                minimum_baseline_parts: track.minimum_parts,
                natural_baseline_parts: track.natural_parts,
            })
            .collect()
    }

    /// Allocates tracks, then returns all child rectangles atomically: nonhomogeneous tracks grow
    /// to natural then share surplus among expanders; homogeneous ones divide space. No clipping.
    pub fn allocate(
        &self,
        bounds: PixelRect,
        direction: GridLayoutDirection,
    ) -> Result<GridAllocation, GridLayoutError> {
        self.allocate_with_baseline(bounds, direction, None)
    }

    /// Allocates with an optional parent-local baseline: GTK splits the height around the baseline
    /// row, allocates each part and shifts preceding rows. Baseline must fit the pixel range.
    pub fn allocate_with_baseline(
        &self,
        bounds: PixelRect,
        direction: GridLayoutDirection,
        baseline: Option<u32>,
    ) -> Result<GridAllocation, GridLayoutError> {
        if bounds.width() > MAX_PIXEL_COUNT || bounds.height() > MAX_PIXEL_COUNT {
            return Err(GridLayoutError::ArithmeticOverflow);
        }
        if baseline.is_some_and(|value| value > MAX_PIXEL_COUNT) {
            return Err(GridLayoutError::InvalidBaseline);
        }
        let columns =
            self.columns
                .allocate(bounds.width(), &self.row_baselines, &self.children, None)?;
        let rows = self.rows.allocate(
            bounds.height(),
            &self.row_baselines,
            &self.children,
            baseline.map(|value| (self.baseline_row, value)),
        )?;
        let mut children = Vec::with_capacity(self.children.len());
        for child in self.children.iter().filter(|child| child.participates()) {
            let (mut x, width, _) = self.columns.child_allocation(child, &columns)?;
            let (y, height, baseline) = self.rows.child_allocation(child, &rows)?;
            let width = nonnegative_size(width.max(i64::from(MIN_GRID_CHILD_ALLOCATION)))?;
            let height = nonnegative_size(height.max(i64::from(MIN_GRID_CHILD_ALLOCATION)))?;
            if direction == GridLayoutDirection::RightToLeft {
                x = i64::from(bounds.width()) - x - i64::from(width);
            }
            let origin_x = bounds
                .x()
                .checked_add(x)
                .ok_or(GridLayoutError::ArithmeticOverflow)?;
            let origin_y = bounds
                .y()
                .checked_add(y)
                .ok_or(GridLayoutError::ArithmeticOverflow)?;
            let rect = PixelRect::new(origin_x, origin_y, width, height)
                .map_err(|_| GridLayoutError::ArithmeticOverflow)?;
            children.push(GridChildAllocation {
                id: child.request.id,
                rect,
                baseline,
            });
        }
        Ok(GridAllocation {
            bounds,
            baseline,
            children,
            columns,
            rows,
        })
    }
}

impl AxisTracks {
    fn measure(
        axis: GridAxis,
        spacing: u32,
        homogeneous: bool,
        children: &[Child],
        policies: &BTreeMap<i32, GridBaselinePosition>,
    ) -> Result<Self, GridLayoutError> {
        let mut start = i32::MAX;
        let mut end = i32::MIN;
        for child in children {
            let (position, span) = child.span(axis);
            start = start.min(position);
            let child_end = i64::from(position) + i64::from(span);
            end =
                end.max(i32::try_from(child_end).map_err(|_| GridLayoutError::ArithmeticOverflow)?);
        }
        let count = if children.is_empty() {
            0
        } else {
            (i64::from(end) - i64::from(start)) as usize
        };
        if count == 0 {
            start = 0;
        }
        let mut result = Self {
            start,
            axis,
            spacing,
            homogeneous,
            tracks: vec![
                Track {
                    empty: true,
                    ..Track::default()
                };
                count
            ],
            requisition_expand: Vec::new(),
        };
        // Requisition preference uses visible nonspanning expansion: gtk_widget_compute_expand
        // is FALSE for hidden widgets.
        for child in children.iter().filter(|child| child.participates()) {
            let (position, span) = child.span(axis);
            if span == 1 && child.expands(axis) {
                let offset = result.offset(position);
                result.tracks[offset].expand = true;
            }
        }
        for child in children.iter().filter(|child| child.participates()) {
            let (position, span) = child.span(axis);
            if span != 1 {
                continue;
            }
            let offset = result.offset(position);
            let track = &mut result.tracks[offset];
            let size = child.size(axis);
            let baselines = if axis == GridAxis::Rows {
                child.request.baselines
            } else {
                None
            };
            if let Some(baseline) = baselines {
                extend_parts(
                    &mut track.minimum_parts,
                    baseline.minimum,
                    size.minimum() - baseline.minimum,
                );
                extend_parts(
                    &mut track.natural_parts,
                    baseline.natural,
                    size.natural() - baseline.natural,
                );
            } else {
                track.request.minimum = track.request.minimum.max(size.minimum());
                track.request.natural = track.request.natural.max(size.natural());
            }
        }
        for offset in 0..result.tracks.len() {
            let policy = policies
                .get(&result.index(offset))
                .copied()
                .unwrap_or_default();
            let track = &mut result.tracks[offset];
            if let (Some(minimum), Some(natural)) = (track.minimum_parts, track.natural_parts) {
                track.request.minimum = track
                    .request
                    .minimum
                    .max(checked_add(minimum.0, minimum.1)?);
                track.request.natural = track
                    .request
                    .natural
                    .max(checked_add(natural.0, natural.1)?);
                track.minimum_parts = Some(adjust_parts(minimum, track.request.minimum, policy)?);
                track.natural_parts = Some(adjust_parts(natural, track.request.natural, policy)?);
            }
        }
        result.homogenize();
        for child in children.iter().filter(|child| child.participates()) {
            let (position, span) = child.span(axis);
            if span == 1 {
                continue;
            }
            let first = result.offset(position);
            let last = first + span as usize;
            let spacing_size = checked_mul(span - 1, spacing)?;
            let size = child.size(axis);
            result.grow_span(first, last, spacing_size, size.minimum(), false)?;
            result.grow_span(first, last, spacing_size, size.natural(), true)?;
        }
        result.homogenize();
        result.requisition_expand = result.tracks.iter().map(|track| track.expand).collect();
        result.compute_expand(children);
        Ok(result)
    }

    fn offset(&self, index: i32) -> usize {
        (i64::from(index) - i64::from(self.start)) as usize
    }

    fn index(&self, offset: usize) -> i32 {
        // Capture validated the excluded end and bounded all track offsets.
        (i64::from(self.start) + offset as i64) as i32
    }

    fn homogenize(&mut self) {
        if !self.homogeneous {
            return;
        }
        let minimum = self
            .tracks
            .iter()
            .map(|track| track.request.minimum)
            .max()
            .unwrap_or(0);
        let natural = self
            .tracks
            .iter()
            .map(|track| track.request.natural)
            .max()
            .unwrap_or(0);
        for track in &mut self.tracks {
            track.request.minimum = minimum;
            track.request.natural = natural;
        }
        // GTK deliberately leaves above/below-baseline requests unchanged here.
    }

    fn grow_span(
        &mut self,
        first: usize,
        last: usize,
        spacing: u32,
        requested: u32,
        natural: bool,
    ) -> Result<(), GridLayoutError> {
        let tracks = &mut self.tracks[first..last];
        let mut total = spacing;
        let mut expanders = 0u32;
        for track in tracks.iter() {
            total = checked_add(
                total,
                if natural {
                    track.request.natural
                } else {
                    track.request.minimum
                },
            )?;
            if track.expand {
                expanders += 1;
            }
        }
        if total >= requested {
            return Ok(());
        }
        if self.homogeneous {
            let count = tracks.len() as u32;
            let needed = (requested - spacing).div_ceil(count);
            for track in tracks {
                let target = if natural {
                    &mut track.request.natural
                } else {
                    &mut track.request.minimum
                };
                *target = (*target).max(needed);
            }
        } else {
            let force_expand = expanders == 0;
            if force_expand {
                expanders = tracks.len() as u32;
            }
            let mut extra = requested - total;
            for track in tracks {
                if force_expand || track.expand {
                    // GTK's spanning requisition gives division remainders to later tracks.
                    let share = extra / expanders;
                    let target = if natural {
                        &mut track.request.natural
                    } else {
                        &mut track.request.minimum
                    };
                    *target = checked_add(*target, share)?;
                    extra -= share;
                    expanders -= 1;
                }
            }
        }
        Ok(())
    }

    fn compute_expand(&mut self, children: &[Child]) {
        self.compute_expand_region(children, 0, self.tracks.len());
    }

    fn compute_expand_region(
        &mut self,
        children: &[Child],
        first: usize,
        last: usize,
    ) -> (usize, u32) {
        for track in &mut self.tracks[first..last] {
            track.empty = true;
            track.expand = false;
            track.need_expand = false;
        }
        for child in children.iter().filter(|child| child.participates()) {
            let (position, span) = child.span(self.axis);
            if span != 1 {
                continue;
            }
            let offset = self.offset(position);
            if offset < first || offset >= last {
                continue;
            }
            let track = &mut self.tracks[offset];
            track.empty = false;
            track.expand |= child.expands(self.axis);
        }
        for child in children.iter().filter(|child| child.participates()) {
            let (position, span) = child.span(self.axis);
            if span == 1 {
                continue;
            }
            let child_first = self.offset(position);
            let child_last = child_first + span as usize;
            let has_expand = self.tracks[child_first..child_last]
                .iter()
                .any(|track| track.expand);
            for offset in child_first..child_last {
                // Retain GTK 3.24.52's position-plus-one lower-bound predicate,
                // including its effects on tracks preceding a split partition.
                if offset >= last || child_first + 1 < first {
                    continue;
                }
                self.tracks[offset].empty = false;
                if !has_expand && child.expands(self.axis) {
                    self.tracks[offset].need_expand = true;
                }
            }
        }
        let mut nonempty = 0;
        let mut expand = 0;
        for track in &mut self.tracks[first..last] {
            track.expand |= track.need_expand;
            if !track.empty {
                nonempty += 1;
            }
            if track.expand {
                expand += 1;
            }
        }
        (nonempty, expand)
    }

    fn sum(
        &self,
        baseline_row: i32,
    ) -> Result<(GridRequestedSize, Option<u32>, Option<u32>), GridLayoutError> {
        let mut minimum = 0i64;
        let mut natural = 0i64;
        let mut minimum_baseline = None;
        let mut natural_baseline = None;
        let mut nonempty = 0usize;
        for (offset, track) in self.tracks.iter().enumerate() {
            if self.axis == GridAxis::Rows && self.index(offset) == baseline_row {
                if let (Some(minimum_parts), Some(natural_parts)) =
                    (track.minimum_parts, track.natural_parts)
                {
                    minimum_baseline =
                        Some(nonnegative_size(minimum + i64::from(minimum_parts.0))?);
                    natural_baseline =
                        Some(nonnegative_size(natural + i64::from(natural_parts.0))?);
                }
            }
            minimum += i64::from(track.request.minimum);
            natural += i64::from(track.request.natural);
            if !track.empty {
                nonempty += 1;
                minimum += i64::from(self.spacing);
                natural += i64::from(self.spacing);
            }
        }
        // Accumulate in i64 to retain GTK's final-spacing subtraction without
        // rejecting an otherwise representable sum at its intermediate total.
        if nonempty > 0 {
            minimum -= i64::from(self.spacing);
            natural -= i64::from(self.spacing);
        }
        let request = GridRequestedSize {
            minimum: nonnegative_size(minimum)?,
            natural: nonnegative_size(natural)?,
        };
        Ok((request, minimum_baseline, natural_baseline))
    }

    fn allocate(
        &self,
        total: u32,
        policies: &BTreeMap<i32, GridBaselinePosition>,
        children: &[Child],
        parent_baseline: Option<(i32, u32)>,
    ) -> Result<Vec<GridTrackAllocation>, GridLayoutError> {
        let mut working = self.clone();
        for (track, expand) in working.tracks.iter_mut().zip(&self.requisition_expand) {
            track.expand = *expand;
            track.empty = true;
            track.need_expand = false;
        }
        let aligned = parent_baseline.and_then(|(row, baseline)| {
            let offset = i64::from(row) - i64::from(self.start);
            if self.axis != GridAxis::Rows || offset < 0 || offset >= self.tracks.len() as i64 {
                return None;
            }
            self.tracks[offset as usize]
                .minimum_parts
                .map(|parts| (offset as usize, baseline, parts.0))
        });
        let (
            split,
            first_count,
            first_expand,
            second_count,
            second_expand,
            first_size,
            second_size,
        ) = if let Some((split, baseline, above)) = aligned {
            let split_position = i64::from(baseline) - i64::from(above);
            let length = working.tracks.len();
            let (first_count, first_expand) = working.compute_expand_region(children, 0, split);
            let (second_count, second_expand) =
                working.compute_expand_region(children, split, length);
            let (first_size, second_size) = if second_count > 0 {
                (
                    split_position - first_count as i64 * i64::from(self.spacing),
                    i64::from(total)
                        - split_position
                        - (second_count - 1) as i64 * i64::from(self.spacing),
                )
            } else {
                (partition_size(total, first_count, self.spacing), 0)
            };
            (
                split,
                first_count,
                first_expand,
                second_count,
                second_expand,
                first_size,
                second_size,
            )
        } else {
            let length = working.tracks.len();
            let (count, expand) = working.compute_expand_region(children, 0, length);
            (
                length,
                count,
                expand,
                0,
                0,
                partition_size(total, count, self.spacing),
                0,
            )
        };
        let mut sizes = vec![0i64; self.tracks.len()];
        if working.homogeneous {
            let mut share = 0;
            let mut remainder = 0;
            if first_count > 0 {
                let available = signed_pixel(first_size)?;
                share = available / first_count as i64;
                remainder = available % first_count as i64;
            }
            if second_count > 0 {
                let available = signed_pixel(second_size)?;
                let second_share = available / second_count as i64;
                if second_share < share || first_count == 0 {
                    share = second_share;
                    remainder = available % second_count as i64;
                }
            }
            for (offset, track) in working.tracks.iter().enumerate() {
                if track.empty {
                    continue;
                }
                sizes[offset] = share;
                if remainder > 0 {
                    sizes[offset] += 1;
                    remainder -= 1;
                }
            }
        } else {
            working.allocate_partition(
                0,
                split,
                first_count,
                first_expand,
                first_size,
                &mut sizes,
            )?;
            working.allocate_partition(
                split,
                working.tracks.len(),
                second_count,
                second_expand,
                second_size,
                &mut sizes,
            )?;
        }
        let mut offsets = vec![0i64; self.tracks.len()];
        let mut baselines = vec![None; self.tracks.len()];
        let mut position = 0i64;
        for (offset, track) in working.tracks.iter().enumerate() {
            if track.empty {
                continue;
            }
            let baseline = if let Some(parts) = track.minimum_parts {
                let policy = policies
                    .get(&working.index(offset))
                    .copied()
                    .unwrap_or_default();
                let used = i64::from(parts.0) + i64::from(parts.1);
                let spare = signed_pixel(sizes[offset] - used)?;
                Some(match policy {
                    GridBaselinePosition::Top => i64::from(parts.0),
                    GridBaselinePosition::Center => i64::from(parts.0) + spare / 2,
                    GridBaselinePosition::Bottom => sizes[offset] - i64::from(parts.1),
                })
            } else {
                None
            };
            baselines[offset] = baseline;
            if let Some((split, baseline, above)) = aligned {
                if offset == split {
                    let new_position = i64::from(baseline) - i64::from(above);
                    let shift = new_position - position;
                    for previous in 0..offset {
                        if !working.tracks[previous].empty {
                            offsets[previous] += shift;
                        }
                    }
                    position = new_position;
                    baselines[offset] = Some(i64::from(above));
                }
            }
            offsets[offset] = position;
            // Bounded tracks and signed pixel sizes keep this i64 accumulation finite.
            position += sizes[offset] + i64::from(self.spacing);
        }
        let mut result = Vec::with_capacity(self.tracks.len());
        for (offset, track) in working.tracks.iter().enumerate() {
            let origin = signed_pixel(offsets[offset])?;
            let size = signed_pixel(sizes[offset])?;
            let baseline = baselines[offset]
                .map(signed_pixel)
                .transpose()?
                .filter(|value| *value != GTK_GRID_NO_BASELINE);
            result.push(GridTrackAllocation {
                index: self.index(offset),
                offset: origin,
                size,
                empty: track.empty,
                baseline,
            });
        }
        Ok(result)
    }

    fn allocate_partition(
        &self,
        first: usize,
        last: usize,
        count: usize,
        expanders: u32,
        available: i64,
        sizes: &mut [i64],
    ) -> Result<(), GridLayoutError> {
        if count == 0 {
            return Ok(());
        }
        let available = signed_pixel(available)?;
        let mut requests = Vec::with_capacity(count);
        let mut minimum = 0;
        for track in self.tracks[first..last].iter().filter(|track| !track.empty) {
            minimum = checked_add(minimum, track.request.minimum)?;
            requests.push(track.request);
        }
        let extra = signed_pixel(available - i64::from(minimum))?.max(0);
        let surplus = distribute_raw_natural(extra, &mut requests)?;
        let share = if expanders == 0 {
            0
        } else {
            surplus / i64::from(expanders)
        };
        let mut remainder = if expanders == 0 {
            0
        } else {
            surplus % i64::from(expanders)
        };
        let mut current = 0;
        for offset in first..last {
            let track = &self.tracks[offset];
            if track.empty {
                continue;
            }
            let request = requests
                .get(current)
                .ok_or(GridLayoutError::ArithmeticOverflow)?;
            sizes[offset] = i64::from(request.minimum);
            current += 1;
            if track.expand {
                sizes[offset] = signed_pixel(sizes[offset] + share)?;
                if remainder > 0 {
                    sizes[offset] = signed_pixel(sizes[offset] + 1)?;
                    remainder -= 1;
                }
            }
        }
        Ok(())
    }

    fn child_allocation(
        &self,
        child: &Child,
        allocations: &[GridTrackAllocation],
    ) -> Result<(i64, i64, Option<i64>), GridLayoutError> {
        let (position, span) = child.span(self.axis);
        let first = self.offset(position);
        let last = first + span as usize;
        let mut size = i64::from(checked_mul(span - 1, self.spacing)?);
        for track in &allocations[first..last] {
            size = signed_pixel(size + track.size)?;
        }
        let baseline = if self.axis == GridAxis::Rows && span == 1 {
            allocations[first].baseline
        } else {
            None
        };
        Ok((allocations[first].offset, size, baseline))
    }
}

fn extend_parts(parts: &mut Option<(u32, u32)>, above: u32, below: u32) {
    *parts = Some(match *parts {
        Some(previous) => (previous.0.max(above), previous.1.max(below)),
        None => (above, below),
    });
}

fn adjust_parts(
    parts: (u32, u32),
    size: u32,
    policy: GridBaselinePosition,
) -> Result<(u32, u32), GridLayoutError> {
    let spare = size - checked_add(parts.0, parts.1)?;
    Ok(match policy {
        GridBaselinePosition::Top => (parts.0, checked_add(parts.1, spare)?),
        // GTK rounds both halves down; an odd spare pixel remains unassigned here.
        GridBaselinePosition::Center => (
            checked_add(parts.0, spare / 2)?,
            checked_add(parts.1, spare / 2)?,
        ),
        GridBaselinePosition::Bottom => (checked_add(parts.0, spare)?, parts.1),
    })
}

fn partition_size(total: u32, count: usize, spacing: u32) -> i64 {
    if count == 0 {
        return i64::from(total);
    }
    i64::from(total) - (count - 1) as i64 * i64::from(spacing)
}

fn distribute_raw_natural(
    mut extra: i64,
    requests: &mut [RawTrackRequest],
) -> Result<i64, GridLayoutError> {
    if requests
        .iter()
        .all(|request| request.natural >= request.minimum)
    {
        let mut validated = requests
            .iter()
            .map(|request| {
                RequestedSize::new(request.minimum, request.natural)
                    .map_err(|_| GridLayoutError::ArithmeticOverflow)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let remainder = distribute_natural_allocation(nonnegative_size(extra)?, &mut validated)
            .map_err(|_| GridLayoutError::ArithmeticOverflow)?;
        for (request, allocated) in requests.iter_mut().zip(validated) {
            request.minimum = allocated.minimum();
        }
        return Ok(i64::from(remainder));
    }
    let mut order: Vec<_> = (0..requests.len()).collect();
    // GTK sorts with negative gaps treated as zero, but distributes the actual
    // signed gap. A negative gap can shrink a track and increase remaining extra.
    order.sort_by_key(|&index| {
        let request = requests[index];
        (
            (i64::from(request.natural) - i64::from(request.minimum)).max(0),
            index,
        )
    });
    for (position, &index) in order.iter().enumerate() {
        if extra == 0 {
            break;
        }
        let remaining = (requests.len() - position) as i64;
        let share = (extra + remaining - 1) / remaining;
        let request = &mut requests[index];
        let gap = i64::from(request.natural) - i64::from(request.minimum);
        let amount = share.min(gap);
        request.minimum = nonnegative_size(i64::from(request.minimum) + amount)?;
        extra = signed_pixel(extra - amount)?;
    }
    Ok(extra)
}

fn signed_pixel(value: i64) -> Result<i64, GridLayoutError> {
    if value < i64::from(i32::MIN) || value > i64::from(i32::MAX) {
        return Err(GridLayoutError::ArithmeticOverflow);
    }
    Ok(value)
}

fn nonnegative_size(value: i64) -> Result<u32, GridLayoutError> {
    if value < 0 {
        return Err(GridLayoutError::ArithmeticOverflow);
    }
    if value > i64::from(MAX_PIXEL_COUNT) {
        return Err(GridLayoutError::ArithmeticOverflow);
    }
    Ok(value as u32)
}

fn checked_add(left: u32, right: u32) -> Result<u32, GridLayoutError> {
    let value = left
        .checked_add(right)
        .ok_or(GridLayoutError::ArithmeticOverflow)?;
    if value > MAX_PIXEL_COUNT {
        return Err(GridLayoutError::ArithmeticOverflow);
    }
    Ok(value)
}

fn checked_mul(left: u32, right: u32) -> Result<u32, GridLayoutError> {
    let value = left
        .checked_mul(right)
        .ok_or(GridLayoutError::ArithmeticOverflow)?;
    if value > MAX_PIXEL_COUNT {
        return Err(GridLayoutError::ArithmeticOverflow);
    }
    Ok(value)
}
