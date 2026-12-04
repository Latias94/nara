//! Public facade for code-first Nara games.

#[cfg(feature = "debug-draw")]
pub mod debug_draw;

#[cfg(all(feature = "asset-watch", any(unix, windows)))]
pub use nara_asset::watch as asset_watch;
#[cfg(feature = "audio")]
pub use nara_audio as audio;
#[cfg(feature = "runtime-input")]
pub use nara_input as input;
#[cfg(feature = "nav-3d")]
pub use nara_nav as nav;
#[cfg(feature = "physics-2d")]
pub use nara_physics2d as physics2d;
#[cfg(feature = "physics-3d")]
pub use nara_physics3d as physics3d;
#[cfg(any(feature = "runtime-2d", feature = "material-authoring"))]
pub use nara_render_2d as render2d;
#[cfg(feature = "render-3d")]
pub use nara_render_3d as render3d;
#[cfg(any(
    feature = "material-authoring",
    feature = "runtime-2d",
    feature = "presentation-ui",
    feature = "render-wgpu",
    feature = "shader-wesl"
))]
pub use nara_render_core as render_core;
#[cfg(feature = "render-wgpu")]
pub use nara_render_core::gpu as render_wgpu;
#[cfg(all(feature = "web-save", target_arch = "wasm32", target_os = "unknown"))]
mod web_storage;
/// Portable NSAV persistence. On browser Wasm, `web-save` adds IndexedDB and is included
/// in the `full-2d` and `full-3d` profiles.
#[cfg(feature = "save")]
pub mod save {
    #[cfg(all(feature = "web-save", target_arch = "wasm32", target_os = "unknown"))]
    pub use crate::web_storage::IndexedDbSaveBackend;
    pub use nara_scene::save::*;
}
#[cfg(all(
    feature = "supervised-play",
    any(
        target_os = "windows",
        target_os = "macos",
        target_os = "linux",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd"
    )
))]
pub use live_bridge_plugin::LiveBridgePlugin;
#[cfg(feature = "runtime-ui")]
pub use nara_ui as ui;
#[cfg(feature = "runtime-window")]
pub use nara_window as window;
#[cfg(all(
    feature = "desktop-winit",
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
pub use nara_window::winit;
#[cfg(all(
    feature = "supervised-play",
    any(
        target_os = "windows",
        target_os = "macos",
        target_os = "linux",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd"
    )
))]
mod live_bridge_plugin {
    use nara_core::dev_channel::DevFrameEncoding;
    use nara_scene::bridge::{
        RuntimeBridgeLimits, RuntimeBridgeSession,
        live::{
            LiveReceiptLimits, LiveSampleStamp, SamplePhase, execute_live_bridge_json_observed,
            execute_live_bridge_postcard_observed, observe_live_startup,
        },
    };
    use nara_window::winit::supervised::{
        LiveBridgePlugin as WindowLiveBridgePlugin, LiveSamplePhase,
    };

    /// Scene-backed Live Play bridge for a native supervised runner. Grants are game-owned.
    #[allow(non_upper_case_globals)]
    pub const LiveBridgePlugin: WindowLiveBridgePlugin = WindowLiveBridgePlugin::new(
        |world, epoch| {
            Ok(RuntimeBridgeSession::open_live(
                world,
                epoch,
                RuntimeBridgeLimits::default(),
                LiveReceiptLimits::default(),
            )?)
        },
        |world, boundary, encoding, bytes| {
            let stamp = LiveSampleStamp {
                session_epoch: boundary.session_epoch,
                control_gen: boundary.control_gen,
                fixed_tick: boundary.fixed_tick,
                sample_phase: match boundary.sample_phase {
                    LiveSamplePhase::PreFixed => SamplePhase::PreFixed,
                    LiveSamplePhase::PostFixed => SamplePhase::PostFixed,
                    LiveSamplePhase::Paused => SamplePhase::Paused,
                    LiveSamplePhase::PostPresent => SamplePhase::PostPresent,
                },
            };
            Ok(match encoding {
                DevFrameEncoding::Json => execute_live_bridge_json_observed(world, stamp, bytes)?,
                DevFrameEncoding::Binary => {
                    execute_live_bridge_postcard_observed(world, stamp, bytes)?
                }
            })
        },
    )
    .with_observer(observe_live_startup);
}
#[cfg(feature = "runtime-core")]
pub use {nara_app as app, nara_asset as asset, nara_core as core, nara_ecs as ecs};
#[cfg(feature = "runtime-core")]
pub use {nara_app::tasks, nara_reflect as reflect, nara_scene as scene};

#[cfg(feature = "runtime-core")]
extern crate self as nara;

#[cfg(feature = "runtime-core")]
#[doc(hidden)]
pub mod __macro_support {
    pub use nara_reflect::__macro_support::*;
}

#[cfg(feature = "runtime-core")]
mod plugins;

#[cfg(feature = "runtime-core")]
pub use plugins::{DefaultPlugins, MinimalPlugins};

#[cfg(feature = "runtime-core")]
pub mod prelude {
    #[cfg(feature = "debug-draw")]
    pub use crate::debug_draw::{self, DebugDraw2d, DebugDraw3d, DebugDrawPlugin};
    pub use crate::{DefaultPlugins, MinimalPlugins};
    pub use nara_app::CoreStage::{
        Extract as RenderExtract, First, FixedUpdate, Last, PostUpdate, PreUpdate, Update,
    };
    pub use nara_app::StartupStage::Scene as Startup;
    pub use nara_app::{
        AddPluginsError, App, AppExit, AppExitRequests, AppRunError, CoreStage, FixedTime,
        FixedUpdateSet, NextState, OnEnter, OnExit, Plugin, PluginCategory, PluginDeclaration,
        PluginError, PluginGroup, PluginId, RealTime, RuntimeInstance, RuntimeState, StartupStage,
        State, StateTransition, States, VirtualTime,
    };
    #[cfg(any(
        feature = "runtime-2d",
        feature = "render-3d",
        feature = "presentation-ui"
    ))]
    pub use nara_asset::image::{
        AddressMode, AnisotropyClamp, FilterMode, MipmapFilterMode, SamplerDescriptor,
    };
    pub use nara_asset::{
        Asset, AssetAppExt, AssetHandleId, AssetServer, Assets, Handle, RuntimeAssetSource,
        load_asset_sync,
    };
    #[cfg(feature = "audio")]
    pub use nara_audio::{
        AudioClip, AudioClipSource, AudioFinished, AudioListener, AudioListener3d, AudioMixer,
        AudioPlayback, AudioPlayer, AudioStream, AudioStreamSettings, SpatialAudio, SpatialAudio3d,
        StreamPlayback,
    };
    #[cfg(feature = "scene-3d")]
    pub use nara_core::{Aabb3d, BoundingSphere, Quat, Ray3d};
    pub use nara_core::{AssetId, Color, Vec2, Vec3};
    pub use nara_ecs::{
        Bundle, Commands, Component, Entity, Query, Res, ResMut, Resource, SystemParam, World,
    };
    #[cfg(feature = "replay")]
    pub use nara_input::replay::{
        FixedInput, FixedInputReplay, FixedInputReplayPlugin, ReplayError, ReplayLog,
    };
    #[cfg(feature = "runtime-input")]
    pub use nara_input::{
        ActionBinding, ActionBuffer, ActionId, ActionMap, ActionMaps, ActionState,
        ActiveInputDevice, AxisDirection, ButtonInput, GamepadAxis, GamepadButton, GamepadInput,
        GamepadInputKind, GamepadRumble, ImeEvent, ImeEventKind, InputCapture, InputCaptureResult,
        InputDeviceKind, KeyCode, MouseButton, MouseWheel, MouseWheelUnit, PointerState,
        RadialDeadZone, RebindPolicy, TextInput, TouchInput, TouchPhase,
    };
    #[cfg(feature = "nav-3d")]
    pub use nara_nav::{Nav3dPlugin, NavAgent3d, NavMeshAsset, NavMeshQuery, NavPath3d};
    #[cfg(feature = "physics-2d")]
    pub use nara_physics2d::CollisionEvent;
    #[cfg(feature = "physics-2d")]
    pub use nara_physics2d::{
        Ccd2d, Collider2d, CollisionGroups2d, CompoundBox2d, CompoundCollider2d, Damping2d,
        ExternalForce2d, ExternalImpulse2d, GravityScale2d, Joint2d, JointKind2d, LockedAxes2d,
        Physics2dPlugin, Physics2dSet, PhysicsMaterial2d, PhysicsPose2d, PhysicsQueryFilter2d,
        PhysicsWorld2d, PlatformerAutostep, PlatformerCharacter, PlatformerConfig,
        PlatformerJumpTimers, PlatformerMovement, RigidBody2d, Sensor2d, Teleport2d,
        TopDownCharacter, Velocity2d,
    };
    #[cfg(all(feature = "physics-3d", not(feature = "physics-2d")))]
    pub use nara_physics3d::CollisionEvent;
    #[cfg(feature = "physics-3d")]
    pub use nara_physics3d::{
        Ccd3d, CharacterAutostep3d, CharacterConfig3d, CharacterController3d, CharacterMovement3d,
        Collider3d, ColliderGeometry3d, ColliderMesh3d, CollisionGroups3d, Damping3d,
        ExternalForce3d, ExternalImpulse3d, GravityScale3d, Joint3d, JointKind3d, LockedAxes3d,
        Physics3dPlugin, Physics3dSet, PhysicsMaterial3d, PhysicsPose3d, PhysicsQueryFilter3d,
        PhysicsWorld3d, RigidBody3d, Sensor3d, Teleport3d, Velocity3d,
    };
    pub use nara_reflect::{RegisterSchema, Schema};
    #[cfg(feature = "runtime-2d")]
    pub use nara_render_2d::animation::{SpriteAnimationEvent, SpriteAnimationSet, SpriteAnimator};
    #[cfg(feature = "presentation-2d")]
    pub use nara_render_2d::lighting::{LightOccluder2d, Lighting2d, PointLight2d};
    #[cfg(all(feature = "runtime-2d", feature = "scene-cooked"))]
    pub use nara_render_2d::sprite::SpriteSourceHydrationPlugin;
    #[cfg(feature = "runtime-2d")]
    pub use nara_render_2d::sprite::{Sprite, SpriteAnchor, SpriteMaterial, TextureRegion};
    #[cfg(feature = "runtime-2d")]
    pub use nara_render_2d::tilemap::{
        TileAtlasLayout, TileCell, TileCoord, TileDefinition, TileIndex, TileLayer, TileSet,
        TileSetAsset, Tilemap,
    };
    #[cfg(feature = "runtime-2d")]
    pub use nara_render_2d::{Camera2d, Camera2dPlugin};
    #[cfg(all(feature = "render-3d", feature = "physics-3d"))]
    pub use nara_render_3d::SpringArmCollision3d;
    #[cfg(feature = "render-3d")]
    pub use nara_render_3d::vfx::{Billboard3d, Decal3d, ParticleEmitter3d, Ribbon3d, Trail3d};
    #[cfg(feature = "render-3d")]
    pub use nara_render_3d::{
        AmbientLight, BaseColorRenderImage, Camera3d, CameraRig3dPlugin, CameraShading3d,
        DirectionalLight, EnvironmentMap, FlyCamera3d, Fog3d, FogMode3d, GtaoSettings, Material3d,
        Mesh3d, MeshColliderMode, MeshSkin3d, ModelAnimations, ModelInstance3d, ModelScene3d,
        ModelSceneOverrides, MsaaSamples, OrbitCamera3d, Outline3d, Pickable3d, PointLight,
        PointerPickEvent3d, ProceduralSky, Projection3d, RayPick3d, RayPick3dPlugin,
        ReflectionProbe3d, Render3dPlugin, Render3dShared, RenderFeature3d, RenderFeature3dPrepare,
        RenderFeature3dStage, RenderFeature3dView, SkinnedMesh, Skybox, SpotLight,
        SpringArmCamera3d, StandardMaterial,
    };
    #[cfg(any(
        feature = "runtime-2d",
        feature = "render-3d",
        feature = "presentation-ui"
    ))]
    pub use nara_render_core::image::{
        ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, ImagePlugin,
    };
    #[cfg(feature = "render-3d")]
    pub use nara_render_core::material::MaterialParameters;
    #[cfg(any(
        feature = "runtime-2d",
        feature = "presentation-ui",
        feature = "render-wgpu"
    ))]
    pub use nara_render_core::{ClearColor, RenderPlugin, WorldCanvas, WorldPointer};
    #[cfg(any(
        feature = "runtime-2d",
        feature = "presentation-ui",
        feature = "render-wgpu"
    ))]
    pub use nara_render_core::{
        Extent2d, PostProcessMode, RenderImage2d, RenderImagePacket, RenderImageTargets,
        RenderTarget, RenderTargetDependency,
    };
    pub use nara_scene::Name;
    pub use nara_scene::spatial::{
        ChildOf, Children, GlobalTransform2d, InheritedVisibility, SpatialPlugin, SpatialSet,
        Transform2d, Visibility,
    };
    #[cfg(feature = "scene-3d")]
    pub use nara_scene::spatial::{
        Frustum, GlobalTransform3d, Spatial3dPlugin, Transform3d, ViewVisibility,
    };
    #[cfg(feature = "scene-cooked")]
    pub use nara_scene::{
        RegisterSceneComponent, SceneAsset, SceneEvent, SceneInstanceId, SceneLoadProgress,
        SceneLoadState, SceneManager, SceneMember, ScenePlugin, ScenePreloadId, SceneRegistry,
        switch_scene_asset_sync, switch_scene_sync,
    };
    #[cfg(feature = "scene-cooked")]
    pub use nara_scene::{
        animation::{
            AnimationClock, AnimationPlayer, Easing, KeyframeValue, PropertyAnimationClip, Tween2d,
            graph::{AnimationEvent, AnimationGraph, AnimationGraphPlayer, RootMotion3d},
        },
        components::{AnimationSource, SpriteAnimatorSource, TilemapSource},
    };
    #[cfg(feature = "runtime-ui")]
    pub use nara_ui::{Ui, UiDocument, UiId, UiSurfaceMode};
}
