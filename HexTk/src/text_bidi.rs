//! Module: hex_toolkit::text_bidi
//! Purpose: Resolve Unicode paragraphs and retain visual run provenance.
//! Created: 2026-10-28
//! Architecture: Text layout shares Unicode16 bidi classes, explicit/isolate
//! resolution and line reordering. Font/script selection and glyph mirroring
//! remain with the existing shaping engine; no second shaper is introduced.
//! Layout base hints retain Pango formatting-strong policy separately from P2/P3.
//! Independently implements Unicode16 UAX9 revision50 P2–I2 and L1/L2.
//! Normative property data follows reference/Unicode-License.txt.

use std::ops::Range;

const MAX_EXPLICIT_LEVEL: u8 = 125;
const MAX_BRACKET_DEPTH: usize = 63;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BidiClass {
    L,
    R,
    Al,
    En,
    Es,
    Et,
    An,
    Cs,
    Nsm,
    Bn,
    B,
    S,
    Ws,
    On,
    Lre,
    Lro,
    Rle,
    Rlo,
    Pdf,
    Lri,
    Rli,
    Fsi,
    Pdi,
}

impl BidiClass {
    pub fn strong_direction(self) -> Option<TextBidiDirection> {
        match self {
            Self::L => Some(TextBidiDirection::LeftToRight),
            Self::R | Self::Al => Some(TextBidiDirection::RightToLeft),
            _ => None,
        }
    }

    fn isolate(self) -> bool {
        matches!(self, Self::Lri | Self::Rli | Self::Fsi)
    }

    fn removed(self) -> bool {
        matches!(
            self,
            Self::Lre | Self::Lro | Self::Rle | Self::Rlo | Self::Pdf | Self::Bn
        )
    }

    fn neutral(self) -> bool {
        matches!(
            self,
            Self::B | Self::S | Self::Ws | Self::On | Self::Lri | Self::Rli | Self::Fsi | Self::Pdi
        )
    }

    fn resettable(self) -> bool {
        self.removed() || self.isolate() || matches!(self, Self::Ws | Self::Pdi)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextBidiDirection {
    LeftToRight,
    RightToLeft,
}

impl TextBidiDirection {
    fn level(self) -> u8 {
        u8::from(self == Self::RightToLeft)
    }

    fn class(self) -> BidiClass {
        if self == Self::LeftToRight {
            BidiClass::L
        } else {
            BidiClass::R
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextBidiError {
    ParagraphSeparator,
    InvalidRange,
}

impl std::fmt::Display for TextBidiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "bidi paragraph failed: {self:?}")
    }
}

impl std::error::Error for TextBidiError {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextBidiRun {
    pub scalars: Range<usize>,
    pub bytes: Range<usize>,
    pub level: u8,
}

impl TextBidiRun {
    pub fn direction(&self) -> TextBidiDirection {
        direction(self.level)
    }
}

// Removed X9 formatting characters have no resolved level. The original text,
// classes and scalar/UTF8 offsets remain owned; visual runs do not reverse bytes.
pub struct TextBidiParagraph {
    text: String,
    scalar_bytes: Vec<usize>,
    classes: Vec<BidiClass>,
    levels: Vec<Option<u8>>,
    paragraph_level: u8,
}

#[derive(Clone, Copy)]
struct Status {
    level: u8,
    override_class: Option<BidiClass>,
    isolate: bool,
}

struct LevelRun {
    indices: Vec<usize>,
    next: Option<usize>,
    predecessor: bool,
}

fn direction(level: u8) -> TextBidiDirection {
    if level % 2 == 0 {
        TextBidiDirection::LeftToRight
    } else {
        TextBidiDirection::RightToLeft
    }
}

pub fn bidi_class(character: char) -> BidiClass {
    let scalar = u32::from(character);
    let index = BIDI_CLASS_RANGES.partition_point(|range| range.1 < scalar);
    BIDI_CLASS_RANGES
        .get(index)
        .filter(|range| range.0 <= scalar)
        .map_or(BidiClass::L, |range| range.2)
}

fn bracket(character: char) -> Option<(u32, bool)> {
    let scalar = u32::from(character);
    BIDI_BRACKETS
        .binary_search_by_key(&scalar, |entry| entry.0)
        .ok()
        .map(|index| (BIDI_BRACKETS[index].1, BIDI_BRACKETS[index].2))
}

fn canonical_bracket(scalar: u32) -> u32 {
    match scalar {
        0x2329 => 0x3008,
        0x232a => 0x3009,
        _ => scalar,
    }
}

fn matching_isolates(classes: &[BidiClass]) -> Vec<Option<usize>> {
    let mut matches = vec![None; classes.len()];
    let mut stack = Vec::new();
    for (index, class) in classes.iter().enumerate() {
        if class.isolate() {
            stack.push(index);
        } else if *class == BidiClass::Pdi {
            if let Some(open) = stack.pop() {
                matches[open] = Some(index);
                matches[index] = Some(open);
            }
        }
    }
    matches
}

// Pango's layout hint includes explicit embeddings/overrides as strong input
// and scans isolate contents. UAX9 P2/P3 below instead skips isolate sequences.
pub fn layout_base_direction(text: &str) -> Option<TextBidiDirection> {
    text.chars()
        .take_while(|scalar| *scalar != '\0')
        .find_map(|scalar| match bidi_class(scalar) {
            BidiClass::L | BidiClass::Lre | BidiClass::Lro => Some(TextBidiDirection::LeftToRight),
            BidiClass::R | BidiClass::Al | BidiClass::Rle | BidiClass::Rlo => {
                Some(TextBidiDirection::RightToLeft)
            }
            _ => None,
        })
}

fn first_strong(
    classes: &[BidiClass],
    matches: &[Option<usize>],
    range: Range<usize>,
    fallback: TextBidiDirection,
) -> TextBidiDirection {
    let mut position = range.start;
    while position < range.end {
        if classes[position].isolate() {
            position = matches[position].map_or(range.end, |close| close + 1);
            continue;
        }
        if let Some(direction) = classes[position].strong_direction() {
            return direction;
        }
        position += 1;
    }
    fallback
}

impl TextBidiParagraph {
    // Input is one paragraph without its B separator. Explicit base direction
    // overrides P2/P3; FSI always applies its own P2/P3 with default LTR.
    pub fn resolve(text: &str, base: Option<TextBidiDirection>) -> Result<Self, TextBidiError> {
        Self::resolve_with_fallback(text, base, TextBidiDirection::LeftToRight)
    }

    pub fn resolve_with_fallback(
        text: &str,
        base: Option<TextBidiDirection>,
        fallback: TextBidiDirection,
    ) -> Result<Self, TextBidiError> {
        Self::resolve_classes(text, base, fallback, false)
    }

    // Pango single paragraph mode: B separators stay in the paragraph as neutrals that L1 resets
    // to the paragraph level; explicit embeddings are not terminated at them.
    pub fn resolve_single_paragraph(
        text: &str,
        base: Option<TextBidiDirection>,
        fallback: TextBidiDirection,
    ) -> Result<Self, TextBidiError> {
        Self::resolve_classes(text, base, fallback, true)
    }

    fn resolve_classes(
        text: &str,
        base: Option<TextBidiDirection>,
        fallback: TextBidiDirection,
        separators: bool,
    ) -> Result<Self, TextBidiError> {
        let mut classes = Vec::new();
        let mut scalar_bytes = Vec::new();
        let mut characters = Vec::new();
        for (byte, character) in text.char_indices() {
            let class = bidi_class(character);
            if class == BidiClass::B && !separators {
                return Err(TextBidiError::ParagraphSeparator);
            }
            scalar_bytes.push(byte);
            characters.push(character);
            classes.push(class);
        }
        scalar_bytes.push(text.len());
        let count = classes.len();
        let matches = matching_isolates(&classes);
        let paragraph_level = base
            .unwrap_or_else(|| first_strong(&classes, &matches, 0..count, fallback))
            .level();
        let mut resolved = classes.clone();
        let mut levels = vec![paragraph_level; count];
        resolve_explicit(
            &classes,
            &matches,
            paragraph_level,
            &mut resolved,
            &mut levels,
        );
        resolve_sequences(
            &characters,
            &classes,
            &matches,
            paragraph_level,
            &mut resolved,
            &mut levels,
        );
        let levels = levels
            .into_iter()
            .zip(&classes)
            .map(|(level, class)| (!class.removed()).then_some(level))
            .collect();
        Ok(Self {
            text: text.to_owned(),
            scalar_bytes,
            classes,
            levels,
            paragraph_level,
        })
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn classes(&self) -> &[BidiClass] {
        &self.classes
    }

    pub fn levels(&self) -> &[Option<u8>] {
        &self.levels
    }

    // X9 removes controls only from ordering, not shaping; retained BN joiners/default ignorables
    // inherit their predecessor's level, a leading run the first retained level (or base).
    pub fn shaping_levels(&self) -> Vec<u8> {
        let mut preceding = self
            .levels
            .iter()
            .flatten()
            .next()
            .copied()
            .unwrap_or(self.paragraph_level);
        self.levels
            .iter()
            .map(|level| {
                preceding = level.unwrap_or(preceding);
                preceding
            })
            .collect()
    }

    pub fn scalar_bytes(&self) -> &[usize] {
        &self.scalar_bytes
    }

    pub fn paragraph_direction(&self) -> TextBidiDirection {
        direction(self.paragraph_level)
    }

    // Applies L1 to this soft line, then L2 to surviving scalar indices; consumers shape each range
    // in its returned direction, as shaping owns cluster order and mirroring (no second reversal).
    pub fn visual_runs(&self, line: Range<usize>) -> Result<Vec<TextBidiRun>, TextBidiError> {
        if line.start > line.end || line.end > self.classes.len() {
            return Err(TextBidiError::InvalidRange);
        }
        let mut levels = self.levels[line.clone()].to_vec();
        for position in line.clone() {
            if matches!(self.classes[position], BidiClass::B | BidiClass::S) {
                levels[position - line.start] = Some(self.paragraph_level);
                let mut prior = position;
                while prior > line.start && self.classes[prior - 1].resettable() {
                    prior -= 1;
                    if levels[prior - line.start].is_some() {
                        levels[prior - line.start] = Some(self.paragraph_level);
                    }
                }
            }
        }
        let mut prior = line.end;
        while prior > line.start && self.classes[prior - 1].resettable() {
            prior -= 1;
            if levels[prior - line.start].is_some() {
                levels[prior - line.start] = Some(self.paragraph_level);
            }
        }
        let mut order: Vec<usize> = line
            .clone()
            .filter(|index| levels[index - line.start].is_some())
            .collect();
        let maximum = levels
            .iter()
            .flatten()
            .copied()
            .max()
            .unwrap_or(self.paragraph_level);
        let minimum_odd = levels
            .iter()
            .flatten()
            .copied()
            .filter(|level| level % 2 != 0)
            .min();
        if let Some(minimum) = minimum_odd {
            for level in (minimum..=maximum).rev() {
                let mut position = 0;
                while position < order.len() {
                    if levels[order[position] - line.start].unwrap() < level {
                        position += 1;
                        continue;
                    }
                    let start = position;
                    while position < order.len()
                        && levels[order[position] - line.start].unwrap() >= level
                    {
                        position += 1;
                    }
                    order[start..position].reverse();
                }
            }
        }
        let mut runs: Vec<TextBidiRun> = Vec::new();
        for index in order {
            let level = levels[index - line.start].unwrap();
            if let Some(last) = runs.last_mut() {
                let adjoining = if level % 2 == 0 {
                    index >= last.scalars.end
                        && self.classes[last.scalars.end..index]
                            .iter()
                            .all(|class| class.removed())
                } else {
                    index < last.scalars.start
                        && self.classes[index + 1..last.scalars.start]
                            .iter()
                            .all(|class| class.removed())
                };
                if last.level == level && adjoining {
                    last.scalars.start = last.scalars.start.min(index);
                    last.scalars.end = last.scalars.end.max(index + 1);
                    last.bytes =
                        self.scalar_bytes[last.scalars.start]..self.scalar_bytes[last.scalars.end];
                    continue;
                }
            }
            runs.push(TextBidiRun {
                scalars: index..index + 1,
                bytes: self.scalar_bytes[index]..self.scalar_bytes[index + 1],
                level,
            });
        }
        for run in &mut runs {
            let mut before = run.scalars.start;
            while before > line.start && self.classes[before - 1].removed() {
                before -= 1;
            }
            if before == line.start {
                run.scalars.start = before;
            }
            while run.scalars.end < line.end && self.classes[run.scalars.end].removed() {
                run.scalars.end += 1;
            }
            run.bytes = self.scalar_bytes[run.scalars.start]..self.scalar_bytes[run.scalars.end];
        }
        Ok(runs)
    }

    /// The paragraph as one line: logical runs of equal level after L1, removed controls at their
    /// shaping level, so the runs cover every byte as Pango itemizes a line for shaping.
    pub fn logical_line_runs(&self) -> Vec<TextBidiRun> {
        let mut levels = self.shaping_levels();
        let reset_before = |end: usize, levels: &mut [u8]| {
            let mut prior = end;
            while prior > 0 && self.classes[prior - 1].resettable() {
                prior -= 1;
                levels[prior] = self.paragraph_level;
            }
        };
        for position in 0..self.classes.len() {
            if matches!(self.classes[position], BidiClass::B | BidiClass::S) {
                levels[position] = self.paragraph_level;
                reset_before(position, &mut levels);
            }
        }
        reset_before(self.classes.len(), &mut levels);
        let mut runs: Vec<TextBidiRun> = Vec::new();
        for (index, level) in levels.into_iter().enumerate() {
            match runs.last_mut() {
                Some(last) if last.level == level => {
                    last.scalars.end = index + 1;
                    last.bytes.end = self.scalar_bytes[index + 1];
                }
                _ => runs.push(TextBidiRun {
                    scalars: index..index + 1,
                    bytes: self.scalar_bytes[index]..self.scalar_bytes[index + 1],
                    level,
                }),
            }
        }
        runs
    }
}

fn resolve_explicit(
    original: &[BidiClass],
    matches: &[Option<usize>],
    base: u8,
    types: &mut [BidiClass],
    levels: &mut [u8],
) {
    use BidiClass::*;
    let mut stack = vec![Status {
        level: base,
        override_class: None,
        isolate: false,
    }];
    let mut overflow_isolates = 0_usize;
    let mut overflow_embeddings = 0_usize;
    let mut valid_isolates = 0_usize;
    for (index, &original_class) in original.iter().enumerate() {
        let status = *stack.last().unwrap();
        levels[index] = status.level;
        let class = if original_class == Fsi {
            if first_strong(
                original,
                matches,
                index + 1..matches[index].unwrap_or(original.len()),
                TextBidiDirection::LeftToRight,
            ) == TextBidiDirection::RightToLeft
            {
                Rli
            } else {
                Lri
            }
        } else {
            original_class
        };
        match class {
            Rle | Lre | Rlo | Lro | Rli | Lri => {
                let isolate = class.isolate();
                if isolate {
                    types[index] = status.override_class.unwrap_or(original_class);
                }
                let right = matches!(class, Rle | Rlo | Rli);
                let next = if right {
                    (status.level + 1) | 1
                } else {
                    (status.level + 2) & !1
                };
                if next <= MAX_EXPLICIT_LEVEL && overflow_isolates == 0 && overflow_embeddings == 0
                {
                    if isolate {
                        valid_isolates += 1;
                    }
                    stack.push(Status {
                        level: next,
                        override_class: match class {
                            Rlo => Some(R),
                            Lro => Some(L),
                            _ => None,
                        },
                        isolate,
                    });
                } else if isolate {
                    overflow_isolates += 1;
                } else if overflow_isolates == 0 {
                    overflow_embeddings += 1;
                }
            }
            Pdi => {
                if overflow_isolates != 0 {
                    overflow_isolates -= 1;
                } else if valid_isolates != 0 {
                    overflow_embeddings = 0;
                    while !stack.last().unwrap().isolate {
                        stack.pop();
                    }
                    stack.pop();
                    valid_isolates -= 1;
                }
                let status = stack.last().unwrap();
                levels[index] = status.level;
                types[index] = status.override_class.unwrap_or(Pdi);
            }
            Pdf => {
                if overflow_isolates == 0 {
                    if overflow_embeddings != 0 {
                        overflow_embeddings -= 1;
                    } else if stack.len() > 1 && !stack.last().unwrap().isolate {
                        stack.pop();
                    }
                }
            }
            Bn => {}
            _ => types[index] = status.override_class.unwrap_or(class),
        }
    }
}

fn resolve_sequences(
    characters: &[char],
    original: &[BidiClass],
    matches: &[Option<usize>],
    base: u8,
    types: &mut [BidiClass],
    levels: &mut [u8],
) {
    let active: Vec<usize> = (0..original.len())
        .filter(|index| !original[*index].removed())
        .collect();
    let mut runs: Vec<LevelRun> = Vec::new();
    let mut run_for = vec![None; original.len()];
    for &index in &active {
        if runs
            .last()
            .is_none_or(|run| levels[*run.indices.last().unwrap()] != levels[index])
        {
            runs.push(LevelRun {
                indices: Vec::new(),
                next: None,
                predecessor: false,
            });
        }
        let id = runs.len() - 1;
        runs[id].indices.push(index);
        run_for[index] = Some(id);
    }
    for id in 0..runs.len() {
        let last = *runs[id].indices.last().unwrap();
        if original[last].isolate() {
            if let Some(target) = matches[last].and_then(|close| run_for[close]) {
                runs[id].next = Some(target);
                runs[target].predecessor = true;
            }
        }
    }
    let before_weak = types.to_vec();
    let mut sequence = Vec::new();
    for start in 0..runs.len() {
        if runs[start].predecessor {
            continue;
        }
        sequence.clear();
        let mut current = Some(start);
        while let Some(id) = current {
            sequence.extend_from_slice(&runs[id].indices);
            current = runs[id].next;
        }
        let first = sequence[0];
        let last = *sequence.last().unwrap();
        let first_position = active.binary_search(&first).unwrap();
        let last_position = active.binary_search(&last).unwrap();
        let preceding = first_position
            .checked_sub(1)
            .map_or(base, |position| levels[active[position]]);
        let following = if original[last].isolate() {
            base
        } else {
            active
                .get(last_position + 1)
                .map_or(base, |index| levels[*index])
        };
        let sos = direction(levels[first].max(preceding)).class();
        let eos = direction(levels[last].max(following)).class();
        let embedding = direction(levels[first]).class();
        resolve_weak(&sequence, types, sos, eos);
        resolve_brackets(&sequence, characters, &before_weak, types, sos, embedding);
        resolve_neutrals(&sequence, types, sos, eos, embedding);
    }
    for &index in &active {
        levels[index] += if levels[index] % 2 == 0 {
            match types[index] {
                BidiClass::R => 1,
                BidiClass::En | BidiClass::An => 2,
                _ => 0,
            }
        } else {
            u8::from(matches!(
                types[index],
                BidiClass::L | BidiClass::En | BidiClass::An
            ))
        };
    }
}

fn resolve_weak(sequence: &[usize], types: &mut [BidiClass], sos: BidiClass, eos: BidiClass) {
    use BidiClass::*;
    let mut previous = sos;
    for &index in sequence {
        if types[index] == Nsm {
            types[index] = if previous.isolate() || previous == Pdi {
                On
            } else {
                previous
            };
        }
        previous = types[index];
    }
    let mut strong = sos;
    for &index in sequence {
        if types[index] == En && strong == Al {
            types[index] = An;
        }
        if matches!(types[index], L | R | Al) {
            strong = types[index];
        }
    }
    for &index in sequence {
        if types[index] == Al {
            types[index] = R;
        }
    }
    for position in 1..sequence.len().saturating_sub(1) {
        let (left, middle, right) = (
            types[sequence[position - 1]],
            types[sequence[position]],
            types[sequence[position + 1]],
        );
        if middle == Es && left == En && right == En
            || middle == Cs && left == right && matches!(left, En | An)
        {
            types[sequence[position]] = left;
        }
    }
    let mut position = 0;
    while position < sequence.len() {
        if types[sequence[position]] != Et {
            position += 1;
            continue;
        }
        let start = position;
        while position < sequence.len() && types[sequence[position]] == Et {
            position += 1;
        }
        let left = start
            .checked_sub(1)
            .map_or(sos, |index| types[sequence[index]]);
        let right = sequence.get(position).map_or(eos, |index| types[*index]);
        if left == En || right == En {
            for &index in &sequence[start..position] {
                types[index] = En;
            }
        }
    }
    for &index in sequence {
        if matches!(types[index], Es | Et | Cs) {
            types[index] = On;
        }
    }
    strong = sos;
    for &index in sequence {
        if types[index] == En && strong == L {
            types[index] = L;
        }
        if matches!(types[index], L | R) {
            strong = types[index];
        }
    }
}

fn neutral_strong(class: BidiClass) -> Option<BidiClass> {
    match class {
        BidiClass::L => Some(BidiClass::L),
        BidiClass::R | BidiClass::En | BidiClass::An => Some(BidiClass::R),
        _ => None,
    }
}

fn resolve_brackets(
    sequence: &[usize],
    characters: &[char],
    original: &[BidiClass],
    types: &mut [BidiClass],
    sos: BidiClass,
    embedding: BidiClass,
) {
    let mut stack: Vec<(usize, u32)> = Vec::with_capacity(MAX_BRACKET_DEPTH);
    let mut pairs = Vec::new();
    for (position, &index) in sequence.iter().enumerate() {
        if types[index] != BidiClass::On {
            continue;
        }
        let Some((pair, open)) = bracket(characters[index]) else {
            continue;
        };
        if open {
            if stack.len() == MAX_BRACKET_DEPTH {
                pairs.clear();
                break;
            }
            stack.push((position, canonical_bracket(pair)));
        } else if let Some(slot) = stack
            .iter()
            .rposition(|entry| entry.1 == canonical_bracket(u32::from(characters[index])))
        {
            pairs.push((stack[slot].0, position));
            stack.truncate(slot);
        }
    }
    pairs.sort_unstable_by_key(|pair| pair.0);
    for (open, close) in pairs {
        let mut opposite = false;
        let mut found_embedding = false;
        for &index in &sequence[open + 1..close] {
            if let Some(strong) = neutral_strong(types[index]) {
                if strong == embedding {
                    found_embedding = true;
                    break;
                }
                opposite = true;
            }
        }
        let resolved = if found_embedding {
            Some(embedding)
        } else if opposite {
            Some(
                sequence[..open]
                    .iter()
                    .rev()
                    .find_map(|index| neutral_strong(types[*index]))
                    .unwrap_or(sos),
            )
        } else {
            None
        };
        if let Some(class) = resolved {
            for position in [open, close] {
                types[sequence[position]] = class;
                let mut next = position + 1;
                while next < sequence.len() && original[sequence[next]] == BidiClass::Nsm {
                    types[sequence[next]] = class;
                    next += 1;
                }
            }
        }
    }
}

fn resolve_neutrals(
    sequence: &[usize],
    types: &mut [BidiClass],
    sos: BidiClass,
    eos: BidiClass,
    embedding: BidiClass,
) {
    let mut position = 0;
    while position < sequence.len() {
        if !types[sequence[position]].neutral() {
            position += 1;
            continue;
        }
        let start = position;
        while position < sequence.len() && types[sequence[position]].neutral() {
            position += 1;
        }
        let left = start
            .checked_sub(1)
            .and_then(|index| neutral_strong(types[sequence[index]]))
            .unwrap_or(sos);
        let right = sequence
            .get(position)
            .and_then(|index| neutral_strong(types[*index]))
            .unwrap_or(eos);
        let resolved = if left == right { left } else { embedding };
        for &index in &sequence[start..position] {
            types[index] = resolved;
        }
    }
}

// Unicode16 normative property data.
#[rustfmt::skip]
const BIDI_CLASS_RANGES: &[(u32, u32, BidiClass)] = &[
    (0x0, 0x8, BidiClass::Bn),
    (0x9, 0x9, BidiClass::S),
    (0xA, 0xA, BidiClass::B),
    (0xB, 0xB, BidiClass::S),
    (0xC, 0xC, BidiClass::Ws),
    (0xD, 0xD, BidiClass::B),
    (0xE, 0x1B, BidiClass::Bn),
    (0x1C, 0x1E, BidiClass::B),
    (0x1F, 0x1F, BidiClass::S),
    (0x20, 0x20, BidiClass::Ws),
    (0x21, 0x22, BidiClass::On),
    (0x23, 0x25, BidiClass::Et),
    (0x26, 0x2A, BidiClass::On),
    (0x2B, 0x2B, BidiClass::Es),
    (0x2C, 0x2C, BidiClass::Cs),
    (0x2D, 0x2D, BidiClass::Es),
    (0x2E, 0x2F, BidiClass::Cs),
    (0x30, 0x39, BidiClass::En),
    (0x3A, 0x3A, BidiClass::Cs),
    (0x3B, 0x40, BidiClass::On),
    (0x5B, 0x60, BidiClass::On),
    (0x7B, 0x7E, BidiClass::On),
    (0x7F, 0x84, BidiClass::Bn),
    (0x85, 0x85, BidiClass::B),
    (0x86, 0x9F, BidiClass::Bn),
    (0xA0, 0xA0, BidiClass::Cs),
    (0xA1, 0xA1, BidiClass::On),
    (0xA2, 0xA5, BidiClass::Et),
    (0xA6, 0xA9, BidiClass::On),
    (0xAB, 0xAC, BidiClass::On),
    (0xAD, 0xAD, BidiClass::Bn),
    (0xAE, 0xAF, BidiClass::On),
    (0xB0, 0xB1, BidiClass::Et),
    (0xB2, 0xB3, BidiClass::En),
    (0xB4, 0xB4, BidiClass::On),
    (0xB6, 0xB8, BidiClass::On),
    (0xB9, 0xB9, BidiClass::En),
    (0xBB, 0xBF, BidiClass::On),
    (0xD7, 0xD7, BidiClass::On),
    (0xF7, 0xF7, BidiClass::On),
    (0x2B9, 0x2BA, BidiClass::On),
    (0x2C2, 0x2CF, BidiClass::On),
    (0x2D2, 0x2DF, BidiClass::On),
    (0x2E5, 0x2ED, BidiClass::On),
    (0x2EF, 0x2FF, BidiClass::On),
    (0x300, 0x36F, BidiClass::Nsm),
    (0x374, 0x375, BidiClass::On),
    (0x37E, 0x37E, BidiClass::On),
    (0x384, 0x385, BidiClass::On),
    (0x387, 0x387, BidiClass::On),
    (0x3F6, 0x3F6, BidiClass::On),
    (0x483, 0x489, BidiClass::Nsm),
    (0x58A, 0x58A, BidiClass::On),
    (0x58D, 0x58E, BidiClass::On),
    (0x58F, 0x58F, BidiClass::Et),
    (0x590, 0x590, BidiClass::R),
    (0x591, 0x5BD, BidiClass::Nsm),
    (0x5BE, 0x5BE, BidiClass::R),
    (0x5BF, 0x5BF, BidiClass::Nsm),
    (0x5C0, 0x5C0, BidiClass::R),
    (0x5C1, 0x5C2, BidiClass::Nsm),
    (0x5C3, 0x5C3, BidiClass::R),
    (0x5C4, 0x5C5, BidiClass::Nsm),
    (0x5C6, 0x5C6, BidiClass::R),
    (0x5C7, 0x5C7, BidiClass::Nsm),
    (0x5C8, 0x5FF, BidiClass::R),
    (0x600, 0x605, BidiClass::An),
    (0x606, 0x607, BidiClass::On),
    (0x608, 0x608, BidiClass::Al),
    (0x609, 0x60A, BidiClass::Et),
    (0x60B, 0x60B, BidiClass::Al),
    (0x60C, 0x60C, BidiClass::Cs),
    (0x60D, 0x60D, BidiClass::Al),
    (0x60E, 0x60F, BidiClass::On),
    (0x610, 0x61A, BidiClass::Nsm),
    (0x61B, 0x64A, BidiClass::Al),
    (0x64B, 0x65F, BidiClass::Nsm),
    (0x660, 0x669, BidiClass::An),
    (0x66A, 0x66A, BidiClass::Et),
    (0x66B, 0x66C, BidiClass::An),
    (0x66D, 0x66F, BidiClass::Al),
    (0x670, 0x670, BidiClass::Nsm),
    (0x671, 0x6D5, BidiClass::Al),
    (0x6D6, 0x6DC, BidiClass::Nsm),
    (0x6DD, 0x6DD, BidiClass::An),
    (0x6DE, 0x6DE, BidiClass::On),
    (0x6DF, 0x6E4, BidiClass::Nsm),
    (0x6E5, 0x6E6, BidiClass::Al),
    (0x6E7, 0x6E8, BidiClass::Nsm),
    (0x6E9, 0x6E9, BidiClass::On),
    (0x6EA, 0x6ED, BidiClass::Nsm),
    (0x6EE, 0x6EF, BidiClass::Al),
    (0x6F0, 0x6F9, BidiClass::En),
    (0x6FA, 0x710, BidiClass::Al),
    (0x711, 0x711, BidiClass::Nsm),
    (0x712, 0x72F, BidiClass::Al),
    (0x730, 0x74A, BidiClass::Nsm),
    (0x74B, 0x7A5, BidiClass::Al),
    (0x7A6, 0x7B0, BidiClass::Nsm),
    (0x7B1, 0x7BF, BidiClass::Al),
    (0x7C0, 0x7EA, BidiClass::R),
    (0x7EB, 0x7F3, BidiClass::Nsm),
    (0x7F4, 0x7F5, BidiClass::R),
    (0x7F6, 0x7F9, BidiClass::On),
    (0x7FA, 0x7FC, BidiClass::R),
    (0x7FD, 0x7FD, BidiClass::Nsm),
    (0x7FE, 0x815, BidiClass::R),
    (0x816, 0x819, BidiClass::Nsm),
    (0x81A, 0x81A, BidiClass::R),
    (0x81B, 0x823, BidiClass::Nsm),
    (0x824, 0x824, BidiClass::R),
    (0x825, 0x827, BidiClass::Nsm),
    (0x828, 0x828, BidiClass::R),
    (0x829, 0x82D, BidiClass::Nsm),
    (0x82E, 0x858, BidiClass::R),
    (0x859, 0x85B, BidiClass::Nsm),
    (0x85C, 0x85F, BidiClass::R),
    (0x860, 0x88F, BidiClass::Al),
    (0x890, 0x891, BidiClass::An),
    (0x892, 0x896, BidiClass::Al),
    (0x897, 0x89F, BidiClass::Nsm),
    (0x8A0, 0x8C9, BidiClass::Al),
    (0x8CA, 0x8E1, BidiClass::Nsm),
    (0x8E2, 0x8E2, BidiClass::An),
    (0x8E3, 0x902, BidiClass::Nsm),
    (0x93A, 0x93A, BidiClass::Nsm),
    (0x93C, 0x93C, BidiClass::Nsm),
    (0x941, 0x948, BidiClass::Nsm),
    (0x94D, 0x94D, BidiClass::Nsm),
    (0x951, 0x957, BidiClass::Nsm),
    (0x962, 0x963, BidiClass::Nsm),
    (0x981, 0x981, BidiClass::Nsm),
    (0x9BC, 0x9BC, BidiClass::Nsm),
    (0x9C1, 0x9C4, BidiClass::Nsm),
    (0x9CD, 0x9CD, BidiClass::Nsm),
    (0x9E2, 0x9E3, BidiClass::Nsm),
    (0x9F2, 0x9F3, BidiClass::Et),
    (0x9FB, 0x9FB, BidiClass::Et),
    (0x9FE, 0x9FE, BidiClass::Nsm),
    (0xA01, 0xA02, BidiClass::Nsm),
    (0xA3C, 0xA3C, BidiClass::Nsm),
    (0xA41, 0xA42, BidiClass::Nsm),
    (0xA47, 0xA48, BidiClass::Nsm),
    (0xA4B, 0xA4D, BidiClass::Nsm),
    (0xA51, 0xA51, BidiClass::Nsm),
    (0xA70, 0xA71, BidiClass::Nsm),
    (0xA75, 0xA75, BidiClass::Nsm),
    (0xA81, 0xA82, BidiClass::Nsm),
    (0xABC, 0xABC, BidiClass::Nsm),
    (0xAC1, 0xAC5, BidiClass::Nsm),
    (0xAC7, 0xAC8, BidiClass::Nsm),
    (0xACD, 0xACD, BidiClass::Nsm),
    (0xAE2, 0xAE3, BidiClass::Nsm),
    (0xAF1, 0xAF1, BidiClass::Et),
    (0xAFA, 0xAFF, BidiClass::Nsm),
    (0xB01, 0xB01, BidiClass::Nsm),
    (0xB3C, 0xB3C, BidiClass::Nsm),
    (0xB3F, 0xB3F, BidiClass::Nsm),
    (0xB41, 0xB44, BidiClass::Nsm),
    (0xB4D, 0xB4D, BidiClass::Nsm),
    (0xB55, 0xB56, BidiClass::Nsm),
    (0xB62, 0xB63, BidiClass::Nsm),
    (0xB82, 0xB82, BidiClass::Nsm),
    (0xBC0, 0xBC0, BidiClass::Nsm),
    (0xBCD, 0xBCD, BidiClass::Nsm),
    (0xBF3, 0xBF8, BidiClass::On),
    (0xBF9, 0xBF9, BidiClass::Et),
    (0xBFA, 0xBFA, BidiClass::On),
    (0xC00, 0xC00, BidiClass::Nsm),
    (0xC04, 0xC04, BidiClass::Nsm),
    (0xC3C, 0xC3C, BidiClass::Nsm),
    (0xC3E, 0xC40, BidiClass::Nsm),
    (0xC46, 0xC48, BidiClass::Nsm),
    (0xC4A, 0xC4D, BidiClass::Nsm),
    (0xC55, 0xC56, BidiClass::Nsm),
    (0xC62, 0xC63, BidiClass::Nsm),
    (0xC78, 0xC7E, BidiClass::On),
    (0xC81, 0xC81, BidiClass::Nsm),
    (0xCBC, 0xCBC, BidiClass::Nsm),
    (0xCCC, 0xCCD, BidiClass::Nsm),
    (0xCE2, 0xCE3, BidiClass::Nsm),
    (0xD00, 0xD01, BidiClass::Nsm),
    (0xD3B, 0xD3C, BidiClass::Nsm),
    (0xD41, 0xD44, BidiClass::Nsm),
    (0xD4D, 0xD4D, BidiClass::Nsm),
    (0xD62, 0xD63, BidiClass::Nsm),
    (0xD81, 0xD81, BidiClass::Nsm),
    (0xDCA, 0xDCA, BidiClass::Nsm),
    (0xDD2, 0xDD4, BidiClass::Nsm),
    (0xDD6, 0xDD6, BidiClass::Nsm),
    (0xE31, 0xE31, BidiClass::Nsm),
    (0xE34, 0xE3A, BidiClass::Nsm),
    (0xE3F, 0xE3F, BidiClass::Et),
    (0xE47, 0xE4E, BidiClass::Nsm),
    (0xEB1, 0xEB1, BidiClass::Nsm),
    (0xEB4, 0xEBC, BidiClass::Nsm),
    (0xEC8, 0xECE, BidiClass::Nsm),
    (0xF18, 0xF19, BidiClass::Nsm),
    (0xF35, 0xF35, BidiClass::Nsm),
    (0xF37, 0xF37, BidiClass::Nsm),
    (0xF39, 0xF39, BidiClass::Nsm),
    (0xF3A, 0xF3D, BidiClass::On),
    (0xF71, 0xF7E, BidiClass::Nsm),
    (0xF80, 0xF84, BidiClass::Nsm),
    (0xF86, 0xF87, BidiClass::Nsm),
    (0xF8D, 0xF97, BidiClass::Nsm),
    (0xF99, 0xFBC, BidiClass::Nsm),
    (0xFC6, 0xFC6, BidiClass::Nsm),
    (0x102D, 0x1030, BidiClass::Nsm),
    (0x1032, 0x1037, BidiClass::Nsm),
    (0x1039, 0x103A, BidiClass::Nsm),
    (0x103D, 0x103E, BidiClass::Nsm),
    (0x1058, 0x1059, BidiClass::Nsm),
    (0x105E, 0x1060, BidiClass::Nsm),
    (0x1071, 0x1074, BidiClass::Nsm),
    (0x1082, 0x1082, BidiClass::Nsm),
    (0x1085, 0x1086, BidiClass::Nsm),
    (0x108D, 0x108D, BidiClass::Nsm),
    (0x109D, 0x109D, BidiClass::Nsm),
    (0x135D, 0x135F, BidiClass::Nsm),
    (0x1390, 0x1399, BidiClass::On),
    (0x1400, 0x1400, BidiClass::On),
    (0x1680, 0x1680, BidiClass::Ws),
    (0x169B, 0x169C, BidiClass::On),
    (0x1712, 0x1714, BidiClass::Nsm),
    (0x1732, 0x1733, BidiClass::Nsm),
    (0x1752, 0x1753, BidiClass::Nsm),
    (0x1772, 0x1773, BidiClass::Nsm),
    (0x17B4, 0x17B5, BidiClass::Nsm),
    (0x17B7, 0x17BD, BidiClass::Nsm),
    (0x17C6, 0x17C6, BidiClass::Nsm),
    (0x17C9, 0x17D3, BidiClass::Nsm),
    (0x17DB, 0x17DB, BidiClass::Et),
    (0x17DD, 0x17DD, BidiClass::Nsm),
    (0x17F0, 0x17F9, BidiClass::On),
    (0x1800, 0x180A, BidiClass::On),
    (0x180B, 0x180D, BidiClass::Nsm),
    (0x180E, 0x180E, BidiClass::Bn),
    (0x180F, 0x180F, BidiClass::Nsm),
    (0x1885, 0x1886, BidiClass::Nsm),
    (0x18A9, 0x18A9, BidiClass::Nsm),
    (0x1920, 0x1922, BidiClass::Nsm),
    (0x1927, 0x1928, BidiClass::Nsm),
    (0x1932, 0x1932, BidiClass::Nsm),
    (0x1939, 0x193B, BidiClass::Nsm),
    (0x1940, 0x1940, BidiClass::On),
    (0x1944, 0x1945, BidiClass::On),
    (0x19DE, 0x19FF, BidiClass::On),
    (0x1A17, 0x1A18, BidiClass::Nsm),
    (0x1A1B, 0x1A1B, BidiClass::Nsm),
    (0x1A56, 0x1A56, BidiClass::Nsm),
    (0x1A58, 0x1A5E, BidiClass::Nsm),
    (0x1A60, 0x1A60, BidiClass::Nsm),
    (0x1A62, 0x1A62, BidiClass::Nsm),
    (0x1A65, 0x1A6C, BidiClass::Nsm),
    (0x1A73, 0x1A7C, BidiClass::Nsm),
    (0x1A7F, 0x1A7F, BidiClass::Nsm),
    (0x1AB0, 0x1ACE, BidiClass::Nsm),
    (0x1B00, 0x1B03, BidiClass::Nsm),
    (0x1B34, 0x1B34, BidiClass::Nsm),
    (0x1B36, 0x1B3A, BidiClass::Nsm),
    (0x1B3C, 0x1B3C, BidiClass::Nsm),
    (0x1B42, 0x1B42, BidiClass::Nsm),
    (0x1B6B, 0x1B73, BidiClass::Nsm),
    (0x1B80, 0x1B81, BidiClass::Nsm),
    (0x1BA2, 0x1BA5, BidiClass::Nsm),
    (0x1BA8, 0x1BA9, BidiClass::Nsm),
    (0x1BAB, 0x1BAD, BidiClass::Nsm),
    (0x1BE6, 0x1BE6, BidiClass::Nsm),
    (0x1BE8, 0x1BE9, BidiClass::Nsm),
    (0x1BED, 0x1BED, BidiClass::Nsm),
    (0x1BEF, 0x1BF1, BidiClass::Nsm),
    (0x1C2C, 0x1C33, BidiClass::Nsm),
    (0x1C36, 0x1C37, BidiClass::Nsm),
    (0x1CD0, 0x1CD2, BidiClass::Nsm),
    (0x1CD4, 0x1CE0, BidiClass::Nsm),
    (0x1CE2, 0x1CE8, BidiClass::Nsm),
    (0x1CED, 0x1CED, BidiClass::Nsm),
    (0x1CF4, 0x1CF4, BidiClass::Nsm),
    (0x1CF8, 0x1CF9, BidiClass::Nsm),
    (0x1DC0, 0x1DFF, BidiClass::Nsm),
    (0x1FBD, 0x1FBD, BidiClass::On),
    (0x1FBF, 0x1FC1, BidiClass::On),
    (0x1FCD, 0x1FCF, BidiClass::On),
    (0x1FDD, 0x1FDF, BidiClass::On),
    (0x1FED, 0x1FEF, BidiClass::On),
    (0x1FFD, 0x1FFE, BidiClass::On),
    (0x2000, 0x200A, BidiClass::Ws),
    (0x200B, 0x200D, BidiClass::Bn),
    (0x200F, 0x200F, BidiClass::R),
    (0x2010, 0x2027, BidiClass::On),
    (0x2028, 0x2028, BidiClass::Ws),
    (0x2029, 0x2029, BidiClass::B),
    (0x202A, 0x202A, BidiClass::Lre),
    (0x202B, 0x202B, BidiClass::Rle),
    (0x202C, 0x202C, BidiClass::Pdf),
    (0x202D, 0x202D, BidiClass::Lro),
    (0x202E, 0x202E, BidiClass::Rlo),
    (0x202F, 0x202F, BidiClass::Cs),
    (0x2030, 0x2034, BidiClass::Et),
    (0x2035, 0x2043, BidiClass::On),
    (0x2044, 0x2044, BidiClass::Cs),
    (0x2045, 0x205E, BidiClass::On),
    (0x205F, 0x205F, BidiClass::Ws),
    (0x2060, 0x2065, BidiClass::Bn),
    (0x2066, 0x2066, BidiClass::Lri),
    (0x2067, 0x2067, BidiClass::Rli),
    (0x2068, 0x2068, BidiClass::Fsi),
    (0x2069, 0x2069, BidiClass::Pdi),
    (0x206A, 0x206F, BidiClass::Bn),
    (0x2070, 0x2070, BidiClass::En),
    (0x2074, 0x2079, BidiClass::En),
    (0x207A, 0x207B, BidiClass::Es),
    (0x207C, 0x207E, BidiClass::On),
    (0x2080, 0x2089, BidiClass::En),
    (0x208A, 0x208B, BidiClass::Es),
    (0x208C, 0x208E, BidiClass::On),
    (0x20A0, 0x20CF, BidiClass::Et),
    (0x20D0, 0x20F0, BidiClass::Nsm),
    (0x2100, 0x2101, BidiClass::On),
    (0x2103, 0x2106, BidiClass::On),
    (0x2108, 0x2109, BidiClass::On),
    (0x2114, 0x2114, BidiClass::On),
    (0x2116, 0x2118, BidiClass::On),
    (0x211E, 0x2123, BidiClass::On),
    (0x2125, 0x2125, BidiClass::On),
    (0x2127, 0x2127, BidiClass::On),
    (0x2129, 0x2129, BidiClass::On),
    (0x212E, 0x212E, BidiClass::Et),
    (0x213A, 0x213B, BidiClass::On),
    (0x2140, 0x2144, BidiClass::On),
    (0x214A, 0x214D, BidiClass::On),
    (0x2150, 0x215F, BidiClass::On),
    (0x2189, 0x218B, BidiClass::On),
    (0x2190, 0x2211, BidiClass::On),
    (0x2212, 0x2212, BidiClass::Es),
    (0x2213, 0x2213, BidiClass::Et),
    (0x2214, 0x2335, BidiClass::On),
    (0x237B, 0x2394, BidiClass::On),
    (0x2396, 0x2429, BidiClass::On),
    (0x2440, 0x244A, BidiClass::On),
    (0x2460, 0x2487, BidiClass::On),
    (0x2488, 0x249B, BidiClass::En),
    (0x24EA, 0x26AB, BidiClass::On),
    (0x26AD, 0x27FF, BidiClass::On),
    (0x2900, 0x2B73, BidiClass::On),
    (0x2B76, 0x2B95, BidiClass::On),
    (0x2B97, 0x2BFF, BidiClass::On),
    (0x2CE5, 0x2CEA, BidiClass::On),
    (0x2CEF, 0x2CF1, BidiClass::Nsm),
    (0x2CF9, 0x2CFF, BidiClass::On),
    (0x2D7F, 0x2D7F, BidiClass::Nsm),
    (0x2DE0, 0x2DFF, BidiClass::Nsm),
    (0x2E00, 0x2E5D, BidiClass::On),
    (0x2E80, 0x2E99, BidiClass::On),
    (0x2E9B, 0x2EF3, BidiClass::On),
    (0x2F00, 0x2FD5, BidiClass::On),
    (0x2FF0, 0x2FFF, BidiClass::On),
    (0x3000, 0x3000, BidiClass::Ws),
    (0x3001, 0x3004, BidiClass::On),
    (0x3008, 0x3020, BidiClass::On),
    (0x302A, 0x302D, BidiClass::Nsm),
    (0x3030, 0x3030, BidiClass::On),
    (0x3036, 0x3037, BidiClass::On),
    (0x303D, 0x303F, BidiClass::On),
    (0x3099, 0x309A, BidiClass::Nsm),
    (0x309B, 0x309C, BidiClass::On),
    (0x30A0, 0x30A0, BidiClass::On),
    (0x30FB, 0x30FB, BidiClass::On),
    (0x31C0, 0x31E5, BidiClass::On),
    (0x31EF, 0x31EF, BidiClass::On),
    (0x321D, 0x321E, BidiClass::On),
    (0x3250, 0x325F, BidiClass::On),
    (0x327C, 0x327E, BidiClass::On),
    (0x32B1, 0x32BF, BidiClass::On),
    (0x32CC, 0x32CF, BidiClass::On),
    (0x3377, 0x337A, BidiClass::On),
    (0x33DE, 0x33DF, BidiClass::On),
    (0x33FF, 0x33FF, BidiClass::On),
    (0x4DC0, 0x4DFF, BidiClass::On),
    (0xA490, 0xA4C6, BidiClass::On),
    (0xA60D, 0xA60F, BidiClass::On),
    (0xA66F, 0xA672, BidiClass::Nsm),
    (0xA673, 0xA673, BidiClass::On),
    (0xA674, 0xA67D, BidiClass::Nsm),
    (0xA67E, 0xA67F, BidiClass::On),
    (0xA69E, 0xA69F, BidiClass::Nsm),
    (0xA6F0, 0xA6F1, BidiClass::Nsm),
    (0xA700, 0xA721, BidiClass::On),
    (0xA788, 0xA788, BidiClass::On),
    (0xA802, 0xA802, BidiClass::Nsm),
    (0xA806, 0xA806, BidiClass::Nsm),
    (0xA80B, 0xA80B, BidiClass::Nsm),
    (0xA825, 0xA826, BidiClass::Nsm),
    (0xA828, 0xA82B, BidiClass::On),
    (0xA82C, 0xA82C, BidiClass::Nsm),
    (0xA838, 0xA839, BidiClass::Et),
    (0xA874, 0xA877, BidiClass::On),
    (0xA8C4, 0xA8C5, BidiClass::Nsm),
    (0xA8E0, 0xA8F1, BidiClass::Nsm),
    (0xA8FF, 0xA8FF, BidiClass::Nsm),
    (0xA926, 0xA92D, BidiClass::Nsm),
    (0xA947, 0xA951, BidiClass::Nsm),
    (0xA980, 0xA982, BidiClass::Nsm),
    (0xA9B3, 0xA9B3, BidiClass::Nsm),
    (0xA9B6, 0xA9B9, BidiClass::Nsm),
    (0xA9BC, 0xA9BD, BidiClass::Nsm),
    (0xA9E5, 0xA9E5, BidiClass::Nsm),
    (0xAA29, 0xAA2E, BidiClass::Nsm),
    (0xAA31, 0xAA32, BidiClass::Nsm),
    (0xAA35, 0xAA36, BidiClass::Nsm),
    (0xAA43, 0xAA43, BidiClass::Nsm),
    (0xAA4C, 0xAA4C, BidiClass::Nsm),
    (0xAA7C, 0xAA7C, BidiClass::Nsm),
    (0xAAB0, 0xAAB0, BidiClass::Nsm),
    (0xAAB2, 0xAAB4, BidiClass::Nsm),
    (0xAAB7, 0xAAB8, BidiClass::Nsm),
    (0xAABE, 0xAABF, BidiClass::Nsm),
    (0xAAC1, 0xAAC1, BidiClass::Nsm),
    (0xAAEC, 0xAAED, BidiClass::Nsm),
    (0xAAF6, 0xAAF6, BidiClass::Nsm),
    (0xAB6A, 0xAB6B, BidiClass::On),
    (0xABE5, 0xABE5, BidiClass::Nsm),
    (0xABE8, 0xABE8, BidiClass::Nsm),
    (0xABED, 0xABED, BidiClass::Nsm),
    (0xFB1D, 0xFB1D, BidiClass::R),
    (0xFB1E, 0xFB1E, BidiClass::Nsm),
    (0xFB1F, 0xFB28, BidiClass::R),
    (0xFB29, 0xFB29, BidiClass::Es),
    (0xFB2A, 0xFB4F, BidiClass::R),
    (0xFB50, 0xFD3D, BidiClass::Al),
    (0xFD3E, 0xFD4F, BidiClass::On),
    (0xFD50, 0xFDCE, BidiClass::Al),
    (0xFDCF, 0xFDCF, BidiClass::On),
    (0xFDD0, 0xFDEF, BidiClass::Bn),
    (0xFDF0, 0xFDFC, BidiClass::Al),
    (0xFDFD, 0xFDFF, BidiClass::On),
    (0xFE00, 0xFE0F, BidiClass::Nsm),
    (0xFE10, 0xFE19, BidiClass::On),
    (0xFE20, 0xFE2F, BidiClass::Nsm),
    (0xFE30, 0xFE4F, BidiClass::On),
    (0xFE50, 0xFE50, BidiClass::Cs),
    (0xFE51, 0xFE51, BidiClass::On),
    (0xFE52, 0xFE52, BidiClass::Cs),
    (0xFE54, 0xFE54, BidiClass::On),
    (0xFE55, 0xFE55, BidiClass::Cs),
    (0xFE56, 0xFE5E, BidiClass::On),
    (0xFE5F, 0xFE5F, BidiClass::Et),
    (0xFE60, 0xFE61, BidiClass::On),
    (0xFE62, 0xFE63, BidiClass::Es),
    (0xFE64, 0xFE66, BidiClass::On),
    (0xFE68, 0xFE68, BidiClass::On),
    (0xFE69, 0xFE6A, BidiClass::Et),
    (0xFE6B, 0xFE6B, BidiClass::On),
    (0xFE70, 0xFEFE, BidiClass::Al),
    (0xFEFF, 0xFEFF, BidiClass::Bn),
    (0xFF01, 0xFF02, BidiClass::On),
    (0xFF03, 0xFF05, BidiClass::Et),
    (0xFF06, 0xFF0A, BidiClass::On),
    (0xFF0B, 0xFF0B, BidiClass::Es),
    (0xFF0C, 0xFF0C, BidiClass::Cs),
    (0xFF0D, 0xFF0D, BidiClass::Es),
    (0xFF0E, 0xFF0F, BidiClass::Cs),
    (0xFF10, 0xFF19, BidiClass::En),
    (0xFF1A, 0xFF1A, BidiClass::Cs),
    (0xFF1B, 0xFF20, BidiClass::On),
    (0xFF3B, 0xFF40, BidiClass::On),
    (0xFF5B, 0xFF65, BidiClass::On),
    (0xFFE0, 0xFFE1, BidiClass::Et),
    (0xFFE2, 0xFFE4, BidiClass::On),
    (0xFFE5, 0xFFE6, BidiClass::Et),
    (0xFFE8, 0xFFEE, BidiClass::On),
    (0xFFF0, 0xFFF8, BidiClass::Bn),
    (0xFFF9, 0xFFFD, BidiClass::On),
    (0xFFFE, 0xFFFF, BidiClass::Bn),
    (0x10101, 0x10101, BidiClass::On),
    (0x10140, 0x1018C, BidiClass::On),
    (0x10190, 0x1019C, BidiClass::On),
    (0x101A0, 0x101A0, BidiClass::On),
    (0x101FD, 0x101FD, BidiClass::Nsm),
    (0x102E0, 0x102E0, BidiClass::Nsm),
    (0x102E1, 0x102FB, BidiClass::En),
    (0x10376, 0x1037A, BidiClass::Nsm),
    (0x10800, 0x1091E, BidiClass::R),
    (0x1091F, 0x1091F, BidiClass::On),
    (0x10920, 0x10A00, BidiClass::R),
    (0x10A01, 0x10A03, BidiClass::Nsm),
    (0x10A04, 0x10A04, BidiClass::R),
    (0x10A05, 0x10A06, BidiClass::Nsm),
    (0x10A07, 0x10A0B, BidiClass::R),
    (0x10A0C, 0x10A0F, BidiClass::Nsm),
    (0x10A10, 0x10A37, BidiClass::R),
    (0x10A38, 0x10A3A, BidiClass::Nsm),
    (0x10A3B, 0x10A3E, BidiClass::R),
    (0x10A3F, 0x10A3F, BidiClass::Nsm),
    (0x10A40, 0x10AE4, BidiClass::R),
    (0x10AE5, 0x10AE6, BidiClass::Nsm),
    (0x10AE7, 0x10B38, BidiClass::R),
    (0x10B39, 0x10B3F, BidiClass::On),
    (0x10B40, 0x10CFF, BidiClass::R),
    (0x10D00, 0x10D23, BidiClass::Al),
    (0x10D24, 0x10D27, BidiClass::Nsm),
    (0x10D28, 0x10D2F, BidiClass::Al),
    (0x10D30, 0x10D39, BidiClass::An),
    (0x10D3A, 0x10D3F, BidiClass::Al),
    (0x10D40, 0x10D49, BidiClass::An),
    (0x10D4A, 0x10D68, BidiClass::R),
    (0x10D69, 0x10D6D, BidiClass::Nsm),
    (0x10D6E, 0x10D6E, BidiClass::On),
    (0x10D6F, 0x10E5F, BidiClass::R),
    (0x10E60, 0x10E7E, BidiClass::An),
    (0x10E7F, 0x10EAA, BidiClass::R),
    (0x10EAB, 0x10EAC, BidiClass::Nsm),
    (0x10EAD, 0x10EBF, BidiClass::R),
    (0x10EC0, 0x10EFB, BidiClass::Al),
    (0x10EFC, 0x10EFF, BidiClass::Nsm),
    (0x10F00, 0x10F2F, BidiClass::R),
    (0x10F30, 0x10F45, BidiClass::Al),
    (0x10F46, 0x10F50, BidiClass::Nsm),
    (0x10F51, 0x10F6F, BidiClass::Al),
    (0x10F70, 0x10F81, BidiClass::R),
    (0x10F82, 0x10F85, BidiClass::Nsm),
    (0x10F86, 0x10FFF, BidiClass::R),
    (0x11001, 0x11001, BidiClass::Nsm),
    (0x11038, 0x11046, BidiClass::Nsm),
    (0x11052, 0x11065, BidiClass::On),
    (0x11070, 0x11070, BidiClass::Nsm),
    (0x11073, 0x11074, BidiClass::Nsm),
    (0x1107F, 0x11081, BidiClass::Nsm),
    (0x110B3, 0x110B6, BidiClass::Nsm),
    (0x110B9, 0x110BA, BidiClass::Nsm),
    (0x110C2, 0x110C2, BidiClass::Nsm),
    (0x11100, 0x11102, BidiClass::Nsm),
    (0x11127, 0x1112B, BidiClass::Nsm),
    (0x1112D, 0x11134, BidiClass::Nsm),
    (0x11173, 0x11173, BidiClass::Nsm),
    (0x11180, 0x11181, BidiClass::Nsm),
    (0x111B6, 0x111BE, BidiClass::Nsm),
    (0x111C9, 0x111CC, BidiClass::Nsm),
    (0x111CF, 0x111CF, BidiClass::Nsm),
    (0x1122F, 0x11231, BidiClass::Nsm),
    (0x11234, 0x11234, BidiClass::Nsm),
    (0x11236, 0x11237, BidiClass::Nsm),
    (0x1123E, 0x1123E, BidiClass::Nsm),
    (0x11241, 0x11241, BidiClass::Nsm),
    (0x112DF, 0x112DF, BidiClass::Nsm),
    (0x112E3, 0x112EA, BidiClass::Nsm),
    (0x11300, 0x11301, BidiClass::Nsm),
    (0x1133B, 0x1133C, BidiClass::Nsm),
    (0x11340, 0x11340, BidiClass::Nsm),
    (0x11366, 0x1136C, BidiClass::Nsm),
    (0x11370, 0x11374, BidiClass::Nsm),
    (0x113BB, 0x113C0, BidiClass::Nsm),
    (0x113CE, 0x113CE, BidiClass::Nsm),
    (0x113D0, 0x113D0, BidiClass::Nsm),
    (0x113D2, 0x113D2, BidiClass::Nsm),
    (0x113E1, 0x113E2, BidiClass::Nsm),
    (0x11438, 0x1143F, BidiClass::Nsm),
    (0x11442, 0x11444, BidiClass::Nsm),
    (0x11446, 0x11446, BidiClass::Nsm),
    (0x1145E, 0x1145E, BidiClass::Nsm),
    (0x114B3, 0x114B8, BidiClass::Nsm),
    (0x114BA, 0x114BA, BidiClass::Nsm),
    (0x114BF, 0x114C0, BidiClass::Nsm),
    (0x114C2, 0x114C3, BidiClass::Nsm),
    (0x115B2, 0x115B5, BidiClass::Nsm),
    (0x115BC, 0x115BD, BidiClass::Nsm),
    (0x115BF, 0x115C0, BidiClass::Nsm),
    (0x115DC, 0x115DD, BidiClass::Nsm),
    (0x11633, 0x1163A, BidiClass::Nsm),
    (0x1163D, 0x1163D, BidiClass::Nsm),
    (0x1163F, 0x11640, BidiClass::Nsm),
    (0x11660, 0x1166C, BidiClass::On),
    (0x116AB, 0x116AB, BidiClass::Nsm),
    (0x116AD, 0x116AD, BidiClass::Nsm),
    (0x116B0, 0x116B5, BidiClass::Nsm),
    (0x116B7, 0x116B7, BidiClass::Nsm),
    (0x1171D, 0x1171D, BidiClass::Nsm),
    (0x1171F, 0x1171F, BidiClass::Nsm),
    (0x11722, 0x11725, BidiClass::Nsm),
    (0x11727, 0x1172B, BidiClass::Nsm),
    (0x1182F, 0x11837, BidiClass::Nsm),
    (0x11839, 0x1183A, BidiClass::Nsm),
    (0x1193B, 0x1193C, BidiClass::Nsm),
    (0x1193E, 0x1193E, BidiClass::Nsm),
    (0x11943, 0x11943, BidiClass::Nsm),
    (0x119D4, 0x119D7, BidiClass::Nsm),
    (0x119DA, 0x119DB, BidiClass::Nsm),
    (0x119E0, 0x119E0, BidiClass::Nsm),
    (0x11A01, 0x11A06, BidiClass::Nsm),
    (0x11A09, 0x11A0A, BidiClass::Nsm),
    (0x11A33, 0x11A38, BidiClass::Nsm),
    (0x11A3B, 0x11A3E, BidiClass::Nsm),
    (0x11A47, 0x11A47, BidiClass::Nsm),
    (0x11A51, 0x11A56, BidiClass::Nsm),
    (0x11A59, 0x11A5B, BidiClass::Nsm),
    (0x11A8A, 0x11A96, BidiClass::Nsm),
    (0x11A98, 0x11A99, BidiClass::Nsm),
    (0x11C30, 0x11C36, BidiClass::Nsm),
    (0x11C38, 0x11C3D, BidiClass::Nsm),
    (0x11C92, 0x11CA7, BidiClass::Nsm),
    (0x11CAA, 0x11CB0, BidiClass::Nsm),
    (0x11CB2, 0x11CB3, BidiClass::Nsm),
    (0x11CB5, 0x11CB6, BidiClass::Nsm),
    (0x11D31, 0x11D36, BidiClass::Nsm),
    (0x11D3A, 0x11D3A, BidiClass::Nsm),
    (0x11D3C, 0x11D3D, BidiClass::Nsm),
    (0x11D3F, 0x11D45, BidiClass::Nsm),
    (0x11D47, 0x11D47, BidiClass::Nsm),
    (0x11D90, 0x11D91, BidiClass::Nsm),
    (0x11D95, 0x11D95, BidiClass::Nsm),
    (0x11D97, 0x11D97, BidiClass::Nsm),
    (0x11EF3, 0x11EF4, BidiClass::Nsm),
    (0x11F00, 0x11F01, BidiClass::Nsm),
    (0x11F36, 0x11F3A, BidiClass::Nsm),
    (0x11F40, 0x11F40, BidiClass::Nsm),
    (0x11F42, 0x11F42, BidiClass::Nsm),
    (0x11F5A, 0x11F5A, BidiClass::Nsm),
    (0x11FD5, 0x11FDC, BidiClass::On),
    (0x11FDD, 0x11FE0, BidiClass::Et),
    (0x11FE1, 0x11FF1, BidiClass::On),
    (0x13440, 0x13440, BidiClass::Nsm),
    (0x13447, 0x13455, BidiClass::Nsm),
    (0x1611E, 0x16129, BidiClass::Nsm),
    (0x1612D, 0x1612F, BidiClass::Nsm),
    (0x16AF0, 0x16AF4, BidiClass::Nsm),
    (0x16B30, 0x16B36, BidiClass::Nsm),
    (0x16F4F, 0x16F4F, BidiClass::Nsm),
    (0x16F8F, 0x16F92, BidiClass::Nsm),
    (0x16FE2, 0x16FE2, BidiClass::On),
    (0x16FE4, 0x16FE4, BidiClass::Nsm),
    (0x1BC9D, 0x1BC9E, BidiClass::Nsm),
    (0x1BCA0, 0x1BCA3, BidiClass::Bn),
    (0x1CC00, 0x1CCD5, BidiClass::On),
    (0x1CCF0, 0x1CCF9, BidiClass::En),
    (0x1CD00, 0x1CEB3, BidiClass::On),
    (0x1CF00, 0x1CF2D, BidiClass::Nsm),
    (0x1CF30, 0x1CF46, BidiClass::Nsm),
    (0x1D167, 0x1D169, BidiClass::Nsm),
    (0x1D173, 0x1D17A, BidiClass::Bn),
    (0x1D17B, 0x1D182, BidiClass::Nsm),
    (0x1D185, 0x1D18B, BidiClass::Nsm),
    (0x1D1AA, 0x1D1AD, BidiClass::Nsm),
    (0x1D1E9, 0x1D1EA, BidiClass::On),
    (0x1D200, 0x1D241, BidiClass::On),
    (0x1D242, 0x1D244, BidiClass::Nsm),
    (0x1D245, 0x1D245, BidiClass::On),
    (0x1D300, 0x1D356, BidiClass::On),
    (0x1D6C1, 0x1D6C1, BidiClass::On),
    (0x1D6DB, 0x1D6DB, BidiClass::On),
    (0x1D6FB, 0x1D6FB, BidiClass::On),
    (0x1D715, 0x1D715, BidiClass::On),
    (0x1D735, 0x1D735, BidiClass::On),
    (0x1D74F, 0x1D74F, BidiClass::On),
    (0x1D76F, 0x1D76F, BidiClass::On),
    (0x1D789, 0x1D789, BidiClass::On),
    (0x1D7A9, 0x1D7A9, BidiClass::On),
    (0x1D7C3, 0x1D7C3, BidiClass::On),
    (0x1D7CE, 0x1D7FF, BidiClass::En),
    (0x1DA00, 0x1DA36, BidiClass::Nsm),
    (0x1DA3B, 0x1DA6C, BidiClass::Nsm),
    (0x1DA75, 0x1DA75, BidiClass::Nsm),
    (0x1DA84, 0x1DA84, BidiClass::Nsm),
    (0x1DA9B, 0x1DA9F, BidiClass::Nsm),
    (0x1DAA1, 0x1DAAF, BidiClass::Nsm),
    (0x1E000, 0x1E006, BidiClass::Nsm),
    (0x1E008, 0x1E018, BidiClass::Nsm),
    (0x1E01B, 0x1E021, BidiClass::Nsm),
    (0x1E023, 0x1E024, BidiClass::Nsm),
    (0x1E026, 0x1E02A, BidiClass::Nsm),
    (0x1E08F, 0x1E08F, BidiClass::Nsm),
    (0x1E130, 0x1E136, BidiClass::Nsm),
    (0x1E2AE, 0x1E2AE, BidiClass::Nsm),
    (0x1E2EC, 0x1E2EF, BidiClass::Nsm),
    (0x1E2FF, 0x1E2FF, BidiClass::Et),
    (0x1E4EC, 0x1E4EF, BidiClass::Nsm),
    (0x1E5EE, 0x1E5EF, BidiClass::Nsm),
    (0x1E800, 0x1E8CF, BidiClass::R),
    (0x1E8D0, 0x1E8D6, BidiClass::Nsm),
    (0x1E8D7, 0x1E943, BidiClass::R),
    (0x1E944, 0x1E94A, BidiClass::Nsm),
    (0x1E94B, 0x1EC6F, BidiClass::R),
    (0x1EC70, 0x1ECBF, BidiClass::Al),
    (0x1ECC0, 0x1ECFF, BidiClass::R),
    (0x1ED00, 0x1ED4F, BidiClass::Al),
    (0x1ED50, 0x1EDFF, BidiClass::R),
    (0x1EE00, 0x1EEEF, BidiClass::Al),
    (0x1EEF0, 0x1EEF1, BidiClass::On),
    (0x1EEF2, 0x1EEFF, BidiClass::Al),
    (0x1EF00, 0x1EFFF, BidiClass::R),
    (0x1F000, 0x1F02B, BidiClass::On),
    (0x1F030, 0x1F093, BidiClass::On),
    (0x1F0A0, 0x1F0AE, BidiClass::On),
    (0x1F0B1, 0x1F0BF, BidiClass::On),
    (0x1F0C1, 0x1F0CF, BidiClass::On),
    (0x1F0D1, 0x1F0F5, BidiClass::On),
    (0x1F100, 0x1F10A, BidiClass::En),
    (0x1F10B, 0x1F10F, BidiClass::On),
    (0x1F12F, 0x1F12F, BidiClass::On),
    (0x1F16A, 0x1F16F, BidiClass::On),
    (0x1F1AD, 0x1F1AD, BidiClass::On),
    (0x1F260, 0x1F265, BidiClass::On),
    (0x1F300, 0x1F6D7, BidiClass::On),
    (0x1F6DC, 0x1F6EC, BidiClass::On),
    (0x1F6F0, 0x1F6FC, BidiClass::On),
    (0x1F700, 0x1F776, BidiClass::On),
    (0x1F77B, 0x1F7D9, BidiClass::On),
    (0x1F7E0, 0x1F7EB, BidiClass::On),
    (0x1F7F0, 0x1F7F0, BidiClass::On),
    (0x1F800, 0x1F80B, BidiClass::On),
    (0x1F810, 0x1F847, BidiClass::On),
    (0x1F850, 0x1F859, BidiClass::On),
    (0x1F860, 0x1F887, BidiClass::On),
    (0x1F890, 0x1F8AD, BidiClass::On),
    (0x1F8B0, 0x1F8BB, BidiClass::On),
    (0x1F8C0, 0x1F8C1, BidiClass::On),
    (0x1F900, 0x1FA53, BidiClass::On),
    (0x1FA60, 0x1FA6D, BidiClass::On),
    (0x1FA70, 0x1FA7C, BidiClass::On),
    (0x1FA80, 0x1FA89, BidiClass::On),
    (0x1FA8F, 0x1FAC6, BidiClass::On),
    (0x1FACE, 0x1FADC, BidiClass::On),
    (0x1FADF, 0x1FAE9, BidiClass::On),
    (0x1FAF0, 0x1FAF8, BidiClass::On),
    (0x1FB00, 0x1FB92, BidiClass::On),
    (0x1FB94, 0x1FBEF, BidiClass::On),
    (0x1FBF0, 0x1FBF9, BidiClass::En),
    (0x1FFFE, 0x1FFFF, BidiClass::Bn),
    (0x2FFFE, 0x2FFFF, BidiClass::Bn),
    (0x3FFFE, 0x3FFFF, BidiClass::Bn),
    (0x4FFFE, 0x4FFFF, BidiClass::Bn),
    (0x5FFFE, 0x5FFFF, BidiClass::Bn),
    (0x6FFFE, 0x6FFFF, BidiClass::Bn),
    (0x7FFFE, 0x7FFFF, BidiClass::Bn),
    (0x8FFFE, 0x8FFFF, BidiClass::Bn),
    (0x9FFFE, 0x9FFFF, BidiClass::Bn),
    (0xAFFFE, 0xAFFFF, BidiClass::Bn),
    (0xBFFFE, 0xBFFFF, BidiClass::Bn),
    (0xCFFFE, 0xCFFFF, BidiClass::Bn),
    (0xDFFFE, 0xE00FF, BidiClass::Bn),
    (0xE0100, 0xE01EF, BidiClass::Nsm),
    (0xE01F0, 0xE0FFF, BidiClass::Bn),
    (0xEFFFE, 0xEFFFF, BidiClass::Bn),
    (0xFFFFE, 0xFFFFF, BidiClass::Bn),
    (0x10FFFE, 0x10FFFF, BidiClass::Bn),
];

#[rustfmt::skip]
const BIDI_BRACKETS: &[(u32, u32, bool)] = &[
    (0x28, 0x29, true),
    (0x29, 0x28, false),
    (0x5B, 0x5D, true),
    (0x5D, 0x5B, false),
    (0x7B, 0x7D, true),
    (0x7D, 0x7B, false),
    (0xF3A, 0xF3B, true),
    (0xF3B, 0xF3A, false),
    (0xF3C, 0xF3D, true),
    (0xF3D, 0xF3C, false),
    (0x169B, 0x169C, true),
    (0x169C, 0x169B, false),
    (0x2045, 0x2046, true),
    (0x2046, 0x2045, false),
    (0x207D, 0x207E, true),
    (0x207E, 0x207D, false),
    (0x208D, 0x208E, true),
    (0x208E, 0x208D, false),
    (0x2308, 0x2309, true),
    (0x2309, 0x2308, false),
    (0x230A, 0x230B, true),
    (0x230B, 0x230A, false),
    (0x2329, 0x232A, true),
    (0x232A, 0x2329, false),
    (0x2768, 0x2769, true),
    (0x2769, 0x2768, false),
    (0x276A, 0x276B, true),
    (0x276B, 0x276A, false),
    (0x276C, 0x276D, true),
    (0x276D, 0x276C, false),
    (0x276E, 0x276F, true),
    (0x276F, 0x276E, false),
    (0x2770, 0x2771, true),
    (0x2771, 0x2770, false),
    (0x2772, 0x2773, true),
    (0x2773, 0x2772, false),
    (0x2774, 0x2775, true),
    (0x2775, 0x2774, false),
    (0x27C5, 0x27C6, true),
    (0x27C6, 0x27C5, false),
    (0x27E6, 0x27E7, true),
    (0x27E7, 0x27E6, false),
    (0x27E8, 0x27E9, true),
    (0x27E9, 0x27E8, false),
    (0x27EA, 0x27EB, true),
    (0x27EB, 0x27EA, false),
    (0x27EC, 0x27ED, true),
    (0x27ED, 0x27EC, false),
    (0x27EE, 0x27EF, true),
    (0x27EF, 0x27EE, false),
    (0x2983, 0x2984, true),
    (0x2984, 0x2983, false),
    (0x2985, 0x2986, true),
    (0x2986, 0x2985, false),
    (0x2987, 0x2988, true),
    (0x2988, 0x2987, false),
    (0x2989, 0x298A, true),
    (0x298A, 0x2989, false),
    (0x298B, 0x298C, true),
    (0x298C, 0x298B, false),
    (0x298D, 0x2990, true),
    (0x298E, 0x298F, false),
    (0x298F, 0x298E, true),
    (0x2990, 0x298D, false),
    (0x2991, 0x2992, true),
    (0x2992, 0x2991, false),
    (0x2993, 0x2994, true),
    (0x2994, 0x2993, false),
    (0x2995, 0x2996, true),
    (0x2996, 0x2995, false),
    (0x2997, 0x2998, true),
    (0x2998, 0x2997, false),
    (0x29D8, 0x29D9, true),
    (0x29D9, 0x29D8, false),
    (0x29DA, 0x29DB, true),
    (0x29DB, 0x29DA, false),
    (0x29FC, 0x29FD, true),
    (0x29FD, 0x29FC, false),
    (0x2E22, 0x2E23, true),
    (0x2E23, 0x2E22, false),
    (0x2E24, 0x2E25, true),
    (0x2E25, 0x2E24, false),
    (0x2E26, 0x2E27, true),
    (0x2E27, 0x2E26, false),
    (0x2E28, 0x2E29, true),
    (0x2E29, 0x2E28, false),
    (0x2E55, 0x2E56, true),
    (0x2E56, 0x2E55, false),
    (0x2E57, 0x2E58, true),
    (0x2E58, 0x2E57, false),
    (0x2E59, 0x2E5A, true),
    (0x2E5A, 0x2E59, false),
    (0x2E5B, 0x2E5C, true),
    (0x2E5C, 0x2E5B, false),
    (0x3008, 0x3009, true),
    (0x3009, 0x3008, false),
    (0x300A, 0x300B, true),
    (0x300B, 0x300A, false),
    (0x300C, 0x300D, true),
    (0x300D, 0x300C, false),
    (0x300E, 0x300F, true),
    (0x300F, 0x300E, false),
    (0x3010, 0x3011, true),
    (0x3011, 0x3010, false),
    (0x3014, 0x3015, true),
    (0x3015, 0x3014, false),
    (0x3016, 0x3017, true),
    (0x3017, 0x3016, false),
    (0x3018, 0x3019, true),
    (0x3019, 0x3018, false),
    (0x301A, 0x301B, true),
    (0x301B, 0x301A, false),
    (0xFE59, 0xFE5A, true),
    (0xFE5A, 0xFE59, false),
    (0xFE5B, 0xFE5C, true),
    (0xFE5C, 0xFE5B, false),
    (0xFE5D, 0xFE5E, true),
    (0xFE5E, 0xFE5D, false),
    (0xFF08, 0xFF09, true),
    (0xFF09, 0xFF08, false),
    (0xFF3B, 0xFF3D, true),
    (0xFF3D, 0xFF3B, false),
    (0xFF5B, 0xFF5D, true),
    (0xFF5D, 0xFF5B, false),
    (0xFF5F, 0xFF60, true),
    (0xFF60, 0xFF5F, false),
    (0xFF62, 0xFF63, true),
    (0xFF63, 0xFF62, false),
];
