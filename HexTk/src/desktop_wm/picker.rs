//! Module: hex_toolkit.desktop_wm.picker
//! Purpose: Present the native maximize-control layout picker and own its interaction.
//! Created: 2026-11-28
//! Architecture: One bounded override-redirect panel renders native-density layout choices.
//! A checked input lease routes pointer/keyboard selection through the WM's shared snap policy.

use super::*;
use crate::desktop_snap::{DesktopSnapPickerGeometry, SNAP_PICKER_COLUMNS, SNAP_PICKER_PROPERTY};

const HOVER_DELAY: Duration = Duration::from_millis(500);
const SECONDARY_BUTTON: u8 = 3;
const EDGE_LOGICAL: i64 = 1;
const ICON_MARGIN_LOGICAL: i64 = 8;
const KEY_LEFT: u32 = 0xff51;
const KEY_UP: u32 = 0xff52;
const KEY_RIGHT: u32 = 0xff53;
const KEY_DOWN: u32 = 0xff54;
const KEY_TAB: u32 = 0xff09;
const KEY_HOME: u32 = 0xff50;
const KEY_END: u32 = 0xff57;
const KEY_RETURN: u32 = 0xff0d;
const KEY_SPACE: u32 = 0x20;
const SHIFT_MASK: u16 = 1;
const BACKGROUND: RgbaPixel = RgbaPixel::new(27, 33, 43, 255);
const CELL: RgbaPixel = RgbaPixel::new(48, 58, 73, 255);
const SELECTED: RgbaPixel = RgbaPixel::new(64, 91, 130, 255);
const ICON: RgbaPixel = RgbaPixel::new(80, 160, 250, 255);
const DISABLED: RgbaPixel = RgbaPixel::new(84, 87, 94, 255);

pub(super) struct PickerHover {
    client: u32,
    deadline: Instant,
}

pub(super) struct LayoutPicker {
    pub client: u32,
    window: X11Window,
    context: X11GraphicsContext,
    shape: DesktopSnapPickerGeometry,
    scale: ScaleFactor,
    output_point: DesktopSnapPoint,
    enabled: [bool; DesktopSnapLayout::ALL.len()],
    selected: Option<usize>,
    lease: X11DragGrabLease,
}

impl LayoutPicker {
    fn paint(&self, connection: &mut X11Connection) -> DesktopWmResult<()> {
        let bounds = self.shape.bounds;
        let mut pixels = CpuSurface::new(
            PixelDimensions::new(bounds.width(), bounds.height())?,
            BACKGROUND,
        )?;
        let edge = self.scale.snap_edge(EDGE_LOGICAL)?.max(1) as u32;
        let margin = self.scale.snap_edge(ICON_MARGIN_LOGICAL)?.max(1) as u32;
        for (index, cell) in self.shape.cells.iter().enumerate() {
            let local = rect(
                cell.x() - bounds.x(),
                cell.y() - bounds.y(),
                cell.width(),
                cell.height(),
            );
            pixels.fill_rect(
                local,
                if self.selected == Some(index) {
                    SELECTED
                } else {
                    CELL
                },
            );
            if self.selected == Some(index) {
                for line in (DesktopSnapPreviewGeometry {
                    frame: local,
                    scale: self.scale,
                })
                .strips()?
                {
                    pixels.fill_rect(line, RgbaPixel::WHITE);
                }
            }
            let inset = margin
                .min(local.width() / 4)
                .min(local.height() / 4)
                .max(edge);
            if local.width() <= inset * 2 || local.height() <= inset * 2 {
                continue;
            }
            let icon = rect(
                local.x() + i64::from(inset),
                local.y() + i64::from(inset),
                local.width() - inset * 2,
                local.height() - inset * 2,
            );
            pixels.fill_rect(icon, BACKGROUND);
            let region = DesktopSnapLayout::ALL[index].region(icon)?;
            pixels.fill_rect(region, if self.enabled[index] { ICON } else { DISABLED });
        }
        if let Some(request) = connection.upload_surface(
            self.window,
            self.context,
            &pixels,
            X11ImagePosition { x: 0, y: 0 },
        )? {
            preview::complete_request(connection, request)?;
        }
        Ok(())
    }
}

impl DesktopWindowManager {
    fn maximize_control(&self, id: u32) -> Option<PixelRect> {
        let client = self.clients.get(&id)?;
        if client.dock
            || client.desktop
            || client.fullscreen
            || !client.decorated
            || !client.mapped
            || !self.client_visible(client)
        {
            return None;
        }
        let frame = client.extents.outer(client.bounds);
        let button = client.scale.snap_edge(FRAME_BUTTON_LOGICAL).ok()?.max(1) as u32;
        if frame.width() < button * FRAME_BUTTON_COUNT as u32
            || client.extents.top <= client.extents.left
        {
            return None;
        }
        Some(rect(
            frame.right() - i64::from(button * 2),
            frame.y() + i64::from(client.extents.left),
            button,
            client.extents.top - client.extents.left,
        ))
    }

    pub(super) fn maximize_at(&self, point: DesktopSnapPoint) -> Option<u32> {
        self.order
            .iter()
            .rev()
            .find(|id| {
                self.maximize_control(**id)
                    .is_some_and(|area| point.is_inside(area))
            })
            .copied()
    }

    pub(super) fn hover_layout_picker(&mut self, point: DesktopSnapPoint) {
        if self.drag.is_some() || self.picker.is_some() {
            return;
        }
        let client = self.maximize_at(point);
        if self.picker_hover.as_ref().map(|hover| hover.client) != client {
            self.picker_hover = client.map(|client| PickerHover {
                client,
                deadline: Instant::now() + HOVER_DELAY,
            });
        }
    }

    pub(super) fn leave_picker_hover(&mut self, window: u32) {
        if self.picker_hover.as_ref().is_some_and(|hover| {
            self.clients
                .get(&hover.client)
                .is_some_and(|client| client.frame.id() == window)
        }) {
            self.picker_hover = None;
        }
    }

    pub(super) fn poll_layout_picker(&mut self) -> DesktopWmResult<()> {
        let Some(hover) = self.picker_hover.as_ref() else {
            return Ok(());
        };
        if Instant::now() < hover.deadline {
            return Ok(());
        }
        let id = hover.client;
        self.picker_hover = None;
        let pointer = self.connection.query_window_pointer(self.root)?;
        let point = DesktopSnapPoint {
            x: i64::from(pointer.root_x),
            y: i64::from(pointer.root_y),
        };
        if pointer.same_screen && self.maximize_at(point) == Some(id) {
            self.open_layout_picker(id)?;
        }
        Ok(())
    }

    pub(super) fn open_layout_picker(&mut self, id: u32) -> DesktopWmResult<()> {
        if self.drag.is_some() {
            return Ok(());
        }
        self.close_layout_picker()?;
        let Some(client) = self.clients.get(&id).filter(|client| {
            !client.dock
                && !client.desktop
                && !client.fullscreen
                && client.mapped
                && self.client_visible(client)
        }) else {
            return Ok(());
        };
        let output = self.output_for(client.bounds);
        let cursor = client.cursor;
        let frame = client.extents.outer(client.bounds);
        let anchor =
            self.maximize_control(id)
                .unwrap_or(rect(frame.x(), frame.y(), frame.width(), 1));
        let shape = DesktopSnapPickerGeometry::new(anchor, self.area_for(&output), output.scale)?;
        let output_point = DesktopSnapPoint {
            x: output.bounds.x(),
            y: output.bounds.y(),
        };
        let enabled = DesktopSnapLayout::ALL
            .map(|layout| self.layout_target(id, layout, output_point).is_ok());
        let previous = self.snapping.placement(id).and_then(|target| target.layout);
        let selected = DesktopSnapLayout::ALL
            .iter()
            .position(|layout| Some(*layout) == previous)
            .filter(|index| enabled[*index])
            .or_else(|| enabled.iter().position(|enabled| *enabled));
        let (window, _, _) = self.connection.create_output_window(
            self.root,
            geometry(shape.bounds),
            X11EventMask::DEFAULT,
            true,
        )?;
        let context = match self.connection.create_graphics_context(window) {
            Ok((context, _)) => context,
            Err(error) => {
                let _ = self.connection.destroy_window(window);
                return Err(error.into());
            }
        };
        let acquired = (|| -> DesktopWmResult<Option<X11DragGrabLease>> {
            // Borrow the owner's density-correct cursor. Owner/theme/topology changes close
            // the picker before that lease can be retired; the picker never frees it.
            self.connection
                .install_owned_window_cursor(window, cursor)?;
            self.connection.set_title(
                window,
                &X11WindowTitle::new(format!(
                    "Snap layouts — {}",
                    crate::desktop_installation::DESKTOP_SESSION_NAME
                ))?,
            )?;
            let request = self.connection.map_window(window)?;
            preview::complete_request(&mut self.connection, request)?;
            Ok(self
                .connection
                .acquire_drag_grab(window, self.root, Vec::new(), None)?
                .lease)
        })();
        let lease = match acquired {
            Ok(Some(lease)) => lease,
            other => {
                let _ = self.connection.free_graphics_context(context);
                let _ = self.connection.destroy_window(window);
                return other.map(|_| ());
            }
        };
        self.picker = Some(LayoutPicker {
            client: id,
            window,
            context,
            shape,
            scale: output.scale,
            output_point,
            enabled,
            selected,
            lease,
        });
        if let Err(error) = self.paint_layout_picker() {
            let _ = self.close_layout_picker();
            return Err(error);
        }
        Ok(())
    }

    pub(super) fn close_layout_picker(&mut self) -> DesktopWmResult<()> {
        self.picker_hover = None;
        let Some(picker) = self.picker.take() else {
            return Ok(());
        };
        // Hide before retiring input; still attempt all cleanup if one resource was invalidated.
        let hidden = self
            .connection
            .window_core_operation(picker.window, X11CoreWindowOperation::Unmap);
        let property = self.delete_root_property(SNAP_PICKER_PROPERTY);
        let released = self.connection.retire_drag_grab(picker.lease);
        let freed = self.connection.free_graphics_context(picker.context);
        let destroyed = self.connection.destroy_window(picker.window);
        hidden?;
        released?;
        freed?;
        destroyed?;
        property?;
        Ok(())
    }

    fn paint_layout_picker(&mut self) -> DesktopWmResult<()> {
        let Some(picker) = &self.picker else {
            return Ok(());
        };
        picker.paint(&mut self.connection)?;
        self.connection
            .stack_window(picker.window, None, X11StackMode::Above)?;
        let mut value = vec![SNAP_PROTOCOL_VERSION, picker.client, picker.window.id()];
        value.extend(rectangle_words(picker.shape.bounds));
        value.extend([
            picker.scale.numerator(),
            picker.scale.denominator(),
            picker.selected.map_or(0, |index| index as u32 + 1),
            picker
                .enabled
                .iter()
                .enumerate()
                .fold(0, |mask, (index, enabled)| {
                    mask | if *enabled { 1 << index } else { 0 }
                }),
        ]);
        self.root_words(SNAP_PICKER_PROPERTY, b"CARDINAL", value)
    }

    fn select_picker_cell(&mut self, selection: Option<usize>) -> DesktopWmResult<()> {
        if let Some(picker) = self.picker.as_mut() {
            let selection = selection.filter(|index| picker.enabled[*index]);
            if selection != picker.selected {
                picker.selected = selection;
                self.paint_layout_picker()?;
            }
        }
        Ok(())
    }

    fn apply_picker_cell(&mut self, index: Option<usize>) -> DesktopWmResult<()> {
        let Some(picker) = &self.picker else {
            return Ok(());
        };
        if index.is_some_and(|index| !picker.enabled[index]) {
            return Ok(());
        }
        let choice = index.filter(|index| picker.enabled[*index]).map(|index| {
            (
                picker.client,
                DesktopSnapLayout::ALL[index],
                picker.output_point,
            )
        });
        self.close_layout_picker()?;
        if let Some((id, layout, point)) = choice {
            let target = self.layout_target(id, layout, point)?;
            self.apply_snap(id, target)?;
            self.activate(id, 0)?;
        }
        Ok(())
    }

    pub(super) fn picker_input(&mut self, input: X11InputEvent) -> DesktopWmResult<bool> {
        let Some(picker) = &self.picker else {
            return Ok(false);
        };
        if !input.same_screen || input.root != self.root.id() {
            self.close_layout_picker()?;
            return Ok(true);
        }
        let point = DesktopSnapPoint {
            x: i64::from(input.root_x),
            y: i64::from(input.root_y),
        };
        if input.kind == X11InputKind::Motion {
            self.select_picker_cell(picker.shape.hit(point))?;
        } else if input.kind == X11InputKind::ButtonRelease && input.detail == PRIMARY_BUTTON {
            let hit = picker.shape.hit(point);
            if hit.is_none() && self.maximize_at(point) == Some(picker.client) {
                let id = picker.client;
                self.close_layout_picker()?;
                self.request_snap(id, DesktopSnapRequest::ToggleMaximize)?;
                self.activate(id, input.time_ms)?;
            } else {
                self.apply_picker_cell(hit)?;
            }
        } else if input.kind == X11InputKind::KeyPress {
            let symbol = self
                .connection
                .keyboard_mapping()?
                .lookup_column(input.detail, 0)?
                .unwrap_or(0);
            if symbol == KEYSYM_ESCAPE {
                self.close_layout_picker()?;
            } else if symbol == KEY_RETURN || symbol == KEY_SPACE {
                if picker.selected.is_some() {
                    self.apply_picker_cell(picker.selected)?;
                }
            } else {
                let step = match symbol {
                    KEY_LEFT => Some(-1),
                    KEY_RIGHT => Some(1),
                    KEY_UP => Some(-(SNAP_PICKER_COLUMNS as i32)),
                    KEY_DOWN => Some(SNAP_PICKER_COLUMNS as i32),
                    KEY_TAB => Some(if input.state & SHIFT_MASK != 0 { -1 } else { 1 }),
                    _ => None,
                };
                let next = if symbol == KEY_HOME {
                    picker.enabled.iter().position(|enabled| *enabled)
                } else if symbol == KEY_END {
                    picker.enabled.iter().rposition(|enabled| *enabled)
                } else if let Some(step) = step {
                    let mut index = picker.selected.unwrap_or(0) as i32;
                    let mut found = None;
                    for _ in 0..DesktopSnapLayout::ALL.len() {
                        index = (index + step).rem_euclid(DesktopSnapLayout::ALL.len() as i32);
                        if picker.enabled[index as usize] {
                            found = Some(index as usize);
                            break;
                        }
                    }
                    found
                } else {
                    picker.selected
                };
                self.select_picker_cell(next)?;
            }
        }
        Ok(true)
    }

    pub(super) fn picker_secondary_press(&mut self, input: X11InputEvent) -> DesktopWmResult<bool> {
        if input.kind == X11InputKind::ButtonPress && input.detail == SECONDARY_BUTTON {
            let point = DesktopSnapPoint {
                x: i64::from(input.root_x),
                y: i64::from(input.root_y),
            };
            if let Some(id) = self.maximize_at(point) {
                self.open_layout_picker(id)?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(super) fn picker_expose(&mut self, window: u32) -> DesktopWmResult<bool> {
        let matches = self
            .picker
            .as_ref()
            .is_some_and(|picker| picker.window.id() == window);
        if matches {
            if let Err(error) = self.paint_layout_picker() {
                let _ = self.close_layout_picker();
                return Err(error);
            }
        }
        Ok(matches)
    }

    pub(super) fn raise_layout_picker(&mut self) -> DesktopWmResult<()> {
        if let Some(picker) = &self.picker {
            self.connection
                .stack_window(picker.window, None, X11StackMode::Above)?;
        }
        Ok(())
    }
}
