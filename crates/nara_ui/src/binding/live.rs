use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};

use fret_core::{
    EditMode, EditPhase, OccupantId, PathId, UiAction, layout::Length, value::VectorChannel,
};
use nara_ecs::{
    Entity, Resource, World,
    bevy_ecs::{self, message::Message},
};

use crate::{Ui, UiId};

use super::{
    TransactionId, UiBindingResult, UiCommit, UiCommitError, UiEditTarget, UiValue,
    commit::{row_index, row_value},
    dispatch::{EditControl, publish_edit},
    ecs::BoundEdit,
};

/// Chooses when host edits write through to the bound ECS fields.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UiLivePreviewMode {
    #[default]
    CommitOnly,
    /// Apply the latest preview for each active transaction once per frame before simulation.
    /// Send a `Begin` for long-lived edits so their baseline stays valid while other
    /// gestures settle. Standalone commits use [`TransactionId::allocate`] and can
    /// arrive out of order within the document's recent transaction history.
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
    /// Name captured before the edit target could be unmounted or rebound.
    pub path_name: Option<Arc<str>>,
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
    pub path_name: Option<Arc<str>>,
    pub channel: Option<VectorChannel>,
    pub target: Result<UiEditTarget, UiCommitError>,
    pub occupant: Option<OccupantId>,
    pub stale: bool,
}

impl LiveAction {
    fn address(&self, world: &World) -> Result<(&UiEditTarget, OccupantId), UiCommitError> {
        if self.stale {
            return Err(UiCommitError::MissingSource);
        }
        let target = self.target.as_ref().map_err(Clone::clone)?;
        let occupant = self
            .occupant
            .filter(|&occupant| is_live(world, self.key, occupant, self.generation))
            .ok_or(UiCommitError::MissingSource)?;
        Ok((target, occupant))
    }
}

struct LiveBaseline {
    sequence: u64,
    tx: TransactionId,
    path_name: Option<Arc<str>>,
    binding: BoundEdit,
    entity: Option<Entity>,
    generation: Option<u64>,
    occupant: OccupantId,
    target: UiEditTarget,
    channel: Option<VectorChannel>,
    value: UiValue,
    last_preview: Option<UiValue>,
}

impl LiveBaseline {
    fn verify(&self, world: &World) -> Result<(), UiCommitError> {
        let value = (self.binding.source.read_captured)(world, self.entity, &self.binding.relative)
            .ok_or(UiCommitError::MissingSource)?;
        let current = select_leaf(value, &self.target)?;
        let expected = self.last_preview.as_ref().unwrap_or(&self.value);
        let unchanged = match self.channel {
            Some(channel) => {
                let actual = channel
                    .project(&current)
                    .ok_or(UiCommitError::InvalidVectorChannel)?;
                let expected = channel
                    .project(expected)
                    .ok_or(UiCommitError::InvalidVectorChannel)?;
                ui_values_match(&actual, &expected)
            }
            None => ui_values_match(&current, expected),
        };
        unchanged
            .then_some(())
            .ok_or(UiCommitError::ConflictingLiveEdit)
    }

    fn restore(self, world: &mut World) -> Result<bool, UiCommitError> {
        if self.last_preview.is_none() {
            return Ok(false);
        }
        self.verify(world)?;
        let value = match self.channel {
            Some(channel) => channel
                .project(&self.value)
                .ok_or(UiCommitError::InvalidVectorChannel)?,
            None => self.value,
        };
        self.binding.restore(
            world,
            self.entity,
            &UiCommit {
                target: self.target,
                mode: EditMode::Absolute(value),
                channel: self.channel,
            },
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Retirement {
    BeginRejected,
    Settled,
}

const RECENT_RETIREMENTS: usize = 256;

#[derive(Default)]
struct RetiredTransactions {
    watermark: Option<u64>,
    recent: BTreeMap<u64, HashMap<EditControl, Retirement>>,
}

impl RetiredTransactions {
    fn record(&mut self, key: EditControl, tx: TransactionId, state: Retirement) {
        if self.watermark.is_none_or(|watermark| tx.0 > watermark) {
            let retirement = self
                .recent
                .entry(tx.0)
                .or_default()
                .entry(key)
                .or_insert(state);
            if state == Retirement::Settled {
                *retirement = state;
            }
        }
    }

    fn compact(&mut self) {
        let mut count = self.recent.values().map(HashMap::len).sum::<usize>();
        while count > RECENT_RETIREMENTS {
            let Some((tx, controls)) = self.recent.pop_first() else {
                break;
            };
            self.watermark = Some(tx);
            count -= controls.len();
        }
    }
}

#[derive(Default, Resource)]
pub(super) struct LiveEdits {
    pending: Vec<LiveAction>,
    active: HashMap<EditControl, LiveBaseline>,
    sequence: u64,
    // Each mounted UI keeps a bounded reorder window for terminal edit messages.
    // Older gestures with a live baseline can still complete after the watermark advances.
    retired: HashMap<UiId, RetiredTransactions>,
}

impl LiveEdits {
    pub(super) fn queue(&mut self, action: LiveAction) {
        self.pending.push(action);
    }

    pub(super) fn reject_begin(&mut self, key: EditControl, tx: TransactionId) {
        self.retired
            .entry(key.ui)
            .or_default()
            .record(key, tx, Retirement::BeginRejected);
    }

    fn retirement(&self, key: EditControl, tx: TransactionId) -> Option<Retirement> {
        let retired = self.retired.get(&key.ui)?;
        if retired.watermark.is_some_and(|watermark| tx.0 <= watermark) {
            return self
                .active
                .get(&key)
                .is_none_or(|baseline| baseline.tx != tx)
                .then_some(Retirement::Settled);
        }
        retired.recent.get(&tx.0)?.get(&key).copied()
    }

    fn settle(&mut self, key: EditControl, tx: TransactionId) {
        self.retired
            .entry(key.ui)
            .or_default()
            .record(key, tx, Retirement::Settled);
    }

    fn take_matching(
        &mut self,
        mut predicate: impl FnMut(EditControl, &LiveBaseline) -> bool,
    ) -> Vec<(EditControl, LiveBaseline)> {
        let mut removed: Vec<_> = self
            .active
            .extract_if(|key, edit| predicate(*key, edit))
            .collect();
        // A transaction can cover multiple controls, including multiple channels of a field.
        removed.sort_unstable_by_key(|(key, edit)| (key.ui, edit.tx.0, key.path, edit.sequence));
        removed
    }

    fn cancel(
        &mut self,
        world: &mut World,
        key: EditControl,
        baseline: LiveBaseline,
    ) -> Result<bool, UiCommitError> {
        let tx = baseline.tx;
        let path_name = baseline.path_name.clone();
        let outcome = baseline.restore(world);
        self.settle(key, tx);
        world.write_message(UiTransactionOutcome {
            ui: key.ui,
            path: key.path,
            path_name,
            transaction: tx,
            phase: UiEditPhase::Cancel,
            outcome: outcome.clone(),
        });
        outcome
    }

    fn begin(&mut self, world: &mut World, action: &LiveAction) -> Result<(), UiCommitError> {
        let key = action.key;
        let tx = action.tx;
        let (target, occupant) = action.address(world)?;
        if let Some(previous) = self.active.get(&key) {
            if previous.tx == tx {
                return Ok(());
            }
            if previous.tx.0 > tx.0 {
                return Err(UiCommitError::ConflictingLiveEdit);
            }
            let previous = self.active.remove(&key).expect("active transaction");
            if let Err(error) = self.cancel(world, key, previous)
                && error != UiCommitError::ConflictingLiveEdit
            {
                return Err(error);
            }
        }
        if self
            .active
            .values()
            .any(|other| other.conflicts(action, target))
        {
            return Err(UiCommitError::ConflictingLiveEdit);
        }
        let value = read_leaf(world, action, target)?;
        self.sequence += 1;
        self.active.insert(
            key,
            LiveBaseline {
                sequence: self.sequence,
                tx,
                path_name: action.path_name.clone(),
                binding: action.binding.clone(),
                entity: action.entity,
                generation: action.generation,
                occupant,
                target: target.clone(),
                channel: action.channel,
                value,
                last_preview: None,
            },
        );
        Ok(())
    }

    fn apply(&mut self, world: &mut World, action: &LiveAction) -> Result<bool, UiCommitError> {
        if self.retirement(action.key, action.tx).is_some() {
            return Err(UiCommitError::MissingSource);
        }
        if action.phase == EditPhase::Cancel {
            return self
                .take_baseline(action)
                .ok_or(UiCommitError::MissingEditBaseline)?
                .restore(world);
        }
        let (target, occupant) = action.address(world)?;
        if let Some(baseline) = self.active.get(&action.key) {
            if baseline.tx != action.tx
                || baseline.target != *target
                || baseline.entity != action.entity
                || baseline.generation != action.generation
                || baseline.occupant != occupant
            {
                return Err(UiCommitError::MissingSource);
            }
            baseline.verify(world)?;
        } else if action.phase != EditPhase::Commit {
            return Err(UiCommitError::MissingEditBaseline);
        } else if self
            .active
            .values()
            .any(|other| other.conflicts(action, target))
        {
            return Err(UiCommitError::ConflictingLiveEdit);
        }

        let UiAction::SetPath { mode, .. } = &action.action else {
            unreachable!()
        };
        let commit = UiCommit {
            target: target.clone(),
            mode: mode.clone(),
            channel: action.channel,
        };
        let baseline = self.active.get_mut(&action.key);
        let result = action.binding.apply(
            world,
            action.entity,
            &commit,
            baseline.as_deref().map(|edit| &edit.value),
        );
        if action.phase == EditPhase::Live
            && let Some(baseline) = baseline
            && matches!(result, Ok(true))
        {
            // Read back the canonical field after conversion or clamping, not the input event.
            baseline.last_preview = Some(read_leaf(world, action, target)?);
        }
        result
    }

    fn take_baseline(&mut self, action: &LiveAction) -> Option<LiveBaseline> {
        if self.active.get(&action.key)?.tx != action.tx {
            return None;
        }
        self.active.remove(&action.key)
    }
}

fn is_live(world: &World, key: EditControl, occupant: OccupantId, generation: Option<u64>) -> bool {
    world.get_non_send::<Ui>().is_some_and(|host| {
        generation.is_none_or(|generation| host.binding_generation(key.ui) == generation)
            && host.document(key.ui).is_some_and(|document| {
                document.tree().surface_origin(key.surface.root()) == key.surface
                    && document.tree().occupant_id(key.source) == Some(occupant)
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
    select_leaf(value, target)
}

fn select_leaf(value: UiValue, target: &UiEditTarget) -> Result<UiValue, UiCommitError> {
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

fn f32_match(a: f32, b: f32) -> bool {
    a == b || (a.is_nan() && b.is_nan())
}

fn f64_match(a: f64, b: f64) -> bool {
    a == b || (a.is_nan() && b.is_nan())
}

fn length_match(a: &Length, b: &Length) -> bool {
    match (a, b) {
        (Length::Px(a), Length::Px(b))
        | (Length::Percent(a), Length::Percent(b))
        | (Length::Vw(a), Length::Vw(b))
        | (Length::Vh(a), Length::Vh(b))
        | (Length::Vmin(a), Length::Vmin(b))
        | (Length::Vmax(a), Length::Vmax(b))
        | (Length::Rem(a), Length::Rem(b)) => f32_match(*a, *b),
        (Length::SafeInset(edge_a, a), Length::SafeInset(edge_b, b)) => {
            edge_a == edge_b && f32_match(*a, *b)
        }
        _ => a == b,
    }
}

fn ui_values_match(a: &UiValue, b: &UiValue) -> bool {
    match (a, b) {
        (UiValue::F64(a), UiValue::F64(b)) => f64_match(*a, *b),
        (UiValue::Vec2(a), UiValue::Vec2(b)) => a.iter().zip(b).all(|(a, b)| f32_match(*a, *b)),
        (UiValue::Vec3(a), UiValue::Vec3(b)) => a.iter().zip(b).all(|(a, b)| f32_match(*a, *b)),
        (UiValue::Vec4(a), UiValue::Vec4(b)) => a.iter().zip(b).all(|(a, b)| f32_match(*a, *b)),
        (UiValue::Color(a), UiValue::Color(b)) => {
            f32_match(a.r, b.r) && f32_match(a.g, b.g) && f32_match(a.b, b.b) && f32_match(a.a, b.a)
        }
        (UiValue::Length(a), UiValue::Length(b)) => length_match(a, b),
        (UiValue::List(a), UiValue::List(b)) => {
            a.len() == b.len() && a.iter().zip(b.iter()).all(|(a, b)| ui_values_match(a, b))
        }
        (UiValue::Object(a), UiValue::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(k, v)| b.get(k).is_some_and(|other| ui_values_match(v, other)))
        }
        _ => a == b,
    }
}

/// Restores all active live previews and clears edits queued for application.
///
/// Returns the first rollback error after attempting every baseline. Each attempted
/// rollback also publishes a [`UiTransactionOutcome`]. `UiPlugin` calls this before
/// runtime close participants take their final snapshots.
pub fn cancel_all_live_edits(world: &mut World) -> Result<(), UiCommitError> {
    world
        .try_resource_scope(|world, mut edits: nara_ecs::Mut<LiveEdits>| {
            let mut result = Ok(());
            for (key, baseline) in edits.take_matching(|_, _| true) {
                result = result.and(edits.cancel(world, key, baseline).map(|_| ()));
            }
            for action in std::mem::take(&mut edits.pending) {
                edits.settle(action.key, action.tx);
            }
            edits
                .retired
                .values_mut()
                .for_each(RetiredTransactions::compact);
            result
        })
        .unwrap_or(Ok(()))
}

pub(super) fn flush_live_edits(world: &mut World) {
    world.try_resource_scope(|world, mut edits: nara_ecs::Mut<LiveEdits>| {
        let edits = &mut *edits;
        if let Some(host) = world.get_non_send::<Ui>() {
            edits
                .retired
                .retain(|&ui, _| host.surface_mode(ui).is_some());
        }
        for (key, baseline) in edits.take_matching(|key, baseline| {
            !is_live(world, key, baseline.occupant, baseline.generation)
        }) {
            let _ = edits.cancel(world, key, baseline);
        }
        if !edits.pending.is_empty() {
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
                let retirement = edits.retirement(action.key, action.tx);
                let settled = retirement == Some(Retirement::Settled);
                let phase = match action.phase {
                    EditPhase::Begin => {
                        if retirement.is_none() && edits.begin(world, &action).is_err() {
                            if let Some(baseline) = edits.take_baseline(&action) {
                                let _ = edits.cancel(world, action.key, baseline);
                            } else {
                                edits.reject_begin(action.key, action.tx);
                            }
                        }
                        continue;
                    }
                    EditPhase::Live | EditPhase::Cancel if settled => continue,
                    EditPhase::Live => UiEditPhase::Preview,
                    EditPhase::Commit => UiEditPhase::Commit,
                    EditPhase::Cancel => UiEditPhase::Cancel,
                };
                let mut outcome = edits.apply(world, &action);
                let ui = action.key.ui;
                let path = action.key.path;
                let is_commit = phase == UiEditPhase::Commit;
                if is_commit
                    && let Some(baseline) = edits.take_baseline(&action)
                    && outcome.is_err()
                    && let Err(error) = baseline.restore(world)
                {
                    outcome = Err(error);
                }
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
                if !settled {
                    if phase != UiEditPhase::Preview {
                        edits.settle(action.key, action.tx);
                    }
                    world.write_message(UiTransactionOutcome {
                        ui,
                        path,
                        path_name: action.path_name,
                        transaction: action.tx,
                        phase,
                        outcome: outcome.clone(),
                    });
                }
                if is_commit {
                    world.write_message(UiBindingResult { ui, path, outcome });
                }
            }
        }
        edits
            .retired
            .values_mut()
            .for_each(RetiredTransactions::compact);
    });
}

#[cfg(all(test, any(feature = "fret-source", feature = "fret-authoring")))]
impl LiveEdits {
    pub(super) fn retired_entry_count(&self, ui: UiId) -> usize {
        self.retired
            .get(&ui)
            .map_or(0, |table| table.recent.values().map(HashMap::len).sum())
    }
}
