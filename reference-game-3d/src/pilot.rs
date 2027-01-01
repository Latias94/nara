use std::{collections::HashSet, time::Duration};

use nara::animation::{MeshSkin3d, ModelInstance3d};

use nara::{
    animation::{
        AnimationSet, PropertyAnimationClip, PropertyMarker, PropertyPlaybackMode,
        graph::{
            AnimCondition, AnimParam, AnimParameter, AnimationEvent, AnimationGraph,
            AnimationGraphError, AnimationGraphPlayer, AnimationNode, AnimationState, ClipNode,
            StateMachineNode, StateTransition, TransitionSource,
        },
    },
    app::{App, CoreStage, FixedSimSet, FixedUpdateSet},
    asset::{
        AssetResolver, Assets, Handle, add_asset,
        image::{AnisotropyClamp, ImageFormat},
        load_asset_sync,
        model::ModelAsset,
    },
    audio::{AudioClip, AudioPlayback, AudioPlayer, SpatialAudio3d},
    core::Vec3,
    ecs::{
        Entity, Query, Res, Resource, World, bevy_ecs::error::BevyError,
        bevy_ecs::message::MessageReader, schedule::IntoScheduleConfigs,
    },
    render3d::{ModelAnimations, ModelScene3d, StandardMaterial},
    scene::{
        Name,
        spatial::{ChildOf, Children, MorphWeights3d, Transform},
    },
};

use crate::{
    GameResult,
    simulation::{AdvanceRun, PLAYER_HALF_HEIGHT, PLAYER_RADIUS, Run, RunRestarted},
};

pub(crate) const ROBOT: &str = "0193f300-657f-7000-8000-000000000001";
pub(crate) const FOOTSTEP_CLIP: &str = "0193f300-657f-7000-8000-000000000005";
const FADE: Duration = Duration::from_millis(140);
const GROUNDED: &str = "grounded";
const RUNNING: &str = "running";
// Heel contacts in the Run cycle authored by generate_assets.py.
const FOOTSTEPS: [(Duration, &str); 2] = [
    (Duration::from_millis(90), "footstep.right"),
    (Duration::from_millis(450), "footstep.left"),
];

#[derive(Resource)]
pub(crate) struct PilotRig {
    pub(crate) player: Entity,
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) joints: Vec<Entity>,
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) visor: Entity,
    run_clip: Handle<PropertyAnimationClip>,
}

impl PilotRig {
    pub(crate) fn is_footstep(&self, event: &AnimationEvent) -> bool {
        event.entity == self.player
            && event.clip == self.run_clip
            && FOOTSTEPS.iter().any(|&(_, name)| name == event.marker_name)
    }
}

pub(crate) fn install(app: &mut App) -> GameResult<()> {
    let world = app.world_mut()?;
    let model = load_asset_sync::<ModelAsset>(world, ROBOT.parse()?)?;
    let actor = world.resource::<Run>().actors.player;
    let visuals = world
        .spawn((
            Name::new("Maintenance robot"),
            Transform::from_translation(-Vec3::Y * (PLAYER_HALF_HEIGHT + PLAYER_RADIUS)),
            ChildOf(actor),
        ))
        .id();
    let mut scene = ModelScene3d::new(model);
    scene.overrides.albedo_anisotropy = Some(AnisotropyClamp::new(8)?);
    scene.instantiate(world, visuals)?;
    let (joints, visor) = validate_pilot(world, visuals)?;
    let animations = world
        .get::<ModelAnimations>(visuals)
        .ok_or("the pilot model has no animation references")?;
    let clip = |name| {
        animations
            .named(name)
            .ok_or_else(|| format!("Relay Vault's model has no {name} clip"))
    };
    let (idle, run, jump) = (clip("Idle")?, clip("Run")?, clip("Jump")?);
    world
        .resource::<Assets<PropertyAnimationClip>>()
        .get(run)
        .ok_or("the cooked Run clip is missing")?;
    let graph = pilot_graph(idle, run, jump)?;
    let mut player = AnimationGraphPlayer::new(add_asset(world, graph)?);
    player.set_marker_overlay(run, footstep_markers())?;
    world.entity_mut(visuals).insert(player);
    world.insert_resource(PilotRig {
        player: visuals,
        joints,
        visor,
        run_clip: run,
    });
    install_animation_tick(app)?;
    Ok(())
}

pub(crate) fn install_footstep_audio(app: &mut App) -> GameResult<()> {
    let world = app.world_mut()?;
    let emitter = world
        .get_resource::<PilotRig>()
        .ok_or("install the Relay Vault pilot before its footstep audio")?
        .player;
    let clip = load_asset_sync::<AudioClip>(world, FOOTSTEP_CLIP.parse()?)?;
    let gameplay = nara::audio::AudioBusId::new("gameplay");
    let bus = if world
        .resource::<nara::audio::AudioMixer>()
        .bus(&gameplay)
        .is_some()
    {
        gameplay
    } else {
        nara::audio::AudioBusId::SFX
    };
    world.entity_mut(emitter).insert((
        AudioPlayer {
            bus,
            autoplay: false,
            volume: 0.64,
            ..AudioPlayer::new(clip)
        },
        SpatialAudio3d {
            min_distance: 2.0,
            max_distance: 24.0,
            ..SpatialAudio3d::default()
        },
    ));
    install_footstep_system(app)
}

pub(crate) fn install_footstep_system(app: &mut App) -> GameResult<()> {
    app.add_systems(
        CoreStage::FixedUpdate,
        play_footsteps
            .in_set(FixedSimSet::RootMotion)
            .after(AnimationSet::Fixed),
    )?;
    Ok(())
}

fn footstep_markers() -> Vec<PropertyMarker> {
    FOOTSTEPS
        .map(|(time, name)| PropertyMarker {
            time,
            name: name.into(),
        })
        .into()
}

fn play_footsteps(
    rig: Res<PilotRig>,
    mut events: MessageReader<AnimationEvent>,
    mut playback: Query<&mut AudioPlayback>,
) -> Result<(), BevyError> {
    for event in events.read() {
        if rig.is_footstep(event) {
            playback.get_mut(rig.player)?.play();
        }
    }
    Ok(())
}

pub(crate) fn install_animation_tick(app: &mut App) -> GameResult<()> {
    app.add_systems(
        CoreStage::FixedUpdate,
        animate
            .in_set(FixedUpdateSet::Prepare)
            .after(AdvanceRun)
            .before(AnimationSet::Fixed),
    )?;
    Ok(())
}

fn pilot_graph(
    idle: Handle<PropertyAnimationClip>,
    run: Handle<PropertyAnimationClip>,
    jump: Handle<PropertyAnimationClip>,
) -> Result<AnimationGraph, AnimationGraphError> {
    use PropertyPlaybackMode::{Loop, Once};

    const IDLE: usize = 0;
    const RUN: usize = 1;
    const JUMP: usize = 2;

    let state = |name: &str, clip, mode| {
        AnimationState::new(name, ClipNode::new(clip).with_mode(mode).into())
    };
    let condition = |parameter: &str, value| AnimCondition::Bool {
        parameter: parameter.into(),
        value,
    };
    let transition = |to, conditions, crossfade| StateTransition {
        from: TransitionSource::Any,
        to,
        conditions,
        exit_time: None,
        crossfade,
    };

    AnimationGraph::new(
        AnimationNode::StateMachine(StateMachineNode {
            initial: IDLE,
            aliases: Vec::new(),
            states: vec![
                state("Idle", idle, Loop),
                state("Run", run, Loop),
                state("Jump", jump, Once),
            ],
            transitions: vec![
                transition(JUMP, vec![condition(GROUNDED, false)], Duration::ZERO),
                transition(
                    RUN,
                    vec![condition(GROUNDED, true), condition(RUNNING, true)],
                    FADE,
                ),
                transition(
                    IDLE,
                    vec![condition(GROUNDED, true), condition(RUNNING, false)],
                    FADE,
                ),
            ],
        }),
        [
            AnimParameter::new(GROUNDED, AnimParam::Bool(true)),
            AnimParameter::new(RUNNING, AnimParam::Bool(false)),
        ],
    )
}

fn validate_pilot(world: &World, root: Entity) -> GameResult<(Vec<Entity>, Entity)> {
    let model = world
        .get::<ModelInstance3d>(root)
        .ok_or("the pilot model is missing")?;
    let visor = model
        .nodes()
        .iter()
        .copied()
        .find(|&node| {
            world
                .get::<Name>(node)
                .is_some_and(|name| name.0 == "RV-06 visor lamps")
        })
        .filter(|&node| {
            world
                .get::<MorphWeights3d>(node)
                .is_some_and(|morph| morph.weights.len() == 1)
        })
        .ok_or("the cooked pilot needs a visor morph target")?;
    let mut joints = Vec::new();
    let mut materials = HashSet::new();
    let mut compressed_albedo = false;
    for child in model
        .nodes()
        .iter()
        .filter_map(|&node| world.get::<Children>(node))
        .flat_map(|children| children.iter().copied())
    {
        if let Some(skin) = world.get::<MeshSkin3d>(child) {
            for &joint in skin.joints() {
                if !joints.contains(&joint) {
                    joints.push(joint);
                }
            }
        }
        if let Some(StandardMaterial(slot)) = world.get::<StandardMaterial>(child)
            && let Some(material) = AssetResolver::resolve(world, Some(slot)).value
        {
            materials.insert(std::ptr::from_ref(material));
            if let Some(base) = material.descriptor().base_color_texture.as_ref()
                && let Some(image) = base.texture.resolve(world)
            {
                compressed_albedo |= image.format() == ImageFormat::Bc7
                    && image.mip_level_count() > 1
                    && base.sampler.effective_anisotropy_clamp().get() == 8;
            }
        }
    }
    if joints.len() < 2 || materials.len() < 2 {
        return Err("the cooked pilot needs a joint palette and distinct materials".into());
    }
    if !compressed_albedo {
        return Err("the cooked pilot needs a BC7 albedo with mipmaps and 8× anisotropy".into());
    }
    Ok((joints, visor))
}

fn animate(
    run: Res<Run>,
    rig: Res<PilotRig>,
    mut restarts: MessageReader<RunRestarted>,
    mut animation: Query<(&mut AnimationGraphPlayer, Option<&mut AudioPlayback>)>,
) -> Result<(), BevyError> {
    let (mut player, playback) = animation.get_mut(rig.player)?;
    if !restarts.is_empty() {
        restarts.clear();
        player.restart();
        if let Some(mut playback) = playback {
            playback.stop();
        }
    }
    if !run.simulation_active() {
        player.pause();
    } else {
        player.set_parameter(GROUNDED, AnimParam::Bool(run.grounded))?;
        player.set_parameter(RUNNING, AnimParam::Bool(run.running))?;
        player.resume();
    }
    Ok(())
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use nara::{
        animation::{Easing, KeyframeValue, PropertyKeyframe, PropertyTrack},
        app::FixedTime,
        asset::{
            AssetAppExt, RuntimeAssetMode, RuntimeAssetSource,
            source::{MemoryAssetSource, asset_id_path},
        },
        audio::{AudioBusId, AudioListener3d, AudioMixer, PlaybackState},
        ecs::bevy_ecs::message::Messages,
        input::{
            ButtonTransitionPhase::{Pressed, Released},
            KeyCode,
            replay::{CanonicalDigest, FixedInputReplay, ReplayObservation, ReplaySampleError},
        },
        reflect::{ComponentTypeId, Schema},
    };

    use super::*;
    use crate::simulation::{self, key_edge};

    fn test_pilot() -> GameResult<(App, Entity)> {
        let mut app = simulation::headless_app(&crate::test_support::cooked_room()?)?;
        let world = app.world_mut()?;
        let make_clip = |end_x, duration| -> GameResult<PropertyAnimationClip> {
            let key = |time, x| {
                PropertyKeyframe::new(time, KeyframeValue::Vec3(Vec3::X * x), Easing::Linear)
            };
            let track = PropertyTrack::new(
                None,
                ComponentTypeId::new(Transform::COMPONENT_ID),
                "translation".parse()?,
                vec![key(Duration::ZERO, 0.0), key(duration, end_x)],
            )?;
            Ok(PropertyAnimationClip::new(
                duration,
                PropertyPlaybackMode::Once,
                vec![track],
                vec![],
            )?)
        };
        let idle = add_asset(world, make_clip(0.0, Duration::from_secs(1))?)?;
        let run = make_clip(2.0, Duration::from_millis(720))?;
        let run_clip = add_asset(world, run)?;
        let jump = add_asset(world, make_clip(1.0, Duration::from_secs(1))?)?;
        let graph = add_asset(world, pilot_graph(idle, run_clip, jump)?)?;
        let mut player = AnimationGraphPlayer::new(graph);
        player.set_marker_overlay(run_clip, footstep_markers())?;
        let entity = world.spawn((Transform::default(), player)).id();
        world.insert_resource(PilotRig {
            player: entity,
            joints: vec![],
            visor: entity,
            run_clip,
        });
        install_animation_tick(&mut app)?;
        Ok((app, entity))
    }

    fn animation_digest(world: &World) -> Result<ReplayObservation, ReplaySampleError> {
        let entity = world.resource::<PilotRig>().player;
        let player = world.get::<AnimationGraphPlayer>(entity).unwrap();
        let x = world.get::<Transform>(entity).unwrap().translation.x;
        let mut digest = CanonicalDigest::new("relay-vault.pilot-animation.v1");
        digest.push_str(player.current_state().unwrap_or_default());
        let elapsed = player.state_elapsed().unwrap_or_default();
        digest.push_u64(elapsed.as_secs());
        digest.push_u32(elapsed.subsec_nanos());
        digest.push_f32(x)?;
        Ok(ReplayObservation::digest_only(digest.finish()))
    }

    fn audible_pilot() -> GameResult<(App, Entity)> {
        let (mut app, emitter) = test_pilot()?;
        let mut source = MemoryAssetSource::new();
        source.insert(
            &asset_id_path(FOOTSTEP_CLIP.parse()?),
            include_bytes!("../assets/pilot-footstep.wav"),
        )?;
        app.set_asset_source(RuntimeAssetSource::from_memory(
            RuntimeAssetMode::Source,
            source,
        ))?;
        let actor = app.world().resource::<Run>().actors.player;
        let world = app.world_mut()?;
        // Start on a clear lane behind the drone station so a wall cannot end the run early.
        world.get_mut::<Transform>(actor).unwrap().translation =
            Vec3::new(-2.2, simulation::START.y, 5.5);
        world.spawn((Transform::from_translation(Vec3::X * -4.0), AudioListener3d));
        install_footstep_audio(&mut app)?;

        Ok((app, emitter))
    }

    #[test]
    fn sprint_restart_cuts_to_idle_and_stops_the_current_footstep() -> GameResult<()> {
        let (mut app, entity) = audible_pilot()?;
        let step = FixedTime::DEFAULT_TIMESTEP;
        let playback = |app: &App| app.world().get::<AudioPlayback>(entity).unwrap().state();
        for _ in 0..12 {
            app.update_with_delta(step)?;
        }
        app.world_mut()?
            .write_message(key_edge(KeyCode::KeyD, Pressed))
            .unwrap();
        for _ in 0..24 {
            app.update_with_delta(step)?;
            if playback(&app) == PlaybackState::Playing {
                break;
            }
        }
        assert_eq!(playback(&app), PlaybackState::Playing);
        assert!(app.world().resource::<Run>().running);
        let world = app.world_mut()?;
        world
            .write_message(key_edge(KeyCode::KeyD, Released))
            .unwrap();
        world
            .write_message(key_edge(KeyCode::KeyR, Pressed))
            .unwrap();
        app.update_with_delta(step)?;
        let player = app.world().get::<AnimationGraphPlayer>(entity).unwrap();
        assert_eq!(player.current_state(), Some("Idle"));
        assert_eq!(player.state_elapsed(), Some(step));
        assert_eq!(player.parameter(GROUNDED), Some(AnimParam::Bool(true)));
        assert_eq!(player.parameter(RUNNING), Some(AnimParam::Bool(false)));
        assert_eq!(
            app.world().get::<Transform>(entity).unwrap().translation,
            Vec3::ZERO
        );
        assert_eq!(playback(&app), PlaybackState::Stopped);
        Ok(())
    }

    #[test]
    fn airborne_pilot_freezes_on_pause_and_win() -> GameResult<()> {
        let (mut app, entity) = test_pilot()?;
        let step = FixedTime::DEFAULT_TIMESTEP;
        for _ in 0..12 {
            app.step_fixed(step)?;
        }
        app.world_mut()?
            .write_message(key_edge(KeyCode::Space, Pressed))
            .unwrap();
        app.step_fixed(step)?;
        app.world_mut()?
            .write_message(key_edge(KeyCode::Space, Released))
            .unwrap();
        let player = app.world().get::<AnimationGraphPlayer>(entity).unwrap();
        assert_eq!(player.current_state(), Some("Jump"));
        let mut elapsed = player.state_elapsed();
        for (paused, phase) in [
            (true, simulation::Phase::FindCell),
            (false, simulation::Phase::Won),
        ] {
            let mut run = app.world_mut()?.resource_mut::<Run>();
            run.paused = paused;
            run.phase = phase;
            app.update_with_delta(step * 3)?;
            let player = app.world().get::<AnimationGraphPlayer>(entity).unwrap();
            assert!(!player.is_playing());
            assert_eq!(player.state_elapsed(), elapsed);
            // Pressing R while paused or on the win screen must still reset and resume Idle.
            app.world_mut()?
                .write_message(key_edge(KeyCode::KeyR, Pressed))
                .unwrap();
            app.update_with_delta(step)?;
            let player = app.world().get::<AnimationGraphPlayer>(entity).unwrap();
            assert!(player.is_playing());
            assert_eq!(player.current_state(), Some("Idle"));
            assert_eq!(player.parameter(GROUNDED), Some(AnimParam::Bool(true)));
            assert_eq!(player.parameter(RUNNING), Some(AnimParam::Bool(false)));
            // Jump again for the next iteration.
            app.world_mut()?
                .write_message(key_edge(KeyCode::KeyR, Released))
                .unwrap();
            app.step_fixed(step)?;
            app.world_mut()?
                .write_message(key_edge(KeyCode::Space, Pressed))
                .unwrap();
            app.step_fixed(step)?;
            app.world_mut()?
                .write_message(key_edge(KeyCode::Space, Released))
                .unwrap();
            let player = app.world().get::<AnimationGraphPlayer>(entity).unwrap();
            assert_eq!(player.current_state(), Some("Jump"));
            elapsed = player.state_elapsed();
        }
        Ok(())
    }

    #[test]
    fn fixed_run_markers_play_spatial_footsteps_across_the_loop() -> GameResult<()> {
        fn messages(world: &World) -> &Messages<AnimationEvent> {
            world.resource::<Messages<AnimationEvent>>()
        }

        let (mut app, emitter) = audible_pilot()?;
        let step = FixedTime::DEFAULT_TIMESTEP;
        let mut markers = messages(app.world()).get_cursor_current();
        for _ in 0..12 {
            app.update_with_delta(step)?;
            assert!(markers.read(messages(app.world())).next().is_none());
        }
        assert_eq!(
            app.world().get::<AudioPlayback>(emitter).unwrap().state(),
            PlaybackState::Idle
        );

        app.world_mut()?
            .write_message(key_edge(KeyCode::KeyD, Pressed))
            .ok_or("input message queue is unavailable")?;
        let mut contacts = Vec::new();
        let mut audible = false;
        for _ in 0..28 {
            // Consume two fixed ticks per host frame and keep an independent marker cursor.
            app.update_with_delta(step * 2)?;
            let world = app.world();
            let rig = world.resource::<PilotRig>();
            for event in markers.read(messages(world)) {
                assert!(rig.is_footstep(event));
                assert_eq!(
                    world.get::<AudioPlayback>(emitter).unwrap().state(),
                    PlaybackState::Playing
                );
                contacts.push((event.time.as_millis(), event.marker_name.clone()));
            }
            audible |= world
                .resource::<AudioMixer>()
                .meter_snapshot()
                .get(&AudioBusId::SFX)
                .is_some_and(|meter| meter.peak_right > 0.01 && meter.peak_right > meter.peak_left);
        }
        let contacts: Vec<_> = contacts
            .iter()
            .map(|(time, name)| (*time, name.as_str()))
            .collect();
        assert_eq!(
            contacts,
            [
                (90, "footstep.right"),
                (450, "footstep.left"),
                (90, "footstep.right"),
            ]
        );
        assert!(audible);

        app.world_mut()?
            .write_message(key_edge(KeyCode::Space, Pressed))
            .ok_or("input message queue is unavailable")?;
        for _ in 0..14 {
            app.update_with_delta(step)?;
            assert!(!app.world().resource::<Run>().grounded);
            assert!(markers.read(messages(app.world())).next().is_none());
        }
        Ok(())
    }

    #[test]
    fn quick_rejump_restarts_the_once_clip() -> GameResult<()> {
        let (mut app, entity) = test_pilot()?;
        app.world_mut()?
            .resource_mut::<FixedInputReplay>()
            .start_recording(animation_digest);

        let step = FixedTime::DEFAULT_TIMESTEP;
        for _ in 0..12 {
            app.update_with_delta(step)?;
        }
        let pose = |app: &App| app.world().get::<Transform>(entity).unwrap().translation;
        let send_key = |app: &mut App, key, phase| -> GameResult<()> {
            app.world_mut()?
                .write_message(key_edge(key, phase))
                .ok_or("input message queue is unavailable")?;
            Ok(())
        };
        send_key(&mut app, KeyCode::KeyW, Pressed)?;
        app.update_with_delta(step)?;
        assert!(app.world().resource::<Run>().running);
        assert_eq!(
            app.world()
                .get::<AnimationGraphPlayer>(entity)
                .unwrap()
                .current_state(),
            Some("Run")
        );
        assert!(pose(&app).x > 0.0);
        send_key(&mut app, KeyCode::KeyW, Released)?;
        app.update_with_delta(step)?;

        let send_jump =
            |app: &mut App, phase| -> GameResult<()> { send_key(app, KeyCode::Space, phase) };
        send_jump(&mut app, Pressed)?;
        app.update_with_delta(step)?;
        assert!(!app.world().resource::<Run>().grounded);
        let player = app.world().get::<AnimationGraphPlayer>(entity).unwrap();
        assert_eq!(player.current_state(), Some("Jump"));
        assert_eq!(player.state_elapsed(), Some(step));
        let first_jump_pose = Vec3::X * step.as_secs_f32();
        assert!(pose(&app).abs_diff_eq(first_jump_pose, 1e-6));
        send_jump(&mut app, Released)?;
        for _ in 0..60 {
            app.update_with_delta(step)?;
            if app.world().resource::<Run>().grounded {
                break;
            }
        }
        assert!(app.world().resource::<Run>().grounded);
        let player = app.world().get::<AnimationGraphPlayer>(entity).unwrap();
        assert_eq!(player.current_state(), Some("Idle"));
        assert_eq!(player.state_elapsed(), Some(step));
        assert!(pose(&app).x > first_jump_pose.x);

        send_jump(&mut app, Pressed)?;
        app.update_with_delta(step)?;
        let player = app.world().get::<AnimationGraphPlayer>(entity).unwrap();
        assert!(!app.world().resource::<Run>().grounded);
        assert_eq!(player.current_state(), Some("Jump"));
        assert_eq!(player.state_elapsed(), Some(step));
        assert!(pose(&app).abs_diff_eq(first_jump_pose, 1e-6));
        app.step_fixed(step)?;
        let player = app.world().get::<AnimationGraphPlayer>(entity).unwrap();
        assert_eq!(player.current_state(), Some("Jump"));
        assert_eq!(player.state_elapsed(), Some(step * 2));

        let replay = app
            .world_mut()?
            .resource_mut::<FixedInputReplay>()
            .finish_recording()
            .unwrap();
        let ticks = replay.ticks().len();
        let (mut catch_up, entity) = test_pilot()?;
        catch_up
            .world_mut()?
            .resource_mut::<FixedInputReplay>()
            .start_playback(replay, animation_digest)?;
        for _ in 0..ticks - 3 {
            catch_up.update_with_delta(step)?;
        }
        // A single host frame covers landing, the second jump, and one further airborne step.
        catch_up.update_with_delta(step * 3)?;
        let world = catch_up.world();
        assert_eq!(
            world.resource::<FixedInputReplay>().playback_progress(),
            Some((ticks, ticks))
        );
        let player = world.get::<AnimationGraphPlayer>(entity).unwrap();
        assert_eq!(player.current_state(), Some("Jump"));
        assert_eq!(player.state_elapsed(), Some(step * 2));
        Ok(())
    }
}
