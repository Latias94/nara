use nara_core::{Affine2, Vec2};
use nara_ecs::{
    Component, In, Local, Query, Res, Without,
    bevy_ecs::{entity::EntityHashSet, entity_disabling::Disabled, query::Allow},
};
use nara_render_core::{ViewDimension, view::AdditionalViews};
use nara_scene::spatial::{
    ChildOf, GlobalTransform2d, SpatialPropagation, Transform2d, propagate_spatial,
};
use nara_window::PrimaryWindowId;

use super::Camera2d;

/// Moves a visual layer with the first active 2D view of the primary window, in camera order.
/// The camera's displayed world center is multiplied by `factor` and added to the layer's
/// anchor. A factor of zero anchors the layer and one follows the camera on that axis.
/// [`Camera2dPlugin`](super::Camera2dPlugin) publishes the translation before draw extraction.
#[derive(Debug, Default, Clone, Copy, PartialEq, Component)]
#[require(Transform2d)]
pub struct ParallaxLayer2d {
    pub factor: Vec2,
    /// Anchor in the layer's parent space, or in world space for a root.
    pub offset: Vec2,
}

type Parents<'w, 's> =
    Query<'w, 's, (Option<&'static ChildOf>, Option<&'static GlobalTransform2d>), Allow<Disabled>>;

pub(super) fn apply(
    views: Res<AdditionalViews>,
    primary: Option<Res<PrimaryWindowId>>,
    mut layers: Query<(&ParallaxLayer2d, &mut Transform2d, Option<&ChildOf>), Without<Camera2d>>,
    parents: Parents,
    mut visited: Local<EntityHashSet>,
) -> bool {
    if layers.is_empty() {
        return false;
    }
    let Some(primary) = primary else {
        return false;
    };
    let Some(mapping) = views.views(ViewDimension::TwoD).and_then(|views| {
        views
            .iter()
            .filter(|view| view.target.window_id(Some(primary.0)) == Some(primary.0))
            .min_by_key(|view| (view.order, view.camera_entity.to_bits()))?
            .mapping_2d()
    }) else {
        return false;
    };
    let center = mapping.clip_to_world(Vec2::ZERO);
    let mut changed = false;
    for (layer, mut transform, child_of) in &mut layers {
        visited.clear();
        let Some(parent) = parent_affine(child_of, &parents, &mut visited) else {
            continue;
        };
        let determinant = parent.matrix2.determinant();
        if !determinant.is_finite() || determinant == 0.0 {
            continue;
        }
        let translation = layer.offset + parent.matrix2.inverse() * (center * layer.factor);
        if translation.is_finite() && transform.translation != translation {
            transform.translation = translation;
            changed = true;
        }
    }
    changed
}

fn parent_affine(
    child_of: Option<&ChildOf>,
    parents: &Parents,
    visited: &mut EntityHashSet,
) -> Option<Affine2> {
    let mut entity = child_of.map(ChildOf::parent);
    while let Some(parent) = entity {
        let Ok((next, global)) = parents.get(parent) else {
            break;
        };
        if let Some(global) = global {
            return Some(global.affine());
        }
        if !visited.insert(parent) {
            return None;
        }
        entity = next.map(ChildOf::parent);
    }
    Some(Affine2::IDENTITY)
}

pub(super) fn publish(In(changed): In<bool>, spatial: SpatialPropagation) {
    if changed {
        propagate_spatial(spatial);
    }
}
