use crate::settings::IndentMode;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditResult {
    pub text: String,
    pub selection: Selection,
}

pub fn indent_unit(mode: &IndentMode) -> &'static str {
    const SPACES: &str = "                ";
    match mode {
        IndentMode::Disabled => "",
        IndentMode::Tabs => "\t",
        IndentMode::Spaces(n) => &SPACES[..(*n as usize).min(SPACES.len())],
    }
}

pub fn smart_newline(text: &str, caret: usize, mode: &IndentMode, language: &str) -> EditResult {
    let caret = caret.min(text.len());
    let line_start = text[..caret].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let before = &text[line_start..caret];
    let base: String = before.chars().take_while(|c| *c == ' ' || *c == '\t').collect();
    let trimmed = before.trim_end();
    let opens_block = match language {
        "Python" => trimmed.ends_with(':'),
        "Rust" | "C" | "C++" | "Java" | "C#" | "JavaScript" | "TypeScript" => trimmed.ends_with('{'),
        "Pascal" => trimmed.to_ascii_lowercase().ends_with("begin"),
        _ => false,
    };

    let mut insertion = String::from("\n");
    insertion.push_str(&base);
    if opens_block {
        insertion.push_str(indent_unit(mode));
    }
    replace_range(text, Selection { start: caret, end: caret }, &insertion, insertion.len())
}

pub fn tab(text: &str, selection: Selection, mode: &IndentMode, unindent: bool) -> EditResult {
    let unit = indent_unit(mode);
    if unit.is_empty() {
        return EditResult { text: text.to_owned(), selection };
    }
    if selection.start == selection.end && !unindent {
        return replace_range(text, selection, unit, unit.len());
    }

    let start = text[..selection.start.min(text.len())].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let end = selection.end.min(text.len());
    let block_end = text[end..].find('\n').map(|i| end + i).unwrap_or(text.len());
    let block = &text[start..block_end];

    let changed = block
        .lines()
        .map(|line| {
            if unindent {
                if let Some(rest) = line.strip_prefix('\t') {
                    rest.to_owned()
                } else if let Some(rest) = line.strip_prefix(unit) {
                    rest.to_owned()
                } else {
                    let remove = line.as_bytes().iter().take(unit.len()).take_while(|b| **b == b' ').count();
                    line[remove..].to_owned()
                }
            } else {
                format!("{unit}{line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");

    let mut out = String::with_capacity(text.len() + changed.len());
    out.push_str(&text[..start]);
    out.push_str(&changed);
    out.push_str(&text[block_end..]);
    let delta = changed.len() as isize - block.len() as isize;
    let new_end = ((block_end as isize) + delta).max(start as isize) as usize;
    EditResult { text: out, selection: Selection { start, end: new_end } }
}

pub fn line_col(text: &str, byte_offset: usize) -> (usize, usize) {
    let offset = byte_offset.min(text.len());
    let before = &text[..offset];
    let line = before.bytes().filter(|b| *b == b'\n').count() + 1;
    let line_start = before.rfind('\n').map(|i| i + 1).unwrap_or(0);
    let column = text[line_start..offset].chars().count() + 1;
    (line, column)
}

pub fn offset_for_line(text: &str, target_line: usize) -> usize {
    if target_line <= 1 {
        return 0;
    }
    let mut line = 1;
    for (i, c) in text.char_indices() {
        if c == '\n' {
            line += 1;
            if line == target_line {
                return i + 1;
            }
        }
    }
    text.len()
}

pub fn unified_diff(original: &str, replacement: &str) -> String {
    similar::TextDiff::from_lines(original, replacement)
        .unified_diff()
        .header("selection", "proposed")
        .to_string()
}

fn replace_range(text: &str, selection: Selection, insertion: &str, caret_advance: usize) -> EditResult {
    let start = selection.start.min(text.len());
    let end = selection.end.min(text.len()).max(start);
    let mut out = String::with_capacity(text.len() + insertion.len());
    out.push_str(&text[..start]);
    out.push_str(insertion);
    out.push_str(&text[end..]);
    let caret = start + caret_advance;
    EditResult { text: out, selection: Selection { start: caret, end: caret } }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newline_inherits_and_adds_block_indent() {
        let r = smart_newline("    if yes:", 11, &IndentMode::Spaces(4), "Python");
        assert!(r.text.ends_with("\n        "));
    }

    #[test]
    fn indent_unit_honors_arbitrary_space_counts() {
        assert_eq!(indent_unit(&IndentMode::Spaces(1)), " ");
        assert_eq!(indent_unit(&IndentMode::Spaces(6)), "      ");
    }

    #[test]
    fn line_column_is_one_based() {
        assert_eq!(line_col("a\nβx", 4), (2, 2));
    }

    #[test]
    fn shift_tab_removes_only_one_indent_level() {
        let r = tab("    one\n  two", Selection { start: 0, end: 13 }, &IndentMode::Spaces(4), true);
        assert_eq!(r.text, "one\ntwo");
    }
}

pub fn splice_lines(text: &str, start: usize, end: usize, code: &str) -> Result<String, String> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let n = lines.len();
    if start == 0 || start > n + 1 {
        return Err(format!("start_line {start} is outside the file (it has {n} lines)."));
    }
    if end < start - 1 || end > n {
        return Err(format!("end_line {end} is invalid for start_line {start} (the file has {n} lines)."));
    }
    let mut out: String = lines[..start - 1].concat();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(code);
    let rest = lines[end.max(start - 1)..].concat();
    if (!rest.is_empty() || (end >= start && text.ends_with('\n'))) && !code.is_empty() && !code.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&rest);
    Ok(out)
}

#[cfg(test)]
mod splice_tests {
    use super::splice_lines;

    #[test]
    fn replaces_inserts_and_appends() {
        let t = "a\nb\nc\n";
        assert_eq!(splice_lines(t, 2, 2, "B").unwrap(), "a\nB\nc\n");
        assert_eq!(splice_lines(t, 2, 3, "X\nY\nZ\n").unwrap(), "a\nX\nY\nZ\n");
        assert_eq!(splice_lines(t, 2, 1, "new").unwrap(), "a\nnew\nb\nc\n");
        assert_eq!(splice_lines(t, 4, 3, "d").unwrap(), "a\nb\nc\nd");
        assert_eq!(splice_lines("a\nb", 3, 2, "c").unwrap(), "a\nb\nc");
        assert_eq!(splice_lines(t, 2, 2, "").unwrap(), "a\nc\n");
        assert_eq!(splice_lines(t, 1, 3, "").unwrap(), "");
        assert!(splice_lines(t, 6, 6, "x").is_err());
        assert!(splice_lines(t, 2, 0, "x").is_err());
    }
}
