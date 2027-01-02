use std::{collections::HashMap, sync::Arc};

use bytemuck::{Pod, Zeroable};
use nara_render_3d::WorldFieldShared;
use nara_render_core::gpu::{
    GpuAllocationId, GpuEpoch, SubmissionPassContext, WgpuRenderError, bind_group, binding,
    texture_binding,
};

use crate::gpu::{finite, texture_layout};

use super::{AccumulationFrame, FALLBACK_HEIGHT, HeightFrame, unit};

use crate::shader::builtin::{self, SURFACE_ACCUMULATION as SHADER};
const DIRTY_CASCADES: [u32; 3] = [0, 1, 2];

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct HeightParams {
    pub local_from_world: [[f32; 4]; 4],
    pub normal_from_local: [[f32; 4]; 3],
    pub local_grid: [f32; 4],
    pub world_grid: [f32; 4],
    pub shape: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct Source {
    pub local_from_field: [[f32; 4]; 4],
    pub shape: [f32; 4],
    pub params: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct AccumulationParams {
    cascades: [[f32; 4]; 3],
    previous: [[f32; 4]; 3],
    height_uv: [f32; 4],
    rise: [f32; 4],
    decay: [f32; 4],
    targets: [f32; 4],
    climate: [f32; 4],
    terrain: [f32; 4],
    wind: [f32; 4],
    hydrology_uv: [f32; 4],
    hydrology_meta: [f32; 4],
    counts: [u32; 4],
}

fn buffer_layout(
    binding: u32,
    ty: wgpu::BufferBindingType,
    size: usize,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer {
            ty,
            has_dynamic_offset: false,
            min_binding_size: wgpu::BufferSize::new(size as u64),
        },
        count: None,
    }
}

fn output_layout(
    binding: u32,
    view_dimension: wgpu::TextureViewDimension,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::StorageTexture {
            access: wgpu::StorageTextureAccess::WriteOnly,
            format: wgpu::TextureFormat::Rgba16Float,
            view_dimension,
        },
        count: None,
    }
}

pub(super) fn height_layout() -> [wgpu::BindGroupLayoutEntry; 3] {
    [
        buffer_layout(
            0,
            wgpu::BufferBindingType::Uniform,
            size_of::<HeightParams>(),
        ),
        buffer_layout(
            1,
            wgpu::BufferBindingType::Storage { read_only: true },
            size_of::<f32>(),
        ),
        output_layout(2, wgpu::TextureViewDimension::D2),
    ]
}

pub(super) fn accumulation_layout() -> [wgpu::BindGroupLayoutEntry; 6] {
    let sampled = |binding, dimension| {
        texture_layout(
            binding,
            wgpu::ShaderStages::COMPUTE,
            wgpu::TextureSampleType::Float { filterable: false },
            dimension,
        )
    };
    [
        buffer_layout(
            0,
            wgpu::BufferBindingType::Uniform,
            size_of::<AccumulationParams>(),
        ),
        buffer_layout(
            1,
            wgpu::BufferBindingType::Storage { read_only: true },
            size_of::<Source>(),
        ),
        sampled(2, wgpu::TextureViewDimension::D2Array),
        sampled(3, wgpu::TextureViewDimension::D2),
        output_layout(4, wgpu::TextureViewDimension::D2Array),
        sampled(5, wgpu::TextureViewDimension::D2),
    ]
}

struct Compute {
    workgroup: [u32; 3],
    layout: wgpu::BindGroupLayout,
    pipeline: wgpu::ComputePipeline,
    params: wgpu::Buffer,
}

impl Compute {
    fn new(
        gpu: &mut SubmissionPassContext<'_>,
        shader: &wgpu::ShaderModule,
        entry: &'static str,
        workgroup: [u32; 3],
        entries: &[wgpu::BindGroupLayoutEntry],
        param_size: usize,
    ) -> Result<Self, WgpuRenderError> {
        let device = gpu.device();
        let cache = gpu.pipeline_cache();
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(entry),
            entries,
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(entry),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = nara_render_core::gpu::create_compute_pipeline(
            device,
            &wgpu::ComputePipelineDescriptor {
                label: Some(entry),
                layout: Some(&pipeline_layout),
                module: shader,
                entry_point: Some(entry),
                compilation_options: Default::default(),
                cache,
            },
        );
        let params = buffer(gpu, entry, param_size as u64, wgpu::BufferUsages::UNIFORM)?;
        Ok(Self {
            workgroup,
            layout,
            pipeline,
            params,
        })
    }

    fn dispatch(
        &self,
        gpu: &mut SubmissionPassContext<'_>,
        group: &wgpu::BindGroup,
        width: u32,
        height: u32,
        layers: u32,
    ) {
        gpu.encoder.insert_debug_marker("world.surface_accum");
        let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("nara_world_surface_accum"),
            timestamp_writes: None,
        });
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, group, &[]);
        let [x, y, z] =
            builtin::dispatch::dispatch_workgroups_3d([width, height, layers], self.workgroup);
        pass.dispatch_workgroups(x, y, z);
    }
}

fn buffer(
    gpu: &mut SubmissionPassContext<'_>,
    label: &str,
    size: u64,
    usage: wgpu::BufferUsages,
) -> Result<wgpu::Buffer, WgpuRenderError> {
    let epoch = gpu.gpu_context().epoch();
    Ok(gpu
        .uploads()
        .create_buffer(
            &wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage: usage | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            },
            None,
        )?
        .get(epoch)?
        .clone())
}

fn upload(
    gpu: &mut SubmissionPassContext<'_>,
    target: &wgpu::Buffer,
    data: &[u8],
) -> Result<(), WgpuRenderError> {
    let upload = gpu.upload_buffer("world field parameters", wgpu::BufferUsages::COPY_SRC, data)?;
    gpu.encoder
        .copy_buffer_to_buffer(&upload, 0, target, 0, data.len() as u64);
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct CoverageBinding {
    previous: Option<GpuAllocationId>,
    height: Option<GpuAllocationId>,
    hydrology: Option<GpuAllocationId>,
    output: GpuAllocationId,
}

struct HeightVersion {
    key: super::HeightKey,
    id: GpuAllocationId,
    view: wgpu::TextureView,
}

pub(super) struct AccumulationGpu {
    // The GPU state and all three versions are scoped to one device epoch.
    confirmed: Option<HeightVersion>,
    submitted: Option<HeightVersion>,
    recorded: Option<HeightVersion>,
    scope: nara_render_3d::WorldFieldScope,
    pub epoch: GpuEpoch,
    pipelines: Arc<DevicePipelines>,
    source_buffer: Option<nara_render_core::gpu::ResidentBuffer>,
    source_demand: crate::gpu::retention::BufferDemand,
    source_dirty: nara_render_core::gpu::DirtyRangePolicy,
    heightfields: crate::heightfield::SharedHeightfieldBuffers,
    height_buffer: Option<(Arc<[f32]>, wgpu::Buffer)>,
    height_groups: HashMap<GpuAllocationId, wgpu::BindGroup>,
    coverage_groups: HashMap<CoverageBinding, wgpu::BindGroup>,
}

pub(super) struct DevicePipelines {
    pub epoch: GpuEpoch,
    height: Compute,
    accumulation: Compute,
    empty_history: wgpu::TextureView,
    empty_height: wgpu::TextureView,
}
impl DevicePipelines {
    pub(super) fn new(gpu: &mut SubmissionPassContext<'_>) -> Result<Self, WgpuRenderError> {
        let device = gpu.device();
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_world_surface_accumulation"),
            source: wgpu::ShaderSource::Wgsl(SHADER().into()),
        });
        let height = Compute::new(
            gpu,
            &shader,
            "export_height",
            builtin::SURFACE_ACCUMULATION_EXPORT_HEIGHT_WORKGROUP_SIZE,
            &height_layout(),
            size_of::<HeightParams>(),
        )?;
        let accumulation = Compute::new(
            gpu,
            &shader,
            "accumulate",
            builtin::SURFACE_ACCUMULATION_ACCUMULATE_WORKGROUP_SIZE,
            &accumulation_layout(),
            size_of::<AccumulationParams>(),
        )?;
        let epoch = gpu.gpu_context().epoch();
        let [plane, array] =
            crate::gpu::fallback_descriptors(gpu.gpu_context().adapter().get_info().backend);
        let empty_height = gpu
            .uploads()
            .create_texture(&plane.0, None)?
            .get(epoch)?
            .create_view(&plane.1);
        let empty_history = gpu
            .uploads()
            .create_texture(&array.0, None)?
            .get(epoch)?
            .create_view(&array.1);
        Ok(Self {
            epoch,
            height,
            accumulation,
            empty_history,
            empty_height,
        })
    }
}
impl AccumulationGpu {
    pub fn new(
        pipelines: Arc<DevicePipelines>,
        scope: nara_render_3d::WorldFieldScope,
        heightfields: crate::heightfield::SharedHeightfieldBuffers,
    ) -> Result<Self, WgpuRenderError> {
        Ok(Self {
            scope,
            epoch: pipelines.epoch,
            pipelines,
            source_buffer: None,
            source_demand: Default::default(),
            source_dirty: Default::default(),
            confirmed: None,
            submitted: None,
            recorded: None,
            heightfields,
            height_buffer: None,
            height_groups: HashMap::new(),
            coverage_groups: HashMap::new(),
        })
    }

    pub fn record(
        &mut self,
        gpu: &mut SubmissionPassContext<'_>,
        height: Option<&HeightFrame>,
        frame: Option<&mut AccumulationFrame>,
        sources: &[Source],
        snapshots: &mut HashMap<GpuAllocationId, AccumulationFrame>,
    ) -> Result<(), WgpuRenderError> {
        self.height_groups.retain(|id, _| id.is_live());
        self.coverage_groups.retain(|key, _| {
            key.output.is_live()
                && key.previous.is_none_or(GpuAllocationId::is_live)
                && key.height.is_none_or(GpuAllocationId::is_live)
                && key.hydrology.is_none_or(GpuAllocationId::is_live)
        });
        let height_view = height
            .map(|height| self.height_view(gpu, height))
            .transpose()?;
        if let Some(frame) = frame {
            self.record_coverage(gpu, frame, sources, height.zip(height_view), snapshots)?;
        }
        Ok(())
    }

    pub(super) fn reuses_height(&self, height: &HeightFrame) -> bool {
        self.confirmed.as_ref().is_some_and(|v| {
            height.key().reuses(
                v.key,
                v.id,
                self.submitted.as_ref().map(|pending| pending.key),
            )
        })
    }

    pub(super) fn finish_height(&mut self, submitted: bool) {
        if self.source_demand.release(
            submitted,
            self.source_buffer
                .as_ref()
                .map_or(0, |b| b.capacity_bytes()),
            crate::GpuRetentionPolicy::TRANSIENT,
        ) {
            self.source_buffer = None;
            self.coverage_groups.clear();
            self.source_dirty = Default::default();
        }
        if let Some(version) = self.recorded.take().filter(|_| submitted) {
            self.submitted = Some(version);
        }
    }

    fn height_view(
        &mut self,
        gpu: &mut SubmissionPassContext<'_>,
        height: &HeightFrame,
    ) -> Result<(GpuAllocationId, wgpu::TextureView), WgpuRenderError> {
        if self.reuses_height(height) {
            let verified = self.confirmed.as_ref().unwrap();
            return Ok((verified.id, verified.view.clone()));
        }
        let key = self.scope.key(WorldFieldShared::TERRAIN_HEIGHT);
        let previous = gpu
            .previous(key)?
            .and_then(|field| field.texture.allocation_id);
        self.confirmed = [self.submitted.take(), self.confirmed.take()]
            .into_iter()
            .flatten()
            .find(|version| Some(version.id) == previous);
        let dst = gpu.write(key)?;
        let id = dst.allocation_id.ok_or(WgpuRenderError::DeviceLost)?;
        let view = dst.target.view.clone();
        if let Some(verified) = self.confirmed.as_ref().filter(|v| v.key == height.key()) {
            // Planning has no access to the settled allocation. Fill the second slot once
            // so either outcome of this submission leaves identical verified contents.
            gpu.encoder.copy_texture_to_texture(
                verified.view.texture().as_image_copy(),
                view.texture().as_image_copy(),
                view.texture().size(),
            );
        } else {
            self.record_height(gpu, height, id, &view)?;
        }
        gpu.publish_write(key, &[0])?;
        self.recorded = Some(HeightVersion {
            key: height.key(),
            id,
            view: view.clone(),
        });
        Ok((id, view))
    }

    fn record_height(
        &mut self,
        gpu: &mut SubmissionPassContext<'_>,
        height: &HeightFrame,
        id: GpuAllocationId,
        view: &wgpu::TextureView,
    ) -> Result<(), WgpuRenderError> {
        let source = height.asset.heights();
        let device = gpu.device();
        if self
            .height_buffer
            .as_ref()
            .is_none_or(|(cached, _)| !Arc::ptr_eq(cached, source))
        {
            let buffer = self.heightfields.heights(gpu, source)?;
            self.height_buffer = Some((source.clone(), buffer));
            self.height_groups.clear();
        }
        upload(
            gpu,
            &self.pipelines.height.params,
            bytemuck::bytes_of(&height.params),
        )?;
        let group = self.height_groups.entry(id).or_insert_with(|| {
            let samples = &self.height_buffer.as_ref().unwrap().1;
            bind_group(
                device,
                "terrain height export",
                &self.pipelines.height.layout,
                &[
                    binding(0, self.pipelines.height.params.as_entire_binding()),
                    binding(1, samples.as_entire_binding()),
                    texture_binding(2, view),
                ],
            )
        });
        self.pipelines
            .height
            .dispatch(gpu, group, height.extent.width, height.extent.height, 1);
        Ok(())
    }

    fn record_coverage(
        &mut self,
        gpu: &mut SubmissionPassContext<'_>,
        frame: &mut AccumulationFrame,
        sources: &[Source],
        height: Option<(&HeightFrame, (GpuAllocationId, wgpu::TextureView))>,
        snapshots: &mut HashMap<GpuAllocationId, AccumulationFrame>,
    ) -> Result<(), WgpuRenderError> {
        let previous = gpu.previous(self.scope.key(WorldFieldShared::ACCUMULATION))?;
        let previous_id = previous.and_then(|field| field.texture.allocation_id);
        let snapshot = previous_id
            .and_then(|id| snapshots.get(&id))
            .copied()
            .filter(|snapshot| {
                snapshot.scope == frame.scope
                    && snapshot.metadata.render_layers == frame.metadata.render_layers
            });
        let height_frame = height.as_ref().map(|(frame, _)| *frame);
        let generation = previous.map_or(0, |field| field.generation) as u32;
        let params = AccumulationParams::new(
            *frame,
            snapshot,
            height_frame,
            sources.len() as u32,
            generation,
        );
        let history = previous
            .filter(|_| snapshot.is_some())
            .map(|field| field.texture.target.view.clone());
        let device = gpu.device();
        // Each scope publishes a single source snapshot per submission. Keep a
        // valid minimum binding even when the shader's source count is zero.
        self.source_demand
            .observe((sources.len().max(1) * size_of::<Source>()) as u64);
        let buffer = match &mut self.source_buffer {
            Some(buffer) => buffer,
            None => self.source_buffer.insert(
                nara_render_core::gpu::ResidentBuffer::new(
                    "surface accumulation sources",
                    wgpu::BufferUsages::STORAGE,
                )?
                .with_growth(nara_render_core::gpu::BufferGrowth::PowerOfTwo),
            ),
        };
        if !sources.is_empty() || buffer.buffer().is_none() {
            let empty = [Source::zeroed()];
            let rows = if sources.is_empty() {
                &empty[..]
            } else {
                sources
            };
            if std::mem::size_of_val(rows) as u64 > device.limits().max_storage_buffer_binding_size
            {
                return Err(WgpuRenderError::Capacity("surface accumulation sources"));
            }
            self.source_dirty.mark_elements::<Source>(0..rows.len());
            buffer.upload_metered(
                &mut gpu.uploads(),
                rows,
                &mut self.source_dirty,
                None,
                |_| self.coverage_groups.clear(),
            )?;
        }
        let source_buffer = buffer
            .buffer()
            .ok_or(WgpuRenderError::Capacity("surface accumulation sources"))?;
        upload(
            gpu,
            &self.pipelines.accumulation.params,
            bytemuck::bytes_of(&params),
        )?;
        let hydrology_tex = frame
            .hydrology
            .map(|hydro| gpu.read(hydro.key))
            .transpose()?;
        let hydrology_view = hydrology_tex
            .as_ref()
            .map(|tex| tex.texture.target.view.clone());
        let hydrology_id = hydrology_tex
            .as_ref()
            .and_then(|tex| tex.texture.allocation_id);
        let output = gpu.write(self.scope.key(WorldFieldShared::ACCUMULATION))?;
        let id = output
            .allocation_id
            .expect("submission fields have allocation IDs");
        let key = CoverageBinding {
            previous: previous_id.filter(|_| history.is_some()),
            height: height.as_ref().map(|(_, (id, _))| *id),
            hydrology: hydrology_id,
            output: id,
        };
        let group = self.coverage_groups.entry(key).or_insert_with(|| {
            bind_group(
                device,
                "surface accumulation",
                &self.pipelines.accumulation.layout,
                &[
                    binding(0, self.pipelines.accumulation.params.as_entire_binding()),
                    binding(1, source_buffer.as_entire_binding()),
                    texture_binding(2, history.as_ref().unwrap_or(&self.pipelines.empty_history)),
                    texture_binding(
                        3,
                        height
                            .as_ref()
                            .map_or(&self.pipelines.empty_height, |(_, (_, view))| view),
                    ),
                    texture_binding(4, output.target.view),
                    texture_binding(
                        5,
                        hydrology_view
                            .as_ref()
                            .unwrap_or(&self.pipelines.empty_height),
                    ),
                ],
            )
        });
        let resolution = frame.settings.resolution;
        let layers = frame.metadata.cascade_count;
        self.pipelines
            .accumulation
            .dispatch(gpu, group, resolution, resolution, layers);
        gpu.publish_write(
            self.scope.key(WorldFieldShared::ACCUMULATION),
            &DIRTY_CASCADES[..layers as usize],
        )?;
        frame.full_snow = params.full_snow(height_frame);
        frame.snow_revision = params.snow_revision(frame, snapshot);
        record_snapshot(snapshots, id, *frame);
        Ok(())
    }
}

// Only the field allocator knows which side committed for each scope.
fn record_snapshot(
    snapshots: &mut HashMap<GpuAllocationId, AccumulationFrame>,
    id: GpuAllocationId,
    frame: AccumulationFrame,
) {
    snapshots.insert(id, frame);
}

impl AccumulationParams {
    // Instant accumulation takes max(history, target). A unit target everywhere
    // therefore writes exactly 1 even with stochastic rounding. Include fallback
    // terrain and conservatively bound height samples by the full vertical span.
    fn full_snow(&self, height: Option<&HeightFrame>) -> bool {
        let lowest = height.map_or(self.terrain[3], |height| {
            self.terrain[3].min(self.terrain[1] - height.params.world_grid[2])
        });
        self.rise[0] == 0.0
            && self.targets[0] >= 1.0
            && self.climate[0] <= -1.0
            && self.counts[1] == 0
            && (height.is_none() || self.terrain[0] == 0.0)
            && lowest - self.terrain[2] >= 30.0
    }

    fn snow_revision(&self, frame: &AccumulationFrame, previous: Option<AccumulationFrame>) -> u64 {
        // accumulate() integrates the old red channel even when the target drops to zero.
        // A paused non-instant channel only reprojects history. Other channels never lift terrain.
        let paused = self.climate[3] == 0.0;
        let deposits =
            self.targets[0] > 0.0 && self.climate[0] < 4.0 && (!paused || self.rise[0] == 0.0);
        if !deposits && previous.is_none_or(|old| old.snow_revision == 0) {
            return 0;
        }
        if let Some(old) = previous
            && old.metadata == frame.metadata
            && old.settings.resolution == frame.settings.resolution
            && ((paused && !deposits) || (old.full_snow && frame.full_snow))
        {
            return old.snow_revision;
        }
        // Weather alone cannot prove convergence. Heat, tracks and stochastic half
        // rounding can still change individual texels under a constant snow target.
        frame.snow_revision
    }

    fn new(
        frame: AccumulationFrame,
        previous: Option<AccumulationFrame>,
        height: Option<&HeightFrame>,
        count: u32,
        generation: u32,
    ) -> Self {
        let settings = frame.settings;
        let env = frame.environment;
        let dt = previous.map_or_else(
            || frame.clock.delta_seconds(),
            |old| (frame.clock.elapsed_seconds() - old.clock.elapsed_seconds()) as f32,
        );
        let targets = if frame.shoreline_only {
            [0.0; 4]
        } else {
            let t = env.surface_targets;
            [t.snow, t.wetness, t.litter, t.frost].map(unit)
        };
        let (hydrology_uv, hydrology_meta) =
            frame.hydrology.map_or(([0.0; 4], [0.0; 4]), |hydro| {
                (
                    hydro.metadata.bounds.camera_relative_uv_params(frame.basis),
                    [
                        hydro
                            .metadata
                            .bounds
                            .camera_relative_height_offset(frame.basis),
                        0.85,
                        WorldFieldShared::HYDROLOGY_MIN_VALID_HEIGHT,
                        1.0,
                    ],
                )
            });
        Self {
            cascades: frame.metadata.cascades.map(|bounds| {
                let pitch = bounds.extent_xz[0] / settings.resolution as f32;
                let [x, z, _, _] = bounds.camera_relative_uv_params(frame.basis);
                [x, z, pitch, 0.0]
            }),
            previous: previous.map_or([[0.0; 4]; 3], |old| {
                old.metadata
                    .cascades
                    .map(|bounds| bounds.camera_relative_uv_params(frame.basis))
            }),
            height_uv: height.map_or([0.0; 4], |height| {
                height
                    .metadata
                    .bounds
                    .camera_relative_uv_params(frame.basis)
            }),
            rise: settings.accumulation_seconds.to_array().map(|seconds| {
                if seconds == 0.0 {
                    0.0
                } else {
                    finite(seconds, 1.0).clamp(0.001, 1.0e9).recip()
                }
            }),
            decay: settings
                .melt_dry_seconds
                .to_array()
                .map(|seconds| finite(seconds, 1.0).clamp(0.001, 1.0e9).recip()),
            targets,
            climate: [
                finite(env.temperature_c, 0.0).clamp(-273.15, 1.0e4),
                unit(env.precipitation),
                unit(env.moisture),
                finite(dt, 0.0).clamp(0.0, 3600.0),
            ],
            terrain: [
                finite(settings.slope_falloff, 2.0).clamp(0.0, 32.0),
                height.map_or(0.0, |height| {
                    height
                        .metadata
                        .bounds
                        .camera_relative_height_offset(frame.basis)
                }),
                (f64::from(finite(settings.altitude_snowline_m, 0.0).clamp(-1.0e12, 1.0e12))
                    - frame.basis[1]) as f32,
                (FALLBACK_HEIGHT - frame.basis[1]) as f32,
            ],
            wind: [
                finite(env.wind.direction.x, 0.).clamp(-1., 1.),
                finite(env.wind.direction.y, 0.).clamp(-1., 1.),
                finite(env.wind.speed, 0.).clamp(0., 1.0e4),
                unit(env.wind.speed / 12.0),
            ],
            hydrology_uv,
            hydrology_meta,
            counts: [
                previous.map_or(0, |old| old.metadata.cascade_count),
                count,
                generation,
                0,
            ],
        }
    }
}

#[cfg(test)]
#[test]
fn webgpu_core_surface_accumulation_layout() {
    for (name, layout) in [
        ("export_height", height_layout().as_slice()),
        ("accumulate", accumulation_layout().as_slice()),
    ] {
        nara_render_core::gpu::adapter_matrix::check(
            nara_render_core::gpu::PipelineTarget::Compute,
            &[layout],
            (1, 1),
            "Restricted-1",
        );
        nara_render_3d::assert_webgpu_core_layout(name, &[layout]);
    }
    #[cfg(feature = "shader-reflect")]
    for (entry, counts) in
        nara_pbr_shader::binding_budget::assert_webgpu_core("surface accumulation", SHADER(), false)
    {
        eprintln!("{entry} {counts:?}");
    }
}

#[cfg(test)]
#[test]
fn zero_rise_and_absolute_fallback_height_are_encoded_in_shader_parameters() {
    use nara_core::Vec4;
    use nara_render_data::RenderLayers;
    use nara_render_data_3d::SurfaceAccumulation3d;

    let settings = SurfaceAccumulation3d {
        accumulation_seconds: Vec4::new(0.0, 5.0, 0.0, 10.0),
        ..Default::default()
    };
    assert!(settings.validate().is_ok());
    let invalid = SurfaceAccumulation3d {
        accumulation_seconds: Vec4::splat(-1.0),
        ..settings
    };
    assert!(invalid.validate().is_err());
    let invalid = SurfaceAccumulation3d {
        melt_dry_seconds: Vec4::ZERO,
        ..settings
    };
    assert!(invalid.validate().is_err());

    let basis = [0.0, 80.0, 0.0];
    let frame = AccumulationFrame {
        scope: Default::default(),
        settings,
        metadata: super::cascade_bounds(settings, basis, RenderLayers::DEFAULT),
        basis,
        environment: Default::default(),
        clock: Default::default(),
        snow_revision: 1,
        full_snow: false,
        shoreline_only: false,
        hydrology: None,
    };
    let params = AccumulationParams::new(frame, None, None, 0, 0);
    assert_eq!(params.rise, [0.0, 0.2, 0.0, 0.1]);
    assert_eq!(params.climate[3], 0.0);
    assert_eq!(params.terrain[3], -80.0);
    let mut invalid = frame;
    invalid.settings.melt_dry_seconds = Vec4::new(f32::INFINITY, f32::NEG_INFINITY, f32::NAN, 0.);
    invalid.settings.accumulation_seconds = Vec4::new(0., f32::INFINITY, f32::NAN, f32::MAX);
    invalid.settings.altitude_snowline_m = f32::INFINITY;
    invalid.environment.temperature_c = f32::NAN;
    let safe = AccumulationParams::new(invalid, None, None, 0, 0);
    assert_eq!(safe.rise[0], 0.);
    assert!(safe.decay.iter().all(|v| v.is_finite() && *v > 0.));
    assert!(
        safe.rise
            .into_iter()
            .chain(safe.terrain)
            .chain(safe.climate)
            .all(f32::is_finite)
    );
}

#[cfg(test)]
mod scope_tests {
    use super::*;

    #[test]
    fn paused_exempt_coverage_reprojects_from_its_committed_basis_after_rebases() {
        use std::time::Duration;

        use nara_app::App;
        use nara_core::{Mat4, Vec2, Vec3, Vec4, ViewMapping3d};
        use nara_ecs::{ChildOf, Disabled};
        use nara_render_3d::{RenderFeature3d, ViewMetadata, WorldAccumulationFieldMetadata};
        use nara_render_core::gpu::GpuAllocation;
        use nara_scene::{
            FloatingOrigin3d, FloatingOriginSettings3d, WorldOriginOffset3d,
            spatial::{OriginExempt, SpatialPlugin, Transform},
        };

        let mut app = App::new();
        app.add_plugin(SpatialPlugin).unwrap();
        let world = app.world_mut().unwrap();
        world
            .resource_mut::<FloatingOriginSettings3d>()
            .rebase_threshold = 1.0;
        let mover = world.spawn(FloatingOrigin3d).id();
        let relay = world.spawn((Disabled, OriginExempt)).id();
        let camera = world.spawn(ChildOf(relay)).id();
        world.spawn((
            crate::Terrain3d::new(
                crate::Heightfield3dAsset::flat(4, 4, Vec2::splat(8.0), 0.25).unwrap(),
            ),
            Transform::IDENTITY,
            ChildOf(relay),
        ));
        let settings = crate::SurfaceAccumulation3d {
            cascade_extents_m: [8.0, 16.0, 0.0],
            accumulation_seconds: Vec4::splat(2.0),
            ..Default::default()
        };
        let anchor_pose = Transform::from_xyz(0.125, 0.0, -1.0);
        let anchor = world.spawn((settings, anchor_pose, ChildOf(relay))).id();
        let mut producer = super::super::SurfaceAccumulationFeature3d::default();
        let mut extract = |app: &App| {
            let world = app.world();
            let offset = world.resource::<WorldOriginOffset3d>().accumulated_offset;
            let packet = crate::gpu::test_frame(
                world,
                [(camera, ViewMapping3d::new(Mat4::IDENTITY).unwrap())],
            )
            .with_world_origin_offset(offset);
            producer.extract(world, &[&packet]);
            let field = producer.scopes.values().next().unwrap();
            let frame = field.accumulation.unwrap();
            let mut metadata = ViewMetadata::default();
            producer.publish_view_metadata(&packet.views()[0], &mut metadata);
            (
                frame,
                *metadata.get::<WorldAccumulationFieldMetadata>().unwrap(),
            )
        };
        app.update_with_delta(Duration::ZERO).unwrap();
        let (before, published_before) = extract(&app);
        assert_eq!(before.basis, [0.125, 0.25, -1.0]);
        let mut snapshots = HashMap::new();
        let committed = GpuAllocation::default();
        let aborted = GpuAllocation::default();
        record_snapshot(&mut snapshots, committed.id(), before);

        let first_shift = Vec3::new(16.125, 2.0, 5.5);
        let second_shift = Vec3::new(-51.5, -4.25, 7.125);
        for (delta, pose) in [
            (first_shift, anchor_pose.with_translation(Vec3::X * 3.125)),
            (second_shift, anchor_pose),
        ] {
            let world = app.world_mut().unwrap();
            world
                .entity_mut(mover)
                .insert(Transform::from_translation(delta));
            world.entity_mut(anchor).insert(pose);
            app.update_with_delta(Duration::ZERO).unwrap();
            let (current, _) = extract(&app);
            assert_eq!(current.scope, before.scope);
            if delta == first_shift {
                assert_ne!(current.basis, before.basis);
                record_snapshot(&mut snapshots, aborted.id(), current);
            }
        }

        let (after, published_after) = extract(&app);
        let origin = app.world().resource::<WorldOriginOffset3d>();
        assert_eq!(origin.generation, 2);
        assert_eq!(
            origin.accumulated_offset,
            (first_shift + second_shift).as_dvec3().to_array()
        );
        assert_eq!(after.basis, before.basis);
        assert_eq!(after.metadata, before.metadata);
        assert_eq!(
            published_after.cascades[0],
            super::super::translate_bounds(published_before.cascades[0], origin.accumulated_offset)
        );
        let committed_snapshot = snapshots[&committed.id()];
        let history = AccumulationParams::new(after, Some(committed_snapshot), None, 0, 2);
        assert_eq!(history.climate[3], 0.0);
        assert_eq!(history.counts[0], 2);
        for layer in 0..2 {
            assert_eq!(&history.previous[layer][..2], &history.cascades[layer][..2]);
        }
        let rejected = AccumulationParams::new(after, Some(snapshots[&aborted.id()]), None, 0, 2);
        assert_ne!(history.previous, rejected.previous);
    }

    #[test]
    fn snow_revision_distinguishes_clear_frozen_and_melting_history() {
        let settings = crate::SurfaceAccumulation3d::default();
        let mut frame = AccumulationFrame {
            scope: Default::default(),
            settings,
            metadata: super::super::cascade_bounds(
                settings,
                [0.0; 3],
                nara_render_data::RenderLayers::DEFAULT,
            ),
            basis: [0.0; 3],
            environment: Default::default(),
            clock: Default::default(),
            snow_revision: 2,
            full_snow: false,
            shoreline_only: false,
            hydrology: None,
        };
        let mut params = AccumulationParams::new(frame, None, None, 0, 0);
        params.climate = [-5.0, 0.0, 0.0, 1.0];
        params.targets = [0.0, 1.0, 1.0, 1.0];
        assert_eq!(params.snow_revision(&frame, None), 0);
        let mut old = frame;
        old.snow_revision = 1;
        assert_eq!(params.snow_revision(&frame, Some(old)), 2);
        params.targets[0] = 1.0;
        assert_eq!(params.snow_revision(&frame, None), 2);
        params.climate[3] = 0.0;
        assert_eq!(params.snow_revision(&frame, Some(old)), 1);
        frame.metadata.cascades[0].min_xz[0] += 1.0;
        assert_eq!(params.snow_revision(&frame, Some(old)), 2);

        params.climate[3] = 1.0;
        params.rise[0] = 0.0;
        params.terrain[2] = -80.0;
        frame.full_snow = params.full_snow(None);
        assert!(frame.full_snow);
        old = frame;
        old.snow_revision = 1;
        assert_eq!(params.snow_revision(&frame, Some(old)), 1);
        params.counts[1] = 1;
        frame.full_snow = params.full_snow(None);
        assert_eq!(params.snow_revision(&frame, Some(old)), 2);
    }

    #[test]
    fn dual_scope_ping_pong_preserves_both_histories_across_failed_submission() {
        use nara_render_3d::RenderFeature3d;
        use nara_render_core::gpu::GpuAllocation;
        let mut world = nara_ecs::World::new();
        let camera = world.spawn_empty().id();
        world.spawn(super::super::SurfaceAccumulation3d::default());
        let packet = crate::gpu::test_frame(
            &world,
            [(
                camera,
                nara_render_core::ViewMapping3d::new(nara_core::Mat4::IDENTITY).unwrap(),
            )],
        );
        let mut producer = super::super::SurfaceAccumulationFeature3d::default();
        producer.extract(&world, &[&packet]);
        let mut frame = producer
            .scopes
            .values()
            .next()
            .unwrap()
            .accumulation
            .unwrap();
        let ids: [[GpuAllocation; 2]; 2] = Default::default();
        let mut committed = 0;
        let mut last = None;
        for (step, order, success) in [
            (1, [0, 1], true),
            (2, [1, 0], true),
            (3, [0, 1], false),
            (4, [1, 0], true),
            (5, [0, 1], true),
        ] {
            producer.history.prune(world.id());
            for scope in order {
                let history = &mut producer.history.snapshots;
                if let Some(previous) = last {
                    assert_eq!(
                        history[&ids[scope][committed].id()].basis[0],
                        (previous * 10 + scope) as f64
                    );
                }
                frame.basis[0] = (step * 10 + scope) as f64;
                record_snapshot(history, ids[scope][committed ^ 1].id(), frame);
            }
            if success {
                committed ^= 1;
                last = Some(step);
            }
        }
    }
}
