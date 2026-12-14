// The on-screen transcript is separate from the messages sent to a provider.
use super::markdown::Formatting;
use std::{collections::VecDeque, ops::Range};

#[derive(Default)]
struct Turn {
    prompt: String,
    notes: String,
    expanded: bool,
    answer: String,
    tools: Vec<Range<usize>>,
    inline: bool,
    pending: String,
}

#[derive(Default)]
pub(super) struct Transcript {
    turns: Vec<Turn>,
    queued: VecDeque<String>,
    headers: Vec<(std::ops::Range<usize>, usize)>,
    pub format: Formatting,
    pub dirty: bool,
    pub displayed: String,
}

impl Turn {
    fn reasoning(&mut self, chunk: &str) -> bool {
        let first = self.notes.is_empty();
        self.notes.push_str(chunk);
        const LIMIT: usize = 32768;
        if self.notes.len() > LIMIT {
            let start = self
                .notes
                .ceil_char_boundary(self.notes.len() - LIMIT + 1024);
            self.notes
                .replace_range(..start, "… [earlier thinking trimmed]\n");
        }
        self.expanded || first
    }

    // A provider can split the opening or closing tag across any two deltas.
    fn delta(&mut self, chunk: &str) -> bool {
        let mut dirty = false;
        let mut incoming = std::mem::take(&mut self.pending);
        incoming.push_str(chunk);
        let mut rest = incoming.as_str();
        while !rest.is_empty() {
            let tag = if self.inline { "</think>" } else { "<think>" };
            let found = rest.find(tag);
            let stop = found.unwrap_or_else(|| {
                let keep = (1..tag.len())
                    .rev()
                    .find(|&n| rest.ends_with(&tag[..n]))
                    .unwrap_or(0);
                rest.len() - keep
            });
            if stop > 0 {
                if self.inline {
                    dirty |= self.reasoning(&rest[..stop]);
                } else {
                    self.answer.push_str(&rest[..stop]);
                    dirty = true;
                }
            }
            if found.is_none() {
                self.pending.push_str(&rest[stop..]);
                break;
            }
            self.inline = !self.inline;
            rest = &rest[stop + tag.len()..];
        }
        dirty
    }
}

impl Transcript {
    pub fn user(&mut self, prompt: &str, images: usize, queued: bool) {
        let text = if images == 0 {
            prompt.to_owned()
        } else {
            format!("[{images} image(s)] {prompt}")
        };
        if queued {
            self.queued.push_back(text);
        } else {
            self.turns.push(Turn {
                prompt: text,
                ..Default::default()
            });
            self.dirty = true;
        }
    }
    pub fn delivered(&mut self, count: usize) {
        self.finish_round();
        for _ in 0..count {
            if let Some(prompt) = self.queued.pop_front() {
                self.user(&prompt, 0, false);
            }
        }
    }
    pub fn finish_round(&mut self) {
        if let Some(t) = self.turns.last_mut() {
            let tail = std::mem::take(&mut t.pending);
            if t.inline {
                t.reasoning(&tail);
            } else {
                t.answer.push_str(&tail);
            }
            t.inline = false;
            self.dirty = true;
        }
    }
    pub fn finish(&mut self) {
        self.finish_round();
        self.queued.clear();
    }
    pub fn reasoning(&mut self, text: &str) {
        if let Some(t) = self.turns.last_mut() {
            self.dirty |= t.reasoning(text);
        }
    }
    pub fn delta(&mut self, text: &str) {
        if let Some(t) = self.turns.last_mut() {
            self.dirty |= t.delta(text);
        }
    }
    pub fn tool_started(&mut self, name: &str, args: &str) {
        self.finish_round();
        if let Some(t) = self.turns.last_mut() {
            let start = t.answer.len();
            t.answer.push_str(&format!("› {name}  {args}\n"));
            t.tools.push(start..t.answer.len());
        }
    }
    pub fn tool_finished(&mut self, result: &str) {
        if let Some(t) = self.turns.last_mut() {
            t.answer.push_str(result.trim_end());
            if let Some(tool) = t.tools.last_mut() {
                tool.end = t.answer.len();
            }
            self.dirty = true;
        }
    }
    pub fn append(&mut self, text: &str) {
        if let Some(t) = self.turns.last_mut() {
            t.answer.push_str(text);
            self.dirty = true;
        }
    }
    pub fn toggle(&mut self, offset: usize) {
        if let Some((_, i)) = self.headers.iter().find(|(r, _)| r.contains(&offset)) {
            self.turns[*i].expanded ^= true;
            self.dirty = true;
        }
    }
    pub fn render(&mut self, title: &str, busy: bool) -> String {
        self.headers.clear();
        self.format.spans.clear();
        self.format.links.clear();
        let mut out = String::new();
        for (i, t) in self.turns.iter().enumerate() {
            if i != 0 {
                out.push_str("\n\n");
            }
            out.push_str("[User]: ");
            out.push_str(&t.prompt);
            out.push_str("\n\n");
            let body = out.len();
            let active = busy && i + 1 == self.turns.len();
            if !t.notes.is_empty() {
                let arrow = if t.expanded { "▾" } else { "▸" };
                let suffix = if active && t.answer.is_empty() {
                    "…"
                } else {
                    ""
                };
                let header = format!("[{arrow} {title}{suffix}]");
                let start = out.chars().count();
                self.headers
                    .push((start..start + header.chars().count(), i));
                out.push_str(&header);
                out.push('\n');
                if t.expanded {
                    self.format.markdown(&mut out, t.notes.trim());
                    out.push('\n');
                }
                if !t.answer.is_empty() {
                    out.push('\n');
                }
            }
            if !t.answer.is_empty() {
                out.push_str("[AI]: ");
                let start = out.len();
                let mut cursor = 0;
                for tool in &t.tools {
                    let text = t.answer[cursor..tool.start].trim_matches(['\n', '\r']);
                    if !text.trim().is_empty() {
                        if out.len() > start {
                            out.push_str("\n\n");
                        }
                        self.format.markdown(&mut out, text);
                    }
                    if out.len() > start {
                        out.push_str("\n\n");
                    }
                    out.push_str(&t.answer[tool.clone()]);
                    cursor = tool.end;
                }
                let text = t.answer[cursor..].trim_matches(['\n', '\r']);
                if !text.is_empty() {
                    if out.len() > start {
                        out.push_str("\n\n");
                    }
                    self.format.markdown(&mut out, text);
                }
            } else if active && t.notes.is_empty() {
                out.push_str("[AI]: …");
            }
            self.format.references(&out, body);
        }
        if out.is_empty() {
            out.push_str("Agent ready.");
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn notes_can_be_opened_while_streaming() {
        let mut chat = Transcript::default();
        chat.user("Olá!", 0, false);
        chat.reasoning("one");
        let collapsed = chat.render("Thinking", true);
        assert_eq!(collapsed, "[User]: Olá!\n\n[▸ Thinking…]\n");
        chat.toggle(collapsed.find('▸').unwrap() - 1);
        chat.reasoning(" two");
        assert!(chat.render("Thinking", true).contains("one two"));
        chat.delta("Hello");
        assert!(chat.render("Thinking", true).ends_with("[AI]: Hello"));
        chat.delta(" world!");
        chat.finish();
        assert!(
            chat.render("Thinking", false)
                .ends_with("[AI]: Hello world!")
        );
    }
    #[test]
    fn inline_split_tags_and_followup() {
        let mut chat = Transcript::default();
        chat.user("a", 0, false);
        for part in ["<thi", "nk>note</th", "ink>\nHi"] {
            chat.delta(part);
        }
        chat.user("b", 0, true);
        chat.delivered(1);
        chat.delta("x <");
        chat.finish();
        assert_eq!(
            chat.render("Thinking", false),
            "[User]: a\n\n[▸ Thinking]\n\n[AI]: Hi\n\n[User]: b\n\n[AI]: x <"
        );
    }

    #[test]
    fn tool_pairs_have_one_blank_line_on_each_side() {
        let mut chat = Transcript::default();
        chat.user("Check", 0, false);
        chat.reasoning("Inspect the file.\n");
        let collapsed = chat.render("Thinking", true);
        chat.toggle(collapsed.find('▸').unwrap());
        chat.tool_started("read_file", "a.rs");
        chat.tool_finished("✓ read_file  done");
        chat.delta("\n");
        chat.delta("\nLooks good.\n");
        chat.tool_started("read_file", "b.rs");
        assert!(chat.render("Thinking", true).ends_with(
            "Inspect the file.\n\n[AI]: › read_file  a.rs\n✓ read_file  done\n\nLooks good.\n\n› read_file  b.rs\n"
        ));
    }

    #[test]
    fn formatted_references_use_rendered_byte_ranges() {
        let mut chat = Transcript::default();
        chat.user("Olá", 0, false);
        chat.delta("## Notes\n\n**See** `uri_launcher.rs:446` and [the guard](src/check.rs#L12).\n\n```rust\nlet x = a * b;\n```");
        let text = chat.render("Thinking", false);
        assert!(
            text.ends_with("Notes\n\nSee uri_launcher.rs:446 and the guard.\n\nlet x = a * b;")
        );
        for (label, target) in [
            ("uri_launcher.rs:446", "uri_launcher.rs:446"),
            ("the guard", "src/check.rs#L12"),
        ] {
            assert!(
                chat.format
                    .links
                    .iter()
                    .any(|(r, path)| &text[r.clone()] == label && path == target)
            );
        }
    }
}
