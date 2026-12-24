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

impl GridChunkCoord {
    pub const fn new(x: i32, y: i32, z: i32) -> Self {
        Self { x, y, z }
    }
}

impl GridCellCoord {
    pub const fn new(x: i32, y: i32, z: i32) -> Self {
        Self { x, y, z }
    }

    /// Returns None outside the signed coordinate domain. Such neighbors are air.
    pub fn neighbor(self, face: GridFace) -> Option<Self> {
        use GridFace::*;
        let mut p = self;
        match face {
            PosX => p.x = p.x.checked_add(1)?,
            NegX => p.x = p.x.checked_sub(1)?,
            PosY => p.y = p.y.checked_add(1)?,
            NegY => p.y = p.y.checked_sub(1)?,
            PosZ => p.z = p.z.checked_add(1)?,
            NegZ => p.z = p.z.checked_sub(1)?,
        }
        Some(p)
    }

    /// Uses Euclidean division. A zero size is treated as one for standalone queries.
    pub fn chunk_coord(self, chunk_size: u32) -> GridChunkCoord {
        let divide = |c: i32| i64::from(c).div_euclid(i64::from(chunk_size.max(1))) as i32;
        GridChunkCoord::new(divide(self.x), divide(self.y), divide(self.z))
    }

    pub(crate) fn inside(self, min: Self, max: Self) -> bool {
        (min.x..=max.x).contains(&self.x)
            && (min.y..=max.y).contains(&self.y)
            && (min.z..=max.z).contains(&self.z)
    }

    pub(crate) fn through(self, other: Self) -> impl Iterator<Item = Self> {
        (self.x..=other.x).flat_map(move |x| {
            (self.y..=other.y)
                .flat_map(move |y| (self.z..=other.z).map(move |z| Self::new(x, y, z)))
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, SchemaValue)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum GridFace {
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

impl GridFace {
    pub const ALL: [Self; 6] = [
        Self::PosX,
        Self::NegX,
        Self::PosY,
        Self::NegY,
        Self::PosZ,
        Self::NegZ,
    ];
}

/// Right-handed quarter turns about +Y. The unrotated forward direction is +Z.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, SchemaValue)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum GridOrientation {
    #[default]
    #[schema(discriminant = 0)]
    Rot0,
    #[schema(discriminant = 1)]
    Rot90,
    #[schema(discriminant = 2)]
    Rot180,
    #[schema(discriminant = 3)]
    Rot270,
}

impl GridOrientation {
    pub const ALL: [Self; 4] = [Self::Rot0, Self::Rot90, Self::Rot180, Self::Rot270];

    pub fn rotate_face(self, face: GridFace) -> GridFace {
        use GridFace::*;
        let i = match face {
            PosZ => 0,
            PosX => 1,
            NegZ => 2,
            NegX => 3,
            _ => return face,
        };
        [PosZ, PosX, NegZ, NegX][(i + self as usize) % 4]
    }

    /// Rotate a normalized position around the cell center, before applying cell scale.
    pub fn rotate_point(self, p: Vec3) -> Vec3 {
        match self {
            Self::Rot0 => p,
            Self::Rot90 => Vec3::new(p.z, p.y, 1.0 - p.x),
            Self::Rot180 => Vec3::new(1.0 - p.x, p.y, 1.0 - p.z),
            Self::Rot270 => Vec3::new(1.0 - p.z, p.y, p.x),
        }
    }
}
