use std::sync::Arc;

use nara_ecs::World;
use nara_render_core::graph::{CompiledRenderGraph, PassId, RenderGraph, ResourceId};

#[cfg(not(feature = "sprite-render"))]
use crate::ViewLoadOp;
use crate::{
    ClearColor, Color, Extent2d, RenderFrame, RenderFramePacket, RenderFrameTarget,
    RenderImagePacket,
};
use nara_window::WindowId;

use super::{
    GpuContext, GpuFrameResources, PooledTextureDescriptor, PostProcess2d, RenderPassContext,
    RenderPassRegistry, RenderTargetView, TextureCache, TextureCacheStats, TextureLease,
    WgpuImageOutput, WgpuNativeWorkStats, WgpuRenderError, canvas::CanvasPipelines,
};
use nara_render_core::gpu::post_process::{
    BloomInput, BloomMode, HdrSettings, PostProcessInput, PostProcessPass, ToneMapping,
};

#[cfg(all(test, not(target_family = "wasm")))]
mod tests;

const SCENE_PASS: PassId = PassId("nara.scene");
const COMPOSITE_PASS: PassId = PassId("nara.composite");

const SCENE_COLOR: ResourceId = ResourceId("scene.color");
const LIGHT_LAYER: ResourceId = ResourceId("scene.light_layer");
const BLOOM_SCRATCH: [ResourceId; 2] = [ResourceId("bloom.a"), ResourceId("bloom.b")];
const COMPOSITED_COLOR: ResourceId = ResourceId("composited.color");
const MAX_SCENE_TARGETS: usize = 4;

/// Immutable CPU geometry and resource snapshots for a single destination.
#[derive(Clone)]
pub struct RenderInput {
    packet: RenderFramePacket,
    clear: Color,
    post_process: PostProcess2d,
    hdr: Option<HdrSettings>,
    #[cfg(feature = "sprite-render")]
    sprites: crate::sprite_render::SpriteBatches,
    #[cfg(feature = "sprite-render")]
    lighting: Option<crate::lighting::LightingSnapshot2d>,
}

impl RenderInput {
    /// Freezes the extracted frame after the game's render preparation schedules have run.
    pub fn capture(world: &World, packet: RenderFramePacket) -> Self {
        let post_process = world
            .get_resource::<PostProcess2d>()
            .copied()
            .unwrap_or_default();
        let has_3d = packet
            .views()
            .iter()
            .any(|view| view.mapping_3d().is_some());
        let hdr = world
            .get_resource::<HdrSettings>()
            .copied()
            .unwrap_or_else(|| {
                if has_3d {
                    HdrSettings {
                        tone_mapping: ToneMapping::Aces,
                        bloom: BloomMode::MipChain,
                    }
                } else {
                    HdrSettings::default()
                }
            });
        let needs_hdr = has_3d || hdr.needs_tone_mapping() || post_process.is_active();
        #[cfg(feature = "sprite-render")]
        let lighting = if packet
            .views()
            .iter()
            .any(|view| view.mapping_2d().is_some())
        {
            crate::lighting::capture_lighting_2d(world)
        } else {
            None
        };
        #[cfg(feature = "sprite-render")]
        let needs_hdr = needs_hdr || lighting.is_some();
        Self {
            clear: world
                .get_resource::<ClearColor>()
                .copied()
                .unwrap_or_default()
                .0,
            post_process,
            hdr: needs_hdr.then_some(hdr),
            #[cfg(feature = "sprite-render")]
            sprites: world
                .get_resource::<crate::sprite_render::SpriteBatches>()
                .cloned()
                .unwrap_or_default(),
            #[cfg(feature = "sprite-render")]
            lighting,
            packet,
        }
    }

    pub fn packet(&self) -> &RenderFramePacket {
        &self.packet
    }

    pub fn clear_color(&self) -> Color {
        self.clear
    }

    /// Returns the effects captured with this frame.
    #[must_use]
    pub const fn post_process(&self) -> PostProcess2d {
        self.post_process
    }

    #[cfg(feature = "sprite-render")]
    pub(super) fn lighting(&self) -> Option<&crate::lighting::LightingSnapshot2d> {
        self.lighting.as_ref()
    }

    #[cfg(feature = "sprite-render")]
    pub fn sprite_batches(
        &self,
    ) -> impl Iterator<Item = &crate::sprite_render::batching::SpriteBatch> {
        self.indexed_sprite_batches().map(|(_, batch)| batch)
    }

    #[cfg(feature = "sprite-render")]
    pub(super) fn indexed_sprite_batches(
        &self,
    ) -> impl Iterator<Item = (usize, &crate::sprite_render::batching::SpriteBatch)> {
        self.sprites
            .as_slice()
            .iter()
            .filter_map(|batch| Some((self.packet.local_view_index(batch.view_index)?, batch)))
    }
}

/// Facts returned after successfully submitting the frame.
pub struct RenderReport {
    pub submission: wgpu::SubmissionIndex,
    pub work: WgpuNativeWorkStats,
}

/// Outputs produced together by one GPU submission, in target dependency order.
pub struct RenderFrameOutput {
    pub report: RenderReport,
    pub images: Vec<(RenderImagePacket, WgpuImageOutput)>,
}

/// Executes ordered scene views, compositing, and overlays into window or image targets.
pub struct Renderer {
    context: GpuContext,
    #[cfg(feature = "gpu-timestamps")]
    timing: Option<super::GpuTimestampProfiler>,
    error_cursor: u64,
    targets: TextureCache,
    resources: GpuFrameResources,
    canvas: CanvasPipelines,
    post_process: PostProcessPass,
    plans: Vec<(
        FramePlanKey,
        Arc<CompiledRenderGraph<PooledTextureDescriptor>>,
    )>,
    #[cfg(feature = "sprite-render")]
    scene: super::SpriteTilePass,
    passes: RenderPassRegistry,
}

impl Renderer {
    pub fn new(context: GpuContext) -> Self {
        let resources = GpuFrameResources::new(context.device());
        Self {
            #[cfg(feature = "gpu-timestamps")]
            timing: super::GpuTimestampProfiler::new(&context),
            context,
            error_cursor: 0,
            targets: TextureCache::default(),
            resources,
            canvas: CanvasPipelines::default(),
            post_process: PostProcessPass::default(),
            plans: Vec::new(),
            #[cfg(feature = "sprite-render")]
            scene: super::SpriteTilePass::default(),
            passes: RenderPassRegistry::default(),
        }
    }

    pub fn context(&self) -> &GpuContext {
        &self.context
    }

    pub fn texture_cache_stats(&self) -> TextureCacheStats {
        self.targets.stats()
    }

    pub fn passes(&self) -> &RenderPassRegistry {
        &self.passes
    }

    pub fn passes_mut(&mut self) -> &mut RenderPassRegistry {
        &mut self.passes
    }

    pub fn check_errors(&mut self) -> Result<(), WgpuRenderError> {
        self.poll_gpu().map(|_| ())
    }

    /// Services completion callbacks and returns any recorded device error without waiting.
    pub fn poll_gpu(&mut self) -> Result<wgpu::PollStatus, WgpuRenderError> {
        let polled = self.context.device().poll(wgpu::PollType::Poll);
        #[cfg(feature = "gpu-timestamps")]
        if let Some(timing) = &mut self.timing {
            timing.collect();
        }
        let result = self
            .context
            .check_signal(&mut self.error_cursor)
            .and_then(|()| polled.map_err(|error| WgpuRenderError::Device(error.to_string())));
        if result.is_err() {
            self.discard_caches();
        }
        result
    }

    #[cfg(feature = "gpu-timestamps")]
    pub fn latest_gpu_timing(&self) -> Option<super::GpuFrameTiming> {
        self.timing.as_ref()?.latest()
    }

    fn discard_caches(&mut self) {
        self.targets = TextureCache::default();
        self.resources = GpuFrameResources::new(self.context.device());
        self.canvas = CanvasPipelines::default();
        self.post_process = PostProcessPass::default();
        #[cfg(feature = "sprite-render")]
        {
            self.scene = super::SpriteTilePass::default();
        }
        self.passes.clear_caches();
    }

    /// Draws into an already acquired attachment. The caller owns presenting it.
    pub fn render_to_view(
        &mut self,
        frame: &RenderInput,
        target: RenderTargetView<'_>,
    ) -> Result<RenderReport, WgpuRenderError> {
        self.validate_extent(frame, target.extent)?;
        self.check_errors()?;
        let mut work = WgpuNativeWorkStats::default();
        let (plan, scene_targets) = self.prepare_frame(frame, false, &mut work)?;
        self.submit(
            &[RenderJob {
                frame,
                target,
                plan,
                scene_targets,
            }],
            &[],
            None,
            work,
        )
    }

    /// Draws into a leased sRGB image for sampling on the same queue.
    /// Returns [`WgpuRenderError::TargetsBusy`] while every pooled target is retained by the GPU
    /// or a caller.
    pub fn render_to_image(
        &mut self,
        frame: &RenderInput,
    ) -> Result<(WgpuImageOutput, RenderReport), WgpuRenderError> {
        let RenderFrameTarget::Image(image) = frame.packet.target() else {
            return Err(WgpuRenderError::InvalidTarget(
                "offscreen rendering requires an image packet",
            ));
        };
        let extent = image.extent();
        self.validate_extent(frame, extent)?;
        self.check_errors()?;

        let mut work = WgpuNativeWorkStats::default();
        let (plan, scene_targets) = self.prepare_frame(frame, true, &mut work)?;
        let lease = self.targets.acquire(
            &self.context,
            PooledTextureDescriptor::target(extent, WgpuImageOutput::FORMAT),
            &mut work,
        )?;
        let images = [(image, WgpuImageOutput::new(Arc::clone(&lease))?)];
        let rendered = self.submit(
            &[RenderJob {
                frame,
                target: lease.target(),
                plan,
                scene_targets,
            }],
            &images,
            None,
            work,
        );
        match rendered {
            Ok(report) => {
                let [(_, output)] = images;
                Ok((output, report))
            }
            Err(error) => {
                lease.discard();
                Err(error)
            }
        }
    }

    /// Encodes every destination into one submission. Windows are presented by the caller.
    pub fn render_frame(
        &mut self,
        world: &World,
        frame: &RenderFrame,
        windows: &[(WindowId, RenderTargetView<'_>)],
    ) -> Result<RenderFrameOutput, WgpuRenderError> {
        self.check_errors()?;
        let inputs: Vec<_> = frame
            .packets()
            .iter()
            .cloned()
            .map(|packet| RenderInput::capture(world, packet))
            .collect();
        let mut prepared = Vec::with_capacity(inputs.len());
        let mut image_packets = Vec::new();
        let mut scratch = Vec::new();
        for input in &inputs {
            let (window, extent) = match input.packet().target() {
                RenderFrameTarget::Window(window) => {
                    let target = windows
                        .iter()
                        .find(|(id, _)| *id == window.id)
                        .map(|(_, target)| *target)
                        .ok_or(WgpuRenderError::InvalidTarget(
                            "missing window attachment for frame",
                        ))?;
                    (Some(target), target.extent)
                }
                RenderFrameTarget::Image(image) => {
                    image_packets.push(image);
                    (None, image.extent())
                }
            };
            self.validate_extent(input, extent)?;
            let plan = self.compile_frame_plan(input)?;
            let mut slots = [None; MAX_SCENE_TARGETS];
            for (index, &descriptor) in plan.slot_descriptors().iter().enumerate() {
                let slot = scratch
                    .iter()
                    .enumerate()
                    .position(|(slot, entry)| *entry == descriptor && !slots.contains(&Some(slot)))
                    .unwrap_or_else(|| {
                        scratch.push(descriptor);
                        scratch.len() - 1
                    });
                slots[index] = Some(slot);
            }
            prepared.push((window, plan, slots));
        }

        let required = image_packets.len() + scratch.len();
        if required > TextureCache::MAX_ACTIVE {
            return Err(WgpuRenderError::Capacity("render frame texture leases"));
        }
        self.targets.check_available(required)?;
        let mut work = WgpuNativeWorkStats::default();
        let scratch = scratch
            .into_iter()
            .map(|descriptor| self.targets.acquire(&self.context, descriptor, &mut work))
            .collect::<Result<Vec<_>, _>>()?;
        let image_leases = image_packets
            .iter()
            .map(|image| {
                self.targets.acquire(
                    &self.context,
                    PooledTextureDescriptor::target(image.extent(), WgpuImageOutput::FORMAT),
                    &mut work,
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        let images = image_packets
            .into_iter()
            .zip(&image_leases)
            .map(|(packet, lease)| Ok((packet, WgpuImageOutput::new(Arc::clone(lease))?)))
            .collect::<Result<Vec<_>, WgpuRenderError>>()?;
        let mut image_targets = image_leases.iter();
        let jobs: Vec<_> = inputs
            .iter()
            .zip(prepared)
            .map(|(frame, (window, plan, slots))| {
                let target = window.unwrap_or_else(|| {
                    image_targets
                        .next()
                        .expect("image attachment was leased")
                        .target()
                });
                let scene_targets =
                    SceneTargets(slots.map(|slot| slot.map(|slot| Arc::clone(&scratch[slot]))));
                RenderJob {
                    frame,
                    target,
                    plan,
                    scene_targets,
                }
            })
            .collect();
        let result = self.submit(&jobs, &images, Some(world), work);
        if result.is_err() {
            for lease in &image_leases {
                lease.discard();
            }
        }
        Ok(RenderFrameOutput {
            report: result?,
            images,
        })
    }

    fn validate_extent(
        &self,
        frame: &RenderInput,
        target: Extent2d,
    ) -> Result<(), WgpuRenderError> {
        if target.is_empty() || frame.packet.target().extent() != target {
            return Err(WgpuRenderError::InvalidTarget(
                "attachment extent differs from the extracted frame",
            ));
        }
        let extent_limit = self.context.device().limits().max_texture_dimension_2d;
        let too_large =
            |extent: Extent2d| extent.width > extent_limit || extent.height > extent_limit;
        if too_large(target)
            || frame
                .packet
                .world_canvas()
                .is_some_and(|canvas| too_large(canvas.extent()))
        {
            return Err(WgpuRenderError::Capacity("scene attachment size"));
        }
        Ok(())
    }

    fn prepare_frame(
        &mut self,
        frame: &RenderInput,
        image_output: bool,
        work: &mut WgpuNativeWorkStats,
    ) -> Result<
        (
            Arc<CompiledRenderGraph<PooledTextureDescriptor>>,
            SceneTargets,
        ),
        WgpuRenderError,
    > {
        let plan = self.compile_frame_plan(frame)?;
        self.targets
            .check_available(plan.slot_descriptors().len() + usize::from(image_output))?;
        let mut leases = std::array::from_fn(|_| None);
        for (slot, &descriptor) in leases.iter_mut().zip(plan.slot_descriptors()) {
            *slot = Some(self.targets.acquire(&self.context, descriptor, work)?);
        }
        Ok((plan, SceneTargets(leases)))
    }

    fn compile_frame_plan(
        &mut self,
        frame: &RenderInput,
    ) -> Result<Arc<CompiledRenderGraph<PooledTextureDescriptor>>, WgpuRenderError> {
        let canvas = frame.packet.world_canvas();
        #[cfg(feature = "sprite-render")]
        let lighting = frame.lighting().is_some();
        #[cfg(not(feature = "sprite-render"))]
        let lighting = false;
        let key = FramePlanKey {
            extent: canvas.map_or(frame.packet.target().extent(), |canvas| canvas.extent()),
            canvas: canvas.is_some(),
            hdr: frame.hdr.is_some(),
            lighting,
            bloom: frame
                .hdr
                .filter(|_| frame.post_process.has_bloom())
                .map(|hdr| hdr.bloom),
        };
        if let Some((_, graph)) = self.plans.iter().find(|(previous, graph)| {
            *previous == key
                && graph.pass_order()[1 + usize::from(key.canvas || key.hdr)..]
                    .iter()
                    .copied()
                    .eq(self.passes.overlay_ids())
        }) {
            return Ok(Arc::clone(graph));
        }
        if self.plans.len() == 8 {
            self.plans.remove(0);
        }
        let graph = Arc::new(key.compile(&self.passes)?);
        self.plans.push((key, Arc::clone(&graph)));
        Ok(graph)
    }

    fn encode(
        &mut self,
        job: &RenderJob<'_>,
        images: &[(RenderImagePacket, WgpuImageOutput)],
        encoder: &mut wgpu::CommandEncoder,
        work: &mut WgpuNativeWorkStats,
    ) -> Result<(), WgpuRenderError> {
        let RenderJob {
            frame,
            target,
            plan,
            scene_targets,
        } = job;
        let target = *target;
        let lease = |id| {
            plan.slot(id)
                .and_then(|slot| scene_targets.0[slot].as_deref())
        };
        let attachment = |id| lease(id).map(TextureLease::target);
        let scene_target = attachment(SCENE_COLOR).unwrap_or(target);
        let mut context = RenderPassContext::new(
            &self.context,
            encoder,
            scene_target,
            frame.packet(),
            work,
            &mut self.resources,
        )
        .with_frame_images(images);

        for pass in plan.pass_order() {
            context.target = if *pass == SCENE_PASS {
                scene_target
            } else {
                target
            };
            match *pass {
                SCENE_PASS => {
                    #[cfg(feature = "sprite-render")]
                    self.scene.execute(
                        &mut context,
                        frame,
                        &mut self.passes,
                        attachment(LIGHT_LAYER),
                    )?;
                    #[cfg(not(feature = "sprite-render"))]
                    {
                        let views = frame.packet.views();
                        if views.is_empty() {
                            context.clear(frame.clear);
                        }
                        for view in views {
                            if view.mapping_2d().is_none() {
                                self.passes.execute_view(&mut context, view)?;
                            } else if let ViewLoadOp::Clear(clear) = view.load {
                                context.clear(clear);
                            }
                        }
                    }
                }
                COMPOSITE_PASS => {
                    if let Some(hdr) = frame.hdr {
                        let bloom = match hdr.bloom {
                            BloomMode::Classic => attachment(BLOOM_SCRATCH[0])
                                .zip(attachment(BLOOM_SCRATCH[1]))
                                .map(|(a, b)| BloomInput::Classic([a, b])),
                            BloomMode::MipChain => lease(BLOOM_SCRATCH[0])
                                .and_then(TextureLease::texture)
                                .map(BloomInput::MipChain),
                        };
                        let input = PostProcessInput {
                            scene: scene_target,
                            bloom,
                        };
                        self.post_process.execute(
                            &mut context,
                            input,
                            frame.post_process(),
                            hdr,
                        )?;
                    } else if let Some(canvas) = frame.packet.world_canvas() {
                        self.canvas
                            .composite(&mut context, scene_target.view, canvas)?;
                    }
                }
                overlay => self.passes.execute(overlay, &mut context)?,
            }
        }
        Ok(())
    }

    fn submit(
        &mut self,
        jobs: &[RenderJob<'_>],
        images: &[(RenderImagePacket, WgpuImageOutput)],
        world: Option<&World>,
        mut work: WgpuNativeWorkStats,
    ) -> Result<RenderReport, WgpuRenderError> {
        let mut encoder =
            self.context
                .device()
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("nara_frame"),
                });
        #[cfg(feature = "gpu-timestamps")]
        let timing = jobs.first().and_then(|job| {
            self.timing
                .as_ref()?
                .begin(&mut encoder)
                .map(|index| (index, job.frame.packet()))
        });
        self.resources.begin_frame();
        self.passes.begin_frame();
        self.post_process.begin_frame();
        #[cfg(feature = "sprite-render")]
        self.scene
            .begin_frame(self.context.device(), &self.resources);
        let encoded = jobs.iter().try_for_each(|job| {
            if let Some(world) = world {
                self.passes.prepare(world, job.frame.packet());
            }
            self.encode(job, images, &mut encoder, &mut work)
        });
        let mut submitted = false;
        let rendered = (|| {
            let queue = self.context.queue();
            if let Err(error) = encoded {
                drop(encoder);
                self.context.check_signal(&mut self.error_cursor)?;
                if work.issued_buffer_write_calls != 0 || work.issued_texture_write_calls != 0 {
                    // WGPU holds queue writes until a submit. Retire their staging even when
                    // a later pass rejects the frame. The failed encoder is already discarded.
                    queue.submit([]);
                    self.context.check_signal(&mut self.error_cursor)?;
                }
                return Err(error);
            }
            #[cfg(feature = "gpu-timestamps")]
            if let (Some((index, _)), Some(profiler)) = (timing, &self.timing) {
                profiler.resolve(index, &mut encoder);
            }
            let commands = encoder.finish();
            self.context.check_signal(&mut self.error_cursor)?;
            let submission = queue.submit([commands]);
            #[cfg(feature = "gpu-timestamps")]
            if let (Some((index, packet)), Some(profiler)) = (timing, &mut self.timing) {
                profiler.submitted(index, packet);
            }
            submitted = true;
            // Hold each texture even when submission has reported an uncaptured error.
            let scratch: Vec<_> = jobs
                .iter()
                .flat_map(|job| job.scene_targets.0.iter().flatten())
                .cloned()
                .collect();
            if !scratch.is_empty() || !images.is_empty() {
                let leases = (scratch, images.to_vec());
                queue.on_submitted_work_done(move || drop(leases));
            }
            self.context.check_signal(&mut self.error_cursor)?;
            Ok(RenderReport { submission, work })
        })();
        self.resources.end_frame(self.context.queue(), submitted);
        if rendered.is_err() {
            self.passes.begin_frame();
            for job in jobs {
                job.scene_targets.discard();
            }
        }
        if matches!(
            rendered,
            Err(WgpuRenderError::Device(_) | WgpuRenderError::DeviceLost)
        ) {
            self.discard_caches();
        }
        rendered
    }
}

struct RenderJob<'a> {
    frame: &'a RenderInput,
    target: RenderTargetView<'a>,
    plan: Arc<CompiledRenderGraph<PooledTextureDescriptor>>,
    scene_targets: SceneTargets,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FramePlanKey {
    extent: Extent2d,
    canvas: bool,
    hdr: bool,
    lighting: bool,
    bloom: Option<BloomMode>,
}

impl FramePlanKey {
    fn compile(
        self,
        passes: &RenderPassRegistry,
    ) -> Result<CompiledRenderGraph<PooledTextureDescriptor>, WgpuRenderError> {
        let mut graph = RenderGraph::new();
        let mut color = SCENE_COLOR;
        if self.hdr || self.canvas {
            let format = if self.hdr {
                PostProcessPass::FORMAT
            } else {
                WgpuImageOutput::FORMAT
            };
            graph.transient(
                SCENE_COLOR,
                PooledTextureDescriptor::target(self.extent, format),
            );
            graph.import(COMPOSITED_COLOR);
            let writes = [COMPOSITED_COLOR, BLOOM_SCRATCH[0], BLOOM_SCRATCH[1]];
            let count = match self.bloom {
                None => 1,
                Some(BloomMode::Classic) => {
                    let half = Extent2d {
                        width: self.extent.width.div_ceil(2),
                        height: self.extent.height.div_ceil(2),
                    };
                    for id in BLOOM_SCRATCH {
                        graph.transient(id, PooledTextureDescriptor::target(half, format));
                    }
                    3
                }
                Some(BloomMode::MipChain) => {
                    graph.transient(
                        BLOOM_SCRATCH[0],
                        PostProcessPass::bloom_texture_descriptor(self.extent),
                    );
                    2
                }
            };
            graph.add_pass(COMPOSITE_PASS, &[SCENE_COLOR], &writes[..count], &[]);
            color = COMPOSITED_COLOR;
        } else {
            graph.import(SCENE_COLOR);
        }
        let scene_outputs = [SCENE_COLOR, LIGHT_LAYER];
        if self.lighting {
            graph.transient(
                LIGHT_LAYER,
                PooledTextureDescriptor::target(self.extent, PostProcessPass::FORMAT),
            );
        }
        graph.add_pass(
            SCENE_PASS,
            &[],
            &scene_outputs[..1 + usize::from(self.lighting)],
            &[],
        );
        passes.append_overlays(&mut graph, color);
        Ok(graph.compile()?)
    }
}

struct SceneTargets([Option<Arc<TextureLease>>; MAX_SCENE_TARGETS]);

impl SceneTargets {
    fn discard(&self) {
        for lease in self.0.iter().flatten() {
            lease.discard();
        }
    }
}
