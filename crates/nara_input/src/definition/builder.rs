//! Admit complete binding slots before publishing indexed, immutable definitions.

use super::{
    ActionContextDefinition, ActionMapBindings, ActionMapCompileCost, ActionMapDefinition,
    ActionMapError, ActionMapLimitKind, ActionMapLimits, BindingSlot, CompiledActionMap,
    MAX_ACTION_BINDINGS, MAX_ACTION_CONTEXTS, MAX_ACTION_IDENTIFIER_BYTES, MAX_BINDINGS_PER_INPUT,
    check_limit,
};
use crate::{
    ActionBinding, ActionContext, ActionMap, ActionTransform, BindingId, InputBinding, PausePolicy,
};
use nara_core::ByteLimit;
use std::{collections::BTreeSet, mem::size_of, sync::Arc};

mod shortcuts;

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
    pub(super) fn compile_edit(self) -> Result<ActionMapDefinition, ActionMapError> {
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

    pub(super) fn bind_slot(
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
        if !binding.is_transform_valid_for(slot.default_input) {
            return Err(ActionMapError::InvalidTransform {
                action: binding.action,
                context: binding.context,
                input: slot.default_input,
                transform: binding.transform,
            });
        }
        if (slot.default_input.is_relative() && binding.trigger().is_timed())
            || binding.trigger().modifiers().contains(&slot.default_input)
        {
            return Err(ActionMapError::InvalidTrigger {
                action: binding.action,
                context: binding.context,
                input: slot.default_input,
            });
        }
        if binding.input != slot.default_input && !binding.is_transform_valid_for(binding.input) {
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
