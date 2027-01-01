use nara_core::Vec2;
use nara_render_3d::{MotionVectors3d, TemporalJitter3d, halton_2_3};

#[test]
fn halton_samples_are_centered_bounded_and_cyclic() {
    assert_eq!(halton_2_3(0, 8), Vec2::new(0.0, 1.0 / 3.0 - 0.5));
    assert_eq!(halton_2_3(1, 8), Vec2::new(-0.25, 2.0 / 3.0 - 0.5));
    assert_eq!(halton_2_3(2, 8), Vec2::new(0.25, 1.0 / 9.0 - 0.5));
    for count in 1..=16 {
        let cycle: Vec<_> = (0..count).map(|index| halton_2_3(index, count)).collect();
        for (index, &sample) in cycle.iter().enumerate() {
            assert!(sample.abs().max_element() <= 0.5);
            assert!(!cycle[..index].contains(&sample));
            assert_eq!(sample, halton_2_3(index as u32 + count, count));
        }
    }
    assert_eq!(halton_2_3(u32::MAX, 0), halton_2_3(0, 1));
    assert_eq!(halton_2_3(u32::MAX, u32::MAX), halton_2_3(15, 16));
    assert_eq!(TemporalJitter3d::default().sample_count, 8);
    assert_eq!(TemporalJitter3d::default().scale, 1.0);
    assert!(MotionVectors3d::default().enabled);
}

#[test]
fn taa_required_components_preserve_explicit_camera_overrides() {
    use nara_ecs::World;
    use nara_render_3d::{Camera, MotionBlurSettings, TaaSettings};
    use nara_render_core::prelude::{HdrSettings, ToneMapping};

    let mut world = World::new();
    let required = world.spawn((Camera::pbr_3d(), TaaSettings::default()));
    let jitter = required.get::<TemporalJitter3d>().unwrap();
    assert!(jitter.enabled && jitter.taa_only);
    assert_eq!(jitter.sample_count, 8);
    assert!(required.get::<MotionVectors3d>().is_none());
    assert_eq!(
        required.get::<HdrSettings>().unwrap().tone_mapping,
        ToneMapping::Auto
    );

    let explicit = world.spawn((
        TaaSettings::default(),
        MotionBlurSettings::default(),
        HdrSettings::linear(),
        TemporalJitter3d {
            enabled: false,
            ..Default::default()
        },
        MotionVectors3d { enabled: false },
    ));
    assert!(!explicit.get::<TemporalJitter3d>().unwrap().enabled);
    assert!(!explicit.get::<MotionVectors3d>().unwrap().enabled);
    assert_eq!(
        *explicit.get::<HdrSettings>().unwrap(),
        HdrSettings::linear()
    );
}
