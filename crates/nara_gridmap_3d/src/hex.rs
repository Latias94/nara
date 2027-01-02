//! Hexagonal prisms use axial (q, y, r) storage and Cartesian map-local rays.
//! Horizontal dimensions scale a unit circumradius independently along X and Z.
mod dual;
mod envelope;
mod mesh;
mod ray;

pub use dual::*;
pub(crate) use envelope::facets;
pub use mesh::bake_hex_chunk;
pub(crate) use mesh::{bake_prepared, bake_walkable, collision_faces, kit_transform};
pub(crate) use ray::raycast_hex_grid_filtered;
pub use ray::{HexRayHit, raycast_hex_grid, raycast_hex_grid_los};

use crate::{GridCellCoord as Cell, GridMap3dError as Error, *};
use nara_core::Vec3;

type Point = [f64; 3];

impl GridCellCoord {
    pub fn hex_neighbor(self, face: HexFace) -> Option<Self> {
        self.checked_add(face.offset())
    }
}

impl GridTopology {
    pub const fn is_hex(self) -> bool {
        matches!(self, Self::HexPointyPrism | Self::HexFlatPrism)
    }

    /// Cartesian center, including the half layer above the lattice origin.
    pub fn hex_center(self, cell: Cell, size: Vec3) -> Option<[f64; 3]> {
        if !self.is_hex() {
            return None;
        }
        let mut p = self.local_origin(cell, size)?;
        p[1] += 0.5 * f64::from(size.y);
        Some(p)
    }

    /// Both rings run CCW viewed from above. Side i joins corners i and i + 1.
    /// Pass a chunk-local axial cell for coordinates relative to its chunk origin.
    pub fn hex_corners(self, cell: Cell, size: Vec3, cap: HexFace) -> Option<[[f64; 3]; 6]> {
        let y = match cap {
            HexFace::NegY => 0.,
            HexFace::PosY => 1.,
            _ => return None,
        };
        let base = self.local_origin(cell, size)?;
        Some(ring(self)?.map(|[x, _, z]| project(base, [x, y, z], size)))
    }
}

fn project(base: Point, point: Point, size: Vec3) -> Point {
    std::array::from_fn(|i| point[i].mul_add(f64::from(size[i]), base[i]))
}

fn ring(t: GridTopology) -> Option<[Point; 6]> {
    let h = 3f64.sqrt() * 0.5;
    let pairs = match t {
        GridTopology::HexPointyPrism => [
            [h, 0.5],
            [h, -0.5],
            [0., -1.],
            [-h, -0.5],
            [-h, 0.5],
            [0., 1.],
        ],
        GridTopology::HexFlatPrism => [
            [0.5, h],
            [1., 0.],
            [0.5, -h],
            [-0.5, -h],
            [-1., 0.],
            [-0.5, h],
        ],
        GridTopology::Cube => return None,
    };
    Some(pairs.map(|[x, z]| [x, 0., z]))
}
