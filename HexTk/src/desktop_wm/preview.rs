//! Module: hex_toolkit.desktop_wm.preview
//! Purpose: Render the pending snap frame without a compositor or full-window backing.
//! Created: 2026-11-28
//! Architecture: A few override-redirect strips form a hollow native-density outline. The WM
//! retains its input grab while they are visible and destroys them before releasing the grab.

use super::{DesktopWmResult, geometry};
use crate::desktop_snap::DesktopSnapPreviewGeometry;
use crate::geometry::PixelDimensions;
use crate::surface::{CpuSurface, RgbaPixel};
use crate::x11::*;

const EDGE_LOGICAL: i64 = 1;
const EXPOSE_EVENTS: u32 = 1 << 15;
const EDGE_COLOR: RgbaPixel = RgbaPixel::new(235, 242, 255, u8::MAX);
const FILL_COLOR: RgbaPixel = RgbaPixel::new(45, 133, 245, u8::MAX);

pub(super) fn complete_request(
    connection: &mut X11Connection,
    request: X11Request,
) -> DesktopWmResult<()> {
    if let Some(error) = connection
        .synchronize()?
        .errors
        .into_iter()
        .find(|error| error.is_for(request))
    {
        return Err(X11Error::ServerRequest(error).into());
    }
    Ok(())
}

struct Strip {
    window: X11Window,
    context: X11GraphicsContext,
    pixels: CpuSurface,
}

pub(super) struct SnapPreview {
    pub client: u32,
    pub geometry: DesktopSnapPreviewGeometry,
    strips: Vec<Strip>,
}

impl SnapPreview {
    pub fn create(
        connection: &mut X11Connection,
        root: X11PeerWindow,
        client: u32,
        shape: DesktopSnapPreviewGeometry,
    ) -> DesktopWmResult<Self> {
        let mut preview = Self {
            client,
            geometry: shape,
            strips: Vec::new(),
        };
        let result = (|| -> DesktopWmResult<()> {
            let edge = shape.scale.snap_edge(EDGE_LOGICAL)?.max(1);
            for bounds in shape.strips()? {
                let mut pixels = CpuSurface::new(
                    PixelDimensions::new(bounds.width(), bounds.height())?,
                    FILL_COLOR,
                )?;
                for y in 0..bounds.height() {
                    for x in 0..bounds.width() {
                        let root_x = bounds.x() + i64::from(x);
                        let root_y = bounds.y() + i64::from(y);
                        let distance = (root_x - shape.frame.x())
                            .min(shape.frame.right() - 1 - root_x)
                            .min(root_y - shape.frame.y())
                            .min(shape.frame.bottom() - 1 - root_y);
                        if distance < edge {
                            pixels.set_pixel(x, y, EDGE_COLOR)?;
                        }
                    }
                }
                let (window, _, _) = connection.create_output_window(
                    root,
                    geometry(bounds),
                    X11EventMask::from_bits(EXPOSE_EVENTS)?,
                    true,
                )?;
                let context = match connection.create_graphics_context(window) {
                    Ok((context, _)) => context,
                    Err(error) => {
                        let _ = connection.destroy_window(window);
                        return Err(error.into());
                    }
                };
                preview.strips.push(Strip {
                    window,
                    context,
                    pixels,
                });
                let request = connection.map_window(window)?;
                complete_request(connection, request)?;
                preview.repaint(connection, window.id())?;
            }
            preview.raise(connection)?;
            connection.synchronize()?;
            Ok(())
        })();
        if let Err(error) = result {
            let _ = preview.destroy(connection);
            return Err(error);
        }
        Ok(preview)
    }

    pub fn windows(&self) -> impl Iterator<Item = u32> + '_ {
        self.strips.iter().map(|strip| strip.window.id())
    }

    pub fn contains(&self, window: u32) -> bool {
        self.windows().any(|id| id == window)
    }

    pub fn raise(&self, connection: &mut X11Connection) -> DesktopWmResult<()> {
        for strip in &self.strips {
            connection.stack_window(strip.window, None, X11StackMode::Above)?;
        }
        Ok(())
    }

    pub fn repaint(&self, connection: &mut X11Connection, window: u32) -> DesktopWmResult<()> {
        if let Some(strip) = self.strips.iter().find(|strip| strip.window.id() == window) {
            if let Some(request) = connection.upload_surface(
                strip.window,
                strip.context,
                &strip.pixels,
                X11ImagePosition { x: 0, y: 0 },
            )? {
                complete_request(connection, request)?;
            }
        }
        Ok(())
    }

    pub fn destroy(self, connection: &mut X11Connection) -> DesktopWmResult<()> {
        let mut first_error = None;
        for strip in self.strips {
            for result in [
                connection.free_graphics_context(strip.context).map(|_| ()),
                connection.destroy_window(strip.window).map(|_| ()),
            ] {
                if let Err(error) = result {
                    first_error.get_or_insert(error);
                }
            }
        }
        match first_error {
            Some(error) => Err(error.into()),
            None => Ok(()),
        }
    }
}
