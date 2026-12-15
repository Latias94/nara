//! Authored `.table.ron` typed game tables, cooked `NTBL v1` binaries, and indexed runtime lookup.

mod asset;
#[cfg(feature = "authoring")]
mod csv;
#[cfg(any(feature = "authoring", feature = "cooked"))]
mod row_serde;
#[cfg(feature = "runtime")]
mod runtime;
mod schema;
#[cfg(feature = "authoring")]
mod source;
#[cfg(all(test, feature = "authoring"))]
mod tests;
mod typed;
#[cfg(feature = "cooked")]
mod wire;

pub use asset::{DataTableAsset, TableKey, TableKeyRef, TableRowRef};
#[cfg(feature = "authoring")]
pub use csv::{CsvTableSchema, parse_csv_table};
#[cfg(feature = "runtime")]
pub use runtime::{
    DATA_TABLE_PLUGIN_ID, DataTableAssetLoader, DataTableAssetLoaderError, DataTablePlugin,
    DataTableRegistry, DataTableReloaded,
};
pub use schema::{
    DataTableError, MAX_TABLE_COLUMNS, MAX_TABLE_ROWS, TableColumnSchema, TableFieldType,
};
#[cfg(feature = "authoring")]
pub use source::{
    DataTableSource, DataTableSourceError, MAX_DATA_TABLE_SOURCE_BYTES, TableCellValue,
    TableColumnDef, parse_csv_table_asset,
};
#[cfg(feature = "cook")]
pub use source::{register_csv_table_importer, register_data_table_importer};
pub use typed::{
    MAX_TYPED_TABLE_EXPANDED_BYTES, MAX_TYPED_TABLE_EXPANDED_ELEMENTS, TableKeyType, TableRow,
    TypedDataTable,
};
#[cfg(feature = "cooked")]
pub use wire::{CookedDataTableError, MAX_TABLE_BYTES};

/// Sidecar `settings` for `importer: "nara.csv-table"`. The CSV header supplies column names.
#[cfg(feature = "authoring")]
#[derive(Clone, Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TableSettings {
    /// The name used to access the table in game code.
    pub table_id: String,
    /// The header name of the unique row identifier column.
    pub primary_key: String,
    /// Explicit column types and constraints. Omit this field to infer types from the CSV.
    #[serde(default)]
    pub columns: Option<Vec<TableColumnDef>>,
}

#[cfg(feature = "authoring")]
impl TableSettings {
    pub const IMPORTER: &str = "nara.csv-table";
    /// Example settings for a CSV with an `id` column.
    pub const RON_EXAMPLE: &str = r#"(table_id: "items", primary_key: "id", columns: Some([(name: "id", kind: String, required: true)]))"#;
}
