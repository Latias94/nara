use super::*;

#[test]
fn secondary_manifold_controls_depth_without_replacing_peak_impulse() {
    let mut t = PairTelemetry3d::default();
    for (normal, depth, impulse) in [(Vec3::X, 0.1, 5.), (Vec3::Y, 0.4, 1.)] {
        t.accumulate(ManifoldSample {
            pair: (Entity::PLACEHOLDER, Entity::PLACEHOLDER),
            shapes: (ShapeId::default(), ShapeId::default()),
            normal,
            best_point: normal,
            deepest_point: normal * 2.,
            best_pen: depth,
            m_max_n: impulse,
            m_total_n: impulse,
            m_total_t: 0.,
        });
    }
    assert_eq!(t.deepest, Some((Vec3::Y * 2., Vec3::Y, 0.4)));
    assert_eq!(
        (t.best_point, t.best_normal, t.max_n, t.total_n),
        (Vec3::X, Vec3::X, 5., 6.)
    );
}

#[test]
fn compound_bounce_publishes_both_native_impulses_with_and_without_manifolds() {
    use super::super::unit_tests::{STEP, baryx_app, baryx_mut};
    use nara_scene::spatial::Transform;
    let mut app = baryx_app();
    let w = app.world_mut().unwrap();
    let elastic = PhysicsMaterial::new(0., 1.);
    w.spawn((
        RigidBody3d::Static,
        Collider3d::cuboid_half(Vec3::new(5., 0.5, 5.)),
        Transform::from_xyz(0., -0.5, 0.),
        elastic,
    ));
    let parts = [-2., 2.].map(|x| {
        (
            PhysicsPose3d::new(Vec3::X * x, Quat::IDENTITY),
            Collider3d::sphere(0.5),
        )
    });
    w.spawn((
        RigidBody3d::Dynamic,
        crate::CompoundCollider3d::new(parts).unwrap(),
        Transform::from_xyz(0., 0.51, 0.),
        elastic,
        Velocity3d {
            linear: Vec3::NEG_Y * 60.,
            ..Default::default()
        },
    ));
    app.step_fixed(STEP).unwrap();
    let w = app.world_mut().unwrap();
    let mut peaks = BTreeMap::new();
    {
        let mut physics = w.resource_mut::<crate::PhysicsWorld3d>();
        let backend = baryx_mut(&mut physics);
        let world = backend.storage.world();
        for event in &world.events().contacts {
            if let ContactEventKind::Hit { normal_impulse, .. } = event.kind {
                let key = canonical_shape_pair(event.shape_a, event.shape_b);
                let peak = peaks.entry(key).or_insert(0.0_f32);
                *peak = peak.max(normal_impulse);
            }
        }
        assert_eq!(peaks.len(), 2);
        assert!(peaks.values().all(|&impulse| impulse > 0.));
        // Replay only the native hits, as if both manifolds had expired.
        let mut scratch = ContactScratch::default();
        backend
            .state
            .process_native_contact_events(world, &mut scratch);
        assert_eq!(scratch.telemetry.len(), 1);
        let hits = scratch.telemetry.values().next().unwrap();
        assert_eq!(hits.total_n, peaks.values().sum::<f32>());
        assert_eq!(hits.max_n, peaks.values().copied().fold(0., f32::max));

        // Each sphere has one contact point. Its full-step impulse may exceed
        // the reported substep peak even after it has bounced off the floor.
        world.visit_contact_manifolds(|sa, sb, m| {
            assert_eq!(m.points().len(), 1);
            let peak = peaks.get_mut(&canonical_shape_pair(sa, sb)).unwrap();
            *peak = peak.max(m.points()[0].normal_impulse);
        });
    }
    let impacts = w.resource::<nara_ecs::Messages<ImpactEvent3d>>();
    assert_eq!(impacts.len(), 1);
    let impact = *impacts.get_cursor().read(impacts).next().unwrap();
    assert_eq!(impact.total_normal_impulse, peaks.values().sum::<f32>());
    assert_eq!(
        impact.max_normal_impulse,
        peaks.values().copied().fold(0., f32::max)
    );
    assert!(!impact.tangent_impulse_is_accumulated);
    let forces = w.resource::<nara_ecs::Messages<ContactForceEvent3d>>();
    assert_eq!(forces.len(), 1);
    let force = *forces.get_cursor().read(forces).next().unwrap();
    assert_eq!(
        force.total_force_magnitude,
        impact.total_normal_impulse / STEP.as_secs_f32()
    );
}

#[test]
fn compound_hits_merge_only_with_the_struck_shape_pair() {
    use super::super::unit_tests::{STEP, baryx_app, baryx_mut};
    use nara_scene::spatial::Transform;
    let mut app = baryx_app();
    let w = app.world_mut().unwrap();
    w.resource_mut::<crate::PhysicsWorld3d>()
        .set_gravity(Vec3::ZERO)
        .unwrap();
    let targets = [Vec3::X, Vec3::Y].map(|axis| {
        (
            PhysicsPose3d::new(axis * 2., Quat::IDENTITY),
            Collider3d::sphere(0.5),
        )
    });
    let compound = w
        .spawn((
            RigidBody3d::Static,
            crate::CompoundCollider3d::new(targets).unwrap(),
            Transform::IDENTITY,
        ))
        .id();
    let ball = w
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::sphere(0.5),
            Transform::IDENTITY,
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let mut physics = app
        .world_mut()
        .unwrap()
        .resource_mut::<crate::PhysicsWorld3d>();
    let backend = baryx_mut(&mut physics);
    let state = &backend.state;
    let world = backend.storage.world();
    let parts = &state.bodies[&compound].collider.as_ref().unwrap().shapes;
    let (x, y) = (parts[0], parts[1]);
    let sphere = state.bodies[&ball].collider.as_ref().unwrap().shapes[0];
    let pair = canonical_entity_pair(ball, compound);
    let sign = if pair.0 == ball { 1. } else { -1. };
    let mut scratch = ContactScratch::default();
    // Two hit-only fixtures, with repeated callbacks in both orientations.
    let hits = [
        (y, sphere, 6.),
        (sphere, x, 10.),
        (x, sphere, 7.),
        (sphere, y, 10.),
    ];
    state.reduce_telemetry(world, &mut scratch, hits.into_iter());
    let result = scratch.telemetry[&pair];
    assert_eq!((result.total_n, result.max_n), (20., 10.));
    assert_eq!(result.vec_n, Vec3::new(10., 10., 0.) * sign);

    // Two retained patches on X already cover its smaller Hit. The transient
    // Y impact must leave both the resting X load and its friction unchanged.
    let shapes = if pair.0 == ball {
        (sphere, x)
    } else {
        (x, sphere)
    };
    let mut retained = state.shape_telemetry(world, pair, shapes);
    for impulse in [2., 3.] {
        retained.data.accumulate(ManifoldSample {
            pair,
            shapes,
            normal: Vec3::X * sign,
            best_point: Vec3::X,
            deepest_point: Vec3::X,
            best_pen: 0.1,
            m_max_n: impulse,
            m_total_n: impulse,
            m_total_t: 0.5,
        });
    }
    scratch
        .by_shape
        .insert(canonical_shape_pair(x, sphere), retained);
    let hits = [(sphere, x, 4.), (sphere, y, 10.)];
    state.reduce_telemetry(world, &mut scratch, hits.into_iter());
    let result = scratch.telemetry[&pair];
    assert_eq!(
        (result.total_n, result.max_n, result.total_t),
        (15., 10., 1.)
    );
    assert_eq!(result.vec_n, Vec3::new(5., 10., 0.) * sign);
    assert_eq!(
        (result.best_point, result.best_normal),
        (Vec3::Y, Vec3::Y * sign)
    );
}

#[test]
fn separated_native_hit_without_final_manifold_uses_struck_parts() {
    use super::super::unit_tests::{STEP, baryx_app, baryx_mut};
    use nara_scene::spatial::Transform;
    let mut app = baryx_app();
    let w = app.world_mut().unwrap();
    let elastic = PhysicsMaterial::new(0., 1.);
    let floor = w
        .spawn((
            RigidBody3d::Static,
            Collider3d::cuboid_half(Vec3::new(5., 0.5, 5.)),
            Transform::from_xyz(0., -0.5, 0.),
            elastic,
        ))
        .id();
    let ball = w
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::sphere(0.5),
            Transform::from_xyz(2., 0.51, 0.),
            elastic,
            Velocity3d {
                linear: Vec3::NEG_Y * 60.,
                ..Default::default()
            },
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let mut physics = app
        .world_mut()
        .unwrap()
        .resource_mut::<crate::PhysicsWorld3d>();
    let world = baryx_mut(&mut physics);
    // Replay the actual substep events without any retained manifold samples.
    let mut scratch = ContactScratch::default();
    world
        .state
        .process_native_contact_events(world.storage.world(), &mut scratch);
    let (&(a, _), hit) = scratch.telemetry.iter().next().unwrap();
    assert!(hit.hit_peak_n > 0.);
    assert!(
        hit.best_normal
            .dot(if a == floor { Vec3::Y } else { -Vec3::Y })
            > 0.99
    );
    assert!((hit.best_point.x - 2.).abs() < 0.001);
    assert!(
        world
            .state
            .collide_entity_pair(world.storage.world(), floor, ball)
            .is_none()
    );
}

#[test]
fn equal_peak_impulse_geometry_is_permutation_invariant() {
    let sample = |point: Vec3, depth| PairTelemetry3d {
        best_point: point,
        best_normal: Vec3::Y,
        max_n: 1.,
        deepest: Some((point, Vec3::Y, depth)),
        ..Default::default()
    };
    let a = sample(Vec3::X, 2.);
    let b = sample(Vec3::ZERO, 1.);
    for (mut first, second) in [(a, b), (b, a)] {
        first.merge(second);
        assert_eq!(first.best_point, Vec3::ZERO);
        assert_eq!(first.deepest, a.deepest);
    }
}
