use std::time::Duration;

use nara_app::App;
use nara_asset::{Assets, allocate_anonymous_handle};
use nara_audio::{
    AudioBusId, AudioClip, AudioDopplerSettings, AudioListener3d, AudioMixer, AudioPlayback,
    AudioPlayer, AudioPlugin, AudioReverbZone3d, AudioSendId, AudioVelocity3d, ReverbSendConfig,
    SendPoolConfig, SpatialAudio3d,
};
use nara_core::Vec3;
use nara_ecs::{Entity, Mut, World};
use nara_reflect::{ComponentSchemaCatalog, Schema};
use nara_scene::{
    authoring::{SceneDocument, builtin_component_schemas},
    cook::cook_flattened_scene,
    cooked::{CookedRegistry, CookedScene},
    spatial::{ChildOf, SpatialPlugin, Transform, Visibility},
};

const BLOCK: Duration = Duration::from_millis(1);
const PITCH_WINDOW: Duration = Duration::from_millis(100);
const SAMPLE_RATE: u32 = 48_000;
const SILENCE: f32 = 1.0e-6;

#[test]
fn reverb_zone_follows_listener_and_emitter_with_a_smoothed_send() {
    let mut scene = MockScene::new(-20.0, 20.0);
    scene.add_send("room", 1.0);
    let zone = scene.spawn_zone("room", 0.5, 0);
    assert_silent(scene.probe());

    scene.move_to(scene.listener, -1.0);
    let entering = scene.probe();
    let early = scene.probe();
    scene.settle();
    let inside = scene.probe();
    assert!(inside > 0.001, "room tail peak {inside}");
    assert!(
        entering < early && early < inside * 0.25,
        "{entering} -> {early} -> {inside}"
    );
    assert!(
        entering > SILENCE && entering < inside * 0.25,
        "entering {entering}, settled {inside}"
    );

    scene.move_to(scene.listener, -4.0);
    scene.settle();
    let midpoint = scene.probe();
    assert_scaled(midpoint, inside, 0.5);

    scene.move_to(scene.listener, -6.0);
    let exiting = scene.probe();
    assert!(exiting > midpoint * 0.75 && exiting <= midpoint * 1.01);
    scene.settle();
    assert_silent(scene.probe());
    scene.move_to(scene.listener, -20.0);
    assert_silent(scene.probe());

    scene.move_to(scene.emitter, 1.0);
    scene.settle();
    assert_scaled(scene.probe(), inside, 1.0);
    scene
        .world()
        .get_mut::<AudioReverbZone3d>(zone)
        .unwrap()
        .enabled = false;
    scene.settle();
    assert_silent(scene.probe());
}

#[test]
fn visible_configured_zones_resolve_priority_and_blend_with_a_gain_cap() {
    let mut scene = MockScene::new(0.0, 20.0);
    scene.add_send("room", 1.0);
    scene.add_send("loft", 0.25);
    scene.spawn_zone("room", 0.8, 0);
    scene.settle();
    let room = scene.probe();
    assert!(room > 0.001);

    let loft = scene.spawn_zone("loft", 0.4, 1);
    let parent = scene.world().spawn(Transform::default()).id();
    scene.world().entity_mut(loft).insert(ChildOf(parent));
    scene.spawn_zone("missing", 1.0, i32::MAX);
    scene.settle();
    assert_scaled(scene.probe(), room, 0.125);

    scene
        .world()
        .get_mut::<AudioReverbZone3d>(loft)
        .unwrap()
        .priority = 0;
    scene.spawn_zone("room", 0.1, 0);
    scene.settle();
    // The stronger room route wins within its return. Both weights are divided by 1.2.
    assert_scaled(scene.probe(), room, (0.8 + 0.4 * 0.25) / 1.2 / 0.8);

    scene.world().entity_mut(parent).insert(Visibility::Hidden);
    scene.settle();
    assert_scaled(scene.probe(), room, 1.0);

    let mut mixer = scene.mixer();
    mixer.play_one_shot(&pulse(), &AudioBusId::SFX).unwrap();
    assert_silent(measure_tail(&mut mixer));
}

#[test]
fn reusing_a_send_slot_drops_previously_submitted_voice_routes() {
    let mut scene = MockScene::new(0.0, 20.0);
    scene
        .world()
        .insert_resource(AudioMixer::mock_with_send_pool(SendPoolConfig { capacity: 1 }).unwrap());
    scene.add_send("room", 1.0);
    let zone = scene.spawn_zone("room", 0.5, 0);
    scene.settle();
    assert!(scene.probe() > 0.001);

    scene.queue_pulse();
    {
        let mut mixer = scene.mixer();
        mixer.remove_reverb_send(&AudioSendId::new("room")).unwrap();
        mixer
            .add_reverb_send(AudioSendId::new("loft"), ReverbSendConfig::default())
            .unwrap();
        assert_silent(measure_tail(&mut mixer));
    }

    scene
        .world()
        .get_mut::<AudioReverbZone3d>(zone)
        .unwrap()
        .send_track = "loft".into();
    scene.settle();
    assert!(scene.probe() > 0.001);
}

#[test]
fn doppler_uses_both_radial_velocities_and_preserves_the_opt_out_rate() {
    let mut scene = MockScene::new(0.0, 10.0);
    scene.velocity(scene.emitter, -Vec3::Z * 98.0);
    assert_eq!(scene.pitch_advance(), PITCH_WINDOW);

    scene.set_doppler_factor(1.0);
    assert_pitch(scene.pitch_advance(), 343.0 / (343.0 - 98.0));
    scene.velocity(scene.emitter, Vec3::Z * 147.0);
    assert_pitch(scene.pitch_advance(), 343.0 / (343.0 + 147.0));

    scene.set_doppler_factor(0.5);
    scene.velocity(scene.listener, Vec3::Z * 98.0);
    scene.velocity(scene.emitter, -Vec3::Z * 98.0);
    assert_pitch(scene.pitch_advance(), (343.0 + 49.0) / (343.0 - 49.0));

    scene.velocity(scene.listener, Vec3::X * 100.0);
    let emitter = scene.emitter;
    scene
        .world()
        .entity_mut(emitter)
        .remove::<AudioVelocity3d>();
    assert_eq!(scene.pitch_advance(), PITCH_WINDOW);

    scene.set_doppler_factor(0.0);
    scene.velocity(scene.emitter, -Vec3::Z * 1_000.0);
    scene.world().get_mut::<AudioPlayer>(emitter).unwrap().pitch = 1.25;
    assert_eq!(scene.pitch_advance(), Duration::from_millis(125));
}

#[test]
fn doppler_bounds_supersonic_motion_and_ignores_nonfinite_inputs() {
    let mut scene = MockScene::new(0.0, 10.0);
    scene.set_doppler_factor(1.0);
    *scene.world().resource_mut::<AudioDopplerSettings>() = AudioDopplerSettings {
        speed_of_sound: 100.0,
        min_pitch_ratio: 0.75,
        max_pitch_ratio: 1.5,
    };
    scene.velocity(scene.emitter, -Vec3::Z * 100.0);
    assert_pitch(scene.pitch_advance(), 1.5);
    scene.velocity(scene.emitter, Vec3::Z * f32::MAX);
    assert_pitch(scene.pitch_advance(), 0.75);
    scene.velocity(scene.emitter, Vec3::splat(f32::NAN));
    scene.velocity(scene.listener, Vec3::splat(f32::INFINITY));
    assert_eq!(scene.pitch_advance(), PITCH_WINDOW);

    *scene.world().resource_mut::<AudioDopplerSettings>() = AudioDopplerSettings {
        speed_of_sound: f32::NAN,
        min_pitch_ratio: f32::NEG_INFINITY,
        max_pitch_ratio: f32::INFINITY,
    };
    scene.velocity(scene.emitter, -Vec3::Z * f32::MAX);
    assert_pitch(scene.pitch_advance(), 2.0);
    for factor in [f32::NAN, f32::INFINITY, -1.0] {
        scene.set_doppler_factor(factor);
        assert_eq!(scene.pitch_advance(), PITCH_WINDOW);
    }
}

#[test]
fn spatial_audio_schemas_round_trip_through_ron_and_cooked_scenes() {
    let source = r#"Scene(
        version: 1,
        id: "0193b100-1111-7000-8000-000000000001",
        entities: [(
            id: "0193b100-1111-7000-8000-000000000002",
            name: "Hall",
            components: {
                "nara.AudioReverbZone3d": (send_track: "hall", inner_radius: 3.0,
                    outer_radius: 12.0, wet_level: 0.75, priority: -3, enabled: false),
                "nara.AudioVelocity3d": (1.0, -2.0, 3.0),
                "nara.SpatialAudio3d": (doppler_factor: 0.25),
            },
        )],
    )"#;
    let zone = AudioReverbZone3d {
        send_track: "hall".into(),
        inner_radius: 3.0,
        outer_radius: 12.0,
        wet_level: 0.75,
        priority: -3,
        enabled: false,
    };
    let velocity = AudioVelocity3d(Vec3::new(1.0, -2.0, 3.0));
    let spatial = SpatialAudio3d {
        doppler_factor: 0.25,
        ..Default::default()
    };
    let schemas = builtin_component_schemas().unwrap();
    for (id, initial) in [
        (
            AudioReverbZone3d::COMPONENT_ID,
            AudioReverbZone3d::default().encode_component().unwrap(),
        ),
        (
            AudioVelocity3d::COMPONENT_ID,
            AudioVelocity3d::default().encode_component().unwrap(),
        ),
        (
            SpatialAudio3d::COMPONENT_ID,
            SpatialAudio3d::default().encode_component().unwrap(),
        ),
    ] {
        let schema = schemas
            .iter()
            .find(|schema| schema.id().as_str() == id)
            .unwrap();
        assert_eq!(schema.version().get(), 1);
        assert_eq!(schema.authoring_initial_value(), Some(&initial));
    }

    let document = SceneDocument::parse(source).unwrap();
    assert_eq!(
        SceneDocument::parse(&document.to_ron().unwrap()).unwrap(),
        document
    );
    assert!(
        SceneDocument::parse(&source.replace("outer_radius: 12.0", "outer_radius: 3.0")).is_err()
    );
    assert!(
        SceneDocument::parse(&source.replace("doppler_factor: 0.25", "doppler_factor: -1.0"))
            .is_err()
    );
    let row = &document.entities[0];
    assert_eq!(
        row.typed::<AudioReverbZone3d>().unwrap(),
        Some(zone.clone())
    );
    assert_eq!(row.typed::<AudioVelocity3d>().unwrap(), Some(velocity));
    assert_eq!(row.typed::<SpatialAudio3d>().unwrap(), Some(spatial));
    let output = cook_flattened_scene(&document, &ComponentSchemaCatalog::default()).unwrap();
    let mut registry = CookedRegistry::new();
    registry.register_builtins().unwrap();
    let mut world = World::new();
    let spawned = CookedScene::parse(&output.bytes)
        .unwrap()
        .instantiate(&mut world, &registry)
        .unwrap();
    let entity = spawned[&row.id];
    assert_eq!(world.get::<AudioReverbZone3d>(entity), Some(&zone));
    assert_eq!(world.get::<AudioVelocity3d>(entity), Some(&velocity));
    assert_eq!(world.get::<SpatialAudio3d>(entity), Some(&spatial));
}

#[cfg(feature = "scene-runtime")]
#[test]
fn scene_plugin_registers_spatial_audio_schemas_for_reflection() {
    let mut app = App::new();
    app.add_plugins((
        nara_reflect::ComponentRegistryPlugin,
        nara_asset::AssetPlugin,
        nara_scene::ScenePlugin,
    ))
    .unwrap();
    let registry = nara_reflect::component_registry(app.world()).unwrap();
    for schema in [
        AudioReverbZone3d::type_schema().unwrap(),
        AudioVelocity3d::type_schema().unwrap(),
        SpatialAudio3d::type_schema().unwrap(),
    ] {
        assert!(registry.components().contains(&schema));
    }
}

struct MockScene {
    app: App,
    emitter: Entity,
    listener: Entity,
}

impl MockScene {
    fn new(listener_z: f32, emitter_z: f32) -> Self {
        let mut app = App::new();
        app.add_plugins((SpatialPlugin, AudioPlugin::mock()))
            .unwrap();
        let world = app.world_mut().unwrap();
        let clip = allocate_anonymous_handle().unwrap();
        world
            .resource_mut::<Assets<AudioClip>>()
            .insert(clip, pulse());
        let listener = world
            .spawn((
                AudioListener3d,
                Transform::from_translation(Vec3::Z * listener_z),
            ))
            .id();
        let emitter = world
            .spawn((
                AudioPlayer::new(clip),
                SpatialAudio3d {
                    min_distance: 100.0,
                    max_distance: 101.0,
                    ..Default::default()
                },
                Transform::from_translation(Vec3::Z * emitter_z),
            ))
            .id();
        world.get_mut::<AudioPlayback>(emitter).unwrap().seek(BLOCK);
        Self {
            app,
            emitter,
            listener,
        }
    }

    fn world(&mut self) -> &mut World {
        self.app.world_mut().unwrap()
    }

    fn mixer(&mut self) -> Mut<'_, AudioMixer> {
        self.world().resource_mut::<AudioMixer>()
    }

    fn move_to(&mut self, entity: Entity, z: f32) {
        self.world()
            .get_mut::<Transform>(entity)
            .unwrap()
            .translation
            .z = z;
    }

    fn velocity(&mut self, entity: Entity, velocity: Vec3) {
        self.world()
            .entity_mut(entity)
            .insert(AudioVelocity3d(velocity));
    }

    fn set_doppler_factor(&mut self, factor: f32) {
        let emitter = self.emitter;
        self.world()
            .get_mut::<SpatialAudio3d>(emitter)
            .unwrap()
            .doppler_factor = factor;
    }

    fn add_send(&mut self, name: &'static str, gain: f32) {
        self.mixer()
            .add_reverb_send(
                AudioSendId::new(name),
                ReverbSendConfig {
                    gain,
                    // Keep the delayed reflections and let each probe decay before the next.
                    feedback: 0.0,
                    ..Default::default()
                },
            )
            .unwrap();
    }

    fn spawn_zone(&mut self, name: &str, wet_level: f32, priority: i32) -> Entity {
        self.world()
            .spawn(AudioReverbZone3d {
                send_track: name.into(),
                inner_radius: 2.0,
                outer_radius: 6.0,
                wet_level,
                priority,
                ..Default::default()
            })
            .id()
    }

    fn settle(&mut self) {
        // Zone release follows simulation time (120 ms). Advancing only the
        // mock renderer settles the tap ramp but leaves the zone unchanged.
        self.app.step_fixed(Duration::from_millis(125)).unwrap();
        self.mixer().advance_mock(Duration::from_millis(20));
    }

    fn queue_pulse(&mut self) {
        let emitter = self.emitter;
        self.world()
            .get_mut::<AudioPlayback>(emitter)
            .unwrap()
            .seek(Duration::ZERO);
        self.app.step_fixed(BLOCK).unwrap();
    }

    fn probe(&mut self) -> f32 {
        self.queue_pulse();
        measure_tail(&mut self.mixer())
    }

    fn pitch_advance(&mut self) -> Duration {
        self.settle();
        let position = |app: &App| {
            app.world()
                .get::<AudioPlayback>(self.emitter)
                .unwrap()
                .position()
                .unwrap()
        };
        let start = position(&self.app);
        self.app.step_fixed(PITCH_WINDOW).unwrap();
        position(&self.app) - start
    }
}

fn measure_tail(mixer: &mut AudioMixer) -> f32 {
    mixer.advance_mock(BLOCK);
    assert!(mixer.meter_snapshot()[&AudioBusId::SFX].peak_left > 0.25);
    let peak = (1..80)
        .map(|_| {
            mixer.advance_mock(BLOCK);
            mixer.meter_snapshot()[&AudioBusId::MASTER].peak_left
        })
        .fold(0.0, f32::max);
    // Drain this impulse's tail before sending the next impulse through the same voice.
    mixer.advance_mock(Duration::from_millis(800));
    peak
}

fn pulse() -> AudioClip {
    let data_bytes = SAMPLE_RATE * 4 * 2;
    let mut wav = b"RIFF".to_vec();
    wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    wav.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    wav.extend_from_slice(&(SAMPLE_RATE * 2).to_le_bytes());
    wav.extend_from_slice(b"\x02\0\x10\0data");
    wav.extend_from_slice(&data_bytes.to_le_bytes());
    wav.extend_from_slice(&16_384_i16.to_le_bytes());
    wav.resize(44 + data_bytes as usize, 0);
    AudioClip::from_bytes(wav).unwrap()
}

fn assert_scaled(actual: f32, reference: f32, scale: f32) {
    assert!(
        (actual / reference - scale).abs() < 0.015,
        "peak {actual}, reference {reference}, expected scale {scale}"
    );
}

fn assert_silent(peak: f32) {
    assert!(peak <= SILENCE, "unexpected reverb tail peak {peak}");
}

fn assert_pitch(actual: Duration, ratio: f64) {
    let expected = PITCH_WINDOW.as_secs_f64() * ratio;
    let error = (actual.as_secs_f64() - expected).abs();
    assert!(
        error < 2.0 / f64::from(SAMPLE_RATE),
        "advanced {actual:?}, expected {expected}s"
    );
}
