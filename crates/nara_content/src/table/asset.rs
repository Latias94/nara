use std::sync::Arc;

use nara_asset::{AssetDependencyEdge, AssetDependencyKind, AssetProductRef};
use nara_reflect::{ComponentValue, SchemaValue};

use super::{DataTableError, TableColumnSchema, TableFieldType, schema::TableSchema};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TableKey {
    String(String),
    Int(i64),
    Uint(u64),
}

/// A primary or secondary key borrowed directly from a row or query.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TableKeyRef<'a> {
    String(&'a str),
    Int(i64),
    Uint(u64),
}

impl TableKey {
    #[must_use]
    pub fn as_ref(&self) -> TableKeyRef<'_> {
        match self {
            Self::String(value) => TableKeyRef::String(value),
            Self::Int(value) => TableKeyRef::Int(*value),
            Self::Uint(value) => TableKeyRef::Uint(*value),
        }
    }
}

impl<'a> TableKeyRef<'a> {
    pub(super) fn from_value(value: &'a ComponentValue) -> Option<Self> {
        match value {
            ComponentValue::String(value) => Some(Self::String(value)),
            ComponentValue::I64(value) => Some(Self::Int(*value)),
            ComponentValue::U64(value) => Some(Self::Uint(*value)),
            _ => None,
        }
    }

    #[must_use]
    pub fn to_owned(self) -> TableKey {
        match self {
            Self::String(value) => TableKey::String(value.to_owned()),
            Self::Int(value) => TableKey::Int(value),
            Self::Uint(value) => TableKey::Uint(value),
        }
    }

    #[must_use]
    pub const fn kind(self) -> TableFieldType {
        match self {
            Self::String(_) => TableFieldType::String,
            Self::Int(_) => TableFieldType::I64,
            Self::Uint(_) => TableFieldType::U64,
        }
    }
}

/// Immutable table data in primary-key order. Clones share rows, schema and indexes.
#[derive(Clone, Debug, PartialEq)]
pub struct DataTableAsset(pub(super) Arc<TableData>);

pub(super) type Row = Box<[ComponentValue]>;

#[derive(Debug, PartialEq)]
pub(super) struct TableData {
    pub schema: Arc<TableSchema>,
    pub rows: Vec<Row>,
    #[cfg(feature = "cooked")]
    pub schema_hash: [u8; 32],
    indexes: Vec<Vec<usize>>,
    dependencies: Vec<AssetProductRef>,
}

impl DataTableAsset {
    #[cfg(any(feature = "authoring", feature = "cooked"))]
    pub(super) fn from_sorted(
        schema: TableSchema,
        rows: Vec<Row>,
        #[cfg(feature = "cooked")] schema_hash: [u8; 32],
    ) -> Result<Self, DataTableError> {
        let mut indexes = Vec::with_capacity(schema.columns.len());
        let mut dependencies = std::collections::BTreeSet::new();
        for (column_index, column) in schema.columns.iter().enumerate() {
            let mut index = Vec::new();
            if column.indexed {
                let key = |row: usize| {
                    schema
                        .resolve_cell(&rows[row], column_index)
                        .and_then(TableKeyRef::from_value)
                };
                index.extend((0..rows.len()).filter(|&row| key(row).is_some()));
                index.sort_unstable_by(|&a, &b| key(a).cmp(&key(b)).then(a.cmp(&b)));
            }
            indexes.push(index);
            if column.kind == TableFieldType::AssetRef {
                for value in column
                    .default
                    .iter()
                    .chain(rows.iter().map(|row| &row[column_index]))
                {
                    if !matches!(value, ComponentValue::Null) {
                        dependencies.insert(AssetProductRef::decode(value.into(), &column.name)?);
                    }
                }
            }
        }
        Ok(Self(Arc::new(TableData {
            schema: Arc::new(schema),
            rows,
            indexes,
            dependencies: dependencies.into_iter().collect(),
            #[cfg(feature = "cooked")]
            schema_hash,
        })))
    }

    #[must_use]
    pub fn table_id(&self) -> &str {
        &self.0.schema.table_id
    }

    #[cfg(feature = "cooked")]
    #[must_use]
    pub fn schema_hash(&self) -> [u8; 32] {
        self.0.schema_hash
    }

    #[must_use]
    pub fn columns(&self) -> &[TableColumnSchema] {
        &self.0.schema.columns
    }

    #[must_use]
    pub fn primary_key(&self) -> &TableColumnSchema {
        &self.columns()[self.0.schema.primary]
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.0.rows.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.rows.is_empty()
    }

    #[must_use]
    pub fn asset_dependencies(&self) -> &[AssetProductRef] {
        &self.0.dependencies
    }

    /// Table cells identify on-demand products of any kind.
    pub fn asset_dependency_edges(
        &self,
    ) -> impl ExactSizeIterator<Item = AssetDependencyEdge> + '_ {
        self.asset_dependencies()
            .iter()
            .map(|&product| AssetDependencyEdge::new(product, None, AssetDependencyKind::Weak))
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = TableRowRef<'_>> {
        self.0.rows.iter().map(|row| TableRowRef {
            schema: &self.0.schema,
            cells: row,
        })
    }

    #[must_use]
    pub fn get(&self, key: &TableKey) -> Option<TableRowRef<'_>> {
        self.get_key(key.as_ref())
    }

    #[must_use]
    pub fn get_str(&self, key: &str) -> Option<TableRowRef<'_>> {
        self.get_key(TableKeyRef::String(key))
    }

    #[must_use]
    pub fn get_i64(&self, key: i64) -> Option<TableRowRef<'_>> {
        self.get_key(TableKeyRef::Int(key))
    }

    #[must_use]
    pub fn get_u64(&self, key: u64) -> Option<TableRowRef<'_>> {
        self.get_key(TableKeyRef::Uint(key))
    }

    fn get_key(&self, key: TableKeyRef<'_>) -> Option<TableRowRef<'_>> {
        let schema = &self.0.schema;
        let index = self
            .0
            .rows
            .binary_search_by(|row| {
                schema
                    .resolve_cell(row, schema.primary)
                    .and_then(TableKeyRef::from_value)
                    .cmp(&Some(key))
            })
            .ok()?;
        Some(self.row(index))
    }

    /// Finds indexed rows in primary-key order. Absent optional cells are excluded.
    pub fn find_by_index(
        &self,
        column: &str,
        value: &TableKey,
    ) -> Result<Vec<TableRowRef<'_>>, DataTableError> {
        Ok(self.find_by_index_ref(column, value.as_ref())?.collect())
    }

    /// Borrows the matching range of an index in primary-key order.
    pub fn find_by_index_ref<'a>(
        &'a self,
        column: &str,
        query: TableKeyRef<'_>,
    ) -> Result<impl ExactSizeIterator<Item = TableRowRef<'a>> + use<'a>, DataTableError> {
        let schema = &self.0.schema;
        let position = *schema
            .positions
            .get(column)
            .ok_or_else(|| DataTableError::UnknownColumn(column.to_owned()))?;
        let definition = &schema.columns[position];
        if !definition.indexed {
            return Err(DataTableError::NotIndexed(column.to_owned()));
        }
        if query.kind() != definition.kind {
            return Err(DataTableError::IndexKeyType {
                column: column.to_owned(),
                expected: definition.kind,
            });
        }
        let index = &self.0.indexes[position];
        let key = |row: usize| {
            schema
                .resolve_cell(&self.0.rows[row], position)
                .and_then(TableKeyRef::from_value)
        };
        let start = index.partition_point(|&row| key(row) < Some(query));
        let end = index.partition_point(|&row| key(row) <= Some(query));
        Ok(index[start..end].iter().map(|&row| self.row(row)))
    }

    pub fn find_by_index_str<'a>(
        &'a self,
        column: &str,
        value: &str,
    ) -> Result<impl ExactSizeIterator<Item = TableRowRef<'a>> + use<'a>, DataTableError> {
        self.find_by_index_ref(column, TableKeyRef::String(value))
    }

    fn row(&self, index: usize) -> TableRowRef<'_> {
        TableRowRef {
            schema: &self.0.schema,
            cells: &self.0.rows[index],
        }
    }
}

/// A borrowed row with access to typed or reflected cell values.
#[derive(Clone, Copy, Debug)]
pub struct TableRowRef<'a> {
    schema: &'a TableSchema,
    cells: &'a [ComponentValue],
}

impl<'a> TableRowRef<'a> {
    pub(super) fn matches_schema(self, schema: &TableSchema) -> bool {
        std::ptr::eq(self.schema, schema) || self.schema == schema
    }

    #[must_use]
    pub fn key(self) -> TableKeyRef<'a> {
        self.schema
            .resolve_cell(self.cells, self.schema.primary)
            .and_then(TableKeyRef::from_value)
            .expect("a validated row has a primary key")
    }

    #[must_use]
    pub fn get(self, column: &str) -> Option<&'a ComponentValue> {
        self.cell(*self.schema.positions.get(column)?)
    }

    pub(super) fn cell(self, column: usize) -> Option<&'a ComponentValue> {
        self.schema.resolve_cell(self.cells, column)
    }

    /// Decodes a column through its `SchemaValue` codec. An absent cell is passed as `Null`.
    pub fn decode<T: SchemaValue>(self, column: &str) -> Result<T, DataTableError> {
        let index = *self
            .schema
            .positions
            .get(column)
            .ok_or_else(|| DataTableError::UnknownColumn(column.to_owned()))?;
        let value = self
            .schema
            .resolve_cell(self.cells, index)
            .unwrap_or(&ComponentValue::Null);
        Ok(T::decode(value.into(), column)?)
    }

    #[must_use]
    pub fn to_component_value(self) -> ComponentValue {
        ComponentValue::map(
            self.fields()
                .map(|(column, value)| (column.name.clone(), value.clone())),
        )
    }

    pub(super) fn fields(
        self,
    ) -> impl Iterator<Item = (&'a TableColumnSchema, &'a ComponentValue)> {
        self.schema.positions.values().filter_map(move |&index| {
            self.schema
                .resolve_cell(self.cells, index)
                .map(|value| (&self.schema.columns[index], value))
        })
    }
}
