use nara_render_core::gpu::ResidencyBindGroupCache;
use std::collections::HashMap;

use bytemuck::{Pod, Zeroable};
use nara_core::{Mat4, Vec2, Vec3};
use nara_ecs::World;
use nara_render_3d::{
    RenderFeature3dPrepare, RenderFeature3dView, WindField3d, atmospheric_sky_for_view,
};
use nara_render_core::{
    Extent2d, ExtractedView, RenderFramePacket, ViewDimension,
    gpu::{PooledTextureDescriptor, WgpuRenderError},
};
use nara_render_data_3d::{DayNightSample, atmosphere3d::AtmosphereParams};
use nara_scene::{WindPhase3d, WorldWind3d};

use super::{
    pipeline::{SurfacePipeline, compute_pipeline},
    resources::{
        buffer_layout, copy_uniform, sampler_entry, storage_image_layout, texture_entry,
        texture_layout, uniform_buffer, uniform_entry,
    },
};

#[derive(Default)]
pub(crate) struct VolumeAtmospheres {
    skies: HashMap<nara_render_core::RenderViewId, DayNightSample>,
}

impl VolumeAtmospheres {
    pub(crate) fn capture(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        active: impl Fn(&ExtractedView) -> bool,
    ) {
        self.skies.clear();
        self.skies.extend(
            frames
                .iter()
                .flat_map(|frame| frame.views())
                .filter(|view| view.dimension() == ViewDimension::ThreeD && active(view))
                .filter_map(|view| {
                    let (_, sky) = atmospheric_sky_for_view(world, view.camera_entity)?;
                    Some((view.id, AtmosphereParams::from(&sky).day_night_sample(1.0)))
                }),
        );
    }

    pub(crate) fn get(&self, view: &RenderFeature3dView<'_>) -> Option<&DayNightSample> {
        self.skies.get(&view.view.id)
    }
}

pub(crate) fn volume_wind(field: &WindField3d) -> (WorldWind3d, WindPhase3d) {
    let environment = field.environment();
    (environment.wind, environment.wind_phase)
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(crate) struct VolumeView {
    clip_to_relative: [[f32; 4]; 4],
    relative_to_prev_clip: [[f32; 4]; 4],
    region: nara_render_core::gpu::RegionUniform,
    image_size: [u32; 4],
    eye: [f32; 4],
    forward: [f32; 4],
    fog: [[f32; 4]; 5],
    previous_axis: [f32; 4],
    depth_axis: [f32; 4],
    reprojection: [f32; 4],
    temporal: [u32; 4],
}

pub(crate) fn rebase_previous_raster_clip(
    previous_relative: Mat4,
    current_origin: Vec3,
    previous_origin: Vec3,
) -> Mat4 {
    // Move the previous projection into the current relative space without forming an
    // absolute world-space matrix or rounding the origin delta before projection.
    let delta = current_origin.as_dvec3() - previous_origin.as_dvec3();
    let translation = previous_relative.as_dmat4() * delta.extend(1.0);
    Mat4::from_cols(
        previous_relative.x_axis,
        previous_relative.y_axis,
        previous_relative.z_axis,
        translation.as_vec4(),
    )
}

pub(crate) fn usable_projection(clip: Mat4) -> bool {
    let scale = (clip.row(3) - clip.row(2)).truncate().length();
    clip.is_finite() && scale.is_finite() && scale > 1e-6
}
#[test]
fn degenerate_previous_plane_rejects_history() {
    assert!(!usable_projection(Mat4::ZERO));
    assert!(!usable_projection(Mat4::from_scale(Vec3::splat(1e-6))));
    assert!(usable_projection(Mat4::IDENTITY));
}
/// The axial camera range before an oblique reflection replaces the depth row.
#[derive(nara_ecs::Component, Clone, Copy, PartialEq)]
pub(crate) struct CameraDepthRange {
    pub near: f32,
    pub far: f32,
}
impl CameraDepthRange {
    pub(crate) fn along(clip: Mat4, axis: Vec3) -> Self {
        let near = clip.row(3) - clip.row(2);
        let far = clip.row(2);
        let distance = |plane: nara_core::Vec4, sign: f64, fallback: f32| {
            let slope = sign * plane.truncate().as_dvec3().dot(axis.as_dvec3());
            if slope > 0. {
                (-sign * f64::from(plane.w) / slope) as f32
            } else {
                fallback
            }
        };
        Self {
            near: distance(near, 1., 0.),
            far: distance(far, -1., f32::INFINITY),
        }
    }
}
impl VolumeView {
    pub(crate) fn usable_projection(clip: Mat4) -> bool {
        usable_projection(clip)
    }

    pub(crate) fn axis(view: &RenderFeature3dView<'_>) -> Vec3 {
        view.view
            .mapping_3d()
            .and_then(|m| m.world_to_view_normal_matrix())
            .map_or(view.forward, |basis| -basis.transpose().z_axis)
            .normalize_or_zero()
    }

    /// View-space `-Z` optical axis for the previous frame, matching [`Self::axis`] even on
    /// off-axis, lens-shifted, or oblique perspective projections.
    pub(crate) fn previous_axis(view: &RenderFeature3dView<'_>) -> Vec3 {
        let fallback = view.temporal.prev_forward.normalize_or_zero();
        let perspective_axis = view.prev_raster_relative_world_to_clip.row(3).truncate();
        if perspective_axis.is_finite() && perspective_axis.length_squared() > 1e-10 {
            let axis = perspective_axis.normalize();
            if fallback != Vec3::ZERO && axis.dot(fallback) < 0.0 {
                -axis
            } else {
                axis
            }
        } else {
            fallback
        }
    }

    pub(crate) fn origin(view: &RenderFeature3dView<'_>) -> Vec3 {
        view.raster_origin()
    }

    pub(crate) fn new(
        view: &RenderFeature3dView<'_>,
        extent: Extent2d,
        distance_cap: f32,
        temporal_blend: f32,
    ) -> Self {
        let temporal = view.temporal;
        let origin = Self::origin(view);
        let relative_to_clip = view.raster_relative_world_to_clip;
        let relative_to_prev_clip = rebase_previous_raster_clip(
            view.prev_raster_relative_world_to_clip,
            origin,
            temporal.prev_origin,
        );
        let previous = Self::previous_axis(view);
        let delta = origin.as_dvec3() - temporal.prev_origin.as_dvec3();
        let valid = usable_projection(relative_to_prev_clip) && previous != Vec3::ZERO;
        let inverse = relative_to_clip.try_inverse();
        let (eye, fog) = super::lighting::relative_fog(view, inverse);
        Self {
            clip_to_relative: inverse.unwrap_or(Mat4::IDENTITY).to_cols_array_2d(),
            relative_to_prev_clip: relative_to_prev_clip.to_cols_array_2d(),
            region: view.render_region(),
            image_size: [extent.width, extent.height, extent.width, extent.height],
            eye,
            forward: Self::axis(view).extend(0.).to_array(),
            fog,
            previous_axis: previous
                .extend(previous.as_dvec3().dot(delta) as f32)
                .to_array(),
            depth_axis: Self::axis(view).extend(0.).to_array(),
            reprojection: [distance_cap, temporal_blend, 0., 0.],
            temporal: [temporal.frame_index, 0, valid.into(), 0],
        }
    }

    pub(crate) fn with_history(mut self, valid: bool, writable: bool) -> Self {
        self.temporal[3] = writable.into();
        self.temporal[1] = u32::from(valid) & self.temporal[2];
        self
    }

    pub(crate) fn with_extent(mut self, extent: Extent2d) -> Self {
        self.image_size = [extent.width, extent.height, extent.width, extent.height];
        self
    }

    pub(crate) fn previous_grid(mut self, view: &RenderFeature3dView<'_>, scale: f32) -> Self {
        if let Some(point) = view.plan.sampling.previous {
            let previous = volume_extent(
                &ExtractedView {
                    viewport: point.resolution.render_rect,
                    ..*view.view
                },
                scale,
            );
            self.image_size[2..].copy_from_slice(&[previous.width, previous.height]);
        }
        self
    }

    /// Phase at a camera origin, or the wind-only phase when no camera is supplied.
    pub(crate) fn advected_phase(
        view: Option<&RenderFeature3dView<'_>>,
        wind_phase: &WindPhase3d,
        (local_wind, local_elapsed): (Vec2, f64),
        use_world_wind: bool,
        frequency: f64,
        period: f64,
    ) -> Vec2 {
        let origin = view.map_or_else(
            || Vec2::ZERO.as_dvec2(),
            |view| crate::gpu::effective_temporal(view).world_xz_f64(Self::origin(view)),
        );
        let mut offset = origin - local_wind.as_dvec2() * local_elapsed;
        if use_world_wind {
            offset -= wind_phase.advection();
        }
        let phase = offset * frequency;
        Vec2::new(
            phase.x.rem_euclid(period) as f32,
            phase.y.rem_euclid(period) as f32,
        )
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(crate) struct VolumeWind {
    tile: [f32; 4],
    flow: [f32; 4],
}

impl VolumeWind {
    pub(crate) const CALM: Self = Self {
        tile: [0.0; 4],
        flow: [0.0; 4],
    };

    pub(crate) fn new(
        view: &RenderFeature3dView<'_>,
        (wind, phase): (WorldWind3d, WindPhase3d),
    ) -> Self {
        let tile_size = f64::from(wind.noise_scale);
        let uv = phase.tile_uv(
            crate::gpu::effective_temporal(view).world_xz_f64(VolumeView::origin(view)),
            wind.noise_scale,
        );
        // The mean flow already advances the density phase. Bound the local backtrace to a
        // fraction of the wind tile so the gust and curl warp stays stable over long runtimes.
        let distance = phase.wave_phase().clamp(0.0, tile_size * 0.25) as f32;
        Self {
            tile: [
                uv.x,
                uv.y,
                wind.noise_scale.recip(),
                wind.gust_strength * phase.gust_cosine(),
            ],
            flow: [
                wind.direction.x,
                wind.direction.y,
                distance,
                wind.turbulence,
            ],
        }
    }
}

pub(crate) fn volume_extent(view: &ExtractedView, scale: f32) -> Extent2d {
    Extent2d {
        width: (view.viewport.physical_width as f32 * scale)
            .ceil()
            .max(1.0) as u32,
        height: (view.viewport.physical_height as f32 * scale)
            .ceil()
            .max(1.0) as u32,
    }
}

pub(crate) fn volume_texture(view: &ExtractedView, scale: f32) -> PooledTextureDescriptor {
    volume_descriptor(volume_extent(view, scale))
}

pub(crate) fn compact_extent(extent: Extent2d) -> Extent2d {
    Extent2d {
        width: extent.width.div_ceil(2),
        height: extent.height.div_ceil(2),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum VolumeMode {
    DenseResolve,
    SparseResolve,
    Refresh,
    SingleFrame,
}

impl VolumeMode {
    fn select(checkerboard: bool, active: bool, valid: bool) -> Self {
        match (checkerboard, active, valid) {
            (_, false, _) => Self::SingleFrame,
            (false, true, _) => Self::DenseResolve,
            (true, true, false) => Self::Refresh,
            (true, true, true) => Self::SparseResolve,
        }
    }

    fn grids(self, extent: Extent2d, checkerboard: bool) -> (Extent2d, Extent2d) {
        match self {
            Self::SparseResolve => (compact_extent(extent), extent),
            Self::SingleFrame if checkerboard => (compact_extent(extent), compact_extent(extent)),
            _ => (extent, extent),
        }
    }
}

pub(crate) fn volume_descriptor(extent: Extent2d) -> PooledTextureDescriptor {
    PooledTextureDescriptor {
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::STORAGE_BINDING,
        ..PooledTextureDescriptor::target(extent, wgpu::TextureFormat::Rgba16Float)
    }
}

pub(crate) struct VolumeInputs<'a> {
    pub(crate) raymarch_scope: &'static str,
    pub(crate) resolve_scope: &'static str,
    pub(crate) extent: Extent2d,
    pub(crate) scale: f32,
    pub(crate) depth: &'a wgpu::TextureView,
    // Pass-owned cloud noise has no pool token. Only godrays sample cascades.
    pub(crate) source: (
        &'a wgpu::TextureView,
        Option<nara_render_core::gpu::GpuAllocationId>,
    ),
    pub(crate) sampler: &'a wgpu::Sampler,
    pub(crate) weather: Option<[wgpu::BindGroupEntry<'a>; 2]>,
    pub(crate) wind_field: &'a nara_render_3d::WindField3d,
    /// A repeat sampler for passes whose source sampler is a comparison sampler.
    pub(crate) wind_sampler: Option<&'a wgpu::Sampler>,
}

type VolumeKey = (
    [wgpu::TextureView; 8],
    Option<[wgpu::TextureView; 2]>,
    wgpu::Sampler,
    Option<wgpu::Sampler>,
    VolumeMode,
);
#[derive(Clone)]
struct VolumeBindings {
    raymarch: wgpu::BindGroup,
    resolve: Option<wgpu::BindGroup>,
    writes_history: bool,
    composite: wgpu::BindGroup,
    reactive: Option<wgpu::BindGroup>,
}

#[derive(Clone, Copy)]
pub(crate) enum VolumeStage {
    Raymarch,
    Resolve,
    Composite(super::PipelineKey),
}

/// Each cold dispatch builds at most one pipeline. Draw takes the prepared
/// layouts together with the pipelines so cached bind groups remain compatible.
pub(crate) struct VolumePipelines {
    raymarch: Option<(wgpu::ComputePipeline, wgpu::BindGroupLayout)>,
    resolve: Option<(wgpu::ComputePipeline, wgpu::BindGroupLayout)>,
    composite: SurfacePipeline,
    entries: VolumeLayoutEntries,
    shader: wgpu::ShaderModule,
    label: &'static str,
}
impl VolumePipelines {
    pub(crate) fn admit(
        device: nara_render_core::gpu::PipelineDevice<'_>,
        checkerboard: bool,
        inputs: &[wgpu::BindGroupLayoutEntry],
        stage: VolumeStage,
        workgroups: [[u32; 3]; 2],
    ) -> Result<(), WgpuRenderError> {
        let entries = layout_entries(checkerboard, inputs);
        match stage {
            VolumeStage::Raymarch => nara_render_core::gpu::PipelineTarget::admit_compute(
                device,
                "raymarch",
                &[&entries.raymarch],
                workgroups[0],
                0,
            ),
            VolumeStage::Resolve => nara_render_core::gpu::PipelineTarget::admit_compute(
                device,
                "resolve_history",
                &[&entries.resolve],
                workgroups[1],
                0,
            ),
            VolumeStage::Composite(key) => {
                key.target(0)
                    .admit(device, "volume composite", &[&entries.composite])
            }
        }
    }

    pub(crate) fn new(
        device: &wgpu::Device,
        pipeline_cache: Option<&wgpu::PipelineCache>,
        label: &'static str,
        shader: wgpu::ShaderModule,
        blend: wgpu::BlendState,
        checkerboard: bool,
        raymarch_inputs: &[wgpu::BindGroupLayoutEntry],
    ) -> Self {
        let entries = layout_entries(checkerboard, raymarch_inputs);
        Self {
            raymarch: None,
            resolve: None,
            composite: SurfacePipeline::with_blend(
                device,
                pipeline_cache,
                label,
                shader.clone(),
                &entries.composite,
                Some(blend),
                None,
            ),
            label,
            shader,
            entries,
        }
    }
    pub(crate) fn resident(&self, stage: &VolumeStage) -> bool {
        match stage {
            VolumeStage::Raymarch => self.raymarch.is_some(),
            VolumeStage::Resolve => self.resolve.is_some(),
            VolumeStage::Composite(key) => self.composite.resident(*key),
        }
    }
    pub(crate) fn ensure(
        &mut self,
        device: &wgpu::Device,
        pipeline_cache: Option<&wgpu::PipelineCache>,
        stage: VolumeStage,
    ) {
        let shader = &self.shader;
        let pipeline = |entry, entries| {
            let bindings = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some(entry),
                entries,
            });
            let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(entry),
                bind_group_layouts: &[Some(&bindings)],
                immediate_size: 0,
            });
            (
                compute_pipeline(device, pipeline_cache, shader, Some(&layout), entry),
                bindings,
            )
        };
        match stage {
            VolumeStage::Raymarch => {
                self.raymarch
                    .get_or_insert_with(|| pipeline("raymarch", &self.entries.raymarch));
            }
            VolumeStage::Resolve => {
                self.resolve
                    .get_or_insert_with(|| pipeline("resolve_history", &self.entries.resolve));
            }
            VolumeStage::Composite(key) => {
                self.composite.pipeline(device, self.label, key);
            }
        }
    }
}

pub(crate) struct VolumePass {
    label: &'static str,
    checkerboard: bool,
    history_slot: &'static str,
    geometry_slot: &'static str,
    raymarch_layout: wgpu::BindGroupLayout,
    resolve_layout: wgpu::BindGroupLayout,
    raymarch: wgpu::ComputePipeline,
    resolve: wgpu::ComputePipeline,
    workgroups: [[u32; 3]; 2],
    composite: SurfacePipeline,
    uniform: wgpu::Buffer,
    dummy_geometry: wgpu::TextureView,
    bindings: ResidencyBindGroupCache<VolumeKey, VolumeBindings>,
    active: Option<VolumeBindings>,
    draw: Option<wgpu::RenderPipeline>,
    reactive: Option<SurfacePipeline>,
    mask: Option<wgpu::RenderPipeline>,
}

struct VolumeLayoutEntries {
    raymarch: Vec<wgpu::BindGroupLayoutEntry>,
    resolve: [wgpu::BindGroupLayoutEntry; 7],
    composite: [wgpu::BindGroupLayoutEntry; 3],
}

fn layout_entries(
    checkerboard: bool,
    raymarch_inputs: &[wgpu::BindGroupLayoutEntry],
) -> VolumeLayoutEntries {
    let compute = wgpu::ShaderStages::COMPUTE;
    let fragment = wgpu::ShaderStages::FRAGMENT;
    let depth = |stage| {
        texture_layout(
            1,
            stage,
            wgpu::TextureSampleType::Depth,
            wgpu::TextureViewDimension::D2,
        )
    };
    let sampled = |binding, stage| {
        texture_layout(
            binding,
            stage,
            wgpu::TextureSampleType::Float { filterable: false },
            wgpu::TextureViewDimension::D2,
        )
    };
    let uniform = |visibility| buffer_layout(0, visibility, wgpu::BufferBindingType::Uniform);
    let mut raymarch_entries = vec![
        uniform(compute),
        depth(compute),
        storage_image_layout(3),
        storage_image_layout(6),
        texture_layout(
            12,
            compute,
            wgpu::TextureSampleType::Float { filterable: true },
            wgpu::TextureViewDimension::D2,
        ),
    ];
    raymarch_entries.extend_from_slice(raymarch_inputs);
    VolumeLayoutEntries {
        raymarch: raymarch_entries,
        resolve: [
            uniform(compute),
            depth(compute),
            sampled(2, compute),
            storage_image_layout(3),
            if checkerboard {
                storage_image_layout(6)
            } else {
                sampled(7, compute)
            },
            sampled(8, compute),
            sampled(9, compute),
        ],
        composite: [uniform(fragment), depth(fragment), sampled(2, fragment)],
    }
}

#[cfg(test)]
pub(crate) fn check_volume_layouts(
    name: &str,
    checkerboard: bool,
    inputs: &[wgpu::BindGroupLayoutEntry],
) {
    use nara_render_3d::assert_webgpu_core_layout as check;
    let entries = layout_entries(checkerboard, inputs);
    assert_eq!(
        entries
            .raymarch
            .iter()
            .filter(|entry| matches!(entry.ty, wgpu::BindingType::StorageTexture { .. }))
            .count(),
        VolumePass::STORAGE_TEXTURES as usize
    );
    use nara_render_core::gpu::PipelineTarget::Compute;
    use nara_render_core::gpu::adapter_matrix::check as matrix;
    matrix(Compute, &[&entries.raymarch], (0, 2), "Mali-like-3");
    if checkerboard {
        matrix(Compute, &[&entries.resolve], (0, 2), "Mali-like-3");
    } else {
        matrix(Compute, &[&entries.resolve], (0, 1), "Restricted-1");
    }
    matrix(
        crate::gpu::raster_target(0),
        &[&entries.composite],
        (0, 0),
        "Restricted-1",
    );
    check(&format!("{name} raymarch"), &[&entries.raymarch]);
    check(&format!("{name} resolve"), &[&entries.resolve]);
    check(&format!("{name} composite"), &[&entries.composite]);
}

impl VolumePass {
    // Raymarch writes both radiance and geometry, including for non-checkerboard views.
    const STORAGE_TEXTURES: u32 = 2;

    pub(crate) fn supported(caps: nara_render_core::gpu::GpuCapabilitiesSummary) -> bool {
        caps.supports_compute_storage_textures_count(Self::STORAGE_TEXTURES)
    }

    pub(crate) fn new<T: Pod>(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        label: &'static str,
        mut pipelines: VolumePipelines,
        checkerboard: bool,
        (slots, workgroups): ([&'static str; 2], [[u32; 3]; 2]),
    ) -> Self {
        let device = gpu.device();
        let pipeline_cache = gpu.pipeline_cache();
        pipelines.ensure(device, pipeline_cache, VolumeStage::Raymarch);
        pipelines.ensure(device, pipeline_cache, VolumeStage::Resolve);
        let (raymarch, raymarch_layout) = pipelines.raymarch.unwrap();
        let (resolve, resolve_layout) = pipelines.resolve.unwrap();
        let dummy_geometry = gpu
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("nara_volume_fallback_geometry"),
                size: wgpu::Extent3d {
                    width: 1,
                    height: 1,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba16Float,
                usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
                texture_binding_view_dimension: None,
            })
            .create_view(&Default::default());
        Self {
            label,
            checkerboard,
            history_slot: slots[0],
            geometry_slot: slots[1],
            raymarch_layout,
            resolve_layout,
            raymarch,
            resolve,
            workgroups,
            reactive: checkerboard.then(|| {
                let [uniform, _, color] = pipelines.entries.composite;
                let previous = wgpu::BindGroupLayoutEntry {
                    binding: 8,
                    ..color
                };
                SurfacePipeline::with_blend(
                    device,
                    pipeline_cache,
                    label,
                    pipelines.shader,
                    &[uniform, color, previous],
                    None,
                    None,
                )
            }),
            mask: None,
            composite: pipelines.composite,
            uniform: uniform_buffer::<T>(gpu, label),
            dummy_geometry,
            bindings: ResidencyBindGroupCache::rotating(64),
            active: None,
            draw: None,
        }
    }

    pub(crate) fn composite(&mut self) -> &mut SurfacePipeline {
        &mut self.composite
    }
    pub(crate) fn uniform(&self) -> &wgpu::Buffer {
        &self.uniform
    }

    pub(crate) fn clear_draw(&mut self) {
        self.draw = None;
        self.mask = None;
        self.active = None;
    }

    pub(crate) fn history_written(&self) -> bool {
        self.draw.is_some()
            && self
                .active
                .as_ref()
                .is_some_and(|bindings| bindings.writes_history)
    }

    pub(crate) fn prune_bindings(&mut self, enabled: bool) {
        self.clear_draw();
        if enabled {
            self.bindings.begin_frame();
        } else {
            self.bindings.clear();
        }
    }

    pub(crate) fn prepare<T: Pod>(
        &mut self,
        view: &RenderFeature3dView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        input: VolumeInputs<'_>,
        reuse_history: bool,
        uniform: impl FnOnce(bool, bool, Extent2d) -> T,
    ) -> Result<(), WgpuRenderError> {
        let device = gpu.device();
        let key = super::PipelineKey::from(view);
        if !self.composite.resident(key) {
            VolumePipelines::admit(
                gpu.gpu_context().into(),
                self.checkerboard,
                &[],
                VolumeStage::Composite(key),
                self.workgroups,
            )?;
        }
        let raw = gpu.scratch_texture().ok_or(WgpuRenderError::InvalidTarget(
            "volume requires graph scratch",
        ))?;
        let raw_residency = gpu.scratch_residency();
        let resolution = view.plan.resolution;
        let allocation_view = ExtractedView {
            viewport: nara_render_core::ViewportRect::from_extent(resolution.render_allocation)
                .ok_or(WgpuRenderError::InvalidTarget("invalid volume capacity"))?,
            ..*view.view
        };
        let descriptor = volume_texture(&allocation_view, input.scale);
        let id = view.view.id;
        let pairs = match gpu.prepare_history_group(
            id,
            [
                (self.history_slot, descriptor, view.temporal.reset_lighting),
                (self.geometry_slot, descriptor, view.temporal.reset_geometry),
            ],
        ) {
            Ok(pairs) => Some(pairs),
            Err(WgpuRenderError::TargetsBusy) => None,
            Err(error) => return Err(error),
        };
        let temporal_active = pairs.is_some();
        let (
            current,
            previous,
            current_token,
            previous_token,
            geometry,
            prev_geometry,
            geometry_token,
            prev_geometry_token,
            history_valid,
        ) = match pairs {
            Some([color, geometry]) => (
                color.current.clone(),
                color.prev.cloned(),
                Some(color.current_residency),
                color.prev_residency,
                geometry.current.clone(),
                geometry.prev.cloned(),
                Some(geometry.current_residency),
                geometry.prev_residency,
                color.history_valid && geometry.history_valid && !view.temporal.reset_lighting,
            ),
            _ => (
                raw.clone(),
                None,
                raw_residency,
                None,
                self.dummy_geometry.clone(),
                None,
                None,
                None,
                false,
            ),
        };
        // Checkerboard parity and packed geometry offsets belong to one active grid.
        let resized =
            view.plan.sampling.previous.is_some_and(|p| {
                p.resolution.render_rect.extent() != resolution.render_rect.extent()
            });
        let history_valid = history_valid
            && reuse_history
            && !(self.checkerboard && resized)
            && !view.temporal.reset_geometry;
        // A reset writes both histories directly. A busy group has no history to publish:
        // march a complete smaller image into the color half and composite that grid.
        let mode = VolumeMode::select(self.checkerboard, temporal_active, history_valid);
        let (march, grid) = mode.grids(input.extent, self.checkerboard);
        let textures = [
            input.depth,
            input.source.0,
            raw,
            &current,
            previous.as_ref().unwrap_or(raw),
            &geometry,
            prev_geometry.as_ref().unwrap_or(&geometry),
            &input.wind_field.noise,
        ];
        let residency = [
            view.opaque_depth_residency,
            input.source.1,
            raw_residency,
            current_token,
            previous_token,
            geometry_token,
            prev_geometry_token,
            Some(input.wind_field.noise_residency),
        ];
        let weather = input.weather.as_ref().map(|entries| {
            entries.each_ref().map(|e| match e.resource {
                wgpu::BindingResource::TextureView(v) => v.clone(),
                _ => unreachable!("weather texture"),
            })
        });
        let key = (
            textures.map(Clone::clone),
            weather,
            input.sampler.clone(),
            input.wind_sampler.cloned(),
            mode,
        );
        let bindings = self.bindings.optional(key, residency, || {
            let group = |layout: &wgpu::BindGroupLayout, entries: &[wgpu::BindGroupEntry<'_>]| {
                nara_render_core::gpu::GpuContext::create_bind_group(
                    device,
                    &wgpu::BindGroupDescriptor {
                        label: Some(self.label),
                        layout,
                        entries,
                    },
                )
            };
            let mut raymarch = vec![
                uniform_entry::<T>(&self.uniform, 0),
                texture_entry(1, input.depth),
                texture_entry(
                    3,
                    if mode == VolumeMode::Refresh {
                        &current
                    } else {
                        raw
                    },
                ),
                texture_entry(4, input.source.0),
                sampler_entry(5, input.sampler),
                texture_entry(6, &geometry),
                texture_entry(12, &input.wind_field.noise),
            ];
            if let Some(entries) = input.weather {
                raymarch.extend(entries);
            }
            if let Some(sampler) = input.wind_sampler {
                raymarch.push(sampler_entry(13, sampler));
            }
            VolumeBindings {
                raymarch: group(&self.raymarch_layout, &raymarch),
                writes_history: temporal_active,
                resolve: if matches!(mode, VolumeMode::DenseResolve | VolumeMode::SparseResolve) {
                    Some(group(
                        &self.resolve_layout,
                        &[
                            uniform_entry::<T>(&self.uniform, 0),
                            texture_entry(1, input.depth),
                            texture_entry(2, raw),
                            texture_entry(3, &current),
                            texture_entry(if self.checkerboard { 6 } else { 7 }, &geometry),
                            texture_entry(8, textures[4]),
                            texture_entry(9, textures[6]),
                        ],
                    ))
                } else {
                    None
                },
                reactive: self.reactive.as_ref().map(|pass| {
                    group(
                        &pass.bindings,
                        &[
                            uniform_entry::<T>(&self.uniform, 0),
                            texture_entry(2, &current),
                            texture_entry(8, previous.as_ref().unwrap_or(&current)),
                        ],
                    )
                }),
                composite: group(
                    &self.composite.bindings,
                    &[
                        uniform_entry::<T>(&self.uniform, 0),
                        texture_entry(1, input.depth),
                        texture_entry(2, &current),
                    ],
                ),
            }
        });
        copy_uniform(
            gpu,
            self.label,
            &self.uniform,
            &uniform(history_valid, temporal_active, grid),
        )?;
        let dispatch = |gpu: &mut RenderFeature3dPrepare<'_, '_>,
                        pipeline: &wgpu::ComputePipeline,
                        group: &wgpu::BindGroup,
                        workgroup,
                        extent: Extent2d| {
            let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some(self.label),
                timestamp_writes: None,
            });
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, group, &[]);
            let [x, y, z] = crate::shader::builtin::dispatch::dispatch_workgroups_2d(
                [extent.width, extent.height],
                workgroup,
            );
            pass.dispatch_workgroups(x, y, z);
        };
        gpu.record_scope(input.raymarch_scope, |gpu| {
            dispatch(
                gpu,
                &self.raymarch,
                &bindings.raymarch,
                self.workgroups[0],
                march,
            );
        });
        if let Some(resolve_group) = &bindings.resolve {
            gpu.record_scope(input.resolve_scope, |gpu| {
                dispatch(gpu, &self.resolve, resolve_group, self.workgroups[1], grid);
            });
        }
        if temporal_active {
            gpu.mark_history_written(id, self.history_slot);
            gpu.mark_history_written(id, self.geometry_slot);
        }
        self.active = Some(bindings);
        self.draw = Some(self.composite.pipeline(device, self.label, view.into()));
        gpu.record_draw_calls(1);
        Ok(())
    }

    pub(crate) fn prepare_mask(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        view: &RenderFeature3dView<'_>,
    ) {
        if self.active.is_some()
            && let Some(pipeline) = &mut self.reactive
        {
            self.mask = Some(pipeline.reactive(gpu.device(), view.into()));
            gpu.record_draw_calls(1);
        }
    }
    pub(crate) fn record_mask(&self, pass: &mut wgpu::RenderPass<'_>) {
        if let (Some(pipeline), Some(group)) = (
            &self.mask,
            self.active.as_ref().and_then(|b| b.reactive.as_ref()),
        ) {
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, group, &[]);
            pass.draw(0..3, 0..1);
        }
    }
    pub(crate) fn record(&self, pass: &mut wgpu::RenderPass<'_>) {
        if let (Some(pipeline), Some(bindings)) = (&self.draw, self.active.as_ref()) {
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &bindings.composite, &[]);
            pass.draw(0..3, 0..1);
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/volume.rs"]
mod tests;
