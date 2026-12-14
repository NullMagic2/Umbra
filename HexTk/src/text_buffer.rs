//! Module: hex_toolkit::text_buffer
//! Purpose: Own multiline UTF-8 text, gravity marks, tag ranges and checked coordinates.
//! Created: 2026-10-06
//! Architecture: Immutable documents and historical changes share Rc storage; OwnerId scopes
//! marks/iterators; operation signals precede class defaults while change signals follow complete
//! commits.
//! Provenance: GTK 3.24.52 gtktextbuffer.c/.h, gtktextbtree.c, gtktextiter.c (GTK Team and GTK
//! authors, LGPL-2.0-or-later); independent Rust translation. Unicode16 logical cursor boundaries
//! are shared with editing widgets; native IME composition, visual bidi movement and shaping remain
//! separate.

use crate::editable::TextSelection;
use crate::identity::OwnerId;
use crate::image::ImagePixels;
use crate::signal::{HandlerId, Signal};
use crate::text_attributes::{
    TextAttributeError, TextAttributes, TextAttributesValues, resolve_text_attributes,
};
use crate::text_tag::{
    TextTag, TextTagEntry, TextTagError, TextTagHandle, TextTagProperties, TextTagTable,
    TextTagTableSnapshot,
};
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::Arc;

/// Name of the protected right-gravity insertion mark.
pub const TEXT_INSERT_MARK: &str = "insert";
/// Name of the protected right-gravity selection anchor.
pub const TEXT_SELECTION_BOUND_MARK: &str = "selection_bound";

/// Nonempty half-open scalar range belonging to an exact table admission.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TextTagRange {
    pub tag: TextTagHandle,
    pub range: TextSelection,
}

const INITIAL_INSERT_MARK_ID: u64 = 1;
const INITIAL_SELECTION_MARK_ID: u64 = INITIAL_INSERT_MARK_ID + 1;
const INITIAL_NEXT_MARK_ID: u64 = INITIAL_SELECTION_MARK_ID + 1;
const PARAGRAPH_SEPARATOR: char = '\u{2029}';
const TEXT_OBJECT_REPLACEMENT: &str = "\u{fffc}";

/// Placement relative to insertion at a mark's exact scalar position.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextMarkGravity {
    /// Stay before the inserted text.
    Left,
    /// Move after the inserted text.
    Right,
}

/// Nonreused buffer-scoped mark identity. Removal permanently invalidates it;
/// recreating the same name receives a different identity.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct TextMarkHandle {
    owner: OwnerId,
    id: u64,
}

/// Mark state recorded in one immutable buffer image.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextMarkSnapshot {
    pub handle: TextMarkHandle,
    pub name: Option<Rc<str>>,
    pub gravity: TextMarkGravity,
    /// Unicode scalar position, including the end position.
    pub offset: usize,
    pub visible: bool,
}

struct MarkState {
    name: Option<Rc<str>>,
    gravity: TextMarkGravity,
    visible: bool,
    admission: Option<(WeakTextBuffer, TextMarkHandle)>,
    notify: Signal<&'static str>,
}

/// GtkTextMark's properties, both construct-only: "name" and "left-gravity".
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TextMarkPropertyValue {
    Name(Option<Rc<str>>),
    LeftGravity(bool),
}

/// Reference-counted mark body, distinct from each buffer admission; an attached buffer owns it and
/// the body points back weakly. Removal keeps name, gravity and visibility readable by owners.
#[derive(Clone)]
pub struct TextMark {
    inner: Rc<RefCell<MarkState>>,
}

impl PartialEq for TextMark {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.inner, &other.inner)
    }
}

impl Eq for TextMark {}

#[derive(Clone)]
pub struct WeakTextMark {
    inner: Weak<RefCell<MarkState>>,
}

impl WeakTextMark {
    pub fn upgrade(&self) -> Option<TextMark> {
        self.inner.upgrade().map(|inner| TextMark { inner })
    }
}

impl std::fmt::Debug for TextMark {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TextMark")
            .field("name", &self.get_name())
            .field("gravity", &self.gravity())
            .field("visible", &self.get_visible())
            .field("placement", &self.placement())
            .finish()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextMarkNotificationKind {
    Set,
    Deleted,
}

/// Mark-set/mark-deleted event; placement and location describe the committed image.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextMarkNotification {
    pub kind: TextMarkNotificationKind,
    pub mark: TextMark,
    pub placement: TextMarkSnapshot,
    pub location: Option<TextIter>,
}

impl TextMark {
    pub fn new(name: Option<&str>, left_gravity: bool) -> Self {
        let gravity = if left_gravity {
            TextMarkGravity::Left
        } else {
            TextMarkGravity::Right
        };
        Self::from_parts(name.map(Rc::from), gravity, false)
    }

    fn from_parts(name: Option<Rc<str>>, gravity: TextMarkGravity, visible: bool) -> Self {
        Self {
            inner: Rc::new(RefCell::new(MarkState {
                name,
                gravity,
                visible,
                admission: None,
                notify: Signal::new(),
            })),
        }
    }

    pub fn property(&self, name: &str) -> Result<TextMarkPropertyValue, TextBufferError> {
        match name {
            "name" => Ok(TextMarkPropertyValue::Name(self.get_name())),
            "left-gravity" => Ok(TextMarkPropertyValue::LeftGravity(self.get_left_gravity())),
            _ => Err(TextBufferError::UnknownProperty),
        }
    }

    /// g_object_set refuses both construct-only properties after construction: the mark keeps
    /// its name and gravity and notifies nothing.
    pub fn set_property(
        &self,
        name: &str,
        _value: TextMarkPropertyValue,
    ) -> Result<(), TextBufferError> {
        match name {
            "name" | "left-gravity" => Err(TextBufferError::ConstructOnly),
            _ => Err(TextBufferError::UnknownProperty),
        }
    }

    /// Property notifications by name; both properties are construct-only, so GTK emits none
    /// after construction.
    pub fn connect_notify(&self, callback: impl Fn(&&'static str) + 'static) -> HandlerId {
        let notify = self.inner.borrow().notify.clone();
        notify.connect(callback)
    }

    pub fn disconnect_notify(&self, handler: HandlerId) -> bool {
        let notify = self.inner.borrow().notify.clone();
        notify.disconnect(handler)
    }

    pub fn downgrade(&self) -> WeakTextMark {
        WeakTextMark {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn get_name(&self) -> Option<Rc<str>> {
        self.inner.borrow().name.clone()
    }

    pub fn gravity(&self) -> TextMarkGravity {
        self.inner.borrow().gravity
    }

    pub fn get_left_gravity(&self) -> bool {
        self.gravity() == TextMarkGravity::Left
    }

    pub fn get_visible(&self) -> bool {
        self.inner.borrow().visible
    }

    fn attached(&self) -> Option<(TextBuffer, TextMarkHandle)> {
        let (owner, handle) = self.inner.borrow().admission.clone()?;
        Some((owner.upgrade()?, handle))
    }

    pub fn get_buffer(&self) -> Option<TextBuffer> {
        self.attached().map(|(buffer, _)| buffer)
    }

    pub fn get_deleted(&self) -> bool {
        self.attached().is_none()
    }

    pub fn admission(&self) -> Option<TextMarkHandle> {
        self.attached().map(|(_, handle)| handle)
    }

    pub fn placement(&self) -> Option<TextMarkSnapshot> {
        let (buffer, handle) = self.attached()?;
        buffer.snapshot().mark(handle).ok()
    }

    pub fn set_visible(&self, visible: bool) -> Result<(), TextBufferError> {
        match self.attached() {
            Some((buffer, handle)) => buffer.set_mark_visible(handle, visible),
            None => {
                self.inner.borrow_mut().visible = visible;
                Ok(())
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TextChildAnchorId(OwnerId);

struct ChildAnchorState {
    inserted: bool,
    buffer: Option<WeakTextBuffer>,
    widgets: Vec<(OwnerId, crate::widget_object::WeakOwnedWidget)>,
}

struct ChildAnchorInner {
    id: TextChildAnchorId,
    state: RefCell<ChildAnchorState>,
}

/// Inline one-slot buffer object; its body outlives deletion if retained, and a used anchor
/// cannot be inserted again. Views own widget bodies; the anchor holds only weak admissions.
#[derive(Clone)]
pub struct TextChildAnchor {
    inner: Rc<ChildAnchorInner>,
}

impl Default for TextChildAnchor {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for TextChildAnchor {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TextChildAnchor")
            .field("id", &self.id())
            .field("deleted", &self.get_deleted())
            .finish()
    }
}

impl TextChildAnchor {
    pub fn new() -> Self {
        Self {
            inner: Rc::new(ChildAnchorInner {
                id: TextChildAnchorId(OwnerId::new()),
                state: RefCell::new(ChildAnchorState {
                    inserted: false,
                    buffer: None,
                    widgets: Vec::new(),
                }),
            }),
        }
    }

    pub fn id(&self) -> TextChildAnchorId {
        self.inner.id
    }

    pub fn get_deleted(&self) -> bool {
        self.get_buffer().is_none()
    }

    pub fn get_buffer(&self) -> Option<TextBuffer> {
        self.inner.state.borrow().buffer.as_ref()?.upgrade()
    }

    pub fn get_widgets(&self) -> Vec<crate::widget_object::OwnedWidget> {
        let state = self.inner.state.borrow();
        state
            .widgets
            .iter()
            .filter_map(|(_, widget)| widget.upgrade())
            .collect()
    }

    pub(crate) fn register_widget(
        &self,
        token: OwnerId,
        widget: &crate::widget_object::OwnedWidget,
    ) {
        let mut state = self.inner.state.borrow_mut();
        state.widgets.retain(|(_, widget)| widget.is_alive());
        state.widgets.push((token, widget.downgrade()));
    }

    pub(crate) fn unregister_widget(&self, token: OwnerId) {
        self.inner
            .state
            .borrow_mut()
            .widgets
            .retain(|(current, _)| *current != token);
    }
}

#[derive(Clone, Debug)]
pub enum TextEmbeddedObject {
    ChildAnchor(TextChildAnchor),
    Image(Arc<ImagePixels>),
}

#[derive(Clone, Debug)]
pub struct TextEmbeddedSlot {
    pub offset: usize,
    pub object: TextEmbeddedObject,
}

/// Captured scalar position scoped to one text generation; mark-only or modified-flag operations
/// keep it valid, while every nonempty text edit invalidates all prior iterators.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TextIter {
    owner: OwnerId,
    generation: u64,
    offset: usize,
}

impl TextIter {
    pub fn offset(self) -> usize {
        self.offset
    }

    /// gtk_text_iter_copy: an iterator is a plain value, so the copy keeps its position and
    /// generation (and goes stale with the original).
    pub fn copy(self) -> Self {
        self
    }

    /// gtk_text_iter_free: releases a copy; None is GTK's guarded NULL and does nothing.
    pub fn free(iter: Option<Self>) {
        let _ = iter;
    }

    pub fn generation(self) -> u64 {
        self.generation
    }

    /// Copy/assignment preserve owner, generation and scalar position without refreshing stale
    /// ones. Rust Copy/Drop supplies GTK's boxed copy/free ownership without a heap registry.
    pub fn assign(&mut self, other: Self) {
        *self = other;
    }
    pub fn get_char(self, image: &TextBufferSnapshot) -> Result<char, TextBufferError> {
        Ok(image.character(self)?.unwrap_or('\0'))
    }

    pub fn get_offset(self, image: &TextBufferSnapshot) -> Result<usize, TextBufferError> {
        image.validate(self)
    }

    pub fn get_line(self, image: &TextBufferSnapshot) -> Result<usize, TextBufferError> {
        Ok(image.document.line_at(image.validate(self)?))
    }

    pub fn get_line_offset(self, image: &TextBufferSnapshot) -> Result<usize, TextBufferError> {
        let offset = image.validate(self)?;
        Ok(offset - image.document.lines[image.document.line_at(offset)])
    }

    pub fn get_line_index(self, image: &TextBufferSnapshot) -> Result<usize, TextBufferError> {
        let offset = image.validate(self)?;
        let start = image.document.lines[image.document.line_at(offset)];
        Ok(image.document.bytes[offset] - image.document.bytes[start])
    }

    pub fn get_chars_in_line(self, image: &TextBufferSnapshot) -> Result<usize, TextBufferError> {
        let line = image.document.line_at(image.validate(self)?);
        Ok(image.document.line_end(line) - image.document.lines[line])
    }

    pub fn get_bytes_in_line(self, image: &TextBufferSnapshot) -> Result<usize, TextBufferError> {
        let line = image.document.line_at(image.validate(self)?);
        Ok(image.document.bytes[image.document.line_end(line)]
            - image.document.bytes[image.document.lines[line]])
    }

    pub fn is_start(self, image: &TextBufferSnapshot) -> Result<bool, TextBufferError> {
        Ok(image.validate(self)? == 0)
    }

    pub fn is_end(self, image: &TextBufferSnapshot) -> Result<bool, TextBufferError> {
        Ok(image.validate(self)? == image.character_count())
    }

    pub fn starts_line(self, image: &TextBufferSnapshot) -> Result<bool, TextBufferError> {
        let offset = image.validate(self)?;
        Ok(offset == image.document.lines[image.document.line_at(offset)])
    }

    pub fn ends_line(self, image: &TextBufferSnapshot) -> Result<bool, TextBufferError> {
        Ok(image.document.ends_line(image.validate(self)?))
    }

    pub fn compare(
        self,
        other: Self,
        image: &TextBufferSnapshot,
    ) -> Result<std::cmp::Ordering, TextBufferError> {
        image.compare_iters(self, other)
    }

    pub fn equal(self, other: Self, image: &TextBufferSnapshot) -> Result<bool, TextBufferError> {
        image.equal_iters(self, other)
    }

    pub fn order(
        &mut self,
        other: &mut Self,
        image: &TextBufferSnapshot,
    ) -> Result<(), TextBufferError> {
        let ordered = image.order_iters(*self, *other)?;
        *self = ordered.start;
        *other = ordered.end;
        Ok(())
    }

    pub fn in_range(
        self,
        first: Self,
        second: Self,
        image: &TextBufferSnapshot,
    ) -> Result<bool, TextBufferError> {
        image.iter_in_range(
            self,
            TextIterRange {
                start: first,
                end: second,
            },
        )
    }

    pub fn get_text(
        self,
        other: Self,
        image: &TextBufferSnapshot,
    ) -> Result<String, TextBufferError> {
        image.text_between(self, other)
    }

    pub fn get_slice(
        self,
        other: Self,
        image: &TextBufferSnapshot,
    ) -> Result<String, TextBufferError> {
        image.slice_between(self, other)
    }

    pub fn get_visible_text(
        self,
        other: Self,
        image: &TextBufferSnapshot,
    ) -> Result<String, TextBufferError> {
        image.visible_text_between(self, other)
    }

    pub fn get_visible_slice(
        self,
        other: Self,
        image: &TextBufferSnapshot,
    ) -> Result<String, TextBufferError> {
        image.visible_slice_between(self, other)
    }

    pub fn get_child_anchor(
        self,
        image: &TextBufferSnapshot,
    ) -> Result<Option<TextChildAnchor>, TextBufferError> {
        image.child_anchor(self)
    }

    pub fn get_pixbuf(
        self,
        image: &TextBufferSnapshot,
    ) -> Result<Option<Arc<ImagePixels>>, TextBufferError> {
        image.image_pixels(self)
    }

    pub fn get_marks(self, buffer: &TextBuffer) -> Result<Vec<TextMark>, TextBufferError> {
        buffer.mark_objects_at(self)
    }

    pub fn has_tag(
        self,
        tag: TextTagHandle,
        image: &TextBufferSnapshot,
    ) -> Result<bool, TextBufferError> {
        image.has_tag(self, tag)
    }

    pub fn starts_tag(
        self,
        tag: Option<TextTagHandle>,
        image: &TextBufferSnapshot,
    ) -> Result<bool, TextBufferError> {
        image.starts_tag(self, tag)
    }

    pub fn ends_tag(
        self,
        tag: Option<TextTagHandle>,
        image: &TextBufferSnapshot,
    ) -> Result<bool, TextBufferError> {
        image.ends_tag(self, tag)
    }

    pub fn toggles_tag(
        self,
        tag: Option<TextTagHandle>,
        image: &TextBufferSnapshot,
    ) -> Result<bool, TextBufferError> {
        image.toggles_tag(self, tag)
    }

    pub fn editable(
        self,
        default_editable: bool,
        image: &TextBufferSnapshot,
    ) -> Result<bool, TextBufferError> {
        image.editable(self, default_editable)
    }

    pub fn can_insert(
        self,
        default_editable: bool,
        image: &TextBufferSnapshot,
    ) -> Result<bool, TextBufferError> {
        image.can_insert(self, default_editable)
    }

    pub fn starts_word(&self, image: &TextBufferSnapshot) -> Result<bool, TextBufferError> {
        image.starts_word(*self)
    }

    pub fn ends_word(&self, image: &TextBufferSnapshot) -> Result<bool, TextBufferError> {
        image.ends_word(*self)
    }

    pub fn inside_word(&self, image: &TextBufferSnapshot) -> Result<bool, TextBufferError> {
        image.inside_word(*self)
    }

    pub fn starts_sentence(&self, image: &TextBufferSnapshot) -> Result<bool, TextBufferError> {
        image.starts_sentence(*self)
    }

    pub fn ends_sentence(&self, image: &TextBufferSnapshot) -> Result<bool, TextBufferError> {
        image.ends_sentence(*self)
    }

    pub fn inside_sentence(&self, image: &TextBufferSnapshot) -> Result<bool, TextBufferError> {
        image.inside_sentence(*self)
    }

    pub fn is_cursor_position(&self, image: &TextBufferSnapshot) -> Result<bool, TextBufferError> {
        image.is_cursor_position(*self)
    }

    /// The caller supplies the exact immutable document; invalid owner/generation/range input
    /// leaves the iterator untouched. A forward step to end moves the position but returns false.
    pub fn move_by(
        &mut self,
        image: &TextBufferSnapshot,
        kind: TextIterMoveKind,
        count: i32,
    ) -> Result<bool, TextBufferError> {
        let (position, returned) = image.move_iter(*self, kind, count)?;
        *self = position;
        Ok(returned)
    }
}

// GTK's single-step and counted iterator motions all delegate to move_by.
macro_rules! iter_motions {
    ($($single:ident, $counted:ident => $kind:ident;)*) => {
        impl TextIter {
            $(
                pub fn $single(&mut self, image: &TextBufferSnapshot) -> Result<bool, TextBufferError> {
                    self.move_by(image, TextIterMoveKind::$kind, 1)
                }

                pub fn $counted(
                    &mut self,
                    image: &TextBufferSnapshot,
                    count: i32,
                ) -> Result<bool, TextBufferError> {
                    self.move_by(image, TextIterMoveKind::$kind, count)
                }
            )*
        }
    };
}

iter_motions! {
    forward_char, forward_chars => ForwardChars;
    backward_char, backward_chars => BackwardChars;
    forward_word_end, forward_word_ends => ForwardWordEnds;
    backward_word_start, backward_word_starts => BackwardWordStarts;
    forward_visible_word_end, forward_visible_word_ends => ForwardVisibleWordEnds;
    backward_visible_word_start, backward_visible_word_starts => BackwardVisibleWordStarts;
    forward_sentence_end, forward_sentence_ends => ForwardSentenceEnds;
    backward_sentence_start, backward_sentence_starts => BackwardSentenceStarts;
    forward_cursor_position, forward_cursor_positions => ForwardCursorPositions;
    backward_cursor_position, backward_cursor_positions => BackwardCursorPositions;
    forward_visible_cursor_position, forward_visible_cursor_positions =>
        ForwardVisibleCursorPositions;
    backward_visible_cursor_position, backward_visible_cursor_positions =>
        BackwardVisibleCursorPositions;
    forward_line, forward_lines => ForwardLines;
    backward_line, backward_lines => BackwardLines;
    forward_visible_line, forward_visible_lines => ForwardVisibleLines;
    backward_visible_line, backward_visible_lines => BackwardVisibleLines;
}

impl TextIter {
    fn reposition(
        &mut self,
        image: &TextBufferSnapshot,
        request: TextIterPositionRequest,
    ) -> Result<(), TextBufferError> {
        *self = image.reposition_iter(*self, request)?;
        Ok(())
    }

    pub fn set_offset(
        &mut self,
        image: &TextBufferSnapshot,
        offset: i32,
    ) -> Result<(), TextBufferError> {
        self.reposition(image, TextIterPositionRequest::Offset(offset))
    }

    pub fn set_line(
        &mut self,
        image: &TextBufferSnapshot,
        line: i32,
    ) -> Result<(), TextBufferError> {
        self.reposition(image, TextIterPositionRequest::Line(line))
    }

    pub fn set_line_offset(
        &mut self,
        image: &TextBufferSnapshot,
        offset: i32,
    ) -> Result<(), TextBufferError> {
        self.reposition(image, TextIterPositionRequest::LineOffset(offset))
    }

    pub fn set_line_index(
        &mut self,
        image: &TextBufferSnapshot,
        index: i32,
    ) -> Result<(), TextBufferError> {
        self.reposition(image, TextIterPositionRequest::LineIndex(index))
    }

    pub fn set_visible_line_offset(
        &mut self,
        image: &TextBufferSnapshot,
        offset: i32,
    ) -> Result<(), TextBufferError> {
        self.reposition(image, TextIterPositionRequest::VisibleLineOffset(offset))
    }

    pub fn set_visible_line_index(
        &mut self,
        image: &TextBufferSnapshot,
        index: i32,
    ) -> Result<(), TextBufferError> {
        self.reposition(image, TextIterPositionRequest::VisibleLineIndex(index))
    }

    pub fn forward_to_end(&mut self, image: &TextBufferSnapshot) -> Result<(), TextBufferError> {
        self.reposition(image, TextIterPositionRequest::End)
    }

    pub fn forward_to_line_end(
        &mut self,
        image: &TextBufferSnapshot,
    ) -> Result<bool, TextBufferError> {
        let origin = image.validate(*self)?;
        let position = image.forward_to_line_end(*self)?;
        *self = position;
        Ok(position.offset != origin && position.offset != image.character_count())
    }

    pub fn get_tags(
        self,
        image: &TextBufferSnapshot,
    ) -> Result<Vec<TextTagEntry>, TextBufferError> {
        image.tags_at(self)
    }

    pub fn get_toggled_tags(
        self,
        image: &TextBufferSnapshot,
        toggled_on: bool,
    ) -> Result<Vec<TextTagEntry>, TextBufferError> {
        let boundary = if toggled_on {
            TextTagBoundary::Starts
        } else {
            TextTagBoundary::Ends
        };
        image.toggled_tags(self, boundary)
    }

    pub fn get_visible_line_offset(
        self,
        image: &TextBufferSnapshot,
    ) -> Result<usize, TextBufferError> {
        Ok(image.visible_coordinates(self)?.line_offset)
    }

    pub fn get_visible_line_index(
        self,
        image: &TextBufferSnapshot,
    ) -> Result<usize, TextBufferError> {
        Ok(image.visible_coordinates(self)?.line_index)
    }

    pub fn forward_to_tag_toggle(
        &mut self,
        image: &TextBufferSnapshot,
        tag: Option<TextTagHandle>,
    ) -> Result<bool, TextBufferError> {
        let (position, found) = image.forward_to_tag_toggle(*self, tag)?;
        *self = position;
        Ok(found)
    }

    pub fn backward_to_tag_toggle(
        &mut self,
        image: &TextBufferSnapshot,
        tag: Option<TextTagHandle>,
    ) -> Result<bool, TextBufferError> {
        let (position, found) = image.backward_to_tag_toggle(*self, tag)?;
        *self = position;
        Ok(found)
    }

    pub fn forward_search(
        self,
        image: &TextBufferSnapshot,
        query: &str,
        flags: impl Into<TextSearchFlags>,
        limit: Option<TextIter>,
    ) -> Result<Option<TextSearchMatch>, TextBufferError> {
        image.forward_search(self, query, flags, limit)
    }

    pub fn backward_search(
        self,
        image: &TextBufferSnapshot,
        query: &str,
        flags: impl Into<TextSearchFlags>,
        limit: Option<TextIter>,
    ) -> Result<Option<TextSearchMatch>, TextBufferError> {
        image.backward_search(self, query, flags, limit)
    }

    /// Advance before each scalar predicate; a reached non-end limit is eligible. Returns whether
    /// the predicate matched; otherwise the iterator stops at the limit or buffer end.
    pub fn forward_find_char(
        &mut self,
        image: &TextBufferSnapshot,
        predicate: impl FnMut(char) -> bool,
        limit: Option<TextIter>,
    ) -> Result<bool, TextBufferError> {
        let (position, found) = image.find_char(*self, limit, true, predicate)?;
        *self = position;
        Ok(found)
    }

    pub fn backward_find_char(
        &mut self,
        image: &TextBufferSnapshot,
        predicate: impl FnMut(char) -> bool,
        limit: Option<TextIter>,
    ) -> Result<bool, TextBufferError> {
        let (position, found) = image.find_char(*self, limit, false, predicate)?;
        *self = position;
        Ok(found)
    }

    /// forward_find_char with a fallible predicate and a bounded report; the iterator moves to
    /// the reported position (unchanged after a predicate error).
    pub fn forward_find_char_report<E>(
        &mut self,
        image: &TextBufferSnapshot,
        predicate: impl FnMut(char) -> Result<bool, E>,
        limit: Option<TextIter>,
    ) -> Result<TextCharFindReport<E>, TextBufferError> {
        let report = image.find_char_report(*self, limit, true, predicate)?;
        *self = report.position;
        Ok(report)
    }

    pub fn backward_find_char_report<E>(
        &mut self,
        image: &TextBufferSnapshot,
        predicate: impl FnMut(char) -> Result<bool, E>,
        limit: Option<TextIter>,
    ) -> Result<TextCharFindReport<E>, TextBufferError> {
        let report = image.find_char_report(*self, limit, false, predicate)?;
        *self = report.position;
        Ok(report)
    }

    pub fn get_buffer(
        self,
        image: &TextBufferSnapshot,
    ) -> Result<Option<TextBuffer>, TextBufferError> {
        image.validate(self)?;
        Ok(image
            .owner_buffer
            .upgrade()
            .map(|inner| TextBuffer { inner }))
    }

    pub fn get_attributes(
        self,
        image: &TextBufferSnapshot,
        values: &TextAttributes,
    ) -> Result<bool, TextBufferAttributeError> {
        let (resolved, has_tags) = image.attributes_at(self, &values.values())?;
        values.replace_values(resolved);
        Ok(has_tags)
    }

    pub fn get_language(
        self,
        image: &TextBufferSnapshot,
        default_language: Option<&str>,
    ) -> Result<Option<String>, TextBufferAttributeError> {
        let mut base = TextAttributesValues::default();
        let default_language = match default_language {
            Some(language) => language,
            None => image
                .word_defaults
                .language()
                .map_err(TextBufferError::CursorBoundary)?,
        };
        base.language = Some(default_language.to_owned());
        Ok(image.attributes_at(self, &base)?.0.language)
    }
}

/// Exact tag boundary kind. Starts include the following scalar; Ends exclude it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextTagBoundary {
    /// Tag is applied immediately after this boundary.
    Starts,
    /// Tag stops immediately before this boundary.
    Ends,
}

/// Historical logical line and visible prefix units, excluding highest-priority
/// invisible text. These are scalar/UTF-8 counts, not visual rows or glyph advances.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TextVisibleCoordinates {
    pub line: usize,
    pub line_offset: usize,
    /// Visible UTF-8 bytes preceding the position within that paragraph.
    pub line_index: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextSearchVisibility {
    All,
    Visible,
}

/// Search projects visibility and embedded objects independently. Unknown bits
/// are retained but ignored, matching the source bit-mask queries.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TextSearchFlags(u32);

impl TextSearchFlags {
    pub const ALL: Self = Self(0);
    pub const VISIBLE_ONLY: Self = Self(1);
    pub const TEXT_ONLY: Self = Self(2);
    pub const CASE_INSENSITIVE: Self = Self(4);

    pub const fn from_bits(bits: u32) -> Self {
        Self(bits)
    }

    pub const fn bits(self) -> u32 {
        self.0
    }

    pub const fn contains(self, flag: Self) -> bool {
        self.0 & flag.0 == flag.0
    }
}

impl std::ops::BitOr for TextSearchFlags {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl From<TextSearchVisibility> for TextSearchFlags {
    fn from(visibility: TextSearchVisibility) -> Self {
        match visibility {
            TextSearchVisibility::All => Self::ALL,
            TextSearchVisibility::Visible => Self::VISIBLE_ONLY,
        }
    }
}

/// Original document endpoints, including concealed gaps between projected
/// scalars. Both iterators retain the captured generation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TextSearchMatch {
    /// Original position of the first matched scalar.
    pub start: TextIter,
    /// Original position immediately after the last matched scalar.
    pub end: TextIter,
}

/// Half-open iterator endpoints in one admitted source; construction may be unsorted, iter_in_range
/// rejects reversed order, and order_iters returns a sorted value without altering iterators.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TextIterRange {
    pub start: TextIter,
    pub end: TextIter,
}

/// Positioning in GTK's signed scalar/byte units: negative offsets select buffer end, invalid lines
/// the last line start. Invalid locals or partial UTF-8 refuse; byte overquota clips to the line.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextIterPositionRequest {
    Offset(i32),
    Line(i32),
    LineOffset(i32),
    /// Stored line byte index.
    LineIndex(i32),
    VisibleLineOffset(i32),
    /// Visible line byte index.
    VisibleLineIndex(i32),
    End,
}

/// Signed stored-scalar or paragraph navigation; visible variants resolve invisible tags but
/// follow logical paragraphs, not Pango boundaries. Negative counts reverse direction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextIterMoveKind {
    ForwardChars,
    BackwardChars,
    ForwardLines,
    BackwardLines,
    ForwardVisibleLines,
    BackwardVisibleLines,
    ForwardWordEnds,
    BackwardWordStarts,
    ForwardVisibleWordEnds,
    BackwardVisibleWordStarts,
    ForwardSentenceEnds,
    BackwardSentenceStarts,
    ForwardCursorPositions,
    BackwardCursorPositions,
    ForwardVisibleCursorPositions,
    BackwardVisibleCursorPositions,
}

impl TextIterMoveKind {
    fn reverse(self) -> Self {
        match self {
            Self::ForwardChars => Self::BackwardChars,
            Self::BackwardChars => Self::ForwardChars,
            Self::ForwardLines => Self::BackwardLines,
            Self::BackwardLines => Self::ForwardLines,
            Self::ForwardVisibleLines => Self::BackwardVisibleLines,
            Self::BackwardVisibleLines => Self::ForwardVisibleLines,
            Self::ForwardWordEnds => Self::BackwardWordStarts,
            Self::BackwardWordStarts => Self::ForwardWordEnds,
            Self::ForwardVisibleWordEnds => Self::BackwardVisibleWordStarts,
            Self::BackwardVisibleWordStarts => Self::ForwardVisibleWordEnds,
            Self::ForwardSentenceEnds => Self::BackwardSentenceStarts,
            Self::BackwardSentenceStarts => Self::ForwardSentenceEnds,
            Self::ForwardCursorPositions => Self::BackwardCursorPositions,
            Self::BackwardCursorPositions => Self::ForwardCursorPositions,
            Self::ForwardVisibleCursorPositions => Self::BackwardVisibleCursorPositions,
            Self::BackwardVisibleCursorPositions => Self::ForwardVisibleCursorPositions,
        }
    }
}

/// Validated zero-based coordinates in one captured document; line counts include paragraph
/// delimiters. CR/LF/CRLF and U+2029 form paragraphs; U+2028 stays a scalar within one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TextIterCoordinates {
    pub offset: usize,
    /// UTF-8 byte offset from buffer start.
    pub byte_offset: usize,
    pub line: usize,
    pub line_offset: usize,
    /// UTF-8 byte offset within its logical line.
    pub line_index: usize,
    /// Scalars in this line, including actual delimiters.
    pub characters_in_line: usize,
    /// UTF-8 bytes in this line, including actual delimiters.
    pub bytes_in_line: usize,
    pub starts_line: bool,
    /// Whether its scalar starts a delimiter, or it is the buffer end.
    pub ends_line: bool,
    pub is_end: bool,
}

/// Validation failures precede their primitive; sequential range operations keep earlier commits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextBufferError {
    ForeignHandle,
    /// Iterator predates the current text generation.
    StaleIter,
    /// Half-open range start follows its end; membership never silently sorts it.
    ReversedIterRange,
    /// Paragraph-local scalar offset is negative or exceeds the complete line length.
    InvalidLineOffset,
    /// Mark was removed or never issued by this buffer.
    StaleMark,
    /// Signed scalar input is below the supported end sentinel, minus one.
    InvalidOffset,
    /// Byte input is outside the text or inside a UTF-8 scalar.
    InvalidByteIndex,
    /// Text contains embedded NUL, unsupported by the reviewed text contract.
    EmbeddedNul,
    CursorBoundary(crate::text_boundaries::CursorBoundaryError),
    WordLanguageResolution,
    WordDictionaryRequired {
        paragraph: usize,
    },
    DuplicateMarkName,
    MarkAlreadyAttached,
    AnchorAlreadyUsed,
    UnknownChildAnchor,
    UnknownMarkName,
    UnknownTagName,
    ProtectedMark,
    /// The buffer image has not yet adopted the live tag table.
    ObsoleteSnapshot,
    Tag(TextTagError),
    UnbalancedUserAction,
    /// Every automatic user-action lease slot is held by an enclosing operation.
    AutomaticActionLimit,
    /// A write to a construct-only TextMark property.
    ConstructOnly,
    UnknownProperty,
}

impl std::fmt::Display for TextBufferError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "text buffer failure: {self:?}")
    }
}

impl std::error::Error for TextBufferError {}

#[derive(Debug)]
struct Document {
    text: String,
    bytes: Vec<usize>,
    lines: Vec<usize>,
    cursors: RefCell<Option<Rc<crate::text_boundaries::TextCursorMap>>>,
    sentences: RefCell<Option<Rc<crate::text_boundaries::TextSentenceMap>>>,
}

impl Document {
    fn count(&self) -> usize {
        self.bytes.len() - 1
    }

    fn line_at(&self, offset: usize) -> usize {
        self.lines.partition_point(|start| *start <= offset) - 1
    }

    fn line_end(&self, line: usize) -> usize {
        self.lines
            .get(line + 1)
            .copied()
            .unwrap_or_else(|| self.count())
    }

    fn character(&self, offset: usize) -> Option<char> {
        if offset == self.count() {
            None
        } else {
            self.text[self.bytes[offset]..self.bytes[offset + 1]]
                .chars()
                .next()
        }
    }

    fn ends_line(&self, offset: usize) -> bool {
        match self.character(offset) {
            None | Some('\r') | Some(PARAGRAPH_SEPARATOR) => true,
            Some('\n') => {
                offset == self.lines[self.line_at(offset)]
                    || self.character(offset - 1) != Some('\r')
            }
            _ => false,
        }
    }

    fn slice(&self, start: usize, end: usize) -> &str {
        &self.text[self.bytes[start]..self.bytes[end]]
    }

    fn delimiter(&self, line: usize) -> usize {
        if line + 1 == self.lines.len() {
            return self.count();
        }
        let mut position = self.line_end(line) - 1;
        while position > self.lines[line] && !self.ends_line(position) {
            position -= 1;
        }
        position
    }
}

/// Complete immutable historical buffer image; marks in creation order, removed names inspectable.
/// Coordinates are Unicode scalars; line starts preserve edit history; no normalization.
#[derive(Debug)]
pub struct TextBufferSnapshot {
    owner: OwnerId,
    owner_buffer: Weak<Inner>,
    document: Rc<Document>,
    marks: Vec<TextMarkSnapshot>,
    revision: u64,
    text_generation: u64,
    modified: bool,
    insert: TextMarkHandle,
    selection_bound: TextMarkHandle,
    tags: Rc<TextTagTableSnapshot>,
    intervals: Vec<TextTagRange>,
    objects: Vec<TextEmbeddedSlot>,
    words: RefCell<Option<Rc<crate::text_boundaries::TextWordMap>>>,
    word_dictionary: Option<Rc<crate::text_boundaries::TextThaiDictionary>>,
    word_defaults: Rc<crate::text_boundaries::TextWordDefaults>,
}

impl TextBufferSnapshot {
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn text_generation(&self) -> u64 {
        self.text_generation
    }

    pub fn modified(&self) -> bool {
        self.modified
    }

    pub fn insert_mark(&self) -> TextMarkHandle {
        self.insert
    }

    pub fn selection_bound_mark(&self) -> TextMarkHandle {
        self.selection_bound
    }

    /// Borrow exact historical slice bytes, including embedded placeholders.
    /// Use text_between to omit actual objects while retaining literal U+FFFC.
    pub fn text(&self) -> &str {
        &self.document.text
    }

    pub(crate) fn byte_offsets(&self) -> &[usize] {
        &self.document.bytes
    }

    pub fn character_count(&self) -> usize {
        self.document.count()
    }

    pub fn line_count(&self) -> usize {
        self.document.lines.len()
    }

    pub fn marks(&self) -> &[TextMarkSnapshot] {
        &self.marks
    }

    pub fn embedded_objects(&self) -> &[TextEmbeddedSlot] {
        &self.objects
    }

    pub fn embedded_object(
        &self,
        iter: TextIter,
    ) -> Result<Option<&TextEmbeddedObject>, TextBufferError> {
        let offset = self.validate(iter)?;
        Ok(self
            .objects
            .binary_search_by_key(&offset, |slot| slot.offset)
            .ok()
            .map(|index| &self.objects[index].object))
    }

    pub fn child_anchor(&self, iter: TextIter) -> Result<Option<TextChildAnchor>, TextBufferError> {
        Ok(match self.embedded_object(iter)? {
            Some(TextEmbeddedObject::ChildAnchor(anchor)) => Some(anchor.clone()),
            _ => None,
        })
    }

    pub fn image_pixels(
        &self,
        iter: TextIter,
    ) -> Result<Option<Arc<ImagePixels>>, TextBufferError> {
        Ok(match self.embedded_object(iter)? {
            Some(TextEmbeddedObject::Image(pixels)) => Some(pixels.clone()),
            _ => None,
        })
    }

    /// Captured table membership, priority and properties. This image does not
    /// consult the live table; subsequent removals cannot alter historical meaning.
    pub fn tag_table(&self) -> &Rc<TextTagTableSnapshot> {
        &self.tags
    }

    /// Canonical nonoverlapping ranges per admission, ordered by handle then offset.
    pub fn tag_intervals(&self) -> &[TextTagRange] {
        &self.intervals
    }

    fn intervals_for(&self, tag: TextTagHandle) -> &[TextTagRange] {
        let first = self
            .intervals
            .partition_point(|interval| interval.tag < tag);
        let last = self
            .intervals
            .partition_point(|interval| interval.tag <= tag);
        &self.intervals[first..last]
    }

    /// Captured ranges for an exact admission, including ones retired from a newer table.
    pub fn tag_ranges(&self, tag: TextTagHandle) -> Result<Vec<TextSelection>, TextBufferError> {
        self.tags.entry(tag).map_err(TextBufferError::Tag)?;
        Ok(self
            .intervals_for(tag)
            .iter()
            .map(|interval| interval.range)
            .collect())
    }

    /// Whether the captured scalar carries an exact admission. End boundaries are excluded.
    pub fn has_tag(&self, iter: TextIter, tag: TextTagHandle) -> Result<bool, TextBufferError> {
        let offset = self.validate(iter)?;
        self.tags.entry(tag).map_err(TextBufferError::Tag)?;
        Ok(self
            .intervals_for(tag)
            .iter()
            .any(|interval| interval.range.start <= offset && offset < interval.range.end))
    }

    /// Tags at a captured scalar, in ascending priority order. Buffer end carries none.
    pub fn tags_at(&self, iter: TextIter) -> Result<Vec<TextTagEntry>, TextBufferError> {
        let offset = self.validate(iter)?;
        Ok(self
            .tags
            .entries()
            .iter()
            .filter(|entry| {
                // One tag's ranges are sorted and never overlap.
                let intervals = self.intervals_for(entry.handle);
                let index = intervals.partition_point(|interval| interval.range.end <= offset);
                intervals
                    .get(index)
                    .is_some_and(|interval| interval.range.start <= offset)
            })
            .cloned()
            .collect())
    }

    /// Scalar offsets of each paragraph's first character and of its delimiter, in order.
    pub(crate) fn paragraph_bounds(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        let document = &self.document;
        let text = document.text.as_bytes();
        (0..document.lines.len()).map(move |line| {
            let start = document.lines[line];
            let Some(&next) = document.lines.get(line + 1) else {
                return (start, document.count());
            };
            let after = document.bytes[next];
            let pair = next - start >= 2 && text[after - 1] == b'\n' && text[after - 2] == b'\r';
            (start, next - if pair { 2 } else { 1 })
        })
    }

    /// Resolve explicitly set attributes, with higher priorities winning conflicts.
    pub fn effective_properties(
        &self,
        iter: TextIter,
    ) -> Result<TextTagProperties, TextBufferError> {
        self.validate(iter)?;
        let mut properties = TextTagProperties::default();
        for entry in self.tags_at(iter)? {
            properties.overlay(entry.tag.properties);
        }
        Ok(properties)
    }

    fn boolean_offset(&self, offset: usize, property: TextBooleanProperty, default: bool) -> bool {
        for entry in self.tags.entries().iter().rev() {
            if let Some(value) = property.value(entry.tag.properties) {
                let intervals = self.intervals_for(entry.handle);
                let index = intervals.partition_point(|interval| interval.range.end <= offset);
                if intervals
                    .get(index)
                    .is_some_and(|interval| interval.range.start <= offset)
                {
                    return value;
                }
            }
        }
        default
    }

    fn editable_offset(&self, offset: usize, default_editable: bool) -> bool {
        self.boolean_offset(offset, TextBooleanProperty::Editable, default_editable)
    }

    /// Captured character editability, using the highest-priority explicitly set
    /// editable attribute, otherwise the caller default. End uses that default.
    pub fn editable(
        &self,
        iter: TextIter,
        default_editable: bool,
    ) -> Result<bool, TextBufferError> {
        Ok(self.editable_offset(self.validate(iter)?, default_editable))
    }

    /// GTK insertion permission: allow an editable current or preceding scalar, with default-
    /// editable start/end exceptions; not the same as the inserted text's inherited properties.
    pub fn can_insert(
        &self,
        iter: TextIter,
        default_editable: bool,
    ) -> Result<bool, TextBufferError> {
        let offset = self.validate(iter)?;
        Ok(self.editable_offset(offset, default_editable)
            || (default_editable && (offset == 0 || offset == self.character_count()))
            || self.editable_offset(offset.saturating_sub(1), default_editable))
    }

    /// Maximal editable portions of ordered endpoints in this historical image.
    /// Permission changes are swept by tag priority without per-character scans.
    pub fn editable_ranges(
        &self,
        first: TextIter,
        second: TextIter,
        default_editable: bool,
    ) -> Result<Vec<TextSelection>, TextBufferError> {
        let a = self.validate(first)?;
        let b = self.validate(second)?;
        permission_ranges(
            self,
            TextSelection {
                start: a.min(b),
                end: a.max(b),
            },
            default_editable,
        )
    }

    fn selected_intervals(
        &self,
        tag: Option<TextTagHandle>,
    ) -> Result<&[TextTagRange], TextBufferError> {
        if let Some(tag) = tag {
            self.tags.entry(tag).map_err(TextBufferError::Tag)?;
            Ok(self.intervals_for(tag))
        } else {
            Ok(&self.intervals)
        }
    }

    fn boundary_matches(
        &self,
        offset: usize,
        tag: Option<TextTagHandle>,
        boundary: TextTagBoundary,
    ) -> Result<bool, TextBufferError> {
        Ok(self
            .selected_intervals(tag)?
            .iter()
            .any(|interval| match boundary {
                TextTagBoundary::Starts => interval.range.start == offset,
                TextTagBoundary::Ends => interval.range.end == offset,
            }))
    }

    /// Exact start query accepts None for any tag and validates selected admissions.
    pub fn starts_tag(
        &self,
        iter: TextIter,
        tag: Option<TextTagHandle>,
    ) -> Result<bool, TextBufferError> {
        self.boundary_matches(self.validate(iter)?, tag, TextTagBoundary::Starts)
    }

    /// Exact end boundary; a matching scalar is outside the selected tag range.
    pub fn ends_tag(
        &self,
        iter: TextIter,
        tag: Option<TextTagHandle>,
    ) -> Result<bool, TextBufferError> {
        self.boundary_matches(self.validate(iter)?, tag, TextTagBoundary::Ends)
    }

    /// Whether any selected nonempty range starts or ends at this exact position.
    pub fn toggles_tag(
        &self,
        iter: TextIter,
        tag: Option<TextTagHandle>,
    ) -> Result<bool, TextBufferError> {
        let offset = self.validate(iter)?;
        Ok(self
            .selected_intervals(tag)?
            .iter()
            .any(|interval| interval.range.start == offset || interval.range.end == offset))
    }

    /// Captured admissions toggled at the exact position, in ascending priority order.
    pub fn toggled_tags(
        &self,
        iter: TextIter,
        boundary: TextTagBoundary,
    ) -> Result<Vec<TextTagEntry>, TextBufferError> {
        let offset = self.validate(iter)?;
        let mut result = Vec::new();
        for entry in self.tags.entries() {
            if self.boundary_matches(offset, Some(entry.handle), boundary)? {
                result.push(entry.clone());
            }
        }
        Ok(result)
    }

    /// Next exact boundary strictly after the iterator and whether one was found; an unsuccessful
    /// search returns the buffer end.
    pub fn forward_to_tag_toggle(
        &self,
        iter: TextIter,
        tag: Option<TextTagHandle>,
    ) -> Result<(TextIter, bool), TextBufferError> {
        let offset = self.validate(iter)?;
        let next = self
            .selected_intervals(tag)?
            .iter()
            .flat_map(|interval| [interval.range.start, interval.range.end])
            .filter(|boundary| *boundary > offset)
            .min();
        Ok((
            self.iter(next.unwrap_or_else(|| self.character_count())),
            next.is_some(),
        ))
    }

    /// Find the preceding exact boundary strictly before the iterator, including zero.
    pub fn backward_to_tag_toggle(
        &self,
        iter: TextIter,
        tag: Option<TextTagHandle>,
    ) -> Result<(TextIter, bool), TextBufferError> {
        let offset = self.validate(iter)?;
        let previous = self
            .selected_intervals(tag)?
            .iter()
            .flat_map(|interval| [interval.range.start, interval.range.end])
            .filter(|boundary| *boundary < offset)
            .max();
        Ok((self.iter(previous.unwrap_or(0)), previous.is_some()))
    }

    /// Highest-priority explicit invisible flag; untagged scalars and end are visible.
    pub fn is_invisible(&self, iter: TextIter) -> Result<bool, TextBufferError> {
        Ok(self.boolean_offset(self.validate(iter)?, TextBooleanProperty::Invisible, false))
    }

    /// Maximal visible source intervals for ordered endpoints, without copying text.
    pub fn visible_ranges(
        &self,
        first: TextIter,
        second: TextIter,
    ) -> Result<Vec<TextSelection>, TextBufferError> {
        let a = self.validate(first)?;
        let b = self.validate(second)?;
        boolean_ranges(
            self,
            TextSelection {
                start: a.min(b),
                end: a.max(b),
            },
            TextBooleanProperty::Invisible,
            false,
            false,
        )
    }

    /// Owned visible text with hidden spans removed; original text remains retained.
    pub fn visible_text_between(
        &self,
        first: TextIter,
        second: TextIter,
    ) -> Result<String, TextBufferError> {
        let ranges = self.visible_ranges(first, second)?;
        Ok(self.extract_ranges(&ranges, false))
    }

    pub fn visible_slice_between(
        &self,
        first: TextIter,
        second: TextIter,
    ) -> Result<String, TextBufferError> {
        Ok(self.extract_ranges(&self.visible_ranges(first, second)?, true))
    }

    fn extract_ranges(&self, ranges: &[TextSelection], include_objects: bool) -> String {
        let length = ranges
            .iter()
            .map(|range| self.document.bytes[range.end] - self.document.bytes[range.start])
            .sum();
        let mut text = String::with_capacity(length);
        for range in ranges {
            let mut start = range.start;
            if !include_objects {
                let first = self
                    .objects
                    .partition_point(|slot| slot.offset < range.start);
                for slot in self.objects[first..]
                    .iter()
                    .take_while(|slot| slot.offset < range.end)
                {
                    text.push_str(
                        &self.document.text
                            [self.document.bytes[start]..self.document.bytes[slot.offset]],
                    );
                    start = slot.offset + 1;
                }
            }
            text.push_str(
                &self.document.text[self.document.bytes[start]..self.document.bytes[range.end]],
            );
        }
        text
    }

    /// Prefix counts keep original paragraph numbering even when delimiters are hidden.
    pub fn visible_coordinates(
        &self,
        iter: TextIter,
    ) -> Result<TextVisibleCoordinates, TextBufferError> {
        let offset = self.validate(iter)?;
        let line = self.document.line_at(offset);
        let ranges = self.visible_ranges(self.iter(self.document.lines[line]), iter)?;
        Ok(TextVisibleCoordinates {
            line,
            line_offset: ranges.iter().map(|range| range.end - range.start).sum(),
            line_index: ranges
                .iter()
                .map(|range| self.document.bytes[range.end] - self.document.bytes[range.start])
                .sum(),
        })
    }

    /// All captured marks at one position, including protected marks, in creation order.
    pub fn marks_at(&self, iter: TextIter) -> Result<Vec<TextMarkSnapshot>, TextBufferError> {
        let offset = self.validate(iter)?;
        Ok(self
            .marks
            .iter()
            .filter(|mark| mark.offset == offset)
            .cloned()
            .collect())
    }

    /// First projected match bounded by limit; case-insensitive search uses pinned Unicode case
    /// folding and canonical decomposition.
    pub fn forward_search(
        &self,
        iter: TextIter,
        needle: &str,
        visibility: impl Into<TextSearchFlags>,
        limit: Option<TextIter>,
    ) -> Result<Option<TextSearchMatch>, TextBufferError> {
        self.search(
            iter,
            needle,
            visibility.into(),
            limit,
            TextSearchDirection::Forward,
        )
    }

    /// Last projected match before iter, retaining source line-window and
    /// original-scalar endpoint accounting. Limits are inclusive for match starts.
    pub fn backward_search(
        &self,
        iter: TextIter,
        needle: &str,
        visibility: impl Into<TextSearchFlags>,
        limit: Option<TextIter>,
    ) -> Result<Option<TextSearchMatch>, TextBufferError> {
        self.search(
            iter,
            needle,
            visibility.into(),
            limit,
            TextSearchDirection::Backward,
        )
    }

    fn search(
        &self,
        iter: TextIter,
        needle: &str,
        flags: TextSearchFlags,
        limit: Option<TextIter>,
        direction: TextSearchDirection,
    ) -> Result<Option<TextSearchMatch>, TextBufferError> {
        let origin = self.validate(iter)?;
        let bound = limit.map(|position| self.validate(position)).transpose()?;
        if needle.contains('\0') {
            return Err(TextBufferError::EmbeddedNul);
        }
        let exhausted = match direction {
            TextSearchDirection::Forward => bound.is_some_and(|bound| origin >= bound),
            TextSearchDirection::Backward => bound.is_some_and(|bound| bound > origin),
        };
        if exhausted {
            return Ok(None);
        }
        if needle.is_empty() {
            let position = match direction {
                TextSearchDirection::Forward => {
                    let next = origin.saturating_add(1);
                    if next >= self.character_count() || bound == Some(next) {
                        return Ok(None);
                    }
                    next
                }
                TextSearchDirection::Backward => {
                    if origin == 0 || bound == Some(origin) {
                        return Ok(None);
                    }
                    origin - 1
                }
            };
            return Ok(Some(TextSearchMatch {
                start: self.iter(position),
                end: self.iter(position),
            }));
        }
        let engine = TextSearchEngine::new(self, flags)?;
        let lines = needle
            .split_inclusive('\n')
            .map(|line| {
                if flags.contains(TextSearchFlags::CASE_INSENSITIVE) {
                    engine.fold(line)
                } else {
                    line.to_owned()
                }
            })
            .collect::<Vec<_>>();
        match direction {
            TextSearchDirection::Forward => engine.forward(origin, bound, &lines),
            TextSearchDirection::Backward => engine.backward(origin, bound, &lines),
        }
    }

    fn mark_index(&self, handle: TextMarkHandle) -> Result<usize, TextBufferError> {
        if handle.owner != self.owner {
            return Err(TextBufferError::ForeignHandle);
        }
        self.marks
            .binary_search_by_key(&handle.id, |mark| mark.handle.id)
            .map_err(|_| TextBufferError::StaleMark)
    }

    /// Captured mark state, including identities subsequently removed from the buffer.
    pub fn mark(&self, handle: TextMarkHandle) -> Result<TextMarkSnapshot, TextBufferError> {
        Ok(self.marks[self.mark_index(handle)?].clone())
    }

    /// Historical named mark, including the two protected names.
    pub fn named_mark(&self, name: &str) -> Option<TextMarkHandle> {
        self.marks
            .iter()
            .find(|mark| mark.name.as_deref() == Some(name))
            .map(|mark| mark.handle)
    }

    fn validate(&self, iter: TextIter) -> Result<usize, TextBufferError> {
        if iter.owner != self.owner {
            return Err(TextBufferError::ForeignHandle);
        }
        if iter.generation != self.text_generation {
            return Err(TextBufferError::StaleIter);
        }
        if iter.offset > self.character_count() {
            return Err(TextBufferError::InvalidOffset);
        }
        Ok(iter.offset)
    }

    fn iter(&self, offset: usize) -> TextIter {
        TextIter {
            owner: self.owner,
            generation: self.text_generation,
            offset,
        }
    }

    /// Construct a scalar position; minus one and oversized positions select the end.
    pub fn iter_at_offset(&self, offset: i64) -> Result<TextIter, TextBufferError> {
        if offset < -1 {
            return Err(TextBufferError::InvalidOffset);
        }
        let position = if offset == -1 {
            self.character_count()
        } else {
            usize::try_from(offset)
                .unwrap_or(usize::MAX)
                .min(self.character_count())
        };
        Ok(self.iter(position))
    }

    /// Construct an exact UTF-8 byte boundary, rejecting out-of-range/mid-scalar input.
    pub fn iter_at_byte(&self, byte: usize) -> Result<TextIter, TextBufferError> {
        let offset = self
            .document
            .bytes
            .binary_search(&byte)
            .map_err(|_| TextBufferError::InvalidByteIndex)?;
        Ok(self.iter(offset))
    }

    /// Start of a paragraph; a line beyond the last selects the buffer end.
    pub fn iter_at_line(&self, line: usize) -> TextIter {
        self.iter(
            self.document
                .lines
                .get(line)
                .copied()
                .unwrap_or_else(|| self.character_count()),
        )
    }

    fn requested_line_end(&self, line: usize) -> usize {
        let start = self.document.lines[line];
        if self.document.ends_line(start) {
            start
        } else {
            self.document.delimiter(line)
        }
    }

    /// Paragraph-relative scalar offset, clipped before that line's delimiter.
    pub fn iter_at_line_offset(&self, line: usize, offset: usize) -> TextIter {
        let Some(start) = self.document.lines.get(line).copied() else {
            return self.iter(self.character_count());
        };
        self.iter(start + offset.min(self.requested_line_end(line) - start))
    }

    /// Paragraph-relative UTF-8 index, clipped to the delimiter; an index before
    /// that clipping boundary must identify the beginning of a UTF-8 scalar.
    pub fn iter_at_line_index(
        &self,
        line: usize,
        index: usize,
    ) -> Result<TextIter, TextBufferError> {
        let Some(start) = self.document.lines.get(line).copied() else {
            return Ok(self.iter(self.character_count()));
        };
        let end = self.requested_line_end(line);
        let byte = self.document.bytes[start]
            + index.min(self.document.bytes[end] - self.document.bytes[start]);
        self.iter_at_byte(byte)
    }

    /// Current position of a mark in this historical image.
    pub fn iter_at_mark(&self, handle: TextMarkHandle) -> Result<TextIter, TextBufferError> {
        Ok(self.iter(self.marks[self.mark_index(handle)?].offset))
    }

    /// Validate and derive all scalar/byte/paragraph coordinate units together.
    pub fn coordinates(&self, iter: TextIter) -> Result<TextIterCoordinates, TextBufferError> {
        let offset = self.validate(iter)?;
        let line = self.document.line_at(offset);
        let start = self.document.lines[line];
        let end = self.document.line_end(line);
        Ok(TextIterCoordinates {
            offset,
            byte_offset: self.document.bytes[offset],
            line,
            line_offset: offset - start,
            line_index: self.document.bytes[offset] - self.document.bytes[start],
            characters_in_line: end - start,
            bytes_in_line: self.document.bytes[end] - self.document.bytes[start],
            starts_line: offset == start,
            ends_line: self.document.ends_line(offset),
            is_end: offset == self.character_count(),
        })
    }

    /// Scalar following the iterator; None is the end sentinel rather than a NUL scalar.
    pub fn character(&self, iter: TextIter) -> Result<Option<char>, TextBufferError> {
        Ok(self.document.character(self.validate(iter)?))
    }

    /// Compare scalar positions after owner/generation admission; snapshots accept their own
    /// iterators, current-buffer wrappers reject old generations. Errors replace GTK preconditions.
    pub fn compare_iters(
        &self,
        first: TextIter,
        second: TextIter,
    ) -> Result<std::cmp::Ordering, TextBufferError> {
        let first = self.validate(first)?;
        let second = self.validate(second)?;
        Ok(first.cmp(&second))
    }

    /// gtk_text_iter_equal compares the two recorded positions without a validity check: stale
    /// iterators of one document compare by position, iterators of two documents never match.
    pub fn equal_iters(&self, first: TextIter, second: TextIter) -> Result<bool, TextBufferError> {
        Ok(first.owner == second.owner && first.offset == second.offset)
    }

    /// Return ascending original endpoints; equal inputs keep their original order.
    /// No text, mark, generation or caller iterator is modified.
    pub fn order_iters(
        &self,
        first: TextIter,
        second: TextIter,
    ) -> Result<TextIterRange, TextBufferError> {
        Ok(
            if self.compare_iters(first, second)? == std::cmp::Ordering::Greater {
                TextIterRange {
                    start: second,
                    end: first,
                }
            } else {
                TextIterRange {
                    start: first,
                    end: second,
                }
            },
        )
    }

    /// Membership includes start and excludes end, including the buffer-end sentinel; empty ranges
    /// contain nothing and reversed ranges refuse. All iterator admissions precede ordering.
    pub fn iter_in_range(
        &self,
        iter: TextIter,
        range: TextIterRange,
    ) -> Result<bool, TextBufferError> {
        let offset = self.validate(iter)?;
        let start = self.validate(range.start)?;
        let end = self.validate(range.end)?;
        if start > end {
            return Err(TextBufferError::ReversedIterRange);
        }
        Ok(start <= offset && offset < end)
    }

    /// Reposition an iterator by GTK setter rules; local line units include delimiters, unlike
    /// the clipped constructors.
    pub fn reposition_iter(
        &self,
        iter: TextIter,
        request: TextIterPositionRequest,
    ) -> Result<TextIter, TextBufferError> {
        let origin = self.validate(iter)?;
        let offset = match request {
            TextIterPositionRequest::Offset(offset) => {
                if offset < 0 {
                    self.character_count()
                } else {
                    (offset as usize).min(self.character_count())
                }
            }
            TextIterPositionRequest::Line(line) => {
                let line = usize::try_from(line)
                    .ok()
                    .filter(|line| *line < self.line_count())
                    .unwrap_or(self.line_count() - 1);
                self.document.lines[line]
            }
            TextIterPositionRequest::LineOffset(offset) => {
                let line = self.document.line_at(origin);
                let start = self.document.lines[line];
                let length = self.document.line_end(line) - start;
                let offset =
                    usize::try_from(offset).map_err(|_| TextBufferError::InvalidLineOffset)?;
                if offset > length {
                    return Err(TextBufferError::InvalidLineOffset);
                }
                start + offset
            }
            TextIterPositionRequest::LineIndex(index) => {
                let line = self.document.line_at(origin);
                let start = self.document.bytes[self.document.lines[line]];
                let length = self.document.bytes[self.document.line_end(line)] - start;
                let index =
                    usize::try_from(index).map_err(|_| TextBufferError::InvalidByteIndex)?;
                if index > length {
                    return Err(TextBufferError::InvalidByteIndex);
                }
                self.document
                    .bytes
                    .binary_search(&(start + index))
                    .map_err(|_| TextBufferError::InvalidByteIndex)?
            }
            TextIterPositionRequest::VisibleLineOffset(count) => {
                self.visible_line_position(origin, count, false)?
            }
            TextIterPositionRequest::VisibleLineIndex(count) => {
                self.visible_line_position(origin, count, true)?
            }
            TextIterPositionRequest::End => self.character_count(),
        };
        Ok(self.iter(offset))
    }

    // Visible prefix setters reset to the logical line start; the offset form stays in the line.
    // GTK's byte form walks on to the buffer end, carrying the walked bytes into a later line.
    fn visible_line_position(
        &self,
        origin: usize,
        count: i32,
        bytes: bool,
    ) -> Result<usize, TextBufferError> {
        let line = self.document.line_at(origin);
        let start = self.document.lines[line];
        let mut end = self.document.line_end(line);
        if count <= 0 {
            return Ok(if bytes && count < 0 { end } else { start });
        }
        if bytes {
            end = self.character_count();
        }
        let ranges = self.visible_ranges(self.iter(start), self.iter(end))?;
        let mut remaining = count as usize;
        for range in ranges {
            let length = if bytes {
                self.document.bytes[range.end] - self.document.bytes[range.start]
            } else {
                range.end - range.start
            };
            if remaining <= length {
                return if bytes {
                    Ok(self
                        .visible_byte_landing(start, self.document.bytes[range.start] + remaining))
                } else {
                    Ok(range.start + remaining)
                };
            }
            remaining -= length;
        }
        Ok(end)
    }

    // The character holding the byte; on a later line than the source line start, GTK applies
    // the whole walked byte count as that line's index (clamped to the line).
    fn visible_byte_landing(&self, source: usize, byte: usize) -> usize {
        let bytes = &self.document.bytes;
        let holding = |byte: usize| bytes.binary_search(&byte).unwrap_or_else(|next| next - 1);
        let landing = holding(byte).min(self.character_count());
        let line = self.document.line_at(landing);
        let first = self.document.lines[line];
        // A quota spent exactly at a line end stops at the next line start (GTK's segment walk).
        if line == self.document.line_at(source) || bytes[first] == byte {
            return landing;
        }
        let index = byte - bytes[source];
        let last = self.document.line_end(line);
        holding((bytes[first] + index).min(bytes[last]))
    }

    /// Ordered half-open text without embedded objects, accepting reversed valid endpoints.
    pub fn text_between(
        &self,
        first: TextIter,
        second: TextIter,
    ) -> Result<String, TextBufferError> {
        let range = ordered(self.validate(first)?, self.validate(second)?);
        Ok(self.extract_ranges(&[range], false))
    }

    /// Ordered half-open text including U+FFFC for embedded objects.
    pub fn slice_between(
        &self,
        first: TextIter,
        second: TextIter,
    ) -> Result<String, TextBufferError> {
        let range = ordered(self.validate(first)?, self.validate(second)?);
        Ok(self.extract_ranges(&[range], true))
    }

    /// Sorted selection, while mark offsets retain insertion/anchor direction.
    pub fn selection_bounds(&self) -> TextSelection {
        ordered(
            self.protected_mark(self.insert).offset,
            self.protected_mark(self.selection_bound).offset,
        )
    }

    /// Navigate one document, returning the position and GTK's boolean result (distinct from
    /// movement); negative counts reverse direction. Visible variants keep gtktextiter.c's quirk.
    pub fn move_iter(
        &self,
        iter: TextIter,
        kind: TextIterMoveKind,
        count: i32,
    ) -> Result<(TextIter, bool), TextBufferError> {
        let origin = self.validate(iter)?;
        let normalized_count = if count == i32::MIN {
            i32::MIN + 1
        } else {
            count
        };
        let resolved = if normalized_count < 0 {
            kind.reverse()
        } else {
            kind
        };
        let steps = normalized_count.unsigned_abs() as usize;
        let (offset, returned) = if steps == 0 {
            (origin, false)
        } else {
            match resolved {
                TextIterMoveKind::ForwardWordEnds
                | TextIterMoveKind::BackwardWordStarts
                | TextIterMoveKind::ForwardVisibleWordEnds
                | TextIterMoveKind::BackwardVisibleWordStarts => self.word_motion(
                    origin,
                    steps,
                    matches!(
                        resolved,
                        TextIterMoveKind::ForwardWordEnds
                            | TextIterMoveKind::ForwardVisibleWordEnds
                    ),
                    matches!(
                        resolved,
                        TextIterMoveKind::ForwardVisibleWordEnds
                            | TextIterMoveKind::BackwardVisibleWordStarts
                    ),
                )?,
                TextIterMoveKind::ForwardSentenceEnds
                | TextIterMoveKind::BackwardSentenceStarts => self
                    .sentence_map()?
                    .move_sentence(
                        origin,
                        steps,
                        matches!(resolved, TextIterMoveKind::ForwardSentenceEnds),
                    )
                    .map_err(TextBufferError::CursorBoundary)?,
                TextIterMoveKind::ForwardCursorPositions => {
                    self.cursor_motion(origin, steps, true, false)?
                }
                TextIterMoveKind::BackwardCursorPositions => {
                    self.cursor_motion(origin, steps, false, false)?
                }
                TextIterMoveKind::ForwardVisibleCursorPositions => {
                    self.cursor_motion(origin, steps, true, true)?
                }
                TextIterMoveKind::BackwardVisibleCursorPositions => {
                    self.cursor_motion(origin, steps, false, true)?
                }
                TextIterMoveKind::ForwardChars => {
                    let next = origin.saturating_add(steps).min(self.character_count());
                    (next, next != origin && next < self.character_count())
                }
                TextIterMoveKind::BackwardChars => {
                    let next = origin.saturating_sub(steps);
                    (next, next != origin)
                }
                TextIterMoveKind::ForwardLines => {
                    if origin == self.character_count() {
                        (origin, false)
                    } else {
                        let next_line = self.document.line_at(origin).saturating_add(steps);
                        let next = self
                            .document
                            .lines
                            .get(next_line)
                            .copied()
                            .unwrap_or_else(|| self.character_count());
                        (next, next < self.character_count())
                    }
                }
                TextIterMoveKind::BackwardLines => {
                    let line = self.document.line_at(origin);
                    let next_line = line.saturating_sub(steps);
                    let next = self.document.lines[next_line];
                    (
                        next,
                        if steps == 1 {
                            next != origin
                        } else {
                            next_line != line
                        },
                    )
                }
                TextIterMoveKind::ForwardVisibleLines => {
                    self.visible_line_motion(origin, steps, true)?
                }
                TextIterMoveKind::BackwardVisibleLines => {
                    self.visible_line_motion(origin, steps, false)?
                }
            }
        };
        Ok((self.iter(offset), returned))
    }

    pub fn word_map(&self) -> Result<Rc<crate::text_boundaries::TextWordMap>, TextBufferError> {
        if let Some(cached) = self.words.borrow().as_ref() {
            return Ok(cached.clone());
        }
        let map = self.word_map_with_language(None)?;
        *self.words.borrow_mut() = Some(map.clone());
        Ok(map)
    }

    pub fn word_map_with_language(
        &self,
        default_language: Option<&str>,
    ) -> Result<Rc<crate::text_boundaries::TextWordMap>, TextBufferError> {
        let languages = self
            .document
            .lines
            .iter()
            .map(|start| {
                self.iter(*start)
                    .get_language(self, default_language)
                    .map_err(|error| match error {
                        TextBufferAttributeError::Buffer(error) => error,
                        TextBufferAttributeError::Attributes(_) => {
                            TextBufferError::WordLanguageResolution
                        }
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let borrowed: Vec<_> = languages.iter().map(Option::as_deref).collect();
        let map = crate::text_boundaries::TextWordMap::for_gtk_paragraph_starts_with_defaults(
            self.text(),
            usize::MAX,
            &self.document.lines,
            &borrowed,
            self.word_dictionary.as_deref(),
            &self.word_defaults,
        )
        .map_err(TextBufferError::CursorBoundary)?;
        Ok(Rc::new(map))
    }

    /// Strict callers can require dictionary-assisted Thai analysis. The normal
    /// word API follows class transitions even when optional data cannot be loaded.
    pub fn word_map_requiring_dictionary(
        &self,
    ) -> Result<Rc<crate::text_boundaries::TextWordMap>, TextBufferError> {
        let map = self.word_map()?;
        if let Some(paragraph) = map.dictionary_paragraphs().first() {
            return Err(TextBufferError::WordDictionaryRequired {
                paragraph: *paragraph,
            });
        }
        Ok(map)
    }

    pub fn starts_word(&self, iter: TextIter) -> Result<bool, TextBufferError> {
        let offset = self.validate(iter)?;
        self.word_map()?
            .flags_at(offset)
            .map(|flags| flags.start)
            .map_err(TextBufferError::CursorBoundary)
    }

    pub fn ends_word(&self, iter: TextIter) -> Result<bool, TextBufferError> {
        let offset = self.validate(iter)?;
        self.word_map()?
            .flags_at(offset)
            .map(|flags| flags.end)
            .map_err(TextBufferError::CursorBoundary)
    }

    pub fn inside_word(&self, iter: TextIter) -> Result<bool, TextBufferError> {
        let offset = self.validate(iter)?;
        self.word_map()?
            .inside_word(offset)
            .map_err(TextBufferError::CursorBoundary)
    }

    fn word_motion(
        &self,
        origin: usize,
        steps: usize,
        forward: bool,
        visible_only: bool,
    ) -> Result<(usize, bool), TextBufferError> {
        let map = self.word_map()?;
        let positions = map.positions(forward);
        let mut next = origin;
        let mut remaining = steps;
        let mut admit = |offset| {
            if !visible_only || !self.boolean_offset(offset, TextBooleanProperty::Invisible, false)
            {
                next = offset;
                remaining -= 1;
            }
            remaining == 0
        };
        if forward {
            let first = positions.partition_point(|offset| *offset <= origin);
            for offset in &positions[first..] {
                if admit(*offset) {
                    break;
                }
            }
        } else {
            let before = positions.partition_point(|offset| *offset < origin);
            for offset in positions[..before].iter().rev() {
                if admit(*offset) {
                    break;
                }
            }
        }
        Ok((next, next != origin && next < self.character_count()))
    }

    pub fn sentence_map(
        &self,
    ) -> Result<Rc<crate::text_boundaries::TextSentenceMap>, TextBufferError> {
        if let Some(cached) = self.document.sentences.borrow().as_ref() {
            return Ok(cached.clone());
        }
        let map = Rc::new(
            crate::text_boundaries::TextSentenceMap::for_gtk_paragraph_starts(
                self.text(),
                usize::MAX,
                &self.document.lines,
            )
            .map_err(TextBufferError::CursorBoundary)?,
        );
        *self.document.sentences.borrow_mut() = Some(map.clone());
        Ok(map)
    }

    pub fn starts_sentence(&self, iter: TextIter) -> Result<bool, TextBufferError> {
        let offset = self.validate(iter)?;
        self.sentence_map()?
            .flags_at(offset)
            .map(|flags| flags.start)
            .map_err(TextBufferError::CursorBoundary)
    }

    pub fn ends_sentence(&self, iter: TextIter) -> Result<bool, TextBufferError> {
        let offset = self.validate(iter)?;
        self.sentence_map()?
            .flags_at(offset)
            .map(|flags| flags.end)
            .map_err(TextBufferError::CursorBoundary)
    }

    pub fn inside_sentence(&self, iter: TextIter) -> Result<bool, TextBufferError> {
        let offset = self.validate(iter)?;
        self.sentence_map()?
            .inside_sentence(offset)
            .map_err(TextBufferError::CursorBoundary)
    }

    pub fn cursor_map(&self) -> Result<Rc<crate::text_boundaries::TextCursorMap>, TextBufferError> {
        if let Some(cached) = self.document.cursors.borrow().as_ref() {
            return Ok(cached.clone());
        }
        let map = Rc::new(
            crate::text_boundaries::TextCursorMap::for_gtk_paragraph_starts(
                self.text(),
                usize::MAX,
                &self.document.lines,
            )
            .map_err(TextBufferError::CursorBoundary)?,
        );
        *self.document.cursors.borrow_mut() = Some(map.clone());
        Ok(map)
    }

    // Cursor positions of the paragraph holding `offset` and two on each side, as a map and
    // the offset of its first scalar. The whole-document map costs a full Unicode boundary
    // pass after every edit, yet a caret step or a backspace never leaves this window.
    fn nearby_cursors(
        &self,
        offset: usize,
    ) -> Result<(crate::text_boundaries::TextCursorMap, usize), TextBufferError> {
        const REACH: usize = 2;
        let document = &self.document;
        let line = document.line_at(offset);
        let first = line.saturating_sub(REACH);
        let last = (line + REACH).min(document.lines.len() - 1);
        let start = document.lines[first];
        let starts: Vec<usize> = document.lines[first..=last]
            .iter()
            .map(|paragraph| paragraph - start)
            .collect();
        let map = crate::text_boundaries::TextCursorMap::for_gtk_paragraph_starts(
            document.slice(start, document.line_end(last)),
            usize::MAX,
            &starts,
        )
        .map_err(TextBufferError::CursorBoundary)?;
        Ok((map, start))
    }

    // Whether the window alone decides a position: its rim may still depend on the
    // paragraph beyond it, unless the rim is an end of the document.
    fn settled_nearby(&self, start: usize, size: usize, local: usize) -> bool {
        (local > 0 || start == 0) && (local < size || start + size == self.character_count())
    }

    // `count` cursor steps from `offset` and whether backspace there deletes one scalar;
    // None when only the whole-document map can tell.
    fn nearby_cursor_step(
        &self,
        offset: usize,
        count: i64,
    ) -> Result<Option<(usize, bool)>, TextBufferError> {
        if self.document.cursors.borrow().is_some() {
            return Ok(None);
        }
        let (map, start) = self.nearby_cursors(offset)?;
        let (local, size) = (offset - start, map.scalar_count());
        if !self.settled_nearby(start, size, local) {
            return Ok(None);
        }
        let boundary = TextBufferError::CursorBoundary;
        let next = map.move_cursor(local, count).map_err(boundary)?.scalar_offset;
        if !self.settled_nearby(start, size, next) {
            return Ok(None);
        }
        let deletes = map.backspace_deletes_character(local).map_err(boundary)?;
        Ok(Some((start + next, deletes)))
    }

    pub fn is_cursor_position(&self, iter: TextIter) -> Result<bool, TextBufferError> {
        let offset = self.validate(iter)?;
        if self.document.cursors.borrow().is_none() {
            let (map, start) = self.nearby_cursors(offset)?;
            if self.settled_nearby(start, map.scalar_count(), offset - start) {
                return map
                    .is_cursor_position(offset - start)
                    .map_err(TextBufferError::CursorBoundary);
            }
        }
        self.cursor_map()?
            .is_cursor_position(offset)
            .map_err(TextBufferError::CursorBoundary)
    }

    fn cursor_motion(
        &self,
        origin: usize,
        steps: usize,
        forward: bool,
        visible_only: bool,
    ) -> Result<(usize, bool), TextBufferError> {
        if !visible_only {
            let count = steps as i64;
            let count = if forward { count } else { -count };
            let next = match self.nearby_cursor_step(origin, count)? {
                Some((next, _)) => next,
                None => self
                    .cursor_map()?
                    .move_cursor(origin, count)
                    .map_err(TextBufferError::CursorBoundary)?
                    .scalar_offset,
            };
            return Ok((next, next != origin && next < self.character_count()));
        }
        let map = self.cursor_map()?;
        let visible = self.visible_ranges(self.iter(0), self.iter(self.character_count()))?;
        let is_visible = |offset| {
            let index = visible.partition_point(|range| range.end <= offset);
            offset == self.character_count()
                || visible
                    .get(index)
                    .is_some_and(|range| range.start <= offset)
        };
        let mut next = origin;
        let mut remaining = steps;
        let mut admit = |offset| {
            if is_visible(offset) {
                next = offset;
                remaining -= 1;
            }
            remaining == 0
        };
        if forward {
            for boundary in map
                .boundaries()
                .iter()
                .filter(|boundary| boundary.scalar_offset > origin)
            {
                if admit(boundary.scalar_offset) {
                    break;
                }
            }
        } else {
            for boundary in map
                .boundaries()
                .iter()
                .rev()
                .filter(|boundary| boundary.scalar_offset < origin)
            {
                if admit(boundary.scalar_offset) {
                    break;
                }
            }
        }
        Ok((next, next != origin && next < self.character_count()))
    }

    fn visible_line_motion(
        &self,
        origin: usize,
        steps: usize,
        forward: bool,
    ) -> Result<(usize, bool), TextBufferError> {
        let visible = self.visible_ranges(self.iter(0), self.iter(self.character_count()))?;
        let mut offset = origin;
        if steps == 1 {
            return Ok(self.visible_line_step(offset, forward, &visible));
        }
        let mut remaining = steps;
        loop {
            let (next, returned) = self.visible_line_step(offset, forward, &visible);
            offset = next;
            // GTK evaluates the step before count>0, including its final extra step.
            if !returned || remaining == 0 {
                break;
            }
            remaining -= 1;
        }
        Ok((offset, remaining == 0))
    }

    fn visible_line_step(
        &self,
        mut offset: usize,
        forward: bool,
        visible: &[TextSelection],
    ) -> (usize, bool) {
        let is_visible = |position| {
            let index = visible.partition_point(|range| range.end <= position);
            position == self.character_count()
                || visible
                    .get(index)
                    .is_some_and(|range| range.start <= position)
        };
        loop {
            let line = self.document.line_at(offset);
            if forward {
                if offset == self.character_count() {
                    return (offset, false);
                }
                offset = self
                    .document
                    .lines
                    .get(line + 1)
                    .copied()
                    .unwrap_or_else(|| self.character_count());
                if offset == self.character_count() {
                    return (offset, false);
                }
            } else {
                let previous = self.document.lines[line.saturating_sub(1)];
                if previous == offset {
                    return (offset, false);
                }
                offset = previous;
            }
            if is_visible(offset) {
                return (offset, true);
            }
            loop {
                if forward {
                    offset += 1;
                    if offset == self.character_count() {
                        return (offset, false);
                    }
                } else {
                    if offset == 0 {
                        return (offset, false);
                    }
                    offset -= 1;
                }
                if is_visible(offset) {
                    return (offset, true);
                }
                if (forward && self.document.ends_line(offset))
                    || (!forward && offset == self.document.lines[self.document.line_at(offset)])
                {
                    break;
                }
            }
        }
    }

    /// Move to the current line delimiter, or the next line's delimiter if already
    /// at/past it. The end sentinel stays terminal; no native visual-line motion occurs.
    pub fn forward_to_line_end(&self, iter: TextIter) -> Result<TextIter, TextBufferError> {
        let offset = self.validate(iter)?;
        let line = self.document.line_at(offset);
        let end = self.document.delimiter(line);
        if offset < end {
            return Ok(self.iter(end));
        }
        if line + 1 == self.line_count() {
            return Ok(self.iter(self.character_count()));
        }
        let next = line + 1;
        let start = self.document.lines[next];
        Ok(self.iter(if self.document.ends_line(start) {
            start
        } else {
            self.document.delimiter(next)
        }))
    }

    /// Copy for deriving the next image; word analysis is recomputed lazily.
    fn copy_state(&self) -> Self {
        Self {
            owner: self.owner,
            owner_buffer: self.owner_buffer.clone(),
            document: self.document.clone(),
            marks: self.marks.clone(),
            revision: self.revision,
            text_generation: self.text_generation,
            modified: self.modified,
            insert: self.insert,
            selection_bound: self.selection_bound,
            tags: self.tags.clone(),
            intervals: self.intervals.clone(),
            objects: self.objects.clone(),
            words: RefCell::new(None),
            word_dictionary: self.word_dictionary.clone(),
            word_defaults: self.word_defaults.clone(),
        }
    }

    fn protected_mark(&self, handle: TextMarkHandle) -> &TextMarkSnapshot {
        &self.marks[self.mark_index(handle).expect("protected selection mark")]
    }

    /// Advance (or retreat) before each scalar predicate; a reached non-end limit is eligible.
    fn find_char(
        &self,
        iter: TextIter,
        limit: Option<TextIter>,
        forward: bool,
        mut predicate: impl FnMut(char) -> bool,
    ) -> Result<(TextIter, bool), TextBufferError> {
        let report = self.find_char_report(iter, limit, forward, |character| {
            Ok::<_, std::convert::Infallible>(predicate(character))
        })?;
        Ok((report.position, report.matched))
    }

    /// The char-find walk with a fallible predicate. A predicate error stops the walk and
    /// leaves the position at the start; the report keeps the error as returned.
    pub fn find_char_report<E>(
        &self,
        iter: TextIter,
        limit: Option<TextIter>,
        forward: bool,
        mut predicate: impl FnMut(char) -> Result<bool, E>,
    ) -> Result<TextCharFindReport<E>, TextBufferError> {
        let start = self.validate(iter)?;
        let bound = match limit {
            Some(limit) => self.validate(limit)?,
            None if forward => self.character_count(),
            None => 0,
        };
        let mut report = TextCharFindReport {
            start,
            position: iter,
            last_queried: None,
            calls: 0,
            matched: false,
            error: None,
        };
        let mut offset = start;
        loop {
            match forward {
                true if offset < bound => offset += 1,
                false if offset > bound => offset -= 1,
                _ => break,
            }
            let Some(character) = self.document.character(offset) else {
                break;
            };
            report.calls += 1;
            report.last_queried = Some(offset);
            match predicate(character) {
                Ok(false) => {}
                Ok(true) => {
                    report.matched = true;
                    break;
                }
                Err(error) => {
                    report.error = Some(error);
                    return Ok(report);
                }
            }
        }
        report.position = self.iter(offset);
        Ok(report)
    }
}

/// Committed operation classification; text edits bundle automatic mark movement and the modified
/// flag in one event, unlike GTK's pre-edit/default-handler and separate property/signal sequence.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TextBufferChangeKind {
    /// One atomic delete-then-insert text operation.
    TextEdited {
        /// Removed scalar range in the previous image.
        range: TextSelection,
        inserted: usize,
    },
    MarkCreated(TextMarkSnapshot),
    /// Explicit movement, emitted even when the offset is unchanged.
    MarkMoved {
        before: TextMarkSnapshot,
        after: TextMarkSnapshot,
    },
    /// Removed identity; the event retains its old name and offset.
    MarkDeleted(TextMarkSnapshot),
    MarkVisibilityChanged(TextMarkSnapshot),
    SelectionChanged,
    ModifiedChanged,
    /// Explicit immutable word-analysis service changed; text iterators remain valid.
    WordDictionaryChanged,
    WordDefaultsChanged,
    TagsChanged,
    /// Table membership, priorities or properties were synchronized; removal also
    /// purges retired admissions. This is a post-commit Rust event, not GTK ordering.
    TagTableChanged,
}

/// Complete immutable committed before/after state; callbacks may already have
/// installed newer revisions by the time the initiating method returns.
#[derive(Clone, Debug)]
pub struct TextBufferChange {
    pub kind: TextBufferChangeKind,
    pub before: Rc<TextBufferSnapshot>,
    pub after: Rc<TextBufferSnapshot>,
    /// The outer user action open when the image was replaced, if any.
    pub user_action: Option<TextUserActionId>,
}

/// Sealed identity of one outer user action, issued at its begin and never reused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TextUserActionId(OwnerId);

/// Nesting depth of automatic user actions (interactive edits) one buffer admits at once.
pub const MAX_AUTOMATIC_USER_ACTIONS: usize = 64;

// One automatic action's claim on the level it opened; closing that level invalidates it.
struct ActionLease {
    level: u32,
    valid: bool,
}

/// Bounded char-find report: the last queried offset, how often the predicate ran, whether it
/// matched and the predicate's own error; no per-character history is kept.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextCharFindReport<E> {
    pub start: usize,
    pub position: TextIter,
    pub last_queried: Option<usize>,
    pub calls: usize,
    pub matched: bool,
    pub error: Option<E>,
}

/// Only outer user-action boundaries emit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextUserActionKind {
    Began,
    Ended,
}

/// Outer user-action boundary; before is the image captured at the outer begin.
#[derive(Clone, Debug)]
pub struct TextUserActionEvent {
    pub kind: TextUserActionKind,
    pub action: TextUserActionId,
    pub before: Rc<TextBufferSnapshot>,
    pub after: Rc<TextBufferSnapshot>,
}

struct State {
    image: Rc<TextBufferSnapshot>,
    mark_objects: Vec<(TextMarkHandle, TextMark)>,
    next_mark: u64,
    action_depth: u32,
    action_before: Option<Rc<TextBufferSnapshot>>,
    action_id: Option<TextUserActionId>,
    lease_slots: Vec<Option<ActionLease>>,
}

struct Inner {
    state: RefCell<State>,
    has_selection: Cell<bool>,
    notified_cursor: Cell<usize>,
    changed: Signal<TextBufferChange>,
    user_action: Signal<TextUserActionEvent>,
    property_notify: Signal<TextBufferPropertyNotification>,
    mark_notify: Signal<TextMarkNotification>,
    table: TextTagTable,
    table_handler: Cell<Option<HandlerId>>,
    table_peer: Cell<Option<OwnerId>>,
    class: RefCell<Rc<dyn TextBufferClass>>,
    before_operation: Signal<TextBufferOperation>,
    text_property_notify: Signal<()>,
    text_notify_depth: Cell<usize>,
    text_notify_pending: Cell<bool>,
    cursor_notify_pending: Cell<bool>,
    formats: RefCell<TextBufferFormats>,
    paste_done: Signal<TextBufferPasteDone>,
    paste_done_after: Signal<TextBufferPasteDone>,
    target_list_notify: Signal<TextBufferTargetListProperty>,
    selection_clipboards: RefCell<Vec<(crate::clipboard::Clipboard, usize)>>,
    /// Selection clipboards this buffer claimed for its current selection (GTK owns them at
    /// once; HexTk's claim may still be pending).
    claimed_selections: RefCell<Vec<crate::clipboard::Clipboard>>,
    selection_owner: RefCell<Option<crate::clipboard::ClipboardOwner>>,
}

/// Shared local buffer with protected right-gravity selection marks; each edit builds the next
/// image before one commit. Plain edits bypass editability; interactive ones enforce permissions.
#[derive(Clone)]
pub struct TextBuffer {
    inner: Rc<Inner>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(handler) = self.table_handler.take() {
            self.table.disconnect_synchronize(handler);
        }
        if let Some(peer) = self.table_peer.take() {
            self.table.unregister_buffer(peer);
        }
    }
}

impl Default for TextBuffer {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone)]
pub struct WeakTextBuffer {
    inner: Weak<Inner>,
}

impl WeakTextBuffer {
    pub fn upgrade(&self) -> Option<TextBuffer> {
        self.inner.upgrade().map(|inner| TextBuffer { inner })
    }
}

fn ordered(a: usize, b: usize) -> TextSelection {
    TextSelection {
        start: a.min(b),
        end: a.max(b),
    }
}

fn check_text(text: &str) -> Result<(), TextBufferError> {
    if text.contains('\0') {
        return Err(TextBufferError::EmbeddedNul);
    }
    Ok(())
}

/// Document with range replaced by text, plus the inserted scalar count. Offsets before the
/// edit are kept and those after it shifted; only the edited stretch is scanned again.
fn edited_document(old: &Document, range: TextSelection, text: &str) -> (Document, usize) {
    let (first, last) = (old.bytes[range.start], old.bytes[range.end]);
    let inserted = text.chars().count();
    let result = [&old.text[..first], text, &old.text[last..]].concat();
    let mut bytes = Vec::with_capacity(old.bytes.len() + inserted);
    bytes.extend_from_slice(&old.bytes[..range.start]);
    bytes.extend(text.char_indices().map(|(byte, _)| first + byte));
    let moved = first + text.len();
    bytes.extend(old.bytes[range.end..].iter().map(|byte| byte - last + moved));
    let lines = edited_lines(&old.lines, range, inserted, &result, &bytes);
    let document = Document {
        text: result,
        bytes,
        lines,
        cursors: RefCell::new(None),
        sentences: RefCell::new(None),
    };
    (document, inserted)
}

// Paragraph starts after an edit. A start depends on the delimiter before it, and a CR beside
// the edit can join or leave a CRLF pair, so starts from range.start to just past the new text
// are found again; earlier ones are kept and later ones move with the text.
fn edited_lines(
    old: &[usize],
    range: TextSelection,
    inserted: usize,
    text: &str,
    bytes: &[usize],
) -> Vec<usize> {
    let kept = old.partition_point(|start| *start < range.start);
    let later = old.partition_point(|start| *start <= range.end);
    let mut lines = Vec::with_capacity(old.len() + 8);
    lines.extend_from_slice(&old[..kept]);
    if range.start == 0 {
        lines.push(0);
    }
    let scan = range.start.saturating_sub(1);
    let end = range.start + inserted;
    let mut characters = text[bytes[scan]..].chars().peekable();
    let mut offset = scan;
    while offset < end {
        let Some(character) = characters.next() else {
            break;
        };
        offset += 1;
        if character == '\r' && characters.peek() == Some(&'\n') {
            characters.next();
            offset += 1;
        }
        // A pair that reaches past the new text ends where the old list already has a start.
        if matches!(character, '\r' | '\n' | PARAGRAPH_SEPARATOR)
            && offset >= range.start.max(1)
            && offset <= end
        {
            lines.push(offset);
        }
    }
    lines.extend(old[later..].iter().map(|start| start - range.end + end));
    lines
}

/// Collapse a mark through the deleted range, then apply its gravity at the insertion.
fn shift_mark(mark: &mut TextMarkSnapshot, range: TextSelection, inserted: usize) {
    let position = if mark.offset >= range.end {
        mark.offset - (range.end - range.start)
    } else {
        mark.offset.min(range.start)
    };
    mark.offset = if position > range.start
        || (position == range.start && mark.gravity == TextMarkGravity::Right)
    {
        position + inserted
    } else {
        position
    };
}

fn normalize_intervals(intervals: &mut Vec<TextTagRange>) {
    intervals
        .sort_unstable_by_key(|interval| (interval.tag, interval.range.start, interval.range.end));
    let mut retained = 0;
    for read in 0..intervals.len() {
        let interval = intervals[read];
        if interval.range.is_empty() {
            continue;
        }
        if retained > 0
            && intervals[retained - 1].tag == interval.tag
            && intervals[retained - 1].range.end >= interval.range.start
        {
            intervals[retained - 1].range.end =
                intervals[retained - 1].range.end.max(interval.range.end);
        } else {
            intervals[retained] = interval;
            retained += 1;
        }
    }
    intervals.truncate(retained);
}

fn shift_intervals(intervals: &mut Vec<TextTagRange>, range: TextSelection, inserted: usize) {
    let deleted = range.end - range.start;
    let deleted_position = |offset: usize| {
        if offset >= range.end {
            offset - deleted
        } else {
            offset.min(range.start)
        }
    };
    for interval in intervals.iter_mut() {
        interval.range.start = deleted_position(interval.range.start);
        interval.range.end = deleted_position(interval.range.end);
    }
    // GTK cleanup removes collapsed toggles and merges ranges across a deleted gap
    // before replacement insertion determines inheritance.
    normalize_intervals(intervals);
    for interval in intervals.iter_mut() {
        // Toggle-on has right gravity; toggle-off has left gravity.
        if interval.range.start >= range.start {
            interval.range.start += inserted;
        }
        if interval.range.end > range.start {
            interval.range.end += inserted;
        }
    }
}

#[derive(Clone, Copy)]
enum TextBooleanProperty {
    Editable,
    Invisible,
}

#[derive(Clone, Copy)]
enum TextSearchDirection {
    Forward,
    Backward,
}

struct TextSearchEngine<'a> {
    image: &'a TextBufferSnapshot,
    flags: TextSearchFlags,
    visible: Vec<TextSelection>,
}

impl<'a> TextSearchEngine<'a> {
    fn new(image: &'a TextBufferSnapshot, flags: TextSearchFlags) -> Result<Self, TextBufferError> {
        let visible = if flags.contains(TextSearchFlags::VISIBLE_ONLY) {
            image.visible_ranges(image.iter(0), image.iter(image.character_count()))?
        } else {
            Vec::new()
        };
        Ok(Self {
            image,
            flags,
            visible,
        })
    }

    fn fold(&self, text: &str) -> String {
        crate::unicode_normalization::normalize(
            &crate::unicode_normalization::full_casefold(text),
            crate::unicode_normalization::NormalizationForm::Nfd,
        )
    }

    fn visible(&self, offset: usize) -> bool {
        if !self.flags.contains(TextSearchFlags::VISIBLE_ONLY) {
            return true;
        }
        let index = self.visible.partition_point(|range| range.end <= offset);
        self.visible
            .get(index)
            .is_some_and(|range| range.start <= offset)
    }

    fn project(&self, start: usize, end: usize) -> String {
        let document = &self.image.document;
        let mut text = String::with_capacity(document.bytes[end] - document.bytes[start]);
        for offset in start..end {
            let object = self.flags.contains(TextSearchFlags::TEXT_ONLY)
                && self
                    .image
                    .objects
                    .binary_search_by_key(&offset, |slot| slot.offset)
                    .is_ok();
            if !object && self.visible(offset) {
                text.push(document.character(offset).unwrap());
            }
        }
        text
    }

    // Match offsets follow the source's scalar skipping/decomposition accounting; in TEXT_ONLY mode
    // the iterator helper skips any U+FFFC, even a literal one; extraction omits objects.
    fn advance(
        &self,
        mut offset: usize,
        mut count: usize,
        decomposed: bool,
    ) -> Result<usize, TextBufferError> {
        while count > 0 && offset < self.image.character_count() {
            let character = self.image.document.character(offset).unwrap();
            let ignored = !self.visible(offset)
                || self.flags.contains(TextSearchFlags::TEXT_ONLY) && character == '\u{fffc}';
            if !ignored {
                let length = if decomposed {
                    let mut buffer = [0; 4];
                    self.fold(character.encode_utf8(&mut buffer))
                        .chars()
                        .count()
                } else {
                    1
                };
                count = count.saturating_sub(length);
            }
            offset += 1;
        }
        Ok(offset)
    }

    fn find(
        &self,
        text: &str,
        pattern: &str,
        reverse: bool,
    ) -> Result<Option<usize>, TextBufferError> {
        if !self.flags.contains(TextSearchFlags::CASE_INSENSITIVE) {
            let found = if reverse {
                text.rfind(pattern)
            } else {
                text.find(pattern)
            };
            return Ok(found.map(|byte| text[..byte].chars().count()));
        }
        let normal = self.fold(text);
        let mut found = None;
        let mut candidates = normal.char_indices();
        loop {
            let candidate = if reverse {
                candidates.next_back()
            } else {
                candidates.next()
            };
            let Some((byte, _)) = candidate else {
                break;
            };
            if normal.len() - byte < pattern.len() {
                continue;
            }
            if normal[byte..].starts_with(pattern)
                && normal[byte + pattern.len()..]
                    .chars()
                    .next()
                    .is_none_or(|character| {
                        !crate::unicode_normalization::is_unicode_mark(character)
                    })
            {
                found = Some(normal[..byte].chars().count());
                break;
            }
        }
        let Some(mut remaining) = found else {
            return Ok(None);
        };
        let mut original = 0;
        for character in text.chars() {
            if remaining == 0 {
                break;
            }
            let mut buffer = [0; 4];
            remaining = remaining.saturating_sub(
                self.fold(character.encode_utf8(&mut buffer))
                    .chars()
                    .count(),
            );
            original += 1;
        }
        Ok(Some(original))
    }

    fn prefix(&self, text: &str, pattern: &str) -> Result<bool, TextBufferError> {
        if self.flags.contains(TextSearchFlags::CASE_INSENSITIVE) {
            if text.is_empty() || pattern.is_empty() {
                return Ok(false);
            }
            Ok(self.fold(text).starts_with(&self.fold(pattern)))
        } else {
            Ok(text.starts_with(pattern))
        }
    }

    fn match_forward(
        &self,
        start: usize,
        lines: &[String],
    ) -> Result<Option<TextSearchMatch>, TextBufferError> {
        let mut current = start;
        let mut first = None;
        for (index, pattern) in lines.iter().enumerate() {
            let line_end = self
                .image
                .document
                .line_end(self.image.document.line_at(current));
            if current == line_end {
                return Ok(None);
            }
            let text = self.project(current, line_end);
            let offset = if index == 0 {
                self.find(&text, pattern, false)?
            } else {
                self.prefix(&text, pattern)?.then_some(0)
            };
            let Some(offset) = offset else {
                return Ok(None);
            };
            current = self.advance(current, offset, false)?;
            first.get_or_insert(current);
            current = self.advance(
                current,
                pattern.chars().count(),
                self.flags.contains(TextSearchFlags::CASE_INSENSITIVE),
            )?;
        }
        Ok(first.map(|start| TextSearchMatch {
            start: self.image.iter(start),
            end: self.image.iter(current),
        }))
    }

    fn forward(
        &self,
        origin: usize,
        bound: Option<usize>,
        lines: &[String],
    ) -> Result<Option<TextSearchMatch>, TextBufferError> {
        for line in self.image.document.line_at(origin)..self.image.line_count() {
            let start = if line == self.image.document.line_at(origin) {
                origin
            } else {
                self.image.document.lines[line]
            };
            if bound.is_some_and(|bound| start >= bound) {
                return Ok(None);
            }
            if let Some(found) = self.match_forward(start, lines)? {
                return Ok(bound
                    .is_none_or(|bound| found.end.offset <= bound)
                    .then_some(found));
            }
        }
        Ok(None)
    }

    fn backward(
        &self,
        origin: usize,
        bound: Option<usize>,
        patterns: &[String],
    ) -> Result<Option<TextSearchMatch>, TextBufferError> {
        if origin == 0 || self.image.document.line_at(origin) + 1 < patterns.len() {
            return Ok(None);
        }
        let mut start = self.image.document.lines[self.image.document.line_at(origin)];
        if start == origin {
            start = self.previous_line(start);
        }
        let mut end = origin;
        let mut window = std::collections::VecDeque::with_capacity(patterns.len());
        let mut first_end = end;
        for _ in 0..patterns.len() {
            window.push_front(self.project(start, end));
            first_end = end;
            end = start;
            start = self.previous_line(start);
        }
        let mut first_start = end;
        loop {
            if bound.is_some_and(|bound| bound > first_end) {
                return Ok(None);
            }
            let offset = self.find(window.front().unwrap(), &patterns[0], true)?;
            if let Some(offset) = offset {
                let mut matches = true;
                for index in 1..patterns.len() {
                    let text = &window[index];
                    let pattern = &patterns[index];
                    let last = index + 1 == patterns.len();
                    let equal = if self.flags.contains(TextSearchFlags::CASE_INSENSITIVE) {
                        self.prefix(pattern, text)? || last && self.prefix(text, pattern)?
                    } else {
                        text == pattern || last && text.starts_with(pattern)
                    };
                    if !equal {
                        matches = false;
                        break;
                    }
                }
                if matches {
                    let start = self.advance(first_start, offset, false)?;
                    if bound.is_some_and(|bound| start < bound) {
                        return Ok(None);
                    }
                    let count = patterns.iter().map(|line| line.chars().count()).sum();
                    let end = self.advance(
                        start,
                        count,
                        self.flags.contains(TextSearchFlags::CASE_INSENSITIVE),
                    )?;
                    return Ok(Some(TextSearchMatch {
                        start: self.image.iter(start),
                        end: self.image.iter(end),
                    }));
                }
            }
            let previous = self.previous_line(first_start);
            if previous == first_start {
                return Ok(None);
            }
            first_start = previous;
            first_end = self
                .image
                .document
                .line_end(self.image.document.line_at(previous));
            window.pop_back();
            window.push_front(self.project(first_start, first_end));
        }
    }

    fn previous_line(&self, offset: usize) -> usize {
        let line = self.image.document.line_at(offset);
        self.image.document.lines[line.saturating_sub(1)]
    }
}

impl TextBooleanProperty {
    fn value(self, properties: TextTagProperties) -> Option<bool> {
        match self {
            Self::Editable => properties.editable,
            Self::Invisible => properties.invisible,
        }
    }
}

#[derive(Clone, Copy)]
struct BooleanTagEvent {
    offset: usize,
    priority: usize,
    value: Option<bool>,
}

fn permission_ranges(
    image: &TextBufferSnapshot,
    range: TextSelection,
    default_editable: bool,
) -> Result<Vec<TextSelection>, TextBufferError> {
    boolean_ranges(
        image,
        range,
        TextBooleanProperty::Editable,
        default_editable,
        true,
    )
}

fn boolean_ranges(
    image: &TextBufferSnapshot,
    range: TextSelection,
    property: TextBooleanProperty,
    default: bool,
    desired: bool,
) -> Result<Vec<TextSelection>, TextBufferError> {
    if range.is_empty() {
        return Ok(Vec::new());
    }
    let mut events = Vec::with_capacity(image.intervals.len() * 2);
    for interval in &image.intervals {
        let entry = image
            .tags
            .entry(interval.tag)
            .map_err(TextBufferError::Tag)?;
        if let Some(value) = property.value(entry.tag.properties) {
            events.push(BooleanTagEvent {
                offset: interval.range.start,
                priority: entry.priority,
                value: Some(value),
            });
            events.push(BooleanTagEvent {
                offset: interval.range.end,
                priority: entry.priority,
                value: None,
            });
        }
    }
    events.sort_unstable_by_key(|event| (event.offset, event.priority));
    let leaves = image.tags.len().max(1).next_power_of_two();
    let mut priorities = Vec::with_capacity(leaves * 2);
    priorities.resize(leaves * 2, None);
    let mut ranges: Vec<TextSelection> = Vec::with_capacity(events.len() + 1);
    let mut event_index = 0;
    let mut cursor = range.start;
    loop {
        while let Some(event) = events
            .get(event_index)
            .filter(|event| event.offset <= cursor)
        {
            let mut node = leaves + event.priority;
            priorities[node] = event.value;
            while node > 1 {
                node /= 2;
                priorities[node] = priorities[node * 2 + 1].or(priorities[node * 2]);
            }
            event_index += 1;
        }
        if cursor == range.end {
            break;
        }
        let next = events
            .get(event_index)
            .map_or(range.end, |event| event.offset.min(range.end));
        if priorities[1].unwrap_or(default) == desired {
            if let Some(previous) = ranges.last_mut().filter(|previous| previous.end == cursor) {
                previous.end = next;
            } else {
                ranges.push(TextSelection {
                    start: cursor,
                    end: next,
                });
            }
        }
        cursor = next;
    }
    Ok(ranges)
}

impl TextBuffer {
    /// Empty buffer with one paragraph and two protected marks at zero.
    pub fn new() -> Self {
        Self::with_tag_table(TextTagTable::new())
    }

    /// Own an explicit shared table; multiple buffers maintain independent intervals.
    /// Removing an admission invalidates its ranges even when the same tag is re-added.
    pub fn with_tag_table(table: TextTagTable) -> Self {
        Self::with_tag_table_and_selection_locale(
            table,
            crate::selection_data::SelectionTextLocale::default(),
        )
    }

    // Target-list construction uses the shared locale authority; first use freezes the charset
    // target, and returned lists stay cached until a format registration changes.
    pub fn with_tag_table_and_selection_locale(
        table: TextTagTable,
        locale: crate::selection_data::SelectionTextLocale,
    ) -> Self {
        let owner = OwnerId::new();
        let protected = |id, name, visible| TextMarkSnapshot {
            handle: TextMarkHandle { owner, id },
            name: Some(Rc::from(name)),
            gravity: TextMarkGravity::Right,
            offset: 0,
            visible,
        };
        let marks = vec![
            protected(INITIAL_INSERT_MARK_ID, TEXT_INSERT_MARK, true),
            protected(INITIAL_SELECTION_MARK_ID, TEXT_SELECTION_BOUND_MARK, false),
        ];
        let buffer = Self {
            inner: Rc::new_cyclic(|weak| Inner {
                state: RefCell::new(State {
                    image: Rc::new(TextBufferSnapshot {
                        owner,
                        owner_buffer: weak.clone(),
                        document: Rc::new(Document {
                            text: String::new(),
                            bytes: vec![0],
                            lines: vec![0],
                            cursors: RefCell::new(None),
                            sentences: RefCell::new(None),
                        }),
                        insert: marks[0].handle,
                        selection_bound: marks[1].handle,
                        marks,
                        revision: 0,
                        text_generation: 0,
                        modified: false,
                        tags: table.snapshot(),
                        intervals: Vec::new(),
                        objects: Vec::new(),
                        words: RefCell::new(None),
                        word_dictionary: None,
                        word_defaults: Rc::new(crate::text_boundaries::TextWordDefaults::default()),
                    }),
                    mark_objects: Vec::new(),
                    next_mark: INITIAL_NEXT_MARK_ID,
                    action_depth: 0,
                    action_before: None,
                    action_id: None,
                    lease_slots: Vec::new(),
                }),
                has_selection: Cell::new(false),
                notified_cursor: Cell::new(0),
                changed: Signal::new(),
                user_action: Signal::new(),
                property_notify: Signal::new(),
                mark_notify: Signal::new(),
                table: table.clone(),
                table_handler: Cell::new(None),
                table_peer: Cell::new(None),
                class: RefCell::new(Rc::new(DefaultTextBufferClass)),
                before_operation: Signal::new(),
                text_property_notify: Signal::new(),
                text_notify_depth: Cell::new(0),
                text_notify_pending: Cell::new(false),
                cursor_notify_pending: Cell::new(false),
                formats: RefCell::new(TextBufferFormats::new(locale)),
                paste_done: Signal::new(),
                paste_done_after: Signal::new(),
                target_list_notify: Signal::new(),
                selection_clipboards: RefCell::new(Vec::new()),
                claimed_selections: RefCell::new(Vec::new()),
                selection_owner: RefCell::new(None),
            }),
        };
        {
            let mut state = buffer.inner.state.borrow_mut();
            state.mark_objects = state
                .image
                .marks
                .iter()
                .map(|image| {
                    let mark =
                        TextMark::from_parts(image.name.clone(), image.gravity, image.visible);
                    mark.inner.borrow_mut().admission = Some((buffer.downgrade(), image.handle));
                    (image.handle, mark)
                })
                .collect();
        }
        let weak = buffer.downgrade();
        let peer = table.register_buffer(move |handle| {
            if let Some(buffer) = weak.upgrade() {
                buffer.purge_tag(handle);
            }
        });
        buffer.inner.table_peer.set(Some(peer));
        let weak = buffer.downgrade();
        let handler = table.connect_synchronize(move |_| {
            if let Some(buffer) = weak.upgrade() {
                buffer.synchronize_tags();
            }
        });
        buffer.inner.table_handler.set(Some(handler));
        buffer
    }

    /// Insert initial text; nonempty initial text sets modified, as a normal edit.
    pub fn from_text(text: &str) -> Result<Self, TextBufferError> {
        let buffer = Self::new();
        buffer.set_text(text)?;
        Ok(buffer)
    }

    pub fn downgrade(&self) -> WeakTextBuffer {
        WeakTextBuffer {
            inner: Rc::downgrade(&self.inner),
        }
    }

    /// Whether two handles share the exact buffer state.
    pub fn same_buffer(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.inner, &other.inner)
    }

    /// Immutable cached state that becomes historical after later edits.
    pub fn snapshot(&self) -> Rc<TextBufferSnapshot> {
        self.inner.state.borrow().image.clone()
    }

    /// Current plain text, including hidden text and excluding embedded objects.
    pub fn text(&self) -> String {
        let image = self.snapshot();
        image.extract_ranges(&[ordered(0, image.character_count())], false)
    }

    pub fn revision(&self) -> u64 {
        self.inner.state.borrow().image.revision
    }

    pub fn character_count(&self) -> usize {
        self.inner.state.borrow().image.character_count()
    }

    pub fn line_count(&self) -> usize {
        self.inner.state.borrow().image.line_count()
    }

    pub fn modified(&self) -> bool {
        self.inner.state.borrow().image.modified
    }

    pub fn insert_mark(&self) -> TextMarkHandle {
        self.inner.state.borrow().image.insert
    }

    pub fn selection_bound_mark(&self) -> TextMarkHandle {
        self.inner.state.borrow().image.selection_bound
    }

    pub fn named_mark(&self, name: &str) -> Option<TextMarkHandle> {
        self.snapshot().named_mark(name)
    }

    pub fn mark(&self, handle: TextMarkHandle) -> Result<TextMarkSnapshot, TextBufferError> {
        self.snapshot().mark(handle)
    }

    pub fn mark_object(&self, handle: TextMarkHandle) -> Result<TextMark, TextBufferError> {
        let state = self.inner.state.borrow();
        let index = state.image.mark_index(handle)?;
        Ok(state.mark_objects[index].1.clone())
    }

    pub fn get_mark(&self, name: &str) -> Option<TextMark> {
        self.mark_object(self.named_mark(name)?).ok()
    }

    pub fn get_insert(&self) -> TextMark {
        self.get_mark(TEXT_INSERT_MARK)
            .expect("protected insertion mark")
    }

    pub fn get_selection_bound(&self) -> TextMark {
        self.get_mark(TEXT_SELECTION_BOUND_MARK)
            .expect("protected selection mark")
    }

    pub fn mark_objects_at(&self, iter: TextIter) -> Result<Vec<TextMark>, TextBufferError> {
        let state = self.inner.state.borrow();
        let offset = state.image.validate(iter)?;
        Ok(state
            .image
            .marks
            .iter()
            .zip(&state.mark_objects)
            .filter(|(image, _)| image.offset == offset)
            .map(|(_, (_, object))| object.clone())
            .collect())
    }

    pub fn iter_at_mark_object(&self, mark: &TextMark) -> Result<TextIter, TextBufferError> {
        self.iter_at_mark(mark.admission().ok_or(TextBufferError::StaleMark)?)
    }

    /// Current scalar iterator, with minus one selecting the end sentinel.
    pub fn iter_at_offset(&self, offset: i64) -> Result<TextIter, TextBufferError> {
        self.snapshot().iter_at_offset(offset)
    }

    pub fn iter_at_byte(&self, byte: usize) -> Result<TextIter, TextBufferError> {
        self.snapshot().iter_at_byte(byte)
    }

    pub fn iter_at_line(&self, line: usize) -> TextIter {
        self.snapshot().iter_at_line(line)
    }

    /// Current line-relative scalar iterator, clipping before its delimiter.
    pub fn iter_at_line_offset(&self, line: usize, offset: usize) -> TextIter {
        self.snapshot().iter_at_line_offset(line, offset)
    }

    /// Current line-relative byte iterator, rejecting partial UTF-8 scalars.
    pub fn iter_at_line_index(
        &self,
        line: usize,
        index: usize,
    ) -> Result<TextIter, TextBufferError> {
        self.snapshot().iter_at_line_index(line, index)
    }

    pub fn iter_at_mark(&self, handle: TextMarkHandle) -> Result<TextIter, TextBufferError> {
        self.snapshot().iter_at_mark(handle)
    }

    pub fn get_iter_at_line_offset(
        &self,
        line: i32,
        offset: i32,
    ) -> Result<TextIter, TextBufferError> {
        let line = self.signed_line(line);
        let offset = usize::try_from(offset).map_err(|_| TextBufferError::InvalidOffset)?;
        Ok(self.iter_at_line_offset(line, offset))
    }

    pub fn get_iter_at_line_index(
        &self,
        line: i32,
        index: i32,
    ) -> Result<TextIter, TextBufferError> {
        let line = self.signed_line(line);
        let index = usize::try_from(index).map_err(|_| TextBufferError::InvalidByteIndex)?;
        self.iter_at_line_index(line, index)
    }

    // GTK's btree line lookup reads a negative line number as the last line.
    fn signed_line(&self, line: i32) -> usize {
        usize::try_from(line).unwrap_or_else(|_| self.line_count().saturating_sub(1))
    }

    pub fn get_selection_bounds(&self) -> TextBufferSelectionBounds {
        let image = self.snapshot();
        let selection = image.selection_bounds();
        TextBufferSelectionBounds {
            selected: !selection.is_empty(),
            start: image.iter(selection.start),
            end: image.iter(selection.end),
        }
    }

    pub fn start_iter(&self) -> TextIter {
        self.snapshot().iter(0)
    }

    pub fn end_iter(&self) -> TextIter {
        let image = self.snapshot();
        image.iter(image.character_count())
    }

    pub fn bounds(&self) -> (TextIter, TextIter) {
        let image = self.snapshot();
        (image.iter(0), image.iter(image.character_count()))
    }

    /// Extract current plain text at ordered valid scalar endpoints.
    pub fn text_between(
        &self,
        first: TextIter,
        second: TextIter,
    ) -> Result<String, TextBufferError> {
        self.snapshot().text_between(first, second)
    }

    pub fn get_text(
        &self,
        first: TextIter,
        second: TextIter,
        include_hidden: bool,
    ) -> Result<String, TextBufferError> {
        if include_hidden {
            self.snapshot().text_between(first, second)
        } else {
            self.visible_text_between(first, second)
        }
    }

    pub fn get_slice(
        &self,
        first: TextIter,
        second: TextIter,
        include_hidden: bool,
    ) -> Result<String, TextBufferError> {
        if include_hidden {
            self.snapshot().slice_between(first, second)
        } else {
            self.current_tag_snapshot()?
                .visible_slice_between(first, second)
        }
    }

    /// Owned text omitting currently invisible scalars; underlying storage is unchanged.
    pub fn visible_text_between(
        &self,
        first: TextIter,
        second: TextIter,
    ) -> Result<String, TextBufferError> {
        self.current_tag_snapshot()?
            .visible_text_between(first, second)
    }

    pub fn iter_at_child_anchor(
        &self,
        anchor: &TextChildAnchor,
    ) -> Result<TextIter, TextBufferError> {
        let image = self.snapshot();
        let slot = image
            .objects
            .iter()
            .find(|slot| {
                matches!(&slot.object,
                    TextEmbeddedObject::ChildAnchor(body) if body.id() == anchor.id())
            })
            .ok_or(TextBufferError::UnknownChildAnchor)?;
        Ok(image.iter(slot.offset))
    }

    pub fn selection_bounds(&self) -> TextSelection {
        self.snapshot().selection_bounds()
    }

    pub fn has_selection(&self) -> bool {
        self.inner.has_selection.get()
    }

    /// Current navigation; visible and word kinds require the synchronized tag table.
    pub fn move_iter(
        &self,
        iter: TextIter,
        kind: TextIterMoveKind,
        count: i32,
    ) -> Result<(TextIter, bool), TextBufferError> {
        self.current_tag_snapshot()?.move_iter(iter, kind, count)
    }

    /// Current insertion permission at an exact valid iterator.
    pub fn can_insert(
        &self,
        iter: TextIter,
        default_editable: bool,
    ) -> Result<bool, TextBufferError> {
        self.current_tag_snapshot()?
            .can_insert(iter, default_editable)
    }

    /// Current resolved optional attributes. This does not enforce edit permissions.
    pub fn effective_properties(
        &self,
        iter: TextIter,
    ) -> Result<TextTagProperties, TextBufferError> {
        self.current_tag_snapshot()?.effective_properties(iter)
    }

    fn current_tag_snapshot(&self) -> Result<Rc<TextBufferSnapshot>, TextBufferError> {
        let image = self.snapshot();
        if !Rc::ptr_eq(&image.tags, &self.inner.table.snapshot()) {
            return Err(TextBufferError::ObsoleteSnapshot);
        }
        Ok(image)
    }

    /// Install next (derived from the current image), update mark and anchor bodies, then notify.
    /// admitted supplies the body of a mark that is new in next.
    fn commit(
        &self,
        before: Rc<TextBufferSnapshot>,
        mut next: TextBufferSnapshot,
        kind: TextBufferChangeKind,
        mut admitted: Option<TextMark>,
    ) {
        next.revision = before.revision + 1;
        let after = Rc::new(next);
        let events = {
            let mut state = self.inner.state.borrow_mut();
            debug_assert!(Rc::ptr_eq(&state.image, &before));
            let mark_objects: Vec<(TextMarkHandle, TextMark)> = after
                .marks
                .iter()
                .map(|image| {
                    let mark = match before.mark_index(image.handle) {
                        Ok(index) => state.mark_objects[index].1.clone(),
                        Err(_) => admitted.take().expect("admitted mark body"),
                    };
                    (image.handle, mark)
                })
                .collect();
            let has_anchor = |image: &TextBufferSnapshot, anchor: &TextChildAnchor| {
                image.objects.iter().any(|slot| {
                    matches!(&slot.object,
                        TextEmbeddedObject::ChildAnchor(other) if other.id() == anchor.id())
                })
            };
            for slot in &before.objects {
                if let TextEmbeddedObject::ChildAnchor(anchor) = &slot.object {
                    if !has_anchor(&after, anchor) {
                        anchor.inner.state.borrow_mut().buffer = None;
                    }
                }
            }
            for slot in &after.objects {
                if let TextEmbeddedObject::ChildAnchor(anchor) = &slot.object {
                    let mut body = anchor.inner.state.borrow_mut();
                    body.inserted = true;
                    body.buffer = Some(self.downgrade());
                }
            }
            let mut deleted = None;
            for (handle, mark) in &state.mark_objects {
                if after.mark_index(*handle).is_err() {
                    mark.inner.borrow_mut().admission = None;
                    deleted = Some(mark.clone());
                }
            }
            for (image, (_, mark)) in after.marks.iter().zip(&mark_objects) {
                let mut body = mark.inner.borrow_mut();
                body.visible = image.visible;
                body.admission = Some((self.downgrade(), image.handle));
            }
            let set = |image: &TextMarkSnapshot| TextMarkNotification {
                kind: TextMarkNotificationKind::Set,
                mark: mark_objects[after.mark_index(image.handle).expect("committed mark")]
                    .1
                    .clone(),
                placement: image.clone(),
                location: Some(after.iter(image.offset)),
            };
            let events = match &kind {
                TextBufferChangeKind::MarkCreated(image)
                | TextBufferChangeKind::MarkMoved { after: image, .. } => vec![set(image)],
                TextBufferChangeKind::SelectionChanged => vec![
                    set(after.protected_mark(after.insert)),
                    set(after.protected_mark(after.selection_bound)),
                ],
                TextBufferChangeKind::MarkDeleted(image) => vec![TextMarkNotification {
                    kind: TextMarkNotificationKind::Deleted,
                    mark: deleted.expect("deleted mark body"),
                    placement: image.clone(),
                    location: None,
                }],
                _ => Vec::new(),
            };
            state.image = after.clone();
            state.mark_objects = mark_objects;
            (events, state.action_id)
        };
        let (events, user_action) = events;
        for event in &events {
            self.emit_mark_notification(event);
        }
        let deletion =
            matches!(&kind, TextBufferChangeKind::TextEdited { range, .. } if !range.is_empty());
        let text_edit = matches!(&kind, TextBufferChangeKind::TextEdited { .. })
            && !after.inserted_objects_only(&kind);
        if deletion {
            self.update_selection_clipboards();
            self.notify_has_selection();
        }
        self.emit_buffer_changed(&TextBufferChange {
            kind,
            before,
            after,
            user_action,
        });
        if text_edit {
            self.notify_cursor_position();
        }
    }

    /// One atomic replacement of range by text plus optional new tag ranges and embedded objects;
    /// returns the position after the inserted text.
    fn edit(
        &self,
        before: Rc<TextBufferSnapshot>,
        range: TextSelection,
        text: &str,
        tags: &[TextTagRange],
        objects: &[TextEmbeddedSlot],
    ) -> Result<TextIter, TextBufferError> {
        if !Rc::ptr_eq(&before.tags, &self.inner.table.snapshot()) {
            return Err(TextBufferError::ObsoleteSnapshot);
        }
        check_text(text)?;
        if range.is_empty() && text.is_empty() {
            return Ok(before.iter(range.start));
        }
        let (document, inserted) = edited_document(&before.document, range, text);
        let deleted = range.end - range.start;
        let mut next = before.copy_state();
        next.document = Rc::new(document);
        next.text_generation += 1;
        for mark in &mut next.marks {
            shift_mark(mark, range, inserted);
        }
        next.objects.retain_mut(|slot| {
            if range.start <= slot.offset && slot.offset < range.end {
                return false;
            }
            if slot.offset >= range.end {
                slot.offset = slot.offset - deleted + inserted;
            }
            true
        });
        next.objects.extend_from_slice(objects);
        next.objects.sort_unstable_by_key(|slot| slot.offset);
        shift_intervals(&mut next.intervals, range, inserted);
        if !tags.is_empty() {
            next.intervals.extend_from_slice(tags);
            normalize_intervals(&mut next.intervals);
        }
        let position = next.iter(range.start + inserted);
        self.commit(
            before,
            next,
            TextBufferChangeKind::TextEdited { range, inserted },
            None,
        );
        Ok(position)
    }

    /// Default insert-text handler: insert all text at an exact current iterator.
    pub fn insert_default(
        &self,
        position: TextIter,
        text: &str,
    ) -> Result<TextIter, TextBufferError> {
        let before = self.snapshot();
        let offset = before.validate(position)?;
        self.edit(before, ordered(offset, offset), text, &[], &[])
    }

    /// Default delete-range handler. Surviving marks inside the interval collapse to its start.
    pub fn delete_default(
        &self,
        first: TextIter,
        second: TextIter,
    ) -> Result<TextIter, TextBufferError> {
        self.replace(first, second, "")
    }

    /// Atomic delete-then-insert replacement, accepting reversed valid endpoints.
    /// Marks collapse through deletion, then use their gravity at the insertion.
    pub fn replace(
        &self,
        first: TextIter,
        second: TextIter,
        text: &str,
    ) -> Result<TextIter, TextBufferError> {
        let before = self.snapshot();
        let range = ordered(before.validate(first)?, before.validate(second)?);
        self.edit(before, range, text, &[], &[])
    }

    fn insert_object(
        &self,
        position: TextIter,
        object: TextEmbeddedObject,
    ) -> Result<TextIter, TextBufferError> {
        let before = self.current_tag_snapshot()?;
        let offset = before.validate(position)?;
        let slot = TextEmbeddedSlot { offset, object };
        self.edit(
            before,
            ordered(offset, offset),
            TEXT_OBJECT_REPLACEMENT,
            &[],
            &[slot],
        )
    }

    /// Default insert-child-anchor handler; one U+FFFC scalar carries the anchor.
    pub fn insert_child_anchor_default(
        &self,
        position: TextIter,
        anchor: &TextChildAnchor,
    ) -> Result<TextIter, TextBufferError> {
        if anchor.inner.state.borrow().inserted {
            return Err(TextBufferError::AnchorAlreadyUsed);
        }
        self.insert_object(position, TextEmbeddedObject::ChildAnchor(anchor.clone()))
    }

    pub fn insert_pixbuf_default(
        &self,
        position: TextIter,
        pixels: Arc<ImagePixels>,
    ) -> Result<TextIter, TextBufferError> {
        self.insert_object(position, TextEmbeddedObject::Image(pixels))
    }

    pub fn create_child_anchor(
        &self,
        position: TextIter,
    ) -> Result<TextChildAnchor, TextBufferError> {
        let anchor = TextChildAnchor::new();
        self.insert_child_anchor(position, &anchor)?;
        Ok(anchor)
    }

    /// Copy a range of an immutable source image (same tag table) as GTK does: each uniform tag
    /// run emits insert-text/insert-pixbuf, then apply-tag. Child anchors are skipped.
    pub fn insert_range(
        &self,
        position: TextIter,
        source: &TextBufferSnapshot,
        first: TextIter,
        second: TextIter,
    ) -> Result<TextIter, TextBufferError> {
        self.snapshot().validate(position)?;
        let range = ordered(source.validate(first)?, source.validate(second)?);
        if !source.tags.same_table(&self.inner.table.snapshot()) {
            return Err(TextBufferError::Tag(TextTagError::ForeignHandle));
        }
        if range.is_empty() {
            return Ok(position);
        }
        // gtk_text_buffer_real_insert_range: save_range marks in the source buffer around each
        // tag-toggle run and each text run or pixbuf in it, then the run's tags over its span.
        let owner = source
            .owner_buffer
            .upgrade()
            .map(|inner| TextBuffer { inner })
            .filter(|owner| {
                owner.snapshot().revision == source.revision || owner.same_buffer(self)
            });
        let origin = position.offset;
        let inserted = Cell::new(0usize);
        let save = |first: usize, last: usize, whole: usize| {
            let Some(owner) = &owner else {
                return Ok(Vec::new());
            };
            let shift = |offset: usize| {
                let moved = owner.same_buffer(self) && offset >= origin;
                if moved {
                    offset + inserted.get()
                } else {
                    offset
                }
            };
            let image = owner.snapshot();
            [
                (first, TextMarkGravity::Right),
                (last, TextMarkGravity::Left),
                (whole, TextMarkGravity::Left),
            ]
            .into_iter()
            .map(|(offset, gravity)| TemporaryMark::new(owner, image.iter(shift(offset)), gravity))
            .collect::<Result<Vec<_>, _>>()
        };
        let mut iter = position;
        let mut start = range.start;
        while start < range.end {
            let (next, _) = source.forward_to_tag_toggle(source.iter(start), None)?;
            let end = next.offset.min(range.end);
            let start_offset = iter.offset;
            let outer = save(start, end, range.end)?;
            let mut text_start = start;
            let first_object = source.objects.partition_point(|slot| slot.offset < start);
            for slot in source.objects[first_object..]
                .iter()
                .take_while(|slot| slot.offset < end)
            {
                if text_start < slot.offset {
                    let run = save(text_start, slot.offset, end)?;
                    let before = iter.offset;
                    iter = self.insert(iter, source.document.slice(text_start, slot.offset))?;
                    inserted.set(inserted.get() + iter.offset.saturating_sub(before));
                    drop(run);
                }
                if let TextEmbeddedObject::Image(pixels) = &slot.object {
                    let run = save(slot.offset, slot.offset, end)?;
                    let before = iter.offset;
                    iter = self.insert_pixbuf(iter, pixels.clone())?;
                    inserted.set(inserted.get() + iter.offset.saturating_sub(before));
                    drop(run);
                }
                text_start = slot.offset + 1;
            }
            if text_start < end {
                let run = save(text_start, end, end)?;
                let before = iter.offset;
                iter = self.insert(iter, source.document.slice(text_start, end))?;
                inserted.set(inserted.get() + iter.offset.saturating_sub(before));
                drop(run);
            }
            drop(outer);
            let image = self.snapshot();
            let run_start = image.iter(start_offset.min(image.character_count()));
            let iter_now = image.iter(iter.offset.min(image.character_count()));
            for tag in source.tags_at(source.iter(start))? {
                self.apply_tag(tag.handle, run_start, iter_now)?;
            }
            iter = self
                .snapshot()
                .iter(iter.offset.min(self.snapshot().character_count()));
            start = end;
        }
        Ok(iter)
    }

    pub fn insert_range_interactive(
        &self,
        position: TextIter,
        source: &TextBufferSnapshot,
        first: TextIter,
        second: TextIter,
        default_editable: bool,
    ) -> Result<bool, TextBufferError> {
        // GTK guards the range and tag table first, and an empty range opens no user action.
        self.snapshot().validate(position)?;
        let range = ordered(source.validate(first)?, source.validate(second)?);
        if !source.tags.same_table(&self.inner.table.snapshot()) {
            return Err(TextBufferError::Tag(TextTagError::ForeignHandle));
        }
        if !self.can_insert(position, default_editable)? {
            return Ok(false);
        }
        if !range.is_empty() {
            self.grouped(|| self.insert_range(position, source, first, second))?;
        }
        Ok(true)
    }

    pub fn tag_table(&self) -> TextTagTable {
        self.inner.table.clone()
    }

    /// Admit a new tag in this buffer's table.
    pub fn create_tag(
        &self,
        name: Option<&str>,
        properties: TextTagProperties,
    ) -> Result<TextTag, TextTagError> {
        self.inner.table.create_admitted(name, properties)
    }

    /// Named-property counterpart of the variadic factory.
    pub fn create_tag_with_values(
        &self,
        name: Option<&str>,
        values: &[crate::text_tag::TextTagPropertyAssignment],
    ) -> Result<TextTag, crate::text_tag::TextTagPropertyError> {
        self.inner.table.create_with_values(name, values)
    }

    // The table purges a removed tag's ranges before it publishes the removal.
    fn purge_tag(&self, handle: TextTagHandle) {
        let before = self.snapshot();
        if !before
            .intervals
            .iter()
            .any(|interval| interval.tag == handle)
        {
            return;
        }
        let mut next = before.copy_state();
        next.revision += 1;
        next.intervals.retain(|interval| interval.tag != handle);
        self.inner.state.borrow_mut().image = Rc::new(next);
    }

    /// Adopt the live table image and purge ranges of retired admissions.
    pub fn synchronize_tags(&self) {
        let before = self.snapshot();
        let table = self.inner.table.snapshot();
        if Rc::ptr_eq(&before.tags, &table) {
            return;
        }
        let mut next = before.copy_state();
        next.intervals
            .retain(|interval| table.entry(interval.tag).is_ok());
        next.tags = table;
        self.commit(before, next, TextBufferChangeKind::TagTableChanged, None);
    }

    /// Insert only at a permitted location inside an automatic user action; NUL text is
    /// rejected even if denied. Returns whether insertion was permitted.
    pub fn insert_interactive(
        &self,
        position: TextIter,
        text: &str,
        default_editable: bool,
    ) -> Result<bool, TextBufferError> {
        check_text(text)?;
        if !self.can_insert(position, default_editable)? {
            return Ok(false);
        }
        self.grouped(|| self.insert(position, text))?;
        Ok(true)
    }

    /// Interactive insertion at the insertion mark; a selection is not implicitly deleted.
    pub fn insert_interactive_at_cursor(
        &self,
        text: &str,
        default_editable: bool,
    ) -> Result<bool, TextBufferError> {
        let position = self.iter_at_mark(self.insert_mark())?;
        self.insert_interactive(position, text, default_editable)
    }

    /// Run operation inside a user action, as GTK's interactive operations do. The lease is
    /// installed before the begin callbacks; the closing end runs only while it is still valid.
    fn grouped<T, E: From<TextBufferError>>(
        &self,
        operation: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        let slot = self.install_action_lease()?;
        self.begin_user_action();
        let result = operation();
        if self.release_action_lease(slot) {
            self.end_user_action().ok();
        }
        result
    }

    fn install_action_lease(&self) -> Result<usize, TextBufferError> {
        let mut state = self.inner.state.borrow_mut();
        let lease = ActionLease {
            level: state.action_depth + 1,
            valid: true,
        };
        if let Some(slot) = state.lease_slots.iter().position(Option::is_none) {
            state.lease_slots[slot] = Some(lease);
            return Ok(slot);
        }
        if state.lease_slots.len() >= MAX_AUTOMATIC_USER_ACTIONS {
            return Err(TextBufferError::AutomaticActionLimit);
        }
        state.lease_slots.push(Some(lease));
        Ok(state.lease_slots.len() - 1)
    }

    // Frees the slot for reuse; false when a callback closed the leased level meanwhile.
    fn release_action_lease(&self, slot: usize) -> bool {
        let mut state = self.inner.state.borrow_mut();
        let lease = state.lease_slots.get_mut(slot).and_then(Option::take);
        lease.is_some_and(|lease| lease.valid && state.action_depth == lease.level)
    }

    /// Automatic user actions currently holding a lease, and slots allocated for reuse.
    pub fn automatic_action_leases(&self) -> (usize, usize) {
        let state = self.inner.state.borrow();
        let held = state.lease_slots.iter().flatten().count();
        (held, state.lease_slots.len())
    }

    /// Delete each maximal editable run via delete emissions, rechecking permissions after each;
    /// returns whether text was deleted and the collapsed location.
    fn delete_editable_runs(
        &self,
        first: TextIter,
        second: TextIter,
        default_editable: bool,
    ) -> Result<(bool, TextIter), TextBufferError> {
        let image = self.current_tag_snapshot()?;
        let range = ordered(image.validate(first)?, image.validate(second)?);
        let start_mark = TemporaryMark::new(self, image.iter(range.start), TextMarkGravity::Left)?;
        let end_mark = TemporaryMark::new(self, image.iter(range.end), TextMarkGravity::Right)?;
        let mut deleted = false;
        let mut scan = start_mark.iter()?;
        let mut editable = self
            .current_tag_snapshot()?
            .editable(scan, default_editable)?;
        loop {
            let current = self.current_tag_snapshot()?;
            let end = current.iter_at_mark(end_mark.handle)?;
            let (next, _) = current.forward_to_tag_toggle(scan, None)?;
            let done = next.offset >= end.offset;
            let boundary = if done { end } else { next };
            let following = current.editable(boundary, default_editable)?;
            if editable && (done || !following) {
                let start = current.iter_at_mark(start_mark.handle)?;
                self.delete(start, boundary)?;
                deleted |= start.offset < boundary.offset;
                if done {
                    break;
                }
                scan = start_mark.iter()?;
                editable = false;
            } else {
                scan = boundary;
                if !editable && following {
                    self.move_mark(start_mark.handle, scan)?;
                    editable = true;
                }
                if done {
                    break;
                }
            }
        }
        Ok((deleted, start_mark.iter()?))
    }

    /// Delete editable subranges inside an automatic user action; returns whether text was deleted.
    pub fn delete_interactive(
        &self,
        first: TextIter,
        second: TextIter,
        default_editable: bool,
    ) -> Result<bool, TextBufferError> {
        self.grouped(|| self.delete_editable_runs(first, second, default_editable))
            .map(|(deleted, _)| deleted)
    }

    /// GTK paragraph cursor/backspace policy; CRLF is deleted together and a decomposable cluster
    /// keeps its NFD prefix. Permissions always apply. Returns whether the buffer changed.
    pub fn backspace(
        &self,
        position: TextIter,
        interactive: bool,
        default_editable: bool,
    ) -> Result<bool, TextBufferError> {
        let image = self.current_tag_snapshot()?;
        let offset = image.validate(position)?;
        let (start, deletes_character) = match image.nearby_cursor_step(offset, -1)? {
            Some(step) => step,
            None => {
                let cursors = image.cursor_map()?;
                let boundary = TextBufferError::CursorBoundary;
                (
                    cursors.move_cursor(offset, -1).map_err(boundary)?.scalar_offset,
                    cursors.backspace_deletes_character(offset).map_err(boundary)?,
                )
            }
        };
        if start == offset {
            return Ok(false);
        }
        let first = image.iter(start);
        let cluster = image.text_between(first, position)?;
        let decompose = deletes_character && cluster != "\r\n";
        let edit = || {
            let (deleted, at) =
                self.grouped(|| self.delete_editable_runs(first, position, default_editable))?;
            if deleted && decompose {
                let mut retained = crate::unicode_normalization::normalize(
                    &cluster,
                    crate::unicode_normalization::NormalizationForm::Nfd,
                );
                retained.pop();
                if !retained.is_empty() {
                    self.insert_interactive(at, &retained, default_editable)?;
                }
            }
            Ok(deleted)
        };
        if interactive {
            self.grouped(edit)
        } else {
            edit()
        }
    }

    /// Delete a nonempty selection; returns whether there was one. Noninteractive deletion
    /// bypasses tag permissions.
    pub fn delete_selection(
        &self,
        interactive: bool,
        default_editable: bool,
    ) -> Result<bool, TextBufferError> {
        let image = self.current_tag_snapshot()?;
        let selection = image.selection_bounds();
        if selection.is_empty() {
            return Ok(false);
        }
        let (start, end) = (image.iter(selection.start), image.iter(selection.end));
        if interactive {
            self.delete_interactive(start, end, default_editable)?;
        } else {
            self.delete(start, end)?;
        }
        Ok(true)
    }

    fn tag_by_name(&self, name: &str) -> Result<TextTagHandle, TextBufferError> {
        self.current_tag_snapshot()?
            .tags
            .lookup(name)
            .ok_or(TextBufferError::UnknownTagName)
    }

    /// Apply a live named admission; unknown names reject (unlike GTK's warning).
    pub fn apply_tag_by_name(
        &self,
        name: &str,
        first: TextIter,
        second: TextIter,
    ) -> Result<(), TextBufferError> {
        self.apply_tag(self.tag_by_name(name)?, first, second)
    }

    /// Default apply-tag handler: union an admission with the ordered range; adjacent or
    /// overlapping intervals coalesce and an already-covered application is a no-op.
    pub fn apply_tag_default(
        &self,
        tag: TextTagHandle,
        first: TextIter,
        second: TextIter,
    ) -> Result<(), TextBufferError> {
        let before = self.current_tag_snapshot()?;
        before.tags.entry(tag).map_err(TextBufferError::Tag)?;
        let range = ordered(before.validate(first)?, before.validate(second)?);
        if range.is_empty() {
            return Ok(());
        }
        let mut next = before.copy_state();
        next.intervals.push(TextTagRange { tag, range });
        normalize_intervals(&mut next.intervals);
        if next.intervals != before.intervals {
            self.commit(before, next, TextBufferChangeKind::TagsChanged, None);
        }
        Ok(())
    }

    fn remove_intervals(
        &self,
        tag: Option<TextTagHandle>,
        first: TextIter,
        second: TextIter,
    ) -> Result<(), TextBufferError> {
        let before = self.current_tag_snapshot()?;
        if let Some(tag) = tag {
            before.tags.entry(tag).map_err(TextBufferError::Tag)?;
        }
        let range = ordered(before.validate(first)?, before.validate(second)?);
        if range.is_empty() {
            return Ok(());
        }
        let mut intervals = Vec::with_capacity(before.intervals.len() + 1);
        for interval in &before.intervals {
            if tag.is_some_and(|tag| tag != interval.tag)
                || interval.range.end <= range.start
                || interval.range.start >= range.end
            {
                intervals.push(*interval);
                continue;
            }
            if interval.range.start < range.start {
                intervals.push(TextTagRange {
                    tag: interval.tag,
                    range: ordered(interval.range.start, range.start),
                });
            }
            if interval.range.end > range.end {
                intervals.push(TextTagRange {
                    tag: interval.tag,
                    range: ordered(range.end, interval.range.end),
                });
            }
        }
        if intervals != before.intervals {
            let mut next = before.copy_state();
            next.intervals = intervals;
            self.commit(before, next, TextBufferChangeKind::TagsChanged, None);
        }
        Ok(())
    }

    /// Default remove-tag handler: subtract a half-open range from one admission.
    pub fn remove_tag_default(
        &self,
        tag: TextTagHandle,
        first: TextIter,
        second: TextIter,
    ) -> Result<(), TextBufferError> {
        self.remove_intervals(Some(tag), first, second)
    }

    /// Remove a live named tag's ranges; missing names fail explicitly.
    pub fn remove_tag_by_name(
        &self,
        name: &str,
        first: TextIter,
        second: TextIter,
    ) -> Result<(), TextBufferError> {
        self.remove_tag(self.tag_by_name(name)?, first, second)
    }

    /// Emit remove-tag for every admission that overlaps the range.
    pub fn remove_all_tags(
        &self,
        first: TextIter,
        second: TextIter,
    ) -> Result<(), TextBufferError> {
        let source = self.current_tag_snapshot()?;
        let range = ordered(source.validate(first)?, source.validate(second)?);
        let tags: Vec<_> = source
            .tags
            .entries()
            .iter()
            .filter(|entry| {
                source.intervals.iter().any(|interval| {
                    interval.tag == entry.handle
                        && interval.range.start < range.end
                        && interval.range.end > range.start
                })
            })
            .map(|entry| entry.handle)
            .collect();
        for tag in tags {
            self.remove_tag(tag, first, second)?;
        }
        Ok(())
    }

    /// Insert text, then apply each admission over it; all handles validate first.
    pub fn insert_with_tags(
        &self,
        position: TextIter,
        text: &str,
        tags: &[TextTagHandle],
    ) -> Result<TextIter, TextBufferError> {
        let source = self.current_tag_snapshot()?;
        let start = source.validate(position)?;
        for tag in tags {
            source.tags.entry(*tag).map_err(TextBufferError::Tag)?;
        }
        let end = self.insert(position, text)?;
        let start = self.snapshot().iter(start);
        for tag in tags {
            self.apply_tag(*tag, start, end)?;
        }
        Ok(end)
    }

    pub fn insert_with_tags_by_name(
        &self,
        position: TextIter,
        text: &str,
        names: &[&str],
    ) -> Result<TextIter, TextBufferError> {
        let tags = names
            .iter()
            .map(|name| self.tag_by_name(name))
            .collect::<Result<Vec<_>, _>>()?;
        self.insert_with_tags(position, text, &tags)
    }

    /// Insert at the protected insertion mark; a selected range is not deleted.
    pub fn insert_at_cursor(&self, text: &str) -> Result<TextIter, TextBufferError> {
        self.insert(self.iter_at_mark(self.insert_mark())?, text)
    }

    pub fn set_text(&self, text: &str) -> Result<(), TextBufferError> {
        check_text(text)?;
        let (start, end) = self.bounds();
        self.delete(start, end)?;
        self.insert(self.start_iter(), text)?;
        Ok(())
    }

    pub fn word_defaults(&self) -> Rc<crate::text_boundaries::TextWordDefaults> {
        self.snapshot().word_defaults.clone()
    }

    pub fn set_word_defaults(&self, defaults: Rc<crate::text_boundaries::TextWordDefaults>) {
        let before = self.snapshot();
        if Rc::ptr_eq(&before.word_defaults, &defaults) {
            return;
        }
        let mut next = before.copy_state();
        next.word_defaults = defaults;
        self.commit(
            before,
            next,
            TextBufferChangeKind::WordDefaultsChanged,
            None,
        );
    }

    pub fn word_dictionary(&self) -> Option<Rc<crate::text_boundaries::TextThaiDictionary>> {
        self.snapshot().word_dictionary.clone()
    }

    /// Each image captures the immutable dictionary; changing it publishes a fresh image.
    pub fn set_word_dictionary(
        &self,
        dictionary: Option<Rc<crate::text_boundaries::TextThaiDictionary>>,
    ) {
        let before = self.snapshot();
        let same = match (&before.word_dictionary, &dictionary) {
            (Some(before), Some(next)) => Rc::ptr_eq(before, next),
            (None, None) => true,
            _ => false,
        };
        if same {
            return;
        }
        let mut next = before.copy_state();
        next.word_dictionary = dictionary;
        self.commit(
            before,
            next,
            TextBufferChangeKind::WordDictionaryChanged,
            None,
        );
    }

    /// Set the application save-state flag without invalidating text iterators.
    pub fn set_modified(&self, modified: bool) {
        let before = self.snapshot();
        if before.modified == modified {
            return;
        }
        let mut next = before.copy_state();
        next.modified = modified;
        self.commit(before, next, TextBufferChangeKind::ModifiedChanged, None);
    }

    fn create_mark_body(
        &self,
        name: Option<&str>,
        position: TextIter,
        gravity: TextMarkGravity,
    ) -> Result<(TextMarkHandle, TextMark), TextBufferError> {
        self.snapshot().validate(position)?;
        if let Some(handle) = name.and_then(|name| self.named_mark(name)) {
            let mark = self.mark_object(handle)?;
            self.move_mark(handle, position)?;
            return Ok((handle, mark));
        }
        let mark = TextMark::new(name, gravity == TextMarkGravity::Left);
        Ok((self.add_mark(&mark, position)?, mark))
    }

    /// Create an anonymous/named mark. An existing name moves that exact mark and
    /// preserves its original gravity, matching GTK's create-mark reuse behavior.
    pub fn create_mark(
        &self,
        name: Option<&str>,
        position: TextIter,
        gravity: TextMarkGravity,
    ) -> Result<TextMarkHandle, TextBufferError> {
        Ok(self.create_mark_body(name, position, gravity)?.0)
    }

    pub fn create_mark_object(
        &self,
        name: Option<&str>,
        position: TextIter,
        gravity: TextMarkGravity,
    ) -> Result<TextMark, TextBufferError> {
        Ok(self.create_mark_body(name, position, gravity)?.1)
    }

    /// Admit a detached mark body; re-admission keeps body identity with a fresh handle.
    pub fn add_mark(
        &self,
        mark: &TextMark,
        position: TextIter,
    ) -> Result<TextMarkHandle, TextBufferError> {
        let before = self.snapshot();
        let offset = before.validate(position)?;
        if !mark.get_deleted() {
            return Err(TextBufferError::MarkAlreadyAttached);
        }
        let name = mark.get_name();
        if name
            .as_deref()
            .and_then(|name| before.named_mark(name))
            .is_some()
        {
            return Err(TextBufferError::DuplicateMarkName);
        }
        let id = {
            let mut state = self.inner.state.borrow_mut();
            state.next_mark += 1;
            state.next_mark - 1
        };
        let handle = TextMarkHandle {
            owner: before.owner,
            id,
        };
        let image = TextMarkSnapshot {
            handle,
            name,
            gravity: mark.gravity(),
            offset,
            visible: mark.get_visible(),
        };
        let mut next = before.copy_state();
        next.marks.push(image.clone());
        self.commit(
            before,
            next,
            TextBufferChangeKind::MarkCreated(image),
            Some(mark.clone()),
        );
        Ok(handle)
    }

    fn mark_by_name(&self, name: &str) -> Result<TextMarkHandle, TextBufferError> {
        self.named_mark(name)
            .ok_or(TextBufferError::UnknownMarkName)
    }

    /// Move the currently named mark; missing names reject (unlike GTK's warning/no-op).
    pub fn move_mark_by_name(&self, name: &str, position: TextIter) -> Result<(), TextBufferError> {
        self.move_mark(self.mark_by_name(name)?, position)
    }

    /// Explicitly move a live mark; same-offset movement still emits mark-set.
    pub fn move_mark(
        &self,
        handle: TextMarkHandle,
        position: TextIter,
    ) -> Result<(), TextBufferError> {
        let before = self.snapshot();
        let offset = before.validate(position)?;
        let index = before.mark_index(handle)?;
        let mut next = before.copy_state();
        next.marks[index].offset = offset;
        let kind = TextBufferChangeKind::MarkMoved {
            before: before.marks[index].clone(),
            after: next.marks[index].clone(),
        };
        self.commit(before, next, kind, None);
        Ok(())
    }

    /// Remove a live ordinary mark, permanently invalidating its issued identity.
    pub fn delete_mark(&self, handle: TextMarkHandle) -> Result<(), TextBufferError> {
        let before = self.snapshot();
        let index = before.mark_index(handle)?;
        if handle == before.insert || handle == before.selection_bound {
            return Err(TextBufferError::ProtectedMark);
        }
        let mut next = before.copy_state();
        let mark = next.marks.remove(index);
        self.commit(before, next, TextBufferChangeKind::MarkDeleted(mark), None);
        Ok(())
    }

    pub fn delete_mark_by_name(&self, name: &str) -> Result<(), TextBufferError> {
        self.delete_mark(self.mark_by_name(name)?)
    }

    /// Set drawing metadata for a live mark; equal visibility is a no-op.
    pub fn set_mark_visible(
        &self,
        handle: TextMarkHandle,
        visible: bool,
    ) -> Result<(), TextBufferError> {
        let before = self.snapshot();
        let index = before.mark_index(handle)?;
        if before.marks[index].visible == visible {
            return Ok(());
        }
        let mut next = before.copy_state();
        next.marks[index].visible = visible;
        let kind = TextBufferChangeKind::MarkVisibilityChanged(next.marks[index].clone());
        self.commit(before, next, kind, None);
        Ok(())
    }

    pub fn connect_mark_set(
        &self,
        callback: impl Fn(&TextMarkNotification) + 'static,
    ) -> HandlerId {
        self.inner.mark_notify.connect(move |event| {
            if event.kind == TextMarkNotificationKind::Set {
                callback(event);
            }
        })
    }

    pub fn connect_mark_deleted(
        &self,
        callback: impl Fn(&TextMarkNotification) + 'static,
    ) -> HandlerId {
        self.inner.mark_notify.connect(move |event| {
            if event.kind == TextMarkNotificationKind::Deleted {
                callback(event);
            }
        })
    }

    pub fn disconnect_mark_notify(&self, handler: HandlerId) -> bool {
        self.inner.mark_notify.disconnect(handler)
    }

    /// Move both protected endpoints atomically, preserving selection direction.
    /// Same-position placement emits, as GTK's explicit mark-set operation does.
    pub fn select_range(&self, insert: TextIter, bound: TextIter) -> Result<(), TextBufferError> {
        let before = self.snapshot();
        let insert_offset = before.validate(insert)?;
        let bound_offset = before.validate(bound)?;
        let mut next = before.copy_state();
        let insert_index = next.mark_index(next.insert)?;
        let bound_index = next.mark_index(next.selection_bound)?;
        next.marks[insert_index].offset = insert_offset;
        next.marks[bound_index].offset = bound_offset;
        self.commit(before, next, TextBufferChangeKind::SelectionChanged, None);
        Ok(())
    }

    /// Collapse insertion and selection-bound marks to one validated position.
    pub fn place_cursor(&self, position: TextIter) -> Result<(), TextBufferError> {
        self.select_range(position, position)
    }

    pub fn user_action_depth(&self) -> u32 {
        self.inner.state.borrow().action_depth
    }

    /// Open or nest a user action; only the outer begin emits.
    pub fn begin_user_action(&self) {
        let event = {
            let mut state = self.inner.state.borrow_mut();
            state.action_depth += 1;
            (state.action_depth == 1).then(|| {
                state.action_before = Some(state.image.clone());
                let action = TextUserActionId(OwnerId::new());
                state.action_id = Some(action);
                TextUserActionEvent {
                    kind: TextUserActionKind::Began,
                    action,
                    before: state.image.clone(),
                    after: state.image.clone(),
                }
            })
        };
        if let Some(event) = event {
            self.emit_action_boundary(&event);
        }
    }

    /// Close one nesting level; only the outer end emits. An unmatched end is rejected.
    pub fn end_user_action(&self) -> Result<(), TextBufferError> {
        let event = {
            let mut state = self.inner.state.borrow_mut();
            if state.action_depth == 0 {
                return Err(TextBufferError::UnbalancedUserAction);
            }
            let closed = state.action_depth;
            for lease in state.lease_slots.iter_mut().flatten() {
                lease.valid &= lease.level != closed;
            }
            state.action_depth -= 1;
            let action = if state.action_depth == 0 {
                state.action_id.take()
            } else {
                None
            };
            action.map(|action| TextUserActionEvent {
                kind: TextUserActionKind::Ended,
                action,
                before: state
                    .action_before
                    .take()
                    .unwrap_or_else(|| state.image.clone()),
                after: state.image.clone(),
            })
        };
        if let Some(event) = event {
            self.emit_action_boundary(&event);
        }
        Ok(())
    }

    pub fn connect_user_action(
        &self,
        callback: impl Fn(&TextUserActionEvent) + 'static,
    ) -> HandlerId {
        self.inner.user_action.connect(callback)
    }

    pub fn disconnect_user_action(&self, handler: HandlerId) -> bool {
        self.inner.user_action.disconnect(handler)
    }

    /// Observe every committed change, including mark and tag changes.
    pub fn connect_committed(&self, callback: impl Fn(&TextBufferChange) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    /// GTK's changed signal: text edits only.
    pub fn connect_changed(&self, callback: impl Fn(&TextBufferChange) + 'static) -> HandlerId {
        self.inner.changed.connect(move |change| {
            if matches!(change.kind, TextBufferChangeKind::TextEdited { .. }) {
                callback(change);
            }
        })
    }

    pub fn connect_changed_after(
        &self,
        callback: impl Fn(&TextBufferChange) + 'static,
    ) -> HandlerId {
        self.inner.changed.connect_after(move |change| {
            if matches!(change.kind, TextBufferChangeKind::TextEdited { .. }) {
                callback(change);
            }
        })
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.inner.changed.disconnect(handler)
    }

    /// Observe modified-flag transitions, including edits that set the flag automatically.
    pub fn connect_modified_changed(
        &self,
        callback: impl Fn(&TextBufferChange) + 'static,
    ) -> HandlerId {
        self.inner.changed.connect(move |change| {
            if change.before.modified != change.after.modified {
                callback(change);
            }
        })
    }
}

/// Anonymous mark tracking a position across emissions; dropping it deletes the mark.
struct TemporaryMark {
    buffer: TextBuffer,
    handle: TextMarkHandle,
}

impl TemporaryMark {
    fn new(
        buffer: &TextBuffer,
        position: TextIter,
        gravity: TextMarkGravity,
    ) -> Result<Self, TextBufferError> {
        Ok(Self {
            buffer: buffer.clone(),
            handle: buffer.create_mark(None, position, gravity)?,
        })
    }

    fn iter(&self) -> Result<TextIter, TextBufferError> {
        self.buffer.iter_at_mark(self.handle)
    }
}

impl Drop for TemporaryMark {
    fn drop(&mut self) {
        // Callbacks may already have deleted the mark.
        self.buffer.delete_mark(self.handle).ok();
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextBufferProperty {
    CursorPosition,
    HasSelection,
}

impl TextBufferProperty {
    pub const fn name(self) -> &'static str {
        match self {
            Self::CursorPosition => "cursor-position",
            Self::HasSelection => "has-selection",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextBufferPropertyValue {
    CursorPosition(usize),
    HasSelection(bool),
}

/// Property notification; cursor history starts at the last announced offset.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TextBufferPropertyNotification {
    pub property: TextBufferProperty,
    pub previous: TextBufferPropertyValue,
    pub current: TextBufferPropertyValue,
}

impl TextBufferSnapshot {
    pub fn cursor_position(&self) -> usize {
        self.protected_mark(self.insert).offset
    }

    pub fn property(&self, property: TextBufferProperty) -> TextBufferPropertyValue {
        match property {
            TextBufferProperty::CursorPosition => {
                TextBufferPropertyValue::CursorPosition(self.cursor_position())
            }
            TextBufferProperty::HasSelection => {
                TextBufferPropertyValue::HasSelection(!self.selection_bounds().is_empty())
            }
        }
    }

    // A pure pixbuf or child-anchor insertion: GTK's insert-pixbuf and insert-child-anchor
    // handlers, unlike insert-text and delete-range, never notify cursor-position.
    fn inserted_objects_only(&self, kind: &TextBufferChangeKind) -> bool {
        let TextBufferChangeKind::TextEdited { range, inserted } = kind else {
            return false;
        };
        let objects = |offset: usize| self.objects.iter().any(|slot| slot.offset == offset);
        range.is_empty() && *inserted > 0 && (range.start..range.start + inserted).all(objects)
    }
}

impl TextBuffer {
    fn notify_has_selection(&self) {
        let selected = !self.selection_bounds().is_empty();
        let previous = self.inner.has_selection.replace(selected);
        if previous != selected {
            self.inner
                .property_notify
                .emit(&TextBufferPropertyNotification {
                    property: TextBufferProperty::HasSelection,
                    previous: TextBufferPropertyValue::HasSelection(previous),
                    current: TextBufferPropertyValue::HasSelection(selected),
                });
        }
    }

    fn notify_cursor_position(&self) {
        if self.inner.text_notify_depth.get() != 0 {
            self.inner.cursor_notify_pending.set(true);
            return;
        }
        let current = self.cursor_position();
        let previous = self.inner.notified_cursor.replace(current);
        self.inner
            .property_notify
            .emit(&TextBufferPropertyNotification {
                property: TextBufferProperty::CursorPosition,
                previous: TextBufferPropertyValue::CursorPosition(previous),
                current: TextBufferPropertyValue::CursorPosition(current),
            });
    }

    pub fn cursor_position(&self) -> usize {
        self.snapshot().cursor_position()
    }

    pub fn property(&self, property: TextBufferProperty) -> TextBufferPropertyValue {
        match property {
            TextBufferProperty::HasSelection => {
                TextBufferPropertyValue::HasSelection(self.has_selection())
            }
            TextBufferProperty::CursorPosition => {
                TextBufferPropertyValue::CursorPosition(self.cursor_position())
            }
        }
    }

    pub fn connect_property_notify(
        &self,
        callback: impl Fn(&TextBufferPropertyNotification) + 'static,
    ) -> HandlerId {
        self.inner.property_notify.connect(callback)
    }

    pub fn disconnect_property_notify(&self, handler: HandlerId) -> bool {
        self.inner.property_notify.disconnect(handler)
    }

    pub fn changed_default(&self, _change: &TextBufferChange) {
        self.set_modified(true);
        self.notify_text_property();
    }

    pub fn text_property(&self) -> Result<String, TextBufferError> {
        let (start, end) = self.bounds();
        self.get_text(start, end, false)
    }

    /// Set the text property under one notify freeze: cursor-position and text each notify once
    /// at the thaw, in GObject's reverse queue order (text was queued first).
    pub fn set_text_property(&self, text: &str) -> Result<(), TextBufferError> {
        let depth = &self.inner.text_notify_depth;
        depth.set(depth.get() + 1);
        let result = self.set_text(text);
        depth.set(depth.get() - 1);
        self.inner.text_notify_pending.set(true);
        if depth.get() == 0 {
            if self.inner.cursor_notify_pending.replace(false) {
                self.notify_cursor_position();
            }
            if self.inner.text_notify_pending.replace(false) {
                self.notify_text_property();
            }
        }
        result
    }

    fn notify_text_property(&self) {
        if self.inner.text_notify_depth.get() != 0 {
            self.inner.text_notify_pending.set(true);
            return;
        }
        self.inner.text_property_notify.emit(&());
    }

    pub fn connect_text_property_notify(&self, callback: impl Fn() + 'static) -> HandlerId {
        self.inner.text_property_notify.connect(move |_| callback())
    }

    pub fn disconnect_text_property_notify(&self, id: HandlerId) -> bool {
        self.inner.text_property_notify.disconnect(id)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TextBufferSelectionBounds {
    pub selected: bool,
    pub start: TextIter,
    pub end: TextIter,
}

#[derive(Clone)]
pub enum TextBufferOperationKind {
    InsertText {
        position: TextIter,
        text: Rc<str>,
    },
    DeleteRange {
        start: TextIter,
        end: TextIter,
    },
    ApplyTag {
        tag: TextTagHandle,
        start: TextIter,
        end: TextIter,
    },
    RemoveTag {
        tag: TextTagHandle,
        start: TextIter,
        end: TextIter,
    },
    InsertChildAnchor {
        position: TextIter,
        anchor: TextChildAnchor,
    },
    InsertPixbuf {
        position: TextIter,
        pixels: Arc<ImagePixels>,
    },
}

// Ordinary observers run before the class handler and may stop it; their edits stale its iterators.
// After-phase observers run once it returns, with the iterators it revalidated.
pub struct TextBufferOperation {
    pub kind: TextBufferOperationKind,
    stopped: Cell<bool>,
}

impl TextBufferOperation {
    pub fn stop_emission(&self) {
        self.stopped.set(true);
    }
}

/// Overridable class handlers; defaults perform the buffer's own default behavior.
pub trait TextBufferClass {
    fn paste_done(&self, _buffer: &TextBuffer, _clipboard: &crate::clipboard::Clipboard) {}

    fn insert_text(
        &self,
        buffer: &TextBuffer,
        position: TextIter,
        text: &str,
    ) -> Result<TextIter, TextBufferError> {
        buffer.insert_default(position, text)
    }

    fn delete_range(
        &self,
        buffer: &TextBuffer,
        start: TextIter,
        end: TextIter,
    ) -> Result<TextIter, TextBufferError> {
        buffer.delete_default(start, end)
    }

    fn apply_tag(
        &self,
        buffer: &TextBuffer,
        tag: TextTagHandle,
        start: TextIter,
        end: TextIter,
    ) -> Result<(), TextBufferError> {
        buffer.apply_tag_default(tag, start, end)
    }

    fn remove_tag(
        &self,
        buffer: &TextBuffer,
        tag: TextTagHandle,
        start: TextIter,
        end: TextIter,
    ) -> Result<(), TextBufferError> {
        buffer.remove_tag_default(tag, start, end)
    }

    fn insert_child_anchor(
        &self,
        buffer: &TextBuffer,
        position: TextIter,
        anchor: &TextChildAnchor,
    ) -> Result<TextIter, TextBufferError> {
        buffer.insert_child_anchor_default(position, anchor)
    }

    fn insert_pixbuf(
        &self,
        buffer: &TextBuffer,
        position: TextIter,
        pixels: Arc<ImagePixels>,
    ) -> Result<TextIter, TextBufferError> {
        buffer.insert_pixbuf_default(position, pixels)
    }

    fn changed(&self, buffer: &TextBuffer, change: &TextBufferChange) {
        buffer.changed_default(change);
    }

    fn modified_changed(&self, _buffer: &TextBuffer, _change: &TextBufferChange) {}

    fn mark_set(&self, buffer: &TextBuffer, event: &TextMarkNotification) {
        buffer.mark_set_default(event);
    }

    fn mark_deleted(&self, _buffer: &TextBuffer, _event: &TextMarkNotification) {}

    fn begin_user_action(&self, _buffer: &TextBuffer, _event: &TextUserActionEvent) {}

    fn end_user_action(&self, _buffer: &TextBuffer, _event: &TextUserActionEvent) {}
}

struct DefaultTextBufferClass;

impl TextBufferClass for DefaultTextBufferClass {}

impl TextBuffer {
    pub fn set_class(&self, class: Option<Rc<dyn TextBufferClass>>) {
        *self.inner.class.borrow_mut() = class.unwrap_or_else(|| Rc::new(DefaultTextBufferClass));
    }

    fn class(&self) -> Rc<dyn TextBufferClass> {
        self.inner.class.borrow().clone()
    }

    // GTK's changed and modified-changed are RUN_LAST: class handlers run between the ordinary
    // and the after-phase handlers, so after-handlers observe the modified flag already set.
    fn emit_buffer_changed(&self, change: &TextBufferChange) {
        let changed = &self.inner.changed;
        changed.emit_in(change, &changed.phase_ids(false), |_, ()| false, || false);
        let class = self.class();
        if matches!(change.kind, TextBufferChangeKind::TextEdited { .. }) {
            class.changed(self, change);
        }
        if change.before.modified != change.after.modified {
            class.modified_changed(self, change);
        }
        changed.emit_in(change, &changed.phase_ids(true), |_, ()| false, || false);
    }

    /// Default mark-set handler: selection marks update clipboards and property notifications.
    pub fn mark_set_default(&self, event: &TextMarkNotification) {
        if event.kind != TextMarkNotificationKind::Set {
            return;
        }
        let insert = event.mark == self.get_insert();
        if !insert && event.mark != self.get_selection_bound() {
            return;
        }
        self.update_selection_clipboards();
        self.notify_has_selection();
        if insert {
            self.notify_cursor_position();
        }
    }

    fn emit_mark_notification(&self, event: &TextMarkNotification) {
        self.inner.mark_notify.emit(event);
        let class = self.class();
        match event.kind {
            TextMarkNotificationKind::Set => class.mark_set(self, event),
            TextMarkNotificationKind::Deleted => class.mark_deleted(self, event),
        }
    }

    fn emit_action_boundary(&self, event: &TextUserActionEvent) {
        self.inner.user_action.emit(event);
        let class = self.class();
        match event.kind {
            TextUserActionKind::Began => class.begin_user_action(self, event),
            TextUserActionKind::Ended => class.end_user_action(self, event),
        }
    }

    /// Emit one phase of an operation signal; true when a handler stopped the emission.
    fn emit_operation_phase(&self, kind: TextBufferOperationKind, after: bool) -> bool {
        let event = TextBufferOperation {
            kind,
            stopped: Cell::new(false),
        };
        let signal = &self.inner.before_operation;
        signal.emit_in(
            &event,
            &signal.phase_ids(after),
            |_, ()| event.stopped.get(),
            || false,
        );
        event.stopped.get()
    }

    /// Emit the pre-operation phase; true when a handler stopped the default handler.
    fn emission_stopped(&self, kind: TextBufferOperationKind) -> bool {
        self.emit_operation_phase(kind, false)
    }

    pub fn connect_before_operation(
        &self,
        callback: impl Fn(&TextBufferOperation) + 'static,
    ) -> HandlerId {
        self.inner.before_operation.connect(callback)
    }

    /// GTK's connect_after on operation signals: iterators sit after the insertion or at the
    /// deletion point; a stopped emission skips them. Disconnect via disconnect_before_operation.
    pub fn connect_after_operation(
        &self,
        callback: impl Fn(&TextBufferOperation) + 'static,
    ) -> HandlerId {
        self.inner.before_operation.connect_after(callback)
    }

    pub fn disconnect_before_operation(&self, id: HandlerId) -> bool {
        self.inner.before_operation.disconnect(id)
    }

    /// Emit insert-text; returns the position after the insertion (unchanged if stopped).
    pub fn insert(&self, position: TextIter, text: &str) -> Result<TextIter, TextBufferError> {
        self.snapshot().validate(position)?;
        check_text(text)?;
        if text.is_empty() {
            return Ok(position);
        }
        let kind = TextBufferOperationKind::InsertText {
            position,
            text: Rc::from(text),
        };
        if self.emission_stopped(kind) {
            return Ok(position);
        }
        let end = self.class().insert_text(self, position, text)?;
        let text = Rc::from(text);
        let revalidated = TextBufferOperationKind::InsertText {
            position: end,
            text,
        };
        self.emit_operation_phase(revalidated, true);
        Ok(end)
    }

    /// Emit delete-range; returns the collapsed deletion point.
    pub fn delete(&self, start: TextIter, end: TextIter) -> Result<TextIter, TextBufferError> {
        let source = self.snapshot();
        let range = ordered(source.validate(start)?, source.validate(end)?);
        let (start, end) = (source.iter(range.start), source.iter(range.end));
        if range.is_empty()
            || self.emission_stopped(TextBufferOperationKind::DeleteRange { start, end })
        {
            return Ok(start);
        }
        let point = self.class().delete_range(self, start, end)?;
        let revalidated = TextBufferOperationKind::DeleteRange {
            start: point,
            end: point,
        };
        self.emit_operation_phase(revalidated, true);
        Ok(point)
    }

    fn tag_operation(
        &self,
        tag: TextTagHandle,
        first: TextIter,
        second: TextIter,
        apply: bool,
    ) -> Result<(), TextBufferError> {
        let source = self.current_tag_snapshot()?;
        source.tags.entry(tag).map_err(TextBufferError::Tag)?;
        let range = ordered(source.validate(first)?, source.validate(second)?);
        let (start, end) = (source.iter(range.start), source.iter(range.end));
        let kind = if apply {
            TextBufferOperationKind::ApplyTag { tag, start, end }
        } else {
            TextBufferOperationKind::RemoveTag { tag, start, end }
        };
        // gtk_text_buffer_emit_tag has no empty-range check; the default handlers ignore one.
        if self.emission_stopped(kind.clone()) {
            return Ok(());
        }
        if apply {
            self.class().apply_tag(self, tag, start, end)?;
        } else {
            self.class().remove_tag(self, tag, start, end)?;
        }
        self.emit_operation_phase(kind, true);
        Ok(())
    }

    pub fn apply_tag(
        &self,
        tag: TextTagHandle,
        first: TextIter,
        second: TextIter,
    ) -> Result<(), TextBufferError> {
        self.tag_operation(tag, first, second, true)
    }

    pub fn remove_tag(
        &self,
        tag: TextTagHandle,
        first: TextIter,
        second: TextIter,
    ) -> Result<(), TextBufferError> {
        self.tag_operation(tag, first, second, false)
    }

    pub fn insert_child_anchor(
        &self,
        position: TextIter,
        anchor: &TextChildAnchor,
    ) -> Result<TextIter, TextBufferError> {
        self.snapshot().validate(position)?;
        if anchor.inner.state.borrow().inserted {
            return Err(TextBufferError::AnchorAlreadyUsed);
        }
        let kind = TextBufferOperationKind::InsertChildAnchor {
            position,
            anchor: anchor.clone(),
        };
        if self.emission_stopped(kind) {
            return Ok(position);
        }
        let end = self.class().insert_child_anchor(self, position, anchor)?;
        let revalidated = TextBufferOperationKind::InsertChildAnchor {
            position: end,
            anchor: anchor.clone(),
        };
        self.emit_operation_phase(revalidated, true);
        Ok(end)
    }

    pub fn insert_pixbuf(
        &self,
        position: TextIter,
        pixels: Arc<ImagePixels>,
    ) -> Result<TextIter, TextBufferError> {
        self.snapshot().validate(position)?;
        let kind = TextBufferOperationKind::InsertPixbuf {
            position,
            pixels: pixels.clone(),
        };
        if self.emission_stopped(kind) {
            return Ok(position);
        }
        let end = self.class().insert_pixbuf(self, position, pixels.clone())?;
        let revalidated = TextBufferOperationKind::InsertPixbuf {
            position: end,
            pixels,
        };
        self.emit_operation_phase(revalidated, true);
        Ok(end)
    }
}

#[derive(Debug)]
pub enum TextBufferAttributeError {
    Buffer(TextBufferError),
    Attributes(TextAttributeError),
}

impl std::fmt::Display for TextBufferAttributeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "text attribute query failed: {self:?}")
    }
}

impl std::error::Error for TextBufferAttributeError {}

impl From<TextBufferError> for TextBufferAttributeError {
    fn from(error: TextBufferError) -> Self {
        Self::Buffer(error)
    }
}

impl From<TextAttributeError> for TextBufferAttributeError {
    fn from(error: TextAttributeError) -> Self {
        Self::Attributes(error)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TextAttributeRun {
    pub range: TextSelection,
    pub values: TextAttributesValues,
}

impl TextBufferSnapshot {
    pub fn attributes_at(
        &self,
        iter: TextIter,
        base: &TextAttributesValues,
    ) -> Result<(TextAttributesValues, bool), TextBufferAttributeError> {
        let tags = self.tags_at(iter)?;
        let styles: Vec<_> = tags.iter().map(|entry| entry.tag.style.clone()).collect();
        Ok((resolve_text_attributes(base, &styles)?, !tags.is_empty()))
    }

    pub fn attribute_runs(
        &self,
        first: TextIter,
        second: TextIter,
        base: &TextAttributesValues,
    ) -> Result<Vec<TextAttributeRun>, TextBufferAttributeError> {
        let ordered = self.order_iters(first, second)?;
        let (start, end) = (ordered.start.offset, ordered.end.offset);
        if start == end {
            return Ok(Vec::new());
        }
        let mut cuts = vec![start, end];
        for interval in &self.intervals {
            for boundary in [interval.range.start, interval.range.end] {
                if start < boundary && boundary < end {
                    cuts.push(boundary);
                }
            }
        }
        cuts.sort_unstable();
        cuts.dedup();
        let mut runs: Vec<TextAttributeRun> = Vec::new();
        for pair in cuts.windows(2) {
            let (values, _) = self.attributes_at(self.iter(pair[0]), base)?;
            if let Some(previous) = runs.last_mut().filter(|run| run.values == values) {
                previous.range.end = pair[1];
            } else {
                runs.push(TextAttributeRun {
                    range: TextSelection {
                        start: pair[0],
                        end: pair[1],
                    },
                    values,
                });
            }
        }
        Ok(runs)
    }
}

impl TextBuffer {
    pub fn attributes_at(
        &self,
        iter: TextIter,
        base: &TextAttributesValues,
    ) -> Result<(TextAttributesValues, bool), TextBufferAttributeError> {
        self.current_tag_snapshot()?.attributes_at(iter, base)
    }

    pub fn attribute_runs(
        &self,
        first: TextIter,
        second: TextIter,
        base: &TextAttributesValues,
    ) -> Result<Vec<TextAttributeRun>, TextBufferAttributeError> {
        self.current_tag_snapshot()?
            .attribute_runs(first, second, base)
    }
}

impl TextBufferSnapshot {
    pub fn shape_attribute_run(
        &self,
        run: &TextAttributeRun,
        provider: &dyn crate::text_attributes::TextAttributeFontProvider,
        options: crate::text_layout::ShapedTextLayoutOptions,
        script: [u8; 4],
        dpi: f64,
    ) -> Result<crate::text_layout::ShapedTextLayout, TextBufferAttributeError> {
        if run.range.start > run.range.end || run.range.end > self.character_count() {
            return Err(TextBufferError::InvalidOffset.into());
        }
        let text = self.text_between(self.iter(run.range.start), self.iter(run.range.end))?;
        Ok(run
            .values
            .shape_paragraph(&text, provider, options, script, dpi)?)
    }
}

pub type TextBufferSerializer =
    dyn Fn(&TextBuffer, &TextBuffer, TextIter, TextIter) -> Result<Vec<u8>, TextBufferFormatError>;
pub type TextBufferDeserializer = dyn Fn(
    &TextBuffer,
    &TextBuffer,
    TextIter,
    &[u8],
    bool,
) -> Result<TextIter, TextBufferFormatError>;

struct DeserializeFormat {
    atom: crate::gdk_values::GdkAtom,
    callback: Rc<TextBufferDeserializer>,
    can_create_tags: bool,
}

struct TextBufferFormats {
    text_locale: crate::selection_data::SelectionTextLocale,
    copy_targets: Option<crate::selection_data::SharedTargetList>,
    paste_targets: Option<crate::selection_data::SharedTargetList>,
    atoms: crate::gdk_values::GdkAtomTable,
    serialize: Vec<(crate::gdk_values::GdkAtom, Rc<TextBufferSerializer>)>,
    deserialize: Vec<DeserializeFormat>,
}

impl TextBufferFormats {
    fn new(text_locale: crate::selection_data::SelectionTextLocale) -> Self {
        let mut atoms = crate::gdk_values::GdkAtomTable::new();
        let atom = atoms
            .intern(crate::text_buffer_format::GTK_TEXT_TAGSET_MIME, false)
            .expect("builtin text tagset atom");
        Self {
            text_locale,
            copy_targets: None,
            paste_targets: None,
            atoms,
            serialize: vec![(atom, Rc::new(serialize_buffer_tagset))],
            deserialize: Vec::new(),
        }
    }
}

fn serialize_buffer_tagset(
    _register: &TextBuffer,
    content: &TextBuffer,
    first: TextIter,
    second: TextIter,
) -> Result<Vec<u8>, TextBufferFormatError> {
    let snapshot = content.current_tag_snapshot()?;
    let range = ordered(snapshot.validate(first)?, snapshot.validate(second)?);
    Ok(crate::text_buffer_format::serialize_gtk_text_tagset(
        &snapshot,
        range.start..range.end,
    )?)
}

fn deserialize_buffer_tagset(
    _register: &TextBuffer,
    content: &TextBuffer,
    position: TextIter,
    bytes: &[u8],
    create_tags: bool,
) -> Result<TextIter, TextBufferFormatError> {
    let document = crate::text_buffer_format::deserialize_gtk_text_tagset(
        &content.tag_table(),
        bytes,
        create_tags,
    )?;
    let start = TemporaryMark::new(content, position, TextMarkGravity::Left)?;
    let mut finish = position;
    for span in document.spans {
        finish = match span.content {
            crate::text_buffer_format::TextTagsetContent::Text(text) => {
                content.insert(start.iter()?, &text)?
            }
            crate::text_buffer_format::TextTagsetContent::Image(image) => {
                content.insert_pixbuf(start.iter()?, image)?
            }
        };
        for tag in span.tags {
            content.apply_tag(tag, start.iter()?, finish)?;
        }
        content.move_mark(start.handle, finish)?;
    }
    Ok(finish)
}

#[derive(Debug)]
pub enum TextBufferFormatError {
    Buffer(TextBufferError),
    Tagset(crate::text_buffer_format::TextTagsetError),
    InvalidMimeType,
    UnknownFormat,
    InvalidUtf8,
    InvalidData,
    Callback(String),
}

impl std::fmt::Display for TextBufferFormatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "text buffer format: {self:?}")
    }
}

impl std::error::Error for TextBufferFormatError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Buffer(error) => Some(error),
            Self::Tagset(error) => Some(error),
            _ => None,
        }
    }
}

impl From<crate::text_buffer_format::TextTagsetError> for TextBufferFormatError {
    fn from(error: crate::text_buffer_format::TextTagsetError) -> Self {
        Self::Tagset(error)
    }
}

impl From<TextBufferError> for TextBufferFormatError {
    fn from(value: TextBufferError) -> Self {
        Self::Buffer(value)
    }
}

impl TextBuffer {
    fn intern_format(
        &self,
        mime: &str,
    ) -> Result<crate::gdk_values::GdkAtom, TextBufferFormatError> {
        if mime.is_empty() || mime.contains('\0') || !mime.contains('/') {
            return Err(TextBufferFormatError::InvalidMimeType);
        }
        self.inner
            .formats
            .borrow_mut()
            .atoms
            .intern(mime, false)
            .map_err(|_| TextBufferFormatError::InvalidMimeType)
    }

    fn copy_or_paste(serialize: bool) -> TextBufferTargetListProperty {
        if serialize {
            TextBufferTargetListProperty::CopyTargetList
        } else {
            TextBufferTargetListProperty::PasteTargetList
        }
    }

    pub fn register_serialize_tagset(
        &self,
        tagset_name: Option<&str>,
    ) -> Result<crate::gdk_values::GdkAtom, TextBufferFormatError> {
        let mime = crate::text_buffer_format::gtk_text_tagset_mime(tagset_name)?;
        self.register_serialize_format(&mime, Rc::new(serialize_buffer_tagset))
    }

    pub fn register_deserialize_tagset(
        &self,
        tagset_name: Option<&str>,
    ) -> Result<crate::gdk_values::GdkAtom, TextBufferFormatError> {
        let mime = crate::text_buffer_format::gtk_text_tagset_mime(tagset_name)?;
        self.register_deserialize_format(&mime, Rc::new(deserialize_buffer_tagset))
    }

    /// Register or replace a serializer; replacement moves the format to the end.
    pub fn register_serialize_format(
        &self,
        mime: &str,
        callback: Rc<TextBufferSerializer>,
    ) -> Result<crate::gdk_values::GdkAtom, TextBufferFormatError> {
        let atom = self.intern_format(mime)?;
        let retired = {
            let mut formats = self.inner.formats.borrow_mut();
            let retired = formats
                .serialize
                .iter()
                .position(|(current, _)| *current == atom)
                .map(|index| formats.serialize.remove(index));
            formats.serialize.push((atom.clone(), callback));
            retired
        };
        drop(retired);
        self.target_list_changed(TextBufferTargetListProperty::CopyTargetList);
        Ok(atom)
    }

    pub fn register_deserialize_format(
        &self,
        mime: &str,
        callback: Rc<TextBufferDeserializer>,
    ) -> Result<crate::gdk_values::GdkAtom, TextBufferFormatError> {
        let atom = self.intern_format(mime)?;
        let retired = {
            let mut formats = self.inner.formats.borrow_mut();
            let retired = formats
                .deserialize
                .iter()
                .position(|format| format.atom == atom)
                .map(|index| formats.deserialize.remove(index));
            formats.deserialize.push(DeserializeFormat {
                atom: atom.clone(),
                callback,
                can_create_tags: false,
            });
            retired
        };
        drop(retired);
        self.target_list_changed(TextBufferTargetListProperty::PasteTargetList);
        Ok(atom)
    }

    // GTK notifies for every unregister request, including an absent format.
    fn unregister_format(&self, atom: &crate::gdk_values::GdkAtom, serialize: bool) -> bool {
        let (serializer, deserializer) = {
            let mut formats = self.inner.formats.borrow_mut();
            if serialize {
                let index = formats
                    .serialize
                    .iter()
                    .position(|(current, _)| current == atom);
                (index.map(|index| formats.serialize.remove(index)), None)
            } else {
                let index = formats
                    .deserialize
                    .iter()
                    .position(|format| &format.atom == atom);
                (None, index.map(|index| formats.deserialize.remove(index)))
            }
        };
        let found = serializer.is_some() || deserializer.is_some();
        drop((serializer, deserializer));
        self.target_list_changed(Self::copy_or_paste(serialize));
        found
    }

    pub fn unregister_serialize_format(&self, atom: &crate::gdk_values::GdkAtom) -> bool {
        self.unregister_format(atom, true)
    }

    pub fn unregister_deserialize_format(&self, atom: &crate::gdk_values::GdkAtom) -> bool {
        self.unregister_format(atom, false)
    }

    pub fn get_serialize_formats(&self) -> Vec<crate::gdk_values::GdkAtom> {
        let formats = self.inner.formats.borrow();
        formats
            .serialize
            .iter()
            .map(|(atom, _)| atom.clone())
            .collect()
    }

    pub fn get_deserialize_formats(&self) -> Vec<crate::gdk_values::GdkAtom> {
        let formats = self.inner.formats.borrow();
        formats
            .deserialize
            .iter()
            .map(|format| format.atom.clone())
            .collect()
    }

    pub fn deserialize_set_can_create_tags(
        &self,
        atom: &crate::gdk_values::GdkAtom,
        can_create: bool,
    ) -> Result<(), TextBufferFormatError> {
        let mut formats = self.inner.formats.borrow_mut();
        let format = formats
            .deserialize
            .iter_mut()
            .find(|format| &format.atom == atom)
            .ok_or(TextBufferFormatError::UnknownFormat)?;
        format.can_create_tags = can_create;
        Ok(())
    }

    pub fn deserialize_get_can_create_tags(
        &self,
        atom: &crate::gdk_values::GdkAtom,
    ) -> Result<bool, TextBufferFormatError> {
        Ok(self.deserializer(atom)?.1)
    }

    fn deserializer(
        &self,
        atom: &crate::gdk_values::GdkAtom,
    ) -> Result<(Rc<TextBufferDeserializer>, bool), TextBufferFormatError> {
        let formats = self.inner.formats.borrow();
        let format = formats
            .deserialize
            .iter()
            .find(|format| &format.atom == atom)
            .ok_or(TextBufferFormatError::UnknownFormat)?;
        Ok((format.callback.clone(), format.can_create_tags))
    }

    pub fn serialize(
        &self,
        content: &TextBuffer,
        atom: &crate::gdk_values::GdkAtom,
        start: TextIter,
        end: TextIter,
    ) -> Result<Vec<u8>, TextBufferFormatError> {
        let source = content.snapshot();
        source.validate(start)?;
        source.validate(end)?;
        let callback = self
            .inner
            .formats
            .borrow()
            .serialize
            .iter()
            .find(|(current, _)| current == atom)
            .map(|(_, callback)| callback.clone())
            .ok_or(TextBufferFormatError::UnknownFormat)?;
        callback(self, content, start, end)
    }

    /// Run a registered deserializer. As in GTK, tags crossing the insertion point are removed
    /// first and reapplied to both sides of the inserted content afterwards.
    pub fn deserialize(
        &self,
        content: &TextBuffer,
        atom: &crate::gdk_values::GdkAtom,
        position: TextIter,
        bytes: &[u8],
    ) -> Result<TextIter, TextBufferFormatError> {
        let image = content.current_tag_snapshot()?;
        let offset = image.validate(position)?;
        if bytes.is_empty() {
            return Err(TextBufferFormatError::InvalidData);
        }
        let (callback, can_create_tags) = self.deserializer(atom)?;
        let crossing: Vec<TextTagRange> = image
            .intervals
            .iter()
            .filter(|interval| interval.range.start < offset && offset < interval.range.end)
            .copied()
            .collect();
        let mut splits = Vec::with_capacity(crossing.len());
        let mut gap = None;
        if !crossing.is_empty() {
            gap = Some((
                TemporaryMark::new(content, position, TextMarkGravity::Left)?,
                TemporaryMark::new(content, position, TextMarkGravity::Right)?,
            ));
            for interval in crossing {
                let (start, end) = (
                    image.iter(interval.range.start),
                    image.iter(interval.range.end),
                );
                splits.push((
                    interval.tag,
                    TemporaryMark::new(content, start, TextMarkGravity::Right)?,
                    TemporaryMark::new(content, end, TextMarkGravity::Left)?,
                ));
                content.remove_tag(interval.tag, start, end)?;
            }
        }
        let result = callback(self, content, position, bytes, can_create_tags);
        let restored = (|| -> Result<(), TextBufferError> {
            if let Some((left, right)) = &gap {
                for (tag, start, end) in &splits {
                    content.apply_tag(*tag, start.iter()?, left.iter()?)?;
                    content.apply_tag(*tag, right.iter()?, end.iter()?)?;
                }
            }
            Ok(())
        })();
        let position = result?;
        restored?;
        Ok(position)
    }

    pub fn register_plain_text_format(
        &self,
    ) -> Result<crate::gdk_values::GdkAtom, TextBufferFormatError> {
        let atom = self.register_serialize_format(
            "text/plain;charset=utf-8",
            Rc::new(|_, content, start, end| Ok(content.get_text(start, end, true)?.into_bytes())),
        )?;
        self.register_deserialize_format(
            "text/plain;charset=utf-8",
            Rc::new(|_, content, position, bytes, _| {
                let text =
                    std::str::from_utf8(bytes).map_err(|_| TextBufferFormatError::InvalidUtf8)?;
                Ok(content.insert(position, text)?)
            }),
        )?;
        Ok(atom)
    }
}

pub type TextBufferClipboardFuture<T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, TextBufferClipboardError>>>>;

/// Shared cancellation flag; a cancelled paste performs no edit after its transfer completes.
#[derive(Clone, Default)]
pub struct TextBufferClipboardRequest(Rc<Cell<bool>>);

impl TextBufferClipboardRequest {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.set(true);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.get()
    }

    fn check(&self) -> Result<(), TextBufferClipboardError> {
        if self.is_cancelled() {
            Err(TextBufferClipboardError::Cancelled)
        } else {
            Ok(())
        }
    }
}

#[derive(Debug)]
pub enum TextBufferClipboardError {
    Buffer(TextBufferError),
    Clipboard(crate::clipboard::ClipboardError),
    Format(TextBufferFormatError),
    Selection(crate::selection_data::SelectionDataError),
    UnregisteredSelection,
    Cancelled,
}

impl std::fmt::Display for TextBufferClipboardError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "text buffer clipboard: {self:?}")
    }
}

impl std::error::Error for TextBufferClipboardError {}

impl From<TextBufferError> for TextBufferClipboardError {
    fn from(error: TextBufferError) -> Self {
        Self::Buffer(error)
    }
}

impl From<crate::clipboard::ClipboardError> for TextBufferClipboardError {
    fn from(error: crate::clipboard::ClipboardError) -> Self {
        Self::Clipboard(error)
    }
}

impl From<TextBufferFormatError> for TextBufferClipboardError {
    fn from(error: TextBufferFormatError) -> Self {
        Self::Format(error)
    }
}

impl From<crate::selection_data::SelectionDataError> for TextBufferClipboardError {
    fn from(error: crate::selection_data::SelectionDataError) -> Self {
        Self::Selection(error)
    }
}

pub struct TextBufferPasteDone {
    pub buffer: TextBuffer,
    pub clipboard: crate::clipboard::Clipboard,
}

/// Owner payload of this buffer's selection-clipboard claims.
struct TextClipboardSelectionOffer {
    buffer: WeakTextBuffer,
}

/// Owner payload of copied content; it keeps the registering source alive for its serializers.
struct TextClipboardOffer {
    buffer: TextBuffer,
    source: TextBuffer,
}

struct TextClipboardTargets {
    offered: Vec<crate::selection_data::SelectionTarget>,
    text: Vec<crate::selection_data::SelectionTarget>,
    formats: Vec<crate::gdk_values::GdkAtom>,
}

/// Produce one target's data for content[start, end), serializing rich formats via source.
fn clipboard_data(
    content: &TextBuffer,
    source: &TextBuffer,
    clipboard: &crate::clipboard::Clipboard,
    target: &crate::selection_data::SelectionTarget,
    plan: &TextClipboardTargets,
    start: TextIter,
    end: TextIter,
) -> Result<crate::selection_data::SelectionData, crate::clipboard::ClipboardError> {
    let codec =
        |error: &dyn std::fmt::Debug| crate::clipboard::ClipboardError::Codec(format!("{error:?}"));
    let mut data =
        crate::selection_data::SelectionData::new(clipboard.get_selection(), target.clone());
    if plan.text.contains(target) {
        let text = content
            .get_text(start, end, false)
            .map_err(|error| codec(&error))?;
        data.set_text(&text).map_err(|error| codec(&error))?;
    } else {
        let atom = plan
            .formats
            .iter()
            .find(|atom| atom.as_str() == target.name())
            .ok_or(crate::clipboard::ClipboardError::Unavailable)?;
        let bytes = source
            .serialize(content, atom, start, end)
            .map_err(|error| codec(&error))?;
        data.set(
            target.clone(),
            crate::selection_data::SelectionFormat::Bits8,
            &bytes,
        );
    }
    Ok(data)
}

/// Clipboard ownership changes complete asynchronously; a failure keeps the previous owner.
fn spawn_clipboard_task<T: 'static>(
    clipboard: &crate::clipboard::Clipboard,
    future: crate::clipboard::ClipboardFuture<T>,
) {
    let _ = clipboard.main_context().spawn_local(async move {
        let _ = future.await;
    });
}

impl TextBuffer {
    /// Add a reference-counted selection clipboard that tracks this buffer's selection.
    pub fn add_selection_clipboard(&self, clipboard: &crate::clipboard::Clipboard) {
        let mut bindings = self.inner.selection_clipboards.borrow_mut();
        match bindings
            .iter_mut()
            .find(|(current, _)| current.shares_identity(clipboard))
        {
            Some((_, references)) => *references += 1,
            None => bindings.push((clipboard.clone(), 1)),
        }
    }

    /// Drop one reference; the last one clears a selection this buffer still owns, as GTK does.
    pub fn remove_selection_clipboard(
        &self,
        clipboard: &crate::clipboard::Clipboard,
    ) -> Result<(), TextBufferClipboardError> {
        let released = {
            let mut bindings = self.inner.selection_clipboards.borrow_mut();
            let index = bindings
                .iter()
                .position(|(current, _)| current.shares_identity(clipboard))
                .ok_or(TextBufferClipboardError::UnregisteredSelection)?;
            bindings[index].1 -= 1;
            bindings[index].1 == 0
        };
        if released {
            self.inner
                .selection_clipboards
                .borrow_mut()
                .retain(|(current, _)| !current.shares_identity(clipboard));
            // A claimed clipboard is cleared, which deselects; GTK's synchronous clear does it at
            // once, so a still pending HexTk claim deselects here too.
            if self.unclaim_selection(clipboard) && !self.selection_bounds().is_empty() {
                if let Ok(insert) = self.iter_at_mark(self.insert_mark()) {
                    self.move_mark(self.selection_bound_mark(), insert).ok();
                }
            }
            if self.owns_selection(clipboard) {
                spawn_clipboard_task(clipboard, clipboard.clear());
            }
        }
        Ok(())
    }

    fn selection_owner(&self) -> crate::clipboard::ClipboardOwner {
        self.inner
            .selection_owner
            .borrow_mut()
            .get_or_insert_with(|| {
                crate::clipboard::ClipboardOwner::new(TextClipboardSelectionOffer {
                    buffer: self.downgrade(),
                })
            })
            .clone()
    }

    fn owns_selection(&self, clipboard: &crate::clipboard::Clipboard) -> bool {
        clipboard.get_owner().is_some_and(|owner| {
            owner
                .downcast_ref::<TextClipboardSelectionOffer>()
                .and_then(|offer| offer.buffer.upgrade())
                .is_some_and(|buffer| buffer.same_buffer(self))
        })
    }

    /// Claim every selection clipboard while text is selected, or release ones this buffer owns.
    fn update_selection_clipboards(&self) {
        let clipboards: Vec<_> = self
            .inner
            .selection_clipboards
            .borrow()
            .iter()
            .map(|(clipboard, _)| clipboard.clone())
            .collect();
        let selected = !self.selection_bounds().is_empty();
        for clipboard in clipboards {
            if selected {
                if let Ok(plan) = self.clipboard_target_plan() {
                    self.claim_selection(&clipboard, plan);
                }
            } else {
                self.unclaim_selection(&clipboard);
                if self.owns_selection(&clipboard) {
                    spawn_clipboard_task(&clipboard, clipboard.clear());
                }
            }
        }
    }

    // Forgets a claimed selection clipboard; true when it was claimed.
    fn unclaim_selection(&self, clipboard: &crate::clipboard::Clipboard) -> bool {
        let mut claimed = self.inner.claimed_selections.borrow_mut();
        let before = claimed.len();
        claimed.retain(|current| !current.shares_identity(clipboard));
        claimed.len() != before
    }

    fn claim_selection(&self, clipboard: &crate::clipboard::Clipboard, plan: TextClipboardTargets) {
        if !self
            .inner
            .claimed_selections
            .borrow()
            .iter()
            .any(|c| c.shares_identity(clipboard))
        {
            self.inner
                .claimed_selections
                .borrow_mut()
                .push(clipboard.clone());
        }
        let targets = plan.offered.clone();
        let weak = self.downgrade();
        let get: crate::clipboard::ClipboardGet = Rc::new(move |clipboard, target, _| {
            let buffer = weak
                .upgrade()
                .ok_or(crate::clipboard::ClipboardError::Closed)?;
            let image = buffer.snapshot();
            let selection = image.selection_bounds();
            if selection.is_empty() {
                return Err(crate::clipboard::ClipboardError::Unavailable);
            }
            let (start, end) = (image.iter(selection.start), image.iter(selection.end));
            clipboard_data(&buffer, &buffer, clipboard, target, &plan, start, end)
        });
        let weak = self.downgrade();
        let clear: crate::clipboard::ClipboardClear = Rc::new(move |lost| {
            // Losing the selection clipboard deselects, as GTK does.
            if let Some(buffer) = weak.upgrade() {
                buffer.unclaim_selection(lost);
                if !buffer.selection_bounds().is_empty() {
                    if let Ok(insert) = buffer.iter_at_mark(buffer.insert_mark()) {
                        buffer.move_mark(buffer.selection_bound_mark(), insert).ok();
                    }
                }
            }
        });
        let owner = self.selection_owner();
        spawn_clipboard_task(
            clipboard,
            clipboard.set_with_owner(targets, get, Some(clear), &owner),
        );
    }

    // The first offered registration wins when a custom rich format shares a standard text
    // target name. Copy and selection claims both use this plan.
    fn clipboard_target_plan(&self) -> Result<TextClipboardTargets, TextBufferClipboardError> {
        let mut plan = TextClipboardTargets {
            offered: Vec::new(),
            text: Vec::new(),
            formats: self.get_serialize_formats(),
        };
        for entry in self.get_copy_target_list()?.to_table() {
            let text = entry.info == TextBufferTargetInfo::Text as u32
                && crate::selection_data::TEXT_ENCODING_TARGETS.contains(&entry.target.name());
            let rich = entry.info == TextBufferTargetInfo::RichText as u32
                && plan
                    .formats
                    .iter()
                    .any(|format| format.as_str() == entry.target.name());
            if (text || rich) && !plan.offered.contains(&entry.target) {
                if text {
                    plan.text.push(entry.target.clone());
                }
                plan.offered.push(entry.target);
            }
        }
        Ok(plan)
    }

    /// The selection, or else the range between the insertion point and a view's anchor mark.
    fn clipboard_range(&self) -> TextBufferSelectionBounds {
        let snapshot = self.snapshot();
        let selection = snapshot.selection_bounds();
        let insertion = snapshot.cursor_position();
        let anchor = snapshot
            .named_mark("anchor")
            .and_then(|mark| snapshot.iter_at_mark(mark).ok())
            .map_or(insertion, TextIter::offset);
        let range = if selection.is_empty() {
            ordered(insertion, anchor)
        } else {
            selection
        };
        TextBufferSelectionBounds {
            selected: !range.is_empty(),
            start: snapshot.iter(range.start),
            end: snapshot.iter(range.end),
        }
    }

    fn copy_offer(
        &self,
    ) -> Result<Option<(TextClipboardOffer, TextClipboardTargets)>, TextBufferClipboardError> {
        let range = self.clipboard_range();
        if !range.selected {
            return Ok(None);
        }
        let private = TextBuffer::with_tag_table(self.tag_table());
        private.insert_range(
            private.start_iter(),
            &self.snapshot(),
            range.start,
            range.end,
        )?;
        let offer = TextClipboardOffer {
            buffer: private,
            source: self.clone(),
        };
        Ok(Some((offer, self.clipboard_target_plan()?)))
    }

    pub fn copy_clipboard(
        &self,
        clipboard: &crate::clipboard::Clipboard,
    ) -> TextBufferClipboardFuture<()> {
        self.copy_clipboard_request(clipboard, &TextBufferClipboardRequest::new())
    }

    /// Copy the range into a private buffer now, then claim the clipboard with it.
    pub fn copy_clipboard_request(
        &self,
        clipboard: &crate::clipboard::Clipboard,
        request: &TextBufferClipboardRequest,
    ) -> TextBufferClipboardFuture<()> {
        let offer = self.copy_offer();
        let clipboard = clipboard.clone();
        let request = request.clone();
        Box::pin(async move {
            let Some((offer, plan)) = offer? else {
                return Ok(());
            };
            request.check()?;
            let targets = plan.offered.clone();
            let owner = crate::clipboard::ClipboardOwner::new(offer);
            let provider = owner.clone();
            // The provider holds the owner, keeping the copied content alive with the claim.
            let get: crate::clipboard::ClipboardGet = Rc::new(move |clipboard, target, _| {
                let offer = provider
                    .downcast_ref::<TextClipboardOffer>()
                    .ok_or(crate::clipboard::ClipboardError::Unavailable)?;
                let (start, end) = offer.buffer.bounds();
                clipboard_data(
                    &offer.buffer,
                    &offer.source,
                    clipboard,
                    target,
                    &plan,
                    start,
                    end,
                )
            });
            if clipboard
                .set_with_owner(targets.clone(), get, None, &owner)
                .await?
            {
                clipboard.set_can_store(Some(targets))?;
            }
            Ok(())
        })
    }

    pub fn cut_clipboard(
        &self,
        clipboard: &crate::clipboard::Clipboard,
        default_editable: bool,
    ) -> TextBufferClipboardFuture<()> {
        self.cut_clipboard_request(
            clipboard,
            default_editable,
            &TextBufferClipboardRequest::new(),
        )
    }

    /// Copy, then delete the range right away; GTK deletes even if ownership is later refused.
    pub fn cut_clipboard_request(
        &self,
        clipboard: &crate::clipboard::Clipboard,
        default_editable: bool,
        request: &TextBufferClipboardRequest,
    ) -> TextBufferClipboardFuture<()> {
        let copy = self.copy_clipboard_request(clipboard, request);
        let range = self.clipboard_range();
        let deleted = if range.selected {
            self.delete_interactive(range.start, range.end, default_editable)
                .map(|_| ())
        } else {
            Ok(())
        };
        Box::pin(async move {
            copy.await?;
            Ok(deleted?)
        })
    }

    pub fn paste_clipboard(
        &self,
        clipboard: &crate::clipboard::Clipboard,
        override_location: Option<TextIter>,
        default_editable: bool,
    ) -> TextBufferClipboardFuture<()> {
        self.paste_clipboard_request(
            clipboard,
            override_location,
            default_editable,
            &TextBufferClipboardRequest::new(),
        )
    }

    /// Receive buffer contents, rich text or plain text, then replace a selection containing the
    /// paste point and insert inside one user action; paste-done follows a completed paste.
    pub fn paste_clipboard_request(
        &self,
        clipboard: &crate::clipboard::Clipboard,
        override_location: Option<TextIter>,
        default_editable: bool,
        request: &TextBufferClipboardRequest,
    ) -> TextBufferClipboardFuture<()> {
        let buffer = self.clone();
        let clipboard = clipboard.clone();
        let request = request.clone();
        let admission = (|| -> Result<(TemporaryMark, bool), TextBufferError> {
            let image = self.snapshot();
            let point = match override_location {
                Some(point) => point,
                None => image.iter_at_mark(image.insert)?,
            };
            let offset = image.validate(point)?;
            let selection = image.selection_bounds();
            let replace =
                !selection.is_empty() && selection.start <= offset && offset <= selection.end;
            Ok((
                TemporaryMark::new(self, point, TextMarkGravity::Right)?,
                replace,
            ))
        })();
        Box::pin(async move {
            let (paste_mark, replace_selection) = admission?;
            request.check()?;
            let Some(staged) = buffer.receive_clipboard(&clipboard, &request).await? else {
                return Ok(());
            };
            request.check()?;
            buffer.grouped(|| -> Result<(), TextBufferError> {
                let image = buffer.current_tag_snapshot()?;
                let selection = image.selection_bounds();
                let replace = replace_selection && !selection.is_empty();
                let point = if replace {
                    image.iter(selection.start)
                } else {
                    paste_mark.iter()?
                };
                let insertion = TemporaryMark::new(&buffer, point, TextMarkGravity::Left)?;
                if replace {
                    let (start, end) = (image.iter(selection.start), image.iter(selection.end));
                    buffer.delete_interactive(start, end, default_editable)?;
                }
                let position = insertion.iter()?;
                if buffer.can_insert(position, default_editable)? {
                    let (start, end) = staged.bounds();
                    buffer.insert_range(position, &staged.snapshot(), start, end)?;
                }
                Ok(())
            })?;
            let event = TextBufferPasteDone {
                buffer: buffer.clone(),
                clipboard: clipboard.clone(),
            };
            buffer.inner.paste_done.emit(&event);
            buffer.class().paste_done(&buffer, &clipboard);
            buffer.inner.paste_done_after.emit(&event);
            Ok(())
        })
    }

    /// Stage clipboard content in a private buffer sharing this tag table.
    async fn receive_clipboard(
        &self,
        clipboard: &crate::clipboard::Clipboard,
        request: &TextBufferClipboardRequest,
    ) -> Result<Option<TextBuffer>, TextBufferClipboardError> {
        if let Some(owner) = clipboard.request_owner().await? {
            request.check()?;
            let source = if let Some(offer) = owner.downcast_ref::<TextClipboardOffer>() {
                Some((offer.buffer.clone(), None))
            } else {
                owner
                    .downcast_ref::<TextClipboardSelectionOffer>()
                    .and_then(|offer| offer.buffer.upgrade())
                    .map(|buffer| {
                        let selection = buffer.selection_bounds();
                        (buffer, Some(selection))
                    })
            };
            if let Some((source, range)) = source {
                let image = source.snapshot();
                let range = range.unwrap_or(ordered(0, image.character_count()));
                if !range.is_empty() && source.tag_table().same_table(&self.tag_table()) {
                    let staged = TextBuffer::with_tag_table(self.tag_table());
                    let (start, end) = (image.iter(range.start), image.iter(range.end));
                    staged.insert_range(staged.start_iter(), &image, start, end)?;
                    return Ok(Some(staged));
                }
            }
        }
        let atoms = self.get_deserialize_formats();
        let formats = atoms
            .iter()
            .map(|atom| crate::selection_data::SelectionTarget::new(atom.as_str()))
            .collect::<Result<Vec<_>, _>>()?;
        if let Some((target, bytes)) = clipboard.request_rich_text(formats).await? {
            request.check()?;
            let atom = atoms.iter().find(|atom| atom.as_str() == target.name());
            if let (Some(atom), false) = (atom, bytes.is_empty()) {
                let staged = TextBuffer::with_tag_table(self.tag_table());
                if self
                    .deserialize(&staged, atom, staged.start_iter(), &bytes)
                    .is_ok()
                {
                    return Ok(Some(staged));
                }
            }
        }
        if let Some(text) = clipboard.request_text().await? {
            request.check()?;
            let staged = TextBuffer::with_tag_table(self.tag_table());
            staged.insert(staged.start_iter(), &text)?;
            return Ok(Some(staged));
        }
        Ok(None)
    }

    pub fn connect_paste_done(
        &self,
        callback: impl Fn(&TextBufferPasteDone) + 'static,
    ) -> HandlerId {
        self.inner.paste_done.connect(callback)
    }

    pub fn connect_paste_done_after(
        &self,
        callback: impl Fn(&TextBufferPasteDone) + 'static,
    ) -> HandlerId {
        self.inner.paste_done_after.connect(callback)
    }

    pub fn disconnect_paste_done(&self, handler: HandlerId) -> bool {
        self.inner.paste_done.disconnect(handler) || self.inner.paste_done_after.disconnect(handler)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i32)]
pub enum TextBufferTargetInfo {
    BufferContents = -1,
    RichText = -2,
    Text = -3,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextBufferTargetListProperty {
    CopyTargetList,
    PasteTargetList,
}

impl TextBufferTargetListProperty {
    pub const fn name(self) -> &'static str {
        match self {
            Self::CopyTargetList => "copy-target-list",
            Self::PasteTargetList => "paste-target-list",
        }
    }
}

impl TextBuffer {
    pub fn selection_text_locale(&self) -> crate::selection_data::SelectionTextLocale {
        self.inner.formats.borrow().text_locale.clone()
    }

    /// Cached target list: buffer contents, registered rich formats, then text targets.
    pub fn target_list_property(
        &self,
        property: TextBufferTargetListProperty,
    ) -> Result<crate::selection_data::SharedTargetList, TextBufferClipboardError> {
        use crate::selection_data::{SelectionTargetEntry, SelectionTargetFlags, SharedTargetList};
        let paste = property == TextBufferTargetListProperty::PasteTargetList;
        let (cached, locale) = {
            let formats = self.inner.formats.borrow();
            let cached = if paste {
                formats.paste_targets.clone()
            } else {
                formats.copy_targets.clone()
            };
            (cached, formats.text_locale.clone())
        };
        if let Some(cached) = cached {
            return Ok(cached);
        }
        let local = SelectionTargetEntry::new(
            "GTK_TEXT_BUFFER_CONTENTS",
            SelectionTargetFlags::new(SelectionTargetFlags::SAME_APP).expect("constant flag"),
            TextBufferTargetInfo::BufferContents as u32,
        )?;
        let list = SharedTargetList::with_text_locale(&[local], locale.clone());
        list.add_rich_text_targets_for_buffer(TextBufferTargetInfo::RichText as u32, paste, self)?;
        list.add_text_targets_for_locale(TextBufferTargetInfo::Text as u32, &locale)?;
        let mut formats = self.inner.formats.borrow_mut();
        if paste {
            formats.paste_targets = Some(list.clone());
        } else {
            formats.copy_targets = Some(list.clone());
        }
        Ok(list)
    }

    pub fn get_copy_target_list(
        &self,
    ) -> Result<crate::selection_data::SharedTargetList, TextBufferClipboardError> {
        self.target_list_property(TextBufferTargetListProperty::CopyTargetList)
    }

    pub fn get_paste_target_list(
        &self,
    ) -> Result<crate::selection_data::SharedTargetList, TextBufferClipboardError> {
        self.target_list_property(TextBufferTargetListProperty::PasteTargetList)
    }

    /// Format registration retires both cached lists before observers run.
    fn target_list_changed(&self, property: TextBufferTargetListProperty) {
        {
            let mut formats = self.inner.formats.borrow_mut();
            formats.copy_targets = None;
            formats.paste_targets = None;
        }
        self.inner.target_list_notify.emit(&property);
    }

    pub fn connect_target_list_notify(
        &self,
        callback: impl Fn(&TextBufferTargetListProperty) + 'static,
    ) -> HandlerId {
        self.inner.target_list_notify.connect(callback)
    }

    pub fn disconnect_target_list_notify(&self, handler: HandlerId) -> bool {
        self.inner.target_list_notify.disconnect(handler)
    }
}

#[derive(Debug)]
pub enum TextBufferMarkupError {
    Markup(crate::text_markup::TextMarkupError),
    Buffer(TextBufferError),
    Tag(TextTagError),
}

impl std::fmt::Display for TextBufferMarkupError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "text buffer markup: {self:?}")
    }
}

impl std::error::Error for TextBufferMarkupError {}

impl From<TextBufferError> for TextBufferMarkupError {
    fn from(error: TextBufferError) -> Self {
        Self::Buffer(error)
    }
}

impl From<TextTagError> for TextBufferMarkupError {
    fn from(error: TextTagError) -> Self {
        Self::Tag(error)
    }
}

impl TextBuffer {
    /// Parse first, then insert each run under a fresh anonymous tag; plain gaps get an empty
    /// tag, as GTK does. Returns the position after the inserted text.
    pub fn insert_markup(
        &self,
        position: TextIter,
        markup: &str,
    ) -> Result<TextIter, TextBufferMarkupError> {
        let markup = crate::text_markup::TextMarkup::parse_for_buffer(markup)
            .map_err(TextBufferMarkupError::Markup)?;
        self.snapshot().validate(position)?;
        let plain = Rc::new(crate::text_attributes::TextTagStyle::default());
        let mut ranges = Vec::new();
        let mut end = 0;
        for run in markup.runs() {
            if end < run.bytes.start {
                ranges.push((end..run.bytes.start, plain.clone()));
            }
            ranges.push((run.bytes.clone(), run.style.clone()));
            end = run.bytes.end;
        }
        if end < markup.text().len() || ranges.is_empty() {
            ranges.push((end..markup.text().len(), plain.clone()));
        }
        // GTK emits a final unbounded plain interval even when an attribute ends at EOF.
        if markup.buffer_has_terminal_interval() {
            let end = markup.text().len();
            ranges.push((end..end, plain));
        }
        let finish = TemporaryMark::new(self, position, TextMarkGravity::Right)?;
        for (bytes, style) in ranges {
            let mut style = (*style).clone();
            style.adapt_markup_appearance().map_err(|error| {
                TextBufferMarkupError::Markup(crate::text_markup::TextMarkupError::Attributes(
                    error,
                ))
            })?;
            let tag = TextTag::new_from_style(Rc::new(style))?;
            let handle = self.tag_table().add(&tag)?;
            // GTK insert_with_tags: the tag spans from the pre-insert offset to the returned end.
            self.insert_with_tags(finish.iter()?, &markup.text()[bytes], &[handle])?;
        }
        Ok(finish.iter()?)
    }
}
