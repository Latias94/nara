use super::{mip::Pixel, *};
use nara_asset::model::MeshTopology;
use nara_core::Color;

pub(super) fn validate(meshes: &[ImpostorSubMesh<'_>]) -> Result<(Vec3, f32), ImpostorBakeError> {
    let mut low = Vec3::splat(f32::INFINITY).as_dvec3();
    let mut high = -low;
    for m in meshes {
        let unit = |f: f32| (0.0..=1.0).contains(&f);
        if m.mesh.topology() != MeshTopology::TriangleList
            || !m.base_color.is_finite()
            || m.base_color.min_element() < 0.0
            || m.base_color.w > 1.0
            || !unit(m.metallic)
            || !unit(m.roughness)
            || match m.alpha_mode {
                AlphaMode::Opaque => false,
                AlphaMode::Mask { cutoff } => !unit(cutoff),
                AlphaMode::Blend(_) => true,
            }
        {
            return Err(ImpostorBakeError::InvalidSource);
        }
        let attrs = m.mesh.attributes();
        for tex in [m.base_color_map, m.normal_map, m.roughness_map]
            .into_iter()
            .flatten()
        {
            if tex.format() != ImageFormat::Rgba8
                || tex.tail_base_mip() != 0
                || attrs.tex_coords_0.is_none()
            {
                return Err(ImpostorBakeError::InvalidTexture);
            }
        }
        if [m.normal_map, m.roughness_map]
            .into_iter()
            .flatten()
            .any(|tex| tex.color_space() != ImageColorSpace::Linear)
            || (m.normal_map.is_some() && attrs.tangents.is_none())
        {
            return Err(ImpostorBakeError::InvalidTexture);
        }
        for &p in m.mesh.positions() {
            let p = p.as_dvec3();
            low = low.min(p);
            high = high.max(p);
        }
    }
    let center = low * 0.5 + high * 0.5;
    let radius = meshes
        .iter()
        .flat_map(|m| m.mesh.positions())
        .map(|p| p.as_dvec3().distance(center))
        .fold(0.0_f64, f64::max);
    let center = center.as_vec3();
    let radius = radius as f32;
    if !center.is_finite() || !radius.is_finite() || radius <= 0.0 {
        return Err(ImpostorBakeError::InvalidSource);
    }
    Ok((center, radius))
}

fn sample(texture: &ImageAsset, uv: Vec2) -> Vec4 {
    let level = texture.resident_base_mip();
    let index = |u: f32, n: u32| ((u.rem_euclid(1.0) * n as f32) as u32).min(n - 1) as usize;
    let offset = (index(uv.y, level.extent.height) * level.extent.width as usize
        + index(uv.x, level.extent.width))
        * 4;
    let [r, g, b, a] = level.bytes[offset..offset + 4]
        .try_into()
        .expect("validated RGBA8");
    if texture.color_space() == ImageColorSpace::Srgb {
        let c = Color::from_srgb_u8(r, g, b, a);
        Vec4::new(c.r, c.g, c.b, c.a)
    } else {
        Vec4::from_array([r, g, b, a].map(f32::from)) / 255.0
    }
}

// Match seasonal.3d.wesl, including WGSL fract for negative noise coordinates.
fn tree_noise(cell: Vec2) -> f32 {
    let v = cell.dot(Vec2::new(0.06711056, 0.00583715));
    (52.982_918 * (v - v.floor())).fract()
}

fn smoothstep(lo: f32, hi: f32, x: f32) -> f32 {
    let t = ((x - lo) / (hi - lo)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn safe_atan2(v: Vec2) -> f32 {
    if v.length_squared() > 1.0e-12 {
        v.y.atan2(v.x)
    } else {
        0.0
    }
}

fn blossom_floret_layer(
    uv: Vec2,
    scale: Vec2,
    seed: f32,
    base_r: f32,
    petal_amp: f32,
    min_keep: f32,
) -> f32 {
    let row = (uv.y * scale.y).floor();
    let stagger = 0.5 * (row - 2.0 * (row * 0.5).floor());
    let tile = Vec2::new(uv.x * scale.x + stagger, uv.y * scale.y);
    let cell = tile.floor();
    let keep = tree_noise(cell + Vec2::new(seed * 17.0, seed * 31.0));
    if keep < min_keep {
        return 0.0;
    }
    let offset = Vec2::new(
        tree_noise(cell + seed * 13.0),
        tree_noise(Vec2::new(cell.y, cell.x) - seed * 19.0),
    ) - 0.5;
    let p = (tile - cell) - 0.5 - 0.40 * offset;
    let spin = tree_noise(cell * 1.37 + seed) * std::f32::consts::TAU;
    let size_var = 0.84 + 0.30 * tree_noise(cell * 2.13 - seed);
    let angle = safe_atan2(p) + spin;
    let radius = (base_r + petal_amp * (5.0 * angle).cos()) * size_var;
    1.0 - smoothstep(radius - 0.032, radius + 0.032, p.length())
}

pub(crate) fn blossom_coverage(uv: Vec2, seed: f32) -> f32 {
    let edge_dist = uv.x.min(1.0 - uv.x).min(uv.y.min(1.0 - uv.y));
    let border_fade = smoothstep(0.015, 0.095, edge_dist);
    if border_fade <= 0.0 {
        return 0.0;
    }
    let centered = uv - 0.5;
    let card_angle = safe_atan2(centered) + seed * std::f32::consts::TAU;
    let puff_wobble = 1.0
        + 0.13 * (3.0 * card_angle + seed * 11.3).sin()
        + 0.07 * (5.0 * card_angle - seed * 7.1).cos();
    let outline = (centered * Vec2::new(1.94, 2.04)).length() / puff_wobble;
    let envelope = (1.0 - smoothstep(0.62, 0.94, outline)) * border_fade;

    let layer_main = blossom_floret_layer(uv, Vec2::new(3.8, 4.4), seed, 0.31, 0.078, 0.08);
    let rot_uv = Vec2::new(
        centered.x * 0.8021 - centered.y * 0.5972,
        centered.x * 0.5972 + centered.y * 0.8021,
    ) + 0.5;
    let layer_buds =
        blossom_floret_layer(rot_uv, Vec2::new(6.1, 6.8), seed + 0.37, 0.27, 0.068, 0.26);
    layer_main.max(layer_buds * 0.95) * envelope
}

pub(crate) fn blossom_depth_albedo(uv: Vec2, seed: f32, vertex_color: Vec3) -> Vec3 {
    let crown_ao = vertex_color
        .dot(Vec3::new(0.299, 0.587, 0.114))
        .clamp(0.35, 1.0);
    let micro = tree_noise((uv * 44.0).floor() + seed * 29.0);
    let blossom_depth = Vec3::new(0.75, 0.71, 0.90).lerp(
        Vec3::new(1.06, 1.01, 0.96),
        smoothstep(0.44, 0.94, crown_ao),
    );
    let petal_tone = 0.84 + (1.08 - 0.84) * (0.58 * seed + 0.42 * micro);
    (blossom_depth * (0.42 + 0.58 * crown_ao) * petal_tone).clamp(Vec3::ZERO, Vec3::ONE)
}

fn shade(
    m: &ImpostorSubMesh<'_>,
    [i, j, k]: [usize; 3],
    w: Vec3,
    face: Vec3,
    front_facing: bool,
    depth: f32,
) -> Option<Pixel> {
    let attrs = m.mesh.attributes();
    let uv = attrs
        .tex_coords_0
        .as_ref()
        .map_or(Vec2::ZERO, |v| v[i] * w.x + v[j] * w.y + v[k] * w.z);
    let color = if let Some(aux) = m.mesh.aux().filter(|a| a[i].part_flags & BLOSSOM != 0) {
        // Flower cards replace the leaf texture, including its alpha mask.
        let seed = (aux[i].cluster_id >> 20) as f32 / 4096.;
        let cutoff = match m.alpha_mode {
            AlphaMode::Mask { cutoff } => cutoff,
            _ => 0.5,
        };
        if blossom_coverage(uv, seed) < cutoff {
            return None;
        }
        if let Some(colors) = &attrs.colors {
            let vcolor = (colors[i] * w.x + colors[j] * w.y + colors[k] * w.z).truncate();
            blossom_depth_albedo(uv, seed, vcolor).extend(1.0)
        } else {
            let micro = tree_noise((uv * 44.0).floor() + seed * 29.0);
            let tone = (0.84 + (1.08 - 0.84) * (0.58 * seed + 0.42 * micro)).clamp(0.0, 1.0);
            Vec4::splat(tone)
        }
    } else {
        let mut color = m.base_color;
        if let Some(v) = &attrs.colors {
            color *= v[i] * w.x + v[j] * w.y + v[k] * w.z;
        }
        if let Some(tex) = m.base_color_map {
            color *= sample(tex, uv);
        }
        if let AlphaMode::Mask { cutoff } = m.alpha_mode
            && color.w < cutoff
        {
            return None;
        }
        color
    };
    // Match `pbr/fragment.wesl` (`facing_normal` & `tangent_frame`): flip vertex normal,
    // geometric fallback, and tangent handedness on back faces of double-sided geometry.
    let sign = if front_facing { 1.0 } else { -1.0 };
    let face = face * sign;
    let mut n = attrs.normals.as_ref().map_or(face, |v| {
        (v[i] * w.x + v[j] * w.y + v[k] * w.z)
            .try_normalize()
            .map_or(face, |n| n * sign)
    });
    if let (Some(tex), Some(v)) = (m.normal_map, &attrs.tangents) {
        let tangent = v[i] * w.x + v[j] * w.y + v[k] * w.z;
        let t = tangent.truncate();
        if let Some(t) = (t - n * n.dot(t)).try_normalize() {
            let b = n.cross(t) * (tangent.w.signum() * sign);
            let mapped = sample(tex, uv).truncate() * 2.0 - 1.0;
            n = (t * mapped.x + b * mapped.y + n * mapped.z)
                .try_normalize()
                .unwrap_or(n);
        }
    }
    let mut lighting = [255, 0, 0, 0];
    if let Some(aux) = m.mesh.aux() {
        let vertices = [i, j, k].map(|index| aux[index]);
        let mut mask = 0.;
        let mut transmission = 0.;
        let mut snow = 0.;
        let mut canopy_normal = Vec3::ZERO;
        for (vertex, weight) in vertices.into_iter().zip(w.to_array()) {
            snow += vertex.accumulation_weight * weight;
            if vertex.part_flags & IMPOSTOR_CANOPY_PARTS != 0 {
                mask += weight;
                transmission += (1. - vertex.thickness) * weight;
                canopy_normal += Vec3::from_array(vertex.geo_normal) * weight;
            }
        }
        // Seasonal cards use the same outward crown normal on both faces.
        n = canopy_normal.try_normalize().unwrap_or(n);
        lighting = [255, unorm(mask), unorm(transmission), unorm(snow)];
    }
    let rough = m.roughness * m.roughness_map.map_or(1.0, |tex| sample(tex, uv).y);
    let [r, g, b, _] = Color::rgb(color.x, color.y, color.z).to_srgb_u8();
    let [u, v] = encode_impostor_normal(n);
    Some(Pixel {
        rgb: [r, g, b],
        data: [u, v, unorm(depth), unorm(rough)],
        lighting,
        coverage: 1.0,
    })
}

// Eight fractional bits. With the validated cell limit all edge products fit i64.
const SUB: i64 = 256;
type Point = [i64; 2];
fn edge(a: Point, b: Point, p: Point) -> i64 {
    (b[0] - a[0]) * (p[1] - a[1]) - (b[1] - a[1]) * (p[0] - a[0])
}
// Positive signed area in y-down image coordinates. Horizontal top edges go right.
fn top_left(a: Point, b: Point) -> bool {
    b[1] < a[1] || (b[1] == a[1] && b[0] > a[0])
}

pub(super) fn draw(
    m: &OctahedralImpostorManifest,
    basis: ImpostorViewBasis,
    meshes: &[ImpostorSubMesh<'_>],
    blossom_layer: Option<bool>,
) -> Vec<Pixel> {
    let size = m.config.cell_size as usize;
    let g = m.config.gutter_px as usize;
    let mut pixels = vec![Pixel::default(); size * size];
    let mut winners = vec![(u32::MAX, usize::MAX); pixels.len()];
    let center_f64 = m.center.as_dvec3();
    let radius_f64 = f64::from(m.radius);
    let right_f64 = basis.right.as_dvec3();
    let up_f64 = basis.up.as_dvec3();
    let view_f64 = basis.view.as_dvec3();
    let inner = (size - 2 * g) as f64;
    let half_sub = SUB as f64 * 0.5;
    let tris = meshes
        .iter()
        .flat_map(|src| src.mesh.draw_triangles().map(move |tri| (src, tri)));
    for (primitive, (src, tri)) in tris.enumerate() {
        let mut ids = tri.map(|i| i as usize);
        // Part and cluster are constant over a card. Sky depth includes both layers.
        if let Some(flowers) = blossom_layer
            && flowers
                != src
                    .mesh
                    .aux()
                    .is_some_and(|a| a[ids[0]].part_flags & BLOSSOM != 0)
        {
            continue;
        }
        let v = ids.map(|i| (src.mesh.positions()[i].as_dvec3() - center_f64) / radius_f64);
        let Some(face) = (v[1] - v[0]).cross(v[2] - v[0]).as_vec3().try_normalize() else {
            continue;
        };
        let mut points = v.map(|p| {
            [p.dot(right_f64), -p.dot(up_f64)]
                .map(|x| ((size as f64 + x * inner) * half_sub).round() as i64)
        });
        let mut depths = v.map(|p| 0.5 - 0.5 * p.dot(view_f64));
        let area = edge(points[0], points[1], points[2]);
        if area == 0 {
            continue;
        }
        // In y-down screen space, negative signed area corresponds to front-facing CCW geometry.
        let front_facing = area < 0;
        if front_facing {
            points.swap(1, 2);
            depths.swap(1, 2);
            ids.swap(1, 2);
        }
        let [a, b, c] = points;
        let edges = [(b, c), (c, a), (a, b)];
        let inclusive = edges.map(|(a, b)| top_left(a, b));
        let limits = |axis: usize| {
            let [a, b, c] = points.map(|p| p[axis].div_euclid(SUB));
            let lo = a.min(b).min(c).max(g as i64);
            let hi = a.max(b).max(c).min((size - g - 1) as i64);
            if lo > hi {
                0..0
            } else {
                lo as usize..(hi as usize + 1)
            }
        };
        for y in limits(1) {
            for x in limits(0) {
                let p = [x, y].map(|q| q as i64 * SUB + SUB / 2);
                let weights = edges.map(|(a, b)| edge(a, b, p));
                if (0..3).any(|i| weights[i] < 0 || (weights[i] == 0 && !inclusive[i])) {
                    continue;
                }
                let w = weights.map(|v| v as f64 / area.abs() as f64);
                let z =
                    (depths[0] + w[1] * (depths[1] - depths[0]) + w[2] * (depths[2] - depths[0]))
                        .clamp(0.0, 1.0);
                // Quantize to D24 before resolving equal depths by source primitive ordinal.
                let key = ((z * 16_777_215.0).round() as u32, primitive);
                let index = y * size + x;
                if key < winners[index]
                    && let Some(pixel) = shade(
                        src,
                        ids,
                        Vec3::from_array(w.map(|f| f as f32)),
                        face,
                        front_facing,
                        z as f32,
                    )
                {
                    pixels[index] = pixel;
                    winners[index] = key;
                }
            }
        }
    }
    pixels
}

// Fixed upper-hemisphere depth maps share the exact mask, top-left and tie rules
// with atlas rasterization. Independent of the authored grid and frame order.
const SKY_SIZE: usize = 128;
pub(super) struct SkyDepth {
    basis: ImpostorViewBasis,
    depth: Vec<u8>,
}

pub(super) fn sky_depths(
    mut manifest: OctahedralImpostorManifest,
    meshes: &[ImpostorSubMesh<'_>],
) -> [SkyDepth; 9] {
    manifest.config.cell_size = SKY_SIZE as u32;
    manifest.config.gutter_px = 0;
    [
        (0, 2, 0),
        (1, 1, 0),
        (-1, 1, 0),
        (0, 1, 1),
        (0, 1, -1),
        (2, 1, 2),
        (-2, 1, 2),
        (2, 1, -2),
        (-2, 1, -2),
    ]
    .map(|(x, y, z)| {
        let view = Vec3::new(x as f32, y as f32, z as f32).normalize();
        let right = Vec3::Y.cross(view).try_normalize().unwrap_or(Vec3::X);
        let basis = ImpostorViewBasis {
            view,
            right,
            up: view.cross(right),
        };
        let depth = draw(&manifest, basis, meshes, None)
            .into_iter()
            .map(|p| if p.coverage > 0. { p.data[2] } else { 255 })
            .collect();
        SkyDepth { basis, depth }
    })
}

pub(super) fn ambient_visibility(
    pixels: &mut [Pixel],
    c: OctahedralImpostorBakeConfig,
    basis: ImpostorViewBasis,
    sky: &[SkyDepth; 9],
) {
    let size = c.cell_size as usize;
    let coord =
        |i: usize| (2. * i as f64 + 1. - size as f64) / f64::from(c.cell_size - 2 * c.gutter_px);
    let texel = |v: f64| (((v + 1.) * (SKY_SIZE as f64 * 0.5)) as usize).min(SKY_SIZE - 1);
    for (i, p) in pixels.iter_mut().enumerate() {
        if p.coverage == 0. {
            continue;
        }
        let point = basis.right.as_dvec3() * coord(i % size)
            - basis.up.as_dvec3() * coord(i / size)
            + basis.view.as_dvec3() * (1. - 2. * f64::from(p.data[2]) / 255.);
        let mut blocked = 0;
        for map in sky {
            let x = texel(point.dot(map.basis.right.as_dvec3()));
            let y = texel(-point.dot(map.basis.up.as_dvec3()));
            let z = ((1. - point.dot(map.basis.view.as_dvec3())) * 127.5).round() as u8;
            // Skip the quantized surface itself and one sky texel of reprojection error.
            if z.saturating_sub(map.depth[y * SKY_SIZE + x]) > 4 {
                blocked += 1;
            }
        }
        // Retain indirect bounce in fully enclosed foliage. Integer accumulation
        // keeps the visibility byte independent of SIMD reduction order.
        p.lighting[0] = 255 - 18 * blocked;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn impostor_blossom_cloud_matches_seasonal_shader_and_fades_all_edges() {
        // Exact domain safety at card center (0.5, 0.5) where centered = (0, 0).
        let center_alpha = blossom_coverage(Vec2::splat(0.5), 0.147_460_94);
        assert!(center_alpha.is_finite() && (0.0..=1.0).contains(&center_alpha));

        // Exact Yamazakura 1717 cluster 553 seed (0.1474609375) and representative cluster seeds:
        // all 4 UV edges must stay strictly below the 0.42 cutout threshold so blossoms never
        // clip squarely against card borders.
        let seeds = [0.0_f32, 0.147_460_94, 0.3125, 0.5, 0.734_375, 0.999];
        for seed in seeds {
            for i in 0..=100 {
                let t = i as f32 / 100.0;
                for uv in [
                    Vec2::new(0.0, t),
                    Vec2::new(1.0, t),
                    Vec2::new(t, 0.0),
                    Vec2::new(t, 1.0),
                    Vec2::new(0.015, t),
                    Vec2::new(0.985, t),
                ] {
                    let a = blossom_coverage(uv, seed);
                    assert!(
                        a.is_finite() && a < 0.05,
                        "seed={seed} uv={uv:?} clipped at card edge with alpha={a}"
                    );
                }
            }
        }

        // Verify parity with seasonal.3d.wesl 2-layer sakura cloud inside the card:
        // dense interior clouds pass the 0.42 cutout and differ from old 5x7 sparse dots.
        let mut covered = 0usize;
        let samples = 40usize;
        for y in 0..samples {
            for x in 0..samples {
                let uv = Vec2::new(
                    (x as f32 + 0.5) / samples as f32,
                    (y as f32 + 0.5) / samples as f32,
                );
                let a = blossom_coverage(uv, 0.147_460_94);
                assert!(a.is_finite() && (0.0..=1.0).contains(&a));
                if a >= 0.42 {
                    covered += 1;
                }
            }
        }
        let frac = covered as f32 / (samples * samples) as f32;
        assert!(
            (0.20..=0.55).contains(&frac),
            "impostor blossom cloud coverage fraction {frac:.3} outside expected puff range"
        );

        // Verify cool-lavender hollow to warm-blush sunlit crown depth tint parity.
        let hollow = blossom_depth_albedo(Vec2::new(0.4, 0.45), 0.25, Vec3::splat(0.45));
        let sunlit = blossom_depth_albedo(Vec2::new(0.4, 0.45), 0.25, Vec3::splat(0.95));
        assert!(sunlit.x > hollow.x + 0.15);
        assert!(
            hollow.z / hollow.x > sunlit.z / sunlit.x + 0.10,
            "hollow ({hollow:?}) should be cooler lavender than sunlit crown ({sunlit:?})"
        );
    }
}
