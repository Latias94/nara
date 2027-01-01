use crate::*;
use nara_app::{
    App, CoreStage, FixedBytes, FixedCapturedResource, FixedCheckpoint, FixedCheckpointError,
    FixedDigestError, FixedResourceCheckpoint, FixedRestoreGeneration, FixedRestorePhase,
    FixedSimSet, FixedTime, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId,
    RollbackCompatibility,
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
        app.on_fixed_commit(|world| {
            release_pending(
                world.get_resource::<AiRuntime>(),
                world.resource::<nara_app::RuntimeFaultReporter>(),
            )
        });
        app.add_systems(
            nara_app::FrameCleanup,
            |rt: Option<Res<AiRuntime>>, reporter: Res<nara_app::RuntimeFaultReporter>| {
                release_pending(rt.as_deref(), &reporter)
            },
        )?;
        #[cfg(feature = "cooked")]
        if app.world().contains_resource::<nara_asset::AssetServer>() {
            nara_asset::AssetAppExt::register_asset_loader(app, AiBundleLoader::default())?;
        }
        #[cfg(feature = "debug-draw")]
        app.init_resource::<nara_render_frame::AiOverlaySnapshot>()?;
        app.register_fixed_checkpoint_for_plugin::<AiAgent>(AI_PLUGIN_ID)?;
        app.register_plugin_resource_checkpoint::<AiRuntime>(AI_PLUGIN_ID)?;
        Ok(())
    }
    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        // Run after build-time gates. Repeated probes for the same tick share one permit.
        app.add_fixed_tick_gate(|world| {
            world.get_resource::<AiRuntime>().is_none_or(|rt| {
                let reporter = world.resource::<nara_app::RuntimeFaultReporter>();
                let admission = rt.pool.check_health().and_then(|()| {
                    if rt.fault().is_some() {
                        return Ok(());
                    }
                    rt.admit_step(reporter)
                });
                match admission {
                    Err(AiError::CheckpointPoisoned) => {
                        report_checkpoint_fault(reporter);
                        false
                    }
                    result => result.is_ok(),
                }
            })
        });
        #[cfg(feature = "debug-draw")]
        // The single-plugin entry point also works in a headless App. Nara
        // forbids nesting add_plugin inside a build hook.
        if !app.has_plugin(AI_OVERLAY_PLUGIN_ID) {
            AiOverlayPlugin.build(app)?;
        }
        Ok(())
    }
}
fn report_checkpoint_fault(reporter: &nara_app::RuntimeFaultReporter) {
    reporter.report(nara_app::RuntimeFault::engine(
        nara_app::RuntimeFaultKind::System,
        "nara.ai.checkpoint.poisoned",
    ));
}
fn release_pending(rt: Option<&AiRuntime>, reporter: &nara_app::RuntimeFaultReporter) {
    if let Some(rt) = rt
        && rt.take_fixed().is_err()
    {
        report_checkpoint_fault(reporter);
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
    let digest = rt.published.as_ref().map_or_else(
        || source.summary(None, Some(0)).summary.digest,
        |p| p.snapshot_digest(),
    );
    let _fp = verim::fp_guard::DeterministicFpGuard::enter();
    let result = (|| {
        let reserved = if let Some(permit) = rt.take_fixed()? {
            rt.clear_ready_effects();
            rt.redeem_step(permit)?
        } else {
            // A runtime may have been installed by a pre-step system.
            let agents_max = rt.kernel.config().max_agents;
            rt.reserve_step(agents_max)?
        };
        let generation = gen_id.map_or(0, |g| g.get());
        if generation != rt.generation {
            rt.generation = generation;
            rt.trace.clear();
            *source = Default::default();
        }
        rt.sync_agents(agents.iter().copied())?;
        // Only the ECS bridge owns the despawn race. Direct admission stays strict.
        inputs
            .feedback
            .retain(|(cb, _)| rt.kernel.contains_agent(cb.key.agent));
        rt.step_reserved(
            reserved,
            krisix::tick::Tick(time.tick()),
            &view,
            &mut inputs,
        )
    })();
    match result {
        Ok(snapshot) => *source = snapshot,
        Err(e @ (AiError::SnapshotPoolExhausted | AiError::DeferredCapacity))
            if rt.fault().is_none() =>
        {
            return Err(BevyError::error(e));
        }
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
}
impl FixedResourceCheckpoint for AiRuntime {
    const KEY: &'static str = "nara.ai.runtime.v1";
    fn restored_absence(world: &mut World) {
        invalidate_projections(world);
    }
    fn optional() -> bool {
        true
    }
    fn encode(&self, _: &World, out: &mut FixedBytes<'_>) {
        match self.checkpoint() {
            Ok(lease) => out.bytes(&lease.simulation_digest()),
            Err(e) => out.fail(FixedDigestError::Encoding(Box::new(e))),
        }
    }
    fn capture(&self, _: &World) -> Result<FixedCapturedResource, FixedCheckpointError> {
        let saved = self
            .checkpoint()
            .map_err(|_| FixedCheckpointError::ResourceCaptureFailed {
                resource: Self::KEY,
                reason: "AI runtime faulted or unpublished",
            })?;
        let check = saved.clone();
        let mismatch = FixedCheckpointError::ResourceRestoreMismatch {
            resource: Self::KEY,
            reason: "missing or incompatible AI runtime",
        };
        Ok(FixedCapturedResource {
            preflight: Some(Box::new(move |world| {
                world
                    .get_resource::<Self>()
                    .ok_or(mismatch)?
                    .can_restore(&check)
                    .map_err(|_| mismatch)
            })),
            restore: Box::new(move |world, phase| {
                if phase == FixedRestorePhase::Write {
                    world
                        .get_resource_mut::<Self>()
                        .ok_or(mismatch)?
                        .restore(&saved)
                        .map_err(|_| mismatch)?;
                    invalidate_projections(world);
                }
                Ok(())
            }),
        })
    }
}

pub(crate) fn invalidate_projections(world: &mut World) {
    world.insert_resource(AiObserveSnapshotSource::default());
    world.insert_resource(AiInputs::default());
    world.insert_resource(AiReadView::default());
    #[cfg(feature = "debug-draw")]
    world.insert_resource(nara_render_frame::AiOverlaySnapshot::default());
}
