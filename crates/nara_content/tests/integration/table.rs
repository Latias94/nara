use nara_content::table::{DataTableAsset, DataTableError, TableRow, TableRowRef, TypedDataTable};
#[cfg(feature = "authoring")]
use nara_content::table::{
    DataTableSource, DataTableSourceError, MAX_DATA_TABLE_SOURCE_BYTES, TableFieldType, TableKey,
    TableKeyRef,
};
#[cfg(feature = "authoring")]
use nara_reflect::ComponentValue;
use nara_reflect::SchemaValue;

#[cfg(any(feature = "authoring", feature = "runtime"))]
const COLUMNS: &str = r#"
    (name: "id", kind: String),
    (name: "cost", kind: I64, required: true),
    (name: "rarity", kind: U64, indexed: true, default: Some(0)),
    (name: "description", kind: String),
"#;

#[cfg(any(feature = "authoring", feature = "runtime"))]
fn document(columns: &str, rows: &str) -> String {
    format!(
        r#"(version: 1, table_id: "inventory", primary_key: "id", columns: [{columns}], rows: [{rows}])"#
    )
}

#[cfg(feature = "authoring")]
fn parse(columns: &str, rows: &str) -> DataTableAsset {
    DataTableSource::from_ron(&document(columns, rows))
        .unwrap()
        .into_table()
}

#[cfg(feature = "authoring")]
fn invalid(columns: &str, rows: &str) -> DataTableError {
    match DataTableSource::from_ron(&document(columns, rows)).unwrap_err() {
        DataTableSourceError::Table(error) => error,
        error => panic!("expected a validation error: {error}"),
    }
}

#[cfg(feature = "authoring")]
#[test]
fn strict_validation_reports_authored_rows_and_declared_types() {
    let duplicate = invalid(
        COLUMNS,
        r#"
        {"id": "z", "cost": 1},
        {"id": "a", "cost": 2},
        {"id": "z", "cost": 3},
    "#,
    );
    assert!(
        matches!(duplicate, DataTableError::DuplicatePrimaryKey { row_index: 2, first_row_index: 0, key: TableKey::String(key) } if key == "z")
    );
    assert!(
        matches!(invalid(COLUMNS, r#"{"id": "shield"}"#), DataTableError::MissingRequiredColumn { row_index: 0, column } if column == "cost")
    );
    assert!(
        matches!(invalid(COLUMNS, r#"{"cost": 4}"#), DataTableError::MissingRequiredColumn { row_index: 0, column } if column == "id")
    );
    assert!(
        matches!(invalid(COLUMNS, r#"{"id": "a", "cost": 1, "gold": true}"#), DataTableError::UnknownRowColumn { row_index: 0, column } if column == "gold")
    );
    assert!(matches!(
        DataTableSource::from_ron(&document(COLUMNS, r#"{"id": "a", "cost": "bad"}"#)),
        Err(DataTableSourceError::RonCell {
            row_index: Some(0),
            expected: TableFieldType::I64,
            ..
        })
    ));
    assert!(matches!(
        DataTableSource::from_ron(&document(COLUMNS, r#"{"id": 1, "cost": 1}"#)),
        Err(DataTableSourceError::RonCell {
            row_index: Some(0),
            expected: TableFieldType::String,
            ..
        })
    ));
    assert!(matches!(
        invalid(r#"(name:"id", kind:Bool)"#, ""),
        DataTableError::InvalidPrimaryKeyType { .. }
    ));
    assert!(matches!(
        invalid(r#"(name:"not_id", kind:U64)"#, ""),
        DataTableError::UnknownPrimaryKey(_)
    ));
    assert!(matches!(
        invalid(r#"(name:"id", kind:U64), (name:"id", kind:String)"#, ""),
        DataTableError::DuplicateColumn(_)
    ));
    assert!(
        matches!(invalid(r#"(name:"id", kind:U64), (name:"bad", kind:F64, indexed:true)"#, ""), DataTableError::InvalidIndexType { column, .. } if column == "bad")
    );
    assert!(matches!(
        DataTableSource::from_ron(&document(
            r#"(name:"id", kind:U64), (name:"bad", kind:F32, default:Some("bad"))"#,
            ""
        )),
        Err(DataTableSourceError::RonCell {
            row_index: None,
            expected: TableFieldType::F32,
            ..
        })
    ));
    for (kind, cell) in [
        ("F32", "NaN"),
        ("F64", "inf"),
        ("F32List", "[1.0, -inf]"),
        ("Vec3", "(1.0, NaN, 2.0)"),
    ] {
        let error = invalid(
            &format!(r#"(name:"id", kind:U64), (name:"bad", kind:{kind})"#),
            &format!(r#"{{"id": 1, "bad": {cell}}}"#),
        );
        assert!(
            matches!(error, DataTableError::InvalidValue { row_index: Some(0), column, .. } if column == "bad")
        );
    }
    let source = document(COLUMNS, "");
    for (original, replacement) in [
        ("version: 1", "version: 1, unexpected: true"),
        ("kind: String", "kind: String, unexpected: true"),
    ] {
        assert!(matches!(
            DataTableSource::from_ron(&source.replace(original, replacement)),
            Err(DataTableSourceError::Ron(_))
        ));
    }
    assert!(matches!(
        DataTableSource::from_ron(&source.replace("inventory", "")),
        Err(DataTableSourceError::Table(DataTableError::EmptyTableId))
    ));
    assert!(matches!(
        DataTableSource::from_ron(&source.replace("version: 1", "version: 2")),
        Err(DataTableSourceError::UnsupportedVersion(2))
    ));
    assert!(matches!(
        DataTableSource::from_ron(&document(COLUMNS, r#"{"id": "a", "cost": 2, "cost": 1}"#)),
        Err(DataTableSourceError::Ron(error)) if error.to_string().contains("duplicate map key")
    ));
    assert!(matches!(
        DataTableSource::from_ron(&" ".repeat(MAX_DATA_TABLE_SOURCE_BYTES + 1)),
        Err(DataTableSourceError::SourceTooLarge)
    ));
}

#[cfg(feature = "authoring")]
#[test]
fn primary_and_secondary_queries_use_homogeneous_keys_and_schema_defaults() {
    let table = parse(
        COLUMNS,
        r#"
        {"id": "z", "cost": -2, "rarity": 2},
        {"id": "b", "cost": 4},
        {"id": "a", "cost": 2, "rarity": 2},
    "#,
    );
    let keys = |rows: Vec<TableRowRef<'_>>| {
        rows.into_iter()
            .map(|row| row.key().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(table.table_id(), "inventory");
    assert_eq!(table.primary_key().name, "id");
    assert_eq!(table.len(), 3);
    assert_eq!(
        keys(table.iter().collect()),
        [
            TableKey::String("a".into()),
            TableKey::String("b".into()),
            TableKey::String("z".into())
        ]
    );
    assert_eq!(
        table.get_str("z").unwrap().get("cost"),
        Some(&ComponentValue::I64(-2))
    );
    assert_eq!(
        table
            .get(&TableKey::String("b".into()))
            .unwrap()
            .decode::<u64>("rarity")
            .unwrap(),
        0
    );
    assert_eq!(
        table
            .get_str("b")
            .unwrap()
            .decode::<Option<String>>("description")
            .unwrap(),
        None
    );
    assert!(table.get_str("absent").is_none());
    assert!(table.get_i64(2).is_none());
    assert_eq!(
        keys(table.find_by_index("rarity", &TableKey::Uint(2)).unwrap()),
        [TableKey::String("a".into()), TableKey::String("z".into())]
    );
    assert_eq!(
        keys(table.find_by_index("rarity", &TableKey::Uint(0)).unwrap()),
        [TableKey::String("b".into())]
    );
    assert!(
        table
            .find_by_index("rarity", &TableKey::Uint(9))
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        table.find_by_index("rarity", &TableKey::Int(2)),
        Err(DataTableError::IndexKeyType { .. })
    ));
    assert!(matches!(
        table.find_by_index("cost", &TableKey::Int(2)),
        Err(DataTableError::NotIndexed(_))
    ));
    assert!(matches!(
        table.find_by_index("unknown", &TableKey::Int(2)),
        Err(DataTableError::UnknownColumn(_))
    ));

    let signed = parse(r#"(name:"id", kind:I64)"#, r#"{"id":1}, {"id":-1}"#);
    assert_eq!(signed.get_i64(-1).unwrap().key(), TableKeyRef::Int(-1));
    assert!(signed.get_u64(1).is_none());
    let unsigned = parse(r#"(name:"id", kind:U64)"#, r#"{"id":18446744073709551615}"#);
    assert_eq!(
        unsigned.get_u64(u64::MAX).unwrap().key(),
        TableKeyRef::Uint(u64::MAX)
    );
}

#[derive(Debug, PartialEq, SchemaValue)]
struct InventoryRow {
    id: String,
    cost: i32,
    rarity: u64,
    description: Option<String>,
}

#[cfg(any(feature = "authoring", feature = "runtime"))]
#[derive(Debug, PartialEq)]
struct Cost(i64);

#[cfg(any(feature = "authoring", feature = "runtime"))]
impl TableRow for Cost {
    fn from_row(row: TableRowRef<'_>) -> Result<Self, DataTableError> {
        Ok(Self(row.decode("cost")?))
    }
}

#[cfg(feature = "authoring")]
#[test]
fn typed_tables_validate_schema_and_refresh_only_after_every_row_decodes() {
    let rows = r#"{"id": "sword", "cost": 8, "description": "sharp"}"#;
    let table = parse(COLUMNS, rows);
    let mut typed = TypedDataTable::<String, InventoryRow>::decode(&table).unwrap();
    assert_eq!(
        typed.get("sword"),
        Some(&InventoryRow {
            id: "sword".into(),
            cost: 8,
            rarity: 0,
            description: Some("sharp".into())
        })
    );
    assert!(matches!(
        TypedDataTable::<i64, InventoryRow>::decode(&table),
        Err(DataTableError::TypedKeyType(TableFieldType::String))
    ));
    assert_eq!(
        TypedDataTable::<String, Cost>::decode(&table)
            .unwrap()
            .get("sword"),
        Some(&Cost(8))
    );

    let broken = parse(
        COLUMNS,
        r#"
        {"id": "axe", "cost": 6},
        {"id": "sword", "cost": 2147483648},
    "#,
    );
    assert!(
        matches!(typed.refresh(&broken), Err(DataTableError::TypedRow { key: TableKey::String(id), .. }) if id == "sword")
    );
    assert_eq!(typed.get("sword").unwrap().cost, 8);
    assert!(typed.get("axe").is_none());
    let wrong_schema = parse(&COLUMNS.replace("kind: I64", "kind: F64"), "");
    assert!(wrong_schema.is_empty());
    assert!(matches!(
        typed.refresh(&wrong_schema),
        Err(DataTableError::TypedSchema(_))
    ));
    assert_eq!(typed.len(), 1);
    let fixed = parse(COLUMNS, r#"{"id": "axe", "cost": 32}"#);
    typed.refresh(&fixed).unwrap();
    assert_eq!(typed.get("axe").unwrap().description, None);
    assert_eq!(typed.get("axe").unwrap().cost, 32);
}

#[cfg(feature = "authoring")]
#[test]
fn typed_projection_prepares_its_shape_once_and_keeps_row_errors() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SHAPES: AtomicUsize = AtomicUsize::new(0);

    fn default_count() -> u32 {
        SHAPES.fetch_add(1, Ordering::Relaxed);
        7
    }

    #[derive(Debug, PartialEq, SchemaValue)]
    struct Row {
        id: String,
        #[schema(default = default_count())]
        count: u32,
        #[schema(choices("fresh", "old"))]
        condition: String,
    }

    let columns = r#"(name:"condition", kind:String, required:true), (name:"id", kind:String)"#;
    let table = parse(
        columns,
        r#"{"id": "b", "condition": "old"}, {"id": "a", "condition": "fresh"}"#,
    );
    let typed = TypedDataTable::<String, Row>::decode(&table).unwrap();
    assert_eq!(SHAPES.load(Ordering::Relaxed), 1);
    assert!(typed.contains_key("a"));
    assert!(!typed.contains_key("missing"));
    assert_eq!(
        typed.keys().map(String::as_str).collect::<Vec<_>>(),
        ["a", "b"]
    );
    assert_eq!(
        typed.values().map(|row| row.count).collect::<Vec<_>>(),
        [7, 7]
    );

    let invalid = parse(columns, r#"{"id": "a", "condition": "broken"}"#);
    let value = ComponentValue::map([("id", "a".into()), ("condition", "broken".into())]);
    let expected = Row::decode((&value).into(), "<table row>").unwrap_err();
    assert!(matches!(
        TypedDataTable::<String, Row>::decode(&invalid),
        Err(DataTableError::TypedRow { key: TableKey::String(key), source })
            if key == "a" && source.to_string() == expected.to_string()
    ));
}

#[cfg(feature = "authoring")]
#[test]
fn borrowed_index_results_keep_exact_lengths_and_outlive_the_query() {
    let table = parse(
        r#"(name:"id", kind:String), (name:"group", kind:String, indexed:true, default:Some("shared"))"#,
        r#"{"id":"c"}, {"id":"b", "group":"other"}, {"id":"a", "group":"shared"}"#,
    );
    let mut rows = {
        let query = String::from("shared");
        table.find_by_index_str("group", &query).unwrap()
    };
    assert_eq!(rows.len(), 2);
    assert_eq!(rows.next().unwrap().key(), TableKeyRef::String("a"));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows.next().unwrap().key(), TableKeyRef::String("c"));
    assert!(rows.next().is_none());
    assert_eq!(
        table.find_by_index_str("group", "unknown").unwrap().len(),
        0
    );
    assert!(matches!(
        table.find_by_index_ref("group", TableKeyRef::Uint(0)),
        Err(DataTableError::IndexKeyType { .. })
    ));
}

#[cfg(all(feature = "cooked", feature = "authoring"))]
mod cooked {
    use nara_asset::AssetProductRef;
    use nara_content::table::{CookedDataTableError, MAX_TABLE_BYTES};
    use nara_core::{AssetId, Color, Vec2, Vec3, Vec4};

    use super::*;

    const WIDE_COLUMNS: &str = r#"
        (name:"id", kind:U64),
        (name:"enabled", kind:Bool),
        (name:"i64", kind:I64),
        (name:"f32", kind:F32),
        (name:"f64", kind:F64),
        (name:"label", kind:String),
        (name:"icon", kind:AssetRef, default:Some("20000000-0000-0000-0000-000000000010")),
        (name:"offset", kind:Vec2),
        (name:"direction", kind:Vec3),
        (name:"vector", kind:Vec4),
        (name:"tint", kind:Color),
        (name:"tags", kind:StringList),
        (name:"ints", kind:I64List),
        (name:"floats", kind:F32List),
    "#;
    const FIRST_ROW: &str = r#"{
        "id": 1, "enabled": true, "i64": -9, "f32": -0.0, "f64": 1.25,
        "label": "守り", "offset": (1.0, 2.0), "direction": (1.0, 2.0, 3.0),
        "vector": (1.0, 2.0, 3.0, 4.0), "tint": (0.0, 0.5, 1.0, 1.0),
        "tags": ["blade", "shiny"], "ints": [-4, 3], "floats": [0.5, 1.0],
    }"#;
    const SECOND_ROW: &str = r#"{"id": 2, "icon": (source:"20000000-0000-0000-0000-000000000008", product:(kind:"subproduct", id:"20000000-0000-0000-0000-000000000009"))}"#;

    #[test]
    fn ntbl_reencodes_every_type_and_keeps_schema_hash_independent_of_row_order() {
        let table = parse(WIDE_COLUMNS, &format!("{SECOND_ROW},{FIRST_ROW}"));
        let bytes = table.encode_cooked().unwrap();
        let decoded = DataTableAsset::from_cooked(&bytes).unwrap();
        assert_eq!(decoded, table);
        assert_eq!(decoded.encode_cooked().unwrap(), bytes);
        assert_eq!(
            parse(WIDE_COLUMNS, &format!("{FIRST_ROW},{SECOND_ROW}"))
                .encode_cooked()
                .unwrap(),
            bytes
        );
        assert_eq!(
            parse(WIDE_COLUMNS, FIRST_ROW).schema_hash(),
            decoded.schema_hash()
        );
        assert_ne!(
            parse(
                &WIDE_COLUMNS.replace("kind:Bool", "kind:Bool, default:Some(false)"),
                FIRST_ROW
            )
            .schema_hash(),
            decoded.schema_hash()
        );

        let row = decoded.get_u64(1).unwrap();
        assert!(row.decode::<bool>("enabled").unwrap());
        assert_eq!(row.decode::<i64>("i64").unwrap(), -9);
        assert_eq!(
            row.decode::<f32>("f32").unwrap().to_bits(),
            (-0.0_f32).to_bits()
        );
        assert_eq!(row.decode::<f64>("f64").unwrap(), 1.25);
        assert_eq!(row.decode::<String>("label").unwrap(), "守り");
        assert_eq!(row.decode::<Vec2>("offset").unwrap(), Vec2::new(1., 2.));
        assert_eq!(
            row.decode::<Vec3>("direction").unwrap(),
            Vec3::new(1., 2., 3.)
        );
        assert_eq!(
            row.decode::<Vec4>("vector").unwrap(),
            Vec4::new(1., 2., 3., 4.)
        );
        assert_eq!(
            row.decode::<Color>("tint").unwrap(),
            Color::rgba(0., 0.5, 1., 1.)
        );
        assert_eq!(
            row.decode::<Vec<String>>("tags").unwrap(),
            ["blade", "shiny"]
        );
        assert_eq!(row.decode::<Vec<i64>>("ints").unwrap(), [-4, 3]);
        assert_eq!(row.decode::<Vec<f32>>("floats").unwrap(), [0.5, 1.]);
        let fallback: AssetId = "20000000-0000-0000-0000-000000000010".parse().unwrap();
        assert_eq!(row.decode::<AssetId>("icon").unwrap(), fallback);
        let product = decoded
            .get_u64(2)
            .unwrap()
            .decode::<AssetProductRef>("icon")
            .unwrap();
        assert!(!product.is_primary());
        assert_eq!(
            product.source_id(),
            "20000000-0000-0000-0000-000000000008".parse().unwrap()
        );
        assert_eq!(
            decoded.asset_dependencies(),
            [product, AssetProductRef::primary(fallback)]
        );
    }

    #[test]
    fn ntbl_rejects_invalid_framing_hashes_counts_order_and_nonfinite_cells() {
        let table = parse(
            r#"(name:"id", kind:I64), (name:"weight", kind:F32)"#,
            r#"
            {"id": 1, "weight": 1.0}, {"id": 2, "weight": 2.0},
        "#,
        );
        let bytes = table.encode_cooked().unwrap();
        assert_eq!(&bytes[..6], b"NTBL\x01\x00");
        for len in 0..bytes.len() {
            assert!(
                DataTableAsset::from_cooked(&bytes[..len]).is_err(),
                "accepted prefix length {len}"
            );
        }
        let mut changed = bytes.clone();
        changed[0] = b'?';
        assert!(DataTableAsset::from_cooked(&changed).is_err());
        changed = bytes.clone();
        changed[4..6].copy_from_slice(&3_u16.to_le_bytes());
        assert!(matches!(
            DataTableAsset::from_cooked(&changed),
            Err(CookedDataTableError::UnsupportedVersion(3))
        ));

        let hash = 10 + table.table_id().len();
        let schema = hash + 32;
        let row_size = 1 + 8 + 1 + 4;
        let row_start = bytes.len() - 2 * row_size;
        changed = bytes.clone();
        changed[hash] ^= 1;
        assert!(matches!(
            DataTableAsset::from_cooked(&changed),
            Err(CookedDataTableError::SchemaHashMismatch)
        ));
        for count in [6, schema, schema + 4, row_start - 4] {
            changed = bytes.clone();
            changed[count..count + 4].copy_from_slice(&u32::MAX.to_le_bytes());
            assert!(DataTableAsset::from_cooked(&changed).is_err());
        }
        changed = bytes.clone();
        changed[row_start..].rotate_left(row_size);
        assert!(DataTableAsset::from_cooked(&changed).is_err());
        changed = bytes.clone();
        changed.copy_within(row_start..row_start + row_size, row_start + row_size);
        assert!(DataTableAsset::from_cooked(&changed).is_err());
        changed = bytes.clone();
        changed[row_start] = 2;
        assert!(DataTableAsset::from_cooked(&changed).is_err());
        changed = bytes.clone();
        let end = changed.len();
        changed[end - 4..].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(DataTableAsset::from_cooked(&changed).is_err());
        changed = bytes;
        changed.push(0);
        assert!(DataTableAsset::from_cooked(&changed).is_err());

        let mut list = parse(
            r#"(name:"id", kind:U64), (name:"tags", kind:StringList)"#,
            r#"{"id":1, "tags":[]}"#,
        )
        .encode_cooked()
        .unwrap();
        let size = list.len();
        list[size - 4..].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(DataTableAsset::from_cooked(&list).is_err());
        assert!(matches!(
            DataTableAsset::from_cooked(&vec![0; MAX_TABLE_BYTES + 1]),
            Err(CookedDataTableError::TooLarge)
        ));
    }

    #[test]
    fn ntbl_bounds_reflection_allocations_for_compact_product_keys() {
        let table = parse(
            r#"(name:"id", kind:U64), (name:"icon", kind:AssetRef)"#,
            SECOND_ROW,
        );
        let mut bytes = table.encode_cooked().unwrap();
        let row_start = bytes.len() - (1 + 8 + 1 + 32);
        let product = table.asset_dependencies()[0].to_bytes();
        bytes.truncate(row_start);
        let row_count = 12_000_u32;
        bytes[row_start - 4..].copy_from_slice(&row_count.to_le_bytes());
        for index in 0..u64::from(row_count) {
            bytes.push(1);
            bytes.extend(index.to_le_bytes());
            bytes.push(1);
            bytes.extend(product);
        }
        assert!(matches!(
            DataTableAsset::from_cooked(&bytes),
            Err(CookedDataTableError::Table(DataTableError::Limit(
                "reflected record count"
            )))
        ));
    }

    #[cfg(feature = "cook")]
    #[test]
    fn importer_emits_deduplicated_weak_dependency_edges_and_ntbl() {
        use nara_asset::{
            AssetDependencyKind, AssetMeta, DATA_TABLE_EXTENSIONS, DATA_TABLE_IMPORTER,
            ImportContext, ImporterRegistry, NpakEntryKind,
        };
        use nara_content::table::register_data_table_importer;

        let mut registry = ImporterRegistry::new();
        register_data_table_importer(&mut registry).unwrap();
        let importer = registry.get(DATA_TABLE_IMPORTER).unwrap();
        assert_eq!(importer.extensions(), DATA_TABLE_EXTENSIONS);
        assert_eq!(importer.version(), "nara.data-table.ntbl.v1.weak-refs");
        let meta = AssetMeta::from_ron(r#"AssetMeta(id:"20000000-0000-0000-0000-000000000024", importer:"nara.data-table", settings:())"#).unwrap();
        let third = SECOND_ROW.replace("\"id\": 2", "\"id\": 3");
        let source = document(WIDE_COLUMNS, &format!("{FIRST_ROW},{SECOND_ROW},{third}"));
        let bundle = registry
            .import(source.as_bytes(), &ImportContext::new(&meta, "desktop"))
            .unwrap();
        assert_eq!(bundle.primary().kind, NpakEntryKind::DataTable);
        let decoded = DataTableAsset::from_cooked(&bundle.primary().bytes).unwrap();
        let product = decoded
            .get_u64(2)
            .unwrap()
            .decode::<AssetProductRef>("icon")
            .unwrap();
        assert_eq!(
            decoded.asset_dependencies(),
            [
                product,
                AssetProductRef::primary("20000000-0000-0000-0000-000000000010".parse().unwrap())
            ]
        );
        assert!(bundle.primary().dependencies.is_empty());
        let edges = importer.product_dependency_edges(bundle.primary()).unwrap();
        assert!(
            edges
                .iter()
                .map(|edge| edge.target)
                .eq(decoded.asset_dependencies().iter().copied())
        );
        assert!(
            edges
                .iter()
                .all(|edge| edge.kind == AssetDependencyKind::Weak)
        );
    }
}

#[cfg(feature = "cooked")]
mod fixtures {
    use super::*;
    use nara_content::table::{MAX_TYPED_TABLE_EXPANDED_BYTES, MAX_TYPED_TABLE_EXPANDED_ELEMENTS};

    fn text(bytes: &mut Vec<u8>, value: &str) {
        bytes.extend(u32::try_from(value.len()).unwrap().to_le_bytes());
        bytes.extend(value.as_bytes());
    }

    fn column(schema: &mut Vec<u8>, name: &str, kind: u8, flags: u8) {
        text(schema, name);
        schema.extend([kind, flags]);
    }

    // Build canonical NTBL v1 fixtures independently of RON and the authoring encoder.
    fn ntbl(table_id: &str, schema: &[u8], row_count: u32, rows: &[u8]) -> Vec<u8> {
        let mut bytes = b"NTBL\x01\x00".to_vec();
        text(&mut bytes, table_id);
        bytes.extend(
            blake3::Hasher::new()
                .update(b"nara.data-table.schema.v1\0")
                .update(schema)
                .finalize()
                .as_bytes(),
        );
        bytes.extend(schema);
        bytes.extend(row_count.to_le_bytes());
        bytes.extend(rows);
        bytes
    }

    pub(super) fn inventory(
        table_id: &str,
        cost: Option<i64>,
        cost_default: Option<i64>,
    ) -> Vec<u8> {
        let mut schema = Vec::new();
        schema.extend(0_u32.to_le_bytes());
        schema.extend(4_u32.to_le_bytes());
        column(&mut schema, "id", 5, 0); // String
        column(
            &mut schema,
            "cost",
            1,
            if cost_default.is_some() { 5 } else { 1 },
        ); // I64
        if let Some(value) = cost_default {
            schema.extend(value.to_le_bytes());
        }
        column(&mut schema, "rarity", 2, 6); // Indexed U64 with a default
        schema.extend(0_u64.to_le_bytes());
        column(&mut schema, "description", 5, 0);
        let mut rows = Vec::new();
        if let Some(value) = cost {
            rows.push(1);
            text(&mut rows, "sword");
            rows.push(1);
            rows.extend(value.to_le_bytes());
            rows.extend([0, 0]);
        }
        ntbl(table_id, &schema, u32::from(cost.is_some()), &rows)
    }

    // The remaining rows explicitly override the default with an empty string or list.
    fn default_payload(kind: u8, default: &[u8], row_count: u32, inherited: u32) -> DataTableAsset {
        let mut schema = Vec::new();
        schema.extend(0_u32.to_le_bytes());
        schema.extend(2_u32.to_le_bytes());
        column(&mut schema, "id", 2, 0); // U64
        column(&mut schema, "payload", kind, 4);
        schema.extend(default);
        let mut rows = Vec::new();
        for index in 0..row_count {
            rows.push(1);
            rows.extend(u64::from(index).to_le_bytes());
            if index < inherited {
                rows.push(0);
            } else {
                rows.push(1);
                rows.extend(0_u32.to_le_bytes());
            }
        }
        DataTableAsset::from_cooked(&ntbl("payload", &schema, row_count, &rows)).unwrap()
    }

    struct DecodeMustNotRun;

    impl TableRow for DecodeMustNotRun {
        fn from_row(_row: TableRowRef<'_>) -> Result<Self, DataTableError> {
            panic!("the expanded budget must be checked before any row is decoded")
        }
    }

    #[test]
    fn reflected_member_defaults_are_bounded_before_row_decoding() {
        #[derive(SchemaValue)]
        struct TextRow {
            id: u64,
            #[schema(default = "x".repeat(4096))]
            caption: String,
        }
        #[derive(SchemaValue)]
        struct ListRow {
            id: u64,
            #[schema(default = vec![vec![1_i64; 53]])]
            items: Vec<Vec<i64>>,
        }
        let mut schema = 0_u32.to_le_bytes().to_vec();
        schema.extend(1_u32.to_le_bytes());
        column(&mut schema, "id", 2, 0);
        let mut rows = Vec::new();
        for id in 0..10_000_u64 {
            rows.push(1);
            rows.extend(id.to_le_bytes());
        }
        let table =
            DataTableAsset::from_cooked(&ntbl("only_keys", &schema, 10_000, &rows)).unwrap();
        assert!(matches!(
            TextRow::prepare_decoder(&table),
            Err(DataTableError::Limit("typed table expanded bytes"))
        ));
        assert!(matches!(
            TypedDataTable::<u64, ListRow>::decode(&table),
            Err(DataTableError::Limit("typed table expanded elements"))
        ));
    }

    #[test]
    fn sparse_records_charge_effective_defaults_including_list_items() {
        use nara_reflect::{ComponentCodecError, ComponentValueRef, ComponentValueShape};
        #[derive(SchemaValue)]
        struct Details {
            #[schema(default = "x".repeat(4096))]
            caption: String,
        }
        use nara_reflect::{ComponentShapeMember, ComponentValue};
        struct SparseRow<const LIST: bool, const EXPLICIT: bool>(Details);
        impl<const LIST: bool, const EXPLICIT: bool> SchemaValue for SparseRow<LIST, EXPLICIT> {
            fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
                let mut fields = std::collections::BTreeMap::new();
                if EXPLICIT {
                    fields.insert("caption".into(), ComponentValue::String("short".into()));
                }
                let mut default = ComponentValue::Map(fields);
                let mut shape = Details::value_shape()?;
                if LIST {
                    shape = ComponentValueShape::List {
                        item: Box::new(shape),
                    };
                    default = ComponentValue::List(vec![default]);
                }
                let mut details = ComponentShapeMember::new("details", shape);
                details.default_value = Some(default);
                Ok(ComponentValueShape::Record {
                    members: vec![
                        ComponentShapeMember::new("id", u64::value_shape()?),
                        details,
                    ],
                })
            }
            fn decode(
                value: ComponentValueRef<'_>,
                field: &str,
            ) -> Result<Self, ComponentCodecError> {
                let details = value.field("details")?;
                let cell = if LIST {
                    details.as_list().unwrap().iter().next().unwrap()
                } else {
                    details
                };
                Ok(Self(Details::decode(cell, field)?))
            }
            fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
                unreachable!("decode-only test")
            }
        }
        let mut schema = 0_u32.to_le_bytes().to_vec();
        schema.extend(1_u32.to_le_bytes());
        column(&mut schema, "id", 2, 0);
        let mut rows = Vec::new();
        for id in 0..10_000_u64 {
            rows.push(1);
            rows.extend(id.to_le_bytes());
        }
        let table =
            DataTableAsset::from_cooked(&ntbl("only_keys", &schema, 10_000, &rows)).unwrap();
        assert!(matches!(
            SparseRow::<false, false>::prepare_decoder(&table),
            Err(DataTableError::Limit("typed table expanded bytes"))
        ));
        assert!(matches!(
            SparseRow::<true, false>::prepare_decoder(&table),
            Err(DataTableError::Limit("typed table expanded bytes"))
        ));
        let decode = SparseRow::<true, true>::prepare_decoder(&table).unwrap();
        assert_eq!(
            decode(table.iter().next().unwrap()).unwrap().0.caption,
            "short"
        );
    }

    #[test]
    fn typed_expansion_charges_string_defaults_per_inheriting_row() {
        #[derive(SchemaValue)]
        struct Payload {
            id: u64,
            payload: String,
        }

        let value = "a".repeat(64 * 1024);
        let mut default = Vec::new();
        text(&mut default, &value);
        let row_count = u32::try_from(MAX_TYPED_TABLE_EXPANDED_BYTES / value.len() + 1)
            .unwrap()
            .max(10_000);
        let amplified = default_payload(5, &default, row_count, row_count);
        assert!(matches!(
            TypedDataTable::<u64, DecodeMustNotRun>::decode(&amplified),
            Err(DataTableError::Limit("typed table expanded bytes"))
        ));

        let initial = default_payload(5, &default, 1, 1);
        let mut typed = TypedDataTable::<u64, Payload>::decode(&initial).unwrap();
        assert!(matches!(
            typed.refresh(&amplified),
            Err(DataTableError::Limit("typed table expanded bytes"))
        ));
        assert_eq!(typed.len(), 1);
        assert_eq!(typed.get(&0).unwrap().payload, value);

        let overridden = default_payload(5, &default, row_count, 1);
        typed.refresh(&overridden).unwrap();
        assert_eq!(typed.len(), row_count as usize);
        assert_eq!(typed.get(&0).unwrap().payload, value);
        assert!(typed.get(&1).unwrap().payload.is_empty());

        let mut list_default = 1_u32.to_le_bytes().to_vec();
        list_default.extend(default);
        let strings = default_payload(11, &list_default, row_count, row_count);
        assert!(matches!(
            TypedDataTable::<u64, DecodeMustNotRun>::decode(&strings),
            Err(DataTableError::Limit("typed table expanded bytes"))
        ));
    }

    #[test]
    fn typed_expansion_charges_list_elements_per_inheriting_row() {
        #[derive(SchemaValue)]
        struct Payload {
            id: u64,
            payload: Vec<i64>,
        }

        let count = 1024_u32;
        let mut default = count.to_le_bytes().to_vec();
        default.resize(default.len() + count as usize * size_of::<i64>(), 0);
        let row_count =
            u32::try_from(MAX_TYPED_TABLE_EXPANDED_ELEMENTS / count as usize + 1).unwrap();
        let amplified = default_payload(12, &default, row_count, row_count);
        assert!(matches!(
            TypedDataTable::<u64, DecodeMustNotRun>::decode(&amplified),
            Err(DataTableError::Limit("typed table expanded elements"))
        ));
        let initial = default_payload(12, &default, 1, 1);
        let mut typed = TypedDataTable::<u64, Payload>::decode(&initial).unwrap();
        assert!(matches!(
            typed.refresh(&amplified),
            Err(DataTableError::Limit("typed table expanded elements"))
        ));
        assert_eq!(typed.len(), 1);
        assert_eq!(typed.get(&0).unwrap().payload.len(), count as usize);

        let overridden = default_payload(12, &default, row_count, row_count - 1);
        typed.refresh(&overridden).unwrap();
        assert_eq!(typed.len(), row_count as usize);
        assert_eq!(typed.get(&0).unwrap().payload.len(), count as usize);
        assert!(
            typed
                .get(&u64::from(row_count - 1))
                .unwrap()
                .payload
                .is_empty()
        );
    }

    #[test]
    fn typed_refresh_validates_column_defaults_even_with_no_rows() {
        let initial = DataTableAsset::from_cooked(&inventory("inventory", Some(8), None)).unwrap();
        let mut typed = TypedDataTable::<String, InventoryRow>::decode(&initial).unwrap();
        for row_cost in [None, Some(9)] {
            let invalid = DataTableAsset::from_cooked(&inventory(
                "inventory",
                row_cost,
                Some(i64::from(i32::MAX) + 1),
            ))
            .unwrap();
            assert!(
                matches!(typed.refresh(&invalid), Err(DataTableError::InvalidValue { row_index: None, column, .. }) if column == "cost")
            );
            assert_eq!(typed.len(), 1);
            assert_eq!(typed.get("sword").unwrap().cost, 8);
        }

        #[derive(SchemaValue)]
        struct BoundedInventoryRow {
            id: String,
            #[schema(range = 0..=10)]
            cost: i32,
            rarity: u64,
            description: Option<String>,
        }

        let invalid = DataTableAsset::from_cooked(&inventory("inventory", None, Some(11))).unwrap();
        assert!(
            matches!(TypedDataTable::<String, BoundedInventoryRow>::decode(&invalid), Err(DataTableError::InvalidValue { row_index: None, column, .. }) if column == "cost")
        );

        let valid =
            DataTableAsset::from_cooked(&inventory("inventory", None, Some(i64::from(i32::MAX))))
                .unwrap();
        typed.refresh(&valid).unwrap();
        assert!(typed.is_empty());
    }
}

#[cfg(feature = "runtime")]
#[test]
fn runtime_registry_commits_all_views_and_messages_as_one_revision() {
    use std::time::Duration;

    use nara_app::App;
    use nara_asset::{
        AssetAppExt, AssetPlugin, AssetProductRef, Assets, NpakEntryKind, RuntimeAssetMode,
        RuntimeAssetSource, load_asset_sync, reload_asset_product_sync, set_runtime_asset_source,
        source::{MemoryAssetSource, asset_id_path},
    };
    use nara_content::table::{DataTablePlugin, DataTableRegistry, DataTableReloaded};
    use nara_core::AssetId;
    use nara_ecs::{MessageCursor, Messages, World};

    let id: AssetId = "20000000-0000-0000-0000-000000000024".parse().unwrap();
    let memory = |mode, bytes| {
        let mut files = MemoryAssetSource::new();
        files.insert(&asset_id_path(id), bytes).unwrap();
        RuntimeAssetSource::from_memory_with_kinds(mode, files, [(id, NpakEntryKind::DataTable)])
    };
    let read_cost = |world: &World| {
        world
            .resource::<DataTableRegistry>()
            .typed::<String, InventoryRow>("inventory")
            .unwrap()
            .get("sword")
            .unwrap()
            .cost
    };
    let write = |app: &mut App, bytes: Vec<u8>| {
        let world = app.world_mut().unwrap();
        set_runtime_asset_source(world, memory(RuntimeAssetMode::Cooked, bytes)).unwrap();
        reload_asset_product_sync::<DataTableAsset>(world, AssetProductRef::primary(id))
    };
    let mut app = App::new();
    app.add_plugins((AssetPlugin, DataTablePlugin)).unwrap();
    app.set_asset_source(memory(
        RuntimeAssetMode::Cooked,
        fixtures::inventory("inventory", Some(4), None),
    ))
    .unwrap();
    let handle = load_asset_sync::<DataTableAsset>(app.world_mut().unwrap(), id).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    let mut registry = app.world_mut().unwrap().resource_mut::<DataTableRegistry>();
    assert_eq!(registry.handle("inventory"), Some(handle));
    registry
        .register_typed::<String, InventoryRow>("inventory", None)
        .unwrap();
    registry
        .register_typed::<String, Cost>("inventory", None)
        .unwrap();
    let first = *registry.revision("inventory").unwrap();
    let mut cursor = MessageCursor::<DataTableReloaded>::default();
    assert_eq!(read_cost(app.world()), 4);

    assert!(write(&mut app, b"NTBL".to_vec()).is_err());
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(read_cost(app.world()), 4);

    let broken = fixtures::inventory("inventory", Some(i64::from(i32::MAX) + 1), None);
    assert_eq!(write(&mut app, broken).unwrap(), handle);
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    let registry = world.resource::<DataTableRegistry>();
    assert_eq!(read_cost(world), 4);
    assert_eq!(registry.revision("inventory"), Some(&first));
    assert_eq!(registry.table("inventory").unwrap().len(), 1);
    assert_eq!(
        registry
            .typed::<String, Cost>("inventory")
            .unwrap()
            .get("sword"),
        Some(&Cost(4))
    );
    assert!(registry.last_reload_error("inventory").is_some());
    assert_eq!(
        cursor
            .read(world.resource::<Messages<DataTableReloaded>>())
            .count(),
        0
    );
    assert_ne!(
        world
            .resource::<Assets<DataTableAsset>>()
            .slot_revision(handle),
        first
    );

    let invalid_default = fixtures::inventory("inventory", None, Some(i64::from(i32::MAX) + 1));
    assert_eq!(write(&mut app, invalid_default).unwrap(), handle);
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    let registry = world.resource::<DataTableRegistry>();
    assert_eq!(read_cost(world), 4);
    assert_eq!(registry.revision("inventory"), Some(&first));
    assert!(
        matches!(registry.last_reload_error("inventory"), Some(DataTableError::InvalidValue { row_index: None, column, .. }) if column == "cost")
    );
    assert_eq!(
        cursor
            .read(world.resource::<Messages<DataTableReloaded>>())
            .count(),
        0
    );

    let valid = fixtures::inventory("inventory", Some(50), None);
    assert_eq!(write(&mut app, valid).unwrap(), handle);
    assert_eq!(read_cost(app.world()), 4);
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    let registry = world.resource::<DataTableRegistry>();
    assert_eq!(read_cost(world), 50);
    assert_eq!(
        registry
            .typed::<String, Cost>("inventory")
            .unwrap()
            .get("sword"),
        Some(&Cost(50))
    );
    assert!(registry.last_reload_error("inventory").is_none());
    let revision = world
        .resource::<Assets<DataTableAsset>>()
        .slot_revision(handle);
    assert_eq!(registry.revision("inventory"), Some(&revision));
    assert_eq!(
        cursor
            .read(world.resource::<Messages<DataTableReloaded>>())
            .cloned()
            .collect::<Vec<_>>(),
        [DataTableReloaded {
            handle,
            table_id: "inventory".into(),
            revision
        }]
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        cursor
            .read(app.world().resource::<Messages<DataTableReloaded>>())
            .count(),
        0
    );
}

#[cfg(feature = "runtime")]
#[test]
fn runtime_registry_treats_reinserted_handles_as_new_generations() {
    use std::time::Duration;

    use nara_app::App;
    use nara_asset::{AssetPlugin, Assets, allocate_anonymous_handle};
    use nara_content::table::{DataTablePlugin, DataTableRegistry, DataTableReloaded};
    use nara_ecs::{MessageCursor, Messages};

    let mut app = App::new();
    app.add_plugins((AssetPlugin, DataTablePlugin)).unwrap();
    let handle = allocate_anonymous_handle::<DataTableAsset>().unwrap();
    let table =
        DataTableAsset::from_cooked(&fixtures::inventory("inventory", Some(4), None)).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<Assets<DataTableAsset>>()
        .insert(handle, table);
    app.update_with_delta(Duration::ZERO).unwrap();
    let mut registry = app.world_mut().unwrap().resource_mut::<DataTableRegistry>();
    registry
        .register_typed::<String, InventoryRow>("inventory", None)
        .unwrap();
    let first = *registry.revision("inventory").unwrap();
    let mut cursor = MessageCursor::<DataTableReloaded>::default();

    let replacement =
        DataTableAsset::from_cooked(&fixtures::inventory("equipment", Some(7), None)).unwrap();
    let mut assets = app
        .world_mut()
        .unwrap()
        .resource_mut::<Assets<DataTableAsset>>();
    assert!(assets.insert(handle, replacement.clone()).is_some());
    assert!(first.same_generation(&assets.slot_revision(handle)));
    app.update_with_delta(Duration::ZERO).unwrap();
    let registry = app.world().resource::<DataTableRegistry>();
    assert_eq!(registry.handle("inventory"), Some(handle));
    assert_eq!(registry.handle("equipment"), None);
    assert!(matches!(
        registry.last_reload_error("inventory"),
        Some(DataTableError::TableIdMismatch { .. })
    ));

    let mut assets = app
        .world_mut()
        .unwrap()
        .resource_mut::<Assets<DataTableAsset>>();
    assert!(assets.remove(handle).is_some());
    assert!(assets.insert(handle, replacement).is_none());
    let revision = assets.slot_revision(handle);
    assert!(!first.same_generation(&revision));
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    let registry = world.resource::<DataTableRegistry>();
    assert_eq!(registry.handle("inventory"), None);
    assert!(registry.table("inventory").is_none());
    assert!(
        registry
            .typed::<String, InventoryRow>("inventory")
            .is_none()
    );
    assert!(registry.last_reload_error("inventory").is_none());
    assert_eq!(registry.handle("equipment"), Some(handle));
    assert_eq!(registry.revision("equipment"), Some(&revision));
    assert!(registry.last_reload_error("equipment").is_none());
    assert_eq!(
        cursor
            .read(world.resource::<Messages<DataTableReloaded>>())
            .count(),
        0
    );
    let mut registry = app.world_mut().unwrap().resource_mut::<DataTableRegistry>();
    registry
        .register_typed::<String, InventoryRow>("equipment", None)
        .unwrap();
    assert_eq!(
        registry
            .typed::<String, InventoryRow>("equipment")
            .unwrap()
            .get("sword")
            .unwrap()
            .cost,
        7
    );
}

#[cfg(feature = "runtime")]
#[test]
fn runtime_table_source_mode_respects_authoring_feature() {
    use nara_app::App;
    use nara_asset::{
        AssetAppExt, AssetPlugin, NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource,
        load_asset_sync,
        source::{MemoryAssetSource, asset_id_path},
    };
    use nara_content::table::DataTablePlugin;
    use nara_core::AssetId;

    let id: AssetId = "20000000-0000-0000-0000-000000000024".parse().unwrap();
    let mut files = MemoryAssetSource::new();
    files
        .insert(
            &asset_id_path(id),
            document(COLUMNS, r#"{"id":"sword", "cost":4}"#).into_bytes(),
        )
        .unwrap();
    let mut app = App::new();
    app.add_plugins((AssetPlugin, DataTablePlugin)).unwrap();
    app.set_asset_source(RuntimeAssetSource::from_memory_with_kinds(
        RuntimeAssetMode::Source,
        files,
        [(id, NpakEntryKind::DataTable)],
    ))
    .unwrap();
    let result = load_asset_sync::<DataTableAsset>(app.world_mut().unwrap(), id);
    #[cfg(feature = "authoring")]
    {
        let handle = result.unwrap();
        let assets = app.world().resource::<nara_asset::Assets<DataTableAsset>>();
        assert_eq!(
            assets
                .get(handle)
                .unwrap()
                .get_str("sword")
                .unwrap()
                .decode::<i32>("cost")
                .unwrap(),
            4
        );
    }
    #[cfg(not(feature = "authoring"))]
    {
        use nara_asset::AssetLoadError;
        use nara_content::table::DataTableAssetLoaderError;

        let Err(AssetLoadError::Decode { source, .. }) = result else {
            panic!("expected a loader decode error");
        };
        assert!(matches!(
            source.downcast_ref::<DataTableAssetLoaderError>(),
            Some(DataTableAssetLoaderError::SourceDisabled)
        ));
    }
}
