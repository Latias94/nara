use nara_asset::{
    image::{AddressMode, AnisotropyClamp, FilterMode, MipmapFilterMode, SamplerDescriptor},
    tilemap::{
        MAX_TILE_RULE_CANDIDATES, MAX_TILE_TERRAIN_NAME_BYTES, MAX_TILESET_RULES,
        MAX_TILESET_TERRAINS, MAX_TILESET_TILES, TileAnimationFrame, TileAnimationSequence,
        TileAtlasLayout, TileAutotileRule, TileDefinition, TileIndex, TileNeighborMatch,
        TileRuleCandidate, TileRuleNeighbors, TileSetAsset, TileSetAssetError, TileSetMaps,
        TileTerrain, TileTerrainId, cardinal_autotile_mask, resolve_cardinal_block_cell,
        resolve_cardinal_block_grid,
    },
};
use nara_core::{AssetId, Vec2};

const IMAGE_ID: &str = "0193a100-1111-7000-8000-000000000001";
#[cfg(any(feature = "cooked-portable", feature = "runtime"))]
const TILESET_ID: &str = "0193a100-1111-7000-8000-000000000002";

#[cfg(feature = "authoring")]
const SOURCE: &str = r#"TileSet(
    image: "0193a100-1111-7000-8000-000000000001",
    layout: (tile_size: (1.0, 1.0), columns: 1, rows: 1),
    tiles: [(solid: true)],
)"#;

fn fixture() -> TileSetAsset {
    TileSetAsset {
        auto_layers: vec![],
        animations: Vec::new(),
        image: IMAGE_ID.parse::<AssetId>().unwrap(),
        maps: Default::default(),
        layout: TileAtlasLayout::grid(Vec2::new(16.0, 8.0), 3, 2)
            .with_margin(Vec2::new(2.0, 1.0))
            .with_spacing(Vec2::new(1.0, 2.0)),
        sampler: SamplerDescriptor {
            min_filter: FilterMode::Nearest,
            mag_filter: FilterMode::Linear,
            mipmap_filter: MipmapFilterMode::BaseOnly,
            address_mode_u: AddressMode::Repeat,
            address_mode_v: AddressMode::MirrorRepeat,
            anisotropy_clamp: AnisotropyClamp::MAX,
        },
        tiles: vec![
            TileDefinition {
                solid: true,
                ..TileDefinition::default()
            },
            TileDefinition {
                one_way: true,
                collision_group: 1 << 31,
                ..TileDefinition::default()
            },
            TileDefinition::default(),
        ],
        terrains: Vec::new(),
        rules: Vec::new(),
    }
}

#[test]
#[cfg(feature = "authoring")]
fn animation_is_a_root_field_and_survives_cooking() {
    let clip = "animations: [(tile_id: 0, frames: [(tile_id: 0, duration_ms: 80)])]";
    let authored = SOURCE.replace("tiles:", &format!("{clip}, tiles:"));
    let asset = TileSetAsset::from_ron(&authored).unwrap();
    assert_eq!(asset.animations[0].frames[0].duration_ms, 80);
    let bytes = asset.encode_cooked().unwrap();
    assert_eq!(&bytes[..6], b"NTLS\x02\0");
    assert_eq!(TileSetAsset::from_cooked(&bytes).unwrap(), asset);
    assert!(
        TileSetAsset::from_ron(&SOURCE.replace("columns: 1", &format!("{clip}, columns: 1")))
            .is_err()
    );
}

#[test]
fn cooked_tileset_matches_the_wire_and_reencodes_identically() {
    let asset = fixture();
    let bytes = asset.encode_cooked().unwrap();
    assert_eq!(&bytes[..12], b"NTLS\x02\0\0\x01\x02\x01\x02\x10");
    assert_eq!(&bytes[12..28], asset.image.as_uuid().as_bytes());
    assert_eq!(&bytes[60..64], &3u32.to_le_bytes());
    assert_eq!(&bytes[64..68], &[0; 4]);
    assert_eq!(
        &bytes[68..],
        &[1, 0, 0, 0, 0, 2, 0, 0, 0, 0x80, 0, 0, 0, 0, 0, 0, 0]
    );
    let decoded = TileSetAsset::from_cooked(&bytes).unwrap();
    assert_eq!(decoded, asset);
    assert_eq!(decoded.encode_cooked().unwrap(), bytes);
}

#[test]
fn cooked_tileset_rejects_short_trailing_and_malformed_data() {
    let bytes = fixture().encode_cooked().unwrap();
    for len in 0..bytes.len() {
        assert!(TileSetAsset::from_cooked(&bytes[..len]).is_err());
    }
    let mut trailing = bytes.clone();
    trailing.push(0);
    assert!(TileSetAsset::from_cooked(&trailing).is_err());

    let mutations = [
        (0, vec![0]),
        (6, vec![2]),
        (8, vec![3]),
        (10, vec![3]),
        (11, vec![0]),
        (11, vec![17]),
        (12, vec![0; 16]),
        (28, 0u32.to_le_bytes().to_vec()),
        (36, f32::NAN.to_le_bytes().to_vec()),
        (44, (-1.0f32).to_le_bytes().to_vec()),
        (52, f32::INFINITY.to_le_bytes().to_vec()),
        (60, 7u32.to_le_bytes().to_vec()),
        (68, vec![4]),
    ];
    for (offset, replacement) in mutations {
        let mut broken = bytes.clone();
        broken[offset..offset + replacement.len()].copy_from_slice(&replacement);
        assert!(
            TileSetAsset::from_cooked(&broken).is_err(),
            "field at {offset}"
        );
    }

    for version in [0u16, 1, 3] {
        let mut wrong_version = bytes.clone();
        wrong_version[4..6].copy_from_slice(&version.to_le_bytes());
        assert!(matches!(
            TileSetAsset::from_cooked(&wrong_version),
            Err(TileSetAssetError::UnsupportedVersion(found)) if found == version,
        ));
    }
}

#[test]
fn tile_count_matches_the_packed_u16_cell_limit() {
    let mut asset = fixture();
    let too_many = MAX_TILESET_TILES + 1;
    asset.layout = TileAtlasLayout::grid(Vec2::ONE, too_many as u32, 1);
    asset
        .tiles
        .resize(MAX_TILESET_TILES, TileDefinition::default());
    let mut bytes = asset.encode_cooked().unwrap();
    assert_eq!(TileSetAsset::from_cooked(&bytes).unwrap(), asset);

    bytes[60..64].copy_from_slice(&(too_many as u32).to_le_bytes());
    assert!(matches!(
        TileSetAsset::from_cooked(&bytes),
        Err(TileSetAssetError::TooManyTiles { count }) if count == too_many,
    ));
    asset.tiles.push(TileDefinition::default());
    assert!(matches!(
        asset.encode_cooked(),
        Err(TileSetAssetError::TooManyTiles { count }) if count == too_many,
    ));
}

#[cfg(feature = "authoring")]
#[test]
fn source_reads_a_minimal_tileset_and_cooks_its_defaults() {
    let asset = TileSetAsset::from_ron(SOURCE).unwrap();
    assert_eq!(asset.image, IMAGE_ID.parse::<AssetId>().unwrap());
    assert_eq!(asset.layout, TileAtlasLayout::grid(Vec2::ONE, 1, 1));
    assert_eq!(asset.sampler, SamplerDescriptor::LINEAR_CLAMP);
    assert!(asset.terrains.is_empty());
    assert!(asset.rules.is_empty());
    assert_eq!(
        asset.tiles,
        vec![TileDefinition {
            solid: true,
            one_way: false,
            collision_group: 0,
        }],
    );
    let bytes = asset.encode_cooked().unwrap();
    assert_eq!(TileSetAsset::from_cooked(&bytes).unwrap(), asset);
}

#[cfg(feature = "authoring")]
#[test]
fn source_sampler_defaults_and_validates_the_anisotropy_clamp() {
    let read = |field: &str| {
        let source = SOURCE.replace(
            "tiles:",
            &format!(
                "sampler: (min_filter: linear, mag_filter: linear, mipmap_filter: linear, \
                 address_mode_u: repeat, address_mode_v: clamp_to_edge{field}), tiles:"
            ),
        );
        TileSetAsset::from_ron(&source)
    };
    let default = read("").unwrap();
    assert_eq!(default.sampler.anisotropy_clamp, AnisotropyClamp::OFF);

    let asset = read(", anisotropy_clamp: 8").unwrap();
    assert_eq!(asset.sampler.anisotropy_clamp.get(), 8);
    let ron = ron::ser::to_string(&asset.sampler).unwrap();
    assert_eq!(
        ron::from_str::<SamplerDescriptor>(&ron).unwrap(),
        asset.sampler
    );
    let cooked = asset.encode_cooked().unwrap();
    assert_eq!(TileSetAsset::from_cooked(&cooked).unwrap(), asset);

    for invalid in [0, 17] {
        assert!(matches!(
            read(&format!(", anisotropy_clamp: {invalid}")),
            Err(TileSetAssetError::Ron(_))
        ));
    }
}

#[cfg(feature = "authoring")]
#[test]
fn source_rejects_bad_layout_image_and_excess_definitions() {
    use nara_asset::tilemap::MAX_TILESET_SOURCE_BYTES;

    for (field, replacement) in [
        (IMAGE_ID, "00000000-0000-0000-0000-000000000000"),
        ("columns: 1", "columns: 0"),
        ("1.0, 1.0", "0.0, 1.0"),
        ("solid: true", "solid: 1"),
        ("(solid: true)", "(), ()"),
    ] {
        assert!(TileSetAsset::from_ron(&SOURCE.replace(field, replacement)).is_err());
    }
    let oversized = " ".repeat(MAX_TILESET_SOURCE_BYTES + 1);
    assert!(matches!(
        TileSetAsset::from_ron(&oversized),
        Err(TileSetAssetError::SourceTooLarge),
    ));
    let too_many = SOURCE
        .replace("columns: 1", "columns: 65536")
        .replace("(solid: true)", &"(),".repeat(MAX_TILESET_TILES + 1));
    assert!(matches!(
        TileSetAsset::from_ron(&too_many),
        Err(TileSetAssetError::Ron(error)) if error.to_string().contains("65535-tile limit"),
    ));
}

#[cfg(feature = "cooked-portable")]
#[test]
fn npak_v1_carries_tileset_tag_eight_alongside_existing_kinds() {
    use nara_asset::cooked::{NpakArchive, NpakCompression, NpakEntryKind, NpakInput, encode_npak};

    let asset = fixture();
    let id: AssetId = TILESET_ID.parse().unwrap();
    let cooked = asset.encode_cooked().unwrap();
    let bytes = encode_npak(&[
        NpakInput::new(id, NpakEntryKind::TileSet, &cooked, NpakCompression::Lz4),
        NpakInput::new(
            asset.image,
            NpakEntryKind::Image,
            b"image",
            NpakCompression::None,
        ),
    ])
    .unwrap();
    assert_eq!(&bytes[..6], b"NPAK\x01\0");
    assert_eq!(NpakEntryKind::TileSet.to_wire(), 8);
    let archive = NpakArchive::from_bytes(bytes).unwrap();
    let payload = archive.read_kind(id, NpakEntryKind::TileSet).unwrap();
    assert_eq!(TileSetAsset::from_cooked(&payload).unwrap(), asset);
    assert_eq!(
        archive
            .read_kind(asset.image, NpakEntryKind::Image)
            .unwrap(),
        b"image"
    );
}

#[cfg(feature = "runtime")]
#[test]
fn runtime_loader_checks_image_metadata_without_fetching_image_bytes() {
    use nara_asset::{
        AssetError, AssetLoadError, AssetProductRef, NpakEntryKind, RuntimeAssetMode,
        RuntimeAssetSource, prepare_asset,
        source::asset_id_path,
        tilemap::{TileSetLoader, TileSetLoaderError},
    };
    use nara_core::vfs::MemoryAssetSource;

    let asset = fixture();
    let id: AssetId = TILESET_ID.parse().unwrap();
    let cooked = asset.encode_cooked().unwrap();
    let source = |image_kind| {
        let mut files = MemoryAssetSource::new();
        files.insert(&asset_id_path(id), cooked.clone()).unwrap();
        RuntimeAssetSource::from_memory_with_kinds(
            RuntimeAssetMode::Cooked,
            files,
            [(id, NpakEntryKind::TileSet), (asset.image, image_kind)],
        )
    };
    let prepared = prepare_asset(&source(NpakEntryKind::Image), id, &TileSetLoader).unwrap();
    assert_eq!(prepared.value(), &asset);
    assert_eq!(
        prepared.dependencies(),
        &[AssetProductRef::primary(asset.image)]
    );

    let result = prepare_asset(&source(NpakEntryKind::Raw), id, &TileSetLoader);
    let Err(AssetLoadError::Decode { source, .. }) = result else {
        panic!("expected a tile set loader error");
    };
    assert!(matches!(
        source.downcast_ref::<TileSetLoaderError>(),
        Some(TileSetLoaderError::ImageKind(AssetError::WrongRuntimeKind {
            id,
            expected: NpakEntryKind::Image,
            actual: NpakEntryKind::Raw,
        })) if *id == asset.image,
    ));

    // Companion surface maps are declared as image dependencies and validated by kind too.
    let normal_id: AssetId = "0193a100-1111-7000-8000-000000000011".parse().unwrap();
    let spec_id: AssetId = "0193a100-1111-7000-8000-000000000012".parse().unwrap();
    let mask_id: AssetId = "0193a100-1111-7000-8000-000000000013".parse().unwrap();
    let mut with_maps = fixture();
    with_maps.maps = TileSetMaps {
        normal_map: Some(normal_id),
        specular_roughness_map: Some(spec_id),
        mask_map: Some(mask_id),
    };
    let cooked_maps = with_maps.encode_cooked().unwrap();
    let make_maps_source = |spec_kind| {
        let mut files = MemoryAssetSource::new();
        files
            .insert(&asset_id_path(id), cooked_maps.clone())
            .unwrap();
        RuntimeAssetSource::from_memory_with_kinds(
            RuntimeAssetMode::Cooked,
            files,
            [
                (id, NpakEntryKind::TileSet),
                (with_maps.image, NpakEntryKind::Image),
                (normal_id, NpakEntryKind::Image),
                (spec_id, spec_kind),
                (mask_id, NpakEntryKind::Image),
            ],
        )
    };
    let prepared =
        prepare_asset(&make_maps_source(NpakEntryKind::Image), id, &TileSetLoader).unwrap();
    assert_eq!(prepared.value(), &with_maps);
    assert_eq!(
        prepared.dependencies(),
        &[
            AssetProductRef::primary(with_maps.image),
            AssetProductRef::primary(normal_id),
            AssetProductRef::primary(spec_id),
            AssetProductRef::primary(mask_id),
        ]
    );
    let bad = prepare_asset(&make_maps_source(NpakEntryKind::Raw), id, &TileSetLoader);
    let Err(AssetLoadError::Decode { source, .. }) = bad else {
        panic!("expected companion map wrong-kind error");
    };
    assert!(matches!(
        source.downcast_ref::<TileSetLoaderError>(),
        Some(TileSetLoaderError::ImageKind(AssetError::WrongRuntimeKind {
            id,
            expected: NpakEntryKind::Image,
            actual: NpakEntryKind::Raw,
        })) if *id == spec_id,
    ));
}

#[cfg(all(feature = "runtime", feature = "authoring", any(unix, windows)))]
#[test]
fn project_discovery_loads_a_tileset_by_its_generated_kind() {
    use std::{fs, io};

    use nara_asset::{
        AssetLoadError, AssetScanMode, AssetSourcePath, NpakEntryKind, ProjectAssetDatabase,
        RuntimeAssetSource, prepare_asset,
        tilemap::{MAX_TILESET_SOURCE_BYTES, TileSetLoader},
    };

    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("assets");
    fs::create_dir(&directory).unwrap();
    let tile_path = directory.join("world.TILESET.RON");
    fs::write(&tile_path, SOURCE).unwrap();
    fs::write(directory.join("atlas.png"), []).unwrap();
    fs::write(
        directory.join("atlas.png.meta"),
        format!(r#"(id: "{IMAGE_ID}", importer: "nara.image", settings: ())"#),
    )
    .unwrap();
    let scope = AssetSourcePath::new("assets").unwrap();
    let path = AssetSourcePath::new("assets/world.TILESET.RON").unwrap();
    let database =
        ProjectAssetDatabase::scan(root.path(), &[scope], AssetScanMode::Discover).unwrap();
    let record = database.record_for_path(&path).unwrap();
    assert_eq!(record.meta().unwrap().importer(), "nara.tileset");
    let id = record.stable_id();
    let source = RuntimeAssetSource::from_project_dir(root.path(), "assets").unwrap();
    assert_eq!(
        source.backend().kind(id).unwrap(),
        Some(NpakEntryKind::TileSet)
    );
    let prepared = prepare_asset(&source, id, &TileSetLoader).unwrap();
    assert_eq!(prepared.value(), &TileSetAsset::from_ron(SOURCE).unwrap());

    fs::File::create(tile_path)
        .unwrap()
        .set_len((MAX_TILESET_SOURCE_BYTES + 1) as u64)
        .unwrap();
    assert!(matches!(
        prepare_asset(&source, id, &TileSetLoader),
        Err(AssetLoadError::Read { source, .. }) if source.kind() == io::ErrorKind::FileTooLarge,
    ));
}

const FIELD: TileTerrainId = TileTerrainId(0);
const WATER: TileTerrainId = TileTerrainId(1);

fn candidate(tile: u32, weight: u16) -> TileRuleCandidate {
    TileRuleCandidate {
        transform: Default::default(),
        tile: TileIndex(tile),
        weight,
    }
}

fn with_rules() -> TileSetAsset {
    use TileNeighborMatch::{Any, Empty, SameTerrain, Terrain};
    let mut asset = fixture();
    asset.terrains = vec![
        TileTerrain {
            group_mask: Default::default(),
            collision: Default::default(),
            name: "field".into(),
            default_tile: TileIndex(0),
        },
        TileTerrain {
            group_mask: Default::default(),
            collision: Default::default(),
            name: "湖".into(),
            default_tile: TileIndex(2),
        },
    ];
    asset.rules = vec![
        TileAutotileRule {
            layer: 0,
            chance: 10_000,
            symmetry: Default::default(),
            extra_neighbors: vec![],
            dual_corners: None,
            terrain: FIELD,
            priority: -1,
            neighbors: TileRuleNeighbors::cardinal(Any, Terrain(WATER), Any, Any),
            candidates: vec![candidate(1, 1)],
        },
        TileAutotileRule {
            layer: 0,
            chance: 10_000,
            symmetry: Default::default(),
            extra_neighbors: vec![],
            dual_corners: None,
            terrain: FIELD,
            priority: 5,
            neighbors: TileRuleNeighbors::cardinal(SameTerrain, Any, Empty, Any),
            candidates: vec![candidate(0, 1), candidate(1, 9)],
        },
        TileAutotileRule {
            layer: 0,
            chance: 10_000,
            symmetry: Default::default(),
            extra_neighbors: vec![],
            dual_corners: None,
            terrain: FIELD,
            priority: 5,
            neighbors: TileRuleNeighbors::cardinal(SameTerrain, Any, Empty, Any),
            candidates: vec![candidate(2, 1)],
        },
    ];
    asset
}

#[test]
fn rule_tile_uses_priority_declaration_order_and_seeded_weights() {
    let asset = with_rules();
    let none = [None; 8];
    assert_eq!(
        asset.resolve_rule_tile(FIELD, none, 0),
        Some(TileIndex(0).into())
    );
    assert_eq!(
        asset.resolve_rule_tile(WATER, none, 0),
        Some(TileIndex(2).into())
    );
    assert_eq!(asset.resolve_rule_tile(TileTerrainId(2), none, 0), None);

    let mut neighbors = none;
    neighbors[2] = Some(WATER);
    assert_eq!(
        asset.resolve_rule_tile(FIELD, neighbors, 0),
        Some(TileIndex(1).into())
    );
    neighbors[0] = Some(FIELD);
    let lookup = asset.rule_lookup().unwrap();
    let mut counts = [0; 3];
    let decoded = TileSetAsset::from_cooked(&asset.encode_cooked().unwrap()).unwrap();
    let decoded_lookup = decoded.rule_lookup().unwrap();
    for seed in 0..1024 {
        let tile = asset.resolve_rule_tile(FIELD, neighbors, seed).unwrap();
        counts[tile.tile.raw() as usize] += 1;
        assert_eq!(lookup.resolve_rule_tile(FIELD, neighbors, seed), Some(tile));
        assert_eq!(
            decoded_lookup.resolve_rule_tile(FIELD, neighbors, seed),
            Some(tile)
        );
        assert_eq!(
            decoded.resolve_rule_tile(FIELD, neighbors, seed),
            Some(tile)
        );
    }
    assert!((50..150).contains(&counts[0]), "counts: {counts:?}");
    assert_eq!(counts[2], 0);
    neighbors[4] = Some(WATER);
    assert_eq!(
        asset.resolve_rule_tile(FIELD, neighbors, 0),
        Some(TileIndex(1).into())
    );
}

#[test]
fn indexed_rules_isolate_terrains_and_preserve_priority_and_authored_ties() {
    let mut asset = with_rules();
    asset.rules.insert(
        1,
        TileAutotileRule {
            layer: 0,
            chance: 10_000,
            symmetry: Default::default(),
            extra_neighbors: vec![],
            dual_corners: None,
            terrain: WATER,
            priority: i16::MAX,
            neighbors: TileRuleNeighbors::default(),
            candidates: vec![candidate(0, 1)],
        },
    );
    let lookup = asset.rule_lookup().unwrap();
    let mut neighbors = [None; 8];
    assert_eq!(
        lookup.resolve_rule_tile(FIELD, neighbors, 0),
        Some(TileIndex(0).into())
    );
    assert_eq!(
        lookup.resolve_rule_tile(WATER, neighbors, 0),
        Some(TileIndex(0).into())
    );
    assert_eq!(
        lookup.resolve_rule_tile(TileTerrainId(2), neighbors, 0),
        None
    );
    neighbors[2] = Some(WATER);
    assert_eq!(
        lookup.resolve_rule_tile(FIELD, neighbors, 0),
        Some(TileIndex(1).into())
    );
    neighbors[0] = Some(FIELD);
    for seed in 0..32 {
        assert_eq!(
            lookup.resolve_rule_tile(FIELD, neighbors, seed),
            asset.resolve_rule_tile(FIELD, neighbors, seed)
        );
        assert_ne!(
            lookup.resolve_rule_tile(FIELD, neighbors, seed),
            Some(TileIndex(2).into())
        );
    }
    let retained = lookup.into_owned();
    asset.rules.swap(2, 3);
    let lookup = asset.rule_lookup().unwrap();
    assert!(!retained.matches_tileset(&asset));
    assert_eq!(
        lookup.resolve_rule_tile(FIELD, neighbors, 0),
        Some(TileIndex(2).into())
    );
}

#[test]
fn blob_rules_ignore_unsupported_diagonals_and_grid_uses_world_coordinates() {
    let mut asset = with_rules();
    // Connected North and East with a disconnected North-East inner corner.
    asset.rules = vec![TileAutotileRule {
        layer: 0,
        chance: 10_000,
        symmetry: Default::default(),
        extra_neighbors: vec![],
        dual_corners: None,
        terrain: FIELD,
        priority: 0,
        neighbors: TileRuleNeighbors::blob(0b0000_0101),
        candidates: vec![candidate(1, 1), candidate(2, 2)],
    }];
    let cells = [Some(FIELD), Some(FIELD), Some(FIELD), None];
    let origin = (-8, 15);
    let seed = 27;
    let neighbors = [Some(FIELD), None, Some(FIELD), None, None, None, None, None];
    let expected = asset.resolve_rule_tile_at(FIELD, neighbors, origin, seed);
    assert_eq!(
        asset
            .resolve_terrain_grid(&cells, 2, 2, origin, seed)
            .unwrap(),
        [
            expected,
            Some(TileIndex(0).into()),
            Some(TileIndex(0).into()),
            None
        ]
    );
    assert!(expected.is_some_and(|tile| tile.tile != TileIndex(0)));
    let mut ignored = neighbors;
    ignored[5] = Some(FIELD);
    assert_eq!(
        asset.resolve_rule_tile_at(FIELD, ignored, origin, seed),
        expected
    );
    ignored[1] = Some(FIELD);
    assert_eq!(
        asset.resolve_rule_tile_at(FIELD, ignored, origin, seed),
        Some(TileIndex(0).into())
    );
    assert!(
        asset
            .resolve_terrain_grid(&cells, 2, 2, (i32::MAX, 0), seed)
            .is_err()
    );
    assert!(
        asset
            .resolve_terrain_grid(&cells, 3, 2, origin, seed)
            .is_err()
    );
}

#[test]
fn terrain_rules_have_canonical_wire_order_and_strict_record_validation() {
    let asset = with_rules();
    let bytes = asset.encode_cooked().unwrap();
    let mut reordered = asset.clone();
    reordered.rules.rotate_left(1);
    assert_eq!(reordered.encode_cooked().unwrap(), bytes);
    let decoded = TileSetAsset::from_cooked(&bytes).unwrap();
    assert_eq!(decoded.terrains, asset.terrains);
    assert_eq!(decoded.rules, reordered.rules);
    assert_eq!(decoded.encode_cooked().unwrap(), bytes);
    for end in 68..bytes.len() {
        assert!(
            TileSetAsset::from_cooked(&bytes[..end]).is_err(),
            "end {end}"
        );
    }
    // The first name begins after the fixed prefix, tile rows, default tile and length.
    const FIRST_TERRAIN: usize = 68 + 3 * 5 + 2;
    const FIRST_RULE: usize = FIRST_TERRAIN + 12 + 5 + 12 + 3;
    for (offset, replacement) in [
        (64, (MAX_TILESET_TERRAINS as u16 + 1).to_le_bytes().to_vec()),
        (66, (MAX_TILESET_RULES as u16 + 1).to_le_bytes().to_vec()),
        (FIRST_TERRAIN, vec![3]),
        (
            FIRST_TERRAIN + 2,
            vec![MAX_TILE_TERRAIN_NAME_BYTES as u8 + 1],
        ),
        (FIRST_TERRAIN + 3, vec![0xff]),
        (FIRST_RULE, vec![2]),
        (FIRST_RULE + 2, (-2i16).to_le_bytes().to_vec()),
        (FIRST_RULE + 4, vec![8]),
        (FIRST_RULE + 4, vec![4, 2, 0]),
        (FIRST_RULE + 51, vec![0]),
        (FIRST_RULE + 51, vec![MAX_TILE_RULE_CANDIDATES as u8 + 1]),
        (FIRST_RULE + 52, vec![3]),
        (FIRST_RULE + 54, vec![0]),
    ] {
        let mut damaged = bytes.clone();
        damaged[offset..offset + replacement.len()].copy_from_slice(&replacement);
        assert!(
            TileSetAsset::from_cooked(&damaged).is_err(),
            "offset {offset}"
        );
    }

    let mut invalid = asset;
    invalid.rules[0].candidates[0].weight = 0;
    assert!(invalid.encode_cooked().is_err());
    invalid.rules.clear();
    invalid.terrains[0].name.clear();
    assert!(invalid.encode_cooked().is_err());
}

#[cfg(feature = "authoring")]
#[test]
fn authored_rules_admit_optional_neighbors_and_validate_ids() {
    let authored = SOURCE.replace(
        "tiles:",
        r#"
        terrains: [(name: "field", default_tile: (0))],
        rules: [(terrain: (0), priority: 2, neighbors: (n: Empty),
                 candidates: [(tile: (0), weight: 10)])],
        tiles:"#,
    );
    let asset = TileSetAsset::from_ron(&authored).unwrap();
    assert_eq!(asset.rules[0].neighbors.n, TileNeighborMatch::Empty);
    assert_eq!(asset.rules[0].neighbors.ne, TileNeighborMatch::Any);
    assert_eq!(
        asset.resolve_rule_tile(FIELD, [None; 8], 0),
        Some(TileIndex(0).into())
    );
    assert_eq!(
        TileSetAsset::from_cooked(&asset.encode_cooked().unwrap()).unwrap(),
        asset
    );
    assert!(TileSetAsset::from_ron(&authored.replace("terrain: (0)", "terrain: (1)")).is_err());
}

#[test]
fn atlas_layout_builders_validate_margin_and_spacing() {
    let grid = TileAtlasLayout::new(Vec2::new(4.0, 8.0), 3, 2).unwrap();
    let margin = Vec2::new(1.0, 2.0);
    let spacing = Vec2::new(2.0, 1.0);
    let layout = grid
        .try_with_margin(margin)
        .unwrap()
        .try_with_spacing(spacing)
        .unwrap();
    assert_eq!(layout, grid.with_margin(margin).with_spacing(spacing));
    assert_eq!(layout.atlas_size(), Vec2::new(18.0, 21.0));

    for invalid in [-1.0, f32::NAN, f32::INFINITY, f32::MAX] {
        assert!(grid.try_with_margin(Vec2::new(0.0, invalid)).is_none());
        // Three columns overflow the atlas extent for MAX spacing.
        assert!(grid.try_with_spacing(Vec2::new(invalid, 0.0)).is_none());
    }
}

#[test]
fn atlas_layout_rejects_stride_overflow_even_with_one_tile() {
    let grid = TileAtlasLayout::new(Vec2::splat(f32::MAX), 1, 1).unwrap();
    assert!(grid.try_with_spacing(Vec2::splat(f32::MAX)).is_none());
}

#[test]
fn normalized_region_stays_finite_when_f32_offset_product_would_overflow() {
    let layout = TileAtlasLayout::new(Vec2::new(f32::from_bits(0x722aaaaa), 1.0), 21, 1)
        .unwrap()
        .try_with_spacing(Vec2::new(f32::from_bits(0x7d4cccca), 0.0))
        .unwrap();
    let region = layout.normalized_region(TileIndex(20)).unwrap();
    assert!(region.min.is_finite() && region.size.is_finite());
    assert!(region.min.x <= 1.0 && region.min.x >= 0.0);
}

#[cfg(feature = "runtime")]
#[test]
fn independent_consumers_catch_up_to_one_edit_revision() {
    use nara_asset::tilemap::{
        TileRect,
        TilemapConsumer::{Lighting, Nav, Physics, Render},
        TilemapMutationLog,
    };

    let log = TilemapMutationLog::new(Vec2::ONE);
    let mut state = log.snapshot();
    let solid = TileDefinition {
        solid: true,
        ..Default::default()
    };
    for y in 0..64 {
        state.record((32, y), solid);
    }
    for reader in [Render, Nav, Lighting] {
        state.commit(reader, 64);
    }
    state.record((32, 32), TileDefinition::default());
    assert!(!state.solid((32, 32)));
    assert_eq!(
        state.pending(Physics),
        Some(TileRect {
            min: (32, 0),
            max: (32, 63),
        })
    );
    state.commit(Physics, 63);
    for reader in [Render, Nav, Lighting] {
        assert_eq!(state.pending(reader), Some(TileRect::cell(32, 32)));
        state.commit(reader, 1);
    }
    let r = state.revisions();
    assert_eq!(
        [r.render_rev, r.physics_rev, r.nav_rev, r.lighting_rev],
        [r.edit_revision; 4]
    );
    assert_eq!(r.edit_revision, 65);
}

#[test]
fn cardinal_block_solvers_handle_masks_runs_clamping_and_bounds() {
    for mask in 0u8..16 {
        assert_eq!(
            cardinal_autotile_mask(mask & 1 != 0, mask & 2 != 0, mask & 4 != 0, mask & 8 != 0),
            mask
        );
    }

    let mut cells = vec![0u16; 15];
    cells[14] = 99;
    for (target, expected_center) in [(7, 17), (6, 25), (8, 27), (12, 28), (2, 32)] {
        assert!(resolve_cardinal_block_cell(
            &mut cells, 5, target, 17, 32, false
        ));
        assert_eq!(cells[7], expected_center);
    }
    assert_eq!([cells[2], cells[12], cells[14]], [18, 21, 99]);

    let mut batch = vec![0u16; 15];
    batch[14] = 99;
    for index in [2, 6, 7, 8, 12] {
        batch[index] = 17;
    }
    assert!(resolve_cardinal_block_grid(&mut batch, 5, 17, 32));
    assert_eq!(batch, cells);
    assert!(!resolve_cardinal_block_grid(&mut batch, 5, 17, 32));

    assert!(resolve_cardinal_block_cell(&mut cells, 5, 7, 17, 32, true));
    assert_eq!(
        [cells[2], cells[6], cells[7], cells[8], cells[12]],
        [17, 17, 0, 17, 17]
    );

    let mut small = vec![1u16; 3];
    assert!(resolve_cardinal_block_grid(&mut small, 3, 1, 2));
    assert_eq!(small, [2, 2, 2]);

    let mut ragged = vec![1u16; 5];
    assert!(resolve_cardinal_block_cell(&mut ragged, 3, 4, 1, 16, false));
    assert!(!resolve_cardinal_block_cell(
        &mut ragged,
        0,
        0,
        1,
        16,
        false
    ));
    assert!(!resolve_cardinal_block_cell(
        &mut ragged,
        3,
        5,
        1,
        16,
        false
    ));
    assert!(!resolve_cardinal_block_cell(
        &mut ragged,
        3,
        0,
        0,
        16,
        false
    ));
    assert!(!resolve_cardinal_block_cell(&mut ragged, 3, 0, 5, 4, false));
    assert!(!resolve_cardinal_block_grid(&mut ragged, 0, 1, 16));
    assert!(!resolve_cardinal_block_grid(&mut ragged, 3, 0, 16));
    assert!(!resolve_cardinal_block_grid(&mut ragged, 3, 5, 4));
}

#[test]
fn halo_terrain_solve_matches_monolithic_grid_across_chunk_seams() {
    use TileNeighborMatch::{Any, DifferentTerrain, Terrain};

    let mut asset = TileSetAsset {
        auto_layers: vec![],
        animations: Vec::new(),
        image: IMAGE_ID.parse().unwrap(),
        maps: Default::default(),
        layout: TileAtlasLayout::grid(Vec2::splat(8.0), 6, 1),
        sampler: SamplerDescriptor::LINEAR_CLAMP,
        tiles: vec![TileDefinition::default(); 6],
        terrains: vec![
            TileTerrain {
                group_mask: Default::default(),
                collision: Default::default(),
                name: "field".into(),
                default_tile: TileIndex(0),
            },
            TileTerrain {
                group_mask: Default::default(),
                collision: Default::default(),
                name: "water".into(),
                default_tile: TileIndex(1),
            },
        ],
        rules: Vec::new(),
    };
    asset.rules.push(TileAutotileRule {
        layer: 0,
        chance: 10_000,
        symmetry: Default::default(),
        extra_neighbors: vec![],
        dual_corners: None,
        terrain: FIELD,
        priority: 10,
        neighbors: TileRuleNeighbors::cardinal(Any, Terrain(WATER), Any, Any),
        candidates: vec![candidate(2, 1)],
    });
    for diagonal in [1, 3, 5, 7] {
        let mut mask = [Any; 8];
        mask[diagonal] = DifferentTerrain;
        asset.rules.push(TileAutotileRule {
            layer: 0,
            chance: 10_000,
            symmetry: Default::default(),
            extra_neighbors: vec![],
            dual_corners: None,
            terrain: FIELD,
            priority: 5,
            neighbors: TileRuleNeighbors::new(mask),
            candidates: vec![candidate(3, 1), candidate(4, 2), candidate(5, 3)],
        });
    }
    asset.rules.push(TileAutotileRule {
        layer: 0,
        chance: 10_000,
        symmetry: Default::default(),
        extra_neighbors: vec![],
        dual_corners: None,
        terrain: WATER,
        priority: 5,
        neighbors: TileRuleNeighbors::blob(0b0000_0101),
        candidates: vec![candidate(4, 1), candidate(5, 2)],
    });

    let full_w = 8u32;
    let full_h = 6u32;
    let origin = (-5, -3);
    let seed = 0x5EED_CAFE_1234_5678u64;
    let mut full = vec![Some(FIELD); (full_w * full_h) as usize];
    for (x, y, value) in [
        (4, 2, Some(WATER)),
        (4, 3, Some(WATER)),
        (5, 3, Some(WATER)),
        (4, 4, Some(WATER)),
        (3, 3, None),
        (2, 2, None),
        (5, 1, None),
    ] {
        full[(y * full_w + x) as usize] = value;
    }

    let monolithic = asset
        .resolve_terrain_grid(&full, full_w, full_h, origin, seed)
        .unwrap();

    let world_lookup = |wx: i32, wy: i32| {
        let lx = wx - origin.0;
        let ly = wy - origin.1;
        if (0..full_w as i32).contains(&lx) && (0..full_h as i32).contains(&ly) {
            full[(ly as u32 * full_w + lx as u32) as usize]
        } else {
            None
        }
    };

    let chunk_w = 4u32;
    let chunk_h = 3u32;
    let mut seam_needed_halo = false;
    for cy in 0..2u32 {
        for cx in 0..2u32 {
            let x0 = cx * chunk_w;
            let y0 = cy * chunk_h;
            let mut chunk_cells = Vec::with_capacity((chunk_w * chunk_h) as usize);
            let mut expected = Vec::with_capacity((chunk_w * chunk_h) as usize);
            for y in y0..y0 + chunk_h {
                for x in x0..x0 + chunk_w {
                    let idx = (y * full_w + x) as usize;
                    chunk_cells.push(full[idx]);
                    expected.push(monolithic[idx]);
                }
            }
            let chunk_origin = (origin.0 + x0 as i32, origin.1 + y0 as i32);
            let with_halo = asset
                .resolve_terrain_grid_with_halo(
                    &chunk_cells,
                    chunk_w,
                    chunk_h,
                    chunk_origin,
                    seed,
                    world_lookup,
                )
                .unwrap();
            assert_eq!(
                with_halo, expected,
                "chunk ({cx}, {cy}) must match monolithic"
            );

            let without_halo = asset
                .resolve_terrain_grid(&chunk_cells, chunk_w, chunk_h, chunk_origin, seed)
                .unwrap();
            if without_halo != expected {
                seam_needed_halo = true;
            }
        }
    }
    assert!(seam_needed_halo);

    assert!(matches!(
        asset.resolve_terrain_grid_with_halo(&[Some(FIELD)], 1, 1, (0, 0), seed, |_, _| Some(
            TileTerrainId(9)
        ),),
        Err(TileSetAssetError::UnknownTerrain(TileTerrainId(9)))
    ));
}

#[test]
fn ntls_v2_surface_maps_cover_all_masks_empty_tiles_and_full_sections() {
    let normal: AssetId = "0193a100-2222-7000-8000-000000000001".parse().unwrap();
    let spec: AssetId = "0193a100-2222-7000-8000-000000000002".parse().unwrap();
    let mask_id: AssetId = "0193a100-2222-7000-8000-000000000003".parse().unwrap();

    // 1. All 7 non-zero 3-bit presence masks on static tileset.
    for bits in 1u8..=7 {
        let mut asset = fixture();
        asset.maps = TileSetMaps {
            normal_map: (bits & 1 != 0).then_some(normal),
            specular_roughness_map: (bits & 2 != 0).then_some(spec),
            mask_map: (bits & 4 != 0).then_some(mask_id),
        };
        let bytes = asset.encode_cooked().unwrap();
        assert_eq!(bytes[11], asset.sampler.anisotropy_clamp.get() | 0x80);
        assert_eq!(bytes[68 + 3 * 5], bits);
        let decoded = TileSetAsset::from_cooked(&bytes).unwrap();
        assert_eq!(decoded, asset);
        assert_eq!(decoded.encode_cooked().unwrap(), bytes);
    }

    // 2. Empty tiles vector with valid non-empty atlas layout + companion maps.
    let mut empty_tiles = fixture();
    empty_tiles.tiles.clear();
    empty_tiles.maps = TileSetMaps {
        normal_map: Some(normal),
        specular_roughness_map: None,
        mask_map: Some(mask_id),
    };
    let empty_bytes = empty_tiles.encode_cooked().unwrap();
    assert_eq!(empty_bytes[11] & 0x80, 0x80);
    assert_eq!(empty_bytes[68], 0b101);
    assert_eq!(empty_bytes.len(), 68 + 1 + 32 + 2);
    assert_eq!(
        TileSetAsset::from_cooked(&empty_bytes).unwrap(),
        empty_tiles
    );

    // 3. Animated tileset + maps.
    let mut animated = fixture();
    animated.animations.push(TileAnimationSequence {
        tile_id: 0,
        frames: vec![
            TileAnimationFrame {
                tile_id: 0,
                duration_ms: 100,
            },
            TileAnimationFrame {
                tile_id: 1,
                duration_ms: 150,
            },
        ],
    });
    animated.maps = TileSetMaps {
        normal_map: Some(normal),
        specular_roughness_map: Some(spec),
        mask_map: None,
    };
    let anim_bytes = animated.encode_cooked().unwrap();
    assert_eq!(TileSetAsset::from_cooked(&anim_bytes).unwrap(), animated);

    // 4. Full combination: animations + maps + terrains + rules simultaneously.
    let mut full = with_rules();
    full.animations = animated.animations.clone();
    full.maps = TileSetMaps {
        normal_map: Some(normal),
        specular_roughness_map: Some(spec),
        mask_map: Some(mask_id),
    };
    let full_bytes = full.encode_cooked().unwrap();
    let decoded_full = TileSetAsset::from_cooked(&full_bytes).unwrap();
    assert_eq!(decoded_full.maps, full.maps);
    assert_eq!(decoded_full.animations, full.animations);
    assert_eq!(decoded_full.terrains, full.terrains);
    assert_eq!(decoded_full.encode_cooked().unwrap(), full_bytes);

    // 5. Truncation at every byte boundary & trailing byte rejected.
    for len in 0..full_bytes.len() {
        assert!(
            TileSetAsset::from_cooked(&full_bytes[..len]).is_err(),
            "truncated full payload at len {len}"
        );
    }
    let mut trailing = full_bytes.clone();
    trailing.push(0);
    assert!(TileSetAsset::from_cooked(&trailing).is_err());
}

#[test]
fn ntls_v2_surface_maps_reject_malformed_flags_masks_and_uuids() {
    let normal: AssetId = "0193a100-2222-7000-8000-000000000001".parse().unwrap();
    let mut asset = fixture();
    asset.maps.normal_map = Some(normal);
    let bytes = asset.encode_cooked().unwrap();
    let mask_offset = 68 + 3 * 5;

    // Invalid anisotropy combined with SURFACE_MAPS_FLAG (0, 17, high reserved bits).
    for bad_byte_11 in [0x00u8, 17, 0x80, 0x80 | 17, 0x40 | 1, 0xC0 | 1] {
        let mut damaged = bytes.clone();
        damaged[11] = bad_byte_11;
        assert!(
            TileSetAsset::from_cooked(&damaged).is_err(),
            "byte 11 = {bad_byte_11:#04x}"
        );
    }

    // SURFACE_MAPS_FLAG set with mask == 0 or unknown mask bits (0x08, 0x10, 0x80, 0xff).
    for bad_mask in [0x00u8, 0x08, 0x09, 0x10, 0x80, 0xff] {
        let mut damaged = bytes.clone();
        damaged[mask_offset] = bad_mask;
        assert!(
            TileSetAsset::from_cooked(&damaged).is_err(),
            "mask = {bad_mask:#04x}"
        );
    }

    // Nil UUID in companion map slot rejected.
    let mut nil_uuid = bytes.clone();
    nil_uuid[mask_offset + 1..mask_offset + 17].fill(0);
    assert!(TileSetAsset::from_cooked(&nil_uuid).is_err());

    // Truncation at every byte inside the surface maps section rejected.
    for len in mask_offset..bytes.len() {
        assert!(
            TileSetAsset::from_cooked(&bytes[..len]).is_err(),
            "truncated surface maps at len {len}"
        );
    }
}

#[cfg(feature = "authoring")]
#[test]
fn tileset_ron_parses_companion_surface_maps_and_rejects_bad_uuids() {
    let normal = "0193a100-3333-7000-8000-000000000001";
    let spec = "0193a100-3333-7000-8000-000000000002";
    let mask = "0193a100-3333-7000-8000-000000000003";
    let authored = SOURCE.replace(
        "layout:",
        &format!(
            r#"maps: (normal_map: Some("{normal}"), specular_roughness_map: Some("{spec}"), mask_map: Some("{mask}")), layout:"#
        ),
    );
    let asset = TileSetAsset::from_ron(&authored).unwrap();
    assert_eq!(asset.maps.normal_map, Some(normal.parse().unwrap()));
    assert_eq!(
        asset.maps.specular_roughness_map,
        Some(spec.parse().unwrap())
    );
    assert_eq!(asset.maps.mask_map, Some(mask.parse().unwrap()));
    assert_eq!(
        TileSetAsset::from_cooked(&asset.encode_cooked().unwrap()).unwrap(),
        asset
    );

    let nil_normal = authored.replace(normal, "00000000-0000-0000-0000-000000000000");
    assert!(TileSetAsset::from_ron(&nil_normal).is_err());
}
