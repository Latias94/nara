//! Resource-owned checkpoints and portable simulation state.
mod portable;
pub(crate) mod validation;
pub(crate) use portable::check_limits;
pub use portable::{export_portable, import_portable, simulation_digest};

use crate::{GameplayRuntime, GameplayState, GameplayStatus, check_binding, project_status};
use nara_app::{
    FixedBytes, FixedCapturedResource, FixedCheckpointError, FixedResourceCheckpoint,
    FixedRestorePhase,
};
use nara_ecs::World;
use std::sync::Arc;

pub const PORTABLE_SECTION_ID: &str = "nara.gameplay.state.v1";

/// Native state clone shared by both phases. This includes the entire speculative branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameplayCheckpoint {
    pub state: GameplayState,
}

/// Reject inconsistent live projections before cloning the branch.
pub fn capture_checkpoint(
    state: &GameplayState,
    catalog: &crate::GameplayCatalogAsset,
) -> Result<GameplayCheckpoint, crate::GameplayError> {
    validation::validate(state, catalog)?;
    let mut state = state.clone();
    for actor in state.actors.values_mut() {
        actor.attributes.aggregator = None;
        if let Some(attack) = &mut actor.combat.active_attack {
            attack.active_windows.order = Default::default();
            attack.active_windows.catalog_ranks = Default::default();
        }
    }
    Ok(GameplayCheckpoint { state })
}

impl FixedResourceCheckpoint for GameplayState {
    const KEY: &'static str = PORTABLE_SECTION_ID;
    fn encode(&self, world: &World, out: &mut FixedBytes<'_>) {
        out.encoded_bytes(
            world
                .get_resource::<GameplayRuntime>()
                .and_then(GameplayRuntime::catalog)
                .ok_or(crate::GameplayError::InvalidState)
                .and_then(|catalog| portable::simulation_bytes(self, catalog)),
        );
    }
    fn capture(&self, world: &World) -> Result<FixedCapturedResource, FixedCheckpointError> {
        let fail = |reason| FixedCheckpointError::ResourceCaptureFailed {
            resource: Self::KEY,
            reason,
        };
        let catalog = world
            .get_resource::<GameplayRuntime>()
            .and_then(GameplayRuntime::catalog)
            .ok_or_else(|| fail("missing gameplay catalog"))?;
        let saved = Arc::new(
            capture_checkpoint(self, catalog).map_err(|_| fail("invalid gameplay checkpoint"))?,
        );
        let check = Arc::clone(&saved);
        let mismatch = FixedCheckpointError::ResourceRestoreMismatch {
            resource: Self::KEY,
            reason: "missing or incompatible gameplay state",
        };
        Ok(FixedCapturedResource {
            preflight: Some(Box::new(move |world| {
                let catalog = world
                    .get_resource::<GameplayRuntime>()
                    .and_then(GameplayRuntime::catalog)
                    .ok_or(mismatch)?;
                let live = world.get_resource::<GameplayState>().ok_or(mismatch)?;
                check_binding(&live.binding, catalog).map_err(|_| mismatch)?;
                // Spawn and despawn are reversible. Only require each live key to agree
                // with its own record, never with the roster of a different tick.
                if live.actors.iter().any(|(key, actor)| key != &actor.key) {
                    return Err(mismatch);
                }

                validation::validate(&check.state, catalog).map_err(|_| mismatch)
            })),
            restore: Box::new(move |world, phase| {
                if phase == FixedRestorePhase::Write {
                    let catalog = world
                        .get_resource::<GameplayRuntime>()
                        .and_then(GameplayRuntime::catalog)
                        .ok_or(mismatch)?;
                    if world.get_resource::<GameplayState>().is_some_and(|live| {
                        live == &saved.state
                            && live
                                .actors
                                .values()
                                .all(|actor| crate::attributes::index_matches(actor, catalog))
                    }) {
                        return Ok(());
                    }
                    let mut candidate = saved.state.clone();
                    crate::attributes::restore_indices(&mut candidate, catalog)
                        .map_err(|_| mismatch)?;
                    *world.get_resource_mut::<GameplayState>().ok_or(mismatch)? = candidate;
                }
                if phase == FixedRestorePhase::Finalize
                    && world.component_id::<GameplayStatus>().is_some()
                {
                    let status = project_status(&saved.state);
                    for mut view in world.query::<&mut GameplayStatus>().iter_mut(world) {
                        if *view != status {
                            view.clone_from(&status);
                        }
                    }
                }
                Ok(())
            }),
        })
    }
}
