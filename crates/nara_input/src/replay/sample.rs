use std::collections::BTreeSet;

use nara_core::{Vec2, Vec3};

use super::CanonicalDigestError;

/// An ordered gameplay event. Actor and target use stable game IDs. The event kind defines
/// the order and meaning of its discrete payload fields.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ReplayCausalEvent {
    #[cfg_attr(feature = "serde", serde(deserialize_with = "deserialize_label"))]
    pub kind: String,
    pub actor: Option<u64>,
    pub target: Option<u64>,
    #[cfg_attr(
        feature = "serde",
        serde(
            default,
            deserialize_with = "super::bounded::vec::<_, _, MAX_EVENT_FIELDS>"
        )
    )]
    pub payload: Vec<i64>,
}

impl ReplayCausalEvent {
    #[must_use]
    pub fn new(kind: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            actor: None,
            target: None,
            payload: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
pub enum ReplayQuantityValue {
    Scalar(f64),
    Vec2([f64; 2]),
    Vec3([f64; 3]),
}

impl ReplayQuantityValue {
    #[must_use]
    pub fn components(&self) -> &[f64] {
        match self {
            Self::Scalar(value) => std::slice::from_ref(value),
            Self::Vec2(values) => values,
            Self::Vec3(values) => values,
        }
    }
    fn is_finite(&self) -> bool {
        self.components().iter().all(|value| value.is_finite())
    }
}

impl From<f64> for ReplayQuantityValue {
    fn from(value: f64) -> Self {
        Self::Scalar(value)
    }
}

impl From<Vec2> for ReplayQuantityValue {
    fn from(value: Vec2) -> Self {
        Self::Vec2(value.to_array().map(f64::from))
    }
}

impl From<Vec3> for ReplayQuantityValue {
    fn from(value: Vec3) -> Self {
        Self::Vec3(value.to_array().map(f64::from))
    }
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ReplayQuantity {
    #[cfg_attr(feature = "serde", serde(deserialize_with = "deserialize_label"))]
    pub name: String,
    #[cfg_attr(feature = "serde", serde(deserialize_with = "deserialize_label"))]
    pub unit: String,
    #[cfg_attr(
        feature = "serde",
        serde(deserialize_with = "deserialize_quantity_value")
    )]
    pub value: ReplayQuantityValue,
}

impl ReplayQuantity {
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        unit: impl Into<String>,
        value: impl Into<ReplayQuantityValue>,
    ) -> Self {
        Self {
            name: name.into(),
            unit: unit.into(),
            value: value.into(),
        }
    }

    pub(super) fn validate(&self) -> Result<(), ReplaySampleError> {
        if !valid_label(&self.name) || !valid_label(&self.unit) {
            return Err(ReplaySampleError::InvalidLabel);
        }
        if !self.value.is_finite() {
            return Err(ReplaySampleError::NonFiniteQuantity);
        }
        Ok(())
    }
}

/// Causal events use emission order. Quantities use unique names and compare independently of
/// their order in the sample.
#[derive(Debug, Default, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ReplaySample {
    #[cfg_attr(
        feature = "serde",
        serde(deserialize_with = "super::bounded::vec::<_, _, MAX_EVENTS>")
    )]
    pub events: Vec<ReplayCausalEvent>,
    #[cfg_attr(
        feature = "serde",
        serde(deserialize_with = "super::bounded::vec::<_, _, MAX_QUANTITIES>")
    )]
    pub quantities: Vec<ReplayQuantity>,
}

const MAX_EVENTS: usize = 128;
const MAX_QUANTITIES: usize = 128;
const MAX_EVENT_FIELDS: usize = 16;
const MAX_LABEL_BYTES: usize = 128;

impl ReplaySample {
    pub fn validate(&self) -> Result<(), ReplaySampleError> {
        if self.events.len() > MAX_EVENTS || self.quantities.len() > MAX_QUANTITIES {
            return Err(ReplaySampleError::Limit);
        }
        for event in &self.events {
            if event.payload.len() > MAX_EVENT_FIELDS {
                return Err(ReplaySampleError::Limit);
            }
            if !valid_label(&event.kind) {
                return Err(ReplaySampleError::InvalidLabel);
            }
        }
        let mut names = BTreeSet::new();
        for quantity in &self.quantities {
            quantity.validate()?;
            if !names.insert(&quantity.name) {
                return Err(ReplaySampleError::DuplicateQuantity);
            }
        }
        Ok(())
    }
}

pub(super) fn valid_label(value: &str) -> bool {
    value.len() <= MAX_LABEL_BYTES
        && !value.trim().is_empty()
        && !value.chars().any(char::is_control)
}

#[cfg(feature = "serde")]
fn deserialize_quantity_value<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<ReplayQuantityValue, D::Error> {
    let value: ReplayQuantityValue = serde::Deserialize::deserialize(deserializer)?;
    if !value.is_finite() {
        return Err(serde::de::Error::custom(
            ReplaySampleError::NonFiniteQuantity,
        ));
    }
    Ok(value)
}

#[cfg(feature = "serde")]
pub(super) fn deserialize_label<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<String, D::Error> {
    struct Label;
    impl serde::de::Visitor<'_> for Label {
        type Value = String;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(
                formatter,
                "a label of 1 to {MAX_LABEL_BYTES} bytes without control characters"
            )
        }

        fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<String, E> {
            if valid_label(value) {
                Ok(value.to_owned())
            } else {
                Err(E::custom(ReplaySampleError::InvalidLabel))
            }
        }
    }
    deserializer.deserialize_str(Label)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ReplaySampleError {
    #[error(transparent)]
    Digest(#[from] CanonicalDigestError),
    #[error("the replay sample exceeds an event, quantity, or event payload limit")]
    Limit,
    #[error("replay event kinds, quantity names and units require bounded nonempty labels")]
    InvalidLabel,
    #[error("a quantity name occurs more than once in the replay sample")]
    DuplicateQuantity,
    #[error("missing simulation state for {0}")]
    MissingState(&'static str),
    #[error("a replay quantity contains a non-finite component")]
    NonFiniteQuantity,
}

/// The simulation output after a fixed step. Either tier can use a structured sample.
/// A digest-only observation supports bit-exact verification.
#[derive(Debug, Clone, PartialEq)]
pub struct ReplayObservation {
    pub digest: [u8; 32],
    pub sample: Option<ReplaySample>,
}

impl ReplayObservation {
    #[must_use]
    pub const fn new(digest: [u8; 32], sample: ReplaySample) -> Self {
        Self {
            digest,
            sample: Some(sample),
        }
    }

    #[must_use]
    pub const fn digest_only(digest: [u8; 32]) -> Self {
        Self {
            digest,
            sample: None,
        }
    }
}

#[cfg(all(test, feature = "serde"))]
#[test]
fn sample_json_bounds_event_and_quantity_lists_and_labels() {
    use serde_json::json;
    let event = json!({"kind": "hit", "actor": 1, "target": 2, "payload": [3]});
    let quantity = json!({"name": "position", "unit": "m", "value": {"scalar": 1.0}});
    for sample in [
        json!({"events": vec![event; MAX_EVENTS + 1], "quantities": []}),
        json!({"events": [], "quantities": vec![quantity; MAX_QUANTITIES + 1]}),
        json!({"events": [{"kind": "hit", "payload": vec![0; MAX_EVENT_FIELDS + 1]}], "quantities": []}),
        json!({"events": [{"kind": "x".repeat(MAX_LABEL_BYTES + 1)}], "quantities": []}),
    ] {
        assert!(serde_json::from_value::<ReplaySample>(sample).is_err());
    }
    let rejected = "secret".repeat(100);
    let error = serde_json::from_value::<ReplayQuantity>(json!({
        "name": "position", "unit": rejected, "value": {"scalar": 1.0},
    }))
    .unwrap_err()
    .to_string();
    assert_eq!(error, ReplaySampleError::InvalidLabel.to_string());
}
