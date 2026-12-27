use crate::*;
use nara_app::{
    App, CoreStage, FixedBytes, FixedCheckpoint, FixedCheckpointError, FixedComponentRestore,
    FixedDigestError, FixedRestoreGeneration, FixedRestorePhase, FixedSimSet, FixedTime, Plugin,
    PluginCategory, PluginDeclaration, PluginError, PluginId, RollbackCompatibility,
};
use nara_ecs::{Entity, IntoScheduleConfigs, Query, Res, ResMut, SystemSet, World};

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
    time: Res<FixedTime>,
    gen_id: Option<Res<FixedRestoreGeneration>>,
    agents: Query<&AiAgent>,
    runtime: Option<ResMut<AiRuntime>>,
    view: Res<AiReadView>,
    mut inputs: ResMut<AiInputs>,
    mut source: ResMut<AiObserveSnapshotSource>,
) {
    let Some(mut rt) = runtime else { return };
    let generation = gen_id.map_or(0, |g| g.get());
    if generation != rt.generation {
        rt.generation = generation;
        rt.trace.clear();
        *source = Default::default();
    }
    if rt.fault.is_some() {
        return;
    }
    let _fp = verim::fp_guard::DeterministicFpGuard::enter();
    match rt
        .reserve_snapshot()
        .and_then(|_| rt.sync_agents(agents.iter().copied()))
        .and_then(|_| rt.step(krisix::tick::Tick(time.tick()), &*view, &mut inputs))
    {
        Ok(snapshot) => *source = snapshot,
        Err(e) => rt.fault = Some(e),
    }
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
                Ok(lease) => out.bytes(&lease.digest),
                Err(e) => out.fail(FixedDigestError::Encoding(Box::new(e))),
            }
        }
    }
    fn capture_related_restore(world: &World, _: &[Entity]) -> FixedComponentRestore {
        let saved = world.get_resource::<AiRuntime>().map(AiRuntime::checkpoint);
        Box::new(move |world, phase, _| {
            if phase != FixedRestorePhase::Write {
                return Ok(());
            }
            let mismatch = FixedCheckpointError::ComponentRestoreMismatch {
                entity: Entity::PLACEHOLDER,
                component: Self::KEY,
            };
            match (&saved, world.get_resource_mut::<AiRuntime>()) {
                (Some(Ok(lease)), Some(mut rt)) => rt.restore(lease).map_err(|_| mismatch)?,
                (None, None) => {}
                _ => return Err(mismatch),
            }
            invalidate_projections(world);
            Ok(())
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
