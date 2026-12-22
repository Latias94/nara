use nara_core::{Affine2, Affine3A, EntityUuid, Quat, Vec2, Vec3};
use nara_dev_protocol::gizmo::{GizmoMode3d, GizmoSpace};
use nara_editor_core::{EditorDocument, EditorRegistry, EditorSession};
use nara_editor_viewport::{
    viewport::{
        Gizmo2D, GizmoDelta2D, GizmoSelection2D, GizmoTransformError, WorldPoint, project_affine_xy,
    },
    viewport3d::{Gizmo3d, GizmoDelta3d, GizmoSelection3d},
};
use nara_scene::{
    authoring::{SceneDocument, SceneEntity, builtin_component_schemas},
    spatial::{RenderOrder2d, Transform},
};

fn id(serial: u64) -> EntityUuid {
    format!("fc46193e-2e80-4a44-934a-{serial:012x}")
        .parse()
        .unwrap()
}

fn registry() -> EditorRegistry {
    EditorRegistry::new(builtin_component_schemas().unwrap(), Default::default()).unwrap()
}

fn session(rows: impl IntoIterator<Item = SceneEntity>) -> EditorSession {
    let mut scene = SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea745".parse().unwrap());
    scene.entities.extend(rows);
    EditorSession::new(EditorDocument::new(scene).unwrap(), registry())
}

fn row(serial: u64, parent: Option<u64>, transform: Transform) -> SceneEntity {
    let mut row = SceneEntity::new(id(serial), format!("Actor {serial}"));
    row.parent = parent.map(id);
    row.set(&transform).unwrap();
    row
}

fn authored(session: &EditorSession, serial: u64) -> Transform {
    session
        .preview_scene()
        .entities
        .iter()
        .find(|row| row.id == id(serial))
        .unwrap()
        .typed::<Transform>()
        .unwrap()
        .unwrap()
}

#[test]
fn switching_gizmo_modes_keeps_trs_order_undo_redo_and_save_reopen() {
    let original = Transform {
        translation: Vec3::new(3.0, -2.0, 11.0),
        rotation: Quat::from_rotation_z(0.2)
            * Quat::from_rotation_x(0.4)
            * Quat::from_rotation_y(-0.3),
        scale: Vec3::new(-2.0, 3.0, -4.0),
    };
    let order = RenderOrder2d {
        layer: 8,
        sub_order: 2.75,
        y_sort_offset: Some(-1.5),
        sort_group: Some(7),
    };
    let mut entity = row(1, None, original);
    entity.set(&order).unwrap();
    let mut session = session([entity]);
    session.selection_mut().replace([id(1)]);
    let mut states = vec![session.authoring_snapshot()];
    for delta in [
        GizmoDelta2D::Translation(Vec2::new(4.0, -3.0)),
        GizmoDelta2D::Rotation(0.6),
        GizmoDelta2D::Scale(Vec2::splat(1.5)),
    ] {
        let before = authored(&session, 1);
        let gizmo = Gizmo2D::new(WorldPoint(before.xy()), 0.0).unwrap();
        let mut drag = GizmoSelection2D::begin(&mut session, gizmo, |_| None)
            .unwrap()
            .unwrap();
        assert!(drag.apply(&mut session, delta).unwrap());
        assert!(drag.commit(&mut session));
        let after = authored(&session, 1);
        assert_eq!(after.translation.z, original.translation.z);
        assert_eq!(after.scale.z, original.scale.z);
        assert!(
            ((after.orientation() * Vec3::Z).z - (original.orientation() * Vec3::Z).z).abs() < 2e-5
        );
        match delta {
            GizmoDelta2D::Translation(movement) => {
                assert_eq!(after.xy(), before.xy() + movement);
                assert_eq!(after.rotation, before.rotation);
                assert_eq!(after.scale, before.scale);
            }
            GizmoDelta2D::Rotation(angle) => {
                let expected = (Quat::from_rotation_z(angle) * before.orientation()).normalize();
                assert!(after.orientation().dot(expected).abs() > 1.0 - 2e-5);
            }
            GizmoDelta2D::Scale(factors) => {
                let before_area = project_affine_xy(before.affine()).matrix2.determinant();
                let after_area = project_affine_xy(after.affine()).matrix2.determinant();
                assert!((after_area - before_area * factors.x * factors.y).abs() < 2e-4);
                assert!(after.scale.x < 0.0 && after.scale.y > 0.0);
            }
        }
        let snapshot = session.authoring_snapshot();
        assert_eq!(
            snapshot.entity(id(1)).unwrap().local_render_order_2d,
            Some(order)
        );
        states.push(snapshot);
    }
    let before = authored(&session, 1);
    let gizmo = Gizmo3d::new(
        before.translation,
        Quat::IDENTITY,
        GizmoSpace::World,
        GizmoMode3d::Translate,
    )
    .unwrap();
    let mut drag = GizmoSelection3d::begin(&mut session, gizmo, |_| None)
        .unwrap()
        .unwrap();
    assert!(
        drag.apply(&mut session, GizmoDelta3d::Translation(Vec3::Z * 7.0))
            .unwrap()
    );
    assert!(drag.commit(&mut session));
    let translated = authored(&session, 1);
    assert_eq!(translated.translation, before.translation + Vec3::Z * 7.0);
    assert_eq!(translated.rotation, before.rotation);
    assert_eq!(translated.scale, before.scale);
    states.push(session.authoring_snapshot());
    let gizmo = Gizmo3d::local_scale(
        translated.translation,
        Affine3A::IDENTITY,
        translated.rotation,
    )
    .unwrap();
    let mut drag = GizmoSelection3d::begin(&mut session, gizmo, |_| None)
        .unwrap()
        .unwrap();
    assert!(
        drag.apply(&mut session, GizmoDelta3d::Scale(Vec3::new(1.0, 1.0, 1.5)))
            .unwrap()
    );
    assert!(drag.commit(&mut session));
    let spatial = authored(&session, 1);
    assert_eq!(spatial.rotation, translated.rotation);
    assert_eq!(spatial.scale, translated.scale * Vec3::new(1.0, 1.0, 1.5));
    states.push(session.authoring_snapshot());
    let gizmo = Gizmo2D::new(WorldPoint(spatial.xy()), 0.0).unwrap();
    let mut drag = GizmoSelection2D::begin(&mut session, gizmo, |_| None)
        .unwrap()
        .unwrap();
    for delta in [
        GizmoDelta2D::Translation(Vec2::ZERO),
        GizmoDelta2D::Rotation(0.0),
        GizmoDelta2D::Scale(Vec2::ONE),
    ] {
        assert!(!drag.apply(&mut session, delta).unwrap());
    }
    assert!(!drag.commit(&mut session));
    assert_eq!(&session.authoring_snapshot(), states.last().unwrap());
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("mixed-gizmos.scene.ron");
    session.save_as(&path).unwrap();
    let reopened = EditorSession::new(EditorDocument::open(&path).unwrap(), registry());
    assert_eq!(&reopened.authoring_snapshot(), states.last().unwrap());
    for expected in states[..states.len() - 1].iter().rev() {
        assert!(session.undo().unwrap());
        assert_eq!(&session.authoring_snapshot(), expected);
    }
    assert!(!session.can_undo());
    for expected in states.iter().skip(1) {
        assert!(session.redo().unwrap());
        assert_eq!(&session.authoring_snapshot(), expected);
    }
    assert!(!session.can_redo());
}

#[test]
fn planar_pivots_under_tilted_reflected_sheared_parents_include_local_geometric_z() {
    let outer = Transform {
        translation: Vec3::new(-4.0, 7.0, 9.0),
        rotation: Quat::from_rotation_y(0.45),
        scale: Vec3::new(-2.0, 3.0, 4.0),
    };
    let parent = Transform {
        translation: Vec3::new(2.0, -3.0, 4.0),
        rotation: Quat::from_rotation_z(0.25) * Quat::from_rotation_x(0.3),
        scale: Vec3::new(0.75, 1.25, 2.0),
    };
    let original = Transform {
        translation: Vec3::new(3.0, -2.0, 5.0),
        rotation: Quat::from_rotation_z(0.2) * Quat::from_rotation_y(0.3),
        scale: Vec3::new(-1.0, 2.0, -3.0),
    };
    let parent_world = outer.affine() * parent.affine();
    let projected = project_affine_xy(parent_world);
    assert!(projected.matrix2.determinant() < 0.0);
    assert!(projected.matrix2.x_axis.dot(projected.matrix2.y_axis).abs() > 0.1);
    let origin = parent_world
        .transform_point3(original.translation)
        .truncate();
    assert!(!origin.abs_diff_eq(projected.transform_point2(original.xy()), 0.1));
    let pivot = Vec2::new(6.0, -5.0);
    let order = RenderOrder2d {
        sub_order: 2.0,
        ..Default::default()
    };
    let mut child = row(3, Some(2), original);
    child.set(&order).unwrap();
    let rows = [row(1, None, outer), row(2, Some(1), parent), child];
    for delta in [
        GizmoDelta2D::Translation(Vec2::new(4.0, -3.0)),
        GizmoDelta2D::Rotation(0.6),
        GizmoDelta2D::Scale(Vec2::new(2.0, 0.5)),
        GizmoDelta2D::Scale(Vec2::splat(1.4)),
    ] {
        let mut session = session(rows.clone());
        session.selection_mut().replace([id(3)]);
        let before = session.authoring_snapshot();
        let gizmo = Gizmo2D::new(WorldPoint(pivot), 0.0).unwrap();
        let mut drag = GizmoSelection2D::begin(&mut session, gizmo, |parent| {
            assert_eq!(parent, id(2));
            Some(parent_world)
        })
        .unwrap()
        .unwrap();
        if matches!(delta, GizmoDelta2D::Scale(v) if v.x != v.y) {
            // The requested world shear cannot be authored with fixed local axes.
            assert!(matches!(
                drag.apply(&mut session, delta),
                Err(GizmoTransformError::InvalidTransform(_))
            ));
            assert!(!drag.commit(&mut session));
            assert_eq!(session.authoring_snapshot(), before);
            continue;
        }
        assert!(drag.apply(&mut session, delta).unwrap());
        assert!(drag.commit(&mut session));
        let edited = authored(&session, 3);
        assert_eq!(edited.translation.z, original.translation.z);
        assert_eq!(edited.scale.z, original.scale.z);
        let expected = match delta {
            GizmoDelta2D::Translation(movement) => origin + movement,
            GizmoDelta2D::Rotation(angle) => {
                pivot + Affine2::from_angle(angle).transform_vector2(origin - pivot)
            }
            GizmoDelta2D::Scale(factors) => pivot + (origin - pivot) * factors,
        };
        let actual = parent_world.transform_point3(edited.translation).truncate();
        assert!(
            actual.abs_diff_eq(expected, 2e-4),
            "{actual:?} vs {expected:?}"
        );
        let after = session.authoring_snapshot();
        assert_eq!(
            after.entity(id(3)).unwrap().local_render_order_2d,
            Some(order)
        );
        assert!(session.undo().unwrap());
        assert_eq!(session.authoring_snapshot(), before);
        assert!(session.redo().unwrap());
        assert_eq!(session.authoring_snapshot(), after);
    }
}

#[test]
fn planar_gizmo_rejects_edge_on_parent_before_leasing() {
    let parent = Transform::from_rotation(Quat::from_xyzw(0.5, 0.5, 0.5, 0.5));
    let parent_world = parent.affine();
    assert_eq!(parent_world.matrix3.determinant(), 1.0);
    assert_eq!(project_affine_xy(parent_world).matrix2.determinant(), 0.0);
    let child = Transform::from_xyz(1.0, 2.0, 3.0);
    let mut session = session([row(1, None, parent), row(2, Some(1), child)]);
    session.selection_mut().replace([id(2)]);
    let original = session.authoring_snapshot();
    let gizmo = Gizmo2D::new(WorldPoint(Vec2::ZERO), 0.0).unwrap();
    let result = GizmoSelection2D::begin(&mut session, gizmo, |_| Some(parent_world));
    assert!(matches!(result, Err(GizmoTransformError::InvalidParent(parent)) if parent == id(1)));
    assert!(!session.gesture_active());
    assert!(!session.can_undo());
    assert_eq!(session.authoring_snapshot(), original);
}

#[test]
fn counter_tilted_y_scale_preserves_local_tilt_and_geometric_z() {
    let tilt = Quat::from_rotation_x(std::f32::consts::FRAC_PI_3);
    let parent = Transform::from_rotation(tilt);
    let child = Transform {
        rotation: tilt.inverse(),
        ..Transform::from_xyz(1., 2., 3.)
    };
    let pivot = project_affine_xy(parent.affine() * child.affine()).translation;
    for factor in [2., 0.5] {
        let mut session = session([row(1, None, parent), row(2, Some(1), child)]);
        session.selection_mut().replace([id(2)]);
        let gizmo = Gizmo2D::new(WorldPoint(pivot), 0.).unwrap();
        let mut drag = GizmoSelection2D::begin(&mut session, gizmo, |_| Some(parent.affine()))
            .unwrap()
            .unwrap();
        assert!(
            drag.apply(&mut session, GizmoDelta2D::Scale(Vec2::new(1., factor)))
                .unwrap()
        );
        assert!(drag.commit(&mut session));
        let after = authored(&session, 2);
        assert_eq!(after.rotation, child.rotation);
        assert_eq!(after.translation, child.translation);
        assert_eq!(after.scale, Vec3::new(1., factor, 1.));
        assert!(
            project_affine_xy(parent.affine() * after.affine())
                .matrix2
                .y_axis
                .abs_diff_eq(Vec2::Y * factor, 1e-5)
        );
    }
}
