use super::*;

use nara_render_core::ViewMapping2d;
use nara_scene::spatial::InheritedVisibility;

#[test]
#[ignore = "requires a native WGPU adapter"]
fn switching_worlds_rebuilds_the_resident_draw_buffer() {
    let gpu = request_gpu();
    let image = image_target(32, 32).with_post_process_mode(PostProcessMode::Disabled);
    let readback = ImageReadback::new(&gpu, image.extent());
    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    let make_world = |x, color| {
        let mut world = scene_world();
        let mesh = spawn_quad(
            &mut world,
            Vec2::splat(0.2),
            Vec3::new(x, 0.0, -3.0),
            unlit(color, MaterialAlphaMode::Opaque),
        );
        let camera = world.spawn(Camera3d::default()).id();
        propagate_scene(&mut world);
        let packet = single_target(image, [full_view(image, camera, Mat4::IDENTITY)]);
        let input = RenderInput::capture(&world, packet);
        (world, input, mesh)
    };
    let (left, left_input, left_entity) = make_world(-0.5, Color::rgb(1.0, 0.0, 0.0));
    let (right, right_input, right_entity) = make_world(0.5, Color::rgb(0.0, 1.0, 0.0));
    assert_eq!(left_entity, right_entity);

    for (world, input, expected) in [
        (&left, &left_input, [[255, 0, 0, 255], [0, 0, 0, 255]]),
        (&right, &right_input, [[0, 0, 0, 255], [0, 255, 0, 255]]),
        (&left, &left_input, [[255, 0, 0, 255], [0, 0, 0, 255]]),
    ] {
        let (output, report) = renderer.render_to_image(world, input).unwrap();
        assert_eq!(report.work.dirty_draw_slots, 1);
        assert_eq!(report.work.draw_data_uploaded_bytes, 160);
        let pixels = readback.read(&gpu, &output);
        assert_eq!(
            [8, 24].map(|x| raster_pixel(&pixels, image.extent(), x, 16)),
            expected
        );
    }
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn inactive_or_empty_3d_releases_instance_residency() {
    let gpu = request_gpu();
    let image = image_target(32, 32).with_post_process_mode(PostProcessMode::Disabled);
    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    let mut world = scene_world();
    let mesh = quad(Vec2::splat(0.25));
    let mesh_lifetime = Arc::downgrade(&mesh.0);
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
            .view_pass_mut::<Gpu3dPass>(ViewDimension::ThreeD)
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

#[test]
#[ignore = "requires a native WGPU adapter"]
fn retained_draws_render_and_update_at_sixty_thousand_instances() {
    const COLUMNS: u32 = 256;
    const ROWS: u32 = 240;
    const CELL: u32 = 4;
    let gpu = request_gpu();
    let image =
        image_target(COLUMNS * CELL, ROWS * CELL).with_post_process_mode(PostProcessMode::Disabled);
    let extent = image.extent();
    let readback = ImageReadback::new(&gpu, extent);
    let mut world = scene_world();
    let step = 2.0 / ROWS as f32;
    let mesh = quad(Vec2::splat(step * 0.32));
    let colors = [
        Color::rgb(0.10, 0.65, 0.90),
        Color::rgb(0.95, 0.35, 0.08),
        Color::rgb(0.12, 0.80, 0.38),
        Color::rgb(0.68, 0.24, 0.85),
    ]
    .map(|color| unlit(color, MaterialAlphaMode::Opaque));
    let mut edits = Vec::new();
    for row in 0..ROWS {
        for column in 0..COLUMNS {
            let color = ((row / 12 + column / 16) as usize) % colors.len();
            let translation = Vec3::new(
                (column as f32 + 0.5 - COLUMNS as f32 * 0.5) * step,
                (ROWS as f32 * 0.5 - row as f32 - 0.5) * step,
                -3.0,
            );
            let entity = world
                .spawn((
                    mesh.clone(),
                    colors[color].clone(),
                    Transform3d::from_translation(translation),
                ))
                .id();
            if row % 24 == 12 && column == 15 + row {
                edits.push((entity, column * CELL, row * CELL + 2));
            }
        }
    }
    assert_eq!(edits.len(), 10);
    let camera = world.spawn(Camera3d::default()).id();
    propagate_scene(&mut world);
    let input = RenderInput::capture(
        &world,
        single_target(image, [full_view(image, camera, Mat4::IDENTITY)]),
    );
    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    let (output, report) = renderer.render_to_image(&world, &input).unwrap();
    assert_eq!(
        report.world_instances(input.packet().target()),
        (COLUMNS * ROWS) as usize
    );
    assert_eq!(
        report.work.draw_data_uploaded_bytes,
        u64::from(COLUMNS * ROWS) * 160
    );
    assert_eq!(report.work.dirty_draw_slots, (COLUMNS * ROWS) as usize);
    let baseline = readback.read(&gpu, &output);
    drop(output);
    for row in 0..ROWS {
        for column in 0..COLUMNS {
            let pixel = raster_pixel(&baseline, extent, column * CELL + 2, row * CELL + 2);
            assert!(pixel[..3].iter().any(|&channel| channel > 32));
            assert_eq!(pixel[3], 255);
        }
    }
    for _ in 0..8 {
        let (output, report) = renderer.render_to_image(&world, &input).unwrap();
        assert_allocation_free(&report);
        assert_eq!(report.work.created_geometry_bind_group_calls, 0);
        assert_eq!(report.work.draw_data_uploaded_bytes, 0);
        assert_eq!(report.work.dirty_draw_slots, 0);
        drop(output);
        wait_for_submission(&gpu, report.submission);
    }
    for &(entity, ..) in &edits {
        world.get_mut::<Transform3d>(entity).unwrap().translation.x += step / CELL as f32;
    }
    propagate_scene(&mut world);
    let (output, report) = renderer.render_to_image(&world, &input).unwrap();
    assert_allocation_free(&report);
    assert_eq!(report.work.created_geometry_bind_group_calls, 0);
    assert_eq!(report.work.dirty_draw_slots, 10);
    assert!((1600..64 * 1024).contains(&report.work.draw_data_uploaded_bytes));
    println!(
        "61440 draws, 8 steady frames: 0 new buffers, 0 new textures, 0 new geometry bind groups, 0 DrawData bytes. Partial frame: {} dirty slots, {} DrawData bytes.",
        report.work.dirty_draw_slots, report.work.draw_data_uploaded_bytes
    );
    let pixels = readback.read(&gpu, &output);
    for (_, x, y) in edits {
        let old = raster_pixel(&baseline, extent, x + 1, y);
        assert_ne!(old, [0, 0, 0, 255]);
        assert_eq!(raster_pixel(&baseline, extent, x + 3, y), [0, 0, 0, 255]);
        assert_eq!(raster_pixel(&pixels, extent, x + 1, y), [0, 0, 0, 255]);
        assert_eq!(raster_pixel(&pixels, extent, x + 3, y), old);
    }
    renderer.check_errors().unwrap();
    if let Some(directory) = std::env::var_os("NARA_WRITE_SCALE_ARTIFACT") {
        let backend = gpu.adapter().get_info().backend;
        let file = format!("{}-60k-scale.rgba", backend.to_str());
        std::fs::write(
            std::path::PathBuf::from(directory).join(file),
            bytemuck::cast_slice(&pixels),
        )
        .unwrap();
    }
}
