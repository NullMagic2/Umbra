//! Module: hex_toolkit.xml
//! Purpose: Parse XML arenas and streaming GTK rich-text markup.
//! Created: 2026-10-28
//! Architecture: Builder and recent-resource storage share XML arenas. Rich-text
//! arenas and streaming consumers share GMarkup events and ordered mixed content;
//! stream callers retain effects before errors. Namespaces resolve URI bindings; no external entity
//! resolution, filesystem access or executable processing instructions exist.
//! Streaming markup follows GLib2.84.4 gmarkup.c event/character rules (GLib
//! contributors, LGPL-2.1-or-later), independently implemented without bindings.

use std::collections::BTreeMap;

pub(crate) const MAX_XML_BYTES: usize = 1_048_576;
pub(crate) const MAX_XML_NODES: usize = 16_384;
pub(crate) const MAX_XML_DEPTH: usize = 128;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum XmlError {
    Limit(&'static str),
    Xml { offset: usize, reason: &'static str },
}

pub(crate) enum XmlContent {
    Text(std::ops::Range<usize>),
    Child(usize),
}

pub(crate) struct Node {
    pub(crate) name: String,
    pub(crate) attributes: BTreeMap<String, String>,
    pub(crate) text: String,
    pub(crate) children: Vec<usize>,
    pub(crate) content: Vec<XmlContent>,
}

fn xml_space(character: char) -> bool {
    matches!(character, ' ' | '\t' | '\n' | '\r')
}

fn xml_character(character: char) -> bool {
    matches!(character, '\t' | '\n' | '\r' | '\u{20}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..='\u{10ffff}')
}

impl Node {
    fn new(name: String, attributes: BTreeMap<String, String>) -> Self {
        Self {
            name,
            attributes,
            text: String::new(),
            children: Vec::new(),
            content: Vec::new(),
        }
    }
}

pub(crate) struct Xml {
    pub(crate) nodes: Vec<Node>,
    pub(crate) root: usize,
}

struct Parser<'a> {
    namespaces: bool,
    markup: bool,
    input: &'a str,
    cursor: usize,
    pub(crate) nodes: Vec<Node>,
}

impl Xml {
    pub(crate) fn parse(input: &str) -> Result<Self, XmlError> {
        Self::parse_mode(input, false)
    }

    // Rich text uses GMarkup lexical rules (ignored passthroughs, XML-1.1 numeric references);
    // text-event boundaries are kept so an accelerator marker cannot span a passthrough.
    pub(crate) fn parse_markup(input: &str) -> Result<Self, XmlError> {
        let mut parser = MarkupParser::new(input, MAX_XML_BYTES, MAX_XML_NODES, MAX_XML_DEPTH)?;
        let mut nodes: Vec<Node> = Vec::new();
        let mut stack: Vec<usize> = Vec::new();
        let mut root = None;
        while let Some(event) = parser.next_event()? {
            match event {
                MarkupEvent::Start { name, attributes } => {
                    let index = nodes.len();
                    if let Some(&parent) = stack.last() {
                        let parent: &mut Node = &mut nodes[parent];
                        parent.children.push(index);
                        parent.content.push(XmlContent::Child(index));
                    } else {
                        root = Some(index);
                    }
                    nodes.push(Node::new(name, attributes));
                    stack.push(index);
                }
                MarkupEvent::End(_) => {
                    stack.pop();
                }
                MarkupEvent::Text(text) => {
                    let node = &mut nodes[*stack.last().expect("markup text has a parent")];
                    let start = node.text.len();
                    node.text.push_str(&text);
                    node.content.push(XmlContent::Text(start..node.text.len()));
                }
            }
        }
        Ok(Self {
            nodes,
            root: root.expect("validated markup root"),
        })
    }

    pub(crate) fn parse_namespaced(input: &str) -> Result<Self, XmlError> {
        Self::parse_mode(input, true)
    }

    fn parse_mode(input: &str, namespaces: bool) -> Result<Self, XmlError> {
        if input.len() > MAX_XML_BYTES {
            return Err(XmlError::Limit("UI bytes"));
        }
        if input.chars().any(|character| !xml_character(character)) {
            return Err(XmlError::Xml {
                offset: 0,
                reason: "invalid XML character",
            });
        }
        let normalized = input
            .strip_prefix('\u{feff}')
            .unwrap_or(input)
            .replace("\r\n", "\n")
            .replace('\r', "\n");
        let mut parser = Parser {
            namespaces,
            markup: false,
            input: &normalized,
            cursor: 0,
            nodes: Vec::new(),
        };
        if parser.rest().starts_with("<?xml") {
            parser.declaration()?;
        }
        parser.misc()?;
        let root = parser.element(0)?;
        parser.misc()?;
        if !parser.rest().is_empty() {
            return Err(parser.error("trailing content or second root"));
        }
        Ok(Self {
            nodes: parser.nodes,
            root,
        })
    }
}

impl Parser<'_> {
    fn rest(&self) -> &str {
        &self.input[self.cursor..]
    }

    fn error(&self, reason: &'static str) -> XmlError {
        XmlError::Xml {
            offset: self.cursor,
            reason,
        }
    }

    fn spaces(&mut self) -> bool {
        let start = self.cursor;
        while self.rest().chars().next().is_some_and(xml_space) {
            self.cursor += 1;
        }
        self.cursor != start
    }

    fn expect(&mut self, text: &str) -> Result<(), XmlError> {
        if !self.rest().starts_with(text) {
            return Err(self.error("unexpected XML token"));
        }
        self.cursor += text.len();
        Ok(())
    }

    fn name(&mut self) -> Result<String, XmlError> {
        let start = self.cursor;
        let Some(first) = self.rest().bytes().next() else {
            return Err(self.error("missing XML name"));
        };
        if !(first.is_ascii_alphabetic() || first == b'_') {
            return Err(self.error("unsupported or invalid XML name"));
        }
        self.cursor += 1;
        while self.rest().bytes().next().is_some_and(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(byte, b'_' | b'-' | b'.')
                || self.namespaces && byte == b':'
        }) {
            self.cursor += 1;
        }
        let name = &self.input[start..self.cursor];
        if self.namespaces
            && (name.ends_with(':')
                || name.bytes().filter(|byte| *byte == b':').count() > 1
                || name.split_once(':').is_some_and(|(_, local)| {
                    !local
                        .bytes()
                        .next()
                        .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
                }))
        {
            return Err(self.error("invalid qualified XML name"));
        }
        Ok(name.to_owned())
    }

    fn quoted(&mut self) -> Result<String, XmlError> {
        let quote = self
            .rest()
            .chars()
            .next()
            .ok_or_else(|| self.error("missing attribute quote"))?;
        if quote != '\'' && quote != '"' {
            return Err(self.error("attribute value must be quoted"));
        }
        self.cursor += 1;
        let start = self.cursor;
        let end = self
            .rest()
            .find(quote)
            .ok_or_else(|| self.error("unterminated attribute"))?;
        if !self.markup && self.rest()[..end].contains('<') {
            return Err(self.error("raw less-than in attribute"));
        }
        self.cursor += end;
        let value = decode(&self.input[start..self.cursor], true, start, self.markup)?;
        self.cursor += 1;
        Ok(value)
    }

    fn attribute_list(&mut self, end: &str) -> Result<BTreeMap<String, String>, XmlError> {
        let mut values = BTreeMap::new();
        loop {
            let separated = self.spaces();
            if self.rest().starts_with(end) || self.rest().starts_with("/>") {
                return Ok(values);
            }
            if !separated && !self.markup {
                return Err(self.error("attribute needs whitespace"));
            }
            let name = self.name()?;
            self.spaces();
            self.expect("=")?;
            self.spaces();
            let value = self.quoted()?;
            if values.contains_key(&name) {
                return Err(self.error("duplicate attribute"));
            }
            values.insert(name, value);
        }
    }

    fn declaration(&mut self) -> Result<(), XmlError> {
        let start = self.cursor;
        self.expect("<?xml")?;
        if !self.spaces() || self.name()? != "version" {
            return Err(self.error("XML declaration starts with version"));
        }
        self.spaces();
        self.expect("=")?;
        self.spaces();
        if self.quoted()? != "1.0" {
            return Err(self.error("XML version must be 1.0"));
        }
        let mut encoding = false;
        let mut standalone = false;
        loop {
            let separated = self.spaces();
            if self.rest().starts_with("?>") {
                self.cursor += 2;
                break;
            }
            if !separated {
                return Err(self.error("declaration attribute needs whitespace"));
            }
            let name = self.name()?;
            self.spaces();
            self.expect("=")?;
            self.spaces();
            let value = self.quoted()?;
            match name.as_str() {
                "encoding" if !encoding && !standalone && value.eq_ignore_ascii_case("UTF-8") => {
                    encoding = true
                }
                "standalone" if !standalone && (value == "yes" || value == "no") => {
                    standalone = true
                }
                _ => return Err(self.error("unsupported XML declaration")),
            }
        }
        if self.input[start..self.cursor].contains('&') {
            return Err(self.error("character references in declaration"));
        }
        Ok(())
    }

    fn comment(&mut self) -> Result<(), XmlError> {
        self.expect("<!--")?;
        let end = self
            .rest()
            .find("-->")
            .ok_or_else(|| self.error("unterminated comment"))?;
        if self.rest()[..end].contains("--") || self.rest()[..end].ends_with('-') {
            return Err(self.error("invalid comment"));
        }
        self.cursor += end;
        self.expect("-->")
    }

    fn misc(&mut self) -> Result<(), XmlError> {
        loop {
            self.spaces();
            if self.rest().starts_with("<!--") {
                self.comment()?;
            } else {
                return Ok(());
            }
        }
    }

    fn element(&mut self, depth: usize) -> Result<usize, XmlError> {
        if depth == MAX_XML_DEPTH {
            return Err(XmlError::Limit("XML depth"));
        }
        if self.nodes.len() == MAX_XML_NODES {
            return Err(XmlError::Limit("XML nodes"));
        }
        self.expect("<")?;
        let name = self.name()?;
        let attributes = self.attribute_list(">")?;
        let index = self.nodes.len();
        self.nodes.push(Node::new(name, attributes));
        if self.rest().starts_with("/>") {
            self.cursor += 2;
            return Ok(index);
        }
        self.expect(">")?;
        loop {
            if self.rest().is_empty() {
                return Err(self.error("unterminated element"));
            }
            if self.rest().starts_with("</") {
                self.cursor += 2;
                let closing = self.name()?;
                self.spaces();
                self.expect(">")?;
                if closing != self.nodes[index].name {
                    return Err(self.error("mismatched closing name"));
                }
                return Ok(index);
            } else if self.rest().starts_with("<!--") {
                self.comment()?;
            } else if self.rest().starts_with("<![CDATA[") {
                self.cursor += "<![CDATA[".len();
                let end = self
                    .rest()
                    .find("]]>")
                    .ok_or_else(|| self.error("unterminated CDATA"))?;
                let content = self.rest()[..end].to_owned();
                self.cursor += end + "]]>".len();
                self.append(index, &content);
            } else if self.rest().starts_with('<') {
                let child = self.element(depth + 1)?;
                self.nodes[index].children.push(child);
                self.nodes[index].content.push(XmlContent::Child(child));
            } else {
                let start = self.cursor;
                let end = self.rest().find('<').unwrap_or(self.rest().len());
                if self.rest()[..end].contains("]]>") {
                    return Err(self.error("CDATA terminator in text"));
                }
                self.cursor += end;
                let content = decode(&self.input[start..self.cursor], false, start, false)?;
                self.append(index, &content);
            }
        }
    }

    fn append(&mut self, index: usize, value: &str) {
        let node = &mut self.nodes[index];
        let start = node.text.len();
        node.text.push_str(value);
        let end = node.text.len();
        if let Some(XmlContent::Text(previous)) = node.content.last_mut() {
            if previous.end == start {
                previous.end = end;
                return;
            }
        }
        node.content.push(XmlContent::Text(start..end));
    }
}

fn decode(input: &str, attribute: bool, offset: usize, markup: bool) -> Result<String, XmlError> {
    let mut output = String::with_capacity(input.len());
    let mut cursor = 0;
    while cursor < input.len() {
        let character = input[cursor..].chars().next().expect("UTF-8 boundary");
        let decoded = if character == '&' {
            let tail = &input[cursor + 1..];
            let length = tail.find(';').ok_or(XmlError::Xml {
                offset: offset + cursor,
                reason: "unterminated entity",
            })?;
            let entity = &tail[..length];
            cursor += length + 2;
            match entity {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                _ => {
                    let numeric = entity.strip_prefix('#').and_then(|number| {
                        let (radix, mut digits) = number
                            .strip_prefix('x')
                            .map_or((10, number), |hex| (16, hex));
                        let mut negative = false;
                        if markup {
                            digits = digits.trim_start_matches(|character: char| {
                                matches!(character, ' ' | '\t'..='\r')
                            });
                            if let Some(rest) = digits.strip_prefix('-') {
                                negative = true;
                                digits = rest;
                            } else {
                                digits = digits.strip_prefix('+').unwrap_or(digits);
                            }
                            if radix == 16 {
                                digits = digits
                                    .strip_prefix("0x")
                                    .or_else(|| digits.strip_prefix("0X"))
                                    .unwrap_or(digits);
                            }
                        }
                        if digits.is_empty()
                            || !digits.bytes().all(|byte| char::from(byte).is_digit(radix))
                        {
                            return None;
                        }
                        if markup {
                            // GMarkup's LP64 strtoul reference admits a leading sign;
                            // negative magnitudes wrap only after a nonoverflowing scan.
                            let magnitude = u64::from_str_radix(digits, radix).ok()?;
                            let value = if negative {
                                magnitude.wrapping_neg()
                            } else {
                                magnitude
                            };
                            u32::try_from(value).ok()
                        } else {
                            u32::from_str_radix(digits, radix).ok()
                        }
                    });
                    numeric
                        .and_then(char::from_u32)
                        .filter(|character| {
                            xml_character(*character)
                                || markup && matches!(*character, '\u{1}'..='\u{1f}')
                        })
                        .ok_or(XmlError::Xml {
                            offset: offset + cursor,
                            reason: "unknown entity or invalid character reference",
                        })?
                }
            }
        } else {
            if character == '\0' {
                return Err(XmlError::Xml {
                    offset: offset + cursor,
                    reason: "NUL in markup",
                });
            }
            cursor += character.len_utf8();
            if character == '\r' && input.as_bytes().get(cursor) == Some(&b'\n') {
                cursor += 1;
            }
            if attribute && xml_space(character) {
                ' '
            } else if character == '\r' {
                '\n'
            } else {
                character
            }
        };
        output.push(decoded);
    }
    Ok(output)
}

pub(crate) enum MarkupEvent {
    Start {
        name: String,
        attributes: BTreeMap<String, String>,
    },
    End(String),
    Text(String),
}

// Follows GMarkup XML-1.1 character references and attribute/newline normalization; passthroughs
// including CDATA are ignored. An explicit stack keeps deep nesting off the call stack.
pub(crate) struct MarkupParser<'a> {
    parser: Parser<'a>,
    stack: Vec<String>,
    pending_end: bool,
    seen_root: bool,
    nodes: usize,
    maximum_nodes: usize,
    maximum_depth: usize,
}

impl<'a> MarkupParser<'a> {
    pub(crate) fn new(
        input: &'a str,
        maximum_bytes: usize,
        maximum_nodes: usize,
        maximum_depth: usize,
    ) -> Result<Self, XmlError> {
        if input.len() > maximum_bytes {
            return Err(XmlError::Limit("markup bytes"));
        }
        Ok(Self {
            parser: Parser {
                namespaces: false,
                markup: true,
                input: input.strip_prefix('\u{feff}').unwrap_or(input),
                cursor: 0,
                nodes: Vec::new(),
            },
            stack: Vec::new(),
            pending_end: false,
            seen_root: false,
            nodes: 0,
            maximum_nodes,
            maximum_depth,
        })
    }

    pub(crate) fn next_event(&mut self) -> Result<Option<MarkupEvent>, XmlError> {
        if self.pending_end {
            self.pending_end = false;
            return Ok(Some(MarkupEvent::End(
                self.stack.pop().expect("self-closing element"),
            )));
        }
        loop {
            if self.parser.rest().is_empty() {
                return if !self.stack.is_empty() || !self.seen_root {
                    Err(self.parser.error("missing or unterminated markup root"))
                } else {
                    Ok(None)
                };
            }
            if self.stack.is_empty() {
                self.parser.spaces();
                if self.parser.rest().is_empty() {
                    continue;
                }
            }
            if self.passthrough()? {
                continue;
            }
            if self.parser.rest().starts_with("</") {
                self.parser.cursor += 2;
                let name = self.parser.name()?;
                self.parser.spaces();
                self.parser.expect(">")?;
                if self.stack.last() != Some(&name) {
                    return Err(self.parser.error("mismatched closing name"));
                }
                self.stack.pop();
                return Ok(Some(MarkupEvent::End(name)));
            }
            if self.parser.rest().starts_with('<') {
                if self.stack.len() == self.maximum_depth {
                    return Err(XmlError::Limit("markup depth"));
                }
                if self.nodes == self.maximum_nodes {
                    return Err(XmlError::Limit("markup nodes"));
                }
                if self.stack.is_empty() && self.seen_root {
                    return Err(self.parser.error("second markup root"));
                }
                self.parser.cursor += 1;
                let name = self.parser.name()?;
                let attributes = self.parser.attribute_list(">")?;
                self.pending_end = self.parser.rest().starts_with("/>");
                self.parser
                    .expect(if self.pending_end { "/>" } else { ">" })?;
                self.stack.push(name.clone());
                self.seen_root = true;
                self.nodes += 1;
                return Ok(Some(MarkupEvent::Start { name, attributes }));
            }
            if self.stack.is_empty() {
                return Err(self.parser.error("text outside markup root"));
            }
            let start = self.parser.cursor;
            let length = self
                .parser
                .rest()
                .find('<')
                .unwrap_or(self.parser.rest().len());
            self.parser.cursor += length;
            let text = decode(
                &self.parser.input[start..self.parser.cursor],
                false,
                start,
                true,
            )?;
            return Ok(Some(MarkupEvent::Text(text)));
        }
    }

    fn passthrough(&mut self) -> Result<bool, XmlError> {
        let delimiter = if self.parser.rest().starts_with("<!--") {
            Some(("<!--", "-->"))
        } else if self.parser.rest().starts_with("<?") {
            Some(("<?", "?>"))
        } else if self.parser.rest().starts_with("<![CDATA[") {
            Some(("<![CDATA[", "]]>"))
        } else {
            None
        };
        if let Some((opening, closing)) = delimiter {
            self.parser.cursor += opening.len();
            let end = self
                .parser
                .rest()
                .find(closing)
                .ok_or_else(|| self.parser.error("unterminated markup passthrough"))?;
            if self.parser.rest()[..end].contains('\0') {
                return Err(self.parser.error("NUL in markup passthrough"));
            }
            self.parser.cursor += end + closing.len();
            return Ok(true);
        }
        if !self.parser.rest().starts_with("<!DOCTYPE") {
            return Ok(false);
        }
        self.parser.cursor += "<!DOCTYPE".len();
        let mut balance = 1usize;
        while let Some(character) = self.parser.rest().chars().next() {
            if character == '\0' {
                return Err(self.parser.error("NUL in markup declaration"));
            }
            self.parser.cursor += character.len_utf8();
            match character {
                '<' => balance += 1,
                '>' => {
                    balance -= 1;
                    if balance == 0 {
                        return Ok(true);
                    }
                }
                _ => {}
            }
        }
        Err(self.parser.error("unterminated markup declaration"))
    }
}
