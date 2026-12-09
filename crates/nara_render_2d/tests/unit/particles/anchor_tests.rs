use super::*;

#[test]
fn particle_anchor_keeps_a_small_presented_origin_at_large_authored_coordinates() {
    let large = 2_f32.powi(54);
    let anchor = ParallaxAnchor2d {
        authored_origin: [f64::from(large), -f64::from(large)],
        presented_origin: [1.0, -1.0],
        factor: [0.25, 0.5],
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
