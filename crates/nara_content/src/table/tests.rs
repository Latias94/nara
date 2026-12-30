use nara_core::Vec2;
use nara_reflect::{ComponentValue, SchemaValue};
use serde::Deserialize;

use super::*;

#[test]
fn ron_rejects_repeated_default_keys_before_compiling_later_rows() {
    let default = "d".repeat(4096);
    let source = format!(
        r#"(
        version: 1, table_id: "items", primary_key: "id",
        columns: [(name: "id", kind: String, default: Some("{default}"))],
        rows: [{{}}, {{"id": "other"}}, {{}}, {{"id": 42}}],
    )"#
    );
    assert!(matches!(
        DataTableSource::from_ron(&source),
        Err(DataTableSourceError::Table(DataTableError::DuplicatePrimaryKey {
            first_row_index: 0, row_index: 2, key: TableKey::String(key),
        })) if key == default
    ));
}

#[test]
fn explicit_primary_equal_to_default_counts_as_its_first_use() {
    let source = r#"(
        version: 1, table_id: "items", primary_key: "id",
        columns: [(name: "id", kind: String, default: Some("shared"))],
        rows: [{"id": "shared"}, {}, {}],
    )"#;
    assert!(matches!(
        DataTableSource::from_ron(source),
        Err(DataTableSourceError::Table(DataTableError::DuplicatePrimaryKey {
            first_row_index: 0, row_index: 1, key: TableKey::String(key),
        })) if key == "shared"
    ));
}

#[test]
fn explicit_csv_rejects_repeated_default_keys_before_compiling_later_rows() {
    let default = "d".repeat(4096);
    let column = |name: &str, kind, default| TableColumnDef {
        name: name.to_owned(),
        kind,
        required: true,
        indexed: false,
        default,
    };
    let schema = CsvTableSchema::Explicit {
        table_id: "items",
        primary_key: "id",
        columns: vec![
            column(
                "id",
                TableFieldType::String,
                Some(TableCellValue::String(default.clone())),
            ),
            column("cost", TableFieldType::U64, None),
        ],
    };
    assert!(matches!(
        parse_csv_table("id,cost\n,1\nother,2\n,3\n,invalid\n", schema),
        Err(DataTableSourceError::Table(DataTableError::DuplicatePrimaryKey {
            first_row_index: 0, row_index: 2, key: TableKey::String(key),
        })) if key == default
    ));
}

#[test]
fn ron_literals_follow_the_column_schema() {
    use nara_asset::AssetProductRef;

    #[derive(Deserialize)]
    struct Visuals {
        pos: Vec2,
        tint: nara_core::Color,
        icon: AssetProductRef,
        fallback: AssetProductRef,
    }

    let source = r#"(
        rows: [{"id": 18446744073709551615, "delta": -2, "pos": (1.0, 2.0),
                "ratio": 0.5, "flag": true, "tags": ["a", "b"],
                "tint": (0.1, 0.2, 0.3, 0.4),
                "fallback": "20000000-0000-0000-0000-000000000003",
                "icon": (source: "20000000-0000-0000-0000-000000000001",
                         product: (kind: "subproduct", id: "20000000-0000-0000-0000-000000000002"))}],
        columns: [
            (name: "id", kind: U64), (name: "delta", kind: I64),
            (name: "name", default: Some("shield"), kind: String),
            (name: "pos", kind: Vec2), (name: "ratio", kind: F32), (name: "flag", kind: Bool),
            (name: "tags", kind: StringList),
            (name: "tint", kind: Color), (name: "fallback", kind: AssetRef),
            (name: "icon", kind: AssetRef, default: Some("20000000-0000-0000-0000-000000000003")),
        ],
        version: 1, table_id: "inventory", primary_key: "id",
    )"#;
    let table = DataTableSource::from_ron(source).unwrap().into_table();
    let row = table.get_u64(u64::MAX).unwrap();
    assert_eq!(row.decode::<i32>("delta").unwrap(), -2);
    assert_eq!(row.decode::<String>("name").unwrap(), "shield");
    assert_eq!(row.decode::<Vec2>("pos").unwrap(), Vec2::new(1.0, 2.0));
    assert_eq!(row.decode::<f32>("ratio").unwrap(), 0.5);
    assert!(row.decode::<bool>("flag").unwrap());
    assert_eq!(row.decode::<Vec<String>>("tags").unwrap(), ["a", "b"]);
    let visuals: Visuals = row.deserialize().unwrap();
    assert_eq!(visuals.pos, row.decode::<Vec2>("pos").unwrap());
    assert_eq!(
        visuals.tint,
        row.decode::<nara_core::Color>("tint").unwrap()
    );
    assert_eq!(visuals.icon, row.decode::<AssetProductRef>("icon").unwrap());
    assert_eq!(
        visuals.fallback,
        row.decode::<AssetProductRef>("fallback").unwrap()
    );
    assert_eq!(table.asset_dependencies().len(), 2);
    assert!(!table.asset_dependencies()[0].is_primary());
    assert!(table.asset_dependencies()[1].is_primary());
    #[cfg(feature = "cooked")]
    assert_eq!(
        DataTableAsset::from_cooked(&table.encode_cooked().unwrap()).unwrap(),
        table
    );

    let invalid = source.replace("18446744073709551615", "-1");
    assert!(
        matches!(DataTableSource::from_ron(&invalid), Err(DataTableSourceError::RonCell {
        row_index: Some(0), column, expected: TableFieldType::U64, ..
    }) if column == "id")
    );
    let invalid = source.replace("0.5", "NaN");
    assert!(matches!(
        DataTableSource::from_ron(&invalid),
        Err(DataTableSourceError::Table(DataTableError::InvalidValue {
            row_index: Some(0),
            ..
        }))
    ));
    let duplicate = source.replace("\"flag\": true", "\"flag\": true, \"flag\": false");
    assert!(
        matches!(DataTableSource::from_ron(&duplicate), Err(DataTableSourceError::Ron(error))
        if error.to_string().contains("duplicate map key"))
    );
    let tagged = source.replace("Some(\"shield\")", "Some(String(\"shield\"))");
    assert!(
        matches!(DataTableSource::from_ron(&tagged), Err(DataTableSourceError::RonCell {
        row_index: None, column, ..
    }) if column == "name")
    );
}

#[derive(Debug, PartialEq, Deserialize)]
enum ItemKind {
    #[serde(rename = "heavy-shield")]
    Shield,
    Sword,
}

#[derive(Debug, Deserialize)]
struct GameRow {
    cost: u32,
    delta: i32,
    signed_short: i16,
    unsigned_short: u16,
    signed_byte: i8,
    unsigned_byte: u8,
    kind: ItemKind,
}

impl TableRow for GameRow {
    fn from_row(row: TableRowRef<'_>) -> Result<Self, DataTableError> {
        row.deserialize()
    }
}

#[test]
fn serde_rows_decode_narrow_integers_and_unit_enums_and_ignore_extra_columns() {
    let source = r#"(
        version: 1, table_id: "inventory", primary_key: "id",
        columns: [
            (name: "id", kind: U64), (name: "cost", kind: U64, default: Some(45)),
            (name: "delta", kind: I64), (name: "kind", kind: String),
            (name: "signed_short", kind: I64), (name: "unsigned_short", kind: U64),
            (name: "signed_byte", kind: I64), (name: "unsigned_byte", kind: U64),
            (name: "notes", kind: String),
        ],
        rows: [{"id": 1, "delta": -3, "kind": "heavy-shield", "notes": "designer note",
                "signed_short": -32768, "unsigned_short": 65535, "signed_byte": -128,
                "unsigned_byte": 255}],
    )"#;
    let parse = |text: &str| DataTableSource::from_ron(text).unwrap().into_table();
    let table = parse(source);
    let typed = TypedDataTable::<u32, GameRow>::decode(&table).unwrap();
    let row = typed.get(&1).unwrap();
    assert_eq!(row.cost, 45);
    assert_eq!(row.delta, -3);
    assert_eq!(row.kind, ItemKind::Shield);
    assert_eq!(row.signed_short, i16::MIN);
    assert_eq!(row.unsigned_short, u16::MAX);
    assert_eq!(row.signed_byte, i8::MIN);
    assert_eq!(row.unsigned_byte, u8::MAX);

    for (old, new, diagnostic) in [
        ("Some(45)", "Some(4294967296)", "u32"),
        (
            "U64, default: Some(45)",
            "I64, default: Some(45)",
            "expected table cell type U64",
        ),
        ("-128", "-129", "i8"),
        ("heavy-shield", "unrecognized", "unknown variant"),
        ("\"delta\": -3,", "", "missing field `delta`"),
    ] {
        let invalid = parse(&source.replace(old, new));
        assert!(matches!(TypedDataTable::<u32, GameRow>::decode(&invalid),
            Err(DataTableError::TypedRow { source, .. })
            if matches!(*source, DataTableError::DeserializeRow(ref error) if error.to_string().contains(diagnostic))
        ));
    }
    let large_key = parse(&source.replace("\"id\": 1", "\"id\": 4294967296"));
    assert!(matches!(
        TypedDataTable::<u32, GameRow>::decode(&large_key),
        Err(DataTableError::InvalidTypedKey(TableKey::Uint(4294967296)))
    ));

    let decode = GameRow::prepare_decoder(&table).unwrap();
    let renamed = parse(&source.replace("notes", "description"));
    assert!(matches!(
        decode(renamed.get_u64(1).unwrap()),
        Err(DataTableError::TypedSchema(_))
    ));
}

#[test]
fn prepared_row_decoder_checks_the_schema_before_using_column_offsets() {
    #[derive(SchemaValue)]
    struct Cost {
        cost: u32,
    }

    let parse = |csv: &str| {
        parse_csv_table(
            csv,
            CsvTableSchema::Infer {
                table_id: "items",
                primary_key: "id",
            },
        )
        .unwrap()
        .into_table()
    };
    let table = parse("id,cost\n1,45");
    let decode = Cost::prepare_decoder(&table).unwrap();
    assert_eq!(decode(table.get_u64(1).unwrap()).unwrap().cost, 45);
    let same = parse("id,cost\n1,12");
    assert_eq!(decode(same.get_u64(1).unwrap()).unwrap().cost, 12);
    for other in [parse("cost,id\n45,1"), parse("id\n1")] {
        assert!(matches!(
            decode(other.get_u64(1).unwrap()),
            Err(DataTableError::TypedSchema(_))
        ));
    }
}

#[test]
fn reflected_rows_project_only_the_declared_members() {
    #[derive(SchemaValue)]
    struct Cost {
        cost: u32,
        delta: i32,
    }

    let source = r#"(
        version: 1, table_id: "inventory", primary_key: "id",
        columns: [(name: "id", kind: String), (name: "cost", kind: U64, required: true),
                  (name: "delta", kind: I64, required: true), (name: "notes", kind: String)],
        rows: [{"id": "shield", "cost": 45, "delta": -3, "notes": "designer note"}],
    )"#;
    let table = DataTableSource::from_ron(source).unwrap().into_table();
    let typed = TypedDataTable::<String, Cost>::decode(&table).unwrap();
    let row = typed.get("shield").unwrap();
    assert_eq!((row.cost, row.delta), (45, -3));

    let wrong_kind = source.replace("kind: U64", "kind: I64");
    let wrong_kind = DataTableSource::from_ron(&wrong_kind).unwrap().into_table();
    assert!(matches!(
        TypedDataTable::<String, Cost>::decode(&wrong_kind),
        Err(DataTableError::TypedSchema(_))
    ));
}

#[test]
fn csv_infers_across_records_and_preserves_rfc_4180_quoting() {
    let source = "\u{feff}id,cost,delta,ratio,flag,notes\r\n\
        2,45,1,1,true,\"with, comma\"\r\n\
        1,9,-2,0.5,false,\"line 1\r\nline \"\"2\"\"\"\r\n";
    let table = parse_csv_table(
        source,
        CsvTableSchema::Infer {
            table_id: "items",
            primary_key: "id",
        },
    )
    .unwrap()
    .into_table();
    let kinds = table
        .columns()
        .iter()
        .map(|column| column.kind)
        .collect::<Vec<_>>();
    assert_eq!(
        kinds,
        [
            TableFieldType::U64,
            TableFieldType::U64,
            TableFieldType::I64,
            TableFieldType::F64,
            TableFieldType::Bool,
            TableFieldType::String
        ]
    );
    let first = table.iter().next().unwrap();
    assert_eq!(first.key(), TableKeyRef::Uint(1));
    assert_eq!(
        first.decode::<String>("notes").unwrap(),
        "line 1\r\nline \"2\""
    );
    assert_eq!(first.decode::<f64>("ratio").unwrap(), 0.5);
    assert_eq!(
        table.get_u64(2).unwrap().decode::<String>("notes").unwrap(),
        "with, comma"
    );
}

#[test]
fn csv_applies_explicit_schema_defaults_and_rejects_bad_records() {
    let column = |name: &str, kind, default| TableColumnDef {
        name: name.into(),
        kind,
        required: false,
        indexed: false,
        default,
    };
    let schema = CsvTableSchema::Explicit {
        table_id: "items",
        primary_key: "id",
        columns: vec![
            column("id", TableFieldType::String, None),
            column(
                "label",
                TableFieldType::String,
                Some(TableCellValue::String("default".into())),
            ),
            column("pos", TableFieldType::Vec2, None),
            column("tags", TableFieldType::StringList, None),
        ],
    };
    let table = parse_csv_table(
        "id,label,tags,pos\n007,\"\",,1|2\n008,,a|b,\n",
        schema.clone(),
    )
    .unwrap()
    .into_table();
    let row = table.get_str("007").unwrap();
    assert_eq!(
        row.get("label"),
        Some(&ComponentValue::String(String::new()))
    );
    assert_eq!(row.decode::<Vec2>("pos").unwrap(), Vec2::new(1.0, 2.0));
    let row = table.get_str("008").unwrap();
    assert_eq!(row.decode::<String>("label").unwrap(), "default");
    assert_eq!(row.decode::<Vec<String>>("tags").unwrap(), ["a", "b"]);

    for invalid in [
        "id,label\na",
        "id,label\na,b,c",
        "id,label\na,he\"llo",
        "id,label\na,\"unclosed",
        "id,pos\na,1|2|3",
    ] {
        assert!(
            matches!(parse_csv_table(invalid, schema.clone()), Err(DataTableSourceError::Csv(error)) if error.record == 2)
        );
    }
}
