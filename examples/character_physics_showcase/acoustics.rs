use std::f32::consts::{FRAC_PI_2, TAU};

use nara::{asset::allocate_anonymous_handle, prelude::*};

use crate::{
    DemoResult,
    stage::{BAFFLE, Finish, Kit, Shape, beam, label, pose},
};

const SOURCE: Vec3 = Vec3::new(-3.05, 1.16, -3.62);
const CLEAR: Vec3 = Vec3::new(0.75, 1.16, -0.21);
const BLOCKED: Vec3 = Vec3::new(-3.05, 1.16, 0.72);
const WALL: Vec3 = Vec3::new(-3.05, 1.20, -1.75);
const SIGNAL_SEGMENTS: usize = 17;
const METER_SEGMENTS: usize = 8;
const INTERACTIVE_VOLUME: f32 = 0.25;

#[derive(Resource, Clone, Copy)]
struct AudioHud {
    muted: Entity,
    live: Entity,
}

#[derive(Clone, Copy)]
#[cfg_attr(
    target_arch = "wasm32",
    expect(dead_code, reason = "native probes inspect these scene handles")
)]
pub(crate) struct Acoustics {
    pub(crate) emitter: Entity,
    pub(crate) listener: Entity,
    pub(crate) wall: Entity,
    beam: [Entity; SIGNAL_SEGMENTS],
    meter: [Entity; METER_SEGMENTS],
}

#[derive(Resource, Default)]
pub(crate) struct SignalCache {
    from_bits: Option<[u32; 3]>,
    occluded: Option<bool>,
    lit_segments: Option<usize>,
}

impl Acoustics {
    pub(crate) fn install_controls(
        self,
        world: &mut World,
        kit: &Kit,
        camera: Entity,
    ) -> DemoResult {
        // Use the arena's stencil lettering in camera space on every render-3d profile.
        let center = Vec3::new(0.0, -0.055, -0.16);
        let panel = kit.block(
            world,
            Some(camera),
            Finish::Ink,
            center - Vec3::Z * 0.001,
            Vec3::new(0.040, 0.006, 0.001),
        );
        world.entity_mut(panel).insert((
            NotShadowCaster,
            StandardMaterial::unlit(crate::stage::srgb(0x152331)),
        ));
        let mut status = |text, finish| {
            label(
                world,
                Some(camera),
                text,
                center,
                0.00036,
                finish,
                Quat::IDENTITY,
            )
        };
        let hud = AudioHud {
            muted: status("[M] AUDIO: MUTED", Finish::WhiteLight)?,
            live: status("[M] AUDIO: LIVE", Finish::MintLight)?,
        };
        world.insert_resource(hud);
        self.show_status(world, true);
        Ok(())
    }

    pub(crate) fn toggle_mute(self, world: &mut World) {
        const FADE: std::time::Duration = std::time::Duration::from_millis(15);
        let mut player = world.get_mut::<AudioPlayer>(self.emitter).unwrap();
        let muted = player.volume > 0.0;
        player.volume = if muted { 0.0 } else { INTERACTIVE_VOLUME };
        drop(player);
        let mut playback = world.get_mut::<AudioPlayback>(self.emitter).unwrap();
        if muted {
            playback.stop_with_fade(FADE);
        } else {
            playback.play_with_fade(FADE);
        }
        self.show_status(world, muted);
    }

    fn show_status(self, world: &mut World, muted: bool) {
        let hud = *world.resource::<AudioHud>();
        for (entity, visible) in [(hud.muted, muted), (hud.live, !muted)] {
            world.entity_mut(entity).insert(if visible {
                Visibility::Inherited
            } else {
                Visibility::Hidden
            });
        }
    }

    pub(crate) fn toggle_listener(self, world: &mut World) {
        let mut transform = world.get_mut::<Transform3d>(self.listener).unwrap();
        transform.translation = if transform.translation == CLEAR {
            BLOCKED
        } else {
            CLEAR
        };
        transform.look_at(SOURCE, Vec3::Y);
    }

    pub(crate) fn draw_signal(self, world: &mut World) {
        let from = world.get::<Transform3d>(self.listener).unwrap().translation;
        let from_bits = from.to_array().map(f32::to_bits);
        let factor = world
            .get::<AudioOcclusion3d>(self.emitter)
            .unwrap()
            .occlusion_factor;
        let occluded = factor > 0.5;
        let lit = (0..METER_SEGMENTS)
            .filter(|&i| factor * METER_SEGMENTS as f32 > i as f32 + 0.5)
            .count();
        let (transform_changed, color_changed, prev_lit) = {
            let cache = world.resource::<SignalCache>();
            (
                cache.from_bits != Some(from_bits),
                cache.occluded != Some(occluded),
                cache.lit_segments,
            )
        };
        if !transform_changed && !color_changed && prev_lit == Some(lit) {
            return;
        }
        let beam_material = color_changed.then(|| {
            if occluded {
                Finish::VioletLight.material()
            } else {
                Finish::MintLight.material()
            }
        });
        if transform_changed || color_changed {
            let fraction = SIGNAL_SEGMENTS as f32;
            for (i, entity) in self.beam.into_iter().enumerate() {
                let mut item = world.entity_mut(entity);
                if transform_changed {
                    let a = from.lerp(SOURCE, i as f32 / fraction);
                    let b = from.lerp(SOURCE, (i as f32 + 0.57) / fraction);
                    item.insert(beam(a, b, 0.025));
                }
                if let Some(material) = &beam_material {
                    item.insert(material.clone());
                }
            }
        }
        if prev_lit != Some(lit) {
            for (i, entity) in self.meter.into_iter().enumerate() {
                let illuminated = i < lit;
                if prev_lit.is_some_and(|prev| (i < prev) == illuminated) {
                    continue;
                }
                let color = if illuminated {
                    Finish::VioletLight
                } else {
                    Finish::Purple
                };
                world.entity_mut(entity).insert(color.material());
            }
        }
        *world.resource_mut::<SignalCache>() = SignalCache {
            from_bits: Some(from_bits),
            occluded: Some(occluded),
            lit_segments: Some(lit),
        };
    }
}

pub(crate) fn spawn(world: &mut World, kit: &Kit) -> DemoResult<Acoustics> {
    use Finish::*;
    let wall = kit.solid(world, Concrete, WALL, Vec3::new(2.90, 2.40, 0.74), BAFFLE);
    world
        .entity_mut(wall)
        .insert(Name::new("Concrete acoustic baffle"));
    kit.block(
        world,
        None,
        Ink,
        Vec3::new(WALL.x, 0.12, WALL.z),
        Vec3::new(3.17, 0.24, 0.92),
    );
    kit.part(
        world,
        None,
        Shape::Bevel,
        Ink,
        pose(
            Vec3::new(WALL.x, 2.34, WALL.z),
            Vec3::new(3.18, 0.20, 0.92),
            Quat::IDENTITY,
        ),
    );
    kit.block(
        world,
        None,
        Purple,
        Vec3::new(WALL.x, 2.32, WALL.z + 0.475),
        Vec3::new(2.91, 0.092, 0.05),
    );
    for i in -5..=5 {
        let x = WALL.x + i as f32 * 0.240;
        kit.part(
            world,
            None,
            Shape::Bevel,
            if i % 2 == 0 { Pale } else { Concrete },
            pose(
                Vec3::new(x, 1.17, WALL.z + 0.393),
                Vec3::new(0.206, 1.9, 0.098),
                Quat::IDENTITY,
            ),
        );
    }
    let sign = Vec3::new(WALL.x, 1.75, WALL.z + 0.485);
    kit.part(
        world,
        None,
        Shape::Bevel,
        Ink,
        pose(sign, Vec3::new(2.32, 0.56, 0.11), Quat::IDENTITY),
    );
    label(
        world,
        None,
        "ACOUSTIC BAFFLE",
        sign + Vec3::new(0.0, 0.061, 0.059),
        0.024,
        WhiteLight,
        Quat::IDENTITY,
    )?;
    let meter = std::array::from_fn(|i| {
        let center = sign + Vec3::new(-0.625 + i as f32 * 0.18, -0.132, 0.060);
        kit.block(world, None, Purple, center, Vec3::new(0.155, 0.072, 0.016))
    });

    let clip = allocate_anonymous_handle()?;
    world
        .resource_mut::<Assets<AudioClip>>()
        .insert(clip, synthesize_tone()?);
    let emitter = world
        .spawn((
            Name::new("Spatial pulse emitter"),
            Transform3d::from_translation(SOURCE),
            AudioPlayer {
                looping: true,
                autoplay: false,
                volume: 0.0,
                ..AudioPlayer::new(clip)
            },
            SpatialAudio3d {
                min_distance: 6.0,
                max_distance: 18.0,
                ..Default::default()
            },
            AudioOcclusion3d {
                max_gain_attenuation_db: 20.0,
                occluded_cutoff_hz: 850.0,
                ..Default::default()
            },
            AudioOcclusionProbe3d {
                collision_mask: CollisionLayerMask(BAFFLE),
                ..Default::default()
            },
        ))
        .id();
    kit.part(
        world,
        None,
        Shape::Cylinder,
        Ink,
        pose(
            Vec3::new(SOURCE.x, 0.15, SOURCE.z),
            Vec3::new(0.92, 0.30, 0.92),
            Quat::IDENTITY,
        ),
    );
    kit.part(
        world,
        None,
        Shape::Cylinder,
        Alloy,
        pose(
            Vec3::new(SOURCE.x, 0.62, SOURCE.z),
            Vec3::new(0.21, 0.85, 0.21),
            Quat::IDENTITY,
        ),
    );
    kit.part(
        world,
        Some(emitter),
        Shape::Bevel,
        Purple,
        pose(Vec3::ZERO, Vec3::new(0.60, 0.73, 0.55), Quat::IDENTITY),
    );
    for (z, size, finish) in [
        (0.282, 0.37, Ink),
        (0.322, 0.22, Alloy),
        (0.348, 0.13, VioletLight),
    ] {
        kit.part(
            world,
            Some(emitter),
            Shape::Cylinder,
            finish,
            pose(
                Vec3::Z * z,
                Vec3::new(size, 0.07, size),
                Quat::from_rotation_x(FRAC_PI_2),
            ),
        );
    }

    let mut listen_pose = Transform3d::from_translation(CLEAR);
    listen_pose.look_at(SOURCE, Vec3::Y);
    let listener = world
        .spawn((
            Name::new("Movable acoustic receiver"),
            listen_pose,
            AudioListener3d,
        ))
        .id();
    for (y, size, finish) in [
        (-1.07, Vec3::new(0.61, 0.17, 0.61), Ink),
        (-0.54, Vec3::new(0.12, 0.95, 0.12), Alloy),
        (-0.12, Vec3::new(0.43, 0.27, 0.43), Purple),
    ] {
        kit.part(
            world,
            Some(listener),
            Shape::Cylinder,
            finish,
            pose(Vec3::Y * y, size, Quat::IDENTITY),
        );
    }
    kit.part(
        world,
        Some(listener),
        Shape::Ball,
        VioletLight,
        pose(
            Vec3::new(0.0, 0.01, -0.09),
            Vec3::splat(0.27),
            Quat::IDENTITY,
        ),
    );
    kit.part(
        world,
        Some(listener),
        Shape::Ring,
        Alloy,
        pose(
            Vec3::Y * 0.060,
            Vec3::splat(0.42),
            Quat::from_rotation_z(0.32),
        ),
    );
    for point in [CLEAR, BLOCKED] {
        kit.part(
            world,
            None,
            Shape::Ring,
            Purple,
            pose(
                Vec3::new(point.x, 0.026, point.z),
                Vec3::new(1.11, 0.24, 1.11),
                Quat::IDENTITY,
            ),
        );
    }

    let beam = std::array::from_fn(|_| {
        let e = kit.block(world, None, MintLight, Vec3::ZERO, Vec3::splat(0.01));
        world.entity_mut(e).insert(NotShadowCaster);
        e
    });
    Ok(Acoustics {
        emitter,
        listener,
        wall,
        beam,
        meter,
    })
}

fn synthesize_tone() -> DemoResult<AudioClip> {
    // The loop is integral in both frequencies and in the amplitude modulation period.
    const RATE: u32 = 48_000;
    const SAMPLES: u32 = RATE / 2;
    let mut wave = Vec::with_capacity(44 + SAMPLES as usize * 2);
    wave.extend(b"RIFF");
    wave.extend((36 + SAMPLES * 2).to_le_bytes());
    wave.extend(b"WAVEfmt ");
    wave.extend(16_u32.to_le_bytes());
    wave.extend(1_u16.to_le_bytes());
    wave.extend(1_u16.to_le_bytes());
    wave.extend(RATE.to_le_bytes());
    wave.extend((RATE * 2).to_le_bytes());
    wave.extend(2_u16.to_le_bytes());
    wave.extend(16_u16.to_le_bytes());
    wave.extend(b"data");
    wave.extend((SAMPLES * 2).to_le_bytes());
    for sample in 0..SAMPLES {
        let t = sample as f32 / RATE as f32;
        let envelope = 0.70 - 0.30 * (TAU * t * 2.0).cos();
        let tone = 0.08 * (TAU * t * 440.0).sin() + 0.20 * (TAU * t * 3200.0).sin();
        wave.extend(((tone * envelope * f32::from(i16::MAX)) as i16).to_le_bytes());
    }
    Ok(AudioClip::from_bytes(wave)?)
}

#[cfg(test)]
#[test]
fn interactive_audio_starts_silent_and_toggles_with_its_indicator() {
    let mut world = World::new();
    world.init_resource::<Assets<AudioClip>>();
    let kit = Kit::new().unwrap();
    let camera = world.spawn(Transform3d::IDENTITY).id();
    let audio = spawn(&mut world, &kit).unwrap();
    let volume = |world: &World| world.get::<AudioPlayer>(audio.emitter).unwrap().volume;
    assert_eq!(volume(&world), 0.0);
    assert!(!world.get::<AudioPlayer>(audio.emitter).unwrap().autoplay);
    audio.install_controls(&mut world, &kit, camera).unwrap();
    let hud = *world.resource::<AudioHud>();
    for expected in [0.0, INTERACTIVE_VOLUME, 0.0] {
        assert_eq!(volume(&world), expected);
        assert_eq!(
            world.get::<Visibility>(hud.muted) == Some(&Visibility::Hidden),
            expected > 0.0
        );
        assert_eq!(
            world.get::<Visibility>(hud.live) == Some(&Visibility::Hidden),
            expected == 0.0
        );
        assert!(world.get::<AudioOcclusionProbe3d>(audio.emitter).is_some());
        audio.toggle_mute(&mut world);
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn idle_frames_never_start_a_voice() -> DemoResult {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    let arena = crate::setup(&mut app, RenderTarget::PrimaryWindow, false)?;
    for _ in 0..60 {
        app.update_with_delta(crate::STEP)?;
        let world = app.world();
        let stats = world.resource::<AudioVoiceDiagnostics>();
        assert_eq!((stats.physical_voices, stats.virtual_voices), (0, 0));
        let voice = world.get::<AudioPlayback>(arena.audio.emitter).unwrap();
        assert_eq!(voice.state(), nara::audio::PlaybackState::Idle);
        assert_eq!(voice.effective_gain(), None);
    }
    arena.audio.toggle_mute(app.world_mut()?);
    app.update_with_delta(crate::STEP)?;
    let voice = app
        .world()
        .get::<AudioPlayback>(arena.audio.emitter)
        .unwrap();
    assert!(voice.is_playing());
    arena.audio.toggle_mute(app.world_mut()?);
    for _ in 0..4 {
        app.update_with_delta(crate::STEP)?;
    }
    let voice = app
        .world()
        .get::<AudioPlayback>(arena.audio.emitter)
        .unwrap();
    assert!(!voice.is_playing());
    assert_eq!(voice.effective_gain(), None);
    Ok(())
}
