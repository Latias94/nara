//! Deterministic pure-CPU procedural 3D/2D geometry builders for Nara (ADR-011).
#![forbid(unsafe_code)]

#[derive(Debug, thiserror::Error)]
pub enum GeometryGenError {
    #[error("invalid geometry parameter: {0}")]
    InvalidParameter(&'static str),
    #[error("mesh construction failed: {0}")]
    Mesh(#[from] nara_asset::model::MeshAssetError),
    #[cfg(feature = "mesh2d")]
    #[error("2D mesh construction failed: {0}")]
    Mesh2d(#[from] nara_render_data::mesh2d::Mesh2dError),
}
