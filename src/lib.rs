//! Public facade for code-first Nara games.

#[cfg(feature = "debug-draw")]
pub mod debug_draw;

#[cfg(all(feature = "asset-watch", any(unix, windows)))]
pub use nara_asset::watch as asset_watch;
#[cfg(feature = "audio")]
pub use nara_audio as audio;
#[cfg(feature = "runtime-input")]
pub use nara_input as input;
#[cfg(any(feature = "nav-2d", feature = "nav-3d"))]
pub use nara_nav as nav;
#[cfg(feature = "physics-2d")]
pub use nara_physics2d as physics2d;
#[cfg(feature = "physics-3d")]
pub use nara_physics3d as physics3d;
#[cfg(any(feature = "runtime-2d", feature = "material-authoring"))]
pub use nara_render_2d as render2d;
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
#[cfg(any(
    feature = "runtime-2d",
    feature = "render-3d",
    feature = "runtime-ui",
    feature = "render-wgpu"
))]
pub use nara_render_data as render_data;
#[cfg(feature = "world-3d")]
pub use nara_world_3d as world3d;
#[cfg(feature = "render-3d")]
pub use {nara_gameplay_3d as gameplay3d, nara_render_3d as render3d};
/// Portable NSAV persistence. The browser `full-2d` and `full-3d` profiles include
/// `install_web_save_backend` for a game-owned project ID and role, plus direct IndexedDB access.
#[cfg(feature = "save")]
pub mod save {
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
pub use {
    nara_app::{self as app, tasks},
    nara_asset as asset, nara_core as core, nara_ecs as ecs,
    nara_reflect::{self as reflect, SchemaValue},
    nara_scene as scene,
};

#[cfg(any(
    feature = "scene-authoring",
    feature = "scene-cooked",
    feature = "render-3d"
))]
pub use nara_animation::{self as animation, timeline};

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
    #[cfg(feature = "scene-cooked")]
    pub use nara_animation::timeline::{
        TimelineActivationEvent, TimelineAsset, TimelineAudioCueEvent, TimelineBindings,
        TimelineCameraCutEvent, TimelineClock, TimelineFinished, TimelineLoopMode,
        TimelinePlaybackState, TimelinePlayer, TimelinePlugin, TimelineSignalEvent,
        TimelineUpdateSet,
    };
    #[cfg(any(feature = "scene-cooked", feature = "render-3d"))]
    pub use nara_animation::{
        AnimationClock, AnimationPlayer, AnimationPlugin, Easing, KeyframeValue,
        PropertyAnimationClip, Tween2d, Tween3d, TweenFinished, TweenPlugin, TweenRepeat,
        TweenSequence, Tweens,
        graph::{AnimationEvent, AnimationGraph, AnimationGraphPlayer, RootMotion3d},
    };
    pub use nara_app::{
        AddPluginsError, App, AppExit, AppExitRequests, AppRunError, CoreStage,
        CoreStage::{
            Extract as RenderExtract, First, FixedUpdate, Last, PostUpdate, PreUpdate, Update,
        },
        FixedTime, FixedUpdateSet, NextState, OnEnter, OnExit, Plugin, PluginCategory,
        PluginDeclaration, PluginError, PluginGroup, PluginId, RealTime, RuntimeInstance,
        RuntimeState, StartupStage,
        StartupStage::Scene as Startup,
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
        Asset, AssetAppExt, AssetDependencyEdge, AssetDependencyGraph, AssetDependencyKind,
        AssetHandleId, AssetLease, AssetServer, Assets, Handle, RuntimeAssetSource,
        export_mesh_to_glb, export_scene_to_glb, load_asset_sync,
    };
    #[cfg(feature = "audio")]
    pub use nara_audio::{
        AttenuationModel, AudioAttenuation, AudioBusId, AudioClip, AudioClipBank, AudioClipSource,
        AudioClockMode, AudioCone3d, AudioDopplerSettings, AudioFinished, AudioListener,
        AudioListener3d, AudioMixAsset, AudioMixer, AudioOcclusion, AudioOcclusion3d,
        AudioPlayback, AudioPlayer, AudioReverbZone3d, AudioSendId, AudioStream,
        AudioStreamPlayback, AudioStreamPlayer, AudioStreamSettings, AudioVelocity3d, BusDucking,
        BusEffectConfig, LookaheadLimiterSettings, OneShotOptions, ReverbSendConfig, SpatialAudio,
        SpatialAudio3d, StreamPlayback, builtin_audio_schemas,
    };
    #[cfg(feature = "scene-3d")]
    pub use nara_core::{Aabb3d, BoundingSphere, Quat, Ray3d, spline::Spline3d};
    pub use nara_core::{
        AssetId, Color, DeterministicRng, RenderLayerMask, Stopwatch, Timer, TimerMode, Vec2, Vec3,
        spline::Spline2d,
    };
    pub use nara_ecs::{
        Bundle, Commands, Component, Entity, Query, Res, ResMut, Resource, SystemParam, World,
    };
    #[cfg(all(
        feature = "render-3d",
        feature = "runtime-input",
        feature = "physics-3d"
    ))]
    pub use nara_gameplay_3d::SpringArmCollision3d;
    #[cfg(feature = "render-3d")]
    pub use nara_gameplay_3d::{
        AnimationRetarget3d, AnimationRetargetMap, AnimationRetargetPlugin, BoneRetargetRule,
        BoneSocket, BoneSocketTarget, FabrikIk3d, HumanoidBone, IkPole3d, LookAtIk3d,
        PosePostProcessPlugin, PosePostProcessSet, SpringBone3d, SpringCollider3d, TwoBoneIk3d,
    };
    #[cfg(all(feature = "render-3d", feature = "physics-3d", feature = "audio"))]
    pub use nara_gameplay_3d::{AudioOcclusion3dPlugin, AudioOcclusionProbe3d};
    #[cfg(all(feature = "render-3d", feature = "runtime-input"))]
    pub use nara_gameplay_3d::{
        CameraBrain3d, CameraRig3dPlugin, CameraShake3dState, CameraTarget3d, FlyCamera3d,
        OrbitCameraState3d, Pickable3d, PointerPickEvent3d, RayPick3d, RayPick3dPlugin,
        SpringArmState3d, VirtualCamera3d,
    };
    #[cfg(all(feature = "render-3d", feature = "physics-3d"))]
    pub use nara_gameplay_3d::{
        PhysicalBone3d, PhysicalBoneJoint3d, PhysicalBoneShape3d, Ragdoll3d, Ragdoll3dPlugin,
        RagdollMode,
    };
    #[cfg(feature = "replay")]
    pub use nara_input::replay::{
        FixedInput, FixedInputReplay, FixedInputReplayPlugin, ReplayError, ReplayLog,
    };
    #[cfg(feature = "runtime-input")]
    pub use nara_input::{
        ActionBinding, ActionBuffer, ActionContext, ActionId, ActionMap, ActionMapBuilder,
        ActionMaps, ActionState, ActionTrigger, ActiveInputDevice, Axis2dBinding, AxisDirection,
        ButtonInput, DeadZoneShape, DeviceCalibrationKey, DeviceCalibrationProfile,
        DeviceCalibrations, GamepadAxis, GamepadButton, GamepadInput, GamepadInputKind,
        GamepadLayout, GamepadRumble, ImeEvent, ImeEventKind, InputBinding, InputCapture,
        InputCaptureResult, InputDeviceKind, InputSeatId, KeyCode, MouseAxis, MouseButton,
        MouseWheel, MouseWheelUnit, PointerCalibration, PointerState, RadialDeadZone, RebindPolicy,
        StickCalibration, StickCalibrationSession, TextInput, TouchInput, TouchPhase,
        TriggerCalibration,
    };
    #[cfg(feature = "nav-3d")]
    pub use nara_nav::{
        DirtyNavTiles, Nav3dPlugin, NavAgent3d, NavMeshAsset, NavMeshQuery, NavMeshTile3d,
        NavObstacle3d, NavObstacleShape3d, NavPath3d, NavPathResult, NavRaycastHit, NavTileBaker,
        NavTileConfig, NavTileCoord, OffMeshLink3d, TiledNavMesh3d, TiledNavMesh3dPlugin,
    };
    #[cfg(feature = "nav-2d")]
    pub use nara_nav::{
        Nav2dPlugin, Nav2dUpdateSet, NavAgent2d, NavMesh2dAsset, NavMesh2dQuery, NavObstacle2d,
        NavPath2d, NavPath2dResult, NavRaycastHit2d, OffMeshLink2d,
    };
    #[cfg(any(feature = "nav-2d", feature = "nav-3d"))]
    pub use nara_nav::{NavAreaId, NavAreaMask, NavMeshDimension, NavQueryFilter};
    #[cfg(feature = "physics-2d")]
    pub use nara_physics2d::{
        Buoyancy2d, Ccd2d, CharacterMotor2d, CharacterMovement2d, CharacterState2d, Collider2d,
        ColliderShape2d, CollisionEvent, CollisionGroups2d, CollisionLayerMask, CompoundBox2d,
        CompoundCollider2d, ContactEvent2d, ContactForceEvent2d, ContactPair2d, Damping2d,
        Dominance2d, ExternalForce2d, ExternalForceAtPoint2d, ExternalImpulse2d,
        ExternalImpulseAtPoint2d, GravityScale2d, Joint2d, JointKind2d, LockedAxes2d,
        MassProperties2d, OneWayCollider2d, OneWayPassThrough2d, Physics2dPlugin, Physics2dSet,
        PhysicsArea2d, PhysicsAreaEvent2d, PhysicsAreaOverrideMode, PhysicsInterpolation,
        PhysicsInterpolationSettings, PhysicsMaterial2d, PhysicsPose2d, PhysicsQueryFilter2d,
        PhysicsWorld2d, PlatformerAutostep, PlatformerCharacter, PlatformerConfig,
        PlatformerJumpTimers, PlatformerMovement, PointGravity2d, PointProjection2d, RigidBody2d,
        Sensor2d, SensorEvent, Teleport2d, TopDownCharacter, Velocity2d, builtin_physics2d_schemas,
    };
    #[cfg(feature = "physics-3d")]
    pub use nara_physics3d::{
        Buoyancy3d, Ccd3d, CharacterAutostep3d, CharacterConfig3d, CharacterController3d,
        CharacterJumpTimers3d, CharacterMotor3d, CharacterMovement3d, CharacterState3d, Collider3d,
        ColliderGeometry3d, ColliderMesh3d, ColliderOffset3d, CollisionGroups3d,
        CompoundCollider3d, ContactEvent3d, ContactForceEvent3d, ContactPair3d, Damping3d,
        Dominance3d, ExternalForce3d, ExternalForceAtPoint3d, ExternalImpulse3d,
        ExternalImpulseAtPoint3d, GravityScale3d, Joint3d, JointKind3d, JointMotor3d, LockedAxes3d,
        MassProperties3d, Physics3dPlugin, Physics3dSet, PhysicsArea3d, PhysicsAreaEvent3d,
        PhysicsMaterial3d, PhysicsPose3d, PhysicsQueryFilter3d, PhysicsWorld3d, PointGravity3d,
        PointProjection3d, RaycastVehicle3d, RigidBody3d, Sensor3d, Sleeping3d, StepForce3d,
        Teleport3d, VehicleInput3d, VehicleWheel3d, VehicleWheelState3d, Velocity3d,
        builtin_physics3d_schemas,
    };
    #[cfg(all(feature = "physics-3d", not(feature = "physics-2d")))]
    pub use nara_physics3d::{
        CollisionEvent, CollisionLayerMask, PhysicsAreaOverrideMode, PhysicsInterpolation,
        PhysicsInterpolationSettings, SensorEvent,
    };
    pub use nara_reflect::{RegisterSchema, Schema, SchemaValue};
    #[cfg(feature = "runtime-2d")]
    pub use nara_render_2d::{
        Bone2d, Camera2d, Camera2dPlugin, CanvasBlendMode2d, CanvasGroup2d, ClipMask2d,
        GpuParticleEmitter2d, GpuParticleSpawnShape2d, MeshSkin2d, MultiMesh2d,
        MultiMesh2dInstance, MultiMesh2dInstances, Pickable2d, PointerPickEvent2d, RayPick2d,
        RayPick2dPlugin, Skeleton2d, SkeletonEntity2d, SkinWeight2d,
        animation::{SpriteAnimationEvent, SpriteAnimationSet, SpriteAnimator},
        camera::{
            CameraBounds2d, CameraBrain2d, CameraFraming2d, CameraRig2d, CameraRig2dPlugin,
            CameraShake2d, CameraShake2dState, CameraTarget2d, CameraTargetGroup2d,
            CameraTracking2d, ParallaxLayer2d, VirtualCamera2d,
        },
        mesh2d::{Mesh2d, Mesh2dAsset, Mesh2dPlugin, Mesh2dSource, Mesh2dVertex},
        particles::{
            EmissionShape2d, ParticleClock2d, ParticleEmitter2d, ParticleEmitterConfig,
            ParticleEmitterState2d, ParticlePlugin,
        },
        pick_2d,
        sprite::{Sprite, SpriteAnchor, SpriteMaterial, TextureRegion},
        tilemap::{
            TileAtlasLayout, TileAutotileRule, TileCell, TileCoord, TileDefinition, TileIndex,
            TileLayer, TileNeighborMatch, TileRuleCandidate, TileRuleNeighbors, TileSet,
            TileSetAsset, TileTerrain, TileTerrainId, Tilemap,
        },
    };
    #[cfg(feature = "presentation-2d")]
    pub use nara_render_2d::{
        Trail2d, Trail2dState,
        lighting::{
            LightOccluder2d, Lighting2d, LightingDefaults2d, PointLight2d, SpotLight2d, Unlit2d,
        },
    };
    #[cfg(all(feature = "runtime-2d", feature = "scene-cooked"))]
    pub use nara_render_2d::{
        mesh2d::Mesh2dSourceHydrationPlugin, sprite::SpriteSourceHydrationPlugin,
    };
    #[cfg(feature = "render-3d")]
    pub use nara_render_3d::vfx::{
        Billboard3d, BillboardAlignment3d, Decal3d, DecalCoverage3d, DecalMaterial3d,
        EmissionShape3d, GpuParticleEmitter3d, GpuParticleSpawnShape3d, LifetimeCurve,
        NotDecalReceiver, ParticleEmitter3d, ParticleSettings3d, ParticleShape3d, Ribbon3d,
        Trail3d, TrailSettings3d, VfxBlend3d, VfxBlendMode,
    };
    #[cfg(feature = "render-3d")]
    pub use nara_render_3d::{
        AmbientLight, AreaLight3d, AtmosphericSky3d, AutoExposure3d, BaseColorRenderImage,
        CLOUD_SHADOW_LABEL, Camera3d, CameraCut3d, CameraShading3d, CameraShake3d,
        CloudShadowProjection, DayNightCycle3d, DayNightMoonLight, DayNightSample,
        DayNightSunLight, DepthOfFieldPass, DepthOfFieldSettings, DirectionalLight, EnvironmentMap,
        EnvironmentSettings3d, Fog3d, FogMode3d, GtaoSettings, IrradianceProbe3d, IrradianceSh3d,
        LightCookie3d, Lightmap3d, LightmapAtlas3d, LightmapUvRect, LightmapUvSet, LodGroup3d,
        LodGroup3dHandles, LodLevel3d, LodLevel3dHandles, LodState, Material3d, Material3dOptions,
        MaterialInstanceData3d, MaterialLayoutTier, Mesh3d, MeshColliderMode, MeshSkin3d,
        ModelAnimations, ModelInstance3d, ModelScene3d, ModelSceneOverrides, MorphTargetNames3d,
        MotionBlurPass, MotionBlurSettings, MotionVectors3d, MsaaSamples, MultiMesh3d,
        MultiMesh3dInstance, MultiMesh3dInstances, NotShadowCaster, NotShadowReceiver,
        OrbitCamera3d, Outline3d, PointLight, ProceduralSky, Projection3d, ReflectionCapture3d,
        ReflectionCaptureMode, ReflectionProbe3d, Render3dPlugin, Render3dShared, RenderFeature3d,
        RenderFeature3dCascades, RenderFeature3dLighting, RenderFeature3dPrepare,
        RenderFeature3dStage, RenderFeature3dView, ShadowBias3d, ShadowConfig3d, SkinnedMesh,
        Skybox, SpotLight, SpringArm3d, SpringArmSweep3d, SsrPass, SsrSettings, StandardMaterial,
        TaaPass, TaaSettings, TemporalJitter3d, ViewTemporalContext, WorldWind3d, WorldWind3dView,
        WorldWindState3d,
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
    pub use nara_render_core::{
        ClearColor, Extent2d, NormalizedViewport, PostProcessMode, RenderImage2d,
        RenderImagePacket, RenderImageTargets, RenderPlugin, RenderTarget, RenderTargetDependency,
        ViewLoadOp, WorldCanvas, WorldPointer,
    };
    #[cfg(any(
        feature = "runtime-2d",
        feature = "render-3d",
        feature = "runtime-ui",
        feature = "presentation-ui",
        feature = "render-wgpu"
    ))]
    pub use nara_render_data::{AlphaMode2d, RenderLayers, builtin_render_data_schemas};
    #[cfg(any(feature = "runtime-2d", feature = "render-3d", feature = "runtime-ui"))]
    pub use nara_render_data::{
        RENDER_DATA_PLUGIN_ID, RenderDataPlugin, register_render_data_schemas,
    };
    pub use nara_scene::spatial::{
        ChildOf, Children, GlobalTransform2d, InheritedVisibility, SpatialPlugin, SpatialSet,
        Transform2d, Visibility,
    };
    pub use nara_scene::{DespawnAfter, Name, Tags};
    #[cfg(feature = "scene-3d")]
    pub use nara_scene::{
        FloatingOrigin3d, FloatingOriginSettings3d, WorldOriginOffset3d, WorldOriginRebase,
        WorldOriginRebaseEvent, WorldOriginRebaseSet,
        spatial::{
            Frustum, GlobalTransform3d, MorphWeights3d, Spatial3dPlugin, Transform3d,
            ViewVisibility,
        },
    };
    #[cfg(feature = "scene-cooked")]
    pub use nara_scene::{
        PrefabAsset, PrefabAssetLoader, PrefabCommandsExt, PrefabInstantiateOptions, PrefabMember,
        PrefabOrigin, PrefabParentUnloadPolicy, PrefabReady, PrefabSpawnOutcome,
        RegisterSceneComponent, SceneAsset, SceneEvent, SceneInstanceId, SceneInstantiateOptions,
        SceneLoadProgress, SceneLoadState, SceneManager, SceneMember, ScenePlugin, ScenePreloadId,
        SceneRegistry, SceneTransition, SceneTransitionClock, SceneTransitionEvent,
        SceneTransitionKind, SceneTransitionPhase, SceneTransitionRequest,
        instantiate_prefab_asset_sync, instantiate_prefab_sync, instantiate_scene_asset_sync,
        instantiate_scene_sync, switch_scene_asset_sync, switch_scene_sync,
    };
    #[cfg(all(feature = "scene-3d", feature = "scene-cooked"))]
    pub use nara_scene::{
        StreamingSource3d, StreamingVolume3d, StreamingVolumeShape3d, WorldPartitionCell,
        WorldPartitionCellSource, WorldPartitionGrid, WorldPartitionGridSource,
        WorldPartitionPlugin, WorldPartitionState,
    };
    #[cfg(feature = "scene-cooked")]
    pub use nara_scene::{
        components::{AnimationSource, SpriteAnimatorSource, TilemapSource},
        loc::{LocaleChanged, LocaleId, Localization, LocalizationCatalog, LocalizationPlugin},
        table::{
            DataTableAsset, DataTablePlugin, DataTableRegistry, DataTableReloaded, TableKey,
            TableRow, TypedDataTable,
        },
    };
    #[cfg(all(
        feature = "runtime-ui",
        not(any(
            feature = "runtime-2d",
            feature = "presentation-ui",
            feature = "render-wgpu"
        ))
    ))]
    pub use nara_ui::Extent2d;
    #[cfg(feature = "debug-hud")]
    pub use nara_ui::UiDebugHudPlugin;
    #[cfg(feature = "runtime-ui")]
    pub use nara_ui::{
        Ui, UiActionEvent, UiDocument, UiId, UiSafeAreaMode, UiSurfaceMode, WorldUi3d,
        WorldUiBillboard, WorldUiMount, WorldUiResolution, WorldUiSource, binding::UiBindable,
    };
    #[cfg(feature = "presentation-ui")]
    pub use nara_ui::{UiInputSeat, UiInputSeats, UiNavigationRepeatSettings, UiPointerState};
    #[cfg(feature = "runtime-window")]
    pub use nara_window::{
        CursorGrabMode, CursorOptions, FileDropEvent, MonitorInfo, Monitors, PresentMode,
        PrimaryWindow, Window, WindowId, WindowLevel, WindowMode, WindowResolution,
        WindowSafeAreaInsets,
    };
    #[cfg(feature = "world-3d")]
    pub use nara_world_3d::{
        FogVolume3d, FoliageField3d, FoliageField3dSource, GeneratedTreeLods, Heightfield3dAsset,
        Heightfield3dLoader, InteractorShape3d, OceanSpectrumConfig, ProceduralTree3d, Terrain3d,
        Terrain3dSource, TerrainLayer3d, TreeGenerationError, TreeParams, TreePreset,
        VolumetricClouds3d, VolumetricFog3d, VolumetricGodrays3d, Water3d, WaterPlanarReflections,
        WaterSurfaceSample, WaterWaveModel, World3dPlugin, WorldInteractor3d,
    };
    #[cfg(all(feature = "world-3d", feature = "physics-3d"))]
    pub use nara_world_3d::{TerrainCollider3d, WaterFloater3d};
}
