use nara_render_core::gpu::GpuAllocationId;
use std::collections::{HashMap, VecDeque};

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
use nara_render_data::{DayNightSample, atmosphere3d::AtmosphereParams};
use nara_scene::{EnvironmentFrame3d, EnvironmentHistory3d, WindPhase3d, WorldWind3d};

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
    environment: Option<EnvironmentFrame3d>,
    phase: Option<WindPhase3d>,
}

impl VolumeAtmospheres {
    pub(crate) fn capture(&mut self, world: &World, frames: &[&RenderFramePacket], enabled: bool) {
        self.skies.clear();
        self.environment = world
            .get_resource::<EnvironmentHistory3d>()
            .map(|history| *history.current());
        self.phase = world.get_resource::<WindPhase3d>().copied();
        if enabled {
            self.skies.extend(
                frames
                    .iter()
                    .flat_map(|frame| frame.views())
                    .filter(|view| view.dimension() == ViewDimension::ThreeD)
                    .filter_map(|view| {
                        let (_, sky) = atmospheric_sky_for_view(world, view.camera_entity)?;
                        Some((view.id, AtmosphereParams::from(&sky).day_night_sample(1.0)))
                    }),
            );
        }
    }

    pub(crate) fn get(&self, view: &RenderFeature3dView<'_>) -> Option<&DayNightSample> {
        self.skies.get(&view.view.id)
    }

    pub(crate) fn wind(&self, field: &WindField3d) -> (WorldWind3d, WindPhase3d) {
        self.environment.map_or_else(
            || {
                (
                    field.params,
                    self.phase.unwrap_or_else(|| {
                        WindPhase3d::at_time(&field.params, f64::from(field.time_seconds))
                    }),
                )
            },
            |frame| (frame.wind, frame.wind_phase),
        )
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(crate) struct VolumeView {
    clip_to_relative: [[f32; 4]; 4],
    relative_to_prev_clip: [[f32; 4]; 4],
    viewport: [f32; 4],
    scene_bounds: [f32; 4],
    image_size: [u32; 4],
    eye: [f32; 4],
    forward: [f32; 4],
    fog: [[f32; 4]; 5],
    origin: [f32; 4],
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

impl VolumeView {
    pub(crate) fn origin(view: &RenderFeature3dView<'_>) -> Vec3 {
        view.raster_origin()
    }

    pub(crate) fn new(
        view: &RenderFeature3dView<'_>,
        extent: Extent2d,
        distance_cap: f32,
        temporal_blend: f32,
    ) -> Self {
        let vp = view.viewport;
        let temporal = view.temporal;
        let origin = Self::origin(view);
        let relative_to_clip = view.raster_relative_world_to_clip;
        let relative_to_prev_clip = rebase_previous_raster_clip(
            view.prev_raster_relative_world_to_clip,
            origin,
            temporal.prev_origin,
        );
        let near_normal = |clip: Mat4| (clip.row(3) - clip.row(2)).truncate();
        Self {
            clip_to_relative: relative_to_clip.inverse().to_cols_array_2d(),
            relative_to_prev_clip: relative_to_prev_clip.to_cols_array_2d(),
            viewport: [
                vp.physical_x as f32,
                vp.physical_y as f32,
                vp.physical_width as f32,
                vp.physical_height as f32,
            ],
            scene_bounds: view.scene_color_bounds.to_array(),
            image_size: [extent.width, extent.height, 0, 0],
            eye: view.eye.to_array(),
            forward: view.forward.extend(0.0).to_array(),
            fog: view.fog_uniform,
            origin: origin.extend(0.0).to_array(),
            depth_axis: near_normal(relative_to_clip)
                .normalize_or_zero()
                .extend(0.0)
                .to_array(),
            reprojection: [
                distance_cap,
                temporal_blend,
                near_normal(relative_to_prev_clip).length().recip(),
                0.0,
            ],
            temporal: [temporal.frame_index, 0, 0, 0],
        }
    }

    pub(crate) fn with_history(mut self, valid: bool) -> Self {
        self.temporal[1] = valid.into();
        self
    }

    /// Phase at the camera origin in a periodic density field under horizontal world wind.
    pub(crate) fn advected_phase(
        view: &RenderFeature3dView<'_>,
        wind_phase: &WindPhase3d,
        (local_wind, local_elapsed): (Vec2, f64),
        use_world_wind: bool,
        frequency: f64,
        period: f64,
    ) -> Vec2 {
        let mut offset =
            view.temporal.world_xz_f64(Self::origin(view)) - local_wind.as_dvec2() * local_elapsed;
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
            view.temporal.world_xz_f64(VolumeView::origin(view)),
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

fn volume_descriptor(extent: Extent2d) -> PooledTextureDescriptor {
    PooledTextureDescriptor {
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::STORAGE_BINDING,
        ..PooledTextureDescriptor::target(extent, wgpu::TextureFormat::Rgba16Float)
    }
}

pub(crate) struct VolumeInputs<'a> {
    pub(crate) extent: Extent2d,
    pub(crate) depth: &'a wgpu::TextureView,
    pub(crate) source: &'a wgpu::TextureView,
    pub(crate) sampler: &'a wgpu::Sampler,
    pub(crate) weather: Option<&'a wgpu::TextureView>,
    pub(crate) wind_field: &'a nara_render_3d::WindField3d,
    /// A repeat sampler for passes whose source sampler is a comparison sampler.
    pub(crate) wind_sampler: Option<&'a wgpu::Sampler>,
}

struct VolumeBindings {
    textures: [wgpu::TextureView; 8],
    residency: [Option<GpuAllocationId>; 8],
    raymarch: wgpu::BindGroup,
    resolve: Option<wgpu::BindGroup>,
    composite: wgpu::BindGroup,
}

pub(crate) struct VolumePass {
    label: &'static str,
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
    bindings: VecDeque<VolumeBindings>,
    draw: Option<wgpu::RenderPipeline>,
}

struct VolumeLayoutEntries {
    raymarch: Vec<wgpu::BindGroupLayoutEntry>,
    resolve: [wgpu::BindGroupLayoutEntry; 7],
    composite: [wgpu::BindGroupLayoutEntry; 3],
}

fn layout_entries(raymarch_inputs: &[wgpu::BindGroupLayoutEntry]) -> VolumeLayoutEntries {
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
    let uniform = |visibility| wgpu::BindGroupLayoutEntry {
        visibility,
        ..buffer_layout(0, wgpu::BufferBindingType::Uniform)
    };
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
            sampled(7, compute),
            sampled(8, compute),
            sampled(9, compute),
        ],
        composite: [uniform(fragment), depth(fragment), sampled(2, fragment)],
    }
}

#[cfg(test)]
pub(crate) fn check_volume_layouts(name: &str, inputs: &[wgpu::BindGroupLayoutEntry]) {
    use nara_render_3d::assert_webgpu_core_layout as check;
    let entries = layout_entries(inputs);
    check(&format!("{name} raymarch"), &[&entries.raymarch]);
    check(&format!("{name} resolve"), &[&entries.resolve]);
    check(&format!("{name} composite"), &[&entries.composite]);
}

impl VolumePass {
    pub(crate) fn new<T: Pod>(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        label: &'static str,
        shader: wgpu::ShaderModule,
        blend: wgpu::BlendState,
        (slots, workgroups): ([&'static str; 2], [[u32; 3]; 2]),
        raymarch_inputs: &[wgpu::BindGroupLayoutEntry],
    ) -> Self {
        let device = gpu.device();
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
                compute_pipeline(device, &shader, Some(&layout), entry),
                bindings,
            )
        };
        let entries = layout_entries(raymarch_inputs);
        let (raymarch, raymarch_layout) = pipeline("raymarch", &entries.raymarch);
        let (resolve, resolve_layout) = pipeline("resolve_history", &entries.resolve);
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
            })
            .create_view(&Default::default());
        Self {
            label,
            history_slot: slots[0],
            geometry_slot: slots[1],
            raymarch_layout,
            resolve_layout,
            raymarch,
            resolve,
            workgroups,
            composite: SurfacePipeline::with_blend(
                device,
                label,
                shader,
                &entries.composite,
                Some(blend),
                None,
            ),
            uniform: uniform_buffer::<T>(gpu, label),
            dummy_geometry,
            bindings: VecDeque::new(),
            draw: None,
        }
    }

    pub(crate) fn uniform(&self) -> &wgpu::Buffer {
        &self.uniform
    }

    pub(crate) fn clear_draw(&mut self) {
        self.draw = None;
    }

    pub(crate) fn prune_bindings(&mut self, enabled: bool) {
        self.clear_draw();
        self.bindings.retain(|entry| {
            enabled
                && entry
                    .residency
                    .iter()
                    .flatten()
                    .all(|token| token.is_live())
        });
    }

    pub(crate) fn prepare<T: Pod>(
        &mut self,
        view: &RenderFeature3dView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        input: VolumeInputs<'_>,
        uniform: impl FnOnce(bool) -> T,
    ) -> Result<(), WgpuRenderError> {
        let device = gpu.device();
        let raw = gpu.scratch_texture().ok_or(WgpuRenderError::InvalidTarget(
            "volume requires graph scratch",
        ))?;
        let raw_residency = gpu.scratch_residency();
        let descriptor = volume_descriptor(input.extent);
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
        let textures = [
            input.depth,
            input.source,
            raw,
            &current,
            previous.as_ref().unwrap_or(raw),
            &geometry,
            prev_geometry.as_ref().unwrap_or(&geometry),
            &input.wind_field.noise,
        ];
        let residency = [
            view.opaque_depth_residency,
            view.shadow_cascades_residency,
            raw_residency,
            current_token,
            previous_token,
            geometry_token,
            prev_geometry_token,
            Some(input.wind_field.noise_residency),
        ];
        self.prune_bindings(true);
        let bindings = self
            .bindings
            .iter()
            .position(|entry| {
                entry.textures.iter().eq(textures)
                    && entry
                        .residency
                        .iter()
                        .zip(&residency)
                        .all(|(a, b)| match (a, b) {
                            (Some(a), Some(b)) => a == b,
                            (None, None) => true,
                            _ => false,
                        })
            })
            .and_then(|index| self.bindings.remove(index))
            .unwrap_or_else(|| {
                let group = |layout: &wgpu::BindGroupLayout,
                             entries: &[wgpu::BindGroupEntry<'_>]| {
                    device.create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some(self.label),
                        layout,
                        entries,
                    })
                };
                let mut raymarch = vec![
                    uniform_entry::<T>(&self.uniform, 0),
                    texture_entry(1, input.depth),
                    texture_entry(3, raw),
                    texture_entry(4, input.source),
                    sampler_entry(5, input.sampler),
                    texture_entry(6, &geometry),
                    texture_entry(12, &input.wind_field.noise),
                ];
                if let Some(weather) = input.weather {
                    raymarch.push(texture_entry(11, weather));
                }
                if let Some(sampler) = input.wind_sampler {
                    raymarch.push(sampler_entry(13, sampler));
                }
                VolumeBindings {
                    textures: textures.map(Clone::clone),
                    residency,
                    raymarch: group(&self.raymarch_layout, &raymarch),
                    resolve: if temporal_active {
                        Some(group(
                            &self.resolve_layout,
                            &[
                                uniform_entry::<T>(&self.uniform, 0),
                                texture_entry(1, input.depth),
                                texture_entry(2, raw),
                                texture_entry(3, &current),
                                texture_entry(7, &geometry),
                                texture_entry(8, textures[4]),
                                texture_entry(9, textures[6]),
                            ],
                        ))
                    } else {
                        None
                    },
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
        copy_uniform(gpu, self.label, &self.uniform, &uniform(history_valid))?;
        let dispatch = |gpu: &mut RenderFeature3dPrepare<'_, '_>,
                        pipeline: &wgpu::ComputePipeline,
                        group: &wgpu::BindGroup,
                        workgroup| {
            let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some(self.label),
                timestamp_writes: None,
            });
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, group, &[]);
            let [x, y, z] = crate::shader::builtin::dispatch::dispatch_workgroups_2d(
                [input.extent.width, input.extent.height],
                workgroup,
            );
            pass.dispatch_workgroups(x, y, z);
        };
        dispatch(gpu, &self.raymarch, &bindings.raymarch, self.workgroups[0]);
        if let Some(resolve_group) = &bindings.resolve {
            dispatch(gpu, &self.resolve, resolve_group, self.workgroups[1]);
            gpu.mark_history_written(id, self.history_slot);
            gpu.mark_history_written(id, self.geometry_slot);
        }
        const MAX_BINDINGS: usize = 64;
        if self.bindings.len() == MAX_BINDINGS {
            self.bindings.pop_front();
        }
        self.bindings.push_back(bindings);
        self.draw = Some(self.composite.pipeline(device, self.label, view.into()));
        gpu.record_draw_calls(1);
        Ok(())
    }

    pub(crate) fn record(&self, pass: &mut wgpu::RenderPass<'_>) {
        if let (Some(pipeline), Some(bindings)) = (&self.draw, self.bindings.back()) {
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &bindings.composite, &[]);
            pass.draw(0..3, 0..1);
        }
    }
}
