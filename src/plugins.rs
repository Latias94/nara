use nara_app::{Plugin, PluginGroup, PluginGroupBuilder};
#[cfg(any(
    feature = "debug-hud",
    all(feature = "runtime-ui", feature = "render-3d"),
    all(feature = "scene-3d", feature = "scene-cooked"),
    feature = "runtime-2d",
    feature = "ragdoll",
    feature = "audio-occlusion-3d"
))]
use nara_app::{PluginDefinition, PluginId};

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
        #[cfg(all(
            feature = "scene-cooked",
            any(feature = "physics-2d", feature = "runtime-2d")
        ))]
        let plugins = plugins.add_default::<TilemapSchedulePlugin>();
        #[cfg(any(
            feature = "runtime-2d",
            feature = "camera-rig-3d",
            feature = "picking-3d",
            feature = "world-3d-sim",
            feature = "render-3d",
            feature = "runtime-ui"
        ))]
        let plugins = plugins.add_default::<nara_render_data::RenderDataPlugin>();
        #[cfg(any(feature = "render-wgpu", feature = "runtime-2d"))]
        let plugins = plugins.add_default::<SpatialRenderSchedulePlugin>();
        #[cfg(feature = "runtime-input")]
        let plugins = plugins.add_default::<nara_input::InputPlugin>();
        #[cfg(feature = "replay")]
        let plugins = plugins.add_default::<nara_input::replay::FixedInputReplayPlugin>();
        plugins
    }
}

#[cfg(all(
    feature = "scene-cooked",
    any(feature = "physics-2d", feature = "runtime-2d")
))]
#[derive(Default)]
struct TilemapSchedulePlugin;

#[cfg(all(
    test,
    feature = "scene-cooked",
    any(feature = "physics-2d", feature = "runtime-2d")
))]
#[test]
fn minimal_plugins_reuse_the_tilemap_schedule() {
    let mut app = nara_app::App::new();
    app.add_plugins((MinimalPlugins, MinimalPlugins)).unwrap();
    assert!(app.has_plugin(TilemapSchedulePlugin::declaration().id));
}

#[cfg(all(
    feature = "scene-cooked",
    any(feature = "physics-2d", feature = "runtime-2d")
))]
impl Plugin for TilemapSchedulePlugin {
    fn declaration() -> &'static nara_app::PluginDeclaration {
        use nara_app::{PluginCategory, PluginDeclaration, PluginId, RollbackCompatibility};

        const DECLARATION: PluginDeclaration = PluginDeclaration::new(
            PluginId::new("nara.tilemap.schedule"),
            PluginCategory::Runtime,
        )
        .with_rollback_compatibility(RollbackCompatibility::Deterministic);
        &DECLARATION
    }

    fn build(&self, app: &mut nara_app::App) -> Result<(), nara_app::PluginError> {
        use nara_ecs::IntoScheduleConfigs;
        use nara_scene::{ResolveTilemapAssets, spatial::SpatialFixedSet};

        app.configure_sets(
            nara_app::CoreStage::FixedUpdate,
            ResolveTilemapAssets.in_set(SpatialFixedSet::ResolveTilemapAssets),
        )?;
        Ok(())
    }
}

#[cfg(all(
    feature = "runtime-ui",
    any(feature = "runtime-2d", feature = "render-3d")
))]
/// Orders UI mount asset requests after per-view atmosphere composition.
/// Included in DefaultPlugins. Install after UiPlugin in custom plugin groups.
#[derive(Default)]
pub struct AtmosphereUiSchedulePlugin;

#[cfg(all(
    feature = "runtime-ui",
    any(feature = "runtime-2d", feature = "render-3d")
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
        use nara_ecs::{IntoScheduleConfigs, SystemSet, bevy_ecs::schedule::NodeId};
        use nara_render_data::AtmosphereSet;
        use nara_scene::spatial::SpatialExtractSet;
        // UI mount and HUD publication both depend directly on merged views.
        // Complete composition first, before mount requests mutate AssetServer.
        let label = nara_app::CoreStage::Extract;
        let graph = app
            .get_schedule(label)
            .expect("UiPlugin installs Extract")
            .graph();
        let publish = graph
            .system_sets
            .get_key(SpatialExtractSet::PublishViews.intern())
            .expect("UiPlugin publishes views");
        let views = graph
            .system_sets
            .get_key(nara_render_core::view::RenderExtractSet::Views.intern())
            .expect("UiPlugin consumes merged views");
        let members = graph.hierarchy().graph();
        let mounts: Vec<_> = graph
            .systems
            .iter()
            .filter(|(key, _, _)| {
                graph
                    .dependency()
                    .graph()
                    .contains_edge(NodeId::Set(views), NodeId::System(*key))
                    && members.contains_edge(NodeId::Set(publish), NodeId::System(*key))
            })
            .flat_map(|(_, system, _)| system.default_system_sets())
            .collect();
        if mounts.is_empty() {
            return Err(nara_app::PluginError::SetupFailed {
                plugin: Self::declaration().id,
                message: "UI publication must be installed before atmosphere scheduling".into(),
            });
        }
        for mount in mounts {
            app.configure_sets(label, AtmosphereSet::Pbr.before(mount))?;
        }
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
/// Optional bridges build when their prerequisites are active in the plugin plan.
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
    gamepad: gamepad_slot::Slot,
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
            render_offscreen: false,
            deterministic_rollback: false,
            #[cfg(feature = "physics-2d")]
            physics_2d_ppm: None,
            gamepad: gamepad_slot::Slot::default_window(),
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
            gamepad: gamepad_slot::Slot::none(),
        }
    }

    /// Installs the rendering and 2D/3D presentation plugins without opening a window or a
    /// physical audio device, ready for offscreen rendering and screenshot verification.
    pub const fn offscreen() -> Self {
        Self {
            #[cfg(all(feature = "desktop-winit", feature = "render-wgpu"))]
            window: None,
            #[cfg(not(all(feature = "desktop-winit", feature = "render-wgpu")))]
            window_requested: false,
            render_offscreen: true,
            deterministic_rollback: false,
            #[cfg(feature = "physics-2d")]
            physics_2d_ppm: None,
            gamepad: gamepad_slot::Slot::none(),
        }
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
        self.gamepad = gamepad_slot::Slot::none();
        self
    }

    /// Enables gamepads for a standalone Winit/WGPU game on Windows, Linux, or macOS when the
    /// `gamepad` feature is enabled. Linux requires this opt-in because the evdev worker shuts
    /// down at process exit. Set `force_feedback` to request rumble on supported controllers.
    /// On browser Wasm this selects the ordinary browser gamepad provider.
    pub const fn with_process_owned_gamepad(mut self, force_feedback: bool) -> Self {
        self.gamepad = gamepad_slot::Slot::process_owned(force_feedback);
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

    /// Sets the pixels-per-meter scale used by 2D physics solver tolerances and default gravity.
    pub const fn with_physics_2d_ppm(self, pixels_per_meter: f32) -> Self {
        #[cfg(feature = "physics-2d")]
        {
            let mut plugins = self;
            plugins.physics_2d_ppm = Some(pixels_per_meter);
            plugins
        }
        #[cfg(not(feature = "physics-2d"))]
        {
            let _ = pixels_per_meter;
            self
        }
    }
}

impl PluginGroup for DefaultPlugins {
    fn build(self) -> PluginGroupBuilder {
        #[cfg(all(feature = "desktop-winit", feature = "render-wgpu"))]
        let has_window = self.window.is_some();
        #[cfg(not(all(feature = "desktop-winit", feature = "render-wgpu")))]
        let has_window = false;
        let wants_render = has_window || self.render_offscreen;

        let plugins = PluginGroupBuilder::new().add_group(MinimalPlugins);
        #[cfg(feature = "render-wgpu")]
        let plugins = {
            #[cfg(all(
                feature = "desktop-winit",
                any(
                    windows,
                    target_os = "macos",
                    target_os = "linux",
                    target_os = "freebsd",
                    target_os = "dragonfly",
                    target_os = "netbsd",
                    target_os = "openbsd",
                    all(target_arch = "wasm32", target_os = "unknown")
                )
            ))]
            let windowed = self.window.is_some();
            #[cfg(not(all(
                feature = "desktop-winit",
                any(
                    windows,
                    target_os = "macos",
                    target_os = "linux",
                    target_os = "freebsd",
                    target_os = "dragonfly",
                    target_os = "netbsd",
                    target_os = "openbsd",
                    all(target_arch = "wasm32", target_os = "unknown")
                )
            )))]
            let windowed = false;
            if windowed || self.render_offscreen {
                plugins
                    .add_default::<nara_render_core::RenderPlugin>()
                    .add_default::<nara_post_process::PostProcessPlugin>()
            } else {
                plugins
            }
        };
        #[cfg(any(
            feature = "runtime-2d",
            feature = "render-3d",
            feature = "presentation-ui"
        ))]
        let plugins = plugins.add_default::<nara_render_core::image::ImagePlugin>();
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
        let plugins = if wants_render {
            plugins.add_default::<nara_render_core::gpu::DebugDrawPlugin>()
        } else {
            plugins
        };
        #[cfg(feature = "runtime-ui")]
        let plugins = plugins.add_default::<nara_ui::UiPlugin>();
        #[cfg(all(
            feature = "runtime-ui",
            any(feature = "runtime-2d", feature = "render-3d")
        ))]
        let plugins = plugins.add_definition(optional_default::<AtmosphereUiSchedulePlugin>());
        #[cfg(feature = "debug-draw")]
        let plugins = if wants_render {
            plugins.add_default::<crate::debug_draw::DeveloperGeometryPlugin>()
        } else {
            plugins
        };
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
        let plugins = if wants_render {
            plugins.add_default::<nara_world_3d::World3dRenderPlugin>()
        } else {
            plugins
        };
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
        let plugins = if wants_render {
            plugins.add_default::<nara_physics2d::PhysicsDebugDraw2dPlugin>()
        } else {
            plugins
        };
        #[cfg(feature = "physics-3d")]
        let plugins = plugins.add_default::<nara_physics3d::Physics3dPlugin>();
        #[cfg(all(feature = "debug-draw", feature = "physics-3d"))]
        let plugins = if wants_render {
            plugins.add_default::<nara_physics3d::PhysicsDebugDraw3dPlugin>()
        } else {
            plugins
        };
        #[cfg(feature = "nav-2d")]
        let plugins = plugins.add_default::<nara_nav::Nav2dPlugin>();
        #[cfg(feature = "nav-3d")]
        let plugins = plugins.add_default::<nara_nav::Nav3dPlugin>();
        #[cfg(feature = "nav-3d")]
        let plugins = plugins.add(
            nara_nav::TiledNavMesh3dPlugin::default()
                .with_deterministic_bakes(self.deterministic_rollback),
        );
        let _ = (self.deterministic_rollback, wants_render);

        cfg_desktop_os! { [all(target_arch = "wasm32", target_os = "unknown")]
            #[cfg(all(feature = "desktop-winit", feature = "render-wgpu"))]
            if let Some(window) = self.window {
                let plugins = self.gamepad.install(plugins);
                #[cfg(all(feature = "audio", not(feature = "audio-device")))]
                let plugins = plugins.add_default::<nara_audio::AudioPlugin>();
                #[cfg(feature = "audio-device")]
                let plugins = plugins.add_definition(nara_app::PluginDefinition::infallible(
                    nara_app::PluginDefinitionId::new("nara.audio.default-device", 1),
                    [],
                    nara_audio::AudioPlugin::device,
                ));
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
        let _ = self.gamepad;
        #[cfg(feature = "audio")]
        let plugins = plugins.add_default::<nara_audio::AudioPlugin>();
        if self.render_offscreen {
            #[cfg(not(feature = "render-wgpu"))]
            return plugins.add_default::<MissingOffscreenRendererPlugin>();
            #[cfg(feature = "render-wgpu")]
            {
                #[cfg(feature = "presentation-2d")]
                let plugins = plugins
                    .add_default::<nara_render_core::image::ImagePreparePlugin>()
                    .add_default::<nara_render_2d::sprite_render::SpriteRenderPlugin>();
                return plugins;
            }
        }
        plugins
    }
}

#[cfg(any(
    feature = "debug-hud",
    all(feature = "runtime-ui", feature = "render-3d"),
    all(feature = "scene-3d", feature = "scene-cooked"),
    feature = "runtime-2d",
    feature = "ragdoll",
    feature = "audio-occlusion-3d"
))]
fn optional_default<P: Plugin + Default>() -> PluginDefinition {
    let prerequisites: &'static [PluginId] = P::declaration().requires_plugins;
    PluginDefinition::for_default::<P>().with_optional_dependencies(prerequisites, prerequisites)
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

#[cfg(not(feature = "render-wgpu"))]
#[derive(Default)]
struct MissingOffscreenRendererPlugin;

#[cfg(not(feature = "render-wgpu"))]
impl nara_app::Plugin for MissingOffscreenRendererPlugin {
    fn declaration() -> &'static nara_app::PluginDeclaration {
        const DECLARATION: nara_app::PluginDeclaration = nara_app::PluginDeclaration::new(
            nara_app::PluginId::new("nara.render.missing-offscreen-backend"),
            nara_app::PluginCategory::Render,
        );
        &DECLARATION
    }

    fn build(&self, _app: &mut nara_app::App) -> Result<(), nara_app::PluginError> {
        Err(nara_app::PluginError::SetupFailed {
            plugin: Self::declaration().id,
            message: "DefaultPlugins::offscreen() requires the `render-wgpu` feature \
                      (for example `2d`, `3d`, `dev-2d`, `dev-3d`, `full-2d`, or `full-3d`). \
                      Use `DefaultPlugins::headless()` for pure simulation runs."
                .into(),
        })
    }
}

#[cfg(not(all(feature = "desktop-winit", feature = "render-wgpu")))]
#[derive(Default)]
struct MissingWindowBackendPlugin;

#[cfg(not(all(feature = "desktop-winit", feature = "render-wgpu")))]
impl nara_app::Plugin for MissingWindowBackendPlugin {
    fn declaration() -> &'static nara_app::PluginDeclaration {
        const DECLARATION: nara_app::PluginDeclaration = nara_app::PluginDeclaration::new(
            nara_app::PluginId::new("nara.window.missing-backend"),
            nara_app::PluginCategory::Runtime,
        );
        &DECLARATION
    }

    fn build(&self, _app: &mut nara_app::App) -> Result<(), nara_app::PluginError> {
        Err(nara_app::PluginError::SetupFailed {
            plugin: Self::declaration().id,
            message: "DefaultPlugins::new(...) requires both the `desktop-winit` and `render-wgpu` features \
                      (for example `dev-2d`, `dev-3d`, `full-2d`, or `full-3d`). Use `DefaultPlugins::headless()` \
                      for windowless runs."
                .into(),
        })
    }
}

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
mod gamepad_slot {
    use nara_app::PluginGroupBuilder;
    use nara_input::GamepadPlugin;

    #[derive(Clone, Debug)]
    pub(super) struct Slot(Option<GamepadPlugin>);

    impl Slot {
        pub(super) fn default_window() -> Self {
            Self(cfg!(not(target_os = "linux")).then(GamepadPlugin::default))
        }
        pub(super) const fn none() -> Self {
            Self(None)
        }
        pub(super) const fn process_owned(force_feedback: bool) -> Self {
            Self(Some(GamepadPlugin::process_owned(force_feedback)))
        }
        pub(super) fn install(self, plugins: PluginGroupBuilder) -> PluginGroupBuilder {
            match self.0 {
                Some(plugin) => plugins.add(plugin),
                None => plugins,
            }
        }
    }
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
mod gamepad_slot {
    #[derive(Clone, Debug)]
    pub(super) struct Slot;

    impl Slot {
        pub(super) const fn default_window() -> Self {
            Self
        }
        pub(super) const fn none() -> Self {
            Self
        }
        pub(super) const fn process_owned(_force_feedback: bool) -> Self {
            Self
        }
        cfg_desktop_os! { [all(target_arch = "wasm32", target_os = "unknown")]
            #[cfg(all(feature = "desktop-winit", feature = "render-wgpu"))]
            pub(super) fn install(
                self,
                plugins: nara_app::PluginGroupBuilder,
            ) -> nara_app::PluginGroupBuilder {
                plugins
            }
        }
    }
}
