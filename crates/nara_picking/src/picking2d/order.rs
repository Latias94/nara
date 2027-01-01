use super::hierarchy::Hierarchy;
use nara_core::{Affine2, Vec2};
use nara_ecs::Entity;
use nara_render_2d::sprite::{PainterHierarchyIndex, PainterOrder, Sprite};
use nara_scene::spatial::GlobalRenderOrder2d;

pub(super) fn resolve_order(
    mut painter: PainterOrder,
    scene: GlobalRenderOrder2d,
    affine: Affine2,
    local_anchor: Option<Vec2>,
    shift_y: f64,
) -> Option<PainterOrder> {
    painter.layer = painter.layer.saturating_add(scene.layer);
    painter.z = (scene.sub_order + painter.z) + 0.0;
    painter.sort_key = scene.sort_group.unwrap_or(painter.sort_key);
    painter.sort_y = scene
        .y_sort_offset
        .map(|offset| affine.matrix2.y_axis.y * offset)
        .or_else(|| local_anchor.map(|anchor| affine.transform_vector2(anchor).y))
        .map_or(0.0, |offset| {
            ((f64::from(affine.translation.y) + shift_y) as f32) + offset
        })
        + 0.0;
    (painter.z.is_finite() && painter.sort_y.is_finite()).then_some(painter)
}

pub(super) fn sprite_order<'a>(
    mut entity: Entity,
    mut sprite: &'a Sprite,
    affine: Affine2,
    mut scene: GlobalRenderOrder2d,
    max_depth: usize,
    shift_y: impl Fn(Entity) -> f64,
    mut parent: impl FnMut(Entity) -> Option<(Entity, &'a Sprite, Affine2, GlobalRenderOrder2d)>,
) -> Option<PainterOrder> {
    let order = |entity, sprite: &Sprite, affine, scene| {
        resolve_order(
            PainterOrder {
                layer: sprite.layer,
                sort_key: sprite.sort_key,
                ..Default::default()
            },
            scene,
            affine,
            sprite.y_sort_anchor,
            shift_y(entity),
        )
    };
    let mut painter = order(entity, sprite, affine, scene)?;
    for _ in 0..max_depth {
        if !sprite.inherit_sort
            || sprite.layer != 0
            || scene.layer != 0
            || scene.sort_group.is_some()
            || scene.y_sort_offset.is_some()
            || sprite.y_sort_anchor.is_some()
        {
            break;
        }
        let Some((parent_entity, parent_sprite, parent_affine, parent_scene)) = parent(entity)
        else {
            break;
        };
        let Some(parent_order) = order(parent_entity, parent_sprite, parent_affine, parent_scene)
        else {
            break;
        };
        if sprite.sort_key != 0 && sprite.sort_key != parent_order.sort_key {
            break;
        }
        painter = PainterOrder {
            z: painter.z,
            ..parent_order
        };
        (entity, sprite, scene) = (parent_entity, parent_sprite, parent_scene);
    }
    Some(painter)
}

pub(super) fn compare_hits(
    hierarchy: &impl Hierarchy,
    index: &mut PainterHierarchyIndex,
    (left, left_order): &(Entity, PainterOrder),
    (right, right_order): &(Entity, PainterOrder),
) -> std::cmp::Ordering {
    left_order.compare(right_order).then_with(|| {
        hierarchy
            .path(index, *left)
            .cmp(&hierarchy.path(index, *right))
            .then_with(|| left.index_u32().cmp(&right.index_u32()))
    })
}
