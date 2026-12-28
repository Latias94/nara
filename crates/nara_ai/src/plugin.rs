use crate::*;
use nara_app::{
    App, CoreStage, FixedBytes, FixedCheckpoint, FixedCheckpointError, FixedComponentRestore,
    FixedDigestError, FixedRestoreGeneration, FixedRestorePhase, FixedSimSet, FixedTime, Plugin,
    PluginCategory, PluginDeclaration, PluginError, PluginId, RollbackCompatibility,
};
use nara_ecs::{BevyError, Entity, IntoScheduleConfigs, Query, Res, ResMut, SystemSet, World};

/// Install the runtime and expose the optional presentation plugin separately
/// to the App rollback audit.
#[derive(Default, Clone, Copy, Debug)]
pub struct AiPlugins;
impl nara_app::PluginGroup for AiPlugins {
    fn build(self) -> nara_app::PluginGroupBuilder {
        let group = nara_app::PluginGroupBuilder::new().add(AiPlugin);
        #[cfg(feature = "debug-draw")]
        let group = group.add(AiOverlayPlugin);
        group
    }
}
#[cfg(feature = "debug-draw")]
pub const AI_OVERLAY_PLUGIN_ID: PluginId = PluginId::new("nara.ai.overlay");
#[cfg(feature = "debug-draw")]
#[derive(Default, Clone, Copy, Debug)]
pub struct AiOverlayPlugin;
#[cfg(feature = "debug-draw")]
impl Plugin for AiOverlayPlugin {
    fn declaration() -> &'static PluginDeclaration {
        static DECL: PluginDeclaration =
            PluginDeclaration::new(AI_OVERLAY_PLUGIN_ID, PluginCategory::Render)
                .requires_plugins(&[AI_PLUGIN_ID])
                .with_rollback_compatibility(RollbackCompatibility::PresentationOnly);
        &DECL
    }
    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        overlay::install(app)
    }
}

pub const AI_PLUGIN_ID: PluginId = PluginId::new("nara.ai");
#[derive(SystemSet, Debug, Clone, Copy, Hash, PartialEq, Eq)]
pub struct AiSet;
#[derive(Clone, Copy, Debug, Default)]
pub struct AiPlugin;
impl Plugin for AiPlugin {
    fn declaration() -> &'static PluginDeclaration {
        static DECL: PluginDeclaration =
            PluginDeclaration::new(AI_PLUGIN_ID, PluginCategory::Runtime)
                .with_rollback_compatibility(RollbackCompatibility::Checkpointable);
        &DECL
    }
    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<AiObserveSnapshotSource>()?
            .init_resource::<AiReadView>()?
            .init_resource::<AiInputs>()?
            .configure_sets(
                CoreStage::FixedUpdate,
                AiSet
                    .after(FixedSimSet::NavPlan)
                    .before(FixedSimSet::GameplayIntent),
            )?
            .add_systems(CoreStage::FixedUpdate, fixed.in_set(AiSet))?;
        #[cfg(feature = "cooked")]
        if app.world().contains_resource::<nara_asset::AssetServer>() {
            nara_asset::AssetAppExt::register_asset_loader(app, AiBundleLoader::default())?;
        }
        #[cfg(feature = "debug-draw")]
        app.init_resource::<nara_render_frame::AiOverlaySnapshot>()?;
        app.register_fixed_checkpoint_for_plugin::<AiAgent>(AI_PLUGIN_ID)?;
        Ok(())
    }
    #[cfg(feature = "debug-draw")]
    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        // The single-plugin entry point also works in a headless App. Nara
        // forbids nesting add_plugin inside a build hook.
        if !app.has_plugin(AI_OVERLAY_PLUGIN_ID) {
            AiOverlayPlugin.build(app)?;
        }
        Ok(())
    }
}
fn fixed(
    (time, gen_id): (Res<FixedTime>, Option<Res<FixedRestoreGeneration>>),
    agents: Query<&AiAgent>,
    runtime: Option<ResMut<AiRuntime>>,
    view: Res<AiReadView>,
    mut inputs: ResMut<AiInputs>,
    mut source: ResMut<AiObserveSnapshotSource>,
    #[cfg(feature = "debug-draw")] overlay: Option<ResMut<nara_render_frame::AiOverlaySnapshot>>,
) -> Result<(), BevyError> {
    let Some(mut rt) = runtime else {
        *source = AiObserveSnapshotSource::default();
        #[cfg(feature = "debug-draw")]
        if let Some(mut overlay) = overlay {
            *overlay = Default::default();
        }
        return Ok(());
    };
    let generation = gen_id.map_or(0, |g| g.get());
    if generation != rt.generation {
        rt.generation = generation;
        rt.trace.clear();
        *source = Default::default();
    }
    let digest = rt.published.as_ref().map_or_else(
        || source.summary(None, Some(0)).summary.digest,
        |p| p.digest(),
    );
    let _fp = verim::fp_guard::DeterministicFpGuard::enter();
    let result = (|| {
        if let Some(e) = rt.fault() {
            return Err(e.clone());
        }
        rt.reserve_snapshot()?;
        rt.sync_agents(agents.iter().copied())?;
        // Only the ECS bridge owns the despawn race. Direct admission stays strict.
        inputs
            .feedback
            .retain(|(cb, _)| rt.kernel.contains_agent(cb.key.agent));
        rt.step(krisix::tick::Tick(time.tick()), &*view, &mut inputs)
    })();
    match result {
        Ok(snapshot) => *source = snapshot,
        Err(e) => {
            rt.clear_ready_effects();
            *source = AiObserveSnapshotSource::faulted(time.tick(), digest)
                .with_ledger_pressure(rt.ledger_pressure_events());
            #[cfg(feature = "debug-draw")]
            {
                rt.overlay = Default::default();
                if let Some(mut overlay) = overlay {
                    *overlay = Default::default();
                }
            }
            rt.fault = Some(e.clone());
            // Bevy defaults From<Error> to Panic. GuardedSystem records Error severity.
            return Err(BevyError::error(e));
        }
    }
    Ok(())
}
impl FixedCheckpoint for AiAgent {
    const KEY: &'static str = "nara.ai.agent.v1";
    fn encode(&self, _: &World, _: Entity, out: &mut FixedBytes<'_>) {
        out.u64(self.id.0);
        out.u64(self.phase.0.into());
        out.option(self.sleeping, |o, b| o.flag(b));
        out.option(self.cadence, |o, n| o.u64(n.into()));
    }
    fn same_fixed_state(&self, other: &Self) -> bool {
        self == other
    }
    fn encode_shared(world: &World, out: &mut FixedBytes<'_>) {
        let rt = world.get_resource::<AiRuntime>();
        out.flag(rt.is_some());
        if let Some(rt) = rt {
            match rt.checkpoint() {
                Ok(lease) => out.bytes(&lease.simulation_digest()),
                Err(e) => out.fail(FixedDigestError::Encoding(Box::new(e))),
            }
        }
    }
    fn capture_related_restore(world: &World, _: &[Entity]) -> FixedComponentRestore {
        // This infallible trait hook has no error channel. App uses try_capture_components.
        match capture_runtime(world) {
            Ok(saved) => restore_runtime(saved),
            Err(_) => Box::new(|_, _, _| Err(mismatch())),
        }
    }
    fn try_capture_components(
        world: &World,
        owners: &[Entity],
    ) -> Result<nara_app::FixedCapturedComponents, FixedCheckpointError> {
        let saved = capture_runtime(world)?;
        let related = restore_runtime(saved.clone());
        Ok(nara_app::FixedCapturedComponents {
            preflight: Some(Box::new(move |world| {
                match (&saved, world.get_resource::<AiRuntime>()) {
                    (Some(lease), Some(rt)) => rt.can_restore(lease).map_err(|_| mismatch()),
                    (None, None) => Ok(()),
                    _ => Err(mismatch()),
                }
            })),
            restore: nara_app::capture_fixed_components_with_related::<Self>(
                world, owners, related,
            ),
        })
    }
}

type SavedRuntime = Option<std::sync::Arc<AiSnapshotLease>>;
fn mismatch() -> FixedCheckpointError {
    FixedCheckpointError::ComponentRestoreMismatch {
        entity: Entity::PLACEHOLDER,
        component: AiAgent::KEY,
    }
}
fn capture_runtime(world: &World) -> Result<SavedRuntime, FixedCheckpointError> {
    world
        .get_resource::<AiRuntime>()
        .map(|rt| {
            if rt.fault().is_some() {
                return Err(FixedCheckpointError::CaptureFailed {
                    component: AiAgent::KEY,
                    reason: "AI runtime faulted",
                });
            }
            rt.checkpoint()
                .map_err(|_| FixedCheckpointError::CaptureFailed {
                    component: AiAgent::KEY,
                    reason: "AI runtime has no published checkpoint",
                })
        })
        .transpose()
}
fn restore_runtime(saved: SavedRuntime) -> FixedComponentRestore {
    Box::new(move |world, phase, _| {
        if phase != FixedRestorePhase::Write {
            return Ok(());
        }
        match (&saved, world.get_resource_mut::<AiRuntime>()) {
            (Some(lease), Some(mut rt)) => rt.restore(lease).map_err(|_| mismatch())?,
            (None, None) => {}
            _ => return Err(mismatch()),
        }
        invalidate_projections(world);
        Ok(())
    })
}

pub(crate) fn invalidate_projections(world: &mut World) {
    world.insert_resource(AiObserveSnapshotSource::default());
    world.insert_resource(AiInputs::default());
    world.insert_resource(AiReadView::default());
    #[cfg(feature = "debug-draw")]
    world.insert_resource(nara_render_frame::AiOverlaySnapshot::default());
}
