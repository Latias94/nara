use super::{GizmoHandle3d::*, *};
use crate::viewport_common::{GridSnap, ScaleSnap};
use crate::viewport3d::PanelSize;

fn camera(position: Vec3, projection: ViewportProjection3D) -> ViewportCamera3D {
    ViewportCamera3D::new(
        PanelSize::new(800.0, 600.0).unwrap(),
        position,
        Vec3::ZERO,
        projection,
    )
    .unwrap()
}

fn projections() -> [ViewportProjection3D; 2] {
    [
        ViewportProjection3D::Perspective {
            fov_y_radians: std::f32::consts::FRAC_PI_2,
            near: 0.1,
        },
        ViewportProjection3D::Orthographic {
            vertical_size: 16.0,
            near: 0.1,
            far: 100.0,
        },
    ]
}

fn gizmo(mode: GizmoMode3d) -> Gizmo3d {
    Gizmo3d::new(Vec3::ZERO, Quat::IDENTITY, GizmoSpace::World, mode).unwrap()
}

fn panel(camera: ViewportCamera3D, world: Vec3) -> PanelPoint {
    camera.world_to_panel(world).unwrap().0
}

fn assert_vec(actual: Vec3, expected: Vec3) {
    assert!(
        actual.abs_diff_eq(expected, 2e-5),
        "expected {expected:?}, got {actual:?}"
    );
}

fn translation(delta: GizmoDelta3d) -> Vec3 {
    let GizmoDelta3d::Translation(value) = delta else {
        panic!("expected translation, got {delta:?}");
    };
    value
}

fn scale(delta: GizmoDelta3d) -> Vec3 {
    let GizmoDelta3d::Scale(value) = delta else {
        panic!("expected scale, got {delta:?}");
    };
    value
}

#[test]
fn world_radius_scales_with_camera_depth_and_respects_pane_bounds() {
    for depth in [2.0, 20.0, 200.0] {
        let camera = camera(Vec3::Z * depth, projections()[0]);
        let gizmo = gizmo(GizmoMode3d::Translate);
        let radius = gizmo.world_radius(&camera).unwrap();
        let center = panel(camera, Vec3::ZERO).0;
        let right = panel(camera, Vec3::X * radius).0;
        assert!((right.x - center.x - AXIS_PIXELS as f32).abs() < 0.001);
        assert_eq!(
            gizmo.hit_test(&camera, PanelPoint(center + Vec2::new(4.0, 3.0))),
            Some(TranslateView)
        );
        assert_eq!(
            gizmo.hit_test(&camera, PanelPoint(center + Vec2::new(51.0, 5.0))),
            Some(TranslateX)
        );
        assert_eq!(
            gizmo.hit_test(&camera, PanelPoint(center + Vec2::new(51.0, 7.0))),
            None
        );
        assert_eq!(
            gizmo.hit_test(&camera, PanelPoint(Vec2::new(800.0, 300.0))),
            None
        );
    }
}

#[test]
fn captured_plane_drag_accepts_rays_between_the_drag_and_visibility_thresholds() {
    let camera = camera(
        Vec3::new(0.0, 10.0 * 12.0_f32.to_radians().tan(), 10.0),
        projections()[0],
    );
    let tool = gizmo(GizmoMode3d::Translate);
    let units = camera.world_units_per_pixel(Vec3::ZERO).unwrap();
    let press = panel(camera, (Vec3::X + Vec3::Z) * (28.0 * units));
    let mut drag = tool.begin_drag(&camera, press).unwrap();
    assert_eq!(drag.handle(), TranslateXZ);
    let next = panel(camera, Vec3::NEG_Z * 48.0);
    let (_, ray) = camera.panel_ray_f64(next).unwrap();
    assert!((MIN_DRAG_SINE..PLANE_HIDE_COS).contains(&ray[1].abs()));
    assert!(drag.update(next, GizmoSnap::default()).is_some());
}

#[test]
fn perspective_hit_clipping_preserves_visible_line_and_triangle_depths() {
    let camera = camera(
        Vec3::Z * 10.0,
        ViewportProjection3D::Perspective {
            fov_y_radians: std::f32::consts::FRAC_PI_2,
            near: 1.0,
        },
    );
    let at = |view| HitProjection {
        camera: &camera,
        cursor: camera.project_view_f64(view).unwrap(),
        perspective: true,
    };
    let segment = [[-0.6, 0.0, 0.0], [0.6, 0.0, 3.0]];
    let hit = at([0.0, 0.0, 1.5]).segment(segment).unwrap();
    assert!(hit.distance_squared < 1e-12);
    assert!((hit.depth - 1.5).abs() < 1e-12);
    let clipped = at([-0.3, 0.0, 1.0]).segment(segment).unwrap();
    assert!(clipped.distance_squared > HIT_TOLERANCE_PIXELS.powi(2));

    let triangle = [[0.0, 0.0, -1.0], [-1.2, 0.8, 3.0], [1.2, 0.8, 3.0]];
    let hit = at([0.0, 0.5, 1.5]).triangle(triangle).unwrap();
    assert_eq!(hit.distance_squared, 0.0);
    assert!((hit.depth - 1.5).abs() < 1e-12);
    let clipped = at([0.0, 0.5, 1.0]).triangle(triangle).unwrap();
    assert!(clipped.distance_squared > HIT_TOLERANCE_PIXELS.powi(2));
    assert!(
        at([0.0, 0.0, 1.0])
            .triangle(triangle.map(|[x, y, _]| [x, y, 0.5]))
            .is_none()
    );
}

#[test]
fn orthographic_hit_clipping_trims_both_ends_of_segments_and_triangles() {
    let camera = camera(
        Vec3::Z * 2.0,
        ViewportProjection3D::Orthographic {
            vertical_size: 4.0,
            near: 1.0,
            far: 3.0,
        },
    );
    let at = |view| HitProjection {
        camera: &camera,
        cursor: camera.project_view_f64(view).unwrap(),
        perspective: false,
    };
    let segment = [[-1.0, 0.0, 0.0], [1.0, 0.0, 4.0]];
    let triangle = [segment[0], segment[1], [0.0, 1.0, 2.0]];
    for (x, depth) in [(-0.5, 1.0), (0.375, 2.75), (0.5, 3.0)] {
        let line_hit = at([x, 0.0, depth]).segment(segment).unwrap();
        let triangle_hit = at([x, 0.2, depth]).triangle(triangle).unwrap();
        for hit in [line_hit, triangle_hit] {
            assert!(hit.distance_squared < 1e-12);
            assert!((hit.depth - depth).abs() < 1e-12);
        }
    }
    for x in [-0.65, 0.65] {
        let line_hit = at([x, 0.0, 2.0]).segment(segment).unwrap();
        let triangle_hit = at([x, 0.2, 2.0]).triangle(triangle).unwrap();
        assert!(line_hit.distance_squared > HIT_TOLERANCE_PIXELS.powi(2));
        assert!(triangle_hit.distance_squared > HIT_TOLERANCE_PIXELS.powi(2));
    }
}

#[test]
fn overlapping_screen_hits_prefer_closer_depth_before_breaking_exact_ties() {
    let near = ScreenHit {
        distance_squared: 0.1,
        depth: 2.0,
    };
    let far = ScreenHit {
        distance_squared: 0.2,
        depth: 3.0,
    };
    assert!(near.compare_handles(far).is_lt());
    let directly_under_cursor = ScreenHit {
        distance_squared: 0.0,
        depth: 4.0,
    };
    assert!(directly_under_cursor.compare_handles(near).is_lt());
    assert!(near.compare_handles(near).is_eq());
}

#[test]
fn planes_snap_in_their_captured_local_or_view_basis() {
    let snap = GizmoSnap {
        grid: GridSnap::new(0.5),
        ..Default::default()
    };
    for projection in projections() {
        let camera = camera(Vec3::new(6.0, 5.0, 9.0), projection);
        let rotation = Quat::from_rotation_y(0.25) * Quat::from_rotation_z(0.18);
        let gizmo = Gizmo3d::new(
            Vec3::ZERO,
            rotation,
            GizmoSpace::Local,
            GizmoMode3d::Translate,
        )
        .unwrap();
        let [x, y, z] = [Vec3::X, Vec3::Y, Vec3::Z].map(|axis| rotation * axis);
        for (handle, u, v) in [
            (TranslateXY, x, y),
            (TranslateXZ, x, z),
            (TranslateYZ, y, z),
            (TranslateView, camera.right(), camera.up()),
        ] {
            let start = if handle.is_center() {
                Vec3::ZERO
            } else {
                (u + v) * 0.65
            };
            let press = panel(camera, start);
            let mut drag = GizmoDrag3d::begin(gizmo, &camera, handle, press).unwrap();
            let movement = u * 0.8 - v * 0.3;
            let next = panel(camera, start + movement);
            assert_vec(
                translation(drag.update(next, GizmoSnap::default()).unwrap()),
                movement,
            );
            assert_vec(translation(drag.update(next, snap).unwrap()), u - v * 0.5);
        }
    }
}

#[test]
fn all_scale_handles_snap_around_one_and_hold_positive_factors() {
    let snap = GizmoSnap {
        scale: ScaleSnap::new(0.25),
        ..Default::default()
    };
    for projection in projections() {
        let camera = camera(Vec3::new(6.0, 5.0, 9.0), projection);
        let gizmo = gizmo(GizmoMode3d::Scale);
        let radius = gizmo.world_radius(&camera).unwrap();
        for (handle, axis) in [(ScaleX, Vec3::X), (ScaleY, Vec3::Y), (ScaleZ, Vec3::Z)] {
            let press = panel(camera, radius * axis);
            let mut drag = GizmoDrag3d::begin(gizmo, &camera, handle, press).unwrap();
            let next = panel(camera, radius * 1.36 * axis);
            assert_vec(
                scale(drag.update(next, snap).unwrap()),
                Vec3::ONE + axis * 0.25,
            );
            let beyond = panel(camera, -radius * axis);
            assert_vec(
                scale(drag.update(beyond, snap).unwrap()),
                Vec3::ONE - axis * 0.99,
            );
            assert_eq!(
                drag.update(press, snap),
                Some(GizmoDelta3d::Scale(Vec3::ONE))
            );
        }
        let press = panel(camera, Vec3::ZERO);
        let mut drag = GizmoDrag3d::begin(gizmo, &camera, ScaleUniform, press).unwrap();
        let direction = Vec2::new(1.0, -1.0) * (AXIS_PIXELS * FRAC_1_SQRT_2) as f32;
        let next = PanelPoint(press.0 + direction * 0.36);
        assert_vec(scale(drag.update(next, snap).unwrap()), Vec3::splat(1.25));
        let off_pane = PanelPoint(press.0 - direction * 12.0);
        assert!(!camera.contains(off_pane));
        assert_vec(
            scale(drag.update(off_pane, snap).unwrap()),
            Vec3::splat(0.01),
        );
    }
}

#[test]
fn scale_snapping_rejects_overflow_and_invalid_ratios() {
    let snap = ScaleSnap::new(0.25);
    for ratio in [
        f64::from(f32::MAX) * 2.0,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
    ] {
        assert_eq!(scale_factor(ratio, snap), None);
        assert_eq!(scale_factor(ratio, None), None);
    }
    assert_eq!(scale_factor(-0.96, snap), Some(0.01));
}
