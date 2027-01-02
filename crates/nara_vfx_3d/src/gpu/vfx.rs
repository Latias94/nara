use nara_render_core::gpu::mesh_asset::{index_ranges, primitive_topology};
use std::{mem::size_of, ops::Range, sync::Arc};

use nara_asset::{
    image::{ImageAsset, SamplerDescriptor},
    model::MeshAsset,
};
use nara_render_core::{
    ExtractedView,
    gpu::{
        GpuMesh, RenderPassContext, RenderTargetView, ResidencyBindGroupCache, WgpuRenderError,
        validate_viewport,
    },
};

use crate::vfx::{VfxBlendMode, VfxScene, VfxStyle};

use nara_render_3d::{AtmosphereLut, EffectView3d, SortedTransparency3d};

// Sorted effects and graph inputs have separate renderer interfaces. Hand off the
// current view's texture and descriptor together, only for the transparent node.
type AtmosphereViews =
    std::collections::HashMap<nara_render_core::RenderViewId, Option<AtmosphereInput>>;
#[derive(Clone, Default)]
pub(super) struct CpuAtmosphere {
    views: Arc<common::SyncCell<AtmosphereViews>>,
}
impl CpuAtmosphere {
    pub(super) fn register(&self, views: &[ExtractedView]) {
        self.views.lock().extend(views.iter().map(|v| (v.id, None)));
    }
}
struct AtmosphereInput {
    texture: wgpu::TextureView,
    allocation: nara_render_core::gpu::GpuAllocationId,
    medium: AtmosphereLut,
}
impl nara_render_3d::RenderFeature3d for CpuAtmosphere {
    fn name(&self) -> &'static str {
        "3d.vfx.atmosphere"
    }

    fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
        nara_render_3d::FeatureDescriptor {
            shared_reads: &[nara_render_3d::FeatureTextureRead {
                key: AtmosphereLut::TEXTURE,
                hook: nara_render_3d::FeatureHook::Transparent,
                optional: true,
            }],
            ..nara_render_3d::FeatureDescriptor::new(
                nara_render_3d::RenderFeature3dStage::AfterOpaque,
            )
        }
    }
    fn is_active_for_view(&self, view: &ExtractedView) -> bool {
        self.views.lock().contains_key(&view.id)
    }
    fn prepare_pass_inputs(
        &mut self,
        _: nara_render_3d::FeatureHook,
        _: &mut nara_render_3d::RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        if let Some((texture, allocation)) = board.optional_read(AtmosphereLut::TEXTURE)?
            && let Some(&medium) = board.get::<AtmosphereLut>()
        {
            self.views.lock().insert(
                board.attachments().view.id,
                Some(AtmosphereInput {
                    texture: texture.clone(),
                    allocation,
                    medium,
                }),
            );
        }
        Ok(())
    }
    fn clear_caches(&mut self) {
        for input in self.views.lock().values_mut() {
            *input = None;
        }
    }
}

mod geometry;
pub(super) mod gpu_particles;
#[cfg(test)]
#[path = "../../tests/unit/gpu/vfx/layouts.rs"]
mod layouts;
mod pipeline;
#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/gpu/vfx/tests.rs"]
mod tests;

use geometry::{Instance, ViewInstances, ViewUniform};
use pipeline::{PipelineKey, Pipelines};

use super::common::{self, DeviceState, PacketMailbox, group_cache};
#[derive(Default)]
pub(super) struct GpuVfx {
    pub(super) diagnostics: Option<super::VfxBudgetDiagnostics>,
    pub(super) reactive: ReactiveReplay,
    pub(super) atmosphere: CpuAtmosphere,
    view: ViewInstances,
    bytes: Vec<u8>,
    device: VfxDeviceState,
}

#[derive(Default)]
struct VfxDeviceState {
    gpu: Option<DeviceState<DeviceVfx>>,
    commands: Vec<DrawCommand>,
    cursor: Option<DrawCursor>,
}

impl PipelineKey {
    fn for_style(style: &VfxStyle, format: wgpu::TextureFormat, samples: u32, lit: bool) -> Self {
        Self {
            mask: false,
            format,
            samples,
            blend: style.blend,
            lit,
            mesh: style
                .mesh
                .as_ref()
                .map(|mesh| primitive_topology(mesh.topology())),
        }
    }
}

impl GpuVfx {
    pub(super) fn prewarm(
        &mut self,
        ctx: &nara_render_3d::EffectPsoContext3d<'_>,
        recipe: &nara_render_3d::EffectPsoRecipeKey3d,
    ) -> nara_render_3d::PsoPrewarmOutcome {
        use nara_render_3d::PsoPrewarmOutcome::*;
        use wgpu::PrimitiveTopology::*;
        let v = recipe.variant;
        let mesh = match v & 7 {
            0 => None,
            1 => Some(PointList),
            2 => Some(LineList),
            3 => Some(LineStrip),
            4 => Some(TriangleList),
            5 => Some(TriangleStrip),
            _ => return Unsupported,
        };
        let key = PipelineKey {
            mask: false,
            mesh,
            format: recipe.view.color_format,
            samples: recipe.view.sample_count,
            lit: v & 8 != 0,
            blend: if v & 16 != 0 {
                VfxBlendMode::Additive
            } else {
                VfxBlendMode::Alpha
            },
        };
        let key = if recipe.pass == nara_render_3d::EffectPsoPassKind::ReactiveMask {
            key.mask()
        } else {
            key
        };
        if common::admit_samples(key.samples, ctx.per_sample_shading).is_err() {
            return Unsupported;
        }
        if self
            .device
            .gpu
            .as_ref()
            .is_some_and(|g| g.stale(ctx.device, None))
        {
            self.clear_caches();
        }
        if self
            .device
            .gpu
            .as_mut()
            .is_some_and(|g| g.value.pipelines.cache.resident(&key, 0).is_some())
        {
            return Resident { cache_hit: true };
        }
        if !ctx.allow_dispatch {
            return Pending;
        }
        if key.admit(ctx.device.into()).is_err() {
            return Unsupported;
        }
        let gpu = self.device.gpu.get_or_insert_with(|| {
            DeviceState::new(
                ctx.device,
                DeviceVfx::new(ctx.device, ctx.per_sample_shading, ctx.pipeline_cache),
            )
        });
        match gpu.value.pipelines.get(key, ctx.scene_lighting_layout, 0) {
            Ok(_) => Resident { cache_hit: false },
            Err(_) => Failed,
        }
    }

    pub(super) fn begin_frame(&mut self) {
        self.abort_frame();
        self.reactive.begin_frame();
        if let Some(gpu) = &mut self.device.gpu {
            let gpu = &mut gpu.value;
            gpu.view_groups.begin_frame();
            gpu.lit_groups.begin_frame();
            gpu.images.begin_frame();
        }
    }

    pub(super) fn abort_frame(&mut self) {
        self.atmosphere.views.lock().clear();
        self.reactive.device.packets.clear();
        self.device.cursor = None;
        self.device.commands.clear();
    }

    pub(super) fn clear_caches(&mut self) {
        self.abort_frame();
        self.device.gpu = None;
        self.reactive.clear_device_caches();
    }

    /// Prepares depth-ordered effects for the scene's shared transparent pass.
    pub(super) fn prepare(
        &mut self,
        context: &mut RenderPassContext<'_>,
        scene: &VfxScene,
        view: EffectView3d<'_>,
        color: RenderTargetView<'_>,
        depth: RenderTargetView<'_>,
        depth_residency: Option<nara_render_core::gpu::GpuAllocationId>,
    ) -> Result<Option<&mut dyn SortedTransparency3d>, WgpuRenderError> {
        self.device.cursor = None;
        self.device.commands.clear();
        let lighting = view.scene_lighting_group.zip(view.scene_lighting_layout);
        let EffectView3d {
            view,
            visibility,
            raster_origin,
            jitter,
            fog,
            frame,
            ..
        } = view;
        let samples = validate_target(view, color, depth)?;
        let per_sample = common::per_sample_shading(context.adapter);
        common::admit_samples(samples, per_sample)?;
        let epoch = Some(context.gpu_context().epoch());
        let atmosphere = self
            .atmosphere
            .views
            .lock()
            .get_mut(&view.id)
            .and_then(Option::take);
        let mut uniform = self.view.prepare_with_origin(
            scene,
            (view, visibility, jitter),
            Some(raster_origin),
            fog,
        )?;
        uniform.region.allocation = [depth.extent.width, depth.extent.height, 0, 0];
        if let Some(diagnostics) = &self.diagnostics {
            diagnostics.records().views.insert(
                (context.frame.target().logical_id(), view.id),
                crate::VfxBudgetStats {
                    view_culled: self.view.culled,
                    view_dropped: self.view.dropped,
                    selected: self.view.items.len(),
                    ..scene.stats
                },
            );
        }
        if self.view.items.is_empty() {
            return Ok(None);
        }
        if self
            .device
            .gpu
            .as_ref()
            .is_some_and(|gpu| gpu.stale(context.device, epoch))
        {
            self.clear_caches();
        }
        if self.device.gpu.is_none() {
            let style = &scene.styles[self.view.items[0].style];
            let key = PipelineKey::for_style(
                style,
                color.format,
                samples,
                style.lit && lighting.is_some(),
            );
            key.admit(context.gpu_context().into())?;
            if style.reactive {
                key.mask().admit(context.gpu_context().into())?;
            }
        }
        let gpu = self.device.gpu.get_or_insert_with(|| {
            DeviceState::new(
                context.device,
                DeviceVfx::new(context.device, per_sample, context.pipeline_cache()),
            )
        });
        gpu.epoch = epoch;
        let gpu = &mut gpu.value;

        let (lut, residency) = if let Some(input) = &atmosphere {
            uniform.atmosphere = input.medium;
            (&input.texture, Some(input.allocation))
        } else {
            (&gpu.empty_lut, None)
        };
        self.bytes.clear();
        self.bytes
            .try_reserve(size_of::<ViewUniform>() + self.view.items.len() * size_of::<Instance>())
            .map_err(|_| WgpuRenderError::Capacity("3D VFX frame buffer"))?;
        self.bytes.extend_from_slice(bytemuck::bytes_of(&uniform));
        for item in &self.view.items {
            self.bytes
                .extend_from_slice(bytemuck::bytes_of(&item.instance));
        }
        let (buffer, buffer_alloc) = context.upload_buffer_with_allocation(
            "nara_3d_vfx_frame",
            wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::VERTEX,
            &self.bytes,
        )?;
        let view_group = gpu.view_groups.optional(
            (buffer.clone(), depth.view.clone(), lut.clone()),
            [Some(buffer_alloc), depth_residency, residency],
            || {
                gpu.pipelines
                    .view_group(context.device, &buffer, depth.view, lut)
            },
        );
        let commands = gpu.prepare_commands(
            context,
            scene,
            (color.format, samples),
            LitInputs {
                lighting,
                depth: depth.view,
                buffer: &buffer,
                residency: [Some(buffer_alloc), depth_residency],
            },
            &self.view,
            &mut self.device.commands,
            frame,
        );
        if let Err(error) = commands {
            self.device.commands.clear();
            return Err(error);
        }

        if self.device.commands.iter().any(|c| c.mask.is_some()) {
            let mut commands = Vec::new();
            for c in &self.device.commands {
                if let Some(pipeline) = &c.mask {
                    commands.push(DrawCommand {
                        scene: None,
                        instances: c.instances.clone(),
                        image: c.mask_image.as_ref().unwrap_or(&c.image).clone(),
                        mesh: c.mesh.clone(),
                        pipeline: pipeline.clone(),
                        mask: None,
                        mask_image: None,
                    });
                }
            }
            self.reactive.device.packets.insert(
                view.id,
                MaskPacket {
                    view_layout: gpu.pipelines.single_view_layout().clone(),
                    empty_lut: gpu.empty_lut.clone(),
                    buffer: buffer.clone(),
                    buffer_alloc,
                    end: self.bytes.len() as u64,
                    commands,
                    group: None,
                },
            );
        }
        self.device.cursor = Some(DrawCursor {
            group: view_group,
            buffer,
            next_item: 0,
            next_command: 0,
        });
        Ok(Some(self))
    }
}

struct DrawCursor {
    group: wgpu::BindGroup,
    buffer: wgpu::Buffer,
    next_item: usize,
    next_command: usize,
}

impl SortedTransparency3d for GpuVfx {
    fn instance_count(&self) -> usize {
        self.view.items.len()
    }

    fn draw_before(&mut self, pass: &mut wgpu::RenderPass<'_>, depth: f32) -> usize {
        let Some(cursor) = self.device.cursor.as_mut() else {
            return 0;
        };
        let end = cursor.next_item
            + self.view.items[cursor.next_item..].partition_point(|item| item.depth > depth);
        if end == cursor.next_item {
            return 0;
        }

        pass.set_vertex_buffer(
            0,
            cursor
                .buffer
                .slice(size_of::<ViewUniform>() as u64..self.bytes.len() as u64),
        );
        let mut draws = 0;
        while cursor.next_item < end {
            let command = &self.device.commands[cursor.next_command];
            pass.set_bind_group(0, command.scene.as_ref().unwrap_or(&cursor.group), &[]);
            let command_end = end.min(command.instances.end as usize);
            draws += command.draw(pass, cursor.next_item as u32..command_end as u32);
            cursor.next_item = command_end;
            if command_end == command.instances.end as usize {
                cursor.next_command += 1;
            }
        }
        draws
    }
}

fn validate_target(
    view: &ExtractedView,
    color: RenderTargetView<'_>,
    depth: RenderTargetView<'_>,
) -> Result<u32, WgpuRenderError> {
    validate_viewport(view.viewport, color.extent)?;
    let texture = depth.view.texture();
    let samples = color.view.texture().sample_count();
    if depth.format != wgpu::TextureFormat::Depth32Float
        || depth.extent != color.extent
        || texture.sample_count() != samples
        || !matches!(samples, 1 | 4)
        || !texture
            .usage()
            .contains(wgpu::TextureUsages::TEXTURE_BINDING)
    {
        return Err(WgpuRenderError::InvalidTarget(
            "3D VFX requires matching color and sampleable Depth32Float",
        ));
    }
    Ok(samples)
}

struct LitInputs<'a> {
    lighting: Option<(&'a wgpu::BindGroup, &'a wgpu::BindGroupLayout)>,
    depth: &'a wgpu::TextureView,
    buffer: &'a wgpu::Buffer,
    residency: [Option<nara_render_core::gpu::GpuAllocationId>; 2],
}
struct DeviceVfx {
    lit_groups: ResidencyBindGroupCache<(wgpu::Buffer, wgpu::TextureView, wgpu::TextureView)>,

    pipelines: Pipelines,
    empty_lut: wgpu::TextureView,
    view_groups: ResidencyBindGroupCache<(wgpu::Buffer, wgpu::TextureView, wgpu::TextureView)>,
    images: ResidencyBindGroupCache<wgpu::TextureView>,
}

impl DeviceVfx {
    fn new(device: &wgpu::Device, per_sample: bool, cache: Option<&wgpu::PipelineCache>) -> Self {
        Self {
            pipelines: Pipelines::new(device, per_sample, cache),
            empty_lut: nara_render_3d::view_fog::empty_froxel_lut(device),
            view_groups: ResidencyBindGroupCache::default(),
            lit_groups: group_cache(),
            images: group_cache(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_commands(
        &mut self,
        context: &mut RenderPassContext<'_>,
        scene: &VfxScene,
        (format, samples): (wgpu::TextureFormat, u32),
        inputs: LitInputs<'_>,
        view: &ViewInstances,
        commands: &mut Vec<DrawCommand>,
        frame: u64,
    ) -> Result<(), WgpuRenderError> {
        commands.clear();
        let mut start = 0;
        while start < view.items.len() {
            let style_index = view.items[start].style;
            let style = &scene.styles[style_index];
            let compatible = view.items[start + 1..]
                .iter()
                .take_while(|item| same_style(style, &scene.styles[item.style]))
                .count();
            let end = start + 1 + compatible;
            let lighting = inputs.lighting.filter(|_| style.lit);
            let key = PipelineKey::for_style(style, format, samples, lighting.is_some());
            if self.pipelines.cache.resident(&key, frame).is_none() {
                key.admit(context.gpu_context().into())?;
            }
            if style.reactive && self.pipelines.cache.resident(&key.mask(), frame).is_none() {
                key.mask().admit(context.gpu_context().into())?;
            }
            let pipeline = self.pipelines.get(key, lighting.map(|l| l.1), frame)?;
            let mask = style
                .reactive
                .then(|| self.pipelines.get(key.mask(), None, frame))
                .transpose()?;
            let mask_image = (style.reactive && lighting.is_some())
                .then(|| self.image(context, style.image.as_ref()))
                .transpose()?;
            let image = if lighting.is_some() {
                let (view, image_id) = sampled_view(context, style.image.as_ref())?;
                self.lit_groups.optional(
                    (inputs.buffer.clone(), inputs.depth.clone(), view.clone()),
                    [inputs.residency[0], inputs.residency[1], image_id],
                    || {
                        let sampler = context.image_sampler(SamplerDescriptor::LINEAR_CLAMP);
                        self.pipelines.lit_group(
                            context.device,
                            &view,
                            &sampler,
                            inputs.buffer,
                            inputs.depth,
                        )
                    },
                )
            } else {
                self.image(context, style.image.as_ref())?
            };
            let mesh = style
                .mesh
                .as_ref()
                .map(|mesh| {
                    context
                        .mesh_buffers(mesh)
                        .map(|gpu| (gpu, Arc::clone(mesh)))
                })
                .transpose()?;
            commands.push(DrawCommand {
                mask,
                mask_image,
                scene: lighting.map(|l| l.0.clone()),
                instances: start as u32..end as u32,
                image,
                mesh,
                pipeline,
            });
            start = end;
        }
        Ok(())
    }

    fn image(
        &mut self,
        context: &mut RenderPassContext<'_>,
        image: Option<&ImageAsset>,
    ) -> Result<wgpu::BindGroup, WgpuRenderError> {
        let (view, id) = sampled_view(context, image)?;
        Ok(self.images.optional(view.clone(), [id], || {
            let sampler = context.image_sampler(SamplerDescriptor::LINEAR_CLAMP);
            self.pipelines.image_group(context.device, &view, &sampler)
        }))
    }
}

fn sampled_view(
    context: &mut RenderPassContext<'_>,
    image: Option<&ImageAsset>,
) -> Result<
    (
        wgpu::TextureView,
        Option<nara_render_core::gpu::GpuAllocationId>,
    ),
    WgpuRenderError,
> {
    let (view, id) = match image {
        Some(image) => {
            let (view, id, _) = context.sampled_image_with_residency(image)?;
            (view, Some(id))
        }
        None => (context.white_image()?, None),
    };
    Ok((view, id))
}
fn same_style(a: &VfxStyle, b: &VfxStyle) -> bool {
    a.reactive == b.reactive
        && a.lit == b.lit
        && a.blend == b.blend
        && a.image.as_ref().map(ImageAsset::content_hash)
            == b.image.as_ref().map(ImageAsset::content_hash)
        && match (&a.mesh, &b.mesh) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
}

struct DrawCommand {
    mask: Option<wgpu::RenderPipeline>,
    mask_image: Option<wgpu::BindGroup>,
    scene: Option<wgpu::BindGroup>,
    instances: Range<u32>,
    image: wgpu::BindGroup,
    mesh: Option<(GpuMesh, Arc<MeshAsset>)>,
    pipeline: wgpu::RenderPipeline,
}

impl DrawCommand {
    fn draw(&self, pass: &mut wgpu::RenderPass<'_>, instances: Range<u32>) -> usize {
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(1, &self.image, &[]);
        if let Some((mesh, source)) = &self.mesh {
            let Some(indices) = &mesh.indices else {
                return 0;
            };
            pass.set_vertex_buffer(1, mesh.vertex_buffer.slice(..));
            pass.set_index_buffer(indices.buffer.slice(..), indices.format);
            let mut draws = 0;
            for range in index_ranges(source) {
                pass.draw_indexed(range, 0, instances.clone());
                draws += 1;
            }
            draws
        } else {
            pass.draw(0..6, instances);
            1
        }
    }
}

fn blend_state(blend: VfxBlendMode) -> wgpu::BlendState {
    match blend {
        VfxBlendMode::Alpha => wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING,
        VfxBlendMode::Additive => wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::Add,
            },
            alpha: wgpu::BlendComponent::OVER,
        },
    }
}

// Sorted color draws and surface outputs are recorded through different renderer
// interfaces. Retain only the prepared reactive draws until their view replays.
struct MaskPacket {
    view_layout: wgpu::BindGroupLayout,
    empty_lut: wgpu::TextureView,
    buffer: wgpu::Buffer,
    buffer_alloc: nara_render_core::gpu::GpuAllocationId,
    end: u64,
    commands: Vec<DrawCommand>,
    group: Option<wgpu::BindGroup>,
}

type MaskGroupCache = DeviceState<ResidencyBindGroupCache<(wgpu::Buffer, wgpu::TextureView)>>;

#[derive(Default)]
pub(super) struct ReactiveReplay {
    world: Option<nara_ecs::bevy_ecs::world::WorldId>,
    views: std::collections::HashSet<nara_render_core::RenderViewId>,
    scene: VfxScene,
    queries: crate::vfx::VfxQueries,
    reactive_query:
        nara_ecs::CachedQuery<(nara_ecs::EntityRef<'static>, &'static crate::VfxLighting3d)>,
    gpu_reactive_query: nara_ecs::CachedQuery<gpu_particles::EmitterQuery>,
    gpu_reactive_sources: Vec<(nara_ecs::Entity, nara_render_data::RenderLayers)>,
    device: ReplayPackets,
}

impl Clone for ReactiveReplay {
    fn clone(&self) -> Self {
        Self {
            views: self.views.clone(),
            device: self.device.clone(),
            ..Default::default()
        }
    }
}

impl ReactiveReplay {
    fn begin_frame(&self) {
        if let Some(cache) = self.device.mask_groups.lock().as_mut() {
            cache.value.begin_frame();
        }
    }

    fn clear_device_caches(&self) {
        self.device.packets.clear();
        self.device.particles.clear();
        let old = self.device.mask_groups.lock().take();
        drop(old);
    }
}

#[derive(Clone, Default)]
struct ReplayPackets {
    particles: gpu_particles::MaskPackets,
    packets: Arc<PacketMailbox<nara_render_core::RenderViewId, MaskPacket>>,
    mask_groups: Arc<common::SyncCell<Option<MaskGroupCache>>>,
}
impl nara_render_3d::RenderFeature3d for ReactiveReplay {
    fn name(&self) -> &'static str {
        "3d.vfx.reactive"
    }

    fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
        nara_render_3d::FeatureDescriptor {
            flags: nara_render_3d::FeatureFlags::WRITE_REACTIVE_MASK,
            ..nara_render_3d::FeatureDescriptor::new(
                nara_render_3d::RenderFeature3dStage::AfterTransparent,
            )
        }
    }
    fn extract(
        &mut self,
        world: &nara_ecs::World,
        frames: &[&nara_render_core::RenderFramePacket],
    ) {
        if self
            .world
            .replace(world.id())
            .is_some_and(|id| id != world.id())
        {
            self.scene = VfxScene::default();
            self.queries = crate::vfx::VfxQueries::default();
            self.reactive_query = Default::default();
            self.gpu_reactive_query = Default::default();
        }
        self.views.clear();
        gpu_particles::reactive_views(
            world,
            frames,
            &mut self.gpu_reactive_query,
            &mut self.gpu_reactive_sources,
            &mut self.views,
        );
        if !self
            .reactive_query
            .iter(world)
            .any(|(e, style)| style.reactive && super::cpu_source(e))
        {
            return;
        }
        for view in frames.iter().flat_map(|f| f.views()) {
            if !self.views.contains(&view.id)
                && super::inspect_cpu_view(
                    world,
                    view,
                    &mut self.scene,
                    &mut self.queries,
                    |style| style.reactive,
                )
            {
                self.views.insert(view.id);
            }
        }
        self.scene.items.clear();
        self.scene.styles.clear();
    }
    fn clear_caches(&mut self) {
        self.clear_device_caches();
        self.scene.items.clear();
        self.scene.styles.clear();
    }
    fn is_active_for_view(&self, view: &ExtractedView) -> bool {
        self.views.contains(&view.id)
    }
    fn prepare_surface_output(
        &mut self,
        output: nara_render_3d::FeatureSurfaceOutputs,
        context: &mut nara_render_3d::RenderFeature3dPrepare<'_, '_>,
        view: &nara_render_3d::RenderFeature3dView<'_>,
    ) -> Result<(), WgpuRenderError> {
        if output == nara_render_3d::FeatureSurfaceOutputs::ReactiveMask {
            if let Some(mut packet) = self.device.packets.remove(&view.view.id) {
                let depth = view.raster_depth.ok_or(WgpuRenderError::InvalidTarget(
                    "3D VFX reactive mask requires resolved depth",
                ))?;
                if depth.texture().sample_count() != 1 {
                    return Err(WgpuRenderError::InvalidTarget(
                        "3D VFX reactive mask requires single-sample depth",
                    ));
                }
                let device = context.device();
                let epoch = Some(context.gpu_context().epoch());
                let group = {
                    let mut guard = self.device.mask_groups.lock();
                    let stale = guard
                        .as_ref()
                        .is_some_and(|state| state.stale(device, epoch));
                    let dropped = stale.then(|| guard.take()).flatten();
                    let state = guard.get_or_insert_with(|| {
                        let mut state = DeviceState::new(device, group_cache());
                        state.epoch = epoch;
                        state
                    });
                    state.epoch = epoch;
                    let group = state.value.optional(
                        (packet.buffer.clone(), depth.clone()),
                        [Some(packet.buffer_alloc), view.raster_depth_residency],
                        || {
                            pipeline::view_group_with_layout(
                                device,
                                &packet.view_layout,
                                &packet.buffer,
                                depth,
                                &packet.empty_lut,
                            )
                        },
                    );
                    drop(guard);
                    drop(dropped);
                    group
                };
                packet.group = Some(group);
                self.device.packets.insert(view.view.id, packet);
            }
            context.record_draw_calls(self.device.particles.count(&view.view.id));
        }
        Ok(())
    }
    fn draw_surface_output(
        &mut self,
        output: nara_render_3d::FeatureSurfaceOutputs,
        pass: &mut wgpu::RenderPass<'_>,
        view: &nara_render_3d::RenderFeature3dView<'_>,
    ) -> Result<(), WgpuRenderError> {
        if output != nara_render_3d::FeatureSurfaceOutputs::ReactiveMask {
            return Ok(());
        }
        if let Some(packet) = self.device.packets.remove(&view.view.id)
            && let Some(group) = &packet.group
        {
            pass.set_vertex_buffer(
                0,
                packet
                    .buffer
                    .slice(size_of::<ViewUniform>() as u64..packet.end),
            );
            pass.set_bind_group(0, group, &[]);
            for command in packet.commands {
                command.draw(pass, command.instances.clone());
            }
        }
        if let Some(draws) = self.device.particles.remove(&view.view.id) {
            for draw in draws {
                draw.replay(pass);
            }
        }
        Ok(())
    }
}
