use nara_asset::image::ImageExtent;
use nara_core::{Vec2, Vec3};
use nara_render_data::LightmapAtlas3d;

use super::{BakeError, invalid, trace::Tracer};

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

pub(super) fn bake(
    tracer: &Tracer,
    faces: &[UvTriangle],
    size: u32,
    dry_run: bool,
    stop: &impl Fn() -> bool,
) -> Result<AtlasBake, BakeError> {
    let width = size as usize;
    let texels = rasterize(faces, width, stop)?;
    let covered = texels.iter().filter(|texel| texel.is_some()).count();
    if covered == 0 {
        return Err(invalid("no lightmap UV triangles cover texel centers"));
    }
    if dry_run {
        return Ok(AtlasBake {
            covered,
            atlas: None,
        });
    }
    let mut radiance = vec![Vec3::ZERO; texels.len()];
    for (index, texel) in texels.iter().enumerate() {
        if let Some(texel) = texel {
            radiance[index] =
                tracer.irradiance(faces[texel.face].triangle, texel.bary, index as u64, stop)?;
        }
    }
    let pixels = denoise(tracer, faces, width, &texels, &radiance, stop)?;
    let pixels = dilate(width, &texels, pixels, stop)?;
    let atlas = LightmapAtlas3d::from_hdr_pixels(ImageExtent::new(size, size), vec![pixels])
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
    for (face, triangle) in faces.iter().enumerate() {
        if stop() {
            return Err(BakeError::Interrupted);
        }
        let [a, b, c] = triangle.uv.map(|uv| uv * size as f32);
        let area = (b - a).perp_dot(c - a);
        if area == 0.0 {
            continue;
        }
        let min = (a.min(b).min(c) - Vec2::splat(0.5)).ceil().max(Vec2::ZERO);
        let max = (a.max(b).max(c) - Vec2::splat(0.5))
            .floor()
            .min(Vec2::splat((size - 1) as f32));
        for y in min.y as usize..=max.y as usize {
            for x in min.x as usize..=max.x as usize {
                let p = Vec2::new(x as f32 + 0.5, y as f32 + 0.5);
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
                    let texel = &mut texels[y * size + x];
                    if texel.is_some() {
                        return Err(invalid(format!(
                            "overlapping lightmap UVs at texel ({x}, {y})"
                        )));
                    }
                    *texel = Some(Texel {
                        face,
                        bary: Vec2::new(w[1], w[2]) / area,
                    });
                }
            }
        }
    }
    Ok(texels)
}

fn denoise(
    tracer: &Tracer,
    faces: &[UvTriangle],
    size: usize,
    texels: &[Option<Texel>],
    pixels: &[Vec3],
    stop: &impl Fn() -> bool,
) -> Result<Vec<[f32; 4]>, BakeError> {
    let mut result = vec![[0.0; 4]; texels.len()];
    for (index, texel) in texels.iter().enumerate() {
        if index.is_multiple_of(size) && stop() {
            return Err(BakeError::Interrupted);
        }
        let Some(texel) = texel else {
            continue;
        };
        let face = &faces[texel.face];
        let normal = tracer.triangles[face.triangle].normal_at(texel.bary);
        let center = pixels[index];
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
            let color = pixels[neighbor];
            let difference =
                (color - center).abs().max_element() / (0.04 + center.max_element() * 0.25);
            let weight =
                0.25 * normal.dot(other_normal).max(0.0).powi(8) / (1.0 + difference * difference);
            weighted += color * weight;
            total += weight;
        }
        result[index] = (weighted / total)
            .min(Vec3::splat(65_504.0))
            .extend(1.0)
            .to_array();
    }
    Ok(result)
}

fn dilate(
    size: usize,
    texels: &[Option<Texel>],
    mut pixels: Vec<[f32; 4]>,
    stop: &impl Fn() -> bool,
) -> Result<Vec<[f32; 4]>, BakeError> {
    let mut filled = texels.iter().map(Option::is_some).collect::<Vec<_>>();
    let mut additions = Vec::new();
    for _ in 0..4 {
        for (index, present) in filled.iter().enumerate() {
            if index.is_multiple_of(size) && stop() {
                return Err(BakeError::Interrupted);
            }
            if !present && let Some(neighbor) = neighbors(index, size).find(|&i| filled[i]) {
                additions.push((index, neighbor));
            }
        }
        for (index, neighbor) in additions.drain(..) {
            pixels[index] = pixels[neighbor];
            filled[index] = true;
        }
    }
    Ok(pixels)
}

fn neighbors(index: usize, size: usize) -> impl Iterator<Item = usize> {
    let x = index % size;
    let y = index / size;
    (y.saturating_sub(1)..=(y + 1).min(size - 1))
        .flat_map(move |row| {
            (x.saturating_sub(1)..=(x + 1).min(size - 1)).map(move |column| row * size + column)
        })
        .filter(move |&other| other != index)
}
