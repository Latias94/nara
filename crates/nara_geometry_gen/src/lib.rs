//! Deterministic pure-CPU procedural 3D/2D geometry builders for Nara (ADR-011).
#![forbid(unsafe_code)]

use std::collections::TryReserveError;

const MAX_PRIMITIVE_VERTICES: u64 = 262_144;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum GeometryGenError {
    #[error(transparent)]
    Geometry2d(#[from] nara_core::geom2d::Geom2dError),
    #[error("mesh builder requires nonempty static triangle geometry")]
    UnsupportedMesh,
    #[error("mesh builder exceeds the u32 vertex or index limit")]
    IndexLimit,
    #[error("geometry exceeds the {0} budget")]
    Capacity(&'static str),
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
    #[error(
        "assembly slot name '{0}' is already registered or conflicts with existing slot settings"
    )]
    DuplicateSlotName(String),
    #[error("assembly slot {0} is not registered")]
    UnknownSlot(u32),
    #[error("assembly socket name '{0}' is already registered")]
    DuplicateSocketName(String),
    #[error("mesh assembly contains no geometry")]
    EmptyAssembly,
    #[error("GLB export failed: {0}")]
    GlbExport(#[from] nara_asset_formats::model::GlbExportError),
    #[error("mesh construction failed: {0}")]
    Mesh(#[from] nara_asset_formats::model::MeshAssetError),
}

pub mod assembly;
pub mod builder;
pub mod ops;
pub mod primitives;
mod procedural;
pub mod profile;
pub mod scatter;
pub mod spline_terrain;
mod stock;
mod surfaces;
pub mod sweep;
mod tessellation;
mod triangle;

pub use assembly::{
    AssemblySlotDesc, AssemblySlotId, AssemblySocket3d, BuiltAssembly3d, BuiltAssemblyPart,
    MeshAssembly3d, export_assembly_to_glb, export_assembly_to_glb_default,
};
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
pub use spline_terrain::{
    BuiltSplineTerrain2d, SplineTerrainBuildConfig, TerrainCornerStyle2d, TerrainEdgeSpec2d,
    build_spline_terrain,
};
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
