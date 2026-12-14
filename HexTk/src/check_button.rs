//! Module: hex_toolkit.check_button
//! Purpose: Share check indicator presentation with concrete toggle behavior.
//! Created: 2026-10-05
//! Architecture: ToggleButton owns interaction state; this body adds mixed/indicator/direction
//! snapshots for WidgetPaint and RadioButton. The Button class delegates measure, allocate and
//! draw of the check or radio indicator node to this module while draw-indicator is set; the
//! optional legacy class hook draws into explicit Rust raster contexts.
//! Provenance: GTK3.24.52 gtkcheckbutton.c/gtktogglebutton.c, GTK team,
//! LGPL-2.0-or-later; independently implemented literal indicator/mixed policy.

use crate::geometry::{GdkRectangle, LogicalRect};
use crate::signal::{HandlerId, Signal};
use crate::style_context::StyleCapture;
use crate::widget::{
    Button, PropertyChange, ToggleButton, WidgetClass, WidgetClassError, WidgetDrawContext,
    WidgetError, WidgetState, WidgetStateFlags,
};
use crate::widget_layout::{WidgetAxisSize, WidgetLayoutAxis, WidgetLayoutDirection};
use crate::widget_object::WidgetObject;
use crate::widget_path::WidgetPathState;
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

/// GtkBuiltinIcon's indicator extent when the check or radio node sets no CSS min-width or
/// min-height; also the fallback extent of explicit paint captures.
pub const DEFAULT_CHECK_INDICATOR_SIZE: u32 = 16;
/// Explicit default text/indicator gap; modern GTK uses CSS margins instead.
pub const DEFAULT_CHECK_INDICATOR_GAP: u32 = 4;
const CHECK_INDICATOR_NODE: &str = "check";
const RADIO_INDICATOR_NODE: &str = "radio";
/// Without its indicator a check or radio button's node is button.check or button.radio.
const INDICATORLESS_NODE: &str = "button";
const CHECK_BUTTON_TYPE: &str = "GtkCheckButton";
const RADIO_BUTTON_TYPE: &str = "GtkRadioButton";

#[derive(Debug)]
pub enum CheckIndicatorDrawError {
    Widget(WidgetError),
    Raster(crate::gdk_cairo::GdkRasterError),
    InvalidContext,
}

impl std::fmt::Display for CheckIndicatorDrawError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "check indicator: {self:?}")
    }
}

impl std::error::Error for CheckIndicatorDrawError {}

impl From<WidgetError> for CheckIndicatorDrawError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<crate::gdk_cairo::GdkRasterError> for CheckIndicatorDrawError {
    fn from(error: crate::gdk_cairo::GdkRasterError) -> Self {
        Self::Raster(error)
    }
}

/// Retained class implementations should keep weak references to their widgets.
pub trait CheckButtonClass {
    fn draw_indicator(
        &self,
        button: &CheckButton,
        context: &crate::gdk_cairo::GdkRasterContext,
    ) -> Result<(), CheckIndicatorDrawError>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CheckIndicatorKind {
    Check,
    Radio,
}

/// Independent visual policy; inconsistent does not change active state. draw_indicator false
/// renders the ordinary toggle body; direction is the explicit resolved text/indicator side.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CheckButtonPresentation {
    pub draw_indicator: bool,
    pub inconsistent: bool,
    pub direction: WidgetLayoutDirection,
}

impl Default for CheckButtonPresentation {
    fn default() -> Self {
        Self {
            draw_indicator: true,
            inconsistent: false,
            direction: WidgetLayoutDirection::LeftToRight,
        }
    }
}

/// Plain immutable state for indicator/vector handoff.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CheckButtonSnapshot {
    pub active: bool,
    pub presentation: CheckButtonPresentation,
}

struct Inner {
    toggle: ToggleButton,
    class: RefCell<Option<Rc<dyn CheckButtonClass>>>,
    presentation: Cell<CheckButtonPresentation>,
    indicator_kind: Cell<CheckIndicatorKind>,
    indicator_allocation: Cell<Option<GdkRectangle>>,
    changed: Signal<PropertyChange<CheckButtonPresentation>>,
}

/// Check indicator presentation over the actual Toggle/Button state and caption.
#[derive(Clone)]
pub struct CheckButton {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakCheckButton {
    inner: Weak<Inner>,
}

impl WeakCheckButton {
    pub fn upgrade(&self) -> Option<CheckButton> {
        self.inner.upgrade().map(|inner| CheckButton { inner })
    }
}

impl WidgetObject for CheckButton {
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

impl CheckButton {
    /// Construct an inactive, hidden, sensitive check with literal caption.
    pub fn new(label: impl Into<String>) -> Self {
        Self::with_toggle(ToggleButton::new(label))
    }

    pub(crate) fn with_widget(label: impl Into<String>, widget: WidgetState) -> Self {
        Self::with_toggle(ToggleButton::with_widget(label, widget))
    }

    /// A check body whose Button class is wrapped by a derived class (GtkRadioButton focus).
    pub(crate) fn with_class_wrapper(
        label: impl Into<String>,
        wrap: impl FnOnce(Rc<dyn WidgetClass>) -> Rc<dyn WidgetClass>,
    ) -> Self {
        Self::with_toggle(ToggleButton::with_class_wrapper(label, wrap))
    }

    fn with_toggle(toggle: ToggleButton) -> Self {
        toggle
            .widget()
            .install_button_subtype_metadata(crate::widget::ButtonSubtype::Check);
        toggle.set_mode(true).expect("fresh check indicator policy");
        toggle
            .widget()
            .set_receives_default(false)
            .expect("fresh check default policy");
        let check = Self {
            inner: Rc::new(Inner {
                toggle,
                class: RefCell::new(None),
                presentation: Cell::new(CheckButtonPresentation::default()),
                indicator_kind: Cell::new(CheckIndicatorKind::Check),
                indicator_allocation: Cell::new(None),
                changed: Signal::new(),
            }),
        };
        check.widget().tag_check_button(check.downgrade());
        check
    }

    pub fn new_empty() -> Self {
        let check = Self::new("");
        check
            .button()
            .clear_caption()
            .expect("fresh empty check caption");
        check
    }

    pub fn new_with_label(label: impl Into<String>) -> Self {
        Self::new(label)
    }

    pub fn new_with_mnemonic(label: impl Into<String>) -> Self {
        let check = Self::new(label);
        check
            .button()
            .set_use_underline(true)
            .expect("fresh check mnemonic policy");
        check
    }

    pub fn widget(&self) -> WidgetState {
        self.inner.toggle.widget().clone()
    }

    pub fn set_class(&self, class: Option<Rc<dyn CheckButtonClass>>) {
        let retired = self.inner.class.replace(class);
        drop(retired);
    }

    /// The class slot is unset by default; explicit dispatch returns false when unset.
    /// A custom painter owns its context state; pixels committed before an error remain.
    pub fn draw_indicator(
        &self,
        context: &crate::gdk_cairo::GdkRasterContext,
    ) -> Result<bool, CheckIndicatorDrawError> {
        self.widget().ensure_live()?;
        if !context.is_valid() {
            return Err(CheckIndicatorDrawError::InvalidContext);
        }
        let Some(painter) = self.inner.class.borrow().clone() else {
            return Ok(false);
        };
        painter.draw_indicator(self, context)?;
        Ok(true)
    }

    pub fn button(&self) -> Button {
        self.inner.toggle.button()
    }

    pub fn downgrade(&self) -> WeakCheckButton {
        WeakCheckButton {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn label(&self) -> String {
        self.inner.toggle.label()
    }

    pub fn set_label(&self, label: impl Into<String>) -> Result<(), WidgetError> {
        self.inner.toggle.set_label(label)
    }

    pub fn is_active(&self) -> bool {
        self.inner.toggle.is_active()
    }

    pub fn presentation(&self) -> CheckButtonPresentation {
        CheckButtonPresentation {
            draw_indicator: self.inner.toggle.get_mode(),
            inconsistent: self.inner.toggle.get_inconsistent(),
            ..self.inner.presentation.get()
        }
    }

    pub fn snapshot(&self) -> CheckButtonSnapshot {
        CheckButtonSnapshot {
            active: self.is_active(),
            presentation: self.presentation(),
        }
    }

    pub(crate) fn indicator_kind(&self) -> CheckIndicatorKind {
        self.inner.indicator_kind.get()
    }

    // Action menu proxies select a radio shape without radio-group semantics or active/mixed
    // changes; the canonical paint capture uses the same policy.
    pub(crate) fn set_indicator_kind(&self, kind: CheckIndicatorKind) -> Result<(), WidgetError> {
        self.widget().ensure_live()?;
        if self.indicator_kind() == kind {
            return Ok(());
        }
        self.inner.indicator_kind.set(kind);
        self.widget().queue_draw()
    }

    pub fn set_active(&self, active: bool) -> Result<(), WidgetError> {
        self.inner.toggle.set_active(active)
    }

    /// Mixed presentation only; user activation never clears this application flag.
    pub(crate) fn synchronize_active(&self, active: bool) -> Result<(), WidgetError> {
        self.inner.toggle.synchronize_active(active)
    }

    pub fn set_inconsistent(&self, inconsistent: bool) -> Result<(), WidgetError> {
        let mut presentation = self.presentation();
        presentation.inconsistent = inconsistent;
        self.set_presentation(presentation)
    }

    /// Change indicator versus ordinary toggle appearance without changing active.
    pub fn set_draw_indicator(&self, draw: bool) -> Result<(), WidgetError> {
        let mut presentation = self.presentation();
        presentation.draw_indicator = draw;
        self.set_presentation(presentation)
    }

    /// Change explicit indicator/text physical side without native layout discovery.
    pub fn set_direction(&self, direction: WidgetLayoutDirection) -> Result<(), WidgetError> {
        let mut presentation = self.presentation();
        presentation.direction = direction;
        self.set_presentation(presentation)
    }

    fn set_presentation(&self, current: CheckButtonPresentation) -> Result<(), WidgetError> {
        if self.widget().is_destroyed() {
            return Err(WidgetError::Destroyed);
        }
        let previous = self.presentation();
        if previous == current {
            return Ok(());
        }
        self.inner.presentation.set(current);
        self.inner.toggle.set_mode(current.draw_indicator)?;
        if previous.draw_indicator != current.draw_indicator {
            self.synchronize_indicator_node()?;
        }
        self.inner.toggle.set_inconsistent(current.inconsistent)?;
        self.widget().queue_draw()?;
        self.inner
            .changed
            .emit(&PropertyChange { previous, current });
        Ok(())
    }

    // draw_indicator_changed (gtkcheckbutton.c): an indicatorless node becomes button.check
    // (button.radio) and sizes and draws as a Button; menu items on this body keep their node.
    fn synchronize_indicator_node(&self) -> Result<(), WidgetError> {
        let widget = self.widget();
        if !widget.has_style_type(CHECK_BUTTON_TYPE) {
            return Ok(());
        }
        let class = if widget.has_style_type(RADIO_BUTTON_TYPE) {
            RADIO_INDICATOR_NODE
        } else {
            CHECK_INDICATOR_NODE
        };
        let draw = self.presentation().draw_indicator;
        widget.set_css_node_name((!draw).then_some(INDICATORLESS_NODE))?;
        let context = widget
            .get_style_context()
            .map_err(|_| WidgetError::HierarchyUnavailable)?;
        if draw {
            context.remove_class(class);
        } else {
            context
                .add_class(class)
                .map_err(|_| WidgetError::HierarchyUnavailable)?;
        }
        Ok(())
    }

    /// Observe committed mixed/indicator/direction transitions outside state borrows.
    pub fn connect_presentation_changed(
        &self,
        callback: impl Fn(&PropertyChange<CheckButtonPresentation>) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.widget().ensure_live()?;
        Ok(self.inner.changed.connect(callback))
    }

    pub fn connect_toggled(
        &self,
        callback: impl Fn(&PropertyChange<bool>) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.inner.toggle.connect_toggled(callback)
    }

    pub fn connect_toggled_after(
        &self,
        callback: impl Fn(&PropertyChange<bool>) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.inner.toggle.connect_toggled_after(callback)
    }

    pub fn connect_clicked(
        &self,
        callback: impl Fn(&()) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.inner.toggle.connect_clicked(callback)
    }

    /// Disconnect an exact presentation/active/click/label registry identity.
    pub fn disconnect(&self, id: HandlerId) -> bool {
        self.inner.changed.disconnect(id)
            || self.inner.toggle.disconnect_toggled(id)
            || self.inner.toggle.disconnect_clicked(id)
            || self.inner.toggle.disconnect_label_changed(id)
    }

    pub fn activate(&self) -> Result<(), WidgetError> {
        self.inner.toggle.activate()
    }

    pub(crate) fn commit_active(
        &self,
        active: bool,
    ) -> Result<Option<PropertyChange<bool>>, WidgetError> {
        self.inner.toggle.commit_active(active)
    }

    pub(crate) fn notify_active(&self) {
        self.inner.toggle.notify_active()
    }

    pub(crate) fn emit_active(&self, change: &PropertyChange<bool>) {
        self.inner.toggle.emit_active(change)
    }
}

fn class_error(error: impl std::error::Error + 'static) -> WidgetClassError {
    WidgetClassError::Drawing(Box::new(error))
}

/// GtkCheckButton's box gadget while draw-indicator is set: the check or radio builtin-icon node
/// leads, vertically centered, the child expands over the rest, inside the Button's CSS box.
pub(crate) struct CheckButtonLayout {
    button: CheckButton,
    indicator: StyleCapture,
    radio: bool,
    checked: bool,
    inconsistent: bool,
    leading_left: bool,
}

impl CheckButtonLayout {
    pub(crate) fn capture(button: &CheckButton) -> Result<Option<Self>, WidgetClassError> {
        if !button.presentation().draw_indicator {
            return Ok(None);
        }
        let widget = button.widget();
        let radio = button.indicator_kind() == CheckIndicatorKind::Radio
            || widget.has_style_type(RADIO_BUTTON_TYPE);
        let state = widget.get_state_flags();
        let flags = WidgetPathState::from_bits(state.bits()).map_err(class_error)?;
        let node = if radio {
            RADIO_INDICATOR_NODE
        } else {
            CHECK_INDICATOR_NODE
        };
        let indicator = widget
            .get_style_context()
            .map_err(|error| WidgetClassError::Style(Box::new(error)))?
            .capture()
            .and_then(|capture| capture.child(node, &[], flags))
            .map_err(class_error)?;
        Ok(Some(Self {
            button: button.clone(),
            indicator,
            radio,
            checked: state.contains(WidgetStateFlags::CHECKED),
            inconsistent: state.contains(WidgetStateFlags::INCONSISTENT),
            leading_left: widget.direction() != WidgetLayoutDirection::RightToLeft,
        }))
    }

    // GtkBuiltinIcon: CSS min-width/min-height, else the default size, plus the node's margin,
    // border and padding; a negative margin can shrink the gadget, never below zero.
    fn indicator_size(&self) -> Result<[i32; 2], WidgetClassError> {
        let style = self.indicator.computed();
        let insets = crate::css_paint::css_gadget_insets(style.clone()).map_err(class_error)?;
        let content = |minimum: u32| {
            if minimum > 0 {
                minimum
            } else {
                DEFAULT_CHECK_INDICATOR_SIZE
            }
        };
        let extent = |content: u32, start: i32, end: i32| {
            let total = i64::from(content) + i64::from(start) + i64::from(end);
            i32::try_from(total.max(0)).map_err(|_| WidgetClassError::InvalidRequest)
        };
        Ok([
            extent(content(style.minimum_width), insets.left, insets.right)?,
            extent(content(style.minimum_height), insets.top, insets.bottom)?,
        ])
    }

    /// The box gadget measure inside the button's CSS box: indicator plus child horizontally,
    /// the larger of both vertically.
    pub(crate) fn measure(
        &self,
        axis: WidgetLayoutAxis,
        for_size: i32,
        child_visible: bool,
        measure_child: impl Fn(i32) -> Result<WidgetAxisSize, WidgetClassError>,
    ) -> Result<WidgetAxisSize, WidgetClassError> {
        let [width, height] = self.indicator_size()?;
        let empty = WidgetAxisSize {
            minimum: 0,
            natural: 0,
        };
        if axis == WidgetLayoutAxis::Horizontal {
            let child = if child_visible {
                measure_child(for_size)?
            } else {
                empty
            };
            return Ok(WidgetAxisSize {
                minimum: child.minimum.saturating_add(width),
                natural: child.natural.saturating_add(width),
            });
        }
        let child = if child_visible {
            let constraint = if for_size > -1 {
                for_size.saturating_sub(width).max(0)
            } else {
                for_size
            };
            measure_child(constraint)?
        } else {
            empty
        };
        Ok(WidgetAxisSize {
            minimum: child.minimum.max(height),
            natural: child.natural.max(height),
        })
    }

    /// The indicator at its natural size on the leading side, vertically centered; the child
    /// gets the rest of the content box; the clip covers the child and the indicator gadget.
    pub(crate) fn allocate(
        &self,
        widget: &WidgetState,
        rectangle: GdkRectangle,
        inner: GdkRectangle,
        baseline: i32,
        child: Option<&WidgetState>,
    ) -> Result<(), WidgetClassError> {
        let [width, height] = self.indicator_size()?;
        let indicator = GdkRectangle {
            x: if self.leading_left {
                inner.x
            } else {
                inner.x.saturating_add(inner.width).saturating_sub(width)
            },
            y: inner.y.saturating_add((inner.height - height) / 2),
            width,
            height,
        };
        self.button.inner.indicator_allocation.set(Some(indicator));
        let mut clip = rectangle;
        if let Some(child) = child {
            let area = GdkRectangle {
                x: if self.leading_left {
                    inner.x.saturating_add(width)
                } else {
                    inner.x
                },
                y: inner.y,
                width: inner.width.saturating_sub(width).max(0),
                height: inner.height,
            };
            child.size_allocate_with_baseline(area, baseline)?;
            clip = clip.union(&child.clip()).map_err(class_error)?;
        }
        let gadget =
            crate::css_paint::css_gadget_clip(self.indicator.computed(), indicator, None)
                .map_err(class_error)?;
        clip = clip.union(&gadget).map_err(class_error)?;
        widget.set_allocation_clip(clip)
    }

    /// The indicator node's CSS box, then its builtin check or option ink (or -gtk-icon-source
    /// image) in the content box, chosen by the checked and inconsistent state.
    pub(crate) fn draw(&self, context: &WidgetDrawContext) -> Result<(), WidgetClassError> {
        let Some(allocation) = self.button.inner.indicator_allocation.get() else {
            return Ok(());
        };
        let computed = self.indicator.computed();
        let skip_unchecked_builtin = !self.checked
            && !self.inconsistent
            && matches!(
                computed.icon_source,
                Some(crate::css::CssIconSource::Builtin { .. })
            );
        crate::container::draw_css_style_box(computed.clone(), context, allocation)?;
        if skip_unchecked_builtin {
            return Ok(());
        }
        let content =
            crate::css_paint::css_gadget_content(computed.clone(), allocation).map_err(class_error)?;
        if content.width <= 0 || content.height <= 0 {
            return Ok(());
        }
        if self.radio && self.checked && !self.inconsistent {
            if let Some((dot_rect, radius, color)) =
                crate::css_paint::builtin_option_dot(&computed, content)
            {
                if context
                    .fill_rounded_box(
                        dot_rect,
                        radius,
                        color,
                        0,
                        crate::surface::RgbaPixel::TRANSPARENT,
                    )
                    .map_err(class_error)?
                {
                    return Ok(());
                }
            }
        }
        let request = crate::css_paint::CssIconPaintRequest {
            bounds: LogicalRect {
                x: f64::from(content.x),
                y: f64::from(content.y),
                width: f64::from(content.width),
                height: f64::from(content.height),
            },
            clip: None,
            device_scale: context.device_scale(),
            flatten: crate::vector_path::FlattenOptions::default(),
            image_resources: None,
            image_decode_options: crate::png::PngDecodeOptions {
                unmarked_profile: Some(crate::color::RgbProfile::Srgb),
                ..crate::png::PngDecodeOptions::default()
            },
        };
        let paint = request
            .paint_toggle_indicator(&self.indicator, self.radio, self.checked, self.inconsistent)
            .map_err(class_error)?;
        context
            .paint_vector_paints(&paint.clipped_fills)
            .map_err(class_error)
    }
}
