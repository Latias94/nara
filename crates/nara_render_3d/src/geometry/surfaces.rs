use std::{f32::consts::TAU, sync::Arc};

use nara_asset::model::MeshAsset;
use nara_core::{Vec2, Vec3};

use super::{MAX_PRIMITIVE_VERTICES, MeshBuilder, PrimitiveMeshError, validate_radius};

/// A centered XY quad facing `+Z`, with full width and height and a top-left UV origin.
pub fn quad(size: Vec2) -> Result<Arc<MeshAsset>, PrimitiveMeshError> {
    let half = size * 0.5;
    if !half.is_finite() || half.min_element() <= 0.0 {
        return Err(PrimitiveMeshError::InvalidDimension("quad size"));
    }
    let mut mesh = MeshBuilder::with_capacity(4, 6)?;
    mesh.quad(Vec3::ZERO, half.extend(0.0), Vec3::Z, Vec3::X);
    for (uv, tangent) in mesh.uvs.iter_mut().zip(&mut mesh.tangents) {
        uv.y = 1.0 - uv.y;
        tangent.w = -1.0;
    }
    mesh.finish()
}

/// A centered, closed Y-up cylinder with a wrap seam and separate flat-shaded caps.
pub fn cylinder(
    radius: f32,
    height: f32,
    sectors: u32,
) -> Result<Arc<MeshAsset>, PrimitiveMeshError> {
    let half = validate_revolution(radius, height, sectors)?;
    let vertices = bounded_vertices((u64::from(sectors) + 1) * 4 + 2)?;
    let mut mesh = MeshBuilder::with_capacity(vertices, sectors as usize * 12)?;
    let stride = sectors + 1;
    for (y, v) in [(half, 0.0), (-half, 1.0)] {
        for sector in 0..=sectors {
            let radial = axis(sector, sectors);
            mesh.vertex(
                Vec3::new(radial.x * radius, y, radial.y * radius),
                Vec3::new(radial.x, 0.0, radial.y),
                Vec3::new(-radial.y, 0.0, radial.x),
                Vec2::new(sector as f32 / sectors as f32, v),
            );
        }
    }
    append_strip(&mut mesh, 0, stride, sectors);
    append_cap(&mut mesh, radius, half, sectors, true);
    append_cap(&mut mesh, radius, -half, sectors, false);
    mesh.finish()
}

/// A centered Y-up cone with its tip on `+Y` and a separate flat-shaded base.
pub fn cone(radius: f32, height: f32, sectors: u32) -> Result<Arc<MeshAsset>, PrimitiveMeshError> {
    let half = validate_revolution(radius, height, sectors)?;
    let vertices = bounded_vertices(u64::from(sectors) * 3 + 3)?;
    let mut mesh = MeshBuilder::with_capacity(vertices, sectors as usize * 6)?;
    let length = f64::from(height).hypot(f64::from(radius));
    let (slope, up) = (
        (f64::from(height) / length) as f32,
        (f64::from(radius) / length) as f32,
    );
    for sector in 0..=sectors {
        let radial = axis(sector, sectors);
        mesh.vertex(
            Vec3::new(radial.x * radius, -half, radial.y * radius),
            Vec3::new(radial.x * slope, up, radial.y * slope),
            Vec3::new(-radial.y, 0.0, radial.x),
            Vec2::new(sector as f32 / sectors as f32, 1.0),
        );
    }
    for sector in 0..sectors {
        // Give each wedge a tip sample centered between its two base UVs.
        let u = (sector as f32 + 0.5) / sectors as f32;
        let (sin, cos) = (u * TAU).sin_cos();
        let tip = mesh.positions.len() as u32;
        mesh.vertex(
            Vec3::Y * half,
            Vec3::new(cos * slope, up, sin * slope),
            Vec3::new(-sin, 0.0, cos),
            Vec2::new(u, 0.0),
        );
        mesh.indices.extend([tip, sector + 1, sector]);
    }
    append_cap(&mut mesh, radius, -half, sectors, false);
    mesh.finish()
}

/// A ring torus in XZ, with a Y-up tube. The tube radius must be smaller than the major radius.
/// U wraps around the ring and V wraps around each tube section.
pub fn torus(
    major_radius: f32,
    tube_radius: f32,
    sectors: u32,
    tube_segments: u32,
) -> Result<Arc<MeshAsset>, PrimitiveMeshError> {
    validate_radius(major_radius)?;
    validate_radius(tube_radius)?;
    if major_radius <= tube_radius || !(major_radius + tube_radius).is_finite() {
        return Err(PrimitiveMeshError::InvalidDimension("torus radii"));
    }
    validate_segments(sectors, "sectors")?;
    validate_segments(tube_segments, "tube segments")?;
    let vertices = (u64::from(sectors) + 1)
        .checked_mul(u64::from(tube_segments) + 1)
        .ok_or(PrimitiveMeshError::TessellationLimit)?;
    let mut mesh = MeshBuilder::with_capacity(
        bounded_vertices(vertices)?,
        sectors as usize * tube_segments as usize * 6,
    )?;
    let stride = sectors + 1;
    for row in 0..=tube_segments {
        let tube = axis(row, tube_segments);
        let radial = major_radius + tube.x * tube_radius;
        let y = -tube.y * tube_radius;
        for sector in 0..=sectors {
            let ring = axis(sector, sectors);
            mesh.vertex(
                Vec3::new(ring.x * radial, y, ring.y * radial),
                Vec3::new(ring.x * tube.x, -tube.y, ring.y * tube.x),
                Vec3::new(-ring.y, 0.0, ring.x),
                Vec2::new(
                    sector as f32 / sectors as f32,
                    row as f32 / tube_segments as f32,
                ),
            );
        }
    }
    for row in 0..tube_segments {
        append_strip(&mut mesh, row * stride, (row + 1) * stride, sectors);
    }
    mesh.finish()
}

/// A geodesic sphere with `2^subdivisions` segments on each original icosahedron edge.
/// Each original face maps to a triangular UV chart in a five-column, four-row atlas.
pub fn icosphere(radius: f32, subdivisions: u32) -> Result<Arc<MeshAsset>, PrimitiveMeshError> {
    const FACES: [[usize; 3]; 20] = [
        [0, 11, 5],
        [0, 5, 1],
        [0, 1, 7],
        [0, 7, 10],
        [0, 10, 11],
        [1, 5, 9],
        [5, 11, 4],
        [11, 10, 2],
        [10, 7, 6],
        [7, 1, 8],
        [3, 9, 4],
        [3, 4, 2],
        [3, 2, 6],
        [3, 6, 8],
        [3, 8, 9],
        [4, 9, 5],
        [2, 4, 11],
        [6, 2, 10],
        [8, 6, 7],
        [9, 8, 1],
    ];
    validate_radius(radius)?;
    let segments = 1_u32
        .checked_shl(subdivisions)
        .ok_or(PrimitiveMeshError::TessellationLimit)?;
    let edges = u64::from(segments);
    let vertices = ((edges + 1) * (edges + 2) / 2)
        .checked_mul(FACES.len() as u64)
        .ok_or(PrimitiveMeshError::TessellationLimit)?;
    let mut mesh = MeshBuilder::with_capacity(
        bounded_vertices(vertices)?,
        FACES.len() * segments as usize * segments as usize * 3,
    )?;
    let phi = (1.0 + 5.0_f32.sqrt()) * 0.5;
    let vertices = [
        [-1.0, phi, 0.0],
        [1.0, phi, 0.0],
        [-1.0, -phi, 0.0],
        [1.0, -phi, 0.0],
        [0.0, -1.0, phi],
        [0.0, 1.0, phi],
        [0.0, -1.0, -phi],
        [0.0, 1.0, -phi],
        [phi, 0.0, -1.0],
        [phi, 0.0, 1.0],
        [-phi, 0.0, -1.0],
        [-phi, 0.0, 1.0],
    ]
    .map(Vec3::from_array);
    for (face, indices) in FACES.into_iter().enumerate() {
        let corners = indices.map(|index| vertices[index]);
        let origin = Vec2::new((face % 5) as f32, (face / 5) as f32);
        append_icosphere_face(&mut mesh, corners, origin, radius, segments);
    }
    mesh.finish()
}

fn append_icosphere_face(
    mesh: &mut MeshBuilder,
    [a, b, c]: [Vec3; 3],
    origin: Vec2,
    radius: f32,
    segments: u32,
) {
    let start = mesh.positions.len() as u32;
    let step = (segments as f32).recip();
    let u_axis = c - b;
    for row in 0..=segments {
        let wa = (segments - row) as f32 * step;
        for col in 0..=row {
            let wb = (row - col) as f32 * step;
            let wc = col as f32 * step;
            let normal = (a * wa + b * wb + c * wc).normalize();
            // Project the chart's U derivative onto the tangent plane after normalization.
            let tangent = (u_axis - normal * normal.dot(u_axis)).normalize();
            let chart = Vec2::new(0.5 * wa + wc, row as f32 * step);
            mesh.vertex_with_handedness(
                normal * radius,
                normal,
                tangent.extend(-1.0),
                (chart + origin) / Vec2::new(5.0, 4.0),
            );
        }
    }
    for row in 0..segments {
        let edge = start + row * (row + 1) / 2;
        let next = edge + row + 1;
        for col in 0..=row {
            mesh.indices
                .extend([edge + col, next + col, next + col + 1]);
            if col < row {
                mesh.indices
                    .extend([edge + col, next + col + 1, edge + col + 1]);
            }
        }
    }
}

fn append_cap(mesh: &mut MeshBuilder, radius: f32, y: f32, sectors: u32, top: bool) {
    let center = mesh.positions.len() as u32;
    let normal = if top { Vec3::Y } else { Vec3::NEG_Y };
    mesh.vertex(Vec3::Y * y, normal, Vec3::X, Vec2::splat(0.5));
    for sector in 0..=sectors {
        let radial = axis(sector, sectors);
        let uv = Vec2::new(radial.x, -normal.y * radial.y) * 0.5 + Vec2::splat(0.5);
        mesh.vertex(
            Vec3::new(radial.x * radius, y, radial.y * radius),
            normal,
            Vec3::X,
            uv,
        );
    }
    for sector in 0..sectors {
        let edge = center + 1 + sector;
        let [first, second] = if top {
            [edge + 1, edge]
        } else {
            [edge, edge + 1]
        };
        mesh.indices.extend([center, first, second]);
    }
}

fn append_strip(mesh: &mut MeshBuilder, start: u32, next: u32, sectors: u32) {
    for col in 0..sectors {
        let a = start + col;
        let c = next + col;
        mesh.indices.extend([a, a + 1, c, a + 1, c + 1, c]);
    }
}

fn axis(segment: u32, count: u32) -> Vec2 {
    if segment == count {
        return Vec2::X;
    }
    let (sin, cos) = (TAU * (segment as f32 / count as f32)).sin_cos();
    Vec2::new(cos, sin)
}

fn validate_revolution(radius: f32, height: f32, sectors: u32) -> Result<f32, PrimitiveMeshError> {
    validate_radius(radius)?;
    validate_segments(sectors, "sectors")?;
    let half = height * 0.5;
    if !half.is_finite() || half <= 0.0 {
        return Err(PrimitiveMeshError::InvalidDimension("height"));
    }
    Ok(half)
}

fn validate_segments(count: u32, name: &'static str) -> Result<(), PrimitiveMeshError> {
    if count < 3 {
        return Err(PrimitiveMeshError::TooFewSegments(name, 3));
    }
    Ok(())
}

fn bounded_vertices(count: u64) -> Result<usize, PrimitiveMeshError> {
    if count > MAX_PRIMITIVE_VERTICES {
        return Err(PrimitiveMeshError::TessellationLimit);
    }
    Ok(count as usize)
}
