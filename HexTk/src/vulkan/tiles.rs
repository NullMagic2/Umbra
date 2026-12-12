//! Module: hex_toolkit.vulkan.compute.tiles
//! Purpose: Build ordered tile-to-rectangle indices without per-pixel work.
//! Created: 2026-10-05
//! Architecture: Packs ordered tile headers/indices into reusable scratch. Dense or
//! over-limit scenes select flat traversal.

#![deny(unsafe_code)]

use super::{
    MAX_PAINT_BIN_BYTES, MAX_PAINT_TILE_REFERENCES, MAX_VULKAN_PAINT_JOBS, PAINT_TILE_SIDE,
    VulkanPaintJob,
};
use crate::geometry::{PixelDimensions, PixelRect};
use crate::surface::{MAX_SURFACE_PIXELS, SurfaceError};

const HEADER_WORDS: usize = 2;
const DENSE_DENOMINATOR: usize = 2;
const WORD_BYTES: usize = std::mem::size_of::<u32>();
/// Shared private GPU job-packing width used by compute upload and tile offsets.
pub(super) const JOB_WORD_COUNT: usize = 10;
const JOB_PREFIX_WORDS: usize = MAX_VULKAN_PAINT_JOBS * JOB_WORD_COUNT;

pub(super) struct TileBins {
    pub(super) columns: u32,
}

/// Scratch keeps its capacity across frames; lengths are cleared before each build.
#[derive(Default)]
pub(super) struct TileScratch {
    counts: Vec<u32>,
    cursors: Vec<u32>,
    words: Vec<u32>,
}

impl TileScratch {
    pub(super) fn words(&self) -> &[u32] {
        &self.words
    }

    /// No bins means flat traversal, including empty, dense and capacity-limited
    /// scenes. Input rectangles must be nonempty and completely clipped.
    pub(super) fn prepare(
        &mut self,
        dimensions: PixelDimensions,
        jobs: &[VulkanPaintJob],
        storage_limit: u64,
    ) -> Result<Option<TileBins>, SurfaceError> {
        self.words.clear();
        if dimensions.pixel_count() > MAX_SURFACE_PIXELS {
            return Err(SurfaceError::PixelLimitExceeded);
        }
        if jobs.len() > MAX_VULKAN_PAINT_JOBS
            || jobs.iter().any(|job| {
                job.rectangle.is_empty()
                    || job.rectangle.intersection(dimensions.bounds()) != Some(job.rectangle)
            })
        {
            return Err(SurfaceError::OutOfBounds);
        }
        if jobs.is_empty() {
            return Ok(None);
        }
        let columns = dimensions.width().div_ceil(PAINT_TILE_SIDE);
        let rows = dimensions.height().div_ceil(PAINT_TILE_SIDE);
        let tile_count = (columns * rows) as usize;
        let header_words = tile_count * HEADER_WORDS;
        let byte_limit = storage_limit.min(MAX_PAINT_BIN_BYTES as u64);
        if ((JOB_PREFIX_WORDS + header_words) * WORD_BYTES) as u64 > byte_limit {
            return Ok(None);
        }

        // Count tile coverage first, so dense/capped cases allocate no reference list.
        let mut references = 0usize;
        for job in jobs {
            let (left, top, right, bottom) = tile_bounds(job.rectangle);
            references += ((right - left) as usize) * ((bottom - top) as usize);
            if references > MAX_PAINT_TILE_REFERENCES {
                return Ok(None);
            }
        }
        if references >= (tile_count * jobs.len()).div_ceil(DENSE_DENOMINATOR)
            || ((JOB_PREFIX_WORDS + header_words + references) * WORD_BYTES) as u64 > byte_limit
        {
            return Ok(None);
        }

        reset_words(&mut self.counts, tile_count);
        for job in jobs {
            visit_tiles(job.rectangle, columns, |tile| self.counts[tile] += 1);
        }
        reset_words(&mut self.words, header_words + references);
        reset_words(&mut self.cursors, tile_count);
        let mut cursor = header_words;
        for (tile, &count) in self.counts.iter().enumerate() {
            // Absolute word offsets include the fixed job prefix, which upload adds.
            self.words[tile * HEADER_WORDS] = (JOB_PREFIX_WORDS + cursor) as u32;
            self.words[tile * HEADER_WORDS + 1] = count;
            self.cursors[tile] = cursor as u32;
            cursor += count as usize;
        }
        // Append jobs in insertion order to every overlapping tile, preserving layers.
        for (index, job) in jobs.iter().enumerate() {
            visit_tiles(job.rectangle, columns, |tile| {
                self.words[self.cursors[tile] as usize] = index as u32;
                self.cursors[tile] += 1;
            });
        }
        Ok(Some(TileBins { columns }))
    }
}

fn reset_words(words: &mut Vec<u32>, count: usize) {
    words.clear();
    words.resize(count, 0);
}

fn tile_bounds(rectangle: PixelRect) -> (u32, u32, u32, u32) {
    (
        rectangle.x() as u32 / PAINT_TILE_SIDE,
        rectangle.y() as u32 / PAINT_TILE_SIDE,
        (rectangle.right() as u32).div_ceil(PAINT_TILE_SIDE),
        (rectangle.bottom() as u32).div_ceil(PAINT_TILE_SIDE),
    )
}

fn visit_tiles(rectangle: PixelRect, columns: u32, mut visit: impl FnMut(usize)) {
    let (left, top, right, bottom) = tile_bounds(rectangle);
    for y in top..bottom {
        for x in left..right {
            visit((y * columns + x) as usize);
        }
    }
}
