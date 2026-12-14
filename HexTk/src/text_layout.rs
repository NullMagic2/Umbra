//! Module: hex_toolkit.text_layout
//! Purpose: Lay out scalar or automatically shaped multiline text.
//! Created: 2026-10-05
//! Architecture: Caller font, width, spacing and alignment drive line flow; wrapped scalar lines
//! reuse mapped glyphs, shaped lines reshape at cluster boundaries with Unicode16 opportunities.
//! Itemization, tab stops, ellipsis, marks, selection clipping and cursor geometry share retained
//! advances and source provenance.
//! Provenance: cursor-edge contract from Pango1.56.4 pango-layout.c, Red Hat Software,
//! LGPL-2.0-or-later.

#![deny(unsafe_code)]

use crate::color::ProfiledColor;
use crate::font::Font;
use crate::scaling::ScaleFactor;
use crate::text_run::{
    MissingGlyphPolicy, ShapedTextRun, ShapedTextRunOptions, TextKerningPolicy, TextLineMetrics,
    TextRun, TextRunError, TextRunOptions, TextShapeDirection, TextShapeFeature, TextShapingConfig,
};
use crate::vector_path::{
    FlattenOptions, PathBounds, PathBuilder, PathCommand, PathFillRule, PathPoint,
};
use crate::vector_render::{VectorClipRect, VectorClippedFill, VectorFill};
use std::ops::Range;
use std::sync::Arc;

/// Unicode version recorded by the script-property provider used for itemization.
pub const TEXT_SCRIPT_DATA_VERSION: &str = crate::text_boundaries::CURSOR_UNICODE_VERSION;

/// Logical UTF-8 ranges share the cursor/bidi Unicode16 Script authority: common, inherited and
/// unknown characters adopt a surrounding script. Follows Pango1.56.4.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextScriptRun {
    pub bytes: Range<usize>,
    pub script: [u8; 4],
}

#[derive(Debug)]
pub enum TextItemizationError {
    Bidi(crate::text_bidi::TextBidiError),
    Cursor(crate::text_boundaries::CursorBoundaryError),
}

impl std::fmt::Display for TextItemizationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "text itemization: {self:?}")
    }
}

impl std::error::Error for TextItemizationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Bidi(error) => Some(error),
            Self::Cursor(error) => Some(error),
        }
    }
}

pub fn text_script_runs(text: &str) -> Vec<TextScriptRun> {
    let scalars: Vec<char> = text.chars().collect();
    let bytes: Vec<usize> = text
        .char_indices()
        .map(|(byte, _)| byte)
        .chain(std::iter::once(text.len()))
        .collect();
    crate::text_boundaries::script_ranges(&scalars)
        .into_iter()
        .map(|(range, script)| TextScriptRun {
            bytes: bytes[range.start]..bytes[range.end],
            script: crate::text_boundaries::script_tag(script),
        })
        .collect()
}

/// Logical items intersect script runs and bidi levels; visual line items use the resolver L1/L2
/// ordering. One paragraph is admitted; flow consumers split separators.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextItem {
    pub bytes: Range<usize>,
    pub scalars: Range<usize>,
    pub script: [u8; 4],
    pub level: u8,
}

impl TextItem {
    pub fn direction(&self) -> TextShapeDirection {
        if self.level % 2 == 0 {
            TextShapeDirection::LeftToRight
        } else {
            TextShapeDirection::RightToLeft
        }
    }
}

pub struct TextItemization {
    bidi: crate::text_bidi::TextBidiParagraph,
    scripts: Vec<TextScriptRun>,
    items: Vec<TextItem>,
    cursor: crate::text_boundaries::TextCursorMap,
    line_breaks: crate::text_boundaries::TextLineBreakMap,
}

impl TextItemization {
    pub fn resolve(
        text: &str,
        base: Option<crate::text_bidi::TextBidiDirection>,
    ) -> Result<Self, TextItemizationError> {
        Self::resolve_with_fallback(text, base, crate::text_bidi::TextBidiDirection::LeftToRight)
    }

    pub fn resolve_with_fallback(
        text: &str,
        base: Option<crate::text_bidi::TextBidiDirection>,
        fallback: crate::text_bidi::TextBidiDirection,
    ) -> Result<Self, TextItemizationError> {
        let bidi = crate::text_bidi::TextBidiParagraph::resolve_with_fallback(text, base, fallback)
            .map_err(TextItemizationError::Bidi)?;
        Self::from_bidi(text, bidi)
    }

    /// One Pango single paragraph: line and paragraph separators stay inside it.
    pub fn resolve_single_paragraph(
        text: &str,
        base: Option<crate::text_bidi::TextBidiDirection>,
        fallback: crate::text_bidi::TextBidiDirection,
    ) -> Result<Self, TextItemizationError> {
        let bidi =
            crate::text_bidi::TextBidiParagraph::resolve_single_paragraph(text, base, fallback)
                .map_err(TextItemizationError::Bidi)?;
        Self::from_bidi(text, bidi)
    }

    fn from_bidi(
        text: &str,
        bidi: crate::text_bidi::TextBidiParagraph,
    ) -> Result<Self, TextItemizationError> {
        let scripts = text_script_runs(text);
        let cursor = crate::text_boundaries::TextCursorMap::for_gtk_paragraph(text, usize::MAX)
            .map_err(TextItemizationError::Cursor)?;
        let line_breaks = crate::text_boundaries::TextLineBreakMap::new(text, usize::MAX)
            .map_err(TextItemizationError::Cursor)?;
        let levels = bidi.shaping_levels();
        let mut items = Vec::<TextItem>::with_capacity(levels.len());
        let mut script = 0;
        for (scalar, (&byte, &level)) in bidi.scalar_bytes().iter().zip(&levels).enumerate() {
            while scripts[script].bytes.end <= byte {
                script += 1;
            }
            let tag = scripts[script].script;
            let end = bidi.scalar_bytes()[scalar + 1];
            if let Some(last) = items.last_mut() {
                if last.script == tag && last.level == level {
                    last.scalars.end = scalar + 1;
                    last.bytes.end = end;
                    continue;
                }
            }
            items.push(TextItem {
                bytes: byte..end,
                scalars: scalar..scalar + 1,
                script: tag,
                level,
            });
        }
        Ok(Self {
            bidi,
            scripts,
            items,
            cursor,
            line_breaks,
        })
    }

    pub fn text(&self) -> &str {
        self.bidi.text()
    }

    pub fn script_runs(&self) -> &[TextScriptRun] {
        &self.scripts
    }

    pub fn logical_items(&self) -> &[TextItem] {
        &self.items
    }

    pub fn paragraph_direction(&self) -> crate::text_bidi::TextBidiDirection {
        self.bidi.paragraph_direction()
    }

    pub fn line_breaks(&self) -> &crate::text_boundaries::TextLineBreakMap {
        &self.line_breaks
    }

    pub fn visual_items(&self, line: Range<usize>) -> Result<Vec<TextItem>, TextItemizationError> {
        let visual = self
            .bidi
            .visual_runs(line.clone())
            .map_err(TextItemizationError::Bidi)?;
        let mut output = Vec::with_capacity(line.len());
        for run in visual {
            let first = self
                .items
                .partition_point(|item| item.scalars.end <= run.scalars.start);
            let last = self
                .items
                .partition_point(|item| item.scalars.start < run.scalars.end);
            let mut append = |index: usize| {
                let item = &self.items[index];
                let start = item.scalars.start.max(run.scalars.start);
                let end = item.scalars.end.min(run.scalars.end);
                output.push(TextItem {
                    bytes: self.bidi.scalar_bytes()[start]..self.bidi.scalar_bytes()[end],
                    scalars: start..end,
                    script: item.script,
                    level: run.level,
                });
            };
            if run.level % 2 == 0 {
                for index in first..last {
                    append(index);
                }
            } else {
                for index in (first..last).rev() {
                    append(index);
                }
            }
        }
        Ok(output)
    }
}

#[derive(Debug)]
pub enum ItemizedTextError {
    Itemization(TextItemizationError),
    Cursor(crate::text_boundaries::CursorBoundaryError),
    Font(crate::font_chooser::FontChooserError),
    Layout(TextLayoutError),
    Run(TextRunError),
    NoFont {
        bytes: Range<usize>,
        font_index: usize,
        source: Box<TextRunError>,
    },
    Paragraph {
        bytes: Range<usize>,
        source: Box<ItemizedTextError>,
    },
    Unsupported(&'static str),
}

impl std::fmt::Display for ItemizedTextError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "itemized text line: {self:?}")
    }
}

impl std::error::Error for ItemizedTextError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Itemization(error) => Some(error),
            Self::Cursor(error) => Some(error),
            Self::Font(error) => Some(error),
            Self::Layout(error) => Some(error),
            Self::Run(error) => Some(error),
            Self::NoFont { source, .. } => Some(source.as_ref()),
            Self::Paragraph { source, .. } => Some(source.as_ref()),
            _ => None,
        }
    }
}

impl From<TextRunError> for ItemizedTextError {
    fn from(error: TextRunError) -> Self {
        Self::Run(error)
    }
}

impl From<TextLayoutError> for ItemizedTextError {
    fn from(error: TextLayoutError) -> Self {
        Self::Layout(error)
    }
}

impl From<crate::vector_path::PathError> for ItemizedTextError {
    fn from(error: crate::vector_path::PathError) -> Self {
        Self::Run(TextRunError::Path(error))
    }
}

fn invalid_metrics() -> ItemizedTextError {
    ItemizedTextError::Layout(TextLayoutError::InvalidMetrics)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ItemizedTextLineOptions {
    pub origin: PathPoint,
    pub font_size: f64,
    pub base: Option<crate::text_bidi::TextBidiDirection>,
    pub fallback_direction: crate::text_bidi::TextBidiDirection,
    pub missing_glyphs: MissingGlyphPolicy,
    pub auto_script: bool,
    pub width: Option<f64>,
    pub alignment: TextLineAlignment,
}

impl ItemizedTextLineOptions {
    pub fn new(origin: PathPoint, font_size: f64) -> Self {
        Self {
            origin,
            font_size,
            base: None,
            fallback_direction: crate::text_bidi::TextBidiDirection::LeftToRight,
            missing_glyphs: MissingGlyphPolicy::Reject,
            auto_script: true,
            width: None,
            alignment: TextLineAlignment::Start,
        }
    }
}

/// Attribute span over layout UTF-8 bytes (font request, em size, shaping, baseline rise). Items
/// split at span starts as Pango itemizes; a start inside a cursor cluster moves to its start.
#[derive(Clone, Debug)]
pub struct ItemizedTextSpan {
    pub bytes: Range<usize>,
    pub description: crate::text_attributes::TextFontDescription,
    pub font_size: f64,
    pub configuration: TextShapingConfig,
    pub rise: f64,
}

/// Pango controls: tabs advance to stops; separator boxes select single paragraph mode (CR, LF,
/// U+2028, U+2029 as hex boxes); control boxes draw other Cc scalars. The default refuses all.
#[derive(Clone, Default)]
pub struct ItemizedControlPolicy {
    pub tabs: Option<TextTabStops>,
    pub separator_boxes: Option<Arc<crate::text_run::TextHexBoxMetrics>>,
    pub control_boxes: Option<Arc<crate::text_run::TextHexBoxMetrics>>,
}

impl ItemizedControlPolicy {
    fn is_control(&self, character: char) -> bool {
        character == '\t' && self.tabs.is_some()
            || self.separator_boxes.is_some()
                && matches!(character, '\r' | '\n' | '\u{2028}' | '\u{2029}')
            || self.control_boxes.is_some() && crate::text_run::is_boxed_control(character)
    }
}

/// One logical span in visual order with run-local cluster bytes and baseline-relative pen span;
/// span names the caller span, and an ellipsis part shapes U+2026 for its omitted item bytes.
pub struct ItemizedTextPart {
    pub item: TextItem,
    pub font_index: usize,
    pub run: ShapedTextRun,
    pub pen_span: [f64; 2],
    pub span: Option<usize>,
    pub ellipsis: bool,
}

pub struct ItemizedTextLine {
    itemization: Arc<TextItemization>,
    scalars: Range<usize>,
    font_map: crate::font_chooser::FontMap,
    parts: Vec<ItemizedTextPart>,
    options: ItemizedTextLineOptions,
    metrics: TextLineMetrics,
    width: f64,
    rises: Vec<f64>,
}

struct ItemizedLineBuilder<'a> {
    itemization: &'a TextItemization,
    font_map: &'a crate::font_chooser::FontMap,
    candidates: Vec<usize>,
    options: ItemizedTextLineOptions,
    configuration: &'a TextShapingConfig,
    spans: &'a [ItemizedTextSpan],
    span_candidates: Vec<Vec<usize>>,
}

// Paragraph-local spans: bytes rebased to the paragraph and feature ranges clipped to it.
fn paragraph_spans(
    spans: &[ItemizedTextSpan],
    text: &str,
    paragraph: Range<usize>,
) -> Result<Vec<ItemizedTextSpan>, ItemizedTextError> {
    let mut local = Vec::new();
    for span in spans {
        if span.bytes.end <= paragraph.start || span.bytes.start >= paragraph.end {
            continue;
        }
        let start = span.bytes.start.max(paragraph.start) - paragraph.start;
        let end = span.bytes.end.min(paragraph.end) - paragraph.start;
        local.push(ItemizedTextSpan {
            bytes: start..end,
            configuration: copy_shaping_configuration(
                &span.configuration,
                text,
                paragraph.clone(),
            )?,
            ..span.clone()
        });
    }
    Ok(local)
}

fn is_missing_glyph(error: &ItemizedTextError) -> bool {
    matches!(
        error,
        ItemizedTextError::Run(
            TextRunError::MissingGlyph { .. } | TextRunError::MissingGlyphCluster { .. }
        )
    )
}

impl<'a> ItemizedLineBuilder<'a> {
    fn new(
        itemization: &'a TextItemization,
        font_map: &'a crate::font_chooser::FontMap,
        description: &crate::text_attributes::TextFontDescription,
        options: ItemizedTextLineOptions,
        configuration: &'a TextShapingConfig,
        spans: &'a [ItemizedTextSpan],
    ) -> Result<Self, ItemizedTextError> {
        let ranked = |description| {
            font_map
                .ranked_face_indices(description)
                .map_err(ItemizedTextError::Font)
        };
        let mut span_candidates = Vec::with_capacity(spans.len());
        for span in spans {
            if !span.font_size.is_finite() || span.font_size < 0.0 || !span.rise.is_finite() {
                return Err(ItemizedTextError::Run(TextRunError::InvalidSize));
            }
            span_candidates.push(ranked(&span.description)?);
        }
        Ok(Self {
            itemization,
            font_map,
            candidates: ranked(description)?,
            options,
            configuration,
            spans,
            span_candidates,
        })
    }

    // The span whose bytes hold an item's first byte, for attributed layouts.
    fn span_of(&self, byte: usize) -> Option<usize> {
        self.spans
            .iter()
            .position(|span| span.bytes.start <= byte && byte < span.bytes.end)
            .or_else(|| {
                self.spans
                    .iter()
                    .position(|span| span.bytes.start <= byte && byte <= span.bytes.end)
            })
    }

    fn candidates_for(&self, item: &TextItem) -> &[usize] {
        match self.span_of(item.bytes.start) {
            Some(span) => &self.span_candidates[span],
            None => &self.candidates,
        }
    }

    // Candidates of the map shape without per-character fallback, so the map's own faces are
    // tried first; fallback asks the configuration's fallback source once they all miss.
    fn shape(
        &self,
        item: &TextItem,
        font_index: usize,
        policy: MissingGlyphPolicy,
    ) -> Result<ShapedTextRun, ItemizedTextError> {
        self.shape_with(item, font_index, policy, false)
    }

    fn shape_with(
        &self,
        item: &TextItem,
        font_index: usize,
        policy: MissingGlyphPolicy,
        fallback: bool,
    ) -> Result<ShapedTextRun, ItemizedTextError> {
        let text = self.itemization.text();
        let span = self
            .span_of(item.bytes.start)
            .map(|index| &self.spans[index]);
        let base = span.map_or(self.configuration, |span| &span.configuration);
        let mut configuration = copy_shaping_configuration(base, text, item.bytes.clone())?;
        if !fallback {
            configuration.fallback = None;
        }
        if self.options.auto_script {
            configuration.script = item.script;
        }
        let zero = PathPoint::new(0.0, 0.0)?;
        let font_size = span.map_or(self.options.font_size, |span| span.font_size);
        let mut options = ShapedTextRunOptions::new(zero, font_size, item.direction());
        options.missing_glyphs = policy;
        ShapedTextRun::from_text_with_context(
            self.font_map.faces()[font_index].font(),
            &text[item.bytes.clone()],
            &text[..item.bytes.start],
            &text[item.bytes.end..],
            options,
            &configuration,
        )
        .map_err(ItemizedTextError::Run)
    }

    // Splits an item at control scalars: text pieces shape normally, each tab or separator (CRLF
    // stays one cluster) becomes an inert part, and odd levels display the pieces reversed.
    fn control_parts(
        &self,
        item: TextItem,
        controls: &ItemizedControlPolicy,
    ) -> Result<Vec<ItemizedTextPart>, ItemizedTextError> {
        let text = self.itemization.text();
        if !text[item.bytes.clone()]
            .chars()
            .any(|character| controls.is_control(character))
        {
            return self.parts(item);
        }
        let scalar_bytes = self.itemization.bidi.scalar_bytes();
        let at = |scalar: usize| text[scalar_bytes[scalar]..].chars().next().unwrap_or('\0');
        let mut pieces = Vec::new();
        let mut start = item.scalars.start;
        while start < item.scalars.end {
            let control = controls.is_control(at(start));
            let mut end = start + 1;
            if control {
                if at(start) == '\r' && end < item.scalars.end && at(end) == '\n' {
                    end += 1;
                }
            } else {
                while end < item.scalars.end && !controls.is_control(at(end)) {
                    end += 1;
                }
            }
            let piece = TextItem {
                bytes: scalar_bytes[start]..scalar_bytes[end],
                scalars: start..end,
                script: item.script,
                level: item.level,
            };
            pieces.push(if control {
                vec![self.inert_part(piece, controls)?]
            } else {
                self.parts(piece)?
            });
            start = end;
        }
        if item.level % 2 != 0 {
            pieces.reverse();
        }
        Ok(pieces.into_iter().flatten().collect())
    }

    // A tab (advance set when the line is assembled) or hex boxes in the span's primary face.
    fn inert_part(
        &self,
        item: TextItem,
        controls: &ItemizedControlPolicy,
    ) -> Result<ItemizedTextPart, ItemizedTextError> {
        let span = self.span_of(item.bytes.start);
        let font_index = self.candidates_for(&item)[0];
        let font_size = span.map_or(self.options.font_size, |span| self.spans[span].font_size);
        let raster = span.map_or(self.configuration.raster, |span| {
            self.spans[span].configuration.raster
        });
        let text = &self.itemization.text()[item.bytes.clone()];
        let boxes = if text == "\t" {
            None
        } else if text.chars().all(crate::text_run::is_boxed_control) {
            controls.control_boxes.clone()
        } else {
            controls.separator_boxes.clone()
        };
        let options =
            ShapedTextRunOptions::new(PathPoint::new(0.0, 0.0)?, font_size, item.direction());
        let run = ShapedTextRun::inert(
            self.font_map.faces()[font_index].font(),
            text,
            options,
            raster,
            boxes,
        )?;
        let pen_span = shaped_pen_span(&run)?;
        Ok(ItemizedTextPart {
            item,
            font_index,
            run,
            pen_span,
            span,
            ellipsis: false,
        })
    }

    fn choose(
        &self,
        item: &TextItem,
        first: usize,
    ) -> Result<(usize, ShapedTextRun), ItemizedTextError> {
        let mut missing = None;
        let candidates = self.candidates_for(item);
        for position in first..candidates.len() {
            let font_index = candidates[position];
            match self.shape(item, font_index, MissingGlyphPolicy::Reject) {
                Ok(run) => return Ok((position, run)),
                Err(ItemizedTextError::Run(
                    error @ (TextRunError::MissingGlyph { .. }
                    | TextRunError::MissingGlyphCluster { .. }),
                )) => {
                    missing = Some((font_index, error));
                }
                Err(error) => return Err(error),
            }
        }
        let position = first.min(candidates.len() - 1);
        match self.shape_with(
            item,
            candidates[position],
            self.options.missing_glyphs,
            true,
        ) {
            Ok(run) => return Ok((position, run)),
            Err(error) if is_missing_glyph(&error) => {}
            Err(error) => return Err(error),
        }
        let (font_index, source) = missing.expect("nonempty font candidate suffix");
        Err(ItemizedTextError::NoFont {
            bytes: item.bytes.clone(),
            font_index,
            source: Box::new(source),
        })
    }

    // The primary face shapes the whole item when it can; otherwise each cursor cluster picks
    // the first covering candidate and adjacent clusters with one face are reshaped together.
    fn parts(&self, item: TextItem) -> Result<Vec<ItemizedTextPart>, ItemizedTextError> {
        let cursor = &self.itemization.cursor;
        if !cursor
            .is_cursor_position(item.scalars.start)
            .map_err(ItemizedTextError::Cursor)?
            || !cursor
                .is_cursor_position(item.scalars.end)
                .map_err(ItemizedTextError::Cursor)?
        {
            return Err(ItemizedTextError::Unsupported(
                "item boundary inside a cursor cluster",
            ));
        }
        let span = self
            .span_of(item.bytes.start)
            .filter(|_| !self.spans.is_empty());
        let primary = self.candidates_for(&item)[0];
        match self.shape(&item, primary, MissingGlyphPolicy::Reject) {
            Ok(run) => {
                let pen_span = shaped_pen_span(&run)?;
                return Ok(vec![ItemizedTextPart {
                    item,
                    font_index: primary,
                    run,
                    pen_span,
                    span,
                    ellipsis: false,
                }]);
            }
            Err(error) if is_missing_glyph(&error) => {}
            Err(error) => return Err(error),
        }
        let boundaries = cursor.boundaries();
        let first =
            boundaries.partition_point(|boundary| boundary.scalar_offset < item.scalars.start);
        let last =
            boundaries.partition_point(|boundary| boundary.scalar_offset <= item.scalars.end);
        let mut groups: Vec<(TextItem, usize)> = Vec::new();
        for index in first..last.saturating_sub(1) {
            let start = boundaries[index];
            let end = boundaries[index + 1];
            let cluster = TextItem {
                bytes: start.byte_offset..end.byte_offset,
                scalars: start.scalar_offset..end.scalar_offset,
                script: item.script,
                level: item.level,
            };
            let (candidate, _) = self.choose(&cluster, 0)?;
            if let Some((previous, selected)) = groups.last_mut() {
                if *selected == candidate && previous.scalars.end == cluster.scalars.start {
                    previous.bytes.end = cluster.bytes.end;
                    previous.scalars.end = cluster.scalars.end;
                    continue;
                }
            }
            groups.push((cluster, candidate));
        }
        if item.level % 2 != 0 {
            groups.reverse();
        }
        groups
            .into_iter()
            .map(|(item, candidate)| {
                let (selected, run) = self.choose(&item, candidate)?;
                let pen_span = shaped_pen_span(&run)?;
                Ok(ItemizedTextPart {
                    font_index: self.candidates_for(&item)[selected],
                    item,
                    run,
                    pen_span,
                    span,
                    ellipsis: false,
                })
            })
            .collect()
    }

    // Visual items split at span starts in logical order; odd levels display the pieces reversed.
    fn split_at_spans(&self, item: TextItem) -> Result<Vec<TextItem>, ItemizedTextError> {
        let scalar_bytes = self.itemization.bidi.scalar_bytes();
        let mut cuts = Vec::new();
        for span in self.spans {
            let edge = span.bytes.start;
            if edge <= item.bytes.start || edge >= item.bytes.end {
                continue;
            }
            let mut scalar = scalar_bytes
                .binary_search(&edge)
                .map_err(|_| invalid_metrics())?;
            while scalar > item.scalars.start
                && !self
                    .itemization
                    .cursor
                    .is_cursor_position(scalar)
                    .map_err(ItemizedTextError::Cursor)?
            {
                scalar -= 1;
            }
            if scalar > item.scalars.start {
                cuts.push(scalar);
            }
        }
        if cuts.is_empty() {
            return Ok(vec![item]);
        }
        cuts.sort_unstable();
        cuts.dedup();
        cuts.push(item.scalars.end);
        let mut pieces = Vec::with_capacity(cuts.len());
        let mut start = item.scalars.start;
        for end in cuts {
            pieces.push(TextItem {
                bytes: scalar_bytes[start]..scalar_bytes[end],
                scalars: start..end,
                script: item.script,
                level: item.level,
            });
            start = end;
        }
        if item.level % 2 != 0 {
            pieces.reverse();
        }
        Ok(pieces)
    }

    // Without automatic scripts, adjacent visual items of one level merge under the configured
    // script before shaping.
    fn forced_script_items(&self, visual: Vec<TextItem>) -> Vec<TextItem> {
        let mut forced: Vec<TextItem> = Vec::with_capacity(visual.len());
        for mut item in visual {
            item.script = self.configuration.script;
            if let Some(last) = forced.last_mut() {
                if last.level == item.level {
                    if item.level % 2 == 0 && last.scalars.end == item.scalars.start {
                        last.scalars.end = item.scalars.end;
                        last.bytes.end = item.bytes.end;
                        continue;
                    }
                    if item.level % 2 != 0 && last.scalars.start == item.scalars.end {
                        last.scalars.start = item.scalars.start;
                        last.bytes.start = item.bytes.start;
                        continue;
                    }
                }
            }
            forced.push(item);
        }
        forced
    }
}

impl ItemizedTextLine {
    /// Shape one paragraph with mixed scripts/directions and cluster-owned fallback from the
    /// supplied catalog. Discovery, tabs and soft breaks are separate.
    pub fn from_text(
        font_map: &crate::font_chooser::FontMap,
        description: &crate::text_attributes::TextFontDescription,
        text: &str,
        options: ItemizedTextLineOptions,
        configuration: &TextShapingConfig,
    ) -> Result<Self, ItemizedTextError> {
        let itemization = Arc::new(
            TextItemization::resolve_with_fallback(text, options.base, options.fallback_direction)
                .map_err(ItemizedTextError::Itemization)?,
        );
        let scalars = 0..itemization.bidi.classes().len();
        Self::from_resolved(
            font_map,
            description,
            itemization,
            scalars,
            options,
            configuration,
            &[],
            &ItemizedControlPolicy::default(),
            false,
        )
    }

    fn from_resolved(
        font_map: &crate::font_chooser::FontMap,
        description: &crate::text_attributes::TextFontDescription,
        itemization: Arc<TextItemization>,
        scalars: Range<usize>,
        options: ItemizedTextLineOptions,
        configuration: &TextShapingConfig,
        spans: &[ItemizedTextSpan],
        controls: &ItemizedControlPolicy,
        collapse_final_space: bool,
    ) -> Result<Self, ItemizedTextError> {
        if !options.font_size.is_finite() || options.font_size < 0.0 {
            return Err(ItemizedTextError::Run(TextRunError::InvalidSize));
        }
        if options
            .width
            .is_some_and(|width| !width.is_finite() || width < 0.0)
        {
            return Err(invalid_metrics());
        }
        if scalars.start > scalars.end || scalars.end > itemization.bidi.classes().len() {
            return Err(ItemizedTextError::Itemization(TextItemizationError::Bidi(
                crate::text_bidi::TextBidiError::InvalidRange,
            )));
        }
        let builder = ItemizedLineBuilder::new(
            &itemization,
            font_map,
            description,
            options,
            configuration,
            spans,
        )?;
        let mut visual = itemization
            .visual_items(scalars.clone())
            .map_err(ItemizedTextError::Itemization)?;
        if !options.auto_script {
            visual = builder.forced_script_items(visual);
        }
        let mut parts = Vec::new();
        for item in visual {
            for piece in builder.split_at_spans(item)? {
                parts.extend(builder.control_parts(piece, controls)?);
            }
        }
        if parts.is_empty() {
            let byte = itemization.bidi.scalar_bytes()[scalars.start];
            let item = TextItem {
                bytes: byte..byte,
                scalars: scalars.start..scalars.start,
                script: *b"Zyyy",
                level: u8::from(
                    itemization.paragraph_direction()
                        == crate::text_bidi::TextBidiDirection::RightToLeft,
                ),
            };
            let span = builder.span_of(item.bytes.start);
            let font_index = builder.candidates_for(&item)[0];
            let run = builder.shape(&item, font_index, options.missing_glyphs)?;
            parts.push(ItemizedTextPart {
                item,
                font_index,
                run,
                pen_span: [0.0; 2],
                span,
                ellipsis: false,
            });
        }
        if collapse_final_space {
            for part in &mut parts {
                if part.item.scalars.end == scalars.end {
                    part.run.collapse_final_space_in_place()?;
                }
            }
        }
        Self::assemble(
            itemization,
            scalars,
            font_map,
            parts,
            options,
            spans,
            controls,
        )
    }

    // Space visual parts as one Pango line, widen tabs to their stops, then derive the union of
    // baseline-aligned logical extents (each part at its own em size and rise) and place the parts.
    fn assemble(
        itemization: Arc<TextItemization>,
        scalars: Range<usize>,
        font_map: &crate::font_chooser::FontMap,
        mut parts: Vec<ItemizedTextPart>,
        options: ItemizedTextLineOptions,
        spans: &[ItemizedTextSpan],
        controls: &ItemizedControlPolicy,
    ) -> Result<Self, ItemizedTextError> {
        let mut line: Vec<_> = parts
            .iter_mut()
            .filter(|part| !part.ellipsis)
            .map(|part| crate::text_run::TextLineItem::Glyphs {
                run: &mut part.run,
                source_byte: part.item.bytes.start,
            })
            .collect();
        let direction = match itemization.paragraph_direction() {
            crate::text_bidi::TextBidiDirection::LeftToRight => TextShapeDirection::LeftToRight,
            crate::text_bidi::TextBidiDirection::RightToLeft => TextShapeDirection::RightToLeft,
        };
        crate::text_run::space_shaped_line(itemization.text(), &mut line, direction)?;
        drop(line);
        let mut pen = 0.0;
        let mut tab_index = 0;
        for part in &mut parts {
            if let Some(tabs) = controls
                .tabs
                .as_ref()
                .filter(|_| part.run.is_inert_tab() && part.run.collapsed_space_glyph().is_none())
            {
                let placement = tabs
                    .placement(pen, 0.0, tab_index)
                    .map_err(ItemizedTextError::Layout)?;
                tab_index = placement.index;
                part.run.widen_inert_tab(placement.advance)?;
            }
            part.pen_span = shaped_pen_span(&part.run)?;
            pen += part.pen_span[1] - part.pen_span[0];
        }
        let mut ascent = f64::NEG_INFINITY;
        let mut descent = f64::INFINITY;
        let mut gap = f64::NEG_INFINITY;
        for part in &parts {
            let metrics = part.run.line_metrics();
            let rise = part
                .span
                .and_then(|span| spans.get(span))
                .map_or(0.0, |span| span.rise);
            ascent = ascent.max(metrics.ascent + rise);
            descent = descent.min(metrics.descent + rise);
            gap = gap.max(metrics.line_gap);
        }
        let width = parts
            .iter()
            .map(|part| part.pen_span[1] - part.pen_span[0])
            .sum::<f64>();
        if !ascent.is_finite()
            || !descent.is_finite()
            || !gap.is_finite()
            || ascent < descent
            || !width.is_finite()
        {
            return Err(invalid_metrics());
        }
        let rises = parts
            .iter()
            .map(|part| {
                part.span
                    .and_then(|span| spans.get(span))
                    .map_or(0.0, |span| span.rise)
            })
            .collect();
        let mut line = Self {
            itemization,
            scalars,
            font_map: font_map.clone(),
            parts,
            options,
            metrics: TextLineMetrics {
                ascent,
                descent,
                line_gap: gap,
                baseline_stride: ascent - descent + gap,
            },
            width,
            rises,
        };
        line.place_parts(options.width.unwrap_or(width))?;
        Ok(line)
    }

    // Lay parts out left to right from the aligned line start on the first baseline.
    fn place_parts(&mut self, box_width: f64) -> Result<(), ItemizedTextError> {
        let leading = (box_width - self.width) * self.options.alignment.fraction();
        let mut pen = self.options.origin.x() + leading;
        let y = self.options.origin.y() + self.metrics.ascent;
        for (index, part) in std::mem::take(&mut self.parts).into_iter().enumerate() {
            let rise = self.rises.get(index).copied().unwrap_or(0.0);
            let baseline = PathPoint::new(pen - part.pen_span[0], y - rise)?;
            pen += part.pen_span[1] - part.pen_span[0];
            let run = part.run.reposition(baseline)?;
            self.parts.push(ItemizedTextPart { run, ..part });
        }
        Ok(())
    }

    pub fn text(&self) -> &str {
        &self.itemization.text()[self.paragraph_byte_range()]
    }

    pub fn paragraph_text(&self) -> &str {
        self.itemization.text()
    }

    pub fn paragraph_scalar_range(&self) -> Range<usize> {
        self.scalars.clone()
    }

    pub fn paragraph_byte_range(&self) -> Range<usize> {
        self.itemization.bidi.scalar_bytes()[self.scalars.start]
            ..self.itemization.bidi.scalar_bytes()[self.scalars.end]
    }

    pub fn paragraph_direction(&self) -> crate::text_bidi::TextBidiDirection {
        self.itemization.paragraph_direction()
    }

    pub fn font_map(&self) -> &crate::font_chooser::FontMap {
        &self.font_map
    }

    pub fn parts(&self) -> &[ItemizedTextPart] {
        &self.parts
    }

    pub fn width(&self) -> f64 {
        self.width
    }

    pub fn height(&self) -> f64 {
        self.metrics.ascent - self.metrics.descent
    }

    pub fn line_metrics(&self) -> TextLineMetrics {
        self.metrics
    }

    pub fn options(&self) -> ItemizedTextLineOptions {
        self.options
    }

    fn align_in_place(
        &mut self,
        width: f64,
        alignment: TextLineAlignment,
    ) -> Result<(), ItemizedTextError> {
        if !width.is_finite() || width < 0.0 {
            return Err(invalid_metrics());
        }
        self.options.width = Some(width);
        self.options.alignment = alignment;
        self.place_parts(width)
    }

    fn justify_in_place(&mut self, width: f64) -> Result<(), ItemizedTextError> {
        if !width.is_finite() || width < 0.0 {
            return Err(invalid_metrics());
        }
        let mut runs: Vec<_> = self
            .parts
            .iter_mut()
            .filter(|part| !part.ellipsis)
            .map(|part| crate::text_run::TextLineItem::Glyphs {
                run: &mut part.run,
                source_byte: part.item.bytes.start,
            })
            .collect();
        crate::text_run::justify_shaped_line(
            self.itemization.text(),
            &mut runs,
            width - self.width,
        )?;
        drop(runs);
        self.width = 0.0;
        for part in &mut self.parts {
            part.pen_span = shaped_pen_span(&part.run)?;
            self.width += part.pen_span[1] - part.pen_span[0];
        }
        self.options.width = Some(width);
        self.place_parts(width)
    }

    pub fn vector_fills(
        &self,
        flatten: FlattenOptions,
        color: ProfiledColor,
    ) -> Result<Vec<VectorFill>, ItemizedTextError> {
        let mut fills = Vec::new();
        for part in &self.parts {
            fills.extend(part.run.vector_fills(flatten, color)?);
        }
        Ok(fills)
    }
}

struct ItemizedLineFlow<'a> {
    font_map: &'a crate::font_chooser::FontMap,
    description: &'a crate::text_attributes::TextFontDescription,
    itemization: Arc<TextItemization>,
    configuration: &'a TextShapingConfig,
    options: ItemizedTextLineOptions,
    wrap: ShapedTextWrapMode,
    retain_overflow: bool,
    spans: &'a [ItemizedTextSpan],
    controls: &'a ItemizedControlPolicy,
}

impl ItemizedLineFlow<'_> {
    fn shape(
        &self,
        range: Range<usize>,
        soft_end: bool,
    ) -> Result<ItemizedTextLine, ItemizedTextError> {
        if soft_end {
            let byte = self.itemization.bidi.scalar_bytes()[range.end];
            if self.itemization.text()[..byte].ends_with('\u{00AD}') {
                return Err(ItemizedTextError::Unsupported(
                    "discretionary hyphen glyph insertion",
                ));
            }
        }
        ItemizedTextLine::from_resolved(
            self.font_map,
            self.description,
            self.itemization.clone(),
            range,
            self.options,
            self.configuration,
            self.spans,
            self.controls,
            soft_end,
        )
    }

    fn cuts(&self, range: Range<usize>, words: bool) -> Result<Vec<usize>, ItemizedTextError> {
        let mut cuts = Vec::new();
        for boundary in self.itemization.cursor.boundaries() {
            let offset = boundary.scalar_offset;
            if offset <= range.start || offset > range.end {
                continue;
            }
            if !words
                || offset == range.end
                || self
                    .itemization
                    .line_breaks
                    .at(offset)
                    .map_err(ItemizedTextError::Cursor)?
                    .opportunity
                    != crate::text_boundaries::TextLineBreak::Prohibited
            {
                cuts.push(offset);
            }
        }
        Ok(cuts)
    }

    // Only the private engine-shaped single-face level-zero body is admitted; a safe cluster cut
    // preserves output, so its prefix width skips an overwide probe. Otherwise probes reshape.
    fn safe_prefix_width(&self, full: &ItemizedTextLine, end: usize) -> Option<f64> {
        if !self.configuration.features.is_empty()
            || self.configuration.letter_spacing.is_some()
            || !self.spans.is_empty()
        {
            return None;
        }
        let [part] = full.parts() else {
            return None;
        };
        if part.item.level != 0
            || part.item.bytes != full.paragraph_byte_range()
            || part.run.text() != full.text()
            || part.run.shaping_configuration().is_none()
        {
            return None;
        }
        let primary = self.font_map.resolve(self.description).ok()?.font();
        if !Arc::ptr_eq(&primary, part.run.font()) {
            return None;
        }
        let byte = self
            .itemization
            .bidi
            .scalar_bytes()
            .get(end)?
            .checked_sub(part.item.bytes.start)?;
        let prefix = part.run.text().get(..byte)?;
        let glyphs = part.run.glyphs();
        let count = glyphs.partition_point(|glyph| glyph.source.byte_cluster < byte);
        if count == 0
            || glyphs.get(count)?.source.byte_cluster != byte
            || glyphs[count..]
                .iter()
                .take_while(|glyph| glyph.source.byte_cluster == byte)
                .any(|glyph| glyph.source.unsafe_to_break)
            || glyphs[..count].iter().any(|glyph| glyph.byte_end > byte)
        {
            return None;
        }
        let (last_byte, last_scalar) = prefix.char_indices().next_back()?;
        let last = &glyphs[count - 1];
        let collapse = last_scalar.is_whitespace()
            && last.source.byte_cluster == last_byte
            && last.byte_end == byte
            && (count == 1 || glyphs[count - 2].source.byte_cluster != last.source.byte_cluster);
        let mut width = 0.0;
        for index in 0..count {
            let [advance, vertical] = part.run.glyph_advance(index)?;
            if advance < 0.0 || !advance.is_finite() || vertical != 0.0 {
                return None;
            }
            if !collapse || index + 1 != count {
                width += advance;
            }
        }
        width.is_finite().then_some(width)
    }

    // Descending real candidates establish the furthest fit without assuming monotonic advances.
    fn choose(
        &self,
        range: Range<usize>,
        cuts: &[usize],
        full: &ItemizedTextLine,
    ) -> Result<Option<ItemizedTextLine>, ItemizedTextError> {
        let width = self.options.width.expect("wrapped line has a width");
        for &end in cuts.iter().rev().filter(|end| **end < range.end) {
            if self
                .safe_prefix_width(full, end)
                .is_some_and(|measured| measured > width)
            {
                continue;
            }
            let line = self.shape(range.start..end, true)?;
            if line.width() <= width {
                return Ok(Some(line));
            }
        }
        Ok(None)
    }

    // Logical cursor clusters of a shaped line with their summed glyph advances.
    fn cluster_widths(
        &self,
        full: &ItemizedTextLine,
        range: Range<usize>,
    ) -> Result<Vec<(Range<usize>, f64)>, ItemizedTextError> {
        let scalar_bytes = self.itemization.bidi.scalar_bytes();
        let mut clusters: Vec<(Range<usize>, f64)> = Vec::new();
        let mut start = range.start;
        for boundary in self.itemization.cursor.boundaries() {
            let offset = boundary.scalar_offset;
            if offset > range.start && offset <= range.end {
                clusters.push((start..offset, 0.0));
                start = offset;
            }
        }
        for part in full.parts() {
            for (index, glyph) in part.run.glyphs().iter().enumerate() {
                let byte = part.item.bytes.start + glyph.source.byte_cluster;
                let scalar = scalar_bytes.partition_point(|value| *value <= byte) - 1;
                let cluster = clusters.partition_point(|(scalars, _)| scalars.end <= scalar);
                let advance = part.run.glyph_advance(index).ok_or_else(invalid_metrics)?[0];
                if let Some((_, width)) = clusters.get_mut(cluster) {
                    *width += advance;
                }
            }
        }
        Ok(clusters)
    }

    // U+2026 shaped by the primary face of the span holding the first omitted byte.
    fn ellipsis_part(&self, omitted: Range<usize>) -> Result<ItemizedTextPart, ItemizedTextError> {
        let builder = ItemizedLineBuilder::new(
            &self.itemization,
            self.font_map,
            self.description,
            self.options,
            self.configuration,
            self.spans,
        )?;
        let scalar_bytes = self.itemization.bidi.scalar_bytes();
        let level = u8::from(
            self.itemization.paragraph_direction()
                == crate::text_bidi::TextBidiDirection::RightToLeft,
        );
        let item = TextItem {
            bytes: scalar_bytes[omitted.start]..scalar_bytes[omitted.end],
            scalars: omitted,
            script: *b"Zyyy",
            level,
        };
        let span = builder.span_of(item.bytes.start);
        let font_index = builder.candidates_for(&item)[0];
        let font_size = span.map_or(self.options.font_size, |span| self.spans[span].font_size);
        let zero = PathPoint::new(0.0, 0.0)?;
        let mut options = ShapedTextRunOptions::new(zero, font_size, item.direction());
        options.missing_glyphs = self.options.missing_glyphs;
        let configuration = TextShapingConfig {
            fallback: self.configuration.fallback.clone(),
            ..TextShapingConfig::new(*b"Zyyy")
        };
        let run = ShapedTextRun::from_text_with_context(
            self.font_map.faces()[font_index].font(),
            ELLIPSIS_MARKER,
            "",
            "",
            options,
            &configuration,
        )?;
        let pen_span = shaped_pen_span(&run)?;
        Ok(ItemizedTextPart {
            item,
            font_index,
            run,
            pen_span,
            span,
            ellipsis: true,
        })
    }

    // Kept clusters [0, low) and [high, count): drop the end, the start, or grow a middle gap
    // toward the wider kept side. Each retry drops one more cluster.
    fn ellipsis_cut(
        clusters: &[(Range<usize>, f64)],
        mode: TextEllipsizeMode,
        available: f64,
        dropped: usize,
    ) -> (usize, usize) {
        let count = clusters.len();
        let width = |range: Range<usize>| clusters[range].iter().map(|(_, w)| w).sum::<f64>();
        match mode {
            TextEllipsizeMode::Start => {
                let mut first = 0;
                while first < count && width(first..count) > available {
                    first += 1;
                }
                (0, (first + dropped).min(count))
            }
            TextEllipsizeMode::Middle => {
                let mut low = count / 2;
                let mut high = low;
                while (width(0..low) + width(high..count) > available || high - low < dropped)
                    && (low > 0 || high < count)
                {
                    if low > 0 && (high == count || width(0..low) >= width(high..count)) {
                        low -= 1;
                    } else {
                        high += 1;
                    }
                }
                (low, high)
            }
            _ => {
                let mut last = count;
                while last > 0 && width(0..last) > available {
                    last -= 1;
                }
                (last.saturating_sub(dropped), count)
            }
        }
    }

    // Pango ellipsization of a paragraph's last permitted line: drop clusters until the kept text
    // and marker fit, keeping only the marker when nothing fits.
    fn ellipsized(
        &self,
        range: Range<usize>,
        mode: TextEllipsizeMode,
    ) -> Result<ItemizedTextLine, ItemizedTextError> {
        let full = self.shape(range.clone(), false)?;
        let width = self.options.width.ok_or_else(invalid_metrics)?;
        if full.width() <= width || range.is_empty() {
            return Ok(full);
        }
        let clusters = self.cluster_widths(&full, range.clone())?;
        let count = clusters.len();
        let probe = self.ellipsis_part(range.start..range.start)?;
        let marker = probe.pen_span[1] - probe.pen_span[0];
        let available = (width - marker).max(0.0);
        let mut dropped = 0;
        loop {
            let (low, high) = Self::ellipsis_cut(&clusters, mode, available, dropped);
            let prefix_end = low
                .checked_sub(1)
                .map_or(range.start, |last| clusters[last].0.end);
            let suffix_start = clusters
                .get(high)
                .map_or(range.end, |(scalars, _)| scalars.start);
            let line = self.ellipsized_line(range.clone(), prefix_end..suffix_start)?;
            if line.width() <= width || (low == 0 && high == count) {
                return Ok(line);
            }
            dropped += 1;
        }
    }

    // One display line from the kept logical ranges around an omitted range and its marker part,
    // in visual order for the paragraph direction.
    fn ellipsized_line(
        &self,
        range: Range<usize>,
        omitted: Range<usize>,
    ) -> Result<ItemizedTextLine, ItemizedTextError> {
        let mut pieces = Vec::new();
        for kept in [range.start..omitted.start, omitted.end..range.end] {
            if kept.is_empty() {
                pieces.push(Vec::new());
                continue;
            }
            let line = ItemizedTextLine::from_resolved(
                self.font_map,
                self.description,
                self.itemization.clone(),
                kept,
                self.options,
                self.configuration,
                self.spans,
                self.controls,
                false,
            )?;
            pieces.push(line.parts);
        }
        let marker = self.ellipsis_part(omitted)?;
        let suffix = pieces.pop().unwrap_or_default();
        let prefix = pieces.pop().unwrap_or_default();
        let rtl = self.itemization.paragraph_direction()
            == crate::text_bidi::TextBidiDirection::RightToLeft;
        let mut parts = Vec::with_capacity(prefix.len() + suffix.len() + 1);
        if rtl {
            parts.extend(suffix);
            parts.push(marker);
            parts.extend(prefix);
        } else {
            parts.extend(prefix);
            parts.push(marker);
            parts.extend(suffix);
        }
        ItemizedTextLine::assemble(
            self.itemization.clone(),
            range,
            self.font_map,
            parts,
            self.options,
            self.spans,
            self.controls,
        )
    }

    fn line(&self, range: Range<usize>) -> Result<ItemizedTextLine, ItemizedTextError> {
        let full = self.shape(range.clone(), false)?;
        if self.options.width.is_none_or(|width| full.width() <= width) {
            return Ok(full);
        }
        if self.wrap == ShapedTextWrapMode::None {
            return if self.retain_overflow {
                Ok(full)
            } else {
                Err(ItemizedTextError::Layout(TextLayoutError::LineTooWide))
            };
        }
        let mut first = range.end;
        if matches!(
            self.wrap,
            ShapedTextWrapMode::Word | ShapedTextWrapMode::WordCluster
        ) {
            let words = self.cuts(range.clone(), true)?;
            first = words.first().copied().unwrap_or(range.end);
            if let Some(line) = self.choose(range.clone(), &words, &full)? {
                return Ok(line);
            }
        }
        if matches!(
            self.wrap,
            ShapedTextWrapMode::Cluster | ShapedTextWrapMode::WordCluster
        ) {
            let clusters = self.cuts(range.clone(), false)?;
            first = clusters.first().copied().unwrap_or(range.end);
            if let Some(line) = self.choose(range.clone(), &clusters, &full)? {
                return Ok(line);
            }
        }
        if !self.retain_overflow {
            return Err(ItemizedTextError::Layout(TextLayoutError::LineTooWide));
        }
        if first == range.end {
            Ok(full)
        } else {
            self.shape(range.start..first, true)
        }
    }
}

// Attribute spans, ellipsis and control policy of an attributed layout; plain layouts use none.
#[derive(Default)]
struct ItemizedAttributes {
    spans: Vec<ItemizedTextSpan>,
    ellipsis: Option<TextEllipsisOptions>,
    controls: ItemizedControlPolicy,
}

/// Original spans qualify each positioned line. U+2028 forces a line in the same paragraph;
/// CR/LF/CRLF/U+2029 retire it. Overflow records geometry under clipping policy.
pub struct ItemizedTextLayoutLine {
    pub source: Range<usize>,
    pub hard_break: Option<Range<usize>>,
    pub soft_break: bool,
    pub width_overflow: bool,
    pub body: ItemizedTextLine,
}

pub struct ItemizedTextLayout {
    text: String,
    wrap: ShapedTextWrapMode,
    retain_overflow: bool,
    lines: Vec<ItemizedTextLayoutLine>,
    options: ItemizedTextLineOptions,
    line_spacing: f64,
    height: f64,
    width: f64,
}

impl ItemizedTextLayout {
    /// Retain mixed-font paragraphs and original feature/source ranges. Natural layout allows
    /// overflow; wrapped constructors distinguish strict fit from explicit clipping.
    pub fn from_text(
        font_map: &crate::font_chooser::FontMap,
        description: &crate::text_attributes::TextFontDescription,
        text: &str,
        options: ItemizedTextLineOptions,
        line_spacing: f64,
        configuration: &TextShapingConfig,
    ) -> Result<Self, ItemizedTextError> {
        Self::build(
            font_map,
            description,
            text,
            options,
            line_spacing,
            ShapedTextWrapMode::None,
            true,
            configuration,
            &ItemizedAttributes::default(),
        )
    }

    /// Attributed layout; spans cover the text in order. Overflow is kept for clipping; ellipsis
    /// marks each paragraph's last permitted line with U+2026 in the first omitted byte's span.
    pub fn from_attributed_text(
        font_map: &crate::font_chooser::FontMap,
        description: &crate::text_attributes::TextFontDescription,
        text: &str,
        spans: &[ItemizedTextSpan],
        options: ItemizedTextLineOptions,
        line_spacing: f64,
        wrap: ShapedTextWrapMode,
        ellipsis: Option<TextEllipsisOptions>,
        configuration: &TextShapingConfig,
    ) -> Result<Self, ItemizedTextError> {
        Self::from_attributed_text_with_controls(
            font_map,
            description,
            text,
            spans,
            options,
            line_spacing,
            wrap,
            ellipsis,
            configuration,
            ItemizedControlPolicy::default(),
        )
    }

    /// Attributed layout whose tabs and, in single paragraph mode, separators follow controls.
    pub fn from_attributed_text_with_controls(
        font_map: &crate::font_chooser::FontMap,
        description: &crate::text_attributes::TextFontDescription,
        text: &str,
        spans: &[ItemizedTextSpan],
        options: ItemizedTextLineOptions,
        line_spacing: f64,
        wrap: ShapedTextWrapMode,
        ellipsis: Option<TextEllipsisOptions>,
        configuration: &TextShapingConfig,
        controls: ItemizedControlPolicy,
    ) -> Result<Self, ItemizedTextError> {
        let mut next = 0;
        for span in spans {
            if span.bytes.start != next
                || span.bytes.end < span.bytes.start
                || span.bytes.end > text.len()
                || !text.is_char_boundary(span.bytes.end)
            {
                return Err(invalid_metrics());
            }
            next = span.bytes.end;
        }
        if next != text.len() && !spans.is_empty() {
            return Err(invalid_metrics());
        }
        if let Some(ellipsis) = ellipsis {
            ellipsis
                .validate(options.width.unwrap_or(f64::NAN), true)
                .map_err(ItemizedTextError::Layout)?;
        }
        let attributes = ItemizedAttributes {
            spans: spans.to_vec(),
            ellipsis: ellipsis.filter(|ellipsis| ellipsis.mode != TextEllipsizeMode::None),
            controls,
        };
        Self::build(
            font_map,
            description,
            text,
            options,
            line_spacing,
            wrap,
            true,
            configuration,
            &attributes,
        )
    }

    pub fn from_text_wrapped(
        font_map: &crate::font_chooser::FontMap,
        description: &crate::text_attributes::TextFontDescription,
        text: &str,
        options: ItemizedTextLineOptions,
        line_spacing: f64,
        wrap: ShapedTextWrapMode,
        configuration: &TextShapingConfig,
    ) -> Result<Self, ItemizedTextError> {
        Self::build(
            font_map,
            description,
            text,
            options,
            line_spacing,
            wrap,
            false,
            configuration,
            &ItemizedAttributes::default(),
        )
    }

    pub fn from_text_wrapped_clipped(
        font_map: &crate::font_chooser::FontMap,
        description: &crate::text_attributes::TextFontDescription,
        text: &str,
        options: ItemizedTextLineOptions,
        line_spacing: f64,
        wrap: ShapedTextWrapMode,
        configuration: &TextShapingConfig,
    ) -> Result<Self, ItemizedTextError> {
        Self::build(
            font_map,
            description,
            text,
            options,
            line_spacing,
            wrap,
            true,
            configuration,
            &ItemizedAttributes::default(),
        )
    }

    fn build(
        font_map: &crate::font_chooser::FontMap,
        description: &crate::text_attributes::TextFontDescription,
        text: &str,
        options: ItemizedTextLineOptions,
        line_spacing: f64,
        wrap: ShapedTextWrapMode,
        retain_overflow: bool,
        configuration: &TextShapingConfig,
        attributes: &ItemizedAttributes,
    ) -> Result<Self, ItemizedTextError> {
        if !line_spacing.is_finite() || line_spacing < 0.0 {
            return Err(invalid_metrics());
        }
        let mut lines = Vec::new();
        let mut top = options.origin.y();
        let mut width = 0.0f64;
        let mut paragraph_start = 0;
        let mut fallback =
            crate::text_bidi::layout_base_direction(text).unwrap_or(options.fallback_direction);
        let single_paragraph = attributes.controls.separator_boxes.is_some();
        loop {
            let (paragraph_end, separator) = if single_paragraph {
                (text.len(), None)
            } else {
                next_text_break(text, paragraph_start, false)
            };
            let bytes = paragraph_start..paragraph_end;
            let paragraph = &text[bytes.clone()];
            let in_paragraph = |source| ItemizedTextError::Paragraph {
                bytes: bytes.clone(),
                source: Box::new(source),
            };
            let paragraph_configuration =
                copy_shaping_configuration(configuration, text, bytes.clone())?;
            let detected = options.base.unwrap_or_else(|| {
                crate::text_bidi::layout_base_direction(paragraph).unwrap_or(fallback)
            });
            let itemization = Arc::new(
                if single_paragraph {
                    TextItemization::resolve_single_paragraph(paragraph, Some(detected), detected)
                } else {
                    TextItemization::resolve_with_fallback(paragraph, Some(detected), detected)
                }
                .map_err(|source| in_paragraph(ItemizedTextError::Itemization(source)))?,
            );
            if options.base.is_none() {
                fallback = detected;
            }
            let spans = paragraph_spans(&attributes.spans, text, bytes.clone())?;
            let mut flow = ItemizedLineFlow {
                font_map,
                description,
                itemization: itemization.clone(),
                configuration: &paragraph_configuration,
                options,
                wrap,
                retain_overflow,
                spans: &spans,
                controls: &attributes.controls,
            };
            let mut line_start = 0;
            let mut paragraph_lines = 0;
            loop {
                let forced_end = paragraph[line_start..]
                    .find('\u{2028}')
                    .filter(|_| !single_paragraph)
                    .map_or(paragraph.len(), |offset| line_start + offset);
                let scalar_bytes = itemization.bidi.scalar_bytes();
                let scalar_start = scalar_bytes
                    .binary_search(&line_start)
                    .map_err(|_| invalid_metrics())?;
                let scalar_end = scalar_bytes
                    .binary_search(&forced_end)
                    .map_err(|_| invalid_metrics())?;
                flow.options.origin = PathPoint::new(options.origin.x(), top)?;
                paragraph_lines += 1;
                let last_permitted = attributes.ellipsis.is_some_and(|ellipsis| {
                    ellipsis
                        .maximum_lines_per_paragraph
                        .is_some_and(|maximum| paragraph_lines >= maximum)
                });
                let body = match attributes.ellipsis {
                    Some(ellipsis) if last_permitted => {
                        let paragraph_end = scalar_bytes.len() - 1;
                        flow.ellipsized(scalar_start..paragraph_end, ellipsis.mode)
                    }
                    _ => flow.line(scalar_start..scalar_end),
                }
                .map_err(in_paragraph)?;
                let line_end = body.paragraph_byte_range().end;
                let soft_break = line_end < forced_end && !last_permitted;
                width = width.max(body.width());
                top += body.height() + body.line_metrics().line_gap.max(0.0) + line_spacing;
                if !top.is_finite() {
                    return Err(invalid_metrics());
                }
                let hard_break = if soft_break || last_permitted && line_end < paragraph.len() {
                    None
                } else if line_end < paragraph.len() {
                    Some(
                        paragraph_start + line_end
                            ..paragraph_start + line_end + '\u{2028}'.len_utf8(),
                    )
                } else {
                    separator.clone()
                };
                let next = hard_break.as_ref().map(|range| range.end - paragraph_start);
                lines.push(ItemizedTextLayoutLine {
                    source: paragraph_start + line_start..paragraph_start + line_end,
                    hard_break,
                    soft_break,
                    width_overflow: options.width.is_some_and(|width| body.width() > width),
                    body,
                });
                if line_end == paragraph.len() || last_permitted {
                    break;
                }
                line_start = next.unwrap_or(line_end);
            }
            if let Some(separator) = separator {
                paragraph_start = separator.end;
            } else {
                break;
            }
        }
        if options.width.is_none() && options.alignment != TextLineAlignment::Start {
            for line in &mut lines {
                line.body.align_in_place(width, options.alignment)?;
            }
        }
        let last = lines.last().ok_or_else(invalid_metrics)?;
        let height = last.body.options().origin.y() - options.origin.y() + last.body.height();
        Ok(Self {
            text: text.to_owned(),
            wrap,
            retain_overflow,
            lines,
            options,
            line_spacing,
            height,
            width,
        })
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn lines(&self) -> &[ItemizedTextLayoutLine] {
        &self.lines
    }

    pub fn options(&self) -> ItemizedTextLineOptions {
        self.options
    }

    pub fn line_spacing(&self) -> f64 {
        self.line_spacing
    }

    pub fn wrap(&self) -> ShapedTextWrapMode {
        self.wrap
    }

    pub fn retains_width_overflow(&self) -> bool {
        self.retain_overflow
    }

    pub fn is_wrapped(&self) -> bool {
        self.lines.iter().any(|line| line.soft_break)
    }

    /// Expand soft lines across their actual visual script/font items. Paragraph
    /// final and forced-break lines retain natural advances; no reshaping occurs.
    pub fn justified(mut self) -> Result<Self, ItemizedTextError> {
        let Some(width) = self.options.width else {
            return Ok(self);
        };
        for line in &mut self.lines {
            if line.soft_break {
                line.body.justify_in_place(width)?;
                line.width_overflow = line.body.width() > width;
            }
        }
        self.width = self
            .lines
            .iter()
            .map(|line| line.body.width())
            .fold(0.0, f64::max);
        Ok(self)
    }

    pub fn width(&self) -> f64 {
        self.width
    }

    pub fn height(&self) -> f64 {
        self.height
    }

    pub fn vector_fills(
        &self,
        flatten: FlattenOptions,
        color: ProfiledColor,
    ) -> Result<Vec<VectorFill>, ItemizedTextError> {
        let mut fills = Vec::new();
        for line in &self.lines {
            fills.extend(line.body.vector_fills(flatten, color)?);
        }
        Ok(fills)
    }
}

fn next_text_break(
    text: &str,
    start: usize,
    include_line_separator: bool,
) -> (usize, Option<Range<usize>>) {
    let delimiter = text[start..].char_indices().find(|(_, scalar)| {
        matches!(scalar, '\n' | '\r' | '\u{2029}')
            || include_line_separator && *scalar == '\u{2028}'
    });
    let end = delimiter.map_or(text.len(), |(offset, _)| start + offset);
    let separator = delimiter.map(|(_, scalar)| {
        let mut after = end + scalar.len_utf8();
        if scalar == '\r' && text.as_bytes().get(after) == Some(&b'\n') {
            after += 1;
        }
        end..after
    });
    (end, separator)
}

/// Shared literal None/Start/Middle/End policy; no second widget enum is defined.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TextEllipsizeMode {
    #[default]
    None,
    Start,
    Middle,
    End,
}
const ELLIPSIS_MARKER: &str = "\u{2026}";
pub const TEXT_TAB_DEFAULT_SPACES: &str = "        ";
pub const TEXT_TAB_FALLBACK_INTERVAL: f64 = 50.0;
const TEXT_TAB_DEFAULT_SPACE_COUNT: f64 = 8.0;
const TEXT_TAB_EXPLICIT_MINIMUM_GAP: f64 = 1.0 / crate::text_run::TEXT_LAYOUT_UNITS as f64;

fn measure_default_tab_interval(
    font: &Arc<Font>,
    options: ShapedTextLayoutOptions,
    configuration: &TextShapingConfig,
) -> Result<f64, TextLayoutError> {
    let mut measure = configuration.clone();
    measure.letter_spacing = None;
    measure.features.clear();
    let zero = PathPoint::new(0.0, 0.0)
        .map_err(|error| TextLayoutError::Run(TextRunError::Path(error)))?;
    let spaces = ShapedTextRun::from_text(
        font.clone(),
        TEXT_TAB_DEFAULT_SPACES,
        ShapedTextRunOptions {
            baseline: zero,
            font_size: options.font_size,
            direction: TextShapeDirection::LeftToRight,
            missing_glyphs: options.missing_glyphs,
        },
        &measure,
    )?;
    Ok(spaces.advance()[0])
}

// Source tab geometry in logical pixels: absent and empty arrays differ (only absent needs a full
// space before the next stop). Positions keep caller order.
#[derive(Clone, Debug)]
pub struct TextTabStops {
    positions: Vec<f64>,
    details: Vec<crate::text_attributes::TextTabDetail>,
    default_interval: f64,
    explicit: bool,
    default_decimal: Option<char>,
}

#[derive(Clone, Copy, Debug)]
pub struct TextTabPlacement {
    pub position: f64,
    pub advance: f64,
    pub index: usize,
    pub alignment: crate::text_attributes::TextTabAlignment,
    pub decimal: Option<char>,
}

#[derive(Clone, Copy, Debug)]
pub struct TextTabAdjustment {
    pub before: f64,
    pub after: f64,
}

// Following items shrink the retained tab until its alignment target; Clone lets a wrap probe
// discard its speculative suffix. A found decimal or zero width closes the field.
#[derive(Clone, Copy, Debug)]
pub struct TextTabField {
    placement: TextTabPlacement,
    consumed: f64,
    advance: f64,
    active: bool,
}

impl TextTabField {
    pub fn new(placement: TextTabPlacement) -> Result<Self, TextLayoutError> {
        let consumed = placement.position - placement.advance;
        if !placement.position.is_finite()
            || !placement.advance.is_finite()
            || placement.advance < 0.0
            || !consumed.is_finite()
        {
            return Err(TextLayoutError::InvalidMetrics);
        }
        if placement.alignment == crate::text_attributes::TextTabAlignment::Decimal
            && placement.decimal.is_none()
        {
            return Err(TextLayoutError::TabDecimalUnavailable);
        }
        Ok(Self {
            placement,
            consumed,
            advance: placement.advance,
            active: placement.advance != 0.0,
        })
    }

    pub fn advance(&self) -> f64 {
        self.advance
    }

    /// Right, center and decimal fields shrink for following items; left fields never do.
    pub fn is_aligned(&self) -> bool {
        self.placement.alignment != crate::text_attributes::TextTabAlignment::Left
    }

    pub fn push_run(&mut self, run: &ShapedTextRun) -> Result<TextTabAdjustment, TextLayoutError> {
        if run.advance()[1] != 0.0 {
            return Err(TextLayoutError::InvalidShapedFlow);
        }
        let prefix = if self.active
            && self.placement.alignment == crate::text_attributes::TextTabAlignment::Decimal
        {
            Some(
                run.decimal_prefix(
                    self.placement
                        .decimal
                        .ok_or(TextLayoutError::TabDecimalUnavailable)?,
                )?,
            )
        } else {
            None
        };
        self.push(run.advance()[0], prefix)
    }

    pub fn push_object(
        &mut self,
        scalar: char,
        advance: f64,
    ) -> Result<TextTabAdjustment, TextLayoutError> {
        let decimal = self.placement.decimal == Some(scalar);
        let prefix = if decimal {
            crate::text_run::TextDecimalPrefix {
                advance: (crate::text_run::text_layout_units(advance)? / 2) as f64
                    / f64::from(crate::text_run::TEXT_LAYOUT_UNITS),
                found: true,
            }
        } else {
            crate::text_run::TextDecimalPrefix {
                advance,
                found: false,
            }
        };
        self.push(advance, Some(prefix))
    }

    fn push(
        &mut self,
        width: f64,
        prefix: Option<crate::text_run::TextDecimalPrefix>,
    ) -> Result<TextTabAdjustment, TextLayoutError> {
        let before = self.advance;
        if !self.active {
            return Ok(TextTabAdjustment {
                before,
                after: before,
            });
        }
        use crate::text_attributes::TextTabAlignment;
        let mut found = false;
        let contribution = match self.placement.alignment {
            TextTabAlignment::Left => 0.0,
            TextTabAlignment::Right => width,
            TextTabAlignment::Center => {
                (crate::text_run::text_layout_units(width)? / 2) as f64
                    / f64::from(crate::text_run::TEXT_LAYOUT_UNITS)
            }
            TextTabAlignment::Decimal => {
                let prefix = prefix.ok_or(TextLayoutError::InvalidMetrics)?;
                found = prefix.found;
                prefix.advance
            }
        };
        let consumed = self.consumed + contribution;
        let advance = (self.placement.position - consumed).max(0.0);
        if !width.is_finite() || !consumed.is_finite() || !advance.is_finite() {
            return Err(TextLayoutError::InvalidMetrics);
        }
        self.consumed = consumed;
        self.advance = advance;
        self.active = !found && advance != 0.0;
        Ok(TextTabAdjustment {
            before,
            after: advance,
        })
    }
}

impl TextTabStops {
    /// Pango's default stops: every eight spaces of the font at its em size.
    pub fn default_for_font(
        font: &Arc<Font>,
        font_size: f64,
        missing_glyphs: MissingGlyphPolicy,
        configuration: &TextShapingConfig,
    ) -> Result<Self, TextLayoutError> {
        let mut options = ShapedTextLayoutOptions::new(
            PathPoint::new(0.0, 0.0)?,
            0.0,
            font_size,
            TextShapeDirection::LeftToRight,
        );
        options.missing_glyphs = missing_glyphs;
        Self::from_array(
            None,
            measure_default_tab_interval(font, options, configuration)?,
        )
    }

    pub fn from_array(
        array: Option<&crate::text_attributes::TextTabArray>,
        measured_eight_spaces: f64,
    ) -> Result<Self, TextLayoutError> {
        let mut stops = Self::from_array_with_decimal(array, measured_eight_spaces, None)?;
        if stops.details.iter().any(|detail| {
            detail.alignment == crate::text_attributes::TextTabAlignment::Decimal
                && detail.decimal.is_none()
        }) {
            stops.default_decimal = Some(
                crate::localization::runtime_decimal_point().map_err(TextLayoutError::Locale)?,
            );
        }
        Ok(stops)
    }

    pub fn from_array_with_decimal(
        array: Option<&crate::text_attributes::TextTabArray>,
        measured_eight_spaces: f64,
        default_decimal: Option<char>,
    ) -> Result<Self, TextLayoutError> {
        let positions = array.map(|array| {
            let divisor = if array.positions_in_pixels {
                1.0
            } else {
                f64::from(crate::text_attributes::TEXT_FONT_SCALE)
            };
            array
                .positions
                .iter()
                .map(|position| f64::from(*position) / divisor)
                .collect::<Vec<_>>()
        });
        let mut stops = Self::new(positions.as_deref(), measured_eight_spaces)?;
        stops.default_decimal = default_decimal.filter(|decimal| *decimal != '\0');
        if let Some(array) = array {
            stops
                .details
                .extend((0..array.positions.len()).map(|index| array.detail(index)));
        }
        Ok(stops)
    }

    pub fn new(
        positions: Option<&[f64]>,
        measured_eight_spaces: f64,
    ) -> Result<Self, TextLayoutError> {
        if !measured_eight_spaces.is_finite()
            || positions.is_some_and(|positions| {
                positions
                    .iter()
                    .any(|value| !value.is_finite() || *value < 0.0)
            })
        {
            return Err(TextLayoutError::InvalidMetrics);
        }
        Ok(Self {
            positions: positions.unwrap_or_default().to_vec(),
            details: Vec::new(),
            explicit: positions.is_some(),
            default_decimal: None,
            default_interval: if measured_eight_spaces > 0.0 {
                measured_eight_spaces
            } else {
                TEXT_TAB_FALLBACK_INTERVAL
            },
        })
    }

    pub fn advance(
        &self,
        current: f64,
        indent: f64,
        first_index: usize,
    ) -> Result<(f64, usize), TextLayoutError> {
        let placement = self.placement(current, indent, first_index)?;
        if placement.alignment != crate::text_attributes::TextTabAlignment::Left {
            return Err(TextLayoutError::InvalidMetrics);
        }
        Ok((placement.advance, placement.index))
    }

    pub fn placement(
        &self,
        current: f64,
        indent: f64,
        first_index: usize,
    ) -> Result<TextTabPlacement, TextLayoutError> {
        if !current.is_finite() || !indent.is_finite() || indent < 0.0 {
            return Err(TextLayoutError::InvalidMetrics);
        }
        let minimum = current
            + indent
            + if self.explicit {
                TEXT_TAB_EXPLICIT_MINIMUM_GAP
            } else {
                self.default_interval / TEXT_TAB_DEFAULT_SPACE_COUNT
            };
        if !minimum.is_finite() {
            return Err(TextLayoutError::InvalidMetrics);
        }
        for index in first_index..self.positions.len() {
            if self.positions[index] >= minimum {
                return Ok(self.describe_placement(index, self.positions[index] - indent, current));
            }
        }
        let (origin, gap, base) = match self.positions.as_slice() {
            [] => (0.0, self.default_interval, 0),
            positions => {
                let last = positions[positions.len() - 1];
                let previous = if positions.len() > 1 {
                    positions[positions.len() - 2]
                } else {
                    0.0
                };
                (
                    last,
                    if last > previous {
                        last - previous
                    } else {
                        self.default_interval
                    },
                    positions.len() - 1,
                )
            }
        };
        let steps = ((minimum - origin) / gap).ceil().max(0.0);
        if !steps.is_finite() || steps > usize::MAX as f64 {
            return Err(TextLayoutError::InvalidMetrics);
        }
        let mut index = base
            .saturating_add(steps as usize)
            .max(first_index)
            .max(self.positions.len());
        let mut position = origin + (index - base) as f64 * gap;
        if position < minimum {
            index += 1;
            position = origin + (index - base) as f64 * gap;
        }
        let advance = position - indent - current;
        if !position.is_finite() || advance <= 0.0 {
            return Err(TextLayoutError::InvalidMetrics);
        }
        Ok(self.describe_placement(index, position - indent, current))
    }

    fn describe_placement(&self, index: usize, position: f64, current: f64) -> TextTabPlacement {
        let detail = self
            .details
            .get(index)
            .copied()
            .or_else(|| self.details.last().copied())
            .unwrap_or_default();
        TextTabPlacement {
            position,
            advance: position - current,
            index,
            alignment: detail.alignment,
            decimal: detail.decimal.or(self.default_decimal),
        }
    }
}

/// Explicit ellipsis and optional positive per-paragraph line cap (ignored for None). Strict
/// constructors need positive width and a fitting U+2026; clipped ones admit zero width.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextEllipsisOptions {
    pub mode: TextEllipsizeMode,
    /// Maximum retained lines in each hard-break paragraph, or explicit unlimited.
    pub maximum_lines_per_paragraph: Option<usize>,
}

#[derive(Clone, Copy)]
struct LayoutFit {
    ellipsis: Option<TextEllipsisOptions>,
    retain_overflow: bool,
}

impl LayoutFit {
    const STRICT: Self = Self {
        ellipsis: None,
        retain_overflow: false,
    };
    const CLIPPED: Self = Self {
        ellipsis: None,
        retain_overflow: true,
    };
}

impl TextEllipsisOptions {
    fn validate(self, width: f64, retain_marker: bool) -> Result<(), TextLayoutError> {
        if self.mode != TextEllipsizeMode::None
            && (!width.is_finite()
                || width < 0.0
                || (!retain_marker && width == 0.0)
                || self.maximum_lines_per_paragraph == Some(0))
        {
            return Err(TextLayoutError::InvalidMetrics);
        }
        Ok(())
    }

    fn fit(self, retain_overflow: bool) -> LayoutFit {
        LayoutFit {
            ellipsis: (self.mode != TextEllipsizeMode::None).then_some(self),
            retain_overflow,
        }
    }
}

/// Exact mapping of candidate-display bytes. Synthetic ellipsis has no original
/// range; retained prefixes/suffixes preserve their document UTF8 byte ranges.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextEllipsisSegment {
    pub display: Range<usize>,
    /// Original document bytes, absent for the inserted marker.
    pub source: Option<Range<usize>>,
}

/// One collapsed source extent stays owned by layout.text and this provenance; no removed byte is a
/// rendered glyph.
#[derive(Clone, Debug, PartialEq)]
pub struct TextLineEllipsis {
    pub mode: TextEllipsizeMode,
    pub original: Range<usize>,
    pub omitted: Range<usize>,
    /// Ordered display/source mapping: prefix, marker and suffix.
    pub segments: Vec<TextEllipsisSegment>,
    /// A clipped constructor retained the marker wider than the requested span.
    pub marker_overflow: bool,
    /// Candidates actually measured for this line, the marker-only probe included.
    pub measured_candidates: usize,
    /// The refinement bound stopped the search before its bracket closed; the retained
    /// length is the best verified fit found, never a claimed maximum.
    pub search_limited: bool,
}

/// Width-estimated retention refinements one collapsed line may measure after the marker.
pub const MAX_ELLIPSIS_REFINEMENTS: usize = 16;

/// Fractional underline top relative to the baseline in screen-down logical units.
/// Thickness is strictly positive; no pixel snapping or guessed fallback occurs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextUnderlineMetrics {
    top_offset: f64,
    thickness: f64,
}

impl TextUnderlineMetrics {
    /// Validate finite logical geometry independently of font metrics.
    pub fn new(top_offset: f64, thickness: f64) -> Result<Self, TextLayoutError> {
        if !top_offset.is_finite() || !thickness.is_finite() || thickness <= 0.0 {
            return Err(TextLayoutError::InvalidUnderlineMetrics);
        }
        Ok(Self {
            top_offset,
            thickness,
        })
    }

    pub const fn top_offset(self) -> f64 {
        self.top_offset
    }

    pub const fn thickness(self) -> f64 {
        self.thickness
    }
}

/// Font styles use optional static post metrics (Low moves below ink); line variants keep distinct
/// style identity. Explicit keeps caller metrics.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TextUnderlineSource {
    Font,
    FontLow,
    FontDouble,
    FontError,
    FontLine,
    FontDoubleLine,
    FontErrorLine,
    Explicit(TextUnderlineMetrics),
}

/// Sorted, nonoverlapping UTF8 source intervals overriding the default decoration.
/// A retained cluster must fit one style interval; this API does not split glyphs.
#[derive(Clone, Debug, PartialEq)]
pub struct TextUnderlineSpan {
    pub bytes: Range<usize>,
    pub source: TextUnderlineSource,
    pub color: ProfiledColor,
}

/// One requested original scalar's actual retained-cluster treatment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextUnderlineMarkKind {
    /// No retained glyph contains the scalar, including separators or omitted input.
    NotDisplayed,
    /// A cluster crosses original/synthetic segments and cannot be separated safely.
    MixedCluster,
    /// The associated actual pen interval has zero width.
    ZeroAdvance,
    /// Content clipping removes the entire underline rectangle.
    Clipped,
    Rendered,
}

/// Original scalar/index and UTF8 byte-range provenance. Duplicate requests
/// and marks in one cluster share the same fills range instead of darkening twice.
#[derive(Clone, Debug, PartialEq)]
pub struct TextUnderlineMark {
    pub scalar_index: usize,
    pub source: Range<usize>,
    pub line: Option<usize>,
    /// Actual candidate-display cluster extent, including mixed segments.
    pub display_cluster: Option<Range<usize>>,
    /// Original extent only when the whole cluster maps into one retained segment.
    pub source_cluster: Option<Range<usize>>,
    /// Corresponding prepared fills, empty when no primitive is admitted.
    pub fills: Range<usize>,
    pub kind: TextUnderlineMarkKind,
    pub underline_source: Option<TextUnderlineSource>,
    pub metrics: Option<TextUnderlineMetrics>,
}

/// Owned requested policy, resolved metrics and one record per mark. Summary metrics exist only
/// when all marks share them.
#[derive(Clone, Debug, PartialEq)]
pub struct TextUnderlineReport {
    pub source: TextUnderlineSource,
    pub metrics: Option<TextUnderlineMetrics>,
    /// Exact per-sample content clip, including exclusive maximum edges.
    pub clip: VectorClipRect,
    pub marks: Vec<TextUnderlineMark>,
}

/// Prepared fractional source-over rectangle/ribbon geometry with mark provenance.
/// Adjacent clusters with one style share a run geometry and fill range.
#[derive(Debug)]
pub struct TextUnderlinePaint {
    /// Clipped fill geometry; clipped_fills retains exclusive sample edges.
    pub fills: Vec<VectorFill>,
    pub report: TextUnderlineReport,
}

impl TextUnderlinePaint {
    /// Share owned paths with the exact content clip for CPU/Vulkan sample coverage.
    pub fn clipped_fills(&self) -> Vec<VectorClippedFill> {
        self.fills
            .iter()
            .map(|fill| fill.clone().with_clip(self.report.clip))
            .collect()
    }
}

/// Explicit scalar-order wrapping; Unicode word/line-break algorithms are absent.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TextWrapMode {
    /// Keep each hard-break paragraph on one line; an overwide line fails.
    #[default]
    None,
    /// Break at scalar boundaries, including inside grapheme sequences.
    Character,
    /// Break at whitespace runs, omitting their display; overwide words fail.
    Word,
    /// Prefer whitespace, falling back to scalar boundaries for long words.
    WordCharacter,
}

/// Explicit physical left-to-right alignment within the supplied width.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TextLineAlignment {
    #[default]
    Start,
    Center,
    End,
}

impl TextLineAlignment {
    fn fraction(self) -> f64 {
        match self {
            Self::Start => 0.0,
            Self::Center => 0.5,
            Self::End => 1.0,
        }
    }
}

/// Immutable layout inputs in caller logical coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextLayoutOptions {
    /// Top-left line-box origin, rather than first baseline.
    pub origin: PathPoint,
    /// Finite nonnegative line width; zero allows empty/zero-advance runs only.
    pub width: f64,
    pub font_size: f64,
    pub missing_glyphs: MissingGlyphPolicy,
    pub kerning: TextKerningPolicy,
    pub wrap: TextWrapMode,
    pub alignment: TextLineAlignment,
    /// Finite nonnegative extra baseline spacing. Negative raw font line gaps
    /// are clamped to zero; this explicit toolkit policy avoids overlapping boxes.
    pub line_spacing: f64,
}

impl TextLayoutOptions {
    /// Default unwrapped physical-left layout, without missing-glyph substitution.
    pub const fn new(origin: PathPoint, width: f64, font_size: f64) -> Self {
        Self {
            origin,
            width,
            font_size,
            missing_glyphs: MissingGlyphPolicy::Reject,
            kerning: TextKerningPolicy::Disabled,
            wrap: TextWrapMode::None,
            alignment: TextLineAlignment::Start,
            line_spacing: 0.0,
        }
    }
}

/// Rejected layout input or original mapping/outline failure.
#[derive(Debug)]
pub enum TextLayoutError {
    Boundary(crate::text_boundaries::CursorBoundaryError),
    Locale(crate::localization::LocaleError),
    TabDecimalUnavailable,
    /// Logical underline values or signed font thickness cannot produce geometry.
    InvalidUnderlineMetrics,
    Decoration(crate::text_attributes::TextAttributeError),
    /// Exact optional font metrics are absent; no guessed fallback is supplied.
    UnderlineMetricsUnavailable,
    InvalidUnderlineSpan {
        source: Range<usize>,
    },
    /// A requested scalar index is outside the retained original text.
    InvalidUnderlineMark {
        scalar_index: usize,
    },
    /// Width/spacing/metrics were nonfinite or outside supported nonnegative domain.
    InvalidMetrics,
    /// A chosen line, word, scalar or unbreakable cluster cannot fit the width.
    LineTooWide,
    /// A shaped run has vertical pen motion unsupported by horizontal line boxes.
    InvalidShapedFlow,
    /// Candidate mapping/shaping failed; offsets refer to its mapped display bytes,
    /// whose exact original/synthetic provenance is retained alongside the cause.
    EllipsisRun {
        error: TextRunError,
        /// Candidate mapping, including omitted source and synthetic marker.
        provenance: TextLineEllipsis,
    },
    /// Original TextRun error; mapping offsets are translated to source coordinates.
    Run(TextRunError),
}

impl std::fmt::Display for TextLayoutError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "text layout failed: {self:?}")
    }
}

impl std::error::Error for TextLayoutError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Boundary(error) => Some(error),
            Self::Locale(error) => Some(error),
            Self::Decoration(error) => Some(error),
            Self::Run(error) | Self::EllipsisRun { error, .. } => Some(error),
            _ => None,
        }
    }
}

/// One immutable positioned line and its byte ownership in the original source.
pub struct TextLayoutLine {
    run: TextRun,
    source: Range<usize>,
    hard_break: Option<Range<usize>>,
    ellipsis: Option<TextLineEllipsis>,
}

impl TextLayoutLine {
    pub fn run(&self) -> &TextRun {
        &self.run
    }

    /// Original consumed extent excluding hard breaks. Wrapped spaces retain
    /// glyph provenance; ellipsis gives the retained/omitted/synthetic display map.
    pub fn source_range(&self) -> Range<usize> {
        self.source.clone()
    }

    /// Original LF/CR/CRLF/U+2028/U+2029 separator following the paragraph's last line.
    pub fn hard_break_range(&self) -> Option<Range<usize>> {
        self.hard_break.clone()
    }

    /// Explicit retained/omitted/synthetic byte provenance, absent for ordinary lines.
    pub fn ellipsis(&self) -> Option<&TextLineEllipsis> {
        self.ellipsis.as_ref()
    }

    /// Original scalar bytes for a retained glyph; synthetic marker glyphs have none.
    pub fn glyph_source_range(&self, index: usize) -> Option<Range<usize>> {
        let glyph = self.run.glyphs().get(index)?;
        cluster_original(
            self.ellipsis.as_ref(),
            self.source.start,
            glyph.byte_start..glyph.byte_end,
        )
    }
}

/// Owned literal text, metrics and positioned line runs. Empty input has
/// one empty line; trailing hard breaks retain their final empty paragraph.
pub struct TextLayout {
    text: String,
    options: TextLayoutOptions,
    alignment_width: f64,
    metrics: TextLineMetrics,
    stride: f64,
    height: f64,
    lines: Vec<TextLayoutLine>,
}

impl TextLayout {
    /// Parse hard breaks and wrap without native text/font services or rendering.
    pub fn from_text(
        font: Arc<Font>,
        text: &str,
        options: TextLayoutOptions,
    ) -> Result<Self, TextLayoutError> {
        Self::build(font, text, options, LayoutFit::STRICT)
    }

    /// Keep an indivisible word/scalar or unwrapped line beyond the width for caller clipping;
    /// spans and source maps stay real.
    pub fn from_text_clipped(
        font: Arc<Font>,
        text: &str,
        options: TextLayoutOptions,
    ) -> Result<Self, TextLayoutError> {
        Self::build(font, text, options, LayoutFit::CLIPPED)
    }

    /// Map U+2026 candidates into scalar glyph runs: start/end cut by scalar, middle
    /// balances counts. Maximal retention and grapheme preservation are not promised.
    pub fn from_text_ellipsized(
        font: Arc<Font>,
        text: &str,
        options: TextLayoutOptions,
        ellipsis: TextEllipsisOptions,
    ) -> Result<Self, TextLayoutError> {
        ellipsis.validate(options.width, false)?;
        Self::build(font, text, options, ellipsis.fit(false))
    }

    /// Retain a marker even at zero width or when it cannot fit; the caller owns final clipping.
    /// Strict constructors stay strict.
    pub fn from_text_ellipsized_clipped(
        font: Arc<Font>,
        text: &str,
        options: TextLayoutOptions,
        ellipsis: TextEllipsisOptions,
    ) -> Result<Self, TextLayoutError> {
        ellipsis.validate(options.width, true)?;
        Self::build(font, text, options, ellipsis.fit(true))
    }

    fn build(
        font: Arc<Font>,
        text: &str,
        options: TextLayoutOptions,
        fit: LayoutFit,
    ) -> Result<Self, TextLayoutError> {
        if !options.width.is_finite()
            || options.width < 0.0
            || !options.line_spacing.is_finite()
            || options.line_spacing < 0.0
        {
            return Err(TextLayoutError::InvalidMetrics);
        }
        let zero = PathPoint::new(0.0, 0.0)?;
        let run_options = TextRunOptions {
            baseline: zero,
            font_size: options.font_size,
            missing_glyphs: options.missing_glyphs,
            kerning: options.kerning,
        };
        let empty = TextRun::from_text(font.clone(), "", run_options)?;
        let (metrics, line_height, stride) =
            line_box_metrics(empty.line_metrics(), options.line_spacing)?;
        let mut lines = Vec::new();
        let mut start = 0;
        loop {
            let (end, separator) = next_text_break(text, start, true);
            let paragraph = TextRun::from_text(font.clone(), &text[start..end], run_options)
                .map_err(|error| TextLayoutError::Run(source_error(error, start)))?;
            append_paragraph(&mut lines, &paragraph, start, options, &font, fit)?;
            lines.last_mut().expect("one paragraph line").hard_break = separator.clone();
            if let Some(separator) = separator {
                start = separator.end;
            } else {
                break;
            }
        }
        let height = line_height + (lines.len() - 1) as f64 * stride;
        if !height.is_finite() {
            return Err(TextLayoutError::InvalidMetrics);
        }
        let layout = Self {
            text: text.to_owned(),
            options,
            alignment_width: options.width,
            metrics,
            stride,
            height,
            lines,
        };
        layout.positioned(options.origin)
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// Construction width and current top-left origin/alignment policy.
    pub const fn options(&self) -> TextLayoutOptions {
        self.options
    }

    /// Current line-alignment box width, independent of construction wrapping width.
    pub const fn line_alignment_width(&self) -> f64 {
        self.alignment_width
    }

    pub fn lines(&self) -> &[TextLayoutLine] {
        &self.lines
    }

    /// Raw font metrics; baseline stride includes explicit gap/spacing policy.
    pub const fn line_metrics(&self) -> TextLineMetrics {
        self.metrics
    }

    pub const fn baseline_stride(&self) -> f64 {
        self.stride
    }

    /// Ascent/descent block extent plus intervening strides, excluding final gap.
    pub const fn height(&self) -> f64 {
        self.height
    }

    /// Prepare mnemonic marks from original display scalar indices; omitted/synthetic characters
    /// give no mark. Rectangles are clipped fractionally.
    pub fn mnemonic_underlines(
        &self,
        positions: &[usize],
        source: TextUnderlineSource,
        clip: VectorClipRect,
        flatten: FlattenOptions,
        color: ProfiledColor,
    ) -> Result<TextUnderlinePaint, TextLayoutError> {
        self.mnemonic_underlines_styled(positions, source, &[], clip, flatten, color)
    }

    pub fn mnemonic_underlines_styled(
        &self,
        positions: &[usize],
        source: TextUnderlineSource,
        styles: &[TextUnderlineSpan],
        clip: VectorClipRect,
        flatten: FlattenOptions,
        color: ProfiledColor,
    ) -> Result<TextUnderlinePaint, TextLayoutError> {
        let font = self.lines[0].run.font();
        let mut operation = UnderlineOperation::new(
            &self.text,
            positions,
            source,
            styles,
            font,
            self.options.font_size,
            clip,
            flatten,
            color,
        )?;
        for (line_index, line) in self.lines.iter().enumerate() {
            for (index, glyph) in line.run.glyphs().iter().enumerate() {
                operation.cluster(
                    line_index,
                    glyph.byte_start..glyph.byte_end,
                    line.glyph_source_range(index),
                    line.ellipsis.as_ref(),
                    [glyph.baseline.x(), glyph.baseline.x() + glyph.advance],
                    line.run.options().baseline.y(),
                    || line.run.glyph_range_ink_bounds(index..index + 1),
                )?;
            }
        }
        operation.finish()
    }

    /// Reposition retained glyphs without remapping or reading font tables again.
    /// A geometry failure consumes this layout and returns no partially moved result.
    pub fn positioned(self, origin: PathPoint) -> Result<Self, TextLayoutError> {
        let width = self.alignment_width;
        let alignment = self.options.alignment;
        self.position_lines(origin, width, alignment)
    }

    /// Reposition lines in an explicit alignment box without changing wrap/ellipsis width or source
    /// maps; width must be finite, nonnegative and fit every advance.
    pub fn positioned_with_line_alignment(
        self,
        origin: PathPoint,
        width: f64,
        alignment: TextLineAlignment,
    ) -> Result<Self, TextLayoutError> {
        if !width.is_finite() || width < 0.0 {
            return Err(TextLayoutError::InvalidMetrics);
        }
        if self.lines.iter().any(|line| line.run.advance() > width) {
            return Err(TextLayoutError::LineTooWide);
        }
        self.position_lines(origin, width, alignment)
    }

    fn position_lines(
        mut self,
        origin: PathPoint,
        width: f64,
        alignment: TextLineAlignment,
    ) -> Result<Self, TextLayoutError> {
        let mut moved = Vec::with_capacity(self.lines.len());
        for (index, line) in self.lines.into_iter().enumerate() {
            let x = origin.x() + (width - line.run.advance()) * alignment.fraction();
            let y = origin.y() + self.metrics.ascent + index as f64 * self.stride;
            let baseline = PathPoint::new(x, y)?;
            let run = line.run.reposition(baseline)?;
            moved.push(TextLayoutLine { run, ..line });
        }
        self.lines = moved;
        self.options.origin = origin;
        self.options.alignment = alignment;
        self.alignment_width = width;
        Ok(self)
    }

    /// Decode and flatten positioned lines in source order. Failure returns no partial paint.
    pub fn vector_fills(
        &self,
        flatten: FlattenOptions,
        color: ProfiledColor,
    ) -> Result<Vec<VectorFill>, TextLayoutError> {
        let mut fills = Vec::new();
        for line in &self.lines {
            fills.extend(line.run.vector_fills(flatten, color)?);
        }
        Ok(fills)
    }
}

impl From<TextRunError> for TextLayoutError {
    fn from(error: TextRunError) -> Self {
        Self::Run(error)
    }
}

impl From<crate::vector_path::PathError> for TextLayoutError {
    fn from(error: crate::vector_path::PathError) -> Self {
        Self::Run(TextRunError::Path(error))
    }
}

// Line box height and baseline stride from raw font metrics; negative gaps are clamped.
fn line_box_metrics(
    metrics: TextLineMetrics,
    line_spacing: f64,
) -> Result<(TextLineMetrics, f64, f64), TextLayoutError> {
    let line_height = metrics.ascent - metrics.descent;
    let stride = line_height + metrics.line_gap.max(0.0) + line_spacing;
    if !metrics.ascent.is_finite()
        || !metrics.descent.is_finite()
        || !metrics.line_gap.is_finite()
        || !line_height.is_finite()
        || line_height < 0.0
        || !stride.is_finite()
    {
        return Err(TextLayoutError::InvalidMetrics);
    }
    Ok((metrics, line_height, stride))
}

pub(crate) fn source_error(error: TextRunError, origin: usize) -> TextRunError {
    match error {
        TextRunError::ControlCharacter {
            byte_offset,
            character,
        } => TextRunError::ControlCharacter {
            byte_offset: origin + byte_offset,
            character,
        },
        TextRunError::MissingGlyph {
            byte_offset,
            character,
        } => TextRunError::MissingGlyph {
            byte_offset: origin + byte_offset,
            character,
        },
        TextRunError::MissingGlyphCluster { byte_start } => TextRunError::MissingGlyphCluster {
            byte_start: origin + byte_start,
        },
        other => other,
    }
}

fn cluster_original(
    ellipsis: Option<&TextLineEllipsis>,
    origin: usize,
    display: Range<usize>,
) -> Option<Range<usize>> {
    if let Some(ellipsis) = ellipsis {
        let segment = ellipsis.segments.iter().find(|segment| {
            segment.display.start <= display.start && segment.display.end >= display.end
        })?;
        let source = segment.source.as_ref()?;
        Some(
            source.start + display.start - segment.display.start
                ..source.start + display.end - segment.display.start,
        )
    } else {
        Some(origin + display.start..origin + display.end)
    }
}

struct UnderlineCluster {
    matching: Range<usize>,
    display: Range<usize>,
    source: Range<usize>,
}

struct PendingUnderlineRun {
    line: usize,
    baseline_y: f64,
    interval: [f64; 2],
    ink: Option<PathBounds>,
    last_source: Range<usize>,
    color: ProfiledColor,
    source: TextUnderlineSource,
    metrics: TextUnderlineMetrics,
    clusters: Vec<UnderlineCluster>,
}

struct UnderlineOperation<'a> {
    font: &'a Font,
    font_size: f64,
    clip: VectorClipRect,
    flatten: FlattenOptions,
    color: ProfiledColor,
    styles: &'a [TextUnderlineSpan],
    order: Vec<usize>,
    fills: Vec<VectorFill>,
    font_metrics: Option<TextUnderlineMetrics>,
    metrics_seen: bool,
    metrics_uniform: bool,
    pending: Option<PendingUnderlineRun>,
    report: TextUnderlineReport,
}

impl<'a> UnderlineOperation<'a> {
    fn new(
        text: &str,
        positions: &[usize],
        source: TextUnderlineSource,
        styles: &'a [TextUnderlineSpan],
        font: &'a Font,
        font_size: f64,
        clip: VectorClipRect,
        flatten: FlattenOptions,
        color: ProfiledColor,
    ) -> Result<Self, TextLayoutError> {
        let mut end = 0;
        for span in styles {
            if span.bytes.start < end
                || span.bytes.start >= span.bytes.end
                || span.bytes.end > text.len()
                || !text.is_char_boundary(span.bytes.start)
                || !text.is_char_boundary(span.bytes.end)
            {
                return Err(TextLayoutError::InvalidUnderlineSpan {
                    source: span.bytes.clone(),
                });
            }
            end = span.bytes.end;
        }
        flatten.validate()?;
        let boundaries: Vec<usize> = text
            .char_indices()
            .map(|(byte, _)| byte)
            .chain(std::iter::once(text.len()))
            .collect();
        let mut marks = Vec::with_capacity(positions.len());
        let mut order = Vec::with_capacity(positions.len());
        for (index, &scalar_index) in positions.iter().enumerate() {
            if scalar_index >= boundaries.len() - 1 {
                return Err(TextLayoutError::InvalidUnderlineMark { scalar_index });
            }
            marks.push(TextUnderlineMark {
                scalar_index,
                source: boundaries[scalar_index]..boundaries[scalar_index + 1],
                line: None,
                display_cluster: None,
                source_cluster: None,
                fills: 0..0,
                kind: TextUnderlineMarkKind::NotDisplayed,
                underline_source: None,
                metrics: None,
            });
            order.push(index);
        }
        order.sort_unstable_by_key(|index| marks[*index].source.start);
        Ok(Self {
            font,
            font_size,
            clip,
            flatten,
            color,
            styles,
            order,
            fills: Vec::new(),
            font_metrics: None,
            metrics_seen: false,
            metrics_uniform: true,
            pending: None,
            report: TextUnderlineReport {
                source,
                metrics: None,
                clip,
                marks,
            },
        })
    }

    fn matching(&self, source: &Range<usize>) -> Range<usize> {
        let first = self
            .order
            .partition_point(|index| self.report.marks[*index].source.end <= source.start);
        let end = self
            .order
            .partition_point(|index| self.report.marks[*index].source.start < source.end);
        first..end
    }

    fn record(
        &mut self,
        matching: Range<usize>,
        line: usize,
        display: &Range<usize>,
        source: Option<&Range<usize>>,
        fills: Range<usize>,
        kind: TextUnderlineMarkKind,
        resolved: Option<(TextUnderlineSource, TextUnderlineMetrics)>,
    ) {
        if let Some((_, metrics)) = resolved {
            if self.metrics_seen && self.report.metrics != Some(metrics) {
                self.metrics_uniform = false;
            }
            if !self.metrics_seen {
                self.report.metrics = Some(metrics);
            }
            self.metrics_seen = true;
        }
        for &index in &self.order[matching] {
            let mark = &mut self.report.marks[index];
            mark.line = Some(line);
            mark.display_cluster = Some(display.clone());
            mark.source_cluster = source.cloned();
            mark.fills = fills.clone();
            mark.kind = kind;
            mark.underline_source = resolved.map(|value| value.0);
            mark.metrics = resolved.map(|value| value.1);
        }
    }

    fn style(
        &self,
        source: &Range<usize>,
    ) -> Result<(TextUnderlineSource, ProfiledColor), TextLayoutError> {
        let index = self
            .styles
            .partition_point(|span| span.bytes.end <= source.start);
        if let Some(span) = self
            .styles
            .get(index)
            .filter(|span| span.bytes.start < source.end)
        {
            if span.bytes.start > source.start || span.bytes.end < source.end {
                return Err(TextLayoutError::InvalidUnderlineSpan {
                    source: source.clone(),
                });
            }
            return Ok((span.source, span.color));
        }
        Ok((self.report.source, self.color))
    }

    fn metrics(
        &mut self,
        source: TextUnderlineSource,
    ) -> Result<TextUnderlineMetrics, TextLayoutError> {
        if let TextUnderlineSource::Explicit(metrics) = source {
            return Ok(metrics);
        }
        if let Some(metrics) = self.font_metrics {
            return Ok(metrics);
        }
        let raw = self
            .font
            .underline_metrics()
            .map_err(|error| TextLayoutError::Run(TextRunError::Font(error)))?
            .ok_or(TextLayoutError::UnderlineMetricsUnavailable)?;
        let scale = self.font_size / f64::from(self.font.units_per_em());
        let metrics = TextUnderlineMetrics::new(
            -f64::from(raw.position) * scale,
            f64::from(raw.thickness) * scale,
        )?;
        self.font_metrics = Some(metrics);
        Ok(metrics)
    }

    fn cluster(
        &mut self,
        line: usize,
        display: Range<usize>,
        source: Option<Range<usize>>,
        ellipsis: Option<&TextLineEllipsis>,
        interval: [f64; 2],
        baseline_y: f64,
        ink: impl FnOnce() -> Result<Option<PathBounds>, TextRunError>,
    ) -> Result<(), TextLayoutError> {
        let Some(source) = source else {
            self.flush_underline()?;
            if let Some(ellipsis) = ellipsis {
                for segment in &ellipsis.segments {
                    let Some(original) = &segment.source else {
                        continue;
                    };
                    let start = display.start.max(segment.display.start);
                    let end = display.end.min(segment.display.end);
                    if start < end {
                        let original = original.start + start - segment.display.start
                            ..original.start + end - segment.display.start;
                        self.record(
                            self.matching(&original),
                            line,
                            &display,
                            None,
                            0..0,
                            TextUnderlineMarkKind::MixedCluster,
                            None,
                        );
                    }
                }
            }
            return Ok(());
        };
        let matching = self.matching(&source);
        if matching.is_empty() {
            return self.flush_underline();
        }
        if interval.iter().any(|value| !value.is_finite()) || !baseline_y.is_finite() {
            return Err(TextLayoutError::InvalidMetrics);
        }
        let (policy, color) = self.style(&source)?;
        if self.clip.is_empty() {
            self.flush_underline()?;
            self.record(
                matching,
                line,
                &display,
                Some(&source),
                0..0,
                TextUnderlineMarkKind::Clipped,
                None,
            );
            return Ok(());
        }
        let ink = if matches!(policy, TextUnderlineSource::Explicit(_)) {
            None
        } else {
            ink()?
        };
        if interval[0] == interval[1] && ink.is_none() {
            self.flush_underline()?;
            self.record(
                matching,
                line,
                &display,
                Some(&source),
                0..0,
                TextUnderlineMarkKind::ZeroAdvance,
                None,
            );
            return Ok(());
        }
        let metrics = self.metrics(policy)?;
        let join = self.pending.as_ref().is_some_and(|pending| {
            pending.line == line
                && pending.baseline_y == baseline_y
                && pending.color == color
                && pending.source == policy
                && pending.metrics == metrics
                && (pending.last_source.end == source.start
                    || pending.last_source.start == source.end)
        });
        if !join {
            self.flush_underline()?;
            self.pending = Some(PendingUnderlineRun {
                line,
                baseline_y,
                interval: [interval[0].min(interval[1]), interval[0].max(interval[1])],
                ink: None,
                last_source: source.clone(),
                color,
                source: policy,
                metrics,
                clusters: Vec::new(),
            });
        }
        let pending = self.pending.as_mut().expect("underline run admitted");
        pending.interval[0] = pending.interval[0].min(interval[0]).min(interval[1]);
        pending.interval[1] = pending.interval[1].max(interval[0]).max(interval[1]);
        if let Some(ink) = ink {
            pending.ink = Some(pending.ink.map_or(ink, |current| current.union(ink)));
        }
        pending.last_source = source.clone();
        pending.clusters.push(UnderlineCluster {
            matching,
            display,
            source,
        });
        Ok(())
    }

    fn flush_underline(&mut self) -> Result<(), TextLayoutError> {
        let Some(pending) = self.pending.take() else {
            return Ok(());
        };
        let mut left = pending.interval[0];
        let mut width = pending.interval[1] - pending.interval[0];
        if let Some(ink) = pending.ink {
            left = left.min(ink.minimum().x());
            width = width.max(ink.maximum().x() - ink.minimum().x());
        }
        let top = if pending.source == TextUnderlineSource::FontLow {
            pending
                .ink
                .map_or(pending.baseline_y, |ink| ink.maximum().y())
                + pending.metrics.thickness
        } else {
            pending.baseline_y + pending.metrics.top_offset
        };
        let metrics =
            TextUnderlineMetrics::new(top - pending.baseline_y, pending.metrics.thickness)?;
        let first = self.fills.len();
        let (fills, kind) = if width == 0.0 {
            (0..0, TextUnderlineMarkKind::ZeroAdvance)
        } else if matches!(
            pending.source,
            TextUnderlineSource::FontError | TextUnderlineSource::FontErrorLine
        ) {
            self.error_ribbon([left, left + width], top, metrics.thickness, pending.color)?
        } else {
            if matches!(
                pending.source,
                TextUnderlineSource::FontDouble | TextUnderlineSource::FontDoubleLine
            ) {
                self.rectangle(
                    [left, left + width],
                    top + metrics.thickness * crate::text_attributes::DOUBLE_UNDERLINE_SEPARATION,
                    metrics.thickness,
                    pending.color,
                )?;
            }
            self.rectangle([left, left + width], top, metrics.thickness, pending.color)?;
            if self.fills.len() == first {
                (0..0, TextUnderlineMarkKind::Clipped)
            } else {
                (first..self.fills.len(), TextUnderlineMarkKind::Rendered)
            }
        };
        for cluster in pending.clusters {
            self.record(
                cluster.matching,
                pending.line,
                &cluster.display,
                Some(&cluster.source),
                fills.clone(),
                kind,
                Some((pending.source, metrics)),
            );
        }
        Ok(())
    }

    fn error_ribbon(
        &mut self,
        interval: [f64; 2],
        top: f64,
        thickness: f64,
        color: ProfiledColor,
    ) -> Result<(Range<usize>, TextUnderlineMarkKind), TextLayoutError> {
        let fill = crate::text_attributes::error_underline_fill(
            interval[0],
            top,
            interval[1] - interval[0],
            thickness * crate::text_attributes::ERROR_UNDERLINE_THICKNESS_MULTIPLIER,
            color,
            self.flatten,
        )
        .map_err(TextLayoutError::Decoration)?;
        let bounds = self.clip.bounds();
        let point = |x, y| PathPoint::new(x, y).map_err(TextLayoutError::from);
        let clip =
            PathBounds::from_corners(point(bounds[0], bounds[1])?, point(bounds[2], bounds[3])?)
                .ok_or(TextLayoutError::InvalidUnderlineMetrics)?;
        let path = fill.path.clipped_fill(clip)?;
        if path.bounds().is_none() {
            return Ok((0..0, TextUnderlineMarkKind::Clipped));
        }
        Ok(self.push_fill(path, color, fill.rule))
    }

    fn rectangle(
        &mut self,
        interval: [f64; 2],
        top: f64,
        thickness: f64,
        color: ProfiledColor,
    ) -> Result<(Range<usize>, TextUnderlineMarkKind), TextLayoutError> {
        let bottom = top + thickness;
        if !top.is_finite()
            || !bottom.is_finite()
            || interval.iter().any(|value| !value.is_finite())
        {
            return Err(TextLayoutError::InvalidUnderlineMetrics);
        }
        let clip = self.clip.bounds();
        let left = interval[0].min(interval[1]).max(clip[0]);
        let right = interval[0].max(interval[1]).min(clip[2]);
        let top = top.max(clip[1]);
        let bottom = bottom.min(clip[3]);
        if left >= right || top >= bottom {
            return Ok((0..0, TextUnderlineMarkKind::Clipped));
        }
        let mut builder = PathBuilder::new();
        for (index, (x, y)) in [(left, top), (right, top), (right, bottom), (left, bottom)]
            .into_iter()
            .enumerate()
        {
            let point = PathPoint::new(x, y)?;
            builder.push(if index == 0 {
                PathCommand::Move(point)
            } else {
                PathCommand::Line(point)
            })?;
        }
        builder.push(PathCommand::Close)?;
        let path = builder.snapshot().flatten(self.flatten)?;
        Ok(self.push_fill(path, color, PathFillRule::NonZero))
    }

    fn push_fill(
        &mut self,
        path: crate::vector_path::FlattenedPath,
        color: ProfiledColor,
        rule: PathFillRule,
    ) -> (Range<usize>, TextUnderlineMarkKind) {
        self.fills.push(VectorFill {
            path: Arc::new(path),
            color,
            rule,
        });
        let last = self.fills.len();
        (last - 1..last, TextUnderlineMarkKind::Rendered)
    }

    fn finish(mut self) -> Result<TextUnderlinePaint, TextLayoutError> {
        self.flush_underline()?;
        if !self.metrics_uniform {
            self.report.metrics = None;
        }
        Ok(TextUnderlinePaint {
            fills: self.fills,
            report: self.report,
        })
    }
}

fn append_paragraph(
    lines: &mut Vec<TextLayoutLine>,
    paragraph: &TextRun,
    origin: usize,
    options: TextLayoutOptions,
    font: &Arc<Font>,
    fit: LayoutFit,
) -> Result<(), TextLayoutError> {
    let glyphs = paragraph.glyphs();
    let mut start = 0;
    let initial_lines = lines.len();
    loop {
        let mut end = glyphs.len();
        let mut next = end;
        let mut width = 0.0;
        let mut whitespace_start = None;
        let mut last_break = None;
        let final_slot = fit
            .ellipsis
            .and_then(|ellipsis| ellipsis.maximum_lines_per_paragraph)
            .is_some_and(|maximum| lines.len() - initial_lines + 1 == maximum);
        if options.wrap != TextWrapMode::None && !final_slot {
            for index in start..glyphs.len() {
                let glyph = glyphs[index];
                let adjustment = if index == start {
                    0.0
                } else {
                    glyph.kerning_before
                };
                let current = width + adjustment;
                width = current + glyph.advance;
                if !width.is_finite() {
                    return Err(TextLayoutError::InvalidMetrics);
                }
                if glyph.character.is_whitespace() {
                    let first = *whitespace_start.get_or_insert(index);
                    last_break = Some((first, index + 1));
                } else {
                    whitespace_start = None;
                }
                if width <= options.width {
                    continue;
                }
                if options.wrap != TextWrapMode::Character {
                    if let Some((display_end, consumed_end)) =
                        last_break.filter(|(display_end, _)| *display_end > start)
                    {
                        end = display_end;
                        next = consumed_end;
                        while next < glyphs.len() && glyphs[next].character.is_whitespace() {
                            next += 1;
                        }
                        break;
                    }
                    if options.wrap == TextWrapMode::Word {
                        continue;
                    }
                }
                end = if index == start { index + 1 } else { index };
                next = end;
                break;
            }
        }
        let byte_start = glyphs
            .get(start)
            .map_or(paragraph.text().len(), |glyph| glyph.byte_start);
        let byte_end = glyphs
            .get(end)
            .map_or(paragraph.text().len(), |glyph| glyph.byte_start);
        let byte_next = glyphs
            .get(next)
            .map_or(paragraph.text().len(), |glyph| glyph.byte_start);
        // Hanging spaces retain their logical width even when only the payload
        // fits. At a soft boundary only the final independent space becomes empty.
        let payload_fits = if byte_next != byte_end {
            paragraph.slice_for_layout(byte_start..byte_end)?.advance() <= options.width
        } else {
            false
        };
        let mut run = paragraph.slice_for_layout(byte_start..byte_next)?;
        if next < glyphs.len() {
            run = run.collapse_final_space_for_layout()?;
        }
        if !run.advance().is_finite() || run.advance() < 0.0 {
            return Err(TextLayoutError::InvalidMetrics);
        }
        let provenance = if run.advance() > options.width && !payload_fits {
            if let Some(ellipsis) = fit.ellipsis {
                let (collapsed, provenance) = scalar_ellipsis(
                    font,
                    &paragraph.text()[byte_start..byte_next],
                    origin + byte_start,
                    run.advance(),
                    options,
                    ellipsis.mode,
                    fit.retain_overflow,
                )?;
                run = collapsed;
                Some(provenance)
            } else if fit.retain_overflow {
                None
            } else {
                return Err(TextLayoutError::LineTooWide);
            }
        } else {
            None
        };
        lines.push(TextLayoutLine {
            run,
            source: origin + byte_start..origin + byte_next,
            hard_break: None,
            ellipsis: provenance,
        });
        if next == glyphs.len() {
            break;
        }
        start = next;
    }
    Ok(())
}

fn ellipsis_candidate(
    text: &str,
    origin: usize,
    boundaries: &[usize],
    mode: TextEllipsizeMode,
    retained: usize,
) -> Result<(String, TextLineEllipsis), TextLayoutError> {
    let units = boundaries.len() - 1;
    let (prefix, suffix) = match mode {
        TextEllipsizeMode::Start => (0, retained),
        TextEllipsizeMode::Middle => (retained.div_ceil(2), retained / 2),
        TextEllipsizeMode::End => (retained, 0),
        TextEllipsizeMode::None => return Err(TextLayoutError::InvalidMetrics),
    };
    let left = boundaries[prefix];
    let right = boundaries[units - suffix];
    let mut display = String::with_capacity(left + ELLIPSIS_MARKER.len() + text.len() - right);
    let mut segments = Vec::new();
    display.push_str(&text[..left]);
    if left != 0 {
        segments.push(TextEllipsisSegment {
            display: 0..left,
            source: Some(origin..origin + left),
        });
    }
    display.push_str(ELLIPSIS_MARKER);
    segments.push(TextEllipsisSegment {
        display: left..display.len(),
        source: None,
    });
    if right != text.len() {
        let start = display.len();
        display.push_str(&text[right..]);
        segments.push(TextEllipsisSegment {
            display: start..display.len(),
            source: Some(origin + right..origin + text.len()),
        });
    }
    Ok((
        display,
        TextLineEllipsis {
            mode,
            original: origin..origin + text.len(),
            omitted: origin + left..origin + right,
            segments,
            marker_overflow: false,
            measured_candidates: 0,
            search_limited: false,
        },
    ))
}

fn scalar_ellipsis(
    font: &Arc<Font>,
    text: &str,
    origin: usize,
    original_width: f64,
    options: TextLayoutOptions,
    mode: TextEllipsizeMode,
    retain_marker: bool,
) -> Result<(TextRun, TextLineEllipsis), TextLayoutError> {
    let boundaries: Vec<usize> = text
        .char_indices()
        .map(|(byte, _)| byte)
        .chain(std::iter::once(text.len()))
        .collect();
    let zero = PathPoint::new(0.0, 0.0)?;
    let run_options = TextRunOptions {
        baseline: zero,
        font_size: options.font_size,
        missing_glyphs: options.missing_glyphs,
        kerning: options.kerning,
    };
    let candidate = EllipsisCandidate {
        text,
        origin,
        boundaries: &boundaries,
        mode,
        original_width,
        available: options.width,
        retain_marker,
    };
    candidate.search(|display, provenance| {
        let run = TextRun::from_text(font.clone(), display, run_options).map_err(|error| {
            TextLayoutError::EllipsisRun {
                error,
                provenance: provenance.clone(),
            }
        })?;
        let width = run.advance();
        if !width.is_finite() || width < 0.0 {
            return Err(TextLayoutError::InvalidMetrics);
        }
        Ok((run, width))
    })
}

// One collapsed source extent: its original text, retainable cut points and width policy.
struct EllipsisCandidate<'a> {
    text: &'a str,
    origin: usize,
    boundaries: &'a [usize],
    mode: TextEllipsizeMode,
    original_width: f64,
    available: f64,
    retain_marker: bool,
}

impl EllipsisCandidate<'_> {
    // Measure rebuilt candidates, keeping the widest-retention fit; a marker-only overflow is
    // retained only for clipped layouts.
    fn search<T>(
        &self,
        mut measure: impl FnMut(&str, &TextLineEllipsis) -> Result<(T, f64), TextLayoutError>,
    ) -> Result<(T, TextLineEllipsis), TextLayoutError> {
        let mut search = EllipsisSearch::new(self.boundaries.len() - 1, self.original_width);
        let mut best = None;
        let mut measured = 0;
        while let Some(retained) = search.next() {
            let (display, mut provenance) =
                ellipsis_candidate(self.text, self.origin, self.boundaries, self.mode, retained)?;
            let (value, width) = measure(&display, &provenance)?;
            measured += 1;
            if retained == 0 && width > self.available {
                if self.retain_marker {
                    provenance.marker_overflow = true;
                    provenance.measured_candidates = measured;
                    return Ok((value, provenance));
                }
                return Err(TextLayoutError::LineTooWide);
            }
            if width <= self.available {
                best = Some((value, provenance));
            }
            search.observe(retained, width, self.available);
        }
        let (value, mut provenance) = best.ok_or(TextLayoutError::LineTooWide)?;
        provenance.measured_candidates = measured;
        provenance.search_limited = search.limited;
        Ok((value, provenance))
    }
}

// Marker-first fallback precedes width-estimated probes. Font widths need not be
// monotone: bracketing is a retention heuristic, never a maximal-fit claim.
struct EllipsisSearch {
    lower: usize,
    upper: usize,
    proposed: usize,
    started: bool,
    marker_width: f64,
    original_width: f64,
    refinements: usize,
    limited: bool,
}

impl EllipsisSearch {
    fn new(units: usize, original_width: f64) -> Self {
        Self {
            lower: 0,
            upper: units,
            proposed: 0,
            started: false,
            marker_width: 0.0,
            original_width,
            refinements: 0,
            limited: false,
        }
    }

    fn next(&mut self) -> Option<usize> {
        if !self.started {
            self.started = true;
            return Some(0);
        }
        if self.upper <= self.lower + 1 {
            return None;
        }
        if self.refinements == MAX_ELLIPSIS_REFINEMENTS {
            self.limited = true;
            return None;
        }
        self.refinements += 1;
        Some(self.proposed.clamp(self.lower + 1, self.upper - 1))
    }

    fn observe(&mut self, retained: usize, width: f64, available: f64) {
        if retained == 0 {
            self.marker_width = width;
        } else if width <= available {
            self.lower = retained;
        } else {
            self.upper = retained;
        }
        let extra = width - self.marker_width;
        self.proposed = if retained == 0 && self.original_width > 0.0 {
            (self.upper as f64 * (available - self.marker_width).max(0.0) / self.original_width)
                .floor() as usize
        } else if extra > 0.0 {
            (retained as f64 * (available - self.marker_width).max(0.0) / extra).floor() as usize
        } else {
            self.lower + (self.upper - self.lower) / 2
        };
    }
}

/// Shaped wrapping uses engine clusters and break flags, not scalar/grapheme guesses; both
/// endpoints must be admitted cluster boundaries.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ShapedTextWrapMode {
    /// Retain a whole hard-break paragraph; an overwide paragraph fails.
    #[default]
    None,
    /// Use cluster boundaries for which no glyph reports unsafe_to_break.
    Cluster,
    /// Prefer omitted whitespace; an overwide unbreakable word fails.
    Word,
    /// Prefer whitespace, then fall back to admitted cluster boundaries.
    WordCluster,
}

/// One font, direction and shaping configuration for all standalone lines. Alignment is physical;
/// width constrains the horizontal pen span (including negative motion), not ink or overhang.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShapedTextLayoutOptions {
    /// Top-left line-box origin.
    pub origin: PathPoint,
    /// Finite nonnegative pen-span width.
    pub width: f64,
    /// Nonnegative em size; zero retains source clusters without ink.
    pub font_size: f64,
    /// Explicit horizontal direction, without bidi discovery.
    pub direction: TextShapeDirection,
    /// Retained output glyph-zero policy.
    pub missing_glyphs: MissingGlyphPolicy,
    /// Engine-cluster wrapping policy.
    pub wrap: ShapedTextWrapMode,
    /// Physical line alignment.
    pub alignment: TextLineAlignment,
    /// Finite nonnegative extra baseline spacing.
    pub line_spacing: f64,
}

impl ShapedTextLayoutOptions {
    /// Construct unwrapped physical-left layout with an explicit direction.
    pub const fn new(
        origin: PathPoint,
        width: f64,
        font_size: f64,
        direction: TextShapeDirection,
    ) -> Self {
        Self {
            origin,
            width,
            font_size,
            direction,
            missing_glyphs: MissingGlyphPolicy::Reject,
            wrap: ShapedTextWrapMode::None,
            alignment: TextLineAlignment::Start,
            line_spacing: 0.0,
        }
    }
}

/// Original-byte provenance for one reshaped standalone line. Run clusters remain
/// local to displayed text; wrapped spaces retain their original bytes and advances.
pub struct ShapedTextLayoutLine {
    run: ShapedTextRun,
    source: Range<usize>,
    hard_break: Option<Range<usize>>,
    pen_span: [f64; 2],
    ellipsis: Option<TextLineEllipsis>,
}

impl ShapedTextLayoutLine {
    /// Exact positioned run, retaining its clipped line-local shaping request.
    pub fn run(&self) -> &ShapedTextRun {
        &self.run
    }

    /// Represented original bytes, including omissions when ellipsis is present.
    pub fn source_range(&self) -> Range<usize> {
        self.source.clone()
    }

    /// Original hard separator following the paragraph's final line.
    pub fn hard_break_range(&self) -> Option<Range<usize>> {
        self.hard_break.clone()
    }

    /// Minimum/maximum horizontal pen positions relative to the run baseline.
    pub const fn pen_span(&self) -> [f64; 2] {
        self.pen_span
    }

    /// Logical pen-span width; glyph offsets and ink do not enlarge it.
    pub fn width(&self) -> f64 {
        self.pen_span[1] - self.pen_span[0]
    }

    pub fn ellipsis(&self) -> Option<&TextLineEllipsis> {
        self.ellipsis.as_ref()
    }

    /// Translate a glyph derived cluster coverage to original bytes (not an authenticated
    /// grapheme). Synthetic or cross-segment clusters give None.
    pub fn glyph_source_range(&self, index: usize) -> Option<Range<usize>> {
        let glyph = self.run.glyphs().get(index)?;
        cluster_original(
            self.ellipsis.as_ref(),
            self.source.start,
            glyph.source.byte_cluster..glyph.byte_end,
        )
    }
}

// Construction policy: fit, paragraph indent and spacing, tab stops and width measure.
struct ShapedFlow {
    fit: LayoutFit,
    indent: f64,
    paragraph_above: f64,
    paragraph_below: f64,
    tabs: Option<TextTabStops>,
    logical_advance_width: bool,
}

impl ShapedFlow {
    fn new(fit: LayoutFit) -> Self {
        Self {
            fit,
            indent: 0.0,
            paragraph_above: 0.0,
            paragraph_below: 0.0,
            tabs: None,
            logical_advance_width: false,
        }
    }
}

/// Owned text and shaped lines. LF, CR, CRLF, U+2028 and U+2029 delimit paragraphs. Soft lines are
/// reshaped, never sliced; break flags are trusted engine metadata.
pub struct ShapedTextLayout {
    text: String,
    options: ShapedTextLayoutOptions,
    alignment_width: f64,
    retain_width_overflow: bool,
    logical_advance_width: bool,
    configuration: TextShapingConfig,
    metrics: TextLineMetrics,
    stride: f64,
    height: f64,
    lines: Vec<ShapedTextLayoutLine>,
    indent: f64,
    paragraph_spacing: f64,
    paragraph_above: f64,
}

impl ShapedTextLayout {
    fn validate_input(options: ShapedTextLayoutOptions) -> Result<(), TextLayoutError> {
        if !options.width.is_finite()
            || options.width < 0.0
            || !options.line_spacing.is_finite()
            || options.line_spacing < 0.0
        {
            return Err(TextLayoutError::InvalidMetrics);
        }
        Ok(())
    }

    /// Shape literal paragraphs and retry candidate prefixes in descending order; the longest
    /// fitting word wins, measured from reshaped candidates. Failure publishes no partial layout.
    pub fn from_text(
        font: Arc<Font>,
        text: &str,
        options: ShapedTextLayoutOptions,
        configuration: &TextShapingConfig,
    ) -> Result<Self, TextLayoutError> {
        Self::build(
            font,
            text,
            options,
            configuration,
            ShapedFlow::new(LayoutFit::STRICT),
        )
    }

    /// Retain an indivisible safe cluster/word or unwrapped line when none fits; reshaping uses the
    /// same ranges; painting owns clipping.
    pub fn from_text_clipped(
        font: Arc<Font>,
        text: &str,
        options: ShapedTextLayoutOptions,
        configuration: &TextShapingConfig,
    ) -> Result<Self, TextLayoutError> {
        Self::build(
            font,
            text,
            options,
            configuration,
            ShapedFlow::new(LayoutFit::CLIPPED),
        )
    }

    // Unwrapped tabbed lines share normal shaping and keep inert tab glyphs in original byte
    // ranges; default width is eight spaces.
    pub(crate) fn from_text_tabbed_clipped(
        font: Arc<Font>,
        text: &str,
        options: ShapedTextLayoutOptions,
        configuration: &TextShapingConfig,
        array: Option<&crate::text_attributes::TextTabArray>,
    ) -> Result<Self, TextLayoutError> {
        if options.wrap != ShapedTextWrapMode::None {
            return Err(TextLayoutError::InvalidMetrics);
        }
        Self::validate_input(options)?;
        let mut flow = ShapedFlow::new(LayoutFit::CLIPPED);
        flow.tabs = Some(TextTabStops::from_array(
            array,
            measure_default_tab_interval(&font, options, configuration)?,
        )?);
        Self::build(font, text, options, configuration, flow)
    }

    /// Rebuild and reshape U+2026 candidates at engine cluster boundaries. Marker-first fallback
    /// promises no maximal fit or Pango bidi equivalence; original input must shape.
    pub fn from_text_ellipsized(
        font: Arc<Font>,
        text: &str,
        options: ShapedTextLayoutOptions,
        configuration: &TextShapingConfig,
        ellipsis: TextEllipsisOptions,
    ) -> Result<Self, TextLayoutError> {
        ellipsis.validate(options.width, false)?;
        Self::build(
            font,
            text,
            options,
            configuration,
            ShapedFlow::new(ellipsis.fit(false)),
        )
    }

    /// Shape the original source and the same ellipsis candidates as the
    /// strict constructor, retaining an overwide marker for an external clip.
    pub fn from_text_ellipsized_clipped(
        font: Arc<Font>,
        text: &str,
        options: ShapedTextLayoutOptions,
        configuration: &TextShapingConfig,
        ellipsis: TextEllipsisOptions,
    ) -> Result<Self, TextLayoutError> {
        ellipsis.validate(options.width, true)?;
        Self::build(
            font,
            text,
            options,
            configuration,
            ShapedFlow::new(ellipsis.fit(true)),
        )
    }

    // GTK text attributes use signed logical advances for fitting/alignment, paragraph indent
    // and spacing. As in Pango an overwide word or cluster stays on its own overflowing line.
    pub(crate) fn from_text_with_paragraph_advance_metrics(
        font: Arc<Font>,
        text: &str,
        options: ShapedTextLayoutOptions,
        configuration: &TextShapingConfig,
        indent: f64,
        paragraph_above: f64,
        paragraph_below: f64,
        tabs: Option<&crate::text_attributes::TextTabArray>,
    ) -> Result<Self, TextLayoutError> {
        Self::validate_input(options)?;
        let mut flow = ShapedFlow::new(LayoutFit::CLIPPED);
        flow.indent = indent;
        flow.paragraph_above = paragraph_above;
        flow.paragraph_below = paragraph_below;
        flow.logical_advance_width = true;
        if text.contains('\t') {
            flow.tabs = Some(TextTabStops::from_array(
                tabs,
                measure_default_tab_interval(&font, options, configuration)?,
            )?);
        }
        Self::build(font, text, options, configuration, flow)
    }

    fn build(
        font: Arc<Font>,
        text: &str,
        options: ShapedTextLayoutOptions,
        configuration: &TextShapingConfig,
        flow: ShapedFlow,
    ) -> Result<Self, TextLayoutError> {
        let ShapedFlow {
            fit,
            indent,
            paragraph_above,
            paragraph_below,
            tabs,
            logical_advance_width,
        } = flow;
        if !indent.is_finite()
            || !paragraph_above.is_finite()
            || !paragraph_below.is_finite()
            || paragraph_above < 0.0
            || paragraph_below < 0.0
        {
            return Err(TextLayoutError::InvalidMetrics);
        }
        let paragraph_spacing = paragraph_above + paragraph_below;
        Self::validate_input(options)?;
        let configuration = copy_shaping_configuration(configuration, text, 0..text.len())?;
        let zero = PathPoint::new(0.0, 0.0)?;
        let empty = TextRun::from_text(
            font.clone(),
            "",
            TextRunOptions {
                baseline: zero,
                font_size: options.font_size,
                missing_glyphs: options.missing_glyphs,
                kerning: TextKerningPolicy::Disabled,
            },
        )?;
        let (metrics, line_height, stride) = line_box_metrics(
            empty.line_metrics().hinted(configuration.raster),
            options.line_spacing,
        )?;
        let mut lines = Vec::new();
        let mut operation = ShapedLayoutOperation {
            font: &font,
            text,
            options,
            logical_advance_width,
            tab_indent: 0.0,
            configuration: &configuration,
            zero,
            tabs: tabs.as_ref(),
            fit,
            indent,
        };
        let mut start = 0;
        loop {
            let (end, separator) = next_text_break(text, start, true);
            operation.append_paragraph(&mut lines, start..end)?;
            lines
                .last_mut()
                .expect("one shaped paragraph line")
                .hard_break = separator.clone();
            if let Some(separator) = separator {
                start = separator.end;
            } else {
                break;
            }
        }
        let paragraph_gaps = lines
            .iter()
            .filter(|line| line.hard_break.is_some())
            .count();
        let height = line_height
            + (lines.len() - 1) as f64 * stride
            + (paragraph_gaps + 1) as f64 * paragraph_spacing;
        if !height.is_finite() {
            return Err(TextLayoutError::InvalidMetrics);
        }
        Self {
            text: text.to_owned(),
            options,
            alignment_width: options.width,
            retain_width_overflow: fit.retain_overflow,
            logical_advance_width,
            configuration,
            metrics,
            stride,
            height,
            lines,
            indent,
            paragraph_spacing,
            paragraph_above,
        }
        .positioned(options.origin)
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// Construction width and current top-left origin/alignment policy.
    pub const fn options(&self) -> ShapedTextLayoutOptions {
        self.options
    }

    /// Current line-alignment box width, independent of construction wrapping width.
    pub const fn line_alignment_width(&self) -> f64 {
        self.alignment_width
    }

    /// GTK text-attribute layouts fit signed logical motion. Ordinary constructors
    /// fit the complete pen span; both retain independent span and glyph advances.
    pub const fn uses_logical_advance_width(&self) -> bool {
        self.logical_advance_width
    }

    /// Owned original document feature policy, before line clipping/rebasing.
    pub fn shaping_configuration(&self) -> &TextShapingConfig {
        &self.configuration
    }

    pub fn lines(&self) -> &[ShapedTextLayoutLine] {
        &self.lines
    }

    // Styled views space and justify visual items together, then refresh each
    // measured pen span before using it for painting and source hit geometry.
    pub(crate) fn single_line_run_mut(&mut self) -> Result<&mut ShapedTextRun, TextLayoutError> {
        if self.lines.len() != 1 {
            return Err(TextLayoutError::InvalidMetrics);
        }
        Ok(&mut self.lines[0].run)
    }

    pub(crate) fn refresh_justified_span(&mut self) -> Result<f64, TextLayoutError> {
        if self.lines.len() != 1 {
            return Err(TextLayoutError::InvalidMetrics);
        }
        let line = &mut self.lines[0];
        line.pen_span = shaped_pen_span(&line.run)?;
        Ok(line.width())
    }

    /// Expand wrapped or ellipsized lines to their width; paragraph final lines keep natural
    /// advances. Failures consume this unpublished workspace.
    pub fn justified(mut self) -> Result<Self, TextLayoutError> {
        let last = self.lines.len().saturating_sub(1);
        let mut paragraph_line = 0;
        for (index, line) in self.lines.iter_mut().enumerate() {
            let indent = if self.indent >= 0.0 {
                if paragraph_line == 0 {
                    self.indent
                } else {
                    0.0
                }
            } else if paragraph_line > 0 {
                -self.indent
            } else {
                0.0
            };
            let available = (self.alignment_width - indent).max(0.0);
            let wrapped = index != last && line.hard_break.is_none();
            if wrapped || line.ellipsis.is_some() {
                let text = line.run.text().to_owned();
                let remaining = available
                    - shaped_flow_width(&line.run, line.pen_span, self.logical_advance_width);
                crate::text_run::justify_shaped_line(
                    &text,
                    &mut [crate::text_run::TextLineItem::Glyphs {
                        run: &mut line.run,
                        source_byte: 0,
                    }],
                    remaining,
                )?;
                line.pen_span = shaped_pen_span(&line.run)?;
            }
            if line.hard_break.is_some() {
                paragraph_line = 0;
            } else {
                paragraph_line += 1;
            }
        }
        let origin = self.options.origin;
        self.positioned(origin)
    }

    /// Raw scaled hhea line metrics, without per-glyph ink-height discovery.
    pub const fn line_metrics(&self) -> TextLineMetrics {
        self.metrics
    }

    pub const fn baseline_stride(&self) -> f64 {
        self.stride
    }

    pub const fn height(&self) -> f64 {
        self.height
    }

    /// Expand selected original scalars to their source-containing clusters; mixed
    /// original/synthetic clusters are reported and skipped.
    pub fn mnemonic_underlines(
        &self,
        positions: &[usize],
        source: TextUnderlineSource,
        clip: VectorClipRect,
        flatten: FlattenOptions,
        color: ProfiledColor,
    ) -> Result<TextUnderlinePaint, TextLayoutError> {
        self.mnemonic_underlines_styled(positions, source, &[], clip, flatten, color)
    }

    pub fn mnemonic_underlines_styled(
        &self,
        positions: &[usize],
        source: TextUnderlineSource,
        styles: &[TextUnderlineSpan],
        clip: VectorClipRect,
        flatten: FlattenOptions,
        color: ProfiledColor,
    ) -> Result<TextUnderlinePaint, TextLayoutError> {
        let font = self.lines[0].run.font();
        let mut operation = UnderlineOperation::new(
            &self.text,
            positions,
            source,
            styles,
            font,
            self.options.font_size,
            clip,
            flatten,
            color,
        )?;
        for (line_index, line) in self.lines.iter().enumerate() {
            let glyphs = line.run.glyphs();
            let mut index = 0;
            let mut pen = 0.0f64;
            while index < glyphs.len() {
                let first = index;
                let start = glyphs[first].source.byte_cluster;
                let mut minimum = pen;
                let mut maximum = pen;
                while index < glyphs.len() && glyphs[index].source.byte_cluster == start {
                    pen += line
                        .run
                        .glyph_advance(index)
                        .ok_or(TextLayoutError::InvalidMetrics)?[0];
                    if !pen.is_finite() {
                        return Err(TextLayoutError::InvalidMetrics);
                    }
                    minimum = minimum.min(pen);
                    maximum = maximum.max(pen);
                    index += 1;
                }
                let baseline = line.run.options().baseline;
                operation.cluster(
                    line_index,
                    start..glyphs[first].byte_end,
                    line.glyph_source_range(first),
                    line.ellipsis.as_ref(),
                    [baseline.x() + minimum, baseline.x() + maximum],
                    baseline.y(),
                    || line.run.glyph_range_ink_bounds(first..index),
                )?;
            }
        }
        operation.finish()
    }

    /// Consume and reposition retained shaped output without executing the engine.
    pub fn positioned(self, origin: PathPoint) -> Result<Self, TextLayoutError> {
        let width = self.alignment_width;
        let alignment = self.options.alignment;
        self.position_lines(origin, width, alignment)
    }

    /// Reposition signed-pen lines in an explicit alignment box without reshaping; the finite
    /// nonnegative box must fit the width policy. Ink bounds are separate.
    pub fn positioned_with_line_alignment(
        self,
        origin: PathPoint,
        width: f64,
        alignment: TextLineAlignment,
    ) -> Result<Self, TextLayoutError> {
        if !width.is_finite() || width < 0.0 {
            return Err(TextLayoutError::InvalidMetrics);
        }
        if !self.retain_width_overflow
            && self.lines.iter().any(|line| {
                shaped_flow_width(&line.run, line.pen_span, self.logical_advance_width) > width
            })
        {
            return Err(TextLayoutError::LineTooWide);
        }
        self.position_lines(origin, width, alignment)
    }

    fn position_lines(
        mut self,
        origin: PathPoint,
        width: f64,
        alignment: TextLineAlignment,
    ) -> Result<Self, TextLayoutError> {
        let mut moved = Vec::with_capacity(self.lines.len());
        let mut paragraph_line = 0;
        let mut paragraph_offset = 0.0;
        for (index, line) in self.lines.into_iter().enumerate() {
            let indent = if self.indent >= 0.0 {
                if paragraph_line == 0 {
                    self.indent
                } else {
                    0.0
                }
            } else if paragraph_line > 0 {
                -self.indent
            } else {
                0.0
            };
            let available = (width - indent).max(0.0);
            let flow_width =
                shaped_flow_width(&line.run, line.pen_span, self.logical_advance_width);
            if flow_width > available && !self.retain_width_overflow {
                return Err(TextLayoutError::LineTooWide);
            }
            let leading = if self.options.direction == TextShapeDirection::RightToLeft {
                0.0
            } else {
                indent
            };
            let x = origin.x() + leading + (available - flow_width) * alignment.fraction()
                - if self.logical_advance_width {
                    0.0
                } else {
                    line.pen_span[0]
                };
            let y = origin.y()
                + self.paragraph_above
                + self.metrics.ascent
                + index as f64 * self.stride
                + paragraph_offset;
            if line.hard_break.is_some() {
                paragraph_line = 0;
                paragraph_offset += self.paragraph_spacing;
            } else {
                paragraph_line += 1;
            }
            let baseline = PathPoint::new(x, y)?;
            let run = line.run.reposition(baseline)?;
            moved.push(ShapedTextLayoutLine { run, ..line });
        }
        self.lines = moved;
        self.options.origin = origin;
        self.options.alignment = alignment;
        self.alignment_width = width;
        Ok(self)
    }

    /// Prepare ordered logical glyph fills.
    pub fn vector_fills(
        &self,
        flatten: FlattenOptions,
        color: ProfiledColor,
    ) -> Result<Vec<VectorFill>, TextLayoutError> {
        self.fills(None, flatten, color)
    }

    /// Scale glyph curves/baselines before flattening.
    pub fn physical_vector_fills(
        &self,
        scale: ScaleFactor,
        flatten: FlattenOptions,
        color: ProfiledColor,
    ) -> Result<Vec<VectorFill>, TextLayoutError> {
        self.fills(Some(scale), flatten, color)
    }

    fn fills(
        &self,
        scale: Option<ScaleFactor>,
        flatten: FlattenOptions,
        color: ProfiledColor,
    ) -> Result<Vec<VectorFill>, TextLayoutError> {
        let mut fills = Vec::new();
        for line in &self.lines {
            fills.extend(match scale {
                Some(scale) => line.run.physical_vector_fills(scale, flatten, color),
                None => line.run.vector_fills(flatten, color),
            }?);
        }
        Ok(fills)
    }
}

// Clip document-relative feature ranges to one source range, rebased to its start.
pub(crate) fn copy_shaping_configuration(
    configuration: &TextShapingConfig,
    text: &str,
    range: Range<usize>,
) -> Result<TextShapingConfig, TextLayoutError> {
    let mut features = Vec::with_capacity(configuration.features.len());
    for feature in &configuration.features {
        let bytes = if let Some(bytes) = &feature.bytes {
            if bytes.start > bytes.end
                || bytes.end > text.len()
                || !text.is_char_boundary(bytes.start)
                || !text.is_char_boundary(bytes.end)
            {
                return Err(TextLayoutError::Run(TextRunError::ShapingConfiguration(
                    "feature range is not an original document UTF8 range",
                )));
            }
            let start = bytes.start.clamp(range.start, range.end) - range.start;
            let end = bytes.end.clamp(range.start, range.end) - range.start;
            Some(start..end)
        } else {
            None
        };
        features.push(TextShapeFeature {
            tag: feature.tag,
            value: feature.value,
            bytes,
        });
    }
    Ok(TextShapingConfig {
        features,
        ..configuration.clone()
    })
}

#[derive(Clone, Copy)]
struct ShapedBoundary {
    byte: usize,
    unsafe_to_break: bool,
}

struct ShapedLayoutOperation<'a> {
    font: &'a Arc<Font>,
    text: &'a str,
    options: ShapedTextLayoutOptions,
    logical_advance_width: bool,
    tab_indent: f64,
    configuration: &'a TextShapingConfig,
    zero: PathPoint,
    tabs: Option<&'a TextTabStops>,
    fit: LayoutFit,
    indent: f64,
}

impl ShapedLayoutOperation<'_> {
    fn shape(
        &mut self,
        source: Range<usize>,
    ) -> Result<(ShapedTextRun, [f64; 2]), TextLayoutError> {
        let document = self.text;
        let text = &document[source.clone()];
        let tabbed = self.tabs.is_some() && text.contains('\t');
        let configuration =
            copy_shaping_configuration(self.configuration, self.text, source.clone())?;
        let options = ShapedTextRunOptions {
            baseline: self.zero,
            font_size: self.options.font_size,
            direction: self.options.direction,
            missing_glyphs: self.options.missing_glyphs,
        };
        let mut run = if tabbed {
            ShapedTextRun::from_text_with_tabs(
                self.font.clone(),
                text,
                options,
                &configuration,
                self.tabs.ok_or(TextLayoutError::InvalidMetrics)?,
                self.tab_indent,
                !self.logical_advance_width,
            )
        } else {
            ShapedTextRun::from_text(self.font.clone(), text, options, &configuration)
        }
        .map_err(|error| TextLayoutError::Run(source_error(error, source.start)))?;
        if self.logical_advance_width && !tabbed {
            run.retain_item_letter_spacing(self.text, source.start)?;
        }
        let span = shaped_pen_span(&run)?;
        Ok((run, span))
    }

    fn collapse(
        &mut self,
        source: Range<usize>,
        original: &ShapedTextRun,
        mode: TextEllipsizeMode,
    ) -> Result<(ShapedTextRun, [f64; 2], TextLineEllipsis), TextLayoutError> {
        let document = self.text;
        let raw = &document[source.clone()];
        let boundaries: Vec<usize> = shaped_boundaries(original)
            .into_iter()
            .filter(|boundary| {
                boundary.byte == 0 || boundary.byte == raw.len() || !boundary.unsafe_to_break
            })
            .map(|boundary| boundary.byte)
            .collect();
        let original_span = shaped_pen_span(original)?;
        let candidate = EllipsisCandidate {
            text: raw,
            origin: source.start,
            boundaries: &boundaries,
            mode,
            original_width: shaped_flow_width(original, original_span, self.logical_advance_width),
            available: self.options.width,
            retain_marker: self.fit.retain_overflow,
        };
        let run_options = ShapedTextRunOptions {
            baseline: self.zero,
            font_size: self.options.font_size,
            direction: self.options.direction,
            missing_glyphs: self.options.missing_glyphs,
        };
        let ((run, span), provenance) = candidate.search(|display, provenance| {
            let configuration = ellipsis_configuration(self.configuration, self.text, provenance)?;
            let run =
                ShapedTextRun::from_text(self.font.clone(), display, run_options, &configuration)
                    .map_err(|error| TextLayoutError::EllipsisRun {
                    error,
                    provenance: provenance.clone(),
                })?;
            let span = shaped_pen_span(&run)?;
            let width = shaped_flow_width(&run, span, self.logical_advance_width);
            Ok(((run, span), width))
        })?;
        Ok((run, span, provenance))
    }

    fn append_paragraph(
        &mut self,
        lines: &mut Vec<ShapedTextLayoutLine>,
        paragraph: Range<usize>,
    ) -> Result<(), TextLayoutError> {
        let word_breaks = matches!(
            self.options.wrap,
            ShapedTextWrapMode::Word | ShapedTextWrapMode::WordCluster
        )
        .then(|| {
            crate::text_boundaries::TextLineBreakMap::for_gtk_paragraph(
                &self.text[paragraph.clone()],
                usize::MAX,
            )
            .map_err(TextLayoutError::Boundary)
        })
        .transpose()?;
        let mut start = paragraph.start;
        let initial_lines = lines.len();
        let paragraph_width = self.options.width;
        loop {
            let first_line = lines.len() == initial_lines;
            let indent = if self.indent >= 0.0 {
                if first_line { self.indent } else { 0.0 }
            } else if first_line {
                0.0
            } else {
                -self.indent
            };
            self.options.width = (paragraph_width - indent).max(0.0);
            self.tab_indent = if self.options.alignment == TextLineAlignment::Center {
                0.0
            } else {
                indent
            };
            let (full, full_span) = self.shape(start..paragraph.end)?;
            let whole = paragraph.end - start;
            let final_slot = self
                .fit
                .ellipsis
                .and_then(|ellipsis| ellipsis.maximum_lines_per_paragraph)
                .is_some_and(|maximum| lines.len() - initial_lines + 1 == maximum);
            let (mut run, mut span, selected, provenance) =
                if shaped_flow_width(&full, full_span, self.logical_advance_width)
                    <= self.options.width
                {
                    (full, full_span, whole, None)
                } else if self.options.wrap == ShapedTextWrapMode::None || final_slot {
                    if let Some(ellipsis) = self.fit.ellipsis {
                        let (run, span, provenance) =
                            self.collapse(start..paragraph.end, &full, ellipsis.mode)?;
                        (run, span, whole, Some(provenance))
                    } else if self.fit.retain_overflow {
                        (full, full_span, whole, None)
                    } else {
                        return Err(TextLayoutError::LineTooWide);
                    }
                } else {
                    let boundaries = shaped_boundaries(&full);
                    let text = self.text;
                    let remaining = &text[start..paragraph.end];
                    let mut selected = None;
                    let mut first_word = None;
                    let mut first_cluster = None;
                    if matches!(
                        self.options.wrap,
                        ShapedTextWrapMode::Word | ShapedTextWrapMode::WordCluster
                    ) {
                        let words = shaped_word_breaks(
                            remaining,
                            &boundaries,
                            word_breaks
                                .as_ref()
                                .ok_or(TextLayoutError::InvalidMetrics)?,
                            start - paragraph.start,
                        );
                        first_word = words.first().copied();
                        selected = self.choose(
                            start,
                            &words,
                            shaped_flow_width(&full, full_span, self.logical_advance_width),
                            paragraph.end,
                        )?;
                    }
                    if selected.is_none()
                        && matches!(
                            self.options.wrap,
                            ShapedTextWrapMode::Cluster | ShapedTextWrapMode::WordCluster
                        )
                    {
                        let cuts: Vec<usize> = boundaries
                            .iter()
                            .filter(|boundary| {
                                boundary.byte != 0
                                    && boundary.byte != remaining.len()
                                    && !boundary.unsafe_to_break
                            })
                            .map(|boundary| boundary.byte)
                            .collect();
                        first_cluster = cuts.first().copied();
                        selected = self.choose(
                            start,
                            &cuts,
                            shaped_flow_width(&full, full_span, self.logical_advance_width),
                            paragraph.end,
                        )?;
                    }
                    if let Some((run, span, selected)) = selected {
                        (run, span, selected, None)
                    } else {
                        if let Some(ellipsis) = self.fit.ellipsis {
                            let selected = first_word.unwrap_or(whole);
                            let range = start..start + selected;
                            let (run, span, provenance) = if selected == whole {
                                self.collapse(range, &full, ellipsis.mode)?
                            } else {
                                let (word, _) = self.shape(range.clone())?;
                                self.collapse(range, &word, ellipsis.mode)?
                            };
                            (run, span, selected, Some(provenance))
                        } else if self.fit.retain_overflow {
                            let selected = if self.options.wrap == ShapedTextWrapMode::Word {
                                first_word.unwrap_or(whole)
                            } else {
                                first_cluster.unwrap_or(whole)
                            };
                            let (run, span) = if selected == whole {
                                (full, full_span)
                            } else {
                                self.shape_wrap_candidate(start, selected, paragraph.end)?
                            };
                            (run, span, selected, None)
                        } else {
                            return Err(TextLayoutError::LineTooWide);
                        }
                    }
                };
            if self.logical_advance_width && provenance.is_none() {
                crate::text_run::space_shaped_line(
                    self.text,
                    &mut [crate::text_run::TextLineItem::Glyphs {
                        run: &mut run,
                        source_byte: start,
                    }],
                    self.options.direction,
                )?;
                span = shaped_pen_span(&run)?;
            }
            lines.push(ShapedTextLayoutLine {
                run,
                source: start..start + selected,
                hard_break: None,
                pen_span: span,
                ellipsis: provenance,
            });
            start += selected;
            if start == paragraph.end {
                self.options.width = paragraph_width;
                return Ok(());
            }
        }
    }

    fn shape_wrap_candidate(
        &mut self,
        start: usize,
        candidate: usize,
        paragraph_end: usize,
    ) -> Result<(ShapedTextRun, [f64; 2]), TextLayoutError> {
        let end = start + candidate;
        if end > paragraph_end {
            return Err(TextLayoutError::InvalidMetrics);
        }
        let (mut run, _) = self.shape(start..end)?;
        if end < paragraph_end {
            run = run.collapse_final_space_for_layout()?;
            if !self.logical_advance_width {
                let direction = run.options().direction;
                crate::text_run::space_shaped_line(
                    self.text,
                    &mut [crate::text_run::TextLineItem::Glyphs {
                        run: &mut run,
                        source_byte: start,
                    }],
                    direction,
                )?;
            }
        }
        let span = shaped_pen_span(&run)?;
        Ok((run, span))
    }

    fn choose(
        &mut self,
        start: usize,
        candidates: &[usize],
        original_width: f64,
        paragraph_end: usize,
    ) -> Result<Option<(ShapedTextRun, [f64; 2], usize)>, TextLayoutError> {
        if self.fit.ellipsis.is_some() {
            return self.choose_estimated(start, candidates, original_width, paragraph_end);
        }
        for candidate in candidates.iter().rev().copied() {
            let (run, span) = self.shape_wrap_candidate(start, candidate, paragraph_end)?;
            if shaped_flow_width(&run, span, self.logical_advance_width) <= self.options.width {
                return Ok(Some((run, span, candidate)));
            }
        }
        Ok(None)
    }

    // Ellipsized wrapping bisects candidate cuts from width estimates instead of a linear scan.
    fn choose_estimated(
        &mut self,
        start: usize,
        candidates: &[usize],
        original_width: f64,
        paragraph_end: usize,
    ) -> Result<Option<(ShapedTextRun, [f64; 2], usize)>, TextLayoutError> {
        let mut lower = 0;
        let mut upper = candidates.len();
        let mut best = None;
        let mut estimated = candidates.last().map_or(0, |candidate| {
            (*candidate as f64 * self.options.width / original_width).floor() as usize
        });
        while lower < upper {
            let index = candidates
                .partition_point(|candidate| *candidate <= estimated)
                .saturating_sub(1)
                .clamp(lower, upper - 1);
            let candidate = candidates[index];
            let (run, span) = self.shape_wrap_candidate(start, candidate, paragraph_end)?;
            let width = shaped_flow_width(&run, span, self.logical_advance_width);
            if width <= self.options.width {
                lower = index + 1;
                best = Some((run, span, candidate));
            } else {
                upper = index;
            }
            estimated = if width > 0.0 {
                (candidate as f64 * self.options.width / width).floor() as usize
            } else {
                candidates.last().copied().unwrap_or(0)
            };
        }
        Ok(best)
    }
}

fn shaped_flow_width(run: &ShapedTextRun, span: [f64; 2], logical_advance: bool) -> f64 {
    if logical_advance {
        run.advance()[0]
    } else {
        span[1] - span[0]
    }
}

fn shaped_pen_span(run: &ShapedTextRun) -> Result<[f64; 2], TextLayoutError> {
    let mut pen = 0.0f64;
    let mut minimum = 0.0f64;
    let mut maximum = 0.0f64;
    for (index, glyph) in run.glyphs().iter().enumerate() {
        if glyph.source.y_advance != 0 {
            return Err(TextLayoutError::InvalidShapedFlow);
        }
        pen += run
            .glyph_advance(index)
            .ok_or(TextLayoutError::InvalidMetrics)?[0];
        if !pen.is_finite() {
            return Err(TextLayoutError::InvalidMetrics);
        }
        minimum = minimum.min(pen);
        maximum = maximum.max(pen);
    }
    let span = [minimum, maximum];
    if !span[0].is_finite() || !span[1].is_finite() || !(span[1] - span[0]).is_finite() {
        return Err(TextLayoutError::InvalidMetrics);
    }
    Ok(span)
}

// Map document feature ranges onto the candidate display; empty ranges keep their insertion point.
fn ellipsis_configuration(
    configuration: &TextShapingConfig,
    text: &str,
    provenance: &TextLineEllipsis,
) -> Result<TextShapingConfig, TextLayoutError> {
    let mut result = copy_shaping_configuration(configuration, text, 0..text.len())?;
    result.features.clear();
    for feature in &configuration.features {
        if let Some(range) = &feature.bytes {
            if range.is_empty() {
                let offset = provenance
                    .segments
                    .iter()
                    .find_map(|segment| {
                        let source = segment.source.as_ref()?;
                        (range.start >= source.start && range.start <= source.end)
                            .then(|| segment.display.start + range.start - source.start)
                    })
                    .unwrap_or_else(|| {
                        provenance
                            .segments
                            .iter()
                            .find(|segment| segment.source.is_none())
                            .expect("marker segment")
                            .display
                            .start
                    });
                push_ellipsis_feature(&mut result, feature, Some(offset..offset));
            } else {
                for segment in &provenance.segments {
                    if let Some(source) = &segment.source {
                        let start = range.start.max(source.start);
                        let end = range.end.min(source.end);
                        if start < end {
                            push_ellipsis_feature(
                                &mut result,
                                feature,
                                Some(
                                    segment.display.start + start - source.start
                                        ..segment.display.start + end - source.start,
                                ),
                            );
                        }
                    }
                }
            }
        } else {
            push_ellipsis_feature(&mut result, feature, None);
        }
    }
    Ok(result)
}

fn push_ellipsis_feature(
    configuration: &mut TextShapingConfig,
    feature: &TextShapeFeature,
    bytes: Option<Range<usize>>,
) {
    configuration.features.push(TextShapeFeature {
        tag: feature.tag,
        value: feature.value,
        bytes,
    });
}

// Sorted distinct cluster starts plus both run ends; a byte is unsafe if any glyph there is.
fn shaped_boundaries(run: &ShapedTextRun) -> Vec<ShapedBoundary> {
    let mut boundaries = Vec::with_capacity(run.glyphs().len() + 2);
    boundaries.push(ShapedBoundary {
        byte: 0,
        unsafe_to_break: false,
    });
    for glyph in run.glyphs() {
        boundaries.push(ShapedBoundary {
            byte: glyph.source.byte_cluster,
            unsafe_to_break: glyph.source.unsafe_to_break,
        });
    }
    boundaries.push(ShapedBoundary {
        byte: run.text().len(),
        unsafe_to_break: false,
    });
    boundaries.sort_unstable_by_key(|boundary| boundary.byte);
    let mut write = 0;
    for read in 0..boundaries.len() {
        let entry = boundaries[read];
        if write != 0 && boundaries[write - 1].byte == entry.byte {
            boundaries[write - 1].unsafe_to_break |= entry.unsafe_to_break;
        } else {
            boundaries[write] = entry;
            write += 1;
        }
    }
    boundaries.truncate(write);
    boundaries
}

fn shaped_word_breaks(
    text: &str,
    boundaries: &[ShapedBoundary],
    opportunities: &crate::text_boundaries::TextLineBreakMap,
    start: usize,
) -> Vec<usize> {
    let admitted = |byte| {
        boundaries
            .binary_search_by_key(&byte, |boundary| boundary.byte)
            .ok()
            .is_some_and(|index| !boundaries[index].unsafe_to_break)
    };
    let mut cuts = Vec::new();
    let first = opportunities
        .boundaries()
        .partition_point(|boundary| boundary.position.byte_offset <= start);
    for boundary in &opportunities.boundaries()[first..] {
        let byte = boundary.position.byte_offset - start;
        if byte > text.len() {
            break;
        }
        if boundary.opportunity != crate::text_boundaries::TextLineBreak::Prohibited
            && admitted(byte)
        {
            cuts.push(byte);
        }
    }
    cuts
}

const TEXT_CLIP_UNITS_PER_PIXEL: i64 = 1024;
const TEXT_CLIP_HALF_PIXEL: i64 = TEXT_CLIP_UNITS_PER_PIXEL / 2;
// Pango units are 32-bit fixed point at 1024 per pixel; larger logical coordinates refuse.
const TEXT_CLIP_MAX_PIXELS: f64 = (i32::MAX / TEXT_CLIP_UNITS_PER_PIXEL as i32) as f64;

// Coordinates belong to the retained logical line; interior grapheme bytes can give distinct strong
// and weak positions; synthetic ranges refuse. Pango1.56.4 pango-layout.c, LGPL-2.0-or-later.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextLineCursorGeometry {
    pub line_x: f64,
    pub line_width: f64,
    pub strong_x: f64,
    pub weak_x: f64,
    pub top: f64,
    pub height: f64,
}

/// Layout cursor coordinates in 1/1024 logical-pixel units before GTK nearest-pixel conversion;
/// strong and weak carets may be on different lines.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TextCursorRectangle {
    pub x: i32,
    pub y: i32,
    pub height: i32,
}

impl TextCursorRectangle {
    pub fn pixels(self) -> Result<crate::geometry::GdkRectangle, TextClipError> {
        let pixel = |value| {
            i32::try_from(text_clip_pixels(i64::from(value))?)
                .map_err(|_| TextClipError::InvalidGeometry)
        };
        Ok(crate::geometry::GdkRectangle {
            x: pixel(self.x)?,
            y: pixel(self.y)?,
            width: 0,
            height: pixel(self.height)?,
        })
    }
}

pub(crate) struct TextLineCursorPixels {
    pub line_width: i32,
    pub strong_x: i32,
    pub weak_x: i32,
}

impl TextLineCursorGeometry {
    pub fn cursor_rectangles(self) -> Result<[TextCursorRectangle; 2], TextClipError> {
        let units = |value| {
            i32::try_from(text_clip_units(value)?).map_err(|_| TextClipError::InvalidGeometry)
        };
        let y = units(self.top)?;
        let height = units(self.height)?;
        Ok([
            TextCursorRectangle {
                x: units(self.strong_x)?,
                y,
                height,
            },
            TextCursorRectangle {
                x: units(self.weak_x)?,
                y,
                height,
            },
        ])
    }

    pub(crate) fn scroll_pixels(&self) -> Result<TextLineCursorPixels, TextClipError> {
        let pixel = |value| i32::try_from(value).map_err(|_| TextClipError::InvalidGeometry);
        Ok(TextLineCursorPixels {
            line_width: pixel(text_clip_pixels(text_clip_units(self.line_width)?)?)?,
            strong_x: pixel(
                text_clip_units(self.strong_x - self.line_x)? / TEXT_CLIP_UNITS_PER_PIXEL,
            )?,
            weak_x: pixel(text_clip_units(self.weak_x - self.line_x)? / TEXT_CLIP_UNITS_PER_PIXEL)?,
        })
    }
}

#[derive(Debug)]
pub enum TextClipError {
    InvalidRange,
    InvalidLine,
    InvalidGeometry,
    Font(crate::font::FontError),
    Cursor(crate::text_boundaries::CursorBoundaryError),
    InvalidProvenance,
    IncompleteGlyphCoverage,
    UnsupportedVerticalRun,
}

impl std::fmt::Display for TextClipError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "text logical clip: {self:?}")
    }
}

impl std::error::Error for TextClipError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Font(error) => Some(error),
            Self::Cursor(error) => Some(error),
            _ => None,
        }
    }
}

// A clip consumes retained logical advances, never ink bounds; byte ranges are document-relative.
// Unsupported provenance refuses before a region is returned, never a partly accepted selection.
struct TextClipSpan {
    source: Range<usize>,
    horizontal: [f64; 2],
    glyphs: Range<usize>,
    pen_before: f64,
}

struct TextClipLine {
    source: Range<usize>,
    spans: Vec<TextClipSpan>,
    logical_x: f64,
    logical_width: f64,
    baseline: f64,
    ascent: f64,
    height: f64,
    layout_edges: [f64; 2],
    rtl: bool,
}

#[derive(Clone, Copy)]
enum TextClipLayout<'a> {
    Scalar(&'a TextLayout),
    Shaped(&'a ShapedTextLayout),
}

impl TextClipLayout<'_> {
    fn text(&self) -> &str {
        match self {
            Self::Scalar(layout) => layout.text(),
            Self::Shaped(layout) => layout.text(),
        }
    }

    fn line_count(&self) -> usize {
        match self {
            Self::Scalar(layout) => layout.lines.len(),
            Self::Shaped(layout) => layout.lines.len(),
        }
    }

    fn line_source(&self, index: usize) -> Range<usize> {
        match self {
            Self::Scalar(layout) => layout.lines[index].source.clone(),
            Self::Shaped(layout) => layout.lines[index].source.clone(),
        }
    }

    fn line(&self, index: usize) -> Result<TextClipLine, TextClipError> {
        let mut spans = Vec::new();
        let (source, metrics, baseline, logical_x, logical_width, layout_edges, rtl) = match self {
            Self::Scalar(layout) => {
                let line = &layout.lines[index];
                let run = line.run();
                let baseline = run.options().baseline;
                let glyphs = run.glyphs();
                for (index, glyph) in glyphs.iter().enumerate() {
                    let end = glyphs
                        .get(index + 1)
                        .map_or(baseline.x() + run.advance(), |next| next.baseline.x());
                    spans.push(TextClipSpan {
                        source: text_clip_source_range(
                            glyph.byte_start..glyph.byte_end,
                            line.source.start,
                            line.ellipsis.as_ref(),
                        )?,
                        horizontal: [glyph.baseline.x(), end],
                        glyphs: index..index + 1,
                        pen_before: glyph.baseline.x() - baseline.x(),
                    });
                }
                (
                    line.source.clone(),
                    layout.metrics,
                    baseline.y(),
                    baseline.x(),
                    run.advance(),
                    [
                        layout.options.origin.x(),
                        layout.options.origin.x() + layout.alignment_width,
                    ],
                    false,
                )
            }
            Self::Shaped(layout) => {
                let line = &layout.lines[index];
                let run = line.run();
                let baseline = run.options().baseline;
                let glyphs = run.glyphs();
                let mut index = 0;
                let mut pen = 0.0f64;
                while index < glyphs.len() {
                    let first = index;
                    let cluster = glyphs[first].source.byte_cluster;
                    let start_pen = pen;
                    while index < glyphs.len() && glyphs[index].source.byte_cluster == cluster {
                        let advance = run
                            .glyph_advance(index)
                            .ok_or(TextClipError::InvalidGeometry)?;
                        if advance[1] != 0.0 {
                            return Err(TextClipError::UnsupportedVerticalRun);
                        }
                        pen += advance[0];
                        if !pen.is_finite() {
                            return Err(TextClipError::InvalidGeometry);
                        }
                        index += 1;
                    }
                    let edges = if run.options().direction == TextShapeDirection::RightToLeft {
                        [pen, start_pen]
                    } else {
                        [start_pen, pen]
                    };
                    spans.push(TextClipSpan {
                        source: text_clip_source_range(
                            cluster..glyphs[first].byte_end,
                            line.source.start,
                            line.ellipsis.as_ref(),
                        )?,
                        horizontal: [baseline.x() + edges[0], baseline.x() + edges[1]],
                        glyphs: first..index,
                        pen_before: start_pen,
                    });
                }
                spans.sort_unstable_by_key(|span| span.source.start);
                (
                    line.source.clone(),
                    layout.metrics,
                    baseline.y(),
                    baseline.x() + line.pen_span[0],
                    line.width(),
                    [
                        layout.options.origin.x(),
                        layout.options.origin.x() + layout.alignment_width,
                    ],
                    run.options().direction == TextShapeDirection::RightToLeft,
                )
            }
        };
        if !logical_width.is_finite() || logical_width < 0.0 || metrics.ascent < metrics.descent {
            return Err(TextClipError::InvalidGeometry);
        }
        let mut covered = source.start;
        for span in &spans {
            if span.source.start != covered || span.source.end > source.end {
                return Err(TextClipError::IncompleteGlyphCoverage);
            }
            covered = span.source.end;
        }
        if covered != source.end {
            return Err(TextClipError::IncompleteGlyphCoverage);
        }
        Ok(TextClipLine {
            source,
            spans,
            logical_x,
            logical_width,
            baseline,
            ascent: metrics.ascent,
            height: metrics.ascent - metrics.descent,
            layout_edges,
            rtl,
        })
    }

    fn cursor_positions(
        &self,
        line: usize,
        byte: usize,
    ) -> Result<TextLineCursorGeometry, TextClipError> {
        if line >= self.line_count() {
            return Err(TextClipError::InvalidLine);
        }
        let synthetic = match self {
            Self::Scalar(layout) => layout.lines[line].ellipsis.is_some(),
            Self::Shaped(layout) => layout.lines[line].ellipsis.is_some(),
        };
        if synthetic {
            return Err(TextClipError::InvalidProvenance);
        }
        let text = self.text();
        if !text.is_char_boundary(byte) {
            return Err(TextClipError::InvalidRange);
        }
        let geometry = self.line(line)?;
        if byte < geometry.source.start || byte > geometry.source.end {
            return Err(TextClipError::InvalidRange);
        }
        let cursor = crate::text_boundaries::TextCursorMap::for_gtk_text(text, usize::MAX)
            .map_err(TextClipError::Cursor)?;
        let boundaries = cursor.boundaries();
        let next = boundaries.partition_point(|boundary| boundary.byte_offset < byte);
        let after = boundaries
            .get(next)
            .ok_or(TextClipError::InvalidRange)?
            .byte_offset;
        let before = if after == byte {
            byte
        } else {
            boundaries
                .get(next.checked_sub(1).ok_or(TextClipError::InvalidRange)?)
                .ok_or(TextClipError::InvalidRange)?
                .byte_offset
        };
        if before < geometry.source.start || after > geometry.source.end {
            return Err(TextClipError::IncompleteGlyphCoverage);
        }
        let font = match self {
            Self::Scalar(layout) => layout.lines[line].run.font().as_ref(),
            Self::Shaped(layout) => layout.lines[line].run.font().as_ref(),
        };
        let mut font_carets = TextClipFontCarets::new(font);
        let mut edge = |byte| -> Result<f64, TextClipError> {
            if byte == geometry.source.start {
                return Ok(geometry.logical_x
                    + if geometry.rtl {
                        geometry.logical_width
                    } else {
                        0.0
                    });
            }
            if byte == geometry.source.end {
                return Ok(geometry.logical_x
                    + if geometry.rtl {
                        0.0
                    } else {
                        geometry.logical_width
                    });
            }
            for span in &geometry.spans {
                if byte == span.source.start {
                    return Ok(span.horizontal[0]);
                }
                if byte == span.source.end {
                    return Ok(span.horizontal[1]);
                }
                if byte > span.source.start && byte < span.source.end {
                    let next = boundaries.partition_point(|boundary| boundary.byte_offset <= byte);
                    let end = boundaries
                        .get(next)
                        .ok_or(TextClipError::InvalidRange)?
                        .byte_offset
                        .min(span.source.end);
                    let start = i32::try_from(byte).map_err(|_| TextClipError::InvalidRange)?;
                    let end = i32::try_from(end).map_err(|_| TextClipError::InvalidRange)?;
                    return Ok(span.selected_edges(
                        *self,
                        line,
                        &(start..end),
                        &cursor,
                        &mut font_carets,
                    )?[0]);
                }
            }
            Err(TextClipError::IncompleteGlyphCoverage)
        };
        let result = TextLineCursorGeometry {
            line_x: geometry.logical_x,
            line_width: geometry.logical_width,
            strong_x: edge(before)?,
            weak_x: edge(after)?,
            top: geometry.baseline - geometry.ascent,
            height: geometry.height,
        };
        for value in [
            result.line_x,
            result.line_width,
            result.strong_x,
            result.weak_x,
            result.top,
            result.height,
        ] {
            text_clip_units(value)?;
        }
        Ok(result)
    }

    fn region(
        &self,
        line: Option<usize>,
        x_origin: i32,
        y_origin: i32,
        ranges: &[Range<i32>],
        extend_line_edges: bool,
    ) -> Result<crate::gdk_window::GdkWindowRegion, TextClipError> {
        if line.is_some_and(|index| index >= self.line_count()) {
            return Err(TextClipError::InvalidLine);
        }
        let text = self.text();
        for range in ranges {
            if range.start > range.end
                || [range.start, range.end].iter().any(|index| {
                    *index >= 0
                        && (*index as usize) < text.len()
                        && !text.is_char_boundary(*index as usize)
                })
            {
                return Err(TextClipError::InvalidRange);
            }
        }
        let mut region = crate::gdk_window::GdkWindowRegion::default();
        if ranges.iter().all(|range| range.start == range.end) {
            return Ok(region);
        }
        let cursor = crate::text_boundaries::TextCursorMap::for_gtk_text(text, usize::MAX)
            .map_err(TextClipError::Cursor)?;
        let indices = line.map_or(0..self.line_count(), |index| index..index + 1);
        for index in indices {
            let source = self.line_source(index);
            let intersects = |range: &Range<i32>| {
                range.start != range.end
                    && i64::from(range.end) >= source.start as i64
                    && i64::from(range.start) < source.end as i64
            };
            if !ranges.iter().any(intersects) {
                continue;
            }
            let geometry = self.line(index)?;
            let font = match self {
                Self::Scalar(layout) => layout.lines[index].run.font().as_ref(),
                Self::Shaped(layout) => layout.lines[index].run.font().as_ref(),
            };
            let mut font_carets = TextClipFontCarets::new(font);
            let units_x = text_clip_units(geometry.logical_x)?;
            let units_baseline = text_clip_units(geometry.baseline)?;
            let units_top = text_clip_units(geometry.baseline - geometry.ascent)?;
            let units_height = text_clip_units(geometry.height)?;
            let y_offset = text_clip_pixels(units_baseline - units_top)?;
            let height = text_clip_pixels(units_baseline - units_top + units_height)? - y_offset;
            let origin_x = i64::from(x_origin)
                + if line.is_none() {
                    text_clip_pixels(units_x)?
                } else {
                    0
                };
            let origin_y = i64::from(y_origin)
                + if line.is_none() {
                    text_clip_pixels(units_baseline)?
                } else {
                    0
                };
            let mut append = |edges: [f64; 2]| -> Result<(), TextClipError> {
                let edges = [edges[0].min(edges[1]), edges[0].max(edges[1])];
                let left = text_clip_pixels(text_clip_units(edges[0])? - units_x)?;
                let right = text_clip_pixels(text_clip_units(edges[1])? - units_x)?;
                let rectangle = crate::geometry::PixelRect::new(
                    origin_x + left,
                    origin_y - y_offset,
                    u32::try_from(right - left).map_err(|_| TextClipError::InvalidGeometry)?,
                    u32::try_from(height).map_err(|_| TextClipError::InvalidGeometry)?,
                )
                .map_err(|_| TextClipError::InvalidGeometry)?;
                region.union_rectangle(rectangle);
                Ok(())
            };
            for range in ranges.iter().filter(|range| intersects(range)) {
                let before = i64::from(range.start) < geometry.source.start as i64;
                let after = i64::from(range.end) > geometry.source.end as i64;
                if extend_line_edges
                    && (if geometry.rtl { after } else { before })
                    && geometry.logical_x > geometry.layout_edges[0]
                {
                    append([geometry.layout_edges[0], geometry.logical_x])?;
                }
                let mut run_edges: Option<[f64; 2]> = None;
                for span in &geometry.spans {
                    if i64::from(range.start) < span.source.end as i64
                        && i64::from(range.end) > span.source.start as i64
                    {
                        let edges =
                            span.selected_edges(*self, index, range, &cursor, &mut font_carets)?;
                        if let Some(run) = run_edges.as_mut() {
                            run[1] = edges[1];
                        } else {
                            run_edges = Some(edges);
                        }
                    }
                }
                if let Some(edges) = run_edges {
                    append(edges)?;
                }
                let right = geometry.logical_x + geometry.logical_width;
                if extend_line_edges
                    && (if geometry.rtl { before } else { after })
                    && right < geometry.layout_edges[1]
                {
                    append([right, geometry.layout_edges[1]])?;
                }
            }
        }
        Ok(region)
    }
}

// Lazily parsed GDEF glyph classes and ligature carets for one line font.
struct TextClipFontCarets<'a> {
    font: &'a Font,
    definitions: Option<Option<crate::font::FontGlyphDefinitions<'a>>>,
}

impl<'a> TextClipFontCarets<'a> {
    fn new(font: &'a Font) -> Self {
        Self {
            font,
            definitions: None,
        }
    }

    fn definitions(
        &mut self,
    ) -> Result<Option<&crate::font::FontGlyphDefinitions<'a>>, TextClipError> {
        if self.definitions.is_none() {
            self.definitions = Some(self.font.glyph_definitions().map_err(TextClipError::Font)?);
        }
        Ok(self
            .definitions
            .as_ref()
            .expect("queried GDEF metadata")
            .as_ref())
    }

    fn glyph_class(
        &mut self,
        glyph: crate::font::GlyphId,
    ) -> Result<crate::font::FontGlyphClass, TextClipError> {
        match self.definitions()? {
            Some(definitions) => definitions.glyph_class(glyph).map_err(TextClipError::Font),
            None => Ok(crate::font::FontGlyphClass::Unclassified),
        }
    }

    fn coordinate(
        &mut self,
        glyph: crate::font::GlyphId,
        index: usize,
    ) -> Result<Option<crate::font::FontLigatureCaret>, TextClipError> {
        let Some(definitions) = self.definitions()? else {
            return Ok(None);
        };
        match definitions
            .ligature_carets(glyph)
            .map_err(TextClipError::Font)?
        {
            Some(carets) => carets.get(index, None).map_err(TextClipError::Font),
            None => Ok(None),
        }
    }
}

impl TextClipSpan {
    fn selected_edges<'a>(
        &self,
        layout: TextClipLayout<'a>,
        line: usize,
        range: &Range<i32>,
        cursor: &crate::text_boundaries::TextCursorMap,
        font_carets: &mut TextClipFontCarets<'a>,
    ) -> Result<[f64; 2], TextClipError> {
        let boundaries = cursor.boundaries();
        let first = boundaries.partition_point(|boundary| boundary.byte_offset < self.source.start);
        let last = boundaries.partition_point(|boundary| boundary.byte_offset < self.source.end);
        let boundaries = &boundaries[first..last];
        if boundaries.is_empty() {
            return Ok([self.horizontal[0]; 2]);
        }
        let start = usize::try_from(i64::from(range.start).max(self.source.start as i64))
            .map_err(|_| TextClipError::InvalidRange)?;
        let end = usize::try_from(i64::from(range.end).min(self.source.end as i64))
            .map_err(|_| TextClipError::InvalidRange)?;
        let previous = layout
            .text()
            .get(..end)
            .and_then(|prefix| prefix.char_indices().next_back())
            .map(|(index, _)| index)
            .ok_or(TextClipError::InvalidRange)?;
        let leading = boundaries.partition_point(|boundary| boundary.byte_offset < start);
        let trailing = (boundaries.partition_point(|boundary| boundary.byte_offset < previous) + 1)
            .min(boundaries.len());
        let mut edge = |offset| -> Result<f64, TextClipError> {
            if offset == 0 {
                return Ok(self.horizontal[0]);
            }
            if offset == boundaries.len() {
                return Ok(self.horizontal[1]);
            }
            let position = match layout {
                TextClipLayout::Shaped(layout) => {
                    self.font_caret(&layout.lines[line], offset - 1, font_carets)?
                }
                TextClipLayout::Scalar(layout) => {
                    let run = layout.lines[line].run();
                    let glyph = run
                        .glyphs()
                        .get(self.glyphs.start)
                        .ok_or(TextClipError::InvalidGeometry)?;
                    font_carets
                        .coordinate(glyph.glyph, offset - 1)?
                        .map(|caret| {
                            self.horizontal[0]
                                + caret.design_units * run.options().font_size
                                    / f64::from(run.font().units_per_em())
                                + f64::from(caret.device_pixels)
                        })
                }
            };
            if let Some(position) = position {
                text_clip_units(position)?;
                return Ok(position);
            }
            let first = i128::from(text_clip_units(self.horizontal[0])?);
            let last = i128::from(text_clip_units(self.horizontal[1])?);
            let count = boundaries.len() as i128;
            let offset = offset as i128;
            let units = ((count - offset) * first + offset * last) / count;
            let units = i64::try_from(units).map_err(|_| TextClipError::InvalidGeometry)?;
            Ok(units as f64 / TEXT_CLIP_UNITS_PER_PIXEL as f64)
        };
        Ok([edge(leading)?, edge(trailing)?])
    }

    fn font_caret(
        &self,
        line: &ShapedTextLayoutLine,
        caret: usize,
        cache: &mut TextClipFontCarets<'_>,
    ) -> Result<Option<f64>, TextClipError> {
        let run = line.run();
        let font = run.font();
        if !std::ptr::eq(font.as_ref(), cache.font) {
            return Err(TextClipError::InvalidGeometry);
        }
        // Fallback glyphs index another font's GDEF; their clusters split evenly instead.
        if self
            .glyphs
            .clone()
            .any(|index| !Arc::ptr_eq(run.glyph_font(index), font))
        {
            return Ok(None);
        }
        let mut selected = None;
        let mut selected_pen = 0.0;
        let mut pen = self.pen_before;
        for index in self.glyphs.clone() {
            if run.glyph_is_tab(index) {
                return Ok(None);
            }
            let glyph = &run.glyphs()[index];
            if self.glyphs.len() == 1
                || cache.glyph_class(glyph.source.glyph)? != crate::font::FontGlyphClass::Mark
            {
                if selected.is_some() {
                    return Ok(None);
                }
                selected = Some(index);
                selected_pen = pen;
            }
            pen += run
                .glyph_advance(index)
                .ok_or(TextClipError::InvalidGeometry)?[0];
            if !pen.is_finite() {
                return Err(TextClipError::InvalidGeometry);
            }
        }
        let Some(index) = selected else {
            return Ok(None);
        };
        let glyph = &run.glyphs()[index];
        // Runs are shaped in design units without ppem/hinting; device deltas stay zero.
        let Some(caret) = cache.coordinate(glyph.source.glyph, caret)? else {
            return Ok(None);
        };
        let scale = run.options().font_size / f64::from(font.units_per_em());
        let base = if run.options().direction == TextShapeDirection::RightToLeft {
            self.horizontal[1]
        } else {
            self.horizontal[0]
        };
        let offset = glyph.baseline.x() - run.options().baseline.x() - selected_pen;
        let position = base + caret.design_units * scale + offset + f64::from(caret.device_pixels);
        text_clip_units(position)?;
        Ok(Some(position))
    }
}

fn text_clip_source_range(
    display: Range<usize>,
    origin: usize,
    ellipsis: Option<&TextLineEllipsis>,
) -> Result<Range<usize>, TextClipError> {
    let Some(ellipsis) = ellipsis else {
        return Ok(origin + display.start..origin + display.end);
    };
    let boundary = |position: usize| -> Result<usize, TextClipError> {
        for segment in &ellipsis.segments {
            if position < segment.display.start || position > segment.display.end {
                continue;
            }
            if let Some(source) = &segment.source {
                return Ok(source.start + position - segment.display.start);
            }
            if position == segment.display.start {
                return Ok(ellipsis.omitted.start);
            }
            if position == segment.display.end {
                return Ok(ellipsis.omitted.end);
            }
            return Err(TextClipError::InvalidProvenance);
        }
        Err(TextClipError::InvalidProvenance)
    };
    let start = boundary(display.start)?;
    let end = boundary(display.end)?;
    if start > end || start < ellipsis.original.start || end > ellipsis.original.end {
        return Err(TextClipError::InvalidProvenance);
    }
    Ok(start..end)
}

fn text_clip_units(value: f64) -> Result<i64, TextClipError> {
    if !value.is_finite() || value.abs() > TEXT_CLIP_MAX_PIXELS {
        return Err(TextClipError::InvalidGeometry);
    }
    Ok((value * TEXT_CLIP_UNITS_PER_PIXEL as f64 + 0.5).floor() as i64)
}

fn text_clip_pixels(units: i64) -> Result<i64, TextClipError> {
    units
        .checked_add(TEXT_CLIP_HALF_PIXEL)
        .map(|rounded| rounded.div_euclid(TEXT_CLIP_UNITS_PER_PIXEL))
        .ok_or(TextClipError::InvalidGeometry)
}

impl TextLayout {
    pub fn line_cursor_positions(
        &self,
        line: usize,
        byte: usize,
    ) -> Result<TextLineCursorGeometry, TextClipError> {
        TextClipLayout::Scalar(self).cursor_positions(line, byte)
    }

    pub fn get_clip_region(
        &self,
        x_origin: i32,
        y_origin: i32,
        ranges: &[Range<i32>],
    ) -> Result<crate::gdk_window::GdkWindowRegion, TextClipError> {
        TextClipLayout::Scalar(self).region(None, x_origin, y_origin, ranges, true)
    }

    // Line origins use the logical line-left and baseline. Whole-layout origins
    // instead offset retained layout coordinates. This distinction matches GDK.
    pub fn line_get_clip_region(
        &self,
        line: usize,
        x_origin: i32,
        y_origin: i32,
        ranges: &[Range<i32>],
    ) -> Result<crate::gdk_window::GdkWindowRegion, TextClipError> {
        TextClipLayout::Scalar(self).region(Some(line), x_origin, y_origin, ranges, true)
    }
}

// Horizontal cluster extents of one itemized line in layout bytes: glyphs of a cluster share its
// advance and split it evenly by scalar; an ellipsis part spans its whole omitted range.
fn itemized_line_extents(
    line: &ItemizedTextLayoutLine,
    text: &str,
) -> Result<Vec<(Range<usize>, [f64; 2])>, TextClipError> {
    let body = &line.body;
    let offset = line
        .source
        .start
        .checked_sub(body.paragraph_byte_range().start)
        .ok_or(TextClipError::InvalidProvenance)?;
    let mut extents = Vec::new();
    for part in body.parts() {
        let base = offset + part.item.bytes.start;
        let origin = part.run.options().baseline.x();
        if part.ellipsis {
            let bytes = offset + part.item.bytes.start..offset + part.item.bytes.end;
            extents.push((
                bytes,
                [origin + part.pen_span[0], origin + part.pen_span[1]],
            ));
            continue;
        }
        let glyphs = part.run.glyphs();
        let scale = part.run.options().font_size / f64::from(part.run.font().units_per_em());
        for (index, glyph) in glyphs.iter().enumerate() {
            let advance = part
                .run
                .glyph_advance(index)
                .ok_or(TextClipError::InvalidGeometry)?[0];
            let x = glyph.baseline.x() - f64::from(glyph.source.x_offset) * scale;
            let start = base + glyph.source.byte_cluster;
            let end = base + glyph.byte_end;
            let cluster = text
                .get(start..end)
                .ok_or(TextClipError::InvalidProvenance)?;
            let count = cluster.chars().count().max(1);
            let share = advance / count as f64;
            let rtl = part.item.level % 2 != 0;
            for (position, (byte, scalar)) in cluster.char_indices().enumerate() {
                let slot = if rtl { count - 1 - position } else { position };
                let left = x + share * slot as f64;
                extents.push((
                    start + byte..start + byte + scalar.len_utf8(),
                    [left, left + share],
                ));
            }
        }
    }
    Ok(extents)
}

impl ItemizedTextLayout {
    /// GDK pango_layout_get_clip_region over mixed-direction, mixed-font parts: line-height boxes
    /// for touched cluster x ranges; ranges continuing past a line edge reach the layout box edge.
    pub fn get_clip_region(
        &self,
        x_origin: i32,
        y_origin: i32,
        ranges: &[Range<i32>],
    ) -> Result<crate::gdk_window::GdkWindowRegion, TextClipError> {
        self.clip_region(None, x_origin, y_origin, ranges)
    }

    /// pango_layout_get_cursor_pos at a layout byte index, as [strong, weak] in layout coordinates.
    /// The line is the last starting at or before the index; scalar edges use cluster shares.
    pub fn get_cursor_pos(&self, index: usize) -> Result<[TextCursorRectangle; 2], TextClipError> {
        let text = self.text.as_str();
        if index > text.len() || !text.is_char_boundary(index) {
            return Err(TextClipError::InvalidRange);
        }
        let mut found = None;
        for line in &self.lines {
            if line.source.start > index {
                break;
            }
            found = Some(line);
            if line.source.end > index {
                break;
            }
        }
        let line = found.ok_or(TextClipError::InvalidLine)?;
        let body = &line.body;
        let rtl = body.paragraph_direction() == crate::text_bidi::TextBidiDirection::RightToLeft;
        let line_x = body
            .parts()
            .first()
            .map_or(self.options.origin.x(), |part| {
                part.run.options().baseline.x() + part.pen_span[0]
            });
        let line_end = line_x + body.width();
        let extents = itemized_line_extents(line, text)?;
        let offset = line
            .source
            .start
            .checked_sub(body.paragraph_byte_range().start)
            .ok_or(TextClipError::InvalidProvenance)?;
        // Leading and trailing x of the scalar at a byte, with its run direction.
        let scalar_edges = |byte: usize| -> Result<(f64, f64, bool), TextClipError> {
            let scalar_rtl = body
                .parts()
                .iter()
                .find(|part| {
                    (offset + part.item.bytes.start..offset + part.item.bytes.end).contains(&byte)
                })
                .map(|part| part.item.level % 2 != 0)
                .ok_or(TextClipError::InvalidProvenance)?;
            let edges = extents
                .iter()
                .find(|(bytes, _)| bytes.contains(&byte))
                .map(|(_, edges)| *edges)
                .ok_or(TextClipError::IncompleteGlyphCoverage)?;
            Ok(if scalar_rtl {
                (edges[1], edges[0], true)
            } else {
                (edges[0], edges[1], false)
            })
        };
        let (start_x, end_x) = if rtl {
            (line_end, line_x)
        } else {
            (line_x, line_end)
        };
        let previous = text[..index]
            .char_indices()
            .next_back()
            .map(|(byte, _)| byte);
        let (before_rtl, trailing) = match previous {
            _ if index == line.source.start => (rtl, start_x),
            Some(byte) if byte < line.source.end => {
                let (_, trailing, scalar_rtl) = scalar_edges(byte)?;
                (scalar_rtl, trailing)
            }
            _ => (rtl, end_x),
        };
        let leading = if index >= line.source.end {
            end_x
        } else {
            scalar_edges(index)?.0
        };
        let (strong, weak) = if before_rtl == rtl {
            (trailing, leading)
        } else {
            (leading, trailing)
        };
        let units = |value| {
            i32::try_from(text_clip_units(value)?).map_err(|_| TextClipError::InvalidGeometry)
        };
        let y = units(body.options().origin.y())?;
        let height = units(body.height())?;
        Ok([
            TextCursorRectangle {
                x: units(strong)?,
                y,
                height,
            },
            TextCursorRectangle {
                x: units(weak)?,
                y,
                height,
            },
        ])
    }

    /// GDK pango_layout_line_get_clip_region: origins name the line's logical left and baseline.
    pub fn line_get_clip_region(
        &self,
        line: usize,
        x_origin: i32,
        y_origin: i32,
        ranges: &[Range<i32>],
    ) -> Result<crate::gdk_window::GdkWindowRegion, TextClipError> {
        self.clip_region(Some(line), x_origin, y_origin, ranges)
    }

    fn clip_region(
        &self,
        only: Option<usize>,
        x_origin: i32,
        y_origin: i32,
        ranges: &[Range<i32>],
    ) -> Result<crate::gdk_window::GdkWindowRegion, TextClipError> {
        if only.is_some_and(|index| index >= self.lines.len()) {
            return Err(TextClipError::InvalidLine);
        }
        let text = self.text.as_str();
        for range in ranges {
            if range.start > range.end
                || [range.start, range.end].iter().any(|index| {
                    *index >= 0
                        && (*index as usize) < text.len()
                        && !text.is_char_boundary(*index as usize)
                })
            {
                return Err(TextClipError::InvalidRange);
            }
        }
        let mut region = crate::gdk_window::GdkWindowRegion::default();
        let origin = self.options.origin;
        let box_width = self.options.width.unwrap_or(self.width);
        let layout_edges = [origin.x(), origin.x() + box_width];
        let indices = only.map_or(0..self.lines.len(), |index| index..index + 1);
        for index in indices {
            let line = &self.lines[index];
            let source = line.source.clone();
            let intersects = |range: &Range<i32>| {
                range.start != range.end
                    && i64::from(range.end) >= source.start as i64
                    && i64::from(range.start) < source.end as i64
            };
            if !ranges.iter().any(intersects) {
                continue;
            }
            let body = &line.body;
            let metrics = body.line_metrics();
            let top = body.options().origin.y();
            let baseline = top + metrics.ascent;
            let logical_x = body.parts().first().map_or(origin.x(), |part| {
                part.run.options().baseline.x() + part.pen_span[0]
            });
            let units_x = text_clip_units(logical_x)?;
            let units_baseline = text_clip_units(baseline)?;
            let units_top = text_clip_units(top)?;
            let units_height = text_clip_units(body.height())?;
            let y_offset = text_clip_pixels(units_baseline - units_top)?;
            let height = text_clip_pixels(units_baseline - units_top + units_height)? - y_offset;
            let (origin_x, origin_y) = if only.is_none() {
                (
                    i64::from(x_origin) + text_clip_pixels(units_x - text_clip_units(origin.x())?)?,
                    i64::from(y_origin)
                        + text_clip_pixels(units_baseline - text_clip_units(origin.y())?)?,
                )
            } else {
                (i64::from(x_origin), i64::from(y_origin))
            };
            let mut append = |edges: [f64; 2]| -> Result<(), TextClipError> {
                let left = text_clip_pixels(text_clip_units(edges[0].min(edges[1]))? - units_x)?;
                let right = text_clip_pixels(text_clip_units(edges[0].max(edges[1]))? - units_x)?;
                if right <= left {
                    return Ok(());
                }
                let rectangle = crate::geometry::PixelRect::new(
                    origin_x + left,
                    origin_y - y_offset,
                    u32::try_from(right - left).map_err(|_| TextClipError::InvalidGeometry)?,
                    u32::try_from(height).map_err(|_| TextClipError::InvalidGeometry)?,
                )
                .map_err(|_| TextClipError::InvalidGeometry)?;
                region.union_rectangle(rectangle);
                Ok(())
            };
            let extents = itemized_line_extents(line, text)?;
            let rtl =
                body.paragraph_direction() == crate::text_bidi::TextBidiDirection::RightToLeft;
            let right = logical_x + body.width();
            for range in ranges.iter().filter(|range| intersects(range)) {
                let before = i64::from(range.start) < source.start as i64;
                let after = i64::from(range.end) > source.end as i64;
                if (if rtl { after } else { before }) && logical_x > layout_edges[0] {
                    append([layout_edges[0], logical_x])?;
                }
                let mut selected: Vec<[f64; 2]> = extents
                    .iter()
                    .filter(|(bytes, _)| {
                        i64::from(range.start) < bytes.end as i64
                            && i64::from(range.end) > bytes.start as i64
                    })
                    .map(|(_, edges)| *edges)
                    .collect();
                selected.sort_by(|a, b| a[0].total_cmp(&b[0]));
                let mut merged: Option<[f64; 2]> = None;
                for edges in selected {
                    match merged.as_mut() {
                        Some(current) if edges[0] <= current[1] => {
                            current[1] = current[1].max(edges[1]);
                        }
                        _ => {
                            if let Some(previous) = merged.replace(edges) {
                                append(previous)?;
                            }
                        }
                    }
                }
                if let Some(last) = merged {
                    append(last)?;
                }
                if (if rtl { before } else { after }) && right < layout_edges[1] {
                    append([right, layout_edges[1]])?;
                }
            }
        }
        Ok(region)
    }
}

impl ShapedTextLayout {
    pub fn line_cursor_positions(
        &self,
        line: usize,
        byte: usize,
    ) -> Result<TextLineCursorGeometry, TextClipError> {
        TextClipLayout::Shaped(self).cursor_positions(line, byte)
    }

    // Input hit regions cover represented source spans only. Selection clip
    // APIs keep their GTK line-edge expansion through the same geometry path.
    pub(crate) fn get_source_clip_region(
        &self,
        ranges: &[Range<i32>],
    ) -> Result<crate::gdk_window::GdkWindowRegion, TextClipError> {
        TextClipLayout::Shaped(self).region(None, 0, 0, ranges, false)
    }

    pub fn get_clip_region(
        &self,
        x_origin: i32,
        y_origin: i32,
        ranges: &[Range<i32>],
    ) -> Result<crate::gdk_window::GdkWindowRegion, TextClipError> {
        TextClipLayout::Shaped(self).region(None, x_origin, y_origin, ranges, true)
    }

    pub fn line_get_clip_region(
        &self,
        line: usize,
        x_origin: i32,
        y_origin: i32,
        ranges: &[Range<i32>],
    ) -> Result<crate::gdk_window::GdkWindowRegion, TextClipError> {
        TextClipLayout::Shaped(self).region(Some(line), x_origin, y_origin, ranges, true)
    }
}

/// One piece of a ShapedPieceLayout: its original bytes, bidi embedding level (odd is right to
/// left, matching the layout's direction) and one-line layout.
pub struct ShapedTextPiece {
    bytes: Range<usize>,
    level: u8,
    layout: ShapedTextLayout,
}

impl ShapedTextPiece {
    pub fn new(
        bytes: Range<usize>,
        level: u8,
        layout: ShapedTextLayout,
    ) -> Result<Self, TextLayoutError> {
        let rtl = layout.options().direction == TextShapeDirection::RightToLeft;
        if rtl != (level % 2 == 1) {
            return Err(TextLayoutError::InvalidMetrics);
        }
        Ok(Self {
            bytes,
            level,
            layout,
        })
    }

    pub fn bytes(&self) -> Range<usize> {
        self.bytes.clone()
    }

    pub fn level(&self) -> u8 {
        self.level
    }

    pub fn direction(&self) -> TextShapeDirection {
        self.layout.options().direction
    }

    pub fn layout(&self) -> &ShapedTextLayout {
        &self.layout
    }

    fn left(&self) -> f64 {
        self.layout
            .lines()
            .first()
            .map_or(self.layout.options().origin.x(), |line| {
                line.run().options().baseline.x() + line.pen_span()[0]
            })
    }

    fn width(&self) -> f64 {
        self.layout
            .lines()
            .iter()
            .map(|line| line.width())
            .fold(0.0, f64::max)
    }

    // The x of a cursor at an original byte inside this piece: the edge between the clusters
    // around it, which is the leading edge of the byte's character in the piece's direction.
    fn edge_x(&self, byte: usize) -> Result<f64, TextClipError> {
        Ok(self
            .layout
            .line_cursor_positions(0, byte - self.bytes.start)?
            .strong_x)
    }
}

/// One line of shaped pieces (Pango items cut at font or bidi level changes), logical order, placed
/// in UAX9 L2 visual order on one baseline; the line box spans the largest ascent and descent.
pub struct ShapedPieceLayout {
    text: String,
    pieces: Vec<ShapedTextPiece>,
    direction: TextShapeDirection,
    origin: PathPoint,
    metrics: TextLineMetrics,
    height: f64,
}

impl ShapedPieceLayout {
    /// Pieces must cover text in logical order, each a one-line layout of exactly its bytes.
    pub fn new(
        text: &str,
        pieces: Vec<ShapedTextPiece>,
        direction: TextShapeDirection,
        origin: PathPoint,
    ) -> Result<Self, TextLayoutError> {
        let mut next = 0;
        for piece in &pieces {
            if piece.bytes.start != next
                || text.get(piece.bytes.clone()) != Some(piece.layout.text())
                || piece.layout.lines().len() != 1
            {
                return Err(TextLayoutError::InvalidMetrics);
            }
            next = piece.bytes.end;
        }
        if pieces.is_empty() || next != text.len() {
            return Err(TextLayoutError::InvalidMetrics);
        }
        let all = || pieces.iter().map(|piece| piece.layout.line_metrics());
        let ascent = all().map(|metrics| metrics.ascent).fold(f64::MIN, f64::max);
        let descent = all()
            .map(|metrics| metrics.descent)
            .fold(f64::MAX, f64::min);
        let line_gap = all()
            .map(|metrics| metrics.line_gap)
            .fold(f64::MIN, f64::max);
        let height = pieces
            .iter()
            .map(|piece| ascent - piece.layout.line_metrics().ascent + piece.layout.height())
            .fold(ascent - descent, f64::max);
        Self {
            text: text.to_owned(),
            pieces,
            direction,
            origin,
            metrics: TextLineMetrics {
                ascent,
                descent,
                line_gap,
                baseline_stride: ascent - descent + line_gap,
            },
            height,
        }
        .positioned(origin)
    }

    /// A uniform layout as its single piece at the paragraph level, keeping its position.
    pub fn single(layout: ShapedTextLayout) -> Self {
        let options = layout.options();
        Self {
            text: layout.text().to_owned(),
            direction: options.direction,
            origin: options.origin,
            metrics: layout.line_metrics(),
            height: layout.height(),
            pieces: vec![ShapedTextPiece {
                bytes: 0..layout.text().len(),
                level: u8::from(options.direction == TextShapeDirection::RightToLeft),
                layout,
            }],
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// Pieces in logical order.
    pub fn pieces(&self) -> &[ShapedTextPiece] {
        &self.pieces
    }

    /// The paragraph (base) direction.
    pub fn direction(&self) -> TextShapeDirection {
        self.direction
    }

    /// Top-left corner of the line box.
    pub fn origin(&self) -> PathPoint {
        self.origin
    }

    /// Largest piece ascent and lowest piece descent.
    pub fn line_metrics(&self) -> TextLineMetrics {
        self.metrics
    }

    pub fn width(&self) -> f64 {
        self.pieces.iter().map(ShapedTextPiece::width).sum()
    }

    pub fn height(&self) -> f64 {
        self.height
    }

    /// Piece indices left to right: UAX9 L2 reverses every maximal sequence of pieces at or
    /// above each level, from the highest level down to the lowest odd level.
    pub fn visual_order(&self) -> Vec<usize> {
        let mut order: Vec<usize> = (0..self.pieces.len()).collect();
        let level = |index: usize| self.pieces[index].level;
        let highest = self.pieces.iter().map(|piece| piece.level).max();
        let lowest_odd = self
            .pieces
            .iter()
            .map(|piece| piece.level)
            .filter(|level| level % 2 == 1)
            .min();
        if let (Some(highest), Some(lowest_odd)) = (highest, lowest_odd) {
            for floor in (lowest_odd..=highest).rev() {
                let mut position = 0;
                while position < order.len() {
                    if level(order[position]) < floor {
                        position += 1;
                        continue;
                    }
                    let start = position;
                    while position < order.len() && level(order[position]) >= floor {
                        position += 1;
                    }
                    order[start..position].reverse();
                }
            }
        }
        order
    }

    /// Moves the line box to origin without reshaping: each piece starts where the previous
    /// visual piece ends, with its baseline on the line's.
    pub fn positioned(mut self, origin: PathPoint) -> Result<Self, TextLayoutError> {
        let order = self.visual_order();
        let baseline = origin.y() + self.metrics.ascent;
        let mut pieces: Vec<_> = std::mem::take(&mut self.pieces)
            .into_iter()
            .map(Some)
            .collect();
        let mut x = origin.x();
        for index in order {
            let piece = pieces[index]
                .take()
                .ok_or(TextLayoutError::InvalidMetrics)?;
            let width = piece.width();
            let top = baseline - piece.layout.line_metrics().ascent;
            let layout = piece.layout.positioned(PathPoint::new(x, top)?)?;
            pieces[index] = Some(ShapedTextPiece { layout, ..piece });
            x += width;
        }
        self.pieces = pieces.into_iter().flatten().collect();
        self.origin = origin;
        Ok(self)
    }

    /// The piece under a line x: the visual first or last piece beyond the line's ends.
    pub fn piece_at_x(&self, x: f64) -> &ShapedTextPiece {
        let order = self.visual_order();
        let mut found = order[0];
        for index in order {
            if self.pieces[index].left() <= x {
                found = index;
            }
        }
        &self.pieces[found]
    }

    /// Ordered logical glyph fills of every piece.
    pub fn vector_fills(
        &self,
        flatten: FlattenOptions,
        color: ProfiledColor,
    ) -> Result<Vec<VectorFill>, TextLayoutError> {
        let mut fills = Vec::new();
        for piece in &self.pieces {
            fills.extend(piece.layout.vector_fills(flatten, color)?);
        }
        Ok(fills)
    }

    fn piece_index_at(&self, byte: usize) -> usize {
        self.pieces
            .iter()
            .position(|piece| byte < piece.bytes.end)
            .unwrap_or(self.pieces.len() - 1)
    }

    fn line_left(&self) -> f64 {
        self.pieces
            .iter()
            .map(ShapedTextPiece::left)
            .fold(f64::INFINITY, f64::min)
    }

    /// pango_layout_get_cursor_pos: strong is the previous character's trailing edge when it runs
    /// in the paragraph direction, else the next one's leading edge; weak is the other edge.
    pub fn line_cursor_positions(
        &self,
        byte: usize,
    ) -> Result<TextLineCursorGeometry, TextClipError> {
        if byte > self.text.len() || !self.text.is_char_boundary(byte) {
            return Err(TextClipError::InvalidRange);
        }
        if self.pieces.len() == 1 {
            return self.pieces[0].layout.line_cursor_positions(0, byte);
        }
        let line_x = self.line_left();
        let line_width = self.width();
        let rtl = self.direction == TextShapeDirection::RightToLeft;
        let (start_edge, end_edge) = if rtl {
            (line_x + line_width, line_x)
        } else {
            (line_x, line_x + line_width)
        };
        let (before_rtl, trailing) = match self.text[..byte].char_indices().next_back() {
            None => (rtl, start_edge),
            Some((previous, _)) => {
                let piece = &self.pieces[self.piece_index_at(previous)];
                (
                    piece.direction() == TextShapeDirection::RightToLeft,
                    piece.edge_x(byte)?,
                )
            }
        };
        let leading = if byte == self.text.len() {
            end_edge
        } else {
            self.pieces[self.piece_index_at(byte)].edge_x(byte)?
        };
        let (strong_x, weak_x) = if before_rtl == rtl {
            (trailing, leading)
        } else {
            (leading, trailing)
        };
        Ok(TextLineCursorGeometry {
            line_x,
            line_width,
            strong_x,
            weak_x,
            top: self.origin.y(),
            height: self.metrics.ascent - self.metrics.descent,
        })
    }

    /// pango_layout_line_get_x_ranges for original bytes start..end: one x interval per piece the
    /// range touches, left to right, with touching intervals merged.
    pub fn line_x_ranges(&self, bytes: Range<usize>) -> Result<Vec<[f64; 2]>, TextClipError> {
        if bytes.start > bytes.end
            || bytes.end > self.text.len()
            || !self.text.is_char_boundary(bytes.start)
            || !self.text.is_char_boundary(bytes.end)
        {
            return Err(TextClipError::InvalidRange);
        }
        let mut ranges: Vec<[f64; 2]> = Vec::new();
        for index in self.visual_order() {
            let piece = &self.pieces[index];
            let start = bytes.start.clamp(piece.bytes.start, piece.bytes.end);
            let end = bytes.end.clamp(piece.bytes.start, piece.bytes.end);
            if start >= end {
                continue;
            }
            let (first, second) = (piece.edge_x(start)?, piece.edge_x(end)?);
            let range = [first.min(second), first.max(second)];
            match ranges.last_mut() {
                Some(last) if (range[0] - last[1]).abs() <= f64::EPSILON * line_scale(range) => {
                    last[1] = range[1];
                }
                _ => ranges.push(range),
            }
        }
        Ok(ranges)
    }
}

// Merging tolerance scale for line x ranges: their magnitude, at least one pixel.
fn line_scale(range: [f64; 2]) -> f64 {
    range[0].abs().max(range[1].abs()).max(1.0)
}
