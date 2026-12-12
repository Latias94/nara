use std::f64::consts::{FRAC_PI_2, PI, TAU};

use nara_core::{Quat, Vec2, Vec3};
use nara_dev_protocol::gizmo::{
    GizmoHandle3d::*, GizmoHandleState3d, GizmoMode3d, GizmoShape3d, GizmoSpace,
};
use nara_editor_core::viewport3d::{
    AngleSnap3d, Gizmo3d, GizmoDelta3d, GizmoDrag3d, GizmoSnap3d, GridSnap3d, PanelPoint,
    PanelSize, ScaleSnap3d, ViewportCamera3D, ViewportProjection3D,
};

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

fn angle(delta: GizmoDelta3d, expected_axis: Vec3) -> f64 {
    let GizmoDelta3d::Rotation { axis, radians } = delta else {
        panic!("expected rotation, got {delta:?}");
    };
    assert_vec(axis, expected_axis);
    radians
}

#[test]
fn geometry_and_hit_testing_share_all_fifteen_handles_and_highlights() {
    for projection in projections() {
        let camera = camera(Vec3::new(6.0, 5.0, 9.0), projection);
        for (mode, expected) in [
            (GizmoMode3d::Translate, 7),
            (GizmoMode3d::Rotate, 4),
            (GizmoMode3d::Scale, 4),
        ] {
            let gizmo = gizmo(mode);
            let geometry = gizmo.geometry(&camera, None, None).unwrap();
            assert_eq!(geometry.handles.len(), expected);
            let hovered = geometry.handles[0].handle;
            let active = geometry.handles[1].handle;
            let highlighted = gizmo
                .geometry(&camera, Some(hovered), Some(active))
                .unwrap();
            assert_eq!(highlighted.handles[0].state, GizmoHandleState3d::Hovered);
            assert_eq!(highlighted.handles[1].state, GizmoHandleState3d::Active);
            assert_eq!(highlighted.handles[2].state, GizmoHandleState3d::Idle);
            assert_eq!(
                gizmo
                    .geometry(&camera, Some(active), Some(active))
                    .unwrap()
                    .handles[1]
                    .state,
                GizmoHandleState3d::Active,
            );
            for (item, styled) in geometry.handles.into_iter().zip(highlighted.handles) {
                assert_eq!(item.shape, styled.shape);
                let points = match item.shape {
                    GizmoShape3d::Arrow {
                        origin,
                        direction,
                        length,
                        head_length,
                        ..
                    } => {
                        vec![
                            origin + direction * length,
                            origin + direction * (length - head_length * 0.5),
                        ]
                    }
                    GizmoShape3d::Quad { corners } => vec![(corners[0] + corners[2]) * 0.5],
                    GizmoShape3d::Cube { center, .. } => vec![center],
                    GizmoShape3d::Ring {
                        center,
                        normal,
                        radius,
                    } => {
                        let (u, v) = normal.normalize().any_orthonormal_pair();
                        (0..32)
                            .map(|i| {
                                let (sin, cos) =
                                    (std::f32::consts::TAU * i as f32 / 32.0).sin_cos();
                                center + (u * cos + v * sin) * radius
                            })
                            .collect()
                    }
                };
                let cursor = points
                    .into_iter()
                    .map(|point| panel(camera, point))
                    .find(|&point| gizmo.hit_test(&camera, point) == Some(item.handle))
                    .unwrap_or_else(|| {
                        panic!("missing hit for {:?} in {projection:?}", item.handle)
                    });
                assert_eq!(
                    gizmo.begin_drag(&camera, cursor).unwrap().handle(),
                    item.handle
                );
            }
        }
    }
}

#[test]
fn center_handle_interior_has_priority_but_its_halo_does_not_steal_axis_shafts() {
    for projection in projections() {
        let camera = camera(Vec3::Z * 10.0, projection);
        let center = panel(camera, Vec3::ZERO).0;
        for (mode, center_handle, shaft) in [
            (GizmoMode3d::Translate, TranslateView, TranslateX),
            (GizmoMode3d::Scale, ScaleUniform, ScaleX),
        ] {
            let tool = gizmo(mode);
            assert_eq!(
                tool.hit_test(&camera, PanelPoint(center + Vec2::X * 4.0)),
                Some(center_handle)
            );
            assert_eq!(
                tool.hit_test(&camera, PanelPoint(center + Vec2::X * 9.0)),
                Some(shaft)
            );
        }
    }
}

#[test]
fn foreshortened_arrowhead_inside_the_center_halo_is_hittable() {
    let camera = camera(Vec3::new(1.0, 0.0, 10.0), projections()[0]);
    let tool = gizmo(GizmoMode3d::Translate);
    let radius = tool.world_radius(&camera).unwrap();
    let press = panel(camera, Vec3::Z * radius * 0.95);
    let offset = (press.0.x - panel(camera, Vec3::ZERO).0.x).abs();
    assert!((6.0..12.0).contains(&offset));
    assert_eq!(tool.hit_test(&camera, press), Some(TranslateZ));
}

#[test]
fn grazing_perspective_handles_are_hidden_before_hit_testing() {
    for degrees in [1.5_f32, 5.0] {
        let camera = camera(
            Vec3::new(6.0, 10.0 * degrees.to_radians().tan(), -8.0),
            projections()[0],
        );
        let translate = gizmo(GizmoMode3d::Translate);
        let geometry = translate.geometry(&camera, None, None).unwrap();
        assert!(
            !geometry
                .handles
                .iter()
                .any(|item| item.handle == TranslateXZ)
        );
        // The hidden quad's center would fall within the X shaft's pick tolerance.
        let units = camera.world_units_per_pixel(Vec3::ZERO).unwrap();
        let quad_center = (Vec3::X + Vec3::Z) * (28.0 * units);
        assert_eq!(
            translate.hit_test(&camera, panel(camera, quad_center)),
            Some(TranslateX)
        );

        let rotate = gizmo(GizmoMode3d::Rotate)
            .geometry(&camera, None, None)
            .unwrap();
        assert_eq!(
            rotate.handles.iter().any(|item| item.handle == RotateY),
            degrees == 5.0
        );
    }
}

#[test]
fn perspective_visibility_uses_the_direction_to_an_off_center_pivot() {
    let camera = ViewportCamera3D::new(
        PanelSize::new(800.0, 600.0).unwrap(),
        Vec3::Z * 10.0,
        Vec3::X * 3.0,
        projections()[0],
    )
    .unwrap();
    let tool = gizmo(GizmoMode3d::Translate);
    let geometry = tool.geometry(&camera, None, None).unwrap();
    assert_eq!(
        geometry
            .handles
            .iter()
            .map(|item| item.handle)
            .collect::<Vec<_>>(),
        [TranslateX, TranslateY, TranslateXY, TranslateView],
    );
    assert_eq!(
        tool.hit_test(&camera, panel(camera, Vec3::ZERO)),
        Some(TranslateView)
    );
}

#[test]
fn orthographic_front_side_and_top_only_show_and_pick_the_facing_handles() {
    for (direction, plane, ring, axes) in [
        (
            Vec3::Z,
            TranslateXY,
            RotateZ,
            [(Vec3::X, TranslateX, ScaleX), (Vec3::Y, TranslateY, ScaleY)],
        ),
        (
            Vec3::X,
            TranslateYZ,
            RotateX,
            [(Vec3::Y, TranslateY, ScaleY), (Vec3::Z, TranslateZ, ScaleZ)],
        ),
        (
            Vec3::Y,
            TranslateXZ,
            RotateY,
            [(Vec3::X, TranslateX, ScaleX), (Vec3::Z, TranslateZ, ScaleZ)],
        ),
    ] {
        let camera = camera(direction * 10.0, projections()[1]);
        let translate = gizmo(GizmoMode3d::Translate);
        let scale = gizmo(GizmoMode3d::Scale);
        let rotate = gizmo(GizmoMode3d::Rotate);
        let handles = |tool: Gizmo3d| {
            tool.geometry(&camera, None, None)
                .unwrap()
                .handles
                .into_iter()
                .map(|item| item.handle)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            handles(translate),
            [axes[0].1, axes[1].1, plane, TranslateView]
        );
        assert_eq!(handles(scale), [axes[0].2, axes[1].2, ScaleUniform]);
        assert_eq!(handles(rotate), [ring, RotateView]);

        let radius = translate.world_radius(&camera).unwrap();
        for (axis, translate_axis, scale_axis) in axes {
            let tip = panel(camera, axis * radius);
            assert_eq!(translate.hit_test(&camera, tip), Some(translate_axis));
            assert_eq!(scale.hit_test(&camera, tip), Some(scale_axis));
        }
        let units = camera.world_units_per_pixel(Vec3::ZERO).unwrap();
        let plane_center = (axes[0].0 + axes[1].0) * (28.0 * units);
        assert_eq!(
            translate.hit_test(&camera, panel(camera, plane_center)),
            Some(plane)
        );
        let center = panel(camera, direction * radius);
        assert_eq!(translate.hit_test(&camera, center), Some(TranslateView));
        assert_eq!(scale.hit_test(&camera, center), Some(ScaleUniform));
        for (radius, expected) in [(radius, ring), (84.0 * units, RotateView)] {
            assert_eq!(
                rotate.hit_test(&camera, panel(camera, camera.right() * radius)),
                Some(expected)
            );
        }
    }
}

#[test]
fn real_gizmo_drag_can_start_on_a_shaft_crossing_the_near_plane() {
    let camera = camera(
        Vec3::Z * 10.0,
        ViewportProjection3D::Perspective {
            fov_y_radians: std::f32::consts::FRAC_PI_2,
            near: 9.5,
        },
    );
    let rotation = Quat::from_rotation_y(0.6_f32.asin());
    let tool = Gizmo3d::new(
        Vec3::ZERO,
        rotation,
        GizmoSpace::Local,
        GizmoMode3d::Translate,
    )
    .unwrap();
    let direction = rotation * Vec3::Z;
    assert!(
        camera
            .world_to_panel(direction * tool.world_radius(&camera).unwrap())
            .is_none()
    );
    let press = panel(camera, direction * 0.5);
    assert_eq!(
        tool.begin_drag(&camera, press).unwrap().handle(),
        TranslateZ
    );
}

#[test]
fn all_axis_drags_use_ray_closest_points_and_snap_relative_to_press() {
    let snap = GizmoSnap3d {
        grid: GridSnap3d::new(0.5),
        ..Default::default()
    };
    for projection in projections() {
        let camera = camera(Vec3::new(6.0, 5.0, 9.0), projection);
        let world = gizmo(GizmoMode3d::Translate);
        let radius = world.world_radius(&camera).unwrap();
        for (handle, axis) in [
            (TranslateX, Vec3::X),
            (TranslateY, Vec3::Y),
            (TranslateZ, Vec3::Z),
        ] {
            let press = panel(camera, axis * radius);
            let mut drag = GizmoDrag3d::begin(world, &camera, handle, press).unwrap();
            let next = panel(camera, axis * (radius + 0.85));
            assert_vec(
                translation(drag.update(next, GizmoSnap3d::default()).unwrap()),
                axis * 0.85,
            );
            assert_vec(translation(drag.update(next, snap).unwrap()), axis);
            assert_eq!(
                drag.update(press, snap),
                Some(GizmoDelta3d::Translation(Vec3::ZERO))
            );
        }
        let rotation = Quat::from_rotation_y(0.6) * Quat::from_rotation_z(0.5);
        let local = Gizmo3d::new(
            Vec3::ZERO,
            rotation,
            GizmoSpace::Local,
            GizmoMode3d::Translate,
        )
        .unwrap();
        let axis = rotation * Vec3::X;
        let mut drag =
            GizmoDrag3d::begin(local, &camera, TranslateX, panel(camera, axis * radius)).unwrap();
        let mut zoomed = camera;
        zoomed.zoom(2.0).unwrap();
        let next = panel(camera, axis * (radius - 1.3));
        assert_vec(translation(drag.update(next, snap).unwrap()), -1.5 * axis);
        assert_ne!(panel(zoomed, axis * radius), panel(camera, axis * radius));
    }
}

#[test]
fn all_rings_rotate_with_signed_angles_and_allow_snapping_to_change_mid_drag() {
    let snap = GizmoSnap3d {
        angle: AngleSnap3d::from_degrees(15.0),
        ..Default::default()
    };
    for projection in projections() {
        let camera = camera(Vec3::new(6.0, 5.0, 9.0), projection);
        let gizmo = gizmo(GizmoMode3d::Rotate);
        for (handle, axis) in [
            (RotateX, Vec3::X),
            (RotateY, Vec3::Y),
            (RotateZ, Vec3::Z),
            (RotateView, -camera.forward()),
        ] {
            let (u, v) = axis.normalize().any_orthonormal_pair();
            let cursor =
                |radians: f32| panel(camera, (u * radians.cos() + v * radians.sin()) * 1.5);
            let mut drag = GizmoDrag3d::begin(gizmo, &camera, handle, cursor(0.0)).unwrap();
            let next = cursor(-21.0_f32.to_radians());
            assert!(
                (angle(drag.update(next, snap).unwrap(), axis) + 15.0_f64.to_radians()).abs()
                    < 2e-5
            );
            let unsnapped = drag.update(next, GizmoSnap3d::default()).unwrap();
            assert!((angle(unsnapped, axis) + 21.0_f64.to_radians()).abs() < 2e-5);
        }
    }
}

#[test]
fn view_rotation_unwraps_a_full_turn_and_recovers_after_crossing_the_pivot() {
    let camera = camera(Vec3::Z * 10.0, projections()[0]);
    let gizmo = gizmo(GizmoMode3d::Rotate);
    let start = panel(camera, Vec3::X);
    let snap = GizmoSnap3d::default();
    let mut drag = GizmoDrag3d::begin(gizmo, &camera, RotateView, start).unwrap();
    for (point, radians) in [
        (Vec3::Y, FRAC_PI_2),
        (-Vec3::X, PI),
        (-Vec3::Y, PI + FRAC_PI_2),
        (Vec3::X, TAU),
    ] {
        let delta = drag.update(panel(camera, point), snap).unwrap();
        assert!((angle(delta, Vec3::Z) - radians).abs() < 2e-5);
    }
    let last = drag.delta();
    assert_eq!(drag.update(panel(camera, Vec3::ZERO), snap), None);
    assert_eq!(drag.delta(), last);
    assert_eq!(drag.update(panel(camera, Vec3::Y), snap), Some(last));
    assert_eq!(drag.update(PanelPoint(Vec2::splat(f32::NAN)), snap), None);
    assert!(
        (angle(drag.update(panel(camera, -Vec3::X), snap).unwrap(), Vec3::Z) - (TAU + FRAC_PI_2))
            .abs()
            < 2e-5
    );
}

#[test]
fn grazing_rays_and_invalid_samples_preserve_the_previous_delta() {
    let camera = camera(Vec3::new(5.0, 0.0, 10.0), projections()[0]);
    let translate = gizmo(GizmoMode3d::Translate);
    let bad = panel(camera, camera.position() - Vec3::Z * 9.0);
    let snap = GizmoSnap3d::default();
    for (handle, start, next) in [
        (TranslateZ, Vec3::Z, 2.0 * Vec3::Z),
        (TranslateYZ, Vec3::Y, Vec3::Y + Vec3::Z),
    ] {
        let start = panel(camera, start);
        let mut drag = GizmoDrag3d::begin(translate, &camera, handle, start).unwrap();
        assert!(GizmoDrag3d::begin(translate, &camera, handle, bad).is_none());
        let previous = drag.update(panel(camera, next), snap).unwrap();
        assert_eq!(drag.update(bad, snap), None);
        assert_eq!(
            drag.update(PanelPoint(Vec2::splat(f32::INFINITY)), snap),
            None
        );
        assert_eq!(drag.delta(), previous);
        assert_eq!(
            drag.update(start, snap),
            Some(GizmoDelta3d::Translation(Vec3::ZERO))
        );
    }
    let rotate = gizmo(GizmoMode3d::Rotate);
    let mut ring = GizmoDrag3d::begin(rotate, &camera, RotateX, panel(camera, Vec3::Y)).unwrap();
    let previous = ring.update(panel(camera, Vec3::Z), snap).unwrap();
    assert_eq!(ring.update(bad, snap), None);
    assert_eq!(ring.delta(), previous);
    assert_eq!(ring.update(panel(camera, Vec3::Y), snap), Some(previous));
}

#[test]
fn grid_snaps_world_points_and_snap_constructors_reject_invalid_steps() {
    for invalid in [-1.0, 0.0, f32::NAN, f32::INFINITY] {
        assert_eq!(GridSnap3d::new(invalid), None);
        assert_eq!(AngleSnap3d::from_radians(invalid), None);
        assert_eq!(AngleSnap3d::from_degrees(invalid), None);
        assert_eq!(ScaleSnap3d::new(invalid), None);
    }
    let grid = GridSnap3d::new(2.0).unwrap();
    assert_eq!(
        grid.snap_point(Vec3::new(-5.0, 7.0, 0.8)),
        Some(Vec3::new(-6.0, 8.0, 0.0))
    );
    assert_eq!(grid.snap_point(Vec3::splat(f32::NAN)), None);
    assert_eq!(AngleSnap3d::from_radians(0.5).unwrap().step_radians(), 0.5);
}

#[test]
fn invalid_or_unrepresentable_gizmo_geometry_cannot_start_a_drag() {
    assert!(
        Gizmo3d::new(
            Vec3::splat(f32::NAN),
            Quat::IDENTITY,
            GizmoSpace::Local,
            GizmoMode3d::Rotate
        )
        .is_none()
    );
    assert!(
        Gizmo3d::new(
            Vec3::ZERO,
            Quat::from_xyzw(0.0, 0.0, 0.0, 0.0),
            GizmoSpace::Local,
            GizmoMode3d::Rotate
        )
        .is_none()
    );
    let camera = camera(Vec3::Z * 10.0, projections()[0]);
    let hidden = Gizmo3d::new(
        Vec3::Z * 20.0,
        Quat::IDENTITY,
        GizmoSpace::World,
        GizmoMode3d::Scale,
    )
    .unwrap();
    let center = panel(camera, Vec3::ZERO);
    assert_eq!(hidden.geometry(&camera, None, None), None);
    assert!(hidden.begin_drag(&camera, center).is_none());
    assert!(
        GizmoDrag3d::begin(gizmo(GizmoMode3d::Translate), &camera, ScaleUniform, center).is_none()
    );

    let pivot = Vec3::splat(1e20);
    let large = ViewportCamera3D::new(
        camera.panel_size(),
        pivot + Vec3::Z * 1e15,
        pivot,
        ViewportProjection3D::Orthographic {
            vertical_size: 10.0,
            near: 0.1,
            far: 1e18,
        },
    )
    .unwrap();
    let unrepresentable =
        Gizmo3d::new(pivot, Quat::IDENTITY, GizmoSpace::World, GizmoMode3d::Scale).unwrap();
    assert_eq!(unrepresentable.geometry(&large, None, None), None);
}
