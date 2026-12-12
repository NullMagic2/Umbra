//! Module: hex_toolkit.desktop_snap
//! Purpose: Own snap layouts, edge targeting and their placement/interactive lifecycle.
//! Created: 2026-11-28
//! Architecture: Pure geometry resolves physical output edges and legal layout frames.
//! The WM supplies native input; this controller defers move candidates until release.

use crate::geometry::PixelRect;
use crate::scaling::ScaleFactor;
use std::collections::BTreeMap;

pub const SNAP_REQUEST_PROPERTY: &[u8] = b"_HEXTK_WM_SNAP";
pub const SNAP_STATE_PROPERTY: &[u8] = b"_HEXTK_WM_SNAP_STATE";
pub const SNAP_LAYOUTS_PROPERTY: &[u8] = b"_HEXTK_WM_SNAP_LAYOUTS";
pub const SNAP_PREVIEW_PROPERTY: &[u8] = b"_HEXTK_WM_SNAP_PREVIEW";
pub const SNAP_PICKER_PROPERTY: &[u8] = b"_HEXTK_WM_SNAP_PICKER";
pub const SNAP_PROTOCOL_VERSION: u32 = 1;
pub const SNAP_STATE_WORDS: usize = 6;
const CLEAR: u32 = 0;
const PLACE: u32 = 1;
const TOGGLE_MAXIMIZE: u32 = 2;
const LAYOUT: u32 = 3;
const RESTORE: u32 = 4;
const PENDING: u32 = 1;
const PLACED: u32 = 2;
const PARTS_PER_AXIS: u32 = 2;
pub const SNAP_DRAG_ACTIVATION_LOGICAL: i64 = 4;
const SNAP_EDGE_LOGICAL: i64 = 8;
const SNAP_CORNER_LOGICAL: i64 = 32;
const SNAP_PREVIEW_BORDER_LOGICAL: i64 = 3;
pub const SNAP_PICKER_COLUMNS: usize = 3;
const PICKER_ROWS: usize = DesktopSnapLayout::ALL.len() / SNAP_PICKER_COLUMNS;
const PICKER_CELL_WIDTH_LOGICAL: i64 = 72;
const PICKER_CELL_HEIGHT_LOGICAL: i64 = 48;
const PICKER_MARGIN_LOGICAL: i64 = 8;
const PICKER_ANCHOR_GAP_LOGICAL: i64 = 4;
const PICKER_MINIMUM_EDGE_LOGICAL: i64 = 24;

/// Floating client geometry before the first snap, qualified by its original density and
/// output origin. Repeated layout changes never round this snapshot through another output.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DesktopSnapRestoreGeometry {
    pub client: PixelRect,
    pub scale: ScaleFactor,
    pub output: PixelRect,
}

impl DesktopSnapRestoreGeometry {
    pub fn on_output(
        self,
        output: PixelRect,
        scale: ScaleFactor,
    ) -> Result<PixelRect, &'static str> {
        if self.client.is_empty() || self.output.is_empty() || output.is_empty() {
            return Err("empty restore geometry");
        }
        let convert = |value| {
            self.scale
                .rescale_edge(value, scale)
                .map_err(|_| "restore geometry overflow")
        };
        let x = output
            .x()
            .checked_add(convert(
                self.client
                    .x()
                    .checked_sub(self.output.x())
                    .ok_or("restore offset overflow")?,
            )?)
            .ok_or("restore position overflow")?;
        let y = output
            .y()
            .checked_add(convert(
                self.client
                    .y()
                    .checked_sub(self.output.y())
                    .ok_or("restore offset overflow")?,
            )?)
            .ok_or("restore position overflow")?;
        let width = u32::try_from(convert(i64::from(self.client.width()))?.max(1))
            .map_err(|_| "restore width overflow")?;
        let height = u32::try_from(convert(i64::from(self.client.height()))?.max(1))
            .map_err(|_| "restore height overflow")?;
        PixelRect::new(x, y, width, height).map_err(|_| "invalid restore rectangle")
    }
}

/// A titlebar grip is a horizontal fraction of the original frame plus a density-qualified
/// vertical offset. Restoring under a moving pointer avoids jumping to the saved root origin.
#[derive(Clone, Copy, Debug)]
pub struct DesktopSnapDragAnchor {
    pub frame: PixelRect,
    pub press: DesktopSnapPoint,
    pub scale: ScaleFactor,
    pub title_height: u32,
}

impl DesktopSnapDragAnchor {
    pub fn place(
        self,
        point: DesktopSnapPoint,
        size: DesktopSnapSize,
        scale: ScaleFactor,
        title_height: u32,
    ) -> Result<PixelRect, &'static str> {
        if self.frame.is_empty() || size.width == 0 || size.height == 0 {
            return Err("empty drag restore geometry");
        }
        let relative = (self
            .press
            .x
            .checked_sub(self.frame.x())
            .ok_or("drag anchor overflow")?)
        .clamp(0, i64::from(self.frame.width()));
        let numerator = i128::from(relative) * i128::from(size.width);
        let divisor = i128::from(self.frame.width());
        let grip_x =
            i64::try_from(numerator / divisor + i128::from(numerator % divisor * 2 >= divisor))
                .map_err(|_| "drag anchor overflow")?;
        let old_height = if self.title_height > 0 {
            self.title_height
        } else {
            self.frame.height()
        };
        let new_height = if title_height > 0 {
            title_height
        } else {
            size.height
        };
        let grip_y = self
            .scale
            .rescale_edge(
                (self
                    .press
                    .y
                    .checked_sub(self.frame.y())
                    .ok_or("drag anchor overflow")?)
                .clamp(0, i64::from(old_height.saturating_sub(1))),
                scale,
            )
            .map_err(|_| "drag anchor overflow")?
            .clamp(0, i64::from(new_height.saturating_sub(1)));
        PixelRect::new(
            point.x.checked_sub(grip_x).ok_or("drag anchor overflow")?,
            point.y.checked_sub(grip_y).ok_or("drag anchor overflow")?,
            size.width,
            size.height,
        )
        .map_err(|_| "invalid drag restore frame")
    }
}

/// Physical picker bounds and root-coordinate cells. The panel prefers the larger vertical
/// space beside its anchor, shrinking cells when needed rather than covering the control.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DesktopSnapPickerGeometry {
    pub bounds: PixelRect,
    pub cells: [PixelRect; DesktopSnapLayout::ALL.len()],
}

impl DesktopSnapPickerGeometry {
    pub fn new(
        anchor: PixelRect,
        area: PixelRect,
        scale: ScaleFactor,
    ) -> Result<Self, &'static str> {
        if anchor.is_empty() || area.is_empty() || anchor.intersection(area).is_none() {
            return Err("picker anchor is outside its workarea");
        }
        let scaled = |logical| {
            scale
                .snap_edge(logical)
                .map(|value| value.max(1) as u32)
                .map_err(|_| "invalid picker density")
        };
        let margin = scaled(PICKER_MARGIN_LOGICAL)?;
        let minimum = scaled(PICKER_MINIMUM_EDGE_LOGICAL)?;
        let gap = i64::from(scaled(PICKER_ANCHOR_GAP_LOGICAL)?);
        let width = (scaled(PICKER_CELL_WIDTH_LOGICAL)? * SNAP_PICKER_COLUMNS as u32
            + margin * (SNAP_PICKER_COLUMNS as u32 + 1))
            .min(area.width());
        let desired_height = (scaled(PICKER_CELL_HEIGHT_LOGICAL)? * PICKER_ROWS as u32
            + margin * (PICKER_ROWS as u32 + 1))
            .min(area.height());
        let below =
            (area.bottom() - anchor.bottom() - gap).clamp(0, i64::from(area.height())) as u32;
        let above = (anchor.y() - gap - area.y())
            .max(0)
            .min(i64::from(area.height())) as u32;
        let height = if below.max(above) >= minimum {
            desired_height.min(below.max(above))
        } else {
            desired_height
        };
        if width < minimum || height < minimum {
            return Err("workarea is too small for layout picker");
        }
        let x =
            (anchor.right() - i64::from(width)).clamp(area.x(), area.right() - i64::from(width));
        let desired_y = if below >= height {
            anchor.bottom() + gap
        } else if above >= height {
            anchor.y() - gap - i64::from(height)
        } else {
            area.y()
        };
        let y = desired_y.clamp(area.y(), area.bottom() - i64::from(height));
        let bounds = PixelRect::new(x, y, width, height).map_err(|_| "invalid picker bounds")?;
        let padding = margin
            .min(width / (SNAP_PICKER_COLUMNS as u32 * 2 + 2))
            .min(height / (PICKER_ROWS as u32 * 2 + 2))
            .max(1);
        let available_w = width - padding * (SNAP_PICKER_COLUMNS as u32 + 1);
        let available_h = height - padding * (PICKER_ROWS as u32 + 1);
        let mut cells = [bounds; DesktopSnapLayout::ALL.len()];
        for (index, cell) in cells.iter_mut().enumerate() {
            let col = (index % SNAP_PICKER_COLUMNS) as u32;
            let row = (index / SNAP_PICKER_COLUMNS) as u32;
            let left = available_w * col / SNAP_PICKER_COLUMNS as u32;
            let right = available_w * (col + 1) / SNAP_PICKER_COLUMNS as u32;
            let top = available_h * row / PICKER_ROWS as u32;
            let bottom = available_h * (row + 1) / PICKER_ROWS as u32;
            *cell = PixelRect::new(
                x + i64::from(padding + col * padding + left),
                y + i64::from(padding + row * padding + top),
                right - left,
                bottom - top,
            )
            .map_err(|_| "invalid picker cell")?;
        }
        Ok(Self { bounds, cells })
    }

    pub fn hit(&self, point: DesktopSnapPoint) -> Option<usize> {
        self.cells.iter().position(|cell| point.is_inside(*cell))
    }
}

/// The outline stays entirely inside the resolved physical frame. Thin targets become one
/// solid strip; ordinary targets use four disjoint strips and leave the center untouched.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DesktopSnapPreviewGeometry {
    pub frame: PixelRect,
    pub scale: ScaleFactor,
}

impl DesktopSnapPreviewGeometry {
    pub fn strips(self) -> Result<Vec<PixelRect>, &'static str> {
        if self.frame.is_empty() {
            return Err("empty snap preview");
        }
        let border = self
            .scale
            .snap_edge(SNAP_PREVIEW_BORDER_LOGICAL)
            .map_err(|_| "invalid snap preview density")?
            .max(1) as u32;
        if self.frame.width() <= border.saturating_mul(2)
            || self.frame.height() <= border.saturating_mul(2)
        {
            return Ok(vec![self.frame]);
        }
        let frame = self.frame;
        let middle_y = frame.y() + i64::from(border);
        let middle_height = frame.height() - border * 2;
        vec![
            PixelRect::new(frame.x(), frame.y(), frame.width(), border),
            PixelRect::new(
                frame.x(),
                frame.bottom() - i64::from(border),
                frame.width(),
                border,
            ),
            PixelRect::new(frame.x(), middle_y, border, middle_height),
            PixelRect::new(
                frame.right() - i64::from(border),
                middle_y,
                border,
                middle_height,
            ),
        ]
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| "invalid snap preview geometry")
    }
}

/// Physical root coordinates. Half-open output containment keeps shared seams unambiguous.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DesktopSnapPoint {
    pub x: i64,
    pub y: i64,
}

impl DesktopSnapPoint {
    pub fn is_inside(self, bounds: PixelRect) -> bool {
        self.x >= bounds.x()
            && self.x < bounds.right()
            && self.y >= bounds.y()
            && self.y < bounds.bottom()
    }
}

/// Physical sizes; zero is valid for a grid/aspect base, but never for a fitted client.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DesktopSnapSize {
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum DesktopSnapLayout {
    LeftHalf = 1,
    RightHalf = 2,
    TopHalf = 3,
    BottomHalf = 4,
    TopLeft = 5,
    TopRight = 6,
    BottomLeft = 7,
    BottomRight = 8,
    Maximize = 9,
}

impl DesktopSnapLayout {
    pub const ALL: [Self; 9] = [
        Self::LeftHalf,
        Self::RightHalf,
        Self::TopHalf,
        Self::BottomHalf,
        Self::TopLeft,
        Self::TopRight,
        Self::BottomLeft,
        Self::BottomRight,
        Self::Maximize,
    ];

    pub fn from_word(word: u32) -> Result<Self, &'static str> {
        Self::ALL
            .into_iter()
            .find(|layout| *layout as u32 == word)
            .ok_or("unknown snap layout")
    }

    /// Edge and corner bands are logical pixels scaled once at the pointer's output.
    /// A corner needs an actual edge hit; merely entering its square never arms a target.
    pub fn at_pointer(
        bounds: PixelRect,
        scale: ScaleFactor,
        point: DesktopSnapPoint,
    ) -> Option<Self> {
        if !point.is_inside(bounds) {
            return None;
        }
        let edge = scale.snap_edge(SNAP_EDGE_LOGICAL).ok()?.max(1);
        let corner = scale.snap_edge(SNAP_CORNER_LOGICAL).ok()?.max(edge);
        let left = point.x - bounds.x();
        let right = bounds.right() - 1 - point.x;
        let top = point.y - bounds.y();
        let bottom = bounds.bottom() - 1 - point.y;
        let horizontal_edge = left.min(right) < edge;
        let vertical_edge = top.min(bottom) < edge;
        if !horizontal_edge && !vertical_edge {
            return None;
        }
        let near_left = left <= right && left < corner;
        let near_right = right < left && right < corner;
        let near_top = top <= bottom && top < corner;
        let near_bottom = bottom < top && bottom < corner;
        match (near_left, near_right, near_top, near_bottom) {
            (true, _, true, _) => Some(Self::TopLeft),
            (_, true, true, _) => Some(Self::TopRight),
            (true, _, _, true) => Some(Self::BottomLeft),
            (_, true, _, true) => Some(Self::BottomRight),
            _ if vertical_edge && top <= bottom => Some(Self::Maximize),
            _ if horizontal_edge && left <= right => Some(Self::LeftHalf),
            _ if horizontal_edge => Some(Self::RightHalf),
            _ => Some(Self::BottomHalf),
        }
    }

    /// Half-open physical partitions share one split edge. Odd pixels belong to right/bottom.
    pub fn region(self, workarea: PixelRect) -> Result<PixelRect, &'static str> {
        let split_x = workarea.x() + i64::from(workarea.width() / PARTS_PER_AXIS);
        let split_y = workarea.y() + i64::from(workarea.height() / PARTS_PER_AXIS);
        let left = matches!(self, Self::LeftHalf | Self::TopLeft | Self::BottomLeft);
        let right = self.right_aligned();
        let top = matches!(self, Self::TopHalf | Self::TopLeft | Self::TopRight);
        let bottom = self.bottom_aligned();
        let x = if right { split_x } else { workarea.x() };
        let y = if bottom { split_y } else { workarea.y() };
        let end_x = if left { split_x } else { workarea.right() };
        let end_y = if top { split_y } else { workarea.bottom() };
        let region = PixelRect::new(x, y, (end_x - x) as u32, (end_y - y) as u32)
            .map_err(|_| "invalid layout workarea")?;
        if region.is_empty() {
            return Err("layout region is empty");
        }
        Ok(region)
    }

    pub fn align(
        self,
        region: PixelRect,
        size: DesktopSnapSize,
    ) -> Result<PixelRect, &'static str> {
        if size.width == 0
            || size.height == 0
            || size.width > region.width()
            || size.height > region.height()
        {
            return Err("constrained frame does not fit layout region");
        }
        PixelRect::new(
            if self.right_aligned() {
                region.right() - i64::from(size.width)
            } else {
                region.x()
            },
            if self.bottom_aligned() {
                region.bottom() - i64::from(size.height)
            } else {
                region.y()
            },
            size.width,
            size.height,
        )
        .map_err(|_| "invalid layout frame")
    }

    fn right_aligned(self) -> bool {
        matches!(self, Self::RightHalf | Self::TopRight | Self::BottomRight)
    }

    fn bottom_aligned(self) -> bool {
        matches!(
            self,
            Self::BottomHalf | Self::BottomLeft | Self::BottomRight
        )
    }
}

/// Constraints are physical client sizes, excluding decoration. Explicit base dimensions
/// are subtracted for aspect checks; minimum-size fallback is only the increment-grid origin.
#[derive(Clone, Copy, Debug)]
pub struct DesktopSnapConstraints {
    pub minimum: DesktopSnapSize,
    pub maximum: Option<DesktopSnapSize>,
    pub base: DesktopSnapSize,
    pub increment: DesktopSnapSize,
    pub aspect: Option<[u32; 4]>,
    pub aspect_base: DesktopSnapSize,
}

impl Default for DesktopSnapConstraints {
    fn default() -> Self {
        Self {
            minimum: DesktopSnapSize {
                width: 1,
                height: 1,
            },
            maximum: None,
            base: DesktopSnapSize {
                width: 0,
                height: 0,
            },
            increment: DesktopSnapSize {
                width: 1,
                height: 1,
            },
            aspect: None,
            aspect_base: DesktopSnapSize {
                width: 0,
                height: 0,
            },
        }
    }
}

impl DesktopSnapConstraints {
    /// Choose the largest legal client area within capacity. The bounded width-grid scan
    /// handles narrow aspect bands and increment grids exactly, without floating-point drift.
    pub fn fit(self, capacity: DesktopSnapSize) -> Result<DesktopSnapSize, &'static str> {
        if capacity.width > u32::from(u16::MAX)
            || capacity.height > u32::from(u16::MAX)
            || self.increment.width == 0
            || self.increment.height == 0
        {
            return Err("invalid snap size constraints");
        }
        let maximum = self.maximum.unwrap_or(capacity);
        let cap_w = capacity.width.min(maximum.width);
        let cap_h = capacity.height.min(maximum.height);
        let min_w = self.minimum.width.max(1).max(self.base.width);
        let min_h = self.minimum.height.max(1).max(self.base.height);
        let grid = |cap: u32, base: u32, step: u32| {
            cap.checked_sub(base).map(|span| base + span / step * step)
        };
        if let Some([a, b, c, d]) = self.aspect {
            if [a, b, c, d].contains(&0)
                || u64::from(a) * u64::from(d) > u64::from(c) * u64::from(b)
            {
                return Err("invalid snap aspect range");
            }
        }
        let mut width =
            grid(cap_w, self.base.width, self.increment.width).ok_or("no legal snap size")?;
        let mut best: Option<DesktopSnapSize> = None;
        while width >= min_w {
            let (mut low, mut high) = (min_h, cap_h);
            if let Some([a, b, c, d]) = self.aspect {
                if width <= self.aspect_base.width {
                    break;
                }
                let content_w = u64::from(width - self.aspect_base.width);
                let floor_h =
                    content_w * u64::from(b) / u64::from(a) + u64::from(self.aspect_base.height);
                let ceil_h = (content_w * u64::from(d)).div_ceil(u64::from(c))
                    + u64::from(self.aspect_base.height);
                high = high.min(floor_h.min(u64::from(u32::MAX)) as u32);
                if ceil_h > u64::from(cap_h) {
                    high = 0;
                } else {
                    low = low
                        .max(ceil_h as u32)
                        .max(self.aspect_base.height.saturating_add(1));
                }
            }
            if let Some(height) =
                grid(high, self.base.height, self.increment.height).filter(|height| *height >= low)
            {
                let size = DesktopSnapSize { width, height };
                let area = u64::from(width) * u64::from(height);
                if best.is_none_or(|best| area > u64::from(best.width) * u64::from(best.height)) {
                    best = Some(size);
                }
            }
            let Some(next) = width
                .checked_sub(self.increment.width)
                .filter(|next| *next >= min_w)
            else {
                break;
            };
            if best.is_some_and(|best| {
                u64::from(next) * u64::from(cap_h) <= u64::from(best.width) * u64::from(best.height)
            }) {
                break;
            }
            width = next;
        }
        best.ok_or("window constraints cannot fit snap region")
    }
}

/// Place uses an outer frame in physical root coordinates, within core X11 geometry limits.
/// Clear relinquishes snap placement at its current geometry; restore layouts belong elsewhere.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DesktopSnapRequest {
    Clear,
    Restore,
    Place(PixelRect),
    ToggleMaximize,
    Layout {
        layout: DesktopSnapLayout,
        root_x: i16,
        root_y: i16,
    },
}

impl DesktopSnapRequest {
    pub fn from_words(words: [u32; 5]) -> Result<Self, &'static str> {
        match words[0] {
            LAYOUT if words[4] == 0 => Ok(Self::Layout {
                layout: DesktopSnapLayout::from_word(words[1])?,
                root_x: i16::try_from(words[2] as i32)
                    .map_err(|_| "invalid layout output point")?,
                root_y: i16::try_from(words[3] as i32)
                    .map_err(|_| "invalid layout output point")?,
            }),
            CLEAR | TOGGLE_MAXIMIZE | RESTORE if words[1..].iter().all(|word| *word == 0) => {
                Ok(match words[0] {
                    CLEAR => Self::Clear,
                    RESTORE => Self::Restore,
                    _ => Self::ToggleMaximize,
                })
            }
            PLACE => {
                let frame = PixelRect::new(
                    i64::from(words[1] as i32),
                    i64::from(words[2] as i32),
                    words[3],
                    words[4],
                )
                .map_err(|_| "invalid snap rectangle")?;
                Self::Place(frame).words()?;
                Ok(Self::Place(frame))
            }
            _ => Err("invalid snap request"),
        }
    }

    pub fn words(self) -> Result<[u32; 5], &'static str> {
        match self {
            Self::Layout {
                layout,
                root_x,
                root_y,
            } => Ok([
                LAYOUT,
                layout as u32,
                root_x as i32 as u32,
                root_y as i32 as u32,
                0,
            ]),
            Self::Clear => Ok([CLEAR, 0, 0, 0, 0]),
            Self::Restore => Ok([RESTORE, 0, 0, 0, 0]),
            Self::ToggleMaximize => Ok([TOGGLE_MAXIMIZE, 0, 0, 0, 0]),
            Self::Place(frame) => {
                if frame.is_empty()
                    || i16::try_from(frame.x()).is_err()
                    || i16::try_from(frame.y()).is_err()
                    || frame.width() > u32::from(u16::MAX)
                    || frame.height() > u32::from(u16::MAX)
                {
                    return Err("snap rectangle exceeds core X11 geometry");
                }
                Ok([
                    PLACE,
                    frame.x() as i32 as u32,
                    frame.y() as i32 as u32,
                    frame.width(),
                    frame.height(),
                ])
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DesktopSnapState {
    #[default]
    Free,
    Pending(PixelRect),
    Placed(PixelRect),
}

impl DesktopSnapState {
    pub fn from_words(words: [u32; SNAP_STATE_WORDS]) -> Result<Self, &'static str> {
        if words[0] != SNAP_PROTOCOL_VERSION {
            return Err("unknown snap state version");
        }
        if words[1] == CLEAR {
            return if words[2..].iter().all(|word| *word == 0) {
                Ok(Self::Free)
            } else {
                Err("invalid free snap state")
            };
        }
        if ![PENDING, PLACED].contains(&words[1]) {
            return Err("unknown snap state");
        }
        let DesktopSnapRequest::Place(frame) =
            DesktopSnapRequest::from_words([PLACE, words[2], words[3], words[4], words[5]])?
        else {
            unreachable!()
        };
        Ok(if words[1] == PENDING {
            Self::Pending(frame)
        } else {
            Self::Placed(frame)
        })
    }

    pub fn words(self) -> [u32; SNAP_STATE_WORDS] {
        let (state, frame) = match self {
            Self::Free => return [SNAP_PROTOCOL_VERSION, CLEAR, 0, 0, 0, 0],
            Self::Pending(frame) => (PENDING, frame),
            Self::Placed(frame) => (PLACED, frame),
        };
        [
            SNAP_PROTOCOL_VERSION,
            state,
            frame.x() as i32 as u32,
            frame.y() as i32 as u32,
            frame.width(),
            frame.height(),
        ]
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DesktopSnapInteractionKind {
    Move,
    Resize,
}

#[derive(Clone, Copy, Debug)]
struct Interaction {
    client: u32,
    kind: DesktopSnapInteractionKind,
    candidate: Option<DesktopSnapTarget>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DesktopSnapTarget {
    pub frame: PixelRect,
    pub layout: Option<DesktopSnapLayout>,
}

#[derive(Default)]
pub struct DesktopSnapController {
    placements: BTreeMap<u32, DesktopSnapTarget>,
    interaction: Option<Interaction>,
}

impl DesktopSnapController {
    pub fn state(&self, client: u32) -> DesktopSnapState {
        if let Some(frame) = self
            .interaction
            .filter(|i| i.client == client)
            .and_then(|i| i.candidate)
        {
            DesktopSnapState::Pending(frame.frame)
        } else {
            self.placements
                .get(&client)
                .copied()
                .map(|target| DesktopSnapState::Placed(target.frame))
                .unwrap_or_default()
        }
    }

    pub fn begin(&mut self, client: u32, kind: DesktopSnapInteractionKind) {
        self.interaction = Some(Interaction {
            client,
            kind,
            candidate: None,
        });
    }

    /// Returns an immediate placement, or arms a move candidate for primary-button release.
    /// A resize or another client's grab refuses placement without disturbing its interaction.
    pub fn offer(
        &mut self,
        client: u32,
        frame: DesktopSnapTarget,
    ) -> Result<Option<DesktopSnapTarget>, &'static str> {
        if self.interaction.is_some() {
            self.move_interaction(client)?.candidate = Some(frame);
            Ok(None)
        } else {
            Ok(Some(frame))
        }
    }

    /// Motion may replace or withdraw a target only for the currently moving client.
    pub fn track_pointer(
        &mut self,
        client: u32,
        target: Option<DesktopSnapTarget>,
    ) -> Result<(), &'static str> {
        self.move_interaction(client)?.candidate = target;
        Ok(())
    }

    fn move_interaction(&mut self, client: u32) -> Result<&mut Interaction, &'static str> {
        self.interaction
            .as_mut()
            .filter(|interaction| {
                interaction.client == client && interaction.kind == DesktopSnapInteractionKind::Move
            })
            .ok_or("snap placement conflicts with an active interaction")
    }

    pub fn applied(&mut self, client: u32, frame: DesktopSnapTarget) {
        self.placements.insert(client, frame);
    }

    pub fn placement(&self, client: u32) -> Option<DesktopSnapTarget> {
        self.placements.get(&client).copied()
    }

    pub fn clear(&mut self, client: u32) {
        self.placements.remove(&client);
        if let Some(interaction) = self.interaction.as_mut().filter(|i| i.client == client) {
            interaction.candidate = None;
        }
    }

    pub fn finish(&mut self, commit: bool) -> Option<(u32, DesktopSnapTarget)> {
        let interaction = self.interaction.take()?;
        commit
            .then_some(interaction.candidate)
            .flatten()
            .map(|frame| (interaction.client, frame))
    }
}
