//! Module: hex_toolkit.vulkan.presentation.vector.flights
//! Purpose: Own three independent native vector submissions and exact tickets.
//! Created: 2026-10-05
//! Architecture: Three slots keep independent commands/storage and tickets; fences qualify
//! collection and semaphore reuse; uncertain retirement retains resources.
//! Reference: https://docs.vulkan.org/guide/latest/swapchain_semaphore_reuse.html
//! https://docs.vulkan.org/refpages/latest/refpages/source/VkSwapchainPresentFenceInfoKHR.html
//! https://docs.vulkan.org/refpages/latest/refpages/source/vkGetQueryPoolResults.html

use super::super::color::PackedIccOutput;
use super::{
    NativeGpuTimestampCapability, NativeGpuTimestampMeasurement, NativeSurfaceEncoding,
    NativeVectorPainter, NativeVectorPresentReport, PresentReport, PresentationError,
    PresentationState, PresenterOwner, TIMESTAMP_END_QUERY, TIMESTAMP_QUERY_COUNT,
    TIMESTAMP_START_QUERY, VectorScene, VulkanPresenter, driver, failure_state,
    native_output_order,
};
use crate::color::RgbProfile;
use crate::geometry::PixelDimensions;
use crate::identity::OwnerId;
use crate::vulkan::presentation::{
    NativePresentDeadline, NativePresentationTimingSubmission, PRESENTATION_TIMEOUT_NS,
    PresentationDisplayPlane, PresentationSurfaceKind, PresentationTimings, presentation_time,
    profile_color_space,
};
use crate::vulkan::vector_compute::VectorShaderCache;
use ash::{Device, Instance, extensions::khr::Swapchain, vk};
use std::sync::{Arc, Mutex};

/// GPU vector slot bound, distinct from host request capacity and swapchain images.
pub const NATIVE_VECTOR_FRAME_SLOTS: usize = 3;

/// Exact nonreusable lease on a presenter vector result; drop or copy neither cancels dispatched
/// work nor frees the slot. Collect with poll_vector/wait_vector or close the presenter.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NativeVectorTicket {
    owner: OwnerId,
    sequence: u64,
}

/// Retained slot accounting, without probing drivers or assuming scanout.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NativeVectorFlightState {
    pub capacity: usize,
    /// Published tickets retaining a slot, including completed uncollected results.
    pub leased: usize,
    /// Slots whose successful graphics submission is not yet fence-qualified.
    pub graphics_pending: usize,
    /// Slots whose maintenance presentation-resource fence is not yet qualified.
    pub presentation_pending: usize,
    pub completed: usize,
    /// Slots with acquisition, GPU, presentation or unreleased image ownership,
    /// including failed submissions without published tickets.
    pub unresolved: usize,
}

impl VulkanPresenter {
    /// Record/acquire/queue one vector frame in a slot without waiting on its fences;
    /// it may still block, so use a driver-owning worker. Errors do not roll back.
    pub fn submit_vector(
        &mut self,
        scene: &VectorScene,
    ) -> Result<NativeVectorTicket, PresentationError> {
        self.submit_vector_at(scene, NativePresentDeadline::Immediate)
    }

    /// Queue a vector flight with a native extension-clock not-before deadline; needs a render
    /// worker and may block. Unsupported/exhausted timing rejects before work.
    pub fn submit_vector_at(
        &mut self,
        scene: &VectorScene,
        deadline: NativePresentDeadline,
    ) -> Result<NativeVectorTicket, PresentationError> {
        if self.state != PresentationState::Ready {
            return Err(PresentationError::State(self.state));
        }
        let owner = self.owner.as_mut().expect("ready presenter owner");
        owner.check_vector(scene, deadline)?;
        let timing = owner.timings.reserve(
            deadline,
            owner.swapchain_generation,
            owner.timing_api.is_some(),
        )?;
        match owner.submit_flight(scene, timing) {
            Ok(ticket) => {
                // SUBOPTIMAL is observed during submission, not deferred until
                // ticket collection. Existing queued frames remain collectable.
                let slot = owner.flight_slot(ticket)?;
                if slot
                    .outcome
                    .as_ref()
                    .is_some_and(|report| report.presentation.suboptimal)
                {
                    self.state = PresentationState::NeedsRecreation;
                }
                Ok(ticket)
            }
            Err(error) => {
                owner.timings.note_failure(timing, &error);
                // Admission/capability/preparation failures with no new dispatched
                // state preserve Ready. Driver failures follow retained ownership.
                if owner.failed_flight() || error.is_device_lost() {
                    self.state = failure_state(&error, owner.has_pending());
                } else if matches!(
                    error,
                    PresentationError::Driver {
                        result: vk::Result::ERROR_OUT_OF_DATE_KHR
                            | vk::Result::ERROR_SURFACE_LOST_KHR,
                        ..
                    }
                ) {
                    // Failed acquisition queues no new GPU operation; older flights do not turn
                    // this change into an unqualified graphics submission.
                    self.state = failure_state(&error, false);
                }
                Err(error)
            }
        }
    }

    /// Poll graphics and presentation fences. None is unfinished, not rollback; Some transfers the
    /// result once and frees the slot. Stale tickets never affect other frames.
    pub fn poll_vector(
        &mut self,
        ticket: NativeVectorTicket,
    ) -> Result<Option<NativeVectorPresentReport>, PresentationError> {
        self.collect_vector(ticket, false)
    }

    /// Wait for both completion fences and collect one ticket; errors keep the lease for retry
    /// or close. Dropping a ticket never suppresses accepted presentation.
    pub fn wait_vector(
        &mut self,
        ticket: NativeVectorTicket,
    ) -> Result<NativeVectorPresentReport, PresentationError> {
        self.collect_vector(ticket, true)?
            .ok_or(PresentationError::Unsupported(
                "native vector wait did not qualify completion",
            ))
    }

    /// Inspect retained slot accounting only. No device/display/fence query occurs.
    pub fn vector_flights(&self) -> NativeVectorFlightState {
        let mut state = NativeVectorFlightState {
            capacity: NATIVE_VECTOR_FRAME_SLOTS,
            leased: 0,
            graphics_pending: 0,
            presentation_pending: 0,
            completed: 0,
            unresolved: 0,
        };
        let flights = self.owner.as_ref().and_then(|owner| owner.flights.as_ref());
        for slot in flights.map_or(&[][..], |flights| flights.slots.as_slice()) {
            state.leased += usize::from(slot.ticket.is_some());
            state.graphics_pending += usize::from(slot.pending_gpu || slot.uncertain_gpu);
            state.presentation_pending += usize::from(slot.pending_present);
            state.completed += usize::from(slot.ticket.is_some() && slot.completed.is_some());
            state.unresolved += usize::from(slot.has_pending());
        }
        state
    }

    fn collect_vector(
        &mut self,
        ticket: NativeVectorTicket,
        wait: bool,
    ) -> Result<Option<NativeVectorPresentReport>, PresentationError> {
        let owner = self
            .owner
            .as_mut()
            .ok_or(PresentationError::State(PresentationState::Closed))?;
        let generation = owner.flight_slot(ticket)?.generation;
        match owner.collect_flight(ticket, wait) {
            Ok(Some(report)) => {
                // A completed historical ticket may outlive qualified recreation.
                // Its old SUBOPTIMAL status must not invalidate a new swapchain.
                if report.presentation.suboptimal
                    && generation == owner.swapchain_generation
                    && self.state == PresentationState::Ready
                {
                    self.state = PresentationState::NeedsRecreation;
                }
                Ok(Some(report))
            }
            Ok(None) => Ok(None),
            Err(error) => {
                if matches!(error, PresentationError::Driver { .. }) {
                    self.state = failure_state(&error, owner.has_pending());
                }
                Err(error)
            }
        }
    }
}

// Dispatch clones are temporary views, not ownership. PresenterOwner retains device,
// instance and swapchain until every slot qualifies retirement or the runtime is quarantined.
struct Access {
    device: Device,
    instance: Instance,
    api: Swapchain,
    physical: vk::PhysicalDevice,
    family: u32,
    queue: vk::Queue,
    swapchain: vk::SwapchainKHR,
    release: vk::PFN_vkReleaseSwapchainImagesEXT,
    images: Vec<vk::Image>,
    semaphores: Vec<vk::Semaphore>,
    dimensions: PixelDimensions,
    format: vk::Format,
    output_profile: Option<RgbProfile>,
    icc_output: Option<Arc<PackedIccOutput>>,
    vector_shaders: Arc<Mutex<VectorShaderCache>>,
    surface_kind: PresentationSurfaceKind,
    encoding: NativeSurfaceEncoding,
    display_plane: Option<PresentationDisplayPlane>,
    generation: u64,
}

impl PresenterOwner {
    fn flight_access(&self) -> Result<Access, PresentationError> {
        Ok(Access {
            device: self.device().clone(),
            instance: self.context().instance().clone(),
            api: self.swap_api().clone(),
            physical: self.context().devices[self.selection.device_index].physical,
            family: self.queue_family,
            queue: self.queue,
            swapchain: self.swapchain,
            release: self.release.ok_or(PresentationError::Unsupported(
                "acquired image release command",
            ))?,
            images: self.images.clone(),
            semaphores: self.semaphores.clone(),
            dimensions: self.dimensions.ok_or(PresentationError::Unsupported(
                "native flight swapchain extent",
            ))?,
            format: self.format,
            output_profile: self.output_profile,
            icc_output: self.icc_output.clone(),
            vector_shaders: Arc::clone(&self.vector_shaders),
            surface_kind: self.context().kind,
            encoding: self.surface_encoding(),
            display_plane: self.display_plane,
            generation: self.swapchain_generation,
        })
    }

    fn submit_flight(
        &mut self,
        scene: &VectorScene,
        timing: NativePresentationTimingSubmission,
    ) -> Result<NativeVectorTicket, PresentationError> {
        let access = self.flight_access()?;
        if self.flights.is_none() {
            self.flights = Some(NativeVectorFlights::new(&access)?);
        }
        let flights = self
            .flights
            .as_mut()
            .expect("created native vector flights");
        flights.submit(&access, scene, timing, &mut self.timings)
    }

    fn collect_flight(
        &mut self,
        ticket: NativeVectorTicket,
        wait: bool,
    ) -> Result<Option<NativeVectorPresentReport>, PresentationError> {
        // Completed historical tickets remain collectable even if recreation
        // temporarily has no swapchain. No old swapchain access is needed then.
        let index = self.flight_index(ticket)?;
        if self.flights.as_ref().expect("ticket flights").slots[index]
            .completed
            .is_none()
        {
            let access = self.flight_access()?;
            let slot = &mut self.flights.as_mut().expect("ticket flights").slots[index];
            if !slot.qualify(&access, wait)? {
                return Ok(None);
            }
        }
        let slot = &mut self.flights.as_mut().expect("ticket flights").slots[index];
        let report = slot.completed.take();
        if report.is_some() {
            slot.ticket = None;
            slot.image_index = None;
        }
        Ok(report)
    }

    fn flight_index(&self, ticket: NativeVectorTicket) -> Result<usize, PresentationError> {
        let flights = self
            .flights
            .as_ref()
            .ok_or(PresentationError::MissingVectorTicket)?;
        if ticket.owner != flights.owner {
            return Err(PresentationError::ForeignVectorTicket);
        }
        flights
            .slots
            .iter()
            .position(|slot| slot.ticket == Some(ticket))
            .ok_or(PresentationError::MissingVectorTicket)
    }

    fn flight_slot(&self, ticket: NativeVectorTicket) -> Result<&Slot, PresentationError> {
        let index = self.flight_index(ticket)?;
        Ok(&self.flights.as_ref().expect("ticket flights").slots[index])
    }

    pub(in crate::vulkan::presentation) fn retire_flights(
        &mut self,
    ) -> Result<(), PresentationError> {
        if !self
            .flights
            .as_ref()
            .is_some_and(NativeVectorFlights::has_pending)
        {
            return Ok(());
        }
        let access = self.flight_access()?;
        for slot in &mut self.flights.as_mut().expect("pending flights").slots {
            slot.qualify(&access, true)?;
        }
        Ok(())
    }

    fn failed_flight(&self) -> bool {
        self.flights.as_ref().is_some_and(|flights| {
            flights
                .slots
                .iter()
                .any(|slot| slot.ticket.is_none() && slot.has_pending())
        })
    }
}

pub(in crate::vulkan::presentation) struct NativeVectorFlights {
    owner: OwnerId,
    sequence: u64,
    slots: Vec<Slot>,
}

impl NativeVectorFlights {
    fn new(access: &Access) -> Result<Self, PresentationError> {
        // SAFETY: Exact physical handle belongs to the parent's retained live instance.
        let (properties, queues) = unsafe {
            (
                access
                    .instance
                    .get_physical_device_properties(access.physical),
                access
                    .instance
                    .get_physical_device_queue_family_properties(access.physical),
            )
        };
        let queue = queues
            .get(access.family as usize)
            .ok_or(PresentationError::Capacity(
                "native timestamp selected queue family",
            ))?;
        let capability = NativeGpuTimestampCapability::new(
            queue.timestamp_valid_bits,
            properties.limits.timestamp_period,
        );
        let slots = (0..NATIVE_VECTOR_FRAME_SLOTS)
            .map(|_| Slot::new(access, capability))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            owner: OwnerId::new(),
            sequence: 0,
            slots,
        })
    }

    pub(in crate::vulkan::presentation) fn has_pending(&self) -> bool {
        self.slots.iter().any(Slot::has_pending)
    }

    fn submit(
        &mut self,
        access: &Access,
        scene: &VectorScene,
        timing: NativePresentationTimingSubmission,
        timings: &mut PresentationTimings,
    ) -> Result<NativeVectorTicket, PresentationError> {
        let index = self
            .slots
            .iter()
            .position(|slot| slot.ticket.is_none() && !slot.has_pending())
            .ok_or(PresentationError::VectorBackpressure)?;
        let sequence = self
            .sequence
            .checked_add(1)
            .ok_or(PresentationError::VectorTicketExhausted)?;
        self.slots[index].prepare(access, scene)?;
        let suboptimal = self.slots[index].acquire(access)?;
        let image_index = self.slots[index]
            .acquired_index
            .expect("acquired native flight image");
        if image_index as usize >= access.images.len() {
            return Err(PresentationError::Capacity(
                "native flight acquired image index",
            ));
        }
        // A returning swapchain image may have another slot with an unobserved retirement fence;
        // qualify that slot before reusing the per-image wait semaphore. Other slots stay pending.
        for (other, slot) in self.slots.iter_mut().enumerate() {
            if other != index
                && slot.generation == access.generation
                && slot.image_index == Some(image_index)
            {
                slot.qualify(access, true)?;
            }
        }
        self.slots[index].dispatch(access, scene, suboptimal, timing, timings)?;
        let ticket = NativeVectorTicket {
            owner: self.owner,
            sequence,
        };
        self.sequence = sequence;
        self.slots[index].ticket = Some(ticket);
        Ok(ticket)
    }
}

struct Slot {
    device: Device,
    pool: vk::CommandPool,
    command: vk::CommandBuffer,
    // Present only when the queue supports timestamps and the query pool was created.
    timestamps: Option<(vk::QueryPool, NativeGpuTimestampCapability)>,
    acquire_fence: vk::Fence,
    graphics_fence: vk::Fence,
    present_fence: vk::Fence,
    pending_acquire: bool,
    pending_gpu: bool,
    uncertain_gpu: bool,
    pending_present: bool,
    acquired_index: Option<u32>,
    image_index: Option<u32>,
    ticket: Option<NativeVectorTicket>,
    generation: u64,
    cache: Option<NativeVectorPainter>,
    outcome: Option<NativeVectorPresentReport>,
    completed: Option<NativeVectorPresentReport>,
}

impl Slot {
    fn new(
        access: &Access,
        capability: Option<NativeGpuTimestampCapability>,
    ) -> Result<Self, PresentationError> {
        let mut slot = Self {
            device: access.device.clone(),
            pool: vk::CommandPool::null(),
            command: vk::CommandBuffer::null(),
            timestamps: None,
            acquire_fence: vk::Fence::null(),
            graphics_fence: vk::Fence::null(),
            present_fence: vk::Fence::null(),
            pending_acquire: false,
            pending_gpu: false,
            uncertain_gpu: false,
            pending_present: false,
            acquired_index: None,
            image_index: None,
            ticket: None,
            generation: 0,
            cache: None,
            outcome: None,
            completed: None,
        };
        if let Some(capability) = capability {
            let create = vk::QueryPoolCreateInfo::builder()
                .query_type(vk::QueryType::TIMESTAMP)
                .query_count(TIMESTAMP_QUERY_COUNT);
            // SAFETY: Exact live slot device, supported selected queue and two queries.
            match unsafe { slot.device.create_query_pool(&create, None) } {
                Ok(pool) => slot.timestamps = Some((pool, capability)),
                Err(vk::Result::ERROR_DEVICE_LOST) => {
                    return Err(driver(
                        "vkCreateQueryPool(native flight)",
                        vk::Result::ERROR_DEVICE_LOST,
                    ));
                }
                // Optional instrumentation: other failures leave this slot untimed.
                Err(_) => {}
            }
        }
        // SAFETY: Parent retains exact device/family; each slot owns a separate
        // primary pool, with no submitted operations during partial construction.
        slot.pool = unsafe {
            slot.device.create_command_pool(
                &vk::CommandPoolCreateInfo::builder()
                    .queue_family_index(access.family)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )
        }
        .map_err(|error| driver("vkCreateCommandPool(native flight)", error))?;
        // SAFETY: One private primary buffer from the slot-owned pool.
        slot.command = unsafe {
            slot.device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::builder()
                    .command_pool(slot.pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )
        }
        .map_err(|error| driver("vkAllocateCommandBuffers(native flight)", error))?[0];
        for fence in [
            &mut slot.acquire_fence,
            &mut slot.graphics_fence,
            &mut slot.present_fence,
        ] {
            // SAFETY: Distinct unsignaled fences on the exact live device; the slot
            // owner destroys earlier handles if later construction fails.
            *fence = unsafe {
                slot.device
                    .create_fence(&vk::FenceCreateInfo::default(), None)
            }
            .map_err(|error| driver("vkCreateFence(native flight)", error))?;
        }
        Ok(slot)
    }

    fn has_pending(&self) -> bool {
        self.pending_acquire
            || self.pending_gpu
            || self.uncertain_gpu
            || self.pending_present
            || self.acquired_index.is_some()
    }

    fn prepare(&mut self, access: &Access, scene: &VectorScene) -> Result<(), PresentationError> {
        let order = native_output_order(access.format)?;
        let profile_info = access.icc_output.as_ref().map(|output| output.info);
        if self
            .cache
            .as_ref()
            .is_some_and(|cache| cache.output_order != order || cache.profile_info != profile_info)
        {
            self.cache = None;
        }
        if self.cache.is_none() {
            self.cache = Some(NativeVectorPainter::new(
                access.device.clone(),
                &access.instance,
                access.physical,
                order,
                access.family,
                access.icc_output.as_deref(),
                &access.vector_shaders,
            )?);
        }
        self.cache
            .as_mut()
            .expect("native flight compute cache")
            .prepare(scene)?;
        self.outcome = None;
        self.completed = None;
        self.image_index = None;
        self.generation = access.generation;
        // SAFETY: Private fences have qualified all prior work, and no caller
        // retains a lease. Pending slots are never selected for preparation.
        unsafe {
            self.device
                .reset_fences(&[self.acquire_fence, self.graphics_fence, self.present_fence])
        }
        .map_err(|error| driver("vkResetFences(native flight)", error))
    }

    fn acquire(&mut self, access: &Access) -> Result<bool, PresentationError> {
        // SAFETY: Exact active swapchain, one distinct unsignaled acquire fence,
        // externally synchronized owner and bounded timeout. No acquire semaphore.
        let (index, suboptimal) = unsafe {
            access.api.acquire_next_image(
                access.swapchain,
                PRESENTATION_TIMEOUT_NS,
                vk::Semaphore::null(),
                self.acquire_fence,
            )
        }
        .map_err(|error| driver("vkAcquireNextImageKHR(native flight)", error))?;
        self.pending_acquire = true;
        self.acquired_index = Some(index);
        self.image_index = Some(index);
        // Image access cannot precede completed acquisition. This wait does not
        // qualify any other frame's graphics or presentation-resource retirement.
        self.fence(
            self.acquire_fence,
            true,
            "vkWaitForFences(native flight acquire)",
        )?;
        self.pending_acquire = false;
        Ok(suboptimal)
    }

    fn dispatch(
        &mut self,
        access: &Access,
        scene: &VectorScene,
        acquire_suboptimal: bool,
        timing: NativePresentationTimingSubmission,
        timings: &mut PresentationTimings,
    ) -> Result<(), PresentationError> {
        let index = self.acquired_index.expect("owned native flight image");
        let image = access.images[index as usize];
        let semaphore = access.semaphores[index as usize];
        let cache = self.cache.as_mut().expect("prepared native flight cache");
        cache.record(
            self.command,
            image,
            scene,
            access.output_profile,
            access.encoding,
            self.timestamps.map(|(pool, _)| pool),
        )?;
        self.outcome = Some(NativeVectorPresentReport {
            presentation: PresentReport {
                timing_submission: timing,
                surface_kind: access.surface_kind,
                dimensions: access.dimensions,
                image_dimensions: access.encoding.image_dimensions,
                transform: access.encoding.transform,
                composite_alpha: access.encoding.composite_alpha,
                display_plane: access.display_plane,
                format: access.format,
                image_index: index,
                suboptimal: acquire_suboptimal,
                output_profile: access.output_profile,
                color_space: profile_color_space(access.output_profile),
                icc_output: access.icc_output.as_ref().map(|output| output.info),
                graphics_completed: false,
                presentation_resources_retired: false,
            },
            gpu_timestamps: None,
            upload: cache.upload,
        });
        let commands = [self.command];
        let signals = [semaphore];
        let submits = [vk::SubmitInfo::builder()
            .command_buffers(&commands)
            .signal_semaphores(&signals)
            .build()];
        self.pending_gpu = true;
        cache.arm();
        // SAFETY: The owner queue is externally serialized; slot commands/buffers are independent
        // of other slots; the acquired image and prior semaphore consumption are qualified.
        let submitted = unsafe {
            self.device
                .queue_submit(access.queue, &submits, self.graphics_fence)
        };
        if let Err(error) = submitted {
            self.pending_gpu = false;
            self.uncertain_gpu = !matches!(
                error,
                vk::Result::ERROR_OUT_OF_HOST_MEMORY | vk::Result::ERROR_OUT_OF_DEVICE_MEMORY
            );
            if !self.uncertain_gpu {
                cache.disarm();
            }
            return Err(driver("vkQueueSubmit(native flight)", error));
        }
        let chains = [access.swapchain];
        let indices = [index];
        let fences = [self.present_fence];
        let mut retirement = vk::SwapchainPresentFenceInfoEXT::builder()
            .fences(&fences)
            .build();
        let timing_values = [presentation_time(timing).unwrap_or_default()];
        let mut timing_info = vk::PresentTimesInfoGOOGLE::builder()
            .times(&timing_values)
            .build();
        let mut presentation = vk::PresentInfoKHR::builder()
            .wait_semaphores(&signals)
            .swapchains(&chains)
            .image_indices(&indices)
            .push_next(&mut retirement);
        if matches!(timing, NativePresentationTimingSubmission::Tracked(_)) {
            presentation = presentation.push_next(&mut timing_info);
        }
        self.pending_present = true;
        self.acquired_index = None;
        // SAFETY: Pipeline and GPU copy transition the image to PRESENT_SRC; the binary semaphore
        // joins writes and presentation; a maintenance fence holds the presentation payload.
        let result = unsafe { access.api.queue_present(access.queue, &presentation) };
        timings.note_present(timing, &result);
        if matches!(
            result,
            Err(vk::Result::ERROR_OUT_OF_HOST_MEMORY | vk::Result::ERROR_OUT_OF_DEVICE_MEMORY)
        ) {
            // Guaranteed enqueue-none allocation failure: the image remains owned.
            self.pending_present = false;
            self.acquired_index = Some(index);
        }
        let present_suboptimal =
            result.map_err(|error| driver("vkQueuePresentKHR(native flight)", error))?;
        let outcome = self
            .outcome
            .as_mut()
            .expect("native flight result metadata");
        outcome.presentation.suboptimal |= present_suboptimal;
        // Graphics and presentation fences remain pending, so other slots can queue.
        Ok(())
    }

    /// Waits for, or polls, one owned fence; false means a poll found it unsignaled.
    fn fence(
        &self,
        fence: vk::Fence,
        wait: bool,
        operation: &'static str,
    ) -> Result<bool, PresentationError> {
        if wait {
            // SAFETY: Owned valid fence of its sole native operation; exclusive host
            // access, bounded wait budget and no concurrent reset.
            unsafe {
                self.device
                    .wait_for_fences(&[fence], true, PRESENTATION_TIMEOUT_NS)
            }
            .map_err(|error| driver(operation, error))?;
            Ok(true)
        } else {
            // SAFETY: Same owned live fence, no concurrent reset or destruction.
            unsafe { self.device.get_fence_status(fence) }.map_err(|error| driver(operation, error))
        }
    }

    fn read_timestamps(&self) -> Result<Option<NativeGpuTimestampMeasurement>, PresentationError> {
        let Some((pool, capability)) = self.timestamps else {
            return Ok(None);
        };
        // Each query yields a value word followed by an availability word.
        let mut results = [[0u64; 2]; TIMESTAMP_QUERY_COUNT as usize];
        // SAFETY: The slot graphics fence completed reset/writes; aligned u64 pairs match the
        // requested stride; exclusive slot ownership prevents reset or destruction.
        let result = unsafe {
            self.device.get_query_pool_results(
                pool,
                TIMESTAMP_START_QUERY,
                TIMESTAMP_QUERY_COUNT,
                &mut results,
                vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WITH_AVAILABILITY,
            )
        };
        match result {
            Ok(()) if results.iter().all(|record| record[1] != 0) => {
                Ok(Some(NativeGpuTimestampMeasurement::new(
                    capability,
                    results[TIMESTAMP_START_QUERY as usize][0],
                    results[TIMESTAMP_END_QUERY as usize][0],
                )))
            }
            Err(vk::Result::ERROR_DEVICE_LOST) => Err(driver(
                "vkGetQueryPoolResults(native flight)",
                vk::Result::ERROR_DEVICE_LOST,
            )),
            _ => Ok(None),
        }
    }

    fn qualify(&mut self, access: &Access, wait: bool) -> Result<bool, PresentationError> {
        if self.uncertain_gpu {
            return Err(PresentationError::Unsupported(
                "failed native flight submission has unknown retirement",
            ));
        }
        if self.pending_acquire {
            if !self.fence(self.acquire_fence, wait, "native flight acquire fence")? {
                return Ok(false);
            }
            self.pending_acquire = false;
        }
        if self.pending_gpu {
            if !self.fence(self.graphics_fence, wait, "native flight graphics fence")? {
                return Ok(false);
            }
            let timestamps = self.read_timestamps()?;
            if let Some(report) = &mut self.outcome {
                report.gpu_timestamps = timestamps;
            }
            self.pending_gpu = false;
            self.cache
                .as_mut()
                .expect("submitted native flight cache")
                .disarm();
        }
        if self.pending_present {
            let operation = "native flight presentation retirement fence";
            if !self.fence(self.present_fence, wait, operation)? {
                return Ok(false);
            }
            self.pending_present = false;
        }
        if let Some(index) = self.acquired_index {
            if index as usize >= access.images.len() {
                return Err(PresentationError::Capacity(
                    "unreleasable native flight image index",
                ));
            }
            let indices = [index];
            let release = vk::ReleaseSwapchainImagesInfoEXT::builder()
                .swapchain(access.swapchain)
                .image_indices(&indices);
            // SAFETY: Acquire/GPU work qualified and no presentation owns this
            // retained image; exact enabled maintenance command and active swapchain.
            let result = unsafe { (access.release)(self.device.handle(), &*release) };
            if result != vk::Result::SUCCESS {
                return Err(driver("vkReleaseSwapchainImagesEXT(native flight)", result));
            }
            self.acquired_index = None;
        }
        if self.ticket.is_some() && self.completed.is_none() {
            let mut report = self
                .outcome
                .take()
                .expect("published native flight outcome");
            report.presentation.graphics_completed = true;
            report.presentation.presentation_resources_retired = true;
            self.completed = Some(report);
            self.cache
                .as_mut()
                .expect("completed native flight cache")
                .profile_uploaded = true;
        } else if self.ticket.is_none() {
            self.outcome = None;
        }
        Ok(true)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if self.has_pending() {
            // PresenterOwner retains runtime and device. The pending cache keeps secondary
            // pools/buffers while graphics is unqualified; primary pool/fences are untouched.
            return;
        }
        self.cache = None;
        // SAFETY: No acquire/GPU/presentation/held-image references remain, and the parent
        // retains the exact device. Pool destruction frees the primary; null handles are ignored.
        unsafe {
            self.device.destroy_command_pool(self.pool, None);
            if let Some((pool, _)) = self.timestamps {
                self.device.destroy_query_pool(pool, None);
            }
            for fence in [self.acquire_fence, self.graphics_fence, self.present_fence] {
                self.device.destroy_fence(fence, None);
            }
        }
    }
}
