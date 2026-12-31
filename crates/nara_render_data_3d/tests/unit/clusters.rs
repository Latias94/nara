use nara_core::Mat4;
use nara_core::ViewMapping3d;

use super::*;
use nara_render_data::CameraProjection;

fn grid(projection: CameraProjection) -> ClusterGrid {
    grid_with_pose(projection, Mat4::IDENTITY)
}

fn grid_with_pose(projection: CameraProjection, pose: Mat4) -> ClusterGrid {
    let viewport = ViewportRect::new(13, 17, 160, 90).unwrap();
    let mapping = projection.view_mapping(pose, viewport).unwrap();
    ClusterGrid::new(
        Camera::new(mapping).unwrap(),
        viewport,
        ViewJitter3d::default(),
    )
}

#[test]
fn dense_and_sparse_packing_match_independent_cell_lists() {
    let grid = grid(CameraProjection::default());
    let mut lists = ClusterLists::default();
    for count in [0usize, 1, 3, 15, 16, 63, 64, 65, 257, 1024] {
        let entries = || {
            (0..count).filter_map(|i| {
                let center = Vec3::new((i % 7) as f32 - 3.0, 0.0, -10.0);
                let radius = if count == 64 || i % 11 < 8 { 32.0 } else { 0.5 };
                let id = ((i * 71) % 97) as u32;
                Some((id, grid.sphere(center, radius)?))
            })
        };
        let mut cells = vec![Vec::new(); CELLS];
        for (id, span) in entries() {
            for cell in span.cells() {
                cells[cell].push(id);
            }
        }
        let words = lists.pack(entries(), 128 << 20).unwrap();
        assert_eq!(words[0] as usize, HEADER_WORDS);
        assert_eq!(words[CELLS] as usize, words.len());
        for (i, expected) in cells.iter().enumerate() {
            assert_eq!(&words[words[i] as usize..words[i + 1] as usize], expected);
        }
        let bytes = size_of_val(words) as u64;
        assert!(lists.pack(entries(), bytes - 1).is_err());
        assert!(lists.pack(entries(), bytes).is_ok());
        let (both, second) = lists
            .pack_view(Some(entries()), Some(entries()), bytes * 2)
            .unwrap();
        assert_eq!(u64::from(second) * 4, bytes);
        assert_eq!(both[..second as usize], both[second as usize..]);
    }
}

#[test]
fn spheres_cross_view_edges_and_depth_slices_without_leaking_into_distant_cells() {
    for projection in [
        CameraProjection::default(),
        CameraProjection::Orthographic {
            zoom: 1.,
            height: 2.0,
            near: 0.1,
            far: 20.0,
        },
    ] {
        let grid = grid(projection);
        let span = grid.sphere(Vec3::new(0.0, 0.0, -1.0), 0.16).unwrap();
        assert!(span.columns.contains(&(COLUMNS / 2 - 1)));
        assert!(span.columns.contains(&(COLUMNS / 2)));
        assert!(!span.columns.contains(&0));
        assert!(span.rows.contains(&(ROWS / 2)));
        assert!(span.slices.contains(&grid.slice(0.9)));
        assert!(!span.slices.contains(&(SLICES - 1)));
        assert!(grid.sphere(Vec3::Z, 0.16).is_none());
        assert!(grid.sphere(Vec3::new(20.0, 0.0, -1.0), 0.16).is_none());
        assert!(grid.sphere(Vec3::ZERO, 0.2).is_some());
    }
    let grid = grid(CameraProjection::default());
    let far_light = grid.sphere(Vec3::new(0.0, 0.0, -4_000.0), 1.0).unwrap();
    assert_eq!(far_light.slices, SLICES - 1..SLICES);
}

#[test]
fn finite_far_planes_keep_tangent_spheres_and_reject_disjoint_spheres() {
    for projection in [
        CameraProjection::Perspective {
            fov_y: 1.0,
            near: 0.5,
            far: Some(32.0),
        },
        CameraProjection::Orthographic {
            zoom: 1.,
            height: 2.0,
            near: 0.5,
            far: 32.0,
        },
    ] {
        let grid = grid(projection);
        assert!((grid.finite_span.unwrap() - 31.5).abs() < 1.0e-5);
        let tangent = grid.sphere(Vec3::NEG_Z * 32.5, 0.5).unwrap();
        assert_eq!(tangent.slices, SLICES - 1..SLICES);
        assert!(grid.sphere(Vec3::NEG_Z * 33.0, 0.5).is_none());
    }
    assert!(grid(CameraProjection::default()).finite_span.is_none());
}

#[test]
fn an_oblique_far_plane_keeps_spheres_visible_beyond_its_center_depth() {
    let viewport = ViewportRect::new(0, 0, 160, 90).unwrap();
    let mut clip = CameraProjection::Orthographic {
        zoom: 1.,
        height: 2.0,
        near: 0.5,
        far: 32.0,
    }
    .projection_matrix(viewport)
    .unwrap();
    // Tilt the far plane in world X and leave the near plane (w - z) unchanged.
    clip.x_axis.z += 0.08;
    clip.x_axis.w += 0.08;
    let mapping = ViewMapping3d::new(clip).unwrap();
    let grid = ClusterGrid::new(
        Camera::new(mapping).unwrap(),
        viewport,
        ViewJitter3d::default(),
    );
    let visible = Vec3::new(1.0, 0.0, -33.0);
    let hidden = Vec3::new(-1.0, 0.0, -33.0);
    assert!(mapping.project(visible).unwrap().z > 0.0);
    assert!(grid.sphere(visible, 0.05).is_some());
    assert!(grid.sphere(hidden, 0.05).is_none());
}

#[test]
fn distant_camera_depth_slack_widens_the_sphere_span() {
    let grid = grid_with_pose(
        CameraProjection::Orthographic {
            zoom: 1.,
            height: 2.0,
            near: 0.0,
            far: 32.0,
        },
        Mat4::from_translation(Vec3::Z * 1_000_000.0),
    );
    let center = grid.camera.near_center + Vec3::NEG_Z * 2.0;
    let slices = grid.sphere(center, 0.01).unwrap().slices;
    assert!(grid.slice(2.0) > 0);
    assert!(slices.contains(&0) && slices.contains(&grid.slice(2.0)));
    assert!(
        grid.sphere(grid.camera.near_center + Vec3::NEG_Z * 40.0, 0.01)
            .is_none()
    );
}

#[test]
fn cluster_lists_preserve_order_and_reject_oversized_bindings() {
    let grid = grid(CameraProjection::default());
    let entries = || {
        [3, 7, 101]
            .into_iter()
            .map(|index| (index, grid.sphere(Vec3::new(0.0, 0.0, -1.0), 0.16).unwrap()))
    };
    let mut lists = ClusterLists::default();
    let limit = size_of::<u32>() as u64 * HEADER_WORDS as u64;
    assert!(matches!(lists.pack(entries(), limit), Err(ClusterCapacity)));
    let words = lists.pack(entries(), 1 << 20).unwrap();
    let cells = &words[..HEADER_WORDS];
    let occupied = cells.windows(2).filter(|range| range[0] < range[1]);
    assert_eq!(cells[0] as usize, HEADER_WORDS);
    assert_eq!(cells[CELLS] as usize, words.len());
    assert!(occupied.clone().count() >= 2);
    for range in occupied {
        assert_eq!(&words[range[0] as usize..range[1] as usize], &[3, 7, 101]);
    }
    let empty = lists.pack(std::iter::empty(), limit).unwrap();
    assert!(empty.iter().all(|&offset| offset as usize == HEADER_WORDS));
}

#[test]
fn combined_view_tables_preserve_relative_offsets_and_share_the_binding_limit() {
    let grid = grid(CameraProjection::default());
    let entries = |indices: [u32; 2]| {
        indices
            .map(|index| (index, grid.sphere(Vec3::NEG_Z, 0.16).unwrap()))
            .into_iter()
    };
    let check_table = |table: &[u32], expected| {
        assert_eq!(table[0] as usize, HEADER_WORDS);
        assert_eq!(table[CELLS] as usize, table.len());
        let occupied = table[..HEADER_WORDS]
            .windows(2)
            .filter(|range| range[0] < range[1]);
        assert!(occupied.clone().count() >= 2);
        for range in occupied {
            assert_eq!(&table[range[0] as usize..range[1] as usize], expected);
        }
    };

    let mut lists = ClusterLists::default();
    let (words, offset) = lists
        .pack_view(Some(entries([7, 3])), Some(entries([1, 0])), 1 << 20)
        .unwrap();
    let (lights, probes) = words.split_at(offset as usize);
    check_table(lights, &[7, 3]);
    check_table(probes, &[1, 0]);
    let bytes = size_of_val(words) as u64;
    assert!(matches!(
        lists.pack_view(Some(entries([7, 3])), Some(entries([1, 0])), bytes - 1),
        Err(ClusterCapacity),
    ));

    let (words, offset) = lists
        .pack_view(
            None::<std::iter::Empty<_>>,
            Some(entries([0, 1])),
            bytes / 2,
        )
        .unwrap();
    assert_eq!(offset, 0);
    check_table(words, &[0, 1]);
}

#[test]
fn full_view_tables_share_one_exact_byte_limit() {
    let mut lists = ClusterLists::default();
    for mask in 0u32..8 {
        let table = |bit: u32| {
            (mask & bit != 0).then(|| {
                std::iter::once((
                    bit,
                    ClusterSpan {
                        columns: 0..1,
                        rows: 0..1,
                        slices: 0..1,
                    },
                ))
            })
        };
        let records: &[u32] = if mask & 4 != 0 { &[87, 42] } else { &[] };
        let n = HEADER_WORDS + 1;
        let bytes = 4 * (mask.count_ones() as usize * n + records.len()) as u64;
        let (words, v) = lists
            .pack_view_full_with(
                table(1),
                table(2),
                table(4),
                records,
                bytes,
                pack_slices_sequential,
            )
            .unwrap();
        assert_eq!(words.len() as u64 * 4, bytes);
        assert_eq!(v.has_lights, mask & 1 != 0);
        assert_eq!(
            v.probe_offset,
            (mask & 2 != 0).then_some((mask & 1) * n as u32)
        );
        assert_eq!(
            v.decal_offset,
            (mask & 4 != 0).then_some((mask & 3).count_ones() * n as u32)
        );
        assert_eq!(
            v.decal_metadata_offset,
            v.decal_offset.map(|o| o + n as u32)
        );
        assert!(words.ends_with(records));
        for (chunk, bit) in words
            .chunks_exact(n)
            .zip([1, 2, 4].into_iter().filter(|b| mask & b != 0))
        {
            assert_eq!(chunk[HEADER_WORDS], bit);
            assert_eq!(chunk[0], HEADER_WORDS as u32);
        }
        if bytes > 0 {
            assert!(
                lists
                    .pack_view_full_with(
                        table(1),
                        table(2),
                        table(4),
                        records,
                        bytes - 1,
                        pack_slices_sequential
                    )
                    .is_err()
            )
        }
    }
}

#[test]
fn invalid_spheres_are_never_assigned() {
    let grid = grid(CameraProjection::default());
    for (center, radius) in [
        (Vec3::NAN, 1.),
        (Vec3::NEG_Z, -1.),
        (Vec3::ZERO, f32::INFINITY),
    ] {
        assert!(grid.sphere(center, radius).is_none());
    }
}
