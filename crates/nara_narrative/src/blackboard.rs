//! Deterministic narrative blackboard, strictly typed conditions, checked mutations, and commands.

use std::borrow::Cow;
use std::collections::BTreeMap;

use nara_reflect::SchemaValue;
use thiserror::Error;

use crate::limits::{
    MAX_BLACKBOARD_ENTRIES, MAX_COMMAND_ARGS, MAX_CONDITION_CHILDREN, MAX_CONDITION_DEPTH,
    NarrativeValidationError, validate_identifier, validate_text,
};

/// A strictly typed narrative blackboard value with stable `SchemaValue` discriminants.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, SchemaValue)]
#[schema(crate = "nara_reflect")]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum NarrativeValue {
    #[schema(discriminant = 0)]
    Bool(bool),
    #[schema(discriminant = 1)]
    Int(i64),
    #[schema(discriminant = 2)]
    Text(String),
}

impl NarrativeValue {
    #[must_use]
    pub const fn wire_tag(&self) -> u8 {
        match self {
            Self::Bool(_) => 0,
            Self::Int(_) => 1,
            Self::Text(_) => 2,
        }
    }

    #[must_use]
    pub const fn kind_name(&self) -> &'static str {
        match self {
            Self::Bool(_) => "Bool",
            Self::Int(_) => "Int",
            Self::Text(_) => "Text",
        }
    }

    #[must_use]
    pub const fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(v) => Some(*v),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_int(&self) -> Option<i64> {
        match self {
            Self::Int(v) => Some(*v),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text(v) => Some(v.as_str()),
            _ => None,
        }
    }

    pub fn validate(&self) -> Result<(), NarrativeValidationError> {
        if let Self::Text(text) = self {
            validate_text(text, "narrative text value")?;
        }
        Ok(())
    }
}

impl From<bool> for NarrativeValue {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<i64> for NarrativeValue {
    fn from(value: i64) -> Self {
        Self::Int(value)
    }
}

impl From<i32> for NarrativeValue {
    fn from(value: i32) -> Self {
        Self::Int(i64::from(value))
    }
}

impl From<String> for NarrativeValue {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

impl From<&str> for NarrativeValue {
    fn from(value: &str) -> Self {
        Self::Text(value.to_owned())
    }
}

/// Read-only narrative state. Return borrowed stored values or inline owned primitives.
/// Hosts must supply deterministic values for the current simulation tick, including replay.
/// External state is never captured in narrative snapshots.
pub trait NarrativeContextView {
    fn get(&self, key: &str) -> Option<Cow<'_, NarrativeValue>>;
}

impl<T: NarrativeContextView + ?Sized> NarrativeContextView for &T {
    fn get(&self, key: &str) -> Option<Cow<'_, NarrativeValue>> {
        T::get(*self, key)
    }
}

impl NarrativeContextView for NarrativeBlackboard {
    fn get(&self, key: &str) -> Option<Cow<'_, NarrativeValue>> {
        self.get(key).map(Cow::Borrowed)
    }
}

pub(crate) struct EmptyContext;

impl NarrativeContextView for EmptyContext {
    fn get(&self, _: &str) -> Option<Cow<'_, NarrativeValue>> {
        None
    }
}

/// Looks up missing keys in a fallback view. Any primary value shadows the fallback,
/// including false, zero, and values of a different type.
#[derive(Debug)]
pub struct OverlayContextView<'a, P: ?Sized, F: ?Sized> {
    primary: &'a P,
    fallback: &'a F,
}

impl<'a, P: NarrativeContextView + ?Sized, F: NarrativeContextView + ?Sized>
    OverlayContextView<'a, P, F>
{
    #[must_use]
    pub const fn new(primary: &'a P, fallback: &'a F) -> Self {
        Self { primary, fallback }
    }
}

impl<P: NarrativeContextView + ?Sized, F: NarrativeContextView + ?Sized> NarrativeContextView
    for OverlayContextView<'_, P, F>
{
    fn get(&self, key: &str) -> Option<Cow<'_, NarrativeValue>> {
        self.primary.get(key).or_else(|| self.fallback.get(key))
    }
}

/// Comparison operator for strictly typed [`NarrativeCondition::IntCompare`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, SchemaValue)]
#[schema(crate = "nara_reflect")]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[repr(u8)]
pub enum CompareOp {
    #[schema(discriminant = 0)]
    Eq = 0,
    #[schema(discriminant = 1)]
    Ne = 1,
    #[schema(discriminant = 2)]
    Lt = 2,
    #[schema(discriminant = 3)]
    Le = 3,
    #[schema(discriminant = 4)]
    Gt = 4,
    #[schema(discriminant = 5)]
    Ge = 5,
}

impl CompareOp {
    #[must_use]
    pub const fn from_wire_tag(tag: u8) -> Option<Self> {
        match tag {
            0 => Some(Self::Eq),
            1 => Some(Self::Ne),
            2 => Some(Self::Lt),
            3 => Some(Self::Le),
            4 => Some(Self::Gt),
            5 => Some(Self::Ge),
            _ => None,
        }
    }

    #[must_use]
    pub const fn eval(self, lhs: i64, rhs: i64) -> bool {
        match self {
            Self::Eq => lhs == rhs,
            Self::Ne => lhs != rhs,
            Self::Lt => lhs < rhs,
            Self::Le => lhs <= rhs,
            Self::Gt => lhs > rhs,
            Self::Ge => lhs >= rhs,
        }
    }
}

/// Pure-data predicate evaluated against a [`NarrativeContextView`] without implicit type coercion.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub enum NarrativeCondition {
    /// True iff `key` exists and holds `NarrativeValue::Bool(true)`.
    FlagSet(String),
    /// True iff `key` exists and equals `value` with identical type and value.
    Equals { key: String, value: NarrativeValue },
    /// True iff `key` is absent or does not equal `value`.
    NotEquals { key: String, value: NarrativeValue },
    /// True iff `key` exists as `NarrativeValue::Int(lhs)` and `op.eval(lhs, rhs)` holds.
    /// Non-integer or missing values always evaluate to `false` (no silent coercion).
    IntCompare {
        key: String,
        op: CompareOp,
        rhs: i64,
    },
    /// Logical conjunction (vacuously `true` when empty).
    All(Vec<NarrativeCondition>),
    /// Logical disjunction (vacuously `false` when empty).
    Any(Vec<NarrativeCondition>),
    /// Logical negation.
    Not(Box<NarrativeCondition>),
}

impl NarrativeCondition {
    /// Validates identifiers, text budgets, child counts, and maximum expression depth.
    pub fn validate(&self) -> Result<(), NarrativeValidationError> {
        self.validate_depth(1)
    }

    fn validate_depth(&self, depth: usize) -> Result<(), NarrativeValidationError> {
        if depth > MAX_CONDITION_DEPTH {
            return Err(NarrativeValidationError::ConditionTooDeep);
        }
        match self {
            Self::FlagSet(key) | Self::IntCompare { key, .. } => {
                validate_identifier(key, "condition key")?;
            }
            Self::Equals { key, value } | Self::NotEquals { key, value } => {
                validate_identifier(key, "condition key")?;
                value.validate()?;
            }
            Self::All(children) | Self::Any(children) => {
                if children.len() > MAX_CONDITION_CHILDREN {
                    return Err(NarrativeValidationError::TooManyConditionChildren {
                        actual: children.len(),
                    });
                }
                for child in children {
                    child.validate_depth(depth + 1)?;
                }
            }
            Self::Not(inner) => inner.validate_depth(depth + 1)?,
        }
        Ok(())
    }

    /// Returns `Some(true)` or `Some(false)` if this condition evaluates to a compile-time
    /// constant regardless of blackboard contents, or `None` if it depends on runtime state.
    #[must_use]
    pub fn static_bool(&self) -> Option<bool> {
        self.static_bool_depth(1)
    }

    fn static_bool_depth(&self, depth: usize) -> Option<bool> {
        if depth > MAX_CONDITION_DEPTH {
            return Some(false);
        }
        match self {
            Self::FlagSet(_)
            | Self::Equals { .. }
            | Self::NotEquals { .. }
            | Self::IntCompare { .. } => None,
            Self::All(children) => {
                let mut all_true = true;
                for child in children {
                    match child.static_bool_depth(depth + 1) {
                        Some(false) => return Some(false),
                        Some(true) => {}
                        None => all_true = false,
                    }
                }
                all_true.then_some(true)
            }
            Self::Any(children) => {
                let mut all_false = true;
                for child in children {
                    match child.static_bool_depth(depth + 1) {
                        Some(true) => return Some(true),
                        Some(false) => {}
                        None => all_false = false,
                    }
                }
                all_false.then_some(false)
            }
            Self::Not(inner) => inner.static_bool_depth(depth + 1).map(|b| !b),
        }
    }

    /// Evaluates the condition against `context` with strict type matching.
    #[must_use]
    pub fn evaluate(&self, context: &dyn NarrativeContextView) -> bool {
        let Ok(value) = self.try_evaluate(context, || Ok::<_, std::convert::Infallible>(()));
        value
    }

    pub(crate) fn try_evaluate<E>(
        &self,
        context: &dyn NarrativeContextView,
        mut visit: impl FnMut() -> Result<(), E>,
    ) -> Result<bool, E> {
        self.evaluate_depth(context, 1, &mut visit)
    }

    fn evaluate_depth<E>(
        &self,
        context: &dyn NarrativeContextView,
        depth: usize,
        visit: &mut impl FnMut() -> Result<(), E>,
    ) -> Result<bool, E> {
        visit()?;
        if depth > MAX_CONDITION_DEPTH {
            return Ok(false);
        }
        Ok(match self {
            Self::FlagSet(key) => matches!(
                context.get(key).as_deref(),
                Some(NarrativeValue::Bool(true))
            ),
            Self::Equals { key, value } => context.get(key).as_deref() == Some(value),
            Self::NotEquals { key, value } => context.get(key).as_deref() != Some(value),
            Self::IntCompare { key, op, rhs } => match context.get(key).as_deref() {
                Some(NarrativeValue::Int(lhs)) => op.eval(*lhs, *rhs),
                _ => false,
            },
            Self::All(children) | Self::Any(children) => {
                let all = matches!(self, Self::All(_));
                for child in children {
                    if child.evaluate_depth(context, depth + 1, visit)? != all {
                        return Ok(!all);
                    }
                }
                all
            }
            Self::Not(inner) => !inner.evaluate_depth(context, depth + 1, visit)?,
        })
    }
}

/// Pure-data mutation applied to a [`NarrativeBlackboard`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub enum NarrativeMutation {
    Set { key: String, value: NarrativeValue },
    Increment { key: String, delta: i64 },
    Clear { key: String },
}

impl NarrativeMutation {
    pub fn validate(&self) -> Result<(), NarrativeValidationError> {
        match self {
            Self::Set { key, value } => {
                validate_identifier(key, "mutation key")?;
                value.validate()?;
            }
            Self::Increment { key, .. } | Self::Clear { key } => {
                validate_identifier(key, "mutation key")?;
            }
        }
        Ok(())
    }
}

/// Deterministic, pure-data command emitted by a dialogue node or quest reward.
#[derive(Debug, Clone, PartialEq, Eq, SchemaValue)]
#[schema(crate = "nara_reflect")]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct NarrativeCommand {
    pub id: String,
    #[cfg_attr(
        feature = "serde",
        serde(default, deserialize_with = "deserialize_unique_map")
    )]
    pub args: BTreeMap<String, NarrativeValue>,
}

#[cfg(feature = "serde")]
fn deserialize_unique_map<'de, D>(
    deserializer: D,
) -> Result<BTreeMap<String, NarrativeValue>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use std::collections::btree_map::Entry;
    use std::fmt;

    struct UniqueArgsVisitor;

    impl<'de> serde::de::Visitor<'de> for UniqueArgsVisitor {
        type Value = BTreeMap<String, NarrativeValue>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a map of unique command argument keys")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut access: A,
        ) -> Result<Self::Value, A::Error> {
            let mut map = BTreeMap::new();
            while let Some(key) = access.next_key::<String>()? {
                match map.entry(key) {
                    Entry::Vacant(slot) => {
                        slot.insert(access.next_value()?);
                    }
                    Entry::Occupied(slot) => {
                        return Err(serde::de::Error::custom(format_args!(
                            "duplicate command argument key '{}'",
                            slot.key()
                        )));
                    }
                }
            }
            Ok(map)
        }
    }

    deserializer.deserialize_map(UniqueArgsVisitor)
}

impl NarrativeCommand {
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            args: BTreeMap::new(),
        }
    }

    #[must_use]
    pub fn with_arg(mut self, key: impl Into<String>, value: impl Into<NarrativeValue>) -> Self {
        self.args.insert(key.into(), value.into());
        self
    }

    pub fn validate(&self) -> Result<(), NarrativeValidationError> {
        validate_identifier(&self.id, "command id")?;
        if self.args.len() > MAX_COMMAND_ARGS {
            return Err(NarrativeValidationError::TooManyCommandArgs {
                command_id: self.id.clone(),
                actual: self.args.len(),
            });
        }
        for (key, value) in &self.args {
            validate_identifier(key, "command arg key")?;
            value.validate()?;
        }
        Ok(())
    }
}

/// Errors produced when mutating or validating a [`NarrativeBlackboard`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum BlackboardError {
    #[error(transparent)]
    Validation(#[from] NarrativeValidationError),
    #[error("blackboard entry limit of {MAX_BLACKBOARD_ENTRIES} exceeded")]
    CapacityExceeded,
    #[error("integer overflow incrementing blackboard key '{key}' ({current} + {delta})")]
    IntegerOverflow {
        key: String,
        current: i64,
        delta: i64,
    },
    #[error("blackboard key '{key}' expects {expected}, found {found}")]
    TypeMismatch {
        key: String,
        expected: &'static str,
        found: &'static str,
    },
}

/// Deterministic key-value store backing dialogue branching and quest state.
#[derive(Debug, Clone, Default, PartialEq, Eq, SchemaValue)]
#[schema(crate = "nara_reflect")]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct NarrativeBlackboard {
    entries: BTreeMap<String, NarrativeValue>,
}

impl NarrativeBlackboard {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[must_use]
    pub fn contains_key(&self, key: &str) -> bool {
        self.entries.contains_key(key)
    }

    #[must_use]
    pub fn get(&self, key: &str) -> Option<&NarrativeValue> {
        self.entries.get(key)
    }

    #[must_use]
    pub fn get_bool(&self, key: &str) -> Option<bool> {
        self.get(key).and_then(NarrativeValue::as_bool)
    }

    #[must_use]
    pub fn get_int(&self, key: &str) -> Option<i64> {
        self.get(key).and_then(NarrativeValue::as_int)
    }

    #[must_use]
    pub fn get_text(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(NarrativeValue::as_text)
    }

    #[must_use]
    pub fn entries(&self) -> &BTreeMap<String, NarrativeValue> {
        &self.entries
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = (&str, &NarrativeValue)> {
        self.entries.iter().map(|(k, v)| (k.as_str(), v))
    }

    /// Sets `key` to `value`, enforcing key/text limits and `MAX_BLACKBOARD_ENTRIES`.
    pub fn set(
        &mut self,
        key: impl Into<String>,
        value: impl Into<NarrativeValue>,
    ) -> Result<Option<NarrativeValue>, BlackboardError> {
        let key = key.into();
        let value = value.into();
        validate_identifier(&key, "blackboard key")?;
        value.validate()?;
        if !self.entries.contains_key(&key) && self.entries.len() >= MAX_BLACKBOARD_ENTRIES {
            return Err(BlackboardError::CapacityExceeded);
        }
        Ok(self.entries.insert(key, value))
    }

    /// Increments an integer entry using checked arithmetic. Absent keys start at `0`.
    /// Existing non-integer entries return [`BlackboardError::TypeMismatch`].
    pub fn increment(
        &mut self,
        key: impl Into<String>,
        delta: i64,
    ) -> Result<i64, BlackboardError> {
        self.increment_with_context(key.into(), delta, &EmptyContext)
    }

    fn increment_with_context(
        &mut self,
        key: String,
        delta: i64,
        external: &dyn NarrativeContextView,
    ) -> Result<i64, BlackboardError> {
        validate_identifier(&key, "blackboard key")?;
        if self.entries.len() >= MAX_BLACKBOARD_ENTRIES && !self.contains_key(&key) {
            return Err(BlackboardError::CapacityExceeded);
        }
        let current = match OverlayContextView::new(self, external).get(&key).as_deref() {
            Some(NarrativeValue::Int(v)) => *v,
            Some(other) => {
                return Err(BlackboardError::TypeMismatch {
                    key,
                    expected: "Int",
                    found: other.kind_name(),
                });
            }
            None => 0,
        };
        let next = current
            .checked_add(delta)
            .ok_or_else(|| BlackboardError::IntegerOverflow {
                key: key.clone(),
                current,
                delta,
            })?;
        self.entries.insert(key, NarrativeValue::Int(next));
        Ok(next)
    }

    /// Removes `key` if present.
    pub fn clear(&mut self, key: &str) -> Option<NarrativeValue> {
        self.entries.remove(key)
    }

    /// Applies one mutation to this blackboard.
    pub fn apply(&mut self, mutation: &NarrativeMutation) -> Result<(), BlackboardError> {
        self.apply_with_context(mutation, &EmptyContext)
    }

    fn apply_with_context(
        &mut self,
        mutation: &NarrativeMutation,
        external: &dyn NarrativeContextView,
    ) -> Result<(), BlackboardError> {
        match mutation {
            NarrativeMutation::Set { key, value } => {
                self.set(key.clone(), value.clone())?;
            }
            NarrativeMutation::Increment { key, delta } => {
                self.increment_with_context(key.clone(), *delta, external)?;
            }
            NarrativeMutation::Clear { key } => {
                validate_identifier(key, "blackboard key")?;
                self.clear(key);
            }
        }
        Ok(())
    }

    /// Applies a slice of mutations atomically: if any mutation fails, every prior write in the
    /// batch is rolled back.
    pub fn apply_batch(&mut self, mutations: &[NarrativeMutation]) -> Result<(), BlackboardError> {
        let mut undo: Vec<(String, Option<NarrativeValue>)> = Vec::new();
        if let Err(error) = self.apply_batch_recording_undo(mutations, &mut undo, &EmptyContext) {
            self.rollback_undo(undo);
            return Err(error);
        }
        Ok(())
    }

    pub(crate) fn apply_batch_recording_undo(
        &mut self,
        mutations: &[NarrativeMutation],
        undo: &mut Vec<(String, Option<NarrativeValue>)>,
        external: &dyn NarrativeContextView,
    ) -> Result<(), BlackboardError> {
        for mutation in mutations {
            let key = match mutation {
                NarrativeMutation::Set { key, .. }
                | NarrativeMutation::Increment { key, .. }
                | NarrativeMutation::Clear { key } => key,
            };
            let previous = self.entries.get(key).cloned();
            self.apply_with_context(mutation, external)?;
            undo.push((key.clone(), previous));
        }
        Ok(())
    }

    pub(crate) fn rollback_undo(&mut self, undo: Vec<(String, Option<NarrativeValue>)>) {
        for (key, previous) in undo.into_iter().rev() {
            if let Some(value) = previous {
                self.entries.insert(key, value);
            } else {
                self.entries.remove(&key);
            }
        }
    }

    /// Validates all keys, text sizes, and capacity bounds (for example after deserialization).
    pub fn validate(&self) -> Result<(), BlackboardError> {
        if self.entries.len() > MAX_BLACKBOARD_ENTRIES {
            return Err(BlackboardError::CapacityExceeded);
        }
        for (key, value) in &self.entries {
            validate_identifier(key, "blackboard key")?;
            value.validate()?;
        }
        Ok(())
    }
}
