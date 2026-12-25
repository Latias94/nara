//! Deterministic pure-CPU procedural 3D/2D geometry builders for Nara (ADR-011).
#![forbid(unsafe_code)]

use std::collections::TryReserveError;

const MAX_PRIMITIVE_VERTICES: u64 = 262_144;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum GeometryGenError {
    #[error("mesh builder requires nonempty static triangle geometry")]
    UnsupportedMesh,
    #[error("mesh builder exceeds the u32 vertex or index limit")]
    IndexLimit,
    #[error("invalid primitive dimension: {0}")]
    InvalidDimension(&'static str),
    #[error("primitive {0} requires at least {1} segments")]
    TooFewSegments(&'static str, u32),
    #[error("primitive tessellation exceeds the {MAX_PRIMITIVE_VERTICES}-vertex or work limit")]
    TessellationLimit,
    #[error("triangle {0} has zero area")]
    DegenerateTriangle(usize),
    #[error("invalid lathe profile: {0}")]
    InvalidProfile(&'static str),
    #[error("invalid extrusion polygon: {0}")]
    InvalidPolygon(&'static str),
    #[error("extrusion polygon intersects itself")]
    SelfIntersectingPolygon,
    #[error("could not allocate mesh data: {0}")]
    Allocation(#[from] TryReserveError),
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
mod procedural;
pub mod profile;
pub mod scatter;
mod stock;
mod surfaces;
pub mod sweep;

pub use builder::{
    BuiltMesh3d, EllipsoidNormalProxy3d, MAX_INDICES, MAX_VERTICES, MeshBuilder3d,
    NormalWeighting3d, Vertex3d, beveled_box, double_sided_card, ellipsoid,
};
pub use nara_asset_formats::model::{AuxVertexStream3d, MeshAuxVertex};
pub use ops::{UvProjection, deform_positions, uv_project};
pub use primitives::{beam_between, cylinder_between, parametric_grid};
pub use procedural::{extrude, lathe, tapered_tube_along_spline, tube_along_spline};
pub use profile::Profile2d;
pub use scatter::{ScatterFilter, SurfaceSample, scatter_on_surface};
pub use stock::{capsule, cuboid, plane, sphere};
pub use surfaces::{cone, cylinder, icosphere, quad, torus};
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
