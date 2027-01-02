use crate::*;
use nara_asset::AssetProductRef;
use nara_core::Vec3;
use nara_reflect::SchemaValue;
use std::collections::BTreeMap;

/// Heights and thicknesses are fractions of a cell. Slopes rise toward +Z.
/// Inner and outer corners use max(x,z) and min(x,z) respectively.
#[derive(Clone, Copy, Debug, Default, PartialEq, SchemaValue)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum GridBlockShape {
    #[default]
    #[schema(discriminant = 0)]
    Solid,
    #[schema(discriminant = 1)]
    Slab { height: f32 },
    #[schema(discriminant = 2)]
    Slope,
    #[schema(discriminant = 3)]
    Stairs { steps: u8 },
    #[schema(discriminant = 4)]
    BridgeDeck { thickness: f32 },
    #[schema(discriminant = 5)]
    CornerInner,
    #[schema(discriminant = 6)]
    CornerOuter,
}

impl GridBlockShape {
    /// Visual envelopes must have distinct f32 planes. Collider thickness is
    /// checked separately, in metres, after orientation and scaling.
    pub(crate) fn representable(self, t: GridTopology) -> bool {
        match self {
            Self::Solid => true,
            Self::Slab { height } => height > 0. && height <= 1.,
            Self::BridgeDeck { thickness } => thickness <= 1. && 1. - thickness < 1.,
            Self::Stairs { steps } => steps > 0,
            Self::Slope | Self::CornerInner | Self::CornerOuter => !t.is_hex(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GridMaterialSlotId(pub u16);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FaceMaterialSlots {
    pub top: GridMaterialSlotId,
    pub bottom: GridMaterialSlotId,
    pub pos_x: GridMaterialSlotId,
    pub neg_x: GridMaterialSlotId,
    pub pos_z: GridMaterialSlotId,
    pub neg_z: GridMaterialSlotId,
}
impl FaceMaterialSlots {
    pub const fn all(id: GridMaterialSlotId) -> Self {
        Self::top_side_bottom(id, id, id)
    }
    pub const fn top_side_bottom(
        top: GridMaterialSlotId,
        side: GridMaterialSlotId,
        bottom: GridMaterialSlotId,
    ) -> Self {
        Self {
            top,
            bottom,
            pos_x: side,
            neg_x: side,
            pos_z: side,
            neg_z: side,
        }
    }
    pub fn for_face(self, f: CubeFace) -> GridMaterialSlotId {
        [
            self.pos_x,
            self.neg_x,
            self.top,
            self.bottom,
            self.pos_z,
            self.neg_z,
        ][f as usize]
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct GridMaterialBinding {
    pub slot: GridMaterialSlotId,
    pub material: Option<AssetProductRef>,
    pub cast_shadow: bool,
    pub vertex_alpha_as_ao: bool,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum VisualRepr {
    ProceduralBlock {
        shape: GridBlockShape,
        faces: FaceMaterialSlots,
        uv_scale: f32,
    },
    KitMesh {
        mesh: AssetProductRef,
        pivot_offset: Vec3,
        visual_bounds_overshoot: Vec3,
        double_sided: bool,
    },
    AutoTileLogical {
        ruleset_id: u16,
        fallback_shape: GridBlockShape,
        faces: FaceMaterialSlots,
        uv_scale: f32,
    },
}
impl VisualRepr {
    pub fn block(self) -> Option<(GridBlockShape, FaceMaterialSlots, f32)> {
        match self {
            Self::KitMesh { .. } => None,
            Self::ProceduralBlock {
                shape,
                faces,
                uv_scale,
            }
            | Self::AutoTileLogical {
                fallback_shape: shape,
                faces,
                uv_scale,
                ..
            } => Some((shape, faces, uv_scale)),
        }
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, SchemaValue)]
pub enum GridCoverClass {
    #[default]
    #[schema(discriminant = 0)]
    None,
    #[schema(discriminant = 1)]
    Half,
    #[schema(discriminant = 2)]
    Full,
}
#[derive(Clone, Debug, PartialEq)]
pub struct GridPaletteEntry {
    pub id: PaletteId,
    pub name: String,
    pub footprint: [u8; 3],
    pub visual: VisualRepr,
    pub occlusion: PieceOcclusionProfile,
    pub solid_collider: bool,
    pub walkable_nav: bool,
    pub cast_shadow: bool,
    pub blocks_los: bool,
    pub nav_cover: GridCoverClass,
}
impl GridPaletteEntry {
    pub fn new(id: PaletteId, name: impl Into<String>, shape: GridBlockShape) -> Self {
        Self {
            id,
            name: name.into(),
            footprint: [1; 3],
            visual: VisualRepr::ProceduralBlock {
                shape,
                faces: FaceMaterialSlots::all(GridMaterialSlotId(id.get())),
                uv_scale: 1.,
            },
            occlusion: Default::default(),
            solid_collider: true,
            walkable_nav: true,
            cast_shadow: true,
            blocks_los: true,
            nav_cover: GridCoverClass::Full,
        }
    }
    pub fn validate(&self, t: GridTopology) -> Result<(), GridMap3dError> {
        self.validated_kit_span(t).map(|_| ())
    }
    fn validated_kit_span(&self, t: GridTopology) -> Result<[i32; 2], GridMap3dError> {
        let bad = || GridMap3dError::InvalidEntry(self.id.get());
        if self.footprint.iter().any(|d| !(1..=16).contains(d))
            || self.occlusion.0.iter().any(|(p, m)| {
                p.iter().zip(self.footprint).any(|(&x, n)| x >= n)
                    || (t != GridTopology::Cube
                        && m[6..]
                            .iter()
                            .any(|v| (v.coverage_out | v.occlusion_in) > 63))
            })
        {
            return Err(bad());
        }
        if let Some((shape, _, uv)) = self.visual.block()
            && (!shape.representable(t)
                || uv <= 0.
                || !uv.is_finite()
                || matches!(self.visual, VisualRepr::AutoTileLogical { .. })
                    && self.footprint != [1; 3])
        {
            return Err(bad());
        }
        if let VisualRepr::KitMesh {
            pivot_offset,
            visual_bounds_overshoot,
            ..
        } = self.visual
            && (!pivot_offset.is_finite()
                || !visual_bounds_overshoot.is_finite()
                || visual_bounds_overshoot.min_element() < 0.)
        {
            return Err(bad());
        }
        let mut span = [0i32; 2];
        // Linear extrema are attained at corners, including axial q+r.
        if self.footprint != [1; 3] {
            for r in GridOrientation::all(t) {
                for mask in 0..8 {
                    let corner = std::array::from_fn(|i| {
                        if mask & (1 << i) == 0 {
                            0
                        } else {
                            i32::from(self.footprint[i]) - 1
                        }
                    });
                    let d = r.transform_offset(t, corner).ok_or_else(bad)?;
                    if self.visual.block().is_none() {
                        span[0] = span[0].min(d[1]);
                        span[1] = span[1].max(d[1]);
                    }
                    if d.iter().any(|v| !(-16..=15).contains(&-v)) {
                        return Err(bad());
                    }
                }
            }
        }
        debug_assert_eq!(span, self.kit_y_span(t));
        Ok(span)
    }
    pub(crate) fn kit_y_span(&self, t: GridTopology) -> [i32; 2] {
        if self.visual.block().is_some() || self.footprint == [1; 3] {
            return [0, 0];
        }
        let max_dim = if t == GridTopology::Cube {
            self.footprint.into_iter().max().unwrap_or(1)
        } else {
            self.footprint[1]
        };
        let reach = i32::from(max_dim) - 1;
        [-reach, reach]
    }
    pub(crate) fn offsets(&self) -> impl Iterator<Item = [i32; 3]> + use<> {
        let [x, y, z] = self.footprint.map(i32::from);
        GridCellCoord::default()
            .through(GridCellCoord::new(x - 1, y - 1, z - 1))
            .map(GridCellCoord::array)
    }
}
#[derive(Clone, Debug, Default, PartialEq)]
/// Entry and material identities are independent. Unbound logical slots may be
/// filled by a runtime host and retain their identity in baked submeshes.
pub struct GridCellPalette {
    entries: BTreeMap<PaletteId, GridPaletteEntry>,
    bindings: BTreeMap<GridMaterialSlotId, GridMaterialBinding>,
    topology: GridTopology,
    pub(crate) has_logical_tiles: bool,
    pub(crate) kit_y_offsets: [i32; 2],
}
impl GridCellPalette {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn for_topology(topology: GridTopology) -> Self {
        Self {
            topology,
            ..Self::default()
        }
    }
    pub(crate) fn topology(&self) -> GridTopology {
        self.topology
    }
    pub(crate) fn validate_for(&mut self, t: GridTopology) -> Result<(), GridMap3dError> {
        let mut offsets = [0i32; 2];
        for e in self.iter() {
            let [lo, hi] = e.validated_kit_span(t)?;
            offsets = [offsets[0].min(lo), offsets[1].max(hi)];
        }
        self.kit_y_offsets = offsets;
        self.topology = t;
        Ok(())
    }
    pub fn insert(&mut self, e: GridPaletteEntry) -> Result<(), GridMap3dError> {
        let [lo, hi] = e.validated_kit_span(self.topology)?;
        if self.entries.contains_key(&e.id) {
            return Err(GridMap3dError::DuplicateEntry(e.id.get()));
        }
        self.kit_y_offsets[0] = self.kit_y_offsets[0].min(lo);
        self.kit_y_offsets[1] = self.kit_y_offsets[1].max(hi);
        self.has_logical_tiles |= matches!(e.visual, VisualRepr::AutoTileLogical { .. });
        self.entries.insert(e.id, e);
        Ok(())
    }
    pub(crate) fn insert_validated(&mut self, e: GridPaletteEntry) {
        debug_assert!(e.validate(self.topology).is_ok());
        debug_assert!(!self.entries.contains_key(&e.id));
        let [lo, hi] = e.kit_y_span(self.topology);
        self.kit_y_offsets[0] = self.kit_y_offsets[0].min(lo);
        self.kit_y_offsets[1] = self.kit_y_offsets[1].max(hi);
        self.has_logical_tiles |= matches!(e.visual, VisualRepr::AutoTileLogical { .. });
        self.entries.insert(e.id, e);
    }
    pub fn get(&self, id: PaletteId) -> Option<&GridPaletteEntry> {
        self.entries.get(&id)
    }
    pub fn iter(&self) -> impl ExactSizeIterator<Item = &GridPaletteEntry> {
        self.entries.values()
    }
    pub fn bind(&mut self, b: GridMaterialBinding) -> Option<GridMaterialBinding> {
        self.bindings.insert(b.slot, b)
    }
    pub fn bindings(&self) -> impl ExactSizeIterator<Item = &GridMaterialBinding> {
        self.bindings.values()
    }
    pub fn binding(&self, slot: GridMaterialSlotId) -> GridMaterialBinding {
        self.bindings
            .get(&slot)
            .copied()
            .unwrap_or(GridMaterialBinding {
                slot,
                material: None,
                cast_shadow: true,
                vertex_alpha_as_ao: false,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_asset::AssetProductRef;

    #[test]
    fn insert_validated_matches_insert_across_topologies_and_footprints() {
        let mesh = AssetProductRef::from_bytes([5; 32]).unwrap();
        let topologies = [
            GridTopology::Cube,
            GridTopology::HexPointyPrism,
            GridTopology::HexFlatPrism,
        ];
        let footprints = [[1, 1, 1], [3, 1, 1], [1, 5, 1], [2, 3, 7], [12, 2, 1]];
        for t in topologies {
            let mut checked = GridCellPalette::for_topology(t);
            let mut fast = GridCellPalette::for_topology(t);
            let mut next_id = 1u16;

            let solid = GridPaletteEntry::new(
                PaletteId::new(next_id).unwrap(),
                "solid",
                GridBlockShape::Solid,
            );
            next_id += 1;
            checked.insert(solid.clone()).unwrap();
            fast.insert_validated(solid);
            assert_eq!(fast, checked);

            let mut logical = GridPaletteEntry::new(
                PaletteId::new(next_id).unwrap(),
                "logical",
                GridBlockShape::Solid,
            );
            next_id += 1;
            logical.visual = VisualRepr::AutoTileLogical {
                ruleset_id: 1,
                fallback_shape: GridBlockShape::Solid,
                faces: FaceMaterialSlots::all(GridMaterialSlotId(1)),
                uv_scale: 1.,
            };
            checked.insert(logical.clone()).unwrap();
            fast.insert_validated(logical);
            assert_eq!(fast, checked);
            assert!(fast.has_logical_tiles);

            for fp in footprints {
                let mut kit = GridPaletteEntry::new(
                    PaletteId::new(next_id).unwrap(),
                    "kit",
                    GridBlockShape::Solid,
                );
                next_id += 1;
                kit.footprint = fp;
                kit.visual = VisualRepr::KitMesh {
                    mesh,
                    pivot_offset: Vec3::ZERO,
                    visual_bounds_overshoot: Vec3::ZERO,
                    double_sided: false,
                };
                if checked.insert(kit.clone()).is_ok() {
                    fast.insert_validated(kit);
                    assert_eq!(fast, checked, "topology={t:?} footprint={fp:?}");
                }
            }
        }
    }
}
