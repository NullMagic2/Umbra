//! Module: hex_toolkit.font_chooser
//! Purpose: Font catalog, face matching, and FontMapTextProvider.

use crate::font::Font;
use crate::text_attributes::{TextAttributeError, TextFontDescription, TextFontDescriptionValue};
use crate::widget::WidgetError;
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;

const MAX_FONT_DESCRIPTION_WEIGHT: i32 = 1000;
const FONT_STYLE_MISMATCH_SCORE: u32 = MAX_FONT_DESCRIPTION_WEIGHT as u32 + 1;

#[derive(Debug)]
pub enum FontChooserError {
    Widget(WidgetError),
    Font(crate::font::FontError),
    Description(TextAttributeError),
    InvalidText,
    InvalidDescription,
    InvalidLanguage,
    NoFont,
    Unsupported,
    ReadOnly,
    Body(FontChooserBodyError),
}

impl fmt::Display for FontChooserError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "font chooser: {self:?}")
    }
}

impl std::error::Error for FontChooserError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error),
            Self::Font(error) => Some(error),
            Self::Description(error) => Some(error),
            Self::Body(error) => Some(error.error()),
            _ => None,
        }
    }
}

/// Failure of an owned body widget, dialog or shaping service.
#[derive(Clone)]
pub struct FontChooserBodyError(Rc<dyn std::error::Error>);

impl FontChooserBodyError {
    pub fn error(&self) -> &(dyn std::error::Error + 'static) {
        self.0.as_ref()
    }
}

impl fmt::Debug for FontChooserBodyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.error(), formatter)
    }
}

impl fmt::Display for FontChooserBodyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self.error(), formatter)
    }
}

impl std::error::Error for FontChooserBodyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.error())
    }
}

impl From<WidgetError> for FontChooserError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<TextAttributeError> for FontChooserError {
    fn from(error: TextAttributeError) -> Self {
        Self::Description(error)
    }
}

fn valid_text(text: &str) -> Result<(), FontChooserError> {
    if text.contains('\0') {
        Err(FontChooserError::InvalidText)
    } else {
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FontFamily {
    name: String,
}

impl FontFamily {
    pub fn name(&self) -> &str {
        &self.name
    }
}

#[derive(Clone)]
pub struct FontFace {
    family: FontFamily,
    name: String,
    description: TextFontDescription,
    font: FaceFont,
}

/// A face's font: loaded, or an installed face loaded on first use that draws with the
/// substitute (the default sans font) once its file no longer admits.
#[derive(Clone)]
enum FaceFont {
    Loaded(Arc<Font>),
    Installed {
        index: &'static crate::system_fonts::SystemFontIndex,
        face: usize,
        substitute: Arc<Font>,
    },
}

/// Style distance of a candidate face from a wanted description, as the map ranks faces: a style
/// or stretch mismatch outweighs any weight difference.
pub(crate) fn style_distance(candidate: &TextFontDescription, wanted: &TextFontDescription) -> u32 {
    u32::from(candidate.style != wanted.style) * FONT_STYLE_MISMATCH_SCORE
        + candidate.weight.abs_diff(wanted.weight)
        + u32::from(candidate.stretch != wanted.stretch) * FONT_STYLE_MISMATCH_SCORE
}

impl FontFace {
    pub fn new(
        font: Arc<Font>,
        description: TextFontDescription,
        name: &str,
    ) -> Result<Self, FontChooserError> {
        Self::with_font(FaceFont::Loaded(font), description, name)
    }

    pub(crate) fn installed(
        index: &'static crate::system_fonts::SystemFontIndex,
        face: usize,
        substitute: Arc<Font>,
        description: TextFontDescription,
        name: &str,
    ) -> Result<Self, FontChooserError> {
        let font = FaceFont::Installed {
            index,
            face,
            substitute,
        };
        Self::with_font(font, description, name)
    }

    fn with_font(
        font: FaceFont,
        description: TextFontDescription,
        name: &str,
    ) -> Result<Self, FontChooserError> {
        valid_text(name)?;
        let description = TextFontDescriptionValue::from_description(description)?.description;
        if !(0..=MAX_FONT_DESCRIPTION_WEIGHT).contains(&description.weight) {
            return Err(FontChooserError::InvalidDescription);
        }
        let family = description
            .family
            .as_ref()
            .filter(|family| !family.is_empty())
            .ok_or(FontChooserError::InvalidDescription)?;
        valid_text(family)?;
        Ok(Self {
            family: FontFamily {
                name: family.clone(),
            },
            name: name.to_owned(),
            description,
            font,
        })
    }

    /// Build a selectable face from one OpenType naming locale: family/subfamily come from that
    /// font and locale; style, weight, stretch, size are caller-supplied.
    pub fn from_named_font(
        font: Arc<Font>,
        mut description: TextFontDescription,
        platform: u16,
        encoding: u16,
        language: &crate::font::FontNameLanguage,
    ) -> Result<Self, FontChooserError> {
        use crate::font::{
            FONT_NAME_ID_FAMILY, FONT_NAME_ID_SUBFAMILY, FONT_NAME_ID_TYPOGRAPHIC_FAMILY,
            FONT_NAME_ID_TYPOGRAPHIC_SUBFAMILY, FontNameLanguage,
        };
        if matches!(language, FontNameLanguage::UnknownTag(_)) {
            return Err(FontChooserError::NoFont);
        }
        let records = font.name_records().map_err(FontChooserError::Font)?;
        let find = |id| {
            records
                .iter()
                .find(|record| {
                    record.platform == platform
                        && record.encoding == encoding
                        && &record.language == language
                        && record.name_id == id
                        && record.text.as_ref().is_some_and(|text| !text.is_empty())
                })
                .and_then(|record| record.text.as_deref())
        };
        let family = find(FONT_NAME_ID_TYPOGRAPHIC_FAMILY)
            .or_else(|| find(FONT_NAME_ID_FAMILY))
            .ok_or(FontChooserError::NoFont)?;
        let subfamily = find(FONT_NAME_ID_TYPOGRAPHIC_SUBFAMILY)
            .or_else(|| find(FONT_NAME_ID_SUBFAMILY))
            .ok_or(FontChooserError::NoFont)?;
        description.family = Some(family.to_owned());
        Self::new(font, description, subfamily)
    }

    pub fn family(&self) -> &FontFamily {
        &self.family
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn font(&self) -> Arc<Font> {
        match &self.font {
            FaceFont::Loaded(font) => font.clone(),
            FaceFont::Installed {
                index,
                face,
                substitute,
            } => index.face_font(*face).unwrap_or_else(|| substitute.clone()),
        }
    }

    pub(crate) fn style_distance(&self, wanted: &TextFontDescription) -> u32 {
        style_distance(&self.description, wanted)
    }

    pub fn description(&self) -> TextFontDescription {
        self.description.clone()
    }
}

/// An immutable face catalog. A map built over the installed fonts also finds families it does
/// not list among them and substitutes sans-serif for unknown ones, as fontconfig does.
#[derive(Clone)]
pub struct FontMap(Arc<FontMapCatalog>);

impl FontMap {
    // Stable while any handle to this catalog is alive.
    pub(crate) fn identity(&self) -> usize {
        Arc::as_ptr(&self.0) as usize
    }
}

struct FontMapCatalog {
    faces: Vec<FontFace>,
    installed: Option<&'static crate::system_fonts::SystemFontIndex>,
    families: std::collections::HashMap<String, Vec<usize>>,
}

impl FontMapCatalog {
    // Faces by ASCII-lowercased family name, each list in catalog order.
    fn new(
        faces: Vec<FontFace>,
        installed: Option<&'static crate::system_fonts::SystemFontIndex>,
    ) -> Self {
        let mut families: std::collections::HashMap<String, Vec<usize>> = Default::default();
        for (index, face) in faces.iter().enumerate() {
            families
                .entry(face.family.name.to_ascii_lowercase())
                .or_default()
                .push(index);
        }
        Self {
            faces,
            installed,
            families,
        }
    }

    fn family(&self, name: &str) -> &[usize] {
        let name = name.trim_matches(|character: char| {
            character.is_ascii_whitespace() || character == '\u{b}'
        });
        self.families
            .get(&name.to_ascii_lowercase())
            .map_or(&[], Vec::as_slice)
    }
}

impl fmt::Debug for FontMap {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FontMap")
            .field("faces", &self.0.faces.len())
            .field("installed", &self.0.installed.is_some())
            .finish()
    }
}

impl FontMap {
    pub fn new(faces: Vec<FontFace>) -> Self {
        Self(Arc::new(FontMapCatalog::new(faces, None)))
    }

    /// Put embedded faces first without losing generic families or installed glyph fallback.
    pub fn with_preferred_faces(&self, mut faces: Vec<FontFace>) -> Self {
        faces.extend_from_slice(self.faces());
        Self(Arc::new(FontMapCatalog::new(faces, self.0.installed)))
    }

    pub(crate) fn with_installed(
        faces: Vec<FontFace>,
        installed: &'static crate::system_fonts::SystemFontIndex,
    ) -> Self {
        Self(Arc::new(FontMapCatalog::new(faces, Some(installed))))
    }

    /// The families of the listed faces in catalog order, once each (pango_font_map_list_families);
    /// the installed default map lists every installed family and the generic sans aliases.
    pub fn list_families(&self) -> Vec<FontFamily> {
        let mut seen = std::collections::HashSet::new();
        self.faces()
            .iter()
            .filter(|face| seen.insert(face.family.name.to_ascii_lowercase()))
            .map(|face| face.family.clone())
            .collect()
    }

    /// Per-character fallback for text shaped with this map's fonts: installed maps fall back
    /// to every installed font, as fontconfig sorts them; explicit maps keep their own faces.
    pub fn glyph_fallback(&self) -> Option<crate::text_run::TextFontFallback> {
        self.0
            .installed
            .map(|_| crate::system_fonts::installed_fallback())
    }

    pub fn faces(&self) -> &[FontFace] {
        &self.0.faces
    }

    pub fn same_map(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// First available requested family, nearest style; size is the consumer's policy. An
    /// installed-font map then searches disk and substitutes sans-serif; explicit maps refuse.
    pub fn resolve(&self, description: &TextFontDescription) -> Result<FontFace, FontChooserError> {
        Self::validate_map_description(description)?;
        if let Some(face) = self.resolve_listed(description) {
            return Ok(face);
        }
        let installed = self.0.installed.ok_or(FontChooserError::NoFont)?;
        if let Some(face) = installed.resolve(description) {
            return Ok(face);
        }
        self.resolve_listed(&TextFontDescription {
            family: Some(crate::system_fonts::DEFAULT_SANS_FAMILY.to_owned()),
            ..description.clone()
        })
        .ok_or(FontChooserError::NoFont)
    }

    // The first requested family with listed faces wins; its nearest face, first on ties.
    fn resolve_listed(&self, description: &TextFontDescription) -> Option<FontFace> {
        let nearest = |indices: &mut dyn Iterator<Item = usize>| {
            indices
                .min_by_key(|index| (self.face_rank(description, *index).1, *index))
                .map(|index| self.faces()[index].clone())
        };
        match description.family.as_deref() {
            None => nearest(&mut (0..self.faces().len())),
            Some(families) => families
                .split(',')
                .find_map(|family| nearest(&mut self.0.family(family).iter().copied())),
        }
    }

    pub(crate) fn validate_map_description(
        description: &TextFontDescription,
    ) -> Result<(), FontChooserError> {
        if description
            .family
            .as_ref()
            .is_some_and(|name| valid_text(name).is_err())
            || !(0..=MAX_FONT_DESCRIPTION_WEIGHT).contains(&description.weight)
        {
            return Err(FontChooserError::InvalidDescription);
        }
        Ok(())
    }

    /// Requested-family position (None when unrequested) and style distance of one face.
    fn face_rank(&self, description: &TextFontDescription, index: usize) -> (Option<usize>, u32) {
        let face = &self.faces()[index];
        let preference = match description.family.as_deref() {
            None => Some(0),
            Some(families) => families.split(',').position(|family| {
                face.family
                    .name
                    .eq_ignore_ascii_case(family.trim_matches(|character: char| {
                        character.is_ascii_whitespace() || character == '\u{b}'
                    }))
            }),
        };
        (preference, face.style_distance(description))
    }

    // Requested families keep order, unmatched ones follow by style distance and catalog order.
    // Indices borrow this immutable map; faces are not cloned.
    pub(crate) fn ranked_face_indices(
        &self,
        description: &TextFontDescription,
    ) -> Result<Vec<usize>, FontChooserError> {
        Self::validate_map_description(description)?;
        if self.faces().is_empty() {
            return Err(FontChooserError::NoFont);
        }
        if let Some(installed) = self.0.installed {
            return self.ranked_installed(installed, description);
        }
        let mut indices: Vec<usize> = (0..self.faces().len()).collect();
        indices.sort_unstable_by_key(|index| {
            let (preference, distance) = self.face_rank(description, *index);
            (preference.unwrap_or(usize::MAX), distance, *index)
        });
        Ok(indices)
    }
}

impl FontMap {
    // Installed maps rank only the requested families (generic names through their chosen
    // family), then the default sans faces; installed fallback covers other characters.
    fn ranked_installed(
        &self,
        installed: &crate::system_fonts::SystemFontIndex,
        description: &TextFontDescription,
    ) -> Result<Vec<usize>, FontChooserError> {
        let requested = description.family.as_deref().unwrap_or_default();
        let mut ranked: Vec<usize> = Vec::new();
        let names = requested
            .split(',')
            .chain(std::iter::once(crate::system_fonts::DEFAULT_SANS_FAMILY));
        for name in names {
            let mut indices = self.0.family(name).to_vec();
            if indices.is_empty() {
                let trimmed = name.trim_matches(|character: char| {
                    character.is_ascii_whitespace() || character == '\u{b}'
                });
                if let Some(family) = installed.generic_family(trimmed) {
                    indices = self.0.family(&family).to_vec();
                }
            }
            indices.retain(|index| !ranked.contains(index));
            indices.sort_by_key(|index| (self.face_rank(description, *index).1, *index));
            ranked.extend(indices);
        }
        if ranked.is_empty() {
            return Err(FontChooserError::NoFont);
        }
        Ok(ranked)
    }
}


/// Attribute fonts in a FontMap as a Pango context resolves them: None or a family-less or
/// unknown family takes the base (CSS) font's families. Shared by TextView and cell text.
pub(crate) struct FontMapTextProvider {
    pub(crate) map: FontMap,
    pub(crate) base: TextFontDescription,
}

impl crate::text_attributes::TextAttributeFontProvider for FontMapTextProvider {
    fn font(
        &self,
        description: Option<&TextFontDescription>,
        _language: Option<&str>,
        _fallback: bool,
    ) -> Result<Arc<Font>, TextAttributeError> {
        let mut wanted = description.cloned().unwrap_or_else(|| self.base.clone());
        if wanted.family.is_none() {
            wanted.family = self.base.family.clone();
        }
        let resolved = self.map.resolve(&wanted).or_else(|_| {
            wanted.family = self.base.family.clone();
            self.map.resolve(&wanted)
        });
        resolved
            .map(|face| face.font())
            .map_err(|error| TextAttributeError::Provider(error.to_string()))
    }

    fn glyph_fallback(&self) -> Option<crate::text_run::TextFontFallback> {
        self.map.glyph_fallback()
    }
}
