//! Grid geometry in Y-up local space. Independent of terrain rules and connectivity.
use nara_core::Vec2;

pub const SYNC_CHUNK_SIDE: i32 = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TileChunkSizeError {
    #[error("tile chunk size must be positive, got {0}")]
    NonPositive(i32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TileCoord {
    pub x: i32,
    pub y: i32,
}

impl TileCoord {
    #[must_use]
    pub const fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }

    #[must_use]
    pub const fn point(self) -> (i32, i32) {
        (self.x, self.y)
    }

    #[must_use]
    pub fn chunk(self) -> TileChunkCoord {
        TileChunkCoord {
            x: self.x.div_euclid(SYNC_CHUNK_SIDE),
            y: self.y.div_euclid(SYNC_CHUNK_SIDE),
        }
    }

    pub fn chunk_with_size(self, chunk_size: i32) -> Result<TileChunkCoord, TileChunkSizeError> {
        TileChunkCoord::from_tile_coord(self, chunk_size)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TileChunkCoord {
    pub x: i32,
    pub y: i32,
}

impl TileChunkCoord {
    #[must_use]
    pub const fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }

    pub fn from_tile_coord(coord: TileCoord, chunk_size: i32) -> Result<Self, TileChunkSizeError> {
        if chunk_size <= 0 {
            return Err(TileChunkSizeError::NonPositive(chunk_size));
        }
        Ok(Self {
            x: coord.x.div_euclid(chunk_size),
            y: coord.y.div_euclid(chunk_size),
        })
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "reflect", derive(nara_reflect::SchemaValue))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum TileStaggerAxis {
    #[default]
    #[cfg_attr(feature = "reflect", schema(discriminant = 0))]
    X,
    #[cfg_attr(feature = "reflect", schema(discriminant = 1))]
    Y,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "reflect", derive(nara_reflect::SchemaValue))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum TileStaggerIndex {
    #[default]
    #[cfg_attr(feature = "reflect", schema(discriminant = 0))]
    Odd,
    #[cfg_attr(feature = "reflect", schema(discriminant = 1))]
    Even,
}

impl TileStaggerIndex {
    fn offset(self, line: i64) -> f64 {
        if (line.rem_euclid(2) == 1) == (self == Self::Odd) {
            0.5
        } else {
            0.0
        }
    }
}

/// The unshifted origin cell has its center at half the tile size. Staggered
/// lines shift in the positive direction perpendicular to their stepping axis.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "reflect", derive(nara_reflect::SchemaValue))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum TileGridProjection2d {
    #[default]
    #[cfg_attr(feature = "reflect", schema(discriminant = 0))]
    Orthogonal,
    /// +X points down-right and +Y points up-right.
    #[cfg_attr(feature = "reflect", schema(discriminant = 1))]
    IsometricDiamond,
    #[cfg_attr(feature = "reflect", schema(discriminant = 2))]
    IsometricStaggered {
        axis: TileStaggerAxis,
        index: TileStaggerIndex,
    },
    #[cfg_attr(feature = "reflect", schema(discriminant = 3))]
    HexPointy {
        stagger_index: TileStaggerIndex,
        hex_side_length: f32,
    },
    #[cfg_attr(feature = "reflect", schema(discriminant = 4))]
    HexFlat {
        stagger_index: TileStaggerIndex,
        hex_side_length: f32,
    },
}

impl TileGridProjection2d {
    // Transpose column layouts so all offset grids use the same row geometry.
    fn stagger(self, size: Vec2) -> (TileStaggerAxis, TileStaggerIndex, f64) {
        use TileStaggerAxis::{X, Y};
        let side = |length: f32, span: f32| {
            if length <= 0.0 {
                f64::from(span) * 0.5
            } else {
                f64::from(length)
            }
        };
        match self {
            Self::IsometricStaggered { axis, index } => (axis, index, 0.0),
            Self::HexPointy {
                stagger_index,
                hex_side_length,
            } => (Y, stagger_index, side(hex_side_length, size.y)),
            Self::HexFlat {
                stagger_index,
                hex_side_length,
            } => (X, stagger_index, side(hex_side_length, size.x)),
            _ => unreachable!("only offset layouts stagger"),
        }
    }

    #[must_use]
    pub fn cell_center_local(self, coord: TileCoord, tile_size: Vec2) -> Vec2 {
        let [w, h] = tile_size.to_array().map(f64::from);
        let (x, y) = (f64::from(coord.x), f64::from(coord.y));
        let (cx, cy) = match self {
            Self::Orthogonal => {
                return Vec2::new(coord.x as f32 + 0.5, coord.y as f32 + 0.5) * tile_size;
            }
            Self::IsometricDiamond => ((x + y + 1.0) * w * 0.5, (y - x + 1.0) * h * 0.5),
            _ => match self.stagger(tile_size) {
                (TileStaggerAxis::Y, index, side) => (
                    (x + 0.5 + index.offset(coord.y.into())) * w,
                    (y * (h + side) + h) * 0.5,
                ),
                (TileStaggerAxis::X, index, side) => (
                    (x * (w + side) + w) * 0.5,
                    (y + 0.5 + index.offset(coord.x.into())) * h,
                ),
            },
        };
        Vec2::new(cx as f32, cy as f32)
    }

    /// Counterclockwise footprint in local space. Only the first returned count of
    /// vertices is populated. Invalid sizes or hex sides yield an empty footprint.
    #[must_use]
    pub fn cell_corners_local(self, coord: TileCoord, tile_size: Vec2) -> ([Vec2; 6], usize) {
        let mut points = [Vec2::ZERO; 6];
        if !tile_size.is_finite() || tile_size.min_element() <= 0.0 {
            return (points, 0);
        }
        let center = self.cell_center_local(coord, tile_size);
        if !center.is_finite() {
            return (points, 0);
        }
        let half = tile_size * 0.5;
        let x = Vec2::X * half.x;
        let y = Vec2::Y * half.y;
        let rect = [-half, x - y, half, y - x];
        let corners = match self {
            Self::Orthogonal => rect,
            Self::IsometricDiamond | Self::IsometricStaggered { .. } => [-y, x, y, -x],
            Self::HexPointy { .. } | Self::HexFlat { .. } => {
                let (axis, _, side) = self.stagger(tile_size);
                let span = if axis == TileStaggerAxis::Y {
                    tile_size.y
                } else {
                    tile_size.x
                };
                if !side.is_finite() || side > f64::from(span) {
                    return (points, 0);
                }
                // Full-length sides have no caps. Omit the two collinear tips.
                if side < f64::from(span) {
                    let side = (side * 0.5) as f32;
                    let offsets = match axis {
                        TileStaggerAxis::Y => {
                            let s = Vec2::Y * side;
                            [-y, x - s, x + s, y, s - x, -x - s]
                        }
                        TileStaggerAxis::X => {
                            let s = Vec2::X * side;
                            [-y - s, s - y, x, s + y, y - s, -x]
                        }
                    };
                    return (offsets.map(|offset| center + offset), 6);
                }
                rect
            }
        };
        points[..4].copy_from_slice(&corners.map(|offset| center + offset));
        (points, 4)
    }

    #[must_use]
    pub fn world_to_cell_local(self, local: Vec2, tile_size: Vec2) -> Option<TileCoord> {
        self.world_to_cell_local_f64(local.to_array().map(f64::from), tile_size)
    }

    /// Preserves sub-cell precision after inverting a world transform in f64.
    #[must_use]
    pub fn world_to_cell_local_f64(self, [x, y]: [f64; 2], tile_size: Vec2) -> Option<TileCoord> {
        if !tile_size.is_finite()
            || tile_size.min_element() <= 0.0
            || !x.is_finite()
            || !y.is_finite()
        {
            return None;
        }
        let [w, h] = tile_size.to_array().map(f64::from);
        let (x, y) = match self {
            Self::Orthogonal => ((x / w).floor(), (y / h).floor()),
            Self::IsometricDiamond => {
                ((x / w - y / h + 0.5).floor(), (x / w + y / h - 0.5).floor())
            }
            _ => {
                let (axis, index, side) = self.stagger(tile_size);
                let columns = axis == TileStaggerAxis::X;
                let (u, v, width, height) = if columns { (y, x, h, w) } else { (x, y, w, h) };
                if !side.is_finite() || side > height {
                    return None;
                }
                let step = (height + side) * 0.5;
                let v = v - height * 0.5;
                let line = (v / step).floor();
                // Only the two bracketing rows can contain the point. In each row
                // the nearest column owns the full width at the equator. The cap
                // edge is linear, reducing to the L1 diamond test for side zero.
                let column = |row: f64| (u / width - index.offset(row as i64)).floor();
                let col = column(line);
                let du = (u - (col + 0.5 + index.offset(line as i64)) * width).abs();
                let edge = height * 0.5 - du * (height - side) / width;
                let (col, row) = if v - line * step < edge {
                    (col, line)
                } else {
                    (column(line + 1.0), line + 1.0)
                };
                if columns { (row, col) } else { (col, row) }
            }
        };
        let valid = |n: f64| (f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&n);
        (valid(x) && valid(y)).then(|| TileCoord::new(x as i32, y as i32))
    }

    /// Tight bounds of all centered sprite quads in a nonempty square chunk.
    #[must_use]
    pub fn chunk_bounds_local(
        self,
        chunk: (i32, i32),
        chunk_size: i32,
        tile_size: Vec2,
        sprite_size: Vec2,
    ) -> (Vec2, Vec2) {
        let range = |c: i32| {
            let first = i64::from(c) * i64::from(chunk_size);
            let clamp = |n: i64| n.clamp(i32::MIN.into(), i32::MAX.into()) as i32;
            (clamp(first), clamp(first + i64::from(chunk_size) - 1))
        };
        let (x0, x1) = range(chunk.0);
        let (y0, y1) = range(chunk.1);
        let center = |x, y| self.cell_center_local(TileCoord::new(x, y), tile_size);
        let mut min = center(x0, y0);
        let mut max = center(x1, y1);
        match self {
            Self::Orthogonal => (),
            Self::IsometricDiamond => {
                min.y = center(x1, y0).y;
                max.y = center(x0, y1).y;
            }
            _ if x1 > x0 && y1 > y0 => {
                // Adjacent lines cover both parities, including odd chunk sizes.
                min = min.min(center(x0 + 1, y0)).min(center(x0, y0 + 1));
                max = max.max(center(x1 - 1, y1)).max(center(x1, y1 - 1));
            }
            _ => (),
        }
        let half = sprite_size.abs() * 0.5;
        (min - half, max + half)
    }
}

/// Red Blob odd/even-r (pointy) and odd/even-q (flat) coordinates.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct HexAxial {
    pub q: i32,
    pub r: i32,
}

impl HexAxial {
    fn shift(line: i32, index: TileStaggerIndex) -> i32 {
        line.div_euclid(2)
            + if index == TileStaggerIndex::Even {
                line.rem_euclid(2)
            } else {
                0
            }
    }

    /// Non-hex projections leave the coordinate pair unchanged.
    #[must_use]
    pub fn from_offset(coord: TileCoord, projection: TileGridProjection2d) -> Self {
        let TileCoord { x, y } = coord;
        match projection {
            TileGridProjection2d::HexPointy { stagger_index, .. } => Self {
                q: x.wrapping_sub(Self::shift(y, stagger_index)),
                r: y,
            },
            TileGridProjection2d::HexFlat { stagger_index, .. } => Self {
                q: x,
                r: y.wrapping_sub(Self::shift(x, stagger_index)),
            },
            _ => Self { q: x, r: y },
        }
    }

    #[must_use]
    pub fn to_offset(self, projection: TileGridProjection2d) -> TileCoord {
        let Self { q, r } = self;
        match projection {
            TileGridProjection2d::HexPointy { stagger_index, .. } => {
                TileCoord::new(q.wrapping_add(Self::shift(r, stagger_index)), r)
            }
            TileGridProjection2d::HexFlat { stagger_index, .. } => {
                TileCoord::new(q, r.wrapping_add(Self::shift(q, stagger_index)))
            }
            _ => TileCoord::new(q, r),
        }
    }

    #[must_use]
    pub fn distance(self, other: Self) -> u32 {
        let s = |p: Self| i64::from(p.q) + i64::from(p.r);
        self.q
            .abs_diff(other.q)
            .max(self.r.abs_diff(other.r))
            .max(u32::try_from(s(self).abs_diff(s(other))).unwrap_or(u32::MAX))
    }

    #[must_use]
    pub fn neighbors(self) -> [Self; 6] {
        [(1, 0), (1, -1), (0, -1), (-1, 0), (-1, 1), (0, 1)].map(|(q, r)| Self {
            q: self.q.wrapping_add(q),
            r: self.r.wrapping_add(r),
        })
    }
}
