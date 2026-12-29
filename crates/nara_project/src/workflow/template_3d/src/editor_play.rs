use std::{error::Error, path::Path};

use game_components::game_component_schemas;
use nara::{
    ecs::World,
    render_wgpu::desktop::{DesktopPresentation, DesktopPresentationDriver},
    winit::supervised::{SupervisedPlayHooks, run_supervised_play},
};
use nara_cook::preview::{mount_scene_snapshot, snapshot_project_root};

use super::{App, Turntable, build_app, gameplay::StartPose};
use nara::prelude::Transform;

pub(super) fn run(snapshot: &Path) -> Result<(), Box<dyn Error>> {
    let project = snapshot_project_root(snapshot)?;
    let (source, entry) = mount_scene_snapshot(&project, snapshot, &game_component_schemas()?)?;
    let mut app = build_app(source, entry, None)?;
    if app
        .world()
        .contains_resource::<nara::dev_runtime::DevLaunchConfig>()
    {
        app.run()?;
        return Ok(());
    }
    run_supervised_play(
        app,
        Box::new(DesktopPresentationDriver::default()),
        Presented,
    )
}

struct Presented;

impl SupervisedPlayHooks for Presented {
    fn is_ready(&mut self, world: &World) -> bool {
        world
            .resource::<DesktopPresentation>()
            .latest()
            .is_some_and(|frame| frame.direct_surface)
    }
}

pub(super) fn register_observer(app: &mut App) -> Result<(), Box<dyn Error>> {
    use nara::{dev_runtime::DevRuntimeProviders, input::replay::CanonicalDigest};
    let Some(mut providers) = app.world_mut()?.get_resource_mut::<DevRuntimeProviders>() else {
        return Ok(());
    };
    providers.set_replay_observer(|world| {
        let mut digest = CanonicalDigest::new("game.play3d.v2");
        digest.push_u64(world.resource::<nara::app::FixedTime>().tick());
        let mut query = world
            .try_query::<(&Transform, &Turntable, Option<&StartPose>)>()
            .ok_or("missing player components")?;
        let mut poses = Vec::new();
        for (pose, spin, start) in query.iter(world) {
            let mut item = CanonicalDigest::new("game.pose.v2");
            for transform in [pose, start.map_or(pose, |start| &start.0)] {
                item.push_vec3(transform.translation)
                    .and_then(|_| item.push_quat(transform.rotation))
                    .and_then(|_| item.push_vec3(transform.scale))
                    .map_err(|e| e.to_string())?;
            }
            item.push_f32(spin.radians_per_second)
                .map_err(|e| e.to_string())?;
            poses.push(item.finish());
        }
        poses.sort_unstable();
        for pose in poses {
            digest.push_bytes(&pose);
        }
        Ok((digest.finish(), vec![]))
    });
    Ok(())
}
