use super::*;

type TrackedQuery<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static PartitionTrackedEntity,
        &'static GlobalTransform,
        Option<&'static crate::EntityIdentity>,
    ),
>;
pub(super) fn auto_migrate_tracked_entities(
    world: &mut World,
    state: &mut nara_ecs::bevy_ecs::system::SystemState<(SpatialRoots, TrackedQuery)>,
) {
    if !world.contains_resource::<SceneManager>()
        || !world.contains_resource::<WorldPartitionState>()
        || !world.contains_resource::<WorldPartitionGrid>()
    {
        return;
    }
    let origin = world
        .get_resource::<WorldOriginOffset3d>()
        .copied()
        .unwrap_or_default();
    world
        .resource_mut::<WorldPartitionState>()
        .migration_failures
        .clear();
    let mut tracked: Vec<_> = {
        let Ok((mut roots, query)) = state.get(world) else {
            return;
        };
        query
            .iter()
            .filter_map(|(entity, tracked, pose, identity)| {
                let pos = streaming_position(origin, pose.translation(), roots.is_exempt(entity));
                pos.into_iter().all(f64::is_finite).then_some((
                    crate::EntityOrderKey::new(entity, identity),
                    entity,
                    *tracked,
                    pos,
                ))
            })
            .collect()
    };
    tracked.sort_unstable_by_key(|row| (row.0, row.1));
    let migrate = |world: &mut World, entity, target| {
        if let Err(error) = SceneManager::migrate_entity_ownership(world, entity, target) {
            world
                .resource_mut::<WorldPartitionState>()
                .migration_failures
                .push((entity, error.to_string()));
        }
    };
    for (_, entity, policy, pos) in tracked {
        if world.get_entity(entity).is_err() {
            continue;
        }
        let current_instance = world.get::<SceneMember>(entity).map(|member| member.0);
        if let Some(inst) = current_instance
            && world.resource::<SceneManager>().state(inst) != Some(&SceneLoadState::Ready)
        {
            continue;
        }
        let current_region =
            current_instance.and_then(|inst| world.resource::<SceneManager>().region(inst));
        let target_region = world.resource::<WorldPartitionState>().index.region_at(pos);
        if target_region == current_region && current_instance.is_some() {
            continue;
        }
        if let Some(dest_region) = target_region {
            let dest_instance = world
                .resource::<WorldPartitionState>()
                .instance_for_region(dest_region)
                .filter(|&inst| {
                    world.resource::<SceneManager>().state(inst) == Some(&SceneLoadState::Ready)
                });
            if let Some(dest) = dest_instance {
                if current_instance != Some(dest) {
                    migrate(world, entity, MigrationTarget::Scene(dest));
                }
                continue;
            }
        }
        if policy.fallback_to_persistent_world && current_instance.is_some() {
            migrate(world, entity, MigrationTarget::PersistentWorld);
        }
    }
}
