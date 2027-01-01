use nara_scene::{
    FloatingOrigin3d, FloatingOriginSettings3d,
    spatial::{ChildOf, OriginExempt},
};

use super::*;

#[test]
#[ignore = "requires native Vulkan"]
fn exempt_camera_preserves_geometry_history_across_small_and_large_rebases() {
    let mut fixture = Fixture::new();
    fixture.observations.borrow_mut().write_history = true;
    let eye = Vec3::new(0.5, -0.25, 0.0);
    let camera = fixture.camera(MsaaSamples::Off, ORTHO, Transform::from_translation(eye));
    let world = fixture.world();
    world
        .resource_mut::<FloatingOriginSettings3d>()
        .rebase_threshold = 4.0;
    let domain = world.spawn((OriginExempt, Transform::IDENTITY)).id();
    world.entity_mut(camera).insert(ChildOf(domain));
    let anchor = world.spawn((FloatingOrigin3d, Transform::IDENTITY)).id();
    let cube = geometry::cuboid(Vec3::splat(0.75)).unwrap();
    let center = eye + Vec3::NEG_Z * 5.0;
    let stationary = spawn_mesh(world, Arc::clone(&cube), center);
    world.entity_mut(stationary).insert(OriginExempt);

    let mut harness = fixture.start();
    harness.frame();
    let baseline = harness.observe(camera);
    let mapping = baseline.view.mapping_3d().unwrap();
    let mut offset = 0.0;
    for (shift, x, capture) in [
        (8.0, 1.25, "exempt-camera-small-rebase"),
        (256.0, -1.25, "exempt-camera-large-rebase"),
    ] {
        let added = center + Vec3::X * x;
        harness.change(|world| {
            world.get_mut::<Transform>(anchor).unwrap().translation.x = shift;
            let mesh = spawn_mesh(world, Arc::clone(&cube), added);
            world.entity_mut(mesh).insert(OriginExempt);
        });
        harness.frame();
        offset += f64::from(shift);
        let current = harness.observe(camera);
        let temporal = current.metadata.temporal;
        assert_eq!(temporal.world_origin_offset, [offset, 0.0, 0.0]);
        assert_eq!(temporal.prev_origin, eye);
        assert_eq!(temporal.prev_world_to_clip, mapping.world_to_clip_matrix());
        assert!(!temporal.reset_geometry);
        assert!(!temporal.reset_lighting);
        assert_eq!(harness.observations.borrow().history_valid, Some(true));

        // A newly visible mesh has no submitted pose and uses camera-only motion.
        let pixels = harness.readback();
        for point in [center, added] {
            let screen = current.view.world_to_viewport_3d(point).unwrap();
            let (velocity, depth) = pixels.at(screen.x as u32, screen.y as u32);
            assert!(depth > 0.0, "no opaque coverage at {screen:?}");
            assert_eq!(velocity, Vec2::ZERO);
        }
        pixels.capture(capture, MsaaSamples::Off);
    }
}

#[test]
#[ignore = "requires native Vulkan"]
fn rejected_domain_change_keeps_the_last_submitted_camera_and_texture_history() {
    let mut fixture = Fixture::new();
    fixture.observations.borrow_mut().write_history = true;
    let camera = fixture.camera(MsaaSamples::Off, ORTHO, Transform::IDENTITY);
    let world = fixture.world();
    world.entity_mut(camera).insert(OriginExempt);
    let anchor = world.spawn((FloatingOrigin3d, Transform::IDENTITY)).id();
    let mut harness = fixture.start();
    harness.frame();
    let baseline = harness.observe(camera);

    let shift = Vec3::X * 4096.0;
    harness.change(|world| {
        world.entity_mut(camera).remove::<OriginExempt>();
        world.get_mut::<Transform>(camera).unwrap().translation = shift;
        world.get_mut::<Transform>(anchor).unwrap().translation = shift;
    });
    harness.observations.borrow_mut().reject_frame = true;
    assert!(matches!(
        harness.runner.step(STEP),
        Err(OffscreenRunnerError::Gpu(WgpuRenderError::InvalidTarget(
            "motion test rejected frame"
        )))
    ));
    let rejected = harness.observe(camera).metadata.temporal;
    assert!(rejected.reset_geometry);
    assert_eq!(rejected.world_origin_offset, shift.as_dvec3().to_array());

    harness.change(|world| {
        world.entity_mut(camera).insert(OriginExempt);
    });
    harness.frame();
    let retry = harness.observe(camera).metadata.temporal;
    assert!(!retry.reset_geometry);
    assert_eq!(
        retry.frame_index,
        baseline.metadata.temporal.frame_index + 1
    );
    assert_eq!(retry.target_sequence, rejected.target_sequence);
    assert_eq!(retry.world_origin_offset, rejected.world_origin_offset);
    assert_eq!(retry.prev_origin, Vec3::ZERO);
    assert_eq!(
        retry.prev_world_to_clip,
        baseline.view.mapping_3d().unwrap().world_to_clip_matrix()
    );
    assert_eq!(harness.observations.borrow().history_valid, Some(true));

    harness.change(|world| {
        world.entity_mut(camera).remove::<OriginExempt>();
    });
    harness.frame();
    let committed = harness.observe(camera).metadata.temporal;
    assert!(committed.reset_geometry);
    assert!(committed.reset_lighting);
    assert_eq!(committed.world_origin_offset, retry.world_origin_offset);
    assert_eq!(harness.observations.borrow().history_valid, Some(false));
    harness.frame();
    assert!(!harness.observe(camera).metadata.temporal.reset_geometry);
    assert_eq!(harness.observations.borrow().history_valid, Some(true));
}
