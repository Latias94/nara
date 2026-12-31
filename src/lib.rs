//! Public facade for code-first Nara games.

#[cfg(all(doc, feature = "full-2d"))]
#[doc = include_str!("../docs/guides/first-2d-game.md")]
mod first_2d_game_guide {}
#[cfg(all(doc, feature = "full-3d"))]
#[doc = include_str!("../docs/guides/first-3d-game.md")]
mod first_3d_game_guide {}
#[cfg(all(doc, feature = "render-3d", feature = "shader-wesl"))]
#[doc = include_str!("../docs/guides/shaders-and-rendering.md")]
mod shaders_and_rendering_guide {}

#[cfg(feature = "debug-draw")]
pub mod debug_draw;
#[cfg(all(
    feature = "dev-agent",
    any(target_os = "linux", target_os = "macos", windows)
))]
pub use nara_dev_runtime as dev_runtime;
#[cfg(feature = "geometry-gen")]
pub use nara_geometry_gen as geometry_gen;
#[cfg(feature = "texture-gen")]
pub use nara_texture_gen as texture_gen;

// All 3D render-data consumers also need the shared render-data contracts.
macro_rules! cfg_render_data {
    ([$($extra:meta),*] $($body:tt)+) => {
        #[cfg(any(feature = "camera-rig-3d", feature = "picking-3d", feature = "world-3d-sim",
            feature = "gridmap-3d", feature = "sprite-3d-sim", feature = "render-3d", $($extra),*))]
        $($body)+
    };
}

macro_rules! cfg_desktop_os {
    ([$($extra:meta),*] $($body:tt)+) => {
        #[cfg(any(windows, target_os = "macos", target_os = "linux", target_os = "freebsd", target_os = "dragonfly", target_os = "netbsd", target_os = "openbsd", $($extra),*))]
        $($body)+
    };
}

cfg_desktop_os! { []
    #[cfg(feature = "supervised-play")]
    pub use live_bridge_plugin::LiveBridgePlugin;
}
#[cfg(all(feature = "asset-watch", any(unix, windows)))]
pub use nara_asset::watch as asset_watch;
#[cfg(feature = "audio")]
pub use nara_audio as audio;
#[cfg(any(feature = "camera-rig-2d", feature = "camera-rig-3d"))]
pub use nara_camera_rig as camera_rig;

#[cfg(feature = "audio")]
#[cfg(any(feature = "camera-rig-2d", feature = "camera-rig-3d"))]
mod atmosphere_music;
#[cfg(feature = "audio")]
#[cfg(any(feature = "camera-rig-2d", feature = "camera-rig-3d"))]
pub use atmosphere_music::*;
#[cfg(feature = "ai")]
pub use nara_ai as ai;
#[cfg(feature = "content")]
pub use nara_content as content;
#[cfg(feature = "gi-3d")]
pub use nara_gi_3d as gi3d;
#[cfg(feature = "runtime-input")]
pub use nara_input as input;
#[cfg(feature = "narrative")]
pub use nara_narrative as narrative;
/// Cooked navigation, steering, and optional mesh baking.
#[cfg(any(feature = "nav-2d", feature = "nav-3d"))]
pub mod nav {
    pub use nara_nav::*;
    #[cfg(feature = "nav-bake-3d")]
    pub use nara_nav_bake::RerecastTileBaker;
    #[cfg(any(feature = "nav-bake-2d", feature = "nav-bake-3d"))]
    pub use nara_nav_bake::bake;

    /// Navigation types selected by the facade's runtime and baking features.
    pub mod prelude {
        pub use nara_nav::prelude::*;
        #[cfg(feature = "nav-bake-2d")]
        pub use nara_nav_bake::{
            NavAreaPolygon2d, NavBake2dError, NavBake2dInput, NavBake2dSettings, bake_nav_mesh_2d,
        };
        #[cfg(feature = "nav-bake-3d")]
        pub use nara_nav_bake::{
            NavBake3dGeometry, NavBake3dSettings, NavBakeError, NavBakeRegion, RerecastTileBaker,
        };
    }
}
#[cfg(feature = "gridmap-3d")]
pub mod gridmap_3d {
    pub use nara_gridmap_3d::*;
    pub use nara_gridmap_3d_bridge::{self as bridge, prelude::*};

    pub mod prelude {
        pub use nara_gridmap_3d::prelude::*;
        pub use nara_gridmap_3d_bridge::prelude::*;
    }
}
#[cfg(feature = "gameplay")]
pub use nara_gameplay as gameplay;
#[cfg(any(feature = "nav-bake-2d", feature = "nav-bake-3d"))]
pub use nara_nav_bake as nav_bake;
#[cfg(feature = "net")]
pub use nara_net as net;
#[cfg(feature = "render-3d")]
pub use nara_pbr_shader as pbr_shader;
#[cfg(feature = "physics-2d")]
pub use nara_physics2d as physics2d;
#[cfg(feature = "physics-3d")]
pub use nara_physics3d as physics3d;
#[cfg(any(feature = "picking-2d", feature = "picking-3d"))]
pub use nara_picking as picking;
#[cfg(any(feature = "runtime-2d", feature = "material-authoring"))]
pub use nara_render_2d as render2d;
#[cfg(feature = "runtime-2d")]
pub use nara_render_2d::{
    BackBufferCopy2d, BackBufferSprite2d, SpriteMask2d, SpriteMaskMode, SpriteMaskReceiver2d,
};
#[cfg(feature = "sprite-3d-sim")]
pub use nara_sprite_3d as sprite_3d;
#[cfg(feature = "sprite-anim")]
pub use nara_sprite_anim as sprite_anim;
#[cfg(feature = "video")]
pub use nara_video as video;
#[cfg(feature = "video-render")]
pub use nara_video_render as video_render;
#[cfg(any(feature = "render-3d", feature = "camera-rig-3d"))]
pub mod render3d;
#[cfg(feature = "render-wgpu")]
pub use nara_post_process as post_process;
#[cfg(feature = "render-3d")]
pub use nara_post_process_3d as post_process3d;
#[cfg(any(
    feature = "material-authoring",
    feature = "runtime-2d",
    feature = "presentation-ui",
    feature = "render-wgpu",
    feature = "shader-wesl",
    feature = "camera-rig-3d",
    feature = "picking-3d"
))]
pub use nara_render_core as render_core;
#[cfg(feature = "render-wgpu")]
pub use nara_render_host as render_host;
#[cfg(feature = "render-wgpu")]
pub use render_wgpu::{GpuCapabilitiesSummary, GpuFeatureTier};
#[cfg(feature = "render-wgpu")]
pub mod render_wgpu {
    pub use nara_post_process::{
        CustomPostProcess, CustomPostProcessStack, FullscreenMaterial, FullscreenMaterialAppExt,
        FullscreenShader, PostProcessPlugin, PostProcessRegistryExt, SelectionOutline,
        register_stock_post_process,
    };
    pub use nara_render_core::gpu::pass::{GpuCapabilitiesSummary, GpuFeatureTier};
    pub use nara_render_core::gpu::*;
    cfg_desktop_os! { [all(target_arch = "wasm32", target_os = "unknown")]
        #[cfg(feature = "desktop-winit")]
        pub use nara_render_host::desktop;
    }
    #[cfg(not(target_family = "wasm"))]
    pub use nara_render_host::offscreen::*;
    #[cfg(not(target_family = "wasm"))]
    pub use nara_render_host::png::write_rgba8_png;
    pub use nara_render_host::png::{ReadbackError, encode_rgba8_png};
    #[cfg(all(
        feature = "desktop-winit",
        any(not(target_family = "wasm"), target_os = "unknown")
    ))]
    pub use nara_render_host::surface::{
        DesktopSurface, SurfaceAcquisition, SurfaceError, SurfaceFrame, SurfaceFrameView,
    };
}
#[cfg(any(
    feature = "runtime-2d",
    feature = "render-wgpu",
    feature = "material-authoring",
    feature = "shader-authoring"
))]
pub use nara_render_core::{NoUninit, Pod, Zeroable};
cfg_render_data! { [feature = "runtime-2d", feature = "runtime-ui", feature = "render-wgpu"]
    pub use nara_render_data as render_data;
}
cfg_render_data! { []
    pub use nara_render_data_3d as render_data_3d;
}
/// Portable NSAV persistence. The browser `full-2d` and `full-3d` profiles include
/// `install_web_save_backend` for a game-owned project ID and role, plus direct IndexedDB access.
#[cfg(feature = "save")]
pub use nara_save as save;
/// Hostless Fret UI. `full-2d` and `full-3d` mount cooked `.fretb` without a compiler.
/// `ui-source` enables source preview in `dev-2d` and `dev-3d`, and `ui-authoring` adds Cook.
/// Use `ui::FretHostBindings` to connect embedded images to game data and actions.
#[cfg(feature = "runtime-ui")]
pub use nara_ui as ui;
#[cfg(feature = "render-3d")]
pub use nara_vfx_3d as vfx3d;
#[cfg(feature = "runtime-window")]
pub use nara_window as window;
cfg_desktop_os! { [all(target_arch = "wasm32", target_os = "unknown")]
    #[cfg(feature = "desktop-winit")]
    pub use nara_window::winit;
}
#[cfg(feature = "world-3d-sim")]
pub use nara_world_3d as world3d;
#[cfg(feature = "gpu-timestamps")]
pub use render_wgpu::{GpuScopeKind, GpuScopeTimings, GpuTimingScope, MAX_PROFILED_SCOPES};
cfg_desktop_os! { []
    #[cfg(feature = "supervised-play")]
    mod live_bridge_plugin;
}

#[cfg(any(feature = "runtime-core", feature = "net-ecs"))]
pub use nara_ecs as ecs;
#[cfg(feature = "runtime-core")]
pub use {
    nara_app::{self as app, tasks},
    nara_asset as asset, nara_scene as scene,
};
#[cfg(any(feature = "runtime-core", feature = "net"))]
pub use {
    nara_core::{self as core, diagnostics},
    nara_reflect::{self as reflect, SchemaValue},
};

#[cfg(any(
    feature = "scene-authoring",
    feature = "scene-cooked",
    feature = "animation-3d"
))]
pub use nara_animation::{self as animation, timeline};

#[cfg(any(feature = "runtime-core", feature = "net"))]
extern crate self as nara;

#[cfg(any(feature = "runtime-core", feature = "net"))]
#[doc(hidden)]
pub mod __macro_support {
    pub use nara_reflect::__macro_support::*;
}

#[cfg(feature = "runtime-core")]
mod plugins;

#[cfg(feature = "runtime-core")]
pub use plugins::*;

#[cfg(feature = "runtime-core")]
pub mod prelude {
    #[cfg(feature = "audio")]
    #[cfg(any(feature = "camera-rig-2d", feature = "camera-rig-3d"))]
    pub use crate::atmosphere_music::*;
    #[cfg(feature = "debug-draw")]
    pub use crate::debug_draw::{self, DebugDraw2d, DebugDraw3d, DebugDrawPlugin};
    #[cfg(any(feature = "nav-2d", feature = "nav-3d"))]
    pub use crate::nav::prelude::*;
    #[cfg(any(feature = "render-3d", feature = "camera-rig-3d"))]
    pub use crate::render3d::prelude::*;
    #[cfg(all(feature = "scene-hot-reload", any(unix, windows)))]
    pub use crate::scene::SceneHotReloadPlugin;
    pub use crate::{DefaultPlugins, MinimalPlugins};
    #[cfg(any(feature = "scene-cooked", feature = "animation-3d"))]
    pub use nara_animation::{
        graph::StateTransition as AnimStateTransition, prelude::*, timeline::TimelineUpdateSet,
    };
    pub use nara_app::{
        AddPluginsError, App, AppExit, AppExitRequests, AppRunError, ClockGroupId, CoreStage,
        CoreStage::{
            Extract as RenderExtract, First, FixedUpdate, Last, PostUpdate, PreUpdate, TaskUpdate,
            Update,
        },
        FixedMessage, FixedPreStep, FixedSimSet, FixedTime, FixedUpdateSet, FrameCleanup,
        FrameIntent, FrameIntentSet, HitstopTimer, NextState, OnEnter, OnExit, Plugin,
        PluginCategory, PluginDeclaration, PluginError, PluginGroup, PluginId, RealTime,
        RenderTime, RuntimeInstance, RuntimeState, RuntimeTimeSettings, SimClock, SimulationClock,
        SimulationClocks, StartupStage,
        StartupStage::Scene as Startup,
        State, StateTransition, States, VirtualTime, advance_simulation_clocks, in_state,
    };
    #[cfg(all(feature = "asset-image-import", not(target_arch = "wasm32")))]
    pub use nara_asset::image::load_image;
    #[cfg(any(
        feature = "runtime-2d",
        feature = "render-3d",
        feature = "presentation-ui"
    ))]
    pub use nara_asset::image::{
        AddressMode, AnisotropyClamp, FilterMode, MipmapFilterMode, SamplerDescriptor,
    };
    #[cfg(feature = "scene-3d")]
    pub use nara_asset::model::{
        CharacterRigAsset, MToonDescriptor, MToonOutlineWidthMode, MeshAsset, MeshAttributes,
        ModelAsset, ShadingModel3d, TextureBinding3d,
    };
    pub use nara_asset::prelude::*;
    pub use nara_asset::{
        AssetDependencyEdge, AssetDependencyGraph, AssetDependencyKind, AssetHandleId, AssetLease,
        BlendMode,
    };
    #[cfg(feature = "render-3d")]
    pub use nara_asset::{export_mesh_to_glb, export_scene_to_glb};
    #[cfg(feature = "audio")]
    pub use nara_audio::{builtin_audio_schemas, prelude::*};
    #[cfg(any(feature = "camera-rig-2d", feature = "camera-rig-3d"))]
    pub use nara_camera_rig::prelude::*;
    #[cfg(feature = "content")]
    pub use nara_content::prelude::*;
    #[cfg(all(feature = "content", feature = "scene-authoring"))]
    pub use nara_content::{loc::LocaleSettings, table::TableSettings};
    #[cfg(feature = "scene-3d")]
    pub use nara_core::{Aabb3d, BoundingSphere, Ray3d};
    pub use nara_core::{
        Affine3A, AssetId, Color, DeterministicRng, DocumentId, Extent2d, IVec2, IVec3,
        InputSeatId, LinearRgb, Mat3, Mat4, Quat, RenderLayerMask, Stopwatch, Timer, TimerMode,
        UVec2, UVec3, Vec2, Vec3, Vec4,
    };
    pub use nara_ecs::bevy_ecs::schedule::common_conditions::on_message;
    pub use nara_ecs::prelude::*;
    #[cfg(feature = "gridmap-3d")]
    pub use nara_gridmap_3d::prelude::*;
    #[cfg(feature = "gridmap-3d")]
    pub use nara_gridmap_3d_bridge::prelude::*;
    #[cfg(feature = "runtime-input")]
    pub use nara_input::prelude::*;
    #[cfg(feature = "replay")]
    pub use nara_input::replay::{
        FixedInputReplay, FixedInputReplayPlugin, ReplayError, ReplayLog,
    };
    #[cfg(feature = "narrative")]
    pub use nara_narrative::prelude::*;
    #[cfg(feature = "net-rollback")]
    pub use nara_net::prelude::*;
    #[cfg(feature = "physics-2d")]
    pub use nara_physics2d::{builtin_physics2d_schemas, prelude::*};
    #[cfg(feature = "physics-3d")]
    pub use nara_physics3d::{builtin_physics3d_schemas, prelude::*};
    #[cfg(any(feature = "picking-2d", feature = "picking-3d"))]
    pub use nara_picking::prelude::*;
    #[cfg(feature = "render-wgpu")]
    pub use nara_post_process::{
        CustomPostProcess, CustomPostProcessStack, FullscreenMaterial, FullscreenMaterialAppExt,
        FullscreenShader, PostProcessPlugin, PostProcessRegistryExt, SelectionOutline,
        register_stock_post_process,
    };
    pub use nara_reflect::{RegisterSchema, Schema, SchemaValue, prelude::*};
    #[cfg(feature = "runtime-2d")]
    pub use nara_render_2d::prelude::*;
    #[cfg(any(
        feature = "runtime-2d",
        feature = "render-3d",
        feature = "presentation-ui"
    ))]
    pub use nara_render_core::image::{
        ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, ImagePlugin,
    };
    #[cfg(any(
        feature = "runtime-2d",
        feature = "render-3d",
        feature = "material-authoring"
    ))]
    pub use nara_render_core::material::MaterialParameters;
    #[cfg(any(
        feature = "runtime-2d",
        feature = "render-wgpu",
        feature = "material-authoring",
        feature = "shader-authoring"
    ))]
    pub use nara_render_core::shader::PostProcessShaderAsset;
    #[cfg(any(
        feature = "runtime-2d",
        feature = "presentation-ui",
        feature = "render-wgpu"
    ))]
    pub use nara_render_core::{
        NormalizedViewport, PostProcessMode, RenderImage2d, RenderImagePacket, RenderImageTargets,
        RenderTargetDependency, ViewLoadOp, ViewOverrides, WorldCanvas, WorldPointer,
    };
    #[cfg(any(
        feature = "runtime-2d",
        feature = "render-3d",
        feature = "presentation-ui",
        feature = "render-wgpu"
    ))]
    pub use nara_render_core::{ViewportRect, prelude::*};
    #[cfg(any(
        feature = "runtime-2d",
        feature = "camera-rig-3d",
        feature = "picking-3d",
        feature = "world-3d-sim",
        feature = "render-3d",
        feature = "runtime-ui",
        feature = "presentation-ui",
        feature = "render-wgpu"
    ))]
    pub use nara_render_data::{
        AlphaMode, AtmosphereSettings, Camera, CameraPipeline, CameraPresentationPoses,
        CameraProjection, Flat2dCameraConfig, Pbr3dCameraConfig, PixelArtPreset2d, RenderLayers,
        builtin_render_data_schemas, prelude::*,
    };
    #[cfg(any(
        feature = "runtime-2d",
        feature = "camera-rig-3d",
        feature = "picking-3d",
        feature = "world-3d-sim",
        feature = "render-3d",
        feature = "runtime-ui"
    ))]
    pub use nara_render_data::{
        RENDER_DATA_PLUGIN_ID, RenderDataPlugin, register_render_data_schemas,
    };
    cfg_render_data! { []
        pub use nara_render_data_3d::{
            RENDER_DATA_3D_PLUGIN_ID, RenderData3dPlugin, builtin_render_data_3d_schemas, prelude::*,
            register_render_data_3d_schemas,
        };
    }
    #[cfg(all(feature = "render-wgpu", not(target_family = "wasm")))]
    pub use nara_render_host::OffscreenRunner;
    #[cfg(feature = "save")]
    pub use nara_save::prelude::*;
    #[cfg(feature = "scene-3d")]
    pub use nara_scene::{
        EnvironmentFrame3d, EnvironmentHistory3d, FloatingOrigin3d, FloatingOriginSettings3d,
        Spline3d, SurfaceAccumulationTargets3d, WindPhase3d, WorldOriginOffset3d,
        WorldOriginRebase, WorldOriginRebaseEvent, WorldOriginRebaseSet, WorldWind3d,
        spatial::{Frustum, MorphWeights3d, ViewVisibility},
        spline::{CorridorGrant, CorridorInterlock, SplineAdvanceResult, SplineFollower3d},
    };
    #[cfg(feature = "scene-cooked")]
    pub use nara_scene::{
        PrefabAssetLoader, PrefabCommandsExt, PrefabInstantiateOptions, PrefabMember, PrefabOrigin,
        PrefabParentUnloadPolicy, PrefabReady, PrefabSpawnFailed, PrefabSpawnOutcome,
        PrefabSpawnRequest, PrefabSpawnRequests, PrefabSpawnTicket, SceneInstantiateOptions,
        SceneLoadProgress, SceneLoadState, ScenePreloadId, SceneRegistry, SceneTransition,
        SceneTransitionClock, SceneTransitionEvent, SceneTransitionKind, SceneTransitionPhase,
        SceneTransitionRequest,
        components::{AnimationSource, SpriteAnimatorSource, TilemapSource},
        instantiate_prefab_asset_sync, instantiate_prefab_sync, instantiate_scene_asset_sync,
        instantiate_scene_sync, switch_scene_asset_sync,
    };
    pub use nara_scene::{
        Spline2d,
        prelude::*,
        spatial::{
            GlobalRenderOrder2d, GlobalTransform, InheritedVisibility, OriginExempt, RenderOrder2d,
            SpatialPlugin, SpatialSet, StaticTransform, Transform,
        },
        spline::CatmullRomKind,
    };
    #[cfg(all(feature = "scene-3d", feature = "scene-cooked"))]
    pub use nara_scene::{
        StreamingSource3d, StreamingVolume3d, StreamingVolumeShape3d, WorldPartitionCell,
        WorldPartitionCellSource, WorldPartitionGrid, WorldPartitionGridSource,
        WorldPartitionPlugin, WorldPartitionState,
    };
    #[cfg(feature = "sprite-3d-sim")]
    pub use nara_sprite_3d::prelude::*;
    #[cfg(feature = "sprite-anim")]
    pub use nara_sprite_anim::{SpriteAnimationPlugin, SpriteAnimator, SpriteFrameState};
    #[cfg(all(feature = "presentation-ui", feature = "audio"))]
    pub use nara_ui::UiSounds;
    #[cfg(feature = "debug-hud")]
    pub use nara_ui::{DebugHudConfig, DebugHudModifiers, DebugHudShortcut, UiDebugHudPlugin};
    #[cfg(feature = "runtime-ui")]
    pub use nara_ui::{
        FontFace, FretAction, FretHostBindings, Ui, UiActionEvent, UiDocument, UiDocumentAsset,
        UiId, UiOverlay, UiOverlayError, UiOverlayStatus, UiPlugin, UiSafeAreaMode, UiSurfaceMode,
        UiValue,
        binding::{
            UiBindable, UiBindingAppExt, UiBindingResult, UiCommitError, UiEditPhase,
            UiLivePreviewMode, UiTransactionOutcome, cancel_all_live_edits,
        },
        mount_ui_asset,
    };
    #[cfg(feature = "presentation-ui")]
    pub use nara_ui::{UiInputSeat, UiInputSeats, UiNavigationRepeatSettings, UiPointerState};
    #[cfg(all(feature = "runtime-ui", feature = "scene-3d"))]
    pub use nara_ui::{
        WorldUi3d, WorldUiBillboard, WorldUiMount, WorldUiResolution, WorldUiSource,
    };
    #[cfg(feature = "ui-source")]
    pub use nara_ui::{compile_fretb, parse_blueprint};
    #[cfg(feature = "render-3d")]
    pub use nara_vfx_3d::prelude::*;
    #[cfg(feature = "runtime-window")]
    pub use nara_window::{
        CursorGrabMode, CursorOptions, FileDropEvent, MonitorInfo, Monitors, PresentMode,
        PrimaryWindow, Window, WindowId, WindowLevel, WindowMode, WindowResolution,
        WindowSafeAreaInsets,
    };
    #[cfg(feature = "world-3d-sim")]
    pub use nara_world_3d::{Heightfield3dLoader, prelude::*};
}
