use nara_app::{App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_ecs::{IntoScheduleConfigs, World};
use nara_render_core::{DebugDrawDeveloperSet, DeveloperDebugGeometry};

use super::DebugDrawLayers;

#[cfg(feature = "nav-3d")]
use super::{Color, Vec3};
#[cfg(feature = "nav-3d")]
use nara_nav::{NavAgent3d, NavMeshQuery, NavObstacle3d, OffMeshLink3d};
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
    if let Some(mesh) = world
        .get_resource::<NavMeshQuery>()
        .and_then(NavMeshQuery::mesh)
    {
        for ([a, b], portal) in mesh.edges() {
            let color = if portal {
                Color::rgb(0.08, 0.56, 0.54)
            } else {
                Color::rgb(0.22, 0.96, 0.61)
            };
            draw.line(a + LIFT, b + LIFT, color);
        }
    }
    if let Some(mut obstacles) = world.try_query::<(&GlobalTransform3d, &NavObstacle3d)>() {
        for (pose, obstacle) in obstacles.iter(world) {
            obstacle_lines(pose.translation(), *obstacle, |from, to| {
                draw.line(from, to, Color::rgb(1.0, 0.4, 0.23));
            });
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
fn obstacle_lines(base: Vec3, obstacle: NavObstacle3d, line: impl FnMut(Vec3, Vec3)) {
    let (radius, height) = (obstacle.radius, obstacle.height);
    if obstacle.enabled && radius.is_finite() && height.is_finite() && radius > 0.0 && height > 0.0
    {
        let caps = [base + Vec3::Y * height, base];
        super::cylinder_lines(caps, [Vec3::X * radius, Vec3::Z * radius], line);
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

#[cfg(all(test, feature = "nav-3d"))]
#[test]
fn navigation_lines_show_cylinder_height_and_link_anchors() {
    let mut lines = Vec::new();
    obstacle_lines(Vec3::X, NavObstacle3d::default(), |a, b| lines.push((a, b)));
    assert_eq!(lines.len(), 52);
    assert!(lines.contains(&(Vec3::new(1.3, 1.75, 0.0), Vec3::new(1.3, 0.0, 0.0))));

    lines.clear();
    link_lines(Vec3::ZERO, Vec3::Y, |a, b| lines.push((a, b)));
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0], (Vec3::ZERO, Vec3::Y));
    assert_eq!((lines[1].0 + lines[1].1) * 0.5, Vec3::ZERO);
    assert_eq!((lines[2].0 + lines[2].1) * 0.5, Vec3::Y);
}

#[cfg(all(test, feature = "nav-3d"))]
#[test]
fn paused_extract_rebuilds_developer_layers_from_propagated_transforms() {
    use nara_app::RuntimeTimeSettings;
    use nara_scene::spatial::Transform3d;
    use std::time::Duration;

    let mut app = App::new();
    app.add_plugins(crate::DefaultPlugins::headless()).unwrap();
    #[cfg(not(feature = "render-3d"))]
    app.add_systems(
        CoreStage::Extract,
        nara_scene::spatial::propagate_spatial_3d,
    )
    .unwrap();
    let world = app.world_mut().unwrap();
    let parent = world
        .spawn((Transform3d::IDENTITY, NavObstacle3d::default()))
        .id();
    #[cfg(feature = "render-3d")]
    {
        use nara_asset::model::{SkeletonAsset, SkeletonJoint};
        use nara_core::Affine3A;
        use nara_render_3d::MeshSkin3d;
        use nara_scene::spatial::ChildOf;
        use std::sync::Arc;

        let child = world
            .spawn((Transform3d::from_translation(Vec3::Y), ChildOf(parent)))
            .id();
        let joint = |name: &str, parent| SkeletonJoint {
            name: name.into(),
            parent,
            local_transform: Affine3A::IDENTITY,
            inverse_bind: Affine3A::IDENTITY,
        };
        let skeleton =
            Arc::new(SkeletonAsset::new(vec![joint("root", None), joint("tip", Some(0))]).unwrap());
        world.spawn(MeshSkin3d::new(skeleton, vec![parent, child]).unwrap());
    }
    world.resource_mut::<RuntimeTimeSettings>().set_paused(true);
    let frame = app.update_with_delta(Duration::ZERO).unwrap();
    assert!(frame.status.simulation_paused);
    let world = app.world_mut().unwrap();
    world.get_mut::<Transform3d>(parent).unwrap().translation = Vec3::X * 10.0;
    for (skeletons, navigation) in [(true, true), (false, true), (true, false), (false, false)] {
        *app.world_mut().unwrap().resource_mut::<DebugDrawLayers>() = DebugDrawLayers {
            skeletons,
            navigation,
            ..Default::default()
        };
        app.update_with_delta(Duration::ZERO).unwrap();
        let geometry = app.world().resource::<DeveloperDebugGeometry>();
        let lines = geometry.three_d.lines().to_vec();
        let expected =
            52 * usize::from(navigation) + usize::from(skeletons && cfg!(feature = "render-3d"));
        assert_eq!(lines.len(), expected);
        assert!(
            lines
                .iter()
                .flat_map(|line| line.points)
                .all(|point| (point.x - 10.0).abs() < 1.0)
        );
        app.update_with_delta(Duration::ZERO).unwrap();
        let rebuilt = app.world().resource::<DeveloperDebugGeometry>();
        assert_eq!(rebuilt.three_d.lines(), lines);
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
