//! Signed tile storage and world geometry for Hodox movement graphs.
use glam::Vec2;
use hodox_grid::{
    GridCell, GridProjection, GridTopology, HexOffsetAdapter, StaggerAxis, StaggerParity,
    StaggeredIsoAdapter, verim::DVec2,
};
use nara_asset::{
    HexAxial, TileCoord, TileGridProjection2d, TileStaggerAxis, TileStaggerIndex, tilemap::TileRect,
};

#[must_use]
pub const fn hex_axial_to_cell(axial: HexAxial) -> GridCell {
    GridCell::axial(axial.q, axial.r)
}

#[must_use]
pub const fn cell_to_hex_axial(cell: GridCell) -> HexAxial {
    HexAxial {
        q: cell.q(),
        r: cell.r(),
    }
}

/// Maps Nara tile storage to signed Hodox cells. Integer conversions are independent
/// of tile dimensions and return `None` if the result would overflow `i32`.
pub trait TileGridProjectionExt {
    fn storage_to_logical(&self, coord: TileCoord) -> Option<GridCell>;
    fn logical_to_storage(&self, cell: GridCell) -> Option<TileCoord>;
    /// Use Nara's tile ownership for picking. The reflected diamond X axis
    /// reverses half-open edge ownership relative to Hodox. This also works
    /// for stretched hexagons, without accumulating regular-hex pitch error.
    fn world_to_logical(self, local: Vec2, tile_size: Vec2) -> Option<GridCell>;
    /// Same ownership contract, preserving precision after a world transform.
    fn world_to_logical_f64(self, local: [f64; 2], tile_size: Vec2) -> Option<GridCell>;
    /// Tight inclusive bounds, or `None` for inverted or unrepresentable rectangles.
    fn dirty_rect_to_logical_bounds(&self, rect: TileRect) -> Option<(GridCell, GridCell)>;
    /// Hex maps always use the six axial neighbors.
    fn topology(&self, diagonal: bool) -> GridTopology;
    /// Translate tilemap-local coordinates by `origin`. Hodox requires regular
    /// hexagons (relative tolerance 1e-5). For pixel-art or stretched hexes
    /// use [`TileGridProjection2d::cell_center_local`] with [`Self::world_to_logical`]
    /// or [`Self::storage_to_logical`] to retain the authored pitch at any distance.
    fn hodox_projection(&self, tile_size: Vec2, origin: DVec2) -> Option<GridProjection>;
}

enum Storage {
    Orthogonal,
    Diamond,
    Staggered(StaggeredIsoAdapter),
    Hex(HexOffsetAdapter),
}

fn storage(projection: TileGridProjection2d) -> Storage {
    let parity = |index| match index {
        TileStaggerIndex::Odd => StaggerParity::Odd,
        TileStaggerIndex::Even => StaggerParity::Even,
    };
    match projection {
        TileGridProjection2d::Orthogonal => Storage::Orthogonal,
        TileGridProjection2d::IsometricDiamond => Storage::Diamond,
        TileGridProjection2d::IsometricStaggered { axis, index } => {
            Storage::Staggered(StaggeredIsoAdapter {
                axis: match axis {
                    TileStaggerAxis::X => StaggerAxis::X,
                    TileStaggerAxis::Y => StaggerAxis::Y,
                },
                parity: parity(index),
            })
        }
        TileGridProjection2d::HexPointy { stagger_index, .. } => Storage::Hex(HexOffsetAdapter {
            axis: StaggerAxis::Y,
            parity: parity(stagger_index),
        }),
        TileGridProjection2d::HexFlat { stagger_index, .. } => Storage::Hex(HexOffsetAdapter {
            axis: StaggerAxis::X,
            parity: parity(stagger_index),
        }),
    }
}

fn regular_radius(diameter: f64, span: f64, side: f32) -> Option<f64> {
    const TOLERANCE: f64 = 1e-5;
    let radius = diameter * 0.5;
    let close = |value: f64, expected: f64| (value - expected).abs() <= TOLERANCE * expected;
    (close(span, 3.0_f64.sqrt() * radius) && (side == 0.0 || close(side.into(), radius)))
        .then_some(radius)
}

impl TileGridProjectionExt for TileGridProjection2d {
    fn storage_to_logical(&self, TileCoord { x, y }: TileCoord) -> Option<GridCell> {
        match storage(*self) {
            Storage::Orthogonal => Some(GridCell::new(x, y)),
            // Nara's +X goes down-right, opposite Hodox's +Y.
            Storage::Diamond => Some(GridCell::new(y, x.checked_neg()?)),
            Storage::Staggered(a) => a.offset_to_logical(x, y),
            Storage::Hex(a) => a.offset_to_logical(x, y),
        }
    }

    fn logical_to_storage(&self, cell: GridCell) -> Option<TileCoord> {
        let (x, y) = match storage(*self) {
            Storage::Orthogonal => (cell.x, cell.y),
            Storage::Diamond => (cell.y.checked_neg()?, cell.x),
            Storage::Staggered(a) => a.logical_to_offset(cell)?,
            Storage::Hex(a) => a.logical_to_offset(cell)?,
        };
        Some(TileCoord::new(x, y))
    }

    fn world_to_logical(self, local: Vec2, tile_size: Vec2) -> Option<GridCell> {
        self.world_to_logical_f64(local.to_array().map(f64::from), tile_size)
    }

    fn world_to_logical_f64(self, local: [f64; 2], tile_size: Vec2) -> Option<GridCell> {
        self.storage_to_logical(self.world_to_cell_local_f64(local, tile_size)?)
    }

    fn dirty_rect_to_logical_bounds(&self, rect: TileRect) -> Option<(GridCell, GridCell)> {
        let ((x0, y0), (x1, y1)) = (rect.min, rect.max);
        if x0 > x1 || y0 > y1 {
            return None;
        }
        match storage(*self) {
            Storage::Orthogonal => Some((GridCell::new(x0, y0), GridCell::new(x1, y1))),
            Storage::Diamond => Some((
                GridCell::new(y0, x1.checked_neg()?),
                GridCell::new(y1, x0.checked_neg()?),
            )),
            Storage::Staggered(a) => a.dirty_rect_to_logical_bounds(x0, y0, x1, y1),
            Storage::Hex(a) => a.dirty_rect_to_logical_bounds(x0, y0, x1, y1),
        }
    }

    fn topology(&self, diagonal: bool) -> GridTopology {
        match self {
            Self::HexPointy { .. } | Self::HexFlat { .. } => GridTopology::Hex,
            _ if diagonal => super::TOPOLOGY,
            _ => GridTopology::Square4,
        }
    }

    fn hodox_projection(&self, tile_size: Vec2, origin: DVec2) -> Option<GridProjection> {
        if !origin.is_finite() || !tile_size.is_finite() || tile_size.min_element() <= 0.0 {
            return None;
        }
        let [w, h] = tile_size.to_array().map(f64::from);
        // All adapters anchor storage zero at logical zero. Nara includes the
        // even-line stagger in its center. Hodox anchors diamonds at the bottom
        // vertex and hexagons at the center.
        let zero = self.cell_center_local(TileCoord::new(0, 0), tile_size);
        let center = DVec2::new(zero.x.into(), zero.y.into());
        Some(match self {
            Self::Orthogonal => GridProjection::Orthogonal {
                origin,
                cell_size: DVec2::new(w, h),
            },
            Self::IsometricDiamond | Self::IsometricStaggered { .. } => {
                GridProjection::IsoDiamond {
                    origin: origin + (center - DVec2::new(0.0, h * 0.5)),
                    tile_size: DVec2::new(w, h),
                }
            }
            Self::HexPointy {
                hex_side_length, ..
            } => GridProjection::HexPointy {
                origin: origin + center,
                radius: regular_radius(h, w, *hex_side_length)?,
            },
            Self::HexFlat {
                hex_side_length, ..
            } => GridProjection::HexFlat {
                origin: origin + center,
                radius: regular_radius(w, h, *hex_side_length)?,
            },
        })
    }
}

pub(super) const fn origin(p: GridProjection) -> [f64; 2] {
    let (GridProjection::Orthogonal { origin, .. }
    | GridProjection::IsoDiamond { origin, .. }
    | GridProjection::HexPointy { origin, .. }
    | GridProjection::HexFlat { origin, .. }) = p;
    [origin.x, origin.y]
}
pub(super) const fn scale(p: GridProjection) -> f32 {
    match p {
        GridProjection::Orthogonal { cell_size: s, .. }
        | GridProjection::IsoDiamond { tile_size: s, .. } => s.x as f32,
        GridProjection::HexPointy { radius, .. } | GridProjection::HexFlat { radius, .. } => {
            radius as f32
        }
    }
}
pub(super) fn center(p: GridProjection, c: GridCell) -> Vec2 {
    let v = p.cell_center(c);
    Vec2::new(v.x as f32, v.y as f32)
}
pub(super) fn validate(
    p: GridProjection,
    t: GridTopology,
    width: u32,
    height: u32,
) -> Result<(), super::GridNavError> {
    let invalid = super::GridNavError::InvalidGeometry;
    let size = match p {
        GridProjection::Orthogonal { cell_size: s, .. }
        | GridProjection::IsoDiamond { tile_size: s, .. } => Vec2::new(s.x as f32, s.y as f32),
        _ => Vec2::splat(scale(p)),
    };
    if p.validate(t).is_err() || !size.is_finite() || size.min_element() <= 0. {
        return Err(invalid);
    }
    // Check one cell at each extremum where narrowing loses the most precision.
    for x in [0, width as i32 - 1] {
        for y in [0, height as i32 - 1] {
            let (v, n) = p.cell_corners(GridCell::new(x, y));
            let mut lo = Vec2::splat(f32::INFINITY);
            let mut hi = -lo;
            for point in &v[..n] {
                let point = Vec2::new(point.x as f32, point.y as f32);
                if !point.is_finite() {
                    return Err(invalid);
                }
                lo = lo.min(point);
                hi = hi.max(point);
            }
            if !hi.cmpgt(lo).all() {
                return Err(invalid);
            }
        }
    }
    Ok(())
}

pub(super) fn at_zero(mut p: GridProjection) -> GridProjection {
    match &mut p {
        GridProjection::Orthogonal { origin, .. }
        | GridProjection::IsoDiamond { origin, .. }
        | GridProjection::HexPointy { origin, .. }
        | GridProjection::HexFlat { origin, .. } => *origin = DVec2::ZERO,
    }
    p
}
