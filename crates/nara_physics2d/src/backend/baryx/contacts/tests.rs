use super::*;
use crate::{Physics2dPlugin, PhysicsWorld2d, RigidBody2d};

#[test]
fn manifold_peak_at_origin_and_deepest_penetration_are_independent() {
    let mut manifold = baryx_2d::geom::Manifold2d {
        point_count: 2,
        ..Default::default()
    };
    manifold.points[0].point = BxVec2::X;
    manifold.points[0].normal_impulse = 1.;
    manifold.points[0].separation = -0.4;
    manifold.points[1].point = BxVec2::ZERO;
    manifold.points[1].normal_impulse = 3.;
    manifold.points[1].separation = -0.1;
    for _ in 0..2 {
        let sample = ManifoldSample::from_manifold(
            (Entity::PLACEHOLDER, Entity::PLACEHOLDER),
            (0, 0),
            &manifold,
            Vec2::Y,
            10.,
        )
        .unwrap();
        assert_eq!(sample.point, Vec2::ZERO);
        assert_eq!(sample.deepest_point, Vec2::X * 10.);
        assert_eq!(sample.peak, 30.);
        assert_eq!(sample.penetration, 4.);
        assert_eq!(sample.normal_sum, 40.);
        manifold.points.swap(0, 1);
    }
}

#[test]
fn hit_without_a_final_manifold_still_produces_a_force_sample() {
    let mut app = nara_app::App::new();
    app.add_plugin(Physics2dPlugin::baryx()).unwrap();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<PhysicsWorld2d>()
        .set_gravity(Vec2::ZERO)
        .unwrap();
    let a = world
        .spawn((
            RigidBody2d::Static,
            Collider2d::circle(0.5),
            Transform::IDENTITY,
        ))
        .id();
    let b = world
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::circle(0.5),
            Transform::from_xy(2., 0.),
        ))
        .id();
    app.step_fixed(Duration::from_millis(16)).unwrap();
    let physics = app
        .world()
        .resource::<PhysicsWorld2d>()
        .inner
        .as_baryx()
        .expect("expected Baryx");
    let state = &physics.state;
    let shape = |e: Entity| state.bodies[&e].collider.as_ref().unwrap().shapes[0].id;
    let world = physics.storage.world();
    assert_eq!(world.manifold_count(shape(a), shape(b)), 0);
    let mut scratch = ContactScratch::default();
    state.collect_manifold_telemetry(
        world,
        &mut scratch,
        std::iter::once((shape(b), shape(a), 7.)),
    );
    assert_eq!(scratch.active_forces.len(), 1);
    let (&(first, second), force) = scratch.active_forces.iter().next().unwrap();
    let normal = if first == a {
        assert_eq!(second, b);
        Vec2::X
    } else {
        assert_eq!((first, second), (b, a));
        -Vec2::X
    };
    assert_eq!(force.total_n, 7.);
    assert_eq!(force.max_n, 7.);
    assert_eq!(force.strongest_normal, normal);
    assert_eq!(force.force_vec, normal * 7.);
    assert_eq!(force.point, Vec2::X);
    assert!(state.active_contacts.values().next().is_none());
}

#[test]
fn impulse_that_overflows_force_is_not_published_as_infinity() {
    let sample = PairForceAccum2d {
        point: Vec2::ZERO,
        strongest_normal: Vec2::X,
        force_vec: Vec2::X * 10.,
        total_n: 10.,
        max_n: 10.,
        total_t: 0.,
    };
    let force = |dt| sample.force_event(Entity::PLACEHOLDER, Entity::PLACEHOLDER, dt);
    assert_eq!(force(0.5).unwrap().total_force, Vec2::X * 20.);
    assert!(force(f32::MIN_POSITIVE).is_none());
}
