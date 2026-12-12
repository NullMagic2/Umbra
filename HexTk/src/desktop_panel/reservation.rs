//! Module: hexface.desktop_panel.reservation
//! Purpose: Encode atomic native edge reservations without extending root-edge EWMH distances.
//! Created: 2026-12-06
//! Architecture: The panel publishes one typed property; the native WM alone derives workareas.
//! Legacy top reservations and standard struts remain compatibility paths for other docks/WMs.

use super::layout::PanelEdge;
use crate::geometry::PixelRect;
use std::io;

pub const RESERVATION_PROPERTY: &[u8] = b"_HEXFACE_PANEL_RESERVATION";
pub const RESERVATION_CAPABILITY: &[u8] = b"_HEXFACE_PANEL_RESERVATION_VERSION";
pub const RESERVATION_VERSION: u32 = 1;
pub const RESERVATION_WORDS: usize = 6;
const EDGE_NONE: u32 = 0;
const EDGE_LEFT: u32 = 1;
const EDGE_RIGHT: u32 = 2;
const EDGE_TOP: u32 = 3;
const EDGE_BOTTOM: u32 = 4;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PanelReservation {
    pub edge: PanelEdge,
    pub bounds: PixelRect,
}

impl PanelReservation {
    pub fn encode(value: Option<Self>) -> [u32; RESERVATION_WORDS] {
        match value {
            None => [RESERVATION_VERSION, EDGE_NONE, 0, 0, 0, 0],
            Some(Self {
                edge: PanelEdge::Floating,
                ..
            }) => Self::encode(None),
            Some(Self { edge, bounds }) => [
                RESERVATION_VERSION,
                match edge {
                    PanelEdge::Left => EDGE_LEFT,
                    PanelEdge::Right => EDGE_RIGHT,
                    PanelEdge::Top => EDGE_TOP,
                    PanelEdge::Bottom => EDGE_BOTTOM,
                    PanelEdge::Floating => unreachable!(),
                },
                bounds.x() as i32 as u32,
                bounds.y() as i32 as u32,
                bounds.width(),
                bounds.height(),
            ],
        }
    }

    /// Presence of a malformed/unsupported record suppresses legacy fallback in the WM.
    /// A valid empty record explicitly retires reservations during hide/mode transitions.
    pub fn decode(words: &[u32]) -> io::Result<Option<Self>> {
        let bad = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid panel reservation record",
            )
        };
        if words.len() != RESERVATION_WORDS || words[0] != RESERVATION_VERSION {
            return Err(bad());
        }
        if words[1] == EDGE_NONE {
            return if words[2..].iter().all(|n| *n == 0) {
                Ok(None)
            } else {
                Err(bad())
            };
        }
        let edge = match words[1] {
            EDGE_LEFT => PanelEdge::Left,
            EDGE_RIGHT => PanelEdge::Right,
            EDGE_TOP => PanelEdge::Top,
            EDGE_BOTTOM => PanelEdge::Bottom,
            _ => return Err(bad()),
        };
        let x = i64::from(words[2] as i32);
        let y = i64::from(words[3] as i32);
        if !(i64::from(i16::MIN)..=i64::from(i16::MAX)).contains(&x)
            || !(i64::from(i16::MIN)..=i64::from(i16::MAX)).contains(&y)
            || words[4] == 0
            || words[5] == 0
            || words[4] > u32::from(u16::MAX)
            || words[5] > u32::from(u16::MAX)
        {
            return Err(bad());
        }
        Ok(Some(Self {
            edge,
            bounds: PixelRect::new(x, y, words[4], words[5]).map_err(io::Error::other)?,
        }))
    }
}
