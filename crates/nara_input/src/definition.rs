//! Finite immutable action definitions shared by code and native source files.

use std::{any::Any, collections::BTreeSet, error::Error, fmt, mem::size_of, sync::Arc};

use nara_core::{ByteLimit, ItemLimit};

use crate::{
    ActionBinding, ActionContext, ActionId, ActionTransform, ActionValueKind, Axis2dBinding,
    AxisDirection, InputBinding, MouseAxis,
};

pub const MAX_ACTION_IDENTIFIER_BYTES: usize = 128;
pub const MAX_ACTION_CONTEXTS: usize = 64;
pub const MAX_ACTION_BINDINGS: usize = 1_024;
pub const MAX_BINDINGS_PER_INPUT: usize = 32;

/// Logical allocation costs, including compile scratch and shared ownership metadata.
///
/// These are conservative admission units, not allocator-resident measurements. Runtime state
/// covers context and retained lifetime snapshots; it excludes physical ingress and action output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActionMapCompileCost {
    work: usize,
    retained: usize,
}

impl ActionMapCompileCost {
    #[must_use]
    pub const fn work_bytes(self) -> usize {
        self.work
    }

    #[must_use]
    pub const fn retained_bytes(self) -> usize {
        self.retained
    }

    #[must_use]
    pub const fn runtime_state_bytes(self) -> usize {
        crate::ActionMap::required_state_bytes()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActionMapLimits {
    bindings: ItemLimit,
    contexts: ItemLimit,
    identifier_bytes: ByteLimit,
    bindings_per_input: ItemLimit,
    work_bytes: ByteLimit,
    retained_bytes: ByteLimit,
}

impl Default for ActionMapLimits {
    fn default() -> Self {
        Self {
            bindings: ItemLimit::new(MAX_ACTION_BINDINGS).unwrap(),
            contexts: ItemLimit::new(MAX_ACTION_CONTEXTS).unwrap(),
            identifier_bytes: ByteLimit::new(MAX_ACTION_IDENTIFIER_BYTES).unwrap(),
            bindings_per_input: ItemLimit::new(MAX_BINDINGS_PER_INPUT).unwrap(),
            work_bytes: ByteLimit::new(2 * 1024 * 1024).unwrap(),
            retained_bytes: ByteLimit::new(1024 * 1024).unwrap(),
        }
    }
}

impl ActionMapLimits {
    #[must_use]
    pub const fn bindings(self) -> ItemLimit {
        self.bindings
    }
    #[must_use]
    pub const fn contexts(self) -> ItemLimit {
        self.contexts
    }
    #[must_use]
    pub const fn identifier_bytes(self) -> ByteLimit {
        self.identifier_bytes
    }
    #[must_use]
    pub const fn bindings_per_input(self) -> ItemLimit {
        self.bindings_per_input
    }
    #[must_use]
    pub const fn work_bytes(self) -> ByteLimit {
        self.work_bytes
    }
    #[must_use]
    pub const fn retained_bytes(self) -> ByteLimit {
        self.retained_bytes
    }

    #[must_use]
    pub const fn with_bindings(mut self, value: ItemLimit) -> Self {
        self.bindings = value;
        self
    }
    #[must_use]
    pub const fn with_contexts(mut self, value: ItemLimit) -> Self {
        self.contexts = value;
        self
    }
    #[must_use]
    pub const fn with_identifier_bytes(mut self, value: ByteLimit) -> Self {
        self.identifier_bytes = value;
        self
    }
    #[must_use]
    pub const fn with_bindings_per_input(mut self, value: ItemLimit) -> Self {
        self.bindings_per_input = value;
        self
    }
    #[must_use]
    pub const fn with_work_bytes(mut self, value: ByteLimit) -> Self {
        self.work_bytes = value;
        self
    }
    #[must_use]
    pub const fn with_retained_bytes(mut self, value: ByteLimit) -> Self {
        self.retained_bytes = value;
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionMapLimitKind {
    Bindings,
    Contexts,
    IdentifierBytes,
    BindingsPerInput,
    WorkBytes,
    RetainedBytes,
    RuntimeStateBytes,
}

/// How rebinding handles other bindings to the requested input in the selected context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RebindPolicy {
    /// Remove every other binding to the requested input in that context.
    Replace,
    /// Exchange inputs with the one conflicting slot, or move to a free input.
    /// Multiple conflicting slots cause an error.
    /// Existing uses of the old input remain subject to normal compilation rules.
    Swap,
    /// Share the input across actions. Each action still has at most one binding to that input.
    AllowDuplicate,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ActionMapError {
    LimitExceeded {
        kind: ActionMapLimitKind,
        required: usize,
        limit: usize,
    },
    DuplicateContext(ActionContext),
    UnknownContext(ActionContext),
    MissingBindingSlot(usize),
    StaleBindingSlot(usize),
    AmbiguousSwap {
        context: ActionContext,
        input: InputBinding,
    },
    DuplicateBinding {
        action: ActionId,
        context: ActionContext,
        input: InputBinding,
    },
    InvalidTransform {
        action: ActionId,
        context: ActionContext,
        input: InputBinding,
        transform: ActionTransform,
    },
    InvalidTrigger {
        action: ActionId,
        context: ActionContext,
        input: InputBinding,
    },
    InconsistentValueKind {
        action: ActionId,
        context: ActionContext,
        expected: ActionValueKind,
        actual: ActionValueKind,
    },
    CostOverflow,
}

impl fmt::Display for ActionMapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LimitExceeded {
                kind,
                required,
                limit,
            } => write!(f, "action map {kind:?} requires {required}, limit {limit}"),
            Self::DuplicateContext(context) => write!(f, "duplicate action context {context}"),
            Self::UnknownContext(context) => write!(f, "undeclared action context {context}"),
            Self::MissingBindingSlot(slot) => write!(f, "missing action binding slot {slot}"),
            Self::StaleBindingSlot(slot) => write!(f, "action binding slot {slot} changed"),
            Self::AmbiguousSwap { context, input } => write!(
                f,
                "cannot swap {input:?} in context {context} because several slots use it"
            ),
            Self::DuplicateBinding {
                action,
                context,
                input,
            } => write!(
                f,
                "duplicate binding for action {action} in context {context}: {input:?}"
            ),
            Self::InvalidTransform {
                action,
                context,
                input,
                transform,
            } => write!(
                f,
                "invalid transform {transform:?} for action {action} in context {context}: {input:?}"
            ),
            Self::InvalidTrigger {
                action,
                context,
                input,
            } => write!(
                f,
                "invalid trigger for action {action} in context {context}: {input:?}"
            ),
            Self::InconsistentValueKind {
                action,
                context,
                expected,
                actual,
            } => write!(
                f,
                "action {action} in context {context} requires {expected:?}, binding produces {actual:?}"
            ),
            Self::CostOverflow => f.write_str("action map cost overflow"),
        }
    }
}
impl Error for ActionMapError {}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct ActionContextDefinition {
    pub context: ActionContext,
    pub enabled: bool,
}

/// Owned, immutable compiled data. Sharing is available only through an actual definition owner.
#[derive(Debug)]
pub struct ActionMapDefinition {
    data: Arc<CompiledActionMap>,
}

#[derive(Debug)]
struct CompiledActionMap {
    contexts: Box<[ActionContextDefinition]>,
    bindings: Box<[ActionBinding]>,
    by_input: Box<[(InputBinding, usize)]>,
    context_slots: Box<[usize]>,
    limits: ActionMapLimits,
    cost: ActionMapCompileCost,
}

impl AsRef<ActionMapDefinition> for ActionMapDefinition {
    fn as_ref(&self) -> &ActionMapDefinition {
        self
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for ActionMapDefinition {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(serde::Serialize)]
        struct Definition<'a> {
            contexts: &'a [ActionContextDefinition],
            bindings: &'a [ActionBinding],
        }

        Definition {
            contexts: self.contexts(),
            bindings: self.bindings(),
        }
        .serialize(serializer)
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for ActionMapDefinition {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Definition {
            contexts: Vec<ActionContextDefinition>,
            bindings: Vec<ActionBinding>,
        }

        let definition = Definition::deserialize(deserializer)?;
        let mut builder = ActionMapBuilder::new(ActionMapLimits::default());
        for context in definition.contexts {
            builder
                .declare_context(context.context, context.enabled)
                .map_err(serde::de::Error::custom)?;
        }
        for binding in definition.bindings {
            builder.bind(binding).map_err(serde::de::Error::custom)?;
        }
        builder.compile().map_err(serde::de::Error::custom)
    }
}

impl ActionMapDefinition {
    #[must_use]
    pub fn contexts(&self) -> &[ActionContextDefinition] {
        &self.data.contexts
    }
    #[must_use]
    pub fn bindings(&self) -> &[ActionBinding] {
        &self.data.bindings
    }
    /// Returns the compiled value domain for an action in a declared context.
    #[must_use]
    pub fn value_kind(
        &self,
        action: &ActionId,
        context: &ActionContext,
    ) -> Option<ActionValueKind> {
        self.data
            .bindings
            .iter()
            .find(|binding| &binding.action == action && &binding.context == context)
            .map(ActionBinding::value_kind)
    }
    #[must_use]
    pub fn cost(&self) -> ActionMapCompileCost {
        self.data.cost
    }

    /// Compiles a new definition using this definition's admission limits.
    ///
    /// Pass a zero-based slot from [`Self::bindings`] and the binding observed at that slot.
    /// Only the physical input changes on the selected slot. A swap keeps each slot's transform.
    /// Selecting the current input produces an equivalent definition for any policy.
    /// Surviving bindings retain their order. `Replace` can shift indices when it removes
    /// conflicting slots, so read the new slots after each edit.
    pub fn rebind(
        &self,
        slot: usize,
        expected: &ActionBinding,
        input: InputBinding,
        policy: RebindPolicy,
    ) -> Result<Self, ActionMapError> {
        let selected = self.rebind_target(slot, expected)?;
        let changing_input = selected.input != input;
        let swap = if changing_input && policy == RebindPolicy::Swap {
            let mut conflicts = self
                .indices_for_input(input)
                .filter(|&index| self.bindings()[index].context == selected.context);
            let first = conflicts.next();
            if conflicts.next().is_some() {
                return Err(ActionMapError::AmbiguousSwap {
                    context: selected.context.clone(),
                    input,
                });
            }
            first
        } else {
            None
        };
        let remove_conflicts = changing_input && policy == RebindPolicy::Replace;

        let mut builder = ActionMapBuilder::new(self.data.limits);
        for context in self.contexts() {
            builder.declare_context(context.context.clone(), context.enabled)?;
        }
        for (index, binding) in self.bindings().iter().enumerate() {
            let candidate_input = if index == slot {
                input
            } else if Some(index) == swap {
                selected.input
            } else if remove_conflicts
                && binding.input == input
                && binding.context == selected.context
            {
                continue;
            } else {
                binding.input
            };
            let mut candidate = binding.clone();
            candidate.input = candidate_input;
            builder.bind(candidate)?;
        }
        builder.compile()
    }

    pub(crate) fn rebind_target(
        &self,
        slot: usize,
        expected: &ActionBinding,
    ) -> Result<&ActionBinding, ActionMapError> {
        let current = self
            .bindings()
            .get(slot)
            .ok_or(ActionMapError::MissingBindingSlot(slot))?;
        if current != expected {
            return Err(ActionMapError::StaleBindingSlot(slot));
        }
        Ok(current)
    }

    #[must_use]
    pub fn into_bindings(self) -> ActionMapBindings {
        ActionMapBindings {
            definition: self,
            owner: None,
        }
    }

    pub(crate) fn context_index(&self, context: &ActionContext) -> Option<usize> {
        self.data
            .contexts
            .iter()
            .position(|entry| &entry.context == context)
    }

    pub(crate) fn binding_context_index(&self, index: usize) -> Option<usize> {
        self.data.context_slots.get(index).copied()
    }

    pub(crate) fn indices_for_input(
        &self,
        input: InputBinding,
    ) -> impl Iterator<Item = usize> + '_ {
        self.affected_by_input(input)
            .filter(move |&index| self.data.bindings[index].input == input)
    }

    pub(crate) fn affected_by_input(
        &self,
        input: InputBinding,
    ) -> impl Iterator<Item = usize> + '_ {
        let start = self.data.by_input.partition_point(|(key, _)| *key < input);
        self.data.by_input[start..]
            .iter()
            .take_while(move |(key, _)| *key == input)
            .map(|(_, index)| *index)
    }
}

/// A cheap shared handle that captures one immutable definition and its actual owner together.
///
/// Source owners keep their definition and original reservation together. Processed owners can
/// project an actual typed acquisition once with `AsRef`; later projection changes cannot change
/// these bindings. The compiled allocation and its sharing operation remain private.
pub struct ActionMapBindings {
    definition: ActionMapDefinition,
    owner: Option<Arc<dyn Any + Send + Sync>>,
}

impl Clone for ActionMapBindings {
    fn clone(&self) -> Self {
        Self {
            definition: ActionMapDefinition {
                data: Arc::clone(&self.definition.data),
            },
            owner: self.owner.clone(),
        }
    }
}

impl fmt::Debug for ActionMapBindings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ActionMapBindings")
            .field(self.definition())
            .finish()
    }
}

impl ActionMapBindings {
    #[must_use]
    pub fn from_owner<T>(owner: Arc<T>) -> Self
    where
        T: AsRef<ActionMapDefinition> + Send + Sync + 'static,
    {
        let definition = ActionMapDefinition {
            data: Arc::clone(&owner.as_ref().as_ref().data),
        };
        Self {
            definition,
            owner: Some(owner),
        }
    }

    #[must_use]
    pub fn definition(&self) -> &ActionMapDefinition {
        &self.definition
    }

    #[must_use]
    pub fn shares_owner_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.definition.data, &other.definition.data)
            && match (&self.owner, &other.owner) {
                (Some(left), Some(right)) => Arc::ptr_eq(left, right),
                (None, None) => true,
                _ => false,
            }
    }
}

/// Bounded authoring input. Context declarations are always explicit, including `gameplay`.
#[derive(Debug)]
pub struct ActionMapBuilder {
    limits: ActionMapLimits,
    contexts: Vec<ActionContextDefinition>,
    bindings: Vec<ActionBinding>,
    payload_bytes: usize,
}

impl ActionMapBuilder {
    #[must_use]
    pub fn new(limits: ActionMapLimits) -> Self {
        Self {
            limits,
            contexts: Vec::new(),
            bindings: Vec::new(),
            payload_bytes: 0,
        }
    }

    pub fn declare_context(
        &mut self,
        context: ActionContext,
        enabled: bool,
    ) -> Result<&mut Self, ActionMapError> {
        check_limit(
            ActionMapLimitKind::Contexts,
            self.contexts.len() + 1,
            self.limits.contexts.get().min(MAX_ACTION_CONTEXTS),
        )?;
        self.check_identifier(context.as_str())?;
        if self.contexts.iter().any(|entry| entry.context == context) {
            return Err(ActionMapError::DuplicateContext(context));
        }
        let payload_bytes = self
            .payload_bytes
            .checked_add(context.as_str().len())
            .ok_or(ActionMapError::CostOverflow)?;
        self.admit(self.contexts.len() + 1, self.bindings.len(), payload_bytes)?;
        self.contexts
            .push(ActionContextDefinition { context, enabled });
        self.payload_bytes = payload_bytes;
        Ok(self)
    }

    pub fn bind(&mut self, binding: ActionBinding) -> Result<&mut Self, ActionMapError> {
        check_limit(
            ActionMapLimitKind::Bindings,
            self.bindings.len() + 1,
            self.limits.bindings.get().min(MAX_ACTION_BINDINGS),
        )?;
        self.check_identifier(binding.action.as_str())?;
        self.check_identifier(binding.context.as_str())?;
        if !self
            .contexts
            .iter()
            .any(|entry| entry.context == binding.context)
        {
            return Err(ActionMapError::UnknownContext(binding.context));
        }
        if !binding.is_transform_valid() {
            return Err(ActionMapError::InvalidTransform {
                action: binding.action,
                context: binding.context,
                input: binding.input,
                transform: binding.transform,
            });
        }
        let trigger_bytes = match &binding.transform {
            ActionTransform::Triggered { trigger, .. } => {
                let capacity = match trigger {
                    crate::ActionTrigger::Chord { modifiers } => modifiers.capacity(),
                    _ => 0,
                };
                capacity
                    .checked_mul(size_of::<InputBinding>())
                    .and_then(|bytes| bytes.checked_add(size_of::<ActionTransform>()))
                    .ok_or(ActionMapError::CostOverflow)?
            }
            _ => 0,
        };
        let extra_indices = binding.trigger().modifiers().len()
            + usize::from(matches!(
                binding.base_transform(),
                ActionTransform::Axis2d { .. }
            ));
        let payload_bytes = self
            .payload_bytes
            .checked_add(binding.action.as_str().len() + binding.context.as_str().len())
            .and_then(|bytes| bytes.checked_add(trigger_bytes))
            .and_then(|bytes| {
                bytes.checked_add(extra_indices.checked_mul(size_of::<(InputBinding, usize)>())?)
            })
            .ok_or(ActionMapError::CostOverflow)?;
        self.admit(self.contexts.len(), self.bindings.len() + 1, payload_bytes)?;

        let mut modifiers = BTreeSet::new();
        if (binding.input.is_relative() && binding.trigger().is_timed())
            || binding.trigger().modifiers().iter().any(|&input| {
                !input.is_button() || input == binding.input || !modifiers.insert(input)
            })
        {
            return Err(ActionMapError::InvalidTrigger {
                action: binding.action,
                context: binding.context,
                input: binding.input,
            });
        }
        if self.bindings.iter().any(|entry| {
            entry.action == binding.action
                && entry.context == binding.context
                && entry.input == binding.input
        }) {
            return Err(ActionMapError::DuplicateBinding {
                action: binding.action,
                context: binding.context,
                input: binding.input,
            });
        }
        if let Some(existing) = self
            .bindings
            .iter()
            .find(|entry| entry.action == binding.action && entry.context == binding.context)
        {
            let expected = existing.value_kind();
            let actual = binding.value_kind();
            if expected != actual {
                return Err(ActionMapError::InconsistentValueKind {
                    action: binding.action,
                    context: binding.context,
                    expected,
                    actual,
                });
            }
        }
        for input in binding.inputs() {
            let fanout = self
                .bindings
                .iter()
                .filter(|entry| entry.inputs().any(|other| other == input))
                .count()
                + 1;
            check_limit(
                ActionMapLimitKind::BindingsPerInput,
                fanout,
                self.limits
                    .bindings_per_input
                    .get()
                    .min(MAX_BINDINGS_PER_INPUT),
            )?;
        }
        self.bindings.push(binding);
        self.payload_bytes = payload_bytes;
        Ok(self)
    }

    /// Binds a native 2D source in the declared `gameplay` context.
    pub fn bind_axis_2d(
        &mut self,
        action: ActionId,
        source: Axis2dBinding,
    ) -> Result<&mut Self, ActionMapError> {
        self.bind_axis_2d_in(ActionContext::gameplay(), action, source)
    }

    /// Adds a complete 2D source atomically. Digital directions are individually rebindable.
    pub fn bind_axis_2d_in(
        &mut self,
        context: ActionContext,
        action: ActionId,
        source: Axis2dBinding,
    ) -> Result<&mut Self, ActionMapError> {
        let pair = |x, y, dead_zone| {
            ActionBinding::new(action.clone(), x, ActionTransform::Axis2d { y, dead_zone })
                .with_context(context.clone())
        };
        match source {
            Axis2dBinding::Gamepad { x, y, dead_zone } => self.bind(pair(
                InputBinding::GamepadAxis(x.code()),
                InputBinding::GamepadAxis(y.code()),
                dead_zone,
            )),
            Axis2dBinding::MouseMotion { x, y, dead_zone } => self.bind(pair(
                InputBinding::MouseMotionAxis(x),
                InputBinding::MouseMotionAxis(y),
                dead_zone,
            )),
            Axis2dBinding::Digital {
                left,
                right,
                down,
                up,
            } => {
                let previous = (self.bindings.len(), self.payload_bytes);
                for (input, axis, direction) in [
                    (left, MouseAxis::X, AxisDirection::Negative),
                    (right, MouseAxis::X, AxisDirection::Positive),
                    (down, MouseAxis::Y, AxisDirection::Negative),
                    (up, MouseAxis::Y, AxisDirection::Positive),
                ] {
                    let binding = ActionBinding::new(
                        action.clone(),
                        input,
                        ActionTransform::Axis2dButton { axis, direction },
                    )
                    .with_context(context.clone());
                    if let Err(error) = self.bind(binding) {
                        self.bindings.truncate(previous.0);
                        self.payload_bytes = previous.1;
                        return Err(error);
                    }
                }
                Ok(self)
            }
        }
    }

    pub fn compile(self) -> Result<ActionMapDefinition, ActionMapError> {
        let cost = self.admit(self.contexts.len(), self.bindings.len(), self.payload_bytes)?;
        let mut by_input = self
            .bindings
            .iter()
            .enumerate()
            .flat_map(|(index, binding)| binding.inputs().map(move |input| (input, index)))
            .collect::<Vec<_>>();
        by_input.sort_unstable();
        let context_slots = self
            .bindings
            .iter()
            .map(|binding| {
                self.contexts
                    .iter()
                    .position(|entry| entry.context == binding.context)
                    .expect("builder admits only declared contexts")
            })
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Ok(ActionMapDefinition {
            data: Arc::new(CompiledActionMap {
                contexts: self.contexts.into_boxed_slice(),
                bindings: self.bindings.into_boxed_slice(),
                by_input: by_input.into_boxed_slice(),
                context_slots,
                limits: self.limits,
                cost,
            }),
        })
    }

    fn check_identifier(&self, id: &str) -> Result<(), ActionMapError> {
        check_limit(
            ActionMapLimitKind::IdentifierBytes,
            id.len(),
            self.limits
                .identifier_bytes
                .get()
                .min(MAX_ACTION_IDENTIFIER_BYTES),
        )
    }

    fn admit(
        &self,
        contexts: usize,
        bindings: usize,
        payload_bytes: usize,
    ) -> Result<ActionMapCompileCost, ActionMapError> {
        // Output includes owned strings, boxed tables, indices and both shared-owner words.
        let retained = size_of::<CompiledActionMap>()
            .checked_add(size_of::<ActionMapDefinition>() + size_of::<ActionMapBindings>())
            .and_then(|bytes| bytes.checked_add(4 * size_of::<usize>()))
            .and_then(|bytes| {
                contexts
                    .checked_mul(size_of::<ActionContextDefinition>() + 2 * size_of::<usize>())
                    .and_then(|extra| bytes.checked_add(extra))
            })
            .and_then(|bytes| {
                bindings
                    .checked_mul(
                        size_of::<ActionBinding>()
                            + size_of::<(InputBinding, usize)>()
                            + size_of::<usize>()
                            + 4 * size_of::<usize>(),
                    )
                    .and_then(|extra| bytes.checked_add(extra))
            })
            .and_then(|bytes| bytes.checked_add(payload_bytes))
            .ok_or(ActionMapError::CostOverflow)?;
        // Geometric builder capacity and shrink-to-box peaks coexist with the final output.
        let work = retained
            .checked_mul(3)
            .ok_or(ActionMapError::CostOverflow)?;
        check_limit(
            ActionMapLimitKind::RetainedBytes,
            retained,
            self.limits.retained_bytes.get(),
        )?;
        check_limit(
            ActionMapLimitKind::WorkBytes,
            work,
            self.limits.work_bytes.get(),
        )?;
        Ok(ActionMapCompileCost { work, retained })
    }
}

pub(crate) fn check_limit(
    kind: ActionMapLimitKind,
    required: usize,
    limit: usize,
) -> Result<(), ActionMapError> {
    if required > limit {
        Err(ActionMapError::LimitExceeded {
            kind,
            required,
            limit,
        })
    } else {
        Ok(())
    }
}
