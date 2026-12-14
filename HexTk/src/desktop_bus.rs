//! Module: hex_toolkit::desktop_bus
//! Purpose: Encode bounded D-Bus messages and explicitly connect desktop workers.
//! Created: 2026-10-06
//! Architecture: Safe Rust owns Unix sockets, EXTERNAL authentication, message
//! framing and pending replies. Blocking operations belong on caller workers;
//! no callbacks, service activation at import, native bindings or FD passing occur.
//! Wire rules: https://dbus.freedesktop.org/doc/dbus-specification.html

use std::collections::VecDeque;
#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

/// Local budgets stay below the 128 MiB protocol ceiling; queue bytes count wire bytes.
/// Deadlines start after connect; zero timeout is a bounded immediate receive.
pub const MAX_DESKTOP_BUS_MESSAGE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_DESKTOP_BUS_HEADER_BYTES: usize = 64 * 1024;
pub const MAX_DESKTOP_BUS_VALUES: usize = 262_144;
pub const MAX_DESKTOP_BUS_PENDING_MESSAGES: usize = 64;
pub const MAX_DESKTOP_BUS_PENDING_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_DESKTOP_BUS_IMMEDIATE_READS: usize = 1024;
pub const DESKTOP_BUS_TIMEOUT: Duration = Duration::from_secs(5);
pub const MAX_DESKTOP_BUS_TIMEOUT: Duration = Duration::from_secs(60);
pub const BUS_NO_REPLY_EXPECTED: u8 = 0x01;
pub const BUS_NO_AUTO_START: u8 = 0x02;

const MAX_SIGNATURE_BYTES: usize = 255;
const MAX_NAME_BYTES: usize = 255;
const MAX_ARRAY_DEPTH: usize = 32;
const MAX_STRUCT_DEPTH: usize = 32;
const MAX_VALUE_DEPTH: usize = 64;
#[cfg(unix)]
const MAX_ADDRESS_BYTES: usize = 4096;
#[cfg(unix)]
const MAX_ADDRESS_ALTERNATIVES: usize = 32;
#[cfg(unix)]
const MAX_AUTH_LINE_BYTES: usize = 4096;
#[cfg(unix)]
const SYSTEM_BUS_DEFAULT_ADDRESS: &str = "unix:path=/var/run/dbus/system_bus_socket";
const MAX_MATCH_RULE_BYTES: usize = 4096;
#[cfg(unix)]
const GUID_BYTES: usize = 32;
const FIXED_HEADER_BYTES: usize = 16;
const ALIGN_HALF_WORD: usize = 2;
const ALIGN_WORD: usize = 4;
const ALIGN_CONTAINER: usize = 8;
#[cfg(unix)]
const IO_CHUNK_BYTES: usize = 8192;
#[cfg(unix)]
const MAX_IGNORED_MESSAGES: usize = 64;
#[cfg(unix)]
const AUTH_LINE_END_BYTES: usize = 2;
#[cfg(unix)]
const ADDRESS_ESCAPE_BYTES: usize = 3;
#[cfg(unix)]
const HEX_RADIX: u32 = 16;
const KIND_METHOD_CALL: u8 = 1;
const KIND_METHOD_RETURN: u8 = 2;
const KIND_ERROR: u8 = 3;
const KIND_SIGNAL: u8 = 4;
const LITTLE_ENDIAN_CODE: u8 = b'l';
const BIG_ENDIAN_CODE: u8 = b'B';
const PROTOCOL_VERSION: u8 = 1;
const HEADER_PATH: u8 = 1;
const HEADER_INTERFACE: u8 = 2;
const HEADER_MEMBER: u8 = 3;
const HEADER_ERROR_NAME: u8 = 4;
const HEADER_REPLY_SERIAL: u8 = 5;
const HEADER_DESTINATION: u8 = 6;
const HEADER_SENDER: u8 = 7;
const HEADER_SIGNATURE: u8 = 8;
const HEADER_UNIX_FDS: u8 = 9;
const BUS_DESTINATION: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";
const BUS_INTERFACE: &str = "org.freedesktop.DBus";
const LOCAL_PATH: &str = "/org/freedesktop/DBus/Local";
const LOCAL_INTERFACE: &str = "org.freedesktop.DBus.Local";
const REQUEST_NAME_FLAGS: u32 = 0x07;
const REQUEST_NAME_FIRST_RESULT: u32 = 1;
const REQUEST_NAME_LAST_RESULT: u32 = 4;

/// Owned wire values: booleans 0/1, NUL-free UTF-8 strings, validated paths/signatures.
/// Unix FDs reject rather than coerce.
#[derive(Clone, Debug, PartialEq)]
pub enum BusValue {
    Byte(u8),
    Bool(bool),
    I32(i32),
    U32(u32),
    I16(i16),
    U16(u16),
    I64(i64),
    U64(u64),
    Double(f64),
    String(String),
    ObjectPath(String),
    Signature(String),
    ByteArray(Vec<u8>),
    Array {
        element_signature: String,
        values: Vec<BusValue>,
    },
    Struct(Vec<BusValue>),
    DictEntry(Box<BusValue>, Box<BusValue>),
    Variant(Box<BusValue>),
}

/// Unknown well-formed kinds retain diagnostic headers, are ignored by transport
/// and reject outgoing encoding. Error replies require an error-name header.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BusMessageKind {
    MethodCall,
    MethodReturn,
    Error,
    Signal,
    Unknown(u8),
}

/// Owned headers and ordered body values; encoding derives the body signature. Serial zero
/// is allowed only before send assigns one; received sender identity is bus-controlled.
#[derive(Clone, Debug, PartialEq)]
pub struct BusMessage {
    pub kind: BusMessageKind,
    pub flags: u8,
    pub serial: u32,
    pub reply_serial: Option<u32>,
    pub path: Option<String>,
    pub interface: Option<String>,
    pub member: Option<String>,
    pub destination: Option<String>,
    pub sender: Option<String>,
    pub error_name: Option<String>,
    pub body: Vec<BusValue>,
}

/// Transport/wire failures keep OS causes. effect_indeterminate means bytes may have reached the
/// server; a timeout never proves rollback. Outgoing serials are never reused.
#[derive(Debug)]
pub enum DesktopBusError {
    Io {
        source: std::io::Error,
        effect_indeterminate: bool,
    },
    Timeout {
        serial: Option<u32>,
        effect_indeterminate: bool,
    },
    UnsupportedPlatform,
    UnsupportedAddress,
    Address(&'static str),
    Authentication(String),
    Protocol(&'static str),
    UnsupportedType(u8),
    Limit(&'static str),
    PendingOverflow(Box<BusMessage>),
    RemoteError(Box<BusMessage>),
    ReplyUncertain {
        serial: u32,
        cause: Box<DesktopBusError>,
    },
    Closed,
    SerialExhausted,
}

impl std::fmt::Display for DesktopBusError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "desktop bus failure: {self:?}")
    }
}

impl std::error::Error for DesktopBusError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::ReplyUncertain { cause, .. } => Some(cause.as_ref()),
            _ => None,
        }
    }
}

type BusResult<T> = Result<T, DesktopBusError>;

enum WireType {
    Basic(u8),
    Array(Box<WireType>),
    Struct(Vec<WireType>),
    Dict(Box<WireType>, Box<WireType>),
    Variant,
}

impl WireType {
    fn alignment(&self) -> usize {
        match self {
            Self::Basic(b'y' | b'g') | Self::Variant => 1,
            Self::Basic(b'n' | b'q') => ALIGN_HALF_WORD,
            Self::Basic(b'x' | b't' | b'd') | Self::Struct(_) | Self::Dict(_, _) => ALIGN_CONTAINER,
            _ => ALIGN_WORD,
        }
    }

    fn signature(&self, output: &mut String) {
        match self {
            Self::Basic(code) => output.push(*code as char),
            Self::Array(element) => {
                output.push('a');
                element.signature(output);
            }
            Self::Struct(fields) => {
                output.push('(');
                for field in fields {
                    field.signature(output);
                }
                output.push(')');
            }
            Self::Dict(key, value) => {
                output.push('{');
                key.signature(output);
                value.signature(output);
                output.push('}');
            }
            Self::Variant => output.push('v'),
        }
    }
}

struct SignatureParser<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl SignatureParser<'_> {
    fn one(
        &mut self,
        dict_allowed: bool,
        arrays: usize,
        structures: usize,
        depth: usize,
    ) -> BusResult<WireType> {
        if depth > MAX_VALUE_DEPTH {
            return Err(DesktopBusError::Limit("signature recursion"));
        }
        let code = *self
            .bytes
            .get(self.offset)
            .ok_or(DesktopBusError::Protocol("incomplete signature"))?;
        self.offset += 1;
        match code {
            b'y' | b'b' | b'n' | b'q' | b'i' | b'u' | b'x' | b't' | b'd' | b's' | b'o' | b'g'
            | b'h' => Ok(WireType::Basic(code)),
            b'v' => Ok(WireType::Variant),
            b'a' => {
                if arrays == MAX_ARRAY_DEPTH {
                    return Err(DesktopBusError::Limit("array nesting"));
                }
                Ok(WireType::Array(Box::new(self.one(
                    true,
                    arrays + 1,
                    structures,
                    depth + 1,
                )?)))
            }
            b'(' => {
                if structures == MAX_STRUCT_DEPTH {
                    return Err(DesktopBusError::Limit("struct nesting"));
                }
                let mut fields = Vec::new();
                while self.bytes.get(self.offset) != Some(&b')') {
                    fields.push(self.one(false, arrays, structures + 1, depth + 1)?);
                }
                self.offset += 1;
                if fields.is_empty() {
                    return Err(DesktopBusError::Protocol("empty struct"));
                }
                Ok(WireType::Struct(fields))
            }
            b'{' if dict_allowed => {
                let key = self.one(false, arrays, structures, depth + 1)?;
                if !matches!(key, WireType::Basic(_)) {
                    return Err(DesktopBusError::Protocol("nonbasic dict key"));
                }
                let value = self.one(false, arrays, structures, depth + 1)?;
                if self.bytes.get(self.offset) != Some(&b'}') {
                    return Err(DesktopBusError::Protocol("dict field count"));
                }
                self.offset += 1;
                Ok(WireType::Dict(Box::new(key), Box::new(value)))
            }
            _ => Err(DesktopBusError::Protocol("invalid signature code")),
        }
    }
}

fn parse_signature(signature: &str, dict_allowed: bool) -> BusResult<Vec<WireType>> {
    if signature.len() > MAX_SIGNATURE_BYTES {
        return Err(DesktopBusError::Limit("signature length"));
    }
    let mut parser = SignatureParser {
        bytes: signature.as_bytes(),
        offset: 0,
    };
    let mut types = Vec::new();
    while parser.offset < parser.bytes.len() {
        types.push(parser.one(dict_allowed, 0, 0, 0)?);
    }
    Ok(types)
}

fn one_type(signature: &str, dict_allowed: bool) -> BusResult<WireType> {
    let mut types = parse_signature(signature, dict_allowed)?;
    if types.len() != 1 {
        return Err(DesktopBusError::Protocol("one complete type required"));
    }
    Ok(types.remove(0))
}

fn text_valid(text: &str) -> BusResult<()> {
    if text.as_bytes().contains(&0) {
        return Err(DesktopBusError::Protocol("embedded NUL"));
    }
    if text.len() > MAX_DESKTOP_BUS_MESSAGE_BYTES {
        return Err(DesktopBusError::Limit("string length"));
    }
    Ok(())
}

fn path_valid(path: &str) -> bool {
    path == "/"
        || (path.starts_with('/')
            && path.len() > 1
            && path[1..].split('/').all(|part| {
                !part.is_empty()
                    && part
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            }))
}

fn member_valid(member: &str) -> bool {
    !member.is_empty()
        && member.len() <= MAX_NAME_BYTES
        && !member.as_bytes()[0].is_ascii_digit()
        && member
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn interface_valid(name: &str) -> bool {
    name.len() <= MAX_NAME_BYTES && name.contains('.') && name.split('.').all(member_valid)
}

fn bus_name_valid(name: &str) -> bool {
    if name.is_empty() || name.len() > MAX_NAME_BYTES {
        return false;
    }
    let unique = name.starts_with(':');
    let parts = if unique { &name[1..] } else { name };
    parts.contains('.')
        && parts.split('.').all(|part| {
            !part.is_empty()
                && (unique || !part.as_bytes()[0].is_ascii_digit())
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        })
}

fn spend_node(nodes: &mut usize, depth: usize) -> BusResult<()> {
    if depth > MAX_VALUE_DEPTH || *nodes == MAX_DESKTOP_BUS_VALUES {
        return Err(DesktopBusError::Limit("value count/depth"));
    }
    *nodes += 1;
    Ok(())
}

fn value_signature(
    value: &BusValue,
    dict_allowed: bool,
    nodes: &mut usize,
    depth: usize,
) -> BusResult<String> {
    spend_node(nodes, depth)?;
    let signature = match value {
        BusValue::Byte(_) => "y".to_owned(),
        BusValue::Bool(_) => "b".to_owned(),
        BusValue::I32(_) => "i".to_owned(),
        BusValue::U32(_) => "u".to_owned(),
        BusValue::I16(_) => "n".to_owned(),
        BusValue::U16(_) => "q".to_owned(),
        BusValue::I64(_) => "x".to_owned(),
        BusValue::U64(_) => "t".to_owned(),
        BusValue::Double(_) => "d".to_owned(),
        BusValue::String(text) => {
            text_valid(text)?;
            "s".to_owned()
        }
        BusValue::ObjectPath(path) => {
            if !path_valid(path) {
                return Err(DesktopBusError::Protocol("object path"));
            }
            text_valid(path)?;
            "o".to_owned()
        }
        BusValue::Signature(text) => {
            parse_signature(text, false)?;
            "g".to_owned()
        }
        BusValue::ByteArray(bytes) => {
            if bytes.len() > MAX_DESKTOP_BUS_MESSAGE_BYTES {
                return Err(DesktopBusError::Limit("byte array"));
            }
            "ay".to_owned()
        }
        BusValue::Array {
            element_signature,
            values,
        } => {
            supported_type(&one_type(element_signature, true)?)?;
            for element in values {
                if value_signature(element, true, nodes, depth + 1)? != *element_signature {
                    return Err(DesktopBusError::Protocol("heterogeneous array"));
                }
            }
            format!("a{element_signature}")
        }
        BusValue::Struct(fields) => {
            if fields.is_empty() {
                return Err(DesktopBusError::Protocol("empty struct"));
            }
            let mut signature = String::from("(");
            for field in fields {
                signature.push_str(&value_signature(field, false, nodes, depth + 1)?);
            }
            signature.push(')');
            signature
        }
        BusValue::DictEntry(key, value) => {
            if !dict_allowed {
                return Err(DesktopBusError::Protocol("dict outside array"));
            }
            let key_signature = value_signature(key, false, nodes, depth + 1)?;
            if !matches!(one_type(&key_signature, false)?, WireType::Basic(_)) {
                return Err(DesktopBusError::Protocol("nonbasic dict key"));
            }
            format!(
                "{{{}{}}}",
                key_signature,
                value_signature(value, false, nodes, depth + 1)?
            )
        }
        BusValue::Variant(value) => {
            one_type(&value_signature(value, false, nodes, depth + 1)?, false)?;
            "v".to_owned()
        }
    };
    one_type(&signature, dict_allowed)?;
    Ok(signature)
}

impl BusValue {
    /// Validate the value and derive its single complete type; a standalone dict
    /// entry rejects. Empty arrays retain their caller-declared element signature.
    pub fn signature(&self) -> BusResult<String> {
        value_signature(self, false, &mut 0, 0)
    }
}

#[derive(Clone, Copy)]
enum Endian {
    Little,
    Big,
}

impl Endian {
    fn word(self, bytes: [u8; ALIGN_WORD]) -> u32 {
        match self {
            Self::Little => u32::from_le_bytes(bytes),
            Self::Big => u32::from_be_bytes(bytes),
        }
    }

    fn half_word(self, bytes: [u8; ALIGN_HALF_WORD]) -> u16 {
        match self {
            Self::Little => u16::from_le_bytes(bytes),
            Self::Big => u16::from_be_bytes(bytes),
        }
    }

    fn long_word(self, bytes: [u8; ALIGN_CONTAINER]) -> u64 {
        match self {
            Self::Little => u64::from_le_bytes(bytes),
            Self::Big => u64::from_be_bytes(bytes),
        }
    }
}

fn padded(offset: usize, alignment: usize) -> BusResult<usize> {
    offset
        .checked_add(alignment - 1)
        .map(|end| end & !(alignment - 1))
        .ok_or(DesktopBusError::Limit("offset overflow"))
}

struct Encoder {
    bytes: Vec<u8>,
    nodes: usize,
}

impl Encoder {
    fn room(&mut self, count: usize) -> BusResult<()> {
        let total = self
            .bytes
            .len()
            .checked_add(count)
            .ok_or(DesktopBusError::Limit("message length"))?;
        if total > MAX_DESKTOP_BUS_MESSAGE_BYTES {
            return Err(DesktopBusError::Limit("message length"));
        }
        Ok(())
    }

    fn bytes(&mut self, bytes: &[u8]) -> BusResult<()> {
        self.room(bytes.len())?;
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }

    fn align(&mut self, alignment: usize) -> BusResult<()> {
        let end = padded(self.bytes.len(), alignment)?;
        self.room(end - self.bytes.len())?;
        self.bytes.resize(end, 0);
        Ok(())
    }

    fn word(&mut self, value: u32) -> BusResult<()> {
        self.align(ALIGN_WORD)?;
        self.bytes(&value.to_le_bytes())
    }

    fn half_word(&mut self, value: u16) -> BusResult<()> {
        self.align(ALIGN_HALF_WORD)?;
        self.bytes(&value.to_le_bytes())
    }

    fn long_word(&mut self, value: u64) -> BusResult<()> {
        self.align(ALIGN_CONTAINER)?;
        self.bytes(&value.to_le_bytes())
    }

    fn signature(&mut self, signature: &str) -> BusResult<()> {
        parse_signature(signature, false)?;
        self.bytes(&[signature.len() as u8])?;
        self.bytes(signature.as_bytes())?;
        self.bytes(&[0])
    }

    fn string(&mut self, text: &str) -> BusResult<()> {
        text_valid(text)?;
        self.word(text.len() as u32)?;
        self.bytes(text.as_bytes())?;
        self.bytes(&[0])
    }

    fn value(&mut self, value: &BusValue, depth: usize) -> BusResult<()> {
        spend_node(&mut self.nodes, depth)?;
        match value {
            BusValue::Byte(value) => self.bytes(&[*value]),
            BusValue::Bool(value) => self.word(u32::from(*value)),
            BusValue::I32(value) => self.word(*value as u32),
            BusValue::U32(value) => self.word(*value),
            BusValue::I16(value) => self.half_word(*value as u16),
            BusValue::U16(value) => self.half_word(*value),
            BusValue::I64(value) => self.long_word(*value as u64),
            BusValue::U64(value) => self.long_word(*value),
            BusValue::Double(value) => self.long_word(value.to_bits()),
            BusValue::String(value) | BusValue::ObjectPath(value) => self.string(value),
            BusValue::Signature(value) => self.signature(value),
            BusValue::ByteArray(value) => {
                self.word(value.len() as u32)?;
                self.bytes(value)
            }
            BusValue::Array {
                element_signature,
                values,
            } => {
                let element = one_type(element_signature, true)?;
                self.align(ALIGN_WORD)?;
                let length_offset = self.bytes.len();
                self.word(0)?;
                self.align(element.alignment())?;
                let start = self.bytes.len();
                for value in values {
                    self.value(value, depth + 1)?;
                }
                let length = (self.bytes.len() - start) as u32;
                self.bytes[length_offset..length_offset + ALIGN_WORD]
                    .copy_from_slice(&length.to_le_bytes());
                Ok(())
            }
            BusValue::Struct(fields) => {
                self.align(ALIGN_CONTAINER)?;
                for field in fields {
                    self.value(field, depth + 1)?;
                }
                Ok(())
            }
            BusValue::DictEntry(key, value) => {
                self.align(ALIGN_CONTAINER)?;
                self.value(key, depth + 1)?;
                self.value(value, depth + 1)
            }
            BusValue::Variant(value) => {
                self.signature(&value_signature(value, false, &mut 0, depth + 1)?)?;
                self.value(value, depth + 1)
            }
        }
    }
}

struct Decoder<'a> {
    bytes: &'a [u8],
    offset: usize,
    end: usize,
    endian: Endian,
    nodes: usize,
}

impl<'a> Decoder<'a> {
    fn bytes(&mut self, count: usize) -> BusResult<&'a [u8]> {
        let end = self
            .offset
            .checked_add(count)
            .ok_or(DesktopBusError::Protocol("offset overflow"))?;
        if end > self.end {
            return Err(DesktopBusError::Protocol("truncated value"));
        }
        let bytes = &self.bytes[self.offset..end];
        self.offset = end;
        Ok(bytes)
    }

    fn align(&mut self, alignment: usize) -> BusResult<()> {
        let count = padded(self.offset, alignment)? - self.offset;
        if self.bytes(count)?.iter().any(|byte| *byte != 0) {
            return Err(DesktopBusError::Protocol("nonzero padding"));
        }
        Ok(())
    }

    fn byte(&mut self) -> BusResult<u8> {
        Ok(self.bytes(1)?[0])
    }

    fn word(&mut self) -> BusResult<u32> {
        self.align(ALIGN_WORD)?;
        let bytes: [u8; ALIGN_WORD] = self
            .bytes(ALIGN_WORD)?
            .try_into()
            .map_err(|_| DesktopBusError::Protocol("word"))?;
        Ok(self.endian.word(bytes))
    }

    fn half_word(&mut self) -> BusResult<u16> {
        let bytes: [u8; ALIGN_HALF_WORD] = self
            .bytes(ALIGN_HALF_WORD)?
            .try_into()
            .map_err(|_| DesktopBusError::Protocol("half word"))?;
        Ok(self.endian.half_word(bytes))
    }

    fn long_word(&mut self) -> BusResult<u64> {
        let bytes: [u8; ALIGN_CONTAINER] = self
            .bytes(ALIGN_CONTAINER)?
            .try_into()
            .map_err(|_| DesktopBusError::Protocol("long word"))?;
        Ok(self.endian.long_word(bytes))
    }

    fn string(&mut self, signature: bool) -> BusResult<String> {
        let length = if signature {
            self.byte()? as usize
        } else {
            self.word()? as usize
        };
        // Validate the received slice before allocating its declared length.
        let bytes = self.bytes(length)?;
        if self.byte()? != 0 || bytes.contains(&0) {
            return Err(DesktopBusError::Protocol("string terminator"));
        }
        let text = std::str::from_utf8(bytes).map_err(|_| DesktopBusError::Protocol("UTF-8"))?;
        if signature {
            parse_signature(text, false)?;
        }
        Ok(text.to_owned())
    }

    fn value(&mut self, kind: &WireType, depth: usize) -> BusResult<BusValue> {
        spend_node(&mut self.nodes, depth)?;
        self.align(kind.alignment())?;
        match kind {
            WireType::Basic(b'y') => Ok(BusValue::Byte(self.byte()?)),
            WireType::Basic(b'b') => match self.word()? {
                0 => Ok(BusValue::Bool(false)),
                1 => Ok(BusValue::Bool(true)),
                _ => Err(DesktopBusError::Protocol("boolean")),
            },
            WireType::Basic(b'i') => Ok(BusValue::I32(self.word()? as i32)),
            WireType::Basic(b'u') => Ok(BusValue::U32(self.word()?)),
            WireType::Basic(b'n') => Ok(BusValue::I16(self.half_word()? as i16)),
            WireType::Basic(b'q') => Ok(BusValue::U16(self.half_word()?)),
            WireType::Basic(b'x') => Ok(BusValue::I64(self.long_word()? as i64)),
            WireType::Basic(b't') => Ok(BusValue::U64(self.long_word()?)),
            WireType::Basic(b'd') => Ok(BusValue::Double(f64::from_bits(self.long_word()?))),
            WireType::Basic(b's') => Ok(BusValue::String(self.string(false)?)),
            WireType::Basic(b'o') => {
                let path = self.string(false)?;
                if !path_valid(&path) {
                    return Err(DesktopBusError::Protocol("object path"));
                }
                Ok(BusValue::ObjectPath(path))
            }
            WireType::Basic(b'g') => Ok(BusValue::Signature(self.string(true)?)),
            WireType::Basic(code) => Err(DesktopBusError::UnsupportedType(*code)),
            WireType::Array(element) => {
                let length = self.word()? as usize;
                if length > MAX_DESKTOP_BUS_MESSAGE_BYTES {
                    return Err(DesktopBusError::Limit("array length"));
                }
                self.align(element.alignment())?;
                let end = self
                    .offset
                    .checked_add(length)
                    .ok_or(DesktopBusError::Protocol("array length"))?;
                if end > self.end {
                    return Err(DesktopBusError::Protocol("truncated array"));
                }
                if matches!(**element, WireType::Basic(b'y')) {
                    return Ok(BusValue::ByteArray(self.bytes(length)?.to_vec()));
                }
                let old_end = self.end;
                self.end = end;
                let mut values = Vec::new();
                while self.offset < end {
                    values.push(self.value(element, depth + 1)?);
                }
                self.end = old_end;
                let mut element_signature = String::new();
                element.signature(&mut element_signature);
                Ok(BusValue::Array {
                    element_signature,
                    values,
                })
            }
            WireType::Struct(fields) => {
                let mut values = Vec::new();
                for field in fields {
                    values.push(self.value(field, depth + 1)?);
                }
                Ok(BusValue::Struct(values))
            }
            WireType::Dict(key, value) => Ok(BusValue::DictEntry(
                Box::new(self.value(key, depth + 1)?),
                Box::new(self.value(value, depth + 1)?),
            )),
            WireType::Variant => {
                let signature = self.string(true)?;
                let kind = one_type(&signature, false)?;
                Ok(BusValue::Variant(Box::new(self.value(&kind, depth + 1)?)))
            }
        }
    }

    fn skip(&mut self, kind: &WireType, depth: usize) -> BusResult<()> {
        spend_node(&mut self.nodes, depth)?;
        self.align(kind.alignment())?;
        match kind {
            WireType::Basic(b'y') => {
                self.byte()?;
            }
            WireType::Basic(b'b') => {
                if self.word()? > 1 {
                    return Err(DesktopBusError::Protocol("boolean"));
                }
            }
            WireType::Basic(b'n' | b'q') => {
                self.bytes(ALIGN_HALF_WORD)?;
            }
            WireType::Basic(b'i' | b'u') => {
                self.word()?;
            }
            WireType::Basic(b'x' | b't' | b'd') => {
                self.bytes(ALIGN_CONTAINER)?;
            }
            WireType::Basic(b'h') => return Err(DesktopBusError::UnsupportedType(b'h')),
            WireType::Basic(b's' | b'g') => {
                self.string(matches!(kind, WireType::Basic(b'g')))?;
            }
            WireType::Basic(b'o') => {
                if !path_valid(&self.string(false)?) {
                    return Err(DesktopBusError::Protocol("object path"));
                }
            }
            WireType::Basic(code) => return Err(DesktopBusError::UnsupportedType(*code)),
            WireType::Array(element) => {
                if contains_fd(element) {
                    return Err(DesktopBusError::UnsupportedType(b'h'));
                }
                let length = self.word()? as usize;
                self.align(element.alignment())?;
                let end = self
                    .offset
                    .checked_add(length)
                    .ok_or(DesktopBusError::Protocol("array length"))?;
                if end > self.end {
                    return Err(DesktopBusError::Protocol("truncated array"));
                }
                let old_end = self.end;
                self.end = end;
                if matches!(**element, WireType::Basic(b'y')) {
                    self.bytes(length)?;
                } else {
                    while self.offset < end {
                        self.skip(element, depth + 1)?;
                    }
                }
                self.end = old_end;
            }
            WireType::Struct(fields) => {
                for field in fields {
                    self.skip(field, depth + 1)?;
                }
            }
            WireType::Dict(key, value) => {
                self.skip(key, depth + 1)?;
                self.skip(value, depth + 1)?;
            }
            WireType::Variant => {
                let kind = one_type(&self.string(true)?, false)?;
                self.skip(&kind, depth + 1)?;
            }
        }
        Ok(())
    }
}

fn supported_type(kind: &WireType) -> BusResult<()> {
    match kind {
        WireType::Basic(
            b'y' | b'b' | b'n' | b'q' | b'i' | b'u' | b'x' | b't' | b'd' | b's' | b'o' | b'g',
        )
        | WireType::Variant => Ok(()),
        WireType::Basic(code) => Err(DesktopBusError::UnsupportedType(*code)),
        WireType::Array(element) => supported_type(element),
        WireType::Struct(fields) => {
            for field in fields {
                supported_type(field)?;
            }
            Ok(())
        }
        WireType::Dict(key, value) => {
            supported_type(key)?;
            supported_type(value)
        }
    }
}

fn contains_fd(kind: &WireType) -> bool {
    match kind {
        WireType::Basic(b'h') => true,
        WireType::Array(element) => contains_fd(element),
        WireType::Struct(fields) => fields.iter().any(contains_fd),
        WireType::Dict(key, value) => contains_fd(key) || contains_fd(value),
        _ => false,
    }
}

impl BusMessageKind {
    fn code(self) -> BusResult<u8> {
        match self {
            Self::MethodCall => Ok(KIND_METHOD_CALL),
            Self::MethodReturn => Ok(KIND_METHOD_RETURN),
            Self::Error => Ok(KIND_ERROR),
            Self::Signal => Ok(KIND_SIGNAL),
            Self::Unknown(_) => Err(DesktopBusError::Protocol("outgoing unknown kind")),
        }
    }

    fn from_code(code: u8) -> BusResult<Self> {
        match code {
            0 => Err(DesktopBusError::Protocol("zero message kind")),
            KIND_METHOD_CALL => Ok(Self::MethodCall),
            KIND_METHOD_RETURN => Ok(Self::MethodReturn),
            KIND_ERROR => Ok(Self::Error),
            KIND_SIGNAL => Ok(Self::Signal),
            _ => Ok(Self::Unknown(code)),
        }
    }
}

impl BusMessage {
    pub fn new(kind: BusMessageKind, body: Vec<BusValue>) -> Self {
        Self {
            kind,
            flags: 0,
            serial: 0,
            reply_serial: None,
            path: None,
            interface: None,
            member: None,
            destination: None,
            sender: None,
            error_name: None,
            body,
        }
    }

    pub fn body_signature(&self) -> BusResult<String> {
        let mut signature = String::new();
        let mut nodes = 0;
        for value in &self.body {
            signature.push_str(&value_signature(value, false, &mut nodes, 0)?);
            if signature.len() > MAX_SIGNATURE_BYTES {
                return Err(DesktopBusError::Limit("body signature"));
            }
        }
        parse_signature(&signature, false)?;
        Ok(signature)
    }

    fn validate_headers(&self, outgoing: bool) -> BusResult<()> {
        if self.serial == 0 || self.reply_serial == Some(0) {
            return Err(DesktopBusError::Protocol("zero serial"));
        }
        for value in [
            &self.path,
            &self.interface,
            &self.member,
            &self.destination,
            &self.sender,
            &self.error_name,
        ]
        .into_iter()
        .flatten()
        {
            if value.len() > MAX_DESKTOP_BUS_HEADER_BYTES {
                return Err(DesktopBusError::Limit("header string"));
            }
            text_valid(value)?;
        }
        if self.path.as_ref().is_some_and(|path| !path_valid(path)) {
            return Err(DesktopBusError::Protocol("header object path"));
        }
        if self
            .interface
            .as_ref()
            .is_some_and(|name| !interface_valid(name))
            || self
                .error_name
                .as_ref()
                .is_some_and(|name| !interface_valid(name))
        {
            return Err(DesktopBusError::Protocol("header interface/error name"));
        }
        if self.member.as_ref().is_some_and(|name| !member_valid(name)) {
            return Err(DesktopBusError::Protocol("header member"));
        }
        if self
            .destination
            .as_ref()
            .is_some_and(|name| !bus_name_valid(name))
            || self
                .sender
                .as_ref()
                .is_some_and(|name| !bus_name_valid(name))
        {
            return Err(DesktopBusError::Protocol("header bus name"));
        }
        if outgoing
            && (self.path.as_deref() == Some(LOCAL_PATH)
                || self.interface.as_deref() == Some(LOCAL_INTERFACE))
        {
            return Err(DesktopBusError::Protocol("reserved local header"));
        }
        match self.kind {
            BusMessageKind::MethodCall if self.path.is_none() || self.member.is_none() => {
                Err(DesktopBusError::Protocol("method-call headers"))
            }
            BusMessageKind::Signal
                if self.path.is_none() || self.interface.is_none() || self.member.is_none() =>
            {
                Err(DesktopBusError::Protocol("signal headers"))
            }
            BusMessageKind::MethodReturn if self.reply_serial.is_none() => {
                Err(DesktopBusError::Protocol("method-return headers"))
            }
            BusMessageKind::Error if self.reply_serial.is_none() || self.error_name.is_none() => {
                Err(DesktopBusError::Protocol("error headers"))
            }
            _ => Ok(()),
        }
    }

    /// Marshal one complete little-endian frame. No socket operation occurs;
    /// serial must already be nonzero. Every padding byte is initialized to zero.
    pub fn encode(&self) -> BusResult<Vec<u8>> {
        self.validate_headers(true)?;
        let signature = self.body_signature()?;
        let mut body = Encoder {
            bytes: Vec::new(),
            nodes: 0,
        };
        for value in &self.body {
            body.value(value, 0)?;
        }
        let mut encoder = Encoder {
            bytes: Vec::new(),
            nodes: 0,
        };
        encoder.bytes(&[
            LITTLE_ENDIAN_CODE,
            self.kind.code()?,
            self.flags,
            PROTOCOL_VERSION,
        ])?;
        encoder.word(body.bytes.len() as u32)?;
        encoder.word(self.serial)?;
        encoder.word(0)?;
        let header_start = encoder.bytes.len();
        for (code, value) in [
            (
                HEADER_PATH,
                self.path
                    .as_ref()
                    .map(|value| BusValue::ObjectPath(value.clone())),
            ),
            (
                HEADER_INTERFACE,
                self.interface
                    .as_ref()
                    .map(|value| BusValue::String(value.clone())),
            ),
            (
                HEADER_MEMBER,
                self.member
                    .as_ref()
                    .map(|value| BusValue::String(value.clone())),
            ),
            (
                HEADER_ERROR_NAME,
                self.error_name
                    .as_ref()
                    .map(|value| BusValue::String(value.clone())),
            ),
            (HEADER_REPLY_SERIAL, self.reply_serial.map(BusValue::U32)),
            (
                HEADER_DESTINATION,
                self.destination
                    .as_ref()
                    .map(|value| BusValue::String(value.clone())),
            ),
            (
                HEADER_SENDER,
                self.sender
                    .as_ref()
                    .map(|value| BusValue::String(value.clone())),
            ),
            (
                HEADER_SIGNATURE,
                (!signature.is_empty()).then(|| BusValue::Signature(signature)),
            ),
        ] {
            if let Some(value) = value {
                encoder.align(ALIGN_CONTAINER)?;
                encoder.bytes(&[code])?;
                encoder.value(&BusValue::Variant(Box::new(value)), 0)?;
            }
        }
        let header_length = (encoder.bytes.len() - header_start) as u32;
        if header_length as usize > MAX_DESKTOP_BUS_HEADER_BYTES {
            return Err(DesktopBusError::Limit("header length"));
        }
        if encoder.nodes + body.nodes > MAX_DESKTOP_BUS_VALUES {
            return Err(DesktopBusError::Limit("message value count"));
        }
        encoder.bytes[FIXED_HEADER_BYTES - ALIGN_WORD..FIXED_HEADER_BYTES]
            .copy_from_slice(&header_length.to_le_bytes());
        encoder.align(ALIGN_CONTAINER)?;
        encoder.bytes(&body.bytes)?;
        Ok(encoder.bytes)
    }

    /// Parse exactly one complete frame in either byte order; truncation, trailing bytes, duplicate
    /// fields, unsupported types and FD counts reject. Unknown fields are skipped.
    pub fn decode(bytes: &[u8]) -> BusResult<Self> {
        decode_frame(bytes).map(|(message, _)| message)
    }
}

fn frame_layout(bytes: &[u8]) -> BusResult<(Endian, usize, usize)> {
    if bytes.len() < FIXED_HEADER_BYTES {
        return Err(DesktopBusError::Protocol("fixed header truncated"));
    }
    let endian = match bytes[0] {
        LITTLE_ENDIAN_CODE => Endian::Little,
        BIG_ENDIAN_CODE => Endian::Big,
        _ => return Err(DesktopBusError::Protocol("byte order")),
    };
    if bytes[3] != PROTOCOL_VERSION {
        return Err(DesktopBusError::Protocol("protocol version"));
    }
    let body = endian.word(
        bytes[ALIGN_WORD..ALIGN_WORD * 2]
            .try_into()
            .map_err(|_| DesktopBusError::Protocol("body length"))?,
    ) as usize;
    let headers = endian.word(
        bytes[FIXED_HEADER_BYTES - ALIGN_WORD..FIXED_HEADER_BYTES]
            .try_into()
            .map_err(|_| DesktopBusError::Protocol("header length"))?,
    ) as usize;
    if headers > MAX_DESKTOP_BUS_HEADER_BYTES {
        return Err(DesktopBusError::Limit("header length"));
    }
    let header_end = FIXED_HEADER_BYTES
        .checked_add(headers)
        .ok_or(DesktopBusError::Limit("header length"))?;
    let body_start = padded(header_end, ALIGN_CONTAINER)?;
    let total = body_start
        .checked_add(body)
        .ok_or(DesktopBusError::Limit("message length"))?;
    if total > MAX_DESKTOP_BUS_MESSAGE_BYTES {
        return Err(DesktopBusError::Limit("message length"));
    }
    Ok((endian, header_end, total))
}

fn decode_frame(bytes: &[u8]) -> BusResult<(BusMessage, usize)> {
    let (endian, header_end, total) = frame_layout(bytes)?;
    if bytes.len() != total {
        return Err(DesktopBusError::Protocol("frame length"));
    }
    let kind = BusMessageKind::from_code(bytes[1])?;
    let mut decoder = Decoder {
        bytes,
        offset: ALIGN_WORD * 2,
        end: header_end,
        endian,
        nodes: 0,
    };
    let serial = decoder.word()?;
    decoder.offset = FIXED_HEADER_BYTES;
    let mut message = BusMessage::new(kind, Vec::new());
    message.serial = serial;
    message.flags = bytes[2];
    let mut seen = [false; u8::MAX as usize + 1];
    let mut signature = String::new();
    while decoder.offset < header_end {
        decoder.align(ALIGN_CONTAINER)?;
        let code = decoder.byte()?;
        if code == 0 || seen[code as usize] {
            return Err(DesktopBusError::Protocol("duplicate/zero header field"));
        }
        seen[code as usize] = true;
        let value_kind = one_type(&decoder.string(true)?, false)?;
        let expected = match code {
            HEADER_PATH => Some(b'o'),
            HEADER_INTERFACE | HEADER_MEMBER | HEADER_ERROR_NAME | HEADER_DESTINATION
            | HEADER_SENDER => Some(b's'),
            HEADER_SIGNATURE => Some(b'g'),
            HEADER_REPLY_SERIAL | HEADER_UNIX_FDS => Some(b'u'),
            _ => None,
        };
        let Some(expected) = expected else {
            decoder.skip(&value_kind, 0)?;
            continue;
        };
        if !matches!(value_kind, WireType::Basic(actual) if actual == expected) {
            return Err(DesktopBusError::Protocol("header field type"));
        }
        let value = decoder.value(&value_kind, 0)?;
        match (code, value) {
            (HEADER_PATH, BusValue::ObjectPath(value)) => message.path = Some(value),
            (HEADER_INTERFACE, BusValue::String(value)) => message.interface = Some(value),
            (HEADER_MEMBER, BusValue::String(value)) => message.member = Some(value),
            (HEADER_ERROR_NAME, BusValue::String(value)) => message.error_name = Some(value),
            (HEADER_DESTINATION, BusValue::String(value)) => message.destination = Some(value),
            (HEADER_SENDER, BusValue::String(value)) => message.sender = Some(value),
            (HEADER_SIGNATURE, BusValue::Signature(value)) => signature = value,
            (HEADER_REPLY_SERIAL, BusValue::U32(value)) => message.reply_serial = Some(value),
            (HEADER_UNIX_FDS, BusValue::U32(0)) => {}
            (HEADER_UNIX_FDS, BusValue::U32(_)) => {
                return Err(DesktopBusError::UnsupportedType(b'h'));
            }
            _ => return Err(DesktopBusError::Protocol("header field value")),
        }
    }
    decoder.end = total;
    decoder.align(ALIGN_CONTAINER)?;
    for kind in parse_signature(&signature, false)? {
        if matches!(message.kind, BusMessageKind::Unknown(_)) {
            decoder.skip(&kind, 0)?;
        } else {
            supported_type(&kind)?;
            message.body.push(decoder.value(&kind, 0)?);
        }
    }
    if decoder.offset != total {
        return Err(DesktopBusError::Protocol("body signature/length"));
    }
    message.validate_headers(false)?;
    Ok((message, decoder.nodes))
}

struct PendingMessage {
    message: BusMessage,
    bytes: usize,
    nodes: usize,
}

/// Session connection for worker-owned blocking I/O: Unix/abstract addresses, EXTERNAL auth only.
/// Timeouts keep partial frames and cannot undo dispatch; no user callbacks run.
pub struct DesktopBusConnection {
    #[cfg(unix)]
    stream: Option<UnixStream>,
    #[cfg(unix)]
    input: Vec<u8>,
    pending: VecDeque<PendingMessage>,
    pending_bytes: usize,
    pending_nodes: usize,
    #[cfg(unix)]
    next_serial: Option<u32>,
    unique_name: String,
}

impl std::fmt::Debug for DesktopBusConnection {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DesktopBusConnection")
            .field("unique_name", &self.unique_name)
            .field("pending_messages", &self.pending.len())
            .finish_non_exhaustive()
    }
}

impl DesktopBusConnection {
    /// Connect, authenticate with the Unix identity and issue Hello; run on a worker. The native
    /// connect syscall itself is unbounded.
    pub fn connect_session() -> BusResult<Self> {
        #[cfg(not(unix))]
        {
            Err(DesktopBusError::UnsupportedPlatform)
        }
        #[cfg(unix)]
        {
            if let Ok(address) = std::env::var("DBUS_SESSION_BUS_ADDRESS") {
                if !address.trim().is_empty() {
                    return Self::connect_address_list(&address);
                }
            }
            if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR") {
                let bus_path = std::path::Path::new(&runtime_dir).join("bus");
                if bus_path.exists() {
                    let address = format!("unix:path={}", bus_path.to_string_lossy());
                    return Self::connect_address_list(&address);
                }
            }
            Err(DesktopBusError::Address(
                "DBUS_SESSION_BUS_ADDRESS absent and $XDG_RUNTIME_DIR/bus not found",
            ))
        }
    }

    /// Connect to an explicit address list in DBUS_SESSION_BUS_ADDRESS syntax, then authenticate
    /// and issue Hello as connect_session does; run on a worker.
    pub fn connect_address(address: &str) -> BusResult<Self> {
        #[cfg(not(unix))]
        {
            let _ = address;
            Err(DesktopBusError::UnsupportedPlatform)
        }
        #[cfg(unix)]
        {
            Self::connect_address_list(address)
        }
    }

    /// The system bus: DBUS_SYSTEM_BUS_ADDRESS, else the specification's default socket.
    pub fn connect_system() -> BusResult<Self> {
        #[cfg(not(unix))]
        {
            Err(DesktopBusError::UnsupportedPlatform)
        }
        #[cfg(unix)]
        {
            let address = std::env::var("DBUS_SYSTEM_BUS_ADDRESS")
                .ok()
                .filter(|address| !address.is_empty())
                .unwrap_or_else(|| SYSTEM_BUS_DEFAULT_ADDRESS.to_owned());
            Self::connect_address_list(&address)
        }
    }

    #[cfg(unix)]
    fn connect_address_list(address: &str) -> BusResult<Self> {
        if address.is_empty() || address.len() > MAX_ADDRESS_BYTES {
            return Err(DesktopBusError::Address("bus address length"));
        }
        let alternatives: Vec<_> = address.split(';').collect();
        if alternatives.len() > MAX_ADDRESS_ALTERNATIVES {
            return Err(DesktopBusError::Limit("address alternatives"));
        }
        let deadline = Instant::now() + DESKTOP_BUS_TIMEOUT;
        let mut last = DesktopBusError::UnsupportedAddress;
        for alternative in alternatives {
            if Instant::now() >= deadline {
                return Err(timeout(None, false));
            }
            let (mut stream, guid) = match connect_address(alternative) {
                Ok(result) => result,
                Err(error) => {
                    last = error;
                    continue;
                }
            };
            if let Err(error) = authenticate(&mut stream, deadline, guid.as_deref()) {
                last = error;
                continue;
            }
            let mut connection = Self {
                stream: Some(stream),
                input: Vec::new(),
                pending: VecDeque::new(),
                pending_bytes: 0,
                pending_nodes: 0,
                next_serial: Some(1),
                unique_name: String::new(),
            };
            let remaining = deadline.saturating_duration_since(Instant::now());
            let hello = connection.call_timeout(
                BUS_DESTINATION,
                BUS_PATH,
                BUS_INTERFACE,
                "Hello",
                Vec::new(),
                remaining,
            )?;
            let hello = expect_return(hello)?;
            match hello.body.as_slice() {
                [BusValue::String(name)] if name.starts_with(':') && bus_name_valid(name) => {
                    connection.unique_name = name.clone();
                    return Ok(connection);
                }
                _ => return Err(DesktopBusError::Protocol("Hello unique name")),
            }
        }
        Err(last)
    }

    pub fn unique_name(&self) -> &str {
        &self.unique_name
    }

    pub fn take_pending(&mut self) -> Vec<BusMessage> {
        self.pending_bytes = 0;
        self.pending_nodes = 0;
        self.pending
            .drain(..)
            .map(|pending| pending.message)
            .collect()
    }

    /// Send with a fresh nonreused serial and bounded deadline; caller serial/sender are replaced.
    /// Partial-write failure closes the transport and leaves the effect uncertain.
    pub fn send(&mut self, message: BusMessage) -> BusResult<u32> {
        self.send_deadline(message, Instant::now() + DESKTOP_BUS_TIMEOUT)
    }

    fn send_deadline(&mut self, mut message: BusMessage, deadline: Instant) -> BusResult<u32> {
        #[cfg(not(unix))]
        {
            let _ = (message, deadline);
            Err(DesktopBusError::UnsupportedPlatform)
        }
        #[cfg(unix)]
        {
            if self.stream.is_none() {
                return Err(DesktopBusError::Closed);
            }
            let serial = self.next_serial.ok_or(DesktopBusError::SerialExhausted)?;
            message.serial = serial;
            message.sender = None;
            let bytes = message.encode()?;
            self.next_serial = serial.checked_add(1);
            if let Err(error) = write_deadline(
                self.stream.as_mut().expect("checked transport"),
                &bytes,
                deadline,
                Some(serial),
            ) {
                self.stream.take();
                return Err(error);
            }
            Ok(serial)
        }
    }

    /// Call with the default deadline, retaining unrelated messages; error replies return as Error.
    /// Well-known names resolve to the unique owner (not activated); owner changes can race.
    pub fn call(
        &mut self,
        destination: &str,
        path: &str,
        interface: &str,
        member: &str,
        body: Vec<BusValue>,
    ) -> BusResult<BusMessage> {
        self.call_timeout(
            destination,
            path,
            interface,
            member,
            body,
            DESKTOP_BUS_TIMEOUT,
        )
    }

    /// Call under one write/reply deadline; unrelated messages stay bounded and ordered.
    /// No incoming method is serviced inline; use send/receive for reentry.
    pub fn call_timeout(
        &mut self,
        destination: &str,
        path: &str,
        interface: &str,
        member: &str,
        body: Vec<BusValue>,
        timeout_duration: Duration,
    ) -> BusResult<BusMessage> {
        let deadline = operation_deadline(timeout_duration)?;
        if timeout_duration.is_zero() {
            return Err(timeout(None, false));
        }
        if !bus_name_valid(destination) {
            return Err(DesktopBusError::Protocol("destination name"));
        }
        let owner;
        let destination = if destination != BUS_DESTINATION && !destination.starts_with(':') {
            let message = self.call_deadline(
                BUS_DESTINATION,
                BUS_PATH,
                BUS_INTERFACE,
                "GetNameOwner",
                vec![BusValue::String(destination.to_owned())],
                deadline,
            )?;
            let message = expect_return(message)?;
            owner = owner_reply(&message)?;
            owner.as_str()
        } else {
            destination
        };
        self.call_deadline(destination, path, interface, member, body, deadline)
    }

    fn call_deadline(
        &mut self,
        destination: &str,
        path: &str,
        interface: &str,
        member: &str,
        body: Vec<BusValue>,
        deadline: Instant,
    ) -> BusResult<BusMessage> {
        let mut request = BusMessage::new(BusMessageKind::MethodCall, body);
        request.destination = Some(destination.to_owned());
        request.path = Some(path.to_owned());
        request.interface = Some(interface.to_owned());
        request.member = Some(member.to_owned());
        let serial = self.send_deadline(request, deadline)?;
        loop {
            if Instant::now() >= deadline {
                return Err(timeout(Some(serial), true));
            }
            let Some(pending) = self
                .read_message(deadline, false)
                .map_err(|cause| awaiting_reply_error(serial, cause))?
            else {
                return Err(timeout(Some(serial), true));
            };
            let message = &pending.message;
            let matches_reply = matches!(
                message.kind,
                BusMessageKind::MethodReturn | BusMessageKind::Error
            ) && message.reply_serial == Some(serial)
                && (self.unique_name.is_empty()
                    || message.destination.as_deref() == Some(self.unique_name.as_str()))
                && (message.sender.as_deref() == Some(destination)
                    || (destination != BUS_DESTINATION
                        && message.kind == BusMessageKind::Error
                        && message.sender.as_deref() == Some(BUS_DESTINATION)));
            if matches_reply {
                return Ok(pending.message);
            }
            self.queue_pending(pending)
                .map_err(|cause| awaiting_reply_error(serial, cause))?;
        }
    }

    fn queue_pending(&mut self, pending: PendingMessage) -> BusResult<()> {
        let bytes = self.pending_bytes.checked_add(pending.bytes);
        let nodes = self.pending_nodes.checked_add(pending.nodes);
        if self.pending.len() == MAX_DESKTOP_BUS_PENDING_MESSAGES
            || bytes.is_none_or(|count| count > MAX_DESKTOP_BUS_PENDING_BYTES)
            || nodes.is_none_or(|count| count > MAX_DESKTOP_BUS_VALUES)
        {
            return Err(DesktopBusError::PendingOverflow(Box::new(pending.message)));
        }
        self.pending_bytes = bytes.expect("checked pending bytes");
        self.pending_nodes = nodes.expect("checked pending nodes");
        self.pending.push_back(pending);
        Ok(())
    }

    /// Receive a retained message first, else wait for one frame; zero is a nonblocking check.
    /// Timeout returns None keeping any partial frame; malformed wire closes the transport.
    pub fn receive(&mut self, timeout_duration: Duration) -> BusResult<Option<BusMessage>> {
        let deadline = operation_deadline(timeout_duration)?;
        if let Some(pending) = self.pending.pop_front() {
            self.pending_bytes -= pending.bytes;
            self.pending_nodes -= pending.nodes;
            return Ok(Some(pending.message));
        }
        self.read_message(deadline, timeout_duration.is_zero())
            .map(|message| message.map(|pending| pending.message))
    }

    fn read_message(
        &mut self,
        deadline: Instant,
        immediate: bool,
    ) -> BusResult<Option<PendingMessage>> {
        #[cfg(not(unix))]
        {
            let _ = (deadline, immediate);
            Err(DesktopBusError::UnsupportedPlatform)
        }
        #[cfg(unix)]
        {
            let stream = self.stream.as_mut().ok_or(DesktopBusError::Closed)?;
            if immediate {
                stream.set_nonblocking(true).map_err(io_error)?;
            }
            let result = read_framed(stream, &mut self.input, deadline, immediate);
            if immediate {
                if let Err(source) = stream.set_nonblocking(false) {
                    self.stream.take();
                    return Err(io_error(source));
                }
            }
            match result {
                Err(error) => {
                    self.stream.take();
                    Err(error)
                }
                Ok(result) => Ok(result),
            }
        }
    }

    /// Reply to an owned incoming method after caller dispatch, never a signal or
    /// NO_REPLY_EXPECTED call. Source serial/name are validated before sending.
    pub fn reply(&mut self, request: &BusMessage, body: Vec<BusValue>) -> BusResult<u32> {
        let message = response(request, BusMessageKind::MethodReturn, body)?;
        self.send(message)
    }

    pub fn reply_error(
        &mut self,
        request: &BusMessage,
        error_name: &str,
        body: Vec<BusValue>,
    ) -> BusResult<u32> {
        let mut message = response(request, BusMessageKind::Error, body)?;
        message.error_name = Some(error_name.to_owned());
        self.send(message)
    }

    pub fn signal(
        &mut self,
        path: &str,
        interface: &str,
        member: &str,
        body: Vec<BusValue>,
    ) -> BusResult<u32> {
        let mut message = BusMessage::new(BusMessageKind::Signal, body);
        message.path = Some(path.to_owned());
        message.interface = Some(interface.to_owned());
        message.member = Some(member.to_owned());
        self.send(message)
    }

    /// Request a well-known name using the protocol's three supported flag bits.
    /// Returns the daemon's result code 1..4; no code implies tray presentation.
    pub fn request_name(&mut self, name: &str, flags: u32) -> BusResult<u32> {
        if !bus_name_valid(name) || name.starts_with(':') || flags & !REQUEST_NAME_FLAGS != 0 {
            return Err(DesktopBusError::Protocol("RequestName arguments"));
        }
        let message = expect_return(self.call(
            BUS_DESTINATION,
            BUS_PATH,
            BUS_INTERFACE,
            "RequestName",
            vec![BusValue::String(name.to_owned()), BusValue::U32(flags)],
        )?)?;
        match message.body.as_slice() {
            [BusValue::U32(result)]
                if (REQUEST_NAME_FIRST_RESULT..=REQUEST_NAME_LAST_RESULT).contains(result) =>
            {
                Ok(*result)
            }
            _ => Err(DesktopBusError::Protocol("RequestName result")),
        }
    }

    /// Install one bounded caller-selected daemon match rule. The daemon validates
    /// grammar/policy; this operation does not dispatch any received callbacks.
    pub fn add_match(&mut self, rule: &str) -> BusResult<()> {
        if rule.len() > MAX_MATCH_RULE_BYTES {
            return Err(DesktopBusError::Limit("match rule length"));
        }
        let message = expect_return(self.call(
            BUS_DESTINATION,
            BUS_PATH,
            BUS_INTERFACE,
            "AddMatch",
            vec![BusValue::String(rule.to_owned())],
        )?)?;
        if !message.body.is_empty() {
            return Err(DesktopBusError::Protocol("AddMatch result"));
        }
        Ok(())
    }

    /// Observe the daemon's current unique owner. This is a snapshot, not a lease;
    /// consumers must observe NameOwnerChanged and invalidate scoped service IDs.
    pub fn get_name_owner(&mut self, name: &str) -> BusResult<String> {
        if !bus_name_valid(name) {
            return Err(DesktopBusError::Protocol("owner-query name"));
        }
        let message = expect_return(self.call(
            BUS_DESTINATION,
            BUS_PATH,
            BUS_INTERFACE,
            "GetNameOwner",
            vec![BusValue::String(name.to_owned())],
        )?)?;
        owner_reply(&message)
    }
}

fn operation_deadline(duration: Duration) -> BusResult<Instant> {
    if duration > MAX_DESKTOP_BUS_TIMEOUT {
        return Err(DesktopBusError::Limit("operation timeout"));
    }
    Instant::now()
        .checked_add(duration)
        .ok_or(DesktopBusError::Limit("deadline overflow"))
}

fn timeout(serial: Option<u32>, effect_indeterminate: bool) -> DesktopBusError {
    DesktopBusError::Timeout {
        serial,
        effect_indeterminate,
    }
}

fn awaiting_reply_error(serial: u32, cause: DesktopBusError) -> DesktopBusError {
    match cause {
        DesktopBusError::Io { source, .. } => DesktopBusError::Io {
            source,
            effect_indeterminate: true,
        },
        DesktopBusError::Timeout { .. } => timeout(Some(serial), true),
        cause => DesktopBusError::ReplyUncertain {
            serial,
            cause: Box::new(cause),
        },
    }
}

#[cfg(unix)]
fn io_error(source: std::io::Error) -> DesktopBusError {
    DesktopBusError::Io {
        source,
        effect_indeterminate: false,
    }
}

fn expect_return(message: BusMessage) -> BusResult<BusMessage> {
    match message.kind {
        BusMessageKind::MethodReturn => Ok(message),
        BusMessageKind::Error => Err(DesktopBusError::RemoteError(Box::new(message))),
        _ => Err(DesktopBusError::Protocol("expected method return")),
    }
}

fn owner_reply(message: &BusMessage) -> BusResult<String> {
    match message.body.as_slice() {
        [BusValue::String(name)] if name.starts_with(':') && bus_name_valid(name) => {
            Ok(name.clone())
        }
        _ => Err(DesktopBusError::Protocol("GetNameOwner result")),
    }
}

fn response(
    request: &BusMessage,
    kind: BusMessageKind,
    body: Vec<BusValue>,
) -> BusResult<BusMessage> {
    if request.kind != BusMessageKind::MethodCall
        || request.flags & BUS_NO_REPLY_EXPECTED != 0
        || request.serial == 0
    {
        return Err(DesktopBusError::Protocol("request does not permit reply"));
    }
    let sender = request
        .sender
        .as_ref()
        .filter(|name| {
            bus_name_valid(name) && (name.starts_with(':') || name.as_str() == BUS_DESTINATION)
        })
        .ok_or(DesktopBusError::Protocol("request source identity"))?;
    let mut message = BusMessage::new(kind, body);
    message.reply_serial = Some(request.serial);
    message.destination = Some(sender.clone());
    Ok(message)
}

#[cfg(unix)]
fn connect_address(address: &str) -> BusResult<(UnixStream, Option<String>)> {
    use std::os::unix::ffi::OsStrExt;
    let Some(fields) = address.strip_prefix("unix:") else {
        return Err(DesktopBusError::UnsupportedAddress);
    };
    let mut path = None;
    let mut abstract_name = None;
    let mut guid = None;
    let mut seen = Vec::new();
    for field in fields.split(',') {
        let (key, value) = field
            .split_once('=')
            .ok_or(DesktopBusError::Address("address field"))?;
        if key.is_empty() || seen.contains(&key) {
            return Err(DesktopBusError::Address("duplicate/empty address key"));
        }
        seen.push(key);
        let value = address_value(value)?;
        match key {
            "path" => path = Some(value),
            "abstract" => abstract_name = Some(value),
            "guid" => {
                let value =
                    String::from_utf8(value).map_err(|_| DesktopBusError::Address("GUID text"))?;
                if !valid_guid(&value) {
                    return Err(DesktopBusError::Address("GUID"));
                }
                guid = Some(value);
            }
            "dir" | "tmpdir" | "runtime" => return Err(DesktopBusError::UnsupportedAddress),
            _ => {}
        }
    }
    let stream = match (path, abstract_name) {
        (Some(path), None) if !path.is_empty() && !path.contains(&0) => {
            UnixStream::connect(std::ffi::OsStr::from_bytes(&path)).map_err(io_error)?
        }
        (None, Some(name)) if !name.is_empty() && !name.contains(&0) => {
            #[cfg(target_os = "linux")]
            {
                use std::os::linux::net::SocketAddrExt;
                let address =
                    std::os::unix::net::SocketAddr::from_abstract_name(name).map_err(io_error)?;
                UnixStream::connect_addr(&address).map_err(io_error)?
            }
            #[cfg(not(target_os = "linux"))]
            {
                return Err(DesktopBusError::UnsupportedAddress);
            }
        }
        _ => {
            return Err(DesktopBusError::Address(
                "exactly one nonempty Unix endpoint required",
            ));
        }
    };
    Ok((stream, guid))
}

#[cfg(unix)]
fn address_value(value: &str) -> BusResult<Vec<u8>> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'%' {
            let pair = bytes
                .get(index + 1..index + ADDRESS_ESCAPE_BYTES)
                .ok_or(DesktopBusError::Address("percent escape"))?;
            let high = (pair[0] as char)
                .to_digit(HEX_RADIX)
                .ok_or(DesktopBusError::Address("percent escape"))?;
            let low = (pair[1] as char)
                .to_digit(HEX_RADIX)
                .ok_or(DesktopBusError::Address("percent escape"))?;
            decoded.push((high * HEX_RADIX + low) as u8);
            index += ADDRESS_ESCAPE_BYTES;
        } else if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'/' | b'.' | b'*') {
            decoded.push(byte);
            index += 1;
        } else {
            return Err(DesktopBusError::Address("unescaped address byte"));
        }
    }
    Ok(decoded)
}

#[cfg(unix)]
fn valid_guid(guid: &str) -> bool {
    guid.len() == GUID_BYTES && guid.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(unix)]
fn authenticate(
    stream: &mut UnixStream,
    deadline: Instant,
    expected_guid: Option<&str>,
) -> BusResult<()> {
    // RFC 4422 A.1 permits an empty authorization identity; omitted initial DATA elicits one empty
    // challenge and no UID is guessed. https://datatracker.ietf.org/doc/html/rfc4422#appendix-A
    write_deadline(stream, b"\0AUTH EXTERNAL\r\n", deadline, None)?;
    let mut line = auth_line(stream, deadline)?;
    if line == "DATA" || line == "DATA " {
        write_deadline(stream, b"DATA\r\n", deadline, None)?;
        line = auth_line(stream, deadline)?;
    }
    let guid = line
        .strip_prefix("OK ")
        .filter(|guid| valid_guid(guid))
        .ok_or_else(|| DesktopBusError::Authentication(line.clone()))?;
    if expected_guid.is_some_and(|expected| !expected.eq_ignore_ascii_case(guid)) {
        return Err(DesktopBusError::Authentication(
            "server GUID differs from explicit address".to_owned(),
        ));
    }
    write_deadline(stream, b"BEGIN\r\n", deadline, None)
}

#[cfg(unix)]
fn auth_line(stream: &mut UnixStream, deadline: Instant) -> BusResult<String> {
    let mut line = Vec::new();
    while line.len() < MAX_AUTH_LINE_BYTES {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(timeout(None, false));
        }
        stream.set_read_timeout(Some(left)).map_err(io_error)?;
        let mut byte = [0];
        match stream.read(&mut byte) {
            Ok(0) => return Err(DesktopBusError::Closed),
            Ok(_) => {
                if byte[0] == 0 || !byte[0].is_ascii() {
                    return Err(DesktopBusError::Authentication(
                        "non-ASCII auth line".to_owned(),
                    ));
                }
                line.push(byte[0]);
                if byte[0] == b'\n' {
                    if !line.ends_with(b"\r\n") {
                        return Err(DesktopBusError::Authentication(
                            "auth line ending".to_owned(),
                        ));
                    }
                    line.truncate(line.len() - AUTH_LINE_END_BYTES);
                    return String::from_utf8(line)
                        .map_err(|_| DesktopBusError::Authentication("auth text".to_owned()));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return Err(timeout(None, false));
            }
            Err(error) => return Err(io_error(error)),
        }
    }
    Err(DesktopBusError::Limit("auth line length"))
}

#[cfg(unix)]
fn write_deadline(
    stream: &mut UnixStream,
    bytes: &[u8],
    deadline: Instant,
    serial: Option<u32>,
) -> BusResult<()> {
    let mut written = 0;
    while written < bytes.len() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(timeout(serial, written != 0));
        }
        stream
            .set_write_timeout(Some(left))
            .map_err(|source| DesktopBusError::Io {
                source,
                effect_indeterminate: written != 0,
            })?;
        match stream.write(&bytes[written..]) {
            Ok(0) => {
                return Err(DesktopBusError::Io {
                    source: std::io::Error::new(
                        std::io::ErrorKind::WriteZero,
                        "D-Bus write returned zero",
                    ),
                    effect_indeterminate: written != 0,
                });
            }
            Ok(count) => written += count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return Err(timeout(serial, written != 0));
            }
            Err(source) => {
                return Err(DesktopBusError::Io {
                    source,
                    effect_indeterminate: written != 0,
                });
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn read_framed(
    stream: &mut UnixStream,
    input: &mut Vec<u8>,
    deadline: Instant,
    immediate: bool,
) -> BusResult<Option<PendingMessage>> {
    let mut ignored = 0;
    let mut immediate_reads = 0;
    loop {
        let desired = if input.len() < FIXED_HEADER_BYTES {
            FIXED_HEADER_BYTES
        } else {
            frame_layout(input)?.2
        };
        if input.len() == desired && desired >= FIXED_HEADER_BYTES {
            let (message, nodes) = decode_frame(input)?;
            let bytes = input.len();
            input.clear();
            if !matches!(message.kind, BusMessageKind::Unknown(_)) {
                return Ok(Some(PendingMessage {
                    message,
                    bytes,
                    nodes,
                }));
            }
            ignored += 1;
            if ignored == MAX_IGNORED_MESSAGES {
                return if immediate {
                    Ok(None)
                } else {
                    Err(DesktopBusError::Limit("ignored message budget"))
                };
            }
            continue;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if !immediate && left.is_zero() {
            return Ok(None);
        }
        if immediate {
            if immediate_reads == MAX_DESKTOP_BUS_IMMEDIATE_READS {
                return Ok(None);
            }
            immediate_reads += 1;
        }
        if !immediate {
            stream.set_read_timeout(Some(left)).map_err(io_error)?;
        }
        let wanted = (desired - input.len()).min(IO_CHUNK_BYTES);
        let mut scratch = [0; IO_CHUNK_BYTES];
        match stream.read(&mut scratch[..wanted]) {
            Ok(0) => return Err(DesktopBusError::Closed),
            Ok(count) => input.extend_from_slice(&scratch[..count]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(io_error(error)),
        }
    }
}
