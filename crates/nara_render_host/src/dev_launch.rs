//! Admits a launch mode before platform plugins are selected.

use nara_app::PluginGroupBuilder;
use nara_dev_runtime::{
    DevAudioMode, DevLaunchConfig, DevLaunchMode, DevLaunchPlugin, SimulationRunner,
};
use nara_ecs::World;
use nara_window::Window;

use crate::SupervisedOffscreenRunner;

pub fn configure(
    mut plugins: PluginGroupBuilder,
    window: &mut Option<Window>,
    render_offscreen: &mut bool,
    content_ready: fn(&World) -> bool,
) -> (PluginGroupBuilder, bool) {
    let config = match DevLaunchConfig::from_env() {
        Ok(None) => return (plugins, false),
        Ok(Some(config)) => config,
        Err(error) => {
            return (
                plugins.add(DevLaunchPlugin::new(
                    Err(error.to_string()),
                    None,
                    content_ready,
                )),
                false,
            );
        }
    };
    let mut logical_window = window.take().unwrap_or_default();
    logical_window.resolution = config.virtual_window("").resolution;
    *render_offscreen = config.mode == DevLaunchMode::Offscreen;
    let runner = match config.mode {
        DevLaunchMode::Headless => Some(SimulationRunner::run_app as fn(_) -> _),
        DevLaunchMode::Offscreen => {
            logical_window.focused = false;
            plugins = plugins.add_definition(nara_window::plugin(Some(logical_window)));
            Some(SupervisedOffscreenRunner::run_app as fn(_) -> _)
        }
        DevLaunchMode::Windowed => {
            *window = Some(logical_window);
            None
        }
    };
    let mock = config.audio_mode() == DevAudioMode::Mock;
    let definition = nara_app::PluginDefinition::infallible(
        nara_app::PluginDefinitionId::new("nara.dev-launch.default", 1),
        config.encode_env().expect("validated launch configuration"),
        move || DevLaunchPlugin::new(Ok(config), runner, content_ready),
    );
    (plugins.add_definition(definition), mock)
}
