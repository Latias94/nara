use nara_core::Vec2;

use super::*;
use crate::viewport3d::{PanelSize, ViewportProjection3D};

#[test]
fn near_horizon_perspective_ray_cannot_place_an_asset_hundreds_of_millions_of_units_away() {
    let make_camera = |focus| {
        ViewportCamera3D::new(
            PanelSize::new(200.0, 200.0).unwrap(),
            Vec3::Y * 40.0,
            focus,
            ViewportProjection3D::default(),
        )
        .unwrap()
    };
    let cursor = PanelPoint(Vec2::splat(100.0));
    let grazing = make_camera(Vec3::new(0.0, 39.999, -5000.0));
    let (origin, direction) = grazing.panel_ray_f64(cursor).unwrap();
    assert!(origin[1] / -direction[1] > 1e8);
    assert!(PlacementPreview3D::project(grazing, cursor, None, None).is_none());

    let steeper = make_camera(Vec3::NEG_Z * 1000.0);
    let preview = PlacementPreview3D::project(steeper, cursor, None, None).unwrap();
    assert!(preview.position().abs_diff_eq(Vec3::NEG_Z * 1000.0, 1e-4));
}
