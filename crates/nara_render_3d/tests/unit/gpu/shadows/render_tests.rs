use std::{f32::consts::FRAC_1_SQRT_2, sync::Arc};

use nara_asset::model::{
    Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes, ShadingModel3d,
};
use nara_core::{Affine3A, Color, Mat4, Vec2, Vec3, camera::rh::view::look_to_mat4};
use nara_ecs::{Schedule, World};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
    RenderImagePacket, RenderTarget, RenderViewId, ViewDimension, ViewLoadOp, ViewportRect,
    build_image_render_frame_packet,
    gpu::{GpuContext, RenderInput, Renderer, post_process::HdrSettings},
};
use nara_render_data::RenderLayers;
use nara_scene::spatial::{Transform3d, propagate_spatial_3d, register_spatial_3d};

use crate::{
    DirectionalLight, Gpu3dPass, Mesh3d, MsaaSamples, MultiMesh3d, MultiMesh3dInstance,
    MultiMesh3dInstances, NotShadowCaster, NotShadowReceiver, PointLight, Projection3d,
    ShadowConfig3d, SpotLight, StandardMaterial, geometry,
    gpu::readback::{capture_pixels, read_image},
};

#[test]
#[ignore = "requires a native WGPU adapter"]
fn diagonal_shadow_receiver_stays_lit_with_a_graded_caster_edge() {
    #[derive(Clone, Copy, Debug)]
    enum LightKind {
        Directional,
        Point,
        Spot,
    }

    const SIDE: u32 = 256;
    let mut world = World::new();
    world.insert_resource(HdrSettings::default());
    let positions = [(-3.0, -3.0), (3.0, -3.0), (3.0, 3.0), (-3.0, 3.0)]
        .map(|(x, y)| Vec3::new(x, y, FRAC_1_SQRT_2 * (x + y)));
    let normal = Vec3::new(-0.5, -0.5, FRAC_1_SQRT_2);
    let receiver = world
        .spawn(Mesh3d(Arc::new(
            MeshAsset::new(
                positions.to_vec(),
                vec![0, 1, 2, 0, 2, 3],
                MeshAttributes {
                    normals: Some(vec![normal; 4]),
                    ..Default::default()
                },
            )
            .unwrap(),
        )))
        .id();
    let blocker_mesh = Mesh3d(geometry::cuboid(Vec3::new(0.8, 0.8, 0.2)).unwrap());
    let handle = nara_asset::allocate_anonymous_handle().unwrap();
    world
        .get_resource_or_init::<nara_asset::Assets<MeshAsset>>()
        .insert(handle, (*blocker_mesh.0).clone());
    let blocker_material = StandardMaterial(Arc::new(
        Material3dAsset::new(Material3dDescriptor {
            shading_model: ShadingModel3d::Unlit,
            base_color: Color::rgb(0.0, 0.0, 1.0),
            ..Default::default()
        })
        .unwrap(),
    ));
    let extent = Extent2d::new(SIDE, SIDE).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    // Look obliquely across the light so the raised blocker leaves its shadow visible.
    let eye = Vec3::new(-4.0, -0.35, 8.5);
    let pose = look_to_mat4(eye, -eye.normalize(), Vec3::Y).inverse();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: world.spawn_empty().id(),
        target: RenderTarget::Image(image.image()),
        order: 0,
        viewport,
        mapping: Projection3d::Orthographic {
            viewport_height: 3.2,
            near: 0.1,
            far: 18.0,
        }
        .view_mapping(pose, viewport)
        .unwrap()
        .into(),
        load: ViewLoadOp::Clear(Color::BLACK),
    });
    register_spatial_3d(&mut world);
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial_3d);
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(ViewDimension::ThreeD, Gpu3dPass::default())
        .unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut frame = 0;
    let mut render = |world: &mut World, kind, shadows_enabled| {
        let light_pose = Transform3d::from_translation(Vec3::Z * 6.0);
        let light = match kind {
            LightKind::Directional => world.spawn(DirectionalLight {
                intensity: 1.2,
                shadows_enabled,
                ..Default::default()
            }),
            LightKind::Point => world.spawn((
                PointLight {
                    intensity: 56.0,
                    range: 20.0,
                    shadows_enabled,
                    ..Default::default()
                },
                light_pose,
            )),
            LightKind::Spot => world.spawn((
                SpotLight {
                    intensity: 56.0,
                    range: 20.0,
                    inner_angle: 60.0_f32.to_radians(),
                    outer_angle: 82.0_f32.to_radians(),
                    shadows_enabled,
                    ..Default::default()
                },
                light_pose,
            )),
        }
        .id();
        spatial.run(world);
        frame += 1;
        let packet = build_image_render_frame_packet(generation, frame, &views, image)
            .unwrap()
            .unwrap();
        let input = RenderInput::capture(world, packet);
        let (output, _) = renderer.render_to_image(world, &input).unwrap();
        world.despawn(light);
        read_image(&gpu, &output)
    };

    let interior =
        (16..SIDE - 16).flat_map(|y| (16..SIDE - 16).map(move |x| (y * SIDE + x) as usize));
    for kind in [LightKind::Directional, LightKind::Point, LightKind::Spot] {
        let lit = render(&mut world, kind, false);
        let shadowed = render(&mut world, kind, true);
        let mut maximum_delta = 0;
        for index in interior.clone() {
            assert!(
                lit[index][0] >= 48,
                "{kind:?}: no lit receiver at pixel {index}"
            );
            maximum_delta = maximum_delta.max(lit[index][0].abs_diff(shadowed[index][0]));
        }
        assert!(
            maximum_delta <= 2,
            "{kind:?}: unoccluded receiver changed by {maximum_delta} levels"
        );

        let blocker = world
            .spawn((
                blocker_mesh.clone(),
                blocker_material.clone(),
                Transform3d::from_translation(Vec3::Z * 1.75),
            ))
            .id();
        let lit = render(&mut world, kind, false);
        let shadowed = render(&mut world, kind, true);
        world.entity_mut(receiver).insert(NotShadowReceiver);
        let ignores_shadows = render(&mut world, kind, true);
        world.entity_mut(receiver).remove::<NotShadowReceiver>();
        world.entity_mut(blocker).insert(NotShadowCaster);
        let casts_no_shadow = render(&mut world, kind, true);
        world.entity_mut(blocker).remove::<NotShadowCaster>();
        world.entity_mut(blocker).insert(RenderLayers::layer(3));
        let other_layer = render(&mut world, kind, true);
        world.despawn(blocker);
        let instances = MultiMesh3dInstances::new(vec![MultiMesh3dInstance {
            transform: Affine3A::from_translation(Vec3::Z * 1.75),
            ..Default::default()
        }])
        .unwrap();
        let multi = world
            .spawn((
                MultiMesh3d::new(handle, instances),
                blocker_material.clone(),
            ))
            .id();
        let multi_shadowed = render(&mut world, kind, true);
        world.get_mut::<MultiMesh3d>(multi).unwrap().cast_shadows = false;
        let multi_unshadowed = render(&mut world, kind, true);
        world.despawn(multi);
        let mut umbra = 0;
        let mut transition = 0;
        for index in interior.clone() {
            let reference = lit[index];
            if reference[0].abs_diff(reference[2]) > 1 {
                continue;
            }
            let actual = u16::from(shadowed[index][0]);
            assert!(
                multi_shadowed[index][0].abs_diff(shadowed[index][0]) <= 2,
                "{kind:?} multi mesh caster at {index}"
            );
            let reference = u16::from(reference[0]);
            for unshadowed in [
                &ignores_shadows,
                &casts_no_shadow,
                &other_layer,
                &multi_unshadowed,
            ] {
                assert!(
                    u16::from(unshadowed[index][0]).abs_diff(reference) <= 2,
                    "{kind:?}: excluded caster or receiver still attenuated pixel {index}"
                );
            }
            if 3 * actual <= reference {
                umbra += 1;
            } else if actual + 8 <= reference {
                transition += 1;
            }
        }
        assert!(
            umbra >= 16 && transition >= 8,
            "{kind:?}: {umbra} umbra and {transition} graded pixels"
        );
        if matches!(kind, LightKind::Directional) {
            capture_pixels("cascaded-shadow", MsaaSamples::Off, extent, &shadowed);
            capture_pixels(
                "shadow-receiver-excluded",
                MsaaSamples::Off,
                extent,
                &ignores_shadows,
            );
        }
    }
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn camera_layers_isolate_geometry_and_lights_with_overflowing_shadow_atlases() {
    let mut world = World::new();
    let config = ShadowConfig3d {
        cascade_resolution: 64,
        local_shadow_resolution: 32,
        ..Default::default()
    };
    world.insert_resource(HdrSettings::default());
    world.insert_resource(config);
    let extent = Extent2d::new(128, 64).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let mut views = ExtractedViews::default();
    let mesh = geometry::quad(Vec2::new(0.6, 1.4)).unwrap();
    for (side, layers, x, color) in [
        (0, RenderLayers::DEFAULT, -0.5, Color::rgb(1.0, 0.0, 0.0)),
        (1, RenderLayers::layer(4), 0.5, Color::rgb(0.0, 1.0, 0.0)),
    ] {
        let camera = world.spawn(crate::Camera3d::default()).id();
        let receiver = world
            .spawn((
                Mesh3d(Arc::clone(&mesh)),
                Transform3d::from_translation(Vec3::X * x),
            ))
            .id();
        let sun = world
            .spawn(DirectionalLight {
                color,
                intensity: 0.2,
                shadows_enabled: true,
            })
            .id();
        if side != 0 {
            for entity in [camera, receiver, sun] {
                world.entity_mut(entity).insert(layers);
            }
        }
        for _ in 0..if side == 0 { 70 } else { 1 } {
            world.spawn((
                SpotLight {
                    color,
                    intensity: if side == 0 { 0.04 } else { 2.8 },
                    shadows_enabled: true,
                    ..Default::default()
                },
                Transform3d::from_translation(Vec3::new(x, 0.0, 1.0)),
                layers,
            ));
        }
        let viewport = ViewportRect::new(side * 64, 0, 64, 64).unwrap();
        let mapping = Projection3d::Orthographic {
            viewport_height: 2.0,
            near: 0.1,
            far: 10.0,
        }
        .view_mapping(Mat4::from_translation(Vec3::Z * 3.0), viewport)
        .unwrap();
        views.push(ExtractedView {
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: camera,
            target: RenderTarget::Image(image.image()),
            viewport,
            mapping: mapping.into(),
            order: side as i32,
            load: if side == 0 {
                ViewLoadOp::Clear(Color::BLACK)
            } else {
                ViewLoadOp::Load
            },
        });
    }
    register_spatial_3d(&mut world);
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial_3d);
    spatial.run(&mut world);
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(ViewDimension::ThreeD, Gpu3dPass::default())
        .unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut render = |world: &World, frame| {
        let packet = build_image_render_frame_packet(generation, frame, &views, image)
            .unwrap()
            .unwrap();
        let input = RenderInput::capture(world, packet);
        let (output, report) = renderer.render_to_image(world, &input).unwrap();
        assert_eq!(report.world_instances(input.packet().target()), 2);
        read_image(&gpu, &output)
    };
    let shadowed = render(&world, 1);
    world.insert_resource(ShadowConfig3d {
        local_shadow_budget: 0,
        ..config
    });
    let unshadowed = render(&world, 2);
    let pixel = |x: usize| 32 * 128 + x;
    let red = shadowed[pixel(16)];
    let green = shadowed[pixel(112)];
    assert!(red[0] > 100 && red[1..3] == [0, 0], "{red:?}");
    assert!(
        green[1] > 100 && green[0] == 0 && green[2] == 0,
        "{green:?}"
    );
    assert_eq!(shadowed[pixel(48)], [0, 0, 0, 255]);
    assert_eq!(shadowed[pixel(80)], [0, 0, 0, 255]);
    for (x, channel) in [(16, 0), (112, 1)] {
        assert!(shadowed[pixel(x)][channel].abs_diff(unshadowed[pixel(x)][channel]) <= 2);
    }
    renderer.check_errors().unwrap();

    capture_pixels("camera-layers", MsaaSamples::Off, extent, &shadowed);
}
