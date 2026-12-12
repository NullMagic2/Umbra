//! Module: hex_toolkit.x11.outputs
//! Purpose: Observe per-output RandR geometry, ICC bytes and exact scale policy.
//! Created: 2026-10-25
//! Architecture: The owning X11 worker performs RandR queries and explicit toolkit-metadata
//! writes. Snapshots keep the decoded native records; a tracker publishes changes and renderer
//! bindings. Scanout and UI scales stay distinct.
//! Wire reference: X.Org randrproto 1.6, RandR requests 0/4/5/9/13/14/15/20/25/27/31.
//! Desktop settings wire format: https://specifications.freedesktop.org/xsettings/0.5/
//! Scale-key semantics: GTK 3.24.52 gdk/x11/gdksettings.c; no GTK code is retained.

use super::X11EventMask;
use super::{
    OPCODE_GET_PROPERTY, OPCODE_QUERY_EXTENSION, PREDEFINED_CARDINAL, WORD_BYTES, X11AtomName,
    X11Connection, X11Error, X11Event, X11EventKind, X11PeerWindow, X11Reply, X11Request, pad,
    padding, put_u16, put_u32, request,
};
use crate::color::{ProfiledColor, RgbProfile};
use crate::geometry::{PixelDimensions, PixelRect};
use crate::icc::{IccError, IccProfile, MAX_ICC_PROFILE_BYTES};
use crate::identity::OwnerId;
use crate::managed_renderer::ManagedRenderError;
use crate::managed_renderer::{
    ManagedVectorFinalCache, ManagedVectorFinalError, ManagedVectorFinalFrame,
    ManagedVectorFinalPolicy,
};
use crate::renderer::VectorRenderedFrame;
use crate::renderer::{RenderError, RenderFill, RenderSettings, RenderedFrame, Renderer};
use crate::scaling::{ScaleFactor, ScalingError};
use crate::vector_render::{VectorCoverage, VectorFill};
use crate::vector_transform::{LogicalVectorScene, VectorTransformError};
use std::sync::Arc;

/// Upper bound for Xinerama screen lists decoded by the core connection.
pub const MAX_X11_OUTPUTS: usize = 32;
pub const MAX_X11_OUTPUT_ICC_BYTES: usize = MAX_ICC_PROFILE_BYTES;
const QUERY_VERSION: u8 = 0;
const SELECT_INPUT: u8 = 4;
const SCREEN_INFO: u8 = 5;
const SCREEN_INFO_SIZE_COUNT: usize = 20;
const SCREEN_INFO_SIZE_INDEX: usize = 22;
const SCREEN_INFO_ROTATION: usize = 24;
const SCREEN_INFO_RATE_COUNT: usize = 28;
const SCREEN_SIZE_BYTES: usize = 8;
const SCREEN_SIZE_WIDTH_MM: usize = 4;
const SCREEN_SIZE_HEIGHT_MM: usize = 6;
const SCREEN_ROTATE_QUARTER_TURN: u16 = 2 | 8;
const OUTPUT_INFO: u8 = 9;
const OUTPUT_PROPERTY: u8 = 15;
const CHANGE_OUTPUT_PROPERTY: u8 = 13;
const DELETE_OUTPUT_PROPERTY: u8 = 14;
const CRTC_INFO: u8 = 20;
const RESOURCES_CURRENT: u8 = 25;
const CRTC_TRANSFORM: u8 = 27;
const OUTPUT_PRIMARY: u8 = 31;
const GET_MONITORS: u8 = 42;
const RANDR_MAJOR: u32 = 1;
// The client asks for monitors (1.5) and accepts any server from 1.3 on.
const RANDR_MINOR: u32 = 3;
const RANDR_REQUESTED_MINOR: u32 = 5;
const RANDR_MONITORS_MINOR: u32 = 5;
const MONITORS_QUERY_BYTES: usize = 12;
// get_active true, then three pad bytes.
const MONITORS_ACTIVE_ONLY: [u8; 4] = [1, 0, 0, 0];
const MONITORS_COUNT: usize = 12;
const MONITOR_INFO_BYTES: usize = 24;
const MONITOR_PRIMARY: usize = 4;
const MONITOR_AUTOMATIC: usize = 5;
const MONITOR_OUTPUT_COUNT: usize = 6;
const MONITOR_X: usize = 8;
const MONITOR_Y: usize = 10;
const MONITOR_WIDTH: usize = 12;
const MONITOR_HEIGHT: usize = 14;
const MONITOR_WIDTH_MM: usize = 16;
const MONITOR_HEIGHT_MM: usize = 20;
const RANDR_SCREEN_CHANGE_MASK: u16 = 1;
const RANDR_CRTC_CHANGE_MASK: u16 = 1 << 1;
const RANDR_OUTPUT_CHANGE_MASK: u16 = 1 << 2;
const RANDR_OUTPUT_PROPERTY_MASK: u16 = 1 << 3;
const RANDR_MASK: u16 = RANDR_SCREEN_CHANGE_MASK
    | RANDR_CRTC_CHANGE_MASK
    | RANDR_OUTPUT_CHANGE_MASK
    | RANDR_OUTPUT_PROPERTY_MASK;
const FIXED_ONE: i32 = 65_536;
const IDENTITY_TRANSFORM: [i32; 9] = [FIXED_ONE, 0, 0, 0, FIXED_ONE, 0, 0, 0, FIXED_ONE];
const MODE_BYTES: usize = 32;
const MODE_DOT_CLOCK: usize = 8;
const MODE_HORIZONTAL_TOTAL: usize = 16;
const MODE_VERTICAL_TOTAL: usize = 24;
const MODE_FLAGS: usize = 28;
const MODE_INTERLACE: u32 = 1 << 4;
const MODE_DOUBLE_SCAN: u32 = 1 << 5;
const REFRESH_MILLIHZ_PER_HZ: u64 = 1000;
const OUTPUT_SUBPIXEL: usize = 25;
const EDID_BLOCK_BYTES: usize = 128;
const EDID_MAX_BYTES: usize = EDID_BLOCK_BYTES * 32;
const EDID_MANUFACTURER_OFFSET: usize = 8;
const EDID_DESCRIPTOR_OFFSET: usize = 54;
const EDID_DESCRIPTOR_BYTES: usize = 18;
const EDID_DESCRIPTOR_COUNT: usize = 4;
const EDID_MODEL_TAG: u8 = 0xfc;
const EDID_EXTENSIONS_OFFSET: usize = 126;
const EDID_HEADER: [u8; 8] = [0, 255, 255, 255, 255, 255, 255, 0];
const OUTPUT_INFO_FIXED: usize = 36;
const TRANSFORM_FIXED: usize = 96;
const RESOURCE_QUERY_BYTES: usize = 8;
const TIMESTAMP_QUERY_BYTES: usize = 12;
const OUTPUT_PROPERTY_QUERY_BYTES: usize = 28;
const OUTPUT_SCALE_WRITE_BYTES: usize = 32;
const CORE_PROPERTY_QUERY_BYTES: usize = 24;
const EXTENSION_EVENT_MINIMUM: u8 = 64;
const EXTENSION_EVENT_CEILING: u8 = 127;
const RESOURCE_TIMESTAMP: usize = 8;
const RESOURCE_CONFIG_TIMESTAMP: usize = 12;
const RESOURCE_CRTC_COUNT: usize = 16;
const RESOURCE_OUTPUT_COUNT: usize = 18;
const RESOURCE_MODE_COUNT: usize = 20;
const RESOURCE_NAME_BYTES: usize = 22;
const OUTPUT_CRTC: usize = 12;
const OUTPUT_MM_WIDTH: usize = 16;
const OUTPUT_MM_HEIGHT: usize = 20;
const OUTPUT_CONNECTION: usize = 24;
const OUTPUT_CRTC_COUNT: usize = 26;
const OUTPUT_MODE_COUNT: usize = 28;
const OUTPUT_PREFERRED_COUNT: usize = 30;
const OUTPUT_CLONE_COUNT: usize = 32;
const OUTPUT_NAME_BYTES: usize = 34;
const CRTC_X: usize = 12;
const CRTC_Y: usize = 14;
const CRTC_WIDTH: usize = 16;
const CRTC_HEIGHT: usize = 18;
const CRTC_MODE: usize = 20;
const CRTC_ROTATION: usize = 24;
const CRTC_OUTPUT_COUNT: usize = 28;
const CRTC_POSSIBLE_COUNT: usize = 30;
const TRANSFORM_SUPPORTED: usize = 44;
const TRANSFORM_CURRENT: usize = 48;
const TRANSFORM_PENDING_NAME: usize = 88;
const TRANSFORM_PENDING_PARAMS: usize = 90;
const TRANSFORM_CURRENT_NAME: usize = 92;
const TRANSFORM_CURRENT_PARAMS: usize = 94;
const PROPERTY_TYPE: usize = 8;
const PROPERTY_BYTES_AFTER: usize = 12;
const PROPERTY_UNITS: usize = 16;
const QUERY_VERSION_MAJOR: usize = 8;
const QUERY_VERSION_MINOR: usize = 12;
const PRIMARY_OUTPUT: usize = 8;
const OUTPUT_UNKNOWN_CONNECTION: u8 = 2;
const PROPERTY_FORMAT_BYTE: u8 = 8;
const PROPERTY_FORMAT_HALFWORD: u8 = 16;
const PROPERTY_FORMAT_WORD: u8 = 32;
const HALFWORD_BYTES: usize = 2;
const SCALE_RATIO_WORDS: u32 = 2;
const SCREEN_CHANGE_ROOT: usize = 12;
const CRTC_CHANGE_WINDOW: usize = 8;
const OUTPUT_CHANGE_WINDOW: usize = 12;
const OUTPUT_PROPERTY_WINDOW: usize = 4;
const NOTIFY_CRTC_CHANGE: u8 = 0;
const NOTIFY_OUTPUT_CHANGE: u8 = 1;
const NOTIFY_OUTPUT_PROPERTY: u8 = 2;
const RR_NOTIFY_EVENT_OFFSET: u8 = 1;
const BAD_WINDOW: u8 = 3;

const ICC_NAME: &[u8] = b"_ICC_PROFILE";
const SCALE_NAME: &[u8] = b"_HEX_TOOLKIT_SCALE";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11OutputId {
    owner: OwnerId,
    root: u32,
    output: u32,
}

impl X11OutputId {
    pub const fn native_id(self) -> u32 {
        self.output
    }

    /// Output id None (0) on a root: the whole-screen monitor of a server without RandR outputs.
    pub(crate) const fn whole_screen(root: X11PeerWindow) -> Self {
        Self {
            owner: root.owner,
            root: root.id,
            output: 0,
        }
    }
}

#[derive(Clone, Debug)]
pub struct X11OutputRule {
    pub name: String,
    pub scale: Option<ScaleFactor>,
    pub profile: Option<Arc<IccProfile>>,
    pub root_icc_property: Option<X11AtomName>,
}

/// A caller's desktop scale for one output and RandR configuration timestamp; a record for
/// another configuration never selects the effective scale.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct X11OutputDesktopDefault {
    pub output: X11OutputId,
    pub config_timestamp: u32,
    pub scale: ScaleFactor,
    pub provider: String,
}

/// Precedence: named override, toolkit native setting, desktop default, XSETTINGS window scale,
/// then default_scale. A rule profile wins over its root_icc_property.
#[derive(Clone, Debug)]
pub struct X11OutputOptions {
    pub default_scale: ScaleFactor,
    pub rules: Vec<X11OutputRule>,
    pub desktop_defaults: Vec<X11OutputDesktopDefault>,
    pub read_scale_property: bool,
    pub read_desktop_settings: bool,
    pub single_output_root_icc: bool,
}

impl Default for X11OutputOptions {
    fn default() -> Self {
        Self {
            default_scale: ScaleFactor::default(),
            rules: Vec::new(),
            desktop_defaults: Vec::new(),
            read_scale_property: true,
            read_desktop_settings: true,
            single_output_root_icc: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11OutputScaleSource {
    NamedPolicy,
    NativeProperty,
    DesktopDefault,
    XSettings,
    DefaultPolicy,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum X11OutputProfileSource {
    RandROutput,
    ExplicitRoot(X11AtomName),
    ExplicitProfile,
    SingleOutputRoot,
}

pub use super::xsettings::X11DesktopSettings;

#[derive(Clone, Debug)]
pub enum X11OutputIccState {
    Absent,
    Incomplete,
    UnsupportedProperty,
    Rejected(Arc<IccError>),
    Parsed(Arc<IccProfile>),
}

#[derive(Clone, Debug)]
pub struct X11OutputIcc {
    pub source: X11OutputProfileSource,
    pub atom: Option<u32>,
    pub property_type: u32,
    pub format: u8,
    pub bytes_after: u32,
    pub bytes: Arc<[u8]>,
    pub state: X11OutputIccState,
}

/// Bounds use native root/framebuffer coordinates; scale maps output-local logical units into them
/// and scanout transforms are separate. scale_source states which policy selected the ratio.
#[derive(Clone, Debug)]
pub struct X11Output {
    pub id: X11OutputId,
    pub name: String,
    pub crtc: u32,
    pub primary: bool,
    pub bounds: PixelRect,
    pub millimeters: (u32, u32),
    pub refresh_rate_millihz: i32,
    pub subpixel: u8,
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub rotation: u16,
    pub current_transform: [i32; 9],
    pub scale: ScaleFactor,
    pub scale_source: X11OutputScaleSource,
    pub desktop_default: Option<X11OutputDesktopDefault>,
    pub icc: X11OutputIcc,
}

impl X11Output {
    /// Framebuffer coordinates per scanout pixel for a positive uniform axis-aligned scale; skew,
    /// perspective and anisotropic transforms have none. Not the application UI scale.
    pub fn scanout_to_framebuffer_scale(&self) -> Option<ScaleFactor> {
        let m = self.current_transform;
        if m[0] <= 0 || m[0] != m[4] || m[1] != 0 || m[3] != 0 || m[6] != 0 || m[7] != 0 {
            return None;
        }
        if m[8] != FIXED_ONE {
            return None;
        }
        ScaleFactor::new(m[0] as u32, FIXED_ONE as u32).ok()
    }

    pub fn binding(&self, working_profile: RgbProfile) -> Result<X11OutputBinding, X11Error> {
        let profile = match &self.icc.state {
            X11OutputIccState::Parsed(profile) => Some(profile.clone()),
            X11OutputIccState::Absent => None,
            _ => return Err(X11Error::Unsupported("output ICC is not qualified")),
        };
        Ok(X11OutputBinding {
            id: self.id,
            bounds: self.bounds,
            settings: RenderSettings {
                scale: self.scale,
                profile: working_profile,
            },
            profile,
        })
    }
}

/// Absence defaults to the chosen built-in working profile; present unsupported ICC data never
/// silently falls back. A binding is historical and never a physical monitor lease.
#[derive(Clone, Debug)]
pub struct X11OutputBinding {
    pub id: X11OutputId,
    pub bounds: PixelRect,
    pub settings: RenderSettings,
    pub profile: Option<Arc<IccProfile>>,
}

#[derive(Debug)]
pub enum X11OutputFrame {
    Builtin(RenderedFrame),
    Icc(crate::surface::CpuSurface),
}

#[derive(Debug)]
pub enum X11OutputVectorFrame {
    Builtin(VectorRenderedFrame),
    Icc(ManagedVectorFinalFrame),
}

#[derive(Debug)]
pub enum X11OutputVectorError {
    SettingsMismatch,
    IccProfileRequired,
    Builtin(RenderError),
    Icc(ManagedVectorFinalError),
}

#[derive(Debug)]
pub enum X11OutputRenderError {
    Builtin(RenderError),
    Icc(ManagedRenderError),
}

impl X11OutputBinding {
    #[cfg(target_os = "linux")]
    pub(crate) fn belongs_to_window(&self, window: super::X11Window) -> bool {
        self.id.owner == window.owner
    }

    pub fn logical_to_root_rect(&self, rectangle: PixelRect) -> Result<PixelRect, ScalingError> {
        self.settings
            .scale
            .snap_rect(rectangle)?
            .translated(self.bounds.x(), self.bounds.y())
            .map_err(ScalingError::Geometry)
    }

    pub fn root_damage(&self, rectangle: PixelRect) -> Result<Option<PixelRect>, ScalingError> {
        let damage = self
            .settings
            .scale
            .damage_rect(rectangle)?
            .translated(self.bounds.x(), self.bounds.y())
            .map_err(ScalingError::Geometry)?;
        Ok(damage.intersection(self.bounds))
    }

    pub fn root_to_logical_position(&self, x: i64, y: i64) -> Result<(f64, f64), ScalingError> {
        let x = x
            .checked_sub(self.bounds.x())
            .ok_or(ScalingError::GeometryOverflow)?;
        let y = y
            .checked_sub(self.bounds.y())
            .ok_or(ScalingError::GeometryOverflow)?;
        let scale = self.settings.scale;
        Ok((scale.physical_to_logical(x), scale.physical_to_logical(y)))
    }

    pub fn prepare_vector(
        &self,
        dimensions: PixelDimensions,
        background: ProfiledColor,
        coverage: VectorCoverage,
        fills: &[VectorFill],
    ) -> Result<LogicalVectorScene, VectorTransformError> {
        LogicalVectorScene::prepare(
            dimensions,
            background,
            self.settings.scale,
            self.settings.profile,
            coverage,
            fills,
        )
    }

    /// Optional GPU ICC final encoding uses the shared packing cache; a scene prepared for
    /// another scale/profile is rejected, as is RequireGpuFinal without a profile.
    pub fn render_vector(
        &self,
        renderer: &Renderer,
        scene: &LogicalVectorScene,
        policy: ManagedVectorFinalPolicy,
        cache: &mut ManagedVectorFinalCache,
    ) -> Result<X11OutputVectorFrame, X11OutputVectorError> {
        if scene.scale != self.settings.scale
            || scene.scene.output_profile() != self.settings.profile
        {
            return Err(X11OutputVectorError::SettingsMismatch);
        }
        match &self.profile {
            Some(profile) => renderer
                .render_vector_with_icc_final_cached(&scene.scene, profile.clone(), policy, cache)
                .map(X11OutputVectorFrame::Icc)
                .map_err(X11OutputVectorError::Icc),
            None if policy == ManagedVectorFinalPolicy::RequireGpuFinal => {
                Err(X11OutputVectorError::IccProfileRequired)
            }
            None => renderer
                .render_vector(&scene.scene)
                .map(X11OutputVectorFrame::Builtin)
                .map_err(X11OutputVectorError::Builtin),
        }
    }

    pub fn render(
        &self,
        renderer: &Renderer,
        dimensions: PixelDimensions,
        background: ProfiledColor,
        fills: &[RenderFill],
    ) -> Result<X11OutputFrame, X11OutputRenderError> {
        match &self.profile {
            Some(profile) => renderer
                .render_with_icc(
                    dimensions,
                    background,
                    fills,
                    self.settings,
                    profile.clone(),
                )
                .map(X11OutputFrame::Icc)
                .map_err(X11OutputRenderError::Icc),
            None => renderer
                .render(dimensions, background, fills, self.settings)
                .map(X11OutputFrame::Builtin)
                .map_err(X11OutputRenderError::Builtin),
        }
    }
}

/// One RandR discovery; stable_topology is false when the resource or configuration timestamps
/// or CRTC/output lists changed during the queries.
#[derive(Debug)]
pub struct X11OutputSnapshot {
    pub root: X11PeerWindow,
    pub version: (u32, u32),
    pub first_event: u8,
    pub timestamp: u32,
    pub config_timestamp: u32,
    pub stable_topology: bool,
    pub screen_millimeters: Option<(u16, u16)>,
    pub desktop: Option<X11DesktopSettings>,
    pub outputs: Vec<X11Output>,
    /// Active RandR 1.5 monitors in server order; None on servers older than 1.5.
    pub monitors: Option<Vec<X11RandrMonitor>>,
}

/// One active RandR 1.5 monitor: a named root rectangle with its physical size, covering the
/// listed outputs (none for a purely virtual monitor). Automatic monitors mirror one output.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct X11RandrMonitor {
    pub name: String,
    pub primary: bool,
    pub automatic: bool,
    pub bounds: PixelRect,
    pub millimeters: (u32, u32),
    pub outputs: Vec<u32>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11OutputChangeKind {
    Added,
    Removed,
    Changed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11OutputChange {
    pub id: X11OutputId,
    pub kind: X11OutputChangeKind,
}

#[derive(Clone, Debug)]
pub struct X11OutputUpdate {
    pub previous: Option<Arc<X11OutputSnapshot>>,
    pub current: Arc<X11OutputSnapshot>,
    pub changes: Vec<X11OutputChange>,
}

#[derive(Debug)]
pub enum X11OutputRefreshError {
    Submission(crate::x11_worker::X11SubmissionError),
    Worker(crate::x11_worker::X11WorkerError),
    Commit(X11Error),
    Unexpected(Box<crate::x11_worker::X11OperationResult>),
}

#[derive(Debug, Default)]
pub struct X11OutputTracker {
    current: Option<Arc<X11OutputSnapshot>>,
}

impl X11OutputTracker {
    pub fn current(&self) -> Option<&Arc<X11OutputSnapshot>> {
        self.current.as_ref()
    }

    /// Publishes only a stable-topology refresh of the same root; no callbacks run during commit.
    /// Unchanged ICC bytes keep the previous parsed profile Arc.
    pub fn commit(&mut self, mut snapshot: X11OutputSnapshot) -> Result<X11OutputUpdate, X11Error> {
        if !snapshot.stable_topology {
            return Err(X11Error::Invalid(
                "output topology changed during discovery",
            ));
        }
        if self
            .current
            .as_ref()
            .is_some_and(|old| old.root != snapshot.root)
        {
            return Err(X11Error::Invalid("foreign output refresh"));
        }
        let mut changes = Vec::new();
        for output in &mut snapshot.outputs {
            let old = self
                .current
                .as_ref()
                .and_then(|old| old.outputs.iter().find(|old| old.id == output.id));
            let Some(old) = old else {
                changes.push(X11OutputChange {
                    id: output.id,
                    kind: X11OutputChangeKind::Added,
                });
                continue;
            };
            if same_icc(&old.icc, &output.icc) {
                if let X11OutputIccState::Parsed(profile) = &old.icc.state {
                    output.icc.state = X11OutputIccState::Parsed(profile.clone());
                }
            }
            if !same_output(old, output) {
                changes.push(X11OutputChange {
                    id: output.id,
                    kind: X11OutputChangeKind::Changed,
                });
            }
        }
        if let Some(old) = &self.current {
            for output in &old.outputs {
                if !snapshot.outputs.iter().any(|new| new.id == output.id) {
                    changes.push(X11OutputChange {
                        id: output.id,
                        kind: X11OutputChangeKind::Removed,
                    });
                }
            }
        }
        let current = Arc::new(snapshot);
        let previous = self.current.replace(current.clone());
        Ok(X11OutputUpdate {
            previous,
            current,
            changes,
        })
    }

    pub fn binding_for_rect(
        &self,
        rectangle: PixelRect,
        working: RgbProfile,
    ) -> Result<Option<X11OutputBinding>, X11Error> {
        self.output_for_rect(rectangle)
            .map(|output| output.binding(working))
            .transpose()
    }

    /// True while the current snapshot still has this output with the same scale, bounds and
    /// profile.
    pub fn binding_is_current(&self, binding: &X11OutputBinding) -> bool {
        self.current.as_ref().is_some_and(|snapshot| {
            snapshot.outputs.iter().any(|output| {
                output.id == binding.id
                    && output.scale == binding.settings.scale
                    && output.bounds == binding.bounds
                    && match (&output.icc.state, &binding.profile) {
                        (X11OutputIccState::Absent, None) => true,
                        (X11OutputIccState::Parsed(expected), Some(actual)) => {
                            Arc::ptr_eq(expected, actual)
                        }
                        _ => false,
                    }
            })
        })
    }

    /// Discovers on the worker and commits; dropping the future leaves the tracker unchanged.
    pub async fn refresh(
        &mut self,
        worker: &crate::x11_worker::X11Worker,
        options: X11OutputOptions,
    ) -> Result<X11OutputUpdate, X11OutputRefreshError> {
        use crate::x11_worker::{X11Operation, X11OperationResult};
        let future = worker
            .submit(X11Operation::DiscoverOutputs(options))
            .map_err(X11OutputRefreshError::Submission)?;
        match future.await.map_err(X11OutputRefreshError::Worker)? {
            X11OperationResult::OutputsDiscovered(snapshot) => {
                self.commit(snapshot).map_err(X11OutputRefreshError::Commit)
            }
            other => Err(X11OutputRefreshError::Unexpected(Box::new(other))),
        }
    }

    pub fn output_for_rect(&self, rectangle: PixelRect) -> Option<&X11Output> {
        self.current
            .as_ref()?
            .outputs
            .iter()
            .filter_map(|output| {
                let overlap = output.bounds.intersection(rectangle)?;
                let area = u64::from(overlap.width()) * u64::from(overlap.height());
                let key = (area, output.primary, std::cmp::Reverse(output.id.output));
                (area != 0).then_some((output, key))
            })
            .max_by_key(|(_, key)| *key)
            .map(|(output, _)| output)
    }
}

fn same_icc(a: &X11OutputIcc, b: &X11OutputIcc) -> bool {
    if a.source != b.source
        || a.atom != b.atom
        || a.property_type != b.property_type
        || a.format != b.format
        || a.bytes_after != b.bytes_after
        || a.bytes != b.bytes
    {
        return false;
    }
    match (&a.state, &b.state) {
        (X11OutputIccState::Absent, X11OutputIccState::Absent)
        | (X11OutputIccState::Incomplete, X11OutputIccState::Incomplete)
        | (X11OutputIccState::UnsupportedProperty, X11OutputIccState::UnsupportedProperty)
        | (X11OutputIccState::Rejected(_), X11OutputIccState::Rejected(_)) => true,
        (X11OutputIccState::Parsed(left), X11OutputIccState::Parsed(right)) => {
            a.source != X11OutputProfileSource::ExplicitProfile || Arc::ptr_eq(left, right)
        }
        _ => false,
    }
}

fn same_output(a: &X11Output, b: &X11Output) -> bool {
    a.id == b.id
        && a.name == b.name
        && a.crtc == b.crtc
        && a.primary == b.primary
        && a.bounds == b.bounds
        && a.millimeters == b.millimeters
        && a.rotation == b.rotation
        && a.current_transform == b.current_transform
        && a.scale == b.scale
        && a.scale_source == b.scale_source
        && a.desktop_default == b.desktop_default
        && same_icc(&a.icc, &b.icc)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11OutputWatch {
    owner: OwnerId,
    root: u32,
    first_event: u8,
    desktop_manager: Option<X11PeerWindow>,
    desktop_property: Option<u32>,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct OutputWatchState {
    opcode: u8,
    token: X11OutputWatch,
    previous: X11EventMask,
    installed: X11EventMask,
    qualified: bool,
    desktop_masks: Option<(X11EventMask, X11EventMask)>,
}

impl X11OutputWatch {
    pub fn desktop_manager(self) -> Option<X11PeerWindow> {
        self.desktop_manager
    }

    pub fn needs_desktop_refresh(self, snapshot: &X11OutputSnapshot) -> bool {
        snapshot.desktop.as_ref().is_some_and(|desktop| {
            desktop.final_manager.or(desktop.manager) != self.desktop_manager
                || desktop.property != self.desktop_property
        })
    }

    /// Structural refresh hint only; output_event_is_current also checks the connection's
    /// installed watch. Manager announcements are SendEvent messages and stay hints.
    pub fn matches(&self, event: &X11Event) -> bool {
        if let X11EventKind::ClientMessage { window, format, .. } = &event.kind {
            return *window == self.root && *format == PROPERTY_FORMAT_WORD;
        }
        if event.synthetic {
            return false;
        }
        match &event.kind {
            X11EventKind::Opaque { event_type, bytes } => {
                if *event_type == self.first_event {
                    word(bytes, SCREEN_CHANGE_ROOT).ok() == Some(self.root)
                } else if *event_type == self.first_event + RR_NOTIFY_EVENT_OFFSET {
                    let offset = match bytes[1] {
                        NOTIFY_CRTC_CHANGE => CRTC_CHANGE_WINDOW,
                        NOTIFY_OUTPUT_CHANGE => OUTPUT_CHANGE_WINDOW,
                        NOTIFY_OUTPUT_PROPERTY => OUTPUT_PROPERTY_WINDOW,
                        _ => return false,
                    };
                    word(bytes, offset).ok() == Some(self.root)
                } else {
                    false
                }
            }
            X11EventKind::PropertyChanged { window, atom, .. } => {
                *window == self.root
                    || self
                        .desktop_manager
                        .is_some_and(|manager| manager.id == *window)
                        && self
                            .desktop_property
                            .is_none_or(|property| property == *atom)
            }
            X11EventKind::Destroy { window, .. } => self
                .desktop_manager
                .is_some_and(|manager| manager.id == *window),
            _ => false,
        }
    }
}

impl OutputWatchState {
    pub(super) fn invalidate_root(&mut self, window: X11PeerWindow) {
        if window.owner == self.token.owner
            && (window.id == self.token.root || self.token.desktop_manager == Some(window))
        {
            self.qualified = false;
        }
    }
}

struct Resources {
    timestamp: u32,
    config: u32,
    crtcs: Vec<u32>,
    outputs: Vec<u32>,
    refresh_rates: Vec<(u32, i32)>,
}

impl X11Connection {
    pub fn discover_outputs_for_screen(
        &mut self,
        screen: usize,
        options: &X11OutputOptions,
    ) -> Result<X11OutputSnapshot, X11Error> {
        if screen >= self.setup.screens.len() {
            return Err(X11Error::Invalid("screen index"));
        }
        let original = std::mem::replace(&mut self.screen, screen);
        let result = self.discover_outputs(options);
        self.screen = original;
        result
    }

    pub fn discover_outputs(
        &mut self,
        options: &X11OutputOptions,
    ) -> Result<X11OutputSnapshot, X11Error> {
        let root = X11PeerWindow {
            owner: self.owner,
            id: self.screen().root,
        };
        let (opcode, first_event, version) = self.output_extension()?;
        let screen_millimeters = Some(self.output_screen_millimeters(opcode)?);
        let before = self.output_resources(opcode)?;
        let mut request = request(opcode, OUTPUT_PRIMARY, RESOURCE_QUERY_BYTES);
        put_u32(&mut request, root.id);
        let reply = self.output_reply(&request, OUTPUT_PRIMARY)?;
        if !reply.additional.is_empty() {
            return Err(X11Error::Invalid("RandR primary reply"));
        }
        let primary = word(&reply.header, PRIMARY_OUTPUT)?;
        let desktop = if options.read_desktop_settings {
            let desktop = self.desktop_settings_into_requests(self.screen, &mut Vec::new());
            if self.is_closed() {
                return Err(X11Error::Closed);
            }
            Some(desktop)
        } else {
            None
        };
        let desktop_scale = desktop
            .as_ref()
            .and_then(X11DesktopSettings::effective_scale);
        let mut outputs = Vec::new();
        for output in &before.outputs {
            let observed =
                self.output_observation(opcode, *output, &before, primary, options, desktop_scale)?;
            outputs.extend(observed);
        }
        if options.single_output_root_icc && outputs.len() == 1 {
            let output = &mut outputs[0];
            if matches!(output.icc.state, X11OutputIccState::Absent)
                && output.icc.source == X11OutputProfileSource::RandROutput
            {
                let name = X11AtomName::new(ICC_NAME.to_vec())?;
                let mut icc = self.output_icc_property(opcode, output.id.output, Some(&name))?;
                icc.source = X11OutputProfileSource::SingleOutputRoot;
                output.icc = icc;
            }
        }
        let monitors = if version.1 >= RANDR_MONITORS_MINOR {
            Some(self.output_monitors(opcode, root.id)?)
        } else {
            None
        };
        let after = self.output_resources(opcode)?;
        Ok(X11OutputSnapshot {
            root,
            version,
            first_event,
            timestamp: before.timestamp,
            config_timestamp: before.config,
            stable_topology: before.timestamp == after.timestamp
                && before.config == after.config
                && before.outputs == after.outputs
                && before.crtcs == after.crtcs,
            screen_millimeters,
            desktop,
            outputs,
            monitors,
        })
    }

    // RRGetMonitors with get_active set; each monitor name atom is resolved to its text.
    fn output_monitors(&mut self, opcode: u8, root: u32) -> Result<Vec<X11RandrMonitor>, X11Error> {
        let mut query = request(opcode, GET_MONITORS, MONITORS_QUERY_BYTES);
        put_u32(&mut query, root);
        query.extend_from_slice(&MONITORS_ACTIVE_ONLY);
        let reply = self.output_reply(&query, GET_MONITORS)?;
        let count = word(&reply.header, MONITORS_COUNT)? as usize;
        let bytes = &reply.additional;
        let mut records = Vec::new();
        let mut offset = 0;
        for _ in 0..count {
            let record = bytes
                .get(offset..offset + MONITOR_INFO_BYTES)
                .ok_or(X11Error::Invalid("RandR monitor extent"))?;
            let outputs = usize::from(short(record, MONITOR_OUTPUT_COUNT)?);
            let end = offset + MONITOR_INFO_BYTES + outputs * WORD_BYTES;
            if end > bytes.len() {
                return Err(X11Error::Invalid("RandR monitor outputs extent"));
            }
            let outputs = (0..outputs)
                .map(|index| word(bytes, offset + MONITOR_INFO_BYTES + index * WORD_BYTES))
                .collect::<Result<Vec<_>, _>>()?;
            let bounds = PixelRect::new(
                i64::from(short(record, MONITOR_X)? as i16),
                i64::from(short(record, MONITOR_Y)? as i16),
                u32::from(short(record, MONITOR_WIDTH)?),
                u32::from(short(record, MONITOR_HEIGHT)?),
            )
            .map_err(|_| X11Error::Invalid("RandR monitor geometry"))?;
            records.push((
                word(record, 0)?,
                record[MONITOR_PRIMARY] != 0,
                record[MONITOR_AUTOMATIC] != 0,
                bounds,
                (
                    word(record, MONITOR_WIDTH_MM)?,
                    word(record, MONITOR_HEIGHT_MM)?,
                ),
                outputs,
            ));
            offset = end;
        }
        if offset != bytes.len() {
            return Err(X11Error::Invalid("RandR monitor list length"));
        }
        let mut monitors = Vec::with_capacity(records.len());
        for (atom, primary, automatic, bounds, millimeters, outputs) in records {
            let atom = self.observed_atom(atom)?;
            let name = self.get_atom_name(atom)?;
            let name = std::str::from_utf8(name.as_bytes())
                .map_err(|_| X11Error::Invalid("RandR monitor name"))?
                .to_owned();
            monitors.push(X11RandrMonitor {
                name,
                primary,
                automatic,
                bounds,
                millimeters,
                outputs,
            });
        }
        Ok(monitors)
    }

    fn output_extension(&mut self) -> Result<(u8, u8, (u32, u32)), X11Error> {
        let name = b"RANDR";
        let mut query = request(
            OPCODE_QUERY_EXTENSION,
            0,
            super::QUERY_EXTENSION_FIXED_BYTES + name.len() + padding(name.len()),
        );
        put_u16(&mut query, name.len() as u16);
        put_u16(&mut query, 0);
        query.extend_from_slice(name);
        pad(&mut query);
        let reply = self.output_reply(&query, 0)?;
        let present = reply.header[super::EXTENSION_PRESENT_OFFSET];
        if !reply.additional.is_empty() || present > 1 {
            return Err(X11Error::Invalid("RandR advertisement"));
        }
        if present == 0 {
            return Err(X11Error::Unsupported("RandR absent"));
        }
        let opcode = reply.header[super::EXTENSION_MAJOR_OPCODE_OFFSET];
        let event = reply.header[super::EXTENSION_FIRST_EVENT_OFFSET];
        if opcode < super::EXTENSION_MAJOR_OPCODE_MINIMUM
            || !(EXTENSION_EVENT_MINIMUM..EXTENSION_EVENT_CEILING).contains(&event)
        {
            return Err(X11Error::Invalid("RandR opcode/event base"));
        }
        let mut query = request(opcode, QUERY_VERSION, TIMESTAMP_QUERY_BYTES);
        put_u32(&mut query, RANDR_MAJOR);
        put_u32(&mut query, RANDR_REQUESTED_MINOR);
        let reply = self.output_reply(&query, QUERY_VERSION)?;
        let version = (
            word(&reply.header, QUERY_VERSION_MAJOR)?,
            word(&reply.header, QUERY_VERSION_MINOR)?,
        );
        if !reply.additional.is_empty() || version.0 != RANDR_MAJOR || version.1 < RANDR_MINOR {
            return Err(X11Error::Unsupported("RandR 1.3 required"));
        }
        Ok((opcode, event, version))
    }

    fn output_reply(&mut self, request: &[u8], minor: u8) -> Result<X11Reply, X11Error> {
        self.output_reply_with_limit(request, minor, super::MAX_X11_SERVER_PAYLOAD_BYTES)
    }

    fn output_reply_with_limit(
        &mut self,
        request: &[u8],
        minor: u8,
        maximum: usize,
    ) -> Result<X11Reply, X11Error> {
        let token = self.send(request)?;
        let extension = token.opcode >= super::EXTENSION_MAJOR_OPCODE_MINIMUM;
        self.await_reply_with_limit(token, extension.then_some(u16::from(minor)), maximum)
    }

    fn output_screen_millimeters(&mut self, opcode: u8) -> Result<(u16, u16), X11Error> {
        let mut query = request(opcode, SCREEN_INFO, RESOURCE_QUERY_BYTES);
        put_u32(&mut query, self.screen().root);
        let reply = self.output_reply(&query, SCREEN_INFO)?;
        let count = usize::from(short(&reply.header, SCREEN_INFO_SIZE_COUNT)?);
        let selected = usize::from(short(&reply.header, SCREEN_INFO_SIZE_INDEX)?);
        let rates = usize::from(short(&reply.header, SCREEN_INFO_RATE_COUNT)?);
        let length = count * SCREEN_SIZE_BYTES + rates * HALFWORD_BYTES;
        if selected >= count || length + padding(length) != reply.additional.len() {
            return Err(X11Error::Invalid("RandR screen size records"));
        }
        let offset = selected * SCREEN_SIZE_BYTES;
        let width_mm = short(&reply.additional, offset + SCREEN_SIZE_WIDTH_MM)?;
        let height_mm = short(&reply.additional, offset + SCREEN_SIZE_HEIGHT_MM)?;
        let rotated = short(&reply.header, SCREEN_INFO_ROTATION)? & SCREEN_ROTATE_QUARTER_TURN != 0;
        Ok(if rotated {
            (height_mm, width_mm)
        } else {
            (width_mm, height_mm)
        })
    }

    fn output_resources(&mut self, opcode: u8) -> Result<Resources, X11Error> {
        let mut query = request(opcode, RESOURCES_CURRENT, RESOURCE_QUERY_BYTES);
        put_u32(&mut query, self.screen().root);
        let reply = self.output_reply(&query, RESOURCES_CURRENT)?;
        let crtcs = usize::from(short(&reply.header, RESOURCE_CRTC_COUNT)?);
        let outputs = usize::from(short(&reply.header, RESOURCE_OUTPUT_COUNT)?);
        let modes = usize::from(short(&reply.header, RESOURCE_MODE_COUNT)?);
        let names = usize::from(short(&reply.header, RESOURCE_NAME_BYTES)?);
        let length = (crtcs + outputs) * WORD_BYTES + modes * MODE_BYTES + names;
        if length + padding(length) != reply.additional.len() {
            return Err(X11Error::Invalid("RandR resource lengths"));
        }
        let mut ids = Vec::with_capacity(crtcs + outputs);
        for index in 0..crtcs + outputs {
            let id = word(&reply.additional, index * WORD_BYTES)?;
            if id == 0 || ids.contains(&id) {
                return Err(X11Error::Invalid("duplicate RandR resource"));
            }
            ids.push(id);
        }
        let mut refresh_rates: Vec<(u32, i32)> = Vec::with_capacity(modes);
        for index in 0..modes {
            let offset = (crtcs + outputs) * WORD_BYTES + index * MODE_BYTES;
            let mode = &reply.additional[offset..offset + MODE_BYTES];
            let id = word(mode, 0)?;
            if id == 0 || refresh_rates.iter().any(|(existing, _)| *existing == id) {
                return Err(X11Error::Invalid("duplicate RandR mode"));
            }
            let mut clock = u64::from(word(mode, MODE_DOT_CLOCK)?);
            let mut total = u64::from(short(mode, MODE_HORIZONTAL_TOTAL)?)
                * u64::from(short(mode, MODE_VERTICAL_TOTAL)?);
            let flags = word(mode, MODE_FLAGS)?;
            if flags & MODE_INTERLACE != 0 {
                clock *= 2;
            }
            if flags & MODE_DOUBLE_SCAN != 0 {
                total *= 2;
            }
            let rate = if total == 0 {
                0
            } else {
                i32::try_from(clock * REFRESH_MILLIHZ_PER_HZ / total)
                    .map_err(|_| X11Error::Invalid("RandR refresh range"))?
            };
            refresh_rates.push((id, rate));
        }
        let outputs = ids.split_off(crtcs);
        Ok(Resources {
            timestamp: word(&reply.header, RESOURCE_TIMESTAMP)?,
            config: word(&reply.header, RESOURCE_CONFIG_TIMESTAMP)?,
            crtcs: ids,
            outputs,
            refresh_rates,
        })
    }

    fn output_observation(
        &mut self,
        opcode: u8,
        output: u32,
        resources: &Resources,
        primary: u32,
        options: &X11OutputOptions,
        desktop_scale: Option<ScaleFactor>,
    ) -> Result<Option<X11Output>, X11Error> {
        let mut query = request(opcode, OUTPUT_INFO, TIMESTAMP_QUERY_BYTES);
        put_u32(&mut query, output);
        put_u32(&mut query, resources.config);
        let reply = self.output_reply(&query, OUTPUT_INFO)?;
        if reply.header[1] != 0 {
            return Err(X11Error::Invalid("RandR configuration changed"));
        }
        let bytes = [reply.header.as_slice(), reply.additional.as_slice()].concat();
        let crtc = word(&bytes, OUTPUT_CRTC)?;
        let connection = bytes[OUTPUT_CONNECTION];
        let crtcs = usize::from(short(&bytes, OUTPUT_CRTC_COUNT)?);
        let modes = usize::from(short(&bytes, OUTPUT_MODE_COUNT)?);
        let preferred = usize::from(short(&bytes, OUTPUT_PREFERRED_COUNT)?);
        let clones = usize::from(short(&bytes, OUTPUT_CLONE_COUNT)?);
        let name_length = usize::from(short(&bytes, OUTPUT_NAME_BYTES)?);
        let name_offset = OUTPUT_INFO_FIXED + (crtcs + modes + clones) * WORD_BYTES;
        let end = name_offset + name_length;
        if connection > OUTPUT_UNKNOWN_CONNECTION
            || preferred > modes
            || name_length == 0
            || end + padding(end) != bytes.len()
        {
            return Err(X11Error::Invalid("RandR output info extent"));
        }
        if connection != 0 || crtc == 0 {
            return Ok(None);
        }
        if !resources.crtcs.contains(&crtc) {
            return Err(X11Error::Invalid("RandR output CRTC absent"));
        }
        let name = std::str::from_utf8(&bytes[name_offset..end])
            .ok()
            .filter(|name| !name.contains('\0'))
            .ok_or(X11Error::Invalid("RandR output name"))?
            .to_owned();
        let mut query = request(opcode, CRTC_INFO, TIMESTAMP_QUERY_BYTES);
        put_u32(&mut query, crtc);
        put_u32(&mut query, resources.config);
        let reply = self.output_reply(&query, CRTC_INFO)?;
        if reply.header[1] != 0 {
            return Err(X11Error::Invalid("RandR CRTC configuration changed"));
        }
        let active = usize::from(short(&reply.header, CRTC_OUTPUT_COUNT)?);
        let possible = usize::from(short(&reply.header, CRTC_POSSIBLE_COUNT)?);
        if (active + possible) * WORD_BYTES != reply.additional.len()
            || !(0..active)
                .any(|index| word(&reply.additional, index * WORD_BYTES).ok() == Some(output))
        {
            return Err(X11Error::Invalid("RandR CRTC output association"));
        }
        let bounds = PixelRect::new(
            i64::from(short(&reply.header, CRTC_X)? as i16),
            i64::from(short(&reply.header, CRTC_Y)? as i16),
            u32::from(short(&reply.header, CRTC_WIDTH)?),
            u32::from(short(&reply.header, CRTC_HEIGHT)?),
        )
        .map_err(|_| X11Error::Invalid("RandR CRTC geometry"))?;
        let mode = word(&reply.header, CRTC_MODE)?;
        if bounds.is_empty() || mode == 0 {
            return Err(X11Error::Invalid("RandR inactive CRTC"));
        }
        let refresh_rate_millihz = resources
            .refresh_rates
            .iter()
            .find(|(id, _)| *id == mode)
            .map(|(_, rate)| *rate)
            .ok_or(X11Error::Invalid("CRTC mode absent from resources"))?;
        let rotation = short(&reply.header, CRTC_ROTATION)?;
        let mut query = request(opcode, CRTC_TRANSFORM, RESOURCE_QUERY_BYTES);
        put_u32(&mut query, crtc);
        let reply = self.output_reply(&query, CRTC_TRANSFORM)?;
        let transform = [reply.header.as_slice(), reply.additional.as_slice()].concat();
        if transform.len() < TRANSFORM_FIXED || transform[TRANSFORM_SUPPORTED] > 1 {
            return Err(X11Error::Invalid("RandR transform extent"));
        }
        let pending_name = usize::from(short(&transform, TRANSFORM_PENDING_NAME)?);
        let pending_params = usize::from(short(&transform, TRANSFORM_PENDING_PARAMS)?);
        let current_name = usize::from(short(&transform, TRANSFORM_CURRENT_NAME)?);
        let current_params = usize::from(short(&transform, TRANSFORM_CURRENT_PARAMS)?);
        let filters = pending_name
            + padding(pending_name)
            + current_name
            + padding(current_name)
            + (pending_params + current_params) * WORD_BYTES;
        if TRANSFORM_FIXED + filters != transform.len() {
            return Err(X11Error::Invalid("RandR transform filter extent"));
        }
        let mut current_transform = IDENTITY_TRANSFORM;
        for (index, value) in current_transform.iter_mut().enumerate() {
            *value = word(&transform, TRANSFORM_CURRENT + index * WORD_BYTES)? as i32;
        }
        let id = X11OutputId {
            owner: self.owner,
            root: self.screen().root,
            output,
        };
        let desktop_default = options
            .desktop_defaults
            .iter()
            .find(|entry| entry.output == id)
            .cloned();
        let fallback = desktop_default
            .as_ref()
            .filter(|entry| entry.config_timestamp == resources.config)
            .map(|entry| (entry.scale, X11OutputScaleSource::DesktopDefault))
            .or_else(|| desktop_scale.map(|scale| (scale, X11OutputScaleSource::XSettings)))
            .unwrap_or((options.default_scale, X11OutputScaleSource::DefaultPolicy));
        let rule = options.rules.iter().find(|rule| rule.name == name);
        let (scale, scale_source) = if let Some(scale) = rule.and_then(|rule| rule.scale) {
            (scale, X11OutputScaleSource::NamedPolicy)
        } else if options.read_scale_property {
            match self.output_scale_property(opcode, output)? {
                Some(scale) => (scale, X11OutputScaleSource::NativeProperty),
                None => fallback,
            }
        } else {
            fallback
        };
        let icc = match rule.and_then(|rule| rule.profile.as_ref()) {
            Some(profile) => X11OutputIcc {
                source: X11OutputProfileSource::ExplicitProfile,
                atom: None,
                property_type: 0,
                format: 0,
                bytes_after: 0,
                bytes: Arc::from([]),
                state: X11OutputIccState::Parsed(profile.clone()),
            },
            None => {
                let root_name = rule.and_then(|rule| rule.root_icc_property.as_ref());
                self.output_icc_property(opcode, output, root_name)?
            }
        };
        let mut identity = None;
        if let Some(atom) = self.output_atom(b"EDID", &mut Vec::new())? {
            let (_, format, remaining, edid) = self.output_property_bytes(
                opcode,
                output,
                atom,
                None,
                EDID_MAX_BYTES,
                &mut Vec::new(),
            )?;
            if format == PROPERTY_FORMAT_BYTE && remaining == 0 {
                identity = parse_output_edid(&edid);
            }
        }
        let (manufacturer, model) = match identity {
            Some((manufacturer, model)) => (Some(manufacturer), model),
            None => (None, None),
        };
        Ok(Some(X11Output {
            id,
            name,
            crtc,
            primary: output == primary,
            bounds,
            millimeters: (
                word(&bytes, OUTPUT_MM_WIDTH)?,
                word(&bytes, OUTPUT_MM_HEIGHT)?,
            ),
            refresh_rate_millihz,
            subpixel: bytes[OUTPUT_SUBPIXEL],
            manufacturer,
            model,
            rotation,
            current_transform,
            scale,
            scale_source,
            desktop_default,
            icc,
        }))
    }

    /// Interns an existing atom only; the InternAtom request is appended to requests.
    pub(super) fn output_atom(
        &mut self,
        name: &[u8],
        requests: &mut Vec<X11Request>,
    ) -> Result<Option<u32>, X11Error> {
        let before = self.sequence;
        let result = self.intern_atom(&X11AtomName::new(name.to_vec())?, true);
        if self.sequence != before {
            requests.push(X11Request {
                sequence: self.sequence,
                opcode: super::OPCODE_INTERN_ATOM,
            });
        }
        result.map(|resolved| resolved.map(|atom| atom.id))
    }

    pub(super) fn output_selection_owner(
        &mut self,
        selection: u32,
        requests: &mut Vec<X11Request>,
    ) -> Result<Option<X11PeerWindow>, X11Error> {
        let mut query = request(super::OPCODE_GET_SELECTION_OWNER, 0, RESOURCE_QUERY_BYTES);
        put_u32(&mut query, selection);
        let token = self.send(&query)?;
        requests.push(token);
        let reply =
            self.await_reply_with_limit(token, None, super::MAX_X11_SERVER_PAYLOAD_BYTES)?;
        if !reply.additional.is_empty() {
            return Err(X11Error::Invalid("desktop selection reply"));
        }
        match word(&reply.header, PRIMARY_OUTPUT)? {
            0 => Ok(None),
            window => self.peer_window(window).map(Some),
        }
    }

    /// Reads an output property, or a root-window property when core_window is set; the
    /// tuple is (type, format, bytes_after, bytes) with an absent property as all zero.
    pub(super) fn output_property_bytes(
        &mut self,
        opcode: u8,
        output: u32,
        atom: u32,
        core_window: Option<u32>,
        maximum: usize,
        requests: &mut Vec<X11Request>,
    ) -> Result<(u32, u8, u32, Vec<u8>), X11Error> {
        let mut query = match core_window {
            Some(_) => request(OPCODE_GET_PROPERTY, 0, CORE_PROPERTY_QUERY_BYTES),
            None => request(opcode, OUTPUT_PROPERTY, OUTPUT_PROPERTY_QUERY_BYTES),
        };
        put_u32(&mut query, core_window.unwrap_or(output));
        put_u32(&mut query, atom);
        put_u32(&mut query, 0);
        put_u32(&mut query, 0);
        put_u32(&mut query, (maximum / WORD_BYTES) as u32);
        if core_window.is_none() {
            put_u32(&mut query, 0);
        }
        let token = self.send(&query)?;
        requests.push(token);
        let minor = (token.opcode >= super::EXTENSION_MAJOR_OPCODE_MINIMUM)
            .then_some(u16::from(OUTPUT_PROPERTY));
        let limit = maximum.max(super::MAX_X11_SERVER_PAYLOAD_BYTES);
        let reply = self.await_reply_with_limit(token, minor, limit)?;
        let property_type = word(&reply.header, PROPERTY_TYPE)?;
        let format = reply.header[1];
        let after = word(&reply.header, PROPERTY_BYTES_AFTER)?;
        let units = word(&reply.header, PROPERTY_UNITS)? as usize;
        if property_type == 0 {
            if format != 0 || units != 0 || after != 0 || !reply.additional.is_empty() {
                return Err(X11Error::Invalid("absent output property reply"));
            }
            return Ok((0, 0, 0, Vec::new()));
        }
        if !matches!(
            format,
            PROPERTY_FORMAT_BYTE | PROPERTY_FORMAT_HALFWORD | PROPERTY_FORMAT_WORD
        ) {
            return Err(X11Error::Invalid("output property format"));
        }
        let length = units
            .checked_mul(usize::from(format) / u8::BITS as usize)
            .filter(|length| *length <= maximum)
            .ok_or(X11Error::Invalid("output property extent"))?;
        if length + padding(length) != reply.additional.len() {
            return Err(X11Error::Invalid("output property extent"));
        }
        let mut bytes = reply.additional;
        bytes.truncate(length);
        Ok((property_type, format, after, bytes))
    }

    fn output_icc_property(
        &mut self,
        opcode: u8,
        output: u32,
        root_name: Option<&X11AtomName>,
    ) -> Result<X11OutputIcc, X11Error> {
        let (source, name) = match root_name {
            Some(name) => (
                X11OutputProfileSource::ExplicitRoot(name.clone()),
                name.as_bytes(),
            ),
            None => (X11OutputProfileSource::RandROutput, ICC_NAME),
        };
        let atom = self.output_atom(name, &mut Vec::new())?;
        let root = root_name.map(|_| self.screen().root);
        let (property_type, format, bytes_after, bytes) = match atom {
            Some(atom) => self.output_property_bytes(
                opcode,
                output,
                atom,
                root,
                MAX_X11_OUTPUT_ICC_BYTES,
                &mut Vec::new(),
            )?,
            None => (0, 0, 0, Vec::new()),
        };
        let state = if property_type == 0 {
            X11OutputIccState::Absent
        } else if property_type != PREDEFINED_CARDINAL || format != PROPERTY_FORMAT_BYTE {
            X11OutputIccState::UnsupportedProperty
        } else if bytes_after != 0 {
            X11OutputIccState::Incomplete
        } else {
            match IccProfile::parse(&bytes) {
                Ok(profile) => X11OutputIccState::Parsed(Arc::new(profile)),
                Err(error) => X11OutputIccState::Rejected(Arc::new(error)),
            }
        };
        Ok(X11OutputIcc {
            source,
            atom,
            property_type,
            format,
            bytes_after,
            bytes: bytes.into(),
            state,
        })
    }

    fn output_scale_property(
        &mut self,
        opcode: u8,
        output: u32,
    ) -> Result<Option<ScaleFactor>, X11Error> {
        let Some(atom) = self.output_atom(SCALE_NAME, &mut Vec::new())? else {
            return Ok(None);
        };
        let maximum = WORD_BYTES * SCALE_RATIO_WORDS as usize;
        let (kind, format, after, bytes) =
            self.output_property_bytes(opcode, output, atom, None, maximum, &mut Vec::new())?;
        if kind == 0 {
            return Ok(None);
        }
        if kind != PREDEFINED_CARDINAL
            || format != PROPERTY_FORMAT_WORD
            || after != 0
            || bytes.len() != maximum
        {
            return Err(X11Error::Invalid(
                "output scale requires complete CARDINAL ratio",
            ));
        }
        ScaleFactor::new(word(&bytes, 0)?, word(&bytes, WORD_BYTES)?)
            .map(Some)
            .map_err(|_| X11Error::Invalid("zero output scale ratio"))
    }

    /// Publishes only this toolkit's UI-scale metadata; CRTC transforms, modes, gamma ramps and
    /// foreign preferences are untouched. The RandR property event drives refresh.
    pub fn set_output_scale(
        &mut self,
        output: X11OutputId,
        scale: ScaleFactor,
    ) -> Result<(), X11Error> {
        self.change_output_scale(output, Some(scale))
    }

    /// Remove only the toolkit-owned override so desktop/default policy applies on refresh.
    pub fn clear_output_scale(&mut self, output: X11OutputId) -> Result<(), X11Error> {
        self.change_output_scale(output, None)
    }

    fn change_output_scale(
        &mut self,
        output: X11OutputId,
        scale: Option<ScaleFactor>,
    ) -> Result<(), X11Error> {
        if output.owner != self.owner || output.root != self.screen().root {
            return Err(X11Error::Invalid("foreign output scale target"));
        }
        let (opcode, _, _) = self.output_extension()?;
        let atom = self
            .intern_atom(&X11AtomName::new(SCALE_NAME.to_vec())?, false)?
            .ok_or(X11Error::Invalid("scale atom creation absent"))?;
        let mut bytes = match scale {
            Some(_) => request(opcode, CHANGE_OUTPUT_PROPERTY, OUTPUT_SCALE_WRITE_BYTES),
            None => request(opcode, DELETE_OUTPUT_PROPERTY, TIMESTAMP_QUERY_BYTES),
        };
        put_u32(&mut bytes, output.output);
        put_u32(&mut bytes, atom.id);
        if let Some(scale) = scale {
            put_u32(&mut bytes, PREDEFINED_CARDINAL);
            bytes.push(PROPERTY_FORMAT_WORD);
            bytes.push(0);
            put_u16(&mut bytes, 0);
            put_u32(&mut bytes, SCALE_RATIO_WORDS);
            put_u32(&mut bytes, scale.numerator());
            put_u32(&mut bytes, scale.denominator());
        }
        let write = self.send(&bytes)?;
        self.confirm_output_writes(&[write])
    }

    /// Barrier after writes; a server error for any listed request is returned.
    fn confirm_output_writes(&mut self, writes: &[X11Request]) -> Result<(), X11Error> {
        let confirmation = self.synchronize()?;
        let rejected = confirmation.errors.iter().find(|error| {
            writes.iter().any(|request| {
                error.sequence == request.sequence as u16 && error.major_opcode == request.opcode
            })
        });
        match rejected {
            Some(error) => Err(X11Error::ServerRequest(*error)),
            None => Ok(()),
        }
    }

    fn output_watch_mask(events: X11EventMask) -> Result<X11EventMask, X11Error> {
        X11EventMask::from_bits(
            events.bits() | X11EventMask::PROPERTY_CHANGED.bits() | X11EventMask::STRUCTURE.bits(),
        )
    }

    /// RandR interests have one owner per connection; root and desktop-manager interests merge
    /// with their observed masks. A failed install leaves the state for unwatch_outputs.
    pub fn watch_outputs(&mut self) -> Result<X11OutputWatch, X11Error> {
        if self.output_watch.is_some() {
            return Err(X11Error::Invalid("output watcher already installed"));
        }
        let (opcode, first_event, _) = self.output_extension()?;
        let root = X11PeerWindow {
            owner: self.owner,
            id: self.screen().root,
        };
        let previous = self.get_peer_event_mask(root)?.events;
        let installed = Self::output_watch_mask(previous)?;
        let desktop = self.desktop_settings_into_requests(self.screen, &mut Vec::new());
        if self.is_closed() {
            return Err(X11Error::Closed);
        }
        let desktop_manager = desktop.final_manager.or(desktop.manager);
        let desktop_masks = match desktop_manager {
            Some(manager) => {
                let previous = self.get_peer_event_mask(manager)?.events;
                Some((previous, Self::output_watch_mask(previous)?))
            }
            None => None,
        };
        let watch = X11OutputWatch {
            owner: self.owner,
            root: root.id,
            first_event,
            desktop_manager,
            desktop_property: desktop.property,
        };
        self.output_watch = Some(OutputWatchState {
            opcode,
            token: watch,
            previous,
            installed,
            qualified: false,
            desktop_masks,
        });
        let mut writes = Vec::new();
        if let (Some(manager), Some((previous, installed))) = (desktop_manager, desktop_masks) {
            if previous != installed {
                writes.push(self.set_peer_event_mask(manager, installed)?);
            }
        }
        if installed != previous {
            writes.push(self.set_peer_event_mask(root, installed)?);
        }
        let mut bytes = request(opcode, SELECT_INPUT, TIMESTAMP_QUERY_BYTES);
        put_u32(&mut bytes, root.id);
        put_u16(&mut bytes, RANDR_MASK);
        put_u16(&mut bytes, 0);
        writes.push(self.send(&bytes)?);
        self.confirm_output_writes(&writes)?;
        if let Some(state) = &mut self.output_watch {
            state.qualified = true;
        }
        Ok(watch)
    }

    /// Restores the masks this watch changed; a mask changed by someone else since is a conflict
    /// and a destroyed desktop manager is skipped.
    pub fn unwatch_outputs(&mut self, watch: X11OutputWatch) -> Result<(), X11Error> {
        let state = self
            .output_watch
            .filter(|state| state.token == watch)
            .ok_or(X11Error::Invalid("stale output watcher"))?;
        if let Some(state) = &mut self.output_watch {
            state.qualified = false;
        }
        let root = X11PeerWindow {
            owner: self.owner,
            id: watch.root,
        };
        let current = self.get_peer_event_mask(root)?.events;
        if current != state.installed && current != state.previous {
            return Err(X11Error::Invalid("output root event-mask conflict"));
        }
        let mut restore_desktop = None;
        if let (Some(manager), Some((previous, installed))) =
            (watch.desktop_manager, state.desktop_masks)
        {
            match self.get_peer_event_mask(manager) {
                Ok(observation) if observation.events == previous => {}
                Ok(observation) if observation.events == installed => {
                    restore_desktop = Some((manager, previous))
                }
                Ok(_) => return Err(X11Error::Invalid("desktop event-mask conflict")),
                Err(X11Error::ServerRequest(error)) if error.code == BAD_WINDOW => {}
                Err(error) => return Err(error),
            }
        }
        let mut bytes = request(state.opcode, SELECT_INPUT, TIMESTAMP_QUERY_BYTES);
        put_u32(&mut bytes, watch.root);
        put_u32(&mut bytes, 0);
        let mut writes = vec![self.send(&bytes)?];
        if let Some((manager, previous)) = restore_desktop {
            writes.push(self.set_peer_event_mask(manager, previous)?);
        }
        if current != state.previous {
            writes.push(self.set_peer_event_mask(root, state.previous)?);
        }
        self.confirm_output_writes(&writes)?;
        self.output_watch = None;
        Ok(())
    }

    pub fn current_output_watch(&self) -> Option<X11OutputWatch> {
        self.output_watch.map(|state| state.token)
    }

    pub fn output_event_is_current(&self, watch: X11OutputWatch, event: &X11Event) -> bool {
        self.output_watch
            .is_some_and(|state| state.token == watch && state.qualified)
            && !self.is_closed()
            && watch.matches(event)
    }
}

fn word(bytes: &[u8], offset: usize) -> Result<u32, X11Error> {
    let bytes = bytes
        .get(offset..offset + WORD_BYTES)
        .ok_or(X11Error::Invalid("short RandR word"))?;
    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn short(bytes: &[u8], offset: usize) -> Result<u16, X11Error> {
    let bytes = bytes
        .get(offset..offset + HALFWORD_BYTES)
        .ok_or(X11Error::Invalid("short RandR halfword"))?;
    Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
}

// EDID 1.x: 128-byte blocks; manufacturer is three packed letters and the model comes from
// the first display-name descriptor. Like GDK, block checksums are not enforced.
fn parse_output_edid(bytes: &[u8]) -> Option<(String, Option<String>)> {
    if bytes.len() < EDID_BLOCK_BYTES || bytes[..EDID_HEADER.len()] != EDID_HEADER {
        return None;
    }
    let blocks = usize::from(bytes[EDID_EXTENSIONS_OFFSET]) + 1;
    if blocks * EDID_BLOCK_BYTES != bytes.len() {
        return None;
    }
    let code = u16::from_be_bytes([
        bytes[EDID_MANUFACTURER_OFFSET],
        bytes[EDID_MANUFACTURER_OFFSET + 1],
    ]);
    let letters = [(code >> 10) & 31, (code >> 5) & 31, code & 31];
    if letters.iter().any(|letter| !(1..=26).contains(letter)) {
        return None;
    }
    let manufacturer = letters
        .into_iter()
        .map(|letter| char::from(b'A' + letter as u8 - 1))
        .collect();
    let mut model = None;
    for index in 0..EDID_DESCRIPTOR_COUNT {
        let offset = EDID_DESCRIPTOR_OFFSET + index * EDID_DESCRIPTOR_BYTES;
        let descriptor = &bytes[offset..offset + EDID_DESCRIPTOR_BYTES];
        if descriptor[..3] == [0, 0, 0] && descriptor[3] == EDID_MODEL_TAG && descriptor[4] == 0 {
            let text = descriptor[5..]
                .split(|byte| *byte == b'\n' || *byte == 0)
                .next()?;
            if text
                .iter()
                .all(|byte| byte.is_ascii() && !byte.is_ascii_control())
            {
                let text = std::str::from_utf8(text).ok()?.trim_end();
                if !text.is_empty() {
                    model = Some(text.to_owned());
                }
            }
        }
    }
    Some((manufacturer, model))
}
