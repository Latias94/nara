use super::*;
use crate::{DocumentWorkspace, EditorDocument, EditorRegistry};
use nara_scene::authoring::{SceneDocument, SceneEntity, builtin_component_schemas};
fn apply_autotile_cell(
    map: &mut TilemapSource,
    target: usize,
    base: u16,
    limit: u16,
    erase: bool,
) -> bool {
    nara_asset::tilemap::resolve_cardinal_block_cell(
        &mut map.cells.0,
        map.width as usize,
        target,
        base,
        limit,
        erase,
    )
}

fn map() -> TilemapSource {
    TilemapSource {
        projection: Default::default(),
        tileset: nara_asset::AssetProductRef::primary(
            "ac46193e-2e80-4a44-934a-000000000011".parse().unwrap(),
        ),
        tile_size: Vec2::new(4., 8.),
        width: 5,
        height: 3,
        origin_x: -2,
        origin_y: 1,
        layer: -2,
        cells: nara_reflect::PackedU16(vec![0; 15]),
    }
}
fn fixture(tilemap: bool) -> (DocumentWorkspace, DocumentId, tempfile::TempDir) {
    fixture_with_map(tilemap.then(map))
}

fn fixture_with_map(
    tilemap: Option<TilemapSource>,
) -> (DocumentWorkspace, DocumentId, tempfile::TempDir) {
    let mut scene = SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea745".parse().unwrap());
    let mut row = SceneEntity::new(
        "fc46193e-2e80-4a44-934a-000000000001".parse().unwrap(),
        "Deck",
    );
    if let Some(source) = tilemap {
        row.set(&source).unwrap();
    }
    let id = row.id;
    scene.entities.push(row);
    let registry =
        EditorRegistry::new(builtin_component_schemas().unwrap(), Default::default()).unwrap();
    let mut ws = DocumentWorkspace::new();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("deck.scene.ron");
    scene.write(&path).unwrap();
    let doc = ws
        .open_scene(EditorSession::new(
            EditorDocument::open(&path).unwrap(),
            registry,
        ))
        .unwrap();
    ws.selection_mut(doc).unwrap().replace([id]);
    (ws, doc, dir)
}
#[test]
fn fill_respects_edges_diagonals_and_existing_values() {
    let mut grid = map();
    grid.cells.0 = vec![1, 1, 0, 1, 1, 1, 0, 1, 1, 1, 0, 1, 1, 1, 1];
    assert_eq!(flood_fill_tilemap(&mut grid, 0, 0), [0, 5, 1]);
    assert_eq!(grid.cells.0, [0, 0, 0, 1, 1, 0, 0, 1, 1, 1, 0, 1, 1, 1, 1]);
    assert!(flood_fill_tilemap(&mut grid, 0, 0).is_empty());
}

#[test]
fn fill_and_secondary_fill_are_single_seed_single_history_edits() {
    let (mut ws, id, _dir) = fixture(true);
    let brush = TileBrushState {
        active_tile: 3,
        mode: TileBrushMode::FloodFill,
    };
    let cells =
        |ws: &DocumentWorkspace| selected_tilemap(ws.session(id).unwrap()).unwrap().1.cells.0;
    for (erase, old, new) in [(false, 0, 4), (true, 4, 0)] {
        let mut stroke = TileStroke::begin_with_erase(&mut ws, id, brush, Some(4), erase)
            .unwrap()
            .unwrap();
        assert!(!stroke.sample(&mut ws, Some((5, 0))).unwrap());
        assert!(stroke.sample(&mut ws, Some((4, 2))).unwrap());
        assert!(!stroke.sample(&mut ws, Some((0, 0))).unwrap());
        assert!(stroke.finish(&mut ws, true).unwrap());
        assert_eq!(cells(&ws), vec![new; 15]);
        assert!(ws.undo(id).unwrap());
        assert_eq!(cells(&ws), vec![old; 15]);
        assert!(ws.redo(id).unwrap());
        assert_eq!(cells(&ws), vec![new; 15]);
    }
    let mut same = TileStroke::begin_with_erase(&mut ws, id, brush, None, true)
        .unwrap()
        .unwrap();
    assert!(!same.sample(&mut ws, Some((0, 0))).unwrap());
    assert!(!same.finish(&mut ws, true).unwrap());
    assert_eq!(ws.undo_status(id).depth, 2);
}

fn terrain_tileset() -> TileSetAsset {
    use nara_asset::tilemap::{
        TileAtlasLayout, TileAutotileRule, TileDefinition, TileNeighborMatch, TileRuleCandidate,
        TileRuleNeighbors, TileTerrain,
    };
    let mut tileset = TileSetAsset {
        auto_layers: vec![],
        animations: Vec::new(),
        image: map().tileset.source_id(),
        maps: Default::default(),
        layout: TileAtlasLayout::grid(Vec2::splat(8.), 5, 1),
        sampler: Default::default(),
        tiles: vec![TileDefinition::default(); 5],
        terrains: vec![
            TileTerrain {
                group_mask: Default::default(),
                collision: Default::default(),
                name: "Rock".into(),
                default_tile: TileIndex(0),
            },
            TileTerrain {
                group_mask: Default::default(),
                collision: Default::default(),
                name: "Sand".into(),
                default_tile: TileIndex(3),
            },
        ],
        rules: Vec::new(),
    };
    for diagonal in [1, 3, 5, 7] {
        let mut mask = [TileNeighborMatch::Any; 8];
        mask[diagonal] = TileNeighborMatch::DifferentTerrain;
        tileset.rules.push(TileAutotileRule {
            layer: 0,
            chance: 10_000,
            symmetry: Default::default(),
            extra_neighbors: vec![],
            dual_corners: None,
            terrain: TileTerrainId(0),
            priority: 1,
            neighbors: TileRuleNeighbors::new(mask),
            candidates: vec![
                TileRuleCandidate {
                    transform: Default::default(),
                    tile: TileIndex(1),
                    weight: 1,
                },
                TileRuleCandidate {
                    transform: Default::default(),
                    tile: TileIndex(2),
                    weight: 2,
                },
            ],
        });
    }
    tileset
}

#[test]
fn rule_strokes_match_full_grid_in_preview_history_and_reopened_scene() {
    let tileset = terrain_tileset();
    let mut source = map();
    source.height = 5;
    let resolve = |cells: &[Option<TileTerrainId>]| {
        tileset
            .resolve_terrain_grid(cells, 5, 5, (source.origin_x, source.origin_y), 0)
            .unwrap()
            .into_iter()
            .map(|tile| tile.map_or(0, |id| id.tile.0 as u16 + 1))
            .collect::<Vec<_>>()
    };
    let rock = Some(TileTerrainId(0));
    let mut terrain = vec![rock; 25];
    terrain[12] = None;
    source.cells.0 = resolve(&terrain);
    let (mut ws, id, _dir) = fixture_with_map(Some(source.clone()));
    let preview =
        |ws: &DocumentWorkspace| selected_tilemap(ws.session(id).unwrap()).unwrap().1.cells.0;
    for (active_tile, erase, points, indices) in [
        (2, false, vec![(2, 2)], vec![12]),
        (0, true, vec![(2, 2)], vec![12]),
        (0, true, vec![(0, 0), (4, 0)], vec![0, 1, 2, 3, 4]),
        (0, false, vec![(4, 0), (0, 0)], vec![0, 1, 2, 3, 4]),
        (3, false, vec![(4, 4)], vec![24]),
        (1, false, vec![(4, 4)], vec![24]),
    ] {
        let before = resolve(&terrain);
        let depth = ws.undo_status(id).depth;
        let brush = TileBrushState {
            active_tile,
            mode: TileBrushMode::Auto,
        };
        let mut stroke = TileStroke::begin_auto(&mut ws, id, brush, tileset.clone(), erase)
            .unwrap()
            .unwrap();
        assert!(!stroke.sample(&mut ws, Some((5, 5))).unwrap());
        for point in points {
            assert!(stroke.sample(&mut ws, Some(point)).unwrap());
        }
        for index in indices {
            terrain[index] = if erase {
                None
            } else if active_tile == 3 {
                Some(TileTerrainId(1))
            } else {
                rock
            };
        }
        let expected = resolve(&terrain);
        if active_tile == 2 {
            for index in [6, 8, 16, 18] {
                assert_ne!(before[index], expected[index]);
            }
        }
        assert_eq!(preview(&ws), expected);
        assert!(stroke.finish(&mut ws, true).unwrap());
        assert_eq!(ws.undo_status(id).depth, depth + 1);
        assert!(ws.undo(id).unwrap());
        assert_eq!(preview(&ws), before);
        assert!(ws.redo(id).unwrap());
        assert_eq!(preview(&ws), expected);
        ws.save(id).unwrap();
        let path = ws.session(id).unwrap().document().path().unwrap();
        let reopened = EditorDocument::open(path).unwrap();
        let saved = reopened.scene().entities[0]
            .typed::<TilemapSource>()
            .unwrap()
            .unwrap();
        assert_eq!(saved.cells.0, expected);
        let saved_intent = reopened.scene().entities[0]
            .typed::<TilemapTerrainIntent>()
            .unwrap()
            .unwrap();
        assert_eq!(
            saved_intent,
            TilemapTerrainIntent::from_terrains(0, &terrain)
        );
    }
}

#[test]
fn rule_brush_preserves_manual_tiles_and_only_writes_the_ring() {
    let mut source = map();
    source.height = 5;
    source.cells.0 = vec![1; 25];
    source.cells.0[6] = 5;
    let original = source.clone();
    let brush = TerrainBrush::new(terrain_tileset(), 0, true).unwrap();
    let mut intent = brush.bootstrap_intent(&source);
    assert!(
        brush
            .apply(&mut source, &mut intent, (2, 2), (2, 2))
            .unwrap()
    );
    assert_eq!(source.cells.0[6], 5);
    assert_eq!(intent.terrain_at(6), None);
    assert_eq!(intent.terrain_at(12), None);
    for i in 0..25 {
        if !(1..=3).contains(&(i % 5)) || !(1..=3).contains(&(i / 5)) {
            assert_eq!(source.cells.0[i], original.cells.0[i]);
        }
    }
}

#[test]
fn cardinal_runs_junctions_and_small_tilesets() {
    let mut grid = map();
    for (i, mask) in [(7, 0), (6, 8), (8, 10), (12, 11), (2, 15)] {
        assert!(apply_autotile_cell(&mut grid, i, 17, 32, false));
        assert_eq!(grid.cells.0[7], 17 + mask);
    }
    assert_eq!([grid.cells.0[2], grid.cells.0[12]], [18, 21]);
    for i in [6, 8] {
        assert!(apply_autotile_cell(&mut grid, i, 17, 32, true));
    }
    assert_eq!(grid.cells.0[7], 17 + 5);
    assert!(apply_autotile_cell(&mut grid, 7, 17, 32, true));
    assert_eq!(
        [grid.cells.0[2], grid.cells.0[7], grid.cells.0[12]],
        [17, 0, 17]
    );
    for i in [6, 7, 8] {
        apply_autotile_cell(&mut grid, i, 1, 2, false);
    }
    assert_eq!(&grid.cells.0[6..9], &[2, 2, 2]);
    assert_eq!(grid.cells.0[12], 17);
}

#[test]
fn autotile_drag_and_erase_restore_every_neighbor_together() {
    let (mut ws, id, _dir) = fixture(true);
    let brush = TileBrushState {
        mode: TileBrushMode::Auto,
        ..Default::default()
    };
    let cells =
        |ws: &DocumentWorkspace| selected_tilemap(ws.session(id).unwrap()).unwrap().1.cells.0;
    for (erase, expected) in [(false, [3, 11, 11, 11, 9]), (true, [3, 9, 0, 3, 9])] {
        let before = cells(&ws);
        let mut stroke = TileStroke::begin_with_erase(&mut ws, id, brush, Some(16), erase)
            .unwrap()
            .unwrap();
        let xs = if erase { [2, 2, 2] } else { [0, 1, 4] };
        for x in xs {
            stroke.sample(&mut ws, Some((x, 1))).unwrap();
        }
        assert!(stroke.finish(&mut ws, true).unwrap());
        let after = cells(&ws);
        assert_eq!(&after[5..10], &expected);
        assert!(ws.undo(id).unwrap());
        assert_eq!(cells(&ws), before);
        assert!(ws.redo(id).unwrap());
        assert_eq!(cells(&ws), after);
    }
}

#[test]
fn rotated_scaled_negative_origin_and_half_open_edges() {
    let a = Affine2::from_cols(Vec2::new(0., -2.), Vec2::new(-3., 0.), Vec2::new(50., 12.));
    let grid = TileGrid::new(&map(), a).unwrap();
    let cell = |x, y| grid.cell(WorldPoint(a.transform_point2(Vec2::new(x, y))));
    assert_eq!(cell(-8., 8.), Some((0, 0)));
    assert_eq!(cell(11., 31.), Some((4, 2)));
    assert_eq!(cell(12., 8.), None);
    assert_eq!(cell(-8., 32.), None);
    assert_eq!(cell(-8.1, 8.), None);
    assert_eq!(cell(f32::NAN, 0.), None);
    assert_eq!(
        grid.quad((0, 0)).unwrap()[2],
        a.transform_point2(Vec2::new(-4., 16.))
    );
    assert!(TileGrid::new(&map(), Affine2::from_scale(Vec2::X)).is_none());
}
#[test]
fn fast_drags_coalesce_and_retrace_without_losing_originals() {
    let (mut ws, id, _dir) = fixture(true);
    let cells =
        |ws: &DocumentWorkspace| selected_tilemap(ws.session(id).unwrap()).unwrap().1.cells.0;
    let mut paint = TileStroke::begin(
        &mut ws,
        id,
        TileBrushState {
            active_tile: 999,
            mode: TileBrushMode::Paint,
        },
        Some(2),
    )
    .unwrap()
    .unwrap();
    for p in [(0, 0), (4, 2), (4, 0), (4, 2)] {
        paint.sample(&mut ws, Some(p)).unwrap();
    }

    let painted = cells(&ws);
    assert_eq!(painted, vec![2, 0, 0, 0, 2, 0, 2, 2, 0, 2, 0, 0, 0, 2, 2]);
    assert!(paint.finish(&mut ws, true).unwrap());
    assert!(ws.session(id).unwrap().is_dirty());
    assert_eq!(ws.session(id).unwrap().history_window(5).0, ["Paint Tiles"]);
    assert!(ws.undo(id).unwrap());
    assert_eq!(cells(&ws), vec![0; 15]);
    assert!(!ws.undo(id).unwrap());
    assert!(ws.redo(id).unwrap());
    assert_eq!(cells(&ws), painted);
    let mut same = TileStroke::begin(
        &mut ws,
        id,
        TileBrushState {
            active_tile: 1,
            mode: TileBrushMode::Paint,
        },
        Some(2),
    )
    .unwrap()
    .unwrap();
    assert!(!same.sample(&mut ws, Some((0, 0))).unwrap());
    assert!(!same.finish(&mut ws, true).unwrap());
    let erase = TileBrushState {
        mode: TileBrushMode::Erase,
        ..Default::default()
    };
    for commit in [false, true] {
        let mut stroke = TileStroke::begin(&mut ws, id, erase, None)
            .unwrap()
            .unwrap();
        for p in [(4, 2), (4, 0)] {
            stroke.sample(&mut ws, Some(p)).unwrap();
        }
        assert_eq!(cells(&ws)[9], 0);
        assert_eq!(stroke.finish(&mut ws, commit).unwrap(), commit);
        if commit {
            assert!(ws.undo(id).unwrap());
        }
        assert_eq!(cells(&ws), painted);
    }
}
#[test]
fn no_op_and_non_map_selection_leave_history_clean() {
    for valid in [false, true] {
        let (mut ws, id, _dir) = fixture(valid);
        let stroke = TileStroke::begin(
            &mut ws,
            id,
            TileBrushState {
                mode: TileBrushMode::Erase,
                ..Default::default()
            },
            None,
        )
        .unwrap();
        assert_eq!(stroke.is_some(), valid);
        if let Some(mut stroke) = stroke {
            assert!(!stroke.sample(&mut ws, Some((0, 0))).unwrap());
            assert!(!stroke.finish(&mut ws, true).unwrap());
        }
        assert!(!ws.session(id).unwrap().is_dirty());
        assert!(!ws.undo(id).unwrap());
    }
}

#[test]
fn redo_after_disk_reload_preserves_untouched_cells_and_undo_restores_disk_values() {
    let (mut ws, id, _dir) = fixture(true);
    let mut stroke = TileStroke::begin(&mut ws, id, TileBrushState::default(), Some(3))
        .unwrap()
        .unwrap();
    stroke.sample(&mut ws, Some((0, 0))).unwrap();
    stroke.finish(&mut ws, true).unwrap();
    ws.undo(id).unwrap();
    let document = ws.session(id).unwrap().document();
    let mut disk = document.scene().clone();
    let mut source = map();
    source.cells.0[..2].copy_from_slice(&[2, 3]);
    disk.entities[0].set(&source).unwrap();
    disk.write(document.path().unwrap()).unwrap();
    assert!(ws.reload_document(id).unwrap());
    assert!(ws.redo(id).unwrap());
    let cells =
        |ws: &DocumentWorkspace| selected_tilemap(ws.session(id).unwrap()).unwrap().1.cells.0;
    assert_eq!(&cells(&ws)[..2], &[1, 3]);
    assert!(ws.undo(id).unwrap());
    assert_eq!(&cells(&ws)[..2], &[2, 3]);
}

#[test]
fn tool_preview_cancel_and_commit_share_one_gesture() {
    let (mut ws, id, _dir) = fixture(true);
    for commit in [false, true] {
        let mut stroke = TileStroke::begin(&mut ws, id, TileBrushState::default(), None)
            .unwrap()
            .unwrap();
        assert!(!stroke.preview());
        let cell = Some((1, 1));
        for expected in [
            ToolActionOutcome::PreviewChanged,
            ToolActionOutcome::Unchanged,
        ] {
            assert_eq!(
                stroke.update_preview((&mut ws).into(), cell).unwrap(),
                expected
            );
        }
        let result = EditorTool::finish(stroke, (&mut ws).into(), commit).unwrap();
        assert_eq!(
            result,
            if commit {
                ToolActionOutcome::Committed
            } else {
                ToolActionOutcome::Cancelled
            }
        );
        let session = ws.session(id).unwrap();
        assert!(!session.gesture_active());
        assert_eq!(
            selected_tilemap(session).unwrap().1.cells.0[6],
            u16::from(commit)
        );
        assert_eq!(ws.undo_status(id).depth, usize::from(commit));
    }
}
