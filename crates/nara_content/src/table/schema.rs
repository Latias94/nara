use std::collections::BTreeMap;

#[cfg(any(feature = "authoring", feature = "cooked"))]
use nara_asset::AssetProductRef;
use nara_reflect::{
    ComponentCodecError, ComponentNumericDomain, ComponentValue, ComponentValueKind,
    ComponentValueShape,
};

use super::{TableKey, TableKeyRef};

pub const MAX_TABLE_COLUMNS: usize = 256;
pub const MAX_TABLE_ROWS: usize = 65_536;
#[cfg(any(feature = "authoring", feature = "cooked"))]
pub(super) const MAX_LIST_ITEMS: usize = 65_536;

/// The supported column types. Each has a stable NTBL v1 tag and a reflection value shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "authoring", derive(serde::Deserialize))]
#[repr(u8)]
pub enum TableFieldType {
    Bool = 0,
    I64 = 1,
    U64 = 2,
    F32 = 3,
    F64 = 4,
    String = 5,
    AssetRef = 6,
    Vec2 = 7,
    Vec3 = 8,
    Vec4 = 9,
    Color = 10,
    StringList = 11,
    I64List = 12,
    F32List = 13,
}

impl TableFieldType {
    #[must_use]
    pub fn shape(self) -> ComponentValueShape {
        use ComponentValueKind as Kind;
        use ComponentValueShape as Shape;

        match self {
            Self::Bool => Shape::scalar(Kind::Bool),
            Self::I64 => Shape::scalar(Kind::I64),
            Self::U64 => Shape::scalar(Kind::U64),
            Self::F32 => Shape::scalar(Kind::F64).with_numeric_domain(ComponentNumericDomain::F32),
            Self::F64 => Shape::scalar(Kind::F64),
            Self::String => Shape::scalar(Kind::String),
            Self::AssetRef => Shape::AssetProductRef {
                demand: nara_reflect::AssetReferenceDemand::Immediate,
            },
            Self::Vec2 => Self::vector_shape(["x", "y"]),
            Self::Vec3 => Self::vector_shape(["x", "y", "z"]),
            Self::Vec4 => Self::vector_shape(["x", "y", "z", "w"]),
            Self::Color => Self::vector_shape(["r", "g", "b", "a"]),
            Self::StringList => Shape::list(Self::String.shape()),
            Self::I64List => Shape::list(Self::I64.shape()),
            Self::F32List => Shape::list(Self::F32.shape()),
        }
    }

    fn vector_shape<const N: usize>(components: [&str; N]) -> ComponentValueShape {
        ComponentValueShape::record(components.map(|name| (name.to_owned(), Self::F32.shape())))
    }

    pub(super) const fn is_key(self) -> bool {
        matches!(self, Self::String | Self::I64 | Self::U64)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TableColumnSchema {
    pub name: String,
    pub kind: TableFieldType,
    pub required: bool,
    pub indexed: bool,
    pub default: Option<ComponentValue>,
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DataTableError {
    #[error("table ID must be nonempty")]
    EmptyTableId,
    #[error("column names must be nonempty")]
    EmptyColumnName,
    #[error("duplicate column '{0}'")]
    DuplicateColumn(String),
    #[error("unknown primary-key column '{0}'")]
    UnknownPrimaryKey(String),
    #[error("column '{column}' has type {kind:?}; the primary key must be String, I64, or U64")]
    InvalidPrimaryKeyType {
        column: String,
        kind: TableFieldType,
    },
    #[error("column '{column}' has type {kind:?}; an index requires String, I64, or U64")]
    InvalidIndexType {
        column: String,
        kind: TableFieldType,
    },
    #[error("row {row_index} contains unknown column '{column}'")]
    UnknownRowColumn { row_index: usize, column: String },
    #[error("row {row_index} is missing required column '{column}'")]
    MissingRequiredColumn { row_index: usize, column: String },
    #[error("row {row_index} has duplicate primary key {key:?} from row {first_row_index}")]
    DuplicatePrimaryKey {
        row_index: usize,
        first_row_index: usize,
        key: TableKey,
    },
    #[error("column '{column}' at row {row_index:?} expects {expected:?}, found {actual:?}")]
    TypeMismatch {
        row_index: Option<usize>,
        column: String,
        expected: TableFieldType,
        actual: TableFieldType,
    },
    #[error("invalid value in column '{column}' at row {row_index:?}: {source}")]
    InvalidValue {
        row_index: Option<usize>,
        column: String,
        source: ComponentCodecError,
    },
    #[error("table exceeds its {0} limit")]
    Limit(&'static str),
    #[error("unknown column '{0}'")]
    UnknownColumn(String),
    #[error("column '{0}' has no secondary index")]
    NotIndexed(String),
    #[error("index for column '{column}' expects {expected:?} keys")]
    IndexKeyType {
        column: String,
        expected: TableFieldType,
    },
    #[error("typed key does not match primary-key column type {0:?}")]
    TypedKeyType(TableFieldType),
    #[error("primary key {0:?} cannot be represented by the typed key")]
    InvalidTypedKey(TableKey),
    #[error("two rows map to the same typed key")]
    DuplicateTypedKey,
    #[error("typed row schema: {0}")]
    TypedSchema(String),
    #[cfg(any(feature = "authoring", feature = "cooked"))]
    #[error("could not deserialize row: {0}")]
    DeserializeRow(#[from] serde::de::value::Error),
    #[error("could not decode typed row {key:?}: {source}")]
    TypedRow {
        key: TableKey,
        source: Box<DataTableError>,
    },
    #[error("expected table '{expected}', found '{actual}'")]
    TableIdMismatch { expected: String, actual: String },
    #[cfg(feature = "runtime")]
    #[error("table '{0}' already follows a different handle")]
    TableHandleConflict(String),
    #[error(transparent)]
    Component(#[from] ComponentCodecError),
}

#[derive(Debug, PartialEq)]
pub(super) struct TableSchema {
    pub table_id: String,
    pub primary: usize,
    pub columns: Vec<TableColumnSchema>,
    pub positions: BTreeMap<String, usize>,
}

#[cfg(any(feature = "authoring", feature = "cooked"))]
impl TableSchema {
    pub fn new(
        table_id: String,
        primary_key: &str,
        columns: Vec<TableColumnSchema>,
    ) -> Result<Self, DataTableError> {
        use std::collections::btree_map::Entry;

        if table_id.is_empty() {
            return Err(DataTableError::EmptyTableId);
        }
        if columns.len() > MAX_TABLE_COLUMNS {
            return Err(DataTableError::Limit("column count"));
        }
        let mut positions = BTreeMap::new();
        for (index, column) in columns.iter().enumerate() {
            if column.name.is_empty() {
                return Err(DataTableError::EmptyColumnName);
            }
            match positions.entry(column.name.clone()) {
                Entry::Vacant(entry) => {
                    entry.insert(index);
                }
                Entry::Occupied(_) => {
                    return Err(DataTableError::DuplicateColumn(column.name.clone()));
                }
            }
        }
        let primary = *positions
            .get(primary_key)
            .ok_or_else(|| DataTableError::UnknownPrimaryKey(primary_key.to_owned()))?;
        let kind = columns[primary].kind;
        if !kind.is_key() {
            return Err(DataTableError::InvalidPrimaryKeyType {
                column: primary_key.to_owned(),
                kind,
            });
        }
        for column in &columns {
            if column.indexed && !column.kind.is_key() {
                return Err(DataTableError::InvalidIndexType {
                    column: column.name.clone(),
                    kind: column.kind,
                });
            }
        }
        Ok(Self {
            table_id,
            primary,
            columns,
            positions,
        })
    }

    pub fn check_row_count(&self, count: usize) -> Result<(), DataTableError> {
        check_row_count(count, self.columns.len())
    }

    pub fn check_presence(
        &self,
        row_index: usize,
        column_index: usize,
    ) -> Result<(), DataTableError> {
        let column = &self.columns[column_index];
        if (column.required || column_index == self.primary) && column.default.is_none() {
            return Err(DataTableError::MissingRequiredColumn {
                row_index,
                column: column.name.clone(),
            });
        }
        Ok(())
    }
}

impl TableSchema {
    pub fn resolve_key<'a>(&'a self, row: &'a [ComponentValue]) -> Option<TableKeyRef<'a>> {
        self.resolve_cell(row, self.primary)
            .and_then(TableKeyRef::from_value)
    }

    pub fn resolve_cell<'a>(
        &'a self,
        row: &'a [ComponentValue],
        column: usize,
    ) -> Option<&'a ComponentValue> {
        Self::explicit_cell(row, column).or(self.columns[column].default.as_ref())
    }

    pub(super) fn explicit_cell(row: &[ComponentValue], column: usize) -> Option<&ComponentValue> {
        row.get(column)
            .filter(|value| !matches!(value, ComponentValue::Null))
    }
}

#[cfg(any(feature = "authoring", feature = "cooked"))]
pub(super) fn check_row_count(count: usize, columns: usize) -> Result<(), DataTableError> {
    const MAX_TABLE_CELLS: usize = 262_144;
    if count > MAX_TABLE_ROWS {
        return Err(DataTableError::Limit("row count"));
    }
    if count.saturating_mul(columns) > MAX_TABLE_CELLS {
        return Err(DataTableError::Limit("cell count"));
    }
    Ok(())
}

#[cfg(any(feature = "authoring", feature = "cooked"))]
pub(super) struct ValueBudget {
    list_items: usize,
    records: usize,
}

#[cfg(any(feature = "authoring", feature = "cooked"))]
impl Default for ValueBudget {
    fn default() -> Self {
        const MAX_TABLE_LIST_ITEMS: usize = 524_288;
        const MAX_TABLE_REFLECTED_RECORDS: usize = 32_768;
        Self {
            list_items: MAX_TABLE_LIST_ITEMS,
            records: MAX_TABLE_REFLECTED_RECORDS,
        }
    }
}

#[cfg(any(feature = "authoring", feature = "cooked"))]
impl ValueBudget {
    pub fn reserve_list(&mut self, len: usize) -> Result<(), DataTableError> {
        if len > MAX_LIST_ITEMS || len > self.list_items {
            return Err(DataTableError::Limit("list elements"));
        }
        self.list_items -= len;
        Ok(())
    }

    pub fn reserve_kind(&mut self, kind: TableFieldType) -> Result<(), DataTableError> {
        if matches!(
            kind,
            TableFieldType::Vec2
                | TableFieldType::Vec3
                | TableFieldType::Vec4
                | TableFieldType::Color
        ) {
            self.reserve_records(1)?;
        }
        Ok(())
    }

    pub fn reserve_product(&mut self, reference: AssetProductRef) -> Result<(), DataTableError> {
        if !reference.is_primary() {
            // The reflected locator, source/product pair and subproduct ID are separate maps.
            self.reserve_records(3)?;
        }
        Ok(())
    }

    fn reserve_records(&mut self, count: usize) -> Result<(), DataTableError> {
        self.records = self
            .records
            .checked_sub(count)
            .ok_or(DataTableError::Limit("reflected record count"))?;
        Ok(())
    }
}
