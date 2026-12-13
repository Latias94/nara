use nara_app::{App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_ecs::{IntoScheduleConfigs, World};
use nara_render_core::{DebugDrawDeveloperSet, DeveloperDebugGeometry};

use super::DebugDrawLayers;

#[cfg(feature = "nav-3d")]
use super::{Color, Vec3};
#[cfg(feature = "nav-3d")]
use nara_ecs::Entity;
#[cfg(feature = "nav-3d")]
use nara_nav::{
    NavAgent3d, NavMesh3dQuery, NavObstacle3d, NavObstacleShape3d, NavTileObstacle, OffMeshLink3d,
    TiledNavMesh3d,
};
#[cfg(feature = "nav-3d")]
use nara_scene::spatial::GlobalTransform3d;

/// Off-mesh links supplied by the game for the developer navigation overlay.
#[cfg(feature = "nav-3d")]
#[derive(Default, nara_ecs::Resource)]
pub struct DebugNavLinks3d(pub Vec<OffMeshLink3d>);

#[derive(Default)]
pub(crate) struct DeveloperGeometryPlugin;

impl Plugin for DeveloperGeometryPlugin {
    fn declaration() -> &'static PluginDeclaration {
        static DECLARATION: PluginDeclaration =
            PluginDeclaration::new(PluginId::new("nara.debug-geometry"), PluginCategory::Render);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        let extract = extract_geometry.after(nara_scene::spatial::propagate_spatial);
        #[cfg(feature = "scene-3d")]
        let extract = extract.after(nara_scene::spatial::propagate_spatial_3d);
        app.add_systems(
            CoreStage::Extract,
            extract.in_set(DebugDrawDeveloperSet::Populate),
        )?;
        Ok(())
    }
}

fn extract_geometry(world: &mut World) {
    let Some(layers) = world.get_resource::<DebugDrawLayers>().copied() else {
        return;
    };
    world.try_resource_scope(
        |_world, mut geometry: nara_ecs::Mut<DeveloperDebugGeometry>| {
            #[cfg(feature = "render-3d")]
            if layers.skeletons {
                skeletons(&mut geometry.three_d, _world);
            }
            #[cfg(feature = "nav-3d")]
            if layers.navigation {
                navigation(&mut geometry.three_d, _world);
            }
            let _ = (&mut geometry, layers);
        },
    );
}

#[cfg(feature = "nav-3d")]
fn navigation(draw: &mut super::DebugDraw3d, world: &World) {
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
    let mut draw_edges = |mesh: &nara_nav::NavMesh3dAsset| {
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

#[cfg(feature = "nav-3d")]
fn draw_obstacle(draw: &mut super::DebugDraw3d, obstacle: NavTileObstacle, color: Color) {
    let world = obstacle.world_transform;
    let center = world.translation.into();
    match obstacle.shape {
        NavObstacleShape3d::Box { half_extents } => draw.box_outline(
            super::box_corners_3d(-half_extents, half_extents, |local| {
                world.transform_point3(local)
            }),
            color,
        ),
        NavObstacleShape3d::Cylinder {
            radius,
            half_height,
        } => {
            let caps =
                [Vec3::Y, Vec3::NEG_Y].map(|axis| world.transform_point3(axis * half_height));
            let axes = [Vec3::X, Vec3::Z].map(|axis| world.transform_vector3(axis * radius));
            super::cylinder_lines(caps, axes, |from, to| draw.line(from, to, color));
        }
        NavObstacleShape3d::Sphere { radius } => {
            let axes =
                [Vec3::X, Vec3::Y, Vec3::Z].map(|axis| world.transform_vector3(axis * radius));
            super::sphere_axes(draw, center, axes, color);
        }
    }
}

#[cfg(feature = "nav-3d")]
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

#[cfg(feature = "render-3d")]
fn skeletons(draw: &mut super::DebugDraw3d, world: &World) {
    use nara_render_3d::MeshSkin3d;
    use nara_scene::spatial::{GlobalTransform3d, InheritedVisibility};

    let Some(mut meshes) = world.try_query::<(&MeshSkin3d, Option<&InheritedVisibility>)>() else {
        return;
    };
    let color = nara_core::Color::rgb(0.92, 0.55, 1.0);
    let mut drawn = nara_ecs::bevy_ecs::entity::EntityHashSet::default();
    for (skin, _) in meshes
        .iter(world)
        .filter(|(_, visibility)| visibility.is_none_or(|visibility| visibility.get()))
    {
        for (&joint, bone) in skin.joints().iter().zip(skin.skeleton().joints()) {
            let Some(parent) = bone
                .parent
                .and_then(|parent| skin.joints().get(parent as usize))
            else {
                continue;
            };
            if let (Some(start), Some(end)) = (
                world.get::<GlobalTransform3d>(*parent),
                world.get::<GlobalTransform3d>(joint),
            ) && drawn.insert(joint)
            {
                draw.line(start.translation(), end.translation(), color);
            }
        }
    }
}

#[cfg(all(test, feature = "nav-3d"))]
#[path = "../../tests/unit/debug_draw/developer.rs"]
mod tests;
