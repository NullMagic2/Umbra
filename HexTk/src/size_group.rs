//! Module: hex_toolkit.size_group
//! Purpose: Own weak size-group membership and source-derived peer measurement.
//! Created: 2026-10-05
//! Architecture: A local registry owns group records with weak widgets; providers supply
//! ungrouped base-adjusted requests. Typed properties publish committed values outside
//! registry borrows. Group handles retain the registry.
//! Source provenance: GTK 3.24.52 gtksizegroup.c, copyright 2001 Red Hat Software,
//! and gtksizerequest.c/gtkwidget.c, GTK team, LGPL-2.0-or-later. Algorithms are
//! independently translated; no C implementation is included.

use crate::identity::OwnerId;
use crate::layout::{LayoutError, MAX_PIXEL_COUNT, RequestedSize};
use crate::signal::{HandlerId, Signal};
use crate::widget::{WeakWidgetState, WidgetChange, WidgetError, WidgetState};
use crate::widget_layout::{WidgetBaselines, WidgetLayoutAxis};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::rc::{Rc, Weak};

/// Owner-specific group identity; removed identities never revive.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct SizeGroupId {
    owner: OwnerId,
    sequence: u64,
}

/// Exact weak widget registration, shared by all groups in its registry.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct SizeGroupWidgetId {
    owner: OwnerId,
    sequence: u64,
}

/// GTK's independent axis flags. None still constitutes group membership and
/// therefore suppresses baselines at the grouped request-dispatch boundary.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SizeGroupMode {
    None,
    #[default]
    Horizontal,
    Vertical,
    Both,
}

impl SizeGroupMode {
    /// Whether this group links widgets for the specified logical axis.
    pub const fn includes(self, axis: WidgetLayoutAxis) -> bool {
        matches!(
            (self, axis),
            (Self::Both, _)
                | (Self::Horizontal, WidgetLayoutAxis::Horizontal)
                | (Self::Vertical, WidgetLayoutAxis::Vertical)
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SizeGroupProperty {
    Mode,
    IgnoreHidden,
}

impl SizeGroupProperty {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Mode => "mode",
            Self::IgnoreHidden => "ignore-hidden",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "mode" => Some(Self::Mode),
            "ignore-hidden" => Some(Self::IgnoreHidden),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SizeGroupPropertyValue {
    Mode(SizeGroupMode),
    Boolean(bool),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SizeGroupProperties {
    pub mode: SizeGroupMode,
    pub ignore_hidden: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SizeGroupPropertyNotification {
    pub group: SizeGroupId,
    pub property: SizeGroupProperty,
    pub previous: SizeGroupPropertyValue,
    pub current: SizeGroupPropertyValue,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SizeGroupError {
    PropertyTypeMismatch(SizeGroupProperty),
    /// Group was removed, or its identity belongs to another registry.
    UnknownGroup,
    /// Widget registration was removed, or its identity belongs to another registry.
    UnknownWidget,
    NotMember,
    /// Weak widget owner expired or explicit destruction is terminal.
    DestroyedWidget,
    /// A supplied counterpart size exceeds GTK's signed logical pixel domain.
    InvalidConstraint,
    /// Requested paired baselines are outside their matching nonzero requests.
    InvalidBaseline,
    /// The registry, a peer or a peer ancestor changed while the providers ran (even if the
    /// change was reverted); no measurement is returned.
    Obsolete,
    Widget(WidgetError),
    Request(LayoutError),
    ProviderRejected(String),
}

impl fmt::Display for SizeGroupError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "size-group error: {self:?}")
    }
}

impl std::error::Error for SizeGroupError {}

impl From<WidgetError> for SizeGroupError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<LayoutError> for SizeGroupError {
    fn from(error: LayoutError) -> Self {
        Self::Request(error)
    }
}

/// Reason carried by a group's changed signal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SizeGroupChangeKind {
    Mode,
    /// Hidden-entry policy changed; GTK does not queue resize for this setter.
    IgnoreHidden,
    MemberAdded(SizeGroupWidgetId),
    MemberRemoved(SizeGroupWidgetId),
    /// Registry explicitly removed this group.
    Removed,
}

struct WidgetRecord {
    widget: WeakWidgetState,
    observer: HandlerId,
    groups: Vec<SizeGroupId>,
}

struct GroupRecord {
    lifetime: Weak<GroupLifetime>,
    mode: SizeGroupMode,
    ignore_hidden: bool,
    /// Newest-added-first, as in GTK.
    members: Vec<SizeGroupWidgetId>,
    changed: Signal<SizeGroupChangeKind>,
    property_notified: Signal<SizeGroupPropertyNotification>,
}

struct RegistryState {
    owner: OwnerId,
    next_group: u64,
    next_widget: u64,
    groups: BTreeMap<SizeGroupId, GroupRecord>,
    widgets: BTreeMap<SizeGroupWidgetId, WidgetRecord>,
}

struct RegistryInner {
    state: RefCell<RegistryState>,
    /// Advances on every registry mutation (groups, modes, policies and memberships).
    revision: Cell<u64>,
}

impl RegistryInner {
    fn state_mut(&self) -> std::cell::RefMut<'_, RegistryState> {
        self.revision.set(self.revision.get().wrapping_add(1));
        self.state.borrow_mut()
    }
}

impl RegistryState {
    fn group(&self, id: SizeGroupId) -> Result<&GroupRecord, SizeGroupError> {
        self.groups.get(&id).ok_or(SizeGroupError::UnknownGroup)
    }

    fn group_mut(&mut self, id: SizeGroupId) -> Result<&mut GroupRecord, SizeGroupError> {
        self.groups.get_mut(&id).ok_or(SizeGroupError::UnknownGroup)
    }

    fn widget(&self, id: SizeGroupWidgetId) -> Result<&WidgetRecord, SizeGroupError> {
        self.widgets.get(&id).ok_or(SizeGroupError::UnknownWidget)
    }

    fn find_widget(&self, widget: &WidgetState) -> Option<SizeGroupWidgetId> {
        self.widgets.iter().find_map(|(id, record)| {
            record
                .widget
                .upgrade()
                .filter(|candidate| candidate.shares_state_with(widget))
                .map(|_| *id)
        })
    }

    // Drops every edge of a removed group from its member registrations.
    fn unlink_group(&mut self, id: SizeGroupId, members: &[SizeGroupWidgetId]) {
        for member in members {
            if let Some(widget) = self.widgets.get_mut(member) {
                widget.groups.retain(|group| *group != id);
            }
        }
    }
}

impl Drop for RegistryInner {
    fn drop(&mut self) {
        for record in self.state.get_mut().widgets.values() {
            if let Some(widget) = record.widget.upgrade() {
                widget.disconnect_changed(record.observer);
            }
        }
    }
}

/// Local measurement domain: widgets keep their exact member groups; group records vanish when the
/// last handle or membership is released. Registry records hold widgets and group lifetimes weakly.
#[derive(Clone)]
pub struct SizeGroupRegistry {
    inner: Rc<RegistryInner>,
}

#[derive(Clone)]
pub struct WeakSizeGroupRegistry {
    inner: Weak<RegistryInner>,
}

impl WeakSizeGroupRegistry {
    pub fn upgrade(&self) -> Option<SizeGroupRegistry> {
        self.inner
            .upgrade()
            .map(|inner| SizeGroupRegistry { inner })
    }
}

impl Default for SizeGroupRegistry {
    fn default() -> Self {
        Self::new()
    }
}

fn queue_resize(widgets: Vec<WidgetState>) -> Result<(), SizeGroupError> {
    for widget in widgets {
        widget.queue_resize()?;
    }
    Ok(())
}

impl SizeGroupRegistry {
    pub fn new() -> Self {
        Self {
            inner: Rc::new(RegistryInner {
                state: RefCell::new(RegistryState {
                    owner: OwnerId::new(),
                    next_group: 0,
                    next_widget: 0,
                    groups: BTreeMap::new(),
                    widgets: BTreeMap::new(),
                }),
                revision: Cell::new(0),
            }),
        }
    }

    pub(crate) fn shares_registry_with(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.inner, &other.inner)
    }

    pub(crate) fn has_widget_memberships(
        &self,
        id: SizeGroupWidgetId,
    ) -> Result<bool, SizeGroupError> {
        Ok(!self.inner.state.borrow().widget(id)?.groups.is_empty())
    }

    pub fn downgrade(&self) -> WeakSizeGroupRegistry {
        WeakSizeGroupRegistry {
            inner: Rc::downgrade(&self.inner),
        }
    }

    /// Create a group with ignore-hidden false. Use Horizontal for GTK's default.
    pub fn create_group(&self, mode: SizeGroupMode) -> Result<SizeGroup, SizeGroupError> {
        self.create_group_with_properties(SizeGroupProperties {
            mode,
            ignore_hidden: false,
        })
    }

    pub fn create_group_with_properties(
        &self,
        properties: SizeGroupProperties,
    ) -> Result<SizeGroup, SizeGroupError> {
        let mut state = self.inner.state_mut();
        state.next_group += 1;
        let id = SizeGroupId {
            owner: state.owner,
            sequence: state.next_group,
        };
        let lifetime = Rc::new(GroupLifetime {
            registry: self.clone(),
            id,
        });
        state.groups.insert(
            id,
            GroupRecord {
                lifetime: Rc::downgrade(&lifetime),
                mode: properties.mode,
                ignore_hidden: properties.ignore_hidden,
                members: Vec::new(),
                changed: Signal::new(),
                property_notified: Signal::new(),
            },
        );
        Ok(SizeGroup {
            registry: self.clone(),
            id,
            lifetime,
        })
    }

    /// Register a live widget once per exact WidgetState identity; weak, possibly with no group.
    /// One registry domain per widget until unregistered.
    pub fn register_widget(
        &self,
        widget: &WidgetState,
    ) -> Result<SizeGroupWidgetId, SizeGroupError> {
        if widget.is_destroyed() {
            return Err(SizeGroupError::DestroyedWidget);
        }
        let found = self.inner.state.borrow().find_widget(widget);
        if let Some(id) = found {
            widget.bind_size_group_registry(self, id)?;
            return Ok(id);
        }
        let id = {
            let state = self.inner.state.borrow();
            SizeGroupWidgetId {
                owner: state.owner,
                sequence: state.next_widget + 1,
            }
        };
        widget.bind_size_group_registry(self, id)?;
        let weak = self.downgrade();
        let observer = widget.connect_changed(move |change| {
            if let (WidgetChange::Destroyed, Some(registry)) = (change, weak.upgrade()) {
                let _ = registry.forget_widget(id);
            }
        });
        let observer = match observer {
            Ok(observer) => observer,
            Err(error) => {
                widget.release_size_group_registry(id);
                return Err(error.into());
            }
        };
        let mut state = self.inner.state_mut();
        state.next_widget = id.sequence;
        state.widgets.insert(
            id,
            WidgetRecord {
                widget: widget.downgrade(),
                observer,
                groups: Vec::new(),
            },
        );
        Ok(id)
    }

    /// Upgrade one exact registration; destroyed widgets are rejected.
    pub fn widget(&self, id: SizeGroupWidgetId) -> Result<WidgetState, SizeGroupError> {
        let weak = self.inner.state.borrow().widget(id)?.widget.clone();
        weak.upgrade()
            .filter(|widget| !widget.is_destroyed())
            .ok_or(SizeGroupError::DestroyedWidget)
    }

    fn live_widgets(&self, ids: &[SizeGroupWidgetId]) -> Vec<WidgetState> {
        ids.iter().filter_map(|id| self.widget(*id).ok()).collect()
    }

    /// Remove a registered widget from every group without destroying WidgetState.
    pub fn unregister_widget(&self, id: SizeGroupWidgetId) -> Result<(), SizeGroupError> {
        self.inner.state.borrow().widget(id)?;
        self.forget_widget(id)
    }

    /// Explicitly remove a group and all its edges, preserving weak widget registrations.
    pub fn remove_group(&self, id: SizeGroupId) -> Result<(), SizeGroupError> {
        let removed = {
            let mut state = self.inner.state_mut();
            let removed = state
                .groups
                .remove(&id)
                .ok_or(SizeGroupError::UnknownGroup)?;
            state.unlink_group(id, &removed.members);
            removed
        };
        let members = self.live_widgets(&removed.members);
        for widget in &members {
            widget.release_size_group_membership(id);
        }
        queue_resize(members)?;
        removed.changed.emit(&SizeGroupChangeKind::Removed);
        Ok(())
    }

    fn retire_group(&self, id: SizeGroupId) {
        let removed = {
            let mut state = self.inner.state_mut();
            let Some(removed) = state.groups.remove(&id) else {
                return;
            };
            state.unlink_group(id, &removed.members);
            removed
        };
        drop(removed);
    }

    fn forget_widget(&self, id: SizeGroupWidgetId) -> Result<(), SizeGroupError> {
        let (removed, retained, pending, resize) = {
            let mut state = self.inner.state_mut();
            let Some(removed) = state.widgets.remove(&id) else {
                return Ok(());
            };
            let mut retained = Vec::new();
            let mut pending = Vec::new();
            let mut resize = Vec::new();
            for group_id in &removed.groups {
                if let Some(group) = state.groups.get_mut(group_id) {
                    retained.extend(group.lifetime.upgrade());
                    group.members.retain(|member| *member != id);
                    resize.extend(group.members.iter().copied());
                    pending.push(group.changed.clone());
                }
            }
            (removed, retained, pending, resize)
        };
        let widget = removed.widget.upgrade();
        if let Some(widget) = &widget {
            widget.release_size_group_registry(id);
            widget.disconnect_changed(removed.observer);
        }
        let mut members = self.live_widgets(&resize);
        members.extend(widget.filter(|widget| !widget.is_destroyed()));
        let result = queue_resize(members);
        for signal in pending {
            signal.emit(&SizeGroupChangeKind::MemberRemoved(id));
        }
        drop(retained);
        result
    }
}

struct GroupLifetime {
    registry: SizeGroupRegistry,
    id: SizeGroupId,
}

impl Drop for GroupLifetime {
    fn drop(&mut self) {
        self.registry.retire_group(self.id);
    }
}

/// Member widgets own these handles without retaining each other; the registry holds weak widgets
/// and group lifetimes. Capture with downgrade to avoid application-made cycles.
#[derive(Clone)]
pub struct SizeGroup {
    registry: SizeGroupRegistry,
    id: SizeGroupId,
    lifetime: Rc<GroupLifetime>,
}

#[derive(Clone)]
pub struct WeakSizeGroup {
    lifetime: Weak<GroupLifetime>,
}

impl WeakSizeGroup {
    pub fn upgrade(&self) -> Option<SizeGroup> {
        let lifetime = self.lifetime.upgrade()?;
        let registry = lifetime.registry.clone();
        let id = lifetime.id;
        let current = registry
            .inner
            .state
            .borrow()
            .groups
            .get(&id)
            .is_some_and(|record| Weak::ptr_eq(&record.lifetime, &self.lifetime));
        current.then_some(SizeGroup {
            registry,
            id,
            lifetime,
        })
    }
}

/// Per-widget ownership of its registration and of the groups it belongs to.
pub(crate) struct SizeGroupWidgetOwner {
    registry: WeakSizeGroupRegistry,
    id: SizeGroupWidgetId,
    groups: Vec<SizeGroup>,
}

impl SizeGroupWidgetOwner {
    pub(crate) fn new(registry: &SizeGroupRegistry, id: SizeGroupWidgetId) -> Self {
        Self {
            registry: registry.downgrade(),
            id,
            groups: Vec::new(),
        }
    }

    pub(crate) fn retain(&mut self, group: &SizeGroup) -> Result<(), WidgetError> {
        if !self.groups.iter().any(|known| known.id == group.id) {
            self.groups.push(group.clone());
        }
        Ok(())
    }

    pub(crate) fn release(&mut self, id: SizeGroupId) -> Option<SizeGroup> {
        let index = self.groups.iter().position(|known| known.id == id)?;
        Some(self.groups.remove(index))
    }
}

impl Drop for SizeGroupWidgetOwner {
    fn drop(&mut self) {
        if let Some(registry) = self.registry.upgrade() {
            let _ = registry.forget_widget(self.id);
        }
    }
}

impl SizeGroup {
    pub const fn id(&self) -> SizeGroupId {
        self.id
    }

    pub fn downgrade(&self) -> WeakSizeGroup {
        WeakSizeGroup {
            lifetime: Rc::downgrade(&self.lifetime),
        }
    }

    fn read<T>(&self, read: impl FnOnce(&GroupRecord) -> T) -> Result<T, SizeGroupError> {
        Ok(read(self.registry.inner.state.borrow().group(self.id)?))
    }

    pub fn mode(&self) -> Result<SizeGroupMode, SizeGroupError> {
        self.read(|group| group.mode)
    }

    pub fn ignore_hidden(&self) -> Result<bool, SizeGroupError> {
        self.read(|group| group.ignore_hidden)
    }

    pub fn property(
        &self,
        property: SizeGroupProperty,
    ) -> Result<SizeGroupPropertyValue, SizeGroupError> {
        self.read(|group| match property {
            SizeGroupProperty::Mode => SizeGroupPropertyValue::Mode(group.mode),
            SizeGroupProperty::IgnoreHidden => SizeGroupPropertyValue::Boolean(group.ignore_hidden),
        })
    }

    pub fn set_property(
        &self,
        property: SizeGroupProperty,
        value: SizeGroupPropertyValue,
    ) -> Result<(), SizeGroupError> {
        match (property, value) {
            (SizeGroupProperty::Mode, SizeGroupPropertyValue::Mode(mode)) => self.set_mode(mode),
            (SizeGroupProperty::IgnoreHidden, SizeGroupPropertyValue::Boolean(ignore)) => {
                self.set_ignore_hidden(ignore)
            }
            _ => Err(SizeGroupError::PropertyTypeMismatch(property)),
        }
    }

    /// Weak exact members in newest-first order.
    pub fn members(&self) -> Result<Vec<SizeGroupWidgetId>, SizeGroupError> {
        self.read(|group| group.members.clone())
    }

    /// Live members in newest-first order; expired or destroyed widgets are skipped.
    pub fn get_widgets(&self) -> Result<Vec<WidgetState>, SizeGroupError> {
        Ok(self.registry.live_widgets(&self.members()?))
    }

    fn queue_members(&self) -> Result<(), SizeGroupError> {
        queue_resize(self.registry.live_widgets(&self.members()?))
    }

    /// An actual change queues resize for the old non-None mode and then the new
    /// non-None mode, preserving GTK's two passes.
    pub fn set_mode(&self, mode: SizeGroupMode) -> Result<(), SizeGroupError> {
        let previous = self.mode()?;
        if previous == mode {
            return Ok(());
        }
        if previous != SizeGroupMode::None {
            self.queue_members()?;
        }
        self.registry.inner.state_mut().group_mut(self.id)?.mode = mode;
        if mode != SizeGroupMode::None {
            self.queue_members()?;
        }
        self.notify(
            SizeGroupChangeKind::Mode,
            SizeGroupProperty::Mode,
            SizeGroupPropertyValue::Mode(previous),
            SizeGroupPropertyValue::Mode(mode),
        )
    }

    /// As in GTK's deprecated setter, this does not queue resizing.
    pub fn set_ignore_hidden(&self, ignore: bool) -> Result<(), SizeGroupError> {
        let previous = self.ignore_hidden()?;
        if previous == ignore {
            return Ok(());
        }
        self.registry
            .inner
            .state_mut()
            .group_mut(self.id)?
            .ignore_hidden = ignore;
        self.notify(
            SizeGroupChangeKind::IgnoreHidden,
            SizeGroupProperty::IgnoreHidden,
            SizeGroupPropertyValue::Boolean(previous),
            SizeGroupPropertyValue::Boolean(ignore),
        )
    }

    fn notify(
        &self,
        kind: SizeGroupChangeKind,
        property: SizeGroupProperty,
        previous: SizeGroupPropertyValue,
        current: SizeGroupPropertyValue,
    ) -> Result<(), SizeGroupError> {
        let (changed, notified) =
            self.read(|group| (group.changed.clone(), group.property_notified.clone()))?;
        changed.emit(&kind);
        notified.emit(&SizeGroupPropertyNotification {
            group: self.id,
            property,
            previous,
            current,
        });
        Ok(())
    }

    /// Admit a live widget; duplicate adds keep membership/order and queue resize of every member.
    pub fn add_widget(&self, widget: &WidgetState) -> Result<SizeGroupWidgetId, SizeGroupError> {
        if widget.is_destroyed() {
            return Err(SizeGroupError::DestroyedWidget);
        }
        let existing = {
            let state = self.registry.inner.state.borrow();
            let group = state.group(self.id)?;
            state
                .find_widget(widget)
                .filter(|id| group.members.contains(id))
        };
        if let Some(id) = existing {
            self.queue_members()?;
            return Ok(id);
        }
        let id = self.registry.register_widget(widget)?;
        widget.retain_size_group_membership(self)?;
        let changed = {
            let mut state = self.registry.inner.state_mut();
            if let Some(record) = state.widgets.get_mut(&id) {
                record.groups.insert(0, self.id);
            }
            let group = state.group_mut(self.id)?;
            group.members.insert(0, id);
            group.changed.clone()
        };
        self.queue_members()?;
        changed.emit(&SizeGroupChangeKind::MemberAdded(id));
        Ok(id)
    }

    /// Remove one exact edge without removing its registry registration; remaining members
    /// and then the removed member are queued for resize.
    pub fn remove_widget(&self, id: SizeGroupWidgetId) -> Result<(), SizeGroupError> {
        let changed = {
            let mut state = self.registry.inner.state_mut();
            state.widget(id)?;
            if !state.group(self.id)?.members.contains(&id) {
                return Err(SizeGroupError::NotMember);
            }
            if let Some(record) = state.widgets.get_mut(&id) {
                record.groups.retain(|group| *group != self.id);
            }
            let group = state.group_mut(self.id)?;
            group.members.retain(|member| *member != id);
            group.changed.clone()
        };
        let removed = self.registry.widget(id).ok();
        if let Some(widget) = &removed {
            widget.release_size_group_membership(self.id);
        }
        let mut members = self.registry.live_widgets(&self.members()?);
        members.extend(removed);
        queue_resize(members)?;
        changed.emit(&SizeGroupChangeKind::MemberRemoved(id));
        Ok(())
    }

    pub fn connect_changed(
        &self,
        callback: impl Fn(&SizeGroupChangeKind) + 'static,
    ) -> Result<HandlerId, SizeGroupError> {
        let signal = self.read(|group| group.changed.clone())?;
        Ok(signal.connect(callback))
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.read(|group| group.changed.clone())
            .is_ok_and(|signal| signal.disconnect(handler))
    }

    pub fn connect_property_notified(
        &self,
        callback: impl Fn(&SizeGroupPropertyNotification) + 'static,
    ) -> Result<HandlerId, SizeGroupError> {
        let signal = self.read(|group| group.property_notified.clone())?;
        Ok(signal.connect(callback))
    }

    pub fn disconnect_property_notified(&self, handler: HandlerId) -> bool {
        self.read(|group| group.property_notified.clone())
            .is_ok_and(|signal| signal.disconnect(handler))
    }
}

/// One reached peer and its visibility at traversal time.
#[derive(Clone)]
pub struct SizeGroupPeer {
    pub id: SizeGroupWidgetId,
    pub widget: WeakWidgetState,
    /// Local visibility, distinct from the source hidden-entry ancestor gate.
    pub locally_visible: bool,
    /// All ancestors and this widget were visible and not destroyed.
    pub effectively_visible: bool,
}

/// Axis closure. DFS uses newest-first edges, rather than GTK's unspecified
/// hash-table result iteration. Origin is included even with no applicable group.
#[derive(Clone)]
pub struct SizeGroupPeers {
    pub origin: SizeGroupWidgetId,
    pub axis: WidgetLayoutAxis,
    /// Origin has at least one membership, including None-mode groups.
    pub grouped: bool,
    pub peers: Vec<SizeGroupPeer>,
}

/// Query for one ungrouped, base-adjusted request; the counterpart constraint goes unchanged to
/// every peer as in GTK. Providers must not recursively apply the same size-group registry.
#[derive(Clone)]
pub struct SizeGroupMeasureQuery {
    pub peer: SizeGroupPeer,
    pub axis: WidgetLayoutAxis,
    pub for_size: Option<u32>,
    /// Baselines are queried only for an ungrouped vertical origin.
    pub include_baselines: bool,
}

/// Ungrouped provider result, with optional paired vertical baselines.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SizeGroupRequest {
    /// Already base-adjusted minimum and natural request.
    pub size: RequestedSize,
    /// Paired baselines (ignored unless requested): nonnegative values strictly inside
    /// the request extents; None is GTK's minus-one sentinel.
    pub baselines: Option<WidgetBaselines>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SizeGroupMeasurement {
    pub origin: SizeGroupWidgetId,
    pub axis: WidgetLayoutAxis,
    /// Independent maxima of peer minimum and natural sizes.
    pub size: RequestedSize,
    /// Preserved only for an ungrouped visible vertical origin.
    pub baselines: Option<WidgetBaselines>,
    /// Queried peers; empty for the locally hidden origin short circuit.
    pub peers: Vec<SizeGroupWidgetId>,
}

fn effectively_visible(widget: &WidgetState) -> bool {
    let mut current = Some(widget.clone());
    while let Some(widget) = current {
        if !widget.is_visible() || widget.is_destroyed() {
            return false;
        }
        current = widget.container_parent();
    }
    true
}

enum TraversalStep {
    Widget(SizeGroupWidgetId),
    Group {
        id: SizeGroupId,
        hidden_origin: bool,
    },
}

impl SizeGroupRegistry {
    // Measure traversal skips groups not covering the axis; resize traversal follows every group.
    fn collect_peers(
        &self,
        origin: SizeGroupWidgetId,
        axis: Option<WidgetLayoutAxis>,
    ) -> Result<SizeGroupPeers, SizeGroupError> {
        let state = self.inner.state.borrow();
        let grouped = !state.widget(origin)?.groups.is_empty();
        let mut visited_widgets = BTreeSet::new();
        let mut visited_groups = BTreeSet::new();
        let mut peers = Vec::new();
        let mut stack = vec![TraversalStep::Widget(origin)];
        while let Some(step) = stack.pop() {
            match step {
                TraversalStep::Widget(id) => {
                    if !visited_widgets.insert(id) {
                        continue;
                    }
                    let Some(record) = state.widgets.get(&id) else {
                        continue;
                    };
                    let Some(widget) = record.widget.upgrade() else {
                        continue;
                    };
                    if axis.is_some() && widget.is_destroyed() {
                        continue;
                    }
                    let effectively_visible = effectively_visible(&widget);
                    peers.push(SizeGroupPeer {
                        id,
                        widget: record.widget.clone(),
                        locally_visible: widget.is_visible(),
                        effectively_visible,
                    });
                    for group in record.groups.iter().rev() {
                        stack.push(TraversalStep::Group {
                            id: *group,
                            hidden_origin: !effectively_visible,
                        });
                    }
                }
                TraversalStep::Group { id, hidden_origin } => {
                    if visited_groups.contains(&id) {
                        continue;
                    }
                    let Some(group) = state.groups.get(&id) else {
                        continue;
                    };
                    if (group.ignore_hidden && hidden_origin)
                        || axis.is_some_and(|axis| !group.mode.includes(axis))
                    {
                        continue;
                    }
                    // Mark only after the source hidden-entry and axis gates.
                    visited_groups.insert(id);
                    for widget in group.members.iter().rev() {
                        stack.push(TraversalStep::Widget(*widget));
                    }
                }
            }
        }
        Ok(SizeGroupPeers {
            origin,
            axis: axis.unwrap_or(WidgetLayoutAxis::Horizontal),
            grouped,
            peers,
        })
    }

    /// Destroy delivery can still resize a registered retained object, so destroyed peers
    /// are kept here while measurement skips them.
    pub(crate) fn resize_peers(
        &self,
        origin: SizeGroupWidgetId,
    ) -> Result<Vec<WeakWidgetState>, SizeGroupError> {
        let peers = self.collect_peers(origin, None)?;
        Ok(peers.peers.into_iter().map(|peer| peer.widget).collect())
    }

    /// Global registry revision; every group, policy or membership change advances it.
    pub fn revision(&self) -> u64 {
        self.inner.revision.get()
    }

    /// measure under a dirty guard: the registry revision and observers on every peer and its
    /// ancestors refuse a result after any change during the providers, reverted or not.
    pub fn measure_current(
        &self,
        origin: SizeGroupWidgetId,
        axis: WidgetLayoutAxis,
        for_size: Option<u32>,
        provider: &mut impl FnMut(&SizeGroupMeasureQuery) -> Result<SizeGroupRequest, SizeGroupError>,
    ) -> Result<SizeGroupMeasurement, SizeGroupError> {
        let revision = self.revision();
        let mut latch = crate::widget_object::WidgetChangeLatch::new();
        for peer in self.peers(origin, axis)?.peers {
            if let Some(widget) = peer.widget.upgrade() {
                latch.watch_ancestry(&widget);
            }
        }
        let measurement = self.measure(origin, axis, for_size, provider)?;
        if latch.is_latched() || self.revision() != revision {
            return Err(SizeGroupError::Obsolete);
        }
        Ok(measurement)
    }

    /// Axis closure of an origin; a hidden origin still appears, as in GTK.
    pub fn peers(
        &self,
        origin: SizeGroupWidgetId,
        axis: WidgetLayoutAxis,
    ) -> Result<SizeGroupPeers, SizeGroupError> {
        self.collect_peers(origin, Some(axis))
    }

    /// Measure one local non-toplevel request: hidden origins return zero, all peers get the
    /// same counterpart constraint, grouped requests drop baselines. No borrow held in providers.
    pub fn measure(
        &self,
        origin: SizeGroupWidgetId,
        axis: WidgetLayoutAxis,
        for_size: Option<u32>,
        provider: &mut impl FnMut(&SizeGroupMeasureQuery) -> Result<SizeGroupRequest, SizeGroupError>,
    ) -> Result<SizeGroupMeasurement, SizeGroupError> {
        if for_size.is_some_and(|size| size > MAX_PIXEL_COUNT) {
            return Err(SizeGroupError::InvalidConstraint);
        }
        // GTK's outer request hidden short circuit precedes all group traversal.
        let origin_widget = self.widget(origin)?;
        if !origin_widget.is_visible() && !origin_widget.is_toplevel() {
            return Ok(SizeGroupMeasurement {
                origin,
                axis,
                size: RequestedSize::new(0, 0)?,
                baselines: None,
                peers: Vec::new(),
            });
        }
        let captured = self.peers(origin, axis)?;
        let include_baselines = !captured.grouped && axis == WidgetLayoutAxis::Vertical;
        let mut minimum = 0;
        let mut natural = 0;
        let mut baselines = None;
        let mut queried = Vec::new();
        for peer in captured.peers {
            let id = peer.id;
            let request = provider(&SizeGroupMeasureQuery {
                peer,
                axis,
                for_size,
                include_baselines,
            })?;
            if include_baselines {
                if let Some(pair) = request.baselines {
                    if pair.minimum < 0
                        || pair.natural < 0
                        || pair.minimum as u32 >= request.size.minimum()
                        || pair.natural as u32 >= request.size.natural()
                    {
                        return Err(SizeGroupError::InvalidBaseline);
                    }
                    baselines = Some(pair);
                }
            }
            minimum = minimum.max(request.size.minimum());
            natural = natural.max(request.size.natural());
            queried.push(id);
        }
        Ok(SizeGroupMeasurement {
            origin,
            axis,
            size: RequestedSize::new(minimum, natural)?,
            baselines,
            peers: queried,
        })
    }
}
