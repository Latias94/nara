//! Rebuild immutable maps from defaults, persisted overrides or a single slot edit.

use super::{ActionMapBuilder, ActionMapDefinition, ActionMapError, BindingSlot};
use crate::{
    ActionBinding, ActionContext, ActionId, BindingOverride, InputBinding, InputLimits,
    RebindOverrideRecovery, RebindOverrides,
};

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

impl ActionMapDefinition {
    pub(crate) fn overridden(&self, index: usize) -> bool {
        let slot = &self.data.slots[index];
        !slot.active || slot.explicit_override || self.bindings()[index].input != slot.default_input
    }

    pub(crate) fn reset_action(
        &self,
        context: &ActionContext,
        action: &ActionId,
    ) -> Result<Self, ActionMapError> {
        self.rebuild(self.limits(), |_, binding, slot| {
            if &binding.context == context && &binding.action == action {
                binding.input = slot.default_input;
                slot.active = true;
                slot.explicit_override = false;
            }
        })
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
        self.rebuild(limits, |_, binding, slot| {
            let edit = slot.id.as_ref().and_then(|id| overrides.get(id));
            slot.active = edit != Some(BindingOverride::Unbound);
            slot.explicit_override = edit.is_some();
            binding.input = match edit {
                Some(BindingOverride::Input(input)) => input,
                _ => slot.default_input,
            };
        })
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
        if selected.input == input && self.is_binding_active(slot) {
            return Ok(Self {
                data: self.data.clone(),
            });
        }
        let swap = if policy == RebindPolicy::Swap {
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
        let remove_conflicts = policy == RebindPolicy::Replace;

        self.rebuild(self.limits(), |index, binding, entry| {
            if index == slot {
                binding.input = input;
                entry.active = true;
                entry.explicit_override = input != entry.default_input;
            } else if Some(index) == swap {
                entry.active = self.is_binding_active(slot);
                entry.explicit_override = true;
                binding.input = if entry.active {
                    selected.input
                } else {
                    entry.default_input
                };
            } else if remove_conflicts
                && entry.active
                && binding.input == input
                && binding.context == selected.context
            {
                binding.input = entry.default_input;
                entry.active = false;
                entry.explicit_override = true;
            }
        })
    }

    // All edits retain declaration order and pass through the same slot admission checks.
    fn rebuild(
        &self,
        limits: InputLimits,
        mut edit: impl FnMut(usize, &mut ActionBinding, &mut BindingSlot),
    ) -> Result<Self, ActionMapError> {
        let mut builder = ActionMapBuilder::new(limits);
        for context in self.contexts() {
            builder.declare_context_with_pause(
                context.context.clone(),
                context.enabled,
                context.pause_policy,
            )?;
        }
        for (index, (binding, slot)) in self.bindings().iter().zip(&self.data.slots).enumerate() {
            let mut binding = binding.clone();
            let mut slot = slot.clone();
            edit(index, &mut binding, &mut slot);
            builder.bind_slot(binding, slot)?;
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
}
