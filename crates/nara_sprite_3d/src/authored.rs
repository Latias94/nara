use crate::{
    Sprite3d, Sprite3dFacingMode, Sprite3dOccludedSilhouette, Sprite3dShadowPolicy,
    Sprite3dSortMode,
};
use nara_app::{App, CoreStage, PluginError};
use nara_asset::{
    AssetLoadSet, AssetProductRef, AssetServer, AssetSlot, AssetStates, Assets,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
};
use nara_core::{EntityUuid, Vec2};
use nara_ecs::{
    Commands, Component, DetectChanges, Entity, EntityWorldMut, IntoScheduleConfigs, Or, Query,
    Ref, Res, ResMut, With, World,
};
use nara_scene::{SceneUpdateSet, components::SceneAssetLinks, spatial::SpatialTaskSet};
use nara_sprite_anim::{SpriteAnimationSet, TextureRegion, validate_sprite_animation_clip};
use std::sync::{Arc, OnceLock};

pub use nara_scene::components::{
    Sprite3dFacingModeSource, Sprite3dOccludedSilhouetteSource, Sprite3dShadowPolicySource,
    Sprite3dSortModeSource, Sprite3dSource,
};

pub(super) fn install(app: &mut App) -> Result<(), PluginError> {
    nara_scene::register_scene_dependency_kinds(app, Sprite3dSource::visit_asset_links)?;
    nara_scene::register_scene_dependency_validator(app, validate_resident_flipbook)?;
    app.add_systems(
        CoreStage::TaskUpdate,
        hydrate_sprite3d_sources
            .in_set(SpatialTaskSet::Sprites3d)
            .after(AssetLoadSet::Publish)
            .after(SceneUpdateSet),
    )?;
    Ok(())
}

fn validate_resident_flipbook(
    world: &World,
    entity: EntityUuid,
    source: &Sprite3dSource,
) -> Result<(), String> {
    let Some(id) = source.flipbook else {
        return Ok(());
    };
    let set = world
        .get_resource::<AssetServer>()
        .and_then(|server| server.get_product_handle(AssetProductRef::primary(id)))
        .and_then(|handle| {
            world
                .get_resource::<Assets<SpriteAnimationSet>>()?
                .get(handle)
        });
    validate_sprite_animation_clip(
        entity,
        id,
        source.resolved_flipbook_clip().unwrap_or_default(),
        set,
    )
    .map_err(|error| error.to_string())
}

fn white_pixel() -> AssetSlot<ImageAsset> {
    static WHITE: OnceLock<Arc<ImageAsset>> = OnceLock::new();
    AssetSlot::Inline(
        WHITE
            .get_or_init(|| {
                Arc::new(
                    ImageAsset::new(
                        ImageExtent::new(1, 1),
                        ImageFormat::Rgba8,
                        ImageColorSpace::Linear,
                        vec![255; 4],
                    )
                    .expect("one RGBA8 pixel"),
                )
            })
            .clone(),
    )
}

impl From<&Sprite3dSource> for Sprite3d {
    fn from(s: &Sprite3dSource) -> Self {
        Self {
            image: s.image.map_or_else(white_pixel, AssetSlot::Product),
            normal_map: s.normal_map.map(AssetSlot::Product),
            uv_rect: s.uv_rect.map_or(TextureRegion::FULL, |v| {
                TextureRegion::new(Vec2::new(v.x, v.y), Vec2::new(v.z, v.w))
            }),
            render_layers: Default::default(),
            size: s.size,
            pivot: s.pivot,
            trim_offset: s.trim_offset,
            flip_x: s.flip_x,
            flip_y: s.flip_y,
            tint: s.tint,
            flash_white: s.flash_white,
            outline_color: s.outline_color,
            outline_width_texels: s.outline_width_texels,
            alpha_cutoff: s.alpha_cutoff,
            normal_bend: s.normal_bend,
            wrap_diffuse: s.wrap_diffuse,
            rim_color: s.rim_color,
            rim_strength: s.rim_strength,
            reactive_strength: s.reactive_strength,
            bloom_contribution: s.bloom_contribution,
            filter_mode: s.filter_mode,
            depth_map: None,
            cast_local_shadows: s.cast_local_shadows,
            receive_shadows: s.receive_shadows,
            directional_shadow_strength: s.directional_shadow_strength,
            min_diffuse_luminance: s.min_diffuse_luminance,
            max_diffuse_multiplier: s.max_diffuse_multiplier,
            double_sided: s.double_sided,
            sort_order: s.sort_order,
            facing_mode: match s.facing_mode {
                Sprite3dFacingModeSource::Fixed => Sprite3dFacingMode::Fixed,
                Sprite3dFacingModeSource::Spherical => Sprite3dFacingMode::Spherical,
                Sprite3dFacingModeSource::CylindricalY => Sprite3dFacingMode::CylindricalY,
                Sprite3dFacingModeSource::TiltedCylindrical { pitch_compensation } => {
                    Sprite3dFacingMode::TiltedCylindrical { pitch_compensation }
                }
            },
            shadow_policy: match s.shadow_policy {
                Sprite3dShadowPolicySource::None => Sprite3dShadowPolicy::None,
                Sprite3dShadowPolicySource::FollowTransform => {
                    Sprite3dShadowPolicy::FollowTransform
                }
                Sprite3dShadowPolicySource::FaceLight => Sprite3dShadowPolicy::FaceLight,
                Sprite3dShadowPolicySource::ShadowProxy { size, y_offset } => {
                    Sprite3dShadowPolicy::ShadowProxy { size, y_offset }
                }
            },
            sort_mode: match s.sort_mode {
                Sprite3dSortModeSource::Default => Sprite3dSortMode::Default,
                Sprite3dSortModeSource::FootY { bias } => Sprite3dSortMode::FootY { bias },
            },
            occluded_silhouette: s.occluded_silhouette.map(|rim| Sprite3dOccludedSilhouette {
                color: rim.color,
                strength: rim.strength,
                min_depth_gap: rim.min_depth_gap,
                outline_width_texels: rim.outline_width_texels,
            }),
        }
    }
}

#[derive(Component)]
struct HydratedSprite3d {
    owns_sprite: bool,
    generation: Option<u64>,
}

// Replacing the component through ECS insertion transfers ownership to the caller.
pub(super) fn discard_sprite(
    mut world: nara_ecs::bevy_ecs::world::DeferredWorld<'_>,
    context: nara_ecs::bevy_ecs::lifecycle::HookContext,
) {
    if let Some(mut state) = world.get_mut::<HydratedSprite3d>(context.entity) {
        state.owns_sprite = false;
    }
}

type Sources<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Option<Ref<'static, Sprite3dSource>>,
        Option<&'static mut HydratedSprite3d>,
        Option<&'static mut Sprite3d>,
    ),
    Or<(With<Sprite3dSource>, With<HydratedSprite3d>)>,
>;

fn hydrate_sprite3d_sources(
    mut commands: Commands,
    mut sources: Sources,
    mut server: Option<ResMut<AssetServer>>,
    states: Option<Res<AssetStates>>,
    images: Option<Res<Assets<ImageAsset>>>,
) {
    let generation = server
        .as_deref()
        .map(AssetServer::runtime_source_generation);
    for (entity, source, mut previous, sprite) in &mut sources {
        let Some(source) = source else {
            commands
                .entity(entity)
                .queue_silenced(|mut entity: EntityWorldMut| {
                    if !entity.contains::<Sprite3dSource>()
                        && entity
                            .take::<HydratedSprite3d>()
                            .is_some_and(|state| state.owns_sprite)
                    {
                        entity.remove::<Sprite3d>();
                    }
                });
            continue;
        };
        let owns_sprite = sprite.is_none() || previous.as_ref().is_some_and(|p| p.owns_sprite);
        if owns_sprite {
            if let Some(server) = server.as_deref_mut() {
                let remounted = previous
                    .as_ref()
                    .is_some_and(|p| p.generation != generation);
                for reference in [source.image, source.normal_map].into_iter().flatten() {
                    let _ = nara_asset::AssetResolver::<ImageAsset>::request_from(
                        &AssetSlot::Product(reference),
                        server,
                        states.as_deref(),
                        images.as_deref(),
                        remounted,
                    );
                }
            }
            if let Some(mut sprite) = sprite {
                if source.is_changed() {
                    *sprite = Sprite3d::from(&*source);
                }
            } else {
                commands
                    .entity(entity)
                    .insert_if_new(Sprite3d::from(&*source));
            }
        }
        if let Some(state) = previous.as_mut() {
            if state.owns_sprite != owns_sprite || state.generation != generation {
                **state = HydratedSprite3d {
                    owns_sprite,
                    generation,
                };
            }
        } else {
            commands.entity(entity).insert(HydratedSprite3d {
                owns_sprite,
                generation,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn absent_asset_server_reports_unavailable_flipbook() {
        let entity = "0193a100-1111-7000-8000-000000000003".parse().unwrap();
        let source = Sprite3dSource {
            flipbook: Some("0193a100-1111-7000-8000-000000000004".parse().unwrap()),
            flipbook_clip: Some("idle".into()),
            ..Default::default()
        };
        assert!(validate_resident_flipbook(&World::new(), entity, &source).is_err());
    }
}
