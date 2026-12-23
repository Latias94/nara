#![cfg(feature = "shader-reflect")]

use nara_core::{Color, Quat, Vec2, Vec3, camera::rh::view::look_to_mat4};
use nara_ecs::{Schedule, World};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
    RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewportRect,
    build_image_render_frame_packet,
    gpu::{GpuContext, RenderInput, Renderer, post_process::HdrSettings},
};
use nara_scene::spatial::{Transform, propagate_spatial, register_spatial};

use crate::{
    CameraProjection, DirectionalLight, Gpu3dPass, Mesh3d, PointLight, ShaderMaterial3d, SpotLight,
    geometry,
    gpu::readback::{read_image, wait_for_submission},
};

#[test]
#[ignore = "requires a native WGPU adapter"]
fn clustered_lighting_matches_brute_force_with_128_and_512_local_lights() {
    let mut world = World::new();
    let ground = world
        .spawn(Mesh3d::from_mesh(
            geometry::plane(Vec2::splat(36.0)).unwrap(),
        ))
        .id();
    let tower = world
        .spawn((
            Mesh3d::from_mesh(geometry::cuboid(Vec3::new(2.0, 4.0, 2.0)).unwrap()),
            Transform::from_translation(Vec3::new(2.0, 2.0, -2.0)),
        ))
        .id();
    world.spawn((
        DirectionalLight {
            intensity: 0.15,
            ..Default::default()
        },
        Transform {
            rotation: Quat::from_rotation_x(-1.0),
            ..Default::default()
        },
    ));
    let extent = Extent2d::new(96, 48).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut views = ExtractedViews::default();
    let cameras = [
        (
            CameraProjection::default(),
            Vec3::new(0.0, 9.0, 12.0),
            ViewportRect::new(3, 4, 41, 41).unwrap(),
        ),
        (
            CameraProjection::Orthographic {
                zoom: 1.0,
                height: 13.0,
                near: 0.2,
                far: 42.0,
            },
            Vec3::new(-9.0, 12.0, 5.0),
            ViewportRect::new(50, 7, 42, 38).unwrap(),
        ),
    ];
    for (order, (projection, eye, viewport)) in cameras.into_iter().enumerate() {
        let pose = look_to_mat4(eye, -eye.normalize(), Vec3::Y).inverse();
        views.push(ExtractedView {
            view_layers: nara_render_core::RenderLayerMask::DEFAULT,
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: world.spawn(HdrSettings::linear()).id(),
            target: RenderTarget::Image(image.image()),
            order: order as i32,
            viewport,
            mapping: projection.view_mapping(pose, viewport).unwrap().into(),
            load: if order == 0 {
                ViewLoadOp::Clear(Color::BLACK)
            } else {
                ViewLoadOp::Load
            },
        });
    }
    register_spatial(&mut world);
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_3D,
            Gpu3dPass::default(),
        )
        .unwrap();
    let reference = ShaderMaterial3d::from_wgsl(
        r#"
fn lighting_custom(input: LightingCustomInput) -> vec3f {
    let n = input.world_normal;
    let v = unit(select(-view.forward.xyz, view.eye.xyz - input.world_position, view.eye.w != 0.0), n);
    let f0 = mix(vec3f(0.04), input.base_color, input.metallic);
    var color = vec3f(0.0);
    for (var index = 0u; index < view.counts.x; index += 1u) {
        let light = lights[index];
        let l = toward_light(light, input.world_position);
        let brdf = direct_brdf(input.base_color, f0, input.metallic, input.roughness, n, v, l.xyz);
        color += brdf * (light.radiance * l.w);
    }
    return color;
}
"#,
    )
    .unwrap();
    let render = |renderer: &mut Renderer, world: &World, frame| {
        let packet = build_image_render_frame_packet(generation, frame, &views, image)
            .unwrap()
            .unwrap();
        let input = RenderInput::capture(world, packet);
        renderer.render_to_image(world, &input).unwrap()
    };
    let mut total = 0u32;
    for (frame, count) in [(1, 128), (3, 512)] {
        for index in total..count {
            let x = (index % 24) as f32 * 1.25 - 14.0;
            let z = (index / 24) as f32 * 1.4 - 13.0;
            let height = 0.75 + (index % 7) as f32 * 0.45;
            let transform = Transform {
                translation: Vec3::new(x, height, z),
                rotation: Quat::from_rotation_x(-1.4),
                ..Default::default()
            };
            let color = if index.is_multiple_of(3) {
                Color::rgb(0.2, 0.7, 1.0)
            } else {
                Color::rgb(1.0, 0.65, 0.2)
            };
            if index.is_multiple_of(2) {
                world.spawn((
                    PointLight {
                        color,
                        range: 2.0 + (index % 9) as f32 * 0.3,
                        intensity: 1.2,
                        ..Default::default()
                    },
                    transform,
                ));
            } else {
                world.spawn((
                    SpotLight {
                        color,
                        range: 3.0 + (index % 9) as f32 * 0.35,
                        intensity: 2.0,
                        ..Default::default()
                    },
                    transform,
                ));
            }
        }
        total = count;
        spatial.run(&mut world);
        let (clustered, _) = render(&mut renderer, &world, frame);
        let clustered = read_image(&gpu, &clustered);
        for entity in [ground, tower] {
            world.entity_mut(entity).insert(reference.clone());
        }
        let (reference, _) = render(&mut renderer, &world, frame + 1);
        let reference = read_image(&gpu, &reference);
        for entity in [ground, tower] {
            world.entity_mut(entity).remove::<ShaderMaterial3d>();
        }
        for viewport in cameras.iter().map(|(_, _, viewport)| *viewport) {
            let pixels = (viewport.physical_y..viewport.physical_y + viewport.physical_height)
                .flat_map(|y| {
                    let row = y * extent.width;
                    (viewport.physical_x..viewport.physical_x + viewport.physical_width)
                        .map(move |x| (row + x) as usize)
                });
            let mut illuminated = 0;
            for index in pixels {
                let expected = reference[index];
                let actual = clustered[index];
                illuminated += usize::from(expected[0] > 60);
                assert!(
                    expected.iter().zip(actual).all(|(a, b)| a.abs_diff(b) <= 2),
                    "{count} lights, pixel {index}: clustered {actual:?}, brute force {expected:?}"
                );
            }
            assert!(illuminated > 60, "{count} lights, {illuminated} lit pixels");
        }
    }
    let (output, warmup) = render(&mut renderer, &world, 5);
    drop(output);
    wait_for_submission(&gpu, warmup.submission);
    for frame in 6..=13 {
        let (output, report) = render(&mut renderer, &world, frame);
        drop(output);
        wait_for_submission(&gpu, report.submission);
        assert_eq!(report.work.created_buffer_calls, 0);
        assert_eq!(report.work.created_texture_calls, 0);
    }
    renderer.check_errors().unwrap();
}
