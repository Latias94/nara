use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
};

use fret_base::{WriteOutcome, WriteRejection};
use fret_core::{
    EditMode, EditPhase, EditSession, NodeId, OccupantId, PathId, SeatId, SurfaceOrigin, UiAction,
    value::VectorChannel,
};
use fret_data::PathOrigin;
use nara_ecs::{
    Commands, DetectChangesMut, Entity, Mut, NonSend, Query, Res, ResMut, Resource, World,
    bevy_ecs::{
        self,
        entity_disabling::Disabled,
        message::{Message, MessageId, Messages},
        query::Allow,
    },
};

use super::{
    TransactionId, UiBindable, UiCommit, UiCommitError, UiEditTarget, UiValue,
    commit::{canonical_edit_path, row_field_mut, row_index, validate_mode},
    ecs::{Bindings, publish_value},
    live::{LiveAction, LiveEdits, UiLivePreviewMode},
};
use crate::{Ui, UiActionEvent, UiId, UiOverlay};

/// Outcome of an individual gameplay commit. `Ok(false)` is an accepted, unchanged value.
#[derive(Debug, Message)]
pub struct UiBindingResult {
    pub ui: UiId,
    pub path: PathId,
    pub outcome: Result<bool, UiCommitError>,
}

/// The binding generation at delivery, keyed by the exact ECS message.
#[derive(Default, Resource)]
pub(crate) struct CommitOrigins {
    entries: HashMap<MessageId<UiActionEvent>, u64>,
}

impl CommitOrigins {
    #[cfg(any(
        feature = "wgpu",
        feature = "a11y",
        all(test, any(feature = "fret-source", feature = "fret-authoring"))
    ))]
    pub(crate) fn record(&mut self, message: MessageId<UiActionEvent>, generation: u64) {
        self.entries.insert(message, generation);
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct EditControl {
    pub(super) ui: UiId,
    pub(super) source: NodeId,
    seat: SeatId,
    pub(super) surface: SurfaceOrigin,
    pub(super) path: PathId,
    channel: Option<VectorChannel>,
}

pub(super) struct EditBaseline {
    target: UiEditTarget,
    entity: Option<Entity>,
    generation: Option<u64>,
    occupant: OccupantId,
    vector: Option<UiValue>,
}

const RETIRED_EDIT_LIMIT: usize = 256;

pub(super) fn retire_edit(
    retired: &mut VecDeque<(EditControl, TransactionId)>,
    key: EditControl,
    tx: TransactionId,
) {
    if !retired.contains(&(key, tx)) {
        if retired.len() == RETIRED_EDIT_LIMIT {
            retired.pop_front();
        }
        retired.push_back((key, tx));
    }
}

impl Bindings {
    pub(super) fn prune(&mut self, host: &Ui, overlays: &Query<&UiOverlay, Allow<Disabled>>) {
        if self.hud.is_empty()
            && self.documents.is_empty()
            && self.projected.is_empty()
            && self.retired.is_empty()
            && self.sessions.is_empty()
        {
            return;
        }
        {
            let surfaces = host.surfaces.borrow();
            let mut owned_populated = false;
            let owned = &mut self.owned_scratch;
            {
                let mut is_live = |ui: UiId| {
                    if surfaces.contains_key(&ui) {
                        return true;
                    }
                    if !owned_populated {
                        owned.clear();
                        owned.extend(overlays.iter().map(UiOverlay::id));
                        owned_populated = true;
                    }
                    owned.contains(&ui)
                };
                self.hud.retain(|&ui, _| is_live(ui));
                self.documents.retain(|&ui, _| is_live(ui));
                self.projected.retain(|_, projections| {
                    projections.retain(|projection| is_live(projection.ui));
                    !projections.is_empty()
                });
            }
            if owned_populated {
                let count = owned.len();
                owned.clear();
                if owned.capacity() > 64 && owned.capacity() > count.saturating_mul(4) {
                    owned.shrink_to(count.max(32));
                }
            }
            self.retired
                .retain(|(key, _)| surfaces.contains_key(&key.ui));
        }
        if !self.sessions.is_empty() {
            self.sessions.retain(|key, session| {
                let Some(document) = host.document(key.ui) else {
                    return false;
                };
                let Some(baseline) = session.baseline() else {
                    return false;
                };
                let live = baseline
                    .generation
                    .is_none_or(|generation| host.binding_generation(key.ui) == generation)
                    && baseline.occupant.is_live_in(document.tree())
                    && document.data().origin(key.path).is_some();
                if !live && let Some(tx) = session.active_tx() {
                    retire_edit(&mut self.retired, *key, tx);
                }
                live
            });
        }
    }
}

pub(super) fn apply_commits(
    mut bindings: ResMut<Bindings>,
    mut origins: ResMut<CommitOrigins>,
    messages: Res<Messages<UiActionEvent>>,
    host: Option<NonSend<Ui>>,
    overlays: Query<&UiOverlay, Allow<Disabled>>,
    mut commands: Commands,
    mut live: Option<ResMut<LiveEdits>>,
) {
    if let Some(host) = host.as_deref() {
        bindings.prune(host, &overlays);
    }
    let Bindings {
        documents,
        sessions,
        retired,
        cursor,
        ..
    } = &mut *bindings;
    for (event, message) in cursor.read_with_id(&messages) {
        let origin_gen = origins.entries.remove(&message);
        let UiAction::SetPath {
            source,
            path,
            phase,
            seat,
            surface,
            tx,
            channel,
            ..
        } = &event.action
        else {
            continue;
        };
        let Some(host) = host.as_deref() else {
            continue;
        };
        let Some(fields) = documents.get(&event.ui) else {
            continue;
        };
        let Some(document) = host.document(event.ui) else {
            continue;
        };
        let store = document.data();
        let key = EditControl {
            ui: event.ui,
            source: *source,
            seat: *seat,
            surface: *surface,
            path: *path,
            channel: *channel,
        };
        let (base, channel) = canonical_edit_path(store, *path, *channel);
        let root_path = store.row_source_path(base);
        let binding = store
            .resolve_path(root_path)
            .and_then(|name| fields.get(name));
        let entity = binding.and_then(|binding| binding.source.target.entity(host, event.ui));
        let generation =
            binding.and_then(|binding| binding.source.target.generation(host, event.ui));
        let stale = generation
            .zip(origin_gen)
            .is_some_and(|(current, recorded)| current != recorded);
        if let Some(binding) =
            binding.filter(|binding| binding.source.mode == UiLivePreviewMode::Live)
            && let Some(live) = live.as_deref_mut()
        {
            live.queue(LiveAction {
                key,
                tx: *tx,
                phase: *phase,
                action: event.action.clone(),
                binding: binding.clone(),
                entity,
                generation,
                root_path,
                base,
                path_name: store
                    .resolve_path(*path)
                    .or(event.name.as_deref())
                    .map(Arc::from),
                channel,
                target: UiEditTarget::resolve(store, *path),
                occupant: document.tree().occupant_id(*source),
                stale,
            });
            continue;
        }
        let baseline = match phase {
            EditPhase::Begin => {
                if binding.is_none()
                    && store.origin(root_path) == Some(PathOrigin::Host)
                    && let Some(live) = live.as_deref_mut()
                {
                    live.reject_begin(key, *tx);
                }
                if stale {
                    retire_edit(retired, key, *tx);
                } else if (generation.is_some() || channel.is_some())
                    && binding.is_some()
                    && !retired.contains(&(key, *tx))
                    && let Ok(target) = UiEditTarget::resolve(store, *path)
                    && let Some(occupant) = document.tree().occupant_id(*source)
                {
                    let session = sessions.entry(key).or_default();
                    if let Some(previous) = session.active_tx() {
                        if previous.0 >= tx.0 {
                            continue;
                        }
                        session.cancel(previous);
                        retire_edit(retired, key, previous);
                    }
                    session.begin(
                        *tx,
                        EditBaseline {
                            target,
                            entity,
                            generation,
                            occupant,
                            vector: channel.and_then(|_| store.get(base).cloned()),
                        },
                        (),
                    );
                }
                continue;
            }
            EditPhase::Cancel => {
                if sessions.get(&key).and_then(EditSession::active_tx) == Some(*tx) {
                    sessions.remove(&key);
                    if generation.is_some() {
                        retire_edit(retired, key, *tx);
                    }
                }
                continue;
            }
            EditPhase::Commit => {
                if sessions.get(&key).and_then(EditSession::active_tx) == Some(*tx) {
                    sessions
                        .remove(&key)
                        .and_then(|mut session| session.cancel(*tx))
                } else {
                    None
                }
            }
            EditPhase::Live => continue,
        };
        let cancelled = retired.contains(&(key, *tx));
        if !cancelled
            && (binding.is_none()
                || store
                    .origin(root_path)
                    .is_some_and(|origin| origin != PathOrigin::Host))
        {
            continue;
        }
        let edit = if stale
            || cancelled
            || baseline
                .as_ref()
                .is_some_and(|edit| edit.generation != generation || edit.entity != entity)
        {
            Err(UiCommitError::MissingSource)
        } else {
            UiCommit::resolve(store, &event.action).and_then(|commit| {
                if baseline
                    .as_ref()
                    .is_some_and(|edit| edit.target != commit.target)
                {
                    Err(UiCommitError::MissingSource)
                } else {
                    Ok(commit)
                }
            })
        };
        let (ui, path) = (event.ui, *path);
        let action = event.action.clone();
        let binding = binding.cloned();
        commands.queue(move |world: &mut World| {
            let stale = world.get_non_send::<Ui>().is_none_or(|host| {
                generation.is_some_and(|generation| host.binding_generation(ui) != generation)
                    || host.document(ui).is_none()
            });
            let outcome = if stale {
                Err(UiCommitError::MissingSource)
            } else {
                edit.and_then(|commit| {
                    let binding = binding.as_ref().ok_or(UiCommitError::MissingSource)?;
                    binding.apply(
                        world,
                        entity,
                        &commit,
                        baseline.as_ref().and_then(|edit| edit.vector.as_ref()),
                    )
                })
            };
            let readback = binding.and_then(|binding| {
                let host = world.get_non_send::<Ui>()?;
                let entity = binding.source.target.entity(host, ui);
                Some((binding.source.read)(world, entity, &binding.relative))
            });
            publish_edit(
                world,
                ui,
                (root_path, base, path, channel),
                readback,
                Some((&action, &outcome)),
            );
            world.write_message(UiBindingResult { ui, path, outcome });
        });
    }
    // Every retained message has been read, so only expired messages can still have stamps.
    origins.entries.clear();
}

pub(super) fn publish_edit(
    world: &mut World,
    ui: UiId,
    (root_path, base, path, channel): (PathId, PathId, PathId, Option<VectorChannel>),
    readback: Option<Option<UiValue>>,
    commit: Option<(&UiAction, &Result<bool, UiCommitError>)>,
) {
    let mut rejection = None;
    if let Some(mut host) = world.get_non_send_mut::<Ui>()
        && let Some(mut document) = host.document_mut(ui)
    {
        let store = document.data_mut();
        if let Some(readback) = readback
            && store.origin(root_path) == Some(PathOrigin::Host)
            && let Some(value_kind) = publish_value(store, root_path, readback)
        {
            let path_name = store
                .resolve_path(root_path)
                .unwrap_or("<unknown>")
                .to_owned();
            tracing::warn!(
                ui = ?ui,
                path = %path_name,
                value_kind,
                "UI host readback projection rejected by Fret data store"
            );
            rejection = Some(super::UiProjectionRejection {
                ui,
                path: path_name,
                value_kind,
            });
        }
        if let Some((action, outcome)) = commit {
            let receipt = outcome.as_ref().ok().and_then(|_| {
                let canonical = if let Some(channel) = channel {
                    channel.project(store.public_value(base)?)?
                } else {
                    store.public_value(path)?.clone()
                };
                Some(WriteOutcome::Accepted {
                    canonical,
                    revision: store.revision(base)?,
                })
            });
            if !receipt.is_some_and(|receipt| document.acknowledge_control_write(action, receipt)) {
                let rejected = document.acknowledge_control_write(
                    action,
                    WriteOutcome::Rejected(WriteRejection {
                        code: "ecs_binding".into(),
                        message: outcome.as_ref().err().map_or_else(
                            || "The ECS field has no compatible control value".into(),
                            |error| error.to_string().into(),
                        ),
                    }),
                );
                if rejected {
                    document.cancel_rejected_control_edit(action);
                }
            }
        }
    }
    if let Some(rejection) = rejection {
        world.write_message(rejection);
    }
}

pub(super) fn apply<T: UiBindable>(
    mut source: Mut<T>,
    field: &str,
    commit: &UiCommit,
    baseline: Option<&UiValue>,
) -> Result<bool, UiCommitError> {
    validate_mode(&commit.mode)?;
    if matches!(commit.mode, EditMode::RelativeDelta(_)) {
        if commit.channel.is_none() && baseline.is_none() {
            return Err(UiCommitError::RelativeDeltaUnsupported);
        }
        if baseline.is_none() {
            return Err(UiCommitError::MissingEditBaseline);
        }
    }
    let stage = |latest: &UiValue| commit.apply_validated(baseline.unwrap_or(latest), latest);
    let model = source.bypass_change_detection();
    let before = model.ui_field(field);
    let value = match &commit.target {
        UiEditTarget::Field(_) => {
            let latest = if commit.channel.is_some() {
                before.as_ref().ok_or(UiCommitError::InvalidVectorChannel)?
            } else {
                &UiValue::Null
            };
            stage(latest)?
        }
        UiEditTarget::Row { hops, .. } => {
            let mut list = before.clone().ok_or(UiCommitError::ExpectedList)?;
            let mut target = &mut list;
            for hop in hops {
                let UiValue::List(rows) = target else {
                    return Err(UiCommitError::ExpectedList);
                };
                let index = row_index(rows, hop)?;
                target = row_field_mut(&mut Arc::make_mut(rows)[index], &hop.field)?;
            }
            *target = stage(target)?;
            list
        }
    };
    if !model.set_ui_field(field, &value) {
        return Err(UiCommitError::FieldWriteRejected);
    }
    let changed = model.ui_field(field) != before;
    if changed {
        source.set_changed();
    }
    Ok(changed)
}
