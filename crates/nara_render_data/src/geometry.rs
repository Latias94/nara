//! Procedural triangle meshes with outward normals, tangents, and UV0.

use std::{
    collections::TryReserveError,
    f32::consts::{PI, TAU},
    sync::Arc,
};

use nara_asset::model::{MeshAsset, MeshAssetError, MeshAttributes};
use nara_core::{Vec2, Vec3, Vec4};

mod builder;
mod procedural;
mod surfaces;

pub use builder::{
    BuiltMesh3d, EllipsoidNormalProxy3d, MeshBuilder3d, NormalWeighting3d, beveled_box,
    double_sided_card, ellipsoid,
};
pub use nara_asset::model::{AuxVertexStream3d, MeshAuxVertex};
pub use procedural::{extrude, lathe, tapered_tube_along_spline, tube_along_spline};
pub use surfaces::{cone, cylinder, icosphere, quad, torus};

const MAX_PRIMITIVE_VERTICES: u64 = 262_144;

/// A box centered on the origin, with full dimensions along X, Y, and Z.
pub fn cuboid(size: Vec3) -> Result<Arc<MeshAsset>, MeshBuilderError> {
    let half = size * 0.5;
    if !half.is_finite() || half.min_element() <= 0.0 {
        return Err(MeshBuilderError::InvalidDimension("box size"));
    }
    let mut mesh = MeshBuilder::with_capacity(24, 36)?;
    for (normal, tangent) in [
        (Vec3::X, Vec3::Z),
        (Vec3::NEG_X, Vec3::NEG_Z),
        (Vec3::Y, Vec3::X),
        (Vec3::NEG_Y, Vec3::X),
        (Vec3::Z, Vec3::NEG_X),
        (Vec3::NEG_Z, Vec3::X),
    ] {
        mesh.quad(half * normal, half, normal, tangent);
    }
    mesh.finish()
}

/// A plane centered on the origin in XZ, facing `+Y`, with full X and Z lengths.
pub fn plane(size: Vec2) -> Result<Arc<MeshAsset>, MeshBuilderError> {
    let half = size * 0.5;
    if !half.is_finite() || half.min_element() <= 0.0 {
        return Err(MeshBuilderError::InvalidDimension("plane size"));
    }
    let mut mesh = MeshBuilder::with_capacity(4, 6)?;
    mesh.quad(Vec3::ZERO, Vec3::new(half.x, 0.0, half.y), Vec3::Y, Vec3::X);
    mesh.finish()
}

/// A Y-up UV sphere centered on the origin. Requires at least 3 sectors and 2 stacks.
pub fn sphere(radius: f32, sectors: u32, stacks: u32) -> Result<Arc<MeshAsset>, MeshBuilderError> {
    validate_radius(radius)?;
    if stacks < 2 {
        return Err(MeshBuilderError::TooFewSegments("sphere stacks", 2));
    }
    rounded_surface(radius, sectors, stacks, |row| {
        let t = row as f32 / stacks as f32;
        Ring {
            t,
            offset_y: 0.0,
            v: t,
        }
    })
}

/// A Y-up capsule centered on the origin. `cylinder_height` excludes the two hemispheres.
/// Zero cylinder height produces a sphere. Requires at least 3 sectors and 1 stack per cap.
pub fn capsule(
    radius: f32,
    cylinder_height: f32,
    sectors: u32,
    hemisphere_stacks: u32,
) -> Result<Arc<MeshAsset>, MeshBuilderError> {
    validate_radius(radius)?;
    let half_height = cylinder_height * 0.5;
    if cylinder_height < 0.0 || !(radius + half_height).is_finite() {
        return Err(MeshBuilderError::InvalidDimension("capsule height"));
    }
    if hemisphere_stacks == 0 {
        return Err(MeshBuilderError::TooFewSegments(
            "capsule stacks per cap",
            1,
        ));
    }
    let stacks = hemisphere_stacks
        .checked_mul(2)
        .ok_or(MeshBuilderError::TessellationLimit)?;
    if cylinder_height == 0.0 {
        return sphere(radius, sectors, stacks);
    }
    let strips = stacks + 1;
    let cap_length = std::f64::consts::PI * f64::from(radius);
    let cylinder_height = f64::from(cylinder_height);
    let total_length = cap_length + cylinder_height;
    rounded_surface(radius, sectors, strips, |row| {
        let (stack, offset_y, distance) = if row <= hemisphere_stacks {
            (row, half_height, 0.0)
        } else {
            (row - 1, -half_height, cylinder_height)
        };
        let t = stack as f32 / stacks as f32;
        let v = ((cap_length * f64::from(t) + distance) / total_length) as f32;
        Ring { t, offset_y, v }
    })
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum MeshBuilderError {
    #[error("mesh builder requires nonempty static triangle geometry")]
    UnsupportedMesh,
    #[error("invalid mesh builder input: {0}")]
    InvalidInput(&'static str),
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
    #[error(transparent)]
    Asset(#[from] MeshAssetError),
}

fn validate_radius(radius: f32) -> Result<(), MeshBuilderError> {
    if !radius.is_finite() || radius <= 0.0 {
        return Err(MeshBuilderError::InvalidDimension("radius"));
    }
    Ok(())
}

struct Ring {
    /// Fraction of the polar angle from the north to the south pole.
    t: f32,
    offset_y: f32,
    v: f32,
}

fn rounded_surface(
    radius: f32,
    sectors: u32,
    strips: u32,
    ring: impl Fn(u32) -> Ring,
) -> Result<Arc<MeshAsset>, MeshBuilderError> {
    if sectors < 3 {
        return Err(MeshBuilderError::TooFewSegments("sectors", 3));
    }
    let vertex_count = (u64::from(sectors) + 1)
        .checked_mul(u64::from(strips) + 1)
        .filter(|&count| count <= MAX_PRIMITIVE_VERTICES)
        .ok_or(MeshBuilderError::TessellationLimit)?;
    let index_count = sectors as usize * (strips as usize - 1) * 6;
    let mut mesh = MeshBuilder::with_capacity(vertex_count as usize, index_count)?;

    let row_width = sectors + 1;
    for row in 0..=strips {
        let Ring { t, offset_y, v } = ring(row);
        let (radial, up) = polar_sin_cos(t);
        for sector in 0..=sectors {
            let u = sector as f32 / sectors as f32;
            // Keep the duplicated seam positions and normals identical.
            let (sin, cos) = if sector == sectors {
                (0.0, 1.0)
            } else {
                (TAU * u).sin_cos()
            };
            let normal = Vec3::new(radial * cos, up, radial * sin);
            let position = normal * radius + Vec3::Y * offset_y;
            mesh.vertex(position, normal, Vec3::new(-sin, 0.0, cos), Vec2::new(u, v));
        }
    }

    for row in 0..strips {
        for sector in 0..sectors {
            let a = row * row_width + sector;
            let b = a + 1;
            let c = a + row_width;
            let d = c + 1;
            // Each pole has one triangle per sector and duplicated UVs.
            if row != 0 {
                mesh.indices.extend([a, b, c]);
            }
            if row + 1 != strips {
                mesh.indices.extend([b, d, c]);
            }
        }
    }
    mesh.finish()
}

fn polar_sin_cos(t: f32) -> (f32, f32) {
    if t == 0.0 {
        (0.0, 1.0)
    } else if t == 0.5 {
        (1.0, 0.0)
    } else if t == 1.0 {
        (0.0, -1.0)
    } else {
        (PI * t).sin_cos()
    }
}

struct MeshBuilder {
    positions: Vec<Vec3>,
    normals: Vec<Vec3>,
    tangents: Vec<Vec4>,
    uvs: Vec<Vec2>,
    indices: Vec<u32>,
}

impl MeshBuilder {
    fn with_capacity(vertices: usize, indices: usize) -> Result<Self, TryReserveError> {
        fn allocate<T>(capacity: usize) -> Result<Vec<T>, TryReserveError> {
            let mut values = Vec::new();
            values.try_reserve_exact(capacity)?;
            Ok(values)
        }

        Ok(Self {
            positions: allocate(vertices)?,
            normals: allocate(vertices)?,
            tangents: allocate(vertices)?,
            uvs: allocate(vertices)?,
            indices: allocate(indices)?,
        })
    }

    fn vertex(&mut self, position: Vec3, normal: Vec3, tangent: Vec3, uv: Vec2) {
        self.vertex_with_handedness(position, normal, tangent.extend(1.0), uv);
    }

    fn vertex_with_handedness(&mut self, position: Vec3, normal: Vec3, tangent: Vec4, uv: Vec2) {
        self.positions.push(position);
        self.normals.push(normal);
        self.tangents.push(tangent);
        self.uvs.push(uv);
    }

    fn quad(&mut self, center: Vec3, half: Vec3, normal: Vec3, tangent: Vec3) {
        let u = tangent * half;
        let v = normal.cross(tangent) * half;
        let first = self.positions.len() as u32;
        for (position, uv) in [
            (center - u - v, Vec2::ZERO),
            (center + u - v, Vec2::X),
            (center - u + v, Vec2::Y),
            (center + u + v, Vec2::ONE),
        ] {
            self.vertex(position, normal, tangent, uv);
        }
        self.indices
            .extend([first, first + 1, first + 2, first + 1, first + 3, first + 2]);
    }

    fn finish(self) -> Result<Arc<MeshAsset>, MeshBuilderError> {
        self.finish_with_validated_triangles(0)
    }

    // Extrusion already validates cap triangles with an exact-sign planar predicate.
    fn finish_with_validated_triangles(
        self,
        validated_prefix: usize,
    ) -> Result<Arc<MeshAsset>, MeshBuilderError> {
        for (index, triangle) in self
            .indices
            .as_chunks::<3>()
            .0
            .iter()
            .enumerate()
            .skip(validated_prefix)
        {
            let a = self.positions[triangle[0] as usize].as_dvec3();
            let b = self.positions[triangle[1] as usize].as_dvec3();
            let c = self.positions[triangle[2] as usize].as_dvec3();
            if (b - a).cross(c - a).length_squared() == 0.0 {
                return Err(MeshBuilderError::DegenerateTriangle(index));
            }
        }
        let attributes = MeshAttributes {
            normals: Some(self.normals),
            tangents: Some(self.tangents),
            tex_coords_0: Some(self.uvs),
            ..MeshAttributes::default()
        };
        Ok(Arc::new(MeshAsset::new(
            self.positions,
            self.indices,
            attributes,
        )?))
    }
}
