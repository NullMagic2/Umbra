//! Module: hex_toolkit.x11.composite
//! Purpose: Own manual native redirection, Damage resources and qualified notifications.
//! Created: 2026-10-28
//! Architecture: Serialized X11 worker requests negotiate Composite, Damage and XFixes.
//! Shared status records the native state the worker wrote, even after caller cancellation;
//! weak native records retire abandoned redirection before subsequent worker jobs.
//! GTK3.24.52 gdkwindow-x11.c and gdkdisplay-x11.c define the source policy;
//! X.Org Composite0.4, Damage1.1 and XFixes region wire specifications define layouts.
//! No external implementation or host validation is included.

use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};

pub(super) const DAMAGE_OFFERED_VERSION: (u32, u32) = (1, 1);
const COMPOSITE_REDIRECT: u8 = 1;
const COMPOSITE_UNREDIRECT: u8 = 3;
const COMPOSITE_MANUAL: u8 = 1;
const COMPOSITE_WINDOW_BYTES: usize = WORD_BYTES * 3;
const DAMAGE_CREATE: u8 = 1;
const DAMAGE_DESTROY: u8 = 2;
const DAMAGE_SUBTRACT: u8 = 3;
const DAMAGE_BOUNDING_BOX: u8 = 2;
const DAMAGE_MORE: u8 = 0x80;
const DAMAGE_CREATE_BYTES: usize = WORD_BYTES * 4;
const DAMAGE_RESOURCE_BYTES: usize = WORD_BYTES * 2;
const DAMAGE_SUBTRACT_BYTES: usize = WORD_BYTES * 4;
const DAMAGE_AREA_OFFSET: usize = WORD_BYTES * 4;
const DAMAGE_NOTIFY_MINIMUM_TYPE: u8 = 64;
const XFIXES_CREATE_REGION: u8 = 5;
const XFIXES_DESTROY_REGION: u8 = 10;
const XFIXES_REGION_RECTANGLE_BYTES: usize = WORD_BYTES * 4;
const COMPOSITE_BAD_WINDOW: u8 = 3;

/// Native redirection and Damage resource as last written by the worker.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct X11CompositeState {
    pub enabled: bool,
    pub damage: Option<u32>,
}

#[derive(Debug, Default)]
struct CompositeShared {
    state: Mutex<X11CompositeState>,
    pending: AtomicUsize,
}

/// Connection/window identity is immutable; the worker updates the state after writes even if
/// the future was dropped.
#[derive(Clone, Debug)]
pub struct X11CompositeStatus {
    window: X11Window,
    shared: Arc<CompositeShared>,
}

impl X11CompositeStatus {
    pub(crate) fn new(window: X11Window) -> Self {
        Self {
            window,
            shared: Arc::default(),
        }
    }

    pub fn snapshot(&self) -> X11CompositeState {
        *self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn set(&self, state: X11CompositeState) {
        *self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = state;
    }

    pub fn has_pending(&self) -> bool {
        self.shared.pending.load(Ordering::Acquire) != 0
    }

    pub(crate) fn command(&self, enabled: bool) -> X11CompositeCommand {
        self.shared.pending.fetch_add(1, Ordering::AcqRel);
        X11CompositeCommand(Arc::new(CompositeCommandInner {
            status: self.clone(),
            enabled,
        }))
    }
}

#[derive(Clone, Debug)]
pub struct X11CompositeCommand(Arc<CompositeCommandInner>);

#[derive(Debug)]
struct CompositeCommandInner {
    status: X11CompositeStatus,
    enabled: bool,
}

impl Drop for CompositeCommandInner {
    fn drop(&mut self) {
        self.status.shared.pending.fetch_sub(1, Ordering::AcqRel);
    }
}

impl X11CompositeCommand {
    pub(super) fn status(&self) -> &X11CompositeStatus {
        &self.0.status
    }
    pub(super) fn enabled(&self) -> bool {
        self.0.enabled
    }
}

#[derive(Clone)]
pub(super) struct CompositeRecord {
    window: X11Window,
    shared: Weak<CompositeShared>,
    composite: u8,
    damage_opcode: u8,
    damage_error: u8,
    fixes: u8,
    event: u8,
    redirected: bool,
    damage: Option<u32>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11CompositeDamage {
    pub drawable: u32,
    pub damage: u32,
    pub time_ms: u32,
    pub area: X11WindowGeometry,
    pub geometry: X11WindowGeometry,
    pub more: bool,
}

impl X11Connection {
    pub(super) fn configure_composite(
        &mut self,
        status: &X11CompositeStatus,
        enabled: bool,
    ) -> Result<(), X11Error> {
        self.check_window(status.window)?;
        if status.snapshot().enabled == enabled {
            return Ok(());
        }
        self.apply_composite(status, enabled)
    }

    fn new_composite_record(
        &mut self,
        status: &X11CompositeStatus,
    ) -> Result<CompositeRecord, X11Error> {
        let composite = self
            .native_extension_version(X11NativeExtension::Composite)?
            .filter(|version| (version.major, version.minor) >= X11_COMPOSITE_REQUIRED_VERSION)
            .ok_or(X11Error::Unsupported("Composite0.4"))?;
        let damage = self
            .native_extension_version(X11NativeExtension::Damage)?
            .filter(|version| version.major >= 1)
            .ok_or(X11Error::Unsupported("Damage1.0"))?;
        let fixes = self
            .native_extension_version(X11NativeExtension::XFixes)?
            .filter(|version| version.major >= 1)
            .ok_or(X11Error::Unsupported("XFixes1.0"))?;
        let X11DesktopResult::Extension {
            present: true,
            first_event,
            first_error,
            ..
        } = self.desktop_operation(X11DesktopOperation::Extension {
            name: X11AtomName::new(b"DAMAGE".to_vec())?,
        })?
        else {
            return Err(X11Error::Unsupported("Damage event advertisement"));
        };
        if !(DAMAGE_NOTIFY_MINIMUM_TYPE..=EVENT_TYPE_MASK).contains(&first_event)
            || first_error == 0
        {
            return Err(X11Error::Invalid("Damage event base"));
        }
        Ok(CompositeRecord {
            window: status.window,
            shared: Arc::downgrade(&status.shared),
            composite: composite.opcode,
            damage_opcode: damage.opcode,
            damage_error: first_error,
            fixes: fixes.opcode,
            event: first_event,
            redirected: false,
            damage: None,
        })
    }

    fn apply_composite(
        &mut self,
        status: &X11CompositeStatus,
        enabled: bool,
    ) -> Result<(), X11Error> {
        let window = status.window;
        let owner = Arc::downgrade(&status.shared);
        if self
            .composites
            .get(&window.id)
            .is_some_and(|record| !record.shared.ptr_eq(&owner))
        {
            return Err(X11Error::Invalid("composite status owner"));
        }
        let mut record = match self.composites.remove(&window.id) {
            Some(record) => record,
            None if !enabled => {
                status.set(X11CompositeState::default());
                return Ok(());
            }
            None => self.new_composite_record(status)?,
        };
        let result = self.write_composite(&mut record, enabled);
        status.set(X11CompositeState {
            enabled: record.redirected,
            damage: record.damage,
        });
        if record.redirected || record.damage.is_some() {
            self.composites.insert(window.id, record);
        }
        result
    }

    fn write_composite(
        &mut self,
        record: &mut CompositeRecord,
        enabled: bool,
    ) -> Result<(), X11Error> {
        let window = record.window;
        let mut redirect = None;
        if record.redirected != enabled {
            let minor = if enabled {
                COMPOSITE_REDIRECT
            } else {
                COMPOSITE_UNREDIRECT
            };
            let mut bytes = request(record.composite, minor, COMPOSITE_WINDOW_BYTES);
            put_u32(&mut bytes, window.id);
            bytes.extend_from_slice(&[COMPOSITE_MANUAL, 0, 0, 0]);
            redirect = Some(self.send(&bytes)?);
            record.redirected = enabled;
        }
        let previous_damage = record.damage;
        let mut damage_request = None;
        if enabled && record.damage.is_none() {
            let id = self.allocate_resource()?;
            let mut bytes = request(record.damage_opcode, DAMAGE_CREATE, DAMAGE_CREATE_BYTES);
            put_u32(&mut bytes, id);
            put_u32(&mut bytes, window.id);
            bytes.extend_from_slice(&[DAMAGE_BOUNDING_BOX, 0, 0, 0]);
            damage_request = Some(self.send(&bytes)?);
            record.damage = Some(id);
        } else if let Some(id) = record.damage.filter(|_| !enabled) {
            let mut bytes = request(record.damage_opcode, DAMAGE_DESTROY, DAMAGE_RESOURCE_BYTES);
            put_u32(&mut bytes, id);
            damage_request = Some(self.send(&bytes)?);
            record.damage = None;
        }
        // DamageCreate may notify before the ordering reply; keep native identity visible
        // to the decoder while that reply is read, without a map borrow across I/O.
        self.composites.insert(window.id, record.clone());
        let barrier = self.synchronize();
        self.composites.remove(&window.id);
        let barrier = barrier?;
        let failed = |request: Option<X11Request>| {
            let request = request?;
            barrier.errors.iter().copied().find(|error| {
                error.sequence == request.sequence as u16 && error.major_opcode == request.opcode
            })
        };
        let mut rejection = None;
        if let Some(error) = failed(redirect) {
            let already_gone =
                !enabled && error.code == COMPOSITE_BAD_WINDOW && error.bad_value == window.id;
            if !already_gone {
                record.redirected = !enabled;
                rejection = Some(error);
            }
        }
        if let Some(error) = failed(damage_request) {
            let already_destroyed = !enabled
                && error.code == record.damage_error
                && previous_damage == Some(error.bad_value);
            if !already_destroyed {
                record.damage = previous_damage;
                rejection.get_or_insert(error);
            }
        }
        rejection.map_or(Ok(()), |error| Err(X11Error::ServerRequest(error)))
    }

    pub(crate) fn drain_abandoned_composites(&mut self) -> Result<(), X11Error> {
        let abandoned: Vec<u32> = self
            .composites
            .iter()
            .filter(|(_, record)| record.shared.strong_count() == 0)
            .map(|(window, _)| *window)
            .collect();
        for window in abandoned {
            let Some(mut record) = self.composites.remove(&window) else {
                continue;
            };
            let status = X11CompositeStatus::new(record.window);
            record.shared = Arc::downgrade(&status.shared);
            if !self.windows.contains(&window) {
                record.redirected = false;
            }
            self.composites.insert(window, record);
            if let Err(error) = self.apply_composite(&status, false) {
                return self.close_with(error);
            }
        }
        Ok(())
    }

    pub(super) fn classify_composite_damage(
        &mut self,
        event: &mut X11Event,
    ) -> Result<(), X11Error> {
        if event.synthetic {
            return Ok(());
        }
        let X11EventKind::Opaque { event_type, bytes } = &event.kind else {
            return Ok(());
        };
        let mut fields = Cursor::new(bytes);
        fields.skip(WORD_BYTES)?;
        let drawable = fields.u32()?;
        let damage = fields.u32()?;
        let Some(record) = self.composites.get(&drawable).filter(|record| {
            record.event == *event_type
                && record.damage == Some(damage)
                && record.shared.strong_count() != 0
        }) else {
            return Ok(());
        };
        let damage_opcode = record.damage_opcode;
        let fixes = record.fixes;
        let time_ms = fields.u32()?;
        let mut geometry = || -> Result<X11WindowGeometry, X11Error> {
            Ok(X11WindowGeometry {
                x: fields.i16()?,
                y: fields.i16()?,
                width: fields.u16()?,
                height: fields.u16()?,
            })
        };
        let area = geometry()?;
        let window_geometry = geometry()?;
        if bytes[1] & !DAMAGE_MORE != DAMAGE_BOUNDING_BOX {
            return Err(X11Error::Invalid("Damage report level"));
        }
        let region = self.allocate_resource()?;
        let mut create = request(fixes, XFIXES_CREATE_REGION, XFIXES_REGION_RECTANGLE_BYTES);
        put_u32(&mut create, region);
        create.extend_from_slice(
            &bytes[DAMAGE_AREA_OFFSET..DAMAGE_AREA_OFFSET + NATIVE_SHAPE_RECTANGLE_BYTES],
        );
        let mut subtract = request(damage_opcode, DAMAGE_SUBTRACT, DAMAGE_SUBTRACT_BYTES);
        put_u32(&mut subtract, damage);
        put_u32(&mut subtract, region);
        put_u32(&mut subtract, 0);
        let mut destroy = request(fixes, XFIXES_DESTROY_REGION, DAMAGE_RESOURCE_BYTES);
        put_u32(&mut destroy, region);
        let more = bytes[1] & DAMAGE_MORE != 0;
        for bytes in [create, subtract, destroy] {
            self.send(&bytes)?;
        }
        event.kind = X11EventKind::Damage(X11CompositeDamage {
            drawable,
            damage,
            time_ms,
            area,
            geometry: window_geometry,
            more,
        });
        Ok(())
    }
}
