//! Typed bindings between gameplay state and the host paths of mounted Fret documents.

use std::borrow::Cow;

mod commit;
mod diagnostics;
pub(crate) use diagnostics::install as install_diagnostics;
pub use diagnostics::{UiBindingDiagnostic, UiBindingDiagnostics, UiBindingIssue, UiDataSource};
mod dispatch;
mod ecs;
mod field;
mod live;

pub use commit::{
    UiCommit, UiCommitBatch, UiCommitError, UiEditTarget, UiRowHop, UiTransactionRejected,
};
pub(crate) use dispatch::CommitOrigins;
pub use dispatch::UiBindingResult;
pub use ecs::{UiBindingAppExt, UiBindingSet, UiProjectionRejection};
pub(crate) use ecs::{is_exact_step, needs_cleanup_projection, project_world_hud, validate_mount};
#[doc(hidden)]
pub use field::{UiArrayElement, UiField, build_ui_object};
pub use fret_core::TransactionId;
pub use fret_data::UiValue;
pub use live::{UiEditPhase, UiLivePreviewMode, UiTransactionOutcome, cancel_all_live_edits};
pub use nara_ui_derive::{UiBindable, UiFromValue};

/// Opts gameplay fields into projection and committed UI edits.
///
/// Implementations can use [`fret_data::UiValueCodec`] to convert individual typed fields.
/// Views also retain their own state in Fret, including local paths, focus, and edit drafts.
pub trait UiBindable {
    /// Field declarations relative to the binding's prefix. Derived declarations include groups.
    const FIELDS: &'static [&'static str] = &[];

    /// Dotted paths to the bindable leaves, such as `audio.volume`.
    fn ui_fields() -> Vec<Cow<'static, str>> {
        Self::FIELDS.iter().copied().map(Cow::Borrowed).collect()
    }

    /// Projects a field into the document. `None` publishes [`UiValue::Null`].
    fn ui_field(&self, field: &str) -> Option<UiValue>;

    /// Applies an edit and returns whether the field accepted the value.
    ///
    /// Return `true` for accepted values, including those equal to the current value after
    /// conversion. Return `false` without mutating state for invalid values or read-only fields.
    /// Writable fields must project their canonical value through `ui_field` for change detection.
    fn set_ui_field(&mut self, _field: &str, _value: &UiValue) -> bool {
        false
    }

    /// Encodes the full binding as a single [`UiValue`] (such as a [`UiValue::Object`] record).
    fn to_ui_value(&self) -> Option<UiValue> {
        None
    }

    /// Reports whether `value` can be applied atomically to `self` without mutating state.
    ///
    /// Returning `true` promises that an immediate [`apply_ui_value`](Self::apply_ui_value)
    /// call with the same `value` will succeed without cross-field side effects.
    fn can_apply_ui_value(&self, _value: &UiValue) -> bool {
        false
    }

    /// Applies a whole [`UiValue`] atomically in place without partial mutation on rejection.
    fn apply_ui_value(&mut self, _value: &UiValue) -> bool {
        false
    }
}

/// Constructs a bound value from a single [`UiValue`].
///
/// Kept separate from [`UiBindable`] so dynamically sized types and structs with
/// `#[ui(skip)]` fields can still project and update in place without promising
/// by-value reconstruction. Required for element types stored in `Option<T>` so
/// live-preview cancellation can always restore cleared values.
pub trait UiFromValue: Sized {
    /// Constructs a new instance from a whole [`UiValue`].
    fn from_ui_value(value: &UiValue) -> Option<Self>;

    /// Constructs a value when its key is omitted from a [`UiValue::Object`].
    ///
    /// Returns `Some(None)` for `Option<T>` and `None` for required fields.
    fn from_missing_ui_value() -> Option<Self> {
        None
    }
}

#[cfg(all(test, any(feature = "fret-source", feature = "fret-authoring")))]
#[path = "../../tests/unit/binding.rs"]
mod tests;
