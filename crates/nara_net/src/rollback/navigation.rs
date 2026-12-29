use nara_app::Plugin;
use nara_ecs::{Component, World};
use nara_nav::rollback::pin_asset_bindings;

use crate::NetError;

use super::{
    CanonicalDigest, RollbackWorldRunner,
    digest::entity_order,
    scope::EntityScope,
    world::{SavedWorld, check_unique_keys},
};

/// The nav scheduler orders its budgets and avoidance work using EntityIdentity. Refuse
/// peer-local allocation order for network agents before accepting a checkpoint.
pub(super) fn validate_identities(
    world: &World,
    mut without_uuid: impl Iterator<Item = nara_ecs::Entity>,
) -> Result<(), NetError> {
    if without_uuid.any(|entity| {
        let mut matched = world.get::<nara_nav::NavObstacleIsland>(entity).is_some();
        #[cfg(feature = "nav-2d")]
        {
            matched |= world.get::<nara_nav::NavAgent2d>(entity).is_some()
                || world.get::<nara_nav::NavObstacle2d>(entity).is_some();
        }
        #[cfg(feature = "nav-3d")]
        {
            matched |= world.get::<nara_nav::NavAgent3d>(entity).is_some()
                || world.get::<nara_nav::NavObstacle3d>(entity).is_some();
        }
        matched
    }) {
        return Err(NetError::InvalidConfig(
            "networked navigation needs EntityIdentity (use RollbackIdentity::spatial_identity for runtime entities)",
        ));
    }
    Ok(())
}

pub(super) fn register(runner: &mut RollbackWorldRunner) -> Result<(), NetError> {
    let mut installed = false;
    #[cfg(feature = "nav-2d")]
    if runner
        .app()
        .has_plugin(nara_nav::Nav2dPlugin::declaration().id)
    {
        register_2d(runner)?;
        runner.cover_plugin(nara_nav::Nav2dPlugin::declaration().id);
        runner.portable_keys.insert("navigation-2d");
        runner.register_portable(Planar)?;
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
        for id in [
            nara_nav::Nav3dPlugin::declaration().id,
            nara_nav::TiledNavMesh3dPlugin::declaration().id,
        ] {
            if runner.app().has_plugin(id) {
                runner.cover_plugin(id);
            }
        }
        runner.portable_keys.insert("navigation-3d");
        runner.register_portable(Spatial)?;
        installed = true;
    }
    if installed {
        use nara_nav::NavObstacleIsland;
        runner.register_component_capture::<NavObstacleIsland>(PartialEq::eq);
        runner.add_digest("navigation", "obstacle-islands", |app, scope, digest| {
            write_rows(
                app.world(),
                scope,
                digest,
                |island: &NavObstacleIsland, digest| {
                    digest.push_u64(island.0.0);
                    Ok(())
                },
            )
        })?;
        pin_asset_bindings(runner.app_mut().world_mut()?);
    }
    Ok(())
}

pub(super) fn validate_local(world: &World) -> Result<(), NetError> {
    super::scope::reject_local_components(
        world,
        &[
            world.component_id::<nara_nav::NavObstacleIsland>(),
            #[cfg(feature = "nav-2d")]
            world.component_id::<nara_nav::NavAgent2d>(),
            #[cfg(feature = "nav-2d")]
            world.component_id::<nara_nav::NavObstacle2d>(),
            #[cfg(feature = "nav-3d")]
            world.component_id::<nara_nav::NavAgent3d>(),
            #[cfg(feature = "nav-3d")]
            world.component_id::<nara_nav::NavObstacle3d>(),
        ],
        "RollbackLocal entities cannot carry navigation agents or obstacles",
    )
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

    runner.support_checkpoint_resource_id(NavCheckpoint2d::requirement());
    runner.support_checkpoint_resource::<NavSteeringState2d>();
    runner.add_scope_source(|world, entities| {
        entities.extend(NavCheckpoint2d::history_entities(world))
    });
    runner.register_component_capture::<NavAgent2d>(NavAgent2d::checkpoint_eq);
    runner.register_component_capture::<NavObstacle2d>(PartialEq::eq);
    runner.add_capture(|world, scope| {
        let saved = NavCheckpoint2d::capture(world, |entity| scope.ordinal(entity).is_some());
        SavedWorld::custom(Vec::new(), move |world| {
            saved.restore(world);
            Ok(())
        })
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
            digest.push_bool(obstacle.avoid);
            digest.push_bool(obstacle.carve);
            digest.push_f32(obstacle.padding)?;
            match obstacle.shape {
                nara_nav::NavObstacleShape2d::Circle => digest.push_u8(0),
                nara_nav::NavObstacleShape2d::Box { half_extents } => {
                    digest.push_u8(1);
                    digest.push_vec2(half_extents)?;
                }
                nara_nav::NavObstacleShape2d::Polygon(polygon) => {
                    digest.push_u8(2);
                    digest.push_u64(polygon.vertices().len() as u64);
                    for &vertex in polygon.vertices() {
                        digest.push_vec2(vertex)?;
                    }
                }
            }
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
    runner.support_checkpoint_resource_id(NavCheckpoint3d::requirement());
    runner.support_checkpoint_resource::<NavSteeringState3d>();
    runner.add_scope_source(|world, entities| {
        entities.extend(NavCheckpoint3d::history_entities(world))
    });
    runner.register_component_capture::<NavAgent3d>(NavAgent3d::checkpoint_eq);
    runner.register_component_capture::<NavObstacle3d>(PartialEq::eq);
    runner.add_capture(|world, scope| {
        let saved = NavCheckpoint3d::capture(world, |entity| scope.ordinal(entity).is_some());
        SavedWorld::custom(Vec::new(), move |world| {
            saved.restore(world);
            Ok(())
        })
    });
    runner.add_digest("navigation", "3d", |app, scope, digest| {
        let world = app.world();
        let query = world.get_resource::<NavMesh3dQuery>();
        let tiled = world.get_resource::<TiledNavMesh3d>();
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

fn portable_entities(world: &World) -> Result<Vec<nara_ecs::Entity>, NetError> {
    // Entity-local link anchors can target a networked parent without an authored UUID.
    let mut entities = Vec::new();
    for row in world.iter_entities() {
        let e = row.id();
        if !row.contains::<super::RollbackLocal>()
            && (row.contains::<nara_scene_data::EntityIdentity>()
                || super::scope::network_key(world, e)?.is_some())
        {
            entities.push(e);
        }
    }
    super::scope::sort_entities(world, &mut entities)?;
    Ok(entities)
}
macro_rules! navigation_section {
    ($name:ident,$id:literal,$export:ident,$import:ident) => {
        struct $name;
        impl crate::participant::PortableParticipant for $name {
            fn section_id(&self) -> &'static str {
                $id
            }
            fn export(&self, world: &World) -> Result<Vec<u8>, NetError> {
                nara_nav::portable::$export(world, &portable_entities(world)?)
                    .map_err(|e| NetError::PortableCheckpoint(e.to_string()))
            }
            fn import(&self, world: &mut World, bytes: &[u8]) -> Result<(), NetError> {
                let entities = portable_entities(world)?;
                nara_nav::portable::$import(world, &entities, bytes, Default::default())
                    .map_err(|e| NetError::PortableCheckpoint(e.to_string()))
            }
        }
    };
}
#[cfg(feature = "nav-2d")]
navigation_section!(Planar, "navigation-2d", export_2d, import_2d);
#[cfg(feature = "nav-3d")]
navigation_section!(Spatial, "navigation-3d", export_3d, import_3d);
