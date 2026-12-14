//! Typed bindings between gameplay state and the host paths of mounted Fret documents.

use std::borrow::Cow;

mod commit;
mod dispatch;
mod ecs;
mod field;
mod live;

pub use commit::{
    UiCommit, UiCommitBatch, UiCommitError, UiEditTarget, UiRowHop, UiTransactionRejected,
};
pub(crate) use dispatch::CommitOrigins;
pub use dispatch::UiBindingResult;
pub(crate) use ecs::is_exact_step;
pub use ecs::{UiBindingAppExt, UiBindingSet};
#[doc(hidden)]
pub use field::UiField;
pub use fret_core::TransactionId;
pub use fret_data::UiValue;
pub use live::{UiEditPhase, UiLivePreviewMode, UiTransactionOutcome};
pub use nara_ui_derive::UiBindable;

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

    /// Applies a committed value and returns whether gameplay state changed.
    ///
    /// Return `true` for every mutation to gameplay state. Rejected values, read-only fields,
    /// and no-op edits return `false`.
    fn set_ui_field(&mut self, _field: &str, _value: &UiValue) -> bool {
        false
    }
}

#[cfg(all(test, feature = "fret-source"))]
#[path = "../../tests/unit/binding.rs"]
mod tests;
