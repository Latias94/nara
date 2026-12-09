use super::*;

const SHADOW_RESOLUTION: u32 = 1024;

#[test]
fn cascade_keeps_the_comparison_margin_after_texel_snapping() {
    let texel = 8.0 / (SHADOW_RESOLUTION - 6) as f32;
    let center = Vec3::new(0.49, -0.49, 0.0) * texel;
    let corners = [
        Vec3::X,
        Vec3::NEG_X,
        Vec3::Y,
        Vec3::NEG_Y,
        Vec3::Z,
        Vec3::NEG_Z,
        Vec3::ZERO,
        Vec3::ZERO,
    ]
    .map(|axis| center + axis * 4.0);
    let fit = fit_cascade(
        corners,
        Mat4::IDENTITY,
        &[],
        SHADOW_RESOLUTION,
        3.0,
        Vec3::ZERO,
    )
    .unwrap();
    let margin = corners
        .iter()
        .map(|&corner| {
            let ndc = fit.matrix.transform_point3(corner);
            (1.0 - ndc.x.abs().max(ndc.y.abs())) * SHADOW_RESOLUTION as f32 * 0.5
        })
        .fold(f32::INFINITY, f32::min);
    assert!((margin - 2.51).abs() < 1e-3, "{margin}");
}

#[test]
fn cascade_depth_span_changes_without_widening_its_texels() {
    let corners = [
        [-2.0, -2.0, -4.0],
        [-2.0, 2.0, -4.0],
        [2.0, -2.0, -4.0],
        [2.0, 2.0, -4.0],
        [-2.0, -2.0, 0.0],
        [-2.0, 2.0, 0.0],
        [2.0, -2.0, 0.0],
        [2.0, 2.0, 0.0],
    ]
    .map(Vec3::from_array);
    let high_caster = Aabb3d::new(Vec3::new(-1.0, -1.0, 90.0), Vec3::new(1.0, 1.0, 100.0)).unwrap();
    let fit = fit_cascade(
        corners,
        Mat4::IDENTITY,
        &[],
        SHADOW_RESOLUTION,
        3.0,
        Vec3::ZERO,
    )
    .unwrap();
    let extended = fit_cascade(
        corners,
        Mat4::IDENTITY,
        &[high_caster],
        SHADOW_RESOLUTION,
        3.0,
        Vec3::ZERO,
    )
    .unwrap();
    assert_eq!(fit.texel_size, extended.texel_size);
    assert!(extended.inverse_depth_span < fit.inverse_depth_span);

    for fit in [fit, extended] {
        let footprint = fit.matrix.transform_vector3(Vec3::X * fit.texel_size).x;
        assert!((footprint - 2.0 / SHADOW_RESOLUTION as f32).abs() < 1e-6);
        let projected_depth = fit.matrix.transform_vector3(Vec3::Z).z;
        assert!((projected_depth - fit.inverse_depth_span).abs() < 1e-6);
    }
}
