//! Resource-owned checkpoints and portable simulation state.
mod portable;
pub(crate) mod validation;
pub(crate) use portable::check_limits;
pub use portable::{export_portable, import_portable, simulation_digest};

use crate::{GameplayRuntime, GameplayState, GameplayStatus, project_status};
use nara_app::{
    FixedBytes, FixedCapturedComponents, FixedCheckpoint, FixedCheckpointError, FixedRestorePhase,
    capture_fixed_components_with_related,
};
use nara_ecs::{Component, Entity, World};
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
    Ok(GameplayCheckpoint {
        state: state.clone(),
    })
}

/// This is a registration marker only. All mutable state lives in the shared resource,
/// so no per-entity row or allocation ordinal participates in the digest.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub struct GameplayCheckpointHook;

impl FixedCheckpoint for GameplayCheckpointHook {
    const KEY: &'static str = PORTABLE_SECTION_ID;
    fn fixed(&self) -> bool {
        false
    }
    fn same_fixed_state(&self, saved: &Self) -> bool {
        self == saved
    }
    fn encode(&self, _world: &World, _owner: Entity, _out: &mut FixedBytes<'_>) {}
    fn encode_shared(world: &World, out: &mut FixedBytes<'_>) {
        out.encoded_bytes(
            world
                .get_resource::<GameplayState>()
                .ok_or(crate::GameplayError::InvalidState)
                .and_then(|state| {
                    let catalog = world
                        .get_resource::<GameplayRuntime>()
                        .and_then(GameplayRuntime::catalog)
                        .ok_or(crate::GameplayError::InvalidState)?;
                    export_portable(state, catalog)
                }),
        );
    }
    fn try_capture_components(
        world: &World,
        owners: &[Entity],
    ) -> Result<FixedCapturedComponents, FixedCheckpointError> {
        let fail = |reason| FixedCheckpointError::CaptureFailed {
            component: Self::KEY,
            reason,
        };
        let catalog = world
            .get_resource::<GameplayRuntime>()
            .and_then(GameplayRuntime::catalog)
            .ok_or_else(|| fail("missing gameplay catalog"))?;
        let state = world
            .get_resource::<GameplayState>()
            .ok_or_else(|| fail("missing gameplay state"))?;
        let saved = Arc::new(
            capture_checkpoint(state, catalog).map_err(|_| fail("invalid gameplay checkpoint"))?,
        );
        let check = Arc::clone(&saved);
        let mismatch = FixedCheckpointError::ComponentRestoreMismatch {
            entity: Entity::PLACEHOLDER,
            component: Self::KEY,
        };
        Ok(FixedCapturedComponents {
            preflight: Some(Box::new(move |world| {
                let catalog = world
                    .get_resource::<GameplayRuntime>()
                    .and_then(GameplayRuntime::catalog)
                    .ok_or(mismatch)?;
                let live = world.get_resource::<GameplayState>().ok_or(mismatch)?;
                validation::check_binding(&live.binding, catalog).map_err(|_| mismatch)?;
                // Spawn and despawn are reversible. Only require each live key to agree
                // with its own record, never with the roster of a different tick.
                if live.actors.iter().any(|(key, actor)| key != &actor.key) {
                    return Err(mismatch);
                }

                validation::validate(&check.state, catalog).map_err(|_| mismatch)
            })),
            restore: capture_fixed_components_with_related::<Self>(
                world,
                owners,
                Box::new(move |world, phase, _| {
                    if phase == FixedRestorePhase::Write
                        && world.get_resource::<GameplayState>() != Some(&saved.state)
                    {
                        world
                            .get_resource_mut::<GameplayState>()
                            .ok_or(mismatch)?
                            .clone_from(&saved.state);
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
            ),
        })
    }
}
