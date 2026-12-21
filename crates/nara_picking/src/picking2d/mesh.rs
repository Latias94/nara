use nara_asset::Assets;
use nara_core::{Affine2, Vec2};
use nara_ecs::{Entity, With, World};
use nara_render_data::{Pickable2d, RenderLayers};
use nara_render_frame::ExtractedView;
use nara_scene::spatial::{GlobalRenderOrder2d, GlobalTransform, InheritedVisibility};

use nara_render_2d::{
    camera::{CameraLayers2d, parallax},
    mesh2d::{
        Mesh2d, Mesh2dAsset, mesh_contains_point,
        skin::{SkinPalette, world_palette},
    },
    sprite::PainterOrder,
};

use super::{hierarchy_order, in_viewport, projected_affine, resolve_order, scene_order};

/// Returns the topmost pickable mesh at a point on the world plane after spatial propagation.
#[must_use]
pub fn pick_mesh_2d(world: &World, position: Vec2, layers: RenderLayers) -> Option<Entity> {
    let policy = world
        .get_resource::<super::Pick2dPolicy>()
        .copied()
        .unwrap_or_default();
    pick_mesh(
        world,
        position,
        layers,
        |_| None,
        |entity| super::entity_passes_policy(world, entity, position, |_| None, policy),
    )
    .map(|(entity, _)| entity)
}

/// Picks using the view's camera transform, including parallax and the camera's render layers.
#[must_use]
pub fn pick_mesh_pointer_2d(world: &World, view: &ExtractedView, position: Vec2) -> Option<Entity> {
    in_viewport(view, position)?;
    let mapping = view.mapping_2d()?;
    let layers = CameraLayers2d::for_view(world.get_resource(), view, |entity| {
        world.get::<RenderLayers>(entity).copied()
    });
    let world_position = view.viewport_to_world(position)?;
    let policy = world
        .get_resource::<super::Pick2dPolicy>()
        .copied()
        .unwrap_or_default();
    pick_mesh(
        world,
        world_position,
        layers,
        |entity| {
            parallax::world_placement(world, entity, mapping).map(|placement| placement.presented)
        },
        |entity| {
            super::entity_passes_policy(
                world,
                entity,
                world_position,
                |ancestor| parallax::world_placement(world, ancestor, mapping),
                policy,
            )
        },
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
    position: Vec2,
    layers: RenderLayers,
    translation: impl Fn(Entity) -> Option<Vec2>,
    accept: impl Fn(Entity) -> bool,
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
            if !accept(entity) {
                return None;
            }
            let item = (entity, mesh, global, world.get(entity), world.get(entity));
            hit_order(
                meshes,
                item,
                position,
                layers,
                (scene_order(world, entity), 0.0),
                &translation,
                &pose,
            )
        })
        .max_by(
            |(left_entity, left), (right_entity, right): &(Entity, PainterOrder)| {
                left.compare(right).then_with(|| {
                    hierarchy_order(world, *left_entity)
                        .cmp(&hierarchy_order(world, *right_entity))
                        .then_with(|| left_entity.index_u32().cmp(&right_entity.index_u32()))
                })
            },
        )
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
    if visibility.is_some_and(|visibility| !visibility.get())
        || !layers.intersects(rendered_layers.copied().unwrap_or_default())
        || !instance.tint_is_finite()
    {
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
    mesh_contains_point(mesh, affine, position, palette.as_deref()).then_some((entity, order))
}
