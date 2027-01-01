use modular_kit::*;
use nara_world_3d::{modular_kit, terrain_brush};
use terrain_brush::{TerrainBrushKind::*, *};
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

mod spline_corridors {
    use super::*;
    use nara_core::{Affine3A, Quat, Vec2, Vec3, spline::Spline3d};
    use nara_world_3d::{
        Heightfield3dAsset, TerrainSplineCorridor, bake_spline_corridor_into_heightfield,
    };

    fn line(a: Vec3, b: Vec3) -> Spline3d {
        Spline3d::try_catmull_rom([a, b], Default::default(), false).unwrap()
    }

    #[test]
    fn one_patch_paints_sculpts_and_clears_across_seams() {
        let mut grid = EditableTerrainGrid::new([3, 3], 8, 1.5, 42).unwrap();
        let initial = grid.clone();
        let road = line(Vec3::new(4., 3., 8.), Vec3::new(12., 11., 8.));
        let config = TerrainSplineCorridor {
            half_width: 1.,
            shoulder_width: 2.,
            elevation_offset: 1.,
            road_layer: Some(2),
            clear_foliage: true,
            sample_spacing: 0.3,
            ..Default::default()
        };
        let patch = grid.apply_spline_corridor(&road, config).unwrap();
        assert!(
            patch
                .sample_deltas()
                .windows(2)
                .all(|pair| pair[0].index < pair[1].index)
        );
        assert_eq!(
            grid.tile_sample([0, 0], [8, 8]),
            grid.tile_sample([1, 1], [0, 0])
        );
        for (z, y, weight) in [(8, 8., 255), (7, 8., 255), (6, 4., 128), (5, 0., 0)] {
            let sample = grid.tile_sample([0, 0], [8, z]).unwrap();
            assert!((sample.height - y).abs() < 1e-5);
            assert_eq!(sample.weights, [255 - weight, 0, weight, 0]);
        }
        let expected = initial
            .foliage()
            .filter(|tree| {
                let [x, z] = tree.position;
                (x - x.clamp(4., 12.)).hypot(z - 8.) < 3.
            })
            .map(|tree| tree.id)
            .collect::<std::collections::BTreeSet<_>>();
        assert!(!expected.is_empty());
        assert_eq!(&expected, grid.deleted_foliage_ids());
        assert_eq!(expected.len(), patch.foliage_deltas().len());
        assert_eq!(
            patch.dirty.normal_rect,
            Some(TerrainDirtyRect {
                min: [1, 5],
                max: [15, 11]
            })
        );
        assert_eq!(
            patch.dirty.physics_rect,
            Some(TerrainDirtyRect {
                min: [1, 5],
                max: [14, 10]
            })
        );
        assert_eq!(
            patch.dirty.nav_rect,
            Some(TerrainDirtyRect {
                min: [0, 3],
                max: [16, 12]
            })
        );
        assert_eq!(
            patch.dirty.affected_tiles,
            [[0, 0], [1, 0], [2, 0], [0, 1], [1, 1], [2, 1]].into()
        );
        let after = grid.to_bytes();
        grid.undo_patch(&patch).unwrap();
        assert_eq!(grid.to_bytes(), initial.to_bytes());
        grid.redo_patch(&patch).unwrap();
        assert_eq!(grid.to_bytes(), after);
        grid.reseed(99);
        grid.apply_stroke(TerrainBrushStroke {
            center: [8., 8.],
            radius: 0.5,
            ..stroke(Raise)
        })
        .unwrap();
        let changed = grid.clone();
        assert_eq!(grid.undo_patch(&patch), Err(TerrainBrushError::Conflict));
        assert_eq!(grid, changed);
    }

    #[test]
    fn negative_corridors_skip_both_border_strips_and_can_reenter_the_grid() {
        let mut grid = EditableTerrainGrid::new([1, 1], 8, 0., 42).unwrap();
        let initial = grid.clone();
        let config = TerrainSplineCorridor {
            clear_foliage: true,
            road_layer: Some(1),
            ..Default::default()
        };
        for (along, across) in [(Vec3::X, Vec3::Z), (Vec3::Z, Vec3::X)] {
            // Even the shoulder ends just below zero.
            let start = Vec3::Y * 5. - across * 3.01;
            let road = line(start, start + along * 8.);
            assert!(
                grid.apply_spline_corridor(&road, config)
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(grid, initial);
        }
        let entering = line(Vec3::new(-12., 5., 4.), Vec3::new(4., 5., 4.));
        grid.apply_spline_corridor(&entering, config).unwrap();
        assert_eq!(grid.tile_sample([0, 0], [0, 4]).unwrap().height, 5.);
    }

    #[test]
    fn curved_and_closed_paths_blend_each_sample_once_and_clip_the_halo() {
        let mut grid = EditableTerrainGrid::new([4, 4], 8, 0., 7).unwrap();
        let road = Spline3d::try_catmull_rom(
            [
                Vec3::new(0., 4., 0.),
                Vec3::new(24., 4., 0.),
                Vec3::new(24., 4., 24.),
                Vec3::new(0., 4., 24.),
            ],
            Default::default(),
            true,
        )
        .unwrap();
        let config = TerrainSplineCorridor {
            flatten_strength: 0.5,
            road_layer: Some(1),
            road_weight: 0.25,
            sample_spacing: 0.25,
            ..Default::default()
        };
        let patch = grid.apply_spline_corridor(&road, config).unwrap();
        assert_eq!(
            grid.tile_sample([0, 0], [0, 0]).unwrap(),
            TerrainSample {
                height: 2.,
                weights: [191, 64, 0, 0]
            }
        );
        assert_eq!(patch.dirty.normal_rect.unwrap().min, [0, 0]);
        assert!(!patch.dirty.affected_tiles.contains(&[1, 1]));
        assert!(patch.foliage_deltas().is_empty());
        let outside = line(Vec3::splat(-50.), Vec3::splat(-40.));
        assert!(
            grid.apply_spline_corridor(&outside, config)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn invalid_corridors_leave_both_destinations_unchanged() {
        let mut grid = EditableTerrainGrid::new([1, 1], 8, 0., 10).unwrap();
        let mut field = Heightfield3dAsset::flat(3, 5, Vec2::splat(4.), 0.).unwrap();
        let initial = (grid.clone(), field.clone());
        let good = TerrainSplineCorridor::default();
        let road = Spline3d::default();
        for bad in [
            TerrainSplineCorridor {
                half_width: 0.,
                ..good
            },
            TerrainSplineCorridor {
                shoulder_width: -0.1,
                ..good
            },
            TerrainSplineCorridor {
                elevation_offset: f32::NAN,
                ..good
            },
            TerrainSplineCorridor {
                flatten_strength: 1.01,
                ..good
            },
            TerrainSplineCorridor {
                road_layer: Some(4),
                ..good
            },
            TerrainSplineCorridor {
                road_weight: f32::INFINITY,
                ..good
            },
            TerrainSplineCorridor {
                road_weight: -1.,
                ..good
            },
            TerrainSplineCorridor {
                sample_spacing: 0.,
                ..good
            },
            TerrainSplineCorridor {
                sample_spacing: f32::MIN_POSITIVE,
                ..good
            },
        ] {
            assert_eq!(
                grid.apply_spline_corridor(&road, bad),
                Err(TerrainBrushError::InvalidStroke)
            );
            assert_eq!(
                bake_spline_corridor_into_heightfield(&mut field, Affine3A::IDENTITY, &road, bad),
                Err(TerrainBrushError::InvalidStroke)
            );
        }
        for transform in [
            Affine3A::from_scale(Vec3::ZERO),
            Affine3A::from_scale(Vec3::new(1., 0., 1.)),
            Affine3A::from_scale(Vec3::new(f32::INFINITY, 1., 1.)),
            Affine3A::from_translation(Vec3::splat(f32::NAN)),
        ] {
            assert_eq!(
                bake_spline_corridor_into_heightfield(&mut field, transform, &road, good),
                Err(TerrainBrushError::InvalidGrid)
            );
        }
        assert_eq!((grid, field), initial);
    }

    #[test]
    fn procedural_bake_respects_world_width_elevation_and_rectangular_sample_pitch() {
        let mut field =
            Heightfield3dAsset::from_fn(9, 17, Vec2::new(8., 8.), 2., |_, _| 1.).unwrap();
        let pose = Affine3A::from_scale_rotation_translation(
            Vec3::new(2., 3., 1.),
            Quat::IDENTITY,
            Vec3::new(10., 5., -3.),
        );
        let path = line(Vec3::new(6., 16., -3.), Vec3::new(14., 16., -3.));
        let config = TerrainSplineCorridor {
            half_width: 1.,
            shoulder_width: 2.,
            elevation_offset: 1.,
            road_layer: Some(3),
            ..Default::default()
        };
        let dirty = bake_spline_corridor_into_heightfield(&mut field, pose, &path, config).unwrap();
        assert_eq!(
            dirty.physics_rect,
            Some(TerrainDirtyRect {
                min: [2, 2],
                max: [14, 6]
            })
        );
        assert_eq!(
            dirty.normal_rect,
            Some(TerrainDirtyRect {
                min: [1, 1],
                max: [15, 7]
            })
        );
        assert_eq!(dirty.affected_tiles, [[0, 0]].into());
        assert_eq!(field.sample_height(0., 0.), Some(4.));
        assert_eq!(field.sample_height(0., 2.), Some(3.));
        assert_eq!(field.sample_height(0., 3.), Some(2.));
        assert_eq!(field.splat_weights().unwrap()[4 * 17 + 8], [0, 0, 0, 255]);
        assert_eq!(field.splat_weights().unwrap()[0], [255, 0, 0, 0]);
        let id = field.generation();
        let outside = line(Vec3::splat(60.), Vec3::splat(80.));
        assert_eq!(
            bake_spline_corridor_into_heightfield(&mut field, pose, &outside, config).unwrap(),
            TerrainDirtyPropagation::default()
        );
        assert_eq!(field.generation(), id);
    }
}
