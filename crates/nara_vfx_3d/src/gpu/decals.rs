use std::ops::Range;

use crate::shader::builtin::{DECALS, DECALS_1X};
use bytemuck::{Pod, Zeroable};
use nara_asset::{
    AssetResolver,
    image::{ImageAsset, ImageContentHash, SamplerDescriptor},
};
use nara_core::{BoundingSphere, Mat3, Mat4};
use nara_ecs::{CachedQuery, Entity, World};
use nara_render_core::{
    ExtractedView,
    gpu::{
        GpuAllocationId, RasterPipeline, RenderPassContext, RenderPipelineCache, RenderTargetView,
        WgpuRenderError, begin_raster_pass, bind_group, buffer_binding, color_attachment,
        sampler_binding, set_viewport, texture_binding, validate_viewport,
    },
};
use nara_render_data::RenderLayers;
use nara_scene::spatial::{Frustum, GlobalTransform, InheritedVisibility};

use crate::vfx::{Decal3d, DecalCoverage3d, DecalMaterial3d};

use nara_render_3d::{
    CameraGeometry3d as Camera, DecalTargets3d, EffectView3d, ViewJitter3d,
    clusters::{ClusterGrid, ClusterLists, ClusterView},
    view_fog::{FogCamera, ViewFog},
};

const LABEL: &str = "nara_3d_decals";
const CAPACITY: WgpuRenderError = WgpuRenderError::Capacity("3D decal upload");

type DecalQuery = (
    Entity,
    &'static Decal3d,
    &'static GlobalTransform,
    &'static InheritedVisibility,
);

#[derive(Default)]
pub(super) struct DecalScene {
    query: CachedQuery<DecalQuery>,
    items: Vec<Decal>,
    frusta: Vec<(RenderLayers, Frustum)>,
}

impl DecalScene {
    pub(super) fn capture(
        &mut self,
        world: &World,
        frusta: impl Iterator<Item = (RenderLayers, Frustum)>,
    ) {
        self.items.clear();
        self.frusta.clear();
        self.frusta.extend(frusta);
        if self.frusta.is_empty() {
            return;
        }
        for (entity, decal, transform, visibility) in self.query.iter(world) {
            if !visibility.get() {
                continue;
            }
            let layers = world
                .get::<RenderLayers>(entity)
                .copied()
                .unwrap_or_default();
            let pose = world
                .get_resource::<nara_render_data::CameraPresentationPoses>()
                .map_or_else(
                    || transform.affine(),
                    |poses| poses.resolve(entity, transform),
                );
            if let Some(mut projector) = Decal::new(entity, *decal, pose.into(), layers)
                && self
                    .frusta
                    .iter()
                    .any(|(layers, frustum)| projector.in_view(*layers, frustum))
            {
                let slot = world
                    .get::<DecalMaterial3d>(entity)
                    .and_then(|material| material.texture.as_ref());
                projector.image = AssetResolver::resolve(world, slot).value.cloned();
                self.items.push(projector);
            }
        }
        self.items.sort_unstable_by_key(|decal| decal.order);
    }

    pub(super) fn has_for_view(
        &self,
        visibility: &nara_render_3d::ViewVisibility,
        frustum: &Frustum,
    ) -> bool {
        self.items.iter().any(|decal| {
            visibility.sees_sphere(decal.entity, decal.layers, Some((frustum, decal.bounds)))
        })
    }
}

struct Decal {
    entity: Entity,
    data: DecalData,
    bounds: BoundingSphere,
    aabb: nara_core::Aabb3d,
    order: (i32, u64),
    layers: RenderLayers,
    image: Option<ImageAsset>,
}

impl Decal {
    fn new(entity: Entity, decal: Decal3d, transform: Mat4, layers: RenderLayers) -> Option<Self> {
        let (elliptical, feather) = match decal.coverage {
            DecalCoverage3d::Box { feather } => (0, feather),
            DecalCoverage3d::Ellipse { feather } => (1, feather),
        };
        let color = [decal.color.r, decal.color.g, decal.color.b, decal.color.a];
        if !decal.half_extents.is_finite()
            || decal.half_extents.min_element() <= 0.0
            || !feather.is_finite()
            || !color.iter().all(|channel| channel.is_finite())
            || color[3] <= 0.0
        {
            return None;
        }
        let world_from_local = Mat3::from_mat4(transform) * Mat3::from_diagonal(decal.half_extents);
        let center = transform.w_axis;
        // An overflowing determinant can give try_inverse a finite zero matrix.
        if !center.is_finite() || !world_from_local.determinant().is_finite() {
            return None;
        }
        let local_from_center = world_from_local.try_inverse()?;
        let [x, y, z] = [
            world_from_local.x_axis,
            world_from_local.y_axis,
            world_from_local.z_axis,
        ]
        .map(|axis| axis.as_dvec3());
        // The farthest corner of the transformed box bounds even a sheared hierarchy.
        // Opposite corners have the same length.
        let radius = [x + y + z, x + y - z, x - y + z, x - y - z]
            .into_iter()
            .map(|corner| corner.length())
            .fold(0.0, f64::max) as f32;
        let bounds = BoundingSphere::new(center.truncate(), radius)?;
        let half = (x.abs() + y.abs() + z.abs()).as_vec3();
        let aabb = nara_core::Aabb3d::new(center.truncate() - half, center.truncate() + half)?;
        let [r, g, b, a] = color;
        Some(Self {
            entity,
            data: DecalData {
                local_from_center: [
                    local_from_center.x_axis,
                    local_from_center.y_axis,
                    local_from_center.z_axis,
                ]
                .map(|axis| axis.extend(0.0).to_array()),
                center: center.to_array(),
                color: [r.max(0.0), g.max(0.0), b.max(0.0), a.min(1.0)],
                feather: feather.clamp(0.0, 1.0),
                elliptical,
                textured: 0,
                _padding: 0,
            },
            bounds,
            aabb,
            order: (decal.order, entity.to_bits()),
            layers,
            image: None,
        })
    }

    fn in_view(&self, layers: RenderLayers, frustum: &Frustum) -> bool {
        layers.intersects(self.layers) && frustum.intersects_sphere(self.bounds)
    }

    fn image_hash(&self) -> Option<ImageContentHash> {
        self.image.as_ref().map(ImageAsset::content_hash)
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct DecalData {
    local_from_center: [[f32; 4]; 3],
    center: [f32; 4],
    color: [f32; 4],
    feather: f32,
    elliptical: u32,
    textured: u32,
    _padding: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct DecalView {
    clip_to_relative: [[f32; 4]; 4],
    viewport: [u32; 4],
    cluster: ClusterView,
    fog_camera: FogCamera,
    has_excluded_depth: u32,
    _padding: [u32; 3],
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct DecalGroupKey {
    layout: wgpu::BindGroupLayout,
    buffer: wgpu::Buffer,
    view: Range<usize>,
    decals: Range<usize>,
    clusters: Range<usize>,
    depth: wgpu::TextureView,
    excluded: wgpu::TextureView,
    image: wgpu::TextureView,
    sampler: wgpu::Sampler,
}

type Residency = [Option<GpuAllocationId>; 3];
type DecalGroups<K, V> =
    super::active_groups::ActiveGroups<(K, Residency), V, { Decal3d::MAX_PER_FRAME }>;

fn live(ids: &Residency) -> bool {
    ids.iter().flatten().all(|id| id.is_live())
}

// The scratch allocation is reusable. Its references must never outlive recording,
// even when a later image in the run list is still being uploaded.
struct DrawGroups<'a, T>(&'a mut Vec<T>);
impl<T> Drop for DrawGroups<'_, T> {
    fn drop(&mut self) {
        self.0.clear();
    }
}

pub(super) struct GpuDecals {
    gpu: Option<DecalPipelines>,
    groups: DecalGroups<DecalGroupKey, wgpu::BindGroup>,
    data: Vec<DecalData>,
    clusters: ClusterLists,
    bytes: Vec<u8>,
    runs: Vec<DecalRun>,
    draw_groups: Vec<wgpu::BindGroup>,
    boxes: Vec<nara_core::Aabb3d>,
}

impl Default for GpuDecals {
    fn default() -> Self {
        Self {
            gpu: None,
            groups: DecalGroups::new(),
            data: Vec::new(),
            clusters: ClusterLists::default(),
            bytes: Vec::new(),
            runs: Vec::new(),
            draw_groups: Vec::new(),
            boxes: Vec::new(),
        }
    }
}

impl GpuDecals {
    pub(super) fn begin_frame(&mut self, frame: u64) {
        self.abort_frame();
        self.groups.entries.retain(|(_, ids), _| live(ids));
        self.groups.begin_frame(frame);
    }

    pub(super) fn abort_frame(&mut self) {
        self.draw_groups.clear();
    }

    pub(super) fn clear_caches(&mut self) {
        self.gpu = None;
        self.groups.entries.clear();
        self.draw_groups.clear();
    }

    /// Loads scene color and reconstructs the projection at the matching depth sample.
    /// All texture runs share a render pass and its optional MSAA resolve.
    pub(super) fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        scene: &DecalScene,
        view: EffectView3d<'_>,
        targets: DecalTargets3d<'_>,
    ) -> Result<(), WgpuRenderError> {
        self.draw_groups.clear();
        let EffectView3d {
            view,
            visibility,
            jitter,
            fog,
            frame,
            ..
        } = view;
        let samples = validate_targets(view, &targets)?;
        let DecalTargets3d {
            depth,
            depth_residency,
            excluded,
            excluded_residency,
            color,
            resolve,
            preserve_color,
        } = targets;
        let layout = self.prepare(
            scene,
            (view, visibility, jitter),
            fog,
            excluded.is_some(),
            &context.device.limits(),
        )?;
        let Some(layout) = layout else {
            // A view can cull every projector and still be the final multisampled writer.
            if resolve.is_some() {
                drop(begin_pass(context.encoder, color, resolve, preserve_color));
            }
            return Ok(());
        };

        if self
            .gpu
            .as_ref()
            .is_some_and(|gpu| gpu.pipelines.check_device(context.device).is_err())
        {
            self.clear_caches();
        }
        let gpu = self.gpu.get_or_insert_with(|| {
            DecalPipelines::new(context.device, context.adapter, context.pipeline_cache())
        });
        let (pipeline, bind_group_layout) = gpu.get(color.format, samples, frame)?;
        let (buffer, buffer_alloc) = context.upload_buffer_with_allocation(
            "nara_3d_decal_frame",
            wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::STORAGE,
            &self.bytes,
        )?;
        let sampler = context.image_sampler(SamplerDescriptor::LINEAR_CLAMP);
        let excluded_depth = excluded.unwrap_or(depth).view;
        let excluded_alloc = excluded_residency.or(depth_residency);
        let scratch = DrawGroups(&mut self.draw_groups);
        let groups = &mut *scratch.0;
        let ids = [Some(buffer_alloc), depth_residency, excluded_alloc];
        let cacheable = live(&ids);
        groups.try_reserve(self.runs.len()).map_err(|_| CAPACITY)?;
        for run in &self.runs {
            let image = match &scene.items[run.texture_source].image {
                Some(image) => context.sampled_image(image)?,
                None => context.white_image()?,
            };
            let key = DecalGroupKey {
                layout: bind_group_layout.clone(),
                buffer: buffer.clone(),
                view: layout.view.clone(),
                decals: layout.decals.clone(),
                clusters: run.clusters.clone(),
                depth: depth.view.clone(),
                excluded: excluded_depth.clone(),
                image: image.clone(),
                sampler: sampler.clone(),
            };
            let create = || {
                bind_group(
                    context.device,
                    LABEL,
                    &bind_group_layout,
                    &[
                        buffer_entry(0, &buffer, &layout.view),
                        texture_binding(1, depth.view),
                        buffer_entry(2, &buffer, &layout.decals),
                        buffer_entry(3, &buffer, &run.clusters),
                        texture_binding(4, excluded_depth),
                        texture_binding(5, &image),
                        sampler_binding(6, &sampler),
                    ],
                )
            };
            let group = if cacheable {
                self.groups.get(&(key, ids), frame, create)
            } else {
                create()
            };
            groups.push(group);
        }
        {
            context.insert_debug_marker("3d.decals");
            let mut pass = begin_pass(context.encoder, color, resolve, preserve_color);
            set_viewport(&mut pass, view.viewport);
            pass.set_pipeline(&pipeline);
            for (group, run) in groups.iter().zip(&self.runs) {
                let rect = run.scissor;
                pass.set_scissor_rect(
                    rect.physical_x,
                    rect.physical_y,
                    rect.physical_width,
                    rect.physical_height,
                );
                pass.set_bind_group(0, group, &[]);
                pass.draw(0..3, 0..1);
            }
            set_viewport(&mut pass, view.viewport);
        }
        context.record_world_instances(self.data.len());
        context.record_draw_calls(groups.len());
        Ok(())
    }

    fn prepare(
        &mut self,
        scene: &DecalScene,
        (view, visibility, jitter): (
            &ExtractedView,
            &nara_render_3d::ViewVisibility,
            ViewJitter3d,
        ),
        fog: ViewFog,
        has_excluded_depth: bool,
        limits: &wgpu::Limits,
    ) -> Result<Option<UploadLayout>, WgpuRenderError> {
        self.data.clear();
        self.bytes.clear();
        self.runs.clear();
        if scene.items.is_empty() {
            return Ok(None);
        }
        let camera =
            view.mapping_3d()
                .and_then(Camera::new)
                .ok_or(WgpuRenderError::InvalidTarget(
                    "3D decals require a valid 3D camera",
                ))?;
        let viewport = view.viewport;
        let frustum =
            Frustum::from_clip_matrix(jitter.raster_clip(camera.mapping.world_to_clip_matrix()))
                .ok_or(WgpuRenderError::InvalidTarget(
                    "3D decals require a valid frustum",
                ))?;
        let grid = ClusterGrid::new(camera, viewport, jitter);
        // Capture sorts by blend order and entity. Each view spends its budget only on
        // projectors that overlap its layers and frustum and can be assigned to its grid.
        let mut visible = scene
            .items
            .iter()
            .enumerate()
            .filter(|(_, decal)| {
                visibility.sees_sphere(decal.entity, decal.layers, Some((&frustum, decal.bounds)))
            })
            .filter_map(|(index, decal)| {
                let span = grid.sphere(decal.bounds.center(), decal.bounds.radius())?;
                Some((index, span))
            })
            .take(Decal3d::MAX_PER_FRAME)
            .peekable();
        if visible.peek().is_none() {
            return Ok(None);
        }
        let fog_camera = FogCamera::new(camera, fog);
        let clip_to_relative = jitter.raster_clip_inverse(
            Mat4::from_translation(-fog_camera.origin()) * camera.mapping.clip_to_world_matrix(),
        );
        let uniform = DecalView {
            clip_to_relative: clip_to_relative.to_cols_array_2d(),
            viewport: [
                viewport.physical_x,
                viewport.physical_y,
                viewport.physical_width,
                viewport.physical_height,
            ],
            cluster: grid.view,
            fog_camera,
            has_excluded_depth: u32::from(has_excluded_depth),
            _padding: [0; 3],
        };
        let uniform = bytemuck::bytes_of(&uniform);
        if uniform.len() as u64 > limits.max_uniform_buffer_binding_size {
            return Err(CAPACITY);
        }
        self.bytes
            .try_reserve(uniform.len())
            .map_err(|_| CAPACITY)?;
        self.bytes.extend_from_slice(uniform);
        let data = &mut self.data;
        let capacity = scene.items.len().min(Decal3d::MAX_PER_FRAME);
        data.try_reserve(capacity).map_err(|_| CAPACITY)?;
        self.runs.try_reserve(capacity).map_err(|_| CAPACITY)?;
        let boxes = &mut self.boxes;
        boxes.clear();
        boxes.try_reserve(capacity).map_err(|_| CAPACITY)?;
        // Draw the runs bottom to top. Group only adjacent textures in the visible list so each
        // cluster retains its composition order, including repeated textures in later runs.
        while let Some(&(texture_source, _)) = visible.peek() {
            let texture = scene.items[texture_source].image_hash();
            boxes.clear();
            let entries = std::iter::from_fn(|| {
                let &(index, _) = visible.peek()?;
                let decal = &scene.items[index];
                if decal.image_hash() != texture {
                    return None;
                }
                let (_, span) = visible.next()?;
                boxes.push(decal.aabb);
                let index = data.len() as u32;
                data.push(DecalData {
                    textured: u32::from(texture.is_some()),
                    ..decal.data
                });
                Some((index, span))
            });
            let words = self
                .clusters
                .pack(entries, limits.max_storage_buffer_binding_size)?;
            let Some(scissor) = nara_render_core::gpu::projected_scissor(
                jitter.raster_clip(camera.mapping.world_to_clip_matrix()),
                viewport,
                boxes.iter().copied(),
            ) else {
                continue;
            };
            let clusters = append_storage(&mut self.bytes, bytemuck::cast_slice(words), limits)?;
            self.runs.push(DecalRun {
                scissor,
                texture_source,
                clusters,
            });
        }
        if self.runs.is_empty() {
            return Ok(None);
        }
        let decals = append_storage(&mut self.bytes, bytemuck::cast_slice(data), limits)?;
        Ok(Some(UploadLayout {
            view: 0..uniform.len(),
            decals,
        }))
    }
}

struct UploadLayout {
    view: Range<usize>,
    decals: Range<usize>,
}

struct DecalRun {
    scissor: nara_render_core::ViewportRect,
    texture_source: usize,
    clusters: Range<usize>,
}

fn append_storage(
    bytes: &mut Vec<u8>,
    storage: &[u8],
    limits: &wgpu::Limits,
) -> Result<Range<usize>, WgpuRenderError> {
    let start = bytes
        .len()
        .checked_next_multiple_of(limits.min_storage_buffer_offset_alignment as usize)
        .ok_or(CAPACITY)?;
    let end = start.checked_add(storage.len()).ok_or(CAPACITY)?;
    if storage.len() as u64 > limits.max_storage_buffer_binding_size
        || end as u64 > limits.max_buffer_size
    {
        return Err(CAPACITY);
    }
    bytes.try_reserve(end - bytes.len()).map_err(|_| CAPACITY)?;
    bytes.resize(start, 0);
    bytes.extend_from_slice(storage);
    Ok(start..end)
}

fn buffer_entry<'a>(
    binding: u32,
    buffer: &'a wgpu::Buffer,
    range: &Range<usize>,
) -> wgpu::BindGroupEntry<'a> {
    buffer_binding(
        binding,
        buffer,
        range.start as u64,
        wgpu::BufferSize::new(range.len() as u64),
    )
}

fn validate_targets(
    view: &ExtractedView,
    targets: &DecalTargets3d<'_>,
) -> Result<u32, WgpuRenderError> {
    let color = targets.color;
    validate_viewport(view.viewport, color.extent)?;
    let samples = color.view.texture().sample_count();
    let matching_depth = |depth: RenderTargetView<'_>| {
        let texture = depth.view.texture();
        depth.extent == color.extent
            && depth.format == wgpu::TextureFormat::Depth32Float
            && texture.sample_count() == samples
            && texture
                .usage()
                .contains(wgpu::TextureUsages::TEXTURE_BINDING)
    };
    if !matching_depth(targets.depth)
        || targets.excluded.is_some_and(|depth| !matching_depth(depth))
        || !matches!(samples, 1 | 4)
        || targets.resolve.is_some_and(|resolve| {
            samples != 4
                || resolve.format != color.format
                || resolve.extent != color.extent
                || resolve.view.texture().sample_count() != 1
        })
    {
        return Err(WgpuRenderError::InvalidTarget(
            "invalid 3D decal attachments",
        ));
    }
    Ok(samples)
}

fn begin_pass<'a>(
    encoder: &'a mut wgpu::CommandEncoder,
    color: RenderTargetView<'_>,
    resolve: Option<RenderTargetView<'_>>,
    preserve_color: bool,
) -> wgpu::RenderPass<'a> {
    let store = if preserve_color {
        wgpu::StoreOp::Store
    } else {
        wgpu::StoreOp::Discard
    };
    begin_raster_pass(
        encoder,
        LABEL,
        &[color_attachment(
            color.view,
            wgpu::LoadOp::Load,
            resolve.map(|resolve| (resolve.view, store)),
        )],
        None,
    )
}

struct DecalPipelines {
    sample_shading: bool,
    shader: wgpu::ShaderModule,
    pipeline_cache: Option<wgpu::PipelineCache>,
    pipelines: RenderPipelineCache<(wgpu::TextureFormat, u32), wgpu::BindGroupLayout>,
}

impl DecalPipelines {
    fn new(
        device: &wgpu::Device,
        adapter: &wgpu::Adapter,
        cache: Option<&wgpu::PipelineCache>,
    ) -> Self {
        let sample_shading = adapter
            .get_downlevel_capabilities()
            .flags
            .contains(wgpu::DownlevelFlags::MULTISAMPLED_SHADING);
        let source = if sample_shading {
            DECALS()
        } else {
            DECALS_1X()
        };
        Self {
            sample_shading,
            shader: device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(LABEL),
                source: wgpu::ShaderSource::Wgsl(source.into()),
            }),
            pipeline_cache: cache.cloned(),
            pipelines: RenderPipelineCache::new(device, 8),
        }
    }

    fn get(
        &mut self,
        format: wgpu::TextureFormat,
        count: u32,
        frame: u64,
    ) -> Result<(wgpu::RenderPipeline, wgpu::BindGroupLayout), WgpuRenderError> {
        let multisampled = count == 4;
        if multisampled && !self.sample_shading {
            return Err(WgpuRenderError::InvalidTarget(
                "multisampled decals require per-sample shading",
            ));
        }
        let shader = &self.shader;
        let pipeline_cache = self.pipeline_cache.as_ref();
        self.pipelines
            .get_or_try_create((format, count), frame, |device| {
                let pipeline = RasterPipeline {
                    vertex: (
                        shader,
                        if multisampled {
                            "vs_fullscreen_msaa"
                        } else {
                            "vs_fullscreen"
                        },
                    ),
                    samples: count,
                    cache: pipeline_cache,
                    ..RasterPipeline::fullscreen(
                        LABEL,
                        shader,
                        if multisampled {
                            "fs_decals_msaa"
                        } else {
                            "fs_decals"
                        },
                        &[Some(wgpu::ColorTargetState {
                            format,
                            blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                    )
                }
                .create(device);
                let layout = pipeline.get_bind_group_layout(0);
                Ok((pipeline, layout))
            })
    }
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/decals/tests.rs"]
mod tests;
