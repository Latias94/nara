use super::coverage::{
    finite_xy_affine, mask_contains_point, placed_affine, projected_affine, sprite_alpha_allows,
    sprite_obb_hit,
};
use super::hierarchy::{Hierarchy, visible_on};
use super::order::{compare_hits, sprite_order};
use super::{Pick2dPolicy, PickLocked2d, PickTileLayer2d, Pickable2d, mesh};
use nara_asset::image::ImageAsset;
use nara_asset::{AssetServer, Assets};
use nara_core::Vec2;
use nara_ecs::{Entity, With, World};
use nara_render_2d::camera::parallax;
use nara_render_2d::sprite::{PainterHierarchyIndex, Sprite};
use nara_render_data::RenderLayers;
use nara_scene::spatial::{GlobalTransform, InheritedVisibility};

/// Returns the topmost visible [`Pickable2d`] sprite, mesh, or tile layer containing a world point.
/// Use after spatial propagation to query the completed transforms and inherited visibility.
#[must_use]
pub fn pick_2d(world: &World, world_position: Vec2, layers: RenderLayers) -> Option<Entity> {
    let policy = world
        .get_resource::<Pick2dPolicy>()
        .copied()
        .unwrap_or_default();
    pick_with_translation(world, world_position, layers, |_| None, policy)
}

/// Returns the topmost visible [`Pickable2d`] sprite, mesh, or tile layer under an explicit
/// [`Pick2dPolicy`].
#[must_use]
pub fn pick_2d_with_policy(
    world: &World,
    world_position: Vec2,
    layers: RenderLayers,
    policy: Pick2dPolicy,
) -> Option<Entity> {
    pick_with_translation(world, world_position, layers, |_| None, policy)
}

pub(crate) fn entity_is_locked(world: &World, entity: Entity, policy: Pick2dPolicy) -> bool {
    policy.skip_locked && world.get::<PickLocked2d>(entity).is_some()
}

pub(crate) fn entity_masks_allow(
    world: &World,
    entity: Entity,
    world_position: Vec2,
    placement: impl Fn(Entity) -> Option<parallax::ParallaxPlacement>,
    policy: Pick2dPolicy,
) -> bool {
    !policy.respect_masks
        || world.visit_masks(entity, |current, clip, global| {
            mask_contains_point(clip, global, world_position, placement(current))
        })
}

pub(super) fn pick_with_translation(
    world: &World,
    world_position: Vec2,
    layers: RenderLayers,
    placement: impl Fn(Entity) -> Option<parallax::ParallaxPlacement>,
    policy: Pick2dPolicy,
) -> Option<Entity> {
    if !world_position.is_finite() || layers.is_empty() {
        return None;
    }
    let mut index = PainterHierarchyIndex::default();
    let images = world.get_resource::<Assets<ImageAsset>>();
    let server = world.get_resource::<AssetServer>();
    let mut sprite_sources = world.try_query::<(&Sprite, &GlobalTransform)>();
    let sprite = world
        .try_query_filtered::<(
            Entity,
            &Sprite,
            &GlobalTransform,
            Option<&InheritedVisibility>,
        ), With<Pickable2d>>()
        .and_then(|mut sprites| {
            sprites
                .iter(world)
                .filter_map(|(entity, sprite, global, visibility)| {
                    if entity_is_locked(world, entity, policy)
                        || !visible_on(layers, visibility, world.get(entity))
                    {
                        return None;
                    }
                    let affine = placed_affine(projected_affine(global)?, placement(entity));
                    let (relative, half_size) = sprite_obb_hit(sprite, affine, world_position)?;
                    if !entity_masks_allow(world, entity, world_position, &placement, policy)
                        || !sprite_alpha_allows(sprite, relative, half_size, images, server, policy)
                    {
                        return None;
                    }
                    let order = sprite_order(
                        entity,
                        sprite,
                        affine,
                        world.scene_order(entity),
                        world.entities().len() as usize,
                        |_| 0.0,
                        |child| {
                            let parent = world.parent(child)?;
                            let (sprite, global) =
                                sprite_sources.as_mut()?.get(world, parent).ok()?;
                            let affine =
                                placed_affine(finite_xy_affine(global)?, placement(parent));
                            Some((parent, sprite, affine, world.scene_order(parent)))
                        },
                    )?;
                    Some((entity, order))
                })
                .max_by(|a, b| compare_hits(world, &mut index, a, b))
        });
    let tile_layer = world
        .try_query_filtered::<(
            Entity,
            &PickTileLayer2d,
            &GlobalTransform,
            Option<&InheritedVisibility>,
        ), With<Pickable2d>>()
        .and_then(|mut tile_layers| {
            tile_layers
                .iter(world)
                .filter_map(|(entity, tile_layer, global, visibility)| {
                    if entity_is_locked(world, entity, policy)
                        || !visible_on(layers, visibility, world.get(entity))
                    {
                        return None;
                    }
                    let order = tile_layer.hit_order(
                        global,
                        world_position,
                        placement(entity),
                        policy.skip_empty_tiles,
                        (world.scene_order(entity), 0.0),
                    )?;
                    if !entity_masks_allow(world, entity, world_position, &placement, policy) {
                        return None;
                    }
                    Some((entity, order))
                })
                .max_by(|a, b| compare_hits(world, &mut index, a, b))
        });
    let mesh = mesh::pick_mesh(
        world,
        &mut index,
        world_position,
        layers,
        |entity| placement(entity).map(|pose| pose.presented),
        |entity| entity_is_locked(world, entity, policy),
        |entity| entity_masks_allow(world, entity, world_position, &placement, policy),
    );
    sprite
        .into_iter()
        .chain(tile_layer)
        .chain(mesh)
        .max_by(|a, b| compare_hits(world, &mut index, a, b))
        .map(|(entity, _)| entity)
}
