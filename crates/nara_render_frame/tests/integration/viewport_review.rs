use nara_render_frame::{Extent2d, NormalizedViewport, ViewportRect};

fn adjacent(left: f32, shared: f32) {
    let extent = Extent2d::new(1365, 768).unwrap();
    let a = NormalizedViewport::from_edges(left, 0.0, shared, 1.0)
        .unwrap()
        .resolve(extent)
        .unwrap();
    let b = NormalizedViewport::from_edges(shared, 0.0, 1.0, 1.0)
        .unwrap()
        .resolve(extent)
        .unwrap();
    assert_eq!(a.physical_x + a.physical_width, b.physical_x);
}

#[test]
fn control_half_split_no_gap() {
    adjacent(0.0, 0.5);
}

#[test]
fn shared_edge_has_no_gap() {
    adjacent(0.02, 0.10);
}

#[test]
fn shared_edge_has_no_overlap() {
    adjacent(0.09, 0.70);
}

#[test]
fn clamp_cannot_turn_a_positive_width_into_an_empty_viewport() {
    assert!(NormalizedViewport::new(1.0, 0.0, 0.0000005, 1.0).is_none());
    assert!(NormalizedViewport::new(0.0, 1.0, 1.0, 0.0000005).is_none());
    assert_eq!(
        NormalizedViewport::new(-0.25, 0.25, 0.75, 1.0),
        NormalizedViewport::from_edges(0.0, 0.25, 0.5, 1.0),
    );
}

#[test]
fn adjacent_viewports_partition_extents_up_to_4096_pixels() {
    let edges = [0.0, 0.02, 0.10, 0.25, 0.5, 0.70, 0.999, 1.0];
    for size in 1..=4096 {
        let extent = Extent2d::new(size, size).unwrap();
        let mut covered = 0;
        for &[start, end] in edges.array_windows() {
            let horizontal = NormalizedViewport::from_edges(start, 0.0, end, 1.0).unwrap();
            let vertical = NormalizedViewport::from_edges(0.0, start, 1.0, end).unwrap();
            assert_eq!(horizontal.right().to_bits(), end.to_bits());
            assert_eq!(vertical.bottom().to_bits(), end.to_bits());

            let end_px = (f64::from(end) * f64::from(size)).round() as u32;
            let span = end_px - covered;
            assert_eq!(
                horizontal.resolve(extent),
                ViewportRect::new(covered, 0, span, size)
            );
            assert_eq!(
                vertical.resolve(extent),
                ViewportRect::new(0, covered, size, span)
            );
            covered += horizontal
                .resolve(extent)
                .map_or(0, |rect| rect.physical_width);
        }
        assert_eq!(covered, size);
    }
}
