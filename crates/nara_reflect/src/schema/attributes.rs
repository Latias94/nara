use std::collections::BTreeMap;

use crate::ComponentValue;

use super::{ComponentTypeId, validate_dynamic_map, validate_schema_id};

const MAX_ATTRIBUTES: usize = 128;

pub(crate) fn validate_attributes(
    attributes: &BTreeMap<String, ComponentValue>,
) -> Result<(), String> {
    validate_count(attributes.len())?;
    for key in attributes.keys() {
        validate_key(key)?;
    }
    validate_dynamic_map(attributes, 0).map_err(|error| error.to_string())
}

fn validate_count(count: usize) -> Result<(), String> {
    if count > MAX_ATTRIBUTES {
        return Err(format!("maximum {MAX_ATTRIBUTES} attributes"));
    }
    Ok(())
}

fn validate_key(key: &str) -> Result<(), String> {
    validate_schema_id(key, ComponentTypeId::MAX_BYTES)
        .map_err(|error| format!("attribute key {key:?} {error}"))
}

#[cfg(feature = "serde")]
pub(super) fn deserialize_attributes<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, ComponentValue>, D::Error> {
    use serde::de::{DeserializeSeed, Error, MapAccess, Visitor};
    use std::{collections::btree_map::Entry, fmt};

    use crate::ComponentValueDecodeBudget;

    struct AttributeValue<'a>(&'a mut ComponentValueDecodeBudget);

    impl<'de> DeserializeSeed<'de> for AttributeValue<'_> {
        type Value = ComponentValue;

        fn deserialize<D: serde::Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Self::Value, D::Error> {
            self.0.deserialize_tagged(deserializer, 1)
        }
    }

    struct Attributes;

    impl<'de> Visitor<'de> for Attributes {
        type Value = BTreeMap<String, ComponentValue>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a map of unique schema attributes")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            validate_count(map.size_hint().unwrap_or_default()).map_err(A::Error::custom)?;
            let mut attributes = BTreeMap::new();
            let mut budget = ComponentValueDecodeBudget::default();
            budget.begin_node(0, 8)?;
            while let Some(key) =
                map.next_key_seed(budget.limited_key_seed(ComponentTypeId::MAX_BYTES))?
            {
                validate_key(&key).map_err(A::Error::custom)?;
                validate_count(attributes.len() + 1).map_err(A::Error::custom)?;
                match attributes.entry(key) {
                    Entry::Vacant(entry) => {
                        entry.insert(map.next_value_seed(AttributeValue(&mut budget))?)
                    }
                    Entry::Occupied(entry) => {
                        return Err(A::Error::custom(format_args!(
                            "duplicate schema attribute key {:?}",
                            entry.key()
                        )));
                    }
                };
            }
            Ok(attributes)
        }
    }

    deserializer.deserialize_map(Attributes)
}
