use nara_core::{Quat, Vec3};
use nara_ecs::{
    Entity, EntityHashSet, Query,
    bevy_ecs::{
        entity_disabling::DefaultQueryFilters,
        query::FilteredAccess,
        system::{QueryParamBuilder, SystemParamBuilder},
    },
};
use nara_scene::spatial::{ChildOf, Transform3d};

use crate::{PhysicsError3d, normalize_rotation};

pub(crate) type SpatialAncestors<'w, 's> =
    Query<'w, 's, (Option<&'static Transform3d>, Option<&'static ChildOf>)>;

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
    pub(super) root: Entity,
    pub(super) translation: [f64; 3],
}

impl HierarchyPosition {
    pub(super) fn rounded(self) -> Vec3 {
        Vec3::from_array(self.translation.map(|axis| axis as f32))
    }
}

pub(crate) fn composed_pose(
    entity: Entity,
    local: &Transform3d,
    parent: Option<&ChildOf>,
    ancestors: &SpatialAncestors,
    visited: &mut EntityHashSet,
) -> Result<(Quat, HierarchyPosition), PhysicsError3d> {
    if !local.rotation.is_finite() || !local.translation.is_finite() {
        return Err(PhysicsError3d::InvalidPose);
    }
    let mut rotation = normalize_rotation(local.rotation);
    let mut translation = local.translation.as_dvec3();
    let mut root = entity;
    visited.clear();
    visited.insert(entity);
    let mut ancestor = parent.map(ChildOf::parent);
    while let Some(entity) = ancestor {
        if !visited.insert(entity) {
            return Err(PhysicsError3d::InvalidPose);
        }
        let (transform, parent) = ancestors
            .get(entity)
            .map_err(|_| PhysicsError3d::InvalidPose)?;
        if let Some(transform) = transform {
            if !transform.rotation.is_finite() {
                return Err(PhysicsError3d::InvalidPose);
            }
            rotation = transform.orientation() * rotation;
            translation = transform.affine().matrix3.as_dmat3() * translation
                + transform.translation.as_dvec3();
            root = entity;
        }
        ancestor = parent.map(ChildOf::parent);
    }
    Ok((
        rotation,
        HierarchyPosition {
            root,
            translation: translation.to_array(),
        },
    ))
}
