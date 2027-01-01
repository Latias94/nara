use super::coverage::{
    finite_xy_affine, mask_contains_point, placed_affine, projected_affine, sprite_contains_point,
};
use super::hierarchy::{Hierarchy, PickHierarchy, visible_on};
use super::mesh::MeshPickItem;
use super::order::{compare_hits, sprite_order};
use super::{
    Pick2dPolicy, PickLocked2d, PickTileLayer2d, Pickable2d, RayPick2d, RayPickHit2d, mesh,
};
use crate::origin::{OriginDomains, OriginHistory, PresentationShift};
use nara_asset::image::ImageAsset;
use nara_asset::{AssetServer, Assets};
use nara_core::Vec2;
use nara_ecs::{
    Entity, Has, Query, Res, SystemParam, With,
    bevy_ecs::{
        entity::Entities,
        system::{ParamBuilder, SystemParamBuilder},
    },
};
use nara_render_2d::sprite::{PainterHierarchyIndex, Sprite};
use nara_render_2d::{
    camera::parallax::ParallaxScene,
    mesh2d::{Mesh2dAsset, skin::SkinScene},
};
use nara_render_data::RenderLayers;
use nara_render_frame::{PresentedPoint2d, PresentedSpritePicks2d, ViewMapping2d};
use nara_scene::WorldOriginOffset3d;
use nara_scene::spatial::{GlobalTransform, InheritedVisibility};

type PickableSpriteQuery<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static Sprite,
        &'static GlobalTransform,
        Option<&'static InheritedVisibility>,
        Option<&'static RenderLayers>,
        Has<PickLocked2d>,
    ),
    With<Pickable2d>,
>;

type PickableTileLayerQuery<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static PickTileLayer2d,
        &'static GlobalTransform,
        Option<&'static InheritedVisibility>,
        Option<&'static RenderLayers>,
        Has<PickLocked2d>,
    ),
    With<Pickable2d>,
>;

#[derive(SystemParam)]
struct PickAssets<'w> {
    mesh_assets: Option<Res<'w, Assets<Mesh2dAsset>>>,
    images: Option<Res<'w, Assets<ImageAsset>>>,
    server: Option<Res<'w, AssetServer>>,
    policy: Option<Res<'w, Pick2dPolicy>>,
}

#[derive(SystemParam)]
#[system_param(builder)]
pub(super) struct PickSources<'w, 's> {
    pub(super) cameras: Query<
        'w,
        's,
        (
            &'static RayPick2d,
            Option<&'static nara_render_data::Camera>,
        ),
    >,
    sprites: PickableSpriteQuery<'w, 's>,
    sprite_parents: Query<'w, 's, (&'static Sprite, &'static GlobalTransform)>,
    locked: Query<'w, 's, (), With<PickLocked2d>>,
    tile_layers: PickableTileLayerQuery<'w, 's>,
    meshes: Query<'w, 's, (MeshPickItem<'static>, Has<PickLocked2d>), With<Pickable2d>>,
    assets: PickAssets<'w>,
    skin_scene: SkinScene<'w, 's>,
    hierarchy: PickHierarchy<'w, 's>,
    pub(super) entities: &'w Entities,
    pub(super) enabled: Query<'w, 's, Entity>,
    parallax: ParallaxScene<'w, 's>,
    presented: Option<Res<'w, PresentedSpritePicks2d>>,
    origins: OriginDomains<'w, 's>,
    pub(super) history: Res<'w, OriginHistory>,
    pub(super) world_origin: Option<Res<'w, WorldOriginOffset3d>>,
}

impl PickSources<'_, '_> {
    pub(super) fn builder() -> impl SystemParamBuilder<PickSources<'static, 'static>> + Send + Sync
    {
        PickSourcesBuilder {
            cameras: ParamBuilder,
            sprites: ParamBuilder,
            sprite_parents: ParamBuilder,
            locked: ParamBuilder,
            tile_layers: ParamBuilder,
            meshes: ParamBuilder,
            assets: ParamBuilder,
            skin_scene: ParamBuilder,
            hierarchy: PickHierarchy::builder(),
            entities: ParamBuilder,
            enabled: ParamBuilder,
            parallax: ParamBuilder,
            presented: ParamBuilder,
            origins: OriginDomains::builder(),
            history: ParamBuilder,
            world_origin: ParamBuilder,
        }
    }

    fn masks_allow(
        &self,
        entity: Entity,
        projection_for: &impl Fn(Entity) -> Option<PresentedPoint2d>,
        has_parallax: bool,
    ) -> bool {
        self.hierarchy.visit_masks(entity, |current, clip, global| {
            let Some(projected) = projection_for(current) else {
                return false;
            };
            let pose = has_parallax
                .then(|| self.parallax.placement(current, projected.mapping))
                .flatten();
            mask_contains_point(clip, global, projected.world_position, pose)
        })
    }

    pub(super) fn pick(
        &self,
        projected: PresentedPoint2d,
        shift: PresentationShift,
        frame: &super::presented::FlatFrame,
    ) -> Option<RayPickHit2d> {
        let policy = self.assets.policy.as_deref().copied().unwrap_or_default();
        let displacement = |entity| shift.for_entity(entity, &self.origins);
        let shift_point = |point: Vec2, shift: [f64; 3]| {
            Vec2::new(
                (f64::from(point.x) + shift[0]) as f32,
                (f64::from(point.y) + shift[1]) as f32,
            )
        };
        if projected.presentation.submission_id.is_some() {
            let eligible = |entity| {
                self.enabled.contains(entity)
                    && (!policy.skip_locked || !self.locked.contains(entity))
            };
            let position =
                nara_render_frame::SpritePickPosition2d::Raster(projected.screen_position);
            let sprite = self.presented.as_deref()?.pick_filtered(
                projected.target,
                projected.presentation,
                projected.view,
                position,
                self.entities,
                eligible,
            );
            // WorldPointer has already validated the receipt and converted to raster pixels.
            let mut hit = frame.pick(None, position, policy, sprite, eligible)?;
            hit.world_position = shift_point(hit.world_position, displacement(hit.entity));
            return hit.world_position.is_finite().then_some(hit);
        }
        let layers = RenderLayers::from(projected.view_layers);
        if !projected.world_position.is_finite() || layers.is_empty() {
            return None;
        }
        let has_parallax = frame.parallax && !self.parallax.is_empty();
        let projection_for = |entity| {
            let shift = displacement(entity);
            if shift[0] == 0.0 && shift[1] == 0.0 {
                return Some(projected);
            }
            let mut matrix = projected.mapping.clip_to_world_matrix();
            matrix.z_axis = shift_point(matrix.z_axis.truncate(), shift).extend(1.0);
            Some(PresentedPoint2d {
                world_position: shift_point(projected.world_position, shift),
                mapping: ViewMapping2d::from_orthographic_half_extents(matrix, Vec2::ONE)?,
                ..projected
            })
        };
        let max_depth = self.entities.len() as usize;
        let mut index = PainterHierarchyIndex::default();
        let images = self.assets.images.as_deref();
        let server = self.assets.server.as_deref();
        let sprite_hits = self.sprites.iter().filter_map(
            |(entity, sprite, global, visibility, sprite_layers, locked)| {
                let projected = projection_for(entity)?;
                if (policy.skip_locked && locked)
                    || !visible_on(layers, visibility, sprite_layers)
                    || (policy.respect_masks
                        && !self.masks_allow(entity, &projection_for, has_parallax))
                {
                    return None;
                }
                let pose = has_parallax
                    .then(|| self.parallax.placement(entity, projected.mapping))
                    .flatten();
                let affine = placed_affine(projected_affine(global)?, pose);
                if !sprite_contains_point(
                    sprite,
                    affine,
                    projected.world_position,
                    images,
                    server,
                    policy,
                ) {
                    return None;
                }
                let order = sprite_order(
                    entity,
                    sprite,
                    affine,
                    self.hierarchy.scene_order(entity),
                    max_depth,
                    |source| -displacement(source)[1],
                    |child| {
                        let parent = self.hierarchy.parent(child)?;
                        let (sprite, global) = self.sprite_parents.get(parent).ok()?;
                        let pose = has_parallax
                            .then(|| {
                                self.parallax
                                    .placement(parent, projection_for(parent)?.mapping)
                            })
                            .flatten();
                        let affine = placed_affine(finite_xy_affine(global)?, pose);
                        Some((parent, sprite, affine, self.hierarchy.scene_order(parent)))
                    },
                )?;
                Some((entity, order))
            },
        );
        let tile_hits = self.tile_layers.iter().filter_map(
            |(entity, tile_layer, global, visibility, tile_layers, locked)| {
                let projected = projection_for(entity)?;
                if (policy.skip_locked && locked)
                    || !visible_on(layers, visibility, tile_layers)
                    || (policy.respect_masks
                        && !self.masks_allow(entity, &projection_for, has_parallax))
                {
                    return None;
                }
                let pose = has_parallax
                    .then(|| self.parallax.placement(entity, projected.mapping))
                    .flatten();
                let order = tile_layer.hit_order(
                    global,
                    projected.world_position,
                    pose,
                    policy.skip_empty_tiles,
                    (self.hierarchy.scene_order(entity), -displacement(entity)[1]),
                )?;
                Some((entity, order))
            },
        );
        let mesh_hits = self.meshes.iter().filter_map(|(item, locked)| {
            let entity = item.0;
            let projected = projection_for(entity)?;
            if (policy.skip_locked && locked)
                || (policy.respect_masks
                    && !self.masks_allow(entity, &projection_for, has_parallax))
            {
                return None;
            }
            mesh::hit_order(
                self.assets.mesh_assets.as_deref()?,
                item,
                projected.world_position,
                layers,
                (self.hierarchy.scene_order(entity), -displacement(entity)[1]),
                |entity| {
                    has_parallax
                        .then(|| self.parallax.placement(entity, projected.mapping))
                        .flatten()
                        .map(|pose| pose.presented)
                },
                |entity, host, mesh| self.skin_scene.palette(entity, host, mesh).ok(),
            )
        });
        sprite_hits
            .chain(tile_hits)
            .chain(mesh_hits)
            .max_by(|a, b| compare_hits(&self.hierarchy, &mut index, a, b))
            .and_then(|(entity, _)| {
                Some(RayPickHit2d {
                    entity,
                    camera: projected.camera,
                    view: projected.view,
                    screen_position: projected.screen_position,
                    world_position: projection_for(entity)?.world_position,
                })
            })
    }
}
