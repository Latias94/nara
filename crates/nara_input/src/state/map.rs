use super::*;

/// Independently mutable context and mapping state for one seat. It is deliberately not cloneable
/// or serializable; immutable bindings share their actual data owner instead.
pub struct ActionMap {
    bindings: ActionMapBindings,
    pub(crate) routing: std::sync::OnceLock<Box<RoutingIndex>>,
    enabled: Box<[Option<BindingRevision>]>,
    pub(crate) generation: BindingRevision,
    pub(crate) flags_revision: BindingRevision,
    _state_owner: Option<RetentionOwner>,
}

pub(crate) struct RoutingIndex {
    pub(crate) owner: BindingRevision,
    pub(crate) epoch: BindingRevision,
    pub(crate) slots: Vec<usize>,
    pub(crate) rank: Vec<usize>,
}

impl std::fmt::Debug for ActionMap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActionMap")
            .field("bindings", &self.bindings)
            .finish_non_exhaustive()
    }
}

impl Default for ActionMap {
    fn default() -> Self {
        ActionMapBuilder::default()
            .build()
            .expect("an empty map fits the default limits")
    }
}

impl ActionMap {
    /// Compiles code-defined bindings for the default `gameplay` context.
    pub fn from_bindings(
        bindings: impl IntoIterator<Item = ActionBinding>,
    ) -> Result<Self, ActionMapError> {
        let mut builder = ActionMapBuilder::default();
        builder.declare_context(ActionContext::gameplay(), true)?;
        for binding in bindings {
            builder.bind(binding)?;
        }
        builder.build()
    }

    /// Reserve both permutations at the hard binding limit. Rebinding can
    /// never outgrow the original seat reservation, even on first lookup.
    #[must_use]
    pub const fn required_state_bytes() -> usize {
        size_of::<Self>()
            + size_of::<RoutingIndex>()
            + MAX_ACTION_CONTEXTS * size_of::<Option<BindingRevision>>()
            + 2 * crate::definition::MAX_ACTION_BINDINGS * size_of::<usize>()
    }

    pub fn new(
        bindings: ActionMapBindings,
        state_limit: ByteLimit,
    ) -> Result<Self, ActionMapError> {
        Self::create(bindings, state_limit, None)
    }

    fn create(
        bindings: ActionMapBindings,
        state_limit: ByteLimit,
        state_owner: Option<RetentionOwner>,
    ) -> Result<Self, ActionMapError> {
        check_limit(
            ActionMapLimitKind::RuntimeStateBytes,
            Self::required_state_bytes(),
            state_limit.get(),
        )?;
        let generation = next_revision();
        Ok(Self {
            routing: Default::default(),
            enabled: bindings
                .definition()
                .contexts()
                .iter()
                .map(|entry| entry.enabled.then_some(generation))
                .collect(),
            bindings,
            generation,
            flags_revision: Default::default(),
            _state_owner: state_owner,
        })
    }

    /// Consumes newly admitted state retention. Unlike bindings, the state is never shared or
    /// copied from another World; Hosts keep this original reservation until the state is dropped.
    pub fn new_with_retention_owner<T: Any + Send + Sync>(
        bindings: ActionMapBindings,
        state_limit: ByteLimit,
        owner: Arc<T>,
    ) -> Result<Self, ActionMapError> {
        Self::create(bindings, state_limit, Some(owner))
    }

    #[must_use]
    pub fn definition(&self) -> &ActionMapDefinition {
        self.bindings.definition()
    }

    #[must_use]
    pub fn bindings_handle(&self) -> ActionMapBindings {
        self.bindings.clone()
    }

    /// Installs an already compiled definition and starts a new mapping lifetime, including when
    /// the same bindings return. Existing context flags follow their names. New contexts use
    /// their declared defaults.
    pub fn replace_bindings(&mut self, bindings: ActionMapBindings) {
        let generation = next_revision();
        self.enabled = bindings
            .definition()
            .contexts()
            .iter()
            .map(
                |entry| match self.definition().context_index(&entry.context) {
                    Some(slot) => self.enabled[slot],
                    None => entry.enabled.then_some(generation),
                },
            )
            .collect();
        self.routing.take();
        self.bindings = bindings;
        self.generation = generation;
    }

    /// Compiles and installs a rebind while preserving the current context flags.
    ///
    /// See [`ActionMapDefinition::rebind`] for slot selection and conflict rules. A successful
    /// change releases the old mapping's held actions during the next input resolution.
    /// Selecting the current input leaves the active mapping and its held actions in place.
    pub fn rebind(
        &mut self,
        slot: usize,
        expected: &ActionBinding,
        input: InputBinding,
        policy: RebindPolicy,
    ) -> Result<(), ActionMapError> {
        if input == expected.input && self.definition().is_binding_active(slot) {
            self.definition().rebind_target(slot, expected)?;
            return Ok(());
        }
        let candidate = self.definition().rebind(slot, expected, input, policy)?;
        self.replace_bindings(candidate.into_bindings());
        Ok(())
    }

    pub fn disable_context(&mut self, context: &ActionContext) -> Result<bool, ActionMapError> {
        self.set_context_enabled(context, false)
    }

    pub fn enable_context(&mut self, context: &ActionContext) -> Result<bool, ActionMapError> {
        self.set_context_enabled(context, true)
    }

    pub fn set_context_enabled(
        &mut self,
        context: &ActionContext,
        enabled: bool,
    ) -> Result<bool, ActionMapError> {
        let slot = self
            .definition()
            .context_index(context)
            .ok_or_else(|| ActionMapError::UnknownContext(context.clone()))?;
        if self.enabled[slot].is_some() == enabled {
            return Ok(false);
        }
        self.flags_revision = next_revision();
        self.enabled[slot] = enabled.then_some(self.flags_revision);
        Ok(true)
    }

    #[must_use]
    pub fn is_context_enabled(&self, context: &ActionContext) -> bool {
        self.is_context_enabled_str(context.as_str())
    }

    pub(crate) fn is_context_enabled_str(&self, context: &str) -> bool {
        self.context_token_str(context).is_some()
    }

    #[must_use]
    pub fn pause_policy(&self, context: &ActionContext) -> Option<PausePolicy> {
        self.pause_policy_str(context.as_str())
    }

    pub(crate) fn pause_policy_str(&self, context: &str) -> Option<PausePolicy> {
        Some(
            self.definition().contexts()[self.definition().context_index_str(context)?]
                .pause_policy,
        )
    }

    pub(crate) fn binding_pause_policy(&self, index: usize) -> PausePolicy {
        self.definition()
            .binding_context_index(index)
            .map_or(PausePolicy::Freeze, |slot| {
                self.definition().contexts()[slot].pause_policy
            })
    }

    pub(crate) fn context_token(&self, context: &ActionContext) -> Option<BindingRevision> {
        self.context_token_str(context.as_str())
    }

    fn context_token_str(&self, context: &str) -> Option<BindingRevision> {
        self.enabled[self.definition().context_index_str(context)?]
    }

    pub(crate) fn binding_context_token(&self, index: usize) -> Option<BindingRevision> {
        self.enabled[self.definition().binding_context_index(index)?]
    }

    /// Returns all declarations in slot order, including unbound slots.
    #[must_use]
    pub fn bindings(&self) -> &[ActionBinding] {
        self.definition().bindings()
    }

    pub fn binding_indices_for_input(
        &self,
        input: InputBinding,
    ) -> impl Iterator<Item = usize> + '_ {
        self.definition().indices_for_input(input)
    }

    /// Returns a binding if the slot is active. Read [`Self::bindings`] to inspect unbound slots.
    #[must_use]
    pub fn binding_at(&self, index: usize) -> Option<&ActionBinding> {
        self.bindings()
            .get(index)
            .filter(|_| self.definition().is_binding_active(index))
    }
}
