//! Module: hex_toolkit::layout
//! Purpose: Distribute allocation toward natural child sizes in Rust.
//! Created: 2026-10-05
//! Architecture: Future containers call this allocation primitive. It owns
//! size invariants and ordering, while widgets own measurement. Ported from
//! GTK 3.24.52 gtksizerequest.c under LGPL-2.0-or-later; no C code is included.

/// GTK3's signed pixel-count upper bound, retained as an explicit contract.
pub const MAX_PIXEL_COUNT: u32 = i32::MAX as u32;

/// Invalid size requests or extra-space arguments.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LayoutError {
    SizeOutOfRange,
    NaturalBelowMinimum,
}

/// Pixel requests satisfy minimum <= natural <= MAX_PIXEL_COUNT.
/// Distribution increases minimum in place; natural stays unchanged.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RequestedSize {
    minimum: u32,
    natural: u32,
}

impl RequestedSize {
    pub fn new(minimum: u32, natural: u32) -> Result<Self, LayoutError> {
        if minimum > MAX_PIXEL_COUNT || natural > MAX_PIXEL_COUNT {
            return Err(LayoutError::SizeOutOfRange);
        }
        if natural < minimum {
            return Err(LayoutError::NaturalBelowMinimum);
        }
        Ok(Self { minimum, natural })
    }

    pub fn minimum(self) -> u32 {
        self.minimum
    }

    pub fn natural(self) -> u32 {
        self.natural
    }
}

/// Grows children toward natural sizes and returns undistributed space: smaller gaps fill first,
/// ties favor earlier children. Empty input keeps the extra; invalid extra changes nothing.
pub fn distribute_natural_allocation(
    mut extra_space: u32,
    sizes: &mut [RequestedSize],
) -> Result<u32, LayoutError> {
    if extra_space > MAX_PIXEL_COUNT {
        return Err(LayoutError::SizeOutOfRange);
    }
    let mut order: Vec<_> = (0..sizes.len()).collect();
    order.sort_by_key(|&index| (sizes[index].natural - sizes[index].minimum, index));
    for (position, &index) in order.iter().enumerate() {
        if extra_space == 0 {
            break;
        }
        let remaining = (sizes.len() - position) as u64;
        let share = u64::from(extra_space).div_ceil(remaining) as u32;
        let gap = sizes[index].natural - sizes[index].minimum;
        let allocation = share.min(gap);
        sizes[index].minimum += allocation;
        extra_space -= allocation;
    }
    Ok(extra_space)
}
