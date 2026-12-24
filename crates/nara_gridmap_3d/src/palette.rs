use crate::{GridMap3dError, GridOrientation};
use nara_asset::AssetProductRef;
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

#[derive(Clone, Debug, PartialEq, SchemaValue)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct GridPaletteEntry {
    pub id: u16,
    pub name: String,
    pub shape: GridBlockShape,
    pub material: Option<AssetProductRef>,
    /// Texture repeats per world unit.
    pub uv_scale: f32,
    pub solid_collider: bool,
    pub walkable_nav: bool,
    pub cast_shadow: bool,
    pub occludes_neighbors: bool,
}

impl GridPaletteEntry {
    pub fn new(id: u16, name: impl Into<String>, shape: GridBlockShape) -> Self {
        Self {
            id,
            name: name.into(),
            shape,
            material: None,
            uv_scale: 1.0,
            solid_collider: true,
            walkable_nav: true,
            cast_shadow: true,
            occludes_neighbors: true,
        }
    }

    pub fn validate(&self) -> Result<(), GridMap3dError> {
        let valid = match self.shape {
            GridBlockShape::Slab { height: h } | GridBlockShape::BridgeDeck { thickness: h } => {
                h > 0.0 && h <= 1.0
            }
            GridBlockShape::Stairs { steps } => steps > 0,
            _ => true,
        };
        if !valid || !self.uv_scale.is_finite() || self.uv_scale <= 0.0 {
            return Err(GridMap3dError::InvalidEntry(self.id));
        }
        Ok(())
    }

    pub(crate) fn occluder(&self) -> bool {
        self.shape == GridBlockShape::Solid && self.occludes_neighbors
    }

    pub(crate) fn hash_into(&self, h: &mut blake3::Hasher) {
        use GridBlockShape::*;
        h.update(&self.id.to_le_bytes());
        h.update(&(self.name.len() as u64).to_le_bytes());
        h.update(self.name.as_bytes());
        let (tag, parameter) = match self.shape {
            Solid => (0, 0),
            Slab { height } => (1, height.to_bits()),
            Slope => (2, 0),
            Stairs { steps } => (3, u32::from(steps)),
            BridgeDeck { thickness } => (4, thickness.to_bits()),
            CornerInner => (5, 0),
            CornerOuter => (6, 0),
        };
        h.update(&[tag]);
        h.update(&parameter.to_le_bytes());
        h.update(&self.material.map_or([0; 32], |m| m.to_bytes()));
        h.update(&self.uv_scale.to_le_bytes());
        h.update(&[
            self.solid_collider as u8,
            self.walkable_nav as u8,
            self.cast_shadow as u8,
            self.occludes_neighbors as u8,
        ]);
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct GridCellPalette(BTreeMap<u16, GridPaletteEntry>);

impl GridCellPalette {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn insert(&mut self, entry: GridPaletteEntry) -> Result<(), GridMap3dError> {
        entry.validate()?;
        if self.0.contains_key(&entry.id) {
            return Err(GridMap3dError::DuplicateEntry(entry.id));
        }
        self.0.insert(entry.id, entry);
        Ok(())
    }
    pub fn get(&self, id: u16) -> Option<&GridPaletteEntry> {
        self.0.get(&id)
    }
    pub fn iter(&self) -> impl ExactSizeIterator<Item = &GridPaletteEntry> {
        self.0.values()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, SchemaValue)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct GridCellValue {
    pub palette_id: u16,
    pub orientation: GridOrientation,
    pub layer: u8,
}

impl GridCellValue {
    pub const fn new(palette_id: u16) -> Self {
        Self {
            palette_id,
            orientation: GridOrientation::Rot0,
            layer: 0,
        }
    }
}
