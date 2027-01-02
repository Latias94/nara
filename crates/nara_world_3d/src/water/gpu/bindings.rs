use super::*;

pub(in crate::water) fn array_storage_layout(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::StorageTexture {
            access: wgpu::StorageTextureAccess::WriteOnly,
            format: OCEAN_FORMAT,
            view_dimension: ARRAY_VIEW,
        },
        count: None,
    }
}

pub(in crate::water) fn dynamic_buffer_layout(
    binding: u32,
    visibility: wgpu::ShaderStages,
    ty: wgpu::BufferBindingType,
    bytes: usize,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu::BindingType::Buffer {
            ty,
            has_dynamic_offset: true,
            min_binding_size: wgpu::BufferSize::new(bytes as u64),
        },
        count: None,
    }
}

pub(in crate::water) fn wake_layout(
    binding: u32,
    visibility: wgpu::ShaderStages,
) -> wgpu::BindGroupLayoutEntry {
    dynamic_buffer_layout(
        binding,
        visibility,
        wgpu::BufferBindingType::Storage { read_only: true },
        WAKE_BYTES,
    )
}

fn wake_entry(binding: u32, buffer: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
            buffer,
            offset: 0,
            size: wgpu::BufferSize::new(WAKE_BYTES as u64),
        }),
    }
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub(in crate::water) struct WaterReactiveViewUniform {
    pub(in crate::water) world_to_clip: [[f32; 4]; 4],
    pub(in crate::water) clip_to_world: [[f32; 4]; 4],
    pub(in crate::water) forward_exposure: [f32; 4],
    pub(in crate::water) sun_direction: [f32; 4],
    pub(in crate::water) sun_radiance: [f32; 4],
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(in crate::water) struct WaterReactiveBindingKey {
    pub(in crate::water) textures: [wgpu::TextureView; 6],
    pub(in crate::water) residency: [Option<GpuAllocationId>; 5],
}

#[derive(Clone)]
pub(in crate::water) struct WaterReactiveBinding {
    last_used: u64,
    pub(in crate::water) group: wgpu::BindGroup,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(in crate::water) struct WaterBindingKey {
    pub(in crate::water) textures: [wgpu::TextureView; 10],
    pub(in crate::water) residency: [Option<GpuAllocationId>; 9],
}
impl WaterGpu {
    pub(in crate::water) fn begin_bindings(&mut self) {
        self.foam_jobs.clear();
        self.bindings
            .retain(|key, _| key.residency.iter().flatten().all(|id| id.is_live()));
        self.reactive_bindings
            .retain(|key, _| key.residency.iter().flatten().all(|id| id.is_live()));
    }
    pub(in crate::water) fn bind_reactive(
        &mut self,
        device: &wgpu::Device,
        parameters: &wgpu::Buffer,
        key: WaterReactiveBindingKey,
    ) -> wgpu::BindGroup {
        if let Some(hit) = self.reactive_bindings.get_mut(&key) {
            hit.last_used = self.frame;
            return hit.group.clone();
        }
        if self.reactive_bindings.len() >= 256
            && let Some(old) = self
                .reactive_bindings
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| k.clone())
        {
            self.reactive_bindings.remove(&old);
        }
        let [displacement, normal, foam, hydrology, wind, terrain_height] = &key.textures;
        let entries = [
            uniform_entry::<WaterUniform>(parameters, 0),
            wgpu::BindGroupEntry {
                binding: 1,
                resource: self.reactive_view.as_entire_binding(),
            },
            sampler_entry(4, &self.sampler),
            texture_entry(5, displacement),
            texture_entry(6, normal),
            sampler_entry(7, &self.ocean_sampler),
            texture_entry(8, foam),
            wake_entry(9, parameters),
            texture_entry(10, hydrology),
            texture_entry(11, wind),
            texture_entry(12, terrain_height),
        ];
        let group = bind_group(
            device,
            "nara_water3d_reactive",
            &self.cache.reactive_layout,
            &entries,
        );
        self.reactive_bindings.insert(
            key,
            WaterReactiveBinding {
                last_used: self.frame,
                group: group.clone(),
            },
        );
        group
    }
    pub(in crate::water) fn bind(
        &mut self,
        device: &wgpu::Device,
        parameters: &wgpu::Buffer,
        key: WaterBindingKey,
    ) -> WaterBindings {
        if let Some(hit) = self.bindings.get_mut(&key) {
            hit.last_used = self.frame;
            return hit.clone();
        }
        if self.bindings.len() >= 256
            && let Some(old) = self
                .bindings
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| k.clone())
        {
            self.bindings.remove(&old);
        }
        let binding = WaterBindings::new(device, self, parameters, &key.textures);
        self.bindings.insert(key, binding.clone());
        binding
    }
}
#[derive(Clone)]
pub(in crate::water) struct WaterBindings {
    last_used: u64,
    pub(in crate::water) group: wgpu::BindGroup,
    pub(in crate::water) foam: wgpu::BindGroup,
}

impl WaterBindings {
    pub(in crate::water) fn new(
        device: &wgpu::Device,
        state: &WaterGpu,
        parameters: &wgpu::Buffer,
        textures: &[wgpu::TextureView; 10],
    ) -> Self {
        let [
            color,
            depth,
            reflection,
            displacement,
            normal,
            foam,
            previous,
            hydrology,
            wind,
            terrain_height,
        ] = textures;
        let entries = [
            uniform_entry::<WaterUniform>(parameters, 0),
            texture_entry(1, color),
            texture_entry(2, depth),
            texture_entry(3, reflection),
            sampler_entry(4, &state.sampler),
            texture_entry(5, displacement),
            texture_entry(6, normal),
            sampler_entry(7, &state.ocean_sampler),
            texture_entry(8, foam),
            wake_entry(9, parameters),
            texture_entry(10, hydrology),
            texture_entry(11, wind),
            texture_entry(12, terrain_height),
        ];
        let group = bind_group(device, WATER_LABEL, &state.cache.surface_layout, &entries);
        let compute = bind_group(
            device,
            FOAM_LABEL,
            &state.foam.layout,
            &[
                wgpu::BindGroupEntry {
                    binding: 5,
                    ..uniform_entry::<FoamUniform>(parameters, 0)
                },
                texture_entry(6, previous),
                texture_entry(7, foam),
                texture_entry(8, displacement),
                texture_entry(9, normal),
                sampler_entry(10, &state.ocean_sampler),
                wake_entry(11, parameters),
            ],
        );
        Self {
            last_used: state.frame,
            group,
            foam: compute,
        }
    }
}

pub(in crate::water) struct WaterUploadLayout {
    pub(in crate::water) stride: usize,
    pub(in crate::water) foam: usize,
    pub(in crate::water) ocean: usize,
    pub(in crate::water) wakes: usize,
}

impl WaterUploadLayout {
    pub(in crate::water) fn new(limits: &wgpu::Limits) -> Self {
        let uniform_alignment = limits.min_uniform_buffer_offset_alignment as usize;
        let storage_alignment = limits.min_storage_buffer_offset_alignment as usize;
        let foam = size_of::<WaterUniform>().next_multiple_of(uniform_alignment);
        let ocean = foam + size_of::<FoamUniform>();
        let wakes = (ocean + size_of::<OceanUniform>()).next_multiple_of(storage_alignment);
        Self {
            stride: (wakes + WAKE_BYTES).next_multiple_of(uniform_alignment.max(storage_alignment)),
            foam,
            ocean,
            wakes,
        }
    }

    pub(in crate::water) fn pack(&self, draw: &PendingWater, bytes: &mut [u8]) {
        bytes[..size_of::<WaterUniform>()].copy_from_slice(bytemuck::bytes_of(&draw.uniform));
        bytes[self.foam..self.foam + size_of::<FoamUniform>()]
            .copy_from_slice(bytemuck::bytes_of(&draw.foam));
        if let Some(config) = draw.spectrum {
            bytes[self.ocean..self.ocean + size_of::<OceanUniform>()]
                .copy_from_slice(bytemuck::bytes_of(&OceanUniform::new(config, draw.time)));
        }
        let wakes = bytemuck::cast_slice(draw.wakes.rows());
        bytes[self.wakes..self.wakes + wakes.len()].copy_from_slice(wakes);
    }
}
