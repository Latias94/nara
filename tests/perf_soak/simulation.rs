use super::*;
use nara_app::CoreStage::FixedUpdate;
use nara_core::{Vec2, Vec3};
use nara_ecs::{Component, Entity, Query};
use nara_physics2d::{Collider2d, Physics2dPlugin, PhysicsWorld2d, RigidBody2d};
use nara_physics3d::{
    Collider3d, Physics3dPlugin, PhysicsQueryFilter3d, PhysicsWorld3d, RigidBody3d,
};
use nara_scene::spatial::{Transform2d, Transform3d};

#[derive(Component)]
struct Position(u32);

#[derive(Component)]
struct Speed(u32);

#[derive(Component)]
struct Player;

fn advance(mut q: Query<(&mut Position, &Speed)>) {
    for (mut pos, speed) in &mut q {
        pos.0 += speed.0;
    }
}

fn clear(app: &mut App, ids: &[Entity], baseline: u32) {
    let world = app.world_mut().unwrap();
    for &id in ids {
        assert!(world.despawn(id));
    }
    step(app);
    assert_eq!(app.world().entity_count(), baseline);
}

#[test]
fn ecs_app() {
    let mut app = App::new();
    app.add_systems(FixedUpdate, advance).unwrap();
    step(&mut app);
    let baseline = app.world().entity_count();
    let populate = |app: &mut App| {
        let world = app.world_mut().unwrap();
        (0..5000)
            .map(|i| {
                let mut e = world.spawn((Position(i), Speed(2)));
                if i % 2 == 0 {
                    e.insert(Player);
                }
                e.id()
            })
            .collect::<Vec<_>>()
    };
    let ids = populate(&mut app);
    for _ in 0..10 {
        step(&mut app);
    }
    steady("ecs", 200, 0, 0, || step(&mut app));
    assert_eq!(app.world().get::<Position>(ids[4999]).unwrap().0, 5419);
    clear(&mut app, &ids, baseline);
    soak("ecs", 3, || {
        let ids = populate(&mut app);
        step(&mut app);
        clear(&mut app, &ids, baseline);
    });
}

#[test]
fn physics2d() {
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin).unwrap();
    step(&mut app);
    let baseline = app.world().entity_count();
    let populate = |app: &mut App| {
        let world = app.world_mut().unwrap();
        let mut ids = Vec::with_capacity(500);
        for i in 0..250 {
            let x = i as f32 * 10.;
            ids.push(
                world
                    .spawn((
                        RigidBody2d::Static,
                        Collider2d::Box {
                            half_extents: Vec2::new(4., 0.5),
                        },
                        Transform2d::from_xy(x, -0.5),
                    ))
                    .id(),
            );
            ids.push(
                world
                    .spawn((
                        RigidBody2d::Dynamic,
                        nara_physics2d::Velocity2d {
                            linear: Vec2::X,
                            angular: -2.,
                        },
                        Collider2d::Circle { radius: 0.5 },
                        Transform2d::from_xy(x, 0.49),
                    ))
                    .id(),
            );
        }
        ids
    };
    let ids = populate(&mut app);
    for _ in 0..20 {
        step(&mut app);
    }
    // Rapier contact graph and BVH work for 250 moving pairs, including debug checks.
    steady("physics2d", 100, 600, 1800, || step(&mut app));
    let physics = app.world().resource::<PhysicsWorld2d>();
    assert!(ids.iter().all(|&id| physics.contacts_with(id).len() == 1));
    clear(&mut app, &ids, baseline);
    let mut cycle = || {
        let ids = populate(&mut app);
        step(&mut app);
        assert_eq!(
            app.world().resource::<PhysicsWorld2d>().colliders().count(),
            500
        );
        clear(&mut app, &ids, baseline);
        let physics = app.world().resource::<PhysicsWorld2d>();
        assert_eq!(physics.colliders().count(), 0);
        assert!(physics.committed_bodies().is_empty());
        assert!(physics.committed_contacts().is_empty());
        assert!(ids.iter().all(|&id| physics.body_pose(id).is_none()));
    };
    // Rebuilding all 250 contact pairs exercises more retained capacities than
    // a continuous step. Bound that initial growth as well as the plateau.
    cycle();
    cycle();
    let warm = measure_allocs(|| {
        for _ in 0..256 {
            cycle();
        }
    });
    println!("physics2d refill warmup x256 {} B", warm.live_bytes_delta);
    assert!(warm.live_bytes_delta <= 160 * 1024);
    soak("physics2d", 32, cycle);
}

fn rays(app: &mut App, ids: &[Entity]) {
    step(app);
    let physics = app.world().resource::<PhysicsWorld3d>();
    for (i, &id) in ids.iter().take(64).enumerate() {
        let hit = physics
            .cast_ray(
                Vec3::new(i as f32 * 2., 3., 0.),
                -Vec3::Y,
                5.,
                PhysicsQueryFilter3d::default(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(hit.entity, id);
    }
}

#[test]
fn physics3d() {
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld3d>()
        .set_gravity(Vec3::ZERO)
        .unwrap();
    step(&mut app);
    let baseline = app.world().entity_count();
    let populate = |app: &mut App| {
        let world = app.world_mut().unwrap();
        (0..500)
            .map(|i| {
                world
                    .spawn((
                        RigidBody3d::Dynamic,
                        nara_physics3d::Velocity3d {
                            linear: Vec3::ZERO,
                            angular: Vec3::Y,
                        },
                        Collider3d::sphere(0.5),
                        Transform3d::from_translation(Vec3::X * (i as f32 * 2.)),
                    ))
                    .id()
            })
            .collect::<Vec<_>>()
    };
    let ids = populate(&mut app);
    for _ in 0..20 {
        rays(&mut app, &ids);
    }
    // Two Rapier work buffers per step, no allocations for the 64 raycasts.
    steady("physics3d", 100, 200, 0, || rays(&mut app, &ids));
    clear(&mut app, &ids, baseline);
    soak("physics3d", 2, || {
        let ids = populate(&mut app);
        rays(&mut app, &ids);
        assert_eq!(
            app.world().resource::<PhysicsWorld3d>().colliders().count(),
            500
        );
        clear(&mut app, &ids, baseline);
        let physics = app.world().resource::<PhysicsWorld3d>();
        assert_eq!(physics.colliders().count(), 0);
        assert!(physics.committed_bodies().is_empty());
        assert!(physics.committed_contacts().is_empty());
        assert!(ids.iter().all(|&id| physics.body_pose(id).is_none()));
    });
}
