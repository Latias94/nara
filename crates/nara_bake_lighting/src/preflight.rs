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
    DegenerateUv(usize),
    BudgetExceeded,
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
    pub overlap_count: u64,
    /// True only when known pairs did not fit the example list.
    pub pairs_truncated: bool,
    /// Counts are lower bounds when a work or storage limit stopped the scan.
    pub scan_incomplete: bool,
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
    preflight_with_cancel(mesh, source, atlas_size, required_padding_px, &|| false)
        .expect("non-cancellable preflight")
}
pub fn preflight_with_cancel(
    mesh: &MeshAsset,
    source: Lightmap3dSource,
    atlas_size: u32,
    required_padding_px: u32,
    stop: &dyn Fn() -> bool,
) -> Result<LightmapUvPreflightReport, super::BakeError> {
    use LightmapUvRebakeReason as Reason;
    let mut report = LightmapUvPreflightReport {
        uv_channel_used: source.uv_set,
        texel_density_min: 0.0,
        texel_density_max: 0.0,
        min_chart_padding_px: 0,
        overlapping_triangles: Vec::new(),
        overlap_count: 0,
        pairs_truncated: false,
        scan_incomplete: false,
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
        return Ok(report);
    };
    if !reasons.is_empty() {
        return Ok(report);
    }
    let size = atlas_size as usize;
    let mut charts = Vec::new();
    let mut edges = HashMap::new();
    let mut labels = vec![usize::MAX; size * size];
    // A cell stores sparse blocks of 64 prior face IDs. Union them once per new
    // triangle to count distinct pairs even when many texels coincide.
    const PAIRS: usize = 1024;
    let mut collisions = HashMap::<usize, Vec<(usize, u64)>>::new();
    let mut blocks = 0usize;
    let mut work = 128 * 1024 * 1024usize;
    let mut hits = std::collections::BTreeMap::<usize, u64>::new();
    let mut pairs = BTreeSet::new();
    let mut minimum = f32::INFINITY;
    for (triangle, vertices) in mesh.draw_triangles().enumerate() {
        if stop() {
            return Err(super::BakeError::Interrupted);
        }
        if triangle >= 262144 {
            report.scan_incomplete = true;
            break;
        }
        hits.clear();
        input::connect_chart(&mut charts, &mut edges, vertices);
        let uv = vertices.map(|i| uvs[i as usize]);
        if !uv
            .iter()
            .all(|v| v.cmpge(Vec2::ZERO).all() && v.cmple(Vec2::ONE).all())
        {
            reasons.push(Reason::OutsideUnitSquare(triangle));
            continue;
        }
        let Some((area, _)) = input::geometry(vertices.map(|i| mesh.positions()[i as usize]))
        else {
            reasons.push(Reason::DegenerateGeometry(triangle));
            continue;
        };
        let uv = uv.map(|v| v * source.uv_rect.scale + source.uv_rect.offset);
        let Some(signed) = input::uv_area(uv) else {
            reasons.push(Reason::DegenerateUv(triangle));
            continue;
        };
        let ratio = signed.abs() / area;
        let [a, b, c] = uv;
        let span = ((a.max(b).max(c) - a.min(b).min(c)) * size as f32).ceil();
        let cost = (span.x as usize + 1) * (span.y as usize + 1);
        if cost > work {
            report.scan_incomplete = true;
            break;
        }
        work -= cost;
        let density = (f64::from(atlas_size) * ratio.sqrt()) as f32;
        minimum = minimum.min(density);
        report.texel_density_max = report.texel_density_max.max(density);
        let face = atlas::UvTriangle {
            triangle,
            uv,
            chart: 0,
        };
        let covered = atlas::visit_texels(&face, size, stop, |x, y, _| {
            let cell = y * size + x;
            let first = labels[cell];
            if first == usize::MAX {
                labels[cell] = triangle;
            } else {
                let history = collisions.entry(cell).or_insert_with(|| {
                    report.overlap_heatmap_cells.push([x as u16, y as u16]);
                    blocks += 1;
                    vec![(first / 64, 1u64 << (first % 64))]
                });
                if history.len() > work || blocks >= 1_048_576 {
                    return Err(super::invalid("UV preflight work budget exceeded"));
                }
                work -= history.len();
                for &(block, bits) in history.iter() {
                    *hits.entry(block).or_default() |= bits;
                }
                if history.last().is_none_or(|p| p.0 != triangle / 64) {
                    history.push((triangle / 64, 0));
                    blocks += 1;
                }
                history.last_mut().unwrap().1 |= 1u64 << (triangle % 64);
            }
            Ok(())
        });
        for (&block, &bits) in &hits {
            report.overlap_count += u64::from(bits.count_ones());
            let mut bits = bits;
            while bits != 0 && pairs.len() < PAIRS {
                pairs.insert([block * 64 + bits.trailing_zeros() as usize, triangle]);
                bits &= bits - 1;
            }
        }
        report.pairs_truncated = report.overlap_count > pairs.len() as u64;
        let covered = match covered {
            Ok(c) => c,
            Err(super::BakeError::Interrupted) => return Err(super::BakeError::Interrupted),
            Err(_) => {
                report.scan_incomplete = true;
                break;
            }
        };
        if !covered {
            report.uncovered_triangles.push(triangle);
        }
    }
    if report.scan_incomplete {
        reasons.push(Reason::BudgetExceeded);
    }
    if minimum.is_finite() {
        report.texel_density_min = minimum;
    } else if !report.scan_incomplete {
        reasons.push(Reason::NoDrawableTriangles);
    }
    if !pairs.is_empty() {
        reasons.push(Reason::Overlap);
        report.overlapping_triangles = pairs.into_iter().collect();
        report
            .overlap_heatmap_cells
            .sort_unstable_by_key(|&[x, y]| (y, x));
    } else if !report.scan_incomplete {
        report.min_chart_padding_px = padding(labels, &mut charts, size, stop)?;
    }
    if !report.uncovered_triangles.is_empty() {
        reasons.push(Reason::NoTexelCenter);
    }
    if !report.scan_incomplete && report.min_chart_padding_px < required_padding_px {
        reasons.push(Reason::InsufficientPadding {
            required_px: required_padding_px,
            deficit_px: required_padding_px - report.min_chart_padding_px,
        });
    }
    report.ready = reasons.is_empty();
    Ok(report)
}

// Grow all chart fronts simultaneously with the same eight neighbors as atlas dilation.
// Where two fronts meet, their distances sum to the number of empty texels in the gap.
fn padding(
    mut labels: Vec<usize>,
    charts: &mut [usize],
    size: usize,
    stop: &dyn Fn() -> bool,
) -> Result<u32, super::BakeError> {
    let mut queue = VecDeque::new();
    let mut gap = size;
    for (i, label) in labels.iter_mut().enumerate() {
        if i % 4096 == 0 && stop() {
            return Err(super::BakeError::Interrupted);
        }
        if *label != usize::MAX {
            *label = input::root(charts, *label);
            let (x, y) = (i % size, i / size);
            gap = gap.min(x).min(y).min(size - 1 - x).min(size - 1 - y);
            queue.push_back(i);
        }
    }
    if queue.is_empty() || gap == 0 {
        return Ok(0);
    }
    let mut distance = vec![0u16; size * size];
    while let Some(i) = queue.pop_front() {
        if stop() {
            return Err(super::BakeError::Interrupted);
        }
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
    Ok(gap as u32)
}

#[cfg(test)]
#[path = "../tests/unit/bake_lighting/preflight.rs"]
mod tests;
