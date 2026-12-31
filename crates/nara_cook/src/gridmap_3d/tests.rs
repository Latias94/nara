use super::*;
fn value(n: u16) -> GridCellValue {
    GridCellValue::new(PaletteId::new(n).unwrap())
}
fn map(size: [u8; 3]) -> GridMap3d {
    let mut map = GridMap3d::default();
    for n in 1..=3 {
        let mut entry = GridPaletteEntry::new(value(n).palette_id, "block", GridBlockShape::Solid);
        if n == 3 {
            entry.footprint = size
        }
        map.insert_palette_entry(entry).unwrap();
    }
    map
}
fn edit(m: &mut GridMap3d, x: i32, n: u16) {
    let mut patch = GridMap3dPatch::new();
    let p = P::new(x, 0, 0);
    if n == 0 {
        patch.clear_cell(m, p).unwrap();
    } else {
        patch
            .place_piece(m, p, value(n), OverlapPolicy::ReplaceWholePieces)
            .unwrap();
    }
    patch.apply(m).unwrap();
}
#[test]
fn stamp_binds_colors_and_reverses() {
    let mut map = GridMap3d::default();
    let mut props = Fields::new();
    props.insert("_rough".into(), "0.7".into());
    let a = ([1, 2, -3], 17, 2, [42; 4], Some(&props));
    let b = ([2, 2, -3], 4, 9, [77; 4], None);
    let failed_stamp = stamp_vox(&mut map, [Ok::<_, &str>(a), Err("overflow")]);
    assert!(failed_stamp.is_err());
    assert_eq!(map.palette_revision(), 0);
    let stamp = stamp_vox(&mut map, [Ok::<_, &str>(a), Ok(b)]).unwrap();
    assert_eq!(stamp.bindings[&2].material, props);
    assert_eq!(stamp.bindings[&9].rgba, [77; 4]);
    let receipt = stamp.patch.apply(&mut map).unwrap();
    assert_eq!(receipt.changed_cells, 2);
    assert_eq!(
        map.cell(P::new(1, 2, -3))
            .unwrap()
            .orientation
            .to_vox_rotation(),
        17
    );
    receipt.inverse.apply(&mut map).unwrap();
    assert_eq!(map.cells().count(), 0);
}
#[test]
fn stamp_remaps_slope_without_changing_existing_piece() {
    let mut m = GridMap3d::default();
    let slope = GridPaletteEntry::new(value(1).palette_id, "vox-1", GridBlockShape::Slope);
    m.insert_palette_entry(slope.clone()).unwrap();
    edit(&mut m, 0, 1);
    let sample = ([1, 0, 0], 4, 1, [255; 4], None);
    let stamp = stamp_vox(&mut m, [Ok::<_, &str>(sample)]).unwrap();
    let id = stamp.bindings[&1].palette_id;
    assert_eq!(id, value(2).palette_id);
    assert_eq!(m.palette().get(slope.id), Some(&slope));
    assert_eq!(
        m.palette().get(id),
        Some(&GridPaletteEntry::new(id, "vox-1", GridBlockShape::Solid))
    );
    stamp.patch.apply(&mut m).unwrap();
    assert_eq!(m.cell(P::default()), Some(value(1)));
    assert_eq!(m.cell(P::new(1, 0, 0)).unwrap().palette_id, id);
}
#[test]
fn stamp_reserves_natural_ids_and_reuses_only_matching_unit_solids() {
    for colors in [[1, 2, 3, 4], [4, 3, 2, 1]] {
        let mut m = GridMap3d::default();
        for (n, name, width) in [(1, "stone", 1), (3, "vox-3", 2), (4, "vox-4", 1)] {
            let mut entry = GridPaletteEntry::new(value(n).palette_id, name, GridBlockShape::Solid);
            entry.footprint[0] = width;
            m.insert_palette_entry(entry).unwrap();
        }
        let stamp = stamp_vox(
            &mut m,
            colors.map(|i| Ok::<_, &str>(([i32::from(i), 0, 0], 4, i, [i; 4], None))),
        )
        .unwrap();
        stamp.patch.apply(&mut m).unwrap();
        for (index, id) in [(1, 5), (2, 2), (3, 6), (4, 4)] {
            let id = value(id).palette_id;
            assert_eq!(stamp.bindings[&index].palette_id, id);
            assert_eq!(
                m.cell(P::new(i32::from(index), 0, 0)).unwrap().palette_id,
                id
            );
            assert_eq!(m.palette().get(id).unwrap().name, format!("vox-{index}"));
        }
    }
}
#[test]
fn stamp_rejects_sparse_chunks_before_palette_installation() {
    let mut m = GridMap3d::default();
    let samples = (0..=MAX_COOK_CHUNKS)
        .map(|i| Ok::<_, &str>(([-16 * i as i32, 0, 0], 4, 1, [255; 4], None)));
    assert!(matches!(
        stamp_vox(&mut m, samples),
        Err(GridMap3dCookError::Grid(GridMap3dError::EditBudgetExceeded))
    ));
    assert_eq!(m.palette_revision(), 0);
    assert_eq!(m.occupied_chunks().count(), 0);
}
#[test]
fn extrusion_rejects_sparse_columns_and_cutouts_before_expansion() {
    let m = map([1; 3]);
    for source in [
        r#"{"layers":[{"width":1,"height":1,"data":[1],"extrude_height":4194304}]}"#,
        r#"{"layers":[{"width":1,"height":1,"data":[1],"elevation_y":-1,"extrude_height":65536}]}"#,
        r#"{"layers":[{"type":"objectgroup","objects":[{"x":0,"y":0,"clear":true,"extrude_height":4194304}]}]}"#,
    ] {
        let recipe = Extrusion25dRecipe::from_json(source).unwrap();
        assert!(matches!(
            recipe.patch(&m),
            Err(GridMap3dCookError::Grid(GridMap3dError::EditBudgetExceeded))
        ));
    }
}
#[test]
fn chunk_budget_counts_existing_and_overlapping_ranges_once() {
    let mut m = map([1; 3]);
    edit(&mut m, -1, 1);
    let mut chunks = CookChunks::new(&m).unwrap();
    let end = P::new(0, 65519, 0);
    chunks.cover(P::default(), end).unwrap();
    chunks.cover(P::new(1, 0, 0), P::new(1, end.y, 0)).unwrap();
    assert!(matches!(
        chunks.cover(end, P::new(0, end.y + 1, 0)),
        Err(GridMap3dCookError::Grid(GridMap3dError::EditBudgetExceeded))
    ));
}
#[test]
fn ldtk_and_tmj_apply_cutouts_after_solids() {
    let ldtk = r#"{"levels":[{"worldX":16,"layerInstances":[{"__type":"Entities","__gridSize":16,"entityInstances":[{"__identifier":"Doorway","px":[0,0],"fieldInstances":[{"__identifier":"extrude_height","__value":2}]},{"__grid":[1,0],"palette_id":3}]},{"__type":"IntGrid","__cWid":3,"__cHei":1,"__gridSize":16,"intGridCsv":[1,1,1],"extrude_height":3}]}]}"#;
    let tmj = r#"{"tilewidth":16,"tileheight":16,"layers":[{"type":"objectgroup","objects":[{"x":32,"y":0,"palette_id":3},{"x":16,"y":0,"class":"Doorway","extrude_height":2}]},{"type":"tilelayer","x":1,"width":3,"height":1,"data":[7,7,7],"properties":[{"name":"elevation_y","value":0},{"name":"extrude_height","value":5},{"name":"ceiling_y","value":3}]}]}"#;
    let mut results = vec![];
    for source in [ldtk, tmj] {
        let mut m = map([2, 1, 1]);
        let recipe = Extrusion25dRecipe::from_json(source).unwrap();
        let receipt = recipe.patch(&m).unwrap().apply(&mut m).unwrap();
        assert_eq!(m.cells().count(), 7);
        assert_eq!(m.cell(P::new(1, 1, 0)), None);
        assert_eq!(m.cell(P::new(1, 2, 0)), Some(value(1)));
        assert_eq!(
            m.anchor_at(P::new(3, 0, 0)),
            Some((P::new(2, 0, 0), value(3)))
        );
        results.push(m.cells().collect::<Vec<_>>());
        receipt.inverse.apply(&mut m).unwrap();
        assert_eq!(m.cells().count(), 0);
    }
    assert_eq!(results[0], results[1]);
}
#[test]
fn local_footprint_mismatch_requires_migration_before_merge() {
    let base = map([2, 1, 1]);
    let mut local = map([1; 3]);
    let mut incoming = base.clone();
    edit(&mut local, 15, 3);
    edit(&mut incoming, 15, 3);
    assert!(matches!(
        merge_gridmap_hot_reload_with_policy(
            &base, &local, &incoming, HotReloadConflictPolicy::RejectOnConflict,
        ).unwrap(),
        HotReloadOutcome::RequiresStructuralMigration {
            palette_id,
            old_footprint: [1, 1, 1],
            new_footprint: [2, 1, 1],
        } if palette_id == value(3).palette_id
    ));
}
#[test]
fn reject_partial_match_across_two_cell_piece() {
    let piece = |layer, blocks_los| {
        let mut m = GridMap3d::default();
        let mut v = value(3);
        v.layer = layer;
        let mut entry = GridPaletteEntry::new(v.palette_id, "wall", GridBlockShape::Solid);
        entry.footprint = [2, 1, 1];
        entry.blocks_los = blocks_los;
        m.insert_palette_entry(entry).unwrap();
        let mut patch = GridMap3dPatch::new();
        patch
            .place_piece(&m, P::new(15, 0, 0), v, OverlapPolicy::Reject)
            .unwrap();
        patch.apply(&mut m).unwrap();
        m
    };
    let base = piece(0, true);
    let local = piece(1, true);
    let incoming = piece(1, false);
    // The anchor matches incoming, the packed follower's LOS hint matches base.
    let follower = P::new(16, 0, 0);
    assert_eq!(local.packed(follower), base.packed(follower));
    assert_eq!(local.anchor_at(follower), incoming.anchor_at(follower));
    let HotReloadOutcome::Rejected { conflicts } = merge_gridmap_hot_reload_with_policy(
        &base,
        &local,
        &incoming,
        HotReloadConflictPolicy::RejectOnConflict,
    )
    .unwrap() else {
        panic!("expected a divergent footprint")
    };
    assert_eq!(
        conflicts,
        [HotReloadConflict {
            cell: follower,
            base: base.packed(follower),
            local: local.packed(follower),
            incoming: incoming.packed(follower),
        }]
    );
}
#[test]
fn three_way_protects_local_and_merges_uncontested_edits() {
    let mut base = map([2, 1, 1]);
    edit(&mut base, 0, 1);
    edit(&mut base, 4, 1);
    let mut artist = base.clone();
    edit(&mut artist, 0, 2);
    edit(&mut artist, 4, 0);
    edit(&mut artist, 7, 1);
    for policy in [
        HotReloadConflictPolicy::KeepLocal,
        HotReloadConflictPolicy::PreferIncoming,
        HotReloadConflictPolicy::RejectOnConflict,
    ] {
        let mut live = base.clone();
        edit(&mut live, 0, 0);
        edit(&mut live, 10, 2);
        let result = merge_gridmap_hot_reload_with_policy(&base, &live, &artist, policy).unwrap();
        if policy == HotReloadConflictPolicy::RejectOnConflict {
            assert!(matches!(result,HotReloadOutcome::Rejected{conflicts} if conflicts.len()==1));
            assert!(live.cell(P::new(4, 0, 0)).is_some());
            continue;
        }
        let HotReloadOutcome::Ready { patch, conflicts } = result else {
            panic!()
        };
        assert_eq!(conflicts.len(), 1);
        assert!(conflicts[0].local.is_none());
        patch.apply(&mut live).unwrap();
        assert_eq!(
            live.cell(P::default()),
            (policy == HotReloadConflictPolicy::PreferIncoming).then_some(value(2))
        );
        assert_eq!(live.cell(P::new(4, 0, 0)), None);
        assert_eq!(live.cell(P::new(7, 0, 0)), Some(value(1)));
        assert_eq!(live.cell(P::new(10, 0, 0)), Some(value(2)));
    }
}
#[test]
fn follower_conflict_structural_migration_and_failed_cook_are_atomic() {
    let base = map([3, 4, 1]);
    let mut live = base.clone();
    let mut artist = base.clone();
    edit(&mut live, 16, 2);
    edit(&mut artist, 15, 3);
    let before = live
        .publication_token(P::new(16, 0, 0).chunk_coord())
        .unwrap();
    let HotReloadOutcome::Ready { patch, conflicts } =
        merge_gridmap_hot_reload(&base, &live, &artist).unwrap()
    else {
        panic!()
    };
    assert_eq!(conflicts.len(), 1);
    assert_eq!(patch.apply(&mut live).unwrap().changed_cells, 0);
    assert!(matches!(
        merge_gridmap_hot_reload(&base, &live, &map([1; 3])).unwrap(),
        HotReloadOutcome::RequiresStructuralMigration {
            old_footprint: [3, 4, 1],
            new_footprint: [1, 1, 1],
            ..
        }
    ));
    let bad = Extrusion25dRecipe::from_json(
        r#"{"layers":[{"width":1,"height":1,"data":[1],"extrude_height":2147483647}]}"#,
    )
    .unwrap();
    assert!(bad.patch(&live).is_err());
    assert!(live.is_token_current(&before));
    let HotReloadOutcome::Ready { patch, .. } = merge_gridmap_hot_reload_with_policy(
        &base,
        &live,
        &artist,
        HotReloadConflictPolicy::PreferIncoming,
    )
    .unwrap() else {
        panic!()
    };
    patch.apply(&mut live).unwrap();
    assert_eq!(live.cells().count(), 12);
    assert_eq!(live.cell(P::new(16, 3, 0)), Some(value(3)));
}

#[test]
fn extrusion_checks_bytes_before_decoding_ignored_fields() {
    let mut input = String::from(r#"{"layers":[],"unused":""#);
    input.push_str(&"x".repeat(crate::import_2d::MAX_SOURCE_BYTES - input.len() - 2));
    input.push_str("\"}");
    assert_eq!(
        Extrusion25dRecipe::from_json(&input).unwrap(),
        Extrusion25dRecipe::default()
    );
    input.push(' ');
    assert!(matches!(
        Extrusion25dRecipe::from_json(&input),
        Err(GridMap3dCookError::InvalidRecipe("source byte limit"))
    ));
}

#[test]
fn stamp_bounds_material_copies_across_distinct_colors() {
    let mut map = GridMap3d::default();
    let props = Fields::from([("_custom".into(), "x".repeat(MAX_VOX_MATERIAL_BYTES / 8))]);
    let samples = (1..=8).map(|index| Ok::<_, &str>(([0; 3], 4, index, [255; 4], Some(&props))));
    assert!(matches!(
        stamp_vox(&mut map, samples),
        Err(GridMap3dCookError::Vox(_))
    ));
    assert_eq!(map.palette_revision(), 0);
}

#[test]
fn repeated_vox_coordinates_still_count_towards_the_input_limit() {
    let mut map = GridMap3d::default();
    let sample = Ok::<_, &str>(([0; 3], 4, 1, [255; 4], None));
    let samples = std::iter::repeat_n(sample, MAX_EDITS + 1);
    assert!(matches!(
        stamp_vox(&mut map, samples),
        Err(GridMap3dCookError::Grid(GridMap3dError::EditBudgetExceeded))
    ));
    assert_eq!(map.palette_revision(), 0);
}
