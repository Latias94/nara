use std::time::Duration;

use nara_core::{Affine3A, Quat, Vec3};
use nara_ecs::World;
use nara_scene::spatial::{Spatial3dPlugin, Visibility};

use super::*;

fn emitter() -> ParticleEmitter3d {
    ParticleEmitter3d::new(ParticleSettings3d {
        rate: 0.0,
        lifetime: 2.0,
        velocity: Vec3::X,
        velocity_spread: Vec3::ZERO,
        ..Default::default()
    })
}

#[test]
fn bursts_limit_live_particles_and_retire_expired_state() {
    let mut emitter = emitter();
    emitter.settings.max_particles = 2;
    emitter.burst(usize::MAX);
    emitter.advance(Affine3A::IDENTITY, 0.0);
    assert_eq!(emitter.live_count(), 2);
    emitter.advance(Affine3A::IDENTITY, 2.0);
    assert_eq!(emitter.live_count(), 0);
}

#[test]
fn continuous_births_follow_emitter_path_and_keep_fractional_credit() {
    let mut emitter = emitter();
    emitter.settings.rate = 4.0;
    emitter.settings.velocity = Vec3::ZERO;
    emitter.advance(Affine3A::IDENTITY, 0.125);
    assert_eq!(emitter.live_count(), 0);
    emitter.advance(Affine3A::from_translation(Vec3::X * 3.0), 0.375);
    let [older, newer] = emitter.particles() else {
        panic!("expected both continuous births");
    };
    assert!(older.position.abs_diff_eq(Vec3::X, 1e-6));
    assert_eq!(newer.position, Vec3::X * 3.0);
    assert_eq!(older.normalized_age(), 0.125);
    assert_eq!(newer.normalized_age(), 0.0);
}

#[test]
fn world_gravity_and_drag_integrate_across_frame_sizes() {
    let simulate = |steps: u32, drag| {
        let mut emitter = emitter();
        emitter.settings.drag = drag;
        emitter.settings.gravity = Vec3::NEG_Y * 4.0;
        emitter.burst(1);
        let transform = Affine3A::from_quat(Quat::from_rotation_z(std::f32::consts::FRAC_PI_2));
        emitter.advance(transform, 0.0);
        for _ in 0..steps {
            emitter.advance(Affine3A::IDENTITY, 1.0 / f64::from(steps));
        }
        (
            emitter.particles()[0].position,
            emitter.particles()[0].velocity,
        )
    };
    for drag in [0.0, 1e-6, 2.0] {
        let (position, velocity) = simulate(1, drag);
        let (small_position, small_velocity) = simulate(20, drag);
        assert!(position.abs_diff_eq(small_position, 1e-5));
        assert!(velocity.abs_diff_eq(small_velocity, 1e-5));
        if drag == 0.0 {
            assert!(position.abs_diff_eq(-Vec3::Y, 1e-5));
            assert!(velocity.abs_diff_eq(-3.0 * Vec3::Y, 1e-5));
        } else if drag == 2.0 {
            let travel = (1.0 - (-2.0_f32).exp()) * 0.5;
            assert!((position.y - (3.0 * travel - 2.0)).abs() < 1e-5);
            assert!((velocity.y - (3.0 * (-2.0_f32).exp() - 2.0)).abs() < 1e-5);
        }
    }
}

#[test]
fn lifetime_curves_validate_keys_and_sample_in_linear_space() {
    let size = LifetimeCurve::new(&[(0.25, 0.0_f32), (0.5, 1.0), (0.75, 0.0)]).unwrap();
    assert_eq!(size.sample(0.0), 0.0);
    assert_eq!(size.sample(0.375), 0.5);
    assert_eq!(size.sample(0.5), 1.0);
    assert_eq!(size.sample(1.0), 0.0);
    assert_eq!(
        LifetimeCurve::linear(Color::BLACK, Color::TRANSPARENT)
            .sample(0.25)
            .a,
        0.75
    );
    for keys in [[(0.5, 1.0), (0.5, 2.0)], [(0.0, 1.0), (f32::NAN, 2.0)]] {
        assert_eq!(
            LifetimeCurve::new(&keys),
            Err(LifetimeCurveError::KeyTime { index: 1 })
        );
    }
}

#[test]
fn trails_filter_near_samples_and_split_disconnected_strips() {
    let mut trail = Trail3d::new(TrailSettings3d {
        max_points: 4,
        lifetime: 1.0,
        min_distance: 0.25,
        ..Default::default()
    });
    trail.advance(Vec3::ZERO, 0.0);
    trail.advance(Vec3::X * 0.1, 0.1);
    assert_eq!(trail.point_count(), 1);
    trail.advance(Vec3::X * 0.5, 0.1);
    trail.settings.emitting = false;
    trail.advance(Vec3::X, 0.1);
    trail.settings.emitting = true;
    trail.advance(Vec3::X * 3.0, 0.1);
    assert!(trail.points()[2].break_before);
    trail.advance(Vec3::X * 3.5, 0.1);

    let mut world = World::new();
    let entity = world.spawn(trail).id();
    let mut scene = VfxScene::default();
    scene.capture(&world);
    assert_eq!(scene.items.len(), 2);
    for (item, x) in scene.items.iter().zip([0.0, 3.0]) {
        assert!(matches!(&item.geometry, VfxGeometry::Ribbon { start, end }
            if start.center.x == x && end.center.x == x + 0.5));
    }
    let mut trail = world.get_mut::<Trail3d>(entity).unwrap();
    trail.settings.emitting = false;
    trail.advance(Vec3::X * 3.5, 1.0);
    scene.capture(&world);
    assert!(scene.is_empty());
}

#[test]
fn app_updates_matching_transforms_once_and_capture_preserves_visibility() {
    let mut app = App::new();
    app.add_plugin(Spatial3dPlugin).unwrap();
    install(&mut app).unwrap();
    let start = Vec3::new(2.0, 1.0, -3.0);
    let mut emitter = emitter();
    emitter.burst(1);
    let world = app.world_mut().unwrap();
    let entity = world
        .spawn((emitter, Transform3d::from_translation(start)))
        .id();
    world.spawn((Billboard3d::default(), Visibility::Hidden));
    app.update_with_delta(Duration::ZERO).unwrap();

    let mut scene = VfxScene::default();
    for _ in 0..2 {
        scene.capture(app.world());
        assert_eq!(scene.items.len(), 1);
        assert!(
            matches!(&scene.items[0].geometry, VfxGeometry::Quad { center, .. } if *center == start)
        );
    }
    app.update_with_delta(Duration::from_millis(100)).unwrap();
    scene.capture(app.world());
    assert!(
        matches!(&scene.items[0].geometry, VfxGeometry::Quad { center, .. }
        if center.abs_diff_eq(start + 0.1 * Vec3::X, 1e-5))
    );
    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<ParticleEmitter3d>();
    scene.capture(app.world());
    assert!(scene.is_empty());
}
