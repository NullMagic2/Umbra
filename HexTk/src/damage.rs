//! Module: hex_toolkit.damage
//! Purpose: Coalesce bounded physical output damage without losing coverage.
//! Created: 2026-10-05
//! Architecture: Owns bounded clipped coverage for physical/scaled logical damage.
//! Renderers explicitly consume/acknowledge it; coverage alone performs no raster work.

use crate::geometry::{PixelDimensions, PixelRect};
use crate::scaling::{ScaleFactor, ScalingError};
use std::fmt;

/// Maximum separate dirty rectangles before explicit whole-output invalidation.
pub const MAX_DAMAGE_RECTANGLES: usize = 32;

/// Input damage cannot be merged across differently sized physical outputs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DamageError {
    DimensionsMismatch,
    /// Logical-to-physical outward edge conversion failed before state mutation.
    Scaling(ScalingError),
}

impl fmt::Display for DamageError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "output damage error: {self:?}")
    }
}

impl std::error::Error for DamageError {}

/// Clipped coverage of nonempty, separated physical rectangles; overlapping or touching
/// regions merge into bounding boxes, and exceeding capacity invalidates all output.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DamageRegion {
    dimensions: PixelDimensions,
    full: bool,
    rectangles: Vec<PixelRect>,
}

impl DamageRegion {
    pub const fn new(dimensions: PixelDimensions) -> Self {
        Self {
            dimensions,
            full: false,
            rectangles: Vec::new(),
        }
    }

    pub const fn dimensions(&self) -> PixelDimensions {
        self.dimensions
    }

    pub fn is_empty(&self) -> bool {
        !self.full && self.rectangles.is_empty()
    }

    pub const fn is_full(&self) -> bool {
        self.full
    }

    /// Number of separated stored rectangles, zero when empty and one when full.
    pub fn len(&self) -> usize {
        if self.full { 1 } else { self.rectangles.len() }
    }

    /// Iterate physical coverage in internal order; full invalidation yields exactly one
    /// viewport rectangle. Order is not paint order.
    pub fn rectangles(&self) -> impl Iterator<Item = PixelRect> + '_ {
        let full = self.full.then_some(self.dimensions.bounds());
        full.into_iter().chain(self.rectangles.iter().copied())
    }

    /// Sum the stored nonoverlapping coverage areas, including bounding-box overdraw.
    /// This is neither the exact original union area nor a GPU workload estimate.
    pub fn covered_pixels(&self) -> u64 {
        if self.full {
            self.dimensions.pixel_count()
        } else {
            self.rectangles()
                .map(|rectangle| u64::from(rectangle.width()) * u64::from(rectangle.height()))
                .sum()
        }
    }

    /// Clip and add physical damage. Empty/off-output input is ignored. Return
    /// whether stored coverage changed; a contained request is a deduplicated no-op.
    pub fn add(&mut self, rectangle: PixelRect) -> bool {
        if self.full {
            return false;
        }
        let Some(mut candidate) = rectangle.intersection(self.dimensions.bounds()) else {
            return false;
        };
        if self
            .rectangles()
            .any(|existing| contains(existing, candidate))
        {
            return false;
        }
        // Merging can make the grown box touch earlier rectangles, so rescan until stable.
        while let Some(index) = self
            .rectangles
            .iter()
            .position(|existing| touches(*existing, candidate))
        {
            candidate = bounding_box(self.rectangles.swap_remove(index), candidate);
        }
        if candidate == self.dimensions.bounds() || self.rectangles.len() == MAX_DAMAGE_RECTANGLES {
            self.mark_full();
        } else {
            self.rectangles.push(candidate);
        }
        true
    }

    /// Outward-map nonempty logical damage before clipping/coalescing. Conversion failure
    /// leaves pending coverage unchanged; outward snapping covers all touched pixels.
    pub fn add_logical(
        &mut self,
        rectangle: PixelRect,
        scale: ScaleFactor,
    ) -> Result<bool, DamageError> {
        let physical = scale.damage_rect(rectangle).map_err(DamageError::Scaling)?;
        Ok(self.add(physical))
    }

    /// Merge another pending region for the same physical viewport. A dimensions
    /// mismatch is rejected atomically; capped coverage explicitly becomes full.
    pub fn merge(&mut self, other: &Self) -> Result<bool, DamageError> {
        if self.dimensions != other.dimensions {
            return Err(DamageError::DimensionsMismatch);
        }
        let previous = self.clone();
        if other.full {
            self.mark_full();
        } else {
            for rectangle in other.rectangles() {
                self.add(rectangle);
            }
        }
        Ok(*self != previous)
    }

    pub fn mark_full(&mut self) -> bool {
        let changed = !self.full;
        self.full = true;
        self.rectangles.clear();
        changed
    }

    /// Clear caller-owned pending coverage after explicit consumption/discard.
    /// No GPU completion or compositor acknowledgment is implied by clearing.
    pub fn clear(&mut self) {
        self.full = false;
        self.rectangles.clear();
    }

    /// Move pending coverage out and leave an empty region for the same viewport.
    /// Callers must merge rejected frame damage back if it still needs repaint.
    pub fn take(&mut self) -> Self {
        let dimensions = self.dimensions;
        std::mem::replace(self, Self::new(dimensions))
    }

    /// Change viewport dimensions and invalidate the whole new output; matching dimensions
    /// leave damage unchanged. Scale changes need an explicit mark_full.
    pub fn resize(&mut self, dimensions: PixelDimensions) -> bool {
        if self.dimensions == dimensions {
            return false;
        }
        self.dimensions = dimensions;
        self.mark_full();
        true
    }
}

fn contains(outer: PixelRect, inner: PixelRect) -> bool {
    outer.x() <= inner.x()
        && outer.y() <= inner.y()
        && outer.right() >= inner.right()
        && outer.bottom() >= inner.bottom()
}

fn touches(left: PixelRect, right: PixelRect) -> bool {
    left.x() <= right.right()
        && right.x() <= left.right()
        && left.y() <= right.bottom()
        && right.y() <= left.bottom()
}

fn bounding_box(left: PixelRect, right: PixelRect) -> PixelRect {
    let x = left.x().min(right.x());
    let y = left.y().min(right.y());
    // Clipped viewport bounds guarantee representable endpoints and u32 extents.
    PixelRect::new(
        x,
        y,
        (left.right().max(right.right()) - x) as u32,
        (left.bottom().max(right.bottom()) - y) as u32,
    )
    .expect("bounded viewport damage box")
}
