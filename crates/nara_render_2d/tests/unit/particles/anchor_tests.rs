use super::*;

#[test]
fn particle_anchor_keeps_a_small_presented_origin_at_large_authored_coordinates() {
    let large = 2_f32.powi(54);
    let anchor = ParallaxAnchor2d {
        authored_origin: [f64::from(large), -f64::from(large)],
        presented_origin: [1.0, -1.0],
        factor: [0.25, 0.5],
        root_layer: false,
    };
    assert_eq!(
        anchor.place(Vec2::new(large, -large), Vec2::ZERO),
        Vec2::new(1.0, -1.0)
    );
    assert_eq!(
        anchor.place(Vec2::new(large, -large), Vec2::new(4.0, 2.0)),
        Vec2::new(2.0, 0.0)
    );
}

#[test]
fn birth_anchor_rebase_keeps_the_same_camera_relative_parallax_position() {
    let mut anchor = ParallaxAnchor2d {
        authored_origin: [2049.0, 8.0],
        presented_origin: [2051.0, 12.0],
        factor: [0.5, 0.25],
        root_layer: true,
    };
    let particle = Vec2::new(2049.0, 8.0);
    let camera = Vec2::new(2050.0, 10.0);
    let delta = Vec2::new(2048.0, 8.0);
    let before = anchor.place(particle, camera) - camera;
    anchor.rebase([-2048.0, -8.0], delta);
    assert_eq!(
        anchor.place(particle - delta, camera - delta) - (camera - delta),
        before
    );
}
