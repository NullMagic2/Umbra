//! Module: hex_toolkit.font_kerning
//! Purpose: Parse owned bounded OpenType legacy horizontal kerning values.
//! Created: 2026-10-05
//! Architecture: Font supplies a directory-bounded kern table. Independent safe
//! big-endian parsing produces sorted pair or class-array values, with ordered
//! additive/override lookup in design units. No GPOS, AAT, shaping, font programs
//! or native library calls are implemented. Unsupported coverage fails explicitly.
//! Format reference: https://learn.microsoft.com/en-us/typography/opentype/spec/kern

#![deny(unsafe_code)]

use crate::font::{Font, FontError, GlyphId};
use std::fmt;

const SHORT_BYTES: usize = std::mem::size_of::<u16>();
const TABLE_HEADER_BYTES: usize = 2 * SHORT_BYTES;
const SUBTABLE_HEADER_BYTES: usize = 3 * SHORT_BYTES;
const FORMAT_HEADER_BYTES: usize = 4 * SHORT_BYTES;
const FORMAT_DATA_OFFSET: usize = SUBTABLE_HEADER_BYTES + FORMAT_HEADER_BYTES;
const PAIR_BYTES: usize = 3 * SHORT_BYTES;
const CLASS_HEADER_BYTES: usize = 2 * SHORT_BYTES;
const COVERAGE_HORIZONTAL: u16 = 1;
const COVERAGE_OVERRIDE: u16 = 1 << 3;
const COVERAGE_SUPPORTED: u16 = COVERAGE_HORIZONTAL | COVERAGE_OVERRIDE;
const COVERAGE_FORMAT_SHIFT: u32 = u8::BITS;
const COVERAGE_FLAGS_MASK: u16 = u8::MAX as u16;
const FORMAT_PAIRS: u16 = 0;
const FORMAT_CLASSES: u16 = 2;
const TABLE_PADDING_LIMIT: usize = 3;

/// Rejected table framing, coverage or lookup.
#[derive(Debug)]
pub enum FontKerningError {
    Font(FontError),
    Truncated,
    /// Table ordering, glyph identities, class offsets or zero classes are invalid.
    Malformed,
    /// AAT/version, vertical/minimum/cross-stream coverage or another format is unsupported.
    Unsupported,
    InvalidGlyph,
    ArithmeticOverflow,
}

impl fmt::Display for FontKerningError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "legacy font kerning rejected: {self:?}")
    }
}

impl std::error::Error for FontKerningError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        if let Self::Font(error) = self {
            Some(error)
        } else {
            None
        }
    }
}

struct Pair {
    key: u32,
    value: i16,
}

struct ClassTable {
    first_left: u16,
    first_right: u16,
    left: Vec<u16>,
    right: Vec<u16>,
    values: Vec<i16>,
}

enum Values {
    Pairs(Vec<Pair>),
    Classes(ClassTable),
}

struct Subtable {
    overrides: bool,
    values: Values,
}

/// Independent owned legacy data, retaining numeric font-local glyph identities.
/// Glyph IDs from another font are not interchangeable even if they fit the range.
pub struct LegacyKerning {
    glyph_count: u16,
    subtables: Vec<Subtable>,
}

impl fmt::Debug for LegacyKerning {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LegacyKerning")
            .field("glyph_count", &self.glyph_count)
            .field("subtables", &self.subtables.len())
            .finish()
    }
}

impl LegacyKerning {
    /// Parses the complete legacy table atomically; absence returns None, Apple versions and
    /// unsupported coverage fail. Binary search over sorted records; GPOS is not consulted.
    pub fn from_font(font: &Font) -> Result<Option<Self>, FontKerningError> {
        let Some(bytes) = font.kerning_bytes().map_err(FontKerningError::Font)? else {
            return Ok(None);
        };
        if read_u16(bytes, 0)? != 0 {
            return Err(FontKerningError::Unsupported);
        }
        let count = usize::from(read_u16(bytes, SHORT_BYTES)?);
        let mut subtables = Vec::with_capacity(count);
        let mut cursor = TABLE_HEADER_BYTES;
        for _ in 0..count {
            let header = slice(bytes, cursor, SUBTABLE_HEADER_BYTES)?;
            if read_u16(header, 0)? != 0 {
                return Err(FontKerningError::Unsupported);
            }
            let length = usize::from(read_u16(header, SHORT_BYTES)?);
            if length < SUBTABLE_HEADER_BYTES {
                return Err(FontKerningError::Malformed);
            }
            let table = slice(bytes, cursor, length)?;
            let coverage = read_u16(header, 2 * SHORT_BYTES)?;
            let flags = coverage & COVERAGE_FLAGS_MASK;
            if flags & COVERAGE_HORIZONTAL == 0 || flags & !COVERAGE_SUPPORTED != 0 {
                return Err(FontKerningError::Unsupported);
            }
            let values = match coverage >> COVERAGE_FORMAT_SHIFT {
                FORMAT_PAIRS => Values::Pairs(parse_pairs(table, font.glyph_count())?),
                FORMAT_CLASSES => Values::Classes(parse_classes(table, font.glyph_count())?),
                _ => return Err(FontKerningError::Unsupported),
            };
            subtables.push(Subtable {
                overrides: flags & COVERAGE_OVERRIDE != 0,
                values,
            });
            cursor = cursor
                .checked_add(length)
                .ok_or(FontKerningError::ArithmeticOverflow)?;
        }
        let tail = bytes.get(cursor..).ok_or(FontKerningError::Truncated)?;
        if tail.len() > TABLE_PADDING_LIMIT || tail.iter().any(|value| *value != 0) {
            return Err(FontKerningError::Malformed);
        }
        Ok(Some(Self {
            glyph_count: font.glyph_count(),
            subtables,
        }))
    }

    /// Horizontal design-unit adjustment without allocation or callbacks. Source-order entries add
    /// or override (even zero); missing pairs keep prior values. No tracking support.
    pub fn horizontal(&self, left: GlyphId, right: GlyphId) -> Result<i32, FontKerningError> {
        if left.value() >= self.glyph_count || right.value() >= self.glyph_count {
            return Err(FontKerningError::InvalidGlyph);
        }
        let key = pair_key(left.value(), right.value());
        let mut total = 0i32;
        for table in &self.subtables {
            let value = match &table.values {
                Values::Pairs(pairs) => pairs
                    .binary_search_by_key(&key, |pair| pair.key)
                    .ok()
                    .map(|index| pairs[index].value),
                Values::Classes(classes) => {
                    let row = class_value(&classes.left, classes.first_left, left.value());
                    let column = class_value(&classes.right, classes.first_right, right.value());
                    if row == 0 || column == 0 {
                        None
                    } else {
                        Some(
                            *classes
                                .values
                                .get(usize::from(row) + usize::from(column))
                                .ok_or(FontKerningError::Malformed)?,
                        )
                    }
                }
            };
            if let Some(value) = value {
                total = if table.overrides {
                    i32::from(value)
                } else {
                    total
                        .checked_add(i32::from(value))
                        .ok_or(FontKerningError::ArithmeticOverflow)?
                };
            }
        }
        Ok(total)
    }
}

fn pair_key(left: u16, right: u16) -> u32 {
    (u32::from(left) << u16::BITS) | u32::from(right)
}

fn class_value(values: &[u16], first: u16, glyph: u16) -> u16 {
    glyph
        .checked_sub(first)
        .and_then(|offset| values.get(usize::from(offset)))
        .copied()
        .unwrap_or(0)
}

fn slice(bytes: &[u8], offset: usize, length: usize) -> Result<&[u8], FontKerningError> {
    let end = offset
        .checked_add(length)
        .ok_or(FontKerningError::ArithmeticOverflow)?;
    bytes.get(offset..end).ok_or(FontKerningError::Truncated)
}

fn read_u16(bytes: &[u8], offset: usize) -> Result<u16, FontKerningError> {
    let value = slice(bytes, offset, SHORT_BYTES)?;
    Ok(u16::from_be_bytes([value[0], value[1]]))
}

fn read_i16(bytes: &[u8], offset: usize) -> Result<i16, FontKerningError> {
    let value = slice(bytes, offset, SHORT_BYTES)?;
    Ok(i16::from_be_bytes([value[0], value[1]]))
}

fn parse_pairs(bytes: &[u8], glyph_count: u16) -> Result<Vec<Pair>, FontKerningError> {
    let count = usize::from(read_u16(bytes, SUBTABLE_HEADER_BYTES)?);
    slice(bytes, FORMAT_DATA_OFFSET, count * PAIR_BYTES)?;
    let mut pairs: Vec<Pair> = Vec::with_capacity(count);
    for index in 0..count {
        let offset = FORMAT_DATA_OFFSET + index * PAIR_BYTES;
        let left = read_u16(bytes, offset)?;
        let right = read_u16(bytes, offset + SHORT_BYTES)?;
        if left >= glyph_count || right >= glyph_count {
            return Err(FontKerningError::Malformed);
        }
        let key = pair_key(left, right);
        if pairs.last().is_some_and(|previous| previous.key >= key) {
            return Err(FontKerningError::Malformed);
        }
        pairs.push(Pair {
            key,
            value: read_i16(bytes, offset + 2 * SHORT_BYTES)?,
        });
    }
    Ok(pairs)
}

fn read_classes(
    bytes: &[u8],
    offset: usize,
    glyph_count: u16,
) -> Result<(u16, Vec<u16>), FontKerningError> {
    if offset < FORMAT_DATA_OFFSET {
        return Err(FontKerningError::Malformed);
    }
    let first = read_u16(bytes, offset)?;
    let count = usize::from(read_u16(bytes, offset + SHORT_BYTES)?);
    if usize::from(first) + count > usize::from(glyph_count) {
        return Err(FontKerningError::Malformed);
    }
    let length = CLASS_HEADER_BYTES + count * SHORT_BYTES;
    slice(bytes, offset, length)?;
    let values = (0..count)
        .map(|index| read_u16(bytes, offset + CLASS_HEADER_BYTES + index * SHORT_BYTES))
        .collect::<Result<_, _>>()?;
    Ok((first, values))
}

fn parse_classes(bytes: &[u8], glyph_count: u16) -> Result<ClassTable, FontKerningError> {
    let row_bytes = usize::from(read_u16(bytes, SUBTABLE_HEADER_BYTES)?);
    let left_offset = usize::from(read_u16(bytes, SUBTABLE_HEADER_BYTES + SHORT_BYTES)?);
    let right_offset = usize::from(read_u16(bytes, SUBTABLE_HEADER_BYTES + 2 * SHORT_BYTES)?);
    let array_offset = usize::from(read_u16(bytes, SUBTABLE_HEADER_BYTES + 3 * SHORT_BYTES)?);
    if row_bytes == 0 || row_bytes % SHORT_BYTES != 0 || array_offset < FORMAT_DATA_OFFSET {
        return Err(FontKerningError::Malformed);
    }
    let (first_left, mut left) = read_classes(bytes, left_offset, glyph_count)?;
    let (first_right, mut right) = read_classes(bytes, right_offset, glyph_count)?;
    let maximum_row = usize::from(left.iter().copied().max().unwrap_or(0));
    if left.iter().any(|row| usize::from(*row) % row_bytes != 0)
        || right.iter().any(|column| {
            usize::from(*column) % SHORT_BYTES != 0 || usize::from(*column) >= row_bytes
        })
    {
        return Err(FontKerningError::Malformed);
    }
    let array_bytes = maximum_row
        .checked_add(row_bytes)
        .ok_or(FontKerningError::ArithmeticOverflow)?;
    slice(bytes, array_offset, array_bytes)?;
    let values: Vec<i16> = (0..array_bytes / SHORT_BYTES)
        .map(|index| read_i16(bytes, array_offset + index * SHORT_BYTES))
        .collect::<Result<_, _>>()?;
    let columns = row_bytes / SHORT_BYTES;
    if values[..columns].iter().any(|value| *value != 0)
        || values.iter().step_by(columns).any(|value| *value != 0)
    {
        return Err(FontKerningError::Malformed);
    }
    for row in &mut left {
        *row /= SHORT_BYTES as u16;
    }
    for column in &mut right {
        *column /= SHORT_BYTES as u16;
    }
    Ok(ClassTable {
        first_left,
        first_right,
        left,
        right,
        values,
    })
}
