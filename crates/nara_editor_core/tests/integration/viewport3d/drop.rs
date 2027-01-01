use nara_asset::AssetProductRef;
use nara_core::{AssetId, EntityUuid, Quat, Vec2, Vec3, vfs::VfsPath};
#[cfg(any(unix, windows))]
use nara_editor_core::EditorProject;
#[cfg(any(unix, windows))]
use nara_editor_core::viewport3d::commit_project_asset_drop_3d;
use nara_editor_core::viewport3d::{
    AssetDropError3D, GridSnap, PanelPoint, PanelSize, PlacementPreview3D, PlacementSurface3D,
    ViewportCamera3D, ViewportProjection3D, commit_asset_drop_3d,
};
use nara_editor_core::{EditorDocument, EditorError, EditorRegistry, EditorSession};
use nara_scene::{
    authoring::{
        PrefabInstance, SceneAssetRecord, SceneDocument, SceneEntity, builtin_component_schemas,
    },
    components::ModelScene3dSource,
    spatial::Transform,
};

fn entity(suffix: u8) -> EntityUuid {
    format!("11111111-1111-4111-8111-{suffix:012}")
        .parse()
        .unwrap()
}

fn source(path: &str) -> SceneAssetRecord {
    SceneAssetRecord {
        id: "22222222-2222-4222-8222-222222222222".parse().unwrap(),
        hint: VfsPath::new(path).unwrap(),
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
        GridSnap::new(0.5),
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
        PlacementPreview3D::project(camera, cursor, Some(surface), GridSnap::new(0.5)).unwrap();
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
            row.typed::<Transform>().unwrap(),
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
    let original = Transform {
        translation: Vec3::splat(5.0),
        rotation: Quat::from_rotation_y(0.6),
        scale: Vec3::new(2.0, 0.5, 1.0),
    };
    let mut root = SceneEntity::new(entity(10), "Body");
    root.set(&original).unwrap();
    let mut child = SceneEntity::new(entity(11), "Arm");
    child.parent = Some(root.id);
    let child_transform = Transform::from_translation(Vec3::Y);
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
        root.typed::<Transform>().unwrap(),
        Some(Transform {
            translation: placement.position(),
            ..original
        })
    );
    assert_eq!(child.typed::<Transform>().unwrap(), Some(child_transform));
    check_one_undo_and_redo(&mut session, &before);
    assert_eq!(session.prefab_sources().get(&asset.id), Some(&variant));
    assert_eq!(session.prefab_sources().get(&base_id), Some(&base));
}

#[test]
fn nested_prefab_drop_preserves_incomplete_collider_override() {
    use nara_scene::{authoring::RawRon, components::Collider3dSource};
    let mut session = session();
    let before = session.document().scene().clone();
    let asset = source("prefabs/Body.prefab.ron");
    let base_id = "44444444-4444-4444-8444-444444444444".parse().unwrap();
    let mut base = SceneDocument::new("55555555-5555-4555-8555-555555555555".parse().unwrap());
    let mut root = SceneEntity::new(entity(10), "Body");
    root.set(&Transform::from_scale(Vec3::splat(2.0))).unwrap();
    root.set(&Collider3dSource::default()).unwrap();
    base.entities.push(root);
    let mut nested = SceneDocument::new("66666666-6666-4666-8666-666666666666".parse().unwrap());
    let mut mount = SceneEntity::new(entity(12), "Nested");
    let mut instance = PrefabInstance::new(base_id);
    instance.overrides.insert(
        "nara.Collider3dSource.shape".into(),
        RawRon::from_ron(r#""mesh_bounds""#).unwrap(),
    );
    mount.prefab = Some(instance);
    nested.entities.push(mount);
    session
        .set_prefabs([(base_id, base), (asset.id, nested)].into())
        .unwrap();
    let placement = ground_placement();
    commit_asset_drop_3d(&mut session, entity(1), asset, placement).unwrap();
    let root = &session.preview_scene().entities[0];
    let transform = root.typed::<Transform>().unwrap().unwrap();
    assert_eq!(transform.scale, Vec3::splat(2.0));
    assert_eq!(transform.translation, placement.position());
    assert!(root.typed::<Collider3dSource>().is_err());
    check_one_undo_and_redo(&mut session, &before);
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
            .typed::<Transform>()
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

#[cfg(any(unix, windows))]
#[test]
fn project_drops_validate_importers_and_accept_an_explicitly_repaired_model() {
    use std::fs;

    use nara_asset::AssetMeta;

    let directory = tempfile::tempdir().unwrap();
    fs::write(
        directory.path().join("nara.toml"),
        "[project]\nname = 'Test'\nversion = '0.1.0'\n",
    )
    .unwrap();
    let assets = directory.path().join("assets");
    fs::create_dir(&assets).unwrap();

    let raw = source("Raw.GLB");
    let raw_sidecar = assets.join("Raw.GLB.meta");
    let settings_comment = "/* Preserve the authored scale */";
    let raw_meta = format!(
        "AssetMeta(id: \"{}\", importer: \"nara.raw\", settings: {{\"scale\": {settings_comment} 2}})\n",
        raw.id
    );
    fs::write(assets.join(raw.hint.as_str()), []).unwrap();
    fs::write(&raw_sidecar, &raw_meta).unwrap();
    for name in ["Ready.ply", "Image.png", "Readme.txt"] {
        fs::write(assets.join(name), []).unwrap();
    }

    let wrong_id = "88888888-8888-4888-8888-888888888888".parse().unwrap();
    fs::write(assets.join("Wrong.glb"), []).unwrap();
    fs::write(
        assets.join("Wrong.glb.meta"),
        format!("AssetMeta(id: \"{wrong_id}\", importer: \"nara.prefab\", settings: ())\n"),
    )
    .unwrap();

    let prefab_hint = VfsPath::new("Prop.PREFAB.RON").unwrap();
    let mut prefab = SceneDocument::new("77777777-7777-4777-8777-777777777777".parse().unwrap());
    prefab.entities.push(SceneEntity::new(entity(10), "Root"));
    prefab.write(assets.join(prefab_hint.as_str())).unwrap();
    prefab.write(assets.join("Main.scene.ron")).unwrap();

    let wrong_prefab_id = "88888888-8888-4888-8888-888888888889".parse().unwrap();
    prefab.write(assets.join("Wrong.prefab.ron")).unwrap();
    fs::write(
        assets.join("Wrong.prefab.ron.meta"),
        format!("AssetMeta(id: \"{wrong_prefab_id}\", importer: \"nara.baozi\", settings: ())\n"),
    )
    .unwrap();

    let mut project = EditorProject::open(directory.path()).unwrap();
    project.rescan_assets().unwrap();
    assert_eq!(project.asset_importer(raw.id), Some("nara.raw"));
    assert_eq!(fs::read_to_string(&raw_sidecar).unwrap(), raw_meta);

    let mut session = session();
    let before = session.document().scene().clone();
    let placement = ground_placement();
    let asset_id = |name: &str| {
        project
            .asset_reference(&VfsPath::new(name).unwrap())
            .unwrap()
            .id
    };
    let readme = asset_id("Readme.txt");
    let ready = asset_id("Ready.ply");
    let prefab_id = asset_id(prefab_hint.as_str());
    for name in ["Image.png", "Readme.txt", "Main.scene.ron"] {
        assert!(matches!(
            commit_project_asset_drop_3d(&project, &mut session, entity(1), asset_id(name), placement),
            Err(AssetDropError3D::UnsupportedAsset(path)) if path.as_str() == name
        ));
    }
    for (asset, expected_path, expected_importer) in [
        (raw.id, raw.hint.as_str(), "nara.raw"),
        (wrong_id, "Wrong.glb", "nara.prefab"),
        (wrong_prefab_id, "Wrong.prefab.ron", "nara.baozi"),
    ] {
        assert!(matches!(
            commit_project_asset_drop_3d(&project, &mut session, entity(1), asset, placement),
            Err(AssetDropError3D::UnsupportedImporter { path, importer })
                if path.as_str() == expected_path && importer == expected_importer
        ));
    }
    let missing = "99999999-9999-4999-8999-999999999999".parse().unwrap();
    assert!(matches!(
        commit_project_asset_drop_3d(&project, &mut session, entity(1), missing, placement),
        Err(AssetDropError3D::MissingAsset(id)) if id == missing
    ));
    let gesture = session.begin_gesture().unwrap();
    for asset in [ready, missing] {
        assert!(matches!(
            commit_project_asset_drop_3d(&project, &mut session, entity(1), asset, placement),
            Err(AssetDropError3D::Edit(EditorError::GestureActive))
        ));
    }
    assert!(session.cancel_gesture(&gesture));
    assert_eq!(session.document().scene(), &before);
    assert!(!session.can_undo());

    assert_eq!(project.asset_importer(readme), Some("nara.raw"));
    assert_eq!(project.asset_importer(ready), Some("nara.baozi"));
    for asset in [readme, ready, missing] {
        assert!(!project.repair_misregistered_model_sidecar(asset).unwrap());
    }
    assert!(project.repair_misregistered_model_sidecar(raw.id).unwrap());
    assert_eq!(project.asset_reference(&raw.hint), Some(raw.clone()));
    assert_eq!(project.asset_importer(raw.id), Some("nara.baozi"));
    let repaired = AssetMeta::from_ron(fs::read_to_string(&raw_sidecar).unwrap()).unwrap();
    assert_eq!(repaired.id(), raw.id);
    assert_eq!(repaired.importer(), "nara.baozi");
    assert!(repaired.as_ron().contains(settings_comment));
    assert_eq!(
        repaired
            .settings::<std::collections::BTreeMap<String, u32>>()
            .unwrap()["scale"],
        2
    );
    assert!(!project.repair_misregistered_model_sidecar(raw.id).unwrap());

    for (id, model) in [(entity(1), raw.id), (entity(2), ready)] {
        assert_eq!(
            commit_project_asset_drop_3d(&project, &mut session, id, model, placement).unwrap(),
            id
        );
        let row = session
            .document()
            .scene()
            .entities
            .iter()
            .find(|row| row.id == id)
            .unwrap();
        assert_eq!(
            row.typed::<ModelScene3dSource>().unwrap().unwrap().model,
            AssetProductRef::primary(model)
        );
        check_one_undo_and_redo(&mut session, &before);
        assert!(session.undo().unwrap());
    }

    session.set_prefabs([(prefab_id, prefab)].into()).unwrap();
    assert_eq!(
        commit_project_asset_drop_3d(&project, &mut session, entity(3), prefab_id, placement)
            .unwrap(),
        entity(3)
    );
    assert_eq!(
        session.document().scene().entities[0]
            .prefab
            .as_ref()
            .unwrap()
            .asset,
        prefab_id
    );
    check_one_undo_and_redo(&mut session, &before);
}
