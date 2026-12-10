use super::*;

#[test]
fn local_light_falloff_matches_the_shader_inside_and_outside_the_cone() {
    let range = 0.25;
    let color = Vec3::ONE;
    let layers = RenderLayers::DEFAULT;
    let point = Light::local(Vec3::ZERO, range, color, None, layers, false);
    let (_, _, near) = point.direction_at(Vec3::X * 0.05).unwrap();
    let expect = (1.0_f32 - (0.05_f32 / range).powi(4)).powi(2) / 0.01;
    assert!((near.x - expect).abs() < 1e-4);
    assert!(point.direction_at(Vec3::X * range).is_none());

    let (inner, outer) = (0.2_f32, 0.6_f32);
    let spot = Light::local(
        Vec3::ZERO,
        range,
        color,
        Some((Vec3::X, inner, outer)),
        layers,
        false,
    );
    let angle = 0.4_f32;
    let sample = Vec3::new(angle.cos(), angle.sin(), 0.0) * 0.05;
    let (_, _, penumbra) = spot.direction_at(sample).unwrap();
    let ramp = (angle.cos() - outer.cos()) / (inner.cos() - outer.cos());
    assert!((penumbra.x - expect * ramp.powi(2)).abs() < 2e-4);
    assert!(spot.direction_at(Vec3::Y * 0.05).is_none());
}
