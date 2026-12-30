use std::collections::BTreeMap;

use nara_asset::AssetProductRef;
#[cfg(feature = "cook")]
use nara_asset::{
    AssetDependencyEdge, AssetImporter, ImportContext, ImportError, ImportedBundle,
    ImportedProduct, ImporterRegistry, NpakEntryKind,
};
use nara_core::{AssetId, Color, Vec2, Vec3, Vec4};
use nara_reflect::{ComponentValue, SchemaValue};
use ron::value::RawValue;
use serde::Deserialize;

use super::{
    DataTableAsset, DataTableError, MAX_TABLE_COLUMNS, TableColumnSchema, TableFieldType,
    TableKeyRef,
    schema::{TableSchema, ValueBudget},
};

pub const MAX_DATA_TABLE_SOURCE_BYTES: usize = 16 * 1024 * 1024;
const VERSION: u16 = 1;

/// A typed value for building authoring schemas. `AssetRef` selects the primary product and
/// `AssetProduct` selects an exact product.
#[derive(Clone, Debug, PartialEq)]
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
    fn from_ron(
        value: &RawValue,
        column: &str,
        expected: TableFieldType,
        row_index: Option<usize>,
    ) -> Result<Self, DataTableSourceError> {
        let cell = match expected {
            TableFieldType::Bool => value.into_rust().map(Self::Bool),
            TableFieldType::I64 => value.into_rust().map(Self::I64),
            TableFieldType::U64 => value.into_rust().map(Self::U64),
            TableFieldType::F32 => value.into_rust().map(Self::F32),
            TableFieldType::F64 => value.into_rust().map(Self::F64),
            TableFieldType::String => value.into_rust().map(Self::String),
            TableFieldType::AssetRef => value
                .into_rust()
                .map(Self::AssetRef)
                .or_else(|_| value.into_rust().map(Self::AssetProduct)),
            TableFieldType::Vec2 => value.into_rust().map(|(x, y)| Self::Vec2(x, y)),
            TableFieldType::Vec3 => value.into_rust().map(|(x, y, z)| Self::Vec3(x, y, z)),
            TableFieldType::Vec4 => value.into_rust().map(|(x, y, z, w)| Self::Vec4(x, y, z, w)),
            TableFieldType::Color => value
                .into_rust()
                .map(|(r, g, b, a)| Self::Color(r, g, b, a)),
            TableFieldType::StringList => value.into_rust().map(Self::StringList),
            TableFieldType::I64List => value.into_rust().map(Self::I64List),
            TableFieldType::F32List => value.into_rust().map(Self::F32List),
        };
        cell.map_err(|source| DataTableSourceError::RonCell {
            row_index,
            column: column.to_owned(),
            expected,
            source: Box::new(source),
        })
    }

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

#[derive(Clone, Debug, PartialEq)]
pub struct TableColumnDef {
    pub name: String,
    pub kind: TableFieldType,
    pub required: bool,
    pub indexed: bool,
    pub default: Option<TableCellValue>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document<'a> {
    version: u16,
    table_id: String,
    primary_key: String,
    #[serde(borrow)]
    columns: Vec<AuthoredColumn<'a>>,
    #[serde(borrow)]
    rows: Vec<AuthoredRow<'a>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AuthoredColumn<'a> {
    name: String,
    kind: TableFieldType,
    #[serde(default)]
    required: bool,
    #[serde(default)]
    indexed: bool,
    #[serde(default, borrow)]
    default: Option<&'a RawValue>,
}

impl AuthoredColumn<'_> {
    fn into_definition(self) -> Result<TableColumnDef, DataTableSourceError> {
        let default = self
            .default
            .map(|value| TableCellValue::from_ron(value, &self.name, self.kind, None))
            .transpose()?;
        Ok(TableColumnDef {
            name: self.name,
            kind: self.kind,
            required: self.required,
            indexed: self.indexed,
            default,
        })
    }
}

impl<'de> Deserialize<'de> for TableColumnDef {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        AuthoredColumn::deserialize(deserializer)?
            .into_definition()
            .map_err(serde::de::Error::custom)
    }
}

#[derive(Deserialize)]
#[serde(transparent)]
struct AuthoredRow<'a>(
    #[serde(borrow, deserialize_with = "crate::loc::unique_ron_map")]
    BTreeMap<String, &'a RawValue>,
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
    #[error("table RON column '{column}' at row {row_index:?} expects {expected:?}: {source}")]
    RonCell {
        row_index: Option<usize>,
        column: String,
        expected: TableFieldType,
        source: Box<ron::error::SpannedError>,
    },
    #[error(transparent)]
    Csv(#[from] crate::CsvError),
    #[error(transparent)]
    Table(#[from] DataTableError),
    #[cfg(feature = "cooked")]
    #[error(transparent)]
    Cooked(#[from] super::CookedDataTableError),
}

/// A validated authoring document with primary-key sorted rows. In version 1 `.table.ron`,
/// column types determine how to read cell and default literals. An `AssetRef` column accepts
/// a source UUID string or a `(source: ..., product: ...)` record for an exact product.
///
/// ```ron
/// (
///     version: 1,
///     table_id: "items",
///     primary_key: "id",
///     columns: [
///         (name: "id", kind: String),
///         (name: "cost", kind: U64, required: true, default: Some(0)),
///     ],
///     rows: [{"id": "shield", "cost": 45}],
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
        let doc: Document<'_> = ron::Options::default()
            .with_recursion_limit(32)
            .from_str(std::str::from_utf8(bytes)?)?;
        if doc.version != VERSION {
            return Err(DataTableSourceError::UnsupportedVersion(doc.version));
        }
        if doc.columns.len() > MAX_TABLE_COLUMNS {
            return Err(DataTableError::Limit("column count").into());
        }

        let columns = doc
            .columns
            .into_iter()
            .map(AuthoredColumn::into_definition)
            .collect::<Result<Vec<_>, _>>()?;
        Self::from_rows(
            doc.table_id,
            &doc.primary_key,
            columns,
            doc.rows.into_iter().map(|AuthoredRow(row)| row),
            |value, column, row| {
                TableCellValue::from_ron(value, &column.name, column.kind, Some(row))
            },
        )
    }

    pub(super) fn from_rows<N: AsRef<str>, V>(
        table_id: String,
        primary_key: &str,
        columns: Vec<TableColumnDef>,
        rows: impl ExactSizeIterator<Item = impl IntoIterator<Item = (N, V)>>,
        parse_cell: impl Fn(
            V,
            &TableColumnSchema,
            usize,
        ) -> Result<TableCellValue, DataTableSourceError>,
    ) -> Result<Self, DataTableSourceError> {
        let mut budget = ValueBudget::default();
        let columns = columns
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
        let schema = TableSchema::new(table_id, primary_key, columns)?;
        schema.check_row_count(rows.len())?;

        let mut compiled_rows = Vec::with_capacity(rows.len());
        let default_key = schema.columns[schema.primary]
            .default
            .as_ref()
            .and_then(TableKeyRef::from_value);
        let mut first_default = None;
        let duplicate = |first_row_index, row_index, key: TableKeyRef<'_>| {
            // The diagnostic is the only owned key. Explicit CSV defaults can come from
            // outside the source buffer, so bound that single copy too.
            if matches!(key, TableKeyRef::String(text) if text.len() > MAX_DATA_TABLE_SOURCE_BYTES)
            {
                return DataTableError::Limit("primary key bytes");
            }
            DataTableError::DuplicatePrimaryKey {
                first_row_index,
                row_index,
                key: key.to_owned(),
            }
        };
        for (row_index, row) in rows.enumerate() {
            let mut cells = vec![ComponentValue::Null; schema.columns.len()];
            for (column, value) in row {
                let column = column.as_ref();
                let Some(&position) = schema.positions.get(column) else {
                    return Err(DataTableError::UnknownRowColumn {
                        row_index,
                        column: column.to_owned(),
                    }
                    .into());
                };
                let definition = &schema.columns[position];
                cells[position] = parse_cell(value, definition, row_index)?.compile(
                    column,
                    definition.kind,
                    Some(row_index),
                    &mut budget,
                )?;
            }
            for (column, cell) in cells.iter().enumerate() {
                if matches!(cell, ComponentValue::Null) {
                    schema.check_presence(row_index, column)?;
                }
            }
            let key = schema.resolve_key(&cells).ok_or_else(|| {
                DataTableError::MissingRequiredColumn {
                    row_index,
                    column: primary_key.to_owned(),
                }
            })?;
            // An explicit key equal to the default also counts as its first use.
            if let Some(default) = default_key
                && (matches!(cells[schema.primary], ComponentValue::Null) || key == default)
                && let Some(first) = first_default.replace(row_index)
            {
                return Err(duplicate(first, row_index, key).into());
            }
            compiled_rows.push((row_index, cells.into_boxed_slice()));
        }
        compiled_rows.sort_unstable_by(|(a_index, a), (b_index, b)| {
            schema
                .resolve_key(a)
                .cmp(&schema.resolve_key(b))
                .then(a_index.cmp(b_index))
        });
        for pair in compiled_rows.windows(2) {
            let [(first_row_index, a), (row_index, b)] = pair else {
                continue;
            };
            if let Some(key) = schema.resolve_key(b)
                && schema.resolve_key(a) == Some(key)
            {
                return Err(duplicate(*first_row_index, *row_index, key).into());
            }
        }
        let rows = compiled_rows.into_iter().map(|(_, row)| row).collect();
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

/// Registers the `.table.ron` adapter. NTBL cell references remain weak during project preview.
#[cfg(feature = "cook")]
pub fn register_data_table_importer(importers: &mut ImporterRegistry) -> Result<(), ImportError> {
    importers.register(TableImporter {
        id: nara_asset::DATA_TABLE_IMPORTER,
        version: "nara.data-table.ntbl.v1.weak-refs",
        extensions: nara_asset::DATA_TABLE_EXTENSIONS,
        parse: |bytes, _| DataTableSource::from_bytes(bytes).map_err(ImportError::adapter),
    })
}

/// Registers the explicit-sidecar `nara.csv-table` adapter.
#[cfg(feature = "cook")]
pub fn register_csv_table_importer(importers: &mut ImporterRegistry) -> Result<(), ImportError> {
    importers.register(TableImporter {
        id: super::TableSettings::IMPORTER,
        version: "nara.csv-table.ntbl.v1.weak-refs",
        extensions: &[],
        parse: parse_csv_table_asset,
    })
}

/// Reads a CSV table and its source-local schema settings.
pub fn parse_csv_table_asset(
    bytes: &[u8],
    meta: &nara_asset::AssetMeta,
) -> Result<DataTableSource, nara_asset::ImportError> {
    use super::{CsvTableSchema, TableSettings, parse_csv_table};
    use nara_asset::ImportError;

    let settings: TableSettings = meta.settings().map_err(|error| {
        ImportError::adapter(format!(
            "invalid {} sidecar settings: {error}. Example: {}",
            TableSettings::IMPORTER,
            TableSettings::RON_EXAMPLE
        ))
    })?;
    let schema = match settings.columns {
        Some(columns) => CsvTableSchema::Explicit {
            table_id: &settings.table_id,
            primary_key: &settings.primary_key,
            columns,
        },
        None => CsvTableSchema::Infer {
            table_id: &settings.table_id,
            primary_key: &settings.primary_key,
        },
    };
    let text = std::str::from_utf8(bytes).map_err(ImportError::adapter)?;
    parse_csv_table(text, schema).map_err(ImportError::adapter)
}

#[cfg(feature = "cook")]
struct TableImporter {
    id: &'static str,
    version: &'static str,
    extensions: &'static [&'static str],
    parse: fn(&[u8], &nara_asset::AssetMeta) -> Result<DataTableSource, ImportError>,
}

#[cfg(feature = "cook")]
impl AssetImporter for TableImporter {
    fn id(&self) -> &str {
        self.id
    }
    fn version(&self) -> &str {
        self.version
    }
    fn extensions(&self) -> &[&str] {
        self.extensions
    }
    fn uses_source_path(&self) -> bool {
        false
    }
    fn source_limit(&self) -> usize {
        MAX_DATA_TABLE_SOURCE_BYTES
    }

    fn import(
        &self,
        bytes: &[u8],
        context: &ImportContext<'_>,
    ) -> Result<ImportedBundle, ImportError> {
        let table = (self.parse)(bytes, context.meta())?.into_table();
        Ok(ImportedBundle::primary_only(
            context.source_id(),
            NpakEntryKind::DataTable,
            table.encode_cooked().map_err(ImportError::adapter)?,
            Vec::new(),
        ))
    }

    fn product_dependency_edges(
        &self,
        product: &ImportedProduct,
    ) -> Result<Vec<AssetDependencyEdge>, ImportError> {
        let table = DataTableAsset::from_cooked(&product.bytes).map_err(ImportError::adapter)?;
        Ok(table.asset_dependency_edges().collect())
    }
}
