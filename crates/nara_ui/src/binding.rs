//! Typed bindings between gameplay state and the host paths of mounted Fret documents.

use std::{collections::HashMap, sync::Arc};

use fret_core::{
    EditMode, EditPhase, EditSession, NodeId, PathId, SeatId, SurfaceOrigin, UiAction,
    layout::Length, value::VectorChannel,
};
use fret_data::{
    DataStore, PathOrigin, UiValue, ValueKey, frame::PublishedBatch, patch::WriterAuthority,
};
use nara_app::{
    App, CoreStage, FrameCleanup, FrameCleanupSet, FrameExecutionStart, FrameIntent,
    FrameIntentSet, PluginError, RealTime,
};
use nara_ecs::{
    Commands, Component, DetectChanges, DetectChangesMut, Entity, IntoScheduleConfigs, Mut,
    NonSend, NonSendMut, Query, Ref, Res, ResMut, Resource, SystemSet, World,
    bevy_ecs::{
        self,
        component::Mutable,
        message::{Message, MessageCursor, MessageId, Messages},
        system::ScheduleSystem,
    },
};
use nara_input::InputSet;

use crate::{UI_PLUGIN_ID, Ui, UiActionEvent, UiId};

pub use fret_core::TransactionId;

/// Opts gameplay fields into projection and committed UI edits.
///
/// Implementations can use [`fret_data::UiValueCodec`] to convert individual typed fields.
/// Views also retain their own state in Fret, including local paths, focus, and edit drafts.
pub trait UiBindable {
    /// Dotted field paths relative to the binding's prefix, such as `audio.volume`.
    const FIELDS: &'static [&'static str];

    /// Projects a field into the document. `None` publishes [`UiValue::Null`].
    fn ui_field(&self, field: &str) -> Option<UiValue>;

    /// Applies a committed value and returns whether gameplay state changed.
    ///
    /// Return `true` for every mutation to gameplay state. Rejected values, read-only fields,
    /// and no-op edits return `false`.
    fn set_ui_field(&mut self, _field: &str, _value: &UiValue) -> bool {
        false
    }
}

/// A durable host address resolved from a Fret path while its document is live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiEditTarget {
    Field(Arc<str>),
    Row {
        list_path: Arc<str>,
        /// Hops from the outermost list to the edited field.
        hops: Vec<UiRowHop>,
    },
}

/// Selects a keyed row and a field within it. Intermediate fields contain the next list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiRowHop {
    pub key_field: Arc<str>,
    pub row_key: ValueKey,
    pub field: Arc<str>,
}

impl UiEditTarget {
    /// Captures a named field or a chain of keyed row projections before the mount retires them.
    pub fn resolve(store: &DataStore, path: PathId) -> Result<Self, UiCommitError> {
        let (mut source, _) = canonical_edit_path(store, path, None);
        let mut hops = Vec::new();
        while let Some((list, key_field, row_key, field)) = store.row_projection(source) {
            hops.push(UiRowHop {
                key_field: key_field.into(),
                row_key: row_key.clone(),
                field: field.into(),
            });
            source = list;
        }
        let name = store
            .resolve_path(source)
            .ok_or(UiCommitError::UnknownPath(path))?;
        hops.reverse();
        if !matches!(
            WriterAuthority::for_path(store, path, None),
            WriterAuthority::HostPath(_) | WriterAuthority::ProjectedHostPath { .. }
        ) {
            if !hops.is_empty() && store.is_host_source(source) {
                // Detect deleted or ambiguous rows even while their projection is still live.
                let mut value = store.get(source);
                for hop in &hops {
                    let rows = value
                        .and_then(UiValue::as_list)
                        .ok_or(UiCommitError::ExpectedList)?;
                    value = row_value(&rows[row_index(rows, hop)?], &hop.field);
                }
            }
            return Err(UiCommitError::ReadOnlyPath(path));
        }
        Ok(if hops.is_empty() {
            Self::Field(name.into())
        } else {
            Self::Row {
                list_path: name.into(),
                hops,
            }
        })
    }

    /// Returns the named host path that owns the field or outermost list.
    pub fn path(&self) -> &str {
        match self {
            Self::Field(path)
            | Self::Row {
                list_path: path, ..
            } => path,
        }
    }
}

/// A terminal host edit with its stable address and original Fret edit mode.
#[derive(Debug, Clone, PartialEq)]
pub struct UiCommit {
    pub target: UiEditTarget,
    pub mode: EditMode,
    /// A scalar write to one component of the addressed vector, when present.
    pub channel: Option<VectorChannel>,
}

impl UiCommit {
    pub fn resolve(store: &DataStore, action: &UiAction) -> Result<Self, UiCommitError> {
        let UiAction::SetPath {
            path,
            mode,
            phase: EditPhase::Commit,
            channel,
            ..
        } = action
        else {
            return Err(UiCommitError::NotCommit);
        };
        validate_mode(mode)?;
        Ok(Self {
            target: UiEditTarget::resolve(store, *path)?,
            mode: mode.clone(),
            channel: canonical_edit_path(store, *path, *channel).1,
        })
    }

    /// Stages the edit when the target still has its captured `Begin` value.
    pub fn apply_to(&self, baseline: &UiValue) -> Result<UiValue, UiCommitError> {
        self.apply_to_latest(baseline, baseline)
    }

    /// Stages the edit against its `Begin` baseline and the latest whole value.
    /// Vector channel writes preserve the other components of `latest`.
    pub fn apply_to_latest(
        &self,
        baseline: &UiValue,
        latest: &UiValue,
    ) -> Result<UiValue, UiCommitError> {
        validate_mode(&self.mode)?;
        self.apply_validated(baseline, latest)
    }

    fn apply_validated(
        &self,
        baseline: &UiValue,
        latest: &UiValue,
    ) -> Result<UiValue, UiCommitError> {
        if let Some(channel) = self.channel {
            let value = self
                .mode
                .apply_channel(channel, baseline, latest)
                .ok_or(UiCommitError::InvalidVectorChannel)?;
            return value_is_finite(&value)
                .then_some(value)
                .ok_or(UiCommitError::NonFiniteValue);
        }
        if matches!(self.mode, EditMode::RelativeDelta(_))
            && !matches!(baseline, UiValue::I64(_) | UiValue::F64(_))
        {
            return Err(UiCommitError::RelativeDeltaTypeMismatch);
        }
        self.mode
            .apply_to(baseline)
            .ok_or(UiCommitError::NonFiniteValue)
    }
}

fn canonical_edit_path(
    store: &DataStore,
    path: PathId,
    channel: Option<VectorChannel>,
) -> (PathId, Option<VectorChannel>) {
    store
        .vector_projection(path)
        .map_or((path, channel), |(base, channel)| (base, Some(channel)))
}

/// Complete edits for one host transaction, captured before any model mutation.
#[derive(Debug)]
pub struct UiCommitBatch {
    transaction: TransactionId,
    commits: Vec<UiCommit>,
}

impl UiCommitBatch {
    pub fn new(transaction: TransactionId, commits: Vec<UiCommit>) -> Result<Self, UiCommitError> {
        if commits.is_empty() {
            return Err(UiCommitError::EmptyBatch);
        }
        for commit in &commits {
            validate_mode(&commit.mode)?;
        }
        Ok(Self {
            transaction,
            commits,
        })
    }

    /// Resolves every action or rejects the entire batch before it reaches the host model.
    pub fn resolve<'a>(
        transaction: TransactionId,
        store: &DataStore,
        actions: impl IntoIterator<Item = &'a UiAction>,
    ) -> Result<Self, UiCommitError> {
        let commits = actions
            .into_iter()
            .map(|action| UiCommit::resolve(store, action))
            .collect::<Result<_, _>>()?;
        Self::new(transaction, commits)
    }

    /// Resolves the committed edits in one Fret transaction after frame publication.
    /// A frame can publish actions from multiple independent input transactions.
    pub fn from_publication(
        transaction: TransactionId,
        store: &DataStore,
        publication: &PublishedBatch,
    ) -> Result<Self, UiCommitError> {
        Self::resolve(
            transaction,
            store,
            publication.actions.iter().filter_map(|output| {
                matches!(
                    &output.action,
                    UiAction::SetPath { phase: EditPhase::Commit, tx, .. } if *tx == transaction
                )
                .then_some(&output.action)
            }),
        )
    }

    pub const fn transaction(&self) -> TransactionId {
        self.transaction
    }

    pub fn commits(&self) -> &[UiCommit] {
        &self.commits
    }

    /// Validates and stages the complete batch against the current model. On success, `commit`
    /// publishes the staged changes and their one Undo record in a single infallible operation
    /// and consumes the batch. A rejection returns the original batch and its reason.
    /// Keep preparation side-effect free, and stage values with [`UiCommit::apply_to_latest`]
    /// using each target's captured `Begin` value for relative edits.
    pub fn apply<M, W, R, E>(
        self,
        model: &mut M,
        prepare: impl FnOnce(&M, &[UiCommit]) -> Result<W, E>,
        commit: impl FnOnce(&mut M, TransactionId, W) -> R,
    ) -> Result<R, (Self, UiTransactionRejected<E>)> {
        let transaction = self.transaction;
        match prepare(model, &self.commits) {
            Ok(writes) => Ok(commit(model, transaction, writes)),
            Err(reason) => Err((
                self,
                UiTransactionRejected {
                    transaction,
                    reason,
                },
            )),
        }
    }
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("UI transaction {transaction:?} rejected: {reason}")]
pub struct UiTransactionRejected<E> {
    pub transaction: TransactionId,
    pub reason: E,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum UiCommitError {
    #[error("expected a Fret SetPath commit")]
    NotCommit,
    #[error("UI transaction has no edits")]
    EmptyBatch,
    #[error("UI path {0:?} no longer resolves to a host field or keyed row")]
    UnknownPath(PathId),
    #[error("UI path {0:?} is not a writable host path")]
    ReadOnlyPath(PathId),
    #[error("the bound ECS source is unavailable")]
    MissingSource,
    #[error("the bound field is not a list")]
    ExpectedList,
    #[error("the edited row is absent from the current model")]
    MissingRow,
    #[error("the edited row key is ambiguous in the current model")]
    DuplicateRowKey,
    #[error("the edited row has no object at the field's parent path")]
    InvalidRowField,
    #[error("UI edits require finite numeric values")]
    NonFiniteValue,
    #[error("relative UI edits require a signed integer or floating-point baseline")]
    RelativeDeltaTypeMismatch,
    #[error("gameplay bindings require absolute edits for whole values")]
    RelativeDeltaUnsupported,
    #[error("a relative vector channel edit requires a matching Begin")]
    MissingEditBaseline,
    #[error("the edit cannot be applied to the selected vector channel")]
    InvalidVectorChannel,
}

/// Outcome of an individual gameplay commit. `Ok(false)` follows [`UiBindable::set_ui_field`].
#[derive(Debug, Message)]
pub struct UiBindingResult {
    pub ui: UiId,
    pub path: PathId,
    pub outcome: Result<bool, UiCommitError>,
}

/// Projects changed ECS values in [`CoreStage::Extract`], before Fret prepares the document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub struct UiBindingSet;

/// Installs bindings to a specific mounted UI during [`App`] configuration.
///
/// Use an empty prefix for fields at the document root. Each host path in a document has one
/// binding. ECS projects to host paths, including read-only externs. Fret owns local paths and
/// tokens. A missing source suspends projection and edits until it is available again.
///
/// The built-in binding applies independent commits to ECS in message order before simulation.
/// It accepts absolute values and vector channel deltas with a matching `Begin`. Projected row
/// writes replace the declared list field with its updated value.
/// Read [`UiBindingResult`] for commit outcomes and use [`UiCommitBatch`] for atomic host edits.
/// All [`UiActionEvent`] messages remain available to gameplay readers.
pub trait UiBindingAppExt {
    fn bind_ui_resource<R: Resource<Mutability = Mutable> + UiBindable>(
        &mut self,
        ui: UiId,
        prefix: &str,
    ) -> Result<&mut Self, PluginError>;

    fn bind_ui_component<C: Component<Mutability = Mutable> + UiBindable>(
        &mut self,
        ui: UiId,
        entity: Entity,
        prefix: &str,
    ) -> Result<&mut Self, PluginError>;
}

impl UiBindingAppExt for App {
    fn bind_ui_resource<R: Resource<Mutability = Mutable> + UiBindable>(
        &mut self,
        ui: UiId,
        prefix: &str,
    ) -> Result<&mut Self, PluginError> {
        let fields = binding_fields(prefix, R::FIELDS)?;
        let projection_fields = Arc::clone(&fields);
        let project = move |host: Option<NonSendMut<Ui>>, source: Option<Res<R>>| {
            if let Some(source) = source.filter(DetectChanges::is_changed) {
                publish(host, ui, &projection_fields, &*source);
            }
        };
        install(
            self,
            ui,
            fields,
            project,
            |world, _, field, commit, baseline| {
                apply(
                    world
                        .get_resource_mut::<R>()
                        .ok_or(UiCommitError::MissingSource)?,
                    field,
                    commit,
                    baseline,
                )
            },
        )
    }

    fn bind_ui_component<C: Component<Mutability = Mutable> + UiBindable>(
        &mut self,
        ui: UiId,
        entity: Entity,
        prefix: &str,
    ) -> Result<&mut Self, PluginError> {
        let fields = binding_fields(prefix, C::FIELDS)?;
        let projection_fields = Arc::clone(&fields);
        let key = (ui, std::any::TypeId::of::<C>(), Arc::<str>::from(prefix));
        let project = move |host: Option<NonSendMut<Ui>>,
                            sources: Query<Ref<C>>,
                            mut bindings: ResMut<Bindings>| {
            let Some(mut host) = host else { return };
            let override_target = host.bound_entity(ui);
            let target = override_target.unwrap_or(Some(entity));
            let source = target.and_then(|target| sources.get(target).ok());
            let current = (target, source.is_some());
            let previous = bindings.projected.insert(key.clone(), current);
            let changed =
                previous != Some(current) || source.as_ref().is_some_and(DetectChanges::is_changed);
            if changed
                && (source.is_some() || override_target.is_some())
                && let Some(mut document) = host.document_mut(ui)
            {
                publish_fields(document.data_mut(), &projection_fields, source.as_deref());
            }
        };
        install(
            self,
            ui,
            fields,
            project,
            move |world, target, field, commit, baseline| {
                let target = target
                    .unwrap_or(Some(entity))
                    .ok_or(UiCommitError::MissingSource)?;
                if world.get_entity(target).is_err_and(|_| true)
                    || world
                        .entity(target)
                        .contains::<bevy_ecs::entity_disabling::Disabled>()
                {
                    return Err(UiCommitError::MissingSource);
                }
                apply(
                    world
                        .get_mut::<C>(target)
                        .ok_or(UiCommitError::MissingSource)?,
                    field,
                    commit,
                    baseline,
                )
            },
        )
    }
}

struct Field {
    path: Arc<str>,
    relative: &'static str,
}

type Edit = dyn Fn(
        &mut World,
        Option<Option<Entity>>,
        &str,
        &UiCommit,
        Option<&UiValue>,
    ) -> Result<bool, UiCommitError>
    + Send
    + Sync;

struct BoundEdit {
    relative: &'static str,
    edit: Arc<Edit>,
}

/// The binding generation at delivery, keyed by the exact ECS message.
#[derive(Default, Resource)]
pub(crate) struct CommitOrigins {
    entries: HashMap<MessageId<UiActionEvent>, u64>,
}

impl CommitOrigins {
    #[cfg(any(feature = "wgpu", test))]
    pub(crate) fn record(&mut self, message: MessageId<UiActionEvent>, generation: u64) {
        self.entries.insert(message, generation);
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct VectorBindingKey {
    ui: UiId,
    source: NodeId,
    seat: SeatId,
    surface: SurfaceOrigin,
    path: PathId,
    channel: VectorChannel,
}

struct VectorBaseline {
    target: UiEditTarget,
    generation: u64,
    value: UiValue,
}

type ProjectedBindingKey = (UiId, std::any::TypeId, Arc<str>);
type ProjectedBindingState = (Option<Entity>, bool);

#[derive(Default, Resource)]
struct Bindings {
    documents: HashMap<UiId, HashMap<Arc<str>, BoundEdit>>,
    projected: HashMap<ProjectedBindingKey, ProjectedBindingState>,
    vectors: HashMap<VectorBindingKey, EditSession<VectorBaseline, ()>>,
    // First and FrameIntent share a cursor because a full frame runs both schedules.
    cursor: MessageCursor<UiActionEvent>,
}

fn binding_fields(prefix: &str, names: &[&'static str]) -> Result<Arc<[Field]>, PluginError> {
    let has_empty_segment = |path: &str| path.split('.').any(str::is_empty);
    if !prefix.is_empty() && has_empty_segment(prefix) {
        return Err(binding_error(format!(
            "invalid UI binding prefix {prefix:?}"
        )));
    }
    let mut fields = Vec::<Field>::with_capacity(names.len());
    for &relative in names {
        if has_empty_segment(relative) || fields.iter().any(|field| field.relative == relative) {
            return Err(binding_error(format!(
                "invalid or repeated UI binding field {relative:?}"
            )));
        }
        let path = if prefix.is_empty() {
            Arc::from(relative)
        } else {
            Arc::from(format!("{prefix}.{relative}"))
        };
        fields.push(Field { path, relative });
    }
    Ok(fields.into())
}

fn binding_error(message: String) -> PluginError {
    PluginError::SetupFailed {
        plugin: UI_PLUGIN_ID,
        message,
    }
}

fn install<M>(
    app: &mut App,
    ui: UiId,
    fields: Arc<[Field]>,
    project: impl IntoScheduleConfigs<ScheduleSystem, M> + Clone,
    edit: impl Fn(
        &mut World,
        Option<Option<Entity>>,
        &str,
        &UiCommit,
        Option<&UiValue>,
    ) -> Result<bool, UiCommitError>
    + Send
    + Sync
    + 'static,
) -> Result<&mut App, PluginError> {
    if let Some(document) = app
        .world()
        .get_resource::<Bindings>()
        .and_then(|state| state.documents.get(&ui))
        && let Some(field) = fields
            .iter()
            .find(|field| document.contains_key(&field.path))
    {
        return Err(binding_error(format!(
            "UI path {:?} already has a binding in {ui:?}",
            field.path
        )));
    }
    app.add_message::<UiActionEvent>()?
        .add_message::<UiBindingResult>()?;
    if !app.world().contains_resource::<Bindings>() {
        app.init_resource::<Bindings>()?
            .init_resource::<CommitOrigins>()?
            .add_systems(
                CoreStage::First,
                apply_commits.after(InputSet::RouteWorldUi),
            )?
            .add_systems(
                FrameIntent,
                apply_commits
                    .after(InputSet::RouteWorldUi)
                    .in_set(FrameIntentSet::Prepare),
            )?;
    }
    app.add_systems(CoreStage::Extract, project.clone().in_set(UiBindingSet))?
        .add_systems(
            FrameCleanup,
            project
                .in_set(FrameCleanupSet::Prepare)
                .run_if(is_exact_step),
        )?;

    let edit: Arc<Edit> = Arc::new(edit);
    let mut state = app.world_mut()?.resource_mut::<Bindings>();
    state
        .documents
        .entry(ui)
        .or_default()
        .extend(fields.iter().map(|field| {
            (
                Arc::clone(&field.path),
                BoundEdit {
                    relative: field.relative,
                    edit: Arc::clone(&edit),
                },
            )
        }));
    Ok(app)
}

fn is_exact_step(time: Res<RealTime>, start: Option<Res<FrameExecutionStart>>) -> bool {
    start.is_none_or(|start| start.frame() != time.frame)
}

fn publish<T: UiBindable>(host: Option<NonSendMut<Ui>>, ui: UiId, fields: &[Field], source: &T) {
    let Some(mut host) = host else {
        return;
    };
    let Some(mut document) = host.document_mut(ui) else {
        return;
    };
    publish_fields(document.data_mut(), fields, Some(source));
}

fn publish_fields<T: UiBindable>(store: &mut DataStore, fields: &[Field], source: Option<&T>) {
    for field in fields {
        let path = store.path(&field.path);
        if store.origin(path) == Some(PathOrigin::Host) {
            let value = source.and_then(|source| source.ui_field(field.relative));
            let _ = store.set(path, value.unwrap_or_default());
        }
    }
}

fn apply_commits(
    mut bindings: ResMut<Bindings>,
    mut origins: ResMut<CommitOrigins>,
    messages: Res<Messages<UiActionEvent>>,
    host: Option<NonSend<Ui>>,
    mut commands: Commands,
) {
    let Bindings {
        documents,
        vectors,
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
        if *phase == EditPhase::Live {
            continue;
        }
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
        let (base, channel) = canonical_edit_path(store, *path, *channel);
        let key = channel.map(|channel| VectorBindingKey {
            ui: event.ui,
            source: *source,
            seat: *seat,
            surface: *surface,
            path: base,
            channel,
        });
        let current_gen = host.binding_generation(event.ui);
        let stale = origin_gen.is_some_and(|recorded| recorded != current_gen);
        let baseline = match phase {
            EditPhase::Begin => {
                if let Some(key) = key
                    && let Ok(target) = UiEditTarget::resolve(store, *path)
                    && fields.contains_key(target.path())
                    && let Some(value) = store.get(base)
                {
                    vectors.entry(key).or_default().begin(
                        *tx,
                        VectorBaseline {
                            target,
                            generation: origin_gen.unwrap_or(current_gen),
                            value: value.clone(),
                        },
                        (),
                    );
                }
                continue;
            }
            EditPhase::Cancel => {
                if let Some(session) = key.and_then(|key| vectors.get_mut(&key)) {
                    session.cancel(*tx);
                }
                continue;
            }
            EditPhase::Commit => key
                .and_then(|key| vectors.get_mut(&key))
                .and_then(|session| session.commit(*tx))
                .map(|(baseline, ())| baseline),
            EditPhase::Live => continue,
        };
        let list_or_field = store.row_source_path(base);
        if store
            .origin(list_or_field)
            .is_some_and(|origin| origin != PathOrigin::Host)
        {
            continue;
        }
        let edit = if stale
            || baseline
                .as_ref()
                .is_some_and(|edit| edit.generation != current_gen)
        {
            Err(UiCommitError::MissingSource)
        } else {
            match UiCommit::resolve(store, &event.action) {
                Ok(commit) => {
                    let Some(binding) = fields.get(commit.target.path()) else {
                        continue;
                    };
                    if baseline
                        .as_ref()
                        .is_some_and(|edit| edit.target != commit.target)
                    {
                        Err(UiCommitError::MissingSource)
                    } else {
                        Ok((Arc::clone(&binding.edit), binding.relative, commit))
                    }
                }
                Err(error) => {
                    if store
                        .resolve_path(list_or_field)
                        .is_some_and(|name| !fields.contains_key(name))
                    {
                        continue;
                    }
                    Err(error)
                }
            }
        };
        let (ui, path) = (event.ui, *path);
        let target = host.bound_entity(ui);
        commands.queue(move |world: &mut World| {
            let stale = world.get_non_send::<Ui>().is_none_or(|host| {
                host.binding_generation(ui) != current_gen || host.document(ui).is_none()
            });
            let outcome = if stale {
                Err(UiCommitError::MissingSource)
            } else {
                edit.and_then(|(edit, relative, commit)| {
                    edit(
                        world,
                        target,
                        relative,
                        &commit,
                        baseline.as_ref().map(|edit| &edit.value),
                    )
                })
            };
            world.write_message(UiBindingResult { ui, path, outcome });
        });
    }
    // Every retained message has been read, so only expired messages can still have stamps.
    origins.entries.clear();
    vectors.retain(|key, session| {
        session.is_active()
            && host
                .as_deref()
                .and_then(|host| host.document(key.ui))
                .is_some_and(|document| {
                    document.tree().id() == key.surface.tree
                        && document.tree().kind(key.source).is_some()
                        && document.data().origin(key.path).is_some()
                })
    });
}

fn apply<T: UiBindable>(
    mut source: Mut<T>,
    field: &str,
    commit: &UiCommit,
    baseline: Option<&UiValue>,
) -> Result<bool, UiCommitError> {
    validate_mode(&commit.mode)?;
    if matches!(commit.mode, EditMode::RelativeDelta(_)) {
        if commit.channel.is_none() {
            return Err(UiCommitError::RelativeDeltaUnsupported);
        }
        if baseline.is_none() {
            return Err(UiCommitError::MissingEditBaseline);
        }
    }
    let stage = |latest: &UiValue| commit.apply_validated(baseline.unwrap_or(latest), latest);
    let model = source.bypass_change_detection();
    let changed = match &commit.target {
        UiEditTarget::Field(_) => {
            let latest = if commit.channel.is_some() {
                model
                    .ui_field(field)
                    .ok_or(UiCommitError::InvalidVectorChannel)?
            } else {
                UiValue::Null
            };
            model.set_ui_field(field, &stage(&latest)?)
        }
        UiEditTarget::Row { hops, .. } => {
            let mut list = model.ui_field(field).ok_or(UiCommitError::ExpectedList)?;
            let mut target = &mut list;
            for hop in hops {
                let UiValue::List(rows) = target else {
                    return Err(UiCommitError::ExpectedList);
                };
                let index = row_index(rows, hop)?;
                target = row_field_mut(&mut Arc::make_mut(rows)[index], &hop.field)?;
            }
            let value = stage(target)?;
            if *target == value {
                return Ok(false);
            }
            *target = value;
            model.set_ui_field(field, &list)
        }
    };
    if changed {
        source.set_changed();
    }
    Ok(changed)
}

fn row_index(rows: &[UiValue], hop: &UiRowHop) -> Result<usize, UiCommitError> {
    let mut matching = rows.iter().enumerate().filter(|(_, row)| {
        let key = if hop.key_field.as_ref() == "self" && !matches!(row, UiValue::Object(_)) {
            Some(*row)
        } else {
            row_value(row, &hop.key_field)
        };
        key.and_then(|key| ValueKey::try_from(key).ok()).as_ref() == Some(&hop.row_key)
    });
    let (index, _) = matching.next().ok_or(UiCommitError::MissingRow)?;
    if matching.next().is_some() {
        return Err(UiCommitError::DuplicateRowKey);
    }
    Ok(index)
}

fn row_value<'a>(row: &'a UiValue, field: &str) -> Option<&'a UiValue> {
    if field.is_empty() {
        return Some(row);
    }
    field.split('.').try_fold(row, |value, field| {
        let UiValue::Object(fields) = value else {
            return None;
        };
        fields.get(field)
    })
}

fn row_field_mut<'a>(
    mut row: &'a mut UiValue,
    field: &str,
) -> Result<&'a mut UiValue, UiCommitError> {
    if field.is_empty() {
        return Ok(row);
    }
    let mut fields = field.split('.').peekable();
    while let Some(field) = fields.next() {
        let UiValue::Object(object) = row else { break };
        let object = Arc::make_mut(object);
        if fields.peek().is_none() {
            return Ok(object.entry(field.into()).or_default());
        }
        row = object
            .get_mut(field)
            .ok_or(UiCommitError::InvalidRowField)?;
    }
    Err(UiCommitError::InvalidRowField)
}

fn validate_mode(mode: &EditMode) -> Result<(), UiCommitError> {
    let finite = match mode {
        EditMode::Absolute(value) => value_is_finite(value),
        EditMode::RelativeDelta(delta) => delta.is_finite(),
    };
    if finite {
        Ok(())
    } else {
        Err(UiCommitError::NonFiniteValue)
    }
}

fn value_is_finite(value: &UiValue) -> bool {
    let mut pending = Vec::new();
    let mut value = Some(value);
    while let Some(current) = value {
        let finite = match current {
            UiValue::F64(value) => value.is_finite(),
            UiValue::Vec2(value) => value.iter().all(|value| value.is_finite()),
            UiValue::Vec3(value) => value.iter().all(|value| value.is_finite()),
            UiValue::Vec4(value) => value.iter().all(|value| value.is_finite()),
            UiValue::Color(value) => value.to_array().into_iter().all(f32::is_finite),
            UiValue::Length(length) => match length {
                Length::Auto | Length::MinContent | Length::MaxContent | Length::Calc(_) => true,
                Length::Px(value)
                | Length::Percent(value)
                | Length::Vw(value)
                | Length::Vh(value)
                | Length::Vmin(value)
                | Length::Vmax(value)
                | Length::Rem(value)
                | Length::SafeInset(_, value) => value.is_finite(),
            },
            UiValue::List(values) => {
                pending.extend(values.iter());
                true
            }
            UiValue::Object(fields) => {
                pending.extend(fields.values());
                true
            }
            UiValue::Null
            | UiValue::Bool(_)
            | UiValue::I64(_)
            | UiValue::U64(_)
            | UiValue::Str(_)
            | UiValue::Texture(_) => true,
        };
        if !finite {
            return false;
        }
        value = pending.pop();
    }
    true
}

#[cfg(test)]
mod tests;
