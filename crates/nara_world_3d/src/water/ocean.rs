use bytemuck::{Pod, Zeroable};
use nara_core::Vec2;
use nara_render_3d::RenderFeature3dPrepare;
use nara_render_data::world3d::CASCADE_COUNT;

use crate::{
    gpu::{
        GpuInitialization, buffer_layout, compute_pipeline, shader_module, texture_entry,
        uniform_buffer, uniform_entry,
    },
    shader::builtin::FFT_OCEAN_3D,
};

use super::{
    OceanSpectrumConfig,
    gpu::{ARRAY_VIEW, OCEAN_FORMAT, OCEAN_TEXTURE_USAGE, array_storage_layout},
};

const OCEAN_LABEL: &str = "nara_ocean_spectrum";

fn ocean_array(
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    label: &str,
    resolution: u32,
    usage: wgpu::TextureUsages,
) -> wgpu::TextureView {
    gpu.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: resolution,
            height: resolution,
            depth_or_array_layers: CASCADE_COUNT,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: OCEAN_FORMAT,
        usage: usage | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    })
    .create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(ARRAY_VIEW),
        ..Default::default()
    })
}

fn storage_entry(binding: u32, buffer: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: buffer.as_entire_binding(),
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct OceanUniform {
    resolution: u32,
    seed: u32,
    seconds: f32,
    choppiness: f32,
    wind_direction: [f32; 2],
    wind_speed: f32,
    amplitude_scale: f32,
    foam_threshold: f32,
    padding: [f32; 3],
    bands: [[f32; 4]; CASCADE_COUNT as usize],
}

const _: () = {
    use std::mem::offset_of;

    assert!(size_of::<OceanUniform>() == 96);
    assert!(offset_of!(OceanUniform, resolution) == 0);
    assert!(offset_of!(OceanUniform, seed) == 4);
    assert!(offset_of!(OceanUniform, seconds) == 8);
    assert!(offset_of!(OceanUniform, choppiness) == 12);
    assert!(offset_of!(OceanUniform, wind_direction) == 16);
    assert!(offset_of!(OceanUniform, wind_speed) == 24);
    assert!(offset_of!(OceanUniform, amplitude_scale) == 28);
    assert!(offset_of!(OceanUniform, foam_threshold) == 32);
    assert!(offset_of!(OceanUniform, padding) == 36);
    assert!(offset_of!(OceanUniform, bands) == 48);
};

impl OceanUniform {
    pub(super) fn new(config: OceanSpectrumConfig, seconds: f32) -> Self {
        Self {
            resolution: config.resolution,
            seed: config.seed,
            seconds,
            choppiness: config.choppiness,
            wind_direction: config.wind_direction.to_array(),
            wind_speed: config.wind_speed,
            amplitude_scale: config.amplitude_scale,
            foam_threshold: config.foam_threshold,
            padding: [0.0; 3],
            bands: config.bands(),
        }
    }
}

pub(super) struct OceanCompute {
    layout: wgpu::BindGroupLayout,
    init: wgpu::ComputePipeline,
    update: [wgpu::ComputePipeline; 4],
}

impl OceanCompute {
    pub(super) fn new(device: &wgpu::Device) -> Self {
        let buffer = |binding, ty| wgpu::BindGroupLayoutEntry {
            visibility: wgpu::ShaderStages::COMPUTE,
            ..buffer_layout(binding, ty)
        };
        let storage = wgpu::BufferBindingType::Storage { read_only: false };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(OCEAN_LABEL),
            entries: &[
                buffer(0, wgpu::BufferBindingType::Uniform),
                buffer(1, storage),
                buffer(2, storage),
                array_storage_layout(3),
                array_storage_layout(4),
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(OCEAN_LABEL),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let shader = shader_module(device, OCEAN_LABEL, FFT_OCEAN_3D);
        let pipeline = |entry| compute_pipeline(device, &shader, Some(&pipeline_layout), entry);
        Self {
            layout,
            init: pipeline("init_h0"),
            update: [
                "evolve_spectrum",
                "ifft_rows",
                "ifft_cols",
                "pack_ocean_maps",
            ]
            .map(pipeline),
        }
    }
}

pub(super) struct OceanMaps {
    pub(super) resolution: u32,
    pub(super) displacement: wgpu::TextureView,
    pub(super) normal: wgpu::TextureView,
    uniform: wgpu::Buffer,
    bindings: wgpu::BindGroup,
    pub(super) spectrum: Option<(u32, f32, f32, Vec2)>,
    pub(super) initialization: GpuInitialization,
    pub(super) updated: bool,
}

impl OceanMaps {
    pub(super) fn new(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        compute: &OceanCompute,
        resolution: u32,
    ) -> Self {
        let displacement = ocean_array(
            gpu,
            "nara_ocean_displacement",
            resolution,
            OCEAN_TEXTURE_USAGE,
        );
        let normal = ocean_array(gpu, "nara_ocean_normal", resolution, OCEAN_TEXTURE_USAGE);
        let uniform = uniform_buffer::<OceanUniform>(gpu, OCEAN_LABEL);
        let mut storage = |label, stride| {
            gpu.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: u64::from(CASCADE_COUNT * resolution * resolution) * stride,
                usage: wgpu::BufferUsages::STORAGE,
                mapped_at_creation: false,
            })
        };
        let spectrum = storage("nara_ocean_h0", 16);
        let coefficients = storage("nara_ocean_coefficients", 32);
        let bindings = gpu.device().create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(OCEAN_LABEL),
            layout: &compute.layout,
            entries: &[
                uniform_entry::<OceanUniform>(&uniform, 0),
                storage_entry(1, &spectrum),
                storage_entry(2, &coefficients),
                texture_entry(3, &displacement),
                texture_entry(4, &normal),
            ],
        });
        Self {
            resolution,
            displacement,
            normal,
            uniform,
            bindings,
            spectrum: None,
            initialization: GpuInitialization::default(),
            updated: false,
        }
    }

    pub(super) fn update(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        compute: &OceanCompute,
        config: OceanSpectrumConfig,
        (source, offset): (&wgpu::Buffer, u64),
    ) {
        gpu.encoder().copy_buffer_to_buffer(
            source,
            offset,
            &self.uniform,
            0,
            size_of::<OceanUniform>() as u64,
        );
        let spectrum = (
            config.seed,
            config.patch_size,
            config.wind_speed,
            config.wind_direction,
        );
        if self.spectrum != Some(spectrum) {
            self.spectrum = Some(spectrum);
            self.initialization = GpuInitialization::default();
        }
        use crate::shader::builtin::{
            FFT_OCEAN_3D_EVOLVE_SPECTRUM_WORKGROUP_SIZE, FFT_OCEAN_3D_INIT_H0_WORKGROUP_SIZE,
            FFT_OCEAN_3D_PACK_OCEAN_MAPS_WORKGROUP_SIZE, dispatch,
        };
        let extent = [self.resolution, self.resolution, CASCADE_COUNT];
        self.initialization.run(gpu, |gpu| {
            let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("nara_ocean_init"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&compute.init);
            pass.set_bind_group(0, &self.bindings, &[]);
            let [x, y, z] =
                dispatch::dispatch_workgroups_3d(extent, FFT_OCEAN_3D_INIT_H0_WORKGROUP_SIZE);
            pass.dispatch_workgroups(x, y, z);
        });
        let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some(OCEAN_LABEL),
            timestamp_writes: None,
        });
        // Each FFT workgroup processes one complete row or column.
        let fft = [self.resolution, 1, CASCADE_COUNT];
        for (pipeline, [x, y, z]) in compute.update.iter().zip([
            dispatch::dispatch_workgroups_3d(extent, FFT_OCEAN_3D_EVOLVE_SPECTRUM_WORKGROUP_SIZE),
            fft,
            fft,
            dispatch::dispatch_workgroups_3d(extent, FFT_OCEAN_3D_PACK_OCEAN_MAPS_WORKGROUP_SIZE),
        ]) {
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &self.bindings, &[]);
            pass.dispatch_workgroups(x, y, z);
        }
    }
}
