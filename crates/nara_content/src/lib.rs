//! Localization catalogs and typed game tables, from authoring to runtime lookup.

#[cfg(feature = "authoring")]
mod csv;
pub mod loc;
pub mod table;

pub use loc::{
    LocaleCoverageSummary, LocalizationCoverageReport, PlaceholderMismatch,
    validate_localization_coverage,
};

#[cfg(feature = "authoring")]
pub use csv::CsvError;

/// Common content types with authoring and runtime APIs enabled by their respective features.
pub mod prelude {
    pub use crate::loc::{
        LocArg, LocEntry, LocaleAssetMap, LocaleAssetOverrides, LocaleFontMap, LocaleId,
        Localization, LocalizationCatalog, PluralCategory, is_rtl_locale,
    };
    #[cfg(feature = "runtime")]
    pub use crate::loc::{LocaleChanged, LocalizationPlugin};
    #[cfg(feature = "authoring")]
    pub use crate::loc::{
        LocalizationCatalogSource, LocalizationSourceError, parse_csv_localization,
        parse_po_localization,
    };
    #[cfg(feature = "authoring")]
    pub use crate::table::{
        CsvTableSchema, DataTableSource, DataTableSourceError, TableCellValue, TableColumnDef,
        parse_csv_table,
    };
    pub use crate::table::{
        DataTableAsset, DataTableError, TableFieldType, TableKey, TableKeyRef, TableKeyType,
        TableRow, TableRowRef, TypedDataTable,
    };
    #[cfg(feature = "runtime")]
    pub use crate::table::{DataTablePlugin, DataTableRegistry, DataTableReloaded};
}
