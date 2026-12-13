use nara_physics::PhysicsDimension;

use std::time::Duration;

use nara_app::{App, PluginCategory};
use nara_core::Vec2;
use nara_ecs::{Messages, bevy_ecs::message::MessageCursor};
use nara_physics2d::{
    Collider2d, OneWayCollider2d, Physics2dPlugin, PhysicsArea2d, PhysicsAreaEvent, PhysicsWorld2d,
    RigidBody2d, TileCollision2d, TilemapColliderGrid2d, TilemapColliders2d, Velocity2d,
};
use nara_scene::spatial::Transform2d;

#[test]
fn a_physics_area_and_one_way_tilemap_replay_bit_for_bit_headlessly() {
    assert_eq!(jump_through_tilemap(), jump_through_tilemap());
}

fn jump_through_tilemap() -> Vec<[u32; 3]> {
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin).unwrap();
    assert!(
        app.installed_plugins()
            .all(|plugin| plugin.category != PluginCategory::Render)
    );

    let world = app.world_mut().unwrap();
    world
        .resource_mut::<PhysicsWorld2d>()
        .set_gravity(Vec2::ZERO)
        .unwrap();
    let map = world
        .spawn(TilemapColliderGrid2d::new(
            Vec2::ONE,
            [
                (0, 0, TileCollision2d::ONE_WAY),
                (1, 0, TileCollision2d::ONE_WAY),
            ],
        ))
        .id();
    let area = world
        .spawn((
            PhysicsArea2d {
                gravity: Some(Vec2::NEG_Y * 10.0),
                ..Default::default()
            },
            Collider2d::Box {
                half_extents: Vec2::splat(4.0),
            },
        ))
        .id();
    let radius = 0.2;
    let body = world
        .spawn((
            Transform2d::from_xy(0.5, -0.6),
            RigidBody2d::Dynamic,
            Collider2d::Circle { radius },
            Velocity2d {
                linear: Vec2::Y * 7.5,
                angular: 0.0,
            },
        ))
        .id();

    let mut cursor = MessageCursor::<PhysicsAreaEvent>::default();
    let mut area_events = Vec::new();
    let mut trace = Vec::new();
    let mut apex = f32::NEG_INFINITY;
    for _ in 0..200 {
        app.step_fixed(Duration::from_millis(10)).unwrap();
        let world = app.world();
        area_events.extend(
            cursor
                .read(world.resource::<Messages<PhysicsAreaEvent>>())
                .copied(),
        );
        let position = world.get::<Transform2d>(body).unwrap().translation;
        let velocity = world.get::<Velocity2d>(body).unwrap().linear;
        apex = apex.max(position.y);
        trace.push([
            position.x.to_bits(),
            position.y.to_bits(),
            velocity.y.to_bits(),
        ]);
    }

    let world = app.world();
    let [platform] = world.get::<TilemapColliders2d>(map).unwrap().entities() else {
        panic!("expected one merged platform");
    };
    assert!(world.get::<OneWayCollider2d>(*platform).is_some());
    assert_eq!(
        area_events,
        [PhysicsAreaEvent::Entered {
            dimension: PhysicsDimension::TwoD,
            area,
            body
        }]
    );
    assert!((1.5..3.0).contains(&apex), "{apex}");
    let landing = world.get::<Transform2d>(body).unwrap().translation;
    assert!(
        landing.abs_diff_eq(Vec2::new(0.5, 1.0 + radius), 0.008),
        "{landing}"
    );
    assert!(world.get::<Velocity2d>(body).unwrap().linear.length() < 0.01);
    trace
}
