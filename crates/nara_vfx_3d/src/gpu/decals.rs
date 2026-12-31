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
// Keep idle decal texture-array pages warm across ~3 seconds at 60 FPS so moving
// cameras and transient decals do not thrash Texture2DArray allocations.
const IDLE_PAGE_FRAMES: u64 = 180;

type DecalQuery = (
    Entity,
    &'static Decal3d,
    &'static GlobalTransform,
    &'static InheritedVisibility,
);

#[derive(Default)]
pub(super) struct DecalScene {
    query: CachedQuery<DecalQuery>,
    pub(super) lit: crate::LitDecalSnapshot3d,
    items: Vec<Decal>,
    frusta: Vec<(RenderLayers, Frustum)>,
}

impl DecalScene {
    pub(super) fn projected(&self) -> bool {
        !self.items.is_empty()
    }
    pub(super) fn capture(
        &mut self,
        world: &World,
        frusta: impl Iterator<Item = (RenderLayers, Frustum)>,
    ) {
        self.items.clear();
        self.lit.items.clear();
        self.frusta.clear();
        self.frusta.extend(frusta);
        let time = world
            .get_resource::<nara_app::VirtualTime>()
            .map_or(0., |t| t.elapsed_seconds());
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
            let Some(mut projector) = Decal::new(entity, *decal, pose.into(), layers) else {
                continue;
            };
            let pbr = world.get::<crate::DecalPbrMaterial3d>(entity);
            let slot = world
                .get::<DecalMaterial3d>(entity)
                .and_then(|m| m.texture.as_ref())
                .or_else(|| pbr?.albedo_texture.as_ref());
            let resolve = |slot| AssetResolver::resolve(world, slot).value.cloned();
            let rect = frame_rect(*decal, time);
            if !rect.is_finite() || rect.z <= 0. || rect.w <= 0. {
                continue;
            }
            if decal.mode == crate::DecalMode3d::ClusteredLitPbr {
                let default = crate::DecalPbrMaterial3d::default();
                let m = pbr.unwrap_or(&default);
                self.lit.items.push(nara_render_data_3d::LitDecalItem3d {
                    entity,
                    world: pose,
                    layers,
                    bounds: projector.bounds,
                    half_extents: decal.half_extents,
                    color: decal.color,
                    coverage: decal.coverage,
                    order: decal.order,
                    uv_rect: rect,
                    angle_fade: decal.angle_fade,
                    distance_fade: decal.distance_fade,
                    albedo_texture: resolve(m.albedo_texture.as_ref().or(slot)),
                    normal_texture: resolve(m.normal_texture.as_ref()),
                    normal_rg: m.normal_rg,
                    orm_texture: resolve(m.orm_texture.as_ref()),
                    roughness: m.roughness,
                    metallic: m.metallic,
                    normal_strength: m.normal_strength,
                    emissive_strength: m.emissive_strength,
                    affect_mask: m.affect_mask,
                });
            } else if self.frusta.iter().any(|(l, f)| projector.in_view(*l, f)) {
                projector.image = resolve(slot);
                projector.data.uv_rect = rect.to_array();
                self.items.push(projector);
            }
        }
        self.lit
            .items
            .sort_unstable_by_key(|d| (d.order, d.entity.to_bits()));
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

fn frame_rect(decal: Decal3d, time: f64) -> nara_core::Vec4 {
    let mut r = decal.uv_rect;
    if let Some(f) = decal.flipbook
        && let Some(n) = f.columns.checked_mul(f.rows)
        && n > f.first_frame
    {
        let count = f.frame_count.clamp(1, n - f.first_frame);
        let tick = (time * f64::from(f.frames_per_second)) as u64;
        let frame = f.first_frame
            + if f.looping {
                (tick % u64::from(count)) as u32
            } else {
                tick.min(u64::from(count - 1)) as u32
            };
        r.z /= f.columns as f32;
        r.w /= f.rows as f32;
        r.x += (frame % f.columns) as f32 * r.z;
        r.y += (frame / f.columns) as f32 * r.w;
    }
    r.z = r.z.min(1. - r.x) - (-r.x).max(0.);
    r.w = r.w.min(1. - r.y) - (-r.y).max(0.);
    r.x = r.x.max(0.);
    r.y = r.y.max(0.);
    r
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
                layer: 0,
                flags: 0,
                uv_rect: decal.uv_rect.to_array(),
                angle_fade: decal.angle_fade.map_or([0.15, 0.45], |f| {
                    [f.end_radians.cos(), f.start_radians.cos()]
                }),
                distance_fade: decal.distance_fade.map_or([0.; 2], |f| [f.start, f.end]),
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
    layer: u32,
    flags: u32,
    uv_rect: [f32; 4],
    angle_fade: [f32; 2],
    distance_fade: [f32; 2],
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

#[derive(Default, Clone, Copy, Debug)]
pub struct DecalStats {
    pub visible: usize,
    pub admitted: usize,
    pub dropped: usize,
    pub projected_draw_runs: usize,
    pub cluster_bytes: usize,
    pub lit_decal_count: usize,
}
#[derive(Default, Clone, nara_ecs::Resource)]
pub struct DecalDiagnostics(std::sync::Arc<std::sync::Mutex<DecalStats>>);
impl DecalDiagnostics {
    pub fn latest(&self) -> DecalStats {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    pub(super) fn publish(&self, s: DecalStats) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = s;
    }
}
struct Page {
    extent: [u32; 2],
    hashes: Vec<ImageContentHash>,
    view: wgpu::TextureView,
    last_used: u64,
}
fn page_layers(backend: wgpu::Backend, [width, height]: [u32; 2], count: usize) -> u32 {
    nara_render_core::gpu::gl_safe_d2_array_layers(backend, width, height, count.max(1) as u32)
}
fn page_fits(
    backend: wgpu::Backend,
    extent: [u32; 2],
    count: usize,
    limits: &wgpu::Limits,
) -> bool {
    let layers = page_layers(backend, extent, count);
    layers <= limits.max_texture_array_layers
        && extent.iter().all(|&v| v <= limits.max_texture_dimension_2d)
        && u64::from(extent[0]) * u64::from(extent[1]) <= (16 * 1024 * 1024) / u64::from(layers)
}
fn decal_pixels(image: &nara_asset::image::ImageAsset) -> nara_render_data_3d::DecalPixels {
    use nara_render_data_3d::{DecalPixels, DecalTextureRole3d};
    DecalPixels::new(image, DecalTextureRole3d::Albedo).unwrap_or_else(|_| {
        // UVs are already packed for this layer. Fill its complete sampled rectangle.
        let size = image.extent();
        DecalPixels {
            width: size.width,
            height: size.height,
            pixels: vec![[0x3c00; 4]; size.width as usize * size.height as usize],
        }
    })
}
pub(super) struct GpuDecals {
    pub(super) diagnostics: Option<DecalDiagnostics>,
    pages: Vec<Page>,
    sources: Vec<usize>,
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
            diagnostics: None,
            pages: vec![],
            sources: vec![],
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
    pub(super) fn prewarm(
        &mut self,
        ctx: &nara_render_3d::EffectPsoContext3d<'_>,
        view: nara_render_3d::EffectPsoView3d,
    ) -> nara_render_3d::PsoPrewarmOutcome {
        use nara_render_3d::PsoPrewarmOutcome::*;
        match self.pipeline(
            ctx,
            ctx.device.into(),
            (view.color_format, view.sample_count),
            0,
        ) {
            Ok(Some((_, hit))) => Resident { cache_hit: hit },
            Ok(None) => Pending,
            Err(
                WgpuRenderError::PipelineRequirements { .. }
                | WgpuRenderError::Device(_)
                | WgpuRenderError::InvalidTarget(_),
            ) => Unsupported,
            Err(_) => Failed,
        }
    }

    fn pipeline(
        &mut self,
        ctx: &nara_render_3d::EffectPsoContext3d<'_>,
        gpu: nara_render_core::gpu::PipelineDevice<'_>,
        key: (wgpu::TextureFormat, u32),
        frame: u64,
    ) -> Result<Option<(DecalPipeline, bool)>, WgpuRenderError> {
        let (format, count) = key;
        if count > 1 && !ctx.per_sample_shading {
            return Err(WgpuRenderError::InvalidTarget(
                "multisampled decals require per-sample shading",
            ));
        }
        if self
            .gpu
            .as_ref()
            .is_some_and(|g| g.pipelines.check_device(ctx.device).is_err())
        {
            self.clear_caches();
        }
        if let Some(hit) = self
            .gpu
            .as_mut()
            .and_then(|g| g.pipelines.resident(&key, frame))
        {
            return Ok(Some((hit, true)));
        }
        let entries = decal_entries(count == 4);
        nara_render_core::gpu::PipelineTarget::Raster {
            colors: &[format],
            samples: count,
            depth: None,
            vertex_buffers: 0,
        }
        .admit(gpu, LABEL, &[&entries])?;
        if !ctx.allow_dispatch {
            return Ok(None);
        }
        let pipelines = self.gpu.get_or_insert_with(|| {
            DecalPipelines::new(ctx.device, ctx.per_sample_shading, ctx.pipeline_cache)
        });
        Ok(Some((
            pipelines.get(&entries, format, count, frame)?,
            false,
        )))
    }

    pub(super) fn begin_frame(&mut self, frame: u64) {
        self.abort_frame();
        self.pages
            .retain(|p| frame.saturating_sub(p.last_used) <= IDLE_PAGE_FRAMES);
        self.groups.entries.retain(|(_, ids), _| live(ids));
        self.groups.begin_frame(frame);
    }

    pub(super) fn abort_frame(&mut self) {
        self.draw_groups.clear();
    }

    pub(super) fn clear_caches(&mut self) {
        self.gpu = None;
        self.pages.clear();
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
        let backend = context.adapter.get_info().backend;
        let layout = self.prepare(
            scene,
            (view, visibility, jitter),
            fog,
            excluded.is_some(),
            backend,
            &context.device.limits(),
        )?;
        let Some(layout) = layout else {
            // A view can cull every projector and still be the final multisampled writer.
            if resolve.is_some() {
                drop(begin_pass(context, color, resolve, preserve_color));
            }
            return Ok(());
        };

        let ctx = nara_render_3d::EffectPsoContext3d {
            device: context.device,
            per_sample_shading: context
                .adapter
                .get_downlevel_capabilities()
                .flags
                .contains(wgpu::DownlevelFlags::MULTISAMPLED_SHADING),
            pipeline_cache: context.pipeline_cache(),
            scene_lighting_layout: None,
            allow_dispatch: true,
        };
        let ((pipeline, bind_group_layout), _) = self
            .pipeline(
                &ctx,
                context.gpu_context().into(),
                (color.format, samples),
                frame,
            )?
            .ok_or(WgpuRenderError::InvalidTarget("decal dispatch disabled"))?;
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
            let sources = &self.sources[run.sources.clone()];
            let hashes = || sources.iter().filter_map(|&i| scene.items[i].image_hash());
            let image = if let Some(page_index) = run.cached_page {
                let page = &mut self.pages[page_index];
                page.last_used = frame;
                page.view.clone()
            } else if let Some(page) = self
                .pages
                .iter_mut()
                .find(|p| p.extent == run.extent && p.hashes.iter().copied().eq(hashes()))
            {
                page.last_used = frame;
                page.view.clone()
            } else {
                let size = wgpu::Extent3d {
                    width: run.extent[0],
                    height: run.extent[1],
                    depth_or_array_layers: page_layers(backend, run.extent, sources.len()),
                };
                let texture = context.create_texture(&wgpu::TextureDescriptor {
                    label: Some(LABEL),
                    size,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::Rgba16Float,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                });
                for (z, &index) in sources.iter().enumerate() {
                    let pixels = decal_pixels(scene.items[index].image.as_ref().unwrap());
                    let mut dest = texture.as_image_copy();
                    dest.origin.z = z as u32;
                    context.write_texture(
                        dest,
                        bytemuck::cast_slice(&pixels.pixels),
                        wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(pixels.width * 8),
                            rows_per_image: None,
                        },
                        wgpu::Extent3d {
                            width: pixels.width,
                            height: pixels.height,
                            depth_or_array_layers: 1,
                        },
                    );
                }
                let view = texture.create_view(&wgpu::TextureViewDescriptor {
                    dimension: Some(wgpu::TextureViewDimension::D2Array),
                    ..Default::default()
                });
                self.pages.push(Page {
                    extent: run.extent,
                    hashes: hashes().collect(),
                    view: view.clone(),
                    last_used: frame,
                });
                view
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
            let mut pass = begin_pass(context, color, resolve, preserve_color);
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
        backend: wgpu::Backend,
        limits: &wgpu::Limits,
    ) -> Result<Option<UploadLayout>, WgpuRenderError> {
        self.data.clear();
        self.bytes.clear();
        self.runs.clear();
        self.sources.clear();
        if let Some(d) = &self.diagnostics {
            d.publish(DecalStats {
                lit_decal_count: scene.lit.items.len(),
                ..Default::default()
            });
        }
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
            });
        let count = visible.clone().count();
        let mut visible = visible.by_ref().take(Decal3d::MAX_PER_FRAME).peekable();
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
        // Page boundaries are contiguous in compositing order. Within a page
        // texture identity only chooses a layer, never the cluster order.
        while visible.peek().is_some() {
            let first = data.len();
            let page = self.sources.len();
            let mut extent = [1u32; 2];
            boxes.clear();
            let entries = std::iter::from_fn(|| {
                let &(i, _) = visible.peek()?;
                let d = &scene.items[i];
                let mut record = d.data;
                if let Some(img) = &d.image
                    && page_fits(
                        backend,
                        [img.extent().width, img.extent().height],
                        1,
                        limits,
                    )
                {
                    let size = img.extent();
                    let next = [extent[0].max(size.width), extent[1].max(size.height)];
                    let layer = self.sources[page..]
                        .iter()
                        .position(|&j| scene.items[j].image_hash() == d.image_hash())
                        .unwrap_or(self.sources.len() - page);
                    if layer == self.sources.len() - page {
                        if !page_fits(backend, next, layer + 1, limits) {
                            return None;
                        }
                        self.sources.push(i);
                        extent = next;
                    }
                    record.layer = layer as u32;
                    record.flags = 1;
                    for (c, v) in record.uv_rect.iter_mut().enumerate() {
                        *v *= if c % 2 == 0 { size.width } else { size.height } as f32;
                    }
                }
                let (_, span) = visible.next()?;
                boxes.push(d.aabb);
                let index = data.len() as u32;
                data.push(record);
                Some((index, span))
            });
            let words = self
                .clusters
                .pack(entries, limits.max_storage_buffer_binding_size)?;
            if first == data.len() || !page_fits(backend, extent, self.sources.len() - page, limits)
            {
                return Err(CAPACITY);
            }
            // Reuse any cached page whose extent covers this run and already contains
            // every needed texture (order-independent superset match) so decals entering
            // or leaving the frustum never thrash Texture2DArray allocations.
            let run_sources = &self.sources[page..];
            let cached_page = if run_sources.is_empty() {
                self.pages.iter().position(|p| p.hashes.is_empty())
            } else {
                self.pages
                    .iter()
                    .enumerate()
                    .filter(|(_, p)| {
                        p.extent[0] >= extent[0]
                            && p.extent[1] >= extent[1]
                            && run_sources.iter().all(|&src| {
                                scene.items[src]
                                    .image_hash()
                                    .is_some_and(|h| p.hashes.contains(&h))
                            })
                    })
                    .min_by_key(|(_, p)| (p.extent != extent, p.hashes.len()))
                    .map(|(index, _)| index)
            };
            let resolved_extent = cached_page.map_or(extent, |index| self.pages[index].extent);
            for record in &mut data[first..] {
                if record.flags != 0 {
                    if let Some(page_index) = cached_page {
                        let hash = scene.items[run_sources[record.layer as usize]]
                            .image_hash()
                            .expect("textured decal source carries an image hash");
                        let mapped = self.pages[page_index]
                            .hashes
                            .iter()
                            .position(|&h| h == hash)
                            .expect("matched superset page contains every run hash");
                        record.layer = mapped as u32;
                    }
                    for (i, v) in record.uv_rect.iter_mut().enumerate() {
                        *v /= resolved_extent[i % 2] as f32;
                    }
                }
            }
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
                sources: page..self.sources.len(),
                extent: resolved_extent,
                cached_page,
                clusters,
            });
        }
        if self.runs.is_empty() {
            return Ok(None);
        }
        let decals = append_storage(&mut self.bytes, bytemuck::cast_slice(data), limits)?;
        if let Some(d) = &self.diagnostics {
            d.publish(DecalStats {
                visible: count,
                admitted: data.len(),
                dropped: count - data.len(),
                projected_draw_runs: self.runs.len(),
                cluster_bytes: self.runs.iter().map(|r| r.clusters.len()).sum(),
                lit_decal_count: scene.lit.items.len(),
            });
        }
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
    sources: Range<usize>,
    extent: [u32; 2],
    cached_page: Option<usize>,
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
    encoder: &'a mut (impl nara_render_core::gpu::PassEncoder + ?Sized),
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

#[test]
fn decal_adapter_matrix() {
    for samples in [1, 4] {
        nara_render_core::gpu::adapter_matrix::check(
            nara_render_core::gpu::PipelineTarget::Raster {
                colors: &[wgpu::TextureFormat::Rgba16Float],
                depth: None,
                samples,
                vertex_buffers: 0,
            },
            &[&decal_entries(samples > 1)],
            (2, 0),
            "Restricted-2",
        );
    }
}

fn decal_entries(multisampled: bool) -> [wgpu::BindGroupLayoutEntry; 7] {
    use wgpu::{BindingType as B, BufferBindingType as Buffer};
    let buffer = |ty| B::Buffer {
        ty,
        has_dynamic_offset: false,
        min_binding_size: None,
    };
    let depth = B::Texture {
        sample_type: wgpu::TextureSampleType::Depth,
        view_dimension: wgpu::TextureViewDimension::D2,
        multisampled,
    };
    let storage = buffer(Buffer::Storage { read_only: true });
    let types = [
        buffer(Buffer::Uniform),
        depth,
        storage,
        storage,
        depth,
        B::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2Array,
            multisampled: false,
        },
        B::Sampler(wgpu::SamplerBindingType::Filtering),
    ];
    std::array::from_fn(|i| wgpu::BindGroupLayoutEntry {
        binding: i as u32,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: types[i],
        count: None,
    })
}

type DecalPipeline = (wgpu::RenderPipeline, wgpu::BindGroupLayout);

struct DecalPipelines {
    shader: wgpu::ShaderModule,
    pipeline_cache: Option<wgpu::PipelineCache>,
    pipelines: RenderPipelineCache<(wgpu::TextureFormat, u32), wgpu::BindGroupLayout>,
}

impl DecalPipelines {
    fn new(
        device: &wgpu::Device,
        sample_shading: bool,
        cache: Option<&wgpu::PipelineCache>,
    ) -> Self {
        let source = if sample_shading {
            DECALS()
        } else {
            DECALS_1X()
        };
        Self {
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
        entries: &[wgpu::BindGroupLayoutEntry],
        format: wgpu::TextureFormat,
        count: u32,
        frame: u64,
    ) -> Result<(wgpu::RenderPipeline, wgpu::BindGroupLayout), WgpuRenderError> {
        let multisampled = count == 4;
        let shader = &self.shader;
        let pipeline_cache = self.pipeline_cache.as_ref();
        self.pipelines
            .get_or_try_create((format, count), frame, |device| {
                let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some(LABEL),
                    entries,
                });
                let pipeline_layout =
                    device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                        label: Some(LABEL),
                        bind_group_layouts: &[Some(&layout)],
                        immediate_size: 0,
                    });
                let pipeline = RasterPipeline {
                    layout: Some(&pipeline_layout),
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
                Ok((pipeline, layout))
            })
    }
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/decals/tests.rs"]
mod tests;
