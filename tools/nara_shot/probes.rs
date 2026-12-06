use nara::{
    core::{Aabb3d, Vec2, Vec3},
    ecs::World,
    render_core::ExtractedView,
    scene::spatial::Frustum,
};

use crate::{
    scene_meshes::SceneMeshes,
    wire::{
        CaptureCoplanarPair, CaptureCoplanarProbe, CaptureDepthEdges, CaptureDepthSummary,
        CaptureLumaHistogram,
    },
};

const MAX_TRIANGLES: usize = 100_000;
const MAX_PAIRS: u64 = 500_000;
const MAX_FINDINGS: usize = 256;
const PLANE_TOLERANCE: f32 = 0.0005;

pub fn depth_values(bytes: &[u8]) -> Vec<f32> {
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .copied()
        .map(f32::from_le_bytes)
        .collect()
}

pub fn depth_summary(values: &[f32], raw: &[u8]) -> CaptureDepthSummary {
    let mut count = 0;
    let mut min = f32::INFINITY;
    let mut max = 0.0_f32;
    let mut sum = 0.0_f64;
    for &depth in values.iter().filter(|&&depth| covered(depth)) {
        count += 1;
        min = min.min(depth);
        max = max.max(depth);
        sum += f64::from(depth);
    }
    CaptureDepthSummary {
        valid_pixels: count,
        background_pixels: values.len() as u64 - count,
        min: (count > 0).then_some(min),
        max: (count > 0).then_some(max),
        mean: (count > 0).then(|| sum / count as f64),
        raw_blake3: blake3::hash(raw).to_hex().to_string(),
    }
}

pub fn depth_png(values: &[f32]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|&value| {
            let quantized = if covered(value) {
                (value * f32::from(u16::MAX)).round() as u16
            } else {
                0
            };
            quantized.to_ne_bytes()
        })
        .collect()
}

fn covered(depth: f32) -> bool {
    depth > 0.0 && depth <= 1.0
}

/// Counts discontinuities in the actual submitted reverse-Z raster. A rapid alternating
/// two-depth pattern is a candidate and can also occur on finely patterned geometry.
pub fn depth_edges(
    values: &[f32],
    width: usize,
    height: usize,
    camera_samples: u32,
) -> CaptureDepthEdges {
    let mut report = CaptureDepthEdges {
        camera_samples,
        tested_pixels: 0,
        discontinuity_pixels: 0,
        alternating_depth_pixels: 0,
    };
    for y in 1..height.saturating_sub(1) {
        for x in 1..width.saturating_sub(1) {
            let center = y * width + x;
            let value = values[center];
            if !covered(value) {
                continue;
            }
            report.tested_pixels += 1;
            let all = [
                values[center - 1],
                values[center + 1],
                values[center - width],
                values[center + width],
            ];
            if all
                .iter()
                .any(|&other| !covered(other) || (value - other).abs() > value.max(other) * 0.01)
            {
                report.discontinuity_pixels += 1;
            }
            if x < 2 || x + 2 >= width || y < 2 || y + 2 >= height {
                continue;
            }
            let alternating = [1, width].into_iter().any(|stride| {
                let before = values[center - stride];
                let after = values[center + stride];
                let contrast = (value - before).abs();
                let low = value * 0.000_005;
                // Two narrow depth levels repeating A-B-A-B-A on a projected surface.
                covered(before)
                    && covered(after)
                    && (low..=value * 0.02).contains(&contrast)
                    && (before - after).abs() <= contrast * 0.25
                    && (values[center - 2 * stride] - value).abs() <= contrast * 0.25
                    && (values[center + 2 * stride] - value).abs() <= contrast * 0.25
            });
            report.alternating_depth_pixels += u64::from(alternating);
        }
    }
    report
}

pub fn coplanar(
    meshes: &SceneMeshes,
    world: &World,
    view: &ExtractedView,
) -> Option<CaptureCoplanarProbe> {
    let frustum = Frustum::from_clip_matrix(view.mapping_3d()?.world_to_clip_matrix())?;
    let mut triangles = Vec::new();
    let mut skipped_meshes = 0;
    let mut truncated = false;
    'meshes: for mesh in meshes.visible(world, view) {
        if mesh.unsupported_geometry {
            skipped_meshes += 1;
            continue;
        }
        for (index, points) in mesh.triangles() {
            if triangles.len() >= MAX_TRIANGLES {
                truncated = true;
                break 'meshes;
            }
            if let Some(triangle) = Triangle::new(mesh.uuid, index, points)
                && frustum.intersects_aabb(triangle.bounds)
            {
                triangles.push(triangle);
            }
        }
    }
    triangles.sort_by(|left, right| left.bounds.min().x.total_cmp(&right.bounds.min().x));
    let mut report = CaptureCoplanarProbe {
        checked_pairs: 0,
        skipped_meshes,
        truncated,
        candidates: Vec::new(),
    };
    'faces: for (index, first) in triangles.iter().enumerate() {
        for second in &triangles[index + 1..] {
            if second.bounds.min().x > first.bounds.max().x + PLANE_TOLERANCE {
                break;
            }
            if report.checked_pairs >= MAX_PAIRS {
                report.truncated = true;
                break 'faces;
            }
            report.checked_pairs += 1;
            if let Some(separation) = coplanar_overlap(first, second) {
                if report.candidates.len() == MAX_FINDINGS {
                    report.truncated = true;
                    break 'faces;
                }
                report.candidates.push(CaptureCoplanarPair {
                    entities: [first.uuid, second.uuid]
                        .map(|uuid| uuid.map(|uuid| uuid.to_string())),
                    triangles: [first.index, second.index],
                    plane_separation_meters: separation,
                });
            }
        }
    }
    Some(report)
}

struct Triangle {
    uuid: Option<nara::core::EntityUuid>,
    index: u32,
    points: [Vec3; 3],
    normal: Vec3,
    bounds: Aabb3d,
}

impl Triangle {
    fn new(uuid: Option<nara::core::EntityUuid>, index: u32, points: [Vec3; 3]) -> Option<Self> {
        let [first, second, third] = points;
        if !points.iter().all(|point| point.is_finite()) {
            return None;
        }
        let normal = (second - first).cross(third - first).try_normalize()?;
        let bounds = Aabb3d::new(first.min(second).min(third), first.max(second).max(third))?;
        Some(Self {
            uuid,
            index,
            points,
            normal,
            bounds,
        })
    }
}

fn coplanar_overlap(first: &Triangle, second: &Triangle) -> Option<f32> {
    if first.normal.dot(second.normal).abs() < 0.9999
        || (first.bounds.min() - second.bounds.max()).max_element() > PLANE_TOLERANCE
        || (second.bounds.min() - first.bounds.max()).max_element() > PLANE_TOLERANCE
    {
        return None;
    }
    let separation = |plane: &Triangle, other: &Triangle| {
        other
            .points
            .iter()
            .map(|&point| plane.normal.dot(point - plane.points[0]).abs())
            .fold(0.0_f32, f32::max)
    };
    let distance = separation(first, second).max(separation(second, first));
    if distance > PLANE_TOLERANCE {
        return None;
    }
    let drop_axis = first.normal.abs().max_position();
    let project = |triangle: &Triangle| {
        triangle.points.map(|point| {
            let point = point - first.points[0];
            match drop_axis {
                0 => Vec2::new(point.y, point.z),
                1 => Vec2::new(point.x, point.z),
                _ => Vec2::new(point.x, point.y),
            }
        })
    };
    let first_points = project(first);
    let second_points = project(second);
    let axes = [first_points, second_points]
        .into_iter()
        .flat_map(|points| {
            (0..3).map(move |index| (points[(index + 1) % 3] - points[index]).perp())
        });
    let overlaps = axes.filter_map(Vec2::try_normalize).all(|axis| {
        let limits = |face: [Vec2; 3]| {
            let [first, second, third] = face.map(|point| point.dot(axis));
            (first.min(second).min(third), first.max(second).max(third))
        };
        let (first_min, first_max) = limits(first_points);
        let (second_min, second_max) = limits(second_points);
        first_max.min(second_max) - first_min.max(second_min) > 1e-7
    });
    overlaps.then_some(distance)
}

/// BT.709 luma from the delivered sRGB channel bytes. Statistics range from zero to one.
pub fn luminance(pixels: &[u8]) -> CaptureLumaHistogram {
    let mut levels = [0_u64; 256];
    let mut sum = 0;
    let (pixels, _) = pixels.as_chunks::<4>();
    for &[red, green, blue, _] in pixels {
        let value =
            (2_126 * u32::from(red) + 7_152 * u32::from(green) + 722 * u32::from(blue) + 5_000)
                / 10_000;
        levels[value as usize] += 1;
        sum += u64::from(value);
    }
    let count = pixels.len() as u64;
    let normalize = |value: usize| value as f64 / 255.0;
    let percentile = |percent: u64| {
        let rank = (count * percent).div_ceil(100_u64).max(1);
        let mut seen = 0;
        levels
            .iter()
            .position(|level| {
                seen += level;
                seen >= rank
            })
            .map_or(0.0, normalize)
    };
    CaptureLumaHistogram {
        bins: std::array::from_fn(|bin| levels[bin * 16..(bin + 1) * 16].iter().sum()),
        min: levels
            .iter()
            .position(|&level| level != 0)
            .map_or(0.0, normalize),
        mean: sum as f64 / count.max(1) as f64 / 255.0,
        p50: percentile(50),
        p95: percentile(95),
        max: levels
            .iter()
            .rposition(|&level| level != 0)
            .map_or(0.0, normalize),
        clipped_white_ratio: (levels[254] + levels[255]) as f64 / count.max(1) as f64,
        crushed_black_ratio: (levels[0] + levels[1]) as f64 / count.max(1) as f64,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn face(points: [Vec3; 3]) -> Triangle {
        Triangle::new(None, 0, points).unwrap()
    }

    #[test]
    fn finds_nearly_coplanar_overlaps_but_not_a_shared_edge_or_separated_faces() {
        let original = face([Vec3::ZERO, Vec3::X, Vec3::Y]);
        let overlapping =
            face([Vec3::ZERO, Vec3::X, Vec3::Y].map(|point| point + Vec3::new(0.01, 0.0, 0.0001)));
        let edge = face([Vec3::X, Vec3::Y, Vec3::X + Vec3::Y]);
        let separated = face([Vec3::ZERO, Vec3::X, Vec3::Y].map(|point| point + Vec3::Z * 0.01));
        assert_eq!(coplanar_overlap(&original, &overlapping), Some(0.0001));
        assert!(coplanar_overlap(&original, &edge).is_none());
        assert!(coplanar_overlap(&original, &separated).is_none());
    }

    #[test]
    fn distinguishes_depth_discontinuities_from_alternating_plateaus() {
        let mut raster = vec![0.5; 7 * 7];
        raster[3 * 7 + 2] = 0.501;
        raster[3 * 7 + 4] = 0.501;
        raster[0] = 0.0;
        raster[1] = 0.0;
        let report = depth_edges(&raster, 7, 7, 4);
        assert_eq!(report.tested_pixels, 25);
        assert_eq!(report.discontinuity_pixels, 1);
        assert_eq!(report.alternating_depth_pixels, 1);
    }

    #[test]
    fn luminance_counts_dark_and_bright_pixels() {
        let report = luminance(&[0, 0, 0, 0, 255, 255, 255, 255]);
        assert_eq!((report.bins[0], report.bins[15]), (1, 1));
        assert_eq!(report.mean, 0.5);
        assert_eq!((report.p50, report.p95), (0.0, 1.0));
        assert_eq!(
            (report.crushed_black_ratio, report.clipped_white_ratio),
            (0.5, 0.5)
        );
    }
}
