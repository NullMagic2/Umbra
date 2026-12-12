//! Module: hex_toolkit.search_bar
//! Purpose: Own a concrete search toolbar and source-derived reveal/entry policy.
//! Created: 2026-10-07
//! Architecture: Revealer, WidgetBox, Button, Image and SizeGroup own the template bodies; the
//! bin class measures, allocates and draws the Revealer (which animates on its frame clock),
//! and opening focuses the Entry without selecting text. Event adapters forward to the
//! connected Entry before reveal; a static capture path remains for caller-supplied metrics.
//! Provenance: GTK 3.24.52 gtksearchbar.c and ui/gtksearchbar.ui, Bastien Nocera, Red Hat/GTK
//! contributors, LGPL-2.0-or-later; independently translated Rust.

#![deny(unsafe_code)]

use crate::box_layout::BoxOrientation;
use crate::entry::{Entry, WeakEntry};
use crate::geometry::GdkRectangle;
use crate::geometry::PixelRect;
use crate::identity::OwnerId;
use crate::layout::{LayoutError, RequestedSize};
use crate::revealer::{
    Revealer, RevealerError, RevealerProperty, RevealerPropertyNotification, RevealerSnapshot,
};
use crate::revealer_layout::{
    RevealerAllocation, RevealerLayout, RevealerLayoutError, RevealerLayoutPolicy,
    RevealerLayoutStyle,
};
use crate::search_entry::{
    SEARCH_STOP_KEYVAL, SearchEntry, SearchEntryError, SearchEventForwarder, WeakSearchEntry,
    forward_search_event, realize_search_entry, search_event_excluded,
};
use crate::signal::{HandlerId, Signal};
use crate::size_group::{
    SizeGroup, SizeGroupError, SizeGroupMode, SizeGroupRegistry, SizeGroupRequest,
    SizeGroupWidgetId,
};
use crate::widget::{
    Button, ButtonRelief, WeakWidgetState, WidgetChange, WidgetClass, WidgetClassError,
    WidgetError, WidgetEventKind, WidgetNativeClassFuture, WidgetParentError, WidgetState,
};
use crate::widget_box::{
    WidgetBox, WidgetBoxAllocation, WidgetBoxChildId, WidgetBoxChildRequest, WidgetBoxError,
    WidgetBoxLayoutCapture, WidgetBoxMeasurement, WidgetBoxSnapshot,
};
use crate::widget_layout::{
    WidgetAlignment, WidgetAxisAllocation, WidgetAxisSize, WidgetBaselines, WidgetLayoutAxis,
    WidgetLayoutDirection, WidgetLayoutError, WidgetRequestMode,
};
use crate::widget_object::{OwnedWidget, WidgetObject};
use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::{Rc, Weak};

/// Pinned template border and between-group spacing, in logical pixels.
pub const SEARCH_BAR_TEMPLATE_INSET: u32 = 6;
/// A container border applies to both opposite sides of an axis.
const SEARCH_BAR_BORDER_SIDES: i32 = 2;
const SEARCH_BAR_PROPERTIES: [&str; 2] = ["search-mode-enabled", "show-close-button"];
/// Template close Button: a menu-size window-close-symbolic Image and the "close" class.
const SEARCH_BAR_CLOSE_ICON: &str = "window-close-symbolic";
const SEARCH_BAR_CLOSE_CLASS: &str = "close";
const NO_SEARCH_BASELINES: WidgetBaselines = WidgetBaselines {
    minimum: crate::widget_layout::NO_WIDGET_BASELINE,
    natural: crate::widget_layout::NO_WIDGET_BASELINE,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SearchBarProperty {
    SearchModeEnabled,
    ShowCloseButton,
}

impl SearchBarProperty {
    fn name(self) -> &'static str {
        match self {
            Self::SearchModeEnabled => SEARCH_BAR_PROPERTIES[0],
            Self::ShowCloseButton => SEARCH_BAR_PROPERTIES[1],
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SearchBarPropertyNotification {
    pub property: SearchBarProperty,
    pub value: bool,
}

/// Already base-adjusted constant-size close Button requests. Font/theme/icon
/// measurement belongs to the caller; no guessed caption or icon metrics occur.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SearchBarButtonRequest {
    pub horizontal: RequestedSize,
    pub vertical: RequestedSize,
}

/// Static content requests in center admission coordinates; baselines and expansion follow the Box
/// protocol. Requests must describe constant-size content; contextual dispatch is external.
pub struct SearchBarLayoutRequests {
    pub content: Vec<WidgetBoxChildRequest>,
    /// Caller-resolved automatic horizontal expansion of the center subtree;
    /// center's explicit base override is applied afterward.
    pub content_horizontal_expand: bool,
    /// Required only while the actual close Button is publicly visible.
    pub close: Option<SearchBarButtonRequest>,
}

/// Nested geometry before child class dispatch; slot/content rectangles share logical
/// coordinates. Only Revealer content_clip sets a paint clip, applied by the caller.
#[derive(Clone, Debug)]
pub struct SearchBarGeometry {
    pub parent: PixelRect,
    /// Existing Revealer core allocation and opacity/clip policy.
    pub revealer: RevealerAllocation,
    /// Actual toolbar allocation, absent when its public visibility is false.
    pub tool: Option<WidgetBoxAllocation>,
    pub left: Option<WidgetBoxAllocation>,
    pub center: Option<WidgetBoxAllocation>,
    pub right: Option<WidgetBoxAllocation>,
    /// Close Button after shared margins/alignment, before its class CSS dispatch.
    pub close: Option<PixelRect>,
}

/// Complete static preferred request, before outer SearchBar base adjustment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SearchBarMeasurement {
    pub horizontal: RequestedSize,
    pub vertical: RequestedSize,
}

/// Static composition through Box/Revealer/SizeGroup engines; text/font/style changes after
/// capture need a new capture. Outer GtkBin border/CSS is external.
pub struct SearchBarLayoutCapture {
    bar: SearchBar,
    revealer: RevealerSnapshot,
    style: RevealerLayoutStyle,
    tool: WidgetBoxLayoutCapture,
    left: WidgetBoxLayoutCapture,
    center: WidgetBoxLayoutCapture,
    right: WidgetBoxLayoutCapture,
}

struct StaticRequests {
    tool: Vec<WidgetBoxChildRequest>,
    right: Vec<WidgetBoxChildRequest>,
    content: Vec<WidgetBoxChildRequest>,
    tool_horizontal: RequestedSize,
    tool_vertical: RequestedSize,
}

fn expands(widget: &WidgetState, axis: WidgetLayoutAxis, computed: bool) -> bool {
    widget.layout_properties().expansion(axis).resolve(computed)
}

impl SearchBar {
    /// Freeze the concrete template and source controls using static engines; the caller resolves
    /// contextual children's metrics through their own measurement contexts.
    pub fn capture_layout(
        &self,
        style: RevealerLayoutStyle,
    ) -> Result<SearchBarLayoutCapture, SearchBarError> {
        let bodies = &self.inner.bodies;
        let revealer = bodies.revealer.snapshot();
        RevealerLayout::new(RevealerLayoutPolicy::from_snapshot(&revealer), style)?;
        Ok(SearchBarLayoutCapture {
            bar: self.clone(),
            revealer,
            style,
            tool: bodies.tool.capture_layout()?,
            left: bodies.left.capture_layout()?,
            center: bodies.center.capture_layout()?,
            right: bodies.right.capture_layout()?,
        })
    }
}

impl SearchBarLayoutCapture {
    pub fn content(&self) -> &WidgetBoxSnapshot {
        self.center.snapshot()
    }

    fn requests(&self, input: &SearchBarLayoutRequests) -> Result<StaticRequests, SearchBarError> {
        let bodies = &self.bar.inner.bodies;
        let close_visible = bodies.close.widget().is_visible();
        let mut right = Vec::new();
        if close_visible {
            let close = input
                .close
                .ok_or(SearchBarError::Box(WidgetBoxError::MissingRequest))?;
            right.push(WidgetBoxChildRequest {
                id: bodies.close_child,
                horizontal: close.horizontal,
                vertical: close.vertical,
                computed_expand: expands(bodies.close.widget(), WidgetLayoutAxis::Vertical, false),
                baselines: None,
            });
        }
        let content = input.content.clone();
        let left = adjusted_box_requests(&bodies.left, self.left.measure(&[], 0)?)?;
        let right_size = adjusted_box_requests(&bodies.right, self.right.measure(&right, 0)?)?;
        let center = adjusted_box_requests(&bodies.center, self.center.measure(&content, 0)?)?;
        let grouped = |origin, axis| {
            bodies
                .registry
                .measure(origin, axis, None, &mut |query| {
                    let size = if query.peer.id == bodies.left_peer {
                        left
                    } else if query.peer.id == bodies.right_peer {
                        right_size
                    } else {
                        let peer = "unknown search bar peer".into();
                        return Err(SizeGroupError::ProviderRejected(peer));
                    };
                    Ok(SizeGroupRequest {
                        size: match axis {
                            WidgetLayoutAxis::Horizontal => size.horizontal,
                            WidgetLayoutAxis::Vertical => size.vertical,
                        },
                        baselines: None,
                    })
                })
                .map(|measurement| measurement.size)
                .map_err(SearchBarError::from)
        };
        let horizontal = WidgetLayoutAxis::Horizontal;
        let close_expands =
            close_visible && expands(bodies.close.widget(), WidgetLayoutAxis::Horizontal, false);
        let tool = vec![
            WidgetBoxChildRequest {
                id: bodies.left_child,
                horizontal: grouped(bodies.left_peer, horizontal)?,
                vertical: grouped(bodies.left_peer, WidgetLayoutAxis::Vertical)?,
                computed_expand: expands(&bodies.left.widget(), horizontal, false),
                baselines: None,
            },
            WidgetBoxChildRequest {
                id: bodies.center_child,
                horizontal: center.horizontal,
                vertical: center.vertical,
                computed_expand: expands(
                    &bodies.center.widget(),
                    horizontal,
                    input.content_horizontal_expand,
                ),
                baselines: None,
            },
            WidgetBoxChildRequest {
                id: bodies.right_child,
                horizontal: grouped(bodies.right_peer, horizontal)?,
                vertical: grouped(bodies.right_peer, WidgetLayoutAxis::Vertical)?,
                computed_expand: expands(&bodies.right.widget(), horizontal, close_expands),
                baselines: None,
            },
        ];
        let measurement = self.tool.measure(&tool, SEARCH_BAR_TEMPLATE_INSET)?;
        let adjusted = adjusted_box_requests(&bodies.tool, measurement)?;
        Ok(StaticRequests {
            tool,
            right,
            content,
            tool_horizontal: adjusted.horizontal,
            tool_vertical: adjusted.vertical,
        })
    }

    fn layout(&self) -> Result<RevealerLayout, SearchBarError> {
        Ok(RevealerLayout::new(
            RevealerLayoutPolicy::from_snapshot(&self.revealer),
            self.style,
        )?)
    }

    /// Aggregate nested requests including toolbar inset/spacing, grouping and Revealer
    /// style/scaling; no outer override, margin, border or contextual remeasurement is fabricated.
    pub fn measure(
        &self,
        requests: &SearchBarLayoutRequests,
    ) -> Result<SearchBarMeasurement, SearchBarError> {
        let prepared = self.requests(requests)?;
        self.revealer_request(&prepared)
    }

    fn revealer_request(
        &self,
        prepared: &StaticRequests,
    ) -> Result<SearchBarMeasurement, SearchBarError> {
        let layout = self.layout()?;
        let bodies = &self.bar.inner.bodies;
        let child_visible = bodies.tool.widget().is_visible();
        let horizontal = layout.measure(
            WidgetLayoutAxis::Horizontal,
            child_visible.then_some(prepared.tool_horizontal),
        )?;
        let vertical = layout.measure(
            WidgetLayoutAxis::Vertical,
            child_visible.then_some(prepared.tool_vertical),
        )?;
        adjusted_requests(
            &bodies.revealer.widget(),
            axis_size(horizontal),
            axis_size(vertical),
        )
    }

    /// Produce nested slots via static engines without committing allocation events; outer border
    /// allocation stays caller-owned. Undersized input and a hidden Revealer refuse.
    pub fn allocate(
        &self,
        requests: &SearchBarLayoutRequests,
        bounds: PixelRect,
    ) -> Result<SearchBarGeometry, SearchBarError> {
        let prepared = self.requests(requests)?;
        let bodies = &self.bar.inner.bodies;
        if !bodies.revealer.widget().is_visible() {
            return Err(WidgetError::Hidden.into());
        }
        let revealer_request = self.revealer_request(&prepared)?;
        let revealer_bounds = adjusted_rectangle(
            &bodies.revealer.widget(),
            bounds,
            revealer_request.horizontal,
            revealer_request.vertical,
            self.revealer.direction,
        )?;
        let layout = self.layout()?;
        let child_request = match layout.allocation_query(revealer_bounds)?.axis {
            WidgetLayoutAxis::Horizontal => prepared.tool_horizontal,
            WidgetLayoutAxis::Vertical => prepared.tool_vertical,
        };
        let revealer = layout.allocate(
            revealer_bounds,
            Some(child_request),
            bodies.tool.widget().is_visible(),
        )?;
        let mut geometry = SearchBarGeometry {
            parent: bounds,
            revealer,
            tool: None,
            left: None,
            center: None,
            right: None,
            close: None,
        };
        let Some(tool_bounds) = geometry.revealer.child_in_parent else {
            return Ok(geometry);
        };
        let tool_bounds = adjusted_rectangle(
            &bodies.tool.widget(),
            tool_bounds,
            prepared.tool_horizontal,
            prepared.tool_vertical,
            self.tool.snapshot().direction,
        )?;
        let tool = self.tool.preview_allocation(
            &prepared.tool,
            tool_bounds,
            SEARCH_BAR_TEMPLATE_INSET,
            None,
        )?;
        for request in &prepared.tool {
            let Some(slot) = tool.children.iter().find(|child| child.id == request.id) else {
                continue;
            };
            let (body, capture, child_requests) = if request.id == bodies.left_child {
                (&bodies.left, &self.left, &[][..])
            } else if request.id == bodies.center_child {
                (&bodies.center, &self.center, prepared.content.as_slice())
            } else {
                (&bodies.right, &self.right, prepared.right.as_slice())
            };
            let rectangle = adjusted_rectangle(
                &body.widget(),
                slot.content,
                request.horizontal,
                request.vertical,
                capture.snapshot().direction,
            )?;
            let allocation = capture.preview_allocation(child_requests, rectangle, 0, None)?;
            if request.id == bodies.left_child {
                geometry.left = Some(allocation);
            } else if request.id == bodies.center_child {
                geometry.center = Some(allocation);
            } else {
                let close = allocation
                    .children
                    .iter()
                    .find(|child| child.id == bodies.close_child);
                if let (Some(close), Some(request)) = (close, prepared.right.first()) {
                    geometry.close = Some(adjusted_rectangle(
                        bodies.close.widget(),
                        close.content,
                        request.horizontal,
                        request.vertical,
                        self.right.snapshot().direction,
                    )?);
                }
                geometry.right = Some(allocation);
            }
        }
        geometry.tool = Some(tool);
        Ok(geometry)
    }
}

fn axis_size(size: RequestedSize) -> WidgetAxisSize {
    WidgetAxisSize {
        minimum: size.minimum() as i32,
        natural: size.natural() as i32,
    }
}

fn to_i32(value: impl TryInto<i32>) -> Result<i32, SearchBarError> {
    value
        .try_into()
        .map_err(|_| SearchBarError::ArithmeticOverflow)
}

fn to_u32(value: impl TryInto<u32>) -> Result<u32, SearchBarError> {
    value
        .try_into()
        .map_err(|_| SearchBarError::ArithmeticOverflow)
}

fn adjusted_box_requests(
    body: &WidgetBox,
    measurement: WidgetBoxMeasurement,
) -> Result<SearchBarMeasurement, SearchBarError> {
    adjusted_requests(
        &body.widget(),
        axis_size(measurement.horizontal),
        WidgetAxisSize {
            minimum: to_i32(measurement.vertical_minimum)?,
            natural: to_i32(measurement.vertical_natural)?,
        },
    )
}

fn adjusted_requests(
    widget: &WidgetState,
    horizontal: WidgetAxisSize,
    vertical: WidgetAxisSize,
) -> Result<SearchBarMeasurement, SearchBarError> {
    if !widget.is_visible() {
        return Ok(SearchBarMeasurement {
            horizontal: RequestedSize::new(0, 0)?,
            vertical: RequestedSize::new(0, 0)?,
        });
    }
    let layout = widget.layout_properties();
    let narrow = |axis, request| -> Result<RequestedSize, SearchBarError> {
        let request: WidgetAxisSize = layout.adjust_size_request(axis, request)?;
        Ok(RequestedSize::new(
            to_u32(request.minimum)?,
            to_u32(request.natural)?,
        )?)
    };
    Ok(SearchBarMeasurement {
        horizontal: narrow(WidgetLayoutAxis::Horizontal, horizontal)?,
        vertical: narrow(WidgetLayoutAxis::Vertical, vertical)?,
    })
}

fn adjusted_rectangle(
    widget: &WidgetState,
    bounds: PixelRect,
    horizontal: RequestedSize,
    vertical: RequestedSize,
    direction: crate::widget_layout::WidgetLayoutDirection,
) -> Result<PixelRect, SearchBarError> {
    let layout = widget.layout_properties();
    let axis = |axis, position: i64, size: u32, request| -> Result<_, SearchBarError> {
        Ok(layout.adjust_size_allocation(
            axis,
            direction,
            WidgetAxisAllocation {
                request: axis_size(request),
                position: to_i32(position)?,
                size: to_i32(size)?,
            },
        )?)
    };
    let x = axis(
        WidgetLayoutAxis::Horizontal,
        bounds.x(),
        bounds.width(),
        horizontal,
    )?;
    let y = axis(
        WidgetLayoutAxis::Vertical,
        bounds.y(),
        bounds.height(),
        vertical,
    )?;
    let rectangle = PixelRect::new(
        i64::from(x.position),
        i64::from(y.position),
        to_u32(x.size)?,
        to_u32(y.size)?,
    )
    .map_err(|_| SearchBarError::ArithmeticOverflow)?;
    to_i32(rectangle.right())?;
    to_i32(rectangle.bottom())?;
    Ok(rectangle)
}

/// Committed source-equivalent policy reasons; content events belong to its Box.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SearchBarChangeKind {
    SearchMode,
    ShowCloseButton,
    EntryConnection,
    Destroyed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SearchBarChange {
    pub kind: SearchBarChangeKind,
}

#[derive(Debug)]
pub enum SearchBarError {
    Widget(WidgetError),
    Box(WidgetBoxError),
    Revealer(RevealerError),
    WidgetLayout(WidgetLayoutError),
    SizeGroup(SizeGroupError),
    SearchEntry(SearchEntryError),
    /// No Entry is connected.
    NoEntry,
    /// Scalar geometry cannot be represented by the reused request protocol.
    Request(LayoutError),
    RevealerLayout(RevealerLayoutError),
    /// Shared signed allocation/request cannot form nonnegative checked geometry.
    ArithmeticOverflow,
    /// The template close Image or its style class could not be installed.
    CloseImage,
}

impl fmt::Display for SearchBarError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "search toolbar error: {self:?}")
    }
}

impl std::error::Error for SearchBarError {}

macro_rules! search_bar_error_from {
    ($($source:ty => $variant:ident),* $(,)?) => {
        $(impl From<$source> for SearchBarError {
            fn from(value: $source) -> Self {
                Self::$variant(value)
            }
        })*
    };
}

search_bar_error_from! {
    WidgetError => Widget,
    WidgetBoxError => Box,
    RevealerError => Revealer,
    WidgetLayoutError => WidgetLayout,
    SizeGroupError => SizeGroup,
    SearchEntryError => SearchEntry,
    LayoutError => Request,
    RevealerLayoutError => RevealerLayout,
}

struct EntryBinding {
    serial: u64,
    entry: WeakEntry,
    widget: WeakWidgetState,
    search: Option<WeakSearchEntry>,
    stop_handler: Option<HandlerId>,
    terminal_handler: HandlerId,
    escape_handler: Option<HandlerId>,
}

impl Drop for EntryBinding {
    fn drop(&mut self) {
        if let Some(widget) = self.widget.upgrade() {
            widget.disconnect_changed(self.terminal_handler);
            if let Some(handler) = self.escape_handler.take() {
                widget.disconnect_event(handler);
            }
        }
        let search = self.search.as_ref().and_then(WeakSearchEntry::upgrade);
        if let (Some(search), Some(handler)) = (search, self.stop_handler) {
            search.disconnect_stop_search(handler);
        }
    }
}

struct State {
    mode: bool,
    close_visible: bool,
    next_serial: u64,
    binding: Option<EntryBinding>,
}

struct Bodies {
    revealer: Revealer,
    tool: WidgetBox,
    left: WidgetBox,
    center: WidgetBox,
    right: WidgetBox,
    close: Button,
    revealer_object: OwnedWidget,
    left_child: WidgetBoxChildId,
    center_child: WidgetBoxChildId,
    right_child: WidgetBoxChildId,
    close_child: WidgetBoxChildId,
    _size_group: SizeGroup,
    registry: SizeGroupRegistry,
    left_peer: SizeGroupWidgetId,
    right_peer: SizeGroupWidgetId,
}

struct Inner {
    owner: OwnerId,
    widget: WidgetState,
    bodies: Bodies,
    state: RefCell<State>,
    changed: Signal<SearchBarChange>,
    base_handler: Cell<Option<HandlerId>>,
    revealer_handler: Cell<Option<HandlerId>>,
    close_handler: Cell<Option<HandlerId>>,
    click_handler: Cell<Option<HandlerId>>,
    event_forwarder: RefCell<Option<SearchEventForwarder>>,
    class_error: RefCell<Option<WidgetClassError>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(handler) = self.base_handler.take() {
            self.widget.disconnect_changed(handler);
        }
        if let Some(handler) = self.revealer_handler.take() {
            self.bodies.revealer.disconnect_property_notified(handler);
        }
        if let Some(handler) = self.close_handler.take() {
            self.bodies.close.widget().disconnect_changed(handler);
        }
        if let Some(handler) = self.click_handler.take() {
            self.bodies.close.disconnect_clicked(handler);
        }
        let retired = self.state.get_mut().binding.take();
        self.bodies
            .revealer
            .widget()
            .release_container_parent(self.owner);
        drop(retired);
    }
}

/// GtkSearchBar bin class: the Revealer child's request and allocation, and gtk_search_bar_draw
/// (CSS background and frame of the searchbar node, then the child).
struct SearchBarWidgetClass(Rc<std::cell::OnceCell<Weak<Inner>>>);

impl SearchBarWidgetClass {
    fn bar(&self) -> Option<SearchBar> {
        let inner = self.0.get()?.upgrade()?;
        Some(SearchBar { inner })
    }

    fn keep(&self, bar: &SearchBar, error: WidgetClassError) {
        bar.inner.class_error.replace(Some(error));
    }

    // A visible child forwards its request; an empty or hidden bin requests nothing.
    fn measure(&self, axis: WidgetLayoutAxis, for_size: i32) -> (WidgetAxisSize, WidgetBaselines) {
        let empty = WidgetAxisSize {
            minimum: 0,
            natural: 0,
        };
        let Some(bar) = self.bar() else {
            return (empty, NO_SEARCH_BASELINES);
        };
        let child = bar.inner.bodies.revealer.widget();
        if !child.is_visible() {
            return (empty, NO_SEARCH_BASELINES);
        }
        let result = match axis {
            WidgetLayoutAxis::Vertical => child.preferred_height_and_baseline_for_width(for_size),
            WidgetLayoutAxis::Horizontal => child
                .preferred_axis(axis, for_size)
                .map(|size| (size, NO_SEARCH_BASELINES)),
        };
        result.unwrap_or_else(|error| {
            self.keep(&bar, error);
            (empty, NO_SEARCH_BASELINES)
        })
    }
}

impl WidgetClass for SearchBarWidgetClass {
    fn map<'a>(&'a self, widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(widget.map_container_default())
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(widget.unmap_container_default())
    }

    fn get_request_mode(&self, _widget: &WidgetState) -> WidgetRequestMode {
        let Some(bar) = self.bar() else {
            return WidgetRequestMode::ConstantSize;
        };
        let child = bar.inner.bodies.revealer.widget();
        child.request_mode().unwrap_or_else(|error| {
            self.keep(&bar, error);
            WidgetRequestMode::ConstantSize
        })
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

    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: GdkRectangle,
        baseline: i32,
    ) -> Result<(), WidgetClassError> {
        widget.set_allocation(allocation)?;
        let bar = self.bar().ok_or(WidgetClassError::StaleOperation)?;
        let child = bar.inner.bodies.revealer.widget();
        if child.is_visible() {
            child.size_allocate_with_baseline(allocation, baseline)?;
        }
        Ok(())
    }

    fn draw_checked(&self, draw: &crate::widget::WidgetDraw) -> Result<bool, WidgetClassError> {
        let Some(bar) = self.bar() else {
            return Ok(false);
        };
        let widget = bar.widget();
        let css = widget
            .get_style_context()
            .and_then(|context| context.capture().map_err(Into::into))
            .map_err(|error| WidgetClassError::Style(Box::new(error)))?
            .computed();
        crate::spin_button::paint_css_gadget_box(&draw.context, widget.allocation(), &css)
            .map_err(|error| WidgetClassError::Drawing(Box::new(error)))?;
        let child = bar.inner.bodies.revealer.widget();
        if child.is_drawable() {
            if let Err(error) = child.draw(&draw.context) {
                self.keep(&bar, error.into());
            }
        }
        Ok(false)
    }
}

/// Template tool box with border-width SEARCH_BAR_TEMPLATE_INSET: requests grow by both borders,
/// children lay out inside them, the box keeps its full allocation; other slots chain to Box.
struct SearchToolBoxClass {
    parent: Rc<dyn WidgetClass>,
}

impl SearchToolBoxClass {
    fn grown(size: WidgetAxisSize) -> WidgetAxisSize {
        let border = SEARCH_BAR_TEMPLATE_INSET as i32 * SEARCH_BAR_BORDER_SIDES;
        let grow = |value: i32| {
            if value < 0 {
                value
            } else {
                value.saturating_add(border)
            }
        };
        WidgetAxisSize {
            minimum: grow(size.minimum),
            natural: grow(size.natural),
        }
    }

    fn inner_size(for_size: i32) -> i32 {
        if for_size < 0 {
            return for_size;
        }
        (for_size - SEARCH_BAR_TEMPLATE_INSET as i32 * SEARCH_BAR_BORDER_SIDES).max(0)
    }
}

impl WidgetClass for SearchToolBoxClass {
    fn draw_checked(&self, draw: &crate::widget::WidgetDraw) -> Result<bool, WidgetClassError> {
        self.parent.draw_checked(draw)
    }

    fn map<'a>(&'a self, widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        self.parent.map(widget)
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        self.parent.unmap(widget)
    }

    fn adjust_size_request(
        &self,
        widget: &WidgetState,
        axis: WidgetLayoutAxis,
        request: WidgetAxisSize,
    ) -> Result<WidgetAxisSize, WidgetLayoutError> {
        self.parent.adjust_size_request(widget, axis, request)
    }

    fn adjust_size_allocation(
        &self,
        widget: &WidgetState,
        axis: WidgetLayoutAxis,
        allocation: WidgetAxisAllocation,
    ) -> Result<WidgetAxisAllocation, WidgetLayoutError> {
        self.parent.adjust_size_allocation(widget, axis, allocation)
    }

    fn adjust_baseline_request(
        &self,
        widget: &WidgetState,
        baselines: WidgetBaselines,
    ) -> Result<WidgetBaselines, WidgetLayoutError> {
        self.parent.adjust_baseline_request(widget, baselines)
    }

    fn adjust_baseline_allocation(
        &self,
        widget: &WidgetState,
        baseline: i32,
    ) -> Result<i32, WidgetLayoutError> {
        self.parent.adjust_baseline_allocation(widget, baseline)
    }

    fn direction_changed(&self, widget: &WidgetState, previous: WidgetLayoutDirection) {
        self.parent.direction_changed(widget, previous)
    }

    fn get_request_mode(&self, widget: &WidgetState) -> WidgetRequestMode {
        self.parent.get_request_mode(widget)
    }

    fn get_preferred_width(&self, widget: &WidgetState) -> WidgetAxisSize {
        Self::grown(self.parent.get_preferred_width(widget))
    }

    fn get_preferred_height(&self, widget: &WidgetState) -> WidgetAxisSize {
        Self::grown(self.parent.get_preferred_height(widget))
    }

    fn get_preferred_width_for_height(&self, widget: &WidgetState, height: i32) -> WidgetAxisSize {
        Self::grown(
            self.parent
                .get_preferred_width_for_height(widget, Self::inner_size(height)),
        )
    }

    fn get_preferred_height_for_width(&self, widget: &WidgetState, width: i32) -> WidgetAxisSize {
        Self::grown(
            self.parent
                .get_preferred_height_for_width(widget, Self::inner_size(width)),
        )
    }

    fn has_baseline_support(&self, widget: &WidgetState) -> bool {
        self.parent.has_baseline_support(widget)
    }

    fn get_preferred_height_and_baseline_for_width(
        &self,
        widget: &WidgetState,
        width: i32,
    ) -> (WidgetAxisSize, WidgetBaselines) {
        let (size, baselines) = self
            .parent
            .get_preferred_height_and_baseline_for_width(widget, Self::inner_size(width));
        let shift = |baseline: i32| {
            if baseline < 0 {
                baseline
            } else {
                baseline.saturating_add(SEARCH_BAR_TEMPLATE_INSET as i32)
            }
        };
        (
            Self::grown(size),
            WidgetBaselines {
                minimum: shift(baselines.minimum),
                natural: shift(baselines.natural),
            },
        )
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: GdkRectangle,
        baseline: i32,
    ) -> Result<(), WidgetClassError> {
        let border = SEARCH_BAR_TEMPLATE_INSET as i32;
        let inner = GdkRectangle {
            x: allocation.x.saturating_add(border),
            y: allocation.y.saturating_add(border),
            width: (allocation.width - border * SEARCH_BAR_BORDER_SIDES).max(0),
            height: (allocation.height - border * SEARCH_BAR_BORDER_SIDES).max(0),
        };
        let baseline = if baseline < 0 {
            baseline
        } else {
            baseline - border
        };
        self.parent.size_allocate(widget, inner, baseline)?;
        widget.set_allocation(allocation)
    }
}

/// Actual owning toolbar. Clones share its body; callbacks should retain WeakSearchBar.
#[derive(Clone)]
pub struct SearchBar {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakSearchBar {
    inner: Weak<Inner>,
}

impl WeakSearchBar {
    pub fn upgrade(&self) -> Option<SearchBar> {
        self.inner.upgrade().map(|inner| SearchBar { inner })
    }
}

impl WidgetObject for SearchBar {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        // GtkSearchBar inherits GtkBin forall: its direct child is the Revealer.
        crate::widget_object::collect_show_all_children(std::iter::once(
            &self.inner.bodies.revealer_object,
        ))
    }
}

impl SearchBar {
    /// gtk_search_bar_new: hidden search mode and a hidden relief-none "close" Button holding a
    /// menu-size window-close-symbolic Image; the tool box keeps the template border/spacing.
    pub fn new() -> Result<Self, SearchBarError> {
        let link: Rc<std::cell::OnceCell<Weak<Inner>>> = Rc::new(std::cell::OnceCell::new());
        let widget = WidgetState::with_builtin_class(
            Rc::new(SearchBarWidgetClass(link.clone())),
            "GtkSearchBar",
            "searchbar",
        );
        let owner = OwnerId::new();
        let revealer = Revealer::new();
        let tool = WidgetBox::with_class_wrapper(
            BoxOrientation::Horizontal,
            SEARCH_BAR_TEMPLATE_INSET as i16,
            |parent| Rc::new(SearchToolBoxClass { parent }),
        );
        let left = WidgetBox::new(BoxOrientation::Vertical, 0);
        let center = WidgetBox::new(BoxOrientation::Vertical, 0);
        let right = WidgetBox::new(BoxOrientation::Vertical, 0);
        let close = Button::new_empty();
        close.set_relief(ButtonRelief::None)?;
        let close_image = crate::image::Image::new();
        close_image
            .set_from_icon_name(Some(SEARCH_BAR_CLOSE_ICON), crate::icon_set::IconSize::MENU)
            .map_err(|_| SearchBarError::CloseImage)?;
        close_image.widget().set_visible(true)?;
        close.set_child(Some(&OwnedWidget::new(close_image)))?;
        close
            .widget()
            .get_style_context()
            .map_err(|_| SearchBarError::CloseImage)?
            .add_class(SEARCH_BAR_CLOSE_CLASS)
            .map_err(|_| SearchBarError::CloseImage)?;
        for body in [
            revealer.widget(),
            tool.widget(),
            left.widget(),
            center.widget(),
            right.widget(),
        ] {
            body.set_visible(true)?;
        }
        let horizontal = WidgetLayoutAxis::Horizontal;
        revealer.widget().set_expand(horizontal, true)?;
        left.widget()
            .set_alignment(horizontal, WidgetAlignment::Start)?;
        center
            .widget()
            .set_alignment(horizontal, WidgetAlignment::Center)?;
        right
            .widget()
            .set_alignment(horizontal, WidgetAlignment::End)?;
        left.widget().set_expand(horizontal, true)?;
        right.widget().set_expand(horizontal, true)?;
        close.widget().set_no_show_all(true)?;
        let close_child = right.pack_start(OwnedWidget::new(close.clone()), true, true, 0)?;
        let left_child = tool.pack_start(OwnedWidget::new(left.clone()), true, true, 0)?;
        let center_child = tool.pack_start(OwnedWidget::new(center.clone()), false, true, 0)?;
        let right_child = tool.pack_start(OwnedWidget::new(right.clone()), false, true, 0)?;
        revealer.set_child(Some(OwnedWidget::new(tool.clone())))?;
        let registry = SizeGroupRegistry::new();
        let size_group = registry.create_group(SizeGroupMode::Both)?;
        let left_peer = size_group.add_widget(&left.widget())?;
        let right_peer = size_group.add_widget(&right.widget())?;
        let revealer_object = OwnedWidget::new(revealer.clone());
        let transition = revealer.widget().prepare_parent_transition(Some(&widget))?;
        revealer.widget().claim_container_parent(owner, &widget)?;
        transition
            .publish_now()
            .map_err(WidgetParentError::into_widget_error)?;
        revealer.widget().set_child_visible(false)?;
        let bar = Self {
            inner: Rc::new(Inner {
                owner,
                widget,
                bodies: Bodies {
                    revealer,
                    tool,
                    left,
                    center,
                    right,
                    close,
                    revealer_object,
                    left_child,
                    center_child,
                    right_child,
                    close_child,
                    _size_group: size_group,
                    registry,
                    left_peer,
                    right_peer,
                },
                state: RefCell::new(State {
                    mode: false,
                    close_visible: false,
                    next_serial: 0,
                    binding: None,
                }),
                changed: Signal::new(),
                base_handler: Cell::new(None),
                revealer_handler: Cell::new(None),
                close_handler: Cell::new(None),
                click_handler: Cell::new(None),
                event_forwarder: RefCell::new(Some(SearchEventForwarder::widget_events())),
                class_error: RefCell::new(None),
            }),
        };
        let _ = link.set(Rc::downgrade(&bar.inner));
        let weak = bar.downgrade();
        bar.widget()
            .set_owned_body_capture(move || weak.upgrade().map(OwnedWidget::new))?;
        let weak = bar.downgrade();
        let handler = bar.widget().connect_changed(move |change| {
            if matches!(change, WidgetChange::Destroyed) {
                if let Some(bar) = weak.upgrade() {
                    bar.destroy_owned();
                }
            }
        })?;
        bar.inner.base_handler.set(Some(handler));
        let weak = bar.downgrade();
        let handler = bar
            .inner
            .bodies
            .revealer
            .connect_property_notified(move |notification| {
                if let Some(bar) = weak.upgrade() {
                    bar.observe_revealer(notification);
                }
            });
        bar.inner.revealer_handler.set(Some(handler));
        let weak = bar.downgrade();
        let handler = bar
            .inner
            .bodies
            .close
            .widget()
            .connect_changed(move |change| {
                if matches!(change, WidgetChange::Visible(_)) {
                    if let Some(bar) = weak.upgrade() {
                        bar.observe_close();
                    }
                }
            })?;
        bar.inner.close_handler.set(Some(handler));
        let weak = bar.downgrade();
        let handler = bar.inner.bodies.close.connect_clicked(move |_| {
            if let Some(bar) = weak.upgrade() {
                bar.request_close();
            }
        })?;
        bar.inner.click_handler.set(Some(handler));
        Ok(bar)
    }

    pub fn widget(&self) -> WidgetState {
        self.inner.widget.clone()
    }

    /// Last measurement, allocation or drawing failure of the bin class.
    pub fn take_class_error(&self) -> Option<WidgetClassError> {
        self.inner.class_error.borrow_mut().take()
    }

    pub fn downgrade(&self) -> WeakSearchBar {
        WeakSearchBar {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn revealer(&self) -> Revealer {
        self.inner.bodies.revealer.clone()
    }

    pub fn content_box(&self) -> WidgetBox {
        self.inner.bodies.center.clone()
    }

    pub fn close_button(&self) -> Button {
        self.inner.bodies.close.clone()
    }

    pub fn search_mode(&self) -> bool {
        self.inner.state.borrow().mode
    }

    pub fn show_close_button(&self) -> bool {
        self.inner.bodies.close.widget().is_visible()
    }

    pub fn property(&self, property: SearchBarProperty) -> bool {
        match property {
            SearchBarProperty::SearchModeEnabled => self.search_mode(),
            SearchBarProperty::ShowCloseButton => self.show_close_button(),
        }
    }

    /// Generic property write; the bar's notification queue is frozen around the change.
    pub fn set_property(
        &self,
        property: SearchBarProperty,
        value: bool,
    ) -> Result<(), SearchBarError> {
        let _freeze = self.widget().freeze_property_notify();
        match property {
            SearchBarProperty::SearchModeEnabled => self.set_search_mode(value),
            SearchBarProperty::ShowCloseButton => self.set_show_close_button(value),
        }
    }

    pub fn connect_property_notify(
        &self,
        callback: impl Fn(&SearchBarPropertyNotification) + 'static,
    ) -> HandlerId {
        let weak = self.downgrade();
        self.widget()
            .connect_notify_details(&SEARCH_BAR_PROPERTIES, move |event| {
                let Some(bar) = weak.upgrade() else {
                    return;
                };
                let property = match event.name {
                    "search-mode-enabled" => SearchBarProperty::SearchModeEnabled,
                    "show-close-button" => SearchBarProperty::ShowCloseButton,
                    _ => return,
                };
                callback(&SearchBarPropertyNotification {
                    property,
                    value: bar.property(property),
                });
            })
    }

    pub fn disconnect_property_notify(&self, handler: HandlerId) -> bool {
        self.widget().disconnect_notify(handler)
    }

    // SearchEntry connections keep their own forwarding policy; plain Entry connections use this
    // adapter and compare final text; preedit starts a search. No hidden entry is made interactive.
    pub fn set_event_forwarder(&self, forwarder: Option<SearchEventForwarder>) {
        self.inner.event_forwarder.replace(forwarder);
    }

    /// Forward a key event to the connected Entry while search mode is off, revealing the bar
    /// when the Entry reports search activity. Returns whether the event was handled.
    pub fn handle_event(&self, event: &crate::gdk_event::GdkEvent) -> Result<bool, SearchBarError> {
        self.widget().ensure_live()?;
        if self.search_mode() {
            return Ok(false);
        }
        let (entry, search) = {
            let state = self.inner.state.borrow();
            let Some(binding) = state.binding.as_ref() else {
                return Ok(false);
            };
            (binding.entry.upgrade(), binding.search.clone())
        };
        let Some(entry) = entry else {
            return Ok(false);
        };
        let handled = if let Some(search) = search.as_ref().and_then(WeakSearchEntry::upgrade) {
            search.handle_event(event)?
        } else {
            if search_event_excluded(event) {
                return Ok(false);
            }
            realize_search_entry(&entry)?;
            let forwarder = self
                .inner
                .event_forwarder
                .borrow()
                .clone()
                .ok_or(SearchEntryError::MissingEventForwarder)?;
            let outcome = forward_search_event(&entry, event, &forwarder)?;
            (outcome.dispatched && outcome.final_text_changed) || outcome.preedit_changed
        };
        if handled {
            self.set_search_mode(true)?;
        }
        Ok(handled)
    }

    /// Current weak connection, without retaining an Entry ownership cycle.
    pub fn connected_entry(&self) -> Option<Entry> {
        let state = self.inner.state.borrow();
        state
            .binding
            .as_ref()
            .and_then(|binding| binding.entry.upgrade())
    }

    // Button, plain Entry Escape and SearchEntry stop signals close the bar.
    fn request_close(&self) {
        let _ = self.set_search_mode(false);
    }

    fn observe_revealer(&self, notification: &RevealerPropertyNotification) {
        let revealer = &self.inner.bodies.revealer;
        match notification.property {
            RevealerProperty::RevealChild => {
                let reveal = revealer.reveal_child();
                if reveal {
                    let _ = revealer.widget().set_child_visible(true);
                }
                if reveal == self.search_mode() {
                    return;
                }
                self.inner.state.borrow_mut().mode = reveal;
                let entry = self.connected_entry();
                if let Some(entry) = entry.filter(|entry| !entry.widget().is_destroyed()) {
                    if reveal {
                        let _ = entry.grab_focus_without_selecting();
                    } else {
                        let _ = entry.set_text("");
                    }
                }
                self.widget()
                    .notify_property(SearchBarProperty::SearchModeEnabled.name());
                self.emit_changed(SearchBarChangeKind::SearchMode);
            }
            RevealerProperty::ChildRevealed if !revealer.child_revealed() => {
                let _ = revealer.widget().set_child_visible(false);
            }
            _ => {}
        }
    }

    fn observe_close(&self) {
        let visible = self.show_close_button();
        let previous = std::mem::replace(&mut self.inner.state.borrow_mut().close_visible, visible);
        if visible != previous {
            self.emit_changed(SearchBarChangeKind::ShowCloseButton);
        }
    }

    fn emit_changed(&self, kind: SearchBarChangeKind) {
        self.inner.changed.emit(&SearchBarChange { kind });
    }

    /// Set the actual Revealer target. The target phase focuses or clears the
    /// connected Entry before canonical mode notification; completion hides it later.
    pub fn set_search_mode(&self, enabled: bool) -> Result<(), SearchBarError> {
        self.inner.bodies.revealer.set_reveal_child(enabled)?;
        Ok(())
    }

    /// Sample caller nanoseconds through the Revealer tracker; mapped bars also advance on
    /// the Revealer's frame-clock tick.
    pub fn advance_frame(&self, now_ns: u64) -> Result<(), SearchBarError> {
        self.inner.bodies.revealer.advance_frame(now_ns)?;
        Ok(())
    }

    /// Change actual Button public visibility. no_show_all remains independent and
    /// initially true, so generic showing does not expose a configured-hidden close.
    pub fn set_show_close_button(&self, visible: bool) -> Result<(), SearchBarError> {
        let changed = self.show_close_button() != visible;
        self.inner.bodies.close.widget().set_visible(visible)?;
        if changed {
            self.widget()
                .notify_property(SearchBarProperty::ShowCloseButton.name());
        }
        Ok(())
    }

    /// Escape from the connected Entry; requires eligible ancestry. This replaces no native
    /// key-event/preedit/IME handler.
    pub fn escape(&self) -> Result<(), SearchBarError> {
        let entry = self.connected_entry().ok_or(SearchBarError::NoEntry)?;
        entry.widget().ensure_interactive()?;
        self.set_search_mode(false)
    }

    /// Weakly connect a plain Entry; None disconnects. GTK permits explicit connections
    /// outside its subtree, so this does not fabricate descendant ownership.
    pub fn connect_entry(&self, entry: Option<&Entry>) -> Result<(), SearchBarError> {
        let search = entry.and_then(Entry::search_owner);
        self.replace_connection(entry, search.as_ref())
    }

    /// Weakly connect the actual SearchEntry stop-search action to conceal this bar.
    pub fn connect_search_entry(&self, entry: Option<&SearchEntry>) -> Result<(), SearchBarError> {
        self.replace_connection(entry.map(SearchEntry::entry), entry)
    }

    // A destroyed bar dropped its binding at dispose and adopts no new one (terminal destroy).
    fn replace_connection(
        &self,
        entry: Option<&Entry>,
        search: Option<&SearchEntry>,
    ) -> Result<(), SearchBarError> {
        self.widget().ensure_live()?;
        let binding = match entry {
            Some(entry) => Some(self.bind(entry, search)?),
            None => None,
        };
        let retired = std::mem::replace(&mut self.inner.state.borrow_mut().binding, binding);
        drop(retired);
        self.emit_changed(SearchBarChangeKind::EntryConnection);
        Ok(())
    }

    fn bind(
        &self,
        entry: &Entry,
        search: Option<&SearchEntry>,
    ) -> Result<EntryBinding, SearchBarError> {
        let serial = {
            let mut state = self.inner.state.borrow_mut();
            state.next_serial += 1;
            state.next_serial
        };
        let weak = self.downgrade();
        let terminal_handler = entry.widget().connect_changed(move |change| {
            if matches!(change, WidgetChange::Destroyed) {
                if let Some(bar) = weak.upgrade() {
                    bar.retire_entry(serial);
                }
            }
        })?;
        let mut binding = EntryBinding {
            serial,
            entry: entry.downgrade(),
            widget: entry.widget().downgrade(),
            search: search.map(SearchEntry::downgrade),
            stop_handler: None,
            terminal_handler,
            escape_handler: None,
        };
        let weak = self.downgrade();
        if let Some(search) = search {
            binding.stop_handler = Some(search.connect_stop_search(move |_| {
                if let Some(bar) = weak.upgrade() {
                    bar.request_close();
                }
            }));
        } else {
            let handler =
                entry
                    .widget()
                    .connect_specific_event(WidgetEventKind::KeyPress, move |event| {
                        if event.event.get_keyval() != Some(SEARCH_STOP_KEYVAL) {
                            return false;
                        }
                        let Some(bar) = weak.upgrade() else {
                            return false;
                        };
                        bar.request_close();
                        true
                    })?;
            binding.escape_handler = Some(handler);
        }
        Ok(binding)
    }

    fn retire_entry(&self, serial: u64) {
        let retired = {
            let mut state = self.inner.state.borrow_mut();
            if !state
                .binding
                .as_ref()
                .is_some_and(|binding| binding.serial == serial)
            {
                return;
            }
            state.binding.take()
        };
        drop(retired);
        self.emit_changed(SearchBarChangeKind::EntryConnection);
    }

    /// Admit a body into the center Box; Entry/SearchEntry bodies are connected automatically.
    pub fn add(&self, object: &OwnedWidget) -> Result<WidgetBoxChildId, SearchBarError> {
        let id = self.inner.bodies.center.add(object.clone())?;
        if let Some(search) = object.downcast_ref::<SearchEntry>() {
            self.connect_search_entry(Some(search))?;
        } else if let Some(entry) = object.downcast_ref::<Entry>() {
            self.connect_entry(Some(entry))?;
        }
        Ok(id)
    }

    /// Remove the exact actual center admission without destroying it. An explicit
    /// Entry connection stays weakly connected, as GTK's container removal does.
    pub fn remove(&self, id: WidgetBoxChildId) -> Result<(), SearchBarError> {
        Ok(self.inner.bodies.center.remove(id)?)
    }

    /// Observe committed owning policy in connection order, outside all state borrows.
    pub fn connect_changed(&self, callback: impl Fn(&SearchBarChange) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.inner.changed.disconnect(handler)
    }

    fn destroy_owned(&self) {
        let retired = {
            let mut state = self.inner.state.borrow_mut();
            state.mode = false;
            state.binding.take()
        };
        drop(retired);
        let revealer = self.inner.bodies.revealer.widget();
        revealer.release_container_parent(self.inner.owner);
        revealer.destroy();
        self.emit_changed(SearchBarChangeKind::Destroyed);
        // Dispose destroys the handlers once the terminal change has been delivered.
        self.inner.changed.disconnect_all();
    }
}
