//! Module: hex_toolkit.scale_button
//! Purpose: Own value buttons, popup sliders and explicit icon resolution.
//! Created: 2026-10-25
//! Architecture: A Button owns a dock Popover holding the Scale and page-step buttons; held
//! step buttons repeat on the runtime timer. Named icons go to an Image unless an explicit
//! provider resolves them. No audio service is opened.
//! Provenance: GTK 3.24.52 gtkscalebutton.c/gtkvolumebutton.c, LGPL-2.0-or-later.

use crate::adjustment::Adjustment;
use crate::box_layout::BoxOrientation;
use crate::icon_set::{IconSize, IconSizes};
use crate::image::{Image, ImageIconProvider};
use crate::popover::Popover;
use crate::scale::{Scale, ScaleChangeKind};
use crate::signal::{HandlerId, Signal};
use crate::widget::{Button, ButtonRelief, WidgetChange, WidgetError, WidgetState};
use crate::widget_box::{WidgetBox, WidgetBoxChildId, WidgetBoxPack, WidgetBoxPacking};
use crate::widget_object::{OwnedWidget, WidgetObject};
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

const PAGE_STEP_MULTIPLIER: f64 = 10.0;
/// GTK's CLICK_TIMEOUT between repeated steps while a step button is held.
const CLICK_TIMEOUT_MS: u64 = 250;
/// GTK's SCALE_SIZE request along the popup scale's axis.
const SCALE_SIZE: i32 = 100;
/// space, KP_Space, Return, ISO_Enter and KP_Enter bind the popup action.
const POPUP_KEYS: [u32; 5] = [0x20, 0xff80, 0xff0d, 0xfe34, 0xff8d];
/// Escape binds the popdown action.
const POPDOWN_KEY: u32 = 0xff1b;
const SCALE_BUTTON_STYLE_CLASS: &str = "scale";
/// The GtkScaleButton (and GtkVolumeButton) properties connect_property_changed observes.
const SCALE_BUTTON_PROPERTIES: [&str; 5] = ["adjustment", "value", "icons", "size", "use-symbolic"];
const PLUS_ICON: &str = "list-add-symbolic";
const MINUS_ICON: &str = "list-remove-symbolic";
/// Template spacing of the dock box.
const BOX_SPACING: i16 = 4;
/// cb_query_tooltip's tolerance at the volume bounds.
const VOLUME_EPSILON: f64 = 1e-10;
const PERCENT: f64 = 100.0;
const DEFAULT_VOLUME_STEP: f64 = 0.02;
const DEFAULT_VOLUME_PAGE: f64 = 0.2;
const VOLUME_ICONS: [&str; 4] = [
    "audio-volume-muted",
    "audio-volume-high",
    "audio-volume-low",
    "audio-volume-medium",
];
const VOLUME_SYMBOLIC_ICONS: [&str; VOLUME_ICONS.len()] = [
    "audio-volume-muted-symbolic",
    "audio-volume-high-symbolic",
    "audio-volume-low-symbolic",
    "audio-volume-medium-symbolic",
];

#[derive(Debug)]
pub enum ScaleButtonError {
    Widget(WidgetError),
    InvalidSize,
    InvalidProperty,
    Source(String),
}

impl std::fmt::Display for ScaleButtonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "scale button: {self:?}")
    }
}

impl std::error::Error for ScaleButtonError {}

impl From<WidgetError> for ScaleButtonError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

fn source(error: impl std::fmt::Debug) -> ScaleButtonError {
    ScaleButtonError::Source(format!("{error:?}"))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScaleButtonIconRequest<'a> {
    pub name: &'a str,
    pub size: IconSize,
    pub width: i32,
    pub height: i32,
}

pub trait ScaleButtonIcons {
    fn resolve(&self, name: &str, pixel_size: i32) -> Result<Option<Image>, ScaleButtonError>;

    /// Semantic size and resolved dimensions stay separate; pixel providers get the larger
    /// side, INVALID has zero dimensions as in GTK. Override to use the semantic identity.
    fn resolve_request(
        &self,
        request: &ScaleButtonIconRequest<'_>,
    ) -> Result<Option<Image>, ScaleButtonError> {
        self.resolve(request.name, request.width.max(request.height))
    }
}

pub struct ScaleButtonImageIcons {
    provider: Rc<dyn ImageIconProvider>,
}

impl ScaleButtonImageIcons {
    pub fn new(provider: Rc<dyn ImageIconProvider>) -> Self {
        Self { provider }
    }

    fn image(&self) -> Result<Image, ScaleButtonError> {
        let image = Image::new();
        image
            .set_icon_provider(Some(self.provider.clone()))
            .map_err(source)?;
        Ok(image)
    }
}

impl ScaleButtonIcons for ScaleButtonImageIcons {
    fn resolve(&self, name: &str, pixel_size: i32) -> Result<Option<Image>, ScaleButtonError> {
        if pixel_size < 0 {
            return Err(ScaleButtonError::InvalidSize);
        }
        let image = self.image()?;
        image.set_pixel_size(pixel_size).map_err(source)?;
        image
            .set_from_icon_name(Some(name), IconSize::INVALID)
            .map_err(source)?;
        Ok(Some(image))
    }

    fn resolve_request(
        &self,
        request: &ScaleButtonIconRequest<'_>,
    ) -> Result<Option<Image>, ScaleButtonError> {
        let image = self.image()?;
        if request.size == IconSize::INVALID {
            image.set_icon_size(IconSize::INVALID).map_err(source)?;
        } else {
            image
                .set_from_icon_name(Some(request.name), request.size)
                .map_err(source)?;
        }
        Ok(Some(image))
    }
}

pub trait ScaleButtonClass {
    fn value_changed(&self, _button: &ScaleButton, _value: f64) {}

    fn popup(&self, button: &ScaleButton) -> Result<(), ScaleButtonError> {
        button.popup_default()
    }

    fn popdown(&self, button: &ScaleButton) -> Result<(), ScaleButtonError> {
        button.popdown_default()
    }
}

struct DefaultScaleButtonClass;

impl ScaleButtonClass for DefaultScaleButtonClass {}

#[derive(Clone)]
pub enum ScaleButtonValue {
    Adjustment(Adjustment),
    Number(f64),
    Icons(Vec<String>),
    Size(i32),
}

struct State {
    icons: Vec<String>,
    size: IconSize,
    orientation: BoxOrientation,
    selected_icon: Option<String>,
}

struct Inner {
    button: Button,
    scale: Scale,
    plus: Button,
    minus: Button,
    popup: Popover,
    image: Image,
    body: WidgetBox,
    plus_child: WidgetBoxChildId,
    minus_child: WidgetBoxChildId,
    events: RefCell<Vec<(WidgetState, HandlerId)>>,
    timing: RefCell<Option<crate::context::WeakRuntimeTimingService>>,
    timing_controller: RefCell<Option<crate::event_controller::EventController>>,
    repeat: RefCell<Option<crate::context::RuntimeTimer>>,
    direction: Cell<f64>,
    state: RefCell<State>,
    handlers: RefCell<Vec<(Button, HandlerId)>>,
    class: Rc<dyn ScaleButtonClass>,
    icons: Option<Rc<dyn ScaleButtonIcons>>,
    icon_sizes: IconSizes,
    changed: Signal<f64>,
    popup_signal: Signal<()>,
    popup_after: Signal<()>,
    popdown_signal: Signal<()>,
    popdown_after: Signal<()>,
    error: RefCell<Option<ScaleButtonError>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        for (button, id) in self.handlers.get_mut().drain(..) {
            button.disconnect_clicked(id);
        }
        for (widget, id) in self.events.get_mut().drain(..) {
            widget.disconnect_event(id);
        }
        drop(self.repeat.get_mut().take());
        self.popup.widget().destroy();
        self.button.widget().destroy();
    }
}

#[derive(Clone)]
pub struct ScaleButton(Rc<Inner>);

impl WidgetObject for ScaleButton {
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

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.button.show_all_children()
    }
}

// Receives the event runtime's timers for step-button repetition.
struct ScaleButtonTiming(Weak<Inner>);

impl crate::event_controller::EventControllerClass for ScaleButtonTiming {
    fn set_runtime_timing(
        &self,
        _controller: &crate::event_controller::EventController,
        service: crate::context::WeakRuntimeTimingService,
    ) -> Result<(), crate::event_controller::ControllerError> {
        if let Some(inner) = self.0.upgrade() {
            inner.timing.replace(Some(service));
        }
        Ok(())
    }
}

/// Run a callback on a live button, storing its error for take_source_error.
fn with_button(
    weak: &Weak<Inner>,
    action: impl FnOnce(&ScaleButton) -> Result<(), ScaleButtonError>,
) {
    if let Some(inner) = weak.upgrade() {
        let button = ScaleButton(inner);
        if let Err(error) = action(&button) {
            button.0.error.replace(Some(error));
        }
    }
}

impl ScaleButton {
    pub fn new(
        size: i32,
        minimum: f64,
        maximum: f64,
        step: f64,
        icons: &[String],
        provider: Option<Rc<dyn ScaleButtonIcons>>,
    ) -> Result<Self, ScaleButtonError> {
        let page = step * PAGE_STEP_MULTIPLIER;
        let adjustment =
            Adjustment::new(minimum, minimum, maximum, step, page, 0.0).map_err(source)?;
        Self::with_class(
            size,
            adjustment,
            icons,
            provider,
            Rc::new(DefaultScaleButtonClass),
        )
    }

    pub fn with_class(
        size: i32,
        adjustment: Adjustment,
        icons: &[String],
        provider: Option<Rc<dyn ScaleButtonIcons>>,
        class: Rc<dyn ScaleButtonClass>,
    ) -> Result<Self, ScaleButtonError> {
        let size = scale_button_icon_size(size)?;
        let button = Button::new("");
        button
            .widget()
            .set_constructed_type("GtkScaleButton", "button");
        let scale = Scale::new(BoxOrientation::Vertical, Some(adjustment)).map_err(source)?;
        scale.set_draw_value(false).map_err(source)?;
        scale.set_inverted(true);
        scale
            .widget()
            .set_size_request(-1, SCALE_SIZE)
            .map_err(source)?;
        // Template: relief-less, non-focusing button with the "scale" class; icon step buttons.
        button.set_relief(ButtonRelief::None)?;
        button.set_focus_on_click(false)?;
        button
            .widget()
            .get_style_context()
            .map_err(source)?
            .add_class(SCALE_BUTTON_STYLE_CLASS)
            .map_err(source)?;
        let step_button = |icon: &str| -> Result<Button, ScaleButtonError> {
            let step = Button::new("");
            let image = Image::new();
            image
                .set_from_icon_name(Some(icon), IconSize::BUTTON)
                .map_err(source)?;
            image.widget().set_visible(true)?;
            step.set_image(Some(&image))?;
            step.set_relief(ButtonRelief::None)?;
            Ok(step)
        };
        let plus = step_button(PLUS_ICON)?;
        let minus = step_button(MINUS_ICON)?;
        let body = WidgetBox::new(BoxOrientation::Vertical, BOX_SPACING);
        for child in [&plus.widget(), &scale.widget(), &minus.widget()] {
            child.set_visible(true)?;
        }
        let plus_child = body
            .pack_start(OwnedWidget::new(plus.clone()), false, true, 0)
            .map_err(source)?;
        body.pack_start(OwnedWidget::new(scale.clone()), true, true, 0)
            .map_err(source)?;
        let minus_child = body
            .pack_end(OwnedWidget::new(minus.clone()), false, true, 0)
            .map_err(source)?;
        body.widget().set_visible(true)?;
        let popup = Popover::new(Some(&button.widget())).map_err(source)?;
        popup
            .set_child(Some(&OwnedWidget::new(body.clone())))
            .map_err(source)?;
        let result = Self(Rc::new(Inner {
            button,
            scale,
            plus,
            minus,
            popup,
            image: Image::new(),
            body,
            plus_child,
            minus_child,
            events: RefCell::new(Vec::new()),
            timing: RefCell::new(None),
            timing_controller: RefCell::new(None),
            repeat: RefCell::new(None),
            direction: Cell::new(0.0),
            state: RefCell::new(State {
                icons: icons.to_vec(),
                size,
                orientation: BoxOrientation::Vertical,
                selected_icon: None,
            }),
            handlers: RefCell::new(Vec::new()),
            class,
            icons: provider,
            icon_sizes: IconSizes::new(),
            changed: Signal::new(),
            popup_signal: Signal::new(),
            popup_after: Signal::new(),
            popdown_signal: Signal::new(),
            popdown_after: Signal::new(),
            error: RefCell::new(None),
        }));
        let weak = Rc::downgrade(&result.0);
        result.0.scale.connect_value_changed(move |value| {
            with_button(&weak, |button| button.emit_value(*value))
        });
        let weak = Rc::downgrade(&result.0);
        result.0.scale.connect_changed(move |kind| {
            if *kind == ScaleChangeKind::RangeChanged {
                with_button(&weak, |button| {
                    button.refresh_icon()?;
                    button.sync_sensitivity()
                });
            }
        });
        let weak = Rc::downgrade(&result.0);
        result.widget().connect_changed(move |change| {
            if let (WidgetChange::Destroyed, Some(inner)) = (change, weak.upgrade()) {
                inner.popup.widget().destroy();
                inner.scale.widget().destroy();
                inner.plus.widget().destroy();
                inner.minus.widget().destroy();
            }
        })?;
        for (child, direction) in [(result.0.plus.clone(), 1.0), (result.0.minus.clone(), -1.0)] {
            let weak = Rc::downgrade(&result.0);
            let handler = child.connect_clicked(move |_| {
                with_button(&weak, |button| {
                    let adjustment = button.get_adjustment();
                    let step = direction * adjustment.get_page_increment();
                    button.set_value(adjustment.get_value() + step)
                })
            })?;
            result.0.handlers.borrow_mut().push((child, handler));
        }
        result.install_step_repeat()?;
        // gtk_scale_button_clicked shows the dock directly, without the popup action signal.
        let weak = Rc::downgrade(&result.0);
        let handler = result
            .0
            .button
            .connect_clicked(move |_| with_button(&weak, ScaleButton::popup_default))?;
        result
            .0
            .handlers
            .borrow_mut()
            .push((result.0.button.clone(), handler));
        // Dispose destroys the button's handlers, even those pending in a running emission.
        let weak = Rc::downgrade(&result.0);
        result.widget().connect_changed(move |change| {
            if let (WidgetChange::Destroyed, Some(inner)) = (change, weak.upgrade()) {
                inner.changed.disconnect_all();
                inner.popup_signal.disconnect_all();
                inner.popup_after.disconnect_all();
                inner.popdown_signal.disconnect_all();
                inner.popdown_after.disconnect_all();
            }
        })?;
        result.refresh_icon()?;
        result.sync_sensitivity()?;
        Ok(result)
    }

    pub fn widget(&self) -> WidgetState {
        self.0.button.widget().clone()
    }

    pub fn button(&self) -> Button {
        self.0.button.clone()
    }

    pub fn get_adjustment(&self) -> Adjustment {
        self.0.scale.range().adjustment()
    }

    pub fn get_value(&self) -> f64 {
        self.get_adjustment().get_value()
    }

    pub fn get_minus_button(&self) -> Button {
        self.0.minus.clone()
    }

    pub fn get_plus_button(&self) -> Button {
        self.0.plus.clone()
    }

    pub fn get_popup(&self) -> Popover {
        self.0.popup.clone()
    }

    pub fn get_orientation(&self) -> BoxOrientation {
        self.0.state.borrow().orientation
    }

    pub fn selected_icon(&self) -> Option<String> {
        self.0.state.borrow().selected_icon.clone()
    }

    pub fn get_icon_size(&self) -> IconSize {
        self.0.state.borrow().size
    }

    // GObject notify on the button, so property writes batch it under their freeze.
    fn notify(&self, property: &'static str) {
        self.widget().notify_property(property);
    }

    pub fn set_value(&self, value: f64) -> Result<(), ScaleButtonError> {
        self.widget().ensure_live()?;
        self.0.scale.set_value(value).map_err(source)?;
        self.notify("value");
        Ok(())
    }

    pub fn set_adjustment(&self, adjustment: Option<Adjustment>) -> Result<(), ScaleButtonError> {
        let adjustment = match adjustment {
            Some(adjustment) => adjustment,
            None => Adjustment::new(0.0, 0.0, 0.0, 0.0, 0.0, 0.0).map_err(source)?,
        };
        self.widget().ensure_live()?;
        if self.get_adjustment().same_owner(&adjustment) {
            return Ok(());
        }
        self.0.scale.set_adjustment(adjustment);
        self.notify("adjustment");
        Ok(())
    }

    pub fn set_icons(&self, icons: &[String]) -> Result<(), ScaleButtonError> {
        self.widget().ensure_live()?;
        self.0.state.borrow_mut().icons = icons.to_vec();
        self.refresh_icon()?;
        self.notify("icons");
        Ok(())
    }

    pub fn set_icon_size(&self, size: i32) -> Result<(), ScaleButtonError> {
        let size = scale_button_icon_size(size)?;
        self.widget().ensure_live()?;
        if self.0.state.borrow().size == size {
            return Ok(());
        }
        self.0.state.borrow_mut().size = size;
        self.refresh_icon()?;
        self.notify("size");
        Ok(())
    }

    pub fn set_orientation(&self, orientation: BoxOrientation) -> Result<(), ScaleButtonError> {
        self.widget().ensure_live()?;
        if self.get_orientation() == orientation {
            return Ok(());
        }
        self.0.state.borrow_mut().orientation = orientation;
        self.0.body.set_orientation(orientation).map_err(source)?;
        let vertical = orientation == BoxOrientation::Vertical;
        let (plus, minus) = if vertical {
            (WidgetBoxPack::Start, WidgetBoxPack::End)
        } else {
            (WidgetBoxPack::End, WidgetBoxPack::Start)
        };
        for (child, pack) in [(self.0.plus_child, plus), (self.0.minus_child, minus)] {
            let packing = WidgetBoxPacking {
                expand: false,
                fill: true,
                padding: 0,
                pack,
            };
            self.0
                .body
                .set_child_packing(child, packing)
                .map_err(source)?;
        }
        self.0.scale.set_orientation(orientation);
        let (width, height) = if vertical {
            (-1, SCALE_SIZE)
        } else {
            (SCALE_SIZE, -1)
        };
        self.0
            .scale
            .widget()
            .set_size_request(width, height)
            .map_err(source)?;
        self.0.scale.set_inverted(vertical);
        self.notify("orientation");
        Ok(())
    }

    /// Select the icon for the current value and install the provider's image, if any.
    fn refresh_icon(&self) -> Result<(), ScaleButtonError> {
        self.widget().ensure_live()?;
        let (icons, size) = {
            let state = self.0.state.borrow();
            (state.icons.clone(), state.size)
        };
        let numeric = self.get_adjustment().snapshot();
        let name = select_icon(&icons, numeric.lower, numeric.upper, numeric.value).to_owned();
        let (width, height) = if size == IconSize::INVALID {
            (0, 0)
        } else {
            self.0
                .icon_sizes
                .lookup(size)
                .ok_or(ScaleButtonError::InvalidSize)?
        };
        let request = ScaleButtonIconRequest {
            name: &name,
            size,
            width,
            height,
        };
        // Without an explicit provider the button's own Image takes the theme name, as
        // gtk_image_set_from_icon_name does; theme lookup belongs to that Image.
        let image = match &self.0.icons {
            Some(provider) => provider.resolve_request(&request)?,
            None => {
                self.0
                    .image
                    .set_from_icon_name(Some(&name), size)
                    .map_err(source)?;
                Some(self.0.image.clone())
            }
        };
        if let Some(image) = &image {
            image.widget().set_visible(true)?;
        }
        // GTK keeps one child image and only changes its icon: the button's image property is
        // installed once and an equal image is not set again (no repeated image notify).
        let installed = match (self.0.button.image(), &image) {
            (Some(current), Some(image)) => current.widget().shares_state_with(&image.widget()),
            (None, None) => true,
            _ => false,
        };
        if !installed {
            self.0.button.set_image(image.as_ref())?;
        }
        self.0.button.set_always_show_image(true)?;
        self.0.state.borrow_mut().selected_icon = Some(name);
        Ok(())
    }

    fn sync_sensitivity(&self) -> Result<(), ScaleButtonError> {
        let numeric = self.get_adjustment().snapshot();
        self.0
            .plus
            .widget()
            .set_sensitive(numeric.value < numeric.upper)?;
        self.0
            .minus
            .widget()
            .set_sensitive(numeric.lower < numeric.value)?;
        Ok(())
    }

    fn emit_value(&self, value: f64) -> Result<(), ScaleButtonError> {
        self.refresh_icon()?;
        self.sync_sensitivity()?;
        self.0.changed.emit(&value);
        self.0.class.value_changed(self, value);
        self.notify("value");
        Ok(())
    }

    /// Emit the RUN_LAST popup action: handlers, the class closure, then after-handlers.
    pub fn popup(&self) -> Result<(), ScaleButtonError> {
        self.widget().ensure_live()?;
        self.0.popup_signal.emit(&());
        let result = self.0.class.popup(self);
        self.0.popup_after.emit(&());
        result
    }

    /// gtk_scale_button_popup: show the dock popover pointing at the button.
    pub fn popup_default(&self) -> Result<(), ScaleButtonError> {
        self.widget().ensure_interactive()?;
        self.0.popup.popup().map_err(source)
    }

    /// Emit the RUN_LAST popdown action: handlers, the class closure, then after-handlers.
    pub fn popdown(&self) -> Result<(), ScaleButtonError> {
        self.widget().ensure_live()?;
        self.0.popdown_signal.emit(&());
        let result = self.0.class.popdown(self);
        self.0.popdown_after.emit(&());
        result
    }

    pub fn popdown_default(&self) -> Result<(), ScaleButtonError> {
        self.widget().ensure_live()?;
        drop(self.0.repeat.take());
        self.0.popup.popdown().map_err(source)
    }

    /// cb_button_press/release on the step buttons plus gtk_scale_button_scroll on the button.
    fn install_step_repeat(&self) -> Result<(), ScaleButtonError> {
        use crate::widget::WidgetEventKind;
        let mut events = Vec::new();
        let steps = [
            (self.0.plus.widget().clone(), 1.0),
            (self.0.minus.widget().clone(), -1.0),
        ];
        for (child, direction) in steps {
            let weak = Rc::downgrade(&self.0);
            let press = child.connect_specific_event(WidgetEventKind::ButtonPress, move |_| {
                with_button(&weak, |button| button.start_repeat(direction));
                true
            })?;
            let weak = Rc::downgrade(&self.0);
            let release =
                child.connect_specific_event(WidgetEventKind::ButtonRelease, move |_| {
                    if let Some(inner) = weak.upgrade() {
                        drop(inner.repeat.take());
                    }
                    true
                })?;
            events.push((child.clone(), press));
            events.push((child, release));
        }
        let weak = Rc::downgrade(&self.0);
        let widget = self.widget();
        let scroll = widget.connect_specific_event(WidgetEventKind::Scroll, move |event| {
            let mut handled = false;
            with_button(&weak, |button| {
                handled = button.scroll(&event.event)?;
                Ok(())
            });
            handled
        })?;
        events.push((widget.clone(), scroll));
        let weak = Rc::downgrade(&self.0);
        let keys = widget.connect_specific_event(WidgetEventKind::KeyPress, move |event| {
            let mut handled = false;
            with_button(&weak, |button| {
                handled = button.key_binding(&event.event)?;
                Ok(())
            });
            handled
        })?;
        events.push((widget.clone(), keys));
        self.0.events.borrow_mut().extend(events);
        let controller = crate::event_controller::EventController::with_class(
            &widget,
            Rc::new(ScaleButtonTiming(Rc::downgrade(&self.0))),
        )
        .map_err(source)?;
        self.0.timing_controller.replace(Some(controller));
        Ok(())
    }

    /// cb_button_press: one page step now, then one per CLICK_TIMEOUT while held.
    fn start_repeat(&self, direction: f64) -> Result<(), ScaleButtonError> {
        drop(self.0.repeat.take());
        self.0
            .direction
            .set(direction * self.get_adjustment().get_page_increment());
        if self.repeat_step()? {
            self.schedule_repeat();
        }
        Ok(())
    }

    fn schedule_repeat(&self) {
        let service = self
            .0
            .timing
            .borrow()
            .as_ref()
            .and_then(|timing| timing.upgrade());
        let Some(service) = service else {
            return;
        };
        let weak = Rc::downgrade(&self.0);
        let timer = service.timeout(CLICK_TIMEOUT_MS, move || {
            with_button(&weak, |button| {
                if button.repeat_step()? {
                    button.schedule_repeat();
                }
                Ok(())
            })
        });
        if let Ok(timer) = timer {
            drop(self.0.repeat.replace(Some(timer)));
        }
    }

    /// cb_button_timeout: add the direction, stopping at or past a bound.
    fn repeat_step(&self) -> Result<bool, ScaleButtonError> {
        let numeric = self.get_adjustment().snapshot();
        let value = self.get_value() + self.0.direction.get();
        let (value, more) = if value <= numeric.lower {
            (numeric.lower, false)
        } else if value > numeric.upper {
            (numeric.upper, false)
        } else {
            (value, true)
        };
        self.set_value(value)?;
        Ok(more)
    }

    /// The GtkScaleButton binding set, ahead of the Button's own keys: Space and Enter emit
    /// popup, Escape emits popdown, each without modifiers.
    fn key_binding(&self, event: &crate::gdk_event::GdkEvent) -> Result<bool, ScaleButtonError> {
        use crate::accelerator::{
            ACCEL_ALT, ACCEL_CONTROL, ACCEL_HYPER, ACCEL_META, ACCEL_MOD4, ACCEL_SHIFT, ACCEL_SUPER,
        };
        let modifiers = ACCEL_SHIFT
            | ACCEL_CONTROL
            | ACCEL_ALT
            | ACCEL_MOD4
            | ACCEL_SUPER
            | ACCEL_HYPER
            | ACCEL_META;
        let (Some(key), 0) = (
            event.get_keyval(),
            event.get_state().unwrap_or(0) & modifiers,
        ) else {
            return Ok(false);
        };
        if POPUP_KEYS.contains(&key) {
            self.popup()?;
            return Ok(true);
        }
        if key == POPDOWN_KEY {
            self.popdown()?;
            return Ok(true);
        }
        Ok(false)
    }

    /// gtk_scale_button_scroll: up and down step, smooth deltas scale the step; clamped.
    fn scroll(&self, event: &crate::gdk_event::GdkEvent) -> Result<bool, ScaleButtonError> {
        use crate::gdk_event::GdkScrollDirection;
        let numeric = self.get_adjustment().snapshot();
        let step = self.get_adjustment().get_step_increment();
        let value = self.get_value();
        let value = match (event.get_scroll_direction(), event.get_scroll_deltas()) {
            (Some(GdkScrollDirection::Up), _) => (value + step).min(numeric.upper),
            (Some(GdkScrollDirection::Down), _) => (value - step).max(numeric.lower),
            (Some(_), _) => value,
            (None, Some(delta)) => (value - delta.y * step).clamp(numeric.lower, numeric.upper),
            (None, None) => return Ok(false),
        };
        self.set_value(value)?;
        Ok(true)
    }

    pub fn get_property(&self, name: &str) -> Result<ScaleButtonValue, ScaleButtonError> {
        match name {
            "adjustment" => Ok(ScaleButtonValue::Adjustment(self.get_adjustment())),
            "value" => Ok(ScaleButtonValue::Number(self.get_value())),
            "icons" => Ok(ScaleButtonValue::Icons(self.0.state.borrow().icons.clone())),
            "size" => Ok(ScaleButtonValue::Size(self.0.state.borrow().size.0)),
            _ => Err(ScaleButtonError::InvalidProperty),
        }
    }

    pub fn set_property(
        &self,
        name: &str,
        value: ScaleButtonValue,
    ) -> Result<(), ScaleButtonError> {
        let _freeze = self.widget().freeze_property_notify();
        match (name, value) {
            // g_object_set notifies even an equal adjustment, which the typed setter skips.
            ("adjustment", ScaleButtonValue::Adjustment(value)) => {
                self.set_adjustment(Some(value))?;
                self.notify("adjustment");
                Ok(())
            }
            ("value", ScaleButtonValue::Number(value)) => self.set_value(value),
            ("icons", ScaleButtonValue::Icons(value)) => self.set_icons(&value),
            ("size", ScaleButtonValue::Size(value)) => self.set_icon_size(value),
            _ => Err(ScaleButtonError::InvalidProperty),
        }
    }

    pub fn connect_value_changed(&self, callback: impl Fn(&f64) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    /// Observe property names after their value changed.
    pub fn connect_property_changed(
        &self,
        callback: impl Fn(&&'static str) + 'static,
    ) -> HandlerId {
        self.widget()
            .connect_notify_details(&SCALE_BUTTON_PROPERTIES, move |event| callback(&event.name))
    }

    pub fn connect_popup(&self, callback: impl Fn(&()) + 'static) -> HandlerId {
        self.0.popup_signal.connect(callback)
    }

    pub fn connect_popup_after(&self, callback: impl Fn(&()) + 'static) -> HandlerId {
        self.0.popup_after.connect(callback)
    }

    pub fn connect_popdown(&self, callback: impl Fn(&()) + 'static) -> HandlerId {
        self.0.popdown_signal.connect(callback)
    }

    pub fn connect_popdown_after(&self, callback: impl Fn(&()) + 'static) -> HandlerId {
        self.0.popdown_after.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.changed.disconnect(handler)
            || self.widget().disconnect_notify(handler)
            || self.0.popup_signal.disconnect(handler)
            || self.0.popup_after.disconnect(handler)
            || self.0.popdown_signal.disconnect(handler)
            || self.0.popdown_after.disconnect(handler)
    }

    /// Error from the last internal callback (value, bounds or button click forwarding).
    pub fn take_source_error(&self) -> Option<ScaleButtonError> {
        self.0.error.borrow_mut().take()
    }
}

fn scale_button_icon_size(value: i32) -> Result<IconSize, ScaleButtonError> {
    // The size property is a GtkIconSize enum, including INVALID, rather than
    // an arbitrary pixel count or a dynamically registered integer icon size.
    if (IconSize::INVALID.0..=IconSize::DIALOG.0).contains(&value) {
        Ok(IconSize(value))
    } else {
        Err(ScaleButtonError::InvalidSize)
    }
}

fn select_icon(icons: &[String], lower: f64, upper: f64, value: f64) -> &str {
    if icons.first().is_none_or(String::is_empty) {
        return "image-missing";
    }
    match icons.len() {
        1 => &icons[0],
        2 => {
            if value < lower + (upper - lower) / 2.0 {
                &icons[0]
            } else {
                &icons[1]
            }
        }
        count => {
            if value == lower {
                return &icons[0];
            }
            if value == upper {
                return &icons[1];
            }
            let index = ((value - lower) / ((upper - lower) / (count - 2) as f64)) as usize + 2;
            &icons[index.min(count - 1)]
        }
    }
}

#[derive(Clone)]
pub struct VolumeButton {
    button: ScaleButton,
}

impl VolumeButton {
    pub fn new(provider: Option<Rc<dyn ScaleButtonIcons>>) -> Result<Self, ScaleButtonError> {
        let adjustment =
            Adjustment::new(0.0, 0.0, 1.0, DEFAULT_VOLUME_STEP, DEFAULT_VOLUME_PAGE, 0.0)
                .map_err(source)?;
        let button = ScaleButton::with_class(
            IconSize::SMALL_TOOLBAR.0,
            adjustment,
            &volume_icons(true),
            provider,
            Rc::new(DefaultScaleButtonClass),
        )?;
        button
            .widget()
            .set_constructed_type("GtkVolumeButton", "button");
        let widget = button.widget();
        widget.set_has_tooltip(true)?;
        let weak = Rc::downgrade(&button.0);
        widget.connect_query_tooltip(move |query| {
            let Some(inner) = weak.upgrade() else {
                return false;
            };
            let text = volume_tooltip(&ScaleButton(inner).get_adjustment());
            query.tooltip.set_text(Some(&text)).is_ok()
        })?;
        let weak = Rc::downgrade(&button.0);
        button.connect_value_changed(move |_| {
            if let Some(inner) = weak.upgrade() {
                // cb_value_changed refreshes a shown tooltip.
                let _ = inner.button.widget().trigger_tooltip_query();
            }
        });
        Ok(Self { button })
    }

    pub fn widget(&self) -> WidgetState {
        self.button.widget()
    }

    pub fn scale_button(&self) -> ScaleButton {
        self.button.clone()
    }

    pub fn use_symbolic(&self) -> bool {
        // GTK derives this flag from the first configured stock icon name.
        self.button
            .0
            .state
            .borrow()
            .icons
            .first()
            .is_some_and(|name| name == VOLUME_SYMBOLIC_ICONS[0])
    }

    pub fn set_use_symbolic(&self, symbolic: bool) -> Result<(), ScaleButtonError> {
        self.widget().ensure_live()?;
        if self.use_symbolic() == symbolic {
            return Ok(());
        }
        self.button.set_icons(&volume_icons(symbolic))?;
        self.button.notify("use-symbolic");
        Ok(())
    }
}

impl WidgetObject for VolumeButton {
    fn connect_action_activation(
        &self,
        callback: crate::widget_object::WidgetActivationObserver,
    ) -> Result<
        Option<crate::widget_object::WidgetActivationConnection>,
        crate::widget_object::WidgetActivationError,
    > {
        crate::widget_object::WidgetActivationConnection::for_button(
            &self.scale_button().button(),
            callback,
        )
        .map(Some)
    }

    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.button.show_all_children()
    }
}

/// cb_query_tooltip: "Muted" at the lower bound, "Full Volume" at the upper, else a percent.
fn volume_tooltip(adjustment: &Adjustment) -> String {
    let numeric = adjustment.snapshot();
    if numeric.value < numeric.lower + VOLUME_EPSILON {
        "Muted".to_owned()
    } else if numeric.value >= numeric.upper - VOLUME_EPSILON {
        "Full Volume".to_owned()
    } else {
        let percent = (PERCENT * numeric.value / (numeric.upper - numeric.lower) + 0.5) as i32;
        format!("{percent} %")
    }
}

fn volume_icons(symbolic: bool) -> Vec<String> {
    let names = if symbolic {
        &VOLUME_SYMBOLIC_ICONS
    } else {
        &VOLUME_ICONS
    };
    names.iter().map(|name| (*name).to_owned()).collect()
}
