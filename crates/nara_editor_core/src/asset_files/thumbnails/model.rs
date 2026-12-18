use nara_core::{Vec2, Vec3};

use super::{AssetThumbnail, studio::SIDE};

impl AssetThumbnail {
    /// Faces are in model space. The importer samples dense meshes before projection.
    pub fn model(faces: &[[Vec3; 3]], triangles: usize) -> Self {
        let caption = match triangles {
            1 => "3D · 1 tri".into(),
            n if n >= 1000 => format!("3D · {:.1}k tris", n as f64 / 1000.),
            n => format!("3D · {n} tris"),
        };
        render(faces, caption).unwrap_or_else(|| {
            let corners: [Vec3; 8] = std::array::from_fn(|i| {
                Vec3::new((i & 1) as f32, ((i >> 1) & 1) as f32, (i >> 2) as f32)
            });
            let quads = [
                [0, 1, 3, 2],
                [4, 5, 7, 6],
                [0, 2, 6, 4],
                [1, 3, 7, 5],
                [0, 1, 5, 4],
                [2, 3, 7, 6],
            ];
            let cube: Vec<_> = quads
                .into_iter()
                .flat_map(|[a, b, c, d]| [[a, b, c], [a, c, d]])
                .map(|face| face.map(|i| corners[i]))
                .collect();
            render(&cube, "3D".into()).expect("unit cube has visible faces")
        })
    }
}

fn render(faces: &[[Vec3; 3]], caption: String) -> Option<AssetThumbnail> {
    let camera = Vec3::new(1., 0.8, 1.3).normalize();
    let right = Vec3::Y.cross(camera).normalize();
    let down = right.cross(camera);
    let project = |p: Vec3| Vec3::new(p.dot(right), p.dot(down), p.dot(camera));
    let mut min = Vec3::splat(f32::INFINITY);
    let mut max = Vec3::splat(f32::NEG_INFINITY);
    let faces: Vec<_> = faces
        .iter()
        .take(4096)
        .map(|face| face.map(project))
        .filter(|face| face.iter().all(|p| p.is_finite()))
        .collect();
    for &p in faces.iter().flatten() {
        min = min.min(p);
        max = max.max(p);
    }
    let span = (max - min).truncate().max_element();
    let scale = 54. / span;
    if span <= 0. || !scale.is_finite() {
        return None;
    }
    let center = min * 0.5 + max * 0.5;
    let light = Vec3::new(-0.5, -0.8, 0.45).normalize();
    let mut card = AssetThumbnail::studio(caption);
    let mut depth = vec![f32::NEG_INFINITY; SIDE * SIDE];
    let mut visible = false;
    for face in faces {
        let [a, b, c] = face.map(|p| (p - center) * scale + Vec3::new(32., 32., 0.));
        let normal = (b - a).cross(c - a);
        if !normal.is_finite() || normal.z.abs() < 1e-6 {
            continue;
        }
        let facing = normal.normalize() * normal.z.signum();
        let intensity = 0.38 + 0.62 * facing.dot(light).max(0.);
        let rgb = [175., 209., 225.].map(|v| (v * intensity) as u8);
        let low = a.min(b).min(c).floor().max(Vec3::ZERO);
        let high = a.max(b).max(c).ceil().min(Vec3::splat(SIDE as f32));
        for y in low.y as usize..high.y as usize {
            for x in low.x as usize..high.x as usize {
                let p = Vec2::new(x as f32 + 0.5, y as f32 + 0.5) - a.truncate();
                let u = p.perp_dot((c - a).truncate()) / normal.z;
                let v = (b - a).truncate().perp_dot(p) / normal.z;
                if u < -1e-5 || v < -1e-5 || u + v > 1.00001 {
                    continue;
                }
                let z = a.z + (b.z - a.z) * u + (c.z - a.z) * v;
                let index = y * SIDE + x;
                if z.is_finite() && z > depth[index] {
                    visible = true;
                    depth[index] = z;
                    card.put(x, y, rgb);
                }
            }
        }
    }
    for y in 1..SIDE - 1 {
        for x in 1..SIDE - 1 {
            let i = y * SIDE + x;
            if !depth[i].is_finite()
                && [i - 1, i + 1, i - SIDE, i + SIDE]
                    .iter()
                    .any(|&j| depth[j].is_finite())
            {
                card.put(x, y, [70, 95, 106]);
            }
        }
    }
    visible.then_some(card)
}
