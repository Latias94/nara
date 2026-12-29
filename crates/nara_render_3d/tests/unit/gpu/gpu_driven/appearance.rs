use super::*;
#[cfg(feature = "shader-reflect")]
use crate::ShaderMaterial3d;
use crate::{MotionVectors3d, MultiMesh3dUpdateMetrics};

fn pass(probe: &mut Probe) -> &mut Gpu3dPass {
    probe
        .renderer
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
        .unwrap()
}

#[test]
#[ignore = "requires native Vulkan WGPU"]
fn motion_metrics_accumulate_views_and_reset_before_target_validation() {
    let mut probe = Probe::new();
    for cycle in [false, true] {
        let mut world = World::new();
        let targets = std::array::from_fn::<_, 2, _>(|_| {
            let image = image_target(32, 32);
            let view = spawn_view(&mut world, image);
            world
                .entity_mut(view.camera_entity)
                .insert(MotionVectors3d::default());
            (image, view)
        });
        let host = world
            .spawn((
                MultiMesh3d::from_mesh(
                    geometry::quad(Vec2::ONE).unwrap(),
                    MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default()]).unwrap(),
                ),
                Transform::from_translation(Vec3::NEG_Z * 3.0),
                unlit([255; 3]),
            ))
            .id();
        propagate_scene(&mut world);
        let (image, view) = targets[0];
        let producer = if cycle { image } else { image_target(32, 32) };
        let first = probe.render(&world, targets);
        probe.finish(first);
        world
            .get_mut::<MultiMesh3d>(host)
            .unwrap()
            .instances
            .set_colors(0, &[Vec4::X])
            .unwrap();
        let second = probe.render(&world, targets);
        probe.finish(second);
        let work = pass(&mut probe).multi_mesh_update_metrics();
        assert_eq!(work.motion_upload_bytes, 2 * 224);
        assert_eq!(work.appearance_upload_bytes, 32);

        world.entity_mut(host).insert(
            unlit([255; 3])
                .base_color_texture(nara_asset::TextureRef::render_target(producer.image())),
        );
        let mut views = ExtractedViews::default();
        views.push(view);
        probe.frame += 1;
        let packet = build_image_render_frame_packet(probe.generation, probe.frame, &views, image)
            .unwrap()
            .unwrap();
        let error = probe
            .renderer
            .render_to_image(&world, &RenderInput::capture(&world, packet))
            .err();
        if cycle {
            assert!(matches!(
                error,
                Some(WgpuRenderError::Frame(
                    RenderFramePacketError::TargetCycle { .. }
                ))
            ));
        } else {
            assert!(matches!(
                error,
                Some(WgpuRenderError::Frame(
                    RenderFramePacketError::MissingTarget { .. }
                ))
            ));
        }
        assert_eq!(
            pass(&mut probe).multi_mesh_update_metrics(),
            Default::default()
        );
    }
}

#[test]
#[ignore = "requires native Vulkan WGPU"]
fn multi_mesh_50000_color_updates_skip_geometry_and_motion() {
    const COUNT: usize = 50_000;
    let mut probe = Probe::new();
    assert_eq!(
        probe.gpu.adapter().get_info().backend,
        if cfg!(target_os = "macos") {
            wgpu::Backend::Metal
        } else {
            wgpu::Backend::Vulkan
        }
    );
    let image = image_target(750, 600);
    let readback = ImageReadback::new(&probe.gpu, image.extent());
    let mut world = World::new();
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::CpuDirect));
    let view = spawn_view(&mut world, image);
    world
        .entity_mut(view.camera_entity)
        .insert(MotionVectors3d::default());
    let mut records: Vec<_> = (0..COUNT)
        .map(|i| MultiMesh3dInstance {
            transform: Affine3A::from_translation(Vec3::new(
                (i % 250) as f32 * 0.03 - 3.735,
                2.985 - (i / 250) as f32 * 0.03,
                -3.0,
            )),
            ..Default::default()
        })
        .collect();
    let entity = world
        .spawn((
            MultiMesh3d::from_mesh(
                geometry::quad(Vec2::splat(0.019)).unwrap(),
                MultiMesh3dInstances::new(records.clone()).unwrap(),
            ),
            unlit([255; 3]),
        ))
        .id();
    propagate_scene(&mut world);
    for frame in 0..2 {
        let output = probe.render(&world, [(image, view)]);
        let metrics = pass(&mut probe).multi_mesh_update_metrics();
        if frame == 0 {
            assert_eq!(metrics.geometry_slots, COUNT);
            assert_eq!(metrics.draw_upload_bytes, 11_200_000);
            assert_eq!(metrics.appearance_upload_bytes, 1_600_000);
        } else {
            // Ensure the test exercises a resident previous-pose buffer.
            assert_eq!(metrics.motion_upload_bytes, 11_200_000);
        }
        probe.finish(output);
    }
    let revisions = pass(&mut probe).scene.instances.pose_revisions.clone();
    for (step, color) in [Vec4::X, Vec4::Y, Vec4::Z].into_iter().enumerate() {
        let colors: Vec<_> = (0..COUNT)
            .map(|i| {
                let stripe = (i % 250 / 25 + i / 5000) % 2 == 0;
                (if stripe { color } else { Vec4::ONE - color }).with_w(1.0)
            })
            .collect();
        {
            let mut multi = world.get_mut::<MultiMesh3d>(entity).unwrap();
            if step == 1 {
                for (record, &tint) in records.iter_mut().zip(&colors) {
                    record.color = tint;
                }
                multi.instances.set_range(0, &records).unwrap();
            } else {
                multi.instances.set_colors(0, &colors).unwrap();
            }
        }
        let output = probe.render(&world, [(image, view)]);
        let metrics = pass(&mut probe).multi_mesh_update_metrics();
        eprintln!("color update {step}: {metrics:?}");
        assert_eq!(
            metrics,
            MultiMesh3dUpdateMetrics {
                appearance_only_slots: COUNT,
                appearance_upload_bytes: 1_600_000,
                ..Default::default()
            }
        );
        assert_eq!(pass(&mut probe).scene.instances.pose_revisions, revisions);
        assert_eq!(output.report.work.draw_data_uploaded_bytes, 1_600_000);
        assert_eq!(output.report.work.dirty_draw_slots, COUNT);
        let pixels = probe.pixels(&readback, &output, image);
        for (i, tint) in colors.iter().enumerate() {
            let center = (i / 250 * 3 + 1) * 750 + (i % 250 * 3 + 1);
            assert_eq!(
                pixels[center],
                tint.to_array().map(|c| (c * 255.0) as u8),
                "slot {i}"
            );
        }
        capture_pixels(
            &format!("multi-appearance-{step}"),
            MsaaSamples::Off,
            image.extent(),
            &pixels,
        );
        probe.finish(output);
    }
    let idle = probe.render(&world, [(image, view)]);
    assert_eq!(
        pass(&mut probe).multi_mesh_update_metrics(),
        Default::default()
    );
    if let Some(snapshot) = probe.renderer.residency_snapshot() {
        assert!(snapshot.active_bytes > 0 && snapshot.active_bytes <= snapshot.reserved_bytes);
    }
    probe.finish(idle);
}

#[test]
#[ignore = "requires native Vulkan WGPU"]
#[cfg(feature = "shader-reflect")]
fn multi_mesh_custom_appearance_matches_direct_and_indirect_with_motion_and_msaa() {
    let mut probe = Probe::new();
    let image = image_target(192, 144);
    let readback = ImageReadback::new(&probe.gpu, image.extent());
    let mut world = World::new();
    let view = spawn_view(&mut world, image);
    world
        .entity_mut(view.camera_entity)
        .insert(MotionVectors3d::default());
    let shader = ShaderMaterial3d::from_wgsl(
        r"
        fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
            let delta = vec3f(input.instance_custom.x, input.instance_color.g, 0.0);
            return VertexDisplacement(delta, input.world_normal, input.world_tangent);
        }
        fn surface_override(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {
            let color = vec4f(input.instance_color.rg, input.instance_custom.b, 1.0);
            return SurfaceOverrideOutput(color, input.world_normal, input.metallic,
                input.roughness, input.ao, input.emissive, input.alpha_cutoff);
        }",
    )
    .unwrap();
    let record = MultiMesh3dInstance {
        transform: Affine3A::from_translation(Vec3::new(-2.0, 0.0, -3.0)),
        color: Vec4::X.with_w(1.0),
        ..Default::default()
    };
    let entity = world
        .spawn((
            MultiMesh3d::from_mesh(
                geometry::quad(Vec2::splat(0.8)).unwrap(),
                MultiMesh3dInstances::new(vec![record]).unwrap(),
            )
            .with_displacement_margin(2.0),
            unlit([255; 3]),
            shader,
        ))
        .id();
    propagate_scene(&mut world);
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::CpuDirect));
    let first = probe.render_pixels(&world, image, view, &readback);
    assert_pixel(&first, view, record.transform.translation.into(), RED);
    let moved = MultiMesh3dInstance {
        transform: Affine3A::from_translation(Vec3::new(0.0, 0.0, -3.0)),
        color: Vec4::Y.with_w(1.0),
        custom: Vec4::X + Vec4::Z,
        ..record
    };
    world
        .get_mut::<MultiMesh3d>(entity)
        .unwrap()
        .instances
        .set_range(0, &[moved])
        .unwrap();
    let updated = probe.render_pixels(&world, image, view, &readback);
    let metrics = pass(&mut probe).multi_mesh_update_metrics();
    assert_eq!(
        (
            metrics.geometry_slots,
            metrics.draw_upload_bytes,
            metrics.appearance_upload_bytes
        ),
        (1, 224, 32)
    );
    assert_pixel(&updated, view, Vec3::new(1.0, 1.0, -3.0), [0, 255, 255]);
    assert_pixel(&updated, view, record.transform.translation.into(), [0; 3]);
    world
        .get_mut::<MultiMesh3d>(entity)
        .unwrap()
        .instances
        .set_custom_ranges(&[(0, &[(-Vec4::X).to_array().map(f32::to_bits)])])
        .unwrap();
    for samples in [MsaaSamples::Off, MsaaSamples::X4] {
        world
            .get_mut::<Camera>(view.camera_entity)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .msaa = samples;
        world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::CpuDirect));
        let direct = probe.render_pixels(&world, image, view, &readback);
        if samples == MsaaSamples::Off {
            let metrics = pass(&mut probe).multi_mesh_update_metrics();
            assert_eq!(
                (
                    metrics.geometry_slots,
                    metrics.draw_upload_bytes,
                    metrics.appearance_upload_bytes
                ),
                (0, 0, 32)
            );
        }
        assert_pixel(&direct, view, Vec3::new(-1.0, 1.0, -3.0), GREEN);
        assert_pixel(&direct, view, Vec3::new(1.0, 1.0, -3.0), [0; 3]);
        world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));
        let warm = probe.render(&world, [(image, view)]);
        probe.finish(warm);
        let indirect = probe.render_pixels(&world, image, view, &readback);
        assert_eq!(probe.stats(view).active_mode, GpuDrivenMode::Indirect);
        assert!(
            direct == indirect,
            "direct and indirect pixels differ at {samples:?}"
        );
        capture_pixels("multi-custom", samples, image.extent(), &indirect);
    }
}

#[test]
#[ignore = "requires native Vulkan WGPU"]
fn multi_mesh_motion_replays_interior_edits_across_layered_targets() {
    let mut probe = Probe::new();
    let mut world = World::new();
    let targets = [RenderLayers::DEFAULT, RenderLayers::layer(1)].map(|layers| {
        let image = image_target(48, 48);
        let mut view = spawn_view(&mut world, image);
        view.view_layers = layers.mask();
        world
            .get_mut::<Camera>(view.camera_entity)
            .unwrap()
            .render_layers = layers;
        world
            .entity_mut(view.camera_entity)
            .insert(MotionVectors3d::default());
        (image, view)
    });
    let hosts = [RenderLayers::DEFAULT, RenderLayers::layer(1)].map(|layers| {
        world
            .spawn((
                MultiMesh3d::from_mesh(
                    geometry::quad(Vec2::splat(0.1)).unwrap(),
                    MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default(); 32]).unwrap(),
                ),
                Transform::from_translation(Vec3::NEG_Z * 3.),
                unlit([255; 3]),
                layers,
            ))
            .id()
    });
    propagate_scene(&mut world);
    for step in 0..8 {
        if step == 4 {
            world
                .get_mut::<MultiMesh3d>(hosts[1])
                .unwrap()
                .instances
                .set_range(
                    13,
                    &[MultiMesh3dInstance {
                        transform: Affine3A::from_translation(Vec3::X * 0.25),
                        ..Default::default()
                    }],
                )
                .unwrap();
        }
        let output = probe.render(&world, targets);
        let metrics = pass(&mut probe).multi_mesh_update_metrics();
        if step >= 2 {
            assert_eq!(
                metrics.motion_upload_bytes,
                if step == 5 { 224 } else { 0 },
                "frame {step}"
            );
        }
        probe.finish(output);
    }
}
