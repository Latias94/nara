use std::time::Duration;

use bevy_ecs::prelude::Messages;
use nara_app::App;
use nara_core::Vec3;
use nara_scene::{
    FloatingOrigin3d, FloatingOriginSettings3d, WorldOriginOffset3d, WorldOriginRebaseEvent,
    spatial::{ChildOf, GlobalTransform3d, Spatial3dPlugin, Transform3d},
};

#[test]
fn repeated_rebases_propagate_roots_and_keep_absolute_child_positions() {
    let mut app = App::new();
    app.add_plugin(Spatial3dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(FloatingOriginSettings3d {
        grid_snap: 100.0,
        axis_mask: [true, false, true],
        ..Default::default()
    });
    let anchor = world.spawn(FloatingOrigin3d).id();
    let root = world.spawn(Transform3d::from_xyz(50_016.0, 2.0, -8.0)).id();
    let intermediate = world.spawn(ChildOf(root)).id();
    let child = world
        .spawn((ChildOf(intermediate), Transform3d::from_xyz(1.0, 4.0, 2.0)))
        .id();
    let orphan_root = world.spawn_empty().id();
    let branch = world
        .spawn((
            ChildOf(orphan_root),
            Transform3d::from_xyz(50_001.0, 0.0, 0.0),
        ))
        .id();
    let mut events = app
        .world()
        .resource::<Messages<WorldOriginRebaseEvent>>()
        .get_cursor();

    for (index, delta) in [10_000.0, 15_000.0, 25_000.0].into_iter().enumerate() {
        app.world_mut()
            .unwrap()
            .get_mut::<Transform3d>(anchor)
            .unwrap()
            .translation = Vec3::new(delta + 4.0, 2800.0, 0.0);
        if index % 2 == 0 {
            app.update_with_delta(Duration::ZERO).unwrap();
        } else {
            app.step_fixed(Duration::from_millis(16)).unwrap();
        }
        let world = app.world();
        let origin = *world.resource::<WorldOriginOffset3d>();
        assert_eq!(origin.generation, index as u64 + 1);
        assert_eq!(origin.last_delta, Vec3::X * delta);
        assert_eq!(
            world
                .get::<GlobalTransform3d>(anchor)
                .unwrap()
                .translation(),
            Vec3::new(4.0, 2800.0, 0.0)
        );
        assert_eq!(
            world.get::<Transform3d>(child).unwrap().translation,
            Vec3::new(1.0, 4.0, 2.0)
        );
        let child_local = world.get::<GlobalTransform3d>(child).unwrap().translation();
        assert_eq!(
            origin.local_to_world_f64(child_local),
            [50_017.0, 6.0, -6.0]
        );
        assert_eq!(
            origin.world_f64_to_local([50_017.0, 6.0, -6.0]),
            child_local
        );
        let branch_local = world
            .get::<GlobalTransform3d>(branch)
            .unwrap()
            .translation();
        assert_eq!(
            origin.local_to_world_f64(branch_local),
            [50_001.0, 0.0, 0.0]
        );
        assert_eq!(
            events
                .read(world.resource::<Messages<WorldOriginRebaseEvent>>())
                .copied()
                .collect::<Vec<_>>(),
            [WorldOriginRebaseEvent {
                delta: Vec3::X * delta,
                accumulated_offset: origin.accumulated_offset,
                generation: origin.generation,
            }]
        );
    }
    assert_eq!(
        app.world()
            .resource::<WorldOriginOffset3d>()
            .accumulated_offset,
        [50_000.0, 0.0, 0.0]
    );
}
