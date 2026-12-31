//! Finite immutable action definitions shared by code and native source files.

use std::{
    any::Any, collections::BTreeSet, convert::Infallible, error::Error, fmt, mem::size_of,
    sync::Arc,
};

use nara_core::{ByteLimit, ItemLimit};

use crate::{
    ActionBinding, ActionContext, ActionId, ActionIdError, ActionMap, ActionTransform,
    ActionValueKind, Axis2dBinding, AxisDeadZone, AxisDirection, BindingId, BindingOverride,
    GamepadAxis, GamepadButton, InputBinding, InputLimits, KeyCode, MouseAxis, MouseButton,
    PausePolicy, RadialDeadZone, RebindOverrideRecovery, RebindOverrides,
};

#[cfg(feature = "serde")]
mod wire;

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
    /// Unbind every other slot for the requested input in that context, keeping its index.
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
    InvalidActionId(ActionIdError),
    LimitExceeded {
        kind: ActionMapLimitKind,
        required: usize,
        limit: usize,
    },
    DuplicateContext(ActionContext),
    UnknownContext(ActionContext),
    DuplicateBindingId(BindingId),
    UnknownBindingId(BindingId),
    UnnamedBindingSlot(usize),
    InvalidOverrides(String),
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
            Self::InvalidActionId(error) => error.fmt(f),
            Self::LimitExceeded {
                kind,
                required,
                limit,
            } => write!(f, "action map {kind:?} requires {required}, limit {limit}"),
            Self::DuplicateContext(context) => write!(f, "duplicate action context {context}"),
            Self::UnknownContext(context) => write!(f, "undeclared action context {context}"),
            Self::DuplicateBindingId(id) => write!(f, "duplicate binding ID {id}"),
            Self::UnknownBindingId(id) => write!(f, "unknown binding ID {id}"),
            Self::UnnamedBindingSlot(slot) => {
                write!(f, "changed binding slot {slot} has no stable ID")
            }
            Self::InvalidOverrides(reason) => write!(f, "invalid binding overrides: {reason}"),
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
impl Error for ActionMapError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidActionId(error) => Some(error),
            _ => None,
        }
    }
}

impl From<ActionIdError> for ActionMapError {
    fn from(error: ActionIdError) -> Self {
        Self::InvalidActionId(error)
    }
}

impl From<Infallible> for ActionMapError {
    fn from(error: Infallible) -> Self {
        match error {}
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct ActionContextDefinition {
    pub context: ActionContext,
    pub enabled: bool,
    #[cfg_attr(feature = "serde", serde(default))]
    pub pause_policy: PausePolicy,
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
    slots: Box<[BindingSlot]>,
    by_input: Box<[(InputBinding, usize)]>,
    context_slots: Box<[usize]>,
    limits: ActionMapLimits,
    cost: ActionMapCompileCost,
}

#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
struct BindingSlot {
    id: Option<BindingId>,
    default_input: InputBinding,
    active: bool,
    #[cfg_attr(feature = "serde", serde(default))]
    explicit_override: bool,
}

impl AsRef<ActionMapDefinition> for ActionMapDefinition {
    fn as_ref(&self) -> &ActionMapDefinition {
        self
    }
}

impl ActionMapDefinition {
    #[must_use]
    pub fn contexts(&self) -> &[ActionContextDefinition] {
        &self.data.contexts
    }
    /// Slot declarations in order, including unbound slots. Use [`Self::is_binding_active`]
    /// to distinguish bound and unbound slots.
    #[must_use]
    pub fn bindings(&self) -> &[ActionBinding] {
        &self.data.bindings
    }

    #[must_use]
    pub fn is_binding_active(&self, slot: usize) -> bool {
        self.data.slots.get(slot).is_some_and(|entry| entry.active)
    }

    #[must_use]
    pub fn binding_id(&self, slot: usize) -> Option<&BindingId> {
        self.data.slots.get(slot)?.id.as_ref()
    }

    pub(crate) fn overridden(&self, index: usize) -> bool {
        let slot = &self.data.slots[index];
        !slot.active || slot.explicit_override || self.bindings()[index].input != slot.default_input
    }

    pub(crate) fn reset_action(
        &self,
        context: &ActionContext,
        action: &ActionId,
    ) -> Result<Self, ActionMapError> {
        let mut builder = self.rebuild(self.limits())?;
        for (binding, slot) in self.bindings().iter().zip(&self.data.slots) {
            let mut binding = binding.clone();
            let mut slot = slot.clone();
            if &binding.context == context && &binding.action == action {
                binding.input = slot.default_input;
                slot.active = true;
                slot.explicit_override = false;
            }
            builder.bind_slot(binding, slot)?;
        }
        builder.compile_edit()
    }

    #[must_use]
    pub fn binding_slot(&self, id: &BindingId) -> Option<usize> {
        self.data
            .slots
            .iter()
            .position(|slot| slot.id.as_ref() == Some(id))
    }

    #[must_use]
    pub fn limits(&self) -> InputLimits {
        self.data.limits
    }

    /// Captures changes from the defaults for player settings. Every changed slot must have an
    /// ID, including conflicts unbound by [`RebindPolicy::Replace`].
    pub fn rebind_overrides(&self) -> Result<RebindOverrides, ActionMapError> {
        let mut overrides = RebindOverrides::default();
        for (index, (binding, slot)) in self
            .bindings()
            .iter()
            .zip(self.data.slots.iter())
            .enumerate()
        {
            let change = if !slot.active {
                BindingOverride::Unbound
            } else if self.overridden(index) {
                BindingOverride::Input(binding.input)
            } else {
                continue;
            };
            let id = slot
                .id
                .clone()
                .ok_or(ActionMapError::UnnamedBindingSlot(index))?;
            overrides.insert(id, change)?;
        }
        Ok(overrides)
    }

    /// Applies saved overrides to this project's defaults and validates the whole result under
    /// the caller's limits. Missing overrides use the defaults. No live map changes on failure.
    pub fn compile_overrides(
        &self,
        overrides: &RebindOverrides,
        limits: InputLimits,
    ) -> Result<Self, ActionMapError> {
        for id in overrides.ids() {
            if self.binding_slot(id).is_none() {
                return Err(ActionMapError::UnknownBindingId(id.clone()));
            }
        }
        let mut builder = self.rebuild(limits)?;
        for (binding, slot) in self.bindings().iter().zip(self.data.slots.iter()) {
            let mut binding = binding.clone();
            let mut slot = slot.clone();
            let edit = slot.id.as_ref().and_then(|id| overrides.get(id));
            slot.active = edit != Some(BindingOverride::Unbound);
            slot.explicit_override = edit.is_some();
            binding.input = match edit {
                Some(BindingOverride::Input(input)) => input,
                _ => slot.default_input,
            };
            builder.bind_slot(binding, slot)?;
        }
        builder.compile_edit()
    }

    /// On a decode or admission failure, recompiles the project defaults under the same limits.
    /// The returned diagnostic lets callers report the rejected settings before installing them.
    pub fn recover_overrides(
        &self,
        overrides: Result<&RebindOverrides, ActionMapError>,
        limits: InputLimits,
    ) -> Result<RebindOverrideRecovery, ActionMapError> {
        match overrides.and_then(|overrides| self.compile_overrides(overrides, limits)) {
            Ok(definition) => Ok(RebindOverrideRecovery {
                definition,
                rejected: None,
            }),
            Err(error) => Ok(RebindOverrideRecovery {
                definition: self.compile_overrides(&RebindOverrides::default(), limits)?,
                rejected: Some(error),
            }),
        }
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
    /// Selecting the current input of an active slot produces an equivalent definition.
    /// `Replace` unbinds conflicting slots. A later rebind can activate an unbound slot again.
    pub fn rebind(
        &self,
        slot: usize,
        expected: &ActionBinding,
        input: InputBinding,
        policy: RebindPolicy,
    ) -> Result<Self, ActionMapError> {
        let selected = self.rebind_target(slot, expected)?;
        let changing_input = selected.input != input || !self.is_binding_active(slot);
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

        let mut builder = self.rebuild(self.data.limits)?;
        for (index, (binding, entry)) in self
            .bindings()
            .iter()
            .zip(self.data.slots.iter())
            .enumerate()
        {
            let mut candidate = binding.clone();
            let mut entry = entry.clone();
            if index == slot {
                candidate.input = input;
                entry.active = true;
                entry.explicit_override = input != entry.default_input;
            } else if Some(index) == swap {
                entry.active = self.is_binding_active(slot);
                entry.explicit_override = true;
                candidate.input = if entry.active {
                    selected.input
                } else {
                    entry.default_input
                };
            } else if remove_conflicts
                && entry.active
                && binding.input == input
                && binding.context == selected.context
            {
                candidate.input = entry.default_input;
                entry.active = false;
                entry.explicit_override = true;
            }
            builder.bind_slot(candidate, entry)?;
        }
        builder.compile_edit()
    }

    fn rebuild(&self, limits: InputLimits) -> Result<ActionMapBuilder, ActionMapError> {
        let mut builder = ActionMapBuilder::new(limits);
        for context in self.contexts() {
            builder.declare_context_with_pause(
                context.context.clone(),
                context.enabled,
                context.pause_policy,
            )?;
        }
        Ok(builder)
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
#[derive(Debug, Clone)]
pub struct ActionMapBuilder {
    limits: ActionMapLimits,
    contexts: Vec<ActionContextDefinition>,
    bindings: Vec<ActionBinding>,
    slots: Vec<BindingSlot>,
    payload_bytes: usize,
}

impl Default for ActionMapBuilder {
    fn default() -> Self {
        Self::new(ActionMapLimits::default())
    }
}

impl ActionMapBuilder {
    // Validate the entire edit after resolving swaps and restoring default slots.
    fn compile_edit(self) -> Result<ActionMapDefinition, ActionMapError> {
        let candidate = self.compile()?;
        crate::navigation::validate_navigation(&candidate)?;
        Ok(candidate)
    }

    #[must_use]
    pub fn new(limits: ActionMapLimits) -> Self {
        Self {
            limits,
            contexts: Vec::new(),
            bindings: Vec::new(),
            slots: Vec::new(),
            payload_bytes: 0,
        }
    }

    /// Starts with the default limits and the `gameplay` context enabled.
    #[must_use]
    pub fn gameplay() -> Self {
        let mut builder = Self::default();
        builder
            .declare_context(ActionContext::gameplay(), true)
            .expect("default action map limits admit gameplay");
        builder
    }

    pub fn declare_context(
        &mut self,
        context: ActionContext,
        enabled: bool,
    ) -> Result<&mut Self, ActionMapError> {
        self.declare_context_with_pause(context, enabled, PausePolicy::Freeze)
    }

    pub fn declare_context_with_pause(
        &mut self,
        context: ActionContext,
        enabled: bool,
        pause_policy: PausePolicy,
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
        self.contexts.push(ActionContextDefinition {
            context,
            enabled,
            pause_policy,
        });
        self.payload_bytes = payload_bytes;
        Ok(self)
    }

    /// Overrides the pause policy of a context already declared on this builder.
    pub fn set_pause_policy(
        &mut self,
        context: &ActionContext,
        policy: PausePolicy,
    ) -> Result<&mut Self, ActionMapError> {
        let entry = self
            .contexts
            .iter_mut()
            .find(|entry| &entry.context == context)
            .ok_or_else(|| ActionMapError::UnknownContext(context.clone()))?;
        entry.pause_policy = policy;
        Ok(self)
    }

    pub fn bind(&mut self, binding: ActionBinding) -> Result<&mut Self, ActionMapError> {
        self.bind_new(binding, None)
    }

    /// Binds a keyboard button in the declared `gameplay` context.
    pub fn bind_key<A: TryInto<ActionId>>(
        &mut self,
        action: A,
        key: KeyCode,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.bind_key_in(ActionContext::gameplay(), action, key)
    }

    pub fn bind_key_in<A: TryInto<ActionId>>(
        &mut self,
        context: ActionContext,
        action: A,
        key: KeyCode,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.bind(ActionBinding::key(action.try_into()?, key).with_context(context))
    }

    pub fn bind_key_axis<A: TryInto<ActionId>>(
        &mut self,
        action: A,
        key: KeyCode,
        direction: AxisDirection,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.bind(ActionBinding::key_axis(action.try_into()?, key, direction))
    }

    pub fn bind_mouse<A: TryInto<ActionId>>(
        &mut self,
        action: A,
        button: MouseButton,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.bind(ActionBinding::mouse(action.try_into()?, button))
    }

    pub fn bind_mouse_motion<A: TryInto<ActionId>>(
        &mut self,
        action: A,
        axis: MouseAxis,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.bind(ActionBinding::mouse_motion_axis(action.try_into()?, axis))
    }

    pub fn bind_mouse_wheel<A: TryInto<ActionId>>(
        &mut self,
        action: A,
        axis: MouseAxis,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.bind(ActionBinding::mouse_wheel_axis(action.try_into()?, axis))
    }

    /// Binds A/D and S/W to the X and Y components of a gameplay action.
    pub fn wasd<A: TryInto<ActionId>>(&mut self, action: A) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.wasd_in(ActionContext::gameplay(), action)
    }

    pub fn wasd_in<A: TryInto<ActionId>>(
        &mut self,
        context: ActionContext,
        action: A,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.bind_direction_keys(
            context,
            action.try_into()?,
            [KeyCode::KeyA, KeyCode::KeyD, KeyCode::KeyS, KeyCode::KeyW],
        )
    }

    /// Binds the arrow keys to the X and Y components of a gameplay action.
    pub fn arrow_keys<A: TryInto<ActionId>>(
        &mut self,
        action: A,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.arrow_keys_in(ActionContext::gameplay(), action)
    }

    pub fn arrow_keys_in<A: TryInto<ActionId>>(
        &mut self,
        context: ActionContext,
        action: A,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.bind_direction_keys(
            context,
            action.try_into()?,
            [
                KeyCode::ArrowLeft,
                KeyCode::ArrowRight,
                KeyCode::ArrowDown,
                KeyCode::ArrowUp,
            ],
        )
    }

    /// Binds the left stick as a 2D action with the default radial dead zone.
    pub fn gamepad_left_stick<A: TryInto<ActionId>>(
        &mut self,
        action: A,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.gamepad_left_stick_in(ActionContext::gameplay(), action)
    }

    pub fn gamepad_left_stick_in<A: TryInto<ActionId>>(
        &mut self,
        context: ActionContext,
        action: A,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.bind_axis_2d_in(
            context,
            action,
            Axis2dBinding::Gamepad {
                x: GamepadAxis::LeftStickX,
                y: GamepadAxis::LeftStickY,
                dead_zone: RadialDeadZone::default(),
            },
        )
    }

    /// Binds the right stick as a 2D action with the default radial dead zone.
    pub fn gamepad_right_stick<A: TryInto<ActionId>>(
        &mut self,
        action: A,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.gamepad_right_stick_in(ActionContext::gameplay(), action)
    }

    pub fn gamepad_right_stick_in<A: TryInto<ActionId>>(
        &mut self,
        context: ActionContext,
        action: A,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.bind_axis_2d_in(
            context,
            action,
            Axis2dBinding::Gamepad {
                x: GamepadAxis::RightStickX,
                y: GamepadAxis::RightStickY,
                dead_zone: RadialDeadZone::default(),
            },
        )
    }

    /// Binds standard D-pad buttons as a 2D action, with right and up positive.
    pub fn gamepad_dpad<A: TryInto<ActionId>>(
        &mut self,
        action: A,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.gamepad_dpad_in(ActionContext::gameplay(), action)
    }

    pub fn gamepad_dpad_in<A: TryInto<ActionId>>(
        &mut self,
        context: ActionContext,
        action: A,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        let button = |button: GamepadButton| InputBinding::GamepadButton(button.code());
        self.bind_axis_2d_in(
            context,
            action,
            Axis2dBinding::Digital {
                left: button(GamepadButton::DPadLeft),
                right: button(GamepadButton::DPadRight),
                down: button(GamepadButton::DPadDown),
                up: button(GamepadButton::DPadUp),
            },
        )
    }

    pub fn bind_gamepad_button<A: TryInto<ActionId>>(
        &mut self,
        action: A,
        button: GamepadButton,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.bind_gamepad_button_in(ActionContext::gameplay(), action, button)
    }

    pub fn bind_gamepad_button_in<A: TryInto<ActionId>>(
        &mut self,
        context: ActionContext,
        action: A,
        button: GamepadButton,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.bind(ActionBinding::gamepad_button(action.try_into()?, button).with_context(context))
    }

    pub fn bind_gamepad_axis<A: TryInto<ActionId>>(
        &mut self,
        action: A,
        axis: GamepadAxis,
        dead_zone: AxisDeadZone,
        inverted: bool,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.bind_gamepad_axis_in(ActionContext::gameplay(), action, axis, dead_zone, inverted)
    }

    pub fn bind_gamepad_axis_in<A: TryInto<ActionId>>(
        &mut self,
        context: ActionContext,
        action: A,
        axis: GamepadAxis,
        dead_zone: AxisDeadZone,
        inverted: bool,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.bind(
            ActionBinding::gamepad_axis(action.try_into()?, axis, dead_zone, inverted)
                .with_context(context),
        )
    }

    fn bind_direction_keys(
        &mut self,
        context: ActionContext,
        action: ActionId,
        [left, right, down, up]: [KeyCode; 4],
    ) -> Result<&mut Self, ActionMapError> {
        self.bind_axis_2d_in(
            context,
            action,
            Axis2dBinding::Digital {
                left: InputBinding::Key(left),
                right: InputBinding::Key(right),
                down: InputBinding::Key(down),
                up: InputBinding::Key(up),
            },
        )
    }

    /// Declares a binding with an author-chosen ID that survives changes to order or default keys.
    pub fn bind_with_id(
        &mut self,
        id: BindingId,
        binding: ActionBinding,
    ) -> Result<&mut Self, ActionMapError> {
        self.bind_new(binding, Some(id))
    }

    fn bind_new(
        &mut self,
        binding: ActionBinding,
        id: Option<BindingId>,
    ) -> Result<&mut Self, ActionMapError> {
        let default_input = binding.input;
        self.bind_slot(
            binding,
            BindingSlot {
                id,
                default_input,
                active: true,
                explicit_override: false,
            },
        )
    }

    fn bind_slot(
        &mut self,
        binding: ActionBinding,
        slot: BindingSlot,
    ) -> Result<&mut Self, ActionMapError> {
        check_limit(
            ActionMapLimitKind::Bindings,
            self.bindings.len() + 1,
            self.limits.bindings.get().min(MAX_ACTION_BINDINGS),
        )?;
        self.check_identifier(binding.action.as_str())?;
        self.check_identifier(binding.context.as_str())?;
        if let Some(id) = &slot.id {
            self.check_identifier(id.as_str())?;
            if self.slots.iter().any(|entry| entry.id.as_ref() == Some(id)) {
                return Err(ActionMapError::DuplicateBindingId(id.clone()));
            }
        }
        if !self
            .contexts
            .iter()
            .any(|entry| entry.context == binding.context)
        {
            return Err(ActionMapError::UnknownContext(binding.context));
        }
        let mut default = binding.clone();
        default.input = slot.default_input;
        if !default.is_transform_valid() {
            return Err(ActionMapError::InvalidTransform {
                action: default.action,
                context: default.context,
                input: default.input,
                transform: default.transform,
            });
        }
        if (default.input.is_relative() && default.trigger().is_timed())
            || default.trigger().modifiers().contains(&default.input)
        {
            return Err(ActionMapError::InvalidTrigger {
                action: default.action,
                context: default.context,
                input: default.input,
            });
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
            .and_then(|bytes| bytes.checked_add(slot.id.as_ref().map_or(0, |id| id.as_str().len())))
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
        if slot.active
            && self
                .bindings
                .iter()
                .zip(&self.slots)
                .any(|(entry, declared)| {
                    declared.active
                        && entry.action == binding.action
                        && entry.context == binding.context
                        && entry.input == binding.input
                })
        {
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
        if slot.active {
            for input in binding.inputs() {
                let fanout = self
                    .bindings
                    .iter()
                    .zip(&self.slots)
                    .filter(|(entry, slot)| {
                        slot.active && entry.inputs().any(|other| other == input)
                    })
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
        }
        self.bindings.push(binding);
        self.slots.push(slot);
        self.payload_bytes = payload_bytes;
        Ok(self)
    }

    /// Binds a native 2D source in the declared `gameplay` context.
    pub fn bind_axis_2d<A: TryInto<ActionId>>(
        &mut self,
        action: A,
        source: Axis2dBinding,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.bind_axis_2d_in(ActionContext::gameplay(), action, source)
    }

    /// Adds a complete 2D source atomically. Digital directions are individually rebindable.
    pub fn bind_axis_2d_in<A: TryInto<ActionId>>(
        &mut self,
        context: ActionContext,
        action: A,
        source: Axis2dBinding,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        let action = action.try_into()?;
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
                        self.slots.truncate(previous.0);
                        self.payload_bytes = previous.1;
                        return Err(error);
                    }
                }
                Ok(self)
            }
        }
    }

    /// Compiles the bindings and builds a live map for one input seat.
    pub fn build(&self) -> Result<ActionMap, ActionMapError> {
        let state_limit = ByteLimit::new(ActionMap::required_state_bytes())
            .expect("the state allowance is nonzero");
        ActionMap::new(self.clone().compile()?.into_bindings(), state_limit)
    }

    pub fn compile(self) -> Result<ActionMapDefinition, ActionMapError> {
        let cost = self.admit(self.contexts.len(), self.bindings.len(), self.payload_bytes)?;
        let mut by_input = self
            .bindings
            .iter()
            .enumerate()
            .filter(|(index, _)| self.slots[*index].active)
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
                slots: self.slots.into_boxed_slice(),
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
                            + size_of::<BindingSlot>()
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
