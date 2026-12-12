//! Module: hex_toolkit::desktop_settings
//! Purpose: Fence retained/native settings ownership and explicit capability handoff.
//! Created: 2026-12-06
//! Architecture: A nonreplaceable, nonqueued D-Bus lease guards the selected session. Xfsettingsd
//! is one indivisible provider for XSETTINGS/resources, modes and input. Native takeover also
//! reserves its upstream bus name. Exact scale and native workspace policy have separate leases.

use crate::desktop_bus::{BusMessageKind, BusValue, DesktopBusConnection, DesktopBusError};

pub const SETTINGS_POLICY_NAME: &str = "org.hextk.DesktopSettingsPolicy";
pub const XFSETTINGS_NAME: &str = "org.xfce.SettingsDaemon";
const DO_NOT_QUEUE: u32 = 4;
const PRIMARY_OWNER: u32 = 1;
const BUS: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";
const NAME_HAS_NO_OWNER: &str = "org.freedesktop.DBus.Error.NameHasNoOwner";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DesktopSettingsProvider {
    RetainedXfsettingsd,
    Native,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DesktopSettingsResponsibility {
    XsettingsAndResources,
    OutputConfiguration,
    InputSettings,
    ExactScale,
    WorkspacePolicy,
}

#[derive(Debug)]
pub enum DesktopSettingsError {
    Bus(DesktopBusError),
    Conflict(&'static str),
    Protocol(&'static str),
}

impl std::fmt::Display for DesktopSettingsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bus(error) => write!(f, "settings ownership: {error}"),
            Self::Conflict(name) => {
                write!(f, "settings owner already active or lease lost: {name}")
            }
            Self::Protocol(message) => write!(f, "settings ownership protocol: {message}"),
        }
    }
}

impl std::error::Error for DesktopSettingsError {}

impl From<DesktopBusError> for DesktopSettingsError {
    fn from(error: DesktopBusError) -> Self {
        Self::Bus(error)
    }
}

/// Hold for the entire provider/session lifetime; dropping closes the private connection and
/// releases only its names. No request queues, replaces, stops or starts another provider.
/// Native handoff is permitted only after the whole retained daemon has released its name.
/// A failed handoff preserves the previous mode. Partial helper takeover is intentionally absent:
/// the downloaded xfsettingsd cannot disable those helpers independently. WorkspacePolicy names
/// the native WM policy; the retained daemon may still observe its compatibility workspace mirror.
pub struct DesktopSettingsOwnership {
    bus: DesktopBusConnection,
    provider: DesktopSettingsProvider,
}

impl DesktopSettingsOwnership {
    pub fn connect_session() -> Result<Self, DesktopSettingsError> {
        Self::acquire(
            DesktopBusConnection::connect_session()?,
            DesktopSettingsProvider::RetainedXfsettingsd,
        )
    }

    pub fn acquire(
        mut bus: DesktopBusConnection,
        provider: DesktopSettingsProvider,
    ) -> Result<Self, DesktopSettingsError> {
        if bus.request_name(SETTINGS_POLICY_NAME, DO_NOT_QUEUE)? != PRIMARY_OWNER {
            return Err(DesktopSettingsError::Conflict(SETTINGS_POLICY_NAME));
        }
        let mut lease = Self {
            bus,
            provider: DesktopSettingsProvider::RetainedXfsettingsd,
        };
        lease.handoff(provider)?;
        Ok(lease)
    }

    pub fn provider(
        &self,
        responsibility: DesktopSettingsResponsibility,
    ) -> DesktopSettingsProvider {
        match responsibility {
            DesktopSettingsResponsibility::ExactScale
            | DesktopSettingsResponsibility::WorkspacePolicy => DesktopSettingsProvider::Native,
            _ => self.provider,
        }
    }

    pub fn check(&mut self) -> Result<(), DesktopSettingsError> {
        self.bus.take_pending();
        if self.bus.get_name_owner(SETTINGS_POLICY_NAME)? != self.bus.unique_name() {
            return Err(DesktopSettingsError::Conflict(SETTINGS_POLICY_NAME));
        }
        if self.provider == DesktopSettingsProvider::Native
            && self.bus.get_name_owner(XFSETTINGS_NAME)? != self.bus.unique_name()
        {
            return Err(DesktopSettingsError::Conflict(XFSETTINGS_NAME));
        }
        Ok(())
    }

    /// Only changes capability ownership, never implements a helper. Before Native callers
    /// must stop the retained daemon and verify platform resources are released; after Retained
    /// they may launch xfsettingsd. Native names are nonreplaceable while this lease is alive.
    pub fn handoff(
        &mut self,
        provider: DesktopSettingsProvider,
    ) -> Result<(), DesktopSettingsError> {
        self.check()?;
        if provider == self.provider {
            return Ok(());
        }
        if provider == DesktopSettingsProvider::Native {
            if self.bus.request_name(XFSETTINGS_NAME, DO_NOT_QUEUE)? != PRIMARY_OWNER {
                return Err(DesktopSettingsError::Conflict(XFSETTINGS_NAME));
            }
        } else {
            let reply = self.bus.call(
                BUS,
                BUS_PATH,
                BUS,
                "ReleaseName",
                vec![BusValue::String(XFSETTINGS_NAME.into())],
            )?;
            if reply.kind != BusMessageKind::MethodReturn
                || reply.body != [BusValue::U32(PRIMARY_OWNER)]
            {
                return Err(DesktopSettingsError::Protocol("ReleaseName result"));
            }
        }
        self.provider = provider;
        Ok(())
    }

    pub fn retained_owner(&mut self) -> Result<Option<String>, DesktopSettingsError> {
        self.check()?;
        let reply = self.bus.call(
            BUS,
            BUS_PATH,
            BUS,
            "GetNameOwner",
            vec![BusValue::String(XFSETTINGS_NAME.into())],
        )?;
        match (reply.kind, reply.body.as_slice()) {
            (BusMessageKind::MethodReturn, [BusValue::String(owner)]) if owner.starts_with(':') => {
                if owner == self.bus.unique_name() {
                    Ok(None)
                } else {
                    Ok(Some(owner.clone()))
                }
            }
            (BusMessageKind::Error, _)
                if reply.error_name.as_deref() == Some(NAME_HAS_NO_OWNER) =>
            {
                Ok(None)
            }
            _ => Err(DesktopSettingsError::Protocol("GetNameOwner result")),
        }
    }
}
