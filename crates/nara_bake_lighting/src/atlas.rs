use std::collections::{BTreeSet, HashMap};

use nara_asset::{cooked::MAX_NPAK_ENTRY_BYTES, image::ImageExtent};
use nara_core::{Vec2, Vec4};
use nara_render_data::RenderLayers;
use nara_render_data_3d::{LightmapAtlas3d, LightmapPageLayout};

use super::{BakeError, environment::Environment, invalid, trace::Tracer};

pub(super) struct UvTriangle {
    pub(super) triangle: usize,
    pub(super) uv: [Vec2; 3],
    pub(super) chart: usize,
}

#[derive(Clone, Copy)]
struct Texel {
    face: usize,
    bary: Vec2,
}

pub(super) struct AtlasBake {
    pub(super) covered: usize,
    pub(super) atlas: Option<LightmapAtlas3d>,
}

pub(super) fn check_budget(size: u32, pages: usize) -> Result<(), BakeError> {
    let bytes_per_page = (size as usize)
        .checked_pow(2)
        .and_then(|n| n.checked_mul(size_of::<[u16; 4]>()))
        .ok_or_else(|| invalid("atlas size overflow"))?;
    if pages
        .checked_mul(bytes_per_page)
        .is_none_or(|bytes| bytes >= MAX_NPAK_ENTRY_BYTES)
    {
        return Err(invalid(format!(
            "{pages} lightmap atlas pages at {size}×{size} exceed the Cook entry byte budget; use a smaller atlas"
        )));
    }
    Ok(())
}

pub(super) fn bake(
    tracer: Option<&Tracer>,
    faces: &[UvTriangle],
    environments: &HashMap<RenderLayers, Environment>,
    size: u32,
    layout: LightmapPageLayout,
    stop: &impl Fn() -> bool,
) -> Result<AtlasBake, BakeError> {
    let width = size as usize;
    let texels = rasterize(faces, width, stop)?;
    let covered = texels.iter().filter(|texel| texel.is_some()).count();
    let Some(tracer) = tracer else {
        return Ok(AtlasBake {
            covered,
            atlas: None,
        });
    };
    let lighting_plan = tracer.resolve(&layout);
    let coefficient_count = if layout.directional { 4 } else { 1 };
    let mut pages = (0..layout.pages_per_set() as usize)
        .map(|page| {
            vec![
                if page == coefficient_count {
                    [1.0; 4]
                } else {
                    [0.0; 4]
                };
                texels.len()
            ]
        })
        .collect::<Vec<_>>();
    // Tiles borrow disjoint, row-major ranges in each page. Their placement is the
    // canonical merge order, independent of worker scheduling.
    let tile_len = width * 4;
    let mut tiles = (0..texels.len().div_ceil(tile_len))
        .map(|_| Vec::with_capacity(pages.len()))
        .collect::<Vec<_>>();
    for page in &mut pages {
        for (tile, range) in tiles.iter_mut().zip(page.chunks_mut(tile_len)) {
            tile.push(range);
        }
    }
    super::tiles::run(
        tiles.into_iter(),
        tracer.threads,
        stop,
        |tile, mut output, cancelled| {
            let start = tile * tile_len;
            for (local, texel) in texels[start..].iter().take(tile_len).enumerate() {
                let Some(texel) = texel else { continue };
                let triangle = faces[texel.face].triangle;
                let environment = &environments[&tracer.triangles[triangle].layers];
                let lighting = tracer.irradiance(
                    triangle,
                    texel.bary,
                    (start + local) as u64,
                    environment,
                    &lighting_plan,
                    cancelled,
                )?;
                for (page, coefficient) in output[..coefficient_count]
                    .iter_mut()
                    .zip(lighting.coefficients)
                {
                    page[local] = coefficient.extend(1.0).to_array();
                }
                if let Some(mask) = output.get_mut(coefficient_count) {
                    mask[local] = lighting.shadowmask;
                }
            }
            Ok(())
        },
    )?;
    for page in &mut pages {
        let pixels = denoise(tracer, faces, width, &texels, page, stop)?;
        *page = dilate(faces, width, &texels, pixels, stop)?;
    }
    let atlas = LightmapAtlas3d::from_gi_pages(ImageExtent::new(size, size), layout, pages)
        .map_err(invalid)?;
    Ok(AtlasBake {
        covered,
        atlas: Some(atlas),
    })
}

fn rasterize(
    faces: &[UvTriangle],
    size: usize,
    stop: &impl Fn() -> bool,
) -> Result<Vec<Option<Texel>>, BakeError> {
    let mut texels = vec![None; size * size];
    let mut uncovered: BTreeSet<_> = faces.iter().map(|face| face.chart).collect();
    for (face, triangle) in faces.iter().enumerate() {
        if stop() {
            return Err(BakeError::Interrupted);
        }
        let covered = visit_texels(triangle, size, stop, |x, y, bary| {
            let texel = &mut texels[y * size + x];
            if texel.is_some() {
                return Err(invalid(format!(
                    "overlapping lightmap UVs at texel ({x}, {y})"
                )));
            }
            *texel = Some(Texel { face, bary });
            Ok(())
        })?;
        if covered {
            uncovered.remove(&triangle.chart);
        }
    }
    if let Some(chart) = uncovered.first() {
        return Err(invalid(format!(
            "lightmap UV chart {chart} covers no texel centers; enlarge the chart or atlas"
        )));
    }
    Ok(texels)
}

pub(super) fn visit_texels(
    triangle: &UvTriangle,
    size: usize,
    stop: &dyn Fn() -> bool,
    mut visit: impl FnMut(usize, usize, Vec2) -> Result<(), BakeError>,
) -> Result<bool, BakeError> {
    let [a, b, c] = triangle.uv.map(|v| v.as_dvec2() * size as f64);
    let area = super::input::uv_area(triangle.uv)
        .ok_or_else(|| invalid("degenerate lightmap UVs"))?
        * (size as f64).powi(2);
    let min = (a.min(b).min(c) - 0.5).ceil().max(Vec2::ZERO.as_dvec2());
    let max = (a.max(b).max(c) - 0.5)
        .floor()
        .min(Vec2::splat((size - 1) as f32).as_dvec2());
    let mut covered = false;
    for y in min.y as usize..=max.y as usize {
        if stop() {
            return Err(BakeError::Interrupted);
        }
        for x in min.x as usize..=max.x as usize {
            let p = Vec2::new(x as f32 + 0.5, y as f32 + 0.5).as_dvec2();
            let w = [
                (c - b).perp_dot(p - b),
                (a - c).perp_dot(p - c),
                (b - a).perp_dot(p - a),
            ];
            let edges = [c - b, a - c, b - a];
            // The half-open edge rule assigns a shared center to exactly one triangle.
            if w.into_iter().zip(edges).all(|(w, edge)| {
                let w = w * area.signum();
                let edge = edge * area.signum();
                w > 0.0 || w == 0.0 && (edge.y > 0.0 || edge.y == 0.0 && edge.x < 0.0)
            }) {
                visit(x, y, Vec2::new((w[1] / area) as f32, (w[2] / area) as f32))?;
                covered = true;
            }
        }
    }
    Ok(covered)
}

fn denoise(
    tracer: &Tracer,
    faces: &[UvTriangle],
    size: usize,
    texels: &[Option<Texel>],
    pixels: &[[f32; 4]],
    stop: &impl Fn() -> bool,
) -> Result<Vec<[f32; 4]>, BakeError> {
    let mut result = pixels.to_vec();
    for (index, texel) in texels.iter().enumerate() {
        if index.is_multiple_of(size) && stop() {
            return Err(BakeError::Interrupted);
        }
        let Some(texel) = texel else {
            continue;
        };
        let face = &faces[texel.face];
        let normal = tracer.triangles[face.triangle].normal_at(texel.bary);
        let center = Vec4::from_array(pixels[index]);
        let mut minimum = center;
        let mut maximum = center;
        let mut weighted = center;
        let mut total = 1.0;
        for neighbor in neighbors(index, size) {
            let Some(other) = texels[neighbor] else {
                continue;
            };
            let other_face = &faces[other.face];
            if other_face.chart != face.chart {
                continue;
            }
            let other_normal = tracer.triangles[other_face.triangle].normal_at(other.bary);
            let color = Vec4::from_array(pixels[neighbor]);
            minimum = minimum.min(color);
            maximum = maximum.max(color);
            let difference = (color - center).abs().max_element()
                / (0.04 + center.truncate().abs().max_element() * 0.25);
            let weight =
                0.25 * normal.dot(other_normal).max(0.0).powi(8) / (1.0 + difference * difference);
            weighted += color * weight;
            total += weight;
        }
        // The weighted mean remains in the page's original channel range.
        result[index] = (weighted / total).clamp(minimum, maximum).to_array();
    }
    Ok(result)
}

fn dilate(
    faces: &[UvTriangle],
    size: usize,
    texels: &[Option<Texel>],
    mut pixels: Vec<[f32; 4]>,
    stop: &impl Fn() -> bool,
) -> Result<Vec<[f32; 4]>, BakeError> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Gutter {
        Chart(usize),
        Boundary,
    }
    let mut labels = texels
        .iter()
        .map(|texel| texel.map(|texel| Gutter::Chart(faces[texel.face].chart)))
        .collect::<Vec<_>>();
    let mut additions = Vec::new();
    for _ in 0..4 {
        for (index, label) in labels.iter().enumerate() {
            if index.is_multiple_of(size) && stop() {
                return Err(BakeError::Interrupted);
            }
            if label.is_some() {
                continue;
            }
            let mut adjacent =
                neighbors(index, size).filter_map(|i| labels[i].map(|label| (i, label)));
            if let Some((neighbor, first)) = adjacent.next() {
                // Equal-distance chart fronts leave an empty seam between their gutters.
                let label = if adjacent.all(|(_, label)| label == first) {
                    first
                } else {
                    Gutter::Boundary
                };
                additions.push((index, neighbor, label));
            }
        }
        for (index, neighbor, label) in additions.drain(..) {
            if let Gutter::Chart(_) = label {
                pixels[index] = pixels[neighbor];
            }
            labels[index] = Some(label);
        }
    }
    Ok(pixels)
}

pub(super) fn neighbors(index: usize, size: usize) -> impl Iterator<Item = usize> {
    let x = index % size;
    let y = index / size;
    (y.saturating_sub(1)..=(y + 1).min(size - 1))
        .flat_map(move |row| {
            (x.saturating_sub(1)..=(x + 1).min(size - 1)).map(move |column| row * size + column)
        })
        .filter(move |&other| other != index)
}

#[cfg(test)]
#[path = "../tests/unit/bake_lighting/atlas.rs"]
mod tests;
