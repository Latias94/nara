use nara_render_3d::{
    ViewBlackboard, WorldAccumulationFieldMetadata, WorldFieldBounds3d, WorldFieldShared,
    WorldHydrologyFieldMetadata, WorldTerrainHeightFieldMetadata,
};
use nara_render_core::gpu::{GpuAllocationId, WgpuRenderError};
use nara_render_data::RenderLayers;

pub(super) type FieldTexture<'a> = (&'a wgpu::TextureView, GpuAllocationId);

pub(super) struct Fields<'a> {
    pub terrain: Option<(FieldTexture<'a>, WorldTerrainHeightFieldMetadata)>,
    pub hydrology: Option<(FieldTexture<'a>, WorldHydrologyFieldMetadata)>,
    pub accumulation: Option<(FieldTexture<'a>, WorldAccumulationFieldMetadata)>,
}

impl<'a> Fields<'a> {
    pub fn read(
        board: &ViewBlackboard<'a, '_>,
        entity: nara_ecs::Entity,
        layers: RenderLayers,
    ) -> Result<Self, WgpuRenderError> {
        let terrain = board.simulation_field(WorldFieldShared::TERRAIN_HEIGHT, entity, layers)?;
        let hydrology = board.simulation_field(WorldFieldShared::HYDROLOGY, entity, layers)?;
        let accumulation =
            board.simulation_field(WorldFieldShared::ACCUMULATION, entity, layers)?;
        Ok(Self {
            terrain,
            hydrology,
            accumulation,
        })
    }
}

pub(super) fn uv_bounds(bounds: WorldFieldBounds3d, origin: [f64; 3]) -> [f32; 4] {
    let uv = bounds.camera_relative_uv_params(origin);
    if uv.iter().all(|value| value.is_finite()) && uv[2] > 0.0 && uv[3] > 0.0 {
        uv
    } else {
        [0.0; 4]
    }
}
