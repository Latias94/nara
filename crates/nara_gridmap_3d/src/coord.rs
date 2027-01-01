use nara_core::Vec3;
use nara_reflect::SchemaValue;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, SchemaValue)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct GridCellCoord {
    pub x: i32,
    pub y: i32,
    pub z: i32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, SchemaValue)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct GridChunkCoord {
    pub x: i32,
    pub y: i32,
    pub z: i32,
}

pub const CHUNK_SIZE: u32 = 16;
pub const CHUNK_VOLUME: usize = 4096;
impl GridChunkCoord {
    pub const fn new(x: i32, y: i32, z: i32) -> Self {
        Self { x, y, z }
    }
    pub fn array(self) -> [i32; 3] {
        [self.x, self.y, self.z]
    }
    pub fn checked_add(self, [x, y, z]: [i32; 3]) -> Option<Self> {
        Some(Self::new(
            self.x.checked_add(x)?,
            self.y.checked_add(y)?,
            self.z.checked_add(z)?,
        ))
    }
    pub fn checked_sub(self, [x, y, z]: [i32; 3]) -> Option<Self> {
        Some(Self::new(
            self.x.checked_sub(x)?,
            self.y.checked_sub(y)?,
            self.z.checked_sub(z)?,
        ))
    }

    pub fn origin(self) -> Option<GridCellCoord> {
        Some(GridCellCoord::new(
            self.x.checked_mul(16)?,
            self.y.checked_mul(16)?,
            self.z.checked_mul(16)?,
        ))
    }
    pub fn cell(self, index: usize) -> Option<GridCellCoord> {
        if index >= CHUNK_VOLUME {
            return None;
        }
        self.origin()?.checked_add([
            (index % 16) as i32,
            (index / 16 % 16) as i32,
            (index / 256) as i32,
        ])
    }
}
impl GridCellCoord {
    pub const fn new(x: i32, y: i32, z: i32) -> Self {
        Self { x, y, z }
    }
    pub fn array(self) -> [i32; 3] {
        [self.x, self.y, self.z]
    }
    pub fn checked_add(self, [x, y, z]: [i32; 3]) -> Option<Self> {
        Some(Self::new(
            self.x.checked_add(x)?,
            self.y.checked_add(y)?,
            self.z.checked_add(z)?,
        ))
    }
    pub fn checked_sub(self, [x, y, z]: [i32; 3]) -> Option<Self> {
        Some(Self::new(
            self.x.checked_sub(x)?,
            self.y.checked_sub(y)?,
            self.z.checked_sub(z)?,
        ))
    }

    pub fn neighbor(self, f: CubeFace) -> Option<Self> {
        self.checked_add(f.offset())
    }
    pub fn chunk_coord(self) -> GridChunkCoord {
        let [x, y, z] = self.array().map(|a| a.div_euclid(16));
        GridChunkCoord::new(x, y, z)
    }
    pub fn local(self) -> [i32; 3] {
        self.array().map(|a| a.rem_euclid(16))
    }
    pub fn index(self) -> usize {
        let [x, y, z] = self.local();
        (x + 16 * y + 256 * z) as usize
    }
    pub(crate) fn inside(self, min: Self, max: Self) -> bool {
        (min.x..=max.x).contains(&self.x)
            && (min.y..=max.y).contains(&self.y)
            && (min.z..=max.z).contains(&self.z)
    }

    pub(crate) fn through(self, other: Self) -> impl Iterator<Item = Self> {
        let end = if self.y > other.y || self.z > other.z {
            None
        } else {
            Some(other.x)
        };
        end.into_iter()
            .flat_map(move |last| self.x..=last)
            .flat_map(move |x| {
                (self.y..=other.y)
                    .flat_map(move |y| (self.z..=other.z).map(move |z| Self::new(x, y, z)))
            })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, SchemaValue)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum CubeFace {
    #[schema(discriminant = 0)]
    PosX,
    #[schema(discriminant = 1)]
    NegX,
    #[schema(discriminant = 2)]
    PosY,
    #[schema(discriminant = 3)]
    NegY,
    #[schema(discriminant = 4)]
    PosZ,
    #[schema(discriminant = 5)]
    NegZ,
}

impl CubeFace {
    pub const ALL: [Self; 6] = [
        Self::PosX,
        Self::NegX,
        Self::PosY,
        Self::NegY,
        Self::PosZ,
        Self::NegZ,
    ];
}

pub use CubeFace as GridFace;
impl CubeFace {
    pub fn offset(self) -> [i32; 3] {
        [
            [1, 0, 0],
            [-1, 0, 0],
            [0, 1, 0],
            [0, -1, 0],
            [0, 0, 1],
            [0, 0, -1],
        ][self as usize]
    }
    pub fn opposite(self) -> Self {
        Self::ALL[self as usize ^ 1]
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HexFace {
    Side0,
    Side1,
    Side2,
    Side3,
    Side4,
    Side5,
    PosY,
    NegY,
}
impl HexFace {
    pub const ALL: [Self; 8] = [
        Self::Side0,
        Self::Side1,
        Self::Side2,
        Self::Side3,
        Self::Side4,
        Self::Side5,
        Self::PosY,
        Self::NegY,
    ];
    pub fn offset(self) -> [i32; 3] {
        [
            [1, 0, 0],
            [1, 0, -1],
            [0, 0, -1],
            [-1, 0, 0],
            [-1, 0, 1],
            [0, 0, 1],
            [0, 1, 0],
            [0, -1, 0],
        ][self as usize]
    }
    pub fn opposite(self) -> Self {
        let i = self as usize;
        Self::ALL[if i < 6 { (i + 3) % 6 } else { i ^ 1 }]
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, SchemaValue)]
pub enum GridTopology {
    #[default]
    #[schema(discriminant = 0)]
    Cube,
    #[schema(discriminant = 1)]
    HexPointyPrism,
    #[schema(discriminant = 2)]
    HexFlatPrism,
}
impl GridTopology {
    /// Axial (q,y,r) with unit circumradius before component scaling.
    pub fn local_origin(self, p: GridCellCoord, size: Vec3) -> Option<[f64; 3]> {
        self.lattice_origin(p.array().map(i64::from), size)
    }

    /// Region bases can lie beyond the addressable cells at the negative boundary.
    pub fn lattice_origin(self, cell: [i64; 3], size: Vec3) -> Option<[f64; 3]> {
        if !size.is_finite() || size.min_element() <= 0. {
            return None;
        }
        let [q, y, r] = cell.map(|v| v as f64);
        let k = 3f64.sqrt();
        let [x, z] = match self {
            Self::Cube => [q, r],
            Self::HexPointyPrism => [k * (q + r / 2.), 1.5 * r],
            Self::HexFlatPrism => [1.5 * q, k * (r + q / 2.)],
        };
        let v = [
            x * f64::from(size.x),
            y * f64::from(size.y),
            z * f64::from(size.z),
        ];
        v.iter().all(|x| x.is_finite()).then_some(v)
    }
}

impl GridTopology {
    /// Inverse of the scaled lattice embedding. Cube ownership is half-open.
    /// Hex ties use cube-coordinate rounding, correcting the largest residual.
    pub fn cell_at_local(self, point: [f64; 3], size: Vec3) -> Option<GridCellCoord> {
        if !size.is_finite() || size.min_element() <= 0. || !point.iter().all(|v| v.is_finite()) {
            return None;
        }
        let [x, y, z] = std::array::from_fn(|i| point[i] / f64::from(size[i]));
        let (q, r) = match self {
            Self::Cube => (x.floor(), z.floor()),
            _ => {
                let (q, r) = if self == Self::HexPointyPrism {
                    (x / 3f64.sqrt() - z / 3., 2. * z / 3.)
                } else {
                    (2. * x / 3., z / 3f64.sqrt() - x / 3.)
                };
                let s = -q - r;
                let (mut a, mut b, c) = (q.round(), r.round(), s.round());
                let (da, db, dc) = ((q - a).abs(), (r - b).abs(), (s - c).abs());
                if da > db && da > dc {
                    a = -b - c
                } else if db > dc {
                    b = -a - c
                }
                (a, b)
            }
        };
        let axis = |v: f64| {
            (f64::from(i32::MIN)..=f64::from(i32::MAX))
                .contains(&v)
                .then_some(v as i32)
        };
        Some(GridCellCoord::new(axis(q)?, axis(y.floor())?, axis(r)?))
    }
}
