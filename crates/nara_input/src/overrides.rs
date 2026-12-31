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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverrideRejection {
    UnknownBinding,
    DuplicateBinding,
    InvalidEncoding,
    InvalidControl,
    IncompatibleTransform,
    Conflict,
    RequiredActionUnbound,
    LimitExceeded,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RejectedInputSetting {
    pub binding_id: Option<BindingId>,
    pub reason: OverrideRejection,
}
#[derive(Debug)]
pub struct InputSettingsRecovery {
    pub model: crate::InputSettingsModel,
    pub accepted: Vec<BindingId>,
    pub rejected: Vec<RejectedInputSetting>,
    pub calibration_rejected: bool,
}
impl crate::InputSettingsModel {
    pub fn recover_overrides(
        defaults: &ActionMapDefinition,
        mut saved: crate::InputSettingsOverrides,
    ) -> Result<InputSettingsRecovery, ActionMapError> {
        let entries = std::mem::take(&mut saved.bindings).0.into_iter().map(Ok);
        Self::recover_entries(defaults, saved, entries)
    }
    /// Recover independently framed records. The envelope supplies seat and calibration only.
    pub fn recover_entries(
        defaults: &ActionMapDefinition,
        mut envelope: crate::InputSettingsOverrides,
        entries: impl IntoIterator<Item = Result<(BindingId, BindingOverride), RejectedInputSetting>>,
    ) -> Result<InputSettingsRecovery, ActionMapError> {
        use OverrideRejection::*;
        let mut rejected = Vec::new();
        let mut accepted = Vec::new();
        let mut edits = BTreeMap::new();
        for (index, entry) in entries.into_iter().enumerate() {
            if index >= MAX_ACTION_BINDINGS {
                rejected.push(RejectedInputSetting {
                    binding_id: None,
                    reason: LimitExceeded,
                });
                break;
            }
            let (id, edit) = match entry {
                Ok(v) => v,
                Err(e) => {
                    rejected.push(e);
                    continue;
                }
            };
            let Some(slot) = defaults.binding_slot(&id) else {
                rejected.push(RejectedInputSetting {
                    binding_id: Some(id),
                    reason: UnknownBinding,
                });
                continue;
            };
            if edits.insert(slot, Some((id.clone(), edit))).is_some() {
                edits.insert(slot, None);
                rejected.push(RejectedInputSetting {
                    binding_id: Some(id),
                    reason: DuplicateBinding,
                });
            }
        }
        let base = defaults.compile_overrides(&RebindOverrides::default(), defaults.limits())?;
        let mut groups = BTreeMap::<_, Vec<usize>>::new();
        let mut valid = BTreeMap::new();
        for (slot, entry) in edits {
            let Some((id, edit)) = entry else {
                continue;
            };
            let b = &base.bindings()[slot];
            if let BindingOverride::Input(input) = edit {
                let mut test = b.clone();
                test.input = input;
                let invalid = match input {
                    InputBinding::GamepadButton(c) => crate::GamepadButton::from_code(c).is_none(),
                    InputBinding::GamepadAxis(c) => crate::GamepadAxis::from_code(c).is_none(),
                    _ => false,
                };
                if invalid || !test.is_transform_valid() {
                    rejected.push(RejectedInputSetting {
                        binding_id: Some(id),
                        reason: if invalid {
                            InvalidControl
                        } else {
                            IncompatibleTransform
                        },
                    });
                    continue;
                }
                groups.entry((&b.context, input)).or_default().push(slot);
            }
            groups.entry((&b.context, b.input)).or_default().push(slot);
            valid.insert(slot, (id, edit));
        }
        // Traverse connected components of the old and new physical controls. A cycle
        // is admitted by a single strict compilation, never by sequential replacement.
        envelope.bindings = RebindOverrides::default();
        while let Some((&slot, _)) = valid.first_key_value() {
            let mut queue = vec![slot];
            let mut component = Vec::new();
            let mut candidate = envelope.bindings.clone();
            while let Some(index) = queue.pop() {
                let Some((id, edit)) = valid.remove(&index) else {
                    continue;
                };
                let b = &base.bindings()[index];
                let new = match edit {
                    BindingOverride::Input(input) => input,
                    _ => b.input,
                };
                for input in [b.input, new] {
                    if let Some(related) = groups.remove(&(&b.context, input)) {
                        queue.extend(related);
                    }
                }
                candidate.insert(id.clone(), edit)?;
                component.push((index, id));
            }
            let check = base
                .compile_overrides(&candidate, base.limits())
                .map_err(|e| match e {
                    ActionMapError::LimitExceeded { .. } | ActionMapError::CostOverflow => {
                        LimitExceeded
                    }
                    ActionMapError::InvalidTransform { .. }
                    | ActionMapError::InvalidTrigger { .. } => IncompatibleTransform,
                    ActionMapError::InvalidOverrides(_) => RequiredActionUnbound,
                    _ => Conflict,
                })
                .and_then(|d| {
                    for &(i, _) in &component {
                        if !d.is_binding_active(i) {
                            continue;
                        }
                        let b = &d.bindings()[i];
                        if d.affected_by_input(b.input).any(|j| {
                            i != j
                                && d.bindings()[j].context == b.context
                                && d.bindings()[j].trigger() == b.trigger()
                                && base.bindings()[i].input != base.bindings()[j].input
                        }) {
                            return Err(Conflict);
                        }
                    }
                    Ok(())
                });
            match check {
                Ok(()) => {
                    envelope.bindings = candidate;
                    accepted.extend(component.into_iter().map(|(_, id)| id));
                }
                Err(reason) => {
                    rejected.extend(component.into_iter().map(|(_, id)| RejectedInputSetting {
                        binding_id: Some(id),
                        reason,
                    }))
                }
            }
        }
        let mut calibration_rejected = false;
        if let Some(mut profile) = envelope.calibration {
            use crate::CalibrationScope::*;
            let bad_pointer = profile.pointer.validate().is_err();
            let pointer = std::mem::take(&mut profile.pointer);
            let bad_gamepad = profile.validated().is_err();
            let pointer_ok = !bad_pointer && envelope.calibration_scope != Gamepad;
            let gamepad_ok = !bad_gamepad && envelope.calibration_scope != Pointer;
            calibration_rejected = (bad_pointer && envelope.calibration_scope != Gamepad)
                || (bad_gamepad && envelope.calibration_scope != Pointer);
            if !gamepad_ok {
                profile = Default::default();
            }
            if pointer_ok {
                profile.pointer = pointer;
            }
            envelope.calibration_scope = match (pointer_ok, gamepad_ok) {
                (true, false) => Pointer,
                (false, true) => Gamepad,
                _ => Both,
            };
            envelope.calibration = (pointer_ok || gamepad_ok).then_some(profile);
        }
        accepted.sort();
        Ok(InputSettingsRecovery {
            model: Self::from_overrides(defaults, envelope)?,
            accepted,
            rejected,
            calibration_rejected,
        })
    }
}
