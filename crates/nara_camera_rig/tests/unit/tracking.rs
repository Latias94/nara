use super::*;
use crate::{CameraShake, CameraShakeState, effects::CameraShakeNoise};

#[test]
fn repeated_shake_sample_preserves_the_pre_decay_offset() {
    let mut state = CameraShakeState::default();
    let settings = CameraShake {
        initial_trauma: 1.0,
        decay: 1.0,
        ..Default::default()
    };
    let mut time = VirtualTime {
        frame: 1,
        delta: std::time::Duration::from_millis(100),
        elapsed: std::time::Duration::from_millis(100),
    };
    let offset = state.advance(&settings, &time);
    assert_ne!(offset, Affine2::IDENTITY);
    assert_eq!(state.trauma(), 0.9);
    time.delta = std::time::Duration::ZERO;
    assert_eq!(state.advance(&settings, &time), offset);
    assert_eq!(state.trauma(), 0.9);
    state.set_trauma(0.5);
    assert_ne!(state.advance(&settings, &time), offset);
    assert_eq!(state.trauma(), 0.5);
    state.clear(&settings);
    assert_eq!(state.advance(&settings, &time), Affine2::IDENTITY);
    state.add_trauma(0.25);
    assert_ne!(state.advance(&settings, &time), Affine2::IDENTITY);
    assert_eq!(state.trauma(), 0.25);
    time.frame += 1;
    time.delta = std::time::Duration::from_millis(100);
    state.advance(&settings, &time);
    assert_eq!(state.trauma(), 0.15);
}

#[test]
fn shake_noise_is_seeded_bounded_and_smooth_across_lattice_points() {
    for lattice in 1..32 {
        let phase = f64::from(lattice);
        let noise = CameraShakeNoise(42);
        let center = noise.sample_1d(phase);
        assert!((-1.0..=1.0).contains(&center));
        assert_ne!(center, CameraShakeNoise(43).sample_1d(phase));
        for side in [-1.0, 1.0] {
            assert!((noise.sample_1d(phase + side * 0.001) - center).abs() < 1e-6);
        }
    }
}

#[test]
fn trauma_setter_clamps_and_frequency_scales_the_seeded_phase() {
    let mut first = CameraShakeState::default();
    first.set_trauma(-0.5);
    assert!(!first.is_shaking());
    first.set_trauma(2.0);
    assert!(first.is_shaking());
    assert_eq!(first.trauma(), 1.0);
    let mut second = CameraShakeState::default();
    second.add_trauma(1.0);
    let settings = CameraShake::default();
    let time = |millis| VirtualTime {
        elapsed: std::time::Duration::from_millis(millis),
        ..Default::default()
    };
    assert_eq!(
        first.advance(
            &CameraShake {
                frequency: 2.0,
                ..settings
            },
            &time(125)
        ),
        second.advance(&settings, &time(250)),
    );
    first.set_trauma(f32::NAN);
    assert_eq!(first.trauma(), 0.0);
}

#[test]
fn look_ahead_damps_speed_and_uses_a_lower_threshold_to_stop_leading() {
    let origin = EntityOrigin::with_domain(Entity::PLACEHOLDER, false);
    let settings = CameraFollow {
        look_ahead_smooth_time: 0.5,
        look_ahead_speed_threshold: 4.0,
        ..Default::default()
    };
    let dt = std::time::Duration::from_millis(500);
    let mut elapsed = std::time::Duration::ZERO;
    let mut sample = TargetSample::capture(
        origin,
        Vec2::ZERO,
        None,
        elapsed,
        std::time::Duration::ZERO,
        &settings,
    );
    let mut capture = |x| {
        elapsed += dt;
        sample = TargetSample::capture(origin, Vec2::X * x, Some(sample), elapsed, dt, &settings);
        sample
    };
    let below_start = capture(2.0);
    assert!(below_start.velocity.x > 2.0 && below_start.velocity.x < 4.0);
    assert_eq!(below_start.predicted(Vec2::ONE).x, 2.0);
    let active = capture(6.0);
    assert!(active.predicted(Vec2::ONE).x > 10.0);
    let hysteresis = capture(6.5);
    assert!((2.0..4.0).contains(&hysteresis.velocity.x));
    assert!(hysteresis.predicted(Vec2::ONE).x > 8.5);
    let idle = capture(6.5);
    assert_eq!(idle.predicted(Vec2::ONE).x, 6.5);

    // Skipping frames while the camera is disabled must reinitialize velocity instead of
    // dividing the accumulated displacement by a single frame's delta.
    let gap = std::time::Duration::from_secs(2);
    let frame_dt = std::time::Duration::from_millis(16);
    elapsed += gap;
    let resumed = TargetSample::capture(
        origin,
        Vec2::X * 106.0,
        Some(active),
        elapsed,
        frame_dt,
        &settings,
    );
    assert_eq!(resumed.velocity, Vec2::ZERO);
    assert_eq!(resumed.predicted(Vec2::ONE), Vec2::X * 106.0);
}

#[test]
fn convex_framing_finds_the_minimum_zoom_for_the_full_view() {
    let mut world = nara_ecs::World::new();
    let mut member = || EntityOrigin::with_domain(world.spawn_empty().id(), false);
    let origin = FramingOrigin2d {
        basis: [Vec2::X, Vec2::Y],
        members: vec![(member(), -Vec2::X * 20.), (member(), Vec2::X * 20.)],
    };
    let bounds = CameraBounds::Convex {
        vertices: vec![
            Vec2::new(-5., -5.),
            Vec2::new(5., -5.),
            Vec2::new(5., 5.),
            Vec2::new(-5., 5.),
        ],
    };
    let shot = FlatFrame {
        pose: Affine2::IDENTITY,
        viewport_height: 20.,
        zoom: 1.,
        near: 0.,
        far: 10.,
    };
    let frame = frame_group(
        &CameraFraming::default(),
        shot,
        ViewportRect::new(0, 0, 100, 100).unwrap(),
        Some(&mut PreparedBounds::new(bounds)),
        &origin,
    )
    .unwrap();
    assert_eq!(frame.min_zoom, 2.);
    assert_eq!(frame.zoom, 2.);
}
