use nara_asset::Assets;
use nara_core::{Affine2, Vec2};
use nara_ecs::{Entity, With, World};
use nara_render_data::{Pickable2d, RenderLayers};
use nara_render_frame::ExtractedView;
use nara_scene::spatial::{GlobalRenderOrder2d, GlobalTransform, InheritedVisibility};

use nara_render_2d::{
    camera::parallax,
    mesh2d::{
        Mesh2d, Mesh2dAsset, mesh_contains_point,
        skin::{SkinPalette, world_palette},
    },
    sprite::PainterOrder,
};

use super::{
    coverage::projected_affine,
    hierarchy::{Hierarchy, visible_on},
    order::{compare_hits, resolve_order},
    query::in_viewport,
};

/// Returns the topmost pickable mesh at a point on the world plane after spatial propagation.
#[must_use]
pub fn pick_mesh_2d(world: &World, position: Vec2, layers: RenderLayers) -> Option<Entity> {
    let policy = world
        .get_resource::<super::Pick2dPolicy>()
        .copied()
        .unwrap_or_default();
    let mut index = nara_render_2d::sprite::PainterHierarchyIndex::default();
    pick_mesh(
        world,
        &mut index,
        position,
        layers,
        |_| None,
        |entity| super::world::entity_is_locked(world, entity, policy),
        |entity| super::world::entity_masks_allow(world, entity, position, |_| None, policy),
    )
    .map(|(entity, _)| entity)
}

/// Picks using the view's camera transform, including parallax and the camera's render layers.
#[must_use]
pub fn pick_mesh_pointer_2d(world: &World, view: &ExtractedView, position: Vec2) -> Option<Entity> {
    in_viewport(view, position)?;
    let mapping = view.mapping_2d()?;
    let parallax = parallax::enabled(world, view);
    let placement = |entity| {
        parallax
            .then(|| parallax::world_placement(world, entity, mapping))
            .flatten()
    };
    let layers = RenderLayers::from(view.view_layers);
    let world_position = view.viewport_to_world(position)?;
    let policy = world
        .get_resource::<super::Pick2dPolicy>()
        .copied()
        .unwrap_or_default();
    let mut index = nara_render_2d::sprite::PainterHierarchyIndex::default();
    pick_mesh(
        world,
        &mut index,
        world_position,
        layers,
        |entity| placement(entity).map(|placement| placement.presented),
        |entity| super::world::entity_is_locked(world, entity, policy),
        |entity| super::world::entity_masks_allow(world, entity, world_position, placement, policy),
    )
    .map(|(entity, _)| entity)
}

pub(crate) type MeshPickItem<'a> = (
    Entity,
    &'a Mesh2d,
    &'a GlobalTransform,
    Option<&'a InheritedVisibility>,
    Option<&'a RenderLayers>,
);

pub(crate) fn pick_mesh(
    world: &World,
    index: &mut nara_render_2d::sprite::PainterHierarchyIndex,
    position: Vec2,
    layers: RenderLayers,
    translation: impl Fn(Entity) -> Option<Vec2>,
    locked: impl Fn(Entity) -> bool,
    masks_allow: impl Fn(Entity) -> bool,
) -> Option<(Entity, PainterOrder)> {
    if !position.is_finite() || layers.is_empty() {
        return None;
    }
    let meshes = world.get_resource::<Assets<Mesh2dAsset>>()?;
    // Read optional components directly so unregistered layer overrides still use the default.
    let mut query =
        world.try_query_filtered::<(Entity, &Mesh2d, &GlobalTransform), With<Pickable2d>>()?;
    let pose = world_palette(world);
    query
        .iter(world)
        .filter_map(|(entity, mesh, global)| {
            if locked(entity) {
                return None;
            }
            let item = (entity, mesh, global, world.get(entity), world.get(entity));
            let hit = hit_order(
                meshes,
                item,
                position,
                layers,
                (world.scene_order(entity), 0.0),
                &translation,
                &pose,
            )?;
            masks_allow(entity).then_some(hit)
        })
        .max_by(|a, b| compare_hits(world, index, a, b))
}

pub(crate) fn hit_order(
    meshes: &Assets<Mesh2dAsset>,
    (entity, instance, global, visibility, rendered_layers): MeshPickItem<'_>,
    position: Vec2,
    layers: RenderLayers,
    (scene, shift_y): (GlobalRenderOrder2d, f64),
    translation: impl FnOnce(Entity) -> Option<Vec2>,
    pose: impl FnOnce(Entity, Affine2, &Mesh2dAsset) -> Option<SkinPalette>,
) -> Option<(Entity, PainterOrder)> {
    if !visible_on(layers, visibility, rendered_layers) || !instance.tint_is_finite() {
        return None;
    }
    let mut affine = projected_affine(global)?;
    let mesh = meshes.get(instance.mesh)?;
    let palette = if mesh.skin_weights().is_some() {
        Some(pose(entity, affine, mesh)?)
    } else {
        None
    };
    if let Some(translation) = translation(entity) {
        affine.translation = translation;
    }
    if !mesh_contains_point(mesh, affine, position, palette.as_deref()) {
        return None;
    }
    let order = resolve_order(
        PainterOrder {
            layer: instance.layer,
            z: instance.z_order,
            ..Default::default()
        },
        scene,
        affine,
        None,
        shift_y,
    )?;
    Some((entity, order))
}
