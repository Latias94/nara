use nara_app::App;
use nara_audio::*;
use nara_physics3d::{Collider3d, Physics3dPlugin};
use nara_scene::spatial::{SpatialPlugin, Transform};
use std::time::Duration;
fn sample(budget: u16, material: AudioAcousticMaterial3d, tier: AudioAcousticQuality) -> Vec<f32> {
    let mut app = App::new();
    app.add_plugins((
        SpatialPlugin,
        Physics3dPlugin,
        AudioPlugin::mock(),
        AudioOcclusion3dPlugin,
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(AudioAcousticBudget {
        gameplay_rays_per_tick: budget,
        ..Default::default()
    });
    world.insert_resource(tier);
    world.spawn((AudioListener3d, Transform::default()));
    world.spawn((
        material,
        Transform::from_xyz(0., 0., 2.),
        Collider3d::Sphere { radius: 1. },
    ));
    world.spawn((
        AudioAcousticMaterial3d::OPEN,
        Transform::from_xyz(0., 0., 0.5),
        Collider3d::Sphere { radius: 0.2 },
    ));
    let ids: Vec<_> = (0..500)
        .map(|i| {
            world
                .spawn((
                    Transform::from_xyz(0., 0., 4.),
                    SpatialAudio3d::default(),
                    AudioOcclusion3d {
                        smoothing_speed: 0.,
                        ..Default::default()
                    },
                    AudioOcclusionProbe3d {
                        spread_radius: if i % 2 == 0 { 0.1 } else { 0. },
                        ..Default::default()
                    },
                ))
                .id()
        })
        .collect();
    app.step_fixed(Duration::from_millis(16)).unwrap();
    let snapshot = app
        .world()
        .resource::<AudioMixer>()
        .causal_snapshot()
        .acoustics;
    assert_eq!(snapshot.rays_used, budget as u32);
    assert!(snapshot.deferred > 300);
    ids.into_iter()
        .map(|e| {
            app.world()
                .get::<AudioOcclusion3d>(e)
                .unwrap()
                .occlusion_factor
        })
        .collect()
}
#[test]
fn five_hundred_probes_use_deterministic_fixed_budgets() {
    use AudioAcousticMaterial3d as M;
    use AudioAcousticQuality::*;
    assert!(M::new(f32::NAN, 0.).is_err());
    assert!(M::new(1., 1.1).is_err());
    for budget in [32, 128] {
        let glass = sample(budget, M::GLASS, High);
        assert_eq!(glass, sample(budget, M::GLASS, Disabled));
        let concrete = sample(budget, M::CONCRETE, Low);
        assert!(glass.iter().any(|&x| x > 0.));
        for (a, b) in glass.into_iter().zip(concrete) {
            if a > 0. {
                assert!((a - 0.35).abs() < 1e-5);
                assert!((b - 0.92).abs() < 1e-5);
            }
        }
    }
    assert_eq!(High.fit(4, 1.), Medium);
    assert_eq!(High.fit(1, 1.), Low);
    assert_eq!(High.fit(0, 1.), Cached);
}
#[test]
fn wet_sum_remains_capped_during_rapid_reuse() {
    let mut blend = ZoneBlend::<4>::default();
    let dt = 1. / 48000.;
    for i in 0..24000 {
        let levels = blend.advance(
            std::array::from_fn(|j| {
                (
                    (i / 311) as u64 + 1,
                    if (j + i / 53) % 3 == 0 { 1. } else { 0.7 },
                )
            }),
            dt,
            3,
        );
        assert!(levels.iter().sum::<f32>() <= 1. + 1e-6);
        assert!(levels.iter().all(|v| (0.0..=1.).contains(v)));
        assert!(levels.iter().filter(|&&v| v > 0.).count() <= 3);
    }
}

#[test]
fn replay_with_different_presentation_quality_preserves_fixed_bytes() {
    use nara_app::FixedBytes;
    let mut app = App::new();
    app.add_plugins((
        SpatialPlugin,
        Physics3dPlugin,
        AudioPlugin::mock(),
        AudioOcclusion3dPlugin,
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    let clip = super::mock_audio::add_tone(world, 173);
    let listener = world.spawn((AudioListener3d, Transform::IDENTITY)).id();
    let wall = world
        .spawn((
            AudioAcousticMaterial3d::GLASS,
            Transform::from_xyz(0., 0., 2.),
            Collider3d::Sphere { radius: 0.7 },
        ))
        .id();
    let standalone = world
        .spawn((
            SpatialAudio3d::default(),
            AudioOcclusion3d::default(),
            Transform::from_xyz(0., 0., 4.),
        ))
        .id();
    let emitters: Vec<_> = (0..16)
        .map(|i| {
            world
                .spawn((
                    AudioPlayer::new(clip).with_looping(true),
                    SpatialAudio3d::default(),
                    AudioOcclusion3d::default(),
                    Transform::from_xyz(i as f32 * 0.1, 0., 4.),
                ))
                .id()
        })
        .collect();
    world
        .resource_mut::<AudioAcousticBudget>()
        .gameplay_rays_per_tick = 7;
    let dt = Duration::from_millis(16);
    app.step_fixed(dt).unwrap();
    let checkpoint = app.capture_fixed_timeline().unwrap();
    let mut bytes = Vec::new();
    for replay in [false, true] {
        if replay {
            let world = app.world_mut().unwrap();
            assert_eq!(AudioAcousticBudget::default().gameplay_rays_per_tick, 64);
            world.insert_resource(AudioAcousticBudget {
                gameplay_rays_per_tick: 0,
                max_active_probes: 1,
                max_stale_ticks: 1,
                realtime_rays_per_frame: 3,
                ..Default::default()
            });
            world.entity_mut(wall).insert(AudioAcousticMaterial3d::OPEN);
            world.entity_mut(standalone).remove::<AudioOcclusion3d>();
            world.entity_mut(emitters[0]).insert(AudioOcclusionProbe3d {
                spread_radius: 10.,
                ..Default::default()
            });
            app.restore_fixed_timeline(&checkpoint).unwrap();
            assert_eq!(
                app.world().get::<AudioAcousticMaterial3d>(wall),
                Some(&AudioAcousticMaterial3d::GLASS)
            );
            assert_eq!(
                app.world()
                    .resource::<AudioAcousticBudget>()
                    .realtime_rays_per_frame,
                3
            );
            app.world_mut()
                .unwrap()
                .insert_resource(AudioAcousticQuality::Disabled);
        }
        let frame = app
            .world()
            .resource::<AudioMixer>()
            .master_meter()
            .rendered_frame;
        for tick in 0..5 {
            let world = app.world_mut().unwrap();
            world.get_mut::<Transform>(listener).unwrap().translation.x = tick as f32 * 0.2;
            world.get_mut::<Transform>(wall).unwrap().translation.x = tick as f32 * 0.4;
            if replay {
                app.step_fixed_simulation(dt).unwrap();
            } else {
                app.step_fixed(dt).unwrap();
            }
            let mut encoded = FixedBytes::new(&|e| Some(e.to_bits()));
            app.encode_fixed_checkpoints(&emitters, &mut encoded);
            let factors: Vec<_> = emitters
                .iter()
                .chain([&standalone])
                .map(|e| {
                    app.world()
                        .get::<AudioOcclusion3d>(*e)
                        .unwrap()
                        .occlusion_factor
                        .to_bits()
                })
                .collect();
            let digest = (encoded.try_finish().unwrap(), factors);
            if replay {
                assert_eq!(bytes[tick], digest);
            } else {
                bytes.push(digest);
            }
        }
        if replay {
            assert_eq!(
                app.world()
                    .resource::<AudioMixer>()
                    .master_meter()
                    .rendered_frame,
                frame
            );
        }
    }
}
