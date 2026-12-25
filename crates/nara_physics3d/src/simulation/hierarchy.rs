use nara_core::{Quat, Vec3};
use nara_ecs::{
    Entity, EntityHashSet, Query,
    bevy_ecs::{
        entity_disabling::DefaultQueryFilters,
        query::FilteredAccess,
        system::{QueryParamBuilder, SystemParamBuilder},
    },
};
use nara_scene::spatial::{ChildOf, SpatialAffineOverride, Transform};

use crate::{PhysicsError3d, normalize_rotation};

pub(crate) type SpatialAncestors<'w, 's> = Query<
    'w,
    's,
    (
        Option<&'static Transform>,
        Option<&'static ChildOf>,
        Option<&'static SpatialAffineOverride>,
    ),
>;

pub(crate) fn spatial_ancestors()
-> impl SystemParamBuilder<SpatialAncestors<'static, 'static>> + Send + Sync {
    QueryParamBuilder::new(|builder| {
        let mut access = FilteredAccess::default();
        for id in builder
            .world()
            .get_resource::<DefaultQueryFilters>()
            .into_iter()
            .flat_map(DefaultQueryFilters::disabling_ids)
        {
            access.access_mut().add_archetypal(id);
        }
        builder.extend_access(access);
    })
}

#[derive(Clone, Copy)]
pub(crate) struct HierarchyPosition {
    pub(crate) translation_root: Option<Entity>,
    pub(crate) root_has_exact_override: bool,
    pub(crate) translation: [f64; 3],
}

impl HierarchyPosition {
    pub(crate) fn rounded(self) -> Vec3 {
        Vec3::from_array(self.translation.map(|axis| axis as f32))
    }
}

pub(crate) fn composed_pose(
    entity: Entity,
    local: &Transform,
    parent: Option<&ChildOf>,
    ancestors: &SpatialAncestors,
    visited: &mut EntityHashSet,
) -> Result<(Quat, HierarchyPosition), PhysicsError3d> {
    if !local.rotation.is_finite() || !local.translation.is_finite() {
        return Err(PhysicsError3d::InvalidPose);
    }
    let mut rotation = normalize_rotation(local.rotation);
    let exact = ancestors.get(entity).ok().and_then(|(_, _, exact)| exact);
    let mut translation =
        exact.map_or_else(|| local.translation.as_dvec3(), |exact| exact.0.translation);
    let mut descendant_has_override = exact.is_some();
    let mut root_has_exact_override = exact.is_some();
    let mut root = entity;
    visited.clear();
    visited.insert(entity);
    let mut ancestor = parent.map(ChildOf::parent);
    while let Some(entity) = ancestor {
        if !visited.insert(entity) {
            return Err(PhysicsError3d::InvalidPose);
        }
        let (transform, parent, exact) = ancestors
            .get(entity)
            .map_err(|_| PhysicsError3d::InvalidPose)?;
        if let Some(transform) = transform {
            if !transform.rotation.is_finite() {
                return Err(PhysicsError3d::InvalidPose);
            }
            rotation = transform.orientation() * rotation;
            if root_has_exact_override {
                descendant_has_override = true;
            }
            root_has_exact_override = exact.is_some();
            translation = exact.map_or_else(
                || {
                    transform
                        .affine()
                        .as_daffine3()
                        .transform_point3(translation)
                },
                |exact| exact.0.transform_point3(translation),
            );
            root = entity;
        } else if exact.is_some() {
            descendant_has_override = true;
        }
        ancestor = parent.map(ChildOf::parent);
    }
    if !translation.is_finite() {
        return Err(PhysicsError3d::InvalidPose);
    }
    Ok((
        rotation,
        HierarchyPosition {
            translation_root: (!descendant_has_override).then_some(root),
            root_has_exact_override: !descendant_has_override && root_has_exact_override,
            translation: translation.to_array(),
        },
    ))
}
