use super::super::{Params, ShadowCullParams};
use super::*;
use shared_stream::{enable_noop_culling, pass, read_buffer};
use wgpu::{BufferUsages as Usage, util::DeviceExt};

#[test]
#[ignore = "requires a native WGPU adapter"]
fn stable_command_compaction_gpu_readback() {
    let gpu = shared_gpu(None);
    assert_ne!(gpu.adapter().get_info().backend, wgpu::Backend::Noop);
    let device = gpu.device();
    let buffer = |contents: &[u8], usage| {
        device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("nara_compaction_oracle"),
            contents,
            usage,
        })
    };
    let mut n = 0u32;
    let runs = [0, 7, 9, 150, 64, 1, 65, 4096].map(|len| {
        n += len;
        [n - len, len]
    });
    let table = buffer(bytemuck::cast_slice(&runs), Usage::STORAGE);
    for (shadow, recovered, entry) in [
        (false, false, "compact_runs_main"),
        (false, true, "compact_runs_recovered"),
        (true, false, "compact_shadow_runs"),
    ] {
        let layers = if shadow { 3 } else { 2 };
        let total = n as usize * layers;
        let sentinel = [0xdead_beefu32; 5];
        let mut input = vec![sentinel; 2 * total + layers * runs.len()];
        let mut expected = input.clone();
        for layer in 0..layers {
            for (run, &[start, len]) in runs.iter().enumerate() {
                let base = layer * n as usize + start as usize;
                let mut count = 0;
                for i in 0..len as usize {
                    let id = (base + i) as u32;
                    let alive = match run {
                        1 => false,
                        2 => (i + layer).is_multiple_of(2),
                        3 => matches!(i, 0 | 63 | 64 | 127 | 128 | 149) || i % 13 == layer,
                        4 | 5 => true,
                        _ => (i + layer * 3).is_multiple_of(7),
                    };
                    let cmd = [
                        id + 3,
                        if alive { id + 1 } else { 0 },
                        id * 5,
                        (!id),
                        id + 100_000,
                    ];
                    input[base + i] = cmd;
                    expected[base + i] = cmd;
                    if alive && (shadow || recovered || layer == 0) {
                        expected[total + base + count] = cmd;
                        count += 1;
                    }
                }
                if shadow || recovered || layer == 0 {
                    expected[2 * total + layer * runs.len() + run][0] = count as u32;
                }
            }
        }
        let args = buffer(
            bytemuck::cast_slice(&input),
            Usage::STORAGE | Usage::COPY_SRC,
        );
        let params = if shadow {
            let params = ShadowCullParams {
                command_count: n,
                layer_count: layers as u32,
                run_count: runs.len() as u32,
                multi_draw: 1,
                shared_first_instance: 1,
                ..bytemuck::Zeroable::zeroed()
            };
            buffer(bytemuck::bytes_of(&params), Usage::UNIFORM)
        } else {
            let params = Params::new(
                ViewportRect::from_extent(Extent2d::new(1, 1).unwrap()).unwrap(),
                Mat4::IDENTITY,
                (None, false),
                (true, true),
                Vec3::ZERO,
                0.,
                (1, n, 1),
            );
            buffer(bytemuck::bytes_of(&params), Usage::UNIFORM)
        };
        use crate::shader::builtin::culling::{PBR_CULL, PBR_SHADOW_CULL};
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(entry),
            source: wgpu::ShaderSource::Wgsl(
                if shadow {
                    PBR_SHADOW_CULL()
                } else {
                    PBR_CULL()
                }
                .into(),
            ),
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some(entry),
            layout: None,
            module: &module,
            entry_point: Some(entry),
            compilation_options: Default::default(),
            cache: None,
        });
        use nara_render_core::gpu::{bind_group, binding, dispatch_compute};
        let group = bind_group(
            device,
            entry,
            &pipeline.get_bind_group_layout(0),
            &[
                binding(0, params.as_entire_binding()),
                binding(if shadow { 8 } else { 3 }, args.as_entire_binding()),
                binding(if shadow { 7 } else { 8 }, table.as_entire_binding()),
            ],
        );
        let staging = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(entry),
            size: args.size(),
            usage: Usage::COPY_DST | Usage::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        let groups = runs.len() as u32 * if shadow { 3 } else { 1 };
        // Force a padded second dimension even on hardware with a very large grid.
        dispatch_compute(
            &mut encoder,
            Some(entry),
            &pipeline,
            &group,
            [5, groups.div_ceil(5), 1],
        );
        encoder.copy_buffer_to_buffer(&args, 0, &staging, 0, args.size());
        gpu.queue().submit([encoder.finish()]);
        let bytes = read_buffer(&gpu, &staging);
        for (i, word) in bytemuck::cast_slice::<_, [u32; 5]>(&bytes)
            .iter()
            .enumerate()
        {
            assert_eq!(*word, expected[i], "{entry} command or count slot {i}");
        }
        eprintln!(
            "{entry} verified {} slots including untouched tails",
            expected.len()
        );
    }
}

fn lighting(world: &mut World) {
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: 256,
        shadow_distance: 25.,
        ..Default::default()
    });
    world.spawn((
        DirectionalLight {
            color: Color::WHITE,
            intensity: 3.,
            shadows_enabled: true,
        },
        Transform {
            rotation: Quat::from_rotation_y(0.16),
            ..Default::default()
        },
    ));
}

fn point(i: usize, side: usize) -> Vec3 {
    let axis = |i: usize| ((i as f32 + 0.5) / side as f32 - 0.5) * 5.6;
    Vec3::new(axis(i % side), axis(i / side), -5.)
}

fn cube(i: usize, side: usize) -> Mesh3d {
    Mesh3d::from_mesh(geometry::cuboid(Vec3::splat((4.0 + i as f32 * 0.01) / side as f32)).unwrap())
}

pub(in crate::gpu::gpu_driven) fn validate_profiles() {
    use wgpu::Features as F;
    let features = F::TEXTURE_BINDING_ARRAY
        | F::SAMPLED_TEXTURE_AND_STORAGE_BUFFER_ARRAY_NON_UNIFORM_INDEXING
        | F::PARTIALLY_BOUND_BINDING_ARRAY
        | F::INDIRECT_FIRST_INSTANCE;
    for mdi in [true, false] {
        let requested = if mdi {
            features | F::MULTI_DRAW_INDIRECT_COUNT
        } else {
            features
        };
        let gpu = super::super::tests::noop_gpu(Some(requested));
        let env = nara_render_core::gpu::GpuEnvConfig::from_env().unwrap();
        let tier1 = env.force_tier1 || env.force_no_compute;
        if !tier1 {
            assert!(gpu.device().features().contains(requested));
        }
        for controls in [false, true] {
            let mut probe = Probe::with_gpu(gpu.clone());
            enable_noop_culling(&mut probe);
            assert_eq!(probe.driven().multi_draw, mdi && !tier1);
            let image = image_target(256, 256);
            let mut world = World::new();
            world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));
            let view = spawn_view(&mut world, image);
            lighting(&mut world);
            for i in 0..64 {
                // Masked coverage forces actual Group 2 consumption even in depth and CSM.
                world.spawn((
                    cube(i, 8),
                    Transform::from_translation(point(i, 8)),
                    bindless::cube_material(i as u8, 0, true),
                ));
                if controls && (i == 13 || i == 47) {
                    let control = StandardMaterial::from_asset(
                        Material3dAsset::new(Material3dDescriptor {
                            height_scale: 0.01,
                            double_sided: i == 47,
                            ..Default::default()
                        })
                        .unwrap(),
                    );
                    world.spawn((cube(i + 64, 8), Transform::from_xyz(0., 0., -7.), control));
                }
            }
            propagate_scene(&mut world);
            for warm in [false, true] {
                let output = probe.render(&world, [(image, view)]);
                probe.finish(output);
                let stats = pass(&mut probe)
                    .view_submission_stats(view.target, view.id)
                    .unwrap();
                let driven = probe.stats(view);
                assert_eq!(driven.pool_pages, 1);
                assert_eq!(driven.hiz_pass2_active, warm);
                let batches = if controls { 66 } else { 64 };
                assert_eq!(stats.draw_batches, batches);
                assert_eq!(driven.eligible_indirect_draws, batches);
                let driven = probe.driven();
                let entry = &driven.views[&(view.target, view.id)];
                let shadow = &driven.shadow_views[&(view.target, view.id)]
                    .csm_roster
                    .scratch;
                assert_eq!(shadow.layers.len(), if warm { 2 } else { 3 });
                let native = mdi && !tier1;
                let shadow_entry = &driven.shadow_views[&(view.target, view.id)];
                assert_eq!(entry.buffers.as_ref().unwrap().runs.is_some(), native);
                assert_eq!(shadow_entry.csm.as_ref().unwrap().runs.is_some(), native);
                let run_count = if tier1 {
                    batches
                } else if controls {
                    3
                } else {
                    1
                };
                for runs in [&entry.runs, &shadow.runs] {
                    assert_eq!(runs.len(), run_count);
                    if !tier1 {
                        let run = runs.iter().find(|run| run.batch_range.len() == 64).unwrap();
                        assert_eq!(run.command_range.len(), 64);
                    }
                }
                let passes = shadow.layers.len() + 2 + usize::from(warm);
                eprintln!("mdi={native} controls={controls} passes={passes} {stats:?}");
                assert_eq!(stats.direct_draw_calls, 0);
                assert_eq!(
                    stats.native_mdi_calls,
                    if native { passes * run_count } else { 0 }
                );
                assert_eq!(
                    stats.indirect_draw_calls,
                    if native { 0 } else { passes * batches }
                );
                assert_eq!(
                    stats.indirect_slot_binds,
                    if tier1 { passes * batches } else { passes }
                );
                assert_eq!(stats.mesh_page_binds, passes);
                if !controls {
                    assert_eq!(stats.pipeline_binds, passes);
                    assert_eq!(
                        stats.material_group_binds,
                        if tier1 { passes * batches } else { passes }
                    );
                    assert_eq!(stats.custom_group_binds, passes);
                }
            }
        }
    }
}

pub(in crate::gpu::gpu_driven) fn validate_mobility(gpu: GpuContext) {
    let mut probe = Probe::with_gpu(gpu);
    enable_noop_culling(&mut probe);
    let image = image_target(256, 256);
    let mut world = World::new();
    let view = spawn_view(&mut world, image);
    lighting(&mut world);
    world.resource_mut::<ShadowConfig3d>().static_cascade_cache = true;
    for i in 0..8 {
        let mobility = if i % 2 == 0 {
            crate::ShadowMobility3d::Dynamic
        } else {
            crate::ShadowMobility3d::Static
        };
        world.spawn((
            cube(i, 8),
            Transform::from_translation(point(i, 8)),
            unlit(RED),
            mobility,
        ));
    }
    propagate_scene(&mut world);
    let output = probe.render(&world, [(image, view)]);
    probe.finish(output);
    let driven = probe.driven();
    let shadow = &driven.shadow_views[&(view.target, view.id)]
        .csm_roster
        .scratch;
    assert_eq!(shadow.groups.len(), 8);
    // All three static layers are dirty. Only cascades intersecting dynamic
    // bounds need a separate overlay.
    assert!((4..=6).contains(&shadow.layers.len()));
    assert_eq!(
        shadow.runs.len(),
        if driven.shared_first_instance { 2 } else { 8 }
    );
    for run in &shadow.runs {
        let groups = &shadow.groups[run.batch_range.clone()];
        assert!(
            groups
                .iter()
                .all(|g| g.max_lod_flags == groups[0].max_lod_flags)
        );
        assert_eq!(
            groups.len(),
            if driven.shared_first_instance { 4 } else { 1 }
        );
    }
}

fn swatch(index: usize) -> [u8; 3] {
    [
        32 + 13 * (index % 16) as u8,
        30 + 14 * (index / 16) as u8,
        224 - (index % 64) as u8 * 3,
    ]
}

fn textured(index: usize) -> StandardMaterial {
    let [r, g, b] = swatch(index);
    let texel = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        vec![r, g, b, 255],
    )
    .unwrap();
    StandardMaterial::from_asset(
        Material3dAsset::new(Material3dDescriptor {
            shading_model: ShadingModel3d::Unlit,
            base_color_texture: Some(TextureBinding3d {
                texture: nara_asset::TextureRef::inline(texel),
                sampler: SamplerDescriptor::NEAREST_CLAMP,
                uv_set: Default::default(),
                uv_transform: Default::default(),
            }),
            ..Default::default()
        })
        .unwrap(),
    )
}

fn workload(id: usize, native: bool) -> (RenderImagePacket, World, ExtractedView) {
    let mut image = image_target(256, 256);
    if native && id == 3 {
        image = image.with_post_process_mode(PostProcessMode::Inherit);
    }
    let mut world = World::new();
    let view = spawn_view(&mut world, image);
    let multi = id == 3;
    if multi {
        lighting(&mut world);
        world.entity_mut(view.camera_entity).insert((
            crate::MotionVectors3d::default(),
            nara_render_core::gpu::post_process::HdrSettings::linear(),
        ));
    }
    let side = if multi { 64 } else { 16 };
    let meshes: Vec<_> = (0..if multi { 64 } else { 1 })
        .map(|i| cube(i, side))
        .collect();
    let materials: Vec<_> = (0..if multi { 64 } else { 256 })
        .map(|i| {
            if id == 1 {
                unlit(swatch(i))
            } else {
                textured(i)
            }
        })
        .collect();
    for i in 0..side * side {
        // Each W3 row permutes the 64 materials across all 64 distinct meshes.
        let material = if multi { (i + i / side) % side } else { i };
        world.spawn((
            meshes[i % meshes.len()].clone(),
            Transform::from_translation(point(i, side)),
            materials[material].clone(),
        ));
    }
    propagate_scene(&mut world);
    (image, world, view)
}

// Validate the benchmark's actual cardinalities on CPU-only workers too.
pub(in crate::gpu::gpu_driven) fn validate_matrix() {
    for features in [None, Some(wgpu::Features::empty())] {
        let gpu = super::super::tests::noop_gpu(features);
        let caps = gpu.capabilities().material_submission;
        let bindless = caps.supports_bindless_materials();
        for id in 1..=3 {
            // NOOP has no linear HDR attachment formats. The live matrix adds
            // the velocity consumer and checks the resulting motion texture.
            let (image, world, view) = workload(id, false);
            let mut probe = Probe::with_gpu(gpu.clone());
            enable_noop_culling(&mut probe);
            for _ in 0..2 {
                let output = probe.render(&world, [(image, view)]);
                probe.finish(output);
            }
            let stats = pass(&mut probe)
                .view_submission_stats(view.target, view.id)
                .unwrap();
            let active = probe.stats(view);
            eprintln!("NOOP W{id} bindless={bindless} {stats:?} {active:?}");
            assert!(active.hiz_pass2_active);
            assert_eq!(active.cpu_fallback_draws, 0);
            let batches = match (id, bindless) {
                (1, _) | (2, true) => 1,
                (2, false) => 256,
                (3, true) => 64,
                _ => 4096,
            };
            assert_eq!(stats.draw_batches, batches);
            assert_eq!(active.eligible_indirect_draws, batches);
            let driven = probe.driven();
            let entry = &driven.views[&(view.target, view.id)];
            assert_eq!(entry.instance_count, if id == 3 { 4096 } else { 256 });
            assert_eq!(entry.runs.len(), if bindless { 1 } else { batches });
            if id == 3 {
                assert!(driven.shadow_views[&(view.target, view.id)].csm.is_some());
            }
        }
    }
}

#[test]
#[ignore = "requires a native WGPU adapter, run in release with auto and NARA_WGPU_FORCE_TIER=1"]
fn phase_a_anti_goodhart_matrix_and_parity() {
    use std::time::Instant;
    let gpu = shared_gpu(None);
    let info = gpu.adapter().get_info();
    assert_ne!(info.backend, wgpu::Backend::Noop);
    let forced = nara_render_core::gpu::GpuEnvConfig::from_env()
        .unwrap()
        .force_tier1;
    let mode = if forced { "tier1" } else { "auto" };
    let caps = gpu.capabilities().material_submission;
    eprintln!(
        "phase_a mode={mode} adapter={} backend={:?} {caps:?}",
        info.name, info.backend
    );
    if forced {
        assert!(
            !caps.texture_binding_array
                && !caps.indirect_first_instance
                && !caps.multi_draw_indirect_count
        );
    }
    eprintln!(
        "mode workload draw_batches direct_draw_calls indirect_draw_calls native_mdi_calls pipeline_binds material_group_binds mesh_page_binds indirect_slot_binds cpu_submit_ms gpu_ms wall_ms gpu_samples"
    );
    for id in 1..=3 {
        let (image, mut world, view) = workload(id, true);
        let readback = ImageReadback::new(&gpu, image.extent());
        let mut reference = Probe::with_gpu(gpu.clone());
        pass(&mut reference).force_bindful = true;
        let mut probe = Probe::with_gpu(gpu.clone());
        let velocity = (id == 3).then(|| {
            [
                shared_stream::velocity_buffer(&mut reference),
                shared_stream::velocity_buffer(&mut probe),
            ]
        });
        world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::CpuDirect));
        let expected = reference.render_pixels(&world, image, view, &readback);
        world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Auto));
        let actual = probe.render_pixels(&world, image, view, &readback);
        assert_pixel_parity(&expected, &actual, "cold frame");
        let side = if id == 3 { 64 } else { 16 };
        for i in 0..side * side {
            let p = view.world_to_viewport_3d(point(i, side)).unwrap();
            let pixel = actual[p.y as usize * 256 + p.x as usize];
            if id == 3 {
                assert!(pixel[..3].iter().any(|&c| c > 12), "missing W3 cube {i}");
            } else {
                assert!(
                    pixel[..3]
                        .iter()
                        .zip(swatch(i))
                        .all(|(&a, b)| a.abs_diff(b) <= 1),
                    "W{id} cube {i} {pixel:?}"
                );
            }
        }
        if let Some([direct, indirect]) = velocity {
            let moved = ExtractedView {
                mapping: PROJECTION
                    .view_mapping(Mat4::from_translation(Vec3::X * 0.025), view.viewport)
                    .unwrap()
                    .into(),
                ..view
            };
            world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::CpuDirect));
            let direct_pixels = reference.render_pixels(&world, image, moved, &readback);
            world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Auto));
            let indirect_pixels = probe.render_pixels(&world, image, moved, &readback);
            assert_pixel_parity(&direct_pixels, &indirect_pixels, "moving frame");
            let motion = read_buffer(&gpu, &indirect);
            assert!(motion == read_buffer(&gpu, &direct));
            assert!(
                motion
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .any(|&v| u16::from_le_bytes(v) & 0x7fff != 0)
            );
        }
        drop(reference);
        // Readbacks and parity work stay outside the timing window. Each sample
        // waits for its own GPU submission, so wall time includes queue completion.
        const FRAMES: u32 = 32;
        let mut cpu = Duration::ZERO;
        let mut wall = Duration::ZERO;
        let mut gpu_time = Duration::ZERO;
        let mut samples = 0;
        let mut counters = [0usize; 8];
        for frame in 0..8 + FRAMES {
            let start = Instant::now();
            let output = probe.render(&world, [(image, view)]);
            let submit = start.elapsed();
            let ticket = output.report.ticket.ticket();
            probe.finish(output);
            let elapsed = start.elapsed();
            if frame < 8 {
                continue;
            }
            cpu += submit;
            wall += elapsed;
            if let Some((timing, _)) = probe.renderer.gpu_timings_for_submission(ticket) {
                gpu_time += timing.duration;
                samples += 1;
            }
            let stats = pass(&mut probe)
                .view_submission_stats(view.target, view.id)
                .unwrap();
            let active = probe.stats(view);
            assert!(active.hiz_pass2_active && active.eligible_indirect_draws > 0);
            assert_eq!(active.cpu_fallback_draws, 0);
            assert_eq!(stats.direct_draw_calls, 0);
            assert!(stats.indirect_draw_calls + stats.native_mdi_calls > 0);
            if id == 3 {
                assert!(
                    probe
                        .driven()
                        .view_has_shadow_buffers(view.target, view.id)
                        .0
                );
            }
            for (sum, value) in counters.iter_mut().zip([
                stats.draw_batches,
                stats.direct_draw_calls,
                stats.indirect_draw_calls,
                stats.native_mdi_calls,
                stats.pipeline_binds,
                stats.material_group_binds,
                stats.mesh_page_binds,
                stats.indirect_slot_binds,
            ]) {
                *sum += value;
            }
        }
        let pixels = probe.render_pixels(&world, image, view, &readback);
        assert_pixel_parity(&expected, &pixels, "steady state");
        capture_pixels(
            &format!("phase-a-{mode}-w{id}"),
            MsaaSamples::Off,
            image.extent(),
            &pixels,
        );
        let ms = |duration: Duration, count: u32| duration.as_secs_f64() * 1000. / f64::from(count);
        let gpu_ms = if samples > 0 {
            format!("{:.3}", ms(gpu_time, samples))
        } else {
            "unavailable".to_owned()
        };
        let columns = counters
            .map(|total| format!("{:.2}", total as f64 / f64::from(FRAMES)))
            .join(" ");
        eprintln!(
            "{mode} W{id} {columns} {:.3} {gpu_ms} {:.3} {samples}/{FRAMES}",
            ms(cpu, FRAMES),
            ms(wall, FRAMES)
        );
    }
}
