//! Module: hexface.desktop_panel.layout
//! Purpose: Validate persistent panel placement and resolve bounded physical geometry.
//! Created: 2026-12-06
//! Architecture: Application policy consumes installed-SDK monitor snapshots and logical sizes.
//! Pure placement/drag decisions are separate from widgets, persistence and X11 publication.
//! Size/mode semantics reference Xfce 4.20.8 panel-window.c/h (LGPL-2.0-or-later).

use crate::gdk_desktop::GdkMonitorSnapshot;
use crate::geometry::PixelRect;
use crate::scaling::ScaleFactor;
use std::io;

pub const PERCENT_UNITS: u32 = 10_000;
pub const MIN_LENGTH: u32 = 100;
pub const MAX_ROWS: u32 = 6;
pub const MAX_ICON_SIZE: u32 = 256;
pub const DRAG_SNAP_DISTANCE: i64 = 24;
const CORE_POSITION_MIN: i64 = i16::MIN as i64;
const CORE_POSITION_MAX: i64 = i16::MAX as i64;
const CORE_SIZE_MAX: u32 = u16::MAX as u32;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PanelEdge {
    #[default]
    Top,
    Bottom,
    Left,
    Right,
    Floating,
}

impl PanelEdge {
    pub fn key(self) -> &'static str {
        match self {
            Self::Top => "top",
            Self::Bottom => "bottom",
            Self::Left => "left",
            Self::Right => "right",
            Self::Floating => "floating",
        }
    }

    pub fn parse(key: &str) -> io::Result<Self> {
        match key {
            "top" => Ok(Self::Top),
            "bottom" => Ok(Self::Bottom),
            "left" => Ok(Self::Left),
            "right" => Ok(Self::Right),
            "floating" => Ok(Self::Floating),
            _ => Err(invalid("invalid panel edge")),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PanelMode {
    #[default]
    Horizontal,
    Vertical,
    Deskbar,
}

impl PanelMode {
    pub fn key(self) -> &'static str {
        match self {
            Self::Horizontal => "horizontal",
            Self::Vertical => "vertical",
            Self::Deskbar => "deskbar",
        }
    }

    pub fn parse(key: &str) -> io::Result<Self> {
        match key {
            "horizontal" => Ok(Self::Horizontal),
            "vertical" => Ok(Self::Vertical),
            "deskbar" => Ok(Self::Deskbar),
            _ => Err(invalid("invalid panel mode")),
        }
    }

    pub fn horizontal(self) -> bool {
        self == Self::Horizontal
    }
}

/// Percentages use hundredths of one percent. Position and floating coordinates describe
/// fractions of remaining travel, keeping every panel reachable when outputs or scales change.
/// A missing explicit output hides its panel; the home identity and preferences remain saved.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PanelLayout {
    pub output: Option<String>,
    pub edge: PanelEdge,
    pub mode: PanelMode,
    pub position: u32,
    pub floating_x: u32,
    pub floating_y: u32,
    pub locked: bool,
    pub span: bool,
    pub rows: u32,
    pub length: u32,
    pub maximum_length: u32,
    pub auto_length: bool,
    pub icon_size: u32,
}

impl Default for PanelLayout {
    fn default() -> Self {
        Self {
            output: None,
            edge: PanelEdge::Top,
            mode: PanelMode::Horizontal,
            position: 0,
            floating_x: 0,
            floating_y: 0,
            locked: false,
            span: false,
            rows: 1,
            length: PERCENT_UNITS,
            maximum_length: PERCENT_UNITS,
            auto_length: false,
            icon_size: 0,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PanelPlacement {
    pub bounds: PixelRect,
    pub region: PixelRect,
    pub output: String,
    pub scale: ScaleFactor,
}

impl PanelLayout {
    pub fn validate(&self) -> io::Result<()> {
        if self.output.as_ref().is_some_and(|name| {
            name.is_empty()
                || name.len() > super::MAX_ARGUMENT_BYTES
                || name.chars().any(char::is_control)
        }) || self.position > PERCENT_UNITS
            || self.floating_x > PERCENT_UNITS
            || self.floating_y > PERCENT_UNITS
            || !(1..=MAX_ROWS).contains(&self.rows)
            || !(MIN_LENGTH..=PERCENT_UNITS).contains(&self.length)
            || !(self.length..=PERCENT_UNITS).contains(&self.maximum_length)
            || self.icon_size > MAX_ICON_SIZE
            || matches!(self.edge, PanelEdge::Top | PanelEdge::Bottom) && !self.mode.horizontal()
            || matches!(self.edge, PanelEdge::Left | PanelEdge::Right) && self.mode.horizontal()
        {
            return Err(invalid(
                "invalid panel placement, dimensions or orientation",
            ));
        }
        Ok(())
    }

    pub fn value(&self) -> serde_json::Value {
        serde_json::json!({"output":self.output,"edge":self.edge.key(),"mode":self.mode.key(),"position":self.position,"floating_x":self.floating_x,"floating_y":self.floating_y,"locked":self.locked,"span":self.span,"rows":self.rows,"length":self.length,"maximum_length":self.maximum_length,"auto_length":self.auto_length,"icon_size":self.icon_size})
    }

    pub fn parse(value: &serde_json::Value) -> io::Result<Self> {
        let object = value
            .as_object()
            .ok_or_else(|| invalid("panel layout object"))?;
        const FIELDS: &[&str] = &[
            "output",
            "edge",
            "mode",
            "position",
            "floating_x",
            "floating_y",
            "locked",
            "span",
            "rows",
            "length",
            "maximum_length",
            "auto_length",
            "icon_size",
        ];
        if object.len() != FIELDS.len() || object.keys().any(|key| !FIELDS.contains(&key.as_str()))
        {
            return Err(invalid("panel layout fields"));
        }
        let text = |key: &str| {
            value[key]
                .as_str()
                .ok_or_else(|| invalid("panel layout string"))
        };
        let number = |key: &str| {
            value[key]
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| invalid("panel layout number"))
        };
        let boolean = |key: &str| {
            value[key]
                .as_bool()
                .ok_or_else(|| invalid("panel layout boolean"))
        };
        let output = match &value["output"] {
            serde_json::Value::Null => None,
            serde_json::Value::String(s) => Some(s.clone()),
            _ => return Err(invalid("panel output")),
        };
        let layout = Self {
            output,
            edge: PanelEdge::parse(text("edge")?)?,
            mode: PanelMode::parse(text("mode")?)?,
            position: number("position")?,
            floating_x: number("floating_x")?,
            floating_y: number("floating_y")?,
            locked: boolean("locked")?,
            span: boolean("span")?,
            rows: number("rows")?,
            length: number("length")?,
            maximum_length: number("maximum_length")?,
            auto_length: boolean("auto_length")?,
            icon_size: number("icon_size")?,
        };
        layout.validate()?;
        Ok(layout)
    }

    pub fn monitor<'a>(
        &self,
        home: &str,
        monitors: &'a [GdkMonitorSnapshot],
    ) -> Option<&'a GdkMonitorSnapshot> {
        let name = self.output.as_deref().unwrap_or(home);
        monitors
            .iter()
            .find(|m| m.plug_name == name && !m.native_bounds.is_empty())
    }

    /// Span only a contiguous strip sharing the bound output's scale and cross-axis extent.
    /// Holes, staggered edges and unlike densities end that strip, avoiding invisible content.
    pub fn place(
        &self,
        home: &str,
        monitors: &[GdkMonitorSnapshot],
        row_size: i32,
        natural_length: u32,
    ) -> io::Result<Option<PanelPlacement>> {
        self.validate()?;
        if !(super::MIN_PANEL_HEIGHT..=super::MAX_PANEL_HEIGHT).contains(&row_size) {
            return Err(invalid("invalid panel row size"));
        }
        let Some(monitor) = self.monitor(home, monitors) else {
            return Ok(None);
        };
        let mut region = monitor.native_bounds;
        let horizontal = self.mode.horizontal();
        if self.span && self.edge != PanelEdge::Floating {
            loop {
                let previous = region;
                for other in monitors {
                    let b = other.native_bounds;
                    let aligned = if horizontal {
                        b.y() == region.y() && b.height() == region.height()
                    } else {
                        b.x() == region.x() && b.width() == region.width()
                    };
                    let touches = if horizontal {
                        b.x() <= region.right() && b.right() >= region.x()
                    } else {
                        b.y() <= region.bottom() && b.bottom() >= region.y()
                    };
                    if other.scale == monitor.scale && !b.is_empty() && aligned && touches {
                        let x = region.x().min(b.x());
                        let y = region.y().min(b.y());
                        region = PixelRect::new(
                            x,
                            y,
                            u32::try_from(region.right().max(b.right()) - x)
                                .map_err(io::Error::other)?,
                            u32::try_from(region.bottom().max(b.bottom()) - y)
                                .map_err(io::Error::other)?,
                        )
                        .map_err(io::Error::other)?;
                    }
                }
                if region == previous {
                    break;
                }
            }
        }
        let major = if horizontal {
            region.width()
        } else {
            region.height()
        };
        let cross = if horizontal {
            region.height()
        } else {
            region.width()
        };
        let thickness = u32::try_from(
            monitor
                .scale
                .snap_edge(i64::from(row_size) * i64::from(self.rows))
                .map_err(io::Error::other)?,
        )
        .map_err(io::Error::other)?
        .max(1)
        .min(cross);
        let percent = |p: u32| {
            ((u64::from(major) * u64::from(p)).div_ceil(u64::from(PERCENT_UNITS)) as u32)
                .max(1)
                .min(major)
        };
        let minimum = percent(self.length);
        let maximum = percent(self.maximum_length);
        let natural = u32::try_from(
            monitor
                .scale
                .snap_edge(i64::from(natural_length))
                .map_err(io::Error::other)?,
        )
        .map_err(io::Error::other)?;
        let length = if self.auto_length {
            natural.clamp(minimum, maximum)
        } else {
            minimum
        };
        let offset =
            |travel: u32, p: u32| i64::from(travel) * i64::from(p) / i64::from(PERCENT_UNITS);
        let (width, height) = if horizontal {
            (length, thickness)
        } else {
            (thickness, length)
        };
        let mut x = region.x() + offset(region.width() - width, self.position);
        let mut y = region.y() + offset(region.height() - height, self.position);
        match self.edge {
            PanelEdge::Top => y = region.y(),
            PanelEdge::Bottom => y = region.bottom() - i64::from(height),
            PanelEdge::Left => x = region.x(),
            PanelEdge::Right => x = region.right() - i64::from(width),
            PanelEdge::Floating => {
                x = region.x() + offset(region.width() - width, self.floating_x);
                y = region.y() + offset(region.height() - height, self.floating_y);
            }
        }
        if !(CORE_POSITION_MIN..=CORE_POSITION_MAX).contains(&x)
            || !(CORE_POSITION_MIN..=CORE_POSITION_MAX).contains(&y)
            || width > CORE_SIZE_MAX
            || height > CORE_SIZE_MAX
        {
            return Err(invalid("panel exceeds core X11 geometry"));
        }
        Ok(Some(PanelPlacement {
            bounds: PixelRect::new(x, y, width, height).map_err(io::Error::other)?,
            region,
            output: monitor.plug_name.clone(),
            scale: monitor.scale,
        }))
    }

    pub fn dropped(&self, monitors: &[GdkMonitorSnapshot], x: i64, y: i64) -> io::Result<Self> {
        if self.locked {
            return Err(invalid("panel position is locked"));
        }
        let monitor = monitors
            .iter()
            .filter(|m| {
                x >= m.native_bounds.x()
                    && x < m.native_bounds.right()
                    && y >= m.native_bounds.y()
                    && y < m.native_bounds.bottom()
            })
            .min_by_key(|m| &m.plug_name)
            .ok_or_else(|| invalid("drop is outside connected outputs"))?;
        let b = monitor.native_bounds;
        let mut next = self.clone();
        next.output = Some(monitor.plug_name.clone());
        let candidates = [
            (x - b.x(), PanelEdge::Left),
            (b.right() - 1 - x, PanelEdge::Right),
            (y - b.y(), PanelEdge::Top),
            (b.bottom() - 1 - y, PanelEdge::Bottom),
        ];
        let (distance, edge) = candidates
            .into_iter()
            .min_by_key(|(distance, _)| *distance)
            .unwrap();
        let threshold = monitor
            .scale
            .snap_edge(DRAG_SNAP_DISTANCE)
            .map_err(io::Error::other)?;
        next.edge = if distance <= threshold {
            edge
        } else {
            PanelEdge::Floating
        };
        if matches!(next.edge, PanelEdge::Top | PanelEdge::Bottom) {
            next.mode = PanelMode::Horizontal;
        }
        if matches!(next.edge, PanelEdge::Left | PanelEdge::Right) && next.mode.horizontal() {
            next.mode = PanelMode::Vertical;
        }
        let fraction = |point: i64, start: i64, size: u32| {
            u32::try_from((point - start) * i64::from(PERCENT_UNITS) / i64::from(size.max(1)))
                .unwrap_or(0)
                .min(PERCENT_UNITS)
        };
        next.floating_x = fraction(x, b.x(), b.width());
        next.floating_y = fraction(y, b.y(), b.height());
        next.position = if next.mode.horizontal() {
            next.floating_x
        } else {
            next.floating_y
        };
        next.validate()?;
        Ok(next)
    }

    pub fn effective_icon_size(&self, row_size: i32) -> i32 {
        const CONTENT_PADDING: i32 = 10;
        let available = (row_size - CONTENT_PADDING).max(1);
        if self.icon_size == 0 {
            available
        } else {
            (self.icon_size as i32).min(available)
        }
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
