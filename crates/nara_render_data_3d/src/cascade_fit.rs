//! Directional shadow projection fitting in camera-relative coordinates.
use crate::ShadowConfig3d;
use nara_core::{Aabb3d, Mat4, Vec2, Vec3, Vec4};
use nara_scene::spatial::Frustum;

pub struct CascadeFit {
    pub matrix: Mat4,
    pub texel_size: f32,
    pub inverse_depth_span: f32,
}

/// Fit a texel-snapped reverse-Z projection. Corners are camera-relative,
/// caster boxes are light-relative, and the grid origin is absolute.
pub fn fit_cascade(
    corners: [Vec3; 8],
    light_from_world: Mat4,
    caster_bounds: &[Aabb3d],
    resolution: u32,
    margin: f32,
    absolute_origin: [f64; 3],
) -> Option<CascadeFit> {
    if !(0.0..resolution as f32 * 0.5).contains(&margin)
        || !light_from_world.is_finite()
        || light_from_world.row(3) != Vec4::W
        || !absolute_origin.into_iter().all(f64::is_finite)
        || corners.iter().any(|p| !p.is_finite())
        || caster_bounds
            .iter()
            .any(|b| !b.min().is_finite() || !b.max().is_finite())
    {
        return None;
    }
    let center: Vec3 = corners.iter().map(|&corner| corner * 0.125).sum();
    let radius = corners
        .iter()
        .map(|corner| corner.distance(center))
        .fold(0.0, f32::max);
    if !radius.is_finite() || radius <= 0.0 || resolution < ShadowConfig3d::MIN_CASCADE_RESOLUTION {
        return None;
    }
    // Quantize the footprint and snap its center to shadow texels to reduce camera-motion shimmer.
    let radius = (radius * 16.0).ceil() / 16.0;
    let radius = radius / (1.0 - 2.0 * margin / resolution as f32);
    let texel = 2.0 * radius / resolution as f32;
    if !texel.is_finite() || texel <= 0.0 {
        return None;
    }
    let center = light_from_world.transform_point3(center);
    // Keep the grid anchored in world space even as the camera-relative origin moves.
    let [x, y, z] = absolute_origin;
    let absolute_origin = Vec3::ZERO.as_dvec3().with_x(x).with_y(y).with_z(z);
    let grid_origin = light_from_world
        .as_dmat4()
        .transform_vector3(absolute_origin)
        .truncate();
    let texel64 = f64::from(texel);
    let center_xy = center.truncate();
    let phase =
        (center_xy.as_dvec2() + grid_origin.rem_euclid(Vec2::splat(texel).as_dvec2())) / texel64;
    let center_xy = center_xy + ((phase.round() - phase) * texel64).as_vec2();
    let min_xy = center_xy - Vec2::splat(radius);
    let max_xy = center_xy + Vec2::splat(radius);

    let light_depth = |point| light_from_world.transform_point3(point).z;
    let mut min_z = f32::INFINITY;
    let mut max_z = f32::NEG_INFINITY;
    for point in corners {
        let depth = light_depth(point);
        min_z = min_z.min(depth);
        max_z = max_z.max(depth);
    }
    for bounds in caster_bounds {
        if bounds.max().truncate().cmpge(min_xy).all()
            && bounds.min().truncate().cmple(max_xy).all()
        {
            // Include casters outside the camera frustum when they are between the light and a receiver.
            max_z = max_z.max(bounds.max().z);
        }
    }
    let margin = (radius * 0.02).max(0.05);
    min_z -= margin;
    max_z += margin;
    let inverse_depth = (max_z - min_z).recip();
    let xy_scale = radius.recip();
    let clip_from_light = Mat4::from_cols(
        Vec4::new(xy_scale, 0.0, 0.0, 0.0),
        Vec4::new(0.0, xy_scale, 0.0, 0.0),
        Vec4::new(0.0, 0.0, inverse_depth, 0.0),
        Vec4::new(
            -center_xy.x * xy_scale,
            -center_xy.y * xy_scale,
            -min_z * inverse_depth,
            1.0,
        ),
    );
    let matrix = clip_from_light * light_from_world;
    if !matrix.is_finite() || inverse_depth <= 0.0 {
        return None;
    }
    Frustum::from_clip_matrix(matrix)?;
    Some(CascadeFit {
        matrix,
        texel_size: texel,
        inverse_depth_span: inverse_depth,
    })
}
