use std::{num::NonZeroU32, time::Duration};

use nara_app::{App, CoreStage, FixedTime, FixedUpdateSet, RealTime, RuntimeTimeSettings};
use nara_asset::{Assets, Handle, allocate_anonymous_handle};
use nara_audio::{
    AudioClip, AudioClockMode, AudioListener3d, AudioMixer, AudioPlayback, AudioPlayer,
    AudioPlugin, SpatialAudio3d, setup_audio, update_audio_players,
};
use nara_ecs::{Component, Entity, IntoScheduleConfigs, World};
use nara_scene::{
    FloatingOrigin3d, WorldOriginOffset3d, WorldOriginRebaseSet,
    spatial::{ChildOf, GlobalTransform, OriginExempt, SpatialPlugin, SpatialSet, Transform},
};

const TICK: Duration = Duration::from_millis(20);
const SAMPLE_RATE: u32 = 48_000;
const PROBE_WINDOW: Duration = Duration::from_millis(100);
const SOUND_SPEED: f64 = 343.0;

#[test]
fn gameplay_doppler_drops_paused_motion_but_tracks_explicit_steps() {
    for driver in [Driver::Plugin, Driver::Direct(CoreStage::FixedUpdate)] {
        let mut scene = DopplerScene::new(driver);
        let emitter = scene.emitter(AudioClockMode::Gameplay, 25.0);
        scene.app.step_fixed(TICK).unwrap();

        scene
            .world()
            .resource_mut::<RuntimeTimeSettings>()
            .set_paused(true);
        let paused = scene.app.update_with_delta(TICK * 5).unwrap();
        assert!(paused.status.simulation_paused);
        assert_eq!(paused.status.fixed_steps, 0);
        scene.move_z(emitter, 23.0);

        scene.app.step_fixed(TICK).unwrap();
        scene.assert_rates(&[(emitter, 1.0)]);

        scene.move_z(emitter, 22.0);
        scene.app.step_fixed(TICK).unwrap();
        scene.assert_rates(&[(emitter, pitch_ratio(0.0, 50.0))]);
    }
}

#[test]
fn realtime_doppler_spans_multiple_exact_fixed_calls() {
    let mut scene = DopplerScene::new(Driver::Plugin);
    let emitter = scene.emitter(AudioClockMode::Realtime, 25.0);
    scene.app.update_with_delta(TICK).unwrap();

    scene.app.step_fixed(Duration::from_millis(30)).unwrap();
    scene
        .app
        .step_fixed_batch(TICK, NonZeroU32::new(2).unwrap())
        .unwrap();
    scene.move_z(emitter, 16.0);
    scene.app.update_with_delta(TICK).unwrap();
    let real = scene.app.world().resource::<RealTime>();
    assert_eq!(real.elapsed, Duration::from_millis(110));
    assert_eq!(real.delta, TICK);
    scene.assert_rates(&[(emitter, pitch_ratio(0.0, 100.0))]);

    scene.app.step_fixed(TICK).unwrap();
    scene.app.step_fixed(TICK).unwrap();
    scene.move_z(emitter, 14.0);
    scene.app.update_with_delta(Duration::ZERO).unwrap();
    assert!(scene.app.world().resource::<RealTime>().delta.is_zero());
    scene.assert_rates(&[(emitter, pitch_ratio(0.0, 50.0))]);
}

#[test]
fn direct_and_plugin_updates_use_both_clocks_without_taking_over_host_transport() {
    for driver in [Driver::Plugin, Driver::Direct(CoreStage::Last)] {
        let mut scene = DopplerScene::new(driver);
        scene
            .world()
            .resource_mut::<RuntimeTimeSettings>()
            .set_time_scale(0.5)
            .unwrap();
        let gameplay = scene.emitter(AudioClockMode::Gameplay, 25.0);
        let realtime = scene.emitter(AudioClockMode::Realtime, 25.0);
        scene.app.update_with_delta(TICK * 2).unwrap();
        let start = [gameplay, realtime].map(|entity| scene.position(entity));

        scene.move_z(scene.listener, 1.0);
        scene.move_z(gameplay, 24.0);
        scene.move_z(realtime, 24.0);
        scene.app.update_with_delta(TICK * 2).unwrap();
        let now = [gameplay, realtime].map(|entity| scene.position(entity));
        if matches!(driver, Driver::Direct(_)) {
            assert_eq!(now, start);
        } else {
            assert!(now.into_iter().zip(start).all(|(now, start)| now > start));
        }
        scene.assert_rates(&[
            (gameplay, pitch_ratio(50.0, 50.0)),
            (realtime, pitch_ratio(25.0, 25.0)),
        ]);
    }
}

#[test]
fn direct_realtime_doppler_reseeds_when_elapsed_stalls_or_rewinds() {
    let mut scene = DopplerScene::new(Driver::Direct(CoreStage::Last));
    let emitter = scene.emitter(AudioClockMode::Realtime, 25.0);
    scene.app.update_with_delta(Duration::ZERO).unwrap();
    scene.move_z(emitter, 24.0);
    scene.app.update_with_delta(TICK).unwrap();
    scene.assert_rates(&[(emitter, pitch_ratio(0.0, 50.0))]);

    scene.move_z(emitter, 23.0);
    scene.app.update_with_delta(Duration::ZERO).unwrap();
    scene.assert_rates(&[(emitter, 1.0)]);
    scene.move_z(emitter, 22.0);
    scene.app.update_with_delta(TICK).unwrap();
    scene.assert_rates(&[(emitter, pitch_ratio(0.0, 50.0))]);

    *scene.world().resource_mut::<RealTime>() = RealTime::default();
    scene.move_z(emitter, 21.0);
    scene.app.update_with_delta(Duration::ZERO).unwrap();
    scene.assert_rates(&[(emitter, 1.0)]);
    scene.move_z(emitter, 20.0);
    scene.app.update_with_delta(TICK).unwrap();
    scene.assert_rates(&[(emitter, pitch_ratio(0.0, 50.0))]);
}

#[derive(Component)]
struct OutsideAudioQueries;

#[test]
fn rebase_corrects_retained_samples_of_custom_disabled_children() {
    let tick = Duration::from_millis(1);
    use AudioClockMode::{Gameplay, Realtime};
    for (driver, clock) in [
        (Driver::Plugin, Gameplay),
        (Driver::Direct(CoreStage::FixedUpdate), Gameplay),
        (Driver::Plugin, Realtime),
        (Driver::Direct(CoreStage::Last), Realtime),
    ] {
        let mut scene = DopplerScene::new(driver);
        scene
            .world()
            .register_disabling_component::<OutsideAudioQueries>();
        scene.move_z(scene.listener, 49_990.0);
        let parent = scene
            .world()
            .spawn(Transform::from_xyz(0.0, 0.0, 50_000.0))
            .id();
        let stationary = scene.emitter(clock, 0.0018);
        let moving = scene.emitter(clock, 8.0);
        for child in [stationary, moving] {
            scene.world().entity_mut(child).insert(ChildOf(parent));
        }
        match clock {
            Gameplay => scene.app.step_fixed(tick).unwrap(),
            Realtime => scene.app.update_with_delta(tick).unwrap(),
        };
        assert_eq!(scene.global_z(stationary), 50_000.0);

        for entity in [parent, stationary, moving] {
            scene.world().entity_mut(entity).insert(OutsideAudioQueries);
        }
        scene.move_z(moving, 7.875);
        scene
            .world()
            .spawn((FloatingOrigin3d, Transform::from_xyz(0.0, 0.0, 50_000.0)));
        let rebase = match clock {
            Gameplay => scene.app.update_with_delta(Duration::ZERO).unwrap(),
            Realtime => scene.app.step_fixed(tick).unwrap(),
        };
        assert_eq!(rebase.status.fixed_steps, u32::from(clock == Realtime));
        assert_eq!(
            scene
                .app
                .world()
                .resource::<WorldOriginOffset3d>()
                .generation,
            1
        );
        assert_eq!(scene.global_z(stationary), 0.0018);
        assert_eq!(scene.global_z(moving), 7.875);
        for entity in [parent, stationary, moving] {
            scene
                .world()
                .entity_mut(entity)
                .remove::<OutsideAudioQueries>();
        }
        match clock {
            Gameplay => scene.app.step_fixed(tick).unwrap(),
            Realtime => scene.app.update_with_delta(Duration::ZERO).unwrap(),
        };
        scene.assert_rates(&[(stationary, 1.0), (moving, pitch_ratio(0.0, 125.0))]);
    }
}

#[derive(Clone, Copy)]
enum Driver {
    Plugin,
    Direct(CoreStage),
}

#[test]
fn rebase_preserves_doppler_history_in_exempt_domains() {
    use AudioClockMode::{Gameplay, Realtime};

    let tick = Duration::from_millis(1);
    for (driver, clock) in [
        (Driver::Plugin, Gameplay),
        (Driver::Direct(CoreStage::FixedUpdate), Gameplay),
        (Driver::Plugin, Realtime),
        (Driver::Direct(CoreStage::Last), Realtime),
    ] {
        let mut scene = DopplerScene::new(driver);
        scene
            .world()
            .register_disabling_component::<OutsideAudioQueries>();
        let parent = scene
            .world()
            .spawn((OriginExempt, Transform::from_xyz(0.0, 0.0, 50_000.0)))
            .id();
        let stationary = scene.emitter(clock, 0.0018);
        let moving = scene.emitter(clock, 8.0);
        scene.move_z(scene.listener, -10.0);
        for child in [scene.listener, stationary, moving] {
            scene.world().entity_mut(child).insert(ChildOf(parent));
        }
        match clock {
            Gameplay => scene.app.step_fixed(tick).unwrap(),
            Realtime => scene.app.update_with_delta(tick).unwrap(),
        };
        for entity in [parent, scene.listener, stationary, moving] {
            scene.world().entity_mut(entity).insert(OutsideAudioQueries);
        }
        scene.move_z(moving, 7.875);
        scene
            .world()
            .spawn((FloatingOrigin3d, Transform::from_xyz(0.0, 0.0, 50_000.0)));
        match clock {
            Gameplay => scene.app.update_with_delta(Duration::ZERO).unwrap(),
            Realtime => scene.app.step_fixed(tick).unwrap(),
        };
        assert_eq!(
            scene
                .app
                .world()
                .resource::<WorldOriginOffset3d>()
                .generation,
            1
        );
        assert_eq!(scene.global_z(stationary), 50_000.0);
        assert_eq!(scene.global_z(moving), 50_007.875);
        for entity in [parent, scene.listener, stationary, moving] {
            scene
                .world()
                .entity_mut(entity)
                .remove::<OutsideAudioQueries>();
        }
        match clock {
            Gameplay => scene.app.step_fixed(tick).unwrap(),
            Realtime => scene.app.update_with_delta(Duration::ZERO).unwrap(),
        };
        scene.assert_rates(&[(stationary, 1.0), (moving, pitch_ratio(0.0, 125.0))]);
    }
}

#[test]
fn unified_audio_spatial_schedules_have_no_ambiguities() {
    use nara_app::StartupStage;
    use nara_ecs::bevy_ecs::schedule::{LogLevel, ScheduleBuildSettings};
    use nara_scene::WorldOriginRebase;

    let mut scene = DopplerScene::new(Driver::Plugin);
    let strict = ScheduleBuildSettings {
        ambiguity_detection: LogLevel::Error,
        ..Default::default()
    };
    scene
        .app
        .set_schedule_build_settings(StartupStage::Scene, strict.clone())
        .unwrap();
    scene
        .app
        .set_schedule_build_settings(WorldOriginRebase, strict.clone())
        .unwrap();
    for stage in [
        CoreStage::FixedUpdate,
        CoreStage::PostUpdate,
        CoreStage::Extract,
        CoreStage::Last,
    ] {
        scene
            .app
            .set_schedule_build_settings(stage, strict.clone())
            .unwrap();
        let report = scene.app.inspect_schedule(stage).unwrap();
        assert!(report.ambiguities.is_empty(), "{report:#?}");
    }
    for report in [
        scene.app.inspect_schedule(StartupStage::Scene).unwrap(),
        scene.app.inspect_schedule(WorldOriginRebase).unwrap(),
    ] {
        assert!(report.ambiguities.is_empty(), "{report:#?}");
    }
    scene
        .world()
        .spawn((FloatingOrigin3d, Transform::from_xyz(4096.0, 0.0, 0.0)));
    scene.app.update_with_delta(TICK).unwrap();
    scene.app.step_fixed(TICK).unwrap();
    assert_eq!(
        scene
            .app
            .world()
            .resource::<WorldOriginOffset3d>()
            .generation,
        1
    );
}

struct DopplerScene {
    app: App,
    listener: Entity,
    clip: Handle<AudioClip>,
}

impl DopplerScene {
    fn new(driver: Driver) -> Self {
        let mut app = App::new();
        app.add_plugin(SpatialPlugin).unwrap();
        match driver {
            Driver::Plugin => {
                app.add_plugin(AudioPlugin::mock()).unwrap();
            }
            Driver::Direct(stage) => {
                setup_audio(app.world_mut().unwrap(), AudioMixer::mock().unwrap());
                if stage == CoreStage::FixedUpdate {
                    app.add_systems(
                        stage,
                        update_audio_players
                            .after(SpatialSet::PostRebaseRefresh)
                            .after(WorldOriginRebaseSet)
                            .in_set(FixedUpdateSet::Finalize),
                    )
                    .unwrap();
                } else {
                    app.add_systems(stage, update_audio_players).unwrap();
                }
            }
        }
        let world = app.world_mut().unwrap();
        world.insert_resource(FixedTime::new(TICK).unwrap());
        let clip = allocate_anonymous_handle().unwrap();
        world
            .resource_mut::<Assets<AudioClip>>()
            .insert(clip, silent_clip());
        let listener = world.spawn((AudioListener3d, Transform::default())).id();
        Self {
            app,
            listener,
            clip,
        }
    }

    fn world(&mut self) -> &mut World {
        self.app.world_mut().unwrap()
    }

    fn emitter(&mut self, clock: AudioClockMode, z: f32) -> Entity {
        let player = AudioPlayer::new(self.clip).with_clock_mode(clock);
        self.world()
            .spawn((
                player,
                SpatialAudio3d {
                    doppler_factor: 1.0,
                    ..SpatialAudio3d::default()
                },
                Transform::from_xyz(0.0, 0.0, z),
            ))
            .id()
    }

    fn move_z(&mut self, entity: Entity, z: f32) {
        self.world()
            .get_mut::<Transform>(entity)
            .unwrap()
            .translation
            .z = z;
    }

    fn global_z(&self, entity: Entity) -> f32 {
        self.app
            .world()
            .get::<GlobalTransform>(entity)
            .unwrap()
            .translation()
            .z
    }

    fn position(&self, entity: Entity) -> Duration {
        self.app
            .world()
            .get::<AudioPlayback>(entity)
            .unwrap()
            .position()
            .unwrap()
    }

    fn assert_rates(&mut self, expected: &[(Entity, f64)]) {
        self.world().resource_mut::<AudioMixer>().advance_mock(TICK);
        let starts: Vec<_> = expected
            .iter()
            .map(|&(entity, _)| self.position(entity))
            .collect();
        self.world()
            .resource_mut::<AudioMixer>()
            .advance_mock(PROBE_WINDOW);
        for (&(entity, ratio), start) in expected.iter().zip(starts) {
            let advanced = (self.position(entity) - start).as_secs_f64();
            let target = PROBE_WINDOW.as_secs_f64() * ratio;
            assert!(
                (advanced - target).abs() < 2.0 / f64::from(SAMPLE_RATE),
                "{entity:?} advanced {advanced}s, expected {target}s (rate {ratio})"
            );
        }
    }
}

fn pitch_ratio(listener_toward: f64, emitter_toward: f64) -> f64 {
    (SOUND_SPEED + listener_toward) / (SOUND_SPEED - emitter_toward)
}

fn silent_clip() -> AudioClip {
    let bytes = SAMPLE_RATE * 4 * 2;
    let mut wav = b"RIFF".to_vec();
    wav.extend_from_slice(&(36 + bytes).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    wav.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    wav.extend_from_slice(&(SAMPLE_RATE * 2).to_le_bytes());
    wav.extend_from_slice(b"\x02\0\x10\0data");
    wav.extend_from_slice(&bytes.to_le_bytes());
    wav.resize(44 + bytes as usize, 0);
    AudioClip::from_bytes(wav).unwrap()
}
