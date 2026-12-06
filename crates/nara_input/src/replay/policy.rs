use std::collections::BTreeMap;

use super::sample::valid_label;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
pub enum ReplayVerificationTier {
    #[default]
    BitExact,
    CrossIsaTolerance,
}

/// Absolute component tolerances in each quantity's recorded units. Names select quantities
/// and can require a specific unit. Unconfigured quantities require an explicit default.
#[derive(Debug, Default, Clone, PartialEq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(try_from = "PolicyWire")
)]
pub struct ReplayTolerancePolicy {
    default: Option<f64>,
    quantities: BTreeMap<String, QuantityTolerance>,
    event_tick_window: u32,
    allow_empty_observations: bool,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
struct QuantityTolerance {
    #[cfg_attr(
        feature = "serde",
        serde(default, deserialize_with = "deserialize_unit")
    )]
    unit: Option<String>,
    absolute: f64,
}

#[cfg(feature = "serde")]
#[derive(Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct PolicyWire {
    default: Option<f64>,
    #[serde(deserialize_with = "deserialize_quantities")]
    quantities: BTreeMap<String, QuantityTolerance>,
    event_tick_window: u32,
    allow_empty_observations: bool,
}

#[cfg(feature = "serde")]
impl TryFrom<PolicyWire> for ReplayTolerancePolicy {
    type Error = ReplayToleranceError;

    fn try_from(wire: PolicyWire) -> Result<Self, Self::Error> {
        let mut policy = Self {
            quantities: wire.quantities,
            allow_empty_observations: wire.allow_empty_observations,
            ..Self::default()
        };
        if let Some(default) = wire.default {
            policy.set_default(default)?;
        }
        policy.set_event_tick_window(wire.event_tick_window)?;
        Ok(policy)
    }
}

#[cfg(feature = "serde")]
#[derive(serde::Deserialize)]
struct QuantityLabel(#[serde(deserialize_with = "super::sample::deserialize_label")] String);

#[cfg(feature = "serde")]
fn deserialize_unit<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    use serde::Deserialize;
    Option::<QuantityLabel>::deserialize(deserializer).map(|label| label.map(|label| label.0))
}

#[cfg(feature = "serde")]
fn deserialize_quantities<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, QuantityTolerance>, D::Error> {
    use serde::de::{self, MapAccess, Visitor};

    struct Quantities;

    impl<'de> Visitor<'de> for Quantities {
        type Value = BTreeMap<String, QuantityTolerance>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a bounded map of replay quantity tolerances")
        }

        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let mut policy = ReplayTolerancePolicy::default();
            while policy.quantities.len() < ReplayTolerancePolicy::MAX_QUANTITIES {
                let Some(QuantityLabel(name)) = map.next_key()? else {
                    return Ok(policy.quantities);
                };
                if policy.quantities.contains_key(&name) {
                    return Err(de::Error::custom(ReplayToleranceError::DuplicateQuantity));
                }
                let QuantityTolerance { unit, absolute } = map.next_value()?;
                policy
                    .add_quantity(name, unit, absolute)
                    .map_err(de::Error::custom)?;
            }
            map.next_key_seed(super::bounded::RejectExtra("too many quantity tolerances"))?;
            Ok(policy.quantities)
        }
    }

    deserializer.deserialize_map(Quantities)
}

impl ReplayTolerancePolicy {
    pub const MAX_EVENT_TICK_WINDOW: u32 = 1024;
    const MAX_QUANTITIES: usize = 128;

    pub fn set_default(&mut self, absolute: f64) -> Result<(), ReplayToleranceError> {
        validate_absolute(absolute)?;
        self.default = Some(absolute);
        Ok(())
    }

    pub fn add_quantity(
        &mut self,
        name: String,
        unit: Option<String>,
        absolute: f64,
    ) -> Result<(), ReplayToleranceError> {
        validate_absolute(absolute)?;
        if !valid_label(&name) || unit.as_deref().is_some_and(|unit| !valid_label(unit)) {
            return Err(ReplayToleranceError::InvalidLabel);
        }
        if self.quantities.contains_key(&name) {
            return Err(ReplayToleranceError::DuplicateQuantity);
        }
        if self.quantities.len() == Self::MAX_QUANTITIES {
            return Err(ReplayToleranceError::Limit);
        }
        self.quantities
            .insert(name, QuantityTolerance { unit, absolute });
        Ok(())
    }

    /// Matches complete event streams in sequence, allowing each paired event to shift by this
    /// many ticks. A window of zero requires the original tick for every event.
    pub fn set_event_tick_window(&mut self, ticks: u32) -> Result<(), ReplayToleranceError> {
        if ticks > Self::MAX_EVENT_TICK_WINDOW {
            return Err(ReplayToleranceError::EventWindow);
        }
        self.event_tick_window = ticks;
        Ok(())
    }

    #[must_use]
    pub const fn event_tick_window(&self) -> u32 {
        self.event_tick_window
    }

    /// Allows different digests when all paired samples contain zero quantities and events.
    /// Explicitly required quantities and the presence of samples are still checked.
    pub fn set_allow_empty_observations(&mut self, allow: bool) {
        self.allow_empty_observations = allow;
    }

    #[must_use]
    pub const fn allows_empty_observations(&self) -> bool {
        self.allow_empty_observations
    }

    pub(super) fn required_quantities(&self) -> impl Iterator<Item = (&str, Option<&str>)> {
        self.quantities
            .iter()
            .map(|(name, rule)| (name.as_str(), rule.unit.as_deref()))
    }

    #[must_use]
    pub fn absolute_for(&self, name: &str, unit: &str) -> Option<f64> {
        match self.quantities.get(name) {
            Some(tolerance)
                if tolerance
                    .unit
                    .as_deref()
                    .is_none_or(|required| required == unit) =>
            {
                Some(tolerance.absolute)
            }
            Some(_) => None,
            None => self.default,
        }
    }
}

fn validate_absolute(value: f64) -> Result<(), ReplayToleranceError> {
    if value.is_finite() && value >= 0.0 {
        Ok(())
    } else {
        Err(ReplayToleranceError::InvalidAbsolute)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ReplayToleranceError {
    #[error("absolute tolerance must be finite and nonnegative")]
    InvalidAbsolute,
    #[error("quantity tolerance requires a bounded name and, if specified, unit")]
    InvalidLabel,
    #[error("a tolerance is already configured for that quantity")]
    DuplicateQuantity,
    #[error("too many quantity tolerances")]
    Limit,
    #[error("event tick window exceeds the replay limit")]
    EventWindow,
}

/// Selects verification rules. Both tiers require identical fixed tick numbers and deltas.
#[derive(Debug, Default, Clone, PartialEq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(tag = "tier", content = "policy", rename_all = "snake_case")
)]
pub enum ReplayVerification {
    #[default]
    BitExact,
    CrossIsaTolerance(ReplayTolerancePolicy),
}

impl ReplayVerification {
    #[must_use]
    pub const fn tier(&self) -> ReplayVerificationTier {
        match self {
            Self::BitExact => ReplayVerificationTier::BitExact,
            Self::CrossIsaTolerance(_) => ReplayVerificationTier::CrossIsaTolerance,
        }
    }
}

#[cfg(all(test, feature = "serde"))]
#[test]
fn json_rejects_duplicate_oversized_and_unknown_quantity_rules() {
    let parse = serde_json::from_str::<ReplayTolerancePolicy>;
    let error = |wire: &str| {
        serde_json::from_str::<ReplayTolerancePolicy>(wire)
            .unwrap_err()
            .to_string()
    };
    assert!(
        error(r#"{"quantities":{"x":{"absolute":0},"x":{"absolute":1}}}"#)
            .contains("already configured")
    );
    assert!(error(r#"{"quantities":{"x":{"absolute":0,"relative":1}}}"#).contains("unknown field"));
    assert!(
        error(&format!(
            r#"{{"quantities":{{"x":{{"absolute":0,"unit":"{}"}}}}}}"#,
            "u".repeat(129)
        ))
        .contains("bounded")
    );
    let mut quantities = serde_json::Map::new();
    for index in 0..ReplayTolerancePolicy::MAX_QUANTITIES {
        quantities.insert(index.to_string(), serde_json::json!({"absolute": 0.0}));
    }
    let wire = serde_json::json!({"quantities": quantities});
    assert_eq!(
        parse(&wire.to_string()).unwrap().quantities.len(),
        ReplayTolerancePolicy::MAX_QUANTITIES
    );
    quantities.insert("z".into(), serde_json::Value::Null);
    assert!(
        error(&serde_json::json!({"quantities": quantities}).to_string())
            .contains("too many quantity tolerances")
    );
}
