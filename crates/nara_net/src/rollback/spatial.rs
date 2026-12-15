use std::collections::HashSet;

use nara_ecs::{ChildOf, Disabled, Entity, World};
use nara_scene_data::{
    SpatialDiscontinuity,
    spatial::{
        FloatingOrigin3d, FloatingOriginSettings3d, GlobalTransform2d, GlobalTransform3d,
        Transform2d, Transform3d, WorldOriginOffset3d,
    },
};

use crate::NetError;

use super::{
    CanonicalDigest, RollbackLocal, RollbackWorldRunner,
    digest::entity_order,
    scope::{EntityScope, entities_with},
};

pub(super) fn register(runner: &mut RollbackWorldRunner) {
    runner.register_component_capture::<FloatingOrigin3d>(PartialEq::eq);
    runner.register_resource_capture::<FloatingOriginSettings3d>();

    runner.register_scoped_capture::<Transform2d>(PartialEq::eq);
    runner.register_scoped_capture::<GlobalTransform2d>(PartialEq::eq);
    runner.register_scoped_capture::<Transform3d>(PartialEq::eq);
    runner.register_scoped_capture::<GlobalTransform3d>(PartialEq::eq);
    runner.register_scoped_capture::<SpatialDiscontinuity>(PartialEq::eq);
    runner.register_scoped_capture::<ChildOf>(|left, right| left.parent() == right.parent());
    runner.register_scoped_capture::<Disabled>(|_, _| true);
}

pub(super) fn validate_local(world: &World) -> Result<(), NetError> {
    super::scope::reject_local_components(
        world,
        &[world.component_id::<FloatingOrigin3d>()],
        "RollbackLocal entities cannot be FloatingOrigin3d anchors",
    )
}

pub(super) fn restore_host_origin(
    world: &mut World,
    saved_entities: &HashSet<Entity>,
    current: Option<WorldOriginOffset3d>,
    saved: Option<WorldOriginOffset3d>,
) {
    let current = current.unwrap_or_default().accumulated_offset;
    let saved = saved.unwrap_or_default().accumulated_offset;
    if current == saved {
        return;
    }
    let translate = |position: nara_core::Vec3| {
        let mut position = position.as_dvec3().to_array();
        for (axis, value) in position.iter_mut().enumerate() {
            *value += current[axis] - saved[axis];
        }
        nara_core::Vec3::from_array(position.map(|value| value as f32))
    };
    let mut visited = HashSet::new();
    let roots: Vec<_> = entities_with::<Transform3d>(world)
        .chain(
            entities_with::<GlobalTransform3d>(world)
                .filter(|&entity| world.get::<Transform3d>(entity).is_none()),
        )
        .filter(|entity| {
            (!saved_entities.contains(entity) || world.get::<RollbackLocal>(*entity).is_some())
                && is_spatial_root(world, *entity, &mut visited)
        })
        .collect();
    for entity in roots {
        let local = world.get::<Transform3d>(entity).copied();
        if let Some(mut transform) = world.get_mut::<Transform3d>(entity) {
            transform.translation = translate(transform.translation);
        }
        if let Some(mut global) = world.get_mut::<GlobalTransform3d>(entity) {
            let pose = local
                .filter(|local| local.affine() == global.affine())
                .or_else(|| global.to_transform())
                .or(local);
            if let Some(pose) = pose {
                *global = GlobalTransform3d::from_transform(
                    pose.with_translation(translate(global.translation())),
                );
            }
        }
    }
}

fn is_spatial_root(world: &World, entity: Entity, visited: &mut HashSet<Entity>) -> bool {
    visited.clear();
    let mut cursor = entity;
    while let Some(edge) = world.get::<ChildOf>(cursor) {
        cursor = edge.parent();
        if world.get::<Transform3d>(cursor).is_some() || !visited.insert(cursor) {
            return false;
        }
    }
    true
}

pub(super) fn write_digest(
    world: &World,
    scope: &EntityScope,
    digest: &mut CanonicalDigest,
) -> Result<(), NetError> {
    digest_2d(world, scope, digest)?;
    digest_3d(world, scope, digest)?;
    let origin = world.get_resource::<WorldOriginOffset3d>();
    let settings = world.get_resource::<FloatingOriginSettings3d>();
    let anchors: Vec<_> = scope.rows::<FloatingOrigin3d>(world).collect();
    if origin.is_none() && settings.is_none() && anchors.is_empty() {
        return Ok(());
    }
    digest.push_str("floating-origin-3d");
    digest.push_bool(origin.is_some());
    if let Some(origin) = origin {
        digest.push_u64(origin.generation);
        digest.push_vec3(origin.last_delta)?;
        for value in origin.accumulated_offset {
            digest.push_f64(value)?;
        }
    }
    digest.push_bool(settings.is_some());
    if let Some(settings) = settings {
        digest.push_f32(settings.rebase_threshold)?;
        digest.push_f32(settings.grid_snap)?;
        digest.push_bool(settings.enabled);
        for axis in settings.axis_mask {
            digest.push_bool(axis);
        }
    }
    digest.push_u64(anchors.len() as u64);
    for (entity, _) in anchors {
        scope.push_entity(digest, entity_order(world, entity));
    }
    Ok(())
}

fn digest_2d(
    world: &World,
    scope: &EntityScope,
    digest: &mut CanonicalDigest,
) -> Result<(), NetError> {
    let rows: Vec<_> = scope
        .entities()
        .iter()
        .filter_map(|&entity| {
            let local = world.get::<Transform2d>(entity);
            let global = world.get::<GlobalTransform2d>(entity);
            (local.is_some() || global.is_some()).then_some((entity, local, global))
        })
        .collect();
    if rows.is_empty() {
        return Ok(());
    }
    digest.push_str("spatial-2d");
    digest.push_u64(rows.len() as u64);
    for (entity, local, global) in rows {
        scope.push_entity(digest, entity_order(world, entity));
        digest.push_bool(local.is_some());
        if let Some(local) = local {
            digest.push_vec2(local.translation)?;
            digest.push_vec2(local.scale)?;
            digest.push_f32(local.rotation)?;
            digest.push_f32(local.z)?;
        }
        digest.push_bool(global.is_some());
        if let Some(global) = global {
            for value in global.affine().to_cols_array() {
                digest.push_f32(value)?;
            }
            digest.push_f32(global.z())?;
        }
    }
    Ok(())
}

fn digest_3d(
    world: &World,
    scope: &EntityScope,
    digest: &mut CanonicalDigest,
) -> Result<(), NetError> {
    let rows: Vec<_> = scope
        .entities()
        .iter()
        .filter_map(|&entity| {
            let local = world.get::<Transform3d>(entity);
            let global = world.get::<GlobalTransform3d>(entity);
            (local.is_some() || global.is_some()).then_some((entity, local, global))
        })
        .collect();
    if rows.is_empty() {
        return Ok(());
    }
    digest.push_str("spatial-3d");
    digest.push_u64(rows.len() as u64);
    for (entity, local, global) in rows {
        scope.push_entity(digest, entity_order(world, entity));
        digest.push_bool(local.is_some());
        if let Some(local) = local {
            digest.push_vec3(local.translation)?;
            digest.push_vec3(local.scale)?;
            digest.push_quat(local.rotation)?;
        }
        digest.push_bool(global.is_some());
        if let Some(global) = global {
            for value in global.affine().to_cols_array() {
                digest.push_f32(value)?;
            }
        }
    }
    Ok(())
}
