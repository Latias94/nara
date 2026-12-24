//! Deterministic pure-CPU procedural 3D/2D geometry builders for Nara (ADR-011).
#![forbid(unsafe_code)]

#[derive(Debug, thiserror::Error)]
pub enum GeometryGenError {
    #[error("invalid geometry parameter: {0}")]
    InvalidParameter(&'static str),
    #[error("mesh construction failed: {0}")]
    Mesh(#[from] nara_asset_formats::model::MeshAssetError),
    #[cfg(feature = "mesh2d")]
    #[error("2D mesh construction failed: {0}")]
    Mesh2d(#[from] nara_render_data::mesh2d::Mesh2dError),
}

pub mod builder;
pub mod ops;
pub mod primitives;
pub mod profile;
pub mod scatter;
pub mod sweep;

pub use builder::{MAX_INDICES, MAX_VERTICES, MeshBuilder3d, Vertex3d};
pub use ops::{UvProjection, deform_positions, uv_project};
pub use primitives::{beam_between, cylinder_between, parametric_grid};
pub use profile::Profile2d;
pub use scatter::{ScatterFilter, SurfaceSample, scatter_on_surface};
pub use sweep::{
    extrude_profile, lathe_profile, ribbon_along_points, ribbon_along_spline, sweep_profile,
};

use GeometryGenError::InvalidParameter as Invalid;
type Result<T> = std::result::Result<T, GeometryGenError>;

fn positive(x: f32) -> Result<()> {
    if x.is_finite() && x > 0.0 {
        Ok(())
    } else {
        Err(Invalid("expected a finite positive dimension"))
    }
}
