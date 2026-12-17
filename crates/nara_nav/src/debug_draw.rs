//! World-space navigation overlays.

use nara_core::{Aabb3d, Color, Vec3};
use nara_ecs::{Entity, World};
use nara_render_frame::DebugDraw3d;
use nara_scene::spatial::GlobalTransform3d;

use crate::{
    NavAgent3d, NavMesh3dAsset, NavMesh3dQuery, NavObstacle3d, NavObstacleShape3d, NavTileObstacle,
    OffMeshLink3d, TiledNavMesh3d,
};

/// Off-mesh links supplied by the game for the developer navigation overlay.
#[derive(Default, nara_ecs::Resource)]
pub struct DebugNavLinks3d(pub Vec<OffMeshLink3d>);

/// Draws active paths, navmesh edges, obstacles and game-supplied links.
pub fn navigation(draw: &mut DebugDraw3d, world: &World) {
    const LIFT: Vec3 = Vec3::new(0.0, 0.025, 0.0);
    if let Some(mut agents) = world.try_query::<(&GlobalTransform3d, &NavAgent3d)>() {
        for (pose, agent) in agents.iter(world) {
            let mut start = pose.translation();
            for &end in agent.remaining() {
                draw.line(start + LIFT, end + LIFT, Color::rgb(1.0, 0.75, 0.21));
                start = end;
            }
        }
    }
    let mut draw_edges = |mesh: &NavMesh3dAsset| {
        for ([a, b], portal) in mesh.edges() {
            let color = if portal {
                Color::rgb(0.08, 0.56, 0.54)
            } else {
                Color::rgb(0.22, 0.96, 0.61)
            };
            draw.line(a + LIFT, b + LIFT, color);
        }
    };
    let tiled = world.get_resource::<TiledNavMesh3d>();
    if let Some(tiled) = tiled.filter(|tiled| tiled.tile_count() != 0) {
        for (_, tile) in tiled.tiles() {
            draw_edges(tile.mesh());
        }
    } else if let Some(mesh) = world
        .get_resource::<NavMesh3dQuery>()
        .and_then(NavMesh3dQuery::mesh)
    {
        draw_edges(mesh);
    }
    if let Some(mut obstacles) = world.try_query::<(Entity, &GlobalTransform3d, &NavObstacle3d)>() {
        for (entity, pose, obstacle) in obstacles.iter(world) {
            if let Some(obstacle) = NavTileObstacle::new(entity, *obstacle, pose.affine()) {
                draw_obstacle(draw, obstacle, Color::rgb(1.0, 0.4, 0.23));
            }
        }
    }
    if let Some(links) = world.get_resource::<DebugNavLinks3d>() {
        for &link in &links.0 {
            link_lines(link.start, link.end, |from, to| {
                draw.line(from, to, Color::rgb(0.36, 0.75, 1.0))
            });
        }
    }
}

fn draw_obstacle(draw: &mut DebugDraw3d, obstacle: NavTileObstacle, color: Color) {
    let world = obstacle.world_transform;
    let center = world.translation.into();
    match obstacle.shape {
        NavObstacleShape3d::Box { half_extents } => {
            if let Some(bounds) = Aabb3d::new(-half_extents, half_extents) {
                draw.transformed_aabb(bounds, |local| world.transform_point3(local), color);
            }
        }
        NavObstacleShape3d::Cylinder {
            radius,
            half_height,
        } => {
            let caps =
                [Vec3::Y, Vec3::NEG_Y].map(|axis| world.transform_point3(axis * half_height));
            let axes = [Vec3::X, Vec3::Z].map(|axis| world.transform_vector3(axis * radius));
            let [top, bottom] = caps;
            let [x, z] = axes;
            for cap in caps {
                draw.ellipse(cap, x, z, color);
            }
            for side in [x, z, -x, -z] {
                draw.line(top + side, bottom + side, color);
            }
        }
        NavObstacleShape3d::Sphere { radius } => {
            let axes =
                [Vec3::X, Vec3::Y, Vec3::Z].map(|axis| world.transform_vector3(axis * radius));
            draw.ellipsoid(center, axes, color);
        }
    }
}

fn link_lines(start: Vec3, end: Vec3, mut line: impl FnMut(Vec3, Vec3)) {
    line(start, end);
    let offset = end - start;
    if let Some(axis) = offset.try_normalize() {
        let (side, _) = axis.any_orthonormal_pair();
        let marker = side * (offset.length().min(1.5) * 0.15);
        for anchor in [start, end] {
            line(anchor - marker, anchor + marker);
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/debug_draw.rs"]
mod tests;
