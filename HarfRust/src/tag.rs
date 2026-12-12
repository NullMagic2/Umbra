use smallvec::SmallVec;

use super::{tag_table, Language, Script, Tag};

type ThreeTags = SmallVec<[Tag; 3]>;

trait SmallVecExt {
    fn left(&self) -> usize;
    fn is_full(&self) -> bool;
}

impl<A: smallvec::Array> SmallVecExt for SmallVec<A> {
    fn left(&self) -> usize {
        self.inline_size() - self.len()
    }

    fn is_full(&self) -> bool {
        self.len() == self.inline_size()
    }
}

/// Converts an `Script` and an `Language` to script and language tags.
pub fn tags_from_script_and_language(
    script: Option<Script>,
    language: Option<&Language>,
) -> (ThreeTags, ThreeTags) {
    let mut needs_script = true;
    let mut scripts = SmallVec::new();
    let mut languages = SmallVec::new();

    let mut private_use_subtag = None;
    let mut prefix = b"" as &[u8];
    if let Some(language) = language {
        let language = language.as_bytes();
        if language.starts_with(b"x-") {
            private_use_subtag = Some(language);
        } else {
            let mut i = 1;
            while i < language.len() {
                if language.get(i - 1) == Some(&b'-') && language.get(i + 1) == Some(&b'-') {
                    if language[i] == b'x' {
                        private_use_subtag = Some(&language[i..]);
                        if prefix.is_empty() {
                            prefix = &language[..i - 1];
                        }

                        break;
                    } else {
                        prefix = &language[..i - 1];
                    }
                }

                i += 1;
            }

            if prefix.is_empty() {
                prefix = &language[..i];
            }
        }

        needs_script = !parse_private_use_subtag(
            private_use_subtag,
            b"-hbsc",
            u8::to_ascii_lowercase,
            &mut scripts,
        );

        let needs_language = !parse_private_use_subtag(
            private_use_subtag,
            b"-hbot",
            u8::to_ascii_uppercase,
            &mut languages,
        );

        if needs_language {
            if let Some(language) = Language::new(prefix) {
                tags_from_language(&language, &mut languages);
            }
        }
    }

    if needs_script {
        all_tags_from_script(script, &mut scripts);
    }

    (scripts, languages)
}

fn parse_private_use_subtag(
    private_use_subtag: Option<&[u8]>,
    prefix: &[u8],
    normalize: fn(&u8) -> u8,
    tags: &mut ThreeTags,
) -> bool {
    let Some(private_use_subtag) = private_use_subtag else {
        return false;
    };

    let private_use_subtag = match private_use_subtag
        .windows(prefix.len())
        .position(|window| window == prefix)
    {
        Some(idx) => &private_use_subtag[idx + prefix.len()..],
        None => return false,
    };

    let mut tag = if let Some(hex) = private_use_subtag.strip_prefix(b"-") {
        // Hexadecimal tags encode four bytes without case normalization.
        let Some(hex) = hex.get(..8) else {
            return false;
        };
        let mut value = 0;
        for &c in hex {
            let Some(digit) = char::from(c).to_digit(16) else {
                return false;
            };
            value = (value << 4) | digit;
        }
        Tag::from_u32(value)
    } else {
        let mut tag = SmallVec::<[u8; 4]>::new();
        for c in private_use_subtag.iter().take(4) {
            if c.is_ascii_alphanumeric() {
                tag.push((normalize)(c));
            } else {
                break;
            }
        }

        if tag.is_empty() {
            return false;
        }

        Tag::from_bytes_lossy(tag.as_slice())
    };

    // Some bits magic from HarfBuzz...
    if tag.as_u32() & 0xDFDF_DFDF == Tag::default_script().as_u32() {
        tag = Tag::from_u32(tag.as_u32() ^ !0xDFDF_DFDF);
    }

    tags.push(tag);

    true
}

fn lang_cmp(s1: &[u8], s2: &[u8]) -> core::cmp::Ordering {
    let da = s1
        .iter()
        .position(|&c| c == b'-' || c == b'\0')
        .unwrap_or(s1.len());
    let db = s2
        .iter()
        .position(|&c| c == b'-' || c == b'\0')
        .unwrap_or(s2.len());
    let n = core::cmp::max(da, db);
    let ea = core::cmp::min(n, s1.len());
    let eb = core::cmp::min(n, s2.len());
    s1[..ea].cmp(&s2[..eb])
}

pub(super) fn subtag_matches(language: impl AsRef<[u8]>, subtag: impl AsRef<[u8]>) -> bool {
    let language = language.as_ref();
    let subtag = subtag.as_ref();

    for i in language
        .windows(subtag.len())
        .enumerate()
        .filter_map(|(i, window)| (window == subtag).then_some(i))
    {
        if let Some(c) = language.get(i + subtag.len()) {
            if !c.is_ascii_alphanumeric() {
                return true;
            }
        } else {
            return true;
        }
    }

    false
}

pub(super) fn lang_matches(language: impl AsRef<[u8]>, spec: impl AsRef<[u8]>) -> bool {
    let language = language.as_ref();
    let spec = spec.as_ref();

    if language.starts_with(spec) {
        return language.len() == spec.len() || language.get(spec.len()) == Some(&b'-');
    }

    false
}

pub(super) fn strncmp(s1: impl AsRef<[u8]>, s2: impl AsRef<[u8]>, n: usize) -> bool {
    let s1 = s1.as_ref();
    let s2 = s2.as_ref();

    let n1 = core::cmp::min(n, s1.len());
    let n2 = core::cmp::min(n, s2.len());
    s1[..n1] == s2[..n2]
}

fn tags_from_language(language: &Language, tags: &mut ThreeTags) {
    let language = language.as_bytes();

    // Check for matches of multiple subtags.
    if let Ok(language_str) = core::str::from_utf8(language) {
        if tag_table::tags_from_complex_language(language_str, tags) {
            return;
        }
    }

    let mut sublang = language;

    // Find a language matching in the first component.
    if let Some(i) = language.iter().position(|&c| c == b'-') {
        // If there is an extended language tag, use it.
        if language.len() >= 6 {
            let extlang = match language[i + 1..].iter().position(|&c| c == b'-') {
                Some(idx) => idx == 3,
                None => language.len() - i - 1 == 3,
            };

            if extlang && language[i + 1].is_ascii_alphabetic() {
                sublang = &language[i + 1..];
            }
        }
    }

    use tag_table::OPEN_TYPE_LANGUAGES as LANGUAGES;

    if let Ok(mut idx) = LANGUAGES.binary_search_by(|v| lang_cmp(&v.language, sublang)) {
        while idx != 0 && LANGUAGES[idx].language == LANGUAGES[idx - 1].language {
            idx -= 1;
        }

        let len = core::cmp::min(tags.left(), LANGUAGES.len() - idx - 1);
        for i in 0..len {
            if LANGUAGES[idx + i].language != LANGUAGES[idx].language {
                break;
            }

            if LANGUAGES[idx + i].tag.is_null() {
                break;
            }

            if tags.is_full() {
                break;
            }

            tags.push(LANGUAGES[idx + i].tag);
        }

        return;
    }

    if language.len() == 3 {
        tags.push(Tag::from_bytes_lossy(language).to_uppercase());
    }
}

fn all_tags_from_script(script: Option<Script>, tags: &mut ThreeTags) {
    if let Some(script) = script {
        if let Some(tag) = new_tag_from_script(script) {
            // Script::Myanmar maps to 'mym2', but there is no 'mym3'.
            if tag != Tag::new(b"mym2") {
                let mut tag3 = tag.to_be_bytes();
                tag3[3] = b'3';
                tags.push(Tag::new(&tag3));
            }

            if !tags.is_full() {
                tags.push(tag);
            }
        }

        if !tags.is_full() {
            tags.push(old_tag_from_script(script));
        }
    }
}

fn new_tag_from_script(script: Script) -> Option<Tag> {
    match script {
        Script::BENGALI => Some(Tag::new(b"bng2")),
        Script::DEVANAGARI => Some(Tag::new(b"dev2")),
        Script::GUJARATI => Some(Tag::new(b"gjr2")),
        Script::GURMUKHI => Some(Tag::new(b"gur2")),
        Script::KANNADA => Some(Tag::new(b"knd2")),
        Script::MALAYALAM => Some(Tag::new(b"mlm2")),
        Script::ORIYA => Some(Tag::new(b"ory2")),
        Script::TAMIL => Some(Tag::new(b"tml2")),
        Script::TELUGU => Some(Tag::new(b"tel2")),
        Script::MYANMAR => Some(Tag::new(b"mym2")),
        _ => None,
    }
}

fn old_tag_from_script(script: Script) -> Tag {
    const KATAKANA_OR_HIRAGANA: Script = Script::from_bytes(b"Hrkt");

    // This seems to be accurate as of end of 2012.
    match script {
        Script::MATH => Tag::new(b"math"),

        // Hiragana, Katakana, and their collective ISO 15924 script all map to 'kana'.
        Script::HIRAGANA | KATAKANA_OR_HIRAGANA => Tag::new(b"kana"),

        // Spaces at the end are preserved, unlike ISO 15924.
        Script::LAO => Tag::new(b"lao "),
        Script::YI => Tag::new(b"yi  "),
        // Unicode-5.0 additions.
        Script::NKO => Tag::new(b"nko "),
        // Unicode-5.1 additions.
        Script::VAI => Tag::new(b"vai "),

        // Else, just change first char to lowercase and return.
        _ => Tag::from_u32(script.tag().as_u32() | 0x2000_0000),
    }
}

pub trait TagExt {
    fn from_bytes_lossy(bytes: &[u8]) -> Self;
    fn as_u32(self) -> u32;
    fn is_null(self) -> bool;
    fn default_script() -> Self;
    fn default_language() -> Self;
    fn to_uppercase(&self) -> Self;
}

impl TagExt for Tag {
    fn from_bytes_lossy(bytes: &[u8]) -> Self {
        let mut array = [b' '; 4];
        for (src, dest) in bytes.iter().zip(&mut array) {
            *dest = *src;
        }
        Tag::new(&array)
    }

    fn as_u32(self) -> u32 {
        u32::from_be_bytes(self.to_be_bytes())
    }

    fn is_null(self) -> bool {
        self.to_be_bytes() == [0, 0, 0, 0]
    }

    #[inline]
    fn default_script() -> Self {
        Tag::new(b"DFLT")
    }

    #[inline]
    fn default_language() -> Self {
        Tag::new(b"dflt")
    }

    /// Converts tag to uppercase.
    #[inline]
    fn to_uppercase(&self) -> Self {
        let b = self.to_be_bytes();
        Tag::new(&[
            b[0].to_ascii_uppercase(),
            b[1].to_ascii_uppercase(),
            b[2].to_ascii_uppercase(),
            b[3].to_ascii_uppercase(),
        ])
    }
}
