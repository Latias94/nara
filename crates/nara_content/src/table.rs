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
#[cfg(feature = "cook")]
pub use source::register_data_table_importer;
#[cfg(feature = "authoring")]
pub use source::{
    DataTableSource, DataTableSourceError, MAX_DATA_TABLE_SOURCE_BYTES, TableCellValue,
    TableColumnDef,
};
pub use typed::{
    MAX_TYPED_TABLE_EXPANDED_BYTES, MAX_TYPED_TABLE_EXPANDED_ELEMENTS, TableKeyType, TableRow,
    TypedDataTable,
};
#[cfg(feature = "cooked")]
pub use wire::{CookedDataTableError, MAX_TABLE_BYTES};
