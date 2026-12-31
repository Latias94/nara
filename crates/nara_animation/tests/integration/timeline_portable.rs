use nara_animation::timeline::*;
use nara_app::{App, FixedBytes, FixedTime};
use nara_asset::{Handle, allocate_anonymous_handle, source::content_digest};
use nara_core::{AssetId, EntityUuid};
use nara_ecs::{Disabled, Entity, World};
use nara_scene_data::EntityIdentity;
use std::{num::NonZeroU32, time::Duration};

const STEP: Duration = Duration::from_millis(100);
fn uuid(n: u8) -> EntityUuid {
    EntityUuid::try_from_bytes([n; 16]).unwrap()
}
fn asset(n: u8) -> AssetId {
    AssetId::try_from_bytes([n; 16]).unwrap()
}
fn key(w: &World, e: Entity) -> Result<[u8; 17], TimelinePortableError> {
    let mut k = [0; 17];
    k[1..].copy_from_slice(
        w.get::<EntityIdentity>(e)
            .ok_or(TimelinePortableError::Entity)?
            .0
            .as_uuid()
            .as_bytes(),
    );
    Ok(k)
}
fn timeline(volume: f32) -> TimelineAsset {
    let target = TimelineTarget::Named("speaker".into());
    TimelineAsset::new(
        0.25,
        vec![
            TimelineTrack::Signal {
                name: "script".into(),
                markers: vec![SignalMarker {
                    time_secs: 0.125,
                    name: "stage".into(),
                    payload: Some("ready".into()),
                }],
            },
            TimelineTrack::AudioCue {
                markers: vec![AudioCueMarker {
                    time_secs: 0.125,
                    clip: asset(5),
                    bus: "music".into(),
                    volume,
                    pitch: 1.25,
                    target: target.clone(),
                }],
            },
            TimelineTrack::CameraCut {
                markers: vec![CameraCutMarker {
                    time_secs: 0.125,
                    camera: TimelineTarget::EntityUuid(uuid(9)),
                    blend_secs: 0.01,
                }],
            },
            TimelineTrack::Activation {
                target,
                intervals: vec![ActivationInterval {
                    start_secs: 0.,
                    end_secs: 0.125,
                }],
                restore_on_stop: true,
            },
        ],
    )
    .unwrap()
}
struct Fixture {
    app: App,
    entities: [Entity; 3],
    handles: [Handle<TimelineAsset>; 2],
}
impl Fixture {
    fn new(reverse: bool) -> Self {
        let mut app = App::new();
        let mut handles = [
            allocate_anonymous_handle().unwrap(),
            allocate_anonymous_handle().unwrap(),
        ];
        if reverse {
            handles.reverse();
        }
        app.add_plugin(StrictTimelinePlugin::new([
            (handles[0], timeline(0.75)),
            (handles[1], timeline(0.25)),
        ]))
        .unwrap();
        app.insert_resource(FixedTime::new(STEP).unwrap()).unwrap();
        let w = app.world_mut().unwrap();
        let mut entities = [Entity::PLACEHOLDER; 3];
        for i in if reverse { [1, 2, 0] } else { [0, 1, 2] } {
            entities[i] = w.spawn(EntityIdentity(uuid(i as u8 + 1))).id();
        }
        let [owner, actor, camera] = entities;
        if !reverse {
            let mut player = TimelinePlayer::new_fixed(handles[0], 17);
            player.set_fixed_rate(2, NonZeroU32::new(3).unwrap());
            player.loop_mode = TimelineLoopMode::Loop;
            w.entity_mut(owner).insert((
                player,
                TimelineBindings {
                    named: [("speaker".into(), actor)].into(),
                    entities: [(uuid(9), camera)].into(),
                },
            ));
        }
        Self {
            app,
            entities,
            handles,
        }
    }
    fn step(&mut self) {
        self.app.step_fixed_simulation(STEP).unwrap();
    }
    fn active() -> Self {
        let mut f = Self::new(false);
        for _ in 0..10 {
            f.step();
        }
        f
    }
    fn canonical(&self) -> Vec<u8> {
        let order = |e| self.entities.iter().position(|&a| a == e).map(|i| i as u64);
        let mut out = FixedBytes::new(&order);
        self.app.encode_fixed_checkpoints(&self.entities, &mut out);
        out.try_finish().unwrap()
    }
    fn bytes(&self) -> Vec<u8> {
        TimelinePortableSnapshot::capture_world(self.app.world(), key, |_, h| {
            self.handles
                .iter()
                .position(|&a| a == h)
                .map(|i| asset(i as u8 + 1))
                .ok_or(TimelinePortableError::Asset)
        })
        .unwrap()
        .encode()
        .unwrap()
    }
    fn restore(&mut self, bytes: &[u8]) -> Result<(), TimelinePortableError> {
        TimelinePortableSnapshot::decode(bytes)?.restore_world(
            self.app.world_mut().unwrap(),
            |w, k| {
                self.entities
                    .iter()
                    .copied()
                    .find(|&e| key(w, e).ok() == Some(k))
                    .ok_or(TimelinePortableError::Entity)
            },
            |_, id| {
                [asset(1), asset(2)]
                    .iter()
                    .position(|&x| x == id)
                    .map(|i| self.handles[i])
                    .ok_or(TimelinePortableError::Asset)
            },
        )
    }
    fn player(&self) -> &TimelinePlayer {
        self.app
            .world()
            .get::<TimelinePlayer>(self.entities[0])
            .unwrap()
    }
    fn assert_batch(&self) {
        let [owner, actor, camera] = self.entities;
        let outputs = self.app.world().resource::<TimelineOutputs>();
        assert_eq!(outputs.tick(), 10);
        assert_eq!(outputs.events().len(), 4);
        for (i, (id, event)) in outputs.events().iter().enumerate() {
            assert_eq!(id.track_index, i as u32);
            assert_eq!(id.source, uuid(1));
            assert_eq!(id.incarnation, 17);
            assert_eq!(id.repeat_crossing_ordinal, 2);
            let (e, h) = match event {
                TimelineOutput::Signal(e) => (e.entity, e.timeline),
                TimelineOutput::AudioCue(e) => {
                    assert_eq!(e.target, Some(actor));
                    (e.entity, e.timeline)
                }
                TimelineOutput::CameraCut(e) => {
                    assert_eq!(e.camera, Some(camera));
                    (e.entity, e.timeline)
                }
                TimelineOutput::Activation(e) => {
                    assert_eq!(e.target, actor);
                    assert!(!e.active);
                    (e.entity, e.timeline)
                }
                TimelineOutput::Finished(_) => panic!("loop finished"),
            };
            assert_eq!((e, h), (owner, self.handles[0]));
        }
        assert_eq!(
            timeline_activation_owner(self.app.world(), actor),
            Some(owner)
        );
        assert!(self.app.world().get::<Disabled>(actor).is_some());
    }
}

#[test]
fn portable_fixed_state_and_future_ticks_are_allocation_independent() {
    let mut source = Fixture::active();
    let mut candidate = Fixture::new(true);
    assert!(
        source
            .entities
            .iter()
            .zip(candidate.entities)
            .all(|(&a, b)| a != b)
    );
    assert_ne!(source.handles[0], candidate.handles[0]);
    assert_ne!(source.player().fixed_cursor().unwrap().remainder, 0);
    source.assert_batch();
    candidate
        .app
        .import_fixed_clock(source.app.capture_fixed_clock().unwrap())
        .unwrap();
    let bytes = source.bytes();
    assert_eq!(
        TimelinePortableSnapshot::decode(&bytes)
            .unwrap()
            .encode()
            .unwrap(),
        bytes
    );
    candidate.restore(&bytes).unwrap();
    candidate.assert_batch();
    assert_eq!(candidate.player().timeline, candidate.handles[0]);
    assert_eq!(candidate.canonical(), source.canonical());
    assert_eq!(candidate.bytes(), bytes);
    for _ in 0..32 {
        source.step();
        candidate.step();
        assert_eq!(candidate.canonical(), source.canonical());
        assert_eq!(candidate.bytes(), source.bytes());
    }
}

#[test]
fn portable_preserves_previous_asset_outputs_after_switch_and_removal() {
    for remove in [false, true] {
        let mut source = Fixture::active();
        let mut candidate = Fixture::new(true);
        let mut row = source
            .app
            .world_mut()
            .unwrap()
            .entity_mut(source.entities[0]);
        if remove {
            row.remove::<TimelinePlayer>();
        } else {
            let mut p = row.get_mut::<TimelinePlayer>().unwrap();
            p.timeline = source.handles[1];
            p.pause();
            p.seek(0.22, true);
        }
        candidate
            .app
            .import_fixed_clock(source.app.capture_fixed_clock().unwrap())
            .unwrap();
        candidate.restore(&source.bytes()).unwrap();
        candidate.assert_batch();
        assert_eq!(candidate.canonical(), source.canonical());
        source.step();
        candidate.step();
        assert_eq!(candidate.canonical(), source.canonical());
        assert_eq!(candidate.bytes(), source.bytes());
    }
}

#[test]
fn invalid_portable_data_is_rejected_before_world_mutation() {
    let source = Fixture::active();
    let mut candidate = Fixture::new(false);
    candidate.step();
    let before = candidate.bytes();
    let canonical = candidate.canonical();
    let bytes = source.bytes();
    let mut damaged = bytes.clone();
    damaged[13] ^= 1;
    let mut trailing = bytes.clone();
    trailing.push(0);
    for bad in [damaged, trailing, bytes[..bytes.len() - 1].to_vec()] {
        assert!(candidate.restore(&bad).is_err());
    }
    // Recompute integrity to exercise the structural and finite-value checks too.
    let body = &bytes[..bytes.len() - 32];
    let player = 6 + 4 + 48 + 4 + 17;
    let speed = player + 16 + 16 + 4 + 4;
    let fixed = speed + 4 + 4;
    let ordinal = fixed + 34 + 9 + 4 + 8;
    for (at, value) in [
        (speed, f32::NAN.to_le_bytes().to_vec()),
        (fixed + 8, vec![0; 8]),
        (ordinal, vec![0; 8]),
        (6, vec![255; 4]),
    ] {
        let mut bad = body.to_vec();
        bad[at..at + value.len()].copy_from_slice(&value);
        bad.extend(content_digest(&bad));
        assert!(TimelinePortableSnapshot::decode(&bad).is_err());
    }
    let mut bad = body.to_vec();
    bad.push(0);
    bad.extend(content_digest(&bad));
    assert!(TimelinePortableSnapshot::decode(&bad).is_err());
    candidate.handles.swap(0, 1);
    assert!(matches!(
        candidate.restore(&bytes),
        Err(TimelinePortableError::Asset)
    ));
    candidate.handles.swap(0, 1);
    // Resolve the missing camera only at the last output stage, after players,
    // claims, the signal and the audio cue have all passed preflight.
    let mut unbound = source;
    unbound
        .app
        .world_mut()
        .unwrap()
        .entity_mut(unbound.entities[0])
        .remove::<TimelineBindings>();
    let bytes = unbound.bytes();
    let camera = candidate.entities[2];
    candidate.entities[2] = Entity::PLACEHOLDER;
    assert!(matches!(
        candidate.restore(&bytes),
        Err(TimelinePortableError::Entity)
    ));
    candidate.entities[2] = camera;
    assert_eq!(candidate.bytes(), before);
    assert_eq!(candidate.canonical(), canonical);
    assert!(
        candidate
            .app
            .world()
            .get::<Disabled>(candidate.entities[1])
            .is_none()
    );
}

#[test]
fn portable_preserves_typed_playback_error_and_finished_occurrence() {
    let mut source = Fixture::new(false);
    let mut candidate = Fixture::new(true);
    let owner = source.entities[0];
    source
        .app
        .world_mut()
        .unwrap()
        .get_mut::<TimelinePlayer>(owner)
        .unwrap()
        .speed = f32::MAX;
    source.step();
    assert!(matches!(
        source.player().error(),
        Some(TimelinePlaybackError::FixedClockOverflow)
    ));
    candidate.restore(&source.bytes()).unwrap();
    assert_eq!(source.canonical(), candidate.canonical());
    assert!(matches!(
        candidate.player().error(),
        Some(TimelinePlaybackError::FixedClockOverflow)
    ));
    {
        let mut p = source
            .app
            .world_mut()
            .unwrap()
            .get_mut::<TimelinePlayer>(owner)
            .unwrap();
        p.loop_mode = TimelineLoopMode::Once;
        p.speed = 3.;
    }
    source.step();
    candidate.restore(&source.bytes()).unwrap();
    assert_eq!(source.canonical(), candidate.canonical());
    let (id, output) = candidate
        .app
        .world()
        .resource::<TimelineOutputs>()
        .events()
        .last()
        .unwrap();
    assert_eq!(
        (id.track_index, id.marker_index, id.repeat_crossing_ordinal),
        (u32::MAX, 0, 0)
    );
    assert!(
        matches!(output, TimelineOutput::Finished(e) if e.entity == candidate.entities[0] && e.timeline == candidate.handles[0])
    );
}

#[test]
fn competing_claims_recover_winner_and_release_to_original_state() {
    let mut source = Fixture::new(false);
    let mut candidate = Fixture::new(true);
    let [owner, actor, other] = source.entities;
    let world = source.app.world_mut().unwrap();
    let bindings = world.get::<TimelineBindings>(owner).unwrap().clone();
    let mut second = TimelinePlayer::new_fixed(source.handles[0], 21);
    second.speed = 2.;
    world.entity_mut(other).insert((second, bindings));
    source.step();
    candidate
        .app
        .import_fixed_clock(source.app.capture_fixed_clock().unwrap())
        .unwrap();
    candidate.restore(&source.bytes()).unwrap();
    assert_eq!(source.canonical(), candidate.canonical());
    assert!(source.app.world().get::<Disabled>(actor).is_some());
    for fixture in [&mut source, &mut candidate] {
        let [owner, actor, other] = fixture.entities;
        assert_eq!(
            timeline_activation_owner(fixture.app.world(), actor),
            Some(other)
        );
        fixture
            .app
            .world_mut()
            .unwrap()
            .get_mut::<TimelinePlayer>(other)
            .unwrap()
            .stop();
        fixture.step();
        assert_eq!(
            timeline_activation_owner(fixture.app.world(), actor),
            Some(owner)
        );
        fixture
            .app
            .world_mut()
            .unwrap()
            .get_mut::<TimelinePlayer>(owner)
            .unwrap()
            .stop();
        fixture.step();
        assert_eq!(timeline_activation_owner(fixture.app.world(), actor), None);
        assert!(fixture.app.world().get::<Disabled>(actor).is_none());
    }
    assert_eq!(source.canonical(), candidate.canonical());
    assert_eq!(source.bytes(), candidate.bytes());
}

#[test]
fn standalone_bindings_survive_player_removal_and_reattach() {
    let mut source = Fixture::new(false);
    let mut candidate = Fixture::new(true);
    let owner_src = source.entities[0];
    source.step();
    // Remove TimelinePlayer while leaving TimelineBindings intact on owner_src.
    source
        .app
        .world_mut()
        .unwrap()
        .entity_mut(owner_src)
        .remove::<TimelinePlayer>();
    source.step();
    candidate
        .app
        .import_fixed_clock(source.app.capture_fixed_clock().unwrap())
        .unwrap();
    candidate.restore(&source.bytes()).unwrap();
    assert_eq!(source.canonical(), candidate.canonical());
    assert!(
        candidate
            .app
            .world()
            .get::<TimelineBindings>(candidate.entities[0])
            .is_some(),
        "standalone TimelineBindings must survive portable restore"
    );
    // Re-attach a fresh player relying on the preserved TimelineBindings on both worlds.
    for fixture in [&mut source, &mut candidate] {
        let mut p = TimelinePlayer::new_fixed(fixture.handles[0], 99);
        p.speed = 2.;
        fixture
            .app
            .world_mut()
            .unwrap()
            .entity_mut(fixture.entities[0])
            .insert(p);
        fixture.step();
    }
    assert_eq!(source.canonical(), candidate.canonical());
    assert_eq!(source.bytes(), candidate.bytes());
}

#[test]
fn once_finished_player_replaced_before_next_tick_captures_and_restores() {
    let mut source = Fixture::new(false);
    let mut candidate = Fixture::new(true);
    {
        let mut p = source
            .app
            .world_mut()
            .unwrap()
            .get_mut::<TimelinePlayer>(source.entities[0])
            .unwrap();
        p.loop_mode = TimelineLoopMode::Once;
        p.speed = 3.;
    }
    source.step();
    // Once completion cleaned up runtime.players; replace with same incarnation before next tick.
    source
        .app
        .world_mut()
        .unwrap()
        .entity_mut(source.entities[0])
        .insert(TimelinePlayer::new_fixed(source.handles[0], 7));
    candidate
        .app
        .import_fixed_clock(source.app.capture_fixed_clock().unwrap())
        .unwrap();
    candidate.restore(&source.bytes()).unwrap();
    assert_eq!(source.canonical(), candidate.canonical());
    source.step();
    candidate.step();
    assert_eq!(source.canonical(), candidate.canonical());
    assert_eq!(source.bytes(), candidate.bytes());
}

#[test]
fn rotation_conflict_has_portable_bytes_across_entity_allocators() {
    use nara_animation::KeyframeValue;
    use nara_scene::spatial::Transform;
    let run = |padding| {
        let track = |path: &str, value| TimelineTrack::Property {
            target: TimelineTarget::SelfEntity,
            component_type: "nara.Transform".into(),
            field_path: path.into(),
            keyframes: vec![TimelineKeyframe {
                time_secs: 0.,
                value,
                interpolation: TimelineInterpolation::Step,
            }],
        };
        let timeline = TimelineAsset::new(
            1.,
            vec![
                track("rotation_z", KeyframeValue::F32(0.2)),
                track("rotation", KeyframeValue::Quat(nara_core::Quat::IDENTITY)),
            ],
        )
        .unwrap();
        let handle = allocate_anonymous_handle().unwrap();
        let mut app = App::new();
        app.add_plugin(StrictTimelinePlugin::new([(handle, timeline)]))
            .unwrap();
        let world = app.world_mut().unwrap();
        for _ in 0..padding {
            world.spawn_empty();
        }
        let owner = world
            .spawn((
                EntityIdentity(uuid(1)),
                Transform::IDENTITY,
                TimelinePlayer::new_fixed(handle, 1),
            ))
            .id();
        app.step_fixed_simulation(FixedTime::DEFAULT_TIMESTEP)
            .unwrap();
        let w = app.world();
        let error = w.get::<TimelinePlayer>(owner).unwrap().error();
        assert!(
            matches!(error, Some(TimelinePlaybackError::PropertyWrite(message)) if message == "competing rotation representation families"),
            "{error:?}"
        );
        let bytes = TimelinePortableSnapshot::capture_world(w, key, |_, _| Ok(asset(1)))
            .unwrap()
            .encode()
            .unwrap();
        let order = |e| (e == owner).then_some(1);
        let mut digest = FixedBytes::new(&order);
        app.encode_fixed_checkpoints(&[owner], &mut digest);
        (owner, bytes, digest.try_finish().unwrap())
    };
    let (a, first, first_digest) = run(0);
    let (b, second, second_digest) = run(5);
    assert_ne!(a, b);
    assert_eq!(first, second);
    assert_eq!(first_digest, second_digest);
}
