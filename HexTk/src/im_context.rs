//! Module: hex_toolkit.im_context
//! Purpose: Dispatch owned input-method classes and connect them to actual entries.
//! Created: 2026-10-27
//! Architecture: Context classes receive explicit key/window/cursor services; weak Entry bindings
//! consume commits, surrounding queries and deletes. Thread-shared compose/module registries feed
//! preedit and commit consumers: GTK's default compose file, then the builtin table (compose_data),
//! then dead-key composition. Entry editing policy gates key, focus, preedit and commit. No native
//! IM module is loaded.
//! Provenance: GTK3.24.52 gtkimcontext.c, gtkimcontextsimple.c, gtkcomposetable.c
//! and gtkimmulticontext.c, LGPL-2.0-or-later; independent Rust ownership.

use crate::entry::{
    Entry, EntryInputHints, EntryInputPolicyChangeKind, EntryInputPurpose, WeakEntry,
};
use crate::event_controller::{ControllerError, ControllerInputMethod, EventControllerKey};
use crate::gdk_device::GdkDeviceWindow;
use crate::gdk_event::GdkEvent;
use crate::geometry::GdkRectangle;
use crate::signal::{HandlerId, Signal};
use crate::widget::WidgetError;
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

mod compose_data;

#[derive(Debug)]
pub enum ImError {
    InvalidText,
    InvalidCursor,
    InvalidRectangle,
    StaleLocation,
    Widget(WidgetError),
    EntryCommit(crate::entry::EntryError),
    Source(String),
    ComposeFile(Box<ImComposeFileError>),
}

impl std::fmt::Display for ImError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "input method: {self:?}")
    }
}

impl std::error::Error for ImError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error),
            Self::EntryCommit(error) => Some(error),
            Self::ComposeFile(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

fn source(error: impl std::fmt::Debug) -> ImError {
    ImError::Source(format!("{error:?}"))
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ImPreedit {
    pub text: String,
    pub cursor_characters: usize,
    pub attributes: Vec<ImPreeditAttribute>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ImPreeditAttribute {
    pub start_byte: usize,
    pub end_byte: usize,
    pub style: crate::text_attributes::TextTagStyle,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ImSurrounding {
    pub text: String,
    pub cursor_bytes: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ImDeleteSurrounding {
    pub offset_characters: i32,
    pub count_characters: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImProperty {
    InputPurpose(EntryInputPurpose),
    InputHints(EntryInputHints),
}

/// One observation of the candidate-window anchor. Class callbacks keep GTK's logical
/// rectangle contract; native providers use this physical root rectangle at the boundary.
#[derive(Clone, Debug)]
pub struct ImNativeCursorLocation {
    pub client: GdkDeviceWindow,
    pub logical: GdkRectangle,
    pub physical_root: GdkRectangle,
    pub scale: crate::scaling::ScaleFactor,
}

pub trait ImContextClass {
    fn set_client_window(
        &self,
        _context: &ImContext,
        _window: Option<&GdkDeviceWindow>,
    ) -> Result<(), ImError> {
        Ok(())
    }

    fn get_preedit_string(&self, _context: &ImContext) -> Result<ImPreedit, ImError> {
        Ok(ImPreedit::default())
    }

    fn filter_keypress(&self, _context: &ImContext, _event: &GdkEvent) -> Result<bool, ImError> {
        Ok(false)
    }

    fn focus_in(&self, _context: &ImContext) -> Result<(), ImError> {
        Ok(())
    }

    fn focus_out(&self, _context: &ImContext) -> Result<(), ImError> {
        Ok(())
    }

    fn reset(&self, _context: &ImContext) -> Result<(), ImError> {
        Ok(())
    }

    fn set_cursor_location(
        &self,
        _context: &ImContext,
        _rectangle: GdkRectangle,
    ) -> Result<(), ImError> {
        Ok(())
    }

    fn set_use_preedit(&self, _context: &ImContext, _enabled: bool) -> Result<(), ImError> {
        Ok(())
    }

    fn set_surrounding(
        &self,
        context: &ImContext,
        text: &str,
        cursor_bytes: usize,
    ) -> Result<(), ImError> {
        context.set_surrounding_default(text, cursor_bytes)
    }

    fn get_surrounding(&self, context: &ImContext) -> Result<Option<ImSurrounding>, ImError> {
        context.get_surrounding_default()
    }

    fn commit(&self, _context: &ImContext, _text: &str) -> Result<(), ImError> {
        Ok(())
    }

    fn preedit_start(&self, _context: &ImContext) -> Result<(), ImError> {
        Ok(())
    }

    fn preedit_end(&self, _context: &ImContext) -> Result<(), ImError> {
        Ok(())
    }

    fn preedit_changed(&self, _context: &ImContext) -> Result<(), ImError> {
        Ok(())
    }

    fn retrieve_surrounding(&self, _context: &ImContext) -> Result<bool, ImError> {
        Ok(false)
    }

    fn delete_surrounding(
        &self,
        _context: &ImContext,
        _request: ImDeleteSurrounding,
    ) -> Result<bool, ImError> {
        Ok(false)
    }
}

struct DefaultImClass;

impl ImContextClass for DefaultImClass {}

#[derive(Clone, Copy)]
enum PreeditSignal {
    Start,
    End,
    Changed,
}

struct Inner {
    class: Rc<dyn ImContextClass>,
    multicontext: RefCell<Weak<MultiImClass>>,
    purpose: Cell<EntryInputPurpose>,
    hints: Cell<EntryInputHints>,
    surrounding: RefCell<Option<ImSurrounding>>,
    client_window: RefCell<Option<GdkDeviceWindow>>,
    cursor_location: Cell<Option<GdkRectangle>>,
    location_epoch: Cell<crate::identity::OwnerId>,
    commit: Signal<String>,
    preedit_start: Signal<()>,
    preedit_end: Signal<()>,
    preedit_changed: Signal<()>,
    retrieve: Signal<(), bool>,
    delete: Signal<ImDeleteSurrounding, bool>,
    properties: Signal<ImProperty>,
    // Failures from signal-driven work that has no caller to return them to.
    error: RefCell<Option<ImError>>,
}

#[derive(Clone)]
pub struct ImContext(Rc<Inner>);

#[derive(Clone)]
pub struct WeakImContext(Weak<Inner>);

impl WeakImContext {
    pub fn upgrade(&self) -> Option<ImContext> {
        self.0.upgrade().map(ImContext)
    }
}

impl ImContext {
    pub fn as_multicontext(&self) -> Option<ImMulticontext> {
        let class = self.0.multicontext.borrow().upgrade()?;
        Some(ImMulticontext {
            context: self.clone(),
            class,
        })
    }

    pub fn shares_context_with(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    pub fn new() -> Self {
        Self::with_class(Rc::new(DefaultImClass))
    }

    pub fn with_class(class: Rc<dyn ImContextClass>) -> Self {
        Self(Rc::new(Inner {
            class,
            multicontext: RefCell::new(Weak::new()),
            purpose: Cell::new(EntryInputPurpose::FreeForm),
            hints: Cell::new(EntryInputHints::default()),
            surrounding: RefCell::new(None),
            client_window: RefCell::new(None),
            cursor_location: Cell::new(None),
            location_epoch: Cell::new(crate::identity::OwnerId::new()),
            commit: Signal::new(),
            preedit_start: Signal::new(),
            preedit_end: Signal::new(),
            preedit_changed: Signal::new(),
            retrieve: Signal::new(),
            delete: Signal::new(),
            properties: Signal::new(),
            error: RefCell::new(None),
        }))
    }

    pub fn downgrade(&self) -> WeakImContext {
        WeakImContext(Rc::downgrade(&self.0))
    }

    fn class(&self) -> Rc<dyn ImContextClass> {
        self.0.class.clone()
    }

    fn record(&self, result: Result<(), ImError>) {
        if let Err(error) = result {
            self.0.error.replace(Some(error));
        }
    }

    pub fn set_client_window(&self, window: Option<&GdkDeviceWindow>) -> Result<(), ImError> {
        if self.0.client_window.borrow().as_ref() != window {
            self.0.client_window.replace(window.cloned());
            self.0.location_epoch.set(crate::identity::OwnerId::new());
        }
        self.class().set_client_window(self, window)
    }

    pub fn get_preedit_string(&self) -> Result<ImPreedit, ImError> {
        let preedit = self.class().get_preedit_string(self)?;
        validate_text(&preedit.text)?;
        if preedit.cursor_characters > preedit.text.chars().count() {
            return Err(ImError::InvalidCursor);
        }
        let bad_range = |attribute: &ImPreeditAttribute| {
            attribute.start_byte > attribute.end_byte
                || !preedit.text.is_char_boundary(attribute.start_byte)
                || !preedit.text.is_char_boundary(attribute.end_byte)
        };
        if preedit.attributes.iter().any(bad_range) {
            return Err(ImError::InvalidText);
        }
        Ok(preedit)
    }

    pub fn filter_keypress(&self, event: &GdkEvent) -> Result<bool, ImError> {
        self.class().filter_keypress(self, event)
    }

    pub fn focus_in(&self) -> Result<(), ImError> {
        self.class().focus_in(self)
    }

    pub fn focus_out(&self) -> Result<(), ImError> {
        self.class().focus_out(self)
    }

    pub fn reset(&self) -> Result<(), ImError> {
        self.class().reset(self)
    }

    /// GTK passes any rectangle, negative sizes included, to the class.
    pub fn set_cursor_location(&self, rectangle: GdkRectangle) -> Result<(), ImError> {
        if self.0.cursor_location.replace(Some(rectangle)) != Some(rectangle) {
            self.0.location_epoch.set(crate::identity::OwnerId::new());
        }
        self.class().set_cursor_location(self, rectangle)
    }

    /// Resolve the current caret using the client's live native origin and backing scale.
    /// Detached/destroyed clients have no anchor. A context or scale change while awaiting the
    /// native origin rejects the superseded observation; callers may request the new one.
    pub async fn native_cursor_location(&self) -> Result<Option<ImNativeCursorLocation>, ImError> {
        let client = self.0.client_window.borrow().clone();
        let (Some(client), Some(logical)) = (client, self.0.cursor_location.get()) else {
            return Ok(None);
        };
        let window = client
            .display()
            .native_display()
            .and_then(|display| display.native_window_registry())
            .and_then(|windows| {
                u32::try_from(client.native_id())
                    .ok()
                    .and_then(|id| windows.lookup_native_window(id))
            })
            .filter(|window| !window.is_destroyed());
        let Some(window) = window else {
            return Ok(None);
        };
        if logical.width < 0 || logical.height < 0 {
            return Err(ImError::InvalidRectangle);
        }

        let epoch = self.0.location_epoch.get();
        let scale = window.get_scale_factor();
        let origin = window.get_origin().await;
        if self.0.location_epoch.get() != epoch
            || window.is_destroyed()
            || window.get_scale_factor() != scale
        {
            return Err(ImError::StaleLocation);
        }
        let origin = origin.map_err(source)?;
        let edge = |value: i64| {
            scale
                .snap_edge(value)
                .map_err(|_| ImError::InvalidRectangle)
        };
        let x = edge(i64::from(logical.x))?;
        let y = edge(i64::from(logical.y))?;
        let width = edge(i64::from(logical.x) + i64::from(logical.width))? - x;
        let height = edge(i64::from(logical.y) + i64::from(logical.height))? - y;
        let integer = |value| i32::try_from(value).map_err(|_| ImError::InvalidRectangle);
        Ok(Some(ImNativeCursorLocation {
            client,
            logical,
            scale,
            physical_root: GdkRectangle {
                x: integer(i64::from(origin.native_x) + x)?,
                y: integer(i64::from(origin.native_y) + y)?,
                width: integer(width)?,
                height: integer(height)?,
            },
        }))
    }

    pub fn set_use_preedit(&self, enabled: bool) -> Result<(), ImError> {
        self.class().set_use_preedit(self, enabled)
    }

    /// A negative byte length means the text ends at its first NUL, as in GTK.
    pub fn set_surrounding(
        &self,
        text: &str,
        byte_length: i32,
        cursor_bytes: i32,
    ) -> Result<(), ImError> {
        let length =
            usize::try_from(byte_length).unwrap_or_else(|_| text.find('\0').unwrap_or(text.len()));
        let text = text.get(..length).ok_or(ImError::InvalidText)?;
        let cursor = usize::try_from(cursor_bytes).map_err(|_| ImError::InvalidCursor)?;
        validate_surrounding(text, cursor)?;
        self.class().set_surrounding(self, text, cursor)
    }

    pub fn set_surrounding_default(&self, text: &str, cursor_bytes: usize) -> Result<(), ImError> {
        validate_surrounding(text, cursor_bytes)?;
        if let Some(surrounding) = self.0.surrounding.borrow_mut().as_mut() {
            *surrounding = ImSurrounding {
                text: text.to_owned(),
                cursor_bytes,
            };
        }
        Ok(())
    }

    pub fn get_surrounding(&self) -> Result<Option<ImSurrounding>, ImError> {
        let surrounding = self.class().get_surrounding(self)?;
        if let Some(value) = &surrounding {
            validate_surrounding(&value.text, value.cursor_bytes)?;
        }
        Ok(surrounding)
    }

    // The outermost query opens a slot that set_surrounding_default fills during retrieval.
    pub fn get_surrounding_default(&self) -> Result<Option<ImSurrounding>, ImError> {
        let owner = self.0.surrounding.borrow().is_none();
        if owner {
            self.0.surrounding.replace(Some(ImSurrounding::default()));
        }
        let retrieved = self.retrieve_surrounding();
        let surrounding = if owner {
            self.0.surrounding.take()
        } else {
            self.0.surrounding.borrow().clone()
        };
        Ok(if retrieved? { surrounding } else { None })
    }

    pub fn retrieve_surrounding(&self) -> Result<bool, ImError> {
        if self.0.retrieve.emit_handled(&()).is_some() {
            return Ok(true);
        }
        self.class().retrieve_surrounding(self)
    }

    pub fn delete_surrounding(
        &self,
        offset_characters: i32,
        count_characters: i32,
    ) -> Result<bool, ImError> {
        let request = ImDeleteSurrounding {
            offset_characters,
            count_characters,
        };
        if self.0.delete.emit_handled(&request).is_some() {
            return Ok(true);
        }
        self.class().delete_surrounding(self, request)
    }

    pub fn emit_commit(&self, text: &str) -> Result<(), ImError> {
        validate_text(text)?;
        let text = text.to_owned();
        self.0.commit.emit(&text);
        self.class().commit(self, &text)
    }

    pub fn emit_preedit_start(&self) -> Result<(), ImError> {
        self.emit_preedit(PreeditSignal::Start)
    }

    pub fn emit_preedit_end(&self) -> Result<(), ImError> {
        self.emit_preedit(PreeditSignal::End)
    }

    pub fn emit_preedit_changed(&self) -> Result<(), ImError> {
        self.emit_preedit(PreeditSignal::Changed)
    }

    fn emit_preedit(&self, kind: PreeditSignal) -> Result<(), ImError> {
        let class = self.class();
        match kind {
            PreeditSignal::Start => {
                self.0.preedit_start.emit(&());
                class.preedit_start(self)
            }
            PreeditSignal::End => {
                self.0.preedit_end.emit(&());
                class.preedit_end(self)
            }
            PreeditSignal::Changed => {
                self.0.preedit_changed.emit(&());
                class.preedit_changed(self)
            }
        }
    }

    pub fn property(&self, name: &str) -> Result<ImProperty, ImError> {
        match name {
            "input-purpose" => Ok(ImProperty::InputPurpose(self.0.purpose.get())),
            "input-hints" => Ok(ImProperty::InputHints(self.0.hints.get())),
            _ => Err(ImError::InvalidText),
        }
    }

    pub fn set_property(&self, property: ImProperty) {
        let changed = match property {
            ImProperty::InputPurpose(value) => self.0.purpose.replace(value) != value,
            ImProperty::InputHints(value) => self.0.hints.replace(value) != value,
        };
        if changed {
            self.0.properties.emit(&property);
        }
    }

    pub fn connect_commit(&self, callback: impl Fn(&String) + 'static) -> HandlerId {
        self.0.commit.connect(callback)
    }

    pub fn connect_preedit_start(&self, callback: impl Fn(&()) + 'static) -> HandlerId {
        self.0.preedit_start.connect(callback)
    }

    pub fn connect_preedit_end(&self, callback: impl Fn(&()) + 'static) -> HandlerId {
        self.0.preedit_end.connect(callback)
    }

    pub fn connect_preedit_changed(&self, callback: impl Fn(&()) + 'static) -> HandlerId {
        self.0.preedit_changed.connect(callback)
    }

    pub fn connect_retrieve_surrounding(
        &self,
        callback: impl Fn(&()) -> bool + 'static,
    ) -> HandlerId {
        self.0.retrieve.connect(callback)
    }

    pub fn connect_delete_surrounding(
        &self,
        callback: impl Fn(&ImDeleteSurrounding) -> bool + 'static,
    ) -> HandlerId {
        self.0.delete.connect(callback)
    }

    pub fn connect_property_changed(&self, callback: impl Fn(&ImProperty) + 'static) -> HandlerId {
        self.0.properties.connect(callback)
    }

    pub fn disconnect(&self, id: HandlerId) -> bool {
        self.0.commit.disconnect(id)
            || self.0.preedit_start.disconnect(id)
            || self.0.preedit_end.disconnect(id)
            || self.0.preedit_changed.disconnect(id)
            || self.0.retrieve.disconnect(id)
            || self.0.delete.disconnect(id)
            || self.0.properties.disconnect(id)
    }

    pub fn take_error(&self) -> Option<ImError> {
        self.0.error.borrow_mut().take()
    }

    pub fn bind_entry(&self, entry: &Entry) -> Result<ImEntryBinding, ImError> {
        ImEntryBinding::new(self, entry, None)
    }

    pub(crate) fn bind_entry_guarded(
        &self,
        entry: &Entry,
        admission: Rc<dyn Fn() -> bool>,
    ) -> Result<ImEntryBinding, ImError> {
        ImEntryBinding::new(self, entry, Some(admission))
    }
}

impl Default for ImContext {
    fn default() -> Self {
        Self::new()
    }
}

impl ControllerInputMethod for ImContext {
    fn filter_keypress(&self, event: &GdkEvent) -> bool {
        let handled = ImContext::filter_keypress(self, event);
        handled.unwrap_or_else(|error| {
            self.0.error.replace(Some(error));
            false
        })
    }

    fn filter_keypress_result(&self, event: &GdkEvent) -> Result<bool, ControllerError> {
        ImContext::filter_keypress(self, event).map_err(ControllerError::InputMethod)
    }

    fn reset(&self) -> Result<(), ControllerError> {
        ImContext::reset(self).map_err(ControllerError::InputMethod)
    }

    fn as_im_context(&self) -> Option<ImContext> {
        Some(self.clone())
    }
}

fn validate_text(text: &str) -> Result<(), ImError> {
    if text.contains('\0') {
        return Err(ImError::InvalidText);
    }
    Ok(())
}

fn validate_surrounding(text: &str, cursor_bytes: usize) -> Result<(), ImError> {
    validate_text(text)?;
    if !text.is_char_boundary(cursor_bytes) {
        return Err(ImError::InvalidCursor);
    }
    Ok(())
}

type Admission = Option<Rc<dyn Fn() -> bool>>;

fn input_admitted(admission: &Admission) -> bool {
    admission.as_ref().is_none_or(|admission| admission())
}

// Every Entry consumer requires a live, editable entry and the binding's admission.
fn editable_entry(admission: &Admission, entry: &WeakEntry) -> Option<Entry> {
    if !input_admitted(admission) {
        return None;
    }
    let entry = entry.upgrade()?;
    (!entry.widget().is_destroyed() && entry.editable().get_editable()).then_some(entry)
}

pub struct ImEntryBinding {
    context: ImContext,
    entry: WeakEntry,
    key: EventControllerKey,
    handlers: Vec<HandlerId>,
    key_handlers: Vec<HandlerId>,
    policy_handler: HandlerId,
}

impl ImEntryBinding {
    fn new(context: &ImContext, entry: &Entry, admission: Admission) -> Result<Self, ImError> {
        let key = EventControllerKey::new(&entry.widget()).map_err(source)?;
        // gtk_entry_key_press filters through the input method before chaining up.
        key.controller()
            .run_as_class_handler(crate::event_controller::ClassHandlerSlot::BeforeChainUp);
        key.set_im_context(Some(Rc::new(AdmittedInputMethod {
            context: context.clone(),
            entry: entry.downgrade(),
            admission: admission.clone(),
        })))
        .map_err(source)?;
        let mut handlers = Vec::new();

        let (weak, weak_context, guard) =
            (entry.downgrade(), context.downgrade(), admission.clone());
        handlers.push(context.connect_commit(move |text| {
            let (Some(entry), Some(context)) =
                (editable_entry(&guard, &weak), weak_context.upgrade())
            else {
                return;
            };
            // Guarded bindings may commit to a hidden Entry, as TreeView typeahead requires.
            let result = if guard.is_some() {
                entry.commit_input_method_text(text)
            } else {
                entry.commit_text(text)
            };
            context.record(result.map_err(ImError::EntryCommit));
        }));

        let (weak, weak_context, guard) =
            (entry.downgrade(), context.downgrade(), admission.clone());
        handlers.push(context.connect_retrieve_surrounding(move |_| {
            if !input_admitted(&guard) {
                return false;
            }
            let (Some(entry), Some(context)) = (weak.upgrade(), weak_context.upgrade()) else {
                return false;
            };
            if !entry.get_visibility() || entry.widget().is_destroyed() {
                return false;
            }
            let snapshot = entry.editable().snapshot();
            let text = snapshot.text;
            if snapshot.cursor > text.chars().count() {
                return false;
            }
            let cursor_bytes = text
                .char_indices()
                .nth(snapshot.cursor)
                .map_or(text.len(), |(index, _)| index);
            let result = context.set_surrounding(&text, -1, cursor_bytes as i32);
            let stored = result.is_ok();
            context.record(result);
            stored
        }));

        let (weak, weak_context, guard) =
            (entry.downgrade(), context.downgrade(), admission.clone());
        handlers.push(context.connect_delete_surrounding(move |request| {
            if !input_admitted(&guard) || request.count_characters < 0 {
                return false;
            }
            let (Some(entry), Some(context)) = (weak.upgrade(), weak_context.upgrade()) else {
                return false;
            };
            if entry.widget().is_destroyed() {
                return false;
            }
            let model = entry.editable();
            if !model.get_editable() {
                return true;
            }
            let cursor = model.snapshot().cursor;
            let Some(start) = cursor.checked_add_signed(request.offset_characters as isize) else {
                return false;
            };
            let Some(end) = start.checked_add(request.count_characters as usize) else {
                return false;
            };
            let result = model.delete_text(start, Some(end)).map_err(source);
            let deleted = result.is_ok();
            context.record(result);
            deleted
        }));

        let mut key_handlers = Vec::new();
        for focus_in in [true, false] {
            let (weak, weak_entry, guard) =
                (context.downgrade(), entry.downgrade(), admission.clone());
            let callback = move |_: &()| {
                let (Some(entry), Some(context)) =
                    (editable_entry(&guard, &weak_entry), weak.upgrade())
                else {
                    return;
                };
                entry.note_input_method_activity(&context);
                let result = if focus_in {
                    context.focus_in()
                } else {
                    context.focus_out()
                };
                context.record(result);
            };
            key_handlers.push(if focus_in {
                key.connect_focus_in(callback)
            } else {
                key.connect_focus_out(callback)
            });
        }

        let (weak_entry, weak_context, guard) =
            (entry.downgrade(), context.downgrade(), admission.clone());
        let policy_handler = entry.connect_input_policy_changed(move |event| {
            if event.kind == EntryInputPolicyChangeKind::CapsLockWarning || !input_admitted(&guard)
            {
                return;
            }
            if let (Some(entry), Some(context)) = (weak_entry.upgrade(), weak_context.upgrade()) {
                synchronize_policy(&context, &entry);
            }
        });
        if input_admitted(&admission) {
            synchronize_policy(context, entry);
        }
        Ok(Self {
            context: context.clone(),
            entry: entry.downgrade(),
            key,
            handlers,
            key_handlers,
            policy_handler,
        })
    }

    pub fn context(&self) -> ImContext {
        self.context.clone()
    }

    pub fn entry(&self) -> Option<Entry> {
        self.entry.upgrade()
    }

    pub fn key_controller(&self) -> EventControllerKey {
        self.key.clone()
    }
}

impl Drop for ImEntryBinding {
    fn drop(&mut self) {
        if let Some(entry) = self.entry.upgrade() {
            entry.disconnect_input_policy_changed(self.policy_handler);
        }
        for handler in self.handlers.drain(..) {
            self.context.disconnect(handler);
        }
        for handler in self.key_handlers.drain(..) {
            self.key.disconnect(handler);
        }
        let _ = self.key.set_im_context(None);
        let _ = self.key.controller().detach();
    }
}

// Later policy changes arrive through the entry's own change signal.
fn synchronize_policy(context: &ImContext, entry: &Entry) {
    let policy = entry.input_policy_snapshot();
    context.set_property(ImProperty::InputPurpose(policy.purpose));
    context.set_property(ImProperty::InputHints(policy.hints));
}

struct AdmittedInputMethod {
    context: ImContext,
    entry: WeakEntry,
    admission: Admission,
}

impl ControllerInputMethod for AdmittedInputMethod {
    fn filter_keypress(&self, event: &GdkEvent) -> bool {
        self.filter_keypress_result(event).unwrap_or_else(|error| {
            if let ControllerError::InputMethod(error) = error {
                self.context.0.error.replace(Some(error));
            }
            false
        })
    }

    fn filter_keypress_result(&self, event: &GdkEvent) -> Result<bool, ControllerError> {
        let Some(entry) = editable_entry(&self.admission, &self.entry) else {
            return Ok(false);
        };
        let filtered = ControllerInputMethod::filter_keypress_result(&self.context, event)?;
        if filtered {
            entry.note_input_method_activity(&self.context);
        }
        Ok(filtered)
    }

    fn reset(&self) -> Result<(), ControllerError> {
        if input_admitted(&self.admission) {
            ControllerInputMethod::reset(&self.context)?;
        }
        Ok(())
    }

    fn as_im_context(&self) -> Option<ImContext> {
        input_admitted(&self.admission).then(|| self.context.clone())
    }
}

/// GTK_MAX_COMPOSE_LEN: the longest sequence a compose table row or the key buffer holds.
pub const MAX_IM_COMPOSE_KEYS: usize = 7;
pub const MAX_IM_COMPOSE_FILE_BYTES: usize = 2 * 1_048_576;
const MAX_IM_HEX_DIGITS: usize = 6;
// GTK3 compose tables store 16-bit keysyms; parsed rows with larger keys are dropped.
const MAX_IM_COMPOSE_KEYSYM: u32 = 0xffff;
const IM_COMPOSE_MULTI_KEY: u32 = 0xff20;
const IM_COMPOSE_SPACE: u32 = 0x20;
const IM_KEY_KP_SPACE: u32 = 0xff80;
const IM_KEY_RETURN: u32 = 0xff0d;
const IM_KEY_ISO_ENTER: u32 = 0xfe34;
const IM_KEY_KP_ENTER: u32 = 0xff8d;
const IM_KEY_BACKSPACE: u32 = 0xff08;
const IM_KEY_ESCAPE: u32 = 0xff1b;
const IM_KEY_SHIFT_LEFT: u32 = 0xffe1;
const IM_KEY_SHIFT_RIGHT: u32 = 0xffe2;
const IM_KEY_CONTROL_LEFT: u32 = 0xffe3;
const IM_KEY_CONTROL_RIGHT: u32 = 0xffe4;
const IM_DEAD_KEY_FIRST: u32 = 0xfe50;
const IM_DEAD_KEY_LAST: u32 = 0xfe8c;
const MAX_IM_ALGORITHMIC_DEAD_KEYS: usize = 2;
const IM_GREEK_COMPOSE_RANGE: std::ops::RangeInclusive<char> = '\u{390}'..='\u{3ff}';
const IM_COMBINING_TILDE: char = '\u{303}';
const IM_COMBINING_PERISPOMENI: char = '\u{342}';
const COMPOSE_OCTAL_RADIX: u32 = 8;
const COMPOSE_HEX_RADIX: u32 = 16;
const COMPOSE_CODEPOINT_PREFIX: char = 'U';
const COMPOSE_INCLUDE_PREFIX: &str = "include ";
const COMPOSE_ASCII_VERTICAL_TAB: char = '\u{b}';
const COMPOSE_TEXT_SOURCE: &str = "compose text";
// GTK's default compose-file locations and the locales whose X11 Compose file it loads.
const COMPOSE_USER_CONFIG_DIRECTORY: &str = "gtk-3.0";
const COMPOSE_USER_CONFIG_FALLBACK: &str = ".config";
const COMPOSE_FILE_NAME: &str = "Compose";
const COMPOSE_HOME_FILE_NAME: &str = ".XCompose";
const COMPOSE_X11_LOCALE_DIRECTORY: &str = "/usr/share/X11/locale";
const COMPOSE_DEFAULT_LOCALE: &str = "C";
const COMPOSE_BUILTIN_LOCALE_PREFIX: &str = "en_US";
const COMPOSE_SYSTEM_LOCALES: &[&str] = &["el_gr", "fi_fi", "pt_br"];
const LOCALE_CODESET_COMPONENT: u8 = 1;
const LOCALE_TERRITORY_COMPONENT: u8 = 2;
const LOCALE_MODIFIER_COMPONENT: u8 = 4;
const GTK_IM_MODULE_ENVIRONMENT: &str = "GTK_IM_MODULE";
const IM_MODULE_LIST_SEPARATOR: char = ':';
const MODIFIER_KEY_NAMES: &[&str] = &[
    "Shift_L",
    "Shift_R",
    "Control_L",
    "Control_R",
    "Caps_Lock",
    "Shift_Lock",
    "Meta_L",
    "Meta_R",
    "Alt_L",
    "Alt_R",
    "Super_L",
    "Super_R",
    "Hyper_L",
    "Hyper_R",
    "Mode_switch",
    "ISO_Level3_Shift",
    "ISO_Level3_Latch",
    "ISO_Level5_Shift",
    "ISO_Level5_Latch",
    "Overlay1_Enable",
    "Overlay2_Enable",
];

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImComposeSequence {
    pub keys: Vec<u32>,
    pub text: String,
}

#[derive(Debug)]
pub enum ImComposeFileError {
    Io {
        path: std::path::PathBuf,
        error: std::io::Error,
    },
    Encoding {
        path: std::path::PathBuf,
        error: std::string::FromUtf8Error,
    },
    /// The file exceeds MAX_IM_COMPOSE_FILE_BYTES.
    Capacity,
    Registry(ImError),
}

impl std::fmt::Display for ImComposeFileError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "compose file: {self:?}")
    }
}

impl std::error::Error for ImComposeFileError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { error, .. } => Some(error),
            Self::Encoding { error, .. } => Some(error),
            Self::Registry(error) => Some(error),
            Self::Capacity => None,
        }
    }
}

#[derive(Default)]
struct ComposeTables {
    tables: Vec<Rc<Vec<ImComposeSequence>>>,
    files: Vec<std::path::PathBuf>,
}

/// Compose tables shared by simple contexts, as GTK's global table list: later tables take
/// precedence and each compose file path loads once.
#[derive(Clone, Default)]
pub struct ImComposeRegistry(Rc<RefCell<ComposeTables>>);

thread_local! {
    static DEFAULT_COMPOSE_REGISTRY: ImComposeRegistry = ImComposeRegistry::new();
    static DEFAULT_MODULE_REGISTRY: ImModuleRegistry = ImModuleRegistry::default();
}

impl ImComposeRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// The thread's shared registry; ImContextSimple::new adds GTK's default compose file to it.
    pub fn get_default() -> Self {
        DEFAULT_COMPOSE_REGISTRY.with(Clone::clone)
    }

    /// Sequences must be sorted by strictly increasing key lists.
    pub fn add_sequences(&self, sequences: &[ImComposeSequence]) -> Result<(), ImError> {
        if sequences.is_empty() {
            return Ok(());
        }
        for (index, sequence) in sequences.iter().enumerate() {
            if sequence.keys.is_empty()
                || sequence.keys.len() > MAX_IM_COMPOSE_KEYS
                || sequence.keys.contains(&0)
                || (index > 0 && sequences[index - 1].keys >= sequence.keys)
            {
                return Err(ImError::InvalidText);
            }
            validate_text(&sequence.text)?;
        }
        self.0.borrow_mut().tables.push(Rc::new(sequences.to_vec()));
        Ok(())
    }

    /// GTK3's add_compose_file: loaded paths are skipped; rows that builtin or dead-key
    /// composition already produce are dropped, and an empty remainder adds no table.
    pub fn add_compose_file(&self, path: &std::path::Path) -> Result<(), ImComposeFileError> {
        if self.0.borrow().files.iter().any(|loaded| loaded == path) {
            return Ok(());
        }
        let text = read_compose_file(path)?;
        let sequences = parse_compose_text(&text, &path.display().to_string());
        if sequences.is_empty() {
            warn_compose(&format!(
                "compose file {} does not include any keys besides keys in en-us compose file",
                path.display()
            ));
            return Ok(());
        }
        self.add_sequences(&sequences)
            .map_err(ImComposeFileError::Registry)?;
        self.0.borrow_mut().files.push(path.to_owned());
        Ok(())
    }

    /// GTK's default file: XDG config gtk-3.0/Compose, else HOME/.XCompose, else the X11 Compose
    /// of an el_GR, fi_FI or pt_BR LC_CTYPE (or LANG) variant; failures are warnings.
    pub fn add_default_compose_file(&self) {
        let Some(path) = default_compose_file() else {
            return;
        };
        if let Err(error) = self.add_compose_file(&path) {
            warn_compose(&error.to_string());
        }
    }

    // Returns whether the match is final and the exact match's text, if any.
    fn lookup(&self, keys: &[u32]) -> Option<(bool, Option<String>)> {
        let tables = self.0.borrow();
        tables.tables.iter().rev().find_map(|table| {
            let (finished, exact) = sorted_table_lookup(table, keys, |row| row.keys.as_slice())?;
            Some((finished, exact.map(|row| row.text.clone())))
        })
    }
}

// The builtin en_US-derived table GTK checks after registered tables.
fn builtin_lookup(keys: &[u32]) -> Option<(bool, Option<String>)> {
    let rows = compose_data::BUILTIN_COMPOSE_SEQUENCES;
    let (finished, exact) = sorted_table_lookup(rows, keys, |row| row.0)?;
    Some((finished, exact.map(|row| row.1.to_string())))
}

// Rows are sorted by key list, so an exact match precedes the longer rows sharing its prefix.
fn sorted_table_lookup<'a, T>(
    rows: &'a [T],
    keys: &[u32],
    row_keys: fn(&T) -> &[u32],
) -> Option<(bool, Option<&'a T>)> {
    let start = rows.partition_point(|row| row_keys(row) < keys);
    let mut matching = rows[start..]
        .iter()
        .take_while(|row| row_keys(row).starts_with(keys));
    let first = matching.next()?;
    let exact = (row_keys(first).len() == keys.len()).then_some(first);
    let longer = exact.is_none() || matching.next().is_some();
    Some((!longer, exact))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ImComposeKeyPolicy {
    pub primary_accelerator: u32,
    pub no_text_input: u32,
}

impl Default for ImComposeKeyPolicy {
    fn default() -> Self {
        Self {
            primary_accelerator: crate::accelerator::ACCEL_CONTROL,
            no_text_input: crate::accelerator::ACCEL_CONTROL | crate::accelerator::ACCEL_ALT,
        }
    }
}

// Pinned GTK dead-key facts: name, combining scalar, spacing scalar, and whether display prefixes a
// space. Shared key-name lookup owns aliases; no keymap is invented.
const IM_DEAD_KEY_MARKS: &[(&str, char, char, bool)] = &[
    ("dead_grave", '\u{300}', '`', false),
    ("dead_acute", '\u{301}', '\u{b4}', false),
    ("dead_circumflex", '\u{302}', '^', false),
    ("dead_tilde", '\u{303}', '~', false),
    ("dead_macron", '\u{304}', '\u{af}', false),
    ("dead_breve", '\u{306}', '\u{2d8}', false),
    ("dead_abovedot", '\u{307}', '\u{307}', true),
    ("dead_diaeresis", '\u{308}', '\u{a8}', false),
    ("dead_abovering", '\u{30a}', '\u{2da}', false),
    ("dead_hook", '\u{309}', '\u{2c0}', false),
    ("dead_doubleacute", '\u{30b}', '\u{2dd}', false),
    ("dead_caron", '\u{30c}', '\u{2c7}', false),
    ("dead_cedilla", '\u{327}', '\u{b8}', false),
    ("dead_ogonek", '\u{328}', '\u{2db}', false),
    ("dead_iota", '\u{345}', '\u{37a}', false),
    ("dead_voiced_sound", '\u{3099}', '\u{3099}', true),
    ("dead_semivoiced_sound", '\u{309a}', '\u{309a}', true),
    ("dead_belowdot", '\u{323}', '\u{323}', true),
    ("dead_horn", '\u{31b}', '\u{31b}', true),
    ("dead_stroke", '\u{335}', '\u{335}', true),
    ("dead_abovecomma", '\u{313}', '\u{2bc}', false),
    ("dead_abovereversedcomma", '\u{314}', '\u{2bd}', true),
    ("dead_doublegrave", '\u{30f}', '\u{30f}', true),
    ("dead_belowring", '\u{325}', '\u{2f3}', false),
    ("dead_belowmacron", '\u{331}', '\u{2cd}', false),
    ("dead_belowcircumflex", '\u{32d}', '\u{32d}', true),
    ("dead_belowtilde", '\u{330}', '\u{330}', true),
    ("dead_belowbreve", '\u{32e}', '\u{32e}', true),
    ("dead_belowdiaeresis", '\u{324}', '\u{324}', true),
    ("dead_invertedbreve", '\u{32f}', '\u{32f}', true),
    ("dead_belowcomma", '\u{326}', '\u{326}', true),
    ("dead_a", '\u{363}', '\u{363}', true),
    ("dead_A", '\u{363}', '\u{363}', true),
    ("dead_e", '\u{364}', '\u{364}', true),
    ("dead_E", '\u{364}', '\u{364}', true),
    ("dead_i", '\u{365}', '\u{365}', true),
    ("dead_I", '\u{365}', '\u{365}', true),
    ("dead_o", '\u{366}', '\u{366}', true),
    ("dead_O", '\u{366}', '\u{366}', true),
    ("dead_u", '\u{367}', '\u{367}', true),
    ("dead_U", '\u{367}', '\u{367}', true),
    ("dead_small_schwa", '\u{1dea}', '\u{1dea}', true),
    ("dead_capital_schwa", '\u{1dea}', '\u{1dea}', true),
];

#[derive(Clone, Copy)]
struct DeadKeyMarks {
    combining: char,
    spacing: char,
    needs_space: bool,
}

fn is_dead_key(key: u32) -> bool {
    (IM_DEAD_KEY_FIRST..=IM_DEAD_KEY_LAST).contains(&key)
}

fn dead_key_marks(key: u32) -> Option<DeadKeyMarks> {
    if !is_dead_key(key) {
        return None;
    }
    IM_DEAD_KEY_MARKS
        .iter()
        .find_map(|&(name, combining, spacing, needs_space)| {
            (crate::keysym::keyval_from_name(name) == key).then_some(DeadKeyMarks {
                combining,
                spacing,
                needs_space,
            })
        })
}

fn append_dead_key_display(text: &mut String, key: u32) {
    if let Some(mark) = dead_key_marks(key) {
        if mark.needs_space {
            text.push(' ');
        }
        text.push(mark.spacing);
    } else if let Some(value) = crate::keysym::keyval_to_unicode(key) {
        if value != '\0' {
            text.push(value);
        }
    }
}

enum DeadKeyComposition {
    Unmatched,
    Pending,
    Commit(char),
}

fn compose_dead_keys(keys: &[u32]) -> Result<DeadKeyComposition, ImError> {
    let count = keys.iter().take_while(|key| is_dead_key(**key)).count();
    if count == 0 || count > MAX_IM_ALGORITHMIC_DEAD_KEYS {
        return Ok(DeadKeyComposition::Unmatched);
    }
    if count == keys.len() {
        return Ok(DeadKeyComposition::Pending);
    }
    if count + 1 != keys.len() {
        return Ok(DeadKeyComposition::Unmatched);
    }
    let Some(base) = crate::keysym::keyval_to_unicode(keys[count]).filter(|value| *value != '\0')
    else {
        return Ok(DeadKeyComposition::Unmatched);
    };
    let mut marks = Vec::with_capacity(count);
    for key in &keys[..count] {
        let Some(mark) = dead_key_marks(*key) else {
            return Ok(DeadKeyComposition::Unmatched);
        };
        let greek_tilde =
            IM_GREEK_COMPOSE_RANGE.contains(&base) && mark.combining == IM_COMBINING_TILDE;
        marks.push(if greek_tilde {
            IM_COMBINING_PERISPOMENI
        } else {
            mark.combining
        });
    }
    // At most two marks need the original and reversed stable order. The shared
    // NFC service performs canonical ordering/composition without a native call.
    for attempt in 0..count {
        let text: String = std::iter::once(base).chain(marks.iter().copied()).collect();
        let normalized = crate::unicode_normalization::normalize(
            &text,
            crate::unicode_normalization::NormalizationForm::Nfc,
        );
        let mut scalars = normalized.chars();
        if let (Some(value), None) = (scalars.next(), scalars.next()) {
            return Ok(DeadKeyComposition::Commit(value));
        }
        if attempt + 1 < count {
            marks.reverse();
        }
    }
    Ok(DeadKeyComposition::Unmatched)
}

#[derive(Default)]
struct SimpleComposeState {
    keys: Vec<u32>,
    tentative: Option<(usize, String)>,
    hex: bool,
    compose: bool,
    modifiers_dropped: bool,
}

impl SimpleComposeState {
    fn active(&self) -> bool {
        self.hex || self.compose || self.tentative.is_some()
    }
}

struct SimpleImClass {
    tables: ImComposeRegistry,
    policy: ImComposeKeyPolicy,
    state: RefCell<SimpleComposeState>,
    bells: Cell<u64>,
}

#[derive(Clone)]
pub struct ImContextSimple {
    context: ImContext,
    class: Rc<SimpleImClass>,
}

impl std::ops::Deref for ImContextSimple {
    type Target = ImContext;
    fn deref(&self) -> &ImContext {
        &self.context
    }
}

impl Default for ImContextSimple {
    fn default() -> Self {
        Self::new()
    }
}

impl ImContextSimple {
    /// gtk_im_context_simple_new: shares the thread's compose registry after adding GTK's
    /// default compose file to it.
    pub fn new() -> Self {
        let tables = ImComposeRegistry::get_default();
        tables.add_default_compose_file();
        Self::with_registry(tables, ImComposeKeyPolicy::default())
    }

    pub fn with_registry(tables: ImComposeRegistry, policy: ImComposeKeyPolicy) -> Self {
        let class = Rc::new(SimpleImClass {
            tables,
            policy,
            state: RefCell::new(SimpleComposeState::default()),
            bells: Cell::new(0),
        });
        let context = ImContext::with_class(class.clone());
        Self { context, class }
    }

    pub fn context(&self) -> ImContext {
        self.context.clone()
    }

    pub fn registry(&self) -> ImComposeRegistry {
        self.class.tables.clone()
    }

    pub fn take_bell_requests(&self) -> u64 {
        self.class.bells.replace(0)
    }

    /// GTK's flat table layout: each row holds max_sequence_length zero-padded keys, then the
    /// high and low 16 bits of the result scalar.
    pub fn add_table(
        &self,
        data: &[u16],
        max_sequence_length: usize,
        sequence_count: usize,
    ) -> Result<(), ImError> {
        let stride = max_sequence_length + 2;
        // GTK guards only the sequence length bound; an empty table adds nothing.
        if max_sequence_length > MAX_IM_COMPOSE_KEYS
            || Some(data.len()) != stride.checked_mul(sequence_count)
        {
            return Err(ImError::InvalidText);
        }
        let mut sequences = Vec::with_capacity(sequence_count);
        for row in data.chunks_exact(stride) {
            let (keys, result) = row.split_at(max_sequence_length);
            let length = keys.iter().position(|key| *key == 0).unwrap_or(keys.len());
            if keys[length..].iter().any(|key| *key != 0) {
                return Err(ImError::InvalidText);
            }
            let scalar = (u32::from(result[0]) << u16::BITS) | u32::from(result[1]);
            let value = char::from_u32(scalar).ok_or(ImError::InvalidText)?;
            sequences.push(ImComposeSequence {
                keys: keys[..length].iter().copied().map(u32::from).collect(),
                text: if value == '\0' {
                    String::new()
                } else {
                    value.to_string()
                },
            });
        }
        self.class.tables.add_sequences(&sequences)
    }

    /// Loads a compose file into this context's registry, shared by all ImContextSimple::new
    /// contexts as GTK's global tables are.
    pub fn add_compose_file(&self, path: &std::path::Path) -> Result<(), ImError> {
        self.class
            .tables
            .add_compose_file(path)
            .map_err(|error| ImError::ComposeFile(Box::new(error)))
    }

    /// Parses compose-file text with the add_compose_file grammar into one table.
    pub fn add_compose_text(&self, text: &str) -> Result<(), ImError> {
        let sequences = parse_compose_text(text, COMPOSE_TEXT_SOURCE);
        self.class.tables.add_sequences(&sequences)
    }
}

type ComposeSequences = std::collections::BTreeMap<Vec<u32>, String>;

// GTK reports compose-file problems with g_warning and keeps loading.
fn warn_compose(message: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr().lock(), "Hex Toolkit compose: {message}");
}

fn read_compose_file(path: &std::path::Path) -> Result<String, ImComposeFileError> {
    use std::io::Read;
    let io = |error| ImComposeFileError::Io {
        path: path.to_owned(),
        error,
    };
    let file = std::fs::File::open(path).map_err(io)?;
    let mut bytes = Vec::new();
    let limit = MAX_IM_COMPOSE_FILE_BYTES as u64 + 1;
    file.take(limit).read_to_end(&mut bytes).map_err(io)?;
    if bytes.len() > MAX_IM_COMPOSE_FILE_BYTES {
        return Err(ImComposeFileError::Capacity);
    }
    String::from_utf8(bytes).map_err(|error| ImComposeFileError::Encoding {
        path: path.to_owned(),
        error,
    })
}

// GTK3's per-line parse: later definitions replace earlier ones; keysyms above 16 bits and rows
// the builtin table or dead-key algorithm already produce are dropped.
fn parse_compose_text(text: &str, source: &str) -> Vec<ImComposeSequence> {
    let mut sequences = ComposeSequences::new();
    for line in text.split('\n') {
        match compose_line(line) {
            Ok(Some((keys, value))) => {
                sequences.insert(keys, value);
            }
            Ok(None) => {}
            Err(message) => warn_compose(&format!("{source}: {message}: {line}")),
        }
    }
    sequences.retain(|keys, value| {
        keys.iter().all(|key| *key <= MAX_IM_COMPOSE_KEYSYM) && !compose_duplicate(keys, value)
    });
    let rows = sequences.into_iter();
    rows.map(|(keys, text)| ImComposeSequence { keys, text })
        .collect()
}

// GTK3 compares a row with the finished builtin match, else with the dead-key algorithm.
fn compose_duplicate(keys: &[u32], value: &str) -> bool {
    if let Some((true, exact)) = builtin_lookup(keys) {
        return exact.as_deref() == Some(value);
    }
    let mut text = [0; 4];
    matches!(
        compose_dead_keys(keys),
        Ok(DeadKeyComposition::Commit(composed)) if composed.encode_utf8(&mut text) == value
    )
}

fn compose_strip(text: &str) -> &str {
    text.trim_matches(|character: char| {
        character.is_ascii_whitespace() || character == COMPOSE_ASCII_VERTICAL_TAB
    })
}

// Lines are not stripped before the comment and include tests, as in GTK3.
fn compose_line(line: &str) -> Result<Option<(Vec<u32>, String)>, String> {
    if line.is_empty() || line.starts_with('#') || line.starts_with(COMPOSE_INCLUDE_PREFIX) {
        return Ok(None);
    }
    let (sequence, value) = line
        .split_once(':')
        .ok_or_else(|| "No delimiter ':'".to_owned())?;
    let keys = compose_keys(compose_strip(sequence))?;
    let value = compose_value(compose_strip(value))?;
    Ok(Some((keys, value)))
}

// Text before the first '<' is ignored; U followed by hex digits is a raw code point.
fn compose_keys(sequence: &str) -> Result<Vec<u32>, String> {
    let format = || "key sequence format is <a> <b>...".to_owned();
    let mut words = sequence.split('<');
    words.next();
    let mut keys = Vec::new();
    for word in words.filter(|word| !word.is_empty()) {
        let name = match word.find('>') {
            Some(end) if end > 0 => &word[..end],
            _ => return Err(format()),
        };
        keys.push(compose_keysym(name)?);
    }
    if keys.is_empty() {
        return Err(format());
    }
    if keys.len() > MAX_IM_COMPOSE_KEYS {
        let count = keys.len();
        return Err(format!(
            "Suspicious compose sequence length ({count}). Are you sure this is right?"
        ));
    }
    Ok(keys)
}

fn compose_keysym(name: &str) -> Result<u32, String> {
    let digits = name
        .strip_prefix(COMPOSE_CODEPOINT_PREFIX)
        .filter(|digits| !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_hexdigit()));
    let key = match digits {
        Some(digits) => u32::from_str_radix(digits, COMPOSE_HEX_RADIX).unwrap_or(u32::MAX),
        None => crate::keysym::keyval_from_name(name),
    };
    if key == 0 || key == crate::keysym::KEYVAL_VOID_SYMBOL {
        return Err(format!("Could not get code point of keysym {name}"));
    }
    Ok(key)
}

// The value is a quoted string read up to its closing quote; escapes are \" \\, octal and
// hexadecimal code points.
fn compose_value(value: &str) -> Result<String, String> {
    let mut rest = value
        .strip_prefix('"')
        .ok_or_else(|| "Only strings supported after ':'".to_owned())?;
    let mut output = String::new();
    while let Some(character) = rest.chars().next() {
        rest = &rest[character.len_utf8()..];
        match character {
            '"' => break,
            '\\' => {
                let (escaped, remaining) = compose_escape(rest)?;
                output.push(escaped);
                rest = remaining;
            }
            other => output.push(other),
        }
    }
    if output.is_empty() {
        return Err("Empty compose value".to_owned());
    }
    validate_text(&output).map_err(|error| error.to_string())?;
    Ok(output)
}

fn compose_escape(rest: &str) -> Result<(char, &str), String> {
    let invalid = || "Invalid escape sequence".to_owned();
    let (radix, digits) = match rest.chars().next() {
        Some(quoted @ ('"' | '\\')) => return Ok((quoted, &rest[1..])),
        Some('x' | 'X') => (COMPOSE_HEX_RADIX, &rest[1..]),
        Some('0'..='7') => (COMPOSE_OCTAL_RADIX, rest),
        _ => return Err(invalid()),
    };
    let length = digits
        .find(|character: char| !character.is_digit(radix))
        .unwrap_or(digits.len());
    let scalar = u32::from_str_radix(&digits[..length], radix)
        .ok()
        .filter(|scalar| *scalar != 0)
        .and_then(char::from_u32)
        .ok_or_else(invalid)?;
    Ok((scalar, &digits[length..]))
}

fn default_compose_file() -> Option<std::path::PathBuf> {
    let variable = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    let home = variable("HOME").map(std::path::PathBuf::from);
    let config = variable("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            home.as_ref()
                .map(|home| home.join(COMPOSE_USER_CONFIG_FALLBACK))
        });
    let user = config.map(|config| {
        config
            .join(COMPOSE_USER_CONFIG_DIRECTORY)
            .join(COMPOSE_FILE_NAME)
    });
    if let Some(path) = user.filter(|path| path.exists()) {
        return Some(path);
    }
    let path = home?.join(COMPOSE_HOME_FILE_NAME);
    if path.exists() {
        return Some(path);
    }
    let locale = std::env::var("LC_CTYPE")
        .or_else(|_| std::env::var("LANG"))
        .unwrap_or_else(|_| COMPOSE_DEFAULT_LOCALE.to_owned());
    for variant in locale_variants(&locale) {
        if variant.starts_with(COMPOSE_BUILTIN_LOCALE_PREFIX)
            || variant.starts_with(COMPOSE_DEFAULT_LOCALE)
        {
            break;
        }
        let system = COMPOSE_SYSTEM_LOCALES.iter().any(|language| {
            let prefix = variant.get(..language.len());
            prefix.is_some_and(|prefix| prefix.eq_ignore_ascii_case(language))
        });
        let path = std::path::Path::new(COMPOSE_X11_LOCALE_DIRECTORY)
            .join(&variant)
            .join(COMPOSE_FILE_NAME);
        if system && path.exists() {
            return Some(path);
        }
    }
    None
}

// GLib's g_get_locale_variants: language_TERRITORY.CODESET@MODIFIER combinations, most specific
// first, dropping codeset before territory before modifier.
fn locale_variants(locale: &str) -> Vec<String> {
    let underscore = locale.find('_');
    let dot_from = underscore.unwrap_or(0);
    let dot = locale[dot_from..].find('.').map(|index| index + dot_from);
    let at_from = dot.or(underscore).unwrap_or(0);
    let at = locale[at_from..].find('@').map(|index| index + at_from);
    let codeset_end = at.unwrap_or(locale.len());
    let territory_end = dot.unwrap_or(codeset_end);
    let language = &locale[..underscore.unwrap_or(territory_end)];
    let territory = underscore.map_or("", |start| &locale[start..territory_end]);
    let codeset = dot.map_or("", |start| &locale[start..codeset_end]);
    let modifier = at.map_or("", |start| &locale[start..]);
    let mut mask = 0;
    for (component, present) in [
        (LOCALE_CODESET_COMPONENT, dot.is_some()),
        (LOCALE_TERRITORY_COMPONENT, underscore.is_some()),
        (LOCALE_MODIFIER_COMPONENT, at.is_some()),
    ] {
        if present {
            mask |= component;
        }
    }
    (0..=mask)
        .rev()
        .filter(|variant| variant & !mask == 0)
        .map(|variant| {
            let mut text = language.to_owned();
            for (component, part) in [
                (LOCALE_TERRITORY_COMPONENT, territory),
                (LOCALE_CODESET_COMPONENT, codeset),
                (LOCALE_MODIFIER_COMPONENT, modifier),
            ] {
                if variant & component != 0 {
                    text.push_str(part);
                }
            }
            text
        })
        .collect()
}

impl SimpleImClass {
    fn bell(&self) {
        self.bells.set(self.bells.get().saturating_add(1));
    }

    fn changed(&self, context: &ImContext, start: bool, end: bool) -> Result<(), ImError> {
        if start {
            context.emit_preedit_start()?;
        }
        context.emit_preedit_changed()?;
        if end {
            context.emit_preedit_end()?;
        }
        Ok(())
    }

    // Clears the compose state; preedit-changed and preedit-end follow when it was active.
    fn clear(&self, context: &ImContext, also_pending_keys: bool) -> Result<(), ImError> {
        let state = self.state.take();
        if state.active() || also_pending_keys && !state.keys.is_empty() {
            self.changed(context, false, true)?;
        }
        Ok(())
    }

    fn commit_text(&self, context: &ImContext, text: &str) -> Result<(), ImError> {
        self.clear(context, true)?;
        context.emit_commit(text)
    }

    // Starts the compose preedit when the first sequence key arrives.
    fn begin_compose(&self) -> bool {
        !std::mem::replace(&mut self.state.borrow_mut().compose, true)
    }

    fn update_hex(&self) {
        let mut state = self.state.borrow_mut();
        let number = state.keys.iter().try_fold(0_u32, |number, key| {
            crate::keysym::keyval_to_unicode(*key)
                .and_then(|value| value.to_digit(16))
                .and_then(|digit| number.checked_mul(16)?.checked_add(digit))
        });
        state.tentative = number
            .and_then(char::from_u32)
            .filter(|value| *value != '\0')
            .map(|value| (state.keys.len(), value.to_string()));
    }

    fn tentative(&self) -> Option<(usize, String)> {
        self.state.borrow().tentative.clone()
    }

    fn filter_key(
        &self,
        context: &ImContext,
        key: u32,
        pressed: bool,
        modifiers: u32,
    ) -> Result<bool, ImError> {
        let (active, hex, dropped, count) = {
            let state = self.state.borrow();
            let active = state.hex || state.compose;
            (active, state.hex, state.modifiers_dropped, state.keys.len())
        };
        if !pressed {
            let releasing = matches!(
                key,
                IM_KEY_SHIFT_LEFT | IM_KEY_SHIFT_RIGHT | IM_KEY_CONTROL_LEFT | IM_KEY_CONTROL_RIGHT
            );
            if !(hex && releasing) {
                return Ok(active);
            }
            if let Some((_, text)) = self.tentative() {
                self.commit_text(context, &text)?;
            } else if count == 0 {
                self.state.borrow_mut().modifiers_dropped = true;
            } else {
                self.bell();
                self.reset(context)?;
            }
            return Ok(true);
        }
        let modifier_key = crate::keysym::keyval_name(key)
            .is_some_and(|name| MODIFIER_KEY_NAMES.contains(&name.as_str()));
        if key == 0 || modifier_key {
            return Ok(active);
        }
        let hex_mask = self.policy.primary_accelerator | crate::accelerator::ACCEL_SHIFT;
        let hex_modifiers = (hex && dropped) || modifiers & hex_mask == hex_mask;
        let start = key == u32::from(b'U');
        let end = matches!(
            key,
            IM_COMPOSE_SPACE | IM_KEY_KP_SPACE | IM_KEY_RETURN | IM_KEY_ISO_ENTER | IM_KEY_KP_ENTER
        );
        let digit =
            crate::keysym::keyval_to_unicode(key).is_some_and(|value| value.is_ascii_hexdigit());
        if (!hex_modifiers
            || (count > 0 && !hex)
            || (!hex && !start)
            || (hex && !digit && !start && !end && key != IM_KEY_ESCAPE && key != IM_KEY_BACKSPACE))
            && modifiers & self.policy.no_text_input != 0
        {
            return Ok(active);
        }
        if key == IM_KEY_BACKSPACE && (hex && hex_modifiers || !hex && count > 0) {
            let ended = {
                let mut state = self.state.borrow_mut();
                if state.keys.pop().is_none() {
                    state.hex = false;
                }
                if !state.hex && state.keys.is_empty() {
                    state.compose = false;
                }
                !state.hex && state.keys.is_empty()
            };
            if hex {
                self.update_hex();
            }
            self.changed(context, false, ended)?;
            return Ok(true);
        }
        if hex_modifiers && start {
            if hex {
                if let Some((_, text)) = self.tentative() {
                    self.commit_text(context, &text)?;
                } else {
                    if count > 0 {
                        self.bell();
                    }
                    self.state.take();
                }
            }
            *self.state.borrow_mut() = SimpleComposeState {
                hex: true,
                ..SimpleComposeState::default()
            };
            self.changed(context, true, false)?;
            return Ok(true);
        }
        if hex {
            if key == IM_KEY_ESCAPE {
                self.reset(context)?;
                return Ok(true);
            }
            if digit && count < MAX_IM_HEX_DIGITS {
                self.state.borrow_mut().keys.push(key);
                self.update_hex();
            } else if !end {
                self.bell();
                return Ok(true);
            }
            if end && !self.state.borrow().keys.is_empty() {
                if let Some((_, text)) = self.tentative() {
                    self.commit_text(context, &text)?;
                } else {
                    self.bell();
                    self.reset(context)?;
                }
            } else {
                self.changed(context, false, false)?;
            }
            return Ok(true);
        }
        if count >= MAX_IM_COMPOSE_KEYS {
            self.bell();
            self.reset(context)?;
            return Ok(true);
        }
        self.state.borrow_mut().keys.push(key);
        let keys = self.state.borrow().keys.clone();
        let found = self.tables.lookup(&keys).or_else(|| builtin_lookup(&keys));
        if let Some((finished, text)) = found {
            let start = self.begin_compose();
            if finished {
                if start {
                    context.emit_preedit_start()?;
                }
                if let Some(text) = text {
                    self.commit_text(context, &text)?;
                }
            } else {
                if let Some(text) = text {
                    self.state.borrow_mut().tentative = Some((keys.len(), text));
                }
                self.changed(context, start, false)?;
            }
            return Ok(true);
        }
        match compose_dead_keys(&keys)? {
            DeadKeyComposition::Pending => {
                let start = self.begin_compose();
                self.changed(context, start, false)?;
                return Ok(true);
            }
            DeadKeyComposition::Commit(value) => {
                if self.begin_compose() {
                    context.emit_preedit_start()?;
                }
                self.commit_text(context, &value.to_string())?;
                return Ok(true);
            }
            DeadKeyComposition::Unmatched => {}
        }
        if let Some((length, text)) = self.tentative() {
            self.commit_text(context, &text)?;
            for replay in keys.iter().skip(length) {
                self.filter_key(context, *replay, true, modifiers)?;
            }
            return Ok(true);
        }
        if self.recover_dead_keys(context, &keys)? {
            return Ok(true);
        }
        if keys.len() > 1 {
            self.bell();
            self.reset(context)?;
            return Ok(true);
        }
        self.state.borrow_mut().keys.clear();
        match crate::keysym::keyval_to_unicode(key)
            .filter(|value| !value.is_control() && *value != '\0')
        {
            Some(value) => {
                self.commit_text(context, &value.to_string())?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    // Unmatched dead-key sequences commit their spacing marks, as GTK does.
    fn recover_dead_keys(&self, context: &ImContext, keys: &[u32]) -> Result<bool, ImError> {
        let count = keys.iter().take_while(|key| is_dead_key(**key)).count();
        if keys.len() <= 1 || count + 1 < keys.len() {
            return Ok(false);
        }
        let mut text = String::new();
        if count == keys.len() {
            append_dead_key_display(&mut text, keys[0]);
            self.commit_text(context, &text)?;
            {
                let mut state = self.state.borrow_mut();
                state.keys = keys[1..].to_vec();
                state.compose = true;
            }
            self.changed(context, true, false)?;
        } else {
            for key in &keys[..count] {
                append_dead_key_display(&mut text, *key);
            }
            if let Some(value) = crate::keysym::keyval_to_unicode(keys[count])
                .filter(|value| *value != '\0' && *value != ' ' && !value.is_control())
            {
                text.push(value);
            }
            self.commit_text(context, &text)?;
        }
        Ok(true)
    }
}

impl ImContextClass for SimpleImClass {
    fn filter_keypress(&self, context: &ImContext, event: &GdkEvent) -> Result<bool, ImError> {
        use crate::gdk_event::GdkEventType;
        let kind = event.get_event_type();
        if !matches!(kind, GdkEventType::KeyPress | GdkEventType::KeyRelease) {
            return Ok(false);
        }
        let Some(key) = event.get_keyval() else {
            return Ok(false);
        };
        let modifiers = event.get_state().unwrap_or(0);
        self.filter_key(context, key, kind == GdkEventType::KeyPress, modifiers)
    }

    fn reset(&self, context: &ImContext) -> Result<(), ImError> {
        self.clear(context, false)
    }

    fn get_preedit_string(&self, _context: &ImContext) -> Result<ImPreedit, ImError> {
        let state = self.state.borrow();
        let mut text = String::new();
        if state.hex {
            text.push('u');
            text.extend(
                state
                    .keys
                    .iter()
                    .filter_map(|key| crate::keysym::keyval_to_unicode(*key)),
            );
        } else if let (true, Some((_, tentative))) = (state.compose, &state.tentative) {
            text.push_str(tentative);
        } else if state.compose {
            for (index, key) in state.keys.iter().enumerate() {
                if *key == IM_COMPOSE_MULTI_KEY {
                    if index > 0 || state.keys.len() == 1 {
                        text.push('·');
                    }
                } else if is_dead_key(*key) {
                    append_dead_key_display(&mut text, *key);
                } else if let Some(value) = crate::keysym::keyval_to_unicode(*key) {
                    text.push(value);
                }
            }
        }
        let mut attributes = Vec::new();
        if !text.is_empty() {
            let mut style = crate::text_attributes::TextTagStyle::default();
            style.values.underline = crate::text_attributes::TextUnderline::Single;
            style.set_enabled(crate::text_attributes::TextAttributeKey::Underline, true);
            attributes.push(ImPreeditAttribute {
                start_byte: 0,
                end_byte: text.len(),
                style,
            });
        }
        Ok(ImPreedit {
            cursor_characters: text.chars().count(),
            text,
            attributes,
        })
    }
}

/// GTK's ids of its built-in contexts, which get_context_id reports.
const IM_SIMPLE_CONTEXT_ID: &str = "gtk-im-context-simple";
const IM_NONE_CONTEXT_ID: &str = "gtk-im-context-none";
/// The input method menu's row for gtk-im-context-none (C_("input method menu", "None")).
const IM_NONE_MENU_LABEL: &str = "None";
/// Short spellings accepted in module lists and requests.
const IM_SIMPLE_CONTEXT_ALIAS: &str = "simple";
const IM_NONE_CONTEXT_ALIAS: &str = "none";

pub type ImModuleFactory = dyn Fn() -> Result<ImContext, ImError>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImModuleInfo {
    pub id: String,
    pub name: String,
}

struct ImModuleRegistryInner {
    modules: RefCell<Vec<(ImModuleInfo, Rc<ImModuleFactory>)>>,
    system: RefCell<String>,
    selected: RefCell<Option<String>>,
}

#[derive(Clone)]
pub struct ImModuleRegistry(Rc<ImModuleRegistryInner>);

impl ImModuleRegistry {
    /// A registry whose simple module uses the given compose tables, without default discovery.
    pub fn new(compose: ImComposeRegistry) -> Self {
        Self::with_simple_factory(Rc::new(move || {
            let policy = ImComposeKeyPolicy::default();
            Ok(ImContextSimple::with_registry(compose.clone(), policy).context())
        }))
    }

    /// The thread's shared registry, as GTK's process-wide module list; ImMulticontext::default
    /// uses it and its simple module creates ImContextSimple::new contexts.
    pub fn get_default() -> Self {
        DEFAULT_MODULE_REGISTRY.with(Clone::clone)
    }

    fn with_simple_factory(simple: Rc<ImModuleFactory>) -> Self {
        let registry = Self(Rc::new(ImModuleRegistryInner {
            modules: RefCell::new(Vec::new()),
            system: RefCell::new(IM_SIMPLE_CONTEXT_ID.to_owned()),
            selected: RefCell::new(None),
        }));
        registry
            .register(IM_SIMPLE_CONTEXT_ID, "Simple", simple)
            .expect("static simple module metadata is valid");
        registry
    }

    pub fn register(
        &self,
        id: &str,
        name: &str,
        factory: Rc<ImModuleFactory>,
    ) -> Result<(), ImError> {
        validate_module_id(id)?;
        validate_text(name)?;
        let mut modules = self.0.modules.borrow_mut();
        if name.is_empty() || modules.iter().any(|(info, _)| info.id == id) {
            return Err(ImError::InvalidText);
        }
        let info = ImModuleInfo {
            id: id.to_owned(),
            name: name.to_owned(),
        };
        modules.push((info, factory));
        Ok(())
    }

    /// Modules sorted by display name, then id.
    pub fn modules(&self) -> Vec<ImModuleInfo> {
        let mut modules: Vec<_> = self
            .0
            .modules
            .borrow()
            .iter()
            .map(|(info, _)| info.clone())
            .collect();
        modules.sort_by(|left, right| (&left.name, &left.id).cmp(&(&right.name, &right.id)));
        modules
    }

    pub fn set_system_context_id(&self, id: &str) -> Result<(), ImError> {
        validate_module_id(id)?;
        *self.0.system.borrow_mut() = id.to_owned();
        Ok(())
    }

    pub fn system_context_id(&self) -> String {
        self.0.system.borrow().clone()
    }

    /// GTK's default id: the selected one, else the first known GTK_IM_MODULE entry, else the
    /// system id.
    pub fn default_context_id(&self) -> String {
        let selected = self.0.selected.borrow().clone();
        selected
            .or_else(|| {
                let list = std::env::var(GTK_IM_MODULE_ENVIRONMENT).ok()?;
                self.lookup_context_id(&list, IM_MODULE_LIST_SEPARATOR)
            })
            .unwrap_or_else(|| self.system_context_id())
    }

    pub fn select_default_context(&self, id: Option<&str>) -> Result<(), ImError> {
        if let Some(id) = id {
            validate_module_id(id)?;
        }
        *self.0.selected.borrow_mut() = id.map(str::to_owned);
        Ok(())
    }

    /// GTK's module-list lookup: the first entry naming the simple or none context (GTK or
    /// short spelling) or a registered module wins.
    pub fn lookup_context_id(&self, list: &str, separator: char) -> Option<String> {
        let modules = self.0.modules.borrow();
        list.split(separator).find_map(|entry| match entry {
            IM_SIMPLE_CONTEXT_ID | IM_SIMPLE_CONTEXT_ALIAS => Some(IM_SIMPLE_CONTEXT_ID.to_owned()),
            IM_NONE_CONTEXT_ID | IM_NONE_CONTEXT_ALIAS => Some(IM_NONE_CONTEXT_ID.to_owned()),
            entry => modules
                .iter()
                .any(|(info, _)| info.id == entry)
                .then(|| entry.to_owned()),
        })
    }

    // Unknown ids fall back to the simple module; "none" creates no delegate.
    fn create(&self, id: &str) -> Result<Option<ImContext>, ImError> {
        if id == IM_NONE_CONTEXT_ID || id == IM_NONE_CONTEXT_ALIAS {
            return Ok(None);
        }
        let factory = {
            let modules = self.0.modules.borrow();
            let find = |id: &str| modules.iter().find(|(info, _)| info.id == id);
            find(id)
                .or_else(|| find(IM_SIMPLE_CONTEXT_ID))
                .map(|(_, factory)| factory.clone())
        };
        factory.map(|factory| factory()).transpose()
    }
}

impl Default for ImModuleRegistry {
    fn default() -> Self {
        Self::with_simple_factory(Rc::new(|| Ok(ImContextSimple::new().context())))
    }
}

fn validate_module_id(id: &str) -> Result<(), ImError> {
    validate_text(id)?;
    if id.is_empty() {
        return Err(ImError::InvalidText);
    }
    Ok(())
}

// Dropping the binding disconnects the forwarding handlers from the delegate.
struct ImSlaveBinding {
    source: ImContext,
    handlers: Vec<HandlerId>,
}

impl Drop for ImSlaveBinding {
    fn drop(&mut self) {
        for handler in self.handlers.drain(..) {
            self.source.disconnect(handler);
        }
    }
}

struct ImModuleMenuRow {
    item: crate::menu::RadioMenuItem,
    handler: HandlerId,
}

impl Drop for ImModuleMenuRow {
    fn drop(&mut self) {
        self.item.item().disconnect(self.handler);
    }
}

struct ImModuleMenu {
    shell: crate::menu::WeakMenuShell,
    rows: Vec<ImModuleMenuRow>,
}

struct MultiImClass {
    registry: ImModuleRegistry,
    owner: RefCell<WeakImContext>,
    requested: RefCell<Option<String>>,
    effective: RefCell<Option<String>>,
    slave: RefCell<Option<ImSlaveBinding>>,
    window: RefCell<Option<GdkDeviceWindow>>,
    cursor: Cell<Option<GdkRectangle>>,
    focus: Cell<bool>,
    use_preedit: Cell<bool>,
    property_handler: Cell<Option<HandlerId>>,
    menus: RefCell<Vec<ImModuleMenu>>,
    // Set while a delegate is being created so its setup callbacks reuse it.
    changing: Cell<bool>,
}

impl Drop for MultiImClass {
    fn drop(&mut self) {
        let owner = self.owner.get_mut().upgrade();
        if let (Some(owner), Some(handler)) = (owner, self.property_handler.take()) {
            owner.disconnect(handler);
        }
    }
}

#[derive(Clone)]
pub struct ImMulticontext {
    context: ImContext,
    class: Rc<MultiImClass>,
}

impl std::ops::Deref for ImMulticontext {
    type Target = ImContext;
    fn deref(&self) -> &ImContext {
        &self.context
    }
}

/// gtk_im_multicontext_new: follows the thread's shared module registry.
impl Default for ImMulticontext {
    fn default() -> Self {
        Self::new(ImModuleRegistry::get_default())
    }
}

impl ImMulticontext {
    pub fn new(registry: ImModuleRegistry) -> Self {
        let class = Rc::new(MultiImClass {
            registry,
            owner: RefCell::new(WeakImContext(Weak::new())),
            requested: RefCell::new(None),
            effective: RefCell::new(None),
            slave: RefCell::new(None),
            window: RefCell::new(None),
            cursor: Cell::new(None),
            focus: Cell::new(false),
            use_preedit: Cell::new(true),
            property_handler: Cell::new(None),
            menus: RefCell::new(Vec::new()),
            changing: Cell::new(false),
        });
        let context = ImContext::with_class(class.clone());
        *class.owner.borrow_mut() = context.downgrade();
        *context.0.multicontext.borrow_mut() = Rc::downgrade(&class);
        let weak = Rc::downgrade(&class);
        let handler = context.connect_property_changed(move |property| {
            if let Some(slave) = weak.upgrade().and_then(|class| class.slave()) {
                slave.set_property(*property);
            }
        });
        class.property_handler.set(Some(handler));
        Self { context, class }
    }

    pub fn context(&self) -> ImContext {
        self.context.clone()
    }

    pub fn registry(&self) -> ImModuleRegistry {
        self.class.registry.clone()
    }

    pub fn get_context_id(&self) -> Option<String> {
        self.class.effective.borrow().clone()
    }

    /// Resets the current delegate, then drops it; the next use creates the requested module.
    pub fn set_context_id(&self, id: Option<&str>) -> Result<(), ImError> {
        if let Some(id) = id {
            validate_text(id)?;
        }
        if let Some(slave) = self.class.ensure_slave(&self.context)? {
            slave.reset()?;
        }
        *self.class.requested.borrow_mut() = id.map(str::to_owned);
        self.class.detach(&self.context, false)
    }

    /// Appends GTK's System and None rows, then the built-in Simple row and the other modules by
    /// name (_gtk_im_module_list keeps Simple first); activation selects the row's module.
    pub fn append_menuitems(&self, shell: &crate::menu::MenuShell) -> Result<usize, ImError> {
        self.class.menus.borrow_mut().retain(|menu| {
            menu.shell
                .upgrade()
                .is_some_and(|shell| !shell.widget().is_destroyed())
        });
        let modules = self.class.registry.modules();
        let system_id = self.class.registry.system_context_id();
        let system_label = match modules.iter().find(|module| module.id == system_id) {
            Some(module) => format!("System ({})", module.name),
            None => "System".to_owned(),
        };
        let mut targets = vec![
            (None, system_label),
            (
                Some(IM_NONE_CONTEXT_ID.to_owned()),
                IM_NONE_MENU_LABEL.to_owned(),
            ),
        ];
        let (simple, others): (Vec<_>, Vec<_>) = modules
            .into_iter()
            .partition(|module| module.id == IM_SIMPLE_CONTEXT_ID);
        targets.extend(
            simple
                .into_iter()
                .chain(others)
                .map(|module| (Some(module.id), module.name)),
        );
        let mut rows = Vec::new();
        let mut member: Option<crate::menu::RadioMenuItem> = None;
        for (id, name) in targets {
            let item = crate::menu::RadioMenuItem::new_with_label(member.as_ref(), &name)
                .map_err(source)?;
            if self.class.requested.borrow().as_deref() == id.as_deref() {
                item.check().set_active(true).map_err(source)?;
            }
            item.item()
                .widget()
                .set_visible(true)
                .map_err(ImError::Widget)?;
            let weak = Rc::downgrade(&self.class);
            let weak_shell = shell.downgrade();
            let handler = item.item().connect_activate(move |item| {
                let (Some(class), Some(shell)) = (weak.upgrade(), weak_shell.upgrade()) else {
                    return;
                };
                let in_shell = item
                    .parent_shell()
                    .is_some_and(|parent| parent.id() == shell.id());
                if shell.widget().is_destroyed() || !in_shell {
                    return;
                }
                let active = class
                    .menus
                    .borrow()
                    .iter()
                    .flat_map(|menu| &menu.rows)
                    .find(|row| row.item.item().id() == item.id())
                    .is_some_and(|row| row.item.check().get_active());
                let Some(owner) = class.owner.borrow().upgrade().filter(|_| active) else {
                    return;
                };
                let multi = ImMulticontext {
                    context: owner.clone(),
                    class: class.clone(),
                };
                owner.record(multi.set_context_id(id.as_deref()));
            });
            rows.push(ImModuleMenuRow {
                item: item.clone(),
                handler,
            });
            shell.append(item.item()).map_err(source)?;
            member.get_or_insert(item);
        }
        let count = rows.len();
        self.class.menus.borrow_mut().push(ImModuleMenu {
            shell: shell.downgrade(),
            rows,
        });
        Ok(count)
    }
}

impl MultiImClass {
    fn effective_id(&self) -> String {
        let requested = self.requested.borrow().clone();
        requested.unwrap_or_else(|| self.registry.default_context_id())
    }

    fn slave(&self) -> Option<ImContext> {
        self.slave
            .borrow()
            .as_ref()
            .map(|binding| binding.source.clone())
    }

    fn detach(&self, context: &ImContext, reset: bool) -> Result<(), ImError> {
        if let (true, Some(slave)) = (reset, self.slave()) {
            slave.reset()?;
        }
        let previous = self.slave.replace(None);
        if previous.is_some() {
            drop(previous);
            context.emit_preedit_changed()?;
        }
        Ok(())
    }

    fn ensure_slave(&self, context: &ImContext) -> Result<Option<ImContext>, ImError> {
        if self.changing.get() {
            return Ok(self.slave());
        }
        let id = self.effective_id();
        let replacing = self.effective.borrow().as_deref() != Some(id.as_str());
        if !replacing {
            if let Some(slave) = self.slave() {
                return Ok(Some(slave));
            }
        }
        self.changing.set(true);
        let result = self.create_slave(context, &id, replacing);
        self.changing.set(false);
        if result.is_err() {
            drop(self.slave.replace(None));
        }
        result
    }

    fn create_slave(
        &self,
        context: &ImContext,
        id: &str,
        replacing: bool,
    ) -> Result<Option<ImContext>, ImError> {
        if replacing {
            self.detach(context, true)?;
        }
        *self.effective.borrow_mut() = Some(id.to_owned());
        let Some(slave) = self.registry.create(id)? else {
            return Ok(None);
        };
        let mut cursor = Some(slave.clone());
        while let Some(current) = cursor {
            if current.shares_context_with(context) {
                return Err(ImError::Source("cyclic input-module delegation".into()));
            }
            cursor = current
                .0
                .multicontext
                .borrow()
                .upgrade()
                .and_then(|next| next.slave());
        }
        let owner = self.owner.borrow().clone();
        let mut handlers = Vec::new();
        for kind in [
            PreeditSignal::Start,
            PreeditSignal::End,
            PreeditSignal::Changed,
        ] {
            let owner = owner.clone();
            let forward = move |_: &()| {
                if let Some(owner) = owner.upgrade() {
                    owner.record(owner.emit_preedit(kind));
                }
            };
            handlers.push(match kind {
                PreeditSignal::Start => slave.connect_preedit_start(forward),
                PreeditSignal::End => slave.connect_preedit_end(forward),
                PreeditSignal::Changed => slave.connect_preedit_changed(forward),
            });
        }
        let forward = owner.clone();
        handlers.push(slave.connect_commit(move |text| {
            if let Some(owner) = forward.upgrade() {
                owner.record(owner.emit_commit(text));
            }
        }));
        let forward = owner.clone();
        handlers.push(slave.connect_retrieve_surrounding(move |_| {
            forward.upgrade().is_some_and(|owner| {
                owner.retrieve_surrounding().unwrap_or_else(|error| {
                    owner.0.error.replace(Some(error));
                    false
                })
            })
        }));
        let forward = owner;
        handlers.push(slave.connect_delete_surrounding(move |request| {
            forward.upgrade().is_some_and(|owner| {
                let deleted =
                    owner.delete_surrounding(request.offset_characters, request.count_characters);
                deleted.unwrap_or_else(|error| {
                    owner.0.error.replace(Some(error));
                    false
                })
            })
        }));
        *self.slave.borrow_mut() = Some(ImSlaveBinding {
            source: slave.clone(),
            handlers,
        });
        for name in ["input-purpose", "input-hints"] {
            slave.set_property(context.property(name)?);
        }
        if !self.use_preedit.get() {
            slave.set_use_preedit(false)?;
        }
        let window = self.window.borrow().clone();
        if let Some(window) = window {
            slave.set_client_window(Some(&window))?;
        }
        if let Some(cursor) = self.cursor.get() {
            slave.set_cursor_location(cursor)?;
        }
        if self.focus.get() {
            slave.focus_in()?;
        }
        Ok(Some(slave))
    }
}

impl ImContextClass for MultiImClass {
    fn set_client_window(
        &self,
        context: &ImContext,
        window: Option<&GdkDeviceWindow>,
    ) -> Result<(), ImError> {
        *self.window.borrow_mut() = window.cloned();
        if let Some(slave) = self.ensure_slave(context)? {
            slave.set_client_window(window)?;
        }
        Ok(())
    }

    fn get_preedit_string(&self, context: &ImContext) -> Result<ImPreedit, ImError> {
        match self.ensure_slave(context)? {
            Some(slave) => slave.get_preedit_string(),
            None => Ok(ImPreedit::default()),
        }
    }

    // Without a delegate ("none"), printable unmodified key presses commit directly.
    fn filter_keypress(&self, context: &ImContext, event: &GdkEvent) -> Result<bool, ImError> {
        if let Some(slave) = self.ensure_slave(context)? {
            return slave.filter_keypress(event);
        }
        let no_text = crate::accelerator::ACCEL_CONTROL | crate::accelerator::ACCEL_ALT;
        if event.get_event_type() != crate::gdk_event::GdkEventType::KeyPress
            || event.get_state().unwrap_or(0) & no_text != 0
        {
            return Ok(false);
        }
        let printable = event
            .get_keyval()
            .and_then(crate::keysym::keyval_to_unicode)
            .filter(|value| !value.is_control() && *value != '\0');
        let Some(value) = printable else {
            return Ok(false);
        };
        context.emit_commit(&value.to_string())?;
        Ok(true)
    }

    fn focus_in(&self, context: &ImContext) -> Result<(), ImError> {
        let slave = self.ensure_slave(context)?;
        self.focus.set(true);
        slave.map_or(Ok(()), |slave| slave.focus_in())
    }

    fn focus_out(&self, context: &ImContext) -> Result<(), ImError> {
        let slave = self.ensure_slave(context)?;
        self.focus.set(false);
        slave.map_or(Ok(()), |slave| slave.focus_out())
    }

    fn reset(&self, context: &ImContext) -> Result<(), ImError> {
        self.ensure_slave(context)?
            .map_or(Ok(()), |slave| slave.reset())
    }

    fn set_cursor_location(
        &self,
        context: &ImContext,
        rectangle: GdkRectangle,
    ) -> Result<(), ImError> {
        let slave = self.ensure_slave(context)?;
        self.cursor.set(Some(rectangle));
        slave.map_or(Ok(()), |slave| slave.set_cursor_location(rectangle))
    }

    fn set_use_preedit(&self, context: &ImContext, enabled: bool) -> Result<(), ImError> {
        let slave = self.ensure_slave(context)?;
        self.use_preedit.set(enabled);
        slave.map_or(Ok(()), |slave| slave.set_use_preedit(enabled))
    }

    fn set_surrounding(
        &self,
        context: &ImContext,
        text: &str,
        cursor_bytes: usize,
    ) -> Result<(), ImError> {
        let Some(slave) = self.ensure_slave(context)? else {
            return Ok(());
        };
        let cursor = i32::try_from(cursor_bytes).map_err(|_| ImError::InvalidCursor)?;
        slave.set_surrounding(text, -1, cursor)
    }

    fn get_surrounding(&self, context: &ImContext) -> Result<Option<ImSurrounding>, ImError> {
        self.ensure_slave(context)?
            .map_or(Ok(None), |slave| slave.get_surrounding())
    }
}
