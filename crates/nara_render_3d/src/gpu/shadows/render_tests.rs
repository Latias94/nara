use std::{f32::consts::FRAC_1_SQRT_2, sync::Arc};

use nara_asset::model::{
    Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes, ShadingModel3d,
};
use nara_core::{Color, Vec3, camera::rh::view::look_to_mat4};
use nara_ecs::{Schedule, World};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
    RenderImagePacket, RenderTarget, RenderViewId, ViewDimension, ViewLoadOp, ViewportRect,
    build_image_render_frame_packet,
    gpu::{GpuContext, RenderInput, Renderer, post_process::HdrSettings},
};
use nara_scene::spatial::{Transform3d, propagate_spatial_3d, register_spatial_3d};

use crate::{
    DirectionalLight, Gpu3dPass, Mesh3d, PointLight, Projection3d, SpotLight, StandardMaterial,
    geometry, gpu::readback::read_image,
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
    world.spawn(Mesh3d(Arc::new(
        MeshAsset::new(
            positions.to_vec(),
            vec![0, 1, 2, 0, 2, 3],
            MeshAttributes {
                normals: Some(vec![normal; 4]),
                ..Default::default()
            },
        )
        .unwrap(),
    )));
    let blocker_mesh = Mesh3d(geometry::cuboid(Vec3::new(0.8, 0.8, 0.2)).unwrap());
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
        world.despawn(blocker);
        let mut umbra = 0;
        let mut transition = 0;
        for index in interior.clone() {
            let reference = lit[index];
            if reference[0].abs_diff(reference[2]) > 1 {
                continue;
            }
            let actual = u16::from(shadowed[index][0]);
            let reference = u16::from(reference[0]);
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
    }
    renderer.check_errors().unwrap();
}
