use crate::{
    GridCellCoord, GridCellPalette, GridCellValue, GridMap3d, GridMap3dError, GridPaletteEntry,
};
use nara_app::{
    App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId, RollbackCompatibility,
};
use nara_core::Vec3;
use nara_reflect::{
    ComponentCodecError, ComponentValue, ComponentValueRef, PostcardLimits, PostcardReference,
    Schema, SchemaValue, TypeSchema,
};

pub const GRIDMAP_3D_PLUGIN_ID: PluginId = PluginId::new("nara.gridmap3d");

#[derive(Clone, Copy, Debug, Default)]
pub struct GridMap3dPlugin;

impl Plugin for GridMap3dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(GRIDMAP_3D_PLUGIN_ID, PluginCategory::Runtime)
                .with_rollback_compatibility(RollbackCompatibility::Deterministic);
        &DECLARATION
    }
    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        nara_scene::register_builtin_scene_component::<GridMap3d>(app).map_err(|error| {
            PluginError::SetupFailed {
                plugin: GRIDMAP_3D_PLUGIN_ID,
                message: error.to_string(),
            }
        })
    }
    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        self.build(app)
    }
}

// The schema supports lists of typed records, while map keys must be strings.
// Keep integer identities lossless and rebuild the spatial index on load.
#[derive(Clone, SchemaValue)]
struct CellRow {
    coord: GridCellCoord,
    value: GridCellValue,
}

#[derive(Schema)]
#[schema(
    id = "nara.GridMap3d",
    version = 1,
    group = "Level",
    default,
    authoring_initial
)]
struct GridRecord {
    cell_size: Vec3,
    #[schema(range=1..=64)]
    chunk_size: u32,
    palette: Vec<GridPaletteEntry>,
    cells: Vec<CellRow>,
}

impl Default for GridRecord {
    fn default() -> Self {
        Self::from(&GridMap3d::default())
    }
}
impl From<&GridMap3d> for GridRecord {
    fn from(map: &GridMap3d) -> Self {
        Self {
            cell_size: map.cell_size(),
            chunk_size: map.chunk_size(),
            palette: map.palette().iter().cloned().collect(),
            cells: map
                .cells()
                .iter()
                .map(|(&coord, &value)| CellRow { coord, value })
                .collect(),
        }
    }
}
impl GridRecord {
    fn into_map(self) -> Result<GridMap3d, ComponentCodecError> {
        let codec = |e: GridMap3dError| ComponentCodecError::Message(e.to_string());
        let mut palette = GridCellPalette::new();
        for entry in self.palette {
            palette.insert(entry).map_err(codec)?;
        }
        let mut map = GridMap3d::new(self.cell_size, self.chunk_size, palette).map_err(codec)?;
        for CellRow { coord, value } in self.cells {
            if map.cell(coord).is_some() {
                return Err(ComponentCodecError::invalid_field(
                    "cells",
                    "unique coordinates",
                ));
            }
            if map.palette().get(value.palette_id).is_none() {
                return Err(codec(GridMap3dError::UnknownEntry(value.palette_id)));
            }
            map.write(coord, Some(value));
        }
        Ok(map)
    }
}
impl Schema for GridMap3d {
    const COMPONENT_ID: &'static str = GridRecord::COMPONENT_ID;
    fn type_schema() -> Result<TypeSchema, ComponentCodecError> {
        GridRecord::type_schema()
    }
    fn decode_component(value: ComponentValueRef<'_>) -> Result<Self, ComponentCodecError> {
        GridRecord::decode_component(value)?.into_map()
    }
    fn encode_component(&self) -> Result<ComponentValue, ComponentCodecError> {
        GridRecord::from(self).encode_component()
    }
    fn encode_postcard(&self) -> Result<Vec<u8>, ComponentCodecError> {
        self.encode_postcard_with_limits(PostcardLimits::default())
    }
    fn decode_postcard(bytes: &[u8]) -> Result<Self, ComponentCodecError> {
        Self::decode_postcard_with_limits(bytes, PostcardLimits::default())
    }
    fn encode_postcard_with_limits(
        &self,
        limits: PostcardLimits,
    ) -> Result<Vec<u8>, ComponentCodecError> {
        GridRecord::from(self).encode_postcard_with_limits(limits)
    }
    fn decode_postcard_with_limits(
        bytes: &[u8],
        limits: PostcardLimits,
    ) -> Result<Self, ComponentCodecError> {
        GridRecord::decode_postcard_with_limits(bytes, limits)?.into_map()
    }
    fn visit_postcard_references(
        &self,
        visit: &mut dyn FnMut(PostcardReference),
    ) -> Result<(), ComponentCodecError> {
        use nara_reflect::PostcardField;
        for entry in self.palette().iter() {
            entry.visit_references(visit)?;
        }
        Ok(())
    }
}
