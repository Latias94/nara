use std::{borrow::Cow, collections::BTreeSet, str::FromStr};

use nara_asset::{AssetProductRef, ImportedProductId};

use crate::csv::{CsvError, Field, Records};

use super::{
    DataTableError, DataTableSource, DataTableSourceError, MAX_DATA_TABLE_SOURCE_BYTES,
    MAX_TABLE_COLUMNS, TableCellValue, TableColumnDef, TableFieldType,
    schema::{MAX_LIST_ITEMS, check_row_count},
};

/// Supplies the table identity and how to determine the CSV column types.
#[derive(Clone, Debug)]
pub enum CsvTableSchema<'a> {
    /// Infers scalar types from all present cells in each column.
    Infer {
        table_id: &'a str,
        primary_key: &'a str,
    },
    /// Uses the supplied column types, defaults and indexes.
    Explicit {
        table_id: &'a str,
        primary_key: &'a str,
        columns: Vec<TableColumnDef>,
    },
}

/// Parses a CSV table with a header, RFC 4180 quoting, and CRLF or LF record endings.
///
/// An unquoted empty field is absent. `""` is an explicit empty text or list value.
/// Inference considers `Bool`, `U64`, `I64`, `F64`, and `String`, in that order, and
/// restricts the primary key to the supported key types. Use an explicit `String`
/// column for numeric text such as identifiers with leading zeros.
///
/// With explicit column types, vectors, colors and lists use `|` between items, and
/// asset references use a source UUID or `source-uuid/product-uuid`.
pub fn parse_csv_table(
    csv: &str,
    schema: CsvTableSchema<'_>,
) -> Result<DataTableSource, DataTableSourceError> {
    if csv.len() > MAX_DATA_TABLE_SOURCE_BYTES {
        return Err(DataTableSourceError::SourceTooLarge);
    }

    let (table_id, primary_key, columns) = match schema {
        CsvTableSchema::Infer {
            table_id,
            primary_key,
        } => (table_id, primary_key, None),
        CsvTableSchema::Explicit {
            table_id,
            primary_key,
            columns,
        } => {
            if columns.len() > MAX_TABLE_COLUMNS {
                return Err(DataTableError::Limit("column count").into());
            }
            (table_id, primary_key, Some(columns))
        }
    };
    let mut input = Records::new(csv);
    let header = input
        .next_record(MAX_TABLE_COLUMNS)?
        .ok_or_else(|| input.error("expected a header"))?;
    let mut names = BTreeSet::new();
    for name in header.iter().map(|field| field.text.as_ref()) {
        if name.is_empty() {
            return Err(DataTableError::EmptyColumnName.into());
        }
        if !names.insert(name) {
            return Err(DataTableError::DuplicateColumn(name.to_owned()).into());
        }
        if let Some(columns) = &columns
            && !columns.iter().any(|column| column.name == name)
        {
            return Err(input.error(format!("unknown column '{name}'")).into());
        }
    }

    let width = header.len();
    let schema_width = columns
        .as_ref()
        .map_or(width, |columns| columns.len().max(width));
    let mut records = Vec::new();
    while let Some(record) = input.next_record(width)? {
        if record.len() != width {
            return Err(input
                .error(format!("expected {width} fields, found {}", record.len()))
                .into());
        }
        check_row_count(records.len() + 1, schema_width)?;
        records.push(record);
    }

    let columns = columns.unwrap_or_else(|| {
        header
            .iter()
            .enumerate()
            .map(|(index, field)| TableColumnDef {
                name: field.text.to_string(),
                kind: infer_kind(&records, index, field.text == primary_key),
                required: records.iter().all(|record| !record[index].is_missing()),
                indexed: false,
                default: None,
            })
            .collect()
    });
    let rows = records.into_iter().map(|record| {
        header.iter().zip(record).filter_map(|(name, field)| {
            (!field.is_missing()).then_some((name.text.as_ref(), field.text))
        })
    });
    DataTableSource::from_rows(
        table_id.to_owned(),
        primary_key,
        columns,
        rows,
        |cell, column, row| {
            parse_cell(cell, column.kind).map_err(|message| {
                CsvError::new(
                    row + 2,
                    format!(
                        "column '{}' expects {:?}: {message}",
                        column.name, column.kind
                    ),
                )
                .into()
            })
        },
    )
}

fn infer_kind(records: &[Vec<Field<'_>>], index: usize, primary_key: bool) -> TableFieldType {
    let cells = || {
        records
            .iter()
            .map(|record| &record[index])
            .filter(|field| !field.is_missing())
            .map(|field| field.text.trim())
    };
    if cells().next().is_none() {
        return TableFieldType::String;
    }
    if !primary_key && cells().all(|cell| cell.parse::<bool>().is_ok()) {
        TableFieldType::Bool
    } else if cells().all(|cell| cell.parse::<u64>().is_ok()) {
        TableFieldType::U64
    } else if cells().all(|cell| cell.parse::<i64>().is_ok()) {
        TableFieldType::I64
    } else if !primary_key
        && cells().any(|cell| cell.contains(['.', 'e', 'E']))
        && cells().all(|cell| cell.parse::<f64>().is_ok_and(f64::is_finite))
    {
        TableFieldType::F64
    } else {
        TableFieldType::String
    }
}

fn parse_cell(text: Cow<'_, str>, kind: TableFieldType) -> Result<TableCellValue, &'static str> {
    use TableCellValue as Cell;
    let value = text.as_ref();
    match kind {
        TableFieldType::Bool => scalar(value).map(Cell::Bool),
        TableFieldType::I64 => scalar(value).map(Cell::I64),
        TableFieldType::U64 => scalar(value).map(Cell::U64),
        TableFieldType::F32 => scalar(value).map(Cell::F32),
        TableFieldType::F64 => scalar(value).map(Cell::F64),
        TableFieldType::String => Ok(Cell::String(text.into_owned())),
        TableFieldType::AssetRef => match value.trim().split_once('/') {
            Some((source, product)) => {
                let source = scalar(source)?;
                let product = ImportedProductId::parse_subproduct(product)
                    .map_err(|_| "invalid subproduct UUID")?;
                Ok(Cell::AssetProduct(AssetProductRef::from_asset_id(
                    source, product,
                )))
            }
            None => scalar(value).map(Cell::AssetRef),
        },
        TableFieldType::Vec2 => vector(value).map(|[x, y]| Cell::Vec2(x, y)),
        TableFieldType::Vec3 => vector(value).map(|[x, y, z]| Cell::Vec3(x, y, z)),
        TableFieldType::Vec4 => vector(value).map(|[x, y, z, w]| Cell::Vec4(x, y, z, w)),
        TableFieldType::Color => vector(value).map(|[r, g, b, a]| Cell::Color(r, g, b, a)),
        TableFieldType::StringList => list(value, |item| Ok(item.to_owned())).map(Cell::StringList),
        TableFieldType::I64List => list(value, scalar).map(Cell::I64List),
        TableFieldType::F32List => list(value, scalar).map(Cell::F32List),
    }
}

fn scalar<T: FromStr>(value: &str) -> Result<T, &'static str> {
    value.trim().parse().map_err(|_| "invalid literal")
}

fn vector<const N: usize>(value: &str) -> Result<[f32; N], &'static str> {
    let mut parts = value.split('|');
    let mut vector = [0.0; N];
    for component in &mut vector {
        *component = scalar(parts.next().ok_or("too few components")?)?;
    }
    if parts.next().is_some() {
        return Err("too many components");
    }
    Ok(vector)
}

fn list<T>(
    value: &str,
    parse: impl Fn(&str) -> Result<T, &'static str>,
) -> Result<Vec<T>, &'static str> {
    if value.is_empty() {
        return Ok(Vec::new());
    }
    let parts = value.split('|');
    if parts.clone().nth(MAX_LIST_ITEMS).is_some() {
        return Err("too many list items");
    }
    parts.map(parse).collect()
}
