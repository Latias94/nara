use super::*;

#[test]
fn ramped_vertices_follow_each_strip_and_missing_curves_keep_age_interpolation() {
    let tint = Color::rgba(0.5, 0.25, 1.0, 0.5);
    let trail = Trail2d::default()
        .with_lifetime(1.0)
        .with_width(8.0, 4.0)
        .with_color(tint, Color::TRANSPARENT);
    let mut state = Trail2dState::default();
    for i in 0..6 {
        if i == 3 {
            state.recording = false;
        }
        state.advance(&trail, Vec2::X * (i * 8) as f32, 0.125, Default::default);
    }
    let ramps = Trail2dRamps {
        width_ramp: Some(LifetimeRamp::from_stops([
            (0.0, 0.5),
            (0.5, 2.0),
            (1.0, 0.25),
        ])),
        color_ramp: Some(LifetimeRamp::from_stops([
            (0.0, Color::WHITE),
            (0.5, Color::GREEN.with_alpha(0.5)),
            (1.0, Color::RED),
        ])),
    };
    let segments: Vec<_> = state.segments(&trail, Some(&ramps)).collect();
    assert_eq!(segments.len(), 4);
    for (strip, pair) in segments.as_chunks::<2>().0.iter().enumerate() {
        let [tail, mid] = pair[0];
        let [shared, head] = pair[1];
        assert_eq!(mid, shared);
        let widths = [[1.625, 6.0, 0.6875], [2.0, 7.5, 0.875]][strip];
        let colors = [
            [
                Color::rgba(0.3125, 0.15625, 0.625, 0.3125),
                Color::rgba(0.0, 0.125, 0.0, 0.125),
                Color::rgba(0.1875, 0.0, 0.0, 0.1875),
            ],
            [
                Color::rgba(0.5, 0.25, 1.0, 0.5),
                Color::rgba(0.0, 0.21875, 0.0, 0.21875),
                Color::rgba(0.375, 0.0, 0.0, 0.375),
            ],
        ][strip];
        assert_eq!([head.half_width, mid.half_width, tail.half_width], widths);
        assert_eq!([head.color, mid.color, tail.color], colors);
    }
    let empty = Trail2dRamps::default();
    for ramps in [None, Some(&empty)] {
        let [mid, head] = state.segments(&trail, ramps).last().unwrap();
        assert_eq!(head.half_width, 4.0);
        assert_eq!(mid.half_width, 3.75);
        assert_eq!(mid.color, tint.lerp(Color::TRANSPARENT, 0.125));
    }
}
