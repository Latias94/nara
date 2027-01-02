use bytemuck::{Pod, Zeroable};
use nara_render_3d::RenderFeature3dPrepare;
use nara_render_core::{
    RenderFramePacket, RenderPresentationStamp, RenderTarget, gpu::GpuByteReservation,
};
use nara_render_data_3d::world3d::CASCADE_COUNT;

use crate::{
    gpu::{
        buffer_layout, compute_pipeline, shader_module, texture_entry, texture_layout,
        uniform_buffer, uniform_entry,
    },
    shader::builtin::FFT_OCEAN_3D,
};

use super::{
    OceanSpectrumConfig,
    gpu::{ARRAY_VIEW, FILTERED, OCEAN_FORMAT, OCEAN_TEXTURE_USAGE, array_storage_layout},
};

const OCEAN_LABEL: &str = "nara_ocean_spectrum";
const OCEAN_MIP_LABEL: &str = "nara_ocean_normal_mips";

fn ocean_texture(
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    label: &str,
    resolution: u32,
    mip_level_count: u32,
    usage: wgpu::TextureUsages,
) -> wgpu::Texture {
    gpu.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: resolution,
            height: resolution,
            depth_or_array_layers: CASCADE_COUNT,
        },
        mip_level_count,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: OCEAN_FORMAT,
        usage: usage | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
        texture_binding_view_dimension: None,
    })
}

fn storage_entry(binding: u32, buffer: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: buffer.as_entire_binding(),
    }
}

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Pod, Zeroable)]
pub(super) struct OceanUniform {
    resolution: u32,
    seed: u32,
    seconds: f32,
    choppiness: f32,
    wind_direction: [f32; 2],
    wind_speed: f32,
    amplitude_scale: f32,
    foam_threshold: f32,
    displacement_limit: f32,
    fetch_m: f32,
    water_depth: f32,
    swell: [f32; 4],
    bands: [[f32; 4]; CASCADE_COUNT as usize],
}

const _: () = {
    use std::mem::offset_of;

    assert!(size_of::<OceanUniform>() == 112);
    assert!(offset_of!(OceanUniform, resolution) == 0);
    assert!(offset_of!(OceanUniform, seed) == 4);
    assert!(offset_of!(OceanUniform, seconds) == 8);
    assert!(offset_of!(OceanUniform, choppiness) == 12);
    assert!(offset_of!(OceanUniform, wind_direction) == 16);
    assert!(offset_of!(OceanUniform, wind_speed) == 24);
    assert!(offset_of!(OceanUniform, amplitude_scale) == 28);
    assert!(offset_of!(OceanUniform, foam_threshold) == 32);
    assert!(offset_of!(OceanUniform, displacement_limit) == 36);
    assert!(offset_of!(OceanUniform, fetch_m) == 40);
    assert!(offset_of!(OceanUniform, water_depth) == 44);
    assert!(offset_of!(OceanUniform, swell) == 48);
    assert!(offset_of!(OceanUniform, bands) == 64);
};

impl OceanUniform {
    pub(super) fn new(config: OceanSpectrumConfig, seconds: f32) -> Self {
        let config = config.sanitized();
        Self {
            resolution: config.resolution,
            seed: config.seed,
            seconds,
            choppiness: config.choppiness,
            wind_direction: config.wind_direction.to_array(),
            wind_speed: config.wind_speed,
            amplitude_scale: config.amplitude_scale,
            foam_threshold: config.foam_threshold,
            displacement_limit: displacement_limit(config),
            fetch_m: config.fetch_km * 1000.0,
            water_depth: config.water_depth,
            swell: [
                config.swell_direction.x,
                config.swell_direction.y,
                config.swell_strength,
                std::f32::consts::TAU / config.swell_wavelength,
            ],
            bands: config.bands(),
        }
    }
}

pub(super) struct OceanCompute {
    layout: wgpu::BindGroupLayout,
    mip_layout: wgpu::BindGroupLayout,
    shader: wgpu::ShaderModule,
    pipeline_layout: wgpu::PipelineLayout,
    mip_pipeline_layout: wgpu::PipelineLayout,
    pipelines: [Option<wgpu::ComputePipeline>; 6],
}

pub(super) fn admit(
    device: nara_render_core::gpu::PipelineDevice<'_>,
) -> Result<(), nara_render_core::gpu::WgpuRenderError> {
    use crate::shader::builtin::*;
    for (size, shared) in [
        (FFT_OCEAN_3D_INIT_H0_WORKGROUP_SIZE, 0),
        (FFT_OCEAN_3D_EVOLVE_SPECTRUM_WORKGROUP_SIZE, 0),
        (FFT_OCEAN_3D_IFFT_ROWS_WORKGROUP_SIZE, 256 * 32),
        (FFT_OCEAN_3D_IFFT_COLS_WORKGROUP_SIZE, 256 * 32),
        (FFT_OCEAN_3D_PACK_OCEAN_MAPS_WORKGROUP_SIZE, 0),
    ] {
        nara_render_core::gpu::PipelineTarget::admit_compute(
            device,
            OCEAN_LABEL,
            &[&layout_entries()],
            size,
            shared,
        )?;
    }
    nara_render_core::gpu::PipelineTarget::admit_compute(
        device,
        OCEAN_MIP_LABEL,
        &[&mip_layout_entries()],
        FFT_OCEAN_3D_DOWNSAMPLE_OCEAN_NORMAL_WORKGROUP_SIZE,
        0,
    )?;
    Ok(())
}

fn layout_entries() -> [wgpu::BindGroupLayoutEntry; 5] {
    let buffer = |binding, ty| buffer_layout(binding, wgpu::ShaderStages::COMPUTE, ty);
    let storage = wgpu::BufferBindingType::Storage { read_only: false };
    [
        buffer(0, wgpu::BufferBindingType::Uniform),
        buffer(1, storage),
        buffer(2, storage),
        array_storage_layout(3),
        array_storage_layout(4),
    ]
}

fn mip_layout_entries() -> [wgpu::BindGroupLayoutEntry; 2] {
    [
        texture_layout(12, wgpu::ShaderStages::COMPUTE, FILTERED, ARRAY_VIEW),
        array_storage_layout(13),
    ]
}

#[cfg(test)]
#[test]
fn webgpu_core_ocean_layout() {
    nara_render_core::gpu::adapter_matrix::check(
        nara_render_core::gpu::PipelineTarget::Compute,
        &[&layout_entries()],
        (2, 2),
        "Mali-like-3",
    );
    nara_render_3d::assert_webgpu_core_layout(OCEAN_LABEL, &[&layout_entries()]);
}

#[cfg(test)]
#[test]
fn webgpu_core_ocean_mip_layout() {
    nara_render_core::gpu::adapter_matrix::check(
        nara_render_core::gpu::PipelineTarget::Compute,
        &[&mip_layout_entries()],
        (0, 1),
        "Restricted-1",
    );
    nara_render_3d::assert_webgpu_core_layout(OCEAN_MIP_LABEL, &[&mip_layout_entries()]);
}

#[test]
fn ocean_fft_requires_compute_sparse_index_and_full_workgroup() {
    use nara_render_core::gpu::{
        PipelineRequirementViolation as Error, PipelineRequirementsExt, PipelineTarget,
    };
    use wgpu::{DownlevelFlags as Flags, Features, Limits};
    let mut req = PipelineTarget::Compute.requirements(&[&layout_entries()]);
    let size = crate::shader::builtin::FFT_OCEAN_3D_IFFT_ROWS_WORKGROUP_SIZE;
    req.workgroup_size = Some(size);
    req.workgroup_storage_bytes = Some(8192);
    let check = |limits: Limits, flags| req.check_against_device(&limits, flags, Features::empty());
    let limits = Limits {
        max_compute_workgroup_storage_size: 8192,
        max_bindings_per_bind_group: 5,
        ..Default::default()
    };
    let flags = Flags::all();
    check(limits.clone(), flags).unwrap();
    assert_eq!(
        check(limits.clone(), flags - Flags::COMPUTE_SHADERS),
        Err(Error::Compute)
    );
    assert!(matches!(
        check(
            Limits {
                max_bindings_per_bind_group: 4,
                ..limits.clone()
            },
            flags
        ),
        Err(Error::BindingIndex { index: 4, .. })
    ));
    for limits in [
        Limits {
            max_compute_workgroup_storage_size: 8191,
            ..limits.clone()
        },
        Limits {
            max_compute_workgroup_size_x: size[0] - 1,
            ..limits.clone()
        },
        Limits {
            max_compute_invocations_per_workgroup: size.iter().product::<u32>() - 1,
            ..limits
        },
    ] {
        assert!(check(limits, flags).is_err());
    }
}

#[cfg(test)]
#[test]
fn radix4_digit_reversal_and_inverse_dft_match_reference_for_64_128_256() {
    use std::f64::consts::TAU;

    fn digit_reverse_mixed(mut x: usize, mut rem: usize) -> usize {
        let mut out = 0usize;
        while rem >= 4 {
            out = (out << 2) | (x & 3);
            x >>= 2;
            rem >>= 2;
        }
        if rem == 2 {
            out = (out << 1) | (x & 1);
        }
        out
    }

    fn mul((ar, ai): (f64, f64), (br, bi): (f64, f64)) -> (f64, f64) {
        (ar * br - ai * bi, ar * bi + ai * br)
    }

    for n in [64usize, 128, 256] {
        let input: Vec<(f64, f64)> = (0..n)
            .map(|k| {
                let a = (k as f64 * 0.73 + 0.19).sin();
                let b = (k as f64 * 1.17 - 0.41).cos();
                (a, b)
            })
            .collect();

        // Check digit_reverse_mixed is a bijection on 0..n.
        let mut seen = vec![false; n];
        let mut line = vec![(0.0, 0.0); n];
        for (i, slot) in line.iter_mut().enumerate() {
            let rev = digit_reverse_mixed(i, n);
            assert!(rev < n && !seen[rev], "n={n} i={i} rev={rev}");
            seen[rev] = true;
            *slot = input[rev];
        }

        let mut m = 1usize;
        let mut radix4_stages = 0usize;
        while m * 4 <= n {
            let width = m * 4;
            for i in 0..(n / 4) {
                let j = i % m;
                let base = (i / m) * width + j;
                let phase = TAU * j as f64 / width as f64;
                let w1 = (phase.cos(), phase.sin());
                let w2 = ((2.0 * phase).cos(), (2.0 * phase).sin());
                let w3 = ((3.0 * phase).cos(), (3.0 * phase).sin());
                let x0 = line[base];
                let x1 = mul(line[base + m], w1);
                let x2 = mul(line[base + 2 * m], w2);
                let x3 = mul(line[base + 3 * m], w3);
                let t0 = (x0.0 + x2.0, x0.1 + x2.1);
                let t1 = (x0.0 - x2.0, x0.1 - x2.1);
                let t2 = (x1.0 + x3.0, x1.1 + x3.1);
                let t3 = (x1.0 - x3.0, x1.1 - x3.1);
                line[base] = (t0.0 + t2.0, t0.1 + t2.1);
                line[base + m] = (t1.0 - t3.1, t1.1 + t3.0);
                line[base + 2 * m] = (t0.0 - t2.0, t0.1 - t2.1);
                line[base + 3 * m] = (t1.0 + t3.1, t1.1 - t3.0);
            }
            m = width;
            radix4_stages += 1;
        }
        if m < n {
            for i in 0..(n / 2) {
                let phase = TAU * i as f64 / n as f64;
                let a = line[i];
                let b = mul(line[i + m], (phase.cos(), phase.sin()));
                line[i] = (a.0 + b.0, a.1 + b.1);
                line[i + m] = (a.0 - b.0, a.1 - b.1);
            }
        }
        if n == 256 {
            assert_eq!(radix4_stages, 4);
        }
        let inv_n = 1.0 / n as f64;
        for (idx, &(re, im)) in line.iter().enumerate() {
            let mut ref_re = 0.0;
            let mut ref_im = 0.0;
            for (k, &(xr, xi)) in input.iter().enumerate() {
                let angle = TAU * (idx * k) as f64 / n as f64;
                let (s, c) = angle.sin_cos();
                ref_re += xr * c - xi * s;
                ref_im += xr * s + xi * c;
            }
            let err_re = (re * inv_n - ref_re * inv_n).abs();
            let err_im = (im * inv_n - ref_im * inv_n).abs();
            assert!(
                err_re < 1e-11 && err_im < 1e-11,
                "n={n} idx={idx} err=({err_re}, {err_im})"
            );
        }
    }
}

impl OceanCompute {
    pub(super) fn new(device: &wgpu::Device) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(OCEAN_LABEL),
            entries: &layout_entries(),
        });
        let mip_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(OCEAN_MIP_LABEL),
            entries: &mip_layout_entries(),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(OCEAN_LABEL),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let mip_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(OCEAN_MIP_LABEL),
            bind_group_layouts: &[Some(&mip_layout)],
            immediate_size: 0,
        });
        let shader = shader_module(device, OCEAN_LABEL, FFT_OCEAN_3D());
        Self {
            layout,
            mip_layout,
            shader,
            pipeline_layout,
            mip_pipeline_layout,
            pipelines: Default::default(),
        }
    }
    pub(super) const ENTRIES: [&str; 6] = [
        "init_h0",
        "evolve_spectrum",
        "ifft_rows",
        "ifft_cols",
        "pack_ocean_maps",
        "downsample_ocean_normal",
    ];
    pub(super) fn resident(&self, i: usize) -> bool {
        self.pipelines[i].is_some()
    }
    pub(super) fn ensure(
        &mut self,
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
        i: usize,
    ) {
        let layout = if i == 5 {
            &self.mip_pipeline_layout
        } else {
            &self.pipeline_layout
        };
        self.pipelines[i].get_or_insert_with(|| {
            compute_pipeline(device, cache, &self.shader, Some(layout), Self::ENTRIES[i])
        });
    }
}

// Bound each cascade's sampled displacement in local units. The envelope grows
// quadratically with wind speed, linearly with crossing swell, and includes choppiness.
pub(super) fn displacement_limit(config: OceanSpectrumConfig) -> f32 {
    let config = config.sanitized();
    ((0.08 * config.wind_speed * config.wind_speed + 2.0 * config.swell_strength)
        * config.amplitude_scale
        * config.choppiness.max(1.0))
    .min(nara_core::MAX_HALF_FLOAT)
}

fn target_key(frame: &RenderFramePacket) -> (RenderTarget, RenderPresentationStamp) {
    (frame.target().logical_id(), frame.presentation_stamp())
}

pub(super) struct OceanMaps {
    pub(super) allocation: nara_render_core::gpu::GpuAllocation,
    pub(super) resolution: u32,
    pub(super) displacement: wgpu::TextureView,
    pub(super) normal: wgpu::TextureView,
    uniform: wgpu::Buffer,
    bindings: wgpu::BindGroup,
    mip_bindings: Vec<wgpu::BindGroup>,
    pub(super) reservation: GpuByteReservation,
    pub(super) last_use: u64,
    updates: OceanUpdates,
}

type TargetKey = (RenderTarget, RenderPresentationStamp);

#[derive(Default)]
struct OceanUpdates {
    committed: Option<OceanUniform>,
    committed_h0: Option<SpectrumKey>,
    staged: Vec<(TargetKey, OceanUniform)>,
}

#[derive(Clone, Copy, PartialEq)]
struct SpectrumKey {
    seed: u32,
    bands: [[f32; 4]; CASCADE_COUNT as usize],
    wind_speed: f32,
    wind_direction: [f32; 2],
    fetch_m: f32,
    water_depth: f32,
    swell: [f32; 4],
}

impl OceanUniform {
    fn spectrum_key(self) -> SpectrumKey {
        SpectrumKey {
            seed: self.seed,
            bands: self.bands,
            wind_speed: self.wind_speed,
            wind_direction: self.wind_direction,
            fetch_m: self.fetch_m,
            water_depth: self.water_depth,
            swell: self.swell,
        }
    }
}

impl OceanMaps {
    pub(super) fn bytes(resolution: u32) -> u64 {
        // Spectrum and coefficient buffers, RGBA16F displacement array, full mip chain for
        // the RGBA16F LEAN normal/Jacobian array, and the uniform.
        let base_texels = u64::from(CASCADE_COUNT * resolution * resolution);
        let normal_texels = u64::from(CASCADE_COUNT)
            * ((4 * u64::from(resolution) * u64::from(resolution) - 1) / 3);
        base_texels * (16 + 32 + 8) + normal_texels * 8 + size_of::<OceanUniform>() as u64
    }

    pub(super) fn new(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        compute: &OceanCompute,
        resolution: u32,
        reservation: GpuByteReservation,
    ) -> Self {
        let mip_count = resolution.trailing_zeros() + 1;
        let displacement_tex = ocean_texture(
            gpu,
            "nara_ocean_displacement",
            resolution,
            1,
            OCEAN_TEXTURE_USAGE,
        );
        let displacement = displacement_tex.create_view(&wgpu::TextureViewDescriptor {
            label: Some("nara_ocean_displacement_view"),
            dimension: Some(ARRAY_VIEW),
            ..Default::default()
        });
        let normal_tex = ocean_texture(
            gpu,
            "nara_ocean_normal",
            resolution,
            mip_count,
            OCEAN_TEXTURE_USAGE,
        );
        let normal = normal_tex.create_view(&wgpu::TextureViewDescriptor {
            label: Some("nara_ocean_normal_view"),
            dimension: Some(ARRAY_VIEW),
            ..Default::default()
        });
        let mip_views: Vec<wgpu::TextureView> = (0..mip_count)
            .map(|level| {
                normal_tex.create_view(&wgpu::TextureViewDescriptor {
                    label: Some("nara_ocean_normal_mip_view"),
                    dimension: Some(ARRAY_VIEW),
                    base_mip_level: level,
                    mip_level_count: Some(1),
                    ..Default::default()
                })
            })
            .collect();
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
        let bindings = nara_render_core::gpu::GpuContext::create_bind_group(
            gpu.device(),
            &wgpu::BindGroupDescriptor {
                label: Some(OCEAN_LABEL),
                layout: &compute.layout,
                entries: &[
                    uniform_entry::<OceanUniform>(&uniform, 0),
                    storage_entry(1, &spectrum),
                    storage_entry(2, &coefficients),
                    texture_entry(3, &displacement),
                    texture_entry(4, &mip_views[0]),
                ],
            },
        );
        let mip_bindings: Vec<wgpu::BindGroup> = mip_views
            .windows(2)
            .map(|pair| {
                nara_render_core::gpu::GpuContext::create_bind_group(
                    gpu.device(),
                    &wgpu::BindGroupDescriptor {
                        label: Some(OCEAN_MIP_LABEL),
                        layout: &compute.mip_layout,
                        entries: &[texture_entry(12, &pair[0]), texture_entry(13, &pair[1])],
                    },
                )
            })
            .collect();
        Self {
            allocation: Default::default(),
            resolution,
            displacement,
            normal,
            uniform,
            bindings,
            mip_bindings,
            reservation,
            last_use: 0,
            updates: OceanUpdates::default(),
        }
    }

    pub(super) fn finish_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        let key = target_key(frame);
        self.updates.finish(key, submitted);
    }

    pub(super) fn has_recorded_update(&self) -> bool {
        self.updates.committed.is_some() || !self.updates.staged.is_empty()
    }

    pub(super) fn discard_unsubmitted(&mut self) {
        self.updates.staged.clear();
    }

    pub(super) fn update(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        compute: &OceanCompute,
        values: OceanUniform,
        (source, offset): (&wgpu::Buffer, u64),
    ) {
        let Some(initialize) = self.updates.stage(target_key(gpu.frame_packet()), values) else {
            return;
        };
        gpu.encoder().copy_buffer_to_buffer(
            source,
            offset,
            &self.uniform,
            0,
            size_of::<OceanUniform>() as u64,
        );
        use crate::shader::builtin::{
            FFT_OCEAN_3D_DOWNSAMPLE_OCEAN_NORMAL_WORKGROUP_SIZE,
            FFT_OCEAN_3D_EVOLVE_SPECTRUM_WORKGROUP_SIZE, FFT_OCEAN_3D_INIT_H0_WORKGROUP_SIZE,
            FFT_OCEAN_3D_PACK_OCEAN_MAPS_WORKGROUP_SIZE, dispatch,
        };
        let extent = [self.resolution, self.resolution, CASCADE_COUNT];
        gpu.record_scope("world.water.ocean_fft", |gpu| {
            if initialize {
                let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some("nara_ocean_init"),
                    timestamp_writes: None,
                });
                pass.set_pipeline(compute.pipelines[0].as_ref().unwrap());
                pass.set_bind_group(0, &self.bindings, &[]);
                let [x, y, z] =
                    dispatch::dispatch_workgroups_3d(extent, FFT_OCEAN_3D_INIT_H0_WORKGROUP_SIZE);
                pass.dispatch_workgroups(x, y, z);
            }
            let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some(OCEAN_LABEL),
                timestamp_writes: None,
            });
            // Each FFT workgroup processes one complete row or column.
            let fft = [self.resolution, 1, CASCADE_COUNT];
            for (pipeline, [x, y, z]) in compute.pipelines[1..5].iter().zip([
                dispatch::dispatch_workgroups_3d(
                    extent,
                    FFT_OCEAN_3D_EVOLVE_SPECTRUM_WORKGROUP_SIZE,
                ),
                fft,
                fft,
                dispatch::dispatch_workgroups_3d(
                    extent,
                    FFT_OCEAN_3D_PACK_OCEAN_MAPS_WORKGROUP_SIZE,
                ),
            ]) {
                pass.set_pipeline(pipeline.as_ref().unwrap());
                pass.set_bind_group(0, &self.bindings, &[]);
                pass.dispatch_workgroups(x, y, z);
            }
            let mip_pipeline = compute.pipelines[5].as_ref().unwrap();
            pass.set_pipeline(mip_pipeline);
            for (index, mip_bindings) in self.mip_bindings.iter().enumerate() {
                let mip_res = (self.resolution >> (index as u32 + 1)).max(1);
                let [x, y, z] = dispatch::dispatch_workgroups_3d(
                    [mip_res, mip_res, CASCADE_COUNT],
                    FFT_OCEAN_3D_DOWNSAMPLE_OCEAN_NORMAL_WORKGROUP_SIZE,
                );
                pass.set_bind_group(0, mip_bindings, &[]);
                pass.dispatch_workgroups(x, y, z);
            }
        });
    }
}

impl OceanUpdates {
    fn finish(&mut self, key: TargetKey, submitted: bool) {
        self.staged.retain(|(owner, values)| {
            if *owner != key {
                return true;
            }
            if submitted {
                self.committed = Some(*values);
                self.committed_h0 = Some(values.spectrum_key());
            }
            false
        });
    }

    fn stage(&mut self, key: TargetKey, values: OceanUniform) -> Option<bool> {
        // A peer encoder may be discarded. Only this target's own writes can
        // supply unsubmitted maps or the initial spectrum for a later pass.
        let local = self
            .staged
            .iter()
            .rev()
            .find(|(owner, _)| *owner == key)
            .map(|(_, values)| *values);
        let prior = local.or(self.committed);
        if prior == Some(values) {
            return None;
        }
        let initialize = local.map(OceanUniform::spectrum_key).or(self.committed_h0)
            != Some(values.spectrum_key());
        self.staged.push((key, values));
        Some(initialize)
    }
}

#[test]
fn aborted_peer_cannot_supply_another_targets_spectrum() {
    let mut world = nara_ecs::World::new();
    let camera = world.spawn_empty().id();
    let key = || {
        target_key(&crate::gpu::test_frame(
            &world,
            [(
                camera,
                nara_core::ViewMapping3d::new(nara_core::Mat4::IDENTITY).unwrap(),
            )],
        ))
    };
    let (a, b) = (key(), key());
    let mut updates = OceanUpdates::default();
    let mut values = OceanUniform::new(Default::default(), 1.);
    assert_eq!(updates.stage(a, values), Some(true));
    assert_eq!(updates.stage(b, values), Some(true));
    updates.finish(a, false);
    updates.finish(b, true);
    assert_eq!(updates.stage(b, values), None);
    values.seconds += 1.;
    assert_eq!(updates.stage(b, values), Some(false));
    values.seed ^= 1;
    assert_eq!(updates.stage(a, values), Some(true));
    assert_eq!(updates.stage(b, values), Some(true));
    updates.finish(b, true);
    updates.finish(a, false);
    assert_eq!(updates.stage(a, values), None);
}
