use nara_asset::Assets;
use nara_core::{Affine2, Vec2};
use nara_ecs::{Entity, With, World};
use nara_render_core::ExtractedView;
use nara_render_data::{Pickable2d, RenderLayers};
use nara_scene::spatial::{GlobalTransform2d, InheritedVisibility};

use crate::{
    camera::{CameraLayers2d, parallax},
    mesh2d::{Mesh2d, Mesh2dAsset},
    picking::hierarchy_order,
    sprite::PainterOrder,
};

/// Returns the topmost pickable mesh at a point on the world plane after spatial propagation.
#[must_use]
pub fn pick_mesh_2d(world: &World, position: Vec2, layers: RenderLayers) -> Option<Entity> {
    pick_mesh(world, position, layers, |_| None).map(|(entity, _)| entity)
}

/// Picks using the view's camera transform, including parallax and the camera's render layers.
#[must_use]
pub fn pick_mesh_pointer_2d(world: &World, view: &ExtractedView, position: Vec2) -> Option<Entity> {
    crate::picking::in_viewport(view, position)?;
    let mapping = view.mapping_2d()?;
    let layers = CameraLayers2d::for_view(world.get_resource(), view, |entity| {
        world.get::<RenderLayers>(entity).copied()
    });
    pick_mesh(world, view.viewport_to_world(position)?, layers, |entity| {
        parallax::world_placement(world, entity, mapping).map(|placement| placement.presented)
    })
    .map(|(entity, _)| entity)
}

pub(crate) type MeshPickItem<'a> = (
    Entity,
    &'a Mesh2d,
    &'a GlobalTransform2d,
    Option<&'a InheritedVisibility>,
    Option<&'a RenderLayers>,
);

pub(crate) fn pick_mesh(
    world: &World,
    position: Vec2,
    layers: RenderLayers,
    translation: impl Fn(Entity) -> Option<Vec2>,
) -> Option<(Entity, PainterOrder)> {
    if !position.is_finite() || layers.is_empty() {
        return None;
    }
    let meshes = world.get_resource::<Assets<Mesh2dAsset>>()?;
    // Read optional components directly so unregistered layer overrides still use the default.
    let mut query =
        world.try_query_filtered::<(Entity, &Mesh2d, &GlobalTransform2d), With<Pickable2d>>()?;
    query
        .iter(world)
        .filter_map(|(entity, mesh, global)| {
            let item = (entity, mesh, global, world.get(entity), world.get(entity));
            hit_order(meshes, item, position, layers, &translation)
        })
        .max_by(
            |(left_entity, left), (right_entity, right): &(Entity, PainterOrder)| {
                left.cmp(right).then_with(|| {
                    hierarchy_order(world, *left_entity).cmp(&hierarchy_order(world, *right_entity))
                })
            },
        )
}

pub(crate) fn hit_order(
    meshes: &Assets<Mesh2dAsset>,
    (entity, instance, global, visibility, rendered_layers): MeshPickItem<'_>,
    position: Vec2,
    layers: RenderLayers,
    translation: impl FnOnce(Entity) -> Option<Vec2>,
) -> Option<(Entity, PainterOrder)> {
    if visibility.is_some_and(|visibility| !visibility.get())
        || !layers.intersects(rendered_layers.copied().unwrap_or_default())
        || !instance.tint_is_finite()
    {
        return None;
    }
    let order = instance.painter_order(global)?;
    let mut affine = global.affine();
    if let Some(translation) = translation(entity) {
        affine.translation = translation;
    }
    hit(meshes.get(instance.mesh)?, affine, position).then_some((entity, order))
}

pub(crate) fn hit(mesh: &Mesh2dAsset, affine: Affine2, point: Vec2) -> bool {
    let x = affine.matrix2.x_axis.as_dvec2();
    let y = affine.matrix2.y_axis.as_dvec2();
    let determinant = x.perp_dot(y);
    if determinant == 0.0 || !determinant.is_finite() {
        return false;
    }
    let relative = point.as_dvec2() - affine.translation.as_dvec2();
    let mut local = Vec2::ZERO.as_dvec2();
    local.x = relative.perp_dot(y) / determinant;
    local.y = x.perp_dot(relative) / determinant;
    if !(local.cmpge(mesh.bounds_min().as_dvec2()) & local.cmple(mesh.bounds_max().as_dvec2()))
        .all()
    {
        return false;
    }
    mesh.indices().as_chunks::<3>().0.iter().any(|triangle| {
        let [a, b, c] = triangle.map(|index| mesh.vertices()[index as usize].position.as_dvec2());
        let ab = b - a;
        let ac = c - a;
        let area = ab.perp_dot(ac);
        if area == 0.0 {
            return false;
        }
        let ap = local - a;
        let u = ap.perp_dot(ac) / area;
        let v = ab.perp_dot(ap) / area;
        u >= 0.0 && v >= 0.0 && u + v <= 1.0
    })
}
