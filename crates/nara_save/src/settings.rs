//! Layered settings. Only authored overrides belong in a save slot.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use nara_ecs::Resource;
use nara_reflect::{Schema, SchemaValue};
use thiserror::Error;

/// Higher layers take precedence. Clearing a default override reveals the descriptor default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SettingsLayer {
    Default,
    Project,
    Platform,
    User,
    Session,
}

impl fmt::Display for SettingsLayer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, formatter)
    }
}

#[derive(Debug, Clone, PartialEq, SchemaValue)]
#[schema(crate = "nara_reflect")]
pub enum SettingValue {
    #[schema(discriminant = 1)]
    Bool(bool),
    #[schema(discriminant = 2)]
    Int(i64),
    #[schema(discriminant = 3)]
    Float(f64),
    #[schema(discriminant = 4)]
    Text(String),
    #[schema(discriminant = 5)]
    Choice(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum SettingConstraint {
    IntRange {
        min: i64,
        max: i64,
    },
    FloatRange {
        min: f64,
        max: f64,
    },
    /// Ordered from lowest to highest capability.
    AllowedChoices {
        choices: Vec<String>,
    },
    PlatformCap {
        max_choice_index: Option<usize>,
        max_int: Option<i64>,
        max_float: Option<f64>,
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct SettingDescriptor {
    pub key: String,
    pub group: String,
    pub default: SettingValue,
    pub constraints: Vec<SettingConstraint>,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SettingClampReason {
    pub constraint: String,
    pub requested: SettingValue,
    pub effective: SettingValue,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EffectiveSetting {
    pub key: String,
    pub effective: SettingValue,
    pub authored_user: Option<SettingValue>,
    pub source_layer: SettingsLayer,
    pub clamped: Option<SettingClampReason>,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum SettingsError {
    #[error("unknown settings group '{0}'")]
    UnknownGroup(String),
    #[error("settings group '{0}' is already registered")]
    DuplicateGroup(String),
    #[error("unknown setting '{0}'")]
    UnknownKey(String),
    #[error("setting '{0}' is already registered")]
    DuplicateKey(String),
    #[error("value type does not match the default for '{0}'")]
    TypeMismatch(String),
    #[error("invalid value for '{0}'")]
    InvalidValue(String),
    #[error("invalid or conflicting constraint for '{0}'")]
    InvalidConstraint(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsGroup {
    pub name: String,
}

impl SettingsGroup {
    pub fn new(name: impl Into<String>) -> Self {
        Self { name: name.into() }
    }

    pub fn graphics() -> Self {
        Self::new("graphics")
    }

    pub fn audio() -> Self {
        Self::new("audio")
    }

    pub fn locale() -> Self {
        Self::new("locale")
    }

    pub fn controls() -> Self {
        Self::new("controls")
    }

    pub fn accessibility() -> Self {
        Self::new("accessibility")
    }
}

/// A single layer of overrides, in key order, ready for a typed [`crate::SaveStore`] slot.
#[derive(Debug, Clone, Default, PartialEq, Schema)]
#[schema(crate = "nara_reflect", id = "nara.SettingsSnapshot", version = 1)]
pub struct SettingsSnapshot {
    pub values: BTreeMap<String, SettingValue>,
}

#[derive(Debug, Default, Resource)]
pub struct SettingsRegistry {
    groups: BTreeSet<String>,
    descriptors: BTreeMap<String, SettingDescriptor>,
    layers: BTreeMap<SettingsLayer, SettingsSnapshot>,
    caps: BTreeMap<String, SettingConstraint>,
}

impl SettingsRegistry {
    pub fn register_group(&mut self, group: SettingsGroup) -> Result<(), SettingsError> {
        if !self.groups.insert(group.name.clone()) {
            return Err(SettingsError::DuplicateGroup(group.name));
        }
        Ok(())
    }

    pub fn register_descriptor(
        &mut self,
        descriptor: SettingDescriptor,
    ) -> Result<(), SettingsError> {
        if !self.groups.contains(&descriptor.group) {
            return Err(SettingsError::UnknownGroup(descriptor.group));
        }
        if self.descriptors.contains_key(&descriptor.key) {
            return Err(SettingsError::DuplicateKey(descriptor.key));
        }
        descriptor.validate_constraints()?;
        descriptor.validate_value(&descriptor.default)?;
        self.descriptors.insert(descriptor.key.clone(), descriptor);
        Ok(())
    }

    pub fn descriptor(&self, key: &str) -> Result<&SettingDescriptor, SettingsError> {
        self.descriptors
            .get(key)
            .ok_or_else(|| SettingsError::UnknownKey(key.into()))
    }

    pub fn set(
        &mut self,
        layer: SettingsLayer,
        key: &str,
        value: SettingValue,
    ) -> Result<(), SettingsError> {
        self.descriptor(key)?.validate_value(&value)?;
        self.layers
            .entry(layer)
            .or_default()
            .values
            .insert(key.into(), value);
        Ok(())
    }

    pub fn clear(&mut self, layer: SettingsLayer, key: &str) -> Result<(), SettingsError> {
        self.descriptor(key)?;
        if let Some(snapshot) = self.layers.get_mut(&layer) {
            snapshot.values.remove(key);
        }
        Ok(())
    }

    pub fn set_platform_cap(
        &mut self,
        key: &str,
        cap: SettingConstraint,
    ) -> Result<(), SettingsError> {
        self.descriptor(key)?.validate_cap(&cap)?;
        self.caps.insert(key.into(), cap);
        Ok(())
    }

    pub fn clear_platform_cap(&mut self, key: &str) -> Result<(), SettingsError> {
        self.descriptor(key)?;
        self.caps.remove(key);
        Ok(())
    }

    pub fn resolve(&self, key: &str) -> Option<EffectiveSetting> {
        let descriptor = self.descriptors.get(key)?;
        let (source_layer, requested) = self
            .layers
            .iter()
            .rev()
            .find_map(|(&layer, snapshot)| snapshot.values.get(key).map(|value| (layer, value)))
            .unwrap_or((SettingsLayer::Default, &descriptor.default));
        let authored_user = self
            .layers
            .get(&SettingsLayer::User)
            .and_then(|snapshot| snapshot.values.get(key))
            .cloned();
        let clamped = descriptor.clamp(requested, self.caps.get(key));
        Some(EffectiveSetting {
            key: key.into(),
            effective: clamped
                .as_ref()
                .map_or_else(|| requested.clone(), |change| change.effective.clone()),
            authored_user,
            source_layer,
            clamped,
        })
    }

    /// Returns settings in stable key order.
    pub fn resolve_group(&self, group: &str) -> Vec<EffectiveSetting> {
        self.descriptors
            .values()
            .filter(|descriptor| descriptor.group == group)
            .filter_map(|descriptor| self.resolve(&descriptor.key))
            .collect()
    }

    pub fn snapshot_layer(&self, layer: SettingsLayer) -> SettingsSnapshot {
        self.layers.get(&layer).cloned().unwrap_or_default()
    }

    /// Replace the entire layer only after every incoming key and value passes validation.
    pub fn restore_layer(
        &mut self,
        layer: SettingsLayer,
        snapshot: SettingsSnapshot,
    ) -> Result<(), SettingsError> {
        for (key, value) in &snapshot.values {
            self.descriptor(key)?.validate_value(value)?;
        }
        self.layers.insert(layer, snapshot);
        Ok(())
    }
}

impl SettingDescriptor {
    fn choices(&self) -> Option<&[String]> {
        self.constraints
            .iter()
            .find_map(|constraint| match constraint {
                SettingConstraint::AllowedChoices { choices } => Some(choices.as_slice()),
                _ => None,
            })
    }

    fn validate_value(&self, value: &SettingValue) -> Result<(), SettingsError> {
        if std::mem::discriminant(value) != std::mem::discriminant(&self.default) {
            return Err(SettingsError::TypeMismatch(self.key.clone()));
        }
        match value {
            SettingValue::Float(number) if !number.is_finite() => {
                Err(SettingsError::InvalidValue(self.key.clone()))
            }
            SettingValue::Choice(choice)
                if self.choices().is_some_and(|list| !list.contains(choice)) =>
            {
                Err(SettingsError::InvalidValue(self.key.clone()))
            }
            _ => Ok(()),
        }
    }

    fn validate_constraints(&self) -> Result<(), SettingsError> {
        use SettingConstraint::*;
        let mut domain_defined = false;
        for constraint in &self.constraints {
            let valid = match (constraint, &self.default) {
                (PlatformCap { .. }, _) => {
                    self.validate_cap(constraint)?;
                    continue;
                }
                (IntRange { min, max }, SettingValue::Int(_)) => min <= max,
                (FloatRange { min, max }, SettingValue::Float(_)) => {
                    min.is_finite() && max.is_finite() && min <= max
                }
                (AllowedChoices { choices }, SettingValue::Choice(_)) => {
                    !choices.is_empty()
                        && choices.iter().collect::<BTreeSet<_>>().len() == choices.len()
                }
                _ => false,
            };
            if domain_defined || !valid {
                return Err(SettingsError::InvalidConstraint(self.key.clone()));
            }
            domain_defined = true;
        }
        Ok(())
    }

    fn validate_cap(&self, cap: &SettingConstraint) -> Result<(), SettingsError> {
        use SettingConstraint::*;
        let valid = match (cap, &self.default) {
            (
                PlatformCap {
                    max_choice_index: Some(index),
                    max_int: None,
                    max_float: None,
                    reason: _,
                },
                SettingValue::Choice(_),
            ) => self.choices().is_some_and(|choices| *index < choices.len()),
            (
                PlatformCap {
                    max_choice_index: None,
                    max_int: Some(limit),
                    max_float: None,
                    reason: _,
                },
                SettingValue::Int(_),
            ) => !self
                .constraints
                .iter()
                .any(|item| matches!(item, IntRange { min, .. } if limit < min)),
            (
                PlatformCap {
                    max_choice_index: None,
                    max_int: None,
                    max_float: Some(limit),
                    reason: _,
                },
                SettingValue::Float(_),
            ) => {
                limit.is_finite()
                    && !self
                        .constraints
                        .iter()
                        .any(|item| matches!(item, FloatRange { min, .. } if limit < min))
            }
            _ => false,
        };
        if !valid {
            return Err(SettingsError::InvalidConstraint(self.key.clone()));
        }
        Ok(())
    }

    fn clamp(
        &self,
        requested: &SettingValue,
        cap: Option<&SettingConstraint>,
    ) -> Option<SettingClampReason> {
        use SettingConstraint::*;
        use SettingValue::*;
        let mut effective = requested.clone();
        let mut cause = None;
        for constraint in self.constraints.iter().chain(cap) {
            let (next, name, reason) = match (constraint, &effective) {
                (IntRange { min, max }, Int(value)) if value < min || value > max => (
                    Int((*value).clamp(*min, *max)),
                    "IntRange",
                    format!("allowed range {min}..={max}"),
                ),
                (FloatRange { min, max }, Float(value)) if value < min || value > max => (
                    Float((*value).clamp(*min, *max)),
                    "FloatRange",
                    format!("allowed range {min}..={max}"),
                ),
                (
                    PlatformCap {
                        max_int: Some(max),
                        reason,
                        ..
                    },
                    Int(value),
                ) if value > max => (Int(*max), "PlatformCap", reason.clone()),
                (
                    PlatformCap {
                        max_float: Some(max),
                        reason,
                        ..
                    },
                    Float(value),
                ) if value > max => (Float(*max), "PlatformCap", reason.clone()),
                (
                    PlatformCap {
                        max_choice_index: Some(max),
                        reason,
                        ..
                    },
                    Choice(value),
                ) => {
                    let choices = self.choices()?;
                    if choices.iter().position(|choice| choice == value)? <= *max {
                        continue;
                    }
                    (Choice(choices[*max].clone()), "PlatformCap", reason.clone())
                }
                _ => continue,
            };
            effective = next;
            cause = Some((name, reason));
        }
        cause.map(|(constraint, reason)| SettingClampReason {
            constraint: constraint.into(),
            requested: requested.clone(),
            effective,
            reason,
        })
    }
}
