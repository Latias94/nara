use super::resources::ContourArena;
use nara_core::Vec2;

#[derive(Default)]
pub(super) struct SeedRasterScratch {
    seeds: Vec<[f32; 4]>,
    // Keep double precision through the half-open crossing test.
    crossings: Vec<Vec<f64>>,
    coverage: Vec<i32>,
    touched: Vec<bool>,
}

impl SeedRasterScratch {
    /// Converts contours to the JFA seed layout. Scanline crossings fill the union by even-odd
    /// parity per contour. Each edge only visits texels in its dilated footprint, including seeds
    /// for subpixel contours whose interiors contain no texel centers.
    pub(super) fn rasterize(
        &mut self,
        extent: [u32; 2],
        field: [f32; 4],
        contours: &ContourArena,
    ) -> &[[f32; 4]] {
        let [width, height] = extent.map(|axis| axis as usize);
        let texel = Vec2::new(field[2], field[3]).as_dvec2();
        let origin = Vec2::new(field[0], field[1]).as_dvec2();
        let radius_squared = texel.length_squared() * 0.25;
        let margin = radius_squared.sqrt() / texel;
        let Self {
            seeds,
            crossings,
            coverage,
            touched,
        } = self;
        seeds.clear();
        seeds.resize(width * height, [0.0; 4]);
        crossings.resize_with(height.max(crossings.len()), Vec::new);
        // Consuming the coverage deltas below restores the zeroed scratch invariant,
        // including the sentinel column, even when the next frame uses another stride.
        coverage.resize((width + 1) * height, 0);
        touched.resize(height, false);
        for contour in contours.iter() {
            let (mut min_y, mut end_y) = (height, 0);
            for (&a, &b) in contour.iter().zip(contour.iter().cycle().skip(1)) {
                let mut a = (a.as_dvec2() - origin) / texel;
                let mut b = (b.as_dvec2() - origin) / texel;
                if a.y > b.y {
                    std::mem::swap(&mut a, &mut b);
                }
                let edge = b - a;
                // These bounds implement the half-open crossing test and ignore horizontal edges.
                let first = centers_before(a.y, height);
                let end = centers_before(b.y, height);
                if first < end {
                    min_y = min_y.min(first);
                    end_y = end_y.max(end);
                }
                for (row, crossings) in crossings[first..end].iter_mut().enumerate() {
                    let t = ((first + row) as f64 + 0.5 - a.y) / edge.y;
                    crossings.push(a.x + t * edge.x);
                }

                let weighted_edge = edge * texel;
                let length_squared = weighted_edge.length_squared();
                for y in centers_before(a.y - margin.y, height)
                    ..centers_before((b.y + margin.y).next_up(), height)
                {
                    let py = y as f64 + 0.5;
                    let (lo, hi) = if edge.y > 0.0 {
                        (
                            a.x + edge.x * ((py - margin.y - a.y) / edge.y).clamp(0.0, 1.0),
                            a.x + edge.x * ((py + margin.y - a.y) / edge.y).clamp(0.0, 1.0),
                        )
                    } else {
                        (a.x, b.x)
                    };
                    let start = centers_before(lo.min(hi) - margin.x, width);
                    let end = centers_before((lo.max(hi) + margin.x).next_up(), width);
                    for x in start..end {
                        let p = Vec2::new(x as f32 + 0.5, py as f32).as_dvec2();
                        let t = if length_squared > 0.0 {
                            (((p - a) * texel).dot(weighted_edge) / length_squared).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        let nearest = a + t * edge;
                        let distance = ((nearest - p) * texel).length_squared();
                        let seed = &mut seeds[y * width + x];
                        let limit = if seed[2] == 0.0 {
                            radius_squared
                        } else {
                            let previous = Vec2::new(seed[0], seed[1]).as_dvec2();
                            ((previous - p) * texel).length_squared()
                        };
                        if distance <= limit {
                            *seed = [nearest.x as f32, nearest.y as f32, 1.0, 0.0];
                        }
                    }
                }
            }
            for y in min_y..end_y {
                let crossings = &mut crossings[y];
                if crossings.is_empty() {
                    continue;
                }
                touched[y] = true;
                let row = &mut coverage[y * (width + 1)..][..width + 1];
                crossings.sort_unstable_by(f64::total_cmp);
                for interval in crossings.as_chunks::<2>().0.iter() {
                    row[centers_before(interval[0], width)] += 1;
                    row[centers_before(interval[1], width)] -= 1;
                }
                crossings.clear();
            }
        }
        for ((row, seeds), active) in coverage
            .chunks_exact_mut(width + 1)
            .zip(seeds.chunks_exact_mut(width))
            .zip(touched)
        {
            if !std::mem::take(active) {
                continue;
            }
            let mut covered = 0;
            row[width] = 0;
            for (delta, seed) in row.iter_mut().zip(seeds) {
                covered += std::mem::take(delta);
                seed[3] = if covered > 0 { 1.0 } else { 0.0 };
            }
        }
        seeds
    }
}

fn centers_before(coordinate: f64, extent: usize) -> usize {
    ((coordinate - 0.5).ceil() as usize).min(extent)
}

#[cfg(test)]
#[path = "../../../tests/unit/gpu/lighting/seed_raster/tests.rs"]
mod tests;
