//! Module: hex_toolkit.spinner
//! Purpose: Own a concrete activity widget and explicit caller-frame primitives.
//! Created: 2026-10-06
//! Architecture: A windowless WidgetClass consumes shared style, measurement and
//! clipped vector drawing; explicit metrics and caller clocks remain available. GTK3.24.52
//! gtkspinner.c and gtkcssimagebuiltin.c (GTK contributors, LGPL-2.0-or-later) inform
//! active no-ops, icon size and faded spokes. Adwaita requests one-second rotation;
//! this toolkit clock/primitive is explicit, not a GTK CSS/native frame scheduler.
//! Theme icons, CSS animation discovery, accessibility and native dispatch are absent.

use crate::box_layout::BoxMeasurement;
use crate::geometry::{GdkRectangle, GeometryError, PixelRect};
use crate::identity::OwnerId;
use crate::layout::{LayoutError, MAX_PIXEL_COUNT, RequestedSize};
use crate::signal::{HandlerId, Signal};
use crate::vector_path::{
    FlattenOptions, FlattenedPath, PathBuilder, PathCommand, PathError, PathPoint,
};
use crate::vector_stroke::{StrokeError, StrokeGeometry, StrokeOptions};
use crate::widget::{WidgetChange, WidgetClass, WidgetClassError, WidgetError, WidgetState};
use crate::widget_layout::{WidgetAxisSize, WidgetLayoutAxis, WidgetRequestMode};
use crate::widget_object::WidgetObject;
use std::cell::Cell;
use std::f64::consts::TAU;
use std::fmt;
use std::rc::{Rc, Weak};
use std::sync::Arc;

/// Upstream builtin icon default before caller CSS measurement.
pub const DEFAULT_SPINNER_ICON_SIZE: u32 = 16;
/// Explicit toolkit period matching Adwaita's one-second rotation request.
pub const DEFAULT_SPINNER_PERIOD_NS: u64 = 1_000_000_000;
/// Upstream builtin faded spoke count.
pub const SPINNER_SPOKE_COUNT: usize = 12;
/// Upstream logical line width, independent of output fractional scale.
pub const SPINNER_SPOKE_WIDTH: f64 = 2.0;
/// Upstream radius fraction truncated to the inset's integer logical pixels.
pub const SPINNER_INSET_FRACTION: f64 = 0.7;
const SPINNER_OPPOSITE_EDGES: u32 = 2;
const SPINNER_NANOSECONDS_PER_MICROSECOND: u64 = 1000;

/// Body-scoped caller-frame identity; stop/restart retires old identities.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SpinnerAnimationId {
    owner: OwnerId,
    sequence: u64,
}

/// Activity and clock state; running means requested active (hiding keeps it).
/// Painting and needs_frame() suppress concealed widgets; phase is integer modulo.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SpinnerSnapshot {
    pub running: bool,
    /// Explicit toolkit animation policy; false paints the active primitive at zero.
    pub animations_enabled: bool,
    /// Nonzero caller-clock rotation period.
    pub period_ns: u64,
    /// Current frame identity while running, including disabled animation policy.
    pub animation_id: Option<SpinnerAnimationId>,
    /// Elapsed remainder in [0,period_ns).
    pub phase_ns: u64,
    pub last_observed_time_ns: Option<u64>,
}

impl SpinnerSnapshot {
    /// Source node identity for explicit caller style resolution.
    pub const fn node_name(self) -> &'static str {
        "spinner"
    }

    pub const fn checked(self) -> bool {
        self.running
    }
}

/// Reason carried by the changed signal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SpinnerChangeKind {
    Running,
    /// Accepted caller frame, including same-phase full revolutions.
    Frame,
    AnimationPolicy,
    ClockReset,
    Destroyed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SpinnerError {
    Widget(WidgetError),
    NonMonotonicTime,
    StaleAnimation,
    NotRunning,
    AnimationsDisabled,
    AlreadyRunning,
    /// Period is zero or copied phase is invalid.
    InvalidClock,
    /// Logical dimensions exceed the shared signed range.
    ExtentLimit,
    /// Nonnegative resolved gadget extents do not fit the supplied rectangle.
    InsetsDoNotFit,
    Layout(LayoutError),
    Geometry(GeometryError),
    Path(PathError),
    Stroke(StrokeError),
}

impl From<WidgetError> for SpinnerError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<LayoutError> for SpinnerError {
    fn from(error: LayoutError) -> Self {
        Self::Layout(error)
    }
}

impl From<GeometryError> for SpinnerError {
    fn from(error: GeometryError) -> Self {
        Self::Geometry(error)
    }
}

impl From<PathError> for SpinnerError {
    fn from(error: PathError) -> Self {
        Self::Path(error)
    }
}

impl From<StrokeError> for SpinnerError {
    fn from(error: StrokeError) -> Self {
        Self::Stroke(error)
    }
}

impl fmt::Display for SpinnerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "spinner rejected: {self:?}")
    }
}

impl std::error::Error for SpinnerError {}

#[derive(Debug)]
pub enum SpinnerClassError {
    Model(SpinnerError),
    Css(crate::css::CssError),
    Widget(WidgetClassError),
    Service(String),
    UnsupportedStyle(&'static str),
}

impl From<SpinnerError> for SpinnerClassError {
    fn from(error: SpinnerError) -> Self {
        Self::Model(error)
    }
}

impl From<GeometryError> for SpinnerClassError {
    fn from(error: GeometryError) -> Self {
        Self::Model(error.into())
    }
}

impl fmt::Display for SpinnerClassError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Model(error) => error.fmt(formatter),
            Self::Css(error) => error.fmt(formatter),
            Self::Widget(error) => error.fmt(formatter),
            Self::Service(message) => formatter.write_str(message),
            Self::UnsupportedStyle(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for SpinnerClassError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Model(error) => Some(error),
            Self::Css(error) => Some(error),
            Self::Widget(error) => Some(error),
            _ => None,
        }
    }
}

fn spinner_class_failure(error: impl fmt::Display) -> SpinnerClassError {
    SpinnerClassError::Service(error.to_string())
}

struct Inner {
    owner: OwnerId,
    widget: WidgetState,
    snapshot: Cell<SpinnerSnapshot>,
    tick: Cell<Option<crate::widget::WidgetTickId>>,
    next_animation: Cell<u64>,
    anchor_ns: Cell<Option<u64>>,
    changed: Signal<SpinnerChangeKind>,
    base_handler: Cell<Option<HandlerId>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(tick) = self.tick.take() {
            self.widget.remove_tick_callback(tick);
        }
        if let Some(handler) = self.base_handler.take() {
            self.widget.disconnect_changed(handler);
        }
    }
}

/// Start/stop own a cancellable widget tick; explicit clock advancement remains
/// available. Programmatic changes remain allowed while hidden or insensitive.
#[derive(Clone)]
pub struct Spinner {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakSpinner {
    inner: Weak<Inner>,
}

impl WeakSpinner {
    pub fn upgrade(&self) -> Option<Spinner> {
        self.inner.upgrade().map(|inner| Spinner { inner })
    }
}

impl Default for Spinner {
    fn default() -> Self {
        Self::new()
    }
}

impl WidgetObject for Spinner {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }
}

struct SpinnerWidgetClass(Weak<Inner>);

impl SpinnerWidgetClass {
    fn spinner(&self) -> Option<Spinner> {
        self.0.upgrade().map(|inner| Spinner { inner })
    }

    fn measure(&self, axis: WidgetLayoutAxis) -> WidgetAxisSize {
        let Some(spinner) = self.spinner() else {
            return WidgetAxisSize {
                minimum: 0,
                natural: 0,
            };
        };
        match spinner.styled_metrics() {
            Ok((_, metrics)) => {
                let size = match axis {
                    WidgetLayoutAxis::Horizontal => metrics.requests.horizontal,
                    WidgetLayoutAxis::Vertical => metrics.requests.vertical,
                };
                WidgetAxisSize {
                    minimum: size.minimum() as i32,
                    natural: size.natural() as i32,
                }
            }
            Err(_) => WidgetAxisSize {
                minimum: -1,
                natural: -1,
            },
        }
    }
}

impl WidgetClass for SpinnerWidgetClass {
    fn get_request_mode(&self, _widget: &WidgetState) -> WidgetRequestMode {
        WidgetRequestMode::ConstantSize
    }

    fn get_preferred_width(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal)
    }

    fn get_preferred_height(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical)
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: GdkRectangle,
        _baseline: i32,
    ) -> Result<(), WidgetClassError> {
        widget.set_allocation(allocation)?;
        widget.set_clip(allocation)
    }

    fn draw(&self, draw: &crate::widget::WidgetDraw) -> bool {
        if let Some(spinner) = self.spinner() {
            let _ = spinner.draw_styled(&draw.context);
        }
        false
    }
}

impl Spinner {
    /// Construct stopped, hidden and sensitive, without clocks or native resources.
    pub fn new() -> Self {
        let spinner = Self {
            inner: Rc::new_cyclic(|weak| Inner {
                owner: OwnerId::new(),
                widget: WidgetState::with_builtin_class(
                    Rc::new(SpinnerWidgetClass(weak.clone())),
                    "GtkSpinner",
                    "spinner",
                ),
                snapshot: Cell::new(SpinnerSnapshot {
                    running: false,
                    animations_enabled: true,
                    period_ns: DEFAULT_SPINNER_PERIOD_NS,
                    animation_id: None,
                    phase_ns: 0,
                    last_observed_time_ns: None,
                }),
                tick: Cell::new(None),
                next_animation: Cell::new(0),
                anchor_ns: Cell::new(None),
                changed: Signal::new(),
                base_handler: Cell::new(None),
            }),
        };
        spinner
            .widget()
            .set_has_window(false)
            .expect("fresh windowless Spinner");
        let body = spinner.downgrade();
        spinner
            .widget()
            .set_owned_body_capture(move || {
                body.upgrade().map(crate::widget_object::OwnedWidget::new)
            })
            .expect("fresh Spinner body");
        let weak = spinner.downgrade();
        let handler = spinner
            .widget()
            .connect_changed(move |change| {
                if let (WidgetChange::Destroyed, Some(spinner)) = (change, weak.upgrade()) {
                    spinner.destroyed();
                }
            })
            .expect("new spinner base is live");
        spinner.inner.base_handler.set(Some(handler));
        spinner
    }

    pub fn widget(&self) -> WidgetState {
        self.inner.widget.clone()
    }

    pub fn downgrade(&self) -> WeakSpinner {
        WeakSpinner {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn snapshot(&self) -> SpinnerSnapshot {
        self.inner.snapshot.get()
    }

    fn styled_metrics(
        &self,
    ) -> Result<(crate::css::CssComputedStyle, SpinnerLayoutMetrics), SpinnerClassError> {
        let context = self
            .widget()
            .get_style_context()
            .map_err(spinner_class_failure)?;
        let style = context.capture().map_err(spinner_class_failure)?.computed();
        let axis_size = |minimum: u32, extras: [i64; 6]| {
            let content = if minimum == 0 {
                DEFAULT_SPINNER_ICON_SIZE
            } else {
                minimum
            };
            let size = extras
                .into_iter()
                .fold(i64::from(content), |sum, extra| sum + extra);
            let size = u32::try_from(size.max(0))
                .ok()
                .filter(|size| *size <= MAX_PIXEL_COUNT)
                .ok_or(SpinnerError::ExtentLimit)?;
            Ok::<_, SpinnerError>(RequestedSize::new(size, size)?)
        };
        let border = style.border_width;
        let (padding, margin) = (style.padding, style.margin);
        let horizontal = axis_size(
            style.minimum_width,
            [
                i64::from(border),
                i64::from(border),
                i64::from(padding.left),
                i64::from(padding.right),
                i64::from(margin.left),
                i64::from(margin.right),
            ],
        )?;
        let vertical = axis_size(
            style.minimum_height,
            [
                i64::from(border),
                i64::from(border),
                i64::from(padding.top),
                i64::from(padding.bottom),
                i64::from(margin.top),
                i64::from(margin.bottom),
            ],
        )?;
        let inset = |padding: u32, margin: i32| {
            u32::try_from((i64::from(border) + i64::from(padding) + i64::from(margin)).max(0))
                .map_err(|_| SpinnerError::ExtentLimit)
        };
        let metrics = SpinnerLayoutMetrics {
            requests: BoxMeasurement {
                horizontal,
                vertical,
            },
            insets: SpinnerInsets {
                left: inset(padding.left, margin.left)?,
                right: inset(padding.right, margin.right)?,
                top: inset(padding.top, margin.top)?,
                bottom: inset(padding.bottom, margin.bottom)?,
            },
        };
        Ok((style, metrics))
    }

    /// Widget drawing uses the same spoke geometry as worker painting.
    /// Unsupported CSS effects refuse.
    pub fn draw_styled(
        &self,
        context: &crate::widget::WidgetDrawContext,
    ) -> Result<(), SpinnerClassError> {
        use crate::vector_render::VectorPaint;
        let (style, metrics) = self.styled_metrics()?;
        let allocation = self.widget().allocation();
        let width = u32::try_from(allocation.width).map_err(|_| SpinnerError::ExtentLimit)?;
        let height = u32::try_from(allocation.height).map_err(|_| SpinnerError::ExtentLimit)?;
        if width == 0 || height == 0 {
            return Ok(());
        }
        let bounds = PixelRect::new(
            i64::from(allocation.x),
            i64::from(allocation.y),
            width,
            height,
        )?;
        if bounds.intersection(context.clip).is_none() {
            return Ok(());
        }
        let geometry = self.allocate(bounds, metrics)?;
        style
            .check_uniform_border_paint()
            .map_err(SpinnerClassError::Css)?;
        let fills = geometry
            .vector_fills(style.color, FlattenOptions::default())
            .map_err(spinner_class_failure)?;
        if !style.border_radii.is_right_angled()
            || style.icon_effect != crate::css::CssIconEffect::None
        {
            return Err(SpinnerClassError::UnsupportedStyle(
                "Spinner rounded borders and icon effects are not implemented",
            ));
        }
        let margin = style.margin;
        let background = PixelRect::new(
            bounds.x() + i64::from(margin.left),
            bounds.y() + i64::from(margin.top),
            u32::try_from(i64::from(width) - margin.horizontal())
                .map_err(|_| SpinnerError::InsetsDoNotFit)?,
            u32::try_from(i64::from(height) - margin.vertical())
                .map_err(|_| SpinnerError::InsetsDoNotFit)?,
        )?;
        let clip = crate::vector_render::VectorClipRect::from_rect(bounds)
            .map_err(spinner_class_failure)?;
        let mut paints = style
            .background_fills(background, Some(clip))
            .map_err(spinner_class_failure)?;
        let mut add_rectangle =
            |rectangle: PixelRect, paint: VectorPaint| -> Result<(), SpinnerClassError> {
                if rectangle.width() == 0 || rectangle.height() == 0 {
                    return Ok(());
                }
                let fill = crate::widget_paint::rectangle_fill(
                    rectangle,
                    style.background,
                    FlattenOptions::default(),
                )
                .map_err(spinner_class_failure)?;
                let mut fill = crate::vector_render::VectorPaintFill::from(fill);
                fill.paint = paint;
                paints.push(fill.with_clip(clip));
                Ok(())
            };
        let border = style
            .border_width
            .min(background.width() / SPINNER_OPPOSITE_EDGES)
            .min(background.height() / SPINNER_OPPOSITE_EDGES);
        if border != 0 {
            let (x, y) = (background.x(), background.y());
            let (width, height) = (background.width(), background.height());
            let side = height - border * SPINNER_OPPOSITE_EDGES;
            let edge = i64::from(border);
            for (x, y, width, height) in [
                (x, y, width, border),
                (x, background.bottom() - edge, width, border),
                (x, y + edge, border, side),
                (background.right() - edge, y + edge, border, side),
            ] {
                let rectangle = PixelRect::new(x, y, width, height)?;
                add_rectangle(rectangle, VectorPaint::Solid(style.border))?;
            }
        }
        for fill in fills {
            paints.push(crate::vector_render::VectorClippedPaintFill {
                fill: fill.fill.into(),
                clip: fill.clip,
            });
        }
        context
            .paint_vector_paints(&paints)
            .map_err(spinner_class_failure)
    }

    pub fn is_running(&self) -> bool {
        self.snapshot().running
    }

    pub fn animation_id(&self) -> Option<SpinnerAnimationId> {
        self.snapshot().animation_id
    }

    pub fn needs_frame(&self) -> bool {
        let snapshot = self.snapshot();
        !self.widget().is_destroyed()
            && snapshot.running
            && snapshot.animations_enabled
            && self.widget().setting_boolean("gtk-enable-animations", true)
            && self.widget().is_effectively_visible()
    }

    fn live(&self) -> Result<(), SpinnerError> {
        if self.widget().is_destroyed() {
            Err(WidgetError::Destroyed.into())
        } else {
            Ok(())
        }
    }

    fn next_identity(&self) -> SpinnerAnimationId {
        let sequence = self.inner.next_animation.get() + 1;
        self.inner.next_animation.set(sequence);
        SpinnerAnimationId {
            owner: self.inner.owner,
            sequence,
        }
    }

    fn publish(&self, kind: SpinnerChangeKind, redraw: bool) {
        if redraw && !self.widget().is_destroyed() {
            let _ = self.widget().queue_draw();
        }
        let _ = self.synchronize_tick();
        self.inner.changed.emit(&kind);
    }

    pub fn start(&self) -> Result<(), SpinnerError> {
        self.set_running(true)
    }

    pub fn stop(&self) -> Result<(), SpinnerError> {
        self.set_running(false)
    }

    /// Source-equivalent active assignment: notify, then apply this call's CHECKED flag.
    pub fn set_running(&self, running: bool) -> Result<(), SpinnerError> {
        self.widget().ensure_live().map_err(SpinnerError::Widget)?;
        let before = self.snapshot();
        if before.running == running {
            return Ok(());
        }
        let animation_id = (running && !self.widget().is_destroyed()).then(|| self.next_identity());
        self.inner.anchor_ns.set(None);
        self.inner.snapshot.set(SpinnerSnapshot {
            running,
            animation_id,
            phase_ns: 0,
            ..before
        });
        self.widget().notify_property("active");
        // A nested opposite setter can therefore leave active and CHECKED unequal, as in GTK.
        let flag = crate::widget::WidgetStateFlags::CHECKED;
        let _ = if running {
            self.widget().set_state_flags(flag, false)
        } else {
            self.widget().unset_state_flags(flag)
        };
        self.publish(SpinnerChangeKind::Running, true);
        Ok(())
    }

    /// Replace the nonzero period. Actual changes restart phase and replace a running token.
    pub fn set_period_ns(&self, period_ns: u64) -> Result<(), SpinnerError> {
        if period_ns == 0 {
            return Err(SpinnerError::InvalidClock);
        }
        self.set_animation_policy(period_ns, self.snapshot().animations_enabled)
    }

    /// Disabled active state paints static spokes. Actual changes retire a running token,
    /// reset phase and require a fresh first frame.
    pub fn set_animations_enabled(&self, enabled: bool) -> Result<(), SpinnerError> {
        self.set_animation_policy(self.snapshot().period_ns, enabled)
    }

    fn set_animation_policy(&self, period_ns: u64, enabled: bool) -> Result<(), SpinnerError> {
        self.live()?;
        let before = self.snapshot();
        if before.period_ns == period_ns && before.animations_enabled == enabled {
            return Ok(());
        }
        let animation_id = before.running.then(|| self.next_identity());
        self.inner.anchor_ns.set(None);
        self.inner.snapshot.set(SpinnerSnapshot {
            period_ns,
            animations_enabled: enabled,
            animation_id,
            phase_ns: 0,
            ..before
        });
        self.publish(SpinnerChangeKind::AnimationPolicy, true);
        Ok(())
    }

    /// Advance this active enabled identity on one monotonic clock; elapsed time skips
    /// missed rotations without catch-up callbacks.
    pub fn advance_frame(
        &self,
        identity: SpinnerAnimationId,
        now_ns: u64,
    ) -> Result<(), SpinnerError> {
        self.live()?;
        let before = self.snapshot();
        if !before.running {
            return Err(SpinnerError::NotRunning);
        }
        if before.animation_id != Some(identity) {
            return Err(SpinnerError::StaleAnimation);
        }
        if !before.animations_enabled {
            return Err(SpinnerError::AnimationsDisabled);
        }
        if before
            .last_observed_time_ns
            .is_some_and(|previous| now_ns < previous)
        {
            return Err(SpinnerError::NonMonotonicTime);
        }
        let anchor = self.inner.anchor_ns.get();
        if before.last_observed_time_ns == Some(now_ns) && anchor.is_some() {
            return Ok(());
        }
        let anchor = anchor.unwrap_or(now_ns);
        let phase_ns = (now_ns - anchor) % before.period_ns;
        self.inner.anchor_ns.set(Some(anchor));
        self.inner.snapshot.set(SpinnerSnapshot {
            phase_ns,
            last_observed_time_ns: Some(now_ns),
            ..before
        });
        self.publish(SpinnerChangeKind::Frame, before.phase_ns != phase_ns);
        Ok(())
    }

    /// Reset caller clock history only while stopped; this permits a new clock
    /// domain after restart without accepting backwards timestamps accidentally.
    pub fn reset_clock(&self) -> Result<(), SpinnerError> {
        self.live()?;
        let before = self.snapshot();
        if before.running {
            return Err(SpinnerError::AlreadyRunning);
        }
        if before.last_observed_time_ns.is_none() {
            return Ok(());
        }
        self.inner.anchor_ns.set(None);
        self.inner.snapshot.set(SpinnerSnapshot {
            last_observed_time_ns: None,
            ..before
        });
        self.publish(SpinnerChangeKind::ClockReset, false);
        Ok(())
    }

    fn destroyed(&self) {
        self.inner.anchor_ns.set(None);
        self.inner.snapshot.set(SpinnerSnapshot {
            animation_id: None,
            phase_ns: 0,
            ..self.snapshot()
        });
        self.publish(SpinnerChangeKind::Destroyed, false);
    }

    pub fn connect_changed(&self, callback: impl Fn(&SpinnerChangeKind) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.inner.changed.disconnect(handler)
    }
}

/// Nonnegative resolved gadget border/padding/margin extents.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SpinnerInsets {
    pub left: u32,
    pub right: u32,
    pub top: u32,
    pub bottom: u32,
}

/// Resolved gadget requests and content insets.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SpinnerLayoutMetrics {
    /// Complete gadget requests before outer WidgetState base adjustment.
    pub requests: BoxMeasurement,
    pub insets: SpinnerInsets,
}

impl SpinnerLayoutMetrics {
    /// Unstyled GTK builtin default16 on both axes, with no excluded content.
    pub fn unstyled() -> Self {
        let size = RequestedSize::new(DEFAULT_SPINNER_ICON_SIZE, DEFAULT_SPINNER_ICON_SIZE)
            .expect("source spinner default fits shared request policy");
        Self {
            requests: BoxMeasurement {
                horizontal: size,
                vertical: size,
            },
            insets: SpinnerInsets::default(),
        }
    }
}

/// Worker-owned immutable icon body; drawable captures running plus actual visibility.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SpinnerGeometry {
    pub snapshot: SpinnerSnapshot,
    /// Root gadget bounds and intrinsic clip.
    pub bounds: PixelRect,
    pub icon: PixelRect,
    pub drawable: bool,
}

/// One faded spoke as a stroke-fill path. Its alpha multiplier applies to the caller's
/// profile-tagged foreground before blending.
#[derive(Clone)]
pub struct SpinnerPrimitive {
    pub path: Arc<FlattenedPath>,
    pub opacity: f64,
}

impl SpinnerGeometry {
    pub(crate) fn vector_fills(
        self,
        foreground: crate::color::ProfiledColor,
        flatten: FlattenOptions,
    ) -> Result<Vec<crate::vector_render::VectorClippedFill>, crate::widget_paint::WidgetPaintError>
    {
        use crate::widget_paint::WidgetPaintError;
        let clip = crate::vector_render::VectorClipRect::from_rect(self.bounds)
            .map_err(WidgetPaintError::Clip)?;
        self.primitives(flatten)
            .map_err(WidgetPaintError::Spinner)?
            .into_iter()
            .map(|primitive| {
                let color = crate::color::ProfiledColor::new(
                    foreground.channels(),
                    foreground.alpha() * primitive.opacity,
                    foreground.profile(),
                )
                .map_err(WidgetPaintError::Color)?;
                Ok(crate::vector_render::VectorClippedFill {
                    fill: crate::vector_render::VectorFill {
                        path: primitive.path,
                        color,
                        rule: crate::vector_path::PathFillRule::NonZero,
                    },
                    clip: Some(clip),
                })
            })
            .collect()
    }

    /// Prepare the builtin-derived butt-ended spokes rotated by the phase; stopped,
    /// hidden or empty geometry emits nothing.
    pub fn primitives(
        self,
        flatten: FlattenOptions,
    ) -> Result<Vec<SpinnerPrimitive>, SpinnerError> {
        if !self.drawable || !self.snapshot.running || self.icon.is_empty() {
            return Ok(Vec::new());
        }
        if self.snapshot.period_ns == 0 || self.snapshot.phase_ns >= self.snapshot.period_ns {
            return Err(SpinnerError::InvalidClock);
        }
        flatten.validate()?;
        let radius = f64::from(self.icon.width().min(self.icon.height())) / 2.0;
        let inset = (SPINNER_INSET_FRACTION * radius).trunc();
        let center_x = self.icon.x() as f64 + f64::from(self.icon.width()) / 2.0;
        let center_y = self.icon.y() as f64 + f64::from(self.icon.height()) / 2.0;
        let rotation = if self.snapshot.animations_enabled {
            TAU * (self.snapshot.phase_ns as f64 / self.snapshot.period_ns as f64)
        } else {
            0.0
        };
        let options = StrokeOptions {
            width: SPINNER_SPOKE_WIDTH,
            ..StrokeOptions::default()
        };
        (0..SPINNER_SPOKE_COUNT)
            .map(|index| {
                let angle = rotation - TAU * index as f64 / SPINNER_SPOKE_COUNT as f64;
                let (xscale, yscale) = (angle.sin(), -angle.cos());
                let start = PathPoint::new(
                    center_x + (radius - inset) * xscale,
                    center_y + (radius - inset) * yscale,
                )?;
                let end = PathPoint::new(center_x + radius * xscale, center_y + radius * yscale)?;
                let mut builder = PathBuilder::new();
                builder.push(PathCommand::Move(start))?;
                builder.push(PathCommand::Line(end))?;
                let line = builder.snapshot().flatten(flatten)?;
                let path = StrokeGeometry::prepare(&line, &options)?.into_flattened();
                Ok(SpinnerPrimitive {
                    path: Arc::new(path),
                    opacity: 1.0 - index as f64 / SPINNER_SPOKE_COUNT as f64,
                })
            })
            .collect()
    }
}

impl Spinner {
    /// Resolve the icon rectangle; undersized icons are accepted but insets needing
    /// negative content are unsupported.
    pub fn allocate(
        &self,
        bounds: PixelRect,
        metrics: SpinnerLayoutMetrics,
    ) -> Result<SpinnerGeometry, SpinnerError> {
        self.live()?;
        if bounds.width() > MAX_PIXEL_COUNT || bounds.height() > MAX_PIXEL_COUNT {
            return Err(SpinnerError::ExtentLimit);
        }
        let insets = metrics.insets;
        let width = bounds
            .width()
            .checked_sub(insets.left.saturating_add(insets.right))
            .ok_or(SpinnerError::InsetsDoNotFit)?;
        let height = bounds
            .height()
            .checked_sub(insets.top.saturating_add(insets.bottom))
            .ok_or(SpinnerError::InsetsDoNotFit)?;
        let x = bounds.x() + i64::from(insets.left);
        let y = bounds.y() + i64::from(insets.top);
        let snapshot = self.snapshot();
        Ok(SpinnerGeometry {
            snapshot,
            bounds,
            icon: PixelRect::new(x, y, width, height)?,
            drawable: snapshot.running && self.widget().is_effectively_visible(),
        })
    }

    fn synchronize_tick(&self) -> Result<(), SpinnerError> {
        if !self.is_running() || self.widget().is_destroyed() {
            if let Some(id) = self.inner.tick.take() {
                self.widget().remove_tick_callback(id);
            }
            return Ok(());
        }
        if self.inner.tick.get().is_some() {
            return Ok(());
        }
        let weak = self.downgrade();
        let id = self.widget().add_tick_callback(move |event| {
            let Some(spinner) = weak.upgrade() else {
                return false;
            };
            if spinner.needs_frame() {
                let time = event.clock.get_frame_time().ok().and_then(|time| {
                    u64::try_from(time)
                        .ok()?
                        .checked_mul(SPINNER_NANOSECONDS_PER_MICROSECOND)
                });
                if let (Some(animation), Some(time)) = (spinner.animation_id(), time) {
                    let _ = spinner.advance_frame(animation, time);
                }
            }
            let running = spinner.is_running() && !spinner.widget().is_destroyed();
            if !running {
                spinner.inner.tick.set(None);
            }
            running
        })?;
        self.inner.tick.set(Some(id));
        Ok(())
    }

    pub fn active_property(&self) -> bool {
        self.is_running()
    }

    pub fn set_active_property(&self, active: bool) -> Result<(), SpinnerError> {
        let freeze = self.widget().freeze_property_notify();
        let result = self.set_running(active);
        drop(freeze);
        result
    }

    pub fn connect_active_notify(&self, callback: impl Fn(&bool) + 'static) -> HandlerId {
        let weak = self.downgrade();
        self.widget().connect_notify(Some("active"), move |_| {
            if let Some(spinner) = weak.upgrade() {
                callback(&spinner.is_running());
            }
        })
    }

    pub fn disconnect_active_notify(&self, id: HandlerId) -> bool {
        self.widget().disconnect_notify(id)
    }
}
