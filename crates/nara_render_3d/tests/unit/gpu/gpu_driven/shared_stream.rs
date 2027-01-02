use super::*;
use nara_render_core::{
    gpu::{
        GraphPass, PostProcessPass, PostProcessStage, RenderPassContext, post_process::HdrSettings,
    },
    graph::PassId,
};

struct Velocity(wgpu::Buffer);
impl PostProcessPass for Velocity {
    fn required_view_transients(&self) -> &[&'static str] {
        &[crate::Render3dShared::VELOCITY_LABEL]
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        graph: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let texture = graph.read(1)?.texture.unwrap();
        assert_eq!(texture.format(), wgpu::TextureFormat::Rgba16Float);
        context.encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &self.0,
                layout: wgpu::TexelCopyBufferLayout {
                    bytes_per_row: Some(256 * 8),
                    ..Default::default()
                },
            },
            texture.size(),
        );
        Ok(())
    }
}

pub(super) fn velocity_buffer(probe: &mut Probe) -> wgpu::Buffer {
    let buffer = probe.gpu.device().create_buffer(&wgpu::BufferDescriptor {
        label: Some("nara_3d_shared_stream_velocity"),
        size: 256 * 256 * 8,
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    probe
        .renderer
        .passes_mut()
        .register_post_process(
            PassId("test.shared_stream"),
            PostProcessStage::BeforeToneMapping,
            Velocity(buffer.clone()),
        )
        .unwrap();
    buffer
}

pub(super) fn read_buffer(gpu: &GpuContext, buffer: &wgpu::Buffer) -> Vec<u8> {
    let (tx, rx) = mpsc::channel();
    buffer
        .slice(..)
        .map_async(wgpu::MapMode::Read, move |r| tx.send(r).unwrap());
    gpu.device()
        .poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(Duration::from_secs(10)),
        })
        .unwrap();
    rx.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
    let data = buffer.slice(..).get_mapped_range().unwrap().to_vec();
    buffer.unmap();
    data
}

fn scene(image: RenderImagePacket) -> (World, ExtractedView, Entity) {
    let mut world = World::new();
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: 256,
        shadow_distance: 25.,
        ..Default::default()
    });
    let view = spawn_view(&mut world, image);
    world
        .entity_mut(view.camera_entity)
        .insert(crate::MotionVectors3d::default());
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
    for i in 0..62u8 {
        let material = if i % 4 == 0 {
            bindless::cube_material(i, 0, false)
        } else {
            StandardMaterial::from_asset(
                Material3dAsset::new(Material3dDescriptor {
                    height_scale: if i % 2 == 1 { 0.01 } else { 0. },
                    double_sided: i % 4 == 3,
                    base_color: Color::from_srgb_u8(60 + i * 3, 210 - i, 100, 255),
                    ..Default::default()
                })
                .unwrap(),
            )
        };
        world.spawn((
            Mesh3d::from_mesh(geometry::cuboid(Vec3::splat(0.37 + f32::from(i) * 0.001)).unwrap()),
            Transform::from_xyz(
                (f32::from(i % 8) - 3.5) * 0.66,
                (f32::from(i / 8) - 3.5) * 0.66,
                -5.,
            ),
            material,
        ));
    }
    world.spawn((
        Mesh3d::from_mesh(geometry::quad(Vec2::splat(9.)).unwrap()),
        Transform::from_xyz(0., 0., -7.),
        StandardMaterial::default(),
    ));
    let occluder = spawn_quad(&mut world, Vec2::splat(3.5), OCCLUDER, RED);
    propagate_scene(&mut world);
    (world, view, occluder)
}

pub(super) fn pass(probe: &mut Probe) -> &mut Gpu3dPass {
    probe
        .renderer
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
        .unwrap()
}

fn check_shadow_groups(probe: &mut Probe, view: ExtractedView, shared: bool, readback: bool) {
    let gpu = probe.gpu.clone();
    let renderer = pass(probe);
    let driven = &renderer.driven;
    let shadow = &driven.shadow_views[&(view.target, view.id)]
        .csm_roster
        .scratch;
    assert_eq!(shadow.bounds.len(), 64);
    assert_eq!(shadow.templates.len(), 64);
    for row in &shadow.bounds {
        let draw = &renderer.scene.instances.draws[row.draw_slot as usize];
        let mesh = driven.pool.resident(&draw.mesh).unwrap();
        assert_eq!(mesh.page_id(), 0);
        let group = &shadow.groups[row.group_index as usize];
        let command = &shadow.templates[group.lod_commands[0] as usize];
        assert_eq!(command.slot_base, group.lod_slot_bases[0]);
        assert_eq!(command.first_index, mesh.first_index());
        assert_eq!(command.base_vertex, mesh.base_vertex());
    }
    if readback && !shadow.layers.is_empty() {
        let buffers = driven.shadow_views[&(view.target, view.id)]
            .csm
            .as_ref()
            .unwrap();
        let size = (shadow.layers.len() * 64 * size_of::<DrawIndexedIndirectArgs>()) as u64;
        let staging = gpu.device().create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_3d_shadow_args_readback"),
            size,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = gpu.device().create_command_encoder(&Default::default());
        encoder.copy_buffer_to_buffer(&buffers.arguments, 0, &staging, 0, size);
        gpu.queue().submit([encoder.finish()]);
        let bytes = read_buffer(&gpu, &staging);
        for (i, cmd) in bytemuck::cast_slice::<u8, DrawIndexedIndirectArgs>(&bytes)
            .iter()
            .enumerate()
        {
            assert_eq!(cmd.first_instance, if shared { i as u32 } else { 0 });
        }
    }
}

// NOOP advertises no format capabilities. Supply the WebGPU Core R32Float usage
// for command validation only. Native tests always use the actual adapter limits.
pub(super) fn enable_noop_culling(probe: &mut Probe) {
    let gpu = probe.gpu.clone();
    assert_eq!(gpu.adapter().get_info().backend, wgpu::Backend::Noop);
    let driven = &mut pass(probe).driven;
    driven.enable_noop_culling(&gpu);
}

pub(in crate::gpu::gpu_driven) fn validate(gpu: GpuContext) {
    let readback = gpu.adapter().get_info().backend != wgpu::Backend::Noop;
    let image = image_target(256, 256).with_post_process_mode(if readback {
        PostProcessMode::Inherit
    } else {
        PostProcessMode::Disabled
    });
    let (mut world, straight, occluder) = scene(image);
    if readback {
        world
            .entity_mut(straight.camera_entity)
            .insert(HdrSettings::linear());
    }
    let turned = ExtractedView {
        mapping: PROJECTION
            .view_mapping(Mat4::from_rotation_y(0.04), straight.viewport)
            .unwrap()
            .into(),
        ..straight
    };
    let mut auto = Probe::with_gpu(gpu.clone());
    let mut portable = Probe::with_gpu(gpu.clone());
    // Exercise both encoders on the same device without changing process-wide environment.
    let fallback = pass(&mut portable);
    fallback.force_bindful = true;
    fallback.driven.prepare_device(&gpu);
    fallback.driven.shared_first_instance = false;
    fallback.driven.multi_draw = false;
    if !readback {
        enable_noop_culling(&mut auto);
        enable_noop_culling(&mut portable);
    }
    let velocities = readback.then(|| [velocity_buffer(&mut auto), velocity_buffer(&mut portable)]);
    let colors = ImageReadback::new(&gpu, image.extent());
    for (frame, view) in [straight, turned].into_iter().enumerate() {
        if frame == 1 {
            world.get_mut::<Transform>(occluder).unwrap().translation.x = 12.;
            propagate_scene(&mut world);
        }
        let mut images = Vec::new();
        for (index, probe) in [&mut auto, &mut portable].into_iter().enumerate() {
            let output = probe.render(&world, [(image, view)]);
            if readback {
                images.push(probe.pixels(&colors, &output, image));
            }
            probe.finish(output);
            let driven = probe.stats(view);
            let stats = pass(probe)
                .view_submission_stats(view.target, view.id)
                .unwrap();
            let shared = index == 0
                && gpu
                    .capabilities()
                    .material_submission
                    .supports_shared_indirect_stream();
            eprintln!(
                "frame={frame} reference={} shared={shared} {stats:?} {driven:?}",
                index == 1
            );
            assert_eq!(driven.pool_pages, 1);
            assert_eq!(driven.eligible_indirect_draws, 64);
            assert_eq!(driven.hiz_pass2_active, frame == 1);
            assert!(
                probe
                    .driven()
                    .view_has_shadow_buffers(view.target, view.id)
                    .0
            );
            check_shadow_groups(probe, view, shared, readback);
            assert_eq!(stats.draw_batches, 64);
            assert_eq!(stats.direct_draw_calls, 0);
            let mdi = shared && probe.driven().multi_draw;
            let passes = if mdi {
                stats.native_mdi_calls / 3
            } else {
                stats.indirect_draw_calls / 64
            };
            assert!(passes >= 3);
            assert_eq!(stats.native_mdi_calls, if mdi { 3 * passes } else { 0 });
            assert_eq!(stats.indirect_draw_calls, if mdi { 0 } else { 64 * passes });
            assert_eq!(stats.mesh_page_binds, passes);
            assert_eq!(
                stats.indirect_slot_binds,
                if shared { passes } else { 64 * passes }
            );
            assert!(stats.pipeline_binds <= 4 * passes);
            assert!(stats.material_group_binds <= 20);
            if !readback {
                assert_eq!(stats.pipeline_binds, 3 * passes);
                let bindless = index == 0 && crate::gpu::material::bindless_limits(&gpu).is_some();
                assert_eq!(stats.material_group_binds, if bindless { 2 } else { 18 });
            }
            if readback {
                let state = probe.readback_cull_state(view);
                for (i, (main, recover)) in
                    state.final_args.iter().zip(&state.recover_args).enumerate()
                {
                    assert_eq!(main.first_instance, if shared { i as u32 } else { 0 });
                    assert_eq!(
                        recover.first_instance,
                        if shared { 64 + i as u32 } else { 0 }
                    );
                }
                if frame == 1 {
                    assert!(state.recover_args.iter().any(|a| a.instance_count != 0));
                }
            }
        }
        if readback {
            assert!(images[0].windows(2).any(|p| p[0] != p[1]));
            assert_pixel_parity(&images[1], &images[0], "shared stream with CSM");
            capture_pixels(
                if frame == 0 {
                    "shared-cold"
                } else {
                    "shared-recovered"
                },
                MsaaSamples::Off,
                image.extent(),
                &images[0],
            );
            let [auto, reference] = velocities
                .as_ref()
                .unwrap()
                .each_ref()
                .map(|buffer| read_buffer(&gpu, buffer));
            assert!(auto == reference, "velocity differs from per-batch slices");
            if frame == 1 {
                assert!(auto.as_chunks::<8>().0.iter().any(|pixel| {
                    pixel[..4]
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .any(|&v| u16::from_le_bytes(v) & 0x7fff != 0)
                }));
            }
        }
    }
}

pub(in crate::gpu::gpu_driven) fn validate_atlas(gpu: GpuContext) {
    let image = image_target(256, 256);
    let (mut world, view, _) = scene(image);
    let mut probe = Probe::with_gpu(gpu.clone());
    enable_noop_culling(&mut probe);
    for x in [-1., 1.] {
        world.spawn((
            SpotLight {
                color: Color::WHITE,
                intensity: 300.,
                range: 15.,
                inner_angle: 0.3,
                outer_angle: 0.7,
                shadows_enabled: true,
            },
            Transform::from_xyz(x, 0., -1.),
        ));
    }
    propagate_scene(&mut world);
    let output = probe.render(&world, [(image, view)]);
    probe.finish(output);
    assert!(
        probe
            .driven()
            .view_has_shadow_buffers(view.target, view.id)
            .1
    );
    assert_eq!(
        probe.driven().shadow_views[&(view.target, view.id)]
            .atlas_roster
            .scratch
            .layers
            .len(),
        2
    );
    let stats = pass(&mut probe)
        .view_submission_stats(view.target, view.id)
        .unwrap();
    // Three cascades, two atlas tiles, depth and color. Both tiles use one render pass.
    let mdi = probe.driven().multi_draw && probe.driven().shared_first_instance;
    assert_eq!(stats.native_mdi_calls, if mdi { 7 * 3 } else { 0 });
    assert_eq!(stats.indirect_draw_calls, if mdi { 0 } else { 7 * 64 });
    assert_eq!(stats.mesh_page_binds, 6);
    let shared = gpu
        .capabilities()
        .material_submission
        .supports_shared_indirect_stream();
    assert_eq!(stats.indirect_slot_binds, if shared { 6 } else { 7 * 64 });
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn shared_indirect_stream_and_bucketing_parity() {
    let gpu = shared_gpu(None);
    assert_ne!(gpu.adapter().get_info().backend, wgpu::Backend::Noop);
    validate(gpu);
}
