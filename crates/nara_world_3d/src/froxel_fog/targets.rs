use super::*;

pub(super) struct FogGpu {
    pub(super) device: wgpu::Device,
    pub(super) white: Option<wgpu::TextureView>,
    pub(super) pipelines: FogPipelines,
    pub(super) views: ViewResourceMap<ViewKey, FogTargets>,
    pub(super) upload: Vec<u8>,
}

impl FogGpu {
    pub(super) fn new(device: &wgpu::Device) -> Self {
        Self {
            device: device.clone(),
            pipelines: FogPipelines::new(device),
            white: None,
            views: Default::default(),
            upload: Vec::new(),
        }
    }
}

impl FogTargets {
    pub(super) fn finish(&mut self, submitted: Option<RenderPresentationStamp>) -> bool {
        let resources = self;
        let sample = resources.pending_sample.take();
        resources.composite = None;
        if let Some(stamp) = submitted {
            resources.last_sample = sample.map(|sample| (stamp, sample));
            resources.history_write ^= 1;
        }
        resources.last_sample.is_some()
    }
}

pub(super) struct FogTargets {
    pub(super) charge: nara_render_core::gpu::GpuByteReservation,
    pub(super) world: WorldId,
    pub(super) camera: Entity,
    pub(super) dimensions: [u32; 3],
    pub(super) uniform: wgpu::Buffer,
    pub(super) caustics_basis: wgpu::Buffer,
    pub(super) volumes: wgpu::Buffer,
    pub(super) masks: Vec<TileMask>,
    pub(super) tile_buffer: wgpu::Buffer,
    pub(super) noise: wgpu::Buffer,
    pub(super) medium: wgpu::TextureView,
    // The command buffer holds its bindings through completion. Retiring this view drops both
    // history volumes instead of holding them in the general-purpose idle texture pool.
    pub(super) history: [wgpu::TextureView; 2],
    pub(super) history_write: usize,
    pub(super) inject: Groups<1>,
    pub(super) light: Groups<2>,
    pub(super) integrate: Groups<4>,
    pub(super) apply: Groups<2>,
    pub(super) composite: Option<wgpu::BindGroup>,
    pub(super) last_sample: Option<(RenderPresentationStamp, HistorySample)>,
    pub(super) pending_sample: Option<HistorySample>,
}

impl FogTargets {
    pub(super) fn new(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        fog: &FogView,
        view: &RenderFeature3dView<'_>,
        world: WorldId,
        budget: &nara_render_core::gpu::GpuByteBudget,
    ) -> Result<Self, WgpuRenderError> {
        let dimensions = fog.settings.grid_dimensions.0;
        let [width, height, slices] = dimensions;
        // One double-depth medium and two RGBA16F history volumes.
        let bytes = u64::from(width) * u64::from(height) * u64::from(slices) * 32;
        let charge = budget.reserve(bytes).ok_or(WgpuRenderError::ByteBudget {
            resource: "froxel volumes",
            requested: bytes,
            used: budget.used(),
            limit: budget.limit(),
        })?;
        let uniform = uniform_buffer::<FogParameters>(gpu, "froxel parameters");
        let caustics_basis =
            uniform_buffer::<params::FroxelCausticsBasis>(gpu, "froxel caustics basis");
        let mut storage = |label, size: usize| {
            gpu.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: size as u64,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        let volumes = storage(
            "nara_froxel_local_volumes",
            MAX_FOG_VOLUMES * size_of::<GpuFogVolume>(),
        );
        let noise = storage("nara_froxel_noise", MAX_FOG_VOLUMES * size_of::<GpuNoise>());
        let masks = vec![TileMask::default(); tile_count(dimensions)];
        let tile_buffer = storage("nara_froxel_masks", masks.len() * size_of::<TileMask>());
        let medium = make_volume(gpu, "froxel media", width, height, 2 * slices);
        let history =
            std::array::from_fn(|_| make_volume(gpu, "froxel history", width, height, slices));
        Ok(Self {
            charge,
            world,
            camera: view.view.camera_entity,
            dimensions,
            uniform,
            caustics_basis,
            volumes,
            masks,
            noise,
            tile_buffer,
            medium,
            history,
            history_write: 0,
            inject: Groups::new(2, 3),
            light: Groups::new(8, 3),
            // History alternates independently of the pooled inputs on retained views.
            integrate: Groups::rotating(8),
            apply: Groups::new(8, 3),
            composite: None,
            last_sample: None,
            pending_sample: None,
        })
    }

    pub(super) fn upload(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        bytes: &mut Vec<u8>,
        parameters: &FogParameters,
        caustics_basis: &params::FroxelCausticsBasis,
        fog: &FogView,
        view: &RenderFeature3dView<'_>,
    ) -> Result<(), WgpuRenderError> {
        build_masks(
            &mut self.masks,
            self.dimensions,
            view.raster_relative_world_to_clip,
            nara_core::Vec3::from_slice(&parameters.view_depth_axis),
            parameters.medium.range,
            fog.volumes.iter().map(|c| c.bounds),
        );
        let origin = crate::gpu::effective_temporal(view)
            .world_position_f64(VolumeView::origin(view))
            .to_array();
        bytes.clear();
        bytes.extend_from_slice(bytemuck::bytes_of(parameters));
        let basis_start = bytes.len();
        bytes.extend_from_slice(bytemuck::bytes_of(caustics_basis));
        let volumes = bytes.len();
        for c in &fog.volumes {
            bytes.extend_from_slice(bytemuck::bytes_of(&c.volume));
        }
        let noise = bytes.len();
        for c in &fog.volumes {
            bytes.extend_from_slice(bytemuck::bytes_of(&GpuNoise::pack(
                c.noise,
                origin,
                fog.elapsed,
            )));
        }
        let masks = bytes.len();
        bytes.extend_from_slice(bytemuck::cast_slice(&self.masks));
        let source = gpu.upload_buffer("froxel upload", wgpu::BufferUsages::COPY_SRC, bytes)?;
        for (buffer, range) in [
            (&self.uniform, 0..basis_start),
            (&self.caustics_basis, basis_start..volumes),
            (&self.volumes, volumes..noise),
            (&self.noise, noise..masks),
            (&self.tile_buffer, masks..bytes.len()),
        ] {
            if !range.is_empty() {
                gpu.encoder().copy_buffer_to_buffer(
                    &source,
                    range.start as u64,
                    buffer,
                    0,
                    range.len() as u64,
                );
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(super) struct TextureBinding {
    pub(super) view: wgpu::TextureView,
    pub(super) residency: Option<GpuAllocationId>,
}

impl TextureBinding {
    pub(super) fn new(view: &wgpu::TextureView, residency: Option<GpuAllocationId>) -> Self {
        Self {
            view: view.clone(),
            residency,
        }
    }
}
type Groups<const N: usize> = ResidencyBindGroupCache<[wgpu::TextureView; N]>;
pub(super) fn cached_group<const N: usize>(
    cache: &mut Groups<N>,
    textures: [TextureBinding; N],
    create: impl FnOnce(&[TextureBinding; N]) -> wgpu::BindGroup,
) -> wgpu::BindGroup {
    cache.optional(
        textures.each_ref().map(|t| t.view.clone()),
        textures.each_ref().map(|t| t.residency),
        || create(&textures),
    )
}
pub(super) fn volume_descriptor(width: u32, height: u32, slices: u32) -> PooledTextureDescriptor {
    PooledTextureDescriptor {
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: slices,
        },
        format: FORMAT,
        usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING,
        dimension: wgpu::TextureDimension::D3,
        view_dimension: Some(wgpu::TextureViewDimension::D3),
        view_aspect: wgpu::TextureAspect::All,
        sample_count: 1,
        mip_level_count: 1,
    }
}

pub(super) fn make_volume(
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    label: &str,
    width: u32,
    height: u32,
    slices: u32,
) -> wgpu::TextureView {
    let descriptor = volume_descriptor(width, height, slices);
    gpu.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: descriptor.size,
        mip_level_count: descriptor.mip_level_count,
        sample_count: descriptor.sample_count,
        dimension: descriptor.dimension,
        format: descriptor.format,
        usage: descriptor.usage,
        view_formats: &[],
        texture_binding_view_dimension: None,
    })
    .create_view(&Default::default())
}

pub(super) fn atlas_columns(width: u32, slices: u32) -> u32 {
    // With the volume texel budget this also bounds the atlas height below 2048.
    (1024 / width).min(slices)
}

pub(super) fn make_group(
    stats: Option<&FroxelBindingStats>,
    device: &wgpu::Device,
    label: &str,
    layout: &wgpu::BindGroupLayout,
    entries: &[wgpu::BindGroupEntry<'_>],
) -> wgpu::BindGroup {
    if let Some(stats) = stats {
        stats.0.fetch_add(1, Ordering::Relaxed);
    }
    nara_render_core::gpu::GpuContext::create_bind_group(
        device,
        &wgpu::BindGroupDescriptor {
            label: Some(label),
            layout,
            entries,
        },
    )
}

pub(super) fn bound_buffer(binding: u32, buffer: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: buffer.as_entire_binding(),
    }
}
