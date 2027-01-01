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

fn blossom_coverage(uv: Vec2, seed: f32) -> f32 {
    let tile = uv * Vec2::new(5., 7.);
    let cell = tile.floor();
    let offset = Vec2::new(
        tree_noise(cell + seed),
        tree_noise(Vec2::new(cell.y, cell.x) - seed),
    ) - 0.5;
    let p = tile - cell - 0.5 - offset * 0.38;
    let angle = p.y.atan2(p.x) + seed * std::f32::consts::TAU;
    let radius = 0.27 + 0.076 * (5. * angle).cos();
    let outline = ((uv - 0.5) * Vec2::new(1.7, 1.95)).length();
    let falloff = |low: f32, high: f32, x: f32| {
        let t = ((x - low) / (high - low)).clamp(0., 1.);
        1. - t * t * (3. - 2. * t)
    };
    falloff(radius - 0.025, radius + 0.025, p.length()) * falloff(0.72, 0.97, outline)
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
        let micro = tree_noise((uv * 88.).floor() + seed * 29.);
        Vec4::splat(0.68 + 0.32 * micro)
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
