//! Module: hex_toolkit::window_group
//! Purpose: Own explicit window environments, group membership and retained input grabs.
//! Created: 2026-10-25
//! Architecture: Windows retain their environment/group, registries weak windows plus toolkit
//! references held until destroy; grab records retain owning widgets and controllers query
//! ordinary/device policy. Stack changes notify subtrees child-first; native crossings precede
//! logical notifications. Optional native services supply the default screen and event runtime
//! for automatic native windows. Toplevels list in creation order, hidden and popups included.
//! Provenance: GTK3.24.52 gtkwindowgroup.c and gtkmain.c, LGPL-2.0-or-later.

use crate::gdk_device::GdkDevice;
use crate::identity::OwnerId;
use crate::signal::{HandlerId, Signal};
use crate::widget::{WidgetChange, WidgetError, WidgetState};
use crate::widget_object::OwnedWidget;
use crate::window::{WeakWindow, Window};
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

#[derive(Debug)]
pub enum WindowGroupError {
    Widget(WidgetError),
    NotMember,
    /// A root still owns grab records in its previous group.
    StaleOperation,
}

impl std::fmt::Display for WindowGroupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "window group: {self:?}")
    }
}

impl std::error::Error for WindowGroupError {}

impl From<WidgetError> for WindowGroupError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

struct Grab {
    id: OwnerId,
    object: OwnedWidget,
    device: Option<GdkDevice>,
    block_others: bool,
    handler: HandlerId,
}

impl Drop for Grab {
    fn drop(&mut self) {
        let widget = self.object.widget_state();
        if self.device.is_none() && widget.ordinary_grab_id() == Some(self.id) {
            widget.set_ordinary_grab_id(None);
        }
        widget.disconnect_changed(self.handler);
    }
}

struct GroupInner {
    members: RefCell<Vec<WeakWindow>>,
    grabs: RefCell<Vec<Grab>>,
    observed_windows: RefCell<Vec<WeakWindow>>,
}

#[derive(Clone)]
pub struct WindowGroup(Rc<GroupInner>);

#[derive(Clone)]
pub struct WeakWindowGroup(Weak<GroupInner>);

impl WeakWindowGroup {
    pub fn upgrade(&self) -> Option<WindowGroup> {
        self.0.upgrade().map(WindowGroup)
    }
}

impl Default for WindowGroup {
    fn default() -> Self {
        Self::new()
    }
}

fn same_device(device: &GdkDevice, grabbed: &GdkDevice) -> bool {
    grabbed == device || device.get_associated_device().as_ref() == Some(grabbed)
}

impl WindowGroup {
    pub fn downgrade(&self) -> WeakWindowGroup {
        WeakWindowGroup(Rc::downgrade(&self.0))
    }

    pub fn new() -> Self {
        Self(Rc::new(GroupInner {
            members: RefCell::new(Vec::new()),
            grabs: RefCell::new(Vec::new()),
            observed_windows: RefCell::new(Vec::new()),
        }))
    }

    pub fn same_group(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    fn is_explicit_group_of(&self, window: &Window) -> bool {
        window
            .explicit_group()
            .is_some_and(|group| group.same_group(self))
    }

    pub fn add_window(&self, window: &Window) -> Result<(), WindowGroupError> {
        window.widget().ensure_live()?;
        if self.is_explicit_group_of(window) {
            return Ok(());
        }
        self.observe_window(window);
        let old_group = window.get_group();
        old_group.cleanup_window(window)?;
        window.widget().ensure_live()?;
        window.replace_explicit_group(Some(self.clone()));
        old_group.remove_member(window);
        let mut members = self.0.members.borrow_mut();
        members.retain(|member| member.upgrade().is_some());
        members.push(window.downgrade());
        Ok(())
    }

    pub fn remove_window(&self, window: &Window) -> Result<(), WindowGroupError> {
        window.widget().ensure_live()?;
        if !self.is_explicit_group_of(window) {
            return Err(WindowGroupError::NotMember);
        }
        self.cleanup_window(window)?;
        window.widget().ensure_live()?;
        window.replace_explicit_group(None);
        self.remove_member(window);
        Ok(())
    }

    fn remove_member(&self, window: &Window) {
        self.0.members.borrow_mut().retain(|weak| {
            weak.upgrade()
                .is_some_and(|member| !member.widget().shares_state_with(&window.widget()))
        });
    }

    pub fn list_windows(&self) -> Vec<Window> {
        let members = self.0.members.borrow().clone();
        let mut windows: Vec<_> = members
            .into_iter()
            .filter_map(|member| member.upgrade())
            .filter(|window| !window.widget().is_destroyed() && self.is_explicit_group_of(window))
            .collect();
        windows.sort_by_key(Window::owner_id);
        windows
    }

    // Read actual ancestry and group without retiring a grab or invoking user hooks.
    fn grab_is_current(&self, grab: &Grab) -> bool {
        let widget = grab.object.widget_state();
        if grab.device.is_none() && widget.ordinary_grab_id() != Some(grab.id) {
            return false;
        }
        widget
            .input_window_group()
            .ok()
            .flatten()
            .is_some_and(|group| group.same_group(self))
    }

    fn matches_device(device: Option<&GdkDevice>, grab: &Grab) -> bool {
        match (device, grab.device.as_ref()) {
            (None, None) => true,
            (Some(device), Some(grabbed)) => same_device(device, grabbed),
            _ => false,
        }
    }

    // Top current grab for the device (or the ordinary stack when None).
    fn current_grab(&self, device: Option<&GdkDevice>) -> Option<(OwnerId, OwnedWidget)> {
        self.0
            .grabs
            .borrow()
            .iter()
            .rev()
            .find(|grab| self.grab_is_current(grab) && Self::matches_device(device, grab))
            .map(|grab| (grab.id, grab.object.clone()))
    }

    fn current_grab_token(&self, device: Option<&GdkDevice>) -> Option<OwnerId> {
        self.current_grab(device).map(|(id, _)| id)
    }

    fn current_grab_state(&self, device: Option<&GdkDevice>) -> Option<WidgetState> {
        self.current_grab(device)
            .map(|(_, object)| object.widget_state())
    }

    pub fn get_current_grab(&self) -> Option<OwnedWidget> {
        self.current_grab(None).map(|(_, object)| object)
    }

    pub fn get_current_device_grab(&self, device: &GdkDevice) -> Option<OwnedWidget> {
        self.current_grab(Some(device)).map(|(_, object)| object)
    }

    pub fn add_grab(&self, object: &OwnedWidget) -> Result<bool, WindowGroupError> {
        self.add_grab_internal(object, None, false)
            .map(|id| id.is_some())
    }

    pub fn add_device_grab(
        &self,
        object: &OwnedWidget,
        device: &GdkDevice,
        block_others: bool,
    ) -> Result<bool, WindowGroupError> {
        self.add_grab_internal(object, Some(device.clone()), block_others)
            .map(|id| id.is_some())
    }

    fn add_grab_internal(
        &self,
        object: &OwnedWidget,
        device: Option<GdkDevice>,
        block_others: bool,
    ) -> Result<Option<OwnerId>, WindowGroupError> {
        let widget = object.widget_state();
        widget.ensure_live()?;
        if device.is_none()
            && (!widget.is_effectively_sensitive() || widget.ordinary_grab_id().is_some())
        {
            return Ok(None);
        }
        let group = widget
            .input_window_group()?
            .ok_or(WindowGroupError::NotMember)?;
        if !group.same_group(self) {
            return Err(WindowGroupError::NotMember);
        }
        if device
            .as_ref()
            .and_then(|device| self.get_current_device_grab(device))
            .is_some_and(|current| current.widget_state().shares_state_with(&widget))
        {
            return Ok(None);
        }
        let id = OwnerId::new();
        // The raw stack top, before the new grab changes policy.
        let previous = self
            .0
            .grabs
            .borrow()
            .iter()
            .rev()
            .find(|grab| Self::matches_device(device.as_ref(), grab))
            .map(|grab| grab.object.widget_state());
        let weak = Rc::downgrade(&self.0);
        let handler = widget.connect_changed(move |change| {
            if matches!(change, WidgetChange::Destroyed) {
                if let Some(inner) = weak.upgrade() {
                    WindowGroup(inner).retire_grab(id);
                }
            }
        })?;
        if device.is_none() {
            widget.set_ordinary_grab_id(Some(id));
        }
        self.0.grabs.borrow_mut().push(Grab {
            id,
            object: object.clone(),
            device: device.clone(),
            block_others,
            handler,
        });
        self.notify_grab_change(previous, device, true);
        Ok(Some(id))
    }

    pub(crate) fn add_owned_grab(
        &self,
        object: &OwnedWidget,
    ) -> Result<Option<OwnerId>, WindowGroupError> {
        self.add_grab_internal(object, None, false)
    }

    // A class release may adopt the same widget's existing device record.
    pub(crate) fn add_owned_device_grab(
        &self,
        object: &OwnedWidget,
        device: &GdkDevice,
        block_others: bool,
    ) -> Result<Option<OwnerId>, WindowGroupError> {
        let existing = self
            .current_grab(Some(device))
            .filter(|(_, current)| {
                current
                    .widget_state()
                    .shares_state_with(&object.widget_state())
            })
            .map(|(id, _)| id);
        let admitted = self.add_grab_internal(object, Some(device.clone()), block_others)?;
        Ok(admitted.or(existing))
    }

    fn has_grab_record(&self, id: OwnerId, device: bool) -> bool {
        self.0
            .grabs
            .borrow()
            .iter()
            .any(|grab| grab.id == id && grab.device.is_some() == device)
    }

    pub(crate) fn has_owned_device_grab(&self, id: OwnerId) -> bool {
        self.has_grab_record(id, true)
    }

    pub(crate) fn remove_owned_device_grab(&self, id: OwnerId, device: &GdkDevice) {
        if self.has_owned_device_grab(id) {
            self.retire_grab_notifying(id, Some(device));
        }
    }

    pub(crate) fn has_owned_grab(&self, id: OwnerId) -> bool {
        self.has_grab_record(id, false)
    }

    pub(crate) fn remove_owned_grab(&self, id: OwnerId) {
        self.retire_grab(id);
    }

    pub fn has_grab(&self, widget: &WidgetState) -> bool {
        self.0.grabs.borrow().iter().any(|grab| {
            grab.device.is_none()
                && widget.ordinary_grab_id() == Some(grab.id)
                && grab.object.widget_state().shares_state_with(widget)
        })
    }

    pub fn remove_grab(&self, widget: &WidgetState) -> bool {
        self.remove_grab_checked(widget).unwrap_or(false)
    }

    pub(crate) fn remove_grab_checked(&self, widget: &WidgetState) -> Result<bool, WidgetError> {
        let Some(token) = widget.ordinary_grab_id() else {
            return Ok(false);
        };
        let id = self
            .0
            .grabs
            .borrow()
            .iter()
            .find(|grab| {
                grab.device.is_none()
                    && grab.id == token
                    && grab.object.widget_state().shares_state_with(widget)
            })
            .map(|grab| grab.id);
        if let Some(id) = id {
            self.retire_grab(id);
        } else {
            self.check_removal_target(widget)?;
            widget.set_ordinary_grab_id(None);
            self.notify_grab_change(Some(widget.clone()), None, false);
        }
        Ok(true)
    }

    pub fn remove_device_grab(&self, widget: &WidgetState, device: &GdkDevice) -> bool {
        self.remove_device_grab_checked(widget, device)
            .unwrap_or(false)
    }

    pub(crate) fn remove_device_grab_checked(
        &self,
        widget: &WidgetState,
        device: &GdkDevice,
    ) -> Result<bool, WidgetError> {
        let id = self
            .0
            .grabs
            .borrow()
            .iter()
            .rev()
            .find(|grab| {
                grab.object.widget_state().shares_state_with(widget)
                    && grab
                        .device
                        .as_ref()
                        .is_some_and(|grabbed| same_device(device, grabbed))
            })
            .map(|grab| grab.id);
        if let Some(id) = id {
            self.retire_grab_notifying(id, Some(device));
            Ok(true)
        } else {
            self.check_removal_target(widget)?;
            self.notify_grab_change(Some(widget.clone()), Some(device.clone()), false);
            Ok(false)
        }
    }

    fn check_removal_target(&self, widget: &WidgetState) -> Result<(), WidgetError> {
        widget.ensure_live()?;
        if widget
            .input_window_group()?
            .is_none_or(|group| !group.same_group(self))
        {
            return Err(WidgetError::HierarchyUnavailable);
        }
        Ok(())
    }

    fn retire_grab(&self, id: OwnerId) {
        self.retire_grab_notifying(id, None);
    }

    fn retire_grab_notifying(&self, id: OwnerId, requested_device: Option<&GdkDevice>) {
        let retired = {
            let mut grabs = self.0.grabs.borrow_mut();
            let Some(index) = grabs.iter().position(|grab| grab.id == id) else {
                return;
            };
            grabs.remove(index)
        };
        let previous = retired.object.widget_state();
        let device = requested_device.cloned().or_else(|| retired.device.clone());
        drop(retired);
        self.notify_grab_change(Some(previous), device, false);
    }

    pub(crate) fn retire_unavailable_ordinary_grabs(&self) {
        let retired: Vec<_> = self
            .0
            .grabs
            .borrow()
            .iter()
            .filter(|grab| {
                grab.device.is_none()
                    && (grab.object.widget_state().ensure_ancestry_live().is_err()
                        || !grab.object.widget_state().is_effectively_sensitive())
            })
            .map(|grab| grab.id)
            .collect();
        for id in retired {
            self.retire_grab(id);
        }
    }

    /// Grab ids whose widget lives under the given toplevel, oldest first.
    pub(crate) fn capture_root_grabs(
        &self,
        widget: &WidgetState,
        device_phase: Option<bool>,
    ) -> Result<Vec<OwnerId>, WidgetError> {
        let candidates: Vec<_> = self
            .0
            .grabs
            .borrow()
            .iter()
            .filter(|grab| device_phase.is_none_or(|device| grab.device.is_some() == device))
            .map(|grab| (grab.id, grab.object.clone()))
            .collect();
        let mut ids = Vec::new();
        for (id, object) in candidates {
            if object
                .widget_state()
                .get_toplevel()?
                .shares_state_with(widget)
            {
                ids.push(id);
            }
        }
        Ok(ids)
    }

    pub(crate) fn cleanup_window(&self, window: &Window) -> Result<(), WidgetError> {
        // GTK retires the original ordinary stack before capturing device grabs, so a removal
        // callback can add a device grab seen by the second sweep. Each sweep is oldest-first.
        for device_phase in [false, true] {
            for id in self.capture_root_grabs(&window.widget(), Some(device_phase))? {
                self.retire_grab(id);
            }
        }
        Ok(())
    }

    fn observe_window(&self, window: &Window) {
        let mut observed = self.0.observed_windows.borrow_mut();
        observed.retain(|window| {
            window
                .upgrade()
                .is_some_and(|window| !window.widget().is_destroyed())
        });
        if !observed
            .iter()
            .filter_map(WeakWindow::upgrade)
            .any(|current| current.owner_id() == window.owner_id())
        {
            observed.push(window.downgrade());
        }
    }

    // Walk observed roots while the stack top that caused this change stays current.
    fn notify_grab_change(
        &self,
        old: Option<WidgetState>,
        device: Option<GdkDevice>,
        from_grab: bool,
    ) {
        let expected = self.current_grab_token(device.as_ref());
        let new = self.current_grab_state(device.as_ref());
        let unchanged = match (&old, &new) {
            (None, None) => true,
            (Some(old), Some(new)) => old.shares_state_with(new),
            _ => false,
        };
        if unchanged {
            return;
        }
        let mut crossings = crate::event_controller::PolicyCrossingState::new(from_grab);
        let windows: Vec<_> = self
            .0
            .observed_windows
            .borrow()
            .iter()
            .filter_map(WeakWindow::upgrade)
            .collect();
        for window in windows {
            let source_current = || {
                self.current_grab_token(device.as_ref()) == expected
                    && !window.widget().is_destroyed()
                    && window.get_group().same_group(self)
            };
            if self.current_grab_token(device.as_ref()) != expected {
                break;
            }
            if !source_current() {
                continue;
            }
            let notified = window.widget().notify_grab_subtree(
                old.as_ref(),
                new.as_ref(),
                device.as_ref(),
                &mut crossings,
                source_current,
            );
            if notified.is_err() {
                break;
            }
        }
    }

    pub(crate) fn widget_device_is_shadowed(
        &self,
        widget: &WidgetState,
        device: &GdkDevice,
    ) -> Result<bool, WidgetError> {
        self.widget_is_shadowed_by_grabs(widget, Some(device))
    }

    fn widget_is_shadowed_by_grabs(
        &self,
        widget: &WidgetState,
        device: Option<&GdkDevice>,
    ) -> Result<bool, WidgetError> {
        let grabs = [
            device.and_then(|device| self.current_grab_state(Some(device))),
            self.current_grab_state(None),
        ];
        for current in grabs.into_iter().flatten() {
            if !widget.shares_state_with(&current) && !widget.is_ancestor(&current)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(crate) fn widget_is_shadowed(
        &self,
        widget: &WidgetState,
        device: Option<&GdkDevice>,
    ) -> Result<bool, WidgetError> {
        if self.widget_is_shadowed_by_grabs(widget, device)? {
            return Ok(true);
        }
        match device {
            Some(device) => self.widget_is_blocked_for_device(widget, device),
            None => Ok(false),
        }
    }

    /// Whether a blocking grab of another device covers the widget or one of its ancestors.
    pub(crate) fn widget_is_blocked_for_device(
        &self,
        widget: &WidgetState,
        device: &GdkDevice,
    ) -> Result<bool, WidgetError> {
        let blockers: Vec<_> = self
            .0
            .grabs
            .borrow()
            .iter()
            .filter(|grab| grab.block_others && self.grab_is_current(grab))
            .map(|grab| (grab.object.widget_state(), grab.device.clone()))
            .collect();
        for (blocker, grabbed) in blockers {
            if grabbed.is_some_and(|grabbed| same_device(device, &grabbed)) {
                continue;
            }
            if widget.shares_state_with(&blocker) || widget.is_ancestor(&blocker)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Native services of an environment: the display manager supplies GTK's default screen and the
/// event runtime receives automatically created windows and runs their presentation work.
#[derive(Clone)]
pub struct WindowNativeServices {
    pub displays: crate::gdk_desktop::GdkNativeDisplayManager,
    pub events: crate::context::EventRuntime,
}

struct EnvironmentInner {
    default_group: WindowGroup,
    default_icons: RefCell<crate::window::WindowIconSource>,
    icon_theme: crate::icon_theme::IconTheme,
    styles: crate::style_context::StyleEnvironment,
    auto_startup: Cell<bool>,
    windows: RefCell<Vec<WeakWindow>>,
    registered: Signal<Window>,
    native_services: RefCell<Option<WindowNativeServices>>,
    toolkit_references: RefCell<Vec<Window>>,
    debugging: crate::inspector::InspectorState,
    xembed: crate::xembed::XEmbedState,
}

/// Explicit application scope replaces ambient process-global mutable registries.
/// Windows constructed with one environment share their implicit default group.
#[derive(Clone)]
pub struct WindowEnvironment(Rc<EnvironmentInner>);

impl Default for WindowEnvironment {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowEnvironment {
    pub fn new() -> Self {
        let icon_theme = crate::icon_theme::IconTheme::new();
        let styles = crate::style_context::StyleEnvironment::new();
        styles.set_icon_theme(Some(&icon_theme));
        Self::with_style_sources(icon_theme, styles)
    }

    // Automatic display tooltips share the application's theme, but must not retain its
    // native event runtime: that runtime owns the tooltip service itself.
    pub(crate) fn detached_popup_environment(&self) -> Self {
        Self::with_style_sources(self.icon_theme(), self.style_environment())
    }

    fn with_style_sources(
        icon_theme: crate::icon_theme::IconTheme,
        styles: crate::style_context::StyleEnvironment,
    ) -> Self {
        Self(Rc::new(EnvironmentInner {
            default_group: WindowGroup::new(),
            default_icons: RefCell::new(crate::window::WindowIconSource::Pixels(Vec::new())),
            icon_theme,
            styles,
            auto_startup: Cell::new(true),
            windows: RefCell::new(Vec::new()),
            registered: Signal::new(),
            native_services: RefCell::new(None),
            toolkit_references: RefCell::new(Vec::new()),
            debugging: crate::inspector::InspectorState::default(),
            xembed: crate::xembed::XEmbedState::default(),
        }))
    }

    /// Installs or clears the services used by windows that realize without an adopted native
    /// window; windows already realized keep their current native binding.
    pub fn set_native_services(&self, services: Option<WindowNativeServices>) {
        let retired = self.0.native_services.replace(services);
        drop(retired);
    }

    pub fn native_services(&self) -> Option<WindowNativeServices> {
        self.0.native_services.borrow().clone()
    }

    /// GTK's default screen: the default display's default screen of the native services.
    pub fn default_screen(&self) -> Option<crate::gdk_desktop::GdkNativeScreen> {
        self.native_services()?.displays.get_default_screen()
    }

    /// Takes or drops the toolkit's own strong reference to a window; destroy drops it.
    pub(crate) fn hold_toolkit_reference(&self, window: &Window, held: bool) {
        let retired = {
            let mut references = self.0.toolkit_references.borrow_mut();
            let index = references
                .iter()
                .position(|current| current.owner_id() == window.owner_id());
            match (index, held) {
                (None, true) => {
                    references.push(window.clone());
                    None
                }
                (Some(index), false) => Some(references.remove(index)),
                _ => None,
            }
        };
        drop(retired);
    }

    pub(crate) fn debugging(&self) -> &crate::inspector::InspectorState {
        &self.0.debugging
    }

    pub(crate) fn xembed(&self) -> &crate::xembed::XEmbedState {
        &self.0.xembed
    }

    pub fn default_group(&self) -> WindowGroup {
        self.0.default_group.clone()
    }

    pub fn list_toplevels(&self) -> Vec<Window> {
        let windows = self.0.windows.borrow().clone();
        windows
            .into_iter()
            .filter_map(|window| window.upgrade())
            .filter(|window| {
                let widget = window.widget();
                !widget.is_destroyed() && widget.is_toplevel()
            })
            .collect()
    }

    pub(crate) fn connect_registered(&self, callback: impl Fn(&Window) + 'static) -> HandlerId {
        self.0.registered.connect(callback)
    }

    pub(crate) fn disconnect_registered(&self, handler: HandlerId) -> bool {
        self.0.registered.disconnect(handler)
    }

    // Window calls this only after its body and internal observers are ready.
    // Registration is committed before callbacks run.
    pub(crate) fn register(&self, window: &Window) {
        let mut windows: Vec<_> = self
            .list_toplevels()
            .iter()
            .map(Window::downgrade)
            .collect();
        self.0.default_group.observe_window(window);
        windows.push(window.downgrade());
        self.0.windows.replace(windows);
        self.0.registered.emit(window);
    }

    pub fn icon_theme(&self) -> crate::icon_theme::IconTheme {
        self.0.icon_theme.clone()
    }

    /// Shared CSS, font and image authority for this environment's widget trees.
    pub fn style_environment(&self) -> crate::style_context::StyleEnvironment {
        self.0.styles.clone()
    }

    pub fn get_default_icon_list(&self) -> Vec<std::sync::Arc<crate::image::ImagePixels>> {
        match &*self.0.default_icons.borrow() {
            crate::window::WindowIconSource::Pixels(images) => images.clone(),
            _ => Vec::new(),
        }
    }

    pub fn get_default_icon_name(&self) -> Option<std::sync::Arc<str>> {
        match &*self.0.default_icons.borrow() {
            crate::window::WindowIconSource::Name(name) => Some(name.clone()),
            _ => None,
        }
    }

    pub(crate) fn default_icon_source(&self) -> crate::window::WindowIconSource {
        self.0.default_icons.borrow().clone()
    }

    async fn replace_default_icon(
        &self,
        source: crate::window::WindowIconSource,
    ) -> Result<(), crate::window::WindowIconError> {
        source.images(&self.icon_theme())?;
        self.0.default_icons.replace(source);
        let mut first_failure = None;
        for window in self.list_toplevels() {
            if let Err(error) = window.refresh_default_icon().await {
                first_failure.get_or_insert(error);
            }
        }
        first_failure.map_or(Ok(()), Err)
    }

    pub async fn set_default_icon_list(
        &self,
        images: &[std::sync::Arc<crate::image::ImagePixels>],
    ) -> Result<(), crate::window::WindowIconError> {
        self.replace_default_icon(crate::window::WindowIconSource::Pixels(images.to_vec()))
            .await
    }

    pub async fn set_default_icon(
        &self,
        image: std::sync::Arc<crate::image::ImagePixels>,
    ) -> Result<(), crate::window::WindowIconError> {
        self.set_default_icon_list(&[image]).await
    }

    pub async fn set_default_icon_from_file(
        &self,
        path: &std::path::Path,
    ) -> Result<(), crate::window::WindowIconError> {
        let image = crate::window::load_window_icon_file(path)?;
        self.set_default_icon(image).await
    }

    pub async fn set_default_icon_name(
        &self,
        name: Option<&str>,
    ) -> Result<(), crate::window::WindowIconError> {
        let source = match name {
            Some(name) => crate::window::WindowIconSource::Name(std::sync::Arc::from(name)),
            None => crate::window::WindowIconSource::Pixels(Vec::new()),
        };
        self.replace_default_icon(source).await
    }

    pub fn set_auto_startup_notification(&self, enabled: bool) {
        self.0.auto_startup.set(enabled);
    }

    pub fn auto_startup_notification(&self) -> bool {
        self.0.auto_startup.get()
    }
}

pub fn list_toplevels(environment: &WindowEnvironment) -> Vec<Window> {
    environment.list_toplevels()
}

/// Queries only the explicit environment's implicit default window group.
/// Device-specific and explicitly assigned groups keep their independent stacks.
pub fn grab_get_current(environment: &WindowEnvironment) -> Option<OwnedWidget> {
    environment.default_group().get_current_grab()
}

fn widget_group(widget: &WidgetState) -> Result<WindowGroup, WindowGroupError> {
    widget.ensure_live()?;
    widget
        .input_window_group()?
        .ok_or(WindowGroupError::NotMember)
}

/// Device controls resolve the same explicit root authority as Widget grabs.
pub fn device_grab_add(
    object: &OwnedWidget,
    device: &GdkDevice,
    block_others: bool,
) -> Result<bool, WindowGroupError> {
    widget_group(&object.widget_state())?.add_device_grab(object, device, block_others)
}

pub fn device_grab_remove(
    widget: &WidgetState,
    device: &GdkDevice,
) -> Result<bool, WindowGroupError> {
    Ok(widget_group(widget)?.remove_device_grab_checked(widget, device)?)
}
