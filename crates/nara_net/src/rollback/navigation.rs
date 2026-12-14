use nara_app::Plugin;
use nara_ecs::{Component, World};
use nara_nav::rollback::pin_asset_bindings;

use crate::NetError;

use super::{
    CanonicalDigest, RollbackWorldRunner,
    digest::entity_order,
    scope::EntityScope,
    spatial,
    world::{SavedWorld, check_unique_keys},
};

pub(super) fn register(runner: &mut RollbackWorldRunner) -> Result<(), NetError> {
    let mut installed = false;
    #[cfg(feature = "nav-2d")]
    if runner
        .app()
        .has_plugin(nara_nav::Nav2dPlugin::declaration().id)
    {
        register_2d(runner)?;
        installed = true;
    }
    #[cfg(feature = "nav-3d")]
    if runner
        .app()
        .has_plugin(nara_nav::Nav3dPlugin::declaration().id)
        || runner
            .app()
            .has_plugin(nara_nav::TiledNavMesh3dPlugin::declaration().id)
    {
        register_3d(runner)?;
        installed = true;
    }
    if installed {
        pin_asset_bindings(runner.app_mut().world_mut()?);
    }
    Ok(())
}

#[cfg(feature = "nav-3d")]
pub(super) fn validate(world: &World) -> Result<(), NetError> {
    if !nara_nav::rollback::tiled_bakes_are_checkpointable(world) {
        return Err(NetError::UnsupportedRollbackResource(
            "TiledNavMesh3d asynchronous baking",
        ));
    }
    Ok(())
}

#[cfg(feature = "nav-2d")]
fn register_2d(runner: &mut RollbackWorldRunner) -> Result<(), NetError> {
    use nara_nav::{
        NavAgent2d, NavMesh2dQuery, NavObstacle2d, NavSteeringState2d, rollback::NavCheckpoint2d,
    };

    runner.support_checkpoint_resource::<NavSteeringState2d>();
    spatial::register_2d(runner);
    runner.register_component_capture::<NavAgent2d>(NavAgent2d::checkpoint_eq);
    runner.register_component_capture::<NavObstacle2d>(PartialEq::eq);
    runner.add_capture(|world, scope| {
        let saved = NavCheckpoint2d::capture(world, |entity| scope.ordinal(entity).is_some());
        SavedWorld {
            entities: Vec::new(),
            restore: Box::new(move |world, _| {
                saved.restore(world);
                Ok(())
            }),
        }
    });
    runner.add_digest("navigation", "2d", |app, scope, digest| {
        let world = app.world();
        let query = world.get_resource::<NavMesh2dQuery>();
        NavCheckpoint2d::write_digest(world, |entity| scope.ordinal(entity), digest)?;
        write_rows(world, scope, digest, |agent: &NavAgent2d, digest| {
            Ok(agent.write_checkpoint_digest(query, digest)?)
        })?;
        write_rows(world, scope, digest, |obstacle: &NavObstacle2d, digest| {
            digest.push_bool(obstacle.enabled);
            digest.push_f32(obstacle.radius)?;
            Ok(())
        })
    })?;
    Ok(())
}

#[cfg(feature = "nav-3d")]
fn register_3d(runner: &mut RollbackWorldRunner) -> Result<(), NetError> {
    use nara_nav::{
        NavAgent3d, NavMesh3dQuery, NavObstacle3d, NavSteeringState3d, TiledNavMesh3d,
        rollback::NavCheckpoint3d,
    };
    use nara_scene_data::spatial::WorldOriginOffset3d;

    runner.support_checkpoint_resource::<NavSteeringState3d>();
    spatial::register_3d(runner);
    runner.register_resource_capture::<WorldOriginOffset3d>();
    runner.register_component_capture::<NavAgent3d>(NavAgent3d::checkpoint_eq);
    runner.register_component_capture::<NavObstacle3d>(PartialEq::eq);
    runner.add_capture(|world, scope| {
        let saved = NavCheckpoint3d::capture(world, |entity| scope.ordinal(entity).is_some());
        SavedWorld {
            entities: Vec::new(),
            restore: Box::new(move |world, _| {
                saved.restore(world);
                Ok(())
            }),
        }
    });
    runner.add_digest("navigation", "3d", |app, scope, digest| {
        let world = app.world();
        let query = world.get_resource::<NavMesh3dQuery>();
        let tiled = world.get_resource::<TiledNavMesh3d>();
        let origin = world.get_resource::<WorldOriginOffset3d>();
        digest.push_bool(origin.is_some());
        if let Some(origin) = origin {
            digest.push_u64(origin.generation);
            digest.push_vec3(origin.last_delta)?;
            for value in origin.accumulated_offset {
                digest.push_f64(value)?;
            }
        }
        NavCheckpoint3d::write_digest(world, |entity| scope.ordinal(entity), digest)?;
        write_rows(world, scope, digest, |agent: &NavAgent3d, digest| {
            Ok(agent.write_checkpoint_digest(query, tiled, digest)?)
        })?;
        write_rows(world, scope, digest, |obstacle: &NavObstacle3d, digest| {
            Ok(obstacle.write_checkpoint_digest(digest)?)
        })
    })?;
    Ok(())
}

fn write_rows<T: Component>(
    world: &World,
    scope: &EntityScope,
    digest: &mut CanonicalDigest,
    write: impl Fn(&T, &mut CanonicalDigest) -> Result<(), NetError>,
) -> Result<(), NetError> {
    let rows: Vec<_> = scope.rows::<T>(world).collect();
    check_unique_keys(rows.iter().map(|(entity, _)| entity_order(world, *entity)))?;
    digest.push_u64(rows.len() as u64);
    for (entity, component) in rows {
        scope.push_entity(digest, entity_order(world, entity));
        write(component, digest)?;
    }
    Ok(())
}
