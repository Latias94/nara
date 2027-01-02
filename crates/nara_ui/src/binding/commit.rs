use std::sync::Arc;

use fret_core::{EditMode, EditPhase, PathId, UiAction, layout::Length, value::VectorChannel};
use fret_data::{DataStore, ValueKey, frame::PublishedBatch, patch::WriterAuthority};

use super::{TransactionId, UiValue};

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

    pub(super) fn apply_validated(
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

pub(super) fn canonical_edit_path(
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
            publication.actions().iter().filter_map(|output| {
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

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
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
    #[error("the bound ECS field rejected the value or is read-only")]
    FieldWriteRejected,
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
    #[error("the edit requires a matching Begin")]
    MissingEditBaseline,
    #[error("the edit cannot be applied to the selected vector channel")]
    InvalidVectorChannel,
    #[error("another live edit is active for this field")]
    ConflictingLiveEdit,
}

pub(super) fn row_index(rows: &[UiValue], hop: &UiRowHop) -> Result<usize, UiCommitError> {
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

pub(super) fn row_value<'a>(row: &'a UiValue, field: &str) -> Option<&'a UiValue> {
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

pub(super) fn row_field_mut<'a>(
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

pub(super) fn validate_mode(mode: &EditMode) -> Result<(), UiCommitError> {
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

pub(super) fn value_is_finite(value: &UiValue) -> bool {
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
