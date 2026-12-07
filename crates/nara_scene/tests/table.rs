#![cfg(feature = "authoring")]

use nara_reflect::{ComponentValue, SchemaValue};
use nara_scene::table::{
    DataTableAsset, DataTableError, DataTableSource, DataTableSourceError,
    MAX_DATA_TABLE_SOURCE_BYTES, TableFieldType, TableKey, TableKeyRef, TableRow, TableRowRef,
    TypedDataTable,
};

const COLUMNS: &str = r#"
    (name: "id", kind: String),
    (name: "cost", kind: I64, required: true),
    (name: "rarity", kind: U64, indexed: true, default: Some(U64(0))),
    (name: "description", kind: String),
"#;

fn document(columns: &str, rows: &str) -> String {
    format!(
        r#"(version: 1, table_id: "inventory", primary_key: "id", columns: [{columns}], rows: [{rows}])"#
    )
}

fn parse(columns: &str, rows: &str) -> DataTableAsset {
    DataTableSource::from_ron(&document(columns, rows))
        .unwrap()
        .into_table()
}

fn invalid(columns: &str, rows: &str) -> DataTableError {
    match DataTableSource::from_ron(&document(columns, rows)).unwrap_err() {
        DataTableSourceError::Table(error) => error,
        error => panic!("expected a validation error: {error}"),
    }
}

#[test]
fn strict_validation_reports_authored_rows_and_declared_types() {
    let duplicate = invalid(
        COLUMNS,
        r#"
        {"id": String("z"), "cost": I64(1)},
        {"id": String("a"), "cost": I64(2)},
        {"id": String("z"), "cost": I64(3)},
    "#,
    );
    assert!(
        matches!(duplicate, DataTableError::DuplicatePrimaryKey { row_index: 2, first_row_index: 0, key: TableKey::String(key) } if key == "z")
    );
    assert!(
        matches!(invalid(COLUMNS, r#"{"id": String("shield")}"#), DataTableError::MissingRequiredColumn { row_index: 0, column } if column == "cost")
    );
    assert!(
        matches!(invalid(COLUMNS, r#"{"cost": I64(4)}"#), DataTableError::MissingRequiredColumn { row_index: 0, column } if column == "id")
    );
    assert!(
        matches!(invalid(COLUMNS, r#"{"id": String("a"), "cost": I64(1), "gold": Bool(true)}"#), DataTableError::UnknownRowColumn { row_index: 0, column } if column == "gold")
    );
    assert!(matches!(
        invalid(COLUMNS, r#"{"id": String("a"), "cost": U64(1)}"#),
        DataTableError::TypeMismatch {
            row_index: Some(0),
            expected: TableFieldType::I64,
            actual: TableFieldType::U64,
            ..
        }
    ));
    assert!(matches!(
        invalid(COLUMNS, r#"{"id": I64(1), "cost": I64(1)}"#),
        DataTableError::TypeMismatch {
            row_index: Some(0),
            expected: TableFieldType::String,
            ..
        }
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
        invalid(
            r#"(name:"id", kind:U64), (name:"bad", kind:F32, default:Some(F64(1.0)))"#,
            ""
        ),
        DataTableError::TypeMismatch {
            row_index: None,
            expected: TableFieldType::F32,
            actual: TableFieldType::F64,
            ..
        }
    ));
    for (kind, cell) in [
        ("F32", "F32(NaN)"),
        ("F64", "F64(inf)"),
        ("F32List", "F32List([1.0, -inf])"),
        ("Vec3", "Vec3(1.0, NaN, 2.0)"),
    ] {
        let error = invalid(
            &format!(r#"(name:"id", kind:U64), (name:"bad", kind:{kind})"#),
            &format!(r#"{{"id": U64(1), "bad": {cell}}}"#),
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
        DataTableSource::from_ron(&document(COLUMNS, r#"{"id": String("a"), "cost": F32(NaN), "cost": I64(1)}"#)),
        Err(DataTableSourceError::Ron(error)) if error.to_string().contains("duplicate map key")
    ));
    assert!(matches!(
        DataTableSource::from_ron(&" ".repeat(MAX_DATA_TABLE_SOURCE_BYTES + 1)),
        Err(DataTableSourceError::SourceTooLarge)
    ));
}

#[test]
fn primary_and_secondary_queries_use_homogeneous_keys_and_schema_defaults() {
    let table = parse(
        COLUMNS,
        r#"
        {"id": String("z"), "cost": I64(-2), "rarity": U64(2)},
        {"id": String("b"), "cost": I64(4)},
        {"id": String("a"), "cost": I64(2), "rarity": U64(2)},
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

    let signed = parse(
        r#"(name:"id", kind:I64)"#,
        r#"{"id":I64(1)}, {"id":I64(-1)}"#,
    );
    assert_eq!(signed.get_i64(-1).unwrap().key(), TableKeyRef::Int(-1));
    assert!(signed.get_u64(1).is_none());
    let unsigned = parse(
        r#"(name:"id", kind:U64)"#,
        r#"{"id":U64(18446744073709551615)}"#,
    );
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

#[derive(Debug, PartialEq)]
struct Cost(i64);

impl TableRow for Cost {
    fn from_row(row: TableRowRef<'_>) -> Result<Self, DataTableError> {
        Ok(Self(row.decode("cost")?))
    }
}

#[test]
fn typed_tables_validate_schema_and_refresh_only_after_every_row_decodes() {
    let rows = r#"{"id": String("sword"), "cost": I64(8), "description": String("sharp")}"#;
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
        {"id": String("axe"), "cost": I64(6)},
        {"id": String("sword"), "cost": I64(2147483648)},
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
    let fixed = parse(COLUMNS, r#"{"id": String("axe"), "cost": I64(32)}"#);
    typed.refresh(&fixed).unwrap();
    assert_eq!(typed.get("axe").unwrap().description, None);
    assert_eq!(typed.get("axe").unwrap().cost, 32);
}

#[cfg(feature = "cooked")]
mod cooked {
    use nara_asset::AssetProductRef;
    use nara_core::{AssetId, Color, Vec2, Vec3, Vec4};
    use nara_scene::table::{CookedDataTableError, MAX_TABLE_BYTES};

    use super::*;

    const WIDE_COLUMNS: &str = r#"
        (name:"id", kind:U64),
        (name:"enabled", kind:Bool),
        (name:"i64", kind:I64),
        (name:"f32", kind:F32),
        (name:"f64", kind:F64),
        (name:"label", kind:String),
        (name:"icon", kind:AssetRef, default:Some(AssetRef("20000000-0000-0000-0000-000000000010"))),
        (name:"offset", kind:Vec2),
        (name:"direction", kind:Vec3),
        (name:"vector", kind:Vec4),
        (name:"tint", kind:Color),
        (name:"tags", kind:StringList),
        (name:"ints", kind:I64List),
        (name:"floats", kind:F32List),
    "#;
    const FIRST_ROW: &str = r#"{
        "id": U64(1), "enabled": Bool(true), "i64": I64(-9), "f32": F32(-0.0), "f64": F64(1.25),
        "label": String("守り"), "offset": Vec2(1.0, 2.0), "direction": Vec3(1.0, 2.0, 3.0),
        "vector": Vec4(1.0, 2.0, 3.0, 4.0), "tint": Color(0.0, 0.5, 1.0, 1.0),
        "tags": StringList(["blade", "shiny"]), "ints": I64List([-4, 3]), "floats": F32List([0.5, 1.0]),
    }"#;
    const SECOND_ROW: &str = r#"{"id": U64(2), "icon": AssetProduct((source:"20000000-0000-0000-0000-000000000008", product:(kind:"subproduct", id:"20000000-0000-0000-0000-000000000009")))}"#;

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
                &WIDE_COLUMNS.replace("kind:Bool", "kind:Bool, default:Some(Bool(false))"),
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
            {"id": I64(1), "weight": F32(1.0)}, {"id": I64(2), "weight": F32(2.0)},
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
            r#"{"id":U64(1), "tags":StringList([])}"#,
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
    fn importer_emits_deduplicated_exact_dependencies_and_ntbl() {
        use nara_asset::{
            AssetMeta, DATA_TABLE_EXTENSIONS, DATA_TABLE_IMPORTER, ImportContext, ImporterRegistry,
            NpakEntryKind,
        };
        use nara_scene::table::register_data_table_importer;

        let mut registry = ImporterRegistry::new();
        register_data_table_importer(&mut registry).unwrap();
        let importer = registry.get(DATA_TABLE_IMPORTER).unwrap();
        assert_eq!(importer.extensions(), DATA_TABLE_EXTENSIONS);
        assert_eq!(importer.version(), "nara.data-table.ntbl.v1");
        let meta = AssetMeta::from_ron(r#"AssetMeta(id:"20000000-0000-0000-0000-000000000024", importer:"nara.data-table", settings:())"#).unwrap();
        let third = SECOND_ROW.replace("U64(2)", "U64(3)");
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
            bundle.primary().dependencies,
            [
                product,
                AssetProductRef::primary("20000000-0000-0000-0000-000000000010".parse().unwrap())
            ]
        );
        assert_eq!(bundle.primary().dependencies, decoded.asset_dependencies());
    }
}

#[cfg(feature = "runtime")]
#[test]
fn runtime_registry_commits_all_views_and_messages_as_one_revision() {
    use std::time::Duration;

    use bevy_ecs::{
        message::{MessageCursor, Messages},
        world::World,
    };
    use nara_app::App;
    use nara_asset::{
        AssetAppExt, AssetPlugin, AssetProductRef, Assets, NpakEntryKind, RuntimeAssetMode,
        RuntimeAssetSource, load_asset_sync, reload_asset_product_sync, set_runtime_asset_source,
        source::{MemoryAssetSource, asset_id_path},
    };
    use nara_core::AssetId;
    use nara_scene::table::{DataTablePlugin, DataTableRegistry, DataTableReloaded};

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
        RuntimeAssetMode::Source,
        document(COLUMNS, r#"{"id":String("sword"), "cost":I64(4)}"#).into_bytes(),
    ))
    .unwrap();
    let handle = load_asset_sync::<DataTableAsset>(app.world_mut().unwrap(), id).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    let mut registry = app.world_mut().unwrap().resource_mut::<DataTableRegistry>();
    assert_eq!(registry.handle("inventory"), Some(handle));
    registry
        .register_typed::<String, InventoryRow>("inventory")
        .unwrap();
    registry
        .register_typed::<String, Cost>("inventory")
        .unwrap();
    let first = registry.revision("inventory").unwrap().clone();
    let mut cursor = MessageCursor::<DataTableReloaded>::default();
    assert_eq!(read_cost(app.world()), 4);

    assert!(write(&mut app, b"NTBL".to_vec()).is_err());
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(read_cost(app.world()), 4);

    let broken = parse(
        COLUMNS,
        r#"{"id":String("axe"), "cost":I64(7)}, {"id":String("sword"), "cost":I64(2147483648)}"#,
    );
    assert_eq!(
        write(&mut app, broken.encode_cooked().unwrap()).unwrap(),
        handle
    );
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

    let valid = parse(COLUMNS, r#"{"id":String("sword"), "cost":I64(50)}"#);
    assert_eq!(
        write(&mut app, valid.encode_cooked().unwrap()).unwrap(),
        handle
    );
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
