use nara_app::{Plugin, PluginGroup, PluginGroupBuilder};

#[derive(Clone, Copy, Debug, Default)]
pub struct MinimalPlugins;

impl PluginGroup for MinimalPlugins {
    fn build(self) -> PluginGroupBuilder {
        let plugins = PluginGroupBuilder::new()
            .add_default::<nara_reflect::ComponentRegistryPlugin>()
            .add_default::<nara_app::diagnostics::DiagnosticsPlugin>()
            .add_default::<nara_asset::AssetPlugin>()
            .add_default::<nara_scene::SpatialPlugin>();
        #[cfg(feature = "scene-cooked")]
        let plugins = plugins.add_default::<nara_scene::ScenePlugin>();
        let plugins = plugins.add_default::<SpatialAssetSchedulePlugin>();
        cfg_render_data! { [feature = "runtime-2d", feature = "runtime-ui"]
            let plugins = plugins.add_default::<nara_render_data::RenderDataPlugin>();
        }
        cfg_render_data! { []
            let plugins = plugins.add_default::<nara_render_data_3d::RenderData3dPlugin>();
        }
        #[cfg(all(feature = "runtime-ui", feature = "scene-3d"))]
        let plugins = plugins
            .disable::<nara_ui::RenderData3dPlugin>()
            .add_default::<nara_ui::RenderData3dPlugin>();
        #[cfg(any(feature = "render-wgpu", feature = "runtime-2d"))]
        let plugins = plugins.add_default::<SpatialRenderSchedulePlugin>();
        #[cfg(feature = "runtime-input")]
        let plugins = plugins.add_default::<nara_input::InputPlugin>();
        #[cfg(feature = "replay")]
        let plugins = plugins.add_default::<nara_input::replay::FixedInputReplayPlugin>();
        plugins
    }
}

#[derive(Default)]
struct SpatialAssetSchedulePlugin;

#[test]
fn minimal_plugins_reuse_the_spatial_asset_schedule() {
    let mut app = nara_app::App::new();
    app.add_plugins((MinimalPlugins, MinimalPlugins)).unwrap();
    assert!(app.has_plugin(SpatialAssetSchedulePlugin::declaration().id));
}

impl Plugin for SpatialAssetSchedulePlugin {
    fn declaration() -> &'static nara_app::PluginDeclaration {
        use nara_app::{PluginCategory, PluginDeclaration, PluginId, RollbackCompatibility};

        const DECLARATION: PluginDeclaration = PluginDeclaration::new(
            PluginId::new("nara.spatial.asset-schedule"),
            PluginCategory::Runtime,
        )
        .with_rollback_compatibility(RollbackCompatibility::Deterministic);
        &DECLARATION
    }

    fn build(&self, app: &mut nara_app::App) -> Result<(), nara_app::PluginError> {
        use nara_ecs::IntoScheduleConfigs;
        // The asset publisher is exclusive even without the cooked scene loader.
        app.configure_sets(
            nara_app::CoreStage::TaskUpdate,
            nara_scene::spatial::SpatialTaskSet::Partition.after(nara_asset::AssetLoadSet::Refresh),
        )?;
        #[cfg(all(
            feature = "scene-cooked",
            any(feature = "physics-2d", feature = "runtime-2d")
        ))]
        app.configure_sets(
            nara_app::CoreStage::FixedUpdate,
            nara_scene::ResolveTilemapAssets
                .in_set(nara_scene::spatial::SpatialFixedSet::ResolveTilemapAssets),
        )?;
        Ok(())
    }
}

#[cfg(all(
    feature = "runtime-ui",
    any(
        feature = "runtime-2d",
        feature = "render-3d",
        feature = "camera-rig-3d"
    )
))]
/// Orders UI mount asset requests after per-view atmosphere composition.
/// Included in DefaultPlugins. Install after UiPlugin in custom plugin groups.
#[derive(Default)]
pub struct AtmosphereUiSchedulePlugin;

#[cfg(all(
    feature = "runtime-ui",
    any(
        feature = "runtime-2d",
        feature = "render-3d",
        feature = "camera-rig-3d"
    )
))]
impl Plugin for AtmosphereUiSchedulePlugin {
    fn declaration() -> &'static nara_app::PluginDeclaration {
        use nara_app::{PluginCategory, PluginDeclaration, PluginId, RollbackCompatibility};
        const DECLARATION: PluginDeclaration = PluginDeclaration::new(
            PluginId::new("nara.atmosphere.ui-schedule"),
            PluginCategory::Runtime,
        )
        .requires_plugins(&[nara_ui::UI_PLUGIN_ID])
        .with_rollback_compatibility(RollbackCompatibility::PresentationOnly);
        &DECLARATION
    }

    fn build(&self, app: &mut nara_app::App) -> Result<(), nara_app::PluginError> {
        use nara_ecs::IntoScheduleConfigs;
        app.configure_sets(
            nara_app::CoreStage::Extract,
            nara_render_data::AtmosphereSet::Pbr.before(nara_ui::UiExtractSet::SyncOverlays),
        )?;
        Ok(())
    }
}

#[cfg(any(feature = "render-wgpu", feature = "runtime-2d"))]
#[derive(Default)]
struct SpatialRenderSchedulePlugin;

#[cfg(any(feature = "render-wgpu", feature = "runtime-2d"))]
impl Plugin for SpatialRenderSchedulePlugin {
    fn declaration() -> &'static nara_app::PluginDeclaration {
        use nara_app::{PluginCategory, PluginDeclaration, PluginId, RollbackCompatibility};
        const DECLARATION: PluginDeclaration = PluginDeclaration::new(
            PluginId::new("nara.spatial.render-schedule"),
            PluginCategory::Render,
        )
        .with_rollback_compatibility(RollbackCompatibility::PresentationOnly);
        &DECLARATION
    }

    fn build(&self, app: &mut nara_app::App) -> Result<(), nara_app::PluginError> {
        use nara_ecs::IntoScheduleConfigs;
        use nara_render_core::view::RenderExtractSet;
        use nara_scene::spatial::SpatialExtractSet;
        app.configure_sets(
            nara_app::CoreStage::Extract,
            // The merge set is empty in a headless app. Keep downstream readers
            // ordered even without the frame host's merge system.
            RenderExtractSet::Views
                .in_set(SpatialExtractSet::MergeViews)
                .after(SpatialExtractSet::FlatViews),
        )?;
        // A mixed build can run the rig with just the PBR backend installed.
        #[cfg(feature = "runtime-2d")]
        app.configure_sets(
            nara_app::CoreStage::Extract,
            nara_render_2d::FlatViewSet::PrepareOverrides.in_set(SpatialExtractSet::FlatViews),
        )?;
        Ok(())
    }
}

/// Installs the game plugins selected by the enabled Cargo features.
/// Install AtmosphereMusicPlugin explicitly alongside audio and the camera rig to opt into zone music.
/// With `nav-bake-3d`, install the grid returned by
/// `nara::nav::RerecastTileBaker::bake_initial` to supply a source for dynamic tile rebakes.
#[derive(Clone, Debug)]
pub struct DefaultPlugins {
    #[cfg(all(feature = "desktop-winit", feature = "render-wgpu"))]
    window: Option<nara_window::Window>,
    #[cfg(not(all(feature = "desktop-winit", feature = "render-wgpu")))]
    window_requested: bool,
    render_offscreen: bool,
    deterministic_rollback: bool,
    #[cfg(feature = "physics-2d")]
    physics_2d_ppm: Option<f32>,
    #[cfg(feature = "physics-3d-baryx")]
    baryx_3d: bool,
    gamepad: GamepadMode,
}

impl Default for DefaultPlugins {
    fn default() -> Self {
        Self::new("Nara")
    }
}

impl DefaultPlugins {
    /// Opens a Winit window or browser canvas. Requires both `desktop-winit` and `render-wgpu`
    /// features; otherwise `App::add_plugins` returns an actionable configuration error instead
    /// of silently running headless.
    pub fn new(title: impl Into<String>) -> Self {
        #[cfg(not(all(feature = "desktop-winit", feature = "render-wgpu")))]
        let _ = title;
        Self {
            #[cfg(all(feature = "desktop-winit", feature = "render-wgpu"))]
            window: Some(nara_window::Window::new(title, Default::default())),
            #[cfg(not(all(feature = "desktop-winit", feature = "render-wgpu")))]
            window_requested: true,
            gamepad: GamepadMode::PlatformDefault,
            ..Self::headless()
        }
    }

    /// Drives the game without opening a window, installing GPU render plugins, or opening a
    /// physical audio device. Use [`Self::offscreen`] when driving `OffscreenRunner`.
    pub const fn headless() -> Self {
        Self {
            #[cfg(all(feature = "desktop-winit", feature = "render-wgpu"))]
            window: None,
            #[cfg(not(all(feature = "desktop-winit", feature = "render-wgpu")))]
            window_requested: false,
            render_offscreen: false,
            deterministic_rollback: false,
            #[cfg(feature = "physics-2d")]
            physics_2d_ppm: None,
            #[cfg(feature = "physics-3d-baryx")]
            baryx_3d: false,
            gamepad: GamepadMode::Disabled,
        }
    }

    /// Installs the rendering and 2D/3D presentation plugins without opening a window or a
    /// physical audio device, ready for offscreen rendering and screenshot verification.
    pub const fn offscreen() -> Self {
        let mut plugins = Self::headless();
        plugins.render_offscreen = true;
        plugins
    }

    /// Configures the default plugin stack for deterministic rollback netcode by omitting
    /// non-deterministic runtime plugins (`Ragdoll3dPlugin`) and switching `TiledNavMesh3dPlugin`
    /// to inline deterministic tile bakes.
    pub const fn with_deterministic_rollback(mut self) -> Self {
        self.deterministic_rollback = true;
        self
    }

    /// Replaces an existing plugin in place, including members of nested groups.
    pub fn set<P: Plugin>(self, plugin: P) -> PluginGroupBuilder {
        self.build().set(plugin)
    }

    /// Builds the default group with the selected plugin type disabled.
    pub fn disable<P: Plugin>(self) -> PluginGroupBuilder {
        self.build().disable::<P>()
    }

    /// Leaves gamepad setup to the caller. Synthetic input remains available.
    pub const fn without_gamepad(mut self) -> Self {
        self.gamepad = GamepadMode::Disabled;
        self
    }

    /// Enables gamepads for a standalone Winit/WGPU game on Windows, Linux, or macOS when the
    /// `gamepad` feature is enabled. Linux requires this opt-in because the evdev worker shuts
    /// down at process exit. Set `force_feedback` to request rumble on supported controllers.
    /// On browser Wasm this selects the ordinary browser gamepad provider.
    pub const fn with_process_owned_gamepad(mut self, force_feedback: bool) -> Self {
        self.gamepad = GamepadMode::ProcessOwned {
            _force_feedback: force_feedback,
        };
        self
    }

    /// Uses the supplied primary window for desktop or browser presentation.
    #[cfg(all(feature = "desktop-winit", feature = "render-wgpu"))]
    #[must_use]
    pub fn with_window(mut self, window: nara_window::Window) -> Self {
        self.window = Some(window);
        self
    }

    /// Sets the initial width and height for a desktop run.
    #[allow(unused_mut)]
    pub fn with_window_size(mut self, width: u32, height: u32) -> Self {
        #[cfg(all(feature = "desktop-winit", feature = "render-wgpu"))]
        if let Some(window) = &mut self.window {
            window.resolution = nara_window::WindowResolution::new(width, height);
        }
        let _ = (width, height);
        self
    }

    /// Select Baryx for the standard 3D physics plugin slot.
    #[cfg(feature = "physics-3d-baryx")]
    #[must_use]
    pub const fn with_baryx_3d(mut self) -> Self {
        self.baryx_3d = true;
        self
    }

    /// Sets the pixels-per-meter scale used by 2D physics solver tolerances and default gravity.
    #[allow(unused_mut)]
    pub const fn with_physics_2d_ppm(mut self, pixels_per_meter: f32) -> Self {
        #[cfg(feature = "physics-2d")]
        {
            self.physics_2d_ppm = Some(pixels_per_meter);
        }
        let _ = pixels_per_meter;
        self
    }
}

impl PluginGroup for DefaultPlugins {
    #[allow(unused_mut)]
    fn build(mut self) -> PluginGroupBuilder {
        let plugins = PluginGroupBuilder::new().add_group(MinimalPlugins);
        let _mock_audio = false;
        #[cfg(all(
            feature = "dev-agent",
            any(target_os = "linux", target_os = "macos", windows)
        ))]
        let (plugins, _mock_audio) = {
            let (plugins, mock) = nara_render_host::dev_launch::configure(
                plugins,
                &mut self.window,
                &mut self.render_offscreen,
                |world| {
                    #[cfg(feature = "scene-cooked")]
                    if !nara_scene::SceneManager::content_ready(world) {
                        return false;
                    }
                    nara_asset::runtime_assets_ready(world)
                },
            );
            (
                plugins.add_default::<nara_dev_runtime::DevRuntimeBindingsPlugin>(),
                mock,
            )
        };
        let _has_window = false;
        cfg_desktop_os! { [all(target_arch = "wasm32", target_os = "unknown")]
            #[cfg(all(feature = "desktop-winit", feature = "render-wgpu"))]
            let _has_window = self.window.is_some();
        }
        let wants_render = _has_window || self.render_offscreen;
        #[cfg(any(feature = "debug-draw", feature = "world-3d", feature = "sprite-3d"))]
        macro_rules! if_render {
            ($p:expr, $ty:ty) => {
                if wants_render {
                    $p.add_default::<$ty>()
                } else {
                    $p
                }
            };
        }
        #[cfg(feature = "render-wgpu")]
        let plugins = if wants_render {
            plugins
                .add_default::<nara_render_core::RenderPlugin>()
                .add_default::<nara_post_process::PostProcessPlugin>()
        } else {
            plugins
        };
        #[cfg(any(
            feature = "runtime-2d",
            feature = "render-3d",
            feature = "presentation-ui",
            feature = "sprite-3d-sim"
        ))]
        let plugins = plugins.add_default::<nara_asset::image::ImagePlugin>();
        #[cfg(feature = "content")]
        let plugins = plugins
            .add_default::<nara_content::loc::LocalizationPlugin>()
            .add_default::<nara_content::table::DataTablePlugin>();
        #[cfg(all(feature = "scene-3d", feature = "scene-cooked"))]
        let plugins =
            plugins.add_definition(optional_default::<nara_scene::WorldPartitionPlugin>());
        #[cfg(any(feature = "scene-cooked", feature = "animation-3d"))]
        let plugins = plugins
            .add_default::<nara_animation::AnimationPlugin>()
            .add_default::<nara_animation::TweenPlugin>()
            .add_default::<nara_animation::timeline::TimelinePlugin>();
        #[cfg(feature = "sprite-anim")]
        let plugins = plugins.add_default::<nara_sprite_anim::SpriteAnimationPlugin>();
        #[cfg(feature = "runtime-2d")]
        let plugins = plugins
            .add_default::<nara_render_2d::FlatViewPlugin>()
            .add_definition(optional_default::<
                nara_render_2d::animation::SpriteAnimation2dProjectionPlugin,
            >())
            .add_default::<nara_render_2d::mesh2d::Mesh2dPlugin>()
            .add_default::<nara_render_2d::particles::ParticlePlugin>();
        #[cfg(any(feature = "camera-rig-2d", feature = "camera-rig-3d"))]
        let plugins = plugins.add_default::<nara_camera_rig::CameraRigPlugin>();
        #[cfg(feature = "picking-2d")]
        let plugins = plugins.add_default::<nara_picking::RayPick2dPlugin>();
        #[cfg(all(feature = "runtime-2d", feature = "scene-cooked"))]
        let plugins = plugins
            .add_default::<nara_render_2d::mesh2d::Mesh2dSourceHydrationPlugin>()
            .add_default::<nara_render_2d::sprite::SpriteSourceHydrationPlugin>()
            .add_definition(optional_default::<
                nara_render_2d::tilemap::TilemapSourceHydrationPlugin,
            >())
            .add_default::<nara_render_2d::sprite::SpritePropertyAnimationPlugin>();
        #[cfg(feature = "debug-draw")]
        let plugins = if_render!(plugins, nara_render_core::gpu::DebugDrawPlugin);
        #[cfg(feature = "runtime-ui")]
        let plugins = plugins.add_default::<nara_ui::UiPlugin>();
        #[cfg(all(
            feature = "runtime-ui",
            any(
                feature = "runtime-2d",
                feature = "render-3d",
                feature = "camera-rig-3d"
            )
        ))]
        let plugins = plugins.add_definition(optional_default::<AtmosphereUiSchedulePlugin>());
        #[cfg(feature = "debug-draw")]
        let plugins = if_render!(plugins, crate::debug_draw::DeveloperGeometryPlugin);
        #[cfg(feature = "debug-hud")]
        let plugins = if wants_render {
            plugins.add_definition(optional_default::<nara_ui::UiDebugHudPlugin>())
        } else {
            plugins
        };
        #[cfg(feature = "render-3d")]
        let plugins = if wants_render {
            plugins.add_group(crate::render3d::Render3dPlugin)
        } else {
            plugins
                .add_default::<nara_render_3d::Render3dCorePlugin>()
                .add_default::<nara_vfx_3d::Vfx3dSimulationPlugin>()
        };
        #[cfg(feature = "animation-3d")]
        let plugins = plugins
            .add_default::<nara_animation::PosePostProcessPlugin>()
            .add_default::<nara_animation::AnimationRetargetPlugin>();
        #[cfg(feature = "ragdoll")]
        let plugins = if self.deterministic_rollback {
            plugins
        } else {
            plugins.add_definition(optional_default::<nara_physics3d::ragdoll::Ragdoll3dPlugin>())
        };
        #[cfg(feature = "audio-occlusion-3d")]
        let plugins =
            plugins.add_definition(optional_default::<nara_audio::AudioOcclusion3dPlugin>());
        #[cfg(feature = "world-3d-sim")]
        let plugins = plugins.add_default::<nara_world_3d::World3dSimulationPlugin>();
        #[cfg(feature = "world-3d")]
        let plugins = if_render!(plugins, nara_world_3d::World3dRenderPlugin);
        #[cfg(feature = "gridmap-3d")]
        let plugins = plugins.add_group(nara_gridmap_3d_bridge::GridMap3dPlugins);
        #[cfg(feature = "sprite-3d-sim")]
        let plugins = plugins.add_default::<nara_sprite_3d::Sprite3dSimulationPlugin>();
        #[cfg(feature = "sprite-3d")]
        let plugins = if_render!(plugins, nara_sprite_3d::Sprite3dRenderPlugin);
        #[cfg(feature = "picking-3d")]
        let plugins = plugins.add_default::<nara_picking::RayPick3dPlugin>();
        #[cfg(feature = "physics-2d")]
        let plugins = {
            let plugins = plugins.add_default::<nara_physics2d::Physics2dPlugin>();
            match self.physics_2d_ppm {
                Some(ppm) => plugins.add(Physics2dScalePlugin(ppm)),
                None => plugins,
            }
        };
        #[cfg(all(feature = "debug-draw", feature = "physics-2d"))]
        let plugins = if_render!(plugins, nara_physics2d::PhysicsDebugDraw2dPlugin);
        #[cfg(all(feature = "physics-3d", not(feature = "physics-3d-baryx")))]
        let plugins = plugins.add_default::<nara_physics3d::Physics3dPlugin>();
        #[cfg(feature = "physics-3d-baryx")]
        let plugins = if self.baryx_3d {
            plugins.add(nara_physics3d::Physics3dPlugin::baryx())
        } else {
            plugins.add_default::<nara_physics3d::Physics3dPlugin>()
        };
        #[cfg(all(feature = "debug-draw", feature = "physics-3d"))]
        let plugins = if_render!(plugins, nara_physics3d::PhysicsDebugDraw3dPlugin);
        #[cfg(feature = "nav-2d")]
        let plugins = plugins.add_default::<nara_nav::Nav2dPlugin>();
        #[cfg(feature = "nav-3d")]
        let plugins = plugins.add_default::<nara_nav::Nav3dPlugin>();
        #[cfg(feature = "nav-3d")]
        let plugins = plugins.add_definition(nara_nav::TiledNavMesh3dPlugin::definition(
            self.deterministic_rollback,
        ));
        let _ = (self.deterministic_rollback, wants_render);

        cfg_desktop_os! { [all(target_arch = "wasm32", target_os = "unknown")]
            #[cfg(all(feature = "desktop-winit", feature = "render-wgpu"))]
            if let Some(window) = self.window {
                #[cfg(all(feature = "gamepad", any(windows, target_os = "macos", target_os = "linux",
                    all(target_arch = "wasm32", target_os = "unknown"))))]
                let plugins = match self.gamepad {
                    GamepadMode::PlatformDefault if !cfg!(target_os = "linux") => plugins.add_default::<nara_input::GamepadPlugin>(),
                    GamepadMode::ProcessOwned { _force_feedback: feedback } => plugins.add(nara_input::GamepadPlugin::process_owned(feedback)),
                    _ => plugins,
                };
                #[cfg(feature = "audio")]
                let plugins = plugins.add_definition(nara_audio::plugin(cfg!(feature = "audio-device") && !_mock_audio));
                let plugins = plugins
                    .add_definition(nara_window::plugin(Some(window)))
                    .add_default::<nara_render_host::desktop::DesktopPresentationPlugin>();
                #[cfg(feature = "presentation-2d")]
                let plugins = plugins
                    .add_default::<nara_render_core::image::ImagePreparePlugin>()
                    .add_default::<nara_render_2d::sprite_render::SpriteRenderPlugin>();
                return plugins;
            }
        }
        #[cfg(not(all(feature = "desktop-winit", feature = "render-wgpu")))]
        if self.window_requested {
            return plugins.add_default::<MissingWindowBackendPlugin>();
        }

        #[cfg(feature = "audio")]
        let plugins = plugins.add_default::<nara_audio::AudioPlugin>();
        #[cfg(not(feature = "render-wgpu"))]
        if self.render_offscreen {
            return plugins.add_default::<MissingOffscreenRendererPlugin>();
        }
        #[cfg(feature = "presentation-2d")]
        if self.render_offscreen {
            return plugins
                .add_default::<nara_render_core::image::ImagePreparePlugin>()
                .add_default::<nara_render_2d::sprite_render::SpriteRenderPlugin>();
        }
        plugins
    }
}

#[cfg(any(
    feature = "debug-hud",
    all(
        feature = "runtime-ui",
        any(feature = "render-3d", feature = "camera-rig-3d")
    ),
    all(feature = "scene-3d", feature = "scene-cooked"),
    feature = "runtime-2d",
    feature = "ragdoll",
    feature = "audio-occlusion-3d"
))]
fn optional_default<P: Plugin + Default>() -> nara_app::PluginDefinition {
    let prerequisites = P::declaration().requires_plugins;
    nara_app::PluginDefinition::for_default::<P>()
        .with_optional_dependencies(prerequisites, prerequisites)
}

#[cfg(feature = "physics-2d")]
struct Physics2dScalePlugin(f32);

#[cfg(feature = "physics-2d")]
impl nara_app::Plugin for Physics2dScalePlugin {
    fn declaration() -> &'static nara_app::PluginDeclaration {
        const DECLARATION: nara_app::PluginDeclaration = nara_app::PluginDeclaration::new(
            nara_app::PluginId::new("nara.physics2d.scale"),
            nara_app::PluginCategory::Runtime,
        )
        .optional_requires_all(&[nara_physics2d::PHYSICS_2D_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut nara_app::App) -> Result<(), nara_app::PluginError> {
        let config =
            nara_physics2d::Physics2dConfig::with_pixels_per_meter(self.0).map_err(|error| {
                nara_app::PluginError::SetupFailed {
                    plugin: Self::declaration().id,
                    message: error.to_string(),
                }
            })?;
        app.insert_resource(config)?;
        Ok(())
    }
}

#[cfg(any(not(feature = "render-wgpu"), not(feature = "desktop-winit")))]
macro_rules! missing_backend_plugin {
    ($name:ident, $id:literal, $cat:ident, $msg:literal) => {
        #[derive(Default)]
        struct $name;
        impl nara_app::Plugin for $name {
            fn declaration() -> &'static nara_app::PluginDeclaration {
                const DECL: nara_app::PluginDeclaration = nara_app::PluginDeclaration::new(
                    nara_app::PluginId::new($id),
                    nara_app::PluginCategory::$cat,
                );
                &DECL
            }
            fn build(&self, _: &mut nara_app::App) -> Result<(), nara_app::PluginError> {
                Err(nara_app::PluginError::SetupFailed {
                    plugin: Self::declaration().id,
                    message: $msg.into(),
                })
            }
        }
    };
}

#[cfg(not(feature = "render-wgpu"))]
missing_backend_plugin!(
    MissingOffscreenRendererPlugin,
    "nara.render.missing-offscreen-backend",
    Render,
    "DefaultPlugins::offscreen() requires the `render-wgpu` feature (for example `2d`, `3d`, `dev-2d`, `dev-3d`, `full-2d`, or `full-3d`). Use `DefaultPlugins::headless()` for pure simulation runs."
);

#[cfg(not(all(feature = "desktop-winit", feature = "render-wgpu")))]
missing_backend_plugin!(
    MissingWindowBackendPlugin,
    "nara.window.missing-backend",
    Runtime,
    "DefaultPlugins::new(...) requires both the `desktop-winit` and `render-wgpu` features (for example `dev-2d`, `dev-3d`, `full-2d`, or `full-3d`). Use `DefaultPlugins::headless()` for windowless runs."
);

/// The platform backend is selected only for windowed apps.
#[derive(Clone, Debug)]
enum GamepadMode {
    PlatformDefault,
    Disabled,
    ProcessOwned { _force_feedback: bool },
}
