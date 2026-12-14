use std::collections::{HashMap, HashSet, VecDeque};

use fret_core::{EditMode, EditPhase, NodeId, OccupantId, PathId, UiAction, value::VectorChannel};
use nara_ecs::{
    Entity, Resource, World,
    bevy_ecs::{self, message::Message},
};

use crate::{Ui, UiId};

use super::{
    TransactionId, UiBindingResult, UiCommit, UiCommitError, UiEditTarget, UiValue,
    commit::{row_index, row_value},
    dispatch::{EditControl, publish_edit, retire_edit},
    ecs::BoundEdit,
};

/// Chooses when host edits write through to the bound ECS fields.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UiLivePreviewMode {
    #[default]
    CommitOnly,
    /// Apply the latest preview for each active transaction once per frame before simulation.
    Live,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiEditPhase {
    Preview,
    Commit,
    Cancel,
}

/// Result of a coalesced preview, commit, or rollback on a live binding.
#[derive(Debug, Message)]
pub struct UiTransactionOutcome {
    pub ui: UiId,
    pub path: PathId,
    pub transaction: TransactionId,
    pub phase: UiEditPhase,
    pub outcome: Result<bool, UiCommitError>,
}

pub(super) struct LiveAction {
    pub key: EditControl,
    pub tx: TransactionId,
    pub phase: EditPhase,
    pub action: UiAction,
    pub binding: BoundEdit,
    pub entity: Option<Entity>,
    pub generation: Option<u64>,
    pub root_path: PathId,
    pub base: PathId,
    pub channel: Option<VectorChannel>,
    pub target: Result<UiEditTarget, UiCommitError>,
    pub occupant: Option<OccupantId>,
    pub stale: bool,
}

struct LiveBaseline {
    tx: TransactionId,
    binding: BoundEdit,
    entity: Option<Entity>,
    generation: Option<u64>,
    occupant: OccupantId,
    target: UiEditTarget,
    channel: Option<VectorChannel>,
    value: UiValue,
    changed: bool,
}

impl LiveBaseline {
    fn restore(self, world: &mut World) -> Result<bool, UiCommitError> {
        if !self.changed {
            return Ok(false);
        }
        let value = match self.channel {
            Some(channel) => channel
                .project(&self.value)
                .ok_or(UiCommitError::InvalidVectorChannel)?,
            None => self.value,
        };
        (self.binding.source.edit)(
            world,
            self.entity,
            &self.binding.relative,
            &UiCommit {
                target: self.target,
                mode: EditMode::Absolute(value),
                channel: self.channel,
            },
            None,
        )
    }

    fn conflicts(&self, action: &LiveAction, target: &UiEditTarget) -> bool {
        if self.binding.source.type_id != action.binding.source.type_id
            || self.entity != action.entity
            || self.binding.relative != action.binding.relative
        {
            return false;
        }
        match (&self.target, target) {
            (UiEditTarget::Row { hops: a, .. }, UiEditTarget::Row { hops: b, .. }) => {
                if a != b {
                    return a.starts_with(b) || b.starts_with(a);
                }
            }
            (UiEditTarget::Field(_), UiEditTarget::Field(_)) => {}
            _ => return true,
        }
        self.channel.is_none() || action.channel.is_none() || self.channel == action.channel
    }
}

#[derive(Default, Resource)]
pub(super) struct LiveEdits {
    pending: Vec<LiveAction>,
    active: HashMap<EditControl, LiveBaseline>,
    retired: VecDeque<(EditControl, TransactionId)>,
}

impl LiveEdits {
    pub(super) fn queue(&mut self, action: LiveAction) {
        self.pending.push(action);
    }

    fn apply(&mut self, world: &mut World, action: &LiveAction) -> Result<bool, UiCommitError> {
        let key = action.key;
        let tx = action.tx;
        if self.retired.contains(&(key, tx)) || action.stale {
            return Err(UiCommitError::MissingSource);
        }
        let target = action.target.as_ref().map_err(Clone::clone)?;
        let occupant = action
            .occupant
            .filter(|occupant| is_live(world, key.ui, key.source, *occupant, action.generation))
            .ok_or(UiCommitError::MissingSource)?;

        if action.phase == EditPhase::Begin {
            if let Some(previous) = self.active.get(&key) {
                if previous.tx.0 >= tx.0 {
                    return Ok(false);
                }
                let previous = self.active.remove(&key).expect("active transaction");
                retire_edit(&mut self.retired, key, previous.tx);
                previous.restore(world)?;
            }
            if self
                .active
                .values()
                .any(|other| other.conflicts(action, target))
            {
                retire_edit(&mut self.retired, key, tx);
                return Err(UiCommitError::ConflictingLiveEdit);
            }
            let value = read_leaf(world, action, target)?;
            self.active.insert(
                key,
                LiveBaseline {
                    tx,
                    binding: action.binding.clone(),
                    entity: action.entity,
                    generation: action.generation,
                    occupant,
                    target: target.clone(),
                    channel: action.channel,
                    value,
                    changed: false,
                },
            );
            return Ok(false);
        }

        if let Some(baseline) = self.active.get(&key) {
            if baseline.tx != tx
                || baseline.target != *target
                || baseline.entity != action.entity
                || baseline.generation != action.generation
                || baseline.occupant != occupant
            {
                return Err(UiCommitError::MissingSource);
            }
        } else if action.phase != EditPhase::Commit {
            return Err(UiCommitError::MissingEditBaseline);
        } else if self
            .active
            .values()
            .any(|other| other.conflicts(action, target))
        {
            return Err(UiCommitError::ConflictingLiveEdit);
        }

        if action.phase == EditPhase::Cancel {
            retire_edit(&mut self.retired, key, tx);
            return self
                .active
                .remove(&key)
                .expect("matching transaction")
                .restore(world);
        }
        let UiAction::SetPath { mode, .. } = &action.action else {
            unreachable!()
        };
        let commit = UiCommit {
            target: target.clone(),
            mode: mode.clone(),
            channel: action.channel,
        };
        let baseline = self.active.get_mut(&key);
        let result = (action.binding.source.edit)(
            world,
            action.entity,
            &action.binding.relative,
            &commit,
            baseline.as_deref().map(|edit| &edit.value),
        );
        if action.phase == EditPhase::Commit {
            retire_edit(&mut self.retired, key, tx);
            if let Some(previous) = self.active.remove(&key)
                && result.is_err()
            {
                previous.restore(world)?;
            }
        } else if let Some(baseline) = baseline {
            baseline.changed |= matches!(result, Ok(true));
        }
        result
    }
}

fn is_live(
    world: &World,
    ui: UiId,
    source: NodeId,
    occupant: OccupantId,
    generation: Option<u64>,
) -> bool {
    world.get_non_send::<Ui>().is_some_and(|host| {
        generation.is_none_or(|generation| host.binding_generation(ui) == generation)
            && host.document(ui).is_some_and(|document| {
                document.tree().occupant_id(source) == Some(occupant)
                    && occupant.is_live_in(document.tree())
            })
    })
}

fn read_leaf(
    world: &World,
    action: &LiveAction,
    target: &UiEditTarget,
) -> Result<UiValue, UiCommitError> {
    let value = (action.binding.source.read)(world, action.entity, &action.binding.relative)
        .ok_or(UiCommitError::MissingSource)?;
    let mut leaf = &value;
    if let UiEditTarget::Row { hops, .. } = target {
        for hop in hops {
            let rows = leaf.as_list().ok_or(UiCommitError::ExpectedList)?;
            leaf = row_value(&rows[row_index(rows, hop)?], &hop.field)
                .ok_or(UiCommitError::InvalidRowField)?;
        }
    }
    Ok(leaf.clone())
}

pub(super) fn flush_live_edits(world: &mut World) {
    world.try_resource_scope(|world, mut edits: nara_ecs::Mut<LiveEdits>| {
        let edits = &mut *edits;
        for (key, baseline) in edits
            .active
            .extract_if(|key, baseline| {
                !is_live(
                    world,
                    key.ui,
                    key.source,
                    baseline.occupant,
                    baseline.generation,
                )
            })
            .collect::<Vec<_>>()
        {
            retire_edit(&mut edits.retired, key, baseline.tx);
            let tx = baseline.tx;
            let outcome = baseline.restore(world);
            world.write_message(UiTransactionOutcome {
                ui: key.ui,
                path: key.path,
                transaction: tx,
                phase: UiEditPhase::Cancel,
                outcome,
            });
        }
        let pending = std::mem::take(&mut edits.pending);
        let mut seen = HashSet::new();
        let mut keep = vec![true; pending.len()];
        for (index, action) in pending.iter().enumerate().rev() {
            let key = (action.key, action.tx);
            match action.phase {
                EditPhase::Begin => {
                    seen.remove(&key);
                }
                EditPhase::Live => keep[index] = seen.insert(key),
                EditPhase::Commit | EditPhase::Cancel => {
                    seen.insert(key);
                }
            }
        }
        for (action, _) in pending.into_iter().zip(keep).filter(|(_, keep)| *keep) {
            let outcome = edits.apply(world, &action);
            let phase = match action.phase {
                EditPhase::Begin => continue,
                EditPhase::Live => UiEditPhase::Preview,
                EditPhase::Commit => UiEditPhase::Commit,
                EditPhase::Cancel => UiEditPhase::Cancel,
            };
            let ui = action.key.ui;
            let path = action.key.path;
            let is_commit = phase == UiEditPhase::Commit;
            let readback = world.get_non_send::<Ui>().map(|host| {
                let entity = action.binding.source.target.entity(host, ui);
                (action.binding.source.read)(world, entity, &action.binding.relative)
            });
            publish_edit(
                world,
                ui,
                (action.root_path, action.base, path, action.channel),
                readback,
                is_commit.then_some((&action.action, &outcome)),
            );
            world.write_message(UiTransactionOutcome {
                ui,
                path,
                transaction: action.tx,
                phase,
                outcome: outcome.clone(),
            });
            if is_commit {
                world.write_message(UiBindingResult { ui, path, outcome });
            }
        }
    });
}
