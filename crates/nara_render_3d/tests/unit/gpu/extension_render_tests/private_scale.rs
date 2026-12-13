use super::*;

use nara_render_core::ViewMapping2d;
use nara_scene::spatial::InheritedVisibility;

#[test]
#[ignore = "requires a native WGPU adapter"]
fn inactive_or_empty_3d_releases_instance_residency() {
    let gpu = request_gpu();
    let image = image_target(32, 32).with_post_process_mode(PostProcessMode::Disabled);
    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    let mut world = scene_world();
    let mesh = quad(Vec2::splat(0.25));
    let mesh_lifetime = Arc::downgrade(mesh.0.inline_asset().unwrap());
    let transform = Transform3d::from_translation(Vec3::NEG_Z * 3.0);
    let draws: Vec<_> = world
        .spawn_batch((0..128).map(|_| (mesh.clone(), transform)))
        .collect();
    drop(mesh);
    let camera = world.spawn(Camera3d::default()).id();
    propagate_scene(&mut world);
    let view = full_view(image, camera, Mat4::IDENTITY);
    let three_d = RenderInput::capture(&world, single_target(image, [view]));
    let two_d = single_target(
        image,
        [ExtractedView {
            mapping: ViewMapping2d::orthographic(nara_core::Mat3::IDENTITY, 2.0, view.viewport)
                .unwrap()
                .into(),
            ..view
        }],
    );
    let render = |renderer: &mut Renderer, world: &World, input: &RenderInput| {
        let (output, report) = renderer.render_to_image(world, input).unwrap();
        drop(output);
        wait_for_submission(&gpu, report.submission);
        report.work
    };
    let assert_released = |renderer: &mut Renderer| {
        let pass = renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
            .unwrap();
        assert_eq!(pass.scene.instances.data.capacity(), 0);
        assert_eq!(pass.gpu.as_ref().unwrap().instances.resident_size(), 0);
    };

    let first = render(&mut renderer, &world, &three_d);
    assert_eq!(first.dirty_draw_slots, 128);
    let steady = render(&mut renderer, &world, &three_d);
    assert_eq!(steady.created_geometry_bind_group_calls, 0);
    world
        .entity_mut(draws[0])
        .insert(InheritedVisibility::HIDDEN);
    let smaller = render(&mut renderer, &world, &three_d);
    assert_eq!(smaller.created_buffer_calls, 0);
    assert_eq!(smaller.created_geometry_bind_group_calls, 1);
    assert_eq!(smaller.draw_data_uploaded_bytes, 0);
    world
        .entity_mut(draws[0])
        .insert(InheritedVisibility::VISIBLE);

    render(
        &mut renderer,
        &world,
        &RenderInput::capture(&world, two_d.clone()),
    );
    assert_released(&mut renderer);
    assert_eq!(
        render(&mut renderer, &world, &three_d).dirty_draw_slots,
        128
    );

    let mut other = scene_world();
    assert_eq!(other.spawn_empty().id().index_u32(), draws[0].index_u32());
    let other_input = RenderInput::capture(&other, two_d);
    render(&mut renderer, &other, &other_input);
    assert_released(&mut renderer);
    assert_eq!(
        render(&mut renderer, &world, &three_d).dirty_draw_slots,
        128
    );

    for draw in draws {
        world.despawn(draw);
    }
    assert_eq!(
        render(&mut renderer, &world, &three_d).draw_data_uploaded_bytes,
        0
    );
    assert_released(&mut renderer);
    assert!(mesh_lifetime.upgrade().is_none());
    renderer.check_errors().unwrap();
}
