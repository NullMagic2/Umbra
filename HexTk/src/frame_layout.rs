//! Module: hex_toolkit.frame_layout
//! Purpose: Port frame/aspect geometry and contextual request orchestration.
//! Created: 2026-10-05
//! Architecture: Frame owns slots; providers supply base-adjusted requests and resolved gadget
//! metrics. Signed core geometry excludes outer widget dispatch, clipping and native drawing.
//! Source provenance: GTK 3.24.52 gtkframe.c, gtkaspectframe.c, gtkcssgadget.c
//! and gtksizerequest.c, GTK team, LGPL-2.0-or-later; independent Rust translation.

use crate::frame::{
    AspectFramePolicy, DEFAULT_FRAME_ASPECT_RATIO, Frame, FrameChildId, FrameError,
    FrameLabelAlignment, FrameSlot, FrameSnapshot, MAX_FRAME_ASPECT_RATIO, MIN_FRAME_ASPECT_RATIO,
};
use crate::geometry::{GeometryError, PixelRect};
use crate::layout::{LayoutError, MAX_PIXEL_COUNT, RequestedSize};
use crate::widget_layout::{WidgetLayoutAxis, WidgetLayoutDirection, WidgetRequestMode};
use crate::widget_object::WeakOwnedWidget;
use std::fmt;

/// Round-to-nearest offset used by GTK's aspect extent computation.
const ASPECT_EXTENT_ROUNDING_OFFSET: f64 = 0.5;

/// Resolved signed aggregate margin/border/padding for the border gadget.
/// Negative caller-resolved margins remain representable; no CSS parsing occurs.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FrameInsets {
    pub left: i32,
    pub right: i32,
    pub top: i32,
    pub bottom: i32,
}

impl FrameInsets {
    fn axis(self, axis: WidgetLayoutAxis) -> Result<i32, FrameLayoutError> {
        match axis {
            WidgetLayoutAxis::Horizontal => self.left.checked_add(self.right),
            WidgetLayoutAxis::Vertical => self.top.checked_add(self.bottom),
        }
        .ok_or(FrameLayoutError::ArithmeticOverflow)
    }
}

/// Caller-resolved border gadget metrics; outer frame gadget style and base widget margins are
/// separate boundaries. Zero default represents an unstyled core.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FrameBoxMetrics {
    pub extents: FrameInsets,
    /// Resolved border gadget CSS minimum content width.
    pub minimum_width: u32,
    /// Resolved border gadget CSS minimum content height.
    pub minimum_height: u32,
}

impl FrameBoxMetrics {
    fn validate(self) -> Result<(), FrameLayoutError> {
        self.extents.axis(WidgetLayoutAxis::Horizontal)?;
        self.extents.axis(WidgetLayoutAxis::Vertical)?;
        if self.minimum_width > MAX_PIXEL_COUNT || self.minimum_height > MAX_PIXEL_COUNT {
            return Err(FrameLayoutError::ArithmeticOverflow);
        }
        Ok(())
    }

    fn minimum(self, axis: WidgetLayoutAxis) -> u32 {
        match axis {
            WidgetLayoutAxis::Horizontal => self.minimum_width,
            WidgetLayoutAxis::Vertical => self.minimum_height,
        }
    }
}

/// Raw signed GTK allocation intermediate. Negative extents are preserved for
/// border-content arithmetic, rather than silently claiming parent containment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameRectangle {
    pub x: i32,
    pub y: i32,
    /// Signed logical width; a negative intermediate cannot become PixelRect.
    pub width: i32,
    pub height: i32,
}

impl FrameRectangle {
    fn checked(x: i64, y: i64, width: i64, height: i64) -> Result<Self, FrameLayoutError> {
        let convert =
            |value: i64| i32::try_from(value).map_err(|_| FrameLayoutError::ArithmeticOverflow);
        let rectangle = Self {
            x: convert(x)?,
            y: convert(y)?,
            width: convert(width)?,
            height: convert(height)?,
        };
        convert(x + width)?;
        convert(y + height)?;
        Ok(rectangle)
    }

    /// Convert nonnegative extents to shared logical pixel geometry. This does
    /// not apply outer widget alignment, clipping or GTK's final allocation floor.
    pub fn pixel_rect(self) -> Result<PixelRect, FrameLayoutError> {
        if self.width < 0 || self.height < 0 {
            return Err(FrameLayoutError::NegativeExtent);
        }
        Ok(PixelRect::new(
            i64::from(self.x),
            i64::from(self.y),
            self.width as u32,
            self.height as u32,
        )?)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameComputedChild {
    pub rectangle: FrameRectangle,
    pub reserved_label_height: u32,
    pub aspect_ratio: Option<f64>,
}

/// Source-derived core geometry: child box is before border extents, content after them.
/// No native child allocation; negative or escaping geometry is explicit.
#[derive(Clone, Debug, PartialEq)]
pub struct FrameAllocation {
    /// GTK's ordinary/aspect compute-child allocation before border styling.
    pub child_box: FrameRectangle,
    pub label: Option<FrameRectangle>,
    pub border_box: FrameRectangle,
    pub content: Option<FrameRectangle>,
    pub reserved_label_height: u32,
    /// Actual contextual visible title height, potentially different after aspect.
    pub allocated_label_height: u32,
    /// Effective aspect ratio, absent when content is hidden/absent or ordinary.
    pub aspect_ratio: Option<f64>,
}

/// Static arithmetic and incomplete-input failure; no partial geometry is returned.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameLayoutError {
    /// Signed GTK coordinate/extent/intermediate cannot be represented.
    ArithmeticOverflow,
    /// Raw geometry has negative extents at a PixelRect conversion boundary.
    NegativeExtent,
    /// Obey-child visible content lacks its paired minimum requisition.
    MissingChildMinimum,
    Request(LayoutError),
    Geometry(GeometryError),
}

impl From<LayoutError> for FrameLayoutError {
    fn from(error: LayoutError) -> Self {
        Self::Request(error)
    }
}

impl From<GeometryError> for FrameLayoutError {
    fn from(error: GeometryError) -> Self {
        Self::Geometry(error)
    }
}

impl fmt::Display for FrameLayoutError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "frame layout error: {self:?}")
    }
}

impl std::error::Error for FrameLayoutError {}

/// Truncate a gfloat expression toward zero into a gint, as the GTK source assignment does.
fn truncate(value: f32) -> Result<i32, FrameLayoutError> {
    let value = f64::from(value.trunc());
    if value.is_finite() && (f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&value) {
        Ok(value as i32)
    } else {
        Err(FrameLayoutError::ArithmeticOverflow)
    }
}

/// Reusable static core with explicit resolved border style and source properties.
#[derive(Clone, Copy)]
pub struct FrameLayout {
    alignment: FrameLabelAlignment,
    aspect: Option<AspectFramePolicy>,
    metrics: FrameBoxMetrics,
    direction: WidgetLayoutDirection,
}

impl FrameLayout {
    /// Validate resolved metrics; inputs are already finite validated policies.
    pub fn new(
        alignment: FrameLabelAlignment,
        aspect: Option<AspectFramePolicy>,
        metrics: FrameBoxMetrics,
        direction: WidgetLayoutDirection,
    ) -> Result<Self, FrameLayoutError> {
        metrics.validate()?;
        Ok(Self {
            alignment,
            aspect,
            metrics,
            direction,
        })
    }

    /// Frame measurement from visible caller requests; the caller already applied the border inset.
    /// Label constraints use the original frame content width.
    pub fn measure(
        &self,
        axis: WidgetLayoutAxis,
        content: Option<RequestedSize>,
        label: Option<RequestedSize>,
    ) -> Result<RequestedSize, FrameLayoutError> {
        let content = content.unwrap_or(RequestedSize::new(0, 0)?);
        let extra = i64::from(self.metrics.extents.axis(axis)?);
        let floor = self.metrics.minimum(axis);
        let mut minimum = (i64::from(content.minimum().max(floor)) + extra).max(0);
        let mut natural = (i64::from(content.natural().max(floor)) + extra).max(0);
        if let Some(label) = label {
            match axis {
                WidgetLayoutAxis::Horizontal => {
                    minimum = minimum.max(i64::from(label.minimum()));
                    natural = natural.max(i64::from(label.natural()));
                }
                WidgetLayoutAxis::Vertical => {
                    minimum += i64::from(label.minimum());
                    natural += i64::from(label.natural());
                }
            }
        }
        let convert =
            |value: i64| u32::try_from(value).map_err(|_| FrameLayoutError::ArithmeticOverflow);
        Ok(RequestedSize::new(convert(minimum)?, convert(natural)?)?)
    }

    /// Ordinary compute-child then optional aspect fit; obey-child uses the paired content
    /// minimum. Ordinary dimensions floor to one; AspectFrame rounding can yield a zero extent.
    pub fn compute_child_box(
        &self,
        bounds: PixelRect,
        reserved_label_height: u32,
        content_visible: bool,
        child_minimum: Option<(u32, u32)>,
    ) -> Result<(FrameRectangle, Option<f64>), FrameLayoutError> {
        let reserved = i64::from(reserved_label_height);
        let full = FrameRectangle::checked(
            bounds.x(),
            bounds.y() + reserved,
            i64::from(bounds.width()).max(1),
            (i64::from(bounds.height()) - reserved).max(1),
        )?;
        let Some(policy) = self.aspect.filter(|_| content_visible) else {
            return Ok((full, None));
        };
        let ratio = if policy.obey_child() {
            match child_minimum.ok_or(FrameLayoutError::MissingChildMinimum)? {
                (width, height) if height != 0 => {
                    (f64::from(width) / f64::from(height)).max(MIN_FRAME_ASPECT_RATIO)
                }
                (width, _) if width != 0 => MAX_FRAME_ASPECT_RATIO,
                _ => f64::from(DEFAULT_FRAME_ASPECT_RATIO),
            }
        } else {
            f64::from(policy.ratio())
        };
        let (full_width, full_height) = (f64::from(full.width), f64::from(full.height));
        let (width, height) = if ratio * full_height > full_width {
            (
                full_width,
                (full_width / ratio + ASPECT_EXTENT_ROUNDING_OFFSET).trunc(),
            )
        } else {
            (
                (ratio * full_height + ASPECT_EXTENT_ROUNDING_OFFSET).trunc(),
                full_height,
            )
        };
        let extent = 0.0..=f64::from(i32::MAX);
        if !extent.contains(&width) || !extent.contains(&height) {
            return Err(FrameLayoutError::ArithmeticOverflow);
        }
        let (width, height) = (width as i32, height as i32);
        let x = truncate(full.x as f32 + (full.width - width) as f32 * policy.x())?;
        let y = truncate(full.y as f32 + (full.height - height) as f32 * policy.y())?;
        let rectangle = FrameRectangle::checked(x.into(), y.into(), width.into(), height.into())?;
        Ok((rectangle, Some(ratio)))
    }

    /// Allocate title, border box and raw content from a computed child box. title holds the
    /// visible label's width and its height at that width. No child allocation is dispatched.
    pub fn allocate(
        &self,
        computed: FrameComputedChild,
        title: Option<(u32, u32)>,
        content_visible: bool,
    ) -> Result<FrameAllocation, FrameLayoutError> {
        let child_box = computed.rectangle;
        // Class overrides may supply arbitrary geometry; extents must still be nonnegative.
        child_box.pixel_rect()?;
        let (x, y) = (i64::from(child_box.x), i64::from(child_box.y));
        let (width, height) = (i64::from(child_box.width), i64::from(child_box.height));
        let mut label = None;
        let mut allocated_height = 0;
        if let Some((title_width, title_height)) = title {
            let xalign = match self.direction {
                WidgetLayoutDirection::LeftToRight => self.alignment.x(),
                WidgetLayoutDirection::RightToLeft => 1.0 - self.alignment.x(),
            };
            let extra = (width - i64::from(title_width)) as f32;
            let title_x = truncate(child_box.x as f32 + extra * xalign)?;
            label = Some(FrameRectangle::checked(
                title_x.into(),
                y - i64::from(title_height),
                title_width.into(),
                title_height.into(),
            )?);
            allocated_height = title_height;
        }
        let height_extra = i64::from(truncate(
            (1.0 - self.alignment.y()) * allocated_height as f32,
        )?);
        let border_box =
            FrameRectangle::checked(x, y - height_extra, width, height + height_extra)?;
        let content = if content_visible {
            let extents = self.metrics.extents;
            let inner = |extent: i32, axis| {
                Ok::<_, FrameLayoutError>((extent as i64 - i64::from(extents.axis(axis)?)).max(0))
            };
            let gadget_width = inner(border_box.width, WidgetLayoutAxis::Horizontal)?;
            let gadget_height = inner(border_box.height, WidgetLayoutAxis::Vertical)?;
            Some(FrameRectangle::checked(
                i64::from(border_box.x) + i64::from(extents.left),
                i64::from(border_box.y) + i64::from(extents.top) + height_extra,
                gadget_width,
                (gadget_height - height_extra).max(0),
            )?)
        } else {
            None
        };
        Ok(FrameAllocation {
            child_box,
            label,
            border_box,
            content,
            reserved_label_height: computed.reserved_label_height,
            allocated_label_height: allocated_height,
            aspect_ratio: computed.aspect_ratio,
        })
    }
}

/// Advertised request mode of one admitted child, including hidden children.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameChildMeasureSpec {
    pub id: FrameChildId,
    pub mode: WidgetRequestMode,
}

/// One ungrouped/base-adjusted query; providers own request mode, CSS/font measurement and base
/// adjustment. That boundary must not be applied again here.
#[derive(Clone)]
pub struct FrameMeasureQuery {
    pub id: FrameChildId,
    pub slot: FrameSlot,
    pub object: WeakOwnedWidget,
    pub axis: WidgetLayoutAxis,
    pub for_size: Option<u32>,
    pub mode: WidgetRequestMode,
}

/// Measurement or provider failure.
#[derive(Debug)]
pub enum FrameMeasureError {
    Frame(FrameError),
    Layout(FrameLayoutError),
    /// An admitted child lacks a mode entry, including a hidden child.
    MissingChild,
    UnknownChild,
    /// Counterpart constraint exceeded the signed GTK logical domain.
    InvalidConstraint,
    ProviderRejected(String),
}

impl From<FrameError> for FrameMeasureError {
    fn from(error: FrameError) -> Self {
        Self::Frame(error)
    }
}

impl From<FrameLayoutError> for FrameMeasureError {
    fn from(error: FrameLayoutError) -> Self {
        Self::Layout(error)
    }
}

impl fmt::Display for FrameMeasureError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "frame measurement error: {self:?}")
    }
}

impl std::error::Error for FrameMeasureError {}

type MeasureProvider<'a> =
    &'a mut dyn FnMut(&FrameMeasureQuery) -> Result<RequestedSize, FrameMeasureError>;

/// One measurement pass; repeated identical child queries reuse the first provider answer.
struct Operation<'a> {
    context: &'a FrameMeasureContext,
    provider: MeasureProvider<'a>,
    cache: Vec<((FrameChildId, WidgetLayoutAxis, Option<u32>), RequestedSize)>,
}

impl Operation<'_> {
    fn visible(&self, slot: FrameSlot) -> bool {
        self.context.snapshot.children[slot.index()]
            .as_ref()
            .is_some_and(|child| child.widget.is_visible())
    }

    fn query(
        &mut self,
        slot: FrameSlot,
        axis: WidgetLayoutAxis,
        for_size: Option<u32>,
    ) -> Result<RequestedSize, FrameMeasureError> {
        let child = self.context.snapshot.children[slot.index()].as_ref();
        let Some(child) = child.filter(|child| child.widget.is_visible()) else {
            return Ok(RequestedSize::new(0, 0).map_err(FrameLayoutError::from)?);
        };
        let mode = self.context.mode(child.id)?;
        let for_size = if mode == WidgetRequestMode::ConstantSize {
            None
        } else {
            for_size
        };
        let key = (child.id, axis, for_size);
        if let Some((_, size)) = self.cache.iter().find(|(cached, _)| *cached == key) {
            return Ok(*size);
        }
        let query = FrameMeasureQuery {
            id: child.id,
            slot,
            object: child.object.downgrade(),
            axis,
            for_size,
            mode,
        };
        let size = (self.provider)(&query)?;
        self.cache.push((key, size));
        Ok(size)
    }

    /// GTK's paired minimum requisition, following the content's request mode.
    fn minimum_preferred_size(&mut self) -> Result<(u32, u32), FrameMeasureError> {
        let child = self.context.snapshot.children[FrameSlot::Content.index()].as_ref();
        let child = child.ok_or(FrameMeasureError::MissingChild)?;
        let (horizontal, vertical) = (WidgetLayoutAxis::Horizontal, WidgetLayoutAxis::Vertical);
        if self.context.mode(child.id)? == WidgetRequestMode::HeightForWidth {
            let width = self.query(FrameSlot::Content, horizontal, None)?.minimum();
            Ok((
                width,
                self.query(FrameSlot::Content, vertical, Some(width))?
                    .minimum(),
            ))
        } else {
            let height = self.query(FrameSlot::Content, vertical, None)?.minimum();
            Ok((
                self.query(FrameSlot::Content, horizontal, Some(height))?
                    .minimum(),
                height,
            ))
        }
    }

    /// Label height at the given width limit, clamped to the label's natural width.
    fn label_height(&mut self, width_limit: u32) -> Result<(u32, u32), FrameMeasureError> {
        let natural = self
            .query(FrameSlot::Label, WidgetLayoutAxis::Horizontal, None)?
            .natural();
        let width = width_limit.min(natural);
        Ok((
            width,
            self.query(FrameSlot::Label, WidgetLayoutAxis::Vertical, Some(width))?
                .minimum(),
        ))
    }

    fn compute_child(
        &mut self,
        bounds: PixelRect,
    ) -> Result<FrameComputedChild, FrameMeasureError> {
        let context = self.context;
        context
            .frame
            .dispatch_compute_child_allocation(bounds, &mut || {
                // AspectFrame requests content minima before chaining to Frame's
                // label reservation. Overrides choose whether to invoke this parent.
                let content_visible = self.visible(FrameSlot::Content);
                let obey_child = context
                    .snapshot
                    .aspect
                    .is_some_and(|policy| policy.obey_child());
                let child_minimum = if obey_child && content_visible {
                    Some(self.minimum_preferred_size()?)
                } else {
                    None
                };
                let reserved_label_height =
                    if context.snapshot.children[FrameSlot::Label.index()].is_some() {
                        self.label_height(bounds.width())?.1
                    } else {
                        0
                    };
                let (rectangle, aspect_ratio) = context.layout.compute_child_box(
                    bounds,
                    reserved_label_height,
                    content_visible,
                    child_minimum,
                )?;
                Ok(FrameComputedChild {
                    rectangle,
                    reserved_label_height,
                    aspect_ratio,
                })
            })
    }
}

/// Measures and allocates one frame from a snapshot of its current children and properties.
/// Providers supply ungrouped/base-adjusted requests; no native dispatch.
pub struct FrameMeasureContext {
    frame: Frame,
    snapshot: FrameSnapshot,
    specs: Vec<FrameChildMeasureSpec>,
    layout: FrameLayout,
    metrics: FrameBoxMetrics,
}

impl FrameMeasureContext {
    /// Capture request modes for the admitted children and explicit resolved border metrics.
    pub fn new(
        frame: &Frame,
        specs: &[FrameChildMeasureSpec],
        metrics: FrameBoxMetrics,
        direction: WidgetLayoutDirection,
    ) -> Result<Self, FrameMeasureError> {
        let snapshot = frame.snapshot();
        let layout = FrameLayout::new(
            snapshot.label_alignment,
            snapshot.aspect,
            metrics,
            direction,
        )?;
        Ok(Self {
            frame: frame.clone(),
            snapshot,
            specs: specs.to_vec(),
            layout,
            metrics,
        })
    }

    fn mode(&self, id: FrameChildId) -> Result<WidgetRequestMode, FrameMeasureError> {
        let spec = self.specs.iter().find(|spec| spec.id == id);
        Ok(spec.ok_or(FrameMeasureError::MissingChild)?.mode)
    }

    fn operation<'a>(&'a self, provider: MeasureProvider<'a>) -> Operation<'a> {
        Operation {
            context: self,
            provider,
            cache: Vec::new(),
        }
    }

    pub fn compute_child_allocation(
        &self,
        bounds: PixelRect,
        provider: &mut impl FnMut(&FrameMeasureQuery) -> Result<RequestedSize, FrameMeasureError>,
    ) -> Result<FrameComputedChild, FrameMeasureError> {
        self.operation(provider).compute_child(bounds)
    }

    /// Core measurement: horizontal queries ignore the height, vertical use positive width only.
    /// Border width subtracts border extents, title width does not; outer adjustments are external.
    pub fn measure(
        &self,
        axis: WidgetLayoutAxis,
        for_size: Option<u32>,
        provider: &mut impl FnMut(&FrameMeasureQuery) -> Result<RequestedSize, FrameMeasureError>,
    ) -> Result<RequestedSize, FrameMeasureError> {
        if for_size.is_some_and(|size| size > MAX_PIXEL_COUNT) {
            return Err(FrameMeasureError::InvalidConstraint);
        }
        let for_size = for_size.filter(|_| axis == WidgetLayoutAxis::Vertical);
        let label_constraint = for_size.filter(|size| *size > 0);
        let content_constraint = match for_size {
            Some(size) => {
                let extents = self.metrics.extents.axis(WidgetLayoutAxis::Horizontal)?;
                let adjusted = (i64::from(size) - i64::from(extents)).max(0);
                let adjusted =
                    u32::try_from(adjusted).map_err(|_| FrameLayoutError::ArithmeticOverflow)?;
                (adjusted > 0).then_some(adjusted)
            }
            None => None,
        };
        let mut operation = self.operation(provider);
        let content = if operation.visible(FrameSlot::Content) {
            Some(operation.query(FrameSlot::Content, axis, content_constraint)?)
        } else {
            None
        };
        let label = if operation.visible(FrameSlot::Label) {
            Some(operation.query(FrameSlot::Label, axis, label_constraint)?)
        } else {
            None
        };
        Ok(self.layout.measure(axis, content, label)?)
    }

    /// Run title reservation, aspect fit, title query and border allocation. The caller commits
    /// the returned geometry to the frame.
    pub fn allocate(
        &self,
        bounds: PixelRect,
        provider: &mut impl FnMut(&FrameMeasureQuery) -> Result<RequestedSize, FrameMeasureError>,
    ) -> Result<FrameAllocation, FrameMeasureError> {
        let mut operation = self.operation(provider);
        let computed = operation.compute_child(bounds)?;
        let title = if operation.visible(FrameSlot::Label) {
            // GTK queries the title again at the actual child width; the cache reuses
            // the identical natural-width request.
            let width = u32::try_from(computed.rectangle.width)
                .map_err(|_| FrameLayoutError::NegativeExtent)?;
            Some(operation.label_height(width)?)
        } else {
            None
        };
        let content_visible = operation.visible(FrameSlot::Content);
        Ok(self.layout.allocate(computed, title, content_visible)?)
    }
}
