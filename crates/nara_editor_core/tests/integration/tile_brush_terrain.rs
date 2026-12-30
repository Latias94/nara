#![cfg(any(unix, windows))]

use nara_asset::tilemap::{
    TileAtlasLayout, TileAutotileRule, TileDefinition, TileIndex, TileNeighborMatch,
    TileRuleCandidate, TileRuleNeighbors, TileSetAsset, TileTerrain, TileTerrainId,
    cardinal_autotile_mask, resolve_cardinal_block_grid,
};
use nara_core::{DocumentId, Vec2};
use nara_editor_core::viewport::{
    TileBrushMode, TileBrushState, TileStroke, autotile_mask, selected_tilemap,
};
use nara_editor_core::{DocumentWorkspace, EditorDocument, EditorRegistry, EditorSession};
use nara_reflect::{ComponentSchemaCatalog, PackedU16};
use nara_scene::{
    authoring::{SceneDocument, SceneEntity, builtin_component_schemas},
    components::{TilemapSource, TilemapTerrainIntent},
    cook::cook_flattened_scene,
    cooked::{CookedRegistry, CookedScene},
};

const TILESET_ID: &str = "ac46193e-2e80-4a44-934a-000000000011";
const SCENE_ID: &str = "97270f99-fd97-483f-a605-a1e7acaea745";
const ENTITY_ID: &str = "fc46193e-2e80-4a44-934a-000000000001";

const GRASS: TileTerrainId = TileTerrainId(0);
const MOSS: TileTerrainId = TileTerrainId(1);

fn base_map(width: u32, height: u32, origin: (i32, i32)) -> TilemapSource {
    TilemapSource {
        projection: Default::default(),
        tileset: nara_asset::AssetProductRef::primary(TILESET_ID.parse().unwrap()),
        tile_size: Vec2::new(8.0, 8.0),
        width,
        height,
        origin_x: origin.0,
        origin_y: origin.1,
        layer: 0,
        cells: PackedU16(vec![0; (width * height) as usize]),
    }
}

fn open_fixture(
    map: TilemapSource,
    intent: Option<TilemapTerrainIntent>,
) -> (DocumentWorkspace, DocumentId, tempfile::TempDir) {
    let mut scene = SceneDocument::new(SCENE_ID.parse().unwrap());
    let mut row = SceneEntity::new(ENTITY_ID.parse().unwrap(), "TerrainLayer");
    row.set(&map).unwrap();
    if let Some(intent) = intent {
        row.set(&intent).unwrap();
    }
    let entity = row.id;
    scene.entities.push(row);
    let registry =
        EditorRegistry::new(builtin_component_schemas().unwrap(), Default::default()).unwrap();
    let mut ws = DocumentWorkspace::new();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("terrain.scene.ron");
    scene.write(&path).unwrap();
    let doc = ws
        .open_scene(EditorSession::new(
            EditorDocument::open(&path).unwrap(),
            registry,
        ))
        .unwrap();
    ws.selection_mut(doc).unwrap().replace([entity]);
    (ws, doc, dir)
}

fn current_intent(ws: &DocumentWorkspace, doc: DocumentId) -> Option<TilemapTerrainIntent> {
    ws.session(doc).unwrap().preview_scene().entities[0]
        .typed::<TilemapTerrainIntent>()
        .unwrap()
}

fn current_cells(ws: &DocumentWorkspace, doc: DocumentId) -> Vec<u16> {
    selected_tilemap(ws.session(doc).unwrap())
        .unwrap()
        .1
        .cells
        .0
}

fn candidate(tile: u32, weight: u16) -> TileRuleCandidate {
    TileRuleCandidate {
        transform: Default::default(),
        tile: TileIndex(tile),
        weight,
    }
}

/// Tileset where Grass (0) and Moss (1) intentionally share candidate tile 2 when exposed
/// on the south edge, while resolving differently once adjacent to another terrain or corner.
fn shared_candidate_tileset() -> TileSetAsset {
    use TileNeighborMatch::{Any, DifferentTerrain, Empty, SameTerrain, Terrain};

    let mut ne_notch = [Any; 8];
    ne_notch[1] = DifferentTerrain;

    TileSetAsset {
        auto_layers: vec![],
        animations: Vec::new(),
        image: TILESET_ID.parse().unwrap(),
        maps: Default::default(),
        layout: TileAtlasLayout::grid(Vec2::splat(8.0), 9, 1),
        sampler: Default::default(),
        tiles: vec![TileDefinition::default(); 9],
        terrains: vec![
            TileTerrain {
                group_mask: Default::default(),
                collision: Default::default(),
                name: "Grass".into(),
                default_tile: TileIndex(0),
            },
            TileTerrain {
                group_mask: Default::default(),
                collision: Default::default(),
                name: "Moss".into(),
                default_tile: TileIndex(1),
            },
        ],
        rules: vec![
            // High-priority seam rules distinguishing Grass vs Moss when they meet a neighbor.
            TileAutotileRule {
                layer: 0,
                chance: 10_000,
                symmetry: Default::default(),
                extra_neighbors: vec![],
                dual_corners: None,
                terrain: GRASS,
                priority: 20,
                neighbors: TileRuleNeighbors::cardinal(Any, Terrain(MOSS), Any, Any),
                candidates: vec![candidate(3, 1)],
            },
            TileAutotileRule {
                layer: 0,
                chance: 10_000,
                symmetry: Default::default(),
                extra_neighbors: vec![],
                dual_corners: None,
                terrain: MOSS,
                priority: 20,
                neighbors: TileRuleNeighbors::cardinal(Any, SameTerrain, Any, Any),
                candidates: vec![candidate(4, 1)],
            },
            // Both Grass and Moss resolve to the EXACT same shared candidate tile (2) when
            // isolated above an empty south cell! Reverse-inference from resolved tile IDs
            // corrupts Moss cells into Grass on subsequent strokes.
            TileAutotileRule {
                layer: 0,
                chance: 10_000,
                symmetry: Default::default(),
                extra_neighbors: vec![],
                dual_corners: None,
                terrain: GRASS,
                priority: 10,
                neighbors: TileRuleNeighbors::cardinal(Any, Any, Empty, Any),
                candidates: vec![candidate(2, 1)],
            },
            TileAutotileRule {
                layer: 0,
                chance: 10_000,
                symmetry: Default::default(),
                extra_neighbors: vec![],
                dual_corners: None,
                terrain: MOSS,
                priority: 10,
                neighbors: TileRuleNeighbors::cardinal(Any, Any, Empty, Any),
                candidates: vec![candidate(2, 1)],
            },
            // Diagonal notch rule with weighted random candidates for seed tests.
            TileAutotileRule {
                layer: 0,
                chance: 10_000,
                symmetry: Default::default(),
                extra_neighbors: vec![],
                dual_corners: None,
                terrain: GRASS,
                priority: 5,
                neighbors: TileRuleNeighbors::new(ne_notch),
                candidates: vec![candidate(5, 1), candidate(6, 2), candidate(7, 3)],
            },
        ],
    }
}

#[test]
fn persisted_terrain_intent_survives_shared_candidate_tiles_and_scene_reopen() {
    let tileset = shared_candidate_tileset();
    let map = base_map(5, 3, (-1, 2));
    let (mut ws, doc, _dir) = open_fixture(map, None);

    // Paint Grass at (1, 1) and Moss at (2, 1). First paint Moss at (2, 1) alone -> shared tile 2!
    let moss_brush = TileBrushState {
        active_tile: 1,
        mode: TileBrushMode::Auto,
    };
    let mut stroke = TileStroke::begin_auto(&mut ws, doc, moss_brush, tileset.clone(), false)
        .unwrap()
        .unwrap();
    assert!(stroke.sample(&mut ws, Some((2, 1))).unwrap());
    assert!(stroke.finish(&mut ws, true).unwrap());

    // Cell (2, 1) (index 7) displays shared tile 2 (packed 3), yet persisted intent remembers MOSS.
    assert_eq!(current_cells(&ws, doc)[7], 3);
    assert_eq!(current_intent(&ws, doc).unwrap().terrain_at(7), Some(MOSS));

    // Save and reopen the scene from disk, then paint Grass at (1, 1) and Moss at (3, 1).
    ws.save(doc).unwrap();
    let path = ws
        .session(doc)
        .unwrap()
        .document()
        .path()
        .unwrap()
        .to_path_buf();
    let registry =
        EditorRegistry::new(builtin_component_schemas().unwrap(), Default::default()).unwrap();
    let mut reopened_ws = DocumentWorkspace::new();
    let reopened_doc = reopened_ws
        .open_scene(EditorSession::new(
            EditorDocument::open(&path).unwrap(),
            registry,
        ))
        .unwrap();
    reopened_ws
        .selection_mut(reopened_doc)
        .unwrap()
        .replace([ENTITY_ID.parse().unwrap()]);

    // Paint Grass at (1, 1) (index 6). Its east neighbor (2, 1) MUST be seen as MOSS so Grass
    // picks tile 3 (packed 4), NOT shared tile 2!
    let grass_brush = TileBrushState {
        active_tile: 0,
        mode: TileBrushMode::Auto,
    };
    let mut stroke = TileStroke::begin_auto(
        &mut reopened_ws,
        reopened_doc,
        grass_brush,
        tileset.clone(),
        false,
    )
    .unwrap()
    .unwrap();
    assert!(stroke.sample(&mut reopened_ws, Some((1, 1))).unwrap());
    assert!(stroke.finish(&mut reopened_ws, true).unwrap());
    assert_eq!(current_cells(&reopened_ws, reopened_doc)[6], 4);
    assert_eq!(
        current_intent(&reopened_ws, reopened_doc)
            .unwrap()
            .terrain_at(6),
        Some(GRASS)
    );
    assert_eq!(
        current_intent(&reopened_ws, reopened_doc)
            .unwrap()
            .terrain_at(7),
        Some(MOSS)
    );

    // Paint Moss at (3, 1) (index 8) using begin_terrain. Cell (2, 1) now has SameTerrain (MOSS)
    // to the east, so (2, 1) MUST transition from shared tile 2 (packed 3) to tile 4 (packed 5)!
    let mut stroke =
        TileStroke::begin_terrain(&mut reopened_ws, reopened_doc, tileset.clone(), Some(MOSS))
            .unwrap()
            .unwrap();
    assert!(stroke.sample(&mut reopened_ws, Some((3, 1))).unwrap());
    assert!(stroke.finish(&mut reopened_ws, true).unwrap());
    assert_eq!(current_cells(&reopened_ws, reopened_doc)[7], 5);
    assert_eq!(current_cells(&reopened_ws, reopened_doc)[8], 3);

    // Verify full monolithic parity AND scene Cook round-trip parity!
    let (_, final_map) = selected_tilemap(reopened_ws.session(reopened_doc).unwrap()).unwrap();
    let final_intent = current_intent(&reopened_ws, reopened_doc).unwrap();
    assert_eq!(
        final_intent.resolve_tilemap(&final_map, &tileset).unwrap(),
        final_map.cells.0
    );

    let cooked = cook_flattened_scene(
        reopened_ws.session(reopened_doc).unwrap().preview_scene(),
        &ComponentSchemaCatalog::default(),
    )
    .unwrap();
    let mut cooked_registry = CookedRegistry::new();
    cooked_registry.register_builtins().unwrap();
    let parsed = CookedScene::parse(&cooked.bytes).unwrap();
    let prepared = parsed.prepare(&cooked_registry).unwrap();
    let row = prepared.rows().next().unwrap();
    let cooked_map = row.get::<TilemapSource>().unwrap();
    let cooked_intent = row.get::<TilemapTerrainIntent>().unwrap();
    assert_eq!(cooked_intent, &final_intent);
    assert_eq!(
        cooked_intent.resolve_tilemap(cooked_map, &tileset).unwrap(),
        cooked_map.cells.0
    );
}

#[test]
fn non_zero_terrain_seed_and_diagonal_notches_are_preserved_across_undo_redo_and_save() {
    let tileset = shared_candidate_tileset();
    let mut map = base_map(5, 5, (-3, 4));
    let mut terrain = vec![Some(GRASS); 25];
    // Open cell (3, 3) (index 18) creates a NE diagonal notch for cell (2, 2) (index 12).
    terrain[18] = None;

    // Pick a deterministic non-zero seed that resolves cell (2, 2) differently from seed 0.
    let seed0_cells = tileset
        .resolve_terrain_grid(&terrain, 5, 5, (map.origin_x, map.origin_y), 0)
        .unwrap();
    let custom_seed = (1u64..1024)
        .find(|&candidate_seed| {
            let solved = tileset
                .resolve_terrain_grid(&terrain, 5, 5, (map.origin_x, map.origin_y), candidate_seed)
                .unwrap();
            solved[12] != seed0_cells[12]
        })
        .expect("weighted candidates must vary by layer seed");

    // Start with full Grass + persisted non-zero seed.
    let initial_terrains = vec![Some(GRASS); 25];
    let initial_intent = TilemapTerrainIntent::from_terrains(custom_seed, &initial_terrains);
    map.cells.0 = initial_intent.resolve_tilemap(&map, &tileset).unwrap();
    let initial_cells = map.cells.0.clone();

    let (mut ws, doc, _dir) = open_fixture(map, Some(initial_intent.clone()));

    // Erase cell (3, 3) with Auto terrain brush; diagonal neighbor (2, 2) must resolve using
    // `custom_seed`, NOT hardcoded seed 0!
    let mut stroke = TileStroke::begin_auto(
        &mut ws,
        doc,
        TileBrushState {
            active_tile: 0,
            mode: TileBrushMode::Auto,
        },
        tileset.clone(),
        true,
    )
    .unwrap()
    .unwrap();
    assert!(stroke.sample(&mut ws, Some((3, 3))).unwrap());
    assert!(stroke.finish(&mut ws, true).unwrap());

    let expected_intent = TilemapTerrainIntent::from_terrains(custom_seed, &terrain);
    let expected_cells = expected_intent
        .resolve_tilemap(&base_map(5, 5, (-3, 4)), &tileset)
        .unwrap();
    assert_eq!(current_intent(&ws, doc), Some(expected_intent.clone()));
    assert_eq!(current_cells(&ws, doc), expected_cells);
    assert_ne!(
        current_cells(&ws, doc)[12],
        seed0_cells[12].map_or(0, |t| t.tile.0 as u16 + 1)
    );

    // Undo and Redo atomically restore BOTH TilemapSource and TilemapTerrainIntent.
    assert!(ws.undo(doc).unwrap());
    assert_eq!(current_cells(&ws, doc), initial_cells);
    assert_eq!(current_intent(&ws, doc), Some(initial_intent));
    assert!(ws.redo(doc).unwrap());
    assert_eq!(current_cells(&ws, doc), expected_cells);
    assert_eq!(current_intent(&ws, doc), Some(expected_intent.clone()));

    // Manual erase must solve the same weighted diagonal as the terrain brush.
    assert!(ws.undo(doc).unwrap());
    let mut erase = TileStroke::begin_with_tileset(
        &mut ws,
        doc,
        TileBrushState {
            active_tile: 0,
            mode: TileBrushMode::Erase,
        },
        tileset.clone(),
        false,
    )
    .unwrap()
    .unwrap();
    assert!(erase.sample(&mut ws, Some((3, 3))).unwrap());
    assert!(erase.finish(&mut ws, true).unwrap());
    assert_eq!(current_cells(&ws, doc), expected_cells);
    assert_eq!(current_intent(&ws, doc), Some(expected_intent.clone()));

    // Cancelled stroke must leave BOTH TilemapSource and TilemapTerrainIntent untouched.
    let mut cancelled = TileStroke::begin_terrain(&mut ws, doc, tileset, Some(MOSS))
        .unwrap()
        .unwrap();
    assert!(cancelled.sample(&mut ws, Some((2, 2))).unwrap());
    assert_eq!(current_intent(&ws, doc).unwrap().terrain_at(12), Some(MOSS));
    assert!(!cancelled.finish(&mut ws, false).unwrap());
    assert_eq!(current_cells(&ws, doc), expected_cells);
    assert_eq!(current_intent(&ws, doc), Some(expected_intent.clone()));

    // Manual paint on a terrain cell clears its terrain intent atomically, and Undo restores it.
    let mut manual = TileStroke::begin(
        &mut ws,
        doc,
        TileBrushState {
            active_tile: 8,
            mode: TileBrushMode::Paint,
        },
        Some(9),
    )
    .unwrap()
    .unwrap();
    assert!(manual.sample(&mut ws, Some((2, 2))).unwrap());
    assert!(manual.finish(&mut ws, true).unwrap());
    assert_eq!(current_cells(&ws, doc)[12], 9);
    assert_eq!(current_intent(&ws, doc).unwrap().terrain_at(12), None);
    assert!(ws.undo(doc).unwrap());
    assert_eq!(current_cells(&ws, doc), expected_cells);
    assert_eq!(current_intent(&ws, doc), Some(expected_intent.clone()));

    // Save and reopen confirms non-zero seed and intent cells persist to disk.
    ws.save(doc).unwrap();
    let path = ws.session(doc).unwrap().document().path().unwrap();
    let reopened = EditorDocument::open(path).unwrap();
    assert_eq!(
        reopened.scene().entities[0]
            .typed::<TilemapTerrainIntent>()
            .unwrap(),
        Some(expected_intent)
    );
}

#[test]
fn undo_on_first_terrain_stroke_removes_newly_created_terrain_intent_atomically() {
    let tileset = shared_candidate_tileset();
    let map = base_map(4, 4, (0, 0));
    let before_cells = map.cells.0.clone();
    let (mut ws, doc, _dir) = open_fixture(map, None);
    assert_eq!(current_intent(&ws, doc), None);

    let mut stroke = TileStroke::begin_terrain(&mut ws, doc, tileset, Some(GRASS))
        .unwrap()
        .unwrap();
    assert!(stroke.sample(&mut ws, Some((1, 1))).unwrap());
    assert!(stroke.finish(&mut ws, true).unwrap());
    assert!(current_intent(&ws, doc).is_some());
    assert_ne!(current_cells(&ws, doc), before_cells);

    assert!(ws.undo(doc).unwrap());
    assert_eq!(current_cells(&ws, doc), before_cells);
    assert_eq!(current_intent(&ws, doc), None);

    assert!(ws.redo(doc).unwrap());
    assert_eq!(current_intent(&ws, doc).unwrap().terrain_at(5), Some(GRASS));
}

#[test]
fn cardinal_fallback_delegates_to_shared_nara_asset_solver() {
    for mask in 0u8..16 {
        let (n, e, s, w) = (mask & 1 != 0, mask & 2 != 0, mask & 4 != 0, mask & 8 != 0);
        assert_eq!(
            autotile_mask(n, e, s, w),
            cardinal_autotile_mask(n, e, s, w)
        );
    }

    let map = base_map(5, 3, (0, 0));
    let (mut ws, doc, _dir) = open_fixture(map, None);
    let ruleless = TileSetAsset {
        auto_layers: vec![],
        animations: Vec::new(),
        image: TILESET_ID.parse().unwrap(),
        maps: Default::default(),
        layout: TileAtlasLayout::grid(Vec2::splat(8.0), 16, 1),
        sampler: Default::default(),
        tiles: vec![TileDefinition::default(); 16],
        terrains: Vec::new(),
        rules: Vec::new(),
    };
    let brush = TileBrushState {
        active_tile: 0,
        mode: TileBrushMode::Auto,
    };
    let mut stroke = TileStroke::begin_auto(&mut ws, doc, brush, ruleless, false)
        .unwrap()
        .unwrap();
    for cell in [(1, 1), (2, 1), (3, 1), (2, 2)] {
        assert!(stroke.sample(&mut ws, Some(cell)).unwrap());
    }
    assert!(stroke.finish(&mut ws, true).unwrap());

    let mut expected = vec![0u16; 15];
    for index in [6, 7, 8, 12] {
        expected[index] = 1;
    }
    assert!(resolve_cardinal_block_grid(&mut expected, 5, 1, 16));
    assert_eq!(current_cells(&ws, doc), expected);
    assert_eq!(current_intent(&ws, doc), None);
}

#[test]
fn manual_edits_repair_connectors_in_the_same_undo_step() {
    let tileset = shared_candidate_tileset();
    for mode in [
        TileBrushMode::Paint,
        TileBrushMode::Erase,
        TileBrushMode::FloodFill,
    ] {
        let mut map = base_map(3, 1, (-5, 8));
        let before =
            TilemapTerrainIntent::from_terrains(123, &[Some(GRASS), Some(MOSS), Some(MOSS)]);
        map.cells.0 = before.resolve_tilemap(&map, &tileset).unwrap();
        assert_eq!(map.cells.0, [4, 5, 3]);
        let (mut ws, doc, _dir) = open_fixture(map, Some(before.clone()));
        let brush = TileBrushState {
            mode,
            active_tile: 8,
        };
        let mut stroke =
            TileStroke::begin_with_tileset(&mut ws, doc, brush, tileset.clone(), false)
                .unwrap()
                .unwrap();
        assert!(stroke.sample(&mut ws, Some((1, 0))).unwrap());
        assert!(stroke.finish(&mut ws, true).unwrap());
        let mut after = before.clone();
        after.set_terrain(1, None);
        let expected = [3, if mode == TileBrushMode::Erase { 0 } else { 9 }, 3];
        assert_eq!(current_cells(&ws, doc), expected);
        assert_eq!(current_intent(&ws, doc), Some(after.clone()));
        assert!(ws.undo(doc).unwrap());
        assert_eq!(current_cells(&ws, doc), [4, 5, 3]);
        assert_eq!(current_intent(&ws, doc), Some(before));
        assert!(ws.redo(doc).unwrap());
        assert_eq!(current_cells(&ws, doc), expected);
        assert_eq!(current_intent(&ws, doc), Some(after));
    }
}

#[test]
fn cardinal_edit_releases_only_cells_whose_packed_ids_changed() {
    let mut map = base_map(3, 1, (0, 0));
    map.cells.0 = vec![1, 0, 9];
    let before = TilemapTerrainIntent::from_terrains(7, &[Some(GRASS), None, Some(MOSS)]);
    let (mut ws, doc, _dir) = open_fixture(map, Some(before.clone()));
    let brush = TileBrushState {
        mode: TileBrushMode::Auto,
        active_tile: 0,
    };
    let mut stroke = TileStroke::begin(&mut ws, doc, brush, Some(16))
        .unwrap()
        .unwrap();
    assert!(stroke.sample(&mut ws, Some((1, 0))).unwrap());
    assert!(stroke.finish(&mut ws, true).unwrap());
    assert_eq!(current_cells(&ws, doc), [3, 11, 9]);
    assert_eq!(
        current_intent(&ws, doc).unwrap().to_terrain_vec(),
        [None, None, Some(MOSS)]
    );
    assert!(ws.undo(doc).unwrap());
    assert_eq!(current_cells(&ws, doc), [1, 0, 9]);
    assert_eq!(current_intent(&ws, doc), Some(before));
}
