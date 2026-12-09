use super::*;

fn assert_near(actual: Vec2, expected: Vec2) {
    assert!(
        actual.abs_diff_eq(expected, 0.0001),
        "expected {expected:?}, got {actual:?}"
    );
}

#[test]
fn clip_projection_agrees_with_logical_picking_at_rounded_raster_sizes() {
    let logical = Vec2::new(321.25, 241.75);
    let camera = ViewportCamera2D::new(
        PanelSize::new(logical.x, logical.y).unwrap(),
        WorldPoint(Vec2::new(20.0, -10.0)),
        2.25,
    )
    .unwrap();
    let projection = camera.world_to_clip_matrix().unwrap();
    let world = WorldPoint(camera.center().0 + Vec2::new(22.0, 35.0));
    let clip = projection.transform_point2(world.0);
    assert!(clip.y > 0.0);
    let panel = camera.world_to_panel(world).unwrap().0;
    assert!(panel.y < logical.y * 0.5);

    for dpi in [1.0, 1.25, 1.5, 2.0] {
        let raster = (logical * dpi).round();
        let physical = (clip * FLIP_Y + Vec2::ONE) * 0.5 * raster;
        assert_near(physical, panel * raster / logical);
    }
}
