//! Module: hex_toolkit.frame
//! Purpose: Own concrete frame content/label bodies and aspect/alignment policy.
//! Created: 2026-10-05
//! Architecture: Two exclusively parented OwnedWidget slots feed FrameLayout. Signals report
//! committed property kinds; the border CSS child drives real layout and drawing.
//! Native presentation, complete CSS painting and accessibility remain separate.
//! Source provenance: GTK 3.24.52 gtkframe.c and gtkaspectframe.c, GTK team,
//! LGPL-2.0-or-later, independently translated without retained C implementation.

use crate::frame_layout::{
    FrameAllocation, FrameBoxMetrics, FrameComputedChild, FrameInsets, FrameLayoutError,
    FrameMeasureError,
};
use crate::geometry::{GdkRectangle, PixelRect};
use crate::identity::OwnerId;
use crate::signal::{HandlerId, Signal};
use crate::widget::{
    Label, WidgetChange, WidgetClass, WidgetClassError, WidgetError, WidgetParentError, WidgetState,
};
use crate::widget_layout::{WidgetAxisSize, WidgetLayoutAxis, WidgetRequestMode};
use crate::widget_object::{OwnedWidget, WidgetObject};
use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::{Rc, Weak};

/// Fixed number of independently owned frame slots.
pub const FRAME_CHILD_SLOTS: usize = 2;
/// GTK's default vertical label alignment and aspect child alignment.
pub const FRAME_CENTER_ALIGNMENT: f32 = 0.5;
/// Smallest stored GTK aspect ratio, and minimum derived nonzero child ratio.
pub const MIN_FRAME_ASPECT_RATIO: f64 = 0.0001;
/// Largest stored GTK ratio, and width-only child fallback.
pub const MAX_FRAME_ASPECT_RATIO: f64 = 10_000.0;
/// GTK's initial explicit aspect ratio and empty child fallback.
pub const DEFAULT_FRAME_ASPECT_RATIO: f32 = 1.0;
const FRAME_BORDER_NODE: &str = "border";
const FRAME_FLAT_CLASS: &str = "flat";
const FRAME_BORDER_EDGES: u32 = 2;

type ComputeChildResult = Result<FrameComputedChild, FrameMeasureError>;

// The parent closure performs the real contextual child requests on demand.
// An override can replace geometry without first invoking the default queries.
pub trait FrameClass {
    fn compute_child_allocation(
        &self,
        _frame: &Frame,
        _bounds: PixelRect,
        parent: &mut dyn FnMut() -> ComputeChildResult,
    ) -> ComputeChildResult {
        parent()
    }
}

/// Semantic content/label slot, independent of visible geometry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameSlot {
    Content,
    Label,
}

impl FrameSlot {
    pub(crate) fn index(self) -> usize {
        match self {
            Self::Content => 0,
            Self::Label => 1,
        }
    }
}

/// Exact owner-specific nonreused child admission.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameChildId {
    owner: OwnerId,
    sequence: u64,
}

/// All non-None variants share border styling; None applies the border flat class.
pub use crate::widget_layout::FrameShadowType;

/// Finite f32 alignment, clamped to the unit interval. X is mirrored by direction;
/// Y places the label below the border at zero and above it at one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameLabelAlignment {
    x: f32,
    y: f32,
}

impl Default for FrameLabelAlignment {
    fn default() -> Self {
        Self {
            x: 0.0,
            y: FRAME_CENTER_ALIGNMENT,
        }
    }
}

impl FrameLabelAlignment {
    /// Reject nonfinite inputs, then clamp finite values exactly as GTK setters.
    pub fn new(x: f32, y: f32) -> Result<Self, FrameError> {
        if !x.is_finite() || !y.is_finite() {
            return Err(FrameError::NonfinitePolicy);
        }
        Ok(Self {
            x: x.clamp(0.0, 1.0),
            y: y.clamp(0.0, 1.0),
        })
    }

    pub const fn x(self) -> f32 {
        self.x
    }

    pub const fn y(self) -> f32 {
        self.y
    }
}

/// Validated source AspectFrame properties. Content alignment is not mirrored
/// for RTL in GTK's aspect helper, unlike Frame's label alignment.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AspectFramePolicy {
    x: f32,
    y: f32,
    ratio: f32,
    obey_child: bool,
}

impl Default for AspectFramePolicy {
    fn default() -> Self {
        Self {
            x: FRAME_CENTER_ALIGNMENT,
            y: FRAME_CENTER_ALIGNMENT,
            ratio: DEFAULT_FRAME_ASPECT_RATIO,
            obey_child: true,
        }
    }
}

impl AspectFramePolicy {
    /// Reject nonfinite inputs and clamp finite alignment/ratio to GTK's stored domain.
    /// Obey-child uses its minimum preferred-size ratio instead.
    pub fn new(x: f32, y: f32, ratio: f32, obey_child: bool) -> Result<Self, FrameError> {
        if !x.is_finite() || !y.is_finite() || !ratio.is_finite() {
            return Err(FrameError::NonfinitePolicy);
        }
        Ok(Self {
            x: x.clamp(0.0, 1.0),
            y: y.clamp(0.0, 1.0),
            ratio: ratio.clamp(MIN_FRAME_ASPECT_RATIO as f32, MAX_FRAME_ASPECT_RATIO as f32),
            obey_child,
        })
    }

    pub const fn x(self) -> f32 {
        self.x
    }

    pub const fn y(self) -> f32 {
        self.y
    }

    pub const fn ratio(self) -> f32 {
        self.ratio
    }

    pub const fn obey_child(self) -> bool {
        self.obey_child
    }
}

/// One admitted child body and its shared base state.
#[derive(Clone)]
pub struct FrameChildSnapshot {
    pub id: FrameChildId,
    pub slot: FrameSlot,
    pub object: OwnedWidget,
    pub widget: WidgetState,
}

/// Frame structure and properties; clones keep the admitted bodies alive.
#[derive(Clone)]
pub struct FrameSnapshot {
    /// Content then label slots, including locally hidden bodies.
    pub children: [Option<FrameChildSnapshot>; FRAME_CHILD_SLOTS],
    pub label_alignment: FrameLabelAlignment,
    /// Selects the border CSS node's flat class, with no invented thickness.
    pub shadow: FrameShadowType,
    pub aspect: Option<AspectFramePolicy>,
    /// Last committed source geometry; cleared by geometry-affecting changes.
    pub allocation: Option<FrameAllocation>,
}

/// Committed property or structure change delivered to changed observers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameChangeKind {
    SlotChanged(FrameSlot),
    LabelAlignment,
    Shadow,
    Aspect,
    Metrics,
    Class,
    Allocated,
    Destroyed,
}

/// Ownership, terminal, floating-domain or layout failures.
#[derive(Debug)]
pub enum FrameError {
    Widget(WidgetError),
    Parent(WidgetParentError),
    ForeignChild,
    /// Exact admission was removed or never issued, or the property name is unknown.
    MissingChild,
    /// Nonfinite policy values have no supported safe Rust source contract.
    NonfinitePolicy,
    NotAspectFrame,
    Layout(FrameLayoutError),
}

impl From<WidgetError> for FrameError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<WidgetParentError> for FrameError {
    fn from(error: WidgetParentError) -> Self {
        Self::Parent(error)
    }
}

impl From<FrameLayoutError> for FrameError {
    fn from(error: FrameLayoutError) -> Self {
        Self::Layout(error)
    }
}

impl fmt::Display for FrameError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "frame error: {self:?}")
    }
}

impl std::error::Error for FrameError {}

struct State {
    owner: OwnerId,
    next_child: u64,
    snapshot: FrameSnapshot,
    handlers: [Option<HandlerId>; FRAME_CHILD_SLOTS],
}

struct Inner {
    widget: WidgetState,
    state: RefCell<State>,
    changed: Signal<FrameChangeKind>,
    shadow_notify: Signal<FrameShadowType>,
    destroy_handler: Cell<Option<HandlerId>>,
    metrics: Cell<Option<FrameBoxMetrics>>,
    class_error: RefCell<Option<String>>,
    class: RefCell<Option<Rc<dyn FrameClass>>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(handler) = self.destroy_handler.take() {
            self.widget.disconnect_changed(handler);
        }
        let state = self.state.get_mut();
        for (child, handler) in state.snapshot.children.iter().zip(&mut state.handlers) {
            if let Some(child) = child {
                if let Some(handler) = handler.take() {
                    child.widget.disconnect_changed(handler);
                }
                child.widget.release_container_parent(state.owner);
            }
        }
    }
}

/// Local two-slot owning widget. Explicit destruction destroys the children; last owner drop
/// only releases parent claims. Use weak handles in callbacks.
#[derive(Clone)]
pub struct Frame {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakFrame {
    inner: Weak<Inner>,
}

impl WeakFrame {
    pub fn upgrade(&self) -> Option<Frame> {
        self.inner.upgrade().map(|inner| Frame { inner })
    }
}

impl Default for Frame {
    fn default() -> Self {
        Self::empty(None)
    }
}

impl WidgetObject for Frame {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    /// GtkBin add: the content slot, refused while occupied.
    fn add_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildAdditionError> {
        if self.child(FrameSlot::Content).is_some() {
            return Err(crate::widget_object::WidgetChildAdditionError::Refused);
        }
        self.set_content(Some(child.clone()))
            .map_err(crate::widget_object::WidgetChildAdditionError::class)
    }

    /// gtk_frame_remove: the label widget or the content.
    fn remove_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildRemovalError> {
        let target = child.widget_state();
        let id = [FrameSlot::Content, FrameSlot::Label]
            .into_iter()
            .filter_map(|slot| self.child(slot))
            .find(|entry| entry.widget.shares_state_with(&target))
            .map(|entry| entry.id)
            .ok_or(crate::widget_object::WidgetChildRemovalError::NotChild)?;
        self.remove(id)
            .map_err(crate::widget_object::WidgetChildRemovalError::class)
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        let state = self.inner.state.borrow();
        Ok(state
            .snapshot
            .children
            .iter()
            .flatten()
            .map(|child| child.object.clone())
            .collect())
    }
}

impl Frame {
    fn empty(aspect: Option<AspectFramePolicy>) -> Self {
        let name = if aspect.is_some() {
            "GtkAspectFrame"
        } else {
            "GtkFrame"
        };
        let frame = Self {
            inner: Rc::new_cyclic(|weak| Inner {
                widget: WidgetState::with_builtin_class(
                    Rc::new(FrameWidgetClass(weak.clone())),
                    name,
                    "frame",
                ),
                state: RefCell::new(State {
                    owner: OwnerId::new(),
                    next_child: 0,
                    handlers: [None; FRAME_CHILD_SLOTS],
                    snapshot: FrameSnapshot {
                        children: [None, None],
                        label_alignment: FrameLabelAlignment::default(),
                        shadow: FrameShadowType::default(),
                        aspect,
                        allocation: None,
                    },
                }),
                changed: Signal::new(),
                shadow_notify: Signal::new(),
                destroy_handler: Cell::new(None),
                metrics: Cell::new(None),
                class_error: RefCell::new(None),
                class: RefCell::new(None),
            }),
        };
        let body_source = frame.downgrade();
        frame
            .widget()
            .set_owned_body_capture(move || body_source.upgrade().map(OwnedWidget::new))
            .expect("fresh concrete body capture");
        let weak = frame.downgrade();
        let handler = frame
            .inner
            .widget
            .connect_changed(move |change| {
                if matches!(change, WidgetChange::Destroyed) {
                    if let Some(frame) = weak.upgrade() {
                        frame.destroy_children();
                    }
                }
            })
            .expect("new frame state is live");
        frame.inner.destroy_handler.set(Some(handler));
        frame
    }

    /// Create a hidden/sensitive Frame; Some text creates a visible owned Label.
    pub fn new(label: Option<&str>) -> Result<Self, FrameError> {
        let frame = Self::default();
        if let Some(label) = label {
            frame.set_label(Some(label))?;
        }
        Ok(frame)
    }

    pub fn widget(&self) -> WidgetState {
        self.inner.widget.clone()
    }

    pub fn downgrade(&self) -> WeakFrame {
        WeakFrame {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn snapshot(&self) -> FrameSnapshot {
        self.inner.state.borrow().snapshot.clone()
    }

    /// Read either concrete slot, including locally hidden children.
    pub fn child(&self, slot: FrameSlot) -> Option<FrameChildSnapshot> {
        self.inner.state.borrow().snapshot.children[slot.index()].clone()
    }

    /// Read live Label text by concrete type, or None for another label body.
    pub fn label(&self) -> Option<String> {
        self.child(FrameSlot::Label)?
            .object
            .downcast_ref::<Label>()
            .map(Label::text)
    }

    pub fn get_label_widget(&self) -> Option<OwnedWidget> {
        self.child(FrameSlot::Label).map(|child| child.object)
    }

    pub fn label_alignment(&self) -> FrameLabelAlignment {
        self.inner.state.borrow().snapshot.label_alignment
    }

    pub fn shadow_type(&self) -> FrameShadowType {
        self.inner.state.borrow().snapshot.shadow
    }

    pub fn aspect_policy(&self) -> Option<AspectFramePolicy> {
        self.inner.state.borrow().snapshot.aspect
    }

    fn live(&self) -> Result<(), FrameError> {
        if self.inner.widget.is_destroyed() {
            Err(WidgetError::Destroyed.into())
        } else {
            Ok(())
        }
    }

    /// Replaces a concrete slot: new bodies must be live, unparented and cycle-safe. The
    /// old body detaches before callbacks and is not destroyed. Same state is a no-op.
    pub fn set_child(
        &self,
        slot: FrameSlot,
        object: Option<OwnedWidget>,
    ) -> Result<(), FrameError> {
        self.live()?;
        let widget = object.as_ref().map(OwnedWidget::widget_state);
        let old = self.child(slot);
        if match (&old, &widget) {
            (None, None) => true,
            (Some(old), Some(widget)) => old.widget.shares_state_with(widget),
            _ => false,
        } {
            return Ok(());
        }
        let mut transitions = Vec::with_capacity(FRAME_CHILD_SLOTS);
        if let Some(old) = old.as_ref().filter(|child| !child.widget.is_destroyed()) {
            transitions.push(old.widget.prepare_parent_transition(None)?);
        }
        if let Some(widget) = &widget {
            transitions.push(widget.prepare_parent_transition(Some(&self.widget()))?);
        }
        let replacement = match (object, widget) {
            (Some(object), Some(widget)) => Some(self.adopt(slot, object, widget)?),
            _ => None,
        };
        let resize = old.as_ref().is_some_and(|child| child.widget.is_visible())
            || replacement
                .as_ref()
                .is_some_and(|(child, _)| child.widget.is_visible());
        let handler = replacement.as_ref().map(|(_, handler)| *handler);
        let replacement = replacement.map(|(child, _)| child);
        let old_handler = {
            let mut state = self.inner.state.borrow_mut();
            let index = slot.index();
            if let Some(old) = &old {
                old.widget.release_container_parent(state.owner);
            }
            state.snapshot.children[index] = replacement;
            state.snapshot.allocation = None;
            std::mem::replace(&mut state.handlers[index], handler)
        };
        if let (Some(old), Some(handler)) = (&old, old_handler) {
            old.widget.disconnect_changed(handler);
        }
        self.publish_slot_change(slot, transitions, resize)
    }

    fn adopt(
        &self,
        slot: FrameSlot,
        object: OwnedWidget,
        widget: WidgetState,
    ) -> Result<(FrameChildSnapshot, HandlerId), FrameError> {
        let id = {
            let mut state = self.inner.state.borrow_mut();
            state.next_child += 1;
            FrameChildId {
                owner: state.owner,
                sequence: state.next_child,
            }
        };
        widget.claim_container_parent(id.owner, &self.inner.widget)?;
        let weak = self.downgrade();
        let handler = widget.connect_changed(move |change| {
            if matches!(change, WidgetChange::Destroyed) {
                if let Some(frame) = weak.upgrade() {
                    let _ = frame.remove_inner(id, true);
                }
            }
        });
        match handler {
            Ok(handler) => Ok((
                FrameChildSnapshot {
                    id,
                    slot,
                    object,
                    widget,
                },
                handler,
            )),
            Err(error) => {
                widget.release_container_parent(id.owner);
                Err(error.into())
            }
        }
    }

    /// Replace ordinary content without losing concrete Rust body ownership.
    pub fn set_content(&self, object: Option<OwnedWidget>) -> Result<(), FrameError> {
        self.set_child(FrameSlot::Content, object)
    }

    /// Replace the title body, requiring exclusive live unparented admission.
    pub fn set_label_widget(&self, object: Option<OwnedWidget>) -> Result<(), FrameError> {
        self.set_child(FrameSlot::Label, object)
    }

    /// Always create a new visible Label for Some text, matching GTK replacement
    /// rather than mutating the old title. None removes the current title body.
    pub fn set_label(&self, text: Option<&str>) -> Result<(), FrameError> {
        self.live()?;
        let object = match text {
            Some(text) => {
                let label = Label::new(text);
                label.widget().set_visible(true)?;
                Some(OwnedWidget::new(label))
            }
            None => None,
        };
        self.set_label_widget(object)
    }

    /// Remove an exact admission. Its detached body stays owned by external handles;
    /// removal never destroys shared state.
    pub fn remove(&self, id: FrameChildId) -> Result<(), FrameError> {
        self.remove_inner(id, false)
    }

    fn remove_inner(&self, id: FrameChildId, destroyed: bool) -> Result<(), FrameError> {
        self.live()?;
        let (slot, child, handler) = {
            let state = self.inner.state.borrow();
            if id.owner != state.owner {
                return Err(FrameError::ForeignChild);
            }
            let slot = state
                .snapshot
                .children
                .iter()
                .flatten()
                .find(|child| child.id == id)
                .map(|child| child.slot)
                .ok_or(FrameError::MissingChild)?;
            (
                slot,
                state.snapshot.children[slot.index()].clone(),
                state.handlers[slot.index()],
            )
        };
        let child = child.ok_or(FrameError::MissingChild)?;
        let transition = if destroyed || child.widget.is_destroyed() {
            None
        } else {
            Some(child.widget.prepare_parent_transition(None)?)
        };
        {
            let mut state = self.inner.state.borrow_mut();
            child.widget.release_container_parent(state.owner);
            state.handlers[slot.index()] = None;
            state.snapshot.children[slot.index()] = None;
            state.snapshot.allocation = None;
        }
        if let Some(handler) = handler {
            child.widget.disconnect_changed(handler);
        }
        self.publish_slot_change(
            slot,
            transition.into_iter().collect(),
            child.widget.is_visible(),
        )
    }

    fn publish_slot_change(
        &self,
        slot: FrameSlot,
        transitions: Vec<crate::widget::WidgetParentTransition>,
        resize: bool,
    ) -> Result<(), FrameError> {
        for transition in transitions {
            transition.publish_now()?;
        }
        if resize && self.widget().is_visible() {
            self.widget().queue_resize()?;
        }
        self.inner.changed.emit(&FrameChangeKind::SlotChanged(slot));
        if slot == FrameSlot::Label {
            // gtk_frame_set_label_widget notifies both names inside one freeze.
            let _freeze = self.widget().freeze_notify();
            self.widget().notify_property("label-widget");
            self.widget().notify_property("label");
        }
        Ok(())
    }

    // Notifies each name whose flag is set inside one freeze, as GTK's multi-value setters.
    fn notify_changed(&self, names: &[(&'static str, bool)]) {
        let _freeze = self.widget().freeze_notify();
        for (name, changed) in names {
            if *changed {
                self.widget().notify_property(name);
            }
        }
    }

    /// Apply an edit; returns whether it changed state. Observers run before the resize.
    fn commit(
        &self,
        kind: FrameChangeKind,
        resize: bool,
        edit: impl FnOnce(&mut FrameSnapshot) -> bool,
    ) -> Result<(), FrameError> {
        self.live()?;
        let changed = edit(&mut self.inner.state.borrow_mut().snapshot);
        if changed {
            self.inner.changed.emit(&kind);
        }
        if resize {
            self.widget().queue_resize()?;
        }
        Ok(())
    }

    /// Clamp finite alignment and commit changed properties. GTK queues resize
    /// even for identical label alignment.
    pub fn set_label_alignment(&self, x: f32, y: f32) -> Result<(), FrameError> {
        let alignment = FrameLabelAlignment::new(x, y)?;
        let previous = self.label_alignment();
        self.commit(FrameChangeKind::LabelAlignment, true, |snapshot| {
            let changed = snapshot.label_alignment != alignment;
            if changed {
                snapshot.label_alignment = alignment;
                snapshot.allocation = None;
            }
            changed
        })?;
        self.notify_changed(&[
            ("label-xalign", previous.x() != alignment.x()),
            ("label-yalign", previous.y() != alignment.y()),
        ]);
        Ok(())
    }

    pub fn set_shadow_type(&self, shadow: FrameShadowType) -> Result<(), FrameError> {
        self.live()?;
        let previous = {
            let mut state = self.inner.state.borrow_mut();
            if state.snapshot.shadow == shadow {
                return Ok(());
            }
            state.snapshot.allocation = None;
            std::mem::replace(&mut state.snapshot.shadow, shadow)
        };
        if (previous == FrameShadowType::None) != (shadow == FrameShadowType::None) {
            self.widget().queue_resize()?;
            self.widget().queue_draw()?;
        }
        self.inner.changed.emit(&FrameChangeKind::Shadow);
        self.widget().notify_property("shadow-type");
        self.inner.shadow_notify.emit(&self.shadow_type());
        Ok(())
    }

    pub fn connect_shadow_notify(
        &self,
        callback: impl Fn(&FrameShadowType) + 'static,
    ) -> HandlerId {
        self.inner.shadow_notify.connect(callback)
    }

    pub fn disconnect_shadow_notify(&self, handler: HandlerId) -> bool {
        self.inner.shadow_notify.disconnect(handler)
    }

    fn set_aspect(&self, policy: AspectFramePolicy) -> Result<(), FrameError> {
        let Some(current) = self.aspect_policy() else {
            return Err(FrameError::NotAspectFrame);
        };
        let changed = current != policy;
        self.commit(FrameChangeKind::Aspect, changed, |snapshot| {
            if changed {
                snapshot.aspect = Some(policy);
                snapshot.allocation = None;
            }
            changed
        })?;
        self.notify_changed(&[
            ("xalign", current.x() != policy.x()),
            ("yalign", current.y() != policy.y()),
            ("ratio", current.ratio() != policy.ratio()),
            ("obey-child", current.obey_child() != policy.obey_child()),
        ]);
        Ok(())
    }

    /// Store complete geometry prepared by the frame layout.
    fn commit_allocation(&self, allocation: FrameAllocation) -> Result<(), FrameError> {
        self.commit(FrameChangeKind::Allocated, false, |snapshot| {
            let changed = snapshot.allocation.as_ref() != Some(&allocation);
            snapshot.allocation = Some(allocation);
            changed
        })
    }

    /// Register committed change observers; capture WeakFrame to avoid cycles.
    pub fn connect_changed(&self, callback: impl Fn(&FrameChangeKind) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.inner.changed.disconnect(handler)
    }

    fn destroy_children(&self) {
        let (children, handlers) = {
            let mut state = self.inner.state.borrow_mut();
            let children = std::mem::replace(&mut state.snapshot.children, [None, None]);
            let handlers = std::mem::replace(&mut state.handlers, [None; FRAME_CHILD_SLOTS]);
            for child in children.iter().flatten() {
                child.widget.release_container_parent(state.owner);
            }
            (children, handlers)
        };
        for (child, handler) in children.iter().zip(handlers) {
            if let (Some(child), Some(handler)) = (child, handler) {
                child.widget.disconnect_changed(handler);
            }
        }
        for child in children.iter().flatten() {
            child.widget.destroy();
        }
        self.inner.changed.emit(&FrameChangeKind::Destroyed);
    }
}

/// Aspect-preserving owner sharing Frame base state and slots, without a nested container.
#[derive(Clone)]
pub struct AspectFrame {
    frame: Frame,
}

#[derive(Clone)]
pub struct WeakAspectFrame {
    frame: WeakFrame,
}

impl WeakAspectFrame {
    pub fn upgrade(&self) -> Option<AspectFrame> {
        self.frame.upgrade().map(|frame| AspectFrame { frame })
    }
}

impl Default for AspectFrame {
    fn default() -> Self {
        Self {
            frame: Frame::empty(Some(AspectFramePolicy::default())),
        }
    }
}

impl WidgetObject for AspectFrame {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn add_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildAdditionError> {
        self.frame.add_child(child)
    }

    fn remove_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildRemovalError> {
        self.frame.remove_child(child)
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.frame.show_all_children()
    }
}

impl AspectFrame {
    /// Create an aspect owner with validated source policy and optional visible Label.
    pub fn new(label: Option<&str>, policy: AspectFramePolicy) -> Result<Self, FrameError> {
        let aspect = Self {
            frame: Frame::empty(Some(policy)),
        };
        if let Some(label) = label {
            aspect.frame.set_label(Some(label))?;
        }
        Ok(aspect)
    }

    pub fn frame(&self) -> Frame {
        self.frame.clone()
    }

    pub fn downgrade(&self) -> WeakAspectFrame {
        WeakAspectFrame {
            frame: self.frame.downgrade(),
        }
    }

    pub fn widget(&self) -> WidgetState {
        self.frame.widget()
    }

    pub fn policy(&self) -> AspectFramePolicy {
        self.frame
            .aspect_policy()
            .expect("aspect frame retains policy")
    }

    /// Clamp finite values and commit only actual aspect changes.
    pub fn set(&self, x: f32, y: f32, ratio: f32, obey_child: bool) -> Result<(), FrameError> {
        self.frame
            .set_aspect(AspectFramePolicy::new(x, y, ratio, obey_child)?)
    }

    pub fn get_property(&self, name: &str) -> Result<FramePropertyValue, FrameError> {
        let policy = self.policy();
        match name {
            "xalign" => Ok(FramePropertyValue::Fraction(policy.x())),
            "yalign" => Ok(FramePropertyValue::Fraction(policy.y())),
            "ratio" => Ok(FramePropertyValue::Fraction(policy.ratio())),
            "obey-child" => Ok(FramePropertyValue::Bool(policy.obey_child())),
            _ => self.frame.get_property(name),
        }
    }

    pub fn set_property(&self, name: &str, value: FramePropertyValue) -> Result<(), FrameError> {
        let policy = self.policy();
        let (x, y, ratio, obey) = (policy.x(), policy.y(), policy.ratio(), policy.obey_child());
        match (name, value) {
            ("xalign", FramePropertyValue::Fraction(x)) => self.set(x, y, ratio, obey),
            ("yalign", FramePropertyValue::Fraction(y)) => self.set(x, y, ratio, obey),
            ("ratio", FramePropertyValue::Fraction(ratio)) => self.set(x, y, ratio, obey),
            ("obey-child", FramePropertyValue::Bool(obey)) => self.set(x, y, ratio, obey),
            ("xalign" | "yalign" | "ratio" | "obey-child", _) => Err(FrameError::MissingChild),
            (_, value) => self.frame.set_property(name, value),
        }
    }
}

#[derive(Debug)]
pub enum FrameBorderError {
    Frame(FrameError),
    Style(crate::widget::WidgetStyleError),
    Context(crate::style_context::StyleContextError),
    Css(crate::css::CssError),
    Geometry(FrameLayoutError),
    MissingAllocation,
    LabelInkRequired,
    BackgroundImage(Box<dyn std::error::Error>),
}

impl fmt::Display for FrameBorderError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "frame border: {self:?}")
    }
}

impl std::error::Error for FrameBorderError {}

impl From<crate::geometry::GeometryError> for FrameBorderError {
    fn from(error: crate::geometry::GeometryError) -> Self {
        Self::Geometry(error.into())
    }
}

fn root_style(
    widget: &WidgetState,
) -> Result<crate::style_context::StyleCapture, FrameBorderError> {
    let context = widget
        .get_style_context()
        .map_err(FrameBorderError::Style)?;
    context.capture().map_err(FrameBorderError::Context)
}

impl Frame {
    /// Resolve the border CSS child under the frame's own provider scopes; the flat class
    /// follows a None shadow type.
    pub fn border_style(&self) -> Result<crate::css::CssComputedStyle, FrameBorderError> {
        self.live().map_err(FrameBorderError::Frame)?;
        let context = self
            .widget()
            .get_style_context()
            .map_err(FrameBorderError::Style)?;
        let classes: &[&str] = if self.shadow_type() == FrameShadowType::None {
            &[FRAME_FLAT_CLASS]
        } else {
            &[]
        };
        let style = context
            .capture()
            .and_then(|root| root.child(FRAME_BORDER_NODE, classes, context.get_state()))
            .map_err(FrameBorderError::Context)?;
        Ok(style.computed())
    }

    fn resolved_box_metrics(&self) -> Result<FrameBoxMetrics, FrameBorderError> {
        match self.inner.metrics.get() {
            Some(metrics) => Ok(metrics),
            None => frame_css_box_metrics(self.border_style()?),
        }
    }

    /// Draws the solid border with the source label-gap exclusion; a visible Label needs its
    /// measured ink rectangle from the layout service (no guessed metrics).
    pub fn draw_border(
        &self,
        context: &crate::widget::WidgetDrawContext,
        label_ink: Option<PixelRect>,
    ) -> Result<(), FrameBorderError> {
        let allocation = self
            .snapshot()
            .allocation
            .ok_or(FrameBorderError::MissingAllocation)?;
        let style = self.border_style()?;
        style
            .check_uniform_border_paint()
            .map_err(FrameBorderError::Css)?;
        let bounds = allocation
            .border_box
            .pixel_rect()
            .map_err(FrameBorderError::Geometry)?;
        let width = style
            .border_width
            .min(bounds.width() / FRAME_BORDER_EDGES)
            .min(bounds.height() / FRAME_BORDER_EDGES);
        let gap = match (allocation.label, self.child(FrameSlot::Label)) {
            (Some(label), Some(child)) => {
                let label_width = u32::try_from(label.width)
                    .map_err(|_| FrameBorderError::Geometry(FrameLayoutError::NegativeExtent))?;
                let label_height = u32::try_from(label.height)
                    .map_err(|_| FrameBorderError::Geometry(FrameLayoutError::NegativeExtent))?;
                let top = i64::from(self.widget().allocation().y);
                let (y, height) = if child.object.downcast_ref::<Label>().is_some() {
                    let ink = label_ink.ok_or(FrameBorderError::LabelInkRequired)?;
                    let offset = (i64::from(label_height) - i64::from(ink.height()))
                        / i64::from(FRAME_BORDER_EDGES);
                    (top + offset, ink.height())
                } else {
                    (top, label_height)
                };
                Some(PixelRect::new(i64::from(label.x), y, label_width, height)?)
            }
            _ => None,
        };
        let inner_height = bounds.height() - width * FRAME_BORDER_EDGES;
        let strips = [
            bounds,
            PixelRect::new(bounds.x(), bounds.y(), bounds.width(), width)?,
            PixelRect::new(
                bounds.x(),
                bounds.bottom() - i64::from(width),
                bounds.width(),
                width,
            )?,
            PixelRect::new(
                bounds.x(),
                bounds.y() + i64::from(width),
                width,
                inner_height,
            )?,
            PixelRect::new(
                bounds.right() - i64::from(width),
                bounds.y() + i64::from(width),
                width,
                inner_height,
            )?,
        ];
        for (index, strip) in strips.into_iter().enumerate() {
            let color = if index == 0 {
                style.background
            } else {
                style.border
            }
            .convert(crate::color::RgbProfile::Srgb)
            .color
            .to_pixel();
            for piece in frame_exclude_gap(strip, gap)? {
                context
                    .fill(piece, color)
                    .map_err(|error| FrameBorderError::Frame(error.into()))?;
                // CSS image layers paint over the background color, before the border.
                if index == 0 && style.background_image.is_some() {
                    let clip = crate::vector_render::VectorClipRect::from_rect(piece)
                        .map_err(|error| FrameBorderError::BackgroundImage(Box::new(error)))?;
                    let layers = style
                        .background_image_layers(crate::geometry::LogicalRect {
                            x: bounds.x() as f64,
                            y: bounds.y() as f64,
                            width: f64::from(bounds.width()),
                            height: f64::from(bounds.height()),
                        })
                        .map_err(|error| FrameBorderError::BackgroundImage(Box::new(error)))?;
                    let fills = crate::css_image::css_background_fills(layers, Some(clip))
                        .map_err(|error| FrameBorderError::BackgroundImage(Box::new(error)))?;
                    context
                        .paint_vector_paints(&fills)
                        .map_err(|error| FrameBorderError::BackgroundImage(Box::new(error)))?;
                }
            }
        }
        Ok(())
    }
}

fn frame_exclude_gap(
    rectangle: PixelRect,
    gap: Option<PixelRect>,
) -> Result<Vec<PixelRect>, FrameBorderError> {
    let Some(gap) = gap.and_then(|gap| rectangle.intersection(gap)) else {
        return Ok(vec![rectangle]);
    };
    let parts = [
        (
            rectangle.x(),
            rectangle.y(),
            rectangle.width(),
            (gap.y() - rectangle.y()) as u32,
        ),
        (
            rectangle.x(),
            gap.bottom(),
            rectangle.width(),
            (rectangle.bottom() - gap.bottom()) as u32,
        ),
        (
            rectangle.x(),
            gap.y(),
            (gap.x() - rectangle.x()) as u32,
            gap.height(),
        ),
        (
            gap.right(),
            gap.y(),
            (rectangle.right() - gap.right()) as u32,
            gap.height(),
        ),
    ];
    parts
        .into_iter()
        .filter(|(_, _, width, height)| *width != 0 && *height != 0)
        .map(|(x, y, width, height)| Ok(PixelRect::new(x, y, width, height)?))
        .collect()
}

fn frame_css_box_metrics(
    style: crate::css::CssComputedStyle,
) -> Result<FrameBoxMetrics, FrameBorderError> {
    let extent = |padding: u32, margin: i32| {
        i32::try_from(i64::from(style.border_width) + i64::from(padding) + i64::from(margin))
            .ok()
            .ok_or(FrameBorderError::Geometry(
                FrameLayoutError::ArithmeticOverflow,
            ))
    };
    Ok(FrameBoxMetrics {
        extents: FrameInsets {
            left: extent(style.padding.left, style.margin.left)?,
            right: extent(style.padding.right, style.margin.right)?,
            top: extent(style.padding.top, style.margin.top)?,
            bottom: extent(style.padding.bottom, style.margin.bottom)?,
        },
        minimum_width: style.minimum_width,
        minimum_height: style.minimum_height,
    })
}

fn axis_extent(metrics: &FrameBoxMetrics, axis: WidgetLayoutAxis) -> i64 {
    let extents = metrics.extents;
    match axis {
        WidgetLayoutAxis::Horizontal => i64::from(extents.left) + i64::from(extents.right),
        WidgetLayoutAxis::Vertical => i64::from(extents.top) + i64::from(extents.bottom),
    }
}

fn frame_provider_error(error: impl fmt::Display) -> FrameMeasureError {
    FrameMeasureError::ProviderRejected(error.to_string())
}

struct FrameWidgetClass(Weak<Inner>);

impl FrameWidgetClass {
    fn measure(&self, axis: WidgetLayoutAxis, for_size: i32) -> WidgetAxisSize {
        let Some(inner) = self.0.upgrade() else {
            return WidgetAxisSize {
                minimum: 0,
                natural: 0,
            };
        };
        let frame = Frame { inner };
        frame.measure_body(axis, for_size).unwrap_or_else(|error| {
            frame.inner.class_error.replace(Some(error.to_string()));
            WidgetAxisSize {
                minimum: -1,
                natural: -1,
            }
        })
    }
}

impl WidgetClass for FrameWidgetClass {
    fn can_draw_directly(&self) -> bool {
        true
    }

    fn map<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(widget.map_container_default())
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(widget.unmap_container_default())
    }

    fn draw_checked(&self, draw: &crate::widget::WidgetDraw) -> Result<bool, WidgetClassError> {
        self.draw(draw);
        crate::container::draw_container_children(draw)
    }

    fn draw(&self, draw: &crate::widget::WidgetDraw) -> bool {
        if let Some(inner) = self.0.upgrade() {
            let frame = Frame { inner };
            if let Err(error) = frame.draw_border(&draw.context, None) {
                frame.inner.class_error.replace(Some(error.to_string()));
            }
        }
        false
    }

    fn get_request_mode(&self, _widget: &WidgetState) -> WidgetRequestMode {
        WidgetRequestMode::HeightForWidth
    }

    fn get_preferred_width(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal, -1)
    }

    fn get_preferred_height(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical, -1)
    }

    fn get_preferred_width_for_height(&self, _widget: &WidgetState, height: i32) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal, height)
    }

    fn get_preferred_height_for_width(&self, _widget: &WidgetState, width: i32) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical, width)
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        rectangle: GdkRectangle,
        baseline: i32,
    ) -> Result<(), WidgetClassError> {
        let inner = self.0.upgrade().ok_or(WidgetClassError::StaleOperation)?;
        let frame = Frame { inner };
        widget.set_allocation(rectangle)?;
        if !widget.is_visible() {
            return widget.set_clip(GdkRectangle {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            });
        }
        frame
            .allocate_body(rectangle, baseline)
            .map(drop)
            .map_err(|error| {
                frame.inner.class_error.replace(Some(error.to_string()));
                WidgetClassError::InvalidRequest
            })
    }
}

#[derive(Clone)]
pub enum FramePropertyValue {
    Text(Option<String>),
    Widget(Option<OwnedWidget>),
    Fraction(f32),
    Shadow(FrameShadowType),
    Bool(bool),
}

impl Frame {
    pub fn get_property(&self, name: &str) -> Result<FramePropertyValue, FrameError> {
        match name {
            "label" => Ok(FramePropertyValue::Text(self.label())),
            "label-widget" => Ok(FramePropertyValue::Widget(self.get_label_widget())),
            "label-xalign" => Ok(FramePropertyValue::Fraction(self.label_alignment().x())),
            "label-yalign" => Ok(FramePropertyValue::Fraction(self.label_alignment().y())),
            "shadow-type" => Ok(FramePropertyValue::Shadow(self.shadow_type())),
            _ => Err(FrameError::MissingChild),
        }
    }

    pub fn set_property(&self, name: &str, value: FramePropertyValue) -> Result<(), FrameError> {
        let alignment = self.label_alignment();
        match (name, value) {
            ("label", FramePropertyValue::Text(text)) => self.set_label(text.as_deref()),
            ("label-widget", FramePropertyValue::Widget(widget)) => self.set_label_widget(widget),
            ("label-xalign", FramePropertyValue::Fraction(x)) => {
                self.set_label_alignment(x, alignment.y())
            }
            ("label-yalign", FramePropertyValue::Fraction(y)) => {
                self.set_label_alignment(alignment.x(), y)
            }
            ("shadow-type", FramePropertyValue::Shadow(shadow)) => self.set_shadow_type(shadow),
            _ => Err(FrameError::MissingChild),
        }
    }

    /// Override the CSS-resolved border box metrics.
    pub fn set_box_metrics(&self, metrics: FrameBoxMetrics) -> Result<(), FrameError> {
        crate::frame_layout::FrameLayout::new(
            self.label_alignment(),
            self.aspect_policy(),
            metrics,
            self.widget().direction(),
        )?;
        if self.inner.metrics.get() == Some(metrics) {
            return Ok(());
        }
        self.live()?;
        self.inner.metrics.set(Some(metrics));
        self.commit(FrameChangeKind::Metrics, true, |snapshot| {
            snapshot.allocation = None;
            true
        })
    }

    pub fn take_class_error(&self) -> Option<String> {
        self.inner.class_error.borrow_mut().take()
    }

    pub fn set_frame_class(&self, class: Option<Rc<dyn FrameClass>>) -> Result<(), FrameError> {
        self.live()?;
        let retired = self.inner.class.replace(class);
        drop(retired);
        self.commit(FrameChangeKind::Class, true, |snapshot| {
            snapshot.allocation = None;
            true
        })
    }

    pub(crate) fn dispatch_compute_child_allocation(
        &self,
        bounds: PixelRect,
        parent: &mut dyn FnMut() -> ComputeChildResult,
    ) -> ComputeChildResult {
        self.live()?;
        let class = self.inner.class.borrow().clone();
        match class {
            Some(class) => class.compute_child_allocation(self, bounds, parent),
            None => parent(),
        }
    }

    /// Visible frames return their root CSS box metrics; hidden frames request nothing.
    fn outer_metrics(&self) -> Result<Option<FrameBoxMetrics>, FrameMeasureError> {
        self.live()?;
        if !self.widget().is_visible() {
            return Ok(None);
        }
        let style = root_style(&self.widget()).map_err(frame_provider_error)?;
        frame_css_box_metrics(style.computed())
            .map(Some)
            .map_err(frame_provider_error)
    }

    fn content_bounds(
        metrics: Option<FrameBoxMetrics>,
        bounds: PixelRect,
    ) -> Result<PixelRect, FrameMeasureError> {
        let Some(metrics) = metrics else {
            return Ok(PixelRect::new(0, 0, 0, 0).map_err(FrameLayoutError::from)?);
        };
        let shrink = |extent: u32, axis| (i64::from(extent) - axis_extent(&metrics, axis)).max(0);
        let width = shrink(bounds.width(), WidgetLayoutAxis::Horizontal);
        let height = shrink(bounds.height(), WidgetLayoutAxis::Vertical);
        let rect = PixelRect::new(
            bounds.x() + i64::from(metrics.extents.left),
            bounds.y() + i64::from(metrics.extents.top),
            u32::try_from(width).map_err(|_| FrameLayoutError::ArithmeticOverflow)?,
            u32::try_from(height).map_err(|_| FrameLayoutError::ArithmeticOverflow)?,
        );
        Ok(rect.map_err(FrameLayoutError::from)?)
    }

    pub fn compute_child_allocation(&self, bounds: PixelRect) -> ComputeChildResult {
        let content = Self::content_bounds(self.outer_metrics()?, bounds)?;
        self.measurement_context()?
            .compute_child_allocation(content, &mut Self::measure_query)
    }

    fn measurement_context(
        &self,
    ) -> Result<crate::frame_layout::FrameMeasureContext, FrameMeasureError> {
        let snapshot = self.snapshot();
        let specs = snapshot
            .children
            .iter()
            .flatten()
            .map(|child| {
                let mode = child.widget.request_mode().map_err(frame_provider_error)?;
                Ok(crate::frame_layout::FrameChildMeasureSpec { id: child.id, mode })
            })
            .collect::<Result<Vec<_>, FrameMeasureError>>()?;
        crate::frame_layout::FrameMeasureContext::new(
            self,
            &specs,
            self.resolved_box_metrics().map_err(frame_provider_error)?,
            self.widget().direction(),
        )
    }

    fn measure_query(
        query: &crate::frame_layout::FrameMeasureQuery,
    ) -> Result<crate::layout::RequestedSize, FrameMeasureError> {
        let child = query
            .object
            .upgrade()
            .ok_or(FrameMeasureError::UnknownChild)?;
        let constraint = query.for_size.map_or(-1, |size| size as i32);
        let size = child
            .widget_state()
            .preferred_axis(query.axis, constraint)
            .map_err(frame_provider_error)?;
        crate::layout::RequestedSize::new(size.minimum as u32, size.natural as u32)
            .map_err(|error| FrameLayoutError::from(error).into())
    }

    pub fn measure_body(
        &self,
        axis: WidgetLayoutAxis,
        for_size: i32,
    ) -> Result<WidgetAxisSize, FrameMeasureError> {
        if for_size < -1 {
            return Err(FrameMeasureError::InvalidConstraint);
        }
        let Some(metrics) = self.outer_metrics()? else {
            return Ok(WidgetAxisSize {
                minimum: 0,
                natural: 0,
            });
        };
        let opposite = match axis {
            WidgetLayoutAxis::Horizontal => WidgetLayoutAxis::Vertical,
            WidgetLayoutAxis::Vertical => WidgetLayoutAxis::Horizontal,
        };
        let content_constraint = (for_size >= 0)
            .then(|| (i64::from(for_size) - axis_extent(&metrics, opposite)).max(0) as u32);
        let measured = self.measurement_context()?.measure(
            axis,
            content_constraint,
            &mut Self::measure_query,
        )?;
        let floor = match axis {
            WidgetLayoutAxis::Horizontal => metrics.minimum_width,
            WidgetLayoutAxis::Vertical => metrics.minimum_height,
        };
        let adjust = |value: u32| -> Result<i32, FrameMeasureError> {
            i32::try_from(i64::from(value.max(floor)) + axis_extent(&metrics, axis))
                .map_err(|_| FrameLayoutError::ArithmeticOverflow.into())
        };
        Ok(WidgetAxisSize {
            minimum: adjust(measured.minimum())?,
            natural: adjust(measured.natural())?,
        })
    }

    pub fn allocate_body(
        &self,
        rectangle: GdkRectangle,
        _baseline: i32,
    ) -> Result<FrameAllocation, FrameMeasureError> {
        let width = u32::try_from(rectangle.width);
        let height = u32::try_from(rectangle.height);
        let (Ok(width), Ok(height)) = (width, height) else {
            return Err(FrameMeasureError::InvalidConstraint);
        };
        let bounds = PixelRect::new(
            i64::from(rectangle.x),
            i64::from(rectangle.y),
            width,
            height,
        )
        .map_err(|_| FrameMeasureError::InvalidConstraint)?;
        let bounds = Self::content_bounds(self.outer_metrics()?, bounds)?;
        let children = self.snapshot().children;
        let allocation = self
            .measurement_context()?
            .allocate(bounds, &mut Self::measure_query)?;
        self.commit_allocation(allocation.clone())?;
        for slot in [FrameSlot::Label, FrameSlot::Content] {
            let geometry = match slot {
                FrameSlot::Content => allocation.content,
                FrameSlot::Label => allocation.label,
            };
            if let (Some(child), Some(geometry)) = (&children[slot.index()], geometry) {
                child
                    .widget
                    .size_allocate_with_baseline(
                        GdkRectangle {
                            x: geometry.x,
                            y: geometry.y,
                            width: geometry.width,
                            height: geometry.height,
                        },
                        crate::widget_layout::NO_WIDGET_BASELINE,
                    )
                    .map_err(frame_provider_error)?;
            }
        }
        Ok(allocation)
    }
}
