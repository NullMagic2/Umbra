//! Module: hex_toolkit.fontconfig
//! Purpose: Read fontconfig configuration files into family substitution rules and font folders.
//! Created: 2026-11-18
//! Architecture: system_fonts asks this module for font directories, rejected files, the ordered
//! family list FcConfigSubstitute gives a pattern of families and languages, and the language
//! samples that approximate FcFontSort's lang scoring. A bounded XML reader keeps include, dir,
//! alias (prefer, accept, default), match/test/edit on family and lang, and selectfont; other
//! elements and rules testing other properties are skipped, unreadable files are ignored.
//! Behaviour follows fontconfig 2.13 to 2.17 fcxml.c, fccfg.c, fcmatch.c and fclang.c, and
//! Pango's pango_script_get_sample_language, from memory; no fontconfig code is used.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const MAX_CONFIG_BYTES: u64 = 4 * 1024 * 1024;
const MAX_CONFIG_FILES: usize = 512;
const MAX_INCLUDE_DEPTH: usize = 16;
const MAX_XML_DEPTH: usize = 64;
const MAX_XML_NODES: usize = 200_000;
const MAX_RULES: usize = 16_384;
const MAX_PATTERN_VALUES: usize = 1024;
const DEFAULT_CONFIG_FILE: &str = "/etc/fonts/fonts.conf";
const CONFIG_FILE_NAME: &str = "fonts.conf";
const CONFIG_SUFFIX: &str = ".conf";
const LOCAL_DATA_HOME: &str = ".local/share";
const LOCAL_CONFIG_HOME: &str = ".config";
/// fontconfig's language when the locale names none (C or POSIX).
pub const DEFAULT_LANGUAGE: &str = "en";
/// The language Pango gives emoji-presentation runs (Unicode's emoji script code Zsye).
pub const EMOJI_LANGUAGE: &str = "und-zsye";

/// How strongly a pattern family binds: FcCompare ranks strong families before languages and
/// weak ones after them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FontBinding {
    Weak,
    Strong,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FontPatternFamily {
    pub name: String,
    pub binding: FontBinding,
}

/// The parts of an FcPattern this crate substitutes: ordered families and languages.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FontPattern {
    pub families: Vec<FontPatternFamily>,
    pub languages: Vec<String>,
}

impl FontPattern {
    /// A pattern of requested families (strong, as FcNameParse adds them) and one language.
    pub fn new(families: &[&str], language: &str) -> Self {
        Self {
            families: families
                .iter()
                .map(|name| FontPatternFamily {
                    name: (*name).to_owned(),
                    binding: FontBinding::Strong,
                })
                .collect(),
            languages: vec![language.to_owned()],
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Property {
    Family,
    Language,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Qualifier {
    Any,
    All,
    First,
    NotFirst,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Comparison {
    Equal,
    NotEqual,
    Contains,
    NotContains,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum EditMode {
    Assign,
    AssignReplace,
    Prepend,
    PrependFirst,
    Append,
    AppendLast,
    Delete,
    DeleteAll,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum EditBinding {
    Weak,
    Strong,
    Same,
}

#[derive(Clone, Debug)]
struct RuleTest {
    property: Property,
    qualifier: Qualifier,
    comparison: Comparison,
    values: Vec<String>,
}

#[derive(Clone, Debug)]
struct RuleEdit {
    property: Property,
    mode: EditMode,
    binding: EditBinding,
    values: Vec<String>,
}

/// One pattern-target match (an alias is the match fcxml.c builds from it).
#[derive(Clone, Debug)]
struct Rule {
    tests: Vec<RuleTest>,
    edits: Vec<RuleEdit>,
}

/// A selectfont element: a file glob or a family pattern, accepted or rejected.
#[derive(Clone, Debug)]
enum Selection {
    Glob(String),
    Family(String),
}

/// A loaded configuration: the files read (and their canonical paths, so each loads once), font
/// directories, substitution rules in document order and font selections. Built once.
#[derive(Clone, Debug, Default)]
pub struct FontConfig {
    files: Vec<PathBuf>,
    canonical: Vec<PathBuf>,
    directories: Vec<PathBuf>,
    rules: Vec<Rule>,
    accepted: Vec<Selection>,
    rejected: Vec<Selection>,
}

impl FontConfig {
    /// The process configuration, read once from FONTCONFIG_FILE, FONTCONFIG_PATH or
    /// /etc/fonts/fonts.conf; None when unreadable, so callers keep their built-in lists.
    pub fn system() -> Option<&'static Self> {
        static SYSTEM: OnceLock<Option<FontConfig>> = OnceLock::new();
        SYSTEM
            .get_or_init(|| Self::load(&default_config_file()))
            .as_ref()
    }

    /// Reads a configuration file and its includes; None when the file itself is missing or
    /// not a fontconfig document. Broken includes are skipped.
    pub fn load(path: &Path) -> Option<Self> {
        let mut config = Self::default();
        let root = read_document(path)?;
        config
            .canonical
            .push(std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned()));
        config.files.push(path.to_owned());
        config.load_element(&root, path, 0);
        Some(config)
    }

    /// The files read, the top file first, in load order.
    pub fn files(&self) -> &[PathBuf] {
        &self.files
    }

    /// Font directories in configuration order, without duplicates.
    pub fn directories(&self) -> &[PathBuf] {
        &self.directories
    }

    /// Whether selectfont rejects a font file with these family names; an accept wins.
    pub fn rejects(&self, file: &Path, families: &[String]) -> bool {
        let matches = |selection: &Selection| match selection {
            Selection::Glob(glob) => glob_matches(glob, &file.to_string_lossy()),
            Selection::Family(family) => families.iter().any(|name| same_family(name, family)),
        };
        self.rejected.iter().any(matches) && !self.accepted.iter().any(matches)
    }

    /// FcConfigSubstitute for a pattern target: every rule whose tests hold edits the families
    /// and languages in document order.
    pub fn substitute(&self, mut pattern: FontPattern) -> FontPattern {
        for rule in &self.rules {
            apply_rule(rule, &mut pattern);
        }
        pattern
    }

    fn load_path(&mut self, path: &Path, depth: usize) {
        if depth > MAX_INCLUDE_DEPTH || self.files.len() >= MAX_CONFIG_FILES {
            return;
        }
        if path.is_dir() {
            let Ok(entries) = std::fs::read_dir(path) else {
                return;
            };
            let mut files: Vec<PathBuf> = entries
                .filter_map(|entry| Some(entry.ok()?.path()))
                .filter(|file| {
                    file.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.ends_with(CONFIG_SUFFIX))
                })
                .collect();
            files.sort();
            for file in files {
                self.load_path(&file, depth + 1);
            }
            return;
        }
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
        if self.canonical.contains(&canonical) {
            return;
        }
        let Some(root) = read_document(path) else {
            return;
        };
        self.canonical.push(canonical);
        self.files.push(path.to_owned());
        self.load_element(&root, path, depth);
    }

    fn load_element(&mut self, root: &XmlElement, file: &Path, depth: usize) {
        for element in root.elements() {
            match element.name.as_str() {
                "dir" => {
                    let directory = resolve_path(&element.text(), element, file, PathKind::Data);
                    if !self.directories.contains(&directory) {
                        self.directories.push(directory);
                    }
                }
                "include" => {
                    let target = resolve_path(&element.text(), element, file, PathKind::Config);
                    self.load_path(&target, depth + 1);
                }
                "alias" => self.rules.extend(alias_rules(element)),
                "match" => self.rules.extend(match_rule(element)),
                "selectfont" => self.load_selections(element),
                _ => {}
            }
            self.rules.truncate(MAX_RULES);
        }
    }

    fn load_selections(&mut self, element: &XmlElement) {
        for list in element.elements() {
            let target = match list.name.as_str() {
                "acceptfont" => &mut self.accepted,
                "rejectfont" => &mut self.rejected,
                _ => continue,
            };
            for item in list.elements() {
                match item.name.as_str() {
                    "glob" => target.push(Selection::Glob(item.text())),
                    "pattern" => target.extend(
                        item.elements()
                            .filter(|element| {
                                element.name == "patelt"
                                    && element.attribute("name") == Some("family")
                            })
                            .flat_map(|element| element.strings())
                            .map(Selection::Family),
                    ),
                    _ => {}
                }
            }
        }
    }
}

fn default_config_file() -> PathBuf {
    if let Some(file) = std::env::var_os("FONTCONFIG_FILE").filter(|value| !value.is_empty()) {
        let file = PathBuf::from(file);
        if file.is_absolute() {
            return file;
        }
        if let Some(directory) = config_path_directories().first() {
            return directory.join(file);
        }
    }
    config_path_directories()
        .into_iter()
        .map(|directory| directory.join(CONFIG_FILE_NAME))
        .find(|file| file.is_file())
        .unwrap_or_else(|| PathBuf::from(DEFAULT_CONFIG_FILE))
}

fn config_path_directories() -> Vec<PathBuf> {
    std::env::var("FONTCONFIG_PATH")
        .ok()
        .map(|value| {
            value
                .split(':')
                .filter(|entry| !entry.is_empty())
                .map(PathBuf::from)
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum PathKind {
    Data,
    Config,
}

// fcxml.c path rules: a leading tilde is the home directory, prefix xdg the XDG data (dir) or
// config (include) home, and other relative paths the including file's directory.
fn resolve_path(text: &str, element: &XmlElement, file: &Path, kind: PathKind) -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    if element.attribute("prefix") == Some("xdg") {
        let (variable, fallback) = match kind {
            PathKind::Data => ("XDG_DATA_HOME", LOCAL_DATA_HOME),
            PathKind::Config => ("XDG_CONFIG_HOME", LOCAL_CONFIG_HOME),
        };
        let base = std::env::var_os(variable)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| home.map(|home| home.join(fallback)))
            .unwrap_or_default();
        return base.join(text);
    }
    if let Some(rest) = text.strip_prefix('~') {
        let rest = rest.trim_start_matches('/');
        return home.unwrap_or_default().join(rest);
    }
    let path = PathBuf::from(text);
    if path.is_absolute() {
        return path;
    }
    file.parent()
        .map_or(path.clone(), |parent| parent.join(&path))
}

fn read_document(path: &Path) -> Option<XmlElement> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_CONFIG_BYTES {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    parse_xml(&text).filter(|root| root.name == "fontconfig")
}

// fcxml.c FcParseAlias: one rule per alias family, testing that family; prefer prepends next
// to it, accept appends after it and default appends at the end, all with the alias binding.
fn alias_rules(element: &XmlElement) -> Vec<Rule> {
    let binding = edit_binding(element.attribute("binding"));
    let mut edits = Vec::new();
    for (name, mode) in [
        ("prefer", EditMode::Prepend),
        ("accept", EditMode::Append),
        ("default", EditMode::AppendLast),
    ] {
        for list in element.elements().filter(|child| child.name == name) {
            let values = family_texts(list);
            if !values.is_empty() {
                edits.push(RuleEdit {
                    property: Property::Family,
                    mode,
                    binding,
                    values,
                });
            }
        }
    }
    if edits.is_empty() {
        return Vec::new();
    }
    family_texts(element)
        .into_iter()
        .map(|family| Rule {
            tests: vec![RuleTest {
                property: Property::Family,
                qualifier: Qualifier::Any,
                comparison: Comparison::Equal,
                values: vec![family],
            }],
            edits: edits.clone(),
        })
        .collect()
}

fn family_texts(element: &XmlElement) -> Vec<String> {
    element
        .elements()
        .filter(|child| child.name == "family")
        .map(XmlElement::text)
        .filter(|text| !text.is_empty())
        .collect()
}

// A pattern-target match whose tests all concern family or lang with string values; edits of
// other properties are dropped, and a rule left without edits is skipped.
fn match_rule(element: &XmlElement) -> Option<Rule> {
    if element
        .attribute("target")
        .is_some_and(|target| target != "pattern")
    {
        return None;
    }
    let mut rule = Rule {
        tests: Vec::new(),
        edits: Vec::new(),
    };
    for child in element.elements() {
        match child.name.as_str() {
            "test" => {
                if child
                    .attribute("target")
                    .is_some_and(|target| target != "pattern")
                {
                    return None;
                }
                let property = property(child.attribute("name"))?;
                let values = child.strings();
                if values.is_empty() || child.elements().count() != values.len() {
                    return None;
                }
                rule.tests.push(RuleTest {
                    property,
                    qualifier: match child.attribute("qual").unwrap_or("any") {
                        "any" => Qualifier::Any,
                        "all" => Qualifier::All,
                        "first" => Qualifier::First,
                        "not_first" => Qualifier::NotFirst,
                        _ => return None,
                    },
                    comparison: match child.attribute("compare").unwrap_or("eq") {
                        "eq" => Comparison::Equal,
                        "not_eq" => Comparison::NotEqual,
                        "contains" => Comparison::Contains,
                        "not_contains" => Comparison::NotContains,
                        _ => return None,
                    },
                    values,
                });
            }
            "edit" => {
                let Some(property) = property(child.attribute("name")) else {
                    continue;
                };
                let values = child.strings();
                if child.elements().count() != values.len() {
                    continue;
                }
                let mode = match child.attribute("mode").unwrap_or("assign") {
                    "assign" => EditMode::Assign,
                    "assign_replace" => EditMode::AssignReplace,
                    "prepend" => EditMode::Prepend,
                    "prepend_first" => EditMode::PrependFirst,
                    "append" => EditMode::Append,
                    "append_last" => EditMode::AppendLast,
                    "delete" => EditMode::Delete,
                    "delete_all" => EditMode::DeleteAll,
                    _ => continue,
                };
                rule.edits.push(RuleEdit {
                    property,
                    mode,
                    binding: edit_binding(child.attribute("binding")),
                    values,
                });
            }
            _ => {}
        }
    }
    (!rule.edits.is_empty()).then_some(rule)
}

fn property(name: Option<&str>) -> Option<Property> {
    match name? {
        "family" => Some(Property::Family),
        "lang" => Some(Property::Language),
        _ => None,
    }
}

fn edit_binding(binding: Option<&str>) -> EditBinding {
    match binding {
        Some("strong") => EditBinding::Strong,
        Some("same") => EditBinding::Same,
        _ => EditBinding::Weak,
    }
}

// The pattern's values of one property as comparable names.
fn property_values(pattern: &FontPattern, property: Property) -> Vec<&str> {
    match property {
        Property::Family => pattern
            .families
            .iter()
            .map(|family| family.name.as_str())
            .collect(),
        Property::Language => pattern.languages.iter().map(String::as_str).collect(),
    }
}

fn value_matches(property: Property, comparison: Comparison, value: &str, wanted: &str) -> bool {
    let equal = match property {
        Property::Family => same_family(value, wanted),
        Property::Language => language_match(value, wanted) != LanguageMatch::Different,
    };
    let contains = match property {
        Property::Family => comparable_family(value).contains(&comparable_family(wanted)),
        Property::Language => equal,
    };
    match comparison {
        Comparison::Equal => equal,
        Comparison::NotEqual => !equal,
        Comparison::Contains => contains,
        Comparison::NotContains => !contains,
    }
}

// FcConfigMatchValueList: whether the test holds, and the value it matched (edits on the same
// property act relative to it). A missing property passes only an all-qualified test.
fn evaluate_test(test: &RuleTest, pattern: &FontPattern) -> Option<Option<usize>> {
    let values = property_values(pattern, test.property);
    let holds = |value: &str| {
        test.values
            .iter()
            .any(|wanted| value_matches(test.property, test.comparison, value, wanted))
    };
    if values.is_empty() {
        return (test.qualifier == Qualifier::All).then_some(None);
    }
    match test.qualifier {
        Qualifier::Any => values.iter().position(|value| holds(value)).map(Some),
        Qualifier::All => values.iter().all(|value| holds(value)).then_some(Some(0)),
        Qualifier::First => holds(values[0]).then_some(Some(0)),
        Qualifier::NotFirst => values
            .iter()
            .skip(1)
            .position(|value| holds(value))
            .map(|position| Some(position + 1)),
    }
}

fn apply_rule(rule: &Rule, pattern: &mut FontPattern) {
    let mut matched: [Option<usize>; 2] = [None, None];
    for test in &rule.tests {
        let Some(position) = evaluate_test(test, pattern) else {
            return;
        };
        let slot = &mut matched[test.property as usize];
        if slot.is_none() {
            *slot = position;
        }
    }
    for edit in &rule.edits {
        let slot = edit.property as usize;
        matched[slot] = match edit.property {
            Property::Family => {
                let same = matched[slot]
                    .and_then(|position| pattern.families.get(position))
                    .map_or(FontBinding::Weak, |family| family.binding);
                let binding = match edit.binding {
                    EditBinding::Weak => FontBinding::Weak,
                    EditBinding::Strong => FontBinding::Strong,
                    EditBinding::Same => same,
                };
                let values = edit
                    .values
                    .iter()
                    .map(|name| FontPatternFamily {
                        name: name.clone(),
                        binding,
                    })
                    .collect();
                edit_values(&mut pattern.families, edit.mode, matched[slot], values)
            }
            Property::Language => edit_values(
                &mut pattern.languages,
                edit.mode,
                matched[slot],
                edit.values.clone(),
            ),
        };
    }
}

// FcConfigEdit on one value list: the new position of the matched value (None once removed).
fn edit_values<T>(
    list: &mut Vec<T>,
    mode: EditMode,
    matched: Option<usize>,
    values: Vec<T>,
) -> Option<usize> {
    let count = values.len();
    let result = match (mode, matched) {
        (EditMode::Assign, Some(position)) => {
            list.splice(position..=position, values);
            Some(position)
        }
        (EditMode::Assign | EditMode::AssignReplace, _) => {
            *list = values;
            None
        }
        (EditMode::Prepend, Some(position)) => {
            list.splice(position..position, values);
            Some(position + count)
        }
        (EditMode::Prepend | EditMode::PrependFirst, _) => {
            list.splice(0..0, values);
            matched.map(|position| position + count)
        }
        (EditMode::Append, Some(position)) => {
            list.splice(position + 1..position + 1, values);
            Some(position)
        }
        (EditMode::Append | EditMode::AppendLast, _) => {
            list.extend(values);
            matched
        }
        (EditMode::Delete, Some(position)) => {
            list.remove(position);
            None
        }
        (EditMode::Delete | EditMode::DeleteAll, _) => {
            list.clear();
            None
        }
    };
    list.truncate(MAX_PATTERN_VALUES);
    result.filter(|position| *position < list.len())
}

/// FcStrCmpIgnoreBlanksAndCase equality of two family names.
pub fn same_family(first: &str, second: &str) -> bool {
    family_chars(first).eq(family_chars(second))
}

/// A family name as fontconfig compares it: blanks dropped and case folded.
pub fn comparable_family(name: &str) -> String {
    family_chars(name).collect()
}

fn family_chars(name: &str) -> impl Iterator<Item = char> + '_ {
    name.chars()
        .filter(|character| *character != ' ')
        .flat_map(char::to_lowercase)
}

// Shell-style glob over a whole path: * spans any run, ? one character.
fn glob_matches(glob: &str, text: &str) -> bool {
    let (glob, text): (Vec<char>, Vec<char>) = (glob.chars().collect(), text.chars().collect());
    let (mut g, mut t) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        if g < glob.len() && (glob[g] == '?' || glob[g] == text[t]) {
            g += 1;
            t += 1;
        } else if g < glob.len() && glob[g] == '*' {
            star = Some((g, t));
            g += 1;
        } else if let Some((star_g, star_t)) = star {
            g = star_g + 1;
            t = star_t + 1;
            star = Some((star_g, star_t + 1));
        } else {
            return false;
        }
    }
    glob[g..].iter().all(|character| *character == '*')
}

/// FcLangCompare: the same language and territory, the same language only, or different.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum LanguageMatch {
    Equal,
    DifferentTerritory,
    Different,
}

/// Compares two RFC 3066 tags case-insensitively by language, then territory.
pub fn language_match(first: &str, second: &str) -> LanguageMatch {
    let split = |tag: &str| -> (String, String) {
        let tag = tag.to_ascii_lowercase().replace('_', "-");
        match tag.split_once('-') {
            Some((language, territory)) => (language.to_owned(), territory.to_owned()),
            None => (tag, String::new()),
        }
    };
    let (first, second) = (split(first), split(second));
    if first.0 != second.0 {
        LanguageMatch::Different
    } else if first.1 == second.1 || first.1.is_empty() || second.1.is_empty() {
        LanguageMatch::Equal
    } else {
        LanguageMatch::DifferentTerritory
    }
}

/// FcGetDefaultLangs: FC_LANG, else the LC_ALL, LC_CTYPE or LANG locale as a language tag
/// (codeset and modifier dropped); C, POSIX or none give en.
pub fn default_language() -> String {
    let locale = ["FC_LANG", "LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
        .unwrap_or_default();
    let tag = locale
        .split(['.', '@', ':'])
        .next()
        .unwrap_or_default()
        .replace('_', "-")
        .to_ascii_lowercase();
    if tag.is_empty() || tag == "c" || tag == "posix" {
        DEFAULT_LANGUAGE.to_owned()
    } else {
        tag
    }
}

// Pango's pango_script_get_sample_language for the scripts it lists, by ISO 15924 tag.
const SCRIPT_SAMPLE_LANGUAGES: &[([u8; 4], &str)] = &[
    (*b"Arab", "ar"),
    (*b"Armn", "hy"),
    (*b"Beng", "bn"),
    (*b"Cher", "chr"),
    (*b"Copt", "cop"),
    (*b"Cyrl", "ru"),
    (*b"Deva", "hi"),
    (*b"Ethi", "am"),
    (*b"Geor", "ka"),
    (*b"Grek", "el"),
    (*b"Gujr", "gu"),
    (*b"Guru", "pa"),
    (*b"Hang", "ko"),
    (*b"Hani", "zh-cn"),
    (*b"Hebr", "he"),
    (*b"Hira", "ja"),
    (*b"Kana", "ja"),
    (*b"Khmr", "km"),
    (*b"Knda", "kn"),
    (*b"Laoo", "lo"),
    (*b"Latn", "en"),
    (*b"Mlym", "ml"),
    (*b"Mong", "mn"),
    (*b"Mymr", "my"),
    (*b"Orya", "or"),
    (*b"Sinh", "si"),
    (*b"Syrc", "syr"),
    (*b"Taml", "ta"),
    (*b"Telu", "te"),
    (*b"Thaa", "dv"),
    (*b"Thai", "th"),
    (*b"Tibt", "bo"),
];

// Languages written in more than their sample script (pango_language_includes_script).
const LANGUAGE_EXTRA_SCRIPTS: &[(&str, [u8; 4])] =
    &[("ja", *b"Hani"), ("ko", *b"Hani"), ("zh", *b"Hani")];

/// Pango's derived run language: the context language when it is written in the script (or
/// the script is common or inherited), else the script's sample language.
pub fn derived_language(language: &str, script: [u8; 4]) -> String {
    if matches!(&script, b"Zyyy" | b"Zinh" | b"Zzzz") {
        return language.to_owned();
    }
    let primary = language.split('-').next().unwrap_or_default();
    let sample = SCRIPT_SAMPLE_LANGUAGES
        .iter()
        .find(|(tag, _)| *tag == script)
        .map(|(_, sample)| *sample);
    let includes = sample.is_some_and(|sample| sample.split('-').next() == Some(primary))
        || LANGUAGE_EXTRA_SCRIPTS
            .iter()
            .any(|(extra, tag)| *extra == primary && *tag == script)
        || script == *b"Latn"
            && !SCRIPT_SAMPLE_LANGUAGES
                .iter()
                .any(|(tag, sample)| *tag != *b"Latn" && sample.split('-').next() == Some(primary));
    if includes {
        return language.to_owned();
    }
    sample.map_or_else(|| language.to_owned(), str::to_owned)
}

/// What a font must have for fontconfig to list a language in its langset, approximated by
/// sample characters of the language's orthography; emoji also needs colour glyph tables.
pub struct LanguageSample {
    pub characters: &'static [char],
    pub color: bool,
}

const LANGUAGE_SAMPLES: &[(&str, LanguageSample)] = &[
    (
        "und-zsye",
        LanguageSample {
            characters: &['\u{1F600}', '\u{1F44D}', '\u{2764}'],
            color: true,
        },
    ),
    (
        "ja",
        LanguageSample {
            characters: &['\u{3042}', '\u{30A2}', '\u{65E5}', '\u{672C}'],
            color: false,
        },
    ),
    (
        "ko",
        LanguageSample {
            characters: &['\u{AC00}', '\u{D55C}'],
            color: false,
        },
    ),
    (
        "zh-cn",
        LanguageSample {
            characters: &['\u{4E2D}', '\u{6C49}', '\u{8FD9}'],
            color: false,
        },
    ),
    (
        "zh-tw",
        LanguageSample {
            characters: &['\u{4E2D}', '\u{6F22}', '\u{9019}'],
            color: false,
        },
    ),
    (
        "ar",
        LanguageSample {
            characters: &['\u{0627}', '\u{0628}', '\u{0644}'],
            color: false,
        },
    ),
    (
        "he",
        LanguageSample {
            characters: &['\u{05D0}', '\u{05D1}', '\u{05E9}'],
            color: false,
        },
    ),
    (
        "ru",
        LanguageSample {
            characters: &['\u{0430}', '\u{044F}', '\u{0416}'],
            color: false,
        },
    ),
    (
        "el",
        LanguageSample {
            characters: &['\u{03B1}', '\u{03C9}', '\u{0391}'],
            color: false,
        },
    ),
    (
        "th",
        LanguageSample {
            characters: &['\u{0E01}', '\u{0E2D}'],
            color: false,
        },
    ),
    (
        "hi",
        LanguageSample {
            characters: &['\u{0915}', '\u{0928}', '\u{093F}'],
            color: false,
        },
    ),
    (
        "en",
        LanguageSample {
            characters: &['a', 'z', 'A', 'Z'],
            color: false,
        },
    ),
];

/// The sample for a language tag: an exact entry, else its language's entry; None when the
/// language is unknown here (every font then scores alike for it).
pub fn language_sample(language: &str) -> Option<&'static LanguageSample> {
    let tag = language.to_ascii_lowercase().replace('_', "-");
    LANGUAGE_SAMPLES
        .iter()
        .find(|(known, _)| *known == tag)
        .or_else(|| {
            let primary = tag.split('-').next().unwrap_or_default();
            LANGUAGE_SAMPLES
                .iter()
                .find(|(known, _)| known.split('-').next() == Some(primary))
        })
        .map(|(_, sample)| sample)
}

/// One element of the configuration XML; text children are kept in order between elements.
#[derive(Clone, Debug, Default)]
struct XmlElement {
    name: String,
    attributes: Vec<(String, String)>,
    children: Vec<XmlNode>,
}

#[derive(Clone, Debug)]
enum XmlNode {
    Element(XmlElement),
    Text(String),
}

impl XmlElement {
    fn elements(&self) -> impl Iterator<Item = &XmlElement> {
        self.children.iter().filter_map(|child| match child {
            XmlNode::Element(element) => Some(element),
            XmlNode::Text(_) => None,
        })
    }

    fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    fn text(&self) -> String {
        let mut text = String::new();
        for child in &self.children {
            if let XmlNode::Text(part) = child {
                text.push_str(part);
            }
        }
        text.trim().to_owned()
    }

    // The string children's texts (fontconfig value elements).
    fn strings(&self) -> Vec<String> {
        self.elements()
            .filter(|element| element.name == "string")
            .map(XmlElement::text)
            .collect()
    }
}

// A bounded non-validating XML reader: declarations, comments, doctype and instructions skipped,
// entities decoded; None on malformed input or limits, so the caller skips the file.
fn parse_xml(input: &str) -> Option<XmlElement> {
    let mut stack: Vec<XmlElement> = vec![XmlElement::default()];
    let mut rest = input;
    let mut nodes = 0usize;
    while !rest.is_empty() {
        nodes += 1;
        if nodes > MAX_XML_NODES {
            return None;
        }
        let Some(open) = rest.find('<') else {
            push_text(stack.last_mut()?, rest)?;
            break;
        };
        push_text(stack.last_mut()?, &rest[..open])?;
        rest = &rest[open..];
        if let Some(after) = rest.strip_prefix("<!--") {
            rest = &after[after.find("-->")? + "-->".len()..];
        } else if let Some(after) = rest.strip_prefix("<![CDATA[") {
            let end = after.find("]]>")?;
            stack
                .last_mut()?
                .children
                .push(XmlNode::Text(after[..end].to_owned()));
            rest = &after[end + "]]>".len()..];
        } else if rest.starts_with("<?") {
            rest = &rest[rest.find("?>")? + "?>".len()..];
        } else if rest.starts_with("<!") {
            rest = &rest[declaration_end(rest)?..];
        } else if let Some(after) = rest.strip_prefix("</") {
            let end = after.find('>')?;
            let name = after[..end].trim();
            let element = stack.pop()?;
            if element.name != name || stack.is_empty() {
                return None;
            }
            stack.last_mut()?.children.push(XmlNode::Element(element));
            rest = &after[end + 1..];
        } else {
            let (element, closed, used) = start_tag(&rest[1..])?;
            rest = &rest[1 + used..];
            if closed {
                stack.last_mut()?.children.push(XmlNode::Element(element));
            } else {
                if stack.len() > MAX_XML_DEPTH {
                    return None;
                }
                stack.push(element);
            }
        }
    }
    if stack.len() != 1 {
        return None;
    }
    let document = stack.pop()?;
    let mut roots = document
        .children
        .into_iter()
        .filter_map(|child| match child {
            XmlNode::Element(element) => Some(element),
            XmlNode::Text(_) => None,
        });
    let root = roots.next()?;
    roots.next().is_none().then_some(root)
}

// The end of a doctype or other declaration, past a bracketed internal subset.
fn declaration_end(text: &str) -> Option<usize> {
    let mut depth = 0usize;
    for (index, character) in text.char_indices() {
        match character {
            '[' => depth += 1,
            ']' => depth = depth.checked_sub(1)?,
            '>' if depth == 0 => return Some(index + 1),
            _ => {}
        }
    }
    None
}

// A start tag after its '<': the element, whether it closed itself, and the bytes used.
fn start_tag(text: &str) -> Option<(XmlElement, bool, usize)> {
    let name_end = text.find(|character: char| {
        character.is_whitespace() || character == '>' || character == '/'
    })?;
    let mut element = XmlElement {
        name: text[..name_end].to_owned(),
        ..XmlElement::default()
    };
    if element.name.is_empty() {
        return None;
    }
    let mut rest = &text[name_end..];
    loop {
        let trimmed = rest.trim_start();
        if let Some(after) = trimmed.strip_prefix("/>") {
            return Some((element, true, text.len() - after.len()));
        }
        if let Some(after) = trimmed.strip_prefix('>') {
            return Some((element, false, text.len() - after.len()));
        }
        let equals = trimmed.find('=')?;
        let key = trimmed[..equals].trim().to_owned();
        let value_text = trimmed[equals + 1..].trim_start();
        let quote = value_text
            .chars()
            .next()
            .filter(|quote| *quote == '"' || *quote == '\'')?;
        let close = value_text[1..].find(quote)?;
        element
            .attributes
            .push((key, decode_entities(&value_text[1..1 + close])?));
        rest = &value_text[1 + close + 1..];
    }
}

fn push_text(element: &mut XmlElement, text: &str) -> Option<()> {
    if !text.is_empty() {
        element.children.push(XmlNode::Text(decode_entities(text)?));
    }
    Some(())
}

fn decode_entities(text: &str) -> Option<String> {
    let mut decoded = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        decoded.push_str(&rest[..start]);
        let end = rest[start..].find(';')? + start;
        let entity = &rest[start + 1..end];
        let character = match entity {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            _ => {
                let number = entity.strip_prefix('#')?;
                let value = match number.strip_prefix(['x', 'X']) {
                    Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                    None => number.parse().ok()?,
                };
                char::from_u32(value)?
            }
        };
        decoded.push(character);
        rest = &rest[end + 1..];
    }
    decoded.push_str(rest);
    Some(decoded)
}
