use bevy_ecs::{
    resource::Resource,
    schedule::{IntoScheduleConfigs, ScheduleConfigs, SystemSet},
    system::ScheduleSystem,
};
use nara_app::{
    App, CoreStage, FixedUpdateSet, Plugin, PluginCategory, PluginDeclaration, PluginError,
    PluginId, StartupStage,
};

use super::{propagate_spatial, propagate_spatial_3d, register_spatial, register_spatial_3d};

pub const SPATIAL_PLUGIN_ID: PluginId = PluginId::new("nara.scene.spatial");
const SPATIAL_PLUGIN_DECLARATION: PluginDeclaration =
    PluginDeclaration::new(SPATIAL_PLUGIN_ID, PluginCategory::Core);

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, SystemSet)]
pub enum SpatialSet {
    /// Initialize globals for entities spawned at startup.
    Startup,
    /// Publish fixed-step inputs after preparation and its deferred commands.
    BeforeFixed,
    /// Publish simulation results in fixed-step finalization.
    AfterFixed,
    PostUpdate,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, SystemSet)]
struct Spatial2dPass(SpatialSet);

/// 3D hierarchy propagation inside each [`SpatialSet`] phase, before floating-origin rebasing.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, SystemSet)]
pub struct Spatial3dPass(pub SpatialSet);

/// Updates ECS transforms and visibility around simulation and before render extraction.
#[derive(Default)]
pub struct SpatialPlugin;

impl Plugin for SpatialPlugin {
    fn declaration() -> &'static PluginDeclaration {
        &SPATIAL_PLUGIN_DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        register_spatial(app.world_mut()?);
        crate::lifecycle::install_despawn_systems(app)?;
        install_pass(app, |phase| propagate_spatial.in_set(Spatial2dPass(phase)))
    }
}

pub const SPATIAL_3D_PLUGIN_ID: PluginId = PluginId::new("nara.scene.spatial-3d.propagation");

#[derive(Resource)]
struct Spatial3dPassInstalled;

/// Installs the 3D propagation pass in the shared spatial schedule sets.
#[derive(Default)]
pub struct Spatial3dPlugin;

impl Plugin for Spatial3dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(SPATIAL_3D_PLUGIN_ID, PluginCategory::Core);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        if app.world().contains_resource::<Spatial3dPassInstalled>() {
            return Ok(());
        }
        register_spatial_3d(app.world_mut()?);
        crate::lifecycle::install_despawn_systems(app)?;
        #[cfg(feature = "schema")]
        register_large_world_schemas(app)?;
        install_pass(app, |phase| {
            propagate_spatial_3d
                .in_set(Spatial3dPass(phase))
                .after(Spatial2dPass(phase))
        })?;
        app.insert_resource(Spatial3dPassInstalled)?;
        Ok(())
    }

    #[cfg(feature = "schema")]
    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        register_large_world_schemas(app)
    }
}

#[cfg(feature = "schema")]
fn register_large_world_schemas(app: &mut App) -> Result<(), PluginError> {
    use nara_reflect::{RegisterSchema, component_registry};

    if component_registry(app.world()).is_some() {
        app.ensure_schema::<super::FloatingOrigin3d>()
            .and_then(|app| app.ensure_schema::<super::StreamingSource3d>())
            .and_then(|app| app.ensure_schema::<super::StreamingVolume3d>())
            .and_then(|app| app.ensure_schema::<super::WorldPartitionGridSource>())
            .map_err(|error| PluginError::SetupFailed {
                plugin: SPATIAL_3D_PLUGIN_ID,
                message: error.to_string(),
            })?;
    }
    Ok(())
}

fn install_pass(
    app: &mut App,
    propagate: impl Fn(SpatialSet) -> ScheduleConfigs<ScheduleSystem>,
) -> Result<(), PluginError> {
    app.add_systems(
        StartupStage::Scene,
        propagate(SpatialSet::Startup).in_set(SpatialSet::Startup),
    )?
    .configure_sets(
        CoreStage::FixedUpdate,
        SpatialSet::BeforeFixed
            .after(FixedUpdateSet::Prepare)
            .before(FixedUpdateSet::Simulate),
    )?
    .add_systems(
        CoreStage::FixedUpdate,
        (
            propagate(SpatialSet::BeforeFixed).in_set(SpatialSet::BeforeFixed),
            propagate(SpatialSet::AfterFixed)
                .in_set(SpatialSet::AfterFixed)
                .in_set(FixedUpdateSet::Finalize),
        ),
    )?
    .add_systems(
        CoreStage::PostUpdate,
        propagate(SpatialSet::PostUpdate).in_set(SpatialSet::PostUpdate),
    )?;
    Ok(())
}
