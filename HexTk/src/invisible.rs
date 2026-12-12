//! Module: hex_toolkit.invisible
//! Purpose: Own an explicitly selected screen and a real hidden InputOnly native window.
//! Created: 2026-10-27
//! Architecture: An actual non-Window Widget root owns temporary X11 input resources,
//! mapping and screen-recreation requests through the shared safe worker. No graphical
//! window is substituted. GTK3.24.52 gtkinvisible.c supplies lifecycle order. Running and
//! unconsumed creates are retired by the owning worker.

use crate::gdk_desktop::{GdkNativeDisplay, GdkNativeScreen};
use crate::gdk_window::{GdkWindow, GdkWindowDisplay};
use crate::signal::{HandlerId, Signal};
use crate::widget::{WidgetClass, WidgetError, WidgetNativeError, WidgetState};
use crate::widget_object::{OwnedWidget, WidgetObject};
use crate::x11::{X11Request, X11WindowGeometry};
use crate::x11_worker::X11DetachedOperation;
use std::cell::RefCell;
use std::rc::{Rc, Weak};

const INVISIBLE_NATIVE_POSITION: i16 = -100;
const INVISIBLE_NATIVE_EXTENT: u16 = 10;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InvisibleErrorKind {
    Widget,
    Native,
    WrongScreen,
    Stale,
}

#[derive(Debug)]
pub struct InvisibleError {
    pub kind: InvisibleErrorKind,
    source: Option<Box<dyn std::error::Error>>,
}

impl InvisibleError {
    fn new(kind: InvisibleErrorKind) -> Self {
        Self { kind, source: None }
    }

    fn source_error(kind: InvisibleErrorKind, error: impl std::error::Error + 'static) -> Self {
        Self {
            kind,
            source: Some(Box::new(error)),
        }
    }

    fn native(error: impl std::error::Error + 'static) -> Self {
        Self::source_error(InvisibleErrorKind::Native, error)
    }
}

impl std::fmt::Display for InvisibleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invisible widget: {:?}", self.kind)
    }
}

impl std::error::Error for InvisibleError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source.as_deref()
    }
}

impl From<WidgetError> for InvisibleError {
    fn from(error: WidgetError) -> Self {
        Self::source_error(InvisibleErrorKind::Widget, error)
    }
}

impl From<WidgetNativeError> for InvisibleError {
    fn from(error: WidgetNativeError) -> Self {
        Self::native(error)
    }
}

/// Payload of the screen notification.
pub struct InvisibleScreenChange {
    pub previous: GdkNativeScreen,
    pub current: GdkNativeScreen,
}

struct Inner {
    widget: WidgetState,
    display: GdkNativeDisplay,
    backend: GdkWindowDisplay,
    screen: RefCell<GdkNativeScreen>,
    changed: Signal<InvisibleScreenChange>,
    cleanup: RefCell<Option<X11DetachedOperation>>,
    failure: RefCell<Option<InvisibleError>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(window) = self.widget.get_window() {
            let _ = window.destroy_queued();
        }
    }
}

#[derive(Clone)]
pub struct Invisible(Rc<Inner>);

#[derive(Clone)]
pub(crate) struct WeakInvisible(Weak<Inner>);

impl WeakInvisible {
    fn upgrade(&self) -> Option<Invisible> {
        self.0.upgrade().map(Invisible)
    }

    pub(crate) fn matches(&self, widget: &WidgetState) -> bool {
        self.upgrade()
            .is_some_and(|owner| owner.widget().shares_state_with(widget))
    }

    pub(crate) fn matches_screen(&self, screen: Option<&GdkNativeScreen>) -> bool {
        self.upgrade()
            .zip(screen)
            .is_some_and(|(owner, screen)| same_screen(&owner.get_screen(), screen))
    }
}

struct InvisibleClass(WeakInvisible);

impl WidgetClass for InvisibleClass {
    fn realize(&self, widget: &WidgetState) -> Result<(), WidgetNativeError> {
        if !self.0.matches(widget) {
            return Err(WidgetNativeError::WrongWindow);
        }
        widget.realize_adopted_window()
    }

    fn destroy(&self, _widget: &WidgetState) {
        if let Some(owner) = self.0.upgrade() {
            if let Some(window) = owner.widget().get_window() {
                owner.retain_cleanup(&window);
            }
        }
    }
}

fn same_screen(left: &GdkNativeScreen, right: &GdkNativeScreen) -> bool {
    left.get_display() == right.get_display() && left.get_root_window() == right.get_root_window()
}

/// Whether the screen is one of the open display's screens.
fn display_has_screen(display: &GdkNativeDisplay, screen: &GdkNativeScreen) -> bool {
    !display.is_closed()
        && display.identity() == screen.get_display()
        && (0..display.get_n_screens())
            .filter_map(|index| display.get_screen(index))
            .any(|candidate| same_screen(&candidate, screen))
}

impl Invisible {
    pub async fn new(display: &GdkNativeDisplay) -> Result<Self, InvisibleError> {
        let screen = display.get_default_screen();
        Self::new_for_screen(display, &screen).await
    }

    pub async fn new_for_screen(
        display: &GdkNativeDisplay,
        screen: &GdkNativeScreen,
    ) -> Result<Self, InvisibleError> {
        if !display_has_screen(display, screen) {
            return Err(InvisibleError::new(InvisibleErrorKind::WrongScreen));
        }
        let backend = GdkWindowDisplay::from_native(display).map_err(InvisibleError::native)?;
        let types = crate::widget_path::WidgetPathTypes::new();
        let style_error = |error| InvisibleError::source_error(InvisibleErrorKind::Widget, error);
        let base = crate::widget::WidgetStyleClass::new(&types, "GtkWidget", "widget", None)
            .map_err(style_error)?;
        let metadata =
            crate::widget::WidgetStyleClass::new(&types, "GtkInvisible", "widget", Some(&base))
                .map_err(style_error)?;
        let owner = Self(Rc::new_cyclic(|weak| Inner {
            widget: WidgetState::with_style_class(
                Rc::new(InvisibleClass(WeakInvisible(weak.clone()))),
                metadata,
            ),
            display: display.clone(),
            backend,
            screen: RefCell::new(screen.clone()),
            changed: Signal::new(),
            cleanup: RefCell::new(None),
            failure: RefCell::new(None),
        }));
        let widget = owner.widget();
        widget.tag_invisible_root(WeakInvisible(Rc::downgrade(&owner.0)))?;
        widget.set_has_window(true)?;
        widget.bind_native_screen(Some(screen))?;
        let weak = WeakInvisible(Rc::downgrade(&owner.0));
        widget.set_owned_body_capture(move || weak.upgrade().map(OwnedWidget::new))?;
        owner.realize().await?;
        Ok(owner)
    }

    pub fn widget(&self) -> WidgetState {
        self.0.widget.clone()
    }

    pub fn get_screen(&self) -> GdkNativeScreen {
        self.0.screen.borrow().clone()
    }

    pub fn property_screen(&self) -> GdkNativeScreen {
        self.get_screen()
    }

    /// Create the InputOnly window under the parent window or the screen root. A window
    /// created after the widget was destroyed, realized or moved to another screen is retired.
    pub async fn realize(&self) -> Result<GdkWindow, InvisibleError> {
        let widget = self.widget();
        widget.ensure_live()?;
        if widget.get_realized() {
            return widget
                .get_window()
                .filter(|window| !window.is_destroyed())
                .ok_or_else(|| InvisibleError::new(InvisibleErrorKind::Stale));
        }
        let screen = self.get_screen();
        let parent = match widget.get_parent_window()? {
            Some(parent) => {
                if parent.get_display() != screen.get_display() {
                    return Err(InvisibleError::new(InvisibleErrorKind::WrongScreen));
                }
                let geometry = parent
                    .get_geometry()
                    .await
                    .map_err(InvisibleError::native)?;
                if geometry.native.root != screen.get_root_window() {
                    return Err(InvisibleError::new(InvisibleErrorKind::WrongScreen));
                }
                geometry.native.window
            }
            None => screen.get_root_window(),
        };
        let events = widget.get_events();
        let geometry = X11WindowGeometry {
            x: INVISIBLE_NATIVE_POSITION,
            y: INVISIBLE_NATIVE_POSITION,
            width: INVISIBLE_NATIVE_EXTENT,
            height: INVISIBLE_NATIVE_EXTENT,
        };
        let window = self
            .0
            .backend
            .create_input_only_with_events(
                parent,
                geometry,
                events,
                crate::scaling::ScaleFactor::default(),
            )
            .await
            .map_err(InvisibleError::native)?;
        let admission = (|| -> Result<(), InvisibleError> {
            if widget.is_destroyed()
                || widget.get_realized()
                || !same_screen(&self.get_screen(), &screen)
            {
                return Err(InvisibleError::new(InvisibleErrorKind::Stale));
            }
            widget.set_window(Some(window.clone()))?;
            widget.register_window(window.clone())?;
            widget.realize()?;
            Ok(())
        })();
        if let Err(error) = admission {
            self.retain_cleanup(&window);
            return Err(error);
        }
        Ok(window)
    }

    /// gtk_invisible_set_screen: unrealize, change screen, propagate screen-changed, notify, then
    /// recreate a realized window; returns the previous window's unrealize request.
    pub async fn set_screen(
        &self,
        screen: &GdkNativeScreen,
    ) -> Result<Option<X11Request>, InvisibleError> {
        self.widget().ensure_live()?;
        let previous = self.get_screen();
        if same_screen(&previous, screen) {
            return Ok(None);
        }
        if !display_has_screen(&self.0.display, screen) {
            return Err(InvisibleError::new(InvisibleErrorKind::WrongScreen));
        }
        let realized = self.widget().get_realized();
        let request = if realized {
            self.widget().unrealize().await?
        } else {
            None
        };
        self.0.screen.replace(screen.clone());
        self.widget().bind_native_screen(Some(screen))?;
        self.widget()
            .propagate_screen_changed(Some(previous.clone()))?;
        self.notify_screen(previous, screen);
        if realized {
            self.realize().await?;
        }
        Ok(request)
    }

    /// Property setter: as set_screen, but notifies even when the screen is unchanged.
    pub async fn set_property_screen(
        &self,
        screen: &GdkNativeScreen,
    ) -> Result<Option<X11Request>, InvisibleError> {
        if !same_screen(&self.get_screen(), screen) {
            return self.set_screen(screen).await;
        }
        self.widget().ensure_live()?;
        self.notify_screen(screen.clone(), screen);
        Ok(None)
    }

    fn notify_screen(&self, previous: GdkNativeScreen, current: &GdkNativeScreen) {
        self.widget().notify_property("screen");
        self.0.changed.emit(&InvisibleScreenChange {
            previous,
            current: current.clone(),
        });
    }

    pub async fn show(&self) -> Result<Option<X11Request>, InvisibleError> {
        if !self.widget().get_realized() {
            self.realize().await?;
        }
        self.widget().set_visible(true)?;
        Ok(self.widget().map().await?)
    }

    pub async fn hide(&self) -> Result<Option<X11Request>, InvisibleError> {
        let request = self.widget().unmap().await?;
        self.widget().set_visible(false)?;
        Ok(request)
    }

    pub async fn destroy(&self) -> Result<Option<X11Request>, InvisibleError> {
        self.widget().destroy();
        let operation = self.0.cleanup.borrow_mut().take();
        match operation {
            Some(operation) => match operation.await.map_err(InvisibleError::native)? {
                crate::x11_worker::X11OperationResult::Destroyed(request) => Ok(Some(request)),
                _ => Err(InvisibleError::new(InvisibleErrorKind::Native)),
            },
            None => self.take_error().map_or(Ok(None), Err),
        }
    }

    fn retain_cleanup(&self, window: &GdkWindow) {
        match window.destroy_queued() {
            Ok(operation) => {
                if operation.is_some() {
                    *self.0.cleanup.borrow_mut() = operation;
                }
            }
            Err(error) => *self.0.failure.borrow_mut() = Some(InvisibleError::native(error)),
        }
    }

    pub fn take_cleanup(&self) -> Option<X11DetachedOperation> {
        self.0.cleanup.borrow_mut().take()
    }

    pub fn take_error(&self) -> Option<InvisibleError> {
        self.0.failure.borrow_mut().take()
    }

    pub fn connect_screen_notify(
        &self,
        callback: impl Fn(&InvisibleScreenChange) + 'static,
    ) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.changed.disconnect(handler)
    }
}

impl WidgetObject for Invisible {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }
}
