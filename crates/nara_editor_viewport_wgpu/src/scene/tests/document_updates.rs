use super::*;
use nara_core::Quat;
use nara_editor_core::{
    EditorDocument, EditorRegistry, EditorSession, ToolMode, viewport3d::GizmoSpace,
};
use nara_render_3d::Skybox;
use nara_sprite_anim::{Frame, PlaybackMode};

fn unsorted_document() -> SceneDocument {
    let mut target = SceneEntity::new(entity_id(2), "Target");
    target
        .set(&Transform::IDENTITY.with_rotation(Quat::from_rotation_y(0.7)))
        .unwrap();
    let doc = document(vec![target, SceneEntity::new(entity_id(1), "Other")]);
    doc.validate().unwrap();
    doc
}

#[test]
fn unsorted_local_gizmo_uses_the_selected_rotation() {
    let doc = unsorted_document();
    let mut scene = PreviewScene::new().unwrap();
    scene.install_document(&doc, None).unwrap();
    let gizmo = scene
        .gizmo_3d(&doc, Some(entity_id(2)), ToolMode::Move, GizmoSpace::Local)
        .unwrap();
    assert!(
        gizmo
            .rotation()
            .abs_diff_eq(Quat::from_rotation_y(0.7), 1e-6)
    );
}

#[test]
fn unsorted_animation_samples_and_restores_the_target() {
    let doc = unsorted_document();
    let session = EditorSession::new(
        EditorDocument::new(doc.clone()).unwrap(),
        EditorRegistry::default(),
    );
    let stamp = PreviewStamp {
        document: session.stamp(),
        assets: Default::default(),
    };
    let mut scene = PreviewScene::new().unwrap();
    scene.install_document(&doc, None).unwrap();
    let clip = PropertyAnimationClip::from_ron(
        r#"(duration_ns: 1000000000, tracks: [(
        component: "nara.Transform", path: "translation.x",
        keyframes: [(time_ns: 0, value: F32(12.0))],
    )])"#,
    )
    .unwrap();
    let id = entity_id(2);
    scene
        .preview_animation(&doc, stamp, Some((id, &clip, Duration::ZERO)))
        .unwrap();
    assert_eq!(scene.world_3d(id).unwrap().translation.x, 12.0);
    scene.preview_animation(&doc, stamp, None).unwrap();
    assert_eq!(scene.world_3d(id).unwrap().translation.x, 0.0);
}

#[test]
fn unsorted_update_stays_incremental() {
    let mut doc = unsorted_document();
    let assets = PreviewAssets::default();
    let mut scene = PreviewScene::new().unwrap();
    scene.install_document(&doc, Some(&assets)).unwrap();
    let rebuilds = scene.full_rebuilds();
    doc.entities[0]
        .set(&Transform::from_xyz(7., 0., 0.))
        .unwrap();
    doc.validate().unwrap();
    let id = entity_id(2);
    scene
        .install_changes(
            &doc,
            &assets,
            &SceneChangeSet {
                updated: vec![id],
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(scene.full_rebuilds(), rebuilds);
    assert_eq!(scene.world_3d(id).unwrap().translation.x, 7.);
}

#[test]
fn assigning_a_skybox_stages_the_image_without_a_sprite() {
    let id = entity_id(1);
    let image = asset_id(1);
    let mut doc = document(vec![SceneEntity::new(id, "Sky")]);
    let mut assets = PreviewAssets::default();
    let mut scene = PreviewScene::new().unwrap();
    scene.install_document(&doc, Some(&assets)).unwrap();
    let rebuilds = scene.full_rebuilds();
    doc.entities[0]
        .set(&SkyboxSource {
            image: Some(AssetProductRef::primary(image)),
            ..Default::default()
        })
        .unwrap();
    doc.validate().unwrap();
    assets.images.insert(
        image,
        crate::assets::decode_thumbnail_image("sky.png", PNG).unwrap(),
    );
    let changes = SceneChangeSet {
        updated: vec![id],
        ..Default::default()
    };
    scene.install_changes(&doc, &assets, &changes).unwrap();
    assert_eq!(scene.full_rebuilds(), rebuilds + 1);
    let handle = scene.images[&image].handle;
    let sky = scene.world().get::<Skybox>(scene.shaded.camera).unwrap();
    assert_eq!(sky.image, Some(TextureRef::handle(handle)));
    assert!(
        scene
            .world()
            .resource::<Assets<ImageAsset>>()
            .get(handle)
            .is_some()
    );
    assert!(scene.parity_3d().missing_products.is_empty());
    scene.install_changes(&doc, &assets, &changes).unwrap();
    assert_eq!(scene.full_rebuilds(), rebuilds + 1);
}

#[test]
fn removing_the_flipbook_target_clears_the_preview() {
    let id = entity_id(1);
    let mut sprite = SceneEntity::new(id, "Sprite");
    sprite.set(&Sprite3dSource::default()).unwrap();
    let doc = document(vec![sprite]);
    let empty = document(vec![]);
    let assets = PreviewAssets::default();
    let frame = Frame::new(TextureRegion::FULL, Duration::from_millis(20)).unwrap();
    let clip = Clip::new(PlaybackMode::Loop, [frame]).unwrap();
    for incremental in [false, true] {
        let mut scene = PreviewScene::new().unwrap();
        scene.install_document(&doc, Some(&assets)).unwrap();
        assert!(
            scene
                .preview_flipbook(Some((id, &clip, Duration::ZERO)))
                .unwrap()
        );
        if incremental {
            scene
                .install_changes(
                    &empty,
                    &assets,
                    &SceneChangeSet {
                        removed: vec![id],
                        ..Default::default()
                    },
                )
                .unwrap();
        } else {
            scene.install_document(&empty, Some(&assets)).unwrap();
        }
        assert!(scene.flipbook_preview.is_none());
    }
}

#[test]
fn mesh_diagnostic_prefers_the_product_then_its_failed_model() {
    let primary = AssetProductRef::primary(asset_id(1));
    let mesh = AssetProductRef::named(primary.source_id(), "mesh:0").unwrap();
    let mut model = SceneEntity::new(entity_id(1), "Model");
    model
        .set(&ModelScene3dSource {
            model: primary,
            material: None,
            enable_cameras: false,
            enable_shadows: false,
            animation_root: None,
            collider: "none".into(),
        })
        .unwrap();
    let mut child = SceneEntity::new(entity_id(2), "Mesh");
    child.set(&Mesh3d::product(mesh)).unwrap();
    let doc = document(vec![model, child]);
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("assets")).unwrap();
    let source = DirAssetSource::new(dir.path()).unwrap();
    let mut assets =
        PreviewAssets::load(&doc, &source, &scan(dir.path()), &PreviewAssets::default()).unwrap();
    let mut scene = PreviewScene::new().unwrap();
    for expected in [primary, mesh] {
        if expected == mesh {
            assets.errors.insert(
                mesh,
                Arc::new(PreviewError::Model {
                    model: mesh,
                    source: anyhow::anyhow!("mesh decoding failed"),
                }),
            );
        }
        scene.install_document(&doc, Some(&assets)).unwrap();
        let missing = scene
            .parity_3d()
            .missing_products
            .iter()
            .find(|entry| entry.product == mesh)
            .unwrap();
        assert_eq!(missing.reason, assets.errors[&expected].to_string());
    }
}
