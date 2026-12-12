//! Module: hex_toolkit.radio_button
//! Purpose: Own weak radio groups and committed mutually exclusive selection.
//! Created: 2026-10-05
//! Architecture: CheckButton supplies state; groups own only weak members.
//! Membership changes precede group callbacks; active normalization follows them.
//! Radio clicks use the inherited Button signal and recursive peer dispatch.
//! Provenance: GTK3.24.52 gtkradiobutton.c, GTK team, LGPL-2.0-or-later;
//! source singleton defaults, group head admission, no fallback selection on
//! removal and singleton-boundary notifications inform this independent port.

use crate::check_button::{CheckButton, CheckButtonPresentation, CheckButtonSnapshot};
use crate::geometry::GdkRectangle;
use crate::identity::OwnerId;
use crate::signal::{HandlerId, Signal};
use crate::widget::{
    Button, ButtonClass, PropertyChange, WidgetChange, WidgetClass, WidgetClassError, WidgetDraw,
    WidgetError, WidgetFocusDirection, WidgetFocusRequest, WidgetState,
};
use crate::widget_layout::{WidgetAxisSize, WidgetLayoutDirection, WidgetRequestMode};
use crate::widget_object::WidgetObject;
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

const RADIO_NAVIGATION_MODIFIERS: u32 = crate::accelerator::ACCEL_SHIFT
    | crate::accelerator::ACCEL_CONTROL
    | crate::accelerator::ACCEL_ALT
    | crate::accelerator::ACCEL_MOD4
    | crate::accelerator::ACCEL_SUPER
    | crate::accelerator::ACCEL_HYPER
    | crate::accelerator::ACCEL_META;

/// Exact local concrete body identity; never reused by another radio.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RadioButtonId(OwnerId);

/// Exact group identity; splitting creates a new one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RadioGroupId(OwnerId);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RadioMemberSnapshot {
    pub id: RadioButtonId,
    pub active: bool,
}

/// Head-first group members. A group may have no selected member after its active member
/// leaves or is destroyed; selection never invents a fallback.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RadioGroupSnapshot {
    pub id: RadioGroupId,
    pub members: Vec<RadioMemberSnapshot>,
}

/// Why a group notification was delivered to this body.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RadioGroupChangeCause {
    /// This body joined another group or split into a fresh singleton.
    Membership,
    /// An old group became a singleton, or a new singleton gained a peer.
    SingletonBoundary,
    /// Explicit base destruction removed this body or left a surviving singleton.
    Destroyed,
}

/// Group-changed signal payload.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RadioGroupChange {
    pub cause: RadioGroupChangeCause,
    pub member: RadioButtonId,
    pub previous: Option<RadioGroupSnapshot>,
    /// Group after the change; None for a destroyed receiving body.
    pub current: Option<RadioGroupSnapshot>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RadioButtonError {
    Widget(WidgetError),
    GroupUnavailable,
}

impl From<WidgetError> for RadioButtonError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl std::fmt::Display for RadioButtonError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "radio operation rejected: {self:?}")
    }
}

impl std::error::Error for RadioButtonError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error),
            Self::GroupUnavailable => None,
        }
    }
}

fn widget_error(error: RadioButtonError) -> WidgetError {
    match error {
        RadioButtonError::Widget(error) => error,
        RadioButtonError::GroupUnavailable => WidgetError::HierarchyUnavailable,
    }
}

struct Group {
    id: RadioGroupId,
    members: RefCell<Vec<WeakRadioButton>>,
}

impl Group {
    fn new() -> Rc<Self> {
        Rc::new(Self {
            id: RadioGroupId(OwnerId::new()),
            members: RefCell::new(Vec::new()),
        })
    }

    // Clone the weak list first so upgrading/dropping bodies happens outside the group borrow.
    fn live_members(&self) -> Vec<RadioButton> {
        let weak = self.members.borrow().clone();
        weak.iter()
            .filter_map(WeakRadioButton::upgrade)
            .filter(|member| {
                !member.widget().is_destroyed()
                    && member
                        .inner
                        .group
                        .borrow()
                        .as_ref()
                        .is_some_and(|group| group.id == self.id)
            })
            .collect()
    }

    fn snapshot(&self, members: &[RadioButton]) -> RadioGroupSnapshot {
        RadioGroupSnapshot {
            id: self.id,
            members: members
                .iter()
                .map(|member| RadioMemberSnapshot {
                    id: member.id(),
                    active: member.is_active(),
                })
                .collect(),
        }
    }

    fn remove(&self, id: RadioButtonId) {
        self.members.borrow_mut().retain(|member| member.id != id);
    }
}

pub trait RadioButtonClass {
    fn group_changed(&self, _radio: &RadioButton, _change: &RadioGroupChange) {}
}

/// A nonowning group identity; members remain weak and current reads exclude
/// destroyed or expired bodies.
#[derive(Clone)]
pub struct RadioButtonGroup {
    group: Weak<Group>,
    id: RadioGroupId,
}

impl RadioButtonGroup {
    pub fn id(&self) -> RadioGroupId {
        self.id
    }

    pub fn members(&self) -> Result<Vec<WeakRadioButton>, RadioButtonError> {
        let group = self
            .group
            .upgrade()
            .ok_or(RadioButtonError::GroupUnavailable)?;
        Ok(group
            .live_members()
            .iter()
            .map(RadioButton::downgrade)
            .collect())
    }
}

struct Inner {
    accessible: RefCell<Option<RadioButtonAccessible>>,
    key_controller: RefCell<Option<crate::event_controller::EventControllerKey>>,
    class: RefCell<Option<Rc<dyn RadioButtonClass>>>,
    changed_after: Signal<RadioGroupChange>,
    id: RadioButtonId,
    check: CheckButton,
    group: RefCell<Option<Rc<Group>>>,
    changed: Signal<RadioGroupChange>,
    group_notify: Signal<RadioGroupChange>,
    base_handler: Cell<Option<HandlerId>>,
}

impl Drop for Inner {
    // Last-owner drop dispatches no callbacks; an active removal selects nobody.
    fn drop(&mut self) {
        if let Some(handler) = self.base_handler.take() {
            self.check.widget().disconnect_changed(handler);
        }
        if let Some(group) = self.group.get_mut().take() {
            group.remove(self.id);
        }
    }
}

/// Concrete Rust radio body with private check state; no public mutable toggle
/// bypass can violate the group's selection transaction. Clones share the body.
#[derive(Clone)]
pub struct RadioButton {
    inner: Rc<Inner>,
}

/// Nonowning member plus exact identity, including after its concrete owner drops.
#[derive(Clone)]
pub struct WeakRadioButton {
    inner: Weak<Inner>,
    id: RadioButtonId,
}

impl WeakRadioButton {
    pub fn id(&self) -> RadioButtonId {
        self.id
    }

    pub fn upgrade(&self) -> Option<RadioButton> {
        self.inner.upgrade().map(|inner| RadioButton { inner })
    }
}

impl WidgetObject for RadioButton {
    fn activation_signal(&self) -> Option<&'static str> {
        Some("activate")
    }

    fn emit_activation(&self) -> Option<crate::widget_object::WidgetActivationReceipt> {
        Some(crate::widget_object::WidgetActivationReceipt::new(
            self.button()
                .emit_action(crate::widget::ButtonAction::Activate),
        ))
    }

    fn connect_action_activation(
        &self,
        callback: crate::widget_object::WidgetActivationObserver,
    ) -> Result<
        Option<crate::widget_object::WidgetActivationConnection>,
        crate::widget_object::WidgetActivationError,
    > {
        crate::widget_object::WidgetActivationConnection::for_button(&self.button(), callback)
            .map(Some)
    }

    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<crate::widget_object::OwnedWidget>, WidgetError> {
        Ok(self.button().owned_image_children())
    }
}

const NAVIGATION_KEYS: [(&str, WidgetFocusDirection); 8] = [
    ("Left", WidgetFocusDirection::Left),
    ("KP_Left", WidgetFocusDirection::Left),
    ("Right", WidgetFocusDirection::Right),
    ("KP_Right", WidgetFocusDirection::Right),
    ("Up", WidgetFocusDirection::Up),
    ("KP_Up", WidgetFocusDirection::Up),
    ("Down", WidgetFocusDirection::Down),
    ("KP_Down", WidgetFocusDirection::Down),
];

impl RadioButton {
    /// Construct a hidden, sensitive, active singleton with a literal caption.
    pub fn new(label: impl Into<String>) -> Self {
        let group = Group::new();
        let class_radio = Rc::new(RefCell::new(None));
        let slot = class_radio.clone();
        let check = CheckButton::with_class_wrapper(label, move |parent| {
            Rc::new(RadioWidgetClass {
                parent,
                radio: slot,
            })
        });
        check
            .widget()
            .install_button_subtype_metadata(crate::widget::ButtonSubtype::Radio);
        check
            .button()
            .set_class(None)
            .expect("fresh radio composite click policy");
        check.commit_active(true).expect("fresh radio base is live");
        check
            .widget()
            .set_receives_default(false)
            .expect("fresh radio default policy");
        let radio = Self {
            inner: Rc::new(Inner {
                accessible: RefCell::new(None),
                key_controller: RefCell::new(None),
                class: RefCell::new(None),
                changed_after: Signal::new(),
                id: RadioButtonId(OwnerId::new()),
                check,
                group: RefCell::new(Some(group.clone())),
                changed: Signal::new(),
                group_notify: Signal::new(),
                base_handler: Cell::new(None),
            }),
        };
        let read = radio.downgrade();
        let write = radio.downgrade();
        radio
            .widget()
            .install_action_presentation(Some(Rc::new(
                crate::action::WidgetActionPresentation::toggle(
                    move || {
                        read.upgrade()
                            .map(|radio| radio.is_active())
                            .ok_or(crate::action::WidgetActionSyncError::Stale)
                    },
                    move |active| {
                        write
                            .upgrade()
                            .ok_or(crate::action::WidgetActionSyncError::Stale)?
                            .set_active(active)
                            .map_err(|error| {
                                crate::action::WidgetActionSyncError::Source(Some(Box::new(error)))
                            })
                    },
                ),
            )))
            .expect("fresh RadioButton action projection");
        *class_radio.borrow_mut() = Some(radio.downgrade());
        group.members.borrow_mut().push(radio.downgrade());
        radio
            .button()
            .set_class(Some(Rc::new(RadioClickClass {
                radio: radio.downgrade(),
            })))
            .expect("fresh radio click class");
        let weak = radio.downgrade();
        let handler = radio
            .widget()
            .connect_changed(move |change| {
                if matches!(change, WidgetChange::Destroyed) {
                    if let Some(radio) = weak.upgrade() {
                        radio.record_destruction();
                        // Dispose then destroys every group-changed handler, including those
                        // still pending in a running emission.
                        radio.inner.changed.disconnect_all();
                        radio.inner.changed_after.disconnect_all();
                        radio.inner.group_notify.disconnect_all();
                    }
                }
            })
            .expect("fresh radio base is live");
        radio.inner.base_handler.set(Some(handler));
        let weak = radio.downgrade();
        radio
            .widget()
            .set_class_activation_callback(Some(Rc::new(move || {
                let Some(radio) = weak.upgrade() else {
                    return Ok(false);
                };
                radio
                    .button()
                    .emit_action(crate::widget::ButtonAction::Activate)?;
                Ok(true)
            })))
            .expect("fresh radio activation binding");
        let weak = radio.downgrade();
        radio
            .widget()
            .set_accelerator_action(
                "clicked",
                Some(Rc::new(move || {
                    let Some(radio) = weak.upgrade() else {
                        return Ok(false);
                    };
                    radio.activate().map_err(widget_error)?;
                    Ok(true)
                })),
            )
            .expect("fresh radio clicked accelerator action");
        let controller = crate::event_controller::EventControllerKey::new(&radio.widget())
            .expect("fresh radio key controller");
        // Arrow navigation stands in for focus-moving key bindings, run after bubble controllers.
        controller
            .controller()
            .run_as_class_handler(crate::event_controller::ClassHandlerSlot::AfterChainUp);
        let weak = radio.downgrade();
        controller.connect_key_pressed(move |event| {
            if event.state & RADIO_NAVIGATION_MODIFIERS != 0 {
                return false;
            }
            let direction = NAVIGATION_KEYS.into_iter().find_map(|(name, direction)| {
                (event.keyval == crate::keysym::keyval_from_name(name)).then_some(direction)
            });
            match (direction, weak.upgrade()) {
                (Some(direction), Some(radio)) => {
                    radio.widget().child_focus(direction).unwrap_or(false)
                }
                _ => false,
            }
        });
        *radio.inner.key_controller.borrow_mut() = Some(controller);
        radio
    }

    /// Construct then join the exact source member's group.
    pub fn new_from(
        label: impl Into<String>,
        source: &RadioButton,
    ) -> Result<Self, RadioButtonError> {
        let radio = Self::new(label);
        radio.join_group(Some(source))?;
        Ok(radio)
    }

    pub fn new_in_group(group: Option<&RadioButtonGroup>) -> Result<Self, RadioButtonError> {
        let radio = Self::new("");
        radio.button().clear_caption()?;
        if group.is_some() {
            radio.set_group(group)?;
        }
        Ok(radio)
    }

    pub fn new_with_label(
        group: Option<&RadioButtonGroup>,
        label: impl Into<String>,
    ) -> Result<Self, RadioButtonError> {
        let radio = Self::new(label);
        if group.is_some() {
            radio.set_group(group)?;
        }
        Ok(radio)
    }

    pub fn new_with_mnemonic(
        group: Option<&RadioButtonGroup>,
        label: impl Into<String>,
    ) -> Result<Self, RadioButtonError> {
        let radio = Self::new(label);
        radio.button().set_use_underline(true)?;
        if group.is_some() {
            radio.set_group(group)?;
        }
        Ok(radio)
    }

    pub fn new_from_widget(source: Option<&RadioButton>) -> Result<Self, RadioButtonError> {
        let group = source.map(RadioButton::get_group).transpose()?;
        Self::new_in_group(group.as_ref())
    }

    pub fn new_with_label_from_widget(
        source: Option<&RadioButton>,
        label: impl Into<String>,
    ) -> Result<Self, RadioButtonError> {
        let group = source.map(RadioButton::get_group).transpose()?;
        Self::new_with_label(group.as_ref(), label)
    }

    pub fn new_with_mnemonic_from_widget(
        source: Option<&RadioButton>,
        label: impl Into<String>,
    ) -> Result<Self, RadioButtonError> {
        let group = source.map(RadioButton::get_group).transpose()?;
        Self::new_with_mnemonic(group.as_ref(), label)
    }

    pub fn set_class(&self, class: Option<Rc<dyn RadioButtonClass>>) {
        self.inner.class.replace(class);
    }

    pub fn get_group(&self) -> Result<RadioButtonGroup, RadioButtonError> {
        let group = self.live_group()?;
        Ok(RadioButtonGroup {
            group: Rc::downgrade(&group),
            id: group.id,
        })
    }

    pub fn set_group(&self, group: Option<&RadioButtonGroup>) -> Result<(), RadioButtonError> {
        let Some(group) = group else {
            return self.join_group(None);
        };
        let group = group
            .group
            .upgrade()
            .ok_or(RadioButtonError::GroupUnavailable)?;
        let source = group
            .live_members()
            .into_iter()
            .next()
            .ok_or(RadioButtonError::GroupUnavailable)?;
        self.join_group(Some(&source))
    }

    pub fn id(&self) -> RadioButtonId {
        self.inner.id
    }

    pub fn widget(&self) -> WidgetState {
        self.inner.check.widget()
    }

    pub fn button(&self) -> Button {
        self.inner.check.button()
    }

    pub fn set_indicator_class(
        &self,
        class: Option<Rc<dyn crate::check_button::CheckButtonClass>>,
    ) {
        self.inner.check.set_class(class)
    }

    pub fn draw_indicator(
        &self,
        context: &crate::gdk_cairo::GdkRasterContext,
    ) -> Result<bool, crate::check_button::CheckIndicatorDrawError> {
        self.inner.check.draw_indicator(context)
    }

    pub fn downgrade(&self) -> WeakRadioButton {
        WeakRadioButton {
            inner: Rc::downgrade(&self.inner),
            id: self.id(),
        }
    }

    pub fn is_active(&self) -> bool {
        self.inner.check.is_active()
    }

    pub fn label(&self) -> String {
        self.inner.check.label()
    }

    pub fn set_label(&self, label: impl Into<String>) -> Result<(), WidgetError> {
        self.inner.check.set_label(label)
    }

    pub fn presentation(&self) -> CheckButtonPresentation {
        self.inner.check.presentation()
    }

    pub fn snapshot(&self) -> CheckButtonSnapshot {
        self.inner.check.snapshot()
    }

    pub fn set_inconsistent(&self, mixed: bool) -> Result<(), WidgetError> {
        self.inner.check.set_inconsistent(mixed)
    }

    pub fn set_draw_indicator(&self, draw: bool) -> Result<(), WidgetError> {
        self.inner.check.set_draw_indicator(draw)
    }

    pub fn set_direction(&self, direction: WidgetLayoutDirection) -> Result<(), WidgetError> {
        self.inner.check.set_direction(direction)
    }

    fn live_group(&self) -> Result<Rc<Group>, RadioButtonError> {
        if self.widget().is_destroyed() {
            return Err(WidgetError::Destroyed.into());
        }
        self.inner
            .group
            .borrow()
            .clone()
            .ok_or(RadioButtonError::GroupUnavailable)
    }

    /// Current member flags, head-first.
    pub fn group_snapshot(&self) -> Result<RadioGroupSnapshot, RadioButtonError> {
        let group = self.live_group()?;
        Ok(group.snapshot(&group.live_members()))
    }

    /// Weak current group members; upgrading them never keeps a group alive.
    pub fn members(&self) -> Result<Vec<WeakRadioButton>, RadioButtonError> {
        let group = self.live_group()?;
        Ok(group
            .live_members()
            .iter()
            .map(RadioButton::downgrade)
            .collect())
    }

    /// Observe source singleton-boundary/self group changes after commit.
    pub fn connect_group_changed(
        &self,
        callback: impl Fn(&RadioGroupChange) + 'static,
    ) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn connect_group_changed_after(
        &self,
        callback: impl Fn(&RadioGroupChange) + 'static,
    ) -> HandlerId {
        self.inner.changed_after.connect(callback)
    }

    pub fn connect_group_notify(
        &self,
        callback: impl Fn(&RadioGroupChange) + 'static,
    ) -> HandlerId {
        self.inner.group_notify.connect(callback)
    }

    pub fn connect_toggled(
        &self,
        callback: impl Fn(&PropertyChange<bool>) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.inner.check.connect_toggled(callback)
    }

    pub fn connect_toggled_after(
        &self,
        callback: impl Fn(&PropertyChange<bool>) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.inner.check.connect_toggled_after(callback)
    }

    /// Observe the inherited Button signal after the radio class default.
    pub fn connect_clicked(
        &self,
        callback: impl Fn(&()) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.button().connect_clicked(callback)
    }

    /// Disconnect an exact group/active/click/presentation callback identity.
    pub fn disconnect(&self, id: HandlerId) -> bool {
        self.inner.changed.disconnect(id)
            || self.inner.changed_after.disconnect(id)
            || self.inner.group_notify.disconnect(id)
            || self.button().disconnect_clicked(id)
            || self.inner.check.disconnect(id)
    }

    /// Membership is committed before property, self and singleton-boundary signals; active
    /// normalization follows all group callbacks and observes membership changes they made.
    pub fn join_group(&self, source: Option<&RadioButton>) -> Result<(), RadioButtonError> {
        let old = self.live_group()?;
        let destination = match source {
            Some(source) => source.live_group()?,
            None => Group::new(),
        };
        if Rc::ptr_eq(&old, &destination) {
            return Ok(());
        }
        let old_members = old.live_members();
        let new_members = destination.live_members();
        let old_before = old.snapshot(&old_members);
        let new_before = destination.snapshot(&new_members);
        let remaining: Vec<_> = old_members
            .into_iter()
            .filter(|member| member.id() != self.id())
            .collect();
        let joined: Vec<_> = std::iter::once(self.clone())
            .chain(new_members.iter().cloned())
            .collect();
        old.remove(self.id());
        destination.members.borrow_mut().insert(0, self.downgrade());
        *self.inner.group.borrow_mut() = Some(destination.clone());
        let old_after = old.snapshot(&remaining);
        let new_after = destination.snapshot(&joined);
        self.inner.group_notify.emit(&RadioGroupChange {
            cause: RadioGroupChangeCause::Membership,
            member: self.id(),
            previous: Some(old_before.clone()),
            current: Some(new_after.clone()),
        });
        self.deliver_group(
            RadioGroupChangeCause::Membership,
            Some(old_before.clone()),
            Some(new_after.clone()),
        );
        if let [survivor] = remaining.as_slice() {
            survivor.deliver_group(
                RadioGroupChangeCause::SingletonBoundary,
                Some(old_before),
                Some(old_after),
            );
        }
        if let [peer] = new_members.as_slice() {
            peer.deliver_group(
                RadioGroupChangeCause::SingletonBoundary,
                Some(new_before),
                Some(new_after),
            );
        }
        self.set_active(source.is_none())
    }

    pub fn set_active(&self, active: bool) -> Result<(), RadioButtonError> {
        self.live_group()?;
        if self.is_active() == active {
            return Ok(());
        }
        self.click()?;
        self.inner.check.notify_active();
        Ok(())
    }

    pub fn activate(&self) -> Result<(), RadioButtonError> {
        self.live_group()?;
        Ok(self.button().activate()?)
    }

    fn click(&self) -> Result<(), RadioButtonError> {
        self.live_group()?;
        Ok(self.button().clicked()?)
    }

    // Class click default: select this member and click the previously active peer.
    fn clicked_default(&self) -> Result<(), RadioButtonError> {
        let group = self.live_group()?;
        let was_active = self.is_active();
        let peer = group
            .live_members()
            .into_iter()
            .find(|member| member.id() != self.id() && member.is_active());
        if was_active && peer.is_none() {
            self.widget().queue_draw()?;
            return Ok(());
        }
        let change = self.inner.check.commit_active(!was_active)?;
        let peer_click = match peer.filter(|_| !was_active) {
            Some(peer) => peer.click(),
            None => Ok(()),
        };
        if let Some(change) = change {
            self.inner.check.emit_active(&change);
        }
        self.widget().queue_draw()?;
        peer_click
    }

    /// The "group" property write: notifications stay frozen until the join finishes.
    pub fn set_group_property(&self, source: Option<&RadioButton>) -> Result<(), RadioButtonError> {
        let freeze = self.widget().freeze_notify();
        let result = self.join_group(source);
        drop(freeze);
        result
    }

    fn deliver_group(
        &self,
        cause: RadioGroupChangeCause,
        previous: Option<RadioGroupSnapshot>,
        current: Option<RadioGroupSnapshot>,
    ) {
        let change = RadioGroupChange {
            cause,
            member: self.id(),
            previous,
            current,
        };
        let class = self.inner.class.borrow().clone();
        if let Some(class) = class {
            class.group_changed(self, &change);
        }
        self.inner.changed.emit(&change);
        self.inner.changed_after.emit(&change);
    }

    fn record_destruction(&self) {
        let Some(group) = self.inner.group.borrow_mut().take() else {
            return;
        };
        let before_weak = group.members.borrow().clone();
        let mut members: Vec<_> = before_weak
            .iter()
            .filter_map(WeakRadioButton::upgrade)
            .collect();
        let before = group.snapshot(&members);
        group.remove(self.id());
        members.retain(|member| member.id() != self.id() && !member.widget().is_destroyed());
        let after = group.snapshot(&members);
        if let [survivor] = members.as_slice() {
            survivor.deliver_group(
                RadioGroupChangeCause::Destroyed,
                Some(before.clone()),
                Some(after),
            );
        }
        if before.members.len() > 1 {
            self.deliver_group(RadioGroupChangeCause::Destroyed, Some(before), None);
        }
    }
}

struct RadioClickClass {
    radio: WeakRadioButton,
}

impl ButtonClass for RadioClickClass {
    fn clicked(&self, _button: &Button) {
        if let Some(radio) = self.radio.upgrade() {
            let _ = radio.clicked_default();
        }
    }
}

// GtkRadioButton overrides focus; measurement, allocation, drawing, direction and mnemonics
// stay with the wrapped Button class, which lays out the radio indicator.
struct RadioWidgetClass {
    parent: Rc<dyn WidgetClass>,
    radio: Rc<RefCell<Option<WeakRadioButton>>>,
}

impl WidgetClass for RadioWidgetClass {
    fn direction_changed(&self, widget: &WidgetState, previous: WidgetLayoutDirection) {
        self.parent.direction_changed(widget, previous)
    }

    fn draw(&self, draw: &WidgetDraw) -> bool {
        self.parent.draw(draw)
    }

    fn draw_checked(&self, draw: &WidgetDraw) -> Result<bool, WidgetClassError> {
        self.parent.draw_checked(draw)
    }

    fn mnemonic_activate(
        &self,
        widget: &WidgetState,
        group_cycling: bool,
    ) -> Result<bool, WidgetError> {
        self.parent.mnemonic_activate(widget, group_cycling)
    }

    fn get_request_mode(&self, widget: &WidgetState) -> WidgetRequestMode {
        self.parent.get_request_mode(widget)
    }

    fn get_preferred_width(&self, widget: &WidgetState) -> WidgetAxisSize {
        self.parent.get_preferred_width(widget)
    }

    fn get_preferred_height(&self, widget: &WidgetState) -> WidgetAxisSize {
        self.parent.get_preferred_height(widget)
    }

    fn get_preferred_width_for_height(&self, widget: &WidgetState, height: i32) -> WidgetAxisSize {
        self.parent.get_preferred_width_for_height(widget, height)
    }

    fn get_preferred_height_for_width(&self, widget: &WidgetState, width: i32) -> WidgetAxisSize {
        self.parent.get_preferred_height_for_width(widget, width)
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: GdkRectangle,
        baseline: i32,
    ) -> Result<(), WidgetClassError> {
        self.parent.size_allocate(widget, allocation, baseline)
    }

    fn focus(&self, request: &WidgetFocusRequest) -> Result<bool, WidgetError> {
        let radio = self
            .radio
            .borrow()
            .as_ref()
            .and_then(WeakRadioButton::upgrade);
        let Some(radio) = radio else {
            return Ok(false);
        };
        radio.focus_default(request.direction).map_err(widget_error)
    }
}

struct RadioFocusCandidate {
    radio: RadioButton,
    x: i64,
    y: i64,
    width: i64,
    height: i64,
}

impl RadioButton {
    pub fn focus_default(&self, direction: WidgetFocusDirection) -> Result<bool, RadioButtonError> {
        let group = self.live_group()?;
        if !self.presentation().draw_indicator {
            return Ok(self.widget().focus_default()?);
        }
        let members = group.live_members();
        if !self.widget().is_focus() {
            let selected = members
                .iter()
                .filter(|member| member.is_active() && member.widget().is_visible())
                .last();
            if selected.is_some_and(|member| member.id() != self.id()) {
                return Ok(false);
            }
            self.widget().grab_focus()?;
            return Ok(true);
        }
        if matches!(
            direction,
            WidgetFocusDirection::TabForward | WidgetFocusDirection::TabBackward
        ) {
            return Ok(false);
        }
        let root = self.widget().get_toplevel()?;
        let allocation = self.widget().allocation();
        let Some((x, y)) = self.widget().translate_coordinates(&root, 0, 0)? else {
            return Err(WidgetError::HierarchyUnavailable.into());
        };
        let x = i64::from(x);
        let y = i64::from(y);
        let width = i64::from(allocation.width);
        let height = i64::from(allocation.height);
        let vertical = matches!(
            direction,
            WidgetFocusDirection::Up | WidgetFocusDirection::Down
        );
        let reverse = matches!(
            direction,
            WidgetFocusDirection::Up | WidgetFocusDirection::Left
        );
        let mut candidates = Vec::new();
        for radio in members {
            let widget = radio.widget();
            if !widget.get_realized() {
                continue;
            }
            let Some((cx, cy)) = widget.translate_coordinates(&root, 0, 0)? else {
                continue;
            };
            let allocation = widget.allocation();
            let candidate = RadioFocusCandidate {
                radio,
                x: i64::from(cx),
                y: i64::from(cy),
                width: i64::from(allocation.width),
                height: i64::from(allocation.height),
            };
            let rejected = if vertical {
                candidate.x + candidate.width <= x
                    || candidate.x >= x + width
                    || (direction == WidgetFocusDirection::Down
                        && candidate.y + candidate.height < y + height)
                    || (direction == WidgetFocusDirection::Up && candidate.y > y)
            } else {
                candidate.y + candidate.height <= y
                    || candidate.y >= y + height
                    || (direction == WidgetFocusDirection::Right
                        && candidate.x + candidate.width < x + width)
                    || (direction == WidgetFocusDirection::Left && candidate.x > x)
            };
            if candidate.radio.id() == self.id() || !rejected {
                candidates.push(candidate);
            }
        }
        candidates.sort_by(|a, b| {
            let (main_a, main_b, cross_a, cross_b, cross) = if vertical {
                (
                    a.y + a.height / 2,
                    b.y + b.height / 2,
                    a.x + a.width / 2,
                    b.x + b.width / 2,
                    x + width / 2,
                )
            } else {
                (
                    a.x + a.width / 2,
                    b.x + b.width / 2,
                    a.y + a.height / 2,
                    b.y + b.height / 2,
                    y + height / 2,
                )
            };
            main_a.cmp(&main_b).then_with(|| {
                let distance = (cross_a - cross).abs().cmp(&(cross_b - cross).abs());
                if reverse {
                    distance.reverse()
                } else {
                    distance
                }
            })
        });
        if reverse {
            candidates.reverse();
        }
        let eligible = |candidate: &&RadioFocusCandidate| {
            candidate.radio.widget().get_mapped()
                && candidate.radio.widget().is_effectively_sensitive()
        };
        let next = candidates
            .iter()
            .position(|candidate| candidate.radio.id() == self.id())
            .and_then(|position| candidates.iter().skip(position + 1).find(eligible))
            .or_else(|| candidates.iter().find(eligible));
        if let Some(next) = next {
            next.radio.widget().grab_focus()?;
            next.radio.set_active(true)?;
        }
        Ok(true)
    }

    pub fn accessible(&self) -> Result<RadioButtonAccessible, RadioButtonError> {
        if let Some(accessible) = self.inner.accessible.borrow().as_ref() {
            return Ok(accessible.clone());
        }
        self.live_group()?;
        let association = crate::accessibility::Accessible::default();
        association
            .set_widget(Some(&self.widget()))
            .map_err(|_| RadioButtonError::GroupUnavailable)?;
        association
            .connect_widget_destroyed()
            .map_err(|_| RadioButtonError::GroupUnavailable)?;
        let accessible = RadioButtonAccessible {
            radio: self.downgrade(),
            association,
        };
        *self.inner.accessible.borrow_mut() = Some(accessible.clone());
        Ok(accessible)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RadioAccessibleRole {
    RadioButton,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RadioAccessibleState {
    pub defunct: bool,
    pub checked: bool,
    pub indeterminate: bool,
    pub enabled: bool,
    pub visible: bool,
    pub focused: bool,
}

/// The association is weak and reflects current state; member relations keep group head order
/// without retaining peers. Activation sends no accessibility events.
#[derive(Clone)]
pub struct RadioButtonAccessible {
    radio: WeakRadioButton,
    association: crate::accessibility::Accessible,
}

impl RadioButtonAccessible {
    pub fn role(&self) -> RadioAccessibleRole {
        RadioAccessibleRole::RadioButton
    }

    pub fn widget(&self) -> Option<WidgetState> {
        self.association.get_widget()
    }

    pub fn connect_defunct_changed(&self, callback: impl Fn(&bool) + 'static) -> HandlerId {
        self.association.connect_defunct_changed(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.association.disconnect(handler)
    }

    pub fn state(&self) -> RadioAccessibleState {
        let radio = self.radio.upgrade();
        let live = radio
            .as_ref()
            .filter(|radio| !radio.widget().is_destroyed());
        RadioAccessibleState {
            defunct: live.is_none() || self.association.is_defunct(),
            checked: live.is_some_and(RadioButton::is_active),
            indeterminate: live.is_some_and(|radio| radio.presentation().inconsistent),
            enabled: live.is_some_and(|radio| radio.widget().is_effectively_sensitive()),
            visible: live.is_some_and(|radio| radio.widget().is_effectively_visible()),
            focused: live.is_some_and(|radio| radio.widget().has_focus()),
        }
    }

    pub fn name(&self) -> Option<String> {
        self.radio
            .upgrade()
            .and_then(|radio| radio.button().caption_label())
            .map(|label| label.text())
    }

    pub fn members(&self) -> Result<Vec<WeakRadioButton>, RadioButtonError> {
        self.radio
            .upgrade()
            .ok_or(RadioButtonError::GroupUnavailable)?
            .members()
    }

    pub fn activate(&self) -> Result<(), RadioButtonError> {
        self.radio
            .upgrade()
            .ok_or(RadioButtonError::GroupUnavailable)?
            .activate()
    }
}
