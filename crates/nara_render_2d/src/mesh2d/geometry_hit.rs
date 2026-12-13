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
    let point_at = |index: u32| {
        let index = index as usize;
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
