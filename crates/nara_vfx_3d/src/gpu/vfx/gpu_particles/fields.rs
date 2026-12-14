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
        view: RenderLayers,
    ) -> Result<Self, WgpuRenderError> {
        let terrain = board.optional_read(WorldFieldShared::TERRAIN_HEIGHT)?.zip(
            board
                .get::<WorldTerrainHeightFieldMetadata>()
                .copied()
                .filter(|field| view.intersects(field.render_layers)),
        );
        let hydrology = board.optional_read(WorldFieldShared::HYDROLOGY)?.zip(
            board
                .get::<WorldHydrologyFieldMetadata>()
                .copied()
                .filter(|field| view.intersects(field.render_layers)),
        );
        let accumulation = board
            .optional_read(WorldFieldShared::ACCUMULATION)?
            .zip(board.get::<WorldAccumulationFieldMetadata>().copied())
            .filter(|(_, field)| view.intersects(field.render_layers));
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
