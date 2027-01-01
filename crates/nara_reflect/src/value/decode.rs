use std::fmt;

use serde::{
    Deserializer,
    de::{self, DeserializeSeed, Visitor},
};

#[cfg(any(feature = "serde", feature = "postcard"))]
use super::ComponentValue;
use crate::{ComponentShapeError, ComponentShapeErrorKind, schema::ShapeBudget};

const GENERIC_DEPTH_LIMIT: usize = 64;

/// A shared decoding budget for the nodes, payload bytes, and depth of one dynamic value tree.
/// Use a fresh budget for each dynamic field and pass it through every recursively decoded node.
#[derive(Default)]
pub struct ComponentValueDecodeBudget {
    usage: ShapeBudget,
    standalone: bool,
}

impl ComponentValueDecodeBudget {
    // Standalone wire values allow 64 levels. Schema fields retain their stricter
    // field-relative depth limit. Both paths charge every node and payload byte.
    pub(super) fn standalone() -> Self {
        Self {
            standalone: true,
            ..Self::default()
        }
    }

    /// Accounts for a node at its field-relative depth before decoding its contents.
    pub fn begin_node<E: de::Error>(&mut self, depth: usize, bytes: usize) -> Result<(), E> {
        self.check_depth(depth)?;
        self.usage.charge_node(bytes).map_err(budget_error)
    }

    /// Checks a container's depth even when its representation uses a tagged payload.
    pub fn check_depth<E: de::Error>(&self, depth: usize) -> Result<(), E> {
        if !self.standalone {
            return ShapeBudget::check_depth(depth).map_err(budget_error);
        }
        if depth >= GENERIC_DEPTH_LIMIT {
            return Err(budget_error(ComponentShapeErrorKind::DepthLimit));
        }
        Ok(())
    }

    /// Checks the advertised minimum number of children before allocating a collection.
    pub fn check_children<E: de::Error>(&self, count: Option<usize>) -> Result<(), E> {
        if let Some(count) = count {
            self.usage.check_nodes(count).map_err(budget_error)?;
        }
        Ok(())
    }

    // Only standalone tagged lists can carry runtime primitive vectors. Dynamic schema
    // fields and all structural nodes retain the ordinary shared node limit.
    pub(super) fn check_list<E: de::Error>(&self, count: Option<usize>) -> Result<(), E> {
        if !self.standalone {
            return self.check_children(count);
        }
        if let Some(count) = count {
            check_wire_bytes(list_bytes(count)).map_err(E::custom)?;
        }
        Ok(())
    }

    pub(super) fn list_item<E: de::Error>(&mut self, value: &ComponentValue) -> Result<(), E> {
        if !self.standalone {
            return Ok(());
        }
        let payload = match value {
            ComponentValue::Bool(_)
            | ComponentValue::U64(_)
            | ComponentValue::I64(_)
            | ComponentValue::F64(_) => 8,
            ComponentValue::AssetReference(_) | ComponentValue::EntityReference(_) => 16,
            _ => return Ok(()),
        };
        self.usage
            .account_scalar_slot(payload)
            .map_err(budget_error)
    }

    pub(super) fn check_bytes<E: de::Error>(&self, bytes: usize) -> Result<(), E> {
        self.usage.check_bytes(bytes).map_err(budget_error)
    }

    pub(super) fn add_bytes<E: de::Error>(&mut self, bytes: usize) -> Result<(), E> {
        self.usage.add_bytes(bytes).map_err(budget_error)
    }

    /// Decodes a string map key and charges its length before copying it into the tree.
    pub fn key_seed<'a, 'de>(
        &'a mut self,
    ) -> impl DeserializeSeed<'de, Value = String> + use<'a, 'de> {
        self.limited_key_seed(usize::MAX)
    }

    pub(crate) fn limited_key_seed<'a, 'de>(
        &'a mut self,
        max_len: usize,
    ) -> impl DeserializeSeed<'de, Value = String> + use<'a, 'de> {
        TextSeed::Key(self, max_len)
    }

    /// Decodes one tagged [`ComponentValue`] using the remaining budget.
    #[cfg(any(feature = "serde", feature = "postcard"))]
    pub fn deserialize_tagged<'de, D: Deserializer<'de>>(
        &mut self,
        deserializer: D,
        depth: usize,
    ) -> Result<ComponentValue, D::Error> {
        if deserializer.is_human_readable() {
            #[cfg(feature = "serde")]
            return super::wire::deserialize_bounded(deserializer, depth, self);
            #[cfg(not(feature = "serde"))]
            return Err(de::Error::custom(
                "enable the serde feature for human-readable component values",
            ));
        }
        #[cfg(feature = "postcard")]
        return super::binary_wire::deserialize_bounded(deserializer, depth, self);
        #[cfg(not(feature = "postcard"))]
        Err(de::Error::custom(
            "enable the postcard feature for binary component values",
        ))
    }
}

// A tagged list has an eight-byte container charge in both codecs. Primitive
// elements occupy full ComponentValue slots, even when the wire uses varints.
pub(super) fn list_bytes(count: usize) -> usize {
    count
        .saturating_mul(size_of::<ComponentValue>())
        .saturating_add(8)
}

pub(super) fn check_wire_bytes(bytes: usize) -> Result<(), ComponentShapeError> {
    ShapeBudget::default()
        .check_bytes(bytes)
        .map_err(|kind| ComponentShapeError {
            path: Default::default(),
            kind,
        })
}

pub(super) fn budget_error<E: de::Error>(kind: ComponentShapeErrorKind) -> E {
    E::custom(ComponentShapeError {
        path: Default::default(),
        kind,
    })
}

pub(super) enum TextSeed<'a> {
    Key(&'a mut ComponentValueDecodeBudget, usize),
    #[cfg(feature = "postcard")]
    String(&'a mut ComponentValueDecodeBudget),
    #[cfg(feature = "serde")]
    Tag,
}

impl<'de> DeserializeSeed<'de> for TextSeed<'_> {
    type Value = String;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<String, D::Error> {
        if deserializer.is_human_readable() {
            deserializer.deserialize_any(self)
        } else {
            deserializer.deserialize_str(self)
        }
    }
}

impl<'de> Visitor<'de> for TextSeed<'_> {
    type Value = String;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a string")
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<String, E> {
        self.check(value.len())?;
        Ok(value.to_owned())
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<String, E> {
        self.check(value.len())?;
        Ok(value)
    }

    fn visit_bytes<E: de::Error>(self, value: &[u8]) -> Result<String, E> {
        self.visit_str(std::str::from_utf8(value).map_err(E::custom)?)
    }

    fn visit_byte_buf<E: de::Error>(self, value: Vec<u8>) -> Result<String, E> {
        self.visit_string(String::from_utf8(value).map_err(E::custom)?)
    }
}

impl TextSeed<'_> {
    fn check<E: de::Error>(self, len: usize) -> Result<(), E> {
        match self {
            Self::Key(budget, max_len) => {
                budget.check_children(Some(1))?;
                if len > max_len {
                    return Err(E::custom("schema attribute key exceeds maximum length"));
                }
                budget.add_bytes(len)
            }
            #[cfg(feature = "postcard")]
            Self::String(budget) => budget.add_bytes(len),
            #[cfg(feature = "serde")]
            Self::Tag if len > 16 => Err(E::custom("unknown component value type")),
            #[cfg(feature = "serde")]
            Self::Tag => Ok(()),
        }
    }
}
