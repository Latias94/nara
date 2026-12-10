use super::*;
use crate::optimize::convex::{BOX_INDICES, box_corners};

#[test]
fn closed_nested_shells_alternate_solid_and_empty_voxels() {
    let shell = |min: f32, max: f32| {
        let vertices = box_corners(&[Vec3::splat(min), Vec3::splat(max)]);
        BOX_INDICES
            .as_chunks::<3>()
            .0
            .iter()
            .map(|face| face.map(|index| vertices[index as usize]))
            .collect::<Vec<_>>()
    };
    let mut faces = shell(0.0, 1.0);
    faces.extend(shell(0.25, 0.75));
    let grid = Grid::rasterize(&faces, 32).unwrap();
    let cells = grid.cells();
    assert!(cells.contains(&[4, 4, 4]));
    assert!(!cells.contains(&[16, 16, 16]));

    faces.extend(shell(0.4, 0.6));
    let grid = Grid::rasterize(&faces, 32).unwrap();
    assert!(grid.cells().contains(&[16, 16, 16]));
    assert!(!grid.cells().contains(&[11, 16, 16]));
}
