use crate::{CubeFace, GridBlockShape, GridOrientation, GridTopology, HexFace};
use std::collections::BTreeMap;

/// Opposing cube faces use identical positive world axes (Z,Y), (X,Z), (X,Y).
/// Bits run around the perimeter from the lower left, first along +u.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FaceOcclusionMask {
    pub coverage_out: u8,
    pub occlusion_in: u8,
}
const RING: [[i32; 2]; 8] = [
    [-1, -1],
    [0, -1],
    [1, -1],
    [1, 0],
    [1, 1],
    [0, 1],
    [-1, 1],
    [-1, 0],
];
fn axes(f: CubeFace) -> [usize; 2] {
    match f as usize / 2 {
        0 => [2, 1],
        1 => [0, 2],
        _ => [0, 1],
    }
}
impl FaceOcclusionMask {
    pub const EMPTY: Self = Self::exact(0);
    pub const FULL: Self = Self::exact(255);
    pub const fn exact(bits: u8) -> Self {
        Self {
            coverage_out: bits,
            occlusion_in: bits,
        }
    }
    pub fn culled_by(self, aligned: Self) -> bool {
        self.coverage_out != 0 && self.coverage_out & !aligned.occlusion_in == 0
    }
    fn permute(self, n: usize, mut dest: impl FnMut(usize) -> usize) -> Self {
        let mut out = Self::EMPTY;
        for i in 0..n {
            let j = dest(i);
            out.coverage_out |= ((self.coverage_out >> i) & 1) << j;
            out.occlusion_in |= ((self.occlusion_in >> i) & 1) << j;
        }
        out
    }
    /// Integer centroids (scaled by three) distinguish all eight open triangles.
    fn square(self, mut transform: impl FnMut([i32; 2]) -> [i32; 2]) -> Self {
        let sample = |i: usize| {
            let [u, v] = RING[i];
            let [x, y] = RING[(i + 1) % 8];
            [u + x, v + y]
        };
        self.permute(8, |i| {
            let q = transform(sample(i));
            (0..8).position(|j| sample(j) == q).unwrap()
        })
    }
    pub fn rotate_cube(self, f: CubeFace, r: GridOrientation) -> Self {
        if self == Self::EMPTY || self == Self::FULL || r == GridOrientation::IDENTITY {
            return self;
        }
        let [a, b] = axes(f);
        let [c, d] = axes(r.rotate_cube_face(f));
        self.square(|[u, v]| {
            let mut p = [0; 3];
            p[a] = u;
            p[b] = v;
            let q = r.transform_offset(GridTopology::Cube, p).unwrap();
            [q[c], q[d]]
        })
    }
    /// Cap sector i faces Side i. Lateral u increases toward the next side, v toward +Y.
    pub fn rotate_hex(self, f: HexFace, r: GridOrientation, t: GridTopology) -> Option<Self> {
        let up = r.rotate_hex_face(t, HexFace::PosY)? == HexFace::PosY;
        if f as usize >= 6 {
            return Some(self.permute(6, |i| {
                r.rotate_hex_face(t, HexFace::ALL[i]).unwrap() as usize
            }));
        }
        let forward = up != r.is_reflected();
        Some(self.square(|[x, y]| [if forward { x } else { -x }, if up { y } else { -y }]))
    }
    pub fn align_opposite_hex(self, f: HexFace) -> Self {
        if (f as usize) < 6 {
            self.square(|[x, y]| [-x, y])
        } else {
            self
        }
    }
    pub fn for_shape(shape: GridBlockShape, face: CubeFace) -> Self {
        use CubeFace::*;
        use GridBlockShape::*;
        match (shape, face) {
            (Solid, _)
            | (Stairs { steps: 1 }, _)
            | (Slab { height: 1. }, _)
            | (BridgeDeck { thickness: 1. }, _) => Self::FULL,
            (BridgeDeck { .. }, NegY)
            | (Slab { .. } | Slope | CornerInner | CornerOuter, PosY)
            | (Slope, NegZ)
            | (CornerOuter, NegZ | NegX) => Self::EMPTY,
            (_, NegY)
            | (BridgeDeck { .. }, PosY)
            | (Slope | CornerInner | Stairs { .. }, PosZ)
            | (CornerInner, PosX) => Self::FULL,
            (Slab { height }, _) => Self::lower(f64::from(height)),
            (BridgeDeck { thickness }, _) => {
                Self::lower(f64::from(thickness)).square(|[u, v]| [u, -v])
            }
            (Stairs { steps }, NegZ) => Self::lower(1. / f64::from(steps)),
            (Stairs { steps }, PosY) => Self::lower(1. / f64::from(steps)).square(|[u, v]| [u, -v]),
            (Stairs { steps }, _) => Self::stair_side(steps),
            // The diagonal y=u runs through two corners and the center.
            _ => Self::exact(0x0f),
        }
    }
    fn lower(h: f64) -> Self {
        let mut m = Self::EMPTY;
        if h > 0. {
            m.coverage_out = 0x87;
        }
        if h >= 0.5 {
            m.occlusion_in = 0x87;
        }
        if h > 0.5 {
            m.coverage_out = 255;
        }
        if h >= 1. {
            m.occlusion_in = 255;
        }
        m
    }
    fn stair_side(n: u8) -> Self {
        // The staircase contains y <= u. Both triangles touching the diagonal above it
        // intersect a tread. The two remaining triangles touch only at the center for
        // even n; odd n straddles the center. Only n=2 fills a whole extra quadrant.
        match n {
            0 => Self::EMPTY,
            1 => Self::FULL,
            2 => Self {
                coverage_out: 0x9f,
                occlusion_in: 0x9f,
            },
            _ => Self {
                coverage_out: if n.is_multiple_of(2) { 0x9f } else { 255 },
                occlusion_in: 0x0f,
            },
        }
    }
}
/// Explicit local overrides. An all-empty record reserves a hole in the footprint.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PieceOcclusionProfile(pub BTreeMap<[u8; 3], [FaceOcclusionMask; 8]>);
impl PieceOcclusionProfile {
    pub fn set_cube(&mut self, offset: [u8; 3], faces: [FaceOcclusionMask; 6]) {
        let mut row = [FaceOcclusionMask::EMPTY; 8];
        row[..6].copy_from_slice(&faces);
        self.0.insert(offset, row);
    }
    pub fn is_open(&self, offset: [u8; 3]) -> bool {
        self.0
            .get(&offset)
            .is_some_and(|row| row.iter().all(|m| *m == FaceOcclusionMask::EMPTY))
    }
    pub fn cube_face(
        &self,
        offset: [u8; 3],
        shape: GridBlockShape,
        face: CubeFace,
    ) -> FaceOcclusionMask {
        self.0.get(&offset).map_or_else(
            || FaceOcclusionMask::for_shape(shape, face),
            |row| row[face as usize],
        )
    }
}
