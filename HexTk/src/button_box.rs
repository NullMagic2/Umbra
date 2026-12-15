//! Module: hex_toolkit.button_box
//! Purpose: Own source-style button grouping and measured per-child allocations.
//! Created: 2026-10-27
//! Architecture: WidgetBox retains exact bodies. The concrete WidgetClass measures
//! live children, normalizes compatible sizes, and dispatches allocations inside the
//! node's CSS box; child style properties supply legacy minimum/padding values.
//! Provenance: GTK3.24.52 gtkbbox.c, LGPL-2.0-or-later.

use crate::box_layout::{BOX_PADDING_EDGES, BoxOrientation};
use crate::container::{CssBoxExtents, draw_css_box};
use crate::geometry::GdkRectangle;
use crate::signal::{HandlerId, Signal};
use crate::style_context::{StyleContext, StyleContextError};
use crate::widget::{WidgetClass, WidgetClassError, WidgetError, WidgetState};
use crate::widget_box::{WidgetBox, WidgetBoxBaselinePosition, WidgetBoxChildId, WidgetBoxError};
use crate::widget_box_measure::WidgetBoxMeasureError;
use crate::widget_layout::{
    NO_WIDGET_BASELINE, WidgetAlignment, WidgetAxisAllocation, WidgetAxisSize, WidgetBaselines,
    WidgetLayoutAxis, WidgetLayoutDirection, WidgetLayoutError, WidgetRequestMode,
};
use crate::widget_object::{OwnedWidget, WidgetObject};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::{Rc, Weak};

pub const DEFAULT_BUTTON_MIN_WIDTH: i32 = 85;
pub const DEFAULT_BUTTON_MIN_HEIGHT: i32 = 27;
pub const DEFAULT_BUTTON_INTERNAL_XPAD: i32 = 4;
const SIZE_GROUP_RATIO_NUMERATOR: i64 = 3;
const SIZE_GROUP_RATIO_DENOMINATOR: i64 = 2;
const LAYOUT_STYLE_PROPERTY: &str = "layout-style";
/// GTK3 ButtonBox style properties, in ButtonBoxMetrics field order.
const BUTTON_BOX_STYLE_PROPERTIES: [&str; 4] = [
    "child-min-width",
    "child-min-height",
    "child-internal-pad-x",
    "child-internal-pad-y",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ButtonBoxStyle {
    Spread,
    Edge,
    Start,
    End,
    Center,
    Expand,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ButtonBoxMetrics {
    pub minimum_width: i32,
    pub minimum_height: i32,
    pub internal_xpad: i32,
    pub internal_ypad: i32,
}

impl Default for ButtonBoxMetrics {
    fn default() -> Self {
        Self {
            minimum_width: DEFAULT_BUTTON_MIN_WIDTH,
            minimum_height: DEFAULT_BUTTON_MIN_HEIGHT,
            internal_xpad: DEFAULT_BUTTON_INTERNAL_XPAD,
            internal_ypad: 0,
        }
    }
}

/// Layout-style change (child None) or a child policy change (secondary, non-homogeneous).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ButtonBoxNotification {
    pub child: Option<WidgetBoxChildId>,
    pub property: &'static str,
    pub layout: Option<ButtonBoxStyle>,
}

#[derive(Debug)]
pub enum ButtonBoxError {
    Widget(WidgetError),
    Class(WidgetClassError),
    Style(StyleContextError),
    StyleProperty(crate::widget::WidgetStyleError),
    Box(WidgetBoxError),
    Measure(WidgetBoxMeasureError),
    InvalidValue,
    MissingChild,
    Overflow,
}

impl std::fmt::Display for ButtonBoxError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "button box: {self:?}")
    }
}

impl std::error::Error for ButtonBoxError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(source) => Some(source),
            Self::Class(source) => Some(source),
            Self::Style(source) => Some(source),
            Self::StyleProperty(source) => Some(source),
            Self::Box(source) => Some(source),
            Self::Measure(source) => Some(source),
            _ => None,
        }
    }
}

impl From<WidgetError> for ButtonBoxError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<WidgetClassError> for ButtonBoxError {
    fn from(error: WidgetClassError) -> Self {
        Self::Class(error)
    }
}

impl From<WidgetBoxError> for ButtonBoxError {
    fn from(error: WidgetBoxError) -> Self {
        Self::Box(error)
    }
}

impl From<WidgetBoxMeasureError> for ButtonBoxError {
    fn from(error: WidgetBoxMeasureError) -> Self {
        Self::Measure(error)
    }
}

fn to_i32(value: i64) -> Result<i32, ButtonBoxError> {
    i32::try_from(value).map_err(|_| ButtonBoxError::Overflow)
}

#[derive(Clone, Copy, Default)]
struct ChildPolicy {
    secondary: bool,
    non_homogeneous: bool,
}

struct Inner {
    body: WidgetBox,
    style: Cell<ButtonBoxStyle>,
    style_context: StyleContext,
    metrics: Cell<Option<ButtonBoxMetrics>>,
    policies: RefCell<BTreeMap<WidgetBoxChildId, ChildPolicy>>,
    changed: Signal<ButtonBoxNotification>,
    error: RefCell<Option<ButtonBoxError>>,
}

struct ButtonBoxClass(Weak<Inner>);

impl ButtonBoxClass {
    /// Class callbacks cannot return errors; a failure is kept for take_error.
    fn run<T>(&self, operation: impl FnOnce(&ButtonBox) -> Result<T, ButtonBoxError>) -> Option<T> {
        let owner = ButtonBox(self.0.upgrade()?);
        operation(&owner)
            .map_err(|error| owner.0.error.replace(Some(error)))
            .ok()
    }

    // The buttonbox gadget (or the box gadget for Expand) adds the node's CSS box around the
    // content request, as gtk_css_gadget_get_preferred_size does.
    fn measure(&self, axis: WidgetLayoutAxis, for_size: i32) -> (WidgetAxisSize, WidgetBaselines) {
        let no_baseline = WidgetBaselines {
            minimum: NO_WIDGET_BASELINE,
            natural: NO_WIDGET_BASELINE,
        };
        let refused = (
            WidgetAxisSize {
                minimum: -1,
                natural: -1,
            },
            no_baseline,
        );
        self.run(|owner| {
            let extents = CssBoxExtents::of(&owner.widget())?;
            let other = match axis {
                WidgetLayoutAxis::Horizontal => WidgetLayoutAxis::Vertical,
                WidgetLayoutAxis::Vertical => WidgetLayoutAxis::Horizontal,
            };
            let for_size = extents.content_constraint(other, for_size);
            let (size, baselines) = if owner.get_layout() == ButtonBoxStyle::Expand {
                let measured = owner.0.body.measure_widgets(axis, for_size)?;
                (measured.size, measured.baselines.unwrap_or(no_baseline))
            } else {
                let layout = owner.measure_children()?;
                let horizontal = axis == WidgetLayoutAxis::Horizontal;
                let (size, baseline) = owner.request(&layout, horizontal)?;
                let baselines = if axis == WidgetLayoutAxis::Vertical {
                    WidgetBaselines {
                        minimum: baseline,
                        natural: baseline,
                    }
                } else {
                    no_baseline
                };
                (
                    WidgetAxisSize {
                        minimum: size,
                        natural: size,
                    },
                    baselines,
                )
            };
            Ok((
                extents.request(axis, size)?,
                WidgetBaselines {
                    minimum: extents.outer_baseline(baselines.minimum),
                    natural: extents.outer_baseline(baselines.natural),
                },
            ))
        })
        .unwrap_or(refused)
    }
}

impl WidgetClass for ButtonBoxClass {
    fn can_draw_directly(&self) -> bool {
        true
    }

    fn draw_checked(&self, draw: &crate::widget::WidgetDraw) -> Result<bool, WidgetClassError> {
        draw_css_box(&draw.widget, &draw.context, draw.widget.allocation())?;
        crate::container::draw_container_children(draw)
    }

    fn map<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(widget.map_container_default())
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(widget.unmap_container_default())
    }

    fn adjust_size_request(
        &self,
        widget: &WidgetState,
        axis: WidgetLayoutAxis,
        request: WidgetAxisSize,
    ) -> Result<WidgetAxisSize, WidgetLayoutError> {
        crate::container::adjust_container_size_request(widget, axis, request)
    }

    fn adjust_size_allocation(
        &self,
        widget: &WidgetState,
        axis: WidgetLayoutAxis,
        allocation: WidgetAxisAllocation,
    ) -> Result<WidgetAxisAllocation, WidgetLayoutError> {
        crate::container::adjust_container_size_allocation(widget, axis, allocation)
    }

    fn adjust_baseline_request(
        &self,
        widget: &WidgetState,
        baselines: WidgetBaselines,
    ) -> Result<WidgetBaselines, WidgetLayoutError> {
        crate::container::adjust_container_baseline_request(widget, baselines)
    }

    fn adjust_baseline_allocation(
        &self,
        widget: &WidgetState,
        baseline: i32,
    ) -> Result<i32, WidgetLayoutError> {
        crate::container::adjust_container_baseline_allocation(widget, baseline)
    }

    fn direction_changed(&self, widget: &WidgetState, _previous: WidgetLayoutDirection) {
        if let Some(owner) = self.0.upgrade().map(ButtonBox) {
            owner.0.body.reverse_css_children(widget.direction());
        }
        let _ = widget.queue_resize();
    }

    fn get_request_mode(&self, _widget: &WidgetState) -> WidgetRequestMode {
        self.run(|owner| Ok(owner.0.body.request_mode_widgets()?))
            .unwrap_or(WidgetRequestMode::ConstantSize)
    }

    fn get_preferred_width(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal, -1).0
    }

    fn get_preferred_height(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical, -1).0
    }

    fn get_preferred_width_for_height(&self, _widget: &WidgetState, height: i32) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal, height).0
    }

    fn get_preferred_height_for_width(&self, _widget: &WidgetState, width: i32) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical, width).0
    }

    fn has_baseline_support(&self, _widget: &WidgetState) -> bool {
        true
    }

    fn get_preferred_height_and_baseline_for_width(
        &self,
        _widget: &WidgetState,
        width: i32,
    ) -> (WidgetAxisSize, WidgetBaselines) {
        self.measure(WidgetLayoutAxis::Vertical, width)
    }

    // The gadget removes the CSS box before child allocation; the clip stays the allocation.
    fn size_allocate(
        &self,
        widget: &WidgetState,
        rectangle: GdkRectangle,
        baseline: i32,
    ) -> Result<(), WidgetClassError> {
        widget.set_allocation(rectangle)?;
        self.run(|owner| {
            let extents = CssBoxExtents::of(widget)?;
            let content = extents.content_box(rectangle);
            owner.allocate(content, extents.content_baseline(baseline))
        })
        .map(drop)
        .ok_or(WidgetClassError::InvalidRequest)
    }
}

struct MeasuredChild {
    id: WidgetBoxChildId,
    widget: WidgetState,
    width: i64,
    height: i64,
    baseline: i32,
    secondary: bool,
}

/// Normalized gtkbbox child sizes plus the box settings they were measured with.
struct Layout {
    horizontal: bool,
    spacing: i64,
    baseline_position: WidgetBoxBaselinePosition,
    children: Vec<MeasuredChild>,
    baseline: i64,
    baseline_height: i64,
}

#[derive(Clone)]
pub struct ButtonBox(Rc<Inner>);

impl WidgetObject for ButtonBox {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn add_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildAdditionError> {
        self.add(child.clone())
            .map(drop)
            .map_err(crate::widget_object::WidgetChildAdditionError::class)
    }

    fn remove_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildRemovalError> {
        let target = child.widget_state();
        let id = self
            .0
            .body
            .snapshot()
            .children
            .iter()
            .find(|entry| entry.widget.shares_state_with(&target))
            .map(|entry| entry.id)
            .ok_or(crate::widget_object::WidgetChildRemovalError::NotChild)?;
        self.remove(id)
            .map_err(crate::widget_object::WidgetChildRemovalError::class)
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.body.show_all_children()
    }
}

impl ButtonBox {
    /// Edge layout, zero spacing and the default child style properties installed.
    pub fn new(orientation: BoxOrientation) -> Self {
        let owner = Self(Rc::new_cyclic(|weak| {
            let class = Rc::new(ButtonBoxClass(weak.clone()));
            let widget = WidgetState::with_builtin_class(class, "GtkButtonBox", "buttonbox");
            let body = WidgetBox::with_widget(widget, orientation, 0);
            let style_context = body
                .widget()
                .get_style_context()
                .expect("fresh button box style");
            Inner {
                body,
                style: Cell::new(ButtonBoxStyle::Edge),
                style_context,
                metrics: Cell::new(None),
                policies: RefCell::new(BTreeMap::new()),
                changed: Signal::new(),
                error: RefCell::new(None),
            }
        }));
        let defaults = ButtonBoxMetrics::default();
        let values = [
            defaults.minimum_width,
            defaults.minimum_height,
            defaults.internal_xpad,
            defaults.internal_ypad,
        ];
        let style_class = owner.widget().style_class();
        for (name, value) in BUTTON_BOX_STYLE_PROPERTIES.into_iter().zip(values) {
            if style_class.find_style_property(name).is_none() {
                style_class
                    .install_style_property(crate::style_values::StylePropertySpec {
                        name: name.to_owned(),
                        default: crate::style_values::StyleValue::Number(f64::from(value)),
                    })
                    .expect("fresh button box style property");
            }
        }
        owner
    }

    pub fn horizontal() -> Self {
        Self::new(BoxOrientation::Horizontal)
    }

    pub fn vertical() -> Self {
        Self::new(BoxOrientation::Vertical)
    }

    /// gtk_hbutton_box_new: a horizontal GtkHButtonBox with the default edge layout.
    pub fn new_hbutton_box() -> Self {
        let owner = Self::horizontal();
        owner
            .widget()
            .set_constructed_type("GtkHButtonBox", "buttonbox");
        owner
    }

    /// gtk_vbutton_box_new: a vertical GtkVButtonBox with the default edge layout.
    pub fn new_vbutton_box() -> Self {
        let owner = Self::vertical();
        owner
            .widget()
            .set_constructed_type("GtkVButtonBox", "buttonbox");
        owner
    }

    pub fn widget(&self) -> WidgetState {
        self.0.body.widget()
    }

    /// GtkContainer border-width: empty space the automatic size adjustment keeps around the
    /// children; changes notify border-width and queue a resize once realized.
    pub fn border_width(&self) -> u16 {
        self.widget().container_border_width()
    }

    pub fn set_border_width(&self, width: u16) -> Result<(), crate::widget::WidgetError> {
        self.widget().set_container_border_width(width)
    }

    pub fn body(&self) -> WidgetBox {
        self.0.body.clone()
    }

    pub fn style_context(&self) -> StyleContext {
        self.0.style_context.clone()
    }

    /// Latest failure from a measure or allocation class callback.
    pub fn take_error(&self) -> Option<ButtonBoxError> {
        self.0.error.borrow_mut().take()
    }

    fn child_widget(&self, id: WidgetBoxChildId) -> Result<WidgetState, ButtonBoxError> {
        self.0
            .body
            .snapshot()
            .children
            .into_iter()
            .find(|entry| entry.id == id)
            .map(|entry| entry.widget)
            .ok_or(ButtonBoxError::MissingChild)
    }

    pub fn add(&self, child: OwnedWidget) -> Result<WidgetBoxChildId, ButtonBoxError> {
        Ok(self.0.body.pack_start(child, true, true, 0)?)
    }

    pub fn remove(&self, child: WidgetBoxChildId) -> Result<(), ButtonBoxError> {
        self.0.body.remove(child)?;
        self.0.policies.borrow_mut().remove(&child);
        Ok(())
    }

    pub fn get_layout(&self) -> ButtonBoxStyle {
        self.0.style.get()
    }

    pub fn get_property(&self, name: &str) -> Result<ButtonBoxStyle, ButtonBoxError> {
        if name != LAYOUT_STYLE_PROPERTY {
            return Err(ButtonBoxError::InvalidValue);
        }
        Ok(self.get_layout())
    }

    /// Sets layout-style while property notifications are frozen.
    pub fn set_property(&self, name: &str, value: ButtonBoxStyle) -> Result<(), ButtonBoxError> {
        if name != LAYOUT_STYLE_PROPERTY {
            return Err(ButtonBoxError::InvalidValue);
        }
        let _freeze = self.widget().freeze_property_notify();
        self.set_layout(value)
    }

    /// Expand links the buttons (linked class, zero spacing, homogeneous box); a
    /// failing step stops the sequence without rolling back earlier steps.
    pub fn set_layout(&self, style: ButtonBoxStyle) -> Result<(), ButtonBoxError> {
        self.widget().ensure_live()?;
        if self.get_layout() == style {
            return Ok(());
        }
        self.0.style.set(style);
        let expand = style == ButtonBoxStyle::Expand;
        if expand {
            self.0
                .style_context
                .add_class("linked")
                .map_err(ButtonBoxError::Style)?;
        } else {
            self.0.style_context.remove_class("linked");
        }
        if expand {
            self.0.body.set_spacing(0)?;
        }
        self.0.body.set_homogeneous(expand)?;
        self.widget().notify_property(LAYOUT_STYLE_PROPERTY);
        self.0.changed.emit(&ButtonBoxNotification {
            child: None,
            property: LAYOUT_STYLE_PROPERTY,
            layout: Some(style),
        });
        Ok(self.widget().queue_resize()?)
    }

    pub fn connect_property_notify(
        &self,
        callback: impl Fn(&ButtonBoxNotification) + 'static,
    ) -> HandlerId {
        let weak = Rc::downgrade(&self.0);
        self.widget()
            .connect_notify(Some(LAYOUT_STYLE_PROPERTY), move |_| {
                if let Some(inner) = weak.upgrade() {
                    callback(&ButtonBoxNotification {
                        child: None,
                        property: LAYOUT_STYLE_PROPERTY,
                        layout: Some(inner.style.get()),
                    });
                }
            })
    }

    pub fn disconnect_property_notify(&self, handler: HandlerId) -> bool {
        self.widget().disconnect_notify(handler)
    }

    fn policy(&self, child: WidgetBoxChildId) -> Result<ChildPolicy, ButtonBoxError> {
        self.child_widget(child)?;
        Ok(self
            .0
            .policies
            .borrow()
            .get(&child)
            .copied()
            .unwrap_or_default())
    }

    pub fn get_child_secondary(&self, child: WidgetBoxChildId) -> Result<bool, ButtonBoxError> {
        Ok(self.policy(child)?.secondary)
    }

    pub fn get_child_non_homogeneous(
        &self,
        child: WidgetBoxChildId,
    ) -> Result<bool, ButtonBoxError> {
        Ok(self.policy(child)?.non_homogeneous)
    }

    /// Stores the policy, emits child-notify, moves an Expand secondary child to the start (else
    /// the end), queues a resize when both are visible, then emits changed.
    fn set_child_policy(
        &self,
        child: WidgetBoxChildId,
        property: &'static str,
        update: impl FnOnce(&mut ChildPolicy),
    ) -> Result<(), ButtonBoxError> {
        self.widget().ensure_live()?;
        let widget = self.child_widget(child)?;
        let children = self.0.body.snapshot().children;
        let policy = {
            let mut policies = self.0.policies.borrow_mut();
            policies.retain(|id, _| children.iter().any(|entry| entry.id == *id));
            let policy = policies.entry(child).or_default();
            update(policy);
            *policy
        };
        widget.child_notify(property)?;
        if property == "secondary" && self.get_layout() == ButtonBoxStyle::Expand {
            let last = to_i32(children.len().saturating_sub(1) as i64)?;
            self.0
                .body
                .reorder_child(child, if policy.secondary { 0 } else { last })?;
        }
        if self.widget().is_visible() && widget.is_visible() {
            widget.queue_resize()?;
        }
        self.0.changed.emit(&ButtonBoxNotification {
            child: Some(child),
            property,
            layout: None,
        });
        Ok(())
    }

    pub fn set_child_secondary(
        &self,
        child: WidgetBoxChildId,
        secondary: bool,
    ) -> Result<(), ButtonBoxError> {
        self.set_child_policy(child, "secondary", |policy| policy.secondary = secondary)
    }

    pub fn set_child_non_homogeneous(
        &self,
        child: WidgetBoxChildId,
        value: bool,
    ) -> Result<(), ButtonBoxError> {
        self.set_child_policy(child, "non-homogeneous", |policy| {
            policy.non_homogeneous = value
        })
    }

    /// Explicit metrics replace the child style properties until cleared with None.
    pub fn set_metrics(&self, metrics: Option<ButtonBoxMetrics>) -> Result<(), ButtonBoxError> {
        self.widget().ensure_live()?;
        let Some(metrics) = metrics else {
            if self.0.metrics.take().is_some() {
                self.widget().queue_resize()?;
            }
            return Ok(());
        };
        let values = [
            metrics.minimum_width,
            metrics.minimum_height,
            metrics.internal_xpad,
            metrics.internal_ypad,
        ];
        if values.iter().any(|value| *value < 0) {
            return Err(ButtonBoxError::InvalidValue);
        }
        if self.0.metrics.replace(Some(metrics)) != Some(metrics) {
            self.widget().queue_resize()?;
            self.widget().queue_draw()?;
        }
        Ok(())
    }

    /// Explicit metrics, else child-min-width/height and child-internal-pad-x/y from the style.
    pub fn metrics(&self) -> Result<ButtonBoxMetrics, ButtonBoxError> {
        if let Some(metrics) = self.0.metrics.get() {
            return Ok(metrics);
        }
        let values = self
            .widget()
            .style_get(&BUTTON_BOX_STYLE_PROPERTIES)
            .map_err(ButtonBoxError::StyleProperty)?;
        let number = |index: usize| match values.get(index) {
            Some(crate::style_values::StyleValue::Number(value))
                if value.is_finite() && *value >= 0.0 && *value <= f64::from(i32::MAX) =>
            {
                Ok(*value as i32)
            }
            _ => Err(ButtonBoxError::InvalidValue),
        };
        Ok(ButtonBoxMetrics {
            minimum_width: number(0)?,
            minimum_height: number(1)?,
            internal_xpad: number(2)?,
            internal_ypad: number(3)?,
        })
    }

    pub fn connect_changed(
        &self,
        callback: impl Fn(&ButtonBoxNotification) + 'static,
    ) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, id: HandlerId) -> bool {
        self.0.changed.disconnect(id)
    }

    pub fn set_changed_handler_blocked(&self, id: HandlerId, blocked: bool) -> bool {
        self.0.changed.set_blocked(id, blocked)
    }

    /// Measures visible minimum sizes plus internal padding, then gives every child within 3/2 of
    /// the average (or all when homogeneous) the group's largest width/height, as gtkbbox does.
    fn measure_children(&self) -> Result<Layout, ButtonBoxError> {
        let snapshot = self.0.body.snapshot();
        let metrics = self.metrics()?;
        let horizontal = snapshot.orientation == BoxOrientation::Horizontal;
        let x_padding = i64::from(metrics.internal_xpad) * i64::from(BOX_PADDING_EDGES);
        let y_padding = i64::from(metrics.internal_ypad) * i64::from(BOX_PADDING_EDGES);
        let mut children = Vec::new();
        let (mut sum_width, mut sum_height, mut max_above, mut max_below) = (0, 0, 0, 0);
        let mut have_baseline = false;
        for entry in snapshot.children.iter().filter(|entry| entry.visible) {
            let (minimum, baseline) = entry.widget.preferred_minimum_and_baseline()?;
            let width = i64::from(minimum.width) + x_padding;
            let height = i64::from(minimum.height) + y_padding;
            let baseline = if horizontal
                && entry.layout.vertical == WidgetAlignment::Baseline
                && baseline >= 0
            {
                let baseline = baseline
                    .checked_add(metrics.internal_ypad)
                    .ok_or(ButtonBoxError::Overflow)?;
                have_baseline = true;
                max_above = max_above.max(i64::from(baseline));
                max_below = max_below.max(height - i64::from(baseline));
                baseline
            } else {
                NO_WIDGET_BASELINE
            };
            sum_width += width;
            sum_height += height;
            let secondary = self.policy(entry.id)?.secondary;
            children.push(MeasuredChild {
                id: entry.id,
                widget: entry.widget.clone(),
                width,
                height,
                baseline,
                secondary,
            });
        }
        let count = (children.len() as i64).max(1);
        let (avg_width, avg_height) = (sum_width / count, sum_height / count);
        let grouped = |size: i64, average: i64, non_homogeneous: bool| {
            snapshot.homogeneous
                || !non_homogeneous
                    && size * SIZE_GROUP_RATIO_DENOMINATOR < average * SIZE_GROUP_RATIO_NUMERATOR
        };
        let mut width = i64::from(metrics.minimum_width);
        let mut height = i64::from(metrics.minimum_height);
        let (mut above, mut below) = (0_i64, 0_i64);
        let mut groups = Vec::with_capacity(children.len());
        for child in &children {
            let non_homogeneous = self.policy(child.id)?.non_homogeneous;
            let group_width = grouped(child.width, avg_width, non_homogeneous);
            let group_height = grouped(child.height, avg_height, non_homogeneous);
            if group_width {
                width = width.max(child.width);
            }
            if group_height && child.baseline >= 0 {
                above = above.max(i64::from(child.baseline));
                below = below.max(child.height - i64::from(child.baseline));
            } else if group_height {
                height = height.max(child.height);
            }
            groups.push((group_width, group_height));
        }
        height = height.max(above + below);
        for (child, (group_width, group_height)) in children.iter_mut().zip(groups) {
            if group_width {
                child.width = width;
            }
            if group_height {
                child.height = height;
                if child.baseline >= 0 {
                    child.baseline = to_i32(above)?;
                }
            }
        }
        Ok(Layout {
            horizontal,
            spacing: i64::from(snapshot.spacing),
            baseline_position: snapshot.baseline_position,
            children,
            baseline: if have_baseline { max_above } else { -1 },
            baseline_height: max_above + max_below,
        })
    }

    fn request(&self, layout: &Layout, horizontal: bool) -> Result<(i32, i32), ButtonBoxError> {
        if layout.children.is_empty() {
            return Ok((0, NO_WIDGET_BASELINE));
        }
        let main = layout.horizontal;
        let (mut sum, mut cross, mut above, mut below) = (0_i64, 0_i64, 0_i64, 0_i64);
        for child in &layout.children {
            let (main_size, cross_size) = if main {
                (child.width, child.height)
            } else {
                (child.height, child.width)
            };
            sum += main_size;
            if main && child.baseline >= 0 {
                above = above.max(i64::from(child.baseline));
                below = below.max(child.height - i64::from(child.baseline));
            } else {
                cross = cross.max(cross_size);
            }
        }
        cross = cross.max(above + below);
        let mut baseline = layout.baseline;
        if baseline >= 0 {
            baseline += match layout.baseline_position {
                WidgetBoxBaselinePosition::Top => 0,
                WidgetBoxBaselinePosition::Center => (cross - (above + below)) / 2,
                WidgetBoxBaselinePosition::Bottom => cross - (above + below),
            };
        }
        let count = layout.children.len() as i64;
        let gaps = if self.get_layout() == ButtonBoxStyle::Spread {
            count + 1
        } else {
            count - 1
        };
        let extent = if horizontal == main {
            sum + gaps * layout.spacing
        } else {
            cross
        };
        Ok((to_i32(extent)?, to_i32(baseline)?))
    }

    /// Allocates children and returns the rectangles given to each visible child.
    pub fn allocate(
        &self,
        allocation: GdkRectangle,
        baseline: i32,
    ) -> Result<Vec<(WidgetBoxChildId, GdkRectangle)>, ButtonBoxError> {
        if allocation.width < 0 || allocation.height < 0 || baseline < -1 {
            return Err(ButtonBoxError::InvalidValue);
        }
        if self.get_layout() == ButtonBoxStyle::Expand {
            self.0.body.allocate_widgets(allocation, baseline)?;
            let children = self.0.body.snapshot().children.into_iter();
            return Ok(children
                .filter(|child| child.visible)
                .map(|child| (child.id, child.widget.allocation()))
                .collect());
        }
        let layout = self.measure_children()?;
        if layout.children.is_empty() {
            return Ok(Vec::new());
        }
        let horizontal = layout.horizontal;
        let (main_origin, cross_origin, main_size, cross_size) = if horizontal {
            (
                allocation.x,
                allocation.y,
                allocation.width,
                allocation.height,
            )
        } else {
            (
                allocation.y,
                allocation.x,
                allocation.height,
                allocation.width,
            )
        };
        let (main_origin, cross_origin) = (i64::from(main_origin), i64::from(cross_origin));
        let (main_size, cross_size) = (i64::from(main_size), i64::from(cross_size));
        let main_extent = |child: &MeasuredChild| {
            if horizontal {
                child.width
            } else {
                child.height
            }
        };
        let n = layout.children.len() as i64;
        let secondaries = layout
            .children
            .iter()
            .filter(|child| child.secondary)
            .count() as i64;
        let primaries = n - secondaries;
        let extent_sum = |secondary: bool| -> i64 {
            layout
                .children
                .iter()
                .filter(|child| child.secondary == secondary)
                .map(main_extent)
                .sum()
        };
        let (primary_size, secondary_size) = (extent_sum(false), extent_sum(true));
        let total = primary_size + secondary_size;
        let spacing = layout.spacing;
        let (gap, mut primary, mut secondary) = match self.get_layout() {
            ButtonBoxStyle::Spread => {
                let gap = (main_size - total) / (n + 1);
                (
                    gap,
                    main_origin + gap,
                    main_origin + gap + primary_size + primaries * gap,
                )
            }
            ButtonBoxStyle::Edge if n >= 2 => {
                let gap = (main_size - total) / (n - 1);
                (
                    gap,
                    main_origin,
                    main_origin + primary_size + primaries * gap,
                )
            }
            ButtonBoxStyle::Edge => {
                let position = main_origin + (main_size - total) / 2;
                (main_size, position, position)
            }
            ButtonBoxStyle::Start => (
                spacing,
                main_origin,
                main_origin + main_size - secondary_size - spacing * (secondaries - 1),
            ),
            ButtonBoxStyle::End => (
                spacing,
                main_origin + main_size - primary_size - spacing * (primaries - 1),
                main_origin,
            ),
            ButtonBoxStyle::Center => (
                spacing,
                main_origin
                    + (main_size - primary_size - spacing * (primaries - 1)) / 2
                    + (secondary_size + secondaries * spacing) / 2,
                main_origin,
            ),
            ButtonBoxStyle::Expand => unreachable!("Expand allocates through the box body"),
        };
        let height = i64::from(allocation.height);
        let resolved_baseline = if layout.baseline < 0 {
            -1
        } else {
            match layout.baseline_position {
                WidgetBoxBaselinePosition::Top => layout.baseline,
                WidgetBoxBaselinePosition::Center => {
                    layout.baseline + (height - layout.baseline_height) / 2
                }
                WidgetBoxBaselinePosition::Bottom => {
                    height - (layout.baseline_height - layout.baseline)
                }
            }
        };
        let right_to_left = self.widget().direction() == WidgetLayoutDirection::RightToLeft;
        let mut result = Vec::with_capacity(layout.children.len());
        for child in &layout.children {
            let child_main = main_extent(child);
            let child_cross = if horizontal {
                child.height
            } else {
                child.width
            };
            let cursor = if child.secondary {
                &mut secondary
            } else {
                &mut primary
            };
            let mut position = *cursor;
            *cursor += child_main + gap;
            if horizontal && right_to_left {
                position = main_origin + main_size - (position + child_main - main_origin);
            }
            let cross_position = if horizontal && child.baseline >= 0 && resolved_baseline >= 0 {
                cross_origin + resolved_baseline - i64::from(child.baseline)
            } else {
                cross_origin + (cross_size - child_cross) / 2
            };
            let (x, y) = if horizontal {
                (position, cross_position)
            } else {
                (cross_position, position)
            };
            let rectangle = GdkRectangle {
                x: to_i32(x)?,
                y: to_i32(y)?,
                width: to_i32(child.width)?,
                height: to_i32(child.height)?,
            };
            let child_baseline = if horizontal { child.baseline } else { -1 };
            child
                .widget
                .size_allocate_with_baseline(rectangle, child_baseline)?;
            result.push((child.id, rectangle));
        }
        Ok(result)
    }
}
