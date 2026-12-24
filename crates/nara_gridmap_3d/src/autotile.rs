use crate::{
    GridBlockShape, GridCellCoord, GridCellValue, GridFace, GridMap3d, GridMap3dPatch,
    GridOrientation,
};
use GridFace::{NegX, NegY, NegZ, PosX, PosY, PosZ};

/// Cardinal cells follow GridFace::ALL. Horizontal pairs and elevated neighbors
/// follow GridOrientation::ALL, starting at (+Z,+X) and +Z respectively.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GridAutoTileNeighborhood {
    pub faces: [Option<GridCellValue>; 6],
    pub diagonals: [Option<GridCellValue>; 4],
    pub elevated: [Option<GridCellValue>; 4],
}
impl GridAutoTileNeighborhood {
    pub fn capture(map: &GridMap3d, coord: GridCellCoord) -> Self {
        let pair = |a, b| map.cell(coord.neighbor(a)?.neighbor(b)?);
        Self {
            faces: GridFace::ALL.map(|f| map.cell(coord.neighbor(f)?)),
            diagonals: GridOrientation::ALL.map(|r| pair(r.rotate_face(PosZ), r.rotate_face(PosX))),
            elevated: GridOrientation::ALL.map(|r| pair(r.rotate_face(PosZ), PosY)),
        }
    }
    pub fn face(&self, face: GridFace) -> Option<GridCellValue> {
        self.faces[face as usize]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GridAutoTilePattern {
    Cliff,
    InnerCorner,
    OuterCorner,
    Slope,
    Stairs,
    BridgeDeck,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridAutoTileRule {
    pub pattern: GridAutoTilePattern,
    pub palette_id: u16,
    /// Restrict replacement to an authored source tile.
    pub source: Option<u16>,
}
impl GridAutoTileRule {
    pub const fn new(pattern: GridAutoTilePattern, palette_id: u16) -> Self {
        Self {
            pattern,
            palette_id,
            source: None,
        }
    }
    pub const fn cliff(id: u16) -> Self {
        Self::new(GridAutoTilePattern::Cliff, id)
    }
    pub const fn inner_corner(id: u16) -> Self {
        Self::new(GridAutoTilePattern::InnerCorner, id)
    }
    pub const fn outer_corner(id: u16) -> Self {
        Self::new(GridAutoTilePattern::OuterCorner, id)
    }
    pub const fn slope(id: u16) -> Self {
        Self::new(GridAutoTilePattern::Slope, id)
    }
    pub const fn stairs(id: u16) -> Self {
        Self::new(GridAutoTilePattern::Stairs, id)
    }
    pub const fn bridge_deck(id: u16) -> Self {
        Self::new(GridAutoTilePattern::BridgeDeck, id)
    }
    #[must_use]
    pub const fn from_palette(mut self, source: u16) -> Self {
        self.source = Some(source);
        self
    }
}

/// First matching rule wins. Within a rule ties use Rot0, Rot90, Rot180, Rot270.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GridAutoTileRuleSet {
    pub rules: Vec<GridAutoTileRule>,
}
impl GridAutoTileRuleSet {
    pub fn new(rules: impl IntoIterator<Item = GridAutoTileRule>) -> Self {
        Self {
            rules: rules.into_iter().collect(),
        }
    }
}

/// Returns a replacement for an occupied cell, or None when no rule matches.
/// Inner corners point at a missing diagonal. Outer corners rise toward both supports.
pub fn resolve_autotile_cell(
    map: &GridMap3d,
    coord: GridCellCoord,
    rules: &GridAutoTileRuleSet,
) -> Option<GridCellValue> {
    let cell = map.cell(coord)?;
    let n = GridAutoTileNeighborhood::capture(map, coord);
    let shape = |value: Option<GridCellValue>| Some(map.palette().get(value?.palette_id)?.shape);
    let supports = |face| {
        matches!(
            shape(n.face(face)),
            Some(GridBlockShape::Solid | GridBlockShape::BridgeDeck { .. })
        )
    };
    for rule in &rules.rules {
        if rule.source.is_some_and(|id| id != cell.palette_id) {
            continue;
        }
        for orientation in GridOrientation::ALL {
            let side = |face| orientation.rotate_face(face);
            let front = side(PosZ);
            let right = side(PosX);
            let i = orientation as usize;
            use GridAutoTilePattern::*;
            let matches = match rule.pattern {
                Cliff => {
                    n.face(front).is_none()
                        && coord
                            .neighbor(front)
                            .and_then(|q| q.neighbor(NegY))
                            .and_then(|q| map.cell(q))
                            .is_none()
                }
                InnerCorner => supports(front) && supports(right) && n.diagonals[i].is_none(),
                OuterCorner => {
                    supports(front)
                        && supports(right)
                        && n.face(side(NegZ)).is_none()
                        && n.face(side(NegX)).is_none()
                }
                Slope | Stairs => shape(n.elevated[i]) == Some(GridBlockShape::Solid),
                BridgeDeck => n.face(NegY).is_none() && supports(front) && supports(side(NegZ)),
            };
            if matches {
                return Some(GridCellValue {
                    palette_id: rule.palette_id,
                    orientation,
                    layer: cell.layer,
                });
            }
        }
    }
    None
}

/// Resolve the entire inclusive region against one snapshot. Commit the returned patch
/// with GridMap3dPatch::apply so undo captures one editor operation.
pub fn apply_autotile_region(
    map: &GridMap3d,
    min: GridCellCoord,
    max: GridCellCoord,
    rules: &GridAutoTileRuleSet,
) -> GridMap3dPatch {
    let mut patch = GridMap3dPatch::new();
    for coord in map.cells_in_box(min, max) {
        if let Some(value) = resolve_autotile_cell(map, coord, rules) {
            patch.set_cell(map, coord, value);
        }
    }
    patch
}
