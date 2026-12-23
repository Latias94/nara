use std::{error::Error, path::Path};

use game_components::game_component_schemas;
use nara::{
    ecs::World,
    render_wgpu::desktop::{DesktopPresentation, DesktopPresentationDriver},
    winit::supervised::{SupervisedPlayHooks, run_supervised_play},
};
use nara_cook::preview::{mount_scene_snapshot, snapshot_project_root};

use super::build_app;

pub(super) fn run(snapshot: &Path) -> Result<(), Box<dyn Error>> {
    let project = snapshot_project_root(snapshot)?;
    let (source, entry) = mount_scene_snapshot(&project, snapshot, &game_component_schemas()?)?;
    let mut app = build_app(source, entry, None)?;
    if app.world().contains_resource::<nara::dev_runtime::DevLaunchConfig>() {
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
