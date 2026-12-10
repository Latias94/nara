#![cfg(all(feature = "physics", feature = "audio"))]

use std::{f32::consts::TAU, time::Duration};

use nara_app::App;
use nara_asset::{Assets, allocate_anonymous_handle};
use nara_audio::{
    AudioBusId, AudioClip, AudioListener3d, AudioMixer, AudioOcclusion3d, AudioPlayback,
    AudioPlayer, AudioPlugin, SpatialAudio3d,
};
use nara_core::Vec3;
use nara_ecs::Entity;
use nara_gameplay_3d::{AudioOcclusion3dPlugin, AudioOcclusionProbe3d};
use nara_physics3d::{Collider3d, CollisionGroups3d, CollisionLayerMask, Physics3dPlugin};
use nara_scene::spatial::{ChildOf, Spatial3dPlugin, Transform3d};

const STEP: Duration = Duration::from_millis(16);

fn app() -> App {
    let mut app = App::new();
    app.add_plugins((
        Spatial3dPlugin,
        Physics3dPlugin,
        AudioPlugin::mock(),
        AudioOcclusion3dPlugin,
    ))
    .unwrap();
    app
}

fn tone() -> AudioClip {
    let rate = 48_000_u32;
    let count = 4800;
    let bytes = count * 2;
    let mut wav = Vec::new();
    wav.extend(b"RIFF");
    wav.extend((36_u32 + bytes).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16_u32.to_le_bytes());
    wav.extend(1_u16.to_le_bytes());
    wav.extend(1_u16.to_le_bytes());
    wav.extend(rate.to_le_bytes());
    wav.extend((rate * 2).to_le_bytes());
    wav.extend(2_u16.to_le_bytes());
    wav.extend(16_u16.to_le_bytes());
    wav.extend(b"data");
    wav.extend(bytes.to_le_bytes());
    for index in 0..count {
        let phase = TAU * (index % 12) as f32 / 12.0;
        wav.extend(((phase.sin() * 20_000.0) as i16).to_le_bytes());
    }
    AudioClip::from_bytes(wav).unwrap()
}

fn factor(app: &App, emitter: Entity) -> f32 {
    app.world()
        .get::<AudioOcclusion3d>(emitter)
        .unwrap()
        .occlusion_factor
}

fn playback(app: &App, emitter: Entity) -> (f32, f32) {
    let voice = app.world().get::<AudioPlayback>(emitter).unwrap();
    (
        voice.effective_gain().unwrap(),
        voice.occlusion_cutoff_hz().unwrap(),
    )
}

fn peak(app: &App) -> f32 {
    let meters = app.world().resource::<AudioMixer>().meter_snapshot();
    meters[&AudioBusId::SFX].peak_left
}

#[test]
fn wall_smoothly_occludes_a_playing_mock_voice_and_moving_it_away_restores_audio() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let clip = allocate_anonymous_handle().unwrap();
    world
        .resource_mut::<Assets<AudioClip>>()
        .insert(clip, tone());
    world.spawn((AudioListener3d, Transform3d::IDENTITY));
    let emitter = world
        .spawn((
            AudioPlayer {
                looping: true,
                ..AudioPlayer::new(clip)
            },
            SpatialAudio3d {
                min_distance: 8.0,
                max_distance: 10.0,
                ..Default::default()
            },
            Transform3d::from_xyz(0.0, 0.0, -6.0),
            AudioOcclusion3d {
                max_gain_attenuation_db: 20.0,
                ..Default::default()
            },
        ))
        .id();
    for _ in 0..5 {
        app.step_fixed(STEP).unwrap();
    }
    assert_eq!(factor(&app, emitter), 0.0);
    assert_eq!(playback(&app, emitter), (1.0, 20_000.0));
    let clear_peak = peak(&app);
    assert!(clear_peak > 0.1);

    let wall = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform3d::from_xyz(0.0, 0.0, -3.0),
            Collider3d::Cuboid {
                half_extents: Vec3::new(2.0, 2.0, 0.2),
            },
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let partial = factor(&app, emitter);
    let (gain, cutoff) = playback(&app, emitter);
    assert!((0.05..0.95).contains(&partial), "{partial}");
    assert!((0.1..1.0).contains(&gain), "{gain}");
    assert!((1_000.0..20_000.0).contains(&cutoff), "{cutoff}");
    for _ in 0..75 {
        app.step_fixed(STEP).unwrap();
    }
    assert!(factor(&app, emitter) > 0.9999);
    let (gain, cutoff) = playback(&app, emitter);
    assert!((gain - 0.1).abs() < 1e-4);
    assert!((cutoff - 1_000.0).abs() < 2.0);
    assert!(peak(&app) < clear_peak * 0.05);

    app.world_mut()
        .unwrap()
        .get_mut::<Transform3d>(wall)
        .unwrap()
        .translation
        .x = 8.0;
    app.step_fixed(STEP).unwrap();
    assert!((0.05..0.95).contains(&factor(&app, emitter)));
    assert!(playback(&app, emitter).1 > cutoff);
    for _ in 0..75 {
        app.step_fixed(STEP).unwrap();
    }
    assert_eq!(factor(&app, emitter), 0.0);
    assert_eq!(playback(&app, emitter), (1.0, 20_000.0));
    assert!((peak(&app) - clear_peak).abs() < 0.02);
}

#[test]
fn cross_probe_respects_collision_layers_and_ignores_bodies_on_both_endpoints() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let listener_body = world
        .spawn((
            Transform3d::IDENTITY,
            Collider3d::Sphere { radius: 1.0 },
            CollisionGroups3d::new(1, u32::MAX),
        ))
        .id();
    world.spawn((
        AudioListener3d,
        Transform3d::IDENTITY,
        ChildOf(listener_body),
    ));
    let source_body = world
        .spawn((
            Transform3d::from_xyz(0.0, 0.0, -6.0),
            Collider3d::Sphere { radius: 1.0 },
            CollisionGroups3d::new(1, u32::MAX),
        ))
        .id();
    let emitter = world
        .spawn((
            SpatialAudio3d::default(),
            AudioOcclusion3d {
                smoothing_speed: 0.0,
                ..Default::default()
            },
            AudioOcclusionProbe3d {
                spread_radius: 0.6,
                collision_mask: CollisionLayerMask(2),
                ..Default::default()
            },
            Transform3d::IDENTITY,
            ChildOf(source_body),
        ))
        .id();
    world.spawn((
        Transform3d::from_xyz(0.0, 0.0, -3.0),
        Collider3d::Sphere { radius: 0.15 },
        CollisionGroups3d::new(2, u32::MAX),
    ));
    app.step_fixed(STEP).unwrap();
    assert_eq!(factor(&app, emitter), 0.2);

    let edit = |app: &mut App, probe| {
        *app.world_mut()
            .unwrap()
            .get_mut::<AudioOcclusionProbe3d>(emitter)
            .unwrap() = probe;
        app.step_fixed(STEP).unwrap();
    };
    let probe = *app.world().get::<AudioOcclusionProbe3d>(emitter).unwrap();
    edit(
        &mut app,
        AudioOcclusionProbe3d {
            spread_radius: 0.0,
            ..probe
        },
    );
    assert_eq!(factor(&app, emitter), 1.0);
    let probe = AudioOcclusionProbe3d {
        collision_mask: CollisionLayerMask(1),
        ..probe
    };
    edit(&mut app, probe);
    assert_eq!(factor(&app, emitter), 0.0);
    edit(
        &mut app,
        AudioOcclusionProbe3d {
            ignore_listener_body: false,
            ..probe
        },
    );
    assert_eq!(factor(&app, emitter), 1.0);
    edit(
        &mut app,
        AudioOcclusionProbe3d {
            ignore_source_body: false,
            ..probe
        },
    );
    assert_eq!(factor(&app, emitter), 1.0);
}
