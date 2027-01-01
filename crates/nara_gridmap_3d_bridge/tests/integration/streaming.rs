use nara_core::{AssetId, Vec3};
use nara_gridmap_3d::{GridCellCoord as P, GridChunkCoord as C, prelude::*};
use nara_gridmap_3d_bridge::streaming::GridMapPartitionResidencyBridge;
use nara_scene::{
    PartitionResidencySnapshot, RegionId, SceneActivationKey, SceneInstanceId, WorldPartitionCell,
};

pub(super) fn snapshot(size: f32, visits: &[(i32, u64, bool)]) -> PartitionResidencySnapshot {
    PartitionResidencySnapshot::from_cells(
        size,
        visits.iter().map(|&(x, generation, pinned)| {
            let scene = AssetId::try_from_bytes([x.wrapping_add(100) as u8; 16]).unwrap();
            let coord = [x, 0, 0];
            let cell = WorldPartitionCell {
                coord,
                scene,
                hlod_scene: None,
                bounds: None,
                priority: 0,
            };
            let activation = (generation != 0).then(|| {
                SceneActivationKey::new(
                    RegionId::new(scene, coord),
                    SceneInstanceId::from_raw(generation),
                    generation,
                )
            });
            (cell, activation, pinned)
        }),
    )
    .unwrap()
}

fn pieces(size: Vec3, anchors: &[i32]) -> GridMap3d {
    let id = PaletteId::new(1).unwrap();
    let mut entry = GridPaletteEntry::new(id, "gate", GridBlockShape::Solid);
    entry.footprint = [3, 4, 1];
    let mut map = GridMap3d::new(size, GridTopology::Cube, GridCellPalette::new()).unwrap();
    map.insert_palette_entry(entry).unwrap();
    for &x in anchors {
        GridMap3dPatch::new()
            .place_piece(
                &map,
                P::new(x, 0, 2),
                GridCellValue::new(id),
                OverlapPolicy::Reject,
            )
            .unwrap()
            .apply(&mut map)
            .unwrap();
    }
    map
}

#[test]
fn connected_pieces_pin_transitively_and_restore_independently() {
    let mut map = pieces(Vec3::ONE, &[15, 31, 48]);
    let mut bridge = GridMapPartitionResidencyBridge::default();
    let origin = [0.; 3];
    let chain = [0, 1, 2].map(|x| C::new(x, 0, 0));
    let independent = C::new(3, 0, 0);
    let pinned = snapshot(
        16.,
        &[(3, 0, false), (2, 0, true), (1, 0, false), (0, 0, false)],
    );
    assert_eq!(pinned.pinned_cells().count(), 1);
    let changes = bridge.sync(&mut map, &pinned, origin).unwrap();
    assert_eq!(changes.pinned, [chain[0], chain[1]].into());
    assert_eq!(changes.unloaded, [independent].into());
    assert_eq!(map.cells().count(), 24);
    let released = snapshot(
        16.,
        &[(0, 0, false), (1, 0, false), (2, 0, false), (3, 0, false)],
    );
    let changes = bridge.sync(&mut map, &released, origin).unwrap();
    assert_eq!(changes.unloaded, chain.into());
    assert_eq!(map.cells().count(), 0);
    assert_eq!(
        bridge.sync(&mut map, &released, origin).unwrap(),
        Default::default()
    );
    let changes = bridge.sync(&mut map, &pinned, origin).unwrap();
    assert_eq!(changes.reloaded, chain.into());
    assert_eq!(map.residency(independent), ChunkResidency::Unloaded);
    assert_eq!(map.piece_spans().pins(chain[1]), 2);
    assert_eq!(map.cells().count(), 24);
    bridge
        .sync(&mut map, &PartitionResidencySnapshot::default(), origin)
        .unwrap();
    assert_eq!(map.cells().count(), 36);
}

#[test]
fn signed_scaled_footprints_ignore_shared_faces_and_keep_any_live_overlap() {
    let mut map = pieces(Vec3::new(2., 1., 0.5), &[-16, 0]);
    let mut bridge = GridMapPartitionResidencyBridge::default();
    let origin = [16., 0., 0.];
    let partial = snapshot(16., &[(-1, 0, false), (0, 1, false), (1, 1, false)]);
    assert_eq!(
        bridge.sync(&mut map, &partial, origin).unwrap(),
        Default::default()
    );
    let released = snapshot(16., &[(-1, 0, false), (0, 0, false), (1, 1, false)]);
    assert!(matches!(
        bridge.sync(&mut map, &released, [f64::NAN; 3]),
        Err(GridMap3dError::CoordinateOverflow)
    ));
    assert_eq!(map.cells().count(), 24);
    let changes = bridge.sync(&mut map, &released, origin).unwrap();
    assert_eq!(changes.unloaded, [C::new(-1, 0, 0)].into());
    assert_eq!(map.cells().count(), 12);
    assert_eq!(
        bridge.sync(&mut map, &partial, origin).unwrap().reloaded,
        changes.unloaded
    );
}

#[test]
fn wrong_map_or_reused_destination_cannot_receive_a_detached_payload() {
    let mut map = pieces(Vec3::ONE, &[15]);
    let mut another = map.clone();
    let mut bridge = GridMapPartitionResidencyBridge::default();
    let released = snapshot(32., &[(0, 0, false)]);
    let live = snapshot(32., &[(0, 2, false)]);
    bridge.sync(&mut map, &released, [0.; 3]).unwrap();
    assert!(matches!(
        bridge.sync(&mut another, &live, [0.; 3]),
        Err(GridMap3dError::StalePatch)
    ));
    bridge.sync(&mut map, &live, [0.; 3]).unwrap();
    assert_eq!(map.cells().count(), 12);
    bridge.sync(&mut map, &released, [0.; 3]).unwrap();
    map.load_chunk(C::default()).unwrap();
    assert!(matches!(
        bridge.sync(&mut map, &live, [0.; 3]),
        Err(GridMap3dError::StalePatch)
    ));
    assert_eq!(map.cells().count(), 0);
}

#[test]
fn hex_coverage_uses_absolute_bounds_and_rejects_rollback_epoch_changes() {
    for topology in [GridTopology::HexPointyPrism, GridTopology::HexFlatPrism] {
        let mut map =
            GridMap3d::new(Vec3::ONE, topology, GridCellPalette::for_topology(topology)).unwrap();
        let id = PaletteId::new(1).unwrap();
        map.insert_palette_entry(GridPaletteEntry::new(id, "prism", GridBlockShape::Solid))
            .unwrap();
        let cell = P::new(-17, 0, 0);
        GridMap3dPatch::new()
            .place_piece(&map, cell, GridCellValue::new(id), OverlapPolicy::Reject)
            .unwrap()
            .apply(&mut map)
            .unwrap();
        let origin = [1_000_000_000., 100., -1_000_000_000.];
        let mut center = topology.hex_center(cell, Vec3::ONE).unwrap();
        for i in 0..3 {
            center[i] += origin[i];
        }
        let bounds = nara_scene::WorldPartitionBounds3d::new(
            center.map(|x| x - 0.25),
            center.map(|x| x + 0.25),
        )
        .unwrap();
        let partition = WorldPartitionCell {
            coord: [0; 3],
            bounds: Some(bounds),
            scene: AssetId::try_from_bytes([1; 16]).unwrap(),
            hlod_scene: None,
            priority: 0,
        };
        let released =
            PartitionResidencySnapshot::from_cells(16., [(partition, None, false)]).unwrap();
        let mut bridge = GridMapPartitionResidencyBridge::default();
        assert_eq!(
            bridge.sync(&mut map, &released, origin).unwrap().unloaded,
            [cell.chunk_coord()].into()
        );
        map.advance_rollback_epoch().unwrap();
        assert!(matches!(
            bridge.sync(&mut map, &PartitionResidencySnapshot::default(), origin),
            Err(GridMap3dError::StalePatch)
        ));
    }
}

#[test]
fn materialization_keeps_live_and_suspended_groups_independent() {
    let mut map = pieces(Vec3::ONE, &[15, 48]);
    let expected = map.cells().collect::<Vec<_>>();
    let mut bridge = GridMapPartitionResidencyBridge::default();
    let view = snapshot(32., &[(0, 0, false), (1, 1, false)]);
    bridge.sync(&mut map, &view, [0.; 3]).unwrap();
    let epoch = map.publication_epoch();
    let stamp = map.ledger().stamp(C::default());
    let complete = bridge.materialize_complete_map(&map).unwrap();
    assert_eq!(complete.cells().collect::<Vec<_>>(), expected);
    assert_eq!(complete.piece_spans().pins(C::default()), 1);
    assert!(!complete.has_unloaded_chunks());
    assert_eq!(map.publication_epoch(), epoch);
    assert_eq!(map.ledger().stamp(C::default()), stamp);
    assert_eq!(map.cells().count(), 12);
    assert!(matches!(
        bridge.materialize_complete_map(&map.clone()),
        Err(GridMap3dError::StalePatch)
    ));
    bridge.sync(&mut map, &Default::default(), [0.; 3]).unwrap();
    assert_eq!(map.cells().collect::<Vec<_>>(), expected);
}

#[test]
fn reused_unloaded_generation_rejects_the_entire_mixed_batch() {
    let mut map = pieces(Vec3::ONE, &[0, 16, 32]);
    let mut bridge = GridMapPartitionResidencyBridge::default();
    let release = snapshot(16., &[(0, 0, false), (1, 0, false)]);
    bridge.sync(&mut map, &release, [0.; 3]).unwrap();
    let [a, b, c] = [0, 1, 2].map(|x| C::new(x, 0, 0));
    map.load_chunk(b).unwrap();
    let _new_payload = map.unload_chunk(b).unwrap();
    let stamps = [a, b, c].map(|coord| map.ledger().stamp(coord));
    let mixed = snapshot(16., &[(2, 0, false)]);
    assert!(matches!(
        bridge.sync(&mut map, &mixed, [0.; 3]),
        Err(GridMap3dError::StalePatch)
    ));
    assert!(matches!(
        bridge.materialize_complete_map(&map),
        Err(GridMap3dError::StalePatch)
    ));
    assert_eq!([a, b, c].map(|coord| map.ledger().stamp(coord)), stamps);
    assert_eq!(map.occupied_chunks().collect::<Vec<_>>(), [c]);
}
