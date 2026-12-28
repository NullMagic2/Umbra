use super::*;
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use std::{ops::Range, sync::LazyLock};

#[derive(Default)]
pub(super) struct Formatting {
    pub spans: Vec<(Range<usize>, &'static str)>,
    pub links: Vec<(Range<usize>, String)>,
}

pub(super) fn init(view: &TextView) -> Result {
    use tk::TextTagProperties;
    let buf = view.get_buffer();
    for (name, color) in [
        ("heading", "#9dd9ff"),
        ("em", "#f2c98a"),
        ("code", "#b2dfab"),
        ("reference", "#85c7ff"),
        ("quote", "#a6b2c1"),
        ("bold", ""),
        ("strike", ""),
    ] {
        let mut props = TextTagProperties::default();
        if !color.is_empty() {
            let rgba = tk::color::GdkRgba::parse(color)?;
            props.foreground = Some(tk::color::ProfiledColor::new(
                [rgba.red, rgba.green, rgba.blue],
                rgba.alpha,
                tk::color::RgbProfile::Srgb,
            )?);
        }
        match name {
            "bold" | "heading" => props.font_weight = Some(700),
            "reference" => props.underline = Some(true),
            "strike" => props.strikethrough = Some(true),
            _ => {}
        }
        buf.create_tag(Some(name), props)?;
    }
    Ok(())
}

impl Formatting {
    pub fn update(
        &self,
        buf: &tk::TextBuffer,
        displayed: &str,
        text: &str,
        previous: &[(Range<usize>, &'static str)],
    ) -> Result {
        // Streaming usually adds a suffix. A completed Markdown span can
        // also restyle earlier text, even when the visible text is unchanged.
        if !displayed.is_empty()
            && let Some(tail) = text.strip_prefix(displayed)
            && let Some(added) = self.spans.strip_prefix(previous)
            && added.iter().all(|(range, _)| range.start >= displayed.len())
        {
            if !tail.is_empty() {
                buf.insert(buf.end_iter(), tail)?;
            }
            for (range, style) in added {
                buf.apply_tag_by_name(style, buf.iter_at_byte(range.start)?, buf.iter_at_byte(range.end)?)?;
            }
            return Ok(());
        }

        update_buffer(buf, text)?;
        let image = buf.snapshot();
        let mut ranges = Vec::with_capacity(self.spans.len());
        for (range, style) in &self.spans {
            if !range.is_empty() {
                ranges.push(tk::TextTagRange {
                    tag: buf.tag_table().lookup(style).ok_or("Missing transcript style")?,
                    range: tk::TextSelection {
                        start: image.iter_at_byte(range.start)?.offset(),
                        end: image.iter_at_byte(range.end)?.offset(),
                    },
                });
            }
        }
        buf.set_tag_ranges(ranges)?;
        Ok(())
    }

    // Keep file references clickable even when the model omitted Markdown link syntax.
    pub fn references(&mut self, text: &str, start: usize) {
        static FILE: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(r"(?u)[\w./-]+\.[a-zA-Z][a-zA-Z0-9]{0,11}(?:(?::L?|#L)\d+)?\b")
                .unwrap()
        });
        let explicit = self.links.len();
        for m in FILE.find_iter(&text[start..]) {
            let range = start + m.start()..start + m.end();
            if !self.links[..explicit]
                .iter()
                .rev()
                .take_while(|(r, _)| r.start >= start)
                .any(|(r, _)| r.contains(&range.start))
            {
                self.links.push((range.clone(), m.as_str().to_owned()));
                self.spans.push((range, "reference"));
            }
        }
    }

    pub fn markdown(&mut self, out: &mut String, source: &str) {
        let mut stack = Vec::new();
        let mut lists = Vec::new();
        let mut table_row = false;
        let options =
            Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS | Options::ENABLE_TABLES;
        for event in Parser::new_ext(source, options) {
            match event {
                Event::Start(tag) => {
                    match &tag {
                        Tag::List(n) => lists.push(*n),
                        Tag::Item => {
                            out.push_str(&"  ".repeat(lists.len().saturating_sub(1)));
                            if let Some(Some(n)) = lists.last_mut() {
                                out.push_str(&format!("{n}. "));
                                *n += 1;
                            } else {
                                out.push_str("• ");
                            }
                        }
                        Tag::BlockQuote(_) => out.push_str("│ "),
                        Tag::TableCell => {
                            if table_row {
                                out.push_str("  │  ");
                            }
                            table_row = true;
                        }
                        _ => {}
                    }
                    stack.push((tag, out.len()));
                }
                Event::End(end) => {
                    let Some((tag, start)) = stack.pop() else {
                        continue;
                    };
                    let range = start..out.len();
                    let style = match tag {
                        Tag::Heading { .. } => Some("heading"),
                        Tag::Strong | Tag::TableHead => Some("bold"),
                        Tag::Emphasis => Some("em"),
                        Tag::Strikethrough => Some("strike"),
                        Tag::BlockQuote(_) => Some("quote"),
                        Tag::CodeBlock(_) => Some("code"),
                        Tag::Link { dest_url, .. }
                            if !dest_url.contains("://") || dest_url.starts_with("file://") =>
                        {
                            self.links.push((
                                range.clone(),
                                dest_url.trim_start_matches("file://").to_owned(),
                            ));
                            Some("reference")
                        }
                        Tag::Link { dest_url, .. } => {
                            if &out[range.clone()] != dest_url.as_ref() {
                                out.push_str(&format!(" ({dest_url})"));
                            }
                            None
                        }
                        _ => None,
                    };
                    if let Some(style) = style {
                        self.spans.push((range, style));
                    }
                    match end {
                        TagEnd::List(_) => {
                            lists.pop();
                            if lists.is_empty() {
                                out.push('\n');
                            }
                        }
                        TagEnd::Item => {
                            if !out.ends_with('\n') {
                                out.push('\n');
                            }
                        }
                        TagEnd::Paragraph | TagEnd::Heading(_) => {
                            out.push_str(if lists.is_empty() { "\n\n" } else { "\n" })
                        }
                        TagEnd::TableHead | TagEnd::TableRow => {
                            out.push('\n');
                            table_row = false;
                        }
                        TagEnd::CodeBlock | TagEnd::Table => out.push('\n'),
                        _ => {}
                    }
                }
                Event::Code(code) => {
                    let start = out.len();
                    out.push_str(&code);
                    self.spans.push((start..out.len(), "code"));
                }
                Event::Text(text) | Event::InlineHtml(text) | Event::Html(text) => {
                    out.push_str(&text)
                }
                Event::SoftBreak | Event::HardBreak => out.push('\n'),
                Event::Rule => out.push_str("────────────\n"),
                Event::TaskListMarker(checked) => {
                    out.push_str(if checked { "☑ " } else { "☐ " })
                }
                _ => {}
            }
        }
        out.truncate(out.trim_end_matches('\n').len());
        // A fenced block can include its final line break in the styled range.
        for (range, _) in self.spans.iter_mut().rev() {
            if range.end <= out.len() {
                break;
            }
            range.end = out.len();
        }
    }
}

#[test]
fn streamed_styles_can_change_without_replacing_text() -> Result {
    let view = TextView::new()?;
    init(&view)?;
    let buf = view.get_buffer();
    let mut format = Formatting::default();
    format.update(&buf, "", "α", &[])?;
    format.spans.push((3..6, "bold"));
    format.update(&buf, "α", "α xyz", &[])?;
    let image = buf.snapshot();
    assert_eq!(image.tag_intervals().len(), 1);
    let previous = std::mem::take(&mut format.spans);
    format.update(&buf, "α xyz", "α xyz", &previous)?;
    assert_eq!(image.text_generation(), buf.snapshot().text_generation());
    assert!(buf.snapshot().tag_intervals().is_empty());
    Ok(())
}
