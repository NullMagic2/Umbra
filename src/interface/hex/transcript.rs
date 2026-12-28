// The on-screen transcript is separate from the messages sent to a provider.
use super::markdown::Formatting;
use crate::i18n::{UiLanguage, tr};
use std::ops::Range;

struct ToolBlock {
    range: Range<usize>,
    calls: usize,
    collapsed: bool,
    failed: bool,
}

enum Section {
    Thinking,
    Tools(usize),
}

#[derive(Default)]
struct Turn {
    prompt: String,
    notes: String,
    expanded: bool,
    answer: String,
    tools: Vec<ToolBlock>,
    inline: bool,
    pending: String,
}

#[derive(Default)]
pub(super) struct Transcript {
    turns: Vec<Turn>,
    headers: Vec<(Range<usize>, usize, Section)>,
    pub preserve_scroll: bool,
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
    pub fn user(&mut self, prompt: &str, images: usize) {
        let text = if images == 0 {
            prompt.to_owned()
        } else {
            format!("[{images} image(s)] {prompt}")
        };
        self.turns.push(Turn {
            prompt: text,
            ..Default::default()
        });
        self.dirty = true;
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
            // Keep consecutive calls together without moving them past the reply.
            if let Some(block) = t.tools.last_mut()
                && t.answer[block.range.end..].trim().is_empty()
            {
                t.answer.truncate(block.range.end);
                t.answer.push_str("\n\n");
                block.calls += 1;
            } else {
                t.tools.push(ToolBlock {
                    range: start..start,
                    calls: 1,
                    collapsed: true,
                    failed: false,
                });
            }
            t.answer.push_str(&format!("› {name}  {args}\n"));
            t.tools.last_mut().unwrap().range.end = t.answer.len();
        }
    }
    pub fn tool_finished(&mut self, result: &str, ok: bool) {
        if let Some(t) = self.turns.last_mut() {
            t.answer.push_str(result.trim_end());
            if let Some(tool) = t.tools.last_mut() {
                tool.range.end = t.answer.len();
                self.dirty |= !tool.collapsed || (!ok && !tool.failed);
                tool.failed |= !ok;
            } else {
                self.dirty = true;
            }
        }
    }
    pub fn append(&mut self, text: &str) {
        if let Some(t) = self.turns.last_mut() {
            t.answer.push_str(text);
            self.dirty = true;
        }
    }
    pub fn toggle(&mut self, byte: usize) {
        if let Some((_, i, section)) = self.headers.iter().find(|(r, ..)| r.contains(&byte)) {
            let turn = &mut self.turns[*i];
            match *section {
                Section::Thinking => turn.expanded ^= true,
                Section::Tools(index) => turn.tools[index].collapsed ^= true,
            }
            self.preserve_scroll = true;
            self.dirty = true;
        }
    }

    pub fn toggle_thinking(&mut self) {
        let expand = !self.turns.iter().any(|t| t.expanded);
        for turn in self.turns.iter_mut().filter(|t| !t.notes.is_empty()) {
            turn.expanded = expand;
            self.dirty = true;
        }
    }

    pub fn render(&mut self, lang: UiLanguage, busy: bool) -> String {
        let title = tr(lang, "agent.thinking");
        let tools = tr(lang, "menu.tools").trim_start_matches('&');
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
                let start = out.len();
                out.push_str(&header);
                self.headers.push((start..out.len(), i, Section::Thinking));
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
                for (index, tool) in t.tools.iter().enumerate() {
                    let text = t.answer[cursor..tool.range.start].trim_matches(['\n', '\r']);
                    if !text.trim().is_empty() {
                        if out.len() > start {
                            out.push_str("\n\n");
                        }
                        self.format.markdown(&mut out, text);
                    }
                    if out.len() > start {
                        out.push_str("\n\n");
                    }
                    let header = out.len();
                    let arrow = if tool.collapsed { "▸" } else { "▾" };
                    let warning = if tool.failed { " !" } else { "" };
                    out.push_str(&format!("[{arrow} {tools} · {}{warning}]", tool.calls));
                    self.headers
                        .push((header..out.len(), i, Section::Tools(index)));
                    if !tool.collapsed {
                        out.push('\n');
                        out.push_str(&t.answer[tool.range.clone()]);
                    }
                    cursor = tool.range.end;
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
        chat.user("Olá!", 0);
        chat.reasoning("one");
        let collapsed = chat.render(UiLanguage::English, true);
        assert_eq!(collapsed, "[User]: Olá!\n\n[▸ Thinking…]\n");
        chat.toggle(collapsed.find('▸').unwrap());
        chat.reasoning(" two");
        assert!(chat.render(UiLanguage::English, true).contains("one two"));
        chat.delta("Hello");
        assert!(
            chat.render(UiLanguage::English, true)
                .ends_with("[AI]: Hello")
        );
        chat.delta(" world!");
        chat.finish();
        assert!(
            chat.render(UiLanguage::English, false)
                .ends_with("[AI]: Hello world!")
        );
    }
    #[test]
    fn inline_split_tags_and_followup() {
        let mut chat = Transcript::default();
        chat.user("a", 0);
        for part in ["<thi", "nk>note</th", "ink>\nHi"] {
            chat.delta(part);
        }
        chat.finish();
        chat.user("b", 0);
        chat.delta("x <");
        chat.finish();
        assert_eq!(
            chat.render(UiLanguage::English, false),
            "[User]: a\n\n[▸ Thinking]\n\n[AI]: Hi\n\n[User]: b\n\n[AI]: x <"
        );
    }

    #[test]
    fn tool_pairs_have_one_blank_line_on_each_side() {
        let mut chat = Transcript::default();
        chat.user("Check", 0);
        chat.reasoning("Inspect the file.\n");
        let collapsed = chat.render(UiLanguage::English, true);
        chat.toggle(collapsed.find('▸').unwrap());
        chat.tool_started("read_file", "a.rs");
        chat.tool_finished("✓ read_file  done", true);
        chat.delta("\n");
        chat.delta("\nLooks good.\n");
        chat.tool_started("read_file", "b.rs");
        let text = chat.render(UiLanguage::English, true);
        assert!(text.ends_with("[AI]: [▸ Tools · 1]\n\nLooks good.\n\n[▸ Tools · 1]"));
        chat.toggle(text.find("Tools").unwrap());
        chat.toggle(text.rfind("Tools").unwrap());
        assert!(chat.render(UiLanguage::English, true).ends_with(
            "Inspect the file.\n\n[AI]: [▾ Tools · 1]\n› read_file  a.rs\n✓ read_file  done\n\nLooks good.\n\n[▾ Tools · 1]\n› read_file  b.rs\n"
        ));
    }

    #[test]
    fn folded_tools_survive_streaming_and_thinking_toggles() {
        let mut chat = Transcript::default();
        chat.user("Olá", 0);
        chat.reasoning("first thought");
        chat.tool_started("read_file", "one.rs");
        let text = chat.render(UiLanguage::English, true);
        assert!(text.ends_with("[▸ Tools · 1]"));
        assert!(!text.contains("one.rs"));
        chat.tool_finished("✓ read_file", true);
        chat.tool_started("check", "two.rs");
        chat.tool_finished("! check", false);
        chat.delta("Review this.");
        chat.tool_started("test", "three.rs");
        let text = chat.render(UiLanguage::English, true);
        chat.toggle(text.rfind("Tools").unwrap());
        chat.tool_finished("✓ test", true);
        chat.user("Next", 0);
        chat.reasoning("second thought");
        chat.toggle_thinking();
        let text = chat.render(UiLanguage::English, true);
        assert!(text.contains("first thought") && text.contains("second thought"));
        assert!(text.contains("[▸ Tools · 2 !]\n\nReview this.\n\n[▾ Tools · 1]"));
        assert!(!text.contains("one.rs") && text.contains("three.rs"));
        chat.toggle(text.find("Tools").unwrap());
        chat.toggle_thinking();
        let text = chat.render(UiLanguage::English, false);
        assert!(!text.contains("thought"));
        assert!(text.contains("one.rs\n✓ read_file\n\n› check  two.rs"));
    }

    #[test]
    fn formatted_references_use_rendered_byte_ranges() {
        let mut chat = Transcript::default();
        chat.user("Olá", 0);
        chat.delta("## Notes\n\n**See** `uri_launcher.rs:446` and [the guard](src/check.rs#L12).\n\n```rust\nlet x = a * b;\n```");
        let text = chat.render(UiLanguage::English, false);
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
