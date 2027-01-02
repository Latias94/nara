//! Post-processing, HDR compositing, and stock effects.

#[cfg(not(target_family = "wasm"))]
pub use super::readback::FrameReadback;

#[cfg(not(target_family = "wasm"))]
pub use super::renderer::ThreadPasses;
pub use super::renderer::{ExtractedPipelinedFrame, MaybeSend};
pub(super) mod bloom;
mod graded;
pub(super) mod pipeline;
use nara_render_settings::scene_effects;

use std::{any::Any, collections::HashMap};

use nara_asset::Handle;
use nara_ecs::{Entity, World};

use crate::{
    Extent2d, ExtractedView, RenderFramePacket, RenderTarget, RenderViewId, ViewportRect,
    WorldCanvasFrame,
    graph::{PassId, PassIndex, ResourceId},
    shader::PostProcessShaderAsset,
};

pub use super::cache::BindingCache;
use super::{
    GpuContext, GraphPass, PooledTextureDescriptor, RenderPassContext, RenderTargetView,
    WgpuRenderError, frame_graph::FrameGraph, premultiplied_clear_color,
};
use bloom::BloomPipelines;
use pipeline::PostProcessBindings;
pub use pipeline::{FullscreenPipeline, buffer_layout, create_fullscreen_pipeline};
use scene_effects::{finite_or, nonnegative, unit};

pub use nara_render_settings::{
    BloomMode, BloomSettings, ChromaticAberrationSettings, ColorGradingLut, ColorGradingLutError,
    ColorGradingSettings, FilmGrainSettings, FxaaSettings, HdrSettings, LensDistortionSettings,
    LutDomain, ScreenFadeSettings, SharpenSettings, ToneMapping, VignetteSettings,
};
pub(super) use scene_effects::CameraPostProcess;

#[cfg(not(target_family = "wasm"))]
pub type ProducerTransfer =
    fn(Box<dyn super::PersistentImageProducer>) -> Box<dyn super::PersistentImageProducer + Send>;

// Only the concrete pass can prove its erased value is safe to transfer.
#[cfg(not(target_family = "wasm"))]
pub type RenderPassTransfer = fn(Box<dyn super::RenderPass>) -> Box<dyn super::RenderPass + Send>;
#[cfg(not(target_family = "wasm"))]
pub type RenderViewPassTransfer =
    fn(Box<dyn super::RenderViewPass>) -> Box<dyn super::RenderViewPass + Send>;
#[cfg(not(target_family = "wasm"))]
pub type PostProcessPassTransfer = fn(Box<dyn PostProcessPass>) -> Box<dyn PostProcessPass + Send>;

/// Construct a transfer only for a concrete, thread-safe post-process pass.
#[cfg(not(target_family = "wasm"))]
pub fn transfer_post_process<T: PostProcessPass + Send>(
    pass: Box<dyn PostProcessPass>,
) -> Box<dyn PostProcessPass + Send> {
    let pass: Box<dyn Any> = pass;
    pass.downcast::<T>().expect("registered pass type")
}

/// Pass identifier for the stock color grading pass.
pub const COLOR_GRADING_PASS: PassId = PassId("nara.color_grading");
/// Pass identifier for the stock FXAA pass.
pub const FXAA_PASS: PassId = PassId("nara.fxaa");

/// Latest validation failure for one camera and fullscreen effect invocation.
#[derive(Clone, Debug)]
pub struct PostProcessShaderDiagnostic {
    pub target: RenderTarget,
    pub view: RenderViewId,
    pub camera: Entity,
    pub pass: PassId,
    pub stage: PostProcessStage,
    pub invocation: usize,
    pub shader: Option<Handle<PostProcessShaderAsset>>,
    pub error: WgpuRenderError,
}

/// Graph label for the resolved reverse-Z depth texture of a 3D view.
pub const DEPTH_LABEL: &str = "3d.depth";
/// Graph label for the view-space shading normals of a 3D view.
pub const NORMAL_LABEL: &str = "3d.normal";
/// Graph label for the motion-vector texture of a 3D view.
pub const VELOCITY_LABEL: &str = "3d.velocity";
/// Graph label for the opt-in selective bloom contribution mask (`R8Unorm`) of a 3D view.
pub const BLOOM_MASK_LABEL: &str = "3d.bloom_mask";
/// Extraction demand for 3D temporal antialiasing, including camera mip bias.
pub const TEMPORAL_AA_DEMAND: &str = "nara.post_process.temporal_aa";
/// Extraction demand for 3D velocity even when the camera has no manual velocity component.
pub const MOTION_VECTORS_DEMAND: &str = "nara.post_process.motion_vectors";

/// Where a registered effect runs relative to the scene composite.
///
/// All stages process the world raster in premultiplied linear RGBA. A fixed
/// world canvas is magnified and letterboxed only after the full effect chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PostProcessStage {
    /// Runs at a view pipeline's opaque color boundary, before transparent compositing.
    BeforeTransparent,
    /// Runs once after each selected view and its overlays, before the next view draws.
    /// Requires a view scope and reads attachments produced by that view.
    AfterView,
    /// Reads a camera's scene radiance after its overlays, before bloom and tone mapping.
    BeforeToneMapping,
    /// Reads a camera's scene radiance with bloom already added, before exposure and tone mapping.
    /// When bloom is disabled, this follows the `BeforeToneMapping` effects directly.
    AfterBloom,
    /// Reads the scene composite before the screen fade, final output, and screen overlays.
    AfterToneMapping,
}

/// Selects the world raster regions affected by a registered post-process pass.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PostProcessViewScope {
    /// Applies to every camera at HDR stages. At `AfterToneMapping` it runs once over the
    /// composed destination, or within the camera chain when one camera fills the raster.
    /// A target without views receives one invocation at stages that support target scope.
    #[default]
    Target,
    /// Run once per matching view in frame order, ignoring absent and duplicate IDs.
    Views(Vec<RenderViewId>),
}

impl PostProcessViewScope {
    pub(in crate::gpu) fn invocations<'a>(
        &'a self,
        frame: &'a RenderFramePacket,
    ) -> impl Iterator<Item = Option<usize>> + 'a {
        matches!(self, Self::Target)
            .then_some(None)
            .into_iter()
            .chain(
                frame
                    .views()
                    .iter()
                    .enumerate()
                    .filter_map(move |(index, view)| match self {
                        Self::Views(ids) if ids.contains(&view.id) => Some(Some(index)),
                        _ => None,
                    }),
            )
    }
}

/// One post-process invocation within the target or a selected camera.
#[derive(Clone, Copy, Debug)]
pub struct PostProcessInvocation<'a> {
    pub view: Option<&'a ExtractedView>,
    /// Zero-based position within this effect's invocations for the view or target.
    pub index: usize,
}

/// Per-submission inputs for effects that run once per target or camera. Pipelining
/// prepares the entire batch before recording. Busy targets can be skipped, so a
/// recording must select its own snapshot rather than consume the next in order.
pub struct PreparedViews<T>(Vec<(RenderTarget, Option<RenderViewId>, T)>);

impl<T> Default for PreparedViews<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> PreparedViews<T> {
    pub const fn new() -> Self {
        Self(Vec::new())
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }

    pub fn push(
        &mut self,
        frame: &RenderFramePacket,
        invocation: PostProcessInvocation<'_>,
        value: T,
    ) {
        self.0
            .push((frame.logical_target(), invocation.view.map(|v| v.id), value));
    }

    pub fn take(&mut self, context: &RenderPassContext<'_>) -> Result<T, WgpuRenderError> {
        let index = self
            .0
            .iter()
            .position(|(target, view, _)| {
                *target == context.frame.logical_target() && *view == context.active_view_id()
            })
            .ok_or(WgpuRenderError::InvalidTarget(
                "missing prepared post-process view",
            ))?;
        Ok(self.0.swap_remove(index).2)
    }
}

/// Processes a destination's world color in the ordered post-process graph.
///
/// Register through [`super::RenderPassRegistry::register_post_process`]. The graph binds the
/// previous color at read index 0 and a distinct output at write index 0, also exposed as
/// `RenderPassContext::target`. Both have the world raster's extent and linear scene format.
/// Write premultiplied linear RGBA using full-raster pixel coordinates. For a view-scoped
/// invocation, the renderer seeds an isolated output unless a full-target overwrite is declared. It composites
/// only that view's viewport back into the raster. Pixels outside the viewport retain their
/// exact values at this stage. The read-only color source covers the full raster, so taps can
/// extend past the viewport. Use [`RenderPassContext::active_viewport`] to clamp taps to
/// that region. Camera effects run on isolated layers and the renderer composites them in view order.
/// A pass can encode multiple GPU commands using its declared scratch textures,
/// available from write index 1 onward.
/// Use [`RenderPassContext::view_frame_context_3d`] with a view ID from the frame packet to read
/// camera and scene parameters published by a 3D view pass.
pub trait PostProcessPass: Any {
    /// The same admission result used to declare the active view's graph.
    fn resolved_view_plan(
        &self,
        context: &crate::gpu::RenderPassContext<'_>,
    ) -> Option<crate::gpu::ResolvedViewPlan> {
        context.resolved_view_plan()
    }

    fn history_hook(&mut self) -> Option<&mut dyn crate::gpu::HistoryHook> {
        None
    }

    /// Unclassified AfterView effects require a common raster until they declare their domain.
    fn render_domain(&self) -> Option<super::RenderDomain> {
        None
    }

    /// Capture immutable bindings for one pixel-local operation during graph planning.
    /// None is a fusion barrier. The scheduler supplies registration and invocation identity.
    fn composite_parameters(
        &self,
        _world: &World,
        _frame: &RenderFramePacket,
        _invocation: PostProcessInvocation<'_>,
    ) -> Option<super::CompositeParameters> {
        None
    }

    /// A pass can temporarily require host execution even when it has a transfer function.
    fn supports_pipelined_execution(&self) -> bool {
        #[cfg(not(target_family = "wasm"))]
        {
            self.pipelined_transfer().is_some()
        }
        #[cfg(target_family = "wasm")]
        {
            false
        }
    }

    /// Return a stable, type-checked conversion for this pass. The default keeps
    /// thread-affine extensions on the host even if they request pipelining.
    #[cfg(not(target_family = "wasm"))]
    fn pipelined_transfer(&self) -> Option<crate::gpu::post_process::PostProcessPassTransfer> {
        None
    }

    /// True only when every planned invocation replaces every pixel of the view.
    /// Conditional passes and extensions needing a preserved background keep the default.
    fn overwrites_viewport(&self) -> bool {
        false
    }

    /// Selects the destination or view IDs to process from the current world and packet.
    /// Dependency discovery and graph planning use the same captured scope.
    fn view_scope(&self, _world: &World, _frame: &RenderFramePacket) -> PostProcessViewScope {
        PostProcessViewScope::Target
    }

    /// Names required attachments published by views of this target. If a target does not
    /// produce every attachment, the effect is omitted. View-scoped effects require a writer
    /// in each selected view and read that view's attachment versions. Bindings start at read index 1.
    /// The renderer reads these labels after planning the effect for the destination.
    fn required_view_transients(&self) -> &[&'static str] {
        &[]
    }

    /// An optional attachment appended after the required reads when a view produces it.
    /// Check GraphPass::has_read before using its slot.
    fn optional_view_transient(&self) -> Option<&'static str> {
        None
    }

    /// Names renderer behaviors requested by a planned view effect, in addition to its textures.
    /// The view pass sees these alongside attachment labels during extraction.
    fn view_demands(&self) -> &'static [&'static str] {
        &[]
    }

    /// Declares an active effect and its ordered scratch textures for each invocation on this
    /// target. `None` skips this target. The extent is the entire world raster.
    /// Runs before commands are recorded or frame hooks run, using the current world and packet.
    /// Queue-writable `COPY_DST` textures stay exclusive within a submission. WebGPU forbids
    /// queue writes to `Depth32Float`, so encoder-ordered copies may alias across disjoint
    /// graph lifetimes.
    fn plan(
        &self,
        _world: &World,
        _frame: &RenderFramePacket,
        _extent: Extent2d,
        _device: &wgpu::Device,
    ) -> Result<Option<Vec<PooledTextureDescriptor>>, WgpuRenderError> {
        Ok(Some(Vec::new()))
    }

    /// Plans the effect with access to the current GPU and its host wake route.
    fn plan_with_gpu(
        &self,
        world: &World,
        frame: &RenderFramePacket,
        extent: Extent2d,
        gpu: &GpuContext,
    ) -> Result<Option<Vec<PooledTextureDescriptor>>, WgpuRenderError> {
        self.plan(world, frame, extent, gpu.device())
    }

    /// Number of ordered invocations for this scope. An ordinary effect runs once.
    fn invocation_count(&self, _world: &World, _view: Option<&ExtractedView>) -> usize {
        1
    }

    /// Plans one scoped invocation. Target effects can use the default target-wide planning hook.
    fn plan_resolved_view(
        &self,
        world: &World,
        frame: &RenderFramePacket,
        output: PooledTextureDescriptor,
        gpu: &GpuContext,
        invocation: PostProcessInvocation<'_>,
        _plan: Option<&super::ResolvedViewPlan>,
    ) -> Result<Option<Vec<PooledTextureDescriptor>>, WgpuRenderError> {
        self.plan_view_with_gpu(world, frame, output, gpu, invocation)
    }
    fn plan_view_with_gpu(
        &self,
        world: &World,
        frame: &RenderFramePacket,
        output: PooledTextureDescriptor,
        gpu: &GpuContext,
        _invocation: PostProcessInvocation<'_>,
    ) -> Result<Option<Vec<PooledTextureDescriptor>>, WgpuRenderError> {
        let extent = Extent2d {
            width: output.size.width,
            height: output.size.height,
        };
        self.plan_with_gpu(world, frame, extent, gpu)
    }

    /// Declares the ping-pong histories needed by an active invocation.
    fn history_textures(
        &self,
        _view: &crate::ExtractedView,
    ) -> Vec<(&'static str, PooledTextureDescriptor)> {
        Vec::new()
    }

    /// Ages planning state before dependency discovery, even if the batch fails validation.
    fn begin_planning(&mut self) {}

    /// Advances recording state once per submission, including skipped targets.
    fn begin_frame(&mut self) {}

    /// Captures data for the active target before each effect invocation.
    fn prepare(&mut self, _world: &World, _frame: &RenderFramePacket) {}

    /// Captures settings for the selected camera before encoding its invocation.
    /// Transferable effects must retain all targets, views and invocation indices
    /// until recording. The host prepares the whole batch before worker dispatch.
    fn prepare_view(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        _invocation: PostProcessInvocation<'_>,
    ) {
        self.prepare(world, frame);
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        pass: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError>;

    /// Select the snapshot captured by prepare_view for this invocation.
    fn record_invocation(
        &mut self,
        context: &mut RenderPassContext<'_>,
        pass: GraphPass<'_>,
        _invocation: usize,
    ) -> Result<(), WgpuRenderError> {
        self.record(context, pass)
    }

    /// Appends the latest shader or uniform validation diagnostics for this pass.
    fn collect_diagnostics(&self, _errors: &mut Vec<PostProcessShaderDiagnostic>) {}

    /// Discards results from a rejected submission.
    fn abort_frame(&mut self) {}

    /// Drops device-bound caches after a device error.
    fn clear_caches(&mut self) {}
}

#[derive(Hash, Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PostProcessStep {
    Graded {
        bloom: Option<BloomMode>,
        finish: CameraFinish,
    },
    FinishCamera(CameraFinish),
    Bloom(BloomStep),
    MergeBloom(BloomMode),
    Copy,
    MergeView {
        blend: bool,
    },
    Composite {
        bloom: Option<BloomMode>,
        finish: CameraFinish,
    },
    Output,
}

#[derive(Hash, Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BloomStep {
    Extract {
        mode: BloomMode,
        velocity: bool,
        bloom_mask: bool,
    },
    Horizontal,
    Vertical,
    Downsample {
        fine_mip: u32,
    },
    Upsample {
        fine_mip: u32,
    },
}

/// Format of the renderer's linear HDR scene attachment.
pub const HDR_SCENE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;

#[derive(Default)]
pub(super) struct SceneComposite {
    native: Option<NativePostProcess>,
    present: Option<PresentPass>,
}

impl SceneComposite {
    pub(super) const FORMAT: wgpu::TextureFormat = HDR_SCENE_FORMAT;

    pub(super) fn supports_fused_composite(limits: &wgpu::Limits) -> bool {
        super::composite_run::supports_fused_composite(limits)
    }

    pub(super) fn bloom_mip_steps(extent: Extent2d, radius: f32) -> u32 {
        bloom::mip_depth(extent, clamped_bloom_radius(extent, radius)).ceil() as u32
    }

    pub(super) fn declare_bloom(
        graph: &mut FrameGraph,
        scene: ResourceId,
        extent: Extent2d,
        after: &[PassIndex],
        bloom: (BloomSettings, bool),
        view: Option<usize>,
        aux: (Option<ResourceId>, Option<ResourceId>),
    ) -> ResourceId {
        bloom::declare(graph, scene, extent, after, bloom, view, aux)
    }

    pub(super) fn begin_frame(&mut self) {
        if let Some(present) = &mut self.present {
            present.frame = present.frame.saturating_add(1);
            present.sources.prune(present.frame);
        }
        if let Some(native) = &mut self.native {
            native.bindings.begin_frame();
            if let Some(graded) = &mut native.graded {
                graded.begin_frame();
            }
        }
    }

    pub(super) fn begin_target(&mut self) {
        if let Some(native) = &mut self.native {
            native.settings = None;
        }
    }

    pub(super) fn present_srgb(
        &mut self,
        context: &mut RenderPassContext<'_>,
        source: RenderTargetView<'_>,
        target: RenderTargetView<'_>,
    ) {
        let device = context.device;
        if self
            .present
            .as_ref()
            .is_some_and(|pass| &pass.device != device)
        {
            self.present = None;
        }
        let present = self.present.get_or_insert_with(|| PresentPass::new(device));
        let pipeline = present.pipelines.entry(target.format).or_insert_with(|| {
            FullscreenPipeline::new(
                device,
                &present.shader,
                &present.layout,
                target.format,
                "nara_present_srgb",
                ["vs_main", "fs_present"],
                None,
                context.pipeline_cache(),
            )
        });
        let source = present
            .sources
            .get_or_create(source.view, present.frame, || {
                pipeline::bind_unfiltered_texture(&present.texture, device, source.view)
            });
        pipeline.draw_to(context, target.view, &[source]);
        context.record_draw_calls(1);
    }

    pub(super) fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        step: PostProcessStep,
        pass: GraphPass<'_>,
        effects: Option<CameraPostProcess>,
        fusion: Option<&super::CompositeFusionPlan>,
    ) -> Result<(), WgpuRenderError> {
        let source = pass.read(0)?;
        let output = pass.write(0)?;
        let device = context.device;
        if self
            .native
            .as_ref()
            .is_some_and(|native| &native.device != device)
        {
            self.native = None;
        }
        let native = self
            .native
            .get_or_insert_with(|| NativePostProcess::new(device));
        if matches!(
            step,
            PostProcessStep::Copy | PostProcessStep::MergeView { .. }
        ) {
            let blend = matches!(step, PostProcessStep::MergeView { blend: true });
            native.copy(context, source.target, output.target, blend);
            return Ok(());
        }
        let view = context.active_view_id();
        let finish = match step {
            PostProcessStep::Composite { finish, .. }
            | PostProcessStep::Graded { finish, .. }
            | PostProcessStep::FinishCamera(finish) => finish,
            _ => CameraFinish::NONE,
        };
        let final_output = output.target.view == context.target.view;
        let options = CompositeOptions {
            format: output.target.format,
            final_output,
            finish,
        };
        let key = (view, options);
        if !matches!(step, PostProcessStep::Graded { .. })
            && native
                .settings
                .as_ref()
                .is_none_or(|(cached, _)| *cached != key)
        {
            native.settings = Some((
                key,
                TargetSettings::upload(
                    context,
                    &mut native.bindings,
                    source.target.extent,
                    effects.unwrap_or_default(),
                    options,
                )?,
            ));
        }
        if let PostProcessStep::Bloom(step) = step {
            let settings = &native
                .settings
                .as_ref()
                .expect("initialized post-process settings")
                .1;
            let (velocity, bloom_mask) = match step {
                BloomStep::Extract {
                    velocity,
                    bloom_mask,
                    ..
                } => {
                    let mut read_index = 1;
                    let vel = if velocity {
                        let texture = pass.read(read_index)?;
                        read_index += 1;
                        Some(texture)
                    } else {
                        None
                    };
                    let mask = if bloom_mask {
                        Some(pass.read(read_index)?)
                    } else {
                        None
                    };
                    (vel, mask)
                }
                _ => (None, None),
            };
            return native.bloom.record(
                context,
                &native.shader,
                &mut native.bindings,
                step,
                source,
                output,
                (velocity, bloom_mask),
                settings,
            );
        }
        if let PostProcessStep::Graded { bloom, .. } = step {
            let run = fusion.ok_or(WgpuRenderError::InvalidTarget("missing composite plan"))?;
            let bloom = bloom
                .map(|mode| bloom::result_view(context, &mut native.bindings, pass.read(1)?, mode))
                .transpose()?;
            let graded = match &mut native.graded {
                Some(graded) => graded,
                slot => slot.insert(graded::Graded::try_new(context.device)?),
            };
            return graded.draw(context, &mut native.bindings, run, pass, bloom);
        }
        let (kind, bloom) = match step {
            PostProcessStep::MergeBloom(mode) => (CompositeKind::Bloom, Some(mode)),
            PostProcessStep::Composite { bloom, .. } => (
                CompositeKind::Scene {
                    bloom: bloom.is_some(),
                },
                bloom,
            ),
            PostProcessStep::FinishCamera(_) => (CompositeKind::FinishCamera, None),
            PostProcessStep::Output => (CompositeKind::Output, None),
            _ => unreachable!(),
        };
        let bloom = bloom
            .map(|mode| bloom::bind_result(context, &mut native.bindings, pass.read(1)?, mode))
            .transpose()?;
        native.composite(context, source.target, output.target, kind, bloom.as_ref());
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum CompositeKind {
    Bloom,
    Scene { bloom: bool },
    FinishCamera,
    Output,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct CompositeOptions {
    format: wgpu::TextureFormat,
    final_output: bool,
    finish: CameraFinish,
}

#[derive(Hash, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(super) struct CameraFinish {
    pub(super) vignette: bool,
    pub(super) film_grain: bool,
    pub(super) fade: bool,
}

impl CameraFinish {
    pub(super) const NONE: Self = Self {
        vignette: false,
        film_grain: false,
        fade: false,
    };

    #[cfg(test)]
    pub(super) const ALL: Self = Self {
        vignette: true,
        film_grain: true,
        fade: true,
    };

    pub(super) const fn any(self) -> bool {
        self.vignette || self.film_grain || self.fade
    }
}

fn set_scissor(pass: &mut wgpu::RenderPass<'_>, viewport: ViewportRect) {
    pass.set_scissor_rect(
        viewport.physical_x,
        viewport.physical_y,
        viewport.physical_width,
        viewport.physical_height,
    );
}

/// Immutable UNORM presentation only loads texels from group zero.
struct PresentPass {
    device: wgpu::Device,
    texture: wgpu::BindGroupLayout,
    layout: wgpu::PipelineLayout,
    shader: wgpu::ShaderModule,
    pipelines: HashMap<wgpu::TextureFormat, FullscreenPipeline>,
    sources: BindingCache<wgpu::TextureView, wgpu::BindGroup>,
    frame: u64,
}

impl PresentPass {
    fn new(device: &wgpu::Device) -> Self {
        let texture = pipeline::unfiltered_layout(device);
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nara_present_srgb"),
            bind_group_layouts: &[Some(&texture)],
            immediate_size: 0,
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_present_srgb"),
            source: wgpu::ShaderSource::Wgsl(crate::shader::builtin::PRESENT_SRGB.into()),
        });
        Self {
            device: device.clone(),
            texture,
            layout,
            shader,
            pipelines: HashMap::new(),
            sources: BindingCache::default(),
            frame: 0,
        }
    }
}

struct NativePostProcess {
    device: wgpu::Device,
    shader: wgpu::ShaderModule,
    graded: Option<graded::Graded>,
    bloom: BloomPipelines,
    copies: HashMap<(wgpu::TextureFormat, bool), FullscreenPipeline>,
    composites: HashMap<(wgpu::TextureFormat, CompositeKind, bool), FullscreenPipeline>,
    bindings: PostProcessBindings,
    settings: Option<((Option<RenderViewId>, CompositeOptions), TargetSettings)>,
}

impl NativePostProcess {
    fn new(device: &wgpu::Device) -> Self {
        Self {
            device: device.clone(),
            shader: device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("nara_post_process"),
                source: wgpu::ShaderSource::Wgsl(crate::shader::builtin::POST_PROCESS.into()),
            }),
            graded: None,
            bloom: BloomPipelines::default(),
            copies: HashMap::new(),
            composites: HashMap::new(),
            bindings: PostProcessBindings::new(device),
            settings: None,
        }
    }

    fn copy(
        &mut self,
        context: &mut RenderPassContext<'_>,
        source: RenderTargetView<'_>,
        target: RenderTargetView<'_>,
        blend: bool,
    ) {
        let pipeline = self
            .copies
            .entry((target.format, blend))
            .or_insert_with(|| {
                FullscreenPipeline::new(
                    &self.device,
                    &self.shader,
                    &self.bindings.layouts.sample,
                    target.format,
                    "nara_post_copy",
                    ["vs_main", "fs_passthrough"],
                    blend.then_some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    context.pipeline_cache(),
                )
            });
        let source = self.bindings.texture(context, source.view);
        if let Some(viewport) = context.active_viewport() {
            let mut pass = pipeline.begin(context, target.view, wgpu::LoadOp::Load);
            set_scissor(&mut pass, viewport);
            pipeline.draw(&mut pass, &[&source]);
        } else {
            pipeline.draw_to(context, target.view, &[&source]);
        }
        context.record_draw_calls(1);
    }

    fn composite(
        &mut self,
        context: &mut RenderPassContext<'_>,
        scene: RenderTargetView<'_>,
        target: RenderTargetView<'_>,
        kind: CompositeKind,
        bloom: Option<&wgpu::BindGroup>,
    ) {
        let settings = &self
            .settings
            .as_ref()
            .expect("initialized post-process settings")
            .1;
        let exposure = match kind {
            CompositeKind::Scene { .. } => context
                .active_view_id()
                .and_then(|id| context.view_exposure(id))
                .cloned(),
            _ => None,
        };
        let scene = self.bindings.texture(context, scene.view);
        let exposure = exposure
            .as_ref()
            .map(|texture| self.bindings.unfiltered_texture(context, texture));
        let key = (target.format, kind, exposure.is_some());
        let pipeline = self.composites.entry(key).or_insert_with(|| {
            let fragment = match (kind, exposure.is_some()) {
                (CompositeKind::Bloom, _) => "fs_bloom_hdr",
                (CompositeKind::Scene { bloom: false }, false) => "fs_composite_world",
                (CompositeKind::Scene { bloom: false }, true) => "fs_exposure_world",
                (CompositeKind::Scene { bloom: true }, false) => "fs_composite_bloom_world",
                (CompositeKind::Scene { bloom: true }, true) => "fs_exposure_bloom_world",
                (CompositeKind::FinishCamera, _) => "fs_finish_camera",
                (CompositeKind::Output, _) => "fs_output",
            };
            let layouts = &self.bindings.layouts;
            let layout = if exposure.is_some() {
                &layouts.composite_exposure
            } else if bloom.is_some() {
                &layouts.composite_bloom
            } else {
                &layouts.with_settings
            };
            FullscreenPipeline::new(
                &self.device,
                &self.shader,
                layout,
                target.format,
                "nara_post_composite",
                ["vs_main", fragment],
                None,
                context.pipeline_cache(),
            )
        });
        let mut groups = [&scene, &settings.uniform, bloom.unwrap_or(&scene), &scene];
        let count = if let Some(exposure) = &exposure {
            groups[3] = exposure;
            4
        } else {
            2 + usize::from(bloom.is_some())
        };
        let canvas = (settings.values.final_output != 0)
            .then_some(settings.canvas)
            .flatten();
        let clear = canvas.map_or(wgpu::Color::TRANSPARENT, |_| settings.clear);
        let viewport = context.active_viewport();
        let mut pass = pipeline.begin(context, target.view, wgpu::LoadOp::Clear(clear));
        if canvas.is_none_or(|canvas| canvas.apply(&mut pass)) {
            if canvas.is_none()
                && let Some(viewport) = viewport
            {
                set_scissor(&mut pass, viewport);
            }
            pipeline.draw(&mut pass, &groups[..count]);
            drop(pass);
            context.record_draw_calls(1);
        }
    }
}

fn clamped_bloom_radius(scene: Extent2d, radius: f32) -> f32 {
    nonnegative(radius).min(scene.width.max(scene.height) as f32)
}

const HALF_FLOAT_MAX: f32 = nara_core::MAX_HALF_FLOAT;

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Settings {
    physical_rect: [f32; 4],
    view_rect: [f32; 4],
    fade: [f32; 4],
    bloom_threshold: f32,
    bloom_intensity: f32,
    bloom_radius: f32,
    vignette_intensity: f32,
    vignette_smoothness: f32,
    rgb_limit: f32,
    tone_mapping: u32,
    vignette_roundness: f32,
    sharpen_strength: f32,
    dither: u32,
    bloom_history: u32,
    bloom_velocity: u32,
    jitter_delta: [f32; 2],
    velocity_offset: [f32; 2],
    final_output: u32,
    finish_camera: u32,
    bloom_soft_knee: f32,
    linear_canvas: u32,
    motion_region: super::RegionUniform,
    lens_params: [f32; 4],
    ca_grain_params: [f32; 4],
    grain_size: f32,
    grain_seed: u32,
    has_bloom_mask: u32,
    _pad1: u32,
}

impl Settings {
    fn new(
        effects: CameraPostProcess,
        scene: Extent2d,
        physical_rect: [f32; 4],
        viewport: ViewportRect,
        format: wgpu::TextureFormat,
        frame_index: u64,
    ) -> Self {
        let fade = effects.fade.map_or([0.0; 4], |fade| {
            let a = scene_effects::opacity(fade);
            [
                unit(fade.color.r) * a,
                unit(fade.color.g) * a,
                unit(fade.color.b) * a,
                a,
            ]
        });
        let bloom = effects.bloom;
        let vignette = effects.vignette;
        let rgb_limit = match format.remove_srgb_suffix() {
            wgpu::TextureFormat::Rgba8Unorm
            | wgpu::TextureFormat::Bgra8Unorm
            | wgpu::TextureFormat::Rgb10a2Unorm
            | wgpu::TextureFormat::Rgba16Unorm => 1.0,
            _ => HALF_FLOAT_MAX,
        };
        let lens_params = effects
            .lens_distortion
            .map_or([0.0, 0.5, 0.5, 1.0], |lens| {
                [
                    finite_or(lens.intensity, 0.0).clamp(-1.0, 1.0),
                    finite_or(lens.center.x, 0.5).clamp(0.0, 1.0),
                    finite_or(lens.center.y, 0.5).clamp(0.0, 1.0),
                    finite_or(lens.scale, 1.0).clamp(0.25, 4.0),
                ]
            });
        let ca_intensity = effects
            .chromatic_aberration
            .map_or(0.0, |ca| unit(ca.intensity));
        let ca_start_offset = effects
            .chromatic_aberration
            .map_or(0.0, |ca| unit(ca.start_offset));
        let grain_intensity = effects
            .film_grain
            .map_or(0.0, |grain| unit(grain.intensity));
        let grain_response = effects.film_grain.map_or(0.8, |grain| unit(grain.response));
        let grain_size = effects.film_grain.map_or(1.0, |grain| {
            finite_or(grain.grain_size, 1.0).clamp(0.5, 4.0)
        });
        let grain_seed = effects.film_grain.map_or(0, |grain| {
            if grain.animated {
                frame_index as u32
            } else {
                0
            }
        });
        Self {
            physical_rect,
            view_rect: [
                viewport.physical_x,
                viewport.physical_y,
                viewport.physical_width,
                viewport.physical_height,
            ]
            .map(|pixel| pixel as f32),
            fade,
            bloom_threshold: bloom.map_or(0.0, |bloom| nonnegative(bloom.threshold)),
            bloom_intensity: bloom.map_or(0.0, |bloom| {
                super::CompositeBloom::sanitize(bloom.intensity)
            }),
            bloom_radius: bloom.map_or(0.0, |bloom| clamped_bloom_radius(scene, bloom.radius)),
            vignette_intensity: vignette.map_or(0.0, |vignette| unit(vignette.intensity)),
            vignette_smoothness: vignette.map_or(0.0, |vignette| unit(vignette.smoothness)),
            rgb_limit,
            tone_mapping: effects.tone_mapping as u32,
            vignette_roundness: vignette.map_or(0.0, |vignette| unit(vignette.roundness)),
            sharpen_strength: effects.sharpen_strength,
            dither: u32::from(matches!(
                format,
                wgpu::TextureFormat::Rgba8UnormSrgb | wgpu::TextureFormat::Bgra8UnormSrgb
            )),
            bloom_history: 0,
            bloom_velocity: 0,
            jitter_delta: [0.0; 2],
            velocity_offset: [0.0; 2],
            final_output: 0,
            finish_camera: 0,
            bloom_soft_knee: bloom.map_or(0.0, |bloom| {
                nonnegative(bloom.soft_knee).min(nonnegative(bloom.threshold))
            }),
            linear_canvas: 0,
            motion_region: bytemuck::Zeroable::zeroed(),
            lens_params,
            ca_grain_params: [
                ca_intensity,
                ca_start_offset,
                grain_intensity,
                grain_response,
            ],
            grain_size,
            grain_seed,
            has_bloom_mask: 0,
            _pad1: 0,
        }
    }
}

struct TargetSettings {
    values: Settings,
    uniform: wgpu::BindGroup,
    mip_depth: f32,
    canvas: Option<CanvasViewport>,
    clear: wgpu::Color,
}

impl TargetSettings {
    fn upload(
        context: &mut RenderPassContext<'_>,
        bindings: &mut PostProcessBindings,
        scene_extent: Extent2d,
        mut effects: CameraPostProcess,
        options: CompositeOptions,
    ) -> Result<Self, WgpuRenderError> {
        let target = context.target;
        let viewport = context
            .active_viewport()
            .or_else(|| ViewportRect::from_extent(scene_extent))
            .ok_or(WgpuRenderError::InvalidTarget("empty post-process extent"))?;
        let canvas = context.frame.world_canvas();
        let fit = canvas.map(CanvasViewport::new);
        let rect = CanvasViewport::target_edges(fit, target.extent);
        let clear = canvas.map_or(wgpu::Color::TRANSPARENT, |canvas| {
            premultiplied_clear_color(canvas.bar_color())
        });
        if !options.finish.vignette {
            effects.vignette = None;
        }
        if !options.finish.film_grain {
            effects.film_grain = None;
        }
        if !options.finish.fade {
            effects.fade = None;
        }
        let mut settings = Settings::new(
            effects,
            viewport.extent(),
            rect,
            viewport,
            options.format,
            context.frame.frame_index(),
        );
        settings.linear_canvas = u32::from(
            canvas.is_some_and(|c| c.canvas().sampling() == crate::DisplaySampling::Linear),
        );
        settings.final_output = u32::from(options.final_output);
        settings.finish_camera = u32::from(options.finish.any());
        let buffer = context.upload_buffer(
            "nara_post_process_settings",
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&settings),
        )?;
        let mip_depth = if effects
            .bloom
            .is_some_and(|bloom| bloom.mode == BloomMode::MipChain)
        {
            bloom::mip_depth(viewport.extent(), settings.bloom_radius)
        } else {
            0.0
        };
        Ok(Self {
            values: settings,
            uniform: bindings.uniform(context, &buffer),
            mip_depth,
            canvas: fit,
            clear,
        })
    }
}

/// The physical canvas rectangle and its covered pixel centers.
#[derive(Clone, Copy)]
pub struct CanvasViewport {
    edges: [f64; 4],
}

impl CanvasViewport {
    #[must_use]
    pub fn new(canvas: WorldCanvasFrame) -> Self {
        Self {
            edges: canvas.mapping().physical_edges(),
        }
    }

    #[must_use]
    pub fn edges(self) -> [f32; 4] {
        self.edges.map(|edge| edge as f32)
    }

    pub(super) fn target_edges(viewport: Option<Self>, extent: Extent2d) -> [f32; 4] {
        viewport.map_or(
            [0.0, 0.0, extent.width as f32, extent.height as f32],
            Self::edges,
        )
    }

    /// Sets the viewport and scissor when the fitted canvas covers at least one pixel.
    pub fn apply(self, pass: &mut wgpu::RenderPass<'_>) -> bool {
        // Draw the integer pixel centers covered by the fractional canvas rectangle.
        let [left, top, right, bottom] = self.edges.map(|edge| (edge - 0.5).ceil().max(0.0) as u32);
        if right <= left || bottom <= top {
            return false;
        }
        let width = right - left;
        let height = bottom - top;
        pass.set_viewport(
            left as f32,
            top as f32,
            width as f32,
            height as f32,
            0.0,
            1.0,
        );
        pass.set_scissor_rect(left, top, width, height);
        true
    }
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/post_process.rs"]
mod tests;
