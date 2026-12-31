use glam::DVec2;
use nara_core::{Affine2, Vec2, Vec3};
use nara_ecs::{Entity, Mut, World, query_including_disabled};
use nara_scene::{
    EntityIdentity, EntityOrderKey,
    spatial::{
        GlobalTransform, WorldOriginOffset3d, WorldOriginRebaseEvent, WorldOriginRebasePoses3d,
        has_valid_spatial_ancestry,
    },
};

use crate::{NavAgent2d, NavMesh2dQuery, NavObstacle2d, NavSteeringState2d};

pub(crate) fn sync_inserted_query(
    mut world: nara_ecs::bevy_ecs::world::DeferredWorld<'_>,
    context: nara_ecs::bevy_ecs::lifecycle::HookContext,
) {
    if let Some(origin) = world.get_resource::<WorldOriginOffset3d>().copied()
        && let Some(mut query) = world.get_mut::<NavMesh2dQuery>(context.entity)
    {
        query.sync_origin(translation(origin.accumulated_offset));
    }
}

pub(crate) fn sync_navigation(
    offset: Option<nara_ecs::Res<WorldOriginOffset3d>>,
    mut query: nara_ecs::ResMut<NavMesh2dQuery>,
) {
    let offset = offset.as_deref().copied().unwrap_or_default();
    query.sync_origin(translation(offset.accumulated_offset));
}

pub(crate) fn rebase_navigation(world: &mut World) {
    let event = *world.resource::<WorldOriginRebaseEvent>();
    let mut obstacles = world.query::<(
        Entity,
        &NavObstacle2d,
        &GlobalTransform,
        Option<&EntityIdentity>,
    )>();
    let mut obstacles: Vec<_> = obstacles
        .iter(world)
        .filter(|(entity, _, _, _)| has_valid_spatial_ancestry(world, *entity))
        .map(|(entity, obstacle, global, identity)| {
            (
                entity,
                *obstacle,
                planar_affine(global),
                EntityOrderKey::new(entity, identity),
            )
        })
        .collect();
    obstacles.sort_unstable_by_key(|&(entity, _, _, order)| (order, entity));
    world.resource_scope(|world, mut query: Mut<NavMesh2dQuery>| {
        let new = translation(event.accumulated_offset);
        let old = query.origin_translation();
        query.sync_origin(new);
        let update_carves = query.ecs_carves || obstacles.iter().any(|(_, o, _, _)| o.carve);
        let mut footprints = Vec::new();
        world.resource_scope(|world, mut state: Mut<NavSteeringState2d>| {
            let poses = world.resource::<WorldOriginRebasePoses3d>();
            let mut previous = std::mem::take(&mut state.attachments);
            for (&entity, binding) in &mut previous {
                binding.rebase(entity, poses, -event.delta, old, new);
            }
            for (entity, obstacle, affine, _) in obstacles {
                let island = world
                    .get::<crate::NavObstacleIsland>(entity)
                    .copied()
                    .unwrap_or_default()
                    .0;
                query.obstacle_pose(
                    entity,
                    &obstacle,
                    affine,
                    island,
                    &mut footprints,
                    (&previous, &mut state.attachments),
                );
            }
        });
        if update_carves {
            query.set_ecs_carves(&mut footprints);
        }
        query.update_link_anchors(|entity, offset| {
            has_valid_spatial_ancestry(world, entity).then_some(())?;
            let global = world.get::<GlobalTransform>(entity)?;
            Some(planar_affine(global).transform_point2(offset))
        });
    });
    let delta = -event.delta;
    world.resource_scope(|world, mut state: Mut<NavSteeringState2d>| {
        let poses = world.resource::<WorldOriginRebasePoses3d>();
        for (&entity, previous) in &mut state.previous {
            *previous = poses
                .translate_position(entity, previous.extend(0.0), delta)
                .truncate();
        }
    });
    let entities: Vec<_> = query_including_disabled::<(Entity, &NavAgent2d), ()>(world)
        .iter(world)
        .map(|(entity, _)| entity)
        .collect();
    for entity in entities {
        let shift = world
            .resource::<WorldOriginRebasePoses3d>()
            .translate_position(entity, Vec3::ZERO, delta)
            .truncate();
        if shift != Vec2::ZERO {
            world
                .get_mut::<NavAgent2d>(entity)
                .unwrap()
                .translate_origin(shift);
        }
    }
}

fn translation(offset: [f64; 3]) -> DVec2 {
    -DVec2::new(offset[0], offset[1])
}

fn planar_affine(global: &GlobalTransform) -> Affine2 {
    let (origin, x, y, _) = global.affine_2d_axes();
    Affine2::from_cols(x, y, origin)
}
