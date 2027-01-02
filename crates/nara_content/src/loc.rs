//! Authored `.loc.ron` localization catalogs, cooked `NLOC v1` binaries, and runtime locale lookup.

mod assets;
mod catalog;
#[cfg(feature = "cooked")]
mod cooked;
mod coverage;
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

pub use assets::{LocaleAssetMap, LocaleAssetOverrides, LocaleFontMap, is_rtl_locale};
pub use catalog::{
    LocEntry, LocValue, LocalizationCatalog, LocalizationCatalogError, MAX_FALLBACKS,
    MAX_LOC_ENTRIES,
};
#[cfg(feature = "cooked")]
pub use cooked::{CookedLocalizationError, MAX_LOC_BYTES};
pub use coverage::{
    LocaleCoverageSummary, LocalizationCoverageReport, PlaceholderMismatch,
    validate_localization_coverage,
};
#[cfg(feature = "authoring")]
pub use csv::parse_csv_localization;
pub use locale::{LocaleId, LocaleIdError, PluralCategory};
pub use lookup::{FormPlaceholderMismatch, LocaleAudit, Localization, LocalizationAuditReport};
#[cfg(feature = "authoring")]
pub use po::{PoEntry, PoTranslation, parse_po_entries, parse_po_localization};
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
pub use template::{
    FormatError, LocArg, MAX_FORMATTED_OUTPUT_BYTES, PlaceholderCheck, TemplateValidationError,
    extract_placeholders, validate_placeholders, validate_template,
};

/// Sidecar `settings` for `importer: "nara.csv-loc"` or `importer: "nara.po-loc"`.
#[cfg(feature = "authoring")]
#[derive(Clone, Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocaleSettings {
    /// The locale represented by the file, such as `en` or `pt-BR`.
    pub locale: String,
}

#[cfg(feature = "authoring")]
impl LocaleSettings {
    pub const RON_EXAMPLE: &str = r#"(locale: "en")"#;
}
