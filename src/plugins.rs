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
        let plugins = plugins
            .add_default::<nara_scene::ScenePlugin>()
            .add_default::<BuiltinSceneSchemasPlugin>();
        #[cfg(feature = "runtime-input")]
        let plugins = plugins.add_default::<nara_input::InputPlugin>();
        #[cfg(feature = "replay")]
        let plugins = plugins.add_default::<nara_input::replay::FixedInputReplayPlugin>();
        plugins
    }
}

#[cfg(feature = "scene-cooked")]
#[derive(Default)]
struct BuiltinSceneSchemasPlugin;

#[cfg(feature = "scene-cooked")]
impl nara_app::Plugin for BuiltinSceneSchemasPlugin {
    fn declaration() -> &'static nara_app::PluginDeclaration {
        const DECLARATION: nara_app::PluginDeclaration = nara_app::PluginDeclaration::new(
            nara_app::PluginId::new("nara.scene.builtin-schemas"),
            nara_app::PluginCategory::Core,
        )
        .requires_plugins(&[nara_scene::SCENE_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut nara_app::App) -> Result<(), nara_app::PluginError> {
        #[cfg(any(feature = "runtime-2d", feature = "render-3d", feature = "runtime-ui"))]
        let registration = nara_render_data::register_render_data_schemas(app);
        #[cfg(not(any(feature = "runtime-2d", feature = "render-3d", feature = "runtime-ui")))]
        let registration = nara_scene::register_builtin_scene_component::<nara_scene::Tags>(app);
        registration.map_err(|error| nara_app::PluginError::SetupFailed {
            plugin: Self::declaration().id,
            message: error.to_string(),
        })
    }
}

#[cfg(all(test, feature = "audio"))]
#[test]
fn default_audio_can_be_disabled_by_type_or_id() {
    use nara_audio::AudioPlugin;

    for defaults in [DefaultPlugins::headless(), DefaultPlugins::new("Audio")] {
        let by_type = defaults.clone().build().disable::<AudioPlugin>();
        let by_id = defaults.build().disable_id(AudioPlugin::id());
        for group in [by_type, by_id] {
            let mut app = nara_app::App::new();
            app.add_plugins(group).unwrap();
            assert!(!app.has_plugin(AudioPlugin::id()));
            app.add_plugin(AudioPlugin::mock()).unwrap();
            assert!(app.has_plugin(AudioPlugin::id()));
        }
    }
}

/// Installs the game plugins selected by the enabled Cargo features.
#[derive(Clone, Debug)]
pub struct DefaultPlugins {
    #[cfg(all(feature = "desktop-winit", feature = "render-wgpu"))]
    window: Option<nara_window::Window>,
    #[cfg(all(
        feature = "desktop-winit",
        feature = "render-wgpu",
        feature = "gamepad",
        any(
            windows,
            target_os = "macos",
            target_os = "linux",
            all(target_arch = "wasm32", target_os = "unknown")
        )
    ))]
    gamepad: Option<nara_input::GamepadPlugin>,
}

impl Default for DefaultPlugins {
    fn default() -> Self {
        Self::new("Nara")
    }
}

impl DefaultPlugins {
    /// Uses a Winit window or browser canvas when Winit and WGPU are enabled.
    pub fn new(title: impl Into<String>) -> Self {
        #[cfg(not(all(feature = "desktop-winit", feature = "render-wgpu")))]
        let _ = title;
        Self {
            #[cfg(all(feature = "desktop-winit", feature = "render-wgpu"))]
            window: Some(nara_window::Window::new(title, Default::default())),
            #[cfg(all(
                feature = "desktop-winit",
                feature = "render-wgpu",
                feature = "gamepad",
                any(
                    windows,
                    target_os = "macos",
                    target_os = "linux",
                    all(target_arch = "wasm32", target_os = "unknown")
                )
            ))]
            gamepad: cfg!(not(target_os = "linux")).then(nara_input::GamepadPlugin::default),
        }
    }

    /// Drives the game without opening a window or a physical audio device.
    pub const fn headless() -> Self {
        Self {
            #[cfg(all(feature = "desktop-winit", feature = "render-wgpu"))]
            window: None,
            #[cfg(all(
                feature = "desktop-winit",
                feature = "render-wgpu",
                feature = "gamepad",
                any(
                    windows,
                    target_os = "macos",
                    target_os = "linux",
                    all(target_arch = "wasm32", target_os = "unknown")
                )
            ))]
            gamepad: None,
        }
    }

    /// Leaves gamepad setup to the caller. Synthetic input remains available.
    pub const fn without_gamepad(self) -> Self {
        #[cfg(all(
            feature = "desktop-winit",
            feature = "render-wgpu",
            feature = "gamepad",
            any(
                windows,
                target_os = "macos",
                target_os = "linux",
                all(target_arch = "wasm32", target_os = "unknown")
            )
        ))]
        {
            let mut plugins = self;
            plugins.gamepad = None;
            plugins
        }
        #[cfg(not(all(
            feature = "desktop-winit",
            feature = "render-wgpu",
            feature = "gamepad",
            any(
                windows,
                target_os = "macos",
                target_os = "linux",
                all(target_arch = "wasm32", target_os = "unknown")
            )
        )))]
        self
    }

    /// Enables gamepads for a standalone Winit/WGPU game on Windows, Linux, or macOS when the
    /// `gamepad` feature is enabled. Linux requires this opt-in because the evdev worker shuts
    /// down at process exit. Set `force_feedback` to request rumble on supported controllers.
    /// On browser Wasm this selects the ordinary browser gamepad provider.
    pub const fn with_process_owned_gamepad(self, force_feedback: bool) -> Self {
        #[cfg(all(
            feature = "desktop-winit",
            feature = "render-wgpu",
            feature = "gamepad",
            any(
                windows,
                target_os = "macos",
                target_os = "linux",
                all(target_arch = "wasm32", target_os = "unknown")
            )
        ))]
        {
            let mut plugins = self;
            plugins.gamepad = Some(nara_input::GamepadPlugin::process_owned(force_feedback));
            plugins
        }
        #[cfg(not(all(
            feature = "desktop-winit",
            feature = "render-wgpu",
            feature = "gamepad",
            any(
                windows,
                target_os = "macos",
                target_os = "linux",
                all(target_arch = "wasm32", target_os = "unknown")
            )
        )))]
        {
            let _ = force_feedback;
            self
        }
    }

    /// Sets the initial width and height for a desktop run.
    pub fn with_window_size(self, width: u32, height: u32) -> Self {
        #[cfg(all(feature = "desktop-winit", feature = "render-wgpu"))]
        {
            let mut plugins = self;
            if let Some(window) = &mut plugins.window {
                window.resolution = nara_window::WindowResolution::new(width, height);
            }
            plugins
        }
        #[cfg(not(all(feature = "desktop-winit", feature = "render-wgpu")))]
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
        #[cfg(any(feature = "scene-cooked", feature = "render-3d"))]
        let plugins = plugins
            .add_default::<nara_scene::animation::AnimationPlugin>()
            .add_default::<nara_scene::animation::TweenPlugin>();
        #[cfg(feature = "runtime-2d")]
        let plugins = plugins
            .add_default::<nara_render_2d::animation::SpriteAnimationPlugin>()
            .add_default::<nara_render_2d::particles::ParticlePlugin>()
            .add_default::<nara_render_2d::RayPick2dPlugin>();
        #[cfg(all(feature = "runtime-2d", feature = "scene-cooked"))]
        let plugins = plugins
            .add_default::<nara_render_2d::sprite::SpriteSourceHydrationPlugin>()
            .add_default::<nara_render_2d::tilemap::TilemapSourceHydrationPlugin>()
            .add_default::<nara_render_2d::sprite::SpritePropertyAnimationPlugin>();
        #[cfg(feature = "debug-draw")]
        let plugins = plugins.add_default::<nara_render_core::gpu::DebugDrawPlugin>();
        #[cfg(feature = "debug-hud")]
        let plugins = plugins.add_default::<crate::debug_draw::DeveloperGeometryPlugin>();
        #[cfg(feature = "runtime-ui")]
        let plugins = plugins.add_default::<nara_ui::UiPlugin>();
        #[cfg(feature = "render-3d")]
        let plugins = plugins.add_default::<nara_render_3d::Render3dPlugin>();
        #[cfg(all(feature = "render-3d", feature = "runtime-input"))]
        let plugins = plugins
            .add_default::<nara_render_3d::CameraRig3dPlugin>()
            .add_default::<nara_render_3d::RayPick3dPlugin>();
        #[cfg(feature = "physics-2d")]
        let plugins = plugins.add_default::<nara_physics2d::Physics2dPlugin>();
        #[cfg(feature = "physics-3d")]
        let plugins = plugins.add_default::<nara_physics3d::Physics3dPlugin>();
        #[cfg(feature = "nav-3d")]
        let plugins = plugins.add_default::<nara_nav::Nav3dPlugin>();

        #[cfg(all(
            feature = "desktop-winit",
            feature = "render-wgpu",
            any(
                all(target_arch = "wasm32", target_os = "unknown"),
                target_os = "windows",
                target_os = "macos",
                target_os = "linux",
                target_os = "freebsd",
                target_os = "dragonfly",
                target_os = "netbsd",
                target_os = "openbsd"
            )
        ))]
        if let Some(window) = self.window {
            #[cfg(all(
                feature = "gamepad",
                any(
                    windows,
                    target_os = "macos",
                    target_os = "linux",
                    all(target_arch = "wasm32", target_os = "unknown")
                )
            ))]
            let plugins = if let Some(gamepad) = self.gamepad {
                plugins.add(gamepad)
            } else {
                plugins
            };
            #[cfg(all(feature = "audio", not(feature = "audio-device")))]
            let plugins = plugins.add_default::<nara_audio::AudioPlugin>();
            #[cfg(feature = "audio-device")]
            let plugins = plugins.add_definition(nara_app::PluginDefinition::infallible(
                nara_app::PluginDefinitionId::new("nara.audio.default-device", 1),
                [],
                nara_audio::AudioPlugin::device,
            ));
            return desktop::plugins(plugins, window);
        }
        #[cfg(feature = "audio")]
        let plugins = plugins.add_default::<nara_audio::AudioPlugin>();
        plugins
    }
}

#[cfg(all(
    feature = "desktop-winit",
    feature = "render-wgpu",
    any(
        all(target_arch = "wasm32", target_os = "unknown"),
        target_os = "windows",
        target_os = "macos",
        target_os = "linux",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd"
    )
))]
mod desktop {
    use nara_app::PluginGroupBuilder;
    use nara_render_core::gpu::desktop::DesktopPresentationPlugin;

    pub(super) fn plugins(
        plugins: PluginGroupBuilder,
        window: nara_window::Window,
    ) -> PluginGroupBuilder {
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
        plugins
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
            .is_none_or(|passes| passes.overlay_ids().all(|id| id != nara_ui::SCREEN_UI_PASS))
    );
    assert!(app.has_plugin(nara_window::WINDOW_PLUGIN_ID));
}

#[cfg(all(
    test,
    feature = "desktop-winit",
    feature = "render-wgpu",
    feature = "gamepad",
    any(windows, target_os = "linux", target_os = "macos")
))]
mod gamepad_tests {
    use nara_app::App;
    use nara_input::{GAMEPAD_PLUGIN_ID, GamepadPlugin};

    use super::*;

    #[test]
    fn desktop_gamepad_selection_respects_platform_and_opt_in() {
        let desktop = || DefaultPlugins::new("Gamepad");
        for (plugins, expected) in [
            (
                desktop(),
                cfg!(all(feature = "gamepad", not(target_os = "linux"))),
            ),
            (desktop().with_process_owned_gamepad(false), true),
            (desktop().with_process_owned_gamepad(true), true),
            (
                desktop().with_process_owned_gamepad(true).without_gamepad(),
                false,
            ),
            (
                DefaultPlugins::headless().with_process_owned_gamepad(true),
                false,
            ),
        ] {
            let mut app = App::new();
            app.add_plugins(plugins).unwrap();
            assert_eq!(app.has_plugin(GAMEPAD_PLUGIN_ID), expected);
        }
    }

    #[test]
    fn process_owned_gamepad_can_be_disabled_by_type_or_id() {
        let group = || {
            DefaultPlugins::new("Gamepad")
                .with_process_owned_gamepad(true)
                .build()
        };
        for plugins in [
            group().disable::<GamepadPlugin>(),
            group().disable_id(GAMEPAD_PLUGIN_ID),
        ] {
            let mut app = App::new();
            app.add_plugins(plugins).unwrap();
            assert!(!app.has_plugin(GAMEPAD_PLUGIN_ID));
        }
    }
}
