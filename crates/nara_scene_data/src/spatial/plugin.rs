use nara_app::{
    App, CoreStage, FixedSimSet, FixedUpdateSet, Plugin, PluginCategory, PluginDeclaration,
    PluginError, PluginId, RollbackCompatibility, StartupStage,
};
use nara_ecs::{IntoScheduleConfigs, SystemSet, bevy_ecs::schedule::ApplyDeferred};

use super::{WorldOriginRebase, WorldOriginRebaseSet, propagate_spatial, register_spatial};

pub const SPATIAL_PLUGIN_ID: PluginId = PluginId::new("nara.scene.spatial");
const SPATIAL_PLUGIN_DECLARATION: PluginDeclaration =
    PluginDeclaration::new(SPATIAL_PLUGIN_ID, PluginCategory::Core)
        .with_rollback_compatibility(RollbackCompatibility::Checkpointable);

/// Cross-crate spatial phases in startup, fixed update, PostUpdate and Extract.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, SystemSet)]
pub enum SpatialSet {
    StartupSetup,
    Startup,
    StartupReady,
    BeforeFixed,
    Restore,
    SpatialPropagateInitial,
    CameraRig,
    PosePostProcess,
    SpatialPropagatePose,
    PublishSockets,
    SpatialPropagateAttachments,
    CameraBrain,
    PostRebaseRefresh,
    ExtractPropagate,
    PlanarReflectionViews,
}

/// Ordered scene hydration in TaskUpdate. These phases share the asset server
/// or require exclusive world access when instantiating authored components.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, SystemSet)]
pub enum SpatialTaskSet {
    Partition,
    Tiles,
    Tilemaps,
    Cameras,
    Meshes,
    Sprites,
    Sprites3d,
    DrawImages,
    Animation,
    SpriteAnimation,
    SpriteSample,
    SpriteProjection,
    Render3d,
    Models,
    Colliders,
    Terrain,
    Effects,
}

/// Fixed-step handoffs between spatial producers and consumers.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, SystemSet)]
pub enum SpatialFixedSet {
    RestorePhysics2d,
    RestorePhysics3d,
    RestoreProceduralPose,
    RestoreRagdollPose,
    CaptureReferences,
    AnimationHydration,
    ResolveTilemapAssets,
    HydrateResidentTerrains,
    Nav2d,
    Nav3d,
    SyncTerrainColliders,
    PropagateTerrain,
    UpdateWater,
    ApplyWaterForces,
    DriveCharacters2d,
    DriveCharacters3d,
    Physics2d,
    Physics3d,
    TimelinePrepare,
    AnimationPlayer,
    AnimationGraph,
    Tweens,
    AnimationRetarget,
    TimelineCommit,
    AnimationRootMotion,
    TimelineCleanup,
    Despawn,
    ApplyRagdollPose,
    TransformWriters,
    Propagate,
    CameraControls,
    CameraSolve,
    SpriteAnimation,
    Particles,
    HydrateAudioSources,
    GameplayClock,
    GameplayOcclusion,
    AudioSpatial,
}

/// Producers in the PostUpdate Restore phase.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, SystemSet)]
pub enum SpatialRestoreSet {
    TimelineCleanup,
    Despawn,
    ProceduralPose,
    RagdollPose,
    Retarget,
    Interpolate2d,
    Interpolate3d,
}

/// Ordered consumers of published PostUpdate spatial state.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, SystemSet)]
pub enum SpatialConsumerSet {
    StreamChunks,
    MaintainResidency,
    PublishResidency,
    SyncNavigation,
    SyncRenderProperties,
    UpdateInteractors,
    Vfx,
    VirtualParticles,
    FloatingText,
}

/// Extract handoffs around spatial publication and planar reflection views.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, SystemSet)]
pub enum SpatialExtractSet {
    PrepareCamera,
    Sky,
    PbrViews,
    FlatViews,
    MergeViews,
    PublishViews,
}

/// Subsystem order inside the origin transaction, after the rebased poses have published.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, SystemSet)]
pub enum OriginRebaseHandlerSet {
    Physics2d,
    Physics3d,
    Ragdoll,
    Animation,
    Navigation,
    Cameras,
    Picking,
    Audio,
    World,
    Particles2d,
    Vfx3d,
    Observers,
}

/// Publishes spatial state and installs the floating-origin barrier.
/// An anchor carrying FloatingOrigin3d opts into rebasing.
#[derive(Default)]
pub struct SpatialPlugin;

impl Plugin for SpatialPlugin {
    fn declaration() -> &'static PluginDeclaration {
        &SPATIAL_PLUGIN_DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        register_spatial(app.world_mut()?);
        crate::lifecycle::install_despawn_systems(app)?;
        #[cfg(feature = "runtime")]
        register_schemas(app)?;
        install_publication(app)?;
        super::origin::install(app)?;
        app.register_plugin_resource_checkpoint::<super::WorldOriginOffset3d>(SPATIAL_PLUGIN_ID)?
            .register_plugin_resource_checkpoint::<super::WindPhase3d>(SPATIAL_PLUGIN_ID)?
            .register_plugin_resource_checkpoint::<super::EnvironmentHistory3d>(
                SPATIAL_PLUGIN_ID,
            )?;
        use SpatialTaskSet::*;
        app.configure_sets(
            CoreStage::TaskUpdate,
            (
                Partition,
                Tiles,
                Tilemaps,
                Cameras,
                Meshes,
                Sprites,
                Sprites3d,
                DrawImages,
                Animation,
                SpriteAnimation,
                SpriteSample,
                SpriteProjection,
                Render3d,
                Models,
                Colliders,
                Terrain,
                Effects,
            )
                .chain(),
        )?;
        install_fixed_handoffs(app)?;
        install_frame_handoffs(app)
    }

    #[cfg(feature = "runtime")]
    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        register_schemas(app)
    }
}

#[cfg(feature = "runtime")]
fn register_schemas(app: &mut App) -> Result<(), PluginError> {
    use nara_reflect::{RegisterSchema, component_registry};

    if component_registry(app.world()).is_some() {
        app.ensure_schema::<super::Transform>()
            .and_then(|app| app.ensure_schema::<super::StaticTransform>())
            .and_then(|app| app.ensure_schema::<super::RenderOrder2d>())
            .and_then(|app| app.ensure_schema::<super::OriginExempt>())
            .and_then(|app| app.ensure_schema::<super::FloatingOrigin3d>())
            .and_then(|app| app.ensure_schema::<super::StreamingSource3d>())
            .and_then(|app| app.ensure_schema::<super::StreamingVolume3d>())
            .and_then(|app| app.ensure_schema::<super::WorldPartitionGridSource>())
            .map_err(|error| PluginError::SetupFailed {
                plugin: SPATIAL_PLUGIN_ID,
                message: error.to_string(),
            })?;
    }
    Ok(())
}

fn install_publication(app: &mut App) -> Result<(), PluginError> {
    use SpatialSet::*;

    app.configure_sets(
        StartupStage::Scene,
        (StartupSetup, Startup, StartupReady).chain(),
    )?
    .add_systems(
        StartupStage::Scene,
        (
            ApplyDeferred.after(StartupSetup).before(Startup),
            propagate_spatial.in_set(Startup),
        ),
    )?
    .configure_sets(
        CoreStage::FixedUpdate,
        BeforeFixed
            .after(FixedUpdateSet::Prepare)
            .before(FixedUpdateSet::Simulate),
    )?
    .add_systems(
        CoreStage::FixedUpdate,
        (
            propagate_spatial.in_set(BeforeFixed),
            propagate_spatial.in_set(SpatialFixedSet::Propagate),
        ),
    )?
    .add_systems(
        CoreStage::PostUpdate,
        (
            propagate_spatial.in_set(SpatialPropagateInitial),
            propagate_spatial.in_set(SpatialPropagatePose),
            propagate_spatial.in_set(SpatialPropagateAttachments),
            propagate_spatial.in_set(SpatialConsumerSet::PublishResidency),
        ),
    )?
    .add_systems(
        CoreStage::Extract,
        propagate_spatial.in_set(ExtractPropagate),
    )?;
    Ok(())
}

fn install_fixed_handoffs(app: &mut App) -> Result<(), PluginError> {
    use SpatialFixedSet::*;
    let fixed = CoreStage::FixedUpdate;
    app.configure_sets(
        fixed,
        (RestorePhysics2d, RestorePhysics3d, FixedUpdateSet::Prepare).chain(),
    )?
    .configure_sets(
        fixed,
        (
            RestoreProceduralPose,
            RestoreRagdollPose,
            CaptureReferences,
            AnimationHydration,
            ResolveTilemapAssets,
            HydrateResidentTerrains,
        )
            .chain()
            .in_set(FixedUpdateSet::Prepare)
            .after(FixedSimSet::Input),
    )?
    .configure_sets(fixed, (Nav2d, Nav3d).chain().in_set(FixedSimSet::NavPlan))?
    .configure_sets(
        fixed,
        (
            SyncTerrainColliders,
            PropagateTerrain,
            UpdateWater,
            ApplyWaterForces,
        )
            .chain()
            .in_set(FixedUpdateSet::Simulate)
            .after(FixedSimSet::GameplayIntent)
            .before(FixedSimSet::CharacterMotor),
    )?
    .configure_sets(
        fixed,
        (DriveCharacters2d, DriveCharacters3d)
            .chain()
            .in_set(FixedSimSet::CharacterMotor),
    )?
    .configure_sets(
        fixed,
        (Physics2d, Physics3d)
            .chain()
            .in_set(FixedSimSet::PhysicsStep),
    )?
    .configure_sets(
        fixed,
        (
            TimelinePrepare,
            AnimationPlayer,
            AnimationGraph,
            Tweens,
            AnimationRetarget,
            TimelineCommit,
        )
            .chain()
            .in_set(FixedSimSet::AnimationSample),
    )?
    .configure_sets(fixed, AnimationRootMotion.in_set(FixedSimSet::RootMotion))?
    .configure_sets(
        fixed,
        (
            TimelineCleanup,
            Despawn,
            ApplyRagdollPose,
            FixedSimSet::TransformCommit,
        )
            .chain()
            .in_set(FixedUpdateSet::Finalize),
    )?
    .configure_sets(
        fixed,
        (TransformWriters, Propagate)
            .chain()
            .in_set(FixedSimSet::TransformCommit),
    )?
    .configure_sets(
        fixed,
        (
            CameraControls,
            CameraSolve,
            WorldOriginRebaseSet,
            SpatialSet::PostRebaseRefresh,
            SpriteAnimation,
            Particles,
            HydrateAudioSources,
            GameplayClock,
            GameplayOcclusion,
            AudioSpatial,
        )
            .chain()
            .in_set(FixedUpdateSet::Finalize)
            .after(FixedSimSet::TransformCommit),
    )?;
    Ok(())
}

fn install_frame_handoffs(app: &mut App) -> Result<(), PluginError> {
    use SpatialSet::*;
    let post = CoreStage::PostUpdate;
    app.configure_sets(
        post,
        (
            Restore,
            SpatialPropagateInitial,
            CameraRig,
            PosePostProcess,
            SpatialPropagatePose,
            PublishSockets,
            SpatialPropagateAttachments,
            CameraBrain,
            WorldOriginRebaseSet,
            PostRebaseRefresh,
        )
            .chain(),
    )?
    .configure_sets(
        post,
        (
            SpatialRestoreSet::TimelineCleanup,
            SpatialRestoreSet::Despawn,
            SpatialRestoreSet::ProceduralPose,
            SpatialRestoreSet::RagdollPose,
            SpatialRestoreSet::Retarget,
            SpatialRestoreSet::Interpolate2d,
            SpatialRestoreSet::Interpolate3d,
        )
            .chain()
            .in_set(Restore),
    )?
    .configure_sets(
        post,
        (
            SpatialConsumerSet::StreamChunks,
            SpatialConsumerSet::MaintainResidency,
            SpatialConsumerSet::PublishResidency,
            SpatialConsumerSet::SyncNavigation,
            SpatialConsumerSet::SyncRenderProperties,
            SpatialConsumerSet::UpdateInteractors,
            SpatialConsumerSet::Vfx,
            SpatialConsumerSet::VirtualParticles,
            SpatialConsumerSet::FloatingText,
        )
            .chain()
            .after(PostRebaseRefresh),
    )?
    .configure_sets(
        CoreStage::Extract,
        (
            SpatialExtractSet::PrepareCamera,
            ExtractPropagate,
            SpatialExtractSet::Sky,
            SpatialExtractSet::PbrViews,
            PlanarReflectionViews,
            SpatialExtractSet::FlatViews,
            SpatialExtractSet::MergeViews,
            SpatialExtractSet::PublishViews,
        )
            .chain(),
    )?
    .configure_sets(
        WorldOriginRebase,
        (
            OriginRebaseHandlerSet::Physics2d,
            OriginRebaseHandlerSet::Physics3d,
            OriginRebaseHandlerSet::Ragdoll,
            OriginRebaseHandlerSet::Animation,
            OriginRebaseHandlerSet::Navigation,
            OriginRebaseHandlerSet::Cameras,
            OriginRebaseHandlerSet::Picking,
            OriginRebaseHandlerSet::Audio,
            OriginRebaseHandlerSet::World,
            OriginRebaseHandlerSet::Particles2d,
            OriginRebaseHandlerSet::Vfx3d,
            OriginRebaseHandlerSet::Observers,
        )
            .chain()
            .in_set(WorldOriginRebaseSet),
    )?;
    Ok(())
}
