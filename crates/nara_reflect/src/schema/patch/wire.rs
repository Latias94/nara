use super::{KeyedListPatch, MAX_KEYED_LIST_PATCH_OPS};
use crate::{ComponentFieldPath, ComponentValue};
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{DeserializeSeed, Error, MapAccess, SeqAccess, Visitor},
    ser::SerializeStruct,
};
use std::{
    collections::{BTreeMap, btree_map::Entry},
    fmt::{self, Formatter},
    marker::PhantomData,
};

const PHASES: &[&str] = &["remove", "insert", "reorder", "patch"];

impl Serialize for KeyedListPatch {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let sparse = serializer.is_human_readable();
        let present = [
            self.remove.is_empty(),
            self.insert.is_empty(),
            self.reorder.is_empty(),
            self.patch.is_empty(),
        ]
        .map(|empty| !sparse || !empty);
        let mut out = serializer
            .serialize_struct("KeyedListPatch", present.iter().filter(|&&v| v).count())?;
        if present[0] {
            out.serialize_field("remove", &self.remove)?;
        }
        if present[1] {
            out.serialize_field("insert", &self.insert)?;
        }
        if present[2] {
            out.serialize_field("reorder", &self.reorder)?;
        }
        if present[3] {
            out.serialize_field("patch", &self.patch)?;
        }
        out.end()
    }
}

impl<'de> Deserialize<'de> for KeyedListPatch {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        de.deserialize_struct("KeyedListPatch", PHASES, PatchVisitor)
    }
}

#[derive(Deserialize, Copy, Clone)]
#[serde(field_identifier, rename_all = "lowercase")]
enum Phase {
    Remove,
    Insert,
    Reorder,
    Patch,
}

struct PatchVisitor;

impl<'de> Visitor<'de> for PatchVisitor {
    type Value = KeyedListPatch;
    fn expecting(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("a keyed list patch")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut result = KeyedListPatch::default();
        let mut remaining = MAX_KEYED_LIST_PATCH_OPS;
        for (i, phase) in [Phase::Remove, Phase::Insert, Phase::Reorder, Phase::Patch]
            .into_iter()
            .enumerate()
        {
            seq.next_element_seed(PhaseSeed(phase, &mut result, &mut remaining))?
                .ok_or_else(|| A::Error::invalid_length(i, &self))?;
        }
        Ok(result)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut result = KeyedListPatch::default();
        let mut remaining = MAX_KEYED_LIST_PATCH_OPS;
        let mut seen = [false; 4];
        while let Some(phase) = map.next_key::<Phase>()? {
            if std::mem::replace(&mut seen[phase as usize], true) {
                return Err(A::Error::duplicate_field(PHASES[phase as usize]));
            }
            map.next_value_seed(PhaseSeed(phase, &mut result, &mut remaining))?;
        }
        Ok(result)
    }
}

struct PhaseSeed<'a>(Phase, &'a mut KeyedListPatch, &'a mut usize);

impl<'de> DeserializeSeed<'de> for PhaseSeed<'_> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, de: D) -> Result<(), D::Error> {
        match self.0 {
            Phase::Patch => de.deserialize_map(self),
            _ => de.deserialize_seq(self),
        }
    }
}

fn check<E: Error>(remaining: usize, hint: Option<usize>) -> Result<(), E> {
    if hint.is_some_and(|n| n > remaining) {
        Err(E::custom("keyed list patch operation limit exceeded"))
    } else {
        Ok(())
    }
}

// Charge at the start of each element, including duplicate keys that a set
// or map would collapse and entries in streams without a size hint.
struct Operation<'a, T>(&'a mut usize, PhantomData<T>);

impl<'de, T: Deserialize<'de>> DeserializeSeed<'de> for Operation<'_, T> {
    type Value = T;
    fn deserialize<D: Deserializer<'de>>(self, de: D) -> Result<T, D::Error> {
        check(*self.0, Some(1))?;
        *self.0 -= 1;
        T::deserialize(de)
    }
}

impl<'de> Visitor<'de> for PhaseSeed<'_> {
    type Value = ();
    fn expecting(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("a patch phase")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        let Self(phase, patch, remaining) = self;
        check(*remaining, seq.size_hint())?;
        match phase {
            Phase::Remove => {
                while let Some(key) = seq.next_element_seed(Operation(remaining, PhantomData))? {
                    if !patch.remove.insert(key) {
                        return Err(A::Error::custom("duplicate remove key"));
                    }
                }
            }
            Phase::Insert => {
                while let Some(op) = seq.next_element_seed(Operation(remaining, PhantomData))? {
                    patch.insert.push(op);
                }
            }
            Phase::Reorder => {
                while let Some(op) = seq.next_element_seed(Operation(remaining, PhantomData))? {
                    patch.reorder.push(op);
                }
            }
            Phase::Patch => return Err(A::Error::custom("expected patch groups")),
        }
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut groups: A) -> Result<(), A::Error> {
        if !matches!(self.0, Phase::Patch) {
            return Err(A::Error::invalid_type(serde::de::Unexpected::Map, &self));
        }
        check(*self.2, groups.size_hint())?;
        while let Some(key) = groups.next_key_seed(Operation(self.2, PhantomData))? {
            let Entry::Vacant(entry) = self.1.patch.entry(key) else {
                return Err(A::Error::custom("duplicate patch target key"));
            };
            entry.insert(groups.next_value_seed(Fields(self.2))?);
        }
        Ok(())
    }
}

struct Fields<'a>(&'a mut usize);

impl<'de> DeserializeSeed<'de> for Fields<'_> {
    type Value = BTreeMap<ComponentFieldPath, ComponentValue>;
    fn deserialize<D: Deserializer<'de>>(self, de: D) -> Result<Self::Value, D::Error> {
        de.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for Fields<'_> {
    type Value = BTreeMap<ComponentFieldPath, ComponentValue>;
    fn expecting(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("a field patch")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        // The group key already paid for the first field, even if the group is empty.
        check(*self.0, map.size_hint().map(|n| n.saturating_sub(1)))?;
        let mut result = BTreeMap::new();
        let Some((first, value)) = map.next_entry()? else {
            return Ok(result);
        };
        result.insert(first, value);
        while let Some(path) = map.next_key_seed(Operation(self.0, PhantomData))? {
            let Entry::Vacant(entry) = result.entry(path) else {
                return Err(A::Error::custom("duplicate field path"));
            };
            entry.insert(map.next_value()?);
        }
        Ok(result)
    }
}
