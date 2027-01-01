use std::{convert::Infallible, error::Error, fmt};

use crate::{
    ActionContext, ActionId, ActionIdError, ActionTransform, ActionValueKind, BindingId,
    InputBinding,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionMapLimitKind {
    Bindings,
    Contexts,
    IdentifierBytes,
    BindingsPerInput,
    WorkBytes,
    RetainedBytes,
    RuntimeStateBytes,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ActionMapError {
    InvalidActionId(ActionIdError),
    LimitExceeded {
        kind: ActionMapLimitKind,
        required: usize,
        limit: usize,
    },
    DuplicateContext(ActionContext),
    UnknownContext(ActionContext),
    DuplicateBindingId(BindingId),
    UnknownBindingId(BindingId),
    UnnamedBindingSlot(usize),
    InvalidOverrides(String),
    MissingBindingSlot(usize),
    StaleBindingSlot(usize),
    AmbiguousSwap {
        context: ActionContext,
        input: InputBinding,
    },
    DuplicateBinding {
        action: ActionId,
        context: ActionContext,
        input: InputBinding,
    },
    InvalidTransform {
        action: ActionId,
        context: ActionContext,
        input: InputBinding,
        transform: ActionTransform,
    },
    InvalidTrigger {
        action: ActionId,
        context: ActionContext,
        input: InputBinding,
    },
    InconsistentValueKind {
        action: ActionId,
        context: ActionContext,
        expected: ActionValueKind,
        actual: ActionValueKind,
    },
    CostOverflow,
}

impl fmt::Display for ActionMapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidActionId(error) => error.fmt(f),
            Self::LimitExceeded {
                kind,
                required,
                limit,
            } => write!(f, "action map {kind:?} requires {required}, limit {limit}"),
            Self::DuplicateContext(context) => write!(f, "duplicate action context {context}"),
            Self::UnknownContext(context) => write!(f, "undeclared action context {context}"),
            Self::DuplicateBindingId(id) => write!(f, "duplicate binding ID {id}"),
            Self::UnknownBindingId(id) => write!(f, "unknown binding ID {id}"),
            Self::UnnamedBindingSlot(slot) => {
                write!(f, "changed binding slot {slot} has no stable ID")
            }
            Self::InvalidOverrides(reason) => write!(f, "invalid binding overrides: {reason}"),
            Self::MissingBindingSlot(slot) => write!(f, "missing action binding slot {slot}"),
            Self::StaleBindingSlot(slot) => write!(f, "action binding slot {slot} changed"),
            Self::AmbiguousSwap { context, input } => write!(
                f,
                "cannot swap {input:?} in context {context} because several slots use it"
            ),
            Self::DuplicateBinding {
                action,
                context,
                input,
            } => write!(
                f,
                "duplicate binding for action {action} in context {context}: {input:?}"
            ),
            Self::InvalidTransform {
                action,
                context,
                input,
                transform,
            } => write!(
                f,
                "invalid transform {transform:?} for action {action} in context {context}: {input:?}"
            ),
            Self::InvalidTrigger {
                action,
                context,
                input,
            } => write!(
                f,
                "invalid trigger for action {action} in context {context}: {input:?}"
            ),
            Self::InconsistentValueKind {
                action,
                context,
                expected,
                actual,
            } => write!(
                f,
                "action {action} in context {context} requires {expected:?}, binding produces {actual:?}"
            ),
            Self::CostOverflow => f.write_str("action map cost overflow"),
        }
    }
}
impl Error for ActionMapError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidActionId(error) => Some(error),
            _ => None,
        }
    }
}

impl From<ActionIdError> for ActionMapError {
    fn from(error: ActionIdError) -> Self {
        Self::InvalidActionId(error)
    }
}

impl From<Infallible> for ActionMapError {
    fn from(error: Infallible) -> Self {
        match error {}
    }
}

pub(crate) fn check_limit(
    kind: ActionMapLimitKind,
    required: usize,
    limit: usize,
) -> Result<(), ActionMapError> {
    if required > limit {
        Err(ActionMapError::LimitExceeded {
            kind,
            required,
            limit,
        })
    } else {
        Ok(())
    }
}
