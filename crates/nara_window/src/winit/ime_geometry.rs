use crate::WindowImeRect;

pub(super) fn editor_bounds(canvas_origin: [f64; 2], area: Option<WindowImeRect>) -> [f64; 3] {
    let [[x, y], [_, height]] =
        area.map_or([[0.0, 0.0], [0.0, 1.0]], |area| [area.position, area.size]);
    [
        canvas_origin[0] + f64::from(x),
        canvas_origin[1] + f64::from(y),
        f64::from(height.max(1.0)),
    ]
}

#[test]
fn scrolled_canvas_repositions_the_editor_without_an_ime_area_change() {
    let area = Some(WindowImeRect::new([12.0, 24.0], [8.0, 16.0]));
    assert_eq!(editor_bounds([100.0, 200.0], area), [112.0, 224.0, 16.0]);
    assert_eq!(editor_bounds([70.0, 50.0], area), [82.0, 74.0, 16.0]);
    assert_eq!(editor_bounds([70.0, 50.0], None), [70.0, 50.0, 1.0]);
}
