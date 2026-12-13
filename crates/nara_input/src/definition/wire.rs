use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{self, DeserializeSeed, Error, MapAccess, SeqAccess, Visitor},
};
use std::{fmt, marker::PhantomData};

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

struct Definition {
    contexts: Vec<ActionContextDefinition>,
    bindings: Vec<ActionBinding>,
    slots: Option<Vec<BindingSlot>>,
    limits: Option<Limits>,
}

struct BoundedVec<T>(usize, PhantomData<T>);

impl<T> BoundedVec<T> {
    fn new(max: usize) -> Self {
        Self(max, PhantomData)
    }
}

impl<'de, T: Deserialize<'de>> DeserializeSeed<'de> for BoundedVec<T> {
    type Value = Vec<T>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de, T: Deserialize<'de>> Visitor<'de> for BoundedVec<T> {
    type Value = Vec<T>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "a sequence of at most {} entries", self.0)
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<Self::Value, S::Error> {
        struct RejectExtra;
        impl<'de> DeserializeSeed<'de> for RejectExtra {
            type Value = ();
            fn deserialize<D: Deserializer<'de>>(self, _: D) -> Result<(), D::Error> {
                Err(D::Error::custom(
                    "action map sequence exceeds its input limit",
                ))
            }
        }
        let mut values = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(self.0).min(64));
        while values.len() < self.0 {
            let Some(value) = seq.next_element()? else {
                return Ok(values);
            };
            values.push(value);
        }
        seq.next_element_seed(RejectExtra)?;
        Ok(values)
    }
}

struct OptionalSlots(usize);
impl<'de> DeserializeSeed<'de> for OptionalSlots {
    type Value = Option<Vec<BindingSlot>>;
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_option(self)
    }
}
impl<'de> Visitor<'de> for OptionalSlots {
    type Value = Option<Vec<BindingSlot>>;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("optional binding slots")
    }
    fn visit_none<E: Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        BoundedVec::new(self.0).deserialize(d).map(Some)
    }
}

#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum Field {
    Contexts,
    Bindings,
    Slots,
    Limits,
}

struct DefinitionVisitor(InputLimits);
impl<'de> Visitor<'de> for DefinitionVisitor {
    type Value = Definition;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an action map definition")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Definition, A::Error> {
        let context_count = self.0.contexts().get().min(crate::MAX_ACTION_CONTEXTS);
        let binding_count = self.0.bindings().get().min(crate::MAX_ACTION_BINDINGS);
        let contexts = seq
            .next_element_seed(BoundedVec::new(context_count))?
            .ok_or_else(|| de::Error::invalid_length(0, &self))?;
        let bindings = seq
            .next_element_seed(BoundedVec::new(binding_count))?
            .ok_or_else(|| de::Error::invalid_length(1, &self))?;
        let slots = seq
            .next_element_seed(OptionalSlots(binding_count))?
            .flatten();
        let limits = seq.next_element()?.flatten();
        Ok(Definition {
            contexts,
            bindings,
            slots,
            limits,
        })
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Definition, A::Error> {
        let mut contexts = None;
        let mut bindings = None;
        let mut slots = None;
        let mut limits = None;
        let binding_count = self.0.bindings().get().min(crate::MAX_ACTION_BINDINGS);
        let context_count = self.0.contexts().get().min(crate::MAX_ACTION_CONTEXTS);
        while let Some(field) = map.next_key()? {
            match field {
                Field::Contexts if contexts.is_none() => {
                    contexts = Some(map.next_value_seed(BoundedVec::new(context_count))?)
                }
                Field::Bindings if bindings.is_none() => {
                    bindings = Some(map.next_value_seed(BoundedVec::new(binding_count))?)
                }
                Field::Slots if slots.is_none() => {
                    slots = Some(map.next_value_seed(OptionalSlots(binding_count))?)
                }
                Field::Limits if limits.is_none() => limits = Some(map.next_value()?),
                Field::Contexts => return Err(de::Error::duplicate_field("contexts")),
                Field::Bindings => return Err(de::Error::duplicate_field("bindings")),
                Field::Slots => return Err(de::Error::duplicate_field("slots")),
                Field::Limits => return Err(de::Error::duplicate_field("limits")),
            }
        }
        Ok(Definition {
            contexts: contexts.ok_or_else(|| de::Error::missing_field("contexts"))?,
            bindings: bindings.ok_or_else(|| de::Error::missing_field("bindings"))?,
            slots: slots.flatten(),
            limits: limits.flatten(),
        })
    }
}

impl Definition {
    fn deserialize<'de, D: Deserializer<'de>>(d: D, limits: InputLimits) -> Result<Self, D::Error> {
        d.deserialize_struct(
            "Definition",
            &["contexts", "bindings", "slots", "limits"],
            DefinitionVisitor(limits),
        )
    }

    fn compile<E: Error>(self, limits: InputLimits) -> Result<ActionMapDefinition, E> {
        let mut builder = ActionMapBuilder::new(limits);
        for context in self.contexts {
            builder
                .declare_context_with_pause(context.context, context.enabled, context.pause_policy)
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
        Definition::deserialize(deserializer, limits)?.compile(limits)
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
                    slot.id.is_some()
                        || !slot.active
                        || slot.explicit_override
                        || slot.default_input != binding.input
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
        let definition = Definition::deserialize(deserializer, InputLimits::default())?;
        let limits = match definition.limits {
            Some(limits) => limits
                .into_limits()
                .ok_or_else(|| D::Error::custom("input limits must be nonzero"))?,
            None => InputLimits::default(),
        };
        definition.compile(limits)
    }
}
