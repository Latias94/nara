//! Authored `.loc.ron` localization catalogs, cooked `NLOC v1` binaries, and runtime locale lookup.

mod catalog;
#[cfg(feature = "cooked")]
mod cooked;
#[cfg(feature = "authoring")]
mod csv;
mod locale;
mod lookup;
#[cfg(feature = "authoring")]
mod po;
#[cfg(feature = "runtime")]
mod runtime;
#[cfg(feature = "authoring")]
mod source;
mod template;
#[cfg(all(test, feature = "authoring"))]
mod tests;

pub use catalog::{
    LocEntry, LocValue, LocalizationCatalog, LocalizationCatalogError, MAX_FALLBACKS,
    MAX_LOC_ENTRIES,
};
#[cfg(feature = "cooked")]
pub use cooked::{CookedLocalizationError, MAX_LOC_BYTES};
#[cfg(feature = "authoring")]
pub use csv::parse_csv_localization;
pub use locale::{LocaleId, LocaleIdError, PluralCategory};
pub use lookup::{LocaleAudit, Localization, LocalizationAuditReport, PlaceholderMismatch};
#[cfg(feature = "authoring")]
pub use po::parse_po_localization;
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
