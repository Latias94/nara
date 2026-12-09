
use super::*;

#[test]
fn canvas_constructor_rejects_empty_extents_and_nonfinite_bars() {
    assert!(WorldCanvas::new(0, 180).is_none());
    assert!(WorldCanvas::new(320, 0).is_none());
    assert!(
        WorldCanvas::new(320, 180)
            .unwrap()
            .with_bar_color(Color::rgb(f32::NAN, 0.0, 0.0))
            .is_none()
    );
    assert!(
        WorldCanvas::new(320, 180)
            .unwrap()
            .with_bar_color(Color::rgba(0.0, 0.0, 0.0, f32::INFINITY))
            .is_none()
    );
}
