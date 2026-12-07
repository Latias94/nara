use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};

use crate::{ActionBinding, ActionContextDefinition, InputLimits};

use super::{ActionMapBuilder, ActionMapDefinition, BindingSlot, ByteLimit, ItemLimit};

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Limits {
    bindings: usize,
    contexts: usize,
    identifier_bytes: usize,
    bindings_per_input: usize,
    work_bytes: usize,
    retained_bytes: usize,
}

impl Limits {
    fn from_limits(limits: InputLimits) -> Self {
        Self {
            bindings: limits.bindings().get(),
            contexts: limits.contexts().get(),
            identifier_bytes: limits.identifier_bytes().get(),
            bindings_per_input: limits.bindings_per_input().get(),
            work_bytes: limits.work_bytes().get(),
            retained_bytes: limits.retained_bytes().get(),
        }
    }

    fn into_limits(self) -> Option<InputLimits> {
        Some(InputLimits {
            bindings: ItemLimit::new(self.bindings)?,
            contexts: ItemLimit::new(self.contexts)?,
            identifier_bytes: ByteLimit::new(self.identifier_bytes)?,
            bindings_per_input: ItemLimit::new(self.bindings_per_input)?,
            work_bytes: ByteLimit::new(self.work_bytes)?,
            retained_bytes: ByteLimit::new(self.retained_bytes)?,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Definition {
    contexts: Vec<ActionContextDefinition>,
    bindings: Vec<ActionBinding>,
    #[serde(default)]
    slots: Option<Vec<BindingSlot>>,
    #[serde(default)]
    limits: Option<Limits>,
}

impl Definition {
    fn compile<E: Error>(self, limits: InputLimits) -> Result<ActionMapDefinition, E> {
        let mut builder = ActionMapBuilder::new(limits);
        for context in self.contexts {
            builder
                .declare_context(context.context, context.enabled)
                .map_err(E::custom)?;
        }
        if let Some(slots) = self.slots {
            if self.bindings.len() != slots.len() {
                return Err(E::custom(
                    "binding slot metadata must match the binding count",
                ));
            }
            for (binding, slot) in self.bindings.into_iter().zip(slots) {
                builder.bind_slot(binding, slot).map_err(E::custom)?;
            }
        } else {
            for binding in self.bindings {
                builder.bind(binding).map_err(E::custom)?;
            }
        }
        builder.compile().map_err(E::custom)
    }
}

impl ActionMapDefinition {
    /// Loads an authored definition under the caller's admission limits, overriding any policy
    /// serialized by a previous owner.
    pub fn deserialize_with_limits<'de, D: Deserializer<'de>>(
        deserializer: D,
        limits: InputLimits,
    ) -> Result<Self, D::Error> {
        Definition::deserialize(deserializer)?.compile(limits)
    }
}

impl Serialize for ActionMapDefinition {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct DefinitionRef<'a> {
            contexts: &'a [ActionContextDefinition],
            bindings: &'a [ActionBinding],
            #[serde(skip_serializing_if = "Option::is_none")]
            slots: Option<&'a [BindingSlot]>,
            #[serde(skip_serializing_if = "Option::is_none")]
            limits: Option<Limits>,
        }

        let has_slot_metadata =
            self.bindings()
                .iter()
                .zip(self.data.slots.iter())
                .any(|(binding, slot)| {
                    slot.id.is_some() || !slot.active || slot.default_input != binding.input
                });
        DefinitionRef {
            contexts: self.contexts(),
            bindings: self.bindings(),
            slots: has_slot_metadata.then_some(self.data.slots.as_ref()),
            limits: (self.limits() != InputLimits::default())
                .then(|| Limits::from_limits(self.limits())),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ActionMapDefinition {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let definition = Definition::deserialize(deserializer)?;
        let limits = match definition.limits {
            Some(limits) => limits
                .into_limits()
                .ok_or_else(|| D::Error::custom("input limits must be nonzero"))?,
            None => InputLimits::default(),
        };
        definition.compile(limits)
    }
}
