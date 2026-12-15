//! Module: hex_toolkit.text_view
//! Purpose: Own a buffer-backed text view with editable actions and shaped layout.
//! Created: 2026-10-27
//! Architecture: The buffer and IM context drive run-last editable actions; the display body
//! shapes text spans with explicit services or ones derived from the inherited text environment.
//! Realized views own a widget window with text and border child windows holding the children;
//! bidi feeds Pango-style cursor geometry. GtkScrollable adjustments scroll the text window.
//! Clipboard and popup requests run as cancellable futures on a MainContext; retirement cancels.
//! A missing buffer is created lazily. It never opens display or input services.
//! Provenance: GTK3.24.52 gtktextview.c, LGPL-2.0-or-later; independent Rust model.

use crate::adjustment::Adjustment;
use crate::alignment::Alignment;
use crate::clipboard::Clipboard;
use crate::context::{MainContext, TaskId};
use crate::entry::{EntryDeleteType, EntryInputHints, EntryInputPurpose, EntryMovementStep};
use crate::event_controller::EventControllerKey;
use crate::gdk_event::{GdkEvent, GdkEventMask};
use crate::gdk_window::GdkWindow;
use crate::geometry::GdkRectangle;
use crate::identity::OwnerId;
use crate::im_context::{ImContext, ImProperty};
use crate::signal::{HandlerId, Signal};
use crate::text_attributes::{
    TextAttributeFontProvider, TextAttributeWrap, TextAttributes, TextAttributesValues,
    TextFontDescription, TextJustification, TextTabArray,
};
use crate::text_buffer::{
    TextBuffer, TextBufferClipboardError, TextBufferClipboardRequest, TextChildAnchor,
    TextEmbeddedObject, TextIter, TextMarkGravity, TextMarkHandle,
};
use crate::text_layout::{
    ShapedTextLayout, ShapedTextLayoutOptions, TEXT_TAB_DEFAULT_SPACES, TextTabStops,
};
use crate::viewport::ViewportScrollPolicy;
use crate::widget::{Label, WidgetChange, WidgetError, WidgetNativeError, WidgetState};
use crate::widget_layout::WidgetLayoutAxis;
use crate::widget_object::{OwnedWidget, WidgetObject};
use std::cell::{Cell, RefCell};
use std::future::Future;
use std::pin::Pin;
use std::rc::{Rc, Weak};

const TAB_KEYVAL: u32 = 0xff09;
const TEXT_VIEW_PIXEL_ROUND_OFFSET: f64 = 0.5;
// GTK SPACE_FOR_CURSOR: room after the widest line so the cursor stays visible.
const TEXT_VIEW_SPACE_FOR_CURSOR: f64 = 1.0;
const TEXT_VIEW_MENU_KEYVAL: u32 = 0xff67;
const TEXT_VIEW_F7_KEYVAL: u32 = 0xffc4;
const TEXT_VIEW_F10_KEYVAL: u32 = 0xffc7;
const TEXT_VIEW_POPUP_IGNORED_MODIFIERS: u32 =
    crate::accelerator::ACCEL_LOCK | crate::accelerator::ACCEL_MOD2;
const TEXT_VIEW_NOTIFY_DETAILS: &[&str] = &[
    "buffer",
    "im-module",
    "populate-all",
    "accepts-tab",
    "cursor-visible",
    "editable",
    "overwrite",
    "monospace",
    "zoom",
    "wrap-mode",
    "justification",
    "tabs",
    "input-purpose",
    "input-hints",
    "top-margin",
    "bottom-margin",
    "left-margin",
    "right-margin",
    "indent",
    "pixels-above-lines",
    "pixels-below-lines",
    "pixels-inside-wrap",
    "hadjustment",
    "vadjustment",
    "hscroll-policy",
    "vscroll-policy",
];

#[derive(Debug)]
pub enum TextViewError {
    Widget(WidgetError),
    Source(String),
    InvalidProperty,
    InvalidValue,
    /// A request was cancelled or its event is no longer available.
    StaleOperation,
    Clipboard(TextBufferClipboardError),
}

impl std::fmt::Display for TextViewError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "text view: {self:?}")
    }
}

impl std::error::Error for TextViewError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error),
            Self::Clipboard(error) => Some(error),
            _ => None,
        }
    }
}

fn source(error: impl std::fmt::Debug) -> TextViewError {
    TextViewError::Source(format!("{error:?}"))
}

impl From<WidgetError> for TextViewError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum TextViewAction {
    Backspace,
    CopyClipboard,
    CutClipboard,
    PasteClipboard,
    InsertEmoji,
    PopulatePopup,
    SetAnchor,
    ToggleOverwrite,
    ToggleCursorVisible,
    SelectAll,
}

#[derive(Clone)]
pub struct TextViewActionRequest {
    pub view: TextView,
    pub select: bool,
}

#[derive(Clone)]
pub enum TextViewPropertyValue {
    /// Reads always hold a buffer; writing None unbinds it until the next lazy creation.
    Buffer(Option<TextBuffer>),
    Bool(bool),
    Number(i32),
    Wrap(TextAttributeWrap),
    Justification(TextJustification),
    Tabs(Option<TextTabArray>),
    Purpose(EntryInputPurpose),
    Hints(EntryInputHints),
    ImModule(Option<String>),
    /// GtkScrollable hadjustment/vadjustment; writing None installs a fresh zero adjustment.
    Adjustment(Option<Adjustment>),
    ScrollPolicy(ViewportScrollPolicy),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextViewLayer {
    Below,
    Above,
    BelowText,
    AboveText,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextViewScrollStep {
    Steps,
    Pages,
    Ends,
    HorizontalSteps,
    HorizontalPages,
    HorizontalEnds,
}

#[derive(Clone)]
pub struct TextViewViewportRequest {
    pub view: TextView,
    pub step: TextViewScrollStep,
    pub count: i32,
}

/// Run-last action signal: ordinary handlers, the class default, then after handlers. A handler
/// may stop the innermost emission; nested emissions have their own stop flag.
struct ActionSignal<T> {
    before: Signal<T>,
    after: Signal<T>,
    stops: RefCell<Vec<Rc<Cell<bool>>>>,
}

impl<T> ActionSignal<T> {
    fn new(before: Signal<T>) -> Self {
        Self {
            before,
            after: Signal::new(),
            stops: RefCell::new(Vec::new()),
        }
    }

    fn stop(&self) -> bool {
        self.stops.borrow().last().is_some_and(|stopped| {
            stopped.set(true);
            true
        })
    }

    fn run(
        &self,
        value: &T,
        default: impl FnOnce() -> Result<(), TextViewError>,
    ) -> Result<(), TextViewError> {
        self.run_with(value, Rc::new(Cell::new(false)), default)
    }

    fn run_with(
        &self,
        value: &T,
        stopped: Rc<Cell<bool>>,
        default: impl FnOnce() -> Result<(), TextViewError>,
    ) -> Result<(), TextViewError> {
        self.stops.borrow_mut().push(stopped.clone());
        let after = self.after.snapshot_ids();
        let before = self.before.snapshot_ids();
        self.before
            .emit_in(value, &before, |_, ()| false, || stopped.get());
        let result = if stopped.get() { Ok(()) } else { default() };
        if !stopped.get() {
            self.after
                .emit_in(value, &after, |_, ()| false, || stopped.get());
        }
        self.stops.borrow_mut().pop();
        result
    }

    fn connect(&self, after: bool, callback: impl Fn(&T) + 'static) -> HandlerId {
        if after {
            self.after.connect(callback)
        } else {
            self.before.connect(callback)
        }
    }

    fn disconnect(&self, handler: HandlerId) -> bool {
        self.before.disconnect(handler) || self.after.disconnect(handler)
    }

    fn disconnect_all(&self) {
        self.before.disconnect_all();
        self.after.disconnect_all();
    }
}

pub trait TextViewClass {
    /// Custom layers can be relative to the window instead of the buffer.
    fn scrolls_with_text(&self) -> bool {
        false
    }

    fn move_viewport(&self, request: &TextViewViewportRequest) -> Result<(), TextViewError> {
        request
            .view
            .move_viewport_default(request.step, request.count)
    }

    fn move_cursor(&self, request: &TextViewMoveRequest) -> Result<(), TextViewError> {
        request
            .view
            .move_cursor_default(request.step, request.count, request.extend_selection)
    }

    fn delete_from_cursor(&self, request: &TextViewDeleteRequest) -> Result<(), TextViewError> {
        request
            .view
            .delete_from_cursor_default(request.kind, request.count)
    }

    fn extend_selection(
        &self,
        request: &TextViewExtendSelectionRequest,
    ) -> Result<bool, TextViewError> {
        request.view.extend_selection_default(request)
    }

    fn draw_layer(
        &self,
        _view: &TextView,
        _layer: TextViewLayer,
        _layout: &TextViewStyledLayout,
        _fills: &mut Vec<crate::vector_render::VectorFill>,
    ) -> Result<(), TextViewError> {
        Ok(())
    }

    fn create_buffer(&self, _view: &TextView) -> Result<TextBuffer, TextViewError> {
        Ok(TextBuffer::new())
    }

    fn insert_at_cursor(&self, view: &TextView, text: &str) -> Result<(), TextViewError> {
        view.insert_at_cursor_default(text)
    }

    fn backspace(&self, view: &TextView) -> Result<(), TextViewError> {
        view.backspace_default()
    }

    fn toggle_overwrite(&self, view: &TextView) -> Result<(), TextViewError> {
        view.set_overwrite(!view.get_overwrite())
    }

    fn set_anchor(&self, view: &TextView) -> Result<(), TextViewError> {
        view.set_anchor_default()
    }

    fn copy_clipboard(&self, view: &TextView) -> Result<(), TextViewError> {
        view.schedule_clipboard(TextViewAction::CopyClipboard)
            .map(|_| ())
    }

    fn cut_clipboard(&self, view: &TextView) -> Result<(), TextViewError> {
        view.schedule_clipboard(TextViewAction::CutClipboard)
            .map(|_| ())
    }

    fn paste_clipboard(&self, view: &TextView) -> Result<(), TextViewError> {
        view.schedule_clipboard(TextViewAction::PasteClipboard)
            .map(|_| ())
    }

    fn insert_emoji(&self, view: &TextView) -> Result<(), TextViewError> {
        view.insert_emoji_default()
    }

    fn populate_popup(&self, _view: &TextView) -> Result<(), TextViewError> {
        Ok(())
    }

    fn populate_popup_content(&self, request: &TextViewPopupRequest) -> Result<(), TextViewError> {
        self.populate_popup(&request.view)
    }
}

struct DefaultTextViewClass;

impl TextViewClass for DefaultTextViewClass {
    fn scrolls_with_text(&self) -> bool {
        true
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextViewWindowType {
    Private,
    Widget,
    Text,
    Left,
    Right,
    Top,
    Bottom,
}

const BORDER_LEFT: usize = 0;
/// GTK's text window size before the first allocation (text_window_new(..., 200, 200)).
const TEXT_WINDOW_INITIAL_SIZE: i32 = 200;
/// A widget's size before any size_allocate and after unparent (which keeps the position).
const UNALLOCATED_SIZE: (i32, i32) = (1, 1);
const BORDER_RIGHT: usize = 1;
const BORDER_TOP: usize = 2;
const BORDER_BOTTOM: usize = 3;
// GTK's qdata key naming the text window type on its outer and bin GdkWindows, and the
// I-beam cursor name of a sensitive text window.
const TEXT_VIEW_WINDOW_QDATA: &str = "gtk-text-view-text-window";
const TEXT_VIEW_TEXT_CURSOR: &str = "text";
const TEXT_VIEW_CLIPBOARD_SELECTION: &str = "CLIPBOARD";
const TEXT_VIEW_PRIMARY_SELECTION: &str = "PRIMARY";
// Realization order of the text window and the four border windows.
const TEXT_VIEW_NATIVE_KINDS: [TextViewWindowType; 5] = [
    TextViewWindowType::Text,
    TextViewWindowType::Left,
    TextViewWindowType::Right,
    TextViewWindowType::Top,
    TextViewWindowType::Bottom,
];

fn axis_slot(axis: WidgetLayoutAxis) -> usize {
    match axis {
        WidgetLayoutAxis::Horizontal => 0,
        WidgetLayoutAxis::Vertical => 1,
    }
}

impl TextViewWindowType {
    fn border(self) -> Option<usize> {
        match self {
            Self::Left => Some(BORDER_LEFT),
            Self::Right => Some(BORDER_RIGHT),
            Self::Top => Some(BORDER_TOP),
            Self::Bottom => Some(BORDER_BOTTOM),
            _ => None,
        }
    }

    // Text and left/right windows scroll vertically; text and top/bottom windows horizontally.
    fn scrolls(self) -> (bool, bool) {
        (
            matches!(self, Self::Text | Self::Top | Self::Bottom),
            matches!(self, Self::Text | Self::Left | Self::Right),
        )
    }
}

#[derive(Clone)]
enum TextViewChildPosition {
    Anchor(TextChildAnchor),
    Window {
        window: TextViewWindowType,
        x: i32,
        y: i32,
    },
}

struct TextViewChild {
    body: OwnedWidget,
    state: WidgetState,
    owner: OwnerId,
    position: RefCell<TextViewChildPosition>,
    handler: Cell<Option<HandlerId>>,
}

impl TextViewChild {
    // Anchored children live in the text window.
    fn window_type(&self) -> TextViewWindowType {
        match &*self.position.borrow() {
            TextViewChildPosition::Anchor(_) => TextViewWindowType::Text,
            TextViewChildPosition::Window { window, .. } => *window,
        }
    }

    fn is_anchored(&self) -> bool {
        matches!(&*self.position.borrow(), TextViewChildPosition::Anchor(_))
    }

    fn has_anchor(&self, anchor: &TextChildAnchor) -> bool {
        matches!(
            &*self.position.borrow(),
            TextViewChildPosition::Anchor(current) if current.id() == anchor.id()
        )
    }

    fn detach(&self) {
        if let Some(handler) = self.handler.take() {
            self.state.disconnect_changed(handler);
        }
        if let TextViewChildPosition::Anchor(anchor) = &*self.position.borrow() {
            anchor.unregister_widget(self.owner);
        }
        self.state.release_container_parent(self.owner);
    }
}

impl Drop for TextViewChild {
    fn drop(&mut self) {
        self.detach();
    }
}

impl TextView {
    pub fn add_child_at_anchor(
        &self,
        child: OwnedWidget,
        anchor: &TextChildAnchor,
    ) -> Result<(), TextViewError> {
        self.get_buffer()
            .iter_at_child_anchor(anchor)
            .map_err(source)?;
        self.admit_child(child, TextViewChildPosition::Anchor(anchor.clone()))
    }

    /// Places a child at window coordinates; children of scrollable windows move with scrolling.
    pub fn add_child_in_window(
        &self,
        child: OwnedWidget,
        window: TextViewWindowType,
        x: i32,
        y: i32,
    ) -> Result<(), TextViewError> {
        if window == TextViewWindowType::Private {
            return Err(TextViewError::InvalidValue);
        }
        self.admit_child(child, TextViewChildPosition::Window { window, x, y })
    }

    fn admit_child(
        &self,
        body: OwnedWidget,
        position: TextViewChildPosition,
    ) -> Result<(), TextViewError> {
        let state = body.widget_state();
        let transition = state.prepare_parent_transition(Some(&self.widget()))?;
        let owner = OwnerId::new();
        state.claim_container_parent(owner, &self.widget())?;
        if let TextViewChildPosition::Anchor(anchor) = &position {
            anchor.register_widget(owner, &body);
        }
        let held = match &position {
            TextViewChildPosition::Anchor(_) => TextViewWindowType::Text,
            TextViewChildPosition::Window { window, .. } => *window,
        };
        if self.widget().get_realized() && !state.get_realized() {
            state
                .set_parent_window(
                    self.get_window(held)
                        .filter(|_| held != TextViewWindowType::Widget),
                )
                .map_err(source)?;
        }
        let child = Rc::new(TextViewChild {
            body,
            state: state.clone(),
            owner,
            position: RefCell::new(position),
            handler: Cell::new(None),
        });
        let weak = self.downgrade();
        let handler = state.connect_changed(move |change| {
            let Some(view) = weak.upgrade() else { return };
            let result = match change {
                WidgetChange::Destroyed => view.remove_child_by_owner(owner).map(drop),
                WidgetChange::Visible(_) | WidgetChange::Layout(_) => {
                    view.invalidate_layout();
                    view.widget().queue_resize().map_err(Into::into)
                }
                _ => Ok(()),
            };
            view.record(result);
        })?;
        child.handler.set(Some(handler));
        self.0.children.borrow_mut().push(child);
        self.invalidate_layout();
        transition.publish_now().map_err(source)?;
        self.widget().queue_resize()?;
        self.widget().queue_draw()?;
        Ok(())
    }

    fn child_for(&self, widget: &WidgetState) -> Option<Rc<TextViewChild>> {
        self.0
            .children
            .borrow()
            .iter()
            .find(|child| child.state.shares_state_with(widget))
            .cloned()
    }

    pub fn move_child(&self, widget: &WidgetState, x: i32, y: i32) -> Result<(), TextViewError> {
        let child = self.child_for(widget).ok_or(TextViewError::InvalidValue)?;
        {
            let mut position = child.position.borrow_mut();
            let TextViewChildPosition::Window {
                x: old_x, y: old_y, ..
            } = &mut *position
            else {
                return Err(TextViewError::InvalidValue);
            };
            if (*old_x, *old_y) == (x, y) {
                return Ok(());
            }
            *old_x = x;
            *old_y = y;
        }
        if child.state.is_visible() && self.widget().is_visible() {
            child.state.queue_resize()?;
        }
        Ok(())
    }

    pub fn remove_child(&self, widget: &WidgetState) -> Result<Option<OwnedWidget>, TextViewError> {
        match self.child_for(widget) {
            Some(child) => self.remove_child_by_owner(child.owner),
            None => Ok(None),
        }
    }

    fn remove_child_by_owner(&self, owner: OwnerId) -> Result<Option<OwnedWidget>, TextViewError> {
        let child = self
            .0
            .children
            .borrow()
            .iter()
            .find(|child| child.owner == owner)
            .cloned();
        let Some(child) = child else {
            return Ok(None);
        };
        let transition = if child.state.is_destroyed() {
            None
        } else {
            Some(child.state.prepare_parent_transition(None)?)
        };
        self.0
            .children
            .borrow_mut()
            .retain(|current| !Rc::ptr_eq(current, &child));
        child.detach();
        self.invalidate_layout();
        if let Some(transition) = transition {
            transition.publish_now().map_err(source)?;
        }
        self.widget().queue_resize()?;
        self.widget().queue_draw()?;
        Ok(Some(child.body.clone()))
    }

    fn retire_all_children(&self) {
        let children = std::mem::take(&mut *self.0.children.borrow_mut());
        for child in &children {
            child.detach();
            child.state.destroy();
        }
    }

    fn prune_anchor_children(&self) -> Result<(), TextViewError> {
        let Some(buffer) = self.bound_buffer() else {
            return Ok(());
        };
        let owners: Vec<_> = self
            .0
            .children
            .borrow()
            .iter()
            .filter_map(|child| match &*child.position.borrow() {
                TextViewChildPosition::Anchor(anchor)
                    if buffer.iter_at_child_anchor(anchor).is_err() =>
                {
                    Some(child.owner)
                }
                _ => None,
            })
            .collect();
        for owner in owners {
            if let Some(body) = self.remove_child_by_owner(owner)? {
                body.widget_state().destroy();
            }
        }
        Ok(())
    }
}

struct TextViewWidgetClass(RefCell<WeakTextView>);

impl TextViewWidgetClass {
    // GTK size_request: the text body request plus the border windows along the axis; a
    // constraint first loses the border windows across it.
    fn measure(
        &self,
        axis: crate::widget_layout::WidgetLayoutAxis,
        for_size: i32,
    ) -> crate::widget_layout::WidgetAxisSize {
        let Some(view) = self.0.borrow().upgrade() else {
            return crate::widget_layout::WidgetAxisSize {
                minimum: 0,
                natural: 0,
            };
        };
        let borders = view.0.state.borrow().borders;
        let (along, across) = match axis {
            WidgetLayoutAxis::Horizontal => (
                borders[BORDER_LEFT] + borders[BORDER_RIGHT],
                borders[BORDER_TOP] + borders[BORDER_BOTTOM],
            ),
            WidgetLayoutAxis::Vertical => (
                borders[BORDER_TOP] + borders[BORDER_BOTTOM],
                borders[BORDER_LEFT] + borders[BORDER_RIGHT],
            ),
        };
        let for_size = if for_size < 0 {
            for_size
        } else {
            (for_size - across).max(0)
        };
        match view.0.alignment.widget().preferred_axis(axis, for_size) {
            Ok(size) if size.minimum >= 0 && size.natural >= 0 => {
                crate::widget_layout::WidgetAxisSize {
                    minimum: size.minimum.saturating_add(along),
                    natural: size.natural.saturating_add(along),
                }
            }
            Ok(size) => size,
            Err(error) => {
                view.record(Err(source(error)));
                crate::widget_layout::WidgetAxisSize {
                    minimum: -1,
                    natural: -1,
                }
            }
        }
    }
}

impl crate::widget::WidgetClass for TextViewWidgetClass {
    fn can_draw_directly(&self) -> bool {
        true
    }

    /// GObject dispose disconnects every handler: the keybinding, input and popup signals die
    /// with the view, also mid-emission.
    fn retire_signal_handlers(&self, _widget: &WidgetState) {
        if let Some(view) = self.0.borrow().upgrade() {
            let inner = &view.0;
            inner.insert.disconnect_all();
            inner.move_viewport.disconnect_all();
            inner.move_cursor.disconnect_all();
            inner.delete_cursor.disconnect_all();
            inner.extend_selection.disconnect_all();
            inner.preedit_changed.disconnect_all();
            inner.populate_popup.disconnect_all();
            for signal in inner.actions.values() {
                signal.disconnect_all();
            }
        }
    }

    fn get_request_mode(&self, _: &WidgetState) -> crate::widget_layout::WidgetRequestMode {
        crate::widget_layout::WidgetRequestMode::HeightForWidth
    }

    fn get_preferred_width(&self, _: &WidgetState) -> crate::widget_layout::WidgetAxisSize {
        self.measure(crate::widget_layout::WidgetLayoutAxis::Horizontal, -1)
    }

    fn get_preferred_height(&self, _: &WidgetState) -> crate::widget_layout::WidgetAxisSize {
        self.measure(crate::widget_layout::WidgetLayoutAxis::Vertical, -1)
    }

    fn get_preferred_height_for_width(
        &self,
        _: &WidgetState,
        width: i32,
    ) -> crate::widget_layout::WidgetAxisSize {
        self.measure(crate::widget_layout::WidgetLayoutAxis::Vertical, width)
    }

    fn realize(&self, _: &WidgetState) -> Result<(), WidgetNativeError> {
        self.0
            .borrow()
            .upgrade()
            .ok_or(WidgetNativeError::StaleOperation)?
            .realize_native()
    }

    fn map<'a>(&'a self, _: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let view = self
                .0
                .borrow()
                .upgrade()
                .ok_or(WidgetNativeError::StaleOperation)?;
            view.map_native().await
        })
    }

    // A child lives in the bin window of its text or border window, at that window's area.
    fn raster_child_window_origin(
        &self,
        _: &WidgetState,
        child: &WidgetState,
    ) -> Option<crate::widget::WidgetWindowOrigin> {
        let view = self.0.borrow().upgrade()?;
        let area = view.window_area(view.child_window_type(child)).ok()?;
        Some(crate::widget::WidgetWindowOrigin {
            x: area.x,
            y: area.y,
        })
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(widget.unmap_container_default())
    }

    // GTK resets the text window cursor on every state change; only sensitivity alters it.
    fn state_flags_changed(&self, change: &crate::widget::WidgetStateFlagsChange) {
        let insensitive = crate::widget::WidgetStateFlags::INSENSITIVE;
        if change.previous.contains(insensitive) == change.current.contains(insensitive) {
            return;
        }
        if let Some(view) = self.0.borrow().upgrade() {
            if change.widget.get_realized() {
                view.record(view.sync_text_cursor().map_err(source));
            }
        }
    }

    fn unrealize<'a>(
        &'a self,
        widget: &'a WidgetState,
    ) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            match self.0.borrow().upgrade() {
                Some(view) => view.unrealize_native().await,
                None => widget.unrealize_default().await,
            }
        })
    }

    // GTK size_allocate: the widget and text windows follow the allocation, the text body fills
    // the text window in its coordinates, then the children are placed.
    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: GdkRectangle,
        _: i32,
    ) -> Result<(), crate::widget::WidgetClassError> {
        let Some(view) = self.0.borrow().upgrade() else {
            return Err(crate::widget::WidgetClassError::StaleOperation);
        };
        widget.size_allocate_default(allocation)?;
        view.configure_natives()
            .map_err(|error| crate::widget::WidgetClassError::Native(Box::new(error)))?;
        let failed = |error| {
            view.record(Err(error));
            crate::widget::WidgetClassError::InvalidRequest
        };
        let text = view.window_area(TextViewWindowType::Text).map_err(failed)?;
        view.0
            .alignment
            .widget()
            .size_allocate_with_baseline(GdkRectangle { x: 0, y: 0, ..text }, -1)?;
        view.allocate_children().map_err(failed)
    }

    fn draw(&self, draw: &crate::widget::WidgetDraw) -> bool {
        let Some(view) = self.0.borrow().upgrade() else {
            return false;
        };
        let result = view.draw_children(draw);
        let drawn = result.is_ok();
        view.record(result);
        drawn
    }

    fn scroll_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        let Some(view) = self.0.borrow().upgrade() else {
            return false;
        };
        view.handle_standalone_scroll(&event.event)
    }
}

struct TextViewSelectionClipboard {
    buffer: Option<TextBuffer>,
    clipboard: Clipboard,
}

impl Drop for TextViewSelectionClipboard {
    fn drop(&mut self) {
        if let Some(buffer) = &self.buffer {
            let _ = buffer.remove_selection_clipboard(&self.clipboard);
        }
    }
}

struct TextViewPrimaryInput {
    gesture: crate::gesture::GestureMultiPress,
    handler: HandlerId,
}

impl Drop for TextViewPrimaryInput {
    fn drop(&mut self) {
        self.gesture.disconnect(self.handler);
        let _ = self.gesture.controller().detach();
    }
}

struct BufferBinding {
    buffer: TextBuffer,
    handler: HandlerId,
}

impl Drop for BufferBinding {
    fn drop(&mut self) {
        self.buffer.disconnect_changed(self.handler);
    }
}

// Margins are ordered top, bottom, left, right; border window sizes use the BORDER_* indices.
struct State {
    buffer: Option<BufferBinding>,
    attributes: TextAttributesValues,
    margins: [i32; 4],
    borders: [i32; 4],
    accepts_tab: bool,
    cursor_visible: bool,
    overwrite: bool,
    monospace: bool,
    preedit: String,
    im_module: Option<String>,
    populate_all: bool,
}

// One GtkScrollable axis: the bound adjustment and its value-changed handler.
struct TextViewScrollAxis {
    adjustment: Adjustment,
    handler: HandlerId,
}

impl Drop for TextViewScrollAxis {
    fn drop(&mut self) {
        self.adjustment.disconnect_value_changed(self.handler);
    }
}

// GTK GtkTextWindow: an outer window at the area inside the widget window and a bin window at
// its origin that receives input and holds the children; get_window returns the bin window.
struct TextViewNativeWindow {
    kind: TextViewWindowType,
    outer: GdkWindow,
    bin: GdkWindow,
}

struct Inner {
    widget: WidgetState,
    child_owner: OwnerId,
    children: RefCell<Vec<Rc<TextViewChild>>>,
    alignment: Alignment,
    cursor: Label,
    context: ImContext,
    im_handlers: RefCell<Vec<HandlerId>>,
    im_cursor_updating: Cell<bool>,
    state: RefCell<State>,
    class: Rc<dyn TextViewClass>,
    insert: ActionSignal<String>,
    move_viewport: ActionSignal<TextViewViewportRequest>,
    move_cursor: ActionSignal<TextViewMoveRequest>,
    delete_cursor: ActionSignal<TextViewDeleteRequest>,
    extend_selection: Signal<TextViewExtendSelectionRequest, bool>,
    actions: std::collections::BTreeMap<TextViewAction, ActionSignal<TextViewActionRequest>>,
    preedit_changed: Signal<String>,
    // GTK's virtual cursor x and y, valid while the insertion iterator stays where it was set.
    virtual_cursor: Cell<Option<(TextIter, [Option<f64>; 2])>>,
    scroll_axes: RefCell<[Option<TextViewScrollAxis>; 2]>,
    scroll_policies: crate::viewport::ScrollablePolicies,
    // GTK priv->width/height: laid-out content plus the cursor column and vertical margins.
    content_size: Cell<[f64; 2]>,
    native: RefCell<Vec<TextViewNativeWindow>>,
    error: RefCell<Option<TextViewError>>,
    key_controller: RefCell<Option<EventControllerKey>>,
    primary_input: RefCell<Option<TextViewPrimaryInput>>,
    display: WidgetState,
    render_services: RefCell<Option<Rc<TextViewRenderServices>>>,
    styled_layout: RefCell<Option<Rc<TextViewStyledLayout>>>,
    clipboard_services: RefCell<Option<TextViewClipboardServices>>,
    selection_clipboard: RefCell<Option<TextViewSelectionClipboard>>,
    // The selection clipboard is the widget PRIMARY bound at realize, released at unrealize.
    realized_primary: Cell<bool>,
    clipboard_tasks: RefCell<Vec<TextViewClipboardTask>>,
    clipboard_completed: Signal<TextViewClipboardCompletion>,
    lifecycle_handler: Cell<Option<HandlerId>>,
    /// The text window's last allocated size: GTK starts it at 200x200 and keeps it while the
    /// widget is unallocated (never allocated, or unparented).
    viewport_only: Cell<bool>,
    // Advances when buffer text, tags or embedded content change. Mark and
    // selection moves are compared directly, so the caret can move without relayout.
    layout_epoch: Cell<u64>,
    paragraph_cache: RefCell<ParagraphCache>,
    last_frame: RefCell<Option<TextFrame>>,
    // One pending frame tick that damages the rows an edit or caret move changed.
    rows_tick: Cell<bool>,
    text_window_size: Cell<(i32, i32)>,
    /// GTK's first validation sized the adjustments (from the text window, 200x200 before any
    /// allocation); an allocation does it too.
    first_validated: Cell<bool>,
    blink: RefCell<Option<crate::cursor_blink::CursorBlink>>,
    blink_explicit: Cell<bool>,
    blink_settings_handler: Cell<Option<HandlerId>>,
    popup_cancel: RefCell<Rc<Cell<bool>>>,
    popup_task: RefCell<Option<TextViewPopupTask>>,
    popup: RefCell<Option<Rc<TextViewPopup>>>,
    populate_popup: ActionSignal<TextViewPopupRequest>,
    pending_scroll: RefCell<Option<TextViewPendingScroll>>,
    emoji_chooser: RefCell<Option<TextViewEmojiChooser>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(handler) = self.lifecycle_handler.take() {
            self.widget.disconnect_changed(handler);
        }
        if let Some(handler) = self.blink_settings_handler.take() {
            self.widget.disconnect_settings_changed(handler);
        }
        if let Some(controller) = self.key_controller.get_mut().take() {
            let _ = controller.controller().detach();
        }
        for handler in self.im_handlers.get_mut().drain(..) {
            self.context.disconnect(handler);
        }
        self.alignment
            .widget()
            .release_container_parent(self.child_owner);
        self.alignment.widget().destroy();
        self.cursor.widget().destroy();
        self.widget.destroy();
    }
}

#[derive(Clone)]
pub struct TextView(Rc<Inner>);

#[derive(Clone)]
pub struct WeakTextView(Weak<Inner>);

// Hands the event runtime's timers to the caret blink when the view joins a runtime.
struct TextViewBlinkController(WeakTextView);

impl crate::event_controller::EventControllerClass for TextViewBlinkController {
    fn set_runtime_timing(
        &self,
        _controller: &crate::event_controller::EventController,
        service: crate::context::WeakRuntimeTimingService,
    ) -> Result<(), crate::event_controller::ControllerError> {
        if let Some(view) = self.0.upgrade() {
            let result = view.bind_cursor_blink_service(service);
            view.record(result);
        }
        Ok(())
    }
}

impl WeakTextView {
    pub fn upgrade(&self) -> Option<TextView> {
        self.0.upgrade().map(TextView)
    }
}

impl WidgetObject for TextView {
    fn value_interfaces(&self) -> crate::widget_object::WidgetValueInterfaces {
        crate::widget_object::WidgetValueInterfaces {
            text_buffer: Some(self.get_buffer()),
            ..Default::default()
        }
    }

    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        Ok(self
            .0
            .children
            .borrow()
            .iter()
            .rev()
            .map(|child| child.body.clone())
            .collect())
    }

    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        let mut children = self.show_all_children()?;
        children.push(OwnedWidget::new(self.0.alignment.clone()));
        Ok(children)
    }

    fn scrollable(&self) -> Option<&dyn crate::viewport::Scrollable> {
        Some(self)
    }
}

// GtkScrollable: a parent ScrolledWindow drives the view through these adjustments, and the
// border windows are the edges that do not scroll (gtk_text_view_get_border).
impl crate::viewport::Scrollable for TextView {
    fn scroll_adjustment(&self, axis: WidgetLayoutAxis) -> Adjustment {
        self.adjustment(axis)
    }

    fn set_scroll_adjustment(
        &self,
        axis: WidgetLayoutAxis,
        adjustment: Option<Adjustment>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        Ok(self.set_adjustment(axis, adjustment)?)
    }

    fn scroll_policy(&self, axis: WidgetLayoutAxis) -> ViewportScrollPolicy {
        self.0.scroll_policies.get(axis)
    }

    fn scroll_border(&self) -> Option<crate::widget_paint::WidgetPaintPadding> {
        let borders = self.0.state.borrow().borders;
        let side = |index: usize| borders[index].max(0) as u32;
        Some(crate::widget_paint::WidgetPaintPadding {
            left: side(BORDER_LEFT),
            top: side(BORDER_TOP),
            right: side(BORDER_RIGHT),
            bottom: side(BORDER_BOTTOM),
        })
    }
}

fn replace_if_changed<T: PartialEq>(slot: &mut T, value: T) -> bool {
    if *slot == value {
        false
    } else {
        *slot = value;
        true
    }
}

impl TextView {
    pub fn new() -> Result<Self, TextViewError> {
        Self::with_class(
            None,
            crate::im_context::ImMulticontext::default().context(),
            Rc::new(DefaultTextViewClass),
        )
    }

    pub fn new_with_buffer(buffer: TextBuffer) -> Result<Self, TextViewError> {
        Self::with_class(
            Some(buffer),
            crate::im_context::ImMulticontext::default().context(),
            Rc::new(DefaultTextViewClass),
        )
    }

    pub fn with_input_registry(
        buffer: Option<TextBuffer>,
        registry: &crate::im_context::ImModuleRegistry,
    ) -> Result<Self, TextViewError> {
        Self::with_class(
            buffer,
            crate::im_context::ImMulticontext::new(registry.clone()).context(),
            Rc::new(DefaultTextViewClass),
        )
    }

    pub fn with_class(
        buffer: Option<TextBuffer>,
        context: ImContext,
        class: Rc<dyn TextViewClass>,
    ) -> Result<Self, TextViewError> {
        let display_class = Rc::new(TextViewDisplayClass(RefCell::new(
            WeakTextView(Weak::new()),
        )));
        let display = WidgetState::with_class(display_class.clone());
        display.set_visible(true)?;
        let alignment = Alignment::new(0.0, 0.0, 1.0, 1.0).map_err(source)?;
        alignment
            .set_child(Some(OwnedWidget::new(display.clone())))
            .map_err(source)?;
        alignment.widget().set_visible(true)?;
        let widget_class = Rc::new(TextViewWidgetClass(RefCell::new(WeakTextView(Weak::new()))));
        let widget =
            WidgetState::with_builtin_class(widget_class.clone(), "GtkTextView", "textview");
        widget.set_can_focus(true)?;
        widget.set_has_window(true).map_err(source)?;
        let child_owner = OwnerId::new();
        alignment
            .widget()
            .claim_container_parent(child_owner, &widget)?;
        let actions: std::collections::BTreeMap<_, _> = [
            TextViewAction::Backspace,
            TextViewAction::CopyClipboard,
            TextViewAction::CutClipboard,
            TextViewAction::PasteClipboard,
            TextViewAction::InsertEmoji,
            TextViewAction::PopulatePopup,
            TextViewAction::SetAnchor,
            TextViewAction::ToggleOverwrite,
            TextViewAction::ToggleCursorVisible,
            TextViewAction::SelectAll,
        ]
        .into_iter()
        .map(|kind| (kind, ActionSignal::new(Signal::new())))
        .collect();
        let view = Self(Rc::new(Inner {
            widget,
            child_owner,
            children: RefCell::new(Vec::new()),
            alignment,
            cursor: Label::new("|"),
            context,
            im_handlers: RefCell::new(Vec::new()),
            im_cursor_updating: Cell::new(false),
            state: RefCell::new(State {
                buffer: None,
                attributes: TextAttributesValues::default(),
                margins: [0; 4],
                borders: [0; 4],
                accepts_tab: true,
                cursor_visible: true,
                overwrite: false,
                monospace: false,
                preedit: String::new(),
                im_module: None,
                populate_all: false,
            }),
            class,
            insert: ActionSignal::new(Signal::new()),
            move_viewport: ActionSignal::new(Signal::new()),
            move_cursor: ActionSignal::new(Signal::new()),
            delete_cursor: ActionSignal::new(Signal::new()),
            extend_selection: Signal::new(),
            actions,
            preedit_changed: Signal::new(),
            virtual_cursor: Cell::new(None),
            scroll_axes: RefCell::new([None, None]),
            scroll_policies: crate::viewport::ScrollablePolicies::default(),
            content_size: Cell::new([0.0; 2]),
            native: RefCell::new(Vec::new()),
            error: RefCell::new(None),
            key_controller: RefCell::new(None),
            primary_input: RefCell::new(None),
            display,
            render_services: RefCell::new(None),
            styled_layout: RefCell::new(None),
            clipboard_services: RefCell::new(None),
            selection_clipboard: RefCell::new(None),
            realized_primary: Cell::new(false),
            clipboard_tasks: RefCell::new(Vec::new()),
            clipboard_completed: Signal::new(),
            lifecycle_handler: Cell::new(None),
            viewport_only: Cell::new(false),
            layout_epoch: Cell::new(0),
            paragraph_cache: RefCell::default(),
            last_frame: RefCell::new(None),
            rows_tick: Cell::new(false),
            text_window_size: Cell::new((TEXT_WINDOW_INITIAL_SIZE, TEXT_WINDOW_INITIAL_SIZE)),
            first_validated: Cell::new(false),
            blink: RefCell::new(None),
            blink_explicit: Cell::new(false),
            blink_settings_handler: Cell::new(None),
            popup_cancel: RefCell::new(Rc::new(Cell::new(false))),
            popup_task: RefCell::new(None),
            popup: RefCell::new(None),
            populate_popup: ActionSignal::new(Signal::new()),
            pending_scroll: RefCell::new(None),
            emoji_chooser: RefCell::new(None),
        }));
        let weak = view.downgrade();
        view.widget()
            .set_owned_body_capture(move || weak.upgrade().map(OwnedWidget::new))?;
        display_class.0.replace(view.downgrade());
        widget_class.0.replace(view.downgrade());
        let weak = view.downgrade();
        let lifecycle = view.widget().connect_changed(move |change| {
            if let (WidgetChange::Destroyed, Some(view)) = (change, weak.upgrade()) {
                view.retire();
            }
        })?;
        view.0.lifecycle_handler.set(Some(lifecycle));
        let weak = view.downgrade();
        let settings_handler = view.widget().connect_settings_changed(move |_| {
            if let Some(view) = weak.upgrade() {
                view.record(view.refresh_cursor_blink());
            }
        })?;
        view.0.blink_settings_handler.set(Some(settings_handler));
        for axis in [WidgetLayoutAxis::Horizontal, WidgetLayoutAxis::Vertical] {
            view.bind_adjustment(axis, None)?;
        }
        // GTK's instance init asks the class for its default buffer even when a construct-time
        // buffer then replaces it.
        let buffer = match (buffer, view.0.class.clone().create_buffer(&view)) {
            (Some(given), _) => Some(given),
            (None, Ok(created)) => Some(created),
            (None, Err(error)) => {
                view.record(Err(error));
                None
            }
        };
        if buffer.is_some() {
            view.set_buffer(buffer)?;
        }
        view.connect_input_method();
        view.install_key_controller()?;
        view.install_primary_input()?;
        view.synchronize()?;
        Ok(view)
    }

    fn retire(&self) {
        drop(self.0.primary_input.borrow_mut().take());
        drop(self.0.blink.borrow_mut().take());
        drop(self.0.selection_clipboard.borrow_mut().take());
        self.retire_all_children();
        self.0.alignment.widget().destroy();
        self.cancel_pending_scroll();
        self.cancel_clipboard_requests();
        self.cancel_popup_request();
        let retired = self.0.popup.borrow_mut().take();
        if let Some(popup) = retired {
            popup.widget().destroy();
        }
    }

    fn connect_input_method(&self) {
        let context = &self.0.context;
        let weak = self.downgrade();
        let commit = context.connect_commit(move |text| {
            if let Some(view) = weak.upgrade() {
                view.record(view.commit_text(text));
            }
        });
        let weak = self.downgrade();
        let preedit = context.connect_preedit_changed(move |_| {
            if let Some(view) = weak.upgrade() {
                view.record(view.update_preedit());
            }
        });
        let weak = self.downgrade();
        let retrieve = context.connect_retrieve_surrounding(move |_| {
            weak.upgrade().is_some_and(|view| {
                let result = view.publish_surrounding();
                let published = result.is_ok();
                view.record(result);
                published
            })
        });
        let weak = self.downgrade();
        let delete = context.connect_delete_surrounding(move |request| {
            let Some(view) = weak.upgrade() else {
                return false;
            };
            let result =
                view.delete_surrounding(request.offset_characters, request.count_characters);
            let deleted = matches!(result, Ok(true));
            view.record(result.map(drop));
            deleted
        });
        self.0
            .im_handlers
            .borrow_mut()
            .extend([commit, preedit, retrieve, delete]);
    }

    fn update_preedit(&self) -> Result<(), TextViewError> {
        let preedit = self.0.context.get_preedit_string().map_err(source)?;
        self.0.state.borrow_mut().preedit = preedit.text.clone();
        self.synchronize()?;
        self.0.preedit_changed.emit(&preedit.text);
        Ok(())
    }

    fn install_key_controller(&self) -> Result<(), TextViewError> {
        let controller = EventControllerKey::new(&self.widget()).map_err(source)?;
        controller
            .set_im_context(Some(Rc::new(self.0.context.clone())))
            .map_err(source)?;
        let weak = self.downgrade();
        controller.connect_focus_in(move |_| {
            if let Some(view) = weak.upgrade() {
                if view.get_editable() {
                    view.record(view.0.context.focus_in().map_err(source));
                }
                view.record(view.refresh_cursor_blink());
            }
        });
        let weak = self.downgrade();
        controller.connect_focus_out(move |_| {
            if let Some(view) = weak.upgrade() {
                view.record(view.0.context.focus_out().map_err(source));
                view.record(view.refresh_cursor_blink());
            }
        });
        // gtk_text_view_key_press_event filters through the input method, chains up to
        // GtkWidget's handler (bubble controllers, then bindings) and handles the rest after.
        controller
            .controller()
            .run_as_class_handler(crate::event_controller::ClassHandlerSlot::BeforeChainUp);
        let bindings = EventControllerKey::new(&self.widget()).map_err(source)?;
        bindings
            .controller()
            .run_as_class_handler(crate::event_controller::ClassHandlerSlot::AfterChainUp);
        let weak = self.downgrade();
        bindings.connect_key_pressed(move |event| {
            let Some(view) = weak.upgrade() else {
                return false;
            };
            let Some(result) = view.key_pressed(event.keyval, event.state) else {
                return false;
            };
            let result = result.and_then(|()| view.reset_cursor_blink());
            let handled = result.is_ok();
            view.record(result);
            handled
        });
        *self.0.key_controller.borrow_mut() = Some(controller);
        crate::event_controller::EventController::with_class(
            &self.widget(),
            Rc::new(TextViewBlinkController(self.downgrade())),
        )
        .map_err(source)?;
        Ok(())
    }

    // Returns None for keys the view does not bind.
    fn key_pressed(&self, keyval: u32, state: u32) -> Option<Result<(), TextViewError>> {
        let control = state & crate::accelerator::ACCEL_CONTROL != 0;
        let extend = state & crate::accelerator::ACCEL_SHIFT != 0;
        if state & crate::accelerator::ACCEL_ALT != 0 {
            return None;
        }
        let plain = state & !TEXT_VIEW_POPUP_IGNORED_MODIFIERS;
        // The main keyboard often needs Shift for +. Accept = and keypad
        // equivalents too, while leaving AltGr and desktop shortcuts alone.
        if plain & !crate::accelerator::ACCEL_SHIFT == crate::accelerator::ACCEL_CONTROL {
            let zoom = self.get_zoom();
            let next = match keyval {
                0x2b | 0x3d | 0xffab => Some(zoom + 10),
                0x2d | 0xffad => Some(zoom - 10),
                0x30 | 0xffb0 => Some(100),
                _ => None,
            };
            if let Some(next) = next {
                return Some(self.set_zoom(next.clamp(25, 400)).and_then(|()| {
                    if self.get_editable() && self.widget().has_focus() {
                        self.scroll_mark_onscreen(self.get_buffer().insert_mark())?;
                    }
                    Ok(())
                }));
            }
        }
        let direction = |backward: u32| if keyval == backward { -1 } else { 1 };
        Some(match keyval {
            0x61 | 0x41 if control => self.emit_action(TextViewAction::SelectAll, !extend),
            0x63 | 0x43 if control => self.emit_action(TextViewAction::CopyClipboard, false),
            0x78 | 0x58 if control => self.emit_action(TextViewAction::CutClipboard, false),
            0x76 | 0x56 if control => self.emit_action(TextViewAction::PasteClipboard, false),
            TEXT_VIEW_MENU_KEYVAL if plain == 0 => self.schedule_popup(TextViewPopupKind::Menu),
            TEXT_VIEW_F10_KEYVAL if plain == crate::accelerator::ACCEL_SHIFT => {
                self.schedule_popup(TextViewPopupKind::Menu)
            }
            TEXT_VIEW_F7_KEYVAL if plain == 0 => {
                self.emit_action(TextViewAction::ToggleCursorVisible, false)
            }
            TAB_KEYVAL if self.get_accepts_tab() && !control => self.insert_at_cursor("\t"),
            0xff0d | 0xff8d if !control => self.insert_at_cursor("\n"),
            0xff08 if control => self.delete_from_cursor(
                if extend {
                    EntryDeleteType::ParagraphEnds
                } else {
                    EntryDeleteType::WordEnds
                },
                -1,
            ),
            0xff08 => self.emit_action(TextViewAction::Backspace, false),
            0xffff if extend && !control => self.emit_action(TextViewAction::CutClipboard, false),
            0xffff => self.delete_from_cursor(
                if control && extend {
                    EntryDeleteType::ParagraphEnds
                } else if control {
                    EntryDeleteType::WordEnds
                } else {
                    EntryDeleteType::Characters
                },
                1,
            ),
            0xff63 if control => self.emit_action(TextViewAction::CopyClipboard, false),
            0xff63 if extend => self.emit_action(TextViewAction::PasteClipboard, false),
            0xff63 => self.emit_action(TextViewAction::ToggleOverwrite, false),
            0xff51 | 0xff53 => self.move_cursor(
                if control {
                    EntryMovementStep::Words
                } else {
                    EntryMovementStep::LogicalPositions
                },
                direction(0xff51),
                extend,
            ),
            0xff52 | 0xff54 => self.move_cursor(
                if control {
                    EntryMovementStep::Paragraphs
                } else {
                    EntryMovementStep::DisplayLines
                },
                direction(0xff52),
                extend,
            ),
            0xff50 | 0xff57 => self.move_cursor(
                if control {
                    EntryMovementStep::BufferEnds
                } else {
                    EntryMovementStep::DisplayLineEnds
                },
                direction(0xff50),
                extend,
            ),
            0xff55 | 0xff56 => self.move_cursor(
                if control {
                    EntryMovementStep::HorizontalPages
                } else {
                    EntryMovementStep::Pages
                },
                direction(0xff55),
                extend,
            ),
            _ => return None,
        })
    }

    pub fn widget(&self) -> WidgetState {
        self.0.widget.clone()
    }

    pub fn downgrade(&self) -> WeakTextView {
        WeakTextView(Rc::downgrade(&self.0))
    }

    pub fn input_context(&self) -> ImContext {
        self.0.context.clone()
    }

    /// The bound buffer; an unbound view first creates and binds one via the class.
    pub fn get_buffer(&self) -> TextBuffer {
        if let Some(buffer) = self.bound_buffer() {
            return buffer;
        }
        let buffer = match self.0.class.clone().create_buffer(self) {
            Ok(buffer) => buffer,
            Err(error) => {
                self.record(Err(error));
                TextBuffer::new()
            }
        };
        let bound = self.set_buffer(Some(buffer));
        self.record(bound);
        self.bound_buffer().unwrap_or_default()
    }

    fn selection_clipboard(&self) -> Option<Clipboard> {
        self.0
            .selection_clipboard
            .borrow()
            .as_ref()
            .map(|binding| binding.clipboard.clone())
    }

    pub fn set_selection_clipboard(
        &self,
        clipboard: Option<Clipboard>,
    ) -> Result<(), TextViewError> {
        let unchanged = match (&self.selection_clipboard(), &clipboard) {
            (None, None) => true,
            (Some(current), Some(next)) => current.shares_identity(next),
            _ => false,
        };
        self.0.realized_primary.set(false);
        if !unchanged {
            self.bind_selection_clipboard(clipboard);
        }
        Ok(())
    }

    // GTK realize adds the widget PRIMARY clipboard to the buffer unless one is installed.
    fn bind_realized_primary(&self) {
        if self.selection_clipboard().is_some() {
            return;
        }
        if let Some(clipboard) = self.widget_clipboard(TEXT_VIEW_PRIMARY_SELECTION) {
            self.bind_selection_clipboard(Some(clipboard));
            self.0.realized_primary.set(true);
        }
    }

    fn bind_selection_clipboard(&self, clipboard: Option<Clipboard>) {
        drop(self.0.selection_clipboard.take());
        if let Some(clipboard) = clipboard {
            let buffer = self.bound_buffer();
            if let Some(buffer) = &buffer {
                buffer.add_selection_clipboard(&clipboard);
            }
            *self.0.selection_clipboard.borrow_mut() =
                Some(TextViewSelectionClipboard { buffer, clipboard });
        }
    }

    pub fn get_hadjustment(&self) -> Adjustment {
        self.first_validate();
        self.adjustment(WidgetLayoutAxis::Horizontal)
    }

    pub fn get_vadjustment(&self) -> Adjustment {
        self.first_validate();
        self.adjustment(WidgetLayoutAxis::Vertical)
    }

    /// GTK's first_validate_callback runs before any allocation and sizes the adjustments for
    /// the initial 200x200 text window; the first read of an unallocated view stands in for it.
    fn first_validate(&self) {
        if self.0.first_validated.replace(true) {
            return;
        }
        let width = f64::from(self.0.text_window_size.get().0);
        let result = match self.styled_layout(width) {
            Ok(layout) => self.update_adjustments(&layout),
            Err(_) => self
                .set_adjustment_values(WidgetLayoutAxis::Horizontal)
                .and_then(|()| self.set_adjustment_values(WidgetLayoutAxis::Vertical)),
        };
        self.record(result);
    }

    fn adjustment(&self, axis: WidgetLayoutAxis) -> Adjustment {
        self.0.scroll_axes.borrow()[axis_slot(axis)]
            .as_ref()
            .map(|bound| bound.adjustment.clone())
            .expect("text view axes are bound at construction")
    }

    /// gtk_text_view_set_hadjustment: None installs a fresh zero adjustment; the bound one is
    /// reconfigured for the current layout before hadjustment is notified.
    pub fn set_hadjustment(&self, adjustment: Option<Adjustment>) -> Result<(), TextViewError> {
        self.set_adjustment(WidgetLayoutAxis::Horizontal, adjustment)
    }

    pub fn set_vadjustment(&self, adjustment: Option<Adjustment>) -> Result<(), TextViewError> {
        self.set_adjustment(WidgetLayoutAxis::Vertical, adjustment)
    }

    fn set_adjustment(
        &self,
        axis: WidgetLayoutAxis,
        adjustment: Option<Adjustment>,
    ) -> Result<(), TextViewError> {
        if adjustment
            .as_ref()
            .is_some_and(|next| next.same_owner(&self.adjustment(axis)))
        {
            return Ok(());
        }
        self.bind_adjustment(axis, adjustment)?;
        self.set_adjustment_values(axis)?;
        self.notify(match axis {
            WidgetLayoutAxis::Horizontal => "hadjustment",
            WidgetLayoutAxis::Vertical => "vadjustment",
        });
        Ok(())
    }

    // Replaces one axis adjustment and its value-changed handler; the old handler is released.
    fn bind_adjustment(
        &self,
        axis: WidgetLayoutAxis,
        adjustment: Option<Adjustment>,
    ) -> Result<(), TextViewError> {
        let adjustment = match adjustment {
            Some(adjustment) => adjustment,
            None => Adjustment::new(0.0, 0.0, 0.0, 0.0, 0.0, 0.0).map_err(source)?,
        };
        let weak = self.downgrade();
        let handler = adjustment.connect_value_changed(move |_| {
            if let Some(view) = weak.upgrade() {
                view.record(view.scroll_value_changed());
            }
        });
        let retired =
            self.0.scroll_axes.borrow_mut()[axis_slot(axis)].replace(TextViewScrollAxis {
                adjustment,
                handler,
            });
        drop(retired);
        Ok(())
    }

    // Move child widgets and the input method before presenting the new offset.
    fn scroll_value_changed(&self) -> Result<(), TextViewError> {
        if !self.0.children.borrow().is_empty() {
            self.allocate_children()?;
        }
        if let Ok(layout) = self.layout_snapshot() {
            self.update_im_cursor_location(&layout)?;
        }
        self.queue_text_draw()
    }

    fn queue_text_draw(&self) -> Result<(), TextViewError> {
        // The text has its own native window. Scrolling a plain viewport
        // leaves the containing widget and border windows untouched.
        if self.0.viewport_only.get() && self.0.children.borrow().is_empty() {
            if let Some(bin) = self.get_window(TextViewWindowType::Text) {
                if bin.invalidate_backing().map_err(source)? {
                    return Ok(self
                        .widget()
                        .request_widget_phase(crate::frame_pacing::GdkFramePhase::Paint)?);
                }
            }
        }
        self.0.display.queue_draw()?;
        self.widget().queue_draw()?;
        Ok(())
    }

    pub fn get_hscroll_policy(&self) -> ViewportScrollPolicy {
        self.0.scroll_policies.get(WidgetLayoutAxis::Horizontal)
    }

    pub fn get_vscroll_policy(&self) -> ViewportScrollPolicy {
        self.0.scroll_policies.get(WidgetLayoutAxis::Vertical)
    }

    pub fn set_hscroll_policy(&self, policy: ViewportScrollPolicy) -> Result<(), TextViewError> {
        let widget = self.widget();
        Ok(self
            .0
            .scroll_policies
            .set(&widget, WidgetLayoutAxis::Horizontal, policy)?)
    }

    pub fn set_vscroll_policy(&self, policy: ViewportScrollPolicy) -> Result<(), TextViewError> {
        let widget = self.widget();
        Ok(self
            .0
            .scroll_policies
            .set(&widget, WidgetLayoutAxis::Vertical, policy)?)
    }

    /// GTK update_adjustments: the content is the layout plus the cursor column and the vertical
    /// margins; both adjustments are reconfigured for the text window.
    fn update_adjustments(&self, layout: &TextViewStyledLayout) -> Result<(), TextViewError> {
        let margins = self.0.state.borrow().margins;
        self.0.content_size.set([
            layout.width + TEXT_VIEW_SPACE_FOR_CURSOR,
            layout.height + f64::from(margins[0]) + f64::from(margins[1]),
        ]);
        self.set_adjustment_values(WidgetLayoutAxis::Horizontal)?;
        self.set_adjustment_values(WidgetLayoutAxis::Vertical)
    }

    /// GTK set_h/vadjustment_values: upper is the larger of the text window and the content,
    /// steps and pages are a tenth and nine tenths of the window; the value is clamped.
    fn set_adjustment_values(&self, axis: WidgetLayoutAxis) -> Result<(), TextViewError> {
        let text = self.window_area(TextViewWindowType::Text)?;
        let screen = f64::from(match axis {
            WidgetLayoutAxis::Horizontal => text.width,
            WidgetLayoutAxis::Vertical => text.height,
        });
        let content = self.0.content_size.get()[axis_slot(axis)];
        let adjustment = self.adjustment(axis);
        let old = adjustment.snapshot();
        let new = crate::adjustment::AdjustmentSnapshot {
            lower: 0.0,
            upper: screen.max(content),
            step_increment: screen * crate::viewport::VIEWPORT_STEP_FRACTION,
            page_increment: screen * crate::viewport::VIEWPORT_PAGE_FRACTION,
            page_size: screen,
            ..old
        };
        // Like GTK, signal only a range that changed. Configure always
        // signals, and each signal lays the scrollbars out again.
        if new == old && old.value == old.clamped_value(old.value) {
            return Ok(());
        }
        adjustment
            .configure(
                new.value,
                new.lower,
                new.upper,
                new.step_increment,
                new.page_increment,
                new.page_size,
            )
            .map_err(source)
    }

    pub fn get_default_attributes(&self) -> TextAttributes {
        TextAttributes::from_values(self.0.state.borrow().attributes.clone())
    }

    // Keeps the newest callback-side error for take_error.
    fn record(&self, result: Result<(), TextViewError>) {
        if let Err(error) = result {
            self.0.error.replace(Some(error));
        }
    }

    fn notify(&self, name: &'static str) {
        self.widget().notify_property(name);
    }

    fn ensure_live(&self) -> Result<(), TextViewError> {
        Ok(self.widget().ensure_live()?)
    }

    // Terminal destroy: a destroyed view emits nothing, and a view destroyed by a handler skips
    // the class handler (its handlers were retired with it).
    fn run_live<T>(
        &self,
        signal: &ActionSignal<T>,
        value: &T,
        default: impl FnOnce() -> Result<(), TextViewError>,
    ) -> Result<(), TextViewError> {
        self.ensure_live()?;
        signal.run(value, || {
            self.ensure_live()?;
            default()
        })
    }

    /// Size to the allocated viewport and draw on the CSS background.
    /// Unwrapped monospace buffers must use
    /// uniform line heights so offscreen rows can skip glyph shaping.
    pub fn set_viewport_only(&self, enabled: bool) {
        self.0.viewport_only.set(enabled);
        self.invalidate_layout();
    }

    fn invalidate_layout(&self) {
        self.0.layout_epoch.set(self.0.layout_epoch.get() + 1);
        *self.0.paragraph_cache.borrow_mut() = ParagraphCache::default();
        self.0.last_frame.take();
        drop(self.0.styled_layout.take());
    }

    /// Binds a buffer, or unbinds with None; the next buffer use then creates one through the
    /// class create_buffer, as GTK's lazy default buffer.
    pub fn set_buffer(&self, buffer: Option<TextBuffer>) -> Result<(), TextViewError> {
        self.ensure_live()?;
        let same = match (self.bound_buffer(), &buffer) {
            (None, None) => true,
            (Some(current), Some(next)) => current.same_buffer(next),
            _ => false,
        };
        if same {
            return Ok(());
        }
        let anchored: Vec<_> = self
            .0
            .children
            .borrow()
            .iter()
            .filter(|child| child.is_anchored())
            .cloned()
            .collect();
        for child in anchored {
            child.state.destroy();
            self.remove_child_by_owner(child.owner)?;
        }
        self.cancel_pending_scroll();
        let binding = buffer.map(|buffer| {
            let weak = self.downgrade();
            let handler = buffer.connect_committed(move |change| {
                if let Some(view) = weak.upgrade() {
                    view.record(view.buffer_committed(change));
                }
            });
            BufferBinding { buffer, handler }
        });
        let retired = std::mem::replace(&mut self.0.state.borrow_mut().buffer, binding);
        self.cancel_clipboard_requests();
        self.cancel_popup_request();
        drop(retired);
        if let Some(clipboard) = self.selection_clipboard() {
            self.bind_selection_clipboard(Some(clipboard));
        }
        self.synchronize()?;
        self.notify("buffer");
        Ok(())
    }

    fn bound_buffer(&self) -> Option<TextBuffer> {
        let state = self.0.state.borrow();
        state.buffer.as_ref().map(|binding| binding.buffer.clone())
    }

    fn cancel_pending_scroll(&self) {
        let pending = self.0.pending_scroll.take();
        if let Some(pending) = pending {
            pending.release();
        }
    }

    // A viewport-sized view never changes its size request with its buffer, so
    // an edit needs a new layout and a repaint, not a relayout of the window.
    // Marks that are not drawn (such as the private scroll mark) change nothing.
    fn buffer_committed(
        &self,
        change: &crate::text_buffer::TextBufferChange,
    ) -> Result<(), TextViewError> {
        use crate::text_buffer::TextBufferChangeKind as Kind;
        if !self.0.viewport_only.get() || !self.0.children.borrow().is_empty() {
            return self.synchronize();
        }
        let drawn = |mark: &crate::text_buffer::TextMarkSnapshot| {
            mark.visible
                || mark.handle == change.after.insert_mark()
                || mark.handle == change.after.selection_bound_mark()
        };
        match &change.kind {
            Kind::ModifiedChanged => return Ok(()),
            Kind::MarkCreated(mark) | Kind::MarkDeleted(mark) if !drawn(mark) => return Ok(()),
            Kind::MarkMoved { before, after } if !drawn(before) && !drawn(after) => {
                return Ok(());
            }
            Kind::MarkCreated(_)
            | Kind::MarkDeleted(_)
            | Kind::MarkMoved { .. }
            | Kind::MarkVisibilityChanged(_)
            | Kind::SelectionChanged => {}
            _ => self.0.layout_epoch.set(self.0.layout_epoch.get() + 1),
        }
        self.queue_rows_draw()?;
        self.refresh_cursor_blink()?;
        self.0
            .cursor
            .widget()
            .set_visible(self.cursor_phase_visible())?;
        Ok(())
    }

    fn synchronize(&self) -> Result<(), TextViewError> {
        self.prune_anchor_children()?;
        self.invalidate_layout();
        self.widget().queue_resize()?;
        self.widget().queue_draw()?;
        self.0.display.queue_resize()?;
        self.0.display.queue_draw()?;
        self.refresh_cursor_blink()?;
        self.0
            .cursor
            .widget()
            .set_visible(self.cursor_phase_visible())?;
        Ok(())
    }

    fn im_property(&self, name: &str) -> Option<ImProperty> {
        self.0.context.property(name).ok()
    }

    pub fn property(&self, name: &str) -> Option<TextViewPropertyValue> {
        use TextViewPropertyValue as Value;
        match name {
            "buffer" => return Some(Value::Buffer(Some(self.get_buffer()))),
            "hadjustment" => return Some(Value::Adjustment(Some(self.get_hadjustment()))),
            "vadjustment" => return Some(Value::Adjustment(Some(self.get_vadjustment()))),
            "hscroll-policy" => return Some(Value::ScrollPolicy(self.get_hscroll_policy())),
            "vscroll-policy" => return Some(Value::ScrollPolicy(self.get_vscroll_policy())),
            _ => {}
        }
        let state = self.0.state.borrow();
        Some(match name {
            "im-module" => Value::ImModule(state.im_module.clone()),
            "populate-all" => Value::Bool(state.populate_all),
            "accepts-tab" => Value::Bool(state.accepts_tab),
            "cursor-visible" => Value::Bool(state.cursor_visible),
            "editable" => Value::Bool(state.attributes.editable),
            "overwrite" => Value::Bool(state.overwrite),
            "monospace" => Value::Bool(state.monospace),
            "zoom" => Value::Number((state.attributes.font_scale * 100.0).round() as i32),
            "wrap-mode" => Value::Wrap(state.attributes.wrap_mode),
            "justification" => Value::Justification(state.attributes.justification),
            "tabs" => Value::Tabs(state.attributes.tabs.clone()),
            "input-purpose" => match self.im_property(name)? {
                ImProperty::InputPurpose(value) => Value::Purpose(value),
                _ => return None,
            },
            "input-hints" => match self.im_property(name)? {
                ImProperty::InputHints(value) => Value::Hints(value),
                _ => return None,
            },
            "top-margin" => Value::Number(state.margins[0]),
            "bottom-margin" => Value::Number(state.margins[1]),
            "left-margin" => Value::Number(state.margins[2]),
            "right-margin" => Value::Number(state.margins[3]),
            "indent" => Value::Number(state.attributes.indent),
            "pixels-above-lines" => Value::Number(state.attributes.pixels_above_lines),
            "pixels-below-lines" => Value::Number(state.attributes.pixels_below_lines),
            "pixels-inside-wrap" => Value::Number(state.attributes.pixels_inside_wrap),
            _ => return None,
        })
    }

    pub fn set_property(
        &self,
        name: &'static str,
        value: TextViewPropertyValue,
    ) -> Result<(), TextViewError> {
        self.assign_property(name, value, true)
    }

    // The property paramspecs keep pixels and margins nonnegative; GTK's setter functions
    // assign any value, so they pass ranged false.
    fn assign_property(
        &self,
        name: &'static str,
        value: TextViewPropertyValue,
        ranged: bool,
    ) -> Result<(), TextViewError> {
        use TextViewPropertyValue as Value;
        let pixels = |value: i32| {
            if value >= 0 || !ranged {
                Ok(value)
            } else {
                Err(TextViewError::InvalidValue)
            }
        };
        // Terminal destroy: a destroyed view keeps its properties and notifies nothing.
        self.ensure_live()?;
        let changed = match (name, value) {
            ("buffer", Value::Buffer(buffer)) => {
                // The buffer property has no explicit notify: GObject notifies every write once.
                let _freeze = self.widget().freeze_notify();
                let bound = self.set_buffer(buffer);
                self.notify("buffer");
                return bound;
            }
            ("hadjustment", Value::Adjustment(value)) => return self.set_hadjustment(value),
            ("vadjustment", Value::Adjustment(value)) => return self.set_vadjustment(value),
            ("hscroll-policy", Value::ScrollPolicy(value)) => {
                return self.set_hscroll_policy(value);
            }
            ("vscroll-policy", Value::ScrollPolicy(value)) => {
                return self.set_vscroll_policy(value);
            }
            ("tabs", Value::Tabs(tabs)) => return self.set_tabs(tabs),
            ("cursor-visible", Value::Bool(value)) => return self.set_cursor_visible(value),
            ("populate-all", Value::Bool(value)) => return self.set_populate_all(value),
            ("im-module", Value::ImModule(module)) => {
                return self.set_im_module(module.as_deref());
            }
            ("input-purpose", Value::Purpose(value)) => {
                if self.get_input_purpose() != value {
                    self.0.context.set_property(ImProperty::InputPurpose(value));
                    self.notify(name);
                }
                return Ok(());
            }
            ("input-hints", Value::Hints(value)) => {
                if self.get_input_hints() != value {
                    self.0.context.set_property(ImProperty::InputHints(value));
                    self.notify(name);
                }
                return Ok(());
            }
            ("editable", Value::Bool(value)) => {
                if self.get_editable() == value {
                    return Ok(());
                }
                if !value {
                    self.reset_im_context()?;
                }
                self.0.state.borrow_mut().attributes.editable = value;
                true
            }
            (name, value) => {
                let mut state = self.0.state.borrow_mut();
                let state = &mut *state;
                let attributes = &mut state.attributes;
                match (name, value) {
                    ("accepts-tab", Value::Bool(value)) => {
                        replace_if_changed(&mut state.accepts_tab, value)
                    }
                    ("overwrite", Value::Bool(value)) => {
                        replace_if_changed(&mut state.overwrite, value)
                    }
                    ("zoom", Value::Number(value)) => {
                        if !(25..=400).contains(&value) {
                            return Err(TextViewError::InvalidValue);
                        }
                        replace_if_changed(&mut attributes.font_scale, f64::from(value) / 100.0)
                    }
                    ("monospace", Value::Bool(value)) => {
                        replace_if_changed(&mut state.monospace, value)
                    }
                    ("wrap-mode", Value::Wrap(value)) => {
                        replace_if_changed(&mut attributes.wrap_mode, value)
                    }
                    ("justification", Value::Justification(value)) => {
                        replace_if_changed(&mut attributes.justification, value)
                    }
                    ("indent", Value::Number(value)) => {
                        replace_if_changed(&mut attributes.indent, value)
                    }
                    ("pixels-above-lines", Value::Number(value)) => {
                        replace_if_changed(&mut attributes.pixels_above_lines, pixels(value)?)
                    }
                    ("pixels-below-lines", Value::Number(value)) => {
                        replace_if_changed(&mut attributes.pixels_below_lines, pixels(value)?)
                    }
                    ("pixels-inside-wrap", Value::Number(value)) => {
                        replace_if_changed(&mut attributes.pixels_inside_wrap, pixels(value)?)
                    }
                    ("top-margin", Value::Number(value)) => {
                        replace_if_changed(&mut state.margins[0], pixels(value)?)
                    }
                    ("bottom-margin", Value::Number(value)) => {
                        replace_if_changed(&mut state.margins[1], pixels(value)?)
                    }
                    ("left-margin", Value::Number(value)) => {
                        attributes.left_margin = pixels(value)?;
                        replace_if_changed(&mut state.margins[2], value)
                    }
                    ("right-margin", Value::Number(value)) => {
                        attributes.right_margin = pixels(value)?;
                        replace_if_changed(&mut state.margins[3], value)
                    }
                    _ => return Err(TextViewError::InvalidProperty),
                }
            }
        };
        if changed {
            self.synchronize()?;
            self.notify(name);
        }
        Ok(())
    }

    pub fn get_top_margin(&self) -> i32 {
        self.0.state.borrow().margins[0]
    }

    pub fn set_top_margin(&self, value: i32) -> Result<(), TextViewError> {
        self.assign_property("top-margin", TextViewPropertyValue::Number(value), false)
    }

    pub fn get_bottom_margin(&self) -> i32 {
        self.0.state.borrow().margins[1]
    }

    pub fn set_bottom_margin(&self, value: i32) -> Result<(), TextViewError> {
        self.assign_property("bottom-margin", TextViewPropertyValue::Number(value), false)
    }

    pub fn get_left_margin(&self) -> i32 {
        self.0.state.borrow().margins[2]
    }

    pub fn set_left_margin(&self, value: i32) -> Result<(), TextViewError> {
        self.assign_property("left-margin", TextViewPropertyValue::Number(value), false)
    }

    pub fn get_right_margin(&self) -> i32 {
        self.0.state.borrow().margins[3]
    }

    pub fn set_right_margin(&self, value: i32) -> Result<(), TextViewError> {
        self.assign_property("right-margin", TextViewPropertyValue::Number(value), false)
    }

    pub fn get_indent(&self) -> i32 {
        self.0.state.borrow().attributes.indent
    }

    pub fn set_indent(&self, value: i32) -> Result<(), TextViewError> {
        self.set_property("indent", TextViewPropertyValue::Number(value))
    }

    pub fn get_pixels_above_lines(&self) -> i32 {
        self.0.state.borrow().attributes.pixels_above_lines
    }

    pub fn set_pixels_above_lines(&self, value: i32) -> Result<(), TextViewError> {
        self.assign_property(
            "pixels-above-lines",
            TextViewPropertyValue::Number(value),
            false,
        )
    }

    pub fn get_pixels_below_lines(&self) -> i32 {
        self.0.state.borrow().attributes.pixels_below_lines
    }

    pub fn set_pixels_below_lines(&self, value: i32) -> Result<(), TextViewError> {
        self.assign_property(
            "pixels-below-lines",
            TextViewPropertyValue::Number(value),
            false,
        )
    }

    pub fn get_pixels_inside_wrap(&self) -> i32 {
        self.0.state.borrow().attributes.pixels_inside_wrap
    }

    pub fn set_pixels_inside_wrap(&self, value: i32) -> Result<(), TextViewError> {
        self.assign_property(
            "pixels-inside-wrap",
            TextViewPropertyValue::Number(value),
            false,
        )
    }

    pub fn get_accepts_tab(&self) -> bool {
        self.0.state.borrow().accepts_tab
    }

    pub fn set_accepts_tab(&self, value: bool) -> Result<(), TextViewError> {
        self.set_property("accepts-tab", TextViewPropertyValue::Bool(value))
    }

    pub fn get_cursor_visible(&self) -> bool {
        self.0.state.borrow().cursor_visible
    }

    /// Changes the caret flag; a focused view refreshes its blink and redraws before notifying.
    pub fn set_cursor_visible(&self, value: bool) -> Result<(), TextViewError> {
        self.ensure_live()?;
        if !replace_if_changed(&mut self.0.state.borrow_mut().cursor_visible, value) {
            return Ok(());
        }
        let presented = if !self.widget().is_destroyed() && self.widget().has_focus() {
            self.refresh_cursor_blink()
                .and_then(|()| self.widget().queue_draw().map_err(Into::into))
        } else {
            Ok(())
        };
        self.notify("cursor-visible");
        presented
    }

    pub fn connect_toggle_cursor_visible(
        &self,
        after: bool,
        callback: impl Fn(&TextViewActionRequest) + 'static,
    ) -> HandlerId {
        self.0.actions[&TextViewAction::ToggleCursorVisible].connect(after, callback)
    }

    pub fn stop_toggle_cursor_visible_emission(&self) -> bool {
        self.stop_action_emission(TextViewAction::ToggleCursorVisible)
    }

    pub fn toggle_cursor_visible(&self) -> Result<(), TextViewError> {
        let request = TextViewActionRequest {
            view: self.clone(),
            select: false,
        };
        let signal = &self.0.actions[&TextViewAction::ToggleCursorVisible];
        self.run_live(signal, &request, || {
            self.set_cursor_visible(!self.get_cursor_visible())
        })
    }

    pub fn get_editable(&self) -> bool {
        self.0.state.borrow().attributes.editable
    }

    pub fn set_editable(&self, value: bool) -> Result<(), TextViewError> {
        self.set_property("editable", TextViewPropertyValue::Bool(value))
    }

    pub fn get_overwrite(&self) -> bool {
        self.0.state.borrow().overwrite
    }

    pub fn set_overwrite(&self, value: bool) -> Result<(), TextViewError> {
        self.set_property("overwrite", TextViewPropertyValue::Bool(value))
    }

    /// View-local text magnification in percent, initially 100.
    pub fn get_zoom(&self) -> i32 {
        (self.0.state.borrow().attributes.font_scale * 100.0).round() as i32
    }

    /// Magnify plain and tagged text together, without editing the buffer.
    /// Accepts 25 through 400 percent.
    pub fn set_zoom(&self, percent: i32) -> Result<(), TextViewError> {
        self.set_property("zoom", TextViewPropertyValue::Number(percent))
    }

    pub fn get_monospace(&self) -> bool {
        self.0.state.borrow().monospace
    }

    pub fn set_monospace(&self, value: bool) -> Result<(), TextViewError> {
        self.set_property("monospace", TextViewPropertyValue::Bool(value))
    }

    pub fn get_wrap_mode(&self) -> TextAttributeWrap {
        self.0.state.borrow().attributes.wrap_mode
    }

    pub fn set_wrap_mode(&self, value: TextAttributeWrap) -> Result<(), TextViewError> {
        self.set_property("wrap-mode", TextViewPropertyValue::Wrap(value))
    }

    pub fn get_justification(&self) -> TextJustification {
        self.0.state.borrow().attributes.justification
    }

    pub fn set_justification(&self, value: TextJustification) -> Result<(), TextViewError> {
        self.set_property("justification", TextViewPropertyValue::Justification(value))
    }

    pub fn get_tabs(&self) -> Option<TextTabArray> {
        self.0.state.borrow().attributes.tabs.clone()
    }

    /// Every assignment replaces the stored copy and notifies, including equal values.
    pub fn set_tabs(&self, value: Option<TextTabArray>) -> Result<(), TextViewError> {
        self.ensure_live()?;
        self.0.state.borrow_mut().attributes.tabs = value;
        let synchronized = self.synchronize();
        self.notify("tabs");
        synchronized
    }

    pub fn get_input_purpose(&self) -> EntryInputPurpose {
        match self.im_property("input-purpose") {
            Some(ImProperty::InputPurpose(value)) => value,
            _ => EntryInputPurpose::default(),
        }
    }

    pub fn get_input_hints(&self) -> EntryInputHints {
        match self.im_property("input-hints") {
            Some(ImProperty::InputHints(value)) => value,
            _ => EntryInputHints::default(),
        }
    }

    pub fn set_input_purpose(&self, value: EntryInputPurpose) -> Result<(), TextViewError> {
        self.set_property("input-purpose", TextViewPropertyValue::Purpose(value))
    }

    pub fn set_input_hints(&self, value: EntryInputHints) -> Result<(), TextViewError> {
        self.set_property("input-hints", TextViewPropertyValue::Hints(value))
    }

    pub fn insert_at_cursor(&self, text: &str) -> Result<(), TextViewError> {
        if text.contains('\0') {
            return Err(TextViewError::InvalidValue);
        }
        let text = text.to_owned();
        let class = self.0.class.clone();
        self.run_live(&self.0.insert, &text, || {
            class.insert_at_cursor(self, &text)
        })
    }

    pub fn stop_insert_at_cursor_emission(&self) -> bool {
        self.0.insert.stop()
    }

    /// The buffer owns the insertion mark and editability; a denied edit rings the error bell.
    pub fn insert_at_cursor_default(&self, text: &str) -> Result<(), TextViewError> {
        if text.contains('\0') {
            return Err(TextViewError::InvalidValue);
        }
        let inserted = self
            .get_buffer()
            .insert_interactive_at_cursor(text, self.get_editable())
            .map_err(source)?;
        if !inserted {
            self.widget().request_error_bell().map_err(source)?;
        }
        Ok(())
    }

    pub fn commit_text(&self, text: &str) -> Result<(), TextViewError> {
        if text.contains('\0') {
            return Err(TextViewError::InvalidValue);
        }
        let buffer = self.get_buffer();
        // gtk_text_view_commit_text groups the selection deletion, the overwritten character
        // and the insertion into one user action, then scrolls the cursor onscreen.
        buffer.begin_user_action();
        let committed = self.commit_grouped_text(&buffer, text);
        // A handler may already have closed the group; an unmatched end is harmless here.
        buffer.end_user_action().ok();
        committed?;
        self.reveal_cursor()?;
        self.reset_cursor_blink()
    }

    fn commit_grouped_text(&self, buffer: &TextBuffer, text: &str) -> Result<(), TextViewError> {
        let editable = self.get_editable();
        let had_selection = buffer.delete_selection(true, editable).map_err(source)?;
        if self.get_overwrite() && !had_selection && text != "\n" {
            let image = buffer.snapshot();
            let cursor = image.iter_at_mark(image.insert_mark()).map_err(source)?;
            if !cursor.ends_line(&image).map_err(source)? {
                let (end, _) = image
                    .move_iter(
                        cursor,
                        crate::text_buffer::TextIterMoveKind::ForwardCursorPositions,
                        1,
                    )
                    .map_err(source)?;
                buffer
                    .delete_interactive(cursor, end, editable)
                    .map_err(source)?;
            }
        }
        buffer
            .insert_interactive_at_cursor(text, editable)
            .map_err(source)?;
        Ok(())
    }

    pub fn stop_backspace_emission(&self) -> bool {
        self.stop_action_emission(TextViewAction::Backspace)
    }

    /// Resets the IM context, then deletes the selection, else one backspace cluster and scrolls
    /// the cursor onscreen; an unchanged buffer rings the bell.
    pub fn backspace_default(&self) -> Result<(), TextViewError> {
        self.reset_im_context()?;
        let buffer = self.get_buffer();
        let editable = self.get_editable();
        if buffer.delete_selection(true, editable).map_err(source)? {
            return Ok(());
        }
        let insert = buffer.iter_at_mark(buffer.insert_mark()).map_err(source)?;
        if buffer.backspace(insert, true, editable).map_err(source)? {
            self.0.virtual_cursor.set(None);
            self.reveal_cursor()
        } else {
            self.error_bell()
        }
    }

    fn error_bell(&self) -> Result<(), TextViewError> {
        self.widget().request_error_bell().map_err(source)?;
        Ok(())
    }

    pub fn set_anchor_default(&self) -> Result<(), TextViewError> {
        let buffer = self.get_buffer();
        let insert = buffer.iter_at_mark(buffer.insert_mark()).map_err(source)?;
        buffer
            .create_mark(Some("anchor"), insert, TextMarkGravity::Left)
            .map_err(source)?;
        Ok(())
    }

    /// Emits one run-last action signal: handlers, the class default unless stopped, then after
    /// handlers.
    pub fn emit_action(&self, action: TextViewAction, select: bool) -> Result<(), TextViewError> {
        if action == TextViewAction::ToggleCursorVisible {
            return self.toggle_cursor_visible();
        }
        let request = TextViewActionRequest {
            view: self.clone(),
            select,
        };
        let signal = &self.0.actions[&action];
        self.run_live(signal, &request, || self.action_default(action, select))
    }

    fn action_default(&self, action: TextViewAction, select: bool) -> Result<(), TextViewError> {
        let class = self.0.class.clone();
        match action {
            TextViewAction::Backspace => class.backspace(self),
            TextViewAction::CopyClipboard => class.copy_clipboard(self),
            TextViewAction::CutClipboard => class.cut_clipboard(self),
            TextViewAction::PasteClipboard => class.paste_clipboard(self),
            TextViewAction::InsertEmoji => class.insert_emoji(self),
            TextViewAction::PopulatePopup => self.schedule_popup(TextViewPopupKind::Menu),
            TextViewAction::SetAnchor => class.set_anchor(self),
            TextViewAction::ToggleOverwrite => class.toggle_overwrite(self),
            TextViewAction::SelectAll => {
                let buffer = self.get_buffer();
                let image = buffer.snapshot();
                if select {
                    buffer.select_range(
                        image.iter_at_offset(0).map_err(source)?,
                        image.iter_at_offset(-1).map_err(source)?,
                    )
                } else {
                    buffer.place_cursor(image.iter_at_mark(image.insert_mark()).map_err(source)?)
                }
                .map_err(source)
            }
            TextViewAction::ToggleCursorVisible => {
                self.set_cursor_visible(!self.get_cursor_visible())
            }
        }
    }

    fn publish_surrounding(&self) -> Result<(), TextViewError> {
        let image = self.get_buffer().snapshot();
        let cursor = image.iter_at_mark(image.insert_mark()).map_err(source)?;
        let first = image.iter_at_line(cursor.get_line(&image).map_err(source)?);
        let last = if first.ends_line(&image).map_err(source)? {
            first
        } else {
            image.forward_to_line_end(first).map_err(source)?
        };
        let text = image.text_between(first, last).map_err(source)?;
        let prefix = image.text_between(first, cursor).map_err(source)?;
        let cursor_bytes = i32::try_from(prefix.len()).map_err(|_| TextViewError::InvalidValue)?;
        self.0
            .context
            .set_surrounding(&text, -1, cursor_bytes)
            .map_err(source)
    }

    fn delete_surrounding(&self, relative: i32, count: i32) -> Result<bool, TextViewError> {
        if count < 0 {
            return Ok(false);
        }
        let buffer = self.get_buffer();
        let image = buffer.snapshot();
        let cursor = image.iter_at_mark(image.insert_mark()).map_err(source)?;
        let first = cursor.get_offset(&image).map_err(source)? as i64 + i64::from(relative);
        let last = first + i64::from(count);
        if first < 0 || last > image.character_count() as i64 {
            return Ok(false);
        }
        buffer
            .delete_interactive(
                image.iter_at_offset(first).map_err(source)?,
                image.iter_at_offset(last).map_err(source)?,
                self.get_editable(),
            )
            .map_err(source)?;
        Ok(true)
    }

    pub fn get_im_module(&self) -> Option<String> {
        self.0.state.borrow().im_module.clone()
    }

    /// Stores the module id and forwards it to a multicontext delegate after notifying.
    pub fn set_im_module(&self, module: Option<&str>) -> Result<(), TextViewError> {
        self.ensure_live()?;
        if module.is_some_and(|module| module.contains('\0')) {
            return Err(TextViewError::InvalidValue);
        }
        self.0.state.borrow_mut().im_module = module.map(str::to_owned);
        let delegated = match self.0.context.as_multicontext() {
            Some(context) => context.set_context_id(module).map_err(source),
            None => Ok(()),
        };
        self.notify("im-module");
        delegated
    }

    pub fn im_context_filter_keypress(&self, event: &GdkEvent) -> Result<bool, TextViewError> {
        // Terminal destroy: a destroyed view's input method commits nothing.
        self.ensure_live()?;
        self.0.context.filter_keypress(event).map_err(source)
    }

    pub fn reset_im_context(&self) -> Result<(), TextViewError> {
        self.0.context.reset().map_err(source)
    }

    fn base_attributes(&self) -> TextAttributesValues {
        let mut attributes = self.0.state.borrow().attributes.clone();
        if self.get_monospace() {
            attributes
                .font
                .get_or_insert_with(TextFontDescription::default)
                .family = Some("monospace".to_owned());
        }
        attributes
    }

    pub fn shape_paragraph(
        &self,
        provider: &dyn TextAttributeFontProvider,
        options: ShapedTextLayoutOptions,
        script: [u8; 4],
        dpi: f64,
    ) -> Result<ShapedTextLayout, TextViewError> {
        let image = self.get_buffer().snapshot();
        let text = image
            .visible_text_between(
                image.iter_at_offset(0).map_err(source)?,
                image.iter_at_offset(-1).map_err(source)?,
            )
            .map_err(source)?;
        self.base_attributes()
            .shape_paragraph(&text, provider, options, script, dpi)
            .map_err(source)
    }

    pub fn move_viewport(&self, step: TextViewScrollStep, count: i32) -> Result<(), TextViewError> {
        let request = TextViewViewportRequest {
            view: self.clone(),
            step,
            count,
        };
        let class = self.0.class.clone();
        self.run_live(&self.0.move_viewport, &request, || {
            class.move_viewport(&request)
        })
    }

    pub fn stop_move_viewport_emission(&self) -> bool {
        self.0.move_viewport.stop()
    }

    /// The adjustment owns clamping, retargeting and frame subscription of the animation.
    pub fn move_viewport_default(
        &self,
        step: TextViewScrollStep,
        count: i32,
    ) -> Result<(), TextViewError> {
        use TextViewScrollStep as Step;
        let adjustment = match step {
            Step::HorizontalSteps | Step::HorizontalPages | Step::HorizontalEnds => {
                self.get_hadjustment()
            }
            _ => self.get_vadjustment(),
        };
        let increment = match step {
            Step::Steps | Step::HorizontalSteps => adjustment.get_step_increment(),
            Step::Pages | Step::HorizontalPages => adjustment.get_page_increment(),
            Step::Ends | Step::HorizontalEnds => adjustment.get_upper() - adjustment.get_lower(),
        };
        let requested = adjustment.get_value() + f64::from(count) * increment;
        if !requested.is_finite() {
            return Err(TextViewError::InvalidValue);
        }
        adjustment.animate_to_value(requested).map_err(source)
    }

    pub fn connect_move_viewport(
        &self,
        callback: impl Fn(&TextViewViewportRequest) + 'static,
    ) -> HandlerId {
        self.0.move_viewport.connect(false, callback)
    }

    pub fn set_move_viewport_handler_blocked(&self, handler: HandlerId, blocked: bool) -> bool {
        self.0.move_viewport.before.set_blocked(handler, blocked)
            || self.0.move_viewport.after.set_blocked(handler, blocked)
    }

    pub fn connect_move_viewport_after(
        &self,
        callback: impl Fn(&TextViewViewportRequest) + 'static,
    ) -> HandlerId {
        self.0.move_viewport.connect(true, callback)
    }

    pub fn connect_insert_at_cursor(&self, callback: impl Fn(&String) + 'static) -> HandlerId {
        self.0.insert.connect(false, callback)
    }

    pub fn connect_insert_at_cursor_after(
        &self,
        callback: impl Fn(&String) + 'static,
    ) -> HandlerId {
        self.0.insert.connect(true, callback)
    }

    pub fn connect_backspace_after(
        &self,
        callback: impl Fn(&TextViewActionRequest) + 'static,
    ) -> HandlerId {
        self.connect_action_after(TextViewAction::Backspace, callback)
    }

    pub fn connect_action(
        &self,
        action: TextViewAction,
        callback: impl Fn(&TextViewActionRequest) + 'static,
    ) -> HandlerId {
        self.0.actions[&action].connect(false, callback)
    }

    pub fn connect_action_after(
        &self,
        action: TextViewAction,
        callback: impl Fn(&TextViewActionRequest) + 'static,
    ) -> HandlerId {
        self.0.actions[&action].connect(true, callback)
    }

    /// Stops the innermost running emission of the action, skipping its default and after phase.
    pub fn stop_action_emission(&self, action: TextViewAction) -> bool {
        self.0.actions[&action].stop()
    }

    /// Intercepts paste actions (`Ctrl+V`, `Shift+Insert`, context-menu Paste, or
    /// programmatic `PasteClipboard`) before the default text paste runs. Returning
    /// `true` consumes the action; returning `false` falls through to default text paste.
    pub fn connect_before_paste_clipboard(
        &self,
        callback: impl Fn(&TextView) -> bool + 'static,
    ) -> HandlerId {
        self.connect_action(TextViewAction::PasteClipboard, move |request| {
            if callback(&request.view) {
                request
                    .view
                    .stop_action_emission(TextViewAction::PasteClipboard);
            }
        })
    }

    /// Intercepts copy actions (`Ctrl+C`, `Ctrl+Insert`, context-menu Copy) before
    /// the default text copy runs. Returning `true` consumes the action.
    pub fn connect_before_copy_clipboard(
        &self,
        callback: impl Fn(&TextView) -> bool + 'static,
    ) -> HandlerId {
        self.connect_action(TextViewAction::CopyClipboard, move |request| {
            if callback(&request.view) {
                request
                    .view
                    .stop_action_emission(TextViewAction::CopyClipboard);
            }
        })
    }

    /// Intercepts cut actions (`Ctrl+X`, `Shift+Delete`, context-menu Cut) before
    /// the default text cut runs. Returning `true` consumes the action.
    pub fn connect_before_cut_clipboard(
        &self,
        callback: impl Fn(&TextView) -> bool + 'static,
    ) -> HandlerId {
        self.connect_action(TextViewAction::CutClipboard, move |request| {
            if callback(&request.view) {
                request
                    .view
                    .stop_action_emission(TextViewAction::CutClipboard);
            }
        })
    }

    pub fn connect_preedit_changed(&self, callback: impl Fn(&String) + 'static) -> HandlerId {
        self.0.preedit_changed.connect(callback)
    }

    /// Observes notifications of the text-view properties by name.
    pub fn connect_property_notify(&self, callback: impl Fn(&'static str) + 'static) -> HandlerId {
        self.widget()
            .connect_notify_details(TEXT_VIEW_NOTIFY_DETAILS, move |event| callback(event.name))
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.insert.disconnect(handler)
            || self.0.move_viewport.disconnect(handler)
            || self.0.move_cursor.disconnect(handler)
            || self.0.delete_cursor.disconnect(handler)
            || self.0.extend_selection.disconnect(handler)
            || self.0.clipboard_completed.disconnect(handler)
            || self.0.preedit_changed.disconnect(handler)
            || self.0.populate_popup.disconnect(handler)
            || self.widget().disconnect_notify(handler)
            || self
                .0
                .actions
                .values()
                .any(|signal| signal.disconnect(handler))
    }

    pub fn take_error(&self) -> Option<TextViewError> {
        let error = self.0.error.borrow_mut().take();
        error.or_else(|| {
            self.0
                .blink
                .borrow()
                .as_ref()
                .and_then(|blink| blink.take_error())
                .map(source)
        })
    }
}

const TEXT_VIEW_LAYOUT_WIDTH_LIMIT: f64 = 1.0e9;
// GTK's tolerance when deciding that an adjustment already rests at its lower or upper limit.
const SCROLL_LIMIT_EPSILON: f64 = 1e-12;
// GTK's default cursor-aspect-ratio: round the stem once in logical pixels.
const TEXT_VIEW_CURSOR_ASPECT_RATIO: f64 = 0.04;
const TEXT_VIEW_POINTS_PER_INCH: f64 = 72.0;

pub struct TextViewRenderServices {
    screen_defaults: Option<crate::gdk_desktop::GdkScreenTextSnapshot>,
    font_decoration_metrics: bool,
    provider: Rc<dyn TextAttributeFontProvider>,
    renderer: Rc<crate::renderer::Renderer>,
    pub options: ShapedTextLayoutOptions,
    /// Explicit current keyboard direction for an otherwise neutral cursor line.
    pub keyboard_direction: crate::text_run::TextShapeDirection,
    pub script: [u8; 4],
    pub dpi: f64,
    pub foreground: crate::color::ProfiledColor,
    pub selection_background: crate::color::ProfiledColor,
    pub selection_foreground: crate::color::ProfiledColor,
    pub decorations: crate::text_attributes::TextDecorationMetrics,
    pub flatten: crate::vector_path::FlattenOptions,
    pub coverage: crate::vector_render::VectorCoverage,
    /// Glyph hinting and antialiasing from the screen's font options; unhinted without a screen.
    pub raster: crate::text_run::GlyphRasterOptions,
    // The font these services were derived from, when the view derived them.
    derived_font: Option<(TextFontDescription, usize)>,
}

impl TextViewRenderServices {
    pub fn new(
        provider: Rc<dyn TextAttributeFontProvider>,
        renderer: Rc<crate::renderer::Renderer>,
        options: ShapedTextLayoutOptions,
        script: [u8; 4],
        dpi: f64,
        foreground: crate::color::ProfiledColor,
        selection_background: crate::color::ProfiledColor,
        selection_foreground: crate::color::ProfiledColor,
        decorations: crate::text_attributes::TextDecorationMetrics,
        flatten: crate::vector_path::FlattenOptions,
        coverage: crate::vector_render::VectorCoverage,
    ) -> Result<Self, TextViewError> {
        let services = Self {
            screen_defaults: None,
            font_decoration_metrics: true,
            provider,
            renderer,
            options,
            keyboard_direction: options.direction,
            script,
            dpi,
            foreground,
            selection_background,
            selection_foreground,
            decorations,
            flatten,
            coverage,
            raster: crate::text_run::GlyphRasterOptions::default(),
            derived_font: None,
        };
        services.validate()?;
        Ok(services)
    }

    // Each shaped font supplies static decoration metrics by default; supplied logical metrics fill
    // missing or unusable ones. Disable the policy to override unconditionally.
    pub fn with_font_decoration_metrics(mut self, enabled: bool) -> Self {
        self.font_decoration_metrics = enabled;
        self
    }

    pub fn uses_font_decoration_metrics(&self) -> bool {
        self.font_decoration_metrics
    }

    fn decorations_for_font(
        &self,
        font: &crate::font::Font,
        font_size: f64,
        values: &TextAttributesValues,
    ) -> Result<crate::text_attributes::TextDecorationMetrics, TextViewError> {
        if !self.font_decoration_metrics || values.invisible {
            return Ok(self.decorations);
        }
        self.decorations
            .for_font(
                font,
                font_size,
                values.underline != crate::text_attributes::TextUnderline::None,
                values.strikethrough,
            )
            .map_err(source)
    }

    fn validate(&self) -> Result<(), TextViewError> {
        if !self.dpi.is_finite()
            || self.dpi <= 0.0
            || !self.options.font_size.is_finite()
            || self.options.font_size <= 0.0
            || !self.options.line_spacing.is_finite()
            || self.options.line_spacing < 0.0
            || !self.options.width.is_finite()
            || self.options.width <= 0.0
            || self.options.width > TEXT_VIEW_LAYOUT_WIDTH_LIMIT
            || self
                .script
                .iter()
                .any(|b| !b.is_ascii_graphic() && *b != b' ')
        {
            return Err(TextViewError::InvalidValue);
        }
        self.flatten.validate().map_err(source)?;
        crate::text_attributes::TextDecorationMetrics::new(
            self.decorations.underline_top,
            self.decorations.underline_thickness,
            self.decorations.strikethrough_top,
            self.decorations.strikethrough_thickness,
        )
        .map_err(source)?;
        Ok(())
    }

    // The screen is sampled once; em size is in points here (the ordinary constructor takes logical
    // pixels). Later screen changes do not alter this context.
    pub fn new_for_screen(
        screen: &crate::gdk_desktop::GdkNativeScreen,
        provider: Rc<dyn TextAttributeFontProvider>,
        renderer: Rc<crate::renderer::Renderer>,
        options: ShapedTextLayoutOptions,
        script: [u8; 4],
        foreground: crate::color::ProfiledColor,
        selection_background: crate::color::ProfiledColor,
        selection_foreground: crate::color::ProfiledColor,
        decorations: crate::text_attributes::TextDecorationMetrics,
        flatten: crate::vector_path::FlattenOptions,
        coverage: crate::vector_render::VectorCoverage,
    ) -> Result<Self, TextViewError> {
        let mut services = Self::new(
            provider,
            renderer,
            options,
            script,
            crate::gdk_desktop::DEFAULT_SCREEN_FONT_DPI,
            foreground,
            selection_background,
            selection_foreground,
            decorations,
            flatten,
            coverage,
        )?;
        let defaults = screen.create_text_context().map_err(source)?;
        services.options.font_size = defaults
            .points_to_pixels(options.font_size)
            .map_err(source)?;
        services.dpi = defaults.effective_dpi().map_err(source)?;
        services.coverage = defaults.coverage(coverage).map_err(source)?;
        if let Some(font_options) = &defaults.font_options {
            services.raster = font_options.raster_options();
        }
        services.screen_defaults = Some(defaults);
        services.validate()?;
        Ok(services)
    }

    pub fn screen_text_defaults(&self) -> Option<&crate::gdk_desktop::GdkScreenTextSnapshot> {
        self.screen_defaults.as_ref()
    }
}

// Source positions are original scalar offsets; visual_order is the original
// shaped-part order within one display line, independent of its ink/pen extents.
#[derive(Clone)]
pub struct TextViewLayoutSpan {
    pub source: crate::editable::TextSelection,
    pub visual_order: usize,
    // Shared with the paragraph cache: an unchanged line is shaped only once.
    pub values: Rc<TextAttributesValues>,
    pub layout: Rc<ShapedTextLayout>,
}

// Logical advance may run backwards; x/width retain the nonnegative pen-span
// rectangle used by hit testing and requests, independent of glyph ink overhang.
#[derive(Clone, Debug)]
pub struct TextViewDisplayLine {
    pub source: crate::editable::TextSelection,
    pub paragraph: usize,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub advance: f64,
    pub height: f64,
    pub baseline: f64,
    pub margin_left: f64,
    pub margin_right: f64,
    pub background: Option<crate::color::ProfiledColor>,
    pub background_width: f64,
    pub right_to_left: bool,
}

#[derive(Clone, Debug)]
pub struct TextViewClusterBox {
    pub source: crate::editable::TextSelection,
    pub line: usize,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub right_to_left: bool,
}

#[derive(Clone)]
struct TextViewObjectSpan {
    source: crate::editable::TextSelection,
    visual_order: usize,
    values: TextAttributesValues,
    font: std::sync::Arc<crate::font::Font>,
    font_size: f64,
    bounds: crate::text_attributes::TextAttributeSpanBox,
}

/// One shaped frame of the buffer; it is current while the buffer, its tag table and the widget
/// direction are unchanged. View property and child changes drop the cached frame.
pub struct TextViewStyledLayout {
    caret_em: f64,
    viewport: (f64, f64, f64),
    paragraphs: Rc<Vec<StyledParagraphRange>>,
    buffer: TextBuffer,
    text_generation: u64,
    epoch: u64,
    selection: crate::editable::TextSelection,
    cursor_paragraph: usize,
    // Paragraphs shaped in full; fixed-height rows outside it are placeholders.
    shaped: std::ops::Range<usize>,
    // No right-to-left content or input: a neutral line reads the same with or without the caret.
    caret_neutral: bool,
    // The cached rows each shaped paragraph was built from, in paragraph order.
    row_tokens: Vec<(usize, Rc<ParagraphRows>)>,
    tag_table: Rc<crate::text_tag::TextTagTableSnapshot>,
    widget_direction: crate::widget_layout::WidgetLayoutDirection,
    pub width: f64,
    pub height: f64,
    pub spans: Vec<TextViewLayoutSpan>,
    pub lines: Vec<TextViewDisplayLine>,
    pub clusters: Vec<TextViewClusterBox>,
    embedded: Vec<TextViewEmbeddedBox>,
    tab_spans: Vec<TextViewObjectSpan>,
}

// Pango index_to_x within one cluster: scalars share the cluster width evenly.
fn scalar_edge(cluster: &TextViewClusterBox, offset: usize, trailing: bool) -> f64 {
    let count = (cluster.source.end - cluster.source.start).max(1) as f64;
    let fraction = (offset - cluster.source.start + usize::from(trailing)) as f64 / count;
    if cluster.right_to_left {
        cluster.x + cluster.width * (1.0 - fraction)
    } else {
        cluster.x + cluster.width * fraction
    }
}

// The logical start or end edge of a display line.
fn line_edge(line: &TextViewDisplayLine, end: bool) -> f64 {
    if line.right_to_left == end {
        line.x
    } else {
        line.x + line.width
    }
}

fn nearest(value: f64, start: f64, extent: f64) -> f64 {
    if value < start {
        start - value
    } else if value >= start + extent {
        value - start - extent
    } else {
        0.0
    }
}

impl TextViewStyledLayout {
    fn is_current(&self, view: &TextView) -> bool {
        if !self.buffer.same_buffer(&view.get_buffer())
            || self.epoch != view.0.layout_epoch.get()
            || view.widget().direction() != self.widget_direction
            || !Rc::ptr_eq(&self.tag_table, &self.buffer.tag_table().snapshot())
        {
            return false;
        }
        let image = self.buffer.snapshot();
        // An empty selection cuts no run wherever it is.
        let selection = image.selection_bounds();
        if image.text_generation() != self.text_generation
            || (selection != self.selection && !(selection.is_empty() && self.selection.is_empty()))
        {
            return false;
        }
        // The caret line is always shaped in full and, when it has no strong
        // direction, follows the keyboard. Moving the caret keeps the frame
        // when neither can change a row.
        image
            .iter_at_mark(image.insert_mark())
            .and_then(|iter| iter.get_line(&image))
            .is_ok_and(|line| {
                line == self.cursor_paragraph
                    || (self.caret_neutral && self.shaped.contains(&line))
            })
    }

    fn offset_iter(&self, offset: usize) -> Result<TextIter, TextViewError> {
        self.buffer
            .snapshot()
            .iter_at_offset(offset as i64)
            .map_err(source)
    }

    fn offset_of(&self, iter: TextIter) -> Result<usize, TextViewError> {
        iter.get_offset(&self.buffer.snapshot()).map_err(source)
    }

    /// Pango index_to_pos: the scalar's leading edge and signed width (negative right-to-left);
    /// a line end is a zero-width position at the line's logical end.
    pub fn iter_rectangle(&self, iter: TextIter) -> Result<[f64; 4], TextViewError> {
        let offset = self.offset_of(iter)?;
        let index = self.display_line_index(offset)?;
        let line = &self.lines[index];
        let (leading, trailing) = match self.cluster_on(index, offset) {
            Some(cluster) => (
                scalar_edge(cluster, offset, false),
                scalar_edge(cluster, offset, true),
            ),
            None => {
                let (_, (_, x)) = self.cursor_edges(index, offset);
                (x, x)
            }
        };
        Ok([leading, line.y, trailing - leading, line.height])
    }

    /// Pango strong and weak cursor rectangles of zero width for one iterator. The strong cursor
    /// sits where text of the line direction is inserted; the weak one for the other direction.
    pub fn cursor_locations(&self, iter: TextIter) -> Result<[[f64; 4]; 2], TextViewError> {
        let offset = self.offset_of(iter)?;
        let index = self.display_line_index(offset)?;
        let line = &self.lines[index];
        let (strong, weak) = self.cursor_x(index, offset);
        Ok([
            [strong, line.y, 0.0, line.height],
            [weak, line.y, 0.0, line.height],
        ])
    }

    fn cluster_on(&self, line: usize, offset: usize) -> Option<&TextViewClusterBox> {
        self.clusters.iter().find(|cluster| {
            cluster.line == line && cluster.source.start <= offset && offset < cluster.source.end
        })
    }

    // Direction and x of the trailing edge before offset and of the leading edge after it, with
    // the line's logical start or end edge where no visible scalar lies on that side.
    fn cursor_edges(&self, index: usize, offset: usize) -> ((bool, f64), (bool, f64)) {
        let line = &self.lines[index];
        let on_line = |cluster: &&TextViewClusterBox| cluster.line == index;
        let before = (offset > line.source.start)
            .then(|| {
                self.clusters
                    .iter()
                    .filter(on_line)
                    .filter(|cluster| cluster.source.start < offset)
                    .max_by_key(|cluster| cluster.source.start)
            })
            .flatten()
            .map(|cluster| {
                let last = offset.min(cluster.source.end) - 1;
                (cluster.right_to_left, scalar_edge(cluster, last, true))
            });
        let after = (offset < line.source.end)
            .then(|| {
                self.clusters
                    .iter()
                    .filter(on_line)
                    .filter(|cluster| cluster.source.end > offset)
                    .min_by_key(|cluster| cluster.source.start)
            })
            .flatten()
            .map(|cluster| {
                let first = offset.max(cluster.source.start);
                (cluster.right_to_left, scalar_edge(cluster, first, false))
            });
        (
            before.unwrap_or((line.right_to_left, line_edge(line, false))),
            after.unwrap_or((line.right_to_left, line_edge(line, true))),
        )
    }

    // Strong and weak cursor x: Pango pango_layout_get_cursor_pos on one display line.
    fn cursor_x(&self, index: usize, offset: usize) -> (f64, f64) {
        let ((before_rtl, before), (_, after)) = self.cursor_edges(index, offset);
        if before_rtl == self.lines[index].right_to_left {
            (before, after)
        } else {
            (after, before)
        }
    }

    // Cursor positions of one display line ordered by strong cursor x (Pango visual order).
    fn visual_positions(
        &self,
        index: usize,
        image: &crate::text_buffer::TextBufferSnapshot,
    ) -> Result<Vec<(f64, usize)>, TextViewError> {
        let line = &self.lines[index];
        let mut positions = Vec::new();
        for offset in line.source.start..=line.source.end {
            let iter = image.iter_at_offset(offset as i64).map_err(source)?;
            if image.is_cursor_position(iter).map_err(source)? {
                positions.push((self.cursor_x(index, offset).0, offset));
            }
        }
        positions.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        Ok(positions)
    }

    /// One GTK move_iter_visually step: leaving a line enters the visually adjacent display line;
    /// leaving a paragraph lands on the logical end or start of the neighbouring one.
    fn visual_step(&self, offset: usize, right: bool) -> Result<Option<usize>, TextViewError> {
        let image = self.buffer.snapshot();
        let index = self.display_line_index(offset)?;
        let line = &self.lines[index];
        let positions = self.visual_positions(index, &image)?;
        let next = match positions
            .iter()
            .position(|(_, position)| *position == offset)
        {
            Some(current) if right => current
                .checked_add(1)
                .filter(|next| *next < positions.len()),
            Some(current) => current.checked_sub(1),
            None => {
                let x = self.cursor_x(index, offset).0;
                if right {
                    positions.iter().position(|(position, _)| *position > x)
                } else {
                    positions.iter().rposition(|(position, _)| *position < x)
                }
            }
        };
        if let Some(next) = next {
            return Ok(Some(positions[next].1));
        }
        let forward = right != line.right_to_left;
        let target = if forward {
            index
                .checked_add(1)
                .filter(|target| *target < self.lines.len())
        } else {
            index.checked_sub(1)
        };
        let Some(target) = target else {
            return Ok(None);
        };
        let target_line = &self.lines[target];
        if target_line.paragraph != line.paragraph {
            return Ok(Some(if forward {
                target_line.source.start
            } else {
                target_line.source.end
            }));
        }
        let mut entries = self.visual_positions(target, &image)?;
        if !right {
            entries.reverse();
        }
        Ok(entries
            .iter()
            .map(|(_, position)| *position)
            .find(|position| *position != offset)
            .or(Some(offset)))
    }

    // GTK move_iter_to_next_line: start of the next display line, or the buffer end.
    fn next_display_line(&self, offset: usize) -> Result<usize, TextViewError> {
        let index = self.display_line_index(offset)?;
        Ok(match self.lines.get(index + 1) {
            Some(line) => line.source.start,
            None => self.buffer.snapshot().character_count(),
        })
    }

    // GTK move_iter_to_previous_line: start of the previous display line in the paragraph, the
    // end of the previous paragraph's last display line; the first display line stays.
    fn previous_display_line(&self, offset: usize) -> Result<usize, TextViewError> {
        let index = self.display_line_index(offset)?;
        let Some(previous) = index.checked_sub(1).map(|index| &self.lines[index]) else {
            return Ok(offset);
        };
        Ok(if previous.paragraph == self.lines[index].paragraph {
            previous.source.start
        } else {
            previous.source.end
        })
    }

    // GTK move_iter_to_line_end: the display line start, or its end stepped back one scalar
    // inside a wrapped paragraph so the position stays on that display line.
    fn display_line_edge(&self, offset: usize, forward: bool) -> Result<usize, TextViewError> {
        let index = self.display_line_index(offset)?;
        if forward {
            self.display_line_end(index)
        } else {
            Ok(self.lines[index].source.start)
        }
    }

    fn display_line_end(&self, index: usize) -> Result<usize, TextViewError> {
        let line = &self.lines[index];
        let end = line.source.end;
        let soft_wrap = self
            .lines
            .get(index + 1)
            .is_some_and(|next| next.paragraph == line.paragraph && next.source.start == end);
        if !soft_wrap || end == line.source.start {
            return Ok(end);
        }
        let image = self.buffer.snapshot();
        let last = image.iter_at_offset(end as i64 - 1).map_err(source)?;
        Ok(if image.is_invisible(last).map_err(source)? {
            end
        } else {
            end - 1
        })
    }

    fn line_containing(&self, offset: usize) -> Result<&TextViewDisplayLine, TextViewError> {
        self.lines
            .iter()
            .find(|line| line.source.start <= offset && offset <= line.source.end)
            .or_else(|| self.lines.last())
            .ok_or(TextViewError::InvalidValue)
    }

    fn line_at_y(&self, y: f64) -> Result<(usize, &TextViewDisplayLine), TextViewError> {
        self.lines
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| {
                nearest(y, a.y, a.height).total_cmp(&nearest(y, b.y, b.height))
            })
            .ok_or(TextViewError::InvalidValue)
    }

    /// Returns the nearest cluster start, the trailing scalar count and whether the point is
    /// inside that cluster.
    pub fn iter_at_position(
        &self,
        x: f64,
        y: f64,
    ) -> Result<(TextIter, usize, bool), TextViewError> {
        if !x.is_finite() || !y.is_finite() {
            return Err(TextViewError::InvalidValue);
        }
        let (index, line) = self.line_at_y(y)?;
        // GTK: a point below the last line resolves to the end of its paragraph, not trailing.
        if index + 1 == self.lines.len() && y > line.y + line.height {
            let end = self.buffer.snapshot().character_count();
            return Ok((self.offset_iter(end)?, 0, false));
        }
        let cluster = self
            .clusters
            .iter()
            .filter(|cluster| cluster.line == index)
            .min_by(|a, b| nearest(x, a.x, a.width).total_cmp(&nearest(x, b.x, b.width)));
        let (offset, trailing, inside) = if let Some(cluster) = cluster {
            let after = (x >= cluster.x + cluster.width / 2.0) != cluster.right_to_left;
            (
                cluster.source.start,
                if after {
                    cluster.source.end - cluster.source.start
                } else {
                    0
                },
                x >= cluster.x
                    && x < cluster.x + cluster.width
                    && y >= cluster.y
                    && y < cluster.y + cluster.height,
            )
        } else {
            (line.source.start, 0, false)
        };
        Ok((self.offset_iter(offset)?, trailing, inside))
    }

    // Hit test including the trailing scalars of the chosen cluster.
    fn iter_after_position(&self, x: f64, y: f64) -> Result<(TextIter, bool), TextViewError> {
        let (iter, trailing, inside) = self.iter_at_position(x, y)?;
        let offset = iter.get_offset(&self.buffer.snapshot()).map_err(source)?;
        Ok((self.offset_iter(offset + trailing)?, inside))
    }

    fn display_line_index(&self, offset: usize) -> Result<usize, TextViewError> {
        self.lines
            .partition_point(|line| line.source.start <= offset)
            .checked_sub(1)
            .ok_or(TextViewError::InvalidValue)
    }
}

#[derive(Clone)]
struct TextViewEmbeddedMeasure {
    child: Option<OwnerId>,
    pixels: Option<std::sync::Arc<crate::image::ImagePixels>>,
    width: f64,
    height: f64,
    baseline: f64,
}

struct TextViewEmbeddedBox {
    measure: TextViewEmbeddedMeasure,
    x: f64,
    y: f64,
    decoration: TextViewObjectSpan,
}

fn pixel(value: f64) -> Result<i32, TextViewError> {
    let value = value.round();
    if value.is_finite() && value >= f64::from(i32::MIN) && value <= f64::from(i32::MAX) {
        Ok(value as i32)
    } else {
        Err(TextViewError::InvalidValue)
    }
}

impl TextView {
    fn measure_anchor(
        &self,
        anchor: &TextChildAnchor,
    ) -> Result<TextViewEmbeddedMeasure, TextViewError> {
        let child = self
            .0
            .children
            .borrow()
            .iter()
            .find(|child| child.has_anchor(anchor))
            .cloned();
        match child {
            Some(child) => self.measure_child(&child),
            None => Ok(TextViewEmbeddedMeasure {
                child: None,
                pixels: None,
                width: 0.0,
                height: 0.0,
                baseline: 0.0,
            }),
        }
    }

    fn measure_child(
        &self,
        child: &TextViewChild,
    ) -> Result<TextViewEmbeddedMeasure, TextViewError> {
        let mut measured = TextViewEmbeddedMeasure {
            child: Some(child.owner),
            pixels: None,
            width: 0.0,
            height: 0.0,
            baseline: 0.0,
        };
        if child.state.is_visible() {
            let width = child
                .state
                .preferred_axis(crate::widget_layout::WidgetLayoutAxis::Horizontal, -1)
                .map_err(source)?;
            let (height, baselines) = child
                .state
                .preferred_height_and_baseline_for_width(width.natural)
                .map_err(source)?;
            if width.natural < 0 || height.natural < 0 {
                return Err(TextViewError::InvalidValue);
            }
            measured.width = f64::from(width.natural);
            measured.height = f64::from(height.natural);
            measured.baseline = f64::from(if baselines.natural < 0 {
                height.natural
            } else {
                baselines.natural.min(height.natural)
            });
        }
        Ok(measured)
    }

    // Children are allocated in the coordinates of the window that holds them: the text bin
    // window for anchored and text-window children, a border bin window, or the widget window.
    fn allocate_children(&self) -> Result<(), TextViewError> {
        self.prune_anchor_children()?;
        let children = self.0.children.borrow().clone();
        let (xoffset, yoffset) = self.scroll_origin();
        let layout = if children.iter().any(|child| child.is_anchored()) {
            Some(self.styled_layout(f64::from(self.0.display.allocation().width))?)
        } else {
            None
        };
        for child in children.iter().rev() {
            let position = child.position.borrow().clone();
            let (measure, x, y) = match position {
                // Every child of an anchor in this view takes the anchor run position at its own
                // size; the first one added sizes the run, as GTK allocate_child_widgets does.
                TextViewChildPosition::Anchor(anchor) => {
                    let primary = children
                        .iter()
                        .find(|other| other.has_anchor(&anchor))
                        .map(|other| other.owner);
                    let placement = layout.as_ref().and_then(|layout| {
                        layout
                            .embedded
                            .iter()
                            .find(|placement| placement.measure.child == primary)
                    });
                    let Some(placement) = placement else {
                        child.state.set_child_visible(false)?;
                        continue;
                    };
                    let measure = if primary == Some(child.owner) {
                        placement.measure.clone()
                    } else {
                        self.measure_child(child)?
                    };
                    (
                        measure,
                        placement.x - f64::from(xoffset),
                        placement.y - f64::from(yoffset),
                    )
                }
                TextViewChildPosition::Window { window, x, y } => {
                    let area = self.window_area(window)?;
                    if window != TextViewWindowType::Widget && (area.width <= 0 || area.height <= 0)
                    {
                        child.state.set_child_visible(false)?;
                        continue;
                    }
                    let (scroll_x, scroll_y) = window.scrolls();
                    let x = i64::from(x) - if scroll_x { i64::from(xoffset) } else { 0 };
                    let y = i64::from(y) - if scroll_y { i64::from(yoffset) } else { 0 };
                    (self.measure_child(child)?, x as f64, y as f64)
                }
            };
            let rectangle = GdkRectangle {
                x: pixel(x)?,
                y: pixel(y)?,
                width: pixel(measure.width)?,
                height: pixel(measure.height)?,
            };
            let shown = rectangle.width > 0 && rectangle.height > 0;
            child.state.set_child_visible(shown)?;
            if shown && child.state.is_visible() {
                child
                    .state
                    .size_allocate_with_baseline(rectangle, pixel(measure.baseline)?)
                    .map_err(source)?;
            }
        }
        Ok(())
    }

    // GTK draw: the text body, then each child, paints translated and clipped to the window
    // holding it; a native expose of one window paints only the children of that window.
    fn draw_children(&self, draw: &crate::widget::WidgetDraw) -> Result<(), TextViewError> {
        let target = draw.context.target_window()?;
        let allocation = self.widget().allocation();
        let mut items = vec![(self.0.display.clone(), TextViewWindowType::Text)];
        for child in self.0.children.borrow().iter().rev() {
            items.push((child.state.clone(), child.window_type()));
        }
        for (state, window) in items {
            if let Some(target) = &target {
                if !self
                    .get_window(window)
                    .is_some_and(|native| native.shares_object_with(target))
                {
                    continue;
                }
            }
            let area = self.window_area(window)?;
            let (Ok(width), Ok(height)) = (u32::try_from(area.width), u32::try_from(area.height))
            else {
                continue;
            };
            let x = i64::from(allocation.x) + i64::from(area.x);
            let y = i64::from(allocation.y) + i64::from(area.y);
            let viewport = crate::geometry::PixelRect::new(x, y, width, height).map_err(source)?;
            let Some(clip) = draw.context.clip.intersection(viewport) else {
                continue;
            };
            let mut context = draw.context.clone();
            context.clip = clip;
            state.draw(&context.translated(x, y).map_err(source)?)?;
        }
        Ok(())
    }

    /// GTK size_allocate geometry in widget-window coordinates: the text area (at least one pixel)
    /// inside the border windows, a border window beside it, or the widget; Private has none.
    fn window_area(&self, window: TextViewWindowType) -> Result<GdkRectangle, TextViewError> {
        let widget = self.widget().allocation();
        let borders = self.0.state.borrow().borders;
        let mut text = GdkRectangle {
            x: borders[BORDER_LEFT],
            y: borders[BORDER_TOP],
            width: (widget.width - borders[BORDER_LEFT] - borders[BORDER_RIGHT]).max(1),
            height: (widget.height - borders[BORDER_TOP] - borders[BORDER_BOTTOM]).max(1),
        };
        if (widget.width, widget.height) == UNALLOCATED_SIZE {
            (text.width, text.height) = self.0.text_window_size.get();
        } else {
            self.0.text_window_size.set((text.width, text.height));
        }
        Ok(match window {
            TextViewWindowType::Private => return Err(TextViewError::InvalidValue),
            TextViewWindowType::Widget => GdkRectangle {
                x: 0,
                y: 0,
                ..widget
            },
            TextViewWindowType::Text => text,
            TextViewWindowType::Left => GdkRectangle {
                x: 0,
                width: borders[BORDER_LEFT],
                ..text
            },
            TextViewWindowType::Right => GdkRectangle {
                x: text.x + text.width,
                width: borders[BORDER_RIGHT],
                ..text
            },
            TextViewWindowType::Top => GdkRectangle {
                y: 0,
                height: borders[BORDER_TOP],
                ..text
            },
            TextViewWindowType::Bottom => GdkRectangle {
                y: text.y + text.height,
                height: borders[BORDER_BOTTOM],
                ..text
            },
        })
    }

    // The window holding a child: the text body and anchored children use the text window.
    fn child_window_type(&self, child: &WidgetState) -> TextViewWindowType {
        if self.0.alignment.widget().shares_state_with(child) {
            return TextViewWindowType::Text;
        }
        self.0
            .children
            .borrow()
            .iter()
            .find(|item| item.state.shares_state_with(child))
            .map_or(TextViewWindowType::Widget, |item| item.window_type())
    }

    /// gtk_text_view_get_window: the widget window, or the bin window of the text or a border
    /// window; None before realization, for an absent border window and for the private window.
    pub fn get_window(&self, window: TextViewWindowType) -> Option<GdkWindow> {
        match window {
            TextViewWindowType::Private => None,
            TextViewWindowType::Widget => self
                .widget()
                .get_window()
                .filter(|_| self.widget().get_realized()),
            kind => self
                .0
                .native
                .borrow()
                .iter()
                .find(|native| native.kind == kind)
                .map(|native| native.bin.clone()),
        }
    }

    /// gtk_text_view_get_window_type: Widget for this view's widget window, else the type any
    /// TextView recorded on a text or border outer or bin window, and Private for other windows.
    pub fn get_window_type(&self, window: &GdkWindow) -> TextViewWindowType {
        if self
            .get_window(TextViewWindowType::Widget)
            .is_some_and(|own| own.shares_object_with(window))
        {
            return TextViewWindowType::Widget;
        }
        window
            .get_qdata(TEXT_VIEW_WINDOW_QDATA)
            .and_then(|data| data.downcast_ref::<TextViewWindowType>().copied())
            .unwrap_or(TextViewWindowType::Private)
    }

    // GTK text_window_realize and state_flags_changed: a sensitive realized view shows the
    // I-beam cursor on the text bin window, an insensitive one the parent cursor.
    fn sync_text_cursor(&self) -> Result<(), WidgetNativeError> {
        let Some(bin) = self.get_window(TextViewWindowType::Text) else {
            return Ok(());
        };
        let cursor = self
            .widget()
            .is_effectively_sensitive()
            .then(|| {
                let theme = crate::gdk_desktop::GdkCursorTheme::default();
                crate::gdk_desktop::GdkCursor::new_from_name(
                    &bin.get_display(),
                    TEXT_VIEW_TEXT_CURSOR,
                    &theme,
                )
                .ok()
            })
            .flatten();
        let target = bin.clone();
        crate::container::wait_window(
            &bin,
            async move { target.set_cursor(cursor.as_ref()).await },
        )
    }

    // GTK text_window_realize and unrealize: the input method's client window is the text bin
    // window while the view is realized.
    fn set_im_client_window(&self, bin: Option<&GdkWindow>) {
        let client = bin.and_then(|bin| {
            crate::gdk_device::GdkDeviceWindow::new(
                &bin.get_display(),
                u64::from(bin.native_window().id()),
            )
            .ok()
        });
        let result = self.0.context.set_client_window(client.as_ref());
        self.record(result.map_err(source));
        if bin.is_some() {
            if let Ok(layout) = self.layout_snapshot() {
                self.record(self.update_im_cursor_location(&layout));
            }
        }
    }

    // GTK's IM spot is the strong caret in logical text-bin coordinates. Keep the native
    // client separate: providers convert through ImContext::native_cursor_location once.
    fn update_im_cursor_location(
        &self,
        layout: &TextViewStyledLayout,
    ) -> Result<(), TextViewError> {
        if self.get_window(TextViewWindowType::Text).is_none()
            || self.0.im_cursor_updating.replace(true)
        {
            return Ok(());
        }
        struct Updating<'a>(&'a Cell<bool>);
        impl Drop for Updating<'_> {
            fn drop(&mut self) {
                self.0.set(false);
            }
        }
        let _updating = Updating(&self.0.im_cursor_updating);
        let image = layout.buffer.snapshot();
        let insert = image.iter_at_mark(image.insert_mark()).map_err(source)?;
        let [strong, _] = layout.cursor_locations(insert)?;
        let mut rectangle = pango_rectangle(strong)?;
        let (x, y) = self.scroll_origin();
        rectangle.x = rectangle
            .x
            .checked_sub(x)
            .ok_or(TextViewError::InvalidValue)?;
        rectangle.y = rectangle
            .y
            .checked_sub(y)
            .ok_or(TextViewError::InvalidValue)?;
        rectangle.width = 0;
        self.0
            .context
            .set_cursor_location(rectangle)
            .map_err(source)
    }

    // The text window always exists while realized; a border window only at a nonzero size.
    fn needs_native(&self, kind: TextViewWindowType) -> bool {
        kind == TextViewWindowType::Text || self.get_border_window_size(kind) > 0
    }

    // GTK realize: the widget window at the allocation, then the text window and each sized
    // border window; unrealized children are parented in the bin window that holds them.
    fn realize_native(&self) -> Result<(), WidgetNativeError> {
        let widget = self.widget();
        let window = crate::container::realize_own_window(
            &widget,
            GdkEventMask::VISIBILITY_NOTIFY
                .union(GdkEventMask::EXPOSURE)
                .union(GdkEventMask::SCROLL)
                .union(GdkEventMask::SMOOTH_SCROLL),
        )?;
        let created = TEXT_VIEW_NATIVE_KINDS
            .into_iter()
            .filter(|kind| self.needs_native(*kind))
            .try_for_each(|kind| self.create_native(&window, kind))
            .and_then(|()| self.parent_children());
        if let Err(error) = created {
            self.set_im_client_window(None);
            for native in std::mem::take(&mut *self.0.native.borrow_mut()) {
                let _ = self.destroy_native(&native);
            }
            let _ = widget.unregister_window(&window);
            let _ = widget.set_window(None);
            let _ = widget.set_realized(false);
            let _ = crate::container::wait_window(&window, window.destroy());
            return Err(error);
        }
        self.bind_realized_primary();
        Ok(())
    }

    // GTK text_window_realize: a shown outer window lowered below sibling child windows, and a
    // shown bin window at its origin selecting the text window input events.
    fn create_native(
        &self,
        parent: &GdkWindow,
        kind: TextViewWindowType,
    ) -> Result<(), WidgetNativeError> {
        let widget = self.widget();
        let area = self
            .window_area(kind)
            .map_err(|_| crate::gdk_window::GdkWindowError::CoordinateRange)?;
        let outer = crate::container::create_widget_child_window(
            &widget,
            parent,
            area,
            GdkEventMask::VISIBILITY_NOTIFY,
            false,
        )?;
        let local = GdkRectangle { x: 0, y: 0, ..area };
        let events = GdkEventMask::EXPOSURE
            .union(GdkEventMask::SCROLL)
            .union(GdkEventMask::SMOOTH_SCROLL)
            .union(GdkEventMask::KEY_PRESS)
            .union(GdkEventMask::BUTTON_PRESS)
            .union(GdkEventMask::BUTTON_RELEASE)
            .union(GdkEventMask::POINTER_MOTION);
        let bin = match crate::container::create_widget_child_window(
            &widget, &outer, local, events, false,
        ) {
            Ok(bin) => bin,
            Err(error) => {
                let _ = widget.unregister_window(&outer);
                let _ = crate::container::wait_window(&outer, outer.destroy());
                return Err(error);
            }
        };
        for window in [&outer, &bin] {
            window.set_qdata(TEXT_VIEW_WINDOW_QDATA, Some(Rc::new(kind)));
        }
        self.0.native.borrow_mut().push(TextViewNativeWindow {
            kind,
            outer: outer.clone(),
            bin: bin.clone(),
        });
        if kind == TextViewWindowType::Text {
            self.sync_text_cursor()?;
            self.set_im_client_window(Some(&bin));
        }
        crate::container::wait_window(&outer, async {
            outer.show().await?;
            outer.lower().await?;
            bin.show().await
        })
    }

    // Unregisters and destroys both windows of one text window, waiting on the display worker.
    fn destroy_native(&self, native: &TextViewNativeWindow) -> Result<(), WidgetNativeError> {
        let widget = self.widget();
        for window in [&native.bin, &native.outer] {
            window
                .native_display()
                .worker()
                .wait_native(crate::container::destroy_widget_child_window(
                    &widget, window,
                ))
                .map_err(crate::gdk_window::GdkWindowError::Worker)??;
        }
        Ok(())
    }

    // GTK text_view_child_set_parent_window for every child that is not realized yet; children
    // of the widget window inherit it.
    fn parent_children(&self) -> Result<(), WidgetNativeError> {
        let mut items = vec![(self.0.alignment.widget(), TextViewWindowType::Text)];
        for child in self.0.children.borrow().iter() {
            items.push((child.state.clone(), child.window_type()));
        }
        for (state, kind) in items {
            if !state.get_realized() {
                state.set_parent_window(
                    self.get_window(kind)
                        .filter(|_| kind != TextViewWindowType::Widget),
                )?;
            }
        }
        Ok(())
    }

    fn has_scrolled_window_ancestor(&self) -> bool {
        self.widget().has_ancestor_type("GtkScrolledWindow")
    }

    // Fallback mouse wheel / smooth scrolling for TextViews not wrapped in a ScrolledWindow.
    fn handle_standalone_scroll(&self, event: &crate::gdk_event::GdkEvent) -> bool {
        use crate::gdk_event::GdkScrollDirection as Direction;
        if self.has_scrolled_window_ancestor() {
            return false;
        }
        let shifted = event.get_state().unwrap_or(0) & 1 != 0;
        let (dx, dy) = if let Some(delta) = event.get_scroll_deltas() {
            if shifted {
                (delta.y, delta.x)
            } else {
                (delta.x, delta.y)
            }
        } else if let Some(direction) = event.get_scroll_direction() {
            let (raw_x, raw_y) = match direction {
                Direction::Up => (0.0, -1.0),
                Direction::Down => (0.0, 1.0),
                Direction::Left => (-1.0, 0.0),
                Direction::Right => (1.0, 0.0),
                Direction::Smooth => (0.0, 0.0),
            };
            if shifted {
                (raw_y, raw_x)
            } else {
                (raw_x, raw_y)
            }
        } else {
            return false;
        };
        let mut handled = false;
        for (delta, adjustment) in [(dx, self.get_hadjustment()), (dy, self.get_vadjustment())] {
            if delta == 0.0 || !delta.is_finite() {
                continue;
            }
            let snap = adjustment.snapshot();
            let high = (snap.upper - snap.page_size).max(snap.lower);
            if high <= snap.lower + 0.5 {
                continue;
            }
            let step = if snap.step_increment > 0.0 {
                snap.step_increment * 3.0
            } else {
                (snap.page_size.powf(2.0 / 3.0)).clamp(24.0, 120.0)
            };
            let target = (snap.value + delta * step).clamp(snap.lower, high);
            if (target - snap.value).abs() > f64::EPSILON && adjustment.set_value(target).is_ok() {
                handled = true;
            }
        }
        handled
    }

    // GTK map: visible children first, then the widget window; text windows show at realize.
    async fn map_native(&self) -> Result<Option<crate::x11::X11Request>, WidgetNativeError> {
        self.widget().map_container_default().await
    }

    // GTK unrealize: children leave the text windows, which are destroyed before the widget
    // window.
    async fn unrealize_native(&self) -> Result<Option<crate::x11::X11Request>, WidgetNativeError> {
        let widget = self.widget();
        if widget.get_mapped() {
            return Err(WidgetNativeError::AlreadyMapped);
        }
        let mut first = None;
        let mut states = vec![self.0.alignment.widget()];
        states.extend(
            self.0
                .children
                .borrow()
                .iter()
                .map(|child| child.state.clone()),
        );
        for state in states.into_iter().filter(|state| !state.is_destroyed()) {
            first = first.or(state.unrealize().await?);
            state.set_parent_window(None)?;
        }
        let natives = std::mem::take(&mut *self.0.native.borrow_mut());
        if natives
            .iter()
            .any(|native| native.kind == TextViewWindowType::Text)
        {
            self.set_im_client_window(None);
        }
        if self.0.realized_primary.replace(false) {
            self.bind_selection_clipboard(None);
        }
        for native in natives {
            for window in [&native.bin, &native.outer] {
                first =
                    first.or(crate::container::destroy_widget_child_window(&widget, window).await?);
            }
        }
        Ok(first.or(widget.unrealize_default().await?))
    }

    // GTK size_allocate on a realized view: the widget window follows the allocation, then each
    // outer window moves to its area and its bin window covers it.
    fn configure_natives(&self) -> Result<(), WidgetNativeError> {
        let natives: Vec<_> = self
            .0
            .native
            .borrow()
            .iter()
            .map(|native| (native.kind, native.outer.clone(), native.bin.clone()))
            .collect();
        for (kind, outer, bin) in natives {
            let area = self
                .window_area(kind)
                .map_err(|_| crate::gdk_window::GdkWindowError::CoordinateRange)?;
            crate::container::wait_window(&outer, async {
                outer
                    .move_resize(
                        f64::from(area.x),
                        f64::from(area.y),
                        f64::from(area.width),
                        f64::from(area.height),
                    )
                    .await?;
                bin.move_resize(0.0, 0.0, f64::from(area.width), f64::from(area.height))
                    .await
            })?;
        }
        Ok(())
    }

    // GTK set_window_width/height on a realized view: a border window appears at its first
    // nonzero size and is destroyed at zero after the children it held are unrealized.
    fn sync_border_native(&self, kind: TextViewWindowType) -> Result<(), TextViewError> {
        let widget = self.widget();
        if !widget.get_realized() {
            return Ok(());
        }
        let present = self.get_window(kind).is_some();
        if self.needs_native(kind) && !present {
            let parent = widget
                .get_window()
                .ok_or(WidgetNativeError::MissingWindow)
                .map_err(source)?;
            self.create_native(&parent, kind).map_err(source)?;
            return self.parent_children().map_err(source);
        }
        if self.needs_native(kind) || !present {
            return Ok(());
        }
        let index = self
            .0
            .native
            .borrow()
            .iter()
            .position(|native| native.kind == kind)
            .expect("present border window");
        let native = self.0.native.borrow_mut().remove(index);
        let held: Vec<_> = self
            .0
            .children
            .borrow()
            .iter()
            .filter(|child| child.window_type() == kind)
            .map(|child| child.state.clone())
            .collect();
        for state in held {
            native
                .bin
                .native_display()
                .worker()
                .wait_native(state.unrealize())
                .map_err(source)?
                .map_err(source)?;
            state.set_parent_window(None).map_err(source)?;
        }
        self.destroy_native(&native).map_err(source)
    }

    /// GTK's integer scroll origin: the buffer coordinates shown at the text window's corner.
    /// The top margin lies inside the text window above buffer y zero.
    fn scroll_origin(&self) -> (i32, i32) {
        let top = self.0.state.borrow().margins[0];
        (
            self.get_hadjustment().get_value() as i32,
            (self.get_vadjustment().get_value() as i32).saturating_sub(top),
        )
    }

    pub fn set_border_window_size(
        &self,
        window: TextViewWindowType,
        size: i32,
    ) -> Result<(), TextViewError> {
        self.ensure_live()?;
        let border = window.border().ok_or(TextViewError::InvalidValue)?;
        if size < 0 {
            return Err(TextViewError::InvalidValue);
        }
        if !replace_if_changed(&mut self.0.state.borrow_mut().borders[border], size) {
            return Ok(());
        }
        self.sync_border_native(window)?;
        self.synchronize()
    }

    /// Size of a border window; the text, widget and private windows report zero.
    pub fn get_border_window_size(&self, window: TextViewWindowType) -> i32 {
        window
            .border()
            .map_or(0, |border| self.0.state.borrow().borders[border])
    }

    pub fn buffer_to_window_coords(
        &self,
        window: TextViewWindowType,
        buffer_x: i32,
        buffer_y: i32,
    ) -> Result<(i32, i32), TextViewError> {
        let shift = self.window_shift(window)?;
        let (xoffset, yoffset) = self.scroll_origin();
        Ok((
            buffer_x.wrapping_sub(xoffset).wrapping_add(shift.0),
            buffer_y.wrapping_sub(yoffset).wrapping_add(shift.1),
        ))
    }

    pub fn window_to_buffer_coords(
        &self,
        window: TextViewWindowType,
        window_x: i32,
        window_y: i32,
    ) -> Result<(i32, i32), TextViewError> {
        let shift = self.window_shift(window)?;
        let (xoffset, yoffset) = self.scroll_origin();
        Ok((
            window_x.wrapping_sub(shift.0).wrapping_add(xoffset),
            window_y.wrapping_sub(shift.1).wrapping_add(yoffset),
        ))
    }

    // Offset from text-window coordinates to the coordinates of another window.
    fn window_shift(&self, window: TextViewWindowType) -> Result<(i32, i32), TextViewError> {
        let borders = self.0.state.borrow().borders;
        let text = self.window_area(TextViewWindowType::Text)?;
        Ok(match window {
            TextViewWindowType::Private => return Err(TextViewError::InvalidValue),
            TextViewWindowType::Text => (0, 0),
            TextViewWindowType::Widget => (borders[BORDER_LEFT], borders[BORDER_TOP]),
            TextViewWindowType::Left => (borders[BORDER_LEFT], 0),
            TextViewWindowType::Right => (-text.width, 0),
            TextViewWindowType::Top => (0, borders[BORDER_TOP]),
            TextViewWindowType::Bottom => (0, -text.height),
        })
    }
}

// One resolved paragraph is shared by shaping and every real soft-line reorder.
// Font/script selection remains an explicit render-service responsibility.
struct StyledParagraph<'a> {
    values: &'a TextAttributesValues,
    text: &'a str,
    source_bytes: &'a [usize],
    bidi: crate::text_bidi::TextBidiParagraph,
    shaping_levels: Vec<u8>,
    offset: usize,
    services: &'a TextViewRenderServices,
}

impl StyledParagraph<'_> {
    fn source_byte(&self, offset: usize) -> Result<usize, TextViewError> {
        let position = offset
            .checked_sub(self.offset)
            .ok_or(TextViewError::InvalidValue)?;
        Ok(*self
            .source_bytes
            .get(position)
            .ok_or(TextViewError::InvalidValue)?
            - self.source_bytes[0])
    }
}

// GTK's text-line topology owns paragraphs, including CR/LF from separate edits. Strong direction
// differs from UAX9 P2/P3: embedding controls count, isolates do not hide content.
struct StyledParagraphRange {
    start: usize,
    end: usize,
    strong: Option<crate::text_bidi::TextBidiDirection>,
    propagated: Option<crate::text_bidi::TextBidiDirection>,
}

fn styled_paragraph_ranges(
    image: &crate::text_buffer::TextBufferSnapshot,
) -> Result<Vec<StyledParagraphRange>, TextViewError> {
    use crate::text_bidi::{BidiClass, TextBidiDirection};
    let mut paragraphs = Vec::with_capacity(image.line_count());
    let mut previous = None;
    let bytes = image.byte_offsets();
    if image.text().contains('\0') {
        return Err(TextViewError::Source(
            "NUL-containing GTK paragraph direction segments are unfinished".to_owned(),
        ));
    }
    for (start, end) in image.paragraph_bounds() {
        let paragraph = &image.text()[bytes[start]..bytes[end]];
        let strong =
            paragraph
                .chars()
                // ASCII letters are left-to-right; no other ASCII character is strong.
                .filter(|character| !character.is_ascii() || character.is_ascii_alphabetic())
                .find_map(|character| match crate::text_bidi::bidi_class(character) {
                    BidiClass::L | BidiClass::Lre | BidiClass::Lro => {
                        Some(TextBidiDirection::LeftToRight)
                    }
                    BidiClass::R | BidiClass::Al | BidiClass::Rle | BidiClass::Rlo => {
                        Some(TextBidiDirection::RightToLeft)
                    }
                    _ => None,
                });
        if strong.is_some() {
            previous = strong;
        }
        paragraphs.push(StyledParagraphRange {
            start,
            end,
            strong,
            propagated: previous,
        });
    }
    let mut following = None;
    for paragraph in paragraphs.iter_mut().rev() {
        if paragraph.strong.is_some() {
            following = paragraph.strong;
        }
        if paragraph.propagated.is_none() {
            paragraph.propagated = following;
        }
    }
    Ok(paragraphs)
}

// Everything that decides how one paragraph is shaped and where its rows land.
#[derive(PartialEq)]
struct ParagraphKey {
    text: Box<str>,
    runs: Vec<crate::text_buffer::TextAttributeRun>,
    values: TextAttributesValues,
    // Selection boundaries split a run so its two halves can be painted apart.
    cuts: [Option<usize>; 2],
    right_to_left: bool,
    y: u64,
    width: u64,
}

// Finished rows of one paragraph with source offsets relative to its start.
struct ParagraphRows {
    key: ParagraphKey,
    lines: Vec<TextViewDisplayLine>,
    spans: Vec<TextViewLayoutSpan>,
    clusters: Vec<TextViewClusterBox>,
    tab_spans: Vec<TextViewObjectSpan>,
    next_y: f64,
    extent: f64,
}

// The view-wide inputs of shaping. A different font, size or default
// attribute starts the cache over.
#[derive(PartialEq)]
struct ParagraphCacheScope {
    font: Option<(TextFontDescription, usize)>,
    services: usize,
    options: ShapedTextLayoutOptions,
    script: [u8; 4],
    dpi: u64,
    keyboard: crate::text_run::TextShapeDirection,
    raster: crate::text_run::GlyphRasterOptions,
    base: TextAttributesValues,
    widget_direction: crate::widget_layout::WidgetLayoutDirection,
}

#[derive(Default)]
struct ParagraphCache {
    scope: Option<ParagraphCacheScope>,
    rows: std::collections::HashMap<u64, Rc<ParagraphRows>>,
    // Rows by paragraph number while text, tags and width stay as they are:
    // scrolling and caret moves then skip collecting each paragraph's styles.
    settled_for: Option<(u64, u64, u64)>,
    settled: std::collections::HashMap<usize, SettledRows>,
}

struct SettledRows {
    rows: Rc<ParagraphRows>,
    cursor: bool,
}

impl ParagraphRows {
    // Rows of a paragraph that starts at buffer offset start.
    fn append(&self, out: &mut StyledOutput, start: usize, paragraph: usize) {
        let rebase = |source: crate::editable::TextSelection| crate::editable::TextSelection {
            start: source.start + start,
            end: source.end + start,
        };
        let first = out.lines.len();
        out.lines.extend(self.lines.iter().map(|line| TextViewDisplayLine {
            source: rebase(line.source),
            paragraph,
            ..line.clone()
        }));
        out.spans.extend(self.spans.iter().map(|span| TextViewLayoutSpan {
            source: rebase(span.source),
            ..span.clone()
        }));
        out.clusters.extend(self.clusters.iter().map(|cluster| TextViewClusterBox {
            source: rebase(cluster.source),
            line: cluster.line + first,
            ..cluster.clone()
        }));
        out.tab_spans.extend(self.tab_spans.iter().map(|span| TextViewObjectSpan {
            source: rebase(span.source),
            ..span.clone()
        }));
    }
}

// A few screens of rows. Past that the oldest frames are not worth keeping.
const PARAGRAPH_CACHE_LIMIT: usize = 4096;

impl ParagraphKey {
    fn slot(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.text.hash(&mut hasher);
        self.y.hash(&mut hasher);
        self.width.hash(&mut hasher);
        hasher.finish()
    }
}

struct StyledPart {
    source: crate::editable::TextSelection,
    values: TextAttributesValues,
    text: String,
    layout: ShapedTextLayout,
    width: f64,
    ink_offset: f64,
    embedded: Option<TextViewEmbeddedMeasure>,
    tab: bool,
}

impl StyledPart {
    fn fitting_width(&self) -> f64 {
        if self.embedded.is_some()
            && (self.values.letter_spacing_active || self.values.letter_spacing != 0)
        {
            self.width
                + f64::from(self.values.letter_spacing)
                    / f64::from(crate::text_run::TEXT_LAYOUT_UNITS)
        } else {
            self.width
        }
    }

    fn first_run(&self) -> Result<&crate::text_run::ShapedTextRun, TextViewError> {
        Ok(self
            .layout
            .lines()
            .first()
            .ok_or(TextViewError::InvalidValue)?
            .run())
    }
}

#[derive(Clone, Copy)]
struct StyledTabField {
    part: usize,
    field: crate::text_layout::TextTabField,
}

struct StyledTabProbe {
    field: StyledTabField,
    adjustment: f64,
}

impl StyledTabField {
    // Pango 1.50 process_item: items after a non-left tab always fit; the tab absorbs them.
    fn absorbs_items(line: &StyledLine) -> bool {
        line.pending_tab
            .as_ref()
            .is_some_and(|tab| tab.field.is_aligned())
    }

    fn probe(mut self, parts: &[StyledPart]) -> Result<StyledTabProbe, TextViewError> {
        let before = self.field.advance();
        for part in parts {
            if part.embedded.is_some() {
                self.field
                    .push_object('\u{fffc}', part.fitting_width())
                    .map_err(source)?;
            } else {
                for line in part.layout.lines() {
                    self.field.push_run(line.run()).map_err(source)?;
                }
            }
        }
        Ok(StyledTabProbe {
            adjustment: self.field.advance() - before,
            field: self,
        })
    }
}

impl StyledTabProbe {
    fn commit(self, parts: &mut [StyledPart]) -> Result<StyledTabField, TextViewError> {
        let tab = parts
            .get_mut(self.field.part)
            .filter(|part| part.tab)
            .ok_or(TextViewError::InvalidValue)?;
        tab.width = self.field.field.advance();
        Ok(self.field)
    }
}

fn styled_line_items<'a>(
    parts: &'a mut [StyledPart],
    paragraph: &StyledParagraph<'_>,
) -> Result<Vec<crate::text_run::TextLineItem<'a>>, TextViewError> {
    let mut items = Vec::with_capacity(parts.len());
    for part in parts {
        let source_byte = paragraph.source_byte(part.source.start)?;
        items.push(if part.tab || part.embedded.is_some() {
            crate::text_run::TextLineItem::Object {
                width: &mut part.width,
                offset: &mut part.ink_offset,
                source_byte,
                letter_spacing: (part.values.letter_spacing_active
                    || part.values.letter_spacing != 0)
                    .then_some(part.values.letter_spacing),
            }
        } else {
            crate::text_run::TextLineItem::Glyphs {
                run: part.layout.single_line_run_mut().map_err(source)?,
                source_byte,
            }
        });
    }
    Ok(items)
}

fn refresh_styled_line_widths(parts: &mut [StyledPart]) -> Result<(), TextViewError> {
    for part in parts {
        if !part.tab && part.embedded.is_none() {
            part.layout.refresh_justified_span().map_err(source)?;
            part.width = part.first_run()?.advance()[0];
        }
    }
    Ok(())
}

// Accumulated display output of one styled layout pass.
#[derive(Default)]
struct StyledOutput {
    spans: Vec<TextViewLayoutSpan>,
    lines: Vec<TextViewDisplayLine>,
    clusters: Vec<TextViewClusterBox>,
    embedded: Vec<TextViewEmbeddedBox>,
    tab_spans: Vec<TextViewObjectSpan>,
}

// The display line being filled; wrap_geometry is the (x, available) pair of continuation lines.
struct StyledLine {
    parts: Vec<StyledPart>,
    start: usize,
    x: f64,
    y: f64,
    available: f64,
    width: f64,
    tab_index: usize,
    pending_tab: Option<StyledTabField>,
    wrap_geometry: (f64, f64),
    paragraph: usize,
}

impl TextView {
    pub fn set_render_services(
        &self,
        services: Option<Rc<TextViewRenderServices>>,
    ) -> Result<(), TextViewError> {
        if let Some(services) = &services {
            services.validate()?;
        }
        drop(self.0.render_services.replace(services));
        self.invalidate_layout();
        self.synchronize()
    }

    /// Explicit services, else services derived from the inherited widget text environment.
    fn render_services(&self) -> Result<Rc<TextViewRenderServices>, TextViewError> {
        if let Some(services) = self.0.render_services.borrow().clone() {
            return Ok(services);
        }
        self.derived_render_services().map(Rc::new)
    }

    // Inherited font map and text render services as Label uses them, the view CSS font, text
    // node color and selection subnode colors; screen font DPI and the CPU renderer.
    fn derived_render_services(&self) -> Result<TextViewRenderServices, TextViewError> {
        let missing =
            |what: &str| TextViewError::Source(format!("text view has no inherited {what}"));
        let widget = self.widget();
        let shared = widget
            .effective_label_render_services()?
            .ok_or_else(|| missing("text render services"))?;
        let map = widget
            .effective_font_map()?
            .ok_or_else(|| missing("font map"))?;
        widget.prepare_style_for_request().map_err(source)?;
        let context = widget.get_style_context().map_err(source)?;
        // Resolving the font captures the view's style on the way; use that capture.
        let (base, capture) = context
            .font_and_capture(context.get_state(), true)
            .map_err(source)?;
        let base = base.ok_or_else(|| missing("font description"))?;
        let dpi = crate::gdk_desktop::DEFAULT_SCREEN_FONT_DPI;
        let font_size = f64::from(base.size) / f64::from(crate::text_attributes::TEXT_FONT_SCALE)
            * if base.absolute_size {
                1.0
            } else {
                dpi / TEXT_VIEW_POINTS_PER_INCH
            };
        let flags = crate::widget_path::WidgetPathState::from_bits(widget.get_state_flags().bits())
            .map_err(|_| TextViewError::InvalidValue)?;
        let text = capture.child("text", &[], flags).map_err(source)?;
        let foreground = text.computed().color;
        let selection = text
            .child("selection", &[], flags)
            .map_err(source)?
            .computed();
        let direction =
            if widget.direction() == crate::widget_layout::WidgetLayoutDirection::RightToLeft {
                crate::text_run::TextShapeDirection::RightToLeft
            } else {
                crate::text_run::TextShapeDirection::LeftToRight
            };
        let mut options = ShapedTextLayoutOptions::new(
            crate::vector_path::PathPoint::new(0.0, 0.0).map_err(source)?,
            TEXT_VIEW_LAYOUT_WIDTH_LIMIT,
            font_size,
            direction,
        );
        options.missing_glyphs = shared.missing_glyphs;
        let decorations = crate::text_attributes::TextDecorationMetrics::pango_fallback(font_size)
            .map_err(source)?;
        let derived_font = Some((base.clone(), map.identity()));
        let mut services = TextViewRenderServices::new(
            Rc::new(crate::font_chooser::FontMapTextProvider { map, base }),
            Rc::new(crate::renderer::Renderer::software()),
            options,
            shared.shaping.script,
            dpi,
            foreground,
            selection.background,
            selection.color,
            decorations,
            shared.flatten,
            crate::vector_render::VectorCoverage::FourSamples,
        )?;
        services.derived_font = derived_font;
        Ok(services)
    }

    /// Lay out the buffer at this width for hit testing and painting.
    pub fn styled_layout(&self, width: f64) -> Result<Rc<TextViewStyledLayout>, TextViewError> {
        self.layout_rows(
            width,
            0,
            self.0.text_window_size.get().1.max(1) as u32,
            None,
        )
    }

    // A scroll paints only the newly exposed band. Hit testing and allocation
    // still request all rows in the viewport.
    fn layout_rows(
        &self,
        width: f64,
        first: u32,
        height: u32,
        services: Option<Rc<TextViewRenderServices>>,
    ) -> Result<Rc<TextViewStyledLayout>, TextViewError> {
        if !width.is_finite() || !(0.0..=TEXT_VIEW_LAYOUT_WIDTH_LIMIT).contains(&width) {
            return Err(TextViewError::InvalidValue);
        }
        let top = f64::from(self.scroll_origin().1) + f64::from(first);
        let bottom = top + f64::from(height);
        let base = self.base_attributes();
        let fixed_rows = self.0.viewport_only.get()
            && self.get_monospace()
            && base.wrap_mode == TextAttributeWrap::None;
        // Line boundaries and bidi direction belong to the buffer revision.
        // A new strip of the same document only needs fresh glyph positions.
        let previous = self.layout_snapshot().ok();
        if let Some(layout) = previous.as_ref() {
            let (old_width, old_top, old_bottom) = layout.viewport;
            if old_width == width && (!fixed_rows || (old_top <= top && bottom <= old_bottom)) {
                return Ok(layout.clone());
            }
        }
        let services = services.map_or_else(|| self.render_services(), Ok)?;
        // Services the caller set explicitly are identified by their allocation,
        // which the view keeps alive for as long as they are in use.
        let services_identity = if services.derived_font.is_some() {
            0
        } else {
            Rc::as_ptr(&services) as usize
        };
        let services = services.as_ref();
        let widget_direction = self.widget().direction();
        let buffer = self.get_buffer();
        let image = buffer.snapshot();
        let tag_table = buffer.tag_table().snapshot();
        let text = image.text();
        let objects = image.embedded_objects();
        let selection = image.selection_bounds();
        let bytes = image.byte_offsets();
        let values_at = |position: usize| {
            let iter = image.iter_at_offset(position as i64).map_err(source)?;
            buffer
                .attributes_at(iter, &base)
                .map(|(values, _)| values)
                .map_err(source)
        };
        // Paragraph boundaries follow the text alone, whatever else went stale.
        let known = self.0.styled_layout.borrow().clone().filter(|layout| {
            layout.buffer.same_buffer(&buffer) && layout.text_generation == image.text_generation()
        });
        drop(previous);
        // Rows scrolled out of view still count toward the width, as in GTK.
        // Otherwise the horizontal scrollbar comes and goes with the rows on
        // screen, and each change lays the whole window out again.
        let seen_width = known
            .as_ref()
            .filter(|layout| fixed_rows && layout.epoch == self.0.layout_epoch.get())
            .map_or(0.0, |layout| layout.width);
        let paragraphs = match known {
            Some(layout) => layout.paragraphs.clone(),
            None => Rc::new(styled_paragraph_ranges(&image)?),
        };
        let mut out = StyledOutput {
            lines: Vec::with_capacity(paragraphs.len()),
            ..StyledOutput::default()
        };
        let cursor_paragraph = image
            .iter_at_mark(image.insert_mark())
            .map_err(source)?
            .get_line(&image)
            .map_err(source)?;
        let mut y = 0.0;
        let mut maximum_width = seen_width;
        let mut shaped = if fixed_rows { 0..0 } else { 0..paragraphs.len() };
        {
            let scope = ParagraphCacheScope {
                font: services.derived_font.clone(),
                services: services_identity,
                options: services.options,
                script: services.script,
                dpi: services.dpi.to_bits(),
                keyboard: services.keyboard_direction,
                raster: services.raster,
                base: base.clone(),
                widget_direction,
            };
            let mut cache = self.0.paragraph_cache.borrow_mut();
            if cache.scope.as_ref() != Some(&scope) || cache.rows.len() > PARAGRAPH_CACHE_LIMIT {
                cache.rows.clear();
                cache.settled.clear();
                cache.scope = Some(scope);
            }
            let settled_for = (
                image.text_generation(),
                self.0.layout_epoch.get(),
                width.to_bits(),
            );
            if cache.settled_for != Some(settled_for) {
                cache.settled.clear();
                cache.settled_for = Some(settled_for);
            }
        }
        let mut row_tokens = Vec::new();
        for (paragraph, range) in paragraphs.iter().enumerate() {
            let (start, end) = (range.start, range.end);
            let placeholder = fixed_rows
                && paragraph > 0
                && (y + out.lines[0].height * 2.0 < top || y > bottom + out.lines[0].height);
            if fixed_rows && paragraph > 0 && !placeholder {
                if shaped.is_empty() {
                    shaped.start = paragraph;
                }
                shaped.end = paragraph + 1;
            }
            if placeholder && paragraph != cursor_paragraph {
                let mut row = out.lines[0].clone();
                row.source = crate::editable::TextSelection { start, end };
                row.paragraph = paragraph;
                row.baseline += y - row.y;
                row.y = y;
                row.width = 0.0;
                row.advance = 0.0;
                row.background = None;
                y += row.height;
                out.lines.push(row);
                continue;
            }
            // An empty selection paints nothing, so it splits no run.
            let cuts = [selection.start, selection.end].map(|cut| {
                (!selection.is_empty() && start < cut && cut < end).then(|| cut - start)
            });
            let settled = self
                .0
                .paragraph_cache
                .borrow()
                .settled
                .get(&paragraph)
                .filter(|known| {
                    known.cursor == (paragraph == cursor_paragraph)
                        && known.rows.key.y == y.to_bits()
                        && known.rows.key.cuts == cuts
                })
                .map(|known| known.rows.clone());
            if let Some(rows) = settled {
                rows.append(&mut out, start, paragraph);
                y = rows.next_y;
                maximum_width = maximum_width.max(rows.extent);
                row_tokens.push((paragraph, rows));
                continue;
            }
            let attributes = image
                .attribute_runs(
                    image.iter_at_offset(start as i64).map_err(source)?,
                    image.iter_at_offset(end as i64).map_err(source)?,
                    &base,
                )
                .map_err(source)?;
            let paragraph_values = values_at(start)?;
            y += f64::from(paragraph_values.pixels_above_lines);
            let paragraph_direction = if paragraph == cursor_paragraph && range.strong.is_none() {
                Some(
                    if services.keyboard_direction
                        == crate::text_run::TextShapeDirection::RightToLeft
                    {
                        crate::text_bidi::TextBidiDirection::RightToLeft
                    } else {
                        crate::text_bidi::TextBidiDirection::LeftToRight
                    },
                )
            } else {
                range.propagated
            };
            let paragraph_rtl = paragraph_direction.map_or_else(
                || match paragraph_values.direction {
                    crate::text_attributes::TextDirection::LeftToRight => false,
                    crate::text_attributes::TextDirection::RightToLeft => true,
                    crate::text_attributes::TextDirection::None => {
                        widget_direction == crate::widget_layout::WidgetLayoutDirection::RightToLeft
                    }
                },
                |direction| direction == crate::text_bidi::TextBidiDirection::RightToLeft,
            );
            let paragraph_text = &text[bytes[start]..bytes[end]];
            // An unchanged paragraph at an unchanged place keeps its rows. Only
            // absolute positions in the buffer and the row list differ.
            let first_object = objects.partition_point(|slot| slot.offset < start);
            let cacheable = objects.get(first_object).is_none_or(|slot| slot.offset >= end);
            let key = cacheable.then(|| ParagraphKey {
                text: paragraph_text.into(),
                runs: attributes
                    .iter()
                    .map(|run| crate::text_buffer::TextAttributeRun {
                        range: crate::editable::TextSelection {
                            start: run.range.start.saturating_sub(start),
                            end: run.range.end.saturating_sub(start),
                        },
                        values: run.values.clone(),
                    })
                    .collect(),
                values: paragraph_values.clone(),
                cuts,
                right_to_left: paragraph_rtl,
                y: (y - f64::from(paragraph_values.pixels_above_lines)).to_bits(),
                width: width.to_bits(),
            });
            let slot = key.as_ref().map(ParagraphKey::slot);
            let rows_before = [
                out.lines.len(),
                out.spans.len(),
                out.clusters.len(),
                out.tab_spans.len(),
                out.embedded.len(),
            ];
            if let (Some(key), Some(slot)) = (&key, slot) {
                let known = self.0.paragraph_cache.borrow().rows.get(&slot).cloned();
                if let Some(rows) = known.filter(|rows| rows.key == *key) {
                    rows.append(&mut out, start, paragraph);
                    y = rows.next_y;
                    maximum_width = maximum_width.max(rows.extent);
                    self.0.paragraph_cache.borrow_mut().settled.insert(
                        paragraph,
                        SettledRows {
                            rows: rows.clone(),
                            cursor: paragraph == cursor_paragraph,
                        },
                    );
                    row_tokens.push((paragraph, rows));
                    continue;
                }
            }
            let bidi = crate::text_bidi::TextBidiParagraph::resolve(
                paragraph_text,
                Some(if paragraph_rtl {
                    crate::text_bidi::TextBidiDirection::RightToLeft
                } else {
                    crate::text_bidi::TextBidiDirection::LeftToRight
                }),
            )
            .map_err(source)?;
            let mixed = bidi
                .levels()
                .iter()
                .flatten()
                .any(|level| (*level % 2 != 0) != paragraph_rtl);
            if mixed
                && attributes.iter().any(|run| {
                    run.range.start < end && run.range.end > start && run.values.invisible
                })
            {
                return Err(TextViewError::Source(
                    "mixed-direction invisible text itemization is unfinished".to_owned(),
                ));
            }
            let has_bidi_content = bidi.levels().iter().any(Option::is_some);
            let shaping_levels = bidi.shaping_levels();
            let cursor_boundaries = crate::text_boundaries::TextCursorMap::for_gtk_paragraph(
                paragraph_text,
                usize::MAX,
            )
            .map_err(source)?;
            let line_breaks =
                crate::text_boundaries::TextLineBreakMap::new(paragraph_text, usize::MAX)
                    .map_err(source)?;
            let is_cursor_position = |offset: usize| {
                cursor_boundaries
                    .is_cursor_position(offset - start)
                    .map_err(source)
            };
            let paragraph_source = StyledParagraph {
                values: &paragraph_values,
                text: paragraph_text,
                source_bytes: &bytes[start..=end],
                bidi,
                shaping_levels,
                offset: start,
                services,
            };
            let indent = f64::from(paragraph_values.indent);
            let line_geometry = |first: bool| {
                let inset = if first {
                    indent.max(0.0)
                } else {
                    (-indent).max(0.0)
                };
                (
                    f64::from(paragraph_values.left_margin)
                        + if paragraph_rtl { 0.0 } else { inset },
                    (width
                        - f64::from(paragraph_values.left_margin)
                        - f64::from(paragraph_values.right_margin)
                        - inset)
                        .max(0.0),
                )
            };
            let tab_offset = |first: bool| {
                if paragraph_values.justification == TextJustification::Center {
                    0.0
                } else if first {
                    indent.max(0.0)
                } else {
                    (-indent).max(0.0)
                }
            };
            let tabs = if paragraph_text.contains('\t') {
                let mut default_values = paragraph_values.clone();
                default_values.invisible = false;
                default_values.font_features = None;
                default_values.letter_spacing = 0;
                default_values.letter_spacing_active = false;
                let measured = self.shape_styled_part(
                    TEXT_TAB_DEFAULT_SPACES,
                    start,
                    default_values,
                    services,
                    None,
                )?;
                let interval = measured
                    .layout
                    .lines()
                    .first()
                    .map_or(0.0, |line| line.run().advance()[0]);
                Some(
                    TextTabStops::from_array(paragraph_values.tabs.as_ref(), interval)
                        .map_err(source)?,
                )
            } else {
                None
            };
            let (x, available) = line_geometry(true);
            let mut line = StyledLine {
                parts: Vec::new(),
                start,
                x,
                y,
                available,
                width: 0.0,
                tab_index: 0,
                pending_tab: None,
                wrap_geometry: line_geometry(false),
                paragraph,
            };
            let mut position = start;
            while position < end {
                if text[bytes[position]..].starts_with('\u{2028}') {
                    if !values_at(position)?.invisible {
                        if line.parts.is_empty() {
                            line.parts.push(self.shape_styled_part(
                                "",
                                position,
                                paragraph_values.clone(),
                                services,
                                Some(&paragraph_source),
                            )?);
                        }
                        self.break_styled_line(
                            &mut line,
                            position,
                            position + 1,
                            &paragraph_source,
                            &mut out,
                        )?;
                    }
                    position += 1;
                    continue;
                }
                if text.as_bytes()[bytes[position]] == b'\t' {
                    let values = values_at(position)?;
                    if !values.invisible {
                        let tabs = tabs.as_ref().ok_or(TextViewError::InvalidValue)?;
                        let mut placement = tabs
                            .placement(line.width, tab_offset(line.start == start), line.tab_index)
                            .map_err(source)?;
                        if paragraph_values.wrap_mode != TextAttributeWrap::None
                            && line.width + placement.advance > line.available
                            && !line.parts.is_empty()
                        {
                            self.break_styled_line(
                                &mut line,
                                position,
                                position,
                                &paragraph_source,
                                &mut out,
                            )?;
                            placement = tabs
                                .placement(line.width, tab_offset(false), line.tab_index)
                                .map_err(source)?;
                        }
                        let field =
                            crate::text_layout::TextTabField::new(placement).map_err(source)?;
                        let mut part = self.shape_styled_part(
                            "",
                            position,
                            values,
                            services,
                            Some(&paragraph_source),
                        )?;
                        part.source.end = position + 1;
                        part.width = placement.advance;
                        part.tab = true;
                        line.width += placement.advance;
                        line.tab_index = placement.index;
                        line.pending_tab = Some(StyledTabField {
                            part: line.parts.len(),
                            field,
                        });
                        line.parts.push(part);
                    }
                    position += 1;
                    continue;
                }
                let mut token_end = position + 1;
                while token_end < end && !text[bytes[token_end]..].starts_with(['\t', '\u{2028}']) {
                    if line_breaks
                        .at(token_end - start)
                        .map_err(source)?
                        .opportunity
                        != crate::text_boundaries::TextLineBreak::Prohibited
                        && is_cursor_position(token_end)?
                    {
                        break;
                    }
                    token_end += 1;
                }
                let mut token = Vec::new();
                let mut token_width = 0.0;
                let first_run = attributes.partition_point(|run| run.range.end <= position);
                for run in attributes[first_run..]
                    .iter()
                    .take_while(|run| run.range.start < token_end)
                {
                    let part_start = position.max(run.range.start);
                    let part_end = token_end.min(run.range.end);
                    if run.values.invisible || !has_bidi_content {
                        continue;
                    }
                    let mut cuts = vec![part_start, part_end];
                    for boundary in [selection.start, selection.end] {
                        if part_start < boundary && boundary < part_end {
                            cuts.push(boundary);
                        }
                    }
                    let first_object = objects.partition_point(|slot| slot.offset < part_start);
                    for slot in objects[first_object..]
                        .iter()
                        .take_while(|slot| slot.offset < part_end)
                    {
                        for boundary in [slot.offset, slot.offset + 1] {
                            if part_start < boundary && boundary < part_end {
                                cuts.push(boundary);
                            }
                        }
                    }
                    let classes = paragraph_source.bidi.classes();
                    let levels = &paragraph_source.shaping_levels;
                    let resettable = |class| {
                        use crate::text_bidi::BidiClass;
                        matches!(
                            class,
                            BidiClass::Ws
                                | BidiClass::S
                                | BidiClass::Lri
                                | BidiClass::Rli
                                | BidiClass::Fsi
                                | BidiClass::Pdi
                        )
                    };
                    for boundary in part_start + 1..part_end {
                        let local = boundary - start;
                        if levels[local - 1] != levels[local]
                            || resettable(classes[local - 1]) != resettable(classes[local])
                        {
                            cuts.push(boundary);
                        }
                    }
                    cuts.sort_unstable();
                    cuts.dedup();
                    for pair in cuts.windows(2) {
                        let level = paragraph_source.shaping_levels[pair[0] - start];
                        let mut values = run.values.clone();
                        values.direction = if level % 2 == 0 {
                            crate::text_attributes::TextDirection::LeftToRight
                        } else {
                            crate::text_attributes::TextDirection::RightToLeft
                        };
                        let object = objects
                            .binary_search_by_key(&pair[0], |slot| slot.offset)
                            .ok()
                            .map(|index| &objects[index]);
                        let mut part = self.shape_styled_part(
                            if object.is_some() {
                                ""
                            } else {
                                &text[bytes[pair[0]]..bytes[pair[1]]]
                            },
                            pair[0],
                            values,
                            services,
                            Some(&paragraph_source),
                        )?;
                        if let Some(slot) = object {
                            let measured = match &slot.object {
                                TextEmbeddedObject::ChildAnchor(anchor) => {
                                    self.measure_anchor(anchor)?
                                }
                                TextEmbeddedObject::Image(pixels) => {
                                    let dimensions = pixels.dimensions();
                                    TextViewEmbeddedMeasure {
                                        child: None,
                                        pixels: Some(pixels.clone()),
                                        width: f64::from(dimensions.width()),
                                        height: f64::from(dimensions.height()),
                                        baseline: f64::from(dimensions.height()),
                                    }
                                }
                            };
                            part.source.end = pair[1];
                            part.text = "\u{fffc}".to_owned();
                            part.width = measured.width;
                            part.embedded = Some(measured);
                        }
                        token_width += part.fitting_width();
                        token.push(part);
                    }
                }
                let mut token_probe = line
                    .pending_tab
                    .map(|field| field.probe(&token))
                    .transpose()?;
                let mut token_adjustment =
                    token_probe.as_ref().map_or(0.0, |probe| probe.adjustment);
                let absorbed = StyledTabField::absorbs_items(&line);
                let final_space = if token_end < end && !absorbed {
                    token
                        .last()
                        .filter(|part| {
                            part.source.end == token_end && !part.tab && part.embedded.is_none()
                        })
                        .and_then(|part| part.layout.lines().last())
                        .map(|shaped| shaped.run().final_space_advance())
                        .transpose()
                        .map_err(source)?
                        .unwrap_or(0.0)
                } else {
                    0.0
                };
                if matches!(
                    paragraph_values.wrap_mode,
                    TextAttributeWrap::Word | TextAttributeWrap::WordCharacter
                ) && line.width + token_width - final_space + token_adjustment > line.available
                    && !line.parts.is_empty()
                    && !absorbed
                {
                    self.break_styled_line(
                        &mut line,
                        position,
                        position,
                        &paragraph_source,
                        &mut out,
                    )?;
                    token_probe = None;
                    token_adjustment = 0.0;
                }
                if paragraph_values.wrap_mode == TextAttributeWrap::Character
                    || (paragraph_values.wrap_mode == TextAttributeWrap::WordCharacter
                        && token_width - final_space + token_adjustment > line.available)
                {
                    for part in token {
                        if part.embedded.is_some() {
                            self.place_wrapped_atom(
                                &mut line,
                                part,
                                &is_cursor_position,
                                &paragraph_source,
                                &mut out,
                            )?;
                            continue;
                        }
                        let mut boundaries = vec![0, part.text.len()];
                        if let Some(shaped) = part.layout.lines().first() {
                            for glyph in shaped.run().glyphs() {
                                if !glyph.source.unsafe_to_break {
                                    boundaries.push(glyph.source.byte_cluster);
                                }
                            }
                        }
                        boundaries.sort_unstable();
                        boundaries.dedup();
                        for pair in boundaries.windows(2) {
                            let offset = bytes
                                .binary_search(&(bytes[part.source.start] + pair[0]))
                                .map_err(|_| TextViewError::InvalidValue)?;
                            let atom = self.shape_styled_part(
                                &part.text[pair[0]..pair[1]],
                                offset,
                                part.values.clone(),
                                services,
                                Some(&paragraph_source),
                            )?;
                            self.place_wrapped_atom(
                                &mut line,
                                atom,
                                &is_cursor_position,
                                &paragraph_source,
                                &mut out,
                            )?;
                        }
                    }
                } else {
                    if let Some(probe) = token_probe {
                        line.pending_tab = Some(probe.commit(&mut line.parts)?);
                    }
                    line.width += token_width + token_adjustment;
                    line.parts.extend(token);
                }
                position = token_end;
            }
            if line.parts.is_empty() {
                line.parts.push(self.shape_styled_part(
                    "",
                    end,
                    paragraph_values.clone(),
                    services,
                    Some(&paragraph_source),
                )?);
            }
            self.finish_styled_line(
                std::mem::take(&mut line.parts),
                line.start,
                end,
                paragraph,
                line.x,
                line.y,
                line.available,
                &paragraph_source,
                &mut out,
            )?;
            let last = out.lines.last().expect("paragraph line");
            y = line.y + last.height + f64::from(paragraph_values.pixels_below_lines);
            let extent = last.x + last.width + f64::from(paragraph_values.right_margin);
            maximum_width = maximum_width.max(extent);
            if let (Some(key), Some(slot)) = (key, slot)
                && out.embedded.len() == rows_before[4]
            {
                let local = |source: crate::editable::TextSelection| {
                    crate::editable::TextSelection {
                        start: source.start - start,
                        end: source.end - start,
                    }
                };
                let rows = ParagraphRows {
                    key,
                    lines: out.lines[rows_before[0]..]
                        .iter()
                        .map(|line| TextViewDisplayLine {
                            source: local(line.source),
                            paragraph: 0,
                            ..line.clone()
                        })
                        .collect(),
                    spans: out.spans[rows_before[1]..]
                        .iter()
                        .map(|span| TextViewLayoutSpan {
                            source: local(span.source),
                            ..span.clone()
                        })
                        .collect(),
                    clusters: out.clusters[rows_before[2]..]
                        .iter()
                        .map(|cluster| TextViewClusterBox {
                            source: local(cluster.source),
                            line: cluster.line - rows_before[0],
                            ..cluster.clone()
                        })
                        .collect(),
                    tab_spans: out.tab_spans[rows_before[3]..]
                        .iter()
                        .map(|span| TextViewObjectSpan {
                            source: local(span.source),
                            ..span.clone()
                        })
                        .collect(),
                    next_y: y,
                    extent,
                };
                let rows = Rc::new(rows);
                let mut cache = self.0.paragraph_cache.borrow_mut();
                cache.rows.insert(slot, rows.clone());
                cache.settled.insert(
                    paragraph,
                    SettledRows {
                        rows: rows.clone(),
                        cursor: paragraph == cursor_paragraph,
                    },
                );
                row_tokens.push((paragraph, rows));
            }
        }
        maximum_width = out
            .lines
            .iter()
            .map(|line| line.x + line.width + line.margin_right)
            .fold(maximum_width, f64::max);
        let caret_neutral = services.keyboard_direction
            != crate::text_run::TextShapeDirection::RightToLeft
            && widget_direction != crate::widget_layout::WidgetLayoutDirection::RightToLeft
            && !paragraphs.iter().any(|range| {
                range.propagated == Some(crate::text_bidi::TextBidiDirection::RightToLeft)
            });
        let layout = Rc::new(TextViewStyledLayout {
            caret_em: services.options.font_size * base.font_scale,
            viewport: (width, top, bottom),
            paragraphs,
            text_generation: image.text_generation(),
            epoch: self.0.layout_epoch.get(),
            selection,
            cursor_paragraph,
            shaped,
            caret_neutral,
            row_tokens,
            buffer,
            tag_table,
            widget_direction,
            width: maximum_width,
            height: y,
            spans: out.spans,
            lines: out.lines,
            clusters: out.clusters,
            embedded: out.embedded,
            tab_spans: out.tab_spans,
        });
        self.0.styled_layout.replace(Some(layout.clone()));
        // Edits no longer pass through a window allocation, so a frame covering
        // the whole text window keeps the scroll range current itself.
        if self.0.viewport_only.get()
            && self.0.first_validated.get()
            && first == 0
            && i64::from(height) >= i64::from(self.0.text_window_size.get().1)
        {
            let margins = self.0.state.borrow().margins;
            let content = [
                layout.width + TEXT_VIEW_SPACE_FOR_CURSOR,
                layout.height + f64::from(margins[0]) + f64::from(margins[1]),
            ];
            if self.0.content_size.get() != content {
                self.update_adjustments(&layout)?;
            }
        }
        self.update_im_cursor_location(&layout)?;
        Ok(layout)
    }

    // Ends the current display line at end and starts a continuation line at next_start.
    fn break_styled_line(
        &self,
        line: &mut StyledLine,
        end: usize,
        next_start: usize,
        paragraph: &StyledParagraph<'_>,
        out: &mut StyledOutput,
    ) -> Result<(), TextViewError> {
        self.finish_styled_line(
            std::mem::take(&mut line.parts),
            line.start,
            end,
            line.paragraph,
            line.x,
            line.y,
            line.available,
            paragraph,
            out,
        )?;
        line.y += out.lines.last().expect("finished line").height
            + f64::from(paragraph.values.pixels_inside_wrap);
        line.start = next_start;
        line.width = 0.0;
        line.tab_index = 0;
        line.pending_tab = None;
        (line.x, line.available) = line.wrap_geometry;
        Ok(())
    }

    // Character wrapping: an atom that overflows at a cursor position starts a new line.
    fn place_wrapped_atom(
        &self,
        line: &mut StyledLine,
        atom: StyledPart,
        is_cursor_position: &dyn Fn(usize) -> Result<bool, TextViewError>,
        paragraph: &StyledParagraph<'_>,
        out: &mut StyledOutput,
    ) -> Result<(), TextViewError> {
        let mut probe = line
            .pending_tab
            .map(|field| field.probe(std::slice::from_ref(&atom)))
            .transpose()?;
        let mut adjustment = probe.as_ref().map_or(0.0, |probe| probe.adjustment);
        if line.width + atom.fitting_width() + adjustment > line.available
            && !line.parts.is_empty()
            && !StyledTabField::absorbs_items(line)
            && is_cursor_position(atom.source.start)?
        {
            let offset = atom.source.start;
            self.break_styled_line(line, offset, offset, paragraph, out)?;
            probe = None;
            adjustment = 0.0;
        }
        if let Some(probe) = probe {
            line.pending_tab = Some(probe.commit(&mut line.parts)?);
        }
        line.width += atom.fitting_width() + adjustment;
        line.parts.push(atom);
        Ok(())
    }

    fn shape_styled_part(
        &self,
        text: &str,
        offset: usize,
        values: TextAttributesValues,
        services: &TextViewRenderServices,
        paragraph: Option<&StyledParagraph<'_>>,
    ) -> Result<StyledPart, TextViewError> {
        let mut shaping = values.clone();
        shaping.left_margin = 0;
        shaping.right_margin = 0;
        shaping.indent = 0;
        shaping.pixels_above_lines = 0;
        shaping.pixels_below_lines = 0;
        shaping.pixels_inside_wrap = 0;
        shaping.rise = 0;
        shaping.wrap_mode = TextAttributeWrap::None;
        shaping.justification = TextJustification::Left;
        shaping.paragraph_background = None;
        shaping.tabs = None;
        let mut options = services.options;
        options.width = TEXT_VIEW_LAYOUT_WIDTH_LIMIT;
        options.origin = crate::vector_path::PathPoint::new(0.0, 0.0).map_err(source)?;
        let mut layout = shaping
            .shape_paragraph_with_raster(
                text,
                services.provider.as_ref(),
                options,
                services.script,
                services.dpi,
                services.raster,
            )
            .map_err(source)?;
        if let Some(paragraph) = paragraph {
            let source_byte = paragraph.source_byte(offset)?;
            layout
                .single_line_run_mut()
                .map_err(source)?
                .retain_item_letter_spacing(paragraph.text, source_byte)
                .map_err(source)?;
            layout.refresh_justified_span().map_err(source)?;
        }
        let width = layout
            .lines()
            .iter()
            .map(|line| line.run().advance()[0])
            .sum();
        Ok(StyledPart {
            ink_offset: 0.0,
            source: crate::editable::TextSelection {
                start: offset,
                end: offset + text.chars().count(),
            },
            values,
            text: text.to_owned(),
            layout,
            width,
            embedded: None,
            tab: false,
        })
    }

    fn reorder_styled_parts(
        &self,
        parts: Vec<StyledPart>,
        start: usize,
        end: usize,
        paragraph: &StyledParagraph<'_>,
    ) -> Result<Vec<StyledPart>, TextViewError> {
        let runs = paragraph
            .bidi
            .visual_runs(start - paragraph.offset..end - paragraph.offset)
            .map_err(source)?;
        let starts: Vec<_> = parts.iter().map(|part| part.source.start).collect();
        let mut pending: Vec<_> = parts.into_iter().map(Some).collect();
        let mut ordered = Vec::with_capacity(pending.len());
        let mut selected = Vec::new();
        for run in runs {
            let range = run.scalars.start + paragraph.offset..run.scalars.end + paragraph.offset;
            let first = starts.partition_point(|start| *start < range.start);
            let last = starts.partition_point(|start| *start < range.end);
            for slot in &mut pending[first..last] {
                if slot.as_ref().is_some_and(|part| {
                    part.source.start < part.source.end && part.source.end <= range.end
                }) {
                    selected.extend(slot.take());
                }
            }
            if run.level % 2 != 0 {
                selected.reverse();
            }
            let direction = if run.level % 2 == 0 {
                crate::text_attributes::TextDirection::LeftToRight
            } else {
                crate::text_attributes::TextDirection::RightToLeft
            };
            for mut part in selected.drain(..) {
                if part.values.direction != direction {
                    part.values.direction = direction;
                    if part.embedded.is_none() && !part.tab {
                        let reshaped = self.shape_styled_part(
                            &part.text,
                            part.source.start,
                            part.values.clone(),
                            paragraph.services,
                            Some(paragraph),
                        )?;
                        if reshaped.width != part.width {
                            return Err(TextViewError::Source(
                                "line-end bidi reshaping changes measured width".to_owned(),
                            ));
                        }
                        part = reshaped;
                    }
                }
                ordered.push(part);
            }
        }
        for part in pending.into_iter().flatten() {
            if part.source.start != part.source.end {
                return Err(TextViewError::Source(
                    "bidi run crosses a styled source boundary".to_owned(),
                ));
            }
            ordered.push(part);
        }
        Ok(ordered)
    }

    fn finish_styled_line(
        &self,
        parts: Vec<StyledPart>,
        start: usize,
        end: usize,
        paragraph: usize,
        x: f64,
        y: f64,
        available: f64,
        paragraph_source: &StyledParagraph<'_>,
        out: &mut StyledOutput,
    ) -> Result<(), TextViewError> {
        let paragraph_values = paragraph_source.values;
        let mut parts = self.reorder_styled_parts(parts, start, end, paragraph_source)?;
        let paragraph_end = paragraph_source.offset + paragraph_source.source_bytes.len() - 1;
        let end_byte = paragraph_source.source_byte(end)?;
        let forced_break = paragraph_source.text[end_byte..].starts_with('\u{2028}');
        let soft_break = end < paragraph_end && !forced_break;
        if soft_break {
            if let Some(part) = parts.iter_mut().find(|part| part.source.end == end) {
                if part.tab {
                    part.width = 0.0;
                } else if part.embedded.is_none() {
                    part.layout
                        .single_line_run_mut()
                        .map_err(source)?
                        .collapse_final_space_in_place()
                        .map_err(source)?;
                    part.layout.refresh_justified_span().map_err(source)?;
                }
            }
        }
        let paragraph_rtl = paragraph_source.bidi.paragraph_direction()
            == crate::text_bidi::TextBidiDirection::RightToLeft;
        let direction = if paragraph_rtl {
            crate::text_run::TextShapeDirection::RightToLeft
        } else {
            crate::text_run::TextShapeDirection::LeftToRight
        };
        let mut runs = styled_line_items(&mut parts, paragraph_source)?;
        crate::text_run::space_shaped_line(paragraph_source.text, &mut runs, direction)
            .map_err(source)?;
        drop(runs);
        refresh_styled_line_widths(&mut parts)?;
        if paragraph_values.justification == TextJustification::Fill && soft_break {
            let width = parts.iter().map(|part| part.width).sum::<f64>();
            let mut runs = styled_line_items(&mut parts, paragraph_source)?;
            crate::text_run::justify_shaped_line(
                paragraph_source.text,
                &mut runs,
                available - width,
            )
            .map_err(source)?;
            drop(runs);
            refresh_styled_line_widths(&mut parts)?;
        }
        let advance = parts.iter().map(|part| part.width).sum::<f64>();
        let mut span = [0.0_f64; 2];
        let mut logical_pen = 0.0;
        for part in &parts {
            let part_span = if part.tab || part.embedded.is_some() {
                [part.width.min(0.0), part.width.max(0.0)]
            } else {
                part.layout
                    .lines()
                    .first()
                    .ok_or(TextViewError::InvalidValue)?
                    .pen_span()
            };
            span[0] = span[0].min(logical_pen + part_span[0]);
            span[1] = span[1].max(logical_pen + part_span[1]);
            logical_pen += part.width;
        }
        let width = span[1] - span[0];
        let rise = |part: &StyledPart| {
            f64::from(part.values.rise) / f64::from(crate::text_attributes::TEXT_FONT_SCALE)
        };
        let ascent = parts
            .iter()
            .map(|part| {
                part.embedded
                    .as_ref()
                    .map(|measure| measure.baseline)
                    .unwrap_or(part.layout.line_metrics().ascent)
                    + rise(part).max(0.0)
            })
            .fold(0.0, f64::max);
        let descent = parts
            .iter()
            .map(|part| {
                part.embedded
                    .as_ref()
                    .map(|measure| measure.height - measure.baseline)
                    .unwrap_or(-part.layout.line_metrics().descent)
                    + (-rise(part)).max(0.0)
            })
            .fold(0.0, f64::max);
        let gap = parts
            .iter()
            .map(|part| part.layout.line_metrics().line_gap)
            .fold(0.0, f64::max);
        let height = (ascent + descent + gap).max(0.0);
        if [x, y, width, advance, height, available, y + height]
            .iter()
            .any(|value| !value.is_finite())
        {
            return Err(TextViewError::InvalidValue);
        }
        let line_index = out.lines.len();
        let shift = match paragraph_values.justification {
            TextJustification::Left | TextJustification::Fill if paragraph_rtl => {
                available - advance
            }
            TextJustification::Right if !paragraph_rtl => available - advance,
            TextJustification::Center => (available - advance) / 2.0,
            _ => 0.0,
        }
        .max(0.0);
        let mut pen = x + shift;
        let mut cluster_indices = std::collections::BTreeMap::new();
        for (visual_order, part) in parts.into_iter().enumerate() {
            let rtl = part.values.direction == crate::text_attributes::TextDirection::RightToLeft;
            let baseline = y + ascent - rise(&part);
            if part.tab {
                let metrics = part.layout.line_metrics();
                let run = part.first_run()?;
                let (font, font_size) = (run.font().clone(), run.options().font_size);
                out.tab_spans.push(TextViewObjectSpan {
                    source: part.source,
                    visual_order,
                    font,
                    font_size,
                    bounds: crate::text_attributes::TextAttributeSpanBox {
                        x: pen,
                        top: baseline - metrics.ascent,
                        width: part.width,
                        height: if part.values.background_full_height {
                            height
                        } else {
                            metrics.ascent - metrics.descent
                        },
                        baseline,
                        ink: None,
                    },
                    values: part.values,
                });
                out.clusters.push(TextViewClusterBox {
                    source: part.source,
                    line: line_index,
                    x: pen,
                    y,
                    width: part.width,
                    height,
                    right_to_left: rtl,
                });
                pen += part.width;
                continue;
            }
            if let Some(measure) = &part.embedded {
                let child_y = baseline - measure.baseline;
                let child_x = pen + part.ink_offset;
                out.clusters.push(TextViewClusterBox {
                    source: part.source,
                    line: line_index,
                    x: pen.min(pen + part.width),
                    y: child_y,
                    width: part.width.abs(),
                    height: measure.height,
                    right_to_left: rtl,
                });
                let run = part.first_run()?;
                let ink = crate::vector_path::PathBounds::from_corners(
                    crate::vector_path::PathPoint::new(child_x, child_y).map_err(source)?,
                    crate::vector_path::PathPoint::new(
                        child_x + measure.width,
                        child_y + measure.height,
                    )
                    .map_err(source)?,
                )
                .ok_or(TextViewError::InvalidValue)?;
                let decoration = TextViewObjectSpan {
                    source: part.source,
                    visual_order,
                    values: part.values.clone(),
                    font: run.font().clone(),
                    font_size: run.options().font_size,
                    bounds: crate::text_attributes::TextAttributeSpanBox {
                        x: pen,
                        top: child_y,
                        width: part.width,
                        height: measure.height,
                        baseline: child_y + measure.baseline,
                        ink: Some(ink),
                    },
                };
                out.embedded.push(TextViewEmbeddedBox {
                    measure: measure.clone(),
                    x: child_x,
                    y: child_y,
                    decoration,
                });
                pen += part.width;
                continue;
            }
            let origin = crate::vector_path::PathPoint::new(
                pen,
                baseline - part.layout.line_metrics().ascent,
            )
            .map_err(source)?;
            let layout = part
                .layout
                .positioned_with_line_alignment(
                    origin,
                    part.width.max(0.0),
                    crate::text_layout::TextLineAlignment::Start,
                )
                .map_err(source)?;
            if let Some(shaped) = layout.lines().first() {
                let run = shaped.run();
                let mut glyph_pen = run.options().baseline.x();
                let mut byte_boundaries: Vec<_> =
                    part.text.char_indices().map(|(offset, _)| offset).collect();
                byte_boundaries.push(part.text.len());
                let scalar = |byte: usize| {
                    byte_boundaries
                        .binary_search(&byte)
                        .map(|index| part.source.start + index)
                        .map_err(|_| TextViewError::InvalidValue)
                };
                for (glyph_index, glyph) in run.glyphs().iter().enumerate() {
                    let after = glyph_pen
                        + run
                            .glyph_advance(glyph_index)
                            .ok_or(TextViewError::InvalidValue)?[0];
                    let key = (scalar(glyph.source.byte_cluster)?, scalar(glyph.byte_end)?);
                    if let Some(&index) = cluster_indices.get(&key) {
                        let existing: &mut TextViewClusterBox = &mut out.clusters[index];
                        let right = (existing.x + existing.width).max(glyph_pen.max(after));
                        existing.x = existing.x.min(glyph_pen.min(after));
                        existing.width = right - existing.x;
                    } else {
                        cluster_indices.insert(key, out.clusters.len());
                        out.clusters.push(TextViewClusterBox {
                            source: crate::editable::TextSelection {
                                start: key.0,
                                end: key.1,
                            },
                            line: line_index,
                            x: glyph_pen.min(after),
                            y,
                            width: (after - glyph_pen).abs(),
                            height,
                            right_to_left: run.options().direction
                                == crate::text_run::TextShapeDirection::RightToLeft,
                        });
                    }
                    glyph_pen = after;
                }
            }
            out.spans.push(TextViewLayoutSpan {
                source: part.source,
                visual_order,
                values: Rc::new(part.values),
                layout: Rc::new(layout),
            });
            pen += part.width;
        }
        out.lines.push(TextViewDisplayLine {
            source: crate::editable::TextSelection { start, end },
            paragraph,
            x: x + shift + span[0],
            y,
            width,
            advance,
            height,
            baseline: y + ascent,
            margin_left: f64::from(paragraph_values.left_margin),
            margin_right: f64::from(paragraph_values.right_margin),
            background: paragraph_values.paragraph_background,
            background_width: (x + available - f64::from(paragraph_values.left_margin)).max(0.0),
            right_to_left: paragraph_rtl,
        });
        Ok(())
    }
}

struct TextViewUnderlinePart<'a> {
    line: usize,
    order: usize,
    source: crate::editable::TextSelection,
    values: &'a TextAttributesValues,
    decorations: crate::text_attributes::TextDecorationMetrics,
    bounds: crate::text_attributes::TextAttributeSpanBox,
}

enum TextViewPaintContent<'a> {
    Glyphs(&'a TextViewLayoutSpan),
    Object {
        span: &'a TextViewObjectSpan,
        placement: Option<&'a TextViewEmbeddedBox>,
    },
}

fn has_underline(values: &TextAttributesValues) -> bool {
    !values.invisible && values.underline != crate::text_attributes::TextUnderline::None
}

fn selection_covers(
    selection: crate::editable::TextSelection,
    part: crate::editable::TextSelection,
) -> bool {
    !selection.is_empty() && part.start >= selection.start && part.end <= selection.end
}

impl TextViewStyledLayout {
    fn line_of(&self, source: crate::editable::TextSelection) -> Result<usize, TextViewError> {
        let index = self
            .lines
            .partition_point(|line| line.source.start <= source.start)
            .checked_sub(1)
            .ok_or(TextViewError::InvalidValue)?;
        if source.end > self.lines[index].source.end {
            return Err(TextViewError::InvalidValue);
        }
        Ok(index)
    }

    // Display parts in line order, then visual order within a line.
    fn ordered_paint_parts(
        &self,
        visible: Option<(f64, f64)>,
    ) -> Result<Vec<TextViewPaintContent<'_>>, TextViewError> {
        let mut parts = Vec::new();
        for span in &self.spans {
            let index = self.line_of(span.source)?;
            let line = &self.lines[index];
            if visible.is_some_and(|(top, bottom)| line.y + line.height < top || line.y > bottom) {
                continue;
            }
            parts.push((index, span.visual_order, TextViewPaintContent::Glyphs(span)));
        }
        for span in &self.tab_spans {
            parts.push((
                self.line_of(span.source)?,
                span.visual_order,
                TextViewPaintContent::Object {
                    span,
                    placement: None,
                },
            ));
        }
        for placement in &self.embedded {
            let span = &placement.decoration;
            parts.push((
                self.line_of(span.source)?,
                span.visual_order,
                TextViewPaintContent::Object {
                    span,
                    placement: Some(placement),
                },
            ));
        }
        parts.sort_unstable_by_key(|(line, order, _)| (*line, *order));
        Ok(parts.into_iter().map(|(_, _, content)| content).collect())
    }

    fn decoration_objects(&self) -> impl Iterator<Item = &TextViewObjectSpan> {
        self.tab_spans
            .iter()
            .chain(self.embedded.iter().map(|placement| &placement.decoration))
    }

    fn append_underlines(
        &self,
        selection: crate::editable::TextSelection,
        services: &TextViewRenderServices,
        fills: &mut Vec<crate::vector_render::VectorFill>,
    ) -> Result<(), TextViewError> {
        if !self.spans.iter().any(|span| has_underline(&span.values))
            && !self
                .decoration_objects()
                .any(|tab| has_underline(&tab.values))
        {
            return Ok(());
        }
        let mut parts = Vec::new();
        for span in &self.spans {
            let [line] = span.layout.lines() else {
                return Err(TextViewError::Source(
                    "a styled display part must own exactly one shaped line".to_owned(),
                ));
            };
            let baseline = line.run().options().baseline;
            let metrics = span.layout.line_metrics();
            parts.push(TextViewUnderlinePart {
                line: self.line_of(span.source)?,
                order: span.visual_order,
                source: span.source,
                values: &span.values,
                decorations: services.decorations_for_font(
                    line.run().font(),
                    line.run().options().font_size,
                    &span.values,
                )?,
                bounds: crate::text_attributes::TextAttributeSpanBox {
                    x: baseline.x(),
                    top: baseline.y() - metrics.ascent,
                    width: line.run().advance()[0],
                    height: metrics.ascent - metrics.descent,
                    baseline: baseline.y(),
                    ink: if has_underline(&span.values) {
                        line.run().ink_bounds().map_err(source)?
                    } else {
                        None
                    },
                },
            });
        }
        for tab in self.decoration_objects() {
            parts.push(TextViewUnderlinePart {
                line: self.line_of(tab.source)?,
                order: tab.visual_order,
                source: tab.source,
                values: &tab.values,
                decorations: services.decorations_for_font(
                    &tab.font,
                    tab.font_size,
                    &tab.values,
                )?,
                bounds: tab.bounds,
            });
        }
        parts.sort_unstable_by_key(|part| (part.line, part.order));
        let mut active_line = None;
        let mut underline = crate::text_attributes::TextUnderlineLine::new();
        for part in parts {
            if active_line != Some(part.line) {
                underline.finish(services.flatten, fills).map_err(source)?;
                active_line = Some(part.line);
            }
            let mut values = part.values.clone();
            if selection_covers(selection, part.source) {
                values.foreground = Some(services.selection_foreground);
            }
            underline
                .push(
                    &values,
                    part.bounds,
                    services.foreground,
                    part.decorations,
                    services.flatten,
                    fills,
                )
                .map_err(source)?;
        }
        underline.finish(services.flatten, fills).map_err(source)
    }

    /// Paints paragraph backgrounds, selection, text, embedded objects, underlines and visible
    /// marks in buffer coordinates.
    pub fn vector_fills(
        &self,
        view: &TextView,
        services: &TextViewRenderServices,
    ) -> Result<Vec<crate::vector_render::VectorFill>, TextViewError> {
        self.paint_fills(view, services, None)
    }

    fn paint_fills(
        &self,
        view: &TextView,
        services: &TextViewRenderServices,
        visible: Option<(f64, f64)>,
    ) -> Result<Vec<crate::vector_render::VectorFill>, TextViewError> {
        let cursor_colors = view
            .widget()
            .get_style_context()
            .map_err(source)?
            .legacy_cursor_colors()
            .map_err(source)?;
        let image = self.buffer.snapshot();
        let selection = image.selection_bounds();
        let mut fills = Vec::new();
        view.0
            .class
            .draw_layer(view, TextViewLayer::BelowText, self, &mut fills)?;
        for line in &self.lines {
            if let Some(color) = line.background {
                fills.push(text_view_rectangle(
                    [line.margin_left, line.y, line.background_width, line.height],
                    color,
                    services.flatten,
                )?);
            }
        }
        for cluster in &self.clusters {
            if cluster.source.start < selection.end
                && cluster.source.end > selection.start
                && cluster.width > 0.0
                && cluster.height > 0.0
            {
                fills.push(text_view_rectangle(
                    [cluster.x, cluster.y, cluster.width, cluster.height],
                    services.selection_background,
                    services.flatten,
                )?);
            }
        }
        for content in self.ordered_paint_parts(visible)? {
            match content {
                TextViewPaintContent::Object { span, placement } => {
                    let mut values = span.values.clone();
                    values.underline = crate::text_attributes::TextUnderline::None;
                    if selection_covers(selection, span.source) {
                        values.foreground = Some(services.selection_foreground);
                        values.draw_background = false;
                    }
                    fills.extend(
                        values
                            .span_box_fills(
                                span.bounds,
                                services.flatten,
                                services.foreground,
                                services.decorations_for_font(
                                    &span.font,
                                    span.font_size,
                                    &values,
                                )?,
                            )
                            .map_err(source)?,
                    );
                    let Some((placement, pixels)) = placement.and_then(|placement| {
                        Some((placement, placement.measure.pixels.as_ref()?))
                    }) else {
                        continue;
                    };
                    // GTK aligns embedded raster origins to logical pixels;
                    // the owned shape box still retains unrounded geometry.
                    let x = (placement.x + TEXT_VIEW_PIXEL_ROUND_OFFSET).floor();
                    let baseline =
                        (placement.y + placement.measure.baseline + TEXT_VIEW_PIXEL_ROUND_OFFSET)
                            .floor();
                    let origin =
                        crate::vector_path::PathPoint::new(x, baseline - placement.measure.height)
                            .map_err(source)?;
                    fills.extend(
                        crate::widget_paint::raster_pixel_fills(
                            pixels,
                            pixels.dimensions().bounds(),
                            origin,
                            services.flatten,
                        )
                        .map_err(source)?,
                    );
                }
                TextViewPaintContent::Glyphs(span) => {
                    let mut values = TextAttributesValues::clone(&span.values);
                    values.underline = crate::text_attributes::TextUnderline::None;
                    values.paragraph_background = None;
                    if selection_covers(selection, span.source) {
                        values.foreground = Some(services.selection_foreground);
                        values.draw_background = false;
                    }
                    let run = span
                        .layout
                        .lines()
                        .first()
                        .ok_or(TextViewError::InvalidValue)?
                        .run();
                    let decorations = services.decorations_for_font(
                        run.font(),
                        run.options().font_size,
                        &values,
                    )?;
                    fills.extend(
                        values
                            .paragraph_fills(
                                &span.layout,
                                services.flatten,
                                services.foreground,
                                decorations,
                            )
                            .map_err(source)?,
                    );
                }
            }
        }
        self.append_underlines(selection, services, &mut fills)?;
        let [primary, secondary] = cursor_colors.map(|color| {
            color
                .map(|color| {
                    let channel = |value: u16| f64::from(value) / f64::from(u16::MAX);
                    crate::color::GdkRgba::new(
                        channel(color.red),
                        channel(color.green),
                        channel(color.blue),
                        1.0,
                    )
                    .to_profiled(crate::color::RgbProfile::Srgb)
                    .map_err(source)
                })
                .transpose()
        });
        let insert_color = primary?.unwrap_or(services.foreground);
        let secondary_color = secondary?;
        // GTK split cursors: the strong cursor always, the differing weak one beside it; without
        // splitting, the cursor matching the keyboard direction alone.
        let split = view
            .widget()
            .setting_boolean(crate::settings::SPLIT_CURSOR_SETTING, true);
        let keyboard_rtl =
            services.keyboard_direction == crate::text_run::TextShapeDirection::RightToLeft;
        // Ordinary visible marks remain visible independently of focus, selection
        // and insertion-caret blink. Only the actual insertion mark uses those gates.
        for mark in image.marks().iter().filter(|mark| mark.visible) {
            let insertion = mark.handle == image.insert_mark();
            if insertion
                && (!view.cursor_phase_visible()
                    || !selection.is_empty()
                    || !view.widget().has_focus())
            {
                continue;
            }
            let iter = image.iter_at_mark(mark.handle).map_err(source)?;
            let [strong, weak] = self.cursor_locations(iter)?;
            let line_rtl = self.lines[self.display_line_index(mark.offset)?].right_to_left;
            let color = if insertion {
                insert_color
            } else {
                services.foreground
            };
            let mut cursors = vec![(strong, line_rtl, color)];
            if strong[0] != weak[0] {
                if split {
                    cursors.push((weak, !line_rtl, secondary_color.unwrap_or(color)));
                } else if keyboard_rtl != line_rtl {
                    cursors = vec![(weak, !line_rtl, color)];
                }
            }
            for ([x, y, _, height], right_to_left, color) in cursors {
                if height <= 0.0 {
                    continue;
                }
                // The layout rectangle includes the line leading. Keep the
                // insertion stem inside the font em, even with extra spacing.
                let (y, height) = if insertion {
                    let em = (self.caret_em * 0.9).round().clamp(1.0, height.max(1.0));
                    ((y + (height - em) * 0.5).round(), em)
                } else {
                    (y, height)
                };
                let stem = (height * TEXT_VIEW_CURSOR_ASPECT_RATIO).round().max(1.0);
                let offset = if right_to_left {
                    stem - (stem / 2.0).floor()
                } else {
                    (stem / 2.0).floor()
                };
                fills.push(text_view_rectangle(
                    [x - offset, y, stem, height],
                    color,
                    services.flatten,
                )?);
            }
        }
        Ok(fills)
    }
}

// One viewport, shared with the image used for painting. Scrolling only
// needs new glyphs where text enters the window, and an edit or a caret
// move only the rows that no longer show what they did.
struct TextFrame {
    origin: (i32, i32),
    stamp: TextFrameStamp,
    rows: Vec<TextFrameRow>,
    pixels: std::sync::Arc<crate::image::ImagePixels>,
}

// Everything outside the rows themselves that decides a pixel of the frame.
#[derive(PartialEq)]
struct TextFrameStamp {
    x: i32,
    scale: crate::scaling::ScaleFactor,
    measurement: Option<u64>,
    state: crate::widget::WidgetStateFlags,
    focus: bool,
    colors: [crate::color::ProfiledColor; 3],
    font: Option<(TextFontDescription, usize)>,
    services: usize,
    options: ShapedTextLayoutOptions,
    raster: crate::text_run::GlyphRasterOptions,
}

// What one paragraph showed: its shaped rows, the selected part and the carets on it.
struct TextFrameRow {
    y: f64,
    end: f64,
    rows: Rc<ParagraphRows>,
    selection: Option<(usize, usize)>,
    marks: u64,
}

impl TextFrameRow {
    fn same(&self, other: &Self) -> bool {
        self.y.to_bits() == other.y.to_bits()
            && self.end.to_bits() == other.end.to_bits()
            && Rc::ptr_eq(&self.rows, &other.rows)
            && self.selection == other.selection
            && self.marks == other.marks
    }

    // Pixel rows of a window of the given height whose top shows document row top.
    fn band(&self, top: i32, height: u32) -> Option<(u32, u32)> {
        let limit = f64::from(height);
        let first = (self.y - f64::from(top)).floor().clamp(0.0, limit);
        let last = (self.end - f64::from(top)).ceil().clamp(0.0, limit);
        (first < last).then_some((first as u32, last as u32))
    }
}

struct TextFrameUpdate {
    pixels: std::sync::Arc<crate::image::ImagePixels>,
    // Pixel rows that differ from the frame before; None when any row may.
    changed: Option<Vec<(u32, u32)>>,
    retained: bool,
}

// Sorted, merged pixel-row ranges as (first, count).
fn merge_bands(mut bands: Vec<(u32, u32)>) -> Vec<(u32, u32)> {
    bands.sort_unstable();
    let mut merged: Vec<(u32, u32)> = Vec::with_capacity(bands.len());
    for (first, last) in bands {
        match merged.last_mut() {
            Some(previous) if first <= previous.1 => previous.1 = previous.1.max(last),
            _ => merged.push((first, last)),
        }
    }
    for band in &mut merged {
        band.1 -= band.0;
    }
    merged
}

impl TextView {
    // Brings the retained frame up to date and reports the pixel rows that
    // changed since it was last current; None when every row may have.
    fn refresh_frame(
        &self,
        width: u32,
        height: u32,
    ) -> Result<TextFrameUpdate, TextViewError> {
        self.refresh_frame_scaled(
            width,
            height,
            crate::scaling::ScaleFactor::default(),
            width,
            height,
        )
    }

    fn refresh_frame_scaled(
        &self,
        width: u32,
        height: u32,
        scale: crate::scaling::ScaleFactor,
        phys_width: u32,
        phys_height: u32,
    ) -> Result<TextFrameUpdate, TextViewError> {
        use crate::image::ImagePixels;
        use std::sync::Arc;
        let profile = crate::color::RgbProfile::Srgb;
        let dimensions =
            crate::geometry::PixelDimensions::new(phys_width, phys_height).map_err(source)?;
        let origin = self.scroll_origin();
        let retain = self.0.viewport_only.get()
            && self.0.class.scrolls_with_text()
            && self.0.children.borrow().is_empty();
        let services = self.render_services()?;
        self.refresh_cursor_blink()?;
        if !retain {
            self.0.last_frame.take();
            let surface = self
                .render_rows_scaled(width, height, 0, scale, phys_width, phys_height, services)?
                .into_surface();
            return Ok(TextFrameUpdate {
                pixels: Arc::new(ImagePixels::new(surface, profile)),
                changed: None,
                retained: false,
            });
        }
        let layout = self.layout_rows(f64::from(width), 0, height, Some(services.clone()))?;
        let stamp = TextFrameStamp {
            x: origin.0,
            scale,
            measurement: self.widget().measurement_revision(),
            state: self.widget().get_state_flags(),
            focus: self.widget().has_focus(),
            colors: [
                services.foreground,
                services.selection_background,
                services.selection_foreground,
            ],
            font: services.derived_font.clone(),
            services: if services.derived_font.is_some() {
                0
            } else {
                Rc::as_ptr(&services) as usize
            },
            options: services.options,
            raster: services.raster,
        };
        let rows = self.frame_rows(&layout, origin.1, height);
        let previous = self.0.last_frame.take().filter(|frame| {
            frame.pixels.dimensions() == dimensions
                && frame.stamp == stamp
                && frame.origin.1.abs_diff(origin.1) < height
        });
        let int_scale = (scale.denominator() == 1 && phys_height == height.saturating_mul(scale.numerator()))
            .then_some(scale.numerator());
        let mut reused = None;
        if let (Some(frame), Some(rows)) = (previous, &rows) {
            let moved = frame.origin.1.abs_diff(origin.1);
            let mut bands = Vec::new();
            // Rows the old picture never held.
            if origin.1 > frame.origin.1 {
                bands.push((height - moved, height));
            } else if moved > 0 {
                bands.push((0, moved));
            }
            let mut old = frame.rows.iter().peekable();
            for row in rows {
                while let Some(stale) = old.next_if(|old| old.y < row.y) {
                    bands.extend(stale.band(origin.1, height).map(|(a, b)| (a, b)));
                }
                match old.next_if(|old| old.y.to_bits() == row.y.to_bits()) {
                    Some(known) if known.same(row) => {}
                    Some(known) => {
                        bands.extend(known.band(origin.1, height));
                        bands.extend(row.band(origin.1, height));
                    }
                    None => bands.extend(row.band(origin.1, height)),
                }
            }
            for stale in old {
                bands.extend(stale.band(origin.1, height));
            }
            let bands = merge_bands(bands);
            let changed: u32 = bands.iter().map(|band| band.1).sum();
            if changed == 0 {
                reused = Some((frame.pixels, Some(bands)));
            } else if let Some(factor) = int_scale {
                if u64::from(changed) * 4 < u64::from(height) * 3 {
                    let mut surface = frame.pixels.into_surface();
                    let phys_moved = moved.saturating_mul(factor);
                    if phys_moved > 0 {
                        surface.shift_rows(phys_moved, origin.1 > frame.origin.1);
                    }
                    for &(first, count) in &bands {
                        let p_first = first.saturating_mul(factor);
                        let p_count = count.saturating_mul(factor);
                        let strip = self
                            .render_rows_scaled(
                                width,
                                count,
                                first,
                                scale,
                                phys_width,
                                p_count,
                                services.clone(),
                            )?
                            .into_surface();
                        surface.replace_rows(&strip, p_first);
                    }
                    reused = Some((
                        Arc::new(ImagePixels::new(surface, profile)),
                        (moved == 0).then_some(bands),
                    ));
                }
            }
        }
        let (pixels, damage) = match reused {
            Some(frame) => frame,
            None => {
                let surface = self
                    .render_rows_scaled(
                        width,
                        height,
                        0,
                        scale,
                        phys_width,
                        phys_height,
                        services,
                    )?
                    .into_surface();
                (Arc::new(ImagePixels::new(surface, profile)), None)
            }
        };
        let retained = rows.is_some();
        if let Some(rows) = rows {
            self.0.last_frame.replace(Some(TextFrame {
                origin,
                stamp,
                rows,
                pixels: pixels.clone(),
            }));
        }
        Ok(TextFrameUpdate {
            pixels,
            changed: damage,
            retained,
        })
    }

    // One entry per paragraph in the window, or None when a row of the window
    // is not backed by cached rows and so cannot be told apart later.
    fn frame_rows(
        &self,
        layout: &TextViewStyledLayout,
        top: i32,
        height: u32,
    ) -> Option<Vec<TextFrameRow>> {
        let (top, bottom) = (f64::from(top), f64::from(top) + f64::from(height));
        let image = layout.buffer.snapshot();
        let selection = image.selection_bounds();
        let tokens = &layout.row_tokens;
        let first = tokens.partition_point(|(_, rows)| rows.next_y <= top);
        let mut rows = Vec::new();
        let mut expected = None;
        for (paragraph, token) in &tokens[first..] {
            let y = f64::from_bits(token.key.y);
            if y >= bottom {
                break;
            }
            if expected.is_some_and(|expected| expected != *paragraph) {
                return None;
            }
            expected = Some(*paragraph + 1);
            let range = layout.paragraphs.get(*paragraph)?;
            let start = selection.start.max(range.start);
            let end = selection.end.min(range.end + 1);
            rows.push(TextFrameRow {
                y,
                end: token.next_y,
                rows: token.clone(),
                selection: (start < end).then(|| (start - range.start, end - range.start)),
                marks: 0,
            });
        }
        // The window must be covered from its first row to its last, or to the
        // ends of the document.
        let leading = tokens.get(first).map(|(paragraph, _)| *paragraph);
        match (rows.first(), leading) {
            (Some(row), Some(paragraph)) if row.y <= top || paragraph == 0 => {}
            (None, _) if layout.paragraphs.is_empty() => {}
            _ => return None,
        }
        if rows.last().is_some_and(|row| row.end < bottom)
            && expected.is_some_and(|next| next != layout.paragraphs.len())
        {
            return None;
        }
        let caret = self.cursor_phase_visible() && selection.is_empty() && self.widget().has_focus();
        let first_paragraph = leading.unwrap_or(0);
        for mark in image.marks().iter().filter(|mark| mark.visible) {
            let insertion = mark.handle == image.insert_mark();
            if insertion && !caret {
                continue;
            }
            let paragraph = layout
                .paragraphs
                .partition_point(|range| range.start <= mark.offset)
                .checked_sub(1)?;
            let Some(row) = paragraph
                .checked_sub(first_paragraph)
                .and_then(|index| rows.get_mut(index))
            else {
                continue;
            };
            let position = (mark.offset - layout.paragraphs[paragraph].start) as u64;
            row.marks = (row.marks ^ ((position << 1) | u64::from(insertion)).wrapping_add(1))
                .wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
        Some(rows)
    }

    // Damages the rows that changed since the last frame, once per frame
    // however many buffer changes one keystroke makes.
    fn queue_rows_draw(&self) -> Result<(), TextViewError> {
        if self.0.last_frame.borrow().is_none()
            || !self.0.viewport_only.get()
            || !self.0.children.borrow().is_empty()
        {
            return self.queue_text_draw();
        }
        if self.0.rows_tick.replace(true) {
            return Ok(());
        }
        let weak = self.downgrade();
        let added = self.widget().add_tick_callback(move |_| {
            if let Some(view) = weak.upgrade().filter(|view| !view.widget().is_destroyed()) {
                view.0.rows_tick.set(false);
                let result = view.damage_changed_rows();
                view.record(result);
            }
            false
        });
        if added.is_err() {
            self.0.rows_tick.set(false);
            return self.queue_text_draw();
        }
        Ok(())
    }

    fn damage_changed_rows(&self) -> Result<(), TextViewError> {
        let size = self.0.display.allocation();
        let bin = self
            .get_window(TextViewWindowType::Text)
            .filter(|bin| bin.get_scale_factor().denominator() == 1);
        let (Some(bin), Ok(width), Ok(height)) = (
            bin,
            u32::try_from(size.width),
            u32::try_from(size.height),
        ) else {
            return self.queue_text_draw();
        };
        if width == 0 || height == 0 {
            return self.queue_text_draw();
        }
        let scale = bin.get_scale_factor();
        let factor = scale.numerator();
        let changed = self
            .refresh_frame_scaled(
                width,
                height,
                scale,
                width.saturating_mul(factor),
                height.saturating_mul(factor),
            )?
            .changed;
        // A caret move no longer builds a layout, which used to do this.
        if let Ok(layout) = self.layout_snapshot() {
            self.update_im_cursor_location(&layout)?;
        }
        match changed {
            Some(bands) => self.damage_rows(&bin, &bands),
            None => self.queue_text_draw(),
        }
    }

    fn damage_rows(
        &self,
        bin: &crate::gdk_window::GdkWindow,
        bands: &[(u32, u32)],
    ) -> Result<(), TextViewError> {
        if bands.is_empty() {
            return Ok(());
        }
        let scale = bin.get_scale_factor();
        if scale.denominator() != 1 {
            return self.queue_text_draw();
        }
        let factor = scale.numerator();
        for &(first, count) in bands {
            if !bin
                .invalidate_backing_rows(first.saturating_mul(factor), count.saturating_mul(factor))
                .map_err(source)?
            {
                return self.queue_text_draw();
            }
        }
        Ok(self
            .widget()
            .request_widget_phase(crate::frame_pacing::GdkFramePhase::Paint)?)
    }

    /// The cached frame when it is still current for the buffer, tags and direction.
    pub fn layout_snapshot(&self) -> Result<Rc<TextViewStyledLayout>, TextViewError> {
        self.0
            .styled_layout
            .borrow()
            .clone()
            .filter(|layout| layout.is_current(self))
            .ok_or_else(|| {
                TextViewError::Source("text view has no current styled frame".to_owned())
            })
    }

    pub fn render_styled_viewport(
        &self,
        width: u32,
        height: u32,
    ) -> Result<crate::renderer::VectorRenderedFrame, TextViewError> {
        self.render_rows(width, height, 0)
    }

    fn render_rows(
        &self,
        width: u32,
        height: u32,
        first: u32,
    ) -> Result<crate::renderer::VectorRenderedFrame, TextViewError> {
        let services = self.render_services()?;
        self.refresh_cursor_blink()?;
        self.render_rows_with(width, height, first, services)
    }

    fn render_rows_with(
        &self,
        width: u32,
        height: u32,
        first: u32,
        services: Rc<TextViewRenderServices>,
    ) -> Result<crate::renderer::VectorRenderedFrame, TextViewError> {
        self.render_rows_scaled(
            width,
            height,
            first,
            crate::scaling::ScaleFactor::default(),
            width,
            height,
            services,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_rows_scaled(
        &self,
        width: u32,
        height: u32,
        first: u32,
        scale: crate::scaling::ScaleFactor,
        phys_width: u32,
        phys_height: u32,
        services: Rc<TextViewRenderServices>,
    ) -> Result<crate::renderer::VectorRenderedFrame, TextViewError> {
        let layout = self.layout_rows(f64::from(width), first, height, Some(services.clone()))?;
        let (xoffset, yoffset) = self.scroll_origin();
        let yoffset = f64::from(yoffset) + f64::from(first);
        let transform =
            crate::vector_transform::VectorTransform::translation(-f64::from(xoffset), -yoffset)
                .map_err(source)?;
        let class = self.0.class.clone();
        // Below and Above are in window coordinates, the text between them and
        // AboveText in the buffer's.
        let mut below = Vec::new();
        class.draw_layer(self, TextViewLayer::Below, &layout, &mut below)?;
        // Avoid constructing outlines for offscreen paragraphs of wrapped text.
        let visible = self.0.viewport_only.get().then(|| {
            let y = yoffset;
            // Include one adjacent line for accents and glyph overhang.
            let margin = layout.lines.first().map_or(0.0, |line| line.height);
            (y - margin, y + f64::from(height) + margin)
        });
        let mut text = layout.paint_fills(self, &services, visible)?;
        let mut above = Vec::new();
        class.draw_layer(self, TextViewLayer::Above, &layout, &mut above)?;
        let mut above_text = Vec::new();
        class.draw_layer(self, TextViewLayer::AboveText, &layout, &mut above_text)?;
        let logical_dimensions =
            crate::geometry::PixelDimensions::new(width, height).map_err(source)?;
        let dimensions =
            crate::geometry::PixelDimensions::new(phys_width, phys_height).map_err(source)?;
        let viewport = self.0.viewport_only.get();
        let background = if viewport {
            self.widget()
                .get_style_context()
                .map_err(source)?
                .capture()
                .map_err(source)?
                .computed()
                .background
                .to_pixel()
        } else {
            crate::surface::RgbaPixel::TRANSPARENT
        };
        use crate::vector_render::{MAX_VECTOR_FILL_JOBS, MAX_VECTOR_GPU_EDGES, VectorScene};
        let embedded = layout.embedded.iter().any(|p| p.measure.pixels.is_some());
        let gray_frame = |surface| crate::renderer::VectorRenderedFrame {
            surface,
            output_profile: crate::color::RgbProfile::Srgb,
            coverage: services.coverage,
            report: crate::renderer::VectorRenderReport {
                backend: crate::renderer::RenderBackend::Cpu,
                compositing: crate::vector_render::VectorCompositing::QuantizedLayers,
            },
        };
        // Scroll through the context. Split mixed paint into glyph runs and
        // graphics without copying outlines or changing selection order.
        if viewport && !embedded && below.is_empty() && above.is_empty() {
            let (left, top) = (f64::from(xoffset), yoffset);
            text.append(&mut above_text);
            text.retain(|fill| {
                fill.path.bounds().is_some_and(|b| {
                    b.maximum().y() >= top - 1.0
                        && b.minimum().y() < top + f64::from(height) + 1.0
                        && b.maximum().x() >= left - 1.0
                        && b.minimum().x() < left + f64::from(width) + 1.0
                })
            });
            let pixels = crate::surface::CpuSurface::new(dimensions, background).map_err(source)?;
            let target = Rc::new(RefCell::new(pixels));
            let context =
                crate::widget::WidgetDrawContext::new(target.clone(), logical_dimensions.bounds())
                    .with_scale(scale)
                    .map_err(source)?
                    .translated(-i64::from(xoffset), -(yoffset as i64))
                    .map_err(source)?;
            let items: Vec<_> = text
                .into_iter()
                .map(crate::vector_render::VectorFill::unclipped)
                .collect();
            for batch in items.chunks(MAX_VECTOR_FILL_JOBS) {
                context.paint_vector_fills(batch).map_err(source)?;
            }
            drop(context);
            let surface = Rc::try_unwrap(target)
                .map_err(|_| TextViewError::InvalidValue)?
                .into_inner();
            return Ok(gray_frame(surface));
        }
        let mut fills = below;
        for fill in text {
            fills.push(fill.transformed(transform).map_err(source)?);
        }
        fills.append(&mut above);
        for fill in above_text {
            fills.push(fill.transformed(transform).map_err(source)?);
        }
        // A page of source can exceed the renderer's single-scene budget.
        // Drop offscreen glyphs, then composite bounded batches in paint order.
        if viewport {
            fills.retain(|fill| {
                fill.path.bounds().is_some_and(|b| {
                    b.maximum().y() >= 0.0
                        && b.minimum().y() < f64::from(height)
                        && b.maximum().x() >= 0.0
                        && b.minimum().x() < f64::from(width)
                })
            });
        }
        if scale != crate::scaling::ScaleFactor::default() {
            let sx = f64::from(phys_width) / f64::from(width.max(1));
            let sy = f64::from(phys_height) / f64::from(height.max(1));
            let scaling =
                crate::vector_transform::VectorTransform::scaling(sx, sy).map_err(source)?;
            let mut scaled_fills = Vec::with_capacity(fills.len());
            for fill in fills {
                scaled_fills.push(fill.transformed(scaling).map_err(source)?);
            }
            fills = scaled_fills;
        }
        let mut remaining = fills.as_slice();
        let mut result: Option<crate::renderer::VectorRenderedFrame> = None;
        loop {
            let mut edges = 0;
            let count = remaining
                .iter()
                .take(MAX_VECTOR_FILL_JOBS)
                .take_while(|fill| {
                    edges += fill.path.fill_edge_count();
                    edges <= MAX_VECTOR_GPU_EDGES
                })
                .count();
            if count == 0 && !remaining.is_empty() {
                return Err(source(crate::vector_render::VectorRenderError::EdgeLimit));
            }
            let (batch, rest) = remaining.split_at(count);
            let clear = if result.is_none() {
                background
            } else {
                crate::surface::RgbaPixel::TRANSPARENT
            };
            let mut scene = VectorScene::prepare(
                dimensions,
                clear,
                crate::color::RgbProfile::Srgb,
                services.coverage,
                batch,
            )
            .map_err(source)?;
            if embedded {
                scene =
                    scene.with_compositing(crate::vector_render::VectorCompositing::LinearSamples);
            }
            let layer = services.renderer.render_vector(&scene).map_err(source)?;
            if let Some(frame) = &mut result {
                frame
                    .surface
                    .blit(&layer.surface, dimensions.bounds(), 0, 0)
                    .map_err(source)?;
            } else {
                result = Some(layer);
            }
            if rest.is_empty() {
                return result.ok_or(TextViewError::InvalidValue);
            }
            remaining = rest;
        }
    }
}

fn text_view_rectangle(
    [x, y, width, height]: [f64; 4],
    color: crate::color::ProfiledColor,
    flatten: crate::vector_path::FlattenOptions,
) -> Result<crate::vector_render::VectorFill, TextViewError> {
    use crate::vector_path::{PathBuilder, PathCommand, PathFillRule, PathPoint};
    let point = |x, y| PathPoint::new(x, y).map_err(source);
    let mut path = PathBuilder::new();
    for command in [
        PathCommand::Move(point(x, y)?),
        PathCommand::Line(point(x + width, y)?),
        PathCommand::Line(point(x + width, y + height)?),
        PathCommand::Line(point(x, y + height)?),
        PathCommand::Close,
    ] {
        path.push(command).map_err(source)?;
    }
    Ok(crate::vector_render::VectorFill {
        path: std::sync::Arc::new(path.snapshot().flatten(flatten).map_err(source)?),
        color,
        rule: PathFillRule::NonZero,
    })
}

struct TextViewDisplayClass(RefCell<WeakTextView>);

impl TextViewDisplayClass {
    fn view(&self) -> Option<TextView> {
        self.0.borrow().upgrade()
    }

    fn measure(
        &self,
        width: Option<i32>,
        horizontal: bool,
    ) -> crate::widget_layout::WidgetAxisSize {
        let unknown = crate::widget_layout::WidgetAxisSize {
            minimum: -1,
            natural: -1,
        };
        let Some(view) = self.view() else {
            return crate::widget_layout::WidgetAxisSize {
                minimum: 0,
                natural: 0,
            };
        };
        if view.0.viewport_only.get() {
            return crate::widget_layout::WidgetAxisSize {
                minimum: 1,
                natural: 1,
            };
        }
        let requested = width
            .map(f64::from)
            .unwrap_or(TEXT_VIEW_LAYOUT_WIDTH_LIMIT)
            .max(0.0);
        let layout = match view.styled_layout(requested) {
            Ok(layout) => layout,
            Err(error) => {
                view.record(Err(error));
                return unknown;
            }
        };
        let (minimum, natural) = if horizontal {
            (
                layout
                    .clusters
                    .iter()
                    .map(|cluster| cluster.width)
                    .fold(0.0, f64::max),
                layout
                    .lines
                    .iter()
                    .map(|line| line.width + line.margin_left + line.margin_right)
                    .fold(0.0, f64::max),
            )
        } else {
            let margins = view.0.state.borrow().margins;
            let height = layout.height + f64::from(margins[0]) + f64::from(margins[1]);
            (height, height)
        };
        if natural.ceil() <= f64::from(i32::MAX) && minimum.ceil() <= f64::from(i32::MAX) {
            crate::widget_layout::WidgetAxisSize {
                minimum: minimum.ceil() as i32,
                natural: natural.ceil() as i32,
            }
        } else {
            unknown
        }
    }
}

impl crate::widget::WidgetClass for TextViewDisplayClass {
    fn can_draw_directly(&self) -> bool {
        true
    }

    fn get_request_mode(&self, _: &WidgetState) -> crate::widget_layout::WidgetRequestMode {
        crate::widget_layout::WidgetRequestMode::HeightForWidth
    }

    fn get_preferred_width(&self, _: &WidgetState) -> crate::widget_layout::WidgetAxisSize {
        self.measure(None, true)
    }

    fn get_preferred_height(&self, widget: &WidgetState) -> crate::widget_layout::WidgetAxisSize {
        let width = widget.allocation().width;
        self.measure((width > 0).then_some(width), false)
    }

    fn get_preferred_height_for_width(
        &self,
        _: &WidgetState,
        width: i32,
    ) -> crate::widget_layout::WidgetAxisSize {
        self.measure(Some(width), false)
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: GdkRectangle,
        _: i32,
    ) -> Result<(), crate::widget::WidgetClassError> {
        widget.set_allocation(allocation)?;
        let Some(view) = self.view() else {
            return Ok(());
        };
        view.0.first_validated.set(true);
        let layout = view
            .styled_layout(f64::from(allocation.width))
            .map_err(|error| {
                view.record(Err(error));
                crate::widget::WidgetClassError::InvalidRequest
            })?;
        view.update_adjustments(&layout)
            .and_then(|()| view.flush_scroll())
            .map_err(|error| {
                view.record(Err(error));
                crate::widget::WidgetClassError::InvalidRequest
            })
    }

    fn draw(&self, draw: &crate::widget::WidgetDraw) -> bool {
        let Some(view) = self.view() else {
            return false;
        };
        let rectangle = draw.widget.allocation();
        if rectangle.width <= 0 || rectangle.height <= 0 {
            return false;
        }
        view.record((|| {
            let (width, height) = (rectangle.width as u32, rectangle.height as u32);
            let bounds = crate::geometry::PixelRect::new(
                i64::from(rectangle.x),
                i64::from(rectangle.y),
                width,
                height,
            )
            .map_err(source)?;
            let frame = if let Some((scale, phys)) = draw
                .context
                .direct_physical_target(bounds)
                .map_err(source)?
                .filter(|(s, _)| *s != crate::scaling::ScaleFactor::default())
            {
                let frame =
                    view.refresh_frame_scaled(width, height, scale, phys.width(), phys.height())?;
                let image = crate::image::ImageSnapshot::from_pixels(frame.pixels.clone());
                draw.context
                    .paint_physical_image(&image, bounds)
                    .map_err(source)?;
                frame
            } else {
                let frame = view.refresh_frame(width, height)?;
                let image = crate::image::ImageSnapshot::from_pixels(frame.pixels.clone());
                draw.context
                    .paint_image(&image, bounds)
                    .map(drop)
                    .map_err(source)?;
                frame
            };
            // A change first seen while painting part of the window still owes
            // the rows outside this clip a repaint.
            let clip = draw.context.clip;
            let wide = clip.x() <= bounds.x() && clip.right() >= bounds.right();
            let shown = |first: u32, count: u32| {
                let top = bounds.y() + i64::from(first);
                wide && clip.y() <= top && clip.bottom() >= top + i64::from(count)
            };
            if !frame.retained {
                return Ok(());
            }
            match frame.changed {
                None if !shown(0, height) => view.queue_text_draw(),
                Some(bands) => {
                    let owed: Vec<_> = bands
                        .into_iter()
                        .filter(|&(first, count)| !shown(first, count))
                        .collect();
                    match view.get_window(TextViewWindowType::Text) {
                        Some(bin) if !owed.is_empty() => view.damage_rows(&bin, &owed),
                        _ => Ok(()),
                    }
                }
                None => Ok(()),
            }
        })());
        false
    }
}

impl TextView {
    /// The buffer area shown by the text window; y is negative while the top margin is visible.
    pub fn get_visible_rect(&self) -> Result<GdkRectangle, TextViewError> {
        let (x, y) = self.scroll_origin();
        let text = self.window_area(TextViewWindowType::Text)?;
        Ok(GdkRectangle {
            x,
            y,
            width: text.width,
            height: text.height,
        })
    }

    /// Buffer-coordinate rectangle of one iterator's character; the width is negative inside
    /// right-to-left text. Geometry queries shape the text window width when no frame is current.
    pub fn get_iter_location(&self, iter: TextIter) -> Result<GdkRectangle, TextViewError> {
        pango_rectangle(self.current_navigation_layout()?.iter_rectangle(iter)?)
    }

    /// Strong and weak cursor rectangles in buffer coordinates; None uses the insertion mark.
    pub fn get_cursor_locations(
        &self,
        iter: Option<TextIter>,
    ) -> Result<(GdkRectangle, GdkRectangle), TextViewError> {
        let layout = self.current_navigation_layout()?;
        let iter = match iter {
            Some(iter) => iter,
            None => {
                let image = layout.buffer.snapshot();
                image.iter_at_mark(image.insert_mark()).map_err(source)?
            }
        };
        let [strong, weak] = layout.cursor_locations(iter)?;
        Ok((pango_rectangle(strong)?, pango_rectangle(weak)?))
    }

    /// The cluster start nearest a buffer point, its trailing scalar count and whether the point
    /// lies over text.
    pub fn get_iter_at_position(
        &self,
        x: i32,
        y: i32,
    ) -> Result<(TextIter, usize, bool), TextViewError> {
        self.current_navigation_layout()?
            .iter_at_position(f64::from(x), f64::from(y))
    }

    pub fn get_iter_at_location(&self, x: i32, y: i32) -> Result<(TextIter, bool), TextViewError> {
        self.current_navigation_layout()?
            .iter_after_position(f64::from(x), f64::from(y))
    }

    // Top and bottom of the display lines belonging to one paragraph.
    fn paragraph_lines(
        layout: &TextViewStyledLayout,
        paragraph: usize,
    ) -> (&TextViewDisplayLine, &TextViewDisplayLine) {
        let mut lines = layout
            .lines
            .iter()
            .filter(|line| line.paragraph == paragraph);
        let first = lines.next().expect("paragraph line");
        (first, lines.last().unwrap_or(first))
    }

    /// Top and height of the paragraph containing the iterator, in buffer coordinates.
    pub fn get_line_yrange(&self, iter: TextIter) -> Result<(i32, i32), TextViewError> {
        let layout = self.current_navigation_layout()?;
        let offset = layout.offset_of(iter)?;
        let paragraph = layout.line_containing(offset)?.paragraph;
        let (first, last) = Self::paragraph_lines(&layout, paragraph);
        let top = pango_pixel(first.y)?;
        Ok((top, pango_pixel(last.y + last.height)? - top))
    }

    /// Start of the paragraph at a buffer y and that paragraph's top; points outside the text
    /// clamp to the first or last paragraph.
    pub fn get_line_at_y(&self, y: i32) -> Result<(TextIter, i32), TextViewError> {
        let layout = self.current_navigation_layout()?;
        let (_, line) = layout.line_at_y(f64::from(y))?;
        let (first, _) = Self::paragraph_lines(&layout, line.paragraph);
        let iter = layout.offset_iter(first.source.start)?;
        Ok((iter, pango_pixel(first.y)?))
    }

    pub fn starts_display_line(&self, iter: TextIter) -> Result<bool, TextViewError> {
        let layout = self.current_navigation_layout()?;
        let offset = layout.offset_of(iter)?;
        Ok(layout.lines.iter().any(|line| line.source.start == offset))
    }

    pub fn forward_display_line(&self, iter: &mut TextIter) -> Result<bool, TextViewError> {
        self.move_display_line(iter, |layout, offset| layout.next_display_line(offset))
    }

    pub fn backward_display_line(&self, iter: &mut TextIter) -> Result<bool, TextViewError> {
        self.move_display_line(iter, |layout, offset| layout.previous_display_line(offset))
    }

    pub fn forward_display_line_end(&self, iter: &mut TextIter) -> Result<bool, TextViewError> {
        self.move_display_line(iter, |layout, offset| {
            layout.display_line_edge(offset, true)
        })
    }

    pub fn backward_display_line_start(&self, iter: &mut TextIter) -> Result<bool, TextViewError> {
        self.move_display_line(iter, |layout, offset| {
            layout.display_line_edge(offset, false)
        })
    }

    // Applies one display-line motion; true when the iterator moved and is not the buffer end.
    fn move_display_line(
        &self,
        iter: &mut TextIter,
        motion: impl Fn(&TextViewStyledLayout, usize) -> Result<usize, TextViewError>,
    ) -> Result<bool, TextViewError> {
        let layout = self.current_navigation_layout()?;
        let offset = layout.offset_of(*iter)?;
        let next = motion(&layout, offset)?;
        *iter = layout.offset_iter(next)?;
        Ok(next != offset && next != layout.buffer.snapshot().character_count())
    }

    /// Moves by visual cursor positions, right for a positive count; true when the iterator
    /// moved and is not the buffer end. A repeating visual cycle resolves by its period.
    pub fn move_visually(&self, iter: &mut TextIter, count: i32) -> Result<bool, TextViewError> {
        let layout = self.current_navigation_layout()?;
        let origin = layout.offset_of(*iter)?;
        let offset = Self::visual_target(&layout, origin, count)?;
        *iter = layout.offset_iter(offset)?;
        Ok(offset != origin && offset != layout.buffer.snapshot().character_count())
    }

    fn visual_target(
        layout: &TextViewStyledLayout,
        origin: usize,
        count: i32,
    ) -> Result<usize, TextViewError> {
        let mut visited = vec![origin];
        let mut remaining = count.unsigned_abs() as usize;
        while remaining > 0 {
            let current = *visited.last().expect("visited origin");
            let Some(next) = layout.visual_step(current, count > 0)? else {
                break;
            };
            remaining -= 1;
            if let Some(start) = visited.iter().position(|offset| *offset == next) {
                let period = visited.len() - start;
                return Ok(visited[start + remaining % period]);
            }
            visited.push(next);
        }
        Ok(*visited.last().expect("visited origin"))
    }

    /// Scrolls the least distance that shows the iterator inside the visible area shrunk by
    /// within_margin on each side, or aligns it by xalign/yalign; true when a scroll began.
    pub fn scroll_to_iter(
        &self,
        iter: TextIter,
        within_margin: f64,
        use_align: bool,
        xalign: f64,
        yalign: f64,
    ) -> Result<bool, TextViewError> {
        validate_scroll(within_margin, xalign, yalign)?;
        let rectangle = self.get_iter_location(iter)?;
        let screen = self.get_visible_rect()?;
        let mut scrolled = false;
        for (adjustment, position, size, origin, extent, align, right_gap) in [
            (
                self.get_vadjustment(),
                rectangle.y,
                rectangle.height,
                screen.y,
                screen.height,
                yalign,
                0,
            ),
            (
                self.get_hadjustment(),
                rectangle.x,
                rectangle.width,
                screen.x,
                screen.width,
                xalign,
                1,
            ),
        ] {
            let inset = (f64::from(extent) * within_margin) as i32;
            let start = origin + inset;
            let length = (extent - inset * 2).max(1);
            let increment = if use_align {
                let destination =
                    f64::from(position) + f64::from(size) * align - f64::from(length) * align;
                destination as i32 - start + inset
            } else if position < start {
                position - start - inset
            } else if position + size > start + length - right_gap {
                position + size - (start + length - right_gap) + inset
            } else {
                0
            };
            if increment != 0 {
                // The view follows the caret at once: animating every step of a held arrow
                // key redraws the text for each frame of each step.
                adjustment
                    .set_value(adjustment.get_value().trunc() + f64::from(increment))
                    .map_err(source)?;
                scrolled = true;
            }
        }
        self.queue_rows_draw()?;
        Ok(scrolled)
    }

    /// Records the mark's current position in a private mark and scrolls to it now when a
    /// layout is available, else after the next text-window allocation.
    pub fn scroll_to_mark(
        &self,
        mark: TextMarkHandle,
        within_margin: f64,
        use_align: bool,
        xalign: f64,
        yalign: f64,
    ) -> Result<(), TextViewError> {
        validate_scroll(within_margin, xalign, yalign)?;
        let buffer = self.get_buffer();
        let placement = buffer.mark(mark).map_err(source)?;
        let iter = buffer.iter_at_mark(mark).map_err(source)?;
        let private = buffer
            .create_mark(None, iter, placement.gravity)
            .map_err(source)?;
        let retired = self.0.pending_scroll.replace(Some(TextViewPendingScroll {
            buffer: buffer.clone(),
            mark: private,
            within_margin,
            use_align,
            xalign,
            yalign,
        }));
        if let Some(retired) = retired {
            retired.release();
        }
        if self.0.display.allocation().width > 0 && self.render_services().is_ok() {
            self.flush_scroll()?;
        }
        Ok(())
    }

    pub fn scroll_mark_onscreen(&self, mark: TextMarkHandle) -> Result<(), TextViewError> {
        self.scroll_to_mark(mark, 0.0, false, 0.0, 0.0)
    }

    // Performs the queued mark scroll against the current buffer.
    fn flush_scroll(&self) -> Result<(), TextViewError> {
        let Some(pending) = self.0.pending_scroll.take() else {
            return Ok(());
        };
        let result = if pending.buffer.same_buffer(&self.get_buffer()) {
            pending
                .buffer
                .iter_at_mark(pending.mark)
                .map_err(source)
                .and_then(|iter| {
                    self.scroll_to_iter(
                        iter,
                        pending.within_margin,
                        pending.use_align,
                        pending.xalign,
                        pending.yalign,
                    )
                })
                .map(drop)
        } else {
            Ok(())
        };
        pending.release();
        result
    }

    /// Moves the mark into the visible paragraph range; true when it was outside.
    pub fn move_mark_onscreen(&self, mark: TextMarkHandle) -> Result<bool, TextViewError> {
        let buffer = self.get_buffer();
        let iter = buffer.iter_at_mark(mark).map_err(source)?;
        let Some(target) = self.clamp_iter_onscreen(iter)? else {
            return Ok(false);
        };
        buffer.move_mark(mark, target).map_err(source)?;
        Ok(true)
    }

    /// Places the cursor inside the visible area; true when it was outside.
    pub fn place_cursor_onscreen(&self) -> Result<bool, TextViewError> {
        let buffer = self.get_buffer();
        let iter = buffer.iter_at_mark(buffer.insert_mark()).map_err(source)?;
        let Some(target) = self.clamp_iter_onscreen(iter)? else {
            return Ok(false);
        };
        buffer.place_cursor(target).map_err(source)?;
        Ok(true)
    }

    // GTK clamp_iter_to_vrange: an iterator partly above the visible rectangle moves to the
    // first fully visible display line, one partly below to the last, at the same x.
    fn clamp_iter_onscreen(&self, iter: TextIter) -> Result<Option<TextIter>, TextViewError> {
        let layout = self.current_navigation_layout()?;
        let visible = self.get_visible_rect()?;
        let (top, bottom) = (
            f64::from(visible.y),
            f64::from(visible.y) + f64::from(visible.height),
        );
        let [x, y, _, height] = layout.iter_rectangle(iter)?;
        let line = if y < top {
            layout
                .lines
                .iter()
                .find(|line| line.y >= top)
                .or(layout.lines.last())
        } else if y + height > bottom {
            layout
                .lines
                .iter()
                .rev()
                .find(|line| line.y + line.height <= bottom)
                .or(layout.lines.first())
        } else {
            return Ok(None);
        };
        let line = line.ok_or(TextViewError::InvalidValue)?;
        let (target, _) = layout.iter_after_position(x, line.y + line.height / 2.0)?;
        Ok(Some(target))
    }

    // GTK cursor-follow: scrolls the insertion mark into view once the text body can lay out
    // text, at once when allocated and otherwise after the next allocation.
    fn reveal_cursor(&self) -> Result<(), TextViewError> {
        self.scroll_mark_onscreen(self.get_buffer().insert_mark())
    }
}

// A queued scroll_to_mark: a private buffer mark copied from the requested one.
struct TextViewPendingScroll {
    buffer: TextBuffer,
    mark: TextMarkHandle,
    within_margin: f64,
    use_align: bool,
    xalign: f64,
    yalign: f64,
}

impl TextViewPendingScroll {
    fn release(self) {
        let _ = self.buffer.delete_mark(self.mark);
    }
}

fn validate_scroll(within_margin: f64, xalign: f64, yalign: f64) -> Result<(), TextViewError> {
    if !(0.0..0.5).contains(&within_margin)
        || [xalign, yalign]
            .iter()
            .any(|value| !(0.0..=1.0).contains(value))
    {
        return Err(TextViewError::InvalidValue);
    }
    Ok(())
}

// PANGO_PIXELS: nearest logical pixel with halves rounded up.
fn pango_pixel(value: f64) -> Result<i32, TextViewError> {
    let value = (value + TEXT_VIEW_PIXEL_ROUND_OFFSET).floor();
    if value.is_finite() && value >= f64::from(i32::MIN) && value <= f64::from(i32::MAX) {
        Ok(value as i32)
    } else {
        Err(TextViewError::InvalidValue)
    }
}

// Rounds each component of a layout rectangle independently, keeping signed widths.
fn pango_rectangle([x, y, width, height]: [f64; 4]) -> Result<GdkRectangle, TextViewError> {
    Ok(GdkRectangle {
        x: pango_pixel(x)?,
        y: pango_pixel(y)?,
        width: pango_pixel(width)?,
        height: pango_pixel(height)?,
    })
}

fn text_view_integer_rectangle(rectangle: [f64; 4]) -> Result<GdkRectangle, TextViewError> {
    let [x, y, width, height] = rectangle;
    let edges = [
        x.floor(),
        y.floor(),
        (x + width).ceil(),
        (y + height).ceil(),
    ];
    if edges.iter().any(|value| {
        !value.is_finite() || *value < f64::from(i32::MIN) || *value > f64::from(i32::MAX)
    }) || width < 0.0
        || height < 0.0
    {
        return Err(TextViewError::InvalidValue);
    }
    Ok(GdkRectangle {
        x: edges[0] as i32,
        y: edges[1] as i32,
        width: i32::try_from(edges[2] as i64 - edges[0] as i64)
            .map_err(|_| TextViewError::InvalidValue)?,
        height: i32::try_from(edges[3] as i64 - edges[1] as i64)
            .map_err(|_| TextViewError::InvalidValue)?,
    })
}

#[derive(Clone)]
pub struct TextViewMoveRequest {
    pub view: TextView,
    pub step: EntryMovementStep,
    pub count: i32,
    pub extend_selection: bool,
}

#[derive(Clone)]
pub struct TextViewDeleteRequest {
    pub view: TextView,
    pub kind: EntryDeleteType,
    pub count: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextExtendSelection {
    Word,
    Line,
}

/// extend-selection arguments; handlers and the default replace start and end in place.
pub struct TextViewExtendSelectionRequest {
    pub view: TextView,
    pub granularity: TextExtendSelection,
    pub location: TextIter,
    pub start: Cell<TextIter>,
    pub end: Cell<TextIter>,
}

impl TextView {
    pub fn connect_move_cursor(
        &self,
        after: bool,
        callback: impl Fn(&TextViewMoveRequest) + 'static,
    ) -> HandlerId {
        self.0.move_cursor.connect(after, callback)
    }

    pub fn stop_move_cursor_emission(&self) -> bool {
        self.0.move_cursor.stop()
    }

    pub fn connect_delete_from_cursor(
        &self,
        after: bool,
        callback: impl Fn(&TextViewDeleteRequest) + 'static,
    ) -> HandlerId {
        self.0.delete_cursor.connect(after, callback)
    }

    pub fn stop_delete_from_cursor_emission(&self) -> bool {
        self.0.delete_cursor.stop()
    }

    /// Handlers run before the class default; one returning true stops the emission.
    pub fn connect_extend_selection(
        &self,
        callback: impl Fn(&TextViewExtendSelectionRequest) -> bool + 'static,
    ) -> HandlerId {
        self.0.extend_selection.connect(callback)
    }

    pub fn move_cursor(
        &self,
        step: EntryMovementStep,
        count: i32,
        extend_selection: bool,
    ) -> Result<(), TextViewError> {
        let request = TextViewMoveRequest {
            view: self.clone(),
            step,
            count,
            extend_selection,
        };
        let class = self.0.class.clone();
        self.run_live(&self.0.move_cursor, &request, || {
            class.move_cursor(&request)
        })
    }

    pub fn delete_from_cursor(
        &self,
        kind: EntryDeleteType,
        count: i32,
    ) -> Result<(), TextViewError> {
        let request = TextViewDeleteRequest {
            view: self.clone(),
            kind,
            count,
        };
        let class = self.0.class.clone();
        self.run_live(&self.0.delete_cursor, &request, || {
            class.delete_from_cursor(&request)
        })
    }

    /// Emits extend-selection for a location and returns the resulting range and whether a
    /// handler or the default handled it.
    pub fn extend_selection(
        &self,
        granularity: TextExtendSelection,
        location: TextIter,
    ) -> Result<(TextIter, TextIter, bool), TextViewError> {
        self.ensure_live()?;
        let request = TextViewExtendSelectionRequest {
            view: self.clone(),
            granularity,
            location,
            start: Cell::new(location),
            end: Cell::new(location),
        };
        let handled = if self.0.extend_selection.emit_handled(&request).is_some() {
            true
        } else {
            self.ensure_live()?;
            self.0.class.clone().extend_selection(&request)?
        };
        Ok((request.start.get(), request.end.get(), handled))
    }

    /// GTK's default: a word around the location (or the space between words, kept within its
    /// paragraph), or the display line holding it. Always reports the request handled.
    pub fn extend_selection_default(
        &self,
        request: &TextViewExtendSelectionRequest,
    ) -> Result<bool, TextViewError> {
        let image = self.get_buffer().snapshot();
        let mut start = request.location;
        let mut end = request.location;
        match request.granularity {
            TextExtendSelection::Word => {
                if start.inside_word(&image).map_err(source)? {
                    if !start.starts_word(&image).map_err(source)? {
                        start.backward_visible_word_start(&image).map_err(source)?;
                    }
                    if !end.ends_word(&image).map_err(source)?
                        && !end.forward_visible_word_end(&image).map_err(source)?
                    {
                        end.forward_to_end(&image).map_err(source)?;
                    }
                } else {
                    let mut probe = start;
                    if probe.backward_visible_word_start(&image).map_err(source)? {
                        probe.forward_visible_word_end(&image).map_err(source)?;
                    }
                    if probe.get_line(&image).map_err(source)?
                        == start.get_line(&image).map_err(source)?
                    {
                        start = probe;
                    } else {
                        start.set_line_offset(&image, 0).map_err(source)?;
                    }
                    let mut probe = end;
                    if !probe.forward_visible_word_end(&image).map_err(source)? {
                        probe.forward_to_end(&image).map_err(source)?;
                    }
                    if probe.ends_word(&image).map_err(source)? {
                        probe.backward_visible_word_start(&image).map_err(source)?;
                    }
                    if probe.get_line(&image).map_err(source)?
                        == end.get_line(&image).map_err(source)?
                    {
                        end = probe;
                    } else {
                        end.forward_to_line_end(&image).map_err(source)?;
                    }
                }
            }
            TextExtendSelection::Line => {
                if self.starts_display_line(start)? {
                    self.backward_display_line(&mut start)?;
                } else {
                    self.backward_display_line_start(&mut start)?;
                    if !self.starts_display_line(end)? {
                        self.forward_display_line_end(&mut end)?;
                    }
                }
            }
        }
        request.start.set(start);
        request.end.set(end);
        Ok(true)
    }

    /// GTK's default motion: a hidden cursor scrolls instead; else the IM resets, a selection
    /// collapses toward the motion, and a failed motion leaves focus or rings the error bell.
    pub fn move_cursor_default(
        &self,
        step: EntryMovementStep,
        count: i32,
        extend_selection: bool,
    ) -> Result<(), TextViewError> {
        use EntryMovementStep as Step;
        if !self.get_cursor_visible() {
            return self.move_hidden_cursor(step, count);
        }
        self.reset_im_context()?;
        if matches!(step, Step::Pages | Step::HorizontalPages) {
            if !self.scroll_pages(step == Step::Pages, count, extend_selection)? {
                self.error_bell()?;
            }
            return self.reset_cursor_blink();
        }
        let buffer = self.get_buffer();
        let image = buffer.snapshot();
        let rtl =
            self.widget().direction() == crate::widget_layout::WidgetLayoutDirection::RightToLeft;
        let mut insert = image.iter_at_mark(image.insert_mark()).map_err(source)?;
        let mut cancel_selection = false;
        if !extend_selection {
            let bound = image
                .iter_at_mark(image.selection_bound_mark())
                .map_err(source)?;
            let (first, last) = if bound.offset() <= insert.offset() {
                (bound, insert)
            } else {
                (insert, bound)
            };
            insert = if (count > 0) != rtl { last } else { first };
            cancel_selection = first != last;
        }
        let mut newplace = insert;
        let mut leave = None;
        let mut cursor_x = None;
        match step {
            Step::LogicalPositions => {
                if !cancel_selection {
                    newplace
                        .forward_visible_cursor_positions(&image, count)
                        .map_err(source)?;
                }
            }
            Step::VisualPositions => {
                if !cancel_selection {
                    self.move_visually(&mut newplace, count)?;
                }
            }
            Step::Words => {
                let count = if rtl { count.saturating_neg() } else { count };
                if count < 0 {
                    newplace
                        .backward_visible_word_starts(&image, count.saturating_neg())
                        .map_err(source)?;
                } else if count > 0
                    && !newplace
                        .forward_visible_word_ends(&image, count)
                        .map_err(source)?
                {
                    newplace.forward_to_line_end(&image).map_err(source)?;
                }
            }
            Step::DisplayLines => {
                let layout = self.current_navigation_layout()?;
                let x = self.virtual_cursor(&layout, insert)?[0];
                cursor_x = Some(x);
                leave = Some(if count < 0 {
                    crate::widget::WidgetFocusDirection::Up
                } else {
                    crate::widget::WidgetFocusDirection::Down
                });
                let mut offset = newplace.offset();
                if Self::move_by_display_lines(&layout, &mut offset, count)? {
                    offset = Self::display_offset_at_x(&layout, offset, x)?;
                } else if count < 0 {
                    offset = layout.offset_of(
                        image.iter_at_line(newplace.get_line(&image).map_err(source)?),
                    )?;
                } else if count > 0 {
                    offset = image
                        .forward_to_line_end(newplace)
                        .map_err(source)?
                        .offset();
                }
                newplace = image.iter_at_offset(offset as i64).map_err(source)?;
            }
            Step::DisplayLineEnds => {
                let layout = self.current_navigation_layout()?;
                let mut offset = newplace.offset();
                let mut remaining = count;
                if remaining > 1 {
                    remaining -= 1;
                    Self::move_by_display_lines(&layout, &mut offset, remaining)?;
                } else if remaining < -1 {
                    remaining += 1;
                    Self::move_by_display_lines(&layout, &mut offset, remaining)?;
                }
                if remaining != 0 {
                    offset = layout.display_line_edge(offset, remaining > 0)?;
                }
                newplace = image.iter_at_offset(offset as i64).map_err(source)?;
            }
            Step::Paragraphs => {
                if count > 0 {
                    let mut remaining = count;
                    if !newplace.ends_line(&image).map_err(source)? {
                        newplace.forward_to_line_end(&image).map_err(source)?;
                        remaining -= 1;
                    }
                    newplace
                        .forward_visible_lines(&image, remaining)
                        .map_err(source)?;
                    newplace.forward_to_line_end(&image).map_err(source)?;
                } else if count < 0 {
                    newplace.set_line_offset(&image, 0).map_err(source)?;
                    newplace
                        .forward_visible_lines(&image, count)
                        .map_err(source)?;
                    newplace.set_line_offset(&image, 0).map_err(source)?;
                }
            }
            Step::ParagraphEnds => {
                if count > 0 && !newplace.ends_line(&image).map_err(source)? {
                    newplace.forward_to_line_end(&image).map_err(source)?;
                } else if count < 0 {
                    newplace.set_line_offset(&image, 0).map_err(source)?;
                }
            }
            Step::BufferEnds => {
                if count > 0 {
                    newplace.forward_to_end(&image).map_err(source)?;
                } else if count < 0 {
                    newplace = image.iter_at_offset(0).map_err(source)?;
                }
            }
            Step::Pages | Step::HorizontalPages => {}
        }
        if cancel_selection {
            buffer.place_cursor(insert).map_err(source)?;
        }
        if newplace != insert {
            self.move_insert(newplace, extend_selection)?;
            self.reveal_cursor()?;
            if let Some(x) = cursor_x {
                self.set_virtual_cursor([Some(x), None])?;
            }
        } else if let Some(direction) = leave {
            if !self.widget().keynav_failed(direction)? {
                self.widget().move_focus(direction)?;
            }
        } else if !cancel_selection {
            self.error_bell()?;
        }
        self.reset_cursor_blink()
    }

    // GTK move_cursor: extending moves only the insertion mark.
    fn move_insert(&self, target: TextIter, extend_selection: bool) -> Result<(), TextViewError> {
        let buffer = self.get_buffer();
        if extend_selection {
            buffer.move_mark(buffer.insert_mark(), target)
        } else {
            buffer.place_cursor(target)
        }
        .map_err(source)
    }

    // The stored virtual cursor, else the strong cursor's x and middle y in buffer coordinates.
    fn virtual_cursor(
        &self,
        layout: &TextViewStyledLayout,
        insert: TextIter,
    ) -> Result<[f64; 2], TextViewError> {
        let [x, y] = self
            .0
            .virtual_cursor
            .get()
            .filter(|(at, _)| *at == insert)
            .map_or([None; 2], |(_, position)| position);
        let [strong, _] = layout.cursor_locations(insert)?;
        Ok([
            x.unwrap_or(strong[0]),
            y.unwrap_or(strong[1] + strong[3] / 2.0),
        ])
    }

    fn set_virtual_cursor(&self, position: [Option<f64>; 2]) -> Result<(), TextViewError> {
        let buffer = self.get_buffer();
        let insert = buffer.iter_at_mark(buffer.insert_mark()).map_err(source)?;
        self.0.virtual_cursor.set(Some((insert, position)));
        Ok(())
    }

    // GTK move_iter_by_lines: repeated next/previous display-line steps; the last step's
    // moved-and-not-end result is returned. A step that cannot move ends the repetition.
    fn move_by_display_lines(
        layout: &TextViewStyledLayout,
        offset: &mut usize,
        count: i32,
    ) -> Result<bool, TextViewError> {
        let end = layout.buffer.snapshot().character_count();
        let mut moved = true;
        for _ in 0..count.unsigned_abs() {
            let next = if count < 0 {
                layout.previous_display_line(*offset)?
            } else {
                layout.next_display_line(*offset)?
            };
            moved = next != *offset && next != end;
            *offset = next;
            if !moved {
                break;
            }
        }
        Ok(moved)
    }

    // GTK move_iter_to_x: the position nearest x on the display line holding offset; a soft
    // wrap end stays on its own line.
    fn display_offset_at_x(
        layout: &TextViewStyledLayout,
        offset: usize,
        x: f64,
    ) -> Result<usize, TextViewError> {
        let index = layout.display_line_index(offset)?;
        let line = &layout.lines[index];
        let (iter, _) = layout.iter_after_position(x, line.y + line.height / 2.0)?;
        let target = layout
            .offset_of(iter)?
            .clamp(line.source.start, line.source.end);
        if target == line.source.end {
            layout.display_line_end(index)
        } else {
            Ok(target)
        }
    }

    // A hidden cursor scrolls the viewport by the matching step and leaves focus when an arrow
    // motion cannot scroll.
    fn move_hidden_cursor(&self, step: EntryMovementStep, count: i32) -> Result<(), TextViewError> {
        use crate::widget::WidgetFocusDirection as Focus;
        use EntryMovementStep as Step;
        use TextViewScrollStep as Scroll;
        let (scroll, leave) = match step {
            Step::VisualPositions => (
                Scroll::HorizontalSteps,
                Some(if count > 0 { Focus::Right } else { Focus::Left }),
            ),
            Step::LogicalPositions | Step::Words => (Scroll::HorizontalSteps, None),
            Step::DisplayLineEnds => (Scroll::HorizontalEnds, None),
            Step::DisplayLines => (
                Scroll::Steps,
                Some(if count > 0 { Focus::Down } else { Focus::Up }),
            ),
            Step::Paragraphs | Step::ParagraphEnds => (Scroll::Steps, None),
            Step::Pages => (Scroll::Pages, None),
            Step::HorizontalPages => (Scroll::HorizontalPages, None),
            Step::BufferEnds => (Scroll::Ends, None),
        };
        let (horizontal, vertical) = (self.get_hadjustment(), self.get_vadjustment());
        let before = (horizontal.get_value(), vertical.get_value());
        self.move_viewport_default(scroll, count)?;
        let unchanged = before == (horizontal.get_target_value(), vertical.get_target_value());
        if let (true, Some(direction)) = (unchanged, leave) {
            if !self.widget().keynav_failed(direction)? {
                self.widget().move_focus(direction)?;
            }
        }
        Ok(())
    }

    // GTK scroll_pages/scroll_hpages: scroll one adjustment by page increments and carry the
    // virtual cursor along, or jump to the buffer or line edge when already at the limit.
    fn scroll_pages(
        &self,
        vertical: bool,
        count: i32,
        extend_selection: bool,
    ) -> Result<bool, TextViewError> {
        let buffer = self.get_buffer();
        let insert_mark = buffer.insert_mark();
        if self.0.pending_scroll.borrow().is_some() {
            self.cancel_pending_scroll();
        } else {
            self.scroll_mark_onscreen(insert_mark)?;
        }
        let layout = self.current_navigation_layout()?;
        let image = buffer.snapshot();
        let old = image.iter_at_mark(insert_mark).map_err(source)?;
        let adjustment = if vertical {
            self.get_vadjustment()
        } else {
            self.get_hadjustment()
        };
        let value = adjustment.get_value();
        let at_start = count < 0 && value <= adjustment.get_lower() + SCROLL_LIMIT_EPSILON;
        let at_end = count > 0
            && value >= adjustment.get_upper() - adjustment.get_page_size() - SCROLL_LIMIT_EPSILON;
        let target = if at_start || at_end {
            let mut target = old;
            if vertical && at_start {
                target = image.iter_at_offset(0).map_err(source)?;
            } else if vertical {
                target.forward_to_end(&image).map_err(source)?;
            } else if at_start {
                target.set_line_offset(&image, 0).map_err(source)?;
            } else if !target.ends_line(&image).map_err(source)? {
                target.forward_to_line_end(&image).map_err(source)?;
            }
            self.move_insert(target, extend_selection)?;
            target
        } else {
            let [mut x, mut y] = self.virtual_cursor(&layout, old)?;
            adjustment
                .set_value(value + f64::from(count) * adjustment.get_page_increment())
                .map_err(source)?;
            let moved = adjustment.get_value() - value;
            if vertical {
                y += moved;
            } else {
                x += moved;
            }
            let (mut target, _) = layout.iter_after_position(x, y)?;
            if let Some(clamped) = self.clamp_iter_onscreen(target)? {
                target = clamped;
            }
            self.move_insert(target, extend_selection)?;
            self.set_virtual_cursor([Some(x), Some(y)])?;
            target
        };
        self.scroll_mark_onscreen(insert_mark)?;
        Ok(target != old)
    }

    // The cached frame, or a fresh one for the allocated text window width.
    fn current_navigation_layout(&self) -> Result<Rc<TextViewStyledLayout>, TextViewError> {
        let width = self.0.display.allocation().width;
        if !self.0.viewport_only.get() || width <= 0 {
            if let Ok(layout) = self.layout_snapshot() {
                return Ok(layout);
            }
        }
        if width <= 0 {
            return Err(TextViewError::Source(
                "display-line navigation requires an allocated styled body".to_owned(),
            ));
        }
        self.styled_layout(f64::from(width))
    }

    /// GTK's default deletion: the selection for character deletes, else the counted range
    /// from the cursor; an empty range or a refused edit rings the error bell.
    pub fn delete_from_cursor_default(
        &self,
        kind: EntryDeleteType,
        count: i32,
    ) -> Result<(), TextViewError> {
        self.reset_im_context()?;
        let buffer = self.get_buffer();
        let editable = self.get_editable();
        if kind == EntryDeleteType::Characters
            && buffer.delete_selection(true, editable).map_err(source)?
        {
            return Ok(());
        }
        let image = buffer.snapshot();
        let insert = image.iter_at_mark(image.insert_mark()).map_err(source)?;
        let mut start = insert;
        let mut end = insert;
        match kind {
            EntryDeleteType::Characters => {
                end.forward_cursor_positions(&image, count)
                    .map_err(source)?;
            }
            EntryDeleteType::WordEnds => {
                if count > 0 {
                    end.forward_word_ends(&image, count).map_err(source)?;
                } else if count < 0 {
                    start
                        .backward_word_starts(&image, count.saturating_neg())
                        .map_err(source)?;
                }
            }
            EntryDeleteType::Words
            | EntryDeleteType::DisplayLines
            | EntryDeleteType::DisplayLineEnds => {}
            EntryDeleteType::ParagraphEnds => {
                if count > 0 {
                    let mut remaining = count;
                    if end.ends_line(&image).map_err(source)? {
                        end.forward_line(&image).map_err(source)?;
                        remaining -= 1;
                    }
                    while remaining > 0 && end.forward_to_line_end(&image).map_err(source)? {
                        remaining -= 1;
                    }
                } else if count < 0 {
                    if start.starts_line(&image).map_err(source)? {
                        start.backward_line(&image).map_err(source)?;
                        if !end.ends_line(&image).map_err(source)? {
                            start.forward_to_line_end(&image).map_err(source)?;
                        }
                    } else {
                        start.set_line_offset(&image, 0).map_err(source)?;
                    }
                    start
                        .backward_lines(&image, (count + 1).saturating_neg())
                        .map_err(source)?;
                }
            }
            EntryDeleteType::Paragraphs => {
                if count > 0 {
                    start.set_line_offset(&image, 0).map_err(source)?;
                    end.forward_to_line_end(&image).map_err(source)?;
                    for _ in 1..count.min(image.line_count().saturating_add(1) as i32) {
                        end.forward_to_line_end(&image).map_err(source)?;
                    }
                }
            }
            EntryDeleteType::Whitespace => {
                let blank = |character: char| matches!(character, ' ' | '\t');
                let chars: Vec<_> = image.text().chars().collect();
                let center = insert.offset();
                let first = chars[..center]
                    .iter()
                    .rposition(|character| !blank(*character))
                    .map_or(0, |position| position + 1);
                let last = chars[center..]
                    .iter()
                    .position(|character| !blank(*character))
                    .map_or(chars.len(), |position| center + position);
                start = image.iter_at_offset(first as i64).map_err(source)?;
                end = image.iter_at_offset(last as i64).map_err(source)?;
            }
        }
        if start == end {
            return self.error_bell();
        }
        if !buffer
            .delete_interactive(start, end, editable)
            .map_err(source)?
        {
            self.error_bell()?;
        }
        self.0.virtual_cursor.set(None);
        self.reveal_cursor()
    }
}

// Applications drive this context. Retiring the binding or view cancels unfinished requests without
// a completion event; committed cut/paste prefixes are not rolled back.
#[derive(Clone)]
pub struct TextViewClipboardServices {
    pub clipboard: Clipboard,
    pub context: MainContext,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TextViewClipboardRequestId(OwnerId);

pub struct TextViewClipboardCompletion {
    pub request: TextViewClipboardRequestId,
    pub action: TextViewAction,
    pub selection: crate::selection_data::SelectionTarget,
    pub result: Result<(), TextViewError>,
}

struct TextViewClipboardTask {
    id: TextViewClipboardRequestId,
    request: TextBufferClipboardRequest,
    context: MainContext,
    task: TaskId,
}

impl Drop for TextViewClipboardTask {
    fn drop(&mut self) {
        self.request.cancel();
        self.context.cancel(self.task);
    }
}

impl TextView {
    pub fn set_clipboard_services(
        &self,
        services: Option<TextViewClipboardServices>,
    ) -> Result<(), TextViewError> {
        self.widget().ensure_live()?;
        drop(self.0.clipboard_services.replace(services));
        self.cancel_clipboard_requests();
        self.cancel_popup_request();
        Ok(())
    }

    // A clipboard of another or a closed display cannot serve this view.
    fn clipboard_usable(&self, clipboard: &Clipboard) -> bool {
        if self.widget().is_destroyed() || clipboard.get_display().is_closed() {
            return false;
        }
        match self.widget().get_display() {
            Ok(display) => display == clipboard.get_display(),
            Err(crate::widget::WidgetNativeError::MissingWindow) => true,
            Err(_) => false,
        }
    }

    pub fn cancel_clipboard_requests(&self) {
        drop(std::mem::take(&mut *self.0.clipboard_tasks.borrow_mut()));
    }

    fn install_primary_input(&self) -> Result<(), TextViewError> {
        let gesture = crate::gesture::GestureMultiPress::new(&self.widget()).map_err(source)?;
        gesture.set_button(crate::gesture::GESTURE_ANY_BUTTON);
        let weak = self.downgrade();
        let weak_gesture = gesture.downgrade();
        let handler = gesture.connect_pressed(move |press| {
            if let (Some(view), Some(gesture)) = (weak.upgrade(), weak_gesture.upgrade()) {
                view.record(view.primary_gesture_pressed(&gesture, press));
            }
        });
        *self.0.primary_input.borrow_mut() = Some(TextViewPrimaryInput { gesture, handler });
        Ok(())
    }

    // Gesture recognition supplies widget-local positions and click counts; a middle press pastes
    // PRIMARY at the hit-tested position and a context-menu press opens the popup.
    fn primary_gesture_pressed(
        &self,
        gesture: &crate::gesture::Gesture,
        press: &crate::gesture::GesturePress,
    ) -> Result<(), TextViewError> {
        let sequence = gesture.get_current_sequence();
        let event = gesture
            .get_last_event(sequence)
            .ok_or(TextViewError::StaleOperation)?;
        let popup = press.count == 1 && event.triggers_context_menu();
        let button = gesture.get_current_button();
        let primary = button == crate::gdk_event::GDK_BUTTON_PRIMARY && !popup;
        if button != crate::gdk_event::GDK_BUTTON_MIDDLE && !popup && !primary {
            return Ok(());
        }
        let widget = self.widget();
        widget.ensure_interactive()?;
        // Widget coordinates lie in the widget window; the body lies in the text window.
        let display = self.0.display.allocation();
        let text = self.window_area(TextViewWindowType::Text)?;
        let x = press.position.x - f64::from(text.x) - f64::from(display.x);
        let y = press.position.y - f64::from(text.y) - f64::from(display.y);
        if !(0.0..f64::from(display.width)).contains(&x)
            || !(0.0..f64::from(display.height)).contains(&y)
        {
            return Ok(());
        }
        widget.grab_focus()?;
        gesture
            .set_sequence_state(sequence, crate::gesture::EventSequenceState::Claimed)
            .map_err(source)?;
        self.reset_cursor_blink()?;
        if press.count == 1 {
            self.reset_im_context()?;
        }
        if popup {
            return self.schedule_popup(TextViewPopupKind::Menu);
        }
        let (buffer_x, buffer_y) = self.scroll_origin();
        let (location, _) = self
            .current_navigation_layout()?
            .iter_after_position(x + f64::from(buffer_x), y + f64::from(buffer_y))?;
        if primary {
            let extends = event.get_state().unwrap_or(0) & crate::accelerator::ACCEL_SHIFT != 0;
            return self.select_from_click(location, press.count, extends);
        }
        if !widget.setting_boolean(
            crate::settings::ENABLE_PRIMARY_PASTE_SETTING,
            crate::settings::DEFAULT_ENABLE_PRIMARY_PASTE,
        ) {
            return Ok(());
        }
        let clipboard = self
            .selection_clipboard()
            .or_else(|| self.widget_clipboard(TEXT_VIEW_PRIMARY_SELECTION))
            .ok_or_else(|| {
                TextViewError::Source("PRIMARY transport is not configured".to_owned())
            })?;
        self.paste_primary_at(&clipboard, location)?;
        Ok(())
    }

    // GTK start_selection_drag for a press: one press places the cursor, two select a word and
    // three a display line through extend-selection; shift extends the existing selection.
    fn select_from_click(
        &self,
        location: TextIter,
        presses: u32,
        extends: bool,
    ) -> Result<(), TextViewError> {
        let granularity = match presses {
            1 => None,
            2 => Some(TextExtendSelection::Word),
            3 => Some(TextExtendSelection::Line),
            _ => return Ok(()),
        };
        let (mut insert, mut bound) = match granularity {
            Some(granularity) => {
                let (start, end, _) = self.extend_selection(granularity, location)?;
                (start, end)
            }
            None => (location, location),
        };
        let buffer = self.get_buffer();
        let image = buffer.snapshot();
        if extends {
            let old_insert = image.iter_at_mark(image.insert_mark()).map_err(source)?;
            let old_bound = image
                .iter_at_mark(image.selection_bound_mark())
                .map_err(source)?;
            let (old_start, old_end) = if old_insert.offset() <= old_bound.offset() {
                (old_insert, old_bound)
            } else {
                (old_bound, old_insert)
            };
            let cursor = location.offset();
            if cursor <= old_start.offset()
                || (cursor < old_end.offset() && old_insert.offset() <= old_bound.offset())
            {
                bound = old_end;
            } else {
                insert = bound;
                bound = old_start;
            }
        }
        buffer.select_range(insert, bound).map_err(source)
    }

    /// The caller supplies the hit-tested buffer iterator and PRIMARY transport. A right-gravity
    /// request mark tracks the target; disabling the setting creates no mark or request.
    pub fn paste_primary_at(
        &self,
        clipboard: &Clipboard,
        position: TextIter,
    ) -> Result<Option<TextViewClipboardRequestId>, TextViewError> {
        self.widget().ensure_interactive()?;
        if !self.widget().setting_boolean(
            crate::settings::ENABLE_PRIMARY_PASTE_SETTING,
            crate::settings::DEFAULT_ENABLE_PRIMARY_PASTE,
        ) {
            return Ok(None);
        }
        if clipboard.get_selection().name() != "PRIMARY" {
            return Err(TextViewError::InvalidValue);
        }
        let services = TextViewClipboardServices {
            context: clipboard.main_context(),
            clipboard: clipboard.clone(),
        };
        self.schedule_clipboard_with(TextViewAction::PasteClipboard, services, Some(position))
            .map(Some)
    }

    pub fn schedule_clipboard(
        &self,
        action: TextViewAction,
    ) -> Result<TextViewClipboardRequestId, TextViewError> {
        let services = self.clipboard_services().ok_or_else(|| {
            TextViewError::Source("clipboard transport is not configured".to_owned())
        })?;
        self.schedule_clipboard_with(action, services, None)
    }

    // Installed services, else the widget's CLIPBOARD (gtk_widget_get_clipboard) on its context.
    fn clipboard_services(&self) -> Option<TextViewClipboardServices> {
        if let Some(services) = self.0.clipboard_services.borrow().clone() {
            return Some(services);
        }
        let clipboard = self.widget_clipboard(TEXT_VIEW_CLIPBOARD_SELECTION)?;
        Some(TextViewClipboardServices {
            context: clipboard.main_context(),
            clipboard,
        })
    }

    fn widget_clipboard(&self, name: &str) -> Option<Clipboard> {
        let selection = crate::selection_data::SelectionTarget::new(name).ok()?;
        self.widget().get_clipboard(selection).ok()
    }

    // Runs one buffer clipboard request; a completed cut or paste reveals the cursor and every
    // uncancelled request emits clipboard-completed.
    fn schedule_clipboard_with(
        &self,
        action: TextViewAction,
        services: TextViewClipboardServices,
        location: Option<TextIter>,
    ) -> Result<TextViewClipboardRequestId, TextViewError> {
        if !self.clipboard_usable(&services.clipboard) {
            return Err(TextViewError::StaleOperation);
        }
        let buffer = self.get_buffer();
        let editable = self.get_editable();
        let clipboard = &services.clipboard;
        let request = TextBufferClipboardRequest::new();
        let future = match action {
            TextViewAction::CopyClipboard => buffer.copy_clipboard_request(clipboard, &request),
            TextViewAction::CutClipboard => {
                buffer.cut_clipboard_request(clipboard, editable, &request)
            }
            TextViewAction::PasteClipboard => {
                buffer.paste_clipboard_request(clipboard, location, editable, &request)
            }
            _ => return Err(TextViewError::InvalidValue),
        };
        let id = TextViewClipboardRequestId(OwnerId::new());
        let selection = clipboard.get_selection();
        let weak = self.downgrade();
        let task = services.context.spawn_local(async move {
            let result = future.await.map_err(TextViewError::Clipboard);
            let Some(view) = weak.upgrade() else { return };
            let retired = {
                let mut tasks = view.0.clipboard_tasks.borrow_mut();
                let index = tasks.iter().position(|task| task.id == id);
                index.map(|index| tasks.remove(index))
            };
            if retired.is_none() {
                return;
            }
            if result.is_ok() && action != TextViewAction::CopyClipboard {
                view.record(view.reveal_cursor());
            }
            view.0
                .clipboard_completed
                .emit(&TextViewClipboardCompletion {
                    request: id,
                    action,
                    selection,
                    result,
                });
        });
        self.0
            .clipboard_tasks
            .borrow_mut()
            .push(TextViewClipboardTask {
                id,
                request,
                context: services.context,
                task,
            });
        Ok(id)
    }

    pub fn connect_clipboard_completed(
        &self,
        callback: impl Fn(&TextViewClipboardCompletion) + 'static,
    ) -> HandlerId {
        self.0.clipboard_completed.connect(callback)
    }
}

const TEXT_VIEW_POPUP_SPACING: i16 = 5;
const TEXT_VIEW_POPUP_MARGIN: i16 = 10;
const TEXT_VIEW_POPUP_ANCHOR_PADDING: f64 = 5.0;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextViewPopupKind {
    Menu,
    Touch,
}

#[derive(Clone)]
pub enum TextViewPopupContainer {
    Menu(crate::menu::Menu),
    Box(crate::widget_box::WidgetBox),
}

pub struct TextViewPopup {
    pub kind: TextViewPopupKind,
    pub container: TextViewPopupContainer,
    popover: Option<crate::popover::Popover>,
}

impl TextViewPopup {
    pub fn widget(&self) -> WidgetState {
        match (&self.popover, &self.container) {
            (Some(popover), _) => popover.widget(),
            (None, TextViewPopupContainer::Menu(menu)) => menu.widget(),
            (None, TextViewPopupContainer::Box(container)) => container.widget(),
        }
    }

    pub fn close(&self) -> Result<(), TextViewError> {
        match (&self.container, &self.popover) {
            (TextViewPopupContainer::Menu(menu), _) => menu.popdown().map_err(source),
            (_, Some(popover)) => popover.popdown().map_err(source),
            _ => Ok(()),
        }
    }

    fn show(&self) -> Result<(), TextViewError> {
        match (&self.container, &self.popover) {
            (TextViewPopupContainer::Menu(menu), _) => {
                menu.widget().show()?;
                menu.shell().select_first(false).map_err(source)
            }
            (_, Some(popover)) => popover.popup().map_err(source),
            _ => Ok(()),
        }
    }
}

#[derive(Clone)]
pub struct TextViewPopupRequest {
    pub view: TextView,
    pub popup: Rc<TextViewPopup>,
    stopped: Rc<Cell<bool>>,
}

impl TextViewPopupRequest {
    pub fn stop_emission(&self) {
        self.stopped.set(true);
    }
}

#[derive(Clone, Copy)]
enum PopupAction {
    Cut,
    Copy,
    Paste,
    Delete,
    SelectAll,
    Emoji,
}

struct TextViewPopupTask {
    context: MainContext,
    task: TaskId,
}

impl Drop for TextViewPopupTask {
    fn drop(&mut self) {
        self.context.cancel(self.task);
    }
}

/// Resolves to the shown popup once clipboard targets arrive; a newer request cancels it.
pub type TextViewPopupFuture =
    Pin<Box<dyn Future<Output = Result<Rc<TextViewPopup>, TextViewError>>>>;

/// The chooser that insert-emoji presents. GTK3 creates a private chooser popover relative to
/// the view; here root identifies it for the ancestor check and present pops it up.
#[derive(Clone)]
pub struct TextViewEmojiChooser {
    pub root: WidgetState,
    pub present: Rc<dyn Fn(&TextViewEmojiRequest) -> Result<(), TextViewError>>,
}

/// One presentation, pointing at the insertion cursor in widget coordinates; pick is the
/// chooser's emoji-picked handler and inserts the emoji at the cursor.
pub struct TextViewEmojiRequest {
    pub view: WeakTextView,
    pub pointing_to: GdkRectangle,
}

impl TextViewEmojiRequest {
    pub fn pick(&self, text: &str) -> Result<(), TextViewError> {
        if text.contains('\0') {
            return Err(TextViewError::InvalidValue);
        }
        let view = self.view.upgrade().ok_or(TextViewError::StaleOperation)?;
        view.get_buffer().insert_at_cursor(text).map_err(source)?;
        Ok(())
    }
}

impl TextView {
    pub fn set_emoji_chooser(&self, chooser: Option<TextViewEmojiChooser>) {
        drop(self.0.emoji_chooser.replace(chooser));
    }

    pub fn emoji_chooser(&self) -> Option<TextViewEmojiChooser> {
        self.0.emoji_chooser.borrow().clone()
    }

    /// Presents the chooser at the insertion cursor unless the view lies inside the chooser.
    pub fn insert_emoji_default(&self) -> Result<(), TextViewError> {
        let chooser = self
            .emoji_chooser()
            .ok_or_else(|| TextViewError::Source("emoji chooser is not configured".to_owned()))?;
        if self.widget().is_ancestor(&chooser.root)? {
            return Ok(());
        }
        let buffer = self.get_buffer();
        let insert = buffer.iter_at_mark(buffer.insert_mark()).map_err(source)?;
        let mut pointing_to = self.get_iter_location(insert)?;
        (pointing_to.x, pointing_to.y) =
            self.buffer_to_window_coords(TextViewWindowType::Widget, pointing_to.x, pointing_to.y)?;
        (chooser.present)(&TextViewEmojiRequest {
            view: self.downgrade(),
            pointing_to,
        })
    }
}

impl TextView {
    pub fn get_populate_all(&self) -> bool {
        self.0.state.borrow().populate_all
    }

    pub fn set_populate_all(&self, value: bool) -> Result<(), TextViewError> {
        self.ensure_live()?;
        if replace_if_changed(&mut self.0.state.borrow_mut().populate_all, value) {
            self.notify("populate-all");
        }
        Ok(())
    }

    pub fn active_popup(&self) -> Option<Rc<TextViewPopup>> {
        self.0.popup.borrow().clone()
    }

    pub fn connect_populate_popup(
        &self,
        callback: impl Fn(&TextViewPopupRequest) + 'static,
    ) -> HandlerId {
        self.0.populate_popup.connect(false, callback)
    }

    pub fn connect_populate_popup_after(
        &self,
        callback: impl Fn(&TextViewPopupRequest) + 'static,
    ) -> HandlerId {
        self.0.populate_popup.connect(true, callback)
    }

    pub fn disconnect_populate_popup(&self, handler: HandlerId) -> bool {
        self.0.populate_popup.disconnect(handler)
    }

    pub fn cancel_popup_request(&self) {
        let retired = self.0.popup_cancel.replace(Rc::new(Cell::new(false)));
        retired.set(true);
        drop(self.0.popup_task.borrow_mut().take());
    }

    pub fn request_popup(
        &self,
        kind: TextViewPopupKind,
    ) -> Result<TextViewPopupFuture, TextViewError> {
        self.widget().ensure_live()?;
        self.cancel_popup_request();
        let cancelled = self.0.popup_cancel.borrow().clone();
        let clipboard = self
            .clipboard_services()
            .map(|services| services.clipboard)
            .ok_or_else(|| {
                TextViewError::Source("popup clipboard services are not configured".to_owned())
            })?;
        let weak = self.downgrade();
        Ok(Box::pin(async move {
            // GTK builds the menu from an empty reply when no owner answers (paste insensitive).
            let targets = match clipboard.request_targets().await {
                Err(
                    crate::clipboard::ClipboardError::Unavailable
                    | crate::clipboard::ClipboardError::Timeout,
                ) => Vec::new(),
                targets => targets.map_err(source)?,
            };
            let view = weak
                .upgrade()
                .filter(|_| !cancelled.get())
                .ok_or(TextViewError::StaleOperation)?;
            let contains_text =
                crate::selection_data::targets_include_text(&targets, None).map_err(source)?;
            view.build_popup(kind, contains_text)
        }))
    }

    pub fn schedule_popup(&self, kind: TextViewPopupKind) -> Result<(), TextViewError> {
        let future = self.request_popup(kind)?;
        let cancelled = self.0.popup_cancel.borrow().clone();
        let context = self
            .clipboard_services()
            .map(|services| services.context)
            .ok_or(TextViewError::StaleOperation)?;
        let weak = self.downgrade();
        let task = context.spawn_local(async move {
            let result = future.await;
            if let (Some(view), false) = (weak.upgrade(), cancelled.get()) {
                view.record(result.map(drop));
            }
        });
        *self.0.popup_task.borrow_mut() = Some(TextViewPopupTask { context, task });
        Ok(())
    }

    fn activate_popup_action(&self, action: PopupAction) -> Result<(), TextViewError> {
        if let Some(popup) = self.active_popup() {
            popup.close()?;
        }
        match action {
            PopupAction::Cut => self.emit_action(TextViewAction::CutClipboard, false),
            PopupAction::Copy => self.emit_action(TextViewAction::CopyClipboard, false),
            PopupAction::Paste => self.emit_action(TextViewAction::PasteClipboard, false),
            PopupAction::Emoji => self.emit_action(TextViewAction::InsertEmoji, false),
            PopupAction::SelectAll => self.emit_action(TextViewAction::SelectAll, true),
            PopupAction::Delete => {
                self.get_buffer()
                    .delete_selection(true, self.get_editable())
                    .map_err(source)?;
                Ok(())
            }
        }
    }

    fn build_popup(
        &self,
        kind: TextViewPopupKind,
        clipboard_text: bool,
    ) -> Result<Rc<TextViewPopup>, TextViewError> {
        let buffer = self.get_buffer();
        let image = buffer.snapshot();
        let editable = self.get_editable();
        let selection = image.selection_bounds();
        let insert = image.iter_at_mark(image.insert_mark()).map_err(source)?;
        let can_insert = buffer.can_insert(insert, editable).map_err(source)?;
        let mut editable_selection = false;
        if !selection.is_empty() {
            let boundaries = std::iter::once(selection.start).chain(
                image
                    .tag_intervals()
                    .iter()
                    .flat_map(|interval| [interval.range.start, interval.range.end]),
            );
            for offset in boundaries {
                if selection.start <= offset
                    && offset < selection.end
                    && image
                        .editable(
                            image.iter_at_offset(offset as i64).map_err(source)?,
                            editable,
                        )
                        .map_err(source)?
                {
                    editable_selection = true;
                    break;
                }
            }
        }
        if kind == TextViewPopupKind::Touch && !editable && selection.is_empty() {
            return Err(TextViewError::Source(
                "no touch selection actions are available".to_owned(),
            ));
        }
        let mut items = Vec::new();
        if kind == TextViewPopupKind::Menu {
            items.extend([
                (PopupAction::Cut, "Cu_t", editable_selection),
                (PopupAction::Copy, "_Copy", !selection.is_empty()),
                (PopupAction::Paste, "_Paste", can_insert && clipboard_text),
                (PopupAction::Delete, "_Delete", editable_selection),
                (
                    PopupAction::SelectAll,
                    "Select _All",
                    image.character_count() != 0,
                ),
            ]);
            if !self.get_input_hints().contains(EntryInputHints::NO_EMOJI) {
                items.push((PopupAction::Emoji, "Insert _Emoji", can_insert));
            }
        } else {
            items.push((
                PopupAction::SelectAll,
                "Select all",
                selection.start != 0 || selection.end != image.character_count(),
            ));
            if editable_selection {
                items.push((PopupAction::Cut, "Cut", true));
            }
            if !selection.is_empty() {
                items.push((PopupAction::Copy, "Copy", true));
            }
            if can_insert {
                items.push((PopupAction::Paste, "Paste", clipboard_text));
            }
        }
        let activate = |action| {
            let weak = self.downgrade();
            move || {
                if let Some(view) = weak.upgrade() {
                    view.record(view.activate_popup_action(action));
                }
            }
        };
        let popup = if kind == TextViewPopupKind::Menu {
            let menu =
                crate::menu::Menu::new(&crate::menu::MenuEnvironment::default()).map_err(source)?;
            for (action, label, sensitive) in items {
                if matches!(action, PopupAction::SelectAll) {
                    let separator = crate::menu::MenuItem::new().map_err(source)?;
                    separator.widget().show()?;
                    menu.shell().append(&separator).map_err(source)?;
                }
                let item = crate::menu::MenuItem::new_with_mnemonic(label).map_err(source)?;
                item.widget().set_sensitive(sensitive)?;
                let activate = activate(action);
                item.connect_activate(move |_| activate());
                item.widget().show()?;
                menu.shell().append(&item).map_err(source)?;
            }
            menu.attach_to_widget(&self.widget(), None)
                .map_err(source)?;
            TextViewPopup {
                kind,
                container: TextViewPopupContainer::Menu(menu),
                popover: None,
            }
        } else {
            use crate::box_layout::BoxOrientation;
            let container = crate::widget_box::WidgetBox::new(
                BoxOrientation::Vertical,
                TEXT_VIEW_POPUP_SPACING,
            );
            let toolbar = crate::widget_box::WidgetBox::new(
                BoxOrientation::Horizontal,
                TEXT_VIEW_POPUP_SPACING,
            );
            for (action, label, sensitive) in items {
                let button = crate::widget::Button::new(label);
                button.widget().set_sensitive(sensitive)?;
                button.set_focus_on_click(false)?;
                let activate = activate(action);
                button.connect_clicked(move |_| activate())?;
                button.widget().show()?;
                toolbar
                    .pack_start(OwnedWidget::new(button), false, true, 0)
                    .map_err(source)?;
            }
            for set in [
                WidgetState::set_margin_start,
                WidgetState::set_margin_end,
                WidgetState::set_margin_top,
                WidgetState::set_margin_bottom,
            ] {
                set(&container.widget(), TEXT_VIEW_POPUP_MARGIN).map_err(source)?;
            }
            toolbar.widget().show()?;
            container
                .pack_start(OwnedWidget::new(toolbar), false, true, 0)
                .map_err(source)?;
            container.widget().show()?;
            let popover = crate::popover::Popover::new(Some(&self.widget())).map_err(source)?;
            popover.set_modal(false).map_err(source)?;
            popover
                .set_position(crate::popover::PopoverPosition::Bottom)
                .map_err(source)?;
            popover
                .set_child(Some(&OwnedWidget::new(container.clone())))
                .map_err(source)?;
            TextViewPopup {
                kind,
                container: TextViewPopupContainer::Box(container),
                popover: Some(popover),
            }
        };
        let popup = Rc::new(popup);
        if let Some(retired) = self.0.popup.replace(Some(popup.clone())) {
            retired.widget().destroy();
        }
        let shown = self.present_popup(&popup);
        if shown.is_err() {
            let active = self.0.popup.borrow().clone();
            if active.is_some_and(|active| Rc::ptr_eq(&active, &popup)) {
                drop(self.0.popup.take());
            }
            popup.widget().destroy();
        }
        shown.map(|()| popup)
    }

    // Emits populate-popup for menus (and touch popups with populate-all), then shows the popup.
    fn present_popup(&self, popup: &Rc<TextViewPopup>) -> Result<(), TextViewError> {
        if popup.kind == TextViewPopupKind::Menu || self.get_populate_all() {
            let stopped = Rc::new(Cell::new(false));
            let request = TextViewPopupRequest {
                view: self.clone(),
                popup: popup.clone(),
                stopped: stopped.clone(),
            };
            let class = self.0.class.clone();
            self.0
                .populate_popup
                .run_with(&request, stopped, || class.populate_popup_content(&request))?;
        }
        if popup.kind == TextViewPopupKind::Touch {
            self.position_touch_popup(popup)?;
        }
        popup.show()
    }

    fn position_touch_popup(&self, popup: &TextViewPopup) -> Result<(), TextViewError> {
        let layout = self.current_navigation_layout()?;
        let image = layout.buffer.snapshot();
        let selection = image.selection_bounds();
        let insert = image.iter_at_mark(image.insert_mark()).map_err(source)?;
        let mut rectangle = layout.iter_rectangle(insert)?;
        if rectangle[2] < 0.0 {
            rectangle = [
                rectangle[0] + rectangle[2],
                rectangle[1],
                -rectangle[2],
                rectangle[3],
            ];
        }
        if !selection.is_empty() {
            let mut selected = layout.clusters.iter().filter(|cluster| {
                cluster.source.start < selection.end && selection.start < cluster.source.end
            });
            if let Some(first) = selected.next() {
                let mut edges = [
                    first.x,
                    first.y,
                    first.x + first.width,
                    first.y + first.height,
                ];
                for cluster in selected {
                    edges[0] = edges[0].min(cluster.x);
                    edges[1] = edges[1].min(cluster.y);
                    edges[2] = edges[2].max(cluster.x + cluster.width);
                    edges[3] = edges[3].max(cluster.y + cluster.height);
                }
                rectangle = [edges[0], edges[1], edges[2] - edges[0], edges[3] - edges[1]];
            }
        }
        let padding = TEXT_VIEW_POPUP_ANCHOR_PADDING;
        let (dx, dy) = self.buffer_to_window_coords(TextViewWindowType::Widget, 0, 0)?;
        let rectangle = text_view_integer_rectangle([
            rectangle[0] + f64::from(dx) - padding,
            rectangle[1] + f64::from(dy) - padding,
            rectangle[2] + padding * 2.0,
            rectangle[3] + padding * 2.0,
        ])?;
        popup
            .popover
            .as_ref()
            .ok_or(TextViewError::InvalidValue)?
            .set_pointing_to(Some(rectangle))
            .map_err(source)
    }
}

impl TextView {
    fn cursor_outside(&self, top: i32, height: u32) -> bool {
        if !self.0.viewport_only.get() {
            return false;
        }
        let Ok(layout) = self.layout_snapshot() else {
            return false;
        };
        let Ok(index) = layout.display_line_index(layout.buffer.cursor_position()) else {
            return false;
        };
        let line = &layout.lines[index];
        let top = f64::from(top);
        line.y + line.height <= top || line.y >= top + f64::from(height)
    }

    fn blink_callback(&self) -> impl Fn(crate::cursor_blink::CursorBlinkSnapshot) + 'static {
        let weak = self.downgrade();
        move |snapshot| {
            let Some(view) = weak.upgrade().filter(|view| !view.widget().is_destroyed()) else {
                return;
            };
            view.record((|| {
                view.0.cursor.widget().set_visible(snapshot.visible)?;
                if view.cursor_outside(
                    view.scroll_origin().1,
                    view.0.text_window_size.get().1.max(0) as u32,
                ) {
                    return Ok(());
                }
                view.queue_rows_draw()
            })());
        }
    }

    pub fn set_cursor_blink_main_loop(
        &self,
        main_loop: Option<crate::context::MainLoop>,
    ) -> Result<(), TextViewError> {
        self.widget().ensure_live()?;
        drop(self.0.blink.take());
        self.0.blink_explicit.set(main_loop.is_some());
        if let Some(main_loop) = main_loop {
            let blink = crate::cursor_blink::CursorBlink::new(main_loop, self.blink_callback());
            *self.0.blink.borrow_mut() = Some(blink);
        }
        self.refresh_cursor_blink()
    }

    /// Binds the caret blink to an event runtime's timers unless an explicit MainLoop is set.
    pub(crate) fn bind_cursor_blink_service(
        &self,
        service: crate::context::WeakRuntimeTimingService,
    ) -> Result<(), TextViewError> {
        if self.0.blink_explicit.get() {
            return Ok(());
        }
        let same = self
            .0
            .blink
            .borrow()
            .as_ref()
            .is_some_and(|blink| blink.timing_service().same_service(&service));
        if !same {
            drop(self.0.blink.take());
            let blink =
                crate::cursor_blink::CursorBlink::with_service(service, self.blink_callback());
            *self.0.blink.borrow_mut() = Some(blink);
        }
        self.refresh_cursor_blink()
    }

    fn cursor_policy(
        &self,
    ) -> Result<(crate::cursor_blink::CursorBlinkPolicy, bool), TextViewError> {
        use crate::settings::SettingValue;
        let settings = self.widget().bound_settings()?;
        let setting = |name| {
            settings
                .as_ref()
                .map(|settings| settings.get(name))
                .transpose()
                .map_err(source)
        };
        let boolean = |name, default| match setting(name)? {
            Some(SettingValue::Boolean(value)) => Ok(value),
            None => Ok(default),
            _ => Err(TextViewError::InvalidValue),
        };
        let integer = |name, default| match setting(name)? {
            Some(SettingValue::Integer(value)) => {
                u64::try_from(value).map_err(|_| TextViewError::InvalidValue)
            }
            None => Ok(default),
            _ => Err(TextViewError::InvalidValue),
        };
        Ok((
            crate::cursor_blink::CursorBlinkPolicy {
                enabled: boolean("gtk-cursor-blink", true)?,
                cycle_milliseconds: integer(
                    "gtk-cursor-blink-time",
                    crate::cursor_blink::DEFAULT_CURSOR_BLINK_TIME_MS,
                )?,
                timeout_seconds: integer(
                    "gtk-cursor-blink-timeout",
                    crate::cursor_blink::DEFAULT_CURSOR_BLINK_TIMEOUT_SECONDS,
                )?,
            },
            boolean("gtk-keynav-use-caret", false)?,
        ))
    }

    fn refresh_cursor_blink(&self) -> Result<(), TextViewError> {
        self.widget().ensure_live()?;
        let (policy, caret) = self.cursor_policy()?;
        let gate = match self.bound_buffer() {
            Some(buffer) => {
                let image = buffer.snapshot();
                let insert = image.iter_at_mark(image.insert_mark()).map_err(source)?;
                crate::cursor_blink::CursorBlinkGate {
                    visible: self.insertion_cursor_requested(&image, caret),
                    editable: self.get_editable()
                        && image
                            .editable(insert, self.get_editable())
                            .map_err(source)?,
                }
            }
            None => crate::cursor_blink::CursorBlinkGate {
                visible: false,
                editable: self.get_editable(),
            },
        };
        let blink = self.0.blink.borrow().clone();
        match blink {
            Some(blink) => blink.check(policy, gate).map_err(source),
            None => Ok(self.0.cursor.widget().set_visible(gate.visible)?),
        }
    }

    fn insertion_cursor_requested(
        &self,
        image: &crate::text_buffer::TextBufferSnapshot,
        caret: bool,
    ) -> bool {
        (caret || self.get_cursor_visible())
            && self.widget().has_focus()
            && image.selection_bounds().is_empty()
            && image
                .mark(image.insert_mark())
                .is_ok_and(|mark| mark.visible)
    }

    fn cursor_phase_visible(&self) -> bool {
        let Ok((_, caret)) = self.cursor_policy() else {
            return false;
        };
        let requested = self
            .0
            .state
            .borrow()
            .buffer
            .as_ref()
            .is_some_and(|binding| {
                self.insertion_cursor_requested(&binding.buffer.snapshot(), caret)
            });
        requested
            && self
                .0
                .blink
                .borrow()
                .as_ref()
                .is_none_or(|blink| blink.snapshot().visible)
    }

    pub fn cursor_blink_snapshot(&self) -> Option<crate::cursor_blink::CursorBlinkSnapshot> {
        self.0.blink.borrow().as_ref().map(|blink| blink.snapshot())
    }

    pub fn reset_cursor_blink(&self) -> Result<(), TextViewError> {
        self.refresh_cursor_blink()?;
        let blink = self.0.blink.borrow().clone();
        match blink {
            Some(blink) => blink.reset().map_err(source),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod zoom_tests {
    use super::*;
    use crate::accelerator::{ACCEL_ALT, ACCEL_CONTROL, ACCEL_SHIFT};

    #[test]
    fn zoom_is_local_even_for_read_only_views_of_a_shared_buffer() {
        let view = TextView::new().unwrap();
        let other = TextView::new().unwrap();
        let buffer = view.get_buffer();
        buffer.set_text("hello").unwrap();
        other.set_buffer(Some(buffer.clone())).unwrap();
        view.set_editable(false).unwrap();
        let key = |symbol, mods| view.key_pressed(symbol, mods).unwrap().unwrap();
        key(0x2b, ACCEL_CONTROL | ACCEL_SHIFT);
        key(0x3d, ACCEL_CONTROL);
        key(0xffab, ACCEL_CONTROL);
        assert_eq!(view.get_zoom(), 130);
        assert_eq!(view.base_attributes().font_scale, 1.3);
        assert_eq!(other.get_zoom(), 100);
        key(0x2d, ACCEL_CONTROL);
        key(0xffad, ACCEL_CONTROL);
        assert_eq!(view.get_zoom(), 110);
        key(0x30, ACCEL_CONTROL);
        assert_eq!(view.get_zoom(), 100);
        assert!(view.key_pressed(0x2b, 0).is_none());
        assert!(view.key_pressed(0x2d, ACCEL_CONTROL | ACCEL_ALT).is_none());
        view.set_zoom(400).unwrap();
        key(0x2b, ACCEL_CONTROL);
        assert_eq!(view.get_zoom(), 400);
        assert!(view.set_zoom(0).is_err());
        assert_eq!(buffer.text(), "hello");
    }
}
