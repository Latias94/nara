use nara_app::RuntimeGeneration;
use nara_asset_core::Handle;
use nara_window::{Window, WindowId};
use std::{
    any::Any,
    fmt,
    num::NonZeroU64,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

static NEXT_RENDER_SOURCE: AtomicU64 = AtomicU64::new(1);

use crate::{
    CapturedRenderTime, Extent2d, ExtractedView, ExtractedViews, PostProcessMode,
    RenderFramePacketError, RenderFrameTarget, RenderImage2d, RenderImagePacket, RenderTarget,
    RenderWindowPacket, ViewLoadOp, WorldCanvas, WorldCanvasFrame,
};

mod batch;
pub use batch::{
    ImageTargetState, RenderFrame, RenderFrameBuilder, RenderImageRegistration, RenderImageTargets,
    RenderTargetDependency, order_target_dependencies,
};

/// Only a full-target clear hides preceding cameras. Viewport clears preserve other regions.
#[must_use]
pub fn composited_views(views: &[ExtractedView]) -> &[ExtractedView] {
    let first = views
        .iter()
        .rposition(|view| matches!(view.load, ViewLoadOp::Clear(_)))
        .unwrap_or(0);
    &views[first..]
}

/// Maximum number of world views in one frame for a target.
pub const MAX_VIEWS_PER_TARGET: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum RenderFrameSourceKind {
    Runtime(RuntimeGeneration),
    Independent(u64),
}

/// Exact producer generation for one immutable render-frame packet stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RenderFrameSourceGeneration(RenderFrameSourceKind);

/// Identifies an extracted frame and, once submitted, one exact rendering of it.
/// Pair a submitted stamp with its target for presentation lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RenderPresentationStamp {
    pub source_generation: RenderFrameSourceGeneration,
    pub frame_index: u64,
    /// `None` for an extracted packet or a host-managed presentation without a GPU submission.
    pub submission_id: Option<NonZeroU64>,
}

impl RenderPresentationStamp {
    /// Identifies the original extracted frame independently of any GPU submission.
    #[must_use]
    pub const fn extracted(self) -> Self {
        Self {
            submission_id: None,
            ..self
        }
    }
}

impl RenderFrameSourceGeneration {
    pub const fn independent_generation(self) -> Option<u64> {
        match self.0 {
            RenderFrameSourceKind::Independent(n) => Some(n),
            _ => None,
        }
    }
    /// Allocates one non-reused process-local stream without constructing a gameplay Runtime.
    pub fn try_acquire() -> Option<Self> {
        NEXT_RENDER_SOURCE
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .ok()
            .map(|value| Self(RenderFrameSourceKind::Independent(value)))
    }
    pub const fn runtime(generation: RuntimeGeneration) -> Self {
        Self(RenderFrameSourceKind::Runtime(generation))
    }

    #[must_use]
    pub const fn runtime_generation(self) -> Option<RuntimeGeneration> {
        match self.0 {
            RenderFrameSourceKind::Runtime(generation) => Some(generation),
            RenderFrameSourceKind::Independent(_) => None,
        }
    }
}

/// Builds an offscreen frame from an explicit image target and extracted views.
pub fn build_image_render_frame_packet(
    generation: RenderFrameSourceGeneration,
    frame_index: u64,
    views: &ExtractedViews,
    target: RenderImagePacket,
) -> Result<Option<RenderFramePacket>, RenderFramePacketError> {
    build_render_frame_packet_for_source(
        generation,
        frame_index,
        None,
        std::iter::empty(),
        views,
        Some(target),
        None,
    )
}

impl From<RuntimeGeneration> for RenderFrameSourceGeneration {
    fn from(generation: RuntimeGeneration) -> Self {
        Self::runtime(generation)
    }
}

/// Immutable views, target geometry and time for one render frame.
/// A fixed world canvas supplies the mapping from its raster to a window.
/// A window overlay can have no world views.
#[derive(Debug, Clone, PartialEq)]
pub struct RenderFramePacket {
    overrides: crate::view_values::OverrideSnapshot,
    pub(crate) source_generation: RenderFrameSourceGeneration,
    frame_index: u64,
    pub(crate) submission_id: Option<NonZeroU64>,
    pub(crate) target: RenderFrameTarget,
    pub(crate) image_registration: Option<RenderImageRegistration>,
    pub(crate) presentation_epoch: Option<PresentationEpoch>,
    logical_target: RenderTarget,
    adapted_from_window: Option<WindowImage>,
    views: Arc<[ExtractedView]>,
    // Multi-target capture keeps the original extraction indices for queued geometry.
    extraction_indices: Option<Arc<[usize]>>,
    image_inputs: Arc<[Handle<RenderImage2d>]>,
    explicit_image_inputs: Arc<[Handle<RenderImage2d>]>,
    image_input_packets: Arc<[RenderImagePacket]>,
    pub(crate) recorded_images: RecordedFrameImages,
    world_canvas: Option<WorldCanvasFrame>,
    captured_time: Option<CapturedRenderTime>,
    pub(crate) fallback_virtual_time: Option<nara_app::VirtualTime>,
    pub(crate) world_origin_offset: Option<[f64; 3]>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum WindowImage {
    Capture(WindowId),
    Presentation(RenderWindowPacket),
}

/// Opaque renderer-attached image outputs recorded for consuming targets in a submission.
#[derive(Clone, Default)]
pub(crate) struct RecordedFrameImages(Option<Arc<dyn Any + Send + Sync>>);

impl fmt::Debug for RecordedFrameImages {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("RecordedFrameImages")
    }
}

impl PartialEq for RecordedFrameImages {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

/// Read-only outcome of a submitted camera. None denotes an unsettled GPU or host receipt.
#[derive(Clone, Debug)]
pub struct ViewSettlement(Arc<std::sync::atomic::AtomicU8>);
impl ViewSettlement {
    pub fn outcome(&self) -> Option<bool> {
        match self.0.load(Ordering::Acquire) {
            1 => Some(true),
            2 => Some(false),
            _ => None,
        }
    }
}
/// A presentation lease that expires when its submitting GPU epoch is retired.
#[derive(Clone, Debug)]
pub struct PresentationEpoch {
    settlements: Vec<(crate::RenderViewId, ViewSettlement)>,
    window_generation: Option<(u64, Option<u64>, u64)>,
    unavailable: Weak<AtomicBool>,
    gpu_epoch: Option<NonZeroU64>,
}

impl PartialEq for PresentationEpoch {
    fn eq(&self, other: &Self) -> bool {
        self.window_generation == other.window_generation
            && self.unavailable.ptr_eq(&other.unavailable)
            && self.gpu_epoch == other.gpu_epoch
    }
}

impl PresentationEpoch {
    #[must_use]
    pub const fn new(unavailable: Weak<AtomicBool>) -> Self {
        Self {
            unavailable,
            settlements: Vec::new(),
            window_generation: None,
            gpu_epoch: None,
        }
    }

    #[must_use]
    pub fn with_window_generation(mut self, generation: Option<(u64, Option<u64>, u64)>) -> Self {
        self.window_generation = generation;
        self
    }
    #[must_use]
    pub const fn with_gpu_epoch(mut self, epoch: NonZeroU64) -> Self {
        self.gpu_epoch = Some(epoch);
        self
    }

    #[must_use]
    pub fn is_live(&self) -> bool {
        self.unavailable
            .upgrade()
            .is_some_and(|signal| !signal.load(Ordering::Acquire))
    }
}

impl RenderFramePacket {
    pub fn bind_settlement(
        &mut self,
        view: crate::RenderViewId,
        state: Arc<std::sync::atomic::AtomicU8>,
    ) {
        if let Some(epoch) = &mut self.presentation_epoch {
            epoch.settlements.push((view, ViewSettlement(state)));
        }
    }
    /// Report the original image production stamp while retaining this submission's receipts.
    pub fn reuse_image_production(&mut self, production: &Self) {
        *self = Self {
            presentation_epoch: self.presentation_epoch.take(),
            ..production.clone()
        };
    }
    /// Includes publication receipts for image producers with no camera views.
    pub fn has_settlements(&self) -> bool {
        self.presentation_epoch
            .as_ref()
            .is_some_and(|epoch| !epoch.settlements.is_empty())
    }
    pub fn view_settlement(&self, view: crate::RenderViewId) -> Option<&ViewSettlement> {
        self.presentation_epoch
            .as_ref()?
            .settlements
            .iter()
            .find(|(id, _)| *id == view)
            .map(|(_, s)| s)
    }
    pub fn history_outcome(&self) -> Option<bool> {
        let mut result = Some(true);
        if let Some(epoch) = &self.presentation_epoch {
            for (_, s) in &epoch.settlements {
                match s.outcome() {
                    Some(false) => return Some(false),
                    None => result = None,
                    _ => {}
                }
            }
        }
        result
    }
    pub fn override_generation(&self) -> u64 {
        self.overrides.generation()
    }
    pub fn view_override<T: Send + Sync + 'static>(&self, id: crate::RenderViewId) -> Option<&T> {
        self.views
            .iter()
            .any(|view| view.id == id)
            .then(|| self.overrides.get(id))
            .flatten()
    }
    /// Call after the submission outcome is known. Stamping a packet precedes submission.
    pub fn finish_submission(&self, world: &mut nara_ecs::World, success: bool) -> bool {
        self.overrides.finish(world, success)
    }

    /// Device generation for submitted packets. Manual CPU preparation precedes device binding.
    pub fn window_generation(&self) -> Option<(u64, Option<u64>, u64)> {
        self.presentation_epoch.as_ref()?.window_generation
    }
    pub fn gpu_epoch(&self) -> Option<NonZeroU64> {
        self.presentation_epoch.as_ref()?.gpu_epoch
    }

    /// Bind owned feature data to this packet's producer, submission and physical size.
    pub fn freeze_feature<T>(&self, snapshot: T, gpu_epoch: u64) -> crate::FrozenFeatureFrame<T> {
        let generation = match self.source_generation.0 {
            RenderFrameSourceKind::Runtime(generation) => generation.get(),
            RenderFrameSourceKind::Independent(generation) => generation,
        };
        let extent = self.target.extent();
        crate::FrozenFeatureFrame::new(
            snapshot,
            self.frame_index,
            generation,
            self.submission_id.map_or(0, NonZeroU64::get),
            [extent.width, extent.height],
            gpu_epoch,
        )
    }

    /// Matches the destination and projection captured during pass preparation.
    #[must_use]
    pub fn matches_prepared(&self, other: &Self) -> bool {
        self.source_generation == other.source_generation
            && self.frame_index == other.frame_index
            && self.target == other.target
            && self.logical_target == other.logical_target
            && self.adapted_from_window == other.adapted_from_window
            && self.world_canvas == other.world_canvas
            && self.overrides == other.overrides
            && self.views == other.views
            && self
                .world_origin_offset
                .zip(other.world_origin_offset)
                .is_none_or(|(ours, theirs)| ours == theirs)
    }

    #[must_use]
    pub const fn presentation_stamp(&self) -> RenderPresentationStamp {
        RenderPresentationStamp {
            source_generation: self.source_generation,
            frame_index: self.frame_index,
            submission_id: self.submission_id,
        }
    }

    #[must_use]
    pub const fn source_generation(&self) -> RenderFrameSourceGeneration {
        self.source_generation
    }
    #[must_use]
    pub const fn frame_index(&self) -> u64 {
        self.frame_index
    }
    #[must_use]
    pub const fn target(&self) -> RenderFrameTarget {
        self.target
    }

    /// The registration captured for this image, if the image is managed by the runtime.
    #[must_use]
    pub const fn image_registration(&self) -> Option<&RenderImageRegistration> {
        self.image_registration.as_ref()
    }

    /// Mutably borrows the image registration captured for this packet.
    pub fn image_registration_mut(&mut self) -> &mut Option<RenderImageRegistration> {
        &mut self.image_registration
    }

    /// Returns the GPU lifetime attached when the packet was submitted.
    #[must_use]
    pub fn presentation_epoch(&self) -> Option<&PresentationEpoch> {
        self.presentation_epoch.as_ref()
    }

    /// Stamps the submission identity and retiring epoch when the renderer accepts the packet.
    pub fn set_submission(&mut self, submission_id: NonZeroU64, epoch: PresentationEpoch) {
        self.submission_id = Some(submission_id);
        self.presentation_epoch = Some(epoch);
    }
    /// The captured destination before any physical image-target adaptation.
    #[must_use]
    pub const fn logical_target(&self) -> RenderTarget {
        self.logical_target
    }

    /// Destination for temporal history, using the resolved source window after adaptation.
    #[must_use]
    pub fn temporal_target(&self) -> RenderTarget {
        self.logical_target.canonical(self.source_window())
    }

    /// The resolved source window, including after adapting its frame to an image.
    #[must_use]
    pub const fn source_window(&self) -> Option<WindowId> {
        match self.target {
            RenderFrameTarget::Window(window) => Some(window.id),
            RenderFrameTarget::Image(_) => match self.adapted_from_window {
                Some(WindowImage::Capture(id)) => Some(id),
                Some(WindowImage::Presentation(window)) => Some(window.id),
                None => None,
            },
        }
    }
    /// Returns the window whose geometry this packet can present.
    #[must_use]
    pub const fn presentation_window(&self) -> Option<RenderWindowPacket> {
        match (self.target, self.adapted_from_window) {
            (RenderFrameTarget::Window(window), _)
            | (_, Some(WindowImage::Presentation(window))) => Some(window),
            _ => None,
        }
    }

    /// Destination used by presented input and picking data.
    #[must_use]
    pub const fn presentation_target(&self) -> RenderTarget {
        match self.presentation_window() {
            Some(window) => RenderTarget::Window(window.id),
            None => self.target.logical_id(),
        }
    }

    #[must_use]
    pub fn views(&self) -> &[ExtractedView] {
        &self.views
    }

    /// Cameras whose contributions survive the final full-target clear.
    pub fn composited_views(&self) -> &[ExtractedView] {
        composited_views(&self.views)
    }

    pub fn shared_views(&self) -> Arc<[ExtractedView]> {
        Arc::clone(&self.views)
    }

    /// Filters this packet down to views routed to `pipeline`, preserving extraction indices.
    pub fn for_pipeline(
        &self,
        world: &nara_ecs::World,
        pipeline: crate::ViewPipelineId,
    ) -> std::borrow::Cow<'_, Self> {
        let owns = |view: &ExtractedView| view.pipeline(world) == pipeline;
        if self.views.iter().all(owns) {
            return std::borrow::Cow::Borrowed(self);
        }
        let (views, indices): (Vec<_>, Vec<_>) = self
            .views
            .iter()
            .copied()
            .enumerate()
            .filter(|(_, view)| owns(view))
            .map(|(index, view)| (view, self.extraction_view_index(index).unwrap()))
            .unzip();
        std::borrow::Cow::Owned(Self {
            views: views.into(),
            extraction_indices: Some(indices.into()),
            ..self.clone()
        })
    }

    /// Returns the packet-local index of a view selected from the extracted frame.
    #[must_use]
    pub fn local_view_index(&self, extraction_index: usize) -> Option<usize> {
        match &self.extraction_indices {
            Some(indices) => indices.binary_search(&extraction_index).ok(),
            None => (extraction_index < self.views.len()).then_some(extraction_index),
        }
    }

    /// Returns the index this packet-local view occupied in the shared extraction.
    #[must_use]
    pub fn extraction_view_index(&self, local_index: usize) -> Option<usize> {
        match &self.extraction_indices {
            Some(indices) => indices.get(local_index).copied(),
            None => (local_index < self.views.len()).then_some(local_index),
        }
    }

    /// Image destinations which are complete by the time this packet records its passes.
    #[must_use]
    pub fn image_inputs(&self) -> &[Handle<RenderImage2d>] {
        &self.image_inputs
    }

    /// The descriptor of an explicit or inferred producer, available before recording.
    #[must_use]
    pub fn image_input(&self, image: Handle<RenderImage2d>) -> Option<RenderImagePacket> {
        self.image_input_packets
            .iter()
            .copied()
            .find(|packet| packet.image() == image)
    }

    /// Attaches opaque recorded producer outputs for the renderer's consuming passes.
    pub fn set_recorded_images(&mut self, value: Arc<dyn Any + Send + Sync>) {
        self.recorded_images.0 = Some(value);
    }

    /// Borrows opaque recorded producer outputs attached by the renderer.
    #[must_use]
    pub fn recorded_images(&self) -> Option<&(dyn Any + Send + Sync)> {
        self.recorded_images.0.as_deref()
    }

    /// The descriptor of a producer requested by an explicit target dependency.
    #[must_use]
    pub fn explicit_image_input(&self, image: Handle<RenderImage2d>) -> Option<RenderImagePacket> {
        if !self.explicit_image_inputs.contains(&image) {
            return None;
        }
        self.image_input(image)
    }

    pub fn with_explicit_image_inputs(self, inputs: Vec<RenderImagePacket>) -> Self {
        let mut packet = self.with_image_inputs(inputs);
        packet.explicit_image_inputs = Arc::clone(&packet.image_inputs);
        packet
    }

    pub fn with_image_inputs(mut self, inputs: Vec<RenderImagePacket>) -> Self {
        self.image_inputs = inputs.iter().map(|input| input.image()).collect();
        self.image_input_packets = inputs.into();
        self
    }

    #[must_use]
    pub const fn post_process_mode(&self) -> PostProcessMode {
        match self.target {
            RenderFrameTarget::Window(_) => PostProcessMode::Inherit,
            RenderFrameTarget::Image(image) => image.post_process_mode(),
        }
    }
    #[must_use]
    pub const fn world_canvas(&self) -> Option<WorldCanvasFrame> {
        self.world_canvas
    }

    /// Identity frozen by Extract, or the explicit runtime index of a manual packet.
    #[must_use]
    pub const fn runtime_frame_identity(&self) -> Option<(RuntimeGeneration, u64)> {
        let Some(generation) = self.source_generation.runtime_generation() else {
            return None;
        };
        // The host may number redraws independently of the extracted real clock.
        let index = match self.captured_time {
            Some(time) => time.real().frame,
            None => self.frame_index,
        };
        Some((generation, index))
    }

    /// The frozen original Extract sample, unavailable for manually supplied views.
    ///
    /// Packet construction and target adaptation never sample current World clocks. The packet's
    /// frame index and source generation retain their existing render producer ownership.
    #[must_use]
    pub const fn captured_time(&self) -> Option<CapturedRenderTime> {
        self.captured_time
    }

    /// Original Extract clock, or the render input's World clock for manually supplied views.
    #[must_use]
    pub fn virtual_time(&self) -> Option<nara_app::VirtualTime> {
        self.captured_time
            .map(|time| time.virtual_time())
            .or(self.fallback_virtual_time)
    }

    /// Sets a fallback virtual clock when the packet was constructed outside Extract.
    pub fn set_fallback_virtual_time(&mut self, time: Option<nara_app::VirtualTime>) {
        self.fallback_virtual_time = time;
    }

    /// Absolute coordinate of the local origin used by the packet's 3D views.
    #[must_use]
    pub fn world_origin_offset(&self) -> [f64; 3] {
        self.world_origin_offset.unwrap_or_default()
    }

    /// Sets the basis of manually built views whose origin differs from the rendering world.
    #[must_use]
    pub fn with_world_origin_offset(mut self, offset: [f64; 3]) -> Self {
        self.world_origin_offset = Some(offset);
        self
    }

    /// Updates the local world origin basis stored on this packet.
    pub fn set_world_origin_offset(&mut self, offset: [f64; 3]) {
        self.world_origin_offset = Some(offset);
    }

    #[must_use]
    pub fn resolve_world_origin(&self, world: &nara_ecs::World) -> [f64; 3] {
        self.world_origin_offset.unwrap_or_else(|| {
            world
                .get_resource::<crate::view::RenderWorldOrigin>()
                .map_or([0.0; 3], |origin| (origin.0)(world))
        })
    }

    /// Clones this window frame for an image execution target of the same physical extent.
    /// The copy retains the logical target, views, canvas and captured time.
    ///
    /// Returns an error if this packet does not target a window or the image extent differs from
    /// the captured physical window extent, even when a fixed world canvas has a smaller extent.
    pub fn with_image_target(
        &self,
        target: RenderImagePacket,
    ) -> Result<RenderFramePacket, RenderFramePacketError> {
        let RenderFrameTarget::Window(window) = self.target else {
            return Err(RenderFramePacketError::ImageAdaptationRequiresWindowTarget);
        };
        let window_extent = Extent2d::new(
            window.resolution.physical_width,
            window.resolution.physical_height,
        )
        .ok_or(RenderFramePacketError::ImageTargetHasZeroExtent)?;
        if target.extent() != window_extent {
            return Err(RenderFramePacketError::ImageAdaptationExtentMismatch {
                window: window_extent,
                image: target.extent(),
            });
        }
        Ok(Self {
            target: RenderFrameTarget::Image(target),
            image_registration: None,
            presentation_epoch: None,
            adapted_from_window: Some(WindowImage::Capture(window.id)),
            submission_id: None,
            ..self.clone()
        })
    }
    /// Uses a same-sized image lease to present a logical window without an OS surface.
    pub fn with_window_backing(
        &self,
        image: RenderImagePacket,
    ) -> Result<Self, RenderFramePacketError> {
        let RenderFrameTarget::Window(window) = self.target else {
            return Err(RenderFramePacketError::ImageAdaptationRequiresWindowTarget);
        };
        let mut packet = self.with_image_target(image)?;
        packet.adapted_from_window = Some(WindowImage::Presentation(window));
        Ok(packet)
    }
}

/// Captures a window-space overlay after its composer has admitted the original window.
#[must_use]
pub fn build_window_overlay_frame_packet(
    generation: RuntimeGeneration,
    frame_index: u64,
    window: RenderWindowPacket,
    captured_time: Option<CapturedRenderTime>,
) -> Option<RenderFramePacket> {
    if window.resolution.is_zero_sized() {
        return None;
    }
    Some(RenderFramePacket {
        overrides: Default::default(),
        source_generation: RenderFrameSourceGeneration::runtime(generation),
        frame_index,
        submission_id: None,
        target: RenderFrameTarget::Window(window),
        image_registration: None,
        presentation_epoch: None,
        logical_target: RenderTarget::Window(window.id),
        adapted_from_window: None,
        views: Arc::default(),
        extraction_indices: None,
        image_inputs: Arc::default(),
        explicit_image_inputs: Arc::default(),
        image_input_packets: Arc::default(),
        recorded_images: RecordedFrameImages::default(),
        world_canvas: None,
        captured_time,
        fallback_virtual_time: None,
        world_origin_offset: None,
    })
}

/// Builds a frame for one window from its ordered views.
pub fn build_render_frame_packet<'a>(
    generation: RuntimeGeneration,
    frame_index: u64,
    primary_window_id: Option<WindowId>,
    windows: impl IntoIterator<Item = &'a Window>,
    views: &ExtractedViews,
) -> Result<Option<RenderFramePacket>, RenderFramePacketError> {
    build_render_frame_packet_with_world_canvas(
        generation,
        frame_index,
        primary_window_id,
        windows,
        views,
        None,
    )
}

/// Builds a window frame with an optional fixed world raster.
/// World viewports use the raster extent and the overlay uses the native window extent.
pub fn build_render_frame_packet_with_world_canvas<'a>(
    generation: RuntimeGeneration,
    frame_index: u64,
    primary_window_id: Option<WindowId>,
    windows: impl IntoIterator<Item = &'a Window>,
    views: &ExtractedViews,
    world_canvas: Option<WorldCanvas>,
) -> Result<Option<RenderFramePacket>, RenderFramePacketError> {
    build_render_frame_packet_for_source(
        RenderFrameSourceGeneration::runtime(generation),
        frame_index,
        primary_window_id,
        windows,
        views,
        None,
        world_canvas,
    )
}

pub fn build_render_frame_packet_for_source<'a>(
    source_generation: RenderFrameSourceGeneration,
    frame_index: u64,
    primary_window_id: Option<WindowId>,
    windows: impl IntoIterator<Item = &'a Window>,
    views: &ExtractedViews,
    image_target: Option<RenderImagePacket>,
    world_canvas: Option<WorldCanvas>,
) -> Result<Option<RenderFramePacket>, RenderFramePacketError> {
    let overrides = views.overrides.clone();
    let world_canvas = if views.captured_time().is_some() && image_target.is_none() {
        views.world_canvas()
    } else {
        world_canvas
    };
    let captured_time = views.captured_time();
    let world_origin_offset = views.world_origin_offset;
    let image_registration =
        image_target.and_then(|image| views.image_targets().registration(image));
    let views = views.as_slice();
    let Some(first) = views.first() else {
        return Ok(None);
    };
    validate_views(views)?;
    if views
        .iter()
        .any(|view| !targets_match(first.target, view.target, primary_window_id))
    {
        return Err(RenderFramePacketError::MixedRenderTargets);
    }
    let target = match first.target {
        RenderTarget::Image(image) => {
            let descriptor =
                image_target.ok_or(RenderFramePacketError::MissingImageTargetDescriptor)?;
            if descriptor.image() != image {
                return Err(RenderFramePacketError::ImageTargetMismatch);
            }
            RenderFrameTarget::Image(descriptor)
        }
        RenderTarget::PrimaryWindow | RenderTarget::Window(_) => {
            let mut windows = windows.into_iter();
            let Some(window) = windows.next() else {
                return Err(RenderFramePacketError::UnsupportedWindowCount { actual: 0 });
            };
            let additional = windows.count();
            if additional != 0 {
                return Err(RenderFramePacketError::UnsupportedWindowCount {
                    actual: additional.saturating_add(1),
                });
            }
            let window_id = first
                .target
                .window_id(primary_window_id)
                .expect("window target");
            if window.id != window_id {
                return Err(RenderFramePacketError::TargetWindowMismatch { window_id });
            }
            // A minimized window has no raster target even for explicit camera viewports.
            if window.resolution.is_zero_sized() {
                return Ok(None);
            }
            RenderFrameTarget::Window(RenderWindowPacket {
                id: window.id,
                resolution: window.resolution,
                present_mode: window.present_mode,
            })
        }
    };
    let world_canvas = validate_geometry(target, world_canvas, views)?;
    Ok(Some(RenderFramePacket {
        overrides,
        source_generation,
        frame_index,
        submission_id: None,
        target,
        image_registration,
        presentation_epoch: None,
        logical_target: first.target,
        adapted_from_window: None,
        views: Arc::from(views),
        extraction_indices: None,
        image_inputs: Arc::default(),
        explicit_image_inputs: Arc::default(),
        image_input_packets: Arc::default(),
        recorded_images: RecordedFrameImages::default(),
        world_canvas,
        captured_time,
        fallback_virtual_time: None,
        world_origin_offset,
    }))
}

fn validate_views(views: &[ExtractedView]) -> Result<(), RenderFramePacketError> {
    if views.len() > MAX_VIEWS_PER_TARGET {
        return Err(RenderFramePacketError::TooManyViews {
            actual: views.len(),
            maximum: MAX_VIEWS_PER_TARGET,
        });
    }
    for (index, view) in views.iter().enumerate() {
        if views[..index].iter().any(|previous| previous.id == view.id) {
            return Err(RenderFramePacketError::DuplicateViewId { id: view.id });
        }
    }
    if views.windows(2).any(|pair| {
        (pair[0].order, pair[0].camera_entity.to_bits())
            > (pair[1].order, pair[1].camera_entity.to_bits())
    }) {
        return Err(RenderFramePacketError::UnorderedViews);
    }
    if views.first().is_some_and(|first| {
        !matches!(
            first.load,
            ViewLoadOp::Clear(_) | ViewLoadOp::ClearViewport(_)
        )
    }) {
        return Err(RenderFramePacketError::UninitializedTarget);
    }
    Ok(())
}

fn validate_geometry(
    target: RenderFrameTarget,
    world_canvas: Option<WorldCanvas>,
    views: &[ExtractedView],
) -> Result<Option<WorldCanvasFrame>, RenderFramePacketError> {
    let world_canvas = match (world_canvas, target) {
        (Some(canvas), RenderFrameTarget::Window(window)) => Some(
            WorldCanvasFrame::new(canvas, window.resolution)
                .ok_or(RenderFramePacketError::InvalidWorldCanvasMapping)?,
        ),
        (Some(_), RenderFrameTarget::Image(_)) => {
            return Err(RenderFramePacketError::WorldCanvasRequiresWindowTarget);
        }
        (None, _) => None,
    };
    let extent = world_canvas.map_or_else(|| target.extent(), |canvas| canvas.extent());
    if views.iter().any(|view| {
        let viewport = view.viewport;
        viewport.extent().is_empty()
            || u64::from(viewport.physical_x) + u64::from(viewport.physical_width)
                > u64::from(extent.width)
            || u64::from(viewport.physical_y) + u64::from(viewport.physical_height)
                > u64::from(extent.height)
    }) {
        return Err(RenderFramePacketError::ViewportOutsideTarget);
    }
    Ok(world_canvas)
}

pub fn targets_match(left: RenderTarget, right: RenderTarget, primary: Option<WindowId>) -> bool {
    match (left, right) {
        (RenderTarget::Image(left), RenderTarget::Image(right)) => left == right,
        (RenderTarget::Image(_), _) | (_, RenderTarget::Image(_)) => false,
        _ => left.window_id(primary) == right.window_id(primary),
    }
}
