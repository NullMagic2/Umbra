use encoding_rs::{Encoding, UTF_16BE, UTF_16LE, UTF_8, WINDOWS_1252};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineEnding {
    Lf,
    CrLf,
}

impl LineEnding {
    fn detect(text: &str) -> Self {
        if text.contains("\r\n") { Self::CrLf } else { Self::Lf }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextEncoding {
    Utf8,
    Utf8Bom,
    Utf16Le,
    Utf16Be,
    Windows1252,
}

impl TextEncoding {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Utf8 => "UTF-8",
            Self::Utf8Bom => "UTF-8 BOM",
            Self::Utf16Le => "UTF-16 LE",
            Self::Utf16Be => "UTF-16 BE",
            Self::Windows1252 => "Windows-1252",
        }
    }
}

#[derive(Debug, Clone)]
pub struct EditorDocument {
    pub id: u64,
    pub path: Option<PathBuf>,
    pub text: String,
    pub language: String,
    pub manual_language: bool,
    pub dirty: bool,
    pub model_changes: std::sync::Arc<crate::model_changes::ModelChanges>,
    pub line_ending: LineEnding,
    pub encoding: TextEncoding,
    pub last_disk_modified: Option<SystemTime>,
}

impl EditorDocument {
    pub fn untitled(id: u64) -> Self {
        Self {
            id,
            path: None,
            text: String::new(),
            language: "Plain Text".into(),
            manual_language: false,
            dirty: false,
            model_changes: Default::default(),
            line_ending: LineEnding::Lf,
            encoding: TextEncoding::Utf8,
            last_disk_modified: None,
        }
    }

    pub fn open(id: u64, path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let bytes = fs::read(&path)?;
        let (decoded, encoding) = decode_text(&bytes)?;
        let line_ending = LineEnding::detect(&decoded);
        let text = normalize_line_endings(decoded);
        let modified = fs::metadata(&path).and_then(|m| m.modified()).ok();
        let language = detect_language(Some(&path), &text).to_owned();
        Ok(Self {
            id,
            path: Some(path),
            text,
            language,
            manual_language: false,
            dirty: false,
            model_changes: Default::default(),
            line_ending,
            encoding,
            last_disk_modified: modified,
        })
    }

    pub fn set_manual_language(&mut self, language: String) {
        self.language = language;
        self.manual_language = true;
    }

    pub fn set_text(&mut self, text: String) {
        self.update_text(text, false);
    }

    pub fn update_text(&mut self, text: String, from_model: bool) {
        let text = normalize_line_endings(text);
        if self.text != text {
            if from_model {
                self.model_changes = self.model_changes.model_edit(&self.text, &text).into();
            } else if !self.model_changes.is_empty() {
                self.model_changes = self.model_changes.user_edit(&self.text, &text).into();
            }
            self.text = text;
            if !self.manual_language {
                self.language = detect_language(self.path.as_deref(), &self.text).to_owned();
            }
            self.dirty = true;
        }
    }

    /// Returns whether the document was written. Save As always writes its target.
    pub fn save(&mut self) -> io::Result<bool> {
        let path = self
            .path
            .as_deref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "document has no path"))?;
        if !self.dirty {
            return Ok(false);
        }
        self.write_to(path)?;
        self.dirty = false;
        self.last_disk_modified = fs::metadata(path).and_then(|m| m.modified()).ok();
        Ok(true)
    }

    pub fn save_as(&mut self, path: impl AsRef<Path>) -> io::Result<()> {
        let path = path.as_ref().to_path_buf();
        self.write_to(&path)?;
        let detected = detect_language(Some(&path), &self.text);
        if detected != "Plain Text" || !self.manual_language {
            self.language = detected.to_owned();
            self.manual_language = false;
        }
        self.path = Some(path.clone());
        self.dirty = false;
        self.last_disk_modified = fs::metadata(&path).and_then(|m| m.modified()).ok();
        Ok(())
    }

    fn write_to(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let normalized = match self.line_ending {
            LineEnding::Lf => std::borrow::Cow::Borrowed(self.text.as_str()),
            LineEnding::CrLf => std::borrow::Cow::Owned(self.text.replace('\n', "\r\n")),
        };
        let bytes = match self.encoding {
            TextEncoding::Utf8 => std::borrow::Cow::Borrowed(normalized.as_bytes()),
            _ => std::borrow::Cow::Owned(encode_text(&normalized, &self.encoding)),
        };
        let mut f = File::create(path)?;
        f.write_all(&bytes)?;
        f.flush()?;
        f.sync_all()
    }

    pub fn file_name(&self) -> &str {
        self
            .path
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("Untitled")
    }

    pub fn display_name(&self) -> String {
        let base = self.file_name();
        if self.dirty { format!("{base} *") } else { base.into() }
    }

    pub fn needs_overwrite_confirmation(&self) -> bool {
        self.dirty && (self.changed_externally()
            || self.last_disk_modified.is_none() && self.path.as_ref().is_some_and(|p| p.exists()))
    }

    pub fn changed_externally(&self) -> bool {
        let Some(path) = &self.path else { return false };
        let Some(last) = self.last_disk_modified else { return false };
        fs::metadata(path)
            .and_then(|m| m.modified())
            .map(|now| now != last)
            .unwrap_or(false)
    }
}

pub fn same_path(a: &Path, b: &Path) -> bool {
    if cfg!(windows) {
        a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
    } else {
        a == b
    }
}

pub fn language_for_path(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|v| v.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "rs" => "Rust",
        "c" | "h" => "C",
        "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => "C++",
        "py" | "pyw" => "Python",
        "pas" | "pp" | "lpr" | "dpr" => "Pascal",
        "js" | "mjs" | "cjs" => "JavaScript",
        "ts" | "tsx" => "TypeScript",
        "java" => "Java",
        "cs" => "C#",
        "html" | "htm" => "HTML",
        "css" => "CSS",
        "md" | "markdown" => "Markdown",
        "json" => "JSON",
        "toml" => "TOML",
        "yaml" | "yml" => "YAML",
        _ => "Plain Text",
    }
}

pub fn detect_language(path: Option<&Path>, text: &str) -> &'static str {
    if let Some(path) = path {
        let by_ext = language_for_path(path);
        if by_ext != "Plain Text" {
            return by_ext;
        }
    }
    let trimmed = text.trim_start();
    let lower = trimmed.get(..trimmed.len().min(4096)).unwrap_or(trimmed).to_ascii_lowercase();
    if lower.starts_with("#!") && lower.lines().next().is_some_and(|l| l.contains("python")) {
        return "Python";
    }
    if lower.starts_with("#!") && lower.lines().next().is_some_and(|l| l.contains("node")) {
        return "JavaScript";
    }
    if lower.starts_with("<!doctype html") || lower.starts_with("<html") || lower.contains("<body") || lower.contains("<div") {
        return "HTML";
    }
    if lower.starts_with("program ") || (lower.contains("begin") && lower.contains("end.") && lower.contains("uses ")) {
        return "Pascal";
    }
    if lower.contains("using system;") || (lower.contains("namespace ") && lower.contains("console.writeline")) {
        return "C#";
    }
    if lower.contains("public static void main") || (lower.contains("public class ") && lower.contains("system.out.")) {
        return "Java";
    }
    if lower.contains("#include") {
        return if lower.contains("std::") || lower.contains("namespace ") || lower.contains("class ") { "C++" } else { "C" };
    }
    if lower.contains("fn main(")
        || lower.contains("use std::")
        || lower.contains("pub fn ")
        || lower.contains("println!(")
        || (lower.contains("fn ") && lower.contains('{'))
        || (lower.contains("impl ") && lower.contains("let mut "))
    {
        return "Rust";
    }
    if (lower.contains("def ") && lower.contains(':')) || lower.starts_with("import ") || lower.starts_with("from ") {
        return "Python";
    }
    if (trimmed.starts_with('{') || trimmed.starts_with('[')) && serde_json::from_str::<serde_json::Value>(trimmed).is_ok() {
        return "JSON";
    }
    if lower.starts_with("# ") || lower.contains("\n## ") {
        return "Markdown";
    }
    "Plain Text"
}

fn decode_text(bytes: &[u8]) -> io::Result<(String, TextEncoding)> {
    let is_utf16 = bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]);
    if !is_utf16 && bytes.iter().filter(|b| **b == 0).count() > bytes.len().saturating_div(100).max(1) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "file appears to be binary"));
    }
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return decode(rest, UTF_8, TextEncoding::Utf8Bom);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return decode(rest, UTF_16LE, TextEncoding::Utf16Le);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return decode(rest, UTF_16BE, TextEncoding::Utf16Be);
    }
    if let Ok(s) = String::from_utf8(bytes.to_vec()) {
        return Ok((s, TextEncoding::Utf8));
    }
    decode(bytes, WINDOWS_1252, TextEncoding::Windows1252)
}

fn decode(bytes: &[u8], enc: &'static Encoding, kind: TextEncoding) -> io::Result<(String, TextEncoding)> {
    let (cow, _, had_errors) = enc.decode(bytes);
    if had_errors && enc != WINDOWS_1252 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid text encoding"));
    }
    Ok((cow.into_owned(), kind))
}

fn encode_text(text: &str, enc: &TextEncoding) -> Vec<u8> {
    match enc {
        TextEncoding::Utf8 => text.as_bytes().to_vec(),
        TextEncoding::Utf8Bom => {
            let mut v = vec![0xEF, 0xBB, 0xBF];
            v.extend_from_slice(text.as_bytes());
            v
        }
        TextEncoding::Utf16Le => {
            let (c, _, _) = UTF_16LE.encode(text);
            let mut v = vec![0xFF, 0xFE];
            v.extend_from_slice(&c);
            v
        }
        TextEncoding::Utf16Be => {
            let (c, _, _) = UTF_16BE.encode(text);
            let mut v = vec![0xFE, 0xFF];
            v.extend_from_slice(&c);
            v
        }
        TextEncoding::Windows1252 => {
            let (c, _, _) = WINDOWS_1252.encode(text);
            c.into_owned()
        }
    }
}

fn normalize_line_endings(text: String) -> String {
    if !text.contains('\r') {
        text
    } else {
        text.replace("\r\n", "\n").replace('\r', "\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_line_endings() {
        assert_eq!(normalize_line_endings("a\r\nb\rc\n".into()), "a\nb\nc\n");
    }

    #[test]
    fn decodes_windows_1252_fallback() {
        let (s, e) = decode_text(&[0x63, 0x61, 0x66, 0xE9]).unwrap();
        assert_eq!(s, "café");
        assert_eq!(e, TextEncoding::Windows1252);
    }

    #[test]
    fn rejects_binary_nul_heavy_input() {
        assert!(decode_text(&[0, 1, 0, 2, 0, 3, 4, 5]).is_err());
    }

    #[test]
    fn rejects_malformed_utf16() {
        assert!(decode_text(&[0xFF, 0xFE, 0x61]).is_err());
    }

    #[test]
    fn document_becomes_dirty_only_after_a_real_change() {
        let mut d = EditorDocument::untitled(1);
        d.set_text(String::new());
        assert!(!d.dirty);
        d.set_text("x".into());
        assert!(d.dirty);
    }

    #[test]
    fn detects_untitled_rust_from_content() {
        let mut d = EditorDocument::untitled(1);
        d.set_text("use std::fs;\nfn main() {}\n".into());
        assert_eq!(d.language, "Rust");
    }

    #[test]
    fn known_extension_wins_over_content_heuristics() {
        assert_eq!(detect_language(Some(Path::new("x.py")), "fn main() {}"), "Python");
    }

    #[test]
    fn detects_python_shebang() {
        assert_eq!(detect_language(None, "#!/usr/bin/env python3\nprint('x')"), "Python");
    }
}
