use std::f32::consts::FRAC_PI_2;

use nara_core::{Affine3A, AssetId, EntityUuid, Mat3, Mat4, Quat, Vec3};
use nara_dev_protocol::gizmo::{GizmoMode3d, GizmoSpace};
use nara_editor_core::{EditorDocument, EditorError, EditorRegistry, EditorSession};
use nara_editor_viewport::viewport3d::{
    Gizmo3d, GizmoDelta3d, GizmoSelection3d, GizmoTransformError,
};
use nara_scene::{
    authoring::{PrefabInstance, SceneDocument, SceneEntity, builtin_component_schemas},
    spatial::Transform3d,
};

fn id(serial: u64) -> EntityUuid {
    format!("fc46193e-2e80-4a44-934a-{serial:012x}")
        .parse()
        .unwrap()
}

fn scene(rows: impl IntoIterator<Item = SceneEntity>) -> SceneDocument {
    let mut scene = SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea745".parse().unwrap());
    scene.entities.extend(rows);
    scene
}

fn session(rows: impl IntoIterator<Item = SceneEntity>) -> EditorSession {
    let registry =
        EditorRegistry::new(builtin_component_schemas().unwrap(), Default::default()).unwrap();
    EditorSession::new(EditorDocument::new(scene(rows)).unwrap(), registry)
}

fn row(serial: u64, parent: Option<u64>, transform: Option<Transform3d>) -> SceneEntity {
    let mut row = SceneEntity::new(id(serial), format!("Actor {serial}"));
    row.parent = parent.map(id);
    if let Some(transform) = transform {
        row.set(&transform).unwrap();
    }
    row
}

fn authored(session: &EditorSession, serial: u64) -> Option<Transform3d> {
    session
        .preview_scene()
        .entities
        .iter()
        .find(|row| row.id == id(serial))
        .unwrap()
        .typed()
        .unwrap()
}

fn gizmo(pivot: Vec3, mode: GizmoMode3d) -> Gizmo3d {
    Gizmo3d::new(pivot, Quat::IDENTITY, GizmoSpace::World, mode).unwrap()
}

fn assert_vec(actual: Vec3, expected: Vec3) {
    assert!(
        actual.abs_diff_eq(expected, 2e-5),
        "expected {expected:?}, got {actual:?}"
    );
}

fn assert_affine(actual: Affine3A, expected: Affine3A) {
    let actual = Mat4::from(actual);
    let expected = Mat4::from(expected);
    assert!(
        actual.abs_diff_eq(expected, 3e-5),
        "expected {expected:?}, got {actual:?}"
    );
}

#[test]
fn mixed_hierarchy_world_translation_has_one_undo_and_moves_descendants_once() {
    let parent = Transform3d {
        translation: Vec3::new(8.0, 4.0, -5.0),
        rotation: Quat::from_rotation_z(0.8),
        scale: Vec3::new(2.0, 3.0, 0.5),
    };
    let first = Transform3d {
        translation: Vec3::new(3.0, -2.0, 1.5),
        rotation: Quat::from_rotation_x(0.3),
        scale: Vec3::new(1.0, 2.0, -1.0),
    };
    let child = Transform3d::from_translation(Vec3::new(1.0, 5.0, 3.0));
    let separate = Transform3d::from_translation(Vec3::splat(-6.0));
    let mut session = session([
        row(1, None, Some(parent)),
        row(2, Some(1), Some(first)),
        row(3, Some(2), None),
        row(4, Some(3), Some(child)),
        row(5, None, Some(separate)),
        row(6, None, None),
    ]);
    session
        .selection_mut()
        .replace([id(4), id(5), id(6), id(2)]);
    let before = session.document().scene().clone();
    let gizmo = gizmo(Vec3::new(2.0, 1.0, -3.0), GizmoMode3d::Translate);
    let mut gesture = GizmoSelection3d::begin(&mut session, gizmo, |entity| {
        assert_eq!(entity, id(1));
        Some(parent.affine())
    })
    .unwrap()
    .unwrap();
    assert_eq!(gesture.gizmo(), gizmo);
    for movement in [Vec3::X, Vec3::Y * 3.0, Vec3::new(2.0, -3.0, 1.0)] {
        assert!(
            gesture
                .apply(&mut session, GizmoDelta3d::Translation(movement))
                .unwrap()
        );
        assert!(!session.can_undo());
        let edited = authored(&session, 2).unwrap();
        assert_eq!(edited.rotation, first.rotation);
        assert_eq!(edited.scale, first.scale);
        let moved = parent.affine() * edited.affine();
        let original = parent.affine() * first.affine();
        assert_affine(moved, Affine3A::from_translation(movement) * original);
        assert_affine(
            moved * child.affine(),
            Affine3A::from_translation(movement) * original * child.affine(),
        );
        assert_eq!(authored(&session, 3), None);
        assert_eq!(authored(&session, 4), Some(child));
        assert_vec(
            authored(&session, 5).unwrap().translation,
            separate.translation + movement,
        );
        assert_eq!(
            authored(&session, 6),
            Some(Transform3d::from_translation(movement))
        );
    }
    assert!(gesture.commit(&mut session));
    let after = session.document().scene().clone();
    assert!(session.undo().unwrap());
    assert_eq!(session.document().scene(), &before);
    assert!(!session.can_undo());
    assert!(session.redo().unwrap());
    assert_eq!(session.document().scene(), &after);
    assert!(!session.can_redo());
}

#[test]
fn dropping_the_gizmo_selection_restores_the_preview_before_the_next_drag() {
    let mut session = session([row(1, None, Some(Transform3d::IDENTITY))]);
    session.selection_mut().replace([id(1)]);
    let before = session.document().scene().clone();
    let gizmo = gizmo(Vec3::ZERO, GizmoMode3d::Translate);
    let mut drag = GizmoSelection3d::begin(&mut session, gizmo, |_| None)
        .unwrap()
        .unwrap();
    assert!(
        drag.apply(&mut session, GizmoDelta3d::Translation(Vec3::X))
            .unwrap()
    );
    assert_ne!(session.preview_scene(), &before);
    drop(drag);

    let next = GizmoSelection3d::begin(&mut session, gizmo, |_| None)
        .unwrap()
        .unwrap();
    assert_eq!(session.document().scene(), &before);
    assert_eq!(session.preview_scene(), &before);
    assert!(next.cancel(&mut session));
    assert!(!session.can_undo());
}

#[test]
fn escape_cancel_and_a_return_to_the_press_restore_exact_component_records() {
    let first = Transform3d {
        rotation: Quat::from_xyzw(0.0, 0.0, 0.0, 2.0),
        scale: Vec3::new(-2.0, 1.0, 0.0),
        ..Transform3d::IDENTITY
    };
    let mut session = session([
        row(1, None, Some(first)),
        row(2, Some(1), None),
        row(3, None, None),
    ]);
    session.selection_mut().replace([id(1), id(2), id(3)]);
    let gizmo = gizmo(Vec3::ZERO, GizmoMode3d::Translate);
    let before = session.document().scene().clone();
    for escape in [false, true] {
        let mut gesture = GizmoSelection3d::begin(&mut session, gizmo, |_| None)
            .unwrap()
            .unwrap();
        assert!(
            !gesture
                .apply(&mut session, GizmoDelta3d::Translation(Vec3::ZERO))
                .unwrap()
        );
        let delta = GizmoDelta3d::Translation(Vec3::Z * 2.0);
        assert!(gesture.apply(&mut session, delta).unwrap());
        assert!(!gesture.apply(&mut session, delta).unwrap());
        assert_ne!(session.document().scene(), &before);
        if escape {
            assert!(gesture.cancel(&mut session));
        } else {
            assert!(
                gesture
                    .apply(&mut session, GizmoDelta3d::Translation(Vec3::ZERO))
                    .unwrap()
            );
            assert!(!gesture.commit(&mut session));
        }
        assert_eq!(session.document().scene(), &before);
        assert!(!session.gesture_active());
        assert!(!session.can_undo());
    }
}

#[test]
fn group_rotation_uses_the_shared_pivot_and_preserves_trs_with_a_uniform_parent() {
    let parent = Transform3d {
        translation: Vec3::new(-5.0, -2.0, 3.0),
        rotation: Quat::from_rotation_y(0.4),
        scale: Vec3::splat(2.5),
    };
    let first = Transform3d {
        translation: Vec3::new(3.0, -2.0, 1.5),
        rotation: Quat::from_rotation_x(0.8),
        scale: Vec3::new(-1.0, 0.0, 2.0),
    };
    let other = Transform3d::from_translation(Vec3::new(7.0, 1.0, 1.0));
    let mut session = session([
        row(1, None, Some(parent)),
        row(2, Some(1), Some(first)),
        row(3, None, Some(other)),
    ]);
    session.selection_mut().replace([id(3), id(2)]);
    let pivot = Vec3::new(4.0, -2.0, -1.0);
    let gizmo = gizmo(pivot, GizmoMode3d::Rotate);
    let mut gesture = GizmoSelection3d::begin(&mut session, gizmo, |_| Some(parent.affine()))
        .unwrap()
        .unwrap();
    let rotation = Quat::from_rotation_y(FRAC_PI_2);
    let delta = GizmoDelta3d::Rotation {
        axis: Vec3::Y,
        radians: f64::from(FRAC_PI_2),
    };
    assert!(gesture.apply(&mut session, delta).unwrap());
    let around = Affine3A::from_rotation_translation(rotation, pivot - rotation * pivot);
    let edited = authored(&session, 2).unwrap();
    assert_vec(edited.scale, first.scale);
    assert_affine(
        parent.affine() * edited.affine(),
        around * parent.affine() * first.affine(),
    );
    assert_affine(
        authored(&session, 3).unwrap().affine(),
        around * other.affine(),
    );
    assert!(gesture.commit(&mut session));
}

#[test]
fn local_axis_scale_uses_the_captured_world_basis_and_undoes_the_edit() {
    let parent = Transform3d {
        translation: Vec3::new(8.0, 4.0, -5.0),
        rotation: Quat::from_rotation_y(0.65),
        scale: Vec3::splat(2.0),
    };
    let original = Transform3d {
        translation: Vec3::new(3.0, 4.0, 5.0),
        rotation: Quat::from_rotation_z(0.67),
        scale: Vec3::new(-3.0, 2.0, 4.0),
    };
    let world = parent.affine() * original.affine();
    let pivot = Vec3::from(world.translation) - parent.rotation * original.rotation * Vec3::X;
    let basis = parent.rotation * original.rotation;
    let gizmo = Gizmo3d::new(pivot, basis, GizmoSpace::Local, GizmoMode3d::Scale).unwrap();
    let mut session = session([row(1, None, Some(parent)), row(2, Some(1), Some(original))]);
    session.selection_mut().replace([id(2)]);
    let mut gesture = GizmoSelection3d::begin(&mut session, gizmo, |_| Some(parent.affine()))
        .unwrap()
        .unwrap();
    assert!(
        gesture
            .apply(&mut session, GizmoDelta3d::Scale(Vec3::new(2.0, 1.0, 1.0)))
            .unwrap()
    );
    let edited = authored(&session, 2).unwrap();
    assert_vec(edited.scale, Vec3::new(-6.0, 2.0, 4.0));
    assert!(edited.orientation().dot(original.orientation()).abs() > 1.0 - 1e-6);
    assert_vec(
        Vec3::from((parent.affine() * edited.affine()).translation),
        pivot + basis * Vec3::X * 2.0,
    );
    assert!(gesture.commit(&mut session));
    assert!(session.undo().unwrap());
    assert_eq!(authored(&session, 2), Some(original));
    assert!(!session.can_undo());
}

#[test]
fn nonuniform_parent_shear_keeps_world_position_and_fits_a_signed_local_trs() {
    let grandparent = Transform3d {
        rotation: Quat::from_rotation_y(0.44),
        scale: Vec3::new(2.0, 0.4, -3.0),
        ..Transform3d::IDENTITY
    };
    let parent = Transform3d {
        translation: Vec3::new(-6.0, 2.0, 5.0),
        rotation: Quat::from_rotation_z(0.65),
        scale: Vec3::new(0.8, 2.0, 1.5),
    };
    let parent_world = grandparent.affine() * parent.affine();
    assert!(Transform3d::try_from_affine(parent_world).is_none());
    let original = Transform3d {
        translation: Vec3::new(2.0, -3.0, 4.0),
        rotation: Quat::from_rotation_x(0.5),
        scale: Vec3::new(-1.0, 2.0, 3.0),
    };
    let mut session = session([
        row(1, None, Some(grandparent)),
        row(2, Some(1), Some(parent)),
        row(3, Some(2), Some(original)),
    ]);
    session.selection_mut().replace([id(3)]);
    let pivot = Vec3::new(1.0, -3.0, -5.0);
    let gizmo = gizmo(pivot, GizmoMode3d::Rotate);
    let mut gesture = GizmoSelection3d::begin(&mut session, gizmo, |entity| {
        assert_eq!(entity, id(2));
        Some(parent_world)
    })
    .unwrap()
    .unwrap();
    let rotation = Quat::from_rotation_z(0.55);
    let delta = GizmoDelta3d::Rotation {
        axis: Vec3::Z,
        radians: f64::from(0.55_f32),
    };
    assert!(gesture.apply(&mut session, delta).unwrap());
    let edited = authored(&session, 3).unwrap();
    let ideal_world = Affine3A::from_rotation_translation(rotation, pivot - rotation * pivot)
        * parent_world
        * original.affine();
    let ideal_local = parent_world.inverse() * ideal_world;
    assert!(Transform3d::try_from_affine(ideal_local).is_none());
    assert_vec(edited.translation, Vec3::from(ideal_local.translation));
    let actual = Mat3::from(edited.affine().matrix3);
    let ideal = Mat3::from(ideal_local.matrix3);
    assert_vec(actual.x_axis, ideal.x_axis);
    assert!(
        actual
            .x_axis
            .normalize()
            .dot(actual.y_axis.normalize())
            .abs()
            < 1e-6
    );
    assert!(
        actual
            .y_axis
            .normalize()
            .dot(actual.z_axis.normalize())
            .abs()
            < 1e-6
    );
    assert!(edited.scale.x < 0.0 && edited.scale.y > 0.0 && edited.scale.z > 0.0);
    assert!(gesture.cancel(&mut session));
    assert_eq!(authored(&session, 3), Some(original));
}

#[test]
fn missing_or_singular_parents_and_invalid_deltas_leave_the_document_unchanged() {
    let mut session = session([
        row(1, None, Some(Transform3d::IDENTITY)),
        row(
            2,
            Some(1),
            Some(Transform3d::from_translation(Vec3::X * f32::MAX)),
        ),
        row(3, None, Some(Transform3d::IDENTITY)),
    ]);
    let gizmo = gizmo(Vec3::ZERO, GizmoMode3d::Translate);
    assert!(
        GizmoSelection3d::begin(&mut session, gizmo, |_| None)
            .unwrap()
            .is_none()
    );
    session.selection_mut().replace([id(3), id(2)]);
    for parent_world in [None, Some(Affine3A::from_scale(Vec3::Z))] {
        assert!(matches!(
            GizmoSelection3d::begin(&mut session, gizmo, |_| parent_world),
            Err(GizmoTransformError::InvalidParent(parent)) if parent == id(1)
        ));
        assert!(!session.gesture_active());
    }
    let before = session.document().scene().clone();
    let mut gesture = GizmoSelection3d::begin(&mut session, gizmo, |_| Some(Affine3A::IDENTITY))
        .unwrap()
        .unwrap();
    assert!(matches!(
        GizmoSelection3d::begin(&mut session, gizmo, |_| Some(Affine3A::IDENTITY)),
        Err(GizmoTransformError::Editor(EditorError::GestureActive))
    ));
    assert!(matches!(
        gesture.apply(&mut session, GizmoDelta3d::Scale(Vec3::ONE)),
        Err(GizmoTransformError::InvalidDelta)
    ));
    assert!(matches!(
        gesture.apply(&mut session, GizmoDelta3d::Translation(Vec3::X * f32::MAX)),
        Err(GizmoTransformError::InvalidTransform(entity)) if entity == id(2)
    ));
    assert_eq!(session.document().scene(), &before);
    assert!(
        gesture
            .apply(&mut session, GizmoDelta3d::Translation(Vec3::Y))
            .unwrap()
    );
    assert!(gesture.cancel(&mut session));
    assert_eq!(session.document().scene(), &before);
}

#[test]
fn scale_edits_reject_overflow_and_preserve_nonzero_authored_axes() {
    let original = Transform3d {
        scale: Vec3::new(f32::MAX, -2.0, f32::from_bits(1)),
        ..Transform3d::IDENTITY
    };
    let mut session = session([row(1, None, Some(original))]);
    session.selection_mut().replace([id(1)]);
    let gizmo = gizmo(Vec3::ZERO, GizmoMode3d::Scale);
    let mut gesture = GizmoSelection3d::begin(&mut session, gizmo, |_| None)
        .unwrap()
        .unwrap();
    for factors in [
        Vec3::splat(2.0),
        Vec3::splat(0.01),
        Vec3::new(2.0, 1.0, 1.0),
        Vec3::new(1.0, 1.0, 0.01),
    ] {
        assert!(matches!(
            gesture.apply(&mut session, GizmoDelta3d::Scale(factors)),
            Err(GizmoTransformError::InvalidTransform(entity)) if entity == id(1)
        ));
        assert_eq!(authored(&session, 1), Some(original));
    }
    assert!(
        gesture
            .apply(&mut session, GizmoDelta3d::Scale(Vec3::new(1.0, 2.0, 1.0)))
            .unwrap()
    );
    assert_eq!(
        authored(&session, 1).unwrap().scale,
        Vec3::new(f32::MAX, -4.0, f32::from_bits(1))
    );
    assert!(gesture.cancel(&mut session));
    assert_eq!(authored(&session, 1), Some(original));
}

#[test]
fn returning_a_prefab_gizmo_to_its_initial_pose_does_not_store_a_redundant_override() {
    let prefab_id = AssetId::try_from_uuid(id(4).as_uuid()).unwrap();
    let prefab = scene([row(2, None, Some(Transform3d::from_translation(Vec3::ONE)))]);
    let mut instance = row(1, None, None);
    instance.prefab = Some(PrefabInstance::new(prefab_id));
    let mut session = session([instance]);
    session.set_prefabs([(prefab_id, prefab)].into()).unwrap();
    session.selection_mut().replace([id(1)]);
    let before = session.document().scene().clone();
    let gizmo = gizmo(Vec3::ONE, GizmoMode3d::Translate);
    let mut gesture = GizmoSelection3d::begin(&mut session, gizmo, |_| None)
        .unwrap()
        .unwrap();
    assert!(
        gesture
            .apply(&mut session, GizmoDelta3d::Translation(Vec3::X))
            .unwrap()
    );
    assert_eq!(
        authored(&session, 1),
        Some(Transform3d::from_translation(Vec3::ONE + Vec3::X))
    );
    assert!(
        gesture
            .apply(&mut session, GizmoDelta3d::Translation(Vec3::ZERO))
            .unwrap()
    );
    assert!(!gesture.commit(&mut session));
    assert_eq!(session.document().scene(), &before);
    assert!(!session.can_undo());
}

#[test]
fn inherited_child_without_transform_is_rejected_before_opening_a_gesture() {
    let prefab_id = AssetId::try_from_uuid(id(4).as_uuid()).unwrap();
    let prefab = scene([
        row(2, None, Some(Transform3d::IDENTITY)),
        row(3, Some(2), None),
    ]);
    let mut instance = row(1, None, None);
    instance.prefab = Some(PrefabInstance::new(prefab_id));
    let mut session = session([instance, row(5, None, Some(Transform3d::IDENTITY))]);
    session.set_prefabs([(prefab_id, prefab)].into()).unwrap();
    let inherited = session
        .preview_scene()
        .entities
        .iter()
        .find(|row| row.parent == Some(id(1)))
        .unwrap();
    assert!(session.is_inherited_entity(inherited.id));
    assert!(inherited.typed::<Transform3d>().unwrap().is_none());
    let inherited = inherited.id;
    let before = session.document().scene().clone();
    session.selection_mut().replace([id(5), inherited]);
    let tool = gizmo(Vec3::ZERO, GizmoMode3d::Translate);
    let result = GizmoSelection3d::begin(&mut session, tool, |_| {
        panic!("inherited child should be rejected before parent lookup")
    });
    assert!(matches!(
        result,
        Err(GizmoTransformError::Editor(
            EditorError::InheritedPrefabChild
        ))
    ));
    assert!(!session.gesture_active());
    assert!(!session.can_undo());
    assert_eq!(session.document().scene(), &before);
}

#[test]
fn local_scale_under_nonuniform_parent_preserves_authored_rotation() {
    let parent = Transform3d {
        scale: Vec3::new(2., 1., 1.),
        ..Default::default()
    };
    let child = Transform3d {
        rotation: Quat::from_rotation_z(FRAC_PI_2 / 2.),
        translation: Vec3::new(1., 2., 3.),
        ..Default::default()
    };
    let world = parent.affine() * child.affine();
    assert!(Transform3d::try_from_affine(world).is_none());
    let gizmo =
        Gizmo3d::local_scale(world.translation.into(), parent.affine(), child.rotation).unwrap();
    assert_vec(
        gizmo.rotation() * Vec3::X,
        Vec3::new(2., 1., 0.).normalize(),
    );
    use nara_editor_viewport::viewport3d::{
        GizmoHandle3d, GizmoShape3d, PanelSize, ViewportCamera3D,
    };
    let pivot = gizmo.pivot();
    let camera = ViewportCamera3D::new(
        PanelSize::new(500., 500.).unwrap(),
        pivot + Vec3::Z * 8.,
        pivot,
        Default::default(),
    )
    .unwrap();
    let geometry = gizmo.geometry(&camera, None, None).unwrap();
    for (handle, axis) in [
        (GizmoHandle3d::ScaleX, Vec3::X),
        (GizmoHandle3d::ScaleY, Vec3::Y),
    ] {
        let item = geometry
            .handles
            .iter()
            .find(|item| item.handle == handle)
            .unwrap();
        let GizmoShape3d::Cube { center, .. } = item.shape else {
            panic!("scale handle")
        };
        assert_vec(
            (center - pivot).normalize(),
            parent
                .affine()
                .transform_vector3(child.rotation * axis)
                .normalize(),
        );
    }
    let mut session = session([row(1, None, Some(parent)), row(2, Some(1), Some(child))]);
    session.selection_mut().replace([id(2)]);
    let mut drag = GizmoSelection3d::begin(&mut session, gizmo, |_| Some(parent.affine()))
        .unwrap()
        .unwrap();
    assert!(
        drag.apply(&mut session, GizmoDelta3d::Scale(Vec3::new(2., 1., 1.)))
            .unwrap()
    );
    assert!(drag.commit(&mut session));
    let expected = Transform3d {
        scale: Vec3::new(2., 1., 1.),
        ..child
    };
    assert_eq!(authored(&session, 2), Some(expected));
    assert!(session.undo().unwrap());
    assert_eq!(authored(&session, 2), Some(child));
    assert!(session.redo().unwrap());
    assert_eq!(authored(&session, 2), Some(expected));
}
