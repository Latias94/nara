use super::{mip::Pixel, *};
use nara_asset::model::MeshTopology;
use nara_core::Color;

pub(super) fn validate(meshes: &[ImpostorSubMesh<'_>]) -> Result<(Vec3, f32), ImpostorBakeError> {
    let mut low = Vec3::splat(f32::INFINITY);
    let mut high = -low;
    for m in meshes {
        let unit = |f: f32| (0.0..=1.0).contains(&f);
        if m.mesh.topology() != MeshTopology::TriangleList
            || !m.base_color.is_finite()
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
            low = low.min(p);
            high = high.max(p);
        }
    }
    let center = low * 0.5 + high * 0.5;
    let radius = meshes
        .iter()
        .flat_map(|m| m.mesh.positions())
        .map(|p| p.distance(center))
        .fold(0.0, f32::max);
    if !radius.is_finite() || radius <= 0.0 {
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

fn shade(
    m: &ImpostorSubMesh<'_>,
    [i, j, k]: [usize; 3],
    w: Vec3,
    face: Vec3,
    depth: f32,
) -> Option<Pixel> {
    let attrs = m.mesh.attributes();
    let uv = attrs
        .tex_coords_0
        .as_ref()
        .map_or(Vec2::ZERO, |v| v[i] * w.x + v[j] * w.y + v[k] * w.z);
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
    let mut n = attrs.normals.as_ref().map_or(face, |v| {
        (v[i] * w.x + v[j] * w.y + v[k] * w.z)
            .try_normalize()
            .unwrap_or(face)
    });
    if let (Some(tex), Some(v)) = (m.normal_map, &attrs.tangents) {
        let tangent = v[i] * w.x + v[j] * w.y + v[k] * w.z;
        let t = tangent.truncate();
        if let Some(t) = (t - n * n.dot(t)).try_normalize() {
            let b = n.cross(t) * tangent.w.signum();
            let mapped = sample(tex, uv).truncate() * 2.0 - 1.0;
            n = (t * mapped.x + b * mapped.y + n * mapped.z)
                .try_normalize()
                .unwrap_or(n);
        }
    }
    let rough = m.roughness * m.roughness_map.map_or(1.0, |tex| sample(tex, uv).y);
    let [r, g, b, _] = Color::rgb(color.x, color.y, color.z).to_srgb_u8();
    let [u, v] = encode_impostor_normal(n);
    Some(Pixel {
        rgb: [r, g, b],
        data: [u, v, unorm(depth), unorm(rough)],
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
) -> Vec<Pixel> {
    let size = m.config.cell_size as usize;
    let g = m.config.gutter_px as usize;
    let mut pixels = vec![Pixel::default(); size * size];
    let mut winners = vec![(u32::MAX, usize::MAX); pixels.len()];
    let tris = meshes
        .iter()
        .flat_map(|src| src.mesh.draw_triangles().map(move |tri| (src, tri)));
    for (primitive, (src, tri)) in tris.enumerate() {
        let mut ids = tri.map(|i| i as usize);
        let v = ids.map(|i| (src.mesh.positions()[i] - m.center) / m.radius);
        let Some(face) = (v[1] - v[0]).cross(v[2] - v[0]).try_normalize() else {
            continue;
        };
        let mut points = v.map(|p| {
            [p.dot(basis.right), -p.dot(basis.up)].map(|x| {
                ((size as f32 + x * (size - 2 * g) as f32) * (SUB as f32 * 0.5)).round() as i64
            })
        });
        let mut depths = v.map(|p| f64::from(0.5 - 0.5 * p.dot(basis.view)));
        let area = edge(points[0], points[1], points[2]);
        if area == 0 {
            continue;
        }
        if area < 0 {
            points.swap(1, 2);
            depths.swap(1, 2);
            ids.swap(1, 2);
        }
        let [a, b, c] = points;
        let edges = [(b, c), (c, a), (a, b)];
        let inclusive = edges.map(|(a, b)| top_left(a, b));
        let limits = |axis: usize| {
            let [a, b, c] = points.map(|p| (p[axis] / SUB) as usize);
            a.min(b).min(c).max(g)..=a.max(b).max(c).min(size - g - 1)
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
