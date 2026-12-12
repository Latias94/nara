//! Post-processing, HDR compositing, and stock effects.

mod bloom;
#[cfg(feature = "scene-3d")]
mod camera;
mod custom;
pub(super) mod effects;
pub(super) mod pipeline;
mod scene_effects;

use std::{any::Any, collections::HashMap};

use nara_ecs::{Resource, World};

use crate::{
    Extent2d, RenderFramePacket, RenderViewId, ViewportRect, WorldCanvasFrame,
    graph::{PassId, PassIndex, RenderGraph, ResourceId},
};

use super::{
    GpuContext, GraphPass, PooledTextureDescriptor, RenderPassContext, RenderTargetView,
    WgpuRenderError, frame_graph::FrameNode, premultiplied_clear_color,
};
use bloom::BloomPipelines;
use pipeline::{FullscreenPipeline, PostProcessBindings};
use scene_effects::{nonnegative, unit};

#[cfg(feature = "scene-3d")]
pub use crate::scene3d::{DepthOfFieldSettings, MotionBlurSettings, SsrSettings, TaaSettings};
#[cfg(feature = "scene-3d")]
pub use camera::{DepthOfFieldPass, MotionBlurPass, SsrPass, TaaPass};
pub use custom::{CustomPostProcess, CustomPostProcessError};
pub use effects::{
    ColorGrading, ColorGradingLut, ColorGradingSettings, Fxaa, FxaaSettings, LutDomain,
    OutlineSettings3d, SelectionOutline, Vignette,
};
pub use scene_effects::{BloomSettings, PostProcessSettings, ScreenFadeSettings, VignetteSettings};

/// Graph label for the resolved reverse-Z depth texture of a 3D view.
pub const DEPTH_LABEL: &str = "3d.depth";
/// Graph label for the view-space shading normals of a 3D view.
pub const NORMAL_LABEL: &str = "3d.normal";
/// Graph label for the motion-vector texture of a 3D view.
pub const VELOCITY_LABEL: &str = "3d.velocity";

/// Where a registered effect runs relative to the scene composite.
///
/// All stages process the world raster in premultiplied linear RGBA. A fixed
/// world canvas is magnified and letterboxed only after the full effect chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PostProcessStage {
    /// Runs once after each selected view and its overlays, before the next view draws.
    /// Requires a view scope and reads attachments produced by that view.
    AfterView,
    /// Reads scene radiance after the views and view overlays, before bloom and tone mapping.
    BeforeToneMapping,
    /// Reads scene radiance with bloom already added, before vignette, exposure and tone mapping.
    /// When bloom is disabled, this follows the `BeforeToneMapping` effects directly.
    AfterBloom,
    /// Reads the scene composite before the screen fade, final output, and screen overlays.
    AfterToneMapping,
}

/// Selects the world raster regions affected by a registered post-process pass.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PostProcessViewScope {
    /// Run once over the entire destination, including targets without views.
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

/// Processes a destination's world color in the ordered post-process graph.
///
/// Register through [`super::RenderPassRegistry::register_post_process`]. The graph binds the
/// previous color at read index 0 and a distinct output at write index 0, also exposed as
/// `RenderPassContext::target`. Both have the world raster's extent and `Rgba16Float` format.
/// Write premultiplied linear RGBA using full-raster pixel coordinates. For a view-scoped
/// invocation, the renderer seeds an isolated output with the previous color and composites
/// only that view's viewport back into the raster. Pixels outside the viewport retain their
/// exact values at this stage. The read-only color source covers the full raster, so taps can
/// sample across a viewport edge. Use [`RenderPassContext::active_viewport`] to clamp taps to
/// the selected region when needed. Overlapping viewports process the preceding result in
/// frame order, and the merged raster feeds subsequent stages.
/// A pass can encode multiple GPU commands using its declared scratch textures,
/// available from write index 1 onward.
/// Use [`RenderPassContext::view_3d_metadata`] with a view ID from the frame packet to read
/// camera and scene parameters published by a 3D view pass.
pub trait PostProcessPass: Any {
    /// Selects the destination or view IDs to process from the current world and packet.
    /// The renderer can query the scope during both dependency discovery and effect planning.
    fn view_scope(&self, _world: &World, _frame: &RenderFramePacket) -> PostProcessViewScope {
        PostProcessViewScope::Target
    }

    /// Names required attachments published by views of this target. If a target does not
    /// produce every attachment, the effect is omitted. View-scoped effects require a writer
    /// in each selected view. `AfterView` reads that view's versions. Other stages read the latest
    /// target-wide versions. Bindings start at read index 1.
    /// The renderer reads these labels after planning the effect for the destination.
    fn required_view_transients(&self) -> &[&'static str] {
        &[]
    }

    /// Declares an active effect and its ordered scratch textures for each invocation on this
    /// target. `None` skips this target. The extent is the entire world raster.
    /// Runs before commands are recorded or frame hooks run, using the current world and packet.
    /// Scratch with `COPY_DST` stays exclusive within the submission because queue writes run
    /// before the encoded passes.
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

    /// Advances renderer-local state once per submission, including skipped targets.
    fn begin_frame(&mut self) {}

    /// Captures data for the active target immediately before each effect invocation.
    fn prepare(&mut self, _world: &World, _frame: &RenderFramePacket) {}

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        pass: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError>;

    /// Discards results from a rejected submission.
    fn abort_frame(&mut self) {}

    /// Drops device-bound caches after a device error.
    fn clear_caches(&mut self) {}
}

/// Selects the scene-to-display mapping, independent of bloom.
///
/// [`super::RenderInput::capture`] selects AgX for 3D views when this resource is absent.
/// Insert [`Self::linear`] to opt out. Set the bloom filter on [`BloomSettings::mode`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Resource)]
pub struct HdrSettings {
    pub tone_mapping: ToneMapping,
}

impl HdrSettings {
    #[must_use]
    pub const fn linear() -> Self {
        Self {
            tone_mapping: ToneMapping::None,
        }
    }

    #[must_use]
    pub const fn agx() -> Self {
        Self {
            tone_mapping: ToneMapping::AgX,
        }
    }

    #[must_use]
    pub const fn aces() -> Self {
        Self {
            tone_mapping: ToneMapping::Aces,
        }
    }

    #[must_use]
    pub const fn needs_tone_mapping(self) -> bool {
        !matches!(self.tone_mapping, ToneMapping::None)
    }
}

/// Maps straight, scene-linear RGB to display-linear RGB before restoring alpha coverage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u32)]
pub enum ToneMapping {
    /// Preserves the scene's linear values up to the output range.
    #[default]
    None = 0,
    /// ACES fitted reference rendering and output transforms.
    Aces = 1,
    /// AgX base look with an analytical contrast fit.
    AgX = 2,
}

/// Selects the scratch attachments and blur filter for an enabled [`BloomSettings`] effect.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BloomMode {
    /// The stock 2D separable blur at half resolution.
    Classic,
    /// A multiscale blur using the mip levels of one half-resolution texture.
    #[default]
    MipChain,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PostProcessStep {
    Bloom(BloomStep),
    MergeBloom(BloomMode),
    Passthrough(Option<usize>),
    Composite(Option<BloomMode>, CompositeDestination),
    Output,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum CompositeDestination {
    Raster,
    Output,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BloomStep {
    Extract(BloomMode),
    Horizontal,
    Vertical,
    Downsample { fine_mip: u32 },
    Upsample { fine_mip: u32 },
}

#[derive(Default)]
pub(super) struct SceneComposite {
    native: Option<NativePostProcess>,
}

impl SceneComposite {
    pub(super) const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;

    /// The mip depth bucket used to reuse graphs across fractional radius changes.
    pub(super) fn bloom_mip_steps(extent: Extent2d, radius: f32) -> u32 {
        bloom::mip_depth(extent, clamped_bloom_radius(extent, radius)).ceil() as u32
    }

    pub(super) fn declare(
        graph: &mut RenderGraph<PooledTextureDescriptor, FrameNode>,
        scene: ResourceId,
        output: ResourceId,
        extent: Extent2d,
        after: &[PassIndex],
        bloom: Option<(BloomMode, f32)>,
        destination: CompositeDestination,
    ) {
        let mut reads = [scene; 2];
        let (read_count, composite_after) = if let Some((mode, radius)) = bloom {
            reads[1] = bloom::declare(graph, scene, extent, after, mode, radius);
            (2, &[][..])
        } else {
            (1, after)
        };
        graph.add_pass(
            PassId("nara.composite"),
            FrameNode::PostProcess(PostProcessStep::Composite(
                bloom.map(|(mode, _)| mode),
                destination,
            )),
            &reads[..read_count],
            &[output],
            composite_after,
        );
    }

    pub(super) fn declare_bloom_merge(
        graph: &mut RenderGraph<PooledTextureDescriptor, FrameNode>,
        scene: ResourceId,
        extent: Extent2d,
        after: &[PassIndex],
        (mode, radius): (BloomMode, f32),
    ) -> ResourceId {
        let bloom = bloom::declare(graph, scene, extent, after, mode, radius);
        let output = graph.transient(
            "post.bloom",
            PooledTextureDescriptor::target(extent, Self::FORMAT),
        );
        graph.add_pass(
            PassId("nara.bloom.composite"),
            FrameNode::PostProcess(PostProcessStep::MergeBloom(mode)),
            &[scene, bloom],
            &[output],
            &[],
        );
        output
    }

    /// Ages cached bindings once per submission, including frames that skip this pass.
    pub(super) fn begin_frame(&mut self) {
        if let Some(native) = &mut self.native {
            native.bindings.begin_frame();
        }
    }

    pub(super) fn begin_target(&mut self) {
        if let Some(native) = &mut self.native {
            native.target = None;
        }
    }

    pub(super) fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        step: PostProcessStep,
        pass: GraphPass<'_>,
        effects: PostProcessSettings,
        hdr: HdrSettings,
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
        if let PostProcessStep::Passthrough(view) = step {
            let viewport = view.map(|index| context.frame.views()[index].viewport);
            record_passthrough(context, native, source.target, output.target, viewport);
            return Ok(());
        }
        if native.target.is_none() {
            native.target = Some(TargetSettings::upload(
                context,
                &mut native.bindings,
                source.target.extent,
                effects,
                hdr,
            )?);
        }
        let (kind, mode) = match step {
            PostProcessStep::Bloom(step) => {
                return native.bloom.record(
                    context,
                    &native.shader,
                    &mut native.bindings,
                    step,
                    [source, output],
                    native
                        .target
                        .as_ref()
                        .expect("initialized post-process target"),
                );
            }
            PostProcessStep::MergeBloom(mode) => (CompositeKind::Bloom, Some(mode)),
            PostProcessStep::Composite(mode, destination) => (
                CompositeKind::Scene {
                    bloom: mode.is_some(),
                    destination,
                },
                mode,
            ),
            PostProcessStep::Output => (CompositeKind::Output, None),
            PostProcessStep::Passthrough(_) => unreachable!(),
        };
        let bloom = mode
            .map(|mode| bloom::bind_result(device, &mut native.bindings, pass.read(1)?, mode))
            .transpose()?;
        record_composite(
            context,
            native,
            source.target,
            output.target,
            kind,
            bloom.as_ref(),
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum CompositeKind {
    Bloom,
    Scene {
        bloom: bool,
        destination: CompositeDestination,
    },
    Output,
}

fn record_passthrough(
    context: &mut RenderPassContext<'_>,
    native: &mut NativePostProcess,
    source: RenderTargetView<'_>,
    target: RenderTargetView<'_>,
    viewport: Option<ViewportRect>,
) {
    let pipeline = native.passthrough.get_or_insert_with(|| {
        FullscreenPipeline::new(
            &native.device,
            &native.shader,
            &native.bindings.layouts.sample,
            SceneComposite::FORMAT,
            "nara_post_passthrough",
            ["vs_main", "fs_passthrough"],
            None,
        )
    });
    let source = native.bindings.texture(context.device, source.view);
    if let Some(viewport) = viewport {
        // Load the preceding color in place. The scissored draw never stores outside this view.
        let mut pass = pipeline.begin(context.encoder, target.view, wgpu::LoadOp::Load);
        let ViewportRect {
            physical_x: x,
            physical_y: y,
            physical_width: width,
            physical_height: height,
        } = viewport;
        pass.set_viewport(x as f32, y as f32, width as f32, height as f32, 0.0, 1.0);
        pass.set_scissor_rect(x, y, width, height);
        pipeline.draw(&mut pass, &[&source]);
    } else {
        pipeline.draw_to(context.encoder, target.view, &[&source]);
    }
    context.record_draw_calls(1);
}

fn record_composite(
    context: &mut RenderPassContext<'_>,
    native: &mut NativePostProcess,
    scene: RenderTargetView<'_>,
    target: RenderTargetView<'_>,
    kind: CompositeKind,
    bloom: Option<&wgpu::BindGroup>,
) -> Result<(), WgpuRenderError> {
    let settings = native
        .target
        .as_ref()
        .ok_or(WgpuRenderError::InvalidTarget(
            "missing post-process target settings",
        ))?;
    let device = context.device;
    let scene_extent = scene.extent;
    let scene = native.bindings.texture(device, scene.view);
    let (viewport, clear) = if matches!(
        kind,
        CompositeKind::Scene {
            destination: CompositeDestination::Raster,
            ..
        } | CompositeKind::Bloom
    ) {
        (None, wgpu::Color::TRANSPARENT)
    } else {
        (settings.viewport, settings.clear)
    };
    let rect = CanvasViewport::target_edges(viewport, target.extent);
    let mut regions = Vec::new();
    if matches!(kind, CompositeKind::Scene { .. })
        && context
            .frame
            .views()
            .iter()
            .any(|view| context.view_exposure(view.id).is_some())
    {
        for view in context.frame.views() {
            if matches!(view.load, crate::ViewLoadOp::Clear(_)) {
                // A full-target clear replaces all prior views' pixels on the shared HDR target.
                regions.clear();
            }
            let viewport = view.viewport;
            let [left, top, right, bottom] = rect;
            let x = |pixel| left + (right - left) * (pixel as f32 / scene_extent.width as f32);
            let y = |pixel| top + (bottom - top) * (pixel as f32 / scene_extent.height as f32);
            let edges = [
                x(viewport.physical_x),
                y(viewport.physical_y),
                x(viewport.physical_x + viewport.physical_width),
                y(viewport.physical_y + viewport.physical_height),
            ];
            let [x0, y0, x1, y1] = edges.map(|edge| (edge - 0.5).ceil().max(0.0) as u32);
            let x1 = x1.min(target.extent.width);
            let y1 = y1.min(target.extent.height);
            if x0 < x1 && y0 < y1 {
                let exposure = context
                    .view_exposure(view.id)
                    .map(|texture| native.bindings.unfiltered_texture(device, texture));
                // A `Load` view without its own exposure (e.g. transparent 2D HUD overlay)
                // preserves the underlying auto-exposed 3D viewport instead of resetting it to 1.0.
                if exposure.is_some() || !matches!(view.load, crate::ViewLoadOp::Load) {
                    regions.push(([x0, y0, x1 - x0, y1 - y0], exposure));
                }
            }
        }
    }
    let exposed = regions.iter().any(|(_, texture)| texture.is_some());
    for exposure in [Some(false), exposed.then_some(true)].into_iter().flatten() {
        let key = (target.format, kind, exposure);
        if !native.composites.contains_key(&key) {
            let pipeline = composite_pipeline(native, target.format, kind, exposure);
            native.composites.insert(key, pipeline);
        }
    }
    let composite = &native.composites[&(target.format, kind, false)];
    let mut pass = composite.begin(context.encoder, target.view, wgpu::LoadOp::Clear(clear));
    if viewport.is_none_or(|viewport| viewport.apply(&mut pass)) {
        let groups = [&scene, &settings.uniform, bloom.unwrap_or(&scene)];
        let base = &groups[..2 + usize::from(bloom.is_some())];
        composite.draw(&mut pass, base);
        for ([x, y, width, height], exposure) in &regions {
            pass.set_scissor_rect(*x, *y, *width, *height);
            if let Some(exposure) = exposure {
                native.composites[&(target.format, kind, true)]
                    .draw(&mut pass, &[groups[0], groups[1], groups[2], exposure]);
            } else {
                composite.draw(&mut pass, base);
            }
        }
        drop(pass);
        context.record_draw_calls(1 + regions.len());
    }
    Ok(())
}

fn composite_pipeline(
    native: &NativePostProcess,
    format: wgpu::TextureFormat,
    kind: CompositeKind,
    exposure: bool,
) -> FullscreenPipeline {
    let device = &native.device;
    let (standard, exposed) = match kind {
        CompositeKind::Bloom => ("fs_bloom_hdr", "fs_bloom_hdr"),
        CompositeKind::Scene { bloom, destination } => match (destination, bloom) {
            (CompositeDestination::Output, false) => ("fs_composite", "fs_exposure"),
            (CompositeDestination::Output, true) => ("fs_composite_bloom", "fs_exposure_bloom"),
            (CompositeDestination::Raster, false) => ("fs_composite_world", "fs_exposure_world"),
            (CompositeDestination::Raster, true) => {
                ("fs_composite_bloom_world", "fs_exposure_bloom_world")
            }
        },
        CompositeKind::Output => ("fs_output", "fs_output"),
    };
    let layout = match kind {
        CompositeKind::Bloom | CompositeKind::Scene { bloom: true, .. } => {
            &native.bindings.layouts.composite_bloom
        }
        _ => &native.bindings.layouts.with_settings,
    };
    FullscreenPipeline::new(
        device,
        &native.shader,
        if exposure {
            &native.bindings.layouts.composite_exposure
        } else {
            layout
        },
        format,
        "nara_post_composite",
        ["vs_main", if exposure { exposed } else { standard }],
        None,
    )
}

fn clamped_bloom_radius(scene: Extent2d, radius: f32) -> f32 {
    nonnegative(radius).min(scene.width.max(scene.height) as f32)
}

const HALF_FLOAT_MAX: f32 = 65_504.0;

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Settings {
    physical_rect: [f32; 4],
    fade: [f32; 4],
    bloom_threshold: f32,
    bloom_intensity: f32,
    bloom_radius: f32,
    vignette_intensity: f32,
    vignette_smoothness: f32,
    rgb_limit: f32,
    tone_mapping: u32,
    vignette_roundness: f32,
}

impl Settings {
    fn new(
        effects: PostProcessSettings,
        tone_mapping: ToneMapping,
        scene: Extent2d,
        physical_rect: [f32; 4],
        format: wgpu::TextureFormat,
    ) -> Self {
        let fade = effects.screen_fade.map_or([0.0; 4], |fade| {
            let a = fade.opacity();
            [
                unit(fade.color.r) * a,
                unit(fade.color.g) * a,
                unit(fade.color.b) * a,
                a,
            ]
        });
        let bloom = effects.bloom;
        let vignette = effects.vignette;
        // Float outputs can carry the headroom of the linear scene raster.
        let rgb_limit = match format.remove_srgb_suffix() {
            wgpu::TextureFormat::Rgba8Unorm
            | wgpu::TextureFormat::Bgra8Unorm
            | wgpu::TextureFormat::Rgb10a2Unorm
            | wgpu::TextureFormat::Rgba16Unorm => 1.0,
            _ => HALF_FLOAT_MAX,
        };
        Self {
            physical_rect,
            fade,
            bloom_threshold: bloom.map_or(0.0, |bloom| nonnegative(bloom.threshold)),
            bloom_intensity: bloom.map_or(0.0, |bloom| {
                nonnegative(bloom.intensity).min(HALF_FLOAT_MAX)
            }),
            bloom_radius: bloom.map_or(0.0, |bloom| clamped_bloom_radius(scene, bloom.radius)),
            vignette_intensity: vignette.map_or(0.0, |vignette| unit(vignette.intensity)),
            vignette_smoothness: vignette.map_or(0.0, |vignette| unit(vignette.smoothness)),
            rgb_limit,
            tone_mapping: tone_mapping as u32,
            vignette_roundness: vignette.map_or(0.0, |vignette| unit(vignette.roundness)),
        }
    }
}

struct TargetSettings {
    uniform: wgpu::BindGroup,
    mip_depth: f32,
    viewport: Option<CanvasViewport>,
    clear: wgpu::Color,
}

impl TargetSettings {
    fn upload(
        context: &mut RenderPassContext<'_>,
        bindings: &mut PostProcessBindings,
        scene_extent: Extent2d,
        effects: PostProcessSettings,
        hdr: HdrSettings,
    ) -> Result<Self, WgpuRenderError> {
        let target = context.target;
        if scene_extent.is_empty() || target.extent.is_empty() {
            return Err(WgpuRenderError::InvalidTarget("empty post-process extent"));
        }
        let canvas = context.frame.world_canvas();
        let viewport = canvas.map(CanvasViewport::new);
        let rect = CanvasViewport::target_edges(viewport, target.extent);
        let clear = canvas.map_or(wgpu::Color::TRANSPARENT, |canvas| {
            premultiplied_clear_color(canvas.bar_color())
        });
        let settings = Settings::new(effects, hdr.tone_mapping, scene_extent, rect, target.format);
        let buffer = context.upload_buffer(
            "nara_post_process_settings",
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&settings),
        )?;
        let mip_depth = if effects.has_bloom()
            && effects
                .bloom
                .is_some_and(|bloom| bloom.mode == BloomMode::MipChain)
        {
            bloom::mip_depth(scene_extent, settings.bloom_radius)
        } else {
            0.0
        };
        Ok(Self {
            uniform: bindings.uniform(context.device, &buffer),
            mip_depth,
            viewport,
            clear,
        })
    }
}

struct NativePostProcess {
    device: wgpu::Device,
    shader: wgpu::ShaderModule,
    bloom: BloomPipelines,
    passthrough: Option<FullscreenPipeline>,
    composites: HashMap<(wgpu::TextureFormat, CompositeKind, bool), FullscreenPipeline>,
    bindings: PostProcessBindings,
    target: Option<TargetSettings>,
}

impl NativePostProcess {
    fn new(device: &wgpu::Device) -> Self {
        Self {
            device: device.clone(),
            shader: device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("nara_post_process"),
                source: wgpu::ShaderSource::Wgsl(crate::shader::builtin::POST_PROCESS.into()),
            }),
            bloom: BloomPipelines::default(),
            passthrough: None,
            composites: HashMap::new(),
            bindings: PostProcessBindings::new(device),
            target: None,
        }
    }
}

/// The physical canvas rectangle and its covered pixel centers.
#[derive(Clone, Copy)]
pub struct CanvasViewport {
    edges: [f32; 4],
}

impl CanvasViewport {
    #[must_use]
    pub fn new(canvas: WorldCanvasFrame) -> Self {
        let mapping = canvas.mapping();
        let rect = mapping.content_rect();
        let scale = mapping.pixels_per_point();
        let min = rect.min.map(|point| point * scale);
        let max = rect.max.map(|point| point * scale);
        Self {
            edges: [min[0], min[1], max[0], max[1]],
        }
    }

    #[must_use]
    pub const fn edges(self) -> [f32; 4] {
        self.edges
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
