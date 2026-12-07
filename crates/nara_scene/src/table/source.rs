use std::collections::BTreeMap;

use nara_asset::AssetProductRef;
use nara_core::{AssetId, Color, Vec2, Vec3, Vec4};
use nara_reflect::{ComponentValue, SchemaValue};
use serde::Deserialize;

use super::{
    DataTableAsset, DataTableError, MAX_TABLE_COLUMNS, TableColumnSchema, TableFieldType,
    TableKeyRef,
    schema::{TableSchema, ValueBudget},
};

pub const MAX_DATA_TABLE_SOURCE_BYTES: usize = 16 * 1024 * 1024;
const VERSION: u16 = 1;

/// Typed RON literals. `AssetRef` selects a source's primary product, and `AssetProduct`
/// selects an exact product using the same identity record as other asset authoring formats.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub enum TableCellValue {
    Bool(bool),
    I64(i64),
    U64(u64),
    F32(f32),
    F64(f64),
    String(String),
    AssetRef(AssetId),
    AssetProduct(AssetProductRef),
    Vec2(f32, f32),
    Vec3(f32, f32, f32),
    Vec4(f32, f32, f32, f32),
    Color(f32, f32, f32, f32),
    StringList(Vec<String>),
    I64List(Vec<i64>),
    F32List(Vec<f32>),
}

impl TableCellValue {
    fn kind(&self) -> TableFieldType {
        match self {
            Self::Bool(_) => TableFieldType::Bool,
            Self::I64(_) => TableFieldType::I64,
            Self::U64(_) => TableFieldType::U64,
            Self::F32(_) => TableFieldType::F32,
            Self::F64(_) => TableFieldType::F64,
            Self::String(_) => TableFieldType::String,
            Self::AssetRef(_) | Self::AssetProduct(_) => TableFieldType::AssetRef,
            Self::Vec2(..) => TableFieldType::Vec2,
            Self::Vec3(..) => TableFieldType::Vec3,
            Self::Vec4(..) => TableFieldType::Vec4,
            Self::Color(..) => TableFieldType::Color,
            Self::StringList(_) => TableFieldType::StringList,
            Self::I64List(_) => TableFieldType::I64List,
            Self::F32List(_) => TableFieldType::F32List,
        }
    }

    fn compile(
        self,
        column: &str,
        expected: TableFieldType,
        row_index: Option<usize>,
        budget: &mut ValueBudget,
    ) -> Result<ComponentValue, DataTableError> {
        let actual = self.kind();
        if actual != expected {
            return Err(DataTableError::TypeMismatch {
                row_index,
                column: column.to_owned(),
                expected,
                actual,
            });
        }
        let list_len = match &self {
            Self::StringList(values) => values.len(),
            Self::I64List(values) => values.len(),
            Self::F32List(values) => values.len(),
            _ => 0,
        };
        budget.reserve_list(list_len)?;
        budget.reserve_kind(expected)?;
        let value = match self {
            Self::Bool(value) => Ok(ComponentValue::Bool(value)),
            Self::I64(value) => Ok(ComponentValue::I64(value)),
            Self::U64(value) => Ok(ComponentValue::U64(value)),
            Self::F32(value) => value.encode(),
            Self::F64(value) => value.encode(),
            Self::String(value) => Ok(ComponentValue::String(value)),
            Self::AssetRef(reference) => reference.encode(),
            Self::AssetProduct(reference) => {
                budget.reserve_product(reference)?;
                reference.encode()
            }
            Self::Vec2(x, y) => Vec2::new(x, y).encode(),
            Self::Vec3(x, y, z) => Vec3::new(x, y, z).encode(),
            Self::Vec4(x, y, z, w) => Vec4::new(x, y, z, w).encode(),
            Self::Color(r, g, b, a) => Color::rgba(r, g, b, a).encode(),
            Self::StringList(values) => Ok(ComponentValue::List(
                values.into_iter().map(ComponentValue::String).collect(),
            )),
            Self::I64List(values) => Ok(ComponentValue::List(
                values.into_iter().map(ComponentValue::I64).collect(),
            )),
            Self::F32List(values) => values.encode(),
        };
        value.map_err(|source| DataTableError::InvalidValue {
            row_index,
            column: column.to_owned(),
            source,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TableColumnDef {
    pub name: String,
    pub kind: TableFieldType,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub indexed: bool,
    #[serde(default)]
    pub default: Option<TableCellValue>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    version: u16,
    table_id: String,
    primary_key: String,
    columns: Vec<TableColumnDef>,
    rows: Vec<AuthoredRow>,
}

#[derive(Deserialize)]
#[serde(transparent)]
struct AuthoredRow(
    #[serde(deserialize_with = "crate::loc::unique_ron_map")] BTreeMap<String, TableCellValue>,
);

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DataTableSourceError {
    #[error("table source exceeds {MAX_DATA_TABLE_SOURCE_BYTES} bytes")]
    SourceTooLarge,
    #[error("unsupported table source version {0}")]
    UnsupportedVersion(u16),
    #[error("table source is not UTF-8")]
    Utf8(#[from] std::str::Utf8Error),
    #[error("table RON: {0}")]
    Ron(#[from] ron::error::SpannedError),
    #[error(transparent)]
    Table(#[from] DataTableError),
    #[cfg(feature = "cooked")]
    #[error(transparent)]
    Cooked(#[from] super::CookedDataTableError),
}

/// A validated version 1 `.table.ron` document with primary-key sorted rows.
///
/// ```ron
/// (
///     version: 1,
///     table_id: "items",
///     primary_key: "id",
///     columns: [
///         (name: "id", kind: String),
///         (name: "cost", kind: U64, required: true, default: Some(U64(0))),
///     ],
///     rows: [{"id": String("shield"), "cost": U64(45)}],
/// )
/// ```
#[derive(Clone, Debug)]
pub struct DataTableSource(DataTableAsset);

impl DataTableSource {
    pub fn from_ron(source: &str) -> Result<Self, DataTableSourceError> {
        Self::from_bytes(source.as_bytes())
    }

    pub(super) fn from_bytes(bytes: &[u8]) -> Result<Self, DataTableSourceError> {
        if bytes.len() > MAX_DATA_TABLE_SOURCE_BYTES {
            return Err(DataTableSourceError::SourceTooLarge);
        }
        let doc: Document = ron::Options::default()
            .with_recursion_limit(32)
            .from_str(std::str::from_utf8(bytes)?)?;
        if doc.version != VERSION {
            return Err(DataTableSourceError::UnsupportedVersion(doc.version));
        }
        if doc.columns.len() > MAX_TABLE_COLUMNS {
            return Err(DataTableError::Limit("column count").into());
        }

        let mut budget = ValueBudget::default();
        let columns = doc
            .columns
            .into_iter()
            .map(|column| {
                let default = column
                    .default
                    .map(|value| value.compile(&column.name, column.kind, None, &mut budget))
                    .transpose()?;
                Ok::<_, DataTableError>(TableColumnSchema {
                    name: column.name,
                    kind: column.kind,
                    required: column.required,
                    indexed: column.indexed,
                    default,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let schema = TableSchema::new(doc.table_id, &doc.primary_key, columns)?;
        schema.check_row_count(doc.rows.len())?;

        let mut rows = Vec::with_capacity(doc.rows.len());
        for (row_index, AuthoredRow(row)) in doc.rows.into_iter().enumerate() {
            let mut cells = vec![ComponentValue::Null; schema.columns.len()];
            for (column, value) in row {
                let Some(&position) = schema.positions.get(&column) else {
                    return Err(DataTableError::UnknownRowColumn { row_index, column }.into());
                };
                cells[position] = value.compile(
                    &column,
                    schema.columns[position].kind,
                    Some(row_index),
                    &mut budget,
                )?;
            }
            for (column, cell) in cells.iter().enumerate() {
                if matches!(cell, ComponentValue::Null) {
                    schema.check_presence(row_index, column)?;
                }
            }
            let key = schema
                .resolve_cell(&cells, schema.primary)
                .and_then(TableKeyRef::from_value)
                .ok_or_else(|| DataTableError::MissingRequiredColumn {
                    row_index,
                    column: doc.primary_key.clone(),
                })?;
            rows.push((key.to_owned(), row_index, cells.into_boxed_slice()));
        }
        rows.sort_unstable_by(|(a, a_index, _), (b, b_index, _)| {
            a.cmp(b).then(a_index.cmp(b_index))
        });
        for pair in rows.windows(2) {
            let [(a, first_row_index, _), (b, row_index, _)] = pair else {
                continue;
            };
            if a == b {
                return Err(DataTableError::DuplicatePrimaryKey {
                    row_index: *row_index,
                    first_row_index: *first_row_index,
                    key: b.clone(),
                }
                .into());
            }
        }
        let rows = rows.into_iter().map(|(_, _, row)| row).collect();
        #[cfg(feature = "cooked")]
        let hash = super::wire::hash_schema(&schema)?;
        Ok(Self(DataTableAsset::from_sorted(
            schema,
            rows,
            #[cfg(feature = "cooked")]
            hash,
        )?))
    }

    #[must_use]
    pub fn table(&self) -> &DataTableAsset {
        &self.0
    }

    #[must_use]
    pub fn into_table(self) -> DataTableAsset {
        self.0
    }
}

/// Registers the `.table.ron` adapter and publishes exact product dependencies with each NTBL.
#[cfg(feature = "cook")]
pub fn register_data_table_importer(
    importers: &mut nara_asset::ImporterRegistry,
) -> Result<(), nara_asset::ImportError> {
    use nara_asset::{
        DATA_TABLE_EXTENSIONS, DATA_TABLE_IMPORTER, ImportError, ImportedBundle, NpakEntryKind,
    };

    importers.register_limited_path_independent_adapter_with_extensions(
        DATA_TABLE_IMPORTER,
        "nara.data-table.ntbl.v1",
        MAX_DATA_TABLE_SOURCE_BYTES,
        DATA_TABLE_EXTENSIONS,
        |bytes, context| {
            let table = DataTableSource::from_bytes(bytes)
                .map_err(ImportError::adapter)?
                .into_table();
            Ok(ImportedBundle::primary_only(
                context.source_id(),
                NpakEntryKind::DataTable,
                table.encode_cooked().map_err(ImportError::adapter)?,
                table.asset_dependencies().to_vec(),
            ))
        },
    )
}
