//! Module: hex_toolkit::widget::native
//! Purpose: WidgetState native realization, windows, screens, input masks and parenting.
//! Created: 2026-10-05
//! Architecture: Realize, map and unrealize bind GdkWindow, screen, visual and input state;
//! parent transitions and compositing observers complete native work.
//! GTK3.24.52 gtkwidget, gtklabel, gtkbutton and gtkmnemonichash semantics derive
//! from GTK contributors, LGPL-2.0-or-later. Notification ordering follows GLib
//! 2.84 gobject/gsignal, LGPL-2.1-or-later; no legacy implementation is bundled.

use super::*;
use crate::gdk_desktop::{GdkDisplay, GdkNativeDisplay, GdkNativeScreen};
use crate::gdk_window::{GdkWindow, GdkWindowError, GdkWindowRegion};
use crate::x11::X11Request;

#[derive(Default)]
pub(super) struct WidgetNativeState {
    pub(super) invisible_root: Option<crate::invisible::WeakInvisible>,
    screen_observer: Option<WidgetScreenObserver>,
    scale_observer: Option<WidgetWindowScaleObserver>,
    screen: Option<GdkNativeScreen>,
    window: Option<GdkWindow>,
    parent_window: Option<GdkWindow>,
    has_window: bool,
    support_multidevice: bool,
    pub(super) realized: bool,
    pub(super) mapped: bool,
    in_reparent: bool,
    pub(super) registered: Vec<WidgetNativeRegistration>,
    pub(super) draw_error: Option<WidgetNativeError>,
    shapes: WidgetShapes,
    visual: Option<WidgetVisualPreference>,
}

pub(super) struct WidgetNativeRegistration {
    window: GdkWindow,
    owner: Rc<WeakWidgetState>,
    draw: HandlerId,
}

struct WidgetVisualPreference {
    visual: crate::gdk_desktop::GdkVisual,
    screen: GdkNativeScreen,
}

pub(super) fn retire_widget_windows(windows: Vec<WidgetNativeRegistration>) {
    for registered in windows {
        registered.window.disconnect_draw(registered.draw);
        if registered
            .window
            .get_user_data()
            .and_then(|data| data.downcast::<WeakWidgetState>().ok())
            .is_some_and(|current| Rc::ptr_eq(&current, &registered.owner))
        {
            registered.window.set_user_data(None);
        }
    }
}

impl Drop for WidgetNativeState {
    fn drop(&mut self) {
        retire_widget_windows(std::mem::take(&mut self.registered));
    }
}

#[derive(Debug)]
pub enum WidgetNativeError {
    Widget(WidgetError),
    Native(GdkWindowError),
    Window(crate::window::WindowError),
    Class(Box<WidgetClassError>),
    Tooltip(WidgetTooltipError),
    Opacity(Box<WidgetOpacityError>),
    Shape(Box<WidgetShapeError>),
    Drawing(Box<crate::gdk_cairo::GdkRasterError>),
    Cleanup {
        source: Box<WidgetNativeError>,
        cleanup: Box<WidgetNativeError>,
    },
    PaintScaleMismatch {
        target: crate::scaling::ScaleFactor,
        ancestor: crate::scaling::ScaleFactor,
    },
    InvalidExpose,
    UnbufferedPaintUnsupported,
    MissingWindow,
    AlreadyRealized,
    AlreadyMapped,
    NotRealized,
    StaleOperation,
    WrongWindow,
    /// A synchronous native phase did not finish within its bound.
    SynchronousTimeout,
}

impl std::fmt::Display for WidgetNativeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "widget native operation: {self:?}")
    }
}

impl std::error::Error for WidgetNativeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(source) => Some(source),
            Self::Native(source) => Some(source),
            Self::Window(source) => Some(source),
            Self::Class(source) => Some(source.as_ref()),
            Self::Tooltip(source) => Some(source),
            Self::Opacity(source) => Some(source.as_ref()),
            Self::Shape(source) => Some(source.as_ref()),
            Self::Drawing(source) => Some(source.as_ref()),
            Self::Cleanup { source, .. } => Some(source.as_ref()),
            _ => None,
        }
    }
}

impl From<WidgetError> for WidgetNativeError {
    fn from(value: WidgetError) -> Self {
        Self::Widget(value)
    }
}

impl From<GdkWindowError> for WidgetNativeError {
    fn from(value: GdkWindowError) -> Self {
        Self::Native(value)
    }
}

impl From<WidgetStyleError> for WidgetNativeError {
    fn from(value: WidgetStyleError) -> Self {
        Self::Class(Box::new(WidgetClassError::Style(Box::new(value))))
    }
}

impl From<WidgetShapeError> for WidgetNativeError {
    fn from(value: WidgetShapeError) -> Self {
        Self::Shape(Box::new(value))
    }
}

impl From<WidgetOpacityError> for WidgetNativeError {
    fn from(value: WidgetOpacityError) -> Self {
        Self::Opacity(Box::new(value))
    }
}

fn coordinate_range() -> WidgetNativeError {
    GdkWindowError::CoordinateRange.into()
}

// Concrete widget body children, as gtk_container_forall sees them.
fn body_children(
    body: Option<crate::widget_object::OwnedWidget>,
) -> Result<Vec<WidgetState>, WidgetError> {
    let Some(body) = body else {
        return Ok(Vec::new());
    };
    let children = body
        .all_children()
        .map_err(|_| WidgetError::HierarchyUnavailable)?;
    Ok(children.iter().map(|child| child.widget_state()).collect())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WidgetShapeKind {
    Bounding,
    Input,
}

#[derive(Clone, Copy)]
enum WidgetShapeLayer {
    Bounding,
    Input,
    Decorations,
}

// None resets a shape and Some(empty) excludes every pixel; the effective input shape is the
// application region intersected with the decoration region.
#[derive(Default)]
struct WidgetShapes {
    bounding: Option<GdkWindowRegion>,
    input: Option<GdkWindowRegion>,
    decorations: Option<GdkWindowRegion>,
}

#[derive(Debug)]
pub enum WidgetShapeError {
    OwnWindowRequired,
    /// Terminal destroy: a destroyed widget takes no new shape.
    Destroyed,
    Native(Box<GdkWindowError>),
}

impl std::fmt::Display for WidgetShapeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "widget shape: {self:?}")
    }
}

impl std::error::Error for WidgetShapeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Native(error) => Some(error.as_ref()),
            Self::OwnWindowRequired | Self::Destroyed => None,
        }
    }
}

impl WidgetState {
    pub fn shape_combine_region(
        &self,
        region: Option<&GdkWindowRegion>,
    ) -> Result<(), WidgetShapeError> {
        self.live_shape_target()?;
        self.replace_widget_shape(WidgetShapeLayer::Bounding, region)
    }

    pub fn input_shape_combine_region(
        &self,
        region: Option<&GdkWindowRegion>,
    ) -> Result<(), WidgetShapeError> {
        self.live_shape_target()?;
        self.replace_widget_shape(WidgetShapeLayer::Input, region)
    }

    fn live_shape_target(&self) -> Result<(), WidgetShapeError> {
        if self.is_destroyed() {
            return Err(WidgetShapeError::Destroyed);
        }
        Ok(())
    }

    pub fn set_decoration_input_region(
        &self,
        region: Option<&GdkWindowRegion>,
    ) -> Result<(), WidgetShapeError> {
        self.replace_widget_shape(WidgetShapeLayer::Decorations, region)
    }

    pub fn shape_region(&self, kind: WidgetShapeKind) -> Option<GdkWindowRegion> {
        let native = self.inner.native.borrow();
        match kind {
            WidgetShapeKind::Bounding => native.shapes.bounding.clone(),
            WidgetShapeKind::Input => native.shapes.input.clone(),
        }
    }

    fn replace_widget_shape(
        &self,
        layer: WidgetShapeLayer,
        region: Option<&GdkWindowRegion>,
    ) -> Result<(), WidgetShapeError> {
        let previous = {
            let mut native = self.inner.native.borrow_mut();
            if !native.has_window {
                return Err(WidgetShapeError::OwnWindowRequired);
            }
            let shapes = &mut native.shapes;
            let slot = match layer {
                WidgetShapeLayer::Bounding => &mut shapes.bounding,
                WidgetShapeLayer::Input => &mut shapes.input,
                WidgetShapeLayer::Decorations => &mut shapes.decorations,
            };
            std::mem::replace(slot, region.cloned())
        };
        drop(previous);
        self.apply_widget_shape(match layer {
            WidgetShapeLayer::Bounding => WidgetShapeKind::Bounding,
            WidgetShapeLayer::Input | WidgetShapeLayer::Decorations => WidgetShapeKind::Input,
        })
    }

    // Queues the effective shape on the widget's own live window; the detached write completes
    // without being awaited.
    fn apply_widget_shape(&self, kind: WidgetShapeKind) -> Result<(), WidgetShapeError> {
        let (window, region) = {
            let native = self.inner.native.borrow();
            let shapes = &native.shapes;
            let region = match kind {
                WidgetShapeKind::Bounding => shapes.bounding.clone(),
                WidgetShapeKind::Input => match (&shapes.input, &shapes.decorations) {
                    (Some(input), Some(decorations)) => Some(input.intersect_region(decorations)),
                    (Some(region), None) | (None, Some(region)) => Some(region.clone()),
                    (None, None) => None,
                },
            };
            (
                native.has_window.then(|| native.window.clone()).flatten(),
                region,
            )
        };
        let Some(window) = window.filter(|window| !window.is_destroyed()) else {
            return Ok(());
        };
        if self.is_destroyed() {
            return Ok(());
        }
        let native_kind = match kind {
            WidgetShapeKind::Bounding => crate::x11::X11ShapeKind::Bounding,
            WidgetShapeKind::Input => crate::x11::X11ShapeKind::Input,
        };
        let write = window
            .queue_shape(
                native_kind,
                region.as_ref().map(|region| region.rectangles()),
                0.0,
                0.0,
            )
            .map_err(|error| WidgetShapeError::Native(Box::new(error)))?;
        drop(write);
        Ok(())
    }

    // GTK 3.24 leaves a bounding shape stored before realize off the new window (probe gtk3-s01
    // native3: bounding 0 when realized and realized again); the input shape follows it.
    fn realize_widget_shapes(&self) -> Result<(), WidgetShapeError> {
        self.apply_widget_shape(WidgetShapeKind::Input)
    }

    fn unrealize_widget_shapes(&self) -> Result<(), WidgetShapeError> {
        let (bounding, input) = {
            let native = self.inner.native.borrow();
            (
                native.shapes.bounding.is_some(),
                native.shapes.input.is_some(),
            )
        };
        if bounding {
            self.replace_widget_shape(WidgetShapeLayer::Bounding, None)?;
        }
        if input {
            self.replace_widget_shape(WidgetShapeLayer::Input, None)?;
        }
        Ok(())
    }
}

struct WidgetWindowScaleObserver {
    window: GdkWindow,
    handler: HandlerId,
}

impl Drop for WidgetWindowScaleObserver {
    fn drop(&mut self) {
        self.window.disconnect_scale_changed(self.handler);
    }
}

/// Fractional backing-scale notification, independent of GTK's integer scale-factor property.
#[derive(Clone)]
pub struct WidgetScaleChange {
    pub widget: WidgetState,
    pub previous: crate::scaling::ScaleFactor,
    pub current: crate::scaling::ScaleFactor,
}

// Scale caches describe committed local effects; a dirty flag survives failures for retry.
pub(super) struct WidgetScaleObservation {
    scale: Cell<crate::scaling::ScaleFactor>,
    notified: Cell<i32>,
    fractional_notified: Cell<crate::scaling::ScaleFactor>,
    changed: Signal<WidgetScaleChange>,
    dirty: Cell<bool>,
    failure: RefCell<Option<WidgetNativeError>>,
}

impl Default for WidgetScaleObservation {
    fn default() -> Self {
        Self {
            scale: Cell::new(crate::scaling::ScaleFactor::default()),
            notified: Cell::new(1),
            fractional_notified: Cell::new(crate::scaling::ScaleFactor::default()),
            changed: Signal::new(),
            dirty: Cell::new(false),
            failure: RefCell::new(None),
        }
    }
}

// Widget flags describe toolkit ownership and submitted map state; native visibility is queried
// via GdkWindow and completion never certifies presentation.
impl WidgetState {
    fn native_button_owner(&self) -> Option<Button> {
        let source = self.inner.styling.button.borrow().clone();
        source.and_then(|source| source.upgrade())
    }

    fn native_event_button(&self) -> Option<Button> {
        self.native_button_owner()
            .filter(|button| button.inner.native_event_window.borrow().is_some())
    }

    pub fn get_window(&self) -> Option<GdkWindow> {
        self.inner.native.borrow().window.clone()
    }

    /// The realized widget's window: its own, or the shared parent window when windowless.
    pub(super) fn realized_window(&self) -> Result<GdkWindow, WidgetNativeError> {
        self.ensure_live()?;
        let native = self.inner.native.borrow();
        if !native.realized {
            return Err(WidgetNativeError::NotRealized);
        }
        native
            .window
            .clone()
            .ok_or(WidgetNativeError::MissingWindow)
    }

    // The realized window, or none below a raster toplevel, whose widgets draw into its target.
    fn raster_window(&self) -> Result<Option<GdkWindow>, WidgetNativeError> {
        match self.realized_window() {
            Err(WidgetNativeError::MissingWindow) if self.in_raster_toplevel() => Ok(None),
            result => result.map(Some),
        }
    }

    fn own_raster_window(&self) -> Result<Option<GdkWindow>, WidgetNativeError> {
        if !self.get_has_window() {
            return Ok(None);
        }
        self.raster_window()
    }

    /// True below an offscreen toplevel that draws into a raster target instead of a GdkWindow.
    pub(crate) fn in_raster_toplevel(&self) -> bool {
        self.containing_window()
            .ok()
            .flatten()
            .is_some_and(|window| window.is_offscreen() && window.widget().get_window().is_none())
    }

    // A class that needs a GdkWindow below a raster toplevel lives windowless there.
    fn raster_fallback(&self, error: &WidgetNativeError) -> bool {
        matches!(
            error,
            WidgetNativeError::MissingWindow | WidgetNativeError::WrongWindow
        ) && self.in_raster_toplevel()
    }

    pub fn get_support_multidevice(&self) -> bool {
        self.inner.native.borrow().support_multidevice
    }

    pub fn set_support_multidevice(&self, enabled: bool) -> Result<(), WidgetNativeError> {
        self.ensure_live()?;
        let window = {
            let mut native = self.inner.native.borrow_mut();
            native.support_multidevice = enabled;
            native.realized.then(|| native.window.clone()).flatten()
        };
        if let Some(window) = window {
            window.set_support_multidevice(enabled);
        }
        Ok(())
    }

    pub fn set_window(&self, window: Option<GdkWindow>) -> Result<(), WidgetNativeError> {
        self.replace_native_window(window, true)
    }

    fn replace_native_window(
        &self,
        window: Option<GdkWindow>,
        notify: bool,
    ) -> Result<(), WidgetNativeError> {
        self.ensure_live()?;
        let same = match (self.get_window(), &window) {
            (None, None) => true,
            (Some(current), Some(next)) => current.shares_object_with(next),
            _ => false,
        };
        if same {
            return Ok(());
        }
        if let Some(window) = &window {
            if window.is_destroyed() {
                return Err(WidgetNativeError::WrongWindow);
            }
            if let Some(screen) = self.bound_native_screen()? {
                if window.get_display() != screen.get_display() {
                    return Err(WidgetNativeError::WrongWindow);
                }
            }
        }
        let observer = window.as_ref().map(|window| {
            let weak = self.downgrade();
            let handler = window.connect_scale_changed(move |_| {
                if let Some(widget) = weak.upgrade().filter(|widget| !widget.is_destroyed()) {
                    if let Err(error) = widget.refresh_scale_subtree() {
                        widget.inner.scale_observation.failure.replace(Some(error));
                    }
                }
            });
            WidgetWindowScaleObserver {
                window: window.clone(),
                handler,
            }
        });
        let (old, old_observer) = {
            let mut native = self.inner.native.borrow_mut();
            (
                std::mem::replace(&mut native.window, window),
                std::mem::replace(&mut native.scale_observer, observer),
            )
        };
        drop((old, old_observer));
        if notify {
            self.notify_property("window");
        }
        self.refresh_scale_subtree()
    }

    pub fn get_parent_window(&self) -> Result<Option<GdkWindow>, WidgetError> {
        if let Some(window) = self.inner.native.borrow().parent_window.clone() {
            return Ok(Some(window));
        }
        let mut current = self.container_parent();
        while let Some(parent) = current {
            if let Some(window) = parent.get_window() {
                return Ok(Some(window));
            }
            current = parent.container_parent();
        }
        Ok(None)
    }

    pub fn set_parent_window(&self, window: Option<GdkWindow>) -> Result<(), WidgetNativeError> {
        self.ensure_live()?;
        if let (Some(window), Some(screen)) = (window.as_ref(), self.bound_native_screen()?) {
            if window.get_display() != screen.get_display() {
                return Err(WidgetNativeError::WrongWindow);
            }
        }
        if window.as_ref().is_some_and(|window| window.is_destroyed()) {
            return Err(WidgetNativeError::WrongWindow);
        }
        // GTK stores the parent window also on a realized widget; it applies at the next realize.
        let old = {
            let mut native = self.inner.native.borrow_mut();
            std::mem::replace(&mut native.parent_window, window)
        };
        drop(old);
        Ok(())
    }

    pub fn get_has_window(&self) -> bool {
        self.inner.native.borrow().has_window
    }

    /// gtk_widget_set_has_window: a raw flag write, also on a realized widget (whose windows
    /// stay as they are), as GTK leaves that misuse to the widget implementation.
    pub fn set_has_window(&self, has_window: bool) -> Result<(), WidgetNativeError> {
        self.ensure_live()?;
        self.inner.native.borrow_mut().has_window = has_window;
        Ok(())
    }

    pub fn get_realized(&self) -> bool {
        self.inner.native.borrow().realized
    }

    pub fn get_mapped(&self) -> bool {
        self.inner.native.borrow().mapped
    }

    /// gtk_widget_is_drawable: visible and mapped, with or without a native window (offscreen
    /// raster trees draw through their toplevel's surface).
    pub fn is_drawable(&self) -> bool {
        self.is_visible() && self.get_mapped() && !self.is_destroyed()
    }

    /// gtk_widget_set_realized: clearing the flag retires the registered windows but leaves
    /// the mapped flag alone, as GTK's raw setter does (unrealize unmaps first).
    pub fn set_realized(&self, realized: bool) -> Result<(), WidgetNativeError> {
        self.ensure_live()?;
        let retired = {
            let mut native = self.inner.native.borrow_mut();
            native.realized = realized;
            if realized {
                Vec::new()
            } else {
                std::mem::take(&mut native.registered)
            }
        };
        if !realized {
            self.inner.frame.opacity_native.reset();
            retire_widget_windows(retired);
        }
        self.refresh_scale_subtree()
    }

    /// gtk_widget_set_mapped: a raw flag write, also on an unrealized widget.
    pub fn set_mapped(&self, mapped: bool) -> Result<(), WidgetNativeError> {
        self.ensure_live()?;
        {
            let mut native = self.inner.native.borrow_mut();
            if native.mapped == mapped {
                return Ok(());
            }
            native.mapped = mapped;
        }
        self.inner.mapping_changed.emit(&PropertyChange {
            previous: !mapped,
            current: mapped,
        });
        Ok(())
    }

    pub fn connect_mapping_changed(
        &self,
        callback: impl Fn(&PropertyChange<bool>) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.connect_live(&self.inner.mapping_changed, callback)
    }

    pub fn disconnect_mapping_changed(&self, id: HandlerId) -> bool {
        self.inner.mapping_changed.disconnect(id)
    }

    pub fn realize_default(&self) -> Result<(), WidgetNativeError> {
        self.ensure_live()?;
        if self.get_realized() {
            return Ok(());
        }
        if let Some(button) = self.native_button_owner() {
            return button.realize_event_window();
        }
        if self.get_has_window() {
            return Err(WidgetNativeError::WrongWindow);
        }
        self.set_realized(true)?;
        if self.checked_container_parent()?.is_some() {
            self.replace_native_window(self.get_parent_window()?, false)?;
        }
        Ok(())
    }

    pub(crate) fn realize_adopted_window(&self) -> Result<(), WidgetNativeError> {
        self.ensure_live()?;
        if !self.get_has_window() {
            return Err(WidgetNativeError::WrongWindow);
        }
        if self.get_window().is_none_or(|window| window.is_destroyed()) {
            return Err(WidgetNativeError::MissingWindow);
        }
        self.set_realized(true)
    }

    // GtkContainer ordering: publish the logical transition first, map children before showing
    // the parent, hide the parent before unmapping children.
    pub(crate) async fn map_container_default(
        &self,
    ) -> Result<Option<X11Request>, WidgetNativeError> {
        self.change_container_mapping(true).await
    }

    pub(crate) async fn unmap_container_default(
        &self,
    ) -> Result<Option<X11Request>, WidgetNativeError> {
        self.change_container_mapping(false).await
    }

    async fn change_container_mapping(
        &self,
        mapped: bool,
    ) -> Result<Option<X11Request>, WidgetNativeError> {
        self.ensure_live()?;
        if self.get_mapped() == mapped {
            return Ok(None);
        }
        let window = self.raster_window()?.filter(|_| self.get_has_window());
        let children = body_children(Some(self.capture_owning_body()?))?;
        self.set_mapped(mapped)?;
        let mut first = None;
        if let (false, Some(window)) = (mapped, &window) {
            first = Some(window.hide().await?);
        }
        for child in &children {
            let request = if !mapped {
                child.unmap().await?
            } else if child.is_visible() && child.is_child_visible() && !child.get_mapped() {
                child.map().await?
            } else {
                None
            };
            first = first.or(request);
        }
        if let (true, Some(window)) = (mapped, window) {
            if window.is_child_kind() {
                window.show_unraised().await?;
            } else {
                window.show().await?;
            }
        }
        Ok(first)
    }

    pub async fn map_default(&self) -> Result<Option<X11Request>, WidgetNativeError> {
        self.ensure_live()?;
        if self.get_mapped() {
            return Ok(None);
        }
        if let Some(button) = self.native_event_button() {
            return button.map_event_window().await;
        }
        if !self.get_realized() {
            return Err(WidgetNativeError::NotRealized);
        }
        let window = self.own_raster_window()?;
        self.set_mapped(true)?;
        // Below a raster toplevel a Button has no event window; gtk_button_map still maps its
        // child through the container chain, so a later add or show needs no render to map it.
        if let Some(button) = self.native_button_owner() {
            for child in button.owned_image_children() {
                let child = child.widget_state();
                if child.is_visible() && child.is_child_visible() && !child.get_mapped() {
                    Box::pin(child.map()).await?;
                }
            }
        }
        if let Some(window) = window {
            if window.is_child_kind() {
                window.show_unraised().await?;
            } else {
                window.show().await?;
            }
        }
        Ok(None)
    }

    pub async fn unmap_default(&self) -> Result<Option<X11Request>, WidgetNativeError> {
        self.ensure_live()?;
        if !self.get_mapped() {
            return Ok(None);
        }
        if let Some(button) = self.native_event_button() {
            return button.unmap_event_window().await;
        }
        let window = self.own_raster_window()?;
        self.set_mapped(false)?;
        if let Some(button) = self.native_button_owner() {
            for child in button.owned_image_children() {
                Box::pin(child.widget_state().unmap()).await?;
            }
        }
        match window {
            Some(window) => Ok(Some(window.hide().await?)),
            None => Ok(None),
        }
    }

    pub async fn unrealize_default(&self) -> Result<Option<X11Request>, WidgetNativeError> {
        self.ensure_live()?;
        if !self.get_realized() {
            return Ok(None);
        }
        if let Some(button) = self.native_event_button() {
            return button.unrealize_event_window().await;
        }
        self.unrealize_window_default().await
    }

    // Unrealizes children, destroys an owned window and returns that window's destroy request.
    pub(super) async fn unrealize_window_default(
        &self,
    ) -> Result<Option<X11Request>, WidgetNativeError> {
        self.ensure_live()?;
        if !self.get_realized() {
            return Ok(None);
        }
        if self.get_mapped() {
            return Err(WidgetNativeError::AlreadyMapped);
        }
        for child in body_children(self.capture_owned_body()?)? {
            child.unrealize().await?;
        }
        let mut request = None;
        if let Some(window) = self.own_raster_window()? {
            self.unregister_window(&window)?;
            request = window.destroy().await?;
        }
        self.replace_native_window(None, false)?;
        self.clear_selection_registrations();
        self.set_realized(false)?;
        Ok(request)
    }

    pub(super) fn native_or_parent_window(&self) -> Result<Option<GdkWindow>, WidgetNativeError> {
        self.ensure_live()?;
        match self.get_window() {
            Some(window) => Ok(Some(window)),
            None => Ok(self.get_parent_window()?),
        }
    }

    pub fn bind_native_screen(
        &self,
        screen: Option<&GdkNativeScreen>,
    ) -> Result<(), WidgetNativeError> {
        self.ensure_live()?;
        if self.checked_container_parent()?.is_some() || !self.is_toplevel() {
            return Err(WidgetNativeError::WrongWindow);
        }
        if screen.is_some_and(|screen| screen.get_display().is_closed()) {
            return Err(WidgetNativeError::StaleOperation);
        }
        let invisible = self.inner.native.borrow().invisible_root.clone();
        if invisible.is_some_and(|owner| !owner.matches_screen(screen)) {
            return Err(WidgetNativeError::WrongWindow);
        }
        let old = {
            let mut native = self.inner.native.borrow_mut();
            if native.realized || native.window.is_some() {
                return Err(WidgetNativeError::AlreadyRealized);
            }
            std::mem::replace(&mut native.screen, screen.cloned())
        };
        drop(old);
        self.observe_native_compositing(screen);
        self.refresh_scale_subtree()
    }

    /// Moves a realized toplevel's screen association ahead of its native migration; the
    /// caller then unrealizes the old native window and realizes again on this screen.
    pub(crate) fn retarget_native_screen(
        &self,
        screen: &GdkNativeScreen,
    ) -> Result<(), WidgetNativeError> {
        self.ensure_live()?;
        if self.checked_container_parent()?.is_some() || !self.is_toplevel() {
            return Err(WidgetNativeError::WrongWindow);
        }
        if screen.get_display().is_closed() {
            return Err(WidgetNativeError::StaleOperation);
        }
        self.inner.native.borrow_mut().screen = Some(screen.clone());
        self.observe_native_compositing(Some(screen));
        self.refresh_scale_subtree()
    }

    pub(crate) fn adopt_native_screen(
        &self,
        screen: &GdkNativeScreen,
    ) -> Result<(), WidgetNativeError> {
        self.ensure_live()?;
        if screen.get_display().is_closed() {
            return Err(WidgetNativeError::StaleOperation);
        }
        if let Some(bound) = self.bound_native_screen()? {
            if bound.get_display() != screen.get_display()
                || bound.get_root_window() != screen.get_root_window()
            {
                return Err(WidgetNativeError::WrongWindow);
            }
            return Ok(());
        }
        if self
            .native_or_parent_window()?
            .is_some_and(|window| window.get_display() != screen.get_display())
        {
            return Err(WidgetNativeError::WrongWindow);
        }
        self.inner.native.borrow_mut().screen = Some(screen.clone());
        self.observe_native_compositing(Some(screen));
        self.refresh_scale_subtree()
    }

    pub(crate) fn bound_native_screen(&self) -> Result<Option<GdkNativeScreen>, WidgetNativeError> {
        self.ensure_ancestry_live()?;
        let mut current = Some(self.clone());
        while let Some(widget) = current {
            let screen = widget.inner.native.borrow().screen.clone();
            if let Some(screen) = screen {
                if screen.get_display().is_closed() {
                    return Err(WidgetNativeError::StaleOperation);
                }
                return Ok(Some(screen));
            }
            current = widget.checked_container_parent()?;
        }
        Ok(None)
    }

    // A Window's terminal focus clear runs after its base destruction flag is set; use only this
    // body's retained binding, without a live ancestry walk.
    pub(crate) fn retained_native_display(&self) -> Option<GdkDisplay> {
        let native = self.inner.native.borrow();
        native
            .window
            .as_ref()
            .map(GdkWindow::get_display)
            .or_else(|| native.screen.as_ref().map(|screen| screen.get_display()))
    }

    pub fn get_display(&self) -> Result<GdkDisplay, WidgetNativeError> {
        if let Some(window) = self.native_or_parent_window()? {
            return Ok(window.get_display());
        }
        self.bound_native_screen()?
            .map(|screen| screen.get_display())
            .ok_or(WidgetNativeError::MissingWindow)
    }

    pub fn get_modifier_mask(
        &self,
        keymap: &crate::gdk_keymap::GdkKeymap,
        intent: crate::gdk_keymap::GdkModifierIntent,
    ) -> Result<u32, WidgetNativeError> {
        let display = match self.get_display() {
            Ok(display) => display,
            Err(WidgetNativeError::MissingWindow) => keymap.get_display(),
            Err(error) => return Err(error),
        };
        if display != keymap.get_display() {
            return Err(WidgetNativeError::WrongWindow);
        }
        if display.is_closed() {
            return Err(WidgetNativeError::StaleOperation);
        }
        Ok(keymap.get_modifier_mask(intent))
    }

    /// gtk_widget_has_screen: a display through a window or bound screen, or an anchor in a
    /// GtkOffscreenWindow, which has a screen (native or offscreen display) even unrealized.
    pub fn has_screen(&self) -> bool {
        self.get_display().is_ok()
            || self
                .containing_window()
                .ok()
                .flatten()
                .is_some_and(|window| window.is_offscreen())
    }

    /// gtk_widget_get_clipboard: the selection's clipboard on the widget's display, from the
    /// clipboards of the event runtime serving the widget (native X11 ones unless replaced).
    pub fn get_clipboard(
        &self,
        selection: crate::selection_data::SelectionTarget,
    ) -> Result<crate::clipboard::Clipboard, crate::clipboard::ClipboardError> {
        let display = self
            .get_display()
            .map_err(|error| crate::clipboard::ClipboardError::Native(format!("{error:?}")))?;
        let clipboards = self
            .services_event_runtime()
            .and_then(|runtime| runtime.clipboard_runtime())
            .ok_or(crate::clipboard::ClipboardError::Unavailable)?;
        clipboards.get_for_display(&display, selection)
    }

    // The event runtime dispatching into this hierarchy, else the one its toplevel's window
    // environment or decoration chrome uses.
    pub(crate) fn services_event_runtime(&self) -> Option<crate::context::EventRuntime> {
        if let Some(runtime) = self.current_event_runtime().ok().flatten() {
            return Some(runtime);
        }
        let window = self.containing_window().ok().flatten()?;
        window
            .environment()
            .native_services()
            .map(|services| services.events)
            .or_else(|| window.decoration_runtime())
    }

    /// Resolves realized backing scale, then the toplevel, then its display's first monitor; a
    /// detached widget with no display uses unity. The rational ratio is preserved.
    pub fn get_scale_factor(&self) -> Result<crate::scaling::ScaleFactor, WidgetNativeError> {
        // A destroyed widget is detached and unrealized: GTK reads the default screen's scale.
        if self.is_destroyed() {
            return Ok(crate::scaling::ScaleFactor::default());
        }
        self.ensure_ancestry_live()?;
        if self.get_realized() {
            return self.realized_scale_factor();
        }
        let root = self.get_toplevel()?;
        if root.get_realized() {
            return root.realized_scale_factor();
        }
        let display = match root.get_display() {
            Ok(display) => display,
            Err(WidgetNativeError::MissingWindow) => {
                return Ok(crate::scaling::ScaleFactor::default());
            }
            Err(error) => return Err(error),
        };
        if display.is_closed() {
            return Err(WidgetNativeError::StaleOperation);
        }
        let window = root.get_window();
        if window.as_ref().is_some_and(|window| window.is_destroyed()) {
            return Err(WidgetNativeError::StaleOperation);
        }
        let monitor = window
            .as_ref()
            .and_then(|window| window.native_display().native_desktop())
            .and_then(|desktop| desktop.get_monitor(0));
        let monitor = match monitor {
            Some(monitor) => Some(monitor),
            None => root
                .bound_native_screen()?
                .and_then(|screen| screen.display_monitor(0)),
        };
        Ok(
            monitor.map_or_else(crate::scaling::ScaleFactor::default, |monitor| {
                monitor.get_scale_factor()
            }),
        )
    }

    // A realized widget of a raster offscreen toplevel has no GdkWindow; it draws into the
    // toplevel's raster target at the scale selected by its owner.
    fn realized_scale_factor(&self) -> Result<crate::scaling::ScaleFactor, WidgetNativeError> {
        let Some(window) = self.get_window() else {
            if self.in_raster_toplevel() {
                return self
                    .containing_window()?
                    .map(|window| window.raster_scale_factor())
                    .ok_or(WidgetNativeError::MissingWindow);
            }
            return Err(WidgetNativeError::MissingWindow);
        };
        if window.is_destroyed() || window.get_display().is_closed() {
            return Err(WidgetNativeError::StaleOperation);
        }
        Ok(window.get_scale_factor())
    }

    /// GTK integer consumers receive the smallest positive integer covering the
    /// fractional ratio. Ratios outside gint are refused rather than truncated.
    pub fn get_integer_scale_factor(&self) -> Result<i32, WidgetNativeError> {
        let scale = self.get_scale_factor()?;
        i32::try_from(scale.numerator().div_ceil(scale.denominator()))
            .map_err(|_| coordinate_range())
    }

    /// Reconciles cached subtree scales, CSS contexts, layout damage and scale-factor
    /// notifications; a failed widget stays dirty for the next refresh.
    pub fn refresh_scale_subtree(&self) -> Result<(), WidgetNativeError> {
        self.ensure_ancestry_live()?;
        // Realization commits the flag before the window: the refresh that ends realization
        // compares the scale once the window is adopted.
        if self.get_realized() && self.get_window().is_none() {
            return Ok(());
        }
        for node in self.subtree()? {
            let widget = node.widget;
            let scale = widget.get_scale_factor()?;
            let observation = &widget.inner.scale_observation;
            if observation.scale.replace(scale) != scale {
                observation.dirty.set(true);
            }
            if !observation.dirty.get() {
                continue;
            }
            let integer = widget.get_integer_scale_factor()?;
            if let Some(context) = widget.retained_style_context() {
                context.set_scale(integer).map_err(WidgetStyleError::from)?;
            }
            widget.queue_resize()?;
            widget.queue_draw()?;
            if observation.notified.replace(integer) != integer {
                widget.notify_property("scale-factor");
            }
            if widget.is_destroyed() || widget.get_scale_factor()? != scale {
                continue;
            }
            observation.dirty.set(false);
            let previous = observation.fractional_notified.replace(scale);
            if previous != scale {
                let change = WidgetScaleChange {
                    widget: widget.clone(),
                    previous,
                    current: scale,
                };
                let signal = &observation.changed;
                signal.emit_in(
                    &change,
                    &signal.snapshot_ids(),
                    |_, ()| false,
                    || widget.is_destroyed() || widget.get_scale_factor().ok() != Some(scale),
                );
            }
        }
        Ok(())
    }

    pub fn connect_scale_changed(
        &self,
        callback: impl Fn(&WidgetScaleChange) + 'static,
    ) -> HandlerId {
        self.inner.scale_observation.changed.connect(callback)
    }

    pub fn disconnect_scale_changed(&self, handler: HandlerId) -> bool {
        self.inner.scale_observation.changed.disconnect(handler)
    }

    pub fn take_scale_error(&self) -> Option<WidgetNativeError> {
        self.inner.scale_observation.failure.borrow_mut().take()
    }

    // The explicit manager supplies GTK's default-screen authority. Associated
    // Window/Invisible screen identity is available before native realization.
    pub fn get_screen(
        &self,
        displays: &crate::gdk_desktop::GdkNativeDisplayManager,
    ) -> Result<Option<GdkNativeScreen>, WidgetError> {
        let root = self.get_toplevel()?;
        let associated = if root.is_toplevel() {
            root.inner.native.borrow().screen.clone()
        } else {
            None
        };
        Ok(associated.or_else(|| displays.get_default_screen()))
    }

    pub fn get_settings(
        &self,
        displays: &crate::gdk_desktop::GdkNativeDisplayManager,
    ) -> Result<Option<crate::settings::Settings>, WidgetScreenSettingsError> {
        let Some(screen) = self
            .get_screen(displays)
            .map_err(WidgetScreenSettingsError::Widget)?
        else {
            return Ok(None);
        };
        if screen.get_display().is_closed() {
            return Ok(None);
        }
        screen
            .get_settings()
            .map(Some)
            .map_err(WidgetScreenSettingsError::Settings)
    }

    pub async fn get_native_screen_description(
        &self,
    ) -> Result<crate::x11::X11Screen, WidgetNativeError> {
        Ok(self
            .native_or_parent_window()?
            .ok_or(WidgetNativeError::MissingWindow)?
            .get_screen()
            .await?)
    }

    pub(crate) async fn native_screen_for_widget(
        &self,
        display: &GdkNativeDisplay,
    ) -> Result<GdkNativeScreen, WidgetNativeError> {
        if display.is_closed() {
            return Err(WidgetNativeError::StaleOperation);
        }
        let Some(window) = self.native_or_parent_window()? else {
            if let Some(screen) = self.bound_native_screen()? {
                if screen.get_display() != display.identity() {
                    return Err(WidgetNativeError::WrongWindow);
                }
                return Ok(screen);
            }
            return Ok(display.get_default_screen());
        };
        if display.identity() != window.get_display() {
            return Err(WidgetNativeError::WrongWindow);
        }
        let native = window.get_screen().await?;
        (0..display.get_n_screens())
            .filter_map(|index| display.get_screen(index))
            .find(|screen| screen.get_root_window().id() == native.root)
            .ok_or(WidgetNativeError::StaleOperation)
    }

    pub async fn get_root_window(
        &self,
        display: &GdkNativeDisplay,
    ) -> Result<crate::x11::X11PeerWindow, WidgetNativeError> {
        Ok(self
            .native_screen_for_widget(display)
            .await?
            .get_root_window())
    }

    pub async fn is_composited(
        &self,
        display: &GdkNativeDisplay,
    ) -> Result<bool, WidgetNativeError> {
        Ok(self
            .native_screen_for_widget(display)
            .await?
            .is_composited())
    }

    // The explicit display supplies GTK's implicit default-screen service before realization;
    // preferences never recreate an existing native window.
    pub async fn set_visual(
        &self,
        display: &GdkNativeDisplay,
        visual: Option<&crate::gdk_desktop::GdkVisual>,
    ) -> Result<(), WidgetNativeError> {
        self.ensure_live()?;
        let preference =
            match visual {
                None => None,
                Some(visual) => {
                    let screen = self.visual_screen_for_widget(display).await?;
                    if visual.get_screen() != screen.identity() {
                        return Err(WidgetNativeError::WrongWindow);
                    }
                    if !screen.list_visuals().iter().any(|candidate| {
                        candidate.native_description() == visual.native_description()
                    }) {
                        return Err(GdkWindowError::UnsupportedVisual.into());
                    }
                    Some(WidgetVisualPreference {
                        visual: visual.clone(),
                        screen,
                    })
                }
            };
        let old = std::mem::replace(&mut self.inner.native.borrow_mut().visual, preference);
        drop(old);
        Ok(())
    }

    pub async fn get_visual_for_display(
        &self,
        display: &GdkNativeDisplay,
    ) -> Result<crate::x11::X11Visual, WidgetNativeError> {
        if display.is_closed() {
            return Err(WidgetNativeError::StaleOperation);
        }
        if let Some(window) = self.get_window().filter(|_| !self.get_has_window()) {
            if window.get_display() != display.identity() {
                return Err(WidgetNativeError::WrongWindow);
            }
            return Ok(window.get_visual().await?);
        }
        let screen = self.visual_screen_for_widget(display).await?;
        self.select_widget_visual(
            &screen.get_display(),
            screen.get_root_window().id(),
            screen.get_system_visual().native_description(),
        )
    }

    async fn visual_screen_for_widget(
        &self,
        display: &GdkNativeDisplay,
    ) -> Result<GdkNativeScreen, WidgetNativeError> {
        if display.is_closed() {
            return Err(WidgetNativeError::StaleOperation);
        }
        if let Some(screen) = self.bound_native_screen()? {
            if screen.get_display() != display.identity() {
                return Err(WidgetNativeError::WrongWindow);
            }
            return Ok(screen);
        }
        self.native_screen_for_widget(display).await
    }

    pub async fn get_visual(&self) -> Result<crate::x11::X11Visual, WidgetNativeError> {
        if let Some(window) = self.get_window().filter(|_| !self.get_has_window()) {
            return Ok(window.get_visual().await?);
        }
        if let Some(screen) = self.bound_native_screen()? {
            return self.select_widget_visual(
                &screen.get_display(),
                screen.get_root_window().id(),
                screen.get_system_visual().native_description(),
            );
        }
        let window = self
            .native_or_parent_window()?
            .ok_or(WidgetNativeError::MissingWindow)?;
        let screen = window.get_screen().await?;
        self.select_widget_visual(&window.get_display(), screen.root, screen.visual)
    }

    // The nearest ancestor preference for this screen wins over the system visual.
    fn select_widget_visual(
        &self,
        display: &GdkDisplay,
        root: u32,
        system: crate::x11::X11Visual,
    ) -> Result<crate::x11::X11Visual, WidgetNativeError> {
        if display.is_closed() {
            return Err(WidgetNativeError::StaleOperation);
        }
        let mut current = Some(self.clone());
        while let Some(widget) = current {
            widget.ensure_live()?;
            if let Some(preference) = &widget.inner.native.borrow().visual {
                if preference.screen.get_display() == *display
                    && preference.screen.get_root_window().id() == root
                {
                    return Ok(preference.visual.native_description());
                }
            }
            current = widget.checked_container_parent()?;
        }
        Ok(system)
    }

    // Native widgets share the toplevel clock: the root binding dispatches the subtree, an
    // explicit child binding keeps its draw target; later style contexts inherit it.
    fn connect_realized_frame_clock(&self) -> Result<(), WidgetNativeError> {
        let root = self.get_toplevel()?;
        // A raster toplevel's owner binds its clock to the raster target instead.
        if root.get_window().is_none() && root.in_raster_toplevel() {
            return Ok(());
        }
        let Some(clock) = root.realized_window()?.frame_clock_snapshot()? else {
            return Ok(());
        };
        let old = self.inner.frame.realized_clock.replace(Some(clock.clone()));
        drop(old);
        let is_root = root.shares_state_with(self);
        if !is_root && root.inner.frame.realized_clock.borrow().is_none() {
            root.connect_realized_frame_clock()?;
        }
        let self_bound = !is_root && self.inner.frame.binding.borrow().is_some();
        let owners = if self_bound {
            vec![root, self.clone()]
        } else {
            vec![root]
        };
        for owner in owners {
            let previous = owner
                .inner
                .frame
                .binding
                .borrow()
                .as_ref()
                .map(|binding| (binding.clock.clone(), binding.target.clone()));
            match previous {
                Some((previous, _)) if previous.same_object(&clock) => {}
                previous => {
                    owner.attach_frame_clock(&clock, previous.and_then(|(_, target)| target))?
                }
            }
        }
        self.synchronize_realized_style_clock(Some(&clock))?;
        self.synchronize_tick_clock()?;
        Ok(())
    }

    fn synchronize_realized_style_clock(
        &self,
        clock: Option<&crate::frame_pacing::GdkFrameClock>,
    ) -> Result<(), WidgetNativeError> {
        let Some(context) = self.retained_style_context() else {
            return Ok(());
        };
        let same = match (context.get_frame_clock(), clock) {
            (None, None) => true,
            (Some(previous), Some(clock)) => previous.same_object(clock),
            _ => false,
        };
        if !same {
            context.set_frame_clock(clock);
        }
        Ok(())
    }

    fn disconnect_realized_frame_clock(&self) -> Result<(), WidgetNativeError> {
        self.ensure_live()?;
        let Some(clock) = self.inner.frame.realized_clock.borrow_mut().take() else {
            return Ok(());
        };
        if let Some(owner) = self.frame_owner()? {
            if owner.shares_state_with(self) {
                if owner
                    .attached_frame_clock()
                    .is_some_and(|bound| bound.same_object(&clock))
                {
                    owner.detach_frame_clock();
                }
            } else {
                if let Some(binding) = owner.inner.frame.binding.borrow_mut().as_mut() {
                    binding.participants.remove(&self.inner.frame.owner);
                }
                owner.synchronize_bound_tick_clock()?;
            }
        }
        self.synchronize_realized_style_clock(None)
    }

    pub(super) fn tick_admitted_by(
        &self,
        owner: &WidgetState,
        clock: &crate::frame_pacing::GdkFrameClock,
    ) -> bool {
        if owner.inner.frame.realized_clock.borrow().is_some() {
            self.get_realized()
                && self
                    .inner
                    .frame
                    .realized_clock
                    .borrow()
                    .as_ref()
                    .is_some_and(|connected| connected.same_object(clock))
        } else {
            self.is_effectively_visible()
        }
    }

    pub async fn get_frame_clock(
        &self,
    ) -> Result<Option<crate::frame_pacing::GdkFrameClock>, WidgetNativeError> {
        self.ensure_live()?;
        if !self.get_realized() {
            return Ok(None);
        }
        let window = self.get_toplevel()?.realized_window()?;
        Ok(window.get_frame_clock().await?)
    }

    // Integer widget coordinates follow GTK's rounding-before-offset rule; unrealized widgets
    // report (-1, -1).
    pub async fn get_pointer(&self) -> Result<(i32, i32), WidgetNativeError> {
        if !self.get_realized() {
            return Ok((-1, -1));
        }
        let allocation = self.allocation();
        let has_window = self.get_has_window();
        let pointer = self.realized_window()?.get_pointer().await?;
        let integer = |value: f64| {
            let value = value.round();
            (value.is_finite() && value >= f64::from(i32::MIN) && value <= f64::from(i32::MAX))
                .then_some(value as i32)
                .ok_or_else(coordinate_range)
        };
        let (x, y) = (integer(pointer.x)?, integer(pointer.y)?);
        if has_window {
            return Ok((x, y));
        }
        match (x.checked_sub(allocation.x), y.checked_sub(allocation.y)) {
            (Some(x), Some(y)) => Ok((x, y)),
            _ => Err(coordinate_range()),
        }
    }

    // Disabled settings, destroyed bodies and absent windows make the bell a no-op.
    fn error_bell_window(&self) -> Result<Option<GdkWindow>, WidgetNativeError> {
        if self.is_destroyed()
            || self.get_window().is_none()
            || !self.setting_boolean(
                crate::settings::ERROR_BELL_SETTING,
                crate::settings::DEFAULT_ERROR_BELL,
            )
        {
            return Ok(None);
        }
        self.realized_window().map(Some)
    }

    pub async fn error_bell(&self) -> Result<Option<X11Request>, WidgetNativeError> {
        match self.error_bell_window()? {
            Some(window) => Ok(Some(window.beep().await?)),
            None => Ok(None),
        }
    }

    pub async fn get_native_events(&self) -> Result<crate::x11::X11EventMask, WidgetNativeError> {
        Ok(self.realized_window()?.get_native_events().await?)
    }

    pub async fn set_native_events(
        &self,
        events: crate::x11::X11EventMask,
    ) -> Result<X11Request, WidgetNativeError> {
        Ok(self.realized_window()?.set_native_events(events).await?)
    }

    pub async fn add_native_events(
        &self,
        events: crate::x11::X11EventMask,
    ) -> Result<X11Request, WidgetNativeError> {
        let window = self.realized_window()?;
        let old = window.get_native_events().await?;
        let merged = crate::x11::X11EventMask::from_bits(old.bits() | events.bits())
            .map_err(GdkWindowError::Native)?;
        Ok(window.set_native_events(merged).await?)
    }

    pub fn register_window(&self, window: GdkWindow) -> Result<(), WidgetNativeError> {
        self.ensure_live()?;
        if window.is_destroyed() || window.get_user_data().is_some() {
            return Err(WidgetNativeError::WrongWindow);
        }
        let owner = Rc::new(self.downgrade());
        let weak = owner.clone();
        let draw = window.connect_native_draw(move |draw| {
            let widget = weak.upgrade();
            async move {
                let Some(widget) = widget else {
                    draw.context.abort();
                    return;
                };
                let result = if widget.owns_registered_window(&draw.window) {
                    widget.draw_native_frame(&draw.context).await
                } else {
                    Err(WidgetNativeError::WrongWindow)
                };
                if let Err(error) = result {
                    let old = widget.inner.native.borrow_mut().draw_error.replace(error);
                    drop(old);
                    draw.context.abort();
                }
            }
        });
        window.set_user_data(Some(owner.clone()));
        if window.get_background_pattern().is_none() {
            self.sync_window_background_from_css(&window);
        }
        self.inner
            .native
            .borrow_mut()
            .registered
            .push(WidgetNativeRegistration {
                window,
                owner,
                draw,
            });
        Ok(())
    }

    pub(crate) fn sync_window_background_from_css(&self, window: &GdkWindow) {
        if window.is_destroyed() {
            return;
        }
        // Transparent child windows (e.g. Paned/Viewport panes) inherit the nearest
        // opaque ancestor's CSS background so X11 clears match the window theme instead
        // of defaulting to solid black.
        let mut current = Some(self.clone());
        while let Some(widget) = current {
            if let Ok(style) = widget.get_style_context()
                && let Ok(capture) = style.capture()
            {
                let bg = capture
                    .computed()
                    .background
                    .convert(crate::color::RgbProfile::Srgb)
                    .color
                    .to_pixel();
                if bg.alpha == u8::MAX {
                    let _ = window.set_background_pixel(Some(bg));
                    return;
                }
            }
            current = widget.container_parent();
        }
    }

    pub fn unregister_window(&self, window: &GdkWindow) -> Result<(), WidgetNativeError> {
        self.ensure_live()?;
        let retired = {
            let mut native = self.inner.native.borrow_mut();
            let index = native
                .registered
                .iter()
                .position(|current| current.window.shares_object_with(window))
                .ok_or(WidgetNativeError::WrongWindow)?;
            native.registered.remove(index)
        };
        retire_widget_windows(vec![retired]);
        Ok(())
    }

    pub(crate) fn owns_registered_window(&self, window: &GdkWindow) -> bool {
        self.inner
            .native
            .borrow()
            .registered
            .iter()
            .any(|registered| registered.window.shares_object_with(window))
    }
}

#[derive(Debug)]
pub enum WidgetBellError {
    Native(WidgetNativeError),
    MissingContext,
}

pub(super) struct WidgetBellBinding {
    context: crate::context::MainContext,
}

impl WidgetState {
    pub fn set_error_bell_context(
        &self,
        context: Option<crate::context::MainContext>,
    ) -> Result<(), WidgetError> {
        self.ensure_live()?;
        let binding = context.map(|context| Rc::new(WidgetBellBinding { context }));
        let old = self.inner.navigation.bell.replace(binding);
        drop(old);
        Ok(())
    }

    /// Queues a native bell on the explicit context without blocking key dispatch; a failed
    /// beep is kept for take_error_bell_error.
    pub fn request_error_bell(&self) -> Result<Option<crate::context::TaskId>, WidgetBellError> {
        let Some(window) = self.error_bell_window().map_err(WidgetBellError::Native)? else {
            return Ok(None);
        };
        let binding = self
            .inner
            .navigation
            .bell
            .borrow()
            .clone()
            .ok_or(WidgetBellError::MissingContext)?;
        let owner = self.downgrade();
        Ok(Some(binding.context.spawn_local(async move {
            if owner.upgrade().is_none_or(|widget| widget.is_destroyed()) {
                return;
            }
            if let Err(error) = window.beep().await {
                if let Some(widget) = owner.upgrade() {
                    let failure = WidgetBellError::Native(error.into());
                    let old = widget.inner.navigation.bell_error.replace(Some(failure));
                    drop(old);
                }
            }
        })))
    }

    pub fn take_error_bell_error(&self) -> Option<WidgetBellError> {
        self.inner.navigation.bell_error.borrow_mut().take()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WidgetScreenSettingsError {
    Widget(WidgetError),
    Settings(crate::settings::SettingsError),
}

impl std::fmt::Display for WidgetScreenSettingsError {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(output, "widget screen settings: {self:?}")
    }
}

impl std::error::Error for WidgetScreenSettingsError {}

pub(super) struct WidgetSettingsBinding {
    settings: crate::settings::Settings,
    handler: HandlerId,
}

impl Drop for WidgetSettingsBinding {
    fn drop(&mut self) {
        self.settings.disconnect(self.handler);
    }
}

impl WidgetState {
    pub fn set_settings(
        &self,
        settings: Option<crate::settings::Settings>,
    ) -> Result<(), WidgetError> {
        self.ensure_live()?;
        let binding = settings.map(|settings| {
            let weak = self.downgrade();
            let handler = settings.connect_changed(move |_| {
                if let Some(widget) = weak.upgrade() {
                    let _ = widget.dispatch_settings_changed();
                }
            });
            WidgetSettingsBinding { settings, handler }
        });
        let old = self.inner.navigation.settings.replace(binding);
        drop(old);
        self.dispatch_settings_changed()?;
        self.queue_resize()
    }

    // Application policy may be attached explicitly and inherited independently
    // of native screen lookup; headless controls consume this same authority.
    pub fn bound_settings(&self) -> Result<Option<crate::settings::Settings>, WidgetError> {
        self.ensure_ancestry_live()?;
        let mut current = Some(self.clone());
        while let Some(widget) = current {
            let bound = widget
                .inner
                .navigation
                .settings
                .borrow()
                .as_ref()
                .map(|binding| binding.settings.clone());
            if bound.is_some() {
                return Ok(bound);
            }
            current = widget.checked_container_parent()?;
        }
        Ok(None)
    }

    pub fn setting_boolean(&self, name: &str, default: bool) -> bool {
        match self.bound_setting(name) {
            Some(crate::settings::SettingValue::Boolean(value)) => value,
            _ => default,
        }
    }

    pub fn setting_integer(&self, name: &str, default: i64) -> i64 {
        match self.bound_setting(name) {
            Some(crate::settings::SettingValue::Integer(value)) => value,
            _ => default,
        }
    }

    fn bound_setting(&self, name: &str) -> Option<crate::settings::SettingValue> {
        self.bound_settings()
            .ok()
            .flatten()
            .and_then(|settings| settings.get(name).ok())
    }

    pub fn connect_settings_changed(
        &self,
        callback: impl Fn(&Option<crate::settings::Settings>) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.connect_live(&self.inner.navigation.settings_changed, callback)
    }

    pub fn disconnect_settings_changed(&self, id: HandlerId) -> bool {
        self.inner.navigation.settings_changed.disconnect(id)
    }

    fn dispatch_settings_changed(&self) -> Result<(), WidgetError> {
        for node in self.subtree()? {
            let widget = node.widget;
            if let Some(context) = widget.retained_style_context() {
                if let Err(error) = widget.synchronize_style_sources(&context) {
                    let old = widget.inner.styling.error.replace(Some(error));
                    drop(old);
                }
            }
            widget
                .inner
                .navigation
                .settings_changed
                .emit(&widget.bound_settings()?);
            if !widget.is_destroyed() {
                widget.queue_resize()?;
            }
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct WidgetInputPolicy {
    pub(super) events: Cell<crate::gdk_event::GdkEventMask>,
    devices: RefCell<
        Vec<(
            crate::gdk_device::WeakGdkDevice,
            crate::gdk_event::GdkEventMask,
        )>,
    >,
    enabled: RefCell<Vec<crate::gdk_device::WeakGdkDevice>>,
}

fn unsupported_device(error: &GdkWindowError) -> bool {
    matches!(
        error,
        GdkWindowError::UnsupportedDevice
            | GdkWindowError::UnboundCorePointer
            | GdkWindowError::Device(crate::gdk_device::GdkDeviceError::Unsupported)
    )
}

impl WidgetState {
    pub fn get_events(&self) -> crate::gdk_event::GdkEventMask {
        self.inner
            .controllers
            .borrow()
            .iter()
            .fold(self.inner.input_policy.events.get(), |mask, controller| {
                mask.union(controller.event_mask())
            })
    }

    pub fn set_events(
        &self,
        events: crate::gdk_event::GdkEventMask,
    ) -> Result<(), WidgetNativeError> {
        self.ensure_live()?;
        if self.get_realized() {
            return Err(WidgetNativeError::AlreadyRealized);
        }
        if self.inner.input_policy.events.replace(events) != events {
            self.notify_property("events");
        }
        Ok(())
    }

    fn check_input_device(
        &self,
        device: &crate::gdk_device::GdkDevice,
    ) -> Result<(), WidgetNativeError> {
        self.ensure_live()?;
        if device.is_retired() || device.get_display().is_closed() {
            return Err(WidgetNativeError::StaleOperation);
        }
        match self.get_display() {
            Ok(display) if display != device.get_display() => Err(WidgetNativeError::WrongWindow),
            Ok(_) | Err(WidgetNativeError::MissingWindow) => Ok(()),
            Err(error) => Err(error),
        }
    }

    pub fn get_device_events(
        &self,
        device: &crate::gdk_device::GdkDevice,
    ) -> Result<crate::gdk_event::GdkEventMask, WidgetNativeError> {
        self.check_input_device(device)?;
        Ok(self
            .inner
            .input_policy
            .devices
            .borrow()
            .iter()
            .find(|(owner, _)| owner.matches(device))
            .map_or(crate::gdk_event::GdkEventMask::default(), |(_, mask)| *mask))
    }

    fn commit_device_events(
        &self,
        device: &crate::gdk_device::GdkDevice,
        events: crate::gdk_event::GdkEventMask,
    ) -> Result<(), WidgetNativeError> {
        self.check_input_device(device)?;
        let mut devices = self.inner.input_policy.devices.borrow_mut();
        devices.retain(|(owner, _)| owner.is_alive());
        match devices.iter_mut().find(|(owner, _)| owner.matches(device)) {
            Some(entry) => entry.1 = events,
            None => devices.push((device.downgrade(), events)),
        }
        Ok(())
    }

    pub fn set_device_events(
        &self,
        device: &crate::gdk_device::GdkDevice,
        events: crate::gdk_event::GdkEventMask,
    ) -> Result<(), WidgetNativeError> {
        self.ensure_live()?;
        if self.get_realized() {
            return Err(WidgetNativeError::AlreadyRealized);
        }
        self.commit_device_events(device, events)
    }

    pub fn get_device_enabled(
        &self,
        device: &crate::gdk_device::GdkDevice,
    ) -> Result<bool, WidgetNativeError> {
        self.check_input_device(device)?;
        Ok(self
            .inner
            .input_policy
            .enabled
            .borrow()
            .iter()
            .any(|owner| owner.matches(device)))
    }

    // The widget's own window plus registered windows whose user data still names it.
    fn input_windows(&self) -> Result<Vec<GdkWindow>, WidgetNativeError> {
        let display = self.get_display()?;
        let native = self.inner.native.borrow();
        let mut windows = Vec::new();
        if native.has_window {
            windows.push(
                native
                    .window
                    .clone()
                    .ok_or(WidgetNativeError::MissingWindow)?,
            );
        }
        for registration in &native.registered {
            let window = &registration.window;
            if window.get_display() != display {
                return Err(WidgetNativeError::WrongWindow);
            }
            let owned = window
                .get_user_data()
                .and_then(|data| data.downcast::<WeakWidgetState>().ok())
                .is_some_and(|actual| Rc::ptr_eq(&actual, &registration.owner));
            if owned
                && !windows.iter().any(|old| {
                    old.native_window() == window.native_window()
                        && old.get_display() == window.get_display()
                })
            {
                windows.push(window.clone());
            }
        }
        Ok(windows)
    }

    /// Applies the logical, per-device and enabled-device interests to every input window;
    /// devices the backend cannot select are skipped.
    pub async fn synchronize_native_input(&self) -> Result<(), WidgetNativeError> {
        if !self.get_realized() {
            return Err(WidgetNativeError::NotRealized);
        }
        let windows = self.input_windows()?;
        let devices = self.inner.input_policy.devices.borrow().clone();
        let enabled = self.inner.input_policy.enabled.borrow().clone();
        let logical = self.get_events();
        for window in &windows {
            window.merge_event_mask(logical).await?;
            for (device, mask) in &devices {
                let Some(device) = device.upgrade() else {
                    continue;
                };
                match window
                    .set_device_events(&device, logical.union(*mask))
                    .await
                {
                    Err(error) if !unsupported_device(&error) => return Err(error.into()),
                    _ => {}
                }
            }
            for device in &enabled {
                let Some(device) = device.upgrade() else {
                    continue;
                };
                let mask = window.get_native_events().await?;
                match window.select_core_device_events(&device, mask).await {
                    Err(error) if !unsupported_device(&error) => return Err(error.into()),
                    _ => {}
                }
            }
        }
        Ok(())
    }

    pub async fn add_events(
        &self,
        events: crate::gdk_event::GdkEventMask,
    ) -> Result<(), WidgetNativeError> {
        self.ensure_live()?;
        let committed = self.inner.input_policy.events.get().union(events);
        self.inner.input_policy.events.set(committed);
        self.finish_input_change().await
    }

    pub async fn add_device_events(
        &self,
        device: &crate::gdk_device::GdkDevice,
        events: crate::gdk_event::GdkEventMask,
    ) -> Result<(), WidgetNativeError> {
        let merged = self.get_device_events(device)?.union(events);
        self.commit_device_events(device, merged)?;
        self.finish_input_change().await
    }

    // A realized widget applies the new interests before the events notification.
    async fn finish_input_change(&self) -> Result<(), WidgetNativeError> {
        let result = if self.get_realized() {
            self.synchronize_native_input().await
        } else {
            Ok(())
        };
        if !self.is_destroyed() {
            self.notify_property("events");
        }
        result
    }

    /// Matches the pinned membership quirk: enable and disable both append the device, so the
    /// getter records registration. The boolean controls the immediate native write.
    pub async fn set_device_enabled(
        &self,
        device: &crate::gdk_device::GdkDevice,
        enabled: bool,
    ) -> Result<(), WidgetNativeError> {
        self.check_input_device(device)?;
        {
            let mut registered = self.inner.input_policy.enabled.borrow_mut();
            registered.retain(|device| device.is_alive());
            registered.push(device.downgrade());
        }
        if !self.get_realized() {
            return Ok(());
        }
        for node in self.subtree()? {
            if !node.widget.get_realized() {
                continue;
            }
            for window in node.widget.input_windows()? {
                let mask = if enabled {
                    window.get_native_events().await?
                } else {
                    crate::x11::X11EventMask::from_bits(0).map_err(GdkWindowError::Native)?
                };
                match window.select_core_device_events(device, mask).await {
                    Err(error) if !unsupported_device(&error) => return Err(error.into()),
                    _ => {}
                }
            }
        }
        Ok(())
    }
}

// Two-phase signal: handlers, then after-handlers, each emission delivering to the members
// connected when it began. The newest emission's flag is the one stop requests set.
pub(super) struct WidgetLifecycleSignal<T> {
    normal: Signal<T>,
    after: Signal<T>,
    active: RefCell<Vec<Rc<Cell<bool>>>>,
}

impl<T> Default for WidgetLifecycleSignal<T> {
    fn default() -> Self {
        Self {
            normal: Signal::default(),
            after: Signal::default(),
            active: RefCell::default(),
        }
    }
}

impl<T> WidgetLifecycleSignal<T> {
    pub(super) fn connect(&self, after: bool, callback: impl Fn(&T) + 'static) -> HandlerId {
        (if after { &self.after } else { &self.normal }).connect(callback)
    }

    pub(super) fn disconnect(&self, id: HandlerId) -> bool {
        self.normal.disconnect(id) || self.after.disconnect(id)
    }

    pub(super) fn set_blocked(&self, id: HandlerId, blocked: bool) -> bool {
        self.normal.set_blocked(id, blocked) || self.after.set_blocked(id, blocked)
    }

    pub(super) fn disconnect_all(&self) {
        self.normal.disconnect_all();
        self.after.disconnect_all();
    }

    pub(super) fn stop(&self) -> bool {
        self.active
            .borrow()
            .last()
            .map(|stopped| stopped.set(true))
            .is_some()
    }

    pub(super) fn begin(&self) -> WidgetLifecycleEmission<'_, T> {
        let stopped = Rc::new(Cell::new(false));
        self.active.borrow_mut().push(stopped.clone());
        WidgetLifecycleEmission {
            signal: self,
            ids: [self.normal.snapshot_ids(), self.after.snapshot_ids()],
            stopped,
        }
    }
}

pub(super) struct WidgetLifecycleEmission<'a, T> {
    signal: &'a WidgetLifecycleSignal<T>,
    ids: [Vec<HandlerId>; 2],
    stopped: Rc<Cell<bool>>,
}

impl<T> WidgetLifecycleEmission<'_, T> {
    pub(super) fn emit(&self, after: bool, value: &T, interrupted: impl Fn() -> bool) {
        let done = || self.stopped.get() || interrupted();
        if done() {
            return;
        }
        let signal = if after {
            &self.signal.after
        } else {
            &self.signal.normal
        };
        signal.emit_in(value, &self.ids[usize::from(after)], |_, ()| false, done);
    }
}

impl<T> Drop for WidgetLifecycleEmission<'_, T> {
    fn drop(&mut self) {
        let mut active = self.signal.active.borrow_mut();
        if let Some(index) = active
            .iter()
            .rposition(|stopped| Rc::ptr_eq(stopped, &self.stopped))
        {
            active.remove(index);
        }
    }
}

// Native lifecycle signals follow GTK 3.24 RUN_FIRST except unrealize RUN_LAST; handler
// membership is captured before class dispatch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WidgetNativeLifecycleKind {
    Realize,
    Map,
    Unmap,
    Unrealize,
}

pub struct WidgetNativeLifecycle {
    pub widget: WidgetState,
    pub kind: WidgetNativeLifecycleKind,
    stopped: Rc<Cell<bool>>,
}

impl WidgetNativeLifecycle {
    pub fn stop_emission(&self) {
        self.stopped.set(true);
    }
}

#[derive(Default)]
pub(super) struct WidgetNativeLifecycleState {
    signals: [WidgetLifecycleSignal<WidgetNativeLifecycle>; WIDGET_NATIVE_LIFECYCLE_COUNT],
}

impl WidgetState {
    pub fn connect_native_lifecycle(
        &self,
        kind: WidgetNativeLifecycleKind,
        after: bool,
        callback: impl Fn(&WidgetNativeLifecycle) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.ensure_live()?;
        Ok(self.inner.native_lifecycle.signals[kind as usize].connect(after, callback))
    }

    pub fn disconnect_native_lifecycle(
        &self,
        kind: WidgetNativeLifecycleKind,
        id: HandlerId,
    ) -> bool {
        self.inner.native_lifecycle.signals[kind as usize].disconnect(id)
    }

    pub fn block_native_lifecycle(
        &self,
        kind: WidgetNativeLifecycleKind,
        id: HandlerId,
        blocked: bool,
    ) -> bool {
        self.inner.native_lifecycle.signals[kind as usize].set_blocked(id, blocked)
    }

    pub fn stop_native_lifecycle(&self, kind: WidgetNativeLifecycleKind) -> bool {
        self.inner.native_lifecycle.signals[kind as usize].stop()
    }

    fn native_emission(
        &self,
        kind: WidgetNativeLifecycleKind,
    ) -> (
        WidgetLifecycleEmission<'_, WidgetNativeLifecycle>,
        WidgetNativeLifecycle,
    ) {
        let emission = self.inner.native_lifecycle.signals[kind as usize].begin();
        let event = WidgetNativeLifecycle {
            widget: self.clone(),
            kind,
            stopped: emission.stopped.clone(),
        };
        (emission, event)
    }

    pub fn realize(&self) -> Result<(), WidgetNativeError> {
        self.ensure_live()?;
        if self.get_realized() {
            return Ok(());
        }
        if let Some(parent) = self.checked_container_parent()? {
            parent.realize()?;
        }
        self.ensure_style()?;
        if self.get_realized() {
            return Ok(());
        }
        let _body = self.capture_owned_body()?;
        let (emission, event) = self.native_emission(WidgetNativeLifecycleKind::Realize);
        let children = self.style_traversal();
        let realized = self.inner.class.realize(self);
        drop(children);
        match realized {
            Err(error) if self.raster_fallback(&error) => self.set_realized(true)?,
            result => result?,
        }
        emission.emit(false, &event, || self.is_destroyed());
        emission.emit(true, &event, || self.is_destroyed());
        if !self.is_destroyed() && self.get_realized() {
            self.realize_widget_shapes()?;
            if self.get_support_multidevice() {
                if let Some(window) = self.get_window() {
                    window.set_support_multidevice(true);
                }
            }
        }
        self.refresh_scale_subtree()?;
        self.connect_realized_frame_clock()?;
        self.queue_native_opacity();
        Ok(())
    }

    // A no-window clip uses its shared window's logical coordinates. Damage is
    // rounded outward at that window's scale; children are not recursively damaged.
    async fn invalidate_shared_mapping_clip(&self) -> Result<(), WidgetNativeError> {
        self.ensure_live()?;
        if self.get_has_window() {
            return Ok(());
        }
        let clip = self.clip();
        if clip.width <= 0 || clip.height <= 0 {
            return Ok(());
        }
        if self.in_raster_toplevel() {
            return Ok(self.queue_draw()?);
        }
        let window = self.realized_window()?;
        let logical = crate::geometry::PixelRect::new(
            i64::from(clip.x),
            i64::from(clip.y),
            clip.width as u32,
            clip.height as u32,
        )
        .map_err(|_| coordinate_range())?;
        let physical = window
            .get_scale_factor()
            .damage_rect(logical)
            .map_err(|_| coordinate_range())?;
        window.invalidate_rect(Some(physical), false).await?;
        if let Some(clock) = window.get_frame_clock().await? {
            clock
                .request_phase(crate::frame_pacing::GdkFramePhases::phase(
                    crate::frame_pacing::GdkFramePhase::Paint,
                ))
                .map_err(GdkWindowError::FrameClock)?;
        }
        Ok(())
    }

    pub async fn map(&self) -> Result<Option<X11Request>, WidgetNativeError> {
        self.ensure_live()?;
        if self.get_mapped() {
            return Ok(None);
        }
        self.ensure_ancestry_live()?;
        if !self.is_effectively_visible() {
            return Err(WidgetError::Hidden.into());
        }
        self.realize()?;
        if !self.in_raster_toplevel() {
            if self.is_toplevel() {
                self.synchronize_native_opacity().await?;
            }
            self.synchronize_native_input().await?;
        }
        let request = self
            .emit_native_async(WidgetNativeLifecycleKind::Map)
            .await?;
        // A map handler may destroy the widget; its teardown already ran and is no failure.
        if !self.is_destroyed() {
            self.invalidate_shared_mapping_clip().await?;
        }
        Ok(request)
    }

    pub async fn unmap(&self) -> Result<Option<X11Request>, WidgetNativeError> {
        self.ensure_live()?;
        if !self.get_mapped() {
            return Ok(None);
        }
        self.invalidate_shared_mapping_clip().await?;
        if let Some(service) = self.tooltip_service().map_err(WidgetNativeError::Tooltip)? {
            service.hide_for_widget(self);
        }
        self.emit_native_async(WidgetNativeLifecycleKind::Unmap)
            .await
    }

    pub async fn unrealize(&self) -> Result<Option<X11Request>, WidgetNativeError> {
        self.ensure_live()?;
        self.unrealize_widget_shapes()?;
        if !self.get_realized() {
            return Ok(None);
        }
        self.unmap().await?;
        self.disconnect_realized_frame_clock()?;
        self.emit_native_async(WidgetNativeLifecycleKind::Unrealize)
            .await
    }

    async fn emit_native_async(
        &self,
        kind: WidgetNativeLifecycleKind,
    ) -> Result<Option<X11Request>, WidgetNativeError> {
        let _body = self.capture_owned_body()?;
        let (emission, event) = self.native_emission(kind);
        let interrupted = || self.is_destroyed();
        let run_last = kind == WidgetNativeLifecycleKind::Unrealize;
        if run_last {
            emission.emit(false, &event, interrupted);
        }
        let request = if emission.stopped.get() || self.is_destroyed() {
            self.ensure_live()?;
            None
        } else {
            let class = &self.inner.class;
            let result = match kind {
                WidgetNativeLifecycleKind::Map => class.map(self).await,
                WidgetNativeLifecycleKind::Unmap => class.unmap(self).await,
                WidgetNativeLifecycleKind::Unrealize => class.unrealize(self).await,
                WidgetNativeLifecycleKind::Realize => unreachable!("realize is synchronous"),
            };
            match result {
                Err(error) if self.raster_fallback(&error) => self.raster_lifecycle(kind).await?,
                result => result?,
            }
        };
        if !run_last {
            emission.emit(false, &event, interrupted);
        }
        emission.emit(true, &event, interrupted);
        if run_last && !self.is_destroyed() && self.get_realized() {
            self.set_realized(false)?;
        }
        Ok(request)
    }

    // The windowless GtkContainer default below a raster toplevel: map sets the flag then maps
    // shown children, unmap clears it then unmaps them, unrealize unrealizes them.
    async fn raster_lifecycle(
        &self,
        kind: WidgetNativeLifecycleKind,
    ) -> Result<Option<X11Request>, WidgetNativeError> {
        let children = body_children(self.capture_owned_body()?)?;
        match kind {
            WidgetNativeLifecycleKind::Map => self.set_mapped(true)?,
            WidgetNativeLifecycleKind::Unmap => self.set_mapped(false)?,
            WidgetNativeLifecycleKind::Unrealize | WidgetNativeLifecycleKind::Realize => {}
        }
        for child in &children {
            match kind {
                WidgetNativeLifecycleKind::Map => {
                    if child.is_visible() && child.is_child_visible() && !child.get_mapped() {
                        Box::pin(child.map()).await?;
                    }
                }
                WidgetNativeLifecycleKind::Unmap => {
                    Box::pin(child.unmap()).await?;
                }
                WidgetNativeLifecycleKind::Unrealize => {
                    Box::pin(child.unrealize()).await?;
                }
                WidgetNativeLifecycleKind::Realize => {}
            }
        }
        if kind == WidgetNativeLifecycleKind::Unrealize {
            self.replace_native_window(None, false)?;
        }
        Ok(None)
    }
}

// Screen compositor changes reach the bound root's subtree children first.
#[derive(Default)]
pub(super) struct WidgetCompositingState {
    signal: WidgetLifecycleSignal<WidgetState>,
    failure: RefCell<Option<WidgetNativeError>>,
}

struct WidgetScreenObserver {
    screen: GdkNativeScreen,
    handlers: [HandlerId; 3],
}

impl Drop for WidgetScreenObserver {
    fn drop(&mut self) {
        for handler in self.handlers {
            self.screen.disconnect(handler);
        }
    }
}

impl WidgetState {
    fn observe_native_compositing(&self, screen: Option<&GdkNativeScreen>) {
        let next = screen.map(|screen| {
            let weak = self.downgrade();
            let composited = screen.connect_composited_changed(move |_| {
                if let Some(widget) = weak.upgrade().filter(|widget| !widget.is_destroyed()) {
                    if let Err(error) = widget.propagate_composited_changed() {
                        let old = widget.inner.compositing.failure.replace(Some(error));
                        drop(old);
                    }
                }
            });
            let weak = self.downgrade();
            let monitors = screen.connect_monitors_changed(move |_| {
                if let Some(widget) = weak.upgrade().filter(|widget| !widget.is_destroyed()) {
                    if let Err(error) = widget.refresh_scale_subtree() {
                        let old = widget.inner.scale_observation.failure.replace(Some(error));
                        drop(old);
                    }
                }
            });
            let weak = self.downgrade();
            let text = screen.connect_text_notify(move |_| {
                if let Some(widget) = weak.upgrade().filter(|widget| !widget.is_destroyed()) {
                    let error = widget.reset_style().err();
                    let old = widget.inner.styling.error.replace(error);
                    drop(old);
                }
            });
            WidgetScreenObserver {
                screen: screen.clone(),
                handlers: [composited, monitors, text],
            }
        });
        let old = std::mem::replace(&mut self.inner.native.borrow_mut().screen_observer, next);
        drop(old);
    }

    pub fn connect_composited_changed(
        &self,
        after: bool,
        callback: impl Fn(&WidgetState) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.ensure_live()?;
        Ok(self.inner.compositing.signal.connect(after, callback))
    }

    pub fn disconnect_composited_changed(&self, id: HandlerId) -> bool {
        self.inner.compositing.signal.disconnect(id)
    }

    pub fn block_composited_changed(&self, id: HandlerId, blocked: bool) -> bool {
        self.inner.compositing.signal.set_blocked(id, blocked)
    }

    pub fn stop_composited_changed(&self) -> bool {
        self.inner.compositing.signal.stop()
    }

    pub fn take_composited_error(&self) -> Option<WidgetNativeError> {
        self.inner.compositing.failure.borrow_mut().take()
    }

    // composited-changed is RUN_LAST: handlers, class, then after-handlers.
    pub fn emit_composited_changed(&self) -> Result<(), WidgetNativeError> {
        self.ensure_live()?;
        let emission = self.inner.compositing.signal.begin();
        let interrupted = || self.is_destroyed();
        emission.emit(false, self, interrupted);
        if emission.stopped.get() || interrupted() {
            return Ok(());
        }
        self.inner.class.composited_changed(self)?;
        emission.emit(true, self, interrupted);
        Ok(())
    }

    fn propagate_composited_changed(&self) -> Result<(), WidgetNativeError> {
        for node in self.subtree()?.into_iter().rev() {
            node.widget.queue_draw()?;
            node.widget.emit_composited_changed()?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WidgetParentLifecycleKind {
    ParentSet,
    HierarchyChanged,
    ScreenChanged,
}

const WIDGET_PARENT_LIFECYCLE_COUNT: usize = 3;

#[derive(Clone)]
pub struct WidgetParentEvent {
    pub widget: WidgetState,
    pub kind: WidgetParentLifecycleKind,
    pub previous_widget: Option<WidgetState>,
    pub previous_screen: Option<GdkNativeScreen>,
}

#[derive(Debug)]
pub enum WidgetParentError {
    Widget(WidgetError),
    Native(WidgetNativeError),
    Style(WidgetStyleError),
}

impl From<WidgetError> for WidgetParentError {
    fn from(value: WidgetError) -> Self {
        Self::Widget(value)
    }
}

impl std::fmt::Display for WidgetParentError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "widget parent transition: {self:?}")
    }
}

impl std::error::Error for WidgetParentError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(source) => Some(source),
            Self::Native(source) => Some(source),
            Self::Style(source) => Some(source),
        }
    }
}

impl WidgetParentError {
    /// For containers whose copyable errors carry only WidgetError: native and style failures
    /// of the parent transition collapse to HierarchyUnavailable.
    pub fn into_widget_error(self) -> WidgetError {
        match self {
            Self::Widget(error) => error,
            Self::Native(_) | Self::Style(_) => WidgetError::HierarchyUnavailable,
        }
    }
}

impl From<WidgetNativeError> for WidgetParentError {
    fn from(value: WidgetNativeError) -> Self {
        Self::Native(value)
    }
}

impl From<WidgetStyleError> for WidgetParentError {
    fn from(value: WidgetStyleError) -> Self {
        Self::Style(value)
    }
}

// anchored is GTK's priv->anchored: set when a toplevel is tagged, else only by hierarchy
// propagation, so a child added before the propagation reaches its parent is not anchored yet.
#[derive(Default)]
pub(super) struct WidgetParentLifecycleState {
    signals: [WidgetLifecycleSignal<WidgetParentEvent>; WIDGET_PARENT_LIFECYCLE_COUNT],
    pub(super) anchored: Cell<bool>,
}

// One _gtk_widget_propagate_hierarchy_changed: the toplevel and screen before the change and the
// screen after it, shared by every widget whose anchored state flips.
struct WidgetHierarchyChange {
    previous_toplevel: Option<WidgetState>,
    previous_screen: Option<GdkNativeScreen>,
    new_screen: Option<GdkNativeScreen>,
}

fn same_native_screen(first: Option<&GdkNativeScreen>, second: Option<&GdkNativeScreen>) -> bool {
    match (first, second) {
        (None, None) => true,
        (Some(old), Some(new)) => {
            old.get_display() == new.get_display() && old.get_root_window() == new.get_root_window()
        }
        _ => false,
    }
}

// Containers capture the transition before changing the parent link and publish it after their
// child records are observable; publish emits the GTK parent and hierarchy signals.
pub(crate) struct WidgetParentTransition {
    widget: WidgetState,
    previous_parent: Option<WidgetState>,
    previous_root: Option<WidgetState>,
    previous_screen: Option<GdkNativeScreen>,
    expected_parent: Option<WidgetState>,
    native_phase_required: bool,
}

impl WidgetParentTransition {
    /// Emits parent-set, hierarchy-changed and screen-changed for the committed parent; true
    /// means the caller must run complete_parent_native to realize and map the child.
    pub(crate) fn publish(self) -> Result<bool, WidgetParentError> {
        let widget = &self.widget;
        if self.expected_parent.is_none()
            && widget.is_visible()
            && widget.expansion_affects_parent()
        {
            if let Some(parent) = &self.previous_parent {
                parent.queue_compute_expand()?;
            }
        }
        let (set, unset) = match &self.expected_parent {
            Some(parent) => (
                parent.get_state_flags().bits() & WIDGET_PROPAGATED_STATE_MASK,
                0,
            ),
            None => (0, WidgetStateFlags::BACKDROP.0),
        };
        widget.propagate_state_flags(set, unset)?;
        if let Some(context) = widget.retained_style_context() {
            widget.synchronize_owned_style(&context)?;
        }
        widget.refresh_scale_subtree()?;
        widget.emit_parent_lifecycle(
            WidgetParentLifecycleKind::ParentSet,
            self.previous_parent.clone(),
            None,
        );
        // set_parent propagates under an anchored parent, unparent when the old parent's stored
        // flag (maybe cleared by an enclosing propagation) is set; a direct move recomputes.
        let propagate = match (&self.expected_parent, &self.previous_parent) {
            (Some(parent), previous) => parent.is_anchored() || previous.is_some(),
            (None, Some(previous)) => previous.is_anchored(),
            (None, None) => false,
        };
        if propagate {
            widget.propagate_hierarchy_changed(
                self.previous_root.clone(),
                self.previous_screen.clone(),
            )?;
        }
        if self.expected_parent.is_none() && !widget.get_realized() {
            widget.set_parent_window(None)?;
        }
        widget.notify_property("parent");
        let Some(parent) = &self.expected_parent else {
            return Ok(self.native_phase_required);
        };
        if self.native_phase_required || parent.get_realized() {
            return Ok(true);
        }
        if parent.is_visible() && widget.is_visible() {
            parent.queue_resize()?;
        }
        if widget.is_visible() && widget.expansion_affects_parent() {
            parent.queue_compute_expand()?;
        }
        Ok(false)
    }

    /// publish for synchronous adds and setters: a required native phase (realize under a
    /// realized parent, map under a mapped one, parent resize) completes before it returns.
    pub(crate) fn publish_now(self) -> Result<(), WidgetParentError> {
        let widget = self.widget.clone();
        let parented = self.expected_parent.is_some();
        if self.publish()? && parented {
            widget.finish_parent_native()?;
        }
        Ok(())
    }

    /// Runs gtk_widget_unparent's native teardown while the old parent still owns the child:
    /// parent damage, allocation reset to 1x1, then unrealize.
    pub(crate) async fn prepare_native_unparent(&mut self) -> Result<(), WidgetParentError> {
        let widget = self.widget.clone();
        if let Some(parent) = self
            .previous_parent
            .as_ref()
            .filter(|parent| parent.is_drawable())
        {
            let clip = widget.clip();
            parent.queue_draw_area(clip.x, clip.y, clip.width, clip.height)?;
        }
        widget.reset_unparent_allocation();
        if widget.get_realized() {
            if widget.keeps_windows_for_reparent() {
                widget.unmap().await?;
            } else {
                widget.unrealize().await?;
            }
        }
        self.native_phase_required = widget.get_realized();
        Ok(())
    }
}

/// Bound on one synchronous native phase; the display worker answers within milliseconds.
const SYNCHRONOUS_NATIVE_LIMIT: std::time::Duration = std::time::Duration::from_secs(2);

struct NativePhaseWake(std::thread::Thread);

impl std::task::Wake for NativePhaseWake {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

// Polls on this thread, parking until the worker finishing its native requests wakes it; no main
// context turns, so no other task runs. Raster subtrees are ready at once; None past the limit.
pub(crate) fn drive_native_phase<T>(future: impl std::future::Future<Output = T>) -> Option<T> {
    let deadline = std::time::Instant::now() + SYNCHRONOUS_NATIVE_LIMIT;
    let waker = std::task::Waker::from(Arc::new(NativePhaseWake(std::thread::current())));
    let mut context = std::task::Context::from_waker(&waker);
    let mut future = std::pin::pin!(future);
    loop {
        if let std::task::Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return Some(output);
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return None;
        }
        std::thread::park_timeout(deadline - now);
    }
}

/// A native phase that must finish once started, boxed so it can move to a main context.
pub(crate) type ResumableNativePhase<T> = std::pin::Pin<Box<dyn std::future::Future<Output = T>>>;

/// drive_native_phase for a phase that is never abandoned half done (a toplevel's map sets its
/// mapped flag before the X map request): past the limit the unfinished phase is handed back.
pub(crate) fn drive_resumable_native_phase<T>(
    mut phase: ResumableNativePhase<T>,
) -> Result<T, ResumableNativePhase<T>> {
    match drive_native_phase(phase.as_mut()) {
        Some(output) => Ok(output),
        None => Err(phase),
    }
}

// gtk_widget_reparent's in_reparent flag, raised while the old container removes the widget.
struct ReparentScope(WidgetState);

impl ReparentScope {
    fn enter(widget: &WidgetState) -> Self {
        widget.inner.native.borrow_mut().in_reparent = true;
        Self(widget.clone())
    }
}

impl Drop for ReparentScope {
    fn drop(&mut self) {
        self.0.inner.native.borrow_mut().in_reparent = false;
    }
}

impl WidgetState {
    /// Synchronous unrealize of gtk_widget_unparent/destroy: class hooks run in GTK order. On
    /// failure the subtree is forced unrealized and its windows destroyed via the worker queue.
    pub(super) fn finish_native_teardown<T, E>(
        &self,
        teardown: impl std::future::Future<Output = Result<T, E>>,
    ) {
        if !matches!(drive_native_phase(teardown), Some(Ok(_))) {
            self.force_native_retirement();
        }
    }

    /// Synchronous gtk_widget_set_parent native half, driven like finish_native_teardown; on
    /// failure or timeout the admitted child is forced unrealized and the error returned.
    pub(crate) fn finish_parent_native(&self) -> Result<(), WidgetParentError> {
        let error = match drive_native_phase(self.complete_parent_native()) {
            Some(Ok(())) => return Ok(()),
            Some(Err(error)) => error,
            None => WidgetNativeError::SynchronousTimeout.into(),
        };
        self.force_native_retirement();
        Err(error)
    }

    /// gtk_widget_set_child_visible's synchronous (bounded) map or unmap: the child ends mapped
    /// exactly when its parent is mapped and it is shown and child-visible.
    pub(crate) fn finish_child_visibility(&self) -> Result<(), WidgetParentError> {
        let Some(parent) = self.checked_container_parent()? else {
            return Ok(());
        };
        let target = parent.get_mapped() && self.is_visible() && self.is_child_visible();
        Ok(self.finish_mapping(target)?)
    }

    /// Maps or unmaps before returning, driven like finish_parent_native. A class error is
    /// returned as is; on timeout the subtree is forced unrealized (so unmapped) first.
    pub(super) fn finish_mapping(&self, map: bool) -> Result<(), WidgetNativeError> {
        let result = match (self.get_mapped(), map) {
            (false, true) => drive_native_phase(self.map()),
            (true, false) => drive_native_phase(self.unmap()),
            _ => return Ok(()),
        };
        match result {
            Some(result) => result.map(drop),
            None => {
                self.force_native_retirement();
                Err(WidgetNativeError::SynchronousTimeout)
            }
        }
    }

    fn force_native_retirement(&self) {
        let nodes = match self.subtree() {
            Ok(nodes) => nodes.into_iter().map(|node| node.widget).collect(),
            Err(_) => vec![self.clone()],
        };
        for widget in nodes.into_iter().rev() {
            let windows: Vec<GdkWindow> = widget
                .inner
                .native
                .borrow()
                .registered
                .iter()
                .map(|registered| registered.window.clone())
                .collect();
            for window in windows {
                drop(window.destroy_queued());
            }
            let _ = widget.replace_native_window(None, false);
            let _ = widget.set_mapped(false);
            let _ = widget.set_realized(false);
        }
    }

    // Inside gtk_widget_reparent a realized child is only unmapped, keeping its windows for the
    // new parent; below a raster toplevel it has no windows to move and is unrealized.
    fn keeps_windows_for_reparent(&self) -> bool {
        self.inner.native.borrow().in_reparent && !self.in_raster_toplevel()
    }
}

impl WidgetState {
    pub(crate) fn prepare_parent_transition(
        &self,
        parent: Option<&WidgetState>,
    ) -> Result<WidgetParentTransition, WidgetError> {
        if parent.is_none() {
            self.prepare_unparent_focus()?;
        }
        let root = self.get_toplevel()?;
        let previous_root = root.is_toplevel().then_some(root);
        let previous_screen = match &previous_root {
            Some(_) => self.toplevel_screen()?,
            None => None,
        };
        let mut transition = WidgetParentTransition {
            widget: self.clone(),
            previous_parent: self.checked_container_parent()?,
            previous_root,
            previous_screen,
            expected_parent: parent.cloned(),
            native_phase_required: self.get_realized(),
        };
        // gtk_widget_unparent unmaps and unrealizes a realized child before the container
        // releases it, below a native or a raster toplevel alike.
        if parent.is_none() && transition.native_phase_required {
            self.finish_native_teardown(transition.prepare_native_unparent());
            transition.native_phase_required = self.get_realized();
        } else if parent.is_none() && transition.previous_parent.is_some() {
            self.reset_unparent_allocation();
        }
        Ok(transition)
    }

    // gtk_widget_unparent keeps the position and resets the size to 1x1 whether or not the
    // child was realized, forcing a new allocation under the next parent.
    fn reset_unparent_allocation(&self) {
        self.bump_layout_revision();
        let mut allocation = self.allocation();
        allocation.width = 1;
        allocation.height = 1;
        self.inner.allocation.set(allocation);
    }

    /// The native half of gtk_widget_set_parent: realize under a realized parent, map under a
    /// mapped one, then queue the parent's resize and expand recomputation.
    pub async fn complete_parent_native(&self) -> Result<(), WidgetParentError> {
        let parent = self
            .checked_container_parent()?
            .ok_or(WidgetError::HierarchyUnavailable)?;
        if parent.get_realized() {
            self.realize()?;
        }
        if parent.is_visible() && self.is_visible() {
            if self.is_child_visible() && parent.get_mapped() {
                self.map().await?;
            }
            parent.queue_resize()?;
        }
        if self.is_visible() && self.expansion_affects_parent() {
            parent.queue_compute_expand()?;
        }
        Ok(())
    }

    /// gtk_widget_set_parent for custom containers: claims the link, publishes the parent
    /// transition and realizes/maps the child under a realized/mapped parent before returning.
    pub fn set_parent(&self, parent: &WidgetState) -> Result<(), WidgetParentError> {
        self.attach_direct_parent(parent)?.publish_now()
    }

    /// Like set_parent, then awaits the child's realize and map under a realized parent.
    pub async fn set_parent_async(&self, parent: &WidgetState) -> Result<(), WidgetParentError> {
        if self.attach_direct_parent(parent)?.publish()? {
            self.complete_parent_native().await?;
        }
        Ok(())
    }

    fn attach_direct_parent(
        &self,
        parent: &WidgetState,
    ) -> Result<WidgetParentTransition, WidgetParentError> {
        let transition = self.prepare_parent_transition(Some(parent))?;
        self.claim_container_parent(parent.inner.direct_child_owner, parent)?;
        Ok(transition)
    }

    /// gtk_widget_unparent for a set_parent link (no parent is a no-op); children admitted by a
    /// concrete container class refuse and must be removed through that class.
    pub fn unparent(&self) -> Result<(), WidgetParentError> {
        let Some(owner) = self.direct_parent_owner()? else {
            return Ok(());
        };
        let transition = self.prepare_parent_transition(None)?;
        self.release_unparented(owner, transition)
    }

    /// Like unparent, but first queues parent damage, resets the allocation to 1x1 and awaits
    /// unrealize of a realized child, as gtk_widget_unparent does before clearing the link.
    pub async fn unparent_async(&self) -> Result<(), WidgetParentError> {
        let Some(owner) = self.direct_parent_owner()? else {
            return Ok(());
        };
        let mut transition = self.prepare_parent_transition(None)?;
        transition.prepare_native_unparent().await?;
        self.release_unparented(owner, transition)
    }

    fn direct_parent_owner(&self) -> Result<Option<OwnerId>, WidgetParentError> {
        self.ensure_live()?;
        let Some(parent) = self.checked_container_parent()? else {
            return Ok(None);
        };
        let owner = parent.inner.direct_child_owner;
        let direct = self
            .inner
            .container_parent
            .borrow()
            .as_ref()
            .is_some_and(|claim| claim.owner == owner);
        if direct {
            Ok(Some(owner))
        } else {
            Err(WidgetError::ParentMismatch.into())
        }
    }

    fn release_unparented(
        &self,
        owner: OwnerId,
        transition: WidgetParentTransition,
    ) -> Result<(), WidgetParentError> {
        let parent = self.checked_container_parent()?;
        let resize = parent
            .as_ref()
            .filter(|parent| self.is_visible() && parent.is_visible());
        if let Some(parent) = resize {
            parent.queue_resize()?;
        }
        self.release_container_parent(owner);
        transition.publish()?;
        Ok(())
    }

    // Destruction releases a set_parent link the way gtk_widget_dispose removes the child.
    pub(super) fn release_direct_parent_on_destroy(&self) {
        if matches!(self.direct_parent_owner(), Ok(Some(_))) {
            let _ = self.unparent();
        }
    }

    /// _gtk_widget_propagate_screen_changed: emits screen-changed with the previous screen on
    /// this widget and every descendant in pre-order.
    pub(crate) fn propagate_screen_changed(
        &self,
        previous: Option<GdkNativeScreen>,
    ) -> Result<(), WidgetError> {
        for node in self.subtree()? {
            node.widget.emit_parent_lifecycle(
                WidgetParentLifecycleKind::ScreenChanged,
                None,
                previous.clone(),
            );
        }
        Ok(())
    }

    /// gtk_widget_get_screen of an anchored widget: its toplevel's screen; a GtkWindow has its
    /// environment's default screen until one is bound. No toplevel or no display gives None.
    pub(crate) fn toplevel_screen(&self) -> Result<Option<GdkNativeScreen>, WidgetError> {
        let root = self.get_toplevel()?;
        if !root.is_toplevel() {
            return Ok(None);
        }
        let window = root.inner.window.borrow().clone();
        match window.and_then(|window| window.upgrade()) {
            Some(window) => Ok(window.get_screen()),
            None => root
                .bound_native_screen()
                .map_err(|_| WidgetError::HierarchyUnavailable),
        }
    }

    fn is_anchored(&self) -> bool {
        self.inner.parent_lifecycle.anchored.get()
    }

    // The anchored state GTK computes in the recursion: a toplevel, or a child of an anchored
    // parent (the parent's stored flag, not its chain).
    fn computed_anchored(&self) -> Result<bool, WidgetError> {
        if self.is_toplevel() {
            return Ok(true);
        }
        Ok(self
            .checked_container_parent()?
            .is_some_and(|parent| parent.is_anchored()))
    }

    /// _gtk_widget_propagate_hierarchy_changed: a widget whose anchored state flips stores it,
    /// emits hierarchy-changed (then screen-changed if it differs) and recurses into its children.
    pub(crate) fn propagate_hierarchy_changed(
        &self,
        previous_toplevel: Option<WidgetState>,
        previous_screen: Option<GdkNativeScreen>,
    ) -> Result<(), WidgetError> {
        let new_screen = if self.computed_anchored()? {
            self.toplevel_screen()?
        } else {
            None
        };
        self.propagate_anchored(&WidgetHierarchyChange {
            previous_toplevel,
            previous_screen,
            new_screen,
        })
    }

    fn propagate_anchored(&self, change: &WidgetHierarchyChange) -> Result<(), WidgetError> {
        if self.is_destroyed() {
            return Ok(());
        }
        let anchored = self.computed_anchored()?;
        if self.inner.parent_lifecycle.anchored.replace(anchored) == anchored {
            return Ok(());
        }
        self.emit_parent_lifecycle(
            WidgetParentLifecycleKind::HierarchyChanged,
            change.previous_toplevel.clone(),
            None,
        );
        if !same_native_screen(change.previous_screen.as_ref(), change.new_screen.as_ref()) {
            self.emit_parent_lifecycle(
                WidgetParentLifecycleKind::ScreenChanged,
                None,
                change.previous_screen.clone(),
            );
        }
        if self.is_destroyed() {
            return Ok(());
        }
        let Some(body) = self.capture_owned_body()? else {
            return Ok(());
        };
        let children = body
            .all_children()
            .map_err(|_| WidgetError::HierarchyUnavailable)?;
        for child in children {
            child.widget_state().propagate_anchored(change)?;
        }
        Ok(())
    }

    pub fn connect_parent_lifecycle(
        &self,
        kind: WidgetParentLifecycleKind,
        after: bool,
        callback: impl Fn(&WidgetParentEvent) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.ensure_live()?;
        Ok(self.inner.parent_lifecycle.signals[kind as usize].connect(after, callback))
    }

    pub fn disconnect_parent_lifecycle(
        &self,
        kind: WidgetParentLifecycleKind,
        id: HandlerId,
    ) -> bool {
        self.inner.parent_lifecycle.signals[kind as usize].disconnect(id)
    }

    pub fn stop_parent_lifecycle(&self, kind: WidgetParentLifecycleKind) -> bool {
        self.inner.parent_lifecycle.signals[kind as usize].stop()
    }

    // parent-set is RUN_FIRST; hierarchy-changed and screen-changed are RUN_LAST.
    fn emit_parent_lifecycle(
        &self,
        kind: WidgetParentLifecycleKind,
        previous_widget: Option<WidgetState>,
        previous_screen: Option<GdkNativeScreen>,
    ) {
        if kind == WidgetParentLifecycleKind::ScreenChanged && previous_screen.is_some() {
            self.retire_cached_text_context();
        }
        let event = WidgetParentEvent {
            widget: self.clone(),
            kind,
            previous_widget,
            previous_screen,
        };
        let emission = self.inner.parent_lifecycle.signals[kind as usize].begin();
        let interrupted = || self.is_destroyed();
        let class = || match kind {
            WidgetParentLifecycleKind::ParentSet => self.inner.class.parent_set(&event),
            WidgetParentLifecycleKind::HierarchyChanged => {
                self.inner.class.hierarchy_changed(&event)
            }
            WidgetParentLifecycleKind::ScreenChanged => self.inner.class.screen_changed(&event),
        };
        if kind == WidgetParentLifecycleKind::ParentSet {
            self.notify_action_groups_changed();
            class();
        }
        emission.emit(false, &event, interrupted);
        if kind != WidgetParentLifecycleKind::ParentSet && !emission.stopped.get() {
            class();
        }
        emission.emit(true, &event, interrupted);
    }
}

/// Failure of gtk_widget_reparent: the precondition, the old container's removal, the new
/// container's addition, or the native realize, map and window moves.
#[derive(Debug)]
pub enum WidgetReparentError {
    Widget(WidgetError),
    /// The widget has no parent to move from.
    NotParented,
    /// The new parent is not a container that admits children.
    NotContainer,
    Removal(crate::widget_object::WidgetChildRemovalError),
    Addition(crate::widget_object::WidgetChildAdditionError),
    Parent(WidgetParentError),
    Native(WidgetNativeError),
}

impl std::fmt::Display for WidgetReparentError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "widget reparent: {self:?}")
    }
}

impl std::error::Error for WidgetReparentError {}

impl From<WidgetError> for WidgetReparentError {
    fn from(value: WidgetError) -> Self {
        Self::Widget(value)
    }
}

impl From<WidgetNativeError> for WidgetReparentError {
    fn from(value: WidgetNativeError) -> Self {
        Self::Native(value)
    }
}

impl From<GdkWindowError> for WidgetReparentError {
    fn from(value: GdkWindowError) -> Self {
        Self::Native(WidgetNativeError::Native(value))
    }
}

impl WidgetState {
    /// gtk_widget_reparent: container removal, addition to new_parent and a parent notify; with
    /// both realized it is only unmapped and its windows move, otherwise it is unrealized first.
    pub async fn reparent(&self, new_parent: &WidgetState) -> Result<(), WidgetReparentError> {
        self.ensure_live()?;
        new_parent.ensure_live()?;
        let parent = self
            .checked_container_parent()?
            .ok_or(WidgetReparentError::NotParented)?;
        let container = new_parent
            .capture_container_body()?
            .ok_or(WidgetReparentError::NotContainer)?;
        if parent.shares_state_with(new_parent) {
            return Ok(());
        }
        let body = self.capture_owning_body()?;
        let in_reparent = self.get_realized() && new_parent.get_realized();
        let old_window = self.get_parent_window()?;
        if in_reparent {
            self.unmap().await?;
        } else if self.get_realized() {
            self.unrealize().await?;
        }
        let removed = {
            let _reparent = in_reparent.then(|| ReparentScope::enter(self));
            body.remove_from_parent()
        };
        removed.map_err(WidgetReparentError::Removal)?;
        container
            .add_child(&body)
            .map_err(WidgetReparentError::Addition)?;
        self.complete_parent_native()
            .await
            .map_err(WidgetReparentError::Parent)?;
        if in_reparent {
            if let (Some(old_window), Some(new_window)) = (old_window, self.get_parent_window()?) {
                self.reparent_subwindows(&old_window, &new_window).await?;
                self.reparent_fixup_child(&new_window)?;
            }
        }
        self.notify_property("parent");
        Ok(())
    }

    // gtk_widget_reparent_subwindows: the old parent window's children owned by this widget, or
    // for a windowless widget by it or a descendant, move to the new window at 0,0.
    async fn reparent_subwindows(
        &self,
        old_window: &GdkWindow,
        new_window: &GdkWindow,
    ) -> Result<(), WidgetReparentError> {
        let has_window = self.get_has_window();
        for window in old_window.get_children().await? {
            let owner = window
                .get_user_data()
                .and_then(|data| data.downcast::<WeakWidgetState>().ok())
                .and_then(|owner| owner.upgrade());
            let Some(owner) = owner else {
                continue;
            };
            let owned =
                owner.shares_state_with(self) || (!has_window && owner.is_ancestor(self)?);
            if owned {
                window.reparent(new_window, 0.0, 0.0).await?;
            }
        }
        Ok(())
    }

    // gtk_widget_reparent_fixup_child: windowless widgets and their windowless descendants now
    // draw on the new parent window.
    fn reparent_fixup_child(&self, window: &GdkWindow) -> Result<(), WidgetReparentError> {
        if self.get_has_window() {
            return Ok(());
        }
        self.replace_native_window(Some(window.clone()), false)?;
        let Some(body) = self.capture_owned_body()? else {
            return Ok(());
        };
        for child in body.all_children()? {
            child.widget_state().reparent_fixup_child(window)?;
        }
        Ok(())
    }
}
