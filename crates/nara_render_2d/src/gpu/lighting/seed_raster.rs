use nara_core::Vec2;

/// Converts contours to the JFA seed layout. Scanline crossings fill the union by even-odd
/// parity per contour. Each edge only visits texels in its dilated footprint, including seeds
/// for subpixel contours whose interiors contain no texel centers.
pub(super) fn rasterize(
    extent: [u32; 2],
    field: [f32; 4],
    contours: &[Vec<Vec2>],
) -> Vec<[f32; 4]> {
    let [width, height] = extent.map(|axis| axis as usize);
    let texel = Vec2::new(field[2], field[3]).as_dvec2();
    let origin = Vec2::new(field[0], field[1]).as_dvec2();
    let radius_squared = texel.length_squared() * 0.25;
    let margin = radius_squared.sqrt() / texel;
    let mut seeds = vec![[0.0; 4]; width * height];
    let mut crossings = vec![Vec::new(); height];
    let mut coverage = vec![0i32; (width + 1) * height];

    for contour in contours {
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
        for (row, crossings) in coverage.chunks_exact_mut(width + 1).zip(&mut crossings) {
            crossings.sort_unstable_by(f64::total_cmp);
            for interval in crossings.chunks_exact(2) {
                row[centers_before(interval[0], width)] += 1;
                row[centers_before(interval[1], width)] -= 1;
            }
            crossings.clear();
        }
    }
    for (row, seeds) in coverage
        .chunks_exact(width + 1)
        .zip(seeds.chunks_exact_mut(width))
    {
        let mut covered = 0;
        for (&delta, seed) in row.iter().zip(seeds) {
            covered += delta;
            seed[3] = if covered > 0 { 1.0 } else { 0.0 };
        }
    }
    seeds
}

fn centers_before(coordinate: f64, extent: usize) -> usize {
    ((coordinate - 0.5).ceil() as usize).min(extent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scanline_parity_preserves_concave_interiors_and_subpixel_edges() {
        let concave = [
            [1.0, 1.0],
            [6.0, 1.0],
            [6.0, 3.0],
            [3.0, 3.0],
            [3.0, 6.0],
            [1.0, 6.0],
        ]
        .map(Vec2::from_array)
        .to_vec();
        let narrow = [[4.2, 4.3], [4.3, 4.3], [4.3, 5.7], [4.2, 5.7]]
            .map(Vec2::from_array)
            .to_vec();
        let seeds = rasterize([8, 8], [0.0, 0.0, 1.0, 1.0], &[concave, narrow]);
        assert_eq!(seeds[2 * 8 + 4][3], 1.0);
        assert_eq!(seeds[4 * 8 + 2][3], 1.0);
        assert_eq!(seeds[4 * 8 + 4], [4.3, 4.5, 1.0, 0.0]);
        assert_eq!(seeds[6 * 8 + 6], [0.0; 4]);
    }
}
