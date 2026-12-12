//! Module: hex_toolkit.variant
//! Purpose: Own typed action values and variant text parsing/formatting.
//! Created: 2026-11-07
//! Architecture: Immutable Rust values cross action callbacks through ordinary
//! owned targets. Parsing stages syntax, infers homogeneous container types, then
//! resolves values without invoking callbacks or loading GLib. This is text/value
//! support, not GVariant binary serialization or a native object binding.
//! Provenance: GLib GVariant Text Format and GVariantType public specifications;
//! Ryan Lortie and GLib contributors, LGPL-2.1-or-later. Independently written Rust.

use std::fmt;

pub const MAX_VARIANT_DEPTH: usize = 64;
pub const MAX_VARIANT_TYPE_BYTES: usize = 255;
const UNICODE_SHORT_ESCAPE_DIGITS: usize = 4;
const UNICODE_LONG_ESCAPE_DIGITS: usize = 8;
const BYTE_ESCAPE_DIGITS: usize = 3;
const OCTAL_RADIX: u32 = 8;
const HEX_RADIX: u32 = 16;
const DECIMAL_RADIX: u32 = 10;
const HEX_DIGIT_BITS: u32 = u8::BITS / 2;
const DOUBLE_FRACTION_BITS: u32 = f64::MANTISSA_DIGITS - 1;
const DOUBLE_FRACTION_MASK: u64 = (1_u64 << DOUBLE_FRACTION_BITS) - 1;
const DOUBLE_SIGN_MASK: u64 = 1_u64 << (u64::BITS - 1);
const DOUBLE_MAX_BINARY_EXPONENT: i32 = f64::MAX_EXP - 1;
const DOUBLE_MIN_NORMAL_EXPONENT: i32 = f64::MIN_EXP - 1;
const DOUBLE_MIN_SUBNORMAL_EXPONENT: i32 = DOUBLE_MIN_NORMAL_EXPONENT - DOUBLE_FRACTION_BITS as i32;
// Saturated exponents stay far beyond any representable shift without i64 overflow.
const NUMERIC_EXPONENT_CLAMP: i64 = 1 << 60;
const DECIMAL_BINARY_DENOMINATOR_FACTOR: u16 = DECIMAL_RADIX as u16 / 2;
const PRETTY_DOUBLE_SIGNIFICANT_DIGITS: usize = 17;
const PRETTY_DOUBLE_FIXED_MIN_EXPONENT: i32 = -4;
const PRETTY_DOUBLE_EXPONENT_WIDTH: usize = 2;
const PRETTY_BYTE_HEX_WIDTH: usize = (u8::BITS / HEX_DIGIT_BITS) as usize;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VariantBasicType {
    Boolean,
    Byte,
    Int16,
    Uint16,
    Int32,
    Uint32,
    Int64,
    Uint64,
    Handle,
    Double,
    String,
    ObjectPath,
    Signature,
}

impl VariantBasicType {
    pub const fn code(self) -> char {
        match self {
            Self::Boolean => 'b',
            Self::Byte => 'y',
            Self::Int16 => 'n',
            Self::Uint16 => 'q',
            Self::Int32 => 'i',
            Self::Uint32 => 'u',
            Self::Int64 => 'x',
            Self::Uint64 => 't',
            Self::Handle => 'h',
            Self::Double => 'd',
            Self::String => 's',
            Self::ObjectPath => 'o',
            Self::Signature => 'g',
        }
    }

    fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            b'b' => Self::Boolean,
            b'y' => Self::Byte,
            b'n' => Self::Int16,
            b'q' => Self::Uint16,
            b'i' => Self::Int32,
            b'u' => Self::Uint32,
            b'x' => Self::Int64,
            b't' => Self::Uint64,
            b'h' => Self::Handle,
            b'd' => Self::Double,
            b's' => Self::String,
            b'o' => Self::ObjectPath,
            b'g' => Self::Signature,
            _ => return None,
        })
    }

    fn keyword(word: &str) -> Option<Self> {
        Some(match word {
            "boolean" => Self::Boolean,
            "byte" => Self::Byte,
            "int16" => Self::Int16,
            "uint16" => Self::Uint16,
            "int32" => Self::Int32,
            "uint32" => Self::Uint32,
            "int64" => Self::Int64,
            "uint64" => Self::Uint64,
            "handle" => Self::Handle,
            "double" => Self::Double,
            "string" => Self::String,
            "objectpath" => Self::ObjectPath,
            "signature" => Self::Signature,
            _ => return None,
        })
    }

    fn numeric(self) -> bool {
        matches!(
            self,
            Self::Byte
                | Self::Int16
                | Self::Uint16
                | Self::Int32
                | Self::Uint32
                | Self::Int64
                | Self::Uint64
                | Self::Handle
                | Self::Double
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VariantType {
    Basic(VariantBasicType),
    Array(Box<VariantType>),
    Tuple(Vec<VariantType>),
    DictEntry(Box<VariantType>, Box<VariantType>),
    Maybe(Box<VariantType>),
    Variant,
}

impl VariantType {
    // Publicly built types must keep basic dictionary keys and bounded nesting.
    fn validate(&self, depth: usize) -> Result<(), VariantTextError> {
        if depth >= MAX_VARIANT_DEPTH {
            return Err(error(0, VariantTextErrorKind::Depth));
        }
        match self {
            Self::Array(child) | Self::Maybe(child) => child.validate(depth + 1),
            Self::Tuple(children) => children
                .iter()
                .try_for_each(|child| child.validate(depth + 1)),
            Self::DictEntry(key, value) => {
                if !matches!(key.as_ref(), Self::Basic(_)) {
                    return Err(error(0, VariantTextErrorKind::InvalidType));
                }
                value.validate(depth + 1)
            }
            _ => Ok(()),
        }
    }

    pub fn parse(text: &str) -> Result<Self, VariantTextError> {
        if text.len() > MAX_VARIANT_TYPE_BYTES {
            return Err(error(
                MAX_VARIANT_TYPE_BYTES,
                VariantTextErrorKind::InvalidType,
            ));
        }
        let mut offset = 0;
        let result = parse_type(text.as_bytes(), &mut offset, 0)?;
        if offset != text.len() {
            return Err(error(offset, VariantTextErrorKind::InvalidType));
        }
        Ok(result)
    }

    pub fn signature(&self) -> String {
        let mut text = String::new();
        self.write_signature(&mut text);
        text
    }

    fn write_signature(&self, text: &mut String) {
        match self {
            Self::Basic(kind) => text.push(kind.code()),
            Self::Variant => text.push('v'),
            Self::Array(child) | Self::Maybe(child) => {
                text.push(if matches!(self, Self::Array(_)) {
                    'a'
                } else {
                    'm'
                });
                child.write_signature(text);
            }
            Self::Tuple(children) => {
                text.push('(');
                for child in children {
                    child.write_signature(text);
                }
                text.push(')');
            }
            Self::DictEntry(key, value) => {
                text.push('{');
                key.write_signature(text);
                value.write_signature(text);
                text.push('}');
            }
        }
    }
}

fn parse_type(
    bytes: &[u8],
    offset: &mut usize,
    depth: usize,
) -> Result<VariantType, VariantTextError> {
    if depth >= MAX_VARIANT_DEPTH {
        return Err(error(*offset, VariantTextErrorKind::Depth));
    }
    let code = *bytes
        .get(*offset)
        .ok_or_else(|| error(*offset, VariantTextErrorKind::InvalidType))?;
    *offset += 1;
    if let Some(basic) = VariantBasicType::from_code(code) {
        return Ok(VariantType::Basic(basic));
    }
    Ok(match code {
        b'v' => VariantType::Variant,
        b'a' | b'm' => {
            let child = Box::new(parse_type(bytes, offset, depth + 1)?);
            if code == b'a' {
                VariantType::Array(child)
            } else {
                VariantType::Maybe(child)
            }
        }
        b'(' => {
            let mut children = Vec::new();
            while bytes.get(*offset) != Some(&b')') {
                children.push(parse_type(bytes, offset, depth + 1)?);
            }
            *offset += 1;
            VariantType::Tuple(children)
        }
        b'{' => {
            let key = parse_type(bytes, offset, depth + 1)?;
            if !matches!(key, VariantType::Basic(_)) {
                return Err(error(*offset, VariantTextErrorKind::InvalidType));
            }
            let value = parse_type(bytes, offset, depth + 1)?;
            if bytes.get(*offset) != Some(&b'}') {
                return Err(error(*offset, VariantTextErrorKind::InvalidType));
            }
            *offset += 1;
            VariantType::DictEntry(Box::new(key), Box::new(value))
        }
        _ => return Err(error(*offset - 1, VariantTextErrorKind::InvalidType)),
    })
}

// Container types retain empty-array/maybe authority and dictionary order.
// Float values preserve IEEE bits, including signed zero and nonfinite values.
#[derive(Clone, Debug, PartialEq)]
pub enum VariantValue {
    Boolean(bool),
    Byte(u8),
    Int16(i16),
    Uint16(u16),
    Int32(i32),
    Uint32(u32),
    Int64(i64),
    Uint64(u64),
    Handle(i32),
    Double(f64),
    String(String),
    ObjectPath(String),
    Signature(String),
    Array {
        element_type: VariantType,
        values: Vec<VariantValue>,
    },
    Tuple(Vec<VariantValue>),
    DictEntry(Box<VariantValue>, Box<VariantValue>),
    Maybe {
        element_type: VariantType,
        value: Option<Box<VariantValue>>,
    },
    Variant(Box<VariantValue>),
}

impl VariantValue {
    // Action binding no-op detection compares canonical typed bits, not f64 equality.
    pub(crate) fn equivalent(&self, other: &Self) -> bool {
        self.equivalent_inner(other, false)
    }

    pub(crate) fn text_equivalent(&self, other: &Self) -> bool {
        self.equivalent_inner(other, true)
    }

    fn equivalent_inner(&self, other: &Self, text_identity: bool) -> bool {
        use VariantValue as V;
        let all = |left: &[V], right: &[V]| {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(a, b)| a.equivalent_inner(b, text_identity))
        };
        match (self, other) {
            (V::Double(a), V::Double(b)) => {
                a.to_bits() == b.to_bits()
                    || text_identity
                        && a.is_nan()
                        && b.is_nan()
                        && a.is_sign_negative() == b.is_sign_negative()
            }
            (
                V::Array {
                    element_type: a,
                    values: left,
                },
                V::Array {
                    element_type: b,
                    values: right,
                },
            ) => a == b && all(left, right),
            (V::Tuple(left), V::Tuple(right)) => all(left, right),
            (V::DictEntry(ak, av), V::DictEntry(bk, bv)) => {
                ak.equivalent_inner(bk, text_identity) && av.equivalent_inner(bv, text_identity)
            }
            (
                V::Maybe {
                    element_type: a,
                    value: left,
                },
                V::Maybe {
                    element_type: b,
                    value: right,
                },
            ) => {
                a == b
                    && match (left, right) {
                        (None, None) => true,
                        (Some(a), Some(b)) => a.equivalent_inner(b, text_identity),
                        _ => false,
                    }
            }
            (V::Variant(a), V::Variant(b)) => a.equivalent_inner(b, text_identity),
            (a, b) => a == b,
        }
    }

    pub fn value_type(&self) -> VariantType {
        use VariantBasicType as B;
        let basic = match self {
            Self::Boolean(_) => B::Boolean,
            Self::Byte(_) => B::Byte,
            Self::Int16(_) => B::Int16,
            Self::Uint16(_) => B::Uint16,
            Self::Int32(_) => B::Int32,
            Self::Uint32(_) => B::Uint32,
            Self::Int64(_) => B::Int64,
            Self::Uint64(_) => B::Uint64,
            Self::Handle(_) => B::Handle,
            Self::Double(_) => B::Double,
            Self::String(_) => B::String,
            Self::ObjectPath(_) => B::ObjectPath,
            Self::Signature(_) => B::Signature,
            Self::Array { element_type, .. } => {
                return VariantType::Array(Box::new(element_type.clone()));
            }
            Self::Maybe { element_type, .. } => {
                return VariantType::Maybe(Box::new(element_type.clone()));
            }
            Self::Tuple(values) => {
                return VariantType::Tuple(values.iter().map(Self::value_type).collect());
            }
            Self::DictEntry(key, value) => {
                return VariantType::DictEntry(
                    Box::new(key.value_type()),
                    Box::new(value.value_type()),
                );
            }
            Self::Variant(_) => return VariantType::Variant,
        };
        VariantType::Basic(basic)
    }

    // Publicly constructed trees must satisfy the same type rules as text inputs
    // before they enter an action key or a text formatter.
    pub fn checked_type(&self) -> Result<VariantType, VariantTextError> {
        self.checked_type_at(0)
    }

    fn checked_type_at(&self, depth: usize) -> Result<VariantType, VariantTextError> {
        if depth >= MAX_VARIANT_DEPTH {
            return Err(error(0, VariantTextErrorKind::Depth));
        }
        let child = |value: &Self| value.checked_type_at(depth + 1);
        let kind = match self {
            Self::String(text) | Self::ObjectPath(text) | Self::Signature(text) => {
                if text.contains('\0') {
                    return Err(error(0, VariantTextErrorKind::EmbeddedNul));
                }
                if matches!(self, Self::ObjectPath(_)) && !valid_object_path(text) {
                    return Err(error(0, VariantTextErrorKind::InvalidObjectPath));
                }
                if matches!(self, Self::Signature(_)) && !valid_bus_signature(text) {
                    return Err(error(0, VariantTextErrorKind::InvalidSignature));
                }
                self.value_type()
            }
            Self::Array {
                element_type,
                values,
            } => {
                for value in values {
                    if child(value)? != *element_type {
                        return Err(error(0, VariantTextErrorKind::TypeConflict));
                    }
                }
                VariantType::Array(Box::new(element_type.clone()))
            }
            Self::Maybe {
                element_type,
                value,
            } => {
                if let Some(value) = value {
                    if child(value)? != *element_type {
                        return Err(error(0, VariantTextErrorKind::TypeConflict));
                    }
                }
                VariantType::Maybe(Box::new(element_type.clone()))
            }
            Self::Tuple(values) => {
                VariantType::Tuple(values.iter().map(child).collect::<Result<_, _>>()?)
            }
            Self::DictEntry(key, value) => {
                VariantType::DictEntry(Box::new(child(key)?), Box::new(child(value)?))
            }
            Self::Variant(value) => {
                child(value)?;
                VariantType::Variant
            }
            _ => self.value_type(),
        };
        kind.validate(depth)?;
        Ok(kind)
    }

    /// Produce explicitly typed variant text. This is a parseable representation,
    /// not GLib's optional pretty-print spelling or binary ABI.
    pub fn to_text(&self) -> Result<String, VariantTextError> {
        self.checked_type()?;
        let mut writer = VariantTextWriter {
            text: String::new(),
        };
        writer.value(self, true);
        Ok(writer.text)
    }

    /// GTK action keys use the typed GLib pretty-print form: first-element
    /// annotations, bytestring shorthand and locale-independent 17-digit doubles.
    pub fn to_canonical_text(&self) -> Result<String, VariantTextError> {
        self.checked_type()?;
        let mut writer = VariantTextWriter {
            text: String::new(),
        };
        writer.pretty_value(self, true);
        Ok(writer.text)
    }

    pub fn parse(text: &str) -> Result<Self, VariantTextError> {
        Self::parse_as(text, None)
    }

    pub fn parse_as(text: &str, expected: Option<&VariantType>) -> Result<Self, VariantTextError> {
        if let Some(offset) = text.bytes().position(|byte| byte == 0) {
            return Err(error(offset, VariantTextErrorKind::EmbeddedNul));
        }
        let mut parser = Parser { text, offset: 0 };
        let syntax = parser.value(0)?;
        parser.space();
        if parser.offset != text.len() {
            return Err(error(parser.offset, VariantTextErrorKind::TrailingInput));
        }
        let kind = if let Some(expected) = expected {
            expected.validate(0)?;
            expected.clone()
        } else {
            syntax.pattern()?.resolve(syntax.offset)?
        };
        syntax.convert(&kind, 0)
    }
}

struct VariantTextWriter {
    text: String,
}

// Writers run after checked_type, so container element shapes are already known.
impl VariantTextWriter {
    fn push(&mut self, text: &str) {
        self.text.push_str(text);
    }

    fn annotation(&mut self, value: &VariantValue) {
        self.push("@");
        self.push(&value.value_type().signature());
        self.push(" ");
    }

    fn quoted(&mut self, text: &str) {
        self.push("'");
        for ch in text.chars() {
            match ch {
                '\'' => self.push("\\'"),
                '\\' => self.push("\\\\"),
                '\n' => self.push("\\n"),
                '\r' => self.push("\\r"),
                '\t' => self.push("\\t"),
                ch if ch.is_control() => self.push(&format!("\\u{:04x}", u32::from(ch))),
                ch => self.text.push(ch),
            }
        }
        self.push("'");
    }

    fn pretty_quoted(&mut self, text: &str) {
        let quote = if text.contains('\'') { '"' } else { '\'' };
        self.text.push(quote);
        for ch in text.chars() {
            if crate::keysym::unicode_is_printable(ch) {
                if ch == '\\' || ch == quote {
                    self.push("\\");
                }
                self.text.push(ch);
                continue;
            }
            match ch {
                '\u{7}' => self.push("\\a"),
                '\u{8}' => self.push("\\b"),
                '\u{c}' => self.push("\\f"),
                '\n' => self.push("\\n"),
                '\r' => self.push("\\r"),
                '\t' => self.push("\\t"),
                '\u{b}' => self.push("\\v"),
                ch if u32::from(ch) <= u32::from(u16::MAX) => self.push(&format!(
                    "\\u{:0width$x}",
                    u32::from(ch),
                    width = UNICODE_SHORT_ESCAPE_DIGITS
                )),
                ch => self.push(&format!(
                    "\\U{:0width$x}",
                    u32::from(ch),
                    width = UNICODE_LONG_ESCAPE_DIGITS
                )),
            }
        }
        self.text.push(quote);
    }

    fn pretty_bytes(&mut self, values: &[VariantValue]) -> bool {
        let bytes: Vec<u8> = values
            .iter()
            .filter_map(|value| match value {
                VariantValue::Byte(byte) => Some(*byte),
                _ => None,
            })
            .collect();
        let Some((0, bytes)) = bytes.split_last() else {
            return false;
        };
        if bytes.contains(&0) {
            return false;
        }
        let quote = if bytes.contains(&b'\'') { "\"" } else { "'" };
        self.push("b");
        self.push(quote);
        for byte in bytes {
            match byte {
                b'\x08' => self.push("\\b"),
                b'\x0c' => self.push("\\f"),
                b'\n' => self.push("\\n"),
                b'\r' => self.push("\\r"),
                b'\t' => self.push("\\t"),
                b'\x0b' => self.push("\\v"),
                b'\\' => self.push("\\\\"),
                b'"' => self.push("\\\""),
                byte if byte.is_ascii_graphic() || *byte == b' ' => {
                    self.text.push(char::from(*byte))
                }
                byte => self.push(&format!("\\{byte:0width$o}", width = BYTE_ESCAPE_DIGITS)),
            }
        }
        self.push(quote);
        true
    }

    fn pretty_value(&mut self, value: &VariantValue, annotate: bool) {
        use VariantValue as V;
        let keyword = match value {
            V::ObjectPath(_) => "objectpath ",
            V::Signature(_) => "signature ",
            V::Byte(_) => "byte ",
            V::Int16(_) => "int16 ",
            V::Uint16(_) => "uint16 ",
            V::Uint32(_) => "uint32 ",
            V::Int64(_) => "int64 ",
            V::Uint64(_) => "uint64 ",
            V::Handle(_) => "handle ",
            _ => "",
        };
        if annotate {
            self.push(keyword);
        }
        match value {
            V::Maybe { .. } => {
                if annotate {
                    self.annotation(value);
                }
                let mut child = value;
                let mut present = 0;
                while let V::Maybe { value, .. } = child {
                    match value {
                        Some(value) => {
                            present += 1;
                            child = value;
                        }
                        None => {
                            for _ in 0..present {
                                self.push("just ");
                            }
                            return self.push("nothing");
                        }
                    }
                }
                self.pretty_value(child, false)
            }
            V::Array {
                element_type,
                values,
            } => {
                if matches!(element_type, VariantType::Basic(VariantBasicType::Byte))
                    && self.pretty_bytes(values)
                {
                    return;
                }
                let dictionary = matches!(element_type, VariantType::DictEntry(_, _));
                if values.is_empty() && annotate {
                    self.annotation(value);
                }
                self.push(if dictionary { "{" } else { "[" });
                for (index, value) in values.iter().enumerate() {
                    if index != 0 {
                        self.push(", ");
                    }
                    match value {
                        V::DictEntry(key, value) if dictionary => {
                            self.pretty_value(key, annotate && index == 0);
                            self.push(": ");
                            self.pretty_value(value, annotate && index == 0);
                        }
                        value => self.pretty_value(value, annotate && index == 0),
                    }
                }
                self.push(if dictionary { "}" } else { "]" })
            }
            V::Tuple(values) => {
                self.push("(");
                for (index, value) in values.iter().enumerate() {
                    if index != 0 {
                        self.push(", ");
                    }
                    self.pretty_value(value, annotate);
                }
                if values.len() == 1 {
                    self.push(",");
                }
                self.push(")")
            }
            V::DictEntry(key, value) => {
                self.push("{");
                self.pretty_value(key, annotate);
                self.push(", ");
                self.pretty_value(value, annotate);
                self.push("}")
            }
            V::Variant(value) => {
                self.push("<");
                self.pretty_value(value, true);
                self.push(">")
            }
            V::String(value) | V::ObjectPath(value) | V::Signature(value) => {
                self.pretty_quoted(value)
            }
            V::Boolean(value) => self.push(if *value { "true" } else { "false" }),
            V::Byte(value) => self.push(&format!(
                "0x{value:0width$x}",
                width = PRETTY_BYTE_HEX_WIDTH
            )),
            V::Int16(value) => self.push(&value.to_string()),
            V::Uint16(value) => self.push(&value.to_string()),
            V::Int32(value) | V::Handle(value) => self.push(&value.to_string()),
            V::Uint32(value) => self.push(&value.to_string()),
            V::Int64(value) => self.push(&value.to_string()),
            V::Uint64(value) => self.push(&value.to_string()),
            V::Double(value) => self.push(&pretty_double(*value)),
        }
    }

    fn value(&mut self, value: &VariantValue, annotate: bool) {
        use VariantValue as V;
        if annotate {
            self.annotation(value);
        }
        match value {
            V::Boolean(value) => self.push(if *value { "true" } else { "false" }),
            V::Byte(value) => self.push(&format!("0x{value:02x}")),
            V::Int16(value) => self.push(&value.to_string()),
            V::Uint16(value) => self.push(&value.to_string()),
            V::Int32(value) | V::Handle(value) => self.push(&value.to_string()),
            V::Uint32(value) => self.push(&value.to_string()),
            V::Int64(value) => self.push(&value.to_string()),
            V::Uint64(value) => self.push(&value.to_string()),
            V::Double(value) if value.is_nan() => self.push(if value.is_sign_negative() {
                "-nan"
            } else {
                "nan"
            }),
            V::Double(value) => self.push(&format!("{value:?}")),
            V::String(value) | V::ObjectPath(value) | V::Signature(value) => self.quoted(value),
            V::Array {
                element_type,
                values,
            } => {
                let dictionary = matches!(element_type, VariantType::DictEntry(_, _));
                self.push(if dictionary { "{" } else { "[" });
                for (index, value) in values.iter().enumerate() {
                    if index != 0 {
                        self.push(", ");
                    }
                    match value {
                        V::DictEntry(key, value) if dictionary => {
                            self.value(key, false);
                            self.push(": ");
                            self.value(value, false);
                        }
                        value => self.value(value, false),
                    }
                }
                self.push(if dictionary { "}" } else { "]" })
            }
            V::Tuple(values) => {
                self.push("(");
                for (index, value) in values.iter().enumerate() {
                    if index != 0 {
                        self.push(", ");
                    }
                    self.value(value, false);
                }
                if values.len() == 1 {
                    self.push(",");
                }
                self.push(")")
            }
            V::DictEntry(key, value) => {
                self.push("{");
                self.value(key, false);
                self.push(", ");
                self.value(value, false);
                self.push("}")
            }
            V::Maybe { value, .. } => match value {
                Some(value) => {
                    self.push("just ");
                    self.value(value, false)
                }
                None => self.push("nothing"),
            },
            V::Variant(value) => {
                self.push("<");
                self.value(value, true);
                self.push(">")
            }
        }
    }
}

// Implement the C-locale %.17g spelling with Rust's nearest/even decimal
// formatter, then retain the variant grammar's explicit floating-point marker.
fn pretty_double(value: f64) -> String {
    if value.is_nan() {
        return if value.is_sign_negative() {
            "-nan"
        } else {
            "nan"
        }
        .to_owned();
    }
    if value.is_infinite() {
        return if value.is_sign_negative() {
            "-inf"
        } else {
            "inf"
        }
        .to_owned();
    }
    let scientific = format!(
        "{value:.precision$e}",
        precision = PRETTY_DOUBLE_SIGNIFICANT_DIGITS - 1
    );
    let (mantissa, exponent) = scientific
        .split_once('e')
        .expect("Rust scientific formatting");
    let exponent: i32 = exponent.parse().expect("Rust scientific exponent");
    let (sign, mantissa) = mantissa
        .strip_prefix('-')
        .map_or(("", mantissa), |value| ("-", value));
    let mut digits: String = mantissa.chars().filter(|ch| *ch != '.').collect();
    while digits.len() > 1 && digits.ends_with('0') {
        digits.pop();
    }
    if exponent < PRETTY_DOUBLE_FIXED_MIN_EXPONENT
        || exponent >= PRETTY_DOUBLE_SIGNIFICANT_DIGITS as i32
    {
        let fraction = if digits.len() == 1 {
            String::new()
        } else {
            format!(".{}", &digits[1..])
        };
        format!(
            "{sign}{}{fraction}e{}{:0width$}",
            &digits[..1],
            if exponent < 0 { '-' } else { '+' },
            exponent.unsigned_abs(),
            width = PRETTY_DOUBLE_EXPONENT_WIDTH
        )
    } else if exponent < 0 {
        format!("{sign}0.{}{}", "0".repeat((-exponent - 1) as usize), digits)
    } else {
        let point = exponent as usize + 1;
        if point >= digits.len() {
            format!("{sign}{digits}{}.0", "0".repeat(point - digits.len()))
        } else {
            format!("{sign}{}.{}", &digits[..point], &digits[point..])
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VariantTextError {
    pub offset: usize,
    pub kind: VariantTextErrorKind,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VariantTextErrorKind {
    Depth,
    EmbeddedNul,
    UnexpectedToken,
    UnknownKeyword,
    UnexpectedEnd,
    UnterminatedString,
    InvalidEscape,
    InvalidType,
    TypeConflict,
    CannotInfer,
    InvalidNumber,
    NumberRange,
    InvalidObjectPath,
    InvalidSignature,
    TrailingInput,
}

impl fmt::Display for VariantTextError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "variant text at byte {}: {:?}",
            self.offset, self.kind
        )
    }
}

impl std::error::Error for VariantTextError {}

fn error(offset: usize, kind: VariantTextErrorKind) -> VariantTextError {
    VariantTextError { offset, kind }
}

#[derive(Clone)]
enum Pattern {
    Any,
    Numeric,
    String,
    Basic(VariantBasicType),
    Variant,
    Array(Box<Pattern>),
    Tuple(Vec<Pattern>),
    Entry(Box<Pattern>, Box<Pattern>),
    Maybe(Box<Pattern>),
    Optional(Box<Pattern>),
}

impl Pattern {
    fn exact(kind: &VariantType) -> Self {
        match kind {
            VariantType::Basic(basic) => Self::Basic(*basic),
            VariantType::Variant => Self::Variant,
            VariantType::Array(child) => Self::Array(Box::new(Self::exact(child))),
            VariantType::Maybe(child) => Self::Maybe(Box::new(Self::exact(child))),
            VariantType::Tuple(children) => Self::Tuple(children.iter().map(Self::exact).collect()),
            VariantType::DictEntry(key, value) => {
                Self::Entry(Box::new(Self::exact(key)), Box::new(Self::exact(value)))
            }
        }
    }

    fn unify(self, other: Self, offset: usize) -> Result<Self, VariantTextError> {
        use Pattern as P;
        Ok(match (self, other) {
            (P::Any, value) | (value, P::Any) => value,
            (P::Optional(a), P::Optional(b)) => P::Optional(Box::new(a.unify(*b, offset)?)),
            (P::Optional(a), P::Maybe(b)) | (P::Maybe(b), P::Optional(a)) => {
                P::Maybe(Box::new(P::Optional(a).unify(*b, offset)?))
            }
            (P::Optional(a), b) | (b, P::Optional(a)) => a.unify(b, offset)?,
            (P::Maybe(a), P::Maybe(b)) => P::Maybe(Box::new(a.unify(*b, offset)?)),
            (P::Numeric, P::Numeric) => P::Numeric,
            (P::Numeric, P::Basic(b)) | (P::Basic(b), P::Numeric) if b.numeric() => P::Basic(b),
            (P::String, P::String) => P::String,
            (P::String, P::Basic(b)) | (P::Basic(b), P::String)
                if matches!(
                    b,
                    VariantBasicType::String
                        | VariantBasicType::ObjectPath
                        | VariantBasicType::Signature
                ) =>
            {
                P::Basic(b)
            }
            (P::Basic(a), P::Basic(b)) if a == b => P::Basic(a),
            (P::Variant, P::Variant) => P::Variant,
            (P::Array(a), P::Array(b)) => P::Array(Box::new(a.unify(*b, offset)?)),
            (P::Tuple(a), P::Tuple(b)) if a.len() == b.len() => P::Tuple(
                a.into_iter()
                    .zip(b)
                    .map(|(a, b)| a.unify(b, offset))
                    .collect::<Result<_, _>>()?,
            ),
            (P::Entry(ak, av), P::Entry(bk, bv)) => P::Entry(
                Box::new(ak.unify(*bk, offset)?),
                Box::new(av.unify(*bv, offset)?),
            ),
            _ => return Err(error(offset, VariantTextErrorKind::TypeConflict)),
        })
    }

    fn dictionary_key(self, offset: usize) -> Result<Self, VariantTextError> {
        let key = match self {
            Self::Optional(key) => *key,
            key => key,
        };
        match key {
            Self::Basic(_) | Self::Numeric | Self::String => Ok(key),
            _ => Err(error(offset, VariantTextErrorKind::TypeConflict)),
        }
    }

    fn resolve(self, offset: usize) -> Result<VariantType, VariantTextError> {
        Ok(match self {
            Self::Any => return Err(error(offset, VariantTextErrorKind::CannotInfer)),
            Self::Numeric => VariantType::Basic(VariantBasicType::Int32),
            Self::String => VariantType::Basic(VariantBasicType::String),
            Self::Basic(basic) => VariantType::Basic(basic),
            Self::Variant => VariantType::Variant,
            Self::Optional(child) => return child.resolve(offset),
            Self::Array(child) => VariantType::Array(Box::new(child.resolve(offset)?)),
            Self::Maybe(child) => VariantType::Maybe(Box::new(child.resolve(offset)?)),
            Self::Tuple(children) => VariantType::Tuple(
                children
                    .into_iter()
                    .map(|child| child.resolve(offset))
                    .collect::<Result<_, _>>()?,
            ),
            Self::Entry(key, value) => {
                let key = key.resolve(offset)?;
                if !matches!(key, VariantType::Basic(_)) {
                    return Err(error(offset, VariantTextErrorKind::TypeConflict));
                }
                VariantType::DictEntry(Box::new(key), Box::new(value.resolve(offset)?))
            }
        })
    }
}

struct Syntax<'a> {
    offset: usize,
    kind: SyntaxKind<'a>,
}

enum SyntaxKind<'a> {
    Boolean(bool),
    String(String),
    Bytes(Vec<u8>),
    Number(&'a str),
    Array(Vec<Syntax<'a>>),
    Dictionary(Vec<Syntax<'a>>),
    Tuple(Vec<Syntax<'a>>),
    Entry(Box<Syntax<'a>>, Box<Syntax<'a>>),
    Maybe(Option<Box<Syntax<'a>>>),
    Variant(Box<Syntax<'a>>),
    Annotated(VariantType, Box<Syntax<'a>>),
}

impl Syntax<'_> {
    fn pattern(&self) -> Result<Pattern, VariantTextError> {
        let inner = match &self.kind {
            SyntaxKind::Boolean(_) => Pattern::Basic(VariantBasicType::Boolean),
            SyntaxKind::String(_) => Pattern::String,
            SyntaxKind::Bytes(_) => {
                Pattern::Array(Box::new(Pattern::Basic(VariantBasicType::Byte)))
            }
            SyntaxKind::Number(text) => {
                if number_is_float(text) {
                    Pattern::Basic(VariantBasicType::Double)
                } else {
                    Pattern::Numeric
                }
            }
            SyntaxKind::Array(children) => {
                let mut element = Pattern::Any;
                for child in children {
                    element = element.unify(child.pattern()?, child.offset)?;
                }
                Pattern::Array(Box::new(element))
            }
            SyntaxKind::Dictionary(entries) => {
                let mut key_pattern = Pattern::Any;
                let mut value_pattern = None;
                for entry in entries {
                    let SyntaxKind::Entry(key, value) = &entry.kind else {
                        return Err(error(entry.offset, VariantTextErrorKind::TypeConflict));
                    };
                    key_pattern = key_pattern.unify(key.pattern()?, key.offset)?;
                    if value_pattern.is_none() {
                        value_pattern = Some(value.pattern()?);
                    }
                }
                if !entries.is_empty() {
                    key_pattern = key_pattern.dictionary_key(self.offset)?;
                }
                Pattern::Array(Box::new(Pattern::Entry(
                    Box::new(key_pattern),
                    Box::new(value_pattern.unwrap_or(Pattern::Any)),
                )))
            }
            SyntaxKind::Tuple(children) => Pattern::Tuple(
                children
                    .iter()
                    .map(Self::pattern)
                    .collect::<Result<_, _>>()?,
            ),
            SyntaxKind::Entry(key, value) => Pattern::Entry(
                Box::new(key.pattern()?.dictionary_key(key.offset)?),
                Box::new(value.pattern()?),
            ),
            SyntaxKind::Maybe(value) => {
                return Ok(Pattern::Maybe(Box::new(match value {
                    Some(value) => value.pattern()?,
                    None => Pattern::Any,
                })));
            }
            SyntaxKind::Variant(_) => Pattern::Variant,
            SyntaxKind::Annotated(kind, _) => {
                return Ok(Pattern::exact(kind));
            }
        };
        Ok(Pattern::Optional(Box::new(inner)))
    }

    fn convert(self, kind: &VariantType, depth: usize) -> Result<VariantValue, VariantTextError> {
        if depth >= MAX_VARIANT_DEPTH {
            return Err(error(self.offset, VariantTextErrorKind::Depth));
        }
        let Syntax {
            offset,
            kind: syntax,
        } = self;
        let syntax = match syntax {
            SyntaxKind::Annotated(_, child) => {
                return child.convert(kind, depth + 1);
            }
            syntax => syntax,
        };
        if let VariantType::Maybe(element) = kind {
            let child = match syntax {
                SyntaxKind::Maybe(child) => child,
                kind => Some(Box::new(Syntax { offset, kind })),
            };
            return Ok(VariantValue::Maybe {
                element_type: (**element).clone(),
                value: child
                    .map(|child| child.convert(element, depth + 1).map(Box::new))
                    .transpose()?,
            });
        }
        let mismatch = || error(offset, VariantTextErrorKind::TypeConflict);
        Ok(match (syntax, kind) {
            (SyntaxKind::Boolean(value), VariantType::Basic(VariantBasicType::Boolean)) => {
                VariantValue::Boolean(value)
            }
            (SyntaxKind::String(text), VariantType::Basic(VariantBasicType::String)) => {
                VariantValue::String(text)
            }
            (SyntaxKind::String(text), VariantType::Basic(VariantBasicType::ObjectPath)) => {
                if !valid_object_path(&text) {
                    return Err(error(offset, VariantTextErrorKind::InvalidObjectPath));
                }
                VariantValue::ObjectPath(text)
            }
            (SyntaxKind::String(text), VariantType::Basic(VariantBasicType::Signature)) => {
                if !valid_bus_signature(&text) {
                    return Err(error(offset, VariantTextErrorKind::InvalidSignature));
                }
                VariantValue::Signature(text)
            }
            (SyntaxKind::Number(text), VariantType::Basic(basic)) => {
                parse_number(text, *basic, offset)?
            }
            (SyntaxKind::Bytes(bytes), VariantType::Array(element))
                if **element == VariantType::Basic(VariantBasicType::Byte) =>
            {
                VariantValue::Array {
                    element_type: (**element).clone(),
                    values: bytes.into_iter().map(VariantValue::Byte).collect(),
                }
            }
            (SyntaxKind::Dictionary(_), VariantType::Array(element))
                if !matches!(element.as_ref(), VariantType::DictEntry(_, _)) =>
            {
                return Err(mismatch());
            }
            (
                SyntaxKind::Array(children) | SyntaxKind::Dictionary(children),
                VariantType::Array(element),
            ) => VariantValue::Array {
                element_type: (**element).clone(),
                values: children
                    .into_iter()
                    .map(|child| child.convert(element, depth + 1))
                    .collect::<Result<_, _>>()?,
            },
            (SyntaxKind::Tuple(children), VariantType::Tuple(types))
                if children.len() == types.len() =>
            {
                VariantValue::Tuple(
                    children
                        .into_iter()
                        .zip(types)
                        .map(|(child, kind)| child.convert(kind, depth + 1))
                        .collect::<Result<_, _>>()?,
                )
            }
            (SyntaxKind::Entry(key, value), VariantType::DictEntry(kt, vt)) => {
                VariantValue::DictEntry(
                    Box::new(key.convert(kt, depth + 1)?),
                    Box::new(value.convert(vt, depth + 1)?),
                )
            }
            (SyntaxKind::Variant(child), VariantType::Variant) => {
                let child_type = child.pattern()?.resolve(child.offset)?;
                VariantValue::Variant(Box::new(child.convert(&child_type, depth + 1)?))
            }
            _ => return Err(mismatch()),
        })
    }
}

struct Parser<'a> {
    text: &'a str,
    offset: usize,
}

impl<'a> Parser<'a> {
    fn space(&mut self) {
        while self.peek().is_some_and(variant_space) {
            self.offset += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.text.as_bytes().get(self.offset).copied()
    }

    fn require(&mut self, byte: u8) -> Result<(), VariantTextError> {
        self.space();
        if self.peek() != Some(byte) {
            return Err(error(self.offset, VariantTextErrorKind::UnexpectedToken));
        }
        self.offset += 1;
        Ok(())
    }

    fn value(&mut self, depth: usize) -> Result<Syntax<'a>, VariantTextError> {
        self.space();
        let offset = self.offset;
        if depth >= MAX_VARIANT_DEPTH {
            return Err(error(offset, VariantTextErrorKind::Depth));
        }
        let byte = self
            .peek()
            .ok_or_else(|| error(offset, VariantTextErrorKind::UnexpectedEnd))?;
        let kind = match byte {
            b'@' => {
                self.offset += 1;
                let start = self.offset;
                let mut brackets = 0_usize;
                while let Some(byte) = self.peek() {
                    if variant_space(byte) || b",:>]".contains(&byte) {
                        break;
                    }
                    match byte {
                        b'(' | b'{' => brackets += 1,
                        b')' | b'}' if brackets == 0 => break,
                        b')' | b'}' => brackets -= 1,
                        _ => (),
                    }
                    self.offset += 1;
                }
                let text = self
                    .text
                    .get(start..self.offset)
                    .ok_or_else(|| error(start, VariantTextErrorKind::InvalidType))?;
                let kind = VariantType::parse(text).map_err(|mut error| {
                    error.offset += start;
                    error
                })?;
                SyntaxKind::Annotated(kind, Box::new(self.value(depth + 1)?))
            }
            b'\'' | b'"' => SyntaxKind::String(self.string()?),
            b'b' if matches!(self.text.as_bytes().get(offset + 1), Some(b'\'' | b'"')) => {
                self.offset += 1;
                SyntaxKind::Bytes(self.bytestring()?)
            }
            b'[' => {
                self.offset += 1;
                SyntaxKind::Array(self.sequence(b']', depth + 1)?)
            }
            b'(' => {
                self.offset += 1;
                let children = self.sequence(b')', depth + 1)?;
                if children.len() == 1
                    && !self.text[..self.offset - 1]
                        .trim_end_matches(|scalar: char| {
                            scalar.is_ascii() && variant_space(scalar as u8)
                        })
                        .ends_with(',')
                {
                    return Err(error(offset, VariantTextErrorKind::UnexpectedToken));
                }
                SyntaxKind::Tuple(children)
            }
            b'{' => return self.dictionary(depth + 1),
            b'<' => {
                self.offset += 1;
                let child = self.value(depth + 1)?;
                self.require(b'>')?;
                SyntaxKind::Variant(Box::new(child))
            }
            b'-' | b'+' | b'.' | b'0'..=b'9' => {
                let start = self.offset;
                while self
                    .peek()
                    .is_some_and(|byte| byte.is_ascii_alphanumeric() || b"+-.".contains(&byte))
                {
                    self.offset += 1;
                }
                SyntaxKind::Number(&self.text[start..self.offset])
            }
            b'a'..=b'z' => {
                let start = self.offset;
                while self.peek().is_some_and(|byte| byte.is_ascii_alphanumeric()) {
                    self.offset += 1;
                }
                let word = &self.text[start..self.offset];
                if word.is_empty() {
                    return Err(error(offset, VariantTextErrorKind::UnexpectedToken));
                }
                match word {
                    "true" => SyntaxKind::Boolean(true),
                    "false" => SyntaxKind::Boolean(false),
                    "nothing" => SyntaxKind::Maybe(None),
                    "just" => SyntaxKind::Maybe(Some(Box::new(self.value(depth + 1)?))),
                    _ if VariantBasicType::keyword(word).is_some() => SyntaxKind::Annotated(
                        VariantType::Basic(VariantBasicType::keyword(word).unwrap()),
                        Box::new(self.value(depth + 1)?),
                    ),
                    _ if word.starts_with("inf") || word.starts_with("nan") => {
                        SyntaxKind::Number(word)
                    }
                    _ => return Err(error(offset, VariantTextErrorKind::UnknownKeyword)),
                }
            }
            _ => return Err(error(offset, VariantTextErrorKind::UnexpectedToken)),
        };
        Ok(Syntax { offset, kind })
    }

    fn sequence(&mut self, close: u8, depth: usize) -> Result<Vec<Syntax<'a>>, VariantTextError> {
        let mut children = Vec::new();
        self.space();
        if self.peek() == Some(close) {
            self.offset += 1;
            return Ok(children);
        }
        loop {
            children.push(self.value(depth)?);
            self.space();
            if self.peek() == Some(close) {
                self.offset += 1;
                return Ok(children);
            }
            self.require(b',')?;
            self.space();
            if self.peek() == Some(close) {
                if close != b')' || children.len() != 1 {
                    return Err(error(self.offset, VariantTextErrorKind::UnexpectedToken));
                }
                self.offset += 1;
                return Ok(children);
            }
        }
    }

    fn dictionary(&mut self, depth: usize) -> Result<Syntax<'a>, VariantTextError> {
        let offset = self.offset;
        self.offset += 1;
        self.space();
        let mut entries = Vec::new();
        if self.peek() == Some(b'}') {
            self.offset += 1;
            return Ok(Syntax {
                offset,
                kind: SyntaxKind::Dictionary(entries),
            });
        }
        let mut key = self.value(depth)?;
        self.space();
        if self.peek() == Some(b',') {
            self.offset += 1;
            let value = self.value(depth)?;
            self.require(b'}')?;
            return Ok(Syntax {
                offset,
                kind: SyntaxKind::Entry(Box::new(key), Box::new(value)),
            });
        }
        loop {
            self.require(b':')?;
            let value = self.value(depth)?;
            entries.push(Syntax {
                offset: key.offset,
                kind: SyntaxKind::Entry(Box::new(key), Box::new(value)),
            });
            self.space();
            if self.peek() == Some(b'}') {
                self.offset += 1;
                break;
            }
            self.require(b',')?;
            key = self.value(depth)?;
        }
        Ok(Syntax {
            offset,
            kind: SyntaxKind::Dictionary(entries),
        })
    }

    fn string(&mut self) -> Result<String, VariantTextError> {
        let start = self.offset;
        let quote = self
            .peek()
            .ok_or_else(|| error(start, VariantTextErrorKind::UnexpectedEnd))?;
        self.offset += 1;
        let mut output = String::new();
        while let Some(byte) = self.peek() {
            if byte == quote {
                self.offset += 1;
                return Ok(output);
            }
            let mut scalar = self.text[self.offset..].chars().next().unwrap();
            self.offset += scalar.len_utf8();
            if scalar == '\\' {
                scalar = self.text[self.offset..]
                    .chars()
                    .next()
                    .ok_or_else(|| error(self.offset, VariantTextErrorKind::UnterminatedString))?;
                self.offset += scalar.len_utf8();
                scalar = match scalar {
                    'u' | 'U' => {
                        let digits = if scalar == 'u' {
                            UNICODE_SHORT_ESCAPE_DIGITS
                        } else {
                            UNICODE_LONG_ESCAPE_DIGITS
                        };
                        let end = self.offset.checked_add(digits).ok_or_else(|| {
                            error(self.offset, VariantTextErrorKind::InvalidEscape)
                        })?;
                        let text = self
                            .text
                            .get(self.offset..end)
                            .filter(|text| text.bytes().all(|byte| byte.is_ascii_hexdigit()))
                            .ok_or_else(|| {
                                error(self.offset, VariantTextErrorKind::InvalidEscape)
                            })?;
                        let value = u32::from_str_radix(text, HEX_RADIX)
                            .map_err(|_| error(self.offset, VariantTextErrorKind::InvalidEscape))?;
                        self.offset = end;
                        char::from_u32(value)
                            .filter(|scalar| *scalar != '\0')
                            .ok_or_else(|| {
                                error(end - digits, VariantTextErrorKind::InvalidEscape)
                            })?
                    }
                    'a' => '\u{7}',
                    'b' => '\u{8}',
                    'f' => '\u{c}',
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    'v' => '\u{b}',
                    '\n' => continue,
                    scalar => scalar,
                };
            }
            output.push(scalar);
        }
        Err(error(start, VariantTextErrorKind::UnterminatedString))
    }

    fn bytestring(&mut self) -> Result<Vec<u8>, VariantTextError> {
        let start = self.offset;
        let quote = self
            .peek()
            .ok_or_else(|| error(start, VariantTextErrorKind::UnexpectedEnd))?;
        self.offset += 1;
        let mut output = Vec::new();
        while let Some(mut byte) = self.peek() {
            self.offset += 1;
            if byte == quote {
                if let Some(nul) = output.iter().position(|byte| *byte == 0) {
                    output.truncate(nul);
                }
                output.push(0);
                return Ok(output);
            }
            if byte == b'\\' {
                byte = self
                    .peek()
                    .ok_or_else(|| error(self.offset, VariantTextErrorKind::UnterminatedString))?;
                self.offset += 1;
                byte = match byte {
                    b'a' => b'\x07',
                    b'b' => b'\x08',
                    b'f' => b'\x0c',
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    b'v' => b'\x0b',
                    b'\n' => continue,
                    b'0'..=b'7' => {
                        let mut value = u32::from(byte - b'0');
                        for _ in 1..BYTE_ESCAPE_DIGITS {
                            let Some(digit @ b'0'..=b'7') = self.peek() else {
                                break;
                            };
                            self.offset += 1;
                            value = value * OCTAL_RADIX + u32::from(digit - b'0');
                        }
                        (value & u32::from(u8::MAX)) as u8
                    }
                    byte => byte,
                };
            }
            output.push(byte);
        }
        Err(error(start, VariantTextErrorKind::UnterminatedString))
    }
}

fn variant_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r')
}

fn number_is_float(text: &str) -> bool {
    text.contains('.')
        || (!text.starts_with("0x") && text.contains('e'))
        || text.contains("inf")
        || text.contains("nan")
}

fn parse_number(
    text: &str,
    kind: VariantBasicType,
    offset: usize,
) -> Result<VariantValue, VariantTextError> {
    use VariantBasicType as B;
    if !kind.numeric() {
        return Err(error(offset, VariantTextErrorKind::TypeConflict));
    }
    if kind == B::Double {
        let unsigned = text.strip_prefix(['-', '+']).unwrap_or(text);
        if unsigned.starts_with("0x") || unsigned.starts_with("0X") {
            return parse_hex_double(text, offset).map(VariantValue::Double);
        }
        let value = text
            .parse::<f64>()
            .map_err(|_| error(offset, VariantTextErrorKind::InvalidNumber))?;
        if value.is_infinite()
            && !unsigned.eq_ignore_ascii_case("inf")
            && !unsigned.eq_ignore_ascii_case("infinity")
        {
            return Err(error(offset, VariantTextErrorKind::NumberRange));
        }
        if value.is_subnormal() && !exact_decimal_subnormal(text, value, offset)? {
            return Err(error(offset, VariantTextErrorKind::NumberRange));
        }
        return Ok(VariantValue::Double(value));
    }
    // The source strips one outer minus before unsigned conversion; an inner sign keeps unsigned
    // wrapping, an empty outer-minus payload alone is zero, and a lone inner sign is invalid.
    let negative = text.starts_with('-');
    let unsigned = text.strip_prefix('-').unwrap_or(text);
    let inner_negative = unsigned.starts_with('-');
    let magnitude_text = unsigned.strip_prefix(['-', '+']).unwrap_or(unsigned);
    let (radix, digits) = if let Some(digits) = magnitude_text
        .strip_prefix("0x")
        .or_else(|| magnitude_text.strip_prefix("0X"))
    {
        (HEX_RADIX, digits)
    } else if magnitude_text.len() > 1 && magnitude_text.starts_with('0') {
        (OCTAL_RADIX, magnitude_text)
    } else {
        (DECIMAL_RADIX, magnitude_text)
    };
    let mut magnitude = 0_u64;
    let mut overflow = false;
    if digits.is_empty() && !unsigned.is_empty() {
        return Err(error(offset, VariantTextErrorKind::InvalidNumber));
    }
    for byte in digits.bytes() {
        let Some(digit) = char::from(byte).to_digit(radix) else {
            return Err(error(
                offset,
                if overflow {
                    VariantTextErrorKind::NumberRange
                } else {
                    VariantTextErrorKind::InvalidNumber
                },
            ));
        };
        match magnitude
            .checked_mul(u64::from(radix))
            .and_then(|value| value.checked_add(u64::from(digit)))
        {
            Some(value) => magnitude = value,
            None => overflow = true,
        }
    }
    if overflow {
        return Err(error(offset, VariantTextErrorKind::NumberRange));
    }
    if inner_negative {
        magnitude = magnitude.wrapping_neg();
    }
    let signed = if negative {
        -i128::from(magnitude)
    } else {
        i128::from(magnitude)
    };
    let range = |_| error(offset, VariantTextErrorKind::NumberRange);
    Ok(match kind {
        B::Byte => VariantValue::Byte(u8::try_from(signed).map_err(range)?),
        B::Int16 => VariantValue::Int16(i16::try_from(signed).map_err(range)?),
        B::Uint16 => VariantValue::Uint16(u16::try_from(signed).map_err(range)?),
        B::Int32 => VariantValue::Int32(i32::try_from(signed).map_err(range)?),
        B::Uint32 => VariantValue::Uint32(u32::try_from(signed).map_err(range)?),
        B::Int64 => VariantValue::Int64(i64::try_from(signed).map_err(range)?),
        B::Uint64 => VariantValue::Uint64(u64::try_from(signed).map_err(range)?),
        B::Handle => VariantValue::Handle(i32::try_from(signed).map_err(range)?),
        _ => return Err(error(offset, VariantTextErrorKind::TypeConflict)),
    })
}

fn bounded_numeric_exponent(text: &str, offset: usize) -> Result<i64, VariantTextError> {
    let negative = text.starts_with('-');
    let digits = text.strip_prefix(['-', '+']).unwrap_or(text);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(error(offset, VariantTextErrorKind::InvalidNumber));
    }
    let mut magnitude = 0_i64;
    for digit in digits.bytes() {
        magnitude = magnitude
            .saturating_mul(i64::from(DECIMAL_RADIX))
            .saturating_add(i64::from(digit - b'0'))
            .min(NUMERIC_EXPONENT_CLAMP);
    }
    Ok(if negative { -magnitude } else { magnitude })
}

// Keep destination precision plus guard/sticky bits and round once into IEEE bits (subnormal and
// signed zero included); converting via f64 first would double-round tiny values.
fn parse_hex_double(text: &str, offset: usize) -> Result<f64, VariantTextError> {
    let negative = text.starts_with('-');
    let unsigned = text.strip_prefix(['-', '+']).unwrap_or(text);
    let body = unsigned
        .strip_prefix("0x")
        .or_else(|| unsigned.strip_prefix("0X"))
        .ok_or_else(|| error(offset, VariantTextErrorKind::InvalidNumber))?;
    let prefix = text.len() - body.len();
    let exponent_at = body.bytes().position(|byte| matches!(byte, b'p' | b'P'));
    let (mantissa, exponent) = match exponent_at {
        Some(at) => (
            &body[..at],
            bounded_numeric_exponent(&body[at + 1..], offset + prefix + at + 1)?,
        ),
        None => (body, 0),
    };
    let mut digits = 0_usize;
    let mut integer_digits = None;
    let mut first = None;
    for (at, byte) in mantissa.bytes().enumerate() {
        if byte == b'.' {
            if integer_digits.replace(digits).is_some() {
                return Err(error(
                    offset + prefix + at,
                    VariantTextErrorKind::InvalidNumber,
                ));
            }
            continue;
        }
        let value = char::from(byte)
            .to_digit(HEX_RADIX)
            .ok_or_else(|| error(offset + prefix + at, VariantTextErrorKind::InvalidNumber))?;
        if value != 0 && first.is_none() {
            first = Some((digits, u32::BITS - value.leading_zeros()));
        }
        digits += 1;
    }
    if digits == 0 {
        return Err(error(offset, VariantTextErrorKind::InvalidNumber));
    }
    let sign = if negative { DOUBLE_SIGN_MASK } else { 0 };
    let Some((first_digit, first_bits)) = first else {
        return Ok(f64::from_bits(sign));
    };
    let mut high = exponent
        + i64::from(HEX_DIGIT_BITS)
            * (integer_digits.unwrap_or(digits) as i64 - first_digit as i64 - 1)
        + i64::from(first_bits)
        - 1;
    if high > i64::from(DOUBLE_MAX_BINARY_EXPONENT) {
        return Err(error(offset, VariantTextErrorKind::NumberRange));
    }
    if high < i64::from(DOUBLE_MIN_SUBNORMAL_EXPONENT) - 1 {
        return Ok(f64::from_bits(sign));
    }
    let normal = high >= i64::from(DOUBLE_MIN_NORMAL_EXPONENT);
    let keep = if normal {
        f64::MANTISSA_DIGITS as usize
    } else {
        (high - i64::from(DOUBLE_MIN_SUBNORMAL_EXPONENT) + 1) as usize
    };
    let mut significand = 0_u64;
    let mut seen = 0_usize;
    let mut started = false;
    let mut guard = false;
    let mut sticky = false;
    for byte in mantissa.bytes().filter(|byte| *byte != b'.') {
        let digit = char::from(byte)
            .to_digit(HEX_RADIX)
            .expect("validated hexadecimal digit");
        for shift in (0..HEX_DIGIT_BITS).rev() {
            let bit = digit & (1 << shift) != 0;
            if !started && !bit {
                continue;
            }
            started = true;
            if seen < keep {
                significand = (significand << 1) | u64::from(bit);
            } else if seen == keep {
                guard = bit;
            } else {
                sticky |= bit;
            }
            seen += 1;
        }
    }
    if seen < keep {
        significand <<= keep - seen;
    }
    if guard && (sticky || significand & 1 != 0) {
        significand += 1;
    }
    if !normal {
        if significand != 0 && significand <= DOUBLE_FRACTION_MASK && (guard || sticky) {
            return Err(error(offset, VariantTextErrorKind::NumberRange));
        }
        return Ok(f64::from_bits(sign | significand));
    }
    if significand == 1_u64 << f64::MANTISSA_DIGITS {
        significand >>= 1;
        high += 1;
    }
    if high > i64::from(DOUBLE_MAX_BINARY_EXPONENT) {
        return Err(error(offset, VariantTextErrorKind::NumberRange));
    }
    let biased = (high + i64::from(DOUBLE_MAX_BINARY_EXPONENT)) as u64;
    Ok(f64::from_bits(
        sign | (biased << DOUBLE_FRACTION_BITS) | (significand & DOUBLE_FRACTION_MASK),
    ))
}

// The source rejects nonzero ERANGE but accepts underflow to zero. Compare tiny decimals
// with the exact expansion of the rounded coefficient.
fn exact_decimal_subnormal(
    text: &str,
    value: f64,
    offset: usize,
) -> Result<bool, VariantTextError> {
    let unsigned = text.strip_prefix(['-', '+']).unwrap_or(text);
    let sign_bytes = text.len() - unsigned.len();
    let exponent_at = unsigned
        .bytes()
        .position(|byte| matches!(byte, b'e' | b'E'));
    let (mantissa, exponent) = match exponent_at {
        Some(at) => (
            &unsigned[..at],
            bounded_numeric_exponent(&unsigned[at + 1..], offset + sign_bytes + at + 1)?,
        ),
        None => (unsigned, 0),
    };
    let mut fractional = 0_i64;
    let mut after_point = false;
    let mut leading = 0_usize;
    let mut significant = 0_usize;
    let mut trailing = 0_usize;
    for byte in mantissa.bytes() {
        if byte == b'.' {
            after_point = true;
            continue;
        }
        if after_point {
            fractional += 1;
        }
        if significant == 0 && byte == b'0' {
            leading += 1;
            continue;
        }
        significant += 1;
        trailing = if byte == b'0' { trailing + 1 } else { 0 };
    }
    let coefficient = value.to_bits() & DOUBLE_FRACTION_MASK;
    let twos = coefficient.trailing_zeros();
    let power = -DOUBLE_MIN_SUBNORMAL_EXPONENT - twos as i32;
    if exponent - fractional + trailing as i64 != -i64::from(power) {
        return Ok(false);
    }
    let mut coefficient = coefficient >> twos;
    let mut decimal = Vec::new();
    while coefficient != 0 {
        decimal.push((coefficient % u64::from(DECIMAL_RADIX)) as u8);
        coefficient /= u64::from(DECIMAL_RADIX);
    }
    for _ in 0..power {
        let mut carry = 0_u16;
        for digit in &mut decimal {
            let product = u16::from(*digit) * DECIMAL_BINARY_DENOMINATOR_FACTOR + carry;
            *digit = (product % DECIMAL_RADIX as u16) as u8;
            carry = product / DECIMAL_RADIX as u16;
        }
        if carry != 0 {
            decimal.push(carry as u8);
        }
    }
    let significant = significant - trailing;
    if significant != decimal.len() {
        return Ok(false);
    }
    Ok(mantissa
        .bytes()
        .filter(|byte| *byte != b'.')
        .skip(leading)
        .take(significant)
        .zip(decimal.iter().rev())
        .all(|(byte, digit)| byte - b'0' == *digit))
}

fn valid_object_path(text: &str) -> bool {
    text == "/"
        || text.strip_prefix('/').is_some_and(|tail| {
            !tail.is_empty()
                && tail.split('/').all(|part| {
                    !part.is_empty()
                        && part
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                })
        })
}

// GLib accepts every well-formed definite type over this alphabet, including empty tuples and
// standalone dict entries; do not tighten to D-Bus placement/length policies.
fn valid_bus_signature(text: &str) -> bool {
    if !text
        .bytes()
        .all(|byte| b"ybnqiuxthdvasog(){}".contains(&byte))
    {
        return false;
    }
    let mut offset = 0;
    while offset < text.len() {
        if parse_type(text.as_bytes(), &mut offset, 0).is_err() {
            return false;
        }
    }
    true
}
