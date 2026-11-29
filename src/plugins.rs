use nara_app::{PluginGroup, PluginGroupBuilder};

#[derive(Clone, Copy, Debug, Default)]
pub struct MinimalPlugins;

impl PluginGroup for MinimalPlugins {
    fn build(self) -> PluginGroupBuilder {
        let plugins = PluginGroupBuilder::new()
            .add_default::<nara_reflect::ComponentRegistryPlugin>()
            .add_default::<nara_app::diagnostics::DiagnosticsPlugin>()
            .add_default::<nara_asset::AssetPlugin>()
            .add_default::<nara_scene::SpatialPlugin>();
        #[cfg(feature = "scene-3d")]
        let plugins = plugins.add_default::<nara_scene::spatial::Spatial3dPlugin>();
        #[cfg(feature = "scene-cooked")]
        let plugins = plugins.add_default::<nara_scene::ScenePlugin>();
        #[cfg(feature = "runtime-input")]
        let plugins = plugins.add_default::<nara_input::InputPlugin>();
        #[cfg(feature = "replay")]
        let plugins = plugins.add_default::<nara_input::replay::FixedInputReplayPlugin>();
        plugins
    }
}

/// Installs the game plugins selected by the enabled Cargo features.
#[derive(Clone, Debug)]
pub struct DefaultPlugins {
    #[cfg(all(
        feature = "desktop-winit",
        feature = "render-wgpu",
        not(target_family = "wasm")
    ))]
    window: Option<nara_window::Window>,
    #[cfg(all(
        feature = "desktop-winit",
        feature = "render-wgpu",
        feature = "gamepad",
        any(windows, target_os = "macos")
    ))]
    gamepad: bool,
}

impl Default for DefaultPlugins {
    fn default() -> Self {
        Self::new("Nara")
    }
}

impl DefaultPlugins {
    /// Uses a native window when Winit and WGPU are enabled.
    pub fn new(title: impl Into<String>) -> Self {
        #[cfg(not(all(
            feature = "desktop-winit",
            feature = "render-wgpu",
            not(target_family = "wasm")
        )))]
        let _ = title;
        Self {
            #[cfg(all(
                feature = "desktop-winit",
                feature = "render-wgpu",
                not(target_family = "wasm")
            ))]
            window: Some(nara_window::Window::new(title, Default::default())),
            #[cfg(all(
                feature = "desktop-winit",
                feature = "render-wgpu",
                feature = "gamepad",
                any(windows, target_os = "macos")
            ))]
            gamepad: true,
        }
    }

    /// Drives the game without opening a window or a physical audio device.
    pub const fn headless() -> Self {
        Self {
            #[cfg(all(
                feature = "desktop-winit",
                feature = "render-wgpu",
                not(target_family = "wasm")
            ))]
            window: None,
            #[cfg(all(
                feature = "desktop-winit",
                feature = "render-wgpu",
                feature = "gamepad",
                any(windows, target_os = "macos")
            ))]
            gamepad: false,
        }
    }

    /// Leaves native gamepad setup to the caller. Synthetic input remains available.
    pub const fn without_gamepad(self) -> Self {
        #[cfg(all(
            feature = "desktop-winit",
            feature = "render-wgpu",
            feature = "gamepad",
            any(windows, target_os = "macos")
        ))]
        {
            let mut plugins = self;
            plugins.gamepad = false;
            plugins
        }
        #[cfg(not(all(
            feature = "desktop-winit",
            feature = "render-wgpu",
            feature = "gamepad",
            any(windows, target_os = "macos")
        )))]
        self
    }

    /// Sets the initial width and height for a desktop run.
    pub fn with_window_size(self, width: u32, height: u32) -> Self {
        #[cfg(all(
            feature = "desktop-winit",
            feature = "render-wgpu",
            not(target_family = "wasm")
        ))]
        {
            let mut plugins = self;
            if let Some(window) = &mut plugins.window {
                window.resolution = nara_window::WindowResolution::new(width, height);
            }
            plugins
        }
        #[cfg(not(all(
            feature = "desktop-winit",
            feature = "render-wgpu",
            not(target_family = "wasm")
        )))]
        {
            let _ = (width, height);
            self
        }
    }
}

impl PluginGroup for DefaultPlugins {
    fn build(self) -> PluginGroupBuilder {
        let plugins = PluginGroupBuilder::new().add_group(MinimalPlugins);
        #[cfg(any(
            feature = "runtime-2d",
            feature = "render-3d",
            feature = "presentation-ui"
        ))]
        let plugins = plugins.add_default::<nara_render_core::image::ImagePlugin>();
        #[cfg(feature = "scene-cooked")]
        let plugins = plugins
            .add_default::<nara_scene::animation::AnimationPlugin>()
            .add_default::<nara_scene::animation::TweenPlugin>();
        #[cfg(feature = "runtime-2d")]
        let plugins = plugins
            .add_default::<nara_render_2d::animation::SpriteAnimationPlugin>()
            .add_default::<nara_render_2d::particles::ParticlePlugin>();
        #[cfg(all(feature = "runtime-2d", feature = "scene-cooked"))]
        let plugins = plugins
            .add_default::<nara_render_2d::sprite::SpriteSourceHydrationPlugin>()
            .add_default::<nara_render_2d::tilemap::TilemapSourceHydrationPlugin>()
            .add_default::<nara_render_2d::sprite::SpritePropertyAnimationPlugin>();
        #[cfg(feature = "runtime-ui")]
        let plugins = plugins.add_default::<nara_ui::UiPlugin>();
        #[cfg(feature = "render-3d")]
        let plugins = plugins.add_default::<nara_render_3d::Render3dPlugin>();
        #[cfg(feature = "debug-draw")]
        let plugins = plugins.add_default::<nara_render_core::gpu::DebugDrawPlugin>();
        #[cfg(feature = "physics-2d")]
        let plugins = plugins.add_default::<nara_physics2d::Physics2dPlugin>();
        #[cfg(feature = "physics-3d")]
        let plugins = plugins.add_default::<nara_physics3d::Physics3dPlugin>();

        #[cfg(all(
            feature = "desktop-winit",
            feature = "render-wgpu",
            not(target_family = "wasm")
        ))]
        if let Some(window) = self.window {
            #[cfg(all(feature = "gamepad", any(windows, target_os = "macos")))]
            let plugins = if self.gamepad {
                plugins.add_default::<nara_input::GamepadPlugin>()
            } else {
                plugins
            };
            #[cfg(feature = "audio")]
            let plugins = plugins
                .add_default::<nara_audio::AudioPlugin<{ cfg!(feature = "audio-device") }>>();
            return desktop::plugins(plugins, window);
        }
        #[cfg(feature = "audio")]
        let plugins = plugins.add_default::<nara_audio::AudioPlugin<false>>();
        plugins
    }
}

#[cfg(all(
    feature = "desktop-winit",
    feature = "render-wgpu",
    not(target_family = "wasm")
))]
mod desktop {
    use nara_app::PluginGroupBuilder;
    use nara_render_core::gpu::desktop::DesktopPresentationPlugin;

    pub(super) fn plugins(
        plugins: PluginGroupBuilder,
        window: nara_window::Window,
    ) -> PluginGroupBuilder {
        #[cfg(feature = "presentation-ui")]
        let primary_ui = primary_ui::definition(
            window.resolution.physical_width,
            window.resolution.physical_height,
        );

        let plugins = plugins
            .add_definition(nara_window::plugin(Some(window)))
            .add_default::<nara_render_core::RenderPlugin>()
            .add_default::<DesktopPresentationPlugin>();
        #[cfg(feature = "runtime-2d")]
        let plugins = plugins
            .add_default::<nara_render_2d::Camera2dPlugin>()
            .add_default::<nara_render_2d::camera::CameraRig2dPlugin>();
        #[cfg(feature = "presentation-2d")]
        let plugins = plugins
            .add_default::<nara_render_core::image::ImagePreparePlugin>()
            .add_default::<nara_render_2d::sprite_render::SpriteRenderPlugin>();
        #[cfg(feature = "presentation-ui")]
        let plugins = plugins.add_definition(primary_ui);
        plugins
    }

    #[cfg(feature = "presentation-ui")]
    mod primary_ui {
        use nara_app::{
            App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginDefinition,
            PluginDefinitionId, PluginError, PluginId,
        };
        use nara_ecs::schedule::IntoScheduleConfigs;
        use nara_input::{InputPointerId, InputSeatId, InputSet, InputWindowId};
        use nara_ui::{
            UiPrimarySurfaceMetrics, UiSurfaceEndpoint, UiSurfaceId, UiSurfaceSlot,
            install_ui_surface,
        };

        const ID: PluginId = PluginId::new("nara.primary-ui-surface");
        const DECLARATION: PluginDeclaration = PluginDeclaration::new(ID, PluginCategory::Runtime)
            .requires_plugins(&[nara_window::WINDOW_PLUGIN_ID]);
        struct PrimaryUi(UiPrimarySurfaceMetrics);

        impl Plugin for PrimaryUi {
            fn declaration() -> &'static PluginDeclaration {
                &DECLARATION
            }

            fn build(&self, _app: &mut App) -> Result<(), PluginError> {
                Ok(())
            }

            fn finish(&self, app: &mut App) -> Result<(), PluginError> {
                if !app.has_plugin(nara_ui::UI_PLUGIN_ID) {
                    return Ok(());
                }
                let endpoint = UiSurfaceEndpoint::new(
                    InputWindowId::new(nara_window::WindowId::PRIMARY.get()),
                    InputSeatId::PRIMARY,
                    InputPointerId::PRIMARY,
                );
                let transform = self
                    .0
                    .direct_transform()
                    .ok_or_else(|| setup_error("invalid surface dimensions"))?;
                let slot = UiSurfaceSlot::new(self.0.surface_id(), endpoint, transform)
                    .map_err(setup_error)?;
                app.insert_resource(self.0)?;
                install_ui_surface(app.world_mut()?, slot).map_err(setup_error)?;
                app.add_systems(
                    CoreStage::First,
                    nara_ui::hud::sync_surface_metrics
                        .after(nara_window::WindowSet::ApplyEvents)
                        .before(InputSet::RouteUi),
                )?;
                Ok(())
            }
        }

        fn setup_error(error: impl std::fmt::Display) -> PluginError {
            PluginError::SetupFailed {
                plugin: ID,
                message: error.to_string(),
            }
        }

        pub(super) fn definition(width: u32, height: u32) -> PluginDefinition {
            let surface = UiSurfaceId::new(1).expect("the primary HUD surface ID is nonzero");
            let metrics = UiPrimarySurfaceMetrics::new(surface, width, height, [0; 4]);
            let configuration = [width.to_le_bytes(), height.to_le_bytes()].concat();
            PluginDefinition::infallible::<PrimaryUi, _>(
                PluginDefinitionId::new("nara.primary-ui-surface.configured", 1),
                configuration,
                move || PrimaryUi(metrics),
            )
        }
    }
}

#[cfg(all(
    test,
    feature = "desktop-winit",
    feature = "render-wgpu",
    feature = "presentation-ui",
    not(target_family = "wasm")
))]
#[test]
fn desktop_plugins_can_disable_the_builtin_ui() {
    let mut app = nara_app::App::new();
    app.add_plugins(
        DefaultPlugins::new("No HUD")
            .build()
            .disable::<nara_ui::UiPlugin>(),
    )
    .unwrap();
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    assert!(!app.has_plugin(nara_ui::UI_PLUGIN_ID));
    assert!(
        app.world()
            .get_non_send::<nara_render_core::gpu::RenderPassRegistry>()
            .is_none_or(|passes| passes.overlay_ids().all(|id| id != nara_ui::hud::HUD_PASS))
    );
    assert!(app.has_plugin(nara_window::WINDOW_PLUGIN_ID));
}
