use std::{collections::HashSet, time::Duration};

use nara::{
    asset::{add_asset, image::AnisotropyClamp, load_asset_sync, model::ModelAsset},
    ecs::{bevy_ecs::hierarchy::Children, schedule::IntoScheduleConfigs},
    prelude::*,
    render3d::{ModelAnimations, ModelInstance3d, ModelScene3d, resolve_image_product},
    scene::animation::{AnimationSet, PropertyPlaybackMode},
};

use crate::{
    GameResult,
    simulation::{PLAYER_HALF_HEIGHT, PLAYER_RADIUS, Run},
};

const ROBOT: &str = "0193f300-657f-7000-8000-000000000001";
const FADE: Duration = Duration::from_millis(140);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Motion {
    Idle,
    Run,
    Jump,
}

#[derive(Component)]
struct PilotAnimation {
    clips: [Handle<PropertyAnimationClip>; 3],
    current: Motion,
}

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
    let clips = [
        animation(world, visuals, "Idle", PropertyPlaybackMode::Loop)?,
        animation(world, visuals, "Run", PropertyPlaybackMode::Loop)?,
        animation(world, visuals, "Jump", PropertyPlaybackMode::Once)?,
    ];
    let mut player = AnimationPlayer::new(clips[0]);
    player.clock = AnimationClock::Virtual;
    world.entity_mut(visuals).insert((
        player,
        PilotAnimation {
            clips,
            current: Motion::Idle,
        },
    ));
    world.insert_resource(PilotRig {
        player: visuals,
        joints: rig_joints,
    });
    app.add_systems(Update, animate.before(AnimationSet::Virtual))?;
    Ok(())
}

fn animation(
    world: &mut World,
    model: Entity,
    name: &str,
    mode: PropertyPlaybackMode,
) -> GameResult<Handle<PropertyAnimationClip>> {
    let handle = world
        .get::<ModelAnimations>(model)
        .and_then(|clips| clips.named(name))
        .ok_or_else(|| format!("Relay Vault's model has no {name} clip"))?;
    if mode == PropertyPlaybackMode::Once {
        return Ok(handle);
    }
    let clip = world
        .resource::<Assets<PropertyAnimationClip>>()
        .get(handle)
        .ok_or("loaded animation is not resident")?;
    let looped = PropertyAnimationClip::new(
        clip.duration(),
        mode,
        clip.tracks().to_vec(),
        clip.markers().to_vec(),
    )?;
    Ok(add_asset(world, looped)?)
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

fn animate(run: Res<Run>, mut animation: Query<(&mut PilotAnimation, &mut AnimationPlayer)>) {
    for (mut state, mut player) in &mut animation {
        if run.paused {
            player.pause();
            continue;
        }
        let next = if !run.grounded {
            Motion::Jump
        } else if run.running {
            Motion::Run
        } else {
            Motion::Idle
        };
        if state.current != next {
            state.current = next;
            let clip = state.clips[next as usize];
            if next == Motion::Jump {
                player.play(clip);
            } else {
                player.cross_fade_to(clip, FADE);
            }
        } else {
            player.resume();
        }
    }
}

#[cfg(test)]
mod tests {
    use nara::input::ButtonTransitionPhase::{Pressed, Released};

    use super::*;
    use crate::simulation::{self, key_edge};

    #[test]
    fn quick_rejump_restarts_the_once_clip() -> GameResult<()> {
        let mut app = App::new();
        app.add_plugins(DefaultPlugins::headless())?;
        simulation::install(&mut app)?;
        let world = app.world_mut()?;
        let make_clip =
            |mode| PropertyAnimationClip::new(Duration::from_secs(1), mode, Vec::new(), Vec::new());
        let idle = add_asset(world, make_clip(PropertyPlaybackMode::Loop)?)?;
        let jump = add_asset(world, make_clip(PropertyPlaybackMode::Once)?)?;
        let mut player = AnimationPlayer::new(idle);
        player.clock = AnimationClock::Virtual;
        let entity = world
            .spawn((
                player,
                PilotAnimation {
                    clips: [idle, idle, jump],
                    current: Motion::Idle,
                },
            ))
            .id();
        app.add_systems(Update, animate.before(AnimationSet::Virtual))?;

        let step = FixedTime::DEFAULT_TIMESTEP;
        for _ in 0..12 {
            app.update_with_delta(step)?;
        }
        let send_jump = |app: &mut App, phase| -> GameResult<()> {
            app.world_mut()?
                .write_message(key_edge(KeyCode::Space, phase))
                .ok_or("input message queue is unavailable")?;
            Ok(())
        };
        send_jump(&mut app, Pressed)?;
        app.update_with_delta(step)?;
        assert!(!app.world().resource::<Run>().grounded);
        send_jump(&mut app, Released)?;
        for _ in 0..60 {
            app.update_with_delta(step)?;
            if app.world().resource::<Run>().grounded {
                break;
            }
        }
        assert!(app.world().resource::<Run>().grounded);
        assert_eq!(
            app.world().get::<AnimationPlayer>(entity).unwrap().clip(),
            idle
        );

        send_jump(&mut app, Pressed)?;
        app.update_with_delta(step)?;
        let player = app.world().get::<AnimationPlayer>(entity).unwrap();
        assert!(!app.world().resource::<Run>().grounded);
        assert_eq!(player.clip(), jump);
        assert_eq!(player.elapsed(), step);
        Ok(())
    }
}
