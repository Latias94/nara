use super::*;
#[cfg(feature = "shader-reflect")]
use crate::common::capture_pixels;
use nara_core::{Affine3A, Vec4};
use nara_render_3d::{
    MotionVectors3d, MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances, RenderLayers,
};
#[cfg(feature = "shader-reflect")]
use nara_render_3d::{MsaaSamples, ShaderMaterial3d};
use nara_render_core::{
    RenderFramePacketError, build_image_render_frame_packet,
    gpu::{RenderInput, WgpuRenderError},
};

const DRAW_DATA_BYTES: usize = 240;
const DRAW_APPEARANCE_BYTES: usize = 32;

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
        assert_eq!(work.motion_upload_bytes, 2 * DRAW_DATA_BYTES);
        assert_eq!(work.appearance_upload_bytes, DRAW_APPEARANCE_BYTES);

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
    assert_pixel(
        &first,
        view,
        record.transform.translation.into(),
        [255, 0, 0],
    );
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
        (1, DRAW_DATA_BYTES, DRAW_APPEARANCE_BYTES)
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
        let stats = pass(&mut probe)
            .gpu_driven_stats(view.target, view.id)
            .expect("view has GPU-driven stats");
        assert_eq!(stats.active_mode, GpuDrivenMode::Indirect);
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
                if step == 5 { DRAW_DATA_BYTES } else { 0 },
                "frame {step}"
            );
        }
        probe.finish(output);
    }
}
