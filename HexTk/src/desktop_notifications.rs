//! Module: hex_toolkit::desktop_notifications
//! Purpose: Submit owned native notifications with local suppression and explicit event dispatch.
//! Created: 2026-10-06
//! Architecture: A worker thread with a bounded queue owns desktop_bus traffic; shared policy
//! gates Notify.
//! UI callers dispatch Signal events explicitly. Service-scoped handles guard native IDs.
//! Protocol: freedesktop Desktop Notifications specification 1.3,
//! https://specifications.freedesktop.org/notification/latest-single/.

use crate::desktop_bus::{
    BusMessage, BusMessageKind, BusValue, DesktopBusConnection, DesktopBusError,
};
use crate::identity::OwnerId;
use crate::signal::{HandlerId, Signal};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, TryLockError, Weak};
use std::task::{Context, Poll, Waker};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Worker command queue (backpressure) and service event queue; event overflow increments a
/// loss counter instead of growing with server traffic.
pub const MAX_NOTIFICATION_COMMANDS: usize = 32;
pub const MAX_NOTIFICATION_EVENTS: usize = 256;
pub const DEFAULT_NOTIFICATION_ACTION: &str = "default";

const SERVICE: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
const INTERFACE: &str = SERVICE;
const BUS_SERVICE: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";
const BUS_INTERFACE: &str = BUS_SERVICE;
const MAX_BUS_NAME: usize = 255;
const WORKER_TICK: Duration = Duration::from_millis(100);
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
const SERVER_EXPIRATION: i32 = -1;
const EXPIRED_REASON: u32 = 1;
const DISMISSED_REASON: u32 = 2;
const CLOSED_REASON: u32 = 3;
const POLICY_SCHEMA_VERSION: u64 = 1;
const POLICY_FIELDS: [&str; 4] = ["schema_version", "enabled", "muted", "muted_products"];
const IMAGE_RGB_CHANNELS: u32 = 3;
const IMAGE_RGBA_CHANNELS: u32 = 4;
const IMAGE_BITS_PER_SAMPLE: i32 = 8;
const IMAGE_DATA_HINT: &str = "image-data";

/// Policy bounds: product keys are at most MAX_PRODUCT_ID_BYTES, a configuration mutes at most
/// MAX_MUTED_PRODUCTS keys and a restored document is at most MAX_POLICY_DOCUMENT_BYTES.
pub const MAX_PRODUCT_ID_BYTES: usize = 128;
pub const MAX_MUTED_PRODUCTS: usize = 256;
pub const MAX_POLICY_DOCUMENT_BYTES: usize = 64 * 1024;

/// Nonempty stable caller key of at most MAX_PRODUCT_ID_BYTES, independent of app name; ASCII
/// letters, digits, period, underscore and hyphen, without case normalization.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct ProductId(Arc<str>);

impl ProductId {
    pub fn new(value: &str) -> Result<Self, NotificationError> {
        if value.is_empty()
            || value.len() > MAX_PRODUCT_ID_BYTES
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        {
            return Err(NotificationError::InvalidProduct);
        }
        Ok(Self(Arc::from(value)))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Local suppression precedence: disabled, global mute, then product mute. This
/// controls this policy's client submissions, not other applications or host settings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NotificationSuppression {
    Disabled,
    GlobalMuted,
    ProductMuted,
}

/// Complete caller-persisted local configuration; muted product keys must be
/// distinct. The default enables submissions without muting them.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NotificationPolicyConfig {
    pub enabled: bool,
    pub muted: bool,
    pub muted_products: Vec<ProductId>,
}

impl Default for NotificationPolicyConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            muted: false,
            muted_products: Vec::new(),
        }
    }
}

impl NotificationPolicyConfig {
    fn validate(&self) -> Result<(), NotificationError> {
        if self.muted_products.len() > MAX_MUTED_PRODUCTS {
            return Err(NotificationError::TooManyProducts);
        }
        for (index, product) in self.muted_products.iter().enumerate() {
            if self.muted_products[..index].contains(product) {
                return Err(NotificationError::DuplicateProduct);
            }
        }
        Ok(())
    }
}

/// Configuration parse/commit failure keeping original causes. Unsupported versions, fields
/// and types reject without changing policy; no host or file access.
#[derive(Debug)]
pub enum NotificationPolicyDocumentError {
    Schema(&'static str),
    Json(serde_json::Error),
    Policy(NotificationError),
}

impl std::fmt::Display for NotificationPolicyDocumentError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Schema(reason) => {
                write!(formatter, "invalid notification policy schema: {reason}")
            }
            Self::Json(error) => std::fmt::Display::fmt(error, formatter),
            Self::Policy(error) => std::fmt::Display::fmt(error, formatter),
        }
    }
}

impl std::error::Error for NotificationPolicyDocumentError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Json(error) => Some(error),
            Self::Policy(error) => Some(error),
            _ => None,
        }
    }
}

// Called only after JSON syntax/root validation. Skip complete string tokens so
// braces, commas and escaped field names cannot disguise duplicate root fields.

fn reject_duplicate_policy_fields(document: &str) -> Result<(), NotificationPolicyDocumentError> {
    let bytes = document.as_bytes();
    let mut fields = Vec::new();
    let mut depth = 0usize;
    let mut offset = 0usize;
    let mut expect_key = false;
    while offset < bytes.len() {
        match bytes[offset] {
            b'"' => {
                let start = offset;
                offset += 1;
                while offset < bytes.len() && bytes[offset] != b'"' {
                    offset += if bytes[offset] == b'\\' { 2 } else { 1 };
                }
                if offset >= bytes.len() {
                    return Err(NotificationPolicyDocumentError::Schema(
                        "unterminated field token",
                    ));
                }
                if depth == 1 && expect_key {
                    let field: String = serde_json::from_str(&document[start..=offset])
                        .map_err(NotificationPolicyDocumentError::Json)?;
                    if fields.contains(&field) {
                        return Err(NotificationPolicyDocumentError::Schema(
                            "duplicate configuration field",
                        ));
                    }
                    fields.push(field);
                    expect_key = false;
                }
            }
            b'{' => {
                if depth == 0 {
                    expect_key = true;
                }
                depth += 1;
            }
            b'[' => depth += 1,
            b'}' | b']' => depth -= 1,
            b',' if depth == 1 => expect_key = true,
            _ => {}
        }
        offset += 1;
    }
    Ok(())
}

/// Shared policy; mutation and final authorization use one short mutex with no socket I/O or hooks.
/// Changes suppress future sends but never retract in-flight ones; urgency never bypasses it.
#[derive(Clone)]
pub struct NotificationPolicy {
    state: Arc<Mutex<NotificationPolicyConfig>>,
}

impl Default for NotificationPolicy {
    fn default() -> Self {
        Self::new()
    }
}

impl NotificationPolicy {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(NotificationPolicyConfig::default())),
        }
    }

    // No user code runs under this lock, so a poisoned guard still holds consistent state.
    fn lock(&self) -> std::sync::MutexGuard<'_, NotificationPolicyConfig> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn config(&self) -> NotificationPolicyConfig {
        self.lock().clone()
    }

    /// Atomically replace validated configuration; returns whether it changed. Duplicate
    /// products and more than MAX_MUTED_PRODUCTS keys reject without change.
    pub fn replace_config(
        &self,
        config: NotificationPolicyConfig,
    ) -> Result<bool, NotificationError> {
        config.validate()?;
        let mut state = self.lock();
        if *state == config {
            return Ok(false);
        }
        *state = config;
        Ok(true)
    }

    /// Export the configuration as versioned JSON without host access; the bounded key count and
    /// length keep every export within MAX_POLICY_DOCUMENT_BYTES, so it always restores.
    pub fn export_json(&self) -> Result<String, NotificationPolicyDocumentError> {
        let config = self.config();
        let products: Vec<_> = config
            .muted_products
            .iter()
            .map(ProductId::as_str)
            .collect();
        let document = serde_json::json!({
            "schema_version": POLICY_SCHEMA_VERSION,
            "enabled": config.enabled,
            "muted": config.muted,
            "muted_products": products,
        });
        serde_json::to_string(&document).map_err(NotificationPolicyDocumentError::Json)
    }

    /// Parse and commit once via replace_config; oversized documents, invalid fields, products and
    /// versions reject. No file I/O or closing of accepted notifications.
    pub fn restore_json(&self, document: &str) -> Result<bool, NotificationPolicyDocumentError> {
        if document.len() > MAX_POLICY_DOCUMENT_BYTES {
            return Err(NotificationPolicyDocumentError::Schema("document size"));
        }
        let value: serde_json::Value =
            serde_json::from_str(document).map_err(NotificationPolicyDocumentError::Json)?;
        let object = value
            .as_object()
            .ok_or(NotificationPolicyDocumentError::Schema(
                "root must be an object",
            ))?;
        if object.len() != POLICY_FIELDS.len()
            || POLICY_FIELDS
                .iter()
                .any(|field| !object.contains_key(*field))
        {
            return Err(NotificationPolicyDocumentError::Schema(
                "configuration fields",
            ));
        }
        reject_duplicate_policy_fields(document)?;
        if object
            .get("schema_version")
            .and_then(serde_json::Value::as_u64)
            != Some(POLICY_SCHEMA_VERSION)
        {
            return Err(NotificationPolicyDocumentError::Schema(
                "unsupported schema version",
            ));
        }
        let enabled = object
            .get("enabled")
            .and_then(serde_json::Value::as_bool)
            .ok_or(NotificationPolicyDocumentError::Schema(
                "enabled must be boolean",
            ))?;
        let muted = object
            .get("muted")
            .and_then(serde_json::Value::as_bool)
            .ok_or(NotificationPolicyDocumentError::Schema(
                "muted must be boolean",
            ))?;
        let products = object
            .get("muted_products")
            .and_then(serde_json::Value::as_array)
            .ok_or(NotificationPolicyDocumentError::Schema(
                "muted_products must be an array",
            ))?;
        let mut muted_products = Vec::with_capacity(products.len());
        for product in products {
            let key = product
                .as_str()
                .ok_or(NotificationPolicyDocumentError::Schema(
                    "product must be a string",
                ))?;
            muted_products
                .push(ProductId::new(key).map_err(NotificationPolicyDocumentError::Policy)?);
        }
        self.replace_config(NotificationPolicyConfig {
            enabled,
            muted,
            muted_products,
        })
        .map_err(NotificationPolicyDocumentError::Policy)
    }

    /// Each setter returns whether the configuration changed; muting a new product while
    /// MAX_MUTED_PRODUCTS are muted changes nothing and returns false.
    pub fn set_enabled(&self, enabled: bool) -> bool {
        std::mem::replace(&mut self.lock().enabled, enabled) != enabled
    }

    pub fn set_muted(&self, muted: bool) -> bool {
        std::mem::replace(&mut self.lock().muted, muted) != muted
    }

    pub fn set_product_muted(&self, product: &ProductId, muted: bool) -> bool {
        let mut state = self.lock();
        let existing = state
            .muted_products
            .iter()
            .position(|candidate| candidate == product);
        match (existing, muted) {
            (None, true) if state.muted_products.len() < MAX_MUTED_PRODUCTS => {
                state.muted_products.push(product.clone())
            }
            (Some(index), false) => {
                state.muted_products.remove(index);
            }
            _ => return false,
        }
        true
    }

    fn gate(&self, product: &ProductId) -> Option<NotificationSuppression> {
        let state = self.lock();
        if !state.enabled {
            Some(NotificationSuppression::Disabled)
        } else if state.muted {
            Some(NotificationSuppression::GlobalMuted)
        } else if state.muted_products.contains(product) {
            Some(NotificationSuppression::ProductMuted)
        } else {
            None
        }
    }
}

/// Text is XML-escaped only for a server advertising body-markup; explicit
/// Markup requires that capability and passes unchanged. Neither proves rendering.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NotificationBody {
    Text(String),
    Markup(String),
}

/// Unique nonempty action key and localized label. The default key represents whole
/// notification activation; a server may ignore actions despite accepting the request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NotificationAction {
    pub id: String,
    pub label: String,
}

impl NotificationAction {
    pub fn default_action(label: String) -> Self {
        Self {
            id: DEFAULT_NOTIFICATION_ACTION.into(),
            label,
        }
    }
}

/// Immutable RGB8/RGBA8 caller bytes with dimensions and byte row stride.
/// Bytes pass unchanged; into_bytes returns the original allocation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NotificationImageData {
    width: u32,
    height: u32,
    row_stride: u32,
    has_alpha: bool,
    bytes: Vec<u8>,
}

impl NotificationImageData {
    /// Adopt RGB/RGBA bytes after checked stride and complete-row admission.
    pub fn new(
        width: u32,
        height: u32,
        row_stride: u32,
        has_alpha: bool,
        bytes: Vec<u8>,
    ) -> Result<Self, NotificationError> {
        let image = Self {
            width,
            height,
            row_stride,
            has_alpha,
            bytes,
        };
        image.validate()?;
        Ok(image)
    }

    pub const fn dimensions(&self) -> [u32; 2] {
        [self.width, self.height]
    }

    pub const fn row_stride(&self) -> u32 {
        self.row_stride
    }

    pub const fn has_alpha(&self) -> bool {
        self.has_alpha
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    fn validate(&self) -> Result<(), NotificationError> {
        // The wire structure carries i32 dimensions and stride.
        if self.width == 0
            || self.height == 0
            || self.width > i32::MAX as u32
            || self.height > i32::MAX as u32
            || self.row_stride > i32::MAX as u32
        {
            return Err(NotificationError::InvalidRequest("image dimensions"));
        }
        let channels = if self.has_alpha {
            IMAGE_RGBA_CHANNELS
        } else {
            IMAGE_RGB_CHANNELS
        };
        let row_bytes = u64::from(self.width) * u64::from(channels);
        let stride = u64::from(self.row_stride);
        let full = stride * u64::from(self.height);
        let minimum = stride * u64::from(self.height - 1) + row_bytes;
        let length = self.bytes.len() as u64;
        if stride < row_bytes || (length != minimum && length != full) {
            return Err(NotificationError::InvalidRequest(
                "image stride or byte length",
            ));
        }
        Ok(())
    }

    fn wire_value(&self) -> BusValue {
        let channels = if self.has_alpha {
            IMAGE_RGBA_CHANNELS
        } else {
            IMAGE_RGB_CHANNELS
        };
        BusValue::Struct(vec![
            BusValue::I32(self.width as i32),
            BusValue::I32(self.height as i32),
            BusValue::I32(self.row_stride as i32),
            BusValue::Bool(self.has_alpha),
            BusValue::I32(IMAGE_BITS_PER_SAMPLE),
            BusValue::I32(channels as i32),
            BusValue::ByteArray(self.bytes.clone()),
        ])
    }
}

/// Bounded hint values; ImageData uses the exact freedesktop image structure and
/// is admitted only for image-data. Standard keys require their specified types.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NotificationHintValue {
    Text(String),
    Bool(bool),
    I32(i32),
    U32(u32),
    Byte(u8),
    ImageData(NotificationImageData),
}

/// One named variant hint. Duplicate keys and a custom urgency key reject.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NotificationHint {
    pub name: String,
    pub value: NotificationHintValue,
}

impl NotificationHint {
    pub fn image_data(image: NotificationImageData) -> Self {
        Self {
            name: IMAGE_DATA_HINT.into(),
            value: NotificationHintValue::ImageData(image),
        }
    }
}

/// Protocol urgency bytes are Low=0, Normal=1 and Critical=2. No level bypasses
/// suppression; the service retains authority over actual expiration.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum NotificationUrgency {
    Low,
    #[default]
    Normal,
    Critical,
}

/// Expiry uses protocol -1 for server default, 0 for no automatic expiry, or
/// positive caller milliseconds fitting i32. These remain requests to the server.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum NotificationExpiration {
    #[default]
    ServerDefault,
    Never,
    Milliseconds(u32),
}

/// Owned, revalidated submission: product is a stable policy key; icon names are server-defined.
/// Summary is nonempty, strings NUL-free; acceptance does not guarantee display.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NotificationRequest {
    pub product: ProductId,
    pub app_name: String,
    pub icon: String,
    pub summary: String,
    pub body: NotificationBody,
    pub actions: Vec<NotificationAction>,
    pub hints: Vec<NotificationHint>,
    pub expiration: NotificationExpiration,
    pub urgency: NotificationUrgency,
}

impl NotificationRequest {
    /// Construct a summary-only request, with literal empty body and server expiry.
    pub fn new(product: ProductId, summary: String) -> Result<Self, NotificationError> {
        let request = Self {
            product,
            app_name: String::new(),
            icon: String::new(),
            summary,
            body: NotificationBody::Text(String::new()),
            actions: Vec::new(),
            hints: Vec::new(),
            expiration: NotificationExpiration::default(),
            urgency: NotificationUrgency::default(),
        };
        request.validate()?;
        Ok(request)
    }

    /// Validate strings and standard hint types without host traffic; the bus encoder enforces
    /// the message size.
    pub fn validate(&self) -> Result<(), NotificationError> {
        if self.summary.is_empty() {
            return Err(NotificationError::InvalidRequest("empty summary"));
        }
        let add = |text: &str| -> Result<(), NotificationError> {
            if text.contains('\0') {
                return Err(NotificationError::InvalidRequest("embedded NUL"));
            }
            Ok(())
        };
        add(&self.app_name)?;
        add(&self.icon)?;
        add(&self.summary)?;
        match &self.body {
            NotificationBody::Text(body) | NotificationBody::Markup(body) => add(body)?,
        }
        for (index, action) in self.actions.iter().enumerate() {
            if action.id.is_empty() || self.actions[..index].iter().any(|old| old.id == action.id) {
                return Err(NotificationError::InvalidRequest(
                    "empty or duplicate action",
                ));
            }
            add(&action.id)?;
            add(&action.label)?;
        }
        let mut x = false;
        let mut y = false;
        for (index, hint) in self.hints.iter().enumerate() {
            if hint.name.is_empty()
                || hint.name == "urgency"
                || self.hints[..index].iter().any(|old| old.name == hint.name)
            {
                return Err(NotificationError::InvalidRequest(
                    "reserved or duplicate hint",
                ));
            }
            add(&hint.name)?;
            let valid = match hint.name.as_str() {
                "category" | "desktop-entry" | "image-path" | "sound-file" | "sound-name" => {
                    matches!(hint.value, NotificationHintValue::Text(_))
                }
                "action-icons" | "resident" | "suppress-sound" | "transient" => {
                    matches!(hint.value, NotificationHintValue::Bool(_))
                }
                "x" | "y" => matches!(hint.value, NotificationHintValue::I32(_)),
                IMAGE_DATA_HINT => matches!(hint.value, NotificationHintValue::ImageData(_)),
                "image_data" | "icon_data" => false,
                _ => hint.name.starts_with("x-") || hint.name == "image_path",
            };
            if !valid
                || (hint.name == "image_path"
                    && !matches!(hint.value, NotificationHintValue::Text(_)))
            {
                return Err(NotificationError::InvalidRequest(
                    "unsupported hint or wrong type",
                ));
            }
            if let NotificationHintValue::Text(value) = &hint.value {
                add(value)?;
            }
            if let NotificationHintValue::ImageData(image) = &hint.value {
                if hint.name != IMAGE_DATA_HINT {
                    return Err(NotificationError::InvalidRequest(
                        "image payload requires image-data hint",
                    ));
                }
                image.validate()?;
            }
            x |= hint.name == "x";
            y |= hint.name == "y";
        }
        if x != y {
            return Err(NotificationError::InvalidRequest("x and y must be paired"));
        }
        if let NotificationExpiration::Milliseconds(value) = self.expiration {
            if value == 0 || value > i32::MAX as u32 {
                return Err(NotificationError::InvalidRequest("expiration range"));
            }
        }
        Ok(())
    }
}

/// Opaque client/service epoch and native ID; handles are process-local and never survive a
/// service restart. server_id is diagnostic; server_owner is the owner at acceptance.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NotificationHandle {
    client: OwnerId,
    epoch: u64,
    generation: u64,
    server_id: u32,
    server_owner: Arc<str>,
}

impl NotificationHandle {
    pub fn server_id(&self) -> u32 {
        self.server_id
    }

    pub fn server_owner(&self) -> &str {
        &self.server_owner
    }
}

/// Owned advisory service capabilities, scoped to a captured server epoch.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NotificationCapabilities {
    pub server_owner: String,
    pub server_epoch: u64,
    pub names: Vec<String>,
}

impl NotificationCapabilities {
    pub fn supports(&self, name: &str) -> bool {
        self.names.iter().any(|candidate| candidate == name)
    }
}

/// Accepted means a nonzero method-accepted ID, not presentation. CloseAccepted is an
/// acknowledgment; Suppressed has no native ID.
#[derive(Debug)]
pub enum NotificationOutcome {
    Accepted(NotificationHandle),
    CloseAccepted(NotificationHandle),
    Capabilities(NotificationCapabilities),
    Suppressed(NotificationSuppression),
}

/// Failures; never auto-retry SendUncertain or OwnerChanged (a toast may exist).
/// Bus keeps the original discovery/transport cause; Busy is mutex contention.
#[derive(Debug)]
pub enum NotificationError {
    InvalidProduct,
    DuplicateProduct,
    TooManyProducts,
    InvalidRequest(&'static str),
    Backpressure,
    Busy,
    Closed,
    Cancelled,
    AlreadyTaken,
    WorkerUnavailable(String),
    WorkerPanicked,
    ForeignHandle,
    StaleHandle,
    AlreadyClosing,
    ProductMismatch,
    CapabilityMissing(&'static str),
    Protocol(&'static str),
    Bus(DesktopBusError),
    /// Native ID collision: expected is the replacement ID or zero for a new
    /// request; actual is the accepted ID that cannot safely be tracked.
    UnexpectedId {
        expected: u32,
        actual: u32,
    },
    /// Original error name/body; from_daemon identifies an authenticated daemon
    /// routing/deadline error that can still follow dispatch.
    Service {
        name: Option<String>,
        from_daemon: bool,
        body: Vec<BusValue>,
    },
    /// Notify was attempted but its accepted identity is unavailable or untrustworthy.
    SendUncertain(Box<NotificationError>),
    /// Epoch changed after Notify; accepted_id retains any valid response ID and
    /// cause retains an original failure to confirm ownership.
    OwnerChanged {
        accepted_id: Option<u32>,
        cause: Option<Box<NotificationError>>,
    },
    /// Close was attempted but acknowledgment is uncertain.
    CloseUncertain(Box<NotificationError>),
}

impl std::fmt::Display for NotificationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "desktop notification failure: {self:?}")
    }
}

impl std::error::Error for NotificationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Bus(error) => Some(error),
            Self::SendUncertain(error) | Self::CloseUncertain(error) => Some(error.as_ref()),
            Self::OwnerChanged {
                cause: Some(error), ..
            } => Some(error.as_ref()),
            _ => None,
        }
    }
}

/// Native closed reason; Requested means CloseNotification and unknown/reserved
/// integers remain raw rather than being coerced to a known reason.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NotificationClosedReason {
    Expired,
    Dismissed,
    Requested,
    Other(u32),
}

/// Owned authenticated service events; callbacks run only in dispatch_events. The wire has no
/// generation tag, so a queued old action can map to a replacement.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NotificationEvent {
    Action {
        notification: NotificationHandle,
        product: ProductId,
        action: String,
    },
    Closed {
        notification: NotificationHandle,
        product: ProductId,
        reason: NotificationClosedReason,
    },
    ActivationToken {
        notification: NotificationHandle,
        product: ProductId,
        token: String,
    },
    ServerChanged {
        previous: Option<String>,
        current: Option<String>,
        invalidated: usize,
    },
}

/// Events dispatched by one batch and events lost to the bounded queue since the last batch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NotificationDispatchReport {
    pub dispatched: usize,
    pub dropped_events: u64,
}

/// Running includes discovery, not only Notify, and cannot retract native effects.
/// Completed owns a ready result; Taken records its once-only transfer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NotificationStatus {
    Queued,
    Running,
    Completed,
    Taken,
}

struct Completion {
    status: NotificationStatus,
    result: Option<Result<NotificationOutcome, NotificationError>>,
    waker: Option<Waker>,
}

type SharedCompletion = Arc<Mutex<Completion>>;

fn wake(waker: Option<Waker>) {
    if let Some(waker) = waker {
        waker.wake();
    }
}

fn finish(completion: &SharedCompletion, result: Result<NotificationOutcome, NotificationError>) {
    let mut result = Some(result);
    let waker = {
        let mut state = completion
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if matches!(
            state.status,
            NotificationStatus::Completed | NotificationStatus::Taken
        ) {
            None
        } else {
            state.status = NotificationStatus::Completed;
            state.result = result.take();
            state.waker.take()
        }
    };
    drop(result);
    wake(waker);
}

enum Command {
    Notify {
        request: NotificationRequest,
        replace: Option<NotificationHandle>,
    },
    Close(NotificationHandle),
    Capabilities,
}

struct Job {
    id: u64,
    command: Command,
    completion: SharedCompletion,
}

struct Queue {
    next_id: u64,
    admitted: usize,
    jobs: VecDeque<Job>,
}

struct Events {
    values: VecDeque<NotificationEvent>,
    dropped: u64,
}

struct Shared {
    owner: OwnerId,
    policy: NotificationPolicy,
    queue: Mutex<Queue>,
    events: Mutex<Events>,
    closing: AtomicBool,
    wake: SyncSender<()>,
}

impl Shared {
    fn notify(&self) {
        let _ = self.wake.try_send(());
    }

    fn event(&self, event: NotificationEvent) {
        let mut events = self
            .events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if events.values.len() == MAX_NOTIFICATION_EVENTS {
            events.dropped = events.dropped.saturating_add(1);
        } else {
            events.values.push_back(event);
        }
    }

    fn release_slot(&self) {
        let mut queue = self
            .queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        queue.admitted -= 1;
    }
}

/// One owned native result; the latest waker wins and repeated ready polls return AlreadyTaken.
/// Cancel/drop suppress queued work only; running sends may finish unobserved.
pub struct NotificationFuture {
    id: u64,
    shared: Weak<Shared>,
    completion: SharedCompletion,
}

impl NotificationFuture {
    fn ready(result: Result<NotificationOutcome, NotificationError>) -> Self {
        Self {
            id: 0,
            shared: Weak::new(),
            completion: Arc::new(Mutex::new(Completion {
                status: NotificationStatus::Completed,
                result: Some(result),
                waker: None,
            })),
        }
    }

    pub fn status(&self) -> NotificationStatus {
        self.completion
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .status
    }

    /// Cancel queued work and reclaim capacity when the short queue lock is available.
    /// Return false after execution/result ownership begins.
    pub fn cancel(&self) -> bool {
        let waker = {
            let mut state = self
                .completion
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.status != NotificationStatus::Queued {
                return false;
            }
            state.status = NotificationStatus::Completed;
            state.result = Some(Err(NotificationError::Cancelled));
            state.waker.take()
        };
        let removed = self.shared.upgrade().and_then(|shared| {
            let mut queue = shared.queue.try_lock().ok()?;
            let position = queue.jobs.iter().position(|job| job.id == self.id)?;
            let removed = queue.jobs.remove(position);
            queue.admitted -= 1;
            removed
        });
        drop(removed);
        wake(waker);
        true
    }
}

impl Future for NotificationFuture {
    type Output = Result<NotificationOutcome, NotificationError>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = self
            .completion
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.status == NotificationStatus::Taken {
            return Poll::Ready(Err(NotificationError::AlreadyTaken));
        }
        if let Some(result) = state.result.take() {
            state.status = NotificationStatus::Taken;
            state.waker = None;
            return Poll::Ready(result);
        }
        state.waker = Some(context.waker().clone());
        Poll::Pending
    }
}

impl Drop for NotificationFuture {
    fn drop(&mut self) {
        self.cancel();
        self.completion
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .waker = None;
    }
}

struct ClientInner {
    shared: Arc<Shared>,
    worker: RefCell<Option<JoinHandle<()>>>,
    events: Signal<NotificationEvent>,
}

impl Drop for ClientInner {
    fn drop(&mut self) {
        self.shared.closing.store(true, Ordering::Release);
        self.shared.notify();
    }
}

/// UI callback owner with a persistent native worker; construction never connects to the bus.
/// Last drop requests nonblocking shutdown; callbacks run only on explicit dispatch.
#[derive(Clone)]
pub struct NotificationClient {
    inner: Rc<ClientInner>,
}

impl NotificationClient {
    pub fn new(policy: NotificationPolicy) -> Result<Self, NotificationError> {
        let (wake, receiver) = sync_channel(1);
        let jobs = VecDeque::with_capacity(MAX_NOTIFICATION_COMMANDS);
        let events = VecDeque::with_capacity(MAX_NOTIFICATION_EVENTS);
        let shared = Arc::new(Shared {
            owner: OwnerId::new(),
            policy,
            queue: Mutex::new(Queue {
                next_id: 0,
                admitted: 0,
                jobs,
            }),
            events: Mutex::new(Events {
                values: events,
                dropped: 0,
            }),
            closing: AtomicBool::new(false),
            wake,
        });
        let worker_shared = shared.clone();
        let worker = thread::Builder::new()
            .name("hex-toolkit-notifications".into())
            .spawn(move || run_worker(worker_shared, receiver))
            .map_err(|error| NotificationError::WorkerUnavailable(error.to_string()))?;
        Ok(Self {
            inner: Rc::new(ClientInner {
                shared,
                worker: RefCell::new(Some(worker)),
                events: Signal::new(),
            }),
        })
    }

    pub fn policy(&self) -> NotificationPolicy {
        self.inner.shared.policy.clone()
    }

    fn submit(&self, command: Command) -> Result<NotificationFuture, NotificationError> {
        let shared = &self.inner.shared;
        if shared.closing.load(Ordering::Acquire) {
            return Err(NotificationError::Closed);
        }
        let mut queue = match shared.queue.try_lock() {
            Ok(queue) => queue,
            Err(TryLockError::WouldBlock) => return Err(NotificationError::Busy),
            Err(TryLockError::Poisoned(_)) => return Err(NotificationError::Closed),
        };
        if shared.closing.load(Ordering::Acquire) {
            return Err(NotificationError::Closed);
        }
        if queue.admitted == MAX_NOTIFICATION_COMMANDS {
            return Err(NotificationError::Backpressure);
        }
        let id = queue.next_id + 1;
        let completion = Arc::new(Mutex::new(Completion {
            status: NotificationStatus::Queued,
            result: None,
            waker: None,
        }));
        queue.next_id = id;
        queue.admitted += 1;
        queue.jobs.push_back(Job {
            id,
            command,
            completion: completion.clone(),
        });
        drop(queue);
        shared.notify();
        Ok(NotificationFuture {
            id,
            shared: Arc::downgrade(shared),
            completion,
        })
    }

    fn notification(
        &self,
        request: NotificationRequest,
        replace: Option<NotificationHandle>,
    ) -> Result<NotificationFuture, NotificationError> {
        request.validate()?;
        if replace
            .as_ref()
            .is_some_and(|handle| handle.client != self.inner.shared.owner)
        {
            return Err(NotificationError::ForeignHandle);
        }
        if let Some(reason) = self.inner.shared.policy.gate(&request.product) {
            return Ok(NotificationFuture::ready(Ok(
                NotificationOutcome::Suppressed(reason),
            )));
        }
        self.submit(Command::Notify { request, replace })
    }

    /// Admit a new notification or return a ready Suppressed result with no native ID.
    pub fn send(
        &self,
        request: NotificationRequest,
    ) -> Result<NotificationFuture, NotificationError> {
        self.notification(request, None)
    }

    /// Replace an active token of the same product, returning a fresh generation and invalidating
    /// the old token. Expiration races may yield a new server ID; no retry.
    pub fn replace(
        &self,
        handle: &NotificationHandle,
        request: NotificationRequest,
    ) -> Result<NotificationFuture, NotificationError> {
        self.notification(request, Some(handle.clone()))
    }

    /// Close an exact active handle without consuming the caller token. Local mute
    /// does not suppress cleanup; uncertainty forbids further sends with that token.
    pub fn close(
        &self,
        handle: &NotificationHandle,
    ) -> Result<NotificationFuture, NotificationError> {
        if handle.client != self.inner.shared.owner {
            return Err(NotificationError::ForeignHandle);
        }
        self.submit(Command::Close(handle.clone()))
    }

    /// Query advisory capabilities; allowed while local notification sends are muted.
    pub fn capabilities(&self) -> Result<NotificationFuture, NotificationError> {
        self.submit(Command::Capabilities)
    }

    /// Connect a local callback; use weak application captures to avoid cycles.
    pub fn connect_event(&self, callback: impl Fn(&NotificationEvent) + 'static) -> HandlerId {
        self.inner.events.connect(callback)
    }

    pub fn disconnect_event(&self, id: HandlerId) -> bool {
        self.inner.events.disconnect(id)
    }

    /// Dispatch at most limit authenticated queued events outside all worker locks.
    /// A batch owns its historical events even if callbacks reenter or shut down.
    pub fn dispatch_events(&self, limit: usize) -> NotificationDispatchReport {
        let (events, dropped_events) = {
            let mut queue = self
                .inner
                .shared
                .events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let count = limit.min(queue.values.len());
            let events: Vec<_> = queue.values.drain(..count).collect();
            (events, std::mem::take(&mut queue.dropped))
        };
        for event in &events {
            self.inner.events.emit(event);
        }
        NotificationDispatchReport {
            dispatched: events.len(),
            dropped_events,
        }
    }

    /// Request cooperative shutdown without waiting for native I/O or user wakers.
    pub fn request_shutdown(&self) {
        self.inner.shared.closing.store(true, Ordering::Release);
        self.inner.shared.notify();
    }

    /// Join only after worker termination; otherwise return false immediately.
    pub fn try_join(&self) -> Result<bool, NotificationError> {
        let handle = {
            let mut worker = self.inner.worker.borrow_mut();
            let Some(handle) = worker.as_ref() else {
                return Ok(true);
            };
            if !handle.is_finished() {
                return Ok(false);
            }
            worker.take()
        };
        if let Some(handle) = handle {
            handle
                .join()
                .map_err(|_| NotificationError::WorkerPanicked)?;
        }
        Ok(true)
    }
}

struct Active {
    handle: NotificationHandle,
    product: ProductId,
    actions: Vec<String>,
    closing: bool,
}

struct Native {
    connection: Option<DesktopBusConnection>,
    owner: Option<String>,
    epoch: u64,
    generation: u64,
    active: Vec<Active>,
    capabilities: Option<NotificationCapabilities>,
}

const MATCH_NOTIFICATIONS: &str = "type='signal',sender='org.freedesktop.Notifications',path='/org/freedesktop/Notifications',interface='org.freedesktop.Notifications'";
const MATCH_OWNER: &str = "type='signal',sender='org.freedesktop.DBus',path='/org/freedesktop/DBus',interface='org.freedesktop.DBus',member='NameOwnerChanged',arg0='org.freedesktop.Notifications'";
const ACTION_PAIR_WIDTH: usize = 2;
const URGENCY_LOW: u8 = 0;
const URGENCY_NORMAL: u8 = 1;
const URGENCY_CRITICAL: u8 = 2;

impl Native {
    fn new() -> Self {
        Self {
            connection: None,
            owner: None,
            epoch: 0,
            generation: 0,
            active: Vec::new(),
            capabilities: None,
        }
    }

    /// A new service owner starts a new epoch, invalidating all active handles.
    fn owner_changed(&mut self, shared: &Shared, owner: Option<String>, force: bool) {
        if self.owner == owner && !force {
            return;
        }
        let previous = self.owner.take();
        let invalidated = self.active.len();
        self.active.clear();
        self.capabilities = None;
        self.epoch += 1;
        self.owner = owner;
        shared.event(NotificationEvent::ServerChanged {
            previous,
            current: self.owner.clone(),
            invalidated,
        });
    }

    fn lost(&mut self, shared: &Shared) {
        self.connection = None;
        self.owner_changed(shared, None, false);
    }

    fn connect(&mut self) -> Result<(), NotificationError> {
        if self.connection.is_none() {
            let mut connection =
                DesktopBusConnection::connect_session().map_err(NotificationError::Bus)?;
            connection
                .add_match(MATCH_NOTIFICATIONS)
                .map_err(NotificationError::Bus)?;
            connection
                .add_match(MATCH_OWNER)
                .map_err(NotificationError::Bus)?;
            self.connection = Some(connection);
        }
        Ok(())
    }

    fn owner_signal(&mut self, shared: &Shared, message: &BusMessage) -> bool {
        if message.kind != BusMessageKind::Signal
            || message.sender.as_deref() != Some(BUS_SERVICE)
            || message.path.as_deref() != Some(BUS_PATH)
            || message.interface.as_deref() != Some(BUS_INTERFACE)
            || message.member.as_deref() != Some("NameOwnerChanged")
        {
            return false;
        }
        let [
            BusValue::String(name),
            BusValue::String(_old),
            BusValue::String(new),
        ] = message.body.as_slice()
        else {
            return true;
        };
        if name != SERVICE {
            return true;
        }
        if new.is_empty() {
            self.owner_changed(shared, None, true);
        } else if valid_owner(new) {
            self.owner_changed(shared, Some(new.clone()), true);
        }
        true
    }

    fn message(&mut self, shared: &Shared, message: BusMessage) {
        if self.owner_signal(shared, &message) {
            return;
        }
        if message.kind != BusMessageKind::Signal
            || message.sender.as_deref() != self.owner.as_deref()
            || message.path.as_deref() != Some(PATH)
            || message.interface.as_deref() != Some(INTERFACE)
        {
            return;
        }
        match (message.member.as_deref(), message.body.as_slice()) {
            (Some("NotificationClosed"), [BusValue::U32(id), BusValue::U32(reason)]) => {
                if let Some(index) = self
                    .active
                    .iter()
                    .position(|active| active.handle.server_id == *id)
                {
                    let active = self.active.remove(index);
                    let reason = match *reason {
                        EXPIRED_REASON => NotificationClosedReason::Expired,
                        DISMISSED_REASON => NotificationClosedReason::Dismissed,
                        CLOSED_REASON => NotificationClosedReason::Requested,
                        value => NotificationClosedReason::Other(value),
                    };
                    shared.event(NotificationEvent::Closed {
                        notification: active.handle,
                        product: active.product,
                        reason,
                    });
                }
            }
            (Some("ActionInvoked"), [BusValue::U32(id), BusValue::String(action)]) => {
                if let Some(active) = self
                    .active
                    .iter()
                    .find(|active| active.handle.server_id == *id && !active.closing)
                {
                    if active.actions.contains(action) {
                        shared.event(NotificationEvent::Action {
                            notification: active.handle.clone(),
                            product: active.product.clone(),
                            action: action.clone(),
                        });
                    }
                }
            }
            (Some("ActivationToken"), [BusValue::U32(id), BusValue::String(token)]) => {
                if !token.contains('\0') {
                    if let Some(active) = self
                        .active
                        .iter()
                        .find(|active| active.handle.server_id == *id && !active.closing)
                    {
                        shared.event(NotificationEvent::ActivationToken {
                            notification: active.handle.clone(),
                            product: active.product.clone(),
                            token: token.clone(),
                        });
                    }
                }
            }
            _ => {}
        }
    }

    // During Notify, hold early ID signals until the returned ID is registered;
    // owner changes still invalidate old tokens before any acceptance is published.

    fn reconcile(
        &mut self,
        shared: &Shared,
        defer: bool,
    ) -> Result<Vec<BusMessage>, NotificationError> {
        let mut pending = self
            .connection
            .as_mut()
            .expect("connected bus")
            .take_pending();
        let owner = match self
            .connection
            .as_mut()
            .expect("connected bus")
            .get_name_owner(SERVICE)
        {
            Ok(owner) => owner,
            Err(error) => {
                self.lost(shared);
                return Err(NotificationError::Bus(error));
            }
        };
        pending.extend(
            self.connection
                .as_mut()
                .expect("connected bus")
                .take_pending(),
        );
        let mut deferred = Vec::new();
        for message in pending {
            if defer {
                if !self.owner_signal(shared, &message) {
                    deferred.push(message);
                }
            } else {
                self.message(shared, message);
            }
        }
        if !valid_owner(&owner) {
            self.lost(shared);
            return Err(NotificationError::Protocol("invalid unique service owner"));
        }
        self.owner_changed(shared, Some(owner), false);
        Ok(deferred)
    }

    fn call(
        &mut self,
        shared: &Shared,
        owner: &str,
        member: &str,
        body: Vec<BusValue>,
    ) -> Result<BusMessage, NotificationError> {
        let response = match self
            .connection
            .as_mut()
            .expect("connected bus")
            .call_timeout(owner, PATH, INTERFACE, member, body, CALL_TIMEOUT)
        {
            Ok(response) => response,
            Err(error) => {
                self.lost(shared);
                return Err(NotificationError::Bus(error));
            }
        };
        let from_owner = response.sender.as_deref() == Some(owner);
        let daemon_error = response.kind == BusMessageKind::Error
            && response.sender.as_deref() == Some(BUS_SERVICE)
            && response
                .error_name
                .as_deref()
                .is_some_and(|name| name.starts_with("org.freedesktop.DBus.Error."));
        if !from_owner && !daemon_error {
            return Err(NotificationError::Protocol(
                "untrusted method response sender",
            ));
        }
        if response.kind == BusMessageKind::Error {
            return Err(NotificationError::Service {
                name: response.error_name,
                from_daemon: daemon_error,
                body: response.body,
            });
        }
        if response.kind != BusMessageKind::MethodReturn {
            return Err(NotificationError::Protocol("invalid method response kind"));
        }
        Ok(response)
    }

    fn epoch_is(&self, owner: &str, epoch: u64) -> bool {
        self.owner.as_deref() == Some(owner) && self.epoch == epoch
    }

    fn capability_query(
        &mut self,
        shared: &Shared,
    ) -> Result<NotificationCapabilities, NotificationError> {
        self.connect()?;
        self.reconcile(shared, false)?;
        if let Some(cached) = &self.capabilities {
            return Ok(cached.clone());
        }
        let owner = self.owner.clone().expect("resolved notification owner");
        let epoch = self.epoch;
        let response = self.call(shared, &owner, "GetCapabilities", Vec::new())?;
        self.reconcile(shared, false)?;
        if !self.epoch_is(&owner, epoch) {
            return Err(NotificationError::OwnerChanged {
                accepted_id: None,
                cause: None,
            });
        }
        let [
            BusValue::Array {
                element_signature,
                values,
            },
        ] = response.body.as_slice()
        else {
            return Err(NotificationError::Protocol("capability array"));
        };
        if element_signature != "s" {
            return Err(NotificationError::Protocol("capability type"));
        }
        let mut names = Vec::with_capacity(values.len());
        for value in values {
            let BusValue::String(value) = value else {
                return Err(NotificationError::Protocol("capability string"));
            };
            if value.is_empty()
                || !value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            {
                return Err(NotificationError::Protocol("capability name"));
            }
            names.push(value.clone());
        }
        let capabilities = NotificationCapabilities {
            server_owner: owner,
            server_epoch: epoch,
            names,
        };
        if capabilities.supports("icon-static") && capabilities.supports("icon-multi") {
            return Err(NotificationError::Protocol("conflicting icon capabilities"));
        }
        self.capabilities = Some(capabilities.clone());
        Ok(capabilities)
    }

    fn active_index(
        &self,
        shared: &Shared,
        handle: &NotificationHandle,
    ) -> Result<usize, NotificationError> {
        if handle.client != shared.owner {
            return Err(NotificationError::ForeignHandle);
        }
        if !self.epoch_is(&handle.server_owner, handle.epoch) {
            return Err(NotificationError::StaleHandle);
        }
        let index = self
            .active
            .iter()
            .position(|active| active.handle == *handle)
            .ok_or(NotificationError::StaleHandle)?;
        if self.active[index].closing {
            return Err(NotificationError::AlreadyClosing);
        }
        Ok(index)
    }

    fn notify(
        &mut self,
        shared: &Shared,
        request: NotificationRequest,
        replace: Option<NotificationHandle>,
    ) -> Result<NotificationOutcome, NotificationError> {
        if let Some(reason) = shared.policy.gate(&request.product) {
            return Ok(NotificationOutcome::Suppressed(reason));
        }
        let capabilities = self.capability_query(shared)?;
        let owner = capabilities.server_owner.clone();
        let epoch = capabilities.server_epoch;
        let replacing = match &replace {
            Some(handle) => {
                let index = self.active_index(shared, handle)?;
                if self.active[index].product != request.product {
                    return Err(NotificationError::ProductMismatch);
                }
                Some(index)
            }
            None => None,
        };
        let generation = self.generation + 1;
        let actions: Vec<_> = request
            .actions
            .iter()
            .map(|action| action.id.clone())
            .collect();
        let replace_id = replace.as_ref().map_or(0, |handle| handle.server_id);
        let body = notify_body(&request, replace_id, &capabilities)?;
        // This short serialized check is the irrevocable local send authorization.
        // Policy mutations after it cannot revoke a socket call already authorized.
        if let Some(reason) = shared.policy.gate(&request.product) {
            return Ok(NotificationOutcome::Suppressed(reason));
        }
        let response = match self.call(shared, &owner, "Notify", body) {
            Ok(response) => response,
            Err(
                error @ NotificationError::Service {
                    from_daemon: false, ..
                },
            ) => return Err(error),
            Err(error) => {
                if let Some(handle) = &replace {
                    self.active.retain(|active| active.handle != *handle);
                }
                return Err(NotificationError::SendUncertain(Box::new(error)));
            }
        };
        let id = match response.body.as_slice() {
            [BusValue::U32(id)] if *id != 0 => *id,
            _ => {
                if let Some(handle) = &replace {
                    self.active.retain(|active| active.handle != *handle);
                }
                return Err(NotificationError::SendUncertain(Box::new(
                    NotificationError::Protocol("Notify nonzero ID"),
                )));
            }
        };
        let pending = match self.reconcile(shared, true) {
            Ok(pending) => pending,
            Err(error) => {
                return Err(NotificationError::OwnerChanged {
                    accepted_id: Some(id),
                    cause: Some(Box::new(error)),
                });
            }
        };
        if !self.epoch_is(&owner, epoch) {
            return Err(NotificationError::OwnerChanged {
                accepted_id: Some(id),
                cause: None,
            });
        }
        if id != replace_id
            && self
                .active
                .iter()
                .any(|active| active.handle.server_id == id)
        {
            self.active.retain(|active| {
                active.handle.server_id != id
                    && (replace_id == 0 || active.handle.server_id != replace_id)
            });
            for message in pending {
                self.message(shared, message);
            }
            return Err(NotificationError::SendUncertain(Box::new(
                NotificationError::UnexpectedId {
                    expected: replace_id,
                    actual: id,
                },
            )));
        }
        let handle = NotificationHandle {
            client: shared.owner,
            epoch,
            generation,
            server_id: id,
            server_owner: Arc::from(owner.as_str()),
        };
        let active = Active {
            handle: handle.clone(),
            product: request.product,
            actions,
            closing: false,
        };
        if let Some(index) = replacing {
            self.active[index] = active;
        } else {
            self.active.push(active);
        }
        self.generation = generation;
        for message in pending {
            self.message(shared, message);
        }
        Ok(NotificationOutcome::Accepted(handle))
    }

    fn close(
        &mut self,
        shared: &Shared,
        handle: NotificationHandle,
    ) -> Result<NotificationOutcome, NotificationError> {
        self.connect()?;
        self.reconcile(shared, false)?;
        self.active_index(shared, &handle)?;
        let owner = handle.server_owner.to_string();
        let response = match self.call(
            shared,
            &owner,
            "CloseNotification",
            vec![BusValue::U32(handle.server_id)],
        ) {
            Ok(response) => response,
            Err(
                error @ NotificationError::Service {
                    from_daemon: false, ..
                },
            ) => return Err(error),
            Err(error) => {
                if let Some(active) = self
                    .active
                    .iter_mut()
                    .find(|active| active.handle == handle)
                {
                    active.closing = true;
                }
                return Err(NotificationError::CloseUncertain(Box::new(error)));
            }
        };
        if !response.body.is_empty() {
            if let Some(active) = self
                .active
                .iter_mut()
                .find(|active| active.handle == handle)
            {
                active.closing = true;
            }
            return Err(NotificationError::CloseUncertain(Box::new(
                NotificationError::Protocol("close reply body"),
            )));
        }
        // Acknowledgment is already known; later owner discovery cannot rewrite it.
        let _ = self.reconcile(shared, false);
        if let Some(active) = self
            .active
            .iter_mut()
            .find(|active| active.handle == handle)
        {
            active.closing = true;
        }
        Ok(NotificationOutcome::CloseAccepted(handle))
    }

    fn poll_signals(&mut self, shared: &Shared) -> Result<(), NotificationError> {
        let Some(connection) = &mut self.connection else {
            return Ok(());
        };
        let message = match connection.receive(WORKER_TICK) {
            Ok(message) => message,
            Err(error) => {
                self.lost(shared);
                return Err(NotificationError::Bus(error));
            }
        };
        if let Some(message) = message {
            self.message(shared, message);
        }
        let pending = self
            .connection
            .as_mut()
            .expect("connected bus after receive")
            .take_pending();
        for message in pending {
            self.message(shared, message);
        }
        Ok(())
    }

    fn process(
        &mut self,
        shared: &Shared,
        command: Command,
    ) -> Result<NotificationOutcome, NotificationError> {
        match command {
            Command::Notify { request, replace } => self.notify(shared, request, replace),
            Command::Close(handle) => self.close(shared, handle),
            Command::Capabilities => self
                .capability_query(shared)
                .map(NotificationOutcome::Capabilities),
        }
    }
}

fn valid_owner(owner: &str) -> bool {
    owner.starts_with(':')
        && owner.len() <= MAX_BUS_NAME
        && owner.len() > 1
        && owner
            .bytes()
            .skip(1)
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn escape_text(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '\'' => escaped.push_str("&apos;"),
            '"' => escaped.push_str("&quot;"),
            character => escaped.push(character),
        }
    }
    escaped
}

fn hint_value(value: &NotificationHintValue) -> BusValue {
    match value {
        NotificationHintValue::Text(value) => BusValue::String(value.clone()),
        NotificationHintValue::Bool(value) => BusValue::Bool(*value),
        NotificationHintValue::I32(value) => BusValue::I32(*value),
        NotificationHintValue::U32(value) => BusValue::U32(*value),
        NotificationHintValue::Byte(value) => BusValue::Byte(*value),
        NotificationHintValue::ImageData(image) => image.wire_value(),
    }
}

fn notify_body(
    request: &NotificationRequest,
    replace_id: u32,
    capabilities: &NotificationCapabilities,
) -> Result<Vec<BusValue>, NotificationError> {
    let body = match &request.body {
        NotificationBody::Text(value) if capabilities.supports("body-markup") => escape_text(value),
        NotificationBody::Text(value) => value.clone(),
        NotificationBody::Markup(value) if capabilities.supports("body-markup") => value.clone(),
        NotificationBody::Markup(_) => {
            return Err(NotificationError::CapabilityMissing("body-markup"));
        }
    };
    let mut actions = Vec::with_capacity(request.actions.len() * ACTION_PAIR_WIDTH);
    for action in &request.actions {
        actions.push(BusValue::String(action.id.clone()));
        actions.push(BusValue::String(action.label.clone()));
    }
    let mut hints = Vec::with_capacity(request.hints.len() + 1);
    for hint in &request.hints {
        hints.push(BusValue::DictEntry(
            Box::new(BusValue::String(hint.name.clone())),
            Box::new(BusValue::Variant(Box::new(hint_value(&hint.value)))),
        ));
    }
    let urgency = match request.urgency {
        NotificationUrgency::Low => URGENCY_LOW,
        NotificationUrgency::Normal => URGENCY_NORMAL,
        NotificationUrgency::Critical => URGENCY_CRITICAL,
    };
    hints.push(BusValue::DictEntry(
        Box::new(BusValue::String("urgency".into())),
        Box::new(BusValue::Variant(Box::new(BusValue::Byte(urgency)))),
    ));
    let expiration = match request.expiration {
        NotificationExpiration::ServerDefault => SERVER_EXPIRATION,
        NotificationExpiration::Never => 0,
        NotificationExpiration::Milliseconds(value) => value as i32,
    };
    Ok(vec![
        BusValue::String(request.app_name.clone()),
        BusValue::U32(replace_id),
        BusValue::String(request.icon.clone()),
        BusValue::String(request.summary.clone()),
        BusValue::String(body),
        BusValue::Array {
            element_signature: "s".into(),
            values: actions,
        },
        BusValue::Array {
            element_signature: "{sv}".into(),
            values: hints,
        },
        BusValue::I32(expiration),
    ])
}

fn close_queued(shared: &Shared, panicked: bool) {
    let queued = {
        let mut queue = shared
            .queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let jobs = std::mem::take(&mut queue.jobs);
        queue.admitted -= jobs.len();
        jobs
    };
    for job in queued {
        finish(
            &job.completion,
            Err(if panicked {
                NotificationError::WorkerPanicked
            } else {
                NotificationError::Closed
            }),
        );
    }
}

fn worker_loop(shared: &Shared, receiver: Receiver<()>) {
    let mut native = Native::new();
    loop {
        if shared.closing.load(Ordering::Acquire) {
            break;
        }
        let job = shared
            .queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .jobs
            .pop_front();
        if let Some(job) = job {
            let run = {
                let mut completion = job
                    .completion
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if completion.status == NotificationStatus::Queued {
                    completion.status = NotificationStatus::Running;
                    true
                } else {
                    false
                }
            };
            if run {
                // Worker boundary: a panic still completes this job's future and stops the worker.
                let result = catch_unwind(AssertUnwindSafe(|| native.process(shared, job.command)));
                match result {
                    Ok(result) => finish(&job.completion, result),
                    Err(_) => {
                        shared.closing.store(true, Ordering::Release);
                        finish(&job.completion, Err(NotificationError::WorkerPanicked));
                    }
                }
            }
            shared.release_slot();
            continue;
        }
        if native.connection.is_some() {
            let _ = native.poll_signals(shared);
        } else {
            match receiver.recv_timeout(WORKER_TICK) {
                Ok(()) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
    }
}

// Worker boundary: queued futures complete even if the loop itself panics.
fn run_worker(shared: Arc<Shared>, receiver: Receiver<()>) {
    let result = catch_unwind(AssertUnwindSafe(|| worker_loop(&shared, receiver)));
    shared.closing.store(true, Ordering::Release);
    close_queued(&shared, result.is_err());
}
