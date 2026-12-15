use nara_core::{Affine2, Vec2};

use super::Mesh2dAsset;

/// Tests the mesh's filled triangles in world space with an optional completed skin palette.
pub fn mesh_contains_point(
    mesh: &Mesh2dAsset,
    affine: Affine2,
    point: Vec2,
    palette: Option<&[Affine2]>,
) -> bool {
    let x = affine.matrix2.x_axis.as_dvec2();
    let y = affine.matrix2.y_axis.as_dvec2();
    let determinant = x.perp_dot(y);
    if determinant == 0.0 || !determinant.is_finite() {
        return false;
    }
    let relative = point.as_dvec2() - affine.translation.as_dvec2();
    let mut local = Vec2::ZERO.as_dvec2();
    local.x = relative.perp_dot(y) / determinant;
    local.y = x.perp_dot(relative) / determinant;
    if palette.is_none()
        && !(local.cmpge(mesh.bounds_min().as_dvec2()) & local.cmple(mesh.bounds_max().as_dvec2()))
            .all()
    {
        return false;
    }
    let skin = mesh.skin_weights().zip(palette);
    if skin.is_some_and(|(_, palette)| palette.len() < mesh.required_joint_count()) {
        return false;
    }
    let deform = |index: usize| {
        let position = mesh.vertices()[index].position;
        skin.map_or(position, |(weights, palette)| {
            let skin = weights[index];
            let [first, second, third, fourth] = skin.weights;
            let total = ((first + second) + third) + fourth;
            let [mut axis_x, mut axis_y, mut translation] = [Vec2::ZERO; 3];
            for (joint, weight) in skin.joints.into_iter().zip(skin.weights) {
                let normalized = weight / total;
                if normalized > 0.0 {
                    let transform = palette[usize::from(joint)];
                    axis_x += transform.matrix2.x_axis * normalized;
                    axis_y += transform.matrix2.y_axis * normalized;
                    translation += transform.translation * normalized;
                }
            }
            (axis_x * position.x + axis_y * position.y) + translation
        })
        .as_dvec2()
    };
    let mut deformed = Vec::new();
    if skin.is_some() {
        deformed.reserve(mesh.vertices().len());
        let mut min = Vec2::splat(f32::INFINITY).as_dvec2();
        let mut max = -min;
        for index in 0..mesh.vertices().len() {
            let vertex = deform(index);
            min = min.min(vertex);
            max = max.max(vertex);
            deformed.push(vertex);
        }
        if !(local.cmpge(min) & local.cmple(max)).all() {
            return false;
        }
    }
    let point_at = |index: u32| {
        if skin.is_some() {
            deformed[index as usize]
        } else {
            mesh.vertices()[index as usize].position.as_dvec2()
        }
    };
    mesh.indices().as_chunks::<3>().0.iter().any(|triangle| {
        let [a, b, c] = triangle.map(point_at);
        let ab = b - a;
        let ac = c - a;
        let area = ab.perp_dot(ac);
        if area == 0.0 {
            return false;
        }
        let ap = local - a;
        let u = ap.perp_dot(ac) / area;
        let v = ab.perp_dot(ap) / area;
        u >= 0.0 && v >= 0.0 && u + v <= 1.0
    })
}

#[test]
fn skinned_hits_follow_deformed_bounds_and_triangle_edges() {
    use super::{Mesh2dVertex, SkinWeight2d};
    let vertices = [Vec2::ZERO, Vec2::X, Vec2::Y, Vec2::ONE]
        .map(|position| Mesh2dVertex {
            position,
            uv: position,
            color: [1.; 4],
        })
        .to_vec();
    let weights = vec![
        SkinWeight2d {
            joints: [0; 4],
            weights: [1., 0., 0., 0.]
        };
        4
    ];
    let mesh = Mesh2dAsset::new_skinned(vertices, vec![0, 1, 2, 1, 3, 2], weights).unwrap();
    let shift = Affine2::from_translation(Vec2::X * 4.);
    for p in [
        Vec2::ZERO,
        Vec2::new(4., 0.),
        Vec2::new(4.5, 0.5),
        Vec2::new(5., 1.),
        Vec2::new(5.1, 1.),
    ] {
        assert_eq!(
            mesh_contains_point(&mesh, Affine2::IDENTITY, p, Some(&[shift])),
            mesh_contains_point(&mesh, shift, p, None)
        );
    }
}
