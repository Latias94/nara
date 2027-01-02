use std::{
    borrow::Borrow,
    error::Error,
    fmt::{self, Display, Formatter},
    str::FromStr,
    sync::{Arc, LazyLock},
};

use nara_core::Vec2;

use crate::{ActionValueKind, AxisValue, KeyCode, MAX_ACTION_IDENTIFIER_BYTES, MouseButton};

macro_rules! action_name {
    ($name:ident) => {
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(Arc<str>);

        impl $name {
            pub fn new(id: impl Into<String>) -> Result<Self, ActionIdError> {
                let id = id.into();
                if id.is_empty() {
                    return Err(ActionIdError::Empty);
                }
                if id.chars().any(char::is_control) {
                    return Err(ActionIdError::ContainsControl);
                }
                if id.len() > MAX_ACTION_IDENTIFIER_BYTES {
                    return Err(ActionIdError::TooLong {
                        bytes: id.len(),
                        limit: MAX_ACTION_IDENTIFIER_BYTES,
                    });
                }
                Ok(Self(id.into()))
            }

            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl Borrow<str> for $name {
            fn borrow(&self) -> &str {
                self.as_str()
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                self.as_str()
            }
        }

        impl TryFrom<&str> for $name {
            type Error = ActionIdError;

            fn try_from(name: &str) -> Result<Self, Self::Error> {
                Self::new(name)
            }
        }

        impl FromStr for $name {
            type Err = ActionIdError;

            fn from_str(name: &str) -> Result<Self, Self::Err> {
                Self::try_from(name)
            }
        }

        impl Display for $name {
            fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
                formatter.write_str(self.as_str())
            }
        }

        #[cfg(feature = "serde")]
        impl serde::Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.as_str())
            }
        }

        #[cfg(feature = "serde")]
        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let id = <String as serde::Deserialize>::deserialize(deserializer)?;
                Self::new(id).map_err(serde::de::Error::custom)
            }
        }
    };
}

action_name!(ActionId);
action_name!(ActionContext);
action_name!(BindingId);

impl From<&ActionId> for ActionId {
    fn from(action: &ActionId) -> Self {
        action.clone()
    }
}

impl Default for ActionContext {
    fn default() -> Self {
        Self::gameplay()
    }
}

impl ActionContext {
    pub(crate) const GAMEPLAY_NAME: &str = "gameplay";

    #[must_use]
    pub fn gameplay() -> Self {
        static GAMEPLAY: LazyLock<ActionContext> =
            LazyLock::new(|| ActionContext(Arc::from(ActionContext::GAMEPLAY_NAME)));
        GAMEPLAY.clone()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionIdError {
    Empty,
    ContainsControl,
    TooLong { bytes: usize, limit: usize },
}

impl Display for ActionIdError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => formatter.write_str("action id cannot be empty"),
            Self::ContainsControl => {
                formatter.write_str("action id cannot contain control characters")
            }
            Self::TooLong { bytes, limit } => write!(
                formatter,
                "action identifier has {bytes} bytes, limit {limit}"
            ),
        }
    }
}

impl Error for ActionIdError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum InputBinding {
    Key(KeyCode),
    Mouse(MouseButton),
    GamepadButton(u16),
    GamepadAxis(u16),
    MouseMotionAxis(MouseAxis),
    MouseWheelAxis(MouseAxis),
}

impl InputBinding {
    pub(crate) const fn is_button(self) -> bool {
        matches!(self, Self::Key(_) | Self::Mouse(_) | Self::GamepadButton(_))
    }

    pub(crate) const fn is_relative(self) -> bool {
        matches!(self, Self::MouseMotionAxis(_) | Self::MouseWheelAxis(_))
    }

    pub(crate) fn relative_component(self, delta: crate::axis::Motion) -> Option<f64> {
        match self {
            Self::MouseMotionAxis(MouseAxis::X) | Self::MouseWheelAxis(MouseAxis::X) => {
                Some(delta.x)
            }
            Self::MouseMotionAxis(MouseAxis::Y) | Self::MouseWheelAxis(MouseAxis::Y) => {
                Some(delta.y)
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum MouseAxis {
    X,
    Y,
}

impl MouseAxis {
    pub(crate) fn component(self, value: Vec2) -> f32 {
        match self {
            Self::X => value.x,
            Self::Y => value.y,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(
    all(feature = "serde", feature = "replay"),
    derive(serde::Serialize, serde::Deserialize)
)]
pub enum ActionPhase {
    Started,
    Changed,
    Released,
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ActionValue {
    Button(bool),
    Axis(AxisValue),
    Axis2d(
        #[cfg_attr(
            feature = "serde",
            serde(
                deserialize_with = "deserialize_vector",
                serialize_with = "serialize_vector"
            )
        )]
        Vec2,
    ),
}

fn canonical_vector(value: Vec2) -> Vec2 {
    Vec2::new(value.x + 0.0, value.y + 0.0)
}

#[cfg(feature = "serde")]
fn serialize_vector<S: serde::Serializer>(value: &Vec2, serializer: S) -> Result<S::Ok, S::Error> {
    serde::Serialize::serialize(&canonical_vector(*value), serializer)
}

#[cfg(feature = "serde")]
fn deserialize_vector<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec2, D::Error> {
    let value = <Vec2 as serde::Deserialize>::deserialize(deserializer)?;
    if !value.is_finite() || value.length_squared() > 1.0 + 4.0 * f32::EPSILON {
        return Err(serde::de::Error::custom(
            "an action vector must be finite and within the unit circle",
        ));
    }
    Ok(canonical_vector(value))
}

impl Default for ActionValue {
    fn default() -> Self {
        Self::released()
    }
}

impl ActionValue {
    /// Constructs a vector value with canonical zero on both axes.
    #[must_use]
    pub fn axis2d(value: Vec2) -> Self {
        Self::Axis2d(canonical_vector(value))
    }

    pub(crate) fn canonicalized(self) -> Self {
        match self {
            Self::Axis2d(value) => Self::axis2d(value),
            value => value,
        }
    }

    #[must_use]
    pub const fn pressed() -> Self {
        Self::Button(true)
    }

    #[must_use]
    pub const fn released() -> Self {
        Self::Button(false)
    }

    #[must_use]
    pub const fn as_bool(self) -> Option<bool> {
        match self {
            Self::Button(value) => Some(value),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_axis(self) -> Option<AxisValue> {
        match self {
            Self::Axis(value) => Some(value),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_axis_2d(self) -> Option<Vec2> {
        match self {
            Self::Axis2d(value) => Some(value),
            _ => None,
        }
    }

    #[must_use]
    pub const fn kind(self) -> ActionValueKind {
        match self {
            Self::Button(_) => ActionValueKind::Button,
            Self::Axis(_) => ActionValueKind::Axis,
            Self::Axis2d(_) => ActionValueKind::Axis2d,
        }
    }

    #[must_use]
    pub fn is_active(self) -> bool {
        match self {
            Self::Button(pressed) => pressed,
            Self::Axis(value) => value != AxisValue::ZERO,
            Self::Axis2d(value) => value.is_finite() && value != Vec2::ZERO,
        }
    }

    pub(crate) const fn neutral(kind: ActionValueKind) -> Self {
        match kind {
            ActionValueKind::Button => Self::released(),
            ActionValueKind::Axis => Self::Axis(AxisValue::ZERO),
            ActionValueKind::Axis2d => Self::Axis2d(Vec2::ZERO),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_contexts_are_interned_without_reallocation() {
        let g1 = ActionContext::gameplay();
        let g2 = ActionContext::gameplay();
        assert!(Arc::ptr_eq(&g1.0, &g2.0));
        assert_eq!(g1.as_str(), ActionContext::GAMEPLAY_NAME);

        let n1 = ActionContext::navigation();
        let n2 = ActionContext::navigation();
        assert!(Arc::ptr_eq(&n1.0, &n2.0));
        assert_eq!(n1.as_str(), crate::NAVIGATION_CONTEXT);
    }
}
