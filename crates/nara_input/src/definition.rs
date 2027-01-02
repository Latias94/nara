//! Finite immutable action definitions shared by code and native source files.

use crate::{
    ActionBinding, ActionContext, ActionId, ActionValueKind, BindingId, InputBinding, InputLimits,
    PausePolicy,
};
use nara_core::{ByteLimit, ItemLimit};
use std::{any::Any, fmt, sync::Arc};

mod builder;
mod error;
mod rebind;
#[cfg(feature = "serde")]
mod wire;

pub use builder::ActionMapBuilder;
pub(crate) use error::check_limit;
pub use error::{ActionMapError, ActionMapLimitKind};
pub use rebind::RebindPolicy;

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

    #[must_use]
    pub fn binding_slot(&self, id: &BindingId) -> Option<usize> {
        self.binding_slot_str(id.as_str())
    }

    pub(crate) fn binding_slot_str(&self, id: &str) -> Option<usize> {
        self.data.slots.iter().position(|slot| {
            slot.id
                .as_ref()
                .is_some_and(|slot_id| slot_id.as_str() == id)
        })
    }

    #[must_use]
    pub fn limits(&self) -> InputLimits {
        self.data.limits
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

    #[must_use]
    pub fn into_bindings(self) -> ActionMapBindings {
        ActionMapBindings {
            definition: self,
            owner: None,
        }
    }

    pub(crate) fn context_index(&self, context: &ActionContext) -> Option<usize> {
        self.context_index_str(context.as_str())
    }

    pub(crate) fn context_index_str(&self, context: &str) -> Option<usize> {
        self.data
            .contexts
            .iter()
            .position(|entry| entry.context.as_str() == context)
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

/// Keeps the original reservation alive for a definition or an admitted seat.
pub(crate) type RetentionOwner = Arc<dyn Any + Send + Sync>;

/// A cheap shared handle that captures one immutable definition and its actual owner together.
///
/// Source owners keep their definition and original reservation together. Processed owners can
/// project an actual typed acquisition once with `AsRef`; later projection changes cannot change
/// these bindings. The compiled allocation and its sharing operation remain private.
pub struct ActionMapBindings {
    definition: ActionMapDefinition,
    owner: Option<RetentionOwner>,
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
