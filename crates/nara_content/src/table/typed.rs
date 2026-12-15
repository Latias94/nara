use std::{borrow::Borrow, collections::BTreeMap};

use nara_reflect::{
    ComponentRecordSchema, ComponentShapeMember, ComponentValue, ComponentValueKind,
    ComponentValueShape, SchemaValue,
};

use super::{DataTableAsset, DataTableError, TableFieldType, TableKey, TableKeyRef, TableRowRef};

/// Maximum aggregate UTF-8 bytes in expanded reflected rows, including field names.
pub const MAX_TYPED_TABLE_EXPANDED_BYTES: usize = 32 * 1024 * 1024;
/// Maximum aggregate list elements in expanded reflected rows.
pub const MAX_TYPED_TABLE_EXPANDED_ELEMENTS: usize = 524_288;

/// Decodes a borrowed row into a game type. `SchemaValue` records implement this automatically.
/// With `authoring` or `cooked`, a row can use `TableRowRef::deserialize` in `from_row`.
pub trait TableRow: Sized {
    /// Checks table-level constraints, including when a table has no rows.
    fn validate_schema(_table: &DataTableAsset) -> Result<(), DataTableError> {
        Ok(())
    }

    #[doc(hidden)]
    fn check_expansion(table: &DataTableAsset) -> Result<(), DataTableError> {
        check_expanded_rows(table, |_| true)
    }

    fn from_row(row: TableRowRef<'_>) -> Result<Self, DataTableError>;

    #[doc(hidden)]
    fn prepare_decoder(
        table: &DataTableAsset,
    ) -> Result<impl Fn(TableRowRef<'_>) -> Result<Self, DataTableError> + use<Self>, DataTableError>
    {
        Self::check_expansion(table)?;
        Self::validate_schema(table)?;
        Ok(bind_schema(table, Self::from_row))
    }
}

impl<T: SchemaValue> TableRow for T {
    fn check_expansion(table: &DataTableAsset) -> Result<(), DataTableError> {
        let members = record_members::<T>()?;
        let offsets = column_offsets(table, &members);
        check_expanded_rows(table, |index| offsets.contains(&Some(index)))
    }

    fn validate_schema(table: &DataTableAsset) -> Result<(), DataTableError> {
        let members = record_members::<T>()?;
        validate_columns(table, &members, &column_offsets(table, &members))
    }

    fn from_row(row: TableRowRef<'_>) -> Result<Self, DataTableError> {
        let schema = ComponentRecordSchema::new(record_members::<T>()?);
        let cell = |index: usize| row.get(&schema.members()[index].name).map(Into::into);
        Ok(T::decode_record(&schema, cell, "<table row>")?)
    }

    fn prepare_decoder(
        table: &DataTableAsset,
    ) -> Result<impl Fn(TableRowRef<'_>) -> Result<Self, DataTableError> + use<T>, DataTableError>
    {
        let members = record_members::<T>()?;
        let offsets = column_offsets(table, &members);
        check_expanded_rows(table, |index| offsets.contains(&Some(index)))?;
        validate_columns(table, &members, &offsets)?;
        let schema = ComponentRecordSchema::new(members);
        Ok(bind_schema(table, move |row| {
            let cell = |index: usize| row.cell(offsets[index]?).map(Into::into);
            Ok(T::decode_record(&schema, cell, "<table row>")?)
        }))
    }
}

fn bind_schema<T, F>(
    table: &DataTableAsset,
    decode: F,
) -> impl Fn(TableRowRef<'_>) -> Result<T, DataTableError> + use<T, F>
where
    F: Fn(TableRowRef<'_>) -> Result<T, DataTableError>,
{
    let schema = table.0.schema.clone();
    move |row| {
        if !row.matches_schema(&schema) {
            return Err(DataTableError::TypedSchema(
                "row schema differs from the prepared table schema".into(),
            ));
        }
        decode(row)
    }
}

fn column_offsets(table: &DataTableAsset, members: &[ComponentShapeMember]) -> Vec<Option<usize>> {
    members
        .iter()
        .map(|member| table.0.schema.positions.get(&member.name).copied())
        .collect()
}

fn validate_columns(
    table: &DataTableAsset,
    members: &[ComponentShapeMember],
    offsets: &[Option<usize>],
) -> Result<(), DataTableError> {
    for (member, &offset) in members.iter().zip(offsets) {
        let Some(column) = offset.map(|index| &table.columns()[index]) else {
            if member.default_value.is_none() {
                return Err(DataTableError::TypedSchema(format!(
                    "missing column '{}'",
                    member.name
                )));
            }
            continue;
        };
        let field: &ComponentValueShape = match &member.shape {
            ComponentValueShape::Optional { value } => value,
            shape => shape,
        };
        if !compatible(field, &column.kind.shape()) {
            return Err(DataTableError::TypedSchema(format!(
                "column '{}' is incompatible with the row field",
                column.name
            )));
        }
        if let Some(default) = &column.default {
            member.shape.validate_value(default).map_err(|source| {
                DataTableError::InvalidValue {
                    row_index: None,
                    column: column.name.clone(),
                    source: source.into(),
                }
            })?;
            if let ComponentValue::String(text) = default
                && !member.choices.is_empty()
                && !member.choices.contains(text)
            {
                return Err(DataTableError::TypedSchema(format!(
                    "column '{}' has a default outside the row field's declared choices",
                    column.name
                )));
            }
        }
        if !(column.required
            || column.name == table.primary_key().name
            || column.default.is_some()
            || member.default_value.is_some())
        {
            return Err(DataTableError::TypedSchema(format!(
                "column '{}' can be absent but the row field requires it",
                column.name
            )));
        }
    }
    Ok(())
}

fn record_members<T: SchemaValue>() -> Result<Vec<ComponentShapeMember>, DataTableError> {
    match T::value_shape()? {
        ComponentValueShape::Record { members } => Ok(members),
        _ => Err(DataTableError::TypedSchema(
            "expected a SchemaValue record".to_owned(),
        )),
    }
}

fn compatible(expected: &ComponentValueShape, declared: &ComponentValueShape) -> bool {
    use ComponentValueShape as Shape;
    match (expected, declared) {
        (
            Shape::Scalar {
                kind: a,
                numeric_domain: a_domain,
                ..
            },
            Shape::Scalar {
                kind: b,
                numeric_domain: b_domain,
                ..
            },
        ) => a == b && (*a != ComponentValueKind::F64 || a_domain == b_domain),
        (Shape::Record { members: a }, Shape::Record { members: b }) => {
            a.len() == b.len()
                && a.iter().all(|member| {
                    b.iter().any(|column| {
                        member.name == column.name && compatible(&member.shape, &column.shape)
                    })
                })
        }
        (Shape::List { item: a }, Shape::List { item: b }) => compatible(a, b),
        (
            Shape::AssetRef { .. } | Shape::StableAssetRef { .. } | Shape::AssetProductRef { .. },
            Shape::AssetProductRef { .. },
        ) => true,
        _ => false,
    }
}

struct ExpandedRowBudget {
    bytes: usize,
    elements: usize,
}

impl ExpandedRowBudget {
    fn charge_bytes(&mut self, len: usize, copies: usize) -> Result<(), DataTableError> {
        self.bytes = len
            .checked_mul(copies)
            .and_then(|cost| self.bytes.checked_sub(cost))
            .ok_or(DataTableError::Limit("typed table expanded bytes"))?;
        Ok(())
    }

    fn charge_value(
        &mut self,
        value: &ComponentValue,
        copies: usize,
    ) -> Result<(), DataTableError> {
        match value {
            ComponentValue::String(text) => self.charge_bytes(text.len(), copies)?,
            ComponentValue::List(values) => {
                self.elements = values
                    .len()
                    .checked_mul(copies)
                    .and_then(|cost| self.elements.checked_sub(cost))
                    .ok_or(DataTableError::Limit("typed table expanded elements"))?;
                for value in values {
                    self.charge_value(value, copies)?;
                }
            }
            ComponentValue::Map(fields) => {
                for (name, value) in fields {
                    self.charge_bytes(name.len(), copies)?;
                    self.charge_value(value, copies)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn check_expanded_rows(
    table: &DataTableAsset,
    projects: impl Fn(usize) -> bool,
) -> Result<(), DataTableError> {
    let mut budget = ExpandedRowBudget {
        bytes: MAX_TYPED_TABLE_EXPANDED_BYTES,
        elements: MAX_TYPED_TABLE_EXPANDED_ELEMENTS,
    };
    // Charge inherited defaults in one pass per column, without materializing any row.
    for (index, column) in table.columns().iter().enumerate() {
        // The owned table also stores a separate copy of every string primary key.
        if column.name == table.primary_key().name && column.kind == TableFieldType::String {
            for row in table.iter() {
                if let TableKeyRef::String(key) = row.key() {
                    budget.charge_bytes(key.len(), 1)?;
                }
            }
        }
        if !projects(index) {
            continue;
        }
        let mut absent = 0;
        for row in &table.0.rows {
            if matches!(row[index], ComponentValue::Null) {
                absent += 1;
            } else {
                budget.charge_value(&row[index], 1)?;
            }
        }
        let mut present = table.len() - absent;
        if let Some(default) = &column.default
            && absent != 0
        {
            budget.charge_value(default, absent)?;
            present += absent;
        }
        budget.charge_bytes(column.name.len(), present)?;
    }
    Ok(())
}

/// Converts an NTBL primary key to the key type used by a typed table.
pub trait TableKeyType: Ord {
    fn accepts(kind: TableFieldType) -> bool;
    fn from_key(key: TableKeyRef<'_>) -> Option<Self>
    where
        Self: Sized;
}

impl TableKeyType for TableKey {
    fn accepts(kind: TableFieldType) -> bool {
        kind.is_key()
    }
    fn from_key(key: TableKeyRef<'_>) -> Option<Self> {
        Some(key.to_owned())
    }
}

impl TableKeyType for String {
    fn accepts(kind: TableFieldType) -> bool {
        kind == TableFieldType::String
    }
    fn from_key(key: TableKeyRef<'_>) -> Option<Self> {
        match key {
            TableKeyRef::String(value) => Some(value.to_owned()),
            _ => None,
        }
    }
}

macro_rules! integer_keys {
    ($kind:ident, $variant:ident, $($ty:ty),+ $(,)?) => {
        $(impl TableKeyType for $ty {
            fn accepts(kind: TableFieldType) -> bool {
                kind == TableFieldType::$kind
            }

            fn from_key(key: TableKeyRef<'_>) -> Option<Self> {
                match key {
                    TableKeyRef::$variant(value) => value.try_into().ok(),
                    _ => None,
                }
            }
        })+
    };
}

integer_keys!(I64, Int, i8, i16, i32, i64);
integer_keys!(U64, Uint, u8, u16, u32, u64);

/// An owned, fully decoded projection of one table revision.
#[derive(Clone, Debug, PartialEq)]
pub struct TypedDataTable<K, R> {
    table_id: String,
    rows: BTreeMap<K, R>,
}

impl<K: TableKeyType, R: TableRow> TypedDataTable<K, R> {
    /// Checks the expanded row budgets before decoding any owned row.
    pub fn decode(table: &DataTableAsset) -> Result<Self, DataTableError> {
        let kind = table.primary_key().kind;
        if !K::accepts(kind) {
            return Err(DataTableError::TypedKeyType(kind));
        }
        let decode_row = R::prepare_decoder(table)?;
        let mut rows = BTreeMap::new();
        for row in table.iter() {
            let primary_key = row.key();
            let key = K::from_key(primary_key)
                .ok_or_else(|| DataTableError::InvalidTypedKey(primary_key.to_owned()))?;
            let value = decode_row(row).map_err(|source| DataTableError::TypedRow {
                key: primary_key.to_owned(),
                source: Box::new(source),
            })?;
            if rows.insert(key, value).is_some() {
                return Err(DataTableError::DuplicateTypedKey);
            }
        }
        Ok(Self {
            table_id: table.table_id().to_owned(),
            rows,
        })
    }

    /// Replaces the typed rows after the entire candidate has decoded successfully.
    pub fn refresh(&mut self, table: &DataTableAsset) -> Result<(), DataTableError> {
        if self.table_id != table.table_id() {
            return Err(DataTableError::TableIdMismatch {
                expected: self.table_id.clone(),
                actual: table.table_id().to_owned(),
            });
        }
        *self = Self::decode(table)?;
        Ok(())
    }

    #[must_use]
    pub fn table_id(&self) -> &str {
        &self.table_id
    }

    #[must_use]
    pub fn get<Q: Ord + ?Sized>(&self, key: &Q) -> Option<&R>
    where
        K: Borrow<Q>,
    {
        self.rows.get(key)
    }

    #[must_use]
    pub fn contains_key<Q: Ord + ?Sized>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
    {
        self.rows.contains_key(key)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = (&K, &R)> {
        self.rows.iter()
    }

    pub fn keys(&self) -> impl ExactSizeIterator<Item = &K> {
        self.rows.keys()
    }

    pub fn values(&self) -> impl ExactSizeIterator<Item = &R> {
        self.rows.values()
    }
}
