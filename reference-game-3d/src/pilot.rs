use std::{collections::HashSet, time::Duration};

use nara::{
    app::{App, CoreStage, FixedUpdateSet},
    asset::{
        Handle, add_asset,
        image::{AnisotropyClamp, ImageFormat},
        load_asset_sync,
        model::ModelAsset,
    },
    core::Vec3,
    ecs::{
        Entity, Query, Res, Resource, World, bevy_ecs::error::BevyError,
        schedule::IntoScheduleConfigs,
    },
    render3d::{
        MeshSkin3d, ModelAnimations, ModelInstance3d, ModelScene3d, StandardMaterial,
        resolve_image_product,
    },
    scene::{
        Name,
        animation::{
            AnimationSet, PropertyAnimationClip, PropertyPlaybackMode,
            graph::{
                AnimCondition, AnimParam, AnimParameter, AnimationGraph, AnimationGraphError,
                AnimationGraphPlayer, AnimationNode, AnimationState, ClipNode, StateMachineNode,
                StateTransition,
            },
        },
        spatial::{ChildOf, Children, Transform3d},
    },
};

use crate::{
    GameResult,
    simulation::{AdvanceRun, PLAYER_HALF_HEIGHT, PLAYER_RADIUS, Run},
};

const ROBOT: &str = "0193f300-657f-7000-8000-000000000001";
const FADE: Duration = Duration::from_millis(140);
const GROUNDED: &str = "grounded";
const RUNNING: &str = "running";

#[derive(Resource)]
pub(crate) struct PilotRig {
    pub(crate) player: Entity,
    pub(crate) joints: Vec<Entity>,
}

pub(crate) fn install(app: &mut App) -> GameResult<()> {
    let world = app.world_mut()?;
    let model = load_asset_sync::<ModelAsset>(world, ROBOT.parse()?)?;
    let actor = world.resource::<Run>().actors.player;
    let visuals = world
        .spawn((
            Name::new("Maintenance robot"),
            Transform3d::from_translation(-Vec3::Y * (PLAYER_HALF_HEIGHT + PLAYER_RADIUS)),
            ChildOf(actor),
        ))
        .id();
    let mut scene = ModelScene3d::new(model);
    scene.overrides.albedo_anisotropy = Some(AnisotropyClamp::new(8)?);
    scene.instantiate(world, visuals)?;
    let rig_joints = validate_pilot(world, visuals)?;
    let animations = world
        .get::<ModelAnimations>(visuals)
        .ok_or("the pilot model has no animation references")?;
    let clip = |name| {
        animations
            .named(name)
            .ok_or_else(|| format!("Relay Vault's model has no {name} clip"))
    };
    let graph = pilot_graph(clip("Idle")?, clip("Run")?, clip("Jump")?)?;
    let player = AnimationGraphPlayer::new(add_asset(world, graph)?);
    world.entity_mut(visuals).insert(player);
    world.insert_resource(PilotRig {
        player: visuals,
        joints: rig_joints,
    });
    install_animation_tick(app)?;
    Ok(())
}

fn install_animation_tick(app: &mut App) -> GameResult<()> {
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

    let state = |name: &str, clip, mode| AnimationState {
        name: name.into(),
        node: ClipNode::new(clip).with_mode(mode).into(),
    };
    let condition = |parameter: &str, value| AnimCondition::Bool {
        parameter: parameter.into(),
        value,
    };
    let transition = |to, conditions, crossfade| StateTransition {
        from: None,
        to,
        conditions,
        exit_time: None,
        crossfade,
    };

    AnimationGraph::new(
        AnimationNode::StateMachine(StateMachineNode {
            initial: IDLE,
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

fn validate_pilot(world: &World, root: Entity) -> GameResult<Vec<Entity>> {
    let model = world
        .get::<ModelInstance3d>(root)
        .ok_or("the pilot model is missing")?;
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
        if let Some(StandardMaterial(material)) = world.get::<StandardMaterial>(child) {
            materials.insert(std::sync::Arc::as_ptr(material));
            if let Some(base) = material.descriptor().base_color_texture.as_ref()
                && let Some(image) = resolve_image_product(world, base.image)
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
    Ok(joints)
}

fn animate(
    run: Res<Run>,
    rig: Res<PilotRig>,
    mut animation: Query<&mut AnimationGraphPlayer>,
) -> Result<(), BevyError> {
    let mut player = animation.get_mut(rig.player)?;
    if run.paused {
        player.pause();
    } else {
        player.set_parameter(GROUNDED, AnimParam::Bool(run.grounded))?;
        player.set_parameter(RUNNING, AnimParam::Bool(run.running))?;
        player.resume();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use nara::{
        DefaultPlugins,
        app::FixedTime,
        input::{
            ButtonTransitionPhase::{Pressed, Released},
            KeyCode,
            replay::FixedInputReplay,
        },
        reflect::{ComponentTypeId, Schema},
        scene::animation::{Easing, KeyframeValue, PropertyKeyframe, PropertyTrack},
    };

    use super::*;
    use crate::simulation::{self, key_edge};

    fn test_pilot() -> GameResult<(App, Entity)> {
        let mut app = App::new();
        app.add_plugins(DefaultPlugins::headless())?;
        simulation::install(&mut app)?;
        let world = app.world_mut()?;
        let make_clip = |end_x| -> GameResult<PropertyAnimationClip> {
            let duration = Duration::from_secs(1);
            let key = |time, x| {
                PropertyKeyframe::new(time, KeyframeValue::Vec3(Vec3::X * x), Easing::Linear)
            };
            let track = PropertyTrack::new(
                None,
                ComponentTypeId::new(Transform3d::COMPONENT_ID),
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
        let idle = add_asset(world, make_clip(0.0)?)?;
        let run = add_asset(world, make_clip(2.0)?)?;
        let jump = add_asset(world, make_clip(1.0)?)?;
        let graph = add_asset(world, pilot_graph(idle, run, jump)?)?;
        let player = AnimationGraphPlayer::new(graph);
        let entity = world.spawn((Transform3d::default(), player)).id();
        world.insert_resource(PilotRig {
            player: entity,
            joints: vec![],
        });
        install_animation_tick(&mut app)?;
        Ok((app, entity))
    }

    fn animation_digest(world: &World) -> [u8; 32] {
        let entity = world.resource::<PilotRig>().player;
        let player = world.get::<AnimationGraphPlayer>(entity).unwrap();
        let x = world.get::<Transform3d>(entity).unwrap().translation.x;
        let mut digest = blake3::Hasher::new();
        digest.update(player.current_state().unwrap_or_default().as_bytes());
        digest.update(
            &player
                .state_elapsed()
                .unwrap_or_default()
                .as_nanos()
                .to_le_bytes(),
        );
        digest.update(&x.to_bits().to_le_bytes());
        *digest.finalize().as_bytes()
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
        let pose = |app: &App| app.world().get::<Transform3d>(entity).unwrap().translation;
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
