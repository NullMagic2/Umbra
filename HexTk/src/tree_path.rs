//! Module: hex_toolkit::tree_path
//! Purpose: Own tree indices and source-compatible path value operations.
//! Created: 2026-10-05
//! Architecture: Tree-model callers own this value without GObject, native widgets or external
//! bindings; paths describe positions, not whether a row exists. Checked model paths reject
//! negatives while explicit GTK vector construction keeps signed indices; GType registration and
//! manual freeing are external.
//! Provenance: GTK 3.24.52 gtktreemodel.c/.h (GTK Team, Peter Mattis, Spencer Kimball, Josh
//! MacDonald, LGPL-2.0-or-later); independent Rust with checked errors and immutable array access.

use std::cmp::Ordering;

/// Checked input failures, without partial mutation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TreePathError {
    NegativeIndex,
    MissingTerminator,
    /// Next-sibling arithmetic exceeds i32 range.
    IndexOverflow,
    EmptyString,
    /// A string component is not accepted decimal syntax.
    InvalidString,
    /// The operation requires a nonempty path, as GTK compare and next do.
    EmptyPath,
}

impl std::fmt::Display for TreePathError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "tree path: {self:?}")
    }
}

impl std::error::Error for TreePathError {}

/// Owned i32 tree indices; checked construction requires nonnegatives, the GTK vector constructor
/// keeps signed values. Empty paths are valid: string conversion returns None, compare rejects.
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash)]
pub struct TreePath {
    indices: Vec<i32>,
}

impl TreePath {
    pub const fn new() -> Self {
        Self {
            indices: Vec::new(),
        }
    }

    /// The first top-level row, whose canonical string is zero.
    pub fn new_first() -> Self {
        Self { indices: vec![0] }
    }

    /// Copy nonnegative indices; an empty slice gives an empty path.
    pub fn from_indices(indices: &[i32]) -> Result<Self, TreePathError> {
        if indices.iter().any(|index| *index < 0) {
            return Err(TreePathError::NegativeIndex);
        }
        Ok(Self {
            indices: indices.to_vec(),
        })
    }

    /// GTK's variadic path scans through the first -1, skipping other negatives refused by
    /// append_index. The explicit sentinel must be present; missing termination is an error.
    pub fn new_from_indices(arguments: &[i32]) -> Result<Self, TreePathError> {
        let end = arguments
            .iter()
            .position(|index| *index == TREE_PATH_SENTINEL)
            .ok_or(TreePathError::MissingTerminator)?;
        Ok(Self {
            indices: arguments[..end]
                .iter()
                .copied()
                .filter(|index| *index >= 0)
                .collect(),
        })
    }

    /// The nonempty GTK vector form copies all signed values without the append
    /// precondition. Negative components are valid stored values, not model rows.
    pub fn new_from_indicesv(indices: &[i32]) -> Result<Self, TreePathError> {
        if indices.is_empty() {
            return Err(TreePathError::EmptyPath);
        }
        Ok(Self {
            indices: indices.to_vec(),
        })
    }

    /// Parses the pinned C-locale LP64 contract: strtol saturates at 64 bits, then narrows to i32
    /// before the negative check. Trailing whitespace, empty components and NUL are rejected.
    pub fn from_string(text: &str) -> Result<Self, TreePathError> {
        if text.is_empty() {
            return Err(TreePathError::EmptyString);
        }
        let mut path = Self::new();
        let mut components = text.split(':').peekable();
        while let Some(component) = components.next() {
            let index = if component.is_empty()
                && !path.indices.is_empty()
                && components.peek().is_none()
            {
                0
            } else {
                parse_index(component)?
            };
            path.append_index(index)?;
        }
        Ok(path)
    }

    pub fn indices(&self) -> &[i32] {
        &self.indices
    }

    pub fn depth(&self) -> usize {
        self.indices.len()
    }

    /// Canonical decimal/colon string, or None for an empty path.
    pub fn to_path_string(&self) -> Option<String> {
        if self.indices.is_empty() {
            return None;
        }
        let parts: Vec<String> = self.indices.iter().map(i32::to_string).collect();
        Some(parts.join(":"))
    }

    /// Append a nonnegative child index; this does not establish that the row exists.
    pub fn append_index(&mut self, index: i32) -> Result<(), TreePathError> {
        if index < 0 {
            return Err(TreePathError::NegativeIndex);
        }
        self.indices.push(index);
        Ok(())
    }

    /// GTK prepend retains signed values, unlike append's nonnegative admission.
    pub fn prepend_index(&mut self, index: i32) {
        self.indices.insert(0, index);
    }

    /// Increment the final index for the next sibling; no model existence check is performed.
    pub fn next(&mut self) -> Result<(), TreePathError> {
        let index = self.indices.last_mut().ok_or(TreePathError::EmptyPath)?;
        *index = index.checked_add(1).ok_or(TreePathError::IndexOverflow)?;
        Ok(())
    }

    /// Decrement the final index only when positive. Return false without mutation for an
    /// empty path or an initial sibling index of zero, matching GTK value behavior.
    pub fn prev(&mut self) -> bool {
        match self.indices.last_mut() {
            Some(index) if *index > 0 => {
                *index -= 1;
                true
            }
            _ => false,
        }
    }

    /// Remove the final index; empty paths return false.
    pub fn up(&mut self) -> bool {
        self.indices.pop().is_some()
    }

    /// Append zero to describe the first child.
    pub fn down(&mut self) {
        self.indices.push(0);
    }

    /// Compare nonempty paths lexicographically by index; a proper prefix precedes its descendants,
    /// matching GTK's sign result. GTK warns on empty comparison; Rust returns an error.
    pub fn compare(&self, other: &Self) -> Result<Ordering, TreePathError> {
        if self.indices.is_empty() || other.indices.is_empty() {
            return Err(TreePathError::EmptyPath);
        }
        Ok(self.indices.cmp(&other.indices))
    }

    /// Whether this path is a strict prefix of the descendant. Equal paths return
    /// false; empty is an ancestor of any nonempty path, matching the source.
    pub fn is_ancestor(&self, descendant: &Self) -> bool {
        self.indices.len() < descendant.indices.len()
            && descendant.indices.starts_with(&self.indices)
    }

    pub fn is_descendant(&self, ancestor: &Self) -> bool {
        ancestor.is_ancestor(self)
    }
}

const DECIMAL_RADIX: u64 = 10;
const TREE_PATH_SENTINEL: i32 = -1;

fn parse_index(component: &str) -> Result<i32, TreePathError> {
    let digits = component.trim_start_matches([' ', '\t', '\n', '\r', '\x0B', '\x0C']);
    let negative = digits.starts_with('-');
    let digits = digits.strip_prefix(['-', '+']).unwrap_or(digits);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(TreePathError::InvalidString);
    }
    let limit = if negative {
        i64::MIN.unsigned_abs()
    } else {
        i64::MAX as u64
    };
    let magnitude = digits.bytes().fold(0u64, |value, byte| {
        value
            .saturating_mul(DECIMAL_RADIX)
            .saturating_add(u64::from(byte - b'0'))
            .min(limit)
    });
    let signed = if negative {
        0i64.wrapping_sub_unsigned(magnitude)
    } else {
        magnitude as i64
    };
    let index = signed as i32;
    if index < 0 {
        return Err(TreePathError::NegativeIndex);
    }
    Ok(index)
}
