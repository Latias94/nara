//! Typed bindings between gameplay state and the host paths of mounted Fret documents.

use std::{
    any::TypeId,
    borrow::Cow,
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
};

use fret_base::{WriteOutcome, WriteRejection};
use fret_core::{
    EditMode, EditPhase, EditSession, NodeId, OccupantId, PathId, SeatId, SurfaceOrigin, UiAction,
    layout::Length, value::VectorChannel,
};
use fret_data::{DataStore, PathOrigin, ValueKey, frame::PublishedBatch, patch::WriterAuthority};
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
pub use fret_data::UiValue;
pub use nara_ui_derive::UiBindable;

#[doc(hidden)]
pub use field::UiField;

mod field;

/// Opts gameplay fields into projection and committed UI edits.
///
/// Implementations can use [`fret_data::UiValueCodec`] to convert individual typed fields.
/// Views also retain their own state in Fret, including local paths, focus, and edit drafts.
pub trait UiBindable {
    /// Field declarations relative to the binding's prefix. Derived declarations include groups.
    const FIELDS: &'static [&'static str] = &[];

    /// Dotted paths to the bindable leaves, such as `audio.volume`.
    fn ui_fields() -> Vec<Cow<'static, str>> {
        Self::FIELDS.iter().copied().map(Cow::Borrowed).collect()
    }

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
            store.writer_authority(path),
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
            .map(|action| {
                if let UiAction::SetPath { tx, .. } = action
                    && *tx != transaction
                {
                    return Err(UiCommitError::TransactionMismatch {
                        expected: transaction,
                        actual: *tx,
                    });
                }
                UiCommit::resolve(store, action)
            })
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
    #[error("expected UI transaction {expected:?}, received {actual:?}")]
    TransactionMismatch {
        expected: TransactionId,
        actual: TransactionId,
    },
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
        let fields = binding_fields(prefix, R::ui_fields())?;
        install(
            self,
            ui,
            fields,
            TypeId::of::<R>(),
            project_resources::<R>,
            BoundSource {
                target: BindingSource::Resource,
                edit: |world, _, field, commit, baseline| {
                    apply(
                        world
                            .get_resource_mut::<R>()
                            .ok_or(UiCommitError::MissingSource)?,
                        field,
                        commit,
                        baseline,
                    )
                },
                read: |world, _, field| world.get_resource::<R>()?.ui_field(field),
            },
        )
    }

    fn bind_ui_component<C: Component<Mutability = Mutable> + UiBindable>(
        &mut self,
        ui: UiId,
        entity: Entity,
        prefix: &str,
    ) -> Result<&mut Self, PluginError> {
        let fields = binding_fields(prefix, C::ui_fields())?;
        install(
            self,
            ui,
            fields,
            TypeId::of::<C>(),
            project_components::<C>,
            BoundSource {
                target: BindingSource::Component(entity),
                edit: |world, target, field, commit, baseline| {
                    let target =
                        active_entity(world, target).ok_or(UiCommitError::MissingSource)?;
                    apply(
                        world
                            .get_mut::<C>(target)
                            .ok_or(UiCommitError::MissingSource)?,
                        field,
                        commit,
                        baseline,
                    )
                },
                read: |world, target, field| {
                    world
                        .get::<C>(active_entity(world, target)?)?
                        .ui_field(field)
                },
            },
        )
    }
}

fn active_entity(world: &World, target: Option<Entity>) -> Option<Entity> {
    let target = target?;
    let entity = world.get_entity(target).ok()?;
    (!entity.contains::<bevy_ecs::entity_disabling::Disabled>()).then_some(target)
}

struct Field {
    path: Arc<str>,
    relative: Arc<str>,
}

type Edit = fn(
    &mut World,
    Option<Entity>,
    &str,
    &UiCommit,
    Option<&UiValue>,
) -> Result<bool, UiCommitError>;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum BindingKind {
    Resource,
    Component,
}

#[derive(Clone, Copy)]
enum BindingSource {
    Resource,
    Component(Entity),
}

impl BindingSource {
    fn kind(self) -> BindingKind {
        match self {
            Self::Resource => BindingKind::Resource,
            Self::Component(_) => BindingKind::Component,
        }
    }

    fn entity(self, host: &Ui, ui: UiId) -> Option<Entity> {
        match self {
            Self::Resource => None,
            Self::Component(initial) => host.bound_entity(ui).unwrap_or(Some(initial)),
        }
    }

    fn generation(self, host: &Ui, ui: UiId) -> Option<u64> {
        (self.kind() == BindingKind::Component).then(|| host.binding_generation(ui))
    }
}

#[derive(Clone, Copy)]
struct BoundSource {
    target: BindingSource,
    edit: Edit,
    read: fn(&World, Option<Entity>, &str) -> Option<UiValue>,
}

#[derive(Clone)]
struct BoundEdit {
    relative: Arc<str>,
    source: BoundSource,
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
struct EditControl {
    ui: UiId,
    source: NodeId,
    seat: SeatId,
    surface: SurfaceOrigin,
    path: PathId,
    channel: Option<VectorChannel>,
}

struct EditBaseline {
    target: UiEditTarget,
    entity: Option<Entity>,
    generation: Option<u64>,
    occupant: OccupantId,
    vector: Option<UiValue>,
}

type BindingType = (TypeId, BindingKind);

struct Projection {
    ui: UiId,
    fields: Arc<[Field]>,
    source: BindingSource,
    previous: Option<(Option<Entity>, bool)>,
}

const RETIRED_EDIT_LIMIT: usize = 256;

#[derive(Default, Resource)]
struct Bindings {
    documents: HashMap<UiId, HashMap<Arc<str>, BoundEdit>>,
    projected: HashMap<BindingType, Vec<Projection>>,
    installed: HashSet<BindingType>,
    sessions: HashMap<EditControl, EditSession<EditBaseline, ()>>,
    retired: VecDeque<(EditControl, TransactionId)>,
    // First and FrameIntent share a cursor because a full frame runs both schedules.
    cursor: MessageCursor<UiActionEvent>,
}

fn binding_fields(
    prefix: &str,
    names: Vec<Cow<'static, str>>,
) -> Result<Arc<[Field]>, PluginError> {
    let has_empty_segment = |path: &str| path.split('.').any(str::is_empty);
    if !prefix.is_empty() && has_empty_segment(prefix) {
        return Err(binding_error(format!(
            "invalid UI binding prefix {prefix:?}"
        )));
    }
    let mut fields = Vec::<Field>::with_capacity(names.len());
    for relative in names {
        let relative = relative.as_ref();
        if has_empty_segment(relative)
            || fields
                .iter()
                .any(|field| field.relative.as_ref() == relative)
        {
            return Err(binding_error(format!(
                "invalid or repeated UI binding field {relative:?}"
            )));
        }
        let relative: Arc<str> = Arc::from(relative);
        let path = if prefix.is_empty() {
            Arc::clone(&relative)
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
    type_id: TypeId,
    project: impl IntoScheduleConfigs<ScheduleSystem, M> + Clone,
    source: BoundSource,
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
    let binding_type = (type_id, source.target.kind());
    if !app
        .world()
        .resource::<Bindings>()
        .installed
        .contains(&binding_type)
    {
        app.add_systems(CoreStage::Extract, project.clone().in_set(UiBindingSet))?
            .add_systems(
                FrameCleanup,
                project
                    .in_set(FrameCleanupSet::Prepare)
                    .in_set(UiBindingSet)
                    .run_if(is_exact_step),
            )?;
    }

    let mut state = app.world_mut()?.resource_mut::<Bindings>();
    state.installed.insert(binding_type);
    state
        .documents
        .entry(ui)
        .or_default()
        .extend(fields.iter().map(|field| {
            (
                Arc::clone(&field.path),
                BoundEdit {
                    relative: Arc::clone(&field.relative),
                    source,
                },
            )
        }));
    state
        .projected
        .entry(binding_type)
        .or_default()
        .push(Projection {
            ui,
            fields,
            source: source.target,
            previous: None,
        });
    Ok(app)
}

pub(crate) fn is_exact_step(time: Res<RealTime>, start: Option<Res<FrameExecutionStart>>) -> bool {
    start.is_none_or(|start| start.frame() != time.frame)
}

fn project_resources<R: Resource + UiBindable>(
    host: Option<NonSendMut<Ui>>,
    source: Option<Res<R>>,
    mut bindings: ResMut<Bindings>,
) {
    let (Some(mut host), Some(source), Some(projections)) = (
        host,
        source,
        bindings
            .projected
            .get_mut(&(TypeId::of::<R>(), BindingKind::Resource)),
    ) else {
        return;
    };
    for projection in projections {
        if (source.is_changed() || projection.previous.is_none())
            && let Some(mut document) = host.document_mut(projection.ui)
        {
            publish_fields(document.data_mut(), &projection.fields, Some(&*source));
            projection.previous = Some((None, true));
        }
    }
}

fn project_components<C: Component + UiBindable>(
    host: Option<NonSendMut<Ui>>,
    sources: Query<Ref<C>>,
    mut bindings: ResMut<Bindings>,
) {
    let (Some(mut host), Some(projections)) = (
        host,
        bindings
            .projected
            .get_mut(&(TypeId::of::<C>(), BindingKind::Component)),
    ) else {
        return;
    };
    for projection in projections {
        let target = projection.source.entity(&host, projection.ui);
        let source = target.and_then(|target| sources.get(target).ok());
        let current = (target, source.is_some());
        let changed = projection.previous != Some(current)
            || source.as_ref().is_some_and(DetectChanges::is_changed);
        if changed
            && (source.is_some()
                || host.bound_entity(projection.ui).is_some()
                || projection.previous.is_some_and(|(_, present)| present))
            && let Some(mut document) = host.document_mut(projection.ui)
        {
            publish_fields(document.data_mut(), &projection.fields, source.as_deref());
        }
        projection.previous = Some(current);
    }
}

fn publish_fields<T: UiBindable>(store: &mut DataStore, fields: &[Field], source: Option<&T>) {
    for field in fields {
        let path = store.path(&field.path);
        if store.origin(path) == Some(PathOrigin::Host) {
            let value = source.and_then(|source| source.ui_field(&field.relative));
            publish_value(store, path, value);
        }
    }
}

fn publish_value(store: &mut DataStore, path: PathId, value: Option<UiValue>) {
    if let Some(value) = value {
        let _ = store.set(path, value);
    } else if !store.set(path, UiValue::Null)
        && let Some(current) = store.get(path)
    {
        let empty = match current {
            UiValue::Null => return,
            UiValue::Bool(_) => UiValue::Bool(false),
            UiValue::I64(_) => UiValue::I64(0),
            UiValue::U64(_) => UiValue::U64(0),
            UiValue::F64(_) => UiValue::F64(0.0),
            UiValue::Vec2(_) => UiValue::Vec2([0.0; 2]),
            UiValue::Vec3(_) => UiValue::Vec3([0.0; 3]),
            UiValue::Vec4(_) => UiValue::Vec4([0.0; 4]),
            UiValue::Color(_) => UiValue::Color(fret_render::Color::TRANSPARENT),
            UiValue::Length(_) => UiValue::Length(Length::Px(0.0)),
            UiValue::Str(_) => UiValue::Str("".into()),
            UiValue::Texture(_) => UiValue::Texture(fret_render::TextureId(0)),
            UiValue::List(_) => UiValue::List(Arc::from([])),
            UiValue::Object(_) => UiValue::Object(Arc::default()),
        };
        let _ = store.set(path, empty);
    }
}

fn retire_edit(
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
    fn prune(&mut self, host: &Ui) {
        let mounted = |ui| host.surface_mode(ui).is_some();
        self.documents.retain(|&ui, _| mounted(ui));
        self.projected.retain(|_, projections| {
            projections.retain(|projection| mounted(projection.ui));
            !projections.is_empty()
        });
        self.retired.retain(|(key, _)| mounted(key.ui));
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

fn apply_commits(
    mut bindings: ResMut<Bindings>,
    mut origins: ResMut<CommitOrigins>,
    messages: Res<Messages<UiActionEvent>>,
    host: Option<NonSend<Ui>>,
    mut commands: Commands,
) {
    if let Some(host) = host.as_deref() {
        bindings.prune(host);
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
        let baseline = match phase {
            EditPhase::Begin => {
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
                    (binding.source.edit)(
                        world,
                        entity,
                        &binding.relative,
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
            if let Some(mut host) = world.get_non_send_mut::<Ui>()
                && let Some(mut document) = host.document_mut(ui)
            {
                let store = document.data_mut();
                if let Some(readback) = readback
                    && store.origin(root_path) == Some(PathOrigin::Host)
                {
                    publish_value(store, root_path, readback);
                }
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
                if !receipt
                    .is_some_and(|receipt| document.acknowledge_control_write(&action, receipt))
                {
                    let rejected = document.acknowledge_control_write(
                        &action,
                        WriteOutcome::Rejected(WriteRejection {
                            code: "ecs_binding".into(),
                            message: outcome.as_ref().err().map_or_else(
                                || "The ECS field has no compatible control value".into(),
                                |error| error.to_string().into(),
                            ),
                        }),
                    );
                    if rejected {
                        document.cancel_rejected_control_edit(&action);
                    }
                }
            }
            world.write_message(UiBindingResult { ui, path, outcome });
        });
    }
    // Every retained message has been read, so only expired messages can still have stamps.
    origins.entries.clear();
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
        EditMode::RelativeDelta(amount) | EditMode::ScaleRatio(amount) => amount.is_finite(),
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
#[path = "../tests/unit/binding.rs"]
mod tests;
