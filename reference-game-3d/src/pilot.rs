use std::{
    collections::{HashMap, hash_map::Entry},
    sync::Arc,
    time::Duration,
};

use nara::{
    asset::{
        AssetProductRef, ImportedProductId, add_asset,
        image::AnisotropyClamp,
        load_asset_product_sync,
        model::{Material3dAsset, MeshAsset, ModelAsset, ModelNode, SkeletonAsset},
    },
    core::Affine3A,
    ecs::schedule::IntoScheduleConfigs,
    prelude::*,
    scene::animation::{AnimationSet, AnimationTargetEntities, PropertyPlaybackMode},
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
    let source: AssetId = ROBOT.parse()?;
    let model = product::<ModelAsset>(world, AssetProductRef::primary(source))?;
    let actor = world.resource::<Run>().actors.player;
    let local_poses = model
        .nodes()
        .iter()
        .map(transform)
        .collect::<GameResult<Vec<_>>>()?;
    let visuals = world
        .spawn((
            Name::new("Maintenance robot"),
            Transform3d::from_translation(-Vec3::Y * (PLAYER_HALF_HEIGHT + PLAYER_RADIUS)),
            ChildOf(actor),
        ))
        .id();
    let nodes: Vec<_> = model
        .nodes()
        .iter()
        .zip(local_poses)
        .map(|(node, pose)| world.spawn((Name::new(node.name.clone()), pose)).id())
        .collect();

    let mut rig_joints = Vec::new();
    let mut materials = HashMap::new();
    let mut compressed_albedo = false;
    let default_material = Arc::new(Material3dAsset::default());
    for (node, &entity) in model.nodes().iter().zip(&nodes) {
        let parent = node.parent.map_or(visuals, |index| nodes[index as usize]);
        world.entity_mut(entity).insert(ChildOf(parent));
        let skin = node
            .skin
            .as_ref()
            .map(|skin| -> GameResult<_> {
                let skeleton = product::<SkeletonAsset>(world, skin.skeleton)?;
                let joints: Vec<_> = skin
                    .joints
                    .iter()
                    .map(|&index| nodes[index as usize])
                    .collect();
                rig_joints.extend_from_slice(&joints);
                let skin = MeshSkin3d::new(Arc::clone(&skeleton), joints)?;
                Ok((skeleton, skin))
            })
            .transpose()?;
        for primitive in &node.primitives {
            let mesh = product::<MeshAsset>(world, primitive.mesh)?;
            let material = if let Some(reference) = primitive.material {
                match materials.entry(reference) {
                    Entry::Occupied(material) => Arc::clone(material.get()),
                    Entry::Vacant(material) => {
                        let (asset, compressed) = load_material(world, reference)?;
                        compressed_albedo |= compressed;
                        Arc::clone(material.insert(asset))
                    }
                }
            } else {
                Arc::clone(&default_material)
            };
            if let Some((skeleton, _)) = &skin {
                mesh.validate_skin(skeleton)?;
            }
            let mut draw = world.spawn((
                Mesh3d(mesh),
                StandardMaterial(material),
                Transform3d::default(),
                ChildOf(entity),
            ));
            if let Some((_, skin)) = &skin {
                draw.insert(skin.clone());
            }
        }
    }
    if rig_joints.len() < 2 || materials.len() < 2 {
        return Err("the cooked pilot needs a joint palette and distinct materials".into());
    }
    if !compressed_albedo {
        return Err("the cooked pilot needs a BC7 albedo with mipmaps and 8× anisotropy".into());
    }

    let clips = [
        animation(
            world,
            &model,
            source,
            "526af0fc-d090-50d7-b223-b713cc185f04",
            "Idle",
            PropertyPlaybackMode::Loop,
        )?,
        animation(
            world,
            &model,
            source,
            "6776df29-9c51-5557-b2c5-cb373c572931",
            "Run",
            PropertyPlaybackMode::Loop,
        )?,
        animation(
            world,
            &model,
            source,
            "502cf436-c78d-5b6a-9ed7-93a8cb174767",
            "Jump",
            PropertyPlaybackMode::Once,
        )?,
    ];
    let mut player = AnimationPlayer::new(clips[0]);
    player.clock = AnimationClock::Virtual;
    world.entity_mut(visuals).insert((
        player,
        PilotAnimation {
            clips,
            current: Motion::Idle,
        },
        AnimationTargetEntities::new(
            model
                .nodes()
                .iter()
                .zip(nodes)
                .map(|(node, entity)| (node.id, entity))
                .collect(),
        ),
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
    model: &ModelAsset,
    source: AssetId,
    id: &str,
    name: &str,
    mode: PropertyPlaybackMode,
) -> GameResult<Handle<PropertyAnimationClip>> {
    // These references select Baozi's named clip products independently of the clip order.
    let reference =
        AssetProductRef::from_asset_id(source, ImportedProductId::parse_subproduct(id)?);
    if !model.animation_clips().contains(&reference) {
        return Err(format!("Relay Vault's model has no {name} clip").into());
    }
    let handle = load_asset_product_sync::<PropertyAnimationClip>(world, reference)?;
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

fn load_material(
    world: &mut World,
    reference: AssetProductRef,
) -> GameResult<(Arc<Material3dAsset>, bool)> {
    let material = product::<Material3dAsset>(world, reference)?;
    for (texture, _) in material.dependencies() {
        load_asset_product_sync::<ImageAsset>(world, texture)?;
    }
    let mut descriptor = material.descriptor().clone();
    let Some(base) = descriptor.base_color_texture.as_mut() else {
        return Ok((material, false));
    };
    let image = product::<ImageAsset>(world, base.image)?;
    base.sampler.anisotropy_clamp = AnisotropyClamp::new(8)?;
    let compressed = image.format() == ImageFormat::Bc7
        && image.mip_level_count() > 1
        && base.sampler.effective_anisotropy_clamp().get() == 8;
    Ok((Arc::new(Material3dAsset::new(descriptor)?), compressed))
}

fn transform(node: &ModelNode) -> GameResult<Transform3d> {
    let matrix = node.local_transform;
    if matrix.matrix3.determinant() == 0.0 {
        return Err(format!("pilot node '{}' has a singular transform", node.name).into());
    }
    let (scale, rotation, translation) = matrix.to_scale_rotation_translation();
    if !Affine3A::from_scale_rotation_translation(scale, rotation, translation)
        .abs_diff_eq(matrix, 1e-4)
    {
        return Err(format!("pilot node '{}' has a sheared transform", node.name).into());
    }
    Ok(Transform3d {
        scale,
        rotation,
        translation,
    })
}

fn product<T: Asset + Clone>(world: &mut World, reference: AssetProductRef) -> GameResult<Arc<T>> {
    let handle = load_asset_product_sync::<T>(world, reference)?;
    world
        .resource::<Assets<T>>()
        .get(handle)
        .cloned()
        .map(Arc::new)
        .ok_or_else(|| format!("loaded product {reference} is not resident").into())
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
