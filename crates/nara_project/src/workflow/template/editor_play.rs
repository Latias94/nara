use std::{error::Error, path::Path};

use game_components::game_component_schemas;
use nara::{
    ecs::World,
    render_wgpu::desktop::{DesktopPresentation, DesktopPresentationDriver},
    winit::supervised::{SupervisedPlayHooks, run_supervised_play},
};
use nara_project::workflow::preview::{mount_scene_snapshot, snapshot_project_root};

use super::{ENTRY_SCENE, build_app};

pub(super) fn run(snapshot: &Path) -> Result<(), Box<dyn Error>> {
    let project = snapshot_project_root(snapshot)?;
    let source = mount_scene_snapshot(&project, snapshot, ENTRY_SCENE, &game_component_schemas()?)?;
    run_supervised_play(
        build_app(source)?,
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
