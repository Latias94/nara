use std::collections::BTreeMap;

use crate::{
    ActionMapDefinition, ActionMapError, ActionMapLimitKind, BindingId, InputBinding,
    MAX_ACTION_BINDINGS, definition::check_limit,
};

/// A player's change to a named binding. An absent entry uses the project default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum BindingOverride {
    Input(InputBinding),
    Unbound,
}

/// Sparse player settings keyed by stable binding ID, with no embedded admission policy.
/// Apply them to a project definition with [`ActionMapDefinition::compile_overrides`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize), serde(transparent))]
pub struct RebindOverrides(BTreeMap<BindingId, BindingOverride>);

impl RebindOverrides {
    #[must_use]
    pub fn get(&self, id: &BindingId) -> Option<BindingOverride> {
        self.0.get(id).copied()
    }

    pub fn insert(
        &mut self,
        id: BindingId,
        binding: BindingOverride,
    ) -> Result<Option<BindingOverride>, ActionMapError> {
        let required = self.0.len() + usize::from(!self.0.contains_key(&id));
        check_limit(ActionMapLimitKind::Bindings, required, MAX_ACTION_BINDINGS)?;
        Ok(self.0.insert(id, binding))
    }

    pub fn remove(&mut self, id: &BindingId) -> Option<BindingOverride> {
        self.0.remove(id)
    }

    pub(crate) fn ids(&self) -> impl Iterator<Item = &BindingId> {
        self.0.keys()
    }
}

/// A compiled definition ready to install and the error that caused a fallback, if any.
#[derive(Debug)]
pub struct RebindOverrideRecovery {
    pub definition: ActionMapDefinition,
    pub rejected: Option<ActionMapError>,
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for RebindOverrides {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::{Error, MapAccess, Visitor};

        struct Overrides;

        impl<'de> Visitor<'de> for Overrides {
            type Value = RebindOverrides;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("binding overrides keyed by unique binding IDs")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut overrides = RebindOverrides::default();
                while let Some(id) = map.next_key::<BindingId>()? {
                    if overrides.get(&id).is_some() {
                        return Err(M::Error::custom(ActionMapError::DuplicateBindingId(id)));
                    }
                    check_limit(
                        ActionMapLimitKind::Bindings,
                        overrides.0.len() + 1,
                        MAX_ACTION_BINDINGS,
                    )
                    .map_err(M::Error::custom)?;
                    overrides.0.insert(id, map.next_value()?);
                }
                Ok(overrides)
            }
        }

        deserializer.deserialize_map(Overrides)
    }
}
