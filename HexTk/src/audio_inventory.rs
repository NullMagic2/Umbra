//! Module: hex_toolkit::audio_inventory
//! Purpose: Discover native audio nodes and qualify identity and selection.
//! Created: 2026-10-24
//! Architecture: Explicit scans read Linux sysfs and node metadata and never open audio
//! nodes. Every scan and every kernel event invalidates earlier selections; nothing
//! reserves a device. Device paths are topology evidence; serials are untrusted labels.
//! Sysfs semantics follow https://docs.kernel.org/admin-guide/sysfs-rules.html; activity
//! probes read Linux v6.12 sound/core/pcm.c verbose-proc metadata, see
//! https://github.com/torvalds/linux/blob/v6.12/sound/core/pcm.c.

#[cfg(target_os = "linux")]
use crate::audio_device::MAX_AUDIO_CONTROL_CARD_INDEX;
#[cfg(target_os = "linux")]
use crate::audio_pcm::{AudioPcmDirection, MAX_AUDIO_PCM_DEVICE_INDEX};
use crate::audio_pcm::{AudioPcmEndpoint, AudioPcmInfo, AudioPcmState};
use std::collections::VecDeque;
use std::error::Error;
use std::fmt;
#[cfg(target_os = "linux")]
use std::fs;
use std::io;
#[cfg(target_os = "linux")]
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

/// Bound for sysfs attribute values and device paths read from the kernel.
pub const MAX_AUDIO_IDENTITY_BYTES: usize = 4_096;
/// Bound for one verbose-proc PCM metadata file.
pub const MAX_AUDIO_ACTIVITY_BYTES: usize = 16_384;
/// Bound for the substream count a proc info file may declare.
pub const MAX_AUDIO_ACTIVITY_SUBSTREAMS: usize = 4_096;
const SOUND_CLASS: &str = "/sys/class/sound";
#[cfg(target_os = "linux")]
const SYSFS_DEVICES: &str = "/sys/devices";
#[cfg(target_os = "linux")]
const AUDIO_NODES: &str = "/dev/snd";
#[cfg(target_os = "linux")]
const AUDIO_PROC_ROOT: &str = "/proc/asound";
const KERNEL_EVENT_SUBSYSTEM: &str = "sound";
const KERNEL_EVENT_SEQUENCE_DIGITS: usize = 20;
/// Published generation meaning no current snapshot; scanned generations start at one.
const REVOKED_GENERATION: u64 = 0;

/// Serial evidence is firmware-supplied, not cryptographically unique. Location identities
/// name a socket/path and need explicit consent before restoring physical-device policy.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AudioPhysicalIdentity {
    UsbSerial {
        vendor: u16,
        product: u16,
        serial: String,
    },
    UsbTopology {
        vendor: u16,
        product: u16,
        device_path: String,
    },
    PciTopology {
        vendor: u16,
        device: u16,
        device_path: String,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioIdentityPersistence {
    ReportedSerial,
    LocationOnly,
}

impl AudioPhysicalIdentity {
    pub const fn persistence_suitability(&self) -> AudioIdentityPersistence {
        match self {
            Self::UsbSerial { .. } => AudioIdentityPersistence::ReportedSerial,
            Self::UsbTopology { .. } | Self::PciTopology { .. } => {
                AudioIdentityPersistence::LocationOnly
            }
        }
    }

    pub fn validate(&self) -> Result<(), AudioInventoryError> {
        let value = match self {
            Self::UsbSerial { serial, .. } => serial,
            Self::UsbTopology { device_path, .. } | Self::PciTopology { device_path, .. } => {
                device_path
            }
        };
        let bad_path = self.persistence_suitability() == AudioIdentityPersistence::LocationOnly
            && (!value.starts_with("/devices/")
                || Path::new(value).components().any(|part| {
                    matches!(
                        part,
                        std::path::Component::ParentDir | std::path::Component::CurDir
                    )
                }));
        if value.is_empty()
            || value.len() > MAX_AUDIO_IDENTITY_BYTES
            || value.chars().any(char::is_control)
            || bad_path
        {
            return Err(AudioInventoryError::MalformedMetadata);
        }
        Ok(())
    }
}

/// Mode and owner are observations only; ACLs, security modules, busy state and later
/// permission changes are resolved by the eventual explicit open.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioNodeMetadata {
    pub path: PathBuf,
    pub mode: u32,
    pub owner_uid: u32,
    pub owner_gid: u32,
    pub device_number: u64,
    pub filesystem_device: u64,
    pub inode: u64,
}

impl AudioNodeMetadata {
    pub(crate) fn from_open_file(file: &std::fs::File, path: PathBuf) -> io::Result<Self> {
        #[cfg(target_os = "linux")]
        {
            Self::from_metadata(path, file.metadata()?)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (file, path);
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Linux audio node metadata required",
            ))
        }
    }

    #[cfg(target_os = "linux")]
    fn from_metadata(path: PathBuf, metadata: fs::Metadata) -> io::Result<Self> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        if !metadata.file_type().is_char_device() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "audio node is not a character device",
            ));
        }
        Ok(Self {
            path,
            mode: metadata.mode(),
            owner_uid: metadata.uid(),
            owner_gid: metadata.gid(),
            device_number: metadata.rdev(),
            filesystem_device: metadata.dev(),
            inode: metadata.ino(),
        })
    }

    /// Compare descriptor metadata with this earlier path observation. A match identifies the
    /// inode and permissions at both instants, not which physical device the kernel attached.
    pub fn qualify_opened(&self, opened: &Self) -> Result<(), AudioInventoryError> {
        if self != opened {
            return Err(AudioInventoryError::OpenedNodeMismatch {
                expected: Box::new(self.clone()),
                observed: Box::new(opened.clone()),
            });
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioInventoryEndpoint {
    pub endpoint: AudioPcmEndpoint,
    pub sysfs_path: PathBuf,
    pub node: Option<AudioNodeMetadata>,
}

impl AudioInventoryEndpoint {
    pub fn qualify_opened_node(
        &self,
        opened: &AudioNodeMetadata,
    ) -> Result<(), AudioInventoryError> {
        self.node
            .as_ref()
            .ok_or(AudioInventoryError::MissingNode)?
            .qualify_opened(opened)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioInventoryCard {
    pub card_index: u32,
    pub sysfs_path: PathBuf,
    pub driver_card_id: Option<String>,
    pub identity: Option<AudioPhysicalIdentity>,
    pub control: Option<AudioNodeMetadata>,
    pub endpoints: Vec<AudioInventoryEndpoint>,
}

impl AudioInventoryCard {
    pub fn qualify_opened_control(
        &self,
        opened: &AudioNodeMetadata,
    ) -> Result<(), AudioInventoryError> {
        self.control
            .as_ref()
            .ok_or(AudioInventoryError::MissingNode)?
            .qualify_opened(opened)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioInventorySnapshot {
    pub generation: u64,
    pub current: bool,
    pub cards: Vec<AudioInventoryCard>,
}

/// One card or listing failure of an incomplete scan; healthy cards stay in the snapshot.
#[derive(Debug)]
pub struct AudioInventoryScanIssue {
    pub card_index: Option<u32>,
    pub path: PathBuf,
    pub source: AudioInventoryError,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioInventoryCardToken {
    generation: u64,
    card_index: u32,
}

impl AudioInventoryCardToken {
    pub const fn generation(self) -> u64 {
        self.generation
    }

    pub const fn card_index(self) -> u32 {
        self.card_index
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioInventoryEndpointToken {
    card: AudioInventoryCardToken,
    endpoint: AudioPcmEndpoint,
}

impl AudioInventoryEndpointToken {
    pub const fn generation(self) -> u64 {
        self.card.generation
    }

    pub const fn endpoint(self) -> AudioPcmEndpoint {
        self.endpoint
    }

    pub const fn card(self) -> AudioInventoryCardToken {
        self.card
    }
}

/// Cloneable admission for lazy native operations; every scan, kernel invalidation and
/// inventory Drop revokes it. A successful check reserves no hardware.
#[derive(Clone, Debug)]
pub struct AudioInventoryAdmission {
    current: Arc<AtomicU64>,
    token: AudioInventoryEndpointToken,
}

impl AudioInventoryAdmission {
    pub fn check(&self) -> Result<(), AudioInventoryError> {
        check_current(&self.current, self.token.card)
    }

    pub const fn endpoint(&self) -> AudioPcmEndpoint {
        self.token.endpoint
    }

    pub const fn generation(&self) -> u64 {
        self.token.card.generation
    }
}

fn check_current(
    current: &AtomicU64,
    token: AudioInventoryCardToken,
) -> Result<(), AudioInventoryError> {
    if current.load(Ordering::Acquire) != token.generation {
        return Err(AudioInventoryError::StaleSelection);
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioInventoryChange {
    Added { card_index: u32 },
    Removed { card_index: u32 },
    Changed { card_index: u32 },
    RescanRequired,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioInventoryEvent {
    pub generation: u64,
    pub change: AudioInventoryChange,
}

#[derive(Debug)]
pub enum AudioInventoryError {
    UnsupportedPlatform,
    /// An external file or listing exceeded its read bound.
    EnumerationLimit,
    MalformedMetadata,
    ActivityMetadata {
        path: PathBuf,
        field: &'static str,
    },
    ActivityThreadSpawn(io::Error),
    ActivityWorkerPanicked,
    MetadataChanged,
    IncompleteScan {
        issues: Vec<AudioInventoryScanIssue>,
    },
    StaleSelection,
    MissingCard,
    MissingEndpoint,
    MissingNode,
    OpenedNodeMismatch {
        expected: Box<AudioNodeMetadata>,
        observed: Box<AudioNodeMetadata>,
    },
    MissingIdentity,
    AmbiguousIdentity {
        matches: usize,
    },
    LocationIdentityRequiresConsent,
    Io {
        operation: &'static str,
        path: PathBuf,
        source: io::Error,
    },
}

impl fmt::Display for AudioInventoryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io {
                operation,
                path,
                source,
            } => {
                write!(formatter, "{operation} {}: {source}", path.display())
            }
            Self::ActivityMetadata { path, field } => {
                write!(
                    formatter,
                    "invalid PCM activity {field} at {}",
                    path.display()
                )
            }
            Self::ActivityThreadSpawn(source) => {
                write!(formatter, "spawn PCM activity observer: {source}")
            }
            Self::IncompleteScan { issues } => {
                write!(formatter, "audio scan has {} issues", issues.len())
            }
            other => write!(formatter, "audio inventory: {other:?}"),
        }
    }
}

impl Error for AudioInventoryError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } | Self::ActivityThreadSpawn(source) => Some(source),
            Self::IncompleteScan { issues } => issues
                .first()
                .map(|issue| &issue.source as &(dyn Error + 'static)),
            _ => None,
        }
    }
}

/// Selections are observations, not reservations: revalidate before and after an open and
/// compare descriptor metadata. An identical unplug/replug between scans is undetectable.
#[derive(Debug)]
pub struct AudioInventory {
    current_generation: Arc<AtomicU64>,
    last_complete_listing: Vec<u32>,
    snapshot: AudioInventorySnapshot,
    events: VecDeque<AudioInventoryEvent>,
    event_capacity: usize,
    history_coalesced: bool,
}

impl AudioInventory {
    /// A full queue coalesces history into one RescanRequired event until drained.
    pub fn new(event_capacity: usize) -> Self {
        Self {
            current_generation: Arc::new(AtomicU64::new(REVOKED_GENERATION)),
            last_complete_listing: Vec::new(),
            snapshot: AudioInventorySnapshot {
                generation: REVOKED_GENERATION,
                current: false,
                cards: Vec::new(),
            },
            events: VecDeque::with_capacity(event_capacity),
            event_capacity,
            history_coalesced: false,
        }
    }

    pub fn snapshot(&self) -> &AudioInventorySnapshot {
        &self.snapshot
    }

    pub fn events(&self) -> impl Iterator<Item = &AudioInventoryEvent> {
        self.events.iter()
    }

    pub fn pop_event(&mut self) -> Option<AudioInventoryEvent> {
        let event = self.events.pop_front();
        if self.events.is_empty() {
            self.history_coalesced = false;
        }
        event
    }

    /// Partial scans keep healthy cards and return their per-card failures; only a stable
    /// complete listing reports removal, and any issue keeps admission revoked.
    pub fn rescan(&mut self) -> Result<&AudioInventorySnapshot, AudioInventoryError> {
        self.revoke();
        self.snapshot.generation += 1;
        let outcome = match scan_cards() {
            Ok(outcome) => outcome,
            Err(source) => {
                let issue = AudioInventoryScanIssue {
                    card_index: None,
                    path: SOUND_CLASS.into(),
                    source,
                };
                self.queue(AudioInventoryChange::RescanRequired);
                return Err(AudioInventoryError::IncompleteScan {
                    issues: vec![issue],
                });
            }
        };
        let previous = std::mem::replace(&mut self.snapshot.cards, outcome.cards);
        let complete = outcome.issues.is_empty();
        // Incomplete scans coalesce history into RescanRequired; only complete scans queue changes.
        if complete {
            if outcome.listing_stable {
                let removed: Vec<u32> = self
                    .last_complete_listing
                    .iter()
                    .filter(|index| !outcome.listed_cards.contains(index))
                    .copied()
                    .collect();
                for card_index in removed {
                    self.queue(AudioInventoryChange::Removed { card_index });
                }
            }
            for index in 0..self.snapshot.cards.len() {
                let card = &self.snapshot.cards[index];
                let card_index = card.card_index;
                let change = match previous.iter().find(|old| old.card_index == card_index) {
                    Some(old) if old == card => continue,
                    None if !self.last_complete_listing.contains(&card_index) => {
                        AudioInventoryChange::Added { card_index }
                    }
                    _ => AudioInventoryChange::Changed { card_index },
                };
                self.queue(change);
            }
        }
        if outcome.listing_stable {
            self.last_complete_listing = outcome.listed_cards;
        }
        if !complete {
            self.queue(AudioInventoryChange::RescanRequired);
            return Err(AudioInventoryError::IncompleteScan {
                issues: outcome.issues,
            });
        }
        self.snapshot.current = true;
        self.current_generation
            .store(self.snapshot.generation, Ordering::Release);
        Ok(&self.snapshot)
    }

    pub fn select_card(
        &self,
        card_index: u32,
    ) -> Result<AudioInventoryCardToken, AudioInventoryError> {
        if !self.snapshot.current {
            return Err(AudioInventoryError::StaleSelection);
        }
        if !self
            .snapshot
            .cards
            .iter()
            .any(|card| card.card_index == card_index)
        {
            return Err(AudioInventoryError::MissingCard);
        }
        Ok(AudioInventoryCardToken {
            generation: self.snapshot.generation,
            card_index,
        })
    }

    pub fn select_endpoint(
        &self,
        endpoint: AudioPcmEndpoint,
    ) -> Result<AudioInventoryEndpointToken, AudioInventoryError> {
        let token = AudioInventoryEndpointToken {
            card: self.select_card(endpoint.card_index)?,
            endpoint,
        };
        self.resolve_endpoint(&token)?;
        Ok(token)
    }

    pub fn resolve_card(
        &self,
        token: &AudioInventoryCardToken,
    ) -> Result<&AudioInventoryCard, AudioInventoryError> {
        if !self.snapshot.current || token.generation != self.snapshot.generation {
            return Err(AudioInventoryError::StaleSelection);
        }
        self.snapshot
            .cards
            .iter()
            .find(|card| card.card_index == token.card_index)
            .ok_or(AudioInventoryError::MissingCard)
    }

    pub fn resolve_endpoint(
        &self,
        token: &AudioInventoryEndpointToken,
    ) -> Result<&AudioInventoryEndpoint, AudioInventoryError> {
        self.resolve_card(&token.card)?
            .endpoints
            .iter()
            .find(|item| item.endpoint == token.endpoint)
            .ok_or(AudioInventoryError::MissingEndpoint)
    }

    pub fn admission(
        &self,
        token: &AudioInventoryEndpointToken,
    ) -> Result<AudioInventoryAdmission, AudioInventoryError> {
        self.resolve_endpoint(token)?;
        Ok(AudioInventoryAdmission {
            current: self.current_generation.clone(),
            token: *token,
        })
    }

    pub fn card_activity_probe(
        &self,
        token: &AudioInventoryCardToken,
    ) -> Result<AudioCardActivityProbe, AudioInventoryError> {
        Ok(AudioCardActivityProbe {
            token: *token,
            current: self.current_generation.clone(),
            card: Arc::new(self.resolve_card(token)?.clone()),
        })
    }

    pub fn match_identity(
        &self,
        identity: &AudioPhysicalIdentity,
    ) -> Result<AudioInventoryCardToken, AudioInventoryError> {
        if identity.persistence_suitability() == AudioIdentityPersistence::LocationOnly {
            let matches = self.identity_candidate_count(identity)?;
            if matches > 1 {
                return Err(AudioInventoryError::AmbiguousIdentity { matches });
            }
            return Err(AudioInventoryError::LocationIdentityRequiresConsent);
        }
        self.match_identity_at_location(identity)
    }

    /// Counts cards reporting the same serial or the same location-only model; this
    /// diagnostic never treats a socket/path as identity or chooses a candidate.
    pub fn identity_candidate_count(
        &self,
        identity: &AudioPhysicalIdentity,
    ) -> Result<usize, AudioInventoryError> {
        use AudioPhysicalIdentity::{PciTopology, UsbSerial, UsbTopology};
        identity.validate()?;
        if !self.snapshot.current {
            return Err(AudioInventoryError::StaleSelection);
        }
        Ok(self
            .snapshot
            .cards
            .iter()
            .filter(|card| match (identity, card.identity.as_ref()) {
                (UsbSerial { .. }, Some(candidate)) => candidate == identity,
                (
                    UsbTopology {
                        vendor, product, ..
                    },
                    Some(UsbTopology {
                        vendor: other_vendor,
                        product: other_product,
                        ..
                    }),
                ) => (vendor, product) == (other_vendor, other_product),
                (
                    PciTopology { vendor, device, .. },
                    Some(PciTopology {
                        vendor: other_vendor,
                        device: other_device,
                        ..
                    }),
                ) => (vendor, device) == (other_vendor, other_device),
                _ => false,
            })
            .count())
    }

    pub fn match_identity_at_location(
        &self,
        identity: &AudioPhysicalIdentity,
    ) -> Result<AudioInventoryCardToken, AudioInventoryError> {
        identity.validate()?;
        if !self.snapshot.current {
            return Err(AudioInventoryError::StaleSelection);
        }
        let mut matches = self
            .snapshot
            .cards
            .iter()
            .filter(|card| card.identity.as_ref() == Some(identity));
        let card = matches.next().ok_or(AudioInventoryError::MissingIdentity)?;
        let others = matches.count();
        if others > 0 {
            return Err(AudioInventoryError::AmbiguousIdentity {
                matches: others + 1,
            });
        }
        self.select_card(card.card_index)
    }

    pub(crate) fn invalidate_kernel_observation(&mut self) {
        self.revoke();
        self.snapshot.generation += 1;
        self.queue(AudioInventoryChange::RescanRequired);
    }

    fn revoke(&mut self) {
        self.current_generation
            .store(REVOKED_GENERATION, Ordering::Release);
        self.snapshot.current = false;
    }

    fn queue(&mut self, change: AudioInventoryChange) {
        let generation = self.snapshot.generation;
        if self.history_coalesced
            || self.events.len() >= self.event_capacity
            || change == AudioInventoryChange::RescanRequired
        {
            self.events.clear();
            let change = AudioInventoryChange::RescanRequired;
            self.events
                .push_back(AudioInventoryEvent { generation, change });
            self.history_coalesced = true;
        } else {
            self.events
                .push_back(AudioInventoryEvent { generation, change });
        }
    }
}

impl Drop for AudioInventory {
    fn drop(&mut self) {
        self.current_generation
            .store(REVOKED_GENERATION, Ordering::Release);
    }
}

struct InventoryScanOutcome {
    cards: Vec<AudioInventoryCard>,
    listed_cards: Vec<u32>,
    issues: Vec<AudioInventoryScanIssue>,
    listing_stable: bool,
}

#[cfg(target_os = "linux")]
fn scan_cards() -> Result<InventoryScanOutcome, AudioInventoryError> {
    let root = Path::new(SOUND_CLASS);
    let names = scan_names()?;
    let listed_cards: Vec<u32> = names.iter().filter_map(|name| parse_card(name)).collect();
    let endpoints: Vec<AudioPcmEndpoint> = names
        .iter()
        .filter_map(|name| parse_endpoint(name))
        .collect();
    let mut cards = Vec::new();
    let mut issues = Vec::new();
    for card_index in &listed_cards {
        match scan_card(*card_index, &endpoints) {
            Ok(card) => cards.push(card),
            Err(source) => issues.push(AudioInventoryScanIssue {
                card_index: Some(*card_index),
                path: root.join(format!("card{card_index}")),
                source,
            }),
        }
    }
    let listing_stable = match scan_names() {
        Ok(after) if after == names => true,
        result => {
            let source = result.err().unwrap_or(AudioInventoryError::MetadataChanged);
            issues.push(AudioInventoryScanIssue {
                card_index: None,
                path: root.to_owned(),
                source,
            });
            false
        }
    };
    if let Some(endpoint) = endpoints
        .iter()
        .find(|endpoint| !listed_cards.contains(&endpoint.card_index))
    {
        issues.push(AudioInventoryScanIssue {
            card_index: Some(endpoint.card_index),
            path: root.join(endpoint_name(*endpoint)),
            source: AudioInventoryError::MetadataChanged,
        });
    }
    let mut verified = Vec::with_capacity(cards.len());
    for card in cards {
        match verify_card(&card) {
            Ok(()) => verified.push(card),
            Err(source) => issues.push(AudioInventoryScanIssue {
                card_index: Some(card.card_index),
                path: card.sysfs_path,
                source,
            }),
        }
    }
    verified.sort_by_key(|card| card.card_index);
    Ok(InventoryScanOutcome {
        cards: verified,
        listed_cards,
        issues,
        listing_stable,
    })
}

#[cfg(not(target_os = "linux"))]
fn scan_cards() -> Result<InventoryScanOutcome, AudioInventoryError> {
    Err(AudioInventoryError::UnsupportedPlatform)
}

/// Reads one card and those of the given endpoints that belong to it, in their given order.
#[cfg(target_os = "linux")]
fn scan_card(
    card_index: u32,
    endpoints: &[AudioPcmEndpoint],
) -> Result<AudioInventoryCard, AudioInventoryError> {
    let root = Path::new(SOUND_CLASS);
    let sysfs_path = canonical_device(&root.join(format!("card{card_index}")))?;
    let mut scanned = Vec::new();
    for endpoint in endpoints
        .iter()
        .filter(|endpoint| endpoint.card_index == card_index)
    {
        let name = endpoint_name(*endpoint);
        let endpoint_path = canonical_device(&root.join(&name))?;
        if !endpoint_path.starts_with(&sysfs_path) {
            return Err(AudioInventoryError::MetadataChanged);
        }
        scanned.push(AudioInventoryEndpoint {
            endpoint: *endpoint,
            sysfs_path: endpoint_path,
            node: node_metadata(&Path::new(AUDIO_NODES).join(&name))?,
        });
    }
    Ok(AudioInventoryCard {
        card_index,
        driver_card_id: attribute(&sysfs_path, "id")?,
        identity: identity_for(&sysfs_path)?,
        control: node_metadata(&Path::new(AUDIO_NODES).join(format!("controlC{card_index}")))?,
        sysfs_path,
        endpoints: scanned,
    })
}

/// Rereads the card and its endpoints; any difference from the earlier observation is a change.
#[cfg(target_os = "linux")]
fn verify_card(card: &AudioInventoryCard) -> Result<(), AudioInventoryError> {
    let endpoints: Vec<AudioPcmEndpoint> =
        card.endpoints.iter().map(|item| item.endpoint).collect();
    if scan_card(card.card_index, &endpoints)? != *card {
        return Err(AudioInventoryError::MetadataChanged);
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn scan_names() -> Result<Vec<String>, AudioInventoryError> {
    let root = Path::new(SOUND_CLASS);
    let mut names = Vec::new();
    for entry in fs::read_dir(root).map_err(|source| io_error("read sound class", root, source))? {
        let entry = entry.map_err(|source| io_error("read sound entry", root, source))?;
        if let Some(name) = entry.file_name().to_str() {
            if parse_card(name).is_some() || parse_endpoint(name).is_some() {
                names.push(name.to_owned());
            }
        }
    }
    names.sort();
    Ok(names)
}

#[cfg(target_os = "linux")]
fn direction_suffix(direction: AudioPcmDirection) -> char {
    match direction {
        AudioPcmDirection::Playback => 'p',
        AudioPcmDirection::Capture => 'c',
    }
}

/// Splits a trailing p or c direction suffix from a native PCM name.
#[cfg(target_os = "linux")]
fn split_direction(name: &str) -> Option<(&str, AudioPcmDirection)> {
    if let Some(prefix) = name.strip_suffix('p') {
        return Some((prefix, AudioPcmDirection::Playback));
    }
    name.strip_suffix('c')
        .map(|prefix| (prefix, AudioPcmDirection::Capture))
}

#[cfg(target_os = "linux")]
fn endpoint_name(endpoint: AudioPcmEndpoint) -> String {
    let suffix = direction_suffix(endpoint.direction);
    format!(
        "pcmC{}D{}{suffix}",
        endpoint.card_index, endpoint.device_index
    )
}

#[cfg(target_os = "linux")]
fn parse_card(name: &str) -> Option<u32> {
    decimal_index(name.strip_prefix("card")?, MAX_AUDIO_CONTROL_CARD_INDEX)
}

/// Canonical decimal only: leading zeros are rejected so each index has exactly one name.
#[cfg(target_os = "linux")]
fn decimal_index(text: &str, maximum: u32) -> Option<u32> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    if text.len() > 1 && text.starts_with('0') {
        return None;
    }
    text.parse::<u32>().ok().filter(|value| *value <= maximum)
}

#[cfg(target_os = "linux")]
fn parse_endpoint(name: &str) -> Option<AudioPcmEndpoint> {
    let (prefix, suffix) = name.strip_prefix("pcmC")?.split_once('D')?;
    let (device, direction) = split_direction(suffix)?;
    Some(AudioPcmEndpoint {
        card_index: decimal_index(prefix, MAX_AUDIO_CONTROL_CARD_INDEX)?,
        device_index: decimal_index(device, MAX_AUDIO_PCM_DEVICE_INDEX)?,
        direction,
    })
}

#[cfg(target_os = "linux")]
fn canonical_device(path: &Path) -> Result<PathBuf, AudioInventoryError> {
    let path =
        fs::canonicalize(path).map_err(|source| io_error("resolve sysfs device", path, source))?;
    if !path.starts_with(SYSFS_DEVICES) || path.as_os_str().len() > MAX_AUDIO_IDENTITY_BYTES {
        return Err(AudioInventoryError::MalformedMetadata);
    }
    Ok(path)
}

/// Reads a sysfs text attribute bounded by MAX_AUDIO_IDENTITY_BYTES; absence is None.
#[cfg(target_os = "linux")]
fn attribute(device: &Path, name: &str) -> Result<Option<String>, AudioInventoryError> {
    let path = device.join(name);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(io_error("inspect sysfs attribute", &path, source)),
    };
    if !metadata.file_type().is_file() {
        return Err(AudioInventoryError::MalformedMetadata);
    }
    let mut bytes = read_bounded(&path, MAX_AUDIO_IDENTITY_BYTES, "read sysfs attribute")?;
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    let value = String::from_utf8(bytes).map_err(|_| AudioInventoryError::MalformedMetadata)?;
    if value.chars().any(char::is_control) {
        return Err(AudioInventoryError::MalformedMetadata);
    }
    Ok((!value.is_empty()).then_some(value))
}

#[cfg(target_os = "linux")]
fn read_bounded(
    path: &Path,
    limit: usize,
    operation: &'static str,
) -> Result<Vec<u8>, AudioInventoryError> {
    let file = fs::File::open(path).map_err(|source| io_error(operation, path, source))?;
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| io_error(operation, path, source))?;
    if bytes.len() > limit {
        return Err(AudioInventoryError::EnumerationLimit);
    }
    Ok(bytes)
}

#[cfg(target_os = "linux")]
fn subsystem(device: &Path) -> Result<Option<String>, AudioInventoryError> {
    let path = device.join("subsystem");
    let link = match fs::read_link(&path) {
        Ok(link) => link,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(io_error("read sysfs subsystem", &path, source)),
    };
    let name = link.file_name().and_then(|name| name.to_str());
    Ok(Some(
        name.ok_or(AudioInventoryError::MalformedMetadata)?
            .to_owned(),
    ))
}

/// Walks sysfs ancestors to the nearest USB device or PCI function. Attribute and devpath
/// readers already enforce the AudioPhysicalIdentity::validate bounds.
#[cfg(target_os = "linux")]
fn identity_for(card: &Path) -> Result<Option<AudioPhysicalIdentity>, AudioInventoryError> {
    for device in card
        .ancestors()
        .take_while(|device| device.starts_with(SYSFS_DEVICES))
    {
        let identity = match subsystem(device)?.as_deref() {
            Some("usb") => {
                let vendor = attribute(device, "idVendor")?;
                let product = attribute(device, "idProduct")?;
                if vendor.is_none()
                    && product.is_none()
                    && attribute(device, "bInterfaceNumber")?.is_some()
                {
                    continue;
                }
                let (Some(vendor), Some(product)) = (vendor, product) else {
                    return Err(AudioInventoryError::MalformedMetadata);
                };
                let (vendor, product) = (hex_identity(&vendor)?, hex_identity(&product)?);
                match attribute(device, "serial")? {
                    Some(serial) => AudioPhysicalIdentity::UsbSerial {
                        vendor,
                        product,
                        serial,
                    },
                    None => {
                        let device_path = devpath(device)?;
                        AudioPhysicalIdentity::UsbTopology {
                            vendor,
                            product,
                            device_path,
                        }
                    }
                }
            }
            Some("pci") => {
                let required = |name: &str| -> Result<String, AudioInventoryError> {
                    attribute(device, name)?.ok_or(AudioInventoryError::MalformedMetadata)
                };
                AudioPhysicalIdentity::PciTopology {
                    vendor: hex_identity(&required("vendor")?)?,
                    device: hex_identity(&required("device")?)?,
                    device_path: devpath(device)?,
                }
            }
            _ => continue,
        };
        return Ok(Some(identity));
    }
    Ok(None)
}

#[cfg(target_os = "linux")]
fn devpath(device: &Path) -> Result<String, AudioInventoryError> {
    let value = device.strip_prefix("/sys").ok().and_then(Path::to_str);
    Ok(format!(
        "/{}",
        value.ok_or(AudioInventoryError::MalformedMetadata)?
    ))
}

#[cfg(target_os = "linux")]
fn hex_identity(value: &str) -> Result<u16, AudioInventoryError> {
    let value = value.strip_prefix("0x").unwrap_or(value);
    if value.len() != 4 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(AudioInventoryError::MalformedMetadata);
    }
    u16::from_str_radix(value, 16).map_err(|_| AudioInventoryError::MalformedMetadata)
}

#[cfg(target_os = "linux")]
fn node_metadata(path: &Path) -> Result<Option<AudioNodeMetadata>, AudioInventoryError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(io_error("inspect audio node", path, source)),
    };
    AudioNodeMetadata::from_metadata(path.to_owned(), metadata)
        .map(Some)
        .map_err(|source| io_error("qualify audio node metadata", path, source))
}

#[cfg(target_os = "linux")]
fn io_error(operation: &'static str, path: &Path, source: io::Error) -> AudioInventoryError {
    AudioInventoryError::Io {
        operation,
        path: path.to_owned(),
        source,
    }
}

/// Must come from a descriptor the caller still owns; only the kernel's exclusive PCM open
/// establishes possession of one substream, never of the whole card.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioOwnedSubstream {
    pub endpoint: AudioPcmEndpoint,
    pub subdevice: u32,
}

impl AudioOwnedSubstream {
    pub fn from_info(info: &AudioPcmInfo) -> Self {
        Self {
            endpoint: info.endpoint,
            subdevice: info.subdevice,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioSubstreamActivityState {
    Closed,
    Occupied {
        state: AudioPcmState,
        owner_pid: u32,
    },
}

#[derive(Debug)]
pub struct AudioSubstreamActivity {
    pub subdevice: u32,
    pub observation: Result<AudioSubstreamActivityState, AudioInventoryError>,
}

#[derive(Debug)]
pub struct AudioEndpointActivity {
    pub endpoint: AudioPcmEndpoint,
    pub substreams: Vec<AudioSubstreamActivity>,
    pub issue: Option<AudioInventoryError>,
}

/// VisibleCardPcm treats every visible PCM on the card as a possible shared peer; a declared
/// domain is caller topology knowledge. Unknown observations always refuse qualification.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AudioActivityScope {
    VisibleCardPcm,
    DeclaredSharedDomain(Vec<AudioPcmEndpoint>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioActivityPolicy {
    pub scope: AudioActivityScope,
    pub maximum_age: Duration,
}

impl AudioActivityPolicy {
    pub fn validate_for_endpoint(
        &self,
        endpoint: AudioPcmEndpoint,
    ) -> Result<(), AudioActivityConflict> {
        self.validate_card(endpoint.card_index)?;
        if matches!(&self.scope, AudioActivityScope::DeclaredSharedDomain(endpoints)
            if !endpoints.contains(&endpoint))
        {
            return Err(AudioActivityConflict::InvalidPolicy);
        }
        Ok(())
    }

    fn validate_card(&self, card_index: u32) -> Result<(), AudioActivityConflict> {
        let bad_domain = matches!(&self.scope, AudioActivityScope::DeclaredSharedDomain(endpoints)
        if endpoints.is_empty()
            || endpoints.iter().enumerate().any(|(index, endpoint)| {
                endpoint.card_index != card_index || endpoints[..index].contains(endpoint)
            }));
        if self.maximum_age.is_zero() || bad_domain {
            return Err(AudioActivityConflict::InvalidPolicy);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AudioActivityConflict {
    InvalidPolicy,
    StaleInventory,
    ObservationExpired,
    MissingEndpoint(AudioPcmEndpoint),
    Unknown {
        endpoint: AudioPcmEndpoint,
        subdevice: Option<u32>,
    },
    Busy {
        endpoint: AudioPcmEndpoint,
        subdevice: u32,
        state: AudioPcmState,
        owner_pid: u32,
    },
    OwnedSubstreamNotObserved,
}

impl fmt::Display for AudioActivityConflict {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "audio activity qualification: {self:?}")
    }
}

impl Error for AudioActivityConflict {}

/// Verbose-proc PCM observations sealed to one inventory generation. Statuses are read twice
/// to reduce races; this is never an atomic snapshot or an acquisition lease.
#[derive(Debug)]
pub struct AudioCardActivity {
    token: AudioInventoryCardToken,
    current: Arc<AtomicU64>,
    started: Instant,
    finished: Instant,
    endpoints: Vec<AudioEndpointActivity>,
}

impl AudioCardActivity {
    pub fn card(&self) -> AudioInventoryCardToken {
        self.token
    }

    pub fn endpoints(&self) -> &[AudioEndpointActivity] {
        &self.endpoints
    }

    pub fn started(&self) -> Instant {
        self.started
    }

    pub fn finished(&self) -> Instant {
        self.finished
    }

    /// Succeeds when every in-scope substream is closed or is the caller's owned substream,
    /// the observation is fresh and the inventory generation is still current.
    pub fn qualify(
        &self,
        policy: &AudioActivityPolicy,
        owned: Option<AudioOwnedSubstream>,
    ) -> Result<(), AudioActivityConflict> {
        policy.validate_card(self.token.card_index)?;
        self.check_fresh(policy)?;
        let selected = match &policy.scope {
            AudioActivityScope::VisibleCardPcm => None,
            AudioActivityScope::DeclaredSharedDomain(endpoints) => {
                if let Some(missing) = endpoints
                    .iter()
                    .find(|e| !self.endpoints.iter().any(|item| item.endpoint == **e))
                {
                    return Err(AudioActivityConflict::MissingEndpoint(*missing));
                }
                Some(endpoints.as_slice())
            }
        };
        if self.endpoints.is_empty() {
            return Err(AudioActivityConflict::InvalidPolicy);
        }
        let mut owned_observed = owned.is_none();
        for endpoint in &self.endpoints {
            if selected.is_some_and(|set| !set.contains(&endpoint.endpoint)) {
                continue;
            }
            if endpoint.issue.is_some() || endpoint.substreams.is_empty() {
                return Err(AudioActivityConflict::Unknown {
                    endpoint: endpoint.endpoint,
                    subdevice: None,
                });
            }
            for substream in &endpoint.substreams {
                let subdevice = substream.subdevice;
                match &substream.observation {
                    Err(_) => {
                        let endpoint = endpoint.endpoint;
                        return Err(AudioActivityConflict::Unknown {
                            endpoint,
                            subdevice: Some(subdevice),
                        });
                    }
                    Ok(AudioSubstreamActivityState::Closed) => {}
                    Ok(AudioSubstreamActivityState::Occupied { state, owner_pid }) => {
                        if owned
                            != Some(AudioOwnedSubstream {
                                endpoint: endpoint.endpoint,
                                subdevice,
                            })
                        {
                            return Err(AudioActivityConflict::Busy {
                                endpoint: endpoint.endpoint,
                                subdevice,
                                state: *state,
                                owner_pid: *owner_pid,
                            });
                        }
                        if *state == AudioPcmState::Disconnected {
                            return Err(AudioActivityConflict::OwnedSubstreamNotObserved);
                        }
                        owned_observed = true;
                    }
                }
            }
        }
        if !owned_observed {
            return Err(AudioActivityConflict::OwnedSubstreamNotObserved);
        }
        self.check_fresh(policy)
    }

    fn check_fresh(&self, policy: &AudioActivityPolicy) -> Result<(), AudioActivityConflict> {
        check_current(&self.current, self.token)
            .map_err(|_| AudioActivityConflict::StaleInventory)?;
        if self.started.elapsed() > policy.maximum_age {
            return Err(AudioActivityConflict::ObservationExpired);
        }
        Ok(())
    }
}

/// Probe that rechecks its origin generation and card metadata on each observation and
/// reserves nothing.
#[derive(Clone, Debug)]
pub struct AudioCardActivityProbe {
    token: AudioInventoryCardToken,
    current: Arc<AtomicU64>,
    card: Arc<AudioInventoryCard>,
}

type ActivitySlot = Arc<
    Mutex<(
        Option<Result<AudioCardActivity, AudioInventoryError>>,
        Option<Waker>,
    )>,
>;

impl AudioCardActivityProbe {
    pub fn card(&self) -> AudioInventoryCardToken {
        self.token
    }

    /// Runs one observation on a detached thread. Dropping the future abandons delivery
    /// without joining or cancelling the in-flight reads.
    pub fn observe_async(&self) -> Result<AudioCardActivityFuture, AudioInventoryError> {
        check_current(&self.current, self.token)?;
        let probe = self.clone();
        let slot: ActivitySlot = Arc::default();
        let worker_slot = slot.clone();
        std::thread::Builder::new()
            .name("hex-toolkit-card-activity".to_owned())
            .spawn(move || {
                // Catch at the thread boundary so the waiting future always completes.
                let result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| probe.observe()))
                        .unwrap_or(Err(AudioInventoryError::ActivityWorkerPanicked));
                let waker = {
                    let mut slot = worker_slot.lock().unwrap_or_else(PoisonError::into_inner);
                    slot.0 = Some(result);
                    slot.1.take()
                };
                if let Some(waker) = waker {
                    waker.wake();
                }
            })
            .map_err(AudioInventoryError::ActivityThreadSpawn)?;
        Ok(AudioCardActivityFuture { slot })
    }

    pub fn observe(&self) -> Result<AudioCardActivity, AudioInventoryError> {
        check_current(&self.current, self.token)?;
        #[cfg(target_os = "linux")]
        {
            let card = &self.card;
            let started = Instant::now();
            verify_card(card)?;
            let root = Path::new(AUDIO_PROC_ROOT).join(format!("card{}", card.card_index));
            let before = activity_endpoint_listing(&root, card.card_index)?;
            if before.len() != card.endpoints.len()
                || card
                    .endpoints
                    .iter()
                    .any(|item| !before.contains(&item.endpoint))
            {
                return Err(AudioInventoryError::MetadataChanged);
            }
            let endpoints = before
                .iter()
                .map(|endpoint| observe_endpoint_activity(&root, *endpoint))
                .collect();
            if activity_endpoint_listing(&root, card.card_index)? != before {
                return Err(AudioInventoryError::MetadataChanged);
            }
            verify_card(card)?;
            check_current(&self.current, self.token)?;
            Ok(AudioCardActivity {
                token: self.token,
                current: self.current.clone(),
                started,
                finished: Instant::now(),
                endpoints,
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = &self.card;
            Err(AudioInventoryError::UnsupportedPlatform)
        }
    }
}

/// Single-delivery result of one metadata worker; no device ownership is transferred.
#[derive(Debug)]
pub struct AudioCardActivityFuture {
    slot: ActivitySlot,
}

impl std::future::Future for AudioCardActivityFuture {
    type Output = Result<AudioCardActivity, AudioInventoryError>;

    fn poll(self: std::pin::Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        match slot.0.take() {
            Some(result) => Poll::Ready(result),
            None => {
                slot.1 = Some(context.waker().clone());
                Poll::Pending
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn activity_endpoint_listing(
    root: &Path,
    card_index: u32,
) -> Result<Vec<AudioPcmEndpoint>, AudioInventoryError> {
    let mut endpoints = Vec::new();
    for entry in fs::read_dir(root).map_err(|source| io_error("list PCM activity", root, source))? {
        let entry = entry.map_err(|source| io_error("read PCM activity entry", root, source))?;
        let name = entry.file_name();
        let name = name
            .to_str()
            .ok_or(AudioInventoryError::MalformedMetadata)?;
        let Some((number, direction)) = name.strip_prefix("pcm").and_then(split_direction) else {
            continue;
        };
        let device_index = decimal_index(number, MAX_AUDIO_PCM_DEVICE_INDEX)
            .ok_or(AudioInventoryError::MalformedMetadata)?;
        endpoints.push(AudioPcmEndpoint {
            card_index,
            device_index,
            direction,
        });
    }
    endpoints.sort_by_key(|endpoint| {
        (
            endpoint.device_index,
            endpoint.direction == AudioPcmDirection::Capture,
        )
    });
    Ok(endpoints)
}

#[cfg(target_os = "linux")]
fn observe_endpoint_activity(root: &Path, endpoint: AudioPcmEndpoint) -> AudioEndpointActivity {
    let suffix = direction_suffix(endpoint.direction);
    let root = root.join(format!("pcm{}{suffix}", endpoint.device_index));
    let mut observed = AudioEndpointActivity {
        endpoint,
        substreams: Vec::new(),
        issue: None,
    };
    let result = (|| {
        let count = activity_substream_count(&root.join("info"), endpoint)?;
        for subdevice in 0..count {
            let path = root.join(format!("sub{subdevice}/status"));
            let observation = read_activity_status(&path).and_then(|first| {
                if read_activity_status(&path)? != first {
                    return Err(AudioInventoryError::MetadataChanged);
                }
                Ok(first)
            });
            observed.substreams.push(AudioSubstreamActivity {
                subdevice: subdevice as u32,
                observation,
            });
        }
        if activity_substream_count(&root.join("info"), endpoint)? != count {
            return Err(AudioInventoryError::MetadataChanged);
        }
        Ok(())
    })();
    observed.issue = result.err();
    observed
}

#[cfg(target_os = "linux")]
fn read_activity_text(path: &Path) -> Result<String, AudioInventoryError> {
    let bytes = read_bounded(path, MAX_AUDIO_ACTIVITY_BYTES, "read PCM activity metadata")?;
    let text = String::from_utf8(bytes).map_err(|_| activity_metadata_error(path, "UTF-8"))?;
    if text
        .chars()
        .any(|value| value.is_control() && !matches!(value, '\n' | '\t'))
    {
        return Err(activity_metadata_error(path, "control characters"));
    }
    if let Some(error) = text.trim().strip_prefix("error ") {
        let errno = error
            .parse::<i32>()
            .ok()
            .filter(|errno| *errno < 0 && *errno != i32::MIN);
        let errno = errno.ok_or_else(|| activity_metadata_error(path, "kernel errno"))?;
        let source = io::Error::from_raw_os_error(-errno);
        return Err(io_error("kernel PCM activity metadata", path, source));
    }
    Ok(text)
}

#[cfg(target_os = "linux")]
fn activity_field<'a>(
    path: &Path,
    text: &'a str,
    name: &'static str,
) -> Result<&'a str, AudioInventoryError> {
    let mut result = None;
    for (key, value) in text.lines().filter_map(|line| line.split_once(':')) {
        if key.trim() == name && result.replace(value.trim()).is_some() {
            return Err(activity_metadata_error(path, name));
        }
    }
    result
        .filter(|value| !value.is_empty())
        .ok_or_else(|| activity_metadata_error(path, name))
}

#[cfg(target_os = "linux")]
fn activity_substream_count(
    path: &Path,
    endpoint: AudioPcmEndpoint,
) -> Result<usize, AudioInventoryError> {
    let text = read_activity_text(path)?;
    for (name, expected) in [
        ("card", endpoint.card_index),
        ("device", endpoint.device_index),
    ] {
        let value = activity_field(path, &text, name)?
            .parse::<u32>()
            .map_err(|_| activity_metadata_error(path, name))?;
        if value != expected {
            return Err(AudioInventoryError::MetadataChanged);
        }
    }
    let direction = match endpoint.direction {
        AudioPcmDirection::Playback => "PLAYBACK",
        AudioPcmDirection::Capture => "CAPTURE",
    };
    if activity_field(path, &text, "stream")? != direction {
        return Err(AudioInventoryError::MetadataChanged);
    }
    let count = activity_field(path, &text, "subdevices_count")?
        .parse::<usize>()
        .map_err(|_| activity_metadata_error(path, "subdevices_count"))?;
    if count == 0 || count > MAX_AUDIO_ACTIVITY_SUBSTREAMS {
        return Err(AudioInventoryError::EnumerationLimit);
    }
    Ok(count)
}

#[cfg(target_os = "linux")]
fn read_activity_status(path: &Path) -> Result<AudioSubstreamActivityState, AudioInventoryError> {
    let text = read_activity_text(path)?;
    if text.trim() == "closed" {
        return Ok(AudioSubstreamActivityState::Closed);
    }
    let state = match activity_field(path, &text, "state")? {
        "OPEN" => AudioPcmState::Open,
        "SETUP" => AudioPcmState::Setup,
        "PREPARED" => AudioPcmState::Prepared,
        "RUNNING" => AudioPcmState::Running,
        "XRUN" => AudioPcmState::Xrun,
        "DRAINING" => AudioPcmState::Draining,
        "PAUSED" => AudioPcmState::Paused,
        "SUSPENDED" => AudioPcmState::Suspended,
        "DISCONNECTED" => AudioPcmState::Disconnected,
        _ => return Err(activity_metadata_error(path, "state")),
    };
    let owner_pid = activity_field(path, &text, "owner_pid")?
        .parse::<u32>()
        .map_err(|_| activity_metadata_error(path, "owner_pid"))?;
    Ok(AudioSubstreamActivityState::Occupied { state, owner_pid })
}

#[cfg(target_os = "linux")]
fn activity_metadata_error(path: &Path, field: &'static str) -> AudioInventoryError {
    AudioInventoryError::ActivityMetadata {
        path: path.to_owned(),
        field,
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AudioInventoryKernelAction {
    Add,
    Remove,
    Change,
    Move,
    Online,
    Offline,
    Bind,
    Unbind,
    Other(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioInventoryKernelEvent {
    pub sequence: u64,
    pub action: AudioInventoryKernelAction,
    pub device_path: String,
    pub card_index: Option<u32>,
}

/// Explicit kernel-event listener; it never scans, opens audio, spawns threads or retries.
/// It authenticates transport origin, not physical provenance.
pub struct AudioInventoryMonitor {
    socket: crate::audio_device::AudioKernelEventSocket,
    last_sequence: Option<u64>,
    baseline_required: bool,
}

impl AudioInventoryMonitor {
    pub fn open() -> Result<Self, AudioInventoryError> {
        let socket = crate::audio_device::AudioKernelEventSocket::open().map_err(|source| {
            AudioInventoryError::Io {
                operation: "open kernel audio event monitor",
                path: PathBuf::from("netlink:kobject_uevent"),
                source,
            }
        })?;
        Ok(Self {
            socket,
            last_sequence: None,
            baseline_required: true,
        })
    }

    /// Reads up to limit datagrams and returns the sound events among them. Any sound event, loss,
    /// sequence gap, bad sender, malformed record or full budget invalidates the inventory.
    pub fn pump(
        &mut self,
        inventory: &mut AudioInventory,
        limit: usize,
    ) -> Result<Vec<AudioInventoryKernelEvent>, AudioInventoryError> {
        let mut events = Vec::new();
        let mut requires_rescan = std::mem::take(&mut self.baseline_required);
        let mut received = 0;
        while received < limit {
            let packet = match self.socket.receive() {
                Ok(Some(packet)) => packet,
                Ok(None) => break,
                Err(source) => {
                    self.last_sequence = None;
                    inventory.invalidate_kernel_observation();
                    let path = PathBuf::from("netlink:kobject_uevent");
                    return Err(AudioInventoryError::Io {
                        operation: "receive kernel audio event",
                        path,
                        source,
                    });
                }
            };
            received += 1;
            if packet.truncated || !packet.authenticated {
                requires_rescan = true;
                if packet.truncated {
                    self.last_sequence = None;
                }
                continue;
            }
            let Ok(parsed) = parse_kernel_event(&packet.bytes[..packet.length]) else {
                requires_rescan = true;
                self.last_sequence = None;
                continue;
            };
            if self
                .last_sequence
                .is_some_and(|sequence| sequence.checked_add(1) != Some(parsed.sequence))
            {
                requires_rescan = true;
            }
            self.last_sequence = Some(parsed.sequence);
            if parsed.subsystem != KERNEL_EVENT_SUBSYSTEM {
                continue;
            }
            requires_rescan = true;
            if let Ok(event) = parsed.into_sound_event() {
                events.push(event);
            }
        }
        if requires_rescan || received == limit {
            inventory.invalidate_kernel_observation();
        }
        Ok(events)
    }
}

struct ParsedKernelEvent<'a> {
    sequence: u64,
    action: &'a str,
    device_path: &'a str,
    subsystem: &'a str,
}

impl ParsedKernelEvent<'_> {
    fn into_sound_event(self) -> Result<AudioInventoryKernelEvent, AudioInventoryError> {
        if !self.device_path.starts_with("/devices/") {
            return Err(AudioInventoryError::MalformedMetadata);
        }
        let action = match self.action {
            "add" => AudioInventoryKernelAction::Add,
            "remove" => AudioInventoryKernelAction::Remove,
            "change" => AudioInventoryKernelAction::Change,
            "move" => AudioInventoryKernelAction::Move,
            "online" => AudioInventoryKernelAction::Online,
            "offline" => AudioInventoryKernelAction::Offline,
            "bind" => AudioInventoryKernelAction::Bind,
            "unbind" => AudioInventoryKernelAction::Unbind,
            other => AudioInventoryKernelAction::Other(other.to_owned()),
        };
        Ok(AudioInventoryKernelEvent {
            sequence: self.sequence,
            action,
            device_path: self.device_path.to_owned(),
            card_index: kernel_card_index(self.device_path),
        })
    }
}

fn parse_kernel_event(bytes: &[u8]) -> Result<ParsedKernelEvent<'_>, AudioInventoryError> {
    let malformed = || AudioInventoryError::MalformedMetadata;
    let body = bytes.strip_suffix(&[0]).ok_or_else(malformed)?;
    let mut fields = body.split(|byte| *byte == 0);
    let header = kernel_text(fields.next().ok_or_else(malformed)?)?;
    let (header_action, header_path) = header.split_once('@').ok_or_else(malformed)?;
    let (mut action, mut device_path, mut subsystem, mut sequence) = (None, None, None, None);
    for field in fields {
        let (key, value) = kernel_text(field)?.split_once('=').ok_or_else(malformed)?;
        let slot = match key {
            "ACTION" => &mut action,
            "DEVPATH" => &mut device_path,
            "SUBSYSTEM" => &mut subsystem,
            "SEQNUM" => &mut sequence,
            _ => continue,
        };
        if slot.replace(value).is_some() {
            return Err(malformed());
        }
    }
    let (Some(action), Some(device_path), Some(subsystem), Some(sequence)) =
        (action, device_path, subsystem, sequence)
    else {
        return Err(malformed());
    };
    if action != header_action
        || device_path != header_path
        || action.is_empty()
        || subsystem.is_empty()
        || device_path.len() > MAX_AUDIO_IDENTITY_BYTES
        || !device_path.starts_with('/')
        || device_path
            .split('/')
            .any(|part| part == "." || part == "..")
        || sequence.is_empty()
        || sequence.len() > KERNEL_EVENT_SEQUENCE_DIGITS
        || !sequence.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(malformed());
    }
    let sequence = sequence.parse::<u64>().map_err(|_| malformed())?;
    Ok(ParsedKernelEvent {
        sequence,
        action,
        device_path,
        subsystem,
    })
}

fn kernel_text(bytes: &[u8]) -> Result<&str, AudioInventoryError> {
    let text = std::str::from_utf8(bytes).map_err(|_| AudioInventoryError::MalformedMetadata)?;
    if text.chars().any(char::is_control) {
        return Err(AudioInventoryError::MalformedMetadata);
    }
    Ok(text)
}

fn kernel_card_index(path: &str) -> Option<u32> {
    #[cfg(target_os = "linux")]
    for component in path.rsplit('/') {
        let control = component
            .strip_prefix("controlC")
            .and_then(|index| decimal_index(index, MAX_AUDIO_CONTROL_CARD_INDEX));
        let card = parse_card(component)
            .or_else(|| parse_endpoint(component).map(|endpoint| endpoint.card_index))
            .or(control);
        if card.is_some() {
            return card;
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = path;
    None
}
