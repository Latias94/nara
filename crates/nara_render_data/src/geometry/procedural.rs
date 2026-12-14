use std::{
    collections::{BTreeSet, VecDeque},
    f32::consts::TAU,
    sync::Arc,
};

use nara_asset::model::MeshAsset;
use nara_core::{Vec2, Vec3};
use nara_scene::spline::{Spline3d, SplineFrame3d};

use super::{MAX_PRIMITIVE_VERTICES, MeshBuilder, PrimitiveMeshError, validate_radius};

const MAX_CONCAVE_EAR_CHECKS: usize = 1_000_000;
const MAX_POLYGON_EDGE_CHECKS: usize = 1_000_000;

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
) -> Result<Arc<MeshAsset>, PrimitiveMeshError> {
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
) -> Result<Arc<MeshAsset>, PrimitiveMeshError> {
    for radius in radii {
        validate_radius(radius)?;
    }
    validate_segments(radial_segments, "tube radial", 3)?;
    let closed = spline.is_closed();
    if closed && radii[0] != radii[1] {
        return Err(PrimitiveMeshError::InvalidDimension(
            "closed tube endpoint radii",
        ));
    }
    validate_segments(length_segments, "tube length", if closed { 3 } else { 1 })?;
    let length = spline.total_length();
    if !length.is_finite() || length <= 0.0 {
        return Err(PrimitiveMeshError::InvalidDimension("spline length"));
    }
    let capped = capped && !closed;
    let width = u64::from(radial_segments) + 1;
    let rows = u64::from(length_segments) + 1 + 2 * u64::from(capped);
    let vertices = bounded_vertices(width.checked_mul(rows))?;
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
pub fn lathe(profile: &[Vec2], segments: u32) -> Result<Arc<MeshAsset>, PrimitiveMeshError> {
    validate_segments(segments, "lathe", 3)?;
    if profile.len() < 2 {
        return Err(PrimitiveMeshError::InvalidProfile(
            "expected at least two points",
        ));
    }
    let vertices = bounded_vertices((u64::from(segments) + 1).checked_mul(profile.len() as u64))?;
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
        if pole && profile[next].x == 0.0 && profile[previous].x == 0.0 {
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
                let midpoint = (col as f32 + 0.5) / segments as f32;
                (Vec2::from_angle(TAU * midpoint), midpoint)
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

fn lathe_profile_metrics(profile: &[Vec2]) -> Result<(f64, f32), PrimitiveMeshError> {
    if profile
        .iter()
        .any(|point| !point.is_finite() || point.x < 0.0)
    {
        return Err(PrimitiveMeshError::InvalidProfile(
            "expected finite points with nonnegative radii",
        ));
    }
    if profile.iter().all(|point| point.x == 0.0) {
        return Err(PrimitiveMeshError::InvalidProfile(
            "expected at least one positive radius",
        ));
    }
    let (mut length, mut signed_area) = (0.0, 0.0);
    for pair in profile.windows(2) {
        let (start, end) = (pair[0].as_dvec2(), pair[1].as_dvec2());
        let edge = end - start;
        if edge.length_squared() == 0.0 {
            return Err(PrimitiveMeshError::InvalidProfile(
                "consecutive points coincide",
            ));
        }
        length += edge.length();
        signed_area += (start.x + end.x) * edge.y;
    }
    Ok((length, if signed_area < 0.0 { -1.0 } else { 1.0 }))
}

fn lathe_profile_normal(
    previous: Vec2,
    point: Vec2,
    next: Vec2,
) -> Result<Vec2, PrimitiveMeshError> {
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
        return Err(PrimitiveMeshError::InvalidProfile(
            "adjacent segments reverse direction",
        ));
    }
    let slope = (incoming.normalize_or_zero() + outgoing.normalize_or_zero())
        .try_normalize()
        .ok_or(PrimitiveMeshError::InvalidProfile(
            "adjacent segments reverse direction",
        ))?
        .as_vec2();
    Ok(Vec2::new(slope.y, -slope.x))
}

fn append_strip(mesh: &mut MeshBuilder, rings: [u32; 2], segments: u32, poles: [bool; 2]) {
    if poles == [true, true] {
        return;
    }
    for col in 0..segments {
        let [current, next] = rings.map(|start| start + col);
        if !poles[0] {
            mesh.indices.extend([current, current + 1, next]);
        }
        if !poles[1] {
            mesh.indices
                .extend([current + u32::from(!poles[0]), next + 1, next]);
        }
    }
}

fn section_axis(col: u32, segments: u32) -> (Vec2, f32) {
    if col == segments {
        return (Vec2::X, 1.0);
    }
    let fraction = col as f32 / segments as f32;
    let (sin, cos) = (TAU * fraction).sin_cos();
    (Vec2::new(cos, sin), fraction)
}

/// Extrudes a simple XY polygon to planes at `±depth / 2` on Z. Either winding is supported.
/// A repeated closing point is allowed. Cap UVs use the polygon bounds, and the flat side
/// faces wrap U by perimeter length, starting at the first supplied point.
pub fn extrude(polygon: &[Vec2], depth: f32) -> Result<Arc<MeshAsset>, PrimitiveMeshError> {
    let half = depth * 0.5;
    if !half.is_finite() || half <= 0.0 {
        return Err(PrimitiveMeshError::InvalidDimension("extrusion depth"));
    }
    let polygon = match polygon.split_last() {
        Some((last, rest)) if rest.first() == Some(last) => rest,
        _ => polygon,
    };
    if polygon.len() < 3 {
        return Err(PrimitiveMeshError::InvalidPolygon(
            "expected at least three vertices",
        ));
    }
    let vertices = bounded_vertices((polygon.len() as u64).checked_mul(6))?;
    let (min, max, corner) = polygon_bounds(polygon)?;
    let size = max.as_dvec2() - min.as_dvec2();
    let mut outline = Vec::new();
    outline.try_reserve_exact(polygon.len())?;
    outline.extend_from_slice(polygon);
    let count = polygon.len();
    // The lexicographic minimum is on the convex hull. Its turn gives the signed
    // area's orientation for a simple polygon, without summing cancelling areas.
    if orient2d(
        polygon[(corner + count - 1) % count],
        polygon[corner],
        polygon[(corner + 1) % count],
    ) < 0.0
    {
        outline[1..].reverse();
    }
    let weakly_convex = validate_outline(&outline, usize::from(size.y > size.x))?;
    let mut mesh = MeshBuilder::with_capacity(vertices, (outline.len() - 1) * 12)?;
    append_extrusion_cap_triangles(&mut mesh, &outline, weakly_convex)?;
    let cap_triangles = mesh.indices.len() / 3;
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
    mesh.finish_with_validated_triangles(cap_triangles)
}

fn polygon_bounds(polygon: &[Vec2]) -> Result<(Vec2, Vec2, usize), PrimitiveMeshError> {
    let (mut min, mut max) = (polygon[0], polygon[0]);
    let mut corner = 0;
    for (index, &point) in polygon.iter().enumerate() {
        if !point.is_finite() {
            return Err(PrimitiveMeshError::InvalidPolygon(
                "vertices must be finite",
            ));
        }
        if point.x < min.x || (point.x == min.x && point.y < polygon[corner].y) {
            corner = index;
        }
        min = min.min(point);
        max = max.max(point);
    }
    if min.x == max.x || min.y == max.y {
        return Err(PrimitiveMeshError::InvalidPolygon("area must be nonzero"));
    }
    Ok((min, max, corner))
}

fn validate_outline(polygon: &[Vec2], axis: usize) -> Result<bool, PrimitiveMeshError> {
    let count = polygon.len();
    let mut weakly_convex = true;
    let mut turns_past_positive_x = 0;
    for (slot, (start, end)) in polygon_edges(polygon).enumerate() {
        if start == end {
            return Err(PrimitiveMeshError::InvalidPolygon(
                "consecutive vertices coincide",
            ));
        }
        let before = polygon[(slot + count - 1) % count];
        let turn = orient2d(before, start, end);
        if turn == 0.0
            && (before.as_dvec2() - start.as_dvec2()).dot(end.as_dvec2() - start.as_dvec2()) > 0.0
        {
            return Err(PrimitiveMeshError::SelfIntersectingPolygon);
        }
        weakly_convex &= turn >= 0.0;
        turns_past_positive_x += usize::from(!upper_half(before, start) && upper_half(start, end));
    }
    if weakly_convex {
        // Nonnegative turns alone also admit stars that wind multiple times. With one full
        // turn, each edge sees nonnegative normal advances followed by nonpositive advances
        // back to zero, so the entire outline lies on the interior side of every edge.
        return if turns_past_positive_x == 1 {
            Ok(true)
        } else {
            Err(PrimitiveMeshError::SelfIntersectingPolygon)
        };
    }
    validate_polygon_intersections(polygon, axis)?;
    Ok(false)
}

fn upper_half(start: Vec2, end: Vec2) -> bool {
    end.y > start.y || (end.y == start.y && end.x > start.x)
}

struct PolygonEdge {
    start: usize,
    end: usize,
    min: Vec2,
    max: Vec2,
}

fn validate_polygon_intersections(polygon: &[Vec2], axis: usize) -> Result<(), PrimitiveMeshError> {
    let count = polygon.len();
    let mut edges = Vec::new();
    edges.try_reserve_exact(count)?;
    for (slot, (start, end)) in polygon_edges(polygon).enumerate() {
        edges.push(PolygonEdge {
            start: slot,
            end: (slot + 1) % count,
            min: start.min(end),
            max: start.max(end),
        });
    }

    edges.sort_unstable_by(|first, second| first.min[axis].total_cmp(&second.min[axis]));
    let other = 1 - axis;
    let mut remaining = MAX_POLYGON_EDGE_CHECKS;
    for (slot, edge) in edges.iter().enumerate() {
        for candidate in &edges[slot + 1..] {
            if candidate.min[axis] > edge.max[axis] {
                break;
            }
            spend_polygon_check(&mut remaining)?;
            if candidate.min[other] > edge.max[other]
                || edge.min[other] > candidate.max[other]
                || edge.end == candidate.start
                || candidate.end == edge.start
            {
                continue;
            }
            let [start, end, other_start, other_end] =
                [edge.start, edge.end, candidate.start, candidate.end].map(|index| polygon[index]);
            if straddles(
                orient2d(start, end, other_start),
                orient2d(start, end, other_end),
            ) && straddles(
                orient2d(other_start, other_end, start),
                orient2d(other_start, other_end, end),
            ) {
                return Err(PrimitiveMeshError::SelfIntersectingPolygon);
            }
        }
    }
    Ok(())
}

fn append_extrusion_cap_triangles(
    mesh: &mut MeshBuilder,
    outline: &[Vec2],
    weakly_convex: bool,
) -> Result<(), PrimitiveMeshError> {
    let count = outline.len();
    let mut nonconvex = BTreeSet::new();
    if !weakly_convex {
        // Flat vertices can block a diagonal by lying on its boundary.
        nonconvex.extend((0..count).filter(|&index| {
            orient2d(
                outline[(index + count - 1) % count],
                outline[index],
                outline[(index + 1) % count],
            ) <= 0.0
        }));
    }
    let mut ring = VecDeque::new();
    ring.try_reserve_exact(count)?;
    ring.extend(0..count);
    let mut rejected = 0;
    let mut remaining = MAX_CONCAVE_EAR_CHECKS;
    loop {
        let length = ring.len();
        let corners = [ring[length - 1], ring[0], ring[1]];
        let [previous, tip, next] = corners.map(|index| outline[index]);
        if !weakly_convex {
            spend_polygon_check(&mut remaining)?;
        }
        if orient2d(previous, tip, next) > 0.0
            && (length == 3
                || if weakly_convex {
                    // If the next edge lies on the chord, the entire remaining arc lies on
                    // that support line and clipping would collapse the polygon. Otherwise
                    // the ear is empty and both chord endpoints become strict corners.
                    orient2d(next, outline[ring[2]], previous) != 0.0
                } else {
                    is_concave_ear(outline, corners, &nonconvex, &mut remaining)?
                })
        {
            let [previous, tip, next] = corners.map(|index| index as u32);
            let back = count as u32;
            mesh.indices.extend([
                previous,
                tip,
                next,
                previous + back,
                next + back,
                tip + back,
            ]);
            if length == 3 {
                return Ok(());
            }
            if !weakly_convex {
                for [before, corner, after] in [
                    [ring[length - 2], corners[0], corners[2]],
                    [corners[0], corners[2], ring[2]],
                ] {
                    if orient2d(outline[before], outline[corner], outline[after]) <= 0.0 {
                        nonconvex.insert(corner);
                    } else {
                        nonconvex.remove(&corner);
                    }
                }
            }
            ring.pop_front();
            rejected = 0;
        } else {
            ring.rotate_left(1);
            rejected += 1;
            if rejected == ring.len() {
                return Err(PrimitiveMeshError::InvalidPolygon(
                    "could not triangulate the outline",
                ));
            }
        }
    }
}

fn is_concave_ear(
    outline: &[Vec2],
    corners: [usize; 3],
    nonconvex: &BTreeSet<usize>,
    remaining: &mut usize,
) -> Result<bool, PrimitiveMeshError> {
    let [previous, tip, next] = corners.map(|index| outline[index]);
    for &index in nonconvex {
        spend_polygon_check(remaining)?;
        if corners.contains(&index) {
            continue;
        }
        let point = outline[index];
        if orient2d(previous, tip, point) >= 0.0
            && orient2d(tip, next, point) >= 0.0
            && orient2d(next, previous, point) >= 0.0
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn spend_polygon_check(remaining: &mut usize) -> Result<(), PrimitiveMeshError> {
    *remaining = remaining
        .checked_sub(1)
        .ok_or(PrimitiveMeshError::TessellationLimit)?;
    Ok(())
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

fn arc_length_uv(distance: f64, length: f64, previous: f32, remaining: usize) -> f32 {
    if remaining == 0 {
        return 1.0;
    }
    // Reserve one representable value for each remaining vertex, including the seam at 1.
    // A normal-sized minimum step also keeps the UV determinant representable near zero.
    let upper = f32::from_bits(1.0_f32.to_bits() - remaining as u32);
    let lower = previous.next_up().max(previous + f32::MIN_POSITIVE);
    ((distance / length) as f32).clamp(lower, upper)
}

fn polygon_edges(polygon: &[Vec2]) -> impl Iterator<Item = (Vec2, Vec2)> + '_ {
    let points = polygon.iter().copied();
    points.clone().zip(points.cycle().skip(1))
}

fn orient2d(a: Vec2, b: Vec2, c: Vec2) -> f64 {
    let [a, b, c] = [a, b, c].map(Vec2::as_dvec2);
    let left = (b.x - a.x) * (c.y - a.y);
    let right = (b.y - a.y) * (c.x - a.x);
    let det = left - right;
    let detsum = left.abs() + right.abs();
    // Shewchuk's first orient2d error bound. Finite f32 inputs keep the f64
    // differences, products, and their residuals in range on both paths.
    if detsum == 0.0 || det.abs() > 3.330_669_073_875_471_6e-16 * detsum {
        return det;
    }
    exact_orientation(
        [two_diff(b.x, a.x), two_diff(c.y, a.y)],
        [two_diff(b.y, a.y), two_diff(a.x, c.x)], // Negate the second product.
    )
}

fn two_diff(a: f64, b: f64) -> [f64; 2] {
    let diff = a - b;
    let rounded_b = a - diff;
    let error = (a - (diff + rounded_b)) + (rounded_b - b);
    [error, diff]
}

#[cold]
fn exact_orientation(left: [[f64; 2]; 2], negated_right: [[f64; 2]; 2]) -> f64 {
    // Two products of two-component differences yield up to eight exact two-products.
    // Grow a nonoverlapping expansion with error-free sums. Its highest term gives the sign.
    let mut expansion = [0.0; 16];
    let mut len = 0;
    for [xs, ys] in [left, negated_right] {
        for x in xs {
            for y in ys {
                let product = x * y;
                for term in [x.mul_add(y, -product), product] {
                    if term == 0.0 {
                        continue;
                    }
                    let mut carry = term;
                    let mut used = 0;
                    for i in 0..len {
                        let value = expansion[i];
                        let sum = carry + value;
                        let rounded = sum - carry;
                        let error = (carry - (sum - rounded)) + (value - rounded);
                        if error != 0.0 {
                            expansion[used] = error;
                            used += 1;
                        }
                        carry = sum;
                    }
                    len = used;
                    if carry != 0.0 {
                        expansion[len] = carry;
                        len += 1;
                    }
                }
            }
        }
    }
    expansion[..len].last().copied().unwrap_or_default()
}

fn straddles(first: f64, second: f64) -> bool {
    first.min(second) <= 0.0 && first.max(second) >= 0.0
}

fn bounded_vertices(count: Option<u64>) -> Result<usize, PrimitiveMeshError> {
    count
        .filter(|&count| count <= MAX_PRIMITIVE_VERTICES)
        .map(|count| count as usize)
        .ok_or(PrimitiveMeshError::TessellationLimit)
}

fn validate_segments(
    count: u32,
    name: &'static str,
    minimum: u32,
) -> Result<(), PrimitiveMeshError> {
    if count < minimum {
        return Err(PrimitiveMeshError::TooFewSegments(name, minimum));
    }
    Ok(())
}
