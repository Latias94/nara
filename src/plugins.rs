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
        #[cfg(any(feature = "runtime-2d", feature = "render-3d", feature = "runtime-ui"))]
        let plugins = plugins.add_default::<nara_render_data::RenderDataPlugin>();
        #[cfg(feature = "runtime-input")]
        let plugins = plugins.add_default::<nara_input::InputPlugin>();
        #[cfg(feature = "replay")]
        let plugins = plugins.add_default::<nara_input::replay::FixedInputReplayPlugin>();
        plugins
    }
}

/// Installs the game plugins selected by the enabled Cargo features.
/// The default 3D physics bridges activate at startup when their dependencies are installed.
/// Use `disable_id` with the bridge's plugin ID to opt out of a bridge in the built group.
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
        #[cfg(feature = "scene-cooked")]
        let plugins = plugins
            .add_default::<nara_scene::loc::LocalizationPlugin>()
            .add_default::<nara_scene::table::DataTablePlugin>()
            .add_default::<nara_scene::timeline::TimelinePlugin>();
        #[cfg(any(feature = "scene-cooked", feature = "render-3d"))]
        let plugins = plugins
            .add_default::<nara_scene::animation::AnimationPlugin>()
            .add_default::<nara_scene::animation::TweenPlugin>();
        #[cfg(feature = "runtime-2d")]
        let plugins = plugins
            .add_default::<nara_render_2d::animation::SpriteAnimationPlugin>()
            .add_default::<nara_render_2d::mesh2d::Mesh2dPlugin>()
            .add_default::<nara_render_2d::particles::ParticlePlugin>()
            .add_default::<nara_render_2d::RayPick2dPlugin>();
        #[cfg(all(feature = "runtime-2d", feature = "scene-cooked"))]
        let plugins = plugins
            .add_default::<nara_render_2d::mesh2d::Mesh2dSourceHydrationPlugin>()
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
        let plugins = plugins
            .add_default::<nara_render_3d::Render3dPlugin>()
            .add_default::<nara_gameplay_3d::PosePostProcessPlugin>()
            .add_default::<nara_gameplay_3d::AnimationRetargetPlugin>();
        #[cfg(all(feature = "render-3d", feature = "physics-3d"))]
        let plugins =
            plugins.add_default::<bridges::Conditional<nara_gameplay_3d::Ragdoll3dPlugin>>();
        #[cfg(all(feature = "render-3d", feature = "physics-3d", feature = "audio"))]
        let plugins =
            plugins.add_default::<bridges::Conditional<nara_gameplay_3d::AudioOcclusion3dPlugin>>();
        #[cfg(feature = "world-3d")]
        let plugins = plugins.add_default::<nara_world_3d::World3dPlugin>();
        #[cfg(all(feature = "render-3d", feature = "runtime-input"))]
        let plugins = plugins
            .add_default::<nara_gameplay_3d::CameraRig3dPlugin>()
            .add_default::<nara_gameplay_3d::RayPick3dPlugin>();
        #[cfg(feature = "physics-2d")]
        let plugins = plugins.add_default::<nara_physics2d::Physics2dPlugin>();
        #[cfg(all(feature = "debug-draw", feature = "physics-2d"))]
        let plugins = plugins.add_default::<nara_physics2d::PhysicsDebugDraw2dPlugin>();
        #[cfg(feature = "physics-3d")]
        let plugins = plugins.add_default::<nara_physics3d::Physics3dPlugin>();
        #[cfg(all(feature = "debug-draw", feature = "physics-3d"))]
        let plugins = plugins.add_default::<nara_physics3d::PhysicsDebugDraw3dPlugin>();
        #[cfg(feature = "nav-2d")]
        let plugins = plugins.add_default::<nara_nav::Nav2dPlugin>();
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

#[cfg(all(feature = "render-3d", feature = "physics-3d"))]
mod bridges {
    use nara_app::{App, Plugin, PluginCategory, PluginDeclaration, PluginError};
    use nara_gameplay_3d::{RAGDOLL_3D_PLUGIN_ID, Ragdoll3dPlugin};

    pub(super) trait DefaultBridge: Plugin {
        const DEFAULT_DECLARATION: PluginDeclaration;
    }

    impl DefaultBridge for Ragdoll3dPlugin {
        const DEFAULT_DECLARATION: PluginDeclaration =
            PluginDeclaration::new(RAGDOLL_3D_PLUGIN_ID, PluginCategory::Runtime);
    }

    #[cfg(feature = "audio")]
    impl DefaultBridge for nara_gameplay_3d::AudioOcclusion3dPlugin {
        const DEFAULT_DECLARATION: PluginDeclaration = PluginDeclaration::new(
            nara_gameplay_3d::AUDIO_OCCLUSION_3D_PLUGIN_ID,
            PluginCategory::Runtime,
        );
    }

    #[derive(Default)]
    pub(super) struct Conditional<P>(P);

    impl<P: DefaultBridge> Plugin for Conditional<P> {
        fn declaration() -> &'static PluginDeclaration {
            &P::DEFAULT_DECLARATION
        }

        fn build(&self, app: &mut App) -> Result<(), PluginError> {
            // The occlusion probe schema is needed for synchronous scene loads during setup.
            self.0.finish(app)
        }

        fn finish(&self, app: &mut App) -> Result<(), PluginError> {
            if P::declaration()
                .requires_plugins
                .iter()
                .all(|&id| app.has_plugin(id))
            {
                self.0.build(app)?;
            }
            Ok(())
        }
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
