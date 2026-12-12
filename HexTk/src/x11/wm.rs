//! Module: hex_toolkit.x11.wm
//! Purpose: Supply checked core requests needed by the native window manager.
//! Created: 2026-11-27
//! Architecture: Connection-qualified peers and owned frames share the existing Rust wire
//! transport. Policy stays in desktop_wm; no Xlib, XCB or foreign toolkit is loaded.

use super::*;

const MAP_REQUEST: u8 = 20;
const CONFIGURE_REQUEST: u8 = 23;
const CHANGE_SAVE_SET: u8 = 6;
const KILL_CLIENT: u8 = 113;
const CONFIGURE_X: u16 = 1 << 0;
const CONFIGURE_Y: u16 = 1 << 1;
const CONFIGURE_WIDTH: u16 = 1 << 2;
const CONFIGURE_HEIGHT: u16 = 1 << 3;
const CONFIGURE_BORDER: u16 = 1 << 4;
const CONFIGURE_SIBLING: u16 = 1 << 5;
const CONFIGURE_STACK: u16 = 1 << 6;
const CONFIGURE_FIELDS: u16 = CONFIGURE_X
    | CONFIGURE_Y
    | CONFIGURE_WIDTH
    | CONFIGURE_HEIGHT
    | CONFIGURE_BORDER
    | CONFIGURE_SIBLING
    | CONFIGURE_STACK;
const REQUEST_PARENT: usize = 4;
const REQUEST_WINDOW: usize = 8;
const REQUEST_SIBLING: usize = 12;
const REQUEST_X: usize = 16;
const REQUEST_Y: usize = 18;
const REQUEST_WIDTH: usize = 20;
const REQUEST_HEIGHT: usize = 22;
const REQUEST_BORDER: usize = 24;
const REQUEST_MASK: usize = 26;
const GRAB_KEY: u8 = 33;
const UNGRAB_KEY: u8 = 34;
const KEY_MODE_ASYNC: u8 = 1;
const BAD_ACCESS: u8 = 10;
const CORE_MODIFIER_BITS: u16 = u8::MAX as u16;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct X11WmConfigure {
    pub x: Option<i16>,
    pub y: Option<i16>,
    pub width: Option<u16>,
    pub height: Option<u16>,
    pub border: Option<u16>,
    pub sibling: Option<u32>,
    pub stack: Option<u8>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11WmRequest {
    Map {
        parent: u32,
        window: u32,
    },
    Configure {
        parent: u32,
        window: u32,
        changes: X11WmConfigure,
    },
}

impl X11WmRequest {
    /// Only server-generated redirect events carry authority to manage a foreign resource.
    pub fn decode(event: &X11Event) -> Result<Option<Self>, X11Error> {
        if event.synthetic {
            return Ok(None);
        }
        let X11EventKind::Opaque { event_type, bytes } = &event.kind else {
            return Ok(None);
        };
        let word =
            |offset| u32::from_le_bytes(bytes[offset..offset + WORD_BYTES].try_into().unwrap());
        let short = |offset| {
            u16::from_le_bytes(bytes[offset..offset + size_of::<u16>()].try_into().unwrap())
        };
        let parent = word(REQUEST_PARENT);
        let window = word(REQUEST_WINDOW);
        match *event_type {
            MAP_REQUEST => Ok(Some(Self::Map { parent, window })),
            CONFIGURE_REQUEST => {
                let mask = short(REQUEST_MASK);
                if mask & !CONFIGURE_FIELDS != 0 {
                    return Err(X11Error::Invalid("WM configure mask"));
                }
                let changes = X11WmConfigure {
                    x: (mask & CONFIGURE_X != 0).then(|| short(REQUEST_X) as i16),
                    y: (mask & CONFIGURE_Y != 0).then(|| short(REQUEST_Y) as i16),
                    width: (mask & CONFIGURE_WIDTH != 0).then(|| short(REQUEST_WIDTH)),
                    height: (mask & CONFIGURE_HEIGHT != 0).then(|| short(REQUEST_HEIGHT)),
                    border: (mask & CONFIGURE_BORDER != 0).then(|| short(REQUEST_BORDER)),
                    sibling: (mask & CONFIGURE_SIBLING != 0).then(|| word(REQUEST_SIBLING)),
                    stack: (mask & CONFIGURE_STACK != 0).then_some(bytes[1]),
                };
                Ok(Some(Self::Configure {
                    parent,
                    window,
                    changes,
                }))
            }
            _ => Ok(None),
        }
    }
}

impl X11Connection {
    /// Acquire one exact passive key on this connection's selected root. A conflict returns
    /// false without replacing another client's grant; AnyKey/AnyModifier are never admitted.
    pub fn wm_grab_key(
        &mut self,
        root: X11PeerWindow,
        key: drag_grab::X11DragKey,
    ) -> Result<bool, X11Error> {
        self.check_wm_key(root, key)?;
        let mut bytes = request(GRAB_KEY, 0, WORD_BYTES * 4);
        put_u32(&mut bytes, root.id());
        put_u16(&mut bytes, key.modifiers);
        bytes.extend([key.keycode, KEY_MODE_ASYNC, KEY_MODE_ASYNC, 0, 0, 0]);
        let sent = self.send(&bytes)?;
        match self.confirm(&[sent]) {
            Ok(()) => Ok(true),
            Err(X11Error::ServerRequest(error)) if error.code == BAD_ACCESS => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Release only the exact root/key/modifier tuple. X11 limits this request to grants
    /// made by the calling connection, so a refused acquisition cannot remove its owner.
    pub fn wm_ungrab_key(
        &mut self,
        root: X11PeerWindow,
        key: drag_grab::X11DragKey,
    ) -> Result<(), X11Error> {
        self.check_wm_key(root, key)?;
        let mut bytes = request(UNGRAB_KEY, key.keycode, WORD_BYTES * 3);
        put_u32(&mut bytes, root.id());
        put_u16(&mut bytes, key.modifiers);
        put_u16(&mut bytes, 0);
        let sent = self.send(&bytes)?;
        self.confirm(&[sent])
    }

    fn check_wm_key(
        &self,
        root: X11PeerWindow,
        key: drag_grab::X11DragKey,
    ) -> Result<(), X11Error> {
        self.check_peer(root)?;
        if root.id() != self.screen().root
            || key.keycode < self.setup.minimum_keycode
            || key.keycode > self.setup.maximum_keycode
            || key.modifiers & !CORE_MODIFIER_BITS != 0
        {
            return Err(X11Error::Invalid("WM passive key"));
        }
        Ok(())
    }

    /// Exclusively claim redirect interest. BadAccess is returned before any clients are touched.
    pub fn claim_window_manager(&mut self) -> Result<(), X11Error> {
        let root = self.peer_window(self.screen().root)?;
        let previous = self.get_peer_event_mask(root)?.events.bits();
        let events = X11EventMask::from_bits(
            previous
                | X11EventMask::SUBSTRUCTURE.bits()
                | X11EventMask::SUBSTRUCTURE_REDIRECT.bits()
                | X11EventMask::PROPERTY_CHANGED.bits()
                | X11EventMask::STRUCTURE.bits(),
        )?;
        let sent = self.set_peer_event_mask(root, events)?;
        self.confirm(&[sent])
    }

    pub fn wm_configure(
        &mut self,
        window: X11PeerWindow,
        changes: X11WmConfigure,
    ) -> Result<X11Request, X11Error> {
        self.check_peer(window)?;
        if changes.width == Some(0)
            || changes.height == Some(0)
            || changes
                .stack
                .is_some_and(|s| u32::from(s) > X11StackMode::Opposite.wire())
        {
            return Err(X11Error::Invalid("WM configure values"));
        }
        if let Some(sibling) = changes.sibling {
            self.check_peer(self.peer_window(sibling)?)?;
        }
        let values = [
            changes.x.map(|x| x as i32 as u32),
            changes.y.map(|y| y as i32 as u32),
            changes.width.map(u32::from),
            changes.height.map(u32::from),
            changes.border.map(u32::from),
            changes.sibling,
            changes.stack.map(u32::from),
        ];
        let mut mask = 0;
        for (index, value) in values.iter().enumerate() {
            if value.is_some() {
                mask |= 1 << index;
            }
        }
        let mut bytes = request(
            OPCODE_CONFIGURE_WINDOW,
            0,
            CORE_CONFIGURE_FIXED_BYTES + values.iter().flatten().count() * WORD_BYTES,
        );
        put_u32(&mut bytes, window.id());
        put_u16(&mut bytes, mask);
        put_u16(&mut bytes, 0);
        for value in values.into_iter().flatten() {
            put_u32(&mut bytes, value);
        }
        self.send(&bytes)
    }

    /// Core save sets reparent and map surviving foreign clients when the WM connection dies.
    pub fn wm_save_set(
        &mut self,
        window: X11PeerWindow,
        insert: bool,
    ) -> Result<X11Request, X11Error> {
        self.check_peer(window)?;
        let mut bytes = request(CHANGE_SAVE_SET, u8::from(!insert), WORD_BYTES * 2);
        put_u32(&mut bytes, window.id());
        self.send(&bytes)
    }

    pub fn wm_kill_client(&mut self, window: X11PeerWindow) -> Result<X11Request, X11Error> {
        self.check_peer(window)?;
        let mut bytes = request(KILL_CLIENT, 0, WORD_BYTES * 2);
        put_u32(&mut bytes, window.id());
        self.send(&bytes)
    }
}
