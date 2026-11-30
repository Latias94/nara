use nara_core::Mat4;

use super::*;
use crate::Projection3d;

#[cfg(not(target_family = "wasm"))]
mod render;

fn grid(projection: Projection3d) -> ClusterGrid {
    let viewport = ViewportRect::new(13, 17, 160, 90).unwrap();
    let mapping = projection.view_mapping(Mat4::IDENTITY, viewport).unwrap();
    ClusterGrid::new(Camera::new(mapping).unwrap(), viewport)
}

#[test]
fn spheres_cross_view_edges_and_depth_slices_without_leaking_into_distant_cells() {
    for projection in [
        Projection3d::default(),
        Projection3d::Orthographic {
            viewport_height: 2.0,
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
    let grid = grid(Projection3d::default());
    let far_light = grid.sphere(Vec3::new(0.0, 0.0, -4_000.0), 1.0).unwrap();
    assert_eq!(far_light.slices, SLICES - 1..SLICES);
}

#[test]
fn cluster_lists_preserve_order_and_reject_oversized_bindings() {
    let grid = grid(Projection3d::default());
    let entries = || {
        [3, 7, 101]
            .into_iter()
            .map(|index| (index, grid.sphere(Vec3::new(0.0, 0.0, -1.0), 0.16).unwrap()))
    };
    let mut lists = ClusterLists::default();
    let limit = size_of::<u32>() as u64 * HEADER_WORDS as u64;
    assert!(matches!(
        lists.pack(entries(), limit),
        Err(WgpuRenderError::Capacity(_))
    ));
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
