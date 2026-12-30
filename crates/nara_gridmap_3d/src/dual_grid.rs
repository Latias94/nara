//! Horizontal dual cells use clockwise [NW, NE, SE, SW], north along -Z.
//! Burnside gives (81 + 3 + 9 + 3 + 2×27 + 2×9) / 8 = 21 orbits.
//! Only air and buried cliff are omitted. Flat terrace still needs a cap.
use crate::{GridCellCoord as P, GridMap3dError as E, *};
use nara_core::Vec3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum DualCornerState {
    Empty = 0,
    Terrace = 1,
    Cliff = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CubeDualTileLookup {
    /// Index into CUBE_DUAL_GRID_25D_CANONICAL, in 0..19.
    pub canonical_id: u8,
    /// Canonical to sampled corners, reflecting local X before yaw.
    pub orientation: GridOrientation,
}

/// Base three with NW most significant. Lexicographic minima give stable tile IDs.
pub const fn cube_dual_index([nw, ne, se, sw]: [DualCornerState; 4]) -> usize {
    nw as usize * 27 + ne as usize * 9 + se as usize * 3 + sw as usize
}

pub const CUBE_DUAL_GRID_25D_CANONICAL: [[DualCornerState; 4]; 19] = {
    use DualCornerState::{Cliff as C, Empty as E, Terrace as T};
    [
        [E, E, E, T],
        [E, E, E, C],
        [E, E, T, T],
        [E, E, T, C],
        [E, E, C, C],
        [E, T, E, T],
        [E, T, E, C],
        [E, T, T, T],
        [E, T, T, C],
        [E, T, C, T],
        [E, T, C, C],
        [E, C, E, C],
        [E, C, T, C],
        [E, C, C, C],
        [T, T, T, T],
        [T, T, T, C],
        [T, T, C, C],
        [T, C, T, C],
        [T, C, C, C],
    ]
};

pub(crate) const fn d4_orientation(index: usize) -> GridOrientation {
    GridOrientation::from_yaw4(Yaw4::ALL[index % 4]).with_mirror_x(index >= 4)
}

pub const CUBE_DUAL_GRID_25D_LUT: [Option<CubeDualTileLookup>; 81] = {
    let mut lut = [None; 81];
    let mut id = 0;
    let mut count = 0;
    while id < 19 {
        let [nw, ne, se, sw] = CUBE_DUAL_GRID_25D_CANONICAL[id];
        let mut i = 0;
        while i < 8 {
            let mut corners = if i < 4 {
                [nw, ne, se, sw]
            } else {
                [ne, nw, sw, se]
            };
            // Positive yaw maps NE to NW.
            corners.rotate_left(i % 4);
            let key = cube_dual_index(corners);
            if lut[key].is_none() {
                lut[key] = Some(CubeDualTileLookup {
                    canonical_id: id as u8,
                    orientation: d4_orientation(i),
                });
                count += 1;
            }
            i += 1;
        }
        id += 1;
    }
    assert!(count == 79 && lut[0].is_none() && lut[80].is_none());
    lut
};

/// Lossy visual kit. Promote terraces to cliff for the three handed steps
/// 0012 → 0022, 0112 → 0222, 0122 → 0222 and the recess 0212 → 0222.
/// This erases respectively one, two, one and one walkable caps, including
/// the handed ledges and the recessed landing. Silhouettes can hide routes.
/// Keep collision, navigation and selection on the authored columns.
#[derive(Clone, Copy, Debug)]
pub struct CubeDualGrid15Subset {
    /// In ascending canonical order, skipping IDs 3, 8, 10 and 12.
    pub tiles: [PaletteId; 15],
}
impl CubeDualGrid15Subset {
    pub fn lookup(&self, mut corners: [DualCornerState; 4]) -> Option<GridCellValue> {
        let mut tile = CUBE_DUAL_GRID_25D_LUT[cube_dual_index(corners)]?;
        const OMIT: [u8; 4] = [3, 8, 10, 12];
        if OMIT.contains(&tile.canonical_id) {
            for corner in &mut corners {
                if *corner == DualCornerState::Terrace {
                    *corner = DualCornerState::Cliff;
                }
            }
            tile = CUBE_DUAL_GRID_25D_LUT[cube_dual_index(corners)]?;
        }
        let index = tile.canonical_id as usize - OMIT.partition_point(|&id| id < tile.canonical_id);
        Some(GridCellValue {
            orientation: tile.orientation,
            ..GridCellValue::new(self.tiles[index])
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ResolvedDualCell {
    pub tile: CubeDualTileLookup,
    /// Translation from the origin in grid units, independent of orientation.
    pub offset: Vec3,
    /// Translation from the owning chunk's origin in scaled map units.
    pub chunk_local: Vec3,
    /// Absolute position in the map's local frame, before the entity transform.
    pub map_local: [f64; 3],
}

/// Sample authored anchors (including followers). A floating upper voxel is
/// outside the height-field model. Unloaded samples never count as air.
pub fn resolve_cube_dual_cell(
    map: &GridMap3d,
    dual_origin: P,
    matcher: impl Fn(GridCellValue) -> bool,
) -> Result<Option<ResolvedDualCell>, E> {
    if map.topology() != GridTopology::Cube {
        return Err(E::UnsupportedTopology);
    }
    let occupied = |p: P| {
        if map.residency(p.chunk_coord()) == ChunkResidency::Unloaded {
            return Err(E::ChunkUnloaded(p.chunk_coord()));
        }
        Ok(map.cell(p).is_some_and(&matcher))
    };
    use DualCornerState::*;
    let mut corners = [Empty; 4];
    for (corner, d) in corners
        .iter_mut()
        .zip([[0, 0, 0], [1, 0, 0], [1, 0, 1], [0, 0, 1]])
    {
        let p = dual_origin.checked_add(d).ok_or(E::CoordinateOverflow)?;
        let above = p.neighbor(CubeFace::PosY).ok_or(E::CoordinateOverflow)?;
        *corner = match (occupied(p)?, occupied(above)?) {
            (false, false) => Empty,
            (true, false) => Terrace,
            (true, true) => Cliff,
            (false, true) => return Err(E::InvalidPiece(above)),
        };
    }
    let offset = Vec3::new(0.5, 0., 0.5);
    let size = map.cell_size();
    let chunk_local = (Vec3::from_array(dual_origin.local().map(|n| n as f32)) + offset) * size;
    let map_local = std::array::from_fn(|i| {
        (f64::from(dual_origin.array()[i]) + f64::from(offset[i])) * f64::from(size[i])
    });
    Ok(
        CUBE_DUAL_GRID_25D_LUT[cube_dual_index(corners)].map(|tile| ResolvedDualCell {
            tile,
            offset,
            chunk_local,
            map_local,
        }),
    )
}
