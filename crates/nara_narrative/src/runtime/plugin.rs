use crate::quest::QuestEvent;
use nara_app::{
    App, FixedBytes, FixedCapturedComponents, FixedCheckpoint, FixedCheckpointError,
    FixedRestorePhase, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId,
    RollbackCompatibility,
};
use nara_ecs::{Component, Entity, World};
use std::sync::Arc;

use super::{
    NarrativeAssetLibrary, NarrativeCommandEvent, NarrativeConfirmedEffects, NarrativeState,
    loaders::register_loaders_and_sync,
};

/// Stable plugin identifier for [`NarrativePlugin`].
pub const NARRATIVE_PLUGIN_ID: PluginId = PluginId::new("nara.narrative");

const DECLARATION: PluginDeclaration =
    PluginDeclaration::new(NARRATIVE_PLUGIN_ID, PluginCategory::Runtime)
        .with_rollback_compatibility(RollbackCompatibility::Checkpointable);

/// Captures the complete pending branch so rescue can restore a later checkpoint after replay.
/// Only simulation state enters the digest because confirmation timing varies across peers.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
struct NarrativeCheckpointHook;

impl FixedCheckpoint for NarrativeCheckpointHook {
    const KEY: &'static str = "nara.narrative.state.v1";

    fn encode(&self, _world: &World, _owner: Entity, _out: &mut FixedBytes<'_>) {}

    fn same_fixed_state(&self, saved: &Self) -> bool {
        self == saved
    }

    fn try_capture_components(
        world: &World,
        owners: &[Entity],
    ) -> Result<FixedCapturedComponents, FixedCheckpointError> {
        let missing = |reason| FixedCheckpointError::CaptureFailed {
            component: Self::KEY,
            reason,
        };
        let saved = world
            .get_resource::<NarrativeState>()
            .ok_or_else(|| missing("missing narrative state"))?
            .capture_checkpoint();
        let effects = world
            .get_resource::<NarrativeConfirmedEffects>()
            .ok_or_else(|| missing("missing narrative delivery ledger"))?;
        let pending = Arc::clone(&effects.pending);
        let ledger_id = Arc::clone(&effects.ledger_id);
        let mismatch = FixedCheckpointError::ComponentRestoreMismatch {
            entity: Entity::PLACEHOLDER,
            component: Self::KEY,
        };
        Ok(FixedCapturedComponents {
            preflight: Some(Box::new(move |world| {
                world
                    .get_resource::<NarrativeConfirmedEffects>()
                    .filter(|effects| Arc::ptr_eq(&ledger_id, &effects.ledger_id))
                    .map(|_| ())
                    .ok_or(mismatch)
            })),
            restore: nara_app::capture_fixed_components_with_related::<Self>(
                world,
                owners,
                Box::new(move |world, phase, _| {
                    if phase == FixedRestorePhase::Write {
                        if world.get_resource::<NarrativeState>() != Some(&saved) {
                            world.insert_resource(saved.clone());
                        }
                        world
                            .get_resource_mut::<NarrativeConfirmedEffects>()
                            .ok_or(mismatch)?
                            .restore_pending(&pending);
                    }
                    Ok(())
                }),
            ),
        })
    }

    fn encode_shared(world: &World, out: &mut FixedBytes<'_>) {
        out.option(world.get_resource::<NarrativeState>(), |out, state| {
            state.encode_canonical(out);
        });
    }
}

/// Installs checkpointable narrative simulation state, rollback-safe messages, confirmed effect
/// queue, and (when `AssetPlugin` is present) cooked dialogue/quest asset loaders.
#[derive(Clone, Copy, Debug, Default)]
pub struct NarrativePlugin;

impl Plugin for NarrativePlugin {
    fn declaration() -> &'static PluginDeclaration {
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<NarrativeState>()?
            .init_resource::<NarrativeAssetLibrary>()?
            .init_resource::<NarrativeConfirmedEffects>()?
            .add_rollback_message::<NarrativeCommandEvent>()?
            .add_rollback_message::<QuestEvent>()?
            .register_fixed_checkpoint_for_plugin::<NarrativeCheckpointHook>(NARRATIVE_PLUGIN_ID)
            .map_err(|error| PluginError::SetupFailed {
                plugin: NARRATIVE_PLUGIN_ID,
                message: error.to_string(),
            })?;
        register_loaders_and_sync(app)?;
        Ok(())
    }

    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        register_loaders_and_sync(app)?;
        Ok(())
    }
}
