use nara_asset::AssetProductRef;
use nara_core::{
    Color, Vec2, Vec3, Vec4,
    wire::{BoundedByteWriter, ByteReader, WireError},
};
use nara_reflect::{ComponentCodecError, ComponentValue, SchemaValue};

use super::{
    DataTableAsset, DataTableError, MAX_TABLE_COLUMNS, MAX_TABLE_ROWS, TableColumnSchema,
    TableFieldType, TableKeyRef,
    asset::Row,
    schema::{TableSchema, ValueBudget},
};

const MAGIC: [u8; 4] = *b"NTBL";
const VERSION: u16 = 1;
const SCHEMA_DOMAIN: &[u8] = b"nara.data-table.schema.v1\0";
pub const MAX_TABLE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CookedDataTableError {
    #[error("unsupported NTBL version {0}")]
    UnsupportedVersion(u16),
    #[error("NTBL payload exceeds {MAX_TABLE_BYTES} bytes")]
    TooLarge,
    #[error("invalid NTBL payload: {0}")]
    Invalid(&'static str),
    #[error("NTBL schema hash does not match its column definitions")]
    SchemaHashMismatch,
    #[error(transparent)]
    Table(#[from] DataTableError),
    #[error(transparent)]
    Component(#[from] ComponentCodecError),
    #[error("could not allocate NTBL storage")]
    Allocate(#[from] std::collections::TryReserveError),
}

type Result<T> = std::result::Result<T, CookedDataTableError>;
use CookedDataTableError::Invalid;

impl DataTableAsset {
    /// Encodes NTBL v1. The header holds `NTBL`, `u16` version, the table ID, and the 32-byte
    /// schema hash. The schema holds the `u32` primary-column index and `u32` column count,
    /// followed by `(name, u8 kind, u8 flags, optional default)` in declaration order.
    /// Flag bits 0, 1 and 2 represent required, indexed and default presence respectively.
    /// The hash covers a domain separator and this schema section. A `u32` row count follows,
    /// then rows in primary-key order. Cells use a `u8` presence tag followed by the payload
    /// for their declared kind. Numbers are little-endian, text is `u32`-length-delimited UTF-8,
    /// lists have `u32` counts, and asset links use the standard 32-byte product key.
    pub fn encode_cooked(&self) -> Result<Vec<u8>> {
        let schema = &self.0.schema;
        let mut writer = Writer::default();
        writer.put(&MAGIC)?;
        writer.put(&VERSION.to_le_bytes())?;
        writer.text(&schema.table_id)?;
        writer.put(&self.schema_hash())?;
        writer.schema(schema)?;
        writer.count(self.len())?;
        for row in &self.0.rows {
            for (column, cell) in schema.columns.iter().zip(row) {
                if matches!(cell, ComponentValue::Null) {
                    writer.put(&[0])?;
                } else {
                    writer.put(&[1])?;
                    writer.cell(column.kind, cell)?;
                }
            }
        }
        Ok(writer.0.into_bytes())
    }

    /// Decodes a bounded, canonical NTBL v1 table and derives its indexes and dependencies.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_TABLE_BYTES {
            return Err(CookedDataTableError::TooLarge);
        }
        let mut reader = Reader(ByteReader::new(bytes));
        if reader.array()? != MAGIC {
            return Err(Invalid("incorrect magic"));
        }
        let version = u16::from_le_bytes(reader.array()?);
        if version != VERSION {
            return Err(CookedDataTableError::UnsupportedVersion(version));
        }
        let table_id = reader.text()?.to_owned();
        let schema_hash = reader.array()?;
        let schema_start = reader.0.as_slice();
        let mut budget = ValueBudget::default();
        let schema = reader.schema(table_id, &mut budget)?;
        let schema_bytes = &schema_start[..schema_start.len() - reader.0.remaining()];
        if digest_schema(schema_bytes) != schema_hash {
            return Err(CookedDataTableError::SchemaHashMismatch);
        }

        let count = reader.count(MAX_TABLE_ROWS, schema.columns.len())?;
        schema.check_row_count(count)?;
        let mut rows: Vec<Row> = Vec::new();
        rows.try_reserve_exact(count)?;
        for row_index in 0..count {
            let mut cells = Vec::new();
            cells.try_reserve_exact(schema.columns.len())?;
            for (index, column) in schema.columns.iter().enumerate() {
                let value = if reader.boolean()? {
                    reader.cell(column.kind, &mut budget)?
                } else {
                    schema.check_presence(row_index, index)?;
                    ComponentValue::Null
                };
                cells.push(value);
            }
            let key = schema
                .resolve_cell(&cells, schema.primary)
                .and_then(TableKeyRef::from_value)
                .ok_or(Invalid("row is missing its primary key"))?;
            if rows.last().is_some_and(|row| {
                schema
                    .resolve_cell(row, schema.primary)
                    .and_then(TableKeyRef::from_value)
                    >= Some(key)
            }) {
                return Err(Invalid("rows must be sorted by unique primary keys"));
            }
            rows.push(cells.into_boxed_slice());
        }
        if !reader.0.is_empty() {
            return Err(Invalid("trailing bytes"));
        }
        Ok(Self::from_sorted(schema, rows, schema_hash)?)
    }
}

#[cfg(feature = "authoring")]
pub(super) fn hash_schema(schema: &TableSchema) -> Result<[u8; 32]> {
    let mut writer = Writer::default();
    writer.schema(schema)?;
    Ok(digest_schema(writer.0.as_slice()))
}

fn digest_schema(bytes: &[u8]) -> [u8; 32] {
    *blake3::Hasher::new()
        .update(SCHEMA_DOMAIN)
        .update(bytes)
        .finalize()
        .as_bytes()
}

const KINDS: [TableFieldType; 14] = {
    use TableFieldType::*;
    [
        Bool, I64, U64, F32, F64, String, AssetRef, Vec2, Vec3, Vec4, Color, StringList, I64List,
        F32List,
    ]
};

impl TableFieldType {
    fn list_item(self) -> Option<Self> {
        match self {
            Self::StringList => Some(Self::String),
            Self::I64List => Some(Self::I64),
            Self::F32List => Some(Self::F32),
            _ => None,
        }
    }
}

struct Reader<'a>(ByteReader<'a>);

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        self.0.take(len).map_err(|_| Invalid("truncated payload"))
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        self.0.array().map_err(|_| Invalid("truncated field"))
    }

    fn byte(&mut self) -> Result<u8> {
        self.0.u8().map_err(|_| Invalid("truncated field"))
    }

    fn boolean(&mut self) -> Result<bool> {
        self.0.bool().map_err(|error| match error {
            nara_core::wire::WireError::Truncated => Invalid("truncated field"),
            _ => Invalid("invalid boolean or presence tag"),
        })
    }

    fn length(&mut self) -> Result<usize> {
        Ok(self.0.u32().map_err(|_| Invalid("truncated field"))? as usize)
    }

    fn count(&mut self, limit: usize, min_bytes: usize) -> Result<usize> {
        let count = self.length()?;
        if count > limit || count > self.0.remaining() / min_bytes {
            return Err(Invalid("count exceeds limit or remaining payload"));
        }
        Ok(count)
    }

    fn text(&mut self) -> Result<&'a str> {
        let len = self.length()?;
        std::str::from_utf8(self.take(len)?).map_err(|_| Invalid("invalid UTF-8"))
    }

    fn f32(&mut self) -> Result<f32> {
        self.0.f32_finite().map_err(|err| match err {
            WireError::NonFiniteFloat => Invalid("non-finite float"),
            _ => Invalid("truncated field"),
        })
    }

    fn schema(&mut self, table_id: String, budget: &mut ValueBudget) -> Result<TableSchema> {
        let primary = self.length()?;
        let count = self.count(MAX_TABLE_COLUMNS, 7)?;
        if primary >= count {
            return Err(Invalid("invalid primary-key column index"));
        }
        let mut columns = Vec::with_capacity(count);
        for _ in 0..count {
            let name = self.text()?.to_owned();
            let kind = *KINDS
                .get(usize::from(self.byte()?))
                .ok_or(Invalid("unknown column type"))?;
            let flags = self.byte()?;
            if flags & !7 != 0 {
                return Err(Invalid("unknown column flags"));
            }
            let default = (flags & 4 != 0)
                .then(|| self.cell(kind, budget))
                .transpose()?;
            columns.push(TableColumnSchema {
                name,
                kind,
                required: flags & 1 != 0,
                indexed: flags & 2 != 0,
                default,
            });
        }
        let primary_key = columns[primary].name.clone();
        Ok(TableSchema::new(table_id, &primary_key, columns)?)
    }

    fn cell(&mut self, kind: TableFieldType, budget: &mut ValueBudget) -> Result<ComponentValue> {
        if let Some(item) = kind.list_item() {
            let min_bytes = if item == TableFieldType::I64 { 8 } else { 4 };
            let count = self.count(super::schema::MAX_LIST_ITEMS, min_bytes)?;
            budget.reserve_list(count)?;
            let mut values = Vec::new();
            values.try_reserve_exact(count)?;
            for _ in 0..count {
                values.push(self.scalar(item, budget)?);
            }
            return Ok(ComponentValue::List(values));
        }
        self.scalar(kind, budget)
    }

    fn scalar(&mut self, kind: TableFieldType, budget: &mut ValueBudget) -> Result<ComponentValue> {
        use TableFieldType as Kind;
        budget.reserve_kind(kind)?;
        match kind {
            Kind::Bool => Ok(ComponentValue::Bool(self.boolean()?)),
            Kind::I64 => Ok(ComponentValue::I64(i64::from_le_bytes(self.array()?))),
            Kind::U64 => Ok(ComponentValue::U64(u64::from_le_bytes(self.array()?))),
            Kind::F32 => Ok(self.f32()?.encode()?),
            Kind::F64 => {
                let value = f64::from_le_bytes(self.array()?);
                if !value.is_finite() {
                    return Err(Invalid("non-finite float"));
                }
                Ok(value.encode()?)
            }
            Kind::String => Ok(ComponentValue::String(self.text()?.to_owned())),
            Kind::AssetRef => {
                let key = AssetProductRef::from_bytes(self.array()?)
                    .map_err(|_| Invalid("invalid asset product key"))?;
                budget.reserve_product(key)?;
                Ok(key.encode()?)
            }
            Kind::Vec2 => Ok(Vec2::new(self.f32()?, self.f32()?).encode()?),
            Kind::Vec3 => Ok(Vec3::new(self.f32()?, self.f32()?, self.f32()?).encode()?),
            Kind::Vec4 => {
                Ok(Vec4::new(self.f32()?, self.f32()?, self.f32()?, self.f32()?).encode()?)
            }
            Kind::Color => {
                Ok(Color::rgba(self.f32()?, self.f32()?, self.f32()?, self.f32()?).encode()?)
            }
            Kind::StringList | Kind::I64List | Kind::F32List => {
                Err(Invalid("unexpected list type"))
            }
        }
    }
}

struct Writer(BoundedByteWriter);

impl Default for Writer {
    fn default() -> Self {
        Self(BoundedByteWriter::new(MAX_TABLE_BYTES))
    }
}

impl Writer {
    fn put(&mut self, bytes: &[u8]) -> Result<()> {
        self.0.put_bytes(bytes).map_err(|err| match err {
            WireError::LimitExceeded { .. } | WireError::IntegerOverflow => {
                CookedDataTableError::TooLarge
            }
            _ => Invalid("could not allocate NTBL storage"),
        })
    }

    fn count(&mut self, len: usize) -> Result<()> {
        self.0
            .put_len_u32(len)
            .map_err(|_| CookedDataTableError::TooLarge)
    }

    fn text(&mut self, text: &str) -> Result<()> {
        self.count(text.len())?;
        self.put(text.as_bytes())
    }

    fn schema(&mut self, schema: &TableSchema) -> Result<()> {
        self.count(schema.primary)?;
        self.count(schema.columns.len())?;
        for column in &schema.columns {
            self.text(&column.name)?;
            let flags = u8::from(column.required)
                | (u8::from(column.indexed) << 1)
                | (u8::from(column.default.is_some()) << 2);
            self.put(&[column.kind as u8, flags])?;
            if let Some(value) = &column.default {
                self.cell(column.kind, value)?;
            }
        }
        Ok(())
    }

    fn cell(&mut self, kind: TableFieldType, value: &ComponentValue) -> Result<()> {
        if let Some(item) = kind.list_item() {
            let ComponentValue::List(values) = value else {
                return Err(Invalid("expected a list cell"));
            };
            self.count(values.len())?;
            for value in values {
                self.scalar(item, value)?;
            }
            return Ok(());
        }
        self.scalar(kind, value)
    }

    fn scalar(&mut self, kind: TableFieldType, value: &ComponentValue) -> Result<()> {
        use TableFieldType as Kind;
        match (kind, value) {
            (Kind::Bool, ComponentValue::Bool(value)) => self.put(&[u8::from(*value)]),
            (Kind::I64, ComponentValue::I64(value)) => self.put(&value.to_le_bytes()),
            (Kind::U64, ComponentValue::U64(value)) => self.put(&value.to_le_bytes()),
            (Kind::F32, ComponentValue::F64(value)) => {
                self.put(&(value.get() as f32).to_le_bytes())
            }
            (Kind::F64, ComponentValue::F64(value)) => self.put(&value.get().to_le_bytes()),
            (Kind::String, ComponentValue::String(value)) => self.text(value),
            (Kind::AssetRef, value) => {
                self.put(&AssetProductRef::decode(value.into(), "asset ref")?.to_bytes())
            }
            (Kind::Vec2, value) => self.vector(value, &["x", "y"]),
            (Kind::Vec3, value) => self.vector(value, &["x", "y", "z"]),
            (Kind::Vec4, value) => self.vector(value, &["x", "y", "z", "w"]),
            (Kind::Color, value) => self.vector(value, &["r", "g", "b", "a"]),
            _ => Err(Invalid("cell type does not match its column")),
        }
    }

    fn vector(&mut self, value: &ComponentValue, names: &[&str]) -> Result<()> {
        for &name in names {
            self.put(&f32::decode(value.field(name)?.into(), name)?.to_le_bytes())?;
        }
        Ok(())
    }
}
