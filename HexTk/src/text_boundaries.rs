//! Module: hex_toolkit::text_boundaries
//! Purpose: Own Unicode cursor/line maps and GTK-profile word/sentence attributes.
//! Created: 2026-10-27
//! Architecture: TextBuffer and editing widgets share scalar/byte boundary maps; word/sentence
//! maps keep paragraphs and language defaults; optional Thai dictionary feeds the word map.
//! Provenance: Pango1.56.4 default/Indic cursor, script and sentence rules independently
//! translated; GTK/Pango contributors, LGPL-2.0-or-later (reference/Pango-Script-License.txt).
//! Data: Unicode16.0.0 UAX14 rev53, UAX29 rev45 grapheme, Extended_Pictographic and
//! Indic_Conjunct_Break; Emoji_Presentation (emoji-data 15); license in
//! reference/Unicode-License.txt.

pub const CURSOR_UNICODE_VERSION: &str = "16.0.0";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CursorBoundaryError {
    Limit,
    InvalidOffset,
    UnsupportedProfile,
    InvalidText,
    ThaiDictionary(ThaiDictionaryError),
}

impl std::fmt::Display for CursorBoundaryError {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(output, "cursor boundary operation failed: {self:?}")
    }
}

impl std::error::Error for CursorBoundaryError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CursorBoundary {
    pub byte_offset: usize,
    pub scalar_offset: usize,
}

#[derive(Clone, Debug)]
pub struct TextCursorMap {
    boundaries: Vec<CursorBoundary>,
    // Byte offset of every scalar, followed by the text length.
    scalar_bytes: Vec<usize>,
    backspace: Option<Vec<bool>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum GraphemeClass {
    Other,
    Cr,
    Lf,
    Control,
    Extend,
    Zwj,
    RegionalIndicator,
    Prepend,
    SpacingMark,
    L,
    V,
    T,
    Lv,
    Lvt,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ConjunctClass {
    None,
    Consonant,
    Extend,
    Linker,
}

fn range_value<T: Copy>(ranges: &[(u32, u32, T)], scalar: u32) -> Option<T> {
    let index = ranges.partition_point(|(_, end, _)| *end < scalar);
    ranges
        .get(index)
        .filter(|(start, _, _)| *start <= scalar)
        .map(|(_, _, value)| *value)
}

fn property_contains(ranges: &[(u32, u32)], scalar: u32) -> bool {
    let index = ranges.partition_point(|(_, end)| *end < scalar);
    ranges.get(index).is_some_and(|(start, _)| *start <= scalar)
}

/// Emoji_Presentation=Yes from emoji-data.txt (Unicode 15).
pub fn emoji_presentation(scalar: char) -> bool {
    property_contains(EMOJI_PRESENTATION_RANGES, scalar as u32)
}

/// Emoji presentation of a cluster as Pango's emoji iterator sees it: VS16 or a keycap force it,
/// VS15 refuses it, else the first scalar's Emoji_Presentation decides.
pub fn emoji_presentation_cluster(cluster: &str) -> bool {
    if cluster.contains(TEXT_VARIATION_SELECTOR) {
        return false;
    }
    if cluster.contains(EMOJI_VARIATION_SELECTOR) || cluster.contains(COMBINING_KEYCAP) {
        return true;
    }
    cluster.chars().next().is_some_and(emoji_presentation)
}

const TEXT_VARIATION_SELECTOR: char = '\u{FE0E}';
const EMOJI_VARIATION_SELECTOR: char = '\u{FE0F}';
const COMBINING_KEYCAP: char = '\u{20E3}';

fn unsorted_contains(ranges: &[(u32, u32)], scalar: u32) -> bool {
    ranges
        .iter()
        .any(|(start, end)| (*start..=*end).contains(&scalar))
}

const HANGUL_FIRST: u32 = 0xAC00;
const HANGUL_LAST: u32 = 0xD7A3;
const HANGUL_TRAILING_COUNT: u32 = 28;

// Precomposed Hangul syllables are LV without a trailing jamo and LVT otherwise.
fn hangul_syllable_lv(scalar: u32) -> Option<bool> {
    (HANGUL_FIRST..=HANGUL_LAST)
        .contains(&scalar)
        .then(|| (scalar - HANGUL_FIRST) % HANGUL_TRAILING_COUNT == 0)
}

fn scalar_byte_offsets(text: &str) -> Vec<usize> {
    text.char_indices()
        .map(|(offset, _)| offset)
        .chain([text.len()])
        .collect()
}

impl TextCursorMap {
    pub fn new(text: &str, scalar_limit: usize) -> Result<Self, CursorBoundaryError> {
        use GraphemeClass as G;
        let scalar_bytes = scalar_byte_offsets(text);
        let scalar_count = scalar_bytes.len() - 1;
        if scalar_count > scalar_limit {
            return Err(CursorBoundaryError::Limit);
        }
        let mut boundaries = vec![CursorBoundary {
            byte_offset: 0,
            scalar_offset: 0,
        }];
        let mut previous = None;
        let mut regional_count = 0usize;
        let mut pictographic_extend = false;
        let mut pictographic_zwj = false;
        let mut conjunct_consonant = false;
        let mut conjunct_linker = false;
        for (scalar_offset, (byte_offset, scalar)) in text.char_indices().enumerate() {
            let class = grapheme_class(scalar as u32);
            let conjunct = conjunct_class(scalar as u32);
            let pictographic = extended_pictographic(scalar as u32);
            if let Some(previous) = previous {
                let joined = if previous == G::Cr && class == G::Lf {
                    true
                } else if control(previous) || control(class) {
                    false
                } else {
                    matches!(
                        (previous, class),
                        (G::L, G::L | G::V | G::Lv | G::Lvt)
                            | (G::Lv | G::V, G::V | G::T)
                            | (G::Lvt | G::T, G::T)
                    ) || matches!(class, G::Extend | G::Zwj | G::SpacingMark)
                        || previous == G::Prepend
                        || (conjunct_consonant
                            && conjunct_linker
                            && conjunct == ConjunctClass::Consonant)
                        || (pictographic_zwj && pictographic)
                        || (previous == G::RegionalIndicator
                            && class == G::RegionalIndicator
                            && regional_count % 2 == 1)
                };
                if !joined {
                    boundaries.push(CursorBoundary {
                        byte_offset,
                        scalar_offset,
                    });
                }
            }
            regional_count = if class == G::RegionalIndicator {
                regional_count + 1
            } else {
                0
            };
            pictographic_zwj = pictographic_extend && class == G::Zwj;
            pictographic_extend = pictographic || (pictographic_extend && class == G::Extend);
            match conjunct {
                ConjunctClass::Consonant => {
                    conjunct_consonant = true;
                    conjunct_linker = false;
                }
                ConjunctClass::Linker if conjunct_consonant => conjunct_linker = true,
                ConjunctClass::Extend => (),
                _ => {
                    conjunct_consonant = false;
                    conjunct_linker = false;
                }
            }
            previous = Some(class);
        }
        if scalar_count != 0 {
            boundaries.push(CursorBoundary {
                byte_offset: text.len(),
                scalar_offset: scalar_count,
            });
        }
        Ok(Self {
            boundaries,
            scalar_bytes,
            backspace: None,
        })
    }

    pub fn boundaries(&self) -> &[CursorBoundary] {
        &self.boundaries
    }

    pub fn scalar_count(&self) -> usize {
        self.scalar_bytes.len() - 1
    }

    pub fn byte_count(&self) -> usize {
        self.scalar_bytes[self.scalar_count()]
    }

    fn check_offset(&self, scalar_offset: usize) -> Result<(), CursorBoundaryError> {
        if scalar_offset > self.scalar_count() {
            return Err(CursorBoundaryError::InvalidOffset);
        }
        Ok(())
    }

    /// The pinned GTK profile selects character-wise NFD deletion or whole
    /// cluster deletion. Normative UAX29 maps do not invent editing policy.
    pub fn backspace_deletes_character(
        &self,
        scalar_offset: usize,
    ) -> Result<bool, CursorBoundaryError> {
        self.check_offset(scalar_offset)?;
        let flags = self
            .backspace
            .as_ref()
            .ok_or(CursorBoundaryError::UnsupportedProfile)?;
        Ok(flags[scalar_offset])
    }

    pub fn is_cursor_position(&self, scalar_offset: usize) -> Result<bool, CursorBoundaryError> {
        self.check_offset(scalar_offset)?;
        Ok(self
            .boundaries
            .binary_search_by_key(&scalar_offset, |boundary| boundary.scalar_offset)
            .is_ok())
    }

    // Movement starts strictly beyond the supplied scalar, even when it is
    // inside a cluster. Magnitude is bounded by boundary count, not count loops.
    pub fn move_cursor(
        &self,
        scalar_offset: usize,
        count: i64,
    ) -> Result<CursorBoundary, CursorBoundaryError> {
        self.check_offset(scalar_offset)?;
        if count == 0 {
            return Ok(CursorBoundary {
                byte_offset: self.scalar_bytes[scalar_offset],
                scalar_offset,
            });
        }
        let magnitude = usize::try_from(count.unsigned_abs()).unwrap_or(usize::MAX);
        let index = if count > 0 {
            self.boundaries
                .partition_point(|boundary| boundary.scalar_offset <= scalar_offset)
                .saturating_add(magnitude - 1)
                .min(self.boundaries.len() - 1)
        } else {
            self.boundaries
                .partition_point(|boundary| boundary.scalar_offset < scalar_offset)
                .saturating_sub(magnitude)
        };
        Ok(self.boundaries[index])
    }
}

fn control(class: GraphemeClass) -> bool {
    matches!(
        class,
        GraphemeClass::Cr | GraphemeClass::Lf | GraphemeClass::Control
    )
}

fn grapheme_class(scalar: u32) -> GraphemeClass {
    match hangul_syllable_lv(scalar) {
        Some(true) => GraphemeClass::Lv,
        Some(false) => GraphemeClass::Lvt,
        None => range_value(GRAPHEME_RANGES, scalar).unwrap_or(GraphemeClass::Other),
    }
}

fn conjunct_class(scalar: u32) -> ConjunctClass {
    range_value(CONJUNCT_RANGES, scalar).unwrap_or(ConjunctClass::None)
}

fn extended_pictographic(scalar: u32) -> bool {
    property_contains(PICTOGRAPHIC_RANGES, scalar)
}

pub(crate) const MAX_SCRIPT_PAREN_DEPTH: usize = 128;

#[derive(Clone, Copy, Eq, PartialEq)]
enum CursorCategory {
    Other,
    Unassigned,
    Control,
    Format,
    LineSeparator,
    ParagraphSeparator,
    LetterOther,
    LetterModifier,
    MarkSpacing,
    MarkEnclosing,
    MarkNonspacing,
    SymbolOther,
    SymbolModifier,
    LetterLower,
    LetterUpper,
    LetterTitle,
    NumberLetter,
    PunctuationConnector,
    PunctuationDash,
    PunctuationClose,
    PunctuationFinal,
    PunctuationInitial,
    PunctuationOther,
    PunctuationOpen,
    SpaceSeparator,
}

pub fn is_unicode_mark(scalar: char) -> bool {
    matches!(
        cursor_category(scalar as u32),
        CursorCategory::MarkSpacing
            | CursorCategory::MarkEnclosing
            | CursorCategory::MarkNonspacing
    )
}

pub fn is_unicode_alphanumeric(scalar: char) -> bool {
    use CursorCategory as C;
    let value = scalar as u32;
    matches!(
        cursor_category(value),
        C::LetterLower
            | C::LetterUpper
            | C::LetterTitle
            | C::LetterModifier
            | C::LetterOther
            | C::NumberLetter
    ) || property_contains(ALPHANUMERIC_NUMBER_RANGES, value)
}

fn cursor_category(scalar: u32) -> CursorCategory {
    range_value(CATEGORY_RANGES, scalar).unwrap_or(CursorCategory::Unassigned)
}

fn cursor_script(scalar: char) -> u16 {
    range_value(SCRIPT_RANGES, scalar as u32).unwrap_or(SCRIPT_UNKNOWN)
}

pub(crate) fn script_tag(script: u16) -> [u8; 4] {
    SCRIPT_TAGS
        .get(usize::from(script))
        .copied()
        .unwrap_or(*b"Zzzz")
}

fn real_script(script: u16) -> bool {
    !matches!(script, SCRIPT_COMMON | SCRIPT_INHERITED | SCRIPT_UNKNOWN)
}

fn cluster_extender(scalar: char) -> bool {
    is_unicode_mark(scalar)
        || matches!(scalar as u32,
        0x200C..=0x200D | 0xFF9E..=0xFF9F | 0x1F3FB..=0x1F3FF | 0xE0020..=0xE007F)
}

const EXTENDING_SPACING_MARKS: [u32; 14] = [
    0x09BE, 0x09D7, 0x0B3E, 0x0B57, 0x0BBE, 0x0BD7, 0x0CC2, 0x0CD5, 0x0CD6, 0x0D3E, 0x0D57, 0x0DCF,
    0x0DDF, 0x1D165,
];
const INDIC_VIRAMAS: [u32; 9] = [
    0x094D, 0x09CD, 0x0A4D, 0x0ACD, 0x0B4D, 0x0BCD, 0x0C4D, 0x0CCD, 0x0D4D,
];

fn pango_grapheme_class(scalar: char) -> GraphemeClass {
    use CursorCategory as C;
    let value = scalar as u32;
    match cursor_category(value) {
        C::Format => match value {
            0x200C | 0xE0020..=0xE00FF => GraphemeClass::Extend,
            0x200D => GraphemeClass::Zwj,
            0x0600..=0x0605 | 0x06DD | 0x070F | 0x08E2 | 0x110BD | 0x110CD => {
                GraphemeClass::Prepend
            }
            _ => GraphemeClass::Control,
        },
        C::Control | C::LineSeparator | C::ParagraphSeparator => GraphemeClass::Control,
        C::Unassigned if matches!(value, 0xFFF0..=0xFFF8 | 0xE0000..=0xE0FFF) => {
            GraphemeClass::Control
        }
        C::Unassigned | C::LetterOther if property_contains(PREFIXED_CONSONANT_RANGES, value) => {
            GraphemeClass::Prepend
        }
        C::LetterModifier if matches!(value, 0xFF9E..=0xFF9F) => GraphemeClass::Extend,
        C::MarkSpacing
            if EXTENDING_SPACING_MARKS.contains(&value) || matches!(value, 0x1D16E..=0x1D172) =>
        {
            GraphemeClass::Extend
        }
        C::MarkSpacing => GraphemeClass::SpacingMark,
        C::MarkEnclosing | C::MarkNonspacing => GraphemeClass::Extend,
        C::SymbolOther if matches!(value, 0x1F1E6..=0x1F1FF) => GraphemeClass::RegionalIndicator,
        C::SymbolModifier if matches!(value, 0x1F3FB..=0x1F3FF) => GraphemeClass::Extend,
        _ => GraphemeClass::Other,
    }
}

// Leading and trailing jamo kinds (0 = L, 1 = V, 2 = T) used by Pango's Hangul join rule.
fn jamo_edges(scalar: char) -> Option<(u8, u8)> {
    let value = scalar as u32;
    match hangul_syllable_lv(value) {
        Some(lv) => Some((0, if lv { 1 } else { 2 })),
        None => range_value(JAMO_RANGES, value),
    }
}

fn pango_paragraph_boundaries(scalars: &[char], output: &mut [bool]) {
    let mut previous = GraphemeClass::Other;
    let mut previous_scalar = '\0';
    let mut previous_jamo = None;
    let mut regional_odd = false;
    let mut pictographic_context = false;
    let mut conjunct = 0u8;
    for (index, scalar) in scalars.iter().copied().enumerate() {
        let class = pango_grapheme_class(scalar);
        let next = scalars.get(index + 1).copied().unwrap_or('\u{2029}');
        let pictographic = extended_pictographic(scalar as u32);
        if pictographic_context {
            pictographic_context = class == GraphemeClass::Extend
                || (class == GraphemeClass::Zwj
                    && (extended_pictographic(previous_scalar as u32)
                        || previous == GraphemeClass::Extend))
                || (previous == GraphemeClass::Zwj && pictographic);
        }
        let current_jamo = jamo_edges(scalar);
        let hangul_join = previous_jamo.zip(current_jamo).is_some_and(
            |((_, previous_end), (current_start, _))| {
                previous_end == current_start || previous_end + 1 == current_start
            },
        );
        let conjunct_type = conjunct_class(scalar as u32);
        let mut boundary = !(previous == GraphemeClass::RegionalIndicator
            && class == GraphemeClass::RegionalIndicator
            && regional_odd
            || pictographic && previous == GraphemeClass::Zwj && pictographic_context);
        // Preserve the pinned engine's state transitions, including its lookahead
        // reset; this profile is separate from the normative UAX29 constructor.
        if conjunct != 0 {
            if conjunct == 2 && conjunct_type == ConjunctClass::Consonant {
                conjunct = 1;
                boundary = false;
            }
            if conjunct_type == ConjunctClass::Extend
                && conjunct_class(next as u32) != ConjunctClass::Linker
            {
                conjunct = 0;
            }
        }
        if previous == GraphemeClass::Prepend
            || matches!(
                class,
                GraphemeClass::SpacingMark | GraphemeClass::Extend | GraphemeClass::Zwj
            )
            || (hangul_join
                && matches!(
                    cursor_category(scalar as u32),
                    CursorCategory::LetterOther | CursorCategory::Unassigned
                ))
        {
            boundary = false;
        }
        if control(previous) || control(class) {
            boundary = true;
        }
        if scalar == '\n' && previous_scalar == '\r' {
            boundary = false;
        }
        output[index] = boundary;
        if pictographic {
            pictographic_context = true;
        }
        if conjunct == 1
            && conjunct_class(previous_scalar as u32) != ConjunctClass::Extend
            && conjunct_type == ConjunctClass::Linker
        {
            conjunct = 2;
        }
        if conjunct == 0 && conjunct_type == ConjunctClass::Consonant {
            conjunct = 1;
        }
        regional_odd = class == GraphemeClass::RegionalIndicator
            && (!regional_odd || previous != GraphemeClass::RegionalIndicator);
        previous = class;
        previous_scalar = scalar;
        previous_jamo = current_jamo;
    }
    output[0] = true;
    output[scalars.len()] = true;
}

#[derive(Clone, Copy)]
struct CursorParen {
    index: usize,
    script: u16,
}

pub(crate) fn script_ranges(scalars: &[char]) -> Vec<(std::ops::Range<usize>, u16)> {
    let mut output = Vec::new();
    let mut stack: Vec<CursorParen> = Vec::with_capacity(MAX_SCRIPT_PAREN_DEPTH);
    let mut position = 0;
    while position < scalars.len() {
        let start = position;
        let mut inherited_stack = stack.len() as isize - 1;
        let mut script = SCRIPT_COMMON;
        while position < scalars.len() {
            let scalar = scalars[position];
            let mut current = cursor_script(scalar);
            let pair = if current == SCRIPT_COMMON {
                PAIRED_CHARACTERS.binary_search(&(scalar as u32)).ok()
            } else {
                None
            };
            if let Some(pair) = pair {
                if pair % 2 == 0 {
                    if stack.len() == MAX_SCRIPT_PAREN_DEPTH {
                        stack.clear();
                    }
                    stack.push(CursorParen {
                        index: pair,
                        script,
                    });
                } else {
                    let matching = stack.iter().rposition(|open| open.index == (pair & !1));
                    stack.truncate(matching.map_or(0, |index| index + 1));
                    inherited_stack = inherited_stack.min(stack.len() as isize - 1);
                    if let Some(open) = stack.last() {
                        current = open.script;
                    }
                }
            }
            if real_script(script)
                && real_script(current)
                && script != current
                && !cluster_extender(scalar)
            {
                break;
            }
            if !real_script(script) && real_script(current) {
                script = current;
                while inherited_stack < stack.len() as isize - 1 {
                    inherited_stack += 1;
                    stack[inherited_stack as usize].script = script;
                }
            }
            if pair.is_some_and(|pair| pair % 2 != 0) && !stack.is_empty() {
                stack.pop();
                inherited_stack = inherited_stack.min(stack.len() as isize - 1);
            }
            position += 1;
        }
        output.push((start..position, script));
    }
    output
}

fn mandatory_cursor_break(scalars: &[char], offset: usize) -> bool {
    offset == scalars.len()
        || offset > 0
            && match scalars[offset - 1] {
                '\r' => scalars.get(offset) != Some(&'\n'),
                '\n' | '\u{000B}' | '\u{000C}' | '\u{0085}' | '\u{2028}' | '\u{2029}' => true,
                _ => false,
            }
}

fn tailor_indic_cursors(scalars: &[char], boundaries: &mut [bool], script: u16) {
    let mut conjunct = false;
    for (index, scalar) in scalars.iter().copied().enumerate() {
        let previous = index.checked_sub(1).map_or('\0', |index| scalars[index]);
        let next = scalars.get(index + 1).copied().unwrap_or('\0');
        let next_next = scalars.get(index + 2).copied().unwrap_or('\0');
        let mut suppress = |offset| {
            if !mandatory_cursor_break(scalars, offset) {
                boundaries[offset] = false;
            }
        };
        if script == SCRIPT_SINHALA {
            if matches!(
                (scalar, next),
                ('\u{0DCA}', '\u{200D}') | ('\u{200D}', '\u{0DCA}')
            ) {
                suppress(index);
                suppress(index + 1);
                conjunct = true;
            } else if conjunct
                && matches!(previous, '\u{200D}' | '\u{0DCA}')
                && ('\u{0D9A}'..='\u{0DC6}').contains(&scalar)
            {
                suppress(index);
                conjunct = false;
            } else if !conjunct && previous == '\u{0DCA}' && scalar != '\u{200D}' {
                boundaries[index] = true;
            }
        } else if previous != '\0' && matches!(scalar, '\u{200D}' | '\u{200C}') {
            suppress(index);
            if next != '\0' {
                suppress(index + 1);
                if next_next != '\0' && INDIC_VIRAMAS.contains(&(next as u32)) {
                    suppress(index + 2);
                }
            }
        }
    }
}

// Shared GTK-profile input check: no NUL, at most scalar_limit scalars and, when given,
// strictly increasing paragraph starts beginning at zero.
fn paragraph_scalars(
    text: &str,
    scalar_limit: usize,
    paragraph_starts: Option<&[usize]>,
) -> Result<Vec<char>, CursorBoundaryError> {
    if text.contains('\0') {
        return Err(CursorBoundaryError::InvalidText);
    }
    let scalars: Vec<char> = text.chars().collect();
    if scalars.len() > scalar_limit {
        return Err(CursorBoundaryError::Limit);
    }
    if paragraph_starts.is_some_and(|starts| {
        starts.first() != Some(&0)
            || starts.last().is_some_and(|last| *last > scalars.len())
            || starts.windows(2).any(|pair| pair[0] >= pair[1])
    }) {
        return Err(CursorBoundaryError::InvalidOffset);
    }
    Ok(scalars)
}

fn paragraph_end(starts: &[usize], index: usize, count: usize) -> usize {
    starts.get(index + 1).copied().unwrap_or(count)
}

impl TextCursorMap {
    pub fn for_gtk_text(text: &str, scalar_limit: usize) -> Result<Self, CursorBoundaryError> {
        Self::gtk_profile(text, scalar_limit, true, None)
    }

    pub fn for_gtk_paragraph(text: &str, scalar_limit: usize) -> Result<Self, CursorBoundaryError> {
        Self::gtk_profile(text, scalar_limit, false, None)
    }

    /// Explicit scalar paragraph starts preserve a buffer's insertion-history
    /// topology, including adjacent CR/LF stored in separate paragraphs.
    pub fn for_gtk_paragraph_starts(
        text: &str,
        scalar_limit: usize,
        paragraph_starts: &[usize],
    ) -> Result<Self, CursorBoundaryError> {
        Self::gtk_profile(text, scalar_limit, false, Some(paragraph_starts))
    }

    fn gtk_profile(
        text: &str,
        scalar_limit: usize,
        split_paragraphs: bool,
        paragraph_starts: Option<&[usize]>,
    ) -> Result<Self, CursorBoundaryError> {
        let scalars = paragraph_scalars(text, scalar_limit, paragraph_starts)?;
        let count = scalars.len();
        let starts = match paragraph_starts {
            Some(starts) => starts.to_vec(),
            None if split_paragraphs => std::iter::once(0)
                .chain((0..count).filter_map(|index| {
                    let end = match scalars[index] {
                        '\n' | '\u{2029}' => true,
                        '\r' => scalars.get(index + 1) != Some(&'\n'),
                        _ => false,
                    };
                    (end && index + 1 < count).then_some(index + 1)
                }))
                .collect(),
            None => vec![0],
        };
        let mut boundaries = vec![false; count + 1];
        let mut backspace = vec![false; count + 1];
        for (index, &start) in starts.iter().enumerate() {
            let end = paragraph_end(&starts, index, count);
            let paragraph = &scalars[start..end];
            let flags = &mut boundaries[start..=end];
            pango_paragraph_boundaries(paragraph, flags);
            let deletion = &mut backspace[start..=end];
            paragraph_backspace_flags(paragraph, flags, deletion);
            for (range, script) in script_ranges(paragraph) {
                tailor_backspace_flags(
                    &paragraph[range.clone()],
                    &mut deletion[range.start..=range.end],
                    script,
                );
                if INDIC_SCRIPTS.contains(&script) {
                    let original_start = flags[range.start];
                    tailor_indic_cursors(
                        &paragraph[range.clone()],
                        &mut flags[range.start..=range.end],
                        script,
                    );
                    flags[range.start] |= original_start;
                }
            }
        }
        let scalar_bytes = scalar_byte_offsets(text);
        let boundaries = (0..=count)
            .filter(|offset| boundaries[*offset])
            .map(|scalar_offset| CursorBoundary {
                byte_offset: scalar_bytes[scalar_offset],
                scalar_offset,
            })
            .collect();
        Ok(Self {
            boundaries,
            scalar_bytes,
            backspace: Some(backspace),
        })
    }
}

fn paragraph_backspace_flags(scalars: &[char], boundaries: &[bool], output: &mut [bool]) {
    let mut base = '\0';
    for index in 0..=scalars.len() {
        if boundaries[index] {
            let previous = index.checked_sub(1).map(|index| scalars[index] as u32);
            output[index] = !unsorted_contains(WHOLE_CLUSTER_BASE_RANGES, base as u32)
                && !property_contains(EMOJI_BASE_RANGES, base as u32)
                || previous
                    .is_some_and(|scalar| property_contains(DEPENDENT_BACKSPACE_RANGES, scalar));
        }
        if let Some(scalar) = scalars.get(index).copied() {
            if !is_unicode_mark(scalar) {
                base = scalar;
            }
        }
    }
}

fn tailor_backspace_flags(scalars: &[char], output: &mut [bool], script: u16) {
    for (index, scalar) in scalars.iter().copied().enumerate() {
        let current = scalar as u32;
        let previous = index.checked_sub(1).map(|index| scalars[index] as u32);
        let composite = if script == SCRIPT_ARABIC {
            ARABIC_COMPOSITE_RANGE.contains(&current)
                || previous == Some(ARABIC_ALEF) && ARABIC_ALEF_MARKS.contains(&current)
                || current == ARABIC_HAMZA_ABOVE
                    && matches!(previous, Some(ARABIC_WAW | ARABIC_YEH))
        } else {
            INDIC_SCRIPTS.contains(&script) && unsorted_contains(INDIC_COMPOSITE_RANGES, current)
        };
        if composite {
            output[index + 1] = false;
        }
    }
}

const SCRIPT_ARABIC: u16 = 6;
const ARABIC_ALEF: u32 = 0x0627;
const ARABIC_WAW: u32 = 0x0648;
const ARABIC_YEH: u32 = 0x064A;
const ARABIC_HAMZA_ABOVE: u32 = 0x0654;
const ARABIC_COMPOSITE_RANGE: std::ops::RangeInclusive<u32> = 0x0622..=0x0626;
const ARABIC_ALEF_MARKS: std::ops::RangeInclusive<u32> = 0x0653..=0x0655;
const WHOLE_CLUSTER_BASE_RANGES: &[(u32, u32)] = &[
    (0x0020, 0x02AF),
    (0x1E00, 0x1EFF),
    (0x0400, 0x052F),
    (0x0370, 0x03FF),
    (0x1F00, 0x1FFF),
    (0x3040, 0x30FF),
    (0xAC00, 0xD7A3),
    (0x2200, 0x22FF),
];
const INDIC_COMPOSITE_RANGES: &[(u32, u32)] = &[
    (0x09DC, 0x09DF),
    (0x0958, 0x095F),
    (0x0931, 0x0931),
    (0x0CC7, 0x0CC8),
    (0x0CCA, 0x0CCB),
    (0x0BCA, 0x0BCC),
    (0x0C47, 0x0C48),
    (0x0B48, 0x0B48),
    (0x0B4B, 0x0B4C),
    (0x0A59, 0x0A5C),
    (0x0A5E, 0x0A5E),
    (0x0A33, 0x0A33),
    (0x0A36, 0x0A36),
    (0x09CB, 0x09CC),
    (0x0D4A, 0x0D4C),
];

// Paragraph-bounded start/end positions shared by the word and sentence maps.
#[derive(Debug)]
struct SpanIndex {
    paragraphs: Vec<usize>,
    starts: Vec<usize>,
    ends: Vec<usize>,
}

impl SpanIndex {
    fn new(paragraphs: &[usize], flags: impl Iterator<Item = (bool, bool)>) -> Self {
        let mut index = Self {
            paragraphs: paragraphs.to_vec(),
            starts: Vec::new(),
            ends: Vec::new(),
        };
        for (offset, (start, end)) in flags.enumerate() {
            if start {
                index.starts.push(offset);
            }
            if end {
                index.ends.push(offset);
            }
        }
        index
    }

    fn inside(&self, offset: usize) -> bool {
        let line = self.paragraphs.partition_point(|start| *start <= offset) - 1;
        let minimum = self.paragraphs[line];
        let start = self.starts[..self.starts.partition_point(|start| *start <= offset)]
            .last()
            .copied()
            .filter(|start| *start >= minimum);
        let end = self.ends[..self.ends.partition_point(|end| *end <= offset)]
            .last()
            .copied()
            .filter(|end| *end >= minimum);
        start.is_some_and(|start| end.is_none_or(|end| start >= end))
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TextSentenceFlags {
    pub boundary: bool,
    pub start: bool,
    pub end: bool,
}

/// GTK-profile sentence attributes keep exact paragraph topology. Word-boundary state only gates
/// the pinned Pango sentence rules; no word starts/ends or dictionary segmentation are claimed.
#[derive(Debug)]
pub struct TextSentenceMap {
    flags: Vec<TextSentenceFlags>,
    spans: SpanIndex,
}

impl TextSentenceMap {
    pub fn for_gtk_paragraph_starts(
        text: &str,
        scalar_limit: usize,
        paragraph_starts: &[usize],
    ) -> Result<Self, CursorBoundaryError> {
        let scalars = paragraph_scalars(text, scalar_limit, Some(paragraph_starts))?;
        let count = scalars.len();
        let mut flags = vec![TextSentenceFlags::default(); count + 1];
        for (index, &start) in paragraph_starts.iter().enumerate() {
            let end = paragraph_end(paragraph_starts, index, count);
            let paragraph = &scalars[start..end];
            let mut cursor_flags = vec![false; paragraph.len() + 1];
            pango_paragraph_boundaries(paragraph, &mut cursor_flags);
            sentence_paragraph(paragraph, &cursor_flags, &mut flags[start..=end]);
        }
        let spans = SpanIndex::new(paragraph_starts, flags.iter().map(|f| (f.start, f.end)));
        Ok(Self { flags, spans })
    }

    pub fn scalar_count(&self) -> usize {
        self.flags.len() - 1
    }

    pub fn flags_at(&self, offset: usize) -> Result<TextSentenceFlags, CursorBoundaryError> {
        self.flags
            .get(offset)
            .copied()
            .ok_or(CursorBoundaryError::InvalidOffset)
    }

    pub fn inside_sentence(&self, offset: usize) -> Result<bool, CursorBoundaryError> {
        self.flags_at(offset)?;
        Ok(self.spans.inside(offset))
    }

    pub(crate) fn move_sentence(
        &self,
        offset: usize,
        steps: usize,
        forward: bool,
    ) -> Result<(usize, bool), CursorBoundaryError> {
        self.flags_at(offset)?;
        if steps == 0 {
            return Ok((offset, false));
        }
        let (starts, ends) = (&self.spans.starts, &self.spans.ends);
        let target = if forward {
            let first = ends.partition_point(|end| *end <= offset);
            if first == ends.len() {
                return Ok((offset, false));
            }
            ends[first.saturating_add(steps - 1).min(ends.len() - 1)]
        } else {
            let before = starts.partition_point(|start| *start < offset);
            if before == 0 {
                return Ok((offset, false));
            }
            starts[before.saturating_sub(steps)]
        };
        Ok((target, target != offset && target < self.scalar_count()))
    }
}

// Checked libdatrie2 images load lazily from caller defaults, with no native library or global
// dictionary. From libthai0.1.29/libdatrie0.2.13 (Theppitak Karoonboonyanan), LGPL-2.1-or-later.
const THAI_DICTIONARY_FILENAME: &str = "thbrk.tri";
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const THAI_DICTIONARY_OPEN_NONBLOCK: i32 = 0o4000;
const THAI_DEFAULT_DIRECTORY: &str = match option_env!("HEX_TOOLKIT_THAI_DICTDIR") {
    Some(directory) => directory,
    None => "/usr/share/libthai",
};
pub const DEFAULT_TEXT_LANGUAGE: &str = "c";
const WORD_LOCALE_VARIABLES: [&str; 3] = ["LC_ALL", "LC_CTYPE", "LANG"];
const THAI_ALPHABET_SYMBOLS: usize = 255;
const THAI_RECOVERY_WORDS: usize = 3;
const THAI_ACRONYM_FRAGMENT: usize = 3;
const THAI_TIS_ERROR: u8 = 0xFF;
const THAI_ALPHA_SIGNATURE: u32 = 0xD9FC_D9FC;
const THAI_ARRAY_SIGNATURE: u32 = 0xDAFC_DAFC;
const THAI_TAIL_SIGNATURE: u32 = 0xDFFC_DFFC;
const THAI_TRIE_ROOT: usize = 2;
const THAI_TAIL_FIRST: usize = 1;
const THAI_TAIL_OCCUPIED: i32 = -1;
const THAI_UNICODE_TIS_DELTA: u32 = 0x0D60;
const THAI_KO_KAI: u8 = 0xA1;
const THAI_RU: u8 = 0xC4;
const THAI_LU: u8 = 0xC6;
const THAI_O_ANG: u8 = 0xCD;
const THAI_WO_WAEN: u8 = 0xC7;
const THAI_HAN_AKAT: u8 = 0xD1;
const THAI_SARA_UEE: u8 = 0xD7;
const THAI_SARA_E: u8 = 0xE0;
const THAI_SARA_AE: u8 = 0xE1;
const THAI_SARA_AA: u8 = 0xD2;
const THAI_SARA_A: u8 = 0xD0;
const THAI_MAITAIKHU: u8 = 0xE7;
const THAI_THANTHAKHAT: u8 = 0xEC;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ThaiDictionaryError {
    InvalidData,
    UnsupportedText { scalar: usize },
    UnknownWord,
}

impl std::fmt::Display for ThaiDictionaryError {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(output, "Thai dictionary operation failed: {self:?}")
    }
}

impl std::error::Error for ThaiDictionaryError {}

/// Caller-owned startup locale and dictionary search policy. A loaded dictionary is immutable
/// and shared; a failed load is retried on the next request. Construction reads no file.
#[derive(Debug)]
pub struct TextWordDefaults {
    language: Result<String, CursorBoundaryError>,
    directories: Vec<std::path::PathBuf>,
    loaded: std::cell::OnceCell<std::rc::Rc<TextThaiDictionary>>,
}

impl Default for TextWordDefaults {
    fn default() -> Self {
        Self::from_environment()
    }
}

impl TextWordDefaults {
    pub fn new(
        locale: &str,
        directories: &[std::path::PathBuf],
    ) -> Result<Self, CursorBoundaryError> {
        let language = crate::text_attributes::canonical_language(locale)
            .map_err(|_| CursorBoundaryError::InvalidText)?;
        Ok(Self {
            language: Ok(language),
            directories: directories.to_vec(),
            loaded: std::cell::OnceCell::new(),
        })
    }

    pub fn from_environment() -> Self {
        let locale = WORD_LOCALE_VARIABLES
            .iter()
            .find_map(|name| std::env::var_os(name).filter(|value| !value.is_empty()))
            .unwrap_or_else(|| DEFAULT_TEXT_LANGUAGE.into());
        let language = crate::text_attributes::canonical_language_bytes(locale.as_encoded_bytes())
            .map_err(|_| CursorBoundaryError::InvalidText);
        let directories = std::env::var_os("LIBTHAI_DICTDIR")
            .into_iter()
            .map(std::path::PathBuf::from)
            .chain([std::path::PathBuf::from(THAI_DEFAULT_DIRECTORY)])
            .collect();
        Self {
            language,
            directories,
            loaded: std::cell::OnceCell::new(),
        }
    }

    /// pango_language_get_default after gtk_init: the environment locale when init installed a
    /// loadable one, else "c"; a context init never chose a locale for reads the environment.
    pub fn from_translations(translations: &crate::localization::TranslationContext) -> Self {
        let mut defaults = Self::from_environment();
        let c_locale = match translations.selected_message_locale() {
            Some(locale) => {
                matches!(locale.as_str(), "C" | "POSIX")
                    || !crate::local_time::LocaleTime::environment_locale_loads()
            }
            None => false,
        };
        if c_locale {
            defaults.language = Ok(DEFAULT_TEXT_LANGUAGE.to_owned());
        }
        defaults
    }

    pub fn language(&self) -> Result<&str, CursorBoundaryError> {
        self.language
            .as_ref()
            .map(String::as_str)
            .map_err(|error| *error)
    }

    fn load_dictionary(&self) -> Option<std::rc::Rc<TextThaiDictionary>> {
        if let Some(loaded) = self.loaded.get() {
            return Some(loaded.clone());
        }
        let dictionary = self.directories.iter().find_map(|directory| {
            let directory = if directory.as_os_str().is_empty() {
                std::path::Path::new(std::path::MAIN_SEPARATOR_STR)
            } else {
                directory.as_path()
            };
            read_thai_dictionary(&directory.join(THAI_DICTIONARY_FILENAME))
        })?;
        Some(
            self.loaded
                .get_or_init(|| std::rc::Rc::new(dictionary))
                .clone(),
        )
    }
}

pub fn get_default_language(defaults: &TextWordDefaults) -> Result<&str, CursorBoundaryError> {
    defaults.language()
}

fn read_thai_dictionary(path: &std::path::Path) -> Option<TextThaiDictionary> {
    use std::io::Read;
    if !std::fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Reject a raced-in FIFO without blocking the caller before descriptor inspection.
        options.custom_flags(THAI_DICTIONARY_OPEN_NONBLOCK);
    }
    let mut file = options.open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    TextThaiDictionary::from_tri_bytes(&bytes).ok()
}

#[derive(Debug)]
pub struct TextThaiDictionary {
    alphabet: Vec<(u32, u32, u8)>,
    cells: Vec<(i32, i32)>,
    tails: Vec<Option<Vec<u8>>>,
}

#[derive(Clone, Copy)]
enum ThaiTrieState {
    Array(usize),
    Tail { index: usize, position: usize },
}

struct ThaiTrieReader<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl ThaiTrieReader<'_> {
    fn take(&mut self, length: usize) -> Result<&[u8], ThaiDictionaryError> {
        let value = self
            .bytes
            .get(self.position..self.position + length)
            .ok_or(ThaiDictionaryError::InvalidData)?;
        self.position += length;
        Ok(value)
    }

    fn u32(&mut self) -> Result<u32, ThaiDictionaryError> {
        let bytes = self.take(4)?;
        Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn i32(&mut self) -> Result<i32, ThaiDictionaryError> {
        Ok(self.u32()? as i32)
    }

    fn count(&mut self) -> Result<usize, ThaiDictionaryError> {
        usize::try_from(self.i32()?).map_err(|_| ThaiDictionaryError::InvalidData)
    }

    fn signature(&mut self, expected: u32) -> Result<(), ThaiDictionaryError> {
        if self.u32()? == expected {
            Ok(())
        } else {
            Err(ThaiDictionaryError::InvalidData)
        }
    }
}

impl TextThaiDictionary {
    pub fn from_tri_bytes(bytes: &[u8]) -> Result<Self, ThaiDictionaryError> {
        use ThaiDictionaryError::InvalidData;
        let mut input = ThaiTrieReader { bytes, position: 0 };
        input.signature(THAI_ALPHA_SIGNATURE)?;
        let count = input.count()?;
        let mut alphabet = Vec::new();
        // Symbol zero is the terminator; mapped ranges must fit the remaining byte symbols.
        let mut symbol = 1_usize;
        for _ in 0..count {
            let begin = input.u32()?;
            let end = input.u32()?;
            if begin > end || alphabet.last().is_some_and(|(_, last, _)| *last >= begin) {
                return Err(InvalidData);
            }
            let length = u64::from(end - begin) + 1;
            if symbol as u64 + length > THAI_ALPHABET_SYMBOLS as u64 + 1 {
                return Err(InvalidData);
            }
            alphabet.push((begin, end, symbol as u8));
            symbol += length as usize;
        }
        input.signature(THAI_ARRAY_SIGNATURE)?;
        let count = input.count()?;
        if count <= THAI_TRIE_ROOT {
            return Err(InvalidData);
        }
        let mut cells = vec![(THAI_ARRAY_SIGNATURE as i32, count as i32)];
        for _ in 1..count {
            cells.push((input.i32()?, input.i32()?));
        }
        input.signature(THAI_TAIL_SIGNATURE)?;
        let _first_free = input.i32()?;
        let count = input.count()?;
        let mut tails = Vec::new();
        for _ in 0..count {
            let next_free = input.i32()?;
            let _data = input.i32()?;
            let length = input.take(2)?;
            let length = usize::try_from(i16::from_be_bytes([length[0], length[1]]))
                .map_err(|_| InvalidData)?;
            let suffix = input.take(length)?;
            if next_free < THAI_TAIL_OCCUPIED
                || suffix
                    .iter()
                    .any(|value| *value == 0 || usize::from(*value) >= symbol)
            {
                return Err(InvalidData);
            }
            tails.push((next_free == THAI_TAIL_OCCUPIED).then(|| [suffix, &[0]].concat()));
        }
        if input.position != bytes.len() || cells[THAI_TRIE_ROOT].0 <= 0 {
            return Err(InvalidData);
        }
        let dictionary = Self {
            alphabet,
            cells,
            tails,
        };
        let invalid_cell = |(base, check): &(i32, i32)| {
            *check > 0
                && (*check as usize >= dictionary.cells.len()
                    || *base < 0 && dictionary.tail_index(*base).is_none())
        };
        if dictionary
            .cells
            .iter()
            .skip(THAI_TRIE_ROOT)
            .any(invalid_cell)
        {
            return Err(InvalidData);
        }
        Ok(dictionary)
    }

    fn symbol(&self, scalar: u32) -> Option<u8> {
        if scalar == 0 {
            return Some(0);
        }
        let index = self.alphabet.partition_point(|range| range.1 < scalar);
        self.alphabet
            .get(index)
            .filter(|range| range.0 <= scalar)
            .map(|range| range.2 + (scalar - range.0) as u8)
    }

    fn tail_index(&self, base: i32) -> Option<usize> {
        let index = usize::try_from(base.checked_neg()?)
            .ok()?
            .checked_sub(THAI_TAIL_FIRST)?;
        self.tails.get(index)?.as_ref().map(|_| index)
    }

    // from_tri_bytes validated every reachable array base and tail link.
    fn walk(&self, state: ThaiTrieState, scalar: u32) -> Option<ThaiTrieState> {
        let symbol = self.symbol(scalar)?;
        match state {
            ThaiTrieState::Array(index) => {
                let next = (self.cells[index].0 as usize).checked_add(usize::from(symbol))?;
                let (base, check) = *self.cells.get(next)?;
                if usize::try_from(check).ok() != Some(index) {
                    return None;
                }
                Some(if base < 0 {
                    ThaiTrieState::Tail {
                        index: self.tail_index(base)?,
                        position: 0,
                    }
                } else {
                    ThaiTrieState::Array(next)
                })
            }
            ThaiTrieState::Tail { index, position } => {
                let suffix = self.tails[index].as_ref()?;
                (suffix.get(position) == Some(&symbol)).then_some(ThaiTrieState::Tail {
                    index,
                    position: position + usize::from(symbol != 0),
                })
            }
        }
    }

    fn is_terminal(&self, state: ThaiTrieState) -> bool {
        self.walk(state, 0).is_some()
    }

    pub fn word_breaks(&self, text: &str) -> Result<Vec<usize>, ThaiDictionaryError> {
        let scalars: Vec<char> = text.chars().collect();
        thai_breaks_for_run(Some(self), &scalars)
    }

    fn segment_chunk(&self, scalars: &[char]) -> Result<Vec<usize>, ThaiDictionaryError> {
        if scalars.is_empty() {
            return Ok(Vec::new());
        }
        let hints = thai_break_hints(scalars)?;
        let mut pool = vec![ThaiBreakShot {
            state: ThaiTrieState::Array(THAI_TRIE_ROOT),
            position: 0,
            breaks: Vec::new(),
            identity: 0,
            penalty: 0,
        }];
        let mut identity = 1_usize;
        let mut best: Option<ThaiBreakShot> = None;
        let mut recovered_history = None;
        while !pool.is_empty() {
            let index = (0..pool.len())
                .min_by_key(|index| pool[*index].last_break())
                .unwrap_or(0);
            let mut shot = pool.remove(index);
            let initial = shot.position;
            let mut position = initial;
            let mut terminal;
            let mut keep = true;
            let mut recovered = false;
            loop {
                let next = self.walk(shot.state, u32::from(scalars[position]));
                position += 1;
                let Some(next) = next else {
                    terminal = false;
                    let resumed =
                        self.recover_chunk(scalars, &hints, initial + 1, &mut recovered_history);
                    let until = resumed.unwrap_or(scalars.len());
                    shot.penalty += until - shot.last_break();
                    position = until;
                    if resumed.is_some() {
                        recovered = true;
                    } else {
                        shot.breaks.push(position);
                        keep = false;
                    }
                    break;
                };
                shot.state = next;
                terminal = self.is_terminal(shot.state);
                if position == scalars.len() {
                    if !terminal {
                        shot.penalty += scalars.len() - shot.last_break();
                        shot.breaks.push(scalars.len());
                        keep = false;
                    }
                    break;
                }
                if terminal && hints[position] {
                    break;
                }
            }
            shot.position = position;
            let forked = keep
                && terminal
                && position < scalars.len()
                && !matches!(shot.state, ThaiTrieState::Tail { .. });
            if keep && (terminal || recovered) {
                if forked {
                    let mut continuation = shot.clone();
                    continuation.identity = identity;
                    identity += 1;
                    pool.insert(index, continuation);
                }
                shot.state = ThaiTrieState::Array(THAI_TRIE_ROOT);
                shot.breaks.push(position);
            }
            if !keep || position == scalars.len() {
                let wins = best.as_ref().is_none_or(|best| {
                    position > best.position
                        || position == best.position
                            && (shot.penalty, shot.breaks.len())
                                <= (best.penalty, best.breaks.len())
                });
                if wins {
                    best = Some(shot);
                }
                continue;
            }
            // Among paths sharing the newest break, keep only the lowest penalty and break count.
            let latest = shot.breaks.last().copied();
            let mut winner = shot.identity;
            let mut score = (shot.penalty, shot.breaks.len());
            pool.insert(if forked { 0 } else { index.min(pool.len()) }, shot);
            for candidate in &pool {
                let candidate_score = (candidate.penalty, candidate.breaks.len());
                if candidate.breaks.last().copied() == latest && candidate_score < score {
                    winner = candidate.identity;
                    score = candidate_score;
                }
            }
            pool.retain(|candidate| {
                candidate.breaks.last().copied() != latest || candidate.identity == winner
            });
        }
        let mut best = best.ok_or(ThaiDictionaryError::UnknownWord)?.breaks;
        if best.last() == Some(&scalars.len()) {
            best.pop();
        }
        Ok(best)
    }

    fn recover_chunk(
        &self,
        scalars: &[char],
        hints: &[bool],
        mut position: usize,
        history: &mut Option<(usize, usize)>,
    ) -> Option<usize> {
        while position < scalars.len() && !hints[position] {
            position += 1;
        }
        if let Some((_, recovered)) = history.filter(|(previous, _)| *previous == position) {
            return Some(recovered);
        }
        let candidate = (position..scalars.len()).find(|candidate| {
            hints[*candidate]
                && self.has_recovery_words(&scalars[*candidate..], &hints[*candidate..])
        })?;
        *history = Some((position, candidate));
        Some(candidate)
    }

    // Pinned 0.1.29 compares a candidate-relative endpoint with the input NUL; for p>=1 it cannot
    // match, so only the three-known-word criterion admits recovery.
    fn has_recovery_words(&self, scalars: &[char], hints: &[bool]) -> bool {
        let mut pending = vec![(0_usize, 0_usize)];
        while let Some((start, words)) = pending.pop() {
            let mut state = ThaiTrieState::Array(THAI_TRIE_ROOT);
            for position in start..scalars.len() {
                let Some(next) = self.walk(state, u32::from(scalars[position])) else {
                    break;
                };
                state = next;
                let after = position + 1;
                if self.is_terminal(state) && (after == scalars.len() || hints[after]) {
                    if words + 1 == THAI_RECOVERY_WORDS {
                        return true;
                    }
                    if after < scalars.len() {
                        pending.push((after, words + 1));
                    }
                }
            }
        }
        false
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
#[repr(usize)]
enum ThaiBreakClass {
    Thai,
    Alpha,
    Number,
    NoBefore,
    NoAfter,
    NoBreak,
    Mandatory,
    Space,
    Quote,
    Hyphen,
    Close,
    NumericNoBefore,
    Currency,
    NumericNoBreak,
    Terminator,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ThaiBreakOperation {
    Prohibited,
    Allowed,
    Indirect,
}

#[rustfmt::skip]
const THAI_BREAK_CLASSES: [ThaiBreakClass; 256] = [
    ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore,
    ThaiBreakClass::NoBefore, ThaiBreakClass::Space, ThaiBreakClass::Mandatory, ThaiBreakClass::Mandatory, ThaiBreakClass::Mandatory, ThaiBreakClass::Mandatory, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore,
    ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore,
    ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore,
    ThaiBreakClass::Space, ThaiBreakClass::NoBefore, ThaiBreakClass::Quote, ThaiBreakClass::Quote, ThaiBreakClass::Currency, ThaiBreakClass::NumericNoBefore, ThaiBreakClass::Alpha, ThaiBreakClass::Quote,
    ThaiBreakClass::NoAfter, ThaiBreakClass::Close, ThaiBreakClass::Alpha, ThaiBreakClass::Currency, ThaiBreakClass::NumericNoBreak, ThaiBreakClass::Hyphen, ThaiBreakClass::NumericNoBreak, ThaiBreakClass::NoBefore,
    ThaiBreakClass::Number, ThaiBreakClass::Number, ThaiBreakClass::Number, ThaiBreakClass::Number, ThaiBreakClass::Number, ThaiBreakClass::Number, ThaiBreakClass::Number, ThaiBreakClass::Number,
    ThaiBreakClass::Number, ThaiBreakClass::Number, ThaiBreakClass::NumericNoBreak, ThaiBreakClass::NumericNoBreak, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::NoBefore,
    ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha,
    ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha,
    ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha,
    ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::NoAfter, ThaiBreakClass::Currency, ThaiBreakClass::Close, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha,
    ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha,
    ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha,
    ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha,
    ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::Alpha, ThaiBreakClass::NoAfter, ThaiBreakClass::Space, ThaiBreakClass::Close, ThaiBreakClass::Alpha, ThaiBreakClass::NoBefore,
    ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore,
    ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore,
    ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore,
    ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore,
    ThaiBreakClass::NoBreak, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai,
    ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai,
    ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai,
    ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai,
    ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai,
    ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::NoBefore,
    ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai,
    ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::Currency,
    ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::NoBefore, ThaiBreakClass::Thai,
    ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Thai, ThaiBreakClass::Alpha,
    ThaiBreakClass::Number, ThaiBreakClass::Number, ThaiBreakClass::Number, ThaiBreakClass::Number, ThaiBreakClass::Number, ThaiBreakClass::Number, ThaiBreakClass::Number, ThaiBreakClass::Number,
    ThaiBreakClass::Number, ThaiBreakClass::Number, ThaiBreakClass::Terminator, ThaiBreakClass::Terminator, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore, ThaiBreakClass::NoBefore,
];

#[rustfmt::skip]
const THAI_BREAK_OPERATIONS: [[ThaiBreakOperation; 15]; 15] = [
    [ThaiBreakOperation::Indirect, ThaiBreakOperation::Allowed, ThaiBreakOperation::Indirect, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Allowed, ThaiBreakOperation::Indirect, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Indirect, ThaiBreakOperation::Indirect, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Indirect, ThaiBreakOperation::Allowed, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Indirect],
    [ThaiBreakOperation::Allowed, ThaiBreakOperation::Indirect, ThaiBreakOperation::Indirect, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Indirect, ThaiBreakOperation::Indirect, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Indirect, ThaiBreakOperation::Indirect, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Indirect, ThaiBreakOperation::Indirect, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Indirect],
    [ThaiBreakOperation::Allowed, ThaiBreakOperation::Indirect, ThaiBreakOperation::Indirect, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Allowed, ThaiBreakOperation::Indirect, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Indirect, ThaiBreakOperation::Indirect, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Indirect],
    [ThaiBreakOperation::Allowed, ThaiBreakOperation::Allowed, ThaiBreakOperation::Allowed, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Allowed, ThaiBreakOperation::Indirect, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Indirect, ThaiBreakOperation::Indirect, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Allowed, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Indirect],
    [ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited],
    [ThaiBreakOperation::Indirect, ThaiBreakOperation::Indirect, ThaiBreakOperation::Indirect, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Indirect, ThaiBreakOperation::Indirect, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Indirect, ThaiBreakOperation::Indirect, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Indirect, ThaiBreakOperation::Indirect, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Indirect],
    [ThaiBreakOperation::Allowed, ThaiBreakOperation::Allowed, ThaiBreakOperation::Allowed, ThaiBreakOperation::Allowed, ThaiBreakOperation::Allowed, ThaiBreakOperation::Allowed, ThaiBreakOperation::Allowed, ThaiBreakOperation::Allowed, ThaiBreakOperation::Allowed, ThaiBreakOperation::Allowed, ThaiBreakOperation::Allowed, ThaiBreakOperation::Allowed, ThaiBreakOperation::Allowed, ThaiBreakOperation::Allowed, ThaiBreakOperation::Allowed],
    [ThaiBreakOperation::Allowed, ThaiBreakOperation::Allowed, ThaiBreakOperation::Allowed, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Allowed, ThaiBreakOperation::Allowed, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Allowed, ThaiBreakOperation::Allowed, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Allowed, ThaiBreakOperation::Allowed, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Allowed],
    [ThaiBreakOperation::Indirect, ThaiBreakOperation::Indirect, ThaiBreakOperation::Indirect, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Indirect, ThaiBreakOperation::Indirect, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Indirect, ThaiBreakOperation::Indirect, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Indirect, ThaiBreakOperation::Indirect, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Indirect],
    [ThaiBreakOperation::Allowed, ThaiBreakOperation::Allowed, ThaiBreakOperation::Indirect, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Allowed, ThaiBreakOperation::Indirect, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Indirect, ThaiBreakOperation::Indirect, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Allowed, ThaiBreakOperation::Allowed, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Indirect],
    [ThaiBreakOperation::Allowed, ThaiBreakOperation::Indirect, ThaiBreakOperation::Allowed, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Allowed, ThaiBreakOperation::Indirect, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Indirect, ThaiBreakOperation::Indirect, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Indirect],
    [ThaiBreakOperation::Allowed, ThaiBreakOperation::Allowed, ThaiBreakOperation::Allowed, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Allowed, ThaiBreakOperation::Indirect, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Indirect, ThaiBreakOperation::Allowed, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Allowed, ThaiBreakOperation::Allowed, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Indirect],
    [ThaiBreakOperation::Allowed, ThaiBreakOperation::Indirect, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Indirect, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Indirect, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Allowed, ThaiBreakOperation::Indirect, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Indirect],
    [ThaiBreakOperation::Allowed, ThaiBreakOperation::Allowed, ThaiBreakOperation::Indirect, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Allowed, ThaiBreakOperation::Indirect, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Indirect, ThaiBreakOperation::Indirect, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Allowed, ThaiBreakOperation::Allowed, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Indirect],
    [ThaiBreakOperation::Allowed, ThaiBreakOperation::Allowed, ThaiBreakOperation::Allowed, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Allowed, ThaiBreakOperation::Indirect, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Indirect, ThaiBreakOperation::Indirect, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Allowed, ThaiBreakOperation::Allowed, ThaiBreakOperation::Prohibited, ThaiBreakOperation::Indirect],
];

#[derive(Clone)]
struct ThaiBreakShot {
    state: ThaiTrieState,
    position: usize,
    breaks: Vec<usize>,
    identity: usize,
    penalty: usize,
}

impl ThaiBreakShot {
    fn last_break(&self) -> usize {
        self.breaks.last().copied().unwrap_or(0)
    }
}

fn thai_tis(character: char) -> u8 {
    match u32::from(character) {
        scalar @ 0..=0x7F => scalar as u8,
        scalar @ (0x0E01..=0x0E3A | 0x0E3F..=0x0E5B) => (scalar - THAI_UNICODE_TIS_DELTA) as u8,
        _ => THAI_TIS_ERROR,
    }
}

fn thai_break_hints(scalars: &[char]) -> Result<Vec<bool>, ThaiDictionaryError> {
    let mut text = Vec::with_capacity(scalars.len());
    for (scalar, character) in scalars.iter().copied().enumerate() {
        let value = u32::from(character);
        if !matches!(value, 0x0E01..=0x0E2E | 0x0E30..=0x0E3A | 0x0E40..=0x0E45 | 0x0E47..=0x0E4E) {
            return Err(ThaiDictionaryError::UnsupportedText { scalar });
        }
        text.push((value - THAI_UNICODE_TIS_DELTA) as u8);
    }
    let consonant = |value| matches!(value, 0xA1..=0xCE) && !matches!(value, THAI_RU | THAI_LU);
    let tone = |value| matches!(value, 0xE8..=0xEB);
    let upper = |value| matches!(value, THAI_HAN_AKAT | 0xD4..=0xD7);
    let mut hints = vec![false; text.len()];
    let mut index = 0;
    while index < text.len() {
        if consonant(text[index]) {
            if text.get(index + 1) == Some(&THAI_THANTHAKHAT) {
                index += 2;
            } else if text.get(index + 2) == Some(&THAI_THANTHAKHAT) {
                index += 3;
            } else if text[index] != THAI_KO_KAI
                && text.get(index + 1) == Some(&THAI_MAITAIKHU)
                && text
                    .get(index + 2)
                    .is_some_and(|value| matches!(*value, THAI_O_ANG | THAI_WO_WAEN))
            {
                hints[index] = true;
                index += 4;
            } else if (index > 0 && matches!(text[index - 1], THAI_HAN_AKAT | THAI_SARA_UEE))
                || (index > 1
                    && tone(text[index - 1])
                    && matches!(text[index - 2], THAI_HAN_AKAT | THAI_SARA_UEE))
            {
                index += 1;
            } else {
                hints[index] = true;
                index += 1;
            }
        } else if matches!(text[index], THAI_SARA_E | THAI_SARA_AE) {
            hints[index] = true;
            index += 2;
            if index >= text.len() {
                break;
            }
            if text[index] == THAI_MAITAIKHU {
                index += 2;
            } else if upper(text[index]) {
                index += 1;
                if text.get(index).is_some_and(|value| tone(*value)) {
                    index += 1;
                }
                index += 1;
            } else if index + 2 < text.len()
                && ((text[index + 1] == THAI_SARA_AA && text[index + 2] == THAI_SARA_A)
                    || (text[index] != THAI_KO_KAI
                        && text[index + 1] == THAI_MAITAIKHU
                        && !matches!(text[index + 2], THAI_O_ANG | THAI_WO_WAEN)))
            {
                index += 3;
            }
        } else if matches!(text[index], 0xE0..=0xE4) {
            hints[index] = true;
            index += 2;
        } else if matches!(text[index], THAI_RU | THAI_LU) {
            hints[index] = true;
            index += 1;
        } else {
            index += 1;
        }
    }
    Ok(hints)
}

fn thai_breaks_for_run(
    dictionary: Option<&TextThaiDictionary>,
    scalars: &[char],
) -> Result<Vec<usize>, ThaiDictionaryError> {
    if scalars.is_empty() {
        return Ok(Vec::new());
    }
    if let Some(scalar) = scalars.iter().position(|character| *character == '\0') {
        return Err(ThaiDictionaryError::UnsupportedText { scalar });
    }
    let text: Vec<u8> = scalars.iter().copied().map(thai_tis).collect();
    let class = |byte| THAI_BREAK_CLASSES[usize::from(byte)];
    let mut previous = class(text[0]);
    let mut effective = previous;
    let mut chunk = 0;
    let mut acronym_end = 0;
    let mut position = 1;
    let mut output = Vec::new();
    while position < text.len() {
        let mut next = class(text[position]);
        if matches!(previous, ThaiBreakClass::Thai | ThaiBreakClass::Alpha) {
            if text[position] == b'.' && position - acronym_end <= THAI_ACRONYM_FRAGMENT {
                next = previous;
                acronym_end = position + 1;
            } else if acronym_end > chunk
                && (next != previous || position - acronym_end > THAI_ACRONYM_FRAGMENT)
            {
                previous = class(b'.');
                effective = previous;
                position = acronym_end;
                chunk = position;
                next = class(text[position]);
            }
            if let Some(dictionary) = dictionary.filter(|_| {
                previous == ThaiBreakClass::Thai && next != previous && position > chunk
            }) {
                let breaks = dictionary.segment_chunk(&scalars[chunk..position])?;
                output.extend(breaks.into_iter().map(|boundary| chunk + boundary));
            }
        }
        if next != previous {
            chunk = position;
            acronym_end = position;
        }
        let operation = THAI_BREAK_OPERATIONS[effective as usize][next as usize];
        match operation {
            ThaiBreakOperation::Allowed => {
                if text[position] != b'\n' || text[position - 1] != b'\r' {
                    output.push(position);
                }
            }
            ThaiBreakOperation::Indirect if previous == ThaiBreakClass::Space => {
                output.push(position)
            }
            _ => {}
        }
        previous = next;
        if operation == ThaiBreakOperation::Allowed || next != ThaiBreakClass::Space {
            effective = next;
        }
        position += 1;
    }
    if let Some(dictionary) =
        dictionary.filter(|_| previous == ThaiBreakClass::Thai && acronym_end <= chunk)
    {
        let breaks = dictionary.segment_chunk(&scalars[chunk..])?;
        output.extend(breaks.into_iter().map(|boundary| chunk + boundary));
    }
    Ok(output)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TextWordFlags {
    pub start: bool,
    pub end: bool,
}

/// Word attributes follow the pinned Pango GTK profile, not UAX29. Paragraph language and the
/// optional Thai dictionary are explicit; missing-dictionary runs are reported.
#[derive(Debug)]
pub struct TextWordMap {
    flags: Vec<TextWordFlags>,
    dictionary_paragraphs: Vec<usize>,
    spans: SpanIndex,
}

impl TextWordMap {
    /// Paragraphs without a language use the defaults' language; Thai runs use the given
    /// dictionary or, when absent, one loaded through the defaults.
    pub fn for_gtk_paragraph_starts_with_defaults(
        text: &str,
        scalar_limit: usize,
        paragraph_starts: &[usize],
        languages: &[Option<&str>],
        thai: Option<&TextThaiDictionary>,
        defaults: &TextWordDefaults,
    ) -> Result<Self, CursorBoundaryError> {
        let scalars = paragraph_scalars(text, scalar_limit, Some(paragraph_starts))?;
        if languages.len() != paragraph_starts.len() {
            return Err(CursorBoundaryError::InvalidOffset);
        }
        let count = scalars.len();
        let mut flags = vec![TextWordFlags::default(); count + 1];
        let mut dictionary_paragraphs = Vec::new();
        let mut automatic_dictionary = None;
        for (index, &start) in paragraph_starts.iter().enumerate() {
            let end = paragraph_end(paragraph_starts, index, count);
            let paragraph = &scalars[start..end];
            let output = &mut flags[start..=end];
            pango_word_attributes(paragraph, output);
            let language = match languages[index] {
                Some(language) => language,
                None => defaults.language()?,
            };
            let catalan = crate::text_attributes::canonical_language(language)
                .map_err(|_| CursorBoundaryError::InvalidText)?
                .starts_with("ca-");
            let mut missing_dictionary = false;
            for (run, script) in script_ranges(paragraph) {
                if script == SCRIPT_THAI {
                    let dictionary = match thai {
                        Some(thai) => Some(thai),
                        None => automatic_dictionary
                            .get_or_insert_with(|| defaults.load_dictionary())
                            .as_deref(),
                    };
                    missing_dictionary |= dictionary.is_none();
                    for boundary in thai_breaks_for_run(dictionary, &paragraph[run.clone()])
                        .map_err(CursorBoundaryError::ThaiDictionary)?
                    {
                        let flag = &mut output[run.start + boundary];
                        if !flag.start && !flag.end {
                            *flag = TextWordFlags {
                                start: true,
                                end: true,
                            };
                        }
                    }
                }
                if script != SCRIPT_LATIN || !catalan {
                    continue;
                }
                // Catalan keeps the punt volat (l·l) inside one word.
                for position in run.start + 1..run.end {
                    if paragraph[position] == '\u{B7}'
                        && paragraph[position - 1].eq_ignore_ascii_case(&'l')
                        && paragraph
                            .get(position + 1)
                            .is_some_and(|next| next.eq_ignore_ascii_case(&'l'))
                    {
                        output[position].end = false;
                        output[position + 1].start = false;
                    }
                }
            }
            if missing_dictionary {
                dictionary_paragraphs.push(start);
            }
        }
        let spans = SpanIndex::new(paragraph_starts, flags.iter().map(|f| (f.start, f.end)));
        Ok(Self {
            flags,
            dictionary_paragraphs,
            spans,
        })
    }

    pub fn scalar_count(&self) -> usize {
        self.flags.len() - 1
    }

    pub fn flags_at(&self, offset: usize) -> Result<TextWordFlags, CursorBoundaryError> {
        self.flags
            .get(offset)
            .copied()
            .ok_or(CursorBoundaryError::InvalidOffset)
    }

    pub fn dictionary_paragraphs(&self) -> &[usize] {
        &self.dictionary_paragraphs
    }

    pub fn inside_word(&self, offset: usize) -> Result<bool, CursorBoundaryError> {
        self.flags_at(offset)?;
        Ok(self.spans.inside(offset))
    }

    pub(crate) fn positions(&self, forward: bool) -> &[usize] {
        if forward {
            &self.spans.ends
        } else {
            &self.spans.starts
        }
    }
}

const SCRIPT_LATIN: u16 = 74;
const SCRIPT_THAI: u16 = 156;

fn pango_word_attributes(scalars: &[char], output: &mut [TextWordFlags]) {
    use CursorCategory as C;
    let japanese = |scalar: char| matches!(scalar as u32, 0x2F00..=0x30FF);
    let hiragana = |scalar: char| matches!(scalar as u32, 0x3040..=0x309F);
    let katakana = |scalar: char| matches!(scalar as u32, 0x30A0..=0x30FF);
    let kanji = |scalar: char| matches!(scalar as u32, 0x2F00..=0x2FDF);
    let mut in_word = false;
    let mut letters = false;
    let mut last_letter = '\0';
    for index in 0..=scalars.len() {
        let scalar = scalars.get(index).copied().unwrap_or('\u{2029}');
        let category = cursor_category(scalar as u32);
        let letter = matches!(
            category,
            C::LetterLower | C::LetterUpper | C::LetterTitle | C::LetterOther | C::LetterModifier
        );
        let number = property_contains(WORD_NUMBER_RANGES, scalar as u32);
        let mut flag = TextWordFlags::default();
        if in_word {
            if matches!(
                category,
                C::MarkSpacing | C::MarkNonspacing | C::MarkEnclosing | C::Format
            ) {
            } else if letter {
                if letters
                    && (japanese(last_letter) || japanese(scalar))
                    && (hiragana(last_letter) && !hiragana(scalar)
                        || katakana(last_letter) && !(katakana(scalar) || hiragana(scalar))
                        || kanji(last_letter) && !(hiragana(scalar) || kanji(scalar))
                        || japanese(last_letter) && !japanese(scalar)
                        || !japanese(last_letter) && japanese(scalar))
                {
                    flag.start = true;
                    flag.end = true;
                }
                last_letter = scalar;
            } else if number {
                last_letter = scalar;
            } else {
                flag.end = true;
                in_word = false;
            }
        } else if letter || number {
            in_word = true;
            letters = letter;
            last_letter = scalar;
            flag.start = true;
        }
        output[index] = flag;
    }
}

pub const LINE_BREAK_UNICODE_VERSION: &str = CURSOR_UNICODE_VERSION;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextLineBreakClass {
    Mandatory,
    CarriageReturn,
    LineFeed,
    NextLine,
    Space,
    ZeroWidthSpace,
    ZeroWidthJoiner,
    CombiningMark,
    WordJoiner,
    Glue,
    BreakAfter,
    Hyphen,
    ClosePunctuation,
    CloseParenthesis,
    Exclamation,
    Symbol,
    OpenPunctuation,
    Quotation,
    InfixSeparator,
    Nonstarter,
    BreakBoth,
    Contingent,
    BreakBefore,
    Inseparable,
    Alphabetic,
    HebrewLetter,
    Numeric,
    Prefix,
    Postfix,
    Ideographic,
    EmojiBase,
    EmojiModifier,
    HangulL,
    HangulV,
    HangulT,
    HangulLv,
    HangulLvt,
    Aksara,
    AksaraPreBase,
    AksaraStart,
    ViramaFinal,
    Virama,
    RegionalIndicator,
    Ambiguous,
    ConditionalJapaneseStarter,
    ComplexContext,
    Surrogate,
    Unknown,
}

pub fn line_break_class(scalar: char) -> TextLineBreakClass {
    let scalar = scalar as u32;
    match hangul_syllable_lv(scalar) {
        Some(true) => TextLineBreakClass::HangulLv,
        Some(false) => TextLineBreakClass::HangulLvt,
        None => range_value(LINE_BREAK_RANGES, scalar).unwrap_or(TextLineBreakClass::Unknown),
    }
}

// UAX14 BK, CR, LF and NL: classes that force a break after them.
fn hard_line_break(class: TextLineBreakClass) -> bool {
    use TextLineBreakClass as L;
    matches!(
        class,
        L::Mandatory | L::CarriageReturn | L::LineFeed | L::NextLine
    )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextLineBreak {
    Prohibited,
    Allowed,
    Mandatory,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TextLineBreakBoundary {
    pub position: CursorBoundary,
    pub opportunity: TextLineBreak,
}

/// Every scalar boundary, including the terminal byte, keeps one break decision: UAX14 rev53
/// defaults plus GTK entry suppression inside cursor clusters; no tailoring is inferred.
#[derive(Clone, Debug)]
pub struct TextLineBreakMap {
    boundaries: Vec<TextLineBreakBoundary>,
}

impl TextLineBreakMap {
    pub fn new(text: &str, scalar_limit: usize) -> Result<Self, CursorBoundaryError> {
        use TextLineBreakClass as L;
        let count = text.chars().count();
        if count > scalar_limit {
            return Err(CursorBoundaryError::Limit);
        }
        let mut units: Vec<LineBreakUnit> = Vec::with_capacity(count);
        let mut boundaries = Vec::with_capacity(count + 1);
        let mut previous_joiner = false;
        for (scalar_offset, (byte_offset, scalar)) in text.char_indices().enumerate() {
            boundaries.push(TextLineBreakBoundary {
                position: CursorBoundary {
                    byte_offset,
                    scalar_offset,
                },
                opportunity: TextLineBreak::Prohibited,
            });
            let category = cursor_category(scalar as u32);
            let class = match line_break_class(scalar) {
                L::Ambiguous | L::Surrogate | L::Unknown => L::Alphabetic,
                L::ComplexContext
                    if matches!(
                        category,
                        CursorCategory::MarkNonspacing | CursorCategory::MarkSpacing
                    ) =>
                {
                    L::CombiningMark
                }
                L::ComplexContext => L::Alphabetic,
                L::ConditionalJapaneseStarter => L::Nonstarter,
                other => other,
            };
            let before_joiner = previous_joiner;
            previous_joiner = scalar == '\u{200D}';
            let mark = matches!(class, L::CombiningMark | L::ZeroWidthJoiner);
            // LB9 attaches marks to a preceding base; LB10 treats any remaining mark as AL.
            if mark
                && units.last().is_some_and(|previous| {
                    !hard_line_break(previous.class)
                        && !matches!(previous.class, L::Space | L::ZeroWidthSpace)
                })
            {
                continue;
            }
            units.push(if mark {
                LineBreakUnit {
                    scalar: 'A',
                    offset: scalar_offset,
                    class: L::Alphabetic,
                    category: CursorCategory::LetterUpper,
                    east_asian: false,
                    potential_emoji: false,
                    before_joiner,
                }
            } else {
                LineBreakUnit {
                    scalar,
                    offset: scalar_offset,
                    class,
                    category,
                    east_asian: property_contains(LINE_EAST_ASIAN_RANGES, scalar as u32),
                    potential_emoji: category == CursorCategory::Unassigned
                        && extended_pictographic(scalar as u32),
                    before_joiner,
                }
            });
        }
        boundaries.push(TextLineBreakBoundary {
            position: CursorBoundary {
                byte_offset: text.len(),
                scalar_offset: count,
            },
            opportunity: TextLineBreak::Mandatory,
        });
        let mut context = LineBreakContext::default();
        for (index, unit) in units.iter().enumerate() {
            if index != 0 {
                boundaries[unit.offset].opportunity = context.opportunity(&units, index);
            }
            context.advance(index, unit.class);
        }
        Ok(Self { boundaries })
    }

    pub fn for_gtk_paragraph(text: &str, scalar_limit: usize) -> Result<Self, CursorBoundaryError> {
        let cursor = TextCursorMap::for_gtk_paragraph(text, scalar_limit)?;
        let mut map = Self::new(text, scalar_limit)?;
        for boundary in &mut map.boundaries {
            if boundary.opportunity == TextLineBreak::Allowed
                && !cursor.is_cursor_position(boundary.position.scalar_offset)?
            {
                boundary.opportunity = TextLineBreak::Prohibited;
            }
        }
        Ok(map)
    }

    pub fn boundaries(&self) -> &[TextLineBreakBoundary] {
        &self.boundaries
    }

    pub fn at(&self, scalar_offset: usize) -> Result<TextLineBreakBoundary, CursorBoundaryError> {
        self.boundaries
            .get(scalar_offset)
            .copied()
            .ok_or(CursorBoundaryError::InvalidOffset)
    }
}

struct LineBreakUnit {
    scalar: char,
    offset: usize,
    class: TextLineBreakClass,
    category: CursorCategory,
    east_asian: bool,
    potential_emoji: bool,
    before_joiner: bool,
}

#[derive(Default)]
struct LineBreakContext {
    non_space: Option<usize>,
    numeric_tail: bool,
    previous_numeric_tail: bool,
    regional_count: usize,
}

impl LineBreakContext {
    fn advance(&mut self, index: usize, class: TextLineBreakClass) {
        use TextLineBreakClass as L;
        if class != L::Space {
            self.non_space = Some(index);
        }
        self.previous_numeric_tail = self.numeric_tail;
        self.numeric_tail = class == L::Numeric
            || self.numeric_tail && matches!(class, L::Symbol | L::InfixSeparator);
        self.regional_count = if class == L::RegionalIndicator {
            self.regional_count + 1
        } else {
            0
        };
    }

    fn opportunity(&self, units: &[LineBreakUnit], index: usize) -> TextLineBreak {
        use TextLineBreak as B;
        use TextLineBreakClass as L;
        let left = &units[index - 1];
        let right = &units[index];
        let a = left.class;
        let b = right.class;
        let previous = index.checked_sub(2).map(|position| &units[position]);
        let next = units.get(index + 1);
        let after_next = units.get(index + 2);
        let non_space = self.non_space.map(|position| &units[position]);
        let before_non_space = self
            .non_space
            .and_then(|position| position.checked_sub(1))
            .map(|position| &units[position]);
        let hangul = |class| {
            matches!(
                class,
                L::HangulL | L::HangulV | L::HangulT | L::HangulLv | L::HangulLvt
            )
        };
        let letter = |class| matches!(class, L::Alphabetic | L::HebrewLetter);

        // Ordered non-tailorable rules: hard separators, spaces/ZW and joiners. LB9-attached marks
        // leave the effective sequence; their scalar boundaries stay prohibited.
        if a == L::Mandatory {
            return B::Mandatory;
        }
        if a == L::CarriageReturn && b == L::LineFeed {
            return B::Prohibited;
        }
        if hard_line_break(a) {
            return B::Mandatory;
        }
        if hard_line_break(b) || matches!(b, L::Space | L::ZeroWidthSpace) {
            return B::Prohibited;
        }
        if non_space.is_some_and(|unit| unit.class == L::ZeroWidthSpace) {
            return B::Allowed;
        }
        if right.before_joiner || a == L::WordJoiner || b == L::WordJoiner || a == L::Glue {
            return B::Prohibited;
        }
        if b == L::Glue && !matches!(a, L::Space | L::BreakAfter | L::Hyphen) {
            return B::Prohibited;
        }

        // Opening/closing punctuation and contextual quotes precede the space opportunity; category
        // and East Asian width belong to the effective base, not an ignored combining mark.
        if matches!(
            b,
            L::ClosePunctuation | L::CloseParenthesis | L::Exclamation | L::Symbol
        ) || non_space.is_some_and(|unit| unit.class == L::OpenPunctuation)
        {
            return B::Prohibited;
        }
        if non_space.is_some_and(|unit| {
            unit.class == L::Quotation && unit.category == CursorCategory::PunctuationInitial
        }) && before_non_space.is_none_or(|unit| {
            hard_line_break(unit.class)
                || matches!(
                    unit.class,
                    L::OpenPunctuation | L::Quotation | L::Glue | L::Space | L::ZeroWidthSpace
                )
        }) {
            return B::Prohibited;
        }
        if b == L::Quotation
            && right.category == CursorCategory::PunctuationFinal
            && next.is_none_or(|unit| {
                hard_line_break(unit.class)
                    || matches!(
                        unit.class,
                        L::Space
                            | L::Glue
                            | L::WordJoiner
                            | L::ClosePunctuation
                            | L::Quotation
                            | L::CloseParenthesis
                            | L::Exclamation
                            | L::InfixSeparator
                            | L::Symbol
                            | L::ZeroWidthSpace
                    )
            })
        {
            return B::Prohibited;
        }
        if a == L::Space
            && b == L::InfixSeparator
            && next.is_some_and(|unit| unit.class == L::Numeric)
        {
            return B::Allowed;
        }
        if b == L::InfixSeparator {
            return B::Prohibited;
        }
        if b == L::Nonstarter
            && non_space
                .is_some_and(|unit| matches!(unit.class, L::ClosePunctuation | L::CloseParenthesis))
        {
            return B::Prohibited;
        }
        if b == L::BreakBoth && non_space.is_some_and(|unit| unit.class == L::BreakBoth) {
            return B::Prohibited;
        }
        if a == L::Space {
            return B::Allowed;
        }
        if b == L::Quotation && right.category != CursorCategory::PunctuationInitial
            || a == L::Quotation && left.category != CursorCategory::PunctuationFinal
        {
            return B::Prohibited;
        }
        if b == L::Quotation && (!left.east_asian || next.is_none_or(|unit| !unit.east_asian))
            || a == L::Quotation
                && (!right.east_asian || previous.is_none_or(|unit| !unit.east_asian))
        {
            return B::Prohibited;
        }
        if a == L::Contingent || b == L::Contingent {
            return B::Allowed;
        }
        if (a == L::Hyphen || left.scalar == '\u{2010}')
            && b == L::Alphabetic
            && previous.is_none_or(|unit| {
                hard_line_break(unit.class)
                    || matches!(
                        unit.class,
                        L::Space | L::ZeroWidthSpace | L::Contingent | L::Glue
                    )
            })
        {
            return B::Prohibited;
        }
        if matches!(b, L::BreakAfter | L::Hyphen | L::Nonstarter) || a == L::BreakBefore {
            return B::Prohibited;
        }
        if previous.is_some_and(|unit| unit.class == L::HebrewLetter)
            && (a == L::Hyphen || a == L::BreakAfter && !left.east_asian)
            && b != L::HebrewLetter
        {
            return B::Prohibited;
        }
        if a == L::Symbol && b == L::HebrewLetter || b == L::Inseparable {
            return B::Prohibited;
        }

        if letter(a) && b == L::Numeric
            || a == L::Numeric && letter(b)
            || a == L::Prefix && matches!(b, L::Ideographic | L::EmojiBase | L::EmojiModifier)
            || matches!(a, L::Ideographic | L::EmojiBase | L::EmojiModifier) && b == L::Postfix
            || matches!(a, L::Prefix | L::Postfix) && letter(b)
            || letter(a) && matches!(b, L::Prefix | L::Postfix)
        {
            return B::Prohibited;
        }
        if matches!(b, L::Prefix | L::Postfix)
            && (self.numeric_tail
                || matches!(a, L::ClosePunctuation | L::CloseParenthesis)
                    && self.previous_numeric_tail)
            || matches!(a, L::Prefix | L::Postfix)
                && (b == L::Numeric
                    || b == L::OpenPunctuation
                        && (next.is_some_and(|unit| unit.class == L::Numeric)
                            || next.is_some_and(|unit| unit.class == L::InfixSeparator)
                                && after_next.is_some_and(|unit| unit.class == L::Numeric)))
            || matches!(a, L::Hyphen | L::InfixSeparator) && b == L::Numeric
            || self.numeric_tail && b == L::Numeric
        {
            return B::Prohibited;
        }
        if a == L::HangulL && matches!(b, L::HangulL | L::HangulV | L::HangulLv | L::HangulLvt)
            || matches!(a, L::HangulV | L::HangulLv) && matches!(b, L::HangulV | L::HangulT)
            || matches!(a, L::HangulT | L::HangulLvt) && b == L::HangulT
            || hangul(a) && b == L::Postfix
            || a == L::Prefix && hangul(b)
        {
            return B::Prohibited;
        }
        if letter(a) && letter(b) {
            return B::Prohibited;
        }
        let aksara = |unit: &LineBreakUnit| {
            matches!(unit.class, L::Aksara | L::AksaraStart) || unit.scalar == '\u{25CC}'
        };
        if a == L::AksaraPreBase && aksara(right)
            || aksara(left) && matches!(b, L::ViramaFinal | L::Virama)
            || a == L::Virama
                && (b == L::Aksara || right.scalar == '\u{25CC}')
                && previous.is_some_and(aksara)
            || aksara(left)
                && aksara(right)
                && next.is_some_and(|unit| unit.class == L::ViramaFinal)
        {
            return B::Prohibited;
        }
        if a == L::InfixSeparator && letter(b)
            || (letter(a) || a == L::Numeric) && b == L::OpenPunctuation && !right.east_asian
            || a == L::CloseParenthesis && !left.east_asian && (letter(b) || b == L::Numeric)
        {
            return B::Prohibited;
        }
        if a == L::RegionalIndicator && b == L::RegionalIndicator && self.regional_count % 2 == 1
            || b == L::EmojiModifier && (a == L::EmojiBase || left.potential_emoji)
        {
            return B::Prohibited;
        }
        B::Allowed
    }
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum SegmentWordClass {
    #[default]
    Other,
    Newline,
    Extend,
    Katakana,
    Hebrew,
    Letter,
    MidNumberLetter,
    MidLetter,
    MidNumber,
    Numeric,
    ExtendNumberLetter,
    RegionalOdd,
    RegionalEven,
    Space,
}

fn segment_word_class(scalar: char, previous: SegmentWordClass) -> SegmentWordClass {
    use CursorCategory as C;
    use SegmentWordClass as W;
    let value = scalar as u32;
    let category = cursor_category(value);
    let script = cursor_script(scalar);
    let line = line_break_class(scalar);
    if script == SCRIPT_KATAKANA {
        return W::Katakana;
    }
    if script == SCRIPT_HEBREW && category == C::LetterOther {
        return W::Hebrew;
    }
    match value {
        0x3031..=0x3035 | 0x309B..=0x309C | 0x30A0 | 0x30FC | 0xFF70 => return W::Katakana,
        0xFF9E..=0xFF9F => return W::Extend,
        0x058A | 0x070F => return W::Letter,
        _ => {}
    }
    if line == TextLineBreakClass::Numeric && value != 0x066C {
        return W::Numeric;
    }
    if line == TextLineBreakClass::InfixSeparator && !matches!(value, 0x003A | 0xFE13 | 0x002E) {
        return W::MidNumber;
    }
    let alphabetic = if line != TextLineBreakClass::ComplexContext && script != SCRIPT_HIRAGANA {
        W::Letter
    } else {
        W::Other
    };
    match category {
        C::Control if matches!(value, 0x000A..=0x000D | 0x0085) => W::Newline,
        C::LineSeparator | C::ParagraphSeparator => W::Newline,
        C::Format | C::MarkSpacing | C::MarkEnclosing | C::MarkNonspacing => W::Extend,
        C::PunctuationConnector => W::ExtendNumberLetter,
        C::PunctuationInitial | C::PunctuationFinal if matches!(value, 0x2018..=0x2019) => {
            W::MidNumberLetter
        }
        C::PunctuationOther if matches!(value, 0x055A..=0x055C | 0x055E | 0x05F3) => W::Letter,
        C::PunctuationOther
            if matches!(value, 0x0027 | 0x002E | 0x2024 | 0xFE52 | 0xFF07 | 0xFF0E) =>
        {
            W::MidNumberLetter
        }
        C::PunctuationOther
            if matches!(
                value,
                0x00B7 | 0x05F4 | 0x2027 | 0x003A | 0x0387 | 0x055F | 0xFE13 | 0xFE55 | 0xFF1A
            ) =>
        {
            W::MidLetter
        }
        C::PunctuationOther if matches!(value, 0x066C | 0xFE50 | 0xFE54 | 0xFF0C | 0xFF1B) => {
            W::MidNumber
        }
        C::SymbolOther if matches!(value, 0x1F1E6..=0x1F1FF) => {
            if previous == W::RegionalOdd {
                W::RegionalEven
            } else {
                W::RegionalOdd
            }
        }
        C::LetterOther | C::NumberLetter if ideographic_word_exception(value) => W::Other,
        C::LetterOther
        | C::NumberLetter
        | C::LetterLower
        | C::LetterUpper
        | C::LetterModifier
        | C::LetterTitle => alphabetic,
        C::SymbolOther if matches!(value, 0x24B6..=0x24E9) => alphabetic,
        C::SpaceSeparator if line != TextLineBreakClass::Glue => W::Space,
        _ => W::Other,
    }
}

fn ideographic_word_exception(value: u32) -> bool {
    matches!(value, 0x3006..=0x3007 | 0x3021..=0x3029 | 0x3038..=0x303A | 0x3400..=0x4DB5 | 0x4E00..=0x9FC3 | 0xF900..=0xFA2D | 0xFA30..=0xFA6A | 0xFA70..=0xFAD9 | 0x20000..=0x2A6D6 | 0x2F800..=0x2FA1D)
}

const SCRIPT_HEBREW: u16 = 56;
const SCRIPT_HIRAGANA: u16 = 57;
const SCRIPT_KATAKANA: u16 = 64;

#[derive(Default)]
struct SentenceWordState {
    previous: SegmentWordClass,
    before_previous: SegmentWordClass,
    previous_index: Option<usize>,
}

impl SentenceWordState {
    fn advance(&mut self, scalar: char, previous_scalar: Option<char>, index: usize) -> bool {
        use SegmentWordClass as W;
        let class = segment_word_class(scalar, self.previous);
        let alnum = |class| matches!(class, W::Letter | W::Hebrew | W::Numeric);
        let letter = |class| matches!(class, W::Letter | W::Hebrew);
        let adjacent = self
            .previous_index
            .is_some_and(|previous| previous + 1 == index);
        let (previous, before_previous) = (self.previous, self.before_previous);
        let boundary = previous == W::Newline && adjacent
            || class == W::Newline
            || !(previous_scalar == Some('\u{200D}') && extended_pictographic(scalar as u32)
                || previous == W::Space && class == W::Space && adjacent
                || class == W::Extend
                || alnum(previous) && alnum(class)
                || previous == W::Katakana && class == W::Katakana
                || (alnum(previous) || matches!(previous, W::Katakana | W::ExtendNumberLetter))
                    && class == W::ExtendNumberLetter
                || previous == W::ExtendNumberLetter && (alnum(class) || class == W::Katakana)
                || letter(before_previous)
                    && letter(class)
                    && (matches!(previous, W::MidLetter | W::MidNumberLetter)
                        || previous_scalar == Some('\''))
                || previous == W::Hebrew && scalar == '\''
                || before_previous == W::Hebrew
                    && previous_scalar == Some('"')
                    && class == W::Hebrew
                || before_previous == W::Numeric
                    && class == W::Numeric
                    && (matches!(previous, W::MidNumber | W::MidNumberLetter)
                        || previous_scalar == Some('\''))
                || previous == W::RegionalOdd && class == W::RegionalEven);
        if class != W::Extend {
            self.before_previous = previous;
            self.previous = class;
            self.previous_index = Some(index);
        }
        boundary
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum SentenceClass {
    Other,
    Extend,
    Separator,
    Space,
    Lower,
    Upper,
    Letter,
    Numeric,
    AmbiguousTerminator,
    Continue,
    Terminator,
    Close,
    AmbiguousTail,
    TerminatorTail,
}

fn sentence_class(scalar: char) -> SentenceClass {
    use CursorCategory as C;
    use SentenceClass as S;
    let value = scalar as u32;
    let category = cursor_category(value);
    let line = line_break_class(scalar);
    if line == TextLineBreakClass::Numeric {
        return S::Numeric;
    }
    let class = match category {
        C::Control if matches!(value, 0x000A | 0x000D | 0x0085) => S::Separator,
        C::Control if matches!(value, 0x0009 | 0x000B | 0x000C) => S::Space,
        C::SpaceSeparator
            if matches!(
                value,
                0x0020 | 0x00A0 | 0x1680 | 0x2000..=0x200A | 0x202F | 0x205F | 0x3000
            ) =>
        {
            S::Space
        }
        C::LineSeparator | C::ParagraphSeparator => S::Separator,
        C::Format | C::MarkSpacing | C::MarkEnclosing | C::MarkNonspacing => S::Extend,
        C::LetterModifier if matches!(value, 0xFF9E..=0xFF9F) => S::Extend,
        C::LetterTitle => S::Upper,
        C::PunctuationDash if matches!(value, 0x002D | 0x003B | 0x037E | 0x2013..=0x2014 | 0xFE14 | 0xFE31..=0xFE32 | 0xFE54 | 0xFE58 | 0xFE63 | 0xFF0D | 0xFF1A..=0xFF1B | 0xFF64) => {
            S::Continue
        }
        C::PunctuationOther if property_contains(SENTENCE_TERMINATOR_RANGES, value) => {
            S::Terminator
        }
        C::PunctuationOther if matches!(value, 0x002C | 0x003A | 0x055D | 0x060C..=0x060D | 0x07F8 | 0x1802 | 0x1808 | 0x3001 | 0xFE10..=0xFE11 | 0xFE13 | 0xFE50..=0xFE51 | 0xFE55 | 0xFF0C | 0xFF1A | 0xFF64) => {
            S::Continue
        }
        C::PunctuationOther if value == 0x05F3 => S::Letter,
        C::PunctuationOther if matches!(value, 0x002E | 0x2024 | 0xFE52 | 0xFF0E) => {
            S::AmbiguousTerminator
        }
        _ => S::Other,
    };
    if class != S::Other {
        return class;
    }
    if matches!(category, C::PunctuationOpen | C::PunctuationClose)
        || line == TextLineBreakClass::Quotation
    {
        return S::Close;
    }
    match category {
        C::LetterLower => S::Lower,
        C::LetterUpper => S::Upper,
        C::LetterTitle | C::LetterModifier | C::LetterOther => S::Letter,
        _ => S::Other,
    }
}

fn sentence_white(scalar: char) -> bool {
    matches!(
        cursor_category(scalar as u32),
        CursorCategory::SpaceSeparator
            | CursorCategory::LineSeparator
            | CursorCategory::ParagraphSeparator
    ) || matches!(scalar, '\t' | '\n' | '\r' | '\u{C}')
}

fn sentence_paragraph(scalars: &[char], cursors: &[bool], output: &mut [TextSentenceFlags]) {
    use SentenceClass as S;
    let mut boundary_positions = Vec::with_capacity(scalars.len() + 1);
    let mut end_positions: Vec<usize> = Vec::with_capacity(scalars.len() + 1);
    let mut word = SentenceWordState::default();
    let mut previous = S::Other;
    let mut before_previous = S::Other;
    let mut previous_index: Option<usize> = None;
    let mut sentence_start = None;
    let mut last_nonspace = None;
    let other_term = |class| {
        !matches!(
            class,
            S::Letter
                | S::Upper
                | S::Lower
                | S::Separator
                | S::AmbiguousTerminator
                | S::Terminator
                | S::AmbiguousTail
                | S::TerminatorTail
        )
    };
    let term = |class| {
        matches!(
            class,
            S::AmbiguousTerminator | S::Terminator | S::AmbiguousTail | S::TerminatorTail
        )
    };
    for index in 0..=scalars.len() {
        let scalar = scalars.get(index).copied().unwrap_or('\u{2029}');
        let previous_scalar = index.checked_sub(1).map(|index| scalars[index]);
        let word_boundary = (cursors[index] || matches!(scalar as u32, 0x1F1E6..=0x1F1FF))
            && word.advance(scalar, previous_scalar, index);
        let mut boundary = false;
        if word_boundary || matches!(scalar, '\r' | '\n') {
            let mut class = sentence_class(scalar);
            if scalar == '\n' && previous_scalar == Some('\r') {
                boundary = false;
            } else if previous == S::Separator
                && previous_index.is_some_and(|previous| previous + 1 == index)
            {
                boundary = true;
            } else if class == S::Extend
                || previous == S::AmbiguousTerminator && class == S::Numeric
                || matches!(before_previous, S::Upper | S::Lower)
                    && previous == S::AmbiguousTerminator
                    && class == S::Upper
            {
                boundary = false;
            } else if previous == S::AmbiguousTerminator && class == S::Close {
                class = S::AmbiguousTerminator;
            } else if previous == S::Terminator && class == S::Close {
                class = S::Terminator;
            } else if previous == S::AmbiguousTerminator && class == S::Space {
                class = S::AmbiguousTail;
            } else if previous == S::Terminator && class == S::Space {
                class = S::TerminatorTail;
            } else if matches!(previous, S::AmbiguousTerminator | S::AmbiguousTail)
                && class == S::Lower
            {
                boundary = false;
            } else if matches!(before_previous, S::AmbiguousTerminator | S::AmbiguousTail)
                && other_term(previous)
                && class == S::Lower
            {
                // A lowercase continuation retracts the boundary and sentence ends after it.
                if let Some(previous_index) = previous_index {
                    output[previous_index].boundary = false;
                    output[previous_index].end = false;
                    if boundary_positions.last() == Some(&previous_index) {
                        boundary_positions.pop();
                    }
                    sentence_start = boundary_positions.last().copied();
                    let minimum = sentence_start.unwrap_or(0);
                    let kept = end_positions.partition_point(|end| *end < minimum);
                    for end in end_positions.drain(kept..) {
                        output[end].end = false;
                    }
                }
            } else if term(previous)
                && matches!(class, S::Continue | S::AmbiguousTerminator | S::Terminator)
            {
                boundary = false;
            } else if matches!(previous, S::AmbiguousTerminator | S::Terminator)
                && matches!(class, S::Close | S::Space | S::Separator)
            {
                boundary = false;
            } else if term(previous) && matches!(class, S::Space | S::Separator) {
                boundary = false;
            } else if term(previous) && class != S::Separator {
                boundary = true;
            }
            if class != S::Extend
                && !(matches!(before_previous, S::AmbiguousTerminator | S::AmbiguousTail)
                    && other_term(previous)
                    && other_term(class))
            {
                before_previous = previous;
                previous = class;
                previous_index = Some(index);
            }
        }
        if index == 0 || index == scalars.len() {
            boundary = true;
        }
        output[index] = TextSentenceFlags {
            boundary,
            start: false,
            end: false,
        };
        if boundary {
            boundary_positions.push(index);
        }
        if sentence_start.is_none() && !boundary {
            sentence_start = index.checked_sub(1);
        }
        if previous_scalar.is_some_and(|scalar| !sentence_white(scalar)) {
            last_nonspace = Some(index);
        }
        if let Some(start) = sentence_start.filter(|_| boundary) {
            if let Some(end) = last_nonspace.filter(|end| *end >= start) {
                output[start].start = true;
                if !output[end].end {
                    output[end].end = true;
                    end_positions.push(end);
                }
            }
            sentence_start = None;
            last_nonspace = None;
        }
        if let Some(start) = &mut sentence_start {
            if index.checked_sub(1) == Some(*start) && previous_scalar.is_some_and(sentence_white) {
                *start += 1;
            }
        }
    }
}

const GRAPHEME_RANGES: &[(u32, u32, GraphemeClass)] = &[
    (0x0, 0x9, GraphemeClass::Control),
    (0xA, 0xA, GraphemeClass::Lf),
    (0xB, 0xC, GraphemeClass::Control),
    (0xD, 0xD, GraphemeClass::Cr),
    (0xE, 0x1F, GraphemeClass::Control),
    (0x7F, 0x9F, GraphemeClass::Control),
    (0xAD, 0xAD, GraphemeClass::Control),
    (0x300, 0x36F, GraphemeClass::Extend),
    (0x483, 0x489, GraphemeClass::Extend),
    (0x591, 0x5BD, GraphemeClass::Extend),
    (0x5BF, 0x5BF, GraphemeClass::Extend),
    (0x5C1, 0x5C2, GraphemeClass::Extend),
    (0x5C4, 0x5C5, GraphemeClass::Extend),
    (0x5C7, 0x5C7, GraphemeClass::Extend),
    (0x600, 0x605, GraphemeClass::Prepend),
    (0x610, 0x61A, GraphemeClass::Extend),
    (0x61C, 0x61C, GraphemeClass::Control),
    (0x64B, 0x65F, GraphemeClass::Extend),
    (0x670, 0x670, GraphemeClass::Extend),
    (0x6D6, 0x6DC, GraphemeClass::Extend),
    (0x6DD, 0x6DD, GraphemeClass::Prepend),
    (0x6DF, 0x6E4, GraphemeClass::Extend),
    (0x6E7, 0x6E8, GraphemeClass::Extend),
    (0x6EA, 0x6ED, GraphemeClass::Extend),
    (0x70F, 0x70F, GraphemeClass::Prepend),
    (0x711, 0x711, GraphemeClass::Extend),
    (0x730, 0x74A, GraphemeClass::Extend),
    (0x7A6, 0x7B0, GraphemeClass::Extend),
    (0x7EB, 0x7F3, GraphemeClass::Extend),
    (0x7FD, 0x7FD, GraphemeClass::Extend),
    (0x816, 0x819, GraphemeClass::Extend),
    (0x81B, 0x823, GraphemeClass::Extend),
    (0x825, 0x827, GraphemeClass::Extend),
    (0x829, 0x82D, GraphemeClass::Extend),
    (0x859, 0x85B, GraphemeClass::Extend),
    (0x890, 0x891, GraphemeClass::Prepend),
    (0x897, 0x89F, GraphemeClass::Extend),
    (0x8CA, 0x8E1, GraphemeClass::Extend),
    (0x8E2, 0x8E2, GraphemeClass::Prepend),
    (0x8E3, 0x902, GraphemeClass::Extend),
    (0x903, 0x903, GraphemeClass::SpacingMark),
    (0x93A, 0x93A, GraphemeClass::Extend),
    (0x93B, 0x93B, GraphemeClass::SpacingMark),
    (0x93C, 0x93C, GraphemeClass::Extend),
    (0x93E, 0x940, GraphemeClass::SpacingMark),
    (0x941, 0x948, GraphemeClass::Extend),
    (0x949, 0x94C, GraphemeClass::SpacingMark),
    (0x94D, 0x94D, GraphemeClass::Extend),
    (0x94E, 0x94F, GraphemeClass::SpacingMark),
    (0x951, 0x957, GraphemeClass::Extend),
    (0x962, 0x963, GraphemeClass::Extend),
    (0x981, 0x981, GraphemeClass::Extend),
    (0x982, 0x983, GraphemeClass::SpacingMark),
    (0x9BC, 0x9BC, GraphemeClass::Extend),
    (0x9BE, 0x9BE, GraphemeClass::Extend),
    (0x9BF, 0x9C0, GraphemeClass::SpacingMark),
    (0x9C1, 0x9C4, GraphemeClass::Extend),
    (0x9C7, 0x9C8, GraphemeClass::SpacingMark),
    (0x9CB, 0x9CC, GraphemeClass::SpacingMark),
    (0x9CD, 0x9CD, GraphemeClass::Extend),
    (0x9D7, 0x9D7, GraphemeClass::Extend),
    (0x9E2, 0x9E3, GraphemeClass::Extend),
    (0x9FE, 0x9FE, GraphemeClass::Extend),
    (0xA01, 0xA02, GraphemeClass::Extend),
    (0xA03, 0xA03, GraphemeClass::SpacingMark),
    (0xA3C, 0xA3C, GraphemeClass::Extend),
    (0xA3E, 0xA40, GraphemeClass::SpacingMark),
    (0xA41, 0xA42, GraphemeClass::Extend),
    (0xA47, 0xA48, GraphemeClass::Extend),
    (0xA4B, 0xA4D, GraphemeClass::Extend),
    (0xA51, 0xA51, GraphemeClass::Extend),
    (0xA70, 0xA71, GraphemeClass::Extend),
    (0xA75, 0xA75, GraphemeClass::Extend),
    (0xA81, 0xA82, GraphemeClass::Extend),
    (0xA83, 0xA83, GraphemeClass::SpacingMark),
    (0xABC, 0xABC, GraphemeClass::Extend),
    (0xABE, 0xAC0, GraphemeClass::SpacingMark),
    (0xAC1, 0xAC5, GraphemeClass::Extend),
    (0xAC7, 0xAC8, GraphemeClass::Extend),
    (0xAC9, 0xAC9, GraphemeClass::SpacingMark),
    (0xACB, 0xACC, GraphemeClass::SpacingMark),
    (0xACD, 0xACD, GraphemeClass::Extend),
    (0xAE2, 0xAE3, GraphemeClass::Extend),
    (0xAFA, 0xAFF, GraphemeClass::Extend),
    (0xB01, 0xB01, GraphemeClass::Extend),
    (0xB02, 0xB03, GraphemeClass::SpacingMark),
    (0xB3C, 0xB3C, GraphemeClass::Extend),
    (0xB3E, 0xB3F, GraphemeClass::Extend),
    (0xB40, 0xB40, GraphemeClass::SpacingMark),
    (0xB41, 0xB44, GraphemeClass::Extend),
    (0xB47, 0xB48, GraphemeClass::SpacingMark),
    (0xB4B, 0xB4C, GraphemeClass::SpacingMark),
    (0xB4D, 0xB4D, GraphemeClass::Extend),
    (0xB55, 0xB57, GraphemeClass::Extend),
    (0xB62, 0xB63, GraphemeClass::Extend),
    (0xB82, 0xB82, GraphemeClass::Extend),
    (0xBBE, 0xBBE, GraphemeClass::Extend),
    (0xBBF, 0xBBF, GraphemeClass::SpacingMark),
    (0xBC0, 0xBC0, GraphemeClass::Extend),
    (0xBC1, 0xBC2, GraphemeClass::SpacingMark),
    (0xBC6, 0xBC8, GraphemeClass::SpacingMark),
    (0xBCA, 0xBCC, GraphemeClass::SpacingMark),
    (0xBCD, 0xBCD, GraphemeClass::Extend),
    (0xBD7, 0xBD7, GraphemeClass::Extend),
    (0xC00, 0xC00, GraphemeClass::Extend),
    (0xC01, 0xC03, GraphemeClass::SpacingMark),
    (0xC04, 0xC04, GraphemeClass::Extend),
    (0xC3C, 0xC3C, GraphemeClass::Extend),
    (0xC3E, 0xC40, GraphemeClass::Extend),
    (0xC41, 0xC44, GraphemeClass::SpacingMark),
    (0xC46, 0xC48, GraphemeClass::Extend),
    (0xC4A, 0xC4D, GraphemeClass::Extend),
    (0xC55, 0xC56, GraphemeClass::Extend),
    (0xC62, 0xC63, GraphemeClass::Extend),
    (0xC81, 0xC81, GraphemeClass::Extend),
    (0xC82, 0xC83, GraphemeClass::SpacingMark),
    (0xCBC, 0xCBC, GraphemeClass::Extend),
    (0xCBE, 0xCBE, GraphemeClass::SpacingMark),
    (0xCBF, 0xCC0, GraphemeClass::Extend),
    (0xCC1, 0xCC1, GraphemeClass::SpacingMark),
    (0xCC2, 0xCC2, GraphemeClass::Extend),
    (0xCC3, 0xCC4, GraphemeClass::SpacingMark),
    (0xCC6, 0xCC8, GraphemeClass::Extend),
    (0xCCA, 0xCCD, GraphemeClass::Extend),
    (0xCD5, 0xCD6, GraphemeClass::Extend),
    (0xCE2, 0xCE3, GraphemeClass::Extend),
    (0xCF3, 0xCF3, GraphemeClass::SpacingMark),
    (0xD00, 0xD01, GraphemeClass::Extend),
    (0xD02, 0xD03, GraphemeClass::SpacingMark),
    (0xD3B, 0xD3C, GraphemeClass::Extend),
    (0xD3E, 0xD3E, GraphemeClass::Extend),
    (0xD3F, 0xD40, GraphemeClass::SpacingMark),
    (0xD41, 0xD44, GraphemeClass::Extend),
    (0xD46, 0xD48, GraphemeClass::SpacingMark),
    (0xD4A, 0xD4C, GraphemeClass::SpacingMark),
    (0xD4D, 0xD4D, GraphemeClass::Extend),
    (0xD4E, 0xD4E, GraphemeClass::Prepend),
    (0xD57, 0xD57, GraphemeClass::Extend),
    (0xD62, 0xD63, GraphemeClass::Extend),
    (0xD81, 0xD81, GraphemeClass::Extend),
    (0xD82, 0xD83, GraphemeClass::SpacingMark),
    (0xDCA, 0xDCA, GraphemeClass::Extend),
    (0xDCF, 0xDCF, GraphemeClass::Extend),
    (0xDD0, 0xDD1, GraphemeClass::SpacingMark),
    (0xDD2, 0xDD4, GraphemeClass::Extend),
    (0xDD6, 0xDD6, GraphemeClass::Extend),
    (0xDD8, 0xDDE, GraphemeClass::SpacingMark),
    (0xDDF, 0xDDF, GraphemeClass::Extend),
    (0xDF2, 0xDF3, GraphemeClass::SpacingMark),
    (0xE31, 0xE31, GraphemeClass::Extend),
    (0xE33, 0xE33, GraphemeClass::SpacingMark),
    (0xE34, 0xE3A, GraphemeClass::Extend),
    (0xE47, 0xE4E, GraphemeClass::Extend),
    (0xEB1, 0xEB1, GraphemeClass::Extend),
    (0xEB3, 0xEB3, GraphemeClass::SpacingMark),
    (0xEB4, 0xEBC, GraphemeClass::Extend),
    (0xEC8, 0xECE, GraphemeClass::Extend),
    (0xF18, 0xF19, GraphemeClass::Extend),
    (0xF35, 0xF35, GraphemeClass::Extend),
    (0xF37, 0xF37, GraphemeClass::Extend),
    (0xF39, 0xF39, GraphemeClass::Extend),
    (0xF3E, 0xF3F, GraphemeClass::SpacingMark),
    (0xF71, 0xF7E, GraphemeClass::Extend),
    (0xF7F, 0xF7F, GraphemeClass::SpacingMark),
    (0xF80, 0xF84, GraphemeClass::Extend),
    (0xF86, 0xF87, GraphemeClass::Extend),
    (0xF8D, 0xF97, GraphemeClass::Extend),
    (0xF99, 0xFBC, GraphemeClass::Extend),
    (0xFC6, 0xFC6, GraphemeClass::Extend),
    (0x102D, 0x1030, GraphemeClass::Extend),
    (0x1031, 0x1031, GraphemeClass::SpacingMark),
    (0x1032, 0x1037, GraphemeClass::Extend),
    (0x1039, 0x103A, GraphemeClass::Extend),
    (0x103B, 0x103C, GraphemeClass::SpacingMark),
    (0x103D, 0x103E, GraphemeClass::Extend),
    (0x1056, 0x1057, GraphemeClass::SpacingMark),
    (0x1058, 0x1059, GraphemeClass::Extend),
    (0x105E, 0x1060, GraphemeClass::Extend),
    (0x1071, 0x1074, GraphemeClass::Extend),
    (0x1082, 0x1082, GraphemeClass::Extend),
    (0x1084, 0x1084, GraphemeClass::SpacingMark),
    (0x1085, 0x1086, GraphemeClass::Extend),
    (0x108D, 0x108D, GraphemeClass::Extend),
    (0x109D, 0x109D, GraphemeClass::Extend),
    (0x1100, 0x115F, GraphemeClass::L),
    (0x1160, 0x11A7, GraphemeClass::V),
    (0x11A8, 0x11FF, GraphemeClass::T),
    (0x135D, 0x135F, GraphemeClass::Extend),
    (0x1712, 0x1715, GraphemeClass::Extend),
    (0x1732, 0x1734, GraphemeClass::Extend),
    (0x1752, 0x1753, GraphemeClass::Extend),
    (0x1772, 0x1773, GraphemeClass::Extend),
    (0x17B4, 0x17B5, GraphemeClass::Extend),
    (0x17B6, 0x17B6, GraphemeClass::SpacingMark),
    (0x17B7, 0x17BD, GraphemeClass::Extend),
    (0x17BE, 0x17C5, GraphemeClass::SpacingMark),
    (0x17C6, 0x17C6, GraphemeClass::Extend),
    (0x17C7, 0x17C8, GraphemeClass::SpacingMark),
    (0x17C9, 0x17D3, GraphemeClass::Extend),
    (0x17DD, 0x17DD, GraphemeClass::Extend),
    (0x180B, 0x180D, GraphemeClass::Extend),
    (0x180E, 0x180E, GraphemeClass::Control),
    (0x180F, 0x180F, GraphemeClass::Extend),
    (0x1885, 0x1886, GraphemeClass::Extend),
    (0x18A9, 0x18A9, GraphemeClass::Extend),
    (0x1920, 0x1922, GraphemeClass::Extend),
    (0x1923, 0x1926, GraphemeClass::SpacingMark),
    (0x1927, 0x1928, GraphemeClass::Extend),
    (0x1929, 0x192B, GraphemeClass::SpacingMark),
    (0x1930, 0x1931, GraphemeClass::SpacingMark),
    (0x1932, 0x1932, GraphemeClass::Extend),
    (0x1933, 0x1938, GraphemeClass::SpacingMark),
    (0x1939, 0x193B, GraphemeClass::Extend),
    (0x1A17, 0x1A18, GraphemeClass::Extend),
    (0x1A19, 0x1A1A, GraphemeClass::SpacingMark),
    (0x1A1B, 0x1A1B, GraphemeClass::Extend),
    (0x1A55, 0x1A55, GraphemeClass::SpacingMark),
    (0x1A56, 0x1A56, GraphemeClass::Extend),
    (0x1A57, 0x1A57, GraphemeClass::SpacingMark),
    (0x1A58, 0x1A5E, GraphemeClass::Extend),
    (0x1A60, 0x1A60, GraphemeClass::Extend),
    (0x1A62, 0x1A62, GraphemeClass::Extend),
    (0x1A65, 0x1A6C, GraphemeClass::Extend),
    (0x1A6D, 0x1A72, GraphemeClass::SpacingMark),
    (0x1A73, 0x1A7C, GraphemeClass::Extend),
    (0x1A7F, 0x1A7F, GraphemeClass::Extend),
    (0x1AB0, 0x1ACE, GraphemeClass::Extend),
    (0x1B00, 0x1B03, GraphemeClass::Extend),
    (0x1B04, 0x1B04, GraphemeClass::SpacingMark),
    (0x1B34, 0x1B3D, GraphemeClass::Extend),
    (0x1B3E, 0x1B41, GraphemeClass::SpacingMark),
    (0x1B42, 0x1B44, GraphemeClass::Extend),
    (0x1B6B, 0x1B73, GraphemeClass::Extend),
    (0x1B80, 0x1B81, GraphemeClass::Extend),
    (0x1B82, 0x1B82, GraphemeClass::SpacingMark),
    (0x1BA1, 0x1BA1, GraphemeClass::SpacingMark),
    (0x1BA2, 0x1BA5, GraphemeClass::Extend),
    (0x1BA6, 0x1BA7, GraphemeClass::SpacingMark),
    (0x1BA8, 0x1BAD, GraphemeClass::Extend),
    (0x1BE6, 0x1BE6, GraphemeClass::Extend),
    (0x1BE7, 0x1BE7, GraphemeClass::SpacingMark),
    (0x1BE8, 0x1BE9, GraphemeClass::Extend),
    (0x1BEA, 0x1BEC, GraphemeClass::SpacingMark),
    (0x1BED, 0x1BED, GraphemeClass::Extend),
    (0x1BEE, 0x1BEE, GraphemeClass::SpacingMark),
    (0x1BEF, 0x1BF3, GraphemeClass::Extend),
    (0x1C24, 0x1C2B, GraphemeClass::SpacingMark),
    (0x1C2C, 0x1C33, GraphemeClass::Extend),
    (0x1C34, 0x1C35, GraphemeClass::SpacingMark),
    (0x1C36, 0x1C37, GraphemeClass::Extend),
    (0x1CD0, 0x1CD2, GraphemeClass::Extend),
    (0x1CD4, 0x1CE0, GraphemeClass::Extend),
    (0x1CE1, 0x1CE1, GraphemeClass::SpacingMark),
    (0x1CE2, 0x1CE8, GraphemeClass::Extend),
    (0x1CED, 0x1CED, GraphemeClass::Extend),
    (0x1CF4, 0x1CF4, GraphemeClass::Extend),
    (0x1CF7, 0x1CF7, GraphemeClass::SpacingMark),
    (0x1CF8, 0x1CF9, GraphemeClass::Extend),
    (0x1DC0, 0x1DFF, GraphemeClass::Extend),
    (0x200B, 0x200B, GraphemeClass::Control),
    (0x200C, 0x200C, GraphemeClass::Extend),
    (0x200D, 0x200D, GraphemeClass::Zwj),
    (0x200E, 0x200F, GraphemeClass::Control),
    (0x2028, 0x202E, GraphemeClass::Control),
    (0x2060, 0x206F, GraphemeClass::Control),
    (0x20D0, 0x20F0, GraphemeClass::Extend),
    (0x2CEF, 0x2CF1, GraphemeClass::Extend),
    (0x2D7F, 0x2D7F, GraphemeClass::Extend),
    (0x2DE0, 0x2DFF, GraphemeClass::Extend),
    (0x302A, 0x302F, GraphemeClass::Extend),
    (0x3099, 0x309A, GraphemeClass::Extend),
    (0xA66F, 0xA672, GraphemeClass::Extend),
    (0xA674, 0xA67D, GraphemeClass::Extend),
    (0xA69E, 0xA69F, GraphemeClass::Extend),
    (0xA6F0, 0xA6F1, GraphemeClass::Extend),
    (0xA802, 0xA802, GraphemeClass::Extend),
    (0xA806, 0xA806, GraphemeClass::Extend),
    (0xA80B, 0xA80B, GraphemeClass::Extend),
    (0xA823, 0xA824, GraphemeClass::SpacingMark),
    (0xA825, 0xA826, GraphemeClass::Extend),
    (0xA827, 0xA827, GraphemeClass::SpacingMark),
    (0xA82C, 0xA82C, GraphemeClass::Extend),
    (0xA880, 0xA881, GraphemeClass::SpacingMark),
    (0xA8B4, 0xA8C3, GraphemeClass::SpacingMark),
    (0xA8C4, 0xA8C5, GraphemeClass::Extend),
    (0xA8E0, 0xA8F1, GraphemeClass::Extend),
    (0xA8FF, 0xA8FF, GraphemeClass::Extend),
    (0xA926, 0xA92D, GraphemeClass::Extend),
    (0xA947, 0xA951, GraphemeClass::Extend),
    (0xA952, 0xA952, GraphemeClass::SpacingMark),
    (0xA953, 0xA953, GraphemeClass::Extend),
    (0xA960, 0xA97C, GraphemeClass::L),
    (0xA980, 0xA982, GraphemeClass::Extend),
    (0xA983, 0xA983, GraphemeClass::SpacingMark),
    (0xA9B3, 0xA9B3, GraphemeClass::Extend),
    (0xA9B4, 0xA9B5, GraphemeClass::SpacingMark),
    (0xA9B6, 0xA9B9, GraphemeClass::Extend),
    (0xA9BA, 0xA9BB, GraphemeClass::SpacingMark),
    (0xA9BC, 0xA9BD, GraphemeClass::Extend),
    (0xA9BE, 0xA9BF, GraphemeClass::SpacingMark),
    (0xA9C0, 0xA9C0, GraphemeClass::Extend),
    (0xA9E5, 0xA9E5, GraphemeClass::Extend),
    (0xAA29, 0xAA2E, GraphemeClass::Extend),
    (0xAA2F, 0xAA30, GraphemeClass::SpacingMark),
    (0xAA31, 0xAA32, GraphemeClass::Extend),
    (0xAA33, 0xAA34, GraphemeClass::SpacingMark),
    (0xAA35, 0xAA36, GraphemeClass::Extend),
    (0xAA43, 0xAA43, GraphemeClass::Extend),
    (0xAA4C, 0xAA4C, GraphemeClass::Extend),
    (0xAA4D, 0xAA4D, GraphemeClass::SpacingMark),
    (0xAA7C, 0xAA7C, GraphemeClass::Extend),
    (0xAAB0, 0xAAB0, GraphemeClass::Extend),
    (0xAAB2, 0xAAB4, GraphemeClass::Extend),
    (0xAAB7, 0xAAB8, GraphemeClass::Extend),
    (0xAABE, 0xAABF, GraphemeClass::Extend),
    (0xAAC1, 0xAAC1, GraphemeClass::Extend),
    (0xAAEB, 0xAAEB, GraphemeClass::SpacingMark),
    (0xAAEC, 0xAAED, GraphemeClass::Extend),
    (0xAAEE, 0xAAEF, GraphemeClass::SpacingMark),
    (0xAAF5, 0xAAF5, GraphemeClass::SpacingMark),
    (0xAAF6, 0xAAF6, GraphemeClass::Extend),
    (0xABE3, 0xABE4, GraphemeClass::SpacingMark),
    (0xABE5, 0xABE5, GraphemeClass::Extend),
    (0xABE6, 0xABE7, GraphemeClass::SpacingMark),
    (0xABE8, 0xABE8, GraphemeClass::Extend),
    (0xABE9, 0xABEA, GraphemeClass::SpacingMark),
    (0xABEC, 0xABEC, GraphemeClass::SpacingMark),
    (0xABED, 0xABED, GraphemeClass::Extend),
    (0xD7B0, 0xD7C6, GraphemeClass::V),
    (0xD7CB, 0xD7FB, GraphemeClass::T),
    (0xFB1E, 0xFB1E, GraphemeClass::Extend),
    (0xFE00, 0xFE0F, GraphemeClass::Extend),
    (0xFE20, 0xFE2F, GraphemeClass::Extend),
    (0xFEFF, 0xFEFF, GraphemeClass::Control),
    (0xFF9E, 0xFF9F, GraphemeClass::Extend),
    (0xFFF0, 0xFFFB, GraphemeClass::Control),
    (0x101FD, 0x101FD, GraphemeClass::Extend),
    (0x102E0, 0x102E0, GraphemeClass::Extend),
    (0x10376, 0x1037A, GraphemeClass::Extend),
    (0x10A01, 0x10A03, GraphemeClass::Extend),
    (0x10A05, 0x10A06, GraphemeClass::Extend),
    (0x10A0C, 0x10A0F, GraphemeClass::Extend),
    (0x10A38, 0x10A3A, GraphemeClass::Extend),
    (0x10A3F, 0x10A3F, GraphemeClass::Extend),
    (0x10AE5, 0x10AE6, GraphemeClass::Extend),
    (0x10D24, 0x10D27, GraphemeClass::Extend),
    (0x10D69, 0x10D6D, GraphemeClass::Extend),
    (0x10EAB, 0x10EAC, GraphemeClass::Extend),
    (0x10EFC, 0x10EFF, GraphemeClass::Extend),
    (0x10F46, 0x10F50, GraphemeClass::Extend),
    (0x10F82, 0x10F85, GraphemeClass::Extend),
    (0x11000, 0x11000, GraphemeClass::SpacingMark),
    (0x11001, 0x11001, GraphemeClass::Extend),
    (0x11002, 0x11002, GraphemeClass::SpacingMark),
    (0x11038, 0x11046, GraphemeClass::Extend),
    (0x11070, 0x11070, GraphemeClass::Extend),
    (0x11073, 0x11074, GraphemeClass::Extend),
    (0x1107F, 0x11081, GraphemeClass::Extend),
    (0x11082, 0x11082, GraphemeClass::SpacingMark),
    (0x110B0, 0x110B2, GraphemeClass::SpacingMark),
    (0x110B3, 0x110B6, GraphemeClass::Extend),
    (0x110B7, 0x110B8, GraphemeClass::SpacingMark),
    (0x110B9, 0x110BA, GraphemeClass::Extend),
    (0x110BD, 0x110BD, GraphemeClass::Prepend),
    (0x110C2, 0x110C2, GraphemeClass::Extend),
    (0x110CD, 0x110CD, GraphemeClass::Prepend),
    (0x11100, 0x11102, GraphemeClass::Extend),
    (0x11127, 0x1112B, GraphemeClass::Extend),
    (0x1112C, 0x1112C, GraphemeClass::SpacingMark),
    (0x1112D, 0x11134, GraphemeClass::Extend),
    (0x11145, 0x11146, GraphemeClass::SpacingMark),
    (0x11173, 0x11173, GraphemeClass::Extend),
    (0x11180, 0x11181, GraphemeClass::Extend),
    (0x11182, 0x11182, GraphemeClass::SpacingMark),
    (0x111B3, 0x111B5, GraphemeClass::SpacingMark),
    (0x111B6, 0x111BE, GraphemeClass::Extend),
    (0x111BF, 0x111BF, GraphemeClass::SpacingMark),
    (0x111C0, 0x111C0, GraphemeClass::Extend),
    (0x111C2, 0x111C3, GraphemeClass::Prepend),
    (0x111C9, 0x111CC, GraphemeClass::Extend),
    (0x111CE, 0x111CE, GraphemeClass::SpacingMark),
    (0x111CF, 0x111CF, GraphemeClass::Extend),
    (0x1122C, 0x1122E, GraphemeClass::SpacingMark),
    (0x1122F, 0x11231, GraphemeClass::Extend),
    (0x11232, 0x11233, GraphemeClass::SpacingMark),
    (0x11234, 0x11237, GraphemeClass::Extend),
    (0x1123E, 0x1123E, GraphemeClass::Extend),
    (0x11241, 0x11241, GraphemeClass::Extend),
    (0x112DF, 0x112DF, GraphemeClass::Extend),
    (0x112E0, 0x112E2, GraphemeClass::SpacingMark),
    (0x112E3, 0x112EA, GraphemeClass::Extend),
    (0x11300, 0x11301, GraphemeClass::Extend),
    (0x11302, 0x11303, GraphemeClass::SpacingMark),
    (0x1133B, 0x1133C, GraphemeClass::Extend),
    (0x1133E, 0x1133E, GraphemeClass::Extend),
    (0x1133F, 0x1133F, GraphemeClass::SpacingMark),
    (0x11340, 0x11340, GraphemeClass::Extend),
    (0x11341, 0x11344, GraphemeClass::SpacingMark),
    (0x11347, 0x11348, GraphemeClass::SpacingMark),
    (0x1134B, 0x1134C, GraphemeClass::SpacingMark),
    (0x1134D, 0x1134D, GraphemeClass::Extend),
    (0x11357, 0x11357, GraphemeClass::Extend),
    (0x11362, 0x11363, GraphemeClass::SpacingMark),
    (0x11366, 0x1136C, GraphemeClass::Extend),
    (0x11370, 0x11374, GraphemeClass::Extend),
    (0x113B8, 0x113B8, GraphemeClass::Extend),
    (0x113B9, 0x113BA, GraphemeClass::SpacingMark),
    (0x113BB, 0x113C0, GraphemeClass::Extend),
    (0x113C2, 0x113C2, GraphemeClass::Extend),
    (0x113C5, 0x113C5, GraphemeClass::Extend),
    (0x113C7, 0x113C9, GraphemeClass::Extend),
    (0x113CA, 0x113CA, GraphemeClass::SpacingMark),
    (0x113CC, 0x113CD, GraphemeClass::SpacingMark),
    (0x113CE, 0x113D0, GraphemeClass::Extend),
    (0x113D1, 0x113D1, GraphemeClass::Prepend),
    (0x113D2, 0x113D2, GraphemeClass::Extend),
    (0x113E1, 0x113E2, GraphemeClass::Extend),
    (0x11435, 0x11437, GraphemeClass::SpacingMark),
    (0x11438, 0x1143F, GraphemeClass::Extend),
    (0x11440, 0x11441, GraphemeClass::SpacingMark),
    (0x11442, 0x11444, GraphemeClass::Extend),
    (0x11445, 0x11445, GraphemeClass::SpacingMark),
    (0x11446, 0x11446, GraphemeClass::Extend),
    (0x1145E, 0x1145E, GraphemeClass::Extend),
    (0x114B0, 0x114B0, GraphemeClass::Extend),
    (0x114B1, 0x114B2, GraphemeClass::SpacingMark),
    (0x114B3, 0x114B8, GraphemeClass::Extend),
    (0x114B9, 0x114B9, GraphemeClass::SpacingMark),
    (0x114BA, 0x114BA, GraphemeClass::Extend),
    (0x114BB, 0x114BC, GraphemeClass::SpacingMark),
    (0x114BD, 0x114BD, GraphemeClass::Extend),
    (0x114BE, 0x114BE, GraphemeClass::SpacingMark),
    (0x114BF, 0x114C0, GraphemeClass::Extend),
    (0x114C1, 0x114C1, GraphemeClass::SpacingMark),
    (0x114C2, 0x114C3, GraphemeClass::Extend),
    (0x115AF, 0x115AF, GraphemeClass::Extend),
    (0x115B0, 0x115B1, GraphemeClass::SpacingMark),
    (0x115B2, 0x115B5, GraphemeClass::Extend),
    (0x115B8, 0x115BB, GraphemeClass::SpacingMark),
    (0x115BC, 0x115BD, GraphemeClass::Extend),
    (0x115BE, 0x115BE, GraphemeClass::SpacingMark),
    (0x115BF, 0x115C0, GraphemeClass::Extend),
    (0x115DC, 0x115DD, GraphemeClass::Extend),
    (0x11630, 0x11632, GraphemeClass::SpacingMark),
    (0x11633, 0x1163A, GraphemeClass::Extend),
    (0x1163B, 0x1163C, GraphemeClass::SpacingMark),
    (0x1163D, 0x1163D, GraphemeClass::Extend),
    (0x1163E, 0x1163E, GraphemeClass::SpacingMark),
    (0x1163F, 0x11640, GraphemeClass::Extend),
    (0x116AB, 0x116AB, GraphemeClass::Extend),
    (0x116AC, 0x116AC, GraphemeClass::SpacingMark),
    (0x116AD, 0x116AD, GraphemeClass::Extend),
    (0x116AE, 0x116AF, GraphemeClass::SpacingMark),
    (0x116B0, 0x116B7, GraphemeClass::Extend),
    (0x1171D, 0x1171D, GraphemeClass::Extend),
    (0x1171E, 0x1171E, GraphemeClass::SpacingMark),
    (0x1171F, 0x1171F, GraphemeClass::Extend),
    (0x11722, 0x11725, GraphemeClass::Extend),
    (0x11726, 0x11726, GraphemeClass::SpacingMark),
    (0x11727, 0x1172B, GraphemeClass::Extend),
    (0x1182C, 0x1182E, GraphemeClass::SpacingMark),
    (0x1182F, 0x11837, GraphemeClass::Extend),
    (0x11838, 0x11838, GraphemeClass::SpacingMark),
    (0x11839, 0x1183A, GraphemeClass::Extend),
    (0x11930, 0x11930, GraphemeClass::Extend),
    (0x11931, 0x11935, GraphemeClass::SpacingMark),
    (0x11937, 0x11938, GraphemeClass::SpacingMark),
    (0x1193B, 0x1193E, GraphemeClass::Extend),
    (0x1193F, 0x1193F, GraphemeClass::Prepend),
    (0x11940, 0x11940, GraphemeClass::SpacingMark),
    (0x11941, 0x11941, GraphemeClass::Prepend),
    (0x11942, 0x11942, GraphemeClass::SpacingMark),
    (0x11943, 0x11943, GraphemeClass::Extend),
    (0x119D1, 0x119D3, GraphemeClass::SpacingMark),
    (0x119D4, 0x119D7, GraphemeClass::Extend),
    (0x119DA, 0x119DB, GraphemeClass::Extend),
    (0x119DC, 0x119DF, GraphemeClass::SpacingMark),
    (0x119E0, 0x119E0, GraphemeClass::Extend),
    (0x119E4, 0x119E4, GraphemeClass::SpacingMark),
    (0x11A01, 0x11A0A, GraphemeClass::Extend),
    (0x11A33, 0x11A38, GraphemeClass::Extend),
    (0x11A39, 0x11A39, GraphemeClass::SpacingMark),
    (0x11A3A, 0x11A3A, GraphemeClass::Prepend),
    (0x11A3B, 0x11A3E, GraphemeClass::Extend),
    (0x11A47, 0x11A47, GraphemeClass::Extend),
    (0x11A51, 0x11A56, GraphemeClass::Extend),
    (0x11A57, 0x11A58, GraphemeClass::SpacingMark),
    (0x11A59, 0x11A5B, GraphemeClass::Extend),
    (0x11A84, 0x11A89, GraphemeClass::Prepend),
    (0x11A8A, 0x11A96, GraphemeClass::Extend),
    (0x11A97, 0x11A97, GraphemeClass::SpacingMark),
    (0x11A98, 0x11A99, GraphemeClass::Extend),
    (0x11C2F, 0x11C2F, GraphemeClass::SpacingMark),
    (0x11C30, 0x11C36, GraphemeClass::Extend),
    (0x11C38, 0x11C3D, GraphemeClass::Extend),
    (0x11C3E, 0x11C3E, GraphemeClass::SpacingMark),
    (0x11C3F, 0x11C3F, GraphemeClass::Extend),
    (0x11C92, 0x11CA7, GraphemeClass::Extend),
    (0x11CA9, 0x11CA9, GraphemeClass::SpacingMark),
    (0x11CAA, 0x11CB0, GraphemeClass::Extend),
    (0x11CB1, 0x11CB1, GraphemeClass::SpacingMark),
    (0x11CB2, 0x11CB3, GraphemeClass::Extend),
    (0x11CB4, 0x11CB4, GraphemeClass::SpacingMark),
    (0x11CB5, 0x11CB6, GraphemeClass::Extend),
    (0x11D31, 0x11D36, GraphemeClass::Extend),
    (0x11D3A, 0x11D3A, GraphemeClass::Extend),
    (0x11D3C, 0x11D3D, GraphemeClass::Extend),
    (0x11D3F, 0x11D45, GraphemeClass::Extend),
    (0x11D46, 0x11D46, GraphemeClass::Prepend),
    (0x11D47, 0x11D47, GraphemeClass::Extend),
    (0x11D8A, 0x11D8E, GraphemeClass::SpacingMark),
    (0x11D90, 0x11D91, GraphemeClass::Extend),
    (0x11D93, 0x11D94, GraphemeClass::SpacingMark),
    (0x11D95, 0x11D95, GraphemeClass::Extend),
    (0x11D96, 0x11D96, GraphemeClass::SpacingMark),
    (0x11D97, 0x11D97, GraphemeClass::Extend),
    (0x11EF3, 0x11EF4, GraphemeClass::Extend),
    (0x11EF5, 0x11EF6, GraphemeClass::SpacingMark),
    (0x11F00, 0x11F01, GraphemeClass::Extend),
    (0x11F02, 0x11F02, GraphemeClass::Prepend),
    (0x11F03, 0x11F03, GraphemeClass::SpacingMark),
    (0x11F34, 0x11F35, GraphemeClass::SpacingMark),
    (0x11F36, 0x11F3A, GraphemeClass::Extend),
    (0x11F3E, 0x11F3F, GraphemeClass::SpacingMark),
    (0x11F40, 0x11F42, GraphemeClass::Extend),
    (0x11F5A, 0x11F5A, GraphemeClass::Extend),
    (0x13430, 0x1343F, GraphemeClass::Control),
    (0x13440, 0x13440, GraphemeClass::Extend),
    (0x13447, 0x13455, GraphemeClass::Extend),
    (0x1611E, 0x16129, GraphemeClass::Extend),
    (0x1612A, 0x1612C, GraphemeClass::SpacingMark),
    (0x1612D, 0x1612F, GraphemeClass::Extend),
    (0x16AF0, 0x16AF4, GraphemeClass::Extend),
    (0x16B30, 0x16B36, GraphemeClass::Extend),
    (0x16D63, 0x16D63, GraphemeClass::V),
    (0x16D67, 0x16D6A, GraphemeClass::V),
    (0x16F4F, 0x16F4F, GraphemeClass::Extend),
    (0x16F51, 0x16F87, GraphemeClass::SpacingMark),
    (0x16F8F, 0x16F92, GraphemeClass::Extend),
    (0x16FE4, 0x16FE4, GraphemeClass::Extend),
    (0x16FF0, 0x16FF1, GraphemeClass::Extend),
    (0x1BC9D, 0x1BC9E, GraphemeClass::Extend),
    (0x1BCA0, 0x1BCA3, GraphemeClass::Control),
    (0x1CF00, 0x1CF2D, GraphemeClass::Extend),
    (0x1CF30, 0x1CF46, GraphemeClass::Extend),
    (0x1D165, 0x1D169, GraphemeClass::Extend),
    (0x1D16D, 0x1D172, GraphemeClass::Extend),
    (0x1D173, 0x1D17A, GraphemeClass::Control),
    (0x1D17B, 0x1D182, GraphemeClass::Extend),
    (0x1D185, 0x1D18B, GraphemeClass::Extend),
    (0x1D1AA, 0x1D1AD, GraphemeClass::Extend),
    (0x1D242, 0x1D244, GraphemeClass::Extend),
    (0x1DA00, 0x1DA36, GraphemeClass::Extend),
    (0x1DA3B, 0x1DA6C, GraphemeClass::Extend),
    (0x1DA75, 0x1DA75, GraphemeClass::Extend),
    (0x1DA84, 0x1DA84, GraphemeClass::Extend),
    (0x1DA9B, 0x1DA9F, GraphemeClass::Extend),
    (0x1DAA1, 0x1DAAF, GraphemeClass::Extend),
    (0x1E000, 0x1E006, GraphemeClass::Extend),
    (0x1E008, 0x1E018, GraphemeClass::Extend),
    (0x1E01B, 0x1E021, GraphemeClass::Extend),
    (0x1E023, 0x1E024, GraphemeClass::Extend),
    (0x1E026, 0x1E02A, GraphemeClass::Extend),
    (0x1E08F, 0x1E08F, GraphemeClass::Extend),
    (0x1E130, 0x1E136, GraphemeClass::Extend),
    (0x1E2AE, 0x1E2AE, GraphemeClass::Extend),
    (0x1E2EC, 0x1E2EF, GraphemeClass::Extend),
    (0x1E4EC, 0x1E4EF, GraphemeClass::Extend),
    (0x1E5EE, 0x1E5EF, GraphemeClass::Extend),
    (0x1E8D0, 0x1E8D6, GraphemeClass::Extend),
    (0x1E944, 0x1E94A, GraphemeClass::Extend),
    (0x1F1E6, 0x1F1FF, GraphemeClass::RegionalIndicator),
    (0x1F3FB, 0x1F3FF, GraphemeClass::Extend),
    (0xE0000, 0xE001F, GraphemeClass::Control),
    (0xE0020, 0xE007F, GraphemeClass::Extend),
    (0xE0080, 0xE00FF, GraphemeClass::Control),
    (0xE0100, 0xE01EF, GraphemeClass::Extend),
    (0xE01F0, 0xE0FFF, GraphemeClass::Control),
];

const CONJUNCT_RANGES: &[(u32, u32, ConjunctClass)] = &[
    (0x300, 0x36F, ConjunctClass::Extend),
    (0x483, 0x489, ConjunctClass::Extend),
    (0x591, 0x5BD, ConjunctClass::Extend),
    (0x5BF, 0x5BF, ConjunctClass::Extend),
    (0x5C1, 0x5C2, ConjunctClass::Extend),
    (0x5C4, 0x5C5, ConjunctClass::Extend),
    (0x5C7, 0x5C7, ConjunctClass::Extend),
    (0x610, 0x61A, ConjunctClass::Extend),
    (0x64B, 0x65F, ConjunctClass::Extend),
    (0x670, 0x670, ConjunctClass::Extend),
    (0x6D6, 0x6DC, ConjunctClass::Extend),
    (0x6DF, 0x6E4, ConjunctClass::Extend),
    (0x6E7, 0x6E8, ConjunctClass::Extend),
    (0x6EA, 0x6ED, ConjunctClass::Extend),
    (0x711, 0x711, ConjunctClass::Extend),
    (0x730, 0x74A, ConjunctClass::Extend),
    (0x7A6, 0x7B0, ConjunctClass::Extend),
    (0x7EB, 0x7F3, ConjunctClass::Extend),
    (0x7FD, 0x7FD, ConjunctClass::Extend),
    (0x816, 0x819, ConjunctClass::Extend),
    (0x81B, 0x823, ConjunctClass::Extend),
    (0x825, 0x827, ConjunctClass::Extend),
    (0x829, 0x82D, ConjunctClass::Extend),
    (0x859, 0x85B, ConjunctClass::Extend),
    (0x897, 0x89F, ConjunctClass::Extend),
    (0x8CA, 0x8E1, ConjunctClass::Extend),
    (0x8E3, 0x902, ConjunctClass::Extend),
    (0x915, 0x939, ConjunctClass::Consonant),
    (0x93A, 0x93A, ConjunctClass::Extend),
    (0x93C, 0x93C, ConjunctClass::Extend),
    (0x941, 0x948, ConjunctClass::Extend),
    (0x94D, 0x94D, ConjunctClass::Linker),
    (0x951, 0x957, ConjunctClass::Extend),
    (0x958, 0x95F, ConjunctClass::Consonant),
    (0x962, 0x963, ConjunctClass::Extend),
    (0x978, 0x97F, ConjunctClass::Consonant),
    (0x981, 0x981, ConjunctClass::Extend),
    (0x995, 0x9A8, ConjunctClass::Consonant),
    (0x9AA, 0x9B0, ConjunctClass::Consonant),
    (0x9B2, 0x9B2, ConjunctClass::Consonant),
    (0x9B6, 0x9B9, ConjunctClass::Consonant),
    (0x9BC, 0x9BC, ConjunctClass::Extend),
    (0x9BE, 0x9BE, ConjunctClass::Extend),
    (0x9C1, 0x9C4, ConjunctClass::Extend),
    (0x9CD, 0x9CD, ConjunctClass::Linker),
    (0x9D7, 0x9D7, ConjunctClass::Extend),
    (0x9DC, 0x9DD, ConjunctClass::Consonant),
    (0x9DF, 0x9DF, ConjunctClass::Consonant),
    (0x9E2, 0x9E3, ConjunctClass::Extend),
    (0x9F0, 0x9F1, ConjunctClass::Consonant),
    (0x9FE, 0x9FE, ConjunctClass::Extend),
    (0xA01, 0xA02, ConjunctClass::Extend),
    (0xA3C, 0xA3C, ConjunctClass::Extend),
    (0xA41, 0xA42, ConjunctClass::Extend),
    (0xA47, 0xA48, ConjunctClass::Extend),
    (0xA4B, 0xA4D, ConjunctClass::Extend),
    (0xA51, 0xA51, ConjunctClass::Extend),
    (0xA70, 0xA71, ConjunctClass::Extend),
    (0xA75, 0xA75, ConjunctClass::Extend),
    (0xA81, 0xA82, ConjunctClass::Extend),
    (0xA95, 0xAA8, ConjunctClass::Consonant),
    (0xAAA, 0xAB0, ConjunctClass::Consonant),
    (0xAB2, 0xAB3, ConjunctClass::Consonant),
    (0xAB5, 0xAB9, ConjunctClass::Consonant),
    (0xABC, 0xABC, ConjunctClass::Extend),
    (0xAC1, 0xAC5, ConjunctClass::Extend),
    (0xAC7, 0xAC8, ConjunctClass::Extend),
    (0xACD, 0xACD, ConjunctClass::Linker),
    (0xAE2, 0xAE3, ConjunctClass::Extend),
    (0xAF9, 0xAF9, ConjunctClass::Consonant),
    (0xAFA, 0xAFF, ConjunctClass::Extend),
    (0xB01, 0xB01, ConjunctClass::Extend),
    (0xB15, 0xB28, ConjunctClass::Consonant),
    (0xB2A, 0xB30, ConjunctClass::Consonant),
    (0xB32, 0xB33, ConjunctClass::Consonant),
    (0xB35, 0xB39, ConjunctClass::Consonant),
    (0xB3C, 0xB3C, ConjunctClass::Extend),
    (0xB3E, 0xB3F, ConjunctClass::Extend),
    (0xB41, 0xB44, ConjunctClass::Extend),
    (0xB4D, 0xB4D, ConjunctClass::Linker),
    (0xB55, 0xB57, ConjunctClass::Extend),
    (0xB5C, 0xB5D, ConjunctClass::Consonant),
    (0xB5F, 0xB5F, ConjunctClass::Consonant),
    (0xB62, 0xB63, ConjunctClass::Extend),
    (0xB71, 0xB71, ConjunctClass::Consonant),
    (0xB82, 0xB82, ConjunctClass::Extend),
    (0xBBE, 0xBBE, ConjunctClass::Extend),
    (0xBC0, 0xBC0, ConjunctClass::Extend),
    (0xBCD, 0xBCD, ConjunctClass::Extend),
    (0xBD7, 0xBD7, ConjunctClass::Extend),
    (0xC00, 0xC00, ConjunctClass::Extend),
    (0xC04, 0xC04, ConjunctClass::Extend),
    (0xC15, 0xC28, ConjunctClass::Consonant),
    (0xC2A, 0xC39, ConjunctClass::Consonant),
    (0xC3C, 0xC3C, ConjunctClass::Extend),
    (0xC3E, 0xC40, ConjunctClass::Extend),
    (0xC46, 0xC48, ConjunctClass::Extend),
    (0xC4A, 0xC4C, ConjunctClass::Extend),
    (0xC4D, 0xC4D, ConjunctClass::Linker),
    (0xC55, 0xC56, ConjunctClass::Extend),
    (0xC58, 0xC5A, ConjunctClass::Consonant),
    (0xC62, 0xC63, ConjunctClass::Extend),
    (0xC81, 0xC81, ConjunctClass::Extend),
    (0xCBC, 0xCBC, ConjunctClass::Extend),
    (0xCBF, 0xCC0, ConjunctClass::Extend),
    (0xCC2, 0xCC2, ConjunctClass::Extend),
    (0xCC6, 0xCC8, ConjunctClass::Extend),
    (0xCCA, 0xCCD, ConjunctClass::Extend),
    (0xCD5, 0xCD6, ConjunctClass::Extend),
    (0xCE2, 0xCE3, ConjunctClass::Extend),
    (0xD00, 0xD01, ConjunctClass::Extend),
    (0xD15, 0xD3A, ConjunctClass::Consonant),
    (0xD3B, 0xD3C, ConjunctClass::Extend),
    (0xD3E, 0xD3E, ConjunctClass::Extend),
    (0xD41, 0xD44, ConjunctClass::Extend),
    (0xD4D, 0xD4D, ConjunctClass::Linker),
    (0xD57, 0xD57, ConjunctClass::Extend),
    (0xD62, 0xD63, ConjunctClass::Extend),
    (0xD81, 0xD81, ConjunctClass::Extend),
    (0xDCA, 0xDCA, ConjunctClass::Extend),
    (0xDCF, 0xDCF, ConjunctClass::Extend),
    (0xDD2, 0xDD4, ConjunctClass::Extend),
    (0xDD6, 0xDD6, ConjunctClass::Extend),
    (0xDDF, 0xDDF, ConjunctClass::Extend),
    (0xE31, 0xE31, ConjunctClass::Extend),
    (0xE34, 0xE3A, ConjunctClass::Extend),
    (0xE47, 0xE4E, ConjunctClass::Extend),
    (0xEB1, 0xEB1, ConjunctClass::Extend),
    (0xEB4, 0xEBC, ConjunctClass::Extend),
    (0xEC8, 0xECE, ConjunctClass::Extend),
    (0xF18, 0xF19, ConjunctClass::Extend),
    (0xF35, 0xF35, ConjunctClass::Extend),
    (0xF37, 0xF37, ConjunctClass::Extend),
    (0xF39, 0xF39, ConjunctClass::Extend),
    (0xF71, 0xF7E, ConjunctClass::Extend),
    (0xF80, 0xF84, ConjunctClass::Extend),
    (0xF86, 0xF87, ConjunctClass::Extend),
    (0xF8D, 0xF97, ConjunctClass::Extend),
    (0xF99, 0xFBC, ConjunctClass::Extend),
    (0xFC6, 0xFC6, ConjunctClass::Extend),
    (0x102D, 0x1030, ConjunctClass::Extend),
    (0x1032, 0x1037, ConjunctClass::Extend),
    (0x1039, 0x103A, ConjunctClass::Extend),
    (0x103D, 0x103E, ConjunctClass::Extend),
    (0x1058, 0x1059, ConjunctClass::Extend),
    (0x105E, 0x1060, ConjunctClass::Extend),
    (0x1071, 0x1074, ConjunctClass::Extend),
    (0x1082, 0x1082, ConjunctClass::Extend),
    (0x1085, 0x1086, ConjunctClass::Extend),
    (0x108D, 0x108D, ConjunctClass::Extend),
    (0x109D, 0x109D, ConjunctClass::Extend),
    (0x135D, 0x135F, ConjunctClass::Extend),
    (0x1712, 0x1715, ConjunctClass::Extend),
    (0x1732, 0x1734, ConjunctClass::Extend),
    (0x1752, 0x1753, ConjunctClass::Extend),
    (0x1772, 0x1773, ConjunctClass::Extend),
    (0x17B4, 0x17B5, ConjunctClass::Extend),
    (0x17B7, 0x17BD, ConjunctClass::Extend),
    (0x17C6, 0x17C6, ConjunctClass::Extend),
    (0x17C9, 0x17D3, ConjunctClass::Extend),
    (0x17DD, 0x17DD, ConjunctClass::Extend),
    (0x180B, 0x180D, ConjunctClass::Extend),
    (0x180F, 0x180F, ConjunctClass::Extend),
    (0x1885, 0x1886, ConjunctClass::Extend),
    (0x18A9, 0x18A9, ConjunctClass::Extend),
    (0x1920, 0x1922, ConjunctClass::Extend),
    (0x1927, 0x1928, ConjunctClass::Extend),
    (0x1932, 0x1932, ConjunctClass::Extend),
    (0x1939, 0x193B, ConjunctClass::Extend),
    (0x1A17, 0x1A18, ConjunctClass::Extend),
    (0x1A1B, 0x1A1B, ConjunctClass::Extend),
    (0x1A56, 0x1A56, ConjunctClass::Extend),
    (0x1A58, 0x1A5E, ConjunctClass::Extend),
    (0x1A60, 0x1A60, ConjunctClass::Extend),
    (0x1A62, 0x1A62, ConjunctClass::Extend),
    (0x1A65, 0x1A6C, ConjunctClass::Extend),
    (0x1A73, 0x1A7C, ConjunctClass::Extend),
    (0x1A7F, 0x1A7F, ConjunctClass::Extend),
    (0x1AB0, 0x1ACE, ConjunctClass::Extend),
    (0x1B00, 0x1B03, ConjunctClass::Extend),
    (0x1B34, 0x1B3D, ConjunctClass::Extend),
    (0x1B42, 0x1B44, ConjunctClass::Extend),
    (0x1B6B, 0x1B73, ConjunctClass::Extend),
    (0x1B80, 0x1B81, ConjunctClass::Extend),
    (0x1BA2, 0x1BA5, ConjunctClass::Extend),
    (0x1BA8, 0x1BAD, ConjunctClass::Extend),
    (0x1BE6, 0x1BE6, ConjunctClass::Extend),
    (0x1BE8, 0x1BE9, ConjunctClass::Extend),
    (0x1BED, 0x1BED, ConjunctClass::Extend),
    (0x1BEF, 0x1BF3, ConjunctClass::Extend),
    (0x1C2C, 0x1C33, ConjunctClass::Extend),
    (0x1C36, 0x1C37, ConjunctClass::Extend),
    (0x1CD0, 0x1CD2, ConjunctClass::Extend),
    (0x1CD4, 0x1CE0, ConjunctClass::Extend),
    (0x1CE2, 0x1CE8, ConjunctClass::Extend),
    (0x1CED, 0x1CED, ConjunctClass::Extend),
    (0x1CF4, 0x1CF4, ConjunctClass::Extend),
    (0x1CF8, 0x1CF9, ConjunctClass::Extend),
    (0x1DC0, 0x1DFF, ConjunctClass::Extend),
    (0x200D, 0x200D, ConjunctClass::Extend),
    (0x20D0, 0x20F0, ConjunctClass::Extend),
    (0x2CEF, 0x2CF1, ConjunctClass::Extend),
    (0x2D7F, 0x2D7F, ConjunctClass::Extend),
    (0x2DE0, 0x2DFF, ConjunctClass::Extend),
    (0x302A, 0x302F, ConjunctClass::Extend),
    (0x3099, 0x309A, ConjunctClass::Extend),
    (0xA66F, 0xA672, ConjunctClass::Extend),
    (0xA674, 0xA67D, ConjunctClass::Extend),
    (0xA69E, 0xA69F, ConjunctClass::Extend),
    (0xA6F0, 0xA6F1, ConjunctClass::Extend),
    (0xA802, 0xA802, ConjunctClass::Extend),
    (0xA806, 0xA806, ConjunctClass::Extend),
    (0xA80B, 0xA80B, ConjunctClass::Extend),
    (0xA825, 0xA826, ConjunctClass::Extend),
    (0xA82C, 0xA82C, ConjunctClass::Extend),
    (0xA8C4, 0xA8C5, ConjunctClass::Extend),
    (0xA8E0, 0xA8F1, ConjunctClass::Extend),
    (0xA8FF, 0xA8FF, ConjunctClass::Extend),
    (0xA926, 0xA92D, ConjunctClass::Extend),
    (0xA947, 0xA951, ConjunctClass::Extend),
    (0xA953, 0xA953, ConjunctClass::Extend),
    (0xA980, 0xA982, ConjunctClass::Extend),
    (0xA9B3, 0xA9B3, ConjunctClass::Extend),
    (0xA9B6, 0xA9B9, ConjunctClass::Extend),
    (0xA9BC, 0xA9BD, ConjunctClass::Extend),
    (0xA9C0, 0xA9C0, ConjunctClass::Extend),
    (0xA9E5, 0xA9E5, ConjunctClass::Extend),
    (0xAA29, 0xAA2E, ConjunctClass::Extend),
    (0xAA31, 0xAA32, ConjunctClass::Extend),
    (0xAA35, 0xAA36, ConjunctClass::Extend),
    (0xAA43, 0xAA43, ConjunctClass::Extend),
    (0xAA4C, 0xAA4C, ConjunctClass::Extend),
    (0xAA7C, 0xAA7C, ConjunctClass::Extend),
    (0xAAB0, 0xAAB0, ConjunctClass::Extend),
    (0xAAB2, 0xAAB4, ConjunctClass::Extend),
    (0xAAB7, 0xAAB8, ConjunctClass::Extend),
    (0xAABE, 0xAABF, ConjunctClass::Extend),
    (0xAAC1, 0xAAC1, ConjunctClass::Extend),
    (0xAAEC, 0xAAED, ConjunctClass::Extend),
    (0xAAF6, 0xAAF6, ConjunctClass::Extend),
    (0xABE5, 0xABE5, ConjunctClass::Extend),
    (0xABE8, 0xABE8, ConjunctClass::Extend),
    (0xABED, 0xABED, ConjunctClass::Extend),
    (0xFB1E, 0xFB1E, ConjunctClass::Extend),
    (0xFE00, 0xFE0F, ConjunctClass::Extend),
    (0xFE20, 0xFE2F, ConjunctClass::Extend),
    (0xFF9E, 0xFF9F, ConjunctClass::Extend),
    (0x101FD, 0x101FD, ConjunctClass::Extend),
    (0x102E0, 0x102E0, ConjunctClass::Extend),
    (0x10376, 0x1037A, ConjunctClass::Extend),
    (0x10A01, 0x10A03, ConjunctClass::Extend),
    (0x10A05, 0x10A06, ConjunctClass::Extend),
    (0x10A0C, 0x10A0F, ConjunctClass::Extend),
    (0x10A38, 0x10A3A, ConjunctClass::Extend),
    (0x10A3F, 0x10A3F, ConjunctClass::Extend),
    (0x10AE5, 0x10AE6, ConjunctClass::Extend),
    (0x10D24, 0x10D27, ConjunctClass::Extend),
    (0x10D69, 0x10D6D, ConjunctClass::Extend),
    (0x10EAB, 0x10EAC, ConjunctClass::Extend),
    (0x10EFC, 0x10EFF, ConjunctClass::Extend),
    (0x10F46, 0x10F50, ConjunctClass::Extend),
    (0x10F82, 0x10F85, ConjunctClass::Extend),
    (0x11001, 0x11001, ConjunctClass::Extend),
    (0x11038, 0x11046, ConjunctClass::Extend),
    (0x11070, 0x11070, ConjunctClass::Extend),
    (0x11073, 0x11074, ConjunctClass::Extend),
    (0x1107F, 0x11081, ConjunctClass::Extend),
    (0x110B3, 0x110B6, ConjunctClass::Extend),
    (0x110B9, 0x110BA, ConjunctClass::Extend),
    (0x110C2, 0x110C2, ConjunctClass::Extend),
    (0x11100, 0x11102, ConjunctClass::Extend),
    (0x11127, 0x1112B, ConjunctClass::Extend),
    (0x1112D, 0x11134, ConjunctClass::Extend),
    (0x11173, 0x11173, ConjunctClass::Extend),
    (0x11180, 0x11181, ConjunctClass::Extend),
    (0x111B6, 0x111BE, ConjunctClass::Extend),
    (0x111C0, 0x111C0, ConjunctClass::Extend),
    (0x111C9, 0x111CC, ConjunctClass::Extend),
    (0x111CF, 0x111CF, ConjunctClass::Extend),
    (0x1122F, 0x11231, ConjunctClass::Extend),
    (0x11234, 0x11237, ConjunctClass::Extend),
    (0x1123E, 0x1123E, ConjunctClass::Extend),
    (0x11241, 0x11241, ConjunctClass::Extend),
    (0x112DF, 0x112DF, ConjunctClass::Extend),
    (0x112E3, 0x112EA, ConjunctClass::Extend),
    (0x11300, 0x11301, ConjunctClass::Extend),
    (0x1133B, 0x1133C, ConjunctClass::Extend),
    (0x1133E, 0x1133E, ConjunctClass::Extend),
    (0x11340, 0x11340, ConjunctClass::Extend),
    (0x1134D, 0x1134D, ConjunctClass::Extend),
    (0x11357, 0x11357, ConjunctClass::Extend),
    (0x11366, 0x1136C, ConjunctClass::Extend),
    (0x11370, 0x11374, ConjunctClass::Extend),
    (0x113B8, 0x113B8, ConjunctClass::Extend),
    (0x113BB, 0x113C0, ConjunctClass::Extend),
    (0x113C2, 0x113C2, ConjunctClass::Extend),
    (0x113C5, 0x113C5, ConjunctClass::Extend),
    (0x113C7, 0x113C9, ConjunctClass::Extend),
    (0x113CE, 0x113D0, ConjunctClass::Extend),
    (0x113D2, 0x113D2, ConjunctClass::Extend),
    (0x113E1, 0x113E2, ConjunctClass::Extend),
    (0x11438, 0x1143F, ConjunctClass::Extend),
    (0x11442, 0x11444, ConjunctClass::Extend),
    (0x11446, 0x11446, ConjunctClass::Extend),
    (0x1145E, 0x1145E, ConjunctClass::Extend),
    (0x114B0, 0x114B0, ConjunctClass::Extend),
    (0x114B3, 0x114B8, ConjunctClass::Extend),
    (0x114BA, 0x114BA, ConjunctClass::Extend),
    (0x114BD, 0x114BD, ConjunctClass::Extend),
    (0x114BF, 0x114C0, ConjunctClass::Extend),
    (0x114C2, 0x114C3, ConjunctClass::Extend),
    (0x115AF, 0x115AF, ConjunctClass::Extend),
    (0x115B2, 0x115B5, ConjunctClass::Extend),
    (0x115BC, 0x115BD, ConjunctClass::Extend),
    (0x115BF, 0x115C0, ConjunctClass::Extend),
    (0x115DC, 0x115DD, ConjunctClass::Extend),
    (0x11633, 0x1163A, ConjunctClass::Extend),
    (0x1163D, 0x1163D, ConjunctClass::Extend),
    (0x1163F, 0x11640, ConjunctClass::Extend),
    (0x116AB, 0x116AB, ConjunctClass::Extend),
    (0x116AD, 0x116AD, ConjunctClass::Extend),
    (0x116B0, 0x116B7, ConjunctClass::Extend),
    (0x1171D, 0x1171D, ConjunctClass::Extend),
    (0x1171F, 0x1171F, ConjunctClass::Extend),
    (0x11722, 0x11725, ConjunctClass::Extend),
    (0x11727, 0x1172B, ConjunctClass::Extend),
    (0x1182F, 0x11837, ConjunctClass::Extend),
    (0x11839, 0x1183A, ConjunctClass::Extend),
    (0x11930, 0x11930, ConjunctClass::Extend),
    (0x1193B, 0x1193E, ConjunctClass::Extend),
    (0x11943, 0x11943, ConjunctClass::Extend),
    (0x119D4, 0x119D7, ConjunctClass::Extend),
    (0x119DA, 0x119DB, ConjunctClass::Extend),
    (0x119E0, 0x119E0, ConjunctClass::Extend),
    (0x11A01, 0x11A0A, ConjunctClass::Extend),
    (0x11A33, 0x11A38, ConjunctClass::Extend),
    (0x11A3B, 0x11A3E, ConjunctClass::Extend),
    (0x11A47, 0x11A47, ConjunctClass::Extend),
    (0x11A51, 0x11A56, ConjunctClass::Extend),
    (0x11A59, 0x11A5B, ConjunctClass::Extend),
    (0x11A8A, 0x11A96, ConjunctClass::Extend),
    (0x11A98, 0x11A99, ConjunctClass::Extend),
    (0x11C30, 0x11C36, ConjunctClass::Extend),
    (0x11C38, 0x11C3D, ConjunctClass::Extend),
    (0x11C3F, 0x11C3F, ConjunctClass::Extend),
    (0x11C92, 0x11CA7, ConjunctClass::Extend),
    (0x11CAA, 0x11CB0, ConjunctClass::Extend),
    (0x11CB2, 0x11CB3, ConjunctClass::Extend),
    (0x11CB5, 0x11CB6, ConjunctClass::Extend),
    (0x11D31, 0x11D36, ConjunctClass::Extend),
    (0x11D3A, 0x11D3A, ConjunctClass::Extend),
    (0x11D3C, 0x11D3D, ConjunctClass::Extend),
    (0x11D3F, 0x11D45, ConjunctClass::Extend),
    (0x11D47, 0x11D47, ConjunctClass::Extend),
    (0x11D90, 0x11D91, ConjunctClass::Extend),
    (0x11D95, 0x11D95, ConjunctClass::Extend),
    (0x11D97, 0x11D97, ConjunctClass::Extend),
    (0x11EF3, 0x11EF4, ConjunctClass::Extend),
    (0x11F00, 0x11F01, ConjunctClass::Extend),
    (0x11F36, 0x11F3A, ConjunctClass::Extend),
    (0x11F40, 0x11F42, ConjunctClass::Extend),
    (0x11F5A, 0x11F5A, ConjunctClass::Extend),
    (0x13440, 0x13440, ConjunctClass::Extend),
    (0x13447, 0x13455, ConjunctClass::Extend),
    (0x1611E, 0x16129, ConjunctClass::Extend),
    (0x1612D, 0x1612F, ConjunctClass::Extend),
    (0x16AF0, 0x16AF4, ConjunctClass::Extend),
    (0x16B30, 0x16B36, ConjunctClass::Extend),
    (0x16F4F, 0x16F4F, ConjunctClass::Extend),
    (0x16F8F, 0x16F92, ConjunctClass::Extend),
    (0x16FE4, 0x16FE4, ConjunctClass::Extend),
    (0x16FF0, 0x16FF1, ConjunctClass::Extend),
    (0x1BC9D, 0x1BC9E, ConjunctClass::Extend),
    (0x1CF00, 0x1CF2D, ConjunctClass::Extend),
    (0x1CF30, 0x1CF46, ConjunctClass::Extend),
    (0x1D165, 0x1D169, ConjunctClass::Extend),
    (0x1D16D, 0x1D172, ConjunctClass::Extend),
    (0x1D17B, 0x1D182, ConjunctClass::Extend),
    (0x1D185, 0x1D18B, ConjunctClass::Extend),
    (0x1D1AA, 0x1D1AD, ConjunctClass::Extend),
    (0x1D242, 0x1D244, ConjunctClass::Extend),
    (0x1DA00, 0x1DA36, ConjunctClass::Extend),
    (0x1DA3B, 0x1DA6C, ConjunctClass::Extend),
    (0x1DA75, 0x1DA75, ConjunctClass::Extend),
    (0x1DA84, 0x1DA84, ConjunctClass::Extend),
    (0x1DA9B, 0x1DA9F, ConjunctClass::Extend),
    (0x1DAA1, 0x1DAAF, ConjunctClass::Extend),
    (0x1E000, 0x1E006, ConjunctClass::Extend),
    (0x1E008, 0x1E018, ConjunctClass::Extend),
    (0x1E01B, 0x1E021, ConjunctClass::Extend),
    (0x1E023, 0x1E024, ConjunctClass::Extend),
    (0x1E026, 0x1E02A, ConjunctClass::Extend),
    (0x1E08F, 0x1E08F, ConjunctClass::Extend),
    (0x1E130, 0x1E136, ConjunctClass::Extend),
    (0x1E2AE, 0x1E2AE, ConjunctClass::Extend),
    (0x1E2EC, 0x1E2EF, ConjunctClass::Extend),
    (0x1E4EC, 0x1E4EF, ConjunctClass::Extend),
    (0x1E5EE, 0x1E5EF, ConjunctClass::Extend),
    (0x1E8D0, 0x1E8D6, ConjunctClass::Extend),
    (0x1E944, 0x1E94A, ConjunctClass::Extend),
    (0x1F3FB, 0x1F3FF, ConjunctClass::Extend),
    (0xE0020, 0xE007F, ConjunctClass::Extend),
    (0xE0100, 0xE01EF, ConjunctClass::Extend),
];

const PICTOGRAPHIC_RANGES: &[(u32, u32)] = &[
    (0xA9, 0xA9),
    (0xAE, 0xAE),
    (0x203C, 0x203C),
    (0x2049, 0x2049),
    (0x2122, 0x2122),
    (0x2139, 0x2139),
    (0x2194, 0x2199),
    (0x21A9, 0x21AA),
    (0x231A, 0x231B),
    (0x2328, 0x2328),
    (0x2388, 0x2388),
    (0x23CF, 0x23CF),
    (0x23E9, 0x23F3),
    (0x23F8, 0x23FA),
    (0x24C2, 0x24C2),
    (0x25AA, 0x25AB),
    (0x25B6, 0x25B6),
    (0x25C0, 0x25C0),
    (0x25FB, 0x25FE),
    (0x2600, 0x2605),
    (0x2607, 0x2612),
    (0x2614, 0x2685),
    (0x2690, 0x2705),
    (0x2708, 0x2712),
    (0x2714, 0x2714),
    (0x2716, 0x2716),
    (0x271D, 0x271D),
    (0x2721, 0x2721),
    (0x2728, 0x2728),
    (0x2733, 0x2734),
    (0x2744, 0x2744),
    (0x2747, 0x2747),
    (0x274C, 0x274C),
    (0x274E, 0x274E),
    (0x2753, 0x2755),
    (0x2757, 0x2757),
    (0x2763, 0x2767),
    (0x2795, 0x2797),
    (0x27A1, 0x27A1),
    (0x27B0, 0x27B0),
    (0x27BF, 0x27BF),
    (0x2934, 0x2935),
    (0x2B05, 0x2B07),
    (0x2B1B, 0x2B1C),
    (0x2B50, 0x2B50),
    (0x2B55, 0x2B55),
    (0x3030, 0x3030),
    (0x303D, 0x303D),
    (0x3297, 0x3297),
    (0x3299, 0x3299),
    (0x1F000, 0x1F0FF),
    (0x1F10D, 0x1F10F),
    (0x1F12F, 0x1F12F),
    (0x1F16C, 0x1F171),
    (0x1F17E, 0x1F17F),
    (0x1F18E, 0x1F18E),
    (0x1F191, 0x1F19A),
    (0x1F1AD, 0x1F1E5),
    (0x1F201, 0x1F20F),
    (0x1F21A, 0x1F21A),
    (0x1F22F, 0x1F22F),
    (0x1F232, 0x1F23A),
    (0x1F23C, 0x1F23F),
    (0x1F249, 0x1F3FA),
    (0x1F400, 0x1F53D),
    (0x1F546, 0x1F64F),
    (0x1F680, 0x1F6FF),
    (0x1F774, 0x1F77F),
    (0x1F7D5, 0x1F7FF),
    (0x1F80C, 0x1F80F),
    (0x1F848, 0x1F84F),
    (0x1F85A, 0x1F85F),
    (0x1F888, 0x1F88F),
    (0x1F8AE, 0x1F8FF),
    (0x1F90C, 0x1F93A),
    (0x1F93C, 0x1F945),
    (0x1F947, 0x1FAFF),
    (0x1FC00, 0x1FFFD),
];

const SCRIPT_COMMON: u16 = 0;
const SCRIPT_INHERITED: u16 = 1;
const SCRIPT_UNKNOWN: u16 = 2;
const SCRIPT_SINHALA: u16 = 137;
const INDIC_SCRIPTS: &[u16] = &[33, 13, 49, 47, 120, 151, 154, 63, 84, 137];

const PAIRED_CHARACTERS: &[u32] = &[
    0x0028, 0x0029, 0x003c, 0x003e, 0x005b, 0x005d, 0x007b, 0x007d, 0x00ab, 0x00bb, 0x0f3a, 0x0f3b,
    0x0f3c, 0x0f3d, 0x169b, 0x169c, 0x2018, 0x2019, 0x201c, 0x201d, 0x2039, 0x203a, 0x2045, 0x2046,
    0x207d, 0x207e, 0x208d, 0x208e, 0x27e6, 0x27e7, 0x27e8, 0x27e9, 0x27ea, 0x27eb, 0x27ec, 0x27ed,
    0x27ee, 0x27ef, 0x2983, 0x2984, 0x2985, 0x2986, 0x2987, 0x2988, 0x2989, 0x298a, 0x298b, 0x298c,
    0x298d, 0x298e, 0x298f, 0x2990, 0x2991, 0x2992, 0x2993, 0x2994, 0x2995, 0x2996, 0x2997, 0x2998,
    0x29fc, 0x29fd, 0x2e02, 0x2e03, 0x2e04, 0x2e05, 0x2e09, 0x2e0a, 0x2e0c, 0x2e0d, 0x2e1c, 0x2e1d,
    0x2e20, 0x2e21, 0x2e22, 0x2e23, 0x2e24, 0x2e25, 0x2e26, 0x2e27, 0x2e28, 0x2e29, 0x3008, 0x3009,
    0x300a, 0x300b, 0x300c, 0x300d, 0x300e, 0x300f, 0x3010, 0x3011, 0x3014, 0x3015, 0x3016, 0x3017,
    0x3018, 0x3019, 0x301a, 0x301b, 0xfe59, 0xfe5a, 0xfe5b, 0xfe5c, 0xfe5d, 0xfe5e, 0xff08, 0xff09,
    0xff3b, 0xff3d, 0xff5b, 0xff5d, 0xff5f, 0xff60, 0xff62, 0xff63,
];

// UnicodeData16 Nd/No supplement; letter and Nl categories reuse CATEGORY_RANGES.
const ALPHANUMERIC_NUMBER_RANGES: &[(u32, u32)] = &[
    (0x30, 0x39),
    (0xB2, 0xB3),
    (0xB9, 0xB9),
    (0xBC, 0xBE),
    (0x660, 0x669),
    (0x6F0, 0x6F9),
    (0x7C0, 0x7C9),
    (0x966, 0x96F),
    (0x9E6, 0x9EF),
    (0x9F4, 0x9F9),
    (0xA66, 0xA6F),
    (0xAE6, 0xAEF),
    (0xB66, 0xB6F),
    (0xB72, 0xB77),
    (0xBE6, 0xBF2),
    (0xC66, 0xC6F),
    (0xC78, 0xC7E),
    (0xCE6, 0xCEF),
    (0xD58, 0xD5E),
    (0xD66, 0xD78),
    (0xDE6, 0xDEF),
    (0xE50, 0xE59),
    (0xED0, 0xED9),
    (0xF20, 0xF33),
    (0x1040, 0x1049),
    (0x1090, 0x1099),
    (0x1369, 0x137C),
    (0x17E0, 0x17E9),
    (0x17F0, 0x17F9),
    (0x1810, 0x1819),
    (0x1946, 0x194F),
    (0x19D0, 0x19DA),
    (0x1A80, 0x1A89),
    (0x1A90, 0x1A99),
    (0x1B50, 0x1B59),
    (0x1BB0, 0x1BB9),
    (0x1C40, 0x1C49),
    (0x1C50, 0x1C59),
    (0x2070, 0x2070),
    (0x2074, 0x2079),
    (0x2080, 0x2089),
    (0x2150, 0x215F),
    (0x2189, 0x2189),
    (0x2460, 0x249B),
    (0x24EA, 0x24FF),
    (0x2776, 0x2793),
    (0x2CFD, 0x2CFD),
    (0x3192, 0x3195),
    (0x3220, 0x3229),
    (0x3248, 0x324F),
    (0x3251, 0x325F),
    (0x3280, 0x3289),
    (0x32B1, 0x32BF),
    (0xA620, 0xA629),
    (0xA830, 0xA835),
    (0xA8D0, 0xA8D9),
    (0xA900, 0xA909),
    (0xA9D0, 0xA9D9),
    (0xA9F0, 0xA9F9),
    (0xAA50, 0xAA59),
    (0xABF0, 0xABF9),
    (0xFF10, 0xFF19),
    (0x10107, 0x10133),
    (0x10175, 0x10178),
    (0x1018A, 0x1018B),
    (0x102E1, 0x102FB),
    (0x10320, 0x10323),
    (0x104A0, 0x104A9),
    (0x10858, 0x1085F),
    (0x10879, 0x1087F),
    (0x108A7, 0x108AF),
    (0x108FB, 0x108FF),
    (0x10916, 0x1091B),
    (0x109BC, 0x109BD),
    (0x109C0, 0x109CF),
    (0x109D2, 0x109FF),
    (0x10A40, 0x10A48),
    (0x10A7D, 0x10A7E),
    (0x10A9D, 0x10A9F),
    (0x10AEB, 0x10AEF),
    (0x10B58, 0x10B5F),
    (0x10B78, 0x10B7F),
    (0x10BA9, 0x10BAF),
    (0x10CFA, 0x10CFF),
    (0x10D30, 0x10D39),
    (0x10D40, 0x10D49),
    (0x10E60, 0x10E7E),
    (0x10F1D, 0x10F26),
    (0x10F51, 0x10F54),
    (0x10FC5, 0x10FCB),
    (0x11052, 0x1106F),
    (0x110F0, 0x110F9),
    (0x11136, 0x1113F),
    (0x111D0, 0x111D9),
    (0x111E1, 0x111F4),
    (0x112F0, 0x112F9),
    (0x11450, 0x11459),
    (0x114D0, 0x114D9),
    (0x11650, 0x11659),
    (0x116C0, 0x116C9),
    (0x116D0, 0x116E3),
    (0x11730, 0x1173B),
    (0x118E0, 0x118F2),
    (0x11950, 0x11959),
    (0x11BF0, 0x11BF9),
    (0x11C50, 0x11C6C),
    (0x11D50, 0x11D59),
    (0x11DA0, 0x11DA9),
    (0x11F50, 0x11F59),
    (0x11FC0, 0x11FD4),
    (0x16130, 0x16139),
    (0x16A60, 0x16A69),
    (0x16AC0, 0x16AC9),
    (0x16B50, 0x16B59),
    (0x16B5B, 0x16B61),
    (0x16D70, 0x16D79),
    (0x16E80, 0x16E96),
    (0x1CCF0, 0x1CCF9),
    (0x1D2C0, 0x1D2D3),
    (0x1D2E0, 0x1D2F3),
    (0x1D360, 0x1D378),
    (0x1D7CE, 0x1D7FF),
    (0x1E140, 0x1E149),
    (0x1E2F0, 0x1E2F9),
    (0x1E4F0, 0x1E4F9),
    (0x1E5F1, 0x1E5FA),
    (0x1E8C7, 0x1E8CF),
    (0x1E950, 0x1E959),
    (0x1EC71, 0x1ECAB),
    (0x1ECAD, 0x1ECAF),
    (0x1ECB1, 0x1ECB4),
    (0x1ED01, 0x1ED2D),
    (0x1ED2F, 0x1ED3D),
    (0x1F100, 0x1F10C),
    (0x1FBF0, 0x1FBF9),
];

const CATEGORY_RANGES: &[(u32, u32, CursorCategory)] = &[
    (0x0, 0x1F, CursorCategory::Control),
    (0x20, 0x20, CursorCategory::SpaceSeparator),
    (0x21, 0x23, CursorCategory::PunctuationOther),
    (0x24, 0x24, CursorCategory::Other),
    (0x25, 0x27, CursorCategory::PunctuationOther),
    (0x28, 0x28, CursorCategory::PunctuationOpen),
    (0x29, 0x29, CursorCategory::PunctuationClose),
    (0x2A, 0x2A, CursorCategory::PunctuationOther),
    (0x2B, 0x2B, CursorCategory::Other),
    (0x2C, 0x2C, CursorCategory::PunctuationOther),
    (0x2D, 0x2D, CursorCategory::PunctuationDash),
    (0x2E, 0x2F, CursorCategory::PunctuationOther),
    (0x30, 0x39, CursorCategory::Other),
    (0x3A, 0x3B, CursorCategory::PunctuationOther),
    (0x3C, 0x3E, CursorCategory::Other),
    (0x3F, 0x40, CursorCategory::PunctuationOther),
    (0x41, 0x5A, CursorCategory::LetterUpper),
    (0x5B, 0x5B, CursorCategory::PunctuationOpen),
    (0x5C, 0x5C, CursorCategory::PunctuationOther),
    (0x5D, 0x5D, CursorCategory::PunctuationClose),
    (0x5E, 0x5E, CursorCategory::SymbolModifier),
    (0x5F, 0x5F, CursorCategory::PunctuationConnector),
    (0x60, 0x60, CursorCategory::SymbolModifier),
    (0x61, 0x7A, CursorCategory::LetterLower),
    (0x7B, 0x7B, CursorCategory::PunctuationOpen),
    (0x7C, 0x7C, CursorCategory::Other),
    (0x7D, 0x7D, CursorCategory::PunctuationClose),
    (0x7E, 0x7E, CursorCategory::Other),
    (0x7F, 0x9F, CursorCategory::Control),
    (0xA0, 0xA0, CursorCategory::SpaceSeparator),
    (0xA1, 0xA1, CursorCategory::PunctuationOther),
    (0xA2, 0xA5, CursorCategory::Other),
    (0xA6, 0xA6, CursorCategory::SymbolOther),
    (0xA7, 0xA7, CursorCategory::PunctuationOther),
    (0xA8, 0xA8, CursorCategory::SymbolModifier),
    (0xA9, 0xA9, CursorCategory::SymbolOther),
    (0xAA, 0xAA, CursorCategory::LetterOther),
    (0xAB, 0xAB, CursorCategory::PunctuationInitial),
    (0xAC, 0xAC, CursorCategory::Other),
    (0xAD, 0xAD, CursorCategory::Format),
    (0xAE, 0xAE, CursorCategory::SymbolOther),
    (0xAF, 0xAF, CursorCategory::SymbolModifier),
    (0xB0, 0xB0, CursorCategory::SymbolOther),
    (0xB1, 0xB3, CursorCategory::Other),
    (0xB4, 0xB4, CursorCategory::SymbolModifier),
    (0xB5, 0xB5, CursorCategory::LetterLower),
    (0xB6, 0xB7, CursorCategory::PunctuationOther),
    (0xB8, 0xB8, CursorCategory::SymbolModifier),
    (0xB9, 0xB9, CursorCategory::Other),
    (0xBA, 0xBA, CursorCategory::LetterOther),
    (0xBB, 0xBB, CursorCategory::PunctuationFinal),
    (0xBC, 0xBE, CursorCategory::Other),
    (0xBF, 0xBF, CursorCategory::PunctuationOther),
    (0xC0, 0xD6, CursorCategory::LetterUpper),
    (0xD7, 0xD7, CursorCategory::Other),
    (0xD8, 0xDE, CursorCategory::LetterUpper),
    (0xDF, 0xF6, CursorCategory::LetterLower),
    (0xF7, 0xF7, CursorCategory::Other),
    (0xF8, 0xFF, CursorCategory::LetterLower),
    (0x100, 0x100, CursorCategory::LetterUpper),
    (0x101, 0x101, CursorCategory::LetterLower),
    (0x102, 0x102, CursorCategory::LetterUpper),
    (0x103, 0x103, CursorCategory::LetterLower),
    (0x104, 0x104, CursorCategory::LetterUpper),
    (0x105, 0x105, CursorCategory::LetterLower),
    (0x106, 0x106, CursorCategory::LetterUpper),
    (0x107, 0x107, CursorCategory::LetterLower),
    (0x108, 0x108, CursorCategory::LetterUpper),
    (0x109, 0x109, CursorCategory::LetterLower),
    (0x10A, 0x10A, CursorCategory::LetterUpper),
    (0x10B, 0x10B, CursorCategory::LetterLower),
    (0x10C, 0x10C, CursorCategory::LetterUpper),
    (0x10D, 0x10D, CursorCategory::LetterLower),
    (0x10E, 0x10E, CursorCategory::LetterUpper),
    (0x10F, 0x10F, CursorCategory::LetterLower),
    (0x110, 0x110, CursorCategory::LetterUpper),
    (0x111, 0x111, CursorCategory::LetterLower),
    (0x112, 0x112, CursorCategory::LetterUpper),
    (0x113, 0x113, CursorCategory::LetterLower),
    (0x114, 0x114, CursorCategory::LetterUpper),
    (0x115, 0x115, CursorCategory::LetterLower),
    (0x116, 0x116, CursorCategory::LetterUpper),
    (0x117, 0x117, CursorCategory::LetterLower),
    (0x118, 0x118, CursorCategory::LetterUpper),
    (0x119, 0x119, CursorCategory::LetterLower),
    (0x11A, 0x11A, CursorCategory::LetterUpper),
    (0x11B, 0x11B, CursorCategory::LetterLower),
    (0x11C, 0x11C, CursorCategory::LetterUpper),
    (0x11D, 0x11D, CursorCategory::LetterLower),
    (0x11E, 0x11E, CursorCategory::LetterUpper),
    (0x11F, 0x11F, CursorCategory::LetterLower),
    (0x120, 0x120, CursorCategory::LetterUpper),
    (0x121, 0x121, CursorCategory::LetterLower),
    (0x122, 0x122, CursorCategory::LetterUpper),
    (0x123, 0x123, CursorCategory::LetterLower),
    (0x124, 0x124, CursorCategory::LetterUpper),
    (0x125, 0x125, CursorCategory::LetterLower),
    (0x126, 0x126, CursorCategory::LetterUpper),
    (0x127, 0x127, CursorCategory::LetterLower),
    (0x128, 0x128, CursorCategory::LetterUpper),
    (0x129, 0x129, CursorCategory::LetterLower),
    (0x12A, 0x12A, CursorCategory::LetterUpper),
    (0x12B, 0x12B, CursorCategory::LetterLower),
    (0x12C, 0x12C, CursorCategory::LetterUpper),
    (0x12D, 0x12D, CursorCategory::LetterLower),
    (0x12E, 0x12E, CursorCategory::LetterUpper),
    (0x12F, 0x12F, CursorCategory::LetterLower),
    (0x130, 0x130, CursorCategory::LetterUpper),
    (0x131, 0x131, CursorCategory::LetterLower),
    (0x132, 0x132, CursorCategory::LetterUpper),
    (0x133, 0x133, CursorCategory::LetterLower),
    (0x134, 0x134, CursorCategory::LetterUpper),
    (0x135, 0x135, CursorCategory::LetterLower),
    (0x136, 0x136, CursorCategory::LetterUpper),
    (0x137, 0x138, CursorCategory::LetterLower),
    (0x139, 0x139, CursorCategory::LetterUpper),
    (0x13A, 0x13A, CursorCategory::LetterLower),
    (0x13B, 0x13B, CursorCategory::LetterUpper),
    (0x13C, 0x13C, CursorCategory::LetterLower),
    (0x13D, 0x13D, CursorCategory::LetterUpper),
    (0x13E, 0x13E, CursorCategory::LetterLower),
    (0x13F, 0x13F, CursorCategory::LetterUpper),
    (0x140, 0x140, CursorCategory::LetterLower),
    (0x141, 0x141, CursorCategory::LetterUpper),
    (0x142, 0x142, CursorCategory::LetterLower),
    (0x143, 0x143, CursorCategory::LetterUpper),
    (0x144, 0x144, CursorCategory::LetterLower),
    (0x145, 0x145, CursorCategory::LetterUpper),
    (0x146, 0x146, CursorCategory::LetterLower),
    (0x147, 0x147, CursorCategory::LetterUpper),
    (0x148, 0x149, CursorCategory::LetterLower),
    (0x14A, 0x14A, CursorCategory::LetterUpper),
    (0x14B, 0x14B, CursorCategory::LetterLower),
    (0x14C, 0x14C, CursorCategory::LetterUpper),
    (0x14D, 0x14D, CursorCategory::LetterLower),
    (0x14E, 0x14E, CursorCategory::LetterUpper),
    (0x14F, 0x14F, CursorCategory::LetterLower),
    (0x150, 0x150, CursorCategory::LetterUpper),
    (0x151, 0x151, CursorCategory::LetterLower),
    (0x152, 0x152, CursorCategory::LetterUpper),
    (0x153, 0x153, CursorCategory::LetterLower),
    (0x154, 0x154, CursorCategory::LetterUpper),
    (0x155, 0x155, CursorCategory::LetterLower),
    (0x156, 0x156, CursorCategory::LetterUpper),
    (0x157, 0x157, CursorCategory::LetterLower),
    (0x158, 0x158, CursorCategory::LetterUpper),
    (0x159, 0x159, CursorCategory::LetterLower),
    (0x15A, 0x15A, CursorCategory::LetterUpper),
    (0x15B, 0x15B, CursorCategory::LetterLower),
    (0x15C, 0x15C, CursorCategory::LetterUpper),
    (0x15D, 0x15D, CursorCategory::LetterLower),
    (0x15E, 0x15E, CursorCategory::LetterUpper),
    (0x15F, 0x15F, CursorCategory::LetterLower),
    (0x160, 0x160, CursorCategory::LetterUpper),
    (0x161, 0x161, CursorCategory::LetterLower),
    (0x162, 0x162, CursorCategory::LetterUpper),
    (0x163, 0x163, CursorCategory::LetterLower),
    (0x164, 0x164, CursorCategory::LetterUpper),
    (0x165, 0x165, CursorCategory::LetterLower),
    (0x166, 0x166, CursorCategory::LetterUpper),
    (0x167, 0x167, CursorCategory::LetterLower),
    (0x168, 0x168, CursorCategory::LetterUpper),
    (0x169, 0x169, CursorCategory::LetterLower),
    (0x16A, 0x16A, CursorCategory::LetterUpper),
    (0x16B, 0x16B, CursorCategory::LetterLower),
    (0x16C, 0x16C, CursorCategory::LetterUpper),
    (0x16D, 0x16D, CursorCategory::LetterLower),
    (0x16E, 0x16E, CursorCategory::LetterUpper),
    (0x16F, 0x16F, CursorCategory::LetterLower),
    (0x170, 0x170, CursorCategory::LetterUpper),
    (0x171, 0x171, CursorCategory::LetterLower),
    (0x172, 0x172, CursorCategory::LetterUpper),
    (0x173, 0x173, CursorCategory::LetterLower),
    (0x174, 0x174, CursorCategory::LetterUpper),
    (0x175, 0x175, CursorCategory::LetterLower),
    (0x176, 0x176, CursorCategory::LetterUpper),
    (0x177, 0x177, CursorCategory::LetterLower),
    (0x178, 0x179, CursorCategory::LetterUpper),
    (0x17A, 0x17A, CursorCategory::LetterLower),
    (0x17B, 0x17B, CursorCategory::LetterUpper),
    (0x17C, 0x17C, CursorCategory::LetterLower),
    (0x17D, 0x17D, CursorCategory::LetterUpper),
    (0x17E, 0x180, CursorCategory::LetterLower),
    (0x181, 0x182, CursorCategory::LetterUpper),
    (0x183, 0x183, CursorCategory::LetterLower),
    (0x184, 0x184, CursorCategory::LetterUpper),
    (0x185, 0x185, CursorCategory::LetterLower),
    (0x186, 0x187, CursorCategory::LetterUpper),
    (0x188, 0x188, CursorCategory::LetterLower),
    (0x189, 0x18B, CursorCategory::LetterUpper),
    (0x18C, 0x18D, CursorCategory::LetterLower),
    (0x18E, 0x191, CursorCategory::LetterUpper),
    (0x192, 0x192, CursorCategory::LetterLower),
    (0x193, 0x194, CursorCategory::LetterUpper),
    (0x195, 0x195, CursorCategory::LetterLower),
    (0x196, 0x198, CursorCategory::LetterUpper),
    (0x199, 0x19B, CursorCategory::LetterLower),
    (0x19C, 0x19D, CursorCategory::LetterUpper),
    (0x19E, 0x19E, CursorCategory::LetterLower),
    (0x19F, 0x1A0, CursorCategory::LetterUpper),
    (0x1A1, 0x1A1, CursorCategory::LetterLower),
    (0x1A2, 0x1A2, CursorCategory::LetterUpper),
    (0x1A3, 0x1A3, CursorCategory::LetterLower),
    (0x1A4, 0x1A4, CursorCategory::LetterUpper),
    (0x1A5, 0x1A5, CursorCategory::LetterLower),
    (0x1A6, 0x1A7, CursorCategory::LetterUpper),
    (0x1A8, 0x1A8, CursorCategory::LetterLower),
    (0x1A9, 0x1A9, CursorCategory::LetterUpper),
    (0x1AA, 0x1AB, CursorCategory::LetterLower),
    (0x1AC, 0x1AC, CursorCategory::LetterUpper),
    (0x1AD, 0x1AD, CursorCategory::LetterLower),
    (0x1AE, 0x1AF, CursorCategory::LetterUpper),
    (0x1B0, 0x1B0, CursorCategory::LetterLower),
    (0x1B1, 0x1B3, CursorCategory::LetterUpper),
    (0x1B4, 0x1B4, CursorCategory::LetterLower),
    (0x1B5, 0x1B5, CursorCategory::LetterUpper),
    (0x1B6, 0x1B6, CursorCategory::LetterLower),
    (0x1B7, 0x1B8, CursorCategory::LetterUpper),
    (0x1B9, 0x1BA, CursorCategory::LetterLower),
    (0x1BB, 0x1BB, CursorCategory::LetterOther),
    (0x1BC, 0x1BC, CursorCategory::LetterUpper),
    (0x1BD, 0x1BF, CursorCategory::LetterLower),
    (0x1C0, 0x1C3, CursorCategory::LetterOther),
    (0x1C4, 0x1C4, CursorCategory::LetterUpper),
    (0x1C5, 0x1C5, CursorCategory::LetterTitle),
    (0x1C6, 0x1C6, CursorCategory::LetterLower),
    (0x1C7, 0x1C7, CursorCategory::LetterUpper),
    (0x1C8, 0x1C8, CursorCategory::LetterTitle),
    (0x1C9, 0x1C9, CursorCategory::LetterLower),
    (0x1CA, 0x1CA, CursorCategory::LetterUpper),
    (0x1CB, 0x1CB, CursorCategory::LetterTitle),
    (0x1CC, 0x1CC, CursorCategory::LetterLower),
    (0x1CD, 0x1CD, CursorCategory::LetterUpper),
    (0x1CE, 0x1CE, CursorCategory::LetterLower),
    (0x1CF, 0x1CF, CursorCategory::LetterUpper),
    (0x1D0, 0x1D0, CursorCategory::LetterLower),
    (0x1D1, 0x1D1, CursorCategory::LetterUpper),
    (0x1D2, 0x1D2, CursorCategory::LetterLower),
    (0x1D3, 0x1D3, CursorCategory::LetterUpper),
    (0x1D4, 0x1D4, CursorCategory::LetterLower),
    (0x1D5, 0x1D5, CursorCategory::LetterUpper),
    (0x1D6, 0x1D6, CursorCategory::LetterLower),
    (0x1D7, 0x1D7, CursorCategory::LetterUpper),
    (0x1D8, 0x1D8, CursorCategory::LetterLower),
    (0x1D9, 0x1D9, CursorCategory::LetterUpper),
    (0x1DA, 0x1DA, CursorCategory::LetterLower),
    (0x1DB, 0x1DB, CursorCategory::LetterUpper),
    (0x1DC, 0x1DD, CursorCategory::LetterLower),
    (0x1DE, 0x1DE, CursorCategory::LetterUpper),
    (0x1DF, 0x1DF, CursorCategory::LetterLower),
    (0x1E0, 0x1E0, CursorCategory::LetterUpper),
    (0x1E1, 0x1E1, CursorCategory::LetterLower),
    (0x1E2, 0x1E2, CursorCategory::LetterUpper),
    (0x1E3, 0x1E3, CursorCategory::LetterLower),
    (0x1E4, 0x1E4, CursorCategory::LetterUpper),
    (0x1E5, 0x1E5, CursorCategory::LetterLower),
    (0x1E6, 0x1E6, CursorCategory::LetterUpper),
    (0x1E7, 0x1E7, CursorCategory::LetterLower),
    (0x1E8, 0x1E8, CursorCategory::LetterUpper),
    (0x1E9, 0x1E9, CursorCategory::LetterLower),
    (0x1EA, 0x1EA, CursorCategory::LetterUpper),
    (0x1EB, 0x1EB, CursorCategory::LetterLower),
    (0x1EC, 0x1EC, CursorCategory::LetterUpper),
    (0x1ED, 0x1ED, CursorCategory::LetterLower),
    (0x1EE, 0x1EE, CursorCategory::LetterUpper),
    (0x1EF, 0x1F0, CursorCategory::LetterLower),
    (0x1F1, 0x1F1, CursorCategory::LetterUpper),
    (0x1F2, 0x1F2, CursorCategory::LetterTitle),
    (0x1F3, 0x1F3, CursorCategory::LetterLower),
    (0x1F4, 0x1F4, CursorCategory::LetterUpper),
    (0x1F5, 0x1F5, CursorCategory::LetterLower),
    (0x1F6, 0x1F8, CursorCategory::LetterUpper),
    (0x1F9, 0x1F9, CursorCategory::LetterLower),
    (0x1FA, 0x1FA, CursorCategory::LetterUpper),
    (0x1FB, 0x1FB, CursorCategory::LetterLower),
    (0x1FC, 0x1FC, CursorCategory::LetterUpper),
    (0x1FD, 0x1FD, CursorCategory::LetterLower),
    (0x1FE, 0x1FE, CursorCategory::LetterUpper),
    (0x1FF, 0x1FF, CursorCategory::LetterLower),
    (0x200, 0x200, CursorCategory::LetterUpper),
    (0x201, 0x201, CursorCategory::LetterLower),
    (0x202, 0x202, CursorCategory::LetterUpper),
    (0x203, 0x203, CursorCategory::LetterLower),
    (0x204, 0x204, CursorCategory::LetterUpper),
    (0x205, 0x205, CursorCategory::LetterLower),
    (0x206, 0x206, CursorCategory::LetterUpper),
    (0x207, 0x207, CursorCategory::LetterLower),
    (0x208, 0x208, CursorCategory::LetterUpper),
    (0x209, 0x209, CursorCategory::LetterLower),
    (0x20A, 0x20A, CursorCategory::LetterUpper),
    (0x20B, 0x20B, CursorCategory::LetterLower),
    (0x20C, 0x20C, CursorCategory::LetterUpper),
    (0x20D, 0x20D, CursorCategory::LetterLower),
    (0x20E, 0x20E, CursorCategory::LetterUpper),
    (0x20F, 0x20F, CursorCategory::LetterLower),
    (0x210, 0x210, CursorCategory::LetterUpper),
    (0x211, 0x211, CursorCategory::LetterLower),
    (0x212, 0x212, CursorCategory::LetterUpper),
    (0x213, 0x213, CursorCategory::LetterLower),
    (0x214, 0x214, CursorCategory::LetterUpper),
    (0x215, 0x215, CursorCategory::LetterLower),
    (0x216, 0x216, CursorCategory::LetterUpper),
    (0x217, 0x217, CursorCategory::LetterLower),
    (0x218, 0x218, CursorCategory::LetterUpper),
    (0x219, 0x219, CursorCategory::LetterLower),
    (0x21A, 0x21A, CursorCategory::LetterUpper),
    (0x21B, 0x21B, CursorCategory::LetterLower),
    (0x21C, 0x21C, CursorCategory::LetterUpper),
    (0x21D, 0x21D, CursorCategory::LetterLower),
    (0x21E, 0x21E, CursorCategory::LetterUpper),
    (0x21F, 0x21F, CursorCategory::LetterLower),
    (0x220, 0x220, CursorCategory::LetterUpper),
    (0x221, 0x221, CursorCategory::LetterLower),
    (0x222, 0x222, CursorCategory::LetterUpper),
    (0x223, 0x223, CursorCategory::LetterLower),
    (0x224, 0x224, CursorCategory::LetterUpper),
    (0x225, 0x225, CursorCategory::LetterLower),
    (0x226, 0x226, CursorCategory::LetterUpper),
    (0x227, 0x227, CursorCategory::LetterLower),
    (0x228, 0x228, CursorCategory::LetterUpper),
    (0x229, 0x229, CursorCategory::LetterLower),
    (0x22A, 0x22A, CursorCategory::LetterUpper),
    (0x22B, 0x22B, CursorCategory::LetterLower),
    (0x22C, 0x22C, CursorCategory::LetterUpper),
    (0x22D, 0x22D, CursorCategory::LetterLower),
    (0x22E, 0x22E, CursorCategory::LetterUpper),
    (0x22F, 0x22F, CursorCategory::LetterLower),
    (0x230, 0x230, CursorCategory::LetterUpper),
    (0x231, 0x231, CursorCategory::LetterLower),
    (0x232, 0x232, CursorCategory::LetterUpper),
    (0x233, 0x239, CursorCategory::LetterLower),
    (0x23A, 0x23B, CursorCategory::LetterUpper),
    (0x23C, 0x23C, CursorCategory::LetterLower),
    (0x23D, 0x23E, CursorCategory::LetterUpper),
    (0x23F, 0x240, CursorCategory::LetterLower),
    (0x241, 0x241, CursorCategory::LetterUpper),
    (0x242, 0x242, CursorCategory::LetterLower),
    (0x243, 0x246, CursorCategory::LetterUpper),
    (0x247, 0x247, CursorCategory::LetterLower),
    (0x248, 0x248, CursorCategory::LetterUpper),
    (0x249, 0x249, CursorCategory::LetterLower),
    (0x24A, 0x24A, CursorCategory::LetterUpper),
    (0x24B, 0x24B, CursorCategory::LetterLower),
    (0x24C, 0x24C, CursorCategory::LetterUpper),
    (0x24D, 0x24D, CursorCategory::LetterLower),
    (0x24E, 0x24E, CursorCategory::LetterUpper),
    (0x24F, 0x293, CursorCategory::LetterLower),
    (0x294, 0x294, CursorCategory::LetterOther),
    (0x295, 0x2AF, CursorCategory::LetterLower),
    (0x2B0, 0x2C1, CursorCategory::LetterModifier),
    (0x2C2, 0x2C5, CursorCategory::SymbolModifier),
    (0x2C6, 0x2D1, CursorCategory::LetterModifier),
    (0x2D2, 0x2DF, CursorCategory::SymbolModifier),
    (0x2E0, 0x2E4, CursorCategory::LetterModifier),
    (0x2E5, 0x2EB, CursorCategory::SymbolModifier),
    (0x2EC, 0x2EC, CursorCategory::LetterModifier),
    (0x2ED, 0x2ED, CursorCategory::SymbolModifier),
    (0x2EE, 0x2EE, CursorCategory::LetterModifier),
    (0x2EF, 0x2FF, CursorCategory::SymbolModifier),
    (0x300, 0x36F, CursorCategory::MarkNonspacing),
    (0x370, 0x370, CursorCategory::LetterUpper),
    (0x371, 0x371, CursorCategory::LetterLower),
    (0x372, 0x372, CursorCategory::LetterUpper),
    (0x373, 0x373, CursorCategory::LetterLower),
    (0x374, 0x374, CursorCategory::LetterModifier),
    (0x375, 0x375, CursorCategory::SymbolModifier),
    (0x376, 0x376, CursorCategory::LetterUpper),
    (0x377, 0x377, CursorCategory::LetterLower),
    (0x37A, 0x37A, CursorCategory::LetterModifier),
    (0x37B, 0x37D, CursorCategory::LetterLower),
    (0x37E, 0x37E, CursorCategory::PunctuationOther),
    (0x37F, 0x37F, CursorCategory::LetterUpper),
    (0x384, 0x385, CursorCategory::SymbolModifier),
    (0x386, 0x386, CursorCategory::LetterUpper),
    (0x387, 0x387, CursorCategory::PunctuationOther),
    (0x388, 0x38A, CursorCategory::LetterUpper),
    (0x38C, 0x38C, CursorCategory::LetterUpper),
    (0x38E, 0x38F, CursorCategory::LetterUpper),
    (0x390, 0x390, CursorCategory::LetterLower),
    (0x391, 0x3A1, CursorCategory::LetterUpper),
    (0x3A3, 0x3AB, CursorCategory::LetterUpper),
    (0x3AC, 0x3CE, CursorCategory::LetterLower),
    (0x3CF, 0x3CF, CursorCategory::LetterUpper),
    (0x3D0, 0x3D1, CursorCategory::LetterLower),
    (0x3D2, 0x3D4, CursorCategory::LetterUpper),
    (0x3D5, 0x3D7, CursorCategory::LetterLower),
    (0x3D8, 0x3D8, CursorCategory::LetterUpper),
    (0x3D9, 0x3D9, CursorCategory::LetterLower),
    (0x3DA, 0x3DA, CursorCategory::LetterUpper),
    (0x3DB, 0x3DB, CursorCategory::LetterLower),
    (0x3DC, 0x3DC, CursorCategory::LetterUpper),
    (0x3DD, 0x3DD, CursorCategory::LetterLower),
    (0x3DE, 0x3DE, CursorCategory::LetterUpper),
    (0x3DF, 0x3DF, CursorCategory::LetterLower),
    (0x3E0, 0x3E0, CursorCategory::LetterUpper),
    (0x3E1, 0x3E1, CursorCategory::LetterLower),
    (0x3E2, 0x3E2, CursorCategory::LetterUpper),
    (0x3E3, 0x3E3, CursorCategory::LetterLower),
    (0x3E4, 0x3E4, CursorCategory::LetterUpper),
    (0x3E5, 0x3E5, CursorCategory::LetterLower),
    (0x3E6, 0x3E6, CursorCategory::LetterUpper),
    (0x3E7, 0x3E7, CursorCategory::LetterLower),
    (0x3E8, 0x3E8, CursorCategory::LetterUpper),
    (0x3E9, 0x3E9, CursorCategory::LetterLower),
    (0x3EA, 0x3EA, CursorCategory::LetterUpper),
    (0x3EB, 0x3EB, CursorCategory::LetterLower),
    (0x3EC, 0x3EC, CursorCategory::LetterUpper),
    (0x3ED, 0x3ED, CursorCategory::LetterLower),
    (0x3EE, 0x3EE, CursorCategory::LetterUpper),
    (0x3EF, 0x3F3, CursorCategory::LetterLower),
    (0x3F4, 0x3F4, CursorCategory::LetterUpper),
    (0x3F5, 0x3F5, CursorCategory::LetterLower),
    (0x3F6, 0x3F6, CursorCategory::Other),
    (0x3F7, 0x3F7, CursorCategory::LetterUpper),
    (0x3F8, 0x3F8, CursorCategory::LetterLower),
    (0x3F9, 0x3FA, CursorCategory::LetterUpper),
    (0x3FB, 0x3FC, CursorCategory::LetterLower),
    (0x3FD, 0x42F, CursorCategory::LetterUpper),
    (0x430, 0x45F, CursorCategory::LetterLower),
    (0x460, 0x460, CursorCategory::LetterUpper),
    (0x461, 0x461, CursorCategory::LetterLower),
    (0x462, 0x462, CursorCategory::LetterUpper),
    (0x463, 0x463, CursorCategory::LetterLower),
    (0x464, 0x464, CursorCategory::LetterUpper),
    (0x465, 0x465, CursorCategory::LetterLower),
    (0x466, 0x466, CursorCategory::LetterUpper),
    (0x467, 0x467, CursorCategory::LetterLower),
    (0x468, 0x468, CursorCategory::LetterUpper),
    (0x469, 0x469, CursorCategory::LetterLower),
    (0x46A, 0x46A, CursorCategory::LetterUpper),
    (0x46B, 0x46B, CursorCategory::LetterLower),
    (0x46C, 0x46C, CursorCategory::LetterUpper),
    (0x46D, 0x46D, CursorCategory::LetterLower),
    (0x46E, 0x46E, CursorCategory::LetterUpper),
    (0x46F, 0x46F, CursorCategory::LetterLower),
    (0x470, 0x470, CursorCategory::LetterUpper),
    (0x471, 0x471, CursorCategory::LetterLower),
    (0x472, 0x472, CursorCategory::LetterUpper),
    (0x473, 0x473, CursorCategory::LetterLower),
    (0x474, 0x474, CursorCategory::LetterUpper),
    (0x475, 0x475, CursorCategory::LetterLower),
    (0x476, 0x476, CursorCategory::LetterUpper),
    (0x477, 0x477, CursorCategory::LetterLower),
    (0x478, 0x478, CursorCategory::LetterUpper),
    (0x479, 0x479, CursorCategory::LetterLower),
    (0x47A, 0x47A, CursorCategory::LetterUpper),
    (0x47B, 0x47B, CursorCategory::LetterLower),
    (0x47C, 0x47C, CursorCategory::LetterUpper),
    (0x47D, 0x47D, CursorCategory::LetterLower),
    (0x47E, 0x47E, CursorCategory::LetterUpper),
    (0x47F, 0x47F, CursorCategory::LetterLower),
    (0x480, 0x480, CursorCategory::LetterUpper),
    (0x481, 0x481, CursorCategory::LetterLower),
    (0x482, 0x482, CursorCategory::SymbolOther),
    (0x483, 0x487, CursorCategory::MarkNonspacing),
    (0x488, 0x489, CursorCategory::MarkEnclosing),
    (0x48A, 0x48A, CursorCategory::LetterUpper),
    (0x48B, 0x48B, CursorCategory::LetterLower),
    (0x48C, 0x48C, CursorCategory::LetterUpper),
    (0x48D, 0x48D, CursorCategory::LetterLower),
    (0x48E, 0x48E, CursorCategory::LetterUpper),
    (0x48F, 0x48F, CursorCategory::LetterLower),
    (0x490, 0x490, CursorCategory::LetterUpper),
    (0x491, 0x491, CursorCategory::LetterLower),
    (0x492, 0x492, CursorCategory::LetterUpper),
    (0x493, 0x493, CursorCategory::LetterLower),
    (0x494, 0x494, CursorCategory::LetterUpper),
    (0x495, 0x495, CursorCategory::LetterLower),
    (0x496, 0x496, CursorCategory::LetterUpper),
    (0x497, 0x497, CursorCategory::LetterLower),
    (0x498, 0x498, CursorCategory::LetterUpper),
    (0x499, 0x499, CursorCategory::LetterLower),
    (0x49A, 0x49A, CursorCategory::LetterUpper),
    (0x49B, 0x49B, CursorCategory::LetterLower),
    (0x49C, 0x49C, CursorCategory::LetterUpper),
    (0x49D, 0x49D, CursorCategory::LetterLower),
    (0x49E, 0x49E, CursorCategory::LetterUpper),
    (0x49F, 0x49F, CursorCategory::LetterLower),
    (0x4A0, 0x4A0, CursorCategory::LetterUpper),
    (0x4A1, 0x4A1, CursorCategory::LetterLower),
    (0x4A2, 0x4A2, CursorCategory::LetterUpper),
    (0x4A3, 0x4A3, CursorCategory::LetterLower),
    (0x4A4, 0x4A4, CursorCategory::LetterUpper),
    (0x4A5, 0x4A5, CursorCategory::LetterLower),
    (0x4A6, 0x4A6, CursorCategory::LetterUpper),
    (0x4A7, 0x4A7, CursorCategory::LetterLower),
    (0x4A8, 0x4A8, CursorCategory::LetterUpper),
    (0x4A9, 0x4A9, CursorCategory::LetterLower),
    (0x4AA, 0x4AA, CursorCategory::LetterUpper),
    (0x4AB, 0x4AB, CursorCategory::LetterLower),
    (0x4AC, 0x4AC, CursorCategory::LetterUpper),
    (0x4AD, 0x4AD, CursorCategory::LetterLower),
    (0x4AE, 0x4AE, CursorCategory::LetterUpper),
    (0x4AF, 0x4AF, CursorCategory::LetterLower),
    (0x4B0, 0x4B0, CursorCategory::LetterUpper),
    (0x4B1, 0x4B1, CursorCategory::LetterLower),
    (0x4B2, 0x4B2, CursorCategory::LetterUpper),
    (0x4B3, 0x4B3, CursorCategory::LetterLower),
    (0x4B4, 0x4B4, CursorCategory::LetterUpper),
    (0x4B5, 0x4B5, CursorCategory::LetterLower),
    (0x4B6, 0x4B6, CursorCategory::LetterUpper),
    (0x4B7, 0x4B7, CursorCategory::LetterLower),
    (0x4B8, 0x4B8, CursorCategory::LetterUpper),
    (0x4B9, 0x4B9, CursorCategory::LetterLower),
    (0x4BA, 0x4BA, CursorCategory::LetterUpper),
    (0x4BB, 0x4BB, CursorCategory::LetterLower),
    (0x4BC, 0x4BC, CursorCategory::LetterUpper),
    (0x4BD, 0x4BD, CursorCategory::LetterLower),
    (0x4BE, 0x4BE, CursorCategory::LetterUpper),
    (0x4BF, 0x4BF, CursorCategory::LetterLower),
    (0x4C0, 0x4C1, CursorCategory::LetterUpper),
    (0x4C2, 0x4C2, CursorCategory::LetterLower),
    (0x4C3, 0x4C3, CursorCategory::LetterUpper),
    (0x4C4, 0x4C4, CursorCategory::LetterLower),
    (0x4C5, 0x4C5, CursorCategory::LetterUpper),
    (0x4C6, 0x4C6, CursorCategory::LetterLower),
    (0x4C7, 0x4C7, CursorCategory::LetterUpper),
    (0x4C8, 0x4C8, CursorCategory::LetterLower),
    (0x4C9, 0x4C9, CursorCategory::LetterUpper),
    (0x4CA, 0x4CA, CursorCategory::LetterLower),
    (0x4CB, 0x4CB, CursorCategory::LetterUpper),
    (0x4CC, 0x4CC, CursorCategory::LetterLower),
    (0x4CD, 0x4CD, CursorCategory::LetterUpper),
    (0x4CE, 0x4CF, CursorCategory::LetterLower),
    (0x4D0, 0x4D0, CursorCategory::LetterUpper),
    (0x4D1, 0x4D1, CursorCategory::LetterLower),
    (0x4D2, 0x4D2, CursorCategory::LetterUpper),
    (0x4D3, 0x4D3, CursorCategory::LetterLower),
    (0x4D4, 0x4D4, CursorCategory::LetterUpper),
    (0x4D5, 0x4D5, CursorCategory::LetterLower),
    (0x4D6, 0x4D6, CursorCategory::LetterUpper),
    (0x4D7, 0x4D7, CursorCategory::LetterLower),
    (0x4D8, 0x4D8, CursorCategory::LetterUpper),
    (0x4D9, 0x4D9, CursorCategory::LetterLower),
    (0x4DA, 0x4DA, CursorCategory::LetterUpper),
    (0x4DB, 0x4DB, CursorCategory::LetterLower),
    (0x4DC, 0x4DC, CursorCategory::LetterUpper),
    (0x4DD, 0x4DD, CursorCategory::LetterLower),
    (0x4DE, 0x4DE, CursorCategory::LetterUpper),
    (0x4DF, 0x4DF, CursorCategory::LetterLower),
    (0x4E0, 0x4E0, CursorCategory::LetterUpper),
    (0x4E1, 0x4E1, CursorCategory::LetterLower),
    (0x4E2, 0x4E2, CursorCategory::LetterUpper),
    (0x4E3, 0x4E3, CursorCategory::LetterLower),
    (0x4E4, 0x4E4, CursorCategory::LetterUpper),
    (0x4E5, 0x4E5, CursorCategory::LetterLower),
    (0x4E6, 0x4E6, CursorCategory::LetterUpper),
    (0x4E7, 0x4E7, CursorCategory::LetterLower),
    (0x4E8, 0x4E8, CursorCategory::LetterUpper),
    (0x4E9, 0x4E9, CursorCategory::LetterLower),
    (0x4EA, 0x4EA, CursorCategory::LetterUpper),
    (0x4EB, 0x4EB, CursorCategory::LetterLower),
    (0x4EC, 0x4EC, CursorCategory::LetterUpper),
    (0x4ED, 0x4ED, CursorCategory::LetterLower),
    (0x4EE, 0x4EE, CursorCategory::LetterUpper),
    (0x4EF, 0x4EF, CursorCategory::LetterLower),
    (0x4F0, 0x4F0, CursorCategory::LetterUpper),
    (0x4F1, 0x4F1, CursorCategory::LetterLower),
    (0x4F2, 0x4F2, CursorCategory::LetterUpper),
    (0x4F3, 0x4F3, CursorCategory::LetterLower),
    (0x4F4, 0x4F4, CursorCategory::LetterUpper),
    (0x4F5, 0x4F5, CursorCategory::LetterLower),
    (0x4F6, 0x4F6, CursorCategory::LetterUpper),
    (0x4F7, 0x4F7, CursorCategory::LetterLower),
    (0x4F8, 0x4F8, CursorCategory::LetterUpper),
    (0x4F9, 0x4F9, CursorCategory::LetterLower),
    (0x4FA, 0x4FA, CursorCategory::LetterUpper),
    (0x4FB, 0x4FB, CursorCategory::LetterLower),
    (0x4FC, 0x4FC, CursorCategory::LetterUpper),
    (0x4FD, 0x4FD, CursorCategory::LetterLower),
    (0x4FE, 0x4FE, CursorCategory::LetterUpper),
    (0x4FF, 0x4FF, CursorCategory::LetterLower),
    (0x500, 0x500, CursorCategory::LetterUpper),
    (0x501, 0x501, CursorCategory::LetterLower),
    (0x502, 0x502, CursorCategory::LetterUpper),
    (0x503, 0x503, CursorCategory::LetterLower),
    (0x504, 0x504, CursorCategory::LetterUpper),
    (0x505, 0x505, CursorCategory::LetterLower),
    (0x506, 0x506, CursorCategory::LetterUpper),
    (0x507, 0x507, CursorCategory::LetterLower),
    (0x508, 0x508, CursorCategory::LetterUpper),
    (0x509, 0x509, CursorCategory::LetterLower),
    (0x50A, 0x50A, CursorCategory::LetterUpper),
    (0x50B, 0x50B, CursorCategory::LetterLower),
    (0x50C, 0x50C, CursorCategory::LetterUpper),
    (0x50D, 0x50D, CursorCategory::LetterLower),
    (0x50E, 0x50E, CursorCategory::LetterUpper),
    (0x50F, 0x50F, CursorCategory::LetterLower),
    (0x510, 0x510, CursorCategory::LetterUpper),
    (0x511, 0x511, CursorCategory::LetterLower),
    (0x512, 0x512, CursorCategory::LetterUpper),
    (0x513, 0x513, CursorCategory::LetterLower),
    (0x514, 0x514, CursorCategory::LetterUpper),
    (0x515, 0x515, CursorCategory::LetterLower),
    (0x516, 0x516, CursorCategory::LetterUpper),
    (0x517, 0x517, CursorCategory::LetterLower),
    (0x518, 0x518, CursorCategory::LetterUpper),
    (0x519, 0x519, CursorCategory::LetterLower),
    (0x51A, 0x51A, CursorCategory::LetterUpper),
    (0x51B, 0x51B, CursorCategory::LetterLower),
    (0x51C, 0x51C, CursorCategory::LetterUpper),
    (0x51D, 0x51D, CursorCategory::LetterLower),
    (0x51E, 0x51E, CursorCategory::LetterUpper),
    (0x51F, 0x51F, CursorCategory::LetterLower),
    (0x520, 0x520, CursorCategory::LetterUpper),
    (0x521, 0x521, CursorCategory::LetterLower),
    (0x522, 0x522, CursorCategory::LetterUpper),
    (0x523, 0x523, CursorCategory::LetterLower),
    (0x524, 0x524, CursorCategory::LetterUpper),
    (0x525, 0x525, CursorCategory::LetterLower),
    (0x526, 0x526, CursorCategory::LetterUpper),
    (0x527, 0x527, CursorCategory::LetterLower),
    (0x528, 0x528, CursorCategory::LetterUpper),
    (0x529, 0x529, CursorCategory::LetterLower),
    (0x52A, 0x52A, CursorCategory::LetterUpper),
    (0x52B, 0x52B, CursorCategory::LetterLower),
    (0x52C, 0x52C, CursorCategory::LetterUpper),
    (0x52D, 0x52D, CursorCategory::LetterLower),
    (0x52E, 0x52E, CursorCategory::LetterUpper),
    (0x52F, 0x52F, CursorCategory::LetterLower),
    (0x531, 0x556, CursorCategory::LetterUpper),
    (0x559, 0x559, CursorCategory::LetterModifier),
    (0x55A, 0x55F, CursorCategory::PunctuationOther),
    (0x560, 0x588, CursorCategory::LetterLower),
    (0x589, 0x589, CursorCategory::PunctuationOther),
    (0x58A, 0x58A, CursorCategory::PunctuationDash),
    (0x58D, 0x58E, CursorCategory::SymbolOther),
    (0x58F, 0x58F, CursorCategory::Other),
    (0x591, 0x5BD, CursorCategory::MarkNonspacing),
    (0x5BE, 0x5BE, CursorCategory::PunctuationDash),
    (0x5BF, 0x5BF, CursorCategory::MarkNonspacing),
    (0x5C0, 0x5C0, CursorCategory::PunctuationOther),
    (0x5C1, 0x5C2, CursorCategory::MarkNonspacing),
    (0x5C3, 0x5C3, CursorCategory::PunctuationOther),
    (0x5C4, 0x5C5, CursorCategory::MarkNonspacing),
    (0x5C6, 0x5C6, CursorCategory::PunctuationOther),
    (0x5C7, 0x5C7, CursorCategory::MarkNonspacing),
    (0x5D0, 0x5EA, CursorCategory::LetterOther),
    (0x5EF, 0x5F2, CursorCategory::LetterOther),
    (0x5F3, 0x5F4, CursorCategory::PunctuationOther),
    (0x600, 0x605, CursorCategory::Format),
    (0x606, 0x608, CursorCategory::Other),
    (0x609, 0x60A, CursorCategory::PunctuationOther),
    (0x60B, 0x60B, CursorCategory::Other),
    (0x60C, 0x60D, CursorCategory::PunctuationOther),
    (0x60E, 0x60F, CursorCategory::SymbolOther),
    (0x610, 0x61A, CursorCategory::MarkNonspacing),
    (0x61B, 0x61B, CursorCategory::PunctuationOther),
    (0x61C, 0x61C, CursorCategory::Format),
    (0x61D, 0x61F, CursorCategory::PunctuationOther),
    (0x620, 0x63F, CursorCategory::LetterOther),
    (0x640, 0x640, CursorCategory::LetterModifier),
    (0x641, 0x64A, CursorCategory::LetterOther),
    (0x64B, 0x65F, CursorCategory::MarkNonspacing),
    (0x660, 0x669, CursorCategory::Other),
    (0x66A, 0x66D, CursorCategory::PunctuationOther),
    (0x66E, 0x66F, CursorCategory::LetterOther),
    (0x670, 0x670, CursorCategory::MarkNonspacing),
    (0x671, 0x6D3, CursorCategory::LetterOther),
    (0x6D4, 0x6D4, CursorCategory::PunctuationOther),
    (0x6D5, 0x6D5, CursorCategory::LetterOther),
    (0x6D6, 0x6DC, CursorCategory::MarkNonspacing),
    (0x6DD, 0x6DD, CursorCategory::Format),
    (0x6DE, 0x6DE, CursorCategory::SymbolOther),
    (0x6DF, 0x6E4, CursorCategory::MarkNonspacing),
    (0x6E5, 0x6E6, CursorCategory::LetterModifier),
    (0x6E7, 0x6E8, CursorCategory::MarkNonspacing),
    (0x6E9, 0x6E9, CursorCategory::SymbolOther),
    (0x6EA, 0x6ED, CursorCategory::MarkNonspacing),
    (0x6EE, 0x6EF, CursorCategory::LetterOther),
    (0x6F0, 0x6F9, CursorCategory::Other),
    (0x6FA, 0x6FC, CursorCategory::LetterOther),
    (0x6FD, 0x6FE, CursorCategory::SymbolOther),
    (0x6FF, 0x6FF, CursorCategory::LetterOther),
    (0x700, 0x70D, CursorCategory::PunctuationOther),
    (0x70F, 0x70F, CursorCategory::Format),
    (0x710, 0x710, CursorCategory::LetterOther),
    (0x711, 0x711, CursorCategory::MarkNonspacing),
    (0x712, 0x72F, CursorCategory::LetterOther),
    (0x730, 0x74A, CursorCategory::MarkNonspacing),
    (0x74D, 0x7A5, CursorCategory::LetterOther),
    (0x7A6, 0x7B0, CursorCategory::MarkNonspacing),
    (0x7B1, 0x7B1, CursorCategory::LetterOther),
    (0x7C0, 0x7C9, CursorCategory::Other),
    (0x7CA, 0x7EA, CursorCategory::LetterOther),
    (0x7EB, 0x7F3, CursorCategory::MarkNonspacing),
    (0x7F4, 0x7F5, CursorCategory::LetterModifier),
    (0x7F6, 0x7F6, CursorCategory::SymbolOther),
    (0x7F7, 0x7F9, CursorCategory::PunctuationOther),
    (0x7FA, 0x7FA, CursorCategory::LetterModifier),
    (0x7FD, 0x7FD, CursorCategory::MarkNonspacing),
    (0x7FE, 0x7FF, CursorCategory::Other),
    (0x800, 0x815, CursorCategory::LetterOther),
    (0x816, 0x819, CursorCategory::MarkNonspacing),
    (0x81A, 0x81A, CursorCategory::LetterModifier),
    (0x81B, 0x823, CursorCategory::MarkNonspacing),
    (0x824, 0x824, CursorCategory::LetterModifier),
    (0x825, 0x827, CursorCategory::MarkNonspacing),
    (0x828, 0x828, CursorCategory::LetterModifier),
    (0x829, 0x82D, CursorCategory::MarkNonspacing),
    (0x830, 0x83E, CursorCategory::PunctuationOther),
    (0x840, 0x858, CursorCategory::LetterOther),
    (0x859, 0x85B, CursorCategory::MarkNonspacing),
    (0x85E, 0x85E, CursorCategory::PunctuationOther),
    (0x860, 0x86A, CursorCategory::LetterOther),
    (0x870, 0x887, CursorCategory::LetterOther),
    (0x888, 0x888, CursorCategory::SymbolModifier),
    (0x889, 0x88E, CursorCategory::LetterOther),
    (0x890, 0x891, CursorCategory::Format),
    (0x897, 0x89F, CursorCategory::MarkNonspacing),
    (0x8A0, 0x8C8, CursorCategory::LetterOther),
    (0x8C9, 0x8C9, CursorCategory::LetterModifier),
    (0x8CA, 0x8E1, CursorCategory::MarkNonspacing),
    (0x8E2, 0x8E2, CursorCategory::Format),
    (0x8E3, 0x902, CursorCategory::MarkNonspacing),
    (0x903, 0x903, CursorCategory::MarkSpacing),
    (0x904, 0x939, CursorCategory::LetterOther),
    (0x93A, 0x93A, CursorCategory::MarkNonspacing),
    (0x93B, 0x93B, CursorCategory::MarkSpacing),
    (0x93C, 0x93C, CursorCategory::MarkNonspacing),
    (0x93D, 0x93D, CursorCategory::LetterOther),
    (0x93E, 0x940, CursorCategory::MarkSpacing),
    (0x941, 0x948, CursorCategory::MarkNonspacing),
    (0x949, 0x94C, CursorCategory::MarkSpacing),
    (0x94D, 0x94D, CursorCategory::MarkNonspacing),
    (0x94E, 0x94F, CursorCategory::MarkSpacing),
    (0x950, 0x950, CursorCategory::LetterOther),
    (0x951, 0x957, CursorCategory::MarkNonspacing),
    (0x958, 0x961, CursorCategory::LetterOther),
    (0x962, 0x963, CursorCategory::MarkNonspacing),
    (0x964, 0x965, CursorCategory::PunctuationOther),
    (0x966, 0x96F, CursorCategory::Other),
    (0x970, 0x970, CursorCategory::PunctuationOther),
    (0x971, 0x971, CursorCategory::LetterModifier),
    (0x972, 0x980, CursorCategory::LetterOther),
    (0x981, 0x981, CursorCategory::MarkNonspacing),
    (0x982, 0x983, CursorCategory::MarkSpacing),
    (0x985, 0x98C, CursorCategory::LetterOther),
    (0x98F, 0x990, CursorCategory::LetterOther),
    (0x993, 0x9A8, CursorCategory::LetterOther),
    (0x9AA, 0x9B0, CursorCategory::LetterOther),
    (0x9B2, 0x9B2, CursorCategory::LetterOther),
    (0x9B6, 0x9B9, CursorCategory::LetterOther),
    (0x9BC, 0x9BC, CursorCategory::MarkNonspacing),
    (0x9BD, 0x9BD, CursorCategory::LetterOther),
    (0x9BE, 0x9C0, CursorCategory::MarkSpacing),
    (0x9C1, 0x9C4, CursorCategory::MarkNonspacing),
    (0x9C7, 0x9C8, CursorCategory::MarkSpacing),
    (0x9CB, 0x9CC, CursorCategory::MarkSpacing),
    (0x9CD, 0x9CD, CursorCategory::MarkNonspacing),
    (0x9CE, 0x9CE, CursorCategory::LetterOther),
    (0x9D7, 0x9D7, CursorCategory::MarkSpacing),
    (0x9DC, 0x9DD, CursorCategory::LetterOther),
    (0x9DF, 0x9E1, CursorCategory::LetterOther),
    (0x9E2, 0x9E3, CursorCategory::MarkNonspacing),
    (0x9E6, 0x9EF, CursorCategory::Other),
    (0x9F0, 0x9F1, CursorCategory::LetterOther),
    (0x9F2, 0x9F9, CursorCategory::Other),
    (0x9FA, 0x9FA, CursorCategory::SymbolOther),
    (0x9FB, 0x9FB, CursorCategory::Other),
    (0x9FC, 0x9FC, CursorCategory::LetterOther),
    (0x9FD, 0x9FD, CursorCategory::PunctuationOther),
    (0x9FE, 0x9FE, CursorCategory::MarkNonspacing),
    (0xA01, 0xA02, CursorCategory::MarkNonspacing),
    (0xA03, 0xA03, CursorCategory::MarkSpacing),
    (0xA05, 0xA0A, CursorCategory::LetterOther),
    (0xA0F, 0xA10, CursorCategory::LetterOther),
    (0xA13, 0xA28, CursorCategory::LetterOther),
    (0xA2A, 0xA30, CursorCategory::LetterOther),
    (0xA32, 0xA33, CursorCategory::LetterOther),
    (0xA35, 0xA36, CursorCategory::LetterOther),
    (0xA38, 0xA39, CursorCategory::LetterOther),
    (0xA3C, 0xA3C, CursorCategory::MarkNonspacing),
    (0xA3E, 0xA40, CursorCategory::MarkSpacing),
    (0xA41, 0xA42, CursorCategory::MarkNonspacing),
    (0xA47, 0xA48, CursorCategory::MarkNonspacing),
    (0xA4B, 0xA4D, CursorCategory::MarkNonspacing),
    (0xA51, 0xA51, CursorCategory::MarkNonspacing),
    (0xA59, 0xA5C, CursorCategory::LetterOther),
    (0xA5E, 0xA5E, CursorCategory::LetterOther),
    (0xA66, 0xA6F, CursorCategory::Other),
    (0xA70, 0xA71, CursorCategory::MarkNonspacing),
    (0xA72, 0xA74, CursorCategory::LetterOther),
    (0xA75, 0xA75, CursorCategory::MarkNonspacing),
    (0xA76, 0xA76, CursorCategory::PunctuationOther),
    (0xA81, 0xA82, CursorCategory::MarkNonspacing),
    (0xA83, 0xA83, CursorCategory::MarkSpacing),
    (0xA85, 0xA8D, CursorCategory::LetterOther),
    (0xA8F, 0xA91, CursorCategory::LetterOther),
    (0xA93, 0xAA8, CursorCategory::LetterOther),
    (0xAAA, 0xAB0, CursorCategory::LetterOther),
    (0xAB2, 0xAB3, CursorCategory::LetterOther),
    (0xAB5, 0xAB9, CursorCategory::LetterOther),
    (0xABC, 0xABC, CursorCategory::MarkNonspacing),
    (0xABD, 0xABD, CursorCategory::LetterOther),
    (0xABE, 0xAC0, CursorCategory::MarkSpacing),
    (0xAC1, 0xAC5, CursorCategory::MarkNonspacing),
    (0xAC7, 0xAC8, CursorCategory::MarkNonspacing),
    (0xAC9, 0xAC9, CursorCategory::MarkSpacing),
    (0xACB, 0xACC, CursorCategory::MarkSpacing),
    (0xACD, 0xACD, CursorCategory::MarkNonspacing),
    (0xAD0, 0xAD0, CursorCategory::LetterOther),
    (0xAE0, 0xAE1, CursorCategory::LetterOther),
    (0xAE2, 0xAE3, CursorCategory::MarkNonspacing),
    (0xAE6, 0xAEF, CursorCategory::Other),
    (0xAF0, 0xAF0, CursorCategory::PunctuationOther),
    (0xAF1, 0xAF1, CursorCategory::Other),
    (0xAF9, 0xAF9, CursorCategory::LetterOther),
    (0xAFA, 0xAFF, CursorCategory::MarkNonspacing),
    (0xB01, 0xB01, CursorCategory::MarkNonspacing),
    (0xB02, 0xB03, CursorCategory::MarkSpacing),
    (0xB05, 0xB0C, CursorCategory::LetterOther),
    (0xB0F, 0xB10, CursorCategory::LetterOther),
    (0xB13, 0xB28, CursorCategory::LetterOther),
    (0xB2A, 0xB30, CursorCategory::LetterOther),
    (0xB32, 0xB33, CursorCategory::LetterOther),
    (0xB35, 0xB39, CursorCategory::LetterOther),
    (0xB3C, 0xB3C, CursorCategory::MarkNonspacing),
    (0xB3D, 0xB3D, CursorCategory::LetterOther),
    (0xB3E, 0xB3E, CursorCategory::MarkSpacing),
    (0xB3F, 0xB3F, CursorCategory::MarkNonspacing),
    (0xB40, 0xB40, CursorCategory::MarkSpacing),
    (0xB41, 0xB44, CursorCategory::MarkNonspacing),
    (0xB47, 0xB48, CursorCategory::MarkSpacing),
    (0xB4B, 0xB4C, CursorCategory::MarkSpacing),
    (0xB4D, 0xB4D, CursorCategory::MarkNonspacing),
    (0xB55, 0xB56, CursorCategory::MarkNonspacing),
    (0xB57, 0xB57, CursorCategory::MarkSpacing),
    (0xB5C, 0xB5D, CursorCategory::LetterOther),
    (0xB5F, 0xB61, CursorCategory::LetterOther),
    (0xB62, 0xB63, CursorCategory::MarkNonspacing),
    (0xB66, 0xB6F, CursorCategory::Other),
    (0xB70, 0xB70, CursorCategory::SymbolOther),
    (0xB71, 0xB71, CursorCategory::LetterOther),
    (0xB72, 0xB77, CursorCategory::Other),
    (0xB82, 0xB82, CursorCategory::MarkNonspacing),
    (0xB83, 0xB83, CursorCategory::LetterOther),
    (0xB85, 0xB8A, CursorCategory::LetterOther),
    (0xB8E, 0xB90, CursorCategory::LetterOther),
    (0xB92, 0xB95, CursorCategory::LetterOther),
    (0xB99, 0xB9A, CursorCategory::LetterOther),
    (0xB9C, 0xB9C, CursorCategory::LetterOther),
    (0xB9E, 0xB9F, CursorCategory::LetterOther),
    (0xBA3, 0xBA4, CursorCategory::LetterOther),
    (0xBA8, 0xBAA, CursorCategory::LetterOther),
    (0xBAE, 0xBB9, CursorCategory::LetterOther),
    (0xBBE, 0xBBF, CursorCategory::MarkSpacing),
    (0xBC0, 0xBC0, CursorCategory::MarkNonspacing),
    (0xBC1, 0xBC2, CursorCategory::MarkSpacing),
    (0xBC6, 0xBC8, CursorCategory::MarkSpacing),
    (0xBCA, 0xBCC, CursorCategory::MarkSpacing),
    (0xBCD, 0xBCD, CursorCategory::MarkNonspacing),
    (0xBD0, 0xBD0, CursorCategory::LetterOther),
    (0xBD7, 0xBD7, CursorCategory::MarkSpacing),
    (0xBE6, 0xBF2, CursorCategory::Other),
    (0xBF3, 0xBF8, CursorCategory::SymbolOther),
    (0xBF9, 0xBF9, CursorCategory::Other),
    (0xBFA, 0xBFA, CursorCategory::SymbolOther),
    (0xC00, 0xC00, CursorCategory::MarkNonspacing),
    (0xC01, 0xC03, CursorCategory::MarkSpacing),
    (0xC04, 0xC04, CursorCategory::MarkNonspacing),
    (0xC05, 0xC0C, CursorCategory::LetterOther),
    (0xC0E, 0xC10, CursorCategory::LetterOther),
    (0xC12, 0xC28, CursorCategory::LetterOther),
    (0xC2A, 0xC39, CursorCategory::LetterOther),
    (0xC3C, 0xC3C, CursorCategory::MarkNonspacing),
    (0xC3D, 0xC3D, CursorCategory::LetterOther),
    (0xC3E, 0xC40, CursorCategory::MarkNonspacing),
    (0xC41, 0xC44, CursorCategory::MarkSpacing),
    (0xC46, 0xC48, CursorCategory::MarkNonspacing),
    (0xC4A, 0xC4D, CursorCategory::MarkNonspacing),
    (0xC55, 0xC56, CursorCategory::MarkNonspacing),
    (0xC58, 0xC5A, CursorCategory::LetterOther),
    (0xC5D, 0xC5D, CursorCategory::LetterOther),
    (0xC60, 0xC61, CursorCategory::LetterOther),
    (0xC62, 0xC63, CursorCategory::MarkNonspacing),
    (0xC66, 0xC6F, CursorCategory::Other),
    (0xC77, 0xC77, CursorCategory::PunctuationOther),
    (0xC78, 0xC7E, CursorCategory::Other),
    (0xC7F, 0xC7F, CursorCategory::SymbolOther),
    (0xC80, 0xC80, CursorCategory::LetterOther),
    (0xC81, 0xC81, CursorCategory::MarkNonspacing),
    (0xC82, 0xC83, CursorCategory::MarkSpacing),
    (0xC84, 0xC84, CursorCategory::PunctuationOther),
    (0xC85, 0xC8C, CursorCategory::LetterOther),
    (0xC8E, 0xC90, CursorCategory::LetterOther),
    (0xC92, 0xCA8, CursorCategory::LetterOther),
    (0xCAA, 0xCB3, CursorCategory::LetterOther),
    (0xCB5, 0xCB9, CursorCategory::LetterOther),
    (0xCBC, 0xCBC, CursorCategory::MarkNonspacing),
    (0xCBD, 0xCBD, CursorCategory::LetterOther),
    (0xCBE, 0xCBE, CursorCategory::MarkSpacing),
    (0xCBF, 0xCBF, CursorCategory::MarkNonspacing),
    (0xCC0, 0xCC4, CursorCategory::MarkSpacing),
    (0xCC6, 0xCC6, CursorCategory::MarkNonspacing),
    (0xCC7, 0xCC8, CursorCategory::MarkSpacing),
    (0xCCA, 0xCCB, CursorCategory::MarkSpacing),
    (0xCCC, 0xCCD, CursorCategory::MarkNonspacing),
    (0xCD5, 0xCD6, CursorCategory::MarkSpacing),
    (0xCDD, 0xCDE, CursorCategory::LetterOther),
    (0xCE0, 0xCE1, CursorCategory::LetterOther),
    (0xCE2, 0xCE3, CursorCategory::MarkNonspacing),
    (0xCE6, 0xCEF, CursorCategory::Other),
    (0xCF1, 0xCF2, CursorCategory::LetterOther),
    (0xCF3, 0xCF3, CursorCategory::MarkSpacing),
    (0xD00, 0xD01, CursorCategory::MarkNonspacing),
    (0xD02, 0xD03, CursorCategory::MarkSpacing),
    (0xD04, 0xD0C, CursorCategory::LetterOther),
    (0xD0E, 0xD10, CursorCategory::LetterOther),
    (0xD12, 0xD3A, CursorCategory::LetterOther),
    (0xD3B, 0xD3C, CursorCategory::MarkNonspacing),
    (0xD3D, 0xD3D, CursorCategory::LetterOther),
    (0xD3E, 0xD40, CursorCategory::MarkSpacing),
    (0xD41, 0xD44, CursorCategory::MarkNonspacing),
    (0xD46, 0xD48, CursorCategory::MarkSpacing),
    (0xD4A, 0xD4C, CursorCategory::MarkSpacing),
    (0xD4D, 0xD4D, CursorCategory::MarkNonspacing),
    (0xD4E, 0xD4E, CursorCategory::LetterOther),
    (0xD4F, 0xD4F, CursorCategory::SymbolOther),
    (0xD54, 0xD56, CursorCategory::LetterOther),
    (0xD57, 0xD57, CursorCategory::MarkSpacing),
    (0xD58, 0xD5E, CursorCategory::Other),
    (0xD5F, 0xD61, CursorCategory::LetterOther),
    (0xD62, 0xD63, CursorCategory::MarkNonspacing),
    (0xD66, 0xD78, CursorCategory::Other),
    (0xD79, 0xD79, CursorCategory::SymbolOther),
    (0xD7A, 0xD7F, CursorCategory::LetterOther),
    (0xD81, 0xD81, CursorCategory::MarkNonspacing),
    (0xD82, 0xD83, CursorCategory::MarkSpacing),
    (0xD85, 0xD96, CursorCategory::LetterOther),
    (0xD9A, 0xDB1, CursorCategory::LetterOther),
    (0xDB3, 0xDBB, CursorCategory::LetterOther),
    (0xDBD, 0xDBD, CursorCategory::LetterOther),
    (0xDC0, 0xDC6, CursorCategory::LetterOther),
    (0xDCA, 0xDCA, CursorCategory::MarkNonspacing),
    (0xDCF, 0xDD1, CursorCategory::MarkSpacing),
    (0xDD2, 0xDD4, CursorCategory::MarkNonspacing),
    (0xDD6, 0xDD6, CursorCategory::MarkNonspacing),
    (0xDD8, 0xDDF, CursorCategory::MarkSpacing),
    (0xDE6, 0xDEF, CursorCategory::Other),
    (0xDF2, 0xDF3, CursorCategory::MarkSpacing),
    (0xDF4, 0xDF4, CursorCategory::PunctuationOther),
    (0xE01, 0xE30, CursorCategory::LetterOther),
    (0xE31, 0xE31, CursorCategory::MarkNonspacing),
    (0xE32, 0xE33, CursorCategory::LetterOther),
    (0xE34, 0xE3A, CursorCategory::MarkNonspacing),
    (0xE3F, 0xE3F, CursorCategory::Other),
    (0xE40, 0xE45, CursorCategory::LetterOther),
    (0xE46, 0xE46, CursorCategory::LetterModifier),
    (0xE47, 0xE4E, CursorCategory::MarkNonspacing),
    (0xE4F, 0xE4F, CursorCategory::PunctuationOther),
    (0xE50, 0xE59, CursorCategory::Other),
    (0xE5A, 0xE5B, CursorCategory::PunctuationOther),
    (0xE81, 0xE82, CursorCategory::LetterOther),
    (0xE84, 0xE84, CursorCategory::LetterOther),
    (0xE86, 0xE8A, CursorCategory::LetterOther),
    (0xE8C, 0xEA3, CursorCategory::LetterOther),
    (0xEA5, 0xEA5, CursorCategory::LetterOther),
    (0xEA7, 0xEB0, CursorCategory::LetterOther),
    (0xEB1, 0xEB1, CursorCategory::MarkNonspacing),
    (0xEB2, 0xEB3, CursorCategory::LetterOther),
    (0xEB4, 0xEBC, CursorCategory::MarkNonspacing),
    (0xEBD, 0xEBD, CursorCategory::LetterOther),
    (0xEC0, 0xEC4, CursorCategory::LetterOther),
    (0xEC6, 0xEC6, CursorCategory::LetterModifier),
    (0xEC8, 0xECE, CursorCategory::MarkNonspacing),
    (0xED0, 0xED9, CursorCategory::Other),
    (0xEDC, 0xEDF, CursorCategory::LetterOther),
    (0xF00, 0xF00, CursorCategory::LetterOther),
    (0xF01, 0xF03, CursorCategory::SymbolOther),
    (0xF04, 0xF12, CursorCategory::PunctuationOther),
    (0xF13, 0xF13, CursorCategory::SymbolOther),
    (0xF14, 0xF14, CursorCategory::PunctuationOther),
    (0xF15, 0xF17, CursorCategory::SymbolOther),
    (0xF18, 0xF19, CursorCategory::MarkNonspacing),
    (0xF1A, 0xF1F, CursorCategory::SymbolOther),
    (0xF20, 0xF33, CursorCategory::Other),
    (0xF34, 0xF34, CursorCategory::SymbolOther),
    (0xF35, 0xF35, CursorCategory::MarkNonspacing),
    (0xF36, 0xF36, CursorCategory::SymbolOther),
    (0xF37, 0xF37, CursorCategory::MarkNonspacing),
    (0xF38, 0xF38, CursorCategory::SymbolOther),
    (0xF39, 0xF39, CursorCategory::MarkNonspacing),
    (0xF3A, 0xF3A, CursorCategory::PunctuationOpen),
    (0xF3B, 0xF3B, CursorCategory::PunctuationClose),
    (0xF3C, 0xF3C, CursorCategory::PunctuationOpen),
    (0xF3D, 0xF3D, CursorCategory::PunctuationClose),
    (0xF3E, 0xF3F, CursorCategory::MarkSpacing),
    (0xF40, 0xF47, CursorCategory::LetterOther),
    (0xF49, 0xF6C, CursorCategory::LetterOther),
    (0xF71, 0xF7E, CursorCategory::MarkNonspacing),
    (0xF7F, 0xF7F, CursorCategory::MarkSpacing),
    (0xF80, 0xF84, CursorCategory::MarkNonspacing),
    (0xF85, 0xF85, CursorCategory::PunctuationOther),
    (0xF86, 0xF87, CursorCategory::MarkNonspacing),
    (0xF88, 0xF8C, CursorCategory::LetterOther),
    (0xF8D, 0xF97, CursorCategory::MarkNonspacing),
    (0xF99, 0xFBC, CursorCategory::MarkNonspacing),
    (0xFBE, 0xFC5, CursorCategory::SymbolOther),
    (0xFC6, 0xFC6, CursorCategory::MarkNonspacing),
    (0xFC7, 0xFCC, CursorCategory::SymbolOther),
    (0xFCE, 0xFCF, CursorCategory::SymbolOther),
    (0xFD0, 0xFD4, CursorCategory::PunctuationOther),
    (0xFD5, 0xFD8, CursorCategory::SymbolOther),
    (0xFD9, 0xFDA, CursorCategory::PunctuationOther),
    (0x1000, 0x102A, CursorCategory::LetterOther),
    (0x102B, 0x102C, CursorCategory::MarkSpacing),
    (0x102D, 0x1030, CursorCategory::MarkNonspacing),
    (0x1031, 0x1031, CursorCategory::MarkSpacing),
    (0x1032, 0x1037, CursorCategory::MarkNonspacing),
    (0x1038, 0x1038, CursorCategory::MarkSpacing),
    (0x1039, 0x103A, CursorCategory::MarkNonspacing),
    (0x103B, 0x103C, CursorCategory::MarkSpacing),
    (0x103D, 0x103E, CursorCategory::MarkNonspacing),
    (0x103F, 0x103F, CursorCategory::LetterOther),
    (0x1040, 0x1049, CursorCategory::Other),
    (0x104A, 0x104F, CursorCategory::PunctuationOther),
    (0x1050, 0x1055, CursorCategory::LetterOther),
    (0x1056, 0x1057, CursorCategory::MarkSpacing),
    (0x1058, 0x1059, CursorCategory::MarkNonspacing),
    (0x105A, 0x105D, CursorCategory::LetterOther),
    (0x105E, 0x1060, CursorCategory::MarkNonspacing),
    (0x1061, 0x1061, CursorCategory::LetterOther),
    (0x1062, 0x1064, CursorCategory::MarkSpacing),
    (0x1065, 0x1066, CursorCategory::LetterOther),
    (0x1067, 0x106D, CursorCategory::MarkSpacing),
    (0x106E, 0x1070, CursorCategory::LetterOther),
    (0x1071, 0x1074, CursorCategory::MarkNonspacing),
    (0x1075, 0x1081, CursorCategory::LetterOther),
    (0x1082, 0x1082, CursorCategory::MarkNonspacing),
    (0x1083, 0x1084, CursorCategory::MarkSpacing),
    (0x1085, 0x1086, CursorCategory::MarkNonspacing),
    (0x1087, 0x108C, CursorCategory::MarkSpacing),
    (0x108D, 0x108D, CursorCategory::MarkNonspacing),
    (0x108E, 0x108E, CursorCategory::LetterOther),
    (0x108F, 0x108F, CursorCategory::MarkSpacing),
    (0x1090, 0x1099, CursorCategory::Other),
    (0x109A, 0x109C, CursorCategory::MarkSpacing),
    (0x109D, 0x109D, CursorCategory::MarkNonspacing),
    (0x109E, 0x109F, CursorCategory::SymbolOther),
    (0x10A0, 0x10C5, CursorCategory::LetterUpper),
    (0x10C7, 0x10C7, CursorCategory::LetterUpper),
    (0x10CD, 0x10CD, CursorCategory::LetterUpper),
    (0x10D0, 0x10FA, CursorCategory::LetterLower),
    (0x10FB, 0x10FB, CursorCategory::PunctuationOther),
    (0x10FC, 0x10FC, CursorCategory::LetterModifier),
    (0x10FD, 0x10FF, CursorCategory::LetterLower),
    (0x1100, 0x1248, CursorCategory::LetterOther),
    (0x124A, 0x124D, CursorCategory::LetterOther),
    (0x1250, 0x1256, CursorCategory::LetterOther),
    (0x1258, 0x1258, CursorCategory::LetterOther),
    (0x125A, 0x125D, CursorCategory::LetterOther),
    (0x1260, 0x1288, CursorCategory::LetterOther),
    (0x128A, 0x128D, CursorCategory::LetterOther),
    (0x1290, 0x12B0, CursorCategory::LetterOther),
    (0x12B2, 0x12B5, CursorCategory::LetterOther),
    (0x12B8, 0x12BE, CursorCategory::LetterOther),
    (0x12C0, 0x12C0, CursorCategory::LetterOther),
    (0x12C2, 0x12C5, CursorCategory::LetterOther),
    (0x12C8, 0x12D6, CursorCategory::LetterOther),
    (0x12D8, 0x1310, CursorCategory::LetterOther),
    (0x1312, 0x1315, CursorCategory::LetterOther),
    (0x1318, 0x135A, CursorCategory::LetterOther),
    (0x135D, 0x135F, CursorCategory::MarkNonspacing),
    (0x1360, 0x1368, CursorCategory::PunctuationOther),
    (0x1369, 0x137C, CursorCategory::Other),
    (0x1380, 0x138F, CursorCategory::LetterOther),
    (0x1390, 0x1399, CursorCategory::SymbolOther),
    (0x13A0, 0x13F5, CursorCategory::LetterUpper),
    (0x13F8, 0x13FD, CursorCategory::LetterLower),
    (0x1400, 0x1400, CursorCategory::PunctuationDash),
    (0x1401, 0x166C, CursorCategory::LetterOther),
    (0x166D, 0x166D, CursorCategory::SymbolOther),
    (0x166E, 0x166E, CursorCategory::PunctuationOther),
    (0x166F, 0x167F, CursorCategory::LetterOther),
    (0x1680, 0x1680, CursorCategory::SpaceSeparator),
    (0x1681, 0x169A, CursorCategory::LetterOther),
    (0x169B, 0x169B, CursorCategory::PunctuationOpen),
    (0x169C, 0x169C, CursorCategory::PunctuationClose),
    (0x16A0, 0x16EA, CursorCategory::LetterOther),
    (0x16EB, 0x16ED, CursorCategory::PunctuationOther),
    (0x16EE, 0x16F0, CursorCategory::NumberLetter),
    (0x16F1, 0x16F8, CursorCategory::LetterOther),
    (0x1700, 0x1711, CursorCategory::LetterOther),
    (0x1712, 0x1714, CursorCategory::MarkNonspacing),
    (0x1715, 0x1715, CursorCategory::MarkSpacing),
    (0x171F, 0x1731, CursorCategory::LetterOther),
    (0x1732, 0x1733, CursorCategory::MarkNonspacing),
    (0x1734, 0x1734, CursorCategory::MarkSpacing),
    (0x1735, 0x1736, CursorCategory::PunctuationOther),
    (0x1740, 0x1751, CursorCategory::LetterOther),
    (0x1752, 0x1753, CursorCategory::MarkNonspacing),
    (0x1760, 0x176C, CursorCategory::LetterOther),
    (0x176E, 0x1770, CursorCategory::LetterOther),
    (0x1772, 0x1773, CursorCategory::MarkNonspacing),
    (0x1780, 0x17B3, CursorCategory::LetterOther),
    (0x17B4, 0x17B5, CursorCategory::MarkNonspacing),
    (0x17B6, 0x17B6, CursorCategory::MarkSpacing),
    (0x17B7, 0x17BD, CursorCategory::MarkNonspacing),
    (0x17BE, 0x17C5, CursorCategory::MarkSpacing),
    (0x17C6, 0x17C6, CursorCategory::MarkNonspacing),
    (0x17C7, 0x17C8, CursorCategory::MarkSpacing),
    (0x17C9, 0x17D3, CursorCategory::MarkNonspacing),
    (0x17D4, 0x17D6, CursorCategory::PunctuationOther),
    (0x17D7, 0x17D7, CursorCategory::LetterModifier),
    (0x17D8, 0x17DA, CursorCategory::PunctuationOther),
    (0x17DB, 0x17DB, CursorCategory::Other),
    (0x17DC, 0x17DC, CursorCategory::LetterOther),
    (0x17DD, 0x17DD, CursorCategory::MarkNonspacing),
    (0x17E0, 0x17E9, CursorCategory::Other),
    (0x17F0, 0x17F9, CursorCategory::Other),
    (0x1800, 0x1805, CursorCategory::PunctuationOther),
    (0x1806, 0x1806, CursorCategory::PunctuationDash),
    (0x1807, 0x180A, CursorCategory::PunctuationOther),
    (0x180B, 0x180D, CursorCategory::MarkNonspacing),
    (0x180E, 0x180E, CursorCategory::Format),
    (0x180F, 0x180F, CursorCategory::MarkNonspacing),
    (0x1810, 0x1819, CursorCategory::Other),
    (0x1820, 0x1842, CursorCategory::LetterOther),
    (0x1843, 0x1843, CursorCategory::LetterModifier),
    (0x1844, 0x1878, CursorCategory::LetterOther),
    (0x1880, 0x1884, CursorCategory::LetterOther),
    (0x1885, 0x1886, CursorCategory::MarkNonspacing),
    (0x1887, 0x18A8, CursorCategory::LetterOther),
    (0x18A9, 0x18A9, CursorCategory::MarkNonspacing),
    (0x18AA, 0x18AA, CursorCategory::LetterOther),
    (0x18B0, 0x18F5, CursorCategory::LetterOther),
    (0x1900, 0x191E, CursorCategory::LetterOther),
    (0x1920, 0x1922, CursorCategory::MarkNonspacing),
    (0x1923, 0x1926, CursorCategory::MarkSpacing),
    (0x1927, 0x1928, CursorCategory::MarkNonspacing),
    (0x1929, 0x192B, CursorCategory::MarkSpacing),
    (0x1930, 0x1931, CursorCategory::MarkSpacing),
    (0x1932, 0x1932, CursorCategory::MarkNonspacing),
    (0x1933, 0x1938, CursorCategory::MarkSpacing),
    (0x1939, 0x193B, CursorCategory::MarkNonspacing),
    (0x1940, 0x1940, CursorCategory::SymbolOther),
    (0x1944, 0x1945, CursorCategory::PunctuationOther),
    (0x1946, 0x194F, CursorCategory::Other),
    (0x1950, 0x196D, CursorCategory::LetterOther),
    (0x1970, 0x1974, CursorCategory::LetterOther),
    (0x1980, 0x19AB, CursorCategory::LetterOther),
    (0x19B0, 0x19C9, CursorCategory::LetterOther),
    (0x19D0, 0x19DA, CursorCategory::Other),
    (0x19DE, 0x19FF, CursorCategory::SymbolOther),
    (0x1A00, 0x1A16, CursorCategory::LetterOther),
    (0x1A17, 0x1A18, CursorCategory::MarkNonspacing),
    (0x1A19, 0x1A1A, CursorCategory::MarkSpacing),
    (0x1A1B, 0x1A1B, CursorCategory::MarkNonspacing),
    (0x1A1E, 0x1A1F, CursorCategory::PunctuationOther),
    (0x1A20, 0x1A54, CursorCategory::LetterOther),
    (0x1A55, 0x1A55, CursorCategory::MarkSpacing),
    (0x1A56, 0x1A56, CursorCategory::MarkNonspacing),
    (0x1A57, 0x1A57, CursorCategory::MarkSpacing),
    (0x1A58, 0x1A5E, CursorCategory::MarkNonspacing),
    (0x1A60, 0x1A60, CursorCategory::MarkNonspacing),
    (0x1A61, 0x1A61, CursorCategory::MarkSpacing),
    (0x1A62, 0x1A62, CursorCategory::MarkNonspacing),
    (0x1A63, 0x1A64, CursorCategory::MarkSpacing),
    (0x1A65, 0x1A6C, CursorCategory::MarkNonspacing),
    (0x1A6D, 0x1A72, CursorCategory::MarkSpacing),
    (0x1A73, 0x1A7C, CursorCategory::MarkNonspacing),
    (0x1A7F, 0x1A7F, CursorCategory::MarkNonspacing),
    (0x1A80, 0x1A89, CursorCategory::Other),
    (0x1A90, 0x1A99, CursorCategory::Other),
    (0x1AA0, 0x1AA6, CursorCategory::PunctuationOther),
    (0x1AA7, 0x1AA7, CursorCategory::LetterModifier),
    (0x1AA8, 0x1AAD, CursorCategory::PunctuationOther),
    (0x1AB0, 0x1ABD, CursorCategory::MarkNonspacing),
    (0x1ABE, 0x1ABE, CursorCategory::MarkEnclosing),
    (0x1ABF, 0x1ACE, CursorCategory::MarkNonspacing),
    (0x1B00, 0x1B03, CursorCategory::MarkNonspacing),
    (0x1B04, 0x1B04, CursorCategory::MarkSpacing),
    (0x1B05, 0x1B33, CursorCategory::LetterOther),
    (0x1B34, 0x1B34, CursorCategory::MarkNonspacing),
    (0x1B35, 0x1B35, CursorCategory::MarkSpacing),
    (0x1B36, 0x1B3A, CursorCategory::MarkNonspacing),
    (0x1B3B, 0x1B3B, CursorCategory::MarkSpacing),
    (0x1B3C, 0x1B3C, CursorCategory::MarkNonspacing),
    (0x1B3D, 0x1B41, CursorCategory::MarkSpacing),
    (0x1B42, 0x1B42, CursorCategory::MarkNonspacing),
    (0x1B43, 0x1B44, CursorCategory::MarkSpacing),
    (0x1B45, 0x1B4C, CursorCategory::LetterOther),
    (0x1B4E, 0x1B4F, CursorCategory::PunctuationOther),
    (0x1B50, 0x1B59, CursorCategory::Other),
    (0x1B5A, 0x1B60, CursorCategory::PunctuationOther),
    (0x1B61, 0x1B6A, CursorCategory::SymbolOther),
    (0x1B6B, 0x1B73, CursorCategory::MarkNonspacing),
    (0x1B74, 0x1B7C, CursorCategory::SymbolOther),
    (0x1B7D, 0x1B7F, CursorCategory::PunctuationOther),
    (0x1B80, 0x1B81, CursorCategory::MarkNonspacing),
    (0x1B82, 0x1B82, CursorCategory::MarkSpacing),
    (0x1B83, 0x1BA0, CursorCategory::LetterOther),
    (0x1BA1, 0x1BA1, CursorCategory::MarkSpacing),
    (0x1BA2, 0x1BA5, CursorCategory::MarkNonspacing),
    (0x1BA6, 0x1BA7, CursorCategory::MarkSpacing),
    (0x1BA8, 0x1BA9, CursorCategory::MarkNonspacing),
    (0x1BAA, 0x1BAA, CursorCategory::MarkSpacing),
    (0x1BAB, 0x1BAD, CursorCategory::MarkNonspacing),
    (0x1BAE, 0x1BAF, CursorCategory::LetterOther),
    (0x1BB0, 0x1BB9, CursorCategory::Other),
    (0x1BBA, 0x1BE5, CursorCategory::LetterOther),
    (0x1BE6, 0x1BE6, CursorCategory::MarkNonspacing),
    (0x1BE7, 0x1BE7, CursorCategory::MarkSpacing),
    (0x1BE8, 0x1BE9, CursorCategory::MarkNonspacing),
    (0x1BEA, 0x1BEC, CursorCategory::MarkSpacing),
    (0x1BED, 0x1BED, CursorCategory::MarkNonspacing),
    (0x1BEE, 0x1BEE, CursorCategory::MarkSpacing),
    (0x1BEF, 0x1BF1, CursorCategory::MarkNonspacing),
    (0x1BF2, 0x1BF3, CursorCategory::MarkSpacing),
    (0x1BFC, 0x1BFF, CursorCategory::PunctuationOther),
    (0x1C00, 0x1C23, CursorCategory::LetterOther),
    (0x1C24, 0x1C2B, CursorCategory::MarkSpacing),
    (0x1C2C, 0x1C33, CursorCategory::MarkNonspacing),
    (0x1C34, 0x1C35, CursorCategory::MarkSpacing),
    (0x1C36, 0x1C37, CursorCategory::MarkNonspacing),
    (0x1C3B, 0x1C3F, CursorCategory::PunctuationOther),
    (0x1C40, 0x1C49, CursorCategory::Other),
    (0x1C4D, 0x1C4F, CursorCategory::LetterOther),
    (0x1C50, 0x1C59, CursorCategory::Other),
    (0x1C5A, 0x1C77, CursorCategory::LetterOther),
    (0x1C78, 0x1C7D, CursorCategory::LetterModifier),
    (0x1C7E, 0x1C7F, CursorCategory::PunctuationOther),
    (0x1C80, 0x1C88, CursorCategory::LetterLower),
    (0x1C89, 0x1C89, CursorCategory::LetterUpper),
    (0x1C8A, 0x1C8A, CursorCategory::LetterLower),
    (0x1C90, 0x1CBA, CursorCategory::LetterUpper),
    (0x1CBD, 0x1CBF, CursorCategory::LetterUpper),
    (0x1CC0, 0x1CC7, CursorCategory::PunctuationOther),
    (0x1CD0, 0x1CD2, CursorCategory::MarkNonspacing),
    (0x1CD3, 0x1CD3, CursorCategory::PunctuationOther),
    (0x1CD4, 0x1CE0, CursorCategory::MarkNonspacing),
    (0x1CE1, 0x1CE1, CursorCategory::MarkSpacing),
    (0x1CE2, 0x1CE8, CursorCategory::MarkNonspacing),
    (0x1CE9, 0x1CEC, CursorCategory::LetterOther),
    (0x1CED, 0x1CED, CursorCategory::MarkNonspacing),
    (0x1CEE, 0x1CF3, CursorCategory::LetterOther),
    (0x1CF4, 0x1CF4, CursorCategory::MarkNonspacing),
    (0x1CF5, 0x1CF6, CursorCategory::LetterOther),
    (0x1CF7, 0x1CF7, CursorCategory::MarkSpacing),
    (0x1CF8, 0x1CF9, CursorCategory::MarkNonspacing),
    (0x1CFA, 0x1CFA, CursorCategory::LetterOther),
    (0x1D00, 0x1D2B, CursorCategory::LetterLower),
    (0x1D2C, 0x1D6A, CursorCategory::LetterModifier),
    (0x1D6B, 0x1D77, CursorCategory::LetterLower),
    (0x1D78, 0x1D78, CursorCategory::LetterModifier),
    (0x1D79, 0x1D9A, CursorCategory::LetterLower),
    (0x1D9B, 0x1DBF, CursorCategory::LetterModifier),
    (0x1DC0, 0x1DFF, CursorCategory::MarkNonspacing),
    (0x1E00, 0x1E00, CursorCategory::LetterUpper),
    (0x1E01, 0x1E01, CursorCategory::LetterLower),
    (0x1E02, 0x1E02, CursorCategory::LetterUpper),
    (0x1E03, 0x1E03, CursorCategory::LetterLower),
    (0x1E04, 0x1E04, CursorCategory::LetterUpper),
    (0x1E05, 0x1E05, CursorCategory::LetterLower),
    (0x1E06, 0x1E06, CursorCategory::LetterUpper),
    (0x1E07, 0x1E07, CursorCategory::LetterLower),
    (0x1E08, 0x1E08, CursorCategory::LetterUpper),
    (0x1E09, 0x1E09, CursorCategory::LetterLower),
    (0x1E0A, 0x1E0A, CursorCategory::LetterUpper),
    (0x1E0B, 0x1E0B, CursorCategory::LetterLower),
    (0x1E0C, 0x1E0C, CursorCategory::LetterUpper),
    (0x1E0D, 0x1E0D, CursorCategory::LetterLower),
    (0x1E0E, 0x1E0E, CursorCategory::LetterUpper),
    (0x1E0F, 0x1E0F, CursorCategory::LetterLower),
    (0x1E10, 0x1E10, CursorCategory::LetterUpper),
    (0x1E11, 0x1E11, CursorCategory::LetterLower),
    (0x1E12, 0x1E12, CursorCategory::LetterUpper),
    (0x1E13, 0x1E13, CursorCategory::LetterLower),
    (0x1E14, 0x1E14, CursorCategory::LetterUpper),
    (0x1E15, 0x1E15, CursorCategory::LetterLower),
    (0x1E16, 0x1E16, CursorCategory::LetterUpper),
    (0x1E17, 0x1E17, CursorCategory::LetterLower),
    (0x1E18, 0x1E18, CursorCategory::LetterUpper),
    (0x1E19, 0x1E19, CursorCategory::LetterLower),
    (0x1E1A, 0x1E1A, CursorCategory::LetterUpper),
    (0x1E1B, 0x1E1B, CursorCategory::LetterLower),
    (0x1E1C, 0x1E1C, CursorCategory::LetterUpper),
    (0x1E1D, 0x1E1D, CursorCategory::LetterLower),
    (0x1E1E, 0x1E1E, CursorCategory::LetterUpper),
    (0x1E1F, 0x1E1F, CursorCategory::LetterLower),
    (0x1E20, 0x1E20, CursorCategory::LetterUpper),
    (0x1E21, 0x1E21, CursorCategory::LetterLower),
    (0x1E22, 0x1E22, CursorCategory::LetterUpper),
    (0x1E23, 0x1E23, CursorCategory::LetterLower),
    (0x1E24, 0x1E24, CursorCategory::LetterUpper),
    (0x1E25, 0x1E25, CursorCategory::LetterLower),
    (0x1E26, 0x1E26, CursorCategory::LetterUpper),
    (0x1E27, 0x1E27, CursorCategory::LetterLower),
    (0x1E28, 0x1E28, CursorCategory::LetterUpper),
    (0x1E29, 0x1E29, CursorCategory::LetterLower),
    (0x1E2A, 0x1E2A, CursorCategory::LetterUpper),
    (0x1E2B, 0x1E2B, CursorCategory::LetterLower),
    (0x1E2C, 0x1E2C, CursorCategory::LetterUpper),
    (0x1E2D, 0x1E2D, CursorCategory::LetterLower),
    (0x1E2E, 0x1E2E, CursorCategory::LetterUpper),
    (0x1E2F, 0x1E2F, CursorCategory::LetterLower),
    (0x1E30, 0x1E30, CursorCategory::LetterUpper),
    (0x1E31, 0x1E31, CursorCategory::LetterLower),
    (0x1E32, 0x1E32, CursorCategory::LetterUpper),
    (0x1E33, 0x1E33, CursorCategory::LetterLower),
    (0x1E34, 0x1E34, CursorCategory::LetterUpper),
    (0x1E35, 0x1E35, CursorCategory::LetterLower),
    (0x1E36, 0x1E36, CursorCategory::LetterUpper),
    (0x1E37, 0x1E37, CursorCategory::LetterLower),
    (0x1E38, 0x1E38, CursorCategory::LetterUpper),
    (0x1E39, 0x1E39, CursorCategory::LetterLower),
    (0x1E3A, 0x1E3A, CursorCategory::LetterUpper),
    (0x1E3B, 0x1E3B, CursorCategory::LetterLower),
    (0x1E3C, 0x1E3C, CursorCategory::LetterUpper),
    (0x1E3D, 0x1E3D, CursorCategory::LetterLower),
    (0x1E3E, 0x1E3E, CursorCategory::LetterUpper),
    (0x1E3F, 0x1E3F, CursorCategory::LetterLower),
    (0x1E40, 0x1E40, CursorCategory::LetterUpper),
    (0x1E41, 0x1E41, CursorCategory::LetterLower),
    (0x1E42, 0x1E42, CursorCategory::LetterUpper),
    (0x1E43, 0x1E43, CursorCategory::LetterLower),
    (0x1E44, 0x1E44, CursorCategory::LetterUpper),
    (0x1E45, 0x1E45, CursorCategory::LetterLower),
    (0x1E46, 0x1E46, CursorCategory::LetterUpper),
    (0x1E47, 0x1E47, CursorCategory::LetterLower),
    (0x1E48, 0x1E48, CursorCategory::LetterUpper),
    (0x1E49, 0x1E49, CursorCategory::LetterLower),
    (0x1E4A, 0x1E4A, CursorCategory::LetterUpper),
    (0x1E4B, 0x1E4B, CursorCategory::LetterLower),
    (0x1E4C, 0x1E4C, CursorCategory::LetterUpper),
    (0x1E4D, 0x1E4D, CursorCategory::LetterLower),
    (0x1E4E, 0x1E4E, CursorCategory::LetterUpper),
    (0x1E4F, 0x1E4F, CursorCategory::LetterLower),
    (0x1E50, 0x1E50, CursorCategory::LetterUpper),
    (0x1E51, 0x1E51, CursorCategory::LetterLower),
    (0x1E52, 0x1E52, CursorCategory::LetterUpper),
    (0x1E53, 0x1E53, CursorCategory::LetterLower),
    (0x1E54, 0x1E54, CursorCategory::LetterUpper),
    (0x1E55, 0x1E55, CursorCategory::LetterLower),
    (0x1E56, 0x1E56, CursorCategory::LetterUpper),
    (0x1E57, 0x1E57, CursorCategory::LetterLower),
    (0x1E58, 0x1E58, CursorCategory::LetterUpper),
    (0x1E59, 0x1E59, CursorCategory::LetterLower),
    (0x1E5A, 0x1E5A, CursorCategory::LetterUpper),
    (0x1E5B, 0x1E5B, CursorCategory::LetterLower),
    (0x1E5C, 0x1E5C, CursorCategory::LetterUpper),
    (0x1E5D, 0x1E5D, CursorCategory::LetterLower),
    (0x1E5E, 0x1E5E, CursorCategory::LetterUpper),
    (0x1E5F, 0x1E5F, CursorCategory::LetterLower),
    (0x1E60, 0x1E60, CursorCategory::LetterUpper),
    (0x1E61, 0x1E61, CursorCategory::LetterLower),
    (0x1E62, 0x1E62, CursorCategory::LetterUpper),
    (0x1E63, 0x1E63, CursorCategory::LetterLower),
    (0x1E64, 0x1E64, CursorCategory::LetterUpper),
    (0x1E65, 0x1E65, CursorCategory::LetterLower),
    (0x1E66, 0x1E66, CursorCategory::LetterUpper),
    (0x1E67, 0x1E67, CursorCategory::LetterLower),
    (0x1E68, 0x1E68, CursorCategory::LetterUpper),
    (0x1E69, 0x1E69, CursorCategory::LetterLower),
    (0x1E6A, 0x1E6A, CursorCategory::LetterUpper),
    (0x1E6B, 0x1E6B, CursorCategory::LetterLower),
    (0x1E6C, 0x1E6C, CursorCategory::LetterUpper),
    (0x1E6D, 0x1E6D, CursorCategory::LetterLower),
    (0x1E6E, 0x1E6E, CursorCategory::LetterUpper),
    (0x1E6F, 0x1E6F, CursorCategory::LetterLower),
    (0x1E70, 0x1E70, CursorCategory::LetterUpper),
    (0x1E71, 0x1E71, CursorCategory::LetterLower),
    (0x1E72, 0x1E72, CursorCategory::LetterUpper),
    (0x1E73, 0x1E73, CursorCategory::LetterLower),
    (0x1E74, 0x1E74, CursorCategory::LetterUpper),
    (0x1E75, 0x1E75, CursorCategory::LetterLower),
    (0x1E76, 0x1E76, CursorCategory::LetterUpper),
    (0x1E77, 0x1E77, CursorCategory::LetterLower),
    (0x1E78, 0x1E78, CursorCategory::LetterUpper),
    (0x1E79, 0x1E79, CursorCategory::LetterLower),
    (0x1E7A, 0x1E7A, CursorCategory::LetterUpper),
    (0x1E7B, 0x1E7B, CursorCategory::LetterLower),
    (0x1E7C, 0x1E7C, CursorCategory::LetterUpper),
    (0x1E7D, 0x1E7D, CursorCategory::LetterLower),
    (0x1E7E, 0x1E7E, CursorCategory::LetterUpper),
    (0x1E7F, 0x1E7F, CursorCategory::LetterLower),
    (0x1E80, 0x1E80, CursorCategory::LetterUpper),
    (0x1E81, 0x1E81, CursorCategory::LetterLower),
    (0x1E82, 0x1E82, CursorCategory::LetterUpper),
    (0x1E83, 0x1E83, CursorCategory::LetterLower),
    (0x1E84, 0x1E84, CursorCategory::LetterUpper),
    (0x1E85, 0x1E85, CursorCategory::LetterLower),
    (0x1E86, 0x1E86, CursorCategory::LetterUpper),
    (0x1E87, 0x1E87, CursorCategory::LetterLower),
    (0x1E88, 0x1E88, CursorCategory::LetterUpper),
    (0x1E89, 0x1E89, CursorCategory::LetterLower),
    (0x1E8A, 0x1E8A, CursorCategory::LetterUpper),
    (0x1E8B, 0x1E8B, CursorCategory::LetterLower),
    (0x1E8C, 0x1E8C, CursorCategory::LetterUpper),
    (0x1E8D, 0x1E8D, CursorCategory::LetterLower),
    (0x1E8E, 0x1E8E, CursorCategory::LetterUpper),
    (0x1E8F, 0x1E8F, CursorCategory::LetterLower),
    (0x1E90, 0x1E90, CursorCategory::LetterUpper),
    (0x1E91, 0x1E91, CursorCategory::LetterLower),
    (0x1E92, 0x1E92, CursorCategory::LetterUpper),
    (0x1E93, 0x1E93, CursorCategory::LetterLower),
    (0x1E94, 0x1E94, CursorCategory::LetterUpper),
    (0x1E95, 0x1E9D, CursorCategory::LetterLower),
    (0x1E9E, 0x1E9E, CursorCategory::LetterUpper),
    (0x1E9F, 0x1E9F, CursorCategory::LetterLower),
    (0x1EA0, 0x1EA0, CursorCategory::LetterUpper),
    (0x1EA1, 0x1EA1, CursorCategory::LetterLower),
    (0x1EA2, 0x1EA2, CursorCategory::LetterUpper),
    (0x1EA3, 0x1EA3, CursorCategory::LetterLower),
    (0x1EA4, 0x1EA4, CursorCategory::LetterUpper),
    (0x1EA5, 0x1EA5, CursorCategory::LetterLower),
    (0x1EA6, 0x1EA6, CursorCategory::LetterUpper),
    (0x1EA7, 0x1EA7, CursorCategory::LetterLower),
    (0x1EA8, 0x1EA8, CursorCategory::LetterUpper),
    (0x1EA9, 0x1EA9, CursorCategory::LetterLower),
    (0x1EAA, 0x1EAA, CursorCategory::LetterUpper),
    (0x1EAB, 0x1EAB, CursorCategory::LetterLower),
    (0x1EAC, 0x1EAC, CursorCategory::LetterUpper),
    (0x1EAD, 0x1EAD, CursorCategory::LetterLower),
    (0x1EAE, 0x1EAE, CursorCategory::LetterUpper),
    (0x1EAF, 0x1EAF, CursorCategory::LetterLower),
    (0x1EB0, 0x1EB0, CursorCategory::LetterUpper),
    (0x1EB1, 0x1EB1, CursorCategory::LetterLower),
    (0x1EB2, 0x1EB2, CursorCategory::LetterUpper),
    (0x1EB3, 0x1EB3, CursorCategory::LetterLower),
    (0x1EB4, 0x1EB4, CursorCategory::LetterUpper),
    (0x1EB5, 0x1EB5, CursorCategory::LetterLower),
    (0x1EB6, 0x1EB6, CursorCategory::LetterUpper),
    (0x1EB7, 0x1EB7, CursorCategory::LetterLower),
    (0x1EB8, 0x1EB8, CursorCategory::LetterUpper),
    (0x1EB9, 0x1EB9, CursorCategory::LetterLower),
    (0x1EBA, 0x1EBA, CursorCategory::LetterUpper),
    (0x1EBB, 0x1EBB, CursorCategory::LetterLower),
    (0x1EBC, 0x1EBC, CursorCategory::LetterUpper),
    (0x1EBD, 0x1EBD, CursorCategory::LetterLower),
    (0x1EBE, 0x1EBE, CursorCategory::LetterUpper),
    (0x1EBF, 0x1EBF, CursorCategory::LetterLower),
    (0x1EC0, 0x1EC0, CursorCategory::LetterUpper),
    (0x1EC1, 0x1EC1, CursorCategory::LetterLower),
    (0x1EC2, 0x1EC2, CursorCategory::LetterUpper),
    (0x1EC3, 0x1EC3, CursorCategory::LetterLower),
    (0x1EC4, 0x1EC4, CursorCategory::LetterUpper),
    (0x1EC5, 0x1EC5, CursorCategory::LetterLower),
    (0x1EC6, 0x1EC6, CursorCategory::LetterUpper),
    (0x1EC7, 0x1EC7, CursorCategory::LetterLower),
    (0x1EC8, 0x1EC8, CursorCategory::LetterUpper),
    (0x1EC9, 0x1EC9, CursorCategory::LetterLower),
    (0x1ECA, 0x1ECA, CursorCategory::LetterUpper),
    (0x1ECB, 0x1ECB, CursorCategory::LetterLower),
    (0x1ECC, 0x1ECC, CursorCategory::LetterUpper),
    (0x1ECD, 0x1ECD, CursorCategory::LetterLower),
    (0x1ECE, 0x1ECE, CursorCategory::LetterUpper),
    (0x1ECF, 0x1ECF, CursorCategory::LetterLower),
    (0x1ED0, 0x1ED0, CursorCategory::LetterUpper),
    (0x1ED1, 0x1ED1, CursorCategory::LetterLower),
    (0x1ED2, 0x1ED2, CursorCategory::LetterUpper),
    (0x1ED3, 0x1ED3, CursorCategory::LetterLower),
    (0x1ED4, 0x1ED4, CursorCategory::LetterUpper),
    (0x1ED5, 0x1ED5, CursorCategory::LetterLower),
    (0x1ED6, 0x1ED6, CursorCategory::LetterUpper),
    (0x1ED7, 0x1ED7, CursorCategory::LetterLower),
    (0x1ED8, 0x1ED8, CursorCategory::LetterUpper),
    (0x1ED9, 0x1ED9, CursorCategory::LetterLower),
    (0x1EDA, 0x1EDA, CursorCategory::LetterUpper),
    (0x1EDB, 0x1EDB, CursorCategory::LetterLower),
    (0x1EDC, 0x1EDC, CursorCategory::LetterUpper),
    (0x1EDD, 0x1EDD, CursorCategory::LetterLower),
    (0x1EDE, 0x1EDE, CursorCategory::LetterUpper),
    (0x1EDF, 0x1EDF, CursorCategory::LetterLower),
    (0x1EE0, 0x1EE0, CursorCategory::LetterUpper),
    (0x1EE1, 0x1EE1, CursorCategory::LetterLower),
    (0x1EE2, 0x1EE2, CursorCategory::LetterUpper),
    (0x1EE3, 0x1EE3, CursorCategory::LetterLower),
    (0x1EE4, 0x1EE4, CursorCategory::LetterUpper),
    (0x1EE5, 0x1EE5, CursorCategory::LetterLower),
    (0x1EE6, 0x1EE6, CursorCategory::LetterUpper),
    (0x1EE7, 0x1EE7, CursorCategory::LetterLower),
    (0x1EE8, 0x1EE8, CursorCategory::LetterUpper),
    (0x1EE9, 0x1EE9, CursorCategory::LetterLower),
    (0x1EEA, 0x1EEA, CursorCategory::LetterUpper),
    (0x1EEB, 0x1EEB, CursorCategory::LetterLower),
    (0x1EEC, 0x1EEC, CursorCategory::LetterUpper),
    (0x1EED, 0x1EED, CursorCategory::LetterLower),
    (0x1EEE, 0x1EEE, CursorCategory::LetterUpper),
    (0x1EEF, 0x1EEF, CursorCategory::LetterLower),
    (0x1EF0, 0x1EF0, CursorCategory::LetterUpper),
    (0x1EF1, 0x1EF1, CursorCategory::LetterLower),
    (0x1EF2, 0x1EF2, CursorCategory::LetterUpper),
    (0x1EF3, 0x1EF3, CursorCategory::LetterLower),
    (0x1EF4, 0x1EF4, CursorCategory::LetterUpper),
    (0x1EF5, 0x1EF5, CursorCategory::LetterLower),
    (0x1EF6, 0x1EF6, CursorCategory::LetterUpper),
    (0x1EF7, 0x1EF7, CursorCategory::LetterLower),
    (0x1EF8, 0x1EF8, CursorCategory::LetterUpper),
    (0x1EF9, 0x1EF9, CursorCategory::LetterLower),
    (0x1EFA, 0x1EFA, CursorCategory::LetterUpper),
    (0x1EFB, 0x1EFB, CursorCategory::LetterLower),
    (0x1EFC, 0x1EFC, CursorCategory::LetterUpper),
    (0x1EFD, 0x1EFD, CursorCategory::LetterLower),
    (0x1EFE, 0x1EFE, CursorCategory::LetterUpper),
    (0x1EFF, 0x1F07, CursorCategory::LetterLower),
    (0x1F08, 0x1F0F, CursorCategory::LetterUpper),
    (0x1F10, 0x1F15, CursorCategory::LetterLower),
    (0x1F18, 0x1F1D, CursorCategory::LetterUpper),
    (0x1F20, 0x1F27, CursorCategory::LetterLower),
    (0x1F28, 0x1F2F, CursorCategory::LetterUpper),
    (0x1F30, 0x1F37, CursorCategory::LetterLower),
    (0x1F38, 0x1F3F, CursorCategory::LetterUpper),
    (0x1F40, 0x1F45, CursorCategory::LetterLower),
    (0x1F48, 0x1F4D, CursorCategory::LetterUpper),
    (0x1F50, 0x1F57, CursorCategory::LetterLower),
    (0x1F59, 0x1F59, CursorCategory::LetterUpper),
    (0x1F5B, 0x1F5B, CursorCategory::LetterUpper),
    (0x1F5D, 0x1F5D, CursorCategory::LetterUpper),
    (0x1F5F, 0x1F5F, CursorCategory::LetterUpper),
    (0x1F60, 0x1F67, CursorCategory::LetterLower),
    (0x1F68, 0x1F6F, CursorCategory::LetterUpper),
    (0x1F70, 0x1F7D, CursorCategory::LetterLower),
    (0x1F80, 0x1F87, CursorCategory::LetterLower),
    (0x1F88, 0x1F8F, CursorCategory::LetterTitle),
    (0x1F90, 0x1F97, CursorCategory::LetterLower),
    (0x1F98, 0x1F9F, CursorCategory::LetterTitle),
    (0x1FA0, 0x1FA7, CursorCategory::LetterLower),
    (0x1FA8, 0x1FAF, CursorCategory::LetterTitle),
    (0x1FB0, 0x1FB4, CursorCategory::LetterLower),
    (0x1FB6, 0x1FB7, CursorCategory::LetterLower),
    (0x1FB8, 0x1FBB, CursorCategory::LetterUpper),
    (0x1FBC, 0x1FBC, CursorCategory::LetterTitle),
    (0x1FBD, 0x1FBD, CursorCategory::SymbolModifier),
    (0x1FBE, 0x1FBE, CursorCategory::LetterLower),
    (0x1FBF, 0x1FC1, CursorCategory::SymbolModifier),
    (0x1FC2, 0x1FC4, CursorCategory::LetterLower),
    (0x1FC6, 0x1FC7, CursorCategory::LetterLower),
    (0x1FC8, 0x1FCB, CursorCategory::LetterUpper),
    (0x1FCC, 0x1FCC, CursorCategory::LetterTitle),
    (0x1FCD, 0x1FCF, CursorCategory::SymbolModifier),
    (0x1FD0, 0x1FD3, CursorCategory::LetterLower),
    (0x1FD6, 0x1FD7, CursorCategory::LetterLower),
    (0x1FD8, 0x1FDB, CursorCategory::LetterUpper),
    (0x1FDD, 0x1FDF, CursorCategory::SymbolModifier),
    (0x1FE0, 0x1FE7, CursorCategory::LetterLower),
    (0x1FE8, 0x1FEC, CursorCategory::LetterUpper),
    (0x1FED, 0x1FEF, CursorCategory::SymbolModifier),
    (0x1FF2, 0x1FF4, CursorCategory::LetterLower),
    (0x1FF6, 0x1FF7, CursorCategory::LetterLower),
    (0x1FF8, 0x1FFB, CursorCategory::LetterUpper),
    (0x1FFC, 0x1FFC, CursorCategory::LetterTitle),
    (0x1FFD, 0x1FFE, CursorCategory::SymbolModifier),
    (0x2000, 0x200A, CursorCategory::SpaceSeparator),
    (0x200B, 0x200F, CursorCategory::Format),
    (0x2010, 0x2015, CursorCategory::PunctuationDash),
    (0x2016, 0x2017, CursorCategory::PunctuationOther),
    (0x2018, 0x2018, CursorCategory::PunctuationInitial),
    (0x2019, 0x2019, CursorCategory::PunctuationFinal),
    (0x201A, 0x201A, CursorCategory::PunctuationOpen),
    (0x201B, 0x201C, CursorCategory::PunctuationInitial),
    (0x201D, 0x201D, CursorCategory::PunctuationFinal),
    (0x201E, 0x201E, CursorCategory::PunctuationOpen),
    (0x201F, 0x201F, CursorCategory::PunctuationInitial),
    (0x2020, 0x2027, CursorCategory::PunctuationOther),
    (0x2028, 0x2028, CursorCategory::LineSeparator),
    (0x2029, 0x2029, CursorCategory::ParagraphSeparator),
    (0x202A, 0x202E, CursorCategory::Format),
    (0x202F, 0x202F, CursorCategory::SpaceSeparator),
    (0x2030, 0x2038, CursorCategory::PunctuationOther),
    (0x2039, 0x2039, CursorCategory::PunctuationInitial),
    (0x203A, 0x203A, CursorCategory::PunctuationFinal),
    (0x203B, 0x203E, CursorCategory::PunctuationOther),
    (0x203F, 0x2040, CursorCategory::PunctuationConnector),
    (0x2041, 0x2043, CursorCategory::PunctuationOther),
    (0x2044, 0x2044, CursorCategory::Other),
    (0x2045, 0x2045, CursorCategory::PunctuationOpen),
    (0x2046, 0x2046, CursorCategory::PunctuationClose),
    (0x2047, 0x2051, CursorCategory::PunctuationOther),
    (0x2052, 0x2052, CursorCategory::Other),
    (0x2053, 0x2053, CursorCategory::PunctuationOther),
    (0x2054, 0x2054, CursorCategory::PunctuationConnector),
    (0x2055, 0x205E, CursorCategory::PunctuationOther),
    (0x205F, 0x205F, CursorCategory::SpaceSeparator),
    (0x2060, 0x2064, CursorCategory::Format),
    (0x2066, 0x206F, CursorCategory::Format),
    (0x2070, 0x2070, CursorCategory::Other),
    (0x2071, 0x2071, CursorCategory::LetterModifier),
    (0x2074, 0x207C, CursorCategory::Other),
    (0x207D, 0x207D, CursorCategory::PunctuationOpen),
    (0x207E, 0x207E, CursorCategory::PunctuationClose),
    (0x207F, 0x207F, CursorCategory::LetterModifier),
    (0x2080, 0x208C, CursorCategory::Other),
    (0x208D, 0x208D, CursorCategory::PunctuationOpen),
    (0x208E, 0x208E, CursorCategory::PunctuationClose),
    (0x2090, 0x209C, CursorCategory::LetterModifier),
    (0x20A0, 0x20C0, CursorCategory::Other),
    (0x20D0, 0x20DC, CursorCategory::MarkNonspacing),
    (0x20DD, 0x20E0, CursorCategory::MarkEnclosing),
    (0x20E1, 0x20E1, CursorCategory::MarkNonspacing),
    (0x20E2, 0x20E4, CursorCategory::MarkEnclosing),
    (0x20E5, 0x20F0, CursorCategory::MarkNonspacing),
    (0x2100, 0x2101, CursorCategory::SymbolOther),
    (0x2102, 0x2102, CursorCategory::LetterUpper),
    (0x2103, 0x2106, CursorCategory::SymbolOther),
    (0x2107, 0x2107, CursorCategory::LetterUpper),
    (0x2108, 0x2109, CursorCategory::SymbolOther),
    (0x210A, 0x210A, CursorCategory::LetterLower),
    (0x210B, 0x210D, CursorCategory::LetterUpper),
    (0x210E, 0x210F, CursorCategory::LetterLower),
    (0x2110, 0x2112, CursorCategory::LetterUpper),
    (0x2113, 0x2113, CursorCategory::LetterLower),
    (0x2114, 0x2114, CursorCategory::SymbolOther),
    (0x2115, 0x2115, CursorCategory::LetterUpper),
    (0x2116, 0x2117, CursorCategory::SymbolOther),
    (0x2118, 0x2118, CursorCategory::Other),
    (0x2119, 0x211D, CursorCategory::LetterUpper),
    (0x211E, 0x2123, CursorCategory::SymbolOther),
    (0x2124, 0x2124, CursorCategory::LetterUpper),
    (0x2125, 0x2125, CursorCategory::SymbolOther),
    (0x2126, 0x2126, CursorCategory::LetterUpper),
    (0x2127, 0x2127, CursorCategory::SymbolOther),
    (0x2128, 0x2128, CursorCategory::LetterUpper),
    (0x2129, 0x2129, CursorCategory::SymbolOther),
    (0x212A, 0x212D, CursorCategory::LetterUpper),
    (0x212E, 0x212E, CursorCategory::SymbolOther),
    (0x212F, 0x212F, CursorCategory::LetterLower),
    (0x2130, 0x2133, CursorCategory::LetterUpper),
    (0x2134, 0x2134, CursorCategory::LetterLower),
    (0x2135, 0x2138, CursorCategory::LetterOther),
    (0x2139, 0x2139, CursorCategory::LetterLower),
    (0x213A, 0x213B, CursorCategory::SymbolOther),
    (0x213C, 0x213D, CursorCategory::LetterLower),
    (0x213E, 0x213F, CursorCategory::LetterUpper),
    (0x2140, 0x2144, CursorCategory::Other),
    (0x2145, 0x2145, CursorCategory::LetterUpper),
    (0x2146, 0x2149, CursorCategory::LetterLower),
    (0x214A, 0x214A, CursorCategory::SymbolOther),
    (0x214B, 0x214B, CursorCategory::Other),
    (0x214C, 0x214D, CursorCategory::SymbolOther),
    (0x214E, 0x214E, CursorCategory::LetterLower),
    (0x214F, 0x214F, CursorCategory::SymbolOther),
    (0x2150, 0x215F, CursorCategory::Other),
    (0x2160, 0x2182, CursorCategory::NumberLetter),
    (0x2183, 0x2183, CursorCategory::LetterUpper),
    (0x2184, 0x2184, CursorCategory::LetterLower),
    (0x2185, 0x2188, CursorCategory::NumberLetter),
    (0x2189, 0x2189, CursorCategory::Other),
    (0x218A, 0x218B, CursorCategory::SymbolOther),
    (0x2190, 0x2194, CursorCategory::Other),
    (0x2195, 0x2199, CursorCategory::SymbolOther),
    (0x219A, 0x219B, CursorCategory::Other),
    (0x219C, 0x219F, CursorCategory::SymbolOther),
    (0x21A0, 0x21A0, CursorCategory::Other),
    (0x21A1, 0x21A2, CursorCategory::SymbolOther),
    (0x21A3, 0x21A3, CursorCategory::Other),
    (0x21A4, 0x21A5, CursorCategory::SymbolOther),
    (0x21A6, 0x21A6, CursorCategory::Other),
    (0x21A7, 0x21AD, CursorCategory::SymbolOther),
    (0x21AE, 0x21AE, CursorCategory::Other),
    (0x21AF, 0x21CD, CursorCategory::SymbolOther),
    (0x21CE, 0x21CF, CursorCategory::Other),
    (0x21D0, 0x21D1, CursorCategory::SymbolOther),
    (0x21D2, 0x21D2, CursorCategory::Other),
    (0x21D3, 0x21D3, CursorCategory::SymbolOther),
    (0x21D4, 0x21D4, CursorCategory::Other),
    (0x21D5, 0x21F3, CursorCategory::SymbolOther),
    (0x21F4, 0x22FF, CursorCategory::Other),
    (0x2300, 0x2307, CursorCategory::SymbolOther),
    (0x2308, 0x2308, CursorCategory::PunctuationOpen),
    (0x2309, 0x2309, CursorCategory::PunctuationClose),
    (0x230A, 0x230A, CursorCategory::PunctuationOpen),
    (0x230B, 0x230B, CursorCategory::PunctuationClose),
    (0x230C, 0x231F, CursorCategory::SymbolOther),
    (0x2320, 0x2321, CursorCategory::Other),
    (0x2322, 0x2328, CursorCategory::SymbolOther),
    (0x2329, 0x2329, CursorCategory::PunctuationOpen),
    (0x232A, 0x232A, CursorCategory::PunctuationClose),
    (0x232B, 0x237B, CursorCategory::SymbolOther),
    (0x237C, 0x237C, CursorCategory::Other),
    (0x237D, 0x239A, CursorCategory::SymbolOther),
    (0x239B, 0x23B3, CursorCategory::Other),
    (0x23B4, 0x23DB, CursorCategory::SymbolOther),
    (0x23DC, 0x23E1, CursorCategory::Other),
    (0x23E2, 0x2429, CursorCategory::SymbolOther),
    (0x2440, 0x244A, CursorCategory::SymbolOther),
    (0x2460, 0x249B, CursorCategory::Other),
    (0x249C, 0x24E9, CursorCategory::SymbolOther),
    (0x24EA, 0x24FF, CursorCategory::Other),
    (0x2500, 0x25B6, CursorCategory::SymbolOther),
    (0x25B7, 0x25B7, CursorCategory::Other),
    (0x25B8, 0x25C0, CursorCategory::SymbolOther),
    (0x25C1, 0x25C1, CursorCategory::Other),
    (0x25C2, 0x25F7, CursorCategory::SymbolOther),
    (0x25F8, 0x25FF, CursorCategory::Other),
    (0x2600, 0x266E, CursorCategory::SymbolOther),
    (0x266F, 0x266F, CursorCategory::Other),
    (0x2670, 0x2767, CursorCategory::SymbolOther),
    (0x2768, 0x2768, CursorCategory::PunctuationOpen),
    (0x2769, 0x2769, CursorCategory::PunctuationClose),
    (0x276A, 0x276A, CursorCategory::PunctuationOpen),
    (0x276B, 0x276B, CursorCategory::PunctuationClose),
    (0x276C, 0x276C, CursorCategory::PunctuationOpen),
    (0x276D, 0x276D, CursorCategory::PunctuationClose),
    (0x276E, 0x276E, CursorCategory::PunctuationOpen),
    (0x276F, 0x276F, CursorCategory::PunctuationClose),
    (0x2770, 0x2770, CursorCategory::PunctuationOpen),
    (0x2771, 0x2771, CursorCategory::PunctuationClose),
    (0x2772, 0x2772, CursorCategory::PunctuationOpen),
    (0x2773, 0x2773, CursorCategory::PunctuationClose),
    (0x2774, 0x2774, CursorCategory::PunctuationOpen),
    (0x2775, 0x2775, CursorCategory::PunctuationClose),
    (0x2776, 0x2793, CursorCategory::Other),
    (0x2794, 0x27BF, CursorCategory::SymbolOther),
    (0x27C0, 0x27C4, CursorCategory::Other),
    (0x27C5, 0x27C5, CursorCategory::PunctuationOpen),
    (0x27C6, 0x27C6, CursorCategory::PunctuationClose),
    (0x27C7, 0x27E5, CursorCategory::Other),
    (0x27E6, 0x27E6, CursorCategory::PunctuationOpen),
    (0x27E7, 0x27E7, CursorCategory::PunctuationClose),
    (0x27E8, 0x27E8, CursorCategory::PunctuationOpen),
    (0x27E9, 0x27E9, CursorCategory::PunctuationClose),
    (0x27EA, 0x27EA, CursorCategory::PunctuationOpen),
    (0x27EB, 0x27EB, CursorCategory::PunctuationClose),
    (0x27EC, 0x27EC, CursorCategory::PunctuationOpen),
    (0x27ED, 0x27ED, CursorCategory::PunctuationClose),
    (0x27EE, 0x27EE, CursorCategory::PunctuationOpen),
    (0x27EF, 0x27EF, CursorCategory::PunctuationClose),
    (0x27F0, 0x27FF, CursorCategory::Other),
    (0x2800, 0x28FF, CursorCategory::SymbolOther),
    (0x2900, 0x2982, CursorCategory::Other),
    (0x2983, 0x2983, CursorCategory::PunctuationOpen),
    (0x2984, 0x2984, CursorCategory::PunctuationClose),
    (0x2985, 0x2985, CursorCategory::PunctuationOpen),
    (0x2986, 0x2986, CursorCategory::PunctuationClose),
    (0x2987, 0x2987, CursorCategory::PunctuationOpen),
    (0x2988, 0x2988, CursorCategory::PunctuationClose),
    (0x2989, 0x2989, CursorCategory::PunctuationOpen),
    (0x298A, 0x298A, CursorCategory::PunctuationClose),
    (0x298B, 0x298B, CursorCategory::PunctuationOpen),
    (0x298C, 0x298C, CursorCategory::PunctuationClose),
    (0x298D, 0x298D, CursorCategory::PunctuationOpen),
    (0x298E, 0x298E, CursorCategory::PunctuationClose),
    (0x298F, 0x298F, CursorCategory::PunctuationOpen),
    (0x2990, 0x2990, CursorCategory::PunctuationClose),
    (0x2991, 0x2991, CursorCategory::PunctuationOpen),
    (0x2992, 0x2992, CursorCategory::PunctuationClose),
    (0x2993, 0x2993, CursorCategory::PunctuationOpen),
    (0x2994, 0x2994, CursorCategory::PunctuationClose),
    (0x2995, 0x2995, CursorCategory::PunctuationOpen),
    (0x2996, 0x2996, CursorCategory::PunctuationClose),
    (0x2997, 0x2997, CursorCategory::PunctuationOpen),
    (0x2998, 0x2998, CursorCategory::PunctuationClose),
    (0x2999, 0x29D7, CursorCategory::Other),
    (0x29D8, 0x29D8, CursorCategory::PunctuationOpen),
    (0x29D9, 0x29D9, CursorCategory::PunctuationClose),
    (0x29DA, 0x29DA, CursorCategory::PunctuationOpen),
    (0x29DB, 0x29DB, CursorCategory::PunctuationClose),
    (0x29DC, 0x29FB, CursorCategory::Other),
    (0x29FC, 0x29FC, CursorCategory::PunctuationOpen),
    (0x29FD, 0x29FD, CursorCategory::PunctuationClose),
    (0x29FE, 0x2AFF, CursorCategory::Other),
    (0x2B00, 0x2B2F, CursorCategory::SymbolOther),
    (0x2B30, 0x2B44, CursorCategory::Other),
    (0x2B45, 0x2B46, CursorCategory::SymbolOther),
    (0x2B47, 0x2B4C, CursorCategory::Other),
    (0x2B4D, 0x2B73, CursorCategory::SymbolOther),
    (0x2B76, 0x2B95, CursorCategory::SymbolOther),
    (0x2B97, 0x2BFF, CursorCategory::SymbolOther),
    (0x2C00, 0x2C2F, CursorCategory::LetterUpper),
    (0x2C30, 0x2C5F, CursorCategory::LetterLower),
    (0x2C60, 0x2C60, CursorCategory::LetterUpper),
    (0x2C61, 0x2C61, CursorCategory::LetterLower),
    (0x2C62, 0x2C64, CursorCategory::LetterUpper),
    (0x2C65, 0x2C66, CursorCategory::LetterLower),
    (0x2C67, 0x2C67, CursorCategory::LetterUpper),
    (0x2C68, 0x2C68, CursorCategory::LetterLower),
    (0x2C69, 0x2C69, CursorCategory::LetterUpper),
    (0x2C6A, 0x2C6A, CursorCategory::LetterLower),
    (0x2C6B, 0x2C6B, CursorCategory::LetterUpper),
    (0x2C6C, 0x2C6C, CursorCategory::LetterLower),
    (0x2C6D, 0x2C70, CursorCategory::LetterUpper),
    (0x2C71, 0x2C71, CursorCategory::LetterLower),
    (0x2C72, 0x2C72, CursorCategory::LetterUpper),
    (0x2C73, 0x2C74, CursorCategory::LetterLower),
    (0x2C75, 0x2C75, CursorCategory::LetterUpper),
    (0x2C76, 0x2C7B, CursorCategory::LetterLower),
    (0x2C7C, 0x2C7D, CursorCategory::LetterModifier),
    (0x2C7E, 0x2C80, CursorCategory::LetterUpper),
    (0x2C81, 0x2C81, CursorCategory::LetterLower),
    (0x2C82, 0x2C82, CursorCategory::LetterUpper),
    (0x2C83, 0x2C83, CursorCategory::LetterLower),
    (0x2C84, 0x2C84, CursorCategory::LetterUpper),
    (0x2C85, 0x2C85, CursorCategory::LetterLower),
    (0x2C86, 0x2C86, CursorCategory::LetterUpper),
    (0x2C87, 0x2C87, CursorCategory::LetterLower),
    (0x2C88, 0x2C88, CursorCategory::LetterUpper),
    (0x2C89, 0x2C89, CursorCategory::LetterLower),
    (0x2C8A, 0x2C8A, CursorCategory::LetterUpper),
    (0x2C8B, 0x2C8B, CursorCategory::LetterLower),
    (0x2C8C, 0x2C8C, CursorCategory::LetterUpper),
    (0x2C8D, 0x2C8D, CursorCategory::LetterLower),
    (0x2C8E, 0x2C8E, CursorCategory::LetterUpper),
    (0x2C8F, 0x2C8F, CursorCategory::LetterLower),
    (0x2C90, 0x2C90, CursorCategory::LetterUpper),
    (0x2C91, 0x2C91, CursorCategory::LetterLower),
    (0x2C92, 0x2C92, CursorCategory::LetterUpper),
    (0x2C93, 0x2C93, CursorCategory::LetterLower),
    (0x2C94, 0x2C94, CursorCategory::LetterUpper),
    (0x2C95, 0x2C95, CursorCategory::LetterLower),
    (0x2C96, 0x2C96, CursorCategory::LetterUpper),
    (0x2C97, 0x2C97, CursorCategory::LetterLower),
    (0x2C98, 0x2C98, CursorCategory::LetterUpper),
    (0x2C99, 0x2C99, CursorCategory::LetterLower),
    (0x2C9A, 0x2C9A, CursorCategory::LetterUpper),
    (0x2C9B, 0x2C9B, CursorCategory::LetterLower),
    (0x2C9C, 0x2C9C, CursorCategory::LetterUpper),
    (0x2C9D, 0x2C9D, CursorCategory::LetterLower),
    (0x2C9E, 0x2C9E, CursorCategory::LetterUpper),
    (0x2C9F, 0x2C9F, CursorCategory::LetterLower),
    (0x2CA0, 0x2CA0, CursorCategory::LetterUpper),
    (0x2CA1, 0x2CA1, CursorCategory::LetterLower),
    (0x2CA2, 0x2CA2, CursorCategory::LetterUpper),
    (0x2CA3, 0x2CA3, CursorCategory::LetterLower),
    (0x2CA4, 0x2CA4, CursorCategory::LetterUpper),
    (0x2CA5, 0x2CA5, CursorCategory::LetterLower),
    (0x2CA6, 0x2CA6, CursorCategory::LetterUpper),
    (0x2CA7, 0x2CA7, CursorCategory::LetterLower),
    (0x2CA8, 0x2CA8, CursorCategory::LetterUpper),
    (0x2CA9, 0x2CA9, CursorCategory::LetterLower),
    (0x2CAA, 0x2CAA, CursorCategory::LetterUpper),
    (0x2CAB, 0x2CAB, CursorCategory::LetterLower),
    (0x2CAC, 0x2CAC, CursorCategory::LetterUpper),
    (0x2CAD, 0x2CAD, CursorCategory::LetterLower),
    (0x2CAE, 0x2CAE, CursorCategory::LetterUpper),
    (0x2CAF, 0x2CAF, CursorCategory::LetterLower),
    (0x2CB0, 0x2CB0, CursorCategory::LetterUpper),
    (0x2CB1, 0x2CB1, CursorCategory::LetterLower),
    (0x2CB2, 0x2CB2, CursorCategory::LetterUpper),
    (0x2CB3, 0x2CB3, CursorCategory::LetterLower),
    (0x2CB4, 0x2CB4, CursorCategory::LetterUpper),
    (0x2CB5, 0x2CB5, CursorCategory::LetterLower),
    (0x2CB6, 0x2CB6, CursorCategory::LetterUpper),
    (0x2CB7, 0x2CB7, CursorCategory::LetterLower),
    (0x2CB8, 0x2CB8, CursorCategory::LetterUpper),
    (0x2CB9, 0x2CB9, CursorCategory::LetterLower),
    (0x2CBA, 0x2CBA, CursorCategory::LetterUpper),
    (0x2CBB, 0x2CBB, CursorCategory::LetterLower),
    (0x2CBC, 0x2CBC, CursorCategory::LetterUpper),
    (0x2CBD, 0x2CBD, CursorCategory::LetterLower),
    (0x2CBE, 0x2CBE, CursorCategory::LetterUpper),
    (0x2CBF, 0x2CBF, CursorCategory::LetterLower),
    (0x2CC0, 0x2CC0, CursorCategory::LetterUpper),
    (0x2CC1, 0x2CC1, CursorCategory::LetterLower),
    (0x2CC2, 0x2CC2, CursorCategory::LetterUpper),
    (0x2CC3, 0x2CC3, CursorCategory::LetterLower),
    (0x2CC4, 0x2CC4, CursorCategory::LetterUpper),
    (0x2CC5, 0x2CC5, CursorCategory::LetterLower),
    (0x2CC6, 0x2CC6, CursorCategory::LetterUpper),
    (0x2CC7, 0x2CC7, CursorCategory::LetterLower),
    (0x2CC8, 0x2CC8, CursorCategory::LetterUpper),
    (0x2CC9, 0x2CC9, CursorCategory::LetterLower),
    (0x2CCA, 0x2CCA, CursorCategory::LetterUpper),
    (0x2CCB, 0x2CCB, CursorCategory::LetterLower),
    (0x2CCC, 0x2CCC, CursorCategory::LetterUpper),
    (0x2CCD, 0x2CCD, CursorCategory::LetterLower),
    (0x2CCE, 0x2CCE, CursorCategory::LetterUpper),
    (0x2CCF, 0x2CCF, CursorCategory::LetterLower),
    (0x2CD0, 0x2CD0, CursorCategory::LetterUpper),
    (0x2CD1, 0x2CD1, CursorCategory::LetterLower),
    (0x2CD2, 0x2CD2, CursorCategory::LetterUpper),
    (0x2CD3, 0x2CD3, CursorCategory::LetterLower),
    (0x2CD4, 0x2CD4, CursorCategory::LetterUpper),
    (0x2CD5, 0x2CD5, CursorCategory::LetterLower),
    (0x2CD6, 0x2CD6, CursorCategory::LetterUpper),
    (0x2CD7, 0x2CD7, CursorCategory::LetterLower),
    (0x2CD8, 0x2CD8, CursorCategory::LetterUpper),
    (0x2CD9, 0x2CD9, CursorCategory::LetterLower),
    (0x2CDA, 0x2CDA, CursorCategory::LetterUpper),
    (0x2CDB, 0x2CDB, CursorCategory::LetterLower),
    (0x2CDC, 0x2CDC, CursorCategory::LetterUpper),
    (0x2CDD, 0x2CDD, CursorCategory::LetterLower),
    (0x2CDE, 0x2CDE, CursorCategory::LetterUpper),
    (0x2CDF, 0x2CDF, CursorCategory::LetterLower),
    (0x2CE0, 0x2CE0, CursorCategory::LetterUpper),
    (0x2CE1, 0x2CE1, CursorCategory::LetterLower),
    (0x2CE2, 0x2CE2, CursorCategory::LetterUpper),
    (0x2CE3, 0x2CE4, CursorCategory::LetterLower),
    (0x2CE5, 0x2CEA, CursorCategory::SymbolOther),
    (0x2CEB, 0x2CEB, CursorCategory::LetterUpper),
    (0x2CEC, 0x2CEC, CursorCategory::LetterLower),
    (0x2CED, 0x2CED, CursorCategory::LetterUpper),
    (0x2CEE, 0x2CEE, CursorCategory::LetterLower),
    (0x2CEF, 0x2CF1, CursorCategory::MarkNonspacing),
    (0x2CF2, 0x2CF2, CursorCategory::LetterUpper),
    (0x2CF3, 0x2CF3, CursorCategory::LetterLower),
    (0x2CF9, 0x2CFC, CursorCategory::PunctuationOther),
    (0x2CFD, 0x2CFD, CursorCategory::Other),
    (0x2CFE, 0x2CFF, CursorCategory::PunctuationOther),
    (0x2D00, 0x2D25, CursorCategory::LetterLower),
    (0x2D27, 0x2D27, CursorCategory::LetterLower),
    (0x2D2D, 0x2D2D, CursorCategory::LetterLower),
    (0x2D30, 0x2D67, CursorCategory::LetterOther),
    (0x2D6F, 0x2D6F, CursorCategory::LetterModifier),
    (0x2D70, 0x2D70, CursorCategory::PunctuationOther),
    (0x2D7F, 0x2D7F, CursorCategory::MarkNonspacing),
    (0x2D80, 0x2D96, CursorCategory::LetterOther),
    (0x2DA0, 0x2DA6, CursorCategory::LetterOther),
    (0x2DA8, 0x2DAE, CursorCategory::LetterOther),
    (0x2DB0, 0x2DB6, CursorCategory::LetterOther),
    (0x2DB8, 0x2DBE, CursorCategory::LetterOther),
    (0x2DC0, 0x2DC6, CursorCategory::LetterOther),
    (0x2DC8, 0x2DCE, CursorCategory::LetterOther),
    (0x2DD0, 0x2DD6, CursorCategory::LetterOther),
    (0x2DD8, 0x2DDE, CursorCategory::LetterOther),
    (0x2DE0, 0x2DFF, CursorCategory::MarkNonspacing),
    (0x2E00, 0x2E01, CursorCategory::PunctuationOther),
    (0x2E02, 0x2E02, CursorCategory::PunctuationInitial),
    (0x2E03, 0x2E03, CursorCategory::PunctuationFinal),
    (0x2E04, 0x2E04, CursorCategory::PunctuationInitial),
    (0x2E05, 0x2E05, CursorCategory::PunctuationFinal),
    (0x2E06, 0x2E08, CursorCategory::PunctuationOther),
    (0x2E09, 0x2E09, CursorCategory::PunctuationInitial),
    (0x2E0A, 0x2E0A, CursorCategory::PunctuationFinal),
    (0x2E0B, 0x2E0B, CursorCategory::PunctuationOther),
    (0x2E0C, 0x2E0C, CursorCategory::PunctuationInitial),
    (0x2E0D, 0x2E0D, CursorCategory::PunctuationFinal),
    (0x2E0E, 0x2E16, CursorCategory::PunctuationOther),
    (0x2E17, 0x2E17, CursorCategory::PunctuationDash),
    (0x2E18, 0x2E19, CursorCategory::PunctuationOther),
    (0x2E1A, 0x2E1A, CursorCategory::PunctuationDash),
    (0x2E1B, 0x2E1B, CursorCategory::PunctuationOther),
    (0x2E1C, 0x2E1C, CursorCategory::PunctuationInitial),
    (0x2E1D, 0x2E1D, CursorCategory::PunctuationFinal),
    (0x2E1E, 0x2E1F, CursorCategory::PunctuationOther),
    (0x2E20, 0x2E20, CursorCategory::PunctuationInitial),
    (0x2E21, 0x2E21, CursorCategory::PunctuationFinal),
    (0x2E22, 0x2E22, CursorCategory::PunctuationOpen),
    (0x2E23, 0x2E23, CursorCategory::PunctuationClose),
    (0x2E24, 0x2E24, CursorCategory::PunctuationOpen),
    (0x2E25, 0x2E25, CursorCategory::PunctuationClose),
    (0x2E26, 0x2E26, CursorCategory::PunctuationOpen),
    (0x2E27, 0x2E27, CursorCategory::PunctuationClose),
    (0x2E28, 0x2E28, CursorCategory::PunctuationOpen),
    (0x2E29, 0x2E29, CursorCategory::PunctuationClose),
    (0x2E2A, 0x2E2E, CursorCategory::PunctuationOther),
    (0x2E2F, 0x2E2F, CursorCategory::LetterModifier),
    (0x2E30, 0x2E39, CursorCategory::PunctuationOther),
    (0x2E3A, 0x2E3B, CursorCategory::PunctuationDash),
    (0x2E3C, 0x2E3F, CursorCategory::PunctuationOther),
    (0x2E40, 0x2E40, CursorCategory::PunctuationDash),
    (0x2E41, 0x2E41, CursorCategory::PunctuationOther),
    (0x2E42, 0x2E42, CursorCategory::PunctuationOpen),
    (0x2E43, 0x2E4F, CursorCategory::PunctuationOther),
    (0x2E50, 0x2E51, CursorCategory::SymbolOther),
    (0x2E52, 0x2E54, CursorCategory::PunctuationOther),
    (0x2E55, 0x2E55, CursorCategory::PunctuationOpen),
    (0x2E56, 0x2E56, CursorCategory::PunctuationClose),
    (0x2E57, 0x2E57, CursorCategory::PunctuationOpen),
    (0x2E58, 0x2E58, CursorCategory::PunctuationClose),
    (0x2E59, 0x2E59, CursorCategory::PunctuationOpen),
    (0x2E5A, 0x2E5A, CursorCategory::PunctuationClose),
    (0x2E5B, 0x2E5B, CursorCategory::PunctuationOpen),
    (0x2E5C, 0x2E5C, CursorCategory::PunctuationClose),
    (0x2E5D, 0x2E5D, CursorCategory::PunctuationDash),
    (0x2E80, 0x2E99, CursorCategory::SymbolOther),
    (0x2E9B, 0x2EF3, CursorCategory::SymbolOther),
    (0x2F00, 0x2FD5, CursorCategory::SymbolOther),
    (0x2FF0, 0x2FFF, CursorCategory::SymbolOther),
    (0x3000, 0x3000, CursorCategory::SpaceSeparator),
    (0x3001, 0x3003, CursorCategory::PunctuationOther),
    (0x3004, 0x3004, CursorCategory::SymbolOther),
    (0x3005, 0x3005, CursorCategory::LetterModifier),
    (0x3006, 0x3006, CursorCategory::LetterOther),
    (0x3007, 0x3007, CursorCategory::NumberLetter),
    (0x3008, 0x3008, CursorCategory::PunctuationOpen),
    (0x3009, 0x3009, CursorCategory::PunctuationClose),
    (0x300A, 0x300A, CursorCategory::PunctuationOpen),
    (0x300B, 0x300B, CursorCategory::PunctuationClose),
    (0x300C, 0x300C, CursorCategory::PunctuationOpen),
    (0x300D, 0x300D, CursorCategory::PunctuationClose),
    (0x300E, 0x300E, CursorCategory::PunctuationOpen),
    (0x300F, 0x300F, CursorCategory::PunctuationClose),
    (0x3010, 0x3010, CursorCategory::PunctuationOpen),
    (0x3011, 0x3011, CursorCategory::PunctuationClose),
    (0x3012, 0x3013, CursorCategory::SymbolOther),
    (0x3014, 0x3014, CursorCategory::PunctuationOpen),
    (0x3015, 0x3015, CursorCategory::PunctuationClose),
    (0x3016, 0x3016, CursorCategory::PunctuationOpen),
    (0x3017, 0x3017, CursorCategory::PunctuationClose),
    (0x3018, 0x3018, CursorCategory::PunctuationOpen),
    (0x3019, 0x3019, CursorCategory::PunctuationClose),
    (0x301A, 0x301A, CursorCategory::PunctuationOpen),
    (0x301B, 0x301B, CursorCategory::PunctuationClose),
    (0x301C, 0x301C, CursorCategory::PunctuationDash),
    (0x301D, 0x301D, CursorCategory::PunctuationOpen),
    (0x301E, 0x301F, CursorCategory::PunctuationClose),
    (0x3020, 0x3020, CursorCategory::SymbolOther),
    (0x3021, 0x3029, CursorCategory::NumberLetter),
    (0x302A, 0x302D, CursorCategory::MarkNonspacing),
    (0x302E, 0x302F, CursorCategory::MarkSpacing),
    (0x3030, 0x3030, CursorCategory::PunctuationDash),
    (0x3031, 0x3035, CursorCategory::LetterModifier),
    (0x3036, 0x3037, CursorCategory::SymbolOther),
    (0x3038, 0x303A, CursorCategory::NumberLetter),
    (0x303B, 0x303B, CursorCategory::LetterModifier),
    (0x303C, 0x303C, CursorCategory::LetterOther),
    (0x303D, 0x303D, CursorCategory::PunctuationOther),
    (0x303E, 0x303F, CursorCategory::SymbolOther),
    (0x3041, 0x3096, CursorCategory::LetterOther),
    (0x3099, 0x309A, CursorCategory::MarkNonspacing),
    (0x309B, 0x309C, CursorCategory::SymbolModifier),
    (0x309D, 0x309E, CursorCategory::LetterModifier),
    (0x309F, 0x309F, CursorCategory::LetterOther),
    (0x30A0, 0x30A0, CursorCategory::PunctuationDash),
    (0x30A1, 0x30FA, CursorCategory::LetterOther),
    (0x30FB, 0x30FB, CursorCategory::PunctuationOther),
    (0x30FC, 0x30FE, CursorCategory::LetterModifier),
    (0x30FF, 0x30FF, CursorCategory::LetterOther),
    (0x3105, 0x312F, CursorCategory::LetterOther),
    (0x3131, 0x318E, CursorCategory::LetterOther),
    (0x3190, 0x3191, CursorCategory::SymbolOther),
    (0x3192, 0x3195, CursorCategory::Other),
    (0x3196, 0x319F, CursorCategory::SymbolOther),
    (0x31A0, 0x31BF, CursorCategory::LetterOther),
    (0x31C0, 0x31E5, CursorCategory::SymbolOther),
    (0x31EF, 0x31EF, CursorCategory::SymbolOther),
    (0x31F0, 0x31FF, CursorCategory::LetterOther),
    (0x3200, 0x321E, CursorCategory::SymbolOther),
    (0x3220, 0x3229, CursorCategory::Other),
    (0x322A, 0x3247, CursorCategory::SymbolOther),
    (0x3248, 0x324F, CursorCategory::Other),
    (0x3250, 0x3250, CursorCategory::SymbolOther),
    (0x3251, 0x325F, CursorCategory::Other),
    (0x3260, 0x327F, CursorCategory::SymbolOther),
    (0x3280, 0x3289, CursorCategory::Other),
    (0x328A, 0x32B0, CursorCategory::SymbolOther),
    (0x32B1, 0x32BF, CursorCategory::Other),
    (0x32C0, 0x33FF, CursorCategory::SymbolOther),
    (0x3400, 0x4DBF, CursorCategory::LetterOther),
    (0x4DC0, 0x4DFF, CursorCategory::SymbolOther),
    (0x4E00, 0xA014, CursorCategory::LetterOther),
    (0xA015, 0xA015, CursorCategory::LetterModifier),
    (0xA016, 0xA48C, CursorCategory::LetterOther),
    (0xA490, 0xA4C6, CursorCategory::SymbolOther),
    (0xA4D0, 0xA4F7, CursorCategory::LetterOther),
    (0xA4F8, 0xA4FD, CursorCategory::LetterModifier),
    (0xA4FE, 0xA4FF, CursorCategory::PunctuationOther),
    (0xA500, 0xA60B, CursorCategory::LetterOther),
    (0xA60C, 0xA60C, CursorCategory::LetterModifier),
    (0xA60D, 0xA60F, CursorCategory::PunctuationOther),
    (0xA610, 0xA61F, CursorCategory::LetterOther),
    (0xA620, 0xA629, CursorCategory::Other),
    (0xA62A, 0xA62B, CursorCategory::LetterOther),
    (0xA640, 0xA640, CursorCategory::LetterUpper),
    (0xA641, 0xA641, CursorCategory::LetterLower),
    (0xA642, 0xA642, CursorCategory::LetterUpper),
    (0xA643, 0xA643, CursorCategory::LetterLower),
    (0xA644, 0xA644, CursorCategory::LetterUpper),
    (0xA645, 0xA645, CursorCategory::LetterLower),
    (0xA646, 0xA646, CursorCategory::LetterUpper),
    (0xA647, 0xA647, CursorCategory::LetterLower),
    (0xA648, 0xA648, CursorCategory::LetterUpper),
    (0xA649, 0xA649, CursorCategory::LetterLower),
    (0xA64A, 0xA64A, CursorCategory::LetterUpper),
    (0xA64B, 0xA64B, CursorCategory::LetterLower),
    (0xA64C, 0xA64C, CursorCategory::LetterUpper),
    (0xA64D, 0xA64D, CursorCategory::LetterLower),
    (0xA64E, 0xA64E, CursorCategory::LetterUpper),
    (0xA64F, 0xA64F, CursorCategory::LetterLower),
    (0xA650, 0xA650, CursorCategory::LetterUpper),
    (0xA651, 0xA651, CursorCategory::LetterLower),
    (0xA652, 0xA652, CursorCategory::LetterUpper),
    (0xA653, 0xA653, CursorCategory::LetterLower),
    (0xA654, 0xA654, CursorCategory::LetterUpper),
    (0xA655, 0xA655, CursorCategory::LetterLower),
    (0xA656, 0xA656, CursorCategory::LetterUpper),
    (0xA657, 0xA657, CursorCategory::LetterLower),
    (0xA658, 0xA658, CursorCategory::LetterUpper),
    (0xA659, 0xA659, CursorCategory::LetterLower),
    (0xA65A, 0xA65A, CursorCategory::LetterUpper),
    (0xA65B, 0xA65B, CursorCategory::LetterLower),
    (0xA65C, 0xA65C, CursorCategory::LetterUpper),
    (0xA65D, 0xA65D, CursorCategory::LetterLower),
    (0xA65E, 0xA65E, CursorCategory::LetterUpper),
    (0xA65F, 0xA65F, CursorCategory::LetterLower),
    (0xA660, 0xA660, CursorCategory::LetterUpper),
    (0xA661, 0xA661, CursorCategory::LetterLower),
    (0xA662, 0xA662, CursorCategory::LetterUpper),
    (0xA663, 0xA663, CursorCategory::LetterLower),
    (0xA664, 0xA664, CursorCategory::LetterUpper),
    (0xA665, 0xA665, CursorCategory::LetterLower),
    (0xA666, 0xA666, CursorCategory::LetterUpper),
    (0xA667, 0xA667, CursorCategory::LetterLower),
    (0xA668, 0xA668, CursorCategory::LetterUpper),
    (0xA669, 0xA669, CursorCategory::LetterLower),
    (0xA66A, 0xA66A, CursorCategory::LetterUpper),
    (0xA66B, 0xA66B, CursorCategory::LetterLower),
    (0xA66C, 0xA66C, CursorCategory::LetterUpper),
    (0xA66D, 0xA66D, CursorCategory::LetterLower),
    (0xA66E, 0xA66E, CursorCategory::LetterOther),
    (0xA66F, 0xA66F, CursorCategory::MarkNonspacing),
    (0xA670, 0xA672, CursorCategory::MarkEnclosing),
    (0xA673, 0xA673, CursorCategory::PunctuationOther),
    (0xA674, 0xA67D, CursorCategory::MarkNonspacing),
    (0xA67E, 0xA67E, CursorCategory::PunctuationOther),
    (0xA67F, 0xA67F, CursorCategory::LetterModifier),
    (0xA680, 0xA680, CursorCategory::LetterUpper),
    (0xA681, 0xA681, CursorCategory::LetterLower),
    (0xA682, 0xA682, CursorCategory::LetterUpper),
    (0xA683, 0xA683, CursorCategory::LetterLower),
    (0xA684, 0xA684, CursorCategory::LetterUpper),
    (0xA685, 0xA685, CursorCategory::LetterLower),
    (0xA686, 0xA686, CursorCategory::LetterUpper),
    (0xA687, 0xA687, CursorCategory::LetterLower),
    (0xA688, 0xA688, CursorCategory::LetterUpper),
    (0xA689, 0xA689, CursorCategory::LetterLower),
    (0xA68A, 0xA68A, CursorCategory::LetterUpper),
    (0xA68B, 0xA68B, CursorCategory::LetterLower),
    (0xA68C, 0xA68C, CursorCategory::LetterUpper),
    (0xA68D, 0xA68D, CursorCategory::LetterLower),
    (0xA68E, 0xA68E, CursorCategory::LetterUpper),
    (0xA68F, 0xA68F, CursorCategory::LetterLower),
    (0xA690, 0xA690, CursorCategory::LetterUpper),
    (0xA691, 0xA691, CursorCategory::LetterLower),
    (0xA692, 0xA692, CursorCategory::LetterUpper),
    (0xA693, 0xA693, CursorCategory::LetterLower),
    (0xA694, 0xA694, CursorCategory::LetterUpper),
    (0xA695, 0xA695, CursorCategory::LetterLower),
    (0xA696, 0xA696, CursorCategory::LetterUpper),
    (0xA697, 0xA697, CursorCategory::LetterLower),
    (0xA698, 0xA698, CursorCategory::LetterUpper),
    (0xA699, 0xA699, CursorCategory::LetterLower),
    (0xA69A, 0xA69A, CursorCategory::LetterUpper),
    (0xA69B, 0xA69B, CursorCategory::LetterLower),
    (0xA69C, 0xA69D, CursorCategory::LetterModifier),
    (0xA69E, 0xA69F, CursorCategory::MarkNonspacing),
    (0xA6A0, 0xA6E5, CursorCategory::LetterOther),
    (0xA6E6, 0xA6EF, CursorCategory::NumberLetter),
    (0xA6F0, 0xA6F1, CursorCategory::MarkNonspacing),
    (0xA6F2, 0xA6F7, CursorCategory::PunctuationOther),
    (0xA700, 0xA716, CursorCategory::SymbolModifier),
    (0xA717, 0xA71F, CursorCategory::LetterModifier),
    (0xA720, 0xA721, CursorCategory::SymbolModifier),
    (0xA722, 0xA722, CursorCategory::LetterUpper),
    (0xA723, 0xA723, CursorCategory::LetterLower),
    (0xA724, 0xA724, CursorCategory::LetterUpper),
    (0xA725, 0xA725, CursorCategory::LetterLower),
    (0xA726, 0xA726, CursorCategory::LetterUpper),
    (0xA727, 0xA727, CursorCategory::LetterLower),
    (0xA728, 0xA728, CursorCategory::LetterUpper),
    (0xA729, 0xA729, CursorCategory::LetterLower),
    (0xA72A, 0xA72A, CursorCategory::LetterUpper),
    (0xA72B, 0xA72B, CursorCategory::LetterLower),
    (0xA72C, 0xA72C, CursorCategory::LetterUpper),
    (0xA72D, 0xA72D, CursorCategory::LetterLower),
    (0xA72E, 0xA72E, CursorCategory::LetterUpper),
    (0xA72F, 0xA731, CursorCategory::LetterLower),
    (0xA732, 0xA732, CursorCategory::LetterUpper),
    (0xA733, 0xA733, CursorCategory::LetterLower),
    (0xA734, 0xA734, CursorCategory::LetterUpper),
    (0xA735, 0xA735, CursorCategory::LetterLower),
    (0xA736, 0xA736, CursorCategory::LetterUpper),
    (0xA737, 0xA737, CursorCategory::LetterLower),
    (0xA738, 0xA738, CursorCategory::LetterUpper),
    (0xA739, 0xA739, CursorCategory::LetterLower),
    (0xA73A, 0xA73A, CursorCategory::LetterUpper),
    (0xA73B, 0xA73B, CursorCategory::LetterLower),
    (0xA73C, 0xA73C, CursorCategory::LetterUpper),
    (0xA73D, 0xA73D, CursorCategory::LetterLower),
    (0xA73E, 0xA73E, CursorCategory::LetterUpper),
    (0xA73F, 0xA73F, CursorCategory::LetterLower),
    (0xA740, 0xA740, CursorCategory::LetterUpper),
    (0xA741, 0xA741, CursorCategory::LetterLower),
    (0xA742, 0xA742, CursorCategory::LetterUpper),
    (0xA743, 0xA743, CursorCategory::LetterLower),
    (0xA744, 0xA744, CursorCategory::LetterUpper),
    (0xA745, 0xA745, CursorCategory::LetterLower),
    (0xA746, 0xA746, CursorCategory::LetterUpper),
    (0xA747, 0xA747, CursorCategory::LetterLower),
    (0xA748, 0xA748, CursorCategory::LetterUpper),
    (0xA749, 0xA749, CursorCategory::LetterLower),
    (0xA74A, 0xA74A, CursorCategory::LetterUpper),
    (0xA74B, 0xA74B, CursorCategory::LetterLower),
    (0xA74C, 0xA74C, CursorCategory::LetterUpper),
    (0xA74D, 0xA74D, CursorCategory::LetterLower),
    (0xA74E, 0xA74E, CursorCategory::LetterUpper),
    (0xA74F, 0xA74F, CursorCategory::LetterLower),
    (0xA750, 0xA750, CursorCategory::LetterUpper),
    (0xA751, 0xA751, CursorCategory::LetterLower),
    (0xA752, 0xA752, CursorCategory::LetterUpper),
    (0xA753, 0xA753, CursorCategory::LetterLower),
    (0xA754, 0xA754, CursorCategory::LetterUpper),
    (0xA755, 0xA755, CursorCategory::LetterLower),
    (0xA756, 0xA756, CursorCategory::LetterUpper),
    (0xA757, 0xA757, CursorCategory::LetterLower),
    (0xA758, 0xA758, CursorCategory::LetterUpper),
    (0xA759, 0xA759, CursorCategory::LetterLower),
    (0xA75A, 0xA75A, CursorCategory::LetterUpper),
    (0xA75B, 0xA75B, CursorCategory::LetterLower),
    (0xA75C, 0xA75C, CursorCategory::LetterUpper),
    (0xA75D, 0xA75D, CursorCategory::LetterLower),
    (0xA75E, 0xA75E, CursorCategory::LetterUpper),
    (0xA75F, 0xA75F, CursorCategory::LetterLower),
    (0xA760, 0xA760, CursorCategory::LetterUpper),
    (0xA761, 0xA761, CursorCategory::LetterLower),
    (0xA762, 0xA762, CursorCategory::LetterUpper),
    (0xA763, 0xA763, CursorCategory::LetterLower),
    (0xA764, 0xA764, CursorCategory::LetterUpper),
    (0xA765, 0xA765, CursorCategory::LetterLower),
    (0xA766, 0xA766, CursorCategory::LetterUpper),
    (0xA767, 0xA767, CursorCategory::LetterLower),
    (0xA768, 0xA768, CursorCategory::LetterUpper),
    (0xA769, 0xA769, CursorCategory::LetterLower),
    (0xA76A, 0xA76A, CursorCategory::LetterUpper),
    (0xA76B, 0xA76B, CursorCategory::LetterLower),
    (0xA76C, 0xA76C, CursorCategory::LetterUpper),
    (0xA76D, 0xA76D, CursorCategory::LetterLower),
    (0xA76E, 0xA76E, CursorCategory::LetterUpper),
    (0xA76F, 0xA76F, CursorCategory::LetterLower),
    (0xA770, 0xA770, CursorCategory::LetterModifier),
    (0xA771, 0xA778, CursorCategory::LetterLower),
    (0xA779, 0xA779, CursorCategory::LetterUpper),
    (0xA77A, 0xA77A, CursorCategory::LetterLower),
    (0xA77B, 0xA77B, CursorCategory::LetterUpper),
    (0xA77C, 0xA77C, CursorCategory::LetterLower),
    (0xA77D, 0xA77E, CursorCategory::LetterUpper),
    (0xA77F, 0xA77F, CursorCategory::LetterLower),
    (0xA780, 0xA780, CursorCategory::LetterUpper),
    (0xA781, 0xA781, CursorCategory::LetterLower),
    (0xA782, 0xA782, CursorCategory::LetterUpper),
    (0xA783, 0xA783, CursorCategory::LetterLower),
    (0xA784, 0xA784, CursorCategory::LetterUpper),
    (0xA785, 0xA785, CursorCategory::LetterLower),
    (0xA786, 0xA786, CursorCategory::LetterUpper),
    (0xA787, 0xA787, CursorCategory::LetterLower),
    (0xA788, 0xA788, CursorCategory::LetterModifier),
    (0xA789, 0xA78A, CursorCategory::SymbolModifier),
    (0xA78B, 0xA78B, CursorCategory::LetterUpper),
    (0xA78C, 0xA78C, CursorCategory::LetterLower),
    (0xA78D, 0xA78D, CursorCategory::LetterUpper),
    (0xA78E, 0xA78E, CursorCategory::LetterLower),
    (0xA78F, 0xA78F, CursorCategory::LetterOther),
    (0xA790, 0xA790, CursorCategory::LetterUpper),
    (0xA791, 0xA791, CursorCategory::LetterLower),
    (0xA792, 0xA792, CursorCategory::LetterUpper),
    (0xA793, 0xA795, CursorCategory::LetterLower),
    (0xA796, 0xA796, CursorCategory::LetterUpper),
    (0xA797, 0xA797, CursorCategory::LetterLower),
    (0xA798, 0xA798, CursorCategory::LetterUpper),
    (0xA799, 0xA799, CursorCategory::LetterLower),
    (0xA79A, 0xA79A, CursorCategory::LetterUpper),
    (0xA79B, 0xA79B, CursorCategory::LetterLower),
    (0xA79C, 0xA79C, CursorCategory::LetterUpper),
    (0xA79D, 0xA79D, CursorCategory::LetterLower),
    (0xA79E, 0xA79E, CursorCategory::LetterUpper),
    (0xA79F, 0xA79F, CursorCategory::LetterLower),
    (0xA7A0, 0xA7A0, CursorCategory::LetterUpper),
    (0xA7A1, 0xA7A1, CursorCategory::LetterLower),
    (0xA7A2, 0xA7A2, CursorCategory::LetterUpper),
    (0xA7A3, 0xA7A3, CursorCategory::LetterLower),
    (0xA7A4, 0xA7A4, CursorCategory::LetterUpper),
    (0xA7A5, 0xA7A5, CursorCategory::LetterLower),
    (0xA7A6, 0xA7A6, CursorCategory::LetterUpper),
    (0xA7A7, 0xA7A7, CursorCategory::LetterLower),
    (0xA7A8, 0xA7A8, CursorCategory::LetterUpper),
    (0xA7A9, 0xA7A9, CursorCategory::LetterLower),
    (0xA7AA, 0xA7AE, CursorCategory::LetterUpper),
    (0xA7AF, 0xA7AF, CursorCategory::LetterLower),
    (0xA7B0, 0xA7B4, CursorCategory::LetterUpper),
    (0xA7B5, 0xA7B5, CursorCategory::LetterLower),
    (0xA7B6, 0xA7B6, CursorCategory::LetterUpper),
    (0xA7B7, 0xA7B7, CursorCategory::LetterLower),
    (0xA7B8, 0xA7B8, CursorCategory::LetterUpper),
    (0xA7B9, 0xA7B9, CursorCategory::LetterLower),
    (0xA7BA, 0xA7BA, CursorCategory::LetterUpper),
    (0xA7BB, 0xA7BB, CursorCategory::LetterLower),
    (0xA7BC, 0xA7BC, CursorCategory::LetterUpper),
    (0xA7BD, 0xA7BD, CursorCategory::LetterLower),
    (0xA7BE, 0xA7BE, CursorCategory::LetterUpper),
    (0xA7BF, 0xA7BF, CursorCategory::LetterLower),
    (0xA7C0, 0xA7C0, CursorCategory::LetterUpper),
    (0xA7C1, 0xA7C1, CursorCategory::LetterLower),
    (0xA7C2, 0xA7C2, CursorCategory::LetterUpper),
    (0xA7C3, 0xA7C3, CursorCategory::LetterLower),
    (0xA7C4, 0xA7C7, CursorCategory::LetterUpper),
    (0xA7C8, 0xA7C8, CursorCategory::LetterLower),
    (0xA7C9, 0xA7C9, CursorCategory::LetterUpper),
    (0xA7CA, 0xA7CA, CursorCategory::LetterLower),
    (0xA7CB, 0xA7CC, CursorCategory::LetterUpper),
    (0xA7CD, 0xA7CD, CursorCategory::LetterLower),
    (0xA7D0, 0xA7D0, CursorCategory::LetterUpper),
    (0xA7D1, 0xA7D1, CursorCategory::LetterLower),
    (0xA7D3, 0xA7D3, CursorCategory::LetterLower),
    (0xA7D5, 0xA7D5, CursorCategory::LetterLower),
    (0xA7D6, 0xA7D6, CursorCategory::LetterUpper),
    (0xA7D7, 0xA7D7, CursorCategory::LetterLower),
    (0xA7D8, 0xA7D8, CursorCategory::LetterUpper),
    (0xA7D9, 0xA7D9, CursorCategory::LetterLower),
    (0xA7DA, 0xA7DA, CursorCategory::LetterUpper),
    (0xA7DB, 0xA7DB, CursorCategory::LetterLower),
    (0xA7DC, 0xA7DC, CursorCategory::LetterUpper),
    (0xA7F2, 0xA7F4, CursorCategory::LetterModifier),
    (0xA7F5, 0xA7F5, CursorCategory::LetterUpper),
    (0xA7F6, 0xA7F6, CursorCategory::LetterLower),
    (0xA7F7, 0xA7F7, CursorCategory::LetterOther),
    (0xA7F8, 0xA7F9, CursorCategory::LetterModifier),
    (0xA7FA, 0xA7FA, CursorCategory::LetterLower),
    (0xA7FB, 0xA801, CursorCategory::LetterOther),
    (0xA802, 0xA802, CursorCategory::MarkNonspacing),
    (0xA803, 0xA805, CursorCategory::LetterOther),
    (0xA806, 0xA806, CursorCategory::MarkNonspacing),
    (0xA807, 0xA80A, CursorCategory::LetterOther),
    (0xA80B, 0xA80B, CursorCategory::MarkNonspacing),
    (0xA80C, 0xA822, CursorCategory::LetterOther),
    (0xA823, 0xA824, CursorCategory::MarkSpacing),
    (0xA825, 0xA826, CursorCategory::MarkNonspacing),
    (0xA827, 0xA827, CursorCategory::MarkSpacing),
    (0xA828, 0xA82B, CursorCategory::SymbolOther),
    (0xA82C, 0xA82C, CursorCategory::MarkNonspacing),
    (0xA830, 0xA835, CursorCategory::Other),
    (0xA836, 0xA837, CursorCategory::SymbolOther),
    (0xA838, 0xA838, CursorCategory::Other),
    (0xA839, 0xA839, CursorCategory::SymbolOther),
    (0xA840, 0xA873, CursorCategory::LetterOther),
    (0xA874, 0xA877, CursorCategory::PunctuationOther),
    (0xA880, 0xA881, CursorCategory::MarkSpacing),
    (0xA882, 0xA8B3, CursorCategory::LetterOther),
    (0xA8B4, 0xA8C3, CursorCategory::MarkSpacing),
    (0xA8C4, 0xA8C5, CursorCategory::MarkNonspacing),
    (0xA8CE, 0xA8CF, CursorCategory::PunctuationOther),
    (0xA8D0, 0xA8D9, CursorCategory::Other),
    (0xA8E0, 0xA8F1, CursorCategory::MarkNonspacing),
    (0xA8F2, 0xA8F7, CursorCategory::LetterOther),
    (0xA8F8, 0xA8FA, CursorCategory::PunctuationOther),
    (0xA8FB, 0xA8FB, CursorCategory::LetterOther),
    (0xA8FC, 0xA8FC, CursorCategory::PunctuationOther),
    (0xA8FD, 0xA8FE, CursorCategory::LetterOther),
    (0xA8FF, 0xA8FF, CursorCategory::MarkNonspacing),
    (0xA900, 0xA909, CursorCategory::Other),
    (0xA90A, 0xA925, CursorCategory::LetterOther),
    (0xA926, 0xA92D, CursorCategory::MarkNonspacing),
    (0xA92E, 0xA92F, CursorCategory::PunctuationOther),
    (0xA930, 0xA946, CursorCategory::LetterOther),
    (0xA947, 0xA951, CursorCategory::MarkNonspacing),
    (0xA952, 0xA953, CursorCategory::MarkSpacing),
    (0xA95F, 0xA95F, CursorCategory::PunctuationOther),
    (0xA960, 0xA97C, CursorCategory::LetterOther),
    (0xA980, 0xA982, CursorCategory::MarkNonspacing),
    (0xA983, 0xA983, CursorCategory::MarkSpacing),
    (0xA984, 0xA9B2, CursorCategory::LetterOther),
    (0xA9B3, 0xA9B3, CursorCategory::MarkNonspacing),
    (0xA9B4, 0xA9B5, CursorCategory::MarkSpacing),
    (0xA9B6, 0xA9B9, CursorCategory::MarkNonspacing),
    (0xA9BA, 0xA9BB, CursorCategory::MarkSpacing),
    (0xA9BC, 0xA9BD, CursorCategory::MarkNonspacing),
    (0xA9BE, 0xA9C0, CursorCategory::MarkSpacing),
    (0xA9C1, 0xA9CD, CursorCategory::PunctuationOther),
    (0xA9CF, 0xA9CF, CursorCategory::LetterModifier),
    (0xA9D0, 0xA9D9, CursorCategory::Other),
    (0xA9DE, 0xA9DF, CursorCategory::PunctuationOther),
    (0xA9E0, 0xA9E4, CursorCategory::LetterOther),
    (0xA9E5, 0xA9E5, CursorCategory::MarkNonspacing),
    (0xA9E6, 0xA9E6, CursorCategory::LetterModifier),
    (0xA9E7, 0xA9EF, CursorCategory::LetterOther),
    (0xA9F0, 0xA9F9, CursorCategory::Other),
    (0xA9FA, 0xA9FE, CursorCategory::LetterOther),
    (0xAA00, 0xAA28, CursorCategory::LetterOther),
    (0xAA29, 0xAA2E, CursorCategory::MarkNonspacing),
    (0xAA2F, 0xAA30, CursorCategory::MarkSpacing),
    (0xAA31, 0xAA32, CursorCategory::MarkNonspacing),
    (0xAA33, 0xAA34, CursorCategory::MarkSpacing),
    (0xAA35, 0xAA36, CursorCategory::MarkNonspacing),
    (0xAA40, 0xAA42, CursorCategory::LetterOther),
    (0xAA43, 0xAA43, CursorCategory::MarkNonspacing),
    (0xAA44, 0xAA4B, CursorCategory::LetterOther),
    (0xAA4C, 0xAA4C, CursorCategory::MarkNonspacing),
    (0xAA4D, 0xAA4D, CursorCategory::MarkSpacing),
    (0xAA50, 0xAA59, CursorCategory::Other),
    (0xAA5C, 0xAA5F, CursorCategory::PunctuationOther),
    (0xAA60, 0xAA6F, CursorCategory::LetterOther),
    (0xAA70, 0xAA70, CursorCategory::LetterModifier),
    (0xAA71, 0xAA76, CursorCategory::LetterOther),
    (0xAA77, 0xAA79, CursorCategory::SymbolOther),
    (0xAA7A, 0xAA7A, CursorCategory::LetterOther),
    (0xAA7B, 0xAA7B, CursorCategory::MarkSpacing),
    (0xAA7C, 0xAA7C, CursorCategory::MarkNonspacing),
    (0xAA7D, 0xAA7D, CursorCategory::MarkSpacing),
    (0xAA7E, 0xAAAF, CursorCategory::LetterOther),
    (0xAAB0, 0xAAB0, CursorCategory::MarkNonspacing),
    (0xAAB1, 0xAAB1, CursorCategory::LetterOther),
    (0xAAB2, 0xAAB4, CursorCategory::MarkNonspacing),
    (0xAAB5, 0xAAB6, CursorCategory::LetterOther),
    (0xAAB7, 0xAAB8, CursorCategory::MarkNonspacing),
    (0xAAB9, 0xAABD, CursorCategory::LetterOther),
    (0xAABE, 0xAABF, CursorCategory::MarkNonspacing),
    (0xAAC0, 0xAAC0, CursorCategory::LetterOther),
    (0xAAC1, 0xAAC1, CursorCategory::MarkNonspacing),
    (0xAAC2, 0xAAC2, CursorCategory::LetterOther),
    (0xAADB, 0xAADC, CursorCategory::LetterOther),
    (0xAADD, 0xAADD, CursorCategory::LetterModifier),
    (0xAADE, 0xAADF, CursorCategory::PunctuationOther),
    (0xAAE0, 0xAAEA, CursorCategory::LetterOther),
    (0xAAEB, 0xAAEB, CursorCategory::MarkSpacing),
    (0xAAEC, 0xAAED, CursorCategory::MarkNonspacing),
    (0xAAEE, 0xAAEF, CursorCategory::MarkSpacing),
    (0xAAF0, 0xAAF1, CursorCategory::PunctuationOther),
    (0xAAF2, 0xAAF2, CursorCategory::LetterOther),
    (0xAAF3, 0xAAF4, CursorCategory::LetterModifier),
    (0xAAF5, 0xAAF5, CursorCategory::MarkSpacing),
    (0xAAF6, 0xAAF6, CursorCategory::MarkNonspacing),
    (0xAB01, 0xAB06, CursorCategory::LetterOther),
    (0xAB09, 0xAB0E, CursorCategory::LetterOther),
    (0xAB11, 0xAB16, CursorCategory::LetterOther),
    (0xAB20, 0xAB26, CursorCategory::LetterOther),
    (0xAB28, 0xAB2E, CursorCategory::LetterOther),
    (0xAB30, 0xAB5A, CursorCategory::LetterLower),
    (0xAB5B, 0xAB5B, CursorCategory::SymbolModifier),
    (0xAB5C, 0xAB5F, CursorCategory::LetterModifier),
    (0xAB60, 0xAB68, CursorCategory::LetterLower),
    (0xAB69, 0xAB69, CursorCategory::LetterModifier),
    (0xAB6A, 0xAB6B, CursorCategory::SymbolModifier),
    (0xAB70, 0xABBF, CursorCategory::LetterLower),
    (0xABC0, 0xABE2, CursorCategory::LetterOther),
    (0xABE3, 0xABE4, CursorCategory::MarkSpacing),
    (0xABE5, 0xABE5, CursorCategory::MarkNonspacing),
    (0xABE6, 0xABE7, CursorCategory::MarkSpacing),
    (0xABE8, 0xABE8, CursorCategory::MarkNonspacing),
    (0xABE9, 0xABEA, CursorCategory::MarkSpacing),
    (0xABEB, 0xABEB, CursorCategory::PunctuationOther),
    (0xABEC, 0xABEC, CursorCategory::MarkSpacing),
    (0xABED, 0xABED, CursorCategory::MarkNonspacing),
    (0xABF0, 0xABF9, CursorCategory::Other),
    (0xAC00, 0xD7A3, CursorCategory::LetterOther),
    (0xD7B0, 0xD7C6, CursorCategory::LetterOther),
    (0xD7CB, 0xD7FB, CursorCategory::LetterOther),
    (0xD800, 0xF8FF, CursorCategory::Other),
    (0xF900, 0xFA6D, CursorCategory::LetterOther),
    (0xFA70, 0xFAD9, CursorCategory::LetterOther),
    (0xFB00, 0xFB06, CursorCategory::LetterLower),
    (0xFB13, 0xFB17, CursorCategory::LetterLower),
    (0xFB1D, 0xFB1D, CursorCategory::LetterOther),
    (0xFB1E, 0xFB1E, CursorCategory::MarkNonspacing),
    (0xFB1F, 0xFB28, CursorCategory::LetterOther),
    (0xFB29, 0xFB29, CursorCategory::Other),
    (0xFB2A, 0xFB36, CursorCategory::LetterOther),
    (0xFB38, 0xFB3C, CursorCategory::LetterOther),
    (0xFB3E, 0xFB3E, CursorCategory::LetterOther),
    (0xFB40, 0xFB41, CursorCategory::LetterOther),
    (0xFB43, 0xFB44, CursorCategory::LetterOther),
    (0xFB46, 0xFBB1, CursorCategory::LetterOther),
    (0xFBB2, 0xFBC2, CursorCategory::SymbolModifier),
    (0xFBD3, 0xFD3D, CursorCategory::LetterOther),
    (0xFD3E, 0xFD3E, CursorCategory::PunctuationClose),
    (0xFD3F, 0xFD3F, CursorCategory::PunctuationOpen),
    (0xFD40, 0xFD4F, CursorCategory::SymbolOther),
    (0xFD50, 0xFD8F, CursorCategory::LetterOther),
    (0xFD92, 0xFDC7, CursorCategory::LetterOther),
    (0xFDCF, 0xFDCF, CursorCategory::SymbolOther),
    (0xFDF0, 0xFDFB, CursorCategory::LetterOther),
    (0xFDFC, 0xFDFC, CursorCategory::Other),
    (0xFDFD, 0xFDFF, CursorCategory::SymbolOther),
    (0xFE00, 0xFE0F, CursorCategory::MarkNonspacing),
    (0xFE10, 0xFE16, CursorCategory::PunctuationOther),
    (0xFE17, 0xFE17, CursorCategory::PunctuationOpen),
    (0xFE18, 0xFE18, CursorCategory::PunctuationClose),
    (0xFE19, 0xFE19, CursorCategory::PunctuationOther),
    (0xFE20, 0xFE2F, CursorCategory::MarkNonspacing),
    (0xFE30, 0xFE30, CursorCategory::PunctuationOther),
    (0xFE31, 0xFE32, CursorCategory::PunctuationDash),
    (0xFE33, 0xFE34, CursorCategory::PunctuationConnector),
    (0xFE35, 0xFE35, CursorCategory::PunctuationOpen),
    (0xFE36, 0xFE36, CursorCategory::PunctuationClose),
    (0xFE37, 0xFE37, CursorCategory::PunctuationOpen),
    (0xFE38, 0xFE38, CursorCategory::PunctuationClose),
    (0xFE39, 0xFE39, CursorCategory::PunctuationOpen),
    (0xFE3A, 0xFE3A, CursorCategory::PunctuationClose),
    (0xFE3B, 0xFE3B, CursorCategory::PunctuationOpen),
    (0xFE3C, 0xFE3C, CursorCategory::PunctuationClose),
    (0xFE3D, 0xFE3D, CursorCategory::PunctuationOpen),
    (0xFE3E, 0xFE3E, CursorCategory::PunctuationClose),
    (0xFE3F, 0xFE3F, CursorCategory::PunctuationOpen),
    (0xFE40, 0xFE40, CursorCategory::PunctuationClose),
    (0xFE41, 0xFE41, CursorCategory::PunctuationOpen),
    (0xFE42, 0xFE42, CursorCategory::PunctuationClose),
    (0xFE43, 0xFE43, CursorCategory::PunctuationOpen),
    (0xFE44, 0xFE44, CursorCategory::PunctuationClose),
    (0xFE45, 0xFE46, CursorCategory::PunctuationOther),
    (0xFE47, 0xFE47, CursorCategory::PunctuationOpen),
    (0xFE48, 0xFE48, CursorCategory::PunctuationClose),
    (0xFE49, 0xFE4C, CursorCategory::PunctuationOther),
    (0xFE4D, 0xFE4F, CursorCategory::PunctuationConnector),
    (0xFE50, 0xFE52, CursorCategory::PunctuationOther),
    (0xFE54, 0xFE57, CursorCategory::PunctuationOther),
    (0xFE58, 0xFE58, CursorCategory::PunctuationDash),
    (0xFE59, 0xFE59, CursorCategory::PunctuationOpen),
    (0xFE5A, 0xFE5A, CursorCategory::PunctuationClose),
    (0xFE5B, 0xFE5B, CursorCategory::PunctuationOpen),
    (0xFE5C, 0xFE5C, CursorCategory::PunctuationClose),
    (0xFE5D, 0xFE5D, CursorCategory::PunctuationOpen),
    (0xFE5E, 0xFE5E, CursorCategory::PunctuationClose),
    (0xFE5F, 0xFE61, CursorCategory::PunctuationOther),
    (0xFE62, 0xFE62, CursorCategory::Other),
    (0xFE63, 0xFE63, CursorCategory::PunctuationDash),
    (0xFE64, 0xFE66, CursorCategory::Other),
    (0xFE68, 0xFE68, CursorCategory::PunctuationOther),
    (0xFE69, 0xFE69, CursorCategory::Other),
    (0xFE6A, 0xFE6B, CursorCategory::PunctuationOther),
    (0xFE70, 0xFE74, CursorCategory::LetterOther),
    (0xFE76, 0xFEFC, CursorCategory::LetterOther),
    (0xFEFF, 0xFEFF, CursorCategory::Format),
    (0xFF01, 0xFF03, CursorCategory::PunctuationOther),
    (0xFF04, 0xFF04, CursorCategory::Other),
    (0xFF05, 0xFF07, CursorCategory::PunctuationOther),
    (0xFF08, 0xFF08, CursorCategory::PunctuationOpen),
    (0xFF09, 0xFF09, CursorCategory::PunctuationClose),
    (0xFF0A, 0xFF0A, CursorCategory::PunctuationOther),
    (0xFF0B, 0xFF0B, CursorCategory::Other),
    (0xFF0C, 0xFF0C, CursorCategory::PunctuationOther),
    (0xFF0D, 0xFF0D, CursorCategory::PunctuationDash),
    (0xFF0E, 0xFF0F, CursorCategory::PunctuationOther),
    (0xFF10, 0xFF19, CursorCategory::Other),
    (0xFF1A, 0xFF1B, CursorCategory::PunctuationOther),
    (0xFF1C, 0xFF1E, CursorCategory::Other),
    (0xFF1F, 0xFF20, CursorCategory::PunctuationOther),
    (0xFF21, 0xFF3A, CursorCategory::LetterUpper),
    (0xFF3B, 0xFF3B, CursorCategory::PunctuationOpen),
    (0xFF3C, 0xFF3C, CursorCategory::PunctuationOther),
    (0xFF3D, 0xFF3D, CursorCategory::PunctuationClose),
    (0xFF3E, 0xFF3E, CursorCategory::SymbolModifier),
    (0xFF3F, 0xFF3F, CursorCategory::PunctuationConnector),
    (0xFF40, 0xFF40, CursorCategory::SymbolModifier),
    (0xFF41, 0xFF5A, CursorCategory::LetterLower),
    (0xFF5B, 0xFF5B, CursorCategory::PunctuationOpen),
    (0xFF5C, 0xFF5C, CursorCategory::Other),
    (0xFF5D, 0xFF5D, CursorCategory::PunctuationClose),
    (0xFF5E, 0xFF5E, CursorCategory::Other),
    (0xFF5F, 0xFF5F, CursorCategory::PunctuationOpen),
    (0xFF60, 0xFF60, CursorCategory::PunctuationClose),
    (0xFF61, 0xFF61, CursorCategory::PunctuationOther),
    (0xFF62, 0xFF62, CursorCategory::PunctuationOpen),
    (0xFF63, 0xFF63, CursorCategory::PunctuationClose),
    (0xFF64, 0xFF65, CursorCategory::PunctuationOther),
    (0xFF66, 0xFF6F, CursorCategory::LetterOther),
    (0xFF70, 0xFF70, CursorCategory::LetterModifier),
    (0xFF71, 0xFF9D, CursorCategory::LetterOther),
    (0xFF9E, 0xFF9F, CursorCategory::LetterModifier),
    (0xFFA0, 0xFFBE, CursorCategory::LetterOther),
    (0xFFC2, 0xFFC7, CursorCategory::LetterOther),
    (0xFFCA, 0xFFCF, CursorCategory::LetterOther),
    (0xFFD2, 0xFFD7, CursorCategory::LetterOther),
    (0xFFDA, 0xFFDC, CursorCategory::LetterOther),
    (0xFFE0, 0xFFE2, CursorCategory::Other),
    (0xFFE3, 0xFFE3, CursorCategory::SymbolModifier),
    (0xFFE4, 0xFFE4, CursorCategory::SymbolOther),
    (0xFFE5, 0xFFE6, CursorCategory::Other),
    (0xFFE8, 0xFFE8, CursorCategory::SymbolOther),
    (0xFFE9, 0xFFEC, CursorCategory::Other),
    (0xFFED, 0xFFEE, CursorCategory::SymbolOther),
    (0xFFF9, 0xFFFB, CursorCategory::Format),
    (0xFFFC, 0xFFFD, CursorCategory::SymbolOther),
    (0x10000, 0x1000B, CursorCategory::LetterOther),
    (0x1000D, 0x10026, CursorCategory::LetterOther),
    (0x10028, 0x1003A, CursorCategory::LetterOther),
    (0x1003C, 0x1003D, CursorCategory::LetterOther),
    (0x1003F, 0x1004D, CursorCategory::LetterOther),
    (0x10050, 0x1005D, CursorCategory::LetterOther),
    (0x10080, 0x100FA, CursorCategory::LetterOther),
    (0x10100, 0x10102, CursorCategory::PunctuationOther),
    (0x10107, 0x10133, CursorCategory::Other),
    (0x10137, 0x1013F, CursorCategory::SymbolOther),
    (0x10140, 0x10174, CursorCategory::NumberLetter),
    (0x10175, 0x10178, CursorCategory::Other),
    (0x10179, 0x10189, CursorCategory::SymbolOther),
    (0x1018A, 0x1018B, CursorCategory::Other),
    (0x1018C, 0x1018E, CursorCategory::SymbolOther),
    (0x10190, 0x1019C, CursorCategory::SymbolOther),
    (0x101A0, 0x101A0, CursorCategory::SymbolOther),
    (0x101D0, 0x101FC, CursorCategory::SymbolOther),
    (0x101FD, 0x101FD, CursorCategory::MarkNonspacing),
    (0x10280, 0x1029C, CursorCategory::LetterOther),
    (0x102A0, 0x102D0, CursorCategory::LetterOther),
    (0x102E0, 0x102E0, CursorCategory::MarkNonspacing),
    (0x102E1, 0x102FB, CursorCategory::Other),
    (0x10300, 0x1031F, CursorCategory::LetterOther),
    (0x10320, 0x10323, CursorCategory::Other),
    (0x1032D, 0x10340, CursorCategory::LetterOther),
    (0x10341, 0x10341, CursorCategory::NumberLetter),
    (0x10342, 0x10349, CursorCategory::LetterOther),
    (0x1034A, 0x1034A, CursorCategory::NumberLetter),
    (0x10350, 0x10375, CursorCategory::LetterOther),
    (0x10376, 0x1037A, CursorCategory::MarkNonspacing),
    (0x10380, 0x1039D, CursorCategory::LetterOther),
    (0x1039F, 0x1039F, CursorCategory::PunctuationOther),
    (0x103A0, 0x103C3, CursorCategory::LetterOther),
    (0x103C8, 0x103CF, CursorCategory::LetterOther),
    (0x103D0, 0x103D0, CursorCategory::PunctuationOther),
    (0x103D1, 0x103D5, CursorCategory::NumberLetter),
    (0x10400, 0x10427, CursorCategory::LetterUpper),
    (0x10428, 0x1044F, CursorCategory::LetterLower),
    (0x10450, 0x1049D, CursorCategory::LetterOther),
    (0x104A0, 0x104A9, CursorCategory::Other),
    (0x104B0, 0x104D3, CursorCategory::LetterUpper),
    (0x104D8, 0x104FB, CursorCategory::LetterLower),
    (0x10500, 0x10527, CursorCategory::LetterOther),
    (0x10530, 0x10563, CursorCategory::LetterOther),
    (0x1056F, 0x1056F, CursorCategory::PunctuationOther),
    (0x10570, 0x1057A, CursorCategory::LetterUpper),
    (0x1057C, 0x1058A, CursorCategory::LetterUpper),
    (0x1058C, 0x10592, CursorCategory::LetterUpper),
    (0x10594, 0x10595, CursorCategory::LetterUpper),
    (0x10597, 0x105A1, CursorCategory::LetterLower),
    (0x105A3, 0x105B1, CursorCategory::LetterLower),
    (0x105B3, 0x105B9, CursorCategory::LetterLower),
    (0x105BB, 0x105BC, CursorCategory::LetterLower),
    (0x105C0, 0x105F3, CursorCategory::LetterOther),
    (0x10600, 0x10736, CursorCategory::LetterOther),
    (0x10740, 0x10755, CursorCategory::LetterOther),
    (0x10760, 0x10767, CursorCategory::LetterOther),
    (0x10780, 0x10785, CursorCategory::LetterModifier),
    (0x10787, 0x107B0, CursorCategory::LetterModifier),
    (0x107B2, 0x107BA, CursorCategory::LetterModifier),
    (0x10800, 0x10805, CursorCategory::LetterOther),
    (0x10808, 0x10808, CursorCategory::LetterOther),
    (0x1080A, 0x10835, CursorCategory::LetterOther),
    (0x10837, 0x10838, CursorCategory::LetterOther),
    (0x1083C, 0x1083C, CursorCategory::LetterOther),
    (0x1083F, 0x10855, CursorCategory::LetterOther),
    (0x10857, 0x10857, CursorCategory::PunctuationOther),
    (0x10858, 0x1085F, CursorCategory::Other),
    (0x10860, 0x10876, CursorCategory::LetterOther),
    (0x10877, 0x10878, CursorCategory::SymbolOther),
    (0x10879, 0x1087F, CursorCategory::Other),
    (0x10880, 0x1089E, CursorCategory::LetterOther),
    (0x108A7, 0x108AF, CursorCategory::Other),
    (0x108E0, 0x108F2, CursorCategory::LetterOther),
    (0x108F4, 0x108F5, CursorCategory::LetterOther),
    (0x108FB, 0x108FF, CursorCategory::Other),
    (0x10900, 0x10915, CursorCategory::LetterOther),
    (0x10916, 0x1091B, CursorCategory::Other),
    (0x1091F, 0x1091F, CursorCategory::PunctuationOther),
    (0x10920, 0x10939, CursorCategory::LetterOther),
    (0x1093F, 0x1093F, CursorCategory::PunctuationOther),
    (0x10980, 0x109B7, CursorCategory::LetterOther),
    (0x109BC, 0x109BD, CursorCategory::Other),
    (0x109BE, 0x109BF, CursorCategory::LetterOther),
    (0x109C0, 0x109CF, CursorCategory::Other),
    (0x109D2, 0x109FF, CursorCategory::Other),
    (0x10A00, 0x10A00, CursorCategory::LetterOther),
    (0x10A01, 0x10A03, CursorCategory::MarkNonspacing),
    (0x10A05, 0x10A06, CursorCategory::MarkNonspacing),
    (0x10A0C, 0x10A0F, CursorCategory::MarkNonspacing),
    (0x10A10, 0x10A13, CursorCategory::LetterOther),
    (0x10A15, 0x10A17, CursorCategory::LetterOther),
    (0x10A19, 0x10A35, CursorCategory::LetterOther),
    (0x10A38, 0x10A3A, CursorCategory::MarkNonspacing),
    (0x10A3F, 0x10A3F, CursorCategory::MarkNonspacing),
    (0x10A40, 0x10A48, CursorCategory::Other),
    (0x10A50, 0x10A58, CursorCategory::PunctuationOther),
    (0x10A60, 0x10A7C, CursorCategory::LetterOther),
    (0x10A7D, 0x10A7E, CursorCategory::Other),
    (0x10A7F, 0x10A7F, CursorCategory::PunctuationOther),
    (0x10A80, 0x10A9C, CursorCategory::LetterOther),
    (0x10A9D, 0x10A9F, CursorCategory::Other),
    (0x10AC0, 0x10AC7, CursorCategory::LetterOther),
    (0x10AC8, 0x10AC8, CursorCategory::SymbolOther),
    (0x10AC9, 0x10AE4, CursorCategory::LetterOther),
    (0x10AE5, 0x10AE6, CursorCategory::MarkNonspacing),
    (0x10AEB, 0x10AEF, CursorCategory::Other),
    (0x10AF0, 0x10AF6, CursorCategory::PunctuationOther),
    (0x10B00, 0x10B35, CursorCategory::LetterOther),
    (0x10B39, 0x10B3F, CursorCategory::PunctuationOther),
    (0x10B40, 0x10B55, CursorCategory::LetterOther),
    (0x10B58, 0x10B5F, CursorCategory::Other),
    (0x10B60, 0x10B72, CursorCategory::LetterOther),
    (0x10B78, 0x10B7F, CursorCategory::Other),
    (0x10B80, 0x10B91, CursorCategory::LetterOther),
    (0x10B99, 0x10B9C, CursorCategory::PunctuationOther),
    (0x10BA9, 0x10BAF, CursorCategory::Other),
    (0x10C00, 0x10C48, CursorCategory::LetterOther),
    (0x10C80, 0x10CB2, CursorCategory::LetterUpper),
    (0x10CC0, 0x10CF2, CursorCategory::LetterLower),
    (0x10CFA, 0x10CFF, CursorCategory::Other),
    (0x10D00, 0x10D23, CursorCategory::LetterOther),
    (0x10D24, 0x10D27, CursorCategory::MarkNonspacing),
    (0x10D30, 0x10D39, CursorCategory::Other),
    (0x10D40, 0x10D49, CursorCategory::Other),
    (0x10D4A, 0x10D4D, CursorCategory::LetterOther),
    (0x10D4E, 0x10D4E, CursorCategory::LetterModifier),
    (0x10D4F, 0x10D4F, CursorCategory::LetterOther),
    (0x10D50, 0x10D65, CursorCategory::LetterUpper),
    (0x10D69, 0x10D6D, CursorCategory::MarkNonspacing),
    (0x10D6E, 0x10D6E, CursorCategory::PunctuationDash),
    (0x10D6F, 0x10D6F, CursorCategory::LetterModifier),
    (0x10D70, 0x10D85, CursorCategory::LetterLower),
    (0x10D8E, 0x10D8F, CursorCategory::Other),
    (0x10E60, 0x10E7E, CursorCategory::Other),
    (0x10E80, 0x10EA9, CursorCategory::LetterOther),
    (0x10EAB, 0x10EAC, CursorCategory::MarkNonspacing),
    (0x10EAD, 0x10EAD, CursorCategory::PunctuationDash),
    (0x10EB0, 0x10EB1, CursorCategory::LetterOther),
    (0x10EC2, 0x10EC4, CursorCategory::LetterOther),
    (0x10EFC, 0x10EFF, CursorCategory::MarkNonspacing),
    (0x10F00, 0x10F1C, CursorCategory::LetterOther),
    (0x10F1D, 0x10F26, CursorCategory::Other),
    (0x10F27, 0x10F27, CursorCategory::LetterOther),
    (0x10F30, 0x10F45, CursorCategory::LetterOther),
    (0x10F46, 0x10F50, CursorCategory::MarkNonspacing),
    (0x10F51, 0x10F54, CursorCategory::Other),
    (0x10F55, 0x10F59, CursorCategory::PunctuationOther),
    (0x10F70, 0x10F81, CursorCategory::LetterOther),
    (0x10F82, 0x10F85, CursorCategory::MarkNonspacing),
    (0x10F86, 0x10F89, CursorCategory::PunctuationOther),
    (0x10FB0, 0x10FC4, CursorCategory::LetterOther),
    (0x10FC5, 0x10FCB, CursorCategory::Other),
    (0x10FE0, 0x10FF6, CursorCategory::LetterOther),
    (0x11000, 0x11000, CursorCategory::MarkSpacing),
    (0x11001, 0x11001, CursorCategory::MarkNonspacing),
    (0x11002, 0x11002, CursorCategory::MarkSpacing),
    (0x11003, 0x11037, CursorCategory::LetterOther),
    (0x11038, 0x11046, CursorCategory::MarkNonspacing),
    (0x11047, 0x1104D, CursorCategory::PunctuationOther),
    (0x11052, 0x1106F, CursorCategory::Other),
    (0x11070, 0x11070, CursorCategory::MarkNonspacing),
    (0x11071, 0x11072, CursorCategory::LetterOther),
    (0x11073, 0x11074, CursorCategory::MarkNonspacing),
    (0x11075, 0x11075, CursorCategory::LetterOther),
    (0x1107F, 0x11081, CursorCategory::MarkNonspacing),
    (0x11082, 0x11082, CursorCategory::MarkSpacing),
    (0x11083, 0x110AF, CursorCategory::LetterOther),
    (0x110B0, 0x110B2, CursorCategory::MarkSpacing),
    (0x110B3, 0x110B6, CursorCategory::MarkNonspacing),
    (0x110B7, 0x110B8, CursorCategory::MarkSpacing),
    (0x110B9, 0x110BA, CursorCategory::MarkNonspacing),
    (0x110BB, 0x110BC, CursorCategory::PunctuationOther),
    (0x110BD, 0x110BD, CursorCategory::Format),
    (0x110BE, 0x110C1, CursorCategory::PunctuationOther),
    (0x110C2, 0x110C2, CursorCategory::MarkNonspacing),
    (0x110CD, 0x110CD, CursorCategory::Format),
    (0x110D0, 0x110E8, CursorCategory::LetterOther),
    (0x110F0, 0x110F9, CursorCategory::Other),
    (0x11100, 0x11102, CursorCategory::MarkNonspacing),
    (0x11103, 0x11126, CursorCategory::LetterOther),
    (0x11127, 0x1112B, CursorCategory::MarkNonspacing),
    (0x1112C, 0x1112C, CursorCategory::MarkSpacing),
    (0x1112D, 0x11134, CursorCategory::MarkNonspacing),
    (0x11136, 0x1113F, CursorCategory::Other),
    (0x11140, 0x11143, CursorCategory::PunctuationOther),
    (0x11144, 0x11144, CursorCategory::LetterOther),
    (0x11145, 0x11146, CursorCategory::MarkSpacing),
    (0x11147, 0x11147, CursorCategory::LetterOther),
    (0x11150, 0x11172, CursorCategory::LetterOther),
    (0x11173, 0x11173, CursorCategory::MarkNonspacing),
    (0x11174, 0x11175, CursorCategory::PunctuationOther),
    (0x11176, 0x11176, CursorCategory::LetterOther),
    (0x11180, 0x11181, CursorCategory::MarkNonspacing),
    (0x11182, 0x11182, CursorCategory::MarkSpacing),
    (0x11183, 0x111B2, CursorCategory::LetterOther),
    (0x111B3, 0x111B5, CursorCategory::MarkSpacing),
    (0x111B6, 0x111BE, CursorCategory::MarkNonspacing),
    (0x111BF, 0x111C0, CursorCategory::MarkSpacing),
    (0x111C1, 0x111C4, CursorCategory::LetterOther),
    (0x111C5, 0x111C8, CursorCategory::PunctuationOther),
    (0x111C9, 0x111CC, CursorCategory::MarkNonspacing),
    (0x111CD, 0x111CD, CursorCategory::PunctuationOther),
    (0x111CE, 0x111CE, CursorCategory::MarkSpacing),
    (0x111CF, 0x111CF, CursorCategory::MarkNonspacing),
    (0x111D0, 0x111D9, CursorCategory::Other),
    (0x111DA, 0x111DA, CursorCategory::LetterOther),
    (0x111DB, 0x111DB, CursorCategory::PunctuationOther),
    (0x111DC, 0x111DC, CursorCategory::LetterOther),
    (0x111DD, 0x111DF, CursorCategory::PunctuationOther),
    (0x111E1, 0x111F4, CursorCategory::Other),
    (0x11200, 0x11211, CursorCategory::LetterOther),
    (0x11213, 0x1122B, CursorCategory::LetterOther),
    (0x1122C, 0x1122E, CursorCategory::MarkSpacing),
    (0x1122F, 0x11231, CursorCategory::MarkNonspacing),
    (0x11232, 0x11233, CursorCategory::MarkSpacing),
    (0x11234, 0x11234, CursorCategory::MarkNonspacing),
    (0x11235, 0x11235, CursorCategory::MarkSpacing),
    (0x11236, 0x11237, CursorCategory::MarkNonspacing),
    (0x11238, 0x1123D, CursorCategory::PunctuationOther),
    (0x1123E, 0x1123E, CursorCategory::MarkNonspacing),
    (0x1123F, 0x11240, CursorCategory::LetterOther),
    (0x11241, 0x11241, CursorCategory::MarkNonspacing),
    (0x11280, 0x11286, CursorCategory::LetterOther),
    (0x11288, 0x11288, CursorCategory::LetterOther),
    (0x1128A, 0x1128D, CursorCategory::LetterOther),
    (0x1128F, 0x1129D, CursorCategory::LetterOther),
    (0x1129F, 0x112A8, CursorCategory::LetterOther),
    (0x112A9, 0x112A9, CursorCategory::PunctuationOther),
    (0x112B0, 0x112DE, CursorCategory::LetterOther),
    (0x112DF, 0x112DF, CursorCategory::MarkNonspacing),
    (0x112E0, 0x112E2, CursorCategory::MarkSpacing),
    (0x112E3, 0x112EA, CursorCategory::MarkNonspacing),
    (0x112F0, 0x112F9, CursorCategory::Other),
    (0x11300, 0x11301, CursorCategory::MarkNonspacing),
    (0x11302, 0x11303, CursorCategory::MarkSpacing),
    (0x11305, 0x1130C, CursorCategory::LetterOther),
    (0x1130F, 0x11310, CursorCategory::LetterOther),
    (0x11313, 0x11328, CursorCategory::LetterOther),
    (0x1132A, 0x11330, CursorCategory::LetterOther),
    (0x11332, 0x11333, CursorCategory::LetterOther),
    (0x11335, 0x11339, CursorCategory::LetterOther),
    (0x1133B, 0x1133C, CursorCategory::MarkNonspacing),
    (0x1133D, 0x1133D, CursorCategory::LetterOther),
    (0x1133E, 0x1133F, CursorCategory::MarkSpacing),
    (0x11340, 0x11340, CursorCategory::MarkNonspacing),
    (0x11341, 0x11344, CursorCategory::MarkSpacing),
    (0x11347, 0x11348, CursorCategory::MarkSpacing),
    (0x1134B, 0x1134D, CursorCategory::MarkSpacing),
    (0x11350, 0x11350, CursorCategory::LetterOther),
    (0x11357, 0x11357, CursorCategory::MarkSpacing),
    (0x1135D, 0x11361, CursorCategory::LetterOther),
    (0x11362, 0x11363, CursorCategory::MarkSpacing),
    (0x11366, 0x1136C, CursorCategory::MarkNonspacing),
    (0x11370, 0x11374, CursorCategory::MarkNonspacing),
    (0x11380, 0x11389, CursorCategory::LetterOther),
    (0x1138B, 0x1138B, CursorCategory::LetterOther),
    (0x1138E, 0x1138E, CursorCategory::LetterOther),
    (0x11390, 0x113B5, CursorCategory::LetterOther),
    (0x113B7, 0x113B7, CursorCategory::LetterOther),
    (0x113B8, 0x113BA, CursorCategory::MarkSpacing),
    (0x113BB, 0x113C0, CursorCategory::MarkNonspacing),
    (0x113C2, 0x113C2, CursorCategory::MarkSpacing),
    (0x113C5, 0x113C5, CursorCategory::MarkSpacing),
    (0x113C7, 0x113CA, CursorCategory::MarkSpacing),
    (0x113CC, 0x113CD, CursorCategory::MarkSpacing),
    (0x113CE, 0x113CE, CursorCategory::MarkNonspacing),
    (0x113CF, 0x113CF, CursorCategory::MarkSpacing),
    (0x113D0, 0x113D0, CursorCategory::MarkNonspacing),
    (0x113D1, 0x113D1, CursorCategory::LetterOther),
    (0x113D2, 0x113D2, CursorCategory::MarkNonspacing),
    (0x113D3, 0x113D3, CursorCategory::LetterOther),
    (0x113D4, 0x113D5, CursorCategory::PunctuationOther),
    (0x113D7, 0x113D8, CursorCategory::PunctuationOther),
    (0x113E1, 0x113E2, CursorCategory::MarkNonspacing),
    (0x11400, 0x11434, CursorCategory::LetterOther),
    (0x11435, 0x11437, CursorCategory::MarkSpacing),
    (0x11438, 0x1143F, CursorCategory::MarkNonspacing),
    (0x11440, 0x11441, CursorCategory::MarkSpacing),
    (0x11442, 0x11444, CursorCategory::MarkNonspacing),
    (0x11445, 0x11445, CursorCategory::MarkSpacing),
    (0x11446, 0x11446, CursorCategory::MarkNonspacing),
    (0x11447, 0x1144A, CursorCategory::LetterOther),
    (0x1144B, 0x1144F, CursorCategory::PunctuationOther),
    (0x11450, 0x11459, CursorCategory::Other),
    (0x1145A, 0x1145B, CursorCategory::PunctuationOther),
    (0x1145D, 0x1145D, CursorCategory::PunctuationOther),
    (0x1145E, 0x1145E, CursorCategory::MarkNonspacing),
    (0x1145F, 0x11461, CursorCategory::LetterOther),
    (0x11480, 0x114AF, CursorCategory::LetterOther),
    (0x114B0, 0x114B2, CursorCategory::MarkSpacing),
    (0x114B3, 0x114B8, CursorCategory::MarkNonspacing),
    (0x114B9, 0x114B9, CursorCategory::MarkSpacing),
    (0x114BA, 0x114BA, CursorCategory::MarkNonspacing),
    (0x114BB, 0x114BE, CursorCategory::MarkSpacing),
    (0x114BF, 0x114C0, CursorCategory::MarkNonspacing),
    (0x114C1, 0x114C1, CursorCategory::MarkSpacing),
    (0x114C2, 0x114C3, CursorCategory::MarkNonspacing),
    (0x114C4, 0x114C5, CursorCategory::LetterOther),
    (0x114C6, 0x114C6, CursorCategory::PunctuationOther),
    (0x114C7, 0x114C7, CursorCategory::LetterOther),
    (0x114D0, 0x114D9, CursorCategory::Other),
    (0x11580, 0x115AE, CursorCategory::LetterOther),
    (0x115AF, 0x115B1, CursorCategory::MarkSpacing),
    (0x115B2, 0x115B5, CursorCategory::MarkNonspacing),
    (0x115B8, 0x115BB, CursorCategory::MarkSpacing),
    (0x115BC, 0x115BD, CursorCategory::MarkNonspacing),
    (0x115BE, 0x115BE, CursorCategory::MarkSpacing),
    (0x115BF, 0x115C0, CursorCategory::MarkNonspacing),
    (0x115C1, 0x115D7, CursorCategory::PunctuationOther),
    (0x115D8, 0x115DB, CursorCategory::LetterOther),
    (0x115DC, 0x115DD, CursorCategory::MarkNonspacing),
    (0x11600, 0x1162F, CursorCategory::LetterOther),
    (0x11630, 0x11632, CursorCategory::MarkSpacing),
    (0x11633, 0x1163A, CursorCategory::MarkNonspacing),
    (0x1163B, 0x1163C, CursorCategory::MarkSpacing),
    (0x1163D, 0x1163D, CursorCategory::MarkNonspacing),
    (0x1163E, 0x1163E, CursorCategory::MarkSpacing),
    (0x1163F, 0x11640, CursorCategory::MarkNonspacing),
    (0x11641, 0x11643, CursorCategory::PunctuationOther),
    (0x11644, 0x11644, CursorCategory::LetterOther),
    (0x11650, 0x11659, CursorCategory::Other),
    (0x11660, 0x1166C, CursorCategory::PunctuationOther),
    (0x11680, 0x116AA, CursorCategory::LetterOther),
    (0x116AB, 0x116AB, CursorCategory::MarkNonspacing),
    (0x116AC, 0x116AC, CursorCategory::MarkSpacing),
    (0x116AD, 0x116AD, CursorCategory::MarkNonspacing),
    (0x116AE, 0x116AF, CursorCategory::MarkSpacing),
    (0x116B0, 0x116B5, CursorCategory::MarkNonspacing),
    (0x116B6, 0x116B6, CursorCategory::MarkSpacing),
    (0x116B7, 0x116B7, CursorCategory::MarkNonspacing),
    (0x116B8, 0x116B8, CursorCategory::LetterOther),
    (0x116B9, 0x116B9, CursorCategory::PunctuationOther),
    (0x116C0, 0x116C9, CursorCategory::Other),
    (0x116D0, 0x116E3, CursorCategory::Other),
    (0x11700, 0x1171A, CursorCategory::LetterOther),
    (0x1171D, 0x1171D, CursorCategory::MarkNonspacing),
    (0x1171E, 0x1171E, CursorCategory::MarkSpacing),
    (0x1171F, 0x1171F, CursorCategory::MarkNonspacing),
    (0x11720, 0x11721, CursorCategory::MarkSpacing),
    (0x11722, 0x11725, CursorCategory::MarkNonspacing),
    (0x11726, 0x11726, CursorCategory::MarkSpacing),
    (0x11727, 0x1172B, CursorCategory::MarkNonspacing),
    (0x11730, 0x1173B, CursorCategory::Other),
    (0x1173C, 0x1173E, CursorCategory::PunctuationOther),
    (0x1173F, 0x1173F, CursorCategory::SymbolOther),
    (0x11740, 0x11746, CursorCategory::LetterOther),
    (0x11800, 0x1182B, CursorCategory::LetterOther),
    (0x1182C, 0x1182E, CursorCategory::MarkSpacing),
    (0x1182F, 0x11837, CursorCategory::MarkNonspacing),
    (0x11838, 0x11838, CursorCategory::MarkSpacing),
    (0x11839, 0x1183A, CursorCategory::MarkNonspacing),
    (0x1183B, 0x1183B, CursorCategory::PunctuationOther),
    (0x118A0, 0x118BF, CursorCategory::LetterUpper),
    (0x118C0, 0x118DF, CursorCategory::LetterLower),
    (0x118E0, 0x118F2, CursorCategory::Other),
    (0x118FF, 0x11906, CursorCategory::LetterOther),
    (0x11909, 0x11909, CursorCategory::LetterOther),
    (0x1190C, 0x11913, CursorCategory::LetterOther),
    (0x11915, 0x11916, CursorCategory::LetterOther),
    (0x11918, 0x1192F, CursorCategory::LetterOther),
    (0x11930, 0x11935, CursorCategory::MarkSpacing),
    (0x11937, 0x11938, CursorCategory::MarkSpacing),
    (0x1193B, 0x1193C, CursorCategory::MarkNonspacing),
    (0x1193D, 0x1193D, CursorCategory::MarkSpacing),
    (0x1193E, 0x1193E, CursorCategory::MarkNonspacing),
    (0x1193F, 0x1193F, CursorCategory::LetterOther),
    (0x11940, 0x11940, CursorCategory::MarkSpacing),
    (0x11941, 0x11941, CursorCategory::LetterOther),
    (0x11942, 0x11942, CursorCategory::MarkSpacing),
    (0x11943, 0x11943, CursorCategory::MarkNonspacing),
    (0x11944, 0x11946, CursorCategory::PunctuationOther),
    (0x11950, 0x11959, CursorCategory::Other),
    (0x119A0, 0x119A7, CursorCategory::LetterOther),
    (0x119AA, 0x119D0, CursorCategory::LetterOther),
    (0x119D1, 0x119D3, CursorCategory::MarkSpacing),
    (0x119D4, 0x119D7, CursorCategory::MarkNonspacing),
    (0x119DA, 0x119DB, CursorCategory::MarkNonspacing),
    (0x119DC, 0x119DF, CursorCategory::MarkSpacing),
    (0x119E0, 0x119E0, CursorCategory::MarkNonspacing),
    (0x119E1, 0x119E1, CursorCategory::LetterOther),
    (0x119E2, 0x119E2, CursorCategory::PunctuationOther),
    (0x119E3, 0x119E3, CursorCategory::LetterOther),
    (0x119E4, 0x119E4, CursorCategory::MarkSpacing),
    (0x11A00, 0x11A00, CursorCategory::LetterOther),
    (0x11A01, 0x11A0A, CursorCategory::MarkNonspacing),
    (0x11A0B, 0x11A32, CursorCategory::LetterOther),
    (0x11A33, 0x11A38, CursorCategory::MarkNonspacing),
    (0x11A39, 0x11A39, CursorCategory::MarkSpacing),
    (0x11A3A, 0x11A3A, CursorCategory::LetterOther),
    (0x11A3B, 0x11A3E, CursorCategory::MarkNonspacing),
    (0x11A3F, 0x11A46, CursorCategory::PunctuationOther),
    (0x11A47, 0x11A47, CursorCategory::MarkNonspacing),
    (0x11A50, 0x11A50, CursorCategory::LetterOther),
    (0x11A51, 0x11A56, CursorCategory::MarkNonspacing),
    (0x11A57, 0x11A58, CursorCategory::MarkSpacing),
    (0x11A59, 0x11A5B, CursorCategory::MarkNonspacing),
    (0x11A5C, 0x11A89, CursorCategory::LetterOther),
    (0x11A8A, 0x11A96, CursorCategory::MarkNonspacing),
    (0x11A97, 0x11A97, CursorCategory::MarkSpacing),
    (0x11A98, 0x11A99, CursorCategory::MarkNonspacing),
    (0x11A9A, 0x11A9C, CursorCategory::PunctuationOther),
    (0x11A9D, 0x11A9D, CursorCategory::LetterOther),
    (0x11A9E, 0x11AA2, CursorCategory::PunctuationOther),
    (0x11AB0, 0x11AF8, CursorCategory::LetterOther),
    (0x11B00, 0x11B09, CursorCategory::PunctuationOther),
    (0x11BC0, 0x11BE0, CursorCategory::LetterOther),
    (0x11BE1, 0x11BE1, CursorCategory::PunctuationOther),
    (0x11BF0, 0x11BF9, CursorCategory::Other),
    (0x11C00, 0x11C08, CursorCategory::LetterOther),
    (0x11C0A, 0x11C2E, CursorCategory::LetterOther),
    (0x11C2F, 0x11C2F, CursorCategory::MarkSpacing),
    (0x11C30, 0x11C36, CursorCategory::MarkNonspacing),
    (0x11C38, 0x11C3D, CursorCategory::MarkNonspacing),
    (0x11C3E, 0x11C3E, CursorCategory::MarkSpacing),
    (0x11C3F, 0x11C3F, CursorCategory::MarkNonspacing),
    (0x11C40, 0x11C40, CursorCategory::LetterOther),
    (0x11C41, 0x11C45, CursorCategory::PunctuationOther),
    (0x11C50, 0x11C6C, CursorCategory::Other),
    (0x11C70, 0x11C71, CursorCategory::PunctuationOther),
    (0x11C72, 0x11C8F, CursorCategory::LetterOther),
    (0x11C92, 0x11CA7, CursorCategory::MarkNonspacing),
    (0x11CA9, 0x11CA9, CursorCategory::MarkSpacing),
    (0x11CAA, 0x11CB0, CursorCategory::MarkNonspacing),
    (0x11CB1, 0x11CB1, CursorCategory::MarkSpacing),
    (0x11CB2, 0x11CB3, CursorCategory::MarkNonspacing),
    (0x11CB4, 0x11CB4, CursorCategory::MarkSpacing),
    (0x11CB5, 0x11CB6, CursorCategory::MarkNonspacing),
    (0x11D00, 0x11D06, CursorCategory::LetterOther),
    (0x11D08, 0x11D09, CursorCategory::LetterOther),
    (0x11D0B, 0x11D30, CursorCategory::LetterOther),
    (0x11D31, 0x11D36, CursorCategory::MarkNonspacing),
    (0x11D3A, 0x11D3A, CursorCategory::MarkNonspacing),
    (0x11D3C, 0x11D3D, CursorCategory::MarkNonspacing),
    (0x11D3F, 0x11D45, CursorCategory::MarkNonspacing),
    (0x11D46, 0x11D46, CursorCategory::LetterOther),
    (0x11D47, 0x11D47, CursorCategory::MarkNonspacing),
    (0x11D50, 0x11D59, CursorCategory::Other),
    (0x11D60, 0x11D65, CursorCategory::LetterOther),
    (0x11D67, 0x11D68, CursorCategory::LetterOther),
    (0x11D6A, 0x11D89, CursorCategory::LetterOther),
    (0x11D8A, 0x11D8E, CursorCategory::MarkSpacing),
    (0x11D90, 0x11D91, CursorCategory::MarkNonspacing),
    (0x11D93, 0x11D94, CursorCategory::MarkSpacing),
    (0x11D95, 0x11D95, CursorCategory::MarkNonspacing),
    (0x11D96, 0x11D96, CursorCategory::MarkSpacing),
    (0x11D97, 0x11D97, CursorCategory::MarkNonspacing),
    (0x11D98, 0x11D98, CursorCategory::LetterOther),
    (0x11DA0, 0x11DA9, CursorCategory::Other),
    (0x11EE0, 0x11EF2, CursorCategory::LetterOther),
    (0x11EF3, 0x11EF4, CursorCategory::MarkNonspacing),
    (0x11EF5, 0x11EF6, CursorCategory::MarkSpacing),
    (0x11EF7, 0x11EF8, CursorCategory::PunctuationOther),
    (0x11F00, 0x11F01, CursorCategory::MarkNonspacing),
    (0x11F02, 0x11F02, CursorCategory::LetterOther),
    (0x11F03, 0x11F03, CursorCategory::MarkSpacing),
    (0x11F04, 0x11F10, CursorCategory::LetterOther),
    (0x11F12, 0x11F33, CursorCategory::LetterOther),
    (0x11F34, 0x11F35, CursorCategory::MarkSpacing),
    (0x11F36, 0x11F3A, CursorCategory::MarkNonspacing),
    (0x11F3E, 0x11F3F, CursorCategory::MarkSpacing),
    (0x11F40, 0x11F40, CursorCategory::MarkNonspacing),
    (0x11F41, 0x11F41, CursorCategory::MarkSpacing),
    (0x11F42, 0x11F42, CursorCategory::MarkNonspacing),
    (0x11F43, 0x11F4F, CursorCategory::PunctuationOther),
    (0x11F50, 0x11F59, CursorCategory::Other),
    (0x11F5A, 0x11F5A, CursorCategory::MarkNonspacing),
    (0x11FB0, 0x11FB0, CursorCategory::LetterOther),
    (0x11FC0, 0x11FD4, CursorCategory::Other),
    (0x11FD5, 0x11FDC, CursorCategory::SymbolOther),
    (0x11FDD, 0x11FE0, CursorCategory::Other),
    (0x11FE1, 0x11FF1, CursorCategory::SymbolOther),
    (0x11FFF, 0x11FFF, CursorCategory::PunctuationOther),
    (0x12000, 0x12399, CursorCategory::LetterOther),
    (0x12400, 0x1246E, CursorCategory::NumberLetter),
    (0x12470, 0x12474, CursorCategory::PunctuationOther),
    (0x12480, 0x12543, CursorCategory::LetterOther),
    (0x12F90, 0x12FF0, CursorCategory::LetterOther),
    (0x12FF1, 0x12FF2, CursorCategory::PunctuationOther),
    (0x13000, 0x1342F, CursorCategory::LetterOther),
    (0x13430, 0x1343F, CursorCategory::Format),
    (0x13440, 0x13440, CursorCategory::MarkNonspacing),
    (0x13441, 0x13446, CursorCategory::LetterOther),
    (0x13447, 0x13455, CursorCategory::MarkNonspacing),
    (0x13460, 0x143FA, CursorCategory::LetterOther),
    (0x14400, 0x14646, CursorCategory::LetterOther),
    (0x16100, 0x1611D, CursorCategory::LetterOther),
    (0x1611E, 0x16129, CursorCategory::MarkNonspacing),
    (0x1612A, 0x1612C, CursorCategory::MarkSpacing),
    (0x1612D, 0x1612F, CursorCategory::MarkNonspacing),
    (0x16130, 0x16139, CursorCategory::Other),
    (0x16800, 0x16A38, CursorCategory::LetterOther),
    (0x16A40, 0x16A5E, CursorCategory::LetterOther),
    (0x16A60, 0x16A69, CursorCategory::Other),
    (0x16A6E, 0x16A6F, CursorCategory::PunctuationOther),
    (0x16A70, 0x16ABE, CursorCategory::LetterOther),
    (0x16AC0, 0x16AC9, CursorCategory::Other),
    (0x16AD0, 0x16AED, CursorCategory::LetterOther),
    (0x16AF0, 0x16AF4, CursorCategory::MarkNonspacing),
    (0x16AF5, 0x16AF5, CursorCategory::PunctuationOther),
    (0x16B00, 0x16B2F, CursorCategory::LetterOther),
    (0x16B30, 0x16B36, CursorCategory::MarkNonspacing),
    (0x16B37, 0x16B3B, CursorCategory::PunctuationOther),
    (0x16B3C, 0x16B3F, CursorCategory::SymbolOther),
    (0x16B40, 0x16B43, CursorCategory::LetterModifier),
    (0x16B44, 0x16B44, CursorCategory::PunctuationOther),
    (0x16B45, 0x16B45, CursorCategory::SymbolOther),
    (0x16B50, 0x16B59, CursorCategory::Other),
    (0x16B5B, 0x16B61, CursorCategory::Other),
    (0x16B63, 0x16B77, CursorCategory::LetterOther),
    (0x16B7D, 0x16B8F, CursorCategory::LetterOther),
    (0x16D40, 0x16D42, CursorCategory::LetterModifier),
    (0x16D43, 0x16D6A, CursorCategory::LetterOther),
    (0x16D6B, 0x16D6C, CursorCategory::LetterModifier),
    (0x16D6D, 0x16D6F, CursorCategory::PunctuationOther),
    (0x16D70, 0x16D79, CursorCategory::Other),
    (0x16E40, 0x16E5F, CursorCategory::LetterUpper),
    (0x16E60, 0x16E7F, CursorCategory::LetterLower),
    (0x16E80, 0x16E96, CursorCategory::Other),
    (0x16E97, 0x16E9A, CursorCategory::PunctuationOther),
    (0x16F00, 0x16F4A, CursorCategory::LetterOther),
    (0x16F4F, 0x16F4F, CursorCategory::MarkNonspacing),
    (0x16F50, 0x16F50, CursorCategory::LetterOther),
    (0x16F51, 0x16F87, CursorCategory::MarkSpacing),
    (0x16F8F, 0x16F92, CursorCategory::MarkNonspacing),
    (0x16F93, 0x16F9F, CursorCategory::LetterModifier),
    (0x16FE0, 0x16FE1, CursorCategory::LetterModifier),
    (0x16FE2, 0x16FE2, CursorCategory::PunctuationOther),
    (0x16FE3, 0x16FE3, CursorCategory::LetterModifier),
    (0x16FE4, 0x16FE4, CursorCategory::MarkNonspacing),
    (0x16FF0, 0x16FF1, CursorCategory::MarkSpacing),
    (0x17000, 0x187F7, CursorCategory::LetterOther),
    (0x18800, 0x18CD5, CursorCategory::LetterOther),
    (0x18CFF, 0x18D08, CursorCategory::LetterOther),
    (0x1AFF0, 0x1AFF3, CursorCategory::LetterModifier),
    (0x1AFF5, 0x1AFFB, CursorCategory::LetterModifier),
    (0x1AFFD, 0x1AFFE, CursorCategory::LetterModifier),
    (0x1B000, 0x1B122, CursorCategory::LetterOther),
    (0x1B132, 0x1B132, CursorCategory::LetterOther),
    (0x1B150, 0x1B152, CursorCategory::LetterOther),
    (0x1B155, 0x1B155, CursorCategory::LetterOther),
    (0x1B164, 0x1B167, CursorCategory::LetterOther),
    (0x1B170, 0x1B2FB, CursorCategory::LetterOther),
    (0x1BC00, 0x1BC6A, CursorCategory::LetterOther),
    (0x1BC70, 0x1BC7C, CursorCategory::LetterOther),
    (0x1BC80, 0x1BC88, CursorCategory::LetterOther),
    (0x1BC90, 0x1BC99, CursorCategory::LetterOther),
    (0x1BC9C, 0x1BC9C, CursorCategory::SymbolOther),
    (0x1BC9D, 0x1BC9E, CursorCategory::MarkNonspacing),
    (0x1BC9F, 0x1BC9F, CursorCategory::PunctuationOther),
    (0x1BCA0, 0x1BCA3, CursorCategory::Format),
    (0x1CC00, 0x1CCEF, CursorCategory::SymbolOther),
    (0x1CCF0, 0x1CCF9, CursorCategory::Other),
    (0x1CD00, 0x1CEB3, CursorCategory::SymbolOther),
    (0x1CF00, 0x1CF2D, CursorCategory::MarkNonspacing),
    (0x1CF30, 0x1CF46, CursorCategory::MarkNonspacing),
    (0x1CF50, 0x1CFC3, CursorCategory::SymbolOther),
    (0x1D000, 0x1D0F5, CursorCategory::SymbolOther),
    (0x1D100, 0x1D126, CursorCategory::SymbolOther),
    (0x1D129, 0x1D164, CursorCategory::SymbolOther),
    (0x1D165, 0x1D166, CursorCategory::MarkSpacing),
    (0x1D167, 0x1D169, CursorCategory::MarkNonspacing),
    (0x1D16A, 0x1D16C, CursorCategory::SymbolOther),
    (0x1D16D, 0x1D172, CursorCategory::MarkSpacing),
    (0x1D173, 0x1D17A, CursorCategory::Format),
    (0x1D17B, 0x1D182, CursorCategory::MarkNonspacing),
    (0x1D183, 0x1D184, CursorCategory::SymbolOther),
    (0x1D185, 0x1D18B, CursorCategory::MarkNonspacing),
    (0x1D18C, 0x1D1A9, CursorCategory::SymbolOther),
    (0x1D1AA, 0x1D1AD, CursorCategory::MarkNonspacing),
    (0x1D1AE, 0x1D1EA, CursorCategory::SymbolOther),
    (0x1D200, 0x1D241, CursorCategory::SymbolOther),
    (0x1D242, 0x1D244, CursorCategory::MarkNonspacing),
    (0x1D245, 0x1D245, CursorCategory::SymbolOther),
    (0x1D2C0, 0x1D2D3, CursorCategory::Other),
    (0x1D2E0, 0x1D2F3, CursorCategory::Other),
    (0x1D300, 0x1D356, CursorCategory::SymbolOther),
    (0x1D360, 0x1D378, CursorCategory::Other),
    (0x1D400, 0x1D419, CursorCategory::LetterUpper),
    (0x1D41A, 0x1D433, CursorCategory::LetterLower),
    (0x1D434, 0x1D44D, CursorCategory::LetterUpper),
    (0x1D44E, 0x1D454, CursorCategory::LetterLower),
    (0x1D456, 0x1D467, CursorCategory::LetterLower),
    (0x1D468, 0x1D481, CursorCategory::LetterUpper),
    (0x1D482, 0x1D49B, CursorCategory::LetterLower),
    (0x1D49C, 0x1D49C, CursorCategory::LetterUpper),
    (0x1D49E, 0x1D49F, CursorCategory::LetterUpper),
    (0x1D4A2, 0x1D4A2, CursorCategory::LetterUpper),
    (0x1D4A5, 0x1D4A6, CursorCategory::LetterUpper),
    (0x1D4A9, 0x1D4AC, CursorCategory::LetterUpper),
    (0x1D4AE, 0x1D4B5, CursorCategory::LetterUpper),
    (0x1D4B6, 0x1D4B9, CursorCategory::LetterLower),
    (0x1D4BB, 0x1D4BB, CursorCategory::LetterLower),
    (0x1D4BD, 0x1D4C3, CursorCategory::LetterLower),
    (0x1D4C5, 0x1D4CF, CursorCategory::LetterLower),
    (0x1D4D0, 0x1D4E9, CursorCategory::LetterUpper),
    (0x1D4EA, 0x1D503, CursorCategory::LetterLower),
    (0x1D504, 0x1D505, CursorCategory::LetterUpper),
    (0x1D507, 0x1D50A, CursorCategory::LetterUpper),
    (0x1D50D, 0x1D514, CursorCategory::LetterUpper),
    (0x1D516, 0x1D51C, CursorCategory::LetterUpper),
    (0x1D51E, 0x1D537, CursorCategory::LetterLower),
    (0x1D538, 0x1D539, CursorCategory::LetterUpper),
    (0x1D53B, 0x1D53E, CursorCategory::LetterUpper),
    (0x1D540, 0x1D544, CursorCategory::LetterUpper),
    (0x1D546, 0x1D546, CursorCategory::LetterUpper),
    (0x1D54A, 0x1D550, CursorCategory::LetterUpper),
    (0x1D552, 0x1D56B, CursorCategory::LetterLower),
    (0x1D56C, 0x1D585, CursorCategory::LetterUpper),
    (0x1D586, 0x1D59F, CursorCategory::LetterLower),
    (0x1D5A0, 0x1D5B9, CursorCategory::LetterUpper),
    (0x1D5BA, 0x1D5D3, CursorCategory::LetterLower),
    (0x1D5D4, 0x1D5ED, CursorCategory::LetterUpper),
    (0x1D5EE, 0x1D607, CursorCategory::LetterLower),
    (0x1D608, 0x1D621, CursorCategory::LetterUpper),
    (0x1D622, 0x1D63B, CursorCategory::LetterLower),
    (0x1D63C, 0x1D655, CursorCategory::LetterUpper),
    (0x1D656, 0x1D66F, CursorCategory::LetterLower),
    (0x1D670, 0x1D689, CursorCategory::LetterUpper),
    (0x1D68A, 0x1D6A5, CursorCategory::LetterLower),
    (0x1D6A8, 0x1D6C0, CursorCategory::LetterUpper),
    (0x1D6C1, 0x1D6C1, CursorCategory::Other),
    (0x1D6C2, 0x1D6DA, CursorCategory::LetterLower),
    (0x1D6DB, 0x1D6DB, CursorCategory::Other),
    (0x1D6DC, 0x1D6E1, CursorCategory::LetterLower),
    (0x1D6E2, 0x1D6FA, CursorCategory::LetterUpper),
    (0x1D6FB, 0x1D6FB, CursorCategory::Other),
    (0x1D6FC, 0x1D714, CursorCategory::LetterLower),
    (0x1D715, 0x1D715, CursorCategory::Other),
    (0x1D716, 0x1D71B, CursorCategory::LetterLower),
    (0x1D71C, 0x1D734, CursorCategory::LetterUpper),
    (0x1D735, 0x1D735, CursorCategory::Other),
    (0x1D736, 0x1D74E, CursorCategory::LetterLower),
    (0x1D74F, 0x1D74F, CursorCategory::Other),
    (0x1D750, 0x1D755, CursorCategory::LetterLower),
    (0x1D756, 0x1D76E, CursorCategory::LetterUpper),
    (0x1D76F, 0x1D76F, CursorCategory::Other),
    (0x1D770, 0x1D788, CursorCategory::LetterLower),
    (0x1D789, 0x1D789, CursorCategory::Other),
    (0x1D78A, 0x1D78F, CursorCategory::LetterLower),
    (0x1D790, 0x1D7A8, CursorCategory::LetterUpper),
    (0x1D7A9, 0x1D7A9, CursorCategory::Other),
    (0x1D7AA, 0x1D7C2, CursorCategory::LetterLower),
    (0x1D7C3, 0x1D7C3, CursorCategory::Other),
    (0x1D7C4, 0x1D7C9, CursorCategory::LetterLower),
    (0x1D7CA, 0x1D7CA, CursorCategory::LetterUpper),
    (0x1D7CB, 0x1D7CB, CursorCategory::LetterLower),
    (0x1D7CE, 0x1D7FF, CursorCategory::Other),
    (0x1D800, 0x1D9FF, CursorCategory::SymbolOther),
    (0x1DA00, 0x1DA36, CursorCategory::MarkNonspacing),
    (0x1DA37, 0x1DA3A, CursorCategory::SymbolOther),
    (0x1DA3B, 0x1DA6C, CursorCategory::MarkNonspacing),
    (0x1DA6D, 0x1DA74, CursorCategory::SymbolOther),
    (0x1DA75, 0x1DA75, CursorCategory::MarkNonspacing),
    (0x1DA76, 0x1DA83, CursorCategory::SymbolOther),
    (0x1DA84, 0x1DA84, CursorCategory::MarkNonspacing),
    (0x1DA85, 0x1DA86, CursorCategory::SymbolOther),
    (0x1DA87, 0x1DA8B, CursorCategory::PunctuationOther),
    (0x1DA9B, 0x1DA9F, CursorCategory::MarkNonspacing),
    (0x1DAA1, 0x1DAAF, CursorCategory::MarkNonspacing),
    (0x1DF00, 0x1DF09, CursorCategory::LetterLower),
    (0x1DF0A, 0x1DF0A, CursorCategory::LetterOther),
    (0x1DF0B, 0x1DF1E, CursorCategory::LetterLower),
    (0x1DF25, 0x1DF2A, CursorCategory::LetterLower),
    (0x1E000, 0x1E006, CursorCategory::MarkNonspacing),
    (0x1E008, 0x1E018, CursorCategory::MarkNonspacing),
    (0x1E01B, 0x1E021, CursorCategory::MarkNonspacing),
    (0x1E023, 0x1E024, CursorCategory::MarkNonspacing),
    (0x1E026, 0x1E02A, CursorCategory::MarkNonspacing),
    (0x1E030, 0x1E06D, CursorCategory::LetterModifier),
    (0x1E08F, 0x1E08F, CursorCategory::MarkNonspacing),
    (0x1E100, 0x1E12C, CursorCategory::LetterOther),
    (0x1E130, 0x1E136, CursorCategory::MarkNonspacing),
    (0x1E137, 0x1E13D, CursorCategory::LetterModifier),
    (0x1E140, 0x1E149, CursorCategory::Other),
    (0x1E14E, 0x1E14E, CursorCategory::LetterOther),
    (0x1E14F, 0x1E14F, CursorCategory::SymbolOther),
    (0x1E290, 0x1E2AD, CursorCategory::LetterOther),
    (0x1E2AE, 0x1E2AE, CursorCategory::MarkNonspacing),
    (0x1E2C0, 0x1E2EB, CursorCategory::LetterOther),
    (0x1E2EC, 0x1E2EF, CursorCategory::MarkNonspacing),
    (0x1E2F0, 0x1E2F9, CursorCategory::Other),
    (0x1E2FF, 0x1E2FF, CursorCategory::Other),
    (0x1E4D0, 0x1E4EA, CursorCategory::LetterOther),
    (0x1E4EB, 0x1E4EB, CursorCategory::LetterModifier),
    (0x1E4EC, 0x1E4EF, CursorCategory::MarkNonspacing),
    (0x1E4F0, 0x1E4F9, CursorCategory::Other),
    (0x1E5D0, 0x1E5ED, CursorCategory::LetterOther),
    (0x1E5EE, 0x1E5EF, CursorCategory::MarkNonspacing),
    (0x1E5F0, 0x1E5F0, CursorCategory::LetterOther),
    (0x1E5F1, 0x1E5FA, CursorCategory::Other),
    (0x1E5FF, 0x1E5FF, CursorCategory::PunctuationOther),
    (0x1E7E0, 0x1E7E6, CursorCategory::LetterOther),
    (0x1E7E8, 0x1E7EB, CursorCategory::LetterOther),
    (0x1E7ED, 0x1E7EE, CursorCategory::LetterOther),
    (0x1E7F0, 0x1E7FE, CursorCategory::LetterOther),
    (0x1E800, 0x1E8C4, CursorCategory::LetterOther),
    (0x1E8C7, 0x1E8CF, CursorCategory::Other),
    (0x1E8D0, 0x1E8D6, CursorCategory::MarkNonspacing),
    (0x1E900, 0x1E921, CursorCategory::LetterUpper),
    (0x1E922, 0x1E943, CursorCategory::LetterLower),
    (0x1E944, 0x1E94A, CursorCategory::MarkNonspacing),
    (0x1E94B, 0x1E94B, CursorCategory::LetterModifier),
    (0x1E950, 0x1E959, CursorCategory::Other),
    (0x1E95E, 0x1E95F, CursorCategory::PunctuationOther),
    (0x1EC71, 0x1ECAB, CursorCategory::Other),
    (0x1ECAC, 0x1ECAC, CursorCategory::SymbolOther),
    (0x1ECAD, 0x1ECB4, CursorCategory::Other),
    (0x1ED01, 0x1ED2D, CursorCategory::Other),
    (0x1ED2E, 0x1ED2E, CursorCategory::SymbolOther),
    (0x1ED2F, 0x1ED3D, CursorCategory::Other),
    (0x1EE00, 0x1EE03, CursorCategory::LetterOther),
    (0x1EE05, 0x1EE1F, CursorCategory::LetterOther),
    (0x1EE21, 0x1EE22, CursorCategory::LetterOther),
    (0x1EE24, 0x1EE24, CursorCategory::LetterOther),
    (0x1EE27, 0x1EE27, CursorCategory::LetterOther),
    (0x1EE29, 0x1EE32, CursorCategory::LetterOther),
    (0x1EE34, 0x1EE37, CursorCategory::LetterOther),
    (0x1EE39, 0x1EE39, CursorCategory::LetterOther),
    (0x1EE3B, 0x1EE3B, CursorCategory::LetterOther),
    (0x1EE42, 0x1EE42, CursorCategory::LetterOther),
    (0x1EE47, 0x1EE47, CursorCategory::LetterOther),
    (0x1EE49, 0x1EE49, CursorCategory::LetterOther),
    (0x1EE4B, 0x1EE4B, CursorCategory::LetterOther),
    (0x1EE4D, 0x1EE4F, CursorCategory::LetterOther),
    (0x1EE51, 0x1EE52, CursorCategory::LetterOther),
    (0x1EE54, 0x1EE54, CursorCategory::LetterOther),
    (0x1EE57, 0x1EE57, CursorCategory::LetterOther),
    (0x1EE59, 0x1EE59, CursorCategory::LetterOther),
    (0x1EE5B, 0x1EE5B, CursorCategory::LetterOther),
    (0x1EE5D, 0x1EE5D, CursorCategory::LetterOther),
    (0x1EE5F, 0x1EE5F, CursorCategory::LetterOther),
    (0x1EE61, 0x1EE62, CursorCategory::LetterOther),
    (0x1EE64, 0x1EE64, CursorCategory::LetterOther),
    (0x1EE67, 0x1EE6A, CursorCategory::LetterOther),
    (0x1EE6C, 0x1EE72, CursorCategory::LetterOther),
    (0x1EE74, 0x1EE77, CursorCategory::LetterOther),
    (0x1EE79, 0x1EE7C, CursorCategory::LetterOther),
    (0x1EE7E, 0x1EE7E, CursorCategory::LetterOther),
    (0x1EE80, 0x1EE89, CursorCategory::LetterOther),
    (0x1EE8B, 0x1EE9B, CursorCategory::LetterOther),
    (0x1EEA1, 0x1EEA3, CursorCategory::LetterOther),
    (0x1EEA5, 0x1EEA9, CursorCategory::LetterOther),
    (0x1EEAB, 0x1EEBB, CursorCategory::LetterOther),
    (0x1EEF0, 0x1EEF1, CursorCategory::Other),
    (0x1F000, 0x1F02B, CursorCategory::SymbolOther),
    (0x1F030, 0x1F093, CursorCategory::SymbolOther),
    (0x1F0A0, 0x1F0AE, CursorCategory::SymbolOther),
    (0x1F0B1, 0x1F0BF, CursorCategory::SymbolOther),
    (0x1F0C1, 0x1F0CF, CursorCategory::SymbolOther),
    (0x1F0D1, 0x1F0F5, CursorCategory::SymbolOther),
    (0x1F100, 0x1F10C, CursorCategory::Other),
    (0x1F10D, 0x1F1AD, CursorCategory::SymbolOther),
    (0x1F1E6, 0x1F202, CursorCategory::SymbolOther),
    (0x1F210, 0x1F23B, CursorCategory::SymbolOther),
    (0x1F240, 0x1F248, CursorCategory::SymbolOther),
    (0x1F250, 0x1F251, CursorCategory::SymbolOther),
    (0x1F260, 0x1F265, CursorCategory::SymbolOther),
    (0x1F300, 0x1F3FA, CursorCategory::SymbolOther),
    (0x1F3FB, 0x1F3FF, CursorCategory::SymbolModifier),
    (0x1F400, 0x1F6D7, CursorCategory::SymbolOther),
    (0x1F6DC, 0x1F6EC, CursorCategory::SymbolOther),
    (0x1F6F0, 0x1F6FC, CursorCategory::SymbolOther),
    (0x1F700, 0x1F776, CursorCategory::SymbolOther),
    (0x1F77B, 0x1F7D9, CursorCategory::SymbolOther),
    (0x1F7E0, 0x1F7EB, CursorCategory::SymbolOther),
    (0x1F7F0, 0x1F7F0, CursorCategory::SymbolOther),
    (0x1F800, 0x1F80B, CursorCategory::SymbolOther),
    (0x1F810, 0x1F847, CursorCategory::SymbolOther),
    (0x1F850, 0x1F859, CursorCategory::SymbolOther),
    (0x1F860, 0x1F887, CursorCategory::SymbolOther),
    (0x1F890, 0x1F8AD, CursorCategory::SymbolOther),
    (0x1F8B0, 0x1F8BB, CursorCategory::SymbolOther),
    (0x1F8C0, 0x1F8C1, CursorCategory::SymbolOther),
    (0x1F900, 0x1FA53, CursorCategory::SymbolOther),
    (0x1FA60, 0x1FA6D, CursorCategory::SymbolOther),
    (0x1FA70, 0x1FA7C, CursorCategory::SymbolOther),
    (0x1FA80, 0x1FA89, CursorCategory::SymbolOther),
    (0x1FA8F, 0x1FAC6, CursorCategory::SymbolOther),
    (0x1FACE, 0x1FADC, CursorCategory::SymbolOther),
    (0x1FADF, 0x1FAE9, CursorCategory::SymbolOther),
    (0x1FAF0, 0x1FAF8, CursorCategory::SymbolOther),
    (0x1FB00, 0x1FB92, CursorCategory::SymbolOther),
    (0x1FB94, 0x1FBEF, CursorCategory::SymbolOther),
    (0x1FBF0, 0x1FBF9, CursorCategory::Other),
    (0x20000, 0x2A6DF, CursorCategory::LetterOther),
    (0x2A700, 0x2B739, CursorCategory::LetterOther),
    (0x2B740, 0x2B81D, CursorCategory::LetterOther),
    (0x2B820, 0x2CEA1, CursorCategory::LetterOther),
    (0x2CEB0, 0x2EBE0, CursorCategory::LetterOther),
    (0x2EBF0, 0x2EE5D, CursorCategory::LetterOther),
    (0x2F800, 0x2FA1D, CursorCategory::LetterOther),
    (0x30000, 0x3134A, CursorCategory::LetterOther),
    (0x31350, 0x323AF, CursorCategory::LetterOther),
    (0xE0001, 0xE0001, CursorCategory::Format),
    (0xE0020, 0xE007F, CursorCategory::Format),
    (0xE0100, 0xE01EF, CursorCategory::MarkNonspacing),
    (0xF0000, 0xFFFFD, CursorCategory::Other),
    (0x100000, 0x10FFFD, CursorCategory::Other),
];

// ISO15924 aliases for the numeric Unicode16 script records, generated from pinned Scripts.txt and
// PropertyValueAliases.txt; numeric identities and cursor tailoring unchanged.
const SCRIPT_TAGS: &[[u8; 4]] = &[
    *b"Zyyy", *b"Zinh", *b"Zzzz", *b"Adlm", *b"Ahom", *b"Hluw", *b"Arab", *b"Armn", *b"Avst",
    *b"Bali", *b"Bamu", *b"Bass", *b"Batk", *b"Beng", *b"Bhks", *b"Bopo", *b"Brah", *b"Brai",
    *b"Bugi", *b"Buhd", *b"Cans", *b"Cari", *b"Aghb", *b"Cakm", *b"Cham", *b"Cher", *b"Chrs",
    *b"Copt", *b"Xsux", *b"Cprt", *b"Cpmn", *b"Cyrl", *b"Dsrt", *b"Deva", *b"Diak", *b"Dogr",
    *b"Dupl", *b"Egyp", *b"Elba", *b"Elym", *b"Ethi", *b"Gara", *b"Geor", *b"Glag", *b"Goth",
    *b"Gran", *b"Grek", *b"Gujr", *b"Gong", *b"Guru", *b"Gukh", *b"Hani", *b"Hang", *b"Rohg",
    *b"Hano", *b"Hatr", *b"Hebr", *b"Hira", *b"Armi", *b"Phli", *b"Prti", *b"Java", *b"Kthi",
    *b"Knda", *b"Kana", *b"Kawi", *b"Kali", *b"Khar", *b"Kits", *b"Khmr", *b"Khoj", *b"Sind",
    *b"Krai", *b"Laoo", *b"Latn", *b"Lepc", *b"Limb", *b"Lina", *b"Linb", *b"Lisu", *b"Lyci",
    *b"Lydi", *b"Mahj", *b"Maka", *b"Mlym", *b"Mand", *b"Mani", *b"Marc", *b"Gonm", *b"Medf",
    *b"Mtei", *b"Mend", *b"Merc", *b"Mero", *b"Plrd", *b"Modi", *b"Mong", *b"Mroo", *b"Mult",
    *b"Mymr", *b"Nbat", *b"Nagm", *b"Nand", *b"Talu", *b"Newa", *b"Nkoo", *b"Nshu", *b"Hmnp",
    *b"Ogam", *b"Olck", *b"Onao", *b"Hung", *b"Ital", *b"Narb", *b"Perm", *b"Xpeo", *b"Sogo",
    *b"Sarb", *b"Orkh", *b"Ougr", *b"Orya", *b"Osge", *b"Osma", *b"Hmng", *b"Palm", *b"Pauc",
    *b"Phag", *b"Phnx", *b"Phlp", *b"Rjng", *b"Runr", *b"Samr", *b"Saur", *b"Shrd", *b"Shaw",
    *b"Sidd", *b"Sgnw", *b"Sinh", *b"Sogd", *b"Sora", *b"Soyo", *b"Sund", *b"Sunu", *b"Sylo",
    *b"Syrc", *b"Tglg", *b"Tagb", *b"Tale", *b"Lana", *b"Tavt", *b"Takr", *b"Taml", *b"Tnsa",
    *b"Tang", *b"Telu", *b"Thaa", *b"Thai", *b"Tibt", *b"Tfng", *b"Tirh", *b"Todr", *b"Toto",
    *b"Tutg", *b"Ugar", *b"Vaii", *b"Vith", *b"Wcho", *b"Wara", *b"Yezi", *b"Yiii", *b"Zanb",
];

const SCRIPT_RANGES: &[(u32, u32, u16)] = &[
    (0x0, 0x40, 0),
    (0x41, 0x5A, 74),
    (0x5B, 0x60, 0),
    (0x61, 0x7A, 74),
    (0x7B, 0xA9, 0),
    (0xAA, 0xAA, 74),
    (0xAB, 0xB9, 0),
    (0xBA, 0xBA, 74),
    (0xBB, 0xBF, 0),
    (0xC0, 0xD6, 74),
    (0xD7, 0xD7, 0),
    (0xD8, 0xF6, 74),
    (0xF7, 0xF7, 0),
    (0xF8, 0x2B8, 74),
    (0x2B9, 0x2DF, 0),
    (0x2E0, 0x2E4, 74),
    (0x2E5, 0x2E9, 0),
    (0x2EA, 0x2EB, 15),
    (0x2EC, 0x2FF, 0),
    (0x300, 0x36F, 1),
    (0x370, 0x373, 46),
    (0x374, 0x374, 0),
    (0x375, 0x377, 46),
    (0x37A, 0x37D, 46),
    (0x37E, 0x37E, 0),
    (0x37F, 0x37F, 46),
    (0x384, 0x384, 46),
    (0x385, 0x385, 0),
    (0x386, 0x386, 46),
    (0x387, 0x387, 0),
    (0x388, 0x38A, 46),
    (0x38C, 0x38C, 46),
    (0x38E, 0x3A1, 46),
    (0x3A3, 0x3E1, 46),
    (0x3E2, 0x3EF, 27),
    (0x3F0, 0x3FF, 46),
    (0x400, 0x484, 31),
    (0x485, 0x486, 1),
    (0x487, 0x52F, 31),
    (0x531, 0x556, 7),
    (0x559, 0x58A, 7),
    (0x58D, 0x58F, 7),
    (0x591, 0x5C7, 56),
    (0x5D0, 0x5EA, 56),
    (0x5EF, 0x5F4, 56),
    (0x600, 0x604, 6),
    (0x605, 0x605, 0),
    (0x606, 0x60B, 6),
    (0x60C, 0x60C, 0),
    (0x60D, 0x61A, 6),
    (0x61B, 0x61B, 0),
    (0x61C, 0x61E, 6),
    (0x61F, 0x61F, 0),
    (0x620, 0x63F, 6),
    (0x640, 0x640, 0),
    (0x641, 0x64A, 6),
    (0x64B, 0x655, 1),
    (0x656, 0x66F, 6),
    (0x670, 0x670, 1),
    (0x671, 0x6DC, 6),
    (0x6DD, 0x6DD, 0),
    (0x6DE, 0x6FF, 6),
    (0x700, 0x70D, 144),
    (0x70F, 0x74A, 144),
    (0x74D, 0x74F, 144),
    (0x750, 0x77F, 6),
    (0x780, 0x7B1, 155),
    (0x7C0, 0x7FA, 105),
    (0x7FD, 0x7FF, 105),
    (0x800, 0x82D, 131),
    (0x830, 0x83E, 131),
    (0x840, 0x85B, 85),
    (0x85E, 0x85E, 85),
    (0x860, 0x86A, 144),
    (0x870, 0x88E, 6),
    (0x890, 0x891, 6),
    (0x897, 0x8E1, 6),
    (0x8E2, 0x8E2, 0),
    (0x8E3, 0x8FF, 6),
    (0x900, 0x950, 33),
    (0x951, 0x954, 1),
    (0x955, 0x963, 33),
    (0x964, 0x965, 0),
    (0x966, 0x97F, 33),
    (0x980, 0x983, 13),
    (0x985, 0x98C, 13),
    (0x98F, 0x990, 13),
    (0x993, 0x9A8, 13),
    (0x9AA, 0x9B0, 13),
    (0x9B2, 0x9B2, 13),
    (0x9B6, 0x9B9, 13),
    (0x9BC, 0x9C4, 13),
    (0x9C7, 0x9C8, 13),
    (0x9CB, 0x9CE, 13),
    (0x9D7, 0x9D7, 13),
    (0x9DC, 0x9DD, 13),
    (0x9DF, 0x9E3, 13),
    (0x9E6, 0x9FE, 13),
    (0xA01, 0xA03, 49),
    (0xA05, 0xA0A, 49),
    (0xA0F, 0xA10, 49),
    (0xA13, 0xA28, 49),
    (0xA2A, 0xA30, 49),
    (0xA32, 0xA33, 49),
    (0xA35, 0xA36, 49),
    (0xA38, 0xA39, 49),
    (0xA3C, 0xA3C, 49),
    (0xA3E, 0xA42, 49),
    (0xA47, 0xA48, 49),
    (0xA4B, 0xA4D, 49),
    (0xA51, 0xA51, 49),
    (0xA59, 0xA5C, 49),
    (0xA5E, 0xA5E, 49),
    (0xA66, 0xA76, 49),
    (0xA81, 0xA83, 47),
    (0xA85, 0xA8D, 47),
    (0xA8F, 0xA91, 47),
    (0xA93, 0xAA8, 47),
    (0xAAA, 0xAB0, 47),
    (0xAB2, 0xAB3, 47),
    (0xAB5, 0xAB9, 47),
    (0xABC, 0xAC5, 47),
    (0xAC7, 0xAC9, 47),
    (0xACB, 0xACD, 47),
    (0xAD0, 0xAD0, 47),
    (0xAE0, 0xAE3, 47),
    (0xAE6, 0xAF1, 47),
    (0xAF9, 0xAFF, 47),
    (0xB01, 0xB03, 120),
    (0xB05, 0xB0C, 120),
    (0xB0F, 0xB10, 120),
    (0xB13, 0xB28, 120),
    (0xB2A, 0xB30, 120),
    (0xB32, 0xB33, 120),
    (0xB35, 0xB39, 120),
    (0xB3C, 0xB44, 120),
    (0xB47, 0xB48, 120),
    (0xB4B, 0xB4D, 120),
    (0xB55, 0xB57, 120),
    (0xB5C, 0xB5D, 120),
    (0xB5F, 0xB63, 120),
    (0xB66, 0xB77, 120),
    (0xB82, 0xB83, 151),
    (0xB85, 0xB8A, 151),
    (0xB8E, 0xB90, 151),
    (0xB92, 0xB95, 151),
    (0xB99, 0xB9A, 151),
    (0xB9C, 0xB9C, 151),
    (0xB9E, 0xB9F, 151),
    (0xBA3, 0xBA4, 151),
    (0xBA8, 0xBAA, 151),
    (0xBAE, 0xBB9, 151),
    (0xBBE, 0xBC2, 151),
    (0xBC6, 0xBC8, 151),
    (0xBCA, 0xBCD, 151),
    (0xBD0, 0xBD0, 151),
    (0xBD7, 0xBD7, 151),
    (0xBE6, 0xBFA, 151),
    (0xC00, 0xC0C, 154),
    (0xC0E, 0xC10, 154),
    (0xC12, 0xC28, 154),
    (0xC2A, 0xC39, 154),
    (0xC3C, 0xC44, 154),
    (0xC46, 0xC48, 154),
    (0xC4A, 0xC4D, 154),
    (0xC55, 0xC56, 154),
    (0xC58, 0xC5A, 154),
    (0xC5D, 0xC5D, 154),
    (0xC60, 0xC63, 154),
    (0xC66, 0xC6F, 154),
    (0xC77, 0xC7F, 154),
    (0xC80, 0xC8C, 63),
    (0xC8E, 0xC90, 63),
    (0xC92, 0xCA8, 63),
    (0xCAA, 0xCB3, 63),
    (0xCB5, 0xCB9, 63),
    (0xCBC, 0xCC4, 63),
    (0xCC6, 0xCC8, 63),
    (0xCCA, 0xCCD, 63),
    (0xCD5, 0xCD6, 63),
    (0xCDD, 0xCDE, 63),
    (0xCE0, 0xCE3, 63),
    (0xCE6, 0xCEF, 63),
    (0xCF1, 0xCF3, 63),
    (0xD00, 0xD0C, 84),
    (0xD0E, 0xD10, 84),
    (0xD12, 0xD44, 84),
    (0xD46, 0xD48, 84),
    (0xD4A, 0xD4F, 84),
    (0xD54, 0xD63, 84),
    (0xD66, 0xD7F, 84),
    (0xD81, 0xD83, 137),
    (0xD85, 0xD96, 137),
    (0xD9A, 0xDB1, 137),
    (0xDB3, 0xDBB, 137),
    (0xDBD, 0xDBD, 137),
    (0xDC0, 0xDC6, 137),
    (0xDCA, 0xDCA, 137),
    (0xDCF, 0xDD4, 137),
    (0xDD6, 0xDD6, 137),
    (0xDD8, 0xDDF, 137),
    (0xDE6, 0xDEF, 137),
    (0xDF2, 0xDF4, 137),
    (0xE01, 0xE3A, 156),
    (0xE3F, 0xE3F, 0),
    (0xE40, 0xE5B, 156),
    (0xE81, 0xE82, 73),
    (0xE84, 0xE84, 73),
    (0xE86, 0xE8A, 73),
    (0xE8C, 0xEA3, 73),
    (0xEA5, 0xEA5, 73),
    (0xEA7, 0xEBD, 73),
    (0xEC0, 0xEC4, 73),
    (0xEC6, 0xEC6, 73),
    (0xEC8, 0xECE, 73),
    (0xED0, 0xED9, 73),
    (0xEDC, 0xEDF, 73),
    (0xF00, 0xF47, 157),
    (0xF49, 0xF6C, 157),
    (0xF71, 0xF97, 157),
    (0xF99, 0xFBC, 157),
    (0xFBE, 0xFCC, 157),
    (0xFCE, 0xFD4, 157),
    (0xFD5, 0xFD8, 0),
    (0xFD9, 0xFDA, 157),
    (0x1000, 0x109F, 99),
    (0x10A0, 0x10C5, 42),
    (0x10C7, 0x10C7, 42),
    (0x10CD, 0x10CD, 42),
    (0x10D0, 0x10FA, 42),
    (0x10FB, 0x10FB, 0),
    (0x10FC, 0x10FF, 42),
    (0x1100, 0x11FF, 52),
    (0x1200, 0x1248, 40),
    (0x124A, 0x124D, 40),
    (0x1250, 0x1256, 40),
    (0x1258, 0x1258, 40),
    (0x125A, 0x125D, 40),
    (0x1260, 0x1288, 40),
    (0x128A, 0x128D, 40),
    (0x1290, 0x12B0, 40),
    (0x12B2, 0x12B5, 40),
    (0x12B8, 0x12BE, 40),
    (0x12C0, 0x12C0, 40),
    (0x12C2, 0x12C5, 40),
    (0x12C8, 0x12D6, 40),
    (0x12D8, 0x1310, 40),
    (0x1312, 0x1315, 40),
    (0x1318, 0x135A, 40),
    (0x135D, 0x137C, 40),
    (0x1380, 0x1399, 40),
    (0x13A0, 0x13F5, 25),
    (0x13F8, 0x13FD, 25),
    (0x1400, 0x167F, 20),
    (0x1680, 0x169C, 108),
    (0x16A0, 0x16EA, 130),
    (0x16EB, 0x16ED, 0),
    (0x16EE, 0x16F8, 130),
    (0x1700, 0x1715, 145),
    (0x171F, 0x171F, 145),
    (0x1720, 0x1734, 54),
    (0x1735, 0x1736, 0),
    (0x1740, 0x1753, 19),
    (0x1760, 0x176C, 146),
    (0x176E, 0x1770, 146),
    (0x1772, 0x1773, 146),
    (0x1780, 0x17DD, 69),
    (0x17E0, 0x17E9, 69),
    (0x17F0, 0x17F9, 69),
    (0x1800, 0x1801, 96),
    (0x1802, 0x1803, 0),
    (0x1804, 0x1804, 96),
    (0x1805, 0x1805, 0),
    (0x1806, 0x1819, 96),
    (0x1820, 0x1878, 96),
    (0x1880, 0x18AA, 96),
    (0x18B0, 0x18F5, 20),
    (0x1900, 0x191E, 76),
    (0x1920, 0x192B, 76),
    (0x1930, 0x193B, 76),
    (0x1940, 0x1940, 76),
    (0x1944, 0x194F, 76),
    (0x1950, 0x196D, 147),
    (0x1970, 0x1974, 147),
    (0x1980, 0x19AB, 103),
    (0x19B0, 0x19C9, 103),
    (0x19D0, 0x19DA, 103),
    (0x19DE, 0x19DF, 103),
    (0x19E0, 0x19FF, 69),
    (0x1A00, 0x1A1B, 18),
    (0x1A1E, 0x1A1F, 18),
    (0x1A20, 0x1A5E, 148),
    (0x1A60, 0x1A7C, 148),
    (0x1A7F, 0x1A89, 148),
    (0x1A90, 0x1A99, 148),
    (0x1AA0, 0x1AAD, 148),
    (0x1AB0, 0x1ACE, 1),
    (0x1B00, 0x1B4C, 9),
    (0x1B4E, 0x1B7F, 9),
    (0x1B80, 0x1BBF, 141),
    (0x1BC0, 0x1BF3, 12),
    (0x1BFC, 0x1BFF, 12),
    (0x1C00, 0x1C37, 75),
    (0x1C3B, 0x1C49, 75),
    (0x1C4D, 0x1C4F, 75),
    (0x1C50, 0x1C7F, 109),
    (0x1C80, 0x1C8A, 31),
    (0x1C90, 0x1CBA, 42),
    (0x1CBD, 0x1CBF, 42),
    (0x1CC0, 0x1CC7, 141),
    (0x1CD0, 0x1CD2, 1),
    (0x1CD3, 0x1CD3, 0),
    (0x1CD4, 0x1CE0, 1),
    (0x1CE1, 0x1CE1, 0),
    (0x1CE2, 0x1CE8, 1),
    (0x1CE9, 0x1CEC, 0),
    (0x1CED, 0x1CED, 1),
    (0x1CEE, 0x1CF3, 0),
    (0x1CF4, 0x1CF4, 1),
    (0x1CF5, 0x1CF7, 0),
    (0x1CF8, 0x1CF9, 1),
    (0x1CFA, 0x1CFA, 0),
    (0x1D00, 0x1D25, 74),
    (0x1D26, 0x1D2A, 46),
    (0x1D2B, 0x1D2B, 31),
    (0x1D2C, 0x1D5C, 74),
    (0x1D5D, 0x1D61, 46),
    (0x1D62, 0x1D65, 74),
    (0x1D66, 0x1D6A, 46),
    (0x1D6B, 0x1D77, 74),
    (0x1D78, 0x1D78, 31),
    (0x1D79, 0x1DBE, 74),
    (0x1DBF, 0x1DBF, 46),
    (0x1DC0, 0x1DFF, 1),
    (0x1E00, 0x1EFF, 74),
    (0x1F00, 0x1F15, 46),
    (0x1F18, 0x1F1D, 46),
    (0x1F20, 0x1F45, 46),
    (0x1F48, 0x1F4D, 46),
    (0x1F50, 0x1F57, 46),
    (0x1F59, 0x1F59, 46),
    (0x1F5B, 0x1F5B, 46),
    (0x1F5D, 0x1F5D, 46),
    (0x1F5F, 0x1F7D, 46),
    (0x1F80, 0x1FB4, 46),
    (0x1FB6, 0x1FC4, 46),
    (0x1FC6, 0x1FD3, 46),
    (0x1FD6, 0x1FDB, 46),
    (0x1FDD, 0x1FEF, 46),
    (0x1FF2, 0x1FF4, 46),
    (0x1FF6, 0x1FFE, 46),
    (0x2000, 0x200B, 0),
    (0x200C, 0x200D, 1),
    (0x200E, 0x2064, 0),
    (0x2066, 0x2070, 0),
    (0x2071, 0x2071, 74),
    (0x2074, 0x207E, 0),
    (0x207F, 0x207F, 74),
    (0x2080, 0x208E, 0),
    (0x2090, 0x209C, 74),
    (0x20A0, 0x20C0, 0),
    (0x20D0, 0x20F0, 1),
    (0x2100, 0x2125, 0),
    (0x2126, 0x2126, 46),
    (0x2127, 0x2129, 0),
    (0x212A, 0x212B, 74),
    (0x212C, 0x2131, 0),
    (0x2132, 0x2132, 74),
    (0x2133, 0x214D, 0),
    (0x214E, 0x214E, 74),
    (0x214F, 0x215F, 0),
    (0x2160, 0x2188, 74),
    (0x2189, 0x218B, 0),
    (0x2190, 0x2429, 0),
    (0x2440, 0x244A, 0),
    (0x2460, 0x27FF, 0),
    (0x2800, 0x28FF, 17),
    (0x2900, 0x2B73, 0),
    (0x2B76, 0x2B95, 0),
    (0x2B97, 0x2BFF, 0),
    (0x2C00, 0x2C5F, 43),
    (0x2C60, 0x2C7F, 74),
    (0x2C80, 0x2CF3, 27),
    (0x2CF9, 0x2CFF, 27),
    (0x2D00, 0x2D25, 42),
    (0x2D27, 0x2D27, 42),
    (0x2D2D, 0x2D2D, 42),
    (0x2D30, 0x2D67, 158),
    (0x2D6F, 0x2D70, 158),
    (0x2D7F, 0x2D7F, 158),
    (0x2D80, 0x2D96, 40),
    (0x2DA0, 0x2DA6, 40),
    (0x2DA8, 0x2DAE, 40),
    (0x2DB0, 0x2DB6, 40),
    (0x2DB8, 0x2DBE, 40),
    (0x2DC0, 0x2DC6, 40),
    (0x2DC8, 0x2DCE, 40),
    (0x2DD0, 0x2DD6, 40),
    (0x2DD8, 0x2DDE, 40),
    (0x2DE0, 0x2DFF, 31),
    (0x2E00, 0x2E5D, 0),
    (0x2E80, 0x2E99, 51),
    (0x2E9B, 0x2EF3, 51),
    (0x2F00, 0x2FD5, 51),
    (0x2FF0, 0x3004, 0),
    (0x3005, 0x3005, 51),
    (0x3006, 0x3006, 0),
    (0x3007, 0x3007, 51),
    (0x3008, 0x3020, 0),
    (0x3021, 0x3029, 51),
    (0x302A, 0x302D, 1),
    (0x302E, 0x302F, 52),
    (0x3030, 0x3037, 0),
    (0x3038, 0x303B, 51),
    (0x303C, 0x303F, 0),
    (0x3041, 0x3096, 57),
    (0x3099, 0x309A, 1),
    (0x309B, 0x309C, 0),
    (0x309D, 0x309F, 57),
    (0x30A0, 0x30A0, 0),
    (0x30A1, 0x30FA, 64),
    (0x30FB, 0x30FC, 0),
    (0x30FD, 0x30FF, 64),
    (0x3105, 0x312F, 15),
    (0x3131, 0x318E, 52),
    (0x3190, 0x319F, 0),
    (0x31A0, 0x31BF, 15),
    (0x31C0, 0x31E5, 0),
    (0x31EF, 0x31EF, 0),
    (0x31F0, 0x31FF, 64),
    (0x3200, 0x321E, 52),
    (0x3220, 0x325F, 0),
    (0x3260, 0x327E, 52),
    (0x327F, 0x32CF, 0),
    (0x32D0, 0x32FE, 64),
    (0x32FF, 0x32FF, 0),
    (0x3300, 0x3357, 64),
    (0x3358, 0x33FF, 0),
    (0x3400, 0x4DBF, 51),
    (0x4DC0, 0x4DFF, 0),
    (0x4E00, 0x9FFF, 51),
    (0xA000, 0xA48C, 169),
    (0xA490, 0xA4C6, 169),
    (0xA4D0, 0xA4FF, 79),
    (0xA500, 0xA62B, 164),
    (0xA640, 0xA69F, 31),
    (0xA6A0, 0xA6F7, 10),
    (0xA700, 0xA721, 0),
    (0xA722, 0xA787, 74),
    (0xA788, 0xA78A, 0),
    (0xA78B, 0xA7CD, 74),
    (0xA7D0, 0xA7D1, 74),
    (0xA7D3, 0xA7D3, 74),
    (0xA7D5, 0xA7DC, 74),
    (0xA7F2, 0xA7FF, 74),
    (0xA800, 0xA82C, 143),
    (0xA830, 0xA839, 0),
    (0xA840, 0xA877, 126),
    (0xA880, 0xA8C5, 132),
    (0xA8CE, 0xA8D9, 132),
    (0xA8E0, 0xA8FF, 33),
    (0xA900, 0xA92D, 66),
    (0xA92E, 0xA92E, 0),
    (0xA92F, 0xA92F, 66),
    (0xA930, 0xA953, 129),
    (0xA95F, 0xA95F, 129),
    (0xA960, 0xA97C, 52),
    (0xA980, 0xA9CD, 61),
    (0xA9CF, 0xA9CF, 0),
    (0xA9D0, 0xA9D9, 61),
    (0xA9DE, 0xA9DF, 61),
    (0xA9E0, 0xA9FE, 99),
    (0xAA00, 0xAA36, 24),
    (0xAA40, 0xAA4D, 24),
    (0xAA50, 0xAA59, 24),
    (0xAA5C, 0xAA5F, 24),
    (0xAA60, 0xAA7F, 99),
    (0xAA80, 0xAAC2, 149),
    (0xAADB, 0xAADF, 149),
    (0xAAE0, 0xAAF6, 90),
    (0xAB01, 0xAB06, 40),
    (0xAB09, 0xAB0E, 40),
    (0xAB11, 0xAB16, 40),
    (0xAB20, 0xAB26, 40),
    (0xAB28, 0xAB2E, 40),
    (0xAB30, 0xAB5A, 74),
    (0xAB5B, 0xAB5B, 0),
    (0xAB5C, 0xAB64, 74),
    (0xAB65, 0xAB65, 46),
    (0xAB66, 0xAB69, 74),
    (0xAB6A, 0xAB6B, 0),
    (0xAB70, 0xABBF, 25),
    (0xABC0, 0xABED, 90),
    (0xABF0, 0xABF9, 90),
    (0xAC00, 0xD7A3, 52),
    (0xD7B0, 0xD7C6, 52),
    (0xD7CB, 0xD7FB, 52),
    (0xF900, 0xFA6D, 51),
    (0xFA70, 0xFAD9, 51),
    (0xFB00, 0xFB06, 74),
    (0xFB13, 0xFB17, 7),
    (0xFB1D, 0xFB36, 56),
    (0xFB38, 0xFB3C, 56),
    (0xFB3E, 0xFB3E, 56),
    (0xFB40, 0xFB41, 56),
    (0xFB43, 0xFB44, 56),
    (0xFB46, 0xFB4F, 56),
    (0xFB50, 0xFBC2, 6),
    (0xFBD3, 0xFD3D, 6),
    (0xFD3E, 0xFD3F, 0),
    (0xFD40, 0xFD8F, 6),
    (0xFD92, 0xFDC7, 6),
    (0xFDCF, 0xFDCF, 6),
    (0xFDF0, 0xFDFF, 6),
    (0xFE00, 0xFE0F, 1),
    (0xFE10, 0xFE19, 0),
    (0xFE20, 0xFE2D, 1),
    (0xFE2E, 0xFE2F, 31),
    (0xFE30, 0xFE52, 0),
    (0xFE54, 0xFE66, 0),
    (0xFE68, 0xFE6B, 0),
    (0xFE70, 0xFE74, 6),
    (0xFE76, 0xFEFC, 6),
    (0xFEFF, 0xFEFF, 0),
    (0xFF01, 0xFF20, 0),
    (0xFF21, 0xFF3A, 74),
    (0xFF3B, 0xFF40, 0),
    (0xFF41, 0xFF5A, 74),
    (0xFF5B, 0xFF65, 0),
    (0xFF66, 0xFF6F, 64),
    (0xFF70, 0xFF70, 0),
    (0xFF71, 0xFF9D, 64),
    (0xFF9E, 0xFF9F, 0),
    (0xFFA0, 0xFFBE, 52),
    (0xFFC2, 0xFFC7, 52),
    (0xFFCA, 0xFFCF, 52),
    (0xFFD2, 0xFFD7, 52),
    (0xFFDA, 0xFFDC, 52),
    (0xFFE0, 0xFFE6, 0),
    (0xFFE8, 0xFFEE, 0),
    (0xFFF9, 0xFFFD, 0),
    (0x10000, 0x1000B, 78),
    (0x1000D, 0x10026, 78),
    (0x10028, 0x1003A, 78),
    (0x1003C, 0x1003D, 78),
    (0x1003F, 0x1004D, 78),
    (0x10050, 0x1005D, 78),
    (0x10080, 0x100FA, 78),
    (0x10100, 0x10102, 0),
    (0x10107, 0x10133, 0),
    (0x10137, 0x1013F, 0),
    (0x10140, 0x1018E, 46),
    (0x10190, 0x1019C, 0),
    (0x101A0, 0x101A0, 46),
    (0x101D0, 0x101FC, 0),
    (0x101FD, 0x101FD, 1),
    (0x10280, 0x1029C, 80),
    (0x102A0, 0x102D0, 21),
    (0x102E0, 0x102E0, 1),
    (0x102E1, 0x102FB, 0),
    (0x10300, 0x10323, 112),
    (0x1032D, 0x1032F, 112),
    (0x10330, 0x1034A, 44),
    (0x10350, 0x1037A, 114),
    (0x10380, 0x1039D, 163),
    (0x1039F, 0x1039F, 163),
    (0x103A0, 0x103C3, 115),
    (0x103C8, 0x103D5, 115),
    (0x10400, 0x1044F, 32),
    (0x10450, 0x1047F, 134),
    (0x10480, 0x1049D, 122),
    (0x104A0, 0x104A9, 122),
    (0x104B0, 0x104D3, 121),
    (0x104D8, 0x104FB, 121),
    (0x10500, 0x10527, 38),
    (0x10530, 0x10563, 22),
    (0x1056F, 0x1056F, 22),
    (0x10570, 0x1057A, 165),
    (0x1057C, 0x1058A, 165),
    (0x1058C, 0x10592, 165),
    (0x10594, 0x10595, 165),
    (0x10597, 0x105A1, 165),
    (0x105A3, 0x105B1, 165),
    (0x105B3, 0x105B9, 165),
    (0x105BB, 0x105BC, 165),
    (0x105C0, 0x105F3, 160),
    (0x10600, 0x10736, 77),
    (0x10740, 0x10755, 77),
    (0x10760, 0x10767, 77),
    (0x10780, 0x10785, 74),
    (0x10787, 0x107B0, 74),
    (0x107B2, 0x107BA, 74),
    (0x10800, 0x10805, 29),
    (0x10808, 0x10808, 29),
    (0x1080A, 0x10835, 29),
    (0x10837, 0x10838, 29),
    (0x1083C, 0x1083C, 29),
    (0x1083F, 0x1083F, 29),
    (0x10840, 0x10855, 58),
    (0x10857, 0x1085F, 58),
    (0x10860, 0x1087F, 124),
    (0x10880, 0x1089E, 100),
    (0x108A7, 0x108AF, 100),
    (0x108E0, 0x108F2, 55),
    (0x108F4, 0x108F5, 55),
    (0x108FB, 0x108FF, 55),
    (0x10900, 0x1091B, 127),
    (0x1091F, 0x1091F, 127),
    (0x10920, 0x10939, 81),
    (0x1093F, 0x1093F, 81),
    (0x10980, 0x1099F, 93),
    (0x109A0, 0x109B7, 92),
    (0x109BC, 0x109CF, 92),
    (0x109D2, 0x109FF, 92),
    (0x10A00, 0x10A03, 67),
    (0x10A05, 0x10A06, 67),
    (0x10A0C, 0x10A13, 67),
    (0x10A15, 0x10A17, 67),
    (0x10A19, 0x10A35, 67),
    (0x10A38, 0x10A3A, 67),
    (0x10A3F, 0x10A48, 67),
    (0x10A50, 0x10A58, 67),
    (0x10A60, 0x10A7F, 117),
    (0x10A80, 0x10A9F, 113),
    (0x10AC0, 0x10AE6, 86),
    (0x10AEB, 0x10AF6, 86),
    (0x10B00, 0x10B35, 8),
    (0x10B39, 0x10B3F, 8),
    (0x10B40, 0x10B55, 60),
    (0x10B58, 0x10B5F, 60),
    (0x10B60, 0x10B72, 59),
    (0x10B78, 0x10B7F, 59),
    (0x10B80, 0x10B91, 128),
    (0x10B99, 0x10B9C, 128),
    (0x10BA9, 0x10BAF, 128),
    (0x10C00, 0x10C48, 118),
    (0x10C80, 0x10CB2, 111),
    (0x10CC0, 0x10CF2, 111),
    (0x10CFA, 0x10CFF, 111),
    (0x10D00, 0x10D27, 53),
    (0x10D30, 0x10D39, 53),
    (0x10D40, 0x10D65, 41),
    (0x10D69, 0x10D85, 41),
    (0x10D8E, 0x10D8F, 41),
    (0x10E60, 0x10E7E, 6),
    (0x10E80, 0x10EA9, 168),
    (0x10EAB, 0x10EAD, 168),
    (0x10EB0, 0x10EB1, 168),
    (0x10EC2, 0x10EC4, 6),
    (0x10EFC, 0x10EFF, 6),
    (0x10F00, 0x10F27, 116),
    (0x10F30, 0x10F59, 138),
    (0x10F70, 0x10F89, 119),
    (0x10FB0, 0x10FCB, 26),
    (0x10FE0, 0x10FF6, 39),
    (0x11000, 0x1104D, 16),
    (0x11052, 0x11075, 16),
    (0x1107F, 0x1107F, 16),
    (0x11080, 0x110C2, 62),
    (0x110CD, 0x110CD, 62),
    (0x110D0, 0x110E8, 139),
    (0x110F0, 0x110F9, 139),
    (0x11100, 0x11134, 23),
    (0x11136, 0x11147, 23),
    (0x11150, 0x11176, 82),
    (0x11180, 0x111DF, 133),
    (0x111E1, 0x111F4, 137),
    (0x11200, 0x11211, 70),
    (0x11213, 0x11241, 70),
    (0x11280, 0x11286, 98),
    (0x11288, 0x11288, 98),
    (0x1128A, 0x1128D, 98),
    (0x1128F, 0x1129D, 98),
    (0x1129F, 0x112A9, 98),
    (0x112B0, 0x112EA, 71),
    (0x112F0, 0x112F9, 71),
    (0x11300, 0x11303, 45),
    (0x11305, 0x1130C, 45),
    (0x1130F, 0x11310, 45),
    (0x11313, 0x11328, 45),
    (0x1132A, 0x11330, 45),
    (0x11332, 0x11333, 45),
    (0x11335, 0x11339, 45),
    (0x1133B, 0x1133B, 1),
    (0x1133C, 0x11344, 45),
    (0x11347, 0x11348, 45),
    (0x1134B, 0x1134D, 45),
    (0x11350, 0x11350, 45),
    (0x11357, 0x11357, 45),
    (0x1135D, 0x11363, 45),
    (0x11366, 0x1136C, 45),
    (0x11370, 0x11374, 45),
    (0x11380, 0x11389, 162),
    (0x1138B, 0x1138B, 162),
    (0x1138E, 0x1138E, 162),
    (0x11390, 0x113B5, 162),
    (0x113B7, 0x113C0, 162),
    (0x113C2, 0x113C2, 162),
    (0x113C5, 0x113C5, 162),
    (0x113C7, 0x113CA, 162),
    (0x113CC, 0x113D5, 162),
    (0x113D7, 0x113D8, 162),
    (0x113E1, 0x113E2, 162),
    (0x11400, 0x1145B, 104),
    (0x1145D, 0x11461, 104),
    (0x11480, 0x114C7, 159),
    (0x114D0, 0x114D9, 159),
    (0x11580, 0x115B5, 135),
    (0x115B8, 0x115DD, 135),
    (0x11600, 0x11644, 95),
    (0x11650, 0x11659, 95),
    (0x11660, 0x1166C, 96),
    (0x11680, 0x116B9, 150),
    (0x116C0, 0x116C9, 150),
    (0x116D0, 0x116E3, 99),
    (0x11700, 0x1171A, 4),
    (0x1171D, 0x1172B, 4),
    (0x11730, 0x11746, 4),
    (0x11800, 0x1183B, 35),
    (0x118A0, 0x118F2, 167),
    (0x118FF, 0x118FF, 167),
    (0x11900, 0x11906, 34),
    (0x11909, 0x11909, 34),
    (0x1190C, 0x11913, 34),
    (0x11915, 0x11916, 34),
    (0x11918, 0x11935, 34),
    (0x11937, 0x11938, 34),
    (0x1193B, 0x11946, 34),
    (0x11950, 0x11959, 34),
    (0x119A0, 0x119A7, 102),
    (0x119AA, 0x119D7, 102),
    (0x119DA, 0x119E4, 102),
    (0x11A00, 0x11A47, 170),
    (0x11A50, 0x11AA2, 140),
    (0x11AB0, 0x11ABF, 20),
    (0x11AC0, 0x11AF8, 125),
    (0x11B00, 0x11B09, 33),
    (0x11BC0, 0x11BE1, 142),
    (0x11BF0, 0x11BF9, 142),
    (0x11C00, 0x11C08, 14),
    (0x11C0A, 0x11C36, 14),
    (0x11C38, 0x11C45, 14),
    (0x11C50, 0x11C6C, 14),
    (0x11C70, 0x11C8F, 87),
    (0x11C92, 0x11CA7, 87),
    (0x11CA9, 0x11CB6, 87),
    (0x11D00, 0x11D06, 88),
    (0x11D08, 0x11D09, 88),
    (0x11D0B, 0x11D36, 88),
    (0x11D3A, 0x11D3A, 88),
    (0x11D3C, 0x11D3D, 88),
    (0x11D3F, 0x11D47, 88),
    (0x11D50, 0x11D59, 88),
    (0x11D60, 0x11D65, 48),
    (0x11D67, 0x11D68, 48),
    (0x11D6A, 0x11D8E, 48),
    (0x11D90, 0x11D91, 48),
    (0x11D93, 0x11D98, 48),
    (0x11DA0, 0x11DA9, 48),
    (0x11EE0, 0x11EF8, 83),
    (0x11F00, 0x11F10, 65),
    (0x11F12, 0x11F3A, 65),
    (0x11F3E, 0x11F5A, 65),
    (0x11FB0, 0x11FB0, 79),
    (0x11FC0, 0x11FF1, 151),
    (0x11FFF, 0x11FFF, 151),
    (0x12000, 0x12399, 28),
    (0x12400, 0x1246E, 28),
    (0x12470, 0x12474, 28),
    (0x12480, 0x12543, 28),
    (0x12F90, 0x12FF2, 30),
    (0x13000, 0x13455, 37),
    (0x13460, 0x143FA, 37),
    (0x14400, 0x14646, 5),
    (0x16100, 0x16139, 50),
    (0x16800, 0x16A38, 10),
    (0x16A40, 0x16A5E, 97),
    (0x16A60, 0x16A69, 97),
    (0x16A6E, 0x16A6F, 97),
    (0x16A70, 0x16ABE, 152),
    (0x16AC0, 0x16AC9, 152),
    (0x16AD0, 0x16AED, 11),
    (0x16AF0, 0x16AF5, 11),
    (0x16B00, 0x16B45, 123),
    (0x16B50, 0x16B59, 123),
    (0x16B5B, 0x16B61, 123),
    (0x16B63, 0x16B77, 123),
    (0x16B7D, 0x16B8F, 123),
    (0x16D40, 0x16D79, 72),
    (0x16E40, 0x16E9A, 89),
    (0x16F00, 0x16F4A, 94),
    (0x16F4F, 0x16F87, 94),
    (0x16F8F, 0x16F9F, 94),
    (0x16FE0, 0x16FE0, 153),
    (0x16FE1, 0x16FE1, 106),
    (0x16FE2, 0x16FE3, 51),
    (0x16FE4, 0x16FE4, 68),
    (0x16FF0, 0x16FF1, 51),
    (0x17000, 0x187F7, 153),
    (0x18800, 0x18AFF, 153),
    (0x18B00, 0x18CD5, 68),
    (0x18CFF, 0x18CFF, 68),
    (0x18D00, 0x18D08, 153),
    (0x1AFF0, 0x1AFF3, 64),
    (0x1AFF5, 0x1AFFB, 64),
    (0x1AFFD, 0x1AFFE, 64),
    (0x1B000, 0x1B000, 64),
    (0x1B001, 0x1B11F, 57),
    (0x1B120, 0x1B122, 64),
    (0x1B132, 0x1B132, 57),
    (0x1B150, 0x1B152, 57),
    (0x1B155, 0x1B155, 64),
    (0x1B164, 0x1B167, 64),
    (0x1B170, 0x1B2FB, 106),
    (0x1BC00, 0x1BC6A, 36),
    (0x1BC70, 0x1BC7C, 36),
    (0x1BC80, 0x1BC88, 36),
    (0x1BC90, 0x1BC99, 36),
    (0x1BC9C, 0x1BC9F, 36),
    (0x1BCA0, 0x1BCA3, 0),
    (0x1CC00, 0x1CCF9, 0),
    (0x1CD00, 0x1CEB3, 0),
    (0x1CF00, 0x1CF2D, 1),
    (0x1CF30, 0x1CF46, 1),
    (0x1CF50, 0x1CFC3, 0),
    (0x1D000, 0x1D0F5, 0),
    (0x1D100, 0x1D126, 0),
    (0x1D129, 0x1D166, 0),
    (0x1D167, 0x1D169, 1),
    (0x1D16A, 0x1D17A, 0),
    (0x1D17B, 0x1D182, 1),
    (0x1D183, 0x1D184, 0),
    (0x1D185, 0x1D18B, 1),
    (0x1D18C, 0x1D1A9, 0),
    (0x1D1AA, 0x1D1AD, 1),
    (0x1D1AE, 0x1D1EA, 0),
    (0x1D200, 0x1D245, 46),
    (0x1D2C0, 0x1D2D3, 0),
    (0x1D2E0, 0x1D2F3, 0),
    (0x1D300, 0x1D356, 0),
    (0x1D360, 0x1D378, 0),
    (0x1D400, 0x1D454, 0),
    (0x1D456, 0x1D49C, 0),
    (0x1D49E, 0x1D49F, 0),
    (0x1D4A2, 0x1D4A2, 0),
    (0x1D4A5, 0x1D4A6, 0),
    (0x1D4A9, 0x1D4AC, 0),
    (0x1D4AE, 0x1D4B9, 0),
    (0x1D4BB, 0x1D4BB, 0),
    (0x1D4BD, 0x1D4C3, 0),
    (0x1D4C5, 0x1D505, 0),
    (0x1D507, 0x1D50A, 0),
    (0x1D50D, 0x1D514, 0),
    (0x1D516, 0x1D51C, 0),
    (0x1D51E, 0x1D539, 0),
    (0x1D53B, 0x1D53E, 0),
    (0x1D540, 0x1D544, 0),
    (0x1D546, 0x1D546, 0),
    (0x1D54A, 0x1D550, 0),
    (0x1D552, 0x1D6A5, 0),
    (0x1D6A8, 0x1D7CB, 0),
    (0x1D7CE, 0x1D7FF, 0),
    (0x1D800, 0x1DA8B, 136),
    (0x1DA9B, 0x1DA9F, 136),
    (0x1DAA1, 0x1DAAF, 136),
    (0x1DF00, 0x1DF1E, 74),
    (0x1DF25, 0x1DF2A, 74),
    (0x1E000, 0x1E006, 43),
    (0x1E008, 0x1E018, 43),
    (0x1E01B, 0x1E021, 43),
    (0x1E023, 0x1E024, 43),
    (0x1E026, 0x1E02A, 43),
    (0x1E030, 0x1E06D, 31),
    (0x1E08F, 0x1E08F, 31),
    (0x1E100, 0x1E12C, 107),
    (0x1E130, 0x1E13D, 107),
    (0x1E140, 0x1E149, 107),
    (0x1E14E, 0x1E14F, 107),
    (0x1E290, 0x1E2AE, 161),
    (0x1E2C0, 0x1E2F9, 166),
    (0x1E2FF, 0x1E2FF, 166),
    (0x1E4D0, 0x1E4F9, 101),
    (0x1E5D0, 0x1E5FA, 110),
    (0x1E5FF, 0x1E5FF, 110),
    (0x1E7E0, 0x1E7E6, 40),
    (0x1E7E8, 0x1E7EB, 40),
    (0x1E7ED, 0x1E7EE, 40),
    (0x1E7F0, 0x1E7FE, 40),
    (0x1E800, 0x1E8C4, 91),
    (0x1E8C7, 0x1E8D6, 91),
    (0x1E900, 0x1E94B, 3),
    (0x1E950, 0x1E959, 3),
    (0x1E95E, 0x1E95F, 3),
    (0x1EC71, 0x1ECB4, 0),
    (0x1ED01, 0x1ED3D, 0),
    (0x1EE00, 0x1EE03, 6),
    (0x1EE05, 0x1EE1F, 6),
    (0x1EE21, 0x1EE22, 6),
    (0x1EE24, 0x1EE24, 6),
    (0x1EE27, 0x1EE27, 6),
    (0x1EE29, 0x1EE32, 6),
    (0x1EE34, 0x1EE37, 6),
    (0x1EE39, 0x1EE39, 6),
    (0x1EE3B, 0x1EE3B, 6),
    (0x1EE42, 0x1EE42, 6),
    (0x1EE47, 0x1EE47, 6),
    (0x1EE49, 0x1EE49, 6),
    (0x1EE4B, 0x1EE4B, 6),
    (0x1EE4D, 0x1EE4F, 6),
    (0x1EE51, 0x1EE52, 6),
    (0x1EE54, 0x1EE54, 6),
    (0x1EE57, 0x1EE57, 6),
    (0x1EE59, 0x1EE59, 6),
    (0x1EE5B, 0x1EE5B, 6),
    (0x1EE5D, 0x1EE5D, 6),
    (0x1EE5F, 0x1EE5F, 6),
    (0x1EE61, 0x1EE62, 6),
    (0x1EE64, 0x1EE64, 6),
    (0x1EE67, 0x1EE6A, 6),
    (0x1EE6C, 0x1EE72, 6),
    (0x1EE74, 0x1EE77, 6),
    (0x1EE79, 0x1EE7C, 6),
    (0x1EE7E, 0x1EE7E, 6),
    (0x1EE80, 0x1EE89, 6),
    (0x1EE8B, 0x1EE9B, 6),
    (0x1EEA1, 0x1EEA3, 6),
    (0x1EEA5, 0x1EEA9, 6),
    (0x1EEAB, 0x1EEBB, 6),
    (0x1EEF0, 0x1EEF1, 6),
    (0x1F000, 0x1F02B, 0),
    (0x1F030, 0x1F093, 0),
    (0x1F0A0, 0x1F0AE, 0),
    (0x1F0B1, 0x1F0BF, 0),
    (0x1F0C1, 0x1F0CF, 0),
    (0x1F0D1, 0x1F0F5, 0),
    (0x1F100, 0x1F1AD, 0),
    (0x1F1E6, 0x1F1FF, 0),
    (0x1F200, 0x1F200, 57),
    (0x1F201, 0x1F202, 0),
    (0x1F210, 0x1F23B, 0),
    (0x1F240, 0x1F248, 0),
    (0x1F250, 0x1F251, 0),
    (0x1F260, 0x1F265, 0),
    (0x1F300, 0x1F6D7, 0),
    (0x1F6DC, 0x1F6EC, 0),
    (0x1F6F0, 0x1F6FC, 0),
    (0x1F700, 0x1F776, 0),
    (0x1F77B, 0x1F7D9, 0),
    (0x1F7E0, 0x1F7EB, 0),
    (0x1F7F0, 0x1F7F0, 0),
    (0x1F800, 0x1F80B, 0),
    (0x1F810, 0x1F847, 0),
    (0x1F850, 0x1F859, 0),
    (0x1F860, 0x1F887, 0),
    (0x1F890, 0x1F8AD, 0),
    (0x1F8B0, 0x1F8BB, 0),
    (0x1F8C0, 0x1F8C1, 0),
    (0x1F900, 0x1FA53, 0),
    (0x1FA60, 0x1FA6D, 0),
    (0x1FA70, 0x1FA7C, 0),
    (0x1FA80, 0x1FA89, 0),
    (0x1FA8F, 0x1FAC6, 0),
    (0x1FACE, 0x1FADC, 0),
    (0x1FADF, 0x1FAE9, 0),
    (0x1FAF0, 0x1FAF8, 0),
    (0x1FB00, 0x1FB92, 0),
    (0x1FB94, 0x1FBF9, 0),
    (0x20000, 0x2A6DF, 51),
    (0x2A700, 0x2B739, 51),
    (0x2B740, 0x2B81D, 51),
    (0x2B820, 0x2CEA1, 51),
    (0x2CEB0, 0x2EBE0, 51),
    (0x2EBF0, 0x2EE5D, 51),
    (0x2F800, 0x2FA1D, 51),
    (0x30000, 0x3134A, 51),
    (0x31350, 0x323AF, 51),
    (0xE0001, 0xE0001, 0),
    (0xE0020, 0xE007F, 0),
    (0xE0100, 0xE01EF, 1),
];

const PREFIXED_CONSONANT_RANGES: &[(u32, u32)] = &[
    (0xD4E, 0xD4E),
    (0x111C2, 0x111C3),
    (0x113D1, 0x113D1),
    (0x1193F, 0x1193F),
    (0x11941, 0x11941),
    (0x11A3A, 0x11A3A),
    (0x11A84, 0x11A89),
    (0x11D46, 0x11D46),
    (0x11F02, 0x11F02),
];

// Hangul jamo outside the precomposed syllable block, as leading and trailing jamo kinds.
const JAMO_RANGES: &[(u32, u32, (u8, u8))] = &[
    (0x1100, 0x115F, (0, 0)),
    (0x1160, 0x11A7, (1, 1)),
    (0x11A8, 0x11FF, (2, 2)),
    (0xA960, 0xA97C, (0, 0)),
    (0xD7B0, 0xD7C6, (1, 1)),
    (0xD7CB, 0xD7FB, (2, 2)),
];

const EMOJI_BASE_RANGES: &[(u32, u32)] = &[
    (0x23, 0x23),
    (0x2A, 0x2A),
    (0x30, 0x39),
    (0xA9, 0xA9),
    (0xAE, 0xAE),
    (0x203C, 0x203C),
    (0x2049, 0x2049),
    (0x2122, 0x2122),
    (0x2139, 0x2139),
    (0x2194, 0x2199),
    (0x21A9, 0x21AA),
    (0x231A, 0x231B),
    (0x2328, 0x2328),
    (0x23CF, 0x23CF),
    (0x23E9, 0x23F3),
    (0x23F8, 0x23FA),
    (0x24C2, 0x24C2),
    (0x25AA, 0x25AB),
    (0x25B6, 0x25B6),
    (0x25C0, 0x25C0),
    (0x25FB, 0x25FE),
    (0x2600, 0x2604),
    (0x260E, 0x260E),
    (0x2611, 0x2611),
    (0x2614, 0x2615),
    (0x2618, 0x2618),
    (0x261D, 0x261D),
    (0x2620, 0x2620),
    (0x2622, 0x2623),
    (0x2626, 0x2626),
    (0x262A, 0x262A),
    (0x262E, 0x262F),
    (0x2638, 0x263A),
    (0x2640, 0x2640),
    (0x2642, 0x2642),
    (0x2648, 0x2653),
    (0x265F, 0x2660),
    (0x2663, 0x2663),
    (0x2665, 0x2666),
    (0x2668, 0x2668),
    (0x267B, 0x267B),
    (0x267E, 0x267F),
    (0x2692, 0x2697),
    (0x2699, 0x2699),
    (0x269B, 0x269C),
    (0x26A0, 0x26A1),
    (0x26A7, 0x26A7),
    (0x26AA, 0x26AB),
    (0x26B0, 0x26B1),
    (0x26BD, 0x26BE),
    (0x26C4, 0x26C5),
    (0x26C8, 0x26C8),
    (0x26CE, 0x26CF),
    (0x26D1, 0x26D1),
    (0x26D3, 0x26D4),
    (0x26E9, 0x26EA),
    (0x26F0, 0x26F5),
    (0x26F7, 0x26FA),
    (0x26FD, 0x26FD),
    (0x2702, 0x2702),
    (0x2705, 0x2705),
    (0x2708, 0x270D),
    (0x270F, 0x270F),
    (0x2712, 0x2712),
    (0x2714, 0x2714),
    (0x2716, 0x2716),
    (0x271D, 0x271D),
    (0x2721, 0x2721),
    (0x2728, 0x2728),
    (0x2733, 0x2734),
    (0x2744, 0x2744),
    (0x2747, 0x2747),
    (0x274C, 0x274C),
    (0x274E, 0x274E),
    (0x2753, 0x2755),
    (0x2757, 0x2757),
    (0x2763, 0x2764),
    (0x2795, 0x2797),
    (0x27A1, 0x27A1),
    (0x27B0, 0x27B0),
    (0x27BF, 0x27BF),
    (0x2934, 0x2935),
    (0x2B05, 0x2B07),
    (0x2B1B, 0x2B1C),
    (0x2B50, 0x2B50),
    (0x2B55, 0x2B55),
    (0x3030, 0x3030),
    (0x303D, 0x303D),
    (0x3297, 0x3297),
    (0x3299, 0x3299),
    (0x1F004, 0x1F004),
    (0x1F0CF, 0x1F0CF),
    (0x1F170, 0x1F171),
    (0x1F17E, 0x1F17F),
    (0x1F18E, 0x1F18E),
    (0x1F191, 0x1F19A),
    (0x1F1E6, 0x1F1FF),
    (0x1F201, 0x1F202),
    (0x1F21A, 0x1F21A),
    (0x1F22F, 0x1F22F),
    (0x1F232, 0x1F23A),
    (0x1F250, 0x1F251),
    (0x1F300, 0x1F321),
    (0x1F324, 0x1F393),
    (0x1F396, 0x1F397),
    (0x1F399, 0x1F39B),
    (0x1F39E, 0x1F3F0),
    (0x1F3F3, 0x1F3F5),
    (0x1F3F7, 0x1F4FD),
    (0x1F4FF, 0x1F53D),
    (0x1F549, 0x1F54E),
    (0x1F550, 0x1F567),
    (0x1F56F, 0x1F570),
    (0x1F573, 0x1F57A),
    (0x1F587, 0x1F587),
    (0x1F58A, 0x1F58D),
    (0x1F590, 0x1F590),
    (0x1F595, 0x1F596),
    (0x1F5A4, 0x1F5A5),
    (0x1F5A8, 0x1F5A8),
    (0x1F5B1, 0x1F5B2),
    (0x1F5BC, 0x1F5BC),
    (0x1F5C2, 0x1F5C4),
    (0x1F5D1, 0x1F5D3),
    (0x1F5DC, 0x1F5DE),
    (0x1F5E1, 0x1F5E1),
    (0x1F5E3, 0x1F5E3),
    (0x1F5E8, 0x1F5E8),
    (0x1F5EF, 0x1F5EF),
    (0x1F5F3, 0x1F5F3),
    (0x1F5FA, 0x1F64F),
    (0x1F680, 0x1F6C5),
    (0x1F6CB, 0x1F6D2),
    (0x1F6D5, 0x1F6D7),
    (0x1F6DC, 0x1F6E5),
    (0x1F6E9, 0x1F6E9),
    (0x1F6EB, 0x1F6EC),
    (0x1F6F0, 0x1F6F0),
    (0x1F6F3, 0x1F6FC),
    (0x1F7E0, 0x1F7EB),
    (0x1F7F0, 0x1F7F0),
    (0x1F90C, 0x1F93A),
    (0x1F93C, 0x1F945),
    (0x1F947, 0x1F9FF),
    (0x1FA70, 0x1FA7C),
    (0x1FA80, 0x1FA89),
    (0x1FA8F, 0x1FAC6),
    (0x1FACE, 0x1FADC),
    (0x1FADF, 0x1FAE9),
    (0x1FAF0, 0x1FAF8),
];

const DEPENDENT_BACKSPACE_RANGES: &[(u32, u32)] = &[
    (0x93A, 0x93B),
    (0x93E, 0x94F),
    (0x955, 0x957),
    (0x962, 0x963),
    (0x9BE, 0x9C4),
    (0x9C7, 0x9C8),
    (0x9CB, 0x9CD),
    (0x9D7, 0x9D7),
    (0x9E2, 0x9E3),
    (0xA3E, 0xA42),
    (0xA47, 0xA48),
    (0xA4B, 0xA4D),
    (0xABE, 0xAC5),
    (0xAC7, 0xAC9),
    (0xACB, 0xACD),
    (0xAE2, 0xAE3),
    (0xB3E, 0xB44),
    (0xB47, 0xB48),
    (0xB4B, 0xB4D),
    (0xB55, 0xB57),
    (0xB62, 0xB63),
    (0xBBE, 0xBC2),
    (0xBC6, 0xBC8),
    (0xBCA, 0xBCD),
    (0xBD7, 0xBD7),
    (0xC3E, 0xC44),
    (0xC46, 0xC48),
    (0xC4A, 0xC4D),
    (0xC55, 0xC56),
    (0xC62, 0xC63),
    (0xCBE, 0xCC4),
    (0xCC6, 0xCC8),
    (0xCCA, 0xCCD),
    (0xCD5, 0xCD6),
    (0xCE2, 0xCE3),
    (0xD3E, 0xD44),
    (0xD46, 0xD48),
    (0xD4A, 0xD4D),
    (0xD57, 0xD57),
    (0xD62, 0xD63),
    (0xDCA, 0xDCA),
    (0xDCF, 0xDD4),
    (0xDD6, 0xDD6),
    (0xDD8, 0xDDF),
    (0xDF2, 0xDF3),
    (0xE30, 0xE39),
    (0xE40, 0xE45),
    (0xE47, 0xE47),
    (0xEB0, 0xEB9),
    (0xEBB, 0xEBB),
    (0xEC0, 0xEC4),
    (0xF71, 0xF7D),
    (0xF80, 0xF81),
    (0x102B, 0x1035),
    (0x1056, 0x1059),
    (0x1062, 0x1062),
    (0x1067, 0x1068),
    (0x1071, 0x1074),
    (0x1083, 0x1086),
    (0x109C, 0x109D),
    (0x1712, 0x1713),
    (0x1732, 0x1733),
    (0x1752, 0x1753),
    (0x1772, 0x1773),
    (0x17B6, 0x17C5),
    (0x17C8, 0x17C8),
    (0x1920, 0x1928),
    (0x193A, 0x193A),
    (0x19B0, 0x19C0),
    (0x1A17, 0x1A1B),
    (0x1A61, 0x1A73),
    (0x1B35, 0x1B44),
    (0x1BA4, 0x1BA9),
    (0x1BE7, 0x1BEF),
    (0x1C26, 0x1C2C),
    (0xA802, 0xA802),
    (0xA806, 0xA806),
    (0xA823, 0xA827),
    (0xA8B5, 0xA8C4),
    (0xA8FF, 0xA8FF),
    (0xA947, 0xA94E),
    (0xA9B4, 0xA9BC),
    (0xA9C0, 0xA9C0),
    (0xA9E5, 0xA9E5),
    (0xAA29, 0xAA32),
    (0xAAB0, 0xAABE),
    (0xAAEB, 0xAAEF),
    (0xABE3, 0xABEA),
    (0x10A01, 0x10A03),
    (0x10A05, 0x10A06),
    (0x10A0C, 0x10A0D),
    (0x11038, 0x11046),
    (0x11073, 0x11074),
    (0x110B0, 0x110B9),
    (0x110C2, 0x110C2),
    (0x11127, 0x11132),
    (0x11145, 0x11146),
    (0x111B3, 0x111C0),
    (0x111CB, 0x111CC),
    (0x111CE, 0x111CE),
    (0x1122C, 0x11233),
    (0x11235, 0x11235),
    (0x11241, 0x11241),
    (0x112E0, 0x112E8),
    (0x1133E, 0x11344),
    (0x11347, 0x11348),
    (0x1134B, 0x1134D),
    (0x11357, 0x11357),
    (0x11362, 0x11363),
    (0x113B8, 0x113C0),
    (0x113C2, 0x113C2),
    (0x113C5, 0x113C5),
    (0x113C7, 0x113C9),
    (0x11435, 0x11442),
    (0x114B0, 0x114BE),
    (0x114C2, 0x114C2),
    (0x115AF, 0x115B5),
    (0x115B8, 0x115BB),
    (0x115BF, 0x115BF),
    (0x115DC, 0x115DD),
    (0x11630, 0x1163C),
    (0x1163F, 0x11640),
    (0x116AD, 0x116B6),
    (0x11720, 0x1172A),
    (0x1182C, 0x11836),
    (0x11839, 0x11839),
    (0x11930, 0x11935),
    (0x11937, 0x11938),
    (0x119D1, 0x119D7),
    (0x119DA, 0x119DD),
    (0x119E0, 0x119E0),
    (0x119E4, 0x119E4),
    (0x11A01, 0x11A0A),
    (0x11A51, 0x11A5B),
    (0x11C2F, 0x11C36),
    (0x11C38, 0x11C3B),
    (0x11C3F, 0x11C3F),
    (0x11CB0, 0x11CB4),
    (0x11D31, 0x11D36),
    (0x11D3A, 0x11D3A),
    (0x11D3C, 0x11D3D),
    (0x11D3F, 0x11D3F),
    (0x11D43, 0x11D43),
    (0x11D8A, 0x11D8E),
    (0x11D90, 0x11D91),
    (0x11D93, 0x11D94),
    (0x11EF3, 0x11EF6),
    (0x11F34, 0x11F3A),
    (0x11F3E, 0x11F40),
    (0x1611E, 0x16129),
    (0x16D63, 0x16D6A),
];

const SENTENCE_TERMINATOR_RANGES: &[(u32, u32)] = &[
    (0x21, 0x21),
    (0x3F, 0x3F),
    (0x589, 0x589),
    (0x61D, 0x61F),
    (0x6D4, 0x6D4),
    (0x700, 0x702),
    (0x7F9, 0x7F9),
    (0x837, 0x837),
    (0x839, 0x839),
    (0x83D, 0x83E),
    (0x964, 0x965),
    (0x104A, 0x104B),
    (0x1362, 0x1362),
    (0x1367, 0x1368),
    (0x166E, 0x166E),
    (0x1735, 0x1736),
    (0x17D4, 0x17D5),
    (0x1803, 0x1803),
    (0x1809, 0x1809),
    (0x1944, 0x1945),
    (0x1AA8, 0x1AAB),
    (0x1B4E, 0x1B4F),
    (0x1B5A, 0x1B5B),
    (0x1B5E, 0x1B5F),
    (0x1B7D, 0x1B7F),
    (0x1C3B, 0x1C3C),
    (0x1C7E, 0x1C7F),
    (0x203C, 0x203D),
    (0x2047, 0x2049),
    (0x2CF9, 0x2CFB),
    (0x2E2E, 0x2E2E),
    (0x2E3C, 0x2E3C),
    (0x2E53, 0x2E54),
    (0x3002, 0x3002),
    (0xA4FF, 0xA4FF),
    (0xA60E, 0xA60F),
    (0xA6F3, 0xA6F3),
    (0xA6F7, 0xA6F7),
    (0xA876, 0xA877),
    (0xA8CE, 0xA8CF),
    (0xA92F, 0xA92F),
    (0xA9C8, 0xA9C9),
    (0xAA5D, 0xAA5F),
    (0xAAF0, 0xAAF1),
    (0xABEB, 0xABEB),
    (0xFE12, 0xFE12),
    (0xFE15, 0xFE16),
    (0xFE56, 0xFE57),
    (0xFF01, 0xFF01),
    (0xFF1F, 0xFF1F),
    (0xFF61, 0xFF61),
    (0x10A56, 0x10A57),
    (0x10F55, 0x10F59),
    (0x10F86, 0x10F89),
    (0x11047, 0x11048),
    (0x110BE, 0x110C1),
    (0x11141, 0x11143),
    (0x111C5, 0x111C6),
    (0x111CD, 0x111CD),
    (0x111DE, 0x111DF),
    (0x11238, 0x11239),
    (0x1123B, 0x1123C),
    (0x112A9, 0x112A9),
    (0x113D4, 0x113D5),
    (0x1144B, 0x1144C),
    (0x115C2, 0x115C3),
    (0x115C9, 0x115D7),
    (0x11641, 0x11642),
    (0x1173C, 0x1173E),
    (0x11944, 0x11944),
    (0x11946, 0x11946),
    (0x11A42, 0x11A43),
    (0x11A9B, 0x11A9C),
    (0x11C41, 0x11C42),
    (0x11EF7, 0x11EF8),
    (0x11F43, 0x11F44),
    (0x16A6E, 0x16A6F),
    (0x16AF5, 0x16AF5),
    (0x16B37, 0x16B38),
    (0x16B44, 0x16B44),
    (0x16D6E, 0x16D6F),
    (0x16E98, 0x16E98),
    (0x1BC9F, 0x1BC9F),
    (0x1DA88, 0x1DA88),
];

const WORD_NUMBER_RANGES: &[(u32, u32)] = &[
    (0x30, 0x39),
    (0xB2, 0xB3),
    (0xB9, 0xB9),
    (0xBC, 0xBE),
    (0x660, 0x669),
    (0x6F0, 0x6F9),
    (0x7C0, 0x7C9),
    (0x966, 0x96F),
    (0x9E6, 0x9EF),
    (0x9F4, 0x9F9),
    (0xA66, 0xA6F),
    (0xAE6, 0xAEF),
    (0xB66, 0xB6F),
    (0xB72, 0xB77),
    (0xBE6, 0xBF2),
    (0xC66, 0xC6F),
    (0xC78, 0xC7E),
    (0xCE6, 0xCEF),
    (0xD58, 0xD5E),
    (0xD66, 0xD78),
    (0xDE6, 0xDEF),
    (0xE50, 0xE59),
    (0xED0, 0xED9),
    (0xF20, 0xF33),
    (0x1040, 0x1049),
    (0x1090, 0x1099),
    (0x1369, 0x137C),
    (0x16EE, 0x16F0),
    (0x17E0, 0x17E9),
    (0x17F0, 0x17F9),
    (0x1810, 0x1819),
    (0x1946, 0x194F),
    (0x19D0, 0x19DA),
    (0x1A80, 0x1A89),
    (0x1A90, 0x1A99),
    (0x1B50, 0x1B59),
    (0x1BB0, 0x1BB9),
    (0x1C40, 0x1C49),
    (0x1C50, 0x1C59),
    (0x2070, 0x2070),
    (0x2074, 0x2079),
    (0x2080, 0x2089),
    (0x2150, 0x2182),
    (0x2185, 0x2189),
    (0x2460, 0x249B),
    (0x24EA, 0x24FF),
    (0x2776, 0x2793),
    (0x2CFD, 0x2CFD),
    (0x3007, 0x3007),
    (0x3021, 0x3029),
    (0x3038, 0x303A),
    (0x3192, 0x3195),
    (0x3220, 0x3229),
    (0x3248, 0x324F),
    (0x3251, 0x325F),
    (0x3280, 0x3289),
    (0x32B1, 0x32BF),
    (0xA620, 0xA629),
    (0xA6E6, 0xA6EF),
    (0xA830, 0xA835),
    (0xA8D0, 0xA8D9),
    (0xA900, 0xA909),
    (0xA9D0, 0xA9D9),
    (0xA9F0, 0xA9F9),
    (0xAA50, 0xAA59),
    (0xABF0, 0xABF9),
    (0xFF10, 0xFF19),
    (0x10107, 0x10133),
    (0x10140, 0x10178),
    (0x1018A, 0x1018B),
    (0x102E1, 0x102FB),
    (0x10320, 0x10323),
    (0x10341, 0x10341),
    (0x1034A, 0x1034A),
    (0x103D1, 0x103D5),
    (0x104A0, 0x104A9),
    (0x10858, 0x1085F),
    (0x10879, 0x1087F),
    (0x108A7, 0x108AF),
    (0x108FB, 0x108FF),
    (0x10916, 0x1091B),
    (0x109BC, 0x109BD),
    (0x109C0, 0x109CF),
    (0x109D2, 0x109FF),
    (0x10A40, 0x10A48),
    (0x10A7D, 0x10A7E),
    (0x10A9D, 0x10A9F),
    (0x10AEB, 0x10AEF),
    (0x10B58, 0x10B5F),
    (0x10B78, 0x10B7F),
    (0x10BA9, 0x10BAF),
    (0x10CFA, 0x10CFF),
    (0x10D30, 0x10D39),
    (0x10D40, 0x10D49),
    (0x10E60, 0x10E7E),
    (0x10F1D, 0x10F26),
    (0x10F51, 0x10F54),
    (0x10FC5, 0x10FCB),
    (0x11052, 0x1106F),
    (0x110F0, 0x110F9),
    (0x11136, 0x1113F),
    (0x111D0, 0x111D9),
    (0x111E1, 0x111F4),
    (0x112F0, 0x112F9),
    (0x11450, 0x11459),
    (0x114D0, 0x114D9),
    (0x11650, 0x11659),
    (0x116C0, 0x116C9),
    (0x116D0, 0x116E3),
    (0x11730, 0x1173B),
    (0x118E0, 0x118F2),
    (0x11950, 0x11959),
    (0x11BF0, 0x11BF9),
    (0x11C50, 0x11C6C),
    (0x11D50, 0x11D59),
    (0x11DA0, 0x11DA9),
    (0x11F50, 0x11F59),
    (0x11FC0, 0x11FD4),
    (0x12400, 0x1246E),
    (0x16130, 0x16139),
    (0x16A60, 0x16A69),
    (0x16AC0, 0x16AC9),
    (0x16B50, 0x16B59),
    (0x16B5B, 0x16B61),
    (0x16D70, 0x16D79),
    (0x16E80, 0x16E96),
    (0x1CCF0, 0x1CCF9),
    (0x1D2C0, 0x1D2D3),
    (0x1D2E0, 0x1D2F3),
    (0x1D360, 0x1D378),
    (0x1D7CE, 0x1D7FF),
    (0x1E140, 0x1E149),
    (0x1E2F0, 0x1E2F9),
    (0x1E4F0, 0x1E4F9),
    (0x1E5F1, 0x1E5FA),
    (0x1E8C7, 0x1E8CF),
    (0x1E950, 0x1E959),
    (0x1EC71, 0x1ECAB),
    (0x1ECAD, 0x1ECAF),
    (0x1ECB1, 0x1ECB4),
    (0x1ED01, 0x1ED2D),
    (0x1ED2F, 0x1ED3D),
    (0x1F100, 0x1F10C),
    (0x1FBF0, 0x1FBF9),
];

// Unicode16 Line_Break and F/W/H East_Asian_Width property data; precomposed Hangul LV/LVT
// syllables are computed by line_break_class.
const LINE_BREAK_RANGES: &[(u32, u32, TextLineBreakClass)] = &[
    (0x0, 0x8, TextLineBreakClass::CombiningMark),
    (0x9, 0x9, TextLineBreakClass::BreakAfter),
    (0xA, 0xA, TextLineBreakClass::LineFeed),
    (0xB, 0xC, TextLineBreakClass::Mandatory),
    (0xD, 0xD, TextLineBreakClass::CarriageReturn),
    (0xE, 0x1F, TextLineBreakClass::CombiningMark),
    (0x20, 0x20, TextLineBreakClass::Space),
    (0x21, 0x21, TextLineBreakClass::Exclamation),
    (0x22, 0x22, TextLineBreakClass::Quotation),
    (0x23, 0x23, TextLineBreakClass::Alphabetic),
    (0x24, 0x24, TextLineBreakClass::Prefix),
    (0x25, 0x25, TextLineBreakClass::Postfix),
    (0x26, 0x26, TextLineBreakClass::Alphabetic),
    (0x27, 0x27, TextLineBreakClass::Quotation),
    (0x28, 0x28, TextLineBreakClass::OpenPunctuation),
    (0x29, 0x29, TextLineBreakClass::CloseParenthesis),
    (0x2A, 0x2A, TextLineBreakClass::Alphabetic),
    (0x2B, 0x2B, TextLineBreakClass::Prefix),
    (0x2C, 0x2C, TextLineBreakClass::InfixSeparator),
    (0x2D, 0x2D, TextLineBreakClass::Hyphen),
    (0x2E, 0x2E, TextLineBreakClass::InfixSeparator),
    (0x2F, 0x2F, TextLineBreakClass::Symbol),
    (0x30, 0x39, TextLineBreakClass::Numeric),
    (0x3A, 0x3B, TextLineBreakClass::InfixSeparator),
    (0x3C, 0x3E, TextLineBreakClass::Alphabetic),
    (0x3F, 0x3F, TextLineBreakClass::Exclamation),
    (0x40, 0x5A, TextLineBreakClass::Alphabetic),
    (0x5B, 0x5B, TextLineBreakClass::OpenPunctuation),
    (0x5C, 0x5C, TextLineBreakClass::Prefix),
    (0x5D, 0x5D, TextLineBreakClass::CloseParenthesis),
    (0x5E, 0x7A, TextLineBreakClass::Alphabetic),
    (0x7B, 0x7B, TextLineBreakClass::OpenPunctuation),
    (0x7C, 0x7C, TextLineBreakClass::BreakAfter),
    (0x7D, 0x7D, TextLineBreakClass::ClosePunctuation),
    (0x7E, 0x7E, TextLineBreakClass::Alphabetic),
    (0x7F, 0x84, TextLineBreakClass::CombiningMark),
    (0x85, 0x85, TextLineBreakClass::NextLine),
    (0x86, 0x9F, TextLineBreakClass::CombiningMark),
    (0xA0, 0xA0, TextLineBreakClass::Glue),
    (0xA1, 0xA1, TextLineBreakClass::OpenPunctuation),
    (0xA2, 0xA2, TextLineBreakClass::Postfix),
    (0xA3, 0xA5, TextLineBreakClass::Prefix),
    (0xA6, 0xA6, TextLineBreakClass::Alphabetic),
    (0xA7, 0xA8, TextLineBreakClass::Ambiguous),
    (0xA9, 0xA9, TextLineBreakClass::Alphabetic),
    (0xAA, 0xAA, TextLineBreakClass::Ambiguous),
    (0xAB, 0xAB, TextLineBreakClass::Quotation),
    (0xAC, 0xAC, TextLineBreakClass::Alphabetic),
    (0xAD, 0xAD, TextLineBreakClass::BreakAfter),
    (0xAE, 0xAF, TextLineBreakClass::Alphabetic),
    (0xB0, 0xB0, TextLineBreakClass::Postfix),
    (0xB1, 0xB1, TextLineBreakClass::Prefix),
    (0xB2, 0xB3, TextLineBreakClass::Ambiguous),
    (0xB4, 0xB4, TextLineBreakClass::BreakBefore),
    (0xB5, 0xB5, TextLineBreakClass::Alphabetic),
    (0xB6, 0xBA, TextLineBreakClass::Ambiguous),
    (0xBB, 0xBB, TextLineBreakClass::Quotation),
    (0xBC, 0xBE, TextLineBreakClass::Ambiguous),
    (0xBF, 0xBF, TextLineBreakClass::OpenPunctuation),
    (0xC0, 0xD6, TextLineBreakClass::Alphabetic),
    (0xD7, 0xD7, TextLineBreakClass::Ambiguous),
    (0xD8, 0xF6, TextLineBreakClass::Alphabetic),
    (0xF7, 0xF7, TextLineBreakClass::Ambiguous),
    (0xF8, 0x2C6, TextLineBreakClass::Alphabetic),
    (0x2C7, 0x2C7, TextLineBreakClass::Ambiguous),
    (0x2C8, 0x2C8, TextLineBreakClass::BreakBefore),
    (0x2C9, 0x2CB, TextLineBreakClass::Ambiguous),
    (0x2CC, 0x2CC, TextLineBreakClass::BreakBefore),
    (0x2CD, 0x2CD, TextLineBreakClass::Ambiguous),
    (0x2CE, 0x2CF, TextLineBreakClass::Alphabetic),
    (0x2D0, 0x2D0, TextLineBreakClass::Ambiguous),
    (0x2D1, 0x2D7, TextLineBreakClass::Alphabetic),
    (0x2D8, 0x2DB, TextLineBreakClass::Ambiguous),
    (0x2DC, 0x2DC, TextLineBreakClass::Alphabetic),
    (0x2DD, 0x2DD, TextLineBreakClass::Ambiguous),
    (0x2DE, 0x2DE, TextLineBreakClass::Alphabetic),
    (0x2DF, 0x2DF, TextLineBreakClass::BreakBefore),
    (0x2E0, 0x2FF, TextLineBreakClass::Alphabetic),
    (0x300, 0x34E, TextLineBreakClass::CombiningMark),
    (0x34F, 0x34F, TextLineBreakClass::Glue),
    (0x350, 0x35B, TextLineBreakClass::CombiningMark),
    (0x35C, 0x362, TextLineBreakClass::Glue),
    (0x363, 0x36F, TextLineBreakClass::CombiningMark),
    (0x370, 0x377, TextLineBreakClass::Alphabetic),
    (0x37A, 0x37D, TextLineBreakClass::Alphabetic),
    (0x37E, 0x37E, TextLineBreakClass::InfixSeparator),
    (0x37F, 0x37F, TextLineBreakClass::Alphabetic),
    (0x384, 0x38A, TextLineBreakClass::Alphabetic),
    (0x38C, 0x38C, TextLineBreakClass::Alphabetic),
    (0x38E, 0x3A1, TextLineBreakClass::Alphabetic),
    (0x3A3, 0x482, TextLineBreakClass::Alphabetic),
    (0x483, 0x489, TextLineBreakClass::CombiningMark),
    (0x48A, 0x52F, TextLineBreakClass::Alphabetic),
    (0x531, 0x556, TextLineBreakClass::Alphabetic),
    (0x559, 0x588, TextLineBreakClass::Alphabetic),
    (0x589, 0x589, TextLineBreakClass::InfixSeparator),
    (0x58A, 0x58A, TextLineBreakClass::BreakAfter),
    (0x58D, 0x58E, TextLineBreakClass::Alphabetic),
    (0x58F, 0x58F, TextLineBreakClass::Prefix),
    (0x591, 0x5BD, TextLineBreakClass::CombiningMark),
    (0x5BE, 0x5BE, TextLineBreakClass::BreakAfter),
    (0x5BF, 0x5BF, TextLineBreakClass::CombiningMark),
    (0x5C0, 0x5C0, TextLineBreakClass::Alphabetic),
    (0x5C1, 0x5C2, TextLineBreakClass::CombiningMark),
    (0x5C3, 0x5C3, TextLineBreakClass::Alphabetic),
    (0x5C4, 0x5C5, TextLineBreakClass::CombiningMark),
    (0x5C6, 0x5C6, TextLineBreakClass::Exclamation),
    (0x5C7, 0x5C7, TextLineBreakClass::CombiningMark),
    (0x5D0, 0x5EA, TextLineBreakClass::HebrewLetter),
    (0x5EF, 0x5F2, TextLineBreakClass::HebrewLetter),
    (0x5F3, 0x5F4, TextLineBreakClass::Alphabetic),
    (0x600, 0x605, TextLineBreakClass::Numeric),
    (0x606, 0x608, TextLineBreakClass::Alphabetic),
    (0x609, 0x60B, TextLineBreakClass::Postfix),
    (0x60C, 0x60D, TextLineBreakClass::InfixSeparator),
    (0x60E, 0x60F, TextLineBreakClass::Alphabetic),
    (0x610, 0x61A, TextLineBreakClass::CombiningMark),
    (0x61B, 0x61B, TextLineBreakClass::Exclamation),
    (0x61C, 0x61C, TextLineBreakClass::CombiningMark),
    (0x61D, 0x61F, TextLineBreakClass::Exclamation),
    (0x620, 0x64A, TextLineBreakClass::Alphabetic),
    (0x64B, 0x65F, TextLineBreakClass::CombiningMark),
    (0x660, 0x669, TextLineBreakClass::Numeric),
    (0x66A, 0x66A, TextLineBreakClass::Postfix),
    (0x66B, 0x66C, TextLineBreakClass::Numeric),
    (0x66D, 0x66F, TextLineBreakClass::Alphabetic),
    (0x670, 0x670, TextLineBreakClass::CombiningMark),
    (0x671, 0x6D3, TextLineBreakClass::Alphabetic),
    (0x6D4, 0x6D4, TextLineBreakClass::Exclamation),
    (0x6D5, 0x6D5, TextLineBreakClass::Alphabetic),
    (0x6D6, 0x6DC, TextLineBreakClass::CombiningMark),
    (0x6DD, 0x6DD, TextLineBreakClass::Numeric),
    (0x6DE, 0x6DE, TextLineBreakClass::Alphabetic),
    (0x6DF, 0x6E4, TextLineBreakClass::CombiningMark),
    (0x6E5, 0x6E6, TextLineBreakClass::Alphabetic),
    (0x6E7, 0x6E8, TextLineBreakClass::CombiningMark),
    (0x6E9, 0x6E9, TextLineBreakClass::Alphabetic),
    (0x6EA, 0x6ED, TextLineBreakClass::CombiningMark),
    (0x6EE, 0x6EF, TextLineBreakClass::Alphabetic),
    (0x6F0, 0x6F9, TextLineBreakClass::Numeric),
    (0x6FA, 0x70D, TextLineBreakClass::Alphabetic),
    (0x70F, 0x710, TextLineBreakClass::Alphabetic),
    (0x711, 0x711, TextLineBreakClass::CombiningMark),
    (0x712, 0x72F, TextLineBreakClass::Alphabetic),
    (0x730, 0x74A, TextLineBreakClass::CombiningMark),
    (0x74D, 0x7A5, TextLineBreakClass::Alphabetic),
    (0x7A6, 0x7B0, TextLineBreakClass::CombiningMark),
    (0x7B1, 0x7B1, TextLineBreakClass::Alphabetic),
    (0x7C0, 0x7C9, TextLineBreakClass::Numeric),
    (0x7CA, 0x7EA, TextLineBreakClass::Alphabetic),
    (0x7EB, 0x7F3, TextLineBreakClass::CombiningMark),
    (0x7F4, 0x7F7, TextLineBreakClass::Alphabetic),
    (0x7F8, 0x7F8, TextLineBreakClass::InfixSeparator),
    (0x7F9, 0x7F9, TextLineBreakClass::Exclamation),
    (0x7FA, 0x7FA, TextLineBreakClass::Alphabetic),
    (0x7FD, 0x7FD, TextLineBreakClass::CombiningMark),
    (0x7FE, 0x7FF, TextLineBreakClass::Prefix),
    (0x800, 0x815, TextLineBreakClass::Alphabetic),
    (0x816, 0x819, TextLineBreakClass::CombiningMark),
    (0x81A, 0x81A, TextLineBreakClass::Alphabetic),
    (0x81B, 0x823, TextLineBreakClass::CombiningMark),
    (0x824, 0x824, TextLineBreakClass::Alphabetic),
    (0x825, 0x827, TextLineBreakClass::CombiningMark),
    (0x828, 0x828, TextLineBreakClass::Alphabetic),
    (0x829, 0x82D, TextLineBreakClass::CombiningMark),
    (0x830, 0x83E, TextLineBreakClass::Alphabetic),
    (0x840, 0x858, TextLineBreakClass::Alphabetic),
    (0x859, 0x85B, TextLineBreakClass::CombiningMark),
    (0x85E, 0x85E, TextLineBreakClass::Alphabetic),
    (0x860, 0x86A, TextLineBreakClass::Alphabetic),
    (0x870, 0x88E, TextLineBreakClass::Alphabetic),
    (0x890, 0x891, TextLineBreakClass::Numeric),
    (0x897, 0x89F, TextLineBreakClass::CombiningMark),
    (0x8A0, 0x8C9, TextLineBreakClass::Alphabetic),
    (0x8CA, 0x8E1, TextLineBreakClass::CombiningMark),
    (0x8E2, 0x8E2, TextLineBreakClass::Numeric),
    (0x8E3, 0x903, TextLineBreakClass::CombiningMark),
    (0x904, 0x939, TextLineBreakClass::Alphabetic),
    (0x93A, 0x93C, TextLineBreakClass::CombiningMark),
    (0x93D, 0x93D, TextLineBreakClass::Alphabetic),
    (0x93E, 0x94F, TextLineBreakClass::CombiningMark),
    (0x950, 0x950, TextLineBreakClass::Alphabetic),
    (0x951, 0x957, TextLineBreakClass::CombiningMark),
    (0x958, 0x961, TextLineBreakClass::Alphabetic),
    (0x962, 0x963, TextLineBreakClass::CombiningMark),
    (0x964, 0x965, TextLineBreakClass::BreakAfter),
    (0x966, 0x96F, TextLineBreakClass::Numeric),
    (0x970, 0x980, TextLineBreakClass::Alphabetic),
    (0x981, 0x983, TextLineBreakClass::CombiningMark),
    (0x985, 0x98C, TextLineBreakClass::Alphabetic),
    (0x98F, 0x990, TextLineBreakClass::Alphabetic),
    (0x993, 0x9A8, TextLineBreakClass::Alphabetic),
    (0x9AA, 0x9B0, TextLineBreakClass::Alphabetic),
    (0x9B2, 0x9B2, TextLineBreakClass::Alphabetic),
    (0x9B6, 0x9B9, TextLineBreakClass::Alphabetic),
    (0x9BC, 0x9BC, TextLineBreakClass::CombiningMark),
    (0x9BD, 0x9BD, TextLineBreakClass::Alphabetic),
    (0x9BE, 0x9C4, TextLineBreakClass::CombiningMark),
    (0x9C7, 0x9C8, TextLineBreakClass::CombiningMark),
    (0x9CB, 0x9CD, TextLineBreakClass::CombiningMark),
    (0x9CE, 0x9CE, TextLineBreakClass::Alphabetic),
    (0x9D7, 0x9D7, TextLineBreakClass::CombiningMark),
    (0x9DC, 0x9DD, TextLineBreakClass::Alphabetic),
    (0x9DF, 0x9E1, TextLineBreakClass::Alphabetic),
    (0x9E2, 0x9E3, TextLineBreakClass::CombiningMark),
    (0x9E6, 0x9EF, TextLineBreakClass::Numeric),
    (0x9F0, 0x9F1, TextLineBreakClass::Alphabetic),
    (0x9F2, 0x9F3, TextLineBreakClass::Postfix),
    (0x9F4, 0x9F8, TextLineBreakClass::Alphabetic),
    (0x9F9, 0x9F9, TextLineBreakClass::Postfix),
    (0x9FA, 0x9FA, TextLineBreakClass::Alphabetic),
    (0x9FB, 0x9FB, TextLineBreakClass::Prefix),
    (0x9FC, 0x9FD, TextLineBreakClass::Alphabetic),
    (0x9FE, 0x9FE, TextLineBreakClass::CombiningMark),
    (0xA01, 0xA03, TextLineBreakClass::CombiningMark),
    (0xA05, 0xA0A, TextLineBreakClass::Alphabetic),
    (0xA0F, 0xA10, TextLineBreakClass::Alphabetic),
    (0xA13, 0xA28, TextLineBreakClass::Alphabetic),
    (0xA2A, 0xA30, TextLineBreakClass::Alphabetic),
    (0xA32, 0xA33, TextLineBreakClass::Alphabetic),
    (0xA35, 0xA36, TextLineBreakClass::Alphabetic),
    (0xA38, 0xA39, TextLineBreakClass::Alphabetic),
    (0xA3C, 0xA3C, TextLineBreakClass::CombiningMark),
    (0xA3E, 0xA42, TextLineBreakClass::CombiningMark),
    (0xA47, 0xA48, TextLineBreakClass::CombiningMark),
    (0xA4B, 0xA4D, TextLineBreakClass::CombiningMark),
    (0xA51, 0xA51, TextLineBreakClass::CombiningMark),
    (0xA59, 0xA5C, TextLineBreakClass::Alphabetic),
    (0xA5E, 0xA5E, TextLineBreakClass::Alphabetic),
    (0xA66, 0xA6F, TextLineBreakClass::Numeric),
    (0xA70, 0xA71, TextLineBreakClass::CombiningMark),
    (0xA72, 0xA74, TextLineBreakClass::Alphabetic),
    (0xA75, 0xA75, TextLineBreakClass::CombiningMark),
    (0xA76, 0xA76, TextLineBreakClass::Alphabetic),
    (0xA81, 0xA83, TextLineBreakClass::CombiningMark),
    (0xA85, 0xA8D, TextLineBreakClass::Alphabetic),
    (0xA8F, 0xA91, TextLineBreakClass::Alphabetic),
    (0xA93, 0xAA8, TextLineBreakClass::Alphabetic),
    (0xAAA, 0xAB0, TextLineBreakClass::Alphabetic),
    (0xAB2, 0xAB3, TextLineBreakClass::Alphabetic),
    (0xAB5, 0xAB9, TextLineBreakClass::Alphabetic),
    (0xABC, 0xABC, TextLineBreakClass::CombiningMark),
    (0xABD, 0xABD, TextLineBreakClass::Alphabetic),
    (0xABE, 0xAC5, TextLineBreakClass::CombiningMark),
    (0xAC7, 0xAC9, TextLineBreakClass::CombiningMark),
    (0xACB, 0xACD, TextLineBreakClass::CombiningMark),
    (0xAD0, 0xAD0, TextLineBreakClass::Alphabetic),
    (0xAE0, 0xAE1, TextLineBreakClass::Alphabetic),
    (0xAE2, 0xAE3, TextLineBreakClass::CombiningMark),
    (0xAE6, 0xAEF, TextLineBreakClass::Numeric),
    (0xAF0, 0xAF0, TextLineBreakClass::Alphabetic),
    (0xAF1, 0xAF1, TextLineBreakClass::Prefix),
    (0xAF9, 0xAF9, TextLineBreakClass::Alphabetic),
    (0xAFA, 0xAFF, TextLineBreakClass::CombiningMark),
    (0xB01, 0xB03, TextLineBreakClass::CombiningMark),
    (0xB05, 0xB0C, TextLineBreakClass::Alphabetic),
    (0xB0F, 0xB10, TextLineBreakClass::Alphabetic),
    (0xB13, 0xB28, TextLineBreakClass::Alphabetic),
    (0xB2A, 0xB30, TextLineBreakClass::Alphabetic),
    (0xB32, 0xB33, TextLineBreakClass::Alphabetic),
    (0xB35, 0xB39, TextLineBreakClass::Alphabetic),
    (0xB3C, 0xB3C, TextLineBreakClass::CombiningMark),
    (0xB3D, 0xB3D, TextLineBreakClass::Alphabetic),
    (0xB3E, 0xB44, TextLineBreakClass::CombiningMark),
    (0xB47, 0xB48, TextLineBreakClass::CombiningMark),
    (0xB4B, 0xB4D, TextLineBreakClass::CombiningMark),
    (0xB55, 0xB57, TextLineBreakClass::CombiningMark),
    (0xB5C, 0xB5D, TextLineBreakClass::Alphabetic),
    (0xB5F, 0xB61, TextLineBreakClass::Alphabetic),
    (0xB62, 0xB63, TextLineBreakClass::CombiningMark),
    (0xB66, 0xB6F, TextLineBreakClass::Numeric),
    (0xB70, 0xB77, TextLineBreakClass::Alphabetic),
    (0xB82, 0xB82, TextLineBreakClass::CombiningMark),
    (0xB83, 0xB83, TextLineBreakClass::Alphabetic),
    (0xB85, 0xB8A, TextLineBreakClass::Alphabetic),
    (0xB8E, 0xB90, TextLineBreakClass::Alphabetic),
    (0xB92, 0xB95, TextLineBreakClass::Alphabetic),
    (0xB99, 0xB9A, TextLineBreakClass::Alphabetic),
    (0xB9C, 0xB9C, TextLineBreakClass::Alphabetic),
    (0xB9E, 0xB9F, TextLineBreakClass::Alphabetic),
    (0xBA3, 0xBA4, TextLineBreakClass::Alphabetic),
    (0xBA8, 0xBAA, TextLineBreakClass::Alphabetic),
    (0xBAE, 0xBB9, TextLineBreakClass::Alphabetic),
    (0xBBE, 0xBC2, TextLineBreakClass::CombiningMark),
    (0xBC6, 0xBC8, TextLineBreakClass::CombiningMark),
    (0xBCA, 0xBCD, TextLineBreakClass::CombiningMark),
    (0xBD0, 0xBD0, TextLineBreakClass::Alphabetic),
    (0xBD7, 0xBD7, TextLineBreakClass::CombiningMark),
    (0xBE6, 0xBEF, TextLineBreakClass::Numeric),
    (0xBF0, 0xBF8, TextLineBreakClass::Alphabetic),
    (0xBF9, 0xBF9, TextLineBreakClass::Prefix),
    (0xBFA, 0xBFA, TextLineBreakClass::Alphabetic),
    (0xC00, 0xC04, TextLineBreakClass::CombiningMark),
    (0xC05, 0xC0C, TextLineBreakClass::Alphabetic),
    (0xC0E, 0xC10, TextLineBreakClass::Alphabetic),
    (0xC12, 0xC28, TextLineBreakClass::Alphabetic),
    (0xC2A, 0xC39, TextLineBreakClass::Alphabetic),
    (0xC3C, 0xC3C, TextLineBreakClass::CombiningMark),
    (0xC3D, 0xC3D, TextLineBreakClass::Alphabetic),
    (0xC3E, 0xC44, TextLineBreakClass::CombiningMark),
    (0xC46, 0xC48, TextLineBreakClass::CombiningMark),
    (0xC4A, 0xC4D, TextLineBreakClass::CombiningMark),
    (0xC55, 0xC56, TextLineBreakClass::CombiningMark),
    (0xC58, 0xC5A, TextLineBreakClass::Alphabetic),
    (0xC5D, 0xC5D, TextLineBreakClass::Alphabetic),
    (0xC60, 0xC61, TextLineBreakClass::Alphabetic),
    (0xC62, 0xC63, TextLineBreakClass::CombiningMark),
    (0xC66, 0xC6F, TextLineBreakClass::Numeric),
    (0xC77, 0xC77, TextLineBreakClass::BreakBefore),
    (0xC78, 0xC80, TextLineBreakClass::Alphabetic),
    (0xC81, 0xC83, TextLineBreakClass::CombiningMark),
    (0xC84, 0xC84, TextLineBreakClass::BreakBefore),
    (0xC85, 0xC8C, TextLineBreakClass::Alphabetic),
    (0xC8E, 0xC90, TextLineBreakClass::Alphabetic),
    (0xC92, 0xCA8, TextLineBreakClass::Alphabetic),
    (0xCAA, 0xCB3, TextLineBreakClass::Alphabetic),
    (0xCB5, 0xCB9, TextLineBreakClass::Alphabetic),
    (0xCBC, 0xCBC, TextLineBreakClass::CombiningMark),
    (0xCBD, 0xCBD, TextLineBreakClass::Alphabetic),
    (0xCBE, 0xCC4, TextLineBreakClass::CombiningMark),
    (0xCC6, 0xCC8, TextLineBreakClass::CombiningMark),
    (0xCCA, 0xCCD, TextLineBreakClass::CombiningMark),
    (0xCD5, 0xCD6, TextLineBreakClass::CombiningMark),
    (0xCDD, 0xCDE, TextLineBreakClass::Alphabetic),
    (0xCE0, 0xCE1, TextLineBreakClass::Alphabetic),
    (0xCE2, 0xCE3, TextLineBreakClass::CombiningMark),
    (0xCE6, 0xCEF, TextLineBreakClass::Numeric),
    (0xCF1, 0xCF2, TextLineBreakClass::Alphabetic),
    (0xCF3, 0xCF3, TextLineBreakClass::CombiningMark),
    (0xD00, 0xD03, TextLineBreakClass::CombiningMark),
    (0xD04, 0xD0C, TextLineBreakClass::Alphabetic),
    (0xD0E, 0xD10, TextLineBreakClass::Alphabetic),
    (0xD12, 0xD3A, TextLineBreakClass::Alphabetic),
    (0xD3B, 0xD3C, TextLineBreakClass::CombiningMark),
    (0xD3D, 0xD3D, TextLineBreakClass::Alphabetic),
    (0xD3E, 0xD44, TextLineBreakClass::CombiningMark),
    (0xD46, 0xD48, TextLineBreakClass::CombiningMark),
    (0xD4A, 0xD4D, TextLineBreakClass::CombiningMark),
    (0xD4E, 0xD4F, TextLineBreakClass::Alphabetic),
    (0xD54, 0xD56, TextLineBreakClass::Alphabetic),
    (0xD57, 0xD57, TextLineBreakClass::CombiningMark),
    (0xD58, 0xD61, TextLineBreakClass::Alphabetic),
    (0xD62, 0xD63, TextLineBreakClass::CombiningMark),
    (0xD66, 0xD6F, TextLineBreakClass::Numeric),
    (0xD70, 0xD78, TextLineBreakClass::Alphabetic),
    (0xD79, 0xD79, TextLineBreakClass::Postfix),
    (0xD7A, 0xD7F, TextLineBreakClass::Alphabetic),
    (0xD81, 0xD83, TextLineBreakClass::CombiningMark),
    (0xD85, 0xD96, TextLineBreakClass::Alphabetic),
    (0xD9A, 0xDB1, TextLineBreakClass::Alphabetic),
    (0xDB3, 0xDBB, TextLineBreakClass::Alphabetic),
    (0xDBD, 0xDBD, TextLineBreakClass::Alphabetic),
    (0xDC0, 0xDC6, TextLineBreakClass::Alphabetic),
    (0xDCA, 0xDCA, TextLineBreakClass::CombiningMark),
    (0xDCF, 0xDD4, TextLineBreakClass::CombiningMark),
    (0xDD6, 0xDD6, TextLineBreakClass::CombiningMark),
    (0xDD8, 0xDDF, TextLineBreakClass::CombiningMark),
    (0xDE6, 0xDEF, TextLineBreakClass::Numeric),
    (0xDF2, 0xDF3, TextLineBreakClass::CombiningMark),
    (0xDF4, 0xDF4, TextLineBreakClass::Alphabetic),
    (0xE01, 0xE3A, TextLineBreakClass::ComplexContext),
    (0xE3F, 0xE3F, TextLineBreakClass::Prefix),
    (0xE40, 0xE4E, TextLineBreakClass::ComplexContext),
    (0xE4F, 0xE4F, TextLineBreakClass::Alphabetic),
    (0xE50, 0xE59, TextLineBreakClass::Numeric),
    (0xE5A, 0xE5B, TextLineBreakClass::BreakAfter),
    (0xE81, 0xE82, TextLineBreakClass::ComplexContext),
    (0xE84, 0xE84, TextLineBreakClass::ComplexContext),
    (0xE86, 0xE8A, TextLineBreakClass::ComplexContext),
    (0xE8C, 0xEA3, TextLineBreakClass::ComplexContext),
    (0xEA5, 0xEA5, TextLineBreakClass::ComplexContext),
    (0xEA7, 0xEBD, TextLineBreakClass::ComplexContext),
    (0xEC0, 0xEC4, TextLineBreakClass::ComplexContext),
    (0xEC6, 0xEC6, TextLineBreakClass::ComplexContext),
    (0xEC8, 0xECE, TextLineBreakClass::ComplexContext),
    (0xED0, 0xED9, TextLineBreakClass::Numeric),
    (0xEDC, 0xEDF, TextLineBreakClass::ComplexContext),
    (0xF00, 0xF00, TextLineBreakClass::Alphabetic),
    (0xF01, 0xF04, TextLineBreakClass::BreakBefore),
    (0xF05, 0xF05, TextLineBreakClass::Alphabetic),
    (0xF06, 0xF07, TextLineBreakClass::BreakBefore),
    (0xF08, 0xF08, TextLineBreakClass::Glue),
    (0xF09, 0xF0A, TextLineBreakClass::BreakBefore),
    (0xF0B, 0xF0B, TextLineBreakClass::BreakAfter),
    (0xF0C, 0xF0C, TextLineBreakClass::Glue),
    (0xF0D, 0xF11, TextLineBreakClass::Exclamation),
    (0xF12, 0xF12, TextLineBreakClass::Glue),
    (0xF13, 0xF13, TextLineBreakClass::Alphabetic),
    (0xF14, 0xF14, TextLineBreakClass::Exclamation),
    (0xF15, 0xF17, TextLineBreakClass::Alphabetic),
    (0xF18, 0xF19, TextLineBreakClass::CombiningMark),
    (0xF1A, 0xF1F, TextLineBreakClass::Alphabetic),
    (0xF20, 0xF29, TextLineBreakClass::Numeric),
    (0xF2A, 0xF33, TextLineBreakClass::Alphabetic),
    (0xF34, 0xF34, TextLineBreakClass::BreakAfter),
    (0xF35, 0xF35, TextLineBreakClass::CombiningMark),
    (0xF36, 0xF36, TextLineBreakClass::Alphabetic),
    (0xF37, 0xF37, TextLineBreakClass::CombiningMark),
    (0xF38, 0xF38, TextLineBreakClass::Alphabetic),
    (0xF39, 0xF39, TextLineBreakClass::CombiningMark),
    (0xF3A, 0xF3A, TextLineBreakClass::OpenPunctuation),
    (0xF3B, 0xF3B, TextLineBreakClass::ClosePunctuation),
    (0xF3C, 0xF3C, TextLineBreakClass::OpenPunctuation),
    (0xF3D, 0xF3D, TextLineBreakClass::ClosePunctuation),
    (0xF3E, 0xF3F, TextLineBreakClass::CombiningMark),
    (0xF40, 0xF47, TextLineBreakClass::Alphabetic),
    (0xF49, 0xF6C, TextLineBreakClass::Alphabetic),
    (0xF71, 0xF7E, TextLineBreakClass::CombiningMark),
    (0xF7F, 0xF7F, TextLineBreakClass::BreakAfter),
    (0xF80, 0xF84, TextLineBreakClass::CombiningMark),
    (0xF85, 0xF85, TextLineBreakClass::BreakAfter),
    (0xF86, 0xF87, TextLineBreakClass::CombiningMark),
    (0xF88, 0xF8C, TextLineBreakClass::Alphabetic),
    (0xF8D, 0xF97, TextLineBreakClass::CombiningMark),
    (0xF99, 0xFBC, TextLineBreakClass::CombiningMark),
    (0xFBE, 0xFBF, TextLineBreakClass::BreakAfter),
    (0xFC0, 0xFC5, TextLineBreakClass::Alphabetic),
    (0xFC6, 0xFC6, TextLineBreakClass::CombiningMark),
    (0xFC7, 0xFCC, TextLineBreakClass::Alphabetic),
    (0xFCE, 0xFCF, TextLineBreakClass::Alphabetic),
    (0xFD0, 0xFD1, TextLineBreakClass::BreakBefore),
    (0xFD2, 0xFD2, TextLineBreakClass::BreakAfter),
    (0xFD3, 0xFD3, TextLineBreakClass::BreakBefore),
    (0xFD4, 0xFD8, TextLineBreakClass::Alphabetic),
    (0xFD9, 0xFDA, TextLineBreakClass::Glue),
    (0x1000, 0x103F, TextLineBreakClass::ComplexContext),
    (0x1040, 0x1049, TextLineBreakClass::Numeric),
    (0x104A, 0x104B, TextLineBreakClass::BreakAfter),
    (0x104C, 0x104F, TextLineBreakClass::Alphabetic),
    (0x1050, 0x108F, TextLineBreakClass::ComplexContext),
    (0x1090, 0x1099, TextLineBreakClass::Numeric),
    (0x109A, 0x109F, TextLineBreakClass::ComplexContext),
    (0x10A0, 0x10C5, TextLineBreakClass::Alphabetic),
    (0x10C7, 0x10C7, TextLineBreakClass::Alphabetic),
    (0x10CD, 0x10CD, TextLineBreakClass::Alphabetic),
    (0x10D0, 0x10FF, TextLineBreakClass::Alphabetic),
    (0x1100, 0x115F, TextLineBreakClass::HangulL),
    (0x1160, 0x11A7, TextLineBreakClass::HangulV),
    (0x11A8, 0x11FF, TextLineBreakClass::HangulT),
    (0x1200, 0x1248, TextLineBreakClass::Alphabetic),
    (0x124A, 0x124D, TextLineBreakClass::Alphabetic),
    (0x1250, 0x1256, TextLineBreakClass::Alphabetic),
    (0x1258, 0x1258, TextLineBreakClass::Alphabetic),
    (0x125A, 0x125D, TextLineBreakClass::Alphabetic),
    (0x1260, 0x1288, TextLineBreakClass::Alphabetic),
    (0x128A, 0x128D, TextLineBreakClass::Alphabetic),
    (0x1290, 0x12B0, TextLineBreakClass::Alphabetic),
    (0x12B2, 0x12B5, TextLineBreakClass::Alphabetic),
    (0x12B8, 0x12BE, TextLineBreakClass::Alphabetic),
    (0x12C0, 0x12C0, TextLineBreakClass::Alphabetic),
    (0x12C2, 0x12C5, TextLineBreakClass::Alphabetic),
    (0x12C8, 0x12D6, TextLineBreakClass::Alphabetic),
    (0x12D8, 0x1310, TextLineBreakClass::Alphabetic),
    (0x1312, 0x1315, TextLineBreakClass::Alphabetic),
    (0x1318, 0x135A, TextLineBreakClass::Alphabetic),
    (0x135D, 0x135F, TextLineBreakClass::CombiningMark),
    (0x1360, 0x1360, TextLineBreakClass::Alphabetic),
    (0x1361, 0x1361, TextLineBreakClass::BreakAfter),
    (0x1362, 0x137C, TextLineBreakClass::Alphabetic),
    (0x1380, 0x1399, TextLineBreakClass::Alphabetic),
    (0x13A0, 0x13F5, TextLineBreakClass::Alphabetic),
    (0x13F8, 0x13FD, TextLineBreakClass::Alphabetic),
    (0x1400, 0x1400, TextLineBreakClass::BreakAfter),
    (0x1401, 0x167F, TextLineBreakClass::Alphabetic),
    (0x1680, 0x1680, TextLineBreakClass::BreakAfter),
    (0x1681, 0x169A, TextLineBreakClass::Alphabetic),
    (0x169B, 0x169B, TextLineBreakClass::OpenPunctuation),
    (0x169C, 0x169C, TextLineBreakClass::ClosePunctuation),
    (0x16A0, 0x16EA, TextLineBreakClass::Alphabetic),
    (0x16EB, 0x16ED, TextLineBreakClass::BreakAfter),
    (0x16EE, 0x16F8, TextLineBreakClass::Alphabetic),
    (0x1700, 0x1711, TextLineBreakClass::Alphabetic),
    (0x1712, 0x1715, TextLineBreakClass::CombiningMark),
    (0x171F, 0x1731, TextLineBreakClass::Alphabetic),
    (0x1732, 0x1734, TextLineBreakClass::CombiningMark),
    (0x1735, 0x1736, TextLineBreakClass::BreakAfter),
    (0x1740, 0x1751, TextLineBreakClass::Alphabetic),
    (0x1752, 0x1753, TextLineBreakClass::CombiningMark),
    (0x1760, 0x176C, TextLineBreakClass::Alphabetic),
    (0x176E, 0x1770, TextLineBreakClass::Alphabetic),
    (0x1772, 0x1773, TextLineBreakClass::CombiningMark),
    (0x1780, 0x17D3, TextLineBreakClass::ComplexContext),
    (0x17D4, 0x17D5, TextLineBreakClass::BreakAfter),
    (0x17D6, 0x17D6, TextLineBreakClass::Nonstarter),
    (0x17D7, 0x17D7, TextLineBreakClass::ComplexContext),
    (0x17D8, 0x17D8, TextLineBreakClass::BreakAfter),
    (0x17D9, 0x17D9, TextLineBreakClass::Alphabetic),
    (0x17DA, 0x17DA, TextLineBreakClass::BreakAfter),
    (0x17DB, 0x17DB, TextLineBreakClass::Prefix),
    (0x17DC, 0x17DD, TextLineBreakClass::ComplexContext),
    (0x17E0, 0x17E9, TextLineBreakClass::Numeric),
    (0x17F0, 0x17F9, TextLineBreakClass::Alphabetic),
    (0x1800, 0x1801, TextLineBreakClass::Alphabetic),
    (0x1802, 0x1803, TextLineBreakClass::Exclamation),
    (0x1804, 0x1805, TextLineBreakClass::BreakAfter),
    (0x1806, 0x1806, TextLineBreakClass::BreakBefore),
    (0x1807, 0x1807, TextLineBreakClass::Alphabetic),
    (0x1808, 0x1809, TextLineBreakClass::Exclamation),
    (0x180A, 0x180A, TextLineBreakClass::Alphabetic),
    (0x180B, 0x180D, TextLineBreakClass::CombiningMark),
    (0x180E, 0x180E, TextLineBreakClass::Glue),
    (0x180F, 0x180F, TextLineBreakClass::CombiningMark),
    (0x1810, 0x1819, TextLineBreakClass::Numeric),
    (0x1820, 0x1878, TextLineBreakClass::Alphabetic),
    (0x1880, 0x1884, TextLineBreakClass::Alphabetic),
    (0x1885, 0x1886, TextLineBreakClass::CombiningMark),
    (0x1887, 0x18A8, TextLineBreakClass::Alphabetic),
    (0x18A9, 0x18A9, TextLineBreakClass::CombiningMark),
    (0x18AA, 0x18AA, TextLineBreakClass::Alphabetic),
    (0x18B0, 0x18F5, TextLineBreakClass::Alphabetic),
    (0x1900, 0x191E, TextLineBreakClass::Alphabetic),
    (0x1920, 0x192B, TextLineBreakClass::CombiningMark),
    (0x1930, 0x193B, TextLineBreakClass::CombiningMark),
    (0x1940, 0x1940, TextLineBreakClass::Alphabetic),
    (0x1944, 0x1945, TextLineBreakClass::Exclamation),
    (0x1946, 0x194F, TextLineBreakClass::Numeric),
    (0x1950, 0x196D, TextLineBreakClass::ComplexContext),
    (0x1970, 0x1974, TextLineBreakClass::ComplexContext),
    (0x1980, 0x19AB, TextLineBreakClass::ComplexContext),
    (0x19B0, 0x19C9, TextLineBreakClass::ComplexContext),
    (0x19D0, 0x19DA, TextLineBreakClass::Numeric),
    (0x19DE, 0x19DF, TextLineBreakClass::ComplexContext),
    (0x19E0, 0x1A16, TextLineBreakClass::Alphabetic),
    (0x1A17, 0x1A1B, TextLineBreakClass::CombiningMark),
    (0x1A1E, 0x1A1F, TextLineBreakClass::Alphabetic),
    (0x1A20, 0x1A5E, TextLineBreakClass::ComplexContext),
    (0x1A60, 0x1A7C, TextLineBreakClass::ComplexContext),
    (0x1A7F, 0x1A7F, TextLineBreakClass::CombiningMark),
    (0x1A80, 0x1A89, TextLineBreakClass::Numeric),
    (0x1A90, 0x1A99, TextLineBreakClass::Numeric),
    (0x1AA0, 0x1AAD, TextLineBreakClass::ComplexContext),
    (0x1AB0, 0x1ACE, TextLineBreakClass::CombiningMark),
    (0x1B00, 0x1B04, TextLineBreakClass::CombiningMark),
    (0x1B05, 0x1B33, TextLineBreakClass::Aksara),
    (0x1B34, 0x1B43, TextLineBreakClass::CombiningMark),
    (0x1B44, 0x1B44, TextLineBreakClass::Virama),
    (0x1B45, 0x1B4C, TextLineBreakClass::Aksara),
    (0x1B4E, 0x1B4F, TextLineBreakClass::BreakAfter),
    (0x1B50, 0x1B59, TextLineBreakClass::AksaraStart),
    (0x1B5A, 0x1B5B, TextLineBreakClass::BreakAfter),
    (0x1B5C, 0x1B5C, TextLineBreakClass::Ideographic),
    (0x1B5D, 0x1B60, TextLineBreakClass::BreakAfter),
    (0x1B61, 0x1B6A, TextLineBreakClass::Ideographic),
    (0x1B6B, 0x1B73, TextLineBreakClass::CombiningMark),
    (0x1B74, 0x1B7C, TextLineBreakClass::Ideographic),
    (0x1B7D, 0x1B7F, TextLineBreakClass::BreakAfter),
    (0x1B80, 0x1B82, TextLineBreakClass::CombiningMark),
    (0x1B83, 0x1BA0, TextLineBreakClass::Alphabetic),
    (0x1BA1, 0x1BAD, TextLineBreakClass::CombiningMark),
    (0x1BAE, 0x1BAF, TextLineBreakClass::Alphabetic),
    (0x1BB0, 0x1BB9, TextLineBreakClass::Numeric),
    (0x1BBA, 0x1BBF, TextLineBreakClass::Alphabetic),
    (0x1BC0, 0x1BE5, TextLineBreakClass::AksaraStart),
    (0x1BE6, 0x1BF1, TextLineBreakClass::CombiningMark),
    (0x1BF2, 0x1BF3, TextLineBreakClass::ViramaFinal),
    (0x1BFC, 0x1C23, TextLineBreakClass::Alphabetic),
    (0x1C24, 0x1C37, TextLineBreakClass::CombiningMark),
    (0x1C3B, 0x1C3F, TextLineBreakClass::BreakAfter),
    (0x1C40, 0x1C49, TextLineBreakClass::Numeric),
    (0x1C4D, 0x1C4F, TextLineBreakClass::Alphabetic),
    (0x1C50, 0x1C59, TextLineBreakClass::Numeric),
    (0x1C5A, 0x1C7D, TextLineBreakClass::Alphabetic),
    (0x1C7E, 0x1C7F, TextLineBreakClass::BreakAfter),
    (0x1C80, 0x1C8A, TextLineBreakClass::Alphabetic),
    (0x1C90, 0x1CBA, TextLineBreakClass::Alphabetic),
    (0x1CBD, 0x1CC7, TextLineBreakClass::Alphabetic),
    (0x1CD0, 0x1CD2, TextLineBreakClass::CombiningMark),
    (0x1CD3, 0x1CD3, TextLineBreakClass::Alphabetic),
    (0x1CD4, 0x1CE8, TextLineBreakClass::CombiningMark),
    (0x1CE9, 0x1CEC, TextLineBreakClass::Alphabetic),
    (0x1CED, 0x1CED, TextLineBreakClass::CombiningMark),
    (0x1CEE, 0x1CF3, TextLineBreakClass::Alphabetic),
    (0x1CF4, 0x1CF4, TextLineBreakClass::CombiningMark),
    (0x1CF5, 0x1CF6, TextLineBreakClass::Alphabetic),
    (0x1CF7, 0x1CF9, TextLineBreakClass::CombiningMark),
    (0x1CFA, 0x1CFA, TextLineBreakClass::Alphabetic),
    (0x1D00, 0x1DBF, TextLineBreakClass::Alphabetic),
    (0x1DC0, 0x1DCC, TextLineBreakClass::CombiningMark),
    (0x1DCD, 0x1DCD, TextLineBreakClass::Glue),
    (0x1DCE, 0x1DFB, TextLineBreakClass::CombiningMark),
    (0x1DFC, 0x1DFC, TextLineBreakClass::Glue),
    (0x1DFD, 0x1DFF, TextLineBreakClass::CombiningMark),
    (0x1E00, 0x1F15, TextLineBreakClass::Alphabetic),
    (0x1F18, 0x1F1D, TextLineBreakClass::Alphabetic),
    (0x1F20, 0x1F45, TextLineBreakClass::Alphabetic),
    (0x1F48, 0x1F4D, TextLineBreakClass::Alphabetic),
    (0x1F50, 0x1F57, TextLineBreakClass::Alphabetic),
    (0x1F59, 0x1F59, TextLineBreakClass::Alphabetic),
    (0x1F5B, 0x1F5B, TextLineBreakClass::Alphabetic),
    (0x1F5D, 0x1F5D, TextLineBreakClass::Alphabetic),
    (0x1F5F, 0x1F7D, TextLineBreakClass::Alphabetic),
    (0x1F80, 0x1FB4, TextLineBreakClass::Alphabetic),
    (0x1FB6, 0x1FC4, TextLineBreakClass::Alphabetic),
    (0x1FC6, 0x1FD3, TextLineBreakClass::Alphabetic),
    (0x1FD6, 0x1FDB, TextLineBreakClass::Alphabetic),
    (0x1FDD, 0x1FEF, TextLineBreakClass::Alphabetic),
    (0x1FF2, 0x1FF4, TextLineBreakClass::Alphabetic),
    (0x1FF6, 0x1FFC, TextLineBreakClass::Alphabetic),
    (0x1FFD, 0x1FFD, TextLineBreakClass::BreakBefore),
    (0x1FFE, 0x1FFE, TextLineBreakClass::Alphabetic),
    (0x2000, 0x2006, TextLineBreakClass::BreakAfter),
    (0x2007, 0x2007, TextLineBreakClass::Glue),
    (0x2008, 0x200A, TextLineBreakClass::BreakAfter),
    (0x200B, 0x200B, TextLineBreakClass::ZeroWidthSpace),
    (0x200C, 0x200C, TextLineBreakClass::CombiningMark),
    (0x200D, 0x200D, TextLineBreakClass::ZeroWidthJoiner),
    (0x200E, 0x200F, TextLineBreakClass::CombiningMark),
    (0x2010, 0x2010, TextLineBreakClass::BreakAfter),
    (0x2011, 0x2011, TextLineBreakClass::Glue),
    (0x2012, 0x2013, TextLineBreakClass::BreakAfter),
    (0x2014, 0x2014, TextLineBreakClass::BreakBoth),
    (0x2015, 0x2016, TextLineBreakClass::Ambiguous),
    (0x2017, 0x2017, TextLineBreakClass::Alphabetic),
    (0x2018, 0x2019, TextLineBreakClass::Quotation),
    (0x201A, 0x201A, TextLineBreakClass::OpenPunctuation),
    (0x201B, 0x201D, TextLineBreakClass::Quotation),
    (0x201E, 0x201E, TextLineBreakClass::OpenPunctuation),
    (0x201F, 0x201F, TextLineBreakClass::Quotation),
    (0x2020, 0x2021, TextLineBreakClass::Ambiguous),
    (0x2022, 0x2023, TextLineBreakClass::Alphabetic),
    (0x2024, 0x2026, TextLineBreakClass::Inseparable),
    (0x2027, 0x2027, TextLineBreakClass::BreakAfter),
    (0x2028, 0x2029, TextLineBreakClass::Mandatory),
    (0x202A, 0x202E, TextLineBreakClass::CombiningMark),
    (0x202F, 0x202F, TextLineBreakClass::Glue),
    (0x2030, 0x2037, TextLineBreakClass::Postfix),
    (0x2038, 0x2038, TextLineBreakClass::Alphabetic),
    (0x2039, 0x203A, TextLineBreakClass::Quotation),
    (0x203B, 0x203B, TextLineBreakClass::Ambiguous),
    (0x203C, 0x203D, TextLineBreakClass::Nonstarter),
    (0x203E, 0x2043, TextLineBreakClass::Alphabetic),
    (0x2044, 0x2044, TextLineBreakClass::InfixSeparator),
    (0x2045, 0x2045, TextLineBreakClass::OpenPunctuation),
    (0x2046, 0x2046, TextLineBreakClass::ClosePunctuation),
    (0x2047, 0x2049, TextLineBreakClass::Nonstarter),
    (0x204A, 0x2055, TextLineBreakClass::Alphabetic),
    (0x2056, 0x2056, TextLineBreakClass::BreakAfter),
    (0x2057, 0x2057, TextLineBreakClass::Postfix),
    (0x2058, 0x205B, TextLineBreakClass::BreakAfter),
    (0x205C, 0x205C, TextLineBreakClass::Alphabetic),
    (0x205D, 0x205F, TextLineBreakClass::BreakAfter),
    (0x2060, 0x2060, TextLineBreakClass::WordJoiner),
    (0x2061, 0x2064, TextLineBreakClass::Alphabetic),
    (0x2066, 0x206F, TextLineBreakClass::CombiningMark),
    (0x2070, 0x2071, TextLineBreakClass::Alphabetic),
    (0x2074, 0x2074, TextLineBreakClass::Ambiguous),
    (0x2075, 0x207C, TextLineBreakClass::Alphabetic),
    (0x207D, 0x207D, TextLineBreakClass::OpenPunctuation),
    (0x207E, 0x207E, TextLineBreakClass::ClosePunctuation),
    (0x207F, 0x207F, TextLineBreakClass::Ambiguous),
    (0x2080, 0x2080, TextLineBreakClass::Alphabetic),
    (0x2081, 0x2084, TextLineBreakClass::Ambiguous),
    (0x2085, 0x208C, TextLineBreakClass::Alphabetic),
    (0x208D, 0x208D, TextLineBreakClass::OpenPunctuation),
    (0x208E, 0x208E, TextLineBreakClass::ClosePunctuation),
    (0x2090, 0x209C, TextLineBreakClass::Alphabetic),
    (0x20A0, 0x20A6, TextLineBreakClass::Prefix),
    (0x20A7, 0x20A7, TextLineBreakClass::Postfix),
    (0x20A8, 0x20B5, TextLineBreakClass::Prefix),
    (0x20B6, 0x20B6, TextLineBreakClass::Postfix),
    (0x20B7, 0x20BA, TextLineBreakClass::Prefix),
    (0x20BB, 0x20BB, TextLineBreakClass::Postfix),
    (0x20BC, 0x20BD, TextLineBreakClass::Prefix),
    (0x20BE, 0x20BE, TextLineBreakClass::Postfix),
    (0x20BF, 0x20BF, TextLineBreakClass::Prefix),
    (0x20C0, 0x20C0, TextLineBreakClass::Postfix),
    (0x20C1, 0x20CF, TextLineBreakClass::Prefix),
    (0x20D0, 0x20F0, TextLineBreakClass::CombiningMark),
    (0x2100, 0x2102, TextLineBreakClass::Alphabetic),
    (0x2103, 0x2103, TextLineBreakClass::Postfix),
    (0x2104, 0x2104, TextLineBreakClass::Alphabetic),
    (0x2105, 0x2105, TextLineBreakClass::Ambiguous),
    (0x2106, 0x2108, TextLineBreakClass::Alphabetic),
    (0x2109, 0x2109, TextLineBreakClass::Postfix),
    (0x210A, 0x2112, TextLineBreakClass::Alphabetic),
    (0x2113, 0x2113, TextLineBreakClass::Ambiguous),
    (0x2114, 0x2115, TextLineBreakClass::Alphabetic),
    (0x2116, 0x2116, TextLineBreakClass::Prefix),
    (0x2117, 0x2120, TextLineBreakClass::Alphabetic),
    (0x2121, 0x2122, TextLineBreakClass::Ambiguous),
    (0x2123, 0x212A, TextLineBreakClass::Alphabetic),
    (0x212B, 0x212B, TextLineBreakClass::Ambiguous),
    (0x212C, 0x214F, TextLineBreakClass::Alphabetic),
    (0x2150, 0x215E, TextLineBreakClass::Ambiguous),
    (0x215F, 0x215F, TextLineBreakClass::Alphabetic),
    (0x2160, 0x216B, TextLineBreakClass::Ambiguous),
    (0x216C, 0x216F, TextLineBreakClass::Alphabetic),
    (0x2170, 0x2179, TextLineBreakClass::Ambiguous),
    (0x217A, 0x2188, TextLineBreakClass::Alphabetic),
    (0x2189, 0x2189, TextLineBreakClass::Ambiguous),
    (0x218A, 0x218B, TextLineBreakClass::Alphabetic),
    (0x2190, 0x2199, TextLineBreakClass::Ambiguous),
    (0x219A, 0x21D1, TextLineBreakClass::Alphabetic),
    (0x21D2, 0x21D2, TextLineBreakClass::Ambiguous),
    (0x21D3, 0x21D3, TextLineBreakClass::Alphabetic),
    (0x21D4, 0x21D4, TextLineBreakClass::Ambiguous),
    (0x21D5, 0x21FF, TextLineBreakClass::Alphabetic),
    (0x2200, 0x2200, TextLineBreakClass::Ambiguous),
    (0x2201, 0x2201, TextLineBreakClass::Alphabetic),
    (0x2202, 0x2203, TextLineBreakClass::Ambiguous),
    (0x2204, 0x2206, TextLineBreakClass::Alphabetic),
    (0x2207, 0x2208, TextLineBreakClass::Ambiguous),
    (0x2209, 0x220A, TextLineBreakClass::Alphabetic),
    (0x220B, 0x220B, TextLineBreakClass::Ambiguous),
    (0x220C, 0x220E, TextLineBreakClass::Alphabetic),
    (0x220F, 0x220F, TextLineBreakClass::Ambiguous),
    (0x2210, 0x2210, TextLineBreakClass::Alphabetic),
    (0x2211, 0x2211, TextLineBreakClass::Ambiguous),
    (0x2212, 0x2213, TextLineBreakClass::Prefix),
    (0x2214, 0x2214, TextLineBreakClass::Alphabetic),
    (0x2215, 0x2215, TextLineBreakClass::Ambiguous),
    (0x2216, 0x2219, TextLineBreakClass::Alphabetic),
    (0x221A, 0x221A, TextLineBreakClass::Ambiguous),
    (0x221B, 0x221C, TextLineBreakClass::Alphabetic),
    (0x221D, 0x2220, TextLineBreakClass::Ambiguous),
    (0x2221, 0x2222, TextLineBreakClass::Alphabetic),
    (0x2223, 0x2223, TextLineBreakClass::Ambiguous),
    (0x2224, 0x2224, TextLineBreakClass::Alphabetic),
    (0x2225, 0x2225, TextLineBreakClass::Ambiguous),
    (0x2226, 0x2226, TextLineBreakClass::Alphabetic),
    (0x2227, 0x222C, TextLineBreakClass::Ambiguous),
    (0x222D, 0x222D, TextLineBreakClass::Alphabetic),
    (0x222E, 0x222E, TextLineBreakClass::Ambiguous),
    (0x222F, 0x2233, TextLineBreakClass::Alphabetic),
    (0x2234, 0x2237, TextLineBreakClass::Ambiguous),
    (0x2238, 0x223B, TextLineBreakClass::Alphabetic),
    (0x223C, 0x223D, TextLineBreakClass::Ambiguous),
    (0x223E, 0x2247, TextLineBreakClass::Alphabetic),
    (0x2248, 0x2248, TextLineBreakClass::Ambiguous),
    (0x2249, 0x224B, TextLineBreakClass::Alphabetic),
    (0x224C, 0x224C, TextLineBreakClass::Ambiguous),
    (0x224D, 0x2251, TextLineBreakClass::Alphabetic),
    (0x2252, 0x2252, TextLineBreakClass::Ambiguous),
    (0x2253, 0x225F, TextLineBreakClass::Alphabetic),
    (0x2260, 0x2261, TextLineBreakClass::Ambiguous),
    (0x2262, 0x2263, TextLineBreakClass::Alphabetic),
    (0x2264, 0x2267, TextLineBreakClass::Ambiguous),
    (0x2268, 0x2269, TextLineBreakClass::Alphabetic),
    (0x226A, 0x226B, TextLineBreakClass::Ambiguous),
    (0x226C, 0x226D, TextLineBreakClass::Alphabetic),
    (0x226E, 0x226F, TextLineBreakClass::Ambiguous),
    (0x2270, 0x2281, TextLineBreakClass::Alphabetic),
    (0x2282, 0x2283, TextLineBreakClass::Ambiguous),
    (0x2284, 0x2285, TextLineBreakClass::Alphabetic),
    (0x2286, 0x2287, TextLineBreakClass::Ambiguous),
    (0x2288, 0x2294, TextLineBreakClass::Alphabetic),
    (0x2295, 0x2295, TextLineBreakClass::Ambiguous),
    (0x2296, 0x2298, TextLineBreakClass::Alphabetic),
    (0x2299, 0x2299, TextLineBreakClass::Ambiguous),
    (0x229A, 0x22A4, TextLineBreakClass::Alphabetic),
    (0x22A5, 0x22A5, TextLineBreakClass::Ambiguous),
    (0x22A6, 0x22BE, TextLineBreakClass::Alphabetic),
    (0x22BF, 0x22BF, TextLineBreakClass::Ambiguous),
    (0x22C0, 0x22EE, TextLineBreakClass::Alphabetic),
    (0x22EF, 0x22EF, TextLineBreakClass::Inseparable),
    (0x22F0, 0x2307, TextLineBreakClass::Alphabetic),
    (0x2308, 0x2308, TextLineBreakClass::OpenPunctuation),
    (0x2309, 0x2309, TextLineBreakClass::ClosePunctuation),
    (0x230A, 0x230A, TextLineBreakClass::OpenPunctuation),
    (0x230B, 0x230B, TextLineBreakClass::ClosePunctuation),
    (0x230C, 0x2311, TextLineBreakClass::Alphabetic),
    (0x2312, 0x2312, TextLineBreakClass::Ambiguous),
    (0x2313, 0x2319, TextLineBreakClass::Alphabetic),
    (0x231A, 0x231B, TextLineBreakClass::Ideographic),
    (0x231C, 0x2328, TextLineBreakClass::Alphabetic),
    (0x2329, 0x2329, TextLineBreakClass::OpenPunctuation),
    (0x232A, 0x232A, TextLineBreakClass::ClosePunctuation),
    (0x232B, 0x23EF, TextLineBreakClass::Alphabetic),
    (0x23F0, 0x23F3, TextLineBreakClass::Ideographic),
    (0x23F4, 0x2429, TextLineBreakClass::Alphabetic),
    (0x2440, 0x244A, TextLineBreakClass::Alphabetic),
    (0x2460, 0x24FE, TextLineBreakClass::Ambiguous),
    (0x24FF, 0x24FF, TextLineBreakClass::Alphabetic),
    (0x2500, 0x254B, TextLineBreakClass::Ambiguous),
    (0x254C, 0x254F, TextLineBreakClass::Alphabetic),
    (0x2550, 0x2574, TextLineBreakClass::Ambiguous),
    (0x2575, 0x257F, TextLineBreakClass::Alphabetic),
    (0x2580, 0x258F, TextLineBreakClass::Ambiguous),
    (0x2590, 0x2591, TextLineBreakClass::Alphabetic),
    (0x2592, 0x2595, TextLineBreakClass::Ambiguous),
    (0x2596, 0x259F, TextLineBreakClass::Alphabetic),
    (0x25A0, 0x25A1, TextLineBreakClass::Ambiguous),
    (0x25A2, 0x25A2, TextLineBreakClass::Alphabetic),
    (0x25A3, 0x25A9, TextLineBreakClass::Ambiguous),
    (0x25AA, 0x25B1, TextLineBreakClass::Alphabetic),
    (0x25B2, 0x25B3, TextLineBreakClass::Ambiguous),
    (0x25B4, 0x25B5, TextLineBreakClass::Alphabetic),
    (0x25B6, 0x25B7, TextLineBreakClass::Ambiguous),
    (0x25B8, 0x25BB, TextLineBreakClass::Alphabetic),
    (0x25BC, 0x25BD, TextLineBreakClass::Ambiguous),
    (0x25BE, 0x25BF, TextLineBreakClass::Alphabetic),
    (0x25C0, 0x25C1, TextLineBreakClass::Ambiguous),
    (0x25C2, 0x25C5, TextLineBreakClass::Alphabetic),
    (0x25C6, 0x25C8, TextLineBreakClass::Ambiguous),
    (0x25C9, 0x25CA, TextLineBreakClass::Alphabetic),
    (0x25CB, 0x25CB, TextLineBreakClass::Ambiguous),
    (0x25CC, 0x25CD, TextLineBreakClass::Alphabetic),
    (0x25CE, 0x25D1, TextLineBreakClass::Ambiguous),
    (0x25D2, 0x25E1, TextLineBreakClass::Alphabetic),
    (0x25E2, 0x25E5, TextLineBreakClass::Ambiguous),
    (0x25E6, 0x25EE, TextLineBreakClass::Alphabetic),
    (0x25EF, 0x25EF, TextLineBreakClass::Ambiguous),
    (0x25F0, 0x25FF, TextLineBreakClass::Alphabetic),
    (0x2600, 0x2603, TextLineBreakClass::Ideographic),
    (0x2604, 0x2604, TextLineBreakClass::Alphabetic),
    (0x2605, 0x2606, TextLineBreakClass::Ambiguous),
    (0x2607, 0x2608, TextLineBreakClass::Alphabetic),
    (0x2609, 0x2609, TextLineBreakClass::Ambiguous),
    (0x260A, 0x260D, TextLineBreakClass::Alphabetic),
    (0x260E, 0x260F, TextLineBreakClass::Ambiguous),
    (0x2610, 0x2613, TextLineBreakClass::Alphabetic),
    (0x2614, 0x2615, TextLineBreakClass::Ideographic),
    (0x2616, 0x2617, TextLineBreakClass::Ambiguous),
    (0x2618, 0x2618, TextLineBreakClass::Ideographic),
    (0x2619, 0x2619, TextLineBreakClass::Alphabetic),
    (0x261A, 0x261C, TextLineBreakClass::Ideographic),
    (0x261D, 0x261D, TextLineBreakClass::EmojiBase),
    (0x261E, 0x261F, TextLineBreakClass::Ideographic),
    (0x2620, 0x2638, TextLineBreakClass::Alphabetic),
    (0x2639, 0x263B, TextLineBreakClass::Ideographic),
    (0x263C, 0x263F, TextLineBreakClass::Alphabetic),
    (0x2640, 0x2640, TextLineBreakClass::Ambiguous),
    (0x2641, 0x2641, TextLineBreakClass::Alphabetic),
    (0x2642, 0x2642, TextLineBreakClass::Ambiguous),
    (0x2643, 0x265F, TextLineBreakClass::Alphabetic),
    (0x2660, 0x2661, TextLineBreakClass::Ambiguous),
    (0x2662, 0x2662, TextLineBreakClass::Alphabetic),
    (0x2663, 0x2665, TextLineBreakClass::Ambiguous),
    (0x2666, 0x2666, TextLineBreakClass::Alphabetic),
    (0x2667, 0x2667, TextLineBreakClass::Ambiguous),
    (0x2668, 0x2668, TextLineBreakClass::Ideographic),
    (0x2669, 0x266A, TextLineBreakClass::Ambiguous),
    (0x266B, 0x266B, TextLineBreakClass::Alphabetic),
    (0x266C, 0x266D, TextLineBreakClass::Ambiguous),
    (0x266E, 0x266E, TextLineBreakClass::Alphabetic),
    (0x266F, 0x266F, TextLineBreakClass::Ambiguous),
    (0x2670, 0x267E, TextLineBreakClass::Alphabetic),
    (0x267F, 0x267F, TextLineBreakClass::Ideographic),
    (0x2680, 0x269D, TextLineBreakClass::Alphabetic),
    (0x269E, 0x269F, TextLineBreakClass::Ambiguous),
    (0x26A0, 0x26BC, TextLineBreakClass::Alphabetic),
    (0x26BD, 0x26C8, TextLineBreakClass::Ideographic),
    (0x26C9, 0x26CC, TextLineBreakClass::Ambiguous),
    (0x26CD, 0x26CD, TextLineBreakClass::Ideographic),
    (0x26CE, 0x26CE, TextLineBreakClass::Alphabetic),
    (0x26CF, 0x26D1, TextLineBreakClass::Ideographic),
    (0x26D2, 0x26D2, TextLineBreakClass::Ambiguous),
    (0x26D3, 0x26D4, TextLineBreakClass::Ideographic),
    (0x26D5, 0x26D7, TextLineBreakClass::Ambiguous),
    (0x26D8, 0x26D9, TextLineBreakClass::Ideographic),
    (0x26DA, 0x26DB, TextLineBreakClass::Ambiguous),
    (0x26DC, 0x26DC, TextLineBreakClass::Ideographic),
    (0x26DD, 0x26DE, TextLineBreakClass::Ambiguous),
    (0x26DF, 0x26E1, TextLineBreakClass::Ideographic),
    (0x26E2, 0x26E2, TextLineBreakClass::Alphabetic),
    (0x26E3, 0x26E3, TextLineBreakClass::Ambiguous),
    (0x26E4, 0x26E7, TextLineBreakClass::Alphabetic),
    (0x26E8, 0x26E9, TextLineBreakClass::Ambiguous),
    (0x26EA, 0x26EA, TextLineBreakClass::Ideographic),
    (0x26EB, 0x26F0, TextLineBreakClass::Ambiguous),
    (0x26F1, 0x26F5, TextLineBreakClass::Ideographic),
    (0x26F6, 0x26F6, TextLineBreakClass::Ambiguous),
    (0x26F7, 0x26F8, TextLineBreakClass::Ideographic),
    (0x26F9, 0x26F9, TextLineBreakClass::EmojiBase),
    (0x26FA, 0x26FA, TextLineBreakClass::Ideographic),
    (0x26FB, 0x26FC, TextLineBreakClass::Ambiguous),
    (0x26FD, 0x2704, TextLineBreakClass::Ideographic),
    (0x2705, 0x2707, TextLineBreakClass::Alphabetic),
    (0x2708, 0x2709, TextLineBreakClass::Ideographic),
    (0x270A, 0x270D, TextLineBreakClass::EmojiBase),
    (0x270E, 0x2756, TextLineBreakClass::Alphabetic),
    (0x2757, 0x2757, TextLineBreakClass::Ambiguous),
    (0x2758, 0x275A, TextLineBreakClass::Alphabetic),
    (0x275B, 0x2760, TextLineBreakClass::Quotation),
    (0x2761, 0x2761, TextLineBreakClass::Alphabetic),
    (0x2762, 0x2763, TextLineBreakClass::Exclamation),
    (0x2764, 0x2764, TextLineBreakClass::Ideographic),
    (0x2765, 0x2767, TextLineBreakClass::Alphabetic),
    (0x2768, 0x2768, TextLineBreakClass::OpenPunctuation),
    (0x2769, 0x2769, TextLineBreakClass::ClosePunctuation),
    (0x276A, 0x276A, TextLineBreakClass::OpenPunctuation),
    (0x276B, 0x276B, TextLineBreakClass::ClosePunctuation),
    (0x276C, 0x276C, TextLineBreakClass::OpenPunctuation),
    (0x276D, 0x276D, TextLineBreakClass::ClosePunctuation),
    (0x276E, 0x276E, TextLineBreakClass::OpenPunctuation),
    (0x276F, 0x276F, TextLineBreakClass::ClosePunctuation),
    (0x2770, 0x2770, TextLineBreakClass::OpenPunctuation),
    (0x2771, 0x2771, TextLineBreakClass::ClosePunctuation),
    (0x2772, 0x2772, TextLineBreakClass::OpenPunctuation),
    (0x2773, 0x2773, TextLineBreakClass::ClosePunctuation),
    (0x2774, 0x2774, TextLineBreakClass::OpenPunctuation),
    (0x2775, 0x2775, TextLineBreakClass::ClosePunctuation),
    (0x2776, 0x2793, TextLineBreakClass::Ambiguous),
    (0x2794, 0x27C4, TextLineBreakClass::Alphabetic),
    (0x27C5, 0x27C5, TextLineBreakClass::OpenPunctuation),
    (0x27C6, 0x27C6, TextLineBreakClass::ClosePunctuation),
    (0x27C7, 0x27E5, TextLineBreakClass::Alphabetic),
    (0x27E6, 0x27E6, TextLineBreakClass::OpenPunctuation),
    (0x27E7, 0x27E7, TextLineBreakClass::ClosePunctuation),
    (0x27E8, 0x27E8, TextLineBreakClass::OpenPunctuation),
    (0x27E9, 0x27E9, TextLineBreakClass::ClosePunctuation),
    (0x27EA, 0x27EA, TextLineBreakClass::OpenPunctuation),
    (0x27EB, 0x27EB, TextLineBreakClass::ClosePunctuation),
    (0x27EC, 0x27EC, TextLineBreakClass::OpenPunctuation),
    (0x27ED, 0x27ED, TextLineBreakClass::ClosePunctuation),
    (0x27EE, 0x27EE, TextLineBreakClass::OpenPunctuation),
    (0x27EF, 0x27EF, TextLineBreakClass::ClosePunctuation),
    (0x27F0, 0x2982, TextLineBreakClass::Alphabetic),
    (0x2983, 0x2983, TextLineBreakClass::OpenPunctuation),
    (0x2984, 0x2984, TextLineBreakClass::ClosePunctuation),
    (0x2985, 0x2985, TextLineBreakClass::OpenPunctuation),
    (0x2986, 0x2986, TextLineBreakClass::ClosePunctuation),
    (0x2987, 0x2987, TextLineBreakClass::OpenPunctuation),
    (0x2988, 0x2988, TextLineBreakClass::ClosePunctuation),
    (0x2989, 0x2989, TextLineBreakClass::OpenPunctuation),
    (0x298A, 0x298A, TextLineBreakClass::ClosePunctuation),
    (0x298B, 0x298B, TextLineBreakClass::OpenPunctuation),
    (0x298C, 0x298C, TextLineBreakClass::ClosePunctuation),
    (0x298D, 0x298D, TextLineBreakClass::OpenPunctuation),
    (0x298E, 0x298E, TextLineBreakClass::ClosePunctuation),
    (0x298F, 0x298F, TextLineBreakClass::OpenPunctuation),
    (0x2990, 0x2990, TextLineBreakClass::ClosePunctuation),
    (0x2991, 0x2991, TextLineBreakClass::OpenPunctuation),
    (0x2992, 0x2992, TextLineBreakClass::ClosePunctuation),
    (0x2993, 0x2993, TextLineBreakClass::OpenPunctuation),
    (0x2994, 0x2994, TextLineBreakClass::ClosePunctuation),
    (0x2995, 0x2995, TextLineBreakClass::OpenPunctuation),
    (0x2996, 0x2996, TextLineBreakClass::ClosePunctuation),
    (0x2997, 0x2997, TextLineBreakClass::OpenPunctuation),
    (0x2998, 0x2998, TextLineBreakClass::ClosePunctuation),
    (0x2999, 0x29D7, TextLineBreakClass::Alphabetic),
    (0x29D8, 0x29D8, TextLineBreakClass::OpenPunctuation),
    (0x29D9, 0x29D9, TextLineBreakClass::ClosePunctuation),
    (0x29DA, 0x29DA, TextLineBreakClass::OpenPunctuation),
    (0x29DB, 0x29DB, TextLineBreakClass::ClosePunctuation),
    (0x29DC, 0x29FB, TextLineBreakClass::Alphabetic),
    (0x29FC, 0x29FC, TextLineBreakClass::OpenPunctuation),
    (0x29FD, 0x29FD, TextLineBreakClass::ClosePunctuation),
    (0x29FE, 0x2B54, TextLineBreakClass::Alphabetic),
    (0x2B55, 0x2B59, TextLineBreakClass::Ambiguous),
    (0x2B5A, 0x2B73, TextLineBreakClass::Alphabetic),
    (0x2B76, 0x2B95, TextLineBreakClass::Alphabetic),
    (0x2B97, 0x2CEE, TextLineBreakClass::Alphabetic),
    (0x2CEF, 0x2CF1, TextLineBreakClass::CombiningMark),
    (0x2CF2, 0x2CF3, TextLineBreakClass::Alphabetic),
    (0x2CF9, 0x2CF9, TextLineBreakClass::Exclamation),
    (0x2CFA, 0x2CFC, TextLineBreakClass::BreakAfter),
    (0x2CFD, 0x2CFD, TextLineBreakClass::Alphabetic),
    (0x2CFE, 0x2CFE, TextLineBreakClass::Exclamation),
    (0x2CFF, 0x2CFF, TextLineBreakClass::BreakAfter),
    (0x2D00, 0x2D25, TextLineBreakClass::Alphabetic),
    (0x2D27, 0x2D27, TextLineBreakClass::Alphabetic),
    (0x2D2D, 0x2D2D, TextLineBreakClass::Alphabetic),
    (0x2D30, 0x2D67, TextLineBreakClass::Alphabetic),
    (0x2D6F, 0x2D6F, TextLineBreakClass::Alphabetic),
    (0x2D70, 0x2D70, TextLineBreakClass::BreakAfter),
    (0x2D7F, 0x2D7F, TextLineBreakClass::CombiningMark),
    (0x2D80, 0x2D96, TextLineBreakClass::Alphabetic),
    (0x2DA0, 0x2DA6, TextLineBreakClass::Alphabetic),
    (0x2DA8, 0x2DAE, TextLineBreakClass::Alphabetic),
    (0x2DB0, 0x2DB6, TextLineBreakClass::Alphabetic),
    (0x2DB8, 0x2DBE, TextLineBreakClass::Alphabetic),
    (0x2DC0, 0x2DC6, TextLineBreakClass::Alphabetic),
    (0x2DC8, 0x2DCE, TextLineBreakClass::Alphabetic),
    (0x2DD0, 0x2DD6, TextLineBreakClass::Alphabetic),
    (0x2DD8, 0x2DDE, TextLineBreakClass::Alphabetic),
    (0x2DE0, 0x2DFF, TextLineBreakClass::CombiningMark),
    (0x2E00, 0x2E0D, TextLineBreakClass::Quotation),
    (0x2E0E, 0x2E15, TextLineBreakClass::BreakAfter),
    (0x2E16, 0x2E16, TextLineBreakClass::Alphabetic),
    (0x2E17, 0x2E17, TextLineBreakClass::BreakAfter),
    (0x2E18, 0x2E18, TextLineBreakClass::OpenPunctuation),
    (0x2E19, 0x2E19, TextLineBreakClass::BreakAfter),
    (0x2E1A, 0x2E1B, TextLineBreakClass::Alphabetic),
    (0x2E1C, 0x2E1D, TextLineBreakClass::Quotation),
    (0x2E1E, 0x2E1F, TextLineBreakClass::Alphabetic),
    (0x2E20, 0x2E21, TextLineBreakClass::Quotation),
    (0x2E22, 0x2E22, TextLineBreakClass::OpenPunctuation),
    (0x2E23, 0x2E23, TextLineBreakClass::ClosePunctuation),
    (0x2E24, 0x2E24, TextLineBreakClass::OpenPunctuation),
    (0x2E25, 0x2E25, TextLineBreakClass::ClosePunctuation),
    (0x2E26, 0x2E26, TextLineBreakClass::OpenPunctuation),
    (0x2E27, 0x2E27, TextLineBreakClass::ClosePunctuation),
    (0x2E28, 0x2E28, TextLineBreakClass::OpenPunctuation),
    (0x2E29, 0x2E29, TextLineBreakClass::ClosePunctuation),
    (0x2E2A, 0x2E2D, TextLineBreakClass::BreakAfter),
    (0x2E2E, 0x2E2E, TextLineBreakClass::Exclamation),
    (0x2E2F, 0x2E2F, TextLineBreakClass::Alphabetic),
    (0x2E30, 0x2E31, TextLineBreakClass::BreakAfter),
    (0x2E32, 0x2E32, TextLineBreakClass::Alphabetic),
    (0x2E33, 0x2E34, TextLineBreakClass::BreakAfter),
    (0x2E35, 0x2E39, TextLineBreakClass::Alphabetic),
    (0x2E3A, 0x2E3B, TextLineBreakClass::BreakBoth),
    (0x2E3C, 0x2E3E, TextLineBreakClass::BreakAfter),
    (0x2E3F, 0x2E3F, TextLineBreakClass::Alphabetic),
    (0x2E40, 0x2E41, TextLineBreakClass::BreakAfter),
    (0x2E42, 0x2E42, TextLineBreakClass::OpenPunctuation),
    (0x2E43, 0x2E4A, TextLineBreakClass::BreakAfter),
    (0x2E4B, 0x2E4B, TextLineBreakClass::Alphabetic),
    (0x2E4C, 0x2E4C, TextLineBreakClass::BreakAfter),
    (0x2E4D, 0x2E4D, TextLineBreakClass::Alphabetic),
    (0x2E4E, 0x2E4F, TextLineBreakClass::BreakAfter),
    (0x2E50, 0x2E52, TextLineBreakClass::Alphabetic),
    (0x2E53, 0x2E54, TextLineBreakClass::Exclamation),
    (0x2E55, 0x2E55, TextLineBreakClass::OpenPunctuation),
    (0x2E56, 0x2E56, TextLineBreakClass::CloseParenthesis),
    (0x2E57, 0x2E57, TextLineBreakClass::OpenPunctuation),
    (0x2E58, 0x2E58, TextLineBreakClass::CloseParenthesis),
    (0x2E59, 0x2E59, TextLineBreakClass::OpenPunctuation),
    (0x2E5A, 0x2E5A, TextLineBreakClass::CloseParenthesis),
    (0x2E5B, 0x2E5B, TextLineBreakClass::OpenPunctuation),
    (0x2E5C, 0x2E5C, TextLineBreakClass::CloseParenthesis),
    (0x2E5D, 0x2E5D, TextLineBreakClass::BreakAfter),
    (0x2E80, 0x2E99, TextLineBreakClass::Ideographic),
    (0x2E9B, 0x2EF3, TextLineBreakClass::Ideographic),
    (0x2F00, 0x2FD5, TextLineBreakClass::Ideographic),
    (0x2FF0, 0x2FFF, TextLineBreakClass::Ideographic),
    (0x3000, 0x3000, TextLineBreakClass::BreakAfter),
    (0x3001, 0x3002, TextLineBreakClass::ClosePunctuation),
    (0x3003, 0x3004, TextLineBreakClass::Ideographic),
    (0x3005, 0x3005, TextLineBreakClass::Nonstarter),
    (0x3006, 0x3007, TextLineBreakClass::Ideographic),
    (0x3008, 0x3008, TextLineBreakClass::OpenPunctuation),
    (0x3009, 0x3009, TextLineBreakClass::ClosePunctuation),
    (0x300A, 0x300A, TextLineBreakClass::OpenPunctuation),
    (0x300B, 0x300B, TextLineBreakClass::ClosePunctuation),
    (0x300C, 0x300C, TextLineBreakClass::OpenPunctuation),
    (0x300D, 0x300D, TextLineBreakClass::ClosePunctuation),
    (0x300E, 0x300E, TextLineBreakClass::OpenPunctuation),
    (0x300F, 0x300F, TextLineBreakClass::ClosePunctuation),
    (0x3010, 0x3010, TextLineBreakClass::OpenPunctuation),
    (0x3011, 0x3011, TextLineBreakClass::ClosePunctuation),
    (0x3012, 0x3013, TextLineBreakClass::Ideographic),
    (0x3014, 0x3014, TextLineBreakClass::OpenPunctuation),
    (0x3015, 0x3015, TextLineBreakClass::ClosePunctuation),
    (0x3016, 0x3016, TextLineBreakClass::OpenPunctuation),
    (0x3017, 0x3017, TextLineBreakClass::ClosePunctuation),
    (0x3018, 0x3018, TextLineBreakClass::OpenPunctuation),
    (0x3019, 0x3019, TextLineBreakClass::ClosePunctuation),
    (0x301A, 0x301A, TextLineBreakClass::OpenPunctuation),
    (0x301B, 0x301B, TextLineBreakClass::ClosePunctuation),
    (0x301C, 0x301C, TextLineBreakClass::Nonstarter),
    (0x301D, 0x301D, TextLineBreakClass::OpenPunctuation),
    (0x301E, 0x301F, TextLineBreakClass::ClosePunctuation),
    (0x3020, 0x3029, TextLineBreakClass::Ideographic),
    (0x302A, 0x302F, TextLineBreakClass::CombiningMark),
    (0x3030, 0x3034, TextLineBreakClass::Ideographic),
    (0x3035, 0x3035, TextLineBreakClass::CombiningMark),
    (0x3036, 0x303A, TextLineBreakClass::Ideographic),
    (0x303B, 0x303C, TextLineBreakClass::Nonstarter),
    (0x303D, 0x303F, TextLineBreakClass::Ideographic),
    (
        0x3041,
        0x3041,
        TextLineBreakClass::ConditionalJapaneseStarter,
    ),
    (0x3042, 0x3042, TextLineBreakClass::Ideographic),
    (
        0x3043,
        0x3043,
        TextLineBreakClass::ConditionalJapaneseStarter,
    ),
    (0x3044, 0x3044, TextLineBreakClass::Ideographic),
    (
        0x3045,
        0x3045,
        TextLineBreakClass::ConditionalJapaneseStarter,
    ),
    (0x3046, 0x3046, TextLineBreakClass::Ideographic),
    (
        0x3047,
        0x3047,
        TextLineBreakClass::ConditionalJapaneseStarter,
    ),
    (0x3048, 0x3048, TextLineBreakClass::Ideographic),
    (
        0x3049,
        0x3049,
        TextLineBreakClass::ConditionalJapaneseStarter,
    ),
    (0x304A, 0x3062, TextLineBreakClass::Ideographic),
    (
        0x3063,
        0x3063,
        TextLineBreakClass::ConditionalJapaneseStarter,
    ),
    (0x3064, 0x3082, TextLineBreakClass::Ideographic),
    (
        0x3083,
        0x3083,
        TextLineBreakClass::ConditionalJapaneseStarter,
    ),
    (0x3084, 0x3084, TextLineBreakClass::Ideographic),
    (
        0x3085,
        0x3085,
        TextLineBreakClass::ConditionalJapaneseStarter,
    ),
    (0x3086, 0x3086, TextLineBreakClass::Ideographic),
    (
        0x3087,
        0x3087,
        TextLineBreakClass::ConditionalJapaneseStarter,
    ),
    (0x3088, 0x308D, TextLineBreakClass::Ideographic),
    (
        0x308E,
        0x308E,
        TextLineBreakClass::ConditionalJapaneseStarter,
    ),
    (0x308F, 0x3094, TextLineBreakClass::Ideographic),
    (
        0x3095,
        0x3096,
        TextLineBreakClass::ConditionalJapaneseStarter,
    ),
    (0x3099, 0x309A, TextLineBreakClass::CombiningMark),
    (0x309B, 0x309E, TextLineBreakClass::Nonstarter),
    (0x309F, 0x309F, TextLineBreakClass::Ideographic),
    (0x30A0, 0x30A0, TextLineBreakClass::Nonstarter),
    (
        0x30A1,
        0x30A1,
        TextLineBreakClass::ConditionalJapaneseStarter,
    ),
    (0x30A2, 0x30A2, TextLineBreakClass::Ideographic),
    (
        0x30A3,
        0x30A3,
        TextLineBreakClass::ConditionalJapaneseStarter,
    ),
    (0x30A4, 0x30A4, TextLineBreakClass::Ideographic),
    (
        0x30A5,
        0x30A5,
        TextLineBreakClass::ConditionalJapaneseStarter,
    ),
    (0x30A6, 0x30A6, TextLineBreakClass::Ideographic),
    (
        0x30A7,
        0x30A7,
        TextLineBreakClass::ConditionalJapaneseStarter,
    ),
    (0x30A8, 0x30A8, TextLineBreakClass::Ideographic),
    (
        0x30A9,
        0x30A9,
        TextLineBreakClass::ConditionalJapaneseStarter,
    ),
    (0x30AA, 0x30C2, TextLineBreakClass::Ideographic),
    (
        0x30C3,
        0x30C3,
        TextLineBreakClass::ConditionalJapaneseStarter,
    ),
    (0x30C4, 0x30E2, TextLineBreakClass::Ideographic),
    (
        0x30E3,
        0x30E3,
        TextLineBreakClass::ConditionalJapaneseStarter,
    ),
    (0x30E4, 0x30E4, TextLineBreakClass::Ideographic),
    (
        0x30E5,
        0x30E5,
        TextLineBreakClass::ConditionalJapaneseStarter,
    ),
    (0x30E6, 0x30E6, TextLineBreakClass::Ideographic),
    (
        0x30E7,
        0x30E7,
        TextLineBreakClass::ConditionalJapaneseStarter,
    ),
    (0x30E8, 0x30ED, TextLineBreakClass::Ideographic),
    (
        0x30EE,
        0x30EE,
        TextLineBreakClass::ConditionalJapaneseStarter,
    ),
    (0x30EF, 0x30F4, TextLineBreakClass::Ideographic),
    (
        0x30F5,
        0x30F6,
        TextLineBreakClass::ConditionalJapaneseStarter,
    ),
    (0x30F7, 0x30FA, TextLineBreakClass::Ideographic),
    (0x30FB, 0x30FB, TextLineBreakClass::Nonstarter),
    (
        0x30FC,
        0x30FC,
        TextLineBreakClass::ConditionalJapaneseStarter,
    ),
    (0x30FD, 0x30FE, TextLineBreakClass::Nonstarter),
    (0x30FF, 0x30FF, TextLineBreakClass::Ideographic),
    (0x3105, 0x312F, TextLineBreakClass::Ideographic),
    (0x3131, 0x318E, TextLineBreakClass::Ideographic),
    (0x3190, 0x31E5, TextLineBreakClass::Ideographic),
    (0x31EF, 0x31EF, TextLineBreakClass::Ideographic),
    (
        0x31F0,
        0x31FF,
        TextLineBreakClass::ConditionalJapaneseStarter,
    ),
    (0x3200, 0x321E, TextLineBreakClass::Ideographic),
    (0x3220, 0x3247, TextLineBreakClass::Ideographic),
    (0x3248, 0x324F, TextLineBreakClass::Ambiguous),
    (0x3250, 0x4DBF, TextLineBreakClass::Ideographic),
    (0x4DC0, 0x4DFF, TextLineBreakClass::Alphabetic),
    (0x4E00, 0xA014, TextLineBreakClass::Ideographic),
    (0xA015, 0xA015, TextLineBreakClass::Nonstarter),
    (0xA016, 0xA48C, TextLineBreakClass::Ideographic),
    (0xA490, 0xA4C6, TextLineBreakClass::Ideographic),
    (0xA4D0, 0xA4FD, TextLineBreakClass::Alphabetic),
    (0xA4FE, 0xA4FF, TextLineBreakClass::BreakAfter),
    (0xA500, 0xA60C, TextLineBreakClass::Alphabetic),
    (0xA60D, 0xA60D, TextLineBreakClass::BreakAfter),
    (0xA60E, 0xA60E, TextLineBreakClass::Exclamation),
    (0xA60F, 0xA60F, TextLineBreakClass::BreakAfter),
    (0xA610, 0xA61F, TextLineBreakClass::Alphabetic),
    (0xA620, 0xA629, TextLineBreakClass::Numeric),
    (0xA62A, 0xA62B, TextLineBreakClass::Alphabetic),
    (0xA640, 0xA66E, TextLineBreakClass::Alphabetic),
    (0xA66F, 0xA672, TextLineBreakClass::CombiningMark),
    (0xA673, 0xA673, TextLineBreakClass::Alphabetic),
    (0xA674, 0xA67D, TextLineBreakClass::CombiningMark),
    (0xA67E, 0xA69D, TextLineBreakClass::Alphabetic),
    (0xA69E, 0xA69F, TextLineBreakClass::CombiningMark),
    (0xA6A0, 0xA6EF, TextLineBreakClass::Alphabetic),
    (0xA6F0, 0xA6F1, TextLineBreakClass::CombiningMark),
    (0xA6F2, 0xA6F2, TextLineBreakClass::Alphabetic),
    (0xA6F3, 0xA6F7, TextLineBreakClass::BreakAfter),
    (0xA700, 0xA7CD, TextLineBreakClass::Alphabetic),
    (0xA7D0, 0xA7D1, TextLineBreakClass::Alphabetic),
    (0xA7D3, 0xA7D3, TextLineBreakClass::Alphabetic),
    (0xA7D5, 0xA7DC, TextLineBreakClass::Alphabetic),
    (0xA7F2, 0xA801, TextLineBreakClass::Alphabetic),
    (0xA802, 0xA802, TextLineBreakClass::CombiningMark),
    (0xA803, 0xA805, TextLineBreakClass::Alphabetic),
    (0xA806, 0xA806, TextLineBreakClass::CombiningMark),
    (0xA807, 0xA80A, TextLineBreakClass::Alphabetic),
    (0xA80B, 0xA80B, TextLineBreakClass::CombiningMark),
    (0xA80C, 0xA822, TextLineBreakClass::Alphabetic),
    (0xA823, 0xA827, TextLineBreakClass::CombiningMark),
    (0xA828, 0xA82B, TextLineBreakClass::Alphabetic),
    (0xA82C, 0xA82C, TextLineBreakClass::CombiningMark),
    (0xA830, 0xA837, TextLineBreakClass::Alphabetic),
    (0xA838, 0xA838, TextLineBreakClass::Postfix),
    (0xA839, 0xA839, TextLineBreakClass::Alphabetic),
    (0xA840, 0xA873, TextLineBreakClass::Alphabetic),
    (0xA874, 0xA875, TextLineBreakClass::BreakBefore),
    (0xA876, 0xA877, TextLineBreakClass::Exclamation),
    (0xA880, 0xA881, TextLineBreakClass::CombiningMark),
    (0xA882, 0xA8B3, TextLineBreakClass::Alphabetic),
    (0xA8B4, 0xA8C5, TextLineBreakClass::CombiningMark),
    (0xA8CE, 0xA8CF, TextLineBreakClass::BreakAfter),
    (0xA8D0, 0xA8D9, TextLineBreakClass::Numeric),
    (0xA8E0, 0xA8F1, TextLineBreakClass::CombiningMark),
    (0xA8F2, 0xA8FB, TextLineBreakClass::Alphabetic),
    (0xA8FC, 0xA8FC, TextLineBreakClass::BreakBefore),
    (0xA8FD, 0xA8FE, TextLineBreakClass::Alphabetic),
    (0xA8FF, 0xA8FF, TextLineBreakClass::CombiningMark),
    (0xA900, 0xA909, TextLineBreakClass::Numeric),
    (0xA90A, 0xA925, TextLineBreakClass::Alphabetic),
    (0xA926, 0xA92D, TextLineBreakClass::CombiningMark),
    (0xA92E, 0xA92F, TextLineBreakClass::BreakAfter),
    (0xA930, 0xA946, TextLineBreakClass::Alphabetic),
    (0xA947, 0xA953, TextLineBreakClass::CombiningMark),
    (0xA95F, 0xA95F, TextLineBreakClass::Alphabetic),
    (0xA960, 0xA97C, TextLineBreakClass::HangulL),
    (0xA980, 0xA983, TextLineBreakClass::CombiningMark),
    (0xA984, 0xA9B2, TextLineBreakClass::Aksara),
    (0xA9B3, 0xA9BF, TextLineBreakClass::CombiningMark),
    (0xA9C0, 0xA9C0, TextLineBreakClass::Virama),
    (0xA9C1, 0xA9C6, TextLineBreakClass::Ideographic),
    (0xA9C7, 0xA9C9, TextLineBreakClass::BreakAfter),
    (0xA9CA, 0xA9CD, TextLineBreakClass::Ideographic),
    (0xA9CF, 0xA9CF, TextLineBreakClass::BreakAfter),
    (0xA9D0, 0xA9D9, TextLineBreakClass::AksaraStart),
    (0xA9DE, 0xA9DF, TextLineBreakClass::Ideographic),
    (0xA9E0, 0xA9EF, TextLineBreakClass::ComplexContext),
    (0xA9F0, 0xA9F9, TextLineBreakClass::Numeric),
    (0xA9FA, 0xA9FE, TextLineBreakClass::ComplexContext),
    (0xAA00, 0xAA28, TextLineBreakClass::AksaraStart),
    (0xAA29, 0xAA36, TextLineBreakClass::CombiningMark),
    (0xAA40, 0xAA42, TextLineBreakClass::BreakAfter),
    (0xAA43, 0xAA43, TextLineBreakClass::CombiningMark),
    (0xAA44, 0xAA4B, TextLineBreakClass::BreakAfter),
    (0xAA4C, 0xAA4D, TextLineBreakClass::CombiningMark),
    (0xAA50, 0xAA59, TextLineBreakClass::AksaraStart),
    (0xAA5C, 0xAA5C, TextLineBreakClass::Ideographic),
    (0xAA5D, 0xAA5F, TextLineBreakClass::BreakAfter),
    (0xAA60, 0xAAC2, TextLineBreakClass::ComplexContext),
    (0xAADB, 0xAADF, TextLineBreakClass::ComplexContext),
    (0xAAE0, 0xAAEA, TextLineBreakClass::Alphabetic),
    (0xAAEB, 0xAAEF, TextLineBreakClass::CombiningMark),
    (0xAAF0, 0xAAF1, TextLineBreakClass::BreakAfter),
    (0xAAF2, 0xAAF4, TextLineBreakClass::Alphabetic),
    (0xAAF5, 0xAAF6, TextLineBreakClass::CombiningMark),
    (0xAB01, 0xAB06, TextLineBreakClass::Alphabetic),
    (0xAB09, 0xAB0E, TextLineBreakClass::Alphabetic),
    (0xAB11, 0xAB16, TextLineBreakClass::Alphabetic),
    (0xAB20, 0xAB26, TextLineBreakClass::Alphabetic),
    (0xAB28, 0xAB2E, TextLineBreakClass::Alphabetic),
    (0xAB30, 0xAB6B, TextLineBreakClass::Alphabetic),
    (0xAB70, 0xABE2, TextLineBreakClass::Alphabetic),
    (0xABE3, 0xABEA, TextLineBreakClass::CombiningMark),
    (0xABEB, 0xABEB, TextLineBreakClass::BreakAfter),
    (0xABEC, 0xABED, TextLineBreakClass::CombiningMark),
    (0xABF0, 0xABF9, TextLineBreakClass::Numeric),
    (0xD7B0, 0xD7C6, TextLineBreakClass::HangulV),
    (0xD7CB, 0xD7FB, TextLineBreakClass::HangulT),
    (0xD800, 0xDFFF, TextLineBreakClass::Surrogate),
    (0xE000, 0xF8FF, TextLineBreakClass::Unknown),
    (0xF900, 0xFAFF, TextLineBreakClass::Ideographic),
    (0xFB00, 0xFB06, TextLineBreakClass::Alphabetic),
    (0xFB13, 0xFB17, TextLineBreakClass::Alphabetic),
    (0xFB1D, 0xFB1D, TextLineBreakClass::HebrewLetter),
    (0xFB1E, 0xFB1E, TextLineBreakClass::CombiningMark),
    (0xFB1F, 0xFB28, TextLineBreakClass::HebrewLetter),
    (0xFB29, 0xFB29, TextLineBreakClass::Alphabetic),
    (0xFB2A, 0xFB36, TextLineBreakClass::HebrewLetter),
    (0xFB38, 0xFB3C, TextLineBreakClass::HebrewLetter),
    (0xFB3E, 0xFB3E, TextLineBreakClass::HebrewLetter),
    (0xFB40, 0xFB41, TextLineBreakClass::HebrewLetter),
    (0xFB43, 0xFB44, TextLineBreakClass::HebrewLetter),
    (0xFB46, 0xFB4F, TextLineBreakClass::HebrewLetter),
    (0xFB50, 0xFBC2, TextLineBreakClass::Alphabetic),
    (0xFBD3, 0xFD3D, TextLineBreakClass::Alphabetic),
    (0xFD3E, 0xFD3E, TextLineBreakClass::ClosePunctuation),
    (0xFD3F, 0xFD3F, TextLineBreakClass::OpenPunctuation),
    (0xFD40, 0xFD8F, TextLineBreakClass::Alphabetic),
    (0xFD92, 0xFDC7, TextLineBreakClass::Alphabetic),
    (0xFDCF, 0xFDCF, TextLineBreakClass::Alphabetic),
    (0xFDF0, 0xFDFB, TextLineBreakClass::Alphabetic),
    (0xFDFC, 0xFDFC, TextLineBreakClass::Postfix),
    (0xFDFD, 0xFDFF, TextLineBreakClass::Alphabetic),
    (0xFE00, 0xFE0F, TextLineBreakClass::CombiningMark),
    (0xFE10, 0xFE12, TextLineBreakClass::ClosePunctuation),
    (0xFE13, 0xFE14, TextLineBreakClass::Nonstarter),
    (0xFE15, 0xFE16, TextLineBreakClass::Exclamation),
    (0xFE17, 0xFE17, TextLineBreakClass::OpenPunctuation),
    (0xFE18, 0xFE18, TextLineBreakClass::ClosePunctuation),
    (0xFE19, 0xFE19, TextLineBreakClass::Inseparable),
    (0xFE20, 0xFE20, TextLineBreakClass::Glue),
    (0xFE21, 0xFE21, TextLineBreakClass::CombiningMark),
    (0xFE22, 0xFE22, TextLineBreakClass::Glue),
    (0xFE23, 0xFE23, TextLineBreakClass::CombiningMark),
    (0xFE24, 0xFE24, TextLineBreakClass::Glue),
    (0xFE25, 0xFE25, TextLineBreakClass::CombiningMark),
    (0xFE26, 0xFE27, TextLineBreakClass::Glue),
    (0xFE28, 0xFE28, TextLineBreakClass::CombiningMark),
    (0xFE29, 0xFE29, TextLineBreakClass::Glue),
    (0xFE2A, 0xFE2A, TextLineBreakClass::CombiningMark),
    (0xFE2B, 0xFE2B, TextLineBreakClass::Glue),
    (0xFE2C, 0xFE2C, TextLineBreakClass::CombiningMark),
    (0xFE2D, 0xFE2E, TextLineBreakClass::Glue),
    (0xFE2F, 0xFE2F, TextLineBreakClass::CombiningMark),
    (0xFE30, 0xFE34, TextLineBreakClass::Ideographic),
    (0xFE35, 0xFE35, TextLineBreakClass::OpenPunctuation),
    (0xFE36, 0xFE36, TextLineBreakClass::ClosePunctuation),
    (0xFE37, 0xFE37, TextLineBreakClass::OpenPunctuation),
    (0xFE38, 0xFE38, TextLineBreakClass::ClosePunctuation),
    (0xFE39, 0xFE39, TextLineBreakClass::OpenPunctuation),
    (0xFE3A, 0xFE3A, TextLineBreakClass::ClosePunctuation),
    (0xFE3B, 0xFE3B, TextLineBreakClass::OpenPunctuation),
    (0xFE3C, 0xFE3C, TextLineBreakClass::ClosePunctuation),
    (0xFE3D, 0xFE3D, TextLineBreakClass::OpenPunctuation),
    (0xFE3E, 0xFE3E, TextLineBreakClass::ClosePunctuation),
    (0xFE3F, 0xFE3F, TextLineBreakClass::OpenPunctuation),
    (0xFE40, 0xFE40, TextLineBreakClass::ClosePunctuation),
    (0xFE41, 0xFE41, TextLineBreakClass::OpenPunctuation),
    (0xFE42, 0xFE42, TextLineBreakClass::ClosePunctuation),
    (0xFE43, 0xFE43, TextLineBreakClass::OpenPunctuation),
    (0xFE44, 0xFE44, TextLineBreakClass::ClosePunctuation),
    (0xFE45, 0xFE46, TextLineBreakClass::Ideographic),
    (0xFE47, 0xFE47, TextLineBreakClass::OpenPunctuation),
    (0xFE48, 0xFE48, TextLineBreakClass::ClosePunctuation),
    (0xFE49, 0xFE4F, TextLineBreakClass::Ideographic),
    (0xFE50, 0xFE50, TextLineBreakClass::ClosePunctuation),
    (0xFE51, 0xFE51, TextLineBreakClass::Ideographic),
    (0xFE52, 0xFE52, TextLineBreakClass::ClosePunctuation),
    (0xFE54, 0xFE55, TextLineBreakClass::Nonstarter),
    (0xFE56, 0xFE57, TextLineBreakClass::Exclamation),
    (0xFE58, 0xFE58, TextLineBreakClass::Ideographic),
    (0xFE59, 0xFE59, TextLineBreakClass::OpenPunctuation),
    (0xFE5A, 0xFE5A, TextLineBreakClass::ClosePunctuation),
    (0xFE5B, 0xFE5B, TextLineBreakClass::OpenPunctuation),
    (0xFE5C, 0xFE5C, TextLineBreakClass::ClosePunctuation),
    (0xFE5D, 0xFE5D, TextLineBreakClass::OpenPunctuation),
    (0xFE5E, 0xFE5E, TextLineBreakClass::ClosePunctuation),
    (0xFE5F, 0xFE66, TextLineBreakClass::Ideographic),
    (0xFE68, 0xFE68, TextLineBreakClass::Ideographic),
    (0xFE69, 0xFE69, TextLineBreakClass::Prefix),
    (0xFE6A, 0xFE6A, TextLineBreakClass::Postfix),
    (0xFE6B, 0xFE6B, TextLineBreakClass::Ideographic),
    (0xFE70, 0xFE74, TextLineBreakClass::Alphabetic),
    (0xFE76, 0xFEFC, TextLineBreakClass::Alphabetic),
    (0xFEFF, 0xFEFF, TextLineBreakClass::WordJoiner),
    (0xFF01, 0xFF01, TextLineBreakClass::Exclamation),
    (0xFF02, 0xFF03, TextLineBreakClass::Ideographic),
    (0xFF04, 0xFF04, TextLineBreakClass::Prefix),
    (0xFF05, 0xFF05, TextLineBreakClass::Postfix),
    (0xFF06, 0xFF07, TextLineBreakClass::Ideographic),
    (0xFF08, 0xFF08, TextLineBreakClass::OpenPunctuation),
    (0xFF09, 0xFF09, TextLineBreakClass::ClosePunctuation),
    (0xFF0A, 0xFF0B, TextLineBreakClass::Ideographic),
    (0xFF0C, 0xFF0C, TextLineBreakClass::ClosePunctuation),
    (0xFF0D, 0xFF0D, TextLineBreakClass::Ideographic),
    (0xFF0E, 0xFF0E, TextLineBreakClass::ClosePunctuation),
    (0xFF0F, 0xFF19, TextLineBreakClass::Ideographic),
    (0xFF1A, 0xFF1B, TextLineBreakClass::Nonstarter),
    (0xFF1C, 0xFF1E, TextLineBreakClass::Ideographic),
    (0xFF1F, 0xFF1F, TextLineBreakClass::Exclamation),
    (0xFF20, 0xFF3A, TextLineBreakClass::Ideographic),
    (0xFF3B, 0xFF3B, TextLineBreakClass::OpenPunctuation),
    (0xFF3C, 0xFF3C, TextLineBreakClass::Ideographic),
    (0xFF3D, 0xFF3D, TextLineBreakClass::ClosePunctuation),
    (0xFF3E, 0xFF5A, TextLineBreakClass::Ideographic),
    (0xFF5B, 0xFF5B, TextLineBreakClass::OpenPunctuation),
    (0xFF5C, 0xFF5C, TextLineBreakClass::Ideographic),
    (0xFF5D, 0xFF5D, TextLineBreakClass::ClosePunctuation),
    (0xFF5E, 0xFF5E, TextLineBreakClass::Ideographic),
    (0xFF5F, 0xFF5F, TextLineBreakClass::OpenPunctuation),
    (0xFF60, 0xFF61, TextLineBreakClass::ClosePunctuation),
    (0xFF62, 0xFF62, TextLineBreakClass::OpenPunctuation),
    (0xFF63, 0xFF64, TextLineBreakClass::ClosePunctuation),
    (0xFF65, 0xFF65, TextLineBreakClass::Nonstarter),
    (0xFF66, 0xFF66, TextLineBreakClass::Ideographic),
    (
        0xFF67,
        0xFF70,
        TextLineBreakClass::ConditionalJapaneseStarter,
    ),
    (0xFF71, 0xFF9D, TextLineBreakClass::Ideographic),
    (0xFF9E, 0xFF9F, TextLineBreakClass::Nonstarter),
    (0xFFA0, 0xFFBE, TextLineBreakClass::Ideographic),
    (0xFFC2, 0xFFC7, TextLineBreakClass::Ideographic),
    (0xFFCA, 0xFFCF, TextLineBreakClass::Ideographic),
    (0xFFD2, 0xFFD7, TextLineBreakClass::Ideographic),
    (0xFFDA, 0xFFDC, TextLineBreakClass::Ideographic),
    (0xFFE0, 0xFFE0, TextLineBreakClass::Postfix),
    (0xFFE1, 0xFFE1, TextLineBreakClass::Prefix),
    (0xFFE2, 0xFFE4, TextLineBreakClass::Ideographic),
    (0xFFE5, 0xFFE6, TextLineBreakClass::Prefix),
    (0xFFE8, 0xFFEE, TextLineBreakClass::Alphabetic),
    (0xFFF9, 0xFFFB, TextLineBreakClass::CombiningMark),
    (0xFFFC, 0xFFFC, TextLineBreakClass::Contingent),
    (0xFFFD, 0xFFFD, TextLineBreakClass::Ambiguous),
    (0x10000, 0x1000B, TextLineBreakClass::Alphabetic),
    (0x1000D, 0x10026, TextLineBreakClass::Alphabetic),
    (0x10028, 0x1003A, TextLineBreakClass::Alphabetic),
    (0x1003C, 0x1003D, TextLineBreakClass::Alphabetic),
    (0x1003F, 0x1004D, TextLineBreakClass::Alphabetic),
    (0x10050, 0x1005D, TextLineBreakClass::Alphabetic),
    (0x10080, 0x100FA, TextLineBreakClass::Alphabetic),
    (0x10100, 0x10102, TextLineBreakClass::BreakAfter),
    (0x10107, 0x10133, TextLineBreakClass::Alphabetic),
    (0x10137, 0x1018E, TextLineBreakClass::Alphabetic),
    (0x10190, 0x1019C, TextLineBreakClass::Alphabetic),
    (0x101A0, 0x101A0, TextLineBreakClass::Alphabetic),
    (0x101D0, 0x101FC, TextLineBreakClass::Alphabetic),
    (0x101FD, 0x101FD, TextLineBreakClass::CombiningMark),
    (0x10280, 0x1029C, TextLineBreakClass::Alphabetic),
    (0x102A0, 0x102D0, TextLineBreakClass::Alphabetic),
    (0x102E0, 0x102E0, TextLineBreakClass::CombiningMark),
    (0x102E1, 0x102FB, TextLineBreakClass::Alphabetic),
    (0x10300, 0x10323, TextLineBreakClass::Alphabetic),
    (0x1032D, 0x1034A, TextLineBreakClass::Alphabetic),
    (0x10350, 0x10375, TextLineBreakClass::Alphabetic),
    (0x10376, 0x1037A, TextLineBreakClass::CombiningMark),
    (0x10380, 0x1039D, TextLineBreakClass::Alphabetic),
    (0x1039F, 0x1039F, TextLineBreakClass::BreakAfter),
    (0x103A0, 0x103C3, TextLineBreakClass::Alphabetic),
    (0x103C8, 0x103CF, TextLineBreakClass::Alphabetic),
    (0x103D0, 0x103D0, TextLineBreakClass::BreakAfter),
    (0x103D1, 0x103D5, TextLineBreakClass::Alphabetic),
    (0x10400, 0x1049D, TextLineBreakClass::Alphabetic),
    (0x104A0, 0x104A9, TextLineBreakClass::Numeric),
    (0x104B0, 0x104D3, TextLineBreakClass::Alphabetic),
    (0x104D8, 0x104FB, TextLineBreakClass::Alphabetic),
    (0x10500, 0x10527, TextLineBreakClass::Alphabetic),
    (0x10530, 0x10563, TextLineBreakClass::Alphabetic),
    (0x1056F, 0x1057A, TextLineBreakClass::Alphabetic),
    (0x1057C, 0x1058A, TextLineBreakClass::Alphabetic),
    (0x1058C, 0x10592, TextLineBreakClass::Alphabetic),
    (0x10594, 0x10595, TextLineBreakClass::Alphabetic),
    (0x10597, 0x105A1, TextLineBreakClass::Alphabetic),
    (0x105A3, 0x105B1, TextLineBreakClass::Alphabetic),
    (0x105B3, 0x105B9, TextLineBreakClass::Alphabetic),
    (0x105BB, 0x105BC, TextLineBreakClass::Alphabetic),
    (0x105C0, 0x105F3, TextLineBreakClass::Alphabetic),
    (0x10600, 0x10736, TextLineBreakClass::Alphabetic),
    (0x10740, 0x10755, TextLineBreakClass::Alphabetic),
    (0x10760, 0x10767, TextLineBreakClass::Alphabetic),
    (0x10780, 0x10785, TextLineBreakClass::Alphabetic),
    (0x10787, 0x107B0, TextLineBreakClass::Alphabetic),
    (0x107B2, 0x107BA, TextLineBreakClass::Alphabetic),
    (0x10800, 0x10805, TextLineBreakClass::Alphabetic),
    (0x10808, 0x10808, TextLineBreakClass::Alphabetic),
    (0x1080A, 0x10835, TextLineBreakClass::Alphabetic),
    (0x10837, 0x10838, TextLineBreakClass::Alphabetic),
    (0x1083C, 0x1083C, TextLineBreakClass::Alphabetic),
    (0x1083F, 0x10855, TextLineBreakClass::Alphabetic),
    (0x10857, 0x10857, TextLineBreakClass::BreakAfter),
    (0x10858, 0x1089E, TextLineBreakClass::Alphabetic),
    (0x108A7, 0x108AF, TextLineBreakClass::Alphabetic),
    (0x108E0, 0x108F2, TextLineBreakClass::Alphabetic),
    (0x108F4, 0x108F5, TextLineBreakClass::Alphabetic),
    (0x108FB, 0x1091B, TextLineBreakClass::Alphabetic),
    (0x1091F, 0x1091F, TextLineBreakClass::BreakAfter),
    (0x10920, 0x10939, TextLineBreakClass::Alphabetic),
    (0x1093F, 0x1093F, TextLineBreakClass::Alphabetic),
    (0x10980, 0x109B7, TextLineBreakClass::Alphabetic),
    (0x109BC, 0x109CF, TextLineBreakClass::Alphabetic),
    (0x109D2, 0x10A00, TextLineBreakClass::Alphabetic),
    (0x10A01, 0x10A03, TextLineBreakClass::CombiningMark),
    (0x10A05, 0x10A06, TextLineBreakClass::CombiningMark),
    (0x10A0C, 0x10A0F, TextLineBreakClass::CombiningMark),
    (0x10A10, 0x10A13, TextLineBreakClass::Alphabetic),
    (0x10A15, 0x10A17, TextLineBreakClass::Alphabetic),
    (0x10A19, 0x10A35, TextLineBreakClass::Alphabetic),
    (0x10A38, 0x10A3A, TextLineBreakClass::CombiningMark),
    (0x10A3F, 0x10A3F, TextLineBreakClass::CombiningMark),
    (0x10A40, 0x10A48, TextLineBreakClass::Alphabetic),
    (0x10A50, 0x10A57, TextLineBreakClass::BreakAfter),
    (0x10A58, 0x10A58, TextLineBreakClass::Alphabetic),
    (0x10A60, 0x10A9F, TextLineBreakClass::Alphabetic),
    (0x10AC0, 0x10AE4, TextLineBreakClass::Alphabetic),
    (0x10AE5, 0x10AE6, TextLineBreakClass::CombiningMark),
    (0x10AEB, 0x10AEF, TextLineBreakClass::Alphabetic),
    (0x10AF0, 0x10AF5, TextLineBreakClass::BreakAfter),
    (0x10AF6, 0x10AF6, TextLineBreakClass::Inseparable),
    (0x10B00, 0x10B35, TextLineBreakClass::Alphabetic),
    (0x10B39, 0x10B3F, TextLineBreakClass::BreakAfter),
    (0x10B40, 0x10B55, TextLineBreakClass::Alphabetic),
    (0x10B58, 0x10B72, TextLineBreakClass::Alphabetic),
    (0x10B78, 0x10B91, TextLineBreakClass::Alphabetic),
    (0x10B99, 0x10B9C, TextLineBreakClass::Alphabetic),
    (0x10BA9, 0x10BAF, TextLineBreakClass::Alphabetic),
    (0x10C00, 0x10C48, TextLineBreakClass::Alphabetic),
    (0x10C80, 0x10CB2, TextLineBreakClass::Alphabetic),
    (0x10CC0, 0x10CF2, TextLineBreakClass::Alphabetic),
    (0x10CFA, 0x10D23, TextLineBreakClass::Alphabetic),
    (0x10D24, 0x10D27, TextLineBreakClass::CombiningMark),
    (0x10D30, 0x10D39, TextLineBreakClass::Numeric),
    (0x10D40, 0x10D49, TextLineBreakClass::Numeric),
    (0x10D4A, 0x10D65, TextLineBreakClass::Alphabetic),
    (0x10D69, 0x10D6D, TextLineBreakClass::CombiningMark),
    (0x10D6E, 0x10D6E, TextLineBreakClass::BreakAfter),
    (0x10D6F, 0x10D85, TextLineBreakClass::Alphabetic),
    (0x10D8E, 0x10D8F, TextLineBreakClass::Alphabetic),
    (0x10E60, 0x10E7E, TextLineBreakClass::Alphabetic),
    (0x10E80, 0x10EA9, TextLineBreakClass::Alphabetic),
    (0x10EAB, 0x10EAC, TextLineBreakClass::CombiningMark),
    (0x10EAD, 0x10EAD, TextLineBreakClass::BreakAfter),
    (0x10EB0, 0x10EB1, TextLineBreakClass::Alphabetic),
    (0x10EC2, 0x10EC4, TextLineBreakClass::Alphabetic),
    (0x10EFC, 0x10EFF, TextLineBreakClass::CombiningMark),
    (0x10F00, 0x10F27, TextLineBreakClass::Alphabetic),
    (0x10F30, 0x10F45, TextLineBreakClass::Alphabetic),
    (0x10F46, 0x10F50, TextLineBreakClass::CombiningMark),
    (0x10F51, 0x10F59, TextLineBreakClass::Alphabetic),
    (0x10F70, 0x10F81, TextLineBreakClass::Alphabetic),
    (0x10F82, 0x10F85, TextLineBreakClass::CombiningMark),
    (0x10F86, 0x10F89, TextLineBreakClass::Alphabetic),
    (0x10FB0, 0x10FCB, TextLineBreakClass::Alphabetic),
    (0x10FE0, 0x10FF6, TextLineBreakClass::Alphabetic),
    (0x11000, 0x11002, TextLineBreakClass::CombiningMark),
    (0x11003, 0x11004, TextLineBreakClass::AksaraPreBase),
    (0x11005, 0x11037, TextLineBreakClass::Aksara),
    (0x11038, 0x11045, TextLineBreakClass::CombiningMark),
    (0x11046, 0x11046, TextLineBreakClass::Virama),
    (0x11047, 0x11048, TextLineBreakClass::BreakAfter),
    (0x11049, 0x1104D, TextLineBreakClass::Ideographic),
    (0x11052, 0x11065, TextLineBreakClass::Ideographic),
    (0x11066, 0x1106F, TextLineBreakClass::AksaraStart),
    (0x11070, 0x11070, TextLineBreakClass::CombiningMark),
    (0x11071, 0x11072, TextLineBreakClass::Aksara),
    (0x11073, 0x11074, TextLineBreakClass::CombiningMark),
    (0x11075, 0x11075, TextLineBreakClass::Aksara),
    (0x1107F, 0x1107F, TextLineBreakClass::Glue),
    (0x11080, 0x11082, TextLineBreakClass::CombiningMark),
    (0x11083, 0x110AF, TextLineBreakClass::Alphabetic),
    (0x110B0, 0x110BA, TextLineBreakClass::CombiningMark),
    (0x110BB, 0x110BC, TextLineBreakClass::Alphabetic),
    (0x110BD, 0x110BD, TextLineBreakClass::Numeric),
    (0x110BE, 0x110C1, TextLineBreakClass::BreakAfter),
    (0x110C2, 0x110C2, TextLineBreakClass::CombiningMark),
    (0x110CD, 0x110CD, TextLineBreakClass::Numeric),
    (0x110D0, 0x110E8, TextLineBreakClass::Alphabetic),
    (0x110F0, 0x110F9, TextLineBreakClass::Numeric),
    (0x11100, 0x11102, TextLineBreakClass::CombiningMark),
    (0x11103, 0x11126, TextLineBreakClass::Alphabetic),
    (0x11127, 0x11134, TextLineBreakClass::CombiningMark),
    (0x11136, 0x1113F, TextLineBreakClass::Numeric),
    (0x11140, 0x11143, TextLineBreakClass::BreakAfter),
    (0x11144, 0x11144, TextLineBreakClass::Alphabetic),
    (0x11145, 0x11146, TextLineBreakClass::CombiningMark),
    (0x11147, 0x11147, TextLineBreakClass::Alphabetic),
    (0x11150, 0x11172, TextLineBreakClass::Alphabetic),
    (0x11173, 0x11173, TextLineBreakClass::CombiningMark),
    (0x11174, 0x11174, TextLineBreakClass::Alphabetic),
    (0x11175, 0x11175, TextLineBreakClass::BreakBefore),
    (0x11176, 0x11176, TextLineBreakClass::Alphabetic),
    (0x11180, 0x11182, TextLineBreakClass::CombiningMark),
    (0x11183, 0x111B2, TextLineBreakClass::Alphabetic),
    (0x111B3, 0x111C0, TextLineBreakClass::CombiningMark),
    (0x111C1, 0x111C4, TextLineBreakClass::Alphabetic),
    (0x111C5, 0x111C6, TextLineBreakClass::BreakAfter),
    (0x111C7, 0x111C7, TextLineBreakClass::Alphabetic),
    (0x111C8, 0x111C8, TextLineBreakClass::BreakAfter),
    (0x111C9, 0x111CC, TextLineBreakClass::CombiningMark),
    (0x111CD, 0x111CD, TextLineBreakClass::Alphabetic),
    (0x111CE, 0x111CF, TextLineBreakClass::CombiningMark),
    (0x111D0, 0x111D9, TextLineBreakClass::Numeric),
    (0x111DA, 0x111DA, TextLineBreakClass::Alphabetic),
    (0x111DB, 0x111DB, TextLineBreakClass::BreakBefore),
    (0x111DC, 0x111DC, TextLineBreakClass::Alphabetic),
    (0x111DD, 0x111DF, TextLineBreakClass::BreakAfter),
    (0x111E1, 0x111F4, TextLineBreakClass::Alphabetic),
    (0x11200, 0x11211, TextLineBreakClass::Alphabetic),
    (0x11213, 0x1122B, TextLineBreakClass::Alphabetic),
    (0x1122C, 0x11237, TextLineBreakClass::CombiningMark),
    (0x11238, 0x11239, TextLineBreakClass::BreakAfter),
    (0x1123A, 0x1123A, TextLineBreakClass::Alphabetic),
    (0x1123B, 0x1123C, TextLineBreakClass::BreakAfter),
    (0x1123D, 0x1123D, TextLineBreakClass::Alphabetic),
    (0x1123E, 0x1123E, TextLineBreakClass::CombiningMark),
    (0x1123F, 0x11240, TextLineBreakClass::Alphabetic),
    (0x11241, 0x11241, TextLineBreakClass::CombiningMark),
    (0x11280, 0x11286, TextLineBreakClass::Alphabetic),
    (0x11288, 0x11288, TextLineBreakClass::Alphabetic),
    (0x1128A, 0x1128D, TextLineBreakClass::Alphabetic),
    (0x1128F, 0x1129D, TextLineBreakClass::Alphabetic),
    (0x1129F, 0x112A8, TextLineBreakClass::Alphabetic),
    (0x112A9, 0x112A9, TextLineBreakClass::BreakAfter),
    (0x112B0, 0x112DE, TextLineBreakClass::Alphabetic),
    (0x112DF, 0x112EA, TextLineBreakClass::CombiningMark),
    (0x112F0, 0x112F9, TextLineBreakClass::Numeric),
    (0x11300, 0x11303, TextLineBreakClass::CombiningMark),
    (0x11305, 0x1130C, TextLineBreakClass::Aksara),
    (0x1130F, 0x11310, TextLineBreakClass::Aksara),
    (0x11313, 0x11328, TextLineBreakClass::Aksara),
    (0x1132A, 0x11330, TextLineBreakClass::Aksara),
    (0x11332, 0x11333, TextLineBreakClass::Aksara),
    (0x11335, 0x11339, TextLineBreakClass::Aksara),
    (0x1133B, 0x1133C, TextLineBreakClass::CombiningMark),
    (0x1133D, 0x1133D, TextLineBreakClass::BreakAfter),
    (0x1133E, 0x11344, TextLineBreakClass::CombiningMark),
    (0x11347, 0x11348, TextLineBreakClass::CombiningMark),
    (0x1134B, 0x1134C, TextLineBreakClass::CombiningMark),
    (0x1134D, 0x1134D, TextLineBreakClass::Virama),
    (0x11350, 0x11350, TextLineBreakClass::AksaraStart),
    (0x11357, 0x11357, TextLineBreakClass::CombiningMark),
    (0x1135D, 0x1135D, TextLineBreakClass::BreakAfter),
    (0x1135E, 0x1135F, TextLineBreakClass::AksaraStart),
    (0x11360, 0x11361, TextLineBreakClass::Aksara),
    (0x11362, 0x11363, TextLineBreakClass::CombiningMark),
    (0x11366, 0x1136C, TextLineBreakClass::CombiningMark),
    (0x11370, 0x11374, TextLineBreakClass::CombiningMark),
    (0x11380, 0x11389, TextLineBreakClass::AksaraStart),
    (0x1138B, 0x1138B, TextLineBreakClass::AksaraStart),
    (0x1138E, 0x1138E, TextLineBreakClass::AksaraStart),
    (0x11390, 0x11391, TextLineBreakClass::AksaraStart),
    (0x11392, 0x113B5, TextLineBreakClass::Aksara),
    (0x113B7, 0x113B7, TextLineBreakClass::Ideographic),
    (0x113B8, 0x113C0, TextLineBreakClass::CombiningMark),
    (0x113C2, 0x113C2, TextLineBreakClass::CombiningMark),
    (0x113C5, 0x113C5, TextLineBreakClass::CombiningMark),
    (0x113C7, 0x113CA, TextLineBreakClass::CombiningMark),
    (0x113CC, 0x113CF, TextLineBreakClass::CombiningMark),
    (0x113D0, 0x113D0, TextLineBreakClass::Virama),
    (0x113D1, 0x113D1, TextLineBreakClass::AksaraPreBase),
    (0x113D2, 0x113D2, TextLineBreakClass::CombiningMark),
    (0x113D3, 0x113D5, TextLineBreakClass::Ideographic),
    (0x113D7, 0x113D8, TextLineBreakClass::Ideographic),
    (0x113E1, 0x113E2, TextLineBreakClass::CombiningMark),
    (0x11400, 0x11434, TextLineBreakClass::Alphabetic),
    (0x11435, 0x11446, TextLineBreakClass::CombiningMark),
    (0x11447, 0x1144A, TextLineBreakClass::Alphabetic),
    (0x1144B, 0x1144E, TextLineBreakClass::BreakAfter),
    (0x1144F, 0x1144F, TextLineBreakClass::Alphabetic),
    (0x11450, 0x11459, TextLineBreakClass::Numeric),
    (0x1145A, 0x1145B, TextLineBreakClass::BreakAfter),
    (0x1145D, 0x1145D, TextLineBreakClass::Alphabetic),
    (0x1145E, 0x1145E, TextLineBreakClass::CombiningMark),
    (0x1145F, 0x11461, TextLineBreakClass::Alphabetic),
    (0x11480, 0x114AF, TextLineBreakClass::Alphabetic),
    (0x114B0, 0x114C3, TextLineBreakClass::CombiningMark),
    (0x114C4, 0x114C7, TextLineBreakClass::Alphabetic),
    (0x114D0, 0x114D9, TextLineBreakClass::Numeric),
    (0x11580, 0x115AE, TextLineBreakClass::Alphabetic),
    (0x115AF, 0x115B5, TextLineBreakClass::CombiningMark),
    (0x115B8, 0x115C0, TextLineBreakClass::CombiningMark),
    (0x115C1, 0x115C1, TextLineBreakClass::BreakBefore),
    (0x115C2, 0x115C3, TextLineBreakClass::BreakAfter),
    (0x115C4, 0x115C5, TextLineBreakClass::Exclamation),
    (0x115C6, 0x115C8, TextLineBreakClass::Alphabetic),
    (0x115C9, 0x115D7, TextLineBreakClass::BreakAfter),
    (0x115D8, 0x115DB, TextLineBreakClass::Alphabetic),
    (0x115DC, 0x115DD, TextLineBreakClass::CombiningMark),
    (0x11600, 0x1162F, TextLineBreakClass::Alphabetic),
    (0x11630, 0x11640, TextLineBreakClass::CombiningMark),
    (0x11641, 0x11642, TextLineBreakClass::BreakAfter),
    (0x11643, 0x11644, TextLineBreakClass::Alphabetic),
    (0x11650, 0x11659, TextLineBreakClass::Numeric),
    (0x11660, 0x1166C, TextLineBreakClass::BreakBefore),
    (0x11680, 0x116AA, TextLineBreakClass::Alphabetic),
    (0x116AB, 0x116B7, TextLineBreakClass::CombiningMark),
    (0x116B8, 0x116B9, TextLineBreakClass::Alphabetic),
    (0x116C0, 0x116C9, TextLineBreakClass::Numeric),
    (0x116D0, 0x116E3, TextLineBreakClass::Numeric),
    (0x11700, 0x1171A, TextLineBreakClass::ComplexContext),
    (0x1171D, 0x1172B, TextLineBreakClass::ComplexContext),
    (0x11730, 0x11739, TextLineBreakClass::Numeric),
    (0x1173A, 0x1173B, TextLineBreakClass::ComplexContext),
    (0x1173C, 0x1173E, TextLineBreakClass::BreakAfter),
    (0x1173F, 0x11746, TextLineBreakClass::ComplexContext),
    (0x11800, 0x1182B, TextLineBreakClass::Alphabetic),
    (0x1182C, 0x1183A, TextLineBreakClass::CombiningMark),
    (0x1183B, 0x1183B, TextLineBreakClass::Alphabetic),
    (0x118A0, 0x118DF, TextLineBreakClass::Alphabetic),
    (0x118E0, 0x118E9, TextLineBreakClass::Numeric),
    (0x118EA, 0x118F2, TextLineBreakClass::Alphabetic),
    (0x118FF, 0x118FF, TextLineBreakClass::Alphabetic),
    (0x11900, 0x11906, TextLineBreakClass::Aksara),
    (0x11909, 0x11909, TextLineBreakClass::Aksara),
    (0x1190C, 0x11913, TextLineBreakClass::Aksara),
    (0x11915, 0x11916, TextLineBreakClass::Aksara),
    (0x11918, 0x1192F, TextLineBreakClass::Aksara),
    (0x11930, 0x11935, TextLineBreakClass::CombiningMark),
    (0x11937, 0x11938, TextLineBreakClass::CombiningMark),
    (0x1193B, 0x1193D, TextLineBreakClass::CombiningMark),
    (0x1193E, 0x1193E, TextLineBreakClass::Virama),
    (0x1193F, 0x1193F, TextLineBreakClass::AksaraPreBase),
    (0x11940, 0x11940, TextLineBreakClass::CombiningMark),
    (0x11941, 0x11941, TextLineBreakClass::AksaraPreBase),
    (0x11942, 0x11943, TextLineBreakClass::CombiningMark),
    (0x11944, 0x11946, TextLineBreakClass::BreakAfter),
    (0x11950, 0x11959, TextLineBreakClass::AksaraStart),
    (0x119A0, 0x119A7, TextLineBreakClass::Alphabetic),
    (0x119AA, 0x119D0, TextLineBreakClass::Alphabetic),
    (0x119D1, 0x119D7, TextLineBreakClass::CombiningMark),
    (0x119DA, 0x119E0, TextLineBreakClass::CombiningMark),
    (0x119E1, 0x119E1, TextLineBreakClass::Alphabetic),
    (0x119E2, 0x119E2, TextLineBreakClass::BreakBefore),
    (0x119E3, 0x119E3, TextLineBreakClass::Alphabetic),
    (0x119E4, 0x119E4, TextLineBreakClass::CombiningMark),
    (0x11A00, 0x11A00, TextLineBreakClass::Alphabetic),
    (0x11A01, 0x11A0A, TextLineBreakClass::CombiningMark),
    (0x11A0B, 0x11A32, TextLineBreakClass::Alphabetic),
    (0x11A33, 0x11A39, TextLineBreakClass::CombiningMark),
    (0x11A3A, 0x11A3A, TextLineBreakClass::Alphabetic),
    (0x11A3B, 0x11A3E, TextLineBreakClass::CombiningMark),
    (0x11A3F, 0x11A3F, TextLineBreakClass::BreakBefore),
    (0x11A40, 0x11A40, TextLineBreakClass::Alphabetic),
    (0x11A41, 0x11A44, TextLineBreakClass::BreakAfter),
    (0x11A45, 0x11A45, TextLineBreakClass::BreakBefore),
    (0x11A46, 0x11A46, TextLineBreakClass::Alphabetic),
    (0x11A47, 0x11A47, TextLineBreakClass::CombiningMark),
    (0x11A50, 0x11A50, TextLineBreakClass::Alphabetic),
    (0x11A51, 0x11A5B, TextLineBreakClass::CombiningMark),
    (0x11A5C, 0x11A89, TextLineBreakClass::Alphabetic),
    (0x11A8A, 0x11A99, TextLineBreakClass::CombiningMark),
    (0x11A9A, 0x11A9C, TextLineBreakClass::BreakAfter),
    (0x11A9D, 0x11A9D, TextLineBreakClass::Alphabetic),
    (0x11A9E, 0x11AA0, TextLineBreakClass::BreakBefore),
    (0x11AA1, 0x11AA2, TextLineBreakClass::BreakAfter),
    (0x11AB0, 0x11AF8, TextLineBreakClass::Alphabetic),
    (0x11B00, 0x11B09, TextLineBreakClass::BreakBefore),
    (0x11BC0, 0x11BE1, TextLineBreakClass::Alphabetic),
    (0x11BF0, 0x11BF9, TextLineBreakClass::Numeric),
    (0x11C00, 0x11C08, TextLineBreakClass::Alphabetic),
    (0x11C0A, 0x11C2E, TextLineBreakClass::Alphabetic),
    (0x11C2F, 0x11C36, TextLineBreakClass::CombiningMark),
    (0x11C38, 0x11C3F, TextLineBreakClass::CombiningMark),
    (0x11C40, 0x11C40, TextLineBreakClass::Alphabetic),
    (0x11C41, 0x11C45, TextLineBreakClass::BreakAfter),
    (0x11C50, 0x11C59, TextLineBreakClass::Numeric),
    (0x11C5A, 0x11C6C, TextLineBreakClass::Alphabetic),
    (0x11C70, 0x11C70, TextLineBreakClass::BreakBefore),
    (0x11C71, 0x11C71, TextLineBreakClass::Exclamation),
    (0x11C72, 0x11C8F, TextLineBreakClass::Alphabetic),
    (0x11C92, 0x11CA7, TextLineBreakClass::CombiningMark),
    (0x11CA9, 0x11CB6, TextLineBreakClass::CombiningMark),
    (0x11D00, 0x11D06, TextLineBreakClass::Alphabetic),
    (0x11D08, 0x11D09, TextLineBreakClass::Alphabetic),
    (0x11D0B, 0x11D30, TextLineBreakClass::Alphabetic),
    (0x11D31, 0x11D36, TextLineBreakClass::CombiningMark),
    (0x11D3A, 0x11D3A, TextLineBreakClass::CombiningMark),
    (0x11D3C, 0x11D3D, TextLineBreakClass::CombiningMark),
    (0x11D3F, 0x11D45, TextLineBreakClass::CombiningMark),
    (0x11D46, 0x11D46, TextLineBreakClass::Alphabetic),
    (0x11D47, 0x11D47, TextLineBreakClass::CombiningMark),
    (0x11D50, 0x11D59, TextLineBreakClass::Numeric),
    (0x11D60, 0x11D65, TextLineBreakClass::Alphabetic),
    (0x11D67, 0x11D68, TextLineBreakClass::Alphabetic),
    (0x11D6A, 0x11D89, TextLineBreakClass::Alphabetic),
    (0x11D8A, 0x11D8E, TextLineBreakClass::CombiningMark),
    (0x11D90, 0x11D91, TextLineBreakClass::CombiningMark),
    (0x11D93, 0x11D97, TextLineBreakClass::CombiningMark),
    (0x11D98, 0x11D98, TextLineBreakClass::Alphabetic),
    (0x11DA0, 0x11DA9, TextLineBreakClass::Numeric),
    (0x11EE0, 0x11EF1, TextLineBreakClass::AksaraStart),
    (0x11EF2, 0x11EF2, TextLineBreakClass::BreakAfter),
    (0x11EF3, 0x11EF6, TextLineBreakClass::CombiningMark),
    (0x11EF7, 0x11EF8, TextLineBreakClass::BreakAfter),
    (0x11F00, 0x11F01, TextLineBreakClass::CombiningMark),
    (0x11F02, 0x11F02, TextLineBreakClass::AksaraPreBase),
    (0x11F03, 0x11F03, TextLineBreakClass::CombiningMark),
    (0x11F04, 0x11F10, TextLineBreakClass::Aksara),
    (0x11F12, 0x11F33, TextLineBreakClass::Aksara),
    (0x11F34, 0x11F3A, TextLineBreakClass::CombiningMark),
    (0x11F3E, 0x11F41, TextLineBreakClass::CombiningMark),
    (0x11F42, 0x11F42, TextLineBreakClass::Virama),
    (0x11F43, 0x11F44, TextLineBreakClass::BreakAfter),
    (0x11F45, 0x11F4F, TextLineBreakClass::Ideographic),
    (0x11F50, 0x11F59, TextLineBreakClass::AksaraStart),
    (0x11F5A, 0x11F5A, TextLineBreakClass::CombiningMark),
    (0x11FB0, 0x11FB0, TextLineBreakClass::Alphabetic),
    (0x11FC0, 0x11FDC, TextLineBreakClass::Alphabetic),
    (0x11FDD, 0x11FE0, TextLineBreakClass::Postfix),
    (0x11FE1, 0x11FF1, TextLineBreakClass::Alphabetic),
    (0x11FFF, 0x11FFF, TextLineBreakClass::BreakAfter),
    (0x12000, 0x12399, TextLineBreakClass::Alphabetic),
    (0x12400, 0x1246E, TextLineBreakClass::Alphabetic),
    (0x12470, 0x12474, TextLineBreakClass::BreakAfter),
    (0x12480, 0x12543, TextLineBreakClass::Alphabetic),
    (0x12F90, 0x12FF2, TextLineBreakClass::Alphabetic),
    (0x13000, 0x13257, TextLineBreakClass::Alphabetic),
    (0x13258, 0x1325A, TextLineBreakClass::OpenPunctuation),
    (0x1325B, 0x1325D, TextLineBreakClass::ClosePunctuation),
    (0x1325E, 0x13281, TextLineBreakClass::Alphabetic),
    (0x13282, 0x13282, TextLineBreakClass::ClosePunctuation),
    (0x13283, 0x13285, TextLineBreakClass::Alphabetic),
    (0x13286, 0x13286, TextLineBreakClass::OpenPunctuation),
    (0x13287, 0x13287, TextLineBreakClass::ClosePunctuation),
    (0x13288, 0x13288, TextLineBreakClass::OpenPunctuation),
    (0x13289, 0x13289, TextLineBreakClass::ClosePunctuation),
    (0x1328A, 0x13378, TextLineBreakClass::Alphabetic),
    (0x13379, 0x13379, TextLineBreakClass::OpenPunctuation),
    (0x1337A, 0x1337B, TextLineBreakClass::ClosePunctuation),
    (0x1337C, 0x1342E, TextLineBreakClass::Alphabetic),
    (0x1342F, 0x1342F, TextLineBreakClass::OpenPunctuation),
    (0x13430, 0x13436, TextLineBreakClass::Glue),
    (0x13437, 0x13437, TextLineBreakClass::OpenPunctuation),
    (0x13438, 0x13438, TextLineBreakClass::ClosePunctuation),
    (0x13439, 0x1343B, TextLineBreakClass::Glue),
    (0x1343C, 0x1343C, TextLineBreakClass::OpenPunctuation),
    (0x1343D, 0x1343D, TextLineBreakClass::ClosePunctuation),
    (0x1343E, 0x1343E, TextLineBreakClass::OpenPunctuation),
    (0x1343F, 0x1343F, TextLineBreakClass::ClosePunctuation),
    (0x13440, 0x13440, TextLineBreakClass::CombiningMark),
    (0x13441, 0x13446, TextLineBreakClass::Alphabetic),
    (0x13447, 0x13455, TextLineBreakClass::CombiningMark),
    (0x13460, 0x143FA, TextLineBreakClass::Alphabetic),
    (0x14400, 0x145CD, TextLineBreakClass::Alphabetic),
    (0x145CE, 0x145CE, TextLineBreakClass::OpenPunctuation),
    (0x145CF, 0x145CF, TextLineBreakClass::ClosePunctuation),
    (0x145D0, 0x14646, TextLineBreakClass::Alphabetic),
    (0x16100, 0x1611D, TextLineBreakClass::AksaraStart),
    (0x1611E, 0x1612F, TextLineBreakClass::CombiningMark),
    (0x16130, 0x16139, TextLineBreakClass::AksaraStart),
    (0x16800, 0x16A38, TextLineBreakClass::Alphabetic),
    (0x16A40, 0x16A5E, TextLineBreakClass::Alphabetic),
    (0x16A60, 0x16A69, TextLineBreakClass::Numeric),
    (0x16A6E, 0x16A6F, TextLineBreakClass::BreakAfter),
    (0x16A70, 0x16ABE, TextLineBreakClass::Alphabetic),
    (0x16AC0, 0x16AC9, TextLineBreakClass::Numeric),
    (0x16AD0, 0x16AED, TextLineBreakClass::Alphabetic),
    (0x16AF0, 0x16AF4, TextLineBreakClass::CombiningMark),
    (0x16AF5, 0x16AF5, TextLineBreakClass::BreakAfter),
    (0x16B00, 0x16B2F, TextLineBreakClass::Alphabetic),
    (0x16B30, 0x16B36, TextLineBreakClass::CombiningMark),
    (0x16B37, 0x16B39, TextLineBreakClass::BreakAfter),
    (0x16B3A, 0x16B43, TextLineBreakClass::Alphabetic),
    (0x16B44, 0x16B44, TextLineBreakClass::BreakAfter),
    (0x16B45, 0x16B45, TextLineBreakClass::Alphabetic),
    (0x16B50, 0x16B59, TextLineBreakClass::Numeric),
    (0x16B5B, 0x16B61, TextLineBreakClass::Alphabetic),
    (0x16B63, 0x16B77, TextLineBreakClass::Alphabetic),
    (0x16B7D, 0x16B8F, TextLineBreakClass::Alphabetic),
    (0x16D40, 0x16D6D, TextLineBreakClass::Alphabetic),
    (0x16D6E, 0x16D6F, TextLineBreakClass::BreakAfter),
    (0x16D70, 0x16D79, TextLineBreakClass::Numeric),
    (0x16E40, 0x16E96, TextLineBreakClass::Alphabetic),
    (0x16E97, 0x16E98, TextLineBreakClass::BreakAfter),
    (0x16E99, 0x16E9A, TextLineBreakClass::Alphabetic),
    (0x16F00, 0x16F4A, TextLineBreakClass::Alphabetic),
    (0x16F4F, 0x16F4F, TextLineBreakClass::CombiningMark),
    (0x16F50, 0x16F50, TextLineBreakClass::Alphabetic),
    (0x16F51, 0x16F87, TextLineBreakClass::CombiningMark),
    (0x16F8F, 0x16F92, TextLineBreakClass::CombiningMark),
    (0x16F93, 0x16F9F, TextLineBreakClass::Alphabetic),
    (0x16FE0, 0x16FE3, TextLineBreakClass::Nonstarter),
    (0x16FE4, 0x16FE4, TextLineBreakClass::Glue),
    (0x16FF0, 0x16FF1, TextLineBreakClass::CombiningMark),
    (0x17000, 0x187F7, TextLineBreakClass::Ideographic),
    (0x18800, 0x18AFF, TextLineBreakClass::Ideographic),
    (0x18B00, 0x18CD5, TextLineBreakClass::Alphabetic),
    (0x18CFF, 0x18CFF, TextLineBreakClass::Alphabetic),
    (0x18D00, 0x18D08, TextLineBreakClass::Ideographic),
    (0x1AFF0, 0x1AFF3, TextLineBreakClass::Alphabetic),
    (0x1AFF5, 0x1AFFB, TextLineBreakClass::Alphabetic),
    (0x1AFFD, 0x1AFFE, TextLineBreakClass::Alphabetic),
    (0x1B000, 0x1B122, TextLineBreakClass::Ideographic),
    (
        0x1B132,
        0x1B132,
        TextLineBreakClass::ConditionalJapaneseStarter,
    ),
    (
        0x1B150,
        0x1B152,
        TextLineBreakClass::ConditionalJapaneseStarter,
    ),
    (
        0x1B155,
        0x1B155,
        TextLineBreakClass::ConditionalJapaneseStarter,
    ),
    (
        0x1B164,
        0x1B167,
        TextLineBreakClass::ConditionalJapaneseStarter,
    ),
    (0x1B170, 0x1B2FB, TextLineBreakClass::Ideographic),
    (0x1BC00, 0x1BC6A, TextLineBreakClass::Alphabetic),
    (0x1BC70, 0x1BC7C, TextLineBreakClass::Alphabetic),
    (0x1BC80, 0x1BC88, TextLineBreakClass::Alphabetic),
    (0x1BC90, 0x1BC99, TextLineBreakClass::Alphabetic),
    (0x1BC9C, 0x1BC9C, TextLineBreakClass::Alphabetic),
    (0x1BC9D, 0x1BC9E, TextLineBreakClass::CombiningMark),
    (0x1BC9F, 0x1BC9F, TextLineBreakClass::BreakAfter),
    (0x1BCA0, 0x1BCA3, TextLineBreakClass::CombiningMark),
    (0x1CC00, 0x1CCEF, TextLineBreakClass::Alphabetic),
    (0x1CCF0, 0x1CCF9, TextLineBreakClass::Numeric),
    (0x1CD00, 0x1CEB3, TextLineBreakClass::Alphabetic),
    (0x1CF00, 0x1CF2D, TextLineBreakClass::CombiningMark),
    (0x1CF30, 0x1CF46, TextLineBreakClass::CombiningMark),
    (0x1CF50, 0x1CFC3, TextLineBreakClass::Alphabetic),
    (0x1D000, 0x1D0F5, TextLineBreakClass::Alphabetic),
    (0x1D100, 0x1D126, TextLineBreakClass::Alphabetic),
    (0x1D129, 0x1D164, TextLineBreakClass::Alphabetic),
    (0x1D165, 0x1D169, TextLineBreakClass::CombiningMark),
    (0x1D16A, 0x1D16C, TextLineBreakClass::Alphabetic),
    (0x1D16D, 0x1D182, TextLineBreakClass::CombiningMark),
    (0x1D183, 0x1D184, TextLineBreakClass::Alphabetic),
    (0x1D185, 0x1D18B, TextLineBreakClass::CombiningMark),
    (0x1D18C, 0x1D1A9, TextLineBreakClass::Alphabetic),
    (0x1D1AA, 0x1D1AD, TextLineBreakClass::CombiningMark),
    (0x1D1AE, 0x1D1EA, TextLineBreakClass::Alphabetic),
    (0x1D200, 0x1D241, TextLineBreakClass::Alphabetic),
    (0x1D242, 0x1D244, TextLineBreakClass::CombiningMark),
    (0x1D245, 0x1D245, TextLineBreakClass::Alphabetic),
    (0x1D2C0, 0x1D2D3, TextLineBreakClass::Alphabetic),
    (0x1D2E0, 0x1D2F3, TextLineBreakClass::Alphabetic),
    (0x1D300, 0x1D356, TextLineBreakClass::Alphabetic),
    (0x1D360, 0x1D378, TextLineBreakClass::Alphabetic),
    (0x1D400, 0x1D454, TextLineBreakClass::Alphabetic),
    (0x1D456, 0x1D49C, TextLineBreakClass::Alphabetic),
    (0x1D49E, 0x1D49F, TextLineBreakClass::Alphabetic),
    (0x1D4A2, 0x1D4A2, TextLineBreakClass::Alphabetic),
    (0x1D4A5, 0x1D4A6, TextLineBreakClass::Alphabetic),
    (0x1D4A9, 0x1D4AC, TextLineBreakClass::Alphabetic),
    (0x1D4AE, 0x1D4B9, TextLineBreakClass::Alphabetic),
    (0x1D4BB, 0x1D4BB, TextLineBreakClass::Alphabetic),
    (0x1D4BD, 0x1D4C3, TextLineBreakClass::Alphabetic),
    (0x1D4C5, 0x1D505, TextLineBreakClass::Alphabetic),
    (0x1D507, 0x1D50A, TextLineBreakClass::Alphabetic),
    (0x1D50D, 0x1D514, TextLineBreakClass::Alphabetic),
    (0x1D516, 0x1D51C, TextLineBreakClass::Alphabetic),
    (0x1D51E, 0x1D539, TextLineBreakClass::Alphabetic),
    (0x1D53B, 0x1D53E, TextLineBreakClass::Alphabetic),
    (0x1D540, 0x1D544, TextLineBreakClass::Alphabetic),
    (0x1D546, 0x1D546, TextLineBreakClass::Alphabetic),
    (0x1D54A, 0x1D550, TextLineBreakClass::Alphabetic),
    (0x1D552, 0x1D6A5, TextLineBreakClass::Alphabetic),
    (0x1D6A8, 0x1D7CB, TextLineBreakClass::Alphabetic),
    (0x1D7CE, 0x1D7FF, TextLineBreakClass::Numeric),
    (0x1D800, 0x1D9FF, TextLineBreakClass::Alphabetic),
    (0x1DA00, 0x1DA36, TextLineBreakClass::CombiningMark),
    (0x1DA37, 0x1DA3A, TextLineBreakClass::Alphabetic),
    (0x1DA3B, 0x1DA6C, TextLineBreakClass::CombiningMark),
    (0x1DA6D, 0x1DA74, TextLineBreakClass::Alphabetic),
    (0x1DA75, 0x1DA75, TextLineBreakClass::CombiningMark),
    (0x1DA76, 0x1DA83, TextLineBreakClass::Alphabetic),
    (0x1DA84, 0x1DA84, TextLineBreakClass::CombiningMark),
    (0x1DA85, 0x1DA86, TextLineBreakClass::Alphabetic),
    (0x1DA87, 0x1DA8A, TextLineBreakClass::BreakAfter),
    (0x1DA8B, 0x1DA8B, TextLineBreakClass::Alphabetic),
    (0x1DA9B, 0x1DA9F, TextLineBreakClass::CombiningMark),
    (0x1DAA1, 0x1DAAF, TextLineBreakClass::CombiningMark),
    (0x1DF00, 0x1DF1E, TextLineBreakClass::Alphabetic),
    (0x1DF25, 0x1DF2A, TextLineBreakClass::Alphabetic),
    (0x1E000, 0x1E006, TextLineBreakClass::CombiningMark),
    (0x1E008, 0x1E018, TextLineBreakClass::CombiningMark),
    (0x1E01B, 0x1E021, TextLineBreakClass::CombiningMark),
    (0x1E023, 0x1E024, TextLineBreakClass::CombiningMark),
    (0x1E026, 0x1E02A, TextLineBreakClass::CombiningMark),
    (0x1E030, 0x1E06D, TextLineBreakClass::Alphabetic),
    (0x1E08F, 0x1E08F, TextLineBreakClass::CombiningMark),
    (0x1E100, 0x1E12C, TextLineBreakClass::Alphabetic),
    (0x1E130, 0x1E136, TextLineBreakClass::CombiningMark),
    (0x1E137, 0x1E13D, TextLineBreakClass::Alphabetic),
    (0x1E140, 0x1E149, TextLineBreakClass::Numeric),
    (0x1E14E, 0x1E14F, TextLineBreakClass::Alphabetic),
    (0x1E290, 0x1E2AD, TextLineBreakClass::Alphabetic),
    (0x1E2AE, 0x1E2AE, TextLineBreakClass::CombiningMark),
    (0x1E2C0, 0x1E2EB, TextLineBreakClass::Alphabetic),
    (0x1E2EC, 0x1E2EF, TextLineBreakClass::CombiningMark),
    (0x1E2F0, 0x1E2F9, TextLineBreakClass::Numeric),
    (0x1E2FF, 0x1E2FF, TextLineBreakClass::Prefix),
    (0x1E4D0, 0x1E4EB, TextLineBreakClass::Alphabetic),
    (0x1E4EC, 0x1E4EF, TextLineBreakClass::CombiningMark),
    (0x1E4F0, 0x1E4F9, TextLineBreakClass::Numeric),
    (0x1E5D0, 0x1E5ED, TextLineBreakClass::Alphabetic),
    (0x1E5EE, 0x1E5EF, TextLineBreakClass::CombiningMark),
    (0x1E5F0, 0x1E5F0, TextLineBreakClass::Alphabetic),
    (0x1E5F1, 0x1E5FA, TextLineBreakClass::Numeric),
    (0x1E5FF, 0x1E5FF, TextLineBreakClass::Alphabetic),
    (0x1E7E0, 0x1E7E6, TextLineBreakClass::Alphabetic),
    (0x1E7E8, 0x1E7EB, TextLineBreakClass::Alphabetic),
    (0x1E7ED, 0x1E7EE, TextLineBreakClass::Alphabetic),
    (0x1E7F0, 0x1E7FE, TextLineBreakClass::Alphabetic),
    (0x1E800, 0x1E8C4, TextLineBreakClass::Alphabetic),
    (0x1E8C7, 0x1E8CF, TextLineBreakClass::Alphabetic),
    (0x1E8D0, 0x1E8D6, TextLineBreakClass::CombiningMark),
    (0x1E900, 0x1E943, TextLineBreakClass::Alphabetic),
    (0x1E944, 0x1E94A, TextLineBreakClass::CombiningMark),
    (0x1E94B, 0x1E94B, TextLineBreakClass::Alphabetic),
    (0x1E950, 0x1E959, TextLineBreakClass::Numeric),
    (0x1E95E, 0x1E95F, TextLineBreakClass::OpenPunctuation),
    (0x1EC71, 0x1ECAB, TextLineBreakClass::Alphabetic),
    (0x1ECAC, 0x1ECAC, TextLineBreakClass::Postfix),
    (0x1ECAD, 0x1ECAF, TextLineBreakClass::Alphabetic),
    (0x1ECB0, 0x1ECB0, TextLineBreakClass::Postfix),
    (0x1ECB1, 0x1ECB4, TextLineBreakClass::Alphabetic),
    (0x1ED01, 0x1ED3D, TextLineBreakClass::Alphabetic),
    (0x1EE00, 0x1EE03, TextLineBreakClass::Alphabetic),
    (0x1EE05, 0x1EE1F, TextLineBreakClass::Alphabetic),
    (0x1EE21, 0x1EE22, TextLineBreakClass::Alphabetic),
    (0x1EE24, 0x1EE24, TextLineBreakClass::Alphabetic),
    (0x1EE27, 0x1EE27, TextLineBreakClass::Alphabetic),
    (0x1EE29, 0x1EE32, TextLineBreakClass::Alphabetic),
    (0x1EE34, 0x1EE37, TextLineBreakClass::Alphabetic),
    (0x1EE39, 0x1EE39, TextLineBreakClass::Alphabetic),
    (0x1EE3B, 0x1EE3B, TextLineBreakClass::Alphabetic),
    (0x1EE42, 0x1EE42, TextLineBreakClass::Alphabetic),
    (0x1EE47, 0x1EE47, TextLineBreakClass::Alphabetic),
    (0x1EE49, 0x1EE49, TextLineBreakClass::Alphabetic),
    (0x1EE4B, 0x1EE4B, TextLineBreakClass::Alphabetic),
    (0x1EE4D, 0x1EE4F, TextLineBreakClass::Alphabetic),
    (0x1EE51, 0x1EE52, TextLineBreakClass::Alphabetic),
    (0x1EE54, 0x1EE54, TextLineBreakClass::Alphabetic),
    (0x1EE57, 0x1EE57, TextLineBreakClass::Alphabetic),
    (0x1EE59, 0x1EE59, TextLineBreakClass::Alphabetic),
    (0x1EE5B, 0x1EE5B, TextLineBreakClass::Alphabetic),
    (0x1EE5D, 0x1EE5D, TextLineBreakClass::Alphabetic),
    (0x1EE5F, 0x1EE5F, TextLineBreakClass::Alphabetic),
    (0x1EE61, 0x1EE62, TextLineBreakClass::Alphabetic),
    (0x1EE64, 0x1EE64, TextLineBreakClass::Alphabetic),
    (0x1EE67, 0x1EE6A, TextLineBreakClass::Alphabetic),
    (0x1EE6C, 0x1EE72, TextLineBreakClass::Alphabetic),
    (0x1EE74, 0x1EE77, TextLineBreakClass::Alphabetic),
    (0x1EE79, 0x1EE7C, TextLineBreakClass::Alphabetic),
    (0x1EE7E, 0x1EE7E, TextLineBreakClass::Alphabetic),
    (0x1EE80, 0x1EE89, TextLineBreakClass::Alphabetic),
    (0x1EE8B, 0x1EE9B, TextLineBreakClass::Alphabetic),
    (0x1EEA1, 0x1EEA3, TextLineBreakClass::Alphabetic),
    (0x1EEA5, 0x1EEA9, TextLineBreakClass::Alphabetic),
    (0x1EEAB, 0x1EEBB, TextLineBreakClass::Alphabetic),
    (0x1EEF0, 0x1EEF1, TextLineBreakClass::Alphabetic),
    (0x1F000, 0x1F0FF, TextLineBreakClass::Ideographic),
    (0x1F100, 0x1F10C, TextLineBreakClass::Ambiguous),
    (0x1F10D, 0x1F10F, TextLineBreakClass::Alphabetic),
    (0x1F110, 0x1F12D, TextLineBreakClass::Ambiguous),
    (0x1F12E, 0x1F12F, TextLineBreakClass::Alphabetic),
    (0x1F130, 0x1F169, TextLineBreakClass::Ambiguous),
    (0x1F16A, 0x1F16F, TextLineBreakClass::Alphabetic),
    (0x1F170, 0x1F1AC, TextLineBreakClass::Ambiguous),
    (0x1F1AD, 0x1F1AD, TextLineBreakClass::Alphabetic),
    (0x1F1AE, 0x1F1E5, TextLineBreakClass::Ideographic),
    (0x1F1E6, 0x1F1FF, TextLineBreakClass::RegionalIndicator),
    (0x1F200, 0x1F384, TextLineBreakClass::Ideographic),
    (0x1F385, 0x1F385, TextLineBreakClass::EmojiBase),
    (0x1F386, 0x1F39B, TextLineBreakClass::Ideographic),
    (0x1F39C, 0x1F39D, TextLineBreakClass::Alphabetic),
    (0x1F39E, 0x1F3B4, TextLineBreakClass::Ideographic),
    (0x1F3B5, 0x1F3B6, TextLineBreakClass::Alphabetic),
    (0x1F3B7, 0x1F3BB, TextLineBreakClass::Ideographic),
    (0x1F3BC, 0x1F3BC, TextLineBreakClass::Alphabetic),
    (0x1F3BD, 0x1F3C1, TextLineBreakClass::Ideographic),
    (0x1F3C2, 0x1F3C4, TextLineBreakClass::EmojiBase),
    (0x1F3C5, 0x1F3C6, TextLineBreakClass::Ideographic),
    (0x1F3C7, 0x1F3C7, TextLineBreakClass::EmojiBase),
    (0x1F3C8, 0x1F3C9, TextLineBreakClass::Ideographic),
    (0x1F3CA, 0x1F3CC, TextLineBreakClass::EmojiBase),
    (0x1F3CD, 0x1F3FA, TextLineBreakClass::Ideographic),
    (0x1F3FB, 0x1F3FF, TextLineBreakClass::EmojiModifier),
    (0x1F400, 0x1F441, TextLineBreakClass::Ideographic),
    (0x1F442, 0x1F443, TextLineBreakClass::EmojiBase),
    (0x1F444, 0x1F445, TextLineBreakClass::Ideographic),
    (0x1F446, 0x1F450, TextLineBreakClass::EmojiBase),
    (0x1F451, 0x1F465, TextLineBreakClass::Ideographic),
    (0x1F466, 0x1F478, TextLineBreakClass::EmojiBase),
    (0x1F479, 0x1F47B, TextLineBreakClass::Ideographic),
    (0x1F47C, 0x1F47C, TextLineBreakClass::EmojiBase),
    (0x1F47D, 0x1F480, TextLineBreakClass::Ideographic),
    (0x1F481, 0x1F483, TextLineBreakClass::EmojiBase),
    (0x1F484, 0x1F484, TextLineBreakClass::Ideographic),
    (0x1F485, 0x1F487, TextLineBreakClass::EmojiBase),
    (0x1F488, 0x1F48E, TextLineBreakClass::Ideographic),
    (0x1F48F, 0x1F48F, TextLineBreakClass::EmojiBase),
    (0x1F490, 0x1F490, TextLineBreakClass::Ideographic),
    (0x1F491, 0x1F491, TextLineBreakClass::EmojiBase),
    (0x1F492, 0x1F49F, TextLineBreakClass::Ideographic),
    (0x1F4A0, 0x1F4A0, TextLineBreakClass::Alphabetic),
    (0x1F4A1, 0x1F4A1, TextLineBreakClass::Ideographic),
    (0x1F4A2, 0x1F4A2, TextLineBreakClass::Alphabetic),
    (0x1F4A3, 0x1F4A3, TextLineBreakClass::Ideographic),
    (0x1F4A4, 0x1F4A4, TextLineBreakClass::Alphabetic),
    (0x1F4A5, 0x1F4A9, TextLineBreakClass::Ideographic),
    (0x1F4AA, 0x1F4AA, TextLineBreakClass::EmojiBase),
    (0x1F4AB, 0x1F4AE, TextLineBreakClass::Ideographic),
    (0x1F4AF, 0x1F4AF, TextLineBreakClass::Alphabetic),
    (0x1F4B0, 0x1F4B0, TextLineBreakClass::Ideographic),
    (0x1F4B1, 0x1F4B2, TextLineBreakClass::Alphabetic),
    (0x1F4B3, 0x1F4FF, TextLineBreakClass::Ideographic),
    (0x1F500, 0x1F506, TextLineBreakClass::Alphabetic),
    (0x1F507, 0x1F516, TextLineBreakClass::Ideographic),
    (0x1F517, 0x1F524, TextLineBreakClass::Alphabetic),
    (0x1F525, 0x1F531, TextLineBreakClass::Ideographic),
    (0x1F532, 0x1F549, TextLineBreakClass::Alphabetic),
    (0x1F54A, 0x1F573, TextLineBreakClass::Ideographic),
    (0x1F574, 0x1F575, TextLineBreakClass::EmojiBase),
    (0x1F576, 0x1F579, TextLineBreakClass::Ideographic),
    (0x1F57A, 0x1F57A, TextLineBreakClass::EmojiBase),
    (0x1F57B, 0x1F58F, TextLineBreakClass::Ideographic),
    (0x1F590, 0x1F590, TextLineBreakClass::EmojiBase),
    (0x1F591, 0x1F594, TextLineBreakClass::Ideographic),
    (0x1F595, 0x1F596, TextLineBreakClass::EmojiBase),
    (0x1F597, 0x1F5D3, TextLineBreakClass::Ideographic),
    (0x1F5D4, 0x1F5DB, TextLineBreakClass::Alphabetic),
    (0x1F5DC, 0x1F5F3, TextLineBreakClass::Ideographic),
    (0x1F5F4, 0x1F5F9, TextLineBreakClass::Alphabetic),
    (0x1F5FA, 0x1F644, TextLineBreakClass::Ideographic),
    (0x1F645, 0x1F647, TextLineBreakClass::EmojiBase),
    (0x1F648, 0x1F64A, TextLineBreakClass::Ideographic),
    (0x1F64B, 0x1F64F, TextLineBreakClass::EmojiBase),
    (0x1F650, 0x1F675, TextLineBreakClass::Alphabetic),
    (0x1F676, 0x1F678, TextLineBreakClass::Quotation),
    (0x1F679, 0x1F67B, TextLineBreakClass::Nonstarter),
    (0x1F67C, 0x1F67F, TextLineBreakClass::Alphabetic),
    (0x1F680, 0x1F6A2, TextLineBreakClass::Ideographic),
    (0x1F6A3, 0x1F6A3, TextLineBreakClass::EmojiBase),
    (0x1F6A4, 0x1F6B3, TextLineBreakClass::Ideographic),
    (0x1F6B4, 0x1F6B6, TextLineBreakClass::EmojiBase),
    (0x1F6B7, 0x1F6BF, TextLineBreakClass::Ideographic),
    (0x1F6C0, 0x1F6C0, TextLineBreakClass::EmojiBase),
    (0x1F6C1, 0x1F6CB, TextLineBreakClass::Ideographic),
    (0x1F6CC, 0x1F6CC, TextLineBreakClass::EmojiBase),
    (0x1F6CD, 0x1F6FF, TextLineBreakClass::Ideographic),
    (0x1F700, 0x1F773, TextLineBreakClass::Alphabetic),
    (0x1F774, 0x1F77F, TextLineBreakClass::Ideographic),
    (0x1F780, 0x1F7D4, TextLineBreakClass::Alphabetic),
    (0x1F7D5, 0x1F7FF, TextLineBreakClass::Ideographic),
    (0x1F800, 0x1F80B, TextLineBreakClass::Alphabetic),
    (0x1F810, 0x1F847, TextLineBreakClass::Alphabetic),
    (0x1F850, 0x1F859, TextLineBreakClass::Alphabetic),
    (0x1F860, 0x1F887, TextLineBreakClass::Alphabetic),
    (0x1F890, 0x1F8AD, TextLineBreakClass::Alphabetic),
    (0x1F8B0, 0x1F8BB, TextLineBreakClass::Alphabetic),
    (0x1F8C0, 0x1F8C1, TextLineBreakClass::Alphabetic),
    (0x1F900, 0x1F90B, TextLineBreakClass::Alphabetic),
    (0x1F90C, 0x1F90C, TextLineBreakClass::EmojiBase),
    (0x1F90D, 0x1F90E, TextLineBreakClass::Ideographic),
    (0x1F90F, 0x1F90F, TextLineBreakClass::EmojiBase),
    (0x1F910, 0x1F917, TextLineBreakClass::Ideographic),
    (0x1F918, 0x1F91F, TextLineBreakClass::EmojiBase),
    (0x1F920, 0x1F925, TextLineBreakClass::Ideographic),
    (0x1F926, 0x1F926, TextLineBreakClass::EmojiBase),
    (0x1F927, 0x1F92F, TextLineBreakClass::Ideographic),
    (0x1F930, 0x1F939, TextLineBreakClass::EmojiBase),
    (0x1F93A, 0x1F93B, TextLineBreakClass::Ideographic),
    (0x1F93C, 0x1F93E, TextLineBreakClass::EmojiBase),
    (0x1F93F, 0x1F976, TextLineBreakClass::Ideographic),
    (0x1F977, 0x1F977, TextLineBreakClass::EmojiBase),
    (0x1F978, 0x1F9B4, TextLineBreakClass::Ideographic),
    (0x1F9B5, 0x1F9B6, TextLineBreakClass::EmojiBase),
    (0x1F9B7, 0x1F9B7, TextLineBreakClass::Ideographic),
    (0x1F9B8, 0x1F9B9, TextLineBreakClass::EmojiBase),
    (0x1F9BA, 0x1F9BA, TextLineBreakClass::Ideographic),
    (0x1F9BB, 0x1F9BB, TextLineBreakClass::EmojiBase),
    (0x1F9BC, 0x1F9CC, TextLineBreakClass::Ideographic),
    (0x1F9CD, 0x1F9CF, TextLineBreakClass::EmojiBase),
    (0x1F9D0, 0x1F9D0, TextLineBreakClass::Ideographic),
    (0x1F9D1, 0x1F9DD, TextLineBreakClass::EmojiBase),
    (0x1F9DE, 0x1F9FF, TextLineBreakClass::Ideographic),
    (0x1FA00, 0x1FA53, TextLineBreakClass::Alphabetic),
    (0x1FA54, 0x1FAC2, TextLineBreakClass::Ideographic),
    (0x1FAC3, 0x1FAC5, TextLineBreakClass::EmojiBase),
    (0x1FAC6, 0x1FAEF, TextLineBreakClass::Ideographic),
    (0x1FAF0, 0x1FAF8, TextLineBreakClass::EmojiBase),
    (0x1FAF9, 0x1FAFF, TextLineBreakClass::Ideographic),
    (0x1FB00, 0x1FB92, TextLineBreakClass::Alphabetic),
    (0x1FB94, 0x1FBEF, TextLineBreakClass::Alphabetic),
    (0x1FBF0, 0x1FBF9, TextLineBreakClass::Numeric),
    (0x1FC00, 0x1FFFD, TextLineBreakClass::Ideographic),
    (0x20000, 0x2FFFD, TextLineBreakClass::Ideographic),
    (0x30000, 0x3FFFD, TextLineBreakClass::Ideographic),
    (0xE0001, 0xE0001, TextLineBreakClass::CombiningMark),
    (0xE0020, 0xE007F, TextLineBreakClass::CombiningMark),
    (0xE0100, 0xE01EF, TextLineBreakClass::CombiningMark),
    (0xF0000, 0xFFFFD, TextLineBreakClass::Unknown),
    (0x100000, 0x10FFFD, TextLineBreakClass::Unknown),
];

const LINE_EAST_ASIAN_RANGES: &[(u32, u32)] = &[
    (0x1100, 0x115F),
    (0x20A9, 0x20A9),
    (0x231A, 0x231B),
    (0x2329, 0x232A),
    (0x23E9, 0x23EC),
    (0x23F0, 0x23F0),
    (0x23F3, 0x23F3),
    (0x25FD, 0x25FE),
    (0x2614, 0x2615),
    (0x2630, 0x2637),
    (0x2648, 0x2653),
    (0x267F, 0x267F),
    (0x268A, 0x268F),
    (0x2693, 0x2693),
    (0x26A1, 0x26A1),
    (0x26AA, 0x26AB),
    (0x26BD, 0x26BE),
    (0x26C4, 0x26C5),
    (0x26CE, 0x26CE),
    (0x26D4, 0x26D4),
    (0x26EA, 0x26EA),
    (0x26F2, 0x26F3),
    (0x26F5, 0x26F5),
    (0x26FA, 0x26FA),
    (0x26FD, 0x26FD),
    (0x2705, 0x2705),
    (0x270A, 0x270B),
    (0x2728, 0x2728),
    (0x274C, 0x274C),
    (0x274E, 0x274E),
    (0x2753, 0x2755),
    (0x2757, 0x2757),
    (0x2795, 0x2797),
    (0x27B0, 0x27B0),
    (0x27BF, 0x27BF),
    (0x2B1B, 0x2B1C),
    (0x2B50, 0x2B50),
    (0x2B55, 0x2B55),
    (0x2E80, 0x2E99),
    (0x2E9B, 0x2EF3),
    (0x2F00, 0x2FD5),
    (0x2FF0, 0x303E),
    (0x3041, 0x3096),
    (0x3099, 0x30FF),
    (0x3105, 0x312F),
    (0x3131, 0x318E),
    (0x3190, 0x31E5),
    (0x31EF, 0x321E),
    (0x3220, 0x3247),
    (0x3250, 0xA48C),
    (0xA490, 0xA4C6),
    (0xA960, 0xA97C),
    (0xAC00, 0xD7A3),
    (0xF900, 0xFAFF),
    (0xFE10, 0xFE19),
    (0xFE30, 0xFE52),
    (0xFE54, 0xFE66),
    (0xFE68, 0xFE6B),
    (0xFF01, 0xFFBE),
    (0xFFC2, 0xFFC7),
    (0xFFCA, 0xFFCF),
    (0xFFD2, 0xFFD7),
    (0xFFDA, 0xFFDC),
    (0xFFE0, 0xFFE6),
    (0xFFE8, 0xFFEE),
    (0x16FE0, 0x16FE4),
    (0x16FF0, 0x16FF1),
    (0x17000, 0x187F7),
    (0x18800, 0x18CD5),
    (0x18CFF, 0x18D08),
    (0x1AFF0, 0x1AFF3),
    (0x1AFF5, 0x1AFFB),
    (0x1AFFD, 0x1AFFE),
    (0x1B000, 0x1B122),
    (0x1B132, 0x1B132),
    (0x1B150, 0x1B152),
    (0x1B155, 0x1B155),
    (0x1B164, 0x1B167),
    (0x1B170, 0x1B2FB),
    (0x1D300, 0x1D356),
    (0x1D360, 0x1D376),
    (0x1F004, 0x1F004),
    (0x1F0CF, 0x1F0CF),
    (0x1F18E, 0x1F18E),
    (0x1F191, 0x1F19A),
    (0x1F200, 0x1F202),
    (0x1F210, 0x1F23B),
    (0x1F240, 0x1F248),
    (0x1F250, 0x1F251),
    (0x1F260, 0x1F265),
    (0x1F300, 0x1F320),
    (0x1F32D, 0x1F335),
    (0x1F337, 0x1F37C),
    (0x1F37E, 0x1F393),
    (0x1F3A0, 0x1F3CA),
    (0x1F3CF, 0x1F3D3),
    (0x1F3E0, 0x1F3F0),
    (0x1F3F4, 0x1F3F4),
    (0x1F3F8, 0x1F43E),
    (0x1F440, 0x1F440),
    (0x1F442, 0x1F4FC),
    (0x1F4FF, 0x1F53D),
    (0x1F54B, 0x1F54E),
    (0x1F550, 0x1F567),
    (0x1F57A, 0x1F57A),
    (0x1F595, 0x1F596),
    (0x1F5A4, 0x1F5A4),
    (0x1F5FB, 0x1F64F),
    (0x1F680, 0x1F6C5),
    (0x1F6CC, 0x1F6CC),
    (0x1F6D0, 0x1F6D2),
    (0x1F6D5, 0x1F6D7),
    (0x1F6DC, 0x1F6DF),
    (0x1F6EB, 0x1F6EC),
    (0x1F6F4, 0x1F6FC),
    (0x1F7E0, 0x1F7EB),
    (0x1F7F0, 0x1F7F0),
    (0x1F90C, 0x1F93A),
    (0x1F93C, 0x1F945),
    (0x1F947, 0x1F9FF),
    (0x1FA70, 0x1FA7C),
    (0x1FA80, 0x1FA89),
    (0x1FA8F, 0x1FAC6),
    (0x1FACE, 0x1FADC),
    (0x1FADF, 0x1FAE9),
    (0x1FAF0, 0x1FAF8),
    (0x20000, 0x2FFFD),
    (0x30000, 0x3FFFD),
];

const EMOJI_PRESENTATION_RANGES: &[(u32, u32)] = &[
    (0x231A, 0x231B),
    (0x23E9, 0x23EC),
    (0x23F0, 0x23F0),
    (0x23F3, 0x23F3),
    (0x25FD, 0x25FE),
    (0x2614, 0x2615),
    (0x2648, 0x2653),
    (0x267F, 0x267F),
    (0x2693, 0x2693),
    (0x26A1, 0x26A1),
    (0x26AA, 0x26AB),
    (0x26BD, 0x26BE),
    (0x26C4, 0x26C5),
    (0x26CE, 0x26CE),
    (0x26D4, 0x26D4),
    (0x26EA, 0x26EA),
    (0x26F2, 0x26F3),
    (0x26F5, 0x26F5),
    (0x26FA, 0x26FA),
    (0x26FD, 0x26FD),
    (0x2705, 0x2705),
    (0x270A, 0x270B),
    (0x2728, 0x2728),
    (0x274C, 0x274C),
    (0x274E, 0x274E),
    (0x2753, 0x2755),
    (0x2757, 0x2757),
    (0x2795, 0x2797),
    (0x27B0, 0x27B0),
    (0x27BF, 0x27BF),
    (0x2B1B, 0x2B1C),
    (0x2B50, 0x2B50),
    (0x2B55, 0x2B55),
    (0x1F004, 0x1F004),
    (0x1F0CF, 0x1F0CF),
    (0x1F18E, 0x1F18E),
    (0x1F191, 0x1F19A),
    (0x1F1E6, 0x1F1FF),
    (0x1F201, 0x1F201),
    (0x1F21A, 0x1F21A),
    (0x1F22F, 0x1F22F),
    (0x1F232, 0x1F236),
    (0x1F238, 0x1F23A),
    (0x1F250, 0x1F251),
    (0x1F300, 0x1F320),
    (0x1F32D, 0x1F335),
    (0x1F337, 0x1F37C),
    (0x1F37E, 0x1F393),
    (0x1F3A0, 0x1F3CA),
    (0x1F3CF, 0x1F3D3),
    (0x1F3E0, 0x1F3F0),
    (0x1F3F4, 0x1F3F4),
    (0x1F3F8, 0x1F43E),
    (0x1F440, 0x1F440),
    (0x1F442, 0x1F4FC),
    (0x1F4FF, 0x1F53D),
    (0x1F54B, 0x1F54E),
    (0x1F550, 0x1F567),
    (0x1F57A, 0x1F57A),
    (0x1F595, 0x1F596),
    (0x1F5A4, 0x1F5A4),
    (0x1F5FB, 0x1F64F),
    (0x1F680, 0x1F6C5),
    (0x1F6CC, 0x1F6CC),
    (0x1F6D0, 0x1F6D2),
    (0x1F6D5, 0x1F6D7),
    (0x1F6DC, 0x1F6DF),
    (0x1F6EB, 0x1F6EC),
    (0x1F6F4, 0x1F6FC),
    (0x1F7E0, 0x1F7EB),
    (0x1F7F0, 0x1F7F0),
    (0x1F90C, 0x1F93A),
    (0x1F93C, 0x1F945),
    (0x1F947, 0x1F9FF),
    (0x1FA70, 0x1FA7C),
    (0x1FA80, 0x1FA88),
    (0x1FA90, 0x1FABD),
    (0x1FABF, 0x1FAC5),
    (0x1FACE, 0x1FADB),
    (0x1FAE0, 0x1FAE8),
    (0x1FAF0, 0x1FAF8),
];
