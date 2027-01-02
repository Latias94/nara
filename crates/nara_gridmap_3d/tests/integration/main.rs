#![cfg(feature = "runtime")]
use CubeFace::*;
use GridBlockShape::*;
use GridCellCoord as P;
use GridCellValue as V;
use GridChunkCoord as C;
use GridMap3dError as E;
use OverlapPolicy::*;
use nara_core::Vec3;
use nara_gridmap_3d::prelude::*;
mod dual_grid;
mod geometry;
mod hex_prism;
mod regressions;
mod schema;
mod symmetry;
mod tactical_runtime;
mod tactical_search;
mod transactions;
fn pid(i: u16) -> PaletteId {
    PaletteId::new(i).unwrap()
}
fn value(i: u16) -> V {
    V::new(pid(i))
}
fn palette() -> GridCellPalette {
    let mut pal = GridCellPalette::new();
    for (i, s) in [
        Solid,
        Slab { height: 0.4 },
        Slope,
        Stairs { steps: 4 },
        BridgeDeck { thickness: 0.125 },
        CornerInner,
        CornerOuter,
    ]
    .into_iter()
    .enumerate()
    {
        pal.insert(GridPaletteEntry::new(
            pid(i as u16 + 1),
            format!("shape {i}"),
            s,
        ))
        .unwrap();
    }
    for i in [8, 9] {
        let mut gate = GridPaletteEntry::new(pid(i), "gate", Solid);
        gate.footprint = [3, 2, 1];
        gate.occlusion
            .set_cube([1, 0, 0], [FaceOcclusionMask::EMPTY; 6]);
        pal.insert(gate).unwrap();
    }
    pal
}
fn hex_palette(t: GridTopology) -> GridCellPalette {
    let mut hex = GridCellPalette::for_topology(t);
    for entry in palette()
        .iter()
        .filter(|e| !matches!(e.id.get(), 3 | 6 | 7))
    {
        hex.insert(entry.clone()).unwrap();
    }
    hex
}
fn grid() -> GridMap3d {
    GridMap3d::new(Vec3::ONE, GridTopology::Cube, palette()).unwrap()
}
fn put(m: &mut GridMap3d, points: &[P], i: u16) {
    let mut patch = GridMap3dPatch::new();
    for &p in points {
        patch.set_cell(m, p, value(i)).unwrap();
    }
    patch.apply(m).unwrap();
}
