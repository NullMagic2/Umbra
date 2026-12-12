//! Module: hex_toolkit::emoji_completion
//! Purpose: Own the Entry emoji completion popover behind enable-emoji-completion.
//! Created: 2026-11-12
//! Architecture: Entry owns one completion while the property is set; the completion keeps a
//! weak Entry, follows its changed, key-press and focus-out signals and fills a non-modal
//! Popover with ListBox rows (emoji, Stack of name and skin-tone FlowBox). Emoji data is the
//! locale gresource from the data dirs (GVDB and GVariant read here) or the builtin English table.
//! Reference: GTK3.24.52 gtkemojicompletion.c and get_emoji_data, GTK authors,
//! LGPL-2.0-or-later. Independently translated into safe Rust; no upstream C is retained.

mod emoji_data;

use crate::entry::{Entry, EntryError, WeakEntry};
use crate::flow_box::{FlowBox, FlowBoxChild, FlowBoxError};
use crate::gesture::GestureLongPress;
use crate::list_box::{ListBox, ListBoxError, ListBoxRow};
use crate::list_selection::ListSelectionMode;
use crate::popover::{Popover, PopoverError};
use crate::signal::HandlerId;
use crate::stack::{Stack, StackError, StackTransitionType};
use crate::text_attributes::{TextAttributeError, TextTagStyle, TextTagValue};
use crate::widget::{
    Label, LabelAttribute, LabelAttributes, WidgetError, WidgetEventKind, WidgetState,
    WidgetStateFlags,
};
use crate::widget_box::{WidgetBox, WidgetBoxError};
use crate::widget_object::OwnedWidget;
use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::path::PathBuf;
use std::rc::{Rc, Weak};

/// Rows shown at once; Tab pages through further matches.
pub const EMOJI_COMPLETION_MAX_ROWS: usize = 5;

const FIRST_SKIN_TONE_MODIFIER: u32 = 0x1f3fb;
const LAST_SKIN_TONE_MODIFIER: u32 = 0x1f3ff;
const SKIN_TONE_VARIATIONS: u32 = LAST_SKIN_TONE_MODIFIER - FIRST_SKIN_TONE_MODIFIER + 1;
const SKIN_TONE_SLOT: u32 = 0;
const PANGO_SCALE_X_LARGE: f64 = 1.2 * 1.2;
const COMPLETION_STYLE_CLASS: &str = "emoji-completion";
const ROW_STYLE_CLASS: &str = "emoji-completion-row";
const EMOJI_STYLE_CLASS: &str = "emoji";
const NAME_PAGE: &str = "text";
const VARIATIONS_PAGE: &str = "variations";
const TRIGGER_CHARACTER: char = ':';
const WORD_JOINER: char = '_';

const KEY_TAB: u32 = 0xff09;
const KEY_RETURN: u32 = 0xff0d;
const KEY_ESCAPE: u32 = 0xff1b;
const KEY_LEFT: u32 = 0xff51;
const KEY_UP: u32 = 0xff52;
const KEY_RIGHT: u32 = 0xff53;
const KEY_DOWN: u32 = 0xff54;
const KEY_KP_ENTER: u32 = 0xff8d;
const KEY_ISO_ENTER: u32 = 0xfe34;

const EMOJI_RESOURCE_PREFIX: &str = "/org/gtk/libgtk/emoji/";
const EMOJI_RESOURCE_SUFFIX: &str = ".data";
const EMOJI_GRESOURCE_DIRECTORY: &str = "gtk-3.0/emoji";
const EMOJI_GRESOURCE_EXTENSION: &str = ".gresource";
const BUILTIN_LANGUAGE: &str = "en";
const LANGUAGE_CODE_LIMIT: usize = 9;
const LANGUAGE_SEPARATORS: [char; 4] = ['_', '-', '.', '@'];
const LOCALE_ENVIRONMENT: [&str; 3] = ["LC_ALL", "LC_CTYPE", "LANG"];
const XDG_DATA_DIRS: &str = "XDG_DATA_DIRS";
const XDG_DEFAULT_DATA_DIRS: &str = "/usr/local/share:/usr/share";

const GVDB_SIGNATURE: &[u8] = b"GVariant";
const GVDB_HEADER_SIZE: usize = 24;
const GVDB_ROOT_OFFSET: usize = 16;
const GVDB_HASH_HEADER_SIZE: usize = 8;
const GVDB_HASH_ITEM_SIZE: usize = 24;
const GVDB_BLOOM_COUNT_MASK: u32 = (1 << 27) - 1;
const GVDB_NO_PARENT: u32 = u32::MAX;
const GVDB_VALUE_ITEM: u8 = b'v';
const GVDB_MAX_KEY_DEPTH: usize = 64;
const GRESOURCE_VALUE_TYPE: &[u8] = b"(uuay)";
const GRESOURCE_COMPRESSED: u32 = 1;
const U32_SIZE: usize = 4;
const U16_SIZE: usize = 2;

#[derive(Debug)]
pub enum EmojiCompletionError {
    Widget(WidgetError),
    Entry(EntryError),
    Popover(PopoverError),
    ListBox(ListBoxError),
    FlowBox(FlowBoxError),
    Stack(StackError),
    Box(WidgetBoxError),
    Style(crate::widget::WidgetStyleError),
    StyleClass(crate::style_context::StyleContextError),
    Attribute(TextAttributeError),
    Controller(crate::event_controller::ControllerError),
}

macro_rules! completion_error_from {
    ($($source:ty => $variant:ident),* $(,)?) => {
        $(impl From<$source> for EmojiCompletionError {
            fn from(error: $source) -> Self {
                Self::$variant(error)
            }
        })*
    };
}

completion_error_from! {
    WidgetError => Widget,
    EntryError => Entry,
    PopoverError => Popover,
    ListBoxError => ListBox,
    FlowBoxError => FlowBox,
    StackError => Stack,
    WidgetBoxError => Box,
    crate::widget::WidgetStyleError => Style,
    crate::style_context::StyleContextError => StyleClass,
    TextAttributeError => Attribute,
    crate::event_controller::ControllerError => Controller,
}

impl std::fmt::Display for EmojiCompletionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "emoji completion error: {self:?}")
    }
}

impl std::error::Error for EmojiCompletionError {}

/// One emoji record: code points with 0 marking the skin-tone slot, the display name with its
/// folded word tokens, and the keywords that completion also matches.
struct EmojiItem {
    codes: Vec<u32>,
    name: String,
    name_tokens: Vec<String>,
    keywords: Vec<String>,
}

impl EmojiItem {
    fn new(codes: Vec<u32>, name: String, keywords: Vec<String>) -> Self {
        Self {
            codes,
            name_tokens: tokenize_and_fold(&name),
            name,
            keywords,
        }
    }

    fn has_variations(&self) -> bool {
        self.codes.contains(&SKIN_TONE_SLOT)
    }

    // The skin-tone slot takes the modifier, or is dropped for the base emoji.
    fn text(&self, modifier: u32) -> String {
        self.codes
            .iter()
            .map(|code| {
                if *code == SKIN_TONE_SLOT {
                    modifier
                } else {
                    *code
                }
            })
            .filter(|code| *code != SKIN_TONE_SLOT)
            .filter_map(char::from_u32)
            .collect()
    }
}

/// get_emoji_data: the default language's gresource from the data dirs, else the builtin
/// English table. GTK's own datadir is replaced by the XDG data directories.
fn load_emoji_items() -> Vec<EmojiItem> {
    let language = default_emoji_language();
    if language != BUILTIN_LANGUAGE {
        let resource = format!("{EMOJI_RESOURCE_PREFIX}{language}{EMOJI_RESOURCE_SUFFIX}");
        let file = format!("{language}{EMOJI_GRESOURCE_EXTENSION}");
        for directory in data_directories() {
            let path = directory.join(EMOJI_GRESOURCE_DIRECTORY).join(&file);
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            let items = gresource_lookup(&bytes, &resource).and_then(parse_emoji_variant);
            if let Some(items) = items {
                return items;
            }
        }
    }
    builtin_emoji_items()
}

// gtk_get_default_language reduced to its language code, as get_emoji_data does.
fn default_emoji_language() -> String {
    let locale = LOCALE_ENVIRONMENT
        .iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
        .unwrap_or_default();
    locale
        .chars()
        .take_while(|character| !LANGUAGE_SEPARATORS.contains(character))
        .take(LANGUAGE_CODE_LIMIT)
        .flat_map(char::to_lowercase)
        .collect()
}

fn data_directories() -> Vec<PathBuf> {
    let directories = std::env::var(XDG_DATA_DIRS)
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| XDG_DEFAULT_DATA_DIRS.to_owned());
    directories
        .split(':')
        .filter(|directory| !directory.is_empty())
        .map(PathBuf::from)
        .collect()
}

fn builtin_emoji_items() -> Vec<EmojiItem> {
    emoji_data::BUILTIN_EMOJI_ROWS
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let codes = fields
                .next()?
                .split(' ')
                .map(|code| u32::from_str_radix(code, 16).ok())
                .collect::<Option<Vec<_>>>()?;
            let name = fields.next()?.to_owned();
            let keywords = fields
                .next()?
                .split('|')
                .filter(|keyword| !keyword.is_empty())
                .map(str::to_owned)
                .collect();
            Some(EmojiItem::new(codes, name, keywords))
        })
        .collect()
}

fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let field = bytes.get(offset..offset.checked_add(U32_SIZE)?)?;
    Some(u32::from_le_bytes(field.try_into().ok()?))
}

fn read_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    let field = bytes.get(offset..offset.checked_add(U16_SIZE)?)?;
    Some(u16::from_le_bytes(field.try_into().ok()?))
}

fn read_range(bytes: &[u8], offset: usize) -> Option<Range<usize>> {
    let start = usize::try_from(read_u32(bytes, offset)?).ok()?;
    let end = usize::try_from(read_u32(bytes, offset + U32_SIZE)?).ok()?;
    (start <= end && end <= bytes.len()).then_some(start..end)
}

/// Little-endian GVDB lookup of one uncompressed GResource value; a full key is the
/// concatenation of its parent chain's key segments. Compressed values report None.
fn gresource_lookup<'a>(bytes: &'a [u8], path: &str) -> Option<&'a [u8]> {
    if bytes.len() < GVDB_HEADER_SIZE || !bytes.starts_with(GVDB_SIGNATURE) {
        return None;
    }
    let root = read_range(bytes, GVDB_ROOT_OFFSET)?;
    let table = bytes.get(root.clone())?;
    let bloom_words = usize::try_from(read_u32(table, 0)? & GVDB_BLOOM_COUNT_MASK).ok()?;
    let buckets = usize::try_from(read_u32(table, U32_SIZE)?).ok()?;
    let items_start = bloom_words
        .checked_add(buckets)?
        .checked_mul(U32_SIZE)?
        .checked_add(GVDB_HASH_HEADER_SIZE)?;
    let items = table.get(items_start..)?;
    let count = items.len() / GVDB_HASH_ITEM_SIZE;
    let item = |index: usize| {
        items
            .get(index * GVDB_HASH_ITEM_SIZE..)?
            .get(..GVDB_HASH_ITEM_SIZE)
    };
    let key_of = |index: usize| -> Option<Vec<u8>> {
        let mut segments = Vec::new();
        let mut current = index;
        for _ in 0..GVDB_MAX_KEY_DEPTH {
            let record = item(current)?;
            let start = usize::try_from(read_u32(record, 2 * U32_SIZE)?).ok()?;
            let size = usize::from(read_u16(record, 3 * U32_SIZE)?);
            segments.push(bytes.get(start..start.checked_add(size)?)?);
            let parent = read_u32(record, U32_SIZE)?;
            if parent == GVDB_NO_PARENT {
                return Some(
                    segments
                        .iter()
                        .rev()
                        .flat_map(|part| part.iter().copied())
                        .collect(),
                );
            }
            current = usize::try_from(parent)
                .ok()
                .filter(|parent| *parent < count)?;
        }
        None
    };
    let value_type_offset = 3 * U32_SIZE + U16_SIZE;
    let index = (0..count).find(|index| {
        item(*index).and_then(|record| record.get(value_type_offset)) == Some(&GVDB_VALUE_ITEM)
            && key_of(*index).as_deref() == Some(path.as_bytes())
    })?;
    let value = bytes.get(read_range(item(index)?, 4 * U32_SIZE)?)?;
    let separator = value.iter().rposition(|byte| *byte == 0)?;
    if &value[separator + 1..] != GRESOURCE_VALUE_TYPE {
        return None;
    }
    let content = &value[..separator];
    let size = usize::try_from(read_u32(content, 0)?).ok()?;
    if read_u32(content, U32_SIZE)? & GRESOURCE_COMPRESSED != 0 {
        return None;
    }
    content.get(2 * U32_SIZE..)?.get(..size)
}

// GVariant framing offsets are as wide as the smallest unsigned width holding the size.
fn offset_width(size: usize) -> usize {
    if size == 0 {
        0
    } else if size <= usize::from(u8::MAX) {
        1
    } else if size <= usize::from(u16::MAX) {
        2
    } else if u32::try_from(size).is_ok() {
        U32_SIZE
    } else {
        2 * U32_SIZE
    }
}

fn read_offset(bytes: &[u8], offset: usize, width: usize) -> Option<usize> {
    let field = bytes.get(offset..offset.checked_add(width)?)?;
    let value = field
        .iter()
        .rev()
        .fold(0u64, |value, byte| (value << u8::BITS) | u64::from(*byte));
    usize::try_from(value).ok()
}

/// Unaligned element ranges of a GVariant array of variable-size elements.
fn variable_elements(bytes: &[u8]) -> Option<Vec<Range<usize>>> {
    if bytes.is_empty() {
        return Some(Vec::new());
    }
    let width = offset_width(bytes.len());
    let table = read_offset(bytes, bytes.len() - width, width)?;
    let table_size = bytes.len().checked_sub(table)?;
    if table_size % width != 0 {
        return None;
    }
    let mut start = 0;
    let mut elements = Vec::with_capacity(table_size / width);
    for index in 0..table_size / width {
        let end = read_offset(bytes, table + index * width, width)?;
        if end < start || end > table {
            return None;
        }
        elements.push(start..end);
        start = end;
    }
    Some(elements)
}

fn variant_string(bytes: &[u8]) -> Option<String> {
    let (nul, text) = bytes.split_last()?;
    (*nul == 0).then(|| std::str::from_utf8(text).ok().map(str::to_owned))?
}

fn align_up(offset: usize, alignment: usize) -> Option<usize> {
    offset.checked_next_multiple_of(alignment)
}

/// Decode GTK's a(ausasu) emoji data: codes, name and keywords; the trailing group is unused.
fn parse_emoji_variant(bytes: &[u8]) -> Option<Vec<EmojiItem>> {
    let mut items = Vec::new();
    for element in variable_elements(bytes)? {
        let start = align_up(element.start, U32_SIZE)?;
        let tuple = bytes.get(start..element.end)?;
        let width = offset_width(tuple.len());
        let end = tuple.len();
        let codes_end = read_offset(tuple, end.checked_sub(width)?, width)?;
        let name_end = read_offset(tuple, end.checked_sub(2 * width)?, width)?;
        let keywords_end = read_offset(tuple, end.checked_sub(3 * width)?, width)?;
        if codes_end % U32_SIZE != 0 || codes_end > name_end || name_end > keywords_end {
            return None;
        }
        let codes = (0..codes_end / U32_SIZE)
            .map(|index| read_u32(tuple, index * U32_SIZE))
            .collect::<Option<Vec<_>>>()?;
        let name = variant_string(tuple.get(codes_end..name_end)?)?;
        let keyword_bytes = tuple.get(name_end..keywords_end)?;
        let keywords = variable_elements(keyword_bytes)?
            .into_iter()
            .map(|range| variant_string(keyword_bytes.get(range)?))
            .collect::<Option<Vec<_>>>()?;
        items.push(EmojiItem::new(codes, name, keywords));
    }
    Some(items)
}

/// g_str_tokenize_and_fold: words of alphanumerics and marks, compatibility decomposed and
/// case folded.
fn tokenize_and_fold(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut start = None;
    for (index, character) in text.char_indices() {
        let word = character.is_alphanumeric()
            || crate::unicode_normalization::is_combining_mark(character);
        match (start, word) {
            (None, true) => start = Some(index),
            (Some(first), false) => {
                tokens.push(crate::unicode_normalization::compatibility_casefold(
                    &text[first..index],
                ));
                start = None;
            }
            _ => {}
        }
    }
    if let Some(first) = start {
        tokens.push(crate::unicode_normalization::compatibility_casefold(
            &text[first..],
        ));
    }
    tokens
}

// Every search token must prefix some hit token.
fn match_tokens(terms: &[String], hits: &[String]) -> bool {
    terms
        .iter()
        .all(|term| hits.iter().any(|hit| hit.starts_with(term.as_str())))
}

/// update_completion's scan back from the text end over alphanumerics and underscores (a final
/// colon skipped) to a colon at the start or after a non-alphanumeric; its byte index.
fn completion_candidate(text: &str) -> Option<usize> {
    let characters: Vec<(usize, char)> = text.char_indices().collect();
    let mut index = characters.len();
    while index > 0 {
        index -= 1;
        let (byte, character) = characters[index];
        if character == TRIGGER_CHARACTER {
            if index + 1 == characters.len() {
                continue;
            }
            let starts_word = index == 0 || !characters[index - 1].1.is_alphanumeric();
            return starts_word.then_some(byte);
        }
        if !(character.is_alphanumeric() || character == WORD_JOINER) {
            return None;
        }
    }
    None
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum ActiveVariation {
    #[default]
    None,
    Base,
    Modifier(usize),
}

struct VariationChild {
    child: FlowBoxChild,
    text: String,
}

/// One row: the base emoji label and a Stack showing the name or the skin-tone variations.
struct CompletionRow {
    row: ListBoxRow,
    base: Label,
    stack: Stack,
    text: String,
    variations: Vec<VariationChild>,
}

impl CompletionRow {
    fn has_variations(&self) -> bool {
        !self.variations.is_empty()
    }

    fn variations_visible(&self) -> bool {
        self.has_variations() && self.stack.visible_child_name().as_deref() == Some(VARIATIONS_PAGE)
    }
}

#[derive(Default)]
struct CompletionState {
    text: String,
    length: usize,
    offset: usize,
    n_matches: usize,
    rows: Vec<CompletionRow>,
    active: Option<usize>,
    active_variation: ActiveVariation,
}

struct Inner {
    entry: WeakEntry,
    entry_widget: WidgetState,
    popover: Popover,
    list: ListBox,
    items: Vec<EmojiItem>,
    state: RefCell<CompletionState>,
    changed_handler: Cell<Option<HandlerId>>,
    key_handler: Cell<Option<HandlerId>>,
    focus_handler: Cell<Option<HandlerId>>,
    long_press: RefCell<Option<GestureLongPress>>,
    error: RefCell<Option<EmojiCompletionError>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(entry) = self.entry.upgrade() {
            if let Some(handler) = self.changed_handler.take() {
                entry.editable().disconnect_text_changed(handler);
            }
        }
        for handler in [self.key_handler.take(), self.focus_handler.take()]
            .into_iter()
            .flatten()
        {
            self.entry_widget.disconnect_event(handler);
        }
        let _ = self.popover.popdown();
        let _ = self.popover.set_relative_to(None);
    }
}

/// GtkEmojiCompletion: a non-modal Popover on its Entry listing emoji matching the colon word;
/// Up/Down/Tab move or page rows, Right/Left walk skin tones, Enter inserts, Escape pops down.
#[derive(Clone)]
pub struct EmojiCompletion(Rc<Inner>);

impl EmojiCompletion {
    /// gtk_emoji_completion_new: the template popover and list, emoji data and Entry signals.
    pub fn new(entry: &Entry) -> Result<Self, EmojiCompletionError> {
        let entry_widget = entry.widget();
        let popover = Popover::new(Some(&entry_widget))?;
        popover.set_modal(false)?;
        popover
            .widget()
            .get_style_context()?
            .add_class(COMPLETION_STYLE_CLASS)?;
        let list = ListBox::new();
        list.set_selection_mode(ListSelectionMode::None)?;
        list.set_activate_on_single_click(true);
        list.widget().show()?;
        popover.set_child(Some(&OwnedWidget::new(list.clone())))?;
        let completion = Self(Rc::new(Inner {
            entry: entry.downgrade(),
            entry_widget: entry_widget.clone(),
            popover,
            list: list.clone(),
            items: load_emoji_items(),
            state: RefCell::new(CompletionState::default()),
            changed_handler: Cell::new(None),
            key_handler: Cell::new(None),
            focus_handler: Cell::new(None),
            long_press: RefCell::new(None),
            error: RefCell::new(None),
        }));
        let weak = completion.downgrade();
        list.connect_row_activated(move |row| {
            if let Some(completion) = upgrade(&weak) {
                completion.row_activated(row);
            }
        });
        let long_press = GestureLongPress::new(&list.widget())?;
        let weak = completion.downgrade();
        long_press.connect_long_pressed(move |point| {
            if let Some(completion) = upgrade(&weak) {
                completion.long_pressed(point.y);
            }
        });
        completion.0.long_press.replace(Some(long_press));
        completion.connect_signals(entry)?;
        Ok(completion)
    }

    fn downgrade(&self) -> Weak<Inner> {
        Rc::downgrade(&self.0)
    }

    fn connect_signals(&self, entry: &Entry) -> Result<(), EmojiCompletionError> {
        let weak = self.downgrade();
        let changed = entry.editable().connect_text_changed(move |snapshot| {
            if let Some(completion) = upgrade(&weak) {
                completion.update_completion(&snapshot.text);
            }
        });
        self.0.changed_handler.set(Some(changed));
        let weak = self.downgrade();
        let key =
            entry
                .widget()
                .connect_specific_event(WidgetEventKind::KeyPress, move |event| {
                    let completion = upgrade(&weak);
                    match (completion, event.event.get_keyval()) {
                        (Some(completion), Some(keyval)) => completion.key_press(keyval),
                        _ => false,
                    }
                })?;
        self.0.key_handler.set(Some(key));
        let weak = self.downgrade();
        let focus =
            entry
                .widget()
                .connect_specific_event(WidgetEventKind::FocusOut, move |_| {
                    if let Some(completion) = upgrade(&weak) {
                        let result = completion.0.popover.popdown();
                        completion.record(result.map_err(Into::into));
                    }
                    false
                })?;
        self.0.focus_handler.set(Some(focus));
        Ok(())
    }

    pub fn popover(&self) -> Popover {
        self.0.popover.clone()
    }

    pub fn entry(&self) -> Option<Entry> {
        self.0.entry.upgrade()
    }

    /// Matches for the current colon word; the popover lists at most EMOJI_COMPLETION_MAX_ROWS.
    pub fn n_matches(&self) -> usize {
        self.0.state.borrow().n_matches
    }

    /// Failures from signal-driven updates, oldest retained until taken.
    pub fn take_error(&self) -> Option<EmojiCompletionError> {
        self.0.error.take()
    }

    fn record(&self, result: Result<(), EmojiCompletionError>) {
        if let Err(error) = result {
            let mut slot = self.0.error.borrow_mut();
            if slot.is_none() {
                *slot = Some(error);
            }
        }
    }

    fn update_completion(&self, text: &str) {
        let result = self.update_completion_inner(text);
        self.record(result);
    }

    fn update_completion_inner(&self, text: &str) -> Result<(), EmojiCompletionError> {
        let shown = match completion_candidate(text) {
            Some(colon) => self.populate_completion(&text[colon..], 0)?,
            None => 0,
        };
        if shown > 0 {
            self.0.popover.popup()?;
        } else {
            self.0.popover.popdown()?;
        }
        Ok(())
    }

    /// populate_completion: rebuild the rows for matches offset.. and make the first active.
    fn populate_completion(
        &self,
        text: &str,
        offset: usize,
    ) -> Result<usize, EmojiCompletionError> {
        let old_rows = {
            let mut state = self.0.state.borrow_mut();
            state.text = text.to_owned();
            state.length = text.chars().count();
            state.offset = offset;
            state.active = None;
            state.active_variation = ActiveVariation::None;
            std::mem::take(&mut state.rows)
        };
        for row in &old_rows {
            self.0.list.remove(&row.row)?;
        }
        drop(old_rows);
        let terms = tokenize_and_fold(text);
        let mut n_matches = 0;
        let mut rows = Vec::new();
        for item in &self.0.items {
            if !match_tokens(&terms, &item.name_tokens) && !match_tokens(&terms, &item.keywords) {
                continue;
            }
            if n_matches >= offset && rows.len() < EMOJI_COMPLETION_MAX_ROWS {
                rows.push(self.add_emoji(item)?);
            }
            n_matches += 1;
        }
        let shown = rows.len();
        if let Some(first) = rows.first() {
            first
                .row
                .widget()
                .set_state_flags(WidgetStateFlags::PRELIGHT, false)?;
        }
        let mut state = self.0.state.borrow_mut();
        state.n_matches = n_matches;
        state.active = (shown > 0).then_some(0);
        state.rows = rows;
        Ok(shown)
    }

    fn add_emoji(&self, item: &EmojiItem) -> Result<CompletionRow, EmojiCompletionError> {
        let text = item.text(SKIN_TONE_SLOT);
        let base = emoji_label(&text)?;
        base.widget()
            .get_style_context()?
            .add_class(EMOJI_STYLE_CLASS)?;
        let row = ListBoxRow::new();
        row.widget().set_focus_on_click(false)?;
        let body = WidgetBox::new(crate::box_layout::BoxOrientation::Horizontal, 0);
        body.pack_start(OwnedWidget::new(base.clone()), false, false, 0)?;
        let stack = Stack::new();
        stack.set_homogeneous(true)?;
        stack.set_transition_type(StackTransitionType::OverRightLeft)?;
        let name = Label::new(item.name.clone());
        name.widget().show()?;
        stack.add_named(OwnedWidget::new(name), NAME_PAGE.to_owned())?;
        let mut variations = Vec::new();
        if item.has_variations() {
            let flow = FlowBox::new();
            flow.set_homogeneous(true)?;
            flow.set_min_children_per_line(SKIN_TONE_VARIATIONS)?;
            flow.set_max_children_per_line(SKIN_TONE_VARIATIONS)?;
            flow.set_activate_on_single_click(true)?;
            flow.set_selection_mode(ListSelectionMode::None)?;
            let weak = self.downgrade();
            flow.connect_child_activated(move |child| {
                if let Some(completion) = upgrade(&weak) {
                    completion.child_activated(child);
                }
            });
            for modifier in FIRST_SKIN_TONE_MODIFIER..=LAST_SKIN_TONE_MODIFIER {
                let text = item.text(modifier);
                let label = emoji_label(&text)?;
                let child = FlowBoxChild::new();
                child
                    .widget()
                    .get_style_context()?
                    .add_class(EMOJI_STYLE_CLASS)?;
                child.set_child(Some(&OwnedWidget::new(label)))?;
                child.widget().show()?;
                flow.insert(OwnedWidget::new(child.clone()), -1)?;
                variations.push(VariationChild { child, text });
            }
            flow.widget().show()?;
            stack.add_named(OwnedWidget::new(flow), VARIATIONS_PAGE.to_owned())?;
        }
        stack.set_visible_child_name(NAME_PAGE)?;
        stack.widget().show()?;
        body.pack_start(OwnedWidget::new(stack.clone()), false, false, 0)?;
        body.widget().show()?;
        row.set_child(Some(OwnedWidget::new(body)))?;
        row.widget()
            .get_style_context()?
            .add_class(ROW_STYLE_CLASS)?;
        row.widget().show()?;
        self.0.list.insert(OwnedWidget::new(row.clone()), -1)?;
        Ok(CompletionRow {
            row,
            base,
            stack,
            text,
            variations,
        })
    }

    /// entry_key_press: only while the popover is visible; Escape, Tab, arrows and the Enter
    /// keys are consumed before the Entry class handler.
    fn key_press(&self, keyval: u32) -> bool {
        if !self.0.popover.widget().is_visible() {
            return false;
        }
        let result = match keyval {
            KEY_ESCAPE => self.0.popover.popdown().map_err(Into::into),
            KEY_TAB => self.next_page(),
            KEY_UP => self
                .show_active_variations(false)
                .and_then(|()| self.move_active_row(-1)),
            KEY_DOWN => self
                .show_active_variations(false)
                .and_then(|()| self.move_active_row(1)),
            KEY_RETURN | KEY_KP_ENTER | KEY_ISO_ENTER => self.activate_active_row(),
            KEY_RIGHT => self
                .show_active_variations(true)
                .and_then(|()| self.move_active_variation(1).map(|_| ())),
            KEY_LEFT => match self.move_active_variation(-1) {
                Ok(true) => Ok(()),
                Ok(false) => self.show_active_variations(false),
                Err(error) => Err(error),
            },
            _ => return false,
        };
        self.record(result);
        true
    }

    fn next_page(&self) -> Result<(), EmojiCompletionError> {
        self.show_active_variations(false)?;
        let (text, offset) = {
            let state = self.0.state.borrow();
            let offset = state.offset + EMOJI_COMPLETION_MAX_ROWS;
            let offset = if offset >= state.n_matches { 0 } else { offset };
            (state.text.clone(), offset)
        };
        self.populate_completion(&text, offset).map(|_| ())
    }

    fn row_widget(&self, index: usize) -> Option<WidgetState> {
        Some(self.0.state.borrow().rows.get(index)?.row.widget())
    }

    fn variation_widget(&self, variation: ActiveVariation) -> Option<WidgetState> {
        let state = self.0.state.borrow();
        let row = state.rows.get(state.active?)?;
        match variation {
            ActiveVariation::None => None,
            ActiveVariation::Base => Some(row.base.widget().clone()),
            ActiveVariation::Modifier(index) => Some(row.variations.get(index)?.child.widget()),
        }
    }

    /// move_active_row: clear row and base highlights, step with wrap-around and drop any
    /// active variation.
    fn move_active_row(&self, direction: i32) -> Result<(), EmojiCompletionError> {
        let (widgets, count, active) = {
            let state = self.0.state.borrow();
            let widgets: Vec<_> = state
                .rows
                .iter()
                .flat_map(|row| [row.row.widget(), row.base.widget().clone()])
                .collect();
            (widgets, state.rows.len(), state.active)
        };
        for widget in widgets {
            widget.unset_state_flags(WidgetStateFlags::PRELIGHT)?;
        }
        let stepped = active.and_then(|active| {
            if direction > 0 {
                Some(active + 1).filter(|next| *next < count)
            } else {
                active.checked_sub(1)
            }
        });
        let next = stepped.or_else(|| match (count, direction > 0) {
            (0, _) => None,
            (_, true) => Some(0),
            (_, false) => Some(count - 1),
        });
        self.0.state.borrow_mut().active = next;
        if let Some(widget) = next.and_then(|index| self.row_widget(index)) {
            widget.set_state_flags(WidgetStateFlags::PRELIGHT, false)?;
        }
        self.clear_active_variation()
    }

    fn clear_active_variation(&self) -> Result<(), EmojiCompletionError> {
        let previous = self.0.state.borrow().active_variation;
        if let Some(widget) = self.variation_widget(previous) {
            widget.unset_state_flags(WidgetStateFlags::PRELIGHT)?;
        }
        self.0.state.borrow_mut().active_variation = ActiveVariation::None;
        Ok(())
    }

    fn show_active_variations(&self, visible: bool) -> Result<(), EmojiCompletionError> {
        match self.0.state.borrow().active {
            Some(index) => self.show_variations(index, visible),
            None => Ok(()),
        }
    }

    /// show_variations: switch a row with skin tones between its name and variation pages; the
    /// row keeps its highlight only on the name page.
    fn show_variations(&self, index: usize, visible: bool) -> Result<(), EmojiCompletionError> {
        let (row, stack) = {
            let state = self.0.state.borrow();
            let Some(row) = state.rows.get(index) else {
                return Ok(());
            };
            if !row.has_variations() || row.variations_visible() == visible {
                return Ok(());
            }
            (row.row.widget(), row.stack.clone())
        };
        if visible {
            row.unset_state_flags(WidgetStateFlags::PRELIGHT)?;
        } else {
            row.set_state_flags(WidgetStateFlags::PRELIGHT, false)?;
        }
        stack.set_visible_child_name(if visible { VARIATIONS_PAGE } else { NAME_PAGE })?;
        self.clear_active_variation()
    }

    /// move_active_variation: on a shown variation page, step from nothing to the base emoji,
    /// then through the skin tones; false when there is no step in that direction.
    fn move_active_variation(&self, direction: i32) -> Result<bool, EmojiCompletionError> {
        let (current, next) = {
            let state = self.0.state.borrow();
            let Some(row) = state.active.and_then(|index| state.rows.get(index)) else {
                return Ok(false);
            };
            if !row.variations_visible() {
                return Ok(false);
            }
            let current = state.active_variation;
            let next = match (current, direction > 0) {
                (ActiveVariation::None, _) => Some(ActiveVariation::Base),
                (ActiveVariation::Base, true) => Some(ActiveVariation::Modifier(0)),
                (ActiveVariation::Base, false) => None,
                (ActiveVariation::Modifier(index), true) => Some(index + 1)
                    .filter(|next| *next < row.variations.len())
                    .map(ActiveVariation::Modifier),
                (ActiveVariation::Modifier(index), false) => {
                    index.checked_sub(1).map(ActiveVariation::Modifier)
                }
            };
            (current, next)
        };
        let Some(next) = next else {
            return Ok(false);
        };
        if let Some(widget) = self.variation_widget(current) {
            widget.unset_state_flags(WidgetStateFlags::PRELIGHT)?;
        }
        self.0.state.borrow_mut().active_variation = next;
        if let Some(widget) = self.variation_widget(next) {
            widget.set_state_flags(WidgetStateFlags::PRELIGHT, false)?;
        }
        Ok(true)
    }

    // An active skin-tone child wins over its row; the base emoji activates the row.
    fn activate_active_row(&self) -> Result<(), EmojiCompletionError> {
        let text = {
            let state = self.0.state.borrow();
            let Some(row) = state.active.and_then(|index| state.rows.get(index)) else {
                return Ok(());
            };
            match state.active_variation {
                ActiveVariation::Modifier(index) => {
                    row.variations.get(index).map(|v| v.text.clone())
                }
                _ => Some(row.text.clone()),
            }
        };
        match text {
            Some(text) => self.emoji_activated(&text),
            None => Ok(()),
        }
    }

    fn row_activated(&self, row: &ListBoxRow) {
        let text = self
            .0
            .state
            .borrow()
            .rows
            .iter()
            .find(|candidate| candidate.row.same_row(row))
            .map(|candidate| candidate.text.clone());
        if let Some(text) = text {
            let result = self.emoji_activated(&text);
            self.record(result);
        }
    }

    fn child_activated(&self, child: &FlowBoxChild) {
        let text = self
            .0
            .state
            .borrow()
            .rows
            .iter()
            .flat_map(|row| row.variations.iter())
            .find(|variation| variation.child.same_child(child))
            .map(|variation| variation.text.clone());
        if let Some(text) = text {
            let result = self.emoji_activated(&text);
            self.record(result);
        }
    }

    fn long_pressed(&self, y: f64) {
        let Some(row) = self.0.list.row_at_y(y as i32) else {
            return;
        };
        let index = self
            .0
            .state
            .borrow()
            .rows
            .iter()
            .position(|candidate| candidate.row.same_row(&row));
        if let Some(index) = index {
            let result = self.show_variations(index, true);
            self.record(result);
        }
    }

    /// emoji_activated: pop down, select the colon word at the text end and enter the emoji
    /// with this completion's changed handler blocked.
    fn emoji_activated(&self, emoji: &str) -> Result<(), EmojiCompletionError> {
        self.0.popover.popdown()?;
        let Some(entry) = self.0.entry.upgrade() else {
            return Ok(());
        };
        let editable = entry.editable();
        let _blocked = self
            .0
            .changed_handler
            .get()
            .and_then(|handler| editable.block_text_changed(handler));
        let length = editable.snapshot().character_count;
        let start = length.saturating_sub(self.0.state.borrow().length);
        editable.select_region(start, Some(length));
        entry.commit_text(emoji)?;
        Ok(())
    }
}

fn upgrade(weak: &Weak<Inner>) -> Option<EmojiCompletion> {
    weak.upgrade().map(EmojiCompletion)
}

// Emoji glyphs use an x-large scale attribute, as in GTK.
fn emoji_label(text: &str) -> Result<Label, EmojiCompletionError> {
    let mut style = TextTagStyle::default();
    style.set_property("scale", TextTagValue::F64(PANGO_SCALE_X_LARGE))?;
    let label = Label::new(text.to_owned());
    label.set_attributes(Some(&LabelAttributes::new(&[LabelAttribute {
        start_byte: 0,
        end_byte: usize::MAX,
        style,
    }])))?;
    label.widget().show()?;
    Ok(label)
}
