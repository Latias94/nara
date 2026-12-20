use modular_kit::*;
use nara_world_3d::{modular_kit, terrain_brush};
use terrain_brush::{TerrainBrushKind::*, *};
#[path = "level_tools/fixtures.rs"]
mod fixtures;
use fixtures::*;

#[test]
fn swapped_corridor_preserves_neighbors_and_validates_both_faces() {
    let mut l = layout();
    let root = l.place(instance(1)).unwrap();
    let middle = connected(&l, root, 2);
    let id = l.place(middle.clone()).unwrap();
    let end = l.place(connected(&l, id, 3)).unwrap();
    let link = KitAttachment {
        parent: root,
        parent_socket: "in".into(),
        local_socket: "out".into(),
    };
    let sibling = l
        .place(PlacedKitInstance {
            transform: l.snapped_transform("hall", &link).unwrap(),
            attachment: Some(link),
            ..instance(5)
        })
        .unwrap();
    let initial = l.clone();
    let t = l.instances()[&root].transform;
    assert!(
        (middle.transform.translation - t.translation)
            .abs_diff_eq(t.rotation * nara_core::Vec3::Z * 2.0, 1e-5)
    );
    l.validate_kit_clearances(0.5, 2.0).unwrap();
    assert!(l.validate_kit_clearances(0.5, 2.1).is_err());
    assert_eq!(l.swap_piece(id, "narrow").unwrap(), "hall");
    assert_eq!(l.instances()[&id].overrides, middle.overrides);
    assert_eq!(l.instances()[&id].id, id);
    for other in [root, end, sibling] {
        assert_eq!(l.instances()[&other], initial.instances()[&other]);
    }
    assert_eq!(
        l.validate_kit_clearances(0.5, 1.8),
        Err(KitError::Clearance {
            id,
            socket: "in".into()
        })
    );
    l.swap_piece(id, "wide").unwrap();
    l.validate_kit_clearances(0.5, 1.8).unwrap();
    l.swap_piece(root, "narrow").unwrap();
    assert_eq!(
        l.validate_kit_clearances(0.5, 1.8),
        Err(KitError::Clearance {
            id: root,
            socket: "out".into()
        })
    );
    let before = l.clone();
    assert!(l.swap_piece(id, "missing").is_err());
    assert!(l.remove(root).is_err());
    assert!(l.place(connected(&l, root, 4)).is_err());
    assert_eq!(l, before);
}

#[test]
fn seam_paint_delete_and_reopen_preserve_exact_deltas() {
    let mut grid = EditableTerrainGrid::new([6, 4], 8, 1.5, 42).unwrap();
    let initial = grid.clone();
    let raise = grid.apply_stroke(stroke(Raise)).unwrap();
    assert_eq!(raise.sample_deltas().len(), 9);
    assert_eq!(
        raise.dirty,
        TerrainDirtyPropagation {
            affected_tiles: [[0, 0], [1, 0]].into(),
            physics_rect: Some(TerrainDirtyRect {
                min: [7, 3],
                max: [9, 5]
            }),
            normal_rect: Some(TerrainDirtyRect {
                min: [6, 2],
                max: [10, 6]
            }),
            nav_rect: Some(TerrainDirtyRect {
                min: [5, 1],
                max: [11, 7]
            }),
        }
    );
    let paint = grid.apply_stroke(stroke(WeightLayer(2))).unwrap();
    assert_eq!(paint.dirty, raise.dirty);
    for delta in paint.sample_deltas() {
        assert_eq!(
            delta.after.weights.map(u16::from).into_iter().sum::<u16>(),
            255
        );
    }
    for z in 0..=8 {
        assert_eq!(
            grid.tile_sample([0, 0], [8, z]),
            grid.tile_sample([1, 0], [0, z])
        );
    }
    assert_eq!(
        grid.tile_sample([0, 0], [8, 4]).unwrap(),
        TerrainSample {
            height: 1.0,
            weights: [0, 0, 255, 0]
        }
    );
    let erase = grid.apply_stroke(stroke(EraseFoliage)).unwrap();
    assert_eq!(erase.dirty.affected_tiles, [[0, 0], [1, 0]].into());
    let deleted = initial
        .foliage()
        .filter(|tree| (tree.position[0] - 8.0).hypot(tree.position[1] - 4.0) < 2.0)
        .map(|tree| tree.id)
        .collect::<std::collections::BTreeSet<_>>();
    assert!(!deleted.is_empty());
    assert_eq!(&deleted, grid.deleted_foliage_ids());
    assert_eq!(erase.foliage_deltas().len(), deleted.len());
    assert!(grid.apply_stroke(stroke(EraseFoliage)).unwrap().is_empty());
    let bytes = grid.to_bytes();
    for patch in [&erase, &paint, &raise] {
        grid.undo_patch(patch).unwrap();
    }
    assert_eq!(grid, initial);
    for patch in [&raise, &paint, &erase] {
        grid.redo_patch(patch).unwrap();
    }
    assert_eq!(bytes, grid.to_bytes());
    let mut reopened = EditableTerrainGrid::from_bytes(&bytes).unwrap();
    assert_eq!(reopened, grid);
    assert!(reopened.foliage().eq(grid.foliage()));
    reopened.reseed(7);
    assert!(reopened.foliage().all(|tree| !deleted.contains(&tree.id)));
    reopened.undo_patch(&erase).unwrap();
    assert!(
        reopened
            .foliage()
            .map(|t| t.id)
            .eq(initial.foliage().map(|t| t.id))
    );
    assert!(EditableTerrainGrid::from_bytes(&bytes[..bytes.len() - 1]).is_err());
}

#[test]
fn a_late_overflow_aborts_the_entire_stroke_and_borders_clip_to_the_grid() {
    let mut grid = EditableTerrainGrid::new([4, 3], 8, 0.0, 13).unwrap();
    let peak = TerrainBrushStroke {
        center: [1.0, 1.0],
        radius: 0.5,
        strength: f32::MAX,
        ..stroke(Raise)
    };
    let patch = grid.apply_stroke(peak).unwrap();
    assert_eq!(
        patch.dirty.normal_rect,
        Some(TerrainDirtyRect {
            min: [0, 0],
            max: [2, 2]
        })
    );
    let before = grid.clone();
    assert_eq!(
        grid.apply_stroke(TerrainBrushStroke {
            radius: 2.0,
            ..peak
        }),
        Err(TerrainBrushError::InvalidStroke)
    );
    assert_eq!(grid, before);
    let edge = grid
        .apply_stroke(TerrainBrushStroke {
            center: [32.0, 24.0],
            ..peak
        })
        .unwrap();
    assert_eq!(edge.dirty.affected_tiles, [[3, 2]].into());
    assert_eq!(
        edge.dirty.normal_rect,
        Some(TerrainDirtyRect {
            min: [31, 23],
            max: [32, 24]
        })
    );
}

#[test]
fn halo_tiles_are_local_and_conflicts_are_atomic() {
    let mut grid = EditableTerrainGrid::new([7, 7], 8, 1.5, 5).unwrap();
    let tiny = TerrainBrushStroke {
        center: [6.0, 4.0],
        radius: 0.2,
        ..stroke(Raise)
    };
    let halo = grid.apply_stroke(tiny).unwrap();
    assert_eq!(halo.dirty.affected_tiles, [[0, 0], [1, 0]].into());
    let disk = grid
        .apply_stroke(TerrainBrushStroke {
            center: [20.0, 20.0],
            radius: 10.1,
            ..stroke(Raise)
        })
        .unwrap();
    assert!(!disk.dirty.affected_tiles.contains(&[0, 0]));
    assert!(disk.dirty.affected_tiles.contains(&[0, 2]));
    let first = grid.apply_stroke(stroke(Flatten)).unwrap();
    assert_eq!(grid.tile_sample([0, 0], [8, 4]).unwrap().height, 3.0);
    grid.apply_stroke(stroke(Smooth)).unwrap();
    let smoothed = grid.tile_sample([0, 0], [8, 4]).unwrap().height;
    assert!(smoothed > 0.0 && smoothed < 3.0);
    grid.apply_stroke(stroke(Lower)).unwrap();
    let before = grid.clone();
    assert_eq!(grid.undo_patch(&first), Err(TerrainBrushError::Conflict));
    assert!(grid.apply_stroke(stroke(WeightLayer(4))).is_err());
    assert_eq!(grid, before);
    grid.apply_stroke(stroke(EraseFoliage)).unwrap();
    grid.apply_stroke(stroke(RestoreFoliage)).unwrap();
    assert_eq!(grid, before);
}
