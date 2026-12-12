//! Module: hex_toolkit::text_tag
//! Purpose: Own text-tag properties, table admissions and priorities.
//! Created: 2026-10-06
//! Architecture: Immutable snapshots and owner-scoped admissions separate tag values
//! from table membership. Buffer synchronization precedes public table notifications;
//! detailed notify follows GObject freeze, coalescing and restart rules.
//! Provenance: GTK 3.24.52 gtktexttag.c, gtktexttagtable.c and gtktextbuffer.c, GTK authors,
//! LGPL-2.0-or-later; notify ordering follows GLib 2.84.4 gobject.c, GLib contributors,
//! LGPL-2.1-or-later. Independent Rust translations of membership, priority and notify rules.

use crate::color::ProfiledColor;
use crate::identity::OwnerId;
use crate::signal::{HandledSignal, HandlerId, Signal};
use crate::text_attributes::FONT_DESCRIPTION_PROPERTIES as TEXT_TAG_FONT_FIELDS;
use crate::text_attributes::{
    TextAttributeError, TextAttributeKey, TextFontDescriptionValue, TextTagStyle, TextTagValue,
};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::{Rc, Weak};

/// Maximum explicit logical font size, in points.
pub const MAX_TEXT_TAG_FONT_SIZE: f64 = 4096.0;
/// Minimum explicit font weight.
pub const MIN_TEXT_TAG_FONT_WEIGHT: u16 = 1;
/// Maximum explicit font weight.
pub const MAX_TEXT_TAG_FONT_WEIGHT: u16 = 1000;

const TEXT_TAG_PROPERTY_NAMES: &[&str] = &[
    "name",
    "background",
    "background-gdk",
    "background-rgba",
    "background-full-height",
    "foreground",
    "foreground-gdk",
    "foreground-rgba",
    "direction",
    "editable",
    "font",
    "font-desc",
    "family",
    "style",
    "variant",
    "weight",
    "stretch",
    "size",
    "scale",
    "size-points",
    "justification",
    "language",
    "left-margin",
    "right-margin",
    "indent",
    "rise",
    "pixels-above-lines",
    "pixels-below-lines",
    "pixels-inside-wrap",
    "strikethrough",
    "underline",
    "underline-rgba",
    "strikethrough-rgba",
    "wrap-mode",
    "tabs",
    "invisible",
    "paragraph-background",
    "paragraph-background-gdk",
    "paragraph-background-rgba",
    "fallback",
    "letter-spacing",
    "font-features",
    "accumulative-margin",
    "background-set",
    "background-full-height-set",
    "foreground-set",
    "editable-set",
    "family-set",
    "style-set",
    "variant-set",
    "weight-set",
    "stretch-set",
    "size-set",
    "scale-set",
    "justification-set",
    "language-set",
    "left-margin-set",
    "indent-set",
    "rise-set",
    "pixels-above-lines-set",
    "pixels-below-lines-set",
    "pixels-inside-wrap-set",
    "strikethrough-set",
    "right-margin-set",
    "underline-set",
    "underline-rgba-set",
    "strikethrough-rgba-set",
    "wrap-mode-set",
    "tabs-set",
    "invisible-set",
    "paragraph-background-set",
    "fallback-set",
    "letter-spacing-set",
    "font-features-set",
];

/// None means unset, distinct from explicit false/zero; higher-priority tags replace only
/// properties they set. Colors keep their RGB profile; no font discovery or drawing occurs.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TextTagProperties {
    pub editable: Option<bool>,
    pub invisible: Option<bool>,
    pub foreground: Option<ProfiledColor>,
    pub background: Option<ProfiledColor>,
    /// Positive finite logical font size in points.
    pub font_size_points: Option<f64>,
    /// Explicit font weight, from 1 through 1000.
    pub font_weight: Option<u16>,
    pub underline: Option<bool>,
    pub strikethrough: Option<bool>,
}

impl TextTagProperties {
    fn validate(self) -> Result<(), TextTagError> {
        if self
            .font_size_points
            .is_some_and(|size| !size.is_finite() || size <= 0.0 || size > MAX_TEXT_TAG_FONT_SIZE)
            || self.font_weight.is_some_and(|weight| {
                !(MIN_TEXT_TAG_FONT_WEIGHT..=MAX_TEXT_TAG_FONT_WEIGHT).contains(&weight)
            })
        {
            return Err(TextTagError::InvalidProperty);
        }
        Ok(())
    }

    /// Overlay only explicitly set properties, for ascending-priority resolution.
    pub fn overlay(&mut self, higher: Self) {
        macro_rules! copy_set { ($($field:ident),*) => { $(if higher.$field.is_some() { self.$field = higher.$field; })* }; }
        copy_set!(
            editable,
            invisible,
            foreground,
            background,
            font_size_points,
            font_weight,
            underline,
            strikethrough
        );
    }

    fn size_changed(self, next: Self) -> bool {
        self.invisible != next.invisible
            || self.font_size_points != next.font_size_points
            || self.font_weight != next.font_weight
    }
}

/// Permanent identity of a reusable tag value.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct TextTagId(OwnerId);

/// Nonreused table admission. Removing and re-adding the same tag issues a new handle.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct TextTagHandle {
    owner: OwnerId,
    generation: u64,
}

/// Immutable tag value, independent of later table membership or property changes.
#[derive(Clone, Debug, PartialEq)]
pub struct TextTagSnapshot {
    pub id: TextTagId,
    pub name: Option<Rc<str>>,
    pub revision: u64,
    pub properties: TextTagProperties,
    pub style: Rc<TextTagStyle>,
    retained_properties: TextTagProperties,
}

/// One table entry. Priorities are consecutive, with highest precedence last.
#[derive(Clone, Debug, PartialEq)]
pub struct TextTagEntry {
    pub handle: TextTagHandle,
    pub tag: Rc<TextTagSnapshot>,
    pub priority: usize,
}

/// Immutable membership and property image shared with buffer snapshots.
#[derive(Debug)]
pub struct TextTagTableSnapshot {
    owner: OwnerId,
    revision: u64,
    entries: Vec<TextTagEntry>,
    admissions: Vec<(TextTagHandle, usize)>,
}

impl TextTagTableSnapshot {
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn entries(&self) -> &[TextTagEntry] {
        &self.entries
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Exact admission in this image; foreign or absent handles are rejected.
    pub fn entry(&self, handle: TextTagHandle) -> Result<&TextTagEntry, TextTagError> {
        if handle.owner != self.owner {
            return Err(TextTagError::ForeignHandle);
        }
        let index = self
            .admissions
            .binary_search_by_key(&handle, |(admission, _)| *admission)
            .map_err(|_| TextTagError::StaleHandle)?;
        Ok(&self.entries[self.admissions[index].1])
    }

    /// Named admission, absent for anonymous tags.
    pub fn lookup(&self, name: &str) -> Option<TextTagHandle> {
        self.entries
            .iter()
            .find(|entry| entry.tag.name.as_deref() == Some(name))
            .map(|entry| entry.handle)
    }

    pub(crate) fn same_table(&self, other: &Self) -> bool {
        self.owner == other.owner
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextTagError {
    /// Explicit numeric property is outside its finite supported domain.
    InvalidProperty,
    DuplicateName,
    AlreadyAttached,
    NotAttached,
    /// Admission belongs to a different table.
    ForeignHandle,
    StaleHandle,
    /// Priority is not within the current table.
    InvalidPriority,
    LanguageInitialization(crate::text_boundaries::CursorBoundaryError),
}

impl std::fmt::Display for TextTagError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(out, "text tag failure: {self:?}")
    }
}

impl std::error::Error for TextTagError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::LanguageInitialization(error) => Some(error),
            _ => None,
        }
    }
}

/// Committed table operation; unlike GTK's silent priority setter, priority changes are
/// events. Buffer purges precede removal; buffer sync precedes public notification.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TextTagTableChangeKind {
    Added(TextTagHandle),
    Removed(TextTagHandle),
    PriorityChanged(TextTagHandle),
    PropertiesChanged {
        handle: TextTagHandle,
        size_changed: bool,
    },
}

/// Committed table event. Callbacks may install newer live state.
#[derive(Clone, Debug)]
pub struct TextTagTableChange {
    pub kind: TextTagTableChangeKind,
    pub before: Rc<TextTagTableSnapshot>,
    pub after: Rc<TextTagTableSnapshot>,
}

/// Standalone property event.
#[derive(Clone, Debug)]
pub struct TextTagChange {
    pub before: Rc<TextTagSnapshot>,
    pub after: Rc<TextTagSnapshot>,
}

#[derive(Clone)]
pub struct TextTagNotifyEvent {
    pub tag: TextTag,
    pub property: &'static str,
    pub revision: u64,
}

#[derive(Clone, Debug)]
pub struct TextTagPropertyAssignment {
    pub name: String,
    pub value: TextTagValue,
}

struct TagState {
    image: Rc<TextTagSnapshot>,
    admission: Option<(Weak<TableInner>, TextTagHandle)>,
    detached_priority: usize,
}

struct TagInner {
    state: RefCell<TagState>,
    changed: Signal<TextTagChange>,
    notify: TextTagNotifications,
    class: RefCell<Option<Rc<dyn TextTagClass>>>,
    events: HandledSignal<TextTagEvent>,
}

struct TextTagNotifyHandler {
    detail: Option<&'static str>,
    after: bool,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum TextTagNotifyDelivery {
    Running,
    Restart,
    Stopped,
}

// One property assignment in progress: its explicit companion notifications are queued once
// the new image is installed, and the property itself is queued when the assignment ends.
struct TextTagNotifyAssignment {
    name: &'static str,
    explicit: Vec<&'static str>,
    staged: bool,
    automatic: bool,
}

#[derive(Default)]
struct TextTagNotifications {
    signal: Signal<TextTagNotifyEvent>,
    handlers: RefCell<BTreeMap<HandlerId, TextTagNotifyHandler>>,
    observed: Cell<bool>,
    freeze_depth: Cell<u32>,
    pending: RefCell<Vec<&'static str>>,
    active: RefCell<BTreeMap<&'static str, Rc<Cell<TextTagNotifyDelivery>>>>,
    assignments: RefCell<Vec<TextTagNotifyAssignment>>,
}

fn canonical_tag_property(name: &str) -> Result<&'static str, TextTagPropertyError> {
    let canonical = name.replace('_', "-");
    TEXT_TAG_PROPERTY_NAMES
        .iter()
        .copied()
        .find(|property| *property == canonical)
        .ok_or_else(|| TextAttributeError::UnknownProperty(canonical).into())
}

fn tag_property_readable(name: &str) -> bool {
    !matches!(name, "foreground" | "background" | "paragraph-background")
}

/// Strong reusable tag value. One live table may retain it; capture weakly in callbacks.
#[derive(Clone)]
pub struct TextTag {
    inner: Rc<TagInner>,
}

impl std::fmt::Debug for TextTag {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.debug_tuple("TextTag").field(&self.id()).finish()
    }
}

#[derive(Clone)]
pub struct WeakTextTag {
    inner: Weak<TagInner>,
}

impl WeakTextTag {
    pub fn upgrade(&self) -> Option<TextTag> {
        self.inner.upgrade().map(|inner| TextTag { inner })
    }
}

impl TextTag {
    pub fn connect_notify(
        &self,
        detail: Option<&str>,
        callback: impl Fn(&TextTagNotifyEvent) + 'static,
    ) -> Result<HandlerId, TextTagPropertyError> {
        self.connect_notify_phase(detail, false, callback)
    }

    pub fn connect_notify_after(
        &self,
        detail: Option<&str>,
        callback: impl Fn(&TextTagNotifyEvent) + 'static,
    ) -> Result<HandlerId, TextTagPropertyError> {
        self.connect_notify_phase(detail, true, callback)
    }

    fn connect_notify_phase(
        &self,
        detail: Option<&str>,
        after: bool,
        callback: impl Fn(&TextTagNotifyEvent) + 'static,
    ) -> Result<HandlerId, TextTagPropertyError> {
        let detail = detail.map(canonical_tag_property).transpose()?;
        let id = self.inner.notify.signal.connect(callback);
        self.inner
            .notify
            .handlers
            .borrow_mut()
            .insert(id, TextTagNotifyHandler { detail, after });
        self.inner.notify.observed.set(true);
        Ok(id)
    }

    pub fn disconnect_notify(&self, handler: HandlerId) -> bool {
        self.inner.notify.handlers.borrow_mut().remove(&handler);
        self.inner.notify.signal.disconnect(handler)
    }

    pub fn set_notify_blocked(&self, handler: HandlerId, blocked: bool) -> bool {
        self.inner.notify.signal.set_blocked(handler, blocked)
    }

    pub fn freeze_notify(&self) {
        let depth = &self.inner.notify.freeze_depth;
        depth.set(depth.get() + 1);
    }

    /// The final thaw dispatches coalesced names in reverse first-queued order; an unbalanced
    /// thaw does nothing.
    pub fn thaw_notify(&self) {
        let depth = self.inner.notify.freeze_depth.get();
        if depth == 0 {
            return;
        }
        self.inner.notify.freeze_depth.set(depth - 1);
        if depth != 1 {
            return;
        }
        let names = self.inner.notify.pending.take();
        for name in names.into_iter().rev() {
            self.dispatch_tag_notify(name);
        }
    }

    pub fn notify(&self, name: &str) -> Result<(), TextTagPropertyError> {
        self.queue_tag_notify(canonical_tag_property(name)?);
        Ok(())
    }

    pub fn stop_notify_emission(&self, name: &str) -> Result<bool, TextTagPropertyError> {
        let name = canonical_tag_property(name)?;
        let active = self.inner.notify.active.borrow();
        if let Some(state) = active.get(name) {
            state.set(TextTagNotifyDelivery::Stopped);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn queue_tag_notify(&self, name: &'static str) {
        if !tag_property_readable(name) || !self.inner.notify.observed.get() {
            return;
        }
        if self.inner.notify.freeze_depth.get() != 0 {
            let mut pending = self.inner.notify.pending.borrow_mut();
            if !pending.contains(&name) {
                pending.push(name);
            }
            return;
        }
        self.dispatch_tag_notify(name);
    }

    // Notify does not recurse: a nested emission of the same property restarts the outer one.
    fn dispatch_tag_notify(&self, name: &'static str) {
        if let Some(state) = self.inner.notify.active.borrow().get(name) {
            state.set(TextTagNotifyDelivery::Restart);
            return;
        }
        let state = Rc::new(Cell::new(TextTagNotifyDelivery::Running));
        self.inner
            .notify
            .active
            .borrow_mut()
            .insert(name, state.clone());
        loop {
            state.set(TextTagNotifyDelivery::Running);
            let event = TextTagNotifyEvent {
                tag: self.clone(),
                property: name,
                revision: self.snapshot().revision,
            };
            let handlers = self.inner.notify.signal.snapshot_ids();
            for after in [false, true] {
                if state.get() != TextTagNotifyDelivery::Running {
                    break;
                }
                let phase: Vec<HandlerId> = {
                    let filters = self.inner.notify.handlers.borrow();
                    handlers
                        .iter()
                        .copied()
                        .filter(|id| {
                            filters.get(id).is_some_and(|handler| {
                                handler.after == after
                                    && handler.detail.is_none_or(|detail| detail == name)
                            })
                        })
                        .collect()
                };
                self.inner.notify.signal.emit_in(
                    &event,
                    &phase,
                    |_, ()| false,
                    || state.get() != TextTagNotifyDelivery::Running,
                );
            }
            if state.get() != TextTagNotifyDelivery::Restart {
                break;
            }
        }
        let mut active = self.inner.notify.active.borrow_mut();
        if active
            .get(name)
            .is_some_and(|current| Rc::ptr_eq(current, &state))
        {
            active.remove(name);
        }
    }

    fn begin_tag_assignment(
        &self,
        name: &'static str,
        value: &TextTagValue,
        automatic: bool,
    ) -> Result<(), TextTagPropertyError> {
        if name == "name" {
            return Err(TextAttributeError::ReadOnlyProperty.into());
        }
        let before = self.snapshot();
        let mut after = (*before.style).clone();
        after.set_property(name, value.clone())?;
        let explicit = tag_property_explicit_notifications(name, &before.style, &after, value);
        self.inner
            .notify
            .assignments
            .borrow_mut()
            .push(TextTagNotifyAssignment {
                name,
                explicit,
                staged: false,
                automatic,
            });
        Ok(())
    }

    fn publish_tag_assignment_explicit(&self) {
        let names = {
            let mut assignments = self.inner.notify.assignments.borrow_mut();
            let Some(assignment) = assignments.last_mut() else {
                return;
            };
            if assignment.staged {
                return;
            }
            assignment.staged = true;
            std::mem::take(&mut assignment.explicit)
        };
        for name in names {
            self.queue_tag_notify(name);
        }
    }

    // GObject queues notify for a readable, writable property even when it refuses the value;
    // GTK's write-only color setters notify their -gdk alias after an unknown color name.
    fn notify_refused_assignment(&self, name: &'static str, value: &TextTagValue) {
        let alias = match name {
            "foreground" => Some("foreground-gdk"),
            "background" => Some("background-gdk"),
            "paragraph-background" => Some("paragraph-background-gdk"),
            _ => None,
        };
        if name == "name" {
            return;
        }
        if tag_property_readable(name) {
            self.queue_tag_notify(name);
        } else if let (Some(alias), TextTagValue::Text(Some(_))) = (alias, value) {
            self.queue_tag_notify(alias);
        }
    }

    fn finish_tag_assignment(&self) {
        let assignment = self.inner.notify.assignments.borrow_mut().pop();
        if let Some(assignment) = assignment {
            if assignment.staged && assignment.automatic {
                self.queue_tag_notify(assignment.name);
            }
        }
    }
}

impl TextTag {
    /// Uses the shared startup language without setting language-set or emitting a mutation;
    /// new_with_defaults refuses an invalid language policy instead.
    pub fn new(name: Option<&str>) -> Result<Self, TextTagError> {
        let mut style = TextTagStyle::default();
        style.values = crate::text_attributes::TextAttributes::new().values();
        Ok(Self::with_initial_style(name, Rc::new(style)))
    }

    pub fn new_with_defaults(
        name: Option<&str>,
        defaults: &crate::text_boundaries::TextWordDefaults,
    ) -> Result<Self, TextTagError> {
        let attributes = crate::text_attributes::TextAttributes::new_with_defaults(defaults)
            .map_err(TextTagError::LanguageInitialization)?;
        let mut style = TextTagStyle::default();
        style.values = attributes.values();
        Ok(Self::with_initial_style(name, Rc::new(style)))
    }

    pub(crate) fn new_from_style(style: Rc<TextTagStyle>) -> Result<Self, TextTagError> {
        Ok(Self::with_initial_style(None, style))
    }

    pub fn new_with_language(name: Option<&str>, language: &str) -> Result<Self, TextTagError> {
        let language = crate::text_attributes::canonical_language(language)
            .map_err(|_| TextTagError::InvalidProperty)?;
        let mut style = TextTagStyle::default();
        style.values.language = Some(language);
        Ok(Self::with_initial_style(name, Rc::new(style)))
    }

    fn with_initial_style(name: Option<&str>, style: Rc<TextTagStyle>) -> Self {
        let image = Rc::new(TextTagSnapshot {
            id: TextTagId(OwnerId::new()),
            name: name.map(Rc::from),
            revision: 0,
            properties: style.legacy(),
            retained_properties: style.legacy(),
            style,
        });
        Self {
            inner: Rc::new(TagInner {
                state: RefCell::new(TagState {
                    image,
                    admission: None,
                    detached_priority: 0,
                }),
                changed: Signal::new(),
                notify: TextTagNotifications::default(),
                class: RefCell::new(None),
                events: HandledSignal::new(),
            }),
        }
    }

    pub fn downgrade(&self) -> WeakTextTag {
        WeakTextTag {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn snapshot(&self) -> Rc<TextTagSnapshot> {
        self.inner.state.borrow().image.clone()
    }

    pub fn id(&self) -> TextTagId {
        self.snapshot().id
    }

    pub fn name(&self) -> Option<Rc<str>> {
        self.snapshot().name.clone()
    }

    fn membership(&self) -> Option<(TextTagTable, TextTagHandle)> {
        let (table, handle) = self.inner.state.borrow().admission.clone()?;
        let inner = table.upgrade()?;
        Some((TextTagTable { inner }, handle))
    }

    /// Current admission, absent when its table was removed/dropped.
    pub fn admission(&self) -> Option<TextTagHandle> {
        self.membership().map(|(_, handle)| handle)
    }

    /// Live table priority, or the last priority held before leaving a table.
    pub fn get_priority(&self) -> usize {
        self.membership()
            .and_then(|(table, handle)| Some(table.snapshot().entry(handle).ok()?.priority))
            .unwrap_or_else(|| self.inner.state.borrow().detached_priority)
    }

    /// Reorder this tag's live table priority, shifting intervening tags.
    pub fn set_priority(&self, priority: usize) -> Result<(), TextTagError> {
        let (table, handle) = self.membership().ok_or(TextTagError::NotAttached)?;
        table.set_priority(handle, priority)
    }

    // Installs a new image through the live table when attached; the returned
    // change is committed but not yet notified.
    fn install_image(
        &self,
        after: Rc<TextTagSnapshot>,
        size_changed: bool,
    ) -> Option<(TextTagTable, TextTagTableChange)> {
        let Some((table, handle)) = self.membership() else {
            let retired = std::mem::replace(&mut self.inner.state.borrow_mut().image, after);
            drop(retired);
            return None;
        };
        let change = table.replace_properties(handle, after, size_changed);
        Some((table, change))
    }

    /// Replace explicit properties atomically. Attached table state is updated before
    /// table callbacks, followed by the tag's own changed callbacks.
    pub fn set_properties(&self, properties: TextTagProperties) -> Result<(), TextTagError> {
        self.set_properties_forced(properties, None)
    }

    fn set_properties_forced(
        &self,
        properties: TextTagProperties,
        force: Option<TextTagBooleanProperty>,
    ) -> Result<(), TextTagError> {
        let before = self.snapshot();
        let mut style = (*before.style).clone();
        style.apply_legacy_changed(before.properties, properties);
        let changed = self.set_state(properties, Rc::new(style), None)?;
        if let (false, Some(property)) = (changed, force) {
            self.changed(property == TextTagBooleanProperty::Invisible);
        }
        Ok(())
    }

    // Returns whether a new image was installed; size_override replaces the legacy size rule.
    fn set_state(
        &self,
        properties: TextTagProperties,
        style: Rc<TextTagStyle>,
        size_override: Option<bool>,
    ) -> Result<bool, TextTagError> {
        properties.validate()?;
        let before = self.snapshot();
        if before.properties == properties && before.style == style {
            self.publish_tag_assignment_explicit();
            return Ok(false);
        }
        let mut retained_properties = before.retained_properties;
        retained_properties.overlay(properties);
        let after = Rc::new(TextTagSnapshot {
            properties,
            style,
            retained_properties,
            revision: before.revision + 1,
            ..(*before).clone()
        });
        let size_changed =
            size_override.unwrap_or_else(|| before.properties.size_changed(properties));
        let table_change = self.install_image(after.clone(), size_changed);
        self.publish_tag_assignment_explicit();
        if let Some((table, change)) = table_change {
            table.notify(change, self.clone());
        }
        self.inner.changed.emit(&TextTagChange { before, after });
        Ok(true)
    }

    // Like GTK's setters, an unchanged value still invalidates the live table entry.
    fn commit_style(
        &self,
        style: Rc<TextTagStyle>,
        size_changed: bool,
    ) -> Result<(), TextTagError> {
        if !self.set_state(style.legacy(), style, Some(size_changed))? {
            self.changed(size_changed);
        }
        Ok(())
    }

    pub fn connect_changed(&self, callback: impl Fn(&TextTagChange) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.inner.changed.disconnect(handler)
    }

    /// Notify the live table of changed appearance/layout without a property edit; the table
    /// revision advances so buffers synchronize first. Detached tags do nothing.
    pub fn changed(&self, size_changed: bool) {
        let Some((table, handle)) = self.membership() else {
            return;
        };
        let (before, entries, tags) = table.staged();
        let after = TextTagTable::image(&before, entries);
        let kind = TextTagTableChangeKind::PropertiesChanged {
            handle,
            size_changed,
        };
        table.publish(before, after, tags, kind, self.clone());
    }
}

struct TableState {
    image: Rc<TextTagTableSnapshot>,
    tags: Vec<TextTag>,
    next: u64,
}

type TextTagBufferPurge = Rc<dyn Fn(TextTagHandle)>;

struct TableInner {
    buffers: RefCell<Vec<(OwnerId, TextTagBufferPurge)>>,
    state: RefCell<TableState>,
    synchronize: Signal<TextTagTableChange>,
    notifications: Signal<TextTagTableNotification>,
    class: RefCell<Option<Rc<dyn TextTagTableClass>>>,
}

/// Strong table ownership; tags are retained until removal/table drop. Snapshot
/// enumeration permits reentrant mutation without retaining a live borrow.
#[derive(Clone)]
pub struct TextTagTable {
    inner: Rc<TableInner>,
}

#[derive(Clone)]
pub struct WeakTextTagTable {
    inner: Weak<TableInner>,
}

impl WeakTextTagTable {
    pub fn upgrade(&self) -> Option<TextTagTable> {
        self.inner.upgrade().map(|inner| TextTagTable { inner })
    }
}

impl Drop for TableInner {
    fn drop(&mut self) {
        let state = self.state.get_mut();
        for (entry, tag) in state.image.entries.iter().zip(&state.tags) {
            let mut tag_state = tag.inner.state.borrow_mut();
            tag_state.detached_priority = entry.priority;
            tag_state.admission = None;
        }
    }
}

impl Default for TextTagTable {
    fn default() -> Self {
        Self::new()
    }
}

/// The tag payload and exact admission survive reentrant removal.
/// PriorityChanged is a Rust table event, not a GTK tag-changed signal.
#[derive(Clone)]
pub struct TextTagTableNotification {
    pub tag: TextTag,
    pub entry: TextTagEntry,
    pub change: TextTagTableChange,
}

impl TextTagTable {
    pub fn new() -> Self {
        Self {
            inner: Rc::new(TableInner {
                state: RefCell::new(TableState {
                    image: Rc::new(TextTagTableSnapshot {
                        owner: OwnerId::new(),
                        revision: 0,
                        entries: Vec::new(),
                        admissions: Vec::new(),
                    }),
                    tags: Vec::new(),
                    next: 1,
                }),
                buffers: RefCell::new(Vec::new()),
                synchronize: Signal::new(),
                notifications: Signal::new(),
                class: RefCell::new(None),
            }),
        }
    }

    pub fn downgrade(&self) -> WeakTextTagTable {
        WeakTextTagTable {
            inner: Rc::downgrade(&self.inner),
        }
    }

    /// Exact table identity comparison.
    pub fn same_table(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.inner, &other.inner)
    }

    pub fn snapshot(&self) -> Rc<TextTagTableSnapshot> {
        self.inner.state.borrow().image.clone()
    }

    pub fn lookup(&self, name: &str) -> Option<TextTagHandle> {
        self.snapshot().lookup(name)
    }

    pub fn lookup_tag(&self, name: &str) -> Option<TextTag> {
        self.lookup(name).and_then(|handle| self.tag(handle).ok())
    }

    pub fn len(&self) -> usize {
        self.inner.state.borrow().tags.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Recover the strong tag value for a current exact admission.
    pub fn tag(&self, handle: TextTagHandle) -> Result<TextTag, TextTagError> {
        let state = self.inner.state.borrow();
        let entry = state.image.entry(handle)?;
        Ok(state.tags[entry.priority].clone())
    }

    /// Visits the current members once in priority order; reentrant mutation is permitted.
    pub fn foreach(&self, mut visitor: impl FnMut(&TextTag)) {
        let tags = self.inner.state.borrow().tags.clone();
        for tag in &tags {
            visitor(tag);
        }
    }

    // Added observers see the default tag; supplied fields then overlay its post-callback
    // state in one mutation, keeping omitted fields and observer changes.
    pub fn create_admitted(
        &self,
        name: Option<&str>,
        properties: TextTagProperties,
    ) -> Result<TextTag, TextTagError> {
        properties.validate()?;
        let tag = TextTag::new(name)?;
        self.add(&tag)?;
        let mut overlay = tag.snapshot().properties;
        overlay.overlay(properties);
        tag.set_properties(overlay)?;
        Ok(tag)
    }

    // Admission precedes the ordered assignments, as GTK's create_tag does. A refused
    // assignment keeps the admitted tag and all earlier assignments.
    pub fn create_with_values(
        &self,
        name: Option<&str>,
        values: &[TextTagPropertyAssignment],
    ) -> Result<TextTag, TextTagPropertyError> {
        let tag = TextTag::new(name)?;
        self.add(&tag)?;
        tag.set_property_values(values)?;
        Ok(tag)
    }

    fn staged(&self) -> (Rc<TextTagTableSnapshot>, Vec<TextTagEntry>, Vec<TextTag>) {
        let state = self.inner.state.borrow();
        (
            state.image.clone(),
            state.image.entries.clone(),
            state.tags.clone(),
        )
    }

    fn image(
        before: &TextTagTableSnapshot,
        mut entries: Vec<TextTagEntry>,
    ) -> Rc<TextTagTableSnapshot> {
        for (priority, entry) in entries.iter_mut().enumerate() {
            entry.priority = priority;
        }
        let mut admissions: Vec<_> = entries
            .iter()
            .map(|entry| (entry.handle, entry.priority))
            .collect();
        admissions.sort_unstable_by_key(|(handle, _)| *handle);
        Rc::new(TextTagTableSnapshot {
            owner: before.owner,
            revision: before.revision + 1,
            entries,
            admissions,
        })
    }

    fn publish(
        &self,
        before: Rc<TextTagTableSnapshot>,
        after: Rc<TextTagTableSnapshot>,
        tags: Vec<TextTag>,
        kind: TextTagTableChangeKind,
        tag: TextTag,
    ) {
        let retired = {
            let mut state = self.inner.state.borrow_mut();
            (
                std::mem::replace(&mut state.image, after.clone()),
                std::mem::replace(&mut state.tags, tags),
            )
        };
        drop(retired);
        self.notify(
            TextTagTableChange {
                kind,
                before,
                after,
            },
            tag,
        );
    }

    /// Admit a tag at highest priority; names must be unique and a tag may belong to only
    /// one live table.
    pub fn add(&self, tag: &TextTag) -> Result<TextTagHandle, TextTagError> {
        if tag.admission().is_some() {
            return Err(TextTagError::AlreadyAttached);
        }
        let (before, mut entries, mut tags) = self.staged();
        let image = tag.snapshot();
        if image
            .name
            .as_deref()
            .is_some_and(|name| before.lookup(name).is_some())
        {
            return Err(TextTagError::DuplicateName);
        }
        let handle = {
            let mut state = self.inner.state.borrow_mut();
            state.next += 1;
            TextTagHandle {
                owner: before.owner,
                generation: state.next - 1,
            }
        };
        entries.push(TextTagEntry {
            handle,
            tag: image,
            priority: entries.len(),
        });
        tags.push(tag.clone());
        let after = Self::image(&before, entries);
        tag.inner.state.borrow_mut().admission = Some((Rc::downgrade(&self.inner), handle));
        let kind = TextTagTableChangeKind::Added(handle);
        self.publish(before, after, tags, kind, tag.clone());
        Ok(handle)
    }

    /// Buffers purge the tag's ranges while its admission is live, without application
    /// callbacks; public removal follows the commit and keeps the strong tag for delivery.
    pub fn remove(&self, handle: TextTagHandle) -> Result<(), TextTagError> {
        let (before, mut entries, mut tags) = self.staged();
        let index = before.entry(handle)?.priority;
        entries.remove(index);
        let removed = tags.remove(index);
        let after = Self::image(&before, entries);
        let purges: Vec<TextTagBufferPurge> = self
            .inner
            .buffers
            .borrow()
            .iter()
            .rev()
            .map(|(_, purge)| purge.clone())
            .collect();
        for purge in purges {
            purge(handle);
        }
        {
            let mut state = removed.inner.state.borrow_mut();
            state.detached_priority = before.len() - 1;
            state.admission = None;
        }
        let kind = TextTagTableChangeKind::Removed(handle);
        self.publish(before, after, tags, kind, removed);
        Ok(())
    }

    /// Set a unique priority, shifting the intervening entries as GTK does.
    pub fn set_priority(&self, handle: TextTagHandle, priority: usize) -> Result<(), TextTagError> {
        let (before, mut entries, mut tags) = self.staged();
        let old = before.entry(handle)?.priority;
        if priority >= entries.len() {
            return Err(TextTagError::InvalidPriority);
        }
        if old == priority {
            return Ok(());
        }
        let entry = entries.remove(old);
        let tag = tags.remove(old);
        entries.insert(priority, entry);
        tags.insert(priority, tag.clone());
        let after = Self::image(&before, entries);
        let kind = TextTagTableChangeKind::PriorityChanged(handle);
        self.publish(before, after, tags, kind, tag);
        Ok(())
    }

    fn replace_properties(
        &self,
        handle: TextTagHandle,
        image: Rc<TextTagSnapshot>,
        size_changed: bool,
    ) -> TextTagTableChange {
        let (before, mut entries, tags) = self.staged();
        let index = before
            .entry(handle)
            .expect("live tag membership has a table entry")
            .priority;
        entries[index].tag = image.clone();
        let after = Self::image(&before, entries);
        let retired = std::mem::replace(&mut tags[index].inner.state.borrow_mut().image, image);
        drop(retired);
        let retired = {
            let mut state = self.inner.state.borrow_mut();
            (
                std::mem::replace(&mut state.image, after.clone()),
                std::mem::replace(&mut state.tags, tags),
            )
        };
        drop(retired);
        TextTagTableChange {
            before,
            after,
            kind: TextTagTableChangeKind::PropertiesChanged {
                handle,
                size_changed,
            },
        }
    }

    /// Every committed table change, including priority changes.
    pub fn connect_changed(&self, callback: impl Fn(&TextTagTableChange) + 'static) -> HandlerId {
        self.inner
            .notifications
            .connect(move |event| callback(&event.change))
    }

    pub fn connect_tag_added(
        &self,
        callback: impl Fn(&TextTagTableNotification) + 'static,
    ) -> HandlerId {
        self.inner.notifications.connect(move |event| {
            if matches!(event.change.kind, TextTagTableChangeKind::Added(_)) {
                callback(event);
            }
        })
    }

    pub fn connect_tag_removed(
        &self,
        callback: impl Fn(&TextTagTableNotification) + 'static,
    ) -> HandlerId {
        self.inner.notifications.connect(move |event| {
            if matches!(event.change.kind, TextTagTableChangeKind::Removed(_)) {
                callback(event);
            }
        })
    }

    pub fn connect_tag_changed(
        &self,
        callback: impl Fn(&TextTagTableNotification) + 'static,
    ) -> HandlerId {
        self.inner.notifications.connect(move |event| {
            if matches!(
                event.change.kind,
                TextTagTableChangeKind::PropertiesChanged { .. }
            ) {
                callback(event);
            }
        })
    }

    /// Disconnect a handler from connect_changed or a connect_tag_* registration.
    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.inner.notifications.disconnect(handler)
    }

    // Buffer peers purge ranges of a removed admission before the table commits.
    pub(crate) fn register_buffer(&self, purge: impl Fn(TextTagHandle) + 'static) -> OwnerId {
        let id = OwnerId::new();
        self.inner.buffers.borrow_mut().push((id, Rc::new(purge)));
        id
    }

    pub(crate) fn unregister_buffer(&self, id: OwnerId) {
        let retired = {
            let mut peers = self.inner.buffers.borrow_mut();
            peers
                .iter()
                .position(|(peer, _)| *peer == id)
                .map(|index| peers.remove(index))
        };
        drop(retired);
    }

    pub(crate) fn connect_synchronize(
        &self,
        callback: impl Fn(&TextTagTableChange) + 'static,
    ) -> HandlerId {
        self.inner.synchronize.connect(callback)
    }

    pub(crate) fn disconnect_synchronize(&self, handler: HandlerId) -> bool {
        self.inner.synchronize.disconnect(handler)
    }

    pub fn set_class(&self, class: Option<Rc<dyn TextTagTableClass>>) {
        let retired = self.inner.class.replace(class);
        drop(retired);
    }

    fn notify(&self, change: TextTagTableChange, tag: TextTag) {
        let entry = match change.kind {
            TextTagTableChangeKind::Removed(handle) => change.before.entry(handle),
            TextTagTableChangeKind::Added(handle)
            | TextTagTableChangeKind::PriorityChanged(handle)
            | TextTagTableChangeKind::PropertiesChanged { handle, .. } => {
                change.after.entry(handle)
            }
        }
        .expect("committed table notification has an original admission")
        .clone();
        self.inner.synchronize.emit(&change);
        let event = TextTagTableNotification { tag, entry, change };
        self.inner.notifications.emit(&event);
        let class = self.inner.class.borrow().clone();
        if let Some(class) = class {
            match event.change.kind {
                TextTagTableChangeKind::Added(_) => class.tag_added(self, &event),
                TextTagTableChangeKind::Removed(_) => class.tag_removed(self, &event),
                TextTagTableChangeKind::PropertiesChanged { .. } => class.tag_changed(self, &event),
                TextTagTableChangeKind::PriorityChanged(_) => {}
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextTagBooleanProperty {
    Editable,
    Invisible,
    Strikethrough,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextTagPropertyAspect {
    Value,
    Set,
}

impl TextTagBooleanProperty {
    pub const fn name(self, aspect: TextTagPropertyAspect) -> &'static str {
        match (self, aspect) {
            (Self::Editable, TextTagPropertyAspect::Value) => "editable",
            (Self::Editable, TextTagPropertyAspect::Set) => "editable-set",
            (Self::Invisible, TextTagPropertyAspect::Value) => "invisible",
            (Self::Invisible, TextTagPropertyAspect::Set) => "invisible-set",
            (Self::Strikethrough, TextTagPropertyAspect::Value) => "strikethrough",
            (Self::Strikethrough, TextTagPropertyAspect::Set) => "strikethrough-set",
        }
    }

    fn stored(self, properties: TextTagProperties) -> Option<bool> {
        match self {
            Self::Editable => properties.editable,
            Self::Invisible => properties.invisible,
            Self::Strikethrough => properties.strikethrough,
        }
    }

    fn assign(self, properties: &mut TextTagProperties, value: Option<bool>) {
        match self {
            Self::Editable => properties.editable = value,
            Self::Invisible => properties.invisible = value,
            Self::Strikethrough => properties.strikethrough = value,
        }
    }

    // Disabling an override retains its stored value, so re-enabling restores it;
    // an unset editable property initially retains true.
    fn value(
        self,
        properties: TextTagProperties,
        retained: TextTagProperties,
    ) -> TextTagBooleanValue {
        TextTagBooleanValue {
            value: self
                .stored(retained)
                .unwrap_or(matches!(self, Self::Editable)),
            is_set: self.stored(properties).is_some(),
        }
    }
}

const TEXT_TAG_BOOLEAN_PROPERTIES: [TextTagBooleanProperty; 3] = [
    TextTagBooleanProperty::Editable,
    TextTagBooleanProperty::Invisible,
    TextTagBooleanProperty::Strikethrough,
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TextTagBooleanValue {
    pub value: bool,
    pub is_set: bool,
}

impl TextTagSnapshot {
    pub fn boolean_property(&self, property: TextTagBooleanProperty) -> TextTagBooleanValue {
        property.value(self.properties, self.retained_properties)
    }
}

impl TextTag {
    pub fn boolean_property(&self, property: TextTagBooleanProperty) -> TextTagBooleanValue {
        self.snapshot().boolean_property(property)
    }

    pub fn set_boolean_property(
        &self,
        property: TextTagBooleanProperty,
        value: bool,
    ) -> Result<(), TextTagError> {
        let mut properties = self.snapshot().properties;
        property.assign(&mut properties, Some(value));
        self.set_properties_forced(properties, Some(property))
    }

    pub fn set_boolean_property_set(
        &self,
        property: TextTagBooleanProperty,
        enabled: bool,
    ) -> Result<(), TextTagError> {
        let image = self.snapshot();
        let mut properties = image.properties;
        property.assign(
            &mut properties,
            enabled.then_some(image.boolean_property(property).value),
        );
        self.set_properties_forced(properties, Some(property))
    }
}

#[derive(Debug)]
pub enum TextTagPropertyError {
    Tag(TextTagError),
    Attribute(TextAttributeError),
}

impl std::fmt::Display for TextTagPropertyError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "text tag property rejected: {self:?}")
    }
}

impl std::error::Error for TextTagPropertyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(match self {
            Self::Tag(error) => error,
            Self::Attribute(error) => error,
        })
    }
}

impl From<TextTagError> for TextTagPropertyError {
    fn from(error: TextTagError) -> Self {
        Self::Tag(error)
    }
}

impl From<TextAttributeError> for TextTagPropertyError {
    fn from(error: TextAttributeError) -> Self {
        Self::Attribute(error)
    }
}

impl TextTag {
    pub fn get_property(&self, name: &str) -> Result<TextTagValue, TextTagPropertyError> {
        let name = canonical_tag_property(name)?;
        if name == "name" {
            return Ok(TextTagValue::Text(
                self.name().as_deref().map(str::to_owned),
            ));
        }
        Ok(self.snapshot().style.get_property(name)?)
    }

    /// Notifications are frozen for the assignment while a detailed observer exists.
    pub fn set_property(
        &self,
        name: &str,
        value: TextTagValue,
    ) -> Result<(), TextTagPropertyError> {
        self.set_property_values(&[TextTagPropertyAssignment {
            name: name.to_owned(),
            value,
        }])
    }

    /// Assign in order under one notify freeze, stopping at the first refusal and keeping
    /// the committed prefix.
    pub fn set_property_values(
        &self,
        values: &[TextTagPropertyAssignment],
    ) -> Result<(), TextTagPropertyError> {
        let frozen = self.inner.notify.observed.get();
        if frozen {
            self.freeze_notify();
        }
        let result = values.iter().try_for_each(|assignment| {
            let name = canonical_tag_property(&assignment.name)?;
            if let Err(error) = self.begin_tag_assignment(name, &assignment.value, frozen) {
                self.notify_refused_assignment(name, &assignment.value);
                return Err(error);
            }
            let result = self.set_property_inner(name, assignment.value.clone());
            self.finish_tag_assignment();
            result
        });
        if frozen {
            self.thaw_notify();
        }
        result
    }

    fn set_property_inner(
        &self,
        name: &str,
        value: TextTagValue,
    ) -> Result<(), TextTagPropertyError> {
        for property in TEXT_TAG_BOOLEAN_PROPERTIES {
            let value_aspect = name == property.name(TextTagPropertyAspect::Value);
            if value_aspect || name == property.name(TextTagPropertyAspect::Set) {
                let TextTagValue::Bool(value) = value else {
                    return Err(TextAttributeError::InvalidValue.into());
                };
                return Ok(if value_aspect {
                    self.set_boolean_property(property, value)
                } else {
                    self.set_boolean_property_set(property, value)
                }?);
            }
        }
        let mut style = (*self.snapshot().style).clone();
        style.set_property(name, value)?;
        Ok(self.commit_style(Rc::new(style), tag_property_affects_size(name))?)
    }
}

fn text_tag_font_property(name: &str) -> Option<&'static str> {
    ["font", "font-desc", "size-points"]
        .into_iter()
        .chain(
            TEXT_TAG_FONT_FIELDS
                .iter()
                .flat_map(|(_, value, set)| [*value, *set]),
        )
        .find(|property| *property == name)
}

// GTK font setters notify companion font fields in this queue order; set-flag setters only
// notify the value they restore.
fn text_tag_font_notification_queue(
    name: &'static str,
    before: &TextFontDescriptionValue,
    after: &TextFontDescriptionValue,
    enabled: bool,
) -> Vec<&'static str> {
    let mut notices = Vec::new();
    let mut queue = |name| {
        if !notices.contains(&name) {
            notices.push(name);
        }
    };
    if matches!(name, "font" | "font-desc") {
        queue("font-desc");
        queue("font");
        for (key, value, _) in TEXT_TAG_FONT_FIELDS {
            if before.is_set(key) || after.is_set(key) {
                queue(value);
                if key == TextAttributeKey::Size {
                    queue("size-points");
                }
            }
        }
        for (key, _, set) in TEXT_TAG_FONT_FIELDS {
            if before.is_set(key) != after.is_set(key) {
                queue(set);
            }
        }
    } else if name.ends_with("-set") {
        if enabled {
            if name == "family-set" && before.description.family.is_none() {
                queue("family");
            }
            if name == "size-set" && before.description.size <= 0 {
                queue("size");
            }
        }
    } else {
        if name == "size" {
            queue("size-points");
        }
        if name == "size-points" {
            queue("size");
        }
        // GTK uses intersection here, unlike replacement's symmetric difference.
        for (key, _, set) in TEXT_TAG_FONT_FIELDS {
            if before.is_set(key) && after.is_set(key) {
                queue(set);
            }
        }
        queue("font-desc");
        queue("font");
    }
    notices
}

fn tag_property_explicit_notifications(
    name: &'static str,
    before: &TextTagStyle,
    after: &TextTagStyle,
    value: &TextTagValue,
) -> Vec<&'static str> {
    if let Some(name) = text_tag_font_property(name) {
        return text_tag_font_notification_queue(
            name,
            &before.font_description_value(),
            &after.font_description_value(),
            matches!(value, TextTagValue::Bool(true)),
        );
    }
    let mut names = Vec::new();
    if let Some((key, set)) = color_property(name) {
        if before.is_set(key) != after.is_set(key) {
            names.push(set);
        }
        if let Some(legacy) = match name {
            "foreground" => Some("foreground-gdk"),
            "background" => Some("background-gdk"),
            "paragraph-background" => Some("paragraph-background-gdk"),
            _ => None,
        } {
            names.push(legacy);
        }
    } else if name == "accumulative-margin" {
        names.push(name);
    } else if let Some(set) = TEXT_TAG_PROPERTY_NAMES
        .iter()
        .copied()
        .find(|property| property.strip_suffix("-set") == Some(name))
    {
        names.push(set);
    }
    names
}

// Color value aliases and their set flags; set-flag names themselves return None.
fn color_property(name: &str) -> Option<(TextAttributeKey, &'static str)> {
    Some(match name {
        "foreground" | "foreground-rgba" | "foreground-gdk" => {
            (TextAttributeKey::Foreground, "foreground-set")
        }
        "background" | "background-rgba" | "background-gdk" => {
            (TextAttributeKey::Background, "background-set")
        }
        "paragraph-background" | "paragraph-background-rgba" | "paragraph-background-gdk" => (
            TextAttributeKey::ParagraphBackground,
            "paragraph-background-set",
        ),
        "underline-rgba" => (TextAttributeKey::UnderlineColor, "underline-rgba-set"),
        "strikethrough-rgba" => (
            TextAttributeKey::StrikethroughColor,
            "strikethrough-rgba-set",
        ),
        _ => return None,
    })
}

pub struct TextTagEvent {
    pub object: Rc<dyn std::any::Any>,
    pub event: crate::gdk_event::GdkEvent,
    pub image: Rc<crate::text_buffer::TextBufferSnapshot>,
    pub iter: crate::text_buffer::TextIter,
}

pub trait TextTagClass {
    fn event(&self, _tag: &TextTag, _event: &TextTagEvent) -> bool {
        false
    }
}

impl TextTag {
    pub fn set_class(&self, class: Option<Rc<dyn TextTagClass>>) {
        let retired = self.inner.class.replace(class);
        drop(retired);
    }

    pub fn connect_event(&self, callback: impl Fn(&TextTagEvent) -> bool + 'static) -> HandlerId {
        self.inner.events.connect(callback)
    }

    pub fn disconnect_event(&self, id: HandlerId) -> bool {
        self.inner.events.disconnect(id)
    }

    /// Handlers run first; the class handler runs only when none handled the event.
    pub fn event(&self, event: &TextTagEvent) -> Result<bool, crate::text_buffer::TextBufferError> {
        event.iter.get_offset(&event.image)?;
        if self.inner.events.emit_handled(event).is_some() {
            return Ok(true);
        }
        let class = self.inner.class.borrow().clone();
        Ok(class.is_some_and(|class| class.event(self, event)))
    }
}

pub trait TextTagTableClass {
    fn tag_added(&self, _table: &TextTagTable, _event: &TextTagTableNotification) {}

    fn tag_changed(&self, _table: &TextTagTable, _event: &TextTagTableNotification) {}

    fn tag_removed(&self, _table: &TextTagTable, _event: &TextTagTableNotification) {}
}

// Preserve the setter's actual GTK invalidation payload, including font-field
// set flags and underline/feature setters that differ from the size-affects query.
fn tag_property_affects_size(name: &str) -> bool {
    matches!(
        name,
        "font"
            | "font-desc"
            | "family"
            | "style"
            | "variant"
            | "weight"
            | "stretch"
            | "size"
            | "size-points"
            | "scale"
            | "scale-set"
            | "pixels-above-lines"
            | "pixels-above-lines-set"
            | "pixels-below-lines"
            | "pixels-below-lines-set"
            | "pixels-inside-wrap"
            | "pixels-inside-wrap-set"
            | "wrap-mode"
            | "wrap-mode-set"
            | "justification"
            | "justification-set"
            | "left-margin"
            | "left-margin-set"
            | "right-margin"
            | "right-margin-set"
            | "indent"
            | "indent-set"
            | "rise"
            | "rise-set"
            | "tabs"
            | "tabs-set"
            | "invisible"
            | "invisible-set"
            | "language-set"
            | "accumulative-margin"
    )
}
