//! Shared CPU animation and its 2D presentation adapter.
use crate::sprite::Sprite;
use nara_app::{App, CoreStage, Plugin, PluginDeclaration, PluginError};
use nara_ecs::{Entity, IntoScheduleConfigs, Query};
pub use nara_sprite_anim::*;

/// Projects sampled CPU frames into 2D sprites.
#[derive(Debug, Default, Clone, Copy)]
pub struct SpriteAnimation2dProjectionPlugin;

impl Plugin for SpriteAnimation2dProjectionPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration = PluginDeclaration::new(
            nara_app::PluginId::new("nara.sprite-animation-2d-projection"),
            nara_app::PluginCategory::Runtime,
        )
        .with_rollback_compatibility(nara_app::RollbackCompatibility::Checkpointable)
        .requires_plugins(&[SPRITE_ANIMATION_PLUGIN_ID]);
        &DECLARATION
    }
    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.insert_resource(SpriteProjectionHooks {
            capture: capture_projection,
            reset: restore_authored_region,
        })?;
        for stage in [CoreStage::FixedUpdate, CoreStage::Update] {
            app.add_systems(
                stage,
                project
                    .in_set(SpriteAnimationUpdateSet)
                    .after(SpriteFrameSampleSet),
            )?;
        }
        let task = project
            .in_set(nara_scene::spatial::SpatialTaskSet::SpriteProjection)
            .after(SpriteFrameSampleSet);
        #[cfg(feature = "sprite-source-hydration")]
        let task = task.after(crate::sprite::SpriteSourceHydrationSet);
        #[cfg(all(feature = "sprite-source-hydration", feature = "animation-scene"))]
        app.configure_sets(
            CoreStage::TaskUpdate,
            SpriteAnimationHydrationSet.after(crate::sprite::SpriteSourceHydrationSet),
        )?;
        app.add_systems(CoreStage::TaskUpdate, task)?;
        Ok(())
    }
}

fn project(
    sampled: nara_ecs::Res<SampledSpriteFrames>,
    mut sprites: Query<(&SpriteFrameState, &mut Sprite), nara_ecs::With<SpriteAnimator>>,
) {
    for &entity in sampled.entities() {
        let Ok((state, mut sprite)) = sprites.get_mut(entity) else {
            continue;
        };
        if sprite.texture_region != state.region {
            sprite.texture_region = state.region;
        }
        if sprite.frame_layout != state.layout {
            sprite.frame_layout.clone_from(&state.layout);
        }
    }
}

fn restore_authored_region(entity: &mut nara_ecs::EntityWorldMut<'_>) {
    let region = entity
        .get::<nara_scene::components::SpriteSource>()
        .and_then(Sprite::source_region);
    if let Some(mut sprite) = entity.get_mut::<Sprite>() {
        sprite.frame_layout = None;
        sprite.texture_region = region;
    }
}

fn capture_projection(w: &nara_ecs::World, owners: &[Entity]) -> nara_app::FixedComponentRestore {
    let mut regions = std::collections::HashMap::new();
    if let Some(mut query) =
        w.try_query_filtered::<(Entity, &Sprite), nara_ecs::Allow<nara_ecs::Disabled>>()
    {
        regions.extend(
            query
                .iter(w)
                .map(|(e, s)| (e, (s.texture_region, s.frame_layout.clone()))),
        );
    }
    let owners = owners.to_vec();
    Box::new(move |w, phase, extra| {
        if phase == nara_app::FixedRestorePhase::Finalize {
            for &e in owners.iter().chain(extra) {
                if let Some((region, layout)) = regions.get(&e)
                    && let Some(mut sprite) = w.get_mut::<Sprite>(e)
                    && (sprite.texture_region != *region || sprite.frame_layout != *layout)
                {
                    sprite.texture_region = *region;
                    sprite.frame_layout.clone_from(layout);
                }
            }
        }
        Ok(())
    })
}
