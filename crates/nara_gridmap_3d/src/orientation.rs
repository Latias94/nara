use crate::{CubeFace, GridTopology, HexFace};
use nara_core::Vec3;
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Yaw4 {
    #[default]
    Rot0,
    Rot90,
    Rot180,
    Rot270,
}
impl Yaw4 {
    pub const ALL: [Self; 4] = [Self::Rot0, Self::Rot90, Self::Rot180, Self::Rot270];
}
type Basis = [[i32; 3]; 3];
const ID: Basis = [[1, 0, 0], [0, 1, 0], [0, 0, 1]];
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GridOrientation(u8);
impl GridOrientation {
    pub const IDENTITY: Self = Self(0);
    pub const fn from_yaw4(yaw: Yaw4) -> Self {
        Self(yaw as u8)
    }
    pub const fn with_mirror_x(self, mirror: bool) -> Self {
        Self((self.0 & 31) | ((mirror as u8) << 5))
    }
    pub const fn is_reflected(self) -> bool {
        self.0 & 32 != 0
    }
    pub const fn determinant_sign(self) -> i8 {
        if self.is_reflected() { -1 } else { 1 }
    }
    pub const fn raw(self) -> u8 {
        self.0
    }
    pub fn from_raw_cube(raw: u8) -> Option<Self> {
        (raw & !32 < 24).then_some(Self(raw))
    }
    pub fn from_raw_hex(raw: u8) -> Option<Self> {
        (raw & !32 < 12).then_some(Self(raw))
    }
    pub fn decode(topology: GridTopology, raw: u8) -> Option<Self> {
        if topology == GridTopology::Cube {
            Self::from_raw_cube(raw)
        } else {
            Self::from_raw_hex(raw)
        }
    }
    pub fn all(t: GridTopology) -> impl Iterator<Item = Self> {
        (0..64).filter_map(move |i| Self::decode(t, i))
    }
    fn basis(self, t: GridTopology) -> Option<Basis> {
        Self::decode(t, self.raw())?;
        let id = self.0 & 31;
        Some(ID.map(|[mut x, mut y, mut z]| {
            // Local Cartesian mirror first, expressed in the appropriate axial basis.
            if self.is_reflected() {
                match t {
                    GridTopology::Cube => x = -x,
                    GridTopology::HexPointyPrism => x = -x - z,
                    GridTopology::HexFlatPrism => {
                        z += x;
                        x = -x
                    }
                }
            }
            if t == GridTopology::Cube {
                [x, y, z] = match id / 4 {
                    0 => [x, y, z],
                    1 => [-x, -y, z],
                    2 => [x, -z, y],
                    3 => [x, z, -y],
                    4 => [-y, x, z],
                    _ => [y, -x, z],
                };
                for _ in 0..id % 4 {
                    [x, z] = [z, -x]
                }
            } else {
                if id >= 6 {
                    y = -y;
                    match t {
                        GridTopology::HexPointyPrism => x = -x - z,
                        _ => {
                            z += x;
                            x = -x
                        }
                    }
                }
                for _ in 0..id % 6 {
                    [x, z] = [x + z, -x]
                }
            }
            [x, y, z]
        }))
    }
    pub fn transform_offset(self, t: GridTopology, p: [i32; 3]) -> Option<[i32; 3]> {
        let b = self.basis(t)?;
        let mut out = [0; 3];
        for (i, d) in out.iter_mut().enumerate() {
            *d = i32::try_from(
                (0..3)
                    .map(|j| i64::from(b[j][i]) * i64::from(p[j]))
                    .sum::<i64>(),
            )
            .ok()?;
        }
        Some(out)
    }
    /// Right operand acts first.
    pub fn compose(self, rhs: Self, t: GridTopology) -> Option<Self> {
        let b = rhs.basis(t)?;
        let target = b.map(|v| self.transform_offset(t, v));
        Self::all(t).find(|r| r.basis(t).unwrap().map(Some) == target)
    }
    pub fn inverse(self, t: GridTopology) -> Option<Self> {
        let b = self.basis(t)?;
        Self::all(t).find(|r| b.map(|v| r.transform_offset(t, v)) == ID.map(Some))
    }
    pub fn rotate_cube_face(self, f: CubeFace) -> CubeFace {
        let v = self
            .transform_offset(GridTopology::Cube, f.offset())
            .unwrap();
        CubeFace::ALL.into_iter().find(|s| s.offset() == v).unwrap()
    }
    pub fn rotate_hex_face(self, t: GridTopology, f: HexFace) -> Option<HexFace> {
        if t == GridTopology::Cube {
            return None;
        }
        let v = self.transform_offset(t, f.offset())?;
        HexFace::ALL.into_iter().find(|s| s.offset() == v)
    }
    /// Cubic unit point about the cell center, before scaling.
    pub fn transform_unit_point(self, p: Vec3) -> Vec3 {
        let b = self.basis(GridTopology::Cube).unwrap();
        let mut v = Vec3::ZERO;
        for (j, col) in b.iter().enumerate() {
            for (i, &k) in col.iter().enumerate() {
                if k != 0 {
                    v[i] = if k > 0 { p[j] } else { 1. - p[j] }
                }
            }
        }
        v
    }
    pub fn inverse_transform_unit_point(self, p: Vec3) -> Vec3 {
        self.inverse(GridTopology::Cube)
            .unwrap()
            .transform_unit_point(p)
    }
    /// MagicaVoxel encodes the first two row axes and three independent row signs.
    pub fn to_vox_rotation(self) -> u8 {
        let b = self.basis(GridTopology::Cube).unwrap();
        let mut byte = 0;
        for row in 0..3 {
            let j = b.iter().position(|v| v[row] != 0).unwrap();
            if row < 2 {
                byte |= (j as u8) << (2 * row)
            }
            if b[j][row] < 0 {
                byte |= 1 << (4 + row)
            }
        }
        byte
    }
    pub fn from_vox_rotation(byte: u8) -> Option<Self> {
        Self::all(GridTopology::Cube).find(|r| r.to_vox_rotation() == byte)
    }
}
