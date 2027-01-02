use std::{f32::consts::TAU, time::Duration};

use nara_app::{App, CoreStage, FixedTime, RuntimeTimeSettings};
use nara_asset::{Assets, Handle, allocate_anonymous_handle};
use nara_audio::{
    AudioAcousticBudget, AudioAcousticMaterial3d, AudioBusId, AudioClip, AudioClockMode,
    AudioListener3d, AudioMixer, AudioOcclusion3d, AudioPlayback, AudioPlayer, AudioPlugin,
    SpatialAudio3d,
};
use nara_audio::{AudioOcclusion3dPlugin, AudioOcclusionProbe3d};
#[cfg(feature = "integration-tests")]
use nara_camera_rig::{CameraBrain, CameraRigPlugin, VirtualCamera};
use nara_core::Vec3;
use nara_ecs::{Disabled, Entity, Query, World};
#[cfg(feature = "integration-tests")]
use nara_physics3d::ragdoll::{PhysicalBone3d, PhysicalBoneShape3d, Ragdoll3d, Ragdoll3dPlugin};
#[cfg(feature = "integration-tests")]
use nara_physics3d::{CharacterController3d, CharacterMotor3d, PhysicsBodyOwner3d, RigidBody3d};
use nara_physics3d::{
    Collider3d, CollisionGroups3d, CollisionLayerMask, Physics3dPlugin, PhysicsWorld3d,
};
use nara_scene::spatial::{ChildOf, SpatialPlugin, Transform};

const STEP: Duration = Duration::from_millis(16);

fn app() -> App {
    let mut app = App::new();
    app.add_plugins((
        SpatialPlugin,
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

fn add_tone(world: &mut World) -> Handle<AudioClip> {
    let clip = allocate_anonymous_handle().unwrap();
    world
        .resource_mut::<Assets<AudioClip>>()
        .insert(clip, tone());
    clip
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

fn assert_blocked_response(app: &App, emitter: Entity, initial: f32, delta: Duration) {
    let speed = AudioOcclusion3d::default().smoothing_speed;
    let expected = 1.0 - (1.0 - initial) * (-speed * delta.as_secs_f32()).exp();
    let actual = factor(app, emitter);
    assert!((actual - expected).abs() < 1e-6, "{actual} != {expected}");
    let cutoff = playback(app, emitter).1;
    let expected_cutoff = 20_000.0_f64 * (1_000.0_f64 / 20_000.0_f64).powf(f64::from(expected));
    assert!(
        (f64::from(cutoff) - expected_cutoff).abs() < 0.01,
        "{cutoff} != {expected_cutoff}"
    );
}

#[cfg(feature = "integration-tests")]
#[test]
fn audio_listener_and_occlusion_sample_the_blended_camera_pose() {
    use nara_camera_rig::Camera;
    use nara_input::InputPlugin;

    let mut app = app();
    app.add_plugins((InputPlugin, CameraRigPlugin)).unwrap();
    let world = app.world_mut().unwrap();
    let clip = add_tone(world);
    world.spawn((Camera::pbr_3d(), CameraBrain::default(), AudioListener3d));
    world.spawn(VirtualCamera::pbr_3d());
    world.spawn((
        Transform::from_xyz(2.0, 0.0, -3.0),
        Collider3d::Sphere { radius: 0.4 },
    ));
    let emitter = world
        .spawn((
            AudioPlayer::new(clip).with_looping(true),
            SpatialAudio3d::default(),
            AudioOcclusion3d {
                smoothing_speed: 0.0,
                ..Default::default()
            },
            Transform::from_xyz(0.0, 0.0, -6.0),
        ))
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();
    app.step_fixed(STEP).unwrap();
    assert_eq!(factor(&app, emitter), 0.0);

    app.world_mut().unwrap().spawn((
        VirtualCamera {
            priority: 1,
            ..VirtualCamera::pbr_3d()
        },
        Transform::from_xyz(8.0, 0.0, 0.0),
    ));
    app.update_with_delta(Duration::ZERO).unwrap();
    app.update_with_delta(Duration::from_millis(125)).unwrap();
    app.step_fixed(STEP).unwrap();
    assert_eq!(factor(&app, emitter), 1.0);
    assert_eq!(playback(&app, emitter).1, 1000.0);

    app.update_with_delta(Duration::from_millis(125)).unwrap();
    app.step_fixed(STEP).unwrap();
    assert_eq!(factor(&app, emitter), 0.0);
    assert_eq!(playback(&app, emitter).1, 20_000.0);
}

#[cfg(feature = "integration-tests")]
#[test]
fn directed_listener_occlusion_restores_canonical_pose_on_disable_and_detach() {
    use nara_camera_rig::Camera;
    use nara_input::InputPlugin;
    use nara_scene::{Easing, spatial::GlobalTransform};

    let mut app = app();
    app.add_plugins((InputPlugin, CameraRigPlugin)).unwrap();
    let world = app.world_mut().unwrap();
    let clip = add_tone(world);
    let listener = world
        .spawn((
            Camera::pbr_3d(),
            CameraBrain::default().with_default_blend(0.0, Easing::Linear),
            AudioListener3d,
            Transform::from_xyz(100.0, 0.0, 0.0),
        ))
        .id();
    let director = world
        .spawn((VirtualCamera::pbr_3d(), Transform::from_xyz(20.0, 0.0, 0.0)))
        .id();
    let blocker = world
        .spawn((
            Transform::from_xyz(20.0, 0.0, -3.0),
            Collider3d::Sphere { radius: 0.4 },
        ))
        .id();
    let emitter = world
        .spawn((
            AudioPlayer::new(clip).with_looping(true),
            SpatialAudio3d::default(),
            AudioOcclusion3d {
                smoothing_speed: 0.0,
                ..Default::default()
            },
            Transform::from_xyz(20.0, 0.0, -6.0),
        ))
        .id();
    for (enabled, attached, expected) in [
        (true, true, 1.0),
        (false, true, 0.0),
        (true, true, 1.0),
        (true, false, 0.0),
    ] {
        let world = app.world_mut().unwrap();
        world.get_mut::<VirtualCamera>(director).unwrap().enabled = enabled;
        if !attached {
            world.entity_mut(listener).remove::<CameraBrain>();
        }
        app.update_with_delta(STEP).unwrap();
        app.step_fixed(STEP).unwrap();
        assert_eq!(factor(&app, emitter), expected);
        assert_eq!(
            app.world()
                .get::<GlobalTransform>(listener)
                .unwrap()
                .translation()
                .x,
            100.0
        );
        assert_eq!(
            app.world()
                .get::<GlobalTransform>(blocker)
                .unwrap()
                .translation()
                .x,
            20.0
        );
    }
}

#[test]
fn a_realtime_voice_starts_occluded_while_virtual_time_is_paused() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let clip = add_tone(world);
    world.spawn((AudioListener3d, Transform::IDENTITY));
    world.spawn((
        Transform::from_xyz(0.0, 0.0, -3.0),
        Collider3d::Sphere { radius: 1.0 },
    ));
    let emitter = world
        .spawn((
            SpatialAudio3d::default(),
            Transform::from_xyz(0.0, 0.0, -6.0),
        ))
        .id();
    app.step_fixed(STEP).unwrap();

    let world = app.world_mut().unwrap();
    world.resource_mut::<RuntimeTimeSettings>().set_paused(true);
    world.entity_mut(emitter).insert((
        AudioPlayer::new(clip).with_clock_mode(AudioClockMode::Realtime),
        AudioOcclusion3d::default(),
    ));
    for frames in 1..=2 {
        let status = app.update_with_delta(STEP).unwrap().status;
        assert_eq!(status.fixed_steps, 0);
        assert_eq!(status.virtual_delta, Duration::ZERO);
        assert_blocked_response(&app, emitter, 0.0, STEP * frames);
    }
    let factor = |app: &App| {
        app.world()
            .get::<AudioOcclusion3d>(emitter)
            .unwrap()
            .occlusion_factor
    };
    let blocked = factor(&app);
    assert!(blocked > 0.);
    for (tier, expected) in [
        (nara_audio::AudioAcousticQuality::Cached, blocked),
        (nara_audio::AudioAcousticQuality::Disabled, 0.),
    ] {
        app.world_mut().unwrap().insert_resource(tier);
        app.update_with_delta(STEP).unwrap();
        assert_eq!(factor(&app), expected);
    }
}

#[test]
fn realtime_occlusion_uses_post_update_poses_and_each_clock_smooths_once_per_tick() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<FixedTime>()
        .set_timestep(STEP)
        .unwrap();
    world
        .resource_mut::<RuntimeTimeSettings>()
        .set_time_scale(2.0)
        .unwrap();
    let clip = add_tone(world);
    world.spawn((AudioListener3d, Transform::IDENTITY));
    world.spawn((
        Transform::from_xyz(0.0, 0.0, -3.0),
        Collider3d::Sphere { radius: 1.0 },
    ));
    let gameplay = world
        .spawn((
            AudioPlayer::new(clip),
            AudioOcclusion3d::default(),
            SpatialAudio3d::default(),
            Transform::from_xyz(0.0, 0.0, -6.0),
        ))
        .id();
    let parent = world.spawn(Transform::from_xyz(6.0, 0.0, 0.0)).id();
    let realtime = world
        .spawn((
            AudioPlayer::new(clip).with_clock_mode(AudioClockMode::Realtime),
            AudioOcclusion3d {
                occlusion_factor: 0.4,
                ..Default::default()
            },
            SpatialAudio3d::default(),
            Transform::from_xyz(0.0, 0.0, -6.0),
            ChildOf(parent),
        ))
        .id();
    app.add_systems(
        CoreStage::Update,
        move |mut transforms: Query<&mut Transform>| {
            transforms.get_mut(parent).unwrap().translation.x = 0.0;
        },
    )
    .unwrap();

    let status = app.update_with_delta(STEP).unwrap().status;
    assert_eq!(status.fixed_steps, 2);
    assert_blocked_response(&app, gameplay, 0.0, STEP * 2);
    assert_blocked_response(&app, realtime, 0.4, STEP);
}

#[test]
fn wall_smoothly_occludes_a_playing_mock_voice_and_moving_it_away_restores_audio() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let clip = add_tone(world);
    world.spawn((AudioListener3d, Transform::IDENTITY));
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
            Transform::from_xyz(0.0, 0.0, -6.0),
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
            Transform::from_xyz(0.0, 0.0, -3.0),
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
        .get_mut::<Transform>(wall)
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
            Transform::IDENTITY,
            Collider3d::Sphere { radius: 1.0 },
            CollisionGroups3d::new(1, u32::MAX),
        ))
        .id();
    let listener_relay = world.spawn((Disabled, ChildOf(listener_body))).id();
    world.spawn((
        AudioListener3d,
        Transform::IDENTITY,
        ChildOf(listener_relay),
    ));
    let source_body = world
        .spawn((
            Transform::from_xyz(0.0, 0.0, -6.0),
            Collider3d::Sphere { radius: 1.0 },
            CollisionGroups3d::new(1, u32::MAX),
        ))
        .id();
    let source_relay = world.spawn((Disabled, ChildOf(source_body))).id();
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
            Transform::IDENTITY,
            ChildOf(source_relay),
        ))
        .id();
    world.spawn((
        Transform::from_xyz(0.0, 0.0, -3.0),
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

#[cfg(feature = "integration-tests")]
#[test]
fn occlusion_excludes_ragdoll_proxies_only_for_the_requested_endpoint_owners() {
    let mut app = app();
    app.add_plugins(Ragdoll3dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let listener_rig = world
        .spawn((Ragdoll3d::default(), Transform::IDENTITY))
        .id();
    world.spawn((AudioListener3d, Transform::IDENTITY, ChildOf(listener_rig)));
    let shape = PhysicalBoneShape3d::Sphere { radius: 0.5 };
    world.spawn((
        PhysicalBone3d::new(listener_rig, shape),
        Transform::from_xyz(0.0, 0.0, -1.0),
    ));
    // Skeleton joints can be in a different hierarchy than the component owning the ragdoll.
    let source_rig = world
        .spawn((Ragdoll3d::default(), Transform::IDENTITY))
        .id();
    let source_bone = world
        .spawn((
            PhysicalBone3d::new(source_rig, shape),
            Transform::from_xyz(0.0, 0.0, -5.0),
        ))
        .id();
    let emitter = world
        .spawn((
            SpatialAudio3d::default(),
            AudioOcclusion3d {
                smoothing_speed: 0.0,
                ..Default::default()
            },
            AudioOcclusionProbe3d::default(),
            Transform::from_xyz(0.0, 0.0, -1.0),
            ChildOf(source_bone),
        ))
        .id();

    for (ignore_source_body, ignore_listener_body, expected) in
        [(true, true, 0.0), (false, true, 1.0), (true, false, 1.0)]
    {
        *app.world_mut()
            .unwrap()
            .get_mut::<AudioOcclusionProbe3d>(emitter)
            .unwrap() = AudioOcclusionProbe3d {
            ignore_source_body,
            ignore_listener_body,
            ..Default::default()
        };
        app.step_fixed(STEP).unwrap();
        assert_eq!(factor(&app, emitter), expected);
    }

    let world = app.world_mut().unwrap();
    *world.get_mut::<AudioOcclusionProbe3d>(emitter).unwrap() = AudioOcclusionProbe3d::default();
    let other_rig = world
        .spawn((Ragdoll3d::default(), Transform::IDENTITY))
        .id();
    world.spawn((
        PhysicalBone3d::new(other_rig, shape),
        Transform::from_xyz(0.0, 0.0, -3.0),
    ));
    app.step_fixed(STEP).unwrap();
    assert_eq!(factor(&app, emitter), 1.0);
}

#[test]
fn realtime_occlusion_walks_past_a_disabled_relay_with_a_committed_body() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let clip = add_tone(world);
    world.spawn((AudioListener3d, Transform::IDENTITY));
    let body = world
        .spawn((
            Transform::from_xyz(0.0, 0.0, -6.0),
            Collider3d::Sphere { radius: 0.5 },
        ))
        .id();
    let relay = world
        .spawn((
            Transform::from_xyz(2.0, 0.0, 0.0),
            Collider3d::Sphere { radius: 0.5 },
            ChildOf(body),
        ))
        .id();
    let emitter = world
        .spawn((
            AudioPlayer::new(clip).with_clock_mode(AudioClockMode::Realtime),
            SpatialAudio3d::default(),
            AudioOcclusion3d {
                smoothing_speed: 0.0,
                ..Default::default()
            },
            Transform::from_xyz(-2.0, 0.0, 0.0),
            ChildOf(relay),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.update_with_delta(Duration::ZERO)
            .unwrap()
            .status
            .fixed_steps,
        0
    );
    assert_eq!(factor(&app, emitter), 1.0);

    let world = app.world_mut().unwrap();
    world.entity_mut(relay).insert(Disabled);
    world.resource_mut::<RuntimeTimeSettings>().set_paused(true);
    assert_eq!(app.update_with_delta(STEP).unwrap().status.fixed_steps, 0);
    assert!(
        app.world()
            .resource::<PhysicsWorld3d>()
            .body_pose(relay)
            .is_some()
    );
    assert_eq!(factor(&app, emitter), 0.0);
    assert_eq!(playback(&app, emitter).1, 20_000.0);
}

#[cfg(feature = "integration-tests")]
#[test]
fn occlusion_finds_the_motor_owner_past_a_nearer_body_outside_the_rig() {
    let mut app = app();
    app.add_plugins(Ragdoll3dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    world.spawn((AudioListener3d, Transform::IDENTITY));
    let shape = Collider3d::Sphere { radius: 0.5 };
    let motor = world
        .spawn((
            CharacterMotor3d::default(),
            CharacterController3d::new(&shape, Default::default()).unwrap(),
        ))
        .id();
    let rig = world
        .spawn((Ragdoll3d::default(), Transform::IDENTITY, ChildOf(motor)))
        .id();
    let body = world
        .spawn((
            shape.clone(),
            Transform::from_xyz(0.0, 0.0, -6.0),
            ChildOf(motor),
        ))
        .id();
    let emitter = world
        .spawn((
            SpatialAudio3d::default(),
            AudioOcclusion3d {
                smoothing_speed: 0.0,
                ..Default::default()
            },
            Transform::IDENTITY,
            ChildOf(body),
        ))
        .id();
    world.spawn((
        PhysicalBone3d::new(rig, PhysicalBoneShape3d::Sphere { radius: 0.5 }),
        Transform::from_xyz(0.0, 0.0, -4.0),
        ChildOf(rig),
    ));
    app.step_fixed(STEP).unwrap();
    assert_eq!(factor(&app, emitter), 0.0);

    app.world_mut()
        .unwrap()
        .spawn((shape, Transform::from_xyz(0.0, 0.0, -3.0), ChildOf(motor)));
    app.step_fixed(STEP).unwrap();
    assert_eq!(factor(&app, emitter), 1.0);
}

#[cfg(feature = "integration-tests")]
#[test]
fn occlusion_keeps_rigs_under_a_shared_static_body_separate() {
    let mut app = app();
    app.add_plugins(Ragdoll3dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    world.spawn((AudioListener3d, Transform::IDENTITY));
    let scene_owner = world.spawn_empty().id();
    let scene = world
        .spawn((RigidBody3d::Static, PhysicsBodyOwner3d(scene_owner)))
        .id();
    let source = world
        .spawn((Ragdoll3d::default(), Transform::IDENTITY, ChildOf(scene)))
        .id();
    let shape = PhysicalBoneShape3d::Sphere { radius: 0.5 };
    world.spawn((
        PhysicalBone3d::new(source, shape),
        Transform::from_xyz(0.0, 0.0, -5.0),
        ChildOf(source),
    ));
    let emitter = world
        .spawn((
            SpatialAudio3d::default(),
            AudioOcclusion3d {
                smoothing_speed: 0.0,
                ..Default::default()
            },
            Transform::from_xyz(0.0, 0.0, -6.0),
            ChildOf(source),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    assert!(
        app.world()
            .resource::<PhysicsWorld3d>()
            .body_pose(scene)
            .is_some()
    );
    assert_eq!(factor(&app, emitter), 0.0);

    let world = app.world_mut().unwrap();
    let other = world
        .spawn((Ragdoll3d::default(), Transform::IDENTITY, ChildOf(scene)))
        .id();
    world.spawn((
        PhysicalBone3d::new(other, shape),
        Transform::from_xyz(0.0, 0.0, -3.0),
        ChildOf(other),
    ));
    app.step_fixed(STEP).unwrap();
    assert_eq!(factor(&app, emitter), 1.0);
}

#[test]
fn rollback_to_clear_tick_evicts_stale_high_frequency_occlusion_cache() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let clip = add_tone(world);
    world.spawn((AudioListener3d, Transform::IDENTITY));
    let wall = world
        .spawn((
            AudioAcousticMaterial3d::GLASS,
            Transform::from_xyz(8.0, 0.0, -3.0),
            Collider3d::Cuboid {
                half_extents: Vec3::new(2.0, 2.0, 0.2),
            },
        ))
        .id();
    let emitter = world
        .spawn((
            AudioPlayer::new(clip).with_looping(true),
            SpatialAudio3d::default(),
            AudioOcclusion3d {
                smoothing_speed: 0.0,
                ..Default::default()
            },
            Transform::from_xyz(0.0, 0.0, -6.0),
        ))
        .id();

    app.step_fixed(STEP).unwrap();
    assert_eq!(factor(&app, emitter), 0.0);
    assert_eq!(playback(&app, emitter).1, 20_000.0);
    let clear_checkpoint = app.capture_fixed_timeline().unwrap();

    // Move a frequency-selective glass wall (transmission=0.65, high_frequency_transmission=0.35)
    // between listener and emitter so AcousticCache::high diverges from occlusion_factor.
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(wall)
        .unwrap()
        .translation
        .x = 0.0;
    app.step_fixed(STEP).unwrap();
    let low_factor = 1.0 - AudioAcousticMaterial3d::GLASS.transmission();
    let high_factor = 1.0 - AudioAcousticMaterial3d::GLASS.high_frequency_transmission();
    assert!((factor(&app, emitter) - low_factor).abs() < 1e-6);
    let expected_high_cutoff =
        20_000.0_f64 * (1_000.0_f64 / 20_000.0_f64).powf(f64::from(high_factor));
    let expected_low_cutoff =
        20_000.0_f64 * (1_000.0_f64 / 20_000.0_f64).powf(f64::from(low_factor));
    let occluded_cutoff = playback(&app, emitter).1;
    assert!(
        (f64::from(occluded_cutoff) - expected_high_cutoff).abs() < 0.05,
        "occluded cutoff {occluded_cutoff} != {expected_high_cutoff}"
    );
    assert!(f64::from(occluded_cutoff) < expected_low_cutoff - 1_000.0);

    // Roll back to the clear tick and exhaust the fixed ray budget so the emitter is deferred:
    // if AcousticCache::high was not evicted on rollback, stale high-frequency muffling would persist.
    app.restore_fixed_timeline(&clear_checkpoint).unwrap();
    assert_eq!(factor(&app, emitter), 0.0);
    app.world_mut()
        .unwrap()
        .resource_mut::<AudioAcousticBudget>()
        .gameplay_rays_per_tick = 0;
    app.step_fixed(STEP).unwrap();
    assert_eq!(factor(&app, emitter), 0.0);
    assert_eq!(playback(&app, emitter).1, 20_000.0);
}

#[test]
fn rollback_evicts_post_checkpoint_gameplay_sfx_and_preserves_untouched_realtime_cache() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let clip = add_tone(world);
    world.spawn((AudioListener3d, Transform::IDENTITY));
    world.spawn((
        AudioAcousticMaterial3d::GLASS,
        Transform::from_xyz(0.0, 0.0, 3.0),
        Collider3d::Cuboid {
            half_extents: Vec3::new(2.0, 2.0, 0.2),
        },
    ));
    let realtime = world
        .spawn((
            AudioPlayer::new(clip)
                .with_looping(true)
                .with_clock_mode(AudioClockMode::Realtime),
            SpatialAudio3d::default(),
            AudioOcclusion3d {
                smoothing_speed: 0.0,
                ..Default::default()
            },
            Transform::from_xyz(0.0, 0.0, 6.0),
        ))
        .id();
    let wall = world
        .spawn((
            AudioAcousticMaterial3d::GLASS,
            Transform::from_xyz(8.0, 0.0, -3.0),
            Collider3d::Cuboid {
                half_extents: Vec3::new(2.0, 2.0, 0.2),
            },
        ))
        .id();

    app.step_fixed(STEP).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    let high_factor = 1.0 - AudioAcousticMaterial3d::GLASS.high_frequency_transmission();
    let expected_high_cutoff =
        20_000.0_f64 * (1_000.0_f64 / 20_000.0_f64).powf(f64::from(high_factor));
    assert!((f64::from(playback(&app, realtime).1) - expected_high_cutoff).abs() < 0.05);
    let checkpoint = app.capture_fixed_timeline().unwrap();

    // Move the glass wall in front of a newly spawned non-looping spatial gameplay SFX so
    // AcousticCache::high records a post-checkpoint entry for a non-virtualizing gameplay player.
    let post_sfx = {
        let world = app.world_mut().unwrap();
        world.get_mut::<Transform>(wall).unwrap().translation.x = 0.0;
        world
            .spawn((
                AudioPlayer::new(clip),
                SpatialAudio3d::default(),
                AudioOcclusion3d {
                    smoothing_speed: 0.0,
                    ..Default::default()
                },
                Transform::from_xyz(0.0, 0.0, -6.0),
            ))
            .id()
    };
    app.step_fixed(STEP).unwrap();
    assert!((f64::from(playback(&app, post_sfx).1) - expected_high_cutoff).abs() < 0.05);

    // Roll back, re-enable occlusion on the surviving post-checkpoint SFX with zero ray budget:
    // its stale high-frequency cache entry must be gone, while the untouched Realtime emitter keeps its own.
    app.restore_fixed_timeline(&checkpoint).unwrap();
    {
        let world = app.world_mut().unwrap();
        world.entity_mut(post_sfx).insert((
            SpatialAudio3d::default(),
            AudioOcclusion3d {
                smoothing_speed: 0.0,
                ..Default::default()
            },
        ));
        let mut budget = world.resource_mut::<AudioAcousticBudget>();
        budget.gameplay_rays_per_tick = 0;
        budget.realtime_rays_per_frame = 0;
    }
    app.step_fixed(STEP).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(factor(&app, post_sfx), 0.0);
    assert_eq!(playback(&app, post_sfx).1, 20_000.0);
    assert!((f64::from(playback(&app, realtime).1) - expected_high_cutoff).abs() < 0.05);
}
