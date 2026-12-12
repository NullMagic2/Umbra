//! Module: hex_toolkit::editable
//! Purpose: Own bounded UTF-8 editing, scalar-index cursor/selection and committed callbacks.
//! Created: 2026-10-05
//! Architecture: EditableBuffer owns shared text and limits; each EditableModel keeps its own
//! endpoints and editing flag and follows the buffer's inserted/deleted/notify signals in
//! connection order, as GtkEntry follows GtkEntryBuffer. An optional EditableClass (Entry)
//! overrides interface methods. Indices are UTF-8 scalars, not graphemes; snapshots are not
//! secure password storage. Provenance: GTK 3.24.52 gtkeditable.c, gtkentrybuffer.c, gtkentry.c,
//! GTK Team, Peter Mattis, Spencer Kimball and Josh MacDonald, LGPL-2.0-or-later.

use crate::entry::{Entry, EntryError};
use crate::identity::OwnerId;
use crate::signal::{HandledSignal, HandlerId, Signal};
use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::{Rc, Weak};

/// Maximum UTF-8 payload bytes, corresponding to GTK's 65,535-byte buffer minus NUL.
pub const MAX_EDITABLE_BYTES: usize = u16::MAX as usize - 1;
/// Maximum configurable character limit, corresponding to GTK's unsigned-short cap.
pub const MAX_EDITABLE_CHARACTERS: usize = u16::MAX as usize;
/// Live models one buffer admits; dropped, retired or detached models are pruned first.
pub const MAX_EDITABLE_ATTACHMENTS: usize = 256;

/// Sealed model identity: issued once per model, never reused and comparable only for equality.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EditableOwnerId(OwnerId);

/// Checked effective-state revision of one model. It advances only when text, endpoints, the
/// editing flag or the maximum length really change; effective no-ops keep it.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct EditableRevision(u64);

impl EditableRevision {
    pub const INITIAL: Self = Self(0);
    pub const MAX: Self = Self(u64::MAX);

    pub const fn value(self) -> u64 {
        self.0
    }

    fn checked_next(self) -> Option<Self> {
        self.0.checked_add(1).map(Self)
    }
}

/// Owner and revision together identify one committed model state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EditableIdentity {
    pub owner: EditableOwnerId,
    pub revision: EditableRevision,
}

/// Model operations whose refusal is retained for callers of infallible signatures.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EditableOperation {
    Text,
    Endpoints,
    EditingPolicy,
    MaximumLength,
    BufferReplacement,
    /// A change relayed from the shared buffer that this model could not mirror.
    BufferMirror,
}

/// Typed refusal kept after a commit refused, with the identity that stayed current.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EditableRefusal {
    pub operation: EditableOperation,
    pub error: EditableError,
    pub identity: EditableIdentity,
}

/// GTK's signed character count over Rust text: negative selects all of it, zero nothing and a
/// positive count the first scalars; scanning stops after the chosen prefix.
pub fn select_scalar_prefix(text: &str, count: i32) -> &str {
    let Ok(limit) = usize::try_from(count) else {
        return text;
    };
    let end = text
        .char_indices()
        .nth(limit)
        .map_or(text.len(), |(byte, _)| byte);
    &text[..end]
}

/// Owned result of a counted two-phase replacement: only the selected requested text is kept,
/// with the deleted and inserted scalar counts the existing gates admitted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EditableBufferReplacement {
    pub requested: String,
    pub deleted: usize,
    pub inserted: usize,
}

/// Phases of one signed maximum-length change (clamped to 0..=65535): the truncating deletion
/// commits first and stays even when the later policy phase refuses.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EditableMaxLengthHistory {
    pub requested: i32,
    pub limit: usize,
    pub previous: usize,
    pub deleted: Option<EditableBufferDeletedText>,
    /// Ok(true) when the limit was assigned, Ok(false) for an equal limit.
    pub policy: Result<bool, EditableError>,
    pub ending: EditableIdentity,
}

/// Report of one buffer acquisition or replacement: the requested buffer, what this call
/// installed, acquisitions nested in its callbacks and the nonforcing buffer at the end.
#[derive(Clone, Debug)]
pub struct EditableBufferAcquisition {
    pub requested: Option<EditableBuffer>,
    pub previous: Option<EditableBuffer>,
    pub installed: Option<EditableBuffer>,
    pub nested: usize,
    pub ending: Option<EditableBuffer>,
    pub outcome: Result<(), EditableError>,
}

/// Sorted half-open Unicode scalar selection. Equal endpoints represent no selection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TextSelection {
    pub start: usize,
    pub end: usize,
}

impl TextSelection {
    pub const fn is_empty(self) -> bool {
        self.start == self.end
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EditableSelectionBounds {
    pub selected: bool,
    pub bounds: TextSelection,
    pub cursor: usize,
    pub anchor: usize,
}

/// Owned text and policy state of one model. Text, count and limit mirror the attached buffer
/// as last seen by this model; cursor and anchor may briefly exceed the text during reentry.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct EditableSnapshot {
    pub text: String,
    pub character_count: usize,
    pub cursor: usize,
    pub selection_anchor: usize,
    /// Whether user text edits are permitted; application edits remain permitted.
    pub editable: bool,
    /// Character limit, with zero meaning no additional limit beyond the byte cap.
    pub max_length: usize,
}

impl EditableSnapshot {
    /// Return sorted bounds while retaining directional endpoints in this snapshot.
    pub fn selection_bounds(&self) -> TextSelection {
        TextSelection {
            start: self.cursor.min(self.selection_anchor),
            end: self.cursor.max(self.selection_anchor),
        }
    }
}

/// Kind of one committed model change; these are not GTK pre-edit signals.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EditableChangeKind {
    Inserted { position: usize, characters: usize },
    Deleted(TextSelection),
    SelectionChanged,
    EditableChanged,
    MaximumLengthChanged,
    BufferReplaced,
    BufferTextNotified,
}

/// Before/after snapshots of one committed change; reentrant edits create separate events.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EditableChange {
    pub kind: EditableChangeKind,
    pub before: EditableSnapshot,
    pub after: EditableSnapshot,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EditableError {
    /// Embedded NUL cannot be represented by the GTK string contract.
    EmbeddedNul,
    MaximumLengthTooLarge,
    /// A deletion or substring range is reversed after endpoint clipping.
    InvertedRange,
    /// A user text edit was requested while editing was disabled.
    ReadOnly,
    InvalidPosition,
    /// The owning widget was destroyed: terminal destroy refuses every later write.
    Destroyed,
    /// The model's revision cannot advance; the commit was refused before publication.
    RevisionExhausted,
    /// The buffer already has MAX_EDITABLE_ATTACHMENTS live models.
    AttachmentLimit,
    /// The model's buffer attachment changed since the operation captured it.
    AttachmentChanged,
    /// A continued revision sequence may not move backwards.
    RevisionRegression,
}

impl fmt::Display for EditableError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "editable: {self:?}")
    }
}

impl std::error::Error for EditableError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EditableEndpointRequest {
    Position(Option<usize>),
    Selection { start: usize, end: Option<usize> },
    SelectionSigned { start: i32, end: i32 },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EditableBufferProperty {
    Text,
    Length,
    MaxLength,
}

/// Postcommit buffer intervals; inserted text holds only the accepted prefix.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EditableBufferInsertedText {
    pub position: usize,
    pub characters: usize,
    pub text: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EditableBufferDeletedText {
    pub position: usize,
    pub characters: usize,
}

#[derive(Clone)]
pub struct EditableBufferReplacementChange {
    pub previous: Option<EditableBuffer>,
    pub current: Option<EditableBuffer>,
}

/// Interceptable insert-text request; handlers may move the position or return true to stop
/// the default insertion.
#[derive(Debug)]
pub struct EditableInsertRequest {
    pub text: String,
    pub position: Cell<usize>,
}

/// Interceptable delete-text request; returning true stops the default deletion.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EditableDeleteRequest {
    pub start: usize,
    pub end: Option<usize>,
}

fn validate_text(text: &str) -> Result<(), EditableError> {
    if text.contains('\0') {
        Err(EditableError::EmbeddedNul)
    } else {
        Ok(())
    }
}

fn byte_index(text: &str, position: usize) -> usize {
    text.char_indices()
        .nth(position)
        .map_or(text.len(), |(byte, _)| byte)
}

/// Longest prefix within both limits, with its scalar count.
fn accepted_prefix(text: &str, character_limit: usize, byte_limit: usize) -> (&str, usize) {
    let mut bytes = 0;
    let mut characters = 0;
    for character in text.chars() {
        if characters == character_limit || character.len_utf8() > byte_limit - bytes {
            break;
        }
        bytes += character.len_utf8();
        characters += 1;
    }
    (&text[..bytes], characters)
}

fn shifted_after_delete(position: usize, start: usize, end: usize) -> usize {
    if position > start {
        position - (position.min(end) - start)
    } else {
        position
    }
}

struct BufferInner {
    text: RefCell<String>,
    length: Cell<usize>,
    max_length: Cell<usize>,
    notify_freezes: Cell<usize>,
    queued: RefCell<Vec<EditableBufferProperty>>,
    property_notify: Signal<EditableBufferProperty>,
    inserted: Signal<EditableBufferInsertedText>,
    deleted: Signal<EditableBufferDeletedText>,
    attachments: RefCell<Vec<Weak<Inner>>>,
}

/// Shared text and limit owner. Models retain it but it retains no model, so observers
/// should capture models weakly. Equality is object identity.
#[derive(Clone)]
pub struct EditableBuffer {
    inner: Rc<BufferInner>,
}

impl PartialEq for EditableBuffer {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.inner, &other.inner)
    }
}

impl fmt::Debug for EditableBuffer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EditableBuffer")
            .field("length", &self.length())
            .field("max_length", &self.get_max_length())
            .finish()
    }
}

#[derive(Clone)]
pub struct WeakEditableBuffer {
    inner: Weak<BufferInner>,
}

impl WeakEditableBuffer {
    pub fn upgrade(&self) -> Option<EditableBuffer> {
        self.inner.upgrade().map(|inner| EditableBuffer { inner })
    }
}

impl EditableBuffer {
    /// Initial text is clipped at the byte cap; embedded NUL is rejected.
    pub fn new(text: &str) -> Result<Self, EditableError> {
        validate_text(text)?;
        let (accepted, length) = accepted_prefix(text, MAX_EDITABLE_CHARACTERS, MAX_EDITABLE_BYTES);
        Ok(Self {
            inner: Rc::new(BufferInner {
                text: RefCell::new(accepted.to_owned()),
                length: Cell::new(length),
                max_length: Cell::new(0),
                notify_freezes: Cell::new(0),
                queued: RefCell::new(Vec::new()),
                property_notify: Signal::new(),
                inserted: Signal::new(),
                deleted: Signal::new(),
                attachments: RefCell::new(Vec::new()),
            }),
        })
    }

    /// gtk_entry_buffer_new(text, count): None makes an empty buffer whatever the count, else
    /// the selected prefix is validated and clipped like new(); no observer runs.
    pub fn new_counted(text: Option<&str>, count: i32) -> Result<Self, EditableError> {
        Self::new(text.map_or("", |text| select_scalar_prefix(text, count)))
    }

    /// Counted insertion: only the selected prefix is validated, then it passes the same
    /// character-limit and byte gates as insert_text.
    pub fn insert_text_counted(
        &self,
        position: usize,
        text: &str,
        count: i32,
    ) -> Result<usize, EditableError> {
        self.insert_text(position, select_scalar_prefix(text, count))
    }

    /// Counted set_text: deletion then insertion of the selected prefix with notifications
    /// coalesced; the report owns only the selected text.
    pub fn set_text_counted(
        &self,
        text: &str,
        count: i32,
    ) -> Result<EditableBufferReplacement, EditableError> {
        let requested = select_scalar_prefix(text, count);
        validate_text(requested)?;
        self.inner
            .notify_freezes
            .set(self.inner.notify_freezes.get() + 1);
        let deleted = self.delete_text(0, None);
        let inserted = self.insert_validated(0, requested);
        self.thaw_notify();
        Ok(EditableBufferReplacement {
            requested: requested.to_owned(),
            deleted: deleted?,
            inserted,
        })
    }

    /// Live models attached to this buffer; direct buffer edits never take a slot.
    pub fn attachment_count(&self) -> usize {
        self.prune_attachments();
        self.inner.attachments.borrow().len()
    }

    fn prune_attachments(&self) {
        let this = Rc::as_ptr(&self.inner);
        self.inner.attachments.borrow_mut().retain(|model| {
            model.upgrade().is_some_and(|model| {
                let attached = model.buffer.try_borrow().map_or(true, |buffer| {
                    buffer
                        .as_ref()
                        .is_some_and(|buffer| Rc::as_ptr(&buffer.inner) == this)
                });
                attached && !model.retired.get()
            })
        });
    }

    fn admit_attachment(&self, model: &Rc<Inner>) -> Result<(), EditableError> {
        self.prune_attachments();
        let mut attachments = self.inner.attachments.borrow_mut();
        if attachments
            .iter()
            .any(|weak| weak.as_ptr() == Rc::as_ptr(model))
        {
            return Ok(());
        }
        if attachments.len() >= MAX_EDITABLE_ATTACHMENTS {
            return Err(EditableError::AttachmentLimit);
        }
        attachments.push(Rc::downgrade(model));
        Ok(())
    }

    fn release_attachment(&self, model: &Rc<Inner>) {
        let model = Rc::as_ptr(model);
        self.inner
            .attachments
            .borrow_mut()
            .retain(|weak| weak.as_ptr() != model);
    }

    pub fn text(&self) -> String {
        self.inner.text.borrow().clone()
    }

    pub fn length(&self) -> usize {
        self.inner.length.get()
    }

    pub fn byte_length(&self) -> usize {
        self.inner.text.borrow().len()
    }

    pub fn get_max_length(&self) -> usize {
        self.inner.max_length.get()
    }

    pub fn downgrade(&self) -> WeakEditableBuffer {
        WeakEditableBuffer {
            inner: Rc::downgrade(&self.inner),
        }
    }

    /// Inserts the prefix admitted by the character limit and byte cap at a clipped position
    /// and returns the inserted scalar count; nothing admitted emits nothing.
    pub fn insert_text(&self, position: usize, text: &str) -> Result<usize, EditableError> {
        validate_text(text)?;
        Ok(self.insert_validated(position, text))
    }

    fn insert_validated(&self, position: usize, text: &str) -> usize {
        let length = self.length();
        let position = position.min(length);
        let maximum = self.get_max_length();
        let allowed = if maximum == 0 {
            MAX_EDITABLE_CHARACTERS
        } else {
            maximum.saturating_sub(length)
        };
        let room = MAX_EDITABLE_BYTES.saturating_sub(self.byte_length());
        let (accepted, characters) = accepted_prefix(text, allowed, room);
        if characters == 0 {
            return 0;
        }
        {
            let mut stored = self.inner.text.borrow_mut();
            let byte = byte_index(&stored, position);
            stored.insert_str(byte, accepted);
        }
        self.inner.length.set(length + characters);
        // The class handler notifies before connected handlers, as GTK's RUN_FIRST closure does.
        self.notify(EditableBufferProperty::Text);
        self.notify(EditableBufferProperty::Length);
        self.inner.inserted.emit(&EditableBufferInsertedText {
            position,
            characters,
            text: accepted.to_owned(),
        });
        characters
    }

    /// Deletes a clipped half-open scalar range (None ends at text end) and returns the
    /// deleted count; a reversed clipped range is rejected.
    pub fn delete_text(&self, start: usize, end: Option<usize>) -> Result<usize, EditableError> {
        let length = self.length();
        let start = start.min(length);
        let end = end.unwrap_or(length).min(length);
        if start > end {
            return Err(EditableError::InvertedRange);
        }
        if start == end {
            return Ok(0);
        }
        {
            let mut stored = self.inner.text.borrow_mut();
            let range = byte_index(&stored, start)..byte_index(&stored, end);
            stored.replace_range(range, "");
        }
        self.inner.length.set(length - (end - start));
        self.notify(EditableBufferProperty::Text);
        self.notify(EditableBufferProperty::Length);
        self.inner.deleted.emit(&EditableBufferDeletedText {
            position: start,
            characters: end - start,
        });
        Ok(end - start)
    }

    /// Deletion then insertion against the post-deletion state, with property notifications
    /// coalesced until both phases finish, as gtk_entry_buffer_set_text does.
    pub fn set_text(&self, text: &str) -> Result<(), EditableError> {
        validate_text(text)?;
        self.inner
            .notify_freezes
            .set(self.inner.notify_freezes.get() + 1);
        self.delete_text(0, None)?;
        self.insert_validated(0, text);
        self.thaw_notify();
        Ok(())
    }

    /// Clamps to 0..=MAX_EDITABLE_CHARACTERS; an equal limit does nothing (GTK 3.24.52), else
    /// excess text is deleted under the old limit, then the limit is assigned and notified.
    pub fn set_max_length_clamped(&self, requested: i32) {
        let maximum = requested.clamp(0, MAX_EDITABLE_CHARACTERS as i32) as usize;
        if maximum == self.get_max_length() {
            return;
        }
        if maximum != 0 && self.length() > maximum {
            // The clipped range cannot be reversed.
            let _ = self.delete_text(maximum, None);
        }
        self.assign_max_length(maximum);
    }

    // The policy phase of a limit change: assign and notify, without truncating.
    fn assign_max_length(&self, maximum: usize) {
        self.inner.max_length.set(maximum);
        self.notify(EditableBufferProperty::MaxLength);
    }

    fn notify(&self, property: EditableBufferProperty) {
        if self.inner.notify_freezes.get() == 0 {
            self.inner.property_notify.emit(&property);
            return;
        }
        let mut queued = self.inner.queued.borrow_mut();
        if !queued.contains(&property) {
            queued.push(property);
        }
    }

    /// Queued notifications are dispatched newest first, matching GObject's thaw order.
    fn thaw_notify(&self) {
        let depth = self.inner.notify_freezes.get() - 1;
        self.inner.notify_freezes.set(depth);
        if depth != 0 {
            return;
        }
        let queued = std::mem::take(&mut *self.inner.queued.borrow_mut());
        for property in queued.into_iter().rev() {
            self.inner.property_notify.emit(&property);
        }
    }

    pub fn connect_property_notify(
        &self,
        callback: impl Fn(&EditableBufferProperty) + 'static,
    ) -> HandlerId {
        self.inner.property_notify.connect(callback)
    }

    pub fn disconnect_property_notify(&self, handler: HandlerId) -> bool {
        self.inner.property_notify.disconnect(handler)
    }

    /// gtk_entry_buffer_emit_inserted_text: the inserted-text emission (class text and length
    /// notifications, then handlers) with this payload as given; the stored text is unchanged.
    pub fn emit_inserted_text(
        &self,
        position: usize,
        text: &str,
        characters: usize,
    ) -> Result<(), EditableError> {
        validate_text(text)?;
        self.notify(EditableBufferProperty::Text);
        self.notify(EditableBufferProperty::Length);
        self.inner.inserted.emit(&EditableBufferInsertedText {
            position,
            characters,
            text: text.to_owned(),
        });
        Ok(())
    }

    /// gtk_entry_buffer_emit_deleted_text: the deleted-text emission with this payload as given;
    /// the stored text is unchanged.
    pub fn emit_deleted_text(&self, position: usize, characters: usize) {
        self.notify(EditableBufferProperty::Text);
        self.notify(EditableBufferProperty::Length);
        self.inner.deleted.emit(&EditableBufferDeletedText {
            position,
            characters,
        });
    }

    /// Observers share connection order with the attached models' endpoint handlers.
    pub fn connect_inserted_text(
        &self,
        callback: impl Fn(&EditableBufferInsertedText) + 'static,
    ) -> HandlerId {
        self.inner.inserted.connect(callback)
    }

    pub fn disconnect_inserted_text(&self, handler: HandlerId) -> bool {
        self.inner.inserted.disconnect(handler)
    }

    pub fn connect_deleted_text(
        &self,
        callback: impl Fn(&EditableBufferDeletedText) + 'static,
    ) -> HandlerId {
        self.inner.deleted.connect(callback)
    }

    pub fn disconnect_deleted_text(&self, handler: HandlerId) -> bool {
        self.inner.deleted.disconnect(handler)
    }
}

/// Interface overrides; Entry implements these to group notifications and reset its input
/// method. Defaults chain to the model's *_default operations.
pub trait EditableClass {
    /// Returns the position after the inserted text.
    fn insert_text(
        &self,
        model: &EditableModel,
        position: usize,
        text: &str,
    ) -> Result<usize, EditableError> {
        model.insert_text_default(position, text)
    }

    fn delete_text(
        &self,
        model: &EditableModel,
        start: usize,
        end: Option<usize>,
    ) -> Result<(), EditableError> {
        model.delete_text_default(start, end)
    }

    fn set_position(&self, model: &EditableModel, position: Option<usize>) {
        model.set_position_default(position);
    }

    fn set_selection_bounds(&self, model: &EditableModel, start: usize, end: Option<usize>) {
        model.select_region_default(start, end);
    }

    /// A negative start selects text end; a negative end means text end.
    fn set_selection_bounds_signed(&self, model: &EditableModel, start: i32, end: i32) {
        let start = usize::try_from(start).unwrap_or_else(|_| model.length());
        self.set_selection_bounds(model, start, usize::try_from(end).ok());
    }

    fn set_editable(&self, model: &EditableModel, editable: bool) {
        model.set_editable_default(editable);
    }

    /// The "changed" class slot: it runs after ordinary handlers and before after handlers;
    /// GTK's own editables leave it empty.
    fn changed(&self, _model: &EditableModel) {}
}

struct DefaultEditableClass;

impl EditableClass for DefaultEditableClass {}

struct Inner {
    state: RefCell<EditableSnapshot>,
    buffer: RefCell<Option<EditableBuffer>>,
    observers: Cell<Option<[HandlerId; 3]>>,
    class: RefCell<Option<Rc<dyn EditableClass>>>,
    insert_request: HandledSignal<EditableInsertRequest>,
    delete_request: HandledSignal<EditableDeleteRequest>,
    buffer_replaced: Signal<EditableBufferReplacementChange>,
    change: Signal<EditableChange>,
    text_changed: Signal<EditableSnapshot>,
    max_length_changed: Signal<EditableChange>,
    canonical_notify: Signal<EditableBufferProperty>,
    /// Emitted when a relayed buffer insertion or deletion has been followed, changed or not.
    buffer_edited: Signal<()>,
    text_change_freezes: Cell<usize>,
    text_change_pending: Cell<bool>,
    canonical_delivery: Cell<bool>,
    editable_property_delivery: Cell<bool>,
    /// Set when the owner's dispose releases the changed handlers; the class slot stops too.
    changed_retired: Cell<bool>,
    /// Set after the owner's dispose; every public write then refuses (terminal destroy).
    retired: Cell<bool>,
    owner: EditableOwnerId,
    revision: Cell<EditableRevision>,
    refusal: Cell<Option<EditableRefusal>>,
    /// Advances on every attach, so a reattached equal buffer is still a new attachment.
    attachment_generation: Cell<u64>,
    acquisition_depth: Cell<usize>,
    nested_acquisitions: Cell<usize>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let (Some(buffer), Some(ids)) = (self.buffer.get_mut().as_ref(), self.observers.get()) {
            disconnect_observers(buffer, ids);
        }
    }
}

fn disconnect_observers(buffer: &EditableBuffer, [inserted, deleted, property]: [HandlerId; 3]) {
    buffer.inner.inserted.disconnect(inserted);
    buffer.inner.deleted.disconnect(deleted);
    buffer.inner.property_notify.disconnect(property);
}

/// Restores a delivery flag after one publication, including nested ones.
struct FlagScope<'a>(&'a Cell<bool>, bool);

impl<'a> FlagScope<'a> {
    fn enter(flag: &'a Cell<bool>, value: bool) -> Self {
        Self(flag, flag.replace(value))
    }
}

impl Drop for FlagScope<'_> {
    fn drop(&mut self) {
        self.0.set(self.1);
    }
}

/// Owning-model "changed" grouping (GTK begin_change/end_change): one emission with the
/// current state when the outermost batch drops, if text changed meanwhile.
pub(crate) struct EditableTextChangeBatch(EditableModel);

impl Drop for EditableTextChangeBatch {
    fn drop(&mut self) {
        self.0.thaw_text_changed();
    }
}

pub(crate) struct EditableTextChangeBlock {
    model: EditableModel,
    handler: HandlerId,
    previous: bool,
}

impl Drop for EditableTextChangeBlock {
    fn drop(&mut self) {
        self.model
            .inner
            .text_changed
            .set_blocked(self.handler, self.previous);
    }
}

/// Scalar-index cursor/selection over a shared buffer; application edits ignore the editable
/// flag, user edits enforce it. Callbacks run outside borrows; use WeakEditableModel in them.
#[derive(Clone)]
pub struct EditableModel {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakEditableModel {
    inner: Weak<Inner>,
}

impl WeakEditableModel {
    pub fn upgrade(&self) -> Option<EditableModel> {
        self.inner.upgrade().map(|inner| EditableModel { inner })
    }
}

impl EditableModel {
    /// Owns a new buffer holding text clipped at the byte cap; embedded NUL is rejected.
    pub fn new(text: &str) -> Result<Self, EditableError> {
        Self::new_with_buffer(&EditableBuffer::new(text)?)
    }

    /// Shares the buffer with endpoints at zero and editing enabled; no callbacks run.
    pub fn new_with_buffer(buffer: &EditableBuffer) -> Result<Self, EditableError> {
        let model = Self::new_without_buffer();
        model.attach(Some(buffer))?;
        Ok(model)
    }

    /// No buffer until one is requested; buffer() then creates an empty one lazily.
    pub fn new_without_buffer() -> Self {
        Self {
            inner: Rc::new(Inner {
                state: RefCell::new(EditableSnapshot {
                    editable: true,
                    ..EditableSnapshot::default()
                }),
                buffer: RefCell::new(None),
                observers: Cell::new(None),
                class: RefCell::new(None),
                insert_request: HandledSignal::new(),
                delete_request: HandledSignal::new(),
                buffer_replaced: Signal::new(),
                change: Signal::new(),
                text_changed: Signal::new(),
                max_length_changed: Signal::new(),
                canonical_notify: Signal::new(),
                buffer_edited: Signal::new(),
                text_change_freezes: Cell::new(0),
                text_change_pending: Cell::new(false),
                canonical_delivery: Cell::new(false),
                editable_property_delivery: Cell::new(false),
                changed_retired: Cell::new(false),
                retired: Cell::new(false),
                owner: EditableOwnerId(OwnerId::new()),
                revision: Cell::new(EditableRevision::INITIAL),
                refusal: Cell::new(None),
                attachment_generation: Cell::new(0),
                acquisition_depth: Cell::new(0),
                nested_acquisitions: Cell::new(0),
            }),
        }
    }

    pub fn identity(&self) -> EditableIdentity {
        EditableIdentity {
            owner: self.inner.owner,
            revision: self.inner.revision.get(),
        }
    }

    /// Continue a revision sequence persisted elsewhere; it may only move forward, and an
    /// exhausted sequence makes every later effective commit refuse.
    pub fn continue_revisions(&self, from: EditableRevision) -> Result<(), EditableError> {
        if from < self.inner.revision.get() {
            return Err(EditableError::RevisionRegression);
        }
        self.inner.revision.set(from);
        Ok(())
    }

    /// The refusal most recently retained by any commit of this model; taking it clears it.
    pub fn take_refusal(&self) -> Option<EditableRefusal> {
        self.inner.refusal.take()
    }

    /// Generation of the current buffer attachment (zero before the first one).
    pub fn attachment_generation(&self) -> u64 {
        self.inner.attachment_generation.get()
    }

    fn refuse(&self, operation: EditableOperation, error: EditableError) -> EditableError {
        self.inner.refusal.set(Some(EditableRefusal {
            operation,
            error,
            identity: self.identity(),
        }));
        error
    }

    // Commits check headroom before any state change, so a refusal publishes nothing.
    fn revision_headroom(&self, operation: EditableOperation) -> Result<(), EditableError> {
        match self.inner.revision.get().checked_next() {
            Some(_) => Ok(()),
            None => Err(self.refuse(operation, EditableError::RevisionExhausted)),
        }
    }

    fn advance_revision(&self, before: &EditableSnapshot) {
        if *self.inner.state.borrow() == *before {
            return;
        }
        if let Some(next) = self.inner.revision.get().checked_next() {
            self.inner.revision.set(next);
        }
    }

    pub fn downgrade(&self) -> WeakEditableModel {
        WeakEditableModel {
            inner: Rc::downgrade(&self.inner),
        }
    }

    /// Replaces the buffer and its observers, mirroring its text and clipping endpoints; no
    /// change publication happens here.
    fn attach(&self, buffer: Option<&EditableBuffer>) -> Result<(), EditableError> {
        if let Some(buffer) = buffer {
            buffer.admit_attachment(&self.inner)?;
        }
        let previous = self.peek_buffer();
        if let (Some(old), Some(ids)) = (previous.as_ref(), self.inner.observers.take()) {
            disconnect_observers(old, ids);
        }
        if let Some(old) = previous.filter(|old| Some(old) != buffer) {
            old.release_attachment(&self.inner);
        }
        let generation = &self.inner.attachment_generation;
        generation.set(generation.get().wrapping_add(1));
        let observers = buffer.map(|buffer| self.observe(buffer));
        self.inner.observers.set(observers);
        *self.inner.buffer.borrow_mut() = buffer.cloned();
        let mirrored = self.mirrored(buffer);
        *self.inner.state.borrow_mut() = mirrored;
        Ok(())
    }

    // The state attaching this buffer (or none) would leave: its text and limits, clipped
    // endpoints and the unchanged editing flag.
    fn mirrored(&self, buffer: Option<&EditableBuffer>) -> EditableSnapshot {
        let mut state = self.snapshot();
        state.text = buffer.map_or_else(String::new, EditableBuffer::text);
        state.character_count = buffer.map_or(0, EditableBuffer::length);
        state.max_length = buffer.map_or(0, EditableBuffer::get_max_length);
        state.cursor = state.cursor.min(state.character_count);
        state.selection_anchor = state.selection_anchor.min(state.character_count);
        state
    }

    fn observe(&self, buffer: &EditableBuffer) -> [HandlerId; 3] {
        let weak = self.downgrade();
        let inserted = buffer.inner.inserted.connect(move |event| {
            if let Some(model) = weak.upgrade() {
                let kind = EditableChangeKind::Inserted {
                    position: event.position,
                    characters: event.characters,
                };
                model.follow_interval(kind, event.position, 0, event.characters);
            }
        });
        let weak = self.downgrade();
        let deleted = buffer.inner.deleted.connect(move |event| {
            if let Some(model) = weak.upgrade() {
                let end = event.position.saturating_add(event.characters);
                let kind = EditableChangeKind::Deleted(TextSelection {
                    start: event.position,
                    end,
                });
                model.follow_interval(kind, event.position, event.characters, 0);
            }
        });
        let weak = self.downgrade();
        let property = buffer.inner.property_notify.connect(move |property| {
            if let Some(model) = weak.upgrade() {
                model.follow_property(*property);
            }
        });
        [inserted, deleted, property]
    }

    fn mirror_buffer(&self) {
        if let Some(buffer) = self.peek_buffer() {
            let mut state = self.inner.state.borrow_mut();
            state.text = buffer.text();
            state.character_count = buffer.length();
            state.max_length = buffer.get_max_length();
        }
    }

    /// GtkEntry's inserted/deleted-text handlers: endpoints strictly after the interval start
    /// shift by the inserted or removed length.
    fn follow_interval(
        &self,
        kind: EditableChangeKind,
        start: usize,
        deleted: usize,
        inserted: usize,
    ) {
        if self
            .revision_headroom(EditableOperation::BufferMirror)
            .is_err()
        {
            return;
        }
        let before = self.snapshot();
        self.mirror_buffer();
        {
            let state = &mut *self.inner.state.borrow_mut();
            for endpoint in [&mut state.cursor, &mut state.selection_anchor] {
                *endpoint = shifted_after_delete(*endpoint, start, start.saturating_add(deleted));
                if *endpoint > start {
                    *endpoint = endpoint.saturating_add(inserted);
                }
            }
        }
        self.advance_revision(&before);
        let event = EditableChange {
            kind,
            before,
            after: self.snapshot(),
        };
        let _canonical = FlagScope::enter(&self.inner.canonical_delivery, true);
        if event.before != event.after {
            self.inner.change.emit(&event);
        }
        self.inner.buffer_edited.emit(&());
    }

    fn follow_property(&self, property: EditableBufferProperty) {
        if self
            .revision_headroom(EditableOperation::BufferMirror)
            .is_err()
        {
            return;
        }
        let before = self.snapshot();
        self.mirror_buffer();
        self.advance_revision(&before);
        let kind = if property == EditableBufferProperty::MaxLength {
            EditableChangeKind::MaximumLengthChanged
        } else {
            EditableChangeKind::BufferTextNotified
        };
        let event = EditableChange {
            kind,
            before,
            after: self.snapshot(),
        };
        let _canonical = FlagScope::enter(&self.inner.canonical_delivery, true);
        match property {
            EditableBufferProperty::Text => self.emit_text_changed(&event.after),
            EditableBufferProperty::MaxLength => self.inner.max_length_changed.emit(&event),
            EditableBufferProperty::Length => {}
        }
        self.inner.canonical_notify.emit(&property);
        if event.before != event.after {
            self.inner.change.emit(&event);
        }
    }

    /// Publishes a change made by this model itself rather than relayed from the buffer.
    fn publish_local(&self, event: &EditableChange) {
        let _canonical = FlagScope::enter(&self.inner.canonical_delivery, false);
        if event.before != event.after {
            self.inner.change.emit(event);
        }
        if event.before.text != event.after.text {
            self.emit_text_changed(&event.after);
        }
        if event.before.max_length != event.after.max_length {
            self.inner.max_length_changed.emit(event);
        }
    }

    pub(crate) fn freeze_text_changed(&self) -> EditableTextChangeBatch {
        let freezes = &self.inner.text_change_freezes;
        freezes.set(freezes.get() + 1);
        EditableTextChangeBatch(self.clone())
    }

    fn thaw_text_changed(&self) {
        let depth = self.inner.text_change_freezes.get() - 1;
        self.inner.text_change_freezes.set(depth);
        if depth == 0 && self.inner.text_change_pending.get() {
            self.dispatch_text_changed(&self.snapshot());
            // GTK clears real_changed after emission, including reentrant groups.
            self.inner.text_change_pending.set(false);
        }
    }

    fn emit_text_changed(&self, snapshot: &EditableSnapshot) {
        if self.inner.text_change_freezes.get() != 0 {
            self.inner.text_change_pending.set(true);
        } else {
            self.dispatch_text_changed(snapshot);
        }
    }

    // RUN_LAST "changed" over the membership at its start: ordinary handlers, the class slot,
    // then after handlers. A disposed owner's model runs neither handlers nor the slot.
    fn dispatch_text_changed(&self, snapshot: &EditableSnapshot) {
        let signal = &self.inner.text_changed;
        let (ordinary, after) = (signal.phase_ids(false), signal.phase_ids(true));
        signal.emit_in(snapshot, &ordinary, |_, ()| false, || false);
        if !self.inner.changed_retired.get() {
            self.class().changed(self);
        }
        signal.emit_in(snapshot, &after, |_, ()| false, || false);
    }

    pub(crate) fn block_text_changed(&self, handler: HandlerId) -> Option<EditableTextChangeBlock> {
        let previous = self.inner.text_changed.replace_blocked(handler, true)?;
        Some(EditableTextChangeBlock {
            model: self.clone(),
            handler,
            previous,
        })
    }

    /// True while a buffer-relayed change is being delivered; its owner then leaves text
    /// property notifications to connect_buffer_notify.
    pub(crate) fn canonical_buffer_delivery(&self) -> bool {
        self.inner.canonical_delivery.get()
    }

    /// The end of each relayed buffer insertion or deletion (GtkEntry's inserted/deleted-text
    /// handlers run at this point, after the buffer's text and length notifications).
    pub(crate) fn connect_buffer_edited(&self, callback: impl Fn() + 'static) -> HandlerId {
        self.inner.buffer_edited.connect(move |()| callback())
    }

    pub(crate) fn connect_buffer_notify(
        &self,
        callback: impl Fn(&EditableBufferProperty) + 'static,
    ) -> HandlerId {
        self.inner.canonical_notify.connect(callback)
    }

    pub fn set_class(&self, class: Option<Rc<dyn EditableClass>>) {
        let retired = self.inner.class.replace(class);
        drop(retired);
    }

    /// The owner's dispose: GObject destroys every handler of the insert-text, delete-text
    /// and changed signals, so none runs for edits after destruction.
    pub(crate) fn retire_signal_handlers(&self) {
        self.inner.changed_retired.set(true);
        self.inner.insert_request.disconnect_all();
        self.inner.delete_request.disconnect_all();
        self.inner.text_changed.disconnect_all();
    }

    /// End of the owner's dispose: later writes refuse (unit setters do nothing) and every
    /// registry is released, so even edits of the attached buffer reach no handler.
    pub(crate) fn retire_owner(&self) {
        self.inner.retired.set(true);
        self.inner.change.disconnect_all();
        self.inner.max_length_changed.disconnect_all();
        self.inner.buffer_replaced.disconnect_all();
        self.inner.canonical_notify.disconnect_all();
        self.inner.buffer_edited.disconnect_all();
    }

    fn ensure_owner_live(&self) -> Result<(), EditableError> {
        if self.inner.retired.get() {
            Err(EditableError::Destroyed)
        } else {
            Ok(())
        }
    }

    /// The installed interface implementation (the default one when none is set), so a
    /// replacement class can chain to it.
    pub fn class(&self) -> Rc<dyn EditableClass> {
        self.inner
            .class
            .borrow()
            .clone()
            .unwrap_or_else(|| Rc::new(DefaultEditableClass))
    }

    pub fn snapshot(&self) -> EditableSnapshot {
        self.inner.state.borrow().clone()
    }

    pub fn text(&self) -> String {
        self.peek_buffer().map_or_else(
            || self.inner.state.borrow().text.clone(),
            |buffer| buffer.text(),
        )
    }

    pub fn length(&self) -> usize {
        self.peek_buffer().map_or_else(
            || self.inner.state.borrow().character_count,
            |buffer| buffer.length(),
        )
    }

    pub fn get_position(&self) -> usize {
        self.inner.state.borrow().cursor
    }

    /// Sorted half-open selection bounds, equal if nothing is selected.
    pub fn selection_bounds(&self) -> TextSelection {
        self.inner.state.borrow().selection_bounds()
    }

    pub fn get_selection_bounds(&self) -> EditableSelectionBounds {
        let state = self.inner.state.borrow();
        let bounds = state.selection_bounds();
        EditableSelectionBounds {
            selected: !bounds.is_empty(),
            bounds,
            cursor: state.cursor,
            anchor: state.selection_anchor,
        }
    }

    pub fn get_editable(&self) -> bool {
        self.inner.state.borrow().editable
    }

    /// The character limit; zero means only the byte cap applies.
    pub fn get_max_length(&self) -> usize {
        self.peek_buffer()
            .map_or(0, |buffer| buffer.get_max_length())
    }

    /// Owned substring at clipped scalar endpoints; None ends at text end.
    pub fn get_chars(&self, start: usize, end: Option<usize>) -> Result<String, EditableError> {
        let text = self.buffer()?.text();
        let length = text.chars().count();
        let start = start.min(length);
        let end = end.unwrap_or(length).min(length);
        if start > end {
            return Err(EditableError::InvertedRange);
        }
        Ok(text[byte_index(&text, start)..byte_index(&text, end)].to_owned())
    }

    /// RUN_LAST insert-text: handlers may move or stop it, the class inserts, then after handlers
    /// see the position after the text (GTK's in-out pointer), which is returned.
    pub fn insert_text(&self, position: usize, text: &str) -> Result<usize, EditableError> {
        self.ensure_owner_live()?;
        validate_text(text)?;
        self.revision_headroom(EditableOperation::Text)?;
        let request = EditableInsertRequest {
            text: text.to_owned(),
            position: Cell::new(position),
        };
        let signal = &self.inner.insert_request;
        if signal.emit_phase_handled(&request, false) {
            return Ok(request.position.get());
        }
        let end = self
            .class()
            .insert_text(self, request.position.get(), text)?;
        request.position.set(end);
        signal.emit_phase_handled(&request, true);
        Ok(request.position.get())
    }

    /// The RUN_LAST delete-text emission: ordinary handlers, the class deletion, then after
    /// handlers with the same range.
    pub fn delete_text(&self, start: usize, end: Option<usize>) -> Result<(), EditableError> {
        self.ensure_owner_live()?;
        self.revision_headroom(EditableOperation::Text)?;
        let request = EditableDeleteRequest { start, end };
        let signal = &self.inner.delete_request;
        if signal.emit_phase_handled(&request, false) {
            return Ok(());
        }
        self.class().delete_text(self, start, end)?;
        signal.emit_phase_handled(&request, true);
        Ok(())
    }

    /// Inserts at a clipped index through the buffer; read-only does not block it. As GTK's
    /// in-out position, the requested (unclipped) position advances by the inserted count.
    pub fn insert_text_default(&self, position: usize, text: &str) -> Result<usize, EditableError> {
        self.ensure_owner_live()?;
        let buffer = self.buffer()?;
        let inserted = buffer.insert_text(position.min(buffer.length()), text)?;
        Ok(position.saturating_add(inserted))
    }

    /// An end before the start deletes to the text end: GTK passes end - start to the buffer,
    /// whose negative count means "to the end".
    pub fn delete_text_default(
        &self,
        start: usize,
        end: Option<usize>,
    ) -> Result<(), EditableError> {
        self.ensure_owner_live()?;
        let end = end.filter(|end| *end >= start);
        self.buffer()?.delete_text(start, end).map(drop)
    }

    pub fn connect_insert_text(
        &self,
        callback: impl Fn(&EditableInsertRequest) -> bool + 'static,
    ) -> HandlerId {
        self.inner.insert_request.connect(callback)
    }

    /// g_signal_connect_after: runs after the class insertion; returning true stops the
    /// remaining after handlers.
    pub fn connect_insert_text_after(
        &self,
        callback: impl Fn(&EditableInsertRequest) -> bool + 'static,
    ) -> HandlerId {
        self.inner.insert_request.connect_after(callback)
    }

    pub fn disconnect_insert_text(&self, handler: HandlerId) -> bool {
        self.inner.insert_request.disconnect(handler)
    }

    pub fn connect_delete_text(
        &self,
        callback: impl Fn(&EditableDeleteRequest) -> bool + 'static,
    ) -> HandlerId {
        self.inner.delete_request.connect(callback)
    }

    pub fn connect_delete_text_after(
        &self,
        callback: impl Fn(&EditableDeleteRequest) -> bool + 'static,
    ) -> HandlerId {
        self.inner.delete_request.connect_after(callback)
    }

    pub fn disconnect_delete_text(&self, handler: HandlerId) -> bool {
        self.inner.delete_request.disconnect(handler)
    }

    /// Deletes the selected text through the interface; an empty selection is a no-op.
    pub fn delete_selection(&self) -> Result<(), EditableError> {
        self.ensure_owner_live()?;
        let selection = self.get_selection_bounds();
        if !selection.selected {
            return Ok(());
        }
        self.delete_text(selection.bounds.start, Some(selection.bounds.end))
    }

    /// Sets the cursor through the class and clears the selection; None selects text end.
    pub fn set_position(&self, position: Option<usize>) {
        if self.ensure_owner_live().is_err() {
            return;
        }
        self.class().set_position(self, position);
    }

    /// Keeps start as anchor and end as cursor through the class; None ends at text end.
    pub fn select_region(&self, start: usize, end: Option<usize>) {
        if self.ensure_owner_live().is_err() {
            return;
        }
        self.class().set_selection_bounds(self, start, end);
    }

    pub fn select_region_signed(&self, start: i32, end: i32) {
        if self.ensure_owner_live().is_err() {
            return;
        }
        self.class().set_selection_bounds_signed(self, start, end);
    }

    pub fn set_position_default(&self, position: Option<usize>) {
        if self.ensure_owner_live().is_err() {
            return;
        }
        let length = self.lazy_length();
        let position = position.unwrap_or(length).min(length);
        let _ = self.assign_endpoint_positions(position, position);
    }

    pub fn select_region_default(&self, start: usize, end: Option<usize>) {
        if self.ensure_owner_live().is_err() {
            return;
        }
        let length = self.lazy_length();
        let cursor = end.unwrap_or(length).min(length);
        let _ = self.assign_endpoint_positions(cursor, start.min(length));
    }

    pub(crate) fn select_region_signed_default(&self, start: i32, end: i32) {
        DefaultEditableClass.set_selection_bounds_signed(self, start, end);
    }

    /// Endpoint defaults resolve against the buffer, creating it as GtkEntry does.
    fn lazy_length(&self) -> usize {
        self.buffer().map_or(0, |buffer| buffer.length())
    }

    /// Owners resolve and clamp endpoints first; literal positions are kept across reentry and
    /// may briefly exceed the text, never the character domain.
    pub(crate) fn assign_endpoint_positions(
        &self,
        cursor: usize,
        anchor: usize,
    ) -> Result<(), EditableError> {
        self.ensure_owner_live()?;
        if cursor > MAX_EDITABLE_CHARACTERS || anchor > MAX_EDITABLE_CHARACTERS {
            return Err(EditableError::InvalidPosition);
        }
        let before = self.snapshot();
        if before.cursor != cursor || before.selection_anchor != anchor {
            self.revision_headroom(EditableOperation::Endpoints)?;
        }
        {
            let mut state = self.inner.state.borrow_mut();
            state.cursor = cursor;
            state.selection_anchor = anchor;
        }
        self.advance_revision(&before);
        self.publish_local(&EditableChange {
            kind: EditableChangeKind::SelectionChanged,
            before,
            after: self.snapshot(),
        });
        Ok(())
    }

    /// Changes the user editing flag through the class; text and selection are unchanged.
    pub fn set_editable(&self, editable: bool) {
        if self.ensure_owner_live().is_err() {
            return;
        }
        self.class().set_editable(self, editable);
    }

    pub fn set_editable_default(&self, editable: bool) {
        if self.ensure_owner_live().is_err() {
            return;
        }
        if let Ok(event) = self.commit_editable(editable) {
            self.publish_editable(&event, false);
        }
    }

    pub(crate) fn commit_editable(&self, editable: bool) -> Result<EditableChange, EditableError> {
        self.ensure_owner_live()?;
        let before = self.snapshot();
        if before.editable != editable {
            self.revision_headroom(EditableOperation::EditingPolicy)?;
        }
        self.inner.state.borrow_mut().editable = editable;
        self.advance_revision(&before);
        Ok(EditableChange {
            kind: EditableChangeKind::EditableChanged,
            before,
            after: self.snapshot(),
        })
    }

    /// True while the owner publishes its own editable-property change.
    pub(crate) fn editable_property_delivery(&self) -> bool {
        self.inner.editable_property_delivery.get()
    }

    pub(crate) fn publish_editable(&self, event: &EditableChange, owner_property: bool) {
        let _owner = FlagScope::enter(&self.inner.editable_property_delivery, owner_property);
        self.publish_local(event);
    }

    /// Sets the buffer's character limit (zero means none) with GTK's truncation order; a
    /// refused policy phase is returned after the committed truncation.
    pub fn set_max_length(&self, max_length: usize) -> Result<(), EditableError> {
        self.ensure_owner_live()?;
        if max_length > MAX_EDITABLE_CHARACTERS {
            return Err(EditableError::MaximumLengthTooLarge);
        }
        self.set_max_length_signed(max_length as i32)?
            .policy
            .map(drop)
    }

    /// gtk_entry_buffer_set_max_length in two phases: truncation commits first; the limit follows
    /// only for a live model on the same attachment with revision headroom, else it refuses.
    pub fn set_max_length_signed(
        &self,
        requested: i32,
    ) -> Result<EditableMaxLengthHistory, EditableError> {
        self.ensure_owner_live()?;
        self.revision_headroom(EditableOperation::MaximumLength)?;
        let buffer = self.buffer()?;
        let generation = self.attachment_generation();
        let limit = requested.clamp(0, MAX_EDITABLE_CHARACTERS as i32) as usize;
        let previous = buffer.get_max_length();
        let mut history = EditableMaxLengthHistory {
            requested,
            limit,
            previous,
            deleted: None,
            policy: Ok(false),
            ending: self.identity(),
        };
        if limit == previous {
            return Ok(history);
        }
        if limit != 0 && buffer.length() > limit {
            let characters = buffer.delete_text(limit, None)?;
            history.deleted = Some(EditableBufferDeletedText {
                position: limit,
                characters,
            });
        }
        history.policy = self.admit_policy_phase(&buffer, generation).map(|()| {
            buffer.assign_max_length(limit);
            true
        });
        history.ending = self.identity();
        Ok(history)
    }

    fn admit_policy_phase(
        &self,
        buffer: &EditableBuffer,
        generation: u64,
    ) -> Result<(), EditableError> {
        let operation = EditableOperation::MaximumLength;
        if self.inner.retired.get() {
            return Err(self.refuse(operation, EditableError::Destroyed));
        }
        let attached = self.peek_buffer().as_ref() == Some(buffer);
        if !attached || self.attachment_generation() != generation {
            return Err(self.refuse(operation, EditableError::AttachmentChanged));
        }
        self.revision_headroom(operation)
    }

    /// Application replacement through the buffer, grouped into one text-changed emission;
    /// endpoints end at zero.
    pub fn set_text(&self, text: &str) -> Result<(), EditableError> {
        self.ensure_owner_live()?;
        validate_text(text)?;
        self.revision_headroom(EditableOperation::Text)?;
        let buffer = self.buffer()?;
        let _batch = self.freeze_text_changed();
        buffer.set_text(text)
    }

    /// Inserts user text at the cursor without removing the selection; both endpoints end after
    /// the accepted prefix.
    pub fn insert_at_cursor(&self, text: &str) -> Result<(), EditableError> {
        self.ensure_owner_live()?;
        validate_text(text)?;
        if !self.get_editable() {
            return Err(EditableError::ReadOnly);
        }
        self.revision_headroom(EditableOperation::Text)?;
        let buffer = self.buffer()?;
        let position = self.get_position().min(buffer.length());
        let _batch = self.freeze_text_changed();
        let end = position + buffer.insert_text(position, text)?;
        self.assign_endpoint_positions(end, end)
    }

    /// One user edit replacing the sorted selection or inserting at the cursor.
    pub fn replace_selection(&self, text: &str) -> Result<(), EditableError> {
        self.replace_selection_with_overwrite(text, None)
    }

    /// gtk_entry_enter_text: one grouped edit deletes the selection or resolved overwrite span,
    /// then inserts, both through the delete-text/insert-text requests and class handlers.
    pub(crate) fn replace_selection_with_overwrite(
        &self,
        text: &str,
        overwrite_end: Option<usize>,
    ) -> Result<(), EditableError> {
        self.ensure_owner_live()?;
        validate_text(text)?;
        if !self.get_editable() {
            return Err(EditableError::ReadOnly);
        }
        let buffer = self.buffer()?;
        let selection = self.selection_bounds();
        let mut end = selection.end;
        if let (true, Some(boundary)) = (selection.is_empty(), overwrite_end) {
            if boundary < selection.start || boundary > buffer.length() {
                return Err(EditableError::InvertedRange);
            }
            end = boundary;
        }
        let _batch = self.freeze_text_changed();
        if end > selection.start {
            self.delete_text(selection.start, Some(end))?;
        }
        let position = selection.start.min(buffer.length());
        let end = self.insert_text(position, text)?;
        self.assign_endpoint_positions(end, end)
    }

    /// Deletes the selection, or one scalar before an empty selection; read-only rejects.
    pub fn delete_backward(&self) -> Result<(), EditableError> {
        self.delete_user_relative(true)
    }

    /// Deletes the selection, or one scalar after an empty selection; read-only rejects.
    pub fn delete_forward(&self) -> Result<(), EditableError> {
        self.delete_user_relative(false)
    }

    fn delete_user_relative(&self, backward: bool) -> Result<(), EditableError> {
        self.ensure_owner_live()?;
        if !self.get_editable() {
            return Err(EditableError::ReadOnly);
        }
        let buffer = self.buffer()?;
        let TextSelection { mut start, mut end } = self.selection_bounds();
        if start == end {
            if backward {
                start = start.saturating_sub(1);
            } else {
                end = (end + 1).min(buffer.length());
            }
        }
        let _batch = self.freeze_text_changed();
        if end > start {
            self.delete_text(start, Some(end))?;
        }
        self.assign_endpoint_positions(start, start)
    }

    pub fn peek_buffer(&self) -> Option<EditableBuffer> {
        self.inner.buffer.borrow().clone()
    }

    /// Returns the buffer, attaching a new empty one when none is set.
    pub fn buffer(&self) -> Result<EditableBuffer, EditableError> {
        if self.inner.acquisition_depth.get() != 0 {
            let nested = &self.inner.nested_acquisitions;
            nested.set(nested.get() + 1);
        }
        if let Some(buffer) = self.peek_buffer() {
            return Ok(buffer);
        }
        let buffer = EditableBuffer::new("")?;
        self.set_buffer_optional(Some(&buffer))?;
        Ok(self.peek_buffer().unwrap_or(buffer))
    }

    /// Adopts the buffer (or none), clipping endpoints and publishing changed state; replacing a
    /// prior buffer then resets the cursor to zero through the class, as GtkEntry does.
    pub fn set_buffer_optional(
        &self,
        buffer: Option<&EditableBuffer>,
    ) -> Result<(), EditableError> {
        self.ensure_owner_live()?;
        if self.replace_buffer_checked(buffer)?.is_some() {
            self.buffer()?;
            self.set_position(Some(0));
        }
        Ok(())
    }

    /// Lazy acquisition with a report: an existing buffer is returned untouched, else one is
    /// created and installed; nested acquisitions in its callbacks are counted.
    pub fn acquire_buffer(&self) -> EditableBufferAcquisition {
        let previous = self.peek_buffer();
        self.reported_acquisition(None, previous.clone(), || match previous {
            Some(_) => Ok(None),
            None => {
                let buffer = EditableBuffer::new("")?;
                self.set_buffer_optional(Some(&buffer))?;
                Ok(Some(buffer))
            }
        })
    }

    /// set_buffer_optional with a report. None installs nothing itself; the cursor reset then
    /// acquires a fresh buffer lazily, counted as a nested acquisition.
    pub fn set_buffer_reported(
        &self,
        buffer: Option<&EditableBuffer>,
    ) -> EditableBufferAcquisition {
        let previous = self.peek_buffer();
        self.reported_acquisition(buffer.cloned(), previous, || {
            self.set_buffer_optional(buffer)?;
            Ok(buffer.cloned())
        })
    }

    fn reported_acquisition(
        &self,
        requested: Option<EditableBuffer>,
        previous: Option<EditableBuffer>,
        acquire: impl FnOnce() -> Result<Option<EditableBuffer>, EditableError>,
    ) -> EditableBufferAcquisition {
        let depth = &self.inner.acquisition_depth;
        let nested_before = self.inner.nested_acquisitions.replace(0);
        depth.set(depth.get() + 1);
        let result = acquire();
        depth.set(depth.get() - 1);
        let nested = self.inner.nested_acquisitions.get();
        let outer = depth.get() != 0;
        let carried = nested_before + if outer { nested + 1 } else { 0 };
        self.inner.nested_acquisitions.set(carried);
        let (installed, outcome) = match result {
            Ok(installed) => (installed, Ok(())),
            Err(error) => (None, Err(error)),
        };
        EditableBufferAcquisition {
            requested,
            previous,
            installed,
            nested,
            ending: self.peek_buffer(),
            outcome,
        }
    }

    /// Adopt the buffer and publish the replacement without moving the cursor; returns the
    /// previous buffer. A retired model keeps its buffer and returns None.
    pub fn replace_buffer(&self, buffer: Option<&EditableBuffer>) -> Option<EditableBuffer> {
        self.replace_buffer_checked(buffer).unwrap_or(None)
    }

    /// replace_buffer with refusals as errors: a destroyed owner, a full buffer membership
    /// or an exhausted revision change nothing.
    pub fn replace_buffer_checked(
        &self,
        buffer: Option<&EditableBuffer>,
    ) -> Result<Option<EditableBuffer>, EditableError> {
        self.ensure_owner_live()?;
        let previous = self.peek_buffer();
        let before = self.snapshot();
        let operation = EditableOperation::BufferReplacement;
        if self.mirrored(buffer) != before {
            self.revision_headroom(operation)?;
        }
        self.attach(buffer)
            .map_err(|error| self.refuse(operation, error))?;
        self.advance_revision(&before);
        self.publish_local(&EditableChange {
            kind: EditableChangeKind::BufferReplaced,
            before,
            after: self.snapshot(),
        });
        self.inner
            .buffer_replaced
            .emit(&EditableBufferReplacementChange {
                previous: previous.clone(),
                current: buffer.cloned(),
            });
        Ok(previous)
    }

    pub fn connect_buffer_replaced(
        &self,
        callback: impl Fn(&EditableBufferReplacementChange) + 'static,
    ) -> HandlerId {
        self.inner.buffer_replaced.connect(callback)
    }

    pub fn disconnect_buffer_replaced(&self, handler: HandlerId) -> bool {
        self.inner.buffer_replaced.disconnect(handler)
    }

    /// Observes committed state changes, not GTK pre-edit interception.
    pub fn connect_change(&self, callback: impl Fn(&EditableChange) + 'static) -> HandlerId {
        self.inner.change.connect(callback)
    }

    pub fn disconnect_change(&self, id: HandlerId) -> bool {
        self.inner.change.disconnect(id)
    }

    pub fn connect_max_length_changed(
        &self,
        callback: impl Fn(&EditableChange) + 'static,
    ) -> HandlerId {
        self.inner.max_length_changed.connect(callback)
    }

    pub fn disconnect_max_length_changed(&self, id: HandlerId) -> bool {
        self.inner.max_length_changed.disconnect(id)
    }

    /// GTK "changed": ungrouped payloads carry the source state; a batch emits once with the
    /// current state when it ends.
    pub fn connect_text_changed(
        &self,
        callback: impl Fn(&EditableSnapshot) + 'static,
    ) -> HandlerId {
        self.inner.text_changed.connect(callback)
    }

    /// g_signal_connect_after on "changed": runs after the class changed slot.
    pub fn connect_text_changed_after(
        &self,
        callback: impl Fn(&EditableSnapshot) + 'static,
    ) -> HandlerId {
        self.inner.text_changed.connect_after(callback)
    }

    pub fn disconnect_text_changed(&self, id: HandlerId) -> bool {
        self.inner.text_changed.disconnect(id)
    }

    /// g_signal_handler_block or unblock of a "changed" handler; false when it is absent.
    pub fn set_text_changed_blocked(&self, id: HandlerId, blocked: bool) -> bool {
        self.inner.text_changed.set_blocked(id, blocked)
    }
}

/// Clipboard actions belong to the concrete editable widget; these dispatch to its Entry.
pub trait EditableClipboard {
    fn clipboard_entry(&self) -> Entry;

    fn copy_clipboard(&self) -> Result<(), EntryError> {
        self.clipboard_entry().copy_clipboard()
    }

    fn cut_clipboard(&self) -> Result<(), EntryError> {
        self.clipboard_entry().cut_clipboard()
    }

    fn paste_clipboard(&self) -> Result<(), EntryError> {
        self.clipboard_entry().paste_clipboard()
    }
}

impl EditableClipboard for Entry {
    fn clipboard_entry(&self) -> Entry {
        self.clone()
    }
}

impl EditableClipboard for crate::spin_button::SpinButton {
    fn clipboard_entry(&self) -> Entry {
        self.entry()
    }
}

impl EditableClipboard for crate::search_entry::SearchEntry {
    fn clipboard_entry(&self) -> Entry {
        self.entry().clone()
    }
}
