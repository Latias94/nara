use nara_core::{Aabb3d, Mat4, Vec3};
use nara_render_core::gpu::{GpuContext, poll_gpu};
use std::time::Duration;
use wgpu::util::DeviceExt;

mod builtin {
    include!(concat!(env!("OUT_DIR"), "/builtins.rs"));
}
mod tiles {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/froxel_fog/tiles.rs"
    ));
}

const GRID: [u32; 3] = [32, 19, 23];

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn tiled_and_full_scan_injection_are_bit_identical() {
    let gpu = nara_render_host::OffscreenRunner::request_gpu(
        Some(if cfg!(target_os = "macos") {
            wgpu::Backends::METAL
        } else {
            wgpu::Backends::VULKAN
        }),
        None,
    )
    .unwrap();
    let tiled = builtin::FROXEL_INJECT();
    // Keep all coordinate, blending and packing code identical to production.
    let mut reference = tiled.to_owned();
    reference.replace_range(
        tiled.find("let tile = cell").unwrap()..tiled.find("let volume = volumes[idx]").unwrap(),
        "for (var i = fog.grid.w; i > 0u; i -= 1u) { let idx = i - 1u; ",
    );
    use nara_render_3d::CameraProjection;
    for camera in [
        CameraProjection::Perspective {
            fov_y: 1.1,
            near: 0.1,
            far: Some(100.0),
        },
        CameraProjection::Perspective {
            fov_y: 1.1,
            near: 0.1,
            far: None,
        },
        CameraProjection::Orthographic {
            zoom: 1.0,
            height: 4.0,
            near: 0.1,
            far: 100.0,
        },
    ] {
        let projection = camera
            .projection_matrix(nara_render_core::ViewportRect::new(0, 0, 140, 100).unwrap())
            .unwrap();
        let clip = Mat4::from_translation(Vec3::new(-0.023, 0.041, 0.0)) * projection;
        for exponent in [0.5, 2.0] {
            let actual = inject(&gpu, clip, exponent, tiled, true);
            let expected = inject(&gpu, clip, exponent, &reference, false);
            assert!(expected.iter().any(|&x| x != 0));
            assert_eq!(
                actual.iter().zip(&expected).position(|(a, b)| a != b),
                None,
                "{projection:?} exponent {exponent}"
            );
        }
    }
}

fn pack_fog_params(source: &str, clip: Mat4, exponent: f32) -> (Vec<u8>, [f32; 4]) {
    let module = naga::front::wgsl::parse_str(source).unwrap();
    let (_, fog_var) = module
        .global_variables
        .iter()
        .find(|(_, var)| {
            var.space == naga::AddressSpace::Uniform
                && var.binding
                    == Some(naga::ResourceBinding {
                        group: 0,
                        binding: 0,
                    })
        })
        .expect("FogParameters uniform at binding(0)");
    let naga::TypeInner::Struct { members, span } = &module.types[fog_var.ty].inner else {
        panic!("expected FogParameters struct");
    };
    let field_offset = |name: &str| -> usize {
        members
            .iter()
            .find(|m| m.name.as_deref() == Some(name))
            .unwrap_or_else(|| panic!("missing FogParameters::{name}"))
            .offset as usize
    };
    let medium_ty = members
        .iter()
        .find(|m| m.name.as_deref() == Some("medium"))
        .expect("missing FogParameters::medium")
        .ty;
    let range_in_medium = match &module.types[medium_ty].inner {
        naga::TypeInner::Struct { members, .. } => {
            members
                .iter()
                .find(|m| m.name.as_deref() == Some("range"))
                .expect("missing Atmosphere::range")
                .offset as usize
        }
        _ => panic!("expected Atmosphere struct"),
    };
    let [width, height, slices] = GRID;
    let range = [0.1, 100.0, exponent, 1000f32.ln()];
    let mut bytes = vec![0u8; *span as usize];
    let write = |buf: &mut [u8], offset: usize, data: &[u8]| {
        buf[offset..offset + data.len()].copy_from_slice(data);
    };
    write(
        &mut bytes,
        field_offset("clip_to_relative"),
        bytemuck::cast_slice(&clip.inverse().to_cols_array_2d()),
    );
    write(
        &mut bytes,
        field_offset("grid"),
        bytemuck::cast_slice(&[width, height, slices, 64u32]),
    );
    write(
        &mut bytes,
        field_offset("view_depth_axis"),
        bytemuck::cast_slice(&[0.0f32, 0.0, -1.0, 0.0]),
    );
    write(
        &mut bytes,
        field_offset("density"),
        bytemuck::cast_slice(&[0.0f32, 0.0, 0.0, 1.0]),
    );
    write(
        &mut bytes,
        field_offset("temporal"),
        bytemuck::cast_slice(&[0.65f32, 0.0, 0.0, 0.0]),
    );
    write(
        &mut bytes,
        field_offset("medium") + range_in_medium,
        bytemuck::cast_slice(&range),
    );
    (bytes, range)
}

#[test]
#[ignore = "froxel GPU suite layout check"]
fn froxel_injection_test_uniform_matches_current_fog_parameters_layout() {
    let (bytes, range) = pack_fog_params(builtin::FROXEL_INJECT(), Mat4::IDENTITY, 1.0);
    assert_eq!(bytes.len(), 944);
    assert_eq!(&bytes[160..176], bytemuck::bytes_of(&[32u32, 19, 23, 64]));
    assert_eq!(
        &bytes[176..192],
        bytemuck::bytes_of(&[0.0f32, 0.0, -1.0, 0.0])
    );
    assert_eq!(
        &bytes[224..240],
        bytemuck::bytes_of(&[0.0f32, 0.0, 0.0, 1.0])
    );
    assert_eq!(
        &bytes[320..336],
        bytemuck::bytes_of(&[0.65f32, 0.0, 0.0, 0.0])
    );
    assert_eq!(&bytes[528..544], bytemuck::bytes_of(&range));
}

fn inject(gpu: &GpuContext, clip: Mat4, exponent: f32, source: &str, tiled: bool) -> Vec<u8> {
    let device = gpu.device();
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: None,
        source: wgpu::ShaderSource::Wgsl(source.into()),
    });
    let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: None,
        layout: None,
        module: &shader,
        entry_point: Some("cs_main"),
        compilation_options: Default::default(),
        cache: None,
    });
    let [width, height, slices] = GRID;
    let (params_bytes, range) = pack_fog_params(source, clip, exponent);
    let mut volumes = Vec::new();
    let boxes: Vec<_> = (0..64)
        .map(|i| {
            let (center, half) = match i {
                31 | 32 | 63 => (Vec3::NEG_Z * 4.0, Vec3::splat(1.8)),
                61 => (Vec3::ZERO, Vec3::splat(0.3)),
                62 => (Vec3::new(-0.05, 0.0, -0.12), Vec3::splat(0.05)),
                _ => (
                    Vec3::new(
                        (i % 9) as f32 - 4.0,
                        (i % 5) as f32 - 2.0,
                        -0.5 - i as f32 * 0.21,
                    ),
                    Vec3::splat(0.6),
                ),
            };
            volumes.extend(
                (Mat4::from_scale(half.recip()) * Mat4::from_translation(-center))
                    .to_cols_array_2d(),
            );
            volumes.push([i as f32 / 64.0, 0.4, 0.5, 0.1 + i as f32 * 0.01]);
            volumes.push([0.2, 0.0, 0.1, 0.4]);
            volumes.push([(i % 2) as f32, (i % 3) as f32, 0.3, 0.0]);
            Aabb3d::from_center_half_extents(center, half).unwrap()
        })
        .collect();
    let mut masks = vec![tiles::TileMask::default(); tiles::tile_count(GRID)];
    tiles::build_masks(
        &mut masks,
        GRID,
        clip,
        nara_core::Vec3::NEG_Z,
        range,
        boxes.into_iter(),
    );
    let buffer = |contents: &[u8], usage| {
        device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: None,
            contents,
            usage,
        })
    };
    let params = buffer(&params_bytes, wgpu::BufferUsages::UNIFORM);
    let volumes = buffer(bytemuck::cast_slice(&volumes), wgpu::BufferUsages::STORAGE);
    let masks = buffer(bytemuck::cast_slice(&masks), wgpu::BufferUsages::STORAGE);
    let noise = buffer(&[0; 64 * 48], wgpu::BufferUsages::STORAGE);
    let size = wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 2 * slices,
    };
    let desc = wgpu::TextureDescriptor {
        label: None,
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D3,
        format: wgpu::TextureFormat::Rgba16Float,
        usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
        texture_binding_view_dimension: None,
    };
    let medium = device.create_texture(&desc);
    let view = medium.create_view(&Default::default());
    let dummy = device
        .create_texture(&wgpu::TextureDescriptor {
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            ..desc
        })
        .create_view(&Default::default());
    let sampler = device.create_sampler(&Default::default());
    let mut entries = vec![
        wgpu::BindGroupEntry {
            binding: 0,
            resource: params.as_entire_binding(),
        },
        wgpu::BindGroupEntry {
            binding: 1,
            resource: volumes.as_entire_binding(),
        },
        wgpu::BindGroupEntry {
            binding: 2,
            resource: wgpu::BindingResource::TextureView(&view),
        },
        wgpu::BindGroupEntry {
            binding: 4,
            resource: noise.as_entire_binding(),
        },
        wgpu::BindGroupEntry {
            binding: 5,
            resource: wgpu::BindingResource::TextureView(&dummy),
        },
        wgpu::BindGroupEntry {
            binding: 6,
            resource: wgpu::BindingResource::Sampler(&sampler),
        },
    ];
    if tiled {
        entries.push(wgpu::BindGroupEntry {
            binding: 3,
            resource: masks.as_entire_binding(),
        });
    }
    let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout: &pipeline.get_bind_group_layout(0),
        entries: &entries,
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    {
        let mut pass = encoder.begin_compute_pass(&Default::default());
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(width.div_ceil(4), height.div_ceil(4), slices.div_ceil(4));
    }
    let result = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: u64::from(width * height * slices * 16),
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    encoder.copy_texture_to_buffer(
        medium.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &result,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width * 8),
                rows_per_image: Some(height),
            },
        },
        size,
    );
    gpu.queue().submit([encoder.finish()]);
    let slice = result.slice(..);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |r| tx.send(r).unwrap());
    let timeout = Duration::from_secs(10);
    poll_gpu(gpu, None, timeout).unwrap();
    rx.recv_timeout(timeout).unwrap().unwrap();
    slice.get_mapped_range().unwrap().to_vec()
}
