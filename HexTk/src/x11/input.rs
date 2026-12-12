//! Module: hex_toolkit.x11.input
//! Purpose: Own native XI2 discovery, classes, properties and pointer operations.
//! Created: 2026-10-28
//! Architecture: The serialized connection negotiates XI2 once and queries real devices and
//! ClientPointer. Raw names, IDs and values are native observations, not GdkDevice
//! classifications (see gdk_device) or automatic subscriptions. Pointer queries/warps keep
//! native coordinates; device grabs keep only the core channel they supersede.
//! XIWarpPointer layout derives from X.Org XI2proto.h (Red Hat contributors, MIT/X11); wire layouts
//! follow the X.Org XI2 protocol (XI2proto.txt). No native header or implementation is bundled.

use super::{
    Cursor, WORD_BYTES, X11Connection, X11Error, X11Request, padding, put_u16, put_u32, request,
};
use crate::identity::OwnerId;
use std::sync::Arc;

const INPUT_EXTENSION: &[u8] = b"XInputExtension";
const INPUT_QUERY_VERSION: u8 = 47;
const INPUT_QUERY_DEVICE: u8 = 48;
const INPUT_GET_CLIENT_POINTER: u8 = 45;
const INPUT_REQUEST_BYTES: usize = WORD_BYTES * 2;
const INPUT_OFFERED_VERSION: (u16, u16) = (2, 2);
const INPUT_ALL_DEVICES: u16 = 0;
const INPUT_FIRST_DEVICE: u16 = 2;
const INPUT_DEVICE_HEADER_BYTES: usize = 12;
const INPUT_CLASS_HEADER_BYTES: usize = 8;
const INPUT_KEY_CLASS: u16 = 0;
const INPUT_BUTTON_CLASS: u16 = 1;
const INPUT_VALUATOR_CLASS: u16 = 2;
const INPUT_SCROLL_CLASS: u16 = 3;
const INPUT_TOUCH_CLASS: u16 = 8;
const INPUT_VALUATOR_BYTES: usize = 44;
const INPUT_SCROLL_BYTES: usize = 24;
const INPUT_MASK_WORD_BITS: usize = u32::BITS as usize;
const INPUT_FIXED_DENOMINATOR: f64 = 4_294_967_296.0;
const INPUT_REPLY_DATA: usize = 8;
const INPUT_REPLY_DETAIL: usize = 1;
const INPUT_MASTER_POINTER: u16 = 1;
const INPUT_MASTER_KEYBOARD: u16 = 2;
const INPUT_SLAVE_POINTER: u16 = 3;
const INPUT_SLAVE_KEYBOARD: u16 = 4;
const INPUT_FLOATING_SLAVE: u16 = 5;
const INPUT_MODE_ABSOLUTE: u8 = 1;
const INPUT_TOUCH_DIRECT: u8 = 1;
const INPUT_TOUCH_DEPENDENT: u8 = 2;
const INPUT_SCROLL_VERTICAL: u16 = 1;
const INPUT_SCROLL_HORIZONTAL: u16 = 2;
const INPUT_SCROLL_MINOR: u16 = 1;
const INPUT_TOUCH_MINOR: u16 = 2;
const INPUT_GET_PROPERTY: u8 = 59;
const INPUT_GET_PROPERTY_BYTES: usize = WORD_BYTES * 6;
const INPUT_INTEGER_ATOM: u32 = 19;
const INPUT_TAPPING_WORDS: u32 = 1;
const INPUT_PRODUCT_WORDS: u32 = 2;
const INPUT_QUERY_POINTER: u8 = 40;
const INPUT_WARP_POINTER: u8 = 41;
const INPUT_WARP_POINTER_BYTES: usize = WORD_BYTES * 9;
const INPUT_QUERY_POINTER_BYTES: usize = WORD_BYTES * 3;
const INPUT_GRAB_DEVICE: u8 = 51;
const INPUT_UNGRAB_DEVICE: u8 = 52;
const INPUT_GRAB_DEVICE_BYTES: usize = WORD_BYTES * 6;
const INPUT_UNGRAB_DEVICE_BYTES: usize = WORD_BYTES * 3;
const INPUT_GRAB_MASK_WORDS: u16 = 1;
const INPUT_GRAB_ASYNCHRONOUS: u8 = 1;
const INPUT_GRAB_EVENTS: u32 = 0x01ff_fffe;
const INPUT_TOUCH_EVENTS: u32 = 0x01fc_0000;
const INPUT_POINTER_REPLY_EXTRA: usize = WORD_BYTES * 6;
const INPUT_COORDINATE_DENOMINATOR: f64 = 65_536.0;
pub const X11_INPUT_TAPPING_PROPERTY: &str = "libinput Tapping Enabled";
pub const X11_INPUT_PRODUCT_PROPERTY: &str = "Device Product ID";
pub const X11_INPUT_TOOL_SERIALS_PROPERTY: &str = "Wacom Serial IDs";
pub const X11_INPUT_TOOL_TYPE_PROPERTY: &str = "Wacom Tool Type";
const INPUT_ATOM_ATOM: u32 = 4;
const INPUT_PROPERTY_FORMAT_WORDS: u8 = 32;
// GDK reads five serial words (the tool serial is word 3, its hardware ID word 4) and one atom.
const INPUT_TOOL_SERIAL_WORDS: u32 = 5;
const INPUT_TOOL_SERIAL_INDEX: usize = 3;
const INPUT_TOOL_ID_INDEX: usize = 4;
const INPUT_TOOL_TYPE_WORDS: u32 = 1;

/// A connection-qualified numeric ID, not a permanent device lifetime. Servers
/// may reuse IDs after removal; subsequent requests need a fresh observation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11InputDeviceId {
    owner: OwnerId,
    value: u16,
}

impl X11InputDeviceId {
    pub fn value(self) -> u16 {
        self.value
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11InputGrabEvents(u32);

impl X11InputGrabEvents {
    pub const KEY_PRESS: Self = Self(1 << 2);
    pub const KEY_RELEASE: Self = Self(1 << 3);
    pub const BUTTON_PRESS: Self = Self(1 << 4);
    pub const BUTTON_RELEASE: Self = Self(1 << 5);
    pub const MOTION: Self = Self(1 << 6);
    pub const ENTER: Self = Self(1 << 7);
    pub const LEAVE: Self = Self(1 << 8);
    pub const FOCUS_IN: Self = Self(1 << 9);
    pub const FOCUS_OUT: Self = Self(1 << 10);
    pub const TOUCH_BEGIN: Self = Self(1 << 18);
    pub const TOUCH_UPDATE: Self = Self(1 << 19);
    pub const TOUCH_END: Self = Self(1 << 20);

    pub const fn from_bits(bits: u32) -> Option<Self> {
        if bits & !INPUT_GRAB_EVENTS == 0 {
            Some(Self(bits))
        } else {
            None
        }
    }

    pub const fn bits(self) -> u32 {
        self.0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

#[derive(Clone, Debug)]
pub struct X11InputGrabRequest {
    pub expected: Arc<X11InputDetails>,
    pub window: super::X11Window,
    pub owner_events: bool,
    pub events: X11InputGrabEvents,
    pub time: super::X11FocusTime,
}

#[derive(Clone, Copy)]
pub(super) struct InputGrabContext {
    pub device: X11InputDeviceId,
    pub window: super::X11Window,
    pub owner_events: bool,
    pub events: X11InputGrabEvents,
    pub time: super::X11FocusTime,
    pub version: X11InputVersion,
    /// Some(true) for the ClientPointer, Some(false) for its paired keyboard.
    pub core_channel: Option<bool>,
}

/// The decoded XIGrabDevice reply; only Success is a grant.
#[derive(Clone, Copy, Debug)]
pub struct X11InputGrabObservation {
    pub device: X11InputDeviceId,
    pub window: super::X11Window,
    pub request: X11Request,
    pub status: super::X11CoreGrabStatus,
}

impl X11Connection {
    /// An error means no grant is held: a rejection of the grab request itself, or a failure
    /// before it was sent. An unknown outcome closes the connection, releasing its grabs.
    pub fn grab_input_device(
        &mut self,
        request: X11InputGrabRequest,
        image: Option<super::X11CursorImage>,
    ) -> Result<X11InputGrabObservation, X11Error> {
        let context = self.prepare_input_grab(&request)?;
        self.install_input_grab_cursor(context, image)
    }

    pub(super) fn prepare_input_grab(
        &mut self,
        request: &X11InputGrabRequest,
    ) -> Result<InputGrabContext, X11Error> {
        let original = &request.expected;
        if original.id.owner != self.owner {
            return Err(X11Error::Invalid("foreign XInput grab source"));
        }
        self.check_window(request.window)?;
        let discovery = self.query_input_devices()?;
        let current = discovery
            .devices
            .iter()
            .find(|device| device.id == original.id)
            .ok_or(X11Error::Invalid("XInput grab device no longer listed"))?;
        if !current.enabled
            || !original
                .device()
                .is_some_and(|source| source.same_description_as(current))
        {
            return Err(X11Error::Invalid("changed XInput grab source"));
        }
        if request.events.bits() & INPUT_TOUCH_EVENTS != 0
            && discovery.version.minor < INPUT_TOUCH_MINOR
        {
            return Err(X11Error::Unsupported("XI2.2 grab event mask"));
        }
        let core_channel = discovery.client_pointer.and_then(|pointer| {
            if pointer == current.id {
                Some(true)
            } else if discovery
                .devices
                .iter()
                .any(|source| source.id == pointer && source.attachment == Some(current.id))
            {
                Some(false)
            } else {
                None
            }
        });
        Ok(InputGrabContext {
            device: current.id,
            window: request.window,
            owner_events: request.owner_events,
            events: request.events,
            time: request.time,
            version: discovery.version,
            core_channel,
        })
    }

    pub(super) fn native_input_grab(
        &mut self,
        context: &InputGrabContext,
        cursor: u32,
    ) -> Result<X11InputGrabObservation, X11Error> {
        self.check_window(context.window)?;
        let mut bytes = request(
            context.version.opcode,
            INPUT_GRAB_DEVICE,
            INPUT_GRAB_DEVICE_BYTES + usize::from(INPUT_GRAB_MASK_WORDS) * WORD_BYTES,
        );
        put_u32(&mut bytes, context.window.id());
        put_u32(&mut bytes, context.time.value());
        put_u32(&mut bytes, cursor);
        put_u16(&mut bytes, context.device.value);
        bytes.extend([INPUT_GRAB_ASYNCHRONOUS; 2]);
        bytes.push(u8::from(context.owner_events));
        bytes.push(0);
        put_u16(&mut bytes, INPUT_GRAB_MASK_WORDS);
        put_u32(&mut bytes, context.events.bits());
        let request = self.send(&bytes)?;
        let status = self
            .await_reply(request, Some(u16::from(INPUT_GRAB_DEVICE)))
            .and_then(|reply| {
                if reply.header[INPUT_REPLY_DETAIL] != INPUT_GRAB_DEVICE
                    || !reply.additional.is_empty()
                {
                    return Err(X11Error::Invalid("XIGrabDevice reply"));
                }
                super::decode_core_grab_status(reply.header[INPUT_REPLY_DATA])
            });
        let status = match status {
            Ok(status) => status,
            Err(X11Error::ServerRequest(error)) if error.is_for(request) => {
                return Err(X11Error::ServerRequest(error));
            }
            Err(error) => return self.close_with(error),
        };
        if status == super::X11CoreGrabStatus::Success {
            if let Some(pointer) = context.core_channel {
                self.supersede_drag_grab(pointer);
            }
        }
        Ok(X11InputGrabObservation {
            device: context.device,
            window: context.window,
            request,
            status,
        })
    }

    /// Release the device's grab, including an implicit one. A timestamped release can be
    /// ignored by the server; Err(ServerRequest) for the returned request means rejection.
    pub fn ungrab_current_input_device(
        &mut self,
        expected: Arc<X11InputDetails>,
        time: super::X11FocusTime,
    ) -> Result<X11Request, X11Error> {
        if expected.id.owner != self.owner {
            return Err(X11Error::Invalid("foreign XInput release source"));
        }
        let version = self
            .input_negotiation
            .as_ref()
            .map(|negotiation| negotiation.version)
            .ok_or(X11Error::Invalid("missing XInput release version"))?;
        let mut bytes = request(
            version.opcode,
            INPUT_UNGRAB_DEVICE,
            INPUT_UNGRAB_DEVICE_BYTES,
        );
        put_u32(&mut bytes, time.value());
        put_u16(&mut bytes, expected.id.value);
        put_u16(&mut bytes, 0);
        let request = self.send(&bytes)?;
        self.confirm(&[request])?;
        Ok(request)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11InputDeviceUse {
    MasterPointer,
    MasterKeyboard,
    SlavePointer,
    SlaveKeyboard,
    Floating,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11InputFixed {
    pub integral: i32,
    pub fraction: u32,
}

impl X11InputFixed {
    pub fn to_f64(self) -> f64 {
        f64::from(self.integral) + f64::from(self.fraction) / INPUT_FIXED_DENOMINATOR
    }
}

/// Class sources and atom labels remain raw native metadata. No GDK atom table,
/// source-device classification or current hierarchy membership is inferred.
#[derive(Debug, Eq, PartialEq)]
pub enum X11InputClass {
    Keys {
        source: u16,
        keycodes: Vec<u32>,
    },
    Buttons {
        source: u16,
        state: Vec<u8>,
        labels: Vec<u32>,
    },
    Valuator {
        source: u16,
        number: u16,
        label: u32,
        minimum: X11InputFixed,
        maximum: X11InputFixed,
        value: X11InputFixed,
        resolution: u32,
        absolute: bool,
    },
    Scroll {
        source: u16,
        number: u16,
        horizontal: bool,
        flags: u32,
        increment: X11InputFixed,
    },
    Touch {
        source: u16,
        direct: bool,
        touches: u8,
    },
    Unknown {
        kind: u16,
        data: Vec<u8>,
    },
}

impl X11InputClass {
    // Sampled button state and valuator values are not part of a device description.
    fn same_description_as(&self, right: &Self) -> bool {
        use X11InputClass as C;
        match (self, right) {
            (
                C::Buttons {
                    source: a,
                    labels: b,
                    ..
                },
                C::Buttons {
                    source: c,
                    labels: d,
                    ..
                },
            ) => a == c && b == d,
            (
                C::Valuator {
                    source: a,
                    number: b,
                    label: c,
                    minimum: d,
                    maximum: e,
                    resolution: f,
                    absolute: g,
                    ..
                },
                C::Valuator {
                    source: h,
                    number: i,
                    label: j,
                    minimum: k,
                    maximum: l,
                    resolution: m,
                    absolute: n,
                    ..
                },
            ) => (a, b, c, d, e, f, g) == (h, i, j, k, l, m, n),
            _ => self == right,
        }
    }
}

#[derive(Debug)]
pub struct X11InputDevice {
    pub id: X11InputDeviceId,
    pub use_: X11InputDeviceUse,
    pub attachment: Option<X11InputDeviceId>,
    pub attachment_value: u16,
    pub enabled: bool,
    pub name: Vec<u8>,
    pub classes: Vec<X11InputClass>,
}

impl X11InputDevice {
    /// Compare stable descriptors: raw IDs, labels and class order (not for masters, whose
    /// classes follow slave switches). Identical metadata cannot authenticate a reused ID.
    pub fn same_description_as(&self, right: &Self) -> bool {
        let master = matches!(
            self.use_,
            X11InputDeviceUse::MasterPointer | X11InputDeviceUse::MasterKeyboard
        );
        self.id == right.id
            && self.use_ == right.use_
            && self.attachment == right.attachment
            && self.attachment_value == right.attachment_value
            && self.enabled == right.enabled
            && self.name == right.name
            && (master || self.classes.len() == right.classes.len())
            && self
                .classes
                .iter()
                .zip(&right.classes)
                .all(|(left, right)| master || left.same_description_as(right))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11InputVersion {
    pub opcode: u8,
    pub major: u16,
    pub minor: u16,
}

pub(super) struct InputNegotiation {
    version: X11InputVersion,
}

impl InputNegotiation {
    pub(super) fn version(&self) -> X11InputVersion {
        self.version
    }
}

/// One XIQueryDevice reply snapshot and a later ClientPointer reply. A missing
/// extension is Err(Unsupported); an empty device list is a valid observation.
#[derive(Debug)]
pub struct X11InputDiscovery {
    pub version: X11InputVersion,
    pub devices: Vec<X11InputDevice>,
    pub client_pointer: Option<X11InputDeviceId>,
}

impl X11Connection {
    pub fn query_input_devices(&mut self) -> Result<X11InputDiscovery, X11Error> {
        let version = match &self.input_negotiation {
            Some(negotiation) => negotiation.version,
            None => self.negotiate_input()?,
        };
        let mut bytes = request(version.opcode, INPUT_QUERY_DEVICE, INPUT_REQUEST_BYTES);
        put_u16(&mut bytes, INPUT_ALL_DEVICES);
        put_u16(&mut bytes, 0);
        let reply = self.input_reply(&bytes, INPUT_QUERY_DEVICE)?;
        let mut fields = Cursor::new(&reply.header);
        fields.skip(INPUT_REPLY_DATA)?;
        let count = usize::from(fields.u16()?);
        let devices = parse_devices(&reply.additional, count, self.owner, version)?;
        let mut bytes = request(
            version.opcode,
            INPUT_GET_CLIENT_POINTER,
            INPUT_REQUEST_BYTES,
        );
        put_u32(&mut bytes, 0);
        let reply = self.input_reply(&bytes, INPUT_GET_CLIENT_POINTER)?;
        let mut fields = Cursor::new(&reply.header);
        fields.skip(INPUT_REPLY_DATA)?;
        let set = fields.u8()?;
        fields.skip(1)?;
        let id = fields.u16()?;
        let client_pointer = match set {
            0 => None,
            1 => Some(device_id(self.owner, id)?),
            _ => return Err(X11Error::Invalid("XInput ClientPointer set flag")),
        };
        Ok(X11InputDiscovery {
            version,
            devices,
            client_pointer,
        })
    }

    fn negotiate_input(&mut self) -> Result<X11InputVersion, X11Error> {
        let (opcode, _, _) = self
            .query_extension(INPUT_EXTENSION)?
            .ok_or(X11Error::Unsupported("XInput extension"))?;
        let mut bytes = request(opcode, INPUT_QUERY_VERSION, INPUT_REQUEST_BYTES);
        put_u16(&mut bytes, INPUT_OFFERED_VERSION.0);
        put_u16(&mut bytes, INPUT_OFFERED_VERSION.1);
        let request = self.send(&bytes)?;
        let reply = self.await_reply(request, Some(u16::from(INPUT_QUERY_VERSION)))?;
        if reply.header[INPUT_REPLY_DETAIL] != INPUT_QUERY_VERSION {
            return Err(X11Error::Invalid("XIQueryVersion reply"));
        }
        let mut fields = Cursor::new(&reply.header);
        fields.skip(INPUT_REPLY_DATA)?;
        let version = X11InputVersion {
            opcode,
            major: fields.u16()?,
            minor: fields.u16()?,
        };
        if (version.major, version.minor) > INPUT_OFFERED_VERSION {
            return Err(X11Error::Invalid("XInput negotiated version"));
        }
        if version.major < INPUT_OFFERED_VERSION.0 {
            return Err(X11Error::Unsupported("XInput2 version"));
        }
        self.input_negotiation = Some(InputNegotiation { version });
        Ok(version)
    }

    fn input_reply(&mut self, bytes: &[u8], minor: u8) -> Result<super::X11Reply, X11Error> {
        let request = self.send(bytes)?;
        let reply = self.await_reply(request, Some(u16::from(minor)))?;
        if reply.header[INPUT_REPLY_DETAIL] != minor {
            return Err(X11Error::Invalid("XInput reply minor opcode"));
        }
        Ok(reply)
    }
}

fn device_id(owner: OwnerId, value: u16) -> Result<X11InputDeviceId, X11Error> {
    if value < INPUT_FIRST_DEVICE {
        return Err(X11Error::Invalid("XInput device ID"));
    }
    Ok(X11InputDeviceId { owner, value })
}

fn fixed(fields: &mut Cursor<'_>) -> Result<X11InputFixed, X11Error> {
    Ok(X11InputFixed {
        integral: fields.u32()? as i32,
        fraction: fields.u32()?,
    })
}

fn parse_devices(
    bytes: &[u8],
    count: usize,
    owner: OwnerId,
    version: X11InputVersion,
) -> Result<Vec<X11InputDevice>, X11Error> {
    let mut devices = Vec::<X11InputDevice>::new();
    let mut fields = Cursor::new(bytes);
    for _ in 0..count {
        let mut header = Cursor::new(fields.take(INPUT_DEVICE_HEADER_BYTES)?);
        let id = device_id(owner, header.u16()?)?;
        if devices.iter().any(|known| known.id == id) {
            return Err(X11Error::Invalid("duplicate XInput device"));
        }
        let use_ = match header.u16()? {
            INPUT_MASTER_POINTER => X11InputDeviceUse::MasterPointer,
            INPUT_MASTER_KEYBOARD => X11InputDeviceUse::MasterKeyboard,
            INPUT_SLAVE_POINTER => X11InputDeviceUse::SlavePointer,
            INPUT_SLAVE_KEYBOARD => X11InputDeviceUse::SlaveKeyboard,
            INPUT_FLOATING_SLAVE => X11InputDeviceUse::Floating,
            _ => return Err(X11Error::Invalid("XInput device use")),
        };
        let attachment = header.u16()?;
        let class_count = usize::from(header.u16()?);
        let name_len = usize::from(header.u16()?);
        let enabled = header.u8()? != 0;
        let name = fields.take(name_len)?.to_vec();
        fields.skip(padding(name_len))?;
        let mut classes = Vec::with_capacity(class_count);
        for _ in 0..class_count {
            let mut sizes = Cursor::new(fields.take(WORD_BYTES)?);
            let kind = sizes.u16()?;
            let length = usize::from(sizes.u16()?) * WORD_BYTES;
            if length < INPUT_CLASS_HEADER_BYTES {
                return Err(X11Error::Invalid("XInput class extent"));
            }
            let class = parse_class(kind, fields.take(length - WORD_BYTES)?, version)?;
            if classes.iter().any(|prior| duplicate_class(prior, &class)) {
                return Err(X11Error::Invalid("duplicate XInput class"));
            }
            classes.push(class);
        }
        devices.push(X11InputDevice {
            id,
            use_,
            attachment: if use_ == X11InputDeviceUse::Floating || attachment == 0 {
                None
            } else {
                Some(device_id(owner, attachment)?)
            },
            attachment_value: attachment,
            enabled,
            name,
            classes,
        });
    }
    Ok(devices)
}

fn duplicate_class(left: &X11InputClass, right: &X11InputClass) -> bool {
    use X11InputClass as C;
    match (left, right) {
        (C::Keys { .. }, C::Keys { .. })
        | (C::Buttons { .. }, C::Buttons { .. })
        | (C::Touch { .. }, C::Touch { .. }) => true,
        (C::Valuator { number: a, .. }, C::Valuator { number: b, .. })
        | (C::Scroll { number: a, .. }, C::Scroll { number: b, .. }) => a == b,
        _ => false,
    }
}

// Minor protocol revisions may append fields; the framed class extent is already consumed,
// so supported prefixes ignore the future suffix.
fn parse_class(
    kind: u16,
    bytes: &[u8],
    version: X11InputVersion,
) -> Result<X11InputClass, X11Error> {
    let mut fields = Cursor::new(bytes);
    let source = match kind {
        INPUT_KEY_CLASS | INPUT_BUTTON_CLASS | INPUT_VALUATOR_CLASS | INPUT_SCROLL_CLASS
        | INPUT_TOUCH_CLASS => fields.u16()?,
        _ => {
            return Ok(X11InputClass::Unknown {
                kind,
                data: bytes.to_vec(),
            });
        }
    };
    Ok(match kind {
        INPUT_KEY_CLASS | INPUT_BUTTON_CLASS => {
            let count = usize::from(fields.u16()?);
            let state = if kind == INPUT_BUTTON_CLASS {
                fields
                    .take(count.div_ceil(INPUT_MASK_WORD_BITS) * WORD_BYTES)?
                    .to_vec()
            } else {
                Vec::new()
            };
            let values = (0..count)
                .map(|_| fields.u32())
                .collect::<Result<Vec<_>, _>>()?;
            if kind == INPUT_KEY_CLASS {
                X11InputClass::Keys {
                    source,
                    keycodes: values,
                }
            } else {
                X11InputClass::Buttons {
                    source,
                    state,
                    labels: values,
                }
            }
        }
        INPUT_VALUATOR_CLASS => {
            if bytes.len() + WORD_BYTES < INPUT_VALUATOR_BYTES {
                return Err(X11Error::Invalid("XInput valuator extent"));
            }
            let number = fields.u16()?;
            let label = fields.u32()?;
            let minimum = fixed(&mut fields)?;
            let maximum = fixed(&mut fields)?;
            let value = fixed(&mut fields)?;
            let resolution = fields.u32()?;
            let mode = fields.u8()?;
            if mode > INPUT_MODE_ABSOLUTE {
                return Err(X11Error::Invalid("XInput valuator mode"));
            }
            X11InputClass::Valuator {
                source,
                number,
                label,
                minimum,
                maximum,
                value,
                resolution,
                absolute: mode == INPUT_MODE_ABSOLUTE,
            }
        }
        INPUT_SCROLL_CLASS => {
            if version.minor < INPUT_SCROLL_MINOR || bytes.len() + WORD_BYTES < INPUT_SCROLL_BYTES {
                return Err(X11Error::Invalid("XInput scroll extent/version"));
            }
            let number = fields.u16()?;
            let direction = fields.u16()?;
            fields.skip(2)?;
            let flags = fields.u32()?;
            let increment = fixed(&mut fields)?;
            if !matches!(direction, INPUT_SCROLL_VERTICAL | INPUT_SCROLL_HORIZONTAL) {
                return Err(X11Error::Invalid("XInput scroll direction"));
            }
            X11InputClass::Scroll {
                source,
                number,
                horizontal: direction == INPUT_SCROLL_HORIZONTAL,
                flags,
                increment,
            }
        }
        _ => {
            if version.minor < INPUT_TOUCH_MINOR {
                return Err(X11Error::Invalid("XInput touch version"));
            }
            let mode = fields.u8()?;
            let touches = fields.u8()?;
            if !matches!(mode, INPUT_TOUCH_DIRECT | INPUT_TOUCH_DEPENDENT) {
                return Err(X11Error::Invalid("XInput touch mode"));
            }
            X11InputClass::Touch {
                source,
                direct: mode == INPUT_TOUCH_DIRECT,
                touches,
            }
        }
    })
}

/// A named integer device property; value is None when the atom does not exist.
#[derive(Debug)]
pub struct X11InputProperty {
    pub name: &'static str,
    pub value: Option<super::X11PropertyReply>,
}

impl X11InputProperty {
    pub fn integer_data(&self, format: u8, units: u32) -> Option<&[u8]> {
        let value = self.value.as_ref()?;
        let data = value.data.as_ref()?;
        (value.property_type?.id == INPUT_INTEGER_ATOM
            && value.format == format
            && data.format() == format
            && data.units() == units)
            .then(|| data.encoded())
    }
}

#[derive(Debug)]
pub struct X11InputLabel {
    pub atom: u32,
    pub name: super::X11AtomName,
}

/// A fresh native inventory followed by property and label-name reads; ID equality does
/// not prove device lifetime across requests.
#[derive(Debug)]
pub struct X11InputDetails {
    pub id: X11InputDeviceId,
    pub discovery: X11InputDiscovery,
    pub device_index: usize,
    pub tapping: X11InputProperty,
    pub product: X11InputProperty,
    pub labels: Vec<X11InputLabel>,
}

impl X11InputDetails {
    pub fn device(&self) -> Option<&X11InputDevice> {
        self.discovery.devices.get(self.device_index)
    }
}

/// GDK's view of a device's Wacom tool after an XI property event naming "Wacom Serial IDs".
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct X11InputToolReport {
    /// Tool serial and hardware ID; None when the property was deleted or unreadable (GDK's
    /// device_get_tool_serial_and_id failed), zeros when it is absent or not 32-bit integers.
    pub ids: Option<(u32, u32)>,
    /// The "Wacom Tool Type" atom name when the property holds one non-zero atom.
    pub tool_type: Option<String>,
}

impl X11Connection {
    /// GDK's handle_property_change reads: None unless the property is "Wacom Serial IDs".
    pub fn query_input_tool(
        &mut self,
        id: X11InputDeviceId,
        property: u32,
        deleted: bool,
    ) -> Result<Option<X11InputToolReport>, X11Error> {
        if id.owner != self.owner {
            return Err(X11Error::Invalid("foreign XInput device ID"));
        }
        let name = super::X11AtomName::new(X11_INPUT_TOOL_SERIALS_PROPERTY.as_bytes().to_vec())?;
        let serials = self.intern_atom(&name, true)?;
        if property == 0 || serials.map(|atom| atom.id) != Some(property) {
            return Ok(None);
        }
        let mut report = X11InputToolReport::default();
        if deleted {
            return Ok(Some(report));
        }
        let version = match &self.input_negotiation {
            Some(negotiation) => negotiation.version,
            None => self.negotiate_input()?,
        };
        let read = self.read_input_words(
            id,
            version,
            X11_INPUT_TOOL_SERIALS_PROPERTY,
            INPUT_INTEGER_ATOM,
            INPUT_TOOL_SERIAL_WORDS,
        );
        report.ids = match read {
            Ok(words) => {
                let words = words.unwrap_or_default();
                let word = |index: usize| words.get(index).copied().unwrap_or(0);
                Some((word(INPUT_TOOL_SERIAL_INDEX), word(INPUT_TOOL_ID_INDEX)))
            }
            Err(X11Error::ServerRequest(_)) => None,
            Err(error) => return Err(error),
        };
        let kind = self.read_input_words(
            id,
            version,
            X11_INPUT_TOOL_TYPE_PROPERTY,
            INPUT_ATOM_ATOM,
            INPUT_TOOL_TYPE_WORDS,
        );
        let atom = match kind {
            Ok(Some(words)) if words.len() == 1 && words[0] != 0 => Some(words[0]),
            Ok(_) | Err(X11Error::ServerRequest(_)) => None,
            Err(error) => return Err(error),
        };
        if let Some(atom) = atom {
            let name = self
                .observed_atom(atom)
                .and_then(|atom| self.get_atom_name(atom));
            report.tool_type = match name {
                Ok(name) => Some(String::from_utf8_lossy(name.as_bytes()).into_owned()),
                Err(X11Error::ServerRequest(_)) => None,
                Err(error) => return Err(error),
            };
        }
        Ok(Some(report))
    }

    // XIGetProperty of 32-bit words of one type; None when the atom or property is absent or
    // has another type or format, as GDK's readers treat it.
    fn read_input_words(
        &mut self,
        device: X11InputDeviceId,
        version: X11InputVersion,
        name: &'static str,
        property_type: u32,
        words: u32,
    ) -> Result<Option<Vec<u32>>, X11Error> {
        let name = super::X11AtomName::new(name.as_bytes().to_vec())?;
        let Some(atom) = self.intern_atom(&name, true)? else {
            return Ok(None);
        };
        let mut bytes = request(version.opcode, INPUT_GET_PROPERTY, INPUT_GET_PROPERTY_BYTES);
        put_u16(&mut bytes, device.value);
        bytes.extend([0, 0]);
        for value in [atom.id, property_type, 0, words] {
            put_u32(&mut bytes, value);
        }
        let reply = self.input_reply(&bytes, INPUT_GET_PROPERTY)?;
        let mut fields = Cursor::new(&reply.header);
        fields.skip(INPUT_REPLY_DATA)?;
        let actual_type = fields.u32()?;
        let _bytes_after = fields.u32()?;
        let units = fields.u32()?;
        let format = fields.u8()?;
        if actual_type != property_type || format != INPUT_PROPERTY_FORMAT_WORDS {
            return Ok(None);
        }
        if units > words || reply.additional.len() < units as usize * WORD_BYTES {
            return Err(X11Error::Invalid("XIGetProperty word payload"));
        }
        let mut fields = Cursor::new(&reply.additional);
        (0..units)
            .map(|_| fields.u32())
            .collect::<Result<_, _>>()
            .map(Some)
    }
}

impl X11Connection {
    pub(super) fn window_menu_input_id(&self, id: X11InputDeviceId) -> Result<u32, X11Error> {
        if id.owner != self.owner {
            return Err(X11Error::Invalid("foreign window-menu input device"));
        }
        Ok(u32::from(id.value))
    }

    pub fn query_input_details(
        &mut self,
        id: X11InputDeviceId,
    ) -> Result<X11InputDetails, X11Error> {
        if id.owner != self.owner {
            return Err(X11Error::Invalid("foreign XInput device ID"));
        }
        let discovery = self.query_input_devices()?;
        let device_index = discovery
            .devices
            .iter()
            .position(|device| device.id == id)
            .ok_or(X11Error::Invalid("XInput device no longer listed"))?;
        let device = &discovery.devices[device_index];
        let keyboard = matches!(
            device.use_,
            X11InputDeviceUse::MasterKeyboard | X11InputDeviceUse::SlaveKeyboard
        );
        let master = matches!(
            device.use_,
            X11InputDeviceUse::MasterKeyboard | X11InputDeviceUse::MasterPointer
        );
        let mut atoms = Vec::new();
        for class in &device.classes {
            if let X11InputClass::Valuator { label, .. } = class {
                if *label != 0 && !atoms.contains(label) {
                    atoms.push(*label);
                }
            }
        }
        let version = discovery.version;
        let mut tapping = X11InputProperty {
            name: X11_INPUT_TAPPING_PROPERTY,
            value: None,
        };
        let mut product = X11InputProperty {
            name: X11_INPUT_PRODUCT_PROPERTY,
            value: None,
        };
        if !keyboard {
            tapping.value =
                self.read_input_property(id, version, INPUT_TAPPING_WORDS, tapping.name)?;
        }
        if !master {
            product.value =
                self.read_input_property(id, version, INPUT_PRODUCT_WORDS, product.name)?;
        }
        let mut labels = Vec::with_capacity(atoms.len());
        for atom in atoms {
            let name = self
                .observed_atom(atom)
                .and_then(|value| self.get_atom_name(value))?;
            labels.push(X11InputLabel { atom, name });
        }
        Ok(X11InputDetails {
            id,
            discovery,
            device_index,
            tapping,
            product,
            labels,
        })
    }

    fn read_input_property(
        &mut self,
        device: X11InputDeviceId,
        version: X11InputVersion,
        words: u32,
        name: &'static str,
    ) -> Result<Option<super::X11PropertyReply>, X11Error> {
        let name = super::X11AtomName::new(name.as_bytes().to_vec())?;
        let Some(atom) = self.intern_atom(&name, true)? else {
            return Ok(None);
        };
        let mut bytes = request(version.opcode, INPUT_GET_PROPERTY, INPUT_GET_PROPERTY_BYTES);
        put_u16(&mut bytes, device.value);
        bytes.extend([0, 0]);
        for value in [atom.id, INPUT_INTEGER_ATOM, 0, words] {
            put_u32(&mut bytes, value);
        }
        let request = self.send(&bytes)?;
        let reply = self.await_reply(request, Some(u16::from(INPUT_GET_PROPERTY)))?;
        self.decode_input_property(reply, request, words).map(Some)
    }

    fn decode_input_property(
        &self,
        reply: super::X11Reply,
        request: X11Request,
        maximum_words: u32,
    ) -> Result<super::X11PropertyReply, X11Error> {
        if reply.header[INPUT_REPLY_DETAIL] != INPUT_GET_PROPERTY {
            return Err(X11Error::Invalid("XIGetProperty reply"));
        }
        let mut fields = Cursor::new(&reply.header);
        fields.skip(INPUT_REPLY_DATA)?;
        let actual_type = fields.u32()?;
        let bytes_after = fields.u32()?;
        let units = fields.u32()?;
        let format = fields.u8()?;
        let absent = |property_type| super::X11PropertyReply {
            property_type,
            format,
            data: None,
            bytes_after,
            deleted: false,
            request,
        };
        if format == 0 {
            if actual_type != 0 || bytes_after != 0 || units != 0 || !reply.additional.is_empty() {
                return Err(X11Error::Invalid("absent XInput property reply"));
            }
            return Ok(absent(None));
        }
        let unit = match format {
            8 => 1,
            16 => 2,
            32 => WORD_BYTES,
            _ => return Err(X11Error::Invalid("XInput property format")),
        };
        let property_type = Some(self.observed_atom(actual_type)?);
        if actual_type != INPUT_INTEGER_ATOM {
            if units != 0 || !reply.additional.is_empty() {
                return Err(X11Error::Invalid("XInput mismatched property payload"));
            }
            return Ok(absent(property_type));
        }
        let length = units as usize * unit;
        if length > maximum_words as usize * WORD_BYTES
            || length + padding(length) != reply.additional.len()
        {
            return Err(X11Error::Invalid("XInput property extent"));
        }
        let mut bytes = reply.additional;
        bytes.truncate(length);
        Ok(super::X11PropertyReply {
            data: Some(super::X11PropertyData {
                format,
                units,
                bytes,
            }),
            ..absent(property_type)
        })
    }
}

/// Signed16.16 native coordinate. Physical root/window units and the original
/// bits remain intact; GDK logical scaling needs the actual owning window.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11InputCoordinate {
    pub raw: i32,
}

impl X11InputCoordinate {
    pub fn to_f64(self) -> f64 {
        f64::from(self.raw) / INPUT_COORDINATE_DENOMINATOR
    }

    pub const fn from_raw(raw: i32) -> Self {
        Self { raw }
    }

    /// Convert to signed 16.16 units, truncating fractional raw units. Nonfinite
    /// or out-of-range values refuse instead of saturating a protocol coordinate.
    pub fn from_f64(value: f64) -> Result<Self, X11Error> {
        let scaled = (value * INPUT_COORDINATE_DENOMINATOR).trunc();
        if !scaled.is_finite() || scaled < f64::from(i32::MIN) || scaled > f64::from(i32::MAX) {
            return Err(X11Error::Invalid("XInput fixed-point coordinate"));
        }
        Ok(Self { raw: scaled as i32 })
    }
}

impl X11Connection {
    /// One XIWarpPointer, confirmed processed without a server error; the final
    /// pointer position is not known. The expected description must still match.
    pub fn warp_input_pointer(
        &mut self,
        device: X11InputDeviceId,
        destination: super::X11PeerWindow,
        position: [X11InputCoordinate; 2],
        expected: Option<Arc<X11InputDetails>>,
    ) -> Result<(), X11Error> {
        if device.owner != self.owner {
            return Err(X11Error::Invalid("foreign XInput warp device"));
        }
        self.check_peer(destination)?;
        let discovery = self.query_input_devices()?;
        let current = discovery
            .devices
            .iter()
            .find(|candidate| candidate.id == device)
            .ok_or(X11Error::Invalid("XInput warp device no longer listed"))?;
        if let Some(expected) = expected {
            if !expected
                .device()
                .is_some_and(|original| original.same_description_as(current))
            {
                return Err(X11Error::Invalid("changed XInput warp source description"));
            }
        }
        let mut bytes = request(
            discovery.version.opcode,
            INPUT_WARP_POINTER,
            INPUT_WARP_POINTER_BYTES,
        );
        put_u32(&mut bytes, 0);
        put_u32(&mut bytes, destination.id());
        for value in [0, 0, 0] {
            put_u32(&mut bytes, value);
        }
        put_u32(&mut bytes, position[0].raw as u32);
        put_u32(&mut bytes, position[1].raw as u32);
        put_u16(&mut bytes, device.value);
        put_u16(&mut bytes, 0);
        let request = self.send(&bytes)?;
        self.confirm(&[request])
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11InputModifierState {
    pub base: u32,
    pub latched: u32,
    pub locked: u32,
    pub effective: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11InputGroupState {
    pub base: u8,
    pub latched: u8,
    pub locked: u8,
    pub effective: u8,
}

/// One XIQueryPointer reply; button bits keep native numbering (bit0 is not button1).
/// Modifier and group are kept apart from GDK's reduced mask.
#[derive(Debug)]
pub struct X11InputPointer {
    pub root: super::X11PeerWindow,
    pub child: Option<super::X11PeerWindow>,
    pub root_x: X11InputCoordinate,
    pub root_y: X11InputCoordinate,
    pub window_x: X11InputCoordinate,
    pub window_y: X11InputCoordinate,
    pub same_screen: bool,
    pub buttons: Vec<u8>,
    pub modifiers: X11InputModifierState,
    pub group: X11InputGroupState,
}

impl X11Connection {
    /// The device must be listed in a fresh inventory; ID reuse is not detected.
    pub fn query_input_pointer(
        &mut self,
        device: X11InputDeviceId,
        window: super::X11PeerWindow,
    ) -> Result<X11InputPointer, X11Error> {
        if device.owner != self.owner {
            return Err(X11Error::Invalid("foreign XInput device"));
        }
        self.check_peer(window)?;
        let discovery = self.query_input_devices()?;
        if !discovery.devices.iter().any(|known| known.id == device) {
            return Err(X11Error::Invalid("XInput device no longer listed"));
        }
        let mut bytes = request(
            discovery.version.opcode,
            INPUT_QUERY_POINTER,
            INPUT_QUERY_POINTER_BYTES,
        );
        put_u32(&mut bytes, window.id());
        put_u16(&mut bytes, device.value);
        put_u16(&mut bytes, 0);
        let reply = self.input_reply(&bytes, INPUT_QUERY_POINTER)?;
        if reply.additional.len() < INPUT_POINTER_REPLY_EXTRA {
            return Err(X11Error::Invalid("XIQueryPointer reply"));
        }
        let mut fields = Cursor::new(&reply.header);
        fields.skip(INPUT_REPLY_DATA)?;
        let root = self.peer_window(fields.u32()?)?;
        let child = fields.u32()?;
        let mut coordinate = || -> Result<X11InputCoordinate, X11Error> {
            Ok(X11InputCoordinate::from_raw(fields.u32()? as i32))
        };
        let [root_x, root_y, window_x, window_y] =
            [coordinate()?, coordinate()?, coordinate()?, coordinate()?];
        let mut fields = Cursor::new(&reply.additional);
        let same_screen = fields.u8()?;
        fields.skip(1)?;
        let button_bytes = usize::from(fields.u16()?) * WORD_BYTES;
        if same_screen > 1 || reply.additional.len() != INPUT_POINTER_REPLY_EXTRA + button_bytes {
            return Err(X11Error::Invalid("XIQueryPointer extent"));
        }
        let modifiers = X11InputModifierState {
            base: fields.u32()?,
            latched: fields.u32()?,
            locked: fields.u32()?,
            effective: fields.u32()?,
        };
        let group = X11InputGroupState {
            base: fields.u8()?,
            latched: fields.u8()?,
            locked: fields.u8()?,
            effective: fields.u8()?,
        };
        Ok(X11InputPointer {
            root,
            child: if child == 0 {
                None
            } else {
                Some(self.peer_window(child)?)
            },
            root_x,
            root_y,
            window_x,
            window_y,
            same_screen: same_screen != 0,
            buttons: fields.take(button_bytes)?.to_vec(),
            modifiers,
            group,
        })
    }
}

const INPUT_SELECT_EVENTS: u8 = 46;
const INPUT_SELECT_EVENTS_BYTES: usize = WORD_BYTES * 3;
const INPUT_EVENT_MASK_WORDS: u16 = 1;

/// One XISelectEvents entry: a device ID (0 all devices, 1 all masters) and its event bits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11InputEventMask {
    pub device: u16,
    pub events: u32,
}

impl X11Connection {
    /// XISelectEvents on a window, confirmed by a barrier; returns the XInput major opcode
    /// that identifies this extension's generic events. A zero mask deselects the device.
    pub fn select_input_events(
        &mut self,
        window: super::X11PeerWindow,
        masks: &[X11InputEventMask],
    ) -> Result<u8, X11Error> {
        self.check_peer(window)?;
        let version = match &self.input_negotiation {
            Some(negotiation) => negotiation.version,
            None => self.negotiate_input()?,
        };
        // Touch events exist from XInput 2.2; older servers would refuse the selection.
        let touch = if version.minor < INPUT_TOUCH_MINOR {
            INPUT_TOUCH_EVENTS
        } else {
            0
        };
        let count = u16::try_from(masks.len()).map_err(|_| X11Error::Invalid("XI2 masks"))?;
        let length = INPUT_SELECT_EVENTS_BYTES + masks.len() * WORD_BYTES * 2;
        let mut bytes = request(version.opcode, INPUT_SELECT_EVENTS, length);
        put_u32(&mut bytes, window.id());
        put_u16(&mut bytes, count);
        put_u16(&mut bytes, 0);
        for mask in masks {
            put_u16(&mut bytes, mask.device);
            put_u16(&mut bytes, INPUT_EVENT_MASK_WORDS);
            put_u32(&mut bytes, mask.events & !touch);
        }
        let token = self.send(&bytes)?;
        self.confirm(&[token])?;
        Ok(version.opcode)
    }
}
