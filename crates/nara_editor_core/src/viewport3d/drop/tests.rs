use nara_core::{AssetId, Vec2};
use nara_scene::authoring::builtin_component_schemas;

use super::*;
use crate::{
    EditorDocument, EditorRegistry,
    viewport3d::{PanelSize, ViewportProjection3D},
};

fn entity(suffix: u8) -> EntityUuid {
    format!("11111111-1111-4111-8111-{suffix:012}")
        .parse()
        .unwrap()
}

fn source(path: &str) -> SceneAsset {
    SceneAsset {
        id: "22222222-2222-4222-8222-222222222222".parse().unwrap(),
        hint: AssetPath::new(path).unwrap(),
    }
}

fn session() -> EditorSession {
    let scene = SceneDocument::new("33333333-3333-4333-8333-333333333333".parse().unwrap());
    let registry =
        EditorRegistry::new(builtin_component_schemas().unwrap(), Default::default()).unwrap();
    EditorSession::new(EditorDocument::new(scene).unwrap(), registry)
}

fn camera() -> ViewportCamera3D {
    ViewportCamera3D::new(
        PanelSize::new(200.0, 200.0).unwrap(),
        Vec3::Y * 10.0,
        Vec3::ZERO,
        ViewportProjection3D::Orthographic {
            vertical_size: 10.0,
            near: 1.0,
            far: 40.0,
        },
    )
    .unwrap()
}

fn ground_placement() -> PlacementPreview3D {
    PlacementPreview3D::project(camera(), PanelPoint(Vec2::new(126.0, 84.0)), None, None).unwrap()
}

fn check_one_undo_and_redo(session: &mut EditorSession, before: &SceneDocument) {
    let authored = session.document().scene().clone();
    let projected = session.preview_scene().clone();
    assert!(session.undo().unwrap());
    assert_eq!(session.document().scene(), before);
    assert!(!session.undo().unwrap());
    assert!(session.redo().unwrap());
    assert_eq!(session.document().scene(), &authored);
    assert_eq!(session.preview_scene(), &projected);
    assert!(!session.redo().unwrap());
}

#[test]
fn ground_placement_intersects_and_snaps_in_world_coordinates() {
    let preview = ground_placement();
    assert!(
        preview
            .position()
            .abs_diff_eq(Vec3::new(1.3, 0.0, -0.8), 1e-6)
    );
    assert_eq!(preview.normal(), Vec3::Y);
    assert_eq!(preview.transform().rotation, Quat::IDENTITY);

    let snapped = PlacementPreview3D::project(
        camera(),
        PanelPoint(Vec2::new(126.0, 84.0)),
        None,
        GridSnap3D::new(0.5),
    )
    .unwrap();
    assert_eq!(snapped.position(), Vec3::new(1.5, 0.0, -1.0));
}

#[test]
fn tilted_surface_keeps_the_snapped_preview_on_the_support_plane() {
    let camera = camera();
    let surface = PlacementSurface3D {
        point: Vec3::new(1.1, 2.32, -0.7),
        normal: Vec3::new(0.0, 1.0, 1.0),
    };
    let cursor = camera.world_to_panel(surface.point).unwrap().0;
    let preview =
        PlacementPreview3D::project(camera, cursor, Some(surface), GridSnap3D::new(0.5)).unwrap();
    assert!(
        (preview.position() - surface.point)
            .dot(preview.normal())
            .abs()
            < 1e-6
    );
    assert!((preview.transform().rotation * Vec3::Y).abs_diff_eq(preview.normal(), 1e-6));
    assert!((preview.position().x - 1.0).abs() < 1e-6);

    let down = PlacementSurface3D {
        normal: Vec3::NEG_Y,
        ..surface
    };
    let preview = PlacementPreview3D::project(camera, cursor, Some(down), None).unwrap();
    assert_eq!(preview.transform().rotation * Vec3::Y, Vec3::NEG_Y);
}

#[test]
fn placement_rejects_off_pane_grazing_and_invisible_hits() {
    let cursor = PanelPoint(Vec2::splat(100.0));
    let size = PanelSize::new(200.0, 200.0).unwrap();
    let horizontal =
        ViewportCamera3D::new(size, Vec3::Y, Vec3::Y + Vec3::NEG_Z, Default::default()).unwrap();
    let up = ViewportCamera3D::new(size, Vec3::Y, Vec3::Y * 2.0, Default::default()).unwrap();
    assert!(PlacementPreview3D::project(horizontal, cursor, None, None).is_none());
    assert!(PlacementPreview3D::project(up, cursor, None, None).is_none());
    assert!(
        PlacementPreview3D::project(camera(), PanelPoint(Vec2::new(-1.0, 100.0)), None, None)
            .is_none()
    );
    for surface in [
        PlacementSurface3D {
            point: Vec3::ZERO,
            normal: Vec3::ZERO,
        },
        PlacementSurface3D {
            point: Vec3::ZERO,
            normal: Vec3::NAN,
        },
        PlacementSurface3D {
            point: Vec3::Y * 11.0,
            normal: Vec3::Y,
        },
        PlacementSurface3D {
            point: Vec3::NEG_Y * 40.0,
            normal: Vec3::Y,
        },
    ] {
        assert!(PlacementPreview3D::project(camera(), cursor, Some(surface), None).is_none());
    }
}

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

#[test]
fn each_model_extension_stores_a_typed_source_and_undoes_in_one_action() {
    for extension in ["glb", "GLTF", "obj", "PLY", "stl"] {
        let mut session = session();
        let before = session.document().scene().clone();
        let placement = ground_placement();
        let asset = source(&format!("models/Robot.{extension}"));
        let id = entity(1);
        assert_eq!(
            commit_asset_drop_3d(&mut session, id, asset.clone(), placement).unwrap(),
            id
        );

        let authored = session.document().scene();
        assert_eq!(authored.assets.values().collect::<Vec<_>>(), [&asset]);
        let [row] = authored.entities.as_slice() else {
            panic!("expected one model root")
        };
        assert_eq!(row.name, "Robot");
        assert_eq!(row.parent, None);
        assert_eq!(
            row.typed::<Transform3d>().unwrap(),
            Some(placement.transform())
        );
        let model = row.typed::<ModelScene3dSource>().unwrap().unwrap();
        assert_eq!(model.model, AssetProductRef::primary(asset.id));
        assert!(model.material.is_none());
        assert!(!model.enable_cameras);
        assert_eq!(model.collider, "none");
        assert_eq!(
            SceneDocument::parse(&authored.to_ron().unwrap()).unwrap(),
            *authored
        );
        check_one_undo_and_redo(&mut session, &before);
    }
}

#[test]
fn prefab_drop_keeps_reference_and_inherits_scale_and_rotation_through_nested_roots() {
    let mut session = session();
    let before = session.document().scene().clone();
    let asset = source("prefabs/Robot.PREFAB.RON");
    let base_id: AssetId = "44444444-4444-4444-8444-444444444444".parse().unwrap();
    let mut base = SceneDocument::new("55555555-5555-4555-8555-555555555555".parse().unwrap());
    let original = Transform3d {
        translation: Vec3::splat(5.0),
        rotation: Quat::from_rotation_y(0.6),
        scale: Vec3::new(2.0, 0.5, 1.0),
    };
    let mut root = SceneEntity::new(entity(10), "Body");
    root.set(&original).unwrap();
    let mut child = SceneEntity::new(entity(11), "Arm");
    child.parent = Some(root.id);
    let child_transform = Transform3d::from_translation(Vec3::Y);
    child.set(&child_transform).unwrap();
    base.entities.extend([root, child]);
    let mut variant = SceneDocument::new("66666666-6666-4666-8666-666666666666".parse().unwrap());
    let mut root = SceneEntity::new(entity(12), "Variant");
    root.prefab = Some(PrefabInstance::new(base_id));
    variant.entities.push(root);
    session
        .set_prefabs([(base_id, base.clone()), (asset.id, variant.clone())].into())
        .unwrap();
    let id = entity(1);
    let placement = ground_placement();
    commit_asset_drop_3d(&mut session, id, asset.clone(), placement).unwrap();

    let authored = session.document().scene();
    let mount = &authored.entities[0];
    let reference = mount.prefab.as_ref().unwrap();
    assert_eq!(reference.asset, asset.id);
    assert_eq!(reference.overrides.len(), 1);
    assert!(reference.added_components.is_empty());
    assert!(mount.components.is_empty());
    assert_eq!(authored.assets.values().collect::<Vec<_>>(), [&asset]);
    assert_eq!(
        SceneDocument::parse(&authored.to_ron().unwrap()).unwrap(),
        *authored
    );
    let projected = &session.preview_scene().entities;
    let root = projected.iter().find(|row| row.id == id).unwrap();
    let child = projected.iter().find(|row| row.parent == Some(id)).unwrap();
    assert_eq!(
        root.typed::<Transform3d>().unwrap(),
        Some(Transform3d {
            translation: placement.position(),
            ..original
        })
    );
    assert_eq!(child.typed::<Transform3d>().unwrap(), Some(child_transform));
    check_one_undo_and_redo(&mut session, &before);
    assert_eq!(session.prefab_sources().get(&asset.id), Some(&variant));
    assert_eq!(session.prefab_sources().get(&base_id), Some(&base));
}

#[test]
fn prefab_without_transform_receives_one_as_an_instance_component() {
    let mut session = session();
    let before = session.document().scene().clone();
    let asset = source("prefabs/Marker.prefab.ron");
    let mut prefab = SceneDocument::new("77777777-7777-4777-8777-777777777777".parse().unwrap());
    prefab.entities.push(SceneEntity::new(entity(10), "Root"));
    session.set_prefabs([(asset.id, prefab)].into()).unwrap();
    let placement = ground_placement();
    commit_asset_drop_3d(&mut session, entity(1), asset, placement).unwrap();
    let row = &session.document().scene().entities[0];
    let reference = row.prefab.as_ref().unwrap();
    assert!(reference.overrides.is_empty());
    assert_eq!(reference.added_components.len(), 1);
    assert_eq!(
        session.preview_scene().entities[0]
            .typed::<Transform3d>()
            .unwrap(),
        Some(placement.transform())
    );
    check_one_undo_and_redo(&mut session, &before);
}

#[test]
fn rejected_drops_leave_aliases_entities_and_history_unchanged() {
    let mut session = session();
    let before = session.document().scene().clone();
    let placement = ground_placement();
    for path in ["models/Robot.unknown", "prefabs/Missing.prefab.ron"] {
        assert!(commit_asset_drop_3d(&mut session, entity(1), source(path), placement).is_err());
        assert_eq!(session.document().scene(), &before);
        assert!(!session.can_undo());
    }
    let gesture = session.begin_gesture().unwrap();
    let result = commit_asset_drop_3d(
        &mut session,
        entity(1),
        source("models/Robot.glb"),
        placement,
    );
    assert!(matches!(
        result,
        Err(AssetDropError3D::Edit(EditorError::GestureActive))
    ));
    assert_eq!(session.document().scene(), &before);
    assert!(session.cancel_gesture(&gesture));
    assert!(!session.can_undo());
}

#[test]
fn active_gesture_is_reported_before_asset_validation_or_prefab_lookup() {
    let mut session = session();
    let before = session.document().scene().clone();
    let gesture = session.begin_gesture().unwrap();
    for path in ["models/Robot.unknown", "prefabs/Missing.prefab.ron"] {
        let result =
            commit_asset_drop_3d(&mut session, entity(1), source(path), ground_placement());
        assert!(matches!(
            result,
            Err(AssetDropError3D::Edit(EditorError::GestureActive))
        ));
    }
    assert_eq!(session.document().scene(), &before);
    assert!(session.cancel_gesture(&gesture));
    assert!(!session.can_undo());
}
