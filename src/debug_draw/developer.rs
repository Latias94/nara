use nara_app::{App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_ecs::{IntoScheduleConfigs, World};
use nara_render_core::gpu::DeveloperDebugGeometry;

use super::DebugDrawLayers;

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
        app.add_systems(CoreStage::Extract, extract)?;
        Ok(())
    }
}

fn extract_geometry(world: &mut World) {
    let Some(layers) = world.get_resource::<DebugDrawLayers>().copied() else {
        return;
    };
    world.try_resource_scope(
        |_world, mut geometry: nara_ecs::Mut<DeveloperDebugGeometry>| {
            geometry.two_d.clear();
            geometry.three_d.clear();
            #[cfg(feature = "physics-2d")]
            if layers.colliders
                && let Some(physics) = _world.get_resource::<nara_physics2d::PhysicsWorld2d>()
            {
                super::colliders_2d(
                    &mut geometry.two_d,
                    physics,
                    nara_core::Color::rgb(0.24, 0.94, 0.54),
                );
            }
            #[cfg(feature = "physics-3d")]
            if layers.colliders
                && let Some(physics) = _world.get_resource::<nara_physics3d::PhysicsWorld3d>()
            {
                super::colliders_3d(
                    &mut geometry.three_d,
                    physics,
                    nara_core::Color::rgb(0.24, 0.94, 0.54),
                );
            }
            #[cfg(feature = "render-3d")]
            if layers.skeletons {
                skeletons(&mut geometry.three_d, _world);
            }
            #[cfg(feature = "nav-3d")]
            if layers.navigation {
                navigation(&mut geometry.three_d, _world);
            }
            let _ = layers;
        },
    );
}

#[cfg(feature = "nav-3d")]
fn navigation(draw: &mut super::DebugDraw3d, world: &World) {
    use nara_core::{Color, Vec3};
    use nara_nav::{NavAgent3d, NavMeshQuery};
    use nara_scene::spatial::GlobalTransform3d;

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
