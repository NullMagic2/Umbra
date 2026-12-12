//! Module: hex_toolkit.vulkan.presentation
//! Purpose: Own native FIFO presentation, retirement and optional presentation timing.
//! Created: 2026-10-05
//! Architecture: Owns platform windows or direct/headless surfaces, swapchains and three vector
//! slots. GPU stores compensate orientation and surface alpha after sRGB/P3 or matrix/TRC ICC
//! encoding. Independent fences qualify retirement; native timing records do not prove physical
//! scanout.
//! References: docs.vulkan.org swapchain semaphore reuse guide and refpages for VK_KHR_display,
//! VK_EXT_headless_surface, VkSwapchainPresentFenceInfoKHR, VK_EXT_swapchain_colorspace,
//! VkPresentTimeGOOGLE, vkGetPastPresentationTimingGOOGLE.

#![allow(unsafe_code)]

use super::VULKAN_LOADER_NAME;
use crate::color::RgbProfile;
use crate::geometry::PixelDimensions;
use crate::icc::{IccError, IccProfile};
use crate::surface::{MAX_COLOR_CHANNEL, MAX_SURFACE_PIXELS, RgbaPixel};
use crate::vector_render::VectorScene;
use ash::extensions::{
    ext::HeadlessSurface,
    khr::{
        Display, GetSurfaceCapabilities2, Surface, Swapchain, WaylandSurface, Win32Surface,
        XcbSurface, XlibSurface,
    },
};
use ash::{Device, Entry, Instance, vk};
use libloading::Library;
use std::ffi::CStr;
use std::fmt;
use std::sync::{Arc, Mutex};

mod vector;
pub use vector::{
    NATIVE_VECTOR_FRAME_SLOTS, NativeGpuTimestampCapability, NativeGpuTimestampMeasurement,
    NativeVectorFlightState, NativeVectorPresentReport, NativeVectorTicket,
    NativeVectorUploadDiagnostic,
};
pub(super) mod color;
use color::PackedIccOutput;
pub use color::{
    MAX_NATIVE_ICC_CURVE_WORK, MAX_NATIVE_ICC_STORAGE_BYTES, NativeIccCurve, NativeIccOutputInfo,
    NativeIccProfileId,
};

/// Maximum unobserved native presentation identities, including retired generations.
pub const MAX_PENDING_PRESENTATION_TIMINGS: usize = 64;
/// Fixed acquire/graphics/presentation-retirement wait budget per operation.
pub const PRESENTATION_TIMEOUT_NS: u64 = 10_000_000_000;
const DESIRED_SWAPCHAIN_IMAGES: u32 = 3;
const QUEUE_INDEX: u32 = 0;
const IMAGE_LAYER_COUNT: u32 = 1;

/// Native extension-clock deadline; zero is immediate. Nonzero values must use the engine's
/// monotonic epoch (CLOCK_MONOTONIC on Linux/Android); Rust Instant is not interchangeable.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum NativePresentDeadline {
    /// Default FIFO submission without a not-before deadline.
    #[default]
    Immediate,
    /// Absolute native extension-clock nanoseconds; this is not an elapsed duration.
    MonotonicNanoseconds(u64),
}

impl NativePresentDeadline {
    /// Exact native desiredPresentTime, with zero requesting immediate presentation.
    pub const fn nanoseconds(self) -> u64 {
        match self {
            Self::Immediate => 0,
            Self::MonotonicNanoseconds(value) => value,
        }
    }
}

/// Retained optional driver capability, independent of actual timing availability.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PresentationTimingCapability {
    Unavailable,
    /// VK_GOOGLE_display_timing was enabled with both native entry points.
    GoogleDisplayTiming,
}

/// Why an immediate frame carries no native timing identifier.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NativePresentationTimingUntracked {
    Unsupported,
    /// Sixty-four earlier identifiers remain unobserved or undrained.
    PendingLimit,
    IdentityExhausted,
}

/// Exact swapchain-generation identity; native present_id is nonzero and never
/// wraps within its owned generation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NativePresentationTimingId {
    pub generation: u64,
    pub present_id: u32,
    /// Original caller-qualified extension-clock deadline; zero means immediate.
    pub desired_present_time_ns: u64,
}

/// Timing request metadata; tracking does not imply native presentation occurred.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NativePresentationTimingSubmission {
    Untracked(NativePresentationTimingUntracked),
    /// Identifier retained before native work; later outcomes remain independently observed.
    Tracked(NativePresentationTimingId),
}

/// Last known native presentation-call stage, separate from graphics/resource fences.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NativePresentationAttempt {
    /// Identifier reserved; no native presentation call has been entered.
    Preparing,
    /// vkQueuePresentKHR returned success or SUBOPTIMAL, without scanout confirmation.
    Queued { suboptimal: bool },
    /// Failed frame or presentation call; a present_attempted failure can have unknown effects.
    /// The full error goes to the caller; this diagnostic keeps the native result and stage.
    Failed {
        operation: &'static str,
        result: Option<vk::Result>,
        /// The native presentation call was entered, irrespective of its return.
        present_attempted: bool,
    },
}

/// Availability of future timing observations, not resource or display retirement.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NativePresentationTimingLifetime {
    /// The exact swapchain still exists and may later return a timing record.
    Current,
    /// Recreation removed this observation source without a returned timing record.
    SwapchainRetired,
    /// Successful close removed this observation source without a returned record.
    PresenterClosed,
    /// Caller explicitly discarded the missing observation; native work was not cancelled.
    Discarded,
}

/// Owned unobserved identifier and native-effect provenance; missing records may still arrive for
/// Current entries. Absence is never interpreted as refusal, cancellation or nonpresentation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NativePresentationTimingPending {
    pub id: NativePresentationTimingId,
    pub attempt: NativePresentationAttempt,
    pub lifetime: NativePresentationTimingLifetime,
}

/// Native returned presentation-engine clock values. These are driver reports,
/// not independently measured scanout, end-to-end latency or hardware qualification.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NativePresentationTimingRecord {
    pub generation: u64,
    pub present_id: u32,
    pub desired_present_time_ns: u64,
    pub actual_present_time_ns: u64,
    /// Earliest time this image could have been presented.
    pub earliest_present_time_ns: u64,
    /// Native margin available before missing the earliest time.
    pub present_margin_ns: u64,
    /// Known identifier's original request/stage, including unqualified mismatches.
    pub original: Option<NativePresentationTimingPending>,
    /// Exact association requires both original ID and echoed deadline, with a
    /// presentation call actually entered; mismatches never retire its pending ID.
    pub request_match: NativePresentationTimingMatch,
    pub deadline_mismatch: bool,
}

/// Qualification of a returned record against retained submission metadata.
/// Exact is driver echo association, never authentication or scanout validation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NativePresentationTimingMatch {
    /// No original identifier remains retained; zero/foreign/duplicate IDs stay unknown.
    Unknown,
    /// Exact owner-generation ID and desired time, with a presentation call entered.
    Exact,
    /// Known ID echoed a different desired time; original pending state remains.
    ConflictingDeadline,
    /// Known ID was reserved but never passed to the presentation API.
    NotDispatched,
}

/// Native timing retrieval failure; it does not relabel known pixel/resource outcomes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NativePresentationTimingQueryFailure {
    pub operation: &'static str,
    pub result: vk::Result,
}

/// Once-owned native records and missing/retired provenance; Current pending entries stay
/// retained, retired ones transfer once. INCOMPLETE records are returned, never retried.
#[derive(Debug)]
pub struct NativePresentationTimingBatch {
    pub capability: PresentationTimingCapability,
    /// Exact current generation, absent after close or failed swapchain creation.
    pub queried_generation: Option<u64>,
    /// Count-query observation; it does not establish how many records remain later.
    pub available_count: Option<u32>,
    /// Native records returned once by this retrieval.
    pub records: Vec<NativePresentationTimingRecord>,
    /// Pending snapshots plus once-transferred failed/retired observations.
    pub unobserved: Vec<NativePresentationTimingPending>,
    /// Native array retrieval returned INCOMPLETE; further records may be available.
    pub incomplete: bool,
    pub failure: Option<NativePresentationTimingQueryFailure>,
}

/// Once-owned terminal-close outcome, including unsuccessful retirement; metadata moves without a
/// final timing query. Resource state and close error stay separate.
#[derive(Debug)]
pub struct NativePresentationTimingCloseReport {
    pub capability: PresentationTimingCapability,
    pub state: PresentationState,
    pub error: Option<PresentationError>,
    /// All retained identifiers, transferred once; a failed close leaves Current entries Current.
    /// Late records become Unknown because this transfer removes their stored identity.
    pub unobserved: Vec<NativePresentationTimingPending>,
}

impl NativePresentationTimingCloseReport {
    /// True only after successful close released the exact owned native runtime.
    /// This establishes neither scanout nor observation of missing timing records.
    pub fn closed(&self) -> bool {
        self.error.is_none() && self.state == PresentationState::Closed
    }
}

/// Native refresh-cycle observation in the extension clock's nanosecond units.
/// It is not a fixed-rate guarantee, monitor discovery or cadence qualification.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NativePresentationRefreshCycle {
    /// Exact queried swapchain generation.
    pub generation: u64,
    /// Driver-reported refreshDuration, retained even when zero/unusable.
    pub duration_ns: u64,
}

struct PresentationTimings {
    pending: Vec<NativePresentationTimingPending>,
    last_id: u32,
}

impl PresentationTimings {
    fn new() -> Self {
        Self {
            pending: Vec::new(),
            last_id: 0,
        }
    }

    fn validate(
        &self,
        deadline: NativePresentDeadline,
        supported: bool,
    ) -> Result<(), PresentationError> {
        if deadline.nanoseconds() == 0 {
            return Ok(());
        }
        if !supported {
            return Err(PresentationError::Unsupported(
                "native presentation timing extension",
            ));
        }
        if self.pending.len() >= MAX_PENDING_PRESENTATION_TIMINGS {
            return Err(PresentationError::Capacity(
                "unobserved native presentation timings",
            ));
        }
        if self.last_id == u32::MAX {
            return Err(PresentationError::Capacity(
                "native presentation timing identity",
            ));
        }
        Ok(())
    }

    fn reserve(
        &mut self,
        deadline: NativePresentDeadline,
        generation: u64,
        supported: bool,
    ) -> Result<NativePresentationTimingSubmission, PresentationError> {
        self.validate(deadline, supported)?;
        let untracked = if !supported {
            Some(NativePresentationTimingUntracked::Unsupported)
        } else if self.pending.len() >= MAX_PENDING_PRESENTATION_TIMINGS {
            Some(NativePresentationTimingUntracked::PendingLimit)
        } else if self.last_id == u32::MAX {
            Some(NativePresentationTimingUntracked::IdentityExhausted)
        } else {
            None
        };
        if let Some(reason) = untracked {
            return Ok(NativePresentationTimingSubmission::Untracked(reason));
        }
        let present_id = self.last_id + 1;
        let id = NativePresentationTimingId {
            generation,
            present_id,
            desired_present_time_ns: deadline.nanoseconds(),
        };
        self.pending.push(NativePresentationTimingPending {
            id,
            attempt: NativePresentationAttempt::Preparing,
            lifetime: NativePresentationTimingLifetime::Current,
        });
        self.last_id = present_id;
        Ok(NativePresentationTimingSubmission::Tracked(id))
    }

    fn note_present(
        &mut self,
        submission: NativePresentationTimingSubmission,
        result: &Result<bool, vk::Result>,
    ) {
        let NativePresentationTimingSubmission::Tracked(id) = submission else {
            return;
        };
        if let Some(pending) = self.pending.iter_mut().find(|pending| pending.id == id) {
            pending.attempt = match result {
                Ok(suboptimal) => NativePresentationAttempt::Queued {
                    suboptimal: *suboptimal,
                },
                Err(result) => NativePresentationAttempt::Failed {
                    operation: "vkQueuePresentKHR",
                    result: Some(*result),
                    present_attempted: true,
                },
            };
        }
    }

    fn note_failure(
        &mut self,
        submission: NativePresentationTimingSubmission,
        error: &PresentationError,
    ) {
        let NativePresentationTimingSubmission::Tracked(id) = submission else {
            return;
        };
        if let Some(pending) = self.pending.iter_mut().find(|pending| pending.id == id) {
            if pending.attempt != NativePresentationAttempt::Preparing {
                return;
            }
            let (operation, result) = match error {
                PresentationError::Driver { operation, result } => (*operation, Some(*result)),
                _ => ("native frame before presentation", None),
            };
            pending.attempt = NativePresentationAttempt::Failed {
                operation,
                result,
                present_attempted: false,
            };
        }
    }

    fn retire(&mut self, generation: u64, lifetime: NativePresentationTimingLifetime) {
        for pending in &mut self.pending {
            if pending.id.generation == generation
                && pending.lifetime == NativePresentationTimingLifetime::Current
            {
                pending.lifetime = lifetime;
            }
        }
    }
}

fn drain_timing_metadata(
    timings: &mut PresentationTimings,
    batch: &mut NativePresentationTimingBatch,
) {
    let mut index = 0;
    while index < timings.pending.len() {
        let pending = timings.pending[index];
        batch.unobserved.push(pending);
        let never_presented = matches!(
            pending.attempt,
            NativePresentationAttempt::Failed {
                present_attempted: false,
                ..
            }
        );
        if pending.lifetime != NativePresentationTimingLifetime::Current || never_presented {
            timings.pending.remove(index);
        } else {
            index += 1;
        }
    }
}

fn presentation_time(
    submission: NativePresentationTimingSubmission,
) -> Option<vk::PresentTimeGOOGLE> {
    match submission {
        NativePresentationTimingSubmission::Tracked(id) => Some(vk::PresentTimeGOOGLE {
            present_id: id.present_id,
            desired_present_time: id.desired_present_time_ns,
        }),
        NativePresentationTimingSubmission::Untracked(_) => None,
    }
}

fn profile_color_space(profile: Option<RgbProfile>) -> vk::ColorSpaceKHR {
    match profile {
        Some(RgbProfile::Srgb) => vk::ColorSpaceKHR::SRGB_NONLINEAR,
        Some(RgbProfile::DisplayP3) => vk::ColorSpaceKHR::DISPLAY_P3_NONLINEAR_EXT,
        None => vk::ColorSpaceKHR::PASS_THROUGH_EXT,
    }
}

/// Distinct native surface mechanisms; Headless provides no displayed evidence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PresentationSurfaceKind {
    /// VK_KHR_display to an explicitly selected physical display/mode/plane.
    DirectDisplay,
    /// VK_EXT_headless_surface for future qualification, never a native window.
    Headless,
    Wayland,
    Xcb,
    Xlib,
    Win32,
}

/// Orientation for native pre-rotation or display-plane scanout, as distinct layers: windows
/// render their pre-transform, direct-display output compensates its scanout transform inversely.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(u32)]
pub enum PresentationTransform {
    #[default]
    Identity = 0,
    Rotate90 = 1,
    Rotate180 = 2,
    Rotate270 = 3,
    Mirror = 4,
    MirrorRotate90 = 5,
    MirrorRotate180 = 6,
    MirrorRotate270 = 7,
}

impl PresentationTransform {
    fn flags(self) -> vk::SurfaceTransformFlagsKHR {
        match self {
            Self::Identity => vk::SurfaceTransformFlagsKHR::IDENTITY,
            Self::Rotate90 => vk::SurfaceTransformFlagsKHR::ROTATE_90,
            Self::Rotate180 => vk::SurfaceTransformFlagsKHR::ROTATE_180,
            Self::Rotate270 => vk::SurfaceTransformFlagsKHR::ROTATE_270,
            Self::Mirror => vk::SurfaceTransformFlagsKHR::HORIZONTAL_MIRROR,
            Self::MirrorRotate90 => vk::SurfaceTransformFlagsKHR::HORIZONTAL_MIRROR_ROTATE_90,
            Self::MirrorRotate180 => vk::SurfaceTransformFlagsKHR::HORIZONTAL_MIRROR_ROTATE_180,
            Self::MirrorRotate270 => vk::SurfaceTransformFlagsKHR::HORIZONTAL_MIRROR_ROTATE_270,
        }
    }

    fn from_flags(flags: vk::SurfaceTransformFlagsKHR) -> Option<Self> {
        [
            Self::Identity,
            Self::Rotate90,
            Self::Rotate180,
            Self::Rotate270,
            Self::Mirror,
            Self::MirrorRotate90,
            Self::MirrorRotate180,
            Self::MirrorRotate270,
        ]
        .into_iter()
        .find(|transform| transform.flags() == flags)
    }

    fn inverse(self) -> Self {
        match self {
            Self::Rotate90 => Self::Rotate270,
            Self::Rotate270 => Self::Rotate90,
            _ => self,
        }
    }

    fn image_dimensions(
        self,
        scene: PixelDimensions,
    ) -> Result<PixelDimensions, PresentationError> {
        if matches!(
            self,
            Self::Rotate90 | Self::Rotate270 | Self::MirrorRotate90 | Self::MirrorRotate270
        ) {
            PixelDimensions::new(scene.height(), scene.width())
                .map_err(|_| PresentationError::InvalidSelection)
        } else {
            Ok(scene)
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PresentationTransformPolicy {
    #[default]
    Automatic,
    Exact(PresentationTransform),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PresentationAlphaMode {
    #[default]
    Opaque,
    Transparent,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PresentationCompositeAlpha {
    Opaque,
    Straight,
    Premultiplied,
    InheritOpaque,
    InheritStraight,
    InheritPremultiplied,
}

impl PresentationCompositeAlpha {
    fn flags(self) -> vk::CompositeAlphaFlagsKHR {
        match self {
            Self::Opaque => vk::CompositeAlphaFlagsKHR::OPAQUE,
            Self::Straight => vk::CompositeAlphaFlagsKHR::POST_MULTIPLIED,
            Self::Premultiplied => vk::CompositeAlphaFlagsKHR::PRE_MULTIPLIED,
            Self::InheritOpaque | Self::InheritStraight | Self::InheritPremultiplied => {
                vk::CompositeAlphaFlagsKHR::INHERIT
            }
        }
    }

    fn premultiplied(self) -> bool {
        matches!(self, Self::Premultiplied | Self::InheritPremultiplied)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PresentationSurfaceOptions {
    pub alpha: PresentationAlphaMode,
    pub transform: PresentationTransformPolicy,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PresentationInheritedAlpha {
    Opaque,
    Straight,
    Premultiplied,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PresentationPlaneAlpha {
    Opaque,
    Global,
    PerPixel,
    PerPixelPremultiplied,
}

impl PresentationPlaneAlpha {
    fn flags(self) -> vk::DisplayPlaneAlphaFlagsKHR {
        match self {
            Self::Opaque => vk::DisplayPlaneAlphaFlagsKHR::OPAQUE,
            Self::Global => vk::DisplayPlaneAlphaFlagsKHR::GLOBAL,
            Self::PerPixel => vk::DisplayPlaneAlphaFlagsKHR::PER_PIXEL,
            Self::PerPixelPremultiplied => vk::DisplayPlaneAlphaFlagsKHR::PER_PIXEL_PREMULTIPLIED,
        }
    }

    fn inherited(self) -> PresentationInheritedAlpha {
        match self {
            Self::Opaque | Self::Global => PresentationInheritedAlpha::Opaque,
            Self::PerPixel => PresentationInheritedAlpha::Straight,
            Self::PerPixelPremultiplied => PresentationInheritedAlpha::Premultiplied,
        }
    }
}

fn choose_composite_alpha(
    requested: PresentationAlphaMode,
    inherited: Option<PresentationInheritedAlpha>,
    fixed_plane: bool,
    supported: vk::CompositeAlphaFlagsKHR,
) -> Option<PresentationCompositeAlpha> {
    let opaque = requested == PresentationAlphaMode::Opaque;
    if opaque && supported.contains(vk::CompositeAlphaFlagsKHR::OPAQUE) {
        return Some(PresentationCompositeAlpha::Opaque);
    }
    if (opaque || !fixed_plane || inherited == Some(PresentationInheritedAlpha::Straight))
        && supported.contains(vk::CompositeAlphaFlagsKHR::POST_MULTIPLIED)
    {
        return Some(PresentationCompositeAlpha::Straight);
    }
    if (opaque || !fixed_plane || inherited == Some(PresentationInheritedAlpha::Premultiplied))
        && supported.contains(vk::CompositeAlphaFlagsKHR::PRE_MULTIPLIED)
    {
        return Some(PresentationCompositeAlpha::Premultiplied);
    }
    if !supported.contains(vk::CompositeAlphaFlagsKHR::INHERIT) {
        return None;
    }
    match inherited {
        Some(PresentationInheritedAlpha::Opaque) if opaque => {
            Some(PresentationCompositeAlpha::InheritOpaque)
        }
        Some(PresentationInheritedAlpha::Straight) => {
            Some(PresentationCompositeAlpha::InheritStraight)
        }
        Some(PresentationInheritedAlpha::Premultiplied) => {
            Some(PresentationCompositeAlpha::InheritPremultiplied)
        }
        _ => None,
    }
}

/// Actual immutable display-surface parameters. The global alpha float is retained
/// by its exact bits, even when the selected per-pixel/opaque mode ignores it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PresentationDisplayPlane {
    pub plane_index: u32,
    pub stack_index: u32,
    pub transform: PresentationTransform,
    pub alpha: PresentationPlaneAlpha,
    pub image_dimensions: PixelDimensions,
    global_alpha_bits: u32,
}

impl PresentationDisplayPlane {
    pub fn global_alpha(self) -> f32 {
        f32::from_bits(self.global_alpha_bits)
    }
}

#[derive(Clone, Copy)]
enum NativeWindowHandles {
    Wayland {
        display: usize,
        surface: usize,
    },
    Xcb {
        connection: usize,
        window: std::num::NonZeroU32,
    },
    Xlib {
        display: usize,
        window: std::num::NonZeroUsize,
    },
    Win32 {
        instance: usize,
        window: usize,
    },
}

/// Retains caller-owned platform objects until the Vulkan surface is retired; constructors open no
/// window. The lifetime token must own the handles; event-loop/thread constraints are the caller's.
pub struct PresentationNativeWindow {
    handles: NativeWindowHandles,
    _lifetime: Arc<dyn std::any::Any + Send + Sync>,
    inherited_alpha: Option<PresentationInheritedAlpha>,
}

impl PresentationNativeWindow {
    /// Safety: Both pointers name live matching Wayland objects owned by lifetime;
    /// they remain valid and externally synchronized through Vulkan destruction.
    pub unsafe fn wayland(
        display: std::ptr::NonNull<std::ffi::c_void>,
        surface: std::ptr::NonNull<std::ffi::c_void>,
        lifetime: Arc<dyn std::any::Any + Send + Sync>,
    ) -> Self {
        Self {
            handles: NativeWindowHandles::Wayland {
                display: display.as_ptr() as usize,
                surface: surface.as_ptr() as usize,
            },
            _lifetime: lifetime,
            inherited_alpha: None,
        }
    }

    /// Safety: connection is a real live xcb_connection_t, window belongs to it,
    /// and lifetime owns both through all synchronized Vulkan surface operations.
    pub unsafe fn xcb(
        connection: std::ptr::NonNull<std::ffi::c_void>,
        window: std::num::NonZeroU32,
        lifetime: Arc<dyn std::any::Any + Send + Sync>,
    ) -> Self {
        Self {
            handles: NativeWindowHandles::Xcb {
                connection: connection.as_ptr() as usize,
                window,
            },
            _lifetime: lifetime,
            inherited_alpha: None,
        }
    }

    /// Safety: display is a real live Xlib Display pointer, window belongs to it,
    /// and lifetime owns both through all synchronized Vulkan surface operations.
    pub unsafe fn xlib(
        display: std::ptr::NonNull<std::ffi::c_void>,
        window: std::num::NonZeroUsize,
        lifetime: Arc<dyn std::any::Any + Send + Sync>,
    ) -> Self {
        Self {
            handles: NativeWindowHandles::Xlib {
                display: display.as_ptr() as usize,
                window,
            },
            _lifetime: lifetime,
            inherited_alpha: None,
        }
    }

    /// Safety: instance/window are matching live Win32 handles, lifetime owns
    /// their validity, and all Vulkan use honors native thread/window constraints.
    pub unsafe fn win32(
        instance: std::ptr::NonNull<std::ffi::c_void>,
        window: std::ptr::NonNull<std::ffi::c_void>,
        lifetime: Arc<dyn std::any::Any + Send + Sync>,
    ) -> Self {
        Self {
            handles: NativeWindowHandles::Win32 {
                instance: instance.as_ptr() as usize,
                window: window.as_ptr() as usize,
            },
            _lifetime: lifetime,
            inherited_alpha: None,
        }
    }

    /// Safety: the caller has configured this window's alpha mode as declared and preserves it
    /// through all Vulkan presentation use; this declares a setting and mutates nothing.
    pub unsafe fn with_inherited_alpha(mut self, alpha: PresentationInheritedAlpha) -> Self {
        self.inherited_alpha = Some(alpha);
        self
    }

    pub fn surface_kind(&self) -> PresentationSurfaceKind {
        match self.handles {
            NativeWindowHandles::Wayland { .. } => PresentationSurfaceKind::Wayland,
            NativeWindowHandles::Xcb { .. } => PresentationSurfaceKind::Xcb,
            NativeWindowHandles::Xlib { .. } => PresentationSurfaceKind::Xlib,
            NativeWindowHandles::Win32 { .. } => PresentationSurfaceKind::Win32,
        }
    }
}

/// Explicit indexed selection within one retained catalog.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PresentationSelection {
    pub device_index: usize,
    /// Retained display index; zero for window/headless surfaces.
    pub display_index: usize,
    /// Retained display-mode index; zero for window/headless surfaces.
    pub mode_index: usize,
    /// Physical display-plane index; zero for window/headless surfaces.
    pub plane_index: usize,
    /// Upright scene pixels; quarter-turn image extents are exchanged internally.
    /// Direct display requires the selected mode extent.
    pub dimensions: PixelDimensions,
}

/// Catalog device metadata; virtual devices are not proof of physical GPU work.
#[derive(Clone, Debug)]
pub struct PresentationDevice {
    pub index: usize,
    pub name: String,
    /// CPU or named llvmpipe/lavapipe/swiftshader device classification.
    pub software_device: bool,
    pub api_version: u32,
    pub display_count: usize,
    pub plane_count: usize,
}

/// Retained direct-display metadata, without exposing raw native handles.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PresentationDisplay {
    pub index: usize,
    /// Driver physical resolution; this does not select a mode.
    pub physical_pixels: [u32; 2],
    pub mode_count: usize,
}

/// Existing driver mode; the presenter does not synthesize or mutate modes while probing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PresentationMode {
    pub index: usize,
    pub pixels: [u32; 2],
    /// Existing refresh rate in millihertz, without inferred pacing guarantees.
    pub refresh_millihertz: u32,
}

/// Explicit presenter lifecycle; terminal uncertainty refuses additional rendering.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PresentationState {
    Ready,
    /// Existing surface requires explicit swapchain recreation.
    NeedsRecreation,
    /// Surface is lost; caller must create a fresh context/presenter.
    SurfaceLost,
    /// Resource retirement is uncertain; close may retry bounded retirement.
    Quarantined,
    /// All owned native resources have been retired and released.
    Closed,
}

/// Native capability, bounds or driver failure; operations never manufacture display proof.
#[derive(Debug)]
pub enum PresentationError {
    Loader(String),
    Clock(std::io::Error),
    Unsupported(&'static str),
    Capacity(&'static str),
    InvalidSelection,
    VectorShader(super::VulkanError),
    Icc(IccError),
    RecordingWorkerSpawn(std::io::Error),
    /// All native vector slots are pending or retain uncollected ticket results.
    VectorBackpressure,
    ForeignVectorTicket,
    MissingVectorTicket,
    VectorTicketExhausted,
    Driver {
        operation: &'static str,
        result: vk::Result,
    },
    TransferStorageFallbackFailed {
        primary: Box<PresentationError>,
        fallback: Box<PresentationError>,
    },
    State(PresentationState),
}

impl PresentationError {
    fn is_device_lost(&self) -> bool {
        match self {
            Self::Driver {
                result: vk::Result::ERROR_DEVICE_LOST,
                ..
            } => true,
            Self::TransferStorageFallbackFailed { primary, fallback } => {
                primary.is_device_lost() || fallback.is_device_lost()
            }
            _ => false,
        }
    }
}

impl fmt::Display for PresentationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "Vulkan presentation rejected: {self:?}")
    }
}

impl std::error::Error for PresentationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::VectorShader(error) => Some(error),
            Self::Clock(error) => Some(error),
            Self::Icc(error) => Some(error),
            Self::RecordingWorkerSpawn(error) => Some(error),
            Self::TransferStorageFallbackFailed { fallback, .. } => Some(fallback.as_ref()),
            _ => None,
        }
    }
}

fn driver(operation: &'static str, result: vk::Result) -> PresentationError {
    PresentationError::Driver { operation, result }
}

struct CatalogDisplay {
    info: PresentationDisplay,
    handle: vk::DisplayKHR,
    transforms: vk::SurfaceTransformFlagsKHR,
    plane_reorder: bool,
    modes: Vec<vk::DisplayModePropertiesKHR>,
}

struct CatalogDevice {
    physical: vk::PhysicalDevice,
    info: PresentationDevice,
    max_image_side: u32,
    displays: Vec<CatalogDisplay>,
    planes: Vec<vk::DisplayPlanePropertiesKHR>,
}

/// Caller-created immutable native catalog; construction probes the system driver, importing this
/// module does nothing. A direct-display presenter can change physical display configuration.
pub struct VulkanPresentationContext {
    _library: Library,
    entry: Entry,
    instance: Option<Instance>,
    kind: PresentationSurfaceKind,
    extended_color_spaces: bool,
    devices: Vec<CatalogDevice>,
    native_window: Option<PresentationNativeWindow>,
    surface_options: PresentationSurfaceOptions,
}

impl VulkanPresentationContext {
    /// Probe a device catalog and retain loader/instance lifetimes; requests Vulkan 1.1 and
    /// returns Unsupported or a Loader/Driver error. No presenter or display mode is opened.
    pub fn new(kind: PresentationSurfaceKind) -> Result<Self, PresentationError> {
        // SAFETY: External runtime loading is explicit. Library remains owned by
        // this context until its instance and all consumed presenter objects die.
        let library = unsafe { Library::new(VULKAN_LOADER_NAME) }
            .map_err(|error| PresentationError::Loader(error.to_string()))?;
        // SAFETY: Typed Vulkan loader entry point; library outlives Entry/Instance.
        let symbol =
            unsafe { library.get::<vk::PFN_vkGetInstanceProcAddr>(b"vkGetInstanceProcAddr\0") }
                .map_err(|error| PresentationError::Loader(error.to_string()))?;
        let get_instance_proc_addr = *symbol;
        // SAFETY: Vulkan loader function pointer is valid for the retained library.
        let entry = unsafe {
            Entry::from_static_fn(vk::StaticFn {
                get_instance_proc_addr,
            })
        };
        let extensions = enumerate("instance extensions", |count, data| {
            // SAFETY: Helper provides live count/initialized output records.
            unsafe {
                (entry.fp_v1_0().enumerate_instance_extension_properties)(
                    std::ptr::null(),
                    count,
                    data,
                )
            }
        })?;
        let surface_extension = match kind {
            PresentationSurfaceKind::DirectDisplay => Display::name(),
            PresentationSurfaceKind::Headless => HeadlessSurface::name(),
            PresentationSurfaceKind::Wayland => WaylandSurface::name(),
            PresentationSurfaceKind::Xcb => XcbSurface::name(),
            PresentationSurfaceKind::Xlib => XlibSurface::name(),
            PresentationSurfaceKind::Win32 => Win32Surface::name(),
        };
        let required = [
            Surface::name(),
            surface_extension,
            GetSurfaceCapabilities2::name(),
            vk::ExtSurfaceMaintenance1Fn::name(),
        ];
        for name in required {
            if !has_extension(&extensions, name) {
                return Err(PresentationError::Unsupported(
                    "required surface/maintenance instance extension",
                ));
            }
        }
        let extended_color_spaces =
            has_extension(&extensions, vk::ExtSwapchainColorspaceFn::name());
        // sRGB remains usable on stacks without extended color spaces; no display is selected.
        let mut pointers: Vec<_> = required.iter().map(|name| name.as_ptr()).collect();
        if extended_color_spaces {
            pointers.push(vk::ExtSwapchainColorspaceFn::name().as_ptr());
        }
        let app = vk::ApplicationInfo::builder()
            .application_name(c"Hex Toolkit explicit presenter")
            .api_version(vk::API_VERSION_1_1);
        let mut context = Self {
            _library: library,
            entry,
            instance: None,
            kind,
            extended_color_spaces,
            devices: Vec::new(),
            native_window: None,
            surface_options: PresentationSurfaceOptions::default(),
        };
        // SAFETY: Valid retained entry, live application/extension records and explicit API
        // version.
        context.instance = Some(
            unsafe {
                context.entry.create_instance(
                    &vk::InstanceCreateInfo::builder()
                        .application_info(&app)
                        .enabled_extension_names(&pointers),
                    None,
                )
            }
            .map_err(|error| driver("vkCreateInstance", error))?,
        );
        let instance = context.instance();
        let physicals = enumerate("physical devices", |count, data| {
            // SAFETY: Valid instance and helper-owned output handles.
            unsafe {
                (instance.fp_v1_0().enumerate_physical_devices)(instance.handle(), count, data)
            }
        })?;
        let display_api = Display::new(&context.entry, instance);
        for (index, physical) in physicals.into_iter().enumerate() {
            // SAFETY: Physical handle belongs to this context's live instance.
            let properties = unsafe { context.instance().get_physical_device_properties(physical) };
            let name = fixed_name(&properties.device_name);
            let lowercase = name.to_ascii_lowercase();
            let software_device = properties.device_type == vk::PhysicalDeviceType::CPU
                || ["llvmpipe", "lavapipe", "swiftshader"]
                    .iter()
                    .any(|token| lowercase.contains(token));
            let mut displays = Vec::new();
            let mut planes = Vec::new();
            if kind == PresentationSurfaceKind::DirectDisplay {
                let properties = enumerate("display properties", |count, data| {
                    // SAFETY: Retained physical device, enabled display extension and output.
                    unsafe {
                        (display_api.fp().get_physical_device_display_properties_khr)(
                            physical, count, data,
                        )
                    }
                })?;
                planes = enumerate("display planes", |count, data| {
                    // SAFETY: Same retained device and initialized output capacity.
                    unsafe {
                        (display_api
                            .fp()
                            .get_physical_device_display_plane_properties_khr)(
                            physical, count, data,
                        )
                    }
                })?;
                for (display_index, property) in properties.into_iter().enumerate() {
                    let modes = enumerate("display modes", |count, data| {
                        // SAFETY: Display handle was returned by this physical device.
                        unsafe {
                            (display_api.fp().get_display_mode_properties_khr)(
                                physical,
                                property.display,
                                count,
                                data,
                            )
                        }
                    })?;
                    displays.push(CatalogDisplay {
                        info: PresentationDisplay {
                            index: display_index,
                            physical_pixels: [
                                property.physical_resolution.width,
                                property.physical_resolution.height,
                            ],
                            mode_count: modes.len(),
                        },
                        handle: property.display,
                        transforms: property.supported_transforms,
                        plane_reorder: property.plane_reorder_possible == vk::TRUE,
                        modes,
                    });
                }
            }
            context.devices.push(CatalogDevice {
                physical,
                max_image_side: properties.limits.max_image_dimension2_d,
                info: PresentationDevice {
                    index,
                    name,
                    software_device,
                    api_version: properties.api_version,
                    display_count: displays.len(),
                    plane_count: planes.len(),
                },
                displays,
                planes,
            });
        }
        Ok(context)
    }

    pub fn for_window(window: PresentationNativeWindow) -> Result<Self, PresentationError> {
        let mut context = Self::new(window.surface_kind())?;
        context.native_window = Some(window);
        Ok(context)
    }

    pub fn with_surface_options(mut self, options: PresentationSurfaceOptions) -> Self {
        self.surface_options = options;
        self
    }

    pub const fn surface_kind(&self) -> PresentationSurfaceKind {
        self.kind
    }

    pub fn device_count(&self) -> usize {
        self.devices.len()
    }

    pub fn device(&self, index: usize) -> Option<&PresentationDevice> {
        self.devices.get(index).map(|device| &device.info)
    }

    pub fn display(&self, device: usize, index: usize) -> Option<PresentationDisplay> {
        self.devices
            .get(device)?
            .displays
            .get(index)
            .map(|display| display.info)
    }

    pub fn mode(&self, device: usize, display: usize, index: usize) -> Option<PresentationMode> {
        let mode = self
            .devices
            .get(device)?
            .displays
            .get(display)?
            .modes
            .get(index)?;
        Some(PresentationMode {
            index,
            pixels: [
                mode.parameters.visible_region.width,
                mode.parameters.visible_region.height,
            ],
            refresh_millihertz: mode.parameters.refresh_rate,
        })
    }

    /// Consume this catalog to create a native surface/device/swapchain; DirectDisplay selects a
    /// physical display/mode/plane, applied when presenting. Run on a native worker.
    pub fn create(
        self,
        selection: PresentationSelection,
    ) -> Result<VulkanPresenter, PresentationError> {
        self.create_with_profile(selection, RgbProfile::Srgb)
    }

    /// Select encoded sRGB or Display P3 output; P3 needs the extended-color-space extension and a
    /// P3 nonlinear eight-bit surface pair, with no sRGB fallback. Not monitor discovery or HDR.
    pub fn create_with_profile(
        self,
        selection: PresentationSelection,
        output: RgbProfile,
    ) -> Result<VulkanPresenter, PresentationError> {
        if output == RgbProfile::DisplayP3 && !self.extended_color_spaces {
            return Err(PresentationError::Unsupported(
                "Display P3 swapchain color space extension",
            ));
        }
        VulkanPresenter::new(self, selection, Some(output), None)
    }

    /// Select a validated RGB matrix/TRC ICC output on a PASS_THROUGH_EXT eight-bit surface; the
    /// caller ensures suitability (no monitor discovery). Unsupported pairs reject; no CPU path.
    pub fn create_with_icc(
        self,
        selection: PresentationSelection,
        profile: Arc<IccProfile>,
    ) -> Result<VulkanPresenter, PresentationError> {
        if !self.extended_color_spaces {
            return Err(PresentationError::Unsupported(
                "ICC pass-through swapchain color space extension",
            ));
        }
        let output = Arc::new(PackedIccOutput::prepare(&profile)?);
        VulkanPresenter::new(self, selection, None, Some(output))
    }

    fn instance(&self) -> &Instance {
        self.instance
            .as_ref()
            .expect("created presentation instance")
    }
}

impl Drop for VulkanPresentationContext {
    fn drop(&mut self) {
        if let Some(instance) = &self.instance {
            // SAFETY: Presenters consume/retain the whole context and destroy
            // surface/device first. Construction errors never submitted device work.
            unsafe { instance.destroy_instance(None) };
        }
        // Library and native window lifetimes drop after the instance, in field order.
    }
}

fn fixed_name(name: &[std::ffi::c_char; vk::MAX_PHYSICAL_DEVICE_NAME_SIZE]) -> String {
    let bytes = name.map(|byte| byte as u8);
    CStr::from_bytes_until_nul(&bytes)
        .ok()
        .and_then(|text| text.to_str().ok())
        .unwrap_or("invalid UTF-8 device name")
        .to_owned()
}

fn has_extension(properties: &[vk::ExtensionProperties], name: &CStr) -> bool {
    properties.iter().any(|property| {
        let bytes = property.extension_name.map(|byte| byte as u8);
        CStr::from_bytes_until_nul(&bytes).is_ok_and(|candidate| candidate == name)
    })
}

// Standard Vulkan two-call enumeration; the driver writes at most the supplied capacity.
fn enumerate<T: Default + Copy>(
    what: &'static str,
    mut query: impl FnMut(*mut u32, *mut T) -> vk::Result,
) -> Result<Vec<T>, PresentationError> {
    let mut count = 0u32;
    let result = query(&mut count, std::ptr::null_mut());
    if result != vk::Result::SUCCESS {
        return Err(driver(what, result));
    }
    let mut values = vec![T::default(); count as usize];
    if count != 0 {
        let result = query(&mut count, values.as_mut_ptr());
        if result != vk::Result::SUCCESS && result != vk::Result::INCOMPLETE {
            return Err(driver(what, result));
        }
        values.truncate(count as usize);
    }
    Ok(values)
}

/// Successful native clear submission and independently qualified resource retirement.
/// Even a DirectDisplay report does not establish visible scanout or frame timing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PresentReport {
    pub timing_submission: NativePresentationTimingSubmission,
    /// Explicit native mechanism; Headless never means displayed output.
    pub surface_kind: PresentationSurfaceKind,
    pub dimensions: PixelDimensions,
    pub image_dimensions: PixelDimensions,
    pub transform: PresentationTransform,
    pub composite_alpha: PresentationCompositeAlpha,
    pub display_plane: Option<PresentationDisplayPlane>,
    /// Selected eight-bit UNORM/SRGB channel layout; independent of output primaries.
    pub format: vk::Format,
    /// Selected built-in profile; None indicates the explicit ICC output below.
    pub output_profile: Option<RgbProfile>,
    /// Exact validated ICC output metadata, present only for PASS_THROUGH_EXT.
    pub icc_output: Option<NativeIccOutputInfo>,
    /// Exact presentation-engine interpretation requested at swapchain creation.
    /// It is not an independently discovered monitor/ICC/HDR profile.
    pub color_space: vk::ColorSpaceKHR,
    pub image_index: u32,
    /// Acquisition or presentation reported SUBOPTIMAL; recreation is now required.
    pub suboptimal: bool,
    /// Graphics fence completed rendering/copy and image layout transitions.
    pub graphics_completed: bool,
    /// Maintenance fence qualified presentation semaphore/swapchain retirement.
    /// This fence can signal before visible presentation completes.
    pub presentation_resources_retired: bool,
}

/// Exclusive native presenter with one blocking clear/vector slot and three vector ticket slots;
/// driver operations belong on a worker. Drop attempts bounded retirement and, if uncertain, leaks.
pub struct VulkanPresenter {
    owner: Option<PresenterOwner>,
    state: PresentationState,
    closed_timings: PresentationTimings,
    closed_timing_capability: PresentationTimingCapability,
}

impl VulkanPresenter {
    /// Native timing epoch in nanoseconds. This clock query neither dispatches
    /// graphics nor correlates Rust Instant with a compositor clock.
    pub fn monotonic_nanoseconds() -> Result<u64, PresentationError> {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            #[repr(C)]
            struct NativeTimespec {
                seconds: i64,
                nanoseconds: i64,
            }

            unsafe extern "C" {
                fn clock_gettime(
                    clock: std::ffi::c_int,
                    time: *mut NativeTimespec,
                ) -> std::ffi::c_int;
            }

            const CLOCK_MONOTONIC: std::ffi::c_int = 1;
            use crate::frame_pacing::NANOSECONDS_PER_SECOND;
            let mut time = NativeTimespec {
                seconds: 0,
                nanoseconds: 0,
            };
            // SAFETY: Linux x86-64 LP64 timespec matches two signed 64-bit fields;
            // the initialized exclusive record lives across this synchronous call.
            if unsafe { clock_gettime(CLOCK_MONOTONIC, &mut time) } != 0 {
                return Err(PresentationError::Clock(std::io::Error::last_os_error()));
            }
            // The kernel reports nonnegative monotonic seconds and nanoseconds below one second.
            Ok(time.seconds as u64 * NANOSECONDS_PER_SECOND + time.nanoseconds as u64)
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        Err(PresentationError::Unsupported(
            "native presentation monotonic clock on this target",
        ))
    }

    fn new(
        context: VulkanPresentationContext,
        selection: PresentationSelection,
        output: Option<RgbProfile>,
        icc: Option<Arc<PackedIccOutput>>,
    ) -> Result<Self, PresentationError> {
        validate_extent(selection.dimensions)?;
        let mut owner = PresenterOwner::new(context, selection, output, icc)?;
        owner.create_swapchain(selection.dimensions)?;
        Ok(Self {
            owner: Some(owner),
            state: PresentationState::Ready,
            closed_timings: PresentationTimings::new(),
            closed_timing_capability: PresentationTimingCapability::Unavailable,
        })
    }

    pub const fn state(&self) -> PresentationState {
        self.state
    }

    /// Exact selected device metadata, or None after successful close.
    pub fn device(&self) -> Option<&PresentationDevice> {
        let owner = self.owner.as_ref()?;
        owner.context().device(owner.selection.device_index)
    }

    /// Retained explicit surface mechanism, without querying/opening anything.
    /// None means successful close released the complete native owner.
    pub fn surface_kind(&self) -> Option<PresentationSurfaceKind> {
        self.owner.as_ref().map(|owner| owner.context().kind)
    }

    /// Upright scene extent, or None after close/no completed swapchain creation.
    pub fn dimensions(&self) -> Option<PixelDimensions> {
        self.owner.as_ref().and_then(|owner| owner.dimensions)
    }

    pub fn image_dimensions(&self) -> Option<PixelDimensions> {
        self.owner.as_ref().and_then(|owner| owner.image_dimensions)
    }

    pub fn surface_transform(&self) -> Option<PresentationTransform> {
        self.owner
            .as_ref()
            .filter(|owner| owner.dimensions.is_some())
            .map(|owner| owner.transform)
    }

    pub fn composite_alpha(&self) -> Option<PresentationCompositeAlpha> {
        self.owner
            .as_ref()
            .filter(|owner| owner.dimensions.is_some())
            .map(|owner| owner.composite_alpha)
    }

    pub fn display_plane(&self) -> Option<PresentationDisplayPlane> {
        self.owner.as_ref().and_then(|owner| owner.display_plane)
    }

    /// Owned swapchain encoding policy, without native profile discovery; None means explicit ICC
    /// output or successful close (see icc_output). Recreation preserves the policy.
    pub fn output_profile(&self) -> Option<RgbProfile> {
        self.owner.as_ref().and_then(|owner| owner.output_profile)
    }

    /// Retained exact ICC output policy, without monitor profile queries; None means built-in or
    /// close. Raw clears must already use this encoding; vector frames convert on GPU.
    pub fn icc_output(&self) -> Option<NativeIccOutputInfo> {
        self.owner
            .as_ref()
            .and_then(|owner| owner.icc_output.as_ref())
            .map(|output| output.info)
    }

    /// Retained requested presentation color space, without probing the display.
    pub fn color_space(&self) -> Option<vk::ColorSpaceKHR> {
        self.owner
            .as_ref()
            .map(|owner| profile_color_space(owner.output_profile))
    }

    /// Pure retained optional timing capability; after close its historical
    /// value remains available, but no native query source remains.
    pub fn presentation_timing_capability(&self) -> PresentationTimingCapability {
        self.owner
            .as_ref()
            .map_or(self.closed_timing_capability, |owner| {
                owner.timing_capability()
            })
    }

    /// Query the current swapchain's refresh duration on its worker; unsupported, closed or no
    /// swapchain rejects, driver failures keep their result. A zero duration must not divide.
    pub fn refresh_cycle_duration(
        &mut self,
    ) -> Result<NativePresentationRefreshCycle, PresentationError> {
        let owner = self
            .owner
            .as_ref()
            .ok_or(PresentationError::State(self.state))?;
        let api = owner
            .timing_api
            .as_ref()
            .ok_or(PresentationError::Unsupported(
                "native presentation timing extension",
            ))?;
        if owner.swapchain == vk::SwapchainKHR::null() {
            return Err(PresentationError::State(self.state));
        }
        let mut duration = vk::RefreshCycleDurationGOOGLE::default();
        // SAFETY: Enabled optional extension, checked entry point, exact live
        // device/swapchain and initialized output under exclusive presenter access.
        let result = unsafe {
            (api.get_refresh_cycle_duration_google)(
                owner.device().handle(),
                owner.swapchain,
                &mut duration,
            )
        };
        if result != vk::Result::SUCCESS {
            if matches!(
                result,
                vk::Result::ERROR_DEVICE_LOST | vk::Result::ERROR_SURFACE_LOST_KHR
            ) {
                self.state = failure_state(
                    &driver("vkGetRefreshCycleDurationGOOGLE", result),
                    owner.has_pending(),
                );
            }
            return Err(driver("vkGetRefreshCycleDurationGOOGLE", result));
        }
        Ok(NativePresentationRefreshCycle {
            generation: owner.swapchain_generation,
            duration_ns: duration.refresh_duration,
        })
    }

    /// Retrieve presentation-engine records once without waiting; one read can return INCOMPLETE
    /// with valid records. A driver call with no latency guarantee.
    pub fn take_presentation_timings(
        &mut self,
    ) -> Result<NativePresentationTimingBatch, PresentationError> {
        let mut batch = NativePresentationTimingBatch {
            capability: self.presentation_timing_capability(),
            queried_generation: None,
            available_count: None,
            records: Vec::new(),
            unobserved: Vec::new(),
            incomplete: false,
            failure: None,
        };
        if let Some(owner) = self.owner.as_mut() {
            if owner.swapchain != vk::SwapchainKHR::null() {
                batch.queried_generation = Some(owner.swapchain_generation);
                owner.query_timings(&mut batch);
            }
            drain_timing_metadata(&mut owner.timings, &mut batch);
        } else {
            drain_timing_metadata(&mut self.closed_timings, &mut batch);
        }
        if let Some(NativePresentationTimingQueryFailure { operation, result }) = batch.failure {
            if matches!(
                result,
                vk::Result::ERROR_DEVICE_LOST | vk::Result::ERROR_SURFACE_LOST_KHR
            ) {
                self.state = failure_state(
                    &driver(operation, result),
                    self.owner.as_ref().is_some_and(PresenterOwner::has_pending),
                );
            }
        }
        Ok(batch)
    }

    /// Abandon all unobserved timing identities, transferring them once; cancels no native work.
    /// Late native records then stay Unknown rather than aliasing new IDs.
    pub fn discard_pending_presentation_timings(&mut self) -> Vec<NativePresentationTimingPending> {
        let timings = self
            .owner
            .as_mut()
            .map_or(&mut self.closed_timings, |owner| &mut owner.timings);
        let mut pending = std::mem::take(&mut timings.pending);
        for record in &mut pending {
            record.lifetime = NativePresentationTimingLifetime::Discarded;
        }
        pending
    }

    /// Clear an acquired image and queue FIFO presentation; pixels are already encoded in the
    /// output policy. Waits are bounded, driver calls are not (use a worker); no rollback.
    pub fn present_clear(&mut self, pixel: RgbaPixel) -> Result<PresentReport, PresentationError> {
        self.present_clear_at(pixel, NativePresentDeadline::Immediate)
    }

    /// Clear with a not-before deadline in the native extension clock; nonzero deadlines reject
    /// when timing or metadata admission is unavailable. Past deadlines need not delay.
    pub fn present_clear_at(
        &mut self,
        pixel: RgbaPixel,
        deadline: NativePresentDeadline,
    ) -> Result<PresentReport, PresentationError> {
        if self.state != PresentationState::Ready {
            return Err(PresentationError::State(self.state));
        }
        let owner = self.owner.as_mut().expect("ready presenter owner");
        if owner.context().surface_options.alpha == PresentationAlphaMode::Opaque
            && u32::from(pixel.alpha) != MAX_COLOR_CHANNEL
        {
            return Err(PresentationError::Unsupported("opaque surface clear alpha"));
        }
        let timing = owner.timings.reserve(
            deadline,
            owner.swapchain_generation,
            owner.timing_api.is_some(),
        )?;
        match owner.present_frame(FrameContent::Clear(pixel), timing) {
            Ok(report) => {
                if report.suboptimal {
                    self.state = PresentationState::NeedsRecreation;
                }
                Ok(report)
            }
            Err(error) => {
                owner.timings.note_failure(timing, &error);
                self.state = failure_state(&error, owner.has_pending());
                Err(error)
            }
        }
    }

    /// Rebuild a fully retired swapchain on the same surface/device; a direct-display surface keeps
    /// its mode and extent. Surface loss needs a fresh presenter; device loss permits only close.
    pub fn recreate(&mut self, dimensions: PixelDimensions) -> Result<(), PresentationError> {
        if !matches!(
            self.state,
            PresentationState::Ready | PresentationState::NeedsRecreation
        ) {
            return Err(PresentationError::State(self.state));
        }
        validate_extent(dimensions)?;
        let owner = self.owner.as_mut().expect("live presenter owner");
        if owner.context().kind == PresentationSurfaceKind::DirectDisplay
            && dimensions != owner.selection.dimensions
        {
            return Err(PresentationError::InvalidSelection);
        }
        if let Err(error) = owner.retire() {
            self.state = failure_state(&error, owner.has_pending());
            return Err(error);
        }
        owner.destroy_swapchain();
        self.state = PresentationState::NeedsRecreation;
        match owner.create_swapchain(dimensions) {
            Ok(()) => {
                self.state = PresentationState::Ready;
                Ok(())
            }
            Err(error) => {
                self.state = failure_state(&error, owner.has_pending());
                Err(error)
            }
        }
    }

    /// Bounded retirement/release; a timeout retains ownership for retry, and device idle never
    /// replaces a retirement fence. Success releases device, surface, instance, loader in order.
    pub fn close(&mut self) -> Result<(), PresentationError> {
        if let Some(owner) = self.owner.as_mut() {
            if let Err(error) = owner.retire() {
                self.state = PresentationState::Quarantined;
                return Err(error);
            }
            owner.timings.retire(
                owner.swapchain_generation,
                NativePresentationTimingLifetime::PresenterClosed,
            );
            self.closed_timing_capability = owner.timing_capability();
            std::mem::swap(&mut self.closed_timings, &mut owner.timings);
        }
        drop(self.owner.take());
        self.state = PresentationState::Closed;
        Ok(())
    }

    /// Attempt close and transfer all missing timing provenance once, even if retirement fails; no
    /// final query. A failed close keeps its state; late queries report IDs Unknown.
    pub fn close_with_timings(&mut self) -> NativePresentationTimingCloseReport {
        let capability = self.presentation_timing_capability();
        let error = self.close().err();
        let timings = self
            .owner
            .as_mut()
            .map_or(&mut self.closed_timings, |owner| &mut owner.timings);
        let unobserved = std::mem::take(&mut timings.pending);
        NativePresentationTimingCloseReport {
            capability,
            state: self.state,
            error,
            unobserved,
        }
    }
}

impl Drop for VulkanPresenter {
    fn drop(&mut self) {
        // Owner Drop also guards unwinding/uncertain paths; it retains the runtime
        // rather than destroying resources still referenced by native operations.
        let _ = self.close();
    }
}

fn failure_state(error: &PresentationError, pending: bool) -> PresentationState {
    if pending || error.is_device_lost() {
        return PresentationState::Quarantined;
    }
    match error {
        PresentationError::Driver {
            result: vk::Result::ERROR_SURFACE_LOST_KHR,
            ..
        } => PresentationState::SurfaceLost,
        _ => PresentationState::NeedsRecreation,
    }
}

struct PresenterOwner {
    // Option permits retaining the complete instance/loader on uncertain Drop.
    context: Option<VulkanPresentationContext>,
    selection: PresentationSelection,
    surface_api: Surface,
    surface: vk::SurfaceKHR,
    device: Option<Device>,
    swap_api: Option<Swapchain>,
    timing_api: Option<vk::GoogleDisplayTimingFn>,
    timings: PresentationTimings,
    release: Option<vk::PFN_vkReleaseSwapchainImagesEXT>,
    queue_family: u32,
    supports_compute: bool,
    queue: vk::Queue,
    swapchain: vk::SwapchainKHR,
    images: Vec<vk::Image>,
    semaphores: Vec<vk::Semaphore>,
    pool: vk::CommandPool,
    command: vk::CommandBuffer,
    acquire_fence: vk::Fence,
    graphics_fence: vk::Fence,
    present_fence: vk::Fence,
    pending_acquire: bool,
    pending_gpu: bool,
    uncertain_gpu: bool,
    pending_present: bool,
    acquired_index: Option<u32>,
    dimensions: Option<PixelDimensions>,
    image_dimensions: Option<PixelDimensions>,
    transform: PresentationTransform,
    composite_alpha: PresentationCompositeAlpha,
    display_plane: Option<PresentationDisplayPlane>,
    format: vk::Format,
    output_profile: Option<RgbProfile>,
    icc_output: Option<Arc<PackedIccOutput>>,
    swapchain_generation: u64,
    vector: Option<vector::NativeVectorPainter>,
    flights: Option<vector::NativeVectorFlights>,
    vector_shaders: Arc<Mutex<super::vector_compute::VectorShaderCache>>,
}

#[derive(Clone, Copy)]
enum FrameContent<'scene> {
    Clear(RgbaPixel),
    Vector(&'scene VectorScene),
}

impl PresenterOwner {
    fn context(&self) -> &VulkanPresentationContext {
        self.context
            .as_ref()
            .expect("retained presentation context")
    }

    fn device(&self) -> &Device {
        self.device.as_ref().expect("created presentation device")
    }

    fn swap_api(&self) -> &Swapchain {
        self.swap_api.as_ref().expect("loaded swapchain API")
    }

    fn timing_capability(&self) -> PresentationTimingCapability {
        if self.timing_api.is_some() {
            PresentationTimingCapability::GoogleDisplayTiming
        } else {
            PresentationTimingCapability::Unavailable
        }
    }

    fn query_timings(&mut self, batch: &mut NativePresentationTimingBatch) {
        let Some(api) = self.timing_api.as_ref() else {
            return;
        };
        let device = self.device().handle();
        let mut count = 0;
        // SAFETY: Enabled verified extension, exact live device/swapchain, and
        // valid count output. Null data requests count only, never allocates via ash.
        let result = unsafe {
            (api.get_past_presentation_timing_google)(
                device,
                self.swapchain,
                &mut count,
                std::ptr::null_mut(),
            )
        };
        let failure = |operation| NativePresentationTimingQueryFailure { operation, result };
        if result != vk::Result::SUCCESS && result != vk::Result::INCOMPLETE {
            batch.failure = Some(failure("vkGetPastPresentationTimingGOOGLE(count)"));
            return;
        }
        batch.available_count = Some(count);
        if count == 0 {
            batch.incomplete = result == vk::Result::INCOMPLETE;
            return;
        }
        let mut records = vec![vk::PastPresentationTimingGOOGLE::default(); count as usize];
        // SAFETY: initialized array holds the advertised count; exclusive swapchain access and one
        // read preserve once-returned records. No timing acts as a lifetime fence.
        let result = unsafe {
            (api.get_past_presentation_timing_google)(
                device,
                self.swapchain,
                &mut count,
                records.as_mut_ptr(),
            )
        };
        if result != vk::Result::SUCCESS && result != vk::Result::INCOMPLETE {
            batch.failure = Some(NativePresentationTimingQueryFailure {
                operation: "vkGetPastPresentationTimingGOOGLE(records)",
                result,
            });
            return;
        }
        records.truncate(count as usize);
        batch.incomplete = result == vk::Result::INCOMPLETE;
        for record in &records {
            let index = self.timings.pending.iter().position(|pending| {
                pending.id.generation == self.swapchain_generation
                    && pending.id.present_id == record.present_id
            });
            let original = index.map(|index| self.timings.pending[index]);
            let deadline_mismatch = original.is_some_and(|pending| {
                pending.id.desired_present_time_ns != record.desired_present_time
            });
            let request_match = match original {
                None => NativePresentationTimingMatch::Unknown,
                Some(_) if deadline_mismatch => NativePresentationTimingMatch::ConflictingDeadline,
                Some(pending)
                    if matches!(
                        pending.attempt,
                        NativePresentationAttempt::Preparing
                            | NativePresentationAttempt::Failed {
                                present_attempted: false,
                                ..
                            }
                    ) =>
                {
                    NativePresentationTimingMatch::NotDispatched
                }
                Some(_) => NativePresentationTimingMatch::Exact,
            };
            if request_match == NativePresentationTimingMatch::Exact {
                self.timings
                    .pending
                    .remove(index.expect("known exact timing ID"));
            }
            batch.records.push(NativePresentationTimingRecord {
                generation: self.swapchain_generation,
                present_id: record.present_id,
                desired_present_time_ns: record.desired_present_time,
                actual_present_time_ns: record.actual_present_time,
                earliest_present_time_ns: record.earliest_present_time,
                present_margin_ns: record.present_margin,
                original,
                request_match,
                deadline_mismatch,
            });
        }
    }

    fn has_pending(&self) -> bool {
        self.pending_acquire
            || self.pending_gpu
            || self.uncertain_gpu
            || self.pending_present
            || self.acquired_index.is_some()
            || self
                .flights
                .as_ref()
                .is_some_and(vector::NativeVectorFlights::has_pending)
    }

    fn new(
        context: VulkanPresentationContext,
        selection: PresentationSelection,
        output_profile: Option<RgbProfile>,
        icc_output: Option<Arc<PackedIccOutput>>,
    ) -> Result<Self, PresentationError> {
        if output_profile.is_some() == icc_output.is_some() {
            return Err(PresentationError::InvalidSelection);
        }
        let selected = context
            .devices
            .get(selection.device_index)
            .ok_or(PresentationError::InvalidSelection)?;
        if selected.info.api_version < vk::API_VERSION_1_1 {
            return Err(PresentationError::Unsupported("Vulkan 1.1 physical device"));
        }
        if selection.dimensions.width() > selected.max_image_side
            || selection.dimensions.height() > selected.max_image_side
        {
            return Err(PresentationError::Unsupported(
                "physical device maxImageDimension2D",
            ));
        }
        if context.kind != PresentationSurfaceKind::DirectDisplay
            && (selection.display_index != 0
                || selection.mode_index != 0
                || selection.plane_index != 0)
        {
            return Err(PresentationError::InvalidSelection);
        }
        let surface_api = Surface::new(&context.entry, context.instance());
        let mut owner = Self {
            context: Some(context),
            selection,
            surface_api,
            surface: vk::SurfaceKHR::null(),
            device: None,
            swap_api: None,
            timing_api: None,
            timings: PresentationTimings::new(),
            release: None,
            queue_family: 0,
            supports_compute: false,
            queue: vk::Queue::null(),
            swapchain: vk::SwapchainKHR::null(),
            images: Vec::new(),
            semaphores: Vec::new(),
            pool: vk::CommandPool::null(),
            command: vk::CommandBuffer::null(),
            acquire_fence: vk::Fence::null(),
            graphics_fence: vk::Fence::null(),
            present_fence: vk::Fence::null(),
            pending_acquire: false,
            pending_gpu: false,
            uncertain_gpu: false,
            pending_present: false,
            acquired_index: None,
            dimensions: None,
            image_dimensions: None,
            transform: PresentationTransform::Identity,
            composite_alpha: PresentationCompositeAlpha::Opaque,
            display_plane: None,
            format: vk::Format::UNDEFINED,
            output_profile,
            icc_output,
            swapchain_generation: 0,
            vector: None,
            flights: None,
            vector_shaders: Arc::new(Mutex::new(
                super::vector_compute::VectorShaderCache::default(),
            )),
        };
        owner.surface = owner.create_surface()?;
        owner.create_device()?;
        owner.create_frame_resources()?;
        Ok(owner)
    }

    fn create_surface(&mut self) -> Result<vk::SurfaceKHR, PresentationError> {
        let context = self.context();
        if context.kind == PresentationSurfaceKind::Headless {
            let api = HeadlessSurface::new(&context.entry, context.instance());
            // SAFETY: Enabled explicit headless extension and live context. No
            // native window pointer or borrowed external platform object is passed.
            return unsafe {
                api.create_headless_surface(&vk::HeadlessSurfaceCreateInfoEXT::default(), None)
            }
            .map_err(|error| driver("vkCreateHeadlessSurfaceEXT", error));
        }
        if let Some(window) = &context.native_window {
            if window.surface_kind() != context.kind {
                return Err(PresentationError::InvalidSelection);
            }
            if let NativeWindowHandles::Xlib { window, .. } = window.handles {
                if vk::Window::try_from(window.get()).is_err() {
                    return Err(PresentationError::InvalidSelection);
                }
            }
            // SAFETY: the unsafe native-window constructor establishes live platform types,
            // external synchronization and owner lifetime; only the matching extension uses them.
            return unsafe {
                match window.handles {
                    NativeWindowHandles::Wayland { display, surface } => {
                        WaylandSurface::new(&context.entry, context.instance())
                            .create_wayland_surface(
                                &vk::WaylandSurfaceCreateInfoKHR::builder()
                                    .display(display as *mut vk::wl_display)
                                    .surface(surface as *mut vk::wl_surface),
                                None,
                            )
                    }
                    NativeWindowHandles::Xcb { connection, window } => {
                        XcbSurface::new(&context.entry, context.instance()).create_xcb_surface(
                            &vk::XcbSurfaceCreateInfoKHR::builder()
                                .connection(connection as *mut vk::xcb_connection_t)
                                .window(window.get()),
                            None,
                        )
                    }
                    NativeWindowHandles::Xlib { display, window } => {
                        XlibSurface::new(&context.entry, context.instance()).create_xlib_surface(
                            &vk::XlibSurfaceCreateInfoKHR::builder()
                                .dpy(display as *mut vk::Display)
                                .window(window.get() as vk::Window),
                            None,
                        )
                    }
                    NativeWindowHandles::Win32 { instance, window } => {
                        Win32Surface::new(&context.entry, context.instance()).create_win32_surface(
                            &vk::Win32SurfaceCreateInfoKHR::builder()
                                .hinstance(instance as vk::HINSTANCE)
                                .hwnd(window as vk::HWND),
                            None,
                        )
                    }
                }
            }
            .map_err(|error| driver("vkCreateNativeWindowSurfaceKHR", error));
        }
        if context.kind != PresentationSurfaceKind::DirectDisplay {
            return Err(PresentationError::Unsupported(
                "retained native window handles required",
            ));
        }
        let device = &context.devices[self.selection.device_index];
        let display = device
            .displays
            .get(self.selection.display_index)
            .ok_or(PresentationError::InvalidSelection)?;
        let mode = display
            .modes
            .get(self.selection.mode_index)
            .ok_or(PresentationError::InvalidSelection)?;
        let plane = device
            .planes
            .get(self.selection.plane_index)
            .ok_or(PresentationError::InvalidSelection)?;
        let upright_extent = extent(self.selection.dimensions);
        if mode.parameters.visible_region != upright_extent {
            return Err(PresentationError::InvalidSelection);
        }
        if display.plane_reorder && plane.current_stack_index as usize >= device.planes.len() {
            return Err(PresentationError::Capacity(
                "driver display plane stack index",
            ));
        }
        let transform_choices: &[PresentationTransform] = match &context.surface_options.transform {
            PresentationTransformPolicy::Exact(transform) => std::slice::from_ref(transform),
            PresentationTransformPolicy::Automatic => &[
                PresentationTransform::Identity,
                PresentationTransform::Rotate90,
                PresentationTransform::Rotate180,
                PresentationTransform::Rotate270,
                PresentationTransform::Mirror,
                PresentationTransform::MirrorRotate90,
                PresentationTransform::MirrorRotate180,
                PresentationTransform::MirrorRotate270,
            ],
        };
        let api = Display::new(&context.entry, context.instance());
        let supported = enumerate("plane supported displays", |count, data| {
            // SAFETY: Same retained physical device, in-range plane and initialized output.
            unsafe {
                (api.fp().get_display_plane_supported_displays_khr)(
                    device.physical,
                    self.selection.plane_index as u32,
                    count,
                    data,
                )
            }
        })?;
        if !supported.contains(&display.handle) {
            return Err(PresentationError::Unsupported(
                "selected plane/display pairing",
            ));
        }
        // SAFETY: Existing mode/plane belong to the retained selected physical device.
        let caps = unsafe {
            api.get_display_plane_capabilities(
                device.physical,
                mode.display_mode,
                self.selection.plane_index as u32,
            )
        }
        .map_err(|error| driver("vkGetDisplayPlaneCapabilitiesKHR", error))?;
        let alpha_choices: &[PresentationPlaneAlpha] = match context.surface_options.alpha {
            PresentationAlphaMode::Opaque => &[
                PresentationPlaneAlpha::Opaque,
                PresentationPlaneAlpha::Global,
                PresentationPlaneAlpha::PerPixel,
                PresentationPlaneAlpha::PerPixelPremultiplied,
            ],
            PresentationAlphaMode::Transparent => &[
                PresentationPlaneAlpha::PerPixel,
                PresentationPlaneAlpha::PerPixelPremultiplied,
            ],
        };
        if !includes_origin(caps.min_src_position, caps.max_src_position)
            || !includes_origin(caps.min_dst_position, caps.max_dst_position)
            || !includes_extent(upright_extent, caps.min_dst_extent, caps.max_dst_extent)
        {
            return Err(PresentationError::Unsupported(
                "oriented unscaled origin display plane",
            ));
        }
        // Native alpha and swapchain alpha are separate constraints; probe only this fixed list.
        // Incompatible temporary surfaces are destroyed before the next mode.
        for transform in transform_choices
            .iter()
            .copied()
            .filter(|transform| display.transforms.contains(transform.flags()))
        {
            let image_dimensions = transform.image_dimensions(self.selection.dimensions)?;
            let image_extent = extent(image_dimensions);
            if !includes_extent(image_extent, caps.min_src_extent, caps.max_src_extent) {
                continue;
            }
            for alpha in alpha_choices
                .iter()
                .copied()
                .filter(|alpha| caps.supported_alpha.contains(alpha.flags()))
            {
                let plane_info = PresentationDisplayPlane {
                    plane_index: self.selection.plane_index as u32,
                    stack_index: plane.current_stack_index,
                    transform,
                    alpha,
                    image_dimensions,
                    global_alpha_bits: 1.0_f32.to_bits(),
                };
                let create = vk::DisplaySurfaceCreateInfoKHR::builder()
                    .display_mode(mode.display_mode)
                    .plane_index(plane_info.plane_index)
                    .plane_stack_index(plane_info.stack_index)
                    .transform(transform.flags())
                    .global_alpha(plane_info.global_alpha())
                    .alpha_mode(alpha.flags())
                    .image_extent(image_extent);
                // SAFETY: Exact retained mode/plane, advertised alpha/transform and
                // independently checked source/destination extents. No GPU work exists.
                let surface = unsafe { api.create_display_plane_surface(&create, None) }
                    .map_err(|error| driver("vkCreateDisplayPlaneSurfaceKHR", error))?;
                // SAFETY: Fresh owned surface and physical device share the retained
                // instance. The query initializes its complete returned value.
                let observed = unsafe {
                    self.surface_api
                        .get_physical_device_surface_capabilities(device.physical, surface)
                };
                match observed {
                    Ok(surface_caps)
                        if PresentationTransform::from_flags(surface_caps.current_transform)
                            .is_some_and(|current| {
                                surface_caps.supported_transforms.contains(current.flags())
                            })
                            && includes_extent(
                                image_extent,
                                surface_caps.min_image_extent,
                                surface_caps.max_image_extent,
                            )
                            && (surface_caps.current_extent.width == u32::MAX
                                || surface_caps.current_extent == image_extent)
                            && choose_composite_alpha(
                                context.surface_options.alpha,
                                Some(alpha.inherited()),
                                true,
                                surface_caps.supported_composite_alpha,
                            )
                            .is_some() =>
                    {
                        self.display_plane = Some(plane_info);
                        return Ok(surface);
                    }
                    result => {
                        // SAFETY: This temporary surface has no device/swapchain or
                        // presentation references. The instance remains live throughout.
                        unsafe { self.surface_api.destroy_surface(surface, None) };
                        if let Err(error) = result {
                            return Err(driver(
                                "vkGetPhysicalDeviceSurfaceCapabilitiesKHR(display alpha)",
                                error,
                            ));
                        }
                    }
                }
            }
        }
        Err(PresentationError::Unsupported(
            "joint display-plane/swapchain alpha and orientation",
        ))
    }

    fn create_device(&mut self) -> Result<(), PresentationError> {
        let physical = self.context().devices[self.selection.device_index].physical;
        // SAFETY: Retained physical device belonging to the live context instance.
        let queues = unsafe {
            self.context()
                .instance()
                .get_physical_device_queue_family_properties(physical)
        };
        let mut family = None;
        for (index, queue) in queues.iter().enumerate() {
            if queue.queue_count == 0 || !queue.queue_flags.contains(vk::QueueFlags::GRAPHICS) {
                continue;
            }
            // SAFETY: Valid physical device, in-range family and this owner's surface.
            let supported = unsafe {
                self.surface_api.get_physical_device_surface_support(
                    physical,
                    index as u32,
                    self.surface,
                )
            }
            .map_err(|error| driver("vkGetPhysicalDeviceSurfaceSupportKHR", error))?;
            if supported {
                // Prefer compute on the same queue while preserving clear-only
                // graphics/present devices when no such family is available.
                if family.is_none() {
                    family = Some(index as u32);
                }
                if queue.queue_flags.contains(vk::QueueFlags::COMPUTE) {
                    family = Some(index as u32);
                    break;
                }
            }
        }
        let family = family.ok_or(PresentationError::Unsupported(
            "same graphics/presentation queue family",
        ))?;
        // SAFETY: Same retained physical device belonging to the live context instance.
        let extensions = unsafe {
            self.context()
                .instance()
                .enumerate_device_extension_properties(physical)
        }
        .map_err(|error| driver("device extensions", error))?;
        let required = [Swapchain::name(), vk::ExtSwapchainMaintenance1Fn::name()];
        for name in required {
            if !has_extension(&extensions, name) {
                return Err(PresentationError::Unsupported(
                    "swapchain maintenance retirement extension",
                ));
            }
        }
        let mut maintenance = vk::PhysicalDeviceSwapchainMaintenance1FeaturesEXT::default();
        let mut features = vk::PhysicalDeviceFeatures2::builder()
            .push_next(&mut maintenance)
            .build();
        // SAFETY: Vulkan 1.1 physical device and live initialized feature chain.
        unsafe {
            self.context()
                .instance()
                .get_physical_device_features2(physical, &mut features)
        };
        if maintenance.swapchain_maintenance1 != vk::TRUE {
            return Err(PresentationError::Unsupported(
                "swapchainMaintenance1 feature",
            ));
        }
        let priorities = [1.0];
        let queue_info = [vk::DeviceQueueCreateInfo::builder()
            .queue_family_index(family)
            .queue_priorities(&priorities)
            .build()];
        let enable_timing = has_extension(&extensions, vk::GoogleDisplayTimingFn::name());
        let mut pointers: Vec<_> = required.iter().map(|name| name.as_ptr()).collect();
        if enable_timing {
            pointers.push(vk::GoogleDisplayTimingFn::name().as_ptr());
        }
        let mut enabled = vk::PhysicalDeviceSwapchainMaintenance1FeaturesEXT::builder()
            .swapchain_maintenance1(true)
            .build();
        let create = vk::DeviceCreateInfo::builder()
            .queue_create_infos(&queue_info)
            .enabled_extension_names(&pointers)
            .push_next(&mut enabled);
        // SAFETY: Verified supported extension/feature, valid family and live records.
        self.device = Some(
            unsafe {
                self.context()
                    .instance()
                    .create_device(physical, &create, None)
            }
            .map_err(|error| driver("vkCreateDevice", error))?,
        );
        self.queue_family = family;
        self.supports_compute = queues[family as usize]
            .queue_flags
            .contains(vk::QueueFlags::COMPUTE);
        // SAFETY: Device was created with one queue in this family and queue index zero.
        self.queue = unsafe { self.device().get_device_queue(family, QUEUE_INDEX) };
        self.swap_api = Some(Swapchain::new(self.context().instance(), self.device()));
        if enable_timing {
            let instance = self.context().instance();
            let device = self.device().handle();
            // SAFETY: Optional extension was enabled on this exact retained device.
            // Verify both entry points before using ash's generated dispatch table.
            let available = unsafe {
                instance
                    .get_device_proc_addr(device, c"vkGetRefreshCycleDurationGOOGLE".as_ptr())
                    .is_some()
                    && instance
                        .get_device_proc_addr(device, c"vkGetPastPresentationTimingGOOGLE".as_ptr())
                        .is_some()
            };
            if available {
                self.timing_api = Some(vk::GoogleDisplayTimingFn::load(|name| {
                    // SAFETY: Names belong to the verified enabled extension and
                    // instance/device lifetime is retained until presenter teardown.
                    unsafe { instance.get_device_proc_addr(device, name.as_ptr()) }
                        .map_or(std::ptr::null(), |function| {
                            function as *const std::ffi::c_void
                        })
                }));
            }
        }
        // SAFETY: Enabled device extension and retained device/instance runtime.
        let release = unsafe {
            self.context().instance().get_device_proc_addr(
                self.device().handle(),
                c"vkReleaseSwapchainImagesEXT".as_ptr(),
            )
        }
        .ok_or(PresentationError::Unsupported(
            "vkReleaseSwapchainImagesEXT entry point",
        ))?;
        // SAFETY: This exact Vulkan extension command has the declared typed ABI.
        self.release = Some(unsafe {
            std::mem::transmute::<unsafe extern "system" fn(), vk::PFN_vkReleaseSwapchainImagesEXT>(
                release,
            )
        });
        Ok(())
    }

    fn create_frame_resources(&mut self) -> Result<(), PresentationError> {
        let create = vk::CommandPoolCreateInfo::builder()
            .queue_family_index(self.queue_family)
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
        // SAFETY: Live exclusive device, in-range family; no pending work yet.
        self.pool = unsafe { self.device().create_command_pool(&create, None) }
            .map_err(|error| driver("vkCreateCommandPool", error))?;
        let allocate = vk::CommandBufferAllocateInfo::builder()
            .command_pool(self.pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        // SAFETY: Live exclusive device and pool; one primary buffer for the blocking path.
        self.command = unsafe { self.device().allocate_command_buffers(&allocate) }
            .map_err(|error| driver("vkAllocateCommandBuffers", error))?[0];
        // SAFETY: Live exclusive device; fences start unsignaled and no work uses them.
        self.acquire_fence = unsafe {
            self.device()
                .create_fence(&vk::FenceCreateInfo::default(), None)
        }
        .map_err(|error| driver("vkCreateFence(acquire)", error))?;
        // SAFETY: Same device and no pending fence references during construction.
        self.graphics_fence = unsafe {
            self.device()
                .create_fence(&vk::FenceCreateInfo::default(), None)
        }
        .map_err(|error| driver("vkCreateFence(graphics)", error))?;
        // SAFETY: Distinct unsignaled maintenance presentation-retirement fence.
        self.present_fence = unsafe {
            self.device()
                .create_fence(&vk::FenceCreateInfo::default(), None)
        }
        .map_err(|error| driver("vkCreateFence(presentation)", error))?;
        Ok(())
    }

    fn create_swapchain(&mut self, dimensions: PixelDimensions) -> Result<(), PresentationError> {
        validate_extent(dimensions)?;
        let generation = self.swapchain_generation + 1;
        let selected = &self.context().devices[self.selection.device_index];
        if dimensions.width() > selected.max_image_side
            || dimensions.height() > selected.max_image_side
        {
            return Err(PresentationError::Unsupported(
                "physical device maxImageDimension2D",
            ));
        }
        let physical = selected.physical;
        // SAFETY: Selected retained physical device and live owner surface.
        let caps = unsafe {
            self.surface_api
                .get_physical_device_surface_capabilities(physical, self.surface)
        }
        .map_err(|error| driver("vkGetPhysicalDeviceSurfaceCapabilitiesKHR", error))?;
        // Direct display has its own scanout transform; use the surface's current pre-transform
        // to avoid a second WSI rotation. The shader compensates the display plane separately.
        let current = PresentationTransform::from_flags(caps.current_transform)
            .filter(|current| caps.supported_transforms.contains(current.flags()));
        let transform = if self.display_plane.is_some() {
            current.ok_or(PresentationError::Unsupported(
                "concrete direct-surface pre-transform",
            ))?
        } else {
            match self.context().surface_options.transform {
                PresentationTransformPolicy::Exact(transform)
                    if caps.supported_transforms.contains(transform.flags()) =>
                {
                    transform
                }
                PresentationTransformPolicy::Exact(_) => {
                    return Err(PresentationError::Unsupported(
                        "requested surface orientation",
                    ));
                }
                PresentationTransformPolicy::Automatic => current
                    .or_else(|| {
                        caps.supported_transforms
                            .contains(vk::SurfaceTransformFlagsKHR::IDENTITY)
                            .then_some(PresentationTransform::Identity)
                    })
                    .ok_or(PresentationError::Unsupported(
                        "concrete current surface orientation",
                    ))?,
            }
        };
        let image_dimensions = match self.display_plane {
            Some(plane) => plane.image_dimensions,
            None => transform.image_dimensions(dimensions)?,
        };
        let target = extent(image_dimensions);
        if !includes_extent(target, caps.min_image_extent, caps.max_image_extent)
            || (caps.current_extent.width != u32::MAX && caps.current_extent != target)
        {
            return Err(PresentationError::Unsupported(
                "oriented requested surface extent",
            ));
        }
        let inherited = if let Some(plane) = self.display_plane {
            Some(plane.alpha.inherited())
        } else {
            self.context()
                .native_window
                .as_ref()
                .and_then(|window| window.inherited_alpha)
        };
        let composite_alpha = choose_composite_alpha(
            self.context().surface_options.alpha,
            inherited,
            self.display_plane.is_some(),
            caps.supported_composite_alpha,
        )
        .ok_or(PresentationError::Unsupported(
            "matching surface/plane alpha interpretation",
        ))?;
        if !caps
            .supported_usage_flags
            .contains(vk::ImageUsageFlags::TRANSFER_DST)
            || caps.max_image_array_layers < IMAGE_LAYER_COUNT
        {
            return Err(PresentationError::Unsupported(
                "transfer-destination surface",
            ));
        }
        // SAFETY: Same retained selected physical device and live owner surface.
        let formats = unsafe {
            self.surface_api
                .get_physical_device_surface_formats(physical, self.surface)
        }
        .map_err(|error| driver("surface formats", error))?;
        // SAFETY: Same retained selected physical device and live owner surface.
        let modes = unsafe {
            self.surface_api
                .get_physical_device_surface_present_modes(physical, self.surface)
        }
        .map_err(|error| driver("present modes", error))?;
        if !modes.contains(&vk::PresentModeKHR::FIFO) {
            return Err(PresentationError::Unsupported("FIFO present mode"));
        }
        let color_space = profile_color_space(self.output_profile);
        let mut selected_format = None;
        for wanted in [
            vk::Format::R8G8B8A8_UNORM,
            vk::Format::B8G8R8A8_UNORM,
            vk::Format::R8G8B8A8_SRGB,
            vk::Format::B8G8R8A8_SRGB,
        ] {
            let supported = formats.iter().any(|format: &vk::SurfaceFormatKHR| {
                format.color_space == color_space
                    && (format.format == wanted
                        || (formats.len() == 1 && format.format == vk::Format::UNDEFINED))
            });
            if !supported {
                continue;
            }
            // SAFETY: Retained physical device and valid named format.
            let properties = unsafe {
                self.context()
                    .instance()
                    .get_physical_device_format_properties(physical, wanted)
            };
            if properties
                .optimal_tiling_features
                .contains(vk::FormatFeatureFlags::TRANSFER_DST)
            {
                selected_format = Some(wanted);
                break;
            }
        }
        let format = selected_format.ok_or(PresentationError::Unsupported(
            "requested profile RGBA/BGRA eight-bit surface pair",
        ))?;
        let mut count = caps.min_image_count.max(DESIRED_SWAPCHAIN_IMAGES);
        if caps.max_image_count != 0 {
            count = count.min(caps.max_image_count);
        }
        if count == 0 || count < caps.min_image_count {
            return Err(PresentationError::Capacity("swapchain images"));
        }
        let create = vk::SwapchainCreateInfoKHR::builder()
            .surface(self.surface)
            .min_image_count(count)
            .image_format(format)
            .image_color_space(color_space)
            .image_extent(target)
            .image_array_layers(IMAGE_LAYER_COUNT)
            .image_usage(vk::ImageUsageFlags::TRANSFER_DST)
            .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
            .pre_transform(transform.flags())
            .composite_alpha(composite_alpha.flags())
            .present_mode(vk::PresentModeKHR::FIFO)
            .clipped(true);
        // SAFETY: Capability-checked exact extent/format/usage and exclusive device.
        // No old swapchain is supplied: previous resources were completely retired.
        self.swapchain = unsafe { self.swap_api().create_swapchain(&create, None) }
            .map_err(|error| driver("vkCreateSwapchainKHR", error))?;
        self.swapchain_generation = generation;
        self.timings.last_id = 0;
        // SAFETY: Newly owned swapchain on this exclusive device.
        let images = unsafe { self.swap_api().get_swapchain_images(self.swapchain) }
            .map_err(|error| driver("swapchain image handles", error))?;
        if images.is_empty() {
            return Err(PresentationError::Unsupported("nonempty swapchain images"));
        }
        self.images = images;
        for _ in 0..self.images.len() {
            // SAFETY: Exclusive device, fresh binary semaphore and no pending frame.
            let semaphore = unsafe {
                self.device()
                    .create_semaphore(&vk::SemaphoreCreateInfo::default(), None)
            }
            .map_err(|error| driver("vkCreateSemaphore(present)", error))?;
            self.semaphores.push(semaphore);
        }
        self.dimensions = Some(dimensions);
        self.image_dimensions = Some(image_dimensions);
        self.transform = transform;
        self.composite_alpha = composite_alpha;
        self.format = format;
        Ok(())
    }

    fn present_frame(
        &mut self,
        content: FrameContent<'_>,
        timing: NativePresentationTimingSubmission,
    ) -> Result<PresentReport, PresentationError> {
        // Blocking legacy operations share image semaphores with the ticket path; qualify earlier
        // ticket submissions first. Completed ticket results remain leased and collectable.
        self.retire_flights()?;
        // Ready public state means the previous frame was independently retired, so resetting these
        // fences never races earlier work. SAFETY: valid owned fences, exclusive device access.
        unsafe {
            self.device().reset_fences(&[
                self.acquire_fence,
                self.graphics_fence,
                self.present_fence,
            ])
        }
        .map_err(|error| driver("vkResetFences", error))?;
        // SAFETY: Live non-retired swapchain, distinct unsignaled acquire fence,
        // finite timeout and exclusive host access. No acquire semaphore is used.
        let (index, acquire_suboptimal) = unsafe {
            self.swap_api().acquire_next_image(
                self.swapchain,
                PRESENTATION_TIMEOUT_NS,
                vk::Semaphore::null(),
                self.acquire_fence,
            )
        }
        .map_err(|error| driver("vkAcquireNextImageKHR", error))?;
        self.pending_acquire = true;
        self.acquired_index = Some(index);
        self.wait_acquire()?;
        let image = *self
            .images
            .get(index as usize)
            .ok_or(PresentationError::Capacity("driver acquired image index"))?;
        let semaphore = *self
            .semaphores
            .get(index as usize)
            .ok_or(PresentationError::Capacity(
                "driver acquired semaphore index",
            ))?;
        let vector_frame = matches!(content, FrameContent::Vector(_));
        match content {
            FrameContent::Clear(pixel) => self.record_clear(image, pixel)?,
            FrameContent::Vector(scene) => self.record_vector(image, scene)?,
        }
        let commands = [self.command];
        let signals = [semaphore];
        let submit = [vk::SubmitInfo::builder()
            .command_buffers(&commands)
            .signal_semaphores(&signals)
            .build()];
        self.pending_gpu = true;
        if vector_frame {
            self.vector
                .as_mut()
                .expect("prepared native vector cache")
                .arm();
        }
        // SAFETY: acquire fence waited before first image access; queue/command buffer is
        // exclusive, signal semaphore qualified by the maintenance fence, graphics fence reset.
        let result = unsafe {
            self.device()
                .queue_submit(self.queue, &submit, self.graphics_fence)
        };
        if let Err(error) = result {
            // Host/device allocation failure leaves resources unaffected; other
            // failures cannot prove whether native work still references them.
            self.pending_gpu = false;
            self.uncertain_gpu = !matches!(
                error,
                vk::Result::ERROR_OUT_OF_HOST_MEMORY | vk::Result::ERROR_OUT_OF_DEVICE_MEMORY
            );
            if !self.uncertain_gpu {
                if let Some(vector) = self.vector.as_mut() {
                    vector.disarm();
                }
            }
            return Err(driver("vkQueueSubmit", error));
        }
        let chains = [self.swapchain];
        let indices = [index];
        let fences = [self.present_fence];
        let mut retirement = vk::SwapchainPresentFenceInfoEXT::builder()
            .fences(&fences)
            .build();
        let timing_values = [presentation_time(timing).unwrap_or_default()];
        let mut timing_info = vk::PresentTimesInfoGOOGLE::builder()
            .times(&timing_values)
            .build();
        let mut present = vk::PresentInfoKHR::builder()
            .wait_semaphores(&signals)
            .swapchains(&chains)
            .image_indices(&indices)
            .push_next(&mut retirement);
        if matches!(timing, NativePresentationTimingSubmission::Tracked(_)) {
            present = present.push_next(&mut timing_info);
        }
        self.pending_present = true;
        self.acquired_index = None;
        // SAFETY: image is in PRESENT_SRC via the awaited binary semaphore; valid maintenance
        // feature chain, one externally synchronized queue, and the owner outlives all work.
        let presentation = unsafe { self.swap_api().queue_present(self.queue, &present) };
        self.timings.note_present(timing, &presentation);
        if matches!(
            presentation,
            Err(vk::Result::ERROR_OUT_OF_HOST_MEMORY | vk::Result::ERROR_OUT_OF_DEVICE_MEMORY)
        ) {
            // Specification guarantees these allocation failures enqueue no work
            // and leave primitives unaffected. We still own the acquired image.
            self.pending_present = false;
            self.acquired_index = Some(index);
        }
        // Retire submitted operations even when presentation reports out-of-date
        // or surface loss. Those errors still enqueue their semaphore wait.
        self.wait_graphics()?;
        if self.pending_present {
            self.wait_present()?;
        }
        let present_suboptimal =
            presentation.map_err(|error| driver("vkQueuePresentKHR", error))?;
        Ok(PresentReport {
            timing_submission: timing,
            surface_kind: self.context().kind,
            dimensions: self.dimensions.expect("created swapchain extent"),
            image_dimensions: self
                .image_dimensions
                .expect("created swapchain image extent"),
            transform: self.transform,
            composite_alpha: self.composite_alpha,
            display_plane: self.display_plane,
            format: self.format,
            image_index: index,
            suboptimal: acquire_suboptimal || present_suboptimal,
            output_profile: self.output_profile,
            color_space: profile_color_space(self.output_profile),
            icc_output: self.icc_output.as_ref().map(|output| output.info),
            graphics_completed: true,
            presentation_resources_retired: true,
        })
    }

    fn record_clear(&self, image: vk::Image, pixel: RgbaPixel) -> Result<(), PresentationError> {
        // SAFETY: Previous graphics fence completed; exclusive command buffer/pool.
        unsafe {
            self.device()
                .reset_command_buffer(self.command, vk::CommandBufferResetFlags::empty())
        }
        .map_err(|error| driver("vkResetCommandBuffer", error))?;
        let begin = vk::CommandBufferBeginInfo::builder()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        // SAFETY: Reset primary command buffer is not pending and is exclusively owned.
        unsafe { self.device().begin_command_buffer(self.command, &begin) }
            .map_err(|error| driver("vkBeginCommandBuffer", error))?;
        let range = vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: IMAGE_LAYER_COUNT,
        };
        let to_clear = [vk::ImageMemoryBarrier::builder()
            .src_access_mask(vk::AccessFlags::empty())
            .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .old_layout(vk::ImageLayout::UNDEFINED)
            .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(image)
            .subresource_range(range)
            .build()];
        let to_present = [vk::ImageMemoryBarrier::builder()
            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .dst_access_mask(vk::AccessFlags::empty())
            .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .new_layout(vk::ImageLayout::PRESENT_SRC_KHR)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(image)
            .subresource_range(range)
            .build()];
        let channel = MAX_COLOR_CHANNEL as f32;
        let premultiply = |component: u8| {
            if self.composite_alpha.premultiplied() {
                ((u32::from(component) * u32::from(pixel.alpha) + MAX_COLOR_CHANNEL / 2)
                    / MAX_COLOR_CHANNEL) as u8
            } else {
                component
            }
        };
        let encoded = RgbaPixel {
            red: premultiply(pixel.red),
            green: premultiply(pixel.green),
            blue: premultiply(pixel.blue),
            alpha: pixel.alpha,
        };
        // Clears interpret SRGB-format float values as linear; buffer-image
        // copies preserve encoded bytes. Decode only the clear representation.
        let rgb = if matches!(
            self.format,
            vk::Format::R8G8B8A8_SRGB | vk::Format::B8G8R8A8_SRGB
        ) {
            crate::color::ProfiledColor::from_pixel(encoded, RgbProfile::Srgb)
                .linear_in(RgbProfile::Srgb)
                .map(|value| value as f32)
        } else {
            [
                f32::from(encoded.red) / channel,
                f32::from(encoded.green) / channel,
                f32::from(encoded.blue) / channel,
            ]
        };
        let color = vk::ClearColorValue {
            float32: [rgb[0], rgb[1], rgb[2], f32::from(encoded.alpha) / channel],
        };
        // SAFETY: acquisition fence completed; image has checked usage, range and format.
        // UNDEFINED discards old pixels; barriers order the clear before PRESENT_SRC.
        unsafe {
            self.device().cmd_pipeline_barrier(
                self.command,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &to_clear,
            );
            self.device().cmd_clear_color_image(
                self.command,
                image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &color,
                &[range],
            );
            self.device().cmd_pipeline_barrier(
                self.command,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &to_present,
            );
        }
        // SAFETY: Exclusively recorded command buffer is in recording state.
        unsafe { self.device().end_command_buffer(self.command) }
            .map_err(|error| driver("vkEndCommandBuffer", error))
    }

    fn wait_acquire(&mut self) -> Result<(), PresentationError> {
        if self.pending_acquire {
            // SAFETY: Valid fence associated only with the recorded successful
            // acquisition; finite wait, no concurrent reset/destroy.
            unsafe {
                self.device()
                    .wait_for_fences(&[self.acquire_fence], true, PRESENTATION_TIMEOUT_NS)
            }
            .map_err(|error| driver("vkWaitForFences(acquire)", error))?;
            self.pending_acquire = false;
        }
        Ok(())
    }

    fn wait_graphics(&mut self) -> Result<(), PresentationError> {
        if self.pending_gpu {
            // SAFETY: Valid owned graphics fence associated with the sole command
            // submission; finite wait and exclusive host fence access.
            unsafe {
                self.device()
                    .wait_for_fences(&[self.graphics_fence], true, PRESENTATION_TIMEOUT_NS)
            }
            .map_err(|error| driver("vkWaitForFences(graphics)", error))?;
            self.pending_gpu = false;
            if let Some(vector) = self.vector.as_mut() {
                vector.disarm();
            }
        }
        Ok(())
    }

    fn wait_present(&mut self) -> Result<(), PresentationError> {
        if self.pending_present {
            // SAFETY: owned distinct fence attached to one maintenance presentation request; this
            // wait qualifies payload retirement independently of the graphics fence.
            unsafe {
                self.device()
                    .wait_for_fences(&[self.present_fence], true, PRESENTATION_TIMEOUT_NS)
            }
            .map_err(|error| driver("vkWaitForFences(presentation retirement)", error))?;
            self.pending_present = false;
        }
        Ok(())
    }

    fn retire(&mut self) -> Result<(), PresentationError> {
        self.retire_flights()?;
        if self.uncertain_gpu {
            return Err(PresentationError::Unsupported(
                "failed submission cannot qualify native resource retirement",
            ));
        }
        self.wait_acquire()?;
        self.wait_graphics()?;
        self.wait_present()?;
        if let Some(index) = self.acquired_index {
            if index as usize >= self.images.len() {
                return Err(PresentationError::Capacity(
                    "unreleasable acquired image index",
                ));
            }
            let indices = [index];
            let release = vk::ReleaseSwapchainImagesInfoEXT::builder()
                .swapchain(self.swapchain)
                .image_indices(&indices);
            let operation = self.release.ok_or(PresentationError::Unsupported(
                "acquired image release command",
            ))?;
            // SAFETY: acquisition and all GPU references completed, no presentation was queued for
            // this owned image, valid maintenance extension and exclusive swapchain/device access.
            let result = unsafe { operation(self.device().handle(), &*release) };
            if result != vk::Result::SUCCESS {
                return Err(driver("vkReleaseSwapchainImagesEXT", result));
            }
            self.acquired_index = None;
        }
        Ok(())
    }

    fn destroy_swapchain(&mut self) {
        // Called only after every acquisition/graphics/presentation reference was
        // qualified, or while cleaning construction with no submitted operations.
        self.timings.retire(
            self.swapchain_generation,
            NativePresentationTimingLifetime::SwapchainRetired,
        );
        if self.device.is_some() {
            // SAFETY: No pending device/presentation reference; all handles belong
            // to this device. Partial construction contains only created handles.
            unsafe {
                for semaphore in self.semaphores.drain(..) {
                    self.device
                        .as_ref()
                        .expect("live semaphore device")
                        .destroy_semaphore(semaphore, None);
                }
                if self.swapchain != vk::SwapchainKHR::null() {
                    self.swap_api().destroy_swapchain(self.swapchain, None);
                }
            }
        }
        self.swapchain = vk::SwapchainKHR::null();
        self.images.clear();
        self.dimensions = None;
        self.format = vk::Format::UNDEFINED;
        self.image_dimensions = None;
    }
}

impl Drop for PresenterOwner {
    fn drop(&mut self) {
        if self.has_pending() {
            // A failed/timeout retirement cannot authorize destruction: raw handles have no Drop,
            // so keeping the context alive deliberately leaks rather than race native execution.
            if let Some(context) = self.context.take() {
                std::mem::forget(context);
            }
            return;
        }
        self.destroy_swapchain();
        // Per-slot caches, command pools and recording threads require the exact
        // device/runtime through teardown, just like the legacy vector cache.
        drop(self.flights.take());
        // Cache buffers/pipelines must die while this exact logical device and
        // instance/runtime are still alive. Pending paths above retain resources.
        drop(self.vector.take());
        if let Some(device) = &self.device {
            // SAFETY: no acquisition, graphics, presentation or held-image work remains.
            // The command pool frees its buffer; objects die before the device.
            unsafe {
                if self.pool != vk::CommandPool::null() {
                    device.destroy_command_pool(self.pool, None);
                }
                for fence in [self.acquire_fence, self.graphics_fence, self.present_fence] {
                    if fence != vk::Fence::null() {
                        device.destroy_fence(fence, None);
                    }
                }
                device.destroy_device(None);
            }
        }
        if self.surface != vk::SurfaceKHR::null() {
            // SAFETY: All swapchains/device references are destroyed and surface
            // belongs to the still-retained context instance.
            unsafe { self.surface_api.destroy_surface(self.surface, None) };
        }
        // Context drops last, destroying instance before unloading its runtime.
    }
}

fn validate_extent(dimensions: PixelDimensions) -> Result<(), PresentationError> {
    if dimensions.pixel_count() > MAX_SURFACE_PIXELS {
        return Err(PresentationError::Capacity("presentation pixel extent"));
    }
    Ok(())
}

fn extent(dimensions: PixelDimensions) -> vk::Extent2D {
    vk::Extent2D {
        width: dimensions.width(),
        height: dimensions.height(),
    }
}

fn includes_extent(value: vk::Extent2D, minimum: vk::Extent2D, maximum: vk::Extent2D) -> bool {
    value.width >= minimum.width
        && value.height >= minimum.height
        && value.width <= maximum.width
        && value.height <= maximum.height
}

fn includes_origin(minimum: vk::Offset2D, maximum: vk::Offset2D) -> bool {
    minimum.x <= 0 && minimum.y <= 0 && maximum.x >= 0 && maximum.y >= 0
}
