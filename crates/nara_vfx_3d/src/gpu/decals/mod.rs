use super::common::{self, DeviceState, SyncCell};
use nara_render_core::{
    RenderTarget, RenderViewId,
    gpu::{GpuAllocation, GpuByteBudget, GpuByteReservation, ResidencyBindGroupCache},
};
use std::ops::Range;

use crate::shader::builtin::{DECALS, DECALS_1X};
use bytemuck::{Pod, Zeroable};
use nara_asset::{
    AssetResolver,
    image::{ImageAsset, ImageContentHash, SamplerDescriptor},
};
use nara_core::{BoundingSphere, Mat3, Mat4, Vec3, ViewMapping3d};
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
    CameraGeometry3d as Camera, DecalFrustum3d, DecalTargets3d, EffectView3d, ViewJitter3d,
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
    frusta: Vec<(RenderLayers, DecalFrustum3d)>,
}

impl DecalScene {
    pub(super) fn projected(&self) -> bool {
        !self.items.is_empty()
    }
    pub(super) fn capture(
        &mut self,
        world: &World,
        frusta: impl Iterator<Item = (RenderLayers, DecalFrustum3d)>,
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
        frustum: &DecalFrustum3d,
    ) -> bool {
        self.items.iter().any(|decal| {
            visibility.sees(decal.entity, decal.layers) && frustum.intersects_sphere(decal.bounds)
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
    half: Vec3,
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
            || decal
                .angle_fade
                .is_some_and(|f| !f.start_radians.is_finite() || !f.end_radians.is_finite())
            || decal
                .distance_fade
                .is_some_and(|f| !f.start.is_finite() || !f.end.is_finite())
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
            half,
            order: (decal.order, entity.to_bits()),
            layers,
            image: None,
        })
    }

    fn in_view(&self, layers: RenderLayers, frustum: &DecalFrustum3d) -> bool {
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
    pub oversized_textures: usize,
    pub texture_budget_fallbacks: usize,
    pub admitted: usize,
    pub dropped: usize,
    pub projected_draw_runs: usize,
    pub cluster_bytes: usize,
    pub lit_decal_count: usize,
}
#[derive(Default, Clone, nara_ecs::Resource)]
pub struct DecalDiagnostics(std::sync::Arc<SyncCell<DecalRecords>>);
#[derive(Default)]
struct DecalRecords {
    latest: DecalStats,
    views: std::collections::HashMap<(RenderTarget, RenderViewId), DecalStats>,
}
impl DecalDiagnostics {
    pub fn latest(&self) -> DecalStats {
        self.0.lock().latest
    }
    pub fn view(&self, target: RenderTarget, id: RenderViewId) -> Option<DecalStats> {
        self.0.lock().views.get(&(target, id)).copied()
    }
    pub(super) fn publish(&self, target: RenderTarget, id: RenderViewId, s: DecalStats) {
        let mut records = self.0.lock();
        records.latest = s;
        records.views.insert((target, id), s);
    }
}
mod pages;
use pages::*;
mod pipeline;
use pipeline::*;
pub(super) struct GpuDecals {
    pub(super) diagnostics: Option<DecalDiagnostics>,
    pages: DecalPageCache,
    stats: DecalStats,
    visible: Vec<(usize, Vec3, nara_render_3d::clusters::ClusterSpan)>,
    sources: Vec<usize>,
    gpu: Option<DeviceState<DecalPipelines>>,
    groups: ResidencyBindGroupCache<DecalGroupKey>,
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
            pages: Default::default(),
            stats: Default::default(),
            visible: vec![],
            sources: vec![],
            groups: common::group_cache(),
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
        self.pages.begin_frame(frame);
        if let Some(d) = &self.diagnostics {
            d.0.lock().views.clear();
        }
        self.groups.begin_frame();
    }
    pub(super) fn set_budget(&mut self, limit: u64) {
        self.pages.set_limit(limit);
    }

    pub(super) fn abort_frame(&mut self) {
        self.draw_groups.clear();
    }

    pub(super) fn clear_caches(&mut self) {
        self.gpu = None;
        self.pages.clear();
        self.groups.clear();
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
            raster_origin,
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
        let epoch = context.gpu_context().epoch();
        self.pages.bind_epoch(epoch);
        if self
            .gpu
            .as_ref()
            .is_some_and(|g| g.stale(context.device, Some(epoch)))
        {
            self.clear_caches();
        }
        let target = context.frame.target().logical_id();
        let layout = self.prepare_with_origin(
            scene,
            (view, Some(raster_origin), visibility, jitter),
            fog,
            excluded.is_some(),
            backend,
            &context.device.limits(),
        )?;
        if let Some(d) = &self.diagnostics {
            d.publish(target, view.id, self.stats);
        }
        let Some(layout) = layout else {
            // A view can cull every projector and still be the final multisampled writer.
            if resolve.is_some() {
                drop(begin_pass(context, color, resolve, preserve_color));
            }
            return Ok(());
        };

        let ctx = nara_render_3d::EffectPsoContext3d {
            device: context.device,
            per_sample_shading: common::per_sample_shading(context.adapter),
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
        if let Some(gpu) = &mut self.gpu {
            gpu.epoch = Some(epoch);
        }
        self.resolve_pages(context, scene, frame, backend)?;
        if self.stats.texture_budget_fallbacks > 0 {
            self.bytes[layout.decals.clone()].copy_from_slice(bytemuck::cast_slice(&self.data));
            if let Some(d) = &self.diagnostics {
                d.publish(target, view.id, self.stats);
            }
        }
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
        groups.try_reserve(self.runs.len()).map_err(|_| CAPACITY)?;
        for run in &self.runs {
            let image = self.pages.binding(run.page)?;
            let ids = [
                Some(buffer_alloc),
                depth_residency,
                excluded_alloc,
                run.page,
            ];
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
            groups.push(self.groups.optional(key, ids, create));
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

    #[cfg(test)]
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
        self.prepare_with_origin(
            scene,
            (view, None, visibility, jitter),
            fog,
            has_excluded_depth,
            backend,
            limits,
        )
    }

    fn prepare_with_origin(
        &mut self,
        scene: &DecalScene,
        (view, raster_origin, visibility, jitter): (
            &ExtractedView,
            Option<Vec3>,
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
        self.stats = DecalStats {
            lit_decal_count: scene.lit.items.len(),
            ..Default::default()
        };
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
        let origin = raster_origin.unwrap_or_else(|| camera.relative_origin(None));
        const INVALID: WgpuRenderError =
            WgpuRenderError::InvalidTarget("3D decals require a valid relative projection");
        let relative_mapping = ViewMapping3d::new(camera.relative_clip(origin)).ok_or(INVALID)?;
        let relative_camera = Camera::new(relative_mapping).ok_or(INVALID)?;
        let relative_to_clip = jitter.raster_clip(relative_mapping.world_to_clip_matrix());
        let clip_to_relative = jitter.raster_clip_inverse(relative_mapping.clip_to_world_matrix());
        let frustum = Frustum::from_clip_matrix(relative_to_clip).ok_or(INVALID)?;
        let grid = ClusterGrid::new(relative_camera, viewport, jitter);
        // Capture order is blend order. Spend the per-view budget after culling.
        let visible = scene.items.iter().enumerate().filter_map(|(index, decal)| {
            let rel_center = (decal.bounds.center().as_dvec3() - origin.as_dvec3()).as_vec3();
            let bounds = BoundingSphere::new(rel_center, decal.bounds.radius())?;
            if !visibility.sees_sphere(decal.entity, decal.layers, Some((&frustum, bounds))) {
                return None;
            }
            let span = grid.sphere(rel_center, bounds.radius())?;
            Some((index, rel_center, span))
        });
        self.visible.clear();
        self.visible
            .try_reserve(scene.items.len().min(Decal3d::MAX_PER_FRAME))
            .map_err(|_| CAPACITY)?;
        for pair in visible {
            self.stats.visible += 1;
            if self.visible.len() < Decal3d::MAX_PER_FRAME {
                self.visible.push(pair);
            }
        }
        let mut visible = self.visible.drain(..).peekable();
        if visible.peek().is_none() {
            return Ok(None);
        }
        let mut relative_fog = fog.relative_to(origin);
        relative_fog.set_near_center(relative_camera.near_center);
        let fog_camera = FogCamera::new(relative_camera, relative_fog);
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
                let &(i, rel_center, _) = visible.peek()?;
                let d = &scene.items[i];
                let mut record = d.data;
                record.center = rel_center.extend(1.0).to_array();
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
                } else if d.image.is_some() {
                    self.stats.oversized_textures += 1;
                }
                let (_, _, span) = visible.next()?;
                boxes.push(nara_core::Aabb3d::new(
                    rel_center - d.half,
                    rel_center + d.half,
                )?);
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
                None
            } else {
                self.pages
                    .entries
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
            let resolved_extent =
                cached_page.map_or(extent, |index| self.pages.entries[index].extent);
            for record in &mut data[first..] {
                if record.flags != 0 {
                    if let Some(page_index) = cached_page {
                        let hash = scene.items[run_sources[record.layer as usize]]
                            .image_hash()
                            .expect("textured decal source carries an image hash");
                        let mapped = self.pages.entries[page_index]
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
                relative_to_clip,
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
                page: cached_page.map(|index| self.pages.entries[index].allocation.id()),
                records: first..data.len(),
                clusters,
            });
        }
        if self.runs.is_empty() {
            return Ok(None);
        }
        let decals = append_storage(&mut self.bytes, bytemuck::cast_slice(data), limits)?;
        self.stats.admitted = data.len();
        self.stats.dropped = self.stats.visible - data.len();
        self.stats.projected_draw_runs = self.runs.len();
        self.stats.cluster_bytes = self.runs.iter().map(|r| r.clusters.len()).sum();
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
    page: Option<GpuAllocationId>,
    records: Range<usize>,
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

#[cfg(test)]
#[path = "../../../tests/unit/gpu/decals/tests.rs"]
mod tests;
