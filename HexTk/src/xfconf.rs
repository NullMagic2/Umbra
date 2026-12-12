//! Module: hex_toolkit::xfconf
//! Purpose: Access typed Xfconf channels, locks, resets, defaults and live changes in Rust.
//! Created: 2026-12-06
//! Architecture: A caller-owned blocking D-Bus connection pins one service generation. Explicit
//! polling re-reads signalled properties before committing validated cache state; UI callers use
//! workers. Persistence and system defaults remain owned by xfconfd, without GLib bindings.

use crate::desktop_bus::{
    BusMessage, BusMessageKind, BusValue, DesktopBusConnection, DesktopBusError,
};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

pub const XFCONF_SERVICE: &str = "org.xfce.Xfconf";
pub const XFCONF_PATH: &str = "/org/xfce/Xfconf";
pub const MAX_XFCONF_PROPERTIES: usize = 4096;
pub const MAX_XFCONF_VALUE_NODES: usize = 4096;
pub const MAX_XFCONF_VALUE_BYTES: usize = 64 * 1024;
const MAX_VALUE_DEPTH: usize = 8;
const MAX_CHANNEL_BYTES: usize = 255;
const MAX_PROPERTY_BYTES: usize = 1024;
const MAX_POLL_MESSAGES: usize = 64;
const BUS: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";
const MISSING_PROPERTY: &str = "org.xfce.Xfconf.Error.PropertyNotFound";
const MISSING_CHANNEL: &str = "org.xfce.Xfconf.Error.ChannelNotFound";
const NAME_HAS_NO_OWNER: &str = "org.freedesktop.DBus.Error.NameHasNoOwner";

#[derive(Clone, Debug, PartialEq)]
pub enum XfconfValue {
    Byte(u8),
    Bool(bool),
    I16(i16),
    U16(u16),
    I32(i32),
    U32(u32),
    I64(i64),
    U64(u64),
    Double(f64),
    String(String),
    Array(Vec<Self>),
}

impl XfconfValue {
    pub fn to_bus(&self) -> Result<BusValue, XfconfError> {
        self.validate()?;
        Ok(self.encode())
    }

    fn encode(&self) -> BusValue {
        match self {
            Self::Byte(v) => BusValue::Byte(*v),
            Self::Bool(v) => BusValue::Bool(*v),
            Self::I16(v) => BusValue::I16(*v),
            Self::U16(v) => BusValue::U16(*v),
            Self::I32(v) => BusValue::I32(*v),
            Self::U32(v) => BusValue::U32(*v),
            Self::I64(v) => BusValue::I64(*v),
            Self::U64(v) => BusValue::U64(*v),
            Self::Double(v) => BusValue::Double(*v),
            Self::String(v) => BusValue::String(v.clone()),
            Self::Array(values) => BusValue::Array {
                element_signature: "v".into(),
                values: values
                    .iter()
                    .map(|v| BusValue::Variant(Box::new(v.encode())))
                    .collect(),
            },
        }
    }

    pub fn validate(&self) -> Result<(), XfconfError> {
        fn visit(
            value: &XfconfValue,
            depth: usize,
            nodes: &mut usize,
            bytes: &mut usize,
        ) -> Result<(), XfconfError> {
            *nodes += 1;
            *bytes += size_of::<u64>();
            if depth > MAX_VALUE_DEPTH || *nodes > MAX_XFCONF_VALUE_NODES {
                return Err(XfconfError::Invalid("value depth or node budget"));
            }
            match value {
                XfconfValue::Double(v) if !v.is_finite() => {
                    return Err(XfconfError::Invalid("nonfinite number"));
                }
                XfconfValue::String(v) => {
                    if v.contains('\0') {
                        return Err(XfconfError::Invalid("NUL in string"));
                    }
                    *bytes = bytes
                        .checked_add(v.len())
                        .ok_or(XfconfError::Invalid("value size overflow"))?;
                }
                XfconfValue::Array(values) => {
                    if values.len() > MAX_XFCONF_VALUE_NODES {
                        return Err(XfconfError::Invalid("array size"));
                    }
                    for v in values {
                        visit(v, depth + 1, nodes, bytes)?;
                    }
                }
                _ => (),
            }
            if *bytes > MAX_XFCONF_VALUE_BYTES {
                return Err(XfconfError::Invalid("value byte budget"));
            }
            Ok(())
        }
        visit(self, 0, &mut 0, &mut 0)
    }

    fn same_type(&self, other: &Self) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other)
    }
}

impl TryFrom<BusValue> for XfconfValue {
    type Error = XfconfError;

    fn try_from(value: BusValue) -> Result<Self, Self::Error> {
        fn decode(
            value: BusValue,
            depth: usize,
            nodes: &mut usize,
        ) -> Result<XfconfValue, XfconfError> {
            *nodes += 1;
            if depth > MAX_VALUE_DEPTH || *nodes > MAX_XFCONF_VALUE_NODES {
                return Err(XfconfError::Invalid("value depth or node budget"));
            }
            Ok(match value {
                BusValue::Byte(v) => XfconfValue::Byte(v),
                BusValue::Bool(v) => XfconfValue::Bool(v),
                BusValue::I16(v) => XfconfValue::I16(v),
                BusValue::U16(v) => XfconfValue::U16(v),
                BusValue::I32(v) => XfconfValue::I32(v),
                BusValue::U32(v) => XfconfValue::U32(v),
                BusValue::I64(v) => XfconfValue::I64(v),
                BusValue::U64(v) => XfconfValue::U64(v),
                BusValue::Double(v) => XfconfValue::Double(v),
                BusValue::String(v) => XfconfValue::String(v),
                BusValue::Array {
                    element_signature,
                    values,
                } if element_signature == "v" => {
                    if values.len() > MAX_XFCONF_VALUE_NODES {
                        return Err(XfconfError::Invalid("array size"));
                    }
                    let mut decoded = Vec::with_capacity(values.len());
                    for value in values {
                        let BusValue::Variant(value) = value else {
                            return Err(XfconfError::Invalid("array variant"));
                        };
                        decoded.push(decode(*value, depth + 1, nodes)?);
                    }
                    XfconfValue::Array(decoded)
                }
                _ => return Err(XfconfError::Invalid("unsupported Xfconf value")),
            })
        }
        let value = decode(value, 0, &mut 0)?;
        value.validate()?;
        Ok(value)
    }
}

#[derive(Debug)]
pub enum XfconfError {
    Bus(DesktopBusError),
    Invalid(&'static str),
    Locked(String),
    TypeMismatch(String),
    OwnerChanged,
    Remote {
        name: Option<String>,
        body: Vec<BusValue>,
    },
}

impl std::fmt::Display for XfconfError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bus(error) => write!(f, "Xfconf transport: {error}"),
            Self::Invalid(message) => write!(f, "invalid Xfconf data: {message}"),
            Self::Locked(property) => write!(f, "Xfconf property is locked: {property}"),
            Self::TypeMismatch(property) => write!(f, "Xfconf binding type mismatch: {property}"),
            Self::OwnerChanged => f.write_str("Xfconf owner changed; reconnect before continuing"),
            Self::Remote { name, body } => write!(f, "Xfconf rejected request: {name:?} {body:?}"),
        }
    }
}

impl std::error::Error for XfconfError {}

impl From<DesktopBusError> for XfconfError {
    fn from(value: DesktopBusError) -> Self {
        Self::Bus(value)
    }
}

/// Removed distinguishes a service removal from a changed/defaulted value. value is the
/// authoritative current observation, which may already differ from the queued signal.
#[derive(Clone, Debug, PartialEq)]
pub struct XfconfChange {
    pub property: String,
    pub removed: bool,
    pub value: Option<XfconfValue>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct XfconfResolvedValue {
    pub value: XfconfValue,
    pub used_default: bool,
}

/// One channel on one private service connection. Calls and poll block; no callbacks or hidden
/// threads run. Cached values are observations, not transactions. Defaults are local and never
/// saved implicitly. Owner loss invalidates operations while preserving the last valid cache.
/// No method changes unselected keys or rewrites a whole configuration file.
pub struct XfconfChannel {
    bus: DesktopBusConnection,
    channel: String,
    owner: String,
    stale: bool,
    cache: BTreeMap<String, XfconfValue>,
    defaults: BTreeMap<String, XfconfValue>,
}

impl XfconfChannel {
    pub fn connect_session(channel: &str) -> Result<Self, XfconfError> {
        Self::connect(DesktopBusConnection::connect_session()?, channel)
    }

    pub fn connect(mut bus: DesktopBusConnection, channel: &str) -> Result<Self, XfconfError> {
        if channel.is_empty()
            || channel.len() > MAX_CHANNEL_BYTES
            || !channel
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
        {
            return Err(XfconfError::Invalid("channel name"));
        }
        bus.add_match(&format!("type='signal',sender='{BUS}',interface='{BUS}',path='{BUS_PATH}',member='NameOwnerChanged',arg0='{XFCONF_SERVICE}'"))?;
        let owner = match bus.get_name_owner(XFCONF_SERVICE) {
            Ok(owner) => owner,
            Err(DesktopBusError::RemoteError(message))
                if message.error_name.as_deref() == Some(NAME_HAS_NO_OWNER) =>
            {
                let activation = checked(bus.call(
                    BUS,
                    BUS_PATH,
                    BUS,
                    "StartServiceByName",
                    vec![BusValue::String(XFCONF_SERVICE.into()), BusValue::U32(0)],
                )?)?;
                if !matches!(activation.body.as_slice(), [BusValue::U32(1 | 2)]) {
                    return Err(XfconfError::Invalid("activation reply"));
                }
                bus.get_name_owner(XFCONF_SERVICE)?
            }
            Err(error) => return Err(error.into()),
        };
        for member in ["PropertyChanged", "PropertyRemoved"] {
            bus.add_match(&format!("type='signal',sender='{owner}',interface='{XFCONF_SERVICE}',path='{XFCONF_PATH}',member='{member}',arg0='{channel}'"))?;
        }
        if bus.get_name_owner(XFCONF_SERVICE)? != owner {
            return Err(XfconfError::OwnerChanged);
        }
        Ok(Self {
            bus,
            channel: channel.into(),
            owner,
            stale: false,
            cache: BTreeMap::new(),
            defaults: BTreeMap::new(),
        })
    }

    pub fn owner(&self) -> &str {
        &self.owner
    }

    pub fn cached(&self, property: &str) -> Option<&XfconfValue> {
        self.cache.get(property)
    }

    pub fn cached_properties(&self) -> &BTreeMap<String, XfconfValue> {
        &self.cache
    }

    pub fn unbind(&mut self, property: &str) {
        self.defaults.remove(property);
    }

    pub fn bind(
        &mut self,
        property: &str,
        default: XfconfValue,
    ) -> Result<XfconfResolvedValue, XfconfError> {
        property_valid(property, false)?;
        default.validate()?;
        if !self.defaults.contains_key(property) && self.defaults.len() == MAX_XFCONF_PROPERTIES {
            return Err(XfconfError::Invalid("binding capacity"));
        }
        let value = self.read_value(property)?;
        if value.as_ref().is_some_and(|v| !v.same_type(&default)) {
            return Err(XfconfError::TypeMismatch(property.into()));
        }
        self.commit(property, value.clone())?;
        self.defaults.insert(property.into(), default.clone());
        Ok(XfconfResolvedValue {
            used_default: value.is_none(),
            value: value.unwrap_or(default),
        })
    }

    pub fn resolved(&mut self, property: &str) -> Result<Option<XfconfResolvedValue>, XfconfError> {
        let value = self.get(property)?;
        Ok(value
            .map(|value| XfconfResolvedValue {
                value,
                used_default: false,
            })
            .or_else(|| {
                self.defaults
                    .get(property)
                    .cloned()
                    .map(|value| XfconfResolvedValue {
                        value,
                        used_default: true,
                    })
            }))
    }

    pub fn get(&mut self, property: &str) -> Result<Option<XfconfValue>, XfconfError> {
        property_valid(property, false)?;
        let value = self.read_value(property)?;
        self.commit(property, value.clone())?;
        Ok(value)
    }

    fn read_value(&mut self, property: &str) -> Result<Option<XfconfValue>, XfconfError> {
        let reply = self.call("GetProperty", property, vec![]);
        match reply {
            Ok(reply) => match reply.body.as_slice() {
                [BusValue::Variant(value)] => Ok(Some(XfconfValue::try_from(*value.clone())?)),
                _ => Err(XfconfError::Invalid("GetProperty reply")),
            },
            Err(XfconfError::Remote {
                name: Some(name), ..
            }) if name == MISSING_PROPERTY || name == MISSING_CHANNEL => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn is_locked(&mut self, property: &str) -> Result<bool, XfconfError> {
        property_valid(property, true)?;
        match self
            .call("IsPropertyLocked", property, vec![])?
            .body
            .as_slice()
        {
            [BusValue::Bool(value)] => Ok(*value),
            _ => Err(XfconfError::Invalid("IsPropertyLocked reply")),
        }
    }

    pub fn set(&mut self, property: &str, value: XfconfValue) -> Result<(), XfconfError> {
        property_valid(property, false)?;
        self.check_type(property, &value)?;
        let encoded = value.to_bus()?;
        self.require_unlocked(property)?;
        let reply = self.call(
            "SetProperty",
            property,
            vec![BusValue::Variant(Box::new(encoded))],
        )?;
        if !reply.body.is_empty() {
            return Err(XfconfError::Invalid(
                "SetProperty reply; effect may have applied",
            ));
        }
        self.get(property)?;
        Ok(())
    }

    /// Recursive resets preflight a fresh selected subtree; the root sentinel is not a property
    /// lock query. Backend errors can follow in-memory mutation, so callers must re-observe
    /// before retrying. A failed refresh preserves the last valid cache; no rollback is implied.
    pub fn reset(&mut self, property: &str, recursive: bool) -> Result<(), XfconfError> {
        property_valid(property, recursive)?;
        if recursive {
            self.refresh()?;
            let prefix = format!("{property}/");
            let mut selected: Vec<_> = self
                .cache
                .keys()
                .filter(|key| {
                    property == "/" || key.as_str() == property || key.starts_with(&prefix)
                })
                .cloned()
                .collect();
            if property != "/" && !selected.iter().any(|key| key == property) {
                selected.push(property.into());
            }
            for selected in selected {
                self.require_unlocked(&selected)?;
            }
        } else {
            self.require_unlocked(property)?;
        }
        let reply = self.call("ResetProperty", property, vec![BusValue::Bool(recursive)])?;
        if !reply.body.is_empty() {
            return Err(XfconfError::Invalid(
                "ResetProperty reply; effect may have applied",
            ));
        }
        self.refresh()?;
        Ok(())
    }

    pub fn refresh(&mut self) -> Result<(), XfconfError> {
        let reply = match self.call("GetAllProperties", "/", vec![]) {
            Err(XfconfError::Remote {
                name: Some(name), ..
            }) if name == MISSING_CHANNEL => {
                self.cache.clear();
                return Ok(());
            }
            reply => reply?,
        };
        let [
            BusValue::Array {
                element_signature,
                values,
            },
        ] = reply.body.as_slice()
        else {
            return Err(XfconfError::Invalid("GetAllProperties reply"));
        };
        if element_signature != "{sv}" || values.len() > MAX_XFCONF_PROPERTIES {
            return Err(XfconfError::Invalid("property map"));
        }
        let mut next = BTreeMap::new();
        for entry in values {
            let BusValue::DictEntry(key, value) = entry else {
                return Err(XfconfError::Invalid("property entry"));
            };
            let (BusValue::String(key), BusValue::Variant(value)) = (&**key, &**value) else {
                return Err(XfconfError::Invalid("property key/value"));
            };
            property_valid(key, false)?;
            let value = XfconfValue::try_from(*value.clone())?;
            self.check_type(key, &value)?;
            if next.insert(key.clone(), value).is_some() {
                return Err(XfconfError::Invalid("duplicate property"));
            }
        }
        self.cache = next;
        Ok(())
    }

    /// Signals are authenticated by pinned sender, path and interface. Re-read avoids stale
    /// queued signals overwriting a later synchronous read. Malformed updates never replace
    /// the last valid value. Call again when the finite message budget has been consumed.
    pub fn poll(&mut self, timeout: Duration) -> Result<Option<XfconfChange>, XfconfError> {
        self.ensure_owner()?;
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(XfconfError::Invalid("poll deadline"))?;
        for _ in 0..MAX_POLL_MESSAGES {
            let Some(message) = self
                .bus
                .receive(deadline.saturating_duration_since(Instant::now()))?
            else {
                return Ok(None);
            };
            if message.kind != BusMessageKind::Signal {
                continue;
            }
            if message.sender.as_deref() == Some(BUS)
                && message.interface.as_deref() == Some(BUS)
                && message.path.as_deref() == Some(BUS_PATH)
                && message.member.as_deref() == Some("NameOwnerChanged")
            {
                if let [
                    BusValue::String(name),
                    BusValue::String(old),
                    BusValue::String(new),
                ] = message.body.as_slice()
                {
                    if name == XFCONF_SERVICE && old == &self.owner && new != &self.owner {
                        self.stale = true;
                        return Err(XfconfError::OwnerChanged);
                    }
                }
                continue;
            }
            if message.sender.as_deref() != Some(&self.owner)
                || message.interface.as_deref() != Some(XFCONF_SERVICE)
                || message.path.as_deref() != Some(XFCONF_PATH)
            {
                continue;
            }
            let removed = match message.member.as_deref() {
                Some("PropertyRemoved") => true,
                Some("PropertyChanged") => false,
                _ => continue,
            };
            let property = match message.body.as_slice() {
                [BusValue::String(channel), BusValue::String(property)]
                    if removed && channel == &self.channel =>
                {
                    property.clone()
                }
                [
                    BusValue::String(channel),
                    BusValue::String(property),
                    BusValue::Variant(value),
                ] if !removed && channel == &self.channel => {
                    let value = XfconfValue::try_from(*value.clone())?;
                    self.check_type(property, &value)?;
                    property.clone()
                }
                _ => return Err(XfconfError::Invalid("property signal")),
            };
            let value = self.get(&property)?;
            return Ok(Some(XfconfChange {
                property,
                removed,
                value,
            }));
        }
        Ok(None)
    }

    fn check_type(&self, property: &str, value: &XfconfValue) -> Result<(), XfconfError> {
        if self
            .defaults
            .get(property)
            .is_some_and(|default| !default.same_type(value))
        {
            return Err(XfconfError::TypeMismatch(property.into()));
        }
        Ok(())
    }

    fn commit(&mut self, property: &str, value: Option<XfconfValue>) -> Result<(), XfconfError> {
        if let Some(value) = value {
            self.check_type(property, &value)?;
            if !self.cache.contains_key(property) && self.cache.len() == MAX_XFCONF_PROPERTIES {
                return Err(XfconfError::Invalid("cache capacity"));
            }
            self.cache.insert(property.into(), value);
        } else {
            self.cache.remove(property);
        }
        Ok(())
    }

    fn require_unlocked(&mut self, property: &str) -> Result<(), XfconfError> {
        if self.is_locked(property)? {
            return Err(XfconfError::Locked(property.into()));
        }
        Ok(())
    }

    fn ensure_owner(&mut self) -> Result<(), XfconfError> {
        if self.stale {
            return Err(XfconfError::OwnerChanged);
        }
        let owner = match self.bus.get_name_owner(XFCONF_SERVICE) {
            Err(DesktopBusError::RemoteError(message))
                if message.error_name.as_deref() == Some(NAME_HAS_NO_OWNER) =>
            {
                None
            }
            owner => Some(owner?),
        };
        if owner.as_deref() != Some(&self.owner) {
            self.stale = true;
            return Err(XfconfError::OwnerChanged);
        }
        Ok(())
    }

    fn call(
        &mut self,
        member: &str,
        property: &str,
        tail: Vec<BusValue>,
    ) -> Result<BusMessage, XfconfError> {
        self.ensure_owner()?;
        let mut body = vec![
            BusValue::String(self.channel.clone()),
            BusValue::String(property.into()),
        ];
        body.extend(tail);
        let reply = self
            .bus
            .call(&self.owner, XFCONF_PATH, XFCONF_SERVICE, member, body)?;
        self.ensure_owner()?;
        checked(reply)
    }
}

fn property_valid(property: &str, root: bool) -> Result<(), XfconfError> {
    if root && property == "/" {
        return Ok(());
    }
    if !property.starts_with('/')
        || property.len() > MAX_PROPERTY_BYTES
        || property.chars().any(char::is_control)
        || property[1..]
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(XfconfError::Invalid("property path"));
    }
    Ok(())
}

fn checked(message: BusMessage) -> Result<BusMessage, XfconfError> {
    match message.kind {
        BusMessageKind::MethodReturn => Ok(message),
        BusMessageKind::Error => Err(XfconfError::Remote {
            name: message.error_name,
            body: message.body,
        }),
        _ => Err(XfconfError::Invalid("method reply")),
    }
}
