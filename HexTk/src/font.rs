//! Module: hex_toolkit.font
//! Purpose: Read bounded OpenType Unicode maps, metrics, outlines and glyph definitions.
//! Created: 2026-10-05
//! Architecture: Safe big-endian parsing yields quadratic/cubic PathSnapshot geometry in font
//! units; TrueType composites keep numbered controls. Static CFF1 uses the locked read-fonts
//! parser. Colour glyphs: CBDT/CBLC and sbix PNG bitmaps, COLR v0 layers with CPAL. No shaping,
//! CFF2 or bytecode interpreter. Independently written from OpenType specs,
//! https://learn.microsoft.com/en-us/typography/opentype/spec/ (otff, cmap, gdef, glyf, loca, hmtx,
//! name, post, os2, cbdt, cblc, sbix, colr, cpal) and
//! https://www.unicode.org/Public/17.0.0/ucd/PropList.txt; no native font-library code is retained.

#![deny(unsafe_code)]

use crate::vector_path::{
    PathBounds, PathBuilder, PathCommand, PathError, PathPoint, PathSnapshot,
};
use read_fonts::FontRead;
use read_fonts::ps::{
    cff::{CffFontRef, index::Index as CffIndex},
    cs::{self as cff_charstring, CharstringContext, CharstringKind, NopFilterSink, TransformSink},
    error::Error as CffError,
};
use std::cell::Cell;
use std::fmt;
use std::sync::{Arc, OnceLock};

/// Maximum owned font byte length, independent of its declared directory.
pub const MAX_FONT_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_FONT_COLLECTION_BYTES: usize = 512 * 1024 * 1024;
pub const MAX_FONT_COLLECTION_FACES: u32 = 4096;
/// Maximum directory table records, including unknown bounded tables.
pub const MAX_FONT_TABLES: usize = 128;
/// Maximum cmap encoding records examined during deterministic map selection.
pub const MAX_FONT_CMAP_RECORDS: usize = 64;
/// Maximum selected format-4 segments.
pub const MAX_FONT_CMAP_SEGMENTS: usize = 4096;
/// Maximum selected format-12 groups.
pub const MAX_FONT_CMAP_GROUPS: usize = 16_384;
/// Maximum format14 selector records, matching Unicode17's defined selector set.
pub const MAX_FONT_CMAP_UVS_SELECTORS: usize = 260;
/// Maximum aggregate default ranges plus nondefault mappings visited in format14.
/// Shared arrays referenced by different selectors are charged for each visit.
pub const MAX_FONT_CMAP_UVS_ENTRIES: usize = 65_536;
/// Maximum bytes occupied by a single loca-delimited glyph block.
pub const MAX_FONT_GLYPH_BYTES: usize = 1024 * 1024;
/// Maximum expanded simple points accumulated across one composite outline.
pub const MAX_FONT_GLYPH_POINTS: usize = 8192;
/// Maximum simple contours accumulated across one composite outline.
pub const MAX_FONT_GLYPH_CONTOURS: usize = 1024;
/// Maximum component records visited across one outline, including repeated DAG nodes.
pub const MAX_FONT_COMPONENTS: usize = 256;
/// Maximum nested composite components below a root glyph.
pub const MAX_FONT_COMPONENT_DEPTH: usize = 16;
/// Maximum transformed outline coordinate magnitude in font units.
pub const MAX_FONT_OUTLINE_COORDINATE: f64 = 1.0e9;
/// Aggregate root/subroutine charstring bytes visited for one CFF outline.
/// Empty programs also consume one unit, bounding recursive call expansion.
pub const MAX_FONT_CFF_PROGRAM_BYTES: usize = MAX_FONT_GLYPH_BYTES;
pub const MAX_FONT_CFF_DICT_BYTES: usize = 64 * 1024;
const CFF_MAJOR_VERSION: u8 = 1;
const CFF_TYPE_TWO_CHARSTRINGS: i32 = 2;
const CFF_SINGLE_FONT_COUNT: u16 = 1;
const MAX_FONT_CFF_SUBFONTS: u32 = 256;

const SFNT_VERSION: u32 = 0x0001_0000;
const APPLE_TRUE_VERSION: u32 = u32::from_be_bytes(*b"true");
const POSTSCRIPT_SFNT_VERSION: u32 = u32::from_be_bytes(*b"OTTO");
const POSTSCRIPT_MAXP_VERSION: u32 = 0x0000_5000;
const POSTSCRIPT_MAXP_BYTES: usize = 6;
const COLLECTION_SIGNATURE: u32 = u32::from_be_bytes(*b"ttcf");
const COLLECTION_VERSION_ONE: u32 = 0x0001_0000;
const COLLECTION_VERSION_TWO: u32 = 0x0002_0000;
const COLLECTION_VERSION_OFFSET: usize = 4;
const COLLECTION_FACE_COUNT_OFFSET: usize = 8;
const COLLECTION_HEADER_BYTES: usize = 12;
const COLLECTION_SIGNATURE_FIELDS: usize = 3;
const FONT_SIGNATURE_TAG: [u8; 4] = *b"DSIG";
const DIRECTORY_HEADER_BYTES: usize = 12;
const DIRECTORY_TABLE_COUNT_OFFSET: usize = 4;
const DIRECTORY_SEARCH_RANGE_OFFSET: usize = 6;
const DIRECTORY_ENTRY_SELECTOR_OFFSET: usize = 8;
const DIRECTORY_RANGE_SHIFT_OFFSET: usize = 10;
const TABLE_RECORD_BYTES: usize = 16;
const TABLE_ALIGNMENT: usize = 4;
const TABLE_TAG_BYTES: usize = 4;
const TABLE_CHECKSUM_FIELD: usize = 4;
const TABLE_OFFSET_FIELD: usize = 8;
const TABLE_LENGTH_FIELD: usize = 12;
const HEAD_BYTES: usize = 54;
const HEAD_CHECKSUM_ADJUSTMENT_OFFSET: usize = 8;
const FONT_CHECKSUM_MAGIC: u32 = 0xb1b0_afba;
const HEAD_MAGIC_OFFSET: usize = 12;
const HEAD_UNITS_OFFSET: usize = 18;
const HEAD_LOCA_FORMAT_OFFSET: usize = 50;
const HEAD_GLYPH_FORMAT_OFFSET: usize = 52;
const HEAD_MAGIC: u32 = 0x5f0f_3cf5;
const MIN_UNITS_PER_EM: u16 = 16;
const MAX_UNITS_PER_EM: u16 = 16_384;
const MAXP_BYTES: usize = 32;
const MAXP_GLYPH_COUNT_OFFSET: usize = 4;
const HHEA_BYTES: usize = 36;
const HHEA_ASCENT_OFFSET: usize = 4;
const HHEA_DESCENT_OFFSET: usize = 6;
const HHEA_LINE_GAP_OFFSET: usize = 8;
const HHEA_METRIC_FORMAT_OFFSET: usize = 32;
const HHEA_METRIC_COUNT_OFFSET: usize = 34;
const HORIZONTAL_METRIC_BYTES: usize = 4;
const POST_HEADER_BYTES: usize = 32;
const POST_UNDERLINE_POSITION_OFFSET: usize = 8;
const POST_UNDERLINE_THICKNESS_OFFSET: usize = 10;
const POST_VERSION_ONE: u32 = 0x0001_0000;
const POST_VERSION_TWO: u32 = 0x0002_0000;
const POST_VERSION_TWO_AND_HALF: u32 = 0x0002_5000;
const POST_VERSION_THREE: u32 = 0x0003_0000;
const OS2_STRIKETHROUGH_PREFIX_BYTES: usize = 30;
const OS2_STRIKETHROUGH_THICKNESS_OFFSET: usize = 26;
const OS2_STRIKETHROUGH_POSITION_OFFSET: usize = 28;
const OS2_LAST_SUPPORTED_METRICS_VERSION: u16 = 5;
const OS2_HEIGHTS_VERSION: u16 = 2;
const OS2_X_HEIGHT_OFFSET: usize = 86;
const OS2_CAP_HEIGHT_OFFSET: usize = 88;
const OS2_HEIGHTS_BYTES: usize = OS2_CAP_HEIGHT_OFFSET + SHORT_BYTES;
// Reference glyphs measured for alignment zones, as an autohinter does.
const HINT_FLAT_LOWERCASE: char = 'x';
const HINT_ROUND_LOWERCASE: char = 'o';
const HINT_FLAT_CAPITAL: char = 'H';
const HINT_ROUND_CAPITAL: char = 'O';
const SHORT_BYTES: usize = 2;
const LONG_BYTES: usize = 4;
const CMAP_HEADER_BYTES: usize = 4;
const CMAP_RECORD_BYTES: usize = 8;
const CMAP4_HEADER_BYTES: usize = 14;
const CMAP4_ARRAY_PREFIX_BYTES: usize = 16;
const CMAP4_ARRAY_BYTES_PER_SEGMENT: usize = 8;
const CMAP4_COUNT_OFFSET: usize = 6;
const CMAP12_HEADER_BYTES: usize = 16;
const CMAP12_GROUP_BYTES: usize = 12;
const CMAP14_HEADER_BYTES: usize = 10;
const CMAP14_SELECTOR_BYTES: usize = 11;
const CMAP14_LENGTH_OFFSET: usize = 2;
const CMAP14_COUNT_OFFSET: usize = 6;
const CMAP14_DEFAULT_OFFSET: usize = 3;
const CMAP14_NONDEFAULT_OFFSET: usize = 7;
const CMAP14_RANGE_BYTES: usize = 4;
const CMAP14_MAPPING_BYTES: usize = 5;
const UINT24_BYTES: usize = 3;
const CMAP_FORMAT_FOUR: u16 = 4;
const CMAP_FORMAT_TWELVE: u16 = 12;
const CMAP_FORMAT_FOURTEEN: u16 = 14;
const UNICODE_MAX: u32 = 0x10ffff;
const SURROGATE_START: u32 = 0xd800;
const SURROGATE_END: u32 = 0xdfff;
const MONGOLIAN_SELECTOR_START: u32 = 0x180b;
const MONGOLIAN_SELECTOR_END: u32 = 0x180d;
const MONGOLIAN_SELECTOR_FOUR: u32 = 0x180f;
const BMP_SELECTOR_START: u32 = 0xfe00;
const BMP_SELECTOR_END: u32 = 0xfe0f;
const SUPPLEMENTARY_SELECTOR_START: u32 = 0xe0100;
const SUPPLEMENTARY_SELECTOR_END: u32 = 0xe01ef;
const BMP_MAX: u16 = 0xffff;
const UNICODE_PLATFORM: u16 = 0;
const UNICODE_VARIATION_ENCODING: u16 = 5;
const WINDOWS_PLATFORM: u16 = 3;
const WINDOWS_BMP_ENCODING: u16 = 1;
const WINDOWS_FULL_ENCODING: u16 = 10;
const GLYPH_HEADER_BYTES: usize = 10;
const COMPOSITE_CONTOUR_MARKER: i16 = -1;
const GLYPH_BOUNDS_OFFSET: usize = 2;
const ON_CURVE: u8 = 0x01;
const X_SHORT: u8 = 0x02;
const Y_SHORT: u8 = 0x04;
const REPEAT: u8 = 0x08;
const X_SAME_OR_POSITIVE: u8 = 0x10;
const Y_SAME_OR_POSITIVE: u8 = 0x20;
const RESERVED_SIMPLE_FLAG: u8 = 0x80;
const COMPONENT_WORD_ARGS: u16 = 0x0001;
const COMPONENT_XY_ARGS: u16 = 0x0002;
const COMPONENT_SCALE: u16 = 0x0008;
const COMPONENT_MORE: u16 = 0x0020;
const COMPONENT_XY_SCALE: u16 = 0x0040;
const COMPONENT_MATRIX: u16 = 0x0080;
const COMPONENT_INSTRUCTIONS: u16 = 0x0100;
const COMPONENT_SCALED_OFFSET: u16 = 0x0800;
const COMPONENT_UNSCALED_OFFSET: u16 = 0x1000;
const COMPONENT_RESERVED: u16 = 0xe010;
const COMPONENT_TRANSFORMS: u16 = COMPONENT_SCALE | COMPONENT_XY_SCALE | COMPONENT_MATRIX;
const F2DOT14_DENOMINATOR: f64 = 16_384.0;

/// Explicit malformed, unsupported or capacity failure.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FontError {
    Capacity(&'static str),
    Truncated,
    Malformed(&'static str),
    MissingTable([u8; 4]),
    Unsupported(&'static str),
    InvalidGlyph,
    InvalidFaceIndex {
        index: u32,
        faces: u32,
    },
    CompositeCycle,
    /// Transformed point magnitude exceeds the supported font-unit range.
    CoordinateLimit,
    Path(PathError),
    PostScript(FontPostScriptError),
}

impl fmt::Display for FontError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "font rejected: {self:?}")
    }
}

impl std::error::Error for FontError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Path(error) => Some(error),
            Self::PostScript(error) => Some(error.error()),
            _ => None,
        }
    }
}

/// Original owned parser failure. Clones share one receipt; equality compares
/// receipt identity because the external error type has no structural equality.
#[derive(Clone, Debug)]
pub struct FontPostScriptError(Arc<dyn std::error::Error + Send + Sync>);

impl FontPostScriptError {
    pub fn error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
        self.0.as_ref()
    }
}

impl PartialEq for FontPostScriptError {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for FontPostScriptError {}

impl fmt::Display for FontPostScriptError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self.error(), formatter)
    }
}

impl std::error::Error for FontPostScriptError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.error())
    }
}

impl From<CffError> for FontError {
    fn from(error: CffError) -> Self {
        Self::PostScript(FontPostScriptError(Arc::new(error)))
    }
}

impl From<read_fonts::ReadError> for FontError {
    fn from(error: read_fonts::ReadError) -> Self {
        Self::PostScript(FontPostScriptError(Arc::new(error)))
    }
}

impl From<PathError> for FontError {
    fn from(error: PathError) -> Self {
        Self::Path(error)
    }
}

/// Font-local glyph index value. Font methods check it against their own count.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct GlyphId(u16);
impl GlyphId {
    /// Construct a numeric ID; this does not assert membership in any font.
    pub const fn new(value: u16) -> Self {
        Self(value)
    }

    pub const fn value(self) -> u16 {
        self.0
    }
}

/// Raw horizontal hmtx values in unhinted font design units.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GlyphMetrics {
    pub advance_width: u16,
    pub left_side_bearing: i16,
}

/// Raw signed hhea line metrics in font units; negative gap/descent are preserved.
/// OS/2 layout policy is separate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FontMetrics {
    pub ascent: i16,
    pub descent: i16,
    pub line_gap: i16,
}

/// One font-unit alignment zone: a flat reference height and the signed distance round glyphs
/// overshoot it (negative below the baseline, zero when no round reference glyph exists).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FontHintZone {
    pub reference: f64,
    pub overshoot: f64,
}

/// Alignment zones for grid fitting: baseline, x-height and cap height. Heights come from OS2
/// version 2+ when present, otherwise from the bounds of x and H; overshoots from o and O.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FontHintZones {
    pub baseline: FontHintZone,
    pub x_height: Option<FontHintZone>,
    pub cap_height: Option<FontHintZone>,
}

/// Raw static post/OS2 decoration suggestions in font design units. Position is the TOP edge y
/// from the baseline (not PostScript center distance); signed values are preserved.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FontUnderlineMetrics {
    pub position: i16,
    pub thickness: i16,
}

pub type FontStrikethroughMetrics = FontUnderlineMetrics;

/// Declared glyph-header bounds, without trusting them for generated path culling.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GlyphDeclaredBounds {
    pub x_min: i16,
    pub y_min: i16,
    pub x_max: i16,
    pub y_max: i16,
}

/// Ancillary data present in an otherwise readable static OpenType font.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FontCapabilities {
    /// GSUB/GPOS or kern data exists; this reader does not apply it.
    pub has_layout_tables: bool,
    /// Color/bitmap/SVG data exists; color_glyph draws CBDT, sbix and COLR v0 data.
    pub has_color_tables: bool,
    /// Global TrueType program tables exist; no TrueType programs execute.
    pub has_hinting_tables: bool,
}

#[derive(Clone, Copy, Debug)]
struct Table {
    offset: usize,
    length: usize,
}

impl Table {
    fn data<'a>(self, bytes: &'a [u8]) -> Result<&'a [u8], FontError> {
        slice(bytes, self.offset, self.length)
    }
}

#[derive(Clone, Copy)]
struct Record {
    tag: [u8; 4],
    table: Table,
}

struct FontDirectory {
    version: u32,
    records: Vec<Record>,
}

fn font_directory(
    bytes: &[u8],
    start: usize,
    table_floor: usize,
) -> Result<FontDirectory, FontError> {
    if start < table_floor || start % TABLE_ALIGNMENT != 0 {
        return Err(FontError::Malformed("font directory offset"));
    }
    let version = u32_at(bytes, start)?;
    if !matches!(
        version,
        SFNT_VERSION | APPLE_TRUE_VERSION | POSTSCRIPT_SFNT_VERSION
    ) {
        return Err(FontError::Unsupported("non-static OpenType sfnt/container"));
    }
    let count = usize::from(u16_at(
        bytes,
        start
            .checked_add(DIRECTORY_TABLE_COUNT_OFFSET)
            .ok_or(FontError::Truncated)?,
    )?);
    if count == 0 || count > MAX_FONT_TABLES {
        return Err(FontError::Capacity("directory tables"));
    }
    let directory_bytes = DIRECTORY_HEADER_BYTES + count * TABLE_RECORD_BYTES;
    let directory_end = start
        .checked_add(directory_bytes)
        .ok_or(FontError::Truncated)?;
    let directory = slice(bytes, start, directory_bytes)?;
    let mut records: Vec<Record> = Vec::with_capacity(count);
    for index in 0..count {
        let base = DIRECTORY_HEADER_BYTES + index * TABLE_RECORD_BYTES;
        let tag_bytes = slice(directory, base, TABLE_TAG_BYTES)?;
        let tag = [tag_bytes[0], tag_bytes[1], tag_bytes[2], tag_bytes[3]];
        if records.last().is_some_and(|previous| previous.tag >= tag) {
            return Err(FontError::Malformed("unordered/duplicate table tag"));
        }
        let offset = usize::try_from(u32_at(directory, base + TABLE_OFFSET_FIELD)?)
            .map_err(|_| FontError::Truncated)?;
        let length = usize::try_from(u32_at(directory, base + TABLE_LENGTH_FIELD)?)
            .map_err(|_| FontError::Truncated)?;
        if offset < table_floor
            || offset % TABLE_ALIGNMENT != 0
            || (offset >= start && offset < directory_end)
        {
            return Err(FontError::Malformed("table offset"));
        }
        slice(bytes, offset, length)?;
        if length != 0 && offset < directory_end && start < offset + length {
            return Err(FontError::Malformed("table offset"));
        }
        for previous in &records {
            if length != 0
                && previous.table.length != 0
                && offset < previous.table.offset + previous.table.length
                && previous.table.offset < offset + length
            {
                return Err(FontError::Malformed("overlapping sfnt tables"));
            }
        }
        records.push(Record {
            tag,
            table: Table { offset, length },
        });
    }
    Ok(FontDirectory { version, records })
}

struct FontCollectionHeader {
    faces: u32,
    bytes: usize,
}

fn font_collection_header(bytes: &[u8]) -> Result<FontCollectionHeader, FontError> {
    if bytes.len() > MAX_FONT_COLLECTION_BYTES {
        return Err(FontError::Capacity("font collection bytes"));
    }
    if u32_at(bytes, 0)? != COLLECTION_SIGNATURE {
        return Err(FontError::Unsupported("font collection signature"));
    }
    let version = u32_at(bytes, COLLECTION_VERSION_OFFSET)?;
    if !matches!(version, COLLECTION_VERSION_ONE | COLLECTION_VERSION_TWO) {
        return Err(FontError::Unsupported("font collection version"));
    }
    let faces = u32_at(bytes, COLLECTION_FACE_COUNT_OFFSET)?;
    if faces == 0 || faces > MAX_FONT_COLLECTION_FACES {
        return Err(FontError::Capacity("font collection faces"));
    }
    let offsets_end = COLLECTION_HEADER_BYTES
        + usize::try_from(faces).map_err(|_| FontError::Truncated)? * LONG_BYTES;
    let header_end = offsets_end
        + if version == COLLECTION_VERSION_TWO {
            COLLECTION_SIGNATURE_FIELDS * LONG_BYTES
        } else {
            0
        };
    slice(bytes, 0, header_end)?;
    if version == COLLECTION_VERSION_TWO {
        let tag = u32_at(bytes, offsets_end)?;
        let length = usize::try_from(u32_at(bytes, offsets_end + LONG_BYTES)?)
            .map_err(|_| FontError::Truncated)?;
        let offset = usize::try_from(u32_at(bytes, offsets_end + 2 * LONG_BYTES)?)
            .map_err(|_| FontError::Truncated)?;
        if tag == 0 {
            if length != 0 || offset != 0 {
                return Err(FontError::Malformed("font collection signature fields"));
            }
        } else if tag != u32::from_be_bytes(FONT_SIGNATURE_TAG)
            || length == 0
            || offset < header_end
        {
            return Err(FontError::Malformed("font collection signature range"));
        } else {
            slice(bytes, offset, length)?;
        }
    }
    Ok(FontCollectionHeader {
        faces,
        bytes: header_end,
    })
}

fn font_checksum(bytes: &[u8]) -> u32 {
    bytes.chunks(LONG_BYTES).fold(0_u32, |checksum, chunk| {
        let mut word = [0; LONG_BYTES];
        word[..chunk.len()].copy_from_slice(chunk);
        checksum.wrapping_add(u32::from_be_bytes(word))
    })
}

fn font_aligned_length(bytes: usize) -> Result<usize, FontError> {
    bytes
        .checked_add(TABLE_ALIGNMENT - 1)
        .map(|bytes| bytes & !(TABLE_ALIGNMENT - 1))
        .ok_or(FontError::Capacity("aligned font bytes"))
}

#[derive(Clone, Copy, Debug)]
enum Cmap {
    Four { table: Table, segments: usize },
    Twelve { table: Table, groups: usize },
}

#[derive(Clone, Copy, Debug)]
struct VariationCmap {
    table: Table,
    selectors: usize,
}

#[derive(Clone, Copy)]
enum FontOutlines {
    TrueType {
        glyf: Table,
        loca: Table,
        long_loca: bool,
    },
    Cff(Table),
    /// No outline tables: every glyph draws from colour bitmaps (CBDT/CBLC or sbix) only.
    Bitmap,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum CffDictionaryRole {
    Top,
    Font,
    Private,
}

fn validate_cff_dictionary(
    data: &[u8],
    dictionary: &[u8],
    role: CffDictionaryRole,
    work: &mut usize,
) -> Result<(), FontError> {
    use read_fonts::ps::cff::dict::{self, Entry};
    if dictionary.len() > MAX_FONT_CFF_DICT_BYTES {
        return Err(FontError::Capacity("CFF dictionary bytes"));
    }
    *work = work
        .checked_sub(dictionary.len().max(1))
        .ok_or(FontError::Capacity("CFF dictionary work"))?;
    for entry in dict::entries(dictionary, None) {
        match entry? {
            Entry::CharstringType(value) if value != CFF_TYPE_TWO_CHARSTRINGS => {
                return Err(FontError::Unsupported("CFF charstring type"));
            }
            Entry::PrivateDictRange(range) => {
                if role == CffDictionaryRole::Private {
                    return Err(FontError::Malformed("nested CFF private dictionary"));
                }
                validate_cff_dictionary(
                    data,
                    data.get(range).ok_or(FontError::Truncated)?,
                    CffDictionaryRole::Private,
                    work,
                )?;
            }
            Entry::FdArrayOffset(offset) => {
                if role != CffDictionaryRole::Top {
                    return Err(FontError::Malformed("nested CFF font dictionary array"));
                }
                let fonts = CffIndex::new(data.get(offset..).ok_or(FontError::Truncated)?, false)?;
                if fonts.count() == 0 || fonts.count() > MAX_FONT_CFF_SUBFONTS {
                    return Err(FontError::Capacity("CFF subfont count"));
                }
                for index in 0..fonts.count() {
                    let dictionary = fonts
                        .get(usize::try_from(index).map_err(|_| FontError::Truncated)?)
                        .ok_or(FontError::Malformed("CFF font dictionary index"))?;
                    validate_cff_dictionary(data, dictionary, CffDictionaryRole::Font, work)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn validate_cff_metadata(data: &[u8]) -> Result<(), FontError> {
    if data.first().copied() != Some(CFF_MAJOR_VERSION) {
        return Err(FontError::Unsupported("CFF major version"));
    }
    let cff = read_fonts::tables::cff::Cff::read(data.into())?;
    if cff.names().count() != CFF_SINGLE_FONT_COUNT
        || cff.top_dicts().count() != CFF_SINGLE_FONT_COUNT
    {
        return Err(FontError::Malformed("OpenType CFF font set count"));
    }
    let dictionary = cff
        .top_dicts()
        .get(0)
        .ok_or(FontError::Malformed("CFF top dictionary"))?;
    let mut work = MAX_FONT_CFF_PROGRAM_BYTES;
    validate_cff_dictionary(data, dictionary, CffDictionaryRole::Top, &mut work)
}

const FONT_NAME_HEADER_BYTES: usize = 6;
const FONT_NAME_COUNT_OFFSET: usize = 2;
const FONT_NAME_STORAGE_OFFSET: usize = 4;
const FONT_NAME_LANGUAGE_TAG_VERSION: u16 = 1;
const FONT_NAME_RECORD_BYTES: usize = 12;
const FONT_LANGUAGE_RECORD_BYTES: usize = 4;
const FONT_NAME_LANGUAGE_TAG_BASE: u16 = 0x8000;
const FONT_NAME_WINDOWS_PLATFORM: u16 = 3;
const FONT_NAME_UNICODE_PLATFORM: u16 = 0;
const FONT_NAME_WINDOWS_SYMBOL: u16 = 0;
const FONT_NAME_WINDOWS_BMP: u16 = 1;
const FONT_NAME_WINDOWS_FULL: u16 = 10;
const FONT_NAME_UNICODE_ENCODING_MAX: u16 = 6;
const FONT_NAME_USER_PLATFORM_MIN: u16 = 240;
const FONT_NAME_USER_PLATFORM_MAX: u16 = 255;
const FONT_NAME_UTF16_UNIT_BYTES: usize = 2;
const FONT_NAME_ENCODING_OFFSET: usize = 2;
const FONT_NAME_LANGUAGE_OFFSET: usize = 4;
const FONT_NAME_ID_OFFSET: usize = 6;
const FONT_NAME_LENGTH_OFFSET: usize = 8;
const FONT_NAME_STRING_OFFSET: usize = 10;
const MAX_FONT_LANGUAGE_TAG_BYTES: usize = 256;
pub const FONT_NAME_ID_FAMILY: u16 = 1;
pub const FONT_NAME_ID_SUBFAMILY: u16 = 2;
pub const FONT_NAME_ID_TYPOGRAPHIC_FAMILY: u16 = 16;
pub const FONT_NAME_ID_TYPOGRAPHIC_SUBFAMILY: u16 = 17;

/// Naming records keep platform, encoding and language identity. None text means an unsupported
/// legacy encoding; unknown version-1 language-tag references are never selected as a known locale.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FontNameLanguage {
    Platform(u16),
    Tag(String),
    UnknownTag(u16),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FontNameRecord {
    pub platform: u16,
    pub encoding: u16,
    pub language: FontNameLanguage,
    pub name_id: u16,
    pub text: Option<String>,
}

impl Font {
    /// Read only the bounded container inventory. This does not validate each
    /// face or admit its outline format. Standalone sfnt data has one face.
    pub fn face_count(bytes: &[u8]) -> Result<u32, FontError> {
        match u32_at(bytes, 0)? {
            COLLECTION_SIGNATURE => Ok(font_collection_header(bytes)?.faces),
            SFNT_VERSION | APPLE_TRUE_VERSION | POSTSCRIPT_SFNT_VERSION => {
                if bytes.len() > MAX_FONT_BYTES {
                    return Err(FontError::Capacity("font bytes"));
                }
                Ok(1)
            }
            _ => Err(FontError::Unsupported("font container")),
        }
    }

    /// Select one sfnt face (TTC/OTC); a collection face becomes independent owned sfnt bytes with
    /// rebuilt offsets/checksums. Original bytes never mutate; signatures are not authenticated.
    pub fn from_bytes_at_index(bytes: Arc<[u8]>, index: u32) -> Result<Self, FontError> {
        let faces = Self::face_count(&bytes)?;
        if index >= faces {
            return Err(FontError::InvalidFaceIndex { index, faces });
        }
        if u32_at(&bytes, 0)? != COLLECTION_SIGNATURE {
            return Self::from_bytes(bytes);
        }
        let collection = font_collection_header(&bytes)?;
        let directory_offset = usize::try_from(u32_at(
            &bytes,
            COLLECTION_HEADER_BYTES
                + usize::try_from(index).map_err(|_| FontError::Truncated)? * LONG_BYTES,
        )?)
        .map_err(|_| FontError::Truncated)?;
        let mut directory = font_directory(&bytes, directory_offset, collection.bytes)?;
        directory
            .records
            .retain(|record| record.tag != FONT_SIGNATURE_TAG);
        if !directory
            .records
            .iter()
            .any(|record| record.tag == *b"head")
        {
            return Err(FontError::MissingTable(*b"head"));
        }
        let count = directory.records.len();
        let directory_bytes = DIRECTORY_HEADER_BYTES + count * TABLE_RECORD_BYTES;
        let mut total = directory_bytes;
        for record in &directory.records {
            total = total
                .checked_add(font_aligned_length(record.table.length)?)
                .filter(|total| *total <= MAX_FONT_BYTES)
                .ok_or(FontError::Capacity("selected collection face bytes"))?;
        }
        let mut selected = vec![0; total];
        selected[..LONG_BYTES].copy_from_slice(&directory.version.to_be_bytes());
        selected[DIRECTORY_TABLE_COUNT_OFFSET..DIRECTORY_TABLE_COUNT_OFFSET + SHORT_BYTES]
            .copy_from_slice(
                &u16::try_from(count)
                    .map_err(|_| FontError::Capacity("directory tables"))?
                    .to_be_bytes(),
            );
        let selector = count.ilog2();
        let search = (1_usize << selector) * TABLE_RECORD_BYTES;
        for (field, value) in [
            (DIRECTORY_SEARCH_RANGE_OFFSET, search),
            (DIRECTORY_ENTRY_SELECTOR_OFFSET, selector as usize),
            (
                DIRECTORY_RANGE_SHIFT_OFFSET,
                count * TABLE_RECORD_BYTES - search,
            ),
        ] {
            selected[field..field + SHORT_BYTES].copy_from_slice(
                &u16::try_from(value)
                    .map_err(|_| FontError::Capacity("directory search fields"))?
                    .to_be_bytes(),
            );
        }
        let mut target = directory_bytes;
        let mut head = None;
        for (index, record) in directory.records.iter().enumerate() {
            let base = DIRECTORY_HEADER_BYTES + index * TABLE_RECORD_BYTES;
            selected[base..base + TABLE_TAG_BYTES].copy_from_slice(&record.tag);
            selected[target..target + record.table.length]
                .copy_from_slice(record.table.data(&bytes)?);
            if record.tag == *b"head" {
                if record.table.length < HEAD_BYTES {
                    return Err(FontError::Truncated);
                }
                let adjustment = target + HEAD_CHECKSUM_ADJUSTMENT_OFFSET;
                selected[adjustment..adjustment + LONG_BYTES].fill(0);
                head = Some(adjustment);
            }
            let checksum = font_checksum(&selected[target..target + record.table.length]);
            selected[base + TABLE_CHECKSUM_FIELD..base + TABLE_CHECKSUM_FIELD + LONG_BYTES]
                .copy_from_slice(&checksum.to_be_bytes());
            for (field, value) in [
                (TABLE_OFFSET_FIELD, target),
                (TABLE_LENGTH_FIELD, record.table.length),
            ] {
                selected[base + field..base + field + LONG_BYTES].copy_from_slice(
                    &u32::try_from(value)
                        .map_err(|_| FontError::Capacity("selected face table bytes"))?
                        .to_be_bytes(),
                );
            }
            target += font_aligned_length(record.table.length)?;
        }
        let head = head.ok_or(FontError::MissingTable(*b"head"))?;
        let adjustment = FONT_CHECKSUM_MAGIC.wrapping_sub(font_checksum(&selected));
        selected[head..head + LONG_BYTES].copy_from_slice(&adjustment.to_be_bytes());
        Self::from_bytes(selected.into())
    }

    /// Decode OpenType name versions 0/1 lazily; legacy encodings are unavailable. Malformed
    /// metadata affects only this accessor, not outline admission.
    pub fn name_records(&self) -> Result<Vec<FontNameRecord>, FontError> {
        let Some(table) = self.name else {
            return Ok(Vec::new());
        };
        decode_name_table(table.data(&self.bytes)?)
    }
}

// The name table body shared by admitted fonts and directory-only probes.
fn decode_name_table(data: &[u8]) -> Result<Vec<FontNameRecord>, FontError> {
    let version = u16_at(data, 0)?;
    if version > FONT_NAME_LANGUAGE_TAG_VERSION {
        return Err(FontError::Unsupported("name table version"));
    }
    let count = usize::from(u16_at(data, FONT_NAME_COUNT_OFFSET)?);
    let storage = usize::from(u16_at(data, FONT_NAME_STORAGE_OFFSET)?);
    let records_end = FONT_NAME_HEADER_BYTES + count * FONT_NAME_RECORD_BYTES;
    slice(data, 0, records_end)?;
    let language_count = if version == FONT_NAME_LANGUAGE_TAG_VERSION {
        usize::from(u16_at(data, records_end)?)
    } else {
        0
    };
    let languages_start = records_end + FONT_NAME_UTF16_UNIT_BYTES;
    let header_end = if version == FONT_NAME_LANGUAGE_TAG_VERSION {
        languages_start + language_count * FONT_LANGUAGE_RECORD_BYTES
    } else {
        records_end
    };
    slice(data, 0, header_end)?;
    if storage < header_end || storage > data.len() {
        return Err(FontError::Malformed("name storage offset"));
    }
    let mut languages = Vec::with_capacity(language_count);
    for index in 0..language_count {
        let base = languages_start + index * FONT_LANGUAGE_RECORD_BYTES;
        let length = usize::from(u16_at(data, base)?);
        let offset = storage + usize::from(u16_at(data, base + FONT_NAME_UTF16_UNIT_BYTES)?);
        let tag = decode_font_name(slice(data, offset, length)?)?;
        if tag.is_empty()
            || tag.len() > MAX_FONT_LANGUAGE_TAG_BYTES
            || !tag
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            || tag.starts_with('-')
            || tag.ends_with('-')
            || tag.contains("--")
        {
            return Err(FontError::Malformed("name language tag"));
        }
        languages.push(tag);
    }
    let mut records = Vec::with_capacity(count);
    for index in 0..count {
        let base = FONT_NAME_HEADER_BYTES + index * FONT_NAME_RECORD_BYTES;
        let platform = u16_at(data, base)?;
        let encoding = u16_at(data, base + FONT_NAME_ENCODING_OFFSET)?;
        let language = u16_at(data, base + FONT_NAME_LANGUAGE_OFFSET)?;
        if version == 0
            && language >= FONT_NAME_LANGUAGE_TAG_BASE
            && !(FONT_NAME_USER_PLATFORM_MIN..=FONT_NAME_USER_PLATFORM_MAX).contains(&platform)
        {
            return Err(FontError::Malformed("version-0 name language ID"));
        }
        let name_id = u16_at(data, base + FONT_NAME_ID_OFFSET)?;
        let length = usize::from(u16_at(data, base + FONT_NAME_LENGTH_OFFSET)?);
        let offset = storage + usize::from(u16_at(data, base + FONT_NAME_STRING_OFFSET)?);
        let bytes = slice(data, offset, length)?;
        let language = if language >= FONT_NAME_LANGUAGE_TAG_BASE
            && version == FONT_NAME_LANGUAGE_TAG_VERSION
        {
            if let Some(tag) = languages.get(usize::from(language - FONT_NAME_LANGUAGE_TAG_BASE)) {
                FontNameLanguage::Tag(tag.clone())
            } else {
                FontNameLanguage::UnknownTag(language)
            }
        } else {
            FontNameLanguage::Platform(language)
        };
        let unicode = platform == FONT_NAME_UNICODE_PLATFORM
            && encoding <= FONT_NAME_UNICODE_ENCODING_MAX
            || platform == FONT_NAME_WINDOWS_PLATFORM
                && matches!(
                    encoding,
                    FONT_NAME_WINDOWS_SYMBOL | FONT_NAME_WINDOWS_BMP | FONT_NAME_WINDOWS_FULL
                );
        records.push(FontNameRecord {
            platform,
            encoding,
            language,
            name_id,
            text: if unicode {
                Some(decode_font_name(bytes)?)
            } else {
                None
            },
        });
    }
    Ok(records)
}

/// Bounds on one probed name or cmap table; installed faces keep theirs far smaller.
const MAX_FONT_PROBE_NAME_BYTES: usize = 1024 * 1024;
const MAX_FONT_PROBE_CMAP_BYTES: usize = 16 * 1024 * 1024;
const OS2_WEIGHT_CLASS_OFFSET: usize = 4;
const OS2_WIDTH_CLASS_OFFSET: usize = 6;
const OS2_SELECTION_OFFSET: usize = 62;
const OS2_SELECTION_PREFIX_BYTES: usize = OS2_SELECTION_OFFSET + SHORT_BYTES;
/// Tables of variable fonts, which Font::from_bytes refuses.
const FONT_VARIATION_TABLES: [[u8; 4]; 2] = [*b"fvar", *b"CFF2"];

/// One face's names and OS2 style fields (None when absent or short) read without admitting
/// outlines, so catalogs can index installed files; variable marks fvar or CFF2 data.
#[derive(Clone, Debug)]
pub struct FontFaceProbe {
    pub index: u32,
    pub names: Vec<FontNameRecord>,
    pub weight_class: Option<u16>,
    pub width_class: Option<u16>,
    pub selection: Option<u16>,
    pub variable: bool,
    /// The face carries colour glyph tables (CBDT/CBLC, sbix or COLR with CPAL).
    pub color: bool,
}

impl FontFaceProbe {
    /// Probe every face of a standalone or collection file through positioned reads. A failed
    /// read is Truncated; unknown signatures, bad counts and malformed name tables refuse.
    pub fn read_all<R: std::io::Read + std::io::Seek>(
        reader: &mut R,
    ) -> Result<Vec<Self>, FontError> {
        let header = read_exact_at(reader, 0, COLLECTION_HEADER_BYTES)?;
        if u32_at(&header, 0)? != COLLECTION_SIGNATURE {
            return Ok(vec![Self::read_face(reader, 0, 0)?]);
        }
        let faces = u32_at(&header, COLLECTION_FACE_COUNT_OFFSET)?;
        if faces == 0 || faces > MAX_FONT_COLLECTION_FACES {
            return Err(FontError::Capacity("font collection faces"));
        }
        let count = usize::try_from(faces).map_err(|_| FontError::Truncated)?;
        let offsets = read_exact_at(reader, COLLECTION_HEADER_BYTES as u64, count * LONG_BYTES)?;
        (0..faces)
            .zip(offsets.chunks_exact(LONG_BYTES))
            .map(|(index, offset)| Self::read_face(reader, index, u64::from(u32_at(offset, 0)?)))
            .collect()
    }

    fn read_face<R: std::io::Read + std::io::Seek>(
        reader: &mut R,
        index: u32,
        start: u64,
    ) -> Result<Self, FontError> {
        let mut probe = Self {
            index,
            names: Vec::new(),
            weight_class: None,
            width_class: None,
            selection: None,
            variable: false,
            color: false,
        };
        let tables = probed_tables(reader, start)?;
        let has = |wanted: &[u8; 4]| tables.iter().any(|(tag, _, _)| tag == wanted);
        probe.color = has(b"CBDT") && has(b"CBLC") || has(b"sbix") || has(b"COLR") && has(b"CPAL");
        for (tag, offset, length) in tables {
            probe.variable |= FONT_VARIATION_TABLES.contains(&tag);
            if &tag == b"name" {
                if length > MAX_FONT_PROBE_NAME_BYTES {
                    return Err(FontError::Capacity("probed name table"));
                }
                probe.names = decode_name_table(&read_exact_at(reader, offset, length)?)?;
            } else if &tag == b"OS/2" {
                let data = read_exact_at(reader, offset, length.min(OS2_SELECTION_PREFIX_BYTES))?;
                probe.weight_class = u16_at(&data, OS2_WEIGHT_CLASS_OFFSET).ok();
                probe.width_class = u16_at(&data, OS2_WIDTH_CLASS_OFFSET).ok();
                probe.selection = u16_at(&data, OS2_SELECTION_OFFSET).ok();
            }
        }
        Ok(probe)
    }

    /// The Unicode coverage of face index of a standalone or collection file, read through
    /// positioned reads of its directory, maxp and cmap only; the cmap must admit as Font does.
    pub fn read_coverage<R: std::io::Read + std::io::Seek>(
        reader: &mut R,
        index: u32,
    ) -> Result<FontCoverage, FontError> {
        let header = read_exact_at(reader, 0, COLLECTION_HEADER_BYTES)?;
        let start = if u32_at(&header, 0)? == COLLECTION_SIGNATURE {
            if index >= u32_at(&header, COLLECTION_FACE_COUNT_OFFSET)? {
                return Err(FontError::Capacity("font collection faces"));
            }
            let position = COLLECTION_HEADER_BYTES as u64 + u64::from(index) * LONG_BYTES as u64;
            u64::from(u32_at(&read_exact_at(reader, position, LONG_BYTES)?, 0)?)
        } else {
            0
        };
        let tables = probed_tables(reader, start)?;
        let find = |wanted: &[u8; 4]| {
            tables
                .iter()
                .find(|(tag, _, _)| tag == wanted)
                .map(|(_, offset, length)| (*offset, *length))
                .ok_or(FontError::MissingTable(*wanted))
        };
        let (maxp, _) = find(b"maxp")?;
        let glyph_count = u16_at(
            &read_exact_at(reader, maxp, POSTSCRIPT_MAXP_BYTES)?,
            MAXP_GLYPH_COUNT_OFFSET,
        )?;
        let (cmap, length) = find(b"cmap")?;
        if length > MAX_FONT_PROBE_CMAP_BYTES {
            return Err(FontError::Capacity("probed cmap table"));
        }
        let data = read_exact_at(reader, cmap, length)?;
        let selected = select_cmap(&data, Table { offset: 0, length }, glyph_count)?;
        FontCoverage::from_cmap(&data, selected)
    }
}

// One face's table records (tag, file offset, length) through positioned reads.
fn probed_tables<R: std::io::Read + std::io::Seek>(
    reader: &mut R,
    start: u64,
) -> Result<Vec<([u8; 4], u64, usize)>, FontError> {
    let header = read_exact_at(reader, start, DIRECTORY_HEADER_BYTES)?;
    if !matches!(
        u32_at(&header, 0)?,
        SFNT_VERSION | APPLE_TRUE_VERSION | POSTSCRIPT_SFNT_VERSION
    ) {
        return Err(FontError::Unsupported("non-static OpenType sfnt/container"));
    }
    let count = usize::from(u16_at(&header, DIRECTORY_TABLE_COUNT_OFFSET)?);
    if count == 0 || count > MAX_FONT_TABLES {
        return Err(FontError::Capacity("directory tables"));
    }
    let records = read_exact_at(
        reader,
        start + DIRECTORY_HEADER_BYTES as u64,
        count * TABLE_RECORD_BYTES,
    )?;
    records
        .chunks_exact(TABLE_RECORD_BYTES)
        .map(|record| {
            let tag = [record[0], record[1], record[2], record[3]];
            let offset = u64::from(u32_at(record, TABLE_OFFSET_FIELD)?);
            let length = usize::try_from(u32_at(record, TABLE_LENGTH_FIELD)?)
                .map_err(|_| FontError::Truncated)?;
            Ok((tag, offset, length))
        })
        .collect()
}

/// The scalars one face maps to a glyph other than notdef, as sorted disjoint inclusive ranges:
/// the per-face charset fontconfig keeps to pick the fallback face of each character.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FontCoverage {
    ranges: Vec<[u32; 2]>,
}

impl FontCoverage {
    pub fn contains(&self, character: char) -> bool {
        let code = u32::from(character);
        let index = self.ranges.partition_point(|range| range[1] < code);
        self.ranges.get(index).is_some_and(|range| range[0] <= code)
    }

    /// Number of covered scalars.
    pub fn len(&self) -> usize {
        self.ranges
            .iter()
            .map(|range| (range[1] - range[0]) as usize + 1)
            .sum()
    }

    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    // Appends codes in ascending order, joining a code adjacent to the last range.
    fn push(&mut self, first: u32, last: u32) {
        match self.ranges.last_mut() {
            Some(range) if range[1].checked_add(1) == Some(first) => range[1] = last,
            _ => self.ranges.push([first, last]),
        }
    }

    // Format 4 maps each code of a segment through its delta or glyph array, as the lookup does;
    // the final 0xFFFF sentinel maps nothing. Format 12 groups map consecutive glyphs.
    fn from_cmap(bytes: &[u8], cmap: Cmap) -> Result<Self, FontError> {
        let mut coverage = Self::default();
        match cmap {
            Cmap::Four { table, segments } => {
                let data = table.data(bytes)?;
                let array = |row: usize, index: usize| {
                    u16_at(
                        data,
                        CMAP4_ARRAY_PREFIX_BYTES
                            + segments * row * SHORT_BYTES
                            + index * SHORT_BYTES,
                    )
                };
                for index in 0..segments.saturating_sub(1) {
                    let end = u16_at(data, CMAP4_HEADER_BYTES + index * SHORT_BYTES)?;
                    let (start, delta) = (array(1, index)?, array(2, index)?);
                    let range_position =
                        CMAP4_ARRAY_PREFIX_BYTES + segments * 3 * SHORT_BYTES + index * SHORT_BYTES;
                    let range = usize::from(u16_at(data, range_position)?);
                    if range == 0 {
                        // A delta segment maps every code but the one whose sum wraps to zero.
                        let zero = 0u16.wrapping_sub(delta);
                        let (first, last) = (u32::from(start), u32::from(end));
                        if (start..=end).contains(&zero) {
                            if zero > start {
                                coverage.push(first, u32::from(zero) - 1);
                            }
                            if zero < end {
                                coverage.push(u32::from(zero) + 1, last);
                            }
                        } else {
                            coverage.push(first, last);
                        }
                        continue;
                    }
                    for code in start..=end {
                        let offset =
                            range_position + range + usize::from(code - start) * SHORT_BYTES;
                        let glyph = u16_at(data, offset)?;
                        if glyph != 0 && glyph.wrapping_add(delta) != 0 {
                            coverage.push(u32::from(code), u32::from(code));
                        }
                    }
                }
            }
            Cmap::Twelve { table, groups } => {
                let data = table.data(bytes)?;
                for index in 0..groups {
                    let base = CMAP12_HEADER_BYTES + index * CMAP12_GROUP_BYTES;
                    let start = u32_at(data, base)?;
                    let end = u32_at(data, base + LONG_BYTES)?;
                    let first = if u32_at(data, base + 2 * LONG_BYTES)? == 0 {
                        start + 1
                    } else {
                        start
                    };
                    if first <= end {
                        coverage.push(first, end);
                    }
                }
            }
        }
        Ok(coverage)
    }
}

fn read_exact_at<R: std::io::Read + std::io::Seek>(
    reader: &mut R,
    offset: u64,
    length: usize,
) -> Result<Vec<u8>, FontError> {
    reader
        .seek(std::io::SeekFrom::Start(offset))
        .map_err(|_| FontError::Truncated)?;
    let mut bytes = vec![0; length];
    reader
        .read_exact(&mut bytes)
        .map_err(|_| FontError::Truncated)?;
    Ok(bytes)
}

fn decode_font_name(data: &[u8]) -> Result<String, FontError> {
    if data.len() % FONT_NAME_UTF16_UNIT_BYTES != 0 {
        return Err(FontError::Malformed("name UTF-16 length"));
    }
    char::decode_utf16(
        data.chunks_exact(FONT_NAME_UTF16_UNIT_BYTES)
            .map(|unit| u16::from_be_bytes([unit[0], unit[1]])),
    )
    .collect::<Result<String, _>>()
    .map_err(|_| FontError::Malformed("name UTF-16 surrogate"))
}

/// Immutable owned static OpenType font, safe to share without mutable parser state.
pub struct Font {
    // Process-unique face identity for caches keyed by glyph.
    id: u64,
    bytes: Arc<[u8]>,
    outlines: FontOutlines,
    hmtx: Table,
    kern: Option<Table>,
    gdef: Option<Table>,
    post: Option<Table>,
    os2: Option<Table>,
    name: Option<Table>,
    cmap: Cmap,
    variation_cmap: Option<VariationCmap>,
    glyph_count: u16,
    metric_count: u16,
    units_per_em: u16,
    metrics: FontMetrics,
    capabilities: FontCapabilities,
    // HarfRust attaches parsed layout tables to this handle. Keep them
    // with the immutable face, independent of each run's size and script.
    pub(crate) shaping_face: OnceLock<Option<harfrust::Font>>,
    hint_zones: OnceLock<FontHintZones>,
    color: FontColorTables,
    color_bitmaps: ColorBitmapCache,
}

type ColorBitmapCache =
    std::sync::Mutex<std::collections::HashMap<(u16, u16), Option<Arc<ColorGlyphBitmap>>>>;

impl fmt::Debug for Font {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Font")
            .field("byte_count", &self.bytes.len())
            .field("glyph_count", &self.glyph_count)
            .field("units_per_em", &self.units_per_em)
            .field("metrics", &self.metrics)
            .field("capabilities", &self.capabilities)
            .finish()
    }
}

impl Font {
    /// Validate owned sfnt bytes, cmap, metrics and loca/CFF inventory; decode lazily. Invalid UVS
    /// rejects the font; checksums unchecked; collections, CFF2, WOFF unsupported here.
    pub fn from_bytes(bytes: Arc<[u8]>) -> Result<Self, FontError> {
        if bytes.len() > MAX_FONT_BYTES {
            return Err(FontError::Capacity("font bytes"));
        }
        let directory = font_directory(&bytes, 0, 0)?;
        let postscript = directory.version == POSTSCRIPT_SFNT_VERSION;
        let records = directory.records;
        let find = |tag| {
            records
                .iter()
                .find(|record| record.tag == tag)
                .map(|record| record.table)
        };
        for tag in [*b"CFF2", *b"fvar", *b"gvar", *b"HVAR", *b"MVAR", *b"VARC"] {
            if find(tag).is_some() {
                return Err(FontError::Unsupported("CFF2 or variable-font data"));
            }
        }
        if !postscript && find(*b"CFF ").is_some() {
            return Err(FontError::Malformed("CFF outlines require OTTO sfnt"));
        }
        let required = |tag| find(tag).ok_or(FontError::MissingTable(tag));
        let head = required(*b"head")?.data(&bytes)?;
        slice(head, 0, HEAD_BYTES)?;
        if u32_at(head, 0)? != SFNT_VERSION
            || u32_at(head, HEAD_MAGIC_OFFSET)? != HEAD_MAGIC
            || i16_at(head, HEAD_GLYPH_FORMAT_OFFSET)? != 0
        {
            return Err(FontError::Malformed("head version/magic/glyph format"));
        }
        let units_per_em = u16_at(head, HEAD_UNITS_OFFSET)?;
        if !(MIN_UNITS_PER_EM..=MAX_UNITS_PER_EM).contains(&units_per_em) {
            return Err(FontError::Malformed("unitsPerEm"));
        }
        let long_loca = match i16_at(head, HEAD_LOCA_FORMAT_OFFSET)? {
            0 => false,
            1 => true,
            _ => return Err(FontError::Unsupported("loca format")),
        };
        let maxp = required(*b"maxp")?.data(&bytes)?;
        slice(
            maxp,
            0,
            if postscript {
                POSTSCRIPT_MAXP_BYTES
            } else {
                MAXP_BYTES
            },
        )?;
        let maxp_version = if postscript {
            POSTSCRIPT_MAXP_VERSION
        } else {
            SFNT_VERSION
        };
        if u32_at(maxp, 0)? != maxp_version {
            return Err(FontError::Unsupported("maxp version"));
        }
        let glyph_count = u16_at(maxp, MAXP_GLYPH_COUNT_OFFSET)?;
        if glyph_count == 0 {
            return Err(FontError::Malformed("zero glyph count"));
        }
        let hhea = required(*b"hhea")?.data(&bytes)?;
        slice(hhea, 0, HHEA_BYTES)?;
        if u32_at(hhea, 0)? != SFNT_VERSION || i16_at(hhea, HHEA_METRIC_FORMAT_OFFSET)? != 0 {
            return Err(FontError::Unsupported("hhea version/metric format"));
        }
        let metric_count = u16_at(hhea, HHEA_METRIC_COUNT_OFFSET)?;
        if metric_count == 0 || metric_count > glyph_count {
            return Err(FontError::Malformed("hmtx metric count"));
        }
        let metrics = FontMetrics {
            ascent: i16_at(hhea, HHEA_ASCENT_OFFSET)?,
            descent: i16_at(hhea, HHEA_DESCENT_OFFSET)?,
            line_gap: i16_at(hhea, HHEA_LINE_GAP_OFFSET)?,
        };
        let hmtx = required(*b"hmtx")?;
        let hmtx_bytes = usize::from(metric_count) * HORIZONTAL_METRIC_BYTES
            + usize::from(glyph_count - metric_count) * SHORT_BYTES;
        slice(hmtx.data(&bytes)?, 0, hmtx_bytes)?;
        let bitmap_only = !postscript
            && find(*b"glyf").is_none()
            && find(*b"loca").is_none()
            && (find(*b"CBDT").is_some() && find(*b"CBLC").is_some() || find(*b"sbix").is_some());
        let outlines = if bitmap_only {
            FontOutlines::Bitmap
        } else if postscript {
            if long_loca || find(*b"glyf").is_some() || find(*b"loca").is_some() {
                return Err(FontError::Malformed("CFF and glyf outline directory"));
            }
            let table = required(*b"CFF ")?;
            validate_cff_metadata(table.data(&bytes)?)?;
            let cff = CffFontRef::new_cff(table.data(&bytes)?, 0, Some(i32::from(units_per_em)))?;
            if cff.num_glyphs() != u32::from(glyph_count) {
                return Err(FontError::Malformed("CFF and maxp glyph counts"));
            }
            FontOutlines::Cff(table)
        } else {
            let glyf = required(*b"glyf")?;
            let loca = required(*b"loca")?;
            let loca_data = loca.data(&bytes)?;
            let loca_stride = if long_loca { LONG_BYTES } else { SHORT_BYTES };
            slice(loca_data, 0, (usize::from(glyph_count) + 1) * loca_stride)?;
            let mut previous = 0usize;
            for index in 0..=usize::from(glyph_count) {
                let offset = loca_offset(loca_data, long_loca, index)?;
                if index == 0 && offset != 0 {
                    return Err(FontError::Malformed("first loca offset"));
                }
                if offset < previous || offset > glyf.length {
                    return Err(FontError::Malformed("loca range/order"));
                }
                if offset - previous > MAX_FONT_GLYPH_BYTES {
                    return Err(FontError::Capacity("glyph byte range"));
                }
                previous = offset;
            }
            FontOutlines::TrueType {
                glyf,
                loca,
                long_loca,
            }
        };
        let cmap = select_cmap(&bytes, required(*b"cmap")?, glyph_count)?;
        let variation_cmap = select_variation_cmap(&bytes, required(*b"cmap")?, glyph_count)?;
        let capabilities = FontCapabilities {
            has_layout_tables: [*b"GSUB", *b"GPOS", *b"kern"]
                .iter()
                .any(|tag| find(*tag).is_some()),
            has_color_tables: [
                *b"COLR", *b"CPAL", *b"CBDT", *b"CBLC", *b"sbix", *b"SVG ", *b"EBDT", *b"EBLC",
            ]
            .iter()
            .any(|tag| find(*tag).is_some()),
            has_hinting_tables: [*b"fpgm", *b"prep", *b"cvt "]
                .iter()
                .any(|tag| find(*tag).is_some()),
        };
        let kern = find(*b"kern");
        let gdef = find(*b"GDEF");
        let post = find(*b"post");
        let os2 = find(*b"OS/2");
        let name = find(*b"name");
        let color = FontColorTables {
            colr: find(*b"COLR"),
            cpal: find(*b"CPAL"),
            cbdt: find(*b"CBDT"),
            cblc: find(*b"CBLC"),
            sbix: find(*b"sbix"),
        };
        static NEXT_FONT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Ok(Self {
            id: NEXT_FONT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            bytes,
            outlines,
            hmtx,
            kern,
            gdef,
            post,
            os2,
            name,
            cmap,
            variation_cmap,
            glyph_count,
            metric_count,
            units_per_em,
            metrics,
            capabilities,
            shaping_face: OnceLock::new(),
            hint_zones: OnceLock::new(),
            color,
            color_bitmaps: ColorBitmapCache::default(),
        })
    }

    pub const fn units_per_em(&self) -> u16 {
        self.units_per_em
    }

    pub const fn metrics(&self) -> FontMetrics {
        self.metrics
    }

    /// Read static post underline metrics without allocation. Absent post returns None; a truncated
    /// header or unsupported version errors. Glyph names are not validated.
    pub fn underline_metrics(&self) -> Result<Option<FontUnderlineMetrics>, FontError> {
        let Some(table) = self.post else {
            return Ok(None);
        };
        let data = table.data(&self.bytes)?;
        slice(data, 0, POST_HEADER_BYTES)?;
        match u32_at(data, 0)? {
            POST_VERSION_ONE
            | POST_VERSION_TWO
            | POST_VERSION_TWO_AND_HALF
            | POST_VERSION_THREE => {}
            _ => return Err(FontError::Unsupported("post underline header version")),
        }
        Ok(Some(FontUnderlineMetrics {
            position: i16_at(data, POST_UNDERLINE_POSITION_OFFSET)?,
            thickness: i16_at(data, POST_UNDERLINE_THICKNESS_OFFSET)?,
        }))
    }

    /// Read top-edge/thickness from the common OS2 prefix (versions 0-5). Absent data returns None;
    /// a short or unknown prefix refuses. Other OS2 fields are not validated.
    pub fn strikethrough_metrics(&self) -> Result<Option<FontStrikethroughMetrics>, FontError> {
        let Some(table) = self.os2 else {
            return Ok(None);
        };
        let data = table.data(&self.bytes)?;
        slice(data, 0, OS2_STRIKETHROUGH_PREFIX_BYTES)?;
        if u16_at(data, 0)? > OS2_LAST_SUPPORTED_METRICS_VERSION {
            return Err(FontError::Unsupported("OS2 strikethrough metrics version"));
        }
        Ok(Some(FontUnderlineMetrics {
            position: i16_at(data, OS2_STRIKETHROUGH_POSITION_OFFSET)?,
            thickness: i16_at(data, OS2_STRIKETHROUGH_THICKNESS_OFFSET)?,
        }))
    }

    /// Alignment zones measured once and cached; unreadable reference glyphs or OS2 heights
    /// leave the affected zone absent instead of failing text preparation.
    pub fn hint_zones(&self) -> FontHintZones {
        *self.hint_zones.get_or_init(|| self.measure_hint_zones())
    }

    fn measure_hint_zones(&self) -> FontHintZones {
        let extent = |character: char, top: bool| -> Option<f64> {
            let glyph = self.glyph_for_char(character).ok()??;
            let bounds = self.glyph_outline(glyph).ok()?.path().curve_bounds()?;
            Some(if top {
                bounds.maximum().y()
            } else {
                bounds.minimum().y()
            })
        };
        let declared = self.os2_heights().ok().flatten();
        let zone = |declared: Option<i16>, flat: char, round: char| {
            let reference = declared
                .filter(|height| *height > 0)
                .map(f64::from)
                .or_else(|| extent(flat, true))?;
            let overshoot = extent(round, true).map_or(0.0, |top| (top - reference).max(0.0));
            Some(FontHintZone {
                reference,
                overshoot,
            })
        };
        FontHintZones {
            baseline: FontHintZone {
                reference: 0.0,
                overshoot: extent(HINT_ROUND_LOWERCASE, false)
                    .map_or(0.0, |bottom| bottom.min(0.0)),
            },
            x_height: zone(
                declared.map(|heights| heights[0]),
                HINT_FLAT_LOWERCASE,
                HINT_ROUND_LOWERCASE,
            ),
            cap_height: zone(
                declared.map(|heights| heights[1]),
                HINT_FLAT_CAPITAL,
                HINT_ROUND_CAPITAL,
            ),
        }
    }

    // OS2 sxHeight and sCapHeight, present from table version 2.
    fn os2_heights(&self) -> Result<Option<[i16; 2]>, FontError> {
        let Some(table) = self.os2 else {
            return Ok(None);
        };
        let data = table.data(&self.bytes)?;
        if u16_at(data, 0)? < OS2_HEIGHTS_VERSION || data.len() < OS2_HEIGHTS_BYTES {
            return Ok(None);
        }
        Ok(Some([
            i16_at(data, OS2_X_HEIGHT_OFFSET)?,
            i16_at(data, OS2_CAP_HEIGHT_OFFSET)?,
        ]))
    }

    /// Read total numeric glyph count; glyph zero is the missing-glyph outline.
    pub const fn glyph_count(&self) -> u16 {
        self.glyph_count
    }

    pub const fn capabilities(&self) -> FontCapabilities {
        self.capabilities
    }

    /// Borrow the already directory-bounded legacy table for the separate parser.
    pub(crate) fn kerning_bytes(&self) -> Result<Option<&[u8]>, FontError> {
        self.kern.map(|table| table.data(&self.bytes)).transpose()
    }

    /// Share the exact immutable validated source with internal shaping adapters.
    pub(crate) fn source_bytes(&self) -> Arc<[u8]> {
        self.bytes.clone()
    }

    /// Every scalar the preferred cmap maps to a glyph other than notdef.
    pub fn coverage(&self) -> Result<FontCoverage, FontError> {
        FontCoverage::from_cmap(&self.bytes, self.cmap)
    }

    /// Map a scalar via the preferred validated cmap (full Unicode 12, then BMP 4); the first
    /// record wins ties and glyph zero returns None. No selector, fallback or shaping.
    pub fn glyph_for_char(&self, character: char) -> Result<Option<GlyphId>, FontError> {
        let code = u32::from(character);
        let value = match self.cmap {
            Cmap::Four { table, segments } => {
                cmap4_lookup(table.data(&self.bytes)?, segments, code)?
            }
            Cmap::Twelve { table, groups } => {
                cmap12_lookup(table.data(&self.bytes)?, groups, code)?
            }
        };
        if value >= u32::from(self.glyph_count) {
            return Err(FontError::InvalidGlyph);
        }
        Ok((value != 0).then_some(GlyphId::new(value as u16)))
    }

    /// Map a static Unicode variation sequence: default UVS uses the ordinary cmap, nondefault the
    /// font-local ID. Absent entries return None; non-selector input rejects.
    pub fn glyph_for_variation(
        &self,
        character: char,
        selector: char,
    ) -> Result<Option<GlyphId>, FontError> {
        let selector = u32::from(selector);
        if !is_variation_selector(selector) {
            return Err(FontError::Unsupported("non-variation-selector input"));
        }
        let Some(cmap) = self.variation_cmap else {
            return Ok(None);
        };
        let data = cmap.table.data(&self.bytes)?;
        let mut low = 0usize;
        let mut high = cmap.selectors;
        while low < high {
            let middle = low + (high - low) / 2;
            if u24_at(data, CMAP14_HEADER_BYTES + middle * CMAP14_SELECTOR_BYTES)? < selector {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        if low == cmap.selectors {
            return Ok(None);
        }
        let record = CMAP14_HEADER_BYTES + low * CMAP14_SELECTOR_BYTES;
        if u24_at(data, record)? != selector {
            return Ok(None);
        }
        let records_end = CMAP14_HEADER_BYTES + cmap.selectors * CMAP14_SELECTOR_BYTES;
        let defaults = variation_array(
            data,
            u32_at(data, record + CMAP14_DEFAULT_OFFSET)?,
            records_end,
            CMAP14_RANGE_BYTES,
        )?;
        let nondefaults = variation_array(
            data,
            u32_at(data, record + CMAP14_NONDEFAULT_OFFSET)?,
            records_end,
            CMAP14_MAPPING_BYTES,
        )?;
        let code = u32::from(character);
        if let Some(glyph) = nondefaults
            .map(|array| variation_mapping(data, array, code))
            .transpose()?
            .flatten()
        {
            return Ok((glyph != 0).then_some(GlyphId::new(glyph)));
        }
        if defaults
            .map(|array| variation_default_contains(data, array, code))
            .transpose()?
            .unwrap_or(false)
        {
            return self.glyph_for_char(character);
        }
        Ok(None)
    }

    /// Read raw hmtx advance/bearing. Trailing bearings reuse the last long advance.
    /// Component USE_MY_METRICS/phantom-point hinting is not resolved by this API.
    pub fn glyph_metrics(&self, glyph: GlyphId) -> Result<GlyphMetrics, FontError> {
        self.check_glyph(glyph)?;
        let bytes = self.hmtx.data(&self.bytes)?;
        let id = usize::from(glyph.value());
        let long_count = usize::from(self.metric_count);
        let long_index = id.min(long_count - 1);
        let advance_width = u16_at(bytes, long_index * HORIZONTAL_METRIC_BYTES)?;
        let bearing = if id < long_count {
            id * HORIZONTAL_METRIC_BYTES + SHORT_BYTES
        } else {
            long_count * HORIZONTAL_METRIC_BYTES + (id - long_count) * SHORT_BYTES
        };
        Ok(GlyphMetrics {
            advance_width,
            left_side_bearing: i16_at(bytes, bearing)?,
        })
    }

    /// Read only checked declared glyf header bounds: empty loca range returns None, inverted or
    /// truncated bounds reject. No outline is decoded; CFF returns None.
    pub fn glyph_declared_bounds(
        &self,
        glyph: GlyphId,
    ) -> Result<Option<GlyphDeclaredBounds>, FontError> {
        self.check_glyph(glyph)?;
        match self.outlines {
            FontOutlines::TrueType { .. } => glyph_bounds(self.glyph_data(glyph)?),
            FontOutlines::Cff(_) | FontOutlines::Bitmap => Ok(None),
        }
    }

    /// Decode an unhinted outline atomically, keeping TrueType composite order and numbered
    /// attachments (phantom ones refuse). Unscaled design units; CFF1 work is bounded.
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// OS2 usWeightClass (400 regular, 700 bold); None without the table.
    pub(crate) fn weight_class(&self) -> Option<u16> {
        let data = self.os2?.data(&self.bytes).ok()?;
        u16_at(data, OS2_WEIGHT_CLASS_OFFSET).ok()
    }

    pub fn glyph_outline(&self, glyph: GlyphId) -> Result<GlyphOutline, FontError> {
        self.check_glyph(glyph)?;
        if let FontOutlines::Cff(table) = self.outlines {
            let mut work = MAX_FONT_CFF_PROGRAM_BYTES;
            return self.cff_outline(glyph, table, &mut work);
        }
        let mut work = OutlineWork::default();
        if matches!(self.outlines, FontOutlines::Bitmap) {
            return Ok(GlyphOutline {
                glyph,
                metrics: self.glyph_metrics(glyph)?,
                declared_bounds: None,
                path: work.path()?,
            });
        }
        let declared_bounds = glyph_bounds(self.glyph_data(glyph)?)?;
        self.decode(glyph, Affine::identity(), &mut work)?;
        Ok(GlyphOutline {
            glyph,
            metrics: self.glyph_metrics(glyph)?,
            declared_bounds,
            path: work.path()?,
        })
    }

    fn cff_outline(
        &self,
        glyph: GlyphId,
        table: Table,
        work: &mut usize,
    ) -> Result<GlyphOutline, FontError> {
        let data = table.data(&self.bytes)?;
        let cff = CffFontRef::new_cff(data, 0, Some(i32::from(self.units_per_em)))?;
        let engine_glyph = read_fonts::types::GlyphId::new(u32::from(glyph.value()));
        let subfont = cff.subfont(
            cff.subfont_index(engine_glyph)
                .ok_or(FontError::Malformed("CFF FDSelect glyph"))?,
            &[],
        )?;
        let local_subrs = if subfont.subrs_offset() == 0 {
            CffIndex::Empty
        } else {
            CffIndex::new(
                data.get(
                    usize::try_from(subfont.subrs_offset()).map_err(|_| FontError::Truncated)?..,
                )
                .ok_or(FontError::Truncated)?,
                false,
            )?
        };
        let charstrings = cff.charstrings();
        let global_subrs = cff.global_subrs();
        let program = charstrings
            .get(usize::from(glyph.value()))
            .ok_or(FontError::Malformed("CFF charstring index"))?;
        let limit = (*work).min(MAX_FONT_CFF_PROGRAM_BYTES);
        let context = FontCffContext {
            source: (data, charstrings, global_subrs, &local_subrs),
            global: global_subrs.clone(),
            local: local_subrs.clone(),
            remaining: Cell::new(limit),
            exhausted: Cell::new(false),
        };
        if context.charge(program.len()).is_err() {
            return Err(FontError::Capacity("CFF charstring work"));
        }
        let mut pen = FontCffPen {
            builder: PathBuilder::new(),
            points: 0,
            contours: 0,
            failure: None,
        };
        let evaluation = {
            let mut filter = NopFilterSink::new(&mut pen);
            let mut transform = TransformSink::new(&mut filter, cff.transform(&subfont, None));
            cff_charstring::evaluate(&context, None, program, &mut transform)
        };
        *work -= limit - context.remaining.get();
        if let Some(error) = pen.failure {
            return Err(error);
        }
        if context.exhausted.get() {
            return Err(FontError::Capacity("CFF charstring work"));
        }
        evaluation?;
        Ok(GlyphOutline {
            glyph,
            metrics: self.glyph_metrics(glyph)?,
            declared_bounds: None,
            path: pen.builder.snapshot(),
        })
    }

    pub(crate) fn glyph_shaping_extents(
        &self,
        glyph: GlyphId,
        work: &mut usize,
    ) -> Result<Option<[i32; 4]>, FontError> {
        self.check_glyph(glyph)?;
        match self.outlines {
            FontOutlines::TrueType { .. } => Ok(self.glyph_declared_bounds(glyph)?.map(|bounds| {
                [
                    i32::from(bounds.x_min),
                    i32::from(bounds.y_max),
                    i32::from(bounds.x_max) - i32::from(bounds.x_min),
                    i32::from(bounds.y_min) - i32::from(bounds.y_max),
                ]
            })),
            FontOutlines::Bitmap => Ok(None),
            FontOutlines::Cff(table) => {
                let outline = self.cff_outline(glyph, table, work)?;
                let Some(bounds) = outline.control_bounds() else {
                    return Ok(Some([0; 4]));
                };
                // HarfRust's unit-scale metric adapter rounds the four control
                // corners through f32 before forming the signed extent sizes.
                let left = (bounds.minimum().x() as f32).floor();
                let top = (bounds.maximum().y() as f32).floor();
                let right = (bounds.maximum().x() as f32).ceil();
                let bottom = (bounds.minimum().y() as f32).ceil();
                let integer = |value: f64| {
                    if !value.is_finite()
                        || value < f64::from(i32::MIN)
                        || value > f64::from(i32::MAX)
                    {
                        Err(FontError::CoordinateLimit)
                    } else {
                        Ok(value as i32)
                    }
                };
                Ok(Some([
                    integer(f64::from(left))?,
                    integer(f64::from(top))?,
                    integer(f64::from(right) - f64::from(left))?,
                    integer(f64::from(bottom) - f64::from(top))?,
                ]))
            }
        }
    }

    fn check_glyph(&self, glyph: GlyphId) -> Result<(), FontError> {
        if glyph.value() >= self.glyph_count {
            return Err(FontError::InvalidGlyph);
        }
        Ok(())
    }

    fn glyph_data(&self, glyph: GlyphId) -> Result<&[u8], FontError> {
        self.check_glyph(glyph)?;
        let FontOutlines::TrueType {
            glyf,
            loca,
            long_loca,
        } = self.outlines
        else {
            return Err(FontError::Unsupported(
                "glyf data requested from a CFF or bitmap font",
            ));
        };
        let loca = loca.data(&self.bytes)?;
        let start = loca_offset(loca, long_loca, usize::from(glyph.value()))?;
        let end = loca_offset(loca, long_loca, usize::from(glyph.value()) + 1)?;
        slice(glyf.data(&self.bytes)?, start, end - start)
    }

    fn decode(
        &self,
        glyph: GlyphId,
        transform: Affine,
        work: &mut OutlineWork,
    ) -> Result<(), FontError> {
        if work.stack.contains(&glyph) {
            return Err(FontError::CompositeCycle);
        }
        if work.stack.len() > MAX_FONT_COMPONENT_DEPTH {
            return Err(FontError::Capacity("component depth"));
        }
        work.stack.push(glyph);
        let result = (|| {
            let bytes = self.glyph_data(glyph)?;
            if bytes.is_empty() {
                return Ok(());
            }
            slice(bytes, 0, GLYPH_HEADER_BYTES)?;
            glyph_bounds(bytes)?;
            let contours = i16_at(bytes, 0)?;
            if contours >= 0 {
                self.decode_simple(bytes, contours as usize, transform, work)
            } else if contours == COMPOSITE_CONTOUR_MARKER {
                self.decode_composite(bytes, transform, work)
            } else {
                Err(FontError::Unsupported("negative composite contour marker"))
            }
        })();
        work.stack.pop();
        result
    }

    fn decode_simple(
        &self,
        bytes: &[u8],
        contours: usize,
        transform: Affine,
        work: &mut OutlineWork,
    ) -> Result<(), FontError> {
        if contours == 0 {
            // A zero-contour glyph can carry instructions for phantom points.
            // Header-only is valid; otherwise validate and skip its byte program.
            if bytes.len() != GLYPH_HEADER_BYTES {
                let mut reader = Reader::new(bytes, GLYPH_HEADER_BYTES);
                let instructions = usize::from(reader.u16()?);
                reader.skip(instructions)?;
            }
            return Ok(());
        }
        if contours > MAX_FONT_GLYPH_CONTOURS - work.contour_ends.len() {
            return Err(FontError::Capacity("outline contours"));
        }
        let mut reader = Reader::new(bytes, GLYPH_HEADER_BYTES);
        let mut ends = Vec::with_capacity(contours);
        for _ in 0..contours {
            let end = usize::from(reader.u16()?);
            if ends.last().is_some_and(|previous| *previous >= end) {
                return Err(FontError::Malformed("contour end points"));
            }
            ends.push(end);
        }
        let count = ends[contours - 1] + 1;
        if count > MAX_FONT_GLYPH_POINTS - work.points.len() {
            return Err(FontError::Capacity("outline points"));
        }
        let instructions = usize::from(reader.u16()?);
        reader.skip(instructions)?;
        let mut flags = Vec::with_capacity(count);
        while flags.len() < count {
            let flag = reader.u8()?;
            if flag & RESERVED_SIMPLE_FLAG != 0 {
                return Err(FontError::Malformed("reserved simple flag"));
            }
            let repeat = if flag & REPEAT != 0 {
                usize::from(reader.u8()?)
            } else {
                0
            };
            if repeat + 1 > count - flags.len() {
                return Err(FontError::Malformed("flag repeat count"));
            }
            for _ in 0..=repeat {
                flags.push(flag);
            }
        }
        let mut points = Vec::with_capacity(count);
        let mut coordinate = 0i32;
        for flag in &flags {
            coordinate = coordinate
                .checked_add(coordinate_delta(
                    &mut reader,
                    *flag,
                    X_SHORT,
                    X_SAME_OR_POSITIVE,
                )?)
                .ok_or(FontError::CoordinateLimit)?;
            if i16::try_from(coordinate).is_err() {
                return Err(FontError::Malformed("simple x coordinate range"));
            }
            points.push(GlyphPoint {
                x: f64::from(coordinate),
                y: 0.0,
                on_curve: flag & ON_CURVE != 0,
            });
        }
        coordinate = 0;
        for (point, flag) in points.iter_mut().zip(&flags) {
            coordinate = coordinate
                .checked_add(coordinate_delta(
                    &mut reader,
                    *flag,
                    Y_SHORT,
                    Y_SAME_OR_POSITIVE,
                )?)
                .ok_or(FontError::CoordinateLimit)?;
            if i16::try_from(coordinate).is_err() {
                return Err(FontError::Malformed("simple y coordinate range"));
            }
            point.y = f64::from(coordinate);
        }
        let base = work.points.len();
        for point in points {
            let transformed = transform.point(point)?;
            work.points.push(GlyphPoint {
                x: transformed.x(),
                y: transformed.y(),
                on_curve: point.on_curve,
            });
        }
        work.contour_ends
            .extend(ends.into_iter().map(|end| base + end + 1));
        Ok(())
    }

    fn decode_composite(
        &self,
        bytes: &[u8],
        parent: Affine,
        work: &mut OutlineWork,
    ) -> Result<(), FontError> {
        let mut reader = Reader::new(bytes, GLYPH_HEADER_BYTES);
        let mut has_instructions = false;
        let parent_base = work.points.len();
        let mut first_component = true;
        loop {
            if work.components >= MAX_FONT_COMPONENTS {
                return Err(FontError::Capacity("components"));
            }
            work.components += 1;
            let flags = reader.u16()?;
            let glyph = GlyphId::new(reader.u16()?);
            self.check_glyph(glyph)?;
            if flags & COMPONENT_RESERVED != 0 {
                return Err(FontError::Malformed("reserved composite flags"));
            }
            let arguments = ComponentArguments::read(&mut reader, flags)?;
            if first_component && matches!(arguments, ComponentArguments::Points { .. }) {
                return Err(FontError::Malformed(
                    "first component must use XY arguments",
                ));
            }
            first_component = false;
            if (flags & COMPONENT_TRANSFORMS).count_ones() > 1 {
                return Err(FontError::Malformed("multiple component transforms"));
            }
            let mut child = Affine::identity();
            if flags & COMPONENT_SCALE != 0 {
                child.a = reader.fixed()?;
                child.d = child.a;
            } else if flags & COMPONENT_XY_SCALE != 0 {
                child.a = reader.fixed()?;
                child.d = reader.fixed()?;
            } else if flags & COMPONENT_MATRIX != 0 {
                child.a = reader.fixed()?;
                child.b = reader.fixed()?;
                child.c = reader.fixed()?;
                child.d = reader.fixed()?;
            }
            if let ComponentArguments::Offset { x, y } = arguments {
                let scaled = flags & COMPONENT_SCALED_OFFSET != 0;
                let unscaled = flags & COMPONENT_UNSCALED_OFFSET != 0;
                if scaled && unscaled {
                    return Err(FontError::Malformed("conflicting component offsets"));
                }
                // The OpenType legacy default is unscaled; grid fitting belongs to a hinted
                // operation.
                if scaled {
                    child.x = child.a * x + child.c * y;
                    child.y = child.b * x + child.d * y;
                } else {
                    child.x = x;
                    child.y = y;
                }
            }
            has_instructions |= flags & COMPONENT_INSTRUCTIONS != 0;
            let child_base = work.points.len();
            self.decode(glyph, parent.compose(child)?, work)?;
            if let ComponentArguments::Points { parent, child } = arguments {
                // Numbering is local to this composite and child before renumbering; the parent
                // anchor must precede this component.
                let parent = work.points[parent_base..child_base]
                    .get(parent)
                    .copied()
                    .ok_or(FontError::Unsupported(
                        "composite parent phantom/missing point",
                    ))?;
                let child =
                    work.points[child_base..]
                        .get(child)
                        .copied()
                        .ok_or(FontError::Unsupported(
                            "composite child phantom/missing point",
                        ))?;
                let translation = Affine {
                    x: parent.x - child.x,
                    y: parent.y - child.y,
                    ..Affine::identity()
                };
                for point in &mut work.points[child_base..] {
                    let shifted = translation.point(*point)?;
                    point.x = shifted.x();
                    point.y = shifted.y();
                }
            }
            if flags & COMPONENT_MORE == 0 {
                break;
            }
        }
        if has_instructions {
            let instructions = usize::from(reader.u16()?);
            reader.skip(instructions)?;
        }
        Ok(())
    }
}

/// One owned quadratic/cubic outline, baseline origin and positive y upward.
#[derive(Debug)]
pub struct GlyphOutline {
    glyph: GlyphId,
    metrics: GlyphMetrics,
    declared_bounds: Option<GlyphDeclaredBounds>,
    path: PathSnapshot,
}

impl GlyphOutline {
    pub const fn glyph(&self) -> GlyphId {
        self.glyph
    }

    pub fn path(&self) -> &PathSnapshot {
        &self.path
    }

    pub fn into_path(self) -> PathSnapshot {
        self.path
    }

    pub const fn metrics(&self) -> GlyphMetrics {
        self.metrics
    }

    /// Read the declared root header bounds; empty loca ranges have None.
    pub const fn declared_bounds(&self) -> Option<GlyphDeclaredBounds> {
        self.declared_bounds
    }

    /// Compute conservative bounds from actual transformed controls and endpoints.
    pub fn control_bounds(&self) -> Option<PathBounds> {
        self.path.control_bounds()
    }
}

// The context boundary charges every expanded program before entry, bounding subroutine DAGs and
// recursion depth; checked bias arithmetic rejects hostile operands before lookup.
struct FontCffContext<'a, C> {
    source: C,
    global: CffIndex<'a>,
    local: CffIndex<'a>,
    remaining: Cell<usize>,
    exhausted: Cell<bool>,
}

impl<'a, C> FontCffContext<'a, C> {
    fn charge(&self, bytes: usize) -> Result<(), CffError> {
        let Some(remaining) = self.remaining.get().checked_sub(bytes.max(1)) else {
            self.exhausted.set(true);
            return Err(CffError::Malformed);
        };
        self.remaining.set(remaining);
        Ok(())
    }

    fn subroutine(&self, table: &CffIndex<'a>, index: i32) -> Result<&'a [u8], CffError> {
        let index = index
            .checked_add(table.subr_bias())
            .and_then(|index| usize::try_from(index).ok())
            .ok_or(CffError::Malformed)?;
        let program = table.get(index).ok_or(CffError::Malformed)?;
        self.charge(program.len())?;
        Ok(program)
    }
}

impl<C: CharstringContext> CharstringContext for FontCffContext<'_, C> {
    fn kind(&self) -> CharstringKind {
        self.source.kind()
    }

    fn seac_components(&self, base: i32, accent: i32) -> Result<[&[u8]; 2], CffError> {
        let components = self.source.seac_components(base, accent)?;
        for program in components {
            self.charge(program.len())?;
        }
        Ok(components)
    }

    fn global_subr(&self, index: i32) -> Result<&[u8], CffError> {
        self.subroutine(&self.global, index)
    }

    fn subr(&self, index: i32) -> Result<&[u8], CffError> {
        self.subroutine(&self.local, index)
    }

    fn weight_vector(&self) -> &[read_fonts::types::Fixed] {
        self.source.weight_vector()
    }
}

struct FontCffPen {
    builder: PathBuilder,
    points: usize,
    contours: usize,
    failure: Option<FontError>,
}

impl FontCffPen {
    fn point(
        x: read_fonts::types::Fixed,
        y: read_fonts::types::Fixed,
    ) -> Result<PathPoint, FontError> {
        let x = x.to_f64();
        let y = y.to_f64();
        if !x.is_finite()
            || !y.is_finite()
            || x.abs() > MAX_FONT_OUTLINE_COORDINATE
            || y.abs() > MAX_FONT_OUTLINE_COORDINATE
        {
            return Err(FontError::CoordinateLimit);
        }
        Ok(PathPoint::new(x, y)?)
    }

    fn push(&mut self, points: usize, contours: usize, command: Result<PathCommand, FontError>) {
        if self.failure.is_some() {
            return;
        }
        let result = (|| {
            self.points = self
                .points
                .checked_add(points)
                .filter(|points| *points <= MAX_FONT_GLYPH_POINTS)
                .ok_or(FontError::Capacity("CFF outline points"))?;
            self.contours = self
                .contours
                .checked_add(contours)
                .filter(|contours| *contours <= MAX_FONT_GLYPH_CONTOURS)
                .ok_or(FontError::Capacity("CFF outline contours"))?;
            self.builder.push(command?)?;
            Ok(())
        })();
        if let Err(error) = result {
            self.failure = Some(error);
        }
    }
}

impl cff_charstring::CommandSink for FontCffPen {
    fn move_to(&mut self, x: read_fonts::types::Fixed, y: read_fonts::types::Fixed) {
        self.push(1, 0, Self::point(x, y).map(PathCommand::Move));
    }

    fn line_to(&mut self, x: read_fonts::types::Fixed, y: read_fonts::types::Fixed) {
        self.push(1, 0, Self::point(x, y).map(PathCommand::Line));
    }

    fn curve_to(
        &mut self,
        cx0: read_fonts::types::Fixed,
        cy0: read_fonts::types::Fixed,
        cx1: read_fonts::types::Fixed,
        cy1: read_fonts::types::Fixed,
        x: read_fonts::types::Fixed,
        y: read_fonts::types::Fixed,
    ) {
        let command = (|| {
            Ok(PathCommand::Cubic {
                control_one: Self::point(cx0, cy0)?,
                control_two: Self::point(cx1, cy1)?,
                end: Self::point(x, y)?,
            })
        })();
        self.push(3, 0, command);
    }

    fn close(&mut self) {
        self.push(0, 1, Ok(PathCommand::Close));
    }
}

// Contour ends are exclusive indices into the original numbered controls, kept through
// composite attachment; paths are emitted once. CFF uses a separate atomic pen.
#[derive(Default)]
struct OutlineWork {
    points: Vec<GlyphPoint>,
    contour_ends: Vec<usize>,
    stack: Vec<GlyphId>,
    components: usize,
}

impl OutlineWork {
    fn path(&self) -> Result<PathSnapshot, FontError> {
        let mut builder = PathBuilder::new();
        let mut first = 0;
        for end in &self.contour_ends {
            emit_contour(&self.points[first..*end], Affine::identity(), &mut builder)?;
            first = *end;
        }
        Ok(builder.snapshot())
    }
}

#[derive(Clone, Copy)]
enum ComponentArguments {
    Offset { x: f64, y: f64 },
    Points { parent: usize, child: usize },
}

impl ComponentArguments {
    fn read(reader: &mut Reader<'_>, flags: u16) -> Result<Self, FontError> {
        let words = flags & COMPONENT_WORD_ARGS != 0;
        Ok(if flags & COMPONENT_XY_ARGS != 0 {
            let (x, y) = if words {
                (f64::from(reader.i16()?), f64::from(reader.i16()?))
            } else {
                (f64::from(reader.i8()?), f64::from(reader.i8()?))
            };
            Self::Offset { x, y }
        } else {
            let (parent, child) = if words {
                (usize::from(reader.u16()?), usize::from(reader.u16()?))
            } else {
                (usize::from(reader.u8()?), usize::from(reader.u8()?))
            };
            Self::Points { parent, child }
        })
    }
}

#[derive(Clone, Copy)]
struct GlyphPoint {
    x: f64,
    y: f64,
    on_curve: bool,
}

impl GlyphPoint {
    fn midpoint(self, other: Self) -> Self {
        Self {
            x: (self.x + other.x) * 0.5,
            y: (self.y + other.y) * 0.5,
            on_curve: true,
        }
    }
}

#[derive(Clone, Copy)]
struct Affine {
    a: f64,
    b: f64,
    c: f64,
    d: f64,
    x: f64,
    y: f64,
}

impl Affine {
    fn identity() -> Self {
        Self {
            a: 1.0,
            b: 0.0,
            c: 0.0,
            d: 1.0,
            x: 0.0,
            y: 0.0,
        }
    }

    fn compose(self, child: Self) -> Result<Self, FontError> {
        let result = Self {
            a: self.a * child.a + self.c * child.b,
            b: self.b * child.a + self.d * child.b,
            c: self.a * child.c + self.c * child.d,
            d: self.b * child.c + self.d * child.d,
            x: self.a * child.x + self.c * child.y + self.x,
            y: self.b * child.x + self.d * child.y + self.y,
        };
        if [result.a, result.b, result.c, result.d, result.x, result.y]
            .iter()
            .any(|value| !value.is_finite())
        {
            return Err(FontError::CoordinateLimit);
        }
        Ok(result)
    }

    fn point(self, point: GlyphPoint) -> Result<PathPoint, FontError> {
        let x = self.a * point.x + self.c * point.y + self.x;
        let y = self.b * point.x + self.d * point.y + self.y;
        if !x.is_finite()
            || !y.is_finite()
            || x.abs() > MAX_FONT_OUTLINE_COORDINATE
            || y.abs() > MAX_FONT_OUTLINE_COORDINATE
        {
            return Err(FontError::CoordinateLimit);
        }
        Ok(PathPoint::new(x, y)?)
    }
}

fn emit_contour(
    points: &[GlyphPoint],
    transform: Affine,
    builder: &mut PathBuilder,
) -> Result<(), FontError> {
    let first = points[0];
    let last = points[points.len() - 1];
    let (origin, begin, count) = if first.on_curve {
        (first, 1, points.len() - 1)
    } else if last.on_curve {
        (last, 0, points.len() - 1)
    } else {
        (last.midpoint(first), 0, points.len())
    };
    let start = transform.point(origin)?;
    builder.push(PathCommand::Move(start))?;
    let mut pending: Option<GlyphPoint> = None;
    for point in &points[begin..begin + count] {
        if point.on_curve {
            if let Some(control) = pending.take() {
                builder.push(PathCommand::Quadratic {
                    control: transform.point(control)?,
                    end: transform.point(*point)?,
                })?;
            } else {
                builder.push(PathCommand::Line(transform.point(*point)?))?;
            }
        } else {
            if let Some(control) = pending {
                builder.push(PathCommand::Quadratic {
                    control: transform.point(control)?,
                    end: transform.point(control.midpoint(*point))?,
                })?;
            }
            pending = Some(*point);
        }
    }
    if let Some(control) = pending {
        builder.push(PathCommand::Quadratic {
            control: transform.point(control)?,
            end: start,
        })?;
    }
    builder.push(PathCommand::Close)?;
    Ok(())
}

fn glyph_bounds(bytes: &[u8]) -> Result<Option<GlyphDeclaredBounds>, FontError> {
    if bytes.is_empty() {
        return Ok(None);
    }
    slice(bytes, 0, GLYPH_HEADER_BYTES)?;
    let bounds = GlyphDeclaredBounds {
        x_min: i16_at(bytes, GLYPH_BOUNDS_OFFSET)?,
        y_min: i16_at(bytes, GLYPH_BOUNDS_OFFSET + SHORT_BYTES)?,
        x_max: i16_at(bytes, GLYPH_BOUNDS_OFFSET + 2 * SHORT_BYTES)?,
        y_max: i16_at(bytes, GLYPH_BOUNDS_OFFSET + 3 * SHORT_BYTES)?,
    };
    if bounds.x_min > bounds.x_max || bounds.y_min > bounds.y_max {
        return Err(FontError::Malformed("glyph header bounds"));
    }
    Ok(Some(bounds))
}

fn coordinate_delta(
    reader: &mut Reader<'_>,
    flag: u8,
    short: u8,
    same: u8,
) -> Result<i32, FontError> {
    if flag & short != 0 {
        let value = i32::from(reader.u8()?);
        Ok(if flag & same != 0 { value } else { -value })
    } else if flag & same != 0 {
        Ok(0)
    } else {
        Ok(i32::from(reader.i16()?))
    }
}

fn loca_offset(bytes: &[u8], long: bool, index: usize) -> Result<usize, FontError> {
    if long {
        usize::try_from(u32_at(bytes, index * LONG_BYTES)?).map_err(|_| FontError::Truncated)
    } else {
        Ok(usize::from(u16_at(bytes, index * SHORT_BYTES)?) * SHORT_BYTES)
    }
}

fn select_cmap(bytes: &[u8], table: Table, glyph_count: u16) -> Result<Cmap, FontError> {
    let data = table.data(bytes)?;
    if u16_at(data, 0)? != 0 {
        return Err(FontError::Unsupported("cmap version"));
    }
    let records = usize::from(u16_at(data, SHORT_BYTES)?);
    if records > MAX_FONT_CMAP_RECORDS {
        return Err(FontError::Capacity("cmap encoding records"));
    }
    let records_end = CMAP_HEADER_BYTES + records * CMAP_RECORD_BYTES;
    slice(data, 0, records_end)?;
    let mut selected = None;
    let mut selected_rank = 0u8;
    for index in 0..records {
        let base = CMAP_HEADER_BYTES + index * CMAP_RECORD_BYTES;
        let platform = u16_at(data, base)?;
        let encoding = u16_at(data, base + SHORT_BYTES)?;
        let offset =
            usize::try_from(u32_at(data, base + LONG_BYTES)?).map_err(|_| FontError::Truncated)?;
        if offset < records_end {
            return Err(FontError::Malformed("cmap subtable offset"));
        }
        let format = u16_at(data, offset)?;
        let rank = match (platform, encoding, format) {
            (WINDOWS_PLATFORM, WINDOWS_FULL_ENCODING, CMAP_FORMAT_TWELVE) => 4,
            (UNICODE_PLATFORM, _, CMAP_FORMAT_TWELVE) => 3,
            (WINDOWS_PLATFORM, WINDOWS_BMP_ENCODING, CMAP_FORMAT_FOUR) => 2,
            (UNICODE_PLATFORM, _, CMAP_FORMAT_FOUR) => 1,
            _ => 0,
        };
        if rank > selected_rank {
            selected = Some((offset, format));
            selected_rank = rank;
        }
    }
    let (offset, format) =
        selected.ok_or(FontError::Unsupported("Unicode cmap format 4/12 absent"))?;
    let available = slice(data, offset, data.len() - offset)?;
    let length = if format == CMAP_FORMAT_FOUR {
        usize::from(u16_at(available, SHORT_BYTES)?)
    } else {
        usize::try_from(u32_at(available, LONG_BYTES)?).map_err(|_| FontError::Truncated)?
    };
    // A declared subtable must fit its enclosing cmap, not merely the whole
    // font allocation; adjacent sfnt tables are never accepted as cmap bytes.
    slice(available, 0, length)?;
    let subtable = Table {
        offset: table.offset + offset,
        length,
    };
    let data = subtable.data(bytes)?;
    if format == CMAP_FORMAT_FOUR {
        let segments_x2 = usize::from(u16_at(data, CMAP4_COUNT_OFFSET)?);
        if segments_x2 == 0 || segments_x2 % 2 != 0 {
            return Err(FontError::Malformed("cmap4 segment count"));
        }
        let segments = segments_x2 / 2;
        if segments > MAX_FONT_CMAP_SEGMENTS {
            return Err(FontError::Capacity("cmap4 segments"));
        }
        let arrays_end = CMAP4_ARRAY_PREFIX_BYTES + segments * CMAP4_ARRAY_BYTES_PER_SEGMENT;
        slice(data, 0, arrays_end)?;
        if u16_at(data, CMAP4_HEADER_BYTES + segments * SHORT_BYTES)? != 0 {
            return Err(FontError::Malformed("cmap4 reserved pad"));
        }
        let mut previous = None;
        for index in 0..segments {
            let end = u16_at(data, CMAP4_HEADER_BYTES + index * SHORT_BYTES)?;
            let start = u16_at(
                data,
                CMAP4_ARRAY_PREFIX_BYTES + segments * SHORT_BYTES + index * SHORT_BYTES,
            )?;
            if start > end || previous.is_some_and(|previous| start <= previous) {
                return Err(FontError::Malformed("cmap4 segment order"));
            }
            let range_position =
                CMAP4_ARRAY_PREFIX_BYTES + segments * 3 * SHORT_BYTES + index * SHORT_BYTES;
            let range = usize::from(u16_at(data, range_position)?);
            if range != 0 {
                let first = range_position + range;
                let last = first + usize::from(end - start) * SHORT_BYTES;
                if range % SHORT_BYTES != 0 || first < arrays_end {
                    return Err(FontError::Malformed("cmap4 glyph array offset"));
                }
                slice(data, last, SHORT_BYTES)?;
            }
            if index == segments - 1 && (start != BMP_MAX || end != BMP_MAX) {
                return Err(FontError::Malformed("cmap4 sentinel"));
            }
            previous = Some(end);
        }
        Ok(Cmap::Four {
            table: subtable,
            segments,
        })
    } else {
        slice(data, 0, CMAP12_HEADER_BYTES)?;
        if u16_at(data, SHORT_BYTES)? != 0 {
            return Err(FontError::Malformed("cmap12 reserved field"));
        }
        let groups = usize::try_from(u32_at(data, CMAP12_HEADER_BYTES - LONG_BYTES)?)
            .map_err(|_| FontError::Truncated)?;
        if groups > MAX_FONT_CMAP_GROUPS {
            return Err(FontError::Capacity("cmap12 groups"));
        }
        slice(data, CMAP12_HEADER_BYTES, groups * CMAP12_GROUP_BYTES)?;
        let mut previous = None;
        for index in 0..groups {
            let base = CMAP12_HEADER_BYTES + index * CMAP12_GROUP_BYTES;
            let start = u32_at(data, base)?;
            let end = u32_at(data, base + LONG_BYTES)?;
            let glyph = u32_at(data, base + 2 * LONG_BYTES)?;
            if start > end
                || end > UNICODE_MAX
                || previous.is_some_and(|previous| start <= previous)
            {
                return Err(FontError::Malformed("cmap12 group order/range"));
            }
            let last_glyph = glyph
                .checked_add(end - start)
                .ok_or(FontError::InvalidGlyph)?;
            if last_glyph >= u32::from(glyph_count) {
                return Err(FontError::InvalidGlyph);
            }
            previous = Some(end);
        }
        Ok(Cmap::Twelve {
            table: subtable,
            groups,
        })
    }
}

#[derive(Clone, Copy)]
struct VariationArray {
    offset: usize,
    count: usize,
}

fn is_variation_selector(code: u32) -> bool {
    (MONGOLIAN_SELECTOR_START..=MONGOLIAN_SELECTOR_END).contains(&code)
        || code == MONGOLIAN_SELECTOR_FOUR
        || (BMP_SELECTOR_START..=BMP_SELECTOR_END).contains(&code)
        || (SUPPLEMENTARY_SELECTOR_START..=SUPPLEMENTARY_SELECTOR_END).contains(&code)
}

fn unicode_scalar_range(start: u32, end: u32) -> bool {
    start <= end && end <= UNICODE_MAX && (end < SURROGATE_START || start > SURROGATE_END)
}

fn variation_array(
    data: &[u8],
    offset: u32,
    records_end: usize,
    stride: usize,
) -> Result<Option<VariationArray>, FontError> {
    if offset == 0 {
        return Ok(None);
    }
    let offset = usize::try_from(offset).map_err(|_| FontError::Truncated)?;
    if offset < records_end {
        return Err(FontError::Malformed(
            "cmap14 array offset into header/records",
        ));
    }
    let count = usize::try_from(u32_at(data, offset)?).map_err(|_| FontError::Truncated)?;
    if count > MAX_FONT_CMAP_UVS_ENTRIES {
        return Err(FontError::Capacity("cmap14 array entries"));
    }
    let entries = offset.checked_add(LONG_BYTES).ok_or(FontError::Truncated)?;
    let length = count.checked_mul(stride).ok_or(FontError::Truncated)?;
    slice(data, entries, length)?;
    Ok(Some(VariationArray {
        offset: entries,
        count,
    }))
}

fn variation_range(
    data: &[u8],
    array: VariationArray,
    index: usize,
) -> Result<(u32, u32), FontError> {
    let offset = array.offset + index * CMAP14_RANGE_BYTES;
    let start = u24_at(data, offset)?;
    let additional = u32::from(slice(data, offset + UINT24_BYTES, 1)?[0]);
    Ok((
        start,
        start
            .checked_add(additional)
            .ok_or(FontError::Malformed("cmap14 range end"))?,
    ))
}

fn select_variation_cmap(
    bytes: &[u8],
    table: Table,
    glyph_count: u16,
) -> Result<Option<VariationCmap>, FontError> {
    let data = table.data(bytes)?;
    let count = usize::from(u16_at(data, SHORT_BYTES)?);
    if count > MAX_FONT_CMAP_RECORDS {
        return Err(FontError::Capacity("cmap encoding records"));
    }
    let records_end = CMAP_HEADER_BYTES + count * CMAP_RECORD_BYTES;
    slice(data, 0, records_end)?;
    let mut selected = None;
    for index in 0..count {
        let record = CMAP_HEADER_BYTES + index * CMAP_RECORD_BYTES;
        let platform = u16_at(data, record)?;
        let encoding = u16_at(data, record + SHORT_BYTES)?;
        let offset = usize::try_from(u32_at(data, record + LONG_BYTES)?)
            .map_err(|_| FontError::Truncated)?;
        if offset < records_end {
            return Err(FontError::Malformed("cmap subtable offset"));
        }
        let format = u16_at(data, offset)?;
        let is_uvs = platform == UNICODE_PLATFORM && encoding == UNICODE_VARIATION_ENCODING;
        if format == CMAP_FORMAT_FOURTEEN && !is_uvs {
            return Err(FontError::Malformed("cmap14 platform/encoding"));
        }
        if !is_uvs {
            continue;
        }
        if format != CMAP_FORMAT_FOURTEEN {
            return Err(FontError::Unsupported(
                "Unicode variation encoding requires cmap14",
            ));
        }
        if selected.is_some() {
            return Err(FontError::Malformed("duplicate cmap14 encoding record"));
        }
        selected = Some(offset);
    }
    let Some(offset) = selected else {
        return Ok(None);
    };
    let available = slice(data, offset, data.len() - offset)?;
    let length = usize::try_from(u32_at(available, CMAP14_LENGTH_OFFSET)?)
        .map_err(|_| FontError::Truncated)?;
    let subtable = slice(available, 0, length)?;
    slice(subtable, 0, CMAP14_HEADER_BYTES)?;
    let selectors = usize::try_from(u32_at(subtable, CMAP14_COUNT_OFFSET)?)
        .map_err(|_| FontError::Truncated)?;
    if selectors > MAX_FONT_CMAP_UVS_SELECTORS {
        return Err(FontError::Capacity("cmap14 selectors"));
    }
    let records_end = CMAP14_HEADER_BYTES + selectors * CMAP14_SELECTOR_BYTES;
    slice(subtable, 0, records_end)?;
    let mut previous_selector = None;
    let mut visited = 0usize;
    for index in 0..selectors {
        let record = CMAP14_HEADER_BYTES + index * CMAP14_SELECTOR_BYTES;
        let selector = u24_at(subtable, record)?;
        if !is_variation_selector(selector)
            || previous_selector.is_some_and(|previous| previous >= selector)
        {
            return Err(FontError::Malformed("cmap14 selector value/order"));
        }
        previous_selector = Some(selector);
        let defaults = variation_array(
            subtable,
            u32_at(subtable, record + CMAP14_DEFAULT_OFFSET)?,
            records_end,
            CMAP14_RANGE_BYTES,
        )?;
        let nondefaults = variation_array(
            subtable,
            u32_at(subtable, record + CMAP14_NONDEFAULT_OFFSET)?,
            records_end,
            CMAP14_MAPPING_BYTES,
        )?;
        let entries = defaults
            .map_or(0, |array| array.count)
            .checked_add(nondefaults.map_or(0, |array| array.count))
            .ok_or(FontError::Capacity("cmap14 aggregate entries"))?;
        visited = visited
            .checked_add(entries)
            .ok_or(FontError::Capacity("cmap14 aggregate entries"))?;
        if visited > MAX_FONT_CMAP_UVS_ENTRIES {
            return Err(FontError::Capacity("cmap14 aggregate entries"));
        }
        if let Some(array) = defaults {
            let mut previous_end = None;
            for range in 0..array.count {
                let (start, end) = variation_range(subtable, array, range)?;
                if !unicode_scalar_range(start, end)
                    || previous_end.is_some_and(|previous| start <= previous)
                {
                    return Err(FontError::Malformed("cmap14 default range/order"));
                }
                previous_end = Some(end);
            }
        }
        if let Some(array) = nondefaults {
            let mut previous_code = None;
            let mut default_index = 0usize;
            for mapping in 0..array.count {
                let entry = array.offset + mapping * CMAP14_MAPPING_BYTES;
                let code = u24_at(subtable, entry)?;
                let glyph = u16_at(subtable, entry + UINT24_BYTES)?;
                if !unicode_scalar_range(code, code)
                    || previous_code.is_some_and(|previous| code <= previous)
                {
                    return Err(FontError::Malformed("cmap14 nondefault value/order"));
                }
                if glyph >= glyph_count {
                    return Err(FontError::InvalidGlyph);
                }
                previous_code = Some(code);
                if let Some(defaults) = defaults {
                    while default_index < defaults.count {
                        let (start, end) = variation_range(subtable, defaults, default_index)?;
                        if code > end {
                            default_index += 1;
                        } else {
                            if code >= start {
                                return Err(FontError::Malformed(
                                    "cmap14 default/nondefault overlap",
                                ));
                            }
                            break;
                        }
                    }
                }
            }
        }
    }
    Ok(Some(VariationCmap {
        table: Table {
            offset: table.offset + offset,
            length,
        },
        selectors,
    }))
}

fn variation_default_contains(
    data: &[u8],
    array: VariationArray,
    code: u32,
) -> Result<bool, FontError> {
    let mut low = 0usize;
    let mut high = array.count;
    while low < high {
        let middle = low + (high - low) / 2;
        if variation_range(data, array, middle)?.1 < code {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    if low == array.count {
        return Ok(false);
    }
    Ok(variation_range(data, array, low)?.0 <= code)
}

fn variation_mapping(
    data: &[u8],
    array: VariationArray,
    code: u32,
) -> Result<Option<u16>, FontError> {
    let mut low = 0usize;
    let mut high = array.count;
    while low < high {
        let middle = low + (high - low) / 2;
        if u24_at(data, array.offset + middle * CMAP14_MAPPING_BYTES)? < code {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    if low == array.count {
        return Ok(None);
    }
    let entry = array.offset + low * CMAP14_MAPPING_BYTES;
    if u24_at(data, entry)? != code {
        return Ok(None);
    }
    Ok(Some(u16_at(data, entry + UINT24_BYTES)?))
}

fn cmap4_lookup(data: &[u8], segments: usize, code: u32) -> Result<u32, FontError> {
    if code > u32::from(BMP_MAX) {
        return Ok(0);
    }
    let code = code as u16;
    let mut low = 0usize;
    let mut high = segments;
    while low < high {
        let middle = low + (high - low) / 2;
        if u16_at(data, CMAP4_HEADER_BYTES + middle * SHORT_BYTES)? < code {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    if low == segments {
        return Ok(0);
    }
    let start = u16_at(
        data,
        CMAP4_ARRAY_PREFIX_BYTES + segments * SHORT_BYTES + low * SHORT_BYTES,
    )?;
    if code < start {
        return Ok(0);
    }
    let delta = u16_at(
        data,
        CMAP4_ARRAY_PREFIX_BYTES + segments * 2 * SHORT_BYTES + low * SHORT_BYTES,
    )?;
    let range_position = CMAP4_ARRAY_PREFIX_BYTES + segments * 3 * SHORT_BYTES + low * SHORT_BYTES;
    let range = usize::from(u16_at(data, range_position)?);
    let glyph = if range == 0 {
        code
    } else {
        u16_at(
            data,
            range_position + range + usize::from(code - start) * SHORT_BYTES,
        )?
    };
    if range != 0 && glyph == 0 {
        return Ok(0);
    }
    Ok(u32::from(glyph.wrapping_add(delta)))
}

fn cmap12_lookup(data: &[u8], groups: usize, code: u32) -> Result<u32, FontError> {
    let mut low = 0usize;
    let mut high = groups;
    while low < high {
        let middle = low + (high - low) / 2;
        let end = u32_at(
            data,
            CMAP12_HEADER_BYTES + middle * CMAP12_GROUP_BYTES + LONG_BYTES,
        )?;
        if end < code {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    if low == groups {
        return Ok(0);
    }
    let base = CMAP12_HEADER_BYTES + low * CMAP12_GROUP_BYTES;
    let start = u32_at(data, base)?;
    if code < start {
        return Ok(0);
    }
    u32_at(data, base + 2 * LONG_BYTES)?
        .checked_add(code - start)
        .ok_or(FontError::InvalidGlyph)
}

fn slice(bytes: &[u8], offset: usize, length: usize) -> Result<&[u8], FontError> {
    let end = offset.checked_add(length).ok_or(FontError::Truncated)?;
    bytes.get(offset..end).ok_or(FontError::Truncated)
}

fn u16_at(bytes: &[u8], offset: usize) -> Result<u16, FontError> {
    let data = slice(bytes, offset, SHORT_BYTES)?;
    Ok(u16::from_be_bytes([data[0], data[1]]))
}

fn u24_at(bytes: &[u8], offset: usize) -> Result<u32, FontError> {
    let data = slice(bytes, offset, UINT24_BYTES)?;
    Ok(u32::from_be_bytes([0, data[0], data[1], data[2]]))
}

fn i16_at(bytes: &[u8], offset: usize) -> Result<i16, FontError> {
    Ok(u16_at(bytes, offset)? as i16)
}

fn u32_at(bytes: &[u8], offset: usize) -> Result<u32, FontError> {
    let data = slice(bytes, offset, LONG_BYTES)?;
    Ok(u32::from_be_bytes([data[0], data[1], data[2], data[3]]))
}

struct Reader<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8], position: usize) -> Self {
        Self { bytes, position }
    }

    fn skip(&mut self, length: usize) -> Result<(), FontError> {
        slice(self.bytes, self.position, length)?;
        self.position += length;
        Ok(())
    }

    fn u8(&mut self) -> Result<u8, FontError> {
        let value = slice(self.bytes, self.position, 1)?[0];
        self.position += 1;
        Ok(value)
    }

    fn i8(&mut self) -> Result<i8, FontError> {
        Ok(self.u8()? as i8)
    }

    fn u16(&mut self) -> Result<u16, FontError> {
        let value = u16_at(self.bytes, self.position)?;
        self.position += SHORT_BYTES;
        Ok(value)
    }

    fn i16(&mut self) -> Result<i16, FontError> {
        Ok(self.u16()? as i16)
    }

    fn fixed(&mut self) -> Result<f64, FontError> {
        Ok(f64::from(self.i16()?) / F2DOT14_DENOMINATOR)
    }
}

const GDEF_VERSION_ONE: u32 = 0x0001_0000;
const GDEF_VERSION_MARK_SETS: u32 = 0x0001_0002;
const GDEF_VERSION_VARIATIONS: u32 = 0x0001_0003;
const GDEF_HEADER_BYTES: usize = 12;
const GDEF_MARK_SETS_HEADER_BYTES: usize = 14;
const GDEF_VARIATIONS_HEADER_BYTES: usize = 18;
const GDEF_CLASS_OFFSET: usize = 4;
const GDEF_LIGATURE_OFFSET: usize = 8;
const GDEF_ARRAY_FORMAT: u16 = 1;
const GDEF_RANGE_FORMAT: u16 = 2;
const GDEF_ARRAY_HEADER_BYTES: usize = 3 * SHORT_BYTES;
const GDEF_RANGE_HEADER_BYTES: usize = 2 * SHORT_BYTES;
const GDEF_RANGE_RECORD_BYTES: usize = 3 * SHORT_BYTES;
const GDEF_LIST_HEADER_BYTES: usize = 2 * SHORT_BYTES;
const GDEF_CARET_DESIGN_FORMAT: u16 = 1;
const GDEF_CARET_POINT_FORMAT: u16 = 2;
const GDEF_CARET_DEVICE_FORMAT: u16 = 3;
const GDEF_DEVICE_HEADER_BYTES: usize = 3 * SHORT_BYTES;
const GDEF_DEVICE_TWO_BITS: u16 = 1;
const GDEF_DEVICE_FOUR_BITS: u16 = 2;
const GDEF_DEVICE_EIGHT_BITS: u16 = 3;
const GDEF_VARIATION_INDEX_FORMAT: u16 = 0x8000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u16)]
pub enum FontGlyphClass {
    Unclassified = 0,
    Base = 1,
    Ligature = 2,
    Mark = 3,
    Component = 4,
}

impl FontGlyphClass {
    fn read(value: u16) -> Result<Self, FontError> {
        match value {
            value if value == Self::Unclassified as u16 => Ok(Self::Unclassified),
            value if value == Self::Base as u16 => Ok(Self::Base),
            value if value == Self::Ligature as u16 => Ok(Self::Ligature),
            value if value == Self::Mark as u16 => Ok(Self::Mark),
            value if value == Self::Component as u16 => Ok(Self::Component),
            _ => Err(FontError::Malformed("GDEF glyph class")),
        }
    }
}

// GDEF carets are immutable borrowed metadata; font units and pixel deltas stay separate.
// Contour-point carets reuse the unhinted composite decoder and its numbering.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FontLigatureCaret {
    pub design_units: f64,
    pub device_pixels: i16,
}

pub struct FontGlyphDefinitions<'a> {
    font: &'a Font,
    classes: Option<FontGdefArray<'a>>,
    ligatures: Option<FontGdefLigatures<'a>>,
}

pub struct FontLigatureCarets<'a> {
    font: &'a Font,
    glyph: GlyphId,
    data: &'a [u8],
    count: usize,
}

struct FontGdefArray<'a> {
    data: &'a [u8],
    format: u16,
    count: usize,
    coverage: bool,
    covered: usize,
}

impl<'a> FontGdefArray<'a> {
    fn parse(data: &'a [u8], glyph_count: u16, coverage: bool) -> Result<Self, FontError> {
        let format = u16_at(data, 0)?;
        let count = usize::from(u16_at(
            data,
            if !coverage && format == GDEF_ARRAY_FORMAT {
                2 * SHORT_BYTES
            } else {
                SHORT_BYTES
            },
        )?);
        let header = if !coverage && format == GDEF_ARRAY_FORMAT {
            GDEF_ARRAY_HEADER_BYTES
        } else {
            GDEF_RANGE_HEADER_BYTES
        };
        let stride = match format {
            GDEF_ARRAY_FORMAT => SHORT_BYTES,
            GDEF_RANGE_FORMAT => GDEF_RANGE_RECORD_BYTES,
            _ => return Err(FontError::Unsupported("GDEF coverage/class format")),
        };
        slice(data, header, count * stride)?;
        let mut previous = None;
        let mut covered = 0usize;
        if format == GDEF_ARRAY_FORMAT && !coverage {
            let first = usize::from(u16_at(data, SHORT_BYTES)?);
            if first + count > usize::from(glyph_count) {
                return Err(FontError::Malformed("GDEF class array extent"));
            }
            for index in 0..count {
                FontGlyphClass::read(u16_at(data, header + index * stride)?)?;
            }
        } else {
            for index in 0..count {
                let at = header + index * stride;
                let first = u16_at(data, at)?;
                let last = if format == GDEF_RANGE_FORMAT {
                    u16_at(data, at + SHORT_BYTES)?
                } else {
                    first
                };
                if first > last || last >= glyph_count || previous.is_some_and(|old| old >= first) {
                    return Err(FontError::Malformed("GDEF glyph coverage order/range"));
                }
                if format == GDEF_RANGE_FORMAT {
                    let value = u16_at(data, at + 2 * SHORT_BYTES)?;
                    if coverage {
                        if usize::from(value) != covered {
                            return Err(FontError::Malformed("GDEF coverage index"));
                        }
                    } else {
                        FontGlyphClass::read(value)?;
                    }
                }
                covered += usize::from(last) - usize::from(first) + 1;
                previous = Some(last);
            }
        }
        Ok(Self {
            data,
            format,
            count,
            coverage,
            covered: if coverage { covered } else { 0 },
        })
    }

    fn lookup(&self, glyph: GlyphId) -> Result<Option<u16>, FontError> {
        let glyph = glyph.value();
        if self.format == GDEF_ARRAY_FORMAT && !self.coverage {
            let first = u16_at(self.data, SHORT_BYTES)?;
            let Some(index) = glyph.checked_sub(first).map(usize::from) else {
                return Ok(None);
            };
            return if index < self.count {
                u16_at(self.data, GDEF_ARRAY_HEADER_BYTES + index * SHORT_BYTES).map(Some)
            } else {
                Ok(None)
            };
        }
        let mut low = 0;
        let mut high = self.count;
        let stride = if self.format == GDEF_ARRAY_FORMAT {
            SHORT_BYTES
        } else {
            GDEF_RANGE_RECORD_BYTES
        };
        while low < high {
            let middle = low + (high - low) / 2;
            let at = GDEF_RANGE_HEADER_BYTES + middle * stride;
            let first = u16_at(self.data, at)?;
            let last = if self.format == GDEF_RANGE_FORMAT {
                u16_at(self.data, at + SHORT_BYTES)?
            } else {
                first
            };
            if glyph < first {
                high = middle;
            } else if glyph > last {
                low = middle + 1;
            } else if self.format == GDEF_ARRAY_FORMAT {
                return Ok(Some(
                    u16::try_from(middle)
                        .map_err(|_| FontError::Malformed("GDEF coverage index"))?,
                ));
            } else {
                let value = u16_at(self.data, at + 2 * SHORT_BYTES)?;
                return Ok(Some(if self.coverage {
                    value
                        .checked_add(glyph - first)
                        .ok_or(FontError::Malformed("GDEF coverage index"))?
                } else {
                    value
                }));
            }
        }
        Ok(None)
    }
}

struct FontGdefLigatures<'a> {
    data: &'a [u8],
    coverage: FontGdefArray<'a>,
    count: usize,
}

impl Font {
    pub fn glyph_definitions(&self) -> Result<Option<FontGlyphDefinitions<'_>>, FontError> {
        let Some(table) = self.gdef else {
            return Ok(None);
        };
        let data = table.data(&self.bytes)?;
        let header = match u32_at(data, 0)? {
            GDEF_VERSION_ONE => GDEF_HEADER_BYTES,
            GDEF_VERSION_MARK_SETS => GDEF_MARK_SETS_HEADER_BYTES,
            GDEF_VERSION_VARIATIONS => GDEF_VARIATIONS_HEADER_BYTES,
            _ => return Err(FontError::Unsupported("GDEF version")),
        };
        slice(data, 0, header)?;
        let classes = usize::from(u16_at(data, GDEF_CLASS_OFFSET)?);
        let classes = if classes == 0 {
            None
        } else {
            Some(FontGdefArray::parse(
                data.get(classes..).ok_or(FontError::Truncated)?,
                self.glyph_count,
                false,
            )?)
        };
        let ligatures = usize::from(u16_at(data, GDEF_LIGATURE_OFFSET)?);
        let ligatures = if ligatures == 0 {
            None
        } else {
            let list = data.get(ligatures..).ok_or(FontError::Truncated)?;
            let count = usize::from(u16_at(list, SHORT_BYTES)?);
            slice(list, GDEF_LIST_HEADER_BYTES, count * SHORT_BYTES)?;
            let coverage_offset = usize::from(u16_at(list, 0)?);
            if coverage_offset == 0 {
                return Err(FontError::Malformed("GDEF ligature coverage offset"));
            }
            let coverage = FontGdefArray::parse(
                list.get(coverage_offset..).ok_or(FontError::Truncated)?,
                self.glyph_count,
                true,
            )?;
            if coverage.covered != count {
                return Err(FontError::Malformed("GDEF ligature coverage/count"));
            }
            Some(FontGdefLigatures {
                data: list,
                coverage,
                count,
            })
        };
        Ok(Some(FontGlyphDefinitions {
            font: self,
            classes,
            ligatures,
        }))
    }

    fn glyph_control_point(
        &self,
        glyph: GlyphId,
        point: u16,
    ) -> Result<Option<PathPoint>, FontError> {
        self.check_glyph(glyph)?;
        if matches!(self.outlines, FontOutlines::Cff(_) | FontOutlines::Bitmap) {
            return Err(FontError::Unsupported("CFF contour-point caret indexing"));
        }
        let mut work = OutlineWork::default();
        self.decode(glyph, Affine::identity(), &mut work)?;
        work.points
            .get(usize::from(point))
            .map(|point| PathPoint::new(point.x, point.y).map_err(FontError::from))
            .transpose()
    }
}

const MAX_COLOR_STRIKES: usize = 64;
const MAX_COLOR_SUBTABLES: usize = 4096;
const MAX_COLOR_LAYERS: usize = 1024;
const MAX_SBIX_DUPE_DEPTH: usize = 4;
/// Decoded colour bitmaps kept per font before the cache is cleared.
const MAX_COLOR_BITMAP_CACHE: usize = 512;
const CBLC_HEADER_BYTES: usize = 8;
const CBLC_SIZE_RECORD_BYTES: usize = 48;
const CBLC_SIZE_SUBTABLE_COUNT_OFFSET: usize = 8;
const CBLC_SIZE_START_GLYPH_OFFSET: usize = 40;
const CBLC_SIZE_END_GLYPH_OFFSET: usize = 42;
const CBLC_SIZE_PPEM_Y_OFFSET: usize = 45;
const CBLC_SUBTABLE_ARRAY_BYTES: usize = 8;
const CBLC_SUBTABLE_HEADER_BYTES: usize = 8;
const CBLC_MIN_VERSION: u16 = 2;
const CBLC_MAX_VERSION: u16 = 3;
const CBLC_BIG_METRICS_BYTES: usize = 8;
const CBLC_GLYPH_PAIR_BYTES: usize = 4;
const CBDT_SMALL_METRICS_BYTES: usize = 5;
const CBDT_FORMAT_SMALL_PNG: u16 = 17;
const CBDT_FORMAT_BIG_PNG: u16 = 18;
const CBDT_FORMAT_PNG: u16 = 19;
const SBIX_HEADER_BYTES: usize = 8;
const SBIX_STRIKE_HEADER_BYTES: usize = 4;
const SBIX_GLYPH_HEADER_BYTES: usize = 8;
const SBIX_PNG: [u8; 4] = *b"png ";
const SBIX_DUPE: [u8; 4] = *b"dupe";
const COLR_HEADER_BYTES: usize = 14;
const COLR_BASE_RECORD_BYTES: usize = 6;
const COLR_LAYER_RECORD_BYTES: usize = 4;
const COLR_LAYER_OFFSET: usize = 8;
const COLR_LAYER_COUNT_OFFSET: usize = 12;
const COLR_FOREGROUND_PALETTE_INDEX: u16 = u16::MAX;
const CPAL_HEADER_BYTES: usize = 14;
const CPAL_RECORD_COUNT_OFFSET: usize = 6;
const CPAL_RECORDS_OFFSET: usize = 8;
const CPAL_FIRST_PALETTE_OFFSET: usize = 12;
const CPAL_COLOR_BYTES: usize = 4;

/// A glyph's colour rendering as FreeType's FT_LOAD_COLOR picks it: a sbix or CBDT bitmap of the
/// best strike for the pixel size, else COLR v0 layers coloured from CPAL palette 0.
#[derive(Clone, Debug)]
pub enum ColorGlyph {
    Layers(Vec<ColorGlyphLayer>),
    Bitmap(Arc<ColorGlyphBitmap>),
}

/// One COLR v0 layer, bottom first: an outline glyph of the same font in a palette colour (straight
/// sRGB); None paints it in the text colour (palette index 0xFFFF).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ColorGlyphLayer {
    pub glyph: GlyphId,
    pub color: Option<crate::surface::RgbaPixel>,
}

/// A decoded PNG colour bitmap: straight sRGB rows, top row first, drawn at pixels_per_em. left
/// and top place its top-left corner from the glyph origin in strike pixels, y growing upwards.
#[derive(Debug, Eq, PartialEq)]
pub struct ColorGlyphBitmap {
    pub dimensions: crate::geometry::PixelDimensions,
    pub pixels: Vec<crate::surface::RgbaPixel>,
    pub pixels_per_em: u16,
    pub left: i32,
    pub top: i32,
}

/// Which colour glyph tables a font carries in a form this reader draws.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FontColorFormats {
    pub colr: bool,
    pub cbdt: bool,
    pub sbix: bool,
}

#[derive(Clone, Copy, Debug, Default)]
struct FontColorTables {
    colr: Option<Table>,
    cpal: Option<Table>,
    cbdt: Option<Table>,
    cblc: Option<Table>,
    sbix: Option<Table>,
}

// One colour strike: its pixels per em and where its data starts.
#[derive(Clone, Copy)]
struct ColorStrike {
    pixels_per_em: u16,
    offset: usize,
}

// The strike cairo and FreeType select for a pixel size: the smallest at least that size,
// else the largest.
fn best_strike(strikes: &[ColorStrike], pixel_size: f64) -> Option<ColorStrike> {
    strikes
        .iter()
        .filter(|strike| f64::from(strike.pixels_per_em) >= pixel_size)
        .min_by_key(|strike| strike.pixels_per_em)
        .or_else(|| strikes.iter().max_by_key(|strike| strike.pixels_per_em))
        .copied()
}

fn decode_color_png(
    data: &[u8],
    pixels_per_em: u16,
    left: i32,
    top: i32,
) -> Result<ColorGlyphBitmap, FontError> {
    let decoded = crate::png::decode_png_rgba(data, crate::png::PngDecodeOptions::pixbuf())
        .map_err(|_| FontError::Malformed("colour glyph PNG"))?;
    Ok(ColorGlyphBitmap {
        dimensions: decoded.dimensions(),
        pixels: decoded.into_pixels(),
        pixels_per_em,
        left,
        top,
    })
}

impl Font {
    /// The colour tables this font carries in a drawable form; a font may carry several.
    pub fn color_formats(&self) -> FontColorFormats {
        let tables = self.color;
        FontColorFormats {
            colr: tables.colr.is_some() && tables.cpal.is_some(),
            cbdt: tables.cbdt.is_some() && tables.cblc.is_some(),
            sbix: tables.sbix.is_some(),
        }
    }

    /// The glyph's colour rendering for a pixel size (pixels per em); None draws its outline.
    /// Bitmaps decode once per strike and stay cached; a malformed table or PNG errors.
    pub fn color_glyph(
        &self,
        glyph: GlyphId,
        pixel_size: f64,
    ) -> Result<Option<ColorGlyph>, FontError> {
        self.check_glyph(glyph)?;
        let formats = self.color_formats();
        if formats.sbix || formats.cbdt {
            if let Some(bitmap) = self.cached_color_bitmap(glyph, pixel_size)? {
                return Ok(Some(ColorGlyph::Bitmap(bitmap)));
            }
        }
        if formats.colr {
            return Ok(self.colr_layers(glyph)?.map(ColorGlyph::Layers));
        }
        Ok(None)
    }

    fn cached_color_bitmap(
        &self,
        glyph: GlyphId,
        pixel_size: f64,
    ) -> Result<Option<Arc<ColorGlyphBitmap>>, FontError> {
        let strike = match self.sbix_strikes()? {
            strikes if !strikes.is_empty() => best_strike(&strikes, pixel_size),
            _ => best_strike(&self.cblc_strikes(glyph)?, pixel_size),
        };
        let Some(strike) = strike else {
            return Ok(None);
        };
        let key = (glyph.value(), strike.pixels_per_em);
        let mut cache = self
            .color_bitmaps
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(known) = cache.get(&key) {
            return Ok(known.clone());
        }
        let decoded = if self.color.sbix.is_some() {
            self.sbix_bitmap(glyph, strike)?
        } else {
            self.cbdt_bitmap(glyph, strike)?
        }
        .map(Arc::new);
        if cache.len() >= MAX_COLOR_BITMAP_CACHE {
            cache.clear();
        }
        cache.insert(key, decoded.clone());
        Ok(decoded)
    }

    fn sbix_strikes(&self) -> Result<Vec<ColorStrike>, FontError> {
        let Some(table) = self.color.sbix else {
            return Ok(Vec::new());
        };
        let data = table.data(&self.bytes)?;
        slice(data, 0, SBIX_HEADER_BYTES)?;
        let count = usize::try_from(u32_at(data, LONG_BYTES)?)
            .map_err(|_| FontError::Capacity("sbix strikes"))?;
        if count > MAX_COLOR_STRIKES {
            return Err(FontError::Capacity("sbix strikes"));
        }
        (0..count)
            .map(|index| {
                let offset = usize::try_from(u32_at(data, SBIX_HEADER_BYTES + index * LONG_BYTES)?)
                    .map_err(|_| FontError::Truncated)?;
                Ok(ColorStrike {
                    pixels_per_em: u16_at(data, offset)?,
                    offset,
                })
            })
            .collect()
    }

    // sbix glyph data: origin offsets, graphic type and payload; dupe records name another glyph.
    fn sbix_bitmap(
        &self,
        glyph: GlyphId,
        strike: ColorStrike,
    ) -> Result<Option<ColorGlyphBitmap>, FontError> {
        let data = self
            .color
            .sbix
            .ok_or(FontError::MissingTable(*b"sbix"))?
            .data(&self.bytes)?;
        let mut id = usize::from(glyph.value());
        for _ in 0..MAX_SBIX_DUPE_DEPTH {
            let offsets = strike.offset + SBIX_STRIKE_HEADER_BYTES;
            let start = usize::try_from(u32_at(data, offsets + id * LONG_BYTES)?)
                .map_err(|_| FontError::Truncated)?;
            let end = usize::try_from(u32_at(data, offsets + (id + 1) * LONG_BYTES)?)
                .map_err(|_| FontError::Truncated)?;
            if end <= start {
                return Ok(None);
            }
            let record = slice(data, strike.offset + start, end - start)?;
            slice(record, 0, SBIX_GLYPH_HEADER_BYTES)?;
            let payload = &record[SBIX_GLYPH_HEADER_BYTES..];
            let tag: [u8; 4] = record[LONG_BYTES..SBIX_GLYPH_HEADER_BYTES]
                .try_into()
                .map_err(|_| FontError::Truncated)?;
            match tag {
                SBIX_DUPE => {
                    id = usize::from(u16_at(payload, 0)?);
                    self.check_glyph(GlyphId::new(id as u16))?;
                }
                SBIX_PNG => {
                    let mut bitmap = decode_color_png(
                        payload,
                        strike.pixels_per_em,
                        i32::from(i16_at(record, 0)?),
                        0,
                    )?;
                    let height = i32::try_from(bitmap.dimensions.height())
                        .map_err(|_| FontError::CoordinateLimit)?;
                    bitmap.top = i32::from(i16_at(record, SHORT_BYTES)?) + height;
                    return Ok(Some(bitmap));
                }
                _ => return Ok(None),
            }
        }
        Err(FontError::Malformed("sbix dupe chain"))
    }

    // CBLC size records whose glyph range holds the glyph; the offset is the record's.
    fn cblc_strikes(&self, glyph: GlyphId) -> Result<Vec<ColorStrike>, FontError> {
        let (Some(cblc), Some(_)) = (self.color.cblc, self.color.cbdt) else {
            return Ok(Vec::new());
        };
        let data = cblc.data(&self.bytes)?;
        slice(data, 0, CBLC_HEADER_BYTES)?;
        if !(CBLC_MIN_VERSION..=CBLC_MAX_VERSION).contains(&u16_at(data, 0)?) {
            return Err(FontError::Unsupported("CBLC version"));
        }
        let count = usize::try_from(u32_at(data, LONG_BYTES)?)
            .map_err(|_| FontError::Capacity("CBLC sizes"))?;
        if count > MAX_COLOR_STRIKES {
            return Err(FontError::Capacity("CBLC sizes"));
        }
        let mut strikes = Vec::new();
        for index in 0..count {
            let record = CBLC_HEADER_BYTES + index * CBLC_SIZE_RECORD_BYTES;
            slice(data, record, CBLC_SIZE_RECORD_BYTES)?;
            let first = u16_at(data, record + CBLC_SIZE_START_GLYPH_OFFSET)?;
            let last = u16_at(data, record + CBLC_SIZE_END_GLYPH_OFFSET)?;
            if (first..=last).contains(&glyph.value()) {
                strikes.push(ColorStrike {
                    pixels_per_em: u16::from(data[record + CBLC_SIZE_PPEM_Y_OFFSET]),
                    offset: record,
                });
            }
        }
        Ok(strikes)
    }

    // The CBLC index subtable locates the glyph's CBDT record (index formats 1 to 5); PNG image
    // formats 17, 18 and 19 carry small, big or index-held metrics. Others draw no bitmap.
    fn cbdt_bitmap(
        &self,
        glyph: GlyphId,
        strike: ColorStrike,
    ) -> Result<Option<ColorGlyphBitmap>, FontError> {
        let cblc = self
            .color
            .cblc
            .ok_or(FontError::MissingTable(*b"CBLC"))?
            .data(&self.bytes)?;
        let cbdt = self
            .color
            .cbdt
            .ok_or(FontError::MissingTable(*b"CBDT"))?
            .data(&self.bytes)?;
        let array =
            usize::try_from(u32_at(cblc, strike.offset)?).map_err(|_| FontError::Truncated)?;
        let subtables = usize::try_from(u32_at(
            cblc,
            strike.offset + CBLC_SIZE_SUBTABLE_COUNT_OFFSET,
        )?)
        .map_err(|_| FontError::Truncated)?;
        if subtables > MAX_COLOR_SUBTABLES {
            return Err(FontError::Capacity("CBLC index subtables"));
        }
        let id = glyph.value();
        for index in 0..subtables {
            let entry = array + index * CBLC_SUBTABLE_ARRAY_BYTES;
            let first = u16_at(cblc, entry)?;
            let last = u16_at(cblc, entry + SHORT_BYTES)?;
            if !(first..=last).contains(&id) {
                continue;
            }
            let subtable = array
                + usize::try_from(u32_at(cblc, entry + LONG_BYTES)?)
                    .map_err(|_| FontError::Truncated)?;
            return self.cbdt_record(cblc, cbdt, subtable, usize::from(id - first), id, strike);
        }
        Ok(None)
    }

    fn cbdt_record(
        &self,
        cblc: &[u8],
        cbdt: &[u8],
        subtable: usize,
        position: usize,
        id: u16,
        strike: ColorStrike,
    ) -> Result<Option<ColorGlyphBitmap>, FontError> {
        let index_format = u16_at(cblc, subtable)?;
        let image_format = u16_at(cblc, subtable + SHORT_BYTES)?;
        let image_data = usize::try_from(u32_at(cblc, subtable + LONG_BYTES)?)
            .map_err(|_| FontError::Truncated)?;
        let body = subtable + CBLC_SUBTABLE_HEADER_BYTES;
        let offset32 = |at: usize| -> Result<usize, FontError> {
            usize::try_from(u32_at(cblc, at)?).map_err(|_| FontError::Truncated)
        };
        let mut index_metrics = None;
        let range = match index_format {
            1 => {
                let at = body + position * LONG_BYTES;
                Some(offset32(at)?..offset32(at + LONG_BYTES)?)
            }
            3 => {
                let at = body + position * SHORT_BYTES;
                Some(usize::from(u16_at(cblc, at)?)..usize::from(u16_at(cblc, at + SHORT_BYTES)?))
            }
            2 => {
                let size = offset32(body)?;
                index_metrics = Some(slice(cblc, body + LONG_BYTES, CBLC_BIG_METRICS_BYTES)?);
                Some(size * position..size * (position + 1))
            }
            4 => {
                let count = offset32(body)?;
                if count > usize::from(u16::MAX) {
                    return Err(FontError::Capacity("CBLC glyph pairs"));
                }
                let pairs = body + LONG_BYTES;
                let mut found = None;
                for pair in 0..count {
                    let at = pairs + pair * CBLC_GLYPH_PAIR_BYTES;
                    if u16_at(cblc, at)? == id {
                        let start = usize::from(u16_at(cblc, at + SHORT_BYTES)?);
                        let end =
                            usize::from(u16_at(cblc, at + CBLC_GLYPH_PAIR_BYTES + SHORT_BYTES)?);
                        found = Some(start..end);
                        break;
                    }
                }
                found
            }
            5 => {
                let size = offset32(body)?;
                index_metrics = Some(slice(cblc, body + LONG_BYTES, CBLC_BIG_METRICS_BYTES)?);
                let count_at = body + LONG_BYTES + CBLC_BIG_METRICS_BYTES;
                let count = offset32(count_at)?;
                if count > usize::from(u16::MAX) {
                    return Err(FontError::Capacity("CBLC glyph ids"));
                }
                let mut found = None;
                for slot in 0..count {
                    if u16_at(cblc, count_at + LONG_BYTES + slot * SHORT_BYTES)? == id {
                        found = Some(size * slot..size * (slot + 1));
                        break;
                    }
                }
                found
            }
            _ => return Err(FontError::Unsupported("CBLC index format")),
        };
        let Some(range) = range.filter(|range| range.end > range.start) else {
            return Ok(None);
        };
        let record = slice(cbdt, image_data + range.start, range.end - range.start)?;
        let signed = |byte: u8| i32::from(byte as i8);
        let (metrics, png) = match image_format {
            CBDT_FORMAT_SMALL_PNG => {
                let length = u32_at(record, CBDT_SMALL_METRICS_BYTES)? as usize;
                let start = CBDT_SMALL_METRICS_BYTES + LONG_BYTES;
                (
                    &record[..CBDT_SMALL_METRICS_BYTES],
                    slice(record, start, length)?,
                )
            }
            CBDT_FORMAT_BIG_PNG => {
                let length = u32_at(record, CBLC_BIG_METRICS_BYTES)? as usize;
                let start = CBLC_BIG_METRICS_BYTES + LONG_BYTES;
                (
                    &record[..CBLC_BIG_METRICS_BYTES],
                    slice(record, start, length)?,
                )
            }
            CBDT_FORMAT_PNG => {
                let metrics =
                    index_metrics.ok_or(FontError::Malformed("CBDT format 19 metrics"))?;
                let length = u32_at(record, 0)? as usize;
                (metrics, slice(record, LONG_BYTES, length)?)
            }
            _ => return Ok(None),
        };
        let bitmap = decode_color_png(
            png,
            strike.pixels_per_em,
            signed(metrics[2]),
            signed(metrics[3]),
        )?;
        Ok(Some(bitmap))
    }

    // COLR v0 base glyph records (sorted by glyph) and their layer records; colours from CPAL
    // palette 0, stored blue, green, red, alpha.
    fn colr_layers(&self, glyph: GlyphId) -> Result<Option<Vec<ColorGlyphLayer>>, FontError> {
        let (Some(colr), Some(cpal)) = (self.color.colr, self.color.cpal) else {
            return Ok(None);
        };
        let colr = colr.data(&self.bytes)?;
        let cpal = cpal.data(&self.bytes)?;
        slice(colr, 0, COLR_HEADER_BYTES)?;
        slice(cpal, 0, CPAL_HEADER_BYTES)?;
        let bases = usize::from(u16_at(colr, SHORT_BYTES)?);
        let base_offset =
            usize::try_from(u32_at(colr, LONG_BYTES)?).map_err(|_| FontError::Truncated)?;
        let layer_offset =
            usize::try_from(u32_at(colr, COLR_LAYER_OFFSET)?).map_err(|_| FontError::Truncated)?;
        let layer_count = usize::from(u16_at(colr, COLR_LAYER_COUNT_OFFSET)?);
        let (mut low, mut high) = (0, bases);
        let mut base = None;
        while low < high {
            let middle = (low + high) / 2;
            let record = base_offset + middle * COLR_BASE_RECORD_BYTES;
            let id = u16_at(colr, record)?;
            match id.cmp(&glyph.value()) {
                std::cmp::Ordering::Less => low = middle + 1,
                std::cmp::Ordering::Greater => high = middle,
                std::cmp::Ordering::Equal => {
                    base = Some(record);
                    break;
                }
            }
        }
        let Some(record) = base else {
            return Ok(None);
        };
        let first = usize::from(u16_at(colr, record + SHORT_BYTES)?);
        let count = usize::from(u16_at(colr, record + LONG_BYTES)?);
        if count > MAX_COLOR_LAYERS || first + count > layer_count {
            return Err(FontError::Malformed("COLR layer range"));
        }
        let entries = u16_at(cpal, SHORT_BYTES)?;
        let records = usize::from(u16_at(cpal, CPAL_RECORD_COUNT_OFFSET)?);
        let colors = usize::try_from(u32_at(cpal, CPAL_RECORDS_OFFSET)?)
            .map_err(|_| FontError::Truncated)?;
        let palette = usize::from(u16_at(cpal, CPAL_FIRST_PALETTE_OFFSET)?);
        let mut layers = Vec::with_capacity(count);
        for layer in first..first + count {
            let at = layer_offset + layer * COLR_LAYER_RECORD_BYTES;
            let layer_glyph = GlyphId::new(u16_at(colr, at)?);
            self.check_glyph(layer_glyph)?;
            let index = u16_at(colr, at + SHORT_BYTES)?;
            let color = if index == COLR_FOREGROUND_PALETTE_INDEX || index >= entries {
                None
            } else {
                let slot = palette + usize::from(index);
                if slot >= records {
                    return Err(FontError::Malformed("CPAL color index"));
                }
                let bgra = slice(cpal, colors + slot * CPAL_COLOR_BYTES, CPAL_COLOR_BYTES)?;
                Some(crate::surface::RgbaPixel {
                    red: bgra[2],
                    green: bgra[1],
                    blue: bgra[0],
                    alpha: bgra[3],
                })
            };
            layers.push(ColorGlyphLayer {
                glyph: layer_glyph,
                color,
            });
        }
        Ok(Some(layers))
    }
}

impl<'a> FontGlyphDefinitions<'a> {
    pub fn glyph_class(&self, glyph: GlyphId) -> Result<FontGlyphClass, FontError> {
        self.font.check_glyph(glyph)?;
        let value = self
            .classes
            .as_ref()
            .map(|classes| classes.lookup(glyph))
            .transpose()?
            .flatten()
            .unwrap_or(0);
        FontGlyphClass::read(value)
    }

    pub fn ligature_carets(
        &self,
        glyph: GlyphId,
    ) -> Result<Option<FontLigatureCarets<'a>>, FontError> {
        self.font.check_glyph(glyph)?;
        let Some(list) = &self.ligatures else {
            return Ok(None);
        };
        let Some(index) = list.coverage.lookup(glyph)? else {
            return Ok(None);
        };
        let index = usize::from(index);
        if index >= list.count {
            return Err(FontError::Malformed("GDEF ligature index"));
        }
        let offset = usize::from(u16_at(
            list.data,
            GDEF_LIST_HEADER_BYTES + index * SHORT_BYTES,
        )?);
        if offset == 0 {
            return Err(FontError::Malformed("GDEF ligature offset"));
        }
        let data = list.data.get(offset..).ok_or(FontError::Truncated)?;
        let count = usize::from(u16_at(data, 0)?);
        slice(data, SHORT_BYTES, count * SHORT_BYTES)?;
        Ok(Some(FontLigatureCarets {
            font: self.font,
            glyph,
            data,
            count,
        }))
    }
}

impl FontLigatureCarets<'_> {
    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn get(
        &self,
        index: usize,
        ppem: Option<u16>,
    ) -> Result<Option<FontLigatureCaret>, FontError> {
        if index >= self.count {
            return Ok(None);
        }
        let offset = usize::from(u16_at(self.data, SHORT_BYTES + index * SHORT_BYTES)?);
        if offset == 0 {
            return Err(FontError::Malformed("GDEF caret offset"));
        }
        let data = self.data.get(offset..).ok_or(FontError::Truncated)?;
        let mut caret = FontLigatureCaret {
            design_units: 0.0,
            device_pixels: 0,
        };
        match u16_at(data, 0)? {
            GDEF_CARET_DESIGN_FORMAT => caret.design_units = f64::from(i16_at(data, SHORT_BYTES)?),
            GDEF_CARET_POINT_FORMAT => {
                let point = u16_at(data, SHORT_BYTES)?;
                caret.design_units = self
                    .font
                    .glyph_control_point(self.glyph, point)?
                    .ok_or(FontError::Malformed("GDEF caret contour point"))?
                    .x();
            }
            GDEF_CARET_DEVICE_FORMAT => {
                caret.design_units = f64::from(i16_at(data, SHORT_BYTES)?);
                let offset = usize::from(u16_at(data, 2 * SHORT_BYTES)?);
                if offset != 0 {
                    caret.device_pixels = font_caret_device_delta(
                        data.get(offset..).ok_or(FontError::Truncated)?,
                        ppem,
                    )?;
                }
            }
            _ => return Err(FontError::Unsupported("GDEF caret format")),
        }
        Ok(Some(caret))
    }
}

fn font_caret_device_delta(data: &[u8], ppem: Option<u16>) -> Result<i16, FontError> {
    slice(data, 0, GDEF_DEVICE_HEADER_BYTES)?;
    let format = u16_at(data, 2 * SHORT_BYTES)?;
    // Font admission excludes variation axes. OpenType ignores VariationIndex
    // adjustments for a static font, rather than treating them as packed deltas.
    if format == GDEF_VARIATION_INDEX_FORMAT {
        return Ok(0);
    }
    let bits = match format {
        GDEF_DEVICE_TWO_BITS => 2usize,
        GDEF_DEVICE_FOUR_BITS => 4,
        GDEF_DEVICE_EIGHT_BITS => 8,
        _ => return Err(FontError::Unsupported("GDEF device delta format")),
    };
    let first = u16_at(data, 0)?;
    let last = u16_at(data, SHORT_BYTES)?;
    if first > last {
        return Err(FontError::Malformed("GDEF device size range"));
    }
    let per_word = u16::BITS as usize / bits;
    let count = usize::from(last) - usize::from(first) + 1;
    let words = count.div_ceil(per_word);
    slice(data, GDEF_DEVICE_HEADER_BYTES, words * SHORT_BYTES)?;
    let Some(ppem) = ppem.filter(|ppem| *ppem != 0 && *ppem >= first && *ppem <= last) else {
        return Ok(0);
    };
    let index = usize::from(ppem - first);
    let word = u16_at(
        data,
        GDEF_DEVICE_HEADER_BYTES + (index / per_word) * SHORT_BYTES,
    )?;
    let shift = u16::BITS as usize - bits * (index % per_word + 1);
    let mask = (1u16 << bits) - 1;
    let raw = (word >> shift) & mask;
    let sign = 1u16 << (bits - 1);
    Ok(if raw & sign == 0 {
        raw as i16
    } else {
        (i32::from(raw) - (1i32 << bits)) as i16
    })
}
