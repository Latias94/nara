use nara_asset_formats::model::MeshAsset;
use nara_core::geom2d::{self, Geom2dError};
use nara_core::spline::{Spline3d, SplineFrame3d};
use nara_core::{Vec2, Vec3};
use std::sync::Arc;

use crate::{
    GeometryGenError,
    stock::{MeshBuilder, validate_radius},
    tessellation::{
        append_strip, arc_length_uv, bounded_vertices, pole_axis, section_axis, validate_segments,
    },
    triangle::orient2d,
};

const MAX_CONCAVE_EAR_CHECKS: usize = 1_000_000;

/// Sweeps a circular section along the spline's arc length using its transported frames.
/// U wraps around the section and V runs along the path. Closed splines reuse the exact first
/// frame at the V seam and ignore `capped`. Open splines can have separately shaded flat end caps.
/// Sharp bends or nearby stretches of the path can make the sweep overlap.
pub fn tube_along_spline(
    spline: &Spline3d,
    radius: f32,
    length_segments: u32,
    radial_segments: u32,
    capped: bool,
) -> Result<Arc<MeshAsset>, GeometryGenError> {
    tapered_tube_along_spline(
        spline,
        [radius; 2],
        length_segments,
        radial_segments,
        capped,
    )
}

/// Sweeps a circular section with radii interpolated along arc length.
/// Closed sweeps require equal endpoint radii to keep the seam watertight.
pub fn tapered_tube_along_spline(
    spline: &Spline3d,
    radii: [f32; 2],
    length_segments: u32,
    radial_segments: u32,
    capped: bool,
) -> Result<Arc<MeshAsset>, GeometryGenError> {
    for radius in radii {
        validate_radius(radius)?;
    }
    validate_segments(radial_segments, "tube radial", 3)?;
    let closed = spline.is_closed();
    if closed && radii[0] != radii[1] {
        return Err(GeometryGenError::InvalidDimension(
            "closed tube endpoint radii",
        ));
    }
    validate_segments(length_segments, "tube length", if closed { 3 } else { 1 })?;
    let length = spline.total_length();
    if !length.is_finite() || length <= 0.0 {
        return Err(GeometryGenError::InvalidDimension("spline length"));
    }
    let capped = capped && !closed;
    let width = u64::from(radial_segments) + 1;
    let rows = u64::from(length_segments) + 1 + 2 * u64::from(capped);
    let vertices = bounded_vertices(width.saturating_mul(rows))?;
    let strips = length_segments as usize + usize::from(capped);
    let mut mesh = MeshBuilder::with_capacity(vertices, radial_segments as usize * strips * 6)?;

    let start = spline.sample_frame(0.0);
    let end = if closed {
        start
    } else {
        spline.sample_frame(1.0)
    };
    let slope = (f64::from(radii[1]) - f64::from(radii[0])) / f64::from(length);
    for row in 0..=length_segments {
        let along = row as f32 / length_segments as f32;
        let radius = ((1.0 - f64::from(along)) * f64::from(radii[0])
            + f64::from(along) * f64::from(radii[1])) as f32;
        let frame = match row {
            0 => start,
            row if row == length_segments => end,
            _ => spline.sample_frame(spline.distance_to_t(length * along)),
        };
        for col in 0..=radial_segments {
            let (axis, around) = section_axis(col, radial_segments);
            let radial = axis.x * frame.normal + axis.y * frame.binormal;
            let tangent = -axis.y * frame.normal + axis.x * frame.binormal;
            let normal = (radial.as_dvec3() - slope * frame.tangent.as_dvec3())
                .normalize()
                .as_vec3();
            mesh.vertex(
                frame.position + radius * radial,
                normal,
                tangent,
                Vec2::new(around, along),
            );
        }
    }
    let width = radial_segments + 1;
    for row in 0..length_segments {
        append_strip(
            &mut mesh,
            [row * width, (row + 1) * width],
            radial_segments,
            [false, false],
        );
    }
    if capped {
        append_tube_cap(&mut mesh, 0, radial_segments, start, false);
        append_tube_cap(
            &mut mesh,
            length_segments * width,
            radial_segments,
            end,
            true,
        );
    }
    mesh.finish()
}

fn append_tube_cap(
    mesh: &mut MeshBuilder,
    ring: u32,
    segments: u32,
    frame: SplineFrame3d,
    end: bool,
) {
    let center = mesh.positions.len() as u32;
    let sign = if end { 1.0 } else { -1.0 };
    let normal = sign * frame.tangent;
    mesh.vertex(frame.position, normal, frame.normal, Vec2::splat(0.5));
    for col in 0..segments {
        let (axis, _) = section_axis(col, segments);
        let uv = 0.5 * Vec2::new(axis.x, sign * axis.y) + Vec2::splat(0.5);
        mesh.vertex(
            mesh.positions[(ring + col) as usize],
            normal,
            frame.normal,
            uv,
        );
        let current = center + 1 + col;
        let next = center + 1 + (col + 1) % segments;
        let edge = if end {
            [current, next]
        } else {
            [next, current]
        };
        mesh.indices.extend([center, edge[0], edge[1]]);
    }
}

/// Revolves a `(radius, y)` profile around the Y axis. Endpoints on the axis close the surface.
/// U wraps around the axis, and V follows the input profile by arc length. Repeating the first
/// point at the end of the profile closes the V seam. Either profile order works for profiles
/// that enclose an area when joined to the axis. For a zero signed area, the outer normal points
/// to the right of the direction of travel in the profile plane.
pub fn lathe(profile: &[Vec2], segments: u32) -> Result<Arc<MeshAsset>, GeometryGenError> {
    validate_segments(segments, "lathe", 3)?;
    if profile.len() < 2 {
        return Err(GeometryGenError::InvalidProfile(
            "expected at least two points",
        ));
    }
    let vertices =
        bounded_vertices((u64::from(segments) + 1).saturating_mul(profile.len() as u64))?;
    let (length, direction) = lathe_profile_metrics(profile)?;
    let mut mesh =
        MeshBuilder::with_capacity(vertices, (profile.len() - 1) * segments as usize * 6)?;
    let last = profile.len() - 1;
    let closed = profile[0] == profile[last];
    let mut distance = 0.0;
    let mut along = 0.0;
    let mut previous_ring = None;
    for (row, &point) in profile.iter().enumerate() {
        let previous = if row == 0 && closed {
            last - 1
        } else {
            row.saturating_sub(1)
        };
        let next = if row == last && closed {
            1
        } else {
            (row + 1).min(last)
        };
        if row > 0 {
            distance += point.as_dvec2().distance(profile[previous].as_dvec2());
            along = arc_length_uv(distance, length, along, last - row);
        }
        let pole = point.x == 0.0;
        // The two copies at a closed V seam each serve only one strip.
        if pole
            && (row == last || profile[row + 1].x == 0.0)
            && (row == 0 || profile[row - 1].x == 0.0)
        {
            continue;
        }
        let normal = direction * lathe_profile_normal(profile[previous], point, profile[next])?;
        let start = mesh.positions.len() as u32;
        if let Some((previous_start, previous_pole)) = previous_ring {
            append_strip(
                &mut mesh,
                [previous_start, start],
                segments,
                [previous_pole, pole],
            );
        }
        previous_ring = Some((start, pole));
        for col in 0..segments + u32::from(!pole) {
            let (axis, around) = if pole {
                pole_axis(col, segments)
            } else {
                section_axis(col, segments)
            };
            let radial = Vec3::new(axis.x, 0.0, -direction * axis.y);
            let tangent = Vec3::new(-axis.y, 0.0, -direction * axis.x);
            mesh.vertex(
                point.x * radial + Vec3::Y * point.y,
                normal.x * radial + Vec3::Y * normal.y,
                tangent,
                Vec2::new(around, along),
            );
        }
    }
    mesh.finish()
}

fn lathe_profile_metrics(profile: &[Vec2]) -> Result<(f64, f32), GeometryGenError> {
    if profile
        .iter()
        .any(|point| !point.is_finite() || point.x < 0.0)
    {
        return Err(GeometryGenError::InvalidProfile(
            "expected finite points with nonnegative radii",
        ));
    }
    if profile.iter().all(|point| point.x == 0.0) {
        return Err(GeometryGenError::InvalidProfile(
            "expected at least one positive radius",
        ));
    }
    let (mut length, mut signed_area) = (0.0, 0.0);
    for pair in profile.windows(2) {
        let (start, end) = (pair[0].as_dvec2(), pair[1].as_dvec2());
        let edge = end - start;
        if edge.length_squared() == 0.0 {
            return Err(GeometryGenError::InvalidProfile(
                "consecutive points coincide",
            ));
        }
        length += edge.length();
        signed_area += (start.x + end.x) * edge.y;
    }
    Ok((length, if signed_area < 0.0 { -1.0 } else { 1.0 }))
}

fn lathe_profile_normal(previous: Vec2, point: Vec2, next: Vec2) -> Result<Vec2, GeometryGenError> {
    let mut incoming = point.as_dvec2() - previous.as_dvec2();
    let mut outgoing = next.as_dvec2() - point.as_dvec2();
    if point.x == 0.0 {
        if previous.x == 0.0 {
            incoming.y = 0.0;
        }
        if next.x == 0.0 {
            outgoing.y = 0.0;
        }
    }
    if incoming.perp_dot(outgoing) == 0.0 && incoming.dot(outgoing) < 0.0 {
        return Err(GeometryGenError::InvalidProfile(
            "adjacent segments reverse direction",
        ));
    }
    let slope = (incoming.normalize_or_zero() + outgoing.normalize_or_zero())
        .try_normalize()
        .ok_or(GeometryGenError::InvalidProfile(
            "adjacent segments reverse direction",
        ))?
        .as_vec2();
    Ok(Vec2::new(slope.y, -slope.x))
}

/// Extrudes a simple XY polygon to planes at `±depth / 2` on Z. Either winding is supported.
/// A repeated closing point is allowed. Cap UVs use the polygon bounds, and the flat side
/// faces wrap U by perimeter length, starting at the first supplied point.
pub fn extrude(polygon: &[Vec2], depth: f32) -> Result<Arc<MeshAsset>, GeometryGenError> {
    let half = depth * 0.5;
    if !half.is_finite() || half <= 0.0 {
        return Err(GeometryGenError::InvalidDimension("extrusion depth"));
    }
    let polygon = match polygon.split_last() {
        Some((last, rest)) if rest.first() == Some(last) => rest,
        _ => polygon,
    };
    if polygon.len() < 3 {
        return Err(GeometryGenError::InvalidPolygon(
            "expected at least three vertices",
        ));
    }
    let vertices = bounded_vertices((polygon.len() as u64).saturating_mul(6))?;
    let (min, max) = polygon
        .iter()
        .fold((polygon[0], polygon[0]), |(lo, hi), &p| {
            (lo.min(p), hi.max(p))
        });
    if polygon.iter().any(|p| !p.is_finite()) {
        return Err(GeometryGenError::InvalidPolygon("vertices must be finite"));
    }
    if min.x == max.x || min.y == max.y {
        return Err(GeometryGenError::InvalidPolygon("area must be nonzero"));
    }
    let size = max.as_dvec2() - min.as_dvec2();
    let mut outline = crate::builder::try_copy(polygon)?;
    if geom2d::signed_area(polygon) < 0. {
        outline[1..].reverse();
    }
    let mut mesh = MeshBuilder::with_capacity(vertices, (outline.len() - 1) * 12)?;
    append_extrusion_caps(&mut mesh, &outline)?;
    for (height, normal) in [(half, Vec3::Z), (-half, Vec3::NEG_Z)] {
        for &point in &outline {
            let mut uv = ((point.as_dvec2() - min.as_dvec2()) / size).as_vec2();
            if height < 0.0 {
                uv.y = 1.0 - uv.y;
            }
            mesh.vertex(point.extend(height), normal, Vec3::X, uv);
        }
    }
    append_extrusion_sides(&mut mesh, &outline, half);
    mesh.finish()
}

fn polygon_error(error: Geom2dError) -> GeometryGenError {
    match error {
        Geom2dError::Capacity => GeometryGenError::TessellationLimit,
        Geom2dError::SelfIntersecting => GeometryGenError::SelfIntersectingPolygon,
        _ => GeometryGenError::InvalidPolygon("could not triangulate the outline"),
    }
}

fn append_extrusion_caps(mesh: &mut MeshBuilder, outline: &[Vec2]) -> Result<(), GeometryGenError> {
    let n = outline.len();
    // Collinear samples belong to the side walls. Triangulate the corners only,
    // then split boundary triangles so both caps share every wall edge.
    let mut corners = Vec::new();
    corners.try_reserve_exact(n)?;
    let mut concave = false;
    for i in 0..n {
        let turn = orient2d(outline[(i + n - 1) % n], outline[i], outline[(i + 1) % n]);
        concave |= turn < 0.;
        if turn != 0. {
            corners.push(i as u32);
        }
    }
    let count = corners.len();
    // Core triangulation validates its input. Only validate the original
    // separately when it differs from the reduced ring or exceeds our budget.
    let over_budget =
        concave && count >= 3 && (count - 3) * (count - 2) / 2 > MAX_CONCAVE_EAR_CHECKS;
    if (count != n || over_budget)
        && let Err(error) = geom2d::validate_simple_polygon(outline)
    {
        // Core classifies both zero-length edges and adjacent retracing as degenerate.
        return Err(match error {
            Geom2dError::Degenerate if polygon_edges(outline).any(|(a, b)| a == b) => {
                GeometryGenError::InvalidPolygon("consecutive vertices coincide")
            }
            Geom2dError::Degenerate => GeometryGenError::SelfIntersectingPolygon,
            _ => polygon_error(error),
        });
    }
    if over_budget {
        return Err(GeometryGenError::TessellationLimit);
    }
    if count == n {
        for tri in geom2d::triangulate_polygon(outline).map_err(polygon_error)? {
            append_cap_pair(mesh, outline, tri);
        }
        return Ok(());
    }
    let points: Vec<_> = corners.iter().map(|&i| outline[i as usize]).collect();
    let triangles = geom2d::triangulate_polygon(&points).map_err(polygon_error)?;
    let back = n as u32;
    // Only subdivide directed boundary edges, never an internal diagonal
    // that happens to be collinear with an extension of a wall.
    let mut boundary_end = vec![None; n];
    for i in 0..count {
        let mut a = corners[i];
        let b = corners[(i + 1) % count];
        while (a + 1) % back != b {
            boundary_end[a as usize] = Some(b);
            a = (a + 1) % back;
        }
    }
    let mut pending = Vec::new();
    for triangle in triangles {
        pending.push(triangle.map(|i| corners[i as usize]));
        'cap: while let Some(mut tri) = pending.pop() {
            for _ in 0..3 {
                let [a, b, c] = tri;
                if boundary_end[a as usize] == Some(b) {
                    let next = (a + 1) % back;
                    pending.push([next, b, c]);
                    pending.push([a, next, c]);
                    continue 'cap;
                }
                tri.rotate_left(1);
            }
            append_cap_pair(mesh, outline, tri);
        }
    }
    Ok(())
}

fn append_cap_pair(mesh: &mut MeshBuilder, outline: &[Vec2], mut tri: [u32; 3]) {
    let back = outline.len() as u32;
    // Use the least cancellation-prone corner as the subtraction
    // origin for consumers computing a cross product in f64.
    let points = tri.map(|i| outline[i as usize].as_dvec2());
    let error = [0, 1, 2].map(|i| {
        let u = points[(i + 1) % 3] - points[i];
        let v = points[(i + 2) % 3] - points[i];
        (u.x * v.y).abs() + (u.y * v.x).abs()
    });
    if error[1] < error[0] || error[2] < error[0] {
        tri.rotate_left(if error[1] <= error[2] { 1 } else { 2 });
    }
    let [a, b, c] = tri;
    mesh.indices.extend([a, b, c, a + back, c + back, b + back]);
}

fn append_extrusion_sides(mesh: &mut MeshBuilder, outline: &[Vec2], half: f32) {
    let perimeter: f64 = polygon_edges(outline)
        .map(|(start, end)| start.as_dvec2().distance(end.as_dvec2()))
        .sum();
    let mut distance = 0.0;
    let mut u0 = 0.0;
    for (index, (from, to)) in polygon_edges(outline).enumerate() {
        let edge = to.as_dvec2() - from.as_dvec2();
        let length = edge.length();
        let tangent = (edge / length).as_vec2();
        let normal = Vec3::new(tangent.y, -tangent.x, 0.0);
        distance += length;
        let u1 = arc_length_uv(distance, perimeter, u0, outline.len() - 1 - index);
        let start = mesh.positions.len() as u32;
        for (position, uv) in [
            (from.extend(-half), Vec2::new(u0, 0.0)),
            (to.extend(-half), Vec2::new(u1, 0.0)),
            (from.extend(half), Vec2::new(u0, 1.0)),
            (to.extend(half), Vec2::new(u1, 1.0)),
        ] {
            mesh.vertex(position, normal, tangent.extend(0.0), uv);
        }
        mesh.indices
            .extend([start, start + 1, start + 2, start + 1, start + 3, start + 2]);
        u0 = u1;
    }
}

fn polygon_edges(polygon: &[Vec2]) -> impl Iterator<Item = (Vec2, Vec2)> + '_ {
    let points = polygon.iter().copied();
    points.clone().zip(points.cycle().skip(1))
}
