//! Shared declarations for graph admission, history settlement and reconstruction.
#![forbid(unsafe_code)]

use super::{GpuEpoch, GraphTextureHandle, RenderBudgetPreset, SubmissionTicket};
use crate::{
    Extent2d, ImageRegion, RenderFrameSourceGeneration, RenderTarget, RenderViewId,
    TemporalSampling, ViewResolution,
};
pub use nara_render_settings::UpscalerRequest;
use nara_render_settings::ViewTemporalCuts;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReconstructionMode {
    Identity,
    Spatial,
    BuiltinTier0,
    BuiltinTier1,
    External(u64),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TemporalReset {
    pub geometry: bool,
    pub lighting: bool,
    pub upscaler: bool,
}

impl TemporalReset {
    pub const NONE: Self = Self {
        geometry: false,
        lighting: false,
        upscaler: false,
    };
    pub const UPSCALER_ONLY: Self = Self {
        upscaler: true,
        ..Self::NONE
    };
    pub const LIGHTING_AND_UPSCALER: Self = Self {
        lighting: true,
        ..Self::UPSCALER_ONLY
    };
    pub const ALL: Self = Self {
        geometry: true,
        ..Self::LIGHTING_AND_UPSCALER
    };

    pub fn between(previous: ViewTemporalCuts, current: ViewTemporalCuts) -> Self {
        if previous.geometry != current.geometry {
            Self::ALL
        } else if previous.lighting != current.lighting {
            Self::LIGHTING_AND_UPSCALER
        } else if previous.upscaler != current.upscaler {
            Self::UPSCALER_ONLY
        } else {
            Self::NONE
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ResolvedViewPlan {
    pub resolution: ViewResolution,
    pub sampling: TemporalSampling,
    pub reconstruction: ReconstructionMode,
    pub sample_count: u32,
    pub reset: TemporalReset,
    pub transaction: Option<HistoryTransactionHandle>,
}
impl ResolvedViewPlan {
    pub fn native(resolution: ViewResolution) -> Self {
        Self {
            resolution,
            sampling: TemporalSampling {
                current: crate::SamplingPoint {
                    resolution,
                    jitter_pixels: Default::default(),
                    phase_index: 0,
                    phase_count: 1,
                    mip_lod_bias: 0.,
                },
                previous: None,
            },
            reconstruction: ReconstructionMode::Identity,
            sample_count: 1,
            reset: TemporalReset::NONE,
            transaction: None,
        }
    }
}

/// A candidate before or after a single admission decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdmissionOutcome {
    pub reconstruction: ReconstructionMode,
    pub sample_count: u32,
    pub render_allocation: Extent2d,
    pub history: HistoryVersionPoolConfig,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FallbackReason {
    UnsupportedDevice,
    UnsupportedFormat,
    UnsupportedMsaa,
    TemporalDisabled,
    MotionDisabled,
    JitterDisabled,
    IncompatiblePass,
    BackendUnavailable,
    PrepareFailed,
    ByteBudget,
}

/// One ordered change made by admission, including changes outside the frozen outcome.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AdmissionStep {
    pub reason: FallbackReason,
    pub change: AdmissionChange,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AdmissionChange {
    Reconstruction {
        from: ReconstructionMode,
        to: ReconstructionMode,
    },
    Samples {
        from: u32,
        to: u32,
    },
    InFlight {
        from: u8,
        to: u8,
    },
    BloomRadius {
        from: f32,
        to: f32,
    },
    MaximumScale {
        from: f32,
        to: f32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedAdmissionReport {
    pub target: RenderTarget,
    pub resolution: ViewResolution,
    pub view_id: RenderViewId,
    pub requested: AdmissionOutcome,
    pub resolved: AdmissionOutcome,
    pub reason: Option<FallbackReason>,
    /// Physical submission charge including newly admitted history versions.
    pub bytes: u64,
    pub resident_peak_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RenderDomain {
    Render,
    Display,
}

/// Stable for a target registration. Scale, jitter and view order never identify a history.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TemporalViewId {
    pub epoch: GpuEpoch,
    pub source: RenderFrameSourceGeneration,
    pub target: RenderTarget,
    pub registration_generation: u64,
    pub view_id: RenderViewId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HistoryKey {
    pub view: TemporalViewId,
    pub slot: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HistoryTransactionId {
    pub epoch: GpuEpoch,
    pub serial: u64,
}

/// The issuer retains settlement authority and cross-target publication dependencies.
/// Passes only need the candidate identity and the predecessor they can sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HistoryTransactionHandle {
    pub(super) versions: u16,
    pub(super) id: HistoryTransactionId,
    pub(super) view: TemporalViewId,
    pub(super) speculative_parent: Option<HistoryTransactionId>,
}
impl HistoryTransactionHandle {
    pub fn version_count(self) -> usize {
        usize::from(self.versions)
    }
    pub fn id(self) -> HistoryTransactionId {
        self.id
    }
    pub fn view(self) -> TemporalViewId {
        self.view
    }
    pub fn speculative_parent(self) -> Option<HistoryTransactionId> {
        self.speculative_parent
    }
}

/// Aborted submissions still retain their leases until physical retirement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryTransactionState {
    Reserved,
    Recorded,
    Pending(SubmissionTicket),
    Committed(SubmissionTicket),
    Aborted(Option<SubmissionTicket>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryTransaction {
    pub(super) versions: u16,
    pub id: HistoryTransactionId,
    pub view: TemporalViewId,
    /// A speculative parent must commit first. Abort invalidates all descendants.
    pub speculative_parent: Option<HistoryTransactionId>,
    pub publish_dependencies: Vec<HistoryTransactionId>,
    pub state: HistoryTransactionState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HistoryVersionPoolConfig {
    pub max_in_flight: u8,
}
impl HistoryVersionPoolConfig {
    pub const fn for_preset(preset: RenderBudgetPreset) -> Self {
        Self {
            max_in_flight: match preset {
                RenderBudgetPreset::CompactTbdr | RenderBudgetPreset::BalancedUma => 1,
                RenderBudgetPreset::Desktop => 2,
            },
        }
    }
    /// One protected committed version plus one per pending candidate.
    pub const fn version_count(self) -> u16 {
        self.max_in_flight as u16 + 1
    }
}

/// A graph version paired with its own local sampling bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RegionTexture {
    pub texture: GraphTextureHandle,
    pub region: ImageRegion,
}

/// Initialize once per view. Subsequent writers load the previous SSA version and blend Max.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReactiveMaskWrite {
    ClearZero {
        output: RegionTexture,
    },
    LoadMax {
        previous: RegionTexture,
        output: RegionTexture,
    },
    ReduceMax {
        previous: RegionTexture,
        contribution: RegionTexture,
        output: RegionTexture,
    },
}

impl ReactiveMaskWrite {
    pub fn output(self) -> RegionTexture {
        match self {
            Self::ClearZero { output }
            | Self::LoadMax { output, .. }
            | Self::ReduceMax { output, .. } => output,
        }
    }
    pub fn previous(self) -> Option<RegionTexture> {
        match self {
            Self::ClearZero { .. } => None,
            Self::LoadMax { previous, .. } | Self::ReduceMax { previous, .. } => Some(previous),
        }
    }
    pub fn load(self) -> wgpu::LoadOp<wgpu::Color> {
        if self.previous().is_some() {
            wgpu::LoadOp::Load
        } else {
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
        }
    }
}
#[derive(Clone, Copy)]
pub struct ReconstructionSources {
    pub depth: RegionTexture,
    pub motion: RegionTexture,
    pub exposure: TemporalExposure,
    pub previous: Option<ReconstructionHistory>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ReconstructionHistory<T = RegionTexture> {
    pub color: T,
    pub depth: T,
    pub statistics: Option<T>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReconstructionHistoryBinding<T = RegionTexture> {
    Builtin {
        previous: Option<ReconstructionHistory<T>>,
        candidate: ReconstructionHistory<T>,
    },
    External,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TemporalExposure<T = RegionTexture> {
    pub scene_pre_exposure: f32,
    pub previous_pre_exposure: f32,
    pub display_exposure: Option<T>,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TemporalInputs<T = RegionTexture> {
    pub depth: T,
    pub motion: T,
    pub reactive: T,
    pub exposure: TemporalExposure<T>,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TemporalBinding<T = RegionTexture> {
    pub inputs: TemporalInputs<T>,
    pub history: ReconstructionHistoryBinding<T>,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Reconstruct<T = RegionTexture> {
    pub view: TemporalViewId,
    pub plan: ResolvedViewPlan,
    pub color: T,
    pub temporal: Option<TemporalBinding<T>>,
    pub output: T,
}
#[derive(Clone, Copy)]
pub struct ReconstructionTexture<'a> {
    pub allocation_id: Option<super::GpuAllocationId>,
    pub target: super::RenderTargetView<'a>,
    pub region: ImageRegion,
}
pub type ReconstructionBinding<'a> = Reconstruct<ReconstructionTexture<'a>>;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReconstructionRequirements {
    pub output: wgpu::TextureFormat,
    pub history: Option<ReconstructionHistory<wgpu::TextureFormat>>,
    pub usage: wgpu::TextureUsages,
}
/// Encoding access deliberately excludes submission and the enclosing pass context.
pub struct ReconstructionContext<'a> {
    pub device: &'a wgpu::Device,
    pub encoder: &'a mut wgpu::CommandEncoder,
    #[cfg(not(target_family = "wasm"))]
    pub native: Option<&'a mut dyn super::NativeReconstructionDispatcher>,
}
/// Restores a transferred kernel with its prepared camera snapshots and GPU cache intact.
#[cfg(not(target_family = "wasm"))]
pub type ThreadReconstruction = Box<dyn FnOnce() -> Box<dyn ReconstructionPass> + Send>;

/// A single device-local implementation dispatches the admitted mode per view.
pub trait ReconstructionPass: 'static {
    #[cfg(not(target_family = "wasm"))]
    fn supports_pipelined_execution(&self) -> bool {
        false
    }
    #[cfg(not(target_family = "wasm"))]
    fn into_thread_pass(self: Box<Self>) -> Option<ThreadReconstruction> {
        None
    }
    /// Freeze per-camera data after admission, including views with no display effects.
    fn prepare_views(
        &mut self,
        _world: &nara_ecs::World,
        _views: &mut dyn Iterator<Item = (&crate::ExtractedView, ResolvedViewPlan)>,
    ) {
    }
    fn abort_frame(&mut self) {}
    fn retire_views(&mut self, _matches: &dyn Fn(TemporalViewId) -> bool) {}
    fn requirements(
        &self,
        plan: &ResolvedViewPlan,
    ) -> Result<ReconstructionRequirements, super::WgpuRenderError>;
    fn record(
        &mut self,
        context: ReconstructionContext<'_>,
        binding: ReconstructionBinding<'_>,
    ) -> Result<(), super::WgpuRenderError>;
    fn history_hook(&mut self) -> Option<&mut dyn super::HistoryHook> {
        None
    }
    fn clear_caches(&mut self) {}
}

/// xy = stable current minus previous viewport UV (+Y down), z = predicted previous
/// log2 view depth, w = validity and surface class. Zero xy is valid stationary motion.
pub const TEMPORAL_VELOCITY_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
/// The matching read and write keys determine whether this step initializes or continues.
pub const REACTIVE_MASK: super::GraphResourceKey =
    super::GraphResourceKey::new("nara.temporal", "reactive");
pub const REACTIVE_MASK_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::R8Unorm;
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TemporalSurface {
    Invalid = 0,
    Geometry = 1,
    Sky = 2,
}

/// Matches ImageRegionUniform in core/region.wesl. Both lanes are 16-byte aligned.
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct RegionUniform {
    pub active_rect: [u32; 4],
    pub allocation: [u32; 4],
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("region cannot be sampled with f32 texel centers and signed coordinates: {0:?}")]
pub struct InvalidGpuRegion(pub ImageRegion);
impl TryFrom<ImageRegion> for RegionUniform {
    type Error = InvalidGpuRegion;
    fn try_from(region: ImageRegion) -> Result<Self, Self::Error> {
        let r = region.active;
        // Leave a fractional bit for the half-texel offset even at the far edge.
        if region.allocation.width.max(region.allocation.height) > 1 << 23
            || ImageRegion::new(r, region.allocation).is_none()
        {
            return Err(InvalidGpuRegion(region));
        }
        Ok(Self {
            active_rect: [
                r.physical_x,
                r.physical_y,
                r.physical_width,
                r.physical_height,
            ],
            allocation: [region.allocation.width, region.allocation.height, 0, 0],
        })
    }
}

pub(super) fn native_view_plan(
    packet: &crate::RenderFramePacket,
    id: RenderViewId,
) -> Option<ResolvedViewPlan> {
    let rect = packet.views().iter().find(|v| v.id == id)?.viewport;
    let extent = packet
        .world_canvas()
        .map_or(packet.target().extent(), |c| c.extent());
    crate::ViewResolution::native(rect, extent).map(ResolvedViewPlan::native)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn uniform_matches_two_wgsl_vec4u_lanes() {
        assert_eq!(size_of::<RegionUniform>(), 32);
        assert_eq!(align_of::<RegionUniform>(), 16);
        assert_eq!(std::mem::offset_of!(RegionUniform, allocation), 16);
        let region = ImageRegion::new(
            crate::ViewportRect::new(6, 7, 8, 9).unwrap(),
            Extent2d::new(16, 20).unwrap(),
        )
        .unwrap();
        assert_eq!(
            bytemuck::cast::<_, [u32; 8]>(RegionUniform::try_from(region).unwrap()),
            [6, 7, 8, 9, 16, 20, 0, 0]
        );
    }
    #[test]
    fn integer_region_can_exceed_gpu_precision() {
        let region = ImageRegion::new(
            crate::ViewportRect::new(u32::MAX - 1, 0, 1, 1).unwrap(),
            Extent2d::new(u32::MAX, 1).unwrap(),
        )
        .unwrap();
        assert_eq!(
            RegionUniform::try_from(region),
            Err(InvalidGpuRegion(region))
        );
    }
    #[test]
    fn reset_propagates_only_downstream() {
        let old = ViewTemporalCuts::default();
        for (current, expected) in [
            (old, TemporalReset::NONE),
            (
                ViewTemporalCuts {
                    geometry: Some(1),
                    ..old
                },
                TemporalReset::ALL,
            ),
            (
                ViewTemporalCuts {
                    lighting: Some(2),
                    ..old
                },
                TemporalReset::LIGHTING_AND_UPSCALER,
            ),
            (
                ViewTemporalCuts {
                    upscaler: Some(3),
                    ..old
                },
                TemporalReset::UPSCALER_ONLY,
            ),
        ] {
            assert_eq!(TemporalReset::between(old, current), expected);
            assert_eq!(TemporalReset::between(current, old), expected);
        }
    }
    #[test]
    fn committed_history_has_an_exclusive_version() {
        use RenderBudgetPreset::*;
        assert_eq!(
            [CompactTbdr, BalancedUma, Desktop]
                .map(|tier| HistoryVersionPoolConfig::for_preset(tier).version_count()),
            [2, 2, 3]
        );
    }
}
