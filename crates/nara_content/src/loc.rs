//! Authored `.loc.ron` localization catalogs, cooked `NLOC v1` binaries, and runtime locale lookup.

mod catalog;
#[cfg(feature = "cooked")]
mod cooked;
mod locale;
mod lookup;
#[cfg(feature = "runtime")]
mod runtime;
#[cfg(feature = "authoring")]
mod source;
mod template;

pub use catalog::{
    LocEntry, LocValue, LocalizationCatalog, LocalizationCatalogError, MAX_FALLBACKS,
    MAX_LOC_ENTRIES,
};
#[cfg(feature = "cooked")]
pub use cooked::{CookedLocalizationError, MAX_LOC_BYTES};
pub use locale::{LocaleId, LocaleIdError, PluralCategory};
pub use lookup::{LocaleAudit, Localization, LocalizationAuditReport, PlaceholderMismatch};
#[cfg(feature = "runtime")]
pub use runtime::{
    LOCALIZATION_PLUGIN_ID, LocaleChanged, LocalizationCatalogLoader,
    LocalizationCatalogLoaderError, LocalizationPlugin,
};
#[cfg(feature = "cook")]
pub use source::register_localization_importer;
#[cfg(feature = "authoring")]
pub(crate) use source::unique_ron_map;
#[cfg(feature = "authoring")]
pub use source::{
    LocEntrySource, LocalizationCatalogSource, LocalizationSourceError,
    MAX_LOCALIZATION_SOURCE_BYTES, MissingPluralOther, audit_source_catalogs,
};
pub use template::{FormatError, LocArg, MAX_FORMATTED_OUTPUT_BYTES};
