use std::collections::{BTreeSet, HashMap, VecDeque};

use nara_asset::model::MeshAsset;
use nara_core::Vec2;
use nara_render_data_3d::{Lightmap3dSource, LightmapUvSet};

use super::{atlas, input};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LightmapUvRebakeReason {
    InvalidAtlasSize,
    InvalidUvRect,
    UnsupportedMesh,
    MissingChannel,
    NoDrawableTriangles,
    OutsideUnitSquare(usize),
    DegenerateGeometry(usize),
    Overlap,
    NoTexelCenter,
    InsufficientPadding { required_px: u32, deficit_px: u32 },
}

#[derive(Clone, Debug, PartialEq)]
pub struct LightmapUvPreflightReport {
    /// Uv1 is the second UV stream (DCC UV2). A missing stream is never substituted.
    pub uv_channel_used: LightmapUvSet,
    /// Area-equivalent linear texels per model-space unit after atlas placement.
    pub texel_density_min: f32,
    pub texel_density_max: f32,
    /// Empty texels to the atlas edge or between distinct charts, including diagonals.
    pub min_chart_padding_px: u32,
    /// Unique pairs in draw-triangle order, including overlaps within a chart.
    pub overlapping_triangles: Vec<[usize; 2]>,
    pub uncovered_triangles: Vec<usize>,
    /// Exact [x, y] texel coordinates, unique and in row-major order.
    pub overlap_heatmap_cells: Vec<[u16; 2]>,
    pub rebake_reasons: Vec<LightmapUvRebakeReason>,
    pub ready: bool,
}

/// Inspect one receiver before tracing, using its selected UV stream and the bake's
/// half-open raster rule. Supply the effective resolution (up to 2048) and the minimum
/// empty gap in texels. The final bake also checks collisions across receivers.
#[must_use]
pub fn preflight_lightmap_uvs(
    mesh: &MeshAsset,
    source: Lightmap3dSource,
    atlas_size: u32,
    required_padding_px: u32,
) -> LightmapUvPreflightReport {
    use LightmapUvRebakeReason as Reason;
    let mut report = LightmapUvPreflightReport {
        uv_channel_used: source.uv_set,
        texel_density_min: 0.0,
        texel_density_max: 0.0,
        min_chart_padding_px: 0,
        overlapping_triangles: Vec::new(),
        uncovered_triangles: Vec::new(),
        overlap_heatmap_cells: Vec::new(),
        rebake_reasons: Vec::new(),
        ready: false,
    };
    let reasons = &mut report.rebake_reasons;
    if !(1..=2048).contains(&atlas_size) {
        reasons.push(Reason::InvalidAtlasSize);
    }
    if !source.uv_rect.is_valid() {
        reasons.push(Reason::InvalidUvRect);
    }
    if !input::static_triangles(mesh) {
        reasons.push(Reason::UnsupportedMesh);
    }
    let Some(uvs) = input::receiver_uvs(mesh, source) else {
        reasons.push(Reason::MissingChannel);
        return report;
    };
    if !reasons.is_empty() {
        return report;
    }
    let size = atlas_size as usize;
    let mut charts = Vec::new();
    let mut edges = HashMap::new();
    let mut labels = vec![usize::MAX; size * size];
    let mut collisions = HashMap::<usize, Vec<usize>>::new();
    let mut pairs = BTreeSet::new();
    let mut minimum = f32::INFINITY;
    for (triangle, vertices) in mesh.draw_triangles().enumerate() {
        input::connect_chart(&mut charts, &mut edges, vertices);
        let uv = vertices.map(|i| uvs[i as usize]);
        if !uv
            .iter()
            .all(|v| v.cmpge(Vec2::ZERO).all() && v.cmple(Vec2::ONE).all())
        {
            reasons.push(Reason::OutsideUnitSquare(triangle));
            continue;
        }
        let [p, q, r] = vertices.map(|i| mesh.positions()[i as usize].as_dvec3());
        let area = (q - p).cross(r - p).length();
        if area == 0.0 {
            reasons.push(Reason::DegenerateGeometry(triangle));
            continue;
        }
        let uv = uv.map(|v| v * source.uv_rect.scale + source.uv_rect.offset);
        let [a, b, c] = uv.map(|v| v.as_dvec2());
        let ratio = (b - a).perp_dot(c - a).abs() / area;
        let density = (f64::from(atlas_size) * ratio.sqrt()) as f32;
        minimum = minimum.min(density);
        report.texel_density_max = report.texel_density_max.max(density);
        let face = atlas::UvTriangle {
            triangle,
            uv,
            chart: 0,
        };
        let covered = atlas::visit_texels(&face, size, |x, y, _| {
            let cell = y * size + x;
            let first = labels[cell];
            if first == usize::MAX {
                labels[cell] = triangle;
            } else {
                let others = collisions.entry(cell).or_insert_with(|| {
                    report.overlap_heatmap_cells.push([x as u16, y as u16]);
                    vec![first]
                });
                for &other in others.iter() {
                    pairs.insert([other, triangle]);
                }
                others.push(triangle);
            }
            Ok(())
        })
        .expect("preflight visitor is infallible");
        if !covered {
            report.uncovered_triangles.push(triangle);
        }
    }
    if minimum.is_finite() {
        report.texel_density_min = minimum;
    } else {
        reasons.push(Reason::NoDrawableTriangles);
    }
    if !pairs.is_empty() {
        reasons.push(Reason::Overlap);
        report.overlapping_triangles = pairs.into_iter().collect();
        report
            .overlap_heatmap_cells
            .sort_unstable_by_key(|&[x, y]| (y, x));
    } else {
        report.min_chart_padding_px = padding(labels, &mut charts, size);
    }
    if !report.uncovered_triangles.is_empty() {
        reasons.push(Reason::NoTexelCenter);
    }
    if report.min_chart_padding_px < required_padding_px {
        reasons.push(Reason::InsufficientPadding {
            required_px: required_padding_px,
            deficit_px: required_padding_px - report.min_chart_padding_px,
        });
    }
    report.ready = reasons.is_empty();
    report
}

// Grow all chart fronts simultaneously with the same eight neighbors as atlas dilation.
// Where two fronts meet, their distances sum to the number of empty texels in the gap.
fn padding(mut labels: Vec<usize>, charts: &mut [usize], size: usize) -> u32 {
    let mut queue = VecDeque::new();
    let mut gap = size;
    for (i, label) in labels.iter_mut().enumerate() {
        if *label != usize::MAX {
            *label = input::root(charts, *label);
            let (x, y) = (i % size, i / size);
            gap = gap.min(x).min(y).min(size - 1 - x).min(size - 1 - y);
            queue.push_back(i);
        }
    }
    if queue.is_empty() || gap == 0 {
        return 0;
    }
    let mut distance = vec![0u16; size * size];
    while let Some(i) = queue.pop_front() {
        if usize::from(distance[i]) >= gap {
            break;
        }
        for j in atlas::neighbors(i, size) {
            if labels[j] == usize::MAX {
                labels[j] = labels[i];
                distance[j] = distance[i] + 1;
                queue.push_back(j);
            } else if labels[j] != labels[i] {
                gap = gap.min(usize::from(distance[i] + distance[j]));
            }
        }
    }
    gap as u32
}

#[cfg(test)]
#[path = "../tests/unit/bake_lighting/preflight.rs"]
mod tests;
