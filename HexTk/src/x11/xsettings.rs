//! Module: hex_toolkit.x11.xsettings
//! Purpose: Observe native desktop settings with exact selection ownership.
//! Created: 2026-10-28
//! Architecture: The owning X11 worker shares token-preserving property helpers with
//! output discovery. Complete immutable settings snapshots feed output scaling and
//! caller-thread native Settings hydration; this module installs no event masks.
//! Protocol: freedesktop XSettings0.5; GTK3.24.52 X11 settings translation metadata.

use super::{
    PROPERTY_FORMAT_BYTES, WORD_BYTES, X11Connection, X11Error, X11PeerWindow, X11Request, padding,
};
use crate::scaling::ScaleFactor;
use std::sync::Arc;

pub const MAX_XSETTINGS_BYTES: usize = super::MAX_X11_SERVER_PAYLOAD_BYTES;
const XSETTINGS_HEADER_BYTES: usize = 12;
const XSETTINGS_INTEGER: u8 = 0;
const XSETTINGS_STRING: u8 = 1;
const XSETTINGS_COLOR: u8 = 2;
const XSETTINGS_LITTLE_ENDIAN: u8 = 0;
const XSETTINGS_BIG_ENDIAN: u8 = 1;
const HALFWORD_BYTES: usize = 2;
const XSETTINGS_NAME: &[u8] = b"_XSETTINGS_SETTINGS";
const XSETTINGS_SCALE_NAME: &str = "Gdk/WindowScalingFactor";

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum X11SettingValue {
    Integer(i32),
    String(Arc<[u8]>),
    Color([u16; 4]),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct X11Setting {
    pub name: String,
    pub last_change_serial: u32,
    pub value: X11SettingValue,
}

/// Native desktop defaults are observations, not overrides; the property is parsed fully
/// before publication. The factor is a global integer window scale, never per-monitor DPI.
#[derive(Debug)]
pub struct X11DesktopSettings {
    pub selection: Option<u32>,
    pub property: Option<u32>,
    pub manager: Option<X11PeerWindow>,
    pub final_manager: Option<X11PeerWindow>,
    pub serial: Option<u32>,
    pub window_scale: Option<ScaleFactor>,
    pub stable_owner: bool,
    pub bytes: Arc<[u8]>,
    pub error: Option<Box<X11Error>>,
    pub requests: Vec<X11Request>,
    pub entries: Vec<X11Setting>,
}

impl X11DesktopSettings {
    pub fn effective_scale(&self) -> Option<ScaleFactor> {
        if self.stable_owner && self.error.is_none() {
            self.window_scale
        } else {
            None
        }
    }
}

impl X11Connection {
    pub fn desktop_settings(&mut self, screen: usize) -> X11DesktopSettings {
        let mut requests = Vec::new();
        let mut report = self.desktop_settings_into_requests(screen, &mut requests);
        report.requests = requests;
        report
    }

    pub(super) fn desktop_settings_into_requests(
        &mut self,
        screen: usize,
        requests: &mut Vec<X11Request>,
    ) -> X11DesktopSettings {
        let mut report = X11DesktopSettings {
            selection: None,
            property: None,
            manager: None,
            final_manager: None,
            serial: None,
            window_scale: None,
            stable_owner: false,
            bytes: Arc::from([]),
            error: None,
            requests: Vec::new(),
            entries: Vec::new(),
        };
        let outcome = (|| {
            if screen >= self.setup.screens.len() {
                return Err(X11Error::Invalid("desktop settings screen"));
            }
            let selection = format!("_XSETTINGS_S{}", screen);
            report.selection = self.output_atom(selection.as_bytes(), requests)?;
            let Some(selection) = report.selection else {
                report.stable_owner = true;
                return Ok(());
            };
            report.manager = self.output_selection_owner(selection, requests)?;
            let Some(manager) = report.manager else {
                report.stable_owner = true;
                return Ok(());
            };
            report.property = self.output_atom(XSETTINGS_NAME, requests)?;
            if let Some(property) = report.property {
                let (kind, format, after, bytes) = self.output_property_bytes(
                    0,
                    0,
                    property,
                    Some(manager.id),
                    MAX_XSETTINGS_BYTES,
                    requests,
                )?;
                report.bytes = bytes.into();
                if kind != 0 {
                    if kind != property || format != PROPERTY_FORMAT_BYTES || after != 0 {
                        return Err(X11Error::Invalid(
                            "desktop settings property representation",
                        ));
                    }
                    let (serial, entries) = parse_settings(&report.bytes)?;
                    report.serial = Some(serial);
                    report.window_scale = entries
                        .iter()
                        .find(|entry| entry.name == XSETTINGS_SCALE_NAME)
                        .and_then(|entry| match &entry.value {
                            X11SettingValue::Integer(value) if *value > 0 => {
                                ScaleFactor::new(*value as u32, 1).ok()
                            }
                            _ => None,
                        });
                    report.entries = entries;
                }
            }
            report.final_manager = self.output_selection_owner(selection, requests)?;
            report.stable_owner = report.manager == report.final_manager;
            if !report.stable_owner {
                return Err(X11Error::Invalid("desktop settings manager changed"));
            }
            Ok(())
        })();
        report.error = outcome.err().map(Box::new);
        report
    }
}

pub fn parse_settings(bytes: &[u8]) -> Result<(u32, Vec<X11Setting>), X11Error> {
    if bytes.len() < XSETTINGS_HEADER_BYTES || bytes.len() > MAX_XSETTINGS_BYTES {
        return Err(X11Error::Invalid("desktop settings length"));
    }
    let big_endian = match bytes[0] {
        XSETTINGS_LITTLE_ENDIAN => false,
        XSETTINGS_BIG_ENDIAN => true,
        _ => return Err(X11Error::Invalid("desktop settings byte order")),
    };
    let mut cursor = DesktopCursor {
        bytes,
        offset: WORD_BYTES,
        big_endian,
    };
    let serial = cursor.word()?;
    let count = cursor.word()?;
    let mut names = Vec::new();
    let mut entries = Vec::new();
    for _ in 0..count {
        let kind = cursor.take(1)?[0];
        cursor.take(1)?;
        let name_length = cursor.short()? as usize;
        let name = cursor.take(name_length)?;
        if !desktop_name(name) || names.contains(&name) {
            return Err(X11Error::Invalid("desktop setting name"));
        }
        names.push(name);
        cursor.take(padding(name_length))?;
        let last_change_serial = cursor.word()?;
        let value = match kind {
            XSETTINGS_INTEGER => X11SettingValue::Integer(cursor.word()? as i32),
            XSETTINGS_STRING => {
                let length = cursor.word()? as usize;
                let bytes = cursor.take(length)?;
                let value = X11SettingValue::String(Arc::from(bytes));
                cursor.take(padding(length))?;
                value
            }
            XSETTINGS_COLOR => X11SettingValue::Color([
                cursor.short()?,
                cursor.short()?,
                cursor.short()?,
                cursor.short()?,
            ]),
            _ => return Err(X11Error::Unsupported("desktop settings record type")),
        };
        entries.push(X11Setting {
            name: std::str::from_utf8(name)
                .map_err(|_| X11Error::Invalid("desktop setting name encoding"))?
                .to_owned(),
            last_change_serial,
            value,
        });
    }
    if cursor.offset != bytes.len() {
        return Err(X11Error::Invalid("desktop settings trailing bytes"));
    }
    Ok((serial, entries))
}

fn desktop_name(name: &[u8]) -> bool {
    !name.is_empty()
        && name.split(|byte| *byte == b'/').all(|part| {
            !part.is_empty()
                && !part[0].is_ascii_digit()
                && part
                    .iter()
                    .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
        })
}

struct DesktopCursor<'a> {
    bytes: &'a [u8],
    offset: usize,
    big_endian: bool,
}

impl<'a> DesktopCursor<'a> {
    fn take(&mut self, length: usize) -> Result<&'a [u8], X11Error> {
        let end = self
            .offset
            .checked_add(length)
            .ok_or(X11Error::Invalid("desktop field extent"))?;
        let result = self
            .bytes
            .get(self.offset..end)
            .ok_or(X11Error::Invalid("short desktop field"))?;
        self.offset = end;
        Ok(result)
    }

    fn word(&mut self) -> Result<u32, X11Error> {
        let bytes = self
            .take(WORD_BYTES)?
            .try_into()
            .map_err(|_| X11Error::Invalid("desktop word"))?;
        Ok(if self.big_endian {
            u32::from_be_bytes(bytes)
        } else {
            u32::from_le_bytes(bytes)
        })
    }

    fn short(&mut self) -> Result<u16, X11Error> {
        let bytes = self
            .take(HALFWORD_BYTES)?
            .try_into()
            .map_err(|_| X11Error::Invalid("desktop halfword"))?;
        Ok(if self.big_endian {
            u16::from_be_bytes(bytes)
        } else {
            u16::from_le_bytes(bytes)
        })
    }
}
