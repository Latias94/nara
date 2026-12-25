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
    Commands, Component, DetectChanges, Entity, Has, IntoScheduleConfigs, Or, Query, Ref, Res,
    ResMut, With, World,
};
use nara_scene::{
    SceneUpdateSet,
    components::{SceneAssetLinks, SpriteAnimatorSource},
    spatial::SpatialTaskSet,
};
use nara_sprite_anim::{
    SpriteAnimationSet, SpriteAnimator, SpriteFrameState, TextureRegion,
    validate_sprite_animation_clip,
};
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
            .in_set(SpatialTaskSet::Sprites)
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
        .resource::<AssetServer>()
        .get_product_handle(AssetProductRef::primary(id))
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
            sharp_bilinear: s.sharp_bilinear,
            cast_local_shadows: s.cast_local_shadows,
            receive_shadows: s.receive_shadows,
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

#[derive(Component, Clone, Copy, PartialEq)]
struct HydratedSprite3d {
    owns_sprite: bool,
    owns_animator: bool,
    owns_frame: bool,
    sibling: bool,
}

type Sources<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Option<Ref<'static, Sprite3dSource>>,
        Option<&'static HydratedSprite3d>,
        Has<Sprite3d>,
        Has<SpriteAnimatorSource>,
        Has<SpriteFrameState>,
        Option<&'static SpriteAnimator>,
    ),
    Or<(With<Sprite3dSource>, With<HydratedSprite3d>)>,
>;

fn hydrate_sprite3d_sources(
    mut commands: Commands,
    sources: Sources,
    mut server: ResMut<AssetServer>,
    states: Res<AssetStates>,
    sets: Option<Res<Assets<SpriteAnimationSet>>>,
) {
    for (entity, source, previous, has_sprite, sibling, has_frame, animator) in &sources {
        let mut object = commands.entity(entity);
        let Some(source) = source else {
            if let Some(previous) = previous {
                if previous.owns_sprite {
                    object.remove::<Sprite3d>();
                }
                if previous.owns_animator {
                    object.remove::<SpriteAnimator>();
                    if previous.owns_frame {
                        object.remove::<SpriteFrameState>();
                    }
                }
                object.remove::<HydratedSprite3d>();
            }
            continue;
        };
        let owns_sprite = !has_sprite || previous.is_some_and(|p| p.owns_sprite);
        if owns_sprite && (!has_sprite || source.is_changed()) {
            object.insert(Sprite3d::from(&*source));
        }
        // SpriteAnimation runs next. Release our animator before the sibling creates its own,
        // and replace a departing sibling's generated animator before its deferred cleanup.
        let owned = previous.is_some_and(|p| p.owns_animator);
        let mut owns_animator = false;
        if !sibling
            && (animator.is_none() || owned || previous.is_some_and(|p| p.sibling))
            && let (Some(id), Some(clip)) = (source.flipbook, source.resolved_flipbook_clip())
            && let Some(sets) = sets.as_deref()
            && let Ok(handle) =
                server.get_or_load_product(AssetProductRef::primary(id), Some(sets), Some(&states))
            && sets.get(handle).is_some_and(|set| set.get(clip).is_some())
        {
            owns_animator = true;
            if !owned || animator.is_none_or(|a| a.set() != handle || a.clip() != clip) {
                object.insert(SpriteAnimator::new(handle, clip));
            }
        } else if owned {
            object.remove::<SpriteAnimator>();
            if previous.is_some_and(|p| p.owns_frame) {
                object.remove::<SpriteFrameState>();
            }
        }
        let next = HydratedSprite3d {
            owns_sprite,
            owns_animator,
            owns_frame: owns_animator
                && (!has_frame || previous.is_some_and(|p| p.owns_frame || p.sibling)),
            sibling,
        };
        if previous != Some(&next) {
            object.insert(next);
        }
    }
}
