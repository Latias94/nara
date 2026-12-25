use nara_app::{App, CoreStage, PluginError};
use nara_asset::{
    AssetError, AssetLoadSet, AssetProductRef, AssetServer, AssetStates, Assets, Handle,
};
use nara_core::{AssetId, EntityUuid};
use nara_ecs::{
    Commands, Component, Entity, EntityWorldMut, IntoScheduleConfigs, Or, Query, Res, ResMut, With,
    World,
    bevy_ecs::error::{BevyError, warn},
    schedule::SystemSet,
};
use nara_scene::{
    SceneUpdateSet,
    components::{SceneAssetLinks, Sprite3dSource, SpriteAnimatorSource},
    register_scene_dependency_kinds, register_scene_dependency_validator,
};

use super::{
    AnimatorOrigin, AnimatorSourceToken, SpriteAnimationSet, SpriteAnimator, SpriteFrameState,
    validate_sprite_animation_clip,
};

/// Hydrates authored sprite animators and samples their regions in `TaskUpdate`.
/// Runs after asset publication, and scene switches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub struct SpriteAnimationHydrationSet;

pub(super) fn install(app: &mut App) -> Result<(), PluginError> {
    app.configure_sets(
        CoreStage::TaskUpdate,
        SpriteAnimationHydrationSet.in_set(nara_scene::spatial::SpatialTaskSet::SpriteAnimation),
    )?;
    let hydration = hydrate_animators
        .in_set(SpriteAnimationHydrationSet)
        .after(AssetLoadSet::Publish)
        .after(SceneUpdateSet);
    app.add_systems(CoreStage::TaskUpdate, hydration)?;
    register_scene_dependency_kinds(app, SpriteAnimatorSource::visit_asset_links)?;
    register_scene_dependency_validator(app, validate_resident_clip)
}

fn animation_set_handle(server: &AssetServer, id: AssetId) -> Option<Handle<SpriteAnimationSet>> {
    let product = AssetProductRef::primary(id);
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
    token: AnimatorSourceToken,
    previous_frame: Option<SpriteFrameState>,
    sibling: bool,
}

/// A standalone animator overrides the inline 3D binding, including its clip.
pub fn effective_flipbook_binding<'a>(
    sibling: Option<&'a SpriteAnimatorSource>,
    sprite: Option<&'a Sprite3dSource>,
) -> Option<(AssetId, &'a str)> {
    if let Some(source) = sibling {
        return Some((source.set, &source.clip));
    }
    let sprite = sprite?;
    Some((sprite.flipbook?, sprite.resolved_flipbook_clip()?))
}

/// Release an animator generated for one authored source. The current animator and its token
/// are checked before any component is removed, so a procedural replacement survives source
/// removal. A saved frame is restored, a generated frame is removed, and the projection reset
/// hook always runs for an owned release.
fn release_source_animator(entity: &mut EntityWorldMut<'_>) {
    let Some(request) = entity.take::<AnimatorRequest>() else {
        return;
    };
    if !entity
        .get::<SpriteAnimator>()
        .is_some_and(|animator| animator.origin() == AnimatorOrigin::Authored(request.token))
    {
        return;
    }
    entity.remove::<SpriteAnimator>();
    if let Some(saved) = request.previous_frame {
        entity.insert(saved);
    } else {
        entity.remove::<SpriteFrameState>();
    }
    if let Some(reset) = entity
        .world()
        .get_resource::<super::SpriteProjectionHooks>()
        .map(|hooks| hooks.reset)
    {
        reset(entity);
    }
}

type AnimatorSources<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Option<&'static SpriteAnimatorSource>,
        Option<&'static Sprite3dSource>,
        Option<&'static SpriteFrameState>,
        Option<&'static mut SpriteAnimator>,
        Option<&'static mut AnimatorRequest>,
    ),
    Or<(
        With<SpriteAnimatorSource>,
        With<Sprite3dSource>,
        With<AnimatorRequest>,
    )>,
>;

fn hydrate_animators(
    mut commands: Commands,
    mut sources: AnimatorSources,
    mut server: ResMut<AssetServer>,
    states: Res<AssetStates>,
    assets: Res<Assets<SpriteAnimationSet>>,
) {
    let source_generation = server.runtime_source_generation();
    for (entity, sibling, sprite, frame, mut animator, mut cached) in &mut sources {
        let Some((id, clip)) = effective_flipbook_binding(sibling, sprite) else {
            if cached.is_some() {
                commands
                    .entity(entity)
                    .queue_silenced(|mut entity: EntityWorldMut| {
                        if effective_flipbook_binding(entity.get(), entity.get()).is_none() {
                            release_source_animator(&mut entity);
                        }
                    });
            }
            continue;
        };
        let sibling = sibling.is_some();
        if !sibling
            && animator.as_ref().is_some_and(|animator| {
                cached
                    .as_ref()
                    .is_none_or(|req| animator.origin() != AnimatorOrigin::Authored(req.token))
            })
        {
            continue;
        }
        let refresh = cached.as_deref().is_none_or(|request| {
            request.id != id
                || request.source_generation != source_generation
                || request.handle.is_some_and(|handle| {
                    assets.get(handle).is_none()
                        && states.missing_asset_load_version(handle.id()).is_some()
                })
        });
        let mut next = None;
        let request = cached.as_deref_mut().unwrap_or_else(|| {
            next.insert(AnimatorRequest {
                id,
                source_generation,
                handle: None,
                applied_clip: None,
                token: AnimatorSourceToken::fresh(),
                previous_frame: None,
                sibling,
            })
        });
        if refresh {
            // A remount changes where future loads read. Published sets keep their handles.
            let handle = animation_set_handle(&server, id)
                .filter(|&handle| assets.get(handle).is_some())
                .or_else(|| match server.load_id(id) {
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
            if request.id != id || request.handle != handle {
                request.applied_clip = None;
            }
            request.id = id;
            request.source_generation = source_generation;
            request.handle = handle;
        }

        if request.sibling != sibling {
            request.sibling = sibling;
            request.applied_clip = None;
        }
        if let Some(handle) = request.handle
            && (request.applied_clip.as_deref() != Some(clip) || animator.is_none())
            && assets
                .get(handle)
                .is_some_and(|set| set.get(clip).is_some())
        {
            if let Some(animator) = animator.as_deref_mut() {
                animator.apply_source(handle, clip);
            } else {
                let mut animator = SpriteAnimator::new(handle, clip);
                animator.mark_authored(request.token);
                request.previous_frame = frame.cloned();
                commands.entity(entity).insert_if_new(animator);
            }
            request.applied_clip = Some(clip.to_owned());
        }
        if let Some(next) = next {
            commands.entity(entity).try_insert(next);
        }
    }
}
