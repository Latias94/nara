use nara_render_data::camera_effects::CameraShakeNoise;

use super::*;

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
    let mut first = CameraShake2dState::default();
    first.set_trauma(-0.5);
    assert!(!first.is_shaking());
    first.set_trauma(2.0);
    assert!(first.is_shaking());
    assert_eq!(first.trauma(), 1.0);
    let mut second = CameraShake2dState::default();
    second.add_trauma(1.0);
    let settings = CameraShake2d::default();
    let time = |millis| VirtualTime {
        elapsed: std::time::Duration::from_millis(millis),
        ..Default::default()
    };
    assert_eq!(
        first.advance(
            &CameraShake2d {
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
    let entity = Entity::PLACEHOLDER;
    let settings = CameraRig2d {
        look_ahead_smooth_time: 0.5,
        look_ahead_speed_threshold: 4.0,
        ..Default::default()
    };
    let dt = std::time::Duration::from_millis(500);
    let mut elapsed = std::time::Duration::ZERO;
    let mut sample = TargetSample::capture(
        entity,
        Vec2::ZERO,
        None,
        elapsed,
        std::time::Duration::ZERO,
        &settings,
    );
    let mut capture = |x| {
        elapsed += dt;
        sample = TargetSample::capture(entity, Vec2::X * x, Some(sample), elapsed, dt, &settings);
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
        entity,
        Vec2::X * 106.0,
        Some(active),
        elapsed,
        frame_dt,
        &settings,
    );
    assert_eq!(resumed.velocity, Vec2::ZERO);
    assert_eq!(resumed.predicted(Vec2::ONE), Vec2::X * 106.0);
}
