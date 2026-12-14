use nara_ecs::{World, bevy_ecs::entity_disabling::Disabled};

use crate::NetError;

use super::{CanonicalDigest, RollbackWorldRunner, digest::entity_order, scope::EntityScope};

#[cfg(any(feature = "physics-2d", feature = "nav-2d"))]
use nara_scene_data::spatial::{GlobalTransform2d, Transform2d};
#[cfg(any(feature = "physics-3d", feature = "nav-3d"))]
use nara_scene_data::spatial::{GlobalTransform3d, Transform3d};

#[cfg(any(feature = "physics-2d", feature = "nav-2d"))]
pub(super) fn register_2d(runner: &mut RollbackWorldRunner) {
    runner.register_scoped_capture::<Transform2d>(PartialEq::eq);
    runner.register_scoped_capture::<GlobalTransform2d>(PartialEq::eq);
    runner.register_scoped_capture::<Disabled>(|_, _| true);
}

#[cfg(any(feature = "physics-2d", feature = "nav-2d"))]
pub(super) fn digest_2d(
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
        digest.push_bool(world.get::<Disabled>(entity).is_some());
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

#[cfg(any(feature = "physics-3d", feature = "nav-3d"))]
pub(super) fn register_3d(runner: &mut RollbackWorldRunner) {
    runner.register_scoped_capture::<Transform3d>(PartialEq::eq);
    runner.register_scoped_capture::<GlobalTransform3d>(PartialEq::eq);
    runner.register_scoped_capture::<Disabled>(|_, _| true);
}

#[cfg(any(feature = "physics-3d", feature = "nav-3d"))]
pub(super) fn digest_3d(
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
        digest.push_bool(world.get::<Disabled>(entity).is_some());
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
