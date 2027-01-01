use super::{NaraEffect, NetError};
use crate::participant::EXIT;
use nara_app::{AppExit, AppFrameOutcome};
use nara_ecs::Resource;
use reelback_core::{EntityKey, StepContext};
use std::collections::BTreeMap;
/// Step-local scratch. Only successful effectful steps write into Reelback's journal.
#[derive(Resource, Default)]
pub struct StagedEffects {
    entries: BTreeMap<EntityKey, Vec<(&'static str, Vec<u8>)>>,
    failed: bool,
}
impl StagedEffects {
    pub fn emit(
        &mut self,
        key: EntityKey,
        source: &'static str,
        payload: Vec<u8>,
    ) -> Result<(), NetError> {
        let batch = self.entries.entry(key).or_default();
        if crate::participant::is_reserved_effect_source(source)
            || source.is_empty()
            || u16::try_from(batch.len()).is_err()
        {
            self.failed = true;
            return Err(NetError::InvalidConfig(
                "invalid effect source or ordinal overflow",
            ));
        }
        batch.push((source, payload));
        Ok(())
    }
}
impl NaraEffect {
    fn exit(outcome: AppFrameOutcome) -> Result<Self, NetError> {
        let s = outcome.status;
        let payload = postcard::to_stdvec(&(
            outcome.exit == Some(AppExit::Requested),
            s.frame,
            s.real_delta,
            s.virtual_delta,
            s.real_delta_clamped,
            s.simulation_paused,
            s.fixed_steps,
            s.fixed_steps_capped,
            s.fixed_tick,
            s.fixed_elapsed,
            s.fixed_remainder,
            s.fixed_debt,
            s.fixed_discarded,
        ))?;
        Ok(Self {
            source: EXIT,
            settled_nara_tick: s.fixed_tick,
            ordinal: 0,
            payload,
        })
    }
    pub fn exit_outcome(&self) -> Option<AppFrameOutcome> {
        if self.source != EXIT {
            return None;
        }
        let mut out = AppFrameOutcome::default();
        let s = &mut out.status;
        let requested: bool;
        (
            requested,
            s.frame,
            s.real_delta,
            s.virtual_delta,
            s.real_delta_clamped,
            s.simulation_paused,
            s.fixed_steps,
            s.fixed_steps_capped,
            s.fixed_tick,
            s.fixed_elapsed,
            s.fixed_remainder,
            s.fixed_debt,
            s.fixed_discarded,
        ) = postcard::from_bytes(&self.payload).ok()?;
        out.exit = Some(if requested {
            AppExit::Requested
        } else {
            AppExit::Success
        });
        Some(out)
    }
}

impl StagedEffects {
    pub(super) fn publish(
        self,
        tick: u64,
        outcome: AppFrameOutcome,
        context: Option<&mut StepContext<'_, NaraEffect>>,
    ) -> Result<(), NetError> {
        if self.failed {
            return Err(NetError::InvalidConfig("invalid staged effect"));
        }
        if let Some(context) = context {
            let mut order = 0u32;
            let exit_key = EntityKey::try_from_raw(u64::MAX, u32::MAX).expect("nonzero key");
            for (key, entries) in self.entries {
                if key == exit_key {
                    return Err(NetError::InvalidConfig("reserved effect key"));
                }
                for (ordinal, (source, payload)) in entries.into_iter().enumerate() {
                    context.emit(
                        key,
                        u16::try_from(ordinal)
                            .map_err(|_| NetError::InvalidConfig("effect ordinal overflow"))?,
                        NaraEffect {
                            source,
                            payload,
                            settled_nara_tick: tick,
                            ordinal: order,
                        },
                    );
                    order = order
                        .checked_add(1)
                        .ok_or(NetError::InvalidConfig("effect order overflow"))?;
                }
            }
            if outcome.exit.is_some() {
                context.emit(exit_key, 0, NaraEffect::exit(outcome)?)
            }
        }
        Ok(())
    }
}
