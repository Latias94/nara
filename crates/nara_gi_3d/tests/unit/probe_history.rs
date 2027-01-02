use std::time::Duration;

use nara_core::UVec3;
use nara_render_core::gpu::{GpuContext, bind_group, buffer_binding, texture_binding};

use super::*;

#[test]
#[ignore = "requires a Vulkan WGPU adapter"]
fn gpu_ddgi_seeds_every_entered_slot_across_signed_scroll_and_full_wrap() {
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: if cfg!(target_os = "macos") {
                wgpu::Backends::METAL
            } else {
                wgpu::Backends::VULKAN
            },
            ..wgpu::InstanceDescriptor::new_without_display_handle_from_env()
        }),
        None,
    )
    .unwrap();
    let device = gpu.device();
    check_occluded_cascade_and_backface_threshold(&gpu);
    let queue = gpu.queue();
    let pipeline = crate::compute_pipeline(
        device,
        gpu.pipeline_cache(),
        UPDATE,
        shader::DDGI_UPDATE(),
        &UPDATE_ENTRIES,
    );
    let counts = UVec3::new(4, 3, 3);
    let oct = 4;
    let stride = oct + 2;
    let layout = Layout {
        cascade: crate::DdgiCascade3d {
            counts,
            spacing: 2.0,
        },
        oct: [oct; 2],
    };
    let size = wgpu::Extent3d {
        width: counts.x * stride,
        height: counts.y * counts.z * stride,
        depth_or_array_layers: 1,
    };
    let texture = |size, format, usage| {
        device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size,
            format,
            usage,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            view_formats: &[],
            texture_binding_view_dimension: None,
        })
    };
    let maps: [[wgpu::Texture; 2]; 2] = std::array::from_fn(|_| {
        std::array::from_fn(|_| {
            texture(
                size,
                FORMAT,
                wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::STORAGE_BINDING
                    | wgpu::TextureUsages::COPY_DST
                    | wgpu::TextureUsages::COPY_SRC,
            )
        })
    });
    let seed: Vec<_> = (0..size.height)
        .flat_map(|y| {
            (0..size.width).map(move |x| {
                let probe = (y / stride) * counts.x + x / stride;
                [0x3000 + probe as u16, 0x3100, 0x3200, 0x3c00]
            })
        })
        .collect();
    for map in &maps[0] {
        queue.write_texture(
            map.as_image_copy(),
            bytemuck::cast_slice(&seed),
            wgpu::TexelCopyBufferLayout {
                bytes_per_row: Some(size.width * 8),
                rows_per_image: None,
                offset: 0,
            },
            size,
        );
    }
    let views = maps.each_ref().map(|maps| {
        maps.each_ref()
            .map(|map| map.create_view(&Default::default()))
    });
    let depth = texture(
        wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
        wgpu::TextureFormat::Depth32Float,
        wgpu::TextureUsages::TEXTURE_BINDING,
    )
    .create_view(&Default::default());
    let neutral = nara_render_3d::ScreenLightingFallbacks::new(device, queue);
    let uniform = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: size_of::<Update>() as u64,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: u64::from(size.height * 512),
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let influences = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: size_of::<Influences>() as u64,
        usage: wgpu::BufferUsages::STORAGE,
        mapped_at_creation: false,
    });
    let groups = [0, 1].map(|i| {
        bind_group(
            device,
            UPDATE,
            &pipeline.get_bind_group_layout(0),
            &[
                buffer_binding(
                    0,
                    &uniform,
                    0,
                    wgpu::BufferSize::new(size_of::<Update>() as u64),
                ),
                texture_binding(1, &views[i][0]),
                texture_binding(2, &views[i][1]),
                texture_binding(3, &views[1 - i][0]),
                texture_binding(4, &views[1 - i][1]),
                texture_binding(5, &depth),
                texture_binding(6, &neutral.indirect),
                texture_binding(7, &neutral.indirect),
                buffer_binding(8, &influences, 0, None),
            ],
        )
    });
    let mut previous = [seed.clone(), seed];
    let mut state = State::advance(layout, [0.0; 3], Vec3::ZERO, Vec3::ZERO, None, 0.0).0;
    // Starting from toroidal slots [2, 3, 0, 1], move one cell forward, one back,
    // then wrap a full lattice in each direction. A pure rebase leaves the cells unchanged.
    let cases = [
        (0.0, 0.0, 0b0000),
        (0.0, 0.0, 0b0000),
        (24.0, 0.0, 0b0000),
        (24.0, 2.0, 0b0100),
        (24.0, 0.0, 0b0100),
        (24.0, 8.0, 0b1111),
        (24.0, -2.0, 0b1111),
        (24.0, -2.0, 0b0000),
    ];
    for (frame, (offset, x, entered)) in cases.into_iter().enumerate() {
        let eye = Vec3::X * (x - offset as f32);
        let (current, lattice) =
            State::advance(layout, [offset, 0.0, 0.0], eye, eye, Some(state), 0.0);
        state = current;
        queue.write_buffer(
            &uniform,
            0,
            bytemuck::bytes_of(&Update {
                lattice,
                ..Update::zeroed()
            }),
        );
        let mut encoder = device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_compute_pass(&Default::default());
            pass.set_pipeline(&pipeline);
            pass.set_bind_group(0, &groups[frame % 2], &[]);
            pass.dispatch_workgroups(counts.x, counts.y, counts.z);
        }
        for (index, map) in maps[1 - frame % 2].iter().enumerate() {
            encoder.copy_texture_to_buffer(
                map.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &readback,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: index as u64 * u64::from(size.height * 256),
                        bytes_per_row: Some(256),
                        rows_per_image: None,
                    },
                },
                size,
            );
        }
        let submission = queue.submit([encoder.finish()]);
        let slice = readback.slice(..);
        let (send, receive) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |result| {
            send.send(result).unwrap()
        });
        let timeout = Duration::from_secs(10);
        device
            .poll(wgpu::PollType::Wait {
                submission_index: submission,
                timeout: Some(timeout),
            })
            .unwrap();
        receive.recv_timeout(timeout).unwrap().unwrap();
        {
            let bytes = slice.get_mapped_range().unwrap();
            for (map, previous) in previous.iter_mut().enumerate() {
                let start = map * (size.height * 256) as usize;
                for y in 0..size.height {
                    let row = start + y as usize * 256;
                    let data = bytemuck::cast_slice::<u8, [u16; 4]>(
                        &bytes[row..row + (size.width * 8) as usize],
                    );
                    for x in 0..size.width {
                        let index = (y * size.width + x) as usize;
                        let slot_x = x / stride;
                        let tile_y = y / stride;
                        let slot_y = tile_y % counts.y;
                        let slot_z = tile_y / counts.y;
                        let probe = tile_y * counts.x + slot_x;
                        let phase = (slot_x + 2 * slot_y + 3 * slot_z) & 3;
                        let actual = data[x as usize];
                        // Coverage uses both alpha channels. An unseeded texel makes its
                        // probe contribute nothing, even on a later lit resolve.
                        assert_eq!(actual[3], 0x3c00, "map={map}, probe={probe}, frame={frame}");
                        if (entered & (1 << slot_x)) != 0 || phase == ((frame + 1) % 4) as u32 {
                            if map == 0 {
                                assert_eq!(actual, [0, 0, 0, 0x3c00]);
                            } else {
                                // Convolved distance moments round to one half-float ULP from one.
                                assert!(
                                    actual[..2].iter().all(|value| value.abs_diff(0x3c00) <= 1)
                                );
                                assert_eq!(actual[2..], [0, 0x3c00]);
                            }
                        } else {
                            assert_eq!(
                                actual, previous[index],
                                "map={map}, probe={probe}, frame={frame}"
                            );
                        }
                        previous[index] = actual;
                    }
                }
            }
        }
        readback.unmap();
    }
}

fn check_occluded_cascade_and_backface_threshold(gpu: &GpuContext) {
    use nara_render_core::gpu::sampler_binding;
    let device = gpu.device();
    // Constant one-texel atlases with clamp-to-edge emulate a fully occluded
    // neighborhood. Compare seeded and unseeded corners at the same position.
    let source = format!(
        "{}{}",
        shader::DDGI_RESOLVE(),
        r#"
@group(0) @binding(9) var<storage,read_write> samples: array<vec4f,2>;
@compute @workgroup_size(1) fn check_cascade() {
    var lattice: Lattice;
    lattice.first_probe_spacing = vec4f(0.,0.,0.,1.);
    lattice.counts = vec4u(4u);
    lattice.oct_phase_valid = vec4u(4u);
    lattice.blending = vec4f(3.);
    let p = vec3f(1.5);
    let n = vec3f(0.,1.,0.);
    let fine = cascade(lattice, near_irradiance, near_distance, p, n);
    let empty = cascade(lattice, far_irradiance, near_distance, p, n);
    samples[0] = vec4f(mix(vec3f(8.), fine.rgb, fine.a),fine.a);
    samples[1] = vec4f(mix(vec3f(8.), empty.rgb, empty.a),empty.a);
}"#
    );
    let kernel = |source: String, entry_point| {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: None,
            source: wgpu::ShaderSource::Wgsl(source.into()),
        });
        device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: None,
            layout: None,
            module: &module,
            entry_point: Some(entry_point),
            compilation_options: Default::default(),
            cache: None,
        })
    };
    let pipeline = kernel(source, "check_cascade");
    // Two workgroups straddle the 25% backface threshold with otherwise identical rays.
    let classify = kernel(
        format!(
            "{}{}",
            shader::DDGI_UPDATE(),
            r#"
@group(0) @binding(9) var<storage, read_write> samples: array<vec4f,4>;
@compute @workgroup_size(64) fn classify(@builtin(workgroup_id) group: vec3u,
    @builtin(local_invocation_index) lane: u32) {
    let back = lane < 16u + group.x;
    ray_directions[lane] = vec4f(0.,0.,1.,0.);
    ray_results[lane] = select(vec4f(1.), vec4f(0.,0.,0.,-0.2), back);
    workgroupBarrier();
    if lane == 0u {
        let invalid = probe_is_invalid(count_probe_backfaces());
        samples[2u + group.x] = select(irradiance(vec2u(0u), 1u), vec4f(0.0), invalid);
    }
}"#
        ),
        "classify",
    );
    let atlas = |alpha: u8| {
        let tex = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d::default(),
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        gpu.queue().write_texture(
            tex.as_image_copy(),
            &[0, 0, 0, alpha],
            wgpu::TexelCopyBufferLayout::default(),
            tex.size(),
        );
        tex.create_view(&Default::default())
    };
    let seeded = atlas(255);
    let empty = atlas(0);
    let sampler = device.create_sampler(&Default::default());
    let buffer = |usage| {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: 64,
            usage,
            mapped_at_creation: false,
        })
    };
    let output = buffer(wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC);
    let readback = buffer(wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST);
    let group = bind_group(
        device,
        RESOLVE,
        &pipeline.get_bind_group_layout(0),
        &[
            texture_binding(3, &seeded),
            texture_binding(4, &seeded),
            texture_binding(5, &empty),
            sampler_binding(8, &sampler),
            buffer_binding(9, &output, 0, None),
        ],
    );
    let classifiers = bind_group(
        device,
        UPDATE,
        &classify.get_bind_group_layout(0),
        &[buffer_binding(9, &output, 0, None)],
    );
    let mut encoder = device.create_command_encoder(&Default::default());
    {
        let mut pass = encoder.begin_compute_pass(&Default::default());
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(1, 1, 1);
        pass.set_pipeline(&classify);
        pass.set_bind_group(0, &classifiers, &[]);
        pass.dispatch_workgroups(2, 1, 1);
    }
    encoder.copy_buffer_to_buffer(&output, 0, &readback, 0, 64);
    gpu.queue().submit([encoder.finish()]);
    readback
        .slice(..)
        .map_async(wgpu::MapMode::Read, |result| result.unwrap());
    device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
    let bytes = readback.slice(..).get_mapped_range().unwrap();
    let samples = bytemuck::cast_slice::<u8, [f32; 4]>(&bytes);
    assert_eq!(samples[..2], [[0., 0., 0., 1.], [8., 8., 8., 0.]]);
    assert_eq!(samples[2], [0.75, 0.75, 0.75, 1.]);
    assert_eq!(samples[3], [0.; 4]);
}
