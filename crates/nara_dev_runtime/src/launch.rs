use std::{io, ops::Deref};

use nara_app::{
    App, AppExit, AppRunError, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId,
    RuntimeTimeSettings,
};
use nara_core::Extent2d;
use nara_dev_protocol::dev_channel::DevLaunchConfig as LaunchDto;
use nara_ecs::Resource;
use nara_window::{Window, WindowResolution, WindowSafeAreaInsets};

use crate::{DevLaunchMode, DevRuntimeProviders};

/// Validated launch settings available to plugins and systems before Startup.
#[derive(Debug, Clone, Copy, Resource)]
pub struct DevLaunchConfig(LaunchDto);

impl TryFrom<LaunchDto> for DevLaunchConfig {
    type Error = io::Error;

    fn try_from(config: LaunchDto) -> io::Result<Self> {
        config.validate()?;
        Ok(Self(config))
    }
}

impl Deref for DevLaunchConfig {
    type Target = LaunchDto;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DevLaunchConfig {
    pub fn from_env() -> io::Result<Option<Self>> {
        LaunchDto::from_env().map(|config| config.map(Self))
    }

    pub fn physical_extent(&self) -> Extent2d {
        Extent2d {
            width: self.physical_width,
            height: self.physical_height,
        }
    }

    pub fn virtual_window(&self, title: impl Into<String>) -> Window {
        let area = self.safe_area_insets;
        Window::new(
            title,
            WindowResolution {
                physical_width: self.physical_width,
                physical_height: self.physical_height,
                scale_factor: self.scale_factor,
                safe_area_insets: WindowSafeAreaInsets {
                    left: area.left,
                    top: area.top,
                    right: area.right,
                    bottom: area.bottom,
                },
            },
        )
    }
}

pub fn launch_mode() -> io::Result<DevLaunchMode> {
    Ok(DevLaunchConfig::from_env()?.map_or(DevLaunchMode::Windowed, |config| config.mode))
}

/// Installs the launch resource and the chosen app runner.
pub struct DevLaunchPlugin {
    config: Result<DevLaunchConfig, String>,
    runner: Option<fn(App) -> Result<AppExit, AppRunError>>,
    content_ready: fn(&nara_ecs::World) -> bool,
}

impl DevLaunchPlugin {
    pub fn new(
        config: Result<DevLaunchConfig, String>,
        runner: Option<fn(App) -> Result<AppExit, AppRunError>>,
        content_ready: fn(&nara_ecs::World) -> bool,
    ) -> Self {
        Self {
            config,
            runner,
            content_ready,
        }
    }
}

impl Plugin for DevLaunchPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(PluginId::new("nara.dev-launch"), PluginCategory::Platform)
                .with_rollback_compatibility(nara_app::RollbackCompatibility::PresentationOnly);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        let config = *self
            .config
            .as_ref()
            .map_err(|message| PluginError::SetupFailed {
                plugin: Self::declaration().id,
                message: message.clone(),
            })?;
        app.insert_resource(config)?;
        DevRuntimeProviders::install(app)?;
        app.world_mut()?
            .resource_mut::<DevRuntimeProviders>()
            .observe(self.content_ready);
        if config.initially_paused {
            app.world_mut()?
                .resource_mut::<RuntimeTimeSettings>()
                .set_paused(true);
        }
        if let Some(runner) = self.runner {
            app.set_runner(runner);
        }
        Ok(())
    }
}
