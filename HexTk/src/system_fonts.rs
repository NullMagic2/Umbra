//! Module: hex_toolkit.system_fonts
//! Purpose: Index installed font files and serve the default font map and text services.
//! Created: 2026-11-17
//! Architecture: The fallback WidgetState uses when no FontMap or text services are bound, as
//! GTK falls back to pango_cairo_font_map_get_default. Directories are scanned once through
//! FontFaceProbe reads; faces load on first use. A fontconfig configuration supplies folders,
//! rejections and substitutions for generic families and the per-character fallback order
//! (strong families, language, weak families, as FcFontSort); emoji sort with und-zsye. Without
//! one the built-in 60-latin.conf lists apply. Explicit bindings win; nothing binds services.

use crate::font::{
    FONT_NAME_ID_FAMILY, FONT_NAME_ID_SUBFAMILY, FONT_NAME_ID_TYPOGRAPHIC_FAMILY,
    FONT_NAME_ID_TYPOGRAPHIC_SUBFAMILY, Font, FontCoverage, FontFaceProbe, FontNameLanguage,
    FontNameRecord,
};
use crate::font_chooser::{FontFace, FontMap, style_distance};
use crate::fontconfig::{FontBinding, FontConfig, FontPattern, LanguageSample, comparable_family};
use crate::text_attributes::{TextFontDescription, TextFontStretch, TextFontStyle};
use crate::text_run::{TextFallbackSource, TextFontFallback};
use crate::widget::LabelRenderServices;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

/// The family every unknown or unavailable request falls back to, as fontconfig appends
/// sans-serif to each pattern.
pub const DEFAULT_SANS_FAMILY: &str = "sans-serif";
/// Script of the default text services: Pango's default language is English.
pub const DEFAULT_TEXT_SCRIPT: [u8; 4] = *b"Latn";
const FONT_FILE_EXTENSIONS: [&str; 4] = ["ttf", "otf", "ttc", "otc"];
const MAX_FONT_DIRECTORY_DEPTH: usize = 8;
const MAX_INDEXED_FONT_FILES: usize = 16_384;
const XDG_DEFAULT_DATA_DIRS: &str = "/usr/local/share:/usr/share";
const FONTS_SUBDIRECTORY: &str = "fonts";
const LEGACY_HOME_FONTS: &str = ".fonts";
const LOCAL_DATA_HOME: &str = ".local/share";
const WINDOWS_NAME_PLATFORM: u16 = 3;
const WINDOWS_ENGLISH_US: u16 = 0x0409;
const MACINTOSH_NAME_PLATFORM: u16 = 1;
const MACINTOSH_ENGLISH: u16 = 0;
const OS2_SELECTION_ITALIC: u16 = 1;
const OS2_SELECTION_OBLIQUE: u16 = 1 << 9;
const MIN_FONT_WEIGHT: u16 = 1;
const MAX_FONT_WEIGHT: u16 = 1000;
const NORMAL_FONT_WEIGHT: u16 = 400;
const REGULAR_FACE_NAME: &str = "Regular";
/// Primary fonts whose fallback order stays cached; the oldest is dropped beyond this.
const MAX_FALLBACK_ORDERS: usize = 64;
/// GENERIC_FAMILIES positions, and the name parts that class other families as fontconfig's
/// generic rules (45-generic.conf, 49-sansserif.conf) treat monospace and serif names.
const SANS_GENERIC: usize = 0;
const SERIF_GENERIC: usize = 1;
const MONOSPACE_GENERIC: usize = 2;
const MONOSPACE_NAME_PART: &str = "mono";
const SERIF_NAME_PART: &str = "serif";
const SANS_NAME_PART: &str = "sans";

/// One generic family: the names that request it and fontconfig's preferred installed families.
struct GenericFamily {
    aliases: &'static [&'static str],
    preferred: &'static [&'static str],
}

// Sans first: it is the default every unmatched request substitutes.
const GENERIC_FAMILIES: [GenericFamily; 3] = [
    GenericFamily {
        aliases: &[DEFAULT_SANS_FAMILY, "sans", "system-ui"],
        preferred: &[
            "DejaVu Sans",
            "Bitstream Vera Sans",
            "Verdana",
            "Arial",
            "Albany AMT",
            "Luxi Sans",
            "Nimbus Sans L",
            "Nimbus Sans",
            "Helvetica",
            "Lucida Sans Unicode",
            "Noto Sans",
            "Liberation Sans",
            "FreeSans",
        ],
    },
    GenericFamily {
        aliases: &["serif"],
        preferred: &[
            "DejaVu Serif",
            "Bitstream Vera Serif",
            "Times New Roman",
            "Thorndale AMT",
            "Luxi Serif",
            "Nimbus Roman No9 L",
            "Nimbus Roman",
            "Times",
            "Noto Serif",
            "Liberation Serif",
            "FreeSerif",
        ],
    },
    GenericFamily {
        aliases: &["monospace", "mono"],
        preferred: &[
            "DejaVu Sans Mono",
            "Bitstream Vera Sans Mono",
            "Inconsolata",
            "Andale Mono",
            "Courier New",
            "Cumberland AMT",
            "Luxi Mono",
            "Nimbus Mono L",
            "Nimbus Mono",
            "Nimbus Mono PS",
            "Courier",
            "Noto Sans Mono",
            "Liberation Mono",
            "FreeMono",
        ],
    },
];

/// One installed static face: every family name it declares, its English description and face
/// name, and the face itself, loaded on first use (None when the file no longer admits).
struct InstalledFace {
    path: PathBuf,
    index: u32,
    color: bool,
    families: Vec<String>,
    description: TextFontDescription,
    name: String,
    loaded: OnceLock<Option<FontFace>>,
    coverage: OnceLock<Option<FontCoverage>>,
}

impl InstalledFace {
    // The face's cmap coverage, read once from its file without loading outlines.
    fn coverage(&self) -> Option<&FontCoverage> {
        self.coverage
            .get_or_init(|| {
                let mut file = std::fs::File::open(&self.path).ok()?;
                FontFaceProbe::read_coverage(&mut file, self.index).ok()
            })
            .as_ref()
    }

    fn covers(&self, character: char) -> bool {
        self.coverage()
            .is_some_and(|coverage| coverage.contains(character))
            && self.face().is_some()
    }

    // fontconfig lists a language in the face's langset when its charset covers the language's
    // orthography; the sample characters approximate it.
    fn supports(&self, sample: &LanguageSample) -> bool {
        (!sample.color || self.color)
            && self.coverage().is_some_and(|coverage| {
                sample
                    .characters
                    .iter()
                    .all(|character| coverage.contains(*character))
            })
    }

    fn face(&self) -> Option<&FontFace> {
        self.loaded
            .get_or_init(|| {
                let bytes = std::fs::read(&self.path).ok()?;
                let font = Font::from_bytes_at_index(bytes.into(), self.index).ok()?;
                FontFace::new(Arc::new(font), self.description.clone(), &self.name).ok()
            })
            .as_ref()
    }
}

/// One installed family: its English name and its faces in directory order.
struct InstalledFamily {
    name: String,
    faces: Vec<usize>,
}

/// Faces in FcFontSort order (each family's nearest in style); the first strong ones belong to
/// families the pattern binds strongly, so the language ranks only the rest.
struct SortedFaces {
    faces: Vec<usize>,
    strong: usize,
}

/// A primary font's fallback faces for one language and its decisions; retaining the primary
/// keeps its address a unique key while the order is cached.
struct FallbackOrder {
    primary: Arc<Font>,
    language: String,
    sorted: SortedFaces,
    decisions: HashMap<char, Option<usize>>,
}

/// The installed static faces in directory order; generic family choices are fixed at scan time.
/// Shared process-wide; later only load-once caches and the locked fallback decisions change.
pub struct SystemFontIndex {
    faces: Vec<InstalledFace>,
    by_family: HashMap<String, Vec<usize>>,
    config: Option<&'static FontConfig>,
    language: String,
    generic: Vec<Option<String>>,
    families: OnceLock<Vec<InstalledFamily>>,
    fallback: Mutex<Vec<FallbackOrder>>,
}

impl SystemFontIndex {
    /// The process-wide index, scanned on first use.
    pub fn installed() -> &'static Self {
        static INDEX: OnceLock<SystemFontIndex> = OnceLock::new();
        INDEX.get_or_init(Self::scan)
    }

    fn scan() -> Self {
        Self::scan_with(FontConfig::system())
    }

    /// An index of the fonts a configuration names (its directories and selections, the built-in
    /// directories when it lists none); None keeps the built-in directories and families.
    pub fn scan_with(config: Option<&'static FontConfig>) -> Self {
        let directories = match config.map(FontConfig::directories) {
            Some(directories) if !directories.is_empty() => directories.to_vec(),
            _ => font_directories(),
        };
        let mut files = Vec::new();
        for directory in directories {
            collect_font_files(&directory, 0, &mut files);
        }
        let mut faces = Vec::new();
        for path in files {
            let Ok(mut file) = std::fs::File::open(&path) else {
                continue;
            };
            let Ok(probes) = FontFaceProbe::read_all(&mut file) else {
                continue;
            };
            faces.extend(
                probes
                    .into_iter()
                    .filter_map(|probe| installed_face(&path, probe))
                    .filter(|face| {
                        config.is_none_or(|config| !config.rejects(&path, &face.families))
                    }),
            );
        }
        // Index every localized family name once. Preserve directory order for style ties.
        let mut by_family: HashMap<String, Vec<usize>> = HashMap::new();
        for (index, face) in faces.iter().enumerate() {
            for name in &face.families {
                let matches = by_family.entry(comparable_family(name)).or_default();
                if matches.last() != Some(&index) {
                    matches.push(index);
                }
            }
        }
        let mut index = Self {
            faces,
            by_family,
            config,
            language: crate::fontconfig::default_language(),
            generic: Vec::new(),
            families: OnceLock::new(),
            fallback: Mutex::new(Vec::new()),
        };
        for generic in &GENERIC_FAMILIES {
            let chosen = index.choose_generic(generic);
            index.generic.push(chosen);
        }
        index
    }

    fn family_faces(&self, name: &str) -> impl Iterator<Item = &FontFace> {
        self.by_family
            .get(&comparable_family(name))
            .into_iter()
            .flatten()
            .filter_map(|&index| self.faces[index].face())
    }

    // FcFontMatch for the generic under the configuration, else its first loadable preferred
    // family; sans falls back to the first loadable family and the other generics to sans.
    fn choose_generic(&self, generic: &GenericFamily) -> Option<String> {
        if let Some(config) = self.config {
            let order = self.configured_order(config, generic.aliases[0], &self.language, None);
            let sample = crate::fontconfig::language_sample(&self.language);
            let loadable = |face: &usize| self.faces[*face].face().is_some();
            let (strong, rest) = order.faces.split_at(order.strong);
            let chosen = strong
                .iter()
                .find(|face| loadable(face))
                .or_else(|| {
                    sample.and_then(|sample| {
                        rest.iter()
                            .find(|face| loadable(face) && self.faces[**face].supports(sample))
                    })
                })
                .or_else(|| rest.iter().find(|face| loadable(face)));
            if let Some(face) = chosen {
                return self.faces[*face].description.family.clone();
            }
        }
        let loadable = |family: &str| self.family_faces(family).next().is_some();
        if let Some(family) = generic.preferred.iter().find(|family| loadable(family)) {
            return Some((*family).to_owned());
        }
        if !std::ptr::eq(generic, &GENERIC_FAMILIES[SANS_GENERIC]) {
            return self.generic.first().cloned().flatten();
        }
        self.faces
            .iter()
            .find(|face| face.face().is_some())
            .and_then(|face| face.description.family.clone())
    }

    /// The installed family a generic name (sans-serif, serif, monospace and their aliases)
    /// selects; None for other names.
    pub(crate) fn generic_family(&self, requested: &str) -> Option<String> {
        GENERIC_FAMILIES
            .iter()
            .zip(&self.generic)
            .find(|(generic, _)| {
                generic
                    .aliases
                    .iter()
                    .any(|alias| alias.eq_ignore_ascii_case(requested))
            })
            .and_then(|(_, chosen)| chosen.clone())
    }

    /// The installed face's font, loaded on first use; None when its file no longer admits.
    pub(crate) fn face_font(&self, face: usize) -> Option<Arc<Font>> {
        Some(self.faces.get(face)?.face()?.font())
    }

    // Families grouped by English name, case-insensitively, in directory order.
    fn families(&self) -> &[InstalledFamily] {
        self.families.get_or_init(|| {
            let mut families: Vec<InstalledFamily> = Vec::new();
            let mut positions: HashMap<String, usize> = HashMap::new();
            for (index, face) in self.faces.iter().enumerate() {
                let Some(name) = face.description.family.as_deref() else {
                    continue;
                };
                let position = *positions
                    .entry(name.to_ascii_lowercase())
                    .or_insert_with(|| {
                        families.push(InstalledFamily {
                            name: name.to_owned(),
                            faces: Vec::new(),
                        });
                        families.len() - 1
                    });
                families[position].faces.push(index);
            }
            families
        })
    }

    /// The font drawing a character the primary lacks: the first covering face of the primary's
    /// fontset sorted for the character's derived language, cached per primary and language.
    pub fn covering_font(&self, primary: &Arc<Font>, character: char) -> Option<Arc<Font>> {
        let language = match self.config {
            Some(_) => {
                let script =
                    crate::text_layout::text_script_runs(character.encode_utf8(&mut [0; 4]))
                        .first()
                        .map_or(*b"Zyyy", |run| run.script);
                crate::fontconfig::derived_language(&self.language, script)
            }
            None => String::new(),
        };
        let face = self.decide(primary, &language, character)?;
        self.face_font(face)
    }

    /// The first covering face sorted for und-zsye, as Pango's fontset picks it for an emoji; None
    /// without a configuration or when that is the primary itself.
    pub fn emoji_font(&self, primary: &Arc<Font>, character: char) -> Option<Arc<Font>> {
        self.config?;
        let face = self.decide(primary, crate::fontconfig::EMOJI_LANGUAGE, character)?;
        let font = self.face_font(face)?;
        (!Arc::ptr_eq(&font, primary)).then_some(font)
    }

    fn decide(&self, primary: &Arc<Font>, language: &str, character: char) -> Option<usize> {
        let mut orders = self.fallback.lock().unwrap_or_else(PoisonError::into_inner);
        let position = match orders
            .iter()
            .position(|order| Arc::ptr_eq(&order.primary, primary) && order.language == language)
        {
            Some(position) => position,
            None => {
                if orders.len() >= MAX_FALLBACK_ORDERS {
                    orders.remove(0);
                }
                let description = self.primary_description(primary);
                let sorted = match self.config {
                    Some(config) => {
                        let family = description.family.as_deref().unwrap_or(DEFAULT_SANS_FAMILY);
                        self.configured_order(config, family, language, Some(&description))
                    }
                    None => {
                        let faces = self.fallback_order(&description);
                        SortedFaces {
                            strong: faces.len(),
                            faces,
                        }
                    }
                };
                orders.push(FallbackOrder {
                    primary: primary.clone(),
                    language: language.to_owned(),
                    sorted,
                    decisions: HashMap::new(),
                });
                orders.len() - 1
            }
        };
        let order = &mut orders[position];
        let sample = crate::fontconfig::language_sample(language);
        let (strong, rest) = order.sorted.faces.split_at(order.sorted.strong);
        *order.decisions.entry(character).or_insert_with(|| {
            let covers = |face: &&usize| self.faces[**face].covers(character);
            strong
                .iter()
                .find(covers)
                .or_else(|| {
                    sample.and_then(|sample| {
                        rest.iter()
                            .find(|face| covers(face) && self.faces[**face].supports(sample))
                    })
                })
                .or_else(|| rest.iter().find(covers))
                .copied()
        })
    }

    // FcFontSort families: strong pattern families first, then by weak position and folder order
    // (the language ranks the rest at lookup); each gives its face nearest in style.
    fn configured_order(
        &self,
        config: &FontConfig,
        family: &str,
        language: &str,
        description: Option<&TextFontDescription>,
    ) -> SortedFaces {
        let pattern = config.substitute(FontPattern::new(&[family], language));
        // First strong and weak positions of each pattern family, by comparable name.
        let mut positions: HashMap<String, [usize; 2]> = HashMap::new();
        for (position, value) in pattern.families.iter().enumerate() {
            let slot = usize::from(value.binding == FontBinding::Weak);
            let entry = positions
                .entry(comparable_family(&value.name))
                .or_insert([usize::MAX; 2]);
            entry[slot] = entry[slot].min(position);
        }
        let families = self.families();
        let mut ranked: Vec<(usize, usize, usize)> = families
            .iter()
            .enumerate()
            .map(|(index, installed)| {
                let mut best = [usize::MAX; 2];
                for face in &installed.faces {
                    for name in &self.faces[*face].families {
                        if let Some(found) = positions.get(&comparable_family(name)) {
                            best = [best[0].min(found[0]), best[1].min(found[1])];
                        }
                    }
                }
                (best[0], best[1], index)
            })
            .collect();
        ranked.sort_unstable();
        let default = TextFontDescription::default();
        let description = description.unwrap_or(&default);
        let mut faces = Vec::with_capacity(ranked.len());
        let mut strong = 0;
        for (strong_position, _, index) in ranked {
            let nearest = families[index].faces.iter().copied().min_by_key(|face| {
                (
                    style_distance(&self.faces[*face].description, description),
                    *face,
                )
            });
            if let Some(face) = nearest {
                faces.push(face);
                strong += usize::from(strong_position != usize::MAX);
            }
        }
        SortedFaces { faces, strong }
    }

    // An installed primary keeps its scanned description; another font is described by its own
    // English family name with the default style.
    fn primary_description(&self, primary: &Arc<Font>) -> TextFontDescription {
        let installed = self.faces.iter().find(|face| {
            face.loaded
                .get()
                .and_then(Option::as_ref)
                .is_some_and(|loaded| Arc::ptr_eq(&loaded.font(), primary))
        });
        if let Some(face) = installed {
            return face.description.clone();
        }
        let records = primary.name_records().unwrap_or_default();
        TextFontDescription {
            family: english_name(&records, FONT_NAME_ID_TYPOGRAPHIC_FAMILY)
                .or_else(|| english_name(&records, FONT_NAME_ID_FAMILY)),
            ..TextFontDescription::default()
        }
    }

    // As fontconfig sorts: the generic's 60-latin.conf preferences, other families of that class,
    // then the rest in directory order; each non-primary family gives its face nearest in style.
    fn fallback_order(&self, description: &TextFontDescription) -> Vec<usize> {
        let families = self.families();
        let primary = description.family.as_deref().unwrap_or(DEFAULT_SANS_FAMILY);
        let class = generic_class(primary);
        let preferred = GENERIC_FAMILIES[class].preferred.iter().filter_map(|name| {
            families
                .iter()
                .position(|family| family.name.eq_ignore_ascii_case(name))
        });
        let same_class =
            (0..families.len()).filter(|index| generic_class(&families[*index].name) == class);
        let mut seen = vec![false; families.len()];
        let mut order = Vec::with_capacity(families.len());
        for index in preferred.chain(same_class).chain(0..families.len()) {
            let family = &families[index];
            if std::mem::replace(&mut seen[index], true)
                || family.name.eq_ignore_ascii_case(primary)
            {
                continue;
            }
            let nearest = family.faces.iter().copied().min_by_key(|face| {
                (
                    style_distance(&self.faces[*face].description, description),
                    *face,
                )
            });
            order.extend(nearest);
        }
        order
    }

    /// The installed family a requested name selects: a generic alias maps to its chosen family.
    fn family_for<'a>(&'a self, requested: &'a str) -> Option<&'a str> {
        for (generic, chosen) in GENERIC_FAMILIES.iter().zip(&self.generic) {
            if generic
                .aliases
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(requested))
            {
                return chosen.as_deref();
            }
        }
        Some(requested)
    }

    /// The installed face of the first requested family that exists, nearest in style as
    /// FontMap ranks faces; None when no requested family is installed.
    pub fn resolve(&self, description: &TextFontDescription) -> Option<FontFace> {
        FontMap::validate_map_description(description).ok()?;
        let families = description.family.as_deref()?;
        for requested in families.split(',') {
            let requested = requested.trim_matches(|character: char| {
                character.is_ascii_whitespace() || character == '\u{b}'
            });
            let Some(family) = self.family_for(requested) else {
                continue;
            };
            if let Some(face) = self
                .family_faces(family)
                .min_by_key(|face| face.style_distance(description))
            {
                return Some(face.clone());
            }
        }
        None
    }

    // The chosen sans family under its own name and every sans alias (no lookup for the CSS
    // initial family), then every other installed face by family name, loaded on first use.
    fn default_faces(&'static self) -> Vec<FontFace> {
        let Some(Some(family)) = self.generic.first() else {
            return Vec::new();
        };
        let loaded: Vec<_> = self.family_faces(family).cloned().collect();
        let mut faces = loaded.clone();
        for alias in GENERIC_FAMILIES[SANS_GENERIC].aliases {
            for face in &loaded {
                let description = TextFontDescription {
                    family: Some((*alias).to_owned()),
                    ..face.description()
                };
                if let Ok(alias) = FontFace::new(face.font(), description, face.name()) {
                    faces.push(alias);
                }
            }
        }
        let Some(substitute) = loaded.first().map(FontFace::font) else {
            return faces;
        };
        let mut others: Vec<&InstalledFamily> = self
            .families()
            .iter()
            .filter(|other| !other.name.eq_ignore_ascii_case(family))
            .collect();
        others.sort_by_cached_key(|other| other.name.to_lowercase());
        for other in others {
            for &index in &other.faces {
                let installed = &self.faces[index];
                let description = installed.description.clone();
                let face = FontFace::installed(
                    self,
                    index,
                    substitute.clone(),
                    description,
                    &installed.name,
                );
                faces.extend(face.ok());
            }
        }
        faces
    }
}

/// The process-wide default font map: installed fonts, built on first use and shared. An
/// installation without usable fonts yields an empty map, whose lookups refuse with NoFont.
pub fn default_font_map() -> FontMap {
    static MAP: OnceLock<FontMap> = OnceLock::new();
    MAP.get_or_init(|| {
        let index = SystemFontIndex::installed();
        FontMap::with_installed(index.default_faces(), index)
    })
    .clone()
}

thread_local! {
    // Rc services cannot cross threads; Pango's default font map is per thread as well.
    static DEFAULT_TEXT_SERVICES: Rc<LabelRenderServices> = Rc::new(LabelRenderServices {
        missing_glyphs: crate::text_run::MissingGlyphPolicy::Notdef,
        ..LabelRenderServices::new(crate::text_run::TextShapingConfig {
            fallback: Some(installed_fallback()),
            ..crate::text_run::TextShapingConfig::new(DEFAULT_TEXT_SCRIPT)
        })
    });
}

/// This thread's default text services: Latin shaping, font-derived width metrics, installed-font
/// fallback per character, and notdef for uncovered ones, as Pango never refuses text.
pub fn default_text_services() -> Rc<LabelRenderServices> {
    DEFAULT_TEXT_SERVICES.with(Rc::clone)
}

// fontconfig's default configuration: XDG data directories, then the legacy home directory.
fn font_directories() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut directories = Vec::new();
    match std::env::var_os("XDG_DATA_HOME").filter(|value| !value.is_empty()) {
        Some(data) => directories.push(PathBuf::from(data).join(FONTS_SUBDIRECTORY)),
        None => directories.extend(
            home.iter()
                .map(|home| home.join(LOCAL_DATA_HOME).join(FONTS_SUBDIRECTORY)),
        ),
    }
    let system = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| XDG_DEFAULT_DATA_DIRS.to_owned());
    directories.extend(
        system
            .split(':')
            .filter(|entry| !entry.is_empty())
            .map(|entry| Path::new(entry).join(FONTS_SUBDIRECTORY)),
    );
    directories.extend(home.map(|home| home.join(LEGACY_HOME_FONTS)));
    let mut unique = Vec::with_capacity(directories.len());
    for directory in directories {
        if !unique.contains(&directory) {
            unique.push(directory);
        }
    }
    unique
}

// Sorted, bounded recursive walk; unreadable entries are skipped as fontconfig skips them.
fn collect_font_files(directory: &Path, depth: usize, files: &mut Vec<PathBuf>) {
    if depth > MAX_FONT_DIRECTORY_DEPTH || files.len() >= MAX_INDEXED_FONT_FILES {
        return;
    }
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|entry| Some(entry.ok()?.path()))
        .collect();
    paths.sort();
    for path in paths {
        if files.len() >= MAX_INDEXED_FONT_FILES {
            return;
        }
        if path.is_dir() {
            collect_font_files(&path, depth + 1, files);
        } else if path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                FONT_FILE_EXTENSIONS
                    .iter()
                    .any(|known| known.eq_ignore_ascii_case(extension))
            })
        {
            files.push(path);
        }
    }
}

// A probed static face with a family name; OS2 weight, width and selection give its style.
fn installed_face(path: &Path, probe: FontFaceProbe) -> Option<InstalledFace> {
    if probe.variable {
        return None;
    }
    let family = english_name(&probe.names, FONT_NAME_ID_TYPOGRAPHIC_FAMILY)
        .or_else(|| english_name(&probe.names, FONT_NAME_ID_FAMILY))?;
    let name = english_name(&probe.names, FONT_NAME_ID_TYPOGRAPHIC_SUBFAMILY)
        .or_else(|| english_name(&probe.names, FONT_NAME_ID_SUBFAMILY))
        .unwrap_or_else(|| REGULAR_FACE_NAME.to_owned());
    let mut families = vec![family.clone()];
    for record in &probe.names {
        let Some(text) = record.text.as_deref().filter(|text| !text.is_empty()) else {
            continue;
        };
        let family_id = matches!(
            record.name_id,
            FONT_NAME_ID_FAMILY | FONT_NAME_ID_TYPOGRAPHIC_FAMILY
        );
        if family_id
            && !families
                .iter()
                .any(|known| known.eq_ignore_ascii_case(text))
        {
            families.push(text.to_owned());
        }
    }
    let selection = probe.selection.unwrap_or(0);
    let style = if selection & OS2_SELECTION_ITALIC != 0 {
        TextFontStyle::Italic
    } else if selection & OS2_SELECTION_OBLIQUE != 0 {
        TextFontStyle::Oblique
    } else {
        TextFontStyle::Normal
    };
    let weight = probe
        .weight_class
        .filter(|weight| (MIN_FONT_WEIGHT..=MAX_FONT_WEIGHT).contains(weight))
        .unwrap_or(NORMAL_FONT_WEIGHT);
    Some(InstalledFace {
        path: path.to_owned(),
        index: probe.index,
        color: probe.color,
        families,
        description: TextFontDescription {
            family: Some(family),
            style,
            weight: i32::from(weight),
            stretch: width_stretch(probe.width_class),
            ..TextFontDescription::default()
        },
        name,
        loaded: OnceLock::new(),
        coverage: OnceLock::new(),
    })
}

// The generic class of a family: its generic's preference lists, else its name parts.
fn generic_class(family: &str) -> usize {
    let listed = GENERIC_FAMILIES.iter().position(|generic| {
        generic
            .aliases
            .iter()
            .chain(generic.preferred)
            .any(|name| name.eq_ignore_ascii_case(family))
    });
    if let Some(class) = listed {
        return class;
    }
    let lower = family.to_ascii_lowercase();
    if lower.contains(MONOSPACE_NAME_PART) {
        MONOSPACE_GENERIC
    } else if lower.contains(SERIF_NAME_PART) && !lower.contains(SANS_NAME_PART) {
        SERIF_GENERIC
    } else {
        SANS_GENERIC
    }
}

/// The installed fonts as a shaping fallback source, shared process-wide.
pub fn installed_fallback() -> TextFontFallback {
    static FALLBACK: OnceLock<TextFontFallback> = OnceLock::new();
    FALLBACK
        .get_or_init(|| TextFontFallback(Arc::new(InstalledFallback)))
        .clone()
}

struct InstalledFallback;

impl TextFallbackSource for InstalledFallback {
    fn covering_font(&self, primary: &Arc<Font>, character: char) -> Option<Arc<Font>> {
        SystemFontIndex::installed().covering_font(primary, character)
    }

    fn emoji_font(&self, primary: &Arc<Font>, character: char) -> Option<Arc<Font>> {
        SystemFontIndex::installed().emoji_font(primary, character)
    }
}

// OS2 usWidthClass 1 to 9, ultra-condensed to ultra-expanded; other values are normal.
fn width_stretch(width_class: Option<u16>) -> TextFontStretch {
    use TextFontStretch::*;
    const STRETCHES: [TextFontStretch; 9] = [
        UltraCondensed,
        ExtraCondensed,
        Condensed,
        SemiCondensed,
        Normal,
        SemiExpanded,
        Expanded,
        ExtraExpanded,
        UltraExpanded,
    ];
    width_class
        .and_then(|class| STRETCHES.get(usize::from(class).checked_sub(1)?))
        .copied()
        .unwrap_or(Normal)
}

// US English Windows or Macintosh names first, then any decoded name with that ID.
fn english_name(records: &[FontNameRecord], name_id: u16) -> Option<String> {
    let english = |record: &&FontNameRecord| {
        matches!(
            (record.platform, &record.language),
            (
                WINDOWS_NAME_PLATFORM,
                FontNameLanguage::Platform(WINDOWS_ENGLISH_US)
            ) | (
                MACINTOSH_NAME_PLATFORM,
                FontNameLanguage::Platform(MACINTOSH_ENGLISH)
            )
        )
    };
    let named = records.iter().filter(|record| {
        record.name_id == name_id && record.text.as_deref().is_some_and(|text| !text.is_empty())
    });
    named
        .clone()
        .find(english)
        .or_else(|| named.clone().next())
        .and_then(|record| record.text.clone())
}
