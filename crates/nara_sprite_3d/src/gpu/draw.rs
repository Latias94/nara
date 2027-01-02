use super::*;
use layers::LayerCompositeCache;
use nara_core::{Mat4, Vec4};
use nara_render_core::gpu::{
    GpuAllocationId, GpuEpoch, ImageMipDemand, PhysicalImageRevision, ResidencyBindGroupCache,
    bind_group, sampler_binding, texture_binding,
};
use std::ops::Range;

// Inverse projection column Z is the homogeneous light origin (w=0 for a sun).
fn shadow_light(matrix: Mat4, caster_direction: Vec3) -> Vec4 {
    let m = matrix.as_dmat4();
    let det = m.determinant();
    if det.is_finite() && det != 0. {
        let p = m.inverse().z_axis;
        let light = if p.w == 0. { p } else { p / p.w }.as_vec4();
        if light.is_finite() {
            return light;
        }
    }
    (-caster_direction)
        .try_normalize()
        .unwrap_or(Vec3::NEG_Z)
        .extend(0.)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub(super) enum Slot {
    Camera,
    Cascade(usize),
    Local(usize),
}
struct Buffers {
    uniform: wgpu::Buffer,
    storage: wgpu::Buffer,
    group: wgpu::BindGroup,
}
impl Buffers {
    fn new(gpu: &mut RenderFeature3dPrepare<'_, '_>, pipes: &Pipelines, size: u64) -> Self {
        let mut create = |size, usage| {
            gpu.create_buffer(&wgpu::BufferDescriptor {
                label: Some(LABEL),
                size,
                usage: usage | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        let uniform = create(size_of::<Uniform>() as u64, wgpu::BufferUsages::UNIFORM);
        let storage = create(size, wgpu::BufferUsages::STORAGE);
        let group = bind_group(
            gpu.device(),
            "sprite instances",
            &pipes.layouts[0],
            &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: uniform.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: storage.as_entire_binding(),
                },
            ],
        );
        Self {
            uniform,
            storage,
            group,
        }
    }
}
#[derive(Default)]
pub(super) struct Draws {
    buffers: Option<Buffers>,
    pipeline: Option<wgpu::RenderPipeline>,
    depth_map_pipeline: Option<wgpu::RenderPipeline>,
    clouds: Option<wgpu::BindGroup>,
    batches: Vec<(Range<u32>, wgpu::BindGroup, bool)>,
    silhouettes: Vec<(Range<u32>, wgpu::BindGroup, bool)>,
    last_used: u64,
    ready: bool,
}
type SpriteImageKey = ([wgpu::TextureView; 3], [PhysicalImageRevision; 3]);

#[derive(Default)]
pub(super) struct Resources {
    epoch: Option<GpuEpoch>,
    storage_limit: Option<u64>,
    pipes: Option<Pipelines>,
    pub(super) slots: HashMap<(RenderViewId, Slot), Draws>,
    images: ResidencyBindGroupCache<SpriteImageKey>,
    layer_cache: LayerCompositeCache,
    frame: u64,
    upload: Upload,
}
// A short grace period absorbs intermittent shadow demand without pinning disabled tiles.
const CACHE_FRAMES: u64 = 4;

pub(super) fn tracked(id: GpuAllocationId) -> Option<GpuAllocationId> {
    (id != GpuAllocationId::UNTRACKED).then_some(id)
}

fn storage_limit(
    flags: wgpu::DownlevelFlags,
    limits: &wgpu::Limits,
    features: wgpu::Features,
) -> Result<u64, WgpuRenderError> {
    use nara_render_core::gpu::PipelineRequirementsExt;
    pipeline::non_color_pipeline_requirements()
        .check_against_device(limits, flags, features)
        .map_err(|violation| {
            WgpuRenderError::DeviceRequirements(format!(
                "3D sprite non-color pipeline exceeds device limits: {violation:?}"
            ))
        })?;
    pipeline::color_pipeline_requirements()
        .check_against_device(limits, flags, features)
        .map_err(|violation| {
            WgpuRenderError::DeviceRequirements(format!(
                "3D sprite color pipeline exceeds device limits: {violation:?}"
            ))
        })?;
    let max = limits
        .max_buffer_size
        .min(limits.max_storage_buffer_binding_size);
    if max < size_of::<SpriteInstanceGpu>() as u64
        || limits
            .max_buffer_size
            .min(limits.max_uniform_buffer_binding_size)
            < size_of::<Uniform>() as u64
    {
        return Err(WgpuRenderError::DeviceRequirements(
            "3D sprites require vertex and fragment storage reads and view uniforms".into(),
        ));
    }
    Ok(max)
}

#[derive(Default)]
struct Upload {
    instances: Vec<SpriteInstanceGpu>,
    runs: Vec<(Range<u32>, usize)>,
}
impl Upload {
    // Complete admission before resolving any image or creating any GPU resource.
    fn pack(
        &mut self,
        items: &[Item],
        slot: Slot,
        max: u64,
        mut instance: impl FnMut(&Item) -> Option<SpriteInstanceGpu>,
    ) -> Result<(), WgpuRenderError> {
        self.instances.clear();
        self.runs.clear();
        let limit = (max / size_of::<SpriteInstanceGpu>() as u64).min(u32::MAX as u64);
        let mut index = 0;
        for batch in items.chunk_by(|a, b| a.key() == b.key()) {
            let start = self.instances.len() as u32;
            for item in batch {
                if matches!(slot, Slot::Local(_)) && !item.sprite.cast_local_shadows {
                    continue;
                }
                if let Some(packed) = instance(item) {
                    if self.instances.len() as u64 >= limit {
                        return Err(WgpuRenderError::Capacity("3D sprite instances"));
                    }
                    self.instances.push(packed);
                }
            }
            let end = self.instances.len() as u32;
            if start < end {
                self.runs.push((start..end, index));
            }
            index += batch.len();
        }
        Ok(())
    }
}

// Match the renderer's reflected-view convention. Shadow winding is independent.
fn reflected(view: &RenderFeature3dView<'_>) -> bool {
    view.view
        .mapping_3d()
        .and_then(|m| m.world_to_view_normal_matrix())
        .map_or_else(
            || view.raster_relative_world_to_clip.determinant(),
            |normal| normal.determinant(),
        )
        .is_sign_negative()
}

pub(super) struct SilhouetteDraw {
    pipeline: Option<wgpu::RenderPipeline>,
    depth_map_pipeline: Option<wgpu::RenderPipeline>,
    instances: wgpu::BindGroup,
    batches: Vec<(Range<u32>, wgpu::BindGroup, bool)>,
}
impl SilhouetteDraw {
    pub fn draw(&self, pass: &mut wgpu::RenderPass<'_>) {
        let mut active_depth_map: Option<bool> = None;
        for (range, group, has_depth_map) in &self.batches {
            if active_depth_map != Some(*has_depth_map) {
                let pipeline = if *has_depth_map {
                    self.depth_map_pipeline.as_ref()
                } else {
                    self.pipeline.as_ref()
                };
                let Some(pipeline) = pipeline else {
                    continue;
                };
                pass.set_pipeline(pipeline);
                pass.set_bind_group(0, &self.instances, &[]);
                active_depth_map = Some(*has_depth_map);
            }
            pass.set_bind_group(1, group, &[]);
            pass.draw(0..6, range.clone());
        }
    }
}
impl Resources {
    // Reuse the camera upload and image groups. Only opted-in instance runs are replayed.
    pub fn silhouette(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        view: &RenderFeature3dView<'_>,
    ) -> Option<SilhouetteDraw> {
        let draws = self.slots.get(&(view.view.id, Slot::Camera))?;
        if !draws.ready || draws.silhouettes.is_empty() {
            return None;
        }
        let instances = draws.buffers.as_ref()?.group.clone();
        let batches = draws.silhouettes.clone();
        let kind = if view.color_format == wgpu::TextureFormat::R8Unorm {
            Pass::ReactiveSilhouette
        } else {
            Pass::OccludedSilhouette
        };
        let mirrored = reflected(view);
        let pipes = self.pipes.as_mut()?;
        let pipeline = batches.iter().any(|(_, _, dm)| !*dm).then(|| {
            pipes.pipeline(
                gpu.device(),
                gpu.pipeline_cache(),
                PipelineSpec {
                    kind,
                    attachment: view.color_format,
                    samples: view.sample_count,
                    mirrored,
                    has_depth_map: false,
                },
                None,
            )
        });
        let depth_map_pipeline = batches.iter().any(|(_, _, dm)| *dm).then(|| {
            pipes.pipeline(
                gpu.device(),
                gpu.pipeline_cache(),
                PipelineSpec {
                    kind,
                    attachment: view.color_format,
                    samples: view.sample_count,
                    mirrored,
                    has_depth_map: true,
                },
                None,
            )
        });
        gpu.record_draw_calls(batches.len());
        Some(SilhouetteDraw {
            pipeline,
            depth_map_pipeline,
            instances,
            batches,
        })
    }
    pub fn commit_views(&mut self, views: &[RenderViewId]) {
        self.layer_cache.commit_views(views);
    }
    pub fn discard_views(&mut self, views: &[RenderViewId]) {
        self.layer_cache.discard_views(views);
        self.images.prune_retired();
    }
    pub fn discard_pending(&mut self) {
        self.layer_cache.discard_pending();
        self.images.prune_retired();
    }
    fn bind_epoch(&mut self, epoch: GpuEpoch) {
        if self.epoch != Some(epoch) {
            *self = Self {
                epoch: Some(epoch),
                ..Self::default()
            };
        }
    }
    pub fn retire(&mut self, ids: &HashSet<RenderViewId>) {
        self.slots.retain(|(view, _), _| !ids.contains(view));
    }
    pub fn begin(&mut self) {
        self.frame = self.frame.saturating_add(1);
        let frame = self.frame;
        self.slots.retain(|(_, slot), draws| {
            let idle = frame.saturating_sub(draws.last_used) > CACHE_FRAMES;
            draws.ready = false;
            draws.batches.clear();
            draws.silhouettes.clear();
            draws.clouds = None;
            *slot == Slot::Camera || !idle
        });
        self.images.begin_frame();
        self.layer_cache.begin_frame();
        if let Some(pipes) = &mut self.pipes {
            pipes.cloud_groups.begin_frame();
        }
    }
    pub fn draw(
        &self,
        pass: &mut wgpu::RenderPass<'_>,
        id: RenderViewId,
        slot: Slot,
        scene_lighting: Option<&wgpu::BindGroup>,
    ) {
        let Some(draws) = self.slots.get(&(id, slot)) else {
            return;
        };
        let Some(buffers) = &draws.buffers else {
            return;
        };
        if !draws.ready || draws.batches.is_empty() {
            return;
        }
        let mut active_depth_map: Option<bool> = None;
        for (range, group, has_depth_map) in &draws.batches {
            if active_depth_map != Some(*has_depth_map) {
                let pipeline = if *has_depth_map {
                    draws.depth_map_pipeline.as_ref()
                } else {
                    draws.pipeline.as_ref()
                };
                let Some(pipeline) = pipeline else {
                    continue;
                };
                pass.set_pipeline(pipeline);
                pass.set_bind_group(0, &buffers.group, &[]);
                if let Some(clouds) = &draws.clouds {
                    pass.set_bind_group(2, clouds, &[]);
                }
                if let Some(scene_lighting) = scene_lighting {
                    pass.set_bind_group(3, scene_lighting, &[]);
                }
                active_depth_map = Some(*has_depth_map);
            }
            pass.set_bind_group(1, group, &[]);
            pass.draw(0..6, range.clone());
        }
    }
    #[allow(clippy::too_many_arguments)]
    pub fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        view: &RenderFeature3dView<'_>,
        items: &[Item],
        history: &History,
        kind: Pass,
        slot: Slot,
        shadow: Option<Mat4>,
        board: Option<&ViewBlackboard<'_, '_>>,
    ) -> Result<(), WgpuRenderError> {
        self.bind_epoch(gpu.epoch);
        let draws = self.slots.entry((view.view.id, slot)).or_default();
        let reuse = std::mem::take(&mut draws.ready);
        // Only publish the batches once every fallible step has succeeded.
        let mut batches = std::mem::take(&mut draws.batches);
        let mut silhouettes = std::mem::take(&mut draws.silhouettes);
        let max = match self.storage_limit {
            Some(max) => max,
            None => {
                let max = storage_limit(
                    gpu.adapter.get_downlevel_capabilities().flags,
                    &gpu.device().limits(),
                    gpu.device().features(),
                )?;
                self.storage_limit = Some(max);
                max
            }
        };
        if !reuse {
            batches.clear();
            silhouettes.clear();
            let light = shadow.map(|m| shadow_light(m, view.lighting.sun_direction));
            let origin = view.raster_origin();
            self.upload.pack(items, slot, max, |item| {
                let previous = history.previous(
                    item.quad.entity,
                    view.temporal.prev_origin,
                    view.temporal.reset_geometry || shadow.is_some(),
                );
                item.instance(origin, previous, light)
            })?;
        }
        let pipes = self.pipes.get_or_insert_with(|| Pipelines::new(gpu));
        let samples = if shadow.is_some() {
            1
        } else {
            view.sample_count
        };
        let mirrored = shadow.is_none() && reflected(view);
        draws.clouds = board.map(|b| pipes.clouds(gpu, b)).transpose()?;
        let uniform = Uniform::new(
            view,
            shadow,
            board.and_then(|b| b.get::<ProjectedLightMask>().copied()),
        );
        // All camera passes use the same geometry. Color adds the final lighting data.
        if reuse {
            if kind == Pass::Color
                && let Some(buffers) = &draws.buffers
            {
                gpu.write_buffer(&buffers.uniform, 0, bytemuck::bytes_of(&uniform));
            }
        } else {
            for (range, index) in &self.upload.runs {
                let item = &items[*index];
                let group = image_group(
                    &mut self.images,
                    &mut self.layer_cache,
                    gpu,
                    pipes,
                    view.view.id,
                    item,
                )?;
                let has_depth_map = item.has_depth_map();
                if slot == Slot::Camera {
                    let mut start = range.start;
                    for run in self.upload.instances[range.start as usize..range.end as usize]
                        .chunk_by(|a, b| a.silhouette_enabled() == b.silhouette_enabled())
                    {
                        let end = start + run.len() as u32;
                        if run[0].silhouette_enabled() {
                            silhouettes.push((start..end, group.clone(), has_depth_map));
                        }
                        start = end;
                    }
                }
                batches.push((range.clone(), group, has_depth_map));
            }
            if !self.upload.instances.is_empty() {
                let bytes = bytemuck::cast_slice(&self.upload.instances);
                let size = bytes.len() as u64;
                if draws
                    .buffers
                    .as_ref()
                    .is_some_and(|b| b.storage.size() < size)
                {
                    draws.buffers = None;
                }
                let buffers = draws.buffers.get_or_insert_with(|| {
                    Buffers::new(gpu, pipes, size.next_power_of_two().min(max))
                });
                gpu.write_buffer(&buffers.storage, 0, bytes);
                gpu.write_buffer(&buffers.uniform, 0, bytemuck::bytes_of(&uniform));
            }
        }
        let scene_lighting_layout = if kind == Pass::Color && !batches.is_empty() {
            Some(
                gpu.scene_lighting_layout()
                    .ok_or(WgpuRenderError::InvalidTarget(
                        "3D sprite color pass requires the scene lighting layout",
                    ))?,
            )
        } else {
            None
        };
        draws.pipeline = batches.iter().any(|(_, _, dm)| !*dm).then(|| {
            pipes.pipeline(
                gpu.device(),
                gpu.pipeline_cache(),
                PipelineSpec {
                    kind,
                    attachment: view.color_format,
                    samples,
                    mirrored,
                    has_depth_map: false,
                },
                scene_lighting_layout,
            )
        });
        draws.depth_map_pipeline = batches.iter().any(|(_, _, dm)| *dm).then(|| {
            pipes.pipeline(
                gpu.device(),
                gpu.pipeline_cache(),
                PipelineSpec {
                    kind,
                    attachment: view.color_format,
                    samples,
                    mirrored,
                    has_depth_map: true,
                },
                scene_lighting_layout,
            )
        });
        draws.batches = batches;
        draws.silhouettes = silhouettes;
        if !draws.batches.is_empty() {
            draws.last_used = self.frame;
        }
        draws.ready = true;
        gpu.record_draw_calls(draws.batches.len());
        Ok(())
    }
}

fn sample_optional_image(
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    image: &Option<Arc<ImageAsset>>,
) -> Result<
    (
        wgpu::TextureView,
        Option<GpuAllocationId>,
        PhysicalImageRevision,
    ),
    WgpuRenderError,
> {
    match image {
        Some(i) => {
            // Pin small or single-mip sprites. Larger sheets request mip zero
            // at fixed priority and may temporarily sample a coarser resident mip.
            if i.mip_level_count() <= 1 || i.extent().width.max(i.extent().height) <= 128 {
                gpu.submit_mip_demand(ImageMipDemand::pinned(i.content_hash()));
            } else {
                gpu.submit_mip_demand(ImageMipDemand::new(i.content_hash(), 0, 64));
            }
            let (view, alloc, rev) = gpu.sampled_image_with_residency(i)?;
            Ok((view, tracked(alloc), rev))
        }
        None => Ok((gpu.white_image()?, None, PhysicalImageRevision::ZERO)),
    }
}

fn image_group(
    images: &mut ResidencyBindGroupCache<SpriteImageKey>,
    layer_cache: &mut LayerCompositeCache,
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    pipes: &Pipelines,
    view_id: RenderViewId,
    item: &Item,
) -> Result<wgpu::BindGroup, WgpuRenderError> {
    let (albedo_view, albedo_id, albedo_rev, normal_view, normal_id, normal_rev) =
        if !item.layers.is_empty() {
            let composited = layer_cache.resolve(gpu, view_id, &item.layers)?;
            let normal_view = match composited.normal_view {
                Some(view) => view,
                None => gpu.white_image()?,
            };
            (
                composited.albedo_view,
                composited.allocation_id,
                PhysicalImageRevision::ZERO,
                normal_view,
                composited.allocation_id,
                PhysicalImageRevision::ZERO,
            )
        } else {
            let (av, aid, arev) = sample_optional_image(gpu, &item.quad.image)?;
            let (nv, nid, nrev) = sample_optional_image(gpu, &item.normal)?;
            (av, aid, arev, nv, nid, nrev)
        };
    let (depth_view, depth_id, depth_rev) = if item.has_depth_map() {
        sample_optional_image(gpu, &item.depth_map)?
    } else {
        (gpu.white_image()?, None, PhysicalImageRevision::ZERO)
    };
    let key = (
        [albedo_view.clone(), normal_view.clone(), depth_view.clone()],
        [albedo_rev, normal_rev, depth_rev],
    );
    Ok(images.optional(key, [albedo_id, normal_id, depth_id], || {
        bind_group(
            gpu.device(),
            "sprite images",
            &pipes.layouts[1],
            &[
                texture_binding(0, &albedo_view),
                texture_binding(1, &normal_view),
                sampler_binding(2, &pipes.linear),
                texture_binding(3, &depth_view),
            ],
        )
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Sprite3dShadowPolicy;
    use nara_render_core::gpu::{DeviceLifecycle, GpuAllocation};

    #[test]
    fn singular_shadow_projections_fall_back_to_a_finite_direction() {
        assert_eq!(shadow_light(Mat4::ZERO, Vec3::X), Vec3::NEG_X.extend(0.));
        assert_eq!(shadow_light(Mat4::NAN, Vec3::NAN), Vec3::NEG_Z.extend(0.));
        assert_eq!(shadow_light(Mat4::IDENTITY, Vec3::X), Vec4::Z);
    }

    #[test]
    fn epoch_changes_drop_all_slots_and_idle_shadows_expire_independently() {
        let mut resources = Resources::default();
        let id = RenderViewId::try_acquire().unwrap();
        let epoch = DeviceLifecycle::default().begin_request().unwrap();
        resources.bind_epoch(epoch);
        for slot in [Slot::Camera, Slot::Local(1), Slot::Cascade(2)] {
            resources.slots.entry((id, slot)).or_default();
        }
        resources.bind_epoch(epoch);
        for _ in 0..CACHE_FRAMES {
            resources.begin();
        }
        assert_eq!(resources.slots.len(), 3);
        resources.begin();
        assert_eq!(resources.slots.len(), 1);
        assert!(resources.slots.contains_key(&(id, Slot::Camera)));
        resources.bind_epoch(DeviceLifecycle::default().begin_request().unwrap());
        assert!(resources.slots.is_empty());
    }

    #[test]
    fn untracked_bindings_survive_while_retired_allocations_are_pruned() {
        let mut cache = ResidencyBindGroupCache::<u32, u32>::default();
        let allocation = GpuAllocation::default();
        let ids = [
            tracked(GpuAllocationId::UNTRACKED),
            tracked(allocation.id()),
        ];
        assert_eq!(cache.optional(1, ids, || 10), 10);
        cache.begin_frame();
        assert_eq!(cache.optional(1, ids, || 20), 10);
        drop(allocation);
        cache.begin_frame();
        assert!(cache.is_empty());
    }

    #[test]
    fn storage_admission_counts_only_drawable_local_casters() {
        let flags = wgpu::DownlevelFlags::all();
        let features = wgpu::Features::empty();
        let mut limits = wgpu::Limits::default();
        for missing in [
            wgpu::DownlevelFlags::VERTEX_STORAGE,
            wgpu::DownlevelFlags::FRAGMENT_STORAGE,
        ] {
            assert!(storage_limit(flags - missing, &limits, features).is_err());
        }
        assert!(storage_limit(flags, &limits, features).is_ok());

        // Color pipeline binds group(0) instance SSBO + group(3) scene lighting (5 SSBOs) = 6 total.
        for (storage_buffers, expected_ok) in
            [(0, false), (4, false), (5, false), (6, true), (8, true)]
        {
            let restricted = wgpu::Limits {
                max_storage_buffers_per_shader_stage: storage_buffers,
                ..wgpu::Limits::default()
            };
            assert_eq!(
                storage_limit(flags, &restricted, features).is_ok(),
                expected_ok,
                "max_storage_buffers_per_shader_stage={storage_buffers}"
            );
        }
        let low_groups = wgpu::Limits {
            max_bind_groups: 3,
            ..wgpu::Limits::default()
        };
        assert!(storage_limit(flags, &low_groups, features).is_err());

        let size = size_of::<SpriteInstanceGpu>() as u64;
        limits.max_storage_buffer_binding_size = size - 1;
        assert!(storage_limit(flags, &limits, features).is_err());
        limits.max_storage_buffer_binding_size = size;
        let max = storage_limit(flags, &limits, features).unwrap();
        let local = crate::tests::sprite().with_cast_local_shadows(true);
        let items = super::super::tests::extracted_items([
            local.clone().with_cast_local_shadows(false),
            local.clone().with_shadow_policy(Sprite3dShadowPolicy::None),
            local,
        ]);
        let pack = |i: &Item| i.instance(Vec3::ZERO, None, Some(Vec3::Z.extend(1.)));
        let mut upload = Upload::default();
        assert!(matches!(
            upload.pack(&items, Slot::Cascade(0), max, pack),
            Err(WgpuRenderError::Capacity(_))
        ));
        upload.pack(&items, Slot::Local(0), max, pack).unwrap();
        assert_eq!(upload.instances.len(), 1);
        assert_eq!(upload.runs, [(0..1, 0)]);
    }
}
