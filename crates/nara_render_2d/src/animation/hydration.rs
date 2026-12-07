use nara_app::{App, CoreStage, PluginError};
use nara_asset::{
    AssetError, AssetLoadSet, AssetProductRef, AssetServer, AssetSlotRevision, AssetStates, Assets,
    Handle, ImportedProductId,
};
use nara_core::{AssetId, EntityUuid};
use nara_ecs::{
    Commands, Component, DetectChanges, DetectChangesMut, Entity, EntityWorldMut,
    IntoScheduleConfigs, Or, Query, Res, ResMut, With, World,
    bevy_ecs::error::{BevyError, warn},
    schedule::SystemSet,
};
use nara_scene::{
    SceneUpdateSet, components::SpriteAnimatorSource, register_scene_dependency_validator,
};

use super::{
    SpriteAnimationSet, SpriteAnimator, animator::sync_clip_state, validate_sprite_animation_clip,
};
use crate::sprite::Sprite;

/// Hydrates authored sprite animators and samples their regions in `TaskUpdate`.
/// Runs after asset publication, scene switches, and authored sprite hydration when installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub struct SpriteAnimationHydrationSet;

pub(super) fn install(app: &mut App) -> Result<(), PluginError> {
    let hydration = hydrate_animators
        .in_set(SpriteAnimationHydrationSet)
        .after(AssetLoadSet::Publish)
        .after(SceneUpdateSet);
    #[cfg(feature = "sprite-source-hydration")]
    let hydration = hydration.after(crate::sprite::SpriteSourceHydrationSet);
    app.add_systems(CoreStage::TaskUpdate, hydration)?;
    register_scene_dependency_validator(app, validate_resident_clip)
}

fn animation_set_handle(server: &AssetServer, id: AssetId) -> Option<Handle<SpriteAnimationSet>> {
    let product = AssetProductRef::new(id.into(), ImportedProductId::PRIMARY).ok()?;
    server.get_product_handle(product)
}

fn validate_resident_clip(
    world: &World,
    entity: EntityUuid,
    source: &SpriteAnimatorSource,
) -> Result<(), String> {
    let server = world.resource::<AssetServer>();
    let sets = world.resource::<Assets<SpriteAnimationSet>>();
    let set = animation_set_handle(server, source.set).and_then(|handle| sets.get(handle));
    validate_sprite_animation_clip(entity, source.set, &source.clip, set)
        .map_err(|error| error.to_string())
}

#[derive(Component)]
struct AnimatorRequest {
    id: AssetId,
    source_generation: u64,
    handle: Option<Handle<SpriteAnimationSet>>,
    applied_clip: Option<String>,
    sampled_revision: Option<AssetSlotRevision>,
}

type AnimatorSources<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Option<&'static SpriteAnimatorSource>,
        Option<&'static mut SpriteAnimator>,
        Option<&'static mut Sprite>,
        Option<&'static mut AnimatorRequest>,
    ),
    Or<(With<SpriteAnimatorSource>, With<AnimatorRequest>)>,
>;

fn hydrate_animators(
    mut commands: Commands,
    mut sources: AnimatorSources,
    mut server: ResMut<AssetServer>,
    states: Res<AssetStates>,
    assets: Res<Assets<SpriteAnimationSet>>,
) {
    let source_generation = server.runtime_source_generation();
    for (entity, source, mut animator, sprite, mut cached) in &mut sources {
        let Some(source) = source else {
            commands
                .entity(entity)
                .queue_silenced(|mut entity: EntityWorldMut| {
                    if entity.contains::<SpriteAnimatorSource>() {
                        return;
                    }
                    if entity
                        .get::<SpriteAnimator>()
                        .is_some_and(|animator| animator.generated_by_source)
                    {
                        entity.remove::<SpriteAnimator>();
                    }
                    entity.remove::<AnimatorRequest>();
                });
            continue;
        };

        let refresh = cached.as_deref().is_none_or(|request| {
            request.id != source.set
                || request.source_generation != source_generation
                || request.handle.is_some_and(|handle| {
                    assets.get(handle).is_none()
                        && states.missing_asset_load_version(handle.id()).is_some()
                })
        });
        let mut next = None;
        let request = cached.as_deref_mut().unwrap_or_else(|| {
            next.insert(AnimatorRequest {
                id: source.set,
                source_generation,
                handle: None,
                applied_clip: None,
                sampled_revision: None,
            })
        });
        if refresh {
            // A remount changes where future loads read. Published sets keep their handles.
            let handle = animation_set_handle(&server, source.set)
                .filter(|&handle| assets.get(handle).is_some())
                .or_else(|| match server.load_id(source.set) {
                    Ok(handle) => Some(handle),
                    Err(AssetError::MissingRuntimeSource) => None,
                    Err(error) => {
                        commands.queue_handled(
                            move |_: &mut World| -> Result<(), BevyError> {
                                Err(BevyError::warning(format!(
                                    "sprite animator source on {entity} could not load its set: {error}"
                                )))
                            },
                            warn,
                        );
                        None
                    }
                });
            if request.id != source.set || request.handle != handle {
                request.applied_clip = None;
            }
            request.id = source.set;
            request.source_generation = source_generation;
            request.handle = handle;
        }

        let mut generated = None;
        if let Some(handle) = request.handle
            && (request.applied_clip.as_deref() != Some(source.clip.as_str()) || animator.is_none())
            && assets
                .get(handle)
                .is_some_and(|set| set.get(&source.clip).is_some())
        {
            if let Some(animator) = animator.as_deref_mut() {
                animator.apply_source(handle, &source.clip);
            } else {
                let mut animator = SpriteAnimator::new(handle, source.clip.as_str());
                animator.generated_by_source = true;
                generated = Some(animator);
            }
            request.applied_clip = Some(source.clip.clone());
            request.sampled_revision = None;
        }
        if let Some(current) = generated.as_ref().or(animator.as_deref()) {
            let revision = assets.slot_revision(current.set());
            // Runtime clip changes and restarts can occur without either playback schedule running.
            let resample = request.sampled_revision.as_ref() != Some(&revision)
                || animator
                    .as_ref()
                    .is_some_and(|animator| animator.is_changed())
                || sprite.as_ref().is_some_and(|sprite| sprite.is_added());
            if resample && let Some(set) = assets.get(current.set()) {
                let clip = set.get(current.clip());
                let region = clip.map(|clip| clip.sample(current.elapsed()).region);
                if let Some(animator) = animator.as_mut() {
                    sync_clip_state(animator, clip.is_some());
                }
                if let Some(sprite) = sprite {
                    sprite
                        .map_unchanged(|sprite| &mut sprite.texture_region)
                        .set_if_neq(region);
                }
                request.sampled_revision = Some(revision);
            }
        }
        if let Some(animator) = generated {
            commands.entity(entity).try_insert_if_new(animator);
        }
        if let Some(next) = next {
            commands.entity(entity).try_insert(next);
        }
    }
}
